//! The replica's side of `nibkeep/mailbox/2`: a connection to a mailbox, [`MailboxSession`], a
//! guest pass presented, [`present_guest`], and the mailboxes that a recovery code opens,
//! [`find_mailboxes`].

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use nibkeep_base::{ChangeId, Hash, MailboxId, SpaceId};
use nibkeep_crypto::{KeyId, SigningKey};

use super::message::{Answer, Hello, HelloAnswer, RecoveryHello, Request};
use super::respond::{RECOVERY_HELLO, RECOVERY_JOIN, merged, recovery_join_message};
use super::{
	COUNTS_SINCE, FoundMailbox, GuestPass, Inventory, MailboxState, Order, SignedRecovery, Token,
	Welcome,
};
use crate::blob::{BlobMessage, move_blobs};
use crate::session::{HELLO, Mode, agree_on_spaces, end, hello_message, sync_spaces};
use crate::side::{Side as _, WithPeer};
use crate::{Challenge, Holder, Keeps, Peer, SpaceSynced, SyncError, Transport};

/// What a sync with a mailbox did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MailboxSynced {
	/// The mailbox.
	pub mailbox: MailboxId,
	/// What the sync of each log did, its blobs included, in order. What it sent is what went
	/// over the connection, not what the mailbox kept: it drops, unsaid, what an order hides
	/// and what has no room. The next sync's sets show what it holds.
	pub logs: Vec<SpaceSynced>,
}

impl MailboxSynced {
	/// What this sync and a `later` one with the same mailbox did together.
	#[must_use]
	pub fn with(self, later: Self) -> Self {
		Self {
			logs: merged(self.logs, later.logs),
			..self
		}
	}
}

/// A replica's connection to a mailbox, once the relay answered its hello: it makes
/// requests, one at a time, then syncs logs with [`MailboxSession::sync`] or ends with
/// [`MailboxSession::end`] ([Mailboxes, section 4](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/mailbox.md#4-messages)).
///
/// Each method that fails tells the relay why, as `[0, reason]`, unless the relay ended the
/// connection, as with `[0, 2]` for a request that the replica may not make
/// ([`SyncError::Ended`]); the session is then of no more use.
pub struct MailboxSession<'t, T> {
	transport: &'t mut T,
	welcome: Welcome,
	/// Whether the state, as last read, says that the mailbox takes nothing: that its plan
	/// keeps nothing, or ended.
	takes_nothing: bool,
}

impl<'t, T: Transport> MailboxSession<'t, T> {
	/// Says hello to `mailbox` on the relay at the other end of `transport`, as the replica
	/// whose key `holder` holds.
	///
	/// # Errors
	///
	/// Returns an error if the connection fails, the relay breaks the protocol, or ends the
	/// connection, as with `[0, 2]` if it refuses the replica ([`SyncError::Ended`]).
	pub fn hello(
		transport: &'t mut T,
		holder: &impl Holder,
		mailbox: MailboxId,
	) -> Result<Self, SyncError> {
		Self::with_hello(transport, holder, |key, signature| {
			Hello::Mailbox(key, signature, mailbox)
		})
	}

	/// Says hello with `token`, which opens its mailbox for the first replica that presents it
	/// and makes it the mailbox's first owner device, and answers it again as an owner device.
	///
	/// # Errors
	///
	/// As [`MailboxSession::hello`]; the relay refuses a token that another replica presented
	/// first, that it did not sign, or whose time has passed.
	pub fn open(
		transport: &'t mut T,
		holder: &impl Holder,
		token: &Token,
	) -> Result<Self, SyncError> {
		Self::with_hello(transport, holder, |key, signature| {
			Hello::Open(key, signature, Box::new(*token))
		})
	}

	/// Says hello to `mailbox` with `recovery`, the signing key of a recovery code that it
	/// keeps, which makes the replica an owner device of it, the youngest, or takes it back if
	/// another removed it ([Mailboxes, section 8](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/mailbox.md#8-recovery-through-a-mailbox)).
	///
	/// # Errors
	///
	/// As [`MailboxSession::hello`]; the relay refuses a recovery key that the mailbox does not
	/// keep, and is busy if 64 owner devices stand there.
	pub fn recover(
		transport: &'t mut T,
		holder: &impl Holder,
		recovery: &SigningKey,
		mailbox: MailboxId,
	) -> Result<Self, SyncError> {
		let signed = recovery_join_message(
			&transport.binding(),
			&transport.own_endpoint(),
			&transport.peer_endpoint(),
			&holder.short_key().id(),
			mailbox,
		);
		let recovery_signature = recovery.sign_ed25519(RECOVERY_JOIN, &signed);
		Self::with_hello(transport, holder, |key, signature| {
			Hello::Recover(Box::new(RecoveryHello {
				key: *key,
				signature,
				recovery: recovery.short_key(),
				recovery_signature,
				mailbox,
			}))
		})
	}

	fn with_hello(
		transport: &'t mut T,
		holder: &impl Holder,
		hello: impl FnOnce(Box<nibkeep_crypto::ShortKey>, nibkeep_crypto::Ed25519Signature) -> Hello,
	) -> Result<Self, SyncError> {
		let result = (|| {
			let signed = hello_message(
				&transport.binding(),
				&transport.own_endpoint(),
				&transport.peer_endpoint(),
			);
			let hello = hello(
				Box::new(holder.short_key()),
				holder.sign_ed25519(HELLO, &signed),
			);
			let mailbox = match &hello {
				Hello::Mailbox(_, _, mailbox) => *mailbox,
				Hello::Open(_, _, token) => token.mailbox,
				Hello::Recover(hello) => hello.mailbox,
				Hello::Guest(_) | Hello::Find(..) => {
					unreachable!("a hello of no replica's")
				}
			};
			hello.send(transport)?;
			match HelloAnswer::receive(transport)? {
				HelloAnswer::Welcome(welcome) if welcome.mailbox == mailbox => Ok(welcome),
				_ => Err(SyncError::protocol("expected the welcome of the mailbox")),
			}
		})();
		match result {
			Ok(welcome) => Ok(Self {
				transport,
				welcome,
				takes_nothing: false,
			}),
			Err(error) => {
				end(transport, &error);
				Err(error)
			}
		}
	}

	/// The relay's answer to the hello: the mailbox, whether the replica is an owner device,
	/// the logs that it may use, and those in which the mailbox takes what it sends; with those
	/// that [`MailboxSession::set_log`] added since.
	#[must_use]
	pub const fn welcome(&self) -> &Welcome {
		&self.welcome
	}

	/// The endpoint ID of the relay's mailbox endpoint, which the connection proved.
	#[must_use]
	pub fn relay(&self) -> [u8; 32] {
		self.transport.peer_endpoint()
	}

	/// `[20]`: the mailbox's state, as the replica may see it.
	///
	/// # Errors
	///
	/// Returns an error if the connection fails, or the relay breaks the protocol or ends the
	/// connection.
	pub fn state(&mut self) -> Result<MailboxState, SyncError> {
		match self.ask(&Request::State)? {
			Answer::State(state) => {
				self.takes_nothing = state.storage.is_none() || state.ended();
				Ok(*state)
			}
			_ => self.broken(),
		}
	}

	/// `[21]`, as an owner device: adds `log`, whose first change is `first`, or sets the
	/// access list of the log, whose first change must then be `first`: at most
	/// [`MOST_LISTED`](super::MOST_LISTED) key IDs, which it sorts.
	///
	/// # Errors
	///
	/// As [`MailboxSession::state`]; the relay ends with `[0, 2]` a request that only owner
	/// devices make from another replica.
	pub fn set_log(
		&mut self,
		log: SpaceId,
		first: ChangeId,
		mut list: Vec<KeyId>,
	) -> Result<(), SyncError> {
		list.sort_unstable();
		list.dedup();
		self.done(&Request::SetLog(log, first, list))?;
		if let Err(at) = self.welcome.logs.binary_search(&log) {
			self.welcome.logs.insert(at, log);
			if !self.takes_nothing
				&& let Err(at) = self.welcome.takes.binary_search(&log)
			{
				self.welcome.takes.insert(at, log);
			}
		}
		Ok(())
	}

	/// `[22]`, as an owner device, or one that a younger one removed: sets the owner devices, 1
	/// to 64 key IDs, the oldest first. Those new to the set become owner devices in this
	/// order, as does the replica itself where it is named after one new or younger; the others
	/// keep their ages ([`OwnerDevices::set`](super::OwnerDevices::set)). A key named twice
	/// counts where it is first.
	///
	/// # Errors
	///
	/// As [`MailboxSession::set_log`].
	pub fn set_owners(&mut self, mut owners: Vec<KeyId>) -> Result<(), SyncError> {
		let mut seen = BTreeSet::new();
		owners.retain(|key| seen.insert(*key));
		self.done(&Request::SetOwners(owners))
	}

	/// `[30]`, as an owner device: sets the mailbox's recovery file, signed for this mailbox and
	/// [`MailboxSession::relay`], or takes it away.
	///
	/// # Errors
	///
	/// As [`MailboxSession::set_log`]; the relay ends alike with `[0, 2]` a file that was signed
	/// for another mailbox or relay, or whose recovery keys did not sign their file keys, and any
	/// file for a mailbox whose plan ended or keeps nothing. Also if there are too many keys, or
	/// none, or the file is too large, which the relay would take as a break of the protocol.
	pub fn set_recovery(&mut self, signed: Option<SignedRecovery>) -> Result<(), SyncError> {
		if signed.as_ref().is_some_and(|signed| !signed.is_in_bounds()) {
			return Err(SyncError::protocol("a recovery file out of bounds"));
		}
		self.done(&Request::SetRecovery(signed))
	}

	/// `[23]`, as a replica that may use `log`: adds `key` to its access list until an owner
	/// device next sets it, in place of the key that this replica added there before.
	///
	/// # Errors
	///
	/// As [`MailboxSession::state`]; the relay ends with `[0, 2]` if the replica may not use
	/// the log.
	pub fn add_key(&mut self, log: SpaceId, key: KeyId) -> Result<(), SyncError> {
		self.done(&Request::AddKey(log, key))
	}

	/// `[24]`, as an owner device: a destroy order, and the number that the mailbox gave it;
	/// `None` if it did not take it, as one that names what it does not hold. The order's
	/// lists are sorted here.
	///
	/// # Errors
	///
	/// As [`MailboxSession::set_log`].
	pub fn order(&mut self, mut order: Order) -> Result<Option<u64>, SyncError> {
		match &mut order {
			Order::BadItems { items, .. } => {
				items.sort_unstable();
				items.dedup();
			}
			Order::Release { blobs, .. } => {
				blobs.sort_unstable();
				blobs.dedup();
			}
			Order::ReleaseRecipes { changes, .. } => {
				changes.sort_unstable();
				changes.dedup();
			}
			Order::Purge { .. } | Order::RemoveLog { .. } | Order::Close => {}
		}
		match self.ask(&Request::Order(order))? {
			Answer::Ordered(number) => Ok(number),
			_ => self.broken(),
		}
	}

	/// `[25]`, as an owner device: cancels an open or stopped order.
	///
	/// # Errors
	///
	/// As [`MailboxSession::set_log`].
	pub fn cancel(&mut self, number: u64) -> Result<(), SyncError> {
		self.done(&Request::Cancel(number))
	}

	/// `[26]`: objects to an order on a log that the replica may use, or on the mailbox,
	/// which stops it.
	///
	/// # Errors
	///
	/// As [`MailboxSession::state`]; the relay ends with `[0, 2]` if the replica may not use
	/// the order's log.
	pub fn object(&mut self, number: u64) -> Result<(), SyncError> {
		self.done(&Request::Object(number))
	}

	/// `[27]`, as an owner device: lifts the objections to a stopped order.
	///
	/// # Errors
	///
	/// As [`MailboxSession::set_log`].
	pub fn lift(&mut self, number: u64) -> Result<(), SyncError> {
		self.done(&Request::Lift(number))
	}

	/// `[28]`, as an owner device: sets the wait time, from the relay's own to 365 days.
	///
	/// # Errors
	///
	/// As [`MailboxSession::set_log`]; also if `days` is 0 or more than 365, which the relay
	/// would take as a break of the protocol.
	pub fn set_wait(&mut self, days: u32) -> Result<(), SyncError> {
		if !(1..=super::MOST_WAIT_DAYS).contains(&days) {
			return Err(SyncError::protocol("a wait time out of bounds"));
		}
		self.done(&Request::SetWait(days))
	}

	/// `[29]`: a guest pass, for a link to pair a device or to invite someone.
	///
	/// # Errors
	///
	/// As [`MailboxSession::state`]; the relay ends with `[0, 3]` if the mailbox has 16
	/// passes that have not expired.
	pub fn guest_pass(&mut self) -> Result<GuestPass, SyncError> {
		match self.ask(&Request::GuestPass)? {
			Answer::Pass(pass) => Ok(pass),
			_ => self.broken(),
		}
	}

	/// Whether the relay answers [`MailboxSession::inventory`] and [`MailboxSession::prove`]: an
	/// older one, which agreed on `nibkeep/mailbox/1`, knows neither, so its mailboxes count as
	/// no copy.
	#[must_use]
	pub fn counts(&self) -> bool {
		self.transport.mailbox_version() >= COUNTS_SINCE
	}

	/// `[31]`, as a replica whose key stands in `log`: the files that the mailbox keeps for good
	/// there, those after `after` if it is given, at most
	/// [`MOST_IN_INVENTORY`](super::MOST_IN_INVENTORY) of them.
	///
	/// # Errors
	///
	/// As [`MailboxSession::state`]; the relay ends with `[0, 2]` if the replica's key does not
	/// stand in the log, and with `[0, 3]` after
	/// [`MOST_INVENTORIES`](super::MOST_INVENTORIES) in a connection. Also if the relay lists
	/// files that do not come after `after`.
	pub fn inventory(&mut self, log: SpaceId, after: Option<Hash>) -> Result<Inventory, SyncError> {
		match self.ask(&Request::Inventory(log, after))? {
			Answer::Inventory(inventory)
				if (inventory.blobs.first()).is_none_or(|(first, _)| after < Some(*first)) =>
			{
				Ok(inventory)
			}
			_ => self.broken(),
		}
	}

	/// `[32]`, as a replica whose key stands in `log`: the answers to `challenges` of sealed
	/// blobs, in their order, 1 to [`MOST_PROOFS_AT_ONCE`](super::MOST_PROOFS_AT_ONCE), each
	/// `None` where the mailbox keeps no such file for good.
	///
	/// # Errors
	///
	/// As [`MailboxSession::state`]; the relay ends with `[0, 2]` if the replica's key does not
	/// stand in the log, and with `[0, 3]` after [`MOST_PROOFS`](super::MOST_PROOFS) in a
	/// connection.
	pub fn prove(
		&mut self,
		log: SpaceId,
		challenges: Vec<Challenge>,
	) -> Result<Vec<Option<[u8; 32]>>, SyncError> {
		let asked = challenges.len();
		match self.ask(&Request::Prove(log, challenges))? {
			Answer::Proofs(answers) if answers.len() == asked => Ok(answers),
			_ => self.broken(),
		}
	}

	/// Syncs `logs` with the mailbox, as the initiator of a sync with blobs apart, then moves
	/// their blobs: it offers those that the mailbox asked for, and those that `holder` offers
	/// by itself ([`Holder::offers`]), of those that it holds, each a kept file if `keeps` says
	/// so of its log, sealed hash and size, and reads those that
	/// `holder` keeps and lacks ([`Holder::wanted_blobs`], with [`Peer::Mailbox`]). Of `logs`,
	/// the relay syncs those that the replica may use. In those in which the mailbox takes
	/// nothing that the replica sends, as the answer to its hello says, it only takes: it sends
	/// no item, and offers no blob, nor one that the relay asks for; and so in `taken`, logs
	/// that the replica syncs too and does not give this mailbox, whatever the answer says
	/// ([Sync, section 8](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/sync.md#8-mailboxes)).
	/// The connection then ends.
	///
	/// # Errors
	///
	/// Returns an error if the connection fails, the relay breaks the protocol or ends the
	/// connection, or the data cannot be read or written. What was received before, the parts
	/// of blobs included, is kept.
	pub fn sync<H: Holder>(
		self,
		holder: &mut H,
		mut logs: Vec<SpaceId>,
		taken: Vec<SpaceId>,
		keeps: &mut Keeps<'_>,
	) -> Result<MailboxSynced, SyncError> {
		let open: BTreeSet<SpaceId> = self.welcome.takes.iter().copied().collect();
		let taken: BTreeSet<SpaceId> = taken.into_iter().collect();
		logs.extend(&taken);
		self.sync_in(holder, logs, keeps, |log| {
			if open.contains(&log) && !taken.contains(&log) {
				Mode::Mailbox
			} else {
				Mode::Taking
			}
		})
	}

	/// Only takes from `logs`, as [`MailboxSession::sync`] does where the mailbox takes
	/// nothing: for a replica that brings its library back from the mailbox.
	///
	/// # Errors
	///
	/// As [`MailboxSession::sync`].
	pub fn take<H: Holder>(
		self,
		holder: &mut H,
		logs: Vec<SpaceId>,
		keeps: &mut Keeps<'_>,
	) -> Result<MailboxSynced, SyncError> {
		self.sync_in(holder, logs, keeps, |_| Mode::Taking)
	}

	fn sync_in<H: Holder>(
		self,
		holder: &mut H,
		mut logs: Vec<SpaceId>,
		keeps: &mut Keeps<'_>,
		mode: impl Fn(SpaceId) -> Mode,
	) -> Result<MailboxSynced, SyncError> {
		let mailbox = self.welcome.mailbox;
		let transport = self.transport;
		logs.sort_unstable();
		logs.dedup();
		let result = (|| {
			let agreed = agree_on_spaces(transport, logs)?;
			let mut side = WithPeer {
				holder,
				peer: Peer::Mailbox(mailbox),
			};
			let synced = sync_spaces(transport, &mut side, agreed.clone(), &mode)?;
			let mut asked: BTreeMap<SpaceId, Vec<Hash>> = synced.left.into_iter().collect();
			for &log in agreed.iter().filter(|log| mode(**log) == Mode::Mailbox) {
				let offers = side.offers(log)?;
				asked.entry(log).or_default().extend(offers);
			}
			let asked: Vec<(SpaceId, Vec<Hash>)> = asked.into_iter().collect();
			let moved = move_blobs(transport, &mut side, agreed, &asked, Some(keeps))?;
			BlobMessage::Done.send(transport)?;
			match BlobMessage::receive(transport)? {
				BlobMessage::Done => Ok(MailboxSynced {
					mailbox,
					logs: merged(synced.spaces, moved),
				}),
				_ => Err(SyncError::protocol("expected the end")),
			}
		})();
		if let Err(error) = &result {
			end(transport, error);
		}
		result
	}

	/// `[8]`: ends without a sync.
	///
	/// # Errors
	///
	/// As [`MailboxSession::state`].
	pub fn end(mut self) -> Result<(), SyncError> {
		self.done(&Request::End)
	}

	/// Has the next answer come within `wait` ([`Transport::next_within`]).
	pub fn answers_within(&mut self, wait: Duration) {
		self.transport.next_within(wait);
	}

	/// Sends a request and waits for its answer, which must be of its kind.
	fn ask(&mut self, request: &Request) -> Result<Answer, SyncError> {
		let result = (|| {
			request.send(self.transport)?;
			let answer = Answer::receive(self.transport)?;
			let kind = match &answer {
				Answer::End(_) => 0,
				Answer::State(_) => 20,
				Answer::Done(kind) => *kind,
				Answer::Ordered(_) => 24,
				Answer::Pass(_) => 29,
				Answer::Inventory(_) => 31,
				Answer::Proofs(_) => 32,
				Answer::Logs(_) => 2,
			};
			if kind == request.kind() {
				Ok(answer)
			} else {
				Err(SyncError::protocol("an answer to another request"))
			}
		})();
		if let Err(error) = &result {
			end(self.transport, error);
		}
		result
	}

	/// Sends a request whose answer is its kind alone.
	fn done(&mut self, request: &Request) -> Result<(), SyncError> {
		match self.ask(request)? {
			Answer::Done(_) => Ok(()),
			_ => self.broken(),
		}
	}

	fn broken<R>(&mut self) -> Result<R, SyncError> {
		let error = SyncError::protocol("an answer of the wrong form");
		end(self.transport, &error);
		Err(error)
	}
}

/// Presents a guest pass to the relay at the other end of `transport`, as a new device does
/// before it connects through the relay ([Mailboxes, section 7](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/mailbox.md#7-guest-passes)):
/// until when the relay forwards for this device's endpoint. The connection then ends.
///
/// # Errors
///
/// Returns an error if the connection fails, the relay breaks the protocol, or ends the
/// connection, as with `[0, 2]` for a pass that does not work ([`SyncError::Ended`]).
pub fn present_guest(transport: &mut impl Transport, pass: &[u8; 16]) -> Result<u64, SyncError> {
	let result = (|| {
		Hello::Guest(*pass).send(transport)?;
		match HelloAnswer::receive(transport)? {
			HelloAnswer::Until(until) => Ok(until),
			_ => Err(SyncError::protocol(
				"expected until when the relay forwards",
			)),
		}
	})();
	if let Err(error) = &result {
		end(transport, error);
	}
	result
}

/// Asks the relay at the other end of `transport` for the mailboxes that the recovery code whose
/// signing key is `recovery` opens, with their recovery files, the one opened last first
/// ([Mailboxes, section 8](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/mailbox.md#8-recovery-through-a-mailbox)).
/// The connection then ends. What a file holds is for [the replica to
/// check](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/identity.md#11-recovery-codes).
///
/// # Errors
///
/// Returns an error if the connection fails, the relay breaks the protocol, or ends the
/// connection, as with `[0, 2]` if no mailbox keeps the recovery key ([`SyncError::Ended`]).
pub fn find_mailboxes(
	transport: &mut impl Transport,
	recovery: &SigningKey,
) -> Result<Vec<FoundMailbox>, SyncError> {
	let result = (|| {
		let signed = hello_message(
			&transport.binding(),
			&transport.own_endpoint(),
			&transport.peer_endpoint(),
		);
		Hello::Find(
			Box::new(recovery.short_key()),
			recovery.sign_ed25519(RECOVERY_HELLO, &signed),
		)
		.send(transport)?;
		match HelloAnswer::receive(transport)? {
			HelloAnswer::Found(found) => Ok(found),
			_ => Err(SyncError::protocol("expected the mailboxes found")),
		}
	})();
	if let Err(error) = &result {
		end(transport, error);
	}
	result
}
