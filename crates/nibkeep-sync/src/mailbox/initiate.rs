//! The replica's side of `nibkeep/mailbox/1`: a connection to a mailbox, [`MailboxSession`],
//! and a guest pass presented, [`present_guest`].

use nibkeep_base::{ChangeId, MailboxId, SpaceId};
use nibkeep_crypto::KeyId;

use super::message::{Answer, Hello, HelloAnswer, Request};
use super::respond::merged;
use super::{GuestPass, MailboxState, Order, Token, Welcome};
use crate::blob::{BlobMessage, move_blobs};
use crate::session::{HELLO, Mode, agree_on_spaces, end, hello_message, sync_spaces};
use crate::side::WithPeer;
use crate::{Holder, Keeps, Peer, SpaceSynced, SyncError, Transport};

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
				Hello::Guest(_) => unreachable!("a pass is presented apart"),
			};
			hello.send(transport)?;
			match HelloAnswer::receive(transport)? {
				HelloAnswer::Welcome(welcome) if welcome.mailbox == mailbox => Ok(welcome),
				_ => Err(SyncError::protocol("expected the welcome of the mailbox")),
			}
		})();
		match result {
			Ok(welcome) => Ok(Self { transport, welcome }),
			Err(error) => {
				end(transport, &error);
				Err(error)
			}
		}
	}

	/// The relay's answer to the hello: the mailbox, whether the replica is an owner device,
	/// and the logs that it may use.
	#[must_use]
	pub const fn welcome(&self) -> &Welcome {
		&self.welcome
	}

	/// `[20]`: the mailbox's state, as the replica may see it.
	///
	/// # Errors
	///
	/// Returns an error if the connection fails, or the relay breaks the protocol or ends the
	/// connection.
	pub fn state(&mut self) -> Result<MailboxState, SyncError> {
		match self.ask(&Request::State)? {
			Answer::State(state) => Ok(*state),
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
		self.done(&Request::SetLog(log, first, list))
	}

	/// `[22]`, as an owner device: sets the owner devices, 1 to 64 key IDs, which it sorts.
	///
	/// # Errors
	///
	/// As [`MailboxSession::set_log`].
	pub fn set_owners(&mut self, mut owners: Vec<KeyId>) -> Result<(), SyncError> {
		owners.sort_unstable();
		owners.dedup();
		self.done(&Request::SetOwners(owners))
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

	/// Syncs `logs` with the mailbox, as the initiator of a sync with blobs apart, then moves
	/// their blobs: it offers those that the mailbox asked for and that `holder` holds, each a
	/// kept file if `keeps` says so of its log, sealed hash and size, and reads those that
	/// `holder` keeps and lacks ([`Holder::wanted_blobs`], with [`Peer::Mailbox`]). Of `logs`,
	/// the relay syncs those that the replica may use. The connection then ends.
	///
	/// # Errors
	///
	/// Returns an error if the connection fails, the relay breaks the protocol or ends the
	/// connection, or the data cannot be read or written. What was received before, the parts
	/// of blobs included, is kept.
	pub fn sync<H: Holder>(
		self,
		holder: &mut H,
		logs: Vec<SpaceId>,
		keeps: &mut Keeps<'_>,
	) -> Result<MailboxSynced, SyncError> {
		self.sync_in(holder, logs, keeps, Mode::Mailbox)
	}

	/// Syncs `logs` with a mailbox whose plan ended, which takes nothing, as
	/// [`MailboxSession::sync`] does, but sends it no item; and as it asks for no blob, the
	/// replica offers none. It reads what it lacks
	/// ([Sync, section 8](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/sync.md#8-mailboxes)).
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
		self.sync_in(holder, logs, keeps, Mode::Taking)
	}

	fn sync_in<H: Holder>(
		self,
		holder: &mut H,
		mut logs: Vec<SpaceId>,
		keeps: &mut Keeps<'_>,
		mode: Mode,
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
			let synced = sync_spaces(transport, &mut side, agreed.clone(), mode)?;
			let moved = move_blobs(transport, &mut side, agreed, &synced.left, Some(keeps))?;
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
