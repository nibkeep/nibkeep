//! A relay's mailboxes for the tests: the relay's own store in a folder, on a clock that the
//! test sets, which libraries reach in this process over pipes ([`InProcess`]), or over
//! localhost.

use std::path::Path;
use std::sync::{Mutex, PoisonError};
use std::thread::JoinHandle;

use nibkeep_base::MailboxId;
use nibkeep_crypto::Ed25519SigningKey;
use nibkeep_node::mailbox::{
	Decided, MailboxLink, Mailboxes, Refusal, Served, Token, respond_mailbox,
};
use nibkeep_node::{Address, MailboxConnector, NodeError, SyncError};
use nibkeep_relay::mailbox::{MailboxStore, Settings};
use nibkeep_relay::testing::{TestClock, mailboxes};

use super::in_process::{Pipe, pipes};

/// A day, in milliseconds.
pub(crate) const DAY: u64 = 86_400_000;

/// Where the relays of these tests say that their mailbox endpoint is.
pub(crate) const AT: &str = "127.0.0.1:53340";

/// A relay's mailboxes in `folder`, on a clock at `now`, with the relay's key from `secret`.
pub(crate) struct Relay {
	pub(crate) store: MailboxStore,
	pub(crate) clock: TestClock,
	key: Ed25519SigningKey,
}

impl Relay {
	/// The relay's mailboxes in `folder`, as its operator sets them, on a clock at `now`.
	pub(crate) fn open(folder: &Path, settings: Settings, now: u64, secret: [u8; 32]) -> Self {
		let clock = TestClock::at(now);
		let store = mailboxes(folder, settings, &clock).expect("the mailboxes open");
		Self {
			store,
			clock,
			key: Ed25519SigningKey::from_bytes(&secret),
		}
	}

	/// The relay's mailbox endpoint, which names it in links and records.
	pub(crate) fn endpoint(&self) -> [u8; 32] {
		*self.key.verifying_key().as_bytes()
	}

	/// A token for `mailbox`, of `storage` bytes, that expires a day after the relay's clock.
	pub(crate) fn token(&self, mailbox: MailboxId, storage: u64) -> Token {
		Token::sign(&self.key, mailbox, storage, self.clock.now() + DAY)
	}

	/// The link that gives `token`, at [`AT`].
	pub(crate) fn link(&self, token: Token) -> MailboxLink {
		MailboxLink {
			relay: self.endpoint(),
			at: AT.to_owned(),
			token,
		}
	}

	/// Sets the relay's clock, and does what time brings.
	pub(crate) fn tick(&self, now: u64) -> nibkeep_relay::mailbox::Ticked {
		self.clock.set(now);
		self.store.tick(now).expect("ticks")
	}
}

/// Mailboxes in this process, which a library reaches over pipes from its endpoint `own`:
/// each connection is answered on a thread of its own, with a clone of the mailboxes, as
/// `MailboxServer` answers one. Only the relay `relay` answers; another is not reached.
pub(crate) struct InProcess<M> {
	relay: [u8; 32],
	mailboxes: M,
	own: [u8; 32],
	answered: Mutex<Vec<JoinHandle<Result<Served, SyncError>>>>,
}

impl<M: Mailboxes + Clone + Send + 'static> InProcess<M> {
	pub(crate) fn new(relay: [u8; 32], mailboxes: &M, own: [u8; 32]) -> Self {
		Self {
			relay,
			mailboxes: mailboxes.clone(),
			own,
			answered: Mutex::default(),
		}
	}

	/// What the relay's side of each connection came to, in order.
	pub(crate) fn answered(self) -> Vec<Result<Served, SyncError>> {
		self.answered
			.into_inner()
			.unwrap_or_else(PoisonError::into_inner)
			.into_iter()
			.map(|answer| answer.join().expect("the relay's side ran"))
			.collect()
	}
}

impl<M: Mailboxes + Clone + Send + 'static> MailboxConnector for InProcess<M> {
	type Connection = Pipe;

	fn reach_mailbox(&self, relay: [u8; 32], at: &Address) -> Result<Pipe, NodeError> {
		if relay != self.relay {
			return Err(NodeError::NotReached {
				addresses: at.to_string(),
				why: "no relay of the test's".to_owned(),
			});
		}
		let (own, mut relays) = pipes(self.own, self.relay);
		let mut mailboxes = self.mailboxes.clone();
		let answer = std::thread::spawn(move || {
			let served = respond_mailbox(&mut relays, &mut mailboxes);
			drop(relays);
			served
		});
		self.answered
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.push(answer);
		Ok(own)
	}
}

/// Refusals, as the store makes them.
pub(crate) fn refused<T>(decided: &Decided<T>) -> Option<&Refusal> {
	decided.as_ref().err()
}

/// A relay's settings for these tests: the wait of `wait` days, and uploads of `upload` bytes
/// a day.
pub(crate) const fn settings(wait: u32, upload: u64) -> Settings {
	Settings { wait, upload }
}
