//! A sync between two replicas, over a transport: who they are, which spaces they share,
//! and for each space, what one holds and the other lacks ([Sync](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/sync.md#3-syncing)).

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read};

use nibkeep_base::cbor::{self, Value};
use nibkeep_base::{Hash, MailboxId, SpaceId, StatementId};
use nibkeep_crypto::{Ed25519Signature, ShortKey};
use nibkeep_governance::RecoveryListing;
use nibkeep_log::{ChangeId, Parcel, WrappedBlobKey, WrappedKey};

use crate::message::{Item, SyncMessage};
use crate::reconcile::{Lacked, Reconciling};
use crate::side::{Side, WithPeer};
use crate::{CHALLENGES_AT_ONCE, Challenge, Holding, SyncError, Transport};

/// The context of the signature that proves who a side is.
pub(crate) const HELLO: &str = "nibkeep sync hello";

/// How many items one message asks for: their IDs take 2 MiB.
pub(crate) const WANTED_AT_ONCE: usize = 65_536;

/// How many bytes of a blob one message carries.
const BLOB_CHUNK: usize = 1024 * 1024;

/// The bytes of a sealed blob, as a replica reads them.
pub type BlobBytes<'a> = Box<dyn Read + 'a>;

/// The bytes of a blob past its first `skip`, which are read and dropped first.
struct Skipping<'a> {
	bytes: BlobBytes<'a>,
	skip: u64,
}

impl Read for Skipping<'_> {
	fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
		if self.skip > 0 {
			let skipped = io::copy(&mut (&mut self.bytes).take(self.skip), &mut io::sink())?;
			if skipped < self.skip {
				self.skip = 0;
				return Ok(0);
			}
			self.skip = 0;
		}
		self.bytes.read(out)
	}
}

/// What a replica syncs with: another replica, known by the key that its hello proved, or a
/// mailbox on a relay, which holds no key ([Mailboxes]). A replica syncs with a mailbox as with
/// a replica that keeps no account of copies: it sends it every item, asks it for every
/// sealed blob that it keeps and lacks, and puts no challenges to it.
///
/// [Mailboxes]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/mailbox.md
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[expect(
	clippy::large_enum_variant,
	reason = "made once for each sync, and passed by reference"
)]
pub enum Peer {
	/// A replica, by the key that its hello proved.
	Replica(ShortKey),
	/// A mailbox, by its ID.
	Mailbox(MailboxId),
}

impl Peer {
	/// The replica's key, if the peer is a replica.
	#[must_use]
	pub const fn replica(&self) -> Option<&ShortKey> {
		match self {
			Self::Replica(key) => Some(key),
			Self::Mailbox(_) => None,
		}
	}
}

/// A replica's data, as a sync reads and changes it. Each method works on one space.
///
/// The methods that take a [`Peer`] are those that a sync with a mailbox calls too; the
/// others are about replicas alone.
pub trait Holder {
	/// Why reading or writing the data failed.
	type Error: std::error::Error + Send + Sync + 'static;

	/// The replica's key, in the short form that its hello names.
	fn short_key(&self) -> ShortKey;

	/// Signs a message with the Ed25519 half of the replica's signing key, as its hello is.
	fn sign_ed25519(&self, context: &'static str, message: &[u8]) -> Ed25519Signature;

	/// The spaces the replica holds in which `peer` is a replica that it syncs with, sorted
	/// by ID: also those in which [`Holder::introduced`] took a listing of `peer`'s.
	///
	/// # Errors
	///
	/// Returns an error if the data cannot be read.
	fn spaces_with(&self, peer: &ShortKey) -> Result<Vec<SpaceId>, Self::Error>;

	/// The listings of the replica's own key by a recovery code, which it sends in its hello
	/// as the initiator, so that a peer that does not know its key yet syncs with it: for the
	/// replica whose endpoint ID is `peer`, which it connected to, one for each space or group
	/// that lists it so and that it shares with that replica, which holds those IDs already;
	/// at most [`crate::MOST_INTRODUCTIONS`]. None by default.
	///
	/// # Errors
	///
	/// Returns an error if the data cannot be read.
	fn introductions(&self, peer: &[u8; 32]) -> Result<Vec<RecoveryListing>, Self::Error> {
		let _ = peer;
		Ok(Vec::new())
	}

	/// Takes the listings by a recovery code that `peer` sent in its hello, none if it sent
	/// none, before [`Holder::spaces_with`], for this sync alone: a space or group for which
	/// the replica holds a code that counts, which signed the listing of `peer`'s key there,
	/// it syncs with `peer` as with its replicas, which brings the change that lists `peer`.
	/// Takes none by default.
	///
	/// # Errors
	///
	/// Returns an error if the data cannot be read.
	fn introduced(
		&mut self,
		peer: &ShortKey,
		listings: &[RecoveryListing],
	) -> Result<(), Self::Error> {
		let _ = (peer, listings);
		Ok(())
	}

	/// Learns which spaces this side and `peer` sync, before the first of them, and again
	/// before their blobs move through `nibkeep/blob/1`, whose responder learns of all that it
	/// shares with `peer`. Never asked with a mailbox. By default it does nothing.
	///
	/// # Errors
	///
	/// Returns an error if the data cannot be read.
	fn agreed(&mut self, peer: &ShortKey, spaces: &BTreeSet<SpaceId>) -> Result<(), Self::Error> {
		let _ = (peer, spaces);
		Ok(())
	}

	/// Readies a space for its sync, before [`Holder::holdings`]: a replica brings its own
	/// account of what it holds up to date here, and its records of drafts. One that keeps
	/// neither has nothing to do.
	///
	/// # Errors
	///
	/// Returns an error if the data cannot be read or written.
	fn prepare(&mut self, space: SpaceId) -> Result<(), Self::Error> {
		let _ = space;
		Ok(())
	}

	/// These spaces, sorted by ID, in the order in which this replica syncs them as the
	/// initiator: a group before each space and group that it is in, as their changes name
	/// changes of the group's, which take effect there only where they are held. The order
	/// given by default.
	///
	/// # Errors
	///
	/// Returns an error if the data cannot be read.
	fn in_turn(&self, spaces: Vec<SpaceId>) -> Result<Vec<SpaceId>, Self::Error> {
		Ok(spaces)
	}

	/// Everything a space holds, for reconciling.
	///
	/// # Errors
	///
	/// Returns an error if the data cannot be read.
	fn holdings(&self, space: SpaceId) -> Result<Vec<Holding>, Self::Error>;

	/// Whether to send `peer` an item of a space that it lacks: every item, but to a peer that
	/// the space no longer gives what is added, as a member's replica that was removed, only
	/// what it may still get. What is not sent is still reconciled, so that neither side asks
	/// for what the other holds already. A mailbox gets every item.
	///
	/// # Errors
	///
	/// Returns an error if the data cannot be read.
	fn sends(&self, space: SpaceId, peer: &Peer, holding: &Holding) -> Result<bool, Self::Error> {
		let _ = (space, peer, holding);
		Ok(true)
	}

	/// The sealed blobs of a space that the replica asks `peer` for, at most `most` of them:
	/// those it keeps and lacks, of which `peer`'s account lists a copy, or all of them if it
	/// keeps no account of `peer` in the space, as of a mailbox, and the parts of records of
	/// drafts that it lacks; none of `asked`, which it asked `peer` for before in this sync of
	/// the space. Asked once what came of the space is saved.
	///
	/// # Errors
	///
	/// Returns an error if the data cannot be read.
	fn wanted_blobs(
		&mut self,
		space: SpaceId,
		peer: &Peer,
		asked: &BTreeSet<Hash>,
		most: usize,
	) -> Result<Vec<Hash>, Self::Error>;

	/// Whether to send `peer` the sealed blobs of a space that it asks for: every one, but
	/// none to a peer that the space no longer gives what is added. A mailbox gets every one.
	///
	/// # Errors
	///
	/// Returns an error if the data cannot be read.
	fn sends_blobs(&self, space: SpaceId, peer: &Peer) -> Result<bool, Self::Error> {
		let _ = (space, peer);
		Ok(true)
	}

	/// The challenges to put to `peer` of a space's sealed blobs, which it is to prove that it
	/// holds now: of the copies that this replica is about to remove, for which a copy on the
	/// peer's disk is to stand, at most [`CHALLENGES_AT_ONCE`], as a sync puts no more to it
	/// in a space. None by default. Asked as the initiator, once the blobs asked for came.
	///
	/// # Errors
	///
	/// Returns an error if the data cannot be read.
	fn challenges(
		&mut self,
		space: SpaceId,
		peer: &ShortKey,
	) -> Result<Vec<Challenge>, Self::Error> {
		let _ = (space, peer);
		Ok(Vec::new())
	}

	/// Takes `peer`'s answers to the challenges put to it, in their order: `None` for a
	/// blob that it did not prove.
	///
	/// # Errors
	///
	/// Returns an error if the data cannot be read or written.
	fn proved(
		&mut self,
		space: SpaceId,
		peer: &ShortKey,
		challenges: &[Challenge],
		answers: &[Option<[u8; 32]>],
	) -> Result<(), Self::Error> {
		let _ = (space, peer, challenges, answers);
		Ok(())
	}

	/// Answers the challenges that `peer` puts to this replica, in their order: for each
	/// sealed blob of the space that it holds and is not removing, once it has recorded that
	/// it holds the blob for a while, the answer that [`Challenge::answer`] gives from its
	/// bytes; `None` for the others. Answers none by default.
	///
	/// # Errors
	///
	/// Returns an error if the data cannot be read or written.
	fn prove(
		&mut self,
		space: SpaceId,
		peer: &ShortKey,
		challenges: &[Challenge],
	) -> Result<Vec<Option<[u8; 32]>>, Self::Error> {
		let _ = (space, peer);
		Ok(vec![None; challenges.len()])
	}

	/// An accepted change with its sealed payload, its recipe and its wrapped keys, as far as
	/// the replica has them and sends them to `peer`.
	///
	/// # Errors
	///
	/// Returns an error if the data cannot be read.
	fn parcel(
		&self,
		space: SpaceId,
		peer: &Peer,
		id: ChangeId,
	) -> Result<Option<Parcel>, Self::Error>;

	/// Which of these changes, which are about to go to another side in this order, parents
	/// first, go behind the others, each with how far: those of a higher number come later, and
	/// one without has 0. What builds on a change may have no lower number. None by default.
	///
	/// # Errors
	///
	/// Returns an error if the data cannot be read.
	fn behind(
		&self,
		space: SpaceId,
		changes: &[ChangeId],
	) -> Result<BTreeMap<ChangeId, usize>, Self::Error> {
		let _ = (space, changes);
		Ok(BTreeMap::new())
	}

	/// Notes that these changes of a space are about to go to a mailbox: those that it lacks,
	/// before the first is sent. A replica remembers here the sealed blobs that it is to offer
	/// the mailbox besides those that the mailbox asks for ([`Holder::offers`]), as it does not
	/// send the changes again. Nothing to do by default.
	///
	/// # Errors
	///
	/// Returns an error if the data cannot be read or written.
	fn sends_changes(
		&mut self,
		space: SpaceId,
		mailbox: MailboxId,
		changes: &[ChangeId],
	) -> Result<(), Self::Error> {
		let _ = (space, mailbox, changes);
		Ok(())
	}

	/// The sealed blobs of a space that the replica offers a mailbox besides those that the
	/// mailbox asked for, until [`Holder::settled`] names them: such as those that the recipe
	/// of a version names, which went from the mailbox as temporary files. None by default.
	///
	/// # Errors
	///
	/// Returns an error if the data cannot be read.
	fn offers(&mut self, space: SpaceId, mailbox: MailboxId) -> Result<Vec<Hash>, Self::Error> {
		let _ = (space, mailbox);
		Ok(Vec::new())
	}

	/// Notes the sealed blobs of a space whose offer to a mailbox is settled: the mailbox holds
	/// each now, or this replica holds it no longer. One that the mailbox did not take is not
	/// among them, as it may take it later: once it has room, or the replica may upload again.
	/// Nothing to do by default.
	///
	/// # Errors
	///
	/// Returns an error if the data cannot be written.
	fn settled(
		&mut self,
		space: SpaceId,
		mailbox: MailboxId,
		blobs: &[Hash],
	) -> Result<(), Self::Error> {
		let _ = (space, mailbox, blobs);
		Ok(())
	}

	/// A sealed blob that the replica holds, with its size in bytes.
	///
	/// # Errors
	///
	/// Returns an error if the data cannot be read.
	fn blob(
		&self,
		space: SpaceId,
		sealed: &Hash,
	) -> Result<Option<(u64, BlobBytes<'_>)>, Self::Error>;

	/// Takes a change from the other side, `peer`, and returns whether it kept anything of it.
	/// One that the log rejects, or has already, or that the replica takes nothing like from
	/// that peer, is dropped, and is no error. A mailbox passes on others' changes, which the
	/// replica takes as from anyone.
	///
	/// # Errors
	///
	/// Returns an error if the data cannot be written.
	fn receive_change(
		&mut self,
		space: SpaceId,
		peer: &Peer,
		parcel: Parcel,
	) -> Result<bool, Self::Error>;

	/// Takes a wrapped record key from the other replica, and returns whether it kept it.
	///
	/// # Errors
	///
	/// Returns an error if the data cannot be written.
	fn receive_record_key(
		&mut self,
		space: SpaceId,
		statement: StatementId,
		key: WrappedKey,
	) -> Result<bool, Self::Error>;

	/// Takes a wrapped blob key from the other replica, and returns whether it kept it.
	///
	/// # Errors
	///
	/// Returns an error if the data cannot be written.
	fn receive_blob_key(
		&mut self,
		space: SpaceId,
		sealed: Hash,
		key: WrappedBlobKey,
	) -> Result<bool, Self::Error>;

	/// Takes a sealed blob of `size` bytes from the other replica, and returns whether it
	/// kept it: only if its bytes have the sealed hash, and the replica wants it, such as
	/// one whose key it holds. It need not read all of `bytes`, and should read none of a
	/// blob it does not want.
	///
	/// # Errors
	///
	/// Returns an error if the data cannot be written, or reading `bytes` fails.
	fn receive_blob(
		&mut self,
		space: SpaceId,
		sealed: Hash,
		size: u64,
		bytes: &mut dyn Read,
	) -> Result<bool, Self::Error>;

	/// A sealed blob that the replica holds, with its whole size in bytes, read from byte
	/// `offset` on, for `nibkeep/blob/1`; `None` as for [`Holder::blob`]. By default, the
	/// bytes of [`Holder::blob`] past the first `offset`.
	///
	/// # Errors
	///
	/// Returns an error if the data cannot be read.
	fn blob_from(
		&self,
		space: SpaceId,
		sealed: &Hash,
		offset: u64,
	) -> Result<Option<(u64, BlobBytes<'_>)>, Self::Error> {
		Ok(self.blob(space, sealed)?.map(|(size, bytes)| {
			let bytes: BlobBytes<'_> = Box::new(Skipping {
				bytes,
				skip: offset,
			});
			(size, bytes)
		}))
	}

	/// How many bytes of a sealed blob the replica holds as a part of it, which a transfer
	/// through `nibkeep/blob/1` left when it stopped, and from whose end it reads the rest;
	/// 0 by default.
	///
	/// # Errors
	///
	/// Returns an error if the data cannot be read.
	fn part(&self, space: SpaceId, sealed: &Hash) -> Result<u64, Self::Error> {
		let _ = (space, sealed);
		Ok(0)
	}

	/// Which of the sealed blobs of a space that `peer` offers through `nibkeep/blob/1`,
	/// each with its size, the replica takes, in their order: for each, the offset from which
	/// it takes it, the length of the part of it that it holds or 0, or `None` if it does not
	/// take it. It takes only those it would ask `peer` for in a sync, with room for the
	/// bytes it lacks, and none whose part another connection writes. Takes none by default.
	///
	/// # Errors
	///
	/// Returns an error if the data cannot be read.
	fn takes_blobs(
		&mut self,
		space: SpaceId,
		peer: &ShortKey,
		offers: &[(Hash, u64)],
	) -> Result<Vec<Option<u64>>, Self::Error> {
		let _ = (space, peer);
		Ok(vec![None; offers.len()])
	}

	/// Takes the bytes of a sealed blob of `size` bytes from byte `offset` to its end, from
	/// the other replica through `nibkeep/blob/1`, and returns whether it now holds the
	/// blob: as [`Holder::receive_blob`], but writing them after the part of the blob that it
	/// holds, which they go on from, so that a transfer that stops goes on later. It need not
	/// read all of `bytes`. By default, takes a blob from its start as
	/// [`Holder::receive_blob`] does, and nothing from another offset.
	///
	/// # Errors
	///
	/// Returns an error if the data cannot be written, or reading `bytes` fails.
	fn receive_blob_from(
		&mut self,
		space: SpaceId,
		sealed: Hash,
		(size, offset): (u64, u64),
		bytes: &mut dyn Read,
	) -> Result<bool, Self::Error> {
		if offset == 0 {
			self.receive_blob(space, sealed, size, bytes)
		} else {
			Ok(false)
		}
	}

	/// The encoding of a page of an account that the replica keeps, by the hash of its
	/// encoding; `None` if it no longer keeps it.
	///
	/// # Errors
	///
	/// Returns an error if the data cannot be read.
	fn account(&self, space: SpaceId, id: &Hash) -> Result<Option<Vec<u8>>, Self::Error> {
		let _ = (space, id);
		Ok(None)
	}

	/// Takes a page of an account from the other replica, and returns whether it kept it:
	/// only a page that its author signed, of a replica of the space, and later than the
	/// one of that page that it keeps.
	///
	/// # Errors
	///
	/// Returns an error if the data cannot be written.
	fn receive_account(&mut self, space: SpaceId, page: Vec<u8>) -> Result<bool, Self::Error> {
		let _ = (space, page);
		Ok(false)
	}

	/// The encoding of a record of drafts that the replica keeps, by the hash of its encoding;
	/// `None` if it no longer keeps it.
	///
	/// # Errors
	///
	/// Returns an error if the data cannot be read.
	fn drafts(&self, space: SpaceId, id: &Hash) -> Result<Option<Vec<u8>>, Self::Error> {
		let _ = (space, id);
		Ok(None)
	}

	/// Takes a record of drafts from the other replica, and returns whether it kept it: only
	/// in the personal space, one that its author signed, a replica of the user's, and later
	/// than the one that it keeps of the same drafts.
	///
	/// # Errors
	///
	/// Returns an error if the data cannot be written.
	fn receive_drafts(&mut self, space: SpaceId, record: Vec<u8>) -> Result<bool, Self::Error> {
		let _ = (space, record);
		Ok(false)
	}

	/// Saves what was received of a space, after its last item. With `blobs_follow`, blobs of
	/// the space are still to come, through `nibkeep/blob/1` or in a mailbox's next phase:
	/// what the replica does as a space's sync ends then waits for them, and this is called
	/// again after them, also where none came.
	///
	/// # Errors
	///
	/// Returns an error if the data cannot be written.
	fn finish_space(&mut self, space: SpaceId, blobs_follow: bool) -> Result<(), Self::Error>;

	/// Saves what it holds unsaved of what it received, as the sync is about to wait for the
	/// other replica, or to send it items: a replica that saves received items together
	/// does not keep them waiting on the network. One that saves each item as it comes has
	/// nothing to do.
	///
	/// # Errors
	///
	/// Returns an error if the data cannot be written.
	fn pause(&mut self) -> Result<(), Self::Error> {
		Ok(())
	}
}

/// How many things of a space went one way.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
	/// Changes, with their payloads and keys.
	pub changes: usize,
	/// Wrapped record keys and wrapped blob keys.
	pub keys: usize,
	/// Sealed blobs.
	pub blobs: usize,
	/// The bytes of the sealed blobs.
	pub blob_bytes: u64,
}

impl Counts {
	/// Whether nothing went.
	#[must_use]
	pub fn is_empty(&self) -> bool {
		*self == Self::default()
	}
}

/// What a space's sync sent and received.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpaceSynced {
	/// The space.
	pub space: SpaceId,
	/// What this side sent.
	pub sent: Counts,
	/// What this side received.
	pub received: Counts,
}

/// What a sync did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Synced {
	/// The other replica's key, in the short form that its hello names.
	pub peer: ShortKey,
	/// The spaces synced, in order.
	pub spaces: Vec<SpaceSynced>,
	/// For each space whose sync left blobs to `nibkeep/blob/1`, as [`initiate_apart`] does,
	/// the sealed blobs that the responder asked for there, in order; empty otherwise.
	pub left: Vec<(SpaceId, Vec<Hash>)>,
	/// Whether the sync left blobs to move through `nibkeep/blob/1`, with which the
	/// initiator connects once it ended ([`crate::initiate_blobs`]): as the initiator said
	/// with an empty ask in a space.
	pub blobs_follow: bool,
}

/// Syncs with the replica at the other end of `transport`, as the side that connected.
///
/// # Errors
///
/// Returns an error if the connection fails, the other side breaks the protocol or ends
/// the connection, is no replica that this one syncs with, or the data cannot be read or
/// written. What was received of a space before is kept.
pub fn initiate<T: Transport, H: Holder>(
	transport: &mut T,
	holder: &mut H,
) -> Result<Synced, SyncError> {
	let result = initiate_with(transport, holder, false);
	if let Err(error) = &result {
		end(transport, error);
	}
	result
}

/// Syncs as [`initiate`] does, but leaves the sealed blobs to `nibkeep/blob/1`
/// ([`crate::initiate_blobs`]), which goes on from where a transfer stopped: it asks for
/// none, and notes in [`Synced::left`] those that the responder asks for, sending none
/// ([Sync: blobs apart]).
///
/// [Sync: blobs apart]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/sync.md#3-syncing
///
/// # Errors
///
/// As [`initiate`].
pub fn initiate_apart<T: Transport, H: Holder>(
	transport: &mut T,
	holder: &mut H,
) -> Result<Synced, SyncError> {
	let result = initiate_with(transport, holder, true);
	if let Err(error) = &result {
		end(transport, error);
	}
	result
}

/// Syncs with the replica at the other end of `transport`, as the side that was connected
/// to.
///
/// # Errors
///
/// As [`initiate`].
pub fn respond<T: Transport, H: Holder>(
	transport: &mut T,
	holder: &mut H,
) -> Result<Synced, SyncError> {
	let result = respond_with(transport, holder);
	if let Err(error) = &result {
		end(transport, error);
	}
	result
}

/// Tells the other side why this side ends the connection, unless the other side ended it
/// or the connection failed.
pub(crate) fn end(transport: &mut impl Transport, error: &SyncError) {
	if let Some(reason) = error.reason() {
		let _ = SyncMessage::End(reason).send(transport);
	}
}

/// What a side signs to prove who it is: `[binding, own endpoint, peer's endpoint]`.
pub(crate) fn hello_message(binding: &[u8; 32], own: &[u8; 32], peer: &[u8; 32]) -> Vec<u8> {
	cbor::encode(&Value::Array(vec![
		Value::Bytes(binding.to_vec()),
		Value::Bytes(own.to_vec()),
		Value::Bytes(peer.to_vec()),
	]))
}

/// Sends this side's hello, with `listings`, the initiator's listings by a recovery code.
fn send_hello(
	transport: &mut impl Transport,
	holder: &impl Holder,
	listings: Vec<RecoveryListing>,
) -> Result<(), SyncError> {
	let message = hello_message(
		&transport.binding(),
		&transport.own_endpoint(),
		&transport.peer_endpoint(),
	);
	SyncMessage::Hello(
		Box::new(holder.short_key()),
		holder.sign_ed25519(HELLO, &message),
		listings,
	)
	.send(transport)
}

/// Waits for the other side's hello, and returns its key if its signature checks, with the
/// listings by a recovery code that it carries.
fn receive_hello(
	transport: &mut impl Transport,
) -> Result<(ShortKey, Vec<RecoveryListing>), SyncError> {
	match SyncMessage::decode_first(&transport.receive()?)? {
		SyncMessage::End(reason) => Err(SyncError::Ended(reason)),
		message => checked_hello(message, transport),
	}
}

/// Who sent `message`, the first that the other side sent on `transport`, as the side that
/// connected: its key, if the message is a hello whose signature checks, with the listings
/// by a recovery code that it carries. So a side that takes connections can tell whether it
/// answers one before it does anything else, such as open its library.
///
/// # Errors
///
/// Returns an error if the message is no hello, or its signature does not check.
pub fn hello_of(
	message: &[u8],
	transport: &impl Transport,
) -> Result<(ShortKey, Vec<RecoveryListing>), SyncError> {
	checked_hello(SyncMessage::decode_first(message)?, transport)
}

/// The key of a hello whose signature checks, and its listings.
fn checked_hello(
	message: SyncMessage,
	transport: &impl Transport,
) -> Result<(ShortKey, Vec<RecoveryListing>), SyncError> {
	let SyncMessage::Hello(key, signature, listings) = message else {
		return Err(SyncError::protocol("expected a hello"));
	};
	let message = hello_message(
		&transport.binding(),
		&transport.peer_endpoint(),
		&transport.own_endpoint(),
	);
	key.verify(HELLO, &message, &signature)
		.map_err(|_| SyncError::protocol("a hello whose signature does not check"))?;
	Ok((*key, listings))
}

fn initiate_with<T: Transport, H: Holder>(
	transport: &mut T,
	holder: &mut H,
	apart: bool,
) -> Result<Synced, SyncError> {
	let mut introductions = holder
		.introductions(&transport.peer_endpoint())
		.map_err(SyncError::holder)?;
	introductions.truncate(crate::MOST_INTRODUCTIONS);
	send_hello(transport, holder, introductions)?;
	let (peer, listings) = receive_hello(transport)?;
	// The responder knows the initiator by then, as it would not answer otherwise.
	if !listings.is_empty() {
		return Err(SyncError::protocol("a responder's hello with listings"));
	}
	let offered = holder.spaces_with(&peer).map_err(SyncError::holder)?;
	if offered.is_empty() {
		return Err(SyncError::NotAReplica);
	}
	let agreed = agree_on_spaces(transport, offered)?;
	(holder.agreed(&peer, &agreed.iter().copied().collect())).map_err(SyncError::holder)?;
	let mode = if apart { Mode::Apart } else { Mode::Plain };
	let mut side = WithPeer {
		holder,
		peer: Peer::Replica(peer),
	};
	let initiated = sync_spaces(transport, &mut side, agreed, |_| mode)?;
	Ok(Synced {
		peer,
		spaces: initiated.spaces,
		left: initiated.left,
		blobs_follow: initiated.blobs_follow,
	})
}

/// Offers the spaces to sync, as the initiator, and returns those that the responder agreed
/// to, which must be among them, in order.
pub(crate) fn agree_on_spaces<T: Transport>(
	transport: &mut T,
	offered: Vec<SpaceId>,
) -> Result<Vec<SpaceId>, SyncError> {
	SyncMessage::Spaces(offered.clone()).send(transport)?;
	let SyncMessage::Spaces(agreed) = SyncMessage::receive(transport)? else {
		return Err(SyncError::protocol("expected the spaces"));
	};
	let offered: BTreeSet<SpaceId> = offered.into_iter().collect();
	if !agreed.iter().all(|space| offered.contains(space))
		|| !agreed.windows(2).all(|pair| pair[0] < pair[1])
	{
		return Err(SyncError::protocol("spaces that were not offered"));
	}
	Ok(agreed)
}

/// What the sealed blobs of each space a sync syncs, as its initiator: in the sync, or apart,
/// through `nibkeep/blob/1` once it ended, or in the next phase of a connection to a mailbox.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
	/// Blobs move in the sync.
	Plain,
	/// Blobs move through `nibkeep/blob/1`, which an empty ask in a space announces.
	Apart,
	/// The peer is a mailbox: blobs move in the next phase, which nothing announces, and the
	/// mailbox is put no challenges.
	Mailbox,
	/// The peer is a mailbox that takes nothing in this space, as one whose plan ended, or
	/// that this side gives nothing of it: as [`Mode::Mailbox`], but the initiator sends it no
	/// item, and offers it no blob that it asks for.
	Taking,
}

/// What an initiator's sync of its spaces did.
pub(crate) struct Initiated {
	/// What each space's sync did, in order.
	pub(crate) spaces: Vec<SpaceSynced>,
	/// The blobs that the responder asked for in each space whose blobs move apart.
	pub(crate) left: Vec<(SpaceId, Vec<Hash>)>,
	/// Whether any blob is to move through `nibkeep/blob/1`.
	pub(crate) blobs_follow: bool,
}

/// Syncs the spaces agreed on, one after the other, in the order that [`Side::in_turn`] gives
/// them, each in its `mode`, as the initiator, then ends the sync.
pub(crate) fn sync_spaces<T: Transport, S: Side>(
	transport: &mut T,
	holder: &mut S,
	agreed: Vec<SpaceId>,
	mode: impl Fn(SpaceId) -> Mode,
) -> Result<Initiated, SyncError> {
	let mut spaces = Vec::new();
	let mut left = Vec::new();
	let mut blobs_follow = false;
	for space in holder.in_turn(agreed)? {
		let (synced, asked, follows) = sync_space(transport, holder, space, mode(space))?;
		spaces.push(synced);
		if !asked.is_empty() {
			left.push((space, asked));
		}
		blobs_follow |= follows;
	}
	SyncMessage::Done.send(transport)?;
	match SyncMessage::receive(transport)? {
		SyncMessage::Done => Ok(Initiated {
			spaces,
			left,
			blobs_follow,
		}),
		_ => Err(SyncError::protocol("expected the end")),
	}
}

/// Syncs one space as the initiator; apart from the sync, leaving the sealed blobs to
/// `nibkeep/blob/1` or to a mailbox's next phase, with those that the responder asked for,
/// which it returns, and whether any are to move through `nibkeep/blob/1`.
fn sync_space<T: Transport, S: Side>(
	transport: &mut T,
	holder: &mut S,
	space: SpaceId,
	mode: Mode,
) -> Result<(SpaceSynced, Vec<Hash>, bool), SyncError> {
	holder.prepare(space)?;
	let mut reconciling = Reconciling::new(holder.listed(space)?)?;
	SyncMessage::Reconcile(space, reconciling.initiate()?).send(transport)?;
	let (mut have, mut need) = (Vec::new(), Vec::new());
	loop {
		let SyncMessage::Reconcile(answered, message) = SyncMessage::receive(transport)? else {
			return Err(SyncError::protocol("expected a message of negentropy"));
		};
		if answered != space {
			return Err(SyncError::protocol(
				"a message of negentropy of another space",
			));
		}
		match reconciling.answer(&message, &mut have, &mut need)? {
			Some(next) => SyncMessage::Reconcile(space, next).send(transport)?,
			None => break,
		}
	}
	let mut synced = SpaceSynced {
		space,
		sent: Counts::default(),
		received: Counts::default(),
	};
	let mailbox = matches!(mode, Mode::Mailbox | Mode::Taking);
	if mode != Mode::Taking {
		let lacked = to_send(holder, space, reconciling.in_order(&have))?;
		send_lacked(
			transport,
			holder,
			(space, mailbox),
			lacked,
			&mut synced.sent,
		)?;
	}
	let none = BTreeSet::new();
	for wanted in need.chunks(WANTED_AT_ONCE) {
		// What came of the chunk before is saved before the other holder sends more.
		holder.pause()?;
		SyncMessage::Wanted(space, wanted.to_vec()).send(transport)?;
		receive_until_sent(
			transport,
			holder,
			(space, mailbox),
			&none,
			&mut synced.received,
		)?;
	}
	// The initiator asks for the blobs it keeps, once what came is saved, so that it knows
	// what the space's files are now, unless it leaves them apart; then the responder asks.
	if mode == Mode::Plain {
		ask_for_blobs(transport, holder, space, &mut synced.received)?;
	}
	let mut left = Vec::new();
	loop {
		// What came is saved before the responder asks, as it is before this holder asks.
		holder.pause()?;
		SyncMessage::YourAsks(space).send(transport)?;
		let SyncMessage::Asked(of, wanted) = next_message(transport, holder)? else {
			return Err(SyncError::protocol("expected the blobs asked for"));
		};
		if of != space || wanted.len() > WANTED_AT_ONCE {
			return Err(SyncError::protocol("blobs asked for out of turn"));
		}
		if mode == Mode::Plain {
			send_blobs(transport, holder, space, &wanted, &mut synced.sent)?;
		} else if mode != Mode::Taking {
			left.extend(wanted.iter().copied());
		}
		SyncMessage::Sent(space).send(transport)?;
		if wanted.len() < WANTED_AT_ONCE {
			break;
		}
	}
	// Apart, an empty ask tells the responder that blobs of the space move through blob/1,
	// which this holder connects with once the sync has ended. A mailbox's next phase needs no
	// such word.
	let follows = mode == Mode::Apart && blobs_to_move(holder, space, &left)?;
	if follows {
		holder.pause()?;
		SyncMessage::Asked(space, Vec::new()).send(transport)?;
		receive_until_sent(
			transport,
			holder,
			(space, false),
			&BTreeSet::new(),
			&mut synced.received,
		)?;
	}
	// Last, the responder proves the blobs that this holder asks it to, as this holder is about
	// to remove its own copies; never a mailbox, which proves what it holds by a request of its
	// own.
	let mut challenges = if mailbox {
		Vec::new()
	} else {
		holder.challenges(space)?
	};
	// One message of them in a space's sync, as the responder answers once.
	challenges.truncate(CHALLENGES_AT_ONCE);
	if !challenges.is_empty() {
		SyncMessage::Prove(space, challenges.clone()).send(transport)?;
		let SyncMessage::Proofs(of, answers) = next_message(transport, holder)? else {
			return Err(SyncError::protocol("expected the proofs"));
		};
		if of != space || answers.len() != challenges.len() {
			return Err(SyncError::protocol("proofs out of turn"));
		}
		holder.proved(space, &challenges, &answers)?;
	}
	holder.finish_space(space, follows || mailbox)?;
	Ok((synced, left, follows))
}

/// Whether any sealed blob of a space is to move through `nibkeep/blob/1` after a sync that
/// left them apart: one that the responder asked for, `asked`, that this side holds and
/// gives it, or one that this side keeps and lacks of those that the responder holds.
fn blobs_to_move<S: Side>(
	holder: &mut S,
	space: SpaceId,
	asked: &[Hash],
) -> Result<bool, SyncError> {
	if !asked.is_empty() && holder.sends_blobs(space)? {
		for sealed in asked {
			if holder.blob(space, sealed)?.is_some() {
				return Ok(true);
			}
		}
	}
	holder.pause()?;
	Ok(!holder.wanted_blobs(space, &BTreeSet::new(), 1)?.is_empty())
}

/// Asks, as the initiator, for the sealed blobs of a space that it keeps and lacks, and takes
/// them, once what came is saved.
fn ask_for_blobs<T: Transport, S: Side>(
	transport: &mut T,
	holder: &mut S,
	space: SpaceId,
	received: &mut Counts,
) -> Result<(), SyncError> {
	let mut asked = BTreeSet::new();
	loop {
		holder.pause()?;
		let wanted = holder.wanted_blobs(space, &asked, WANTED_AT_ONCE)?;
		if wanted.is_empty() {
			return Ok(());
		}
		let more = wanted.len() >= WANTED_AT_ONCE;
		asked.extend(wanted.iter().copied());
		SyncMessage::Asked(space, wanted).send(transport)?;
		receive_until_sent(transport, holder, (space, false), &asked, received)?;
		if !more {
			return Ok(());
		}
	}
}

/// Takes the items that the other side sends of a space until it says it sent what was
/// asked for. A blob is kept only if it is among `asked`; from a mailbox, a blob breaks the
/// protocol.
fn receive_until_sent<T: Transport, S: Side>(
	transport: &mut T,
	holder: &mut S,
	(space, mailbox): (SpaceId, bool),
	asked: &BTreeSet<Hash>,
	received: &mut Counts,
) -> Result<(), SyncError> {
	loop {
		match next_message(transport, holder)? {
			SyncMessage::Item(of, item) if of == space => {
				receive_item(transport, holder, (space, mailbox), item, asked, received)?;
			}
			SyncMessage::Sent(of) if of == space => return Ok(()),
			_ => return Err(SyncError::protocol("expected an item or the end of them")),
		}
	}
}

/// Sends the sealed blobs of a space that the other side asked for, those that this side
/// holds, unless it sends that peer no blobs.
fn send_blobs<T: Transport, S: Side>(
	transport: &mut T,
	holder: &mut S,
	space: SpaceId,
	wanted: &[Hash],
	sent: &mut Counts,
) -> Result<(), SyncError> {
	if !holder.sends_blobs(space)? {
		return Ok(());
	}
	let mut seen = BTreeSet::new();
	for sealed in wanted {
		if seen.insert(*sealed) {
			send_blob(transport, holder, space, sealed, sent)?;
		}
	}
	Ok(())
}

/// Sends a sealed blob that this side holds, with its bytes; one that it no longer holds is
/// left out.
fn send_blob<T: Transport, S: Side>(
	transport: &mut T,
	holder: &mut S,
	space: SpaceId,
	sealed: &Hash,
	sent: &mut Counts,
) -> Result<(), SyncError> {
	let Some((size, mut reader)) = holder.blob(space, sealed)? else {
		return Ok(());
	};
	SyncMessage::Item(space, Item::Blob(*sealed, size)).send(transport)?;
	send_bytes(transport, &mut reader, size)?;
	sent.blobs += 1;
	sent.blob_bytes += size;
	Ok(())
}

/// Sends `count` bytes that `reader` reads, in messages `[7, bytes]` of at most 1 MiB.
pub(crate) fn send_bytes(
	transport: &mut impl Transport,
	reader: &mut dyn Read,
	count: u64,
) -> Result<(), SyncError> {
	let mut left = count;
	let mut chunk =
		vec![0; usize::try_from(count).map_or(BLOB_CHUNK, |count| count.min(BLOB_CHUNK))];
	while left > 0 {
		let want = usize::try_from(left).map_or(BLOB_CHUNK, |left| left.min(BLOB_CHUNK));
		reader
			.read_exact(&mut chunk[..want])
			.map_err(SyncError::holder)?;
		transport.send(&crate::message::bytes_message(&chunk[..want]))?;
		left -= want as u64;
	}
	Ok(())
}

/// The space a responder is syncing.
struct Current {
	reconciling: Reconciling,
	synced: SpaceSynced,
	/// The sealed blobs it asked for in this sync of the space.
	asked: BTreeSet<Hash>,
	/// Whether it asked for blobs that the initiator has yet to say it sent.
	awaiting: bool,
	/// Whether it asked for all it lacks: fewer blobs than one message holds.
	asks_done: bool,
	/// Whether the initiator asked it for proofs, which it does once in a space's sync.
	proved: bool,
}

fn respond_with<T: Transport, H: Holder>(
	transport: &mut T,
	holder: &mut H,
) -> Result<Synced, SyncError> {
	let (peer, listings) = receive_hello(transport)?;
	holder
		.introduced(&peer, &listings)
		.map_err(SyncError::holder)?;
	let shared: BTreeSet<SpaceId> = holder
		.spaces_with(&peer)
		.map_err(SyncError::holder)?
		.into_iter()
		.collect();
	// A peer that is no replica learns nothing, not even who this replica is.
	if shared.is_empty() {
		return Err(SyncError::NotAReplica);
	}
	send_hello(transport, holder, Vec::new())?;
	let SyncMessage::Spaces(offered) = SyncMessage::receive(transport)? else {
		return Err(SyncError::protocol("expected the spaces"));
	};
	let agreed: BTreeSet<SpaceId> = offered
		.into_iter()
		.filter(|space| shared.contains(space))
		.collect();
	SyncMessage::Spaces(agreed.iter().copied().collect()).send(transport)?;
	(holder.agreed(&peer, &agreed)).map_err(SyncError::holder)?;
	let mut side = WithPeer {
		holder,
		peer: Peer::Replica(peer),
	};
	let answered = answer_spaces(transport, &mut side, &agreed, false)?;
	Ok(Synced {
		peer,
		spaces: answered.spaces,
		left: Vec::new(),
		blobs_follow: !answered.blobs_follow.is_empty(),
	})
}

/// What a responder's sync of its spaces did.
pub(crate) struct Answered {
	/// What each space's sync did, in order.
	pub(crate) spaces: Vec<SpaceSynced>,
	/// The spaces whose blobs follow through `nibkeep/blob/1`, as the initiator said.
	pub(crate) blobs_follow: BTreeSet<SpaceId>,
}

/// Answers, as the responder, the sync of the spaces `agreed` on, until the initiator ends
/// it. `mailbox`: the responder is a mailbox, to which the initiator sends no blobs in the
/// sync and asks for none, and puts no challenges.
pub(crate) fn answer_spaces<T: Transport, S: Side>(
	transport: &mut T,
	holder: &mut S,
	agreed: &BTreeSet<SpaceId>,
	mailbox: bool,
) -> Result<Answered, SyncError> {
	let mut answered = Answered {
		spaces: Vec::new(),
		blobs_follow: BTreeSet::new(),
	};
	let mut current: Option<Current> = None;
	let mut started: BTreeSet<SpaceId> = BTreeSet::new();
	loop {
		match next_message(transport, holder)? {
			SyncMessage::Reconcile(space, message) => {
				if current.as_ref().is_none_or(|now| now.synced.space != space) {
					if !agreed.contains(&space) || !started.insert(space) {
						return Err(SyncError::protocol("a space out of turn"));
					}
					finish(holder, current.take(), &mut answered)?;
					current = Some(begin_space(holder, space)?);
				}
				let now = current
					.as_mut()
					.unwrap_or_else(|| unreachable!("set above"));
				let answer = now.reconciling.respond(&message)?;
				SyncMessage::Reconcile(space, answer).send(transport)?;
			}
			SyncMessage::Item(space, item) => {
				let now = of_space(&mut current, space, "an item of a space out of turn")?;
				receive_item(
					transport,
					holder,
					(space, mailbox),
					item,
					&now.asked,
					&mut now.synced.received,
				)?;
			}
			SyncMessage::Wanted(space, ids) => {
				let now = of_space(&mut current, space, "wanted items of a space out of turn")?;
				send_wanted(transport, holder, now, &ids)?;
			}
			// A replica asks a mailbox for no blobs in the sync: it reads them in the next
			// phase.
			SyncMessage::Asked(space, wanted) if !mailbox => {
				let now = of_space(
					&mut current,
					space,
					"blobs asked for of a space out of turn",
				)?;
				// An initiator that leaves the blobs to blob/1 says so with an empty ask, and
				// connects with it once the sync has ended.
				if wanted.is_empty() {
					answered.blobs_follow.insert(space);
				}
				answer_asked(transport, holder, now, &wanted)?;
			}
			SyncMessage::YourAsks(space) => {
				let now = of_space(&mut current, space, "asks of a space out of turn")?;
				ask_as_responder(transport, holder, now)?;
			}
			SyncMessage::Prove(space, challenges) if !mailbox => {
				// Only once both sides asked for their blobs, and once in a space's sync, so
				// that a peer makes this holder read at most 64 MiB for each space.
				let Some(now) = current.as_mut().filter(|now| {
					now.synced.space == space && now.asks_done && !now.awaiting && !now.proved
				}) else {
					return Err(SyncError::protocol("proofs asked for out of turn"));
				};
				now.proved = true;
				answer_challenges(transport, holder, space, &challenges)?;
			}
			// The initiator sent the blobs that this holder asked for.
			SyncMessage::Sent(space)
				if current
					.as_ref()
					.is_some_and(|now| now.synced.space == space && now.awaiting) =>
			{
				if let Some(now) = current.as_mut() {
					now.awaiting = false;
				}
			}
			SyncMessage::Done => {
				finish(holder, current.take(), &mut answered)?;
				SyncMessage::Done.send(transport)?;
				return Ok(answered);
			}
			_ => return Err(SyncError::protocol("a message out of turn")),
		}
	}
}

/// The space that a responder syncs, if a message of `space` is of it; else the protocol
/// is broken, as `what` says.
fn of_space<'c>(
	current: &'c mut Option<Current>,
	space: SpaceId,
	what: &'static str,
) -> Result<&'c mut Current, SyncError> {
	current
		.as_mut()
		.filter(|now| now.synced.space == space)
		.ok_or_else(|| SyncError::protocol(what))
}

/// Readies a space for its sync as the responder: the replica's own account brought up to
/// date, and what the space holds put into negentropy's set.
fn begin_space<S: Side>(holder: &mut S, space: SpaceId) -> Result<Current, SyncError> {
	holder.prepare(space)?;
	let listed = holder.listed(space)?;
	Ok(Current {
		reconciling: Reconciling::new(listed)?,
		synced: SpaceSynced {
			space,
			sent: Counts::default(),
			received: Counts::default(),
		},
		asked: BTreeSet::new(),
		awaiting: false,
		asks_done: false,
		proved: false,
	})
}

/// Sends the items that the initiator asked a responder for, those it holds, then says it
/// sent them.
fn send_wanted<T: Transport, S: Side>(
	transport: &mut T,
	holder: &mut S,
	now: &mut Current,
	ids: &[[u8; 32]],
) -> Result<(), SyncError> {
	let space = now.synced.space;
	// Sending may take long, and what came before is not to wait meanwhile.
	holder.pause()?;
	for lacked in to_send(holder, space, now.reconciling.in_order(ids))? {
		send_item(
			transport,
			holder,
			(space, false),
			lacked,
			&mut now.synced.sent,
		)?;
	}
	SyncMessage::Sent(space).send(transport)
}

/// Sends the sealed blobs that the initiator asked a responder for, those it holds, then
/// says it sent them.
fn answer_asked<T: Transport, S: Side>(
	transport: &mut T,
	holder: &mut S,
	now: &mut Current,
	wanted: &[Hash],
) -> Result<(), SyncError> {
	if wanted.len() > WANTED_AT_ONCE {
		return Err(SyncError::protocol("too many blobs asked for at once"));
	}
	let space = now.synced.space;
	holder.pause()?;
	send_blobs(transport, holder, space, wanted, &mut now.synced.sent)?;
	SyncMessage::Sent(space).send(transport)
}

/// Answers, as the responder, the challenges that the initiator put to it, once what came is
/// saved: one answer for each, in their order.
fn answer_challenges<T: Transport, S: Side>(
	transport: &mut T,
	holder: &mut S,
	space: SpaceId,
	challenges: &[Challenge],
) -> Result<(), SyncError> {
	holder.pause()?;
	let mut answers = holder.prove(space, challenges)?;
	answers.resize(challenges.len(), None);
	SyncMessage::Proofs(space, answers).send(transport)
}

/// Asks, as the responder, for the sealed blobs of the space that it keeps and lacks, once
/// what came is saved, so that it knows what the space's files are now.
fn ask_as_responder<T: Transport, S: Side>(
	transport: &mut T,
	holder: &mut S,
	now: &mut Current,
) -> Result<(), SyncError> {
	// The initiator asks again only while the asks before filled a message.
	if now.asks_done || now.awaiting {
		return Err(SyncError::protocol("asks of a space out of turn"));
	}
	let space = now.synced.space;
	holder.pause()?;
	let wanted = holder.wanted_blobs(space, &now.asked, WANTED_AT_ONCE)?;
	now.asked.extend(wanted.iter().copied());
	now.asks_done = wanted.len() < WANTED_AT_ONCE;
	now.awaiting = true;
	SyncMessage::Asked(space, wanted).send(transport)
}

/// The next message, once this side has saved what it received, if the message has not
/// arrived yet.
fn next_message<T: Transport, S: Side>(
	transport: &mut T,
	holder: &mut S,
) -> Result<SyncMessage, SyncError> {
	if !transport.has_message() {
		holder.pause()?;
	}
	SyncMessage::receive(transport)
}

/// Saves what a responder received of a space.
fn finish<S: Side>(
	holder: &mut S,
	current: Option<Current>,
	answered: &mut Answered,
) -> Result<(), SyncError> {
	if let Some(current) = current {
		let space = current.synced.space;
		holder.finish_space(space, answered.blobs_follow.contains(&space))?;
		answered.spaces.push(current.synced);
	}
	Ok(())
}

/// What the other side lacks, in the order in which it goes: that of its items, but the
/// changes that [`Side::behind`] names behind the other changes.
fn to_send<S: Side>(
	holder: &mut S,
	space: SpaceId,
	mut lacked: Vec<Lacked>,
) -> Result<Vec<Lacked>, SyncError> {
	let behind = holder.behind(space, &changes_of(&lacked))?;
	if !behind.is_empty() {
		lacked.sort_by_key(|lacked| match lacked {
			Lacked::Whole(Holding::Change { id, .. }) => behind.get(id).copied().unwrap_or(0),
			_ => usize::MAX,
		});
	}
	Ok(lacked)
}

/// The changes among items, in their order.
fn changes_of(lacked: &[Lacked]) -> Vec<ChangeId> {
	let change = |lacked: &Lacked| match lacked {
		Lacked::Whole(Holding::Change { id, .. }) => Some(*id),
		_ => None,
	};
	lacked.iter().filter_map(change).collect()
}

/// Sends, as the initiator, the items that the other side, a mailbox if `mailbox`, lacks.
fn send_lacked<T: Transport, S: Side>(
	transport: &mut T,
	holder: &mut S,
	(space, mailbox): (SpaceId, bool),
	lacked: Vec<Lacked>,
	sent: &mut Counts,
) -> Result<(), SyncError> {
	if mailbox {
		holder.sends_changes(space, &changes_of(&lacked))?;
	}
	for lacked in lacked {
		send_item(transport, holder, (space, mailbox), lacked, sent)?;
	}
	Ok(())
}

/// Sends an item that the other side, a mailbox if `mailbox`, lacks. One that this side no
/// longer has, or does not send that peer, is left out.
fn send_item<T: Transport, S: Side>(
	transport: &mut T,
	holder: &mut S,
	(space, mailbox): (SpaceId, bool),
	lacked: Lacked,
	sent: &mut Counts,
) -> Result<(), SyncError> {
	let holding = match lacked {
		Lacked::Whole(holding) => holding,
		Lacked::Key(item) => match holder.key(space, &item)? {
			Some(holding) => holding,
			None => return Ok(()),
		},
	};
	if !holder.sends(space, &holding)? {
		return Ok(());
	}
	match &holding {
		Holding::Change { id, complete, .. } => {
			if let Some(parcel) = holder.parcel(space, *id, *complete)? {
				// One that is complete here without the recipe that its header names, as a pack
				// replaced that, is complete for this replica in the mailbox too, which it tells
				// so: else the two would list the change differently at each sync.
				let does_without = mailbox
					&& *complete
					&& parcel.recipe.is_none()
					&& parcel.change.recipe().is_some();
				let item = Item::Change {
					parcel: Box::new(parcel),
					does_without,
				};
				SyncMessage::Item(space, item).send(transport)?;
				sent.changes += 1;
			}
		}
		Holding::RecordKey { statement, key } => {
			SyncMessage::Item(space, Item::RecordKey(*statement, key.clone())).send(transport)?;
			sent.keys += 1;
		}
		Holding::BlobKey { sealed, key } => {
			SyncMessage::Item(space, Item::BlobKey(*sealed, key.clone())).send(transport)?;
			sent.keys += 1;
		}
		Holding::Account { id, .. } => {
			if let Some(page) = holder.account(space, id)? {
				SyncMessage::Item(space, Item::Account(page)).send(transport)?;
			}
		}
		Holding::Drafts { id, .. } => {
			if let Some(record) = holder.drafts(space, id)? {
				SyncMessage::Item(space, Item::Drafts(record)).send(transport)?;
			}
		}
	}
	Ok(())
}

/// Takes an item from the other side; a sealed blob only if it is among `asked`, and from a
/// replica that syncs with a mailbox, or from a mailbox, none at all, as blobs move in the
/// next phase there.
fn receive_item<T: Transport, S: Side>(
	transport: &mut T,
	holder: &mut S,
	(space, mailbox): (SpaceId, bool),
	item: Item,
	asked: &BTreeSet<Hash>,
	received: &mut Counts,
) -> Result<(), SyncError> {
	match item {
		Item::Change {
			parcel,
			does_without,
		} => {
			if holder.receive_change(space, *parcel, does_without)? {
				received.changes += 1;
			}
		}
		Item::RecordKey(statement, key) => {
			if holder.receive_record_key(space, statement, key)? {
				received.keys += 1;
			}
		}
		Item::BlobKey(sealed, key) => {
			if holder.receive_blob_key(space, sealed, key)? {
				received.keys += 1;
			}
		}
		Item::Blob(..) if mailbox => {
			return Err(SyncError::protocol("a blob in a sync with a mailbox"));
		}
		Item::Blob(sealed, size) => {
			let mut incoming = Incoming::new(transport, size);
			// A blob that was not asked for is read past, and kept nowhere: a replica keeps only
			// what it asks for.
			let kept = if asked.contains(&sealed) {
				holder.receive_blob(space, sealed, size, &mut incoming)
			} else {
				Ok(false)
			};
			incoming.finish()?;
			if kept? {
				received.blobs += 1;
				received.blob_bytes += size;
			}
		}
		Item::Account(page) => {
			holder.receive_account(space, page)?;
		}
		Item::Drafts(record) => {
			holder.receive_drafts(space, record)?;
		}
	}
	Ok(())
}

/// The bytes of a blob, as they come in messages.
pub(crate) struct Incoming<'t, T> {
	transport: &'t mut T,
	/// The bytes still to come in messages.
	left: u64,
	/// The bytes of the last message, and how many of them were read.
	buffer: Vec<u8>,
	at: usize,
	/// What went wrong with the connection, which ends the sync.
	error: Option<SyncError>,
}

impl<'t, T: Transport> Incoming<'t, T> {
	/// The `left` bytes that are to come on `transport`.
	pub(crate) const fn new(transport: &'t mut T, left: u64) -> Self {
		Self {
			transport,
			left,
			buffer: Vec::new(),
			at: 0,
			error: None,
		}
	}

	/// Reads what the reader did not, to reach the next message; the error of the
	/// connection, if it failed.
	pub(crate) fn finish(mut self) -> Result<(), SyncError> {
		while self.error.is_none() && (self.at < self.buffer.len() || self.left > 0) {
			self.at = self.buffer.len();
			let _ = self.fill();
		}
		self.error.map_or(Ok(()), Err)
	}

	/// Waits for the next message of bytes, if more are to come.
	fn fill(&mut self) -> io::Result<()> {
		if self.left == 0 {
			return Ok(());
		}
		let received = SyncMessage::receive(self.transport).and_then(|message| match message {
			SyncMessage::Bytes(bytes) if !bytes.is_empty() && bytes.len() as u64 <= self.left => {
				Ok(bytes)
			}
			_ => Err(SyncError::protocol("expected a blob's bytes")),
		});
		match received {
			Ok(bytes) => {
				self.left -= bytes.len() as u64;
				self.buffer = bytes;
				self.at = 0;
				Ok(())
			}
			Err(error) => {
				self.error = Some(error);
				Err(io::Error::other("the connection failed"))
			}
		}
	}
}

impl<T: Transport> Read for Incoming<'_, T> {
	fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
		if self.error.is_some() {
			return Err(io::Error::other("the connection failed"));
		}
		if self.at == self.buffer.len() {
			self.fill()?;
			if self.at == self.buffer.len() {
				return Ok(0);
			}
		}
		let count = out.len().min(self.buffer.len() - self.at);
		out[..count].copy_from_slice(&self.buffer[self.at..self.at + count]);
		self.at += count;
		Ok(count)
	}
}
