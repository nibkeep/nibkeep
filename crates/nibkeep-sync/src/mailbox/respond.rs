//! The relay's side of `nibkeep/mailbox/2`, and of its first version, which knows less: a store
//! of mailboxes, [`Mailboxes`], and the function that answers one connection over it,
//! [`respond_mailbox`].

use std::collections::BTreeSet;
use std::io::Read;
use std::num::NonZeroU64;
use std::time::{Duration, Instant};

use nibkeep_base::cbor::{self, ToCbor, Value};
use nibkeep_base::{ChangeId, Hash, MailboxId, SpaceId, StatementId};
use nibkeep_crypto::{Ed25519Signature, KeyId, ShortKey};
use nibkeep_log::{Parcel, WrappedBlobKey, WrappedKey};

use super::message::{Answer, Hello, HelloAnswer, RecoveryHello, Request};
use super::{
	COUNTS_SINCE, FoundMailbox, GuestPass, Inventory, MOST_FOUND, MOST_INVENTORIES, MOST_PROOFS,
	MOST_REQUESTS, MailboxState, Order, REQUEST_WAIT, REQUESTS_TIME, RecoveryCopy, Token, Welcome,
};
use crate::blob::answer_blobs;
use crate::message::SyncMessage;
use crate::session::{HELLO, answer_spaces, end, hello_message};
use crate::side::{Offered, Side};
use crate::{BlobBytes, Challenge, Counts, Holding, Listed, SpaceSynced, SyncError, Transport};

/// The context of a recovery key's signature in a hello that looks for mailboxes.
pub(crate) const RECOVERY_HELLO: &str = "nibkeep 2026-12 recovery hello";

/// The context of a recovery key's signature in a hello that makes a replica an owner device.
pub(crate) const RECOVERY_JOIN: &str = "nibkeep 2026-12 recovery join";

/// What a recovery key signs to make the replica whose key's ID is `key` an owner device of
/// `mailbox`: `[binding, own endpoint ID, relay's endpoint ID, key ID, mailbox]`.
pub(crate) fn recovery_join_message(
	binding: &[u8; 32],
	own: &[u8; 32],
	relay: &[u8; 32],
	key: &KeyId,
	mailbox: MailboxId,
) -> Vec<u8> {
	cbor::encode(&Value::Array(vec![
		Value::Bytes(binding.to_vec()),
		Value::Bytes(own.to_vec()),
		Value::Bytes(relay.to_vec()),
		key.to_cbor(),
		mailbox.to_cbor(),
	]))
}

/// The replica at the other end of a connection to a mailbox, once its hello checked: the
/// mailbox that it names, its key, which its hello proved, and its endpoint, which the
/// connection proved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Caller {
	/// The mailbox.
	pub mailbox: MailboxId,
	/// The replica's key.
	pub key: ShortKey,
	/// The replica's endpoint ID.
	pub endpoint: [u8; 32],
}

/// How a replica may use a mailbox, now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Access {
	/// Whether the ID of its key is an owner device's that stands.
	pub owner: bool,
	/// Whether it is an owner device that a younger one removed, so that it may set the owner
	/// devices ([`OwnerDevices::may_set`](super::OwnerDevices::may_set)).
	pub may_return: bool,
	/// The logs that it may read, and on whose orders it may object: every log for an owner
	/// device, also one removed; and for another replica those whose access list, or the keys
	/// added to it, name its key, and those from whose list its key was removed.
	pub logs: Vec<SpaceId>,
	/// Those of `logs` where its key stands: all for an owner device, and for another replica
	/// those whose access list, or the keys added to it, name its key.
	pub stands: Vec<SpaceId>,
	/// Whether the mailbox takes anything now, as its plan keeps what comes and has not ended.
	/// The store takes what the replica sends in the logs where its key stands, while this
	/// holds, and looks at both as each item comes.
	pub takes: bool,
}

impl Access {
	/// Whether its key stands: it is an owner device's, or a log names it, so that it may have
	/// a guest pass.
	#[must_use]
	pub const fn stands(&self) -> bool {
		self.owner || !self.stands.is_empty()
	}

	/// Whether it may object to `order`: it may read the order's log, or the order closes the
	/// mailbox.
	#[must_use]
	pub fn may_object(&self, order: &Order) -> bool {
		order.log().is_none_or(|log| self.logs.contains(&log))
	}
}

/// Why a mailbox does not do what a replica asked, which ends the connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
	/// The replica may not ask that: `[0, 2]`.
	NotAllowed,
	/// The mailbox has no room for it now, as a 17th guest pass: `[0, 3]`.
	Busy,
	/// The request breaks a limit, as a 257th log: `[0, 4]`.
	Broken(String),
}

/// What a mailbox decided about a request: what it answers, or why it refuses.
pub type Decided<T> = Result<T, Refusal>;

/// A blob that a replica offers a mailbox: its sealed hash and whole size, and whether the
/// mailbox is to keep it until an order releases it, or for 30 days at most.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MailboxOffer {
	/// Its sealed hash.
	pub sealed: Hash,
	/// Its whole size, in bytes: a tag's at least, so none is empty.
	pub size: NonZeroU64,
	/// Whether it is a kept file; else a temporary one.
	pub kept: bool,
}

/// What one connection to a relay's mailbox endpoint did.
#[derive(Clone, Debug, PartialEq, Eq)]
#[expect(clippy::large_enum_variant, reason = "one for each connection")]
pub enum Served {
	/// A new device presented a guest pass, and the relay forwards for its endpoint until
	/// then.
	Guest {
		/// The milliseconds since 1970 until which the relay forwards for it.
		until: u64,
	},
	/// A new device looked for the mailboxes that a recovery code opens.
	Found {
		/// How many there were.
		mailboxes: usize,
	},
	/// A replica used a mailbox.
	Mailbox {
		/// The replica.
		caller: Caller,
		/// What the sync of each log did, blobs included, in order; empty if the replica did
		/// not sync.
		logs: Vec<SpaceSynced>,
	},
}

/// A relay's mailboxes, as one connection reads and changes them, for the replica that
/// connected ([`Caller`]). [`respond_mailbox`] checks what the protocol can: the signatures of
/// the hello and of a token, a token's time, the limits of messages, and who may make each
/// request, by [`Mailboxes::access`]. The store checks the rest, as section 5 of the
/// specification says.
///
/// A method returns an error if the store cannot be read or written; the connection then
/// ends with `[0, 4]`.
pub trait Mailboxes {
	/// Why reading or writing the store failed.
	type Error: std::error::Error + Send + Sync + 'static;

	/// The milliseconds since 1970, by the relay's clock.
	fn now(&self) -> u64;

	/// How `caller` may use its mailbox now; `None` if it may not: the relay does not keep the
	/// mailbox, or `caller` is neither an owner device nor on an access list there, nor removed
	/// from either within the wait time. A log that
	/// an order removes, or every log of a mailbox ordered closed, stays among `logs`, so that
	/// `caller` reads its orders and objects; the store lists, sends and takes nothing of it.
	/// Asked before each request.
	///
	/// # Errors
	///
	/// Returns an error if the store cannot be read.
	fn access(&mut self, caller: &Caller) -> Result<Option<Access>, Self::Error>;

	/// Whether `caller`'s key may hold this connection, once a hello proved it: the relay
	/// answers at most [`MOST_OF_ONE_KEY`] of one key at once. A store that counts them
	/// holds the place until it, the connection's own clone, is dropped. Always by default.
	///
	/// [`MOST_OF_ONE_KEY`]: super::MOST_OF_ONE_KEY
	///
	/// # Errors
	///
	/// Returns an error if the store fails.
	fn connect(&mut self, _caller: &Caller) -> Result<bool, Self::Error> {
		Ok(true)
	}

	/// Whether `caller`, which may use the mailbox, may hold this connection to it: the relay
	/// answers at most [`MOST_OF_ONE_MAILBOX`] of one mailbox at once. A store that counts
	/// them holds the place as for [`Mailboxes::connect`]. Always by default.
	///
	/// [`MOST_OF_ONE_MAILBOX`]: super::MOST_OF_ONE_MAILBOX
	///
	/// # Errors
	///
	/// Returns an error if the store fails.
	fn enter(&mut self, _caller: &Caller) -> Result<bool, Self::Error> {
		Ok(true)
	}

	/// The endpoints that the replicas which may use a mailbox now last proved by a hello:
	/// those that the relay knows, whose connections strangers do not keep out. None by
	/// default.
	///
	/// # Errors
	///
	/// Returns an error if the store cannot be read.
	fn known_endpoints(&mut self) -> Result<BTreeSet<[u8; 32]>, Self::Error> {
		Ok(BTreeSet::new())
	}

	/// As [`Mailboxes::access`], once a hello checked: the store notes here the endpoint that
	/// `caller`'s key uses, for the relay's forwarding. Calls `access` by default.
	///
	/// # Errors
	///
	/// Returns an error if the store cannot be read or written.
	fn welcome(&mut self, caller: &Caller) -> Result<Option<Access>, Self::Error> {
		self.access(caller)
	}

	/// Whether the relay's operator lists `issuer` as a key whose tokens open mailboxes,
	/// besides the relay's own endpoint key, which [`respond_mailbox`] trusts by itself. None
	/// by default.
	///
	/// # Errors
	///
	/// Returns an error if the store fails.
	fn trusts(&mut self, issuer: &[u8; 32]) -> Result<bool, Self::Error> {
		let _ = issuer;
		Ok(false)
	}

	/// Whether `token`, which is for this relay, whose issuer the relay trusts and whose
	/// signature and time checked, works for `caller` ([Mailboxes, section 3](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/mailbox.md#3-tokens-and-links)):
	/// it opens a mailbox that the relay does not keep and did not close, for the replica
	/// that presents it, which becomes its first owner device, with the token's plan; and it
	/// works for an owner device of a mailbox that the relay keeps, if its issuer is the
	/// plan's, and then renews the plan if its serial is higher than the plan's. It works for
	/// no other.
	///
	/// # Errors
	///
	/// Returns an error if the store cannot be read or written.
	fn open(&mut self, token: &Token, caller: &Caller) -> Result<bool, Self::Error>;

	/// Takes a guest pass that the endpoint `endpoint` presents: until when the relay forwards
	/// for it, or `None` if no pass that works is `pass`. A pass works once.
	///
	/// # Errors
	///
	/// Returns an error if the store cannot be read or written.
	fn present(&mut self, pass: &[u8; 16], endpoint: &[u8; 32])
	-> Result<Option<u64>, Self::Error>;

	/// The mailbox's state for `caller`, whose access is `access`. What `caller` may not see,
	/// the protocol leaves out besides.
	///
	/// # Errors
	///
	/// Returns an error if the store cannot be read.
	fn state(&mut self, caller: &Caller, access: &Access) -> Result<MailboxState, Self::Error>;

	/// `[21]`, from an owner device: adds a log whose first change is `first`, or sets the
	/// access list of one that the mailbox holds, whose first change must be `first`.
	///
	/// # Errors
	///
	/// Returns an error if the store cannot be read or written.
	fn set_log(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		first: ChangeId,
		list: &[KeyId],
	) -> Result<Decided<()>, Self::Error>;

	/// `[22]`, from an owner device, or one that a younger one removed: sets the owner devices,
	/// 1 to 64 key IDs, each once, as [`OwnerDevices::set`](super::OwnerDevices::set) says.
	///
	/// # Errors
	///
	/// Returns an error if the store cannot be read or written.
	fn set_owners(&mut self, caller: &Caller, owners: &[KeyId])
	-> Result<Decided<()>, Self::Error>;

	/// `[23]`, from a replica that may use `log`: adds `key` to the log's access list until an
	/// owner device next sets it, in place of the key that `caller` added there before. Only an
	/// owner device or a replica that the list itself names may add one: a replica whose key
	/// was added gets [`Refusal::NotAllowed`].
	///
	/// # Errors
	///
	/// Returns an error if the store cannot be read or written.
	fn add_key(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		key: KeyId,
	) -> Result<Decided<()>, Self::Error>;

	/// `[24]`, from an owner device: takes a destroy order, and gives its number; `None` for
	/// one that names what the mailbox does not hold, or a change that is not a purge, and for
	/// any new order while [`MOST_ORDERS`](super::MOST_ORDERS) are open or stopped. An order
	/// that it holds already, open or stopped, gets that order's number.
	///
	/// # Errors
	///
	/// Returns an error if the store cannot be read or written.
	fn order(
		&mut self,
		caller: &Caller,
		order: &Order,
	) -> Result<Decided<Option<u64>>, Self::Error>;

	/// The order that is open or stopped under `number`, if any, so that the protocol checks
	/// who may object to it.
	///
	/// # Errors
	///
	/// Returns an error if the store cannot be read.
	fn order_of(&mut self, caller: &Caller, number: u64) -> Result<Option<Order>, Self::Error>;

	/// `[25]`, from an owner device: cancels an open or stopped order. An unknown number
	/// changes nothing.
	///
	/// # Errors
	///
	/// Returns an error if the store cannot be read or written.
	fn cancel(&mut self, caller: &Caller, number: u64) -> Result<Decided<()>, Self::Error>;

	/// `[26]`, from a replica that may read the order's log, or any for an order to close the
	/// mailbox: objects to an open or stopped order, which stops it, and refuses a replica that
	/// may not, as its access may have changed since the responder looked. The mailbox names
	/// [`MOST_OBJECTIONS`](super::MOST_OBJECTIONS) objections of an order at most.
	///
	/// # Errors
	///
	/// Returns an error if the store cannot be read or written.
	fn object(&mut self, caller: &Caller, number: u64) -> Result<Decided<()>, Self::Error>;

	/// `[27]`, from an owner device: lifts the objections to a stopped order, which opens it
	/// again with the wait time from now on. An unknown number changes nothing.
	///
	/// # Errors
	///
	/// Returns an error if the store cannot be read or written.
	fn lift(&mut self, caller: &Caller, number: u64) -> Result<Decided<()>, Self::Error>;

	/// `[28]`, from an owner device: sets the wait time, 1 to 365 days; under the relay's own
	/// wait time breaks the protocol.
	///
	/// # Errors
	///
	/// Returns an error if the store cannot be read or written.
	fn set_wait(&mut self, caller: &Caller, days: u32) -> Result<Decided<()>, Self::Error>;

	/// `[29]`: a new guest pass, 16 random bytes, for an hour, for a replica whose key still
	/// stands; [`Refusal::Busy`] if the mailbox has 16 that have not expired.
	///
	/// # Errors
	///
	/// Returns an error if the store cannot be read or written.
	fn guest_pass(&mut self, caller: &Caller) -> Result<Decided<GuestPass>, Self::Error>;

	/// `[30]`, from an owner device: keeps a recovery file, in place of the one before, or takes
	/// it away.
	///
	/// # Errors
	///
	/// Returns an error if the store cannot be read or written.
	fn set_recovery(
		&mut self,
		caller: &Caller,
		copy: Option<&RecoveryCopy>,
	) -> Result<Decided<()>, Self::Error>;

	/// The mailboxes whose recovery files are for the recovery key `recovery`, with the files,
	/// the one opened last first; [`MOST_FOUND`](super::MOST_FOUND) are answered at most.
	///
	/// # Errors
	///
	/// Returns an error if the store cannot be read.
	fn find(&mut self, recovery: &KeyId) -> Result<Vec<FoundMailbox>, Self::Error>;

	/// `[31]`, as a replica whose key stands in `log`: what the mailbox keeps there for good, at
	/// most [`MOST_IN_INVENTORY`](super::MOST_IN_INVENTORY) files after `after`, sorted: those
	/// that it holds whole, labelled kept, with a wrapped key, that no order hides and that no
	/// open or stopped order releases. Nothing where the plan ended or keeps nothing, an order
	/// hides the log, or the mailbox's wait time is none.
	///
	/// # Errors
	///
	/// Returns an error if the store cannot be read.
	fn inventory(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		after: Option<&Hash>,
	) -> Result<Inventory, Self::Error>;

	/// `[32]`, as a replica whose key stands in `log`: the answer to each challenge, in their
	/// order, by the mailbox's own bytes; `None` of a blob that [`Mailboxes::inventory`] would
	/// not list, of one whose bytes end before a range does, and wherever the mailbox's wait time
	/// is none, as an order would destroy the blob at once.
	///
	/// # Errors
	///
	/// Returns an error if the store cannot be read.
	fn prove(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		challenges: &[Challenge],
	) -> Result<Vec<Option<[u8; 32]>>, Self::Error>;

	/// Makes `caller` an owner device of its mailbox, as
	/// [`OwnerDevices::recover`](super::OwnerDevices::recover) does, and notes it, if the
	/// mailbox's recovery file is for `recovery`, which the hello proved;
	/// [`Refusal::NotAllowed`] if it is not, and [`Refusal::Busy`] if too many stand.
	///
	/// # Errors
	///
	/// Returns an error if the store cannot be read or written.
	fn recover(&mut self, caller: &Caller, recovery: &KeyId) -> Result<Decided<()>, Self::Error>;

	/// What a log holds, for reconciling, as section 4 of the specification says: the changes
	/// accepted or waiting, but none that an order hides, each complete if the mailbox holds
	/// its sealed payload, a wrapped key of its author's or an owner device's, and the recipe
	/// that its header names, if it names one, or a note that `caller` does without that; the
	/// wrapped keys; and the pages of accounts that replicas gave it.
	///
	/// # Errors
	///
	/// Returns an error if the store cannot be read.
	fn holdings(&mut self, caller: &Caller, log: SpaceId) -> Result<Vec<Holding>, Self::Error>;

	/// What [`Mailboxes::holdings`] says, as a sync lists it: a store may name wrapped keys by
	/// their items' IDs alone, which [`Mailboxes::key`] then reads as a sync sends them.
	///
	/// # Errors
	///
	/// Returns an error if the store cannot be read.
	fn listed(&mut self, caller: &Caller, log: SpaceId) -> Result<Listed, Self::Error> {
		Ok(self.holdings(caller, log)?.into())
	}

	/// The wrapped key that [`Mailboxes::listed`] named by the ID of its item, if the log still
	/// holds it and no order hides it now.
	///
	/// # Errors
	///
	/// Returns an error if the store cannot be read.
	fn key(
		&mut self,
		_caller: &Caller,
		_log: SpaceId,
		_item: &[u8; 32],
	) -> Result<Option<Holding>, Self::Error> {
		Ok(None)
	}

	/// A change that the log holds and `caller` asks for, with its sealed payload and its
	/// recipe if the mailbox holds them, and every wrapped key that it holds for it.
	/// `complete`: whether [`Mailboxes::holdings`] listed it so; a caller that asks for one
	/// listed as complete does without its recipe no longer, so the mailbox forgets its note
	/// that it does.
	///
	/// # Errors
	///
	/// Returns an error if the store cannot be read or written.
	fn parcel(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		id: ChangeId,
		complete: bool,
	) -> Result<Option<Parcel>, Self::Error>;

	/// A page of an account that the log holds, by its item's ID.
	///
	/// # Errors
	///
	/// Returns an error if the store cannot be read.
	fn page(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		id: &Hash,
	) -> Result<Option<Vec<u8>>, Self::Error>;

	/// Takes a change that `caller` sent, with its sealed payload, recipe and wrapped keys, as
	/// section 5 says; whether it took anything new. `does_without`: the caller neither holds
	/// the recipe that the header names nor lacks it, which the mailbox notes for it alone,
	/// until it holds the recipe.
	///
	/// # Errors
	///
	/// Returns an error if the store cannot be read or written.
	fn receive_change(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		parcel: Parcel,
		does_without: bool,
	) -> Result<bool, Self::Error>;

	/// Takes a wrapped record key that `caller` sent; whether it was new.
	///
	/// # Errors
	///
	/// Returns an error if the store cannot be read or written.
	fn receive_record_key(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		statement: StatementId,
		key: WrappedKey,
	) -> Result<bool, Self::Error>;

	/// Takes a wrapped blob key that `caller` sent; whether it was new.
	///
	/// # Errors
	///
	/// Returns an error if the store cannot be read or written.
	fn receive_blob_key(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		sealed: Hash,
		key: WrappedBlobKey,
	) -> Result<bool, Self::Error>;

	/// Takes a page of an account that `caller` sent, as it comes; whether it was new.
	///
	/// # Errors
	///
	/// Returns an error if the store cannot be read or written.
	fn receive_page(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		page: Vec<u8>,
	) -> Result<bool, Self::Error>;

	/// The sealed blobs of the log that the mailbox asks for, at most `most`: those for which
	/// it holds a wrapped key and that it lacks, but no temporary file that went; none of
	/// `asked`, which it asked for before in this sync of the log. It takes them in the blobs'
	/// phase.
	///
	/// # Errors
	///
	/// Returns an error if the store cannot be read.
	fn wanted_blobs(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		asked: &BTreeSet<Hash>,
		most: usize,
	) -> Result<Vec<Hash>, Self::Error>;

	/// Saves what came of a log in its sync, or in the blobs' phase. Nothing to do by default.
	///
	/// # Errors
	///
	/// Returns an error if the store cannot be written.
	fn finish_log(&mut self, caller: &Caller, log: SpaceId) -> Result<(), Self::Error> {
		let _ = (caller, log);
		Ok(())
	}

	/// Saves what came so far, before the mailbox waits for the replica. Nothing to do by
	/// default.
	///
	/// # Errors
	///
	/// Returns an error if the store cannot be written.
	fn pause(&mut self) -> Result<(), Self::Error> {
		Ok(())
	}

	/// A sealed blob of the log that the mailbox holds whole, and lists: its whole size, and
	/// its bytes from `offset` on, which is at most its size.
	///
	/// # Errors
	///
	/// Returns an error if the store cannot be read.
	fn blob_from(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		sealed: &Hash,
		offset: u64,
	) -> Result<Option<(u64, BlobBytes<'_>)>, Self::Error>;

	/// For each blob that `caller` offers, whether the mailbox asked for it or not, the offset
	/// from which it takes it: the end of the part of it that it holds, or 0, also for a
	/// temporary file that went; the blob's size if it holds it whole; `None` for one that it
	/// does not take, as one that does not fit, for which it holds no wrapped key, or that
	/// another connection writes.
	///
	/// # Errors
	///
	/// Returns an error if the store cannot be read.
	fn takes_blobs(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		offers: &[MailboxOffer],
	) -> Result<Vec<Option<u64>>, Self::Error>;

	/// Takes the bytes of an offered blob from `offset` on, which it took, as a part while they
	/// come; whether it holds the blob whole now, its bytes of its sealed hash, labelled as
	/// the replica whose transfer completed it labelled it. What `bytes` does not give is not
	/// to be waited for: the connection failed, and the part waits for another. Of a blob that
	/// it holds whole it takes the label alone: offered as a kept file, a temporary one is a
	/// kept one from then on, and counts as if `caller` uploaded it, so that no replica fills
	/// the mailbox for good by labels alone; offered as a temporary one, it counts as having
	/// come now.
	///
	/// # Errors
	///
	/// Returns an error if the store cannot be read or written.
	fn receive_blob_from(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		offer: &MailboxOffer,
		offset: u64,
		bytes: &mut dyn Read,
	) -> Result<bool, Self::Error>;
}

/// Answers, as a relay, one connection to its mailbox endpoint, over `mailboxes`, until the
/// replica ends it: the hello, the requests, and the sync of logs and their blobs, if the
/// replica syncs ([Mailboxes, section 4](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/mailbox.md#4-messages)).
///
/// # Errors
///
/// Returns an error if the connection fails, the replica breaks the protocol or ends the
/// connection, the relay refuses it ([`SyncError::NotAllowed`], [`SyncError::Busy`]), or the
/// store cannot be read or written. It tells the replica why it ends, as `[0, reason]`. What
/// was received before is kept. It takes at most [`MOST_REQUESTS`] requests, each within
/// [`REQUEST_WAIT`] and all within [`REQUESTS_TIME`], and is busy for a replica that has more.
pub fn respond_mailbox<T: Transport, M: Mailboxes>(
	transport: &mut T,
	mailboxes: &mut M,
) -> Result<Served, SyncError> {
	let result = respond_with(transport, mailboxes);
	if let Err(error) = &result {
		end(transport, error);
	}
	result
}

fn respond_with<T: Transport, M: Mailboxes>(
	transport: &mut T,
	mailboxes: &mut M,
) -> Result<Served, SyncError> {
	let (caller, by) = match Hello::receive(transport)? {
		Hello::Guest(pass) => {
			let until = mailboxes
				.present(&pass, &transport.peer_endpoint())
				.map_err(SyncError::holder)?
				.ok_or(SyncError::NotAllowed("a guest pass that does not work"))?;
			HelloAnswer::Until(until).send(transport)?;
			return Ok(Served::Guest { until });
		}
		Hello::Find(recovery, signature) => {
			let found = find(transport, mailboxes, &recovery, &signature)?;
			let count = found.len();
			HelloAnswer::Found(found).send(transport)?;
			return Ok(Served::Found { mailboxes: count });
		}
		Hello::Mailbox(key, signature, mailbox) => {
			(checked(transport, &key, &signature, mailbox)?, By::Key)
		}
		Hello::Open(key, signature, token) => (
			checked(transport, &key, &signature, token.mailbox)?,
			By::Token(token),
		),
		Hello::Recover(hello) => {
			let caller = recovering(transport, &hello)?;
			(caller, By::Recovery(hello.recovery.id()))
		}
	};
	if !mailboxes.connect(&caller).map_err(SyncError::holder)? {
		return Err(SyncError::Busy);
	}
	match by {
		By::Key => {}
		By::Token(token) => {
			let trusted = token.issuer == transport.own_endpoint()
				|| mailboxes.trusts(&token.issuer).map_err(SyncError::holder)?;
			let works = trusted
				&& token.relay == transport.own_endpoint()
				&& token.verify()
				&& token.works_at(mailboxes.now())
				&& mailboxes.open(&token, &caller).map_err(SyncError::holder)?;
			if !works {
				return Err(SyncError::NotAllowed(
					"a token that does not work for the replica",
				));
			}
		}
		By::Recovery(recovery) => decided(
			mailboxes
				.recover(&caller, &recovery)
				.map_err(SyncError::holder)?,
		)?,
	}
	let access = mailboxes
		.welcome(&caller)
		.map_err(SyncError::holder)?
		.ok_or(SyncError::NotAllowed(
			"a replica that may not use the mailbox",
		))?;
	if !mailboxes.enter(&caller).map_err(SyncError::holder)? {
		return Err(SyncError::Busy);
	}
	HelloAnswer::Welcome(Welcome {
		mailbox: caller.mailbox,
		owner: access.owner,
		logs: sorted(access.logs),
		takes: if access.takes {
			sorted(access.stands)
		} else {
			Vec::new()
		},
	})
	.send(transport)?;
	let logs = answer_requests(transport, mailboxes, &caller)?;
	Ok(Served::Mailbox { caller, logs })
}

/// How long the relay waits for the next request in a connection whose requests took `spent` so
/// far: a replica that asks now and then, and never syncs, would hold its place for good.
fn wait_for_request(spent: Duration) -> Result<Duration, SyncError> {
	let left = REQUESTS_TIME.checked_sub(spent).ok_or(SyncError::Busy)?;
	Ok(left.min(REQUEST_WAIT))
}

/// Answers the requests of `caller`, whose hello the relay answered, and its sync, if it
/// syncs, until it ends: what the sync did.
fn answer_requests<T: Transport, M: Mailboxes>(
	transport: &mut T,
	mailboxes: &mut M,
	caller: &Caller,
) -> Result<Vec<SpaceSynced>, SyncError> {
	let started = Instant::now();
	let mut asked = 0;
	let (mut inventories, mut proofs) = (0, 0);
	loop {
		transport.next_within(wait_for_request(started.elapsed())?);
		let request = Request::receive(transport)?;
		// Who may do what is asked anew for each request, as one may change it.
		let access =
			mailboxes
				.access(caller)
				.map_err(SyncError::holder)?
				.ok_or(SyncError::NotAllowed(
					"a replica that may no longer use the mailbox",
				))?;
		let answer = match request {
			Request::Sync(logs) => return sync(transport, mailboxes, caller, &access, &logs),
			Request::End => {
				Answer::Done(8).send(transport)?;
				return Ok(Vec::new());
			}
			request => {
				asked += 1;
				match &request {
					Request::Inventory(..) | Request::Prove(..)
						if transport.mailbox_version() < COUNTS_SINCE =>
					{
						return Err(SyncError::protocol("a request of a later version"));
					}
					Request::Inventory(..) => inventories += 1,
					Request::Prove(_, challenges) => proofs += challenges.len(),
					_ => {}
				}
				if asked > MOST_REQUESTS || inventories > MOST_INVENTORIES || proofs > MOST_PROOFS {
					return Err(SyncError::Busy);
				}
				answer(
					mailboxes,
					(caller, &transport.own_endpoint()),
					&access,
					request,
				)?
			}
		};
		answer.send(transport)?;
	}
}

/// The replica of a hello by a recovery code, once its own key and the code's have signed it.
fn recovering(transport: &impl Transport, hello: &RecoveryHello) -> Result<Caller, SyncError> {
	let caller = checked(transport, &hello.key, &hello.signature, hello.mailbox)?;
	let signed = recovery_join_message(
		&transport.binding(),
		&transport.peer_endpoint(),
		&transport.own_endpoint(),
		&hello.key.id(),
		hello.mailbox,
	);
	hello
		.recovery
		.verify(RECOVERY_JOIN, &signed, &hello.recovery_signature)
		.map_err(|_| SyncError::NotAllowed("a recovery key whose signature does not check"))?;
	Ok(caller)
}

/// By what a replica says hello to a mailbox.
enum By {
	/// Its key alone.
	Key,
	/// A token, which opens the mailbox or renews its plan.
	Token(Box<Token>),
	/// A recovery key, whose signature checked.
	Recovery(KeyId),
}

/// The mailboxes that a recovery key opens, if its signature checks; the relay refuses one
/// that opens none.
fn find<T: Transport, M: Mailboxes>(
	transport: &T,
	mailboxes: &mut M,
	recovery: &ShortKey,
	signature: &Ed25519Signature,
) -> Result<Vec<FoundMailbox>, SyncError> {
	let signed = hello_message(
		&transport.binding(),
		&transport.peer_endpoint(),
		&transport.own_endpoint(),
	);
	recovery
		.verify(RECOVERY_HELLO, &signed, signature)
		.map_err(|_| SyncError::NotAllowed("a recovery key whose signature does not check"))?;
	let mut found = mailboxes.find(&recovery.id()).map_err(SyncError::holder)?;
	found.truncate(MOST_FOUND);
	if found.is_empty() {
		return Err(SyncError::NotAllowed(
			"a recovery key that opens no mailbox",
		));
	}
	Ok(found)
}

/// The caller of a hello whose signature checks, as a sync's does; else the relay refuses it.
fn checked(
	transport: &impl Transport,
	key: &ShortKey,
	signature: &Ed25519Signature,
	mailbox: MailboxId,
) -> Result<Caller, SyncError> {
	let signed = hello_message(
		&transport.binding(),
		&transport.peer_endpoint(),
		&transport.own_endpoint(),
	);
	key.verify(HELLO, &signed, signature)
		.map_err(|_| SyncError::NotAllowed("a hello whose signature does not check"))?;
	Ok(Caller {
		mailbox,
		key: *key,
		endpoint: transport.peer_endpoint(),
	})
}

/// Refuses a request about a log where the caller's key does not stand.
fn stands_in(access: &Access, log: SpaceId) -> Result<(), SyncError> {
	if access.stands.contains(&log) {
		Ok(())
	} else {
		Err(SyncError::NotAllowed("a request about a log not listed"))
	}
}

/// Answers a request but the sync's, if `caller` may make it, on the relay whose mailbox
/// endpoint is `relay`.
fn answer<M: Mailboxes>(
	mailboxes: &mut M,
	(caller, relay): (&Caller, &[u8; 32]),
	access: &Access,
	request: Request,
) -> Result<Answer, SyncError> {
	let owner = || {
		if access.owner {
			Ok(())
		} else {
			Err(SyncError::NotAllowed(
				"a request that only owner devices make",
			))
		}
	};
	let holder = SyncError::holder;
	Ok(match request {
		Request::State => {
			let state = mailboxes.state(caller, access).map_err(holder)?;
			Answer::State(Box::new(seen(state, access, &caller.key.id())))
		}
		Request::SetLog(log, first, list) => {
			owner()?;
			decided(
				mailboxes
					.set_log(caller, log, first, &list)
					.map_err(holder)?,
			)?;
			Answer::Done(21)
		}
		Request::SetOwners(owners) => {
			// Also one that a younger owner device removed, which takes itself back.
			if !access.may_return {
				owner()?;
			}
			decided(mailboxes.set_owners(caller, &owners).map_err(holder)?)?;
			Answer::Done(22)
		}
		Request::AddKey(log, key) => {
			stands_in(access, log)?;
			decided(mailboxes.add_key(caller, log, key).map_err(holder)?)?;
			Answer::Done(23)
		}
		Request::Order(order) => {
			owner()?;
			Answer::Ordered(decided(mailboxes.order(caller, &order).map_err(holder)?)?)
		}
		Request::Cancel(number) => {
			owner()?;
			decided(mailboxes.cancel(caller, number).map_err(holder)?)?;
			Answer::Done(25)
		}
		Request::Object(number) => {
			// An objection to no open or stopped order changes nothing.
			if let Some(order) = mailboxes.order_of(caller, number).map_err(holder)? {
				if !access.may_object(&order) {
					return Err(SyncError::NotAllowed("an objection on a log not listed"));
				}
				decided(mailboxes.object(caller, number).map_err(holder)?)?;
			}
			Answer::Done(26)
		}
		Request::Lift(number) => {
			owner()?;
			decided(mailboxes.lift(caller, number).map_err(holder)?)?;
			Answer::Done(27)
		}
		Request::SetWait(days) => {
			owner()?;
			decided(mailboxes.set_wait(caller, days).map_err(holder)?)?;
			Answer::Done(28)
		}
		Request::GuestPass => {
			if !access.stands() {
				return Err(SyncError::NotAllowed("a guest pass for a removed key"));
			}
			Answer::Pass(decided(mailboxes.guest_pass(caller).map_err(holder)?)?)
		}
		Request::SetRecovery(signed) => {
			owner()?;
			let copy = match signed {
				Some(signed) => Some(signed.verified((relay, caller.mailbox)).ok_or(
					SyncError::NotAllowed("a recovery file that its recovery keys did not sign"),
				)?),
				None => None,
			};
			decided(
				mailboxes
					.set_recovery(caller, copy.as_ref())
					.map_err(holder)?,
			)?;
			Answer::Done(30)
		}
		Request::Inventory(log, after) => {
			stands_in(access, log)?;
			let after = after.as_ref();
			Answer::Inventory(mailboxes.inventory(caller, log, after).map_err(holder)?)
		}
		Request::Prove(log, challenges) => {
			stands_in(access, log)?;
			Answer::Proofs(mailboxes.prove(caller, log, &challenges).map_err(holder)?)
		}
		Request::Sync(_) | Request::End => {
			unreachable!("the sync and the end are answered apart")
		}
	})
}

/// What a store decided, as the protocol takes it: a refusal ends the connection.
fn decided<T>(decided: Decided<T>) -> Result<T, SyncError> {
	decided.map_err(|refusal| match refusal {
		Refusal::NotAllowed => SyncError::NotAllowed("a request that the mailbox refused"),
		Refusal::Busy => SyncError::Busy,
		Refusal::Broken(what) => SyncError::Protocol(what),
	})
}

/// The state as the replica whose key's ID is `key` may see it: the owner devices, and what
/// the mailbox keeps for a recovery, for one of them; its own removal for one removed; and the
/// logs and orders on logs that it may use.
fn seen(mut state: MailboxState, access: &Access, key: &KeyId) -> MailboxState {
	let listed: BTreeSet<SpaceId> = access.logs.iter().copied().collect();
	if !access.owner {
		state.owners.clear();
		state.leaving.retain(|leaving| leaving.key == *key);
		state.recovery = None;
	}
	state.leaving.sort_unstable();
	state.leaving.dedup_by_key(|leaving| leaving.key);
	state.logs.retain(|log| listed.contains(&log.log));
	state.logs.sort_by_key(|log| log.log);
	state.logs.dedup_by_key(|log| log.log);
	state
		.orders
		.retain(|order| order.order.log().is_none_or(|log| listed.contains(&log)));
	state.orders.sort_by_key(|order| order.number);
	state.orders.dedup_by_key(|order| order.number);
	state
}

fn sorted(mut logs: Vec<SpaceId>) -> Vec<SpaceId> {
	logs.sort_unstable();
	logs.dedup();
	logs
}

/// Answers the sync of `logs` and then their blobs, as the responder: of those that `caller`
/// may use. What went each way of each log, in order.
fn sync<T: Transport, M: Mailboxes>(
	transport: &mut T,
	mailboxes: &mut M,
	caller: &Caller,
	access: &Access,
	logs: &[SpaceId],
) -> Result<Vec<SpaceSynced>, SyncError> {
	let may: BTreeSet<SpaceId> = access.logs.iter().copied().collect();
	let agreed: BTreeSet<SpaceId> = logs
		.iter()
		.copied()
		.filter(|log| may.contains(log))
		.collect();
	SyncMessage::Spaces(agreed.iter().copied().collect()).send(transport)?;
	let mut side = MailboxSide { mailboxes, caller };
	let answered = answer_spaces(transport, &mut side, &agreed, true)?;
	let moved = answer_blobs(transport, &mut side, &agreed, true)?;
	Ok(merged(answered.spaces, moved))
}

/// What the sync of each log did, with what its blobs' phase did added.
pub(crate) fn merged(mut synced: Vec<SpaceSynced>, moved: Vec<SpaceSynced>) -> Vec<SpaceSynced> {
	for more in moved {
		if let Some(log) = synced.iter_mut().find(|log| log.space == more.space) {
			add(&mut log.sent, &more.sent);
			add(&mut log.received, &more.received);
		} else {
			synced.push(more);
		}
	}
	synced
}

const fn add(counts: &mut Counts, more: &Counts) {
	counts.changes += more.changes;
	counts.keys += more.keys;
	counts.blobs += more.blobs;
	counts.blob_bytes += more.blob_bytes;
}

/// A mailbox's store, with the replica that uses it, as the code that replicas share reads
/// and writes it.
struct MailboxSide<'m, M> {
	mailboxes: &'m mut M,
	caller: &'m Caller,
}

impl<M: Mailboxes> Side for MailboxSide<'_, M> {
	fn prepare(&mut self, _: SpaceId) -> Result<(), SyncError> {
		// A mailbox keeps no account of copies of its own.
		Ok(())
	}

	fn listed(&mut self, log: SpaceId) -> Result<Listed, SyncError> {
		self.mailboxes
			.listed(self.caller, log)
			.map_err(SyncError::holder)
	}

	fn key(&mut self, log: SpaceId, item: &[u8; 32]) -> Result<Option<Holding>, SyncError> {
		self.mailboxes
			.key(self.caller, log, item)
			.map_err(SyncError::holder)
	}

	fn sends(&mut self, _: SpaceId, _: &Holding) -> Result<bool, SyncError> {
		Ok(true)
	}

	fn parcel(
		&mut self,
		log: SpaceId,
		id: ChangeId,
		complete: bool,
	) -> Result<Option<Parcel>, SyncError> {
		self.mailboxes
			.parcel(self.caller, log, id, complete)
			.map_err(SyncError::holder)
	}

	fn sends_changes(&mut self, _: SpaceId, _: &[ChangeId]) -> Result<(), SyncError> {
		Ok(())
	}

	fn account(&mut self, log: SpaceId, id: &Hash) -> Result<Option<Vec<u8>>, SyncError> {
		self.mailboxes
			.page(self.caller, log, id)
			.map_err(SyncError::holder)
	}

	fn drafts(&mut self, _: SpaceId, _: &Hash) -> Result<Option<Vec<u8>>, SyncError> {
		// A mailbox keeps no records of drafts.
		Ok(None)
	}

	fn receive_change(
		&mut self,
		log: SpaceId,
		parcel: Parcel,
		does_without: bool,
	) -> Result<bool, SyncError> {
		self.mailboxes
			.receive_change(self.caller, log, parcel, does_without)
			.map_err(SyncError::holder)
	}

	fn receive_record_key(
		&mut self,
		log: SpaceId,
		statement: StatementId,
		key: WrappedKey,
	) -> Result<bool, SyncError> {
		self.mailboxes
			.receive_record_key(self.caller, log, statement, key)
			.map_err(SyncError::holder)
	}

	fn receive_blob_key(
		&mut self,
		log: SpaceId,
		sealed: Hash,
		key: WrappedBlobKey,
	) -> Result<bool, SyncError> {
		self.mailboxes
			.receive_blob_key(self.caller, log, sealed, key)
			.map_err(SyncError::holder)
	}

	fn receive_account(&mut self, log: SpaceId, page: Vec<u8>) -> Result<bool, SyncError> {
		self.mailboxes
			.receive_page(self.caller, log, page)
			.map_err(SyncError::holder)
	}

	fn receive_drafts(&mut self, _: SpaceId, _: Vec<u8>) -> Result<bool, SyncError> {
		Err(SyncError::protocol("a record of drafts to a mailbox"))
	}

	fn receive_blob(
		&mut self,
		_: SpaceId,
		_: Hash,
		_: u64,
		_: &mut dyn Read,
	) -> Result<bool, SyncError> {
		Err(SyncError::protocol("a blob in a sync with a mailbox"))
	}

	fn wanted_blobs(
		&mut self,
		log: SpaceId,
		asked: &BTreeSet<Hash>,
		most: usize,
	) -> Result<Vec<Hash>, SyncError> {
		self.mailboxes
			.wanted_blobs(self.caller, log, asked, most)
			.map_err(SyncError::holder)
	}

	fn sends_blobs(&mut self, _: SpaceId) -> Result<bool, SyncError> {
		Ok(true)
	}

	fn offers(&mut self, _: SpaceId) -> Result<Vec<Hash>, SyncError> {
		// A mailbox only answers.
		Ok(Vec::new())
	}

	fn settled(&mut self, _: SpaceId, _: &[Hash]) -> Result<(), SyncError> {
		Ok(())
	}

	fn blob(
		&mut self,
		log: SpaceId,
		sealed: &Hash,
	) -> Result<Option<(u64, BlobBytes<'_>)>, SyncError> {
		self.blob_from(log, sealed, 0)
	}

	fn blob_from(
		&mut self,
		log: SpaceId,
		sealed: &Hash,
		offset: u64,
	) -> Result<Option<(u64, BlobBytes<'_>)>, SyncError> {
		self.mailboxes
			.blob_from(self.caller, log, sealed, offset)
			.map_err(SyncError::holder)
	}

	fn part(&mut self, _: SpaceId, _: &Hash) -> Result<u64, SyncError> {
		// A mailbox reads no blobs.
		Ok(0)
	}

	fn takes_blobs(
		&mut self,
		log: SpaceId,
		offers: &[Offered],
	) -> Result<Vec<Option<u64>>, SyncError> {
		let offers: Vec<MailboxOffer> = offers.iter().map(mailbox_offer).collect();
		let mut taken = self
			.mailboxes
			.takes_blobs(self.caller, log, &offers)
			.map_err(SyncError::holder)?;
		taken.resize(offers.len(), None);
		Ok(taken)
	}

	fn receive_blob_from(
		&mut self,
		log: SpaceId,
		offer: &Offered,
		offset: u64,
		bytes: &mut dyn Read,
	) -> Result<bool, SyncError> {
		self.mailboxes
			.receive_blob_from(self.caller, log, &mailbox_offer(offer), offset, bytes)
			.map_err(SyncError::holder)
	}

	fn challenges(&mut self, _: SpaceId) -> Result<Vec<Challenge>, SyncError> {
		Ok(Vec::new())
	}

	fn proved(
		&mut self,
		_: SpaceId,
		_: &[Challenge],
		_: &[Option<[u8; 32]>],
	) -> Result<(), SyncError> {
		Ok(())
	}

	fn prove(
		&mut self,
		_: SpaceId,
		challenges: &[Challenge],
	) -> Result<Vec<Option<[u8; 32]>>, SyncError> {
		Ok(vec![None; challenges.len()])
	}

	fn finish_space(&mut self, log: SpaceId, _: bool) -> Result<(), SyncError> {
		self.mailboxes
			.finish_log(self.caller, log)
			.map_err(SyncError::holder)
	}

	fn pause(&mut self) -> Result<(), SyncError> {
		self.mailboxes.pause().map_err(SyncError::holder)
	}
}

/// An offer as a mailbox's store takes it: labelled, as the protocol checked.
fn mailbox_offer(offer: &Offered) -> MailboxOffer {
	MailboxOffer {
		sealed: offer.sealed,
		size: offer.size,
		kept: offer.kept.unwrap_or(false),
	}
}

#[cfg(test)]
mod tests {
	use nibkeep_crypto::SigningKey;

	use super::*;
	use crate::TransportError;
	use crate::blob::{BlobMessage, receive_hello};
	use crate::mailbox::MemoryMailboxes;
	use crate::session::hello_of;

	/// A side of a connection, as the side that a hello comes to sees it, and that hello.
	#[derive(Clone, PartialEq, Eq)]
	struct Connection {
		binding: [u8; 32],
		peer: [u8; 32],
		own: [u8; 32],
		hello: Vec<u8>,
	}

	impl Transport for Connection {
		fn send(&mut self, _: &[u8]) -> Result<(), TransportError> {
			Ok(())
		}

		fn receive(&mut self) -> Result<Vec<u8>, TransportError> {
			Ok(self.hello.clone())
		}

		fn binding(&self) -> [u8; 32] {
			self.binding
		}

		fn own_endpoint(&self) -> [u8; 32] {
			self.own
		}

		fn peer_endpoint(&self) -> [u8; 32] {
			self.peer
		}
	}

	/// What a signature is made for, and as what.
	#[derive(Clone, Copy, Debug, PartialEq, Eq)]
	enum As {
		Hello,
		RecoveryHello,
		RecoveryJoin,
	}

	impl As {
		fn sign(
			self,
			key: &SigningKey,
			on: &Connection,
			(new, mailbox): (KeyId, MailboxId),
		) -> Ed25519Signature {
			let hello = hello_message(&on.binding, &on.peer, &on.own);
			match self {
				Self::Hello => key.sign_ed25519(HELLO, &hello),
				Self::RecoveryHello => key.sign_ed25519(RECOVERY_HELLO, &hello),
				Self::RecoveryJoin => key.sign_ed25519(
					RECOVERY_JOIN,
					&recovery_join_message(&on.binding, &on.peer, &on.own, &new, mailbox),
				),
			}
		}
	}

	#[test]
	fn a_connection_waits_for_requests_for_so_long_all_told() {
		let second = Duration::from_secs(1);
		let waits = |spent| wait_for_request(spent).ok();
		assert_eq!(waits(Duration::ZERO), Some(REQUEST_WAIT));
		assert_eq!(waits(REQUESTS_TIME.saturating_sub(second)), Some(second));
		assert_eq!(waits(REQUESTS_TIME), Some(Duration::ZERO));
		assert_eq!(waits(REQUESTS_TIME + second), None);
	}

	/// Every hello, signed for one connection and sent on each that differs from it in the
	/// binding, in an endpoint or in which side is which, and signed as each other hello: it
	/// checks only as what it was signed as, where it was signed for.
	#[test]
	fn a_hello_checks_only_in_its_connection_and_as_what_it_is() {
		let key = SigningKey::from_bytes(&[1; 32]);
		let new = SigningKey::from_bytes(&[2; 32]);
		let mailbox = MailboxId::from_random_bytes([3; 16]);
		let named = (new.id(), mailbox);
		let here = Connection {
			binding: [4; 32],
			peer: [5; 32],
			own: [6; 32],
			hello: Vec::new(),
		};
		let mut elsewhere = vec![Connection {
			peer: here.own,
			own: here.peer,
			..here.clone()
		}];
		for changed in 0..8_u8 {
			let other = |bit: u8, is: [u8; 32]| if changed & bit == 0 { is } else { [7; 32] };
			elsewhere.push(Connection {
				binding: other(1, here.binding),
				peer: other(2, here.peer),
				own: other(4, here.own),
				hello: Vec::new(),
			});
		}
		for on in elsewhere {
			for signed_as in [As::Hello, As::RecoveryHello, As::RecoveryJoin] {
				let signature = || signed_as.sign(&key, &here, named);
				let checks = |kind: As| on == here && signed_as == kind;
				let short = key.short_key();
				let sync = SyncMessage::Hello(Box::new(short), signature(), Vec::new()).encode();
				assert_eq!(hello_of(&sync, &on).is_ok(), checks(As::Hello), "sync");
				let mut blobs = Connection {
					hello: BlobMessage::Hello(Box::new(short), signature()).encode(),
					..on.clone()
				};
				assert_eq!(
					receive_hello(&mut blobs).is_ok(),
					checks(As::Hello),
					"blobs"
				);
				let to_mailbox = checked(&on, &short, &signature(), mailbox);
				assert_eq!(to_mailbox.is_ok(), checks(As::Hello), "mailbox");
				// A recovery key that opens no mailbox is refused only once it checked.
				let mut mailboxes = MemoryMailboxes::new();
				let found = find(&on, &mut mailboxes, &short, &signature());
				let of_a_hello = matches!(
					found,
					Err(SyncError::NotAllowed(
						"a recovery key that opens no mailbox"
					))
				);
				assert_eq!(of_a_hello, checks(As::RecoveryHello), "recovery hello");
				// The new device's own signature is for the connection that it comes on.
				let joining = RecoveryHello {
					key: new.short_key(),
					signature: As::Hello.sign(&new, &on, named),
					recovery: short,
					recovery_signature: signature(),
					mailbox,
				};
				let joins = recovering(&on, &joining).is_ok();
				assert_eq!(joins, checks(As::RecoveryJoin), "recovery join");
			}
		}
	}

	#[test]
	fn a_recovery_code_joins_only_the_device_and_the_mailbox_that_it_signed() {
		let (code, new, other) = (
			SigningKey::from_bytes(&[1; 32]),
			SigningKey::from_bytes(&[2; 32]),
			SigningKey::from_bytes(&[3; 32]),
		);
		let mailboxes = [4, 5].map(|byte| MailboxId::from_random_bytes([byte; 16]));
		let on = Connection {
			binding: [6; 32],
			peer: [7; 32],
			own: [8; 32],
			hello: Vec::new(),
		};
		let signed_for = (new.id(), mailboxes[0]);
		for device in [&new, &other] {
			for mailbox in mailboxes {
				let hello = RecoveryHello {
					key: device.short_key(),
					signature: As::Hello.sign(device, &on, (device.id(), mailbox)),
					recovery: code.short_key(),
					recovery_signature: As::RecoveryJoin.sign(&code, &on, signed_for),
					mailbox,
				};
				assert_eq!(
					recovering(&on, &hello).is_ok(),
					(device.id(), mailbox) == signed_for
				);
			}
		}
	}
}
