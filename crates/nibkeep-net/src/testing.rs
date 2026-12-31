//! A relay in this process, for tests: `nibrelay`'s own server, from `nibkeep-relay`'s
//! relay for tests, on 127.0.0.1 at free ports, with a certificate for `localhost` that it
//! makes itself. The endpoints started after it trust it, as [`crate::trust_test_relay`]
//! says, unless it is one that nothing trusts. And a relay's mailboxes, kept in memory, at a
//! mailbox endpoint of their own ([`TestMailbox`]).

#![allow(clippy::disallowed_methods, clippy::disallowed_macros)] // Tests may.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use nibkeep_base::MailboxId;
use nibkeep_crypto::Ed25519SigningKey;
use nibkeep_relay::forward::Access;
use nibkeep_relay::testing::Local;
use nibkeep_sync::mailbox::{LONGEST_CONNECTION, MailboxLink, Mailboxes, MemoryMailboxes, Token};
use tokio::runtime::Runtime;

use crate::{MailboxServer, Network};

/// How long a test's endpoint may take to reach its relay: iroh measures a relay for 3 seconds
/// and, if it misses, as on a phone at work, again only after 20 to 26 seconds.
pub const REACHES_RELAY: Duration = Duration::from_secs(40);

/// A relay that runs in this process until it is dropped.
pub struct TestRelay {
	runtime: Runtime,
	relay: Option<Local>,
	folder: PathBuf,
	url: String,
	certificate: Vec<u8>,
}

impl TestRelay {
	/// A relay that forwards for every endpoint, which the endpoints trust.
	///
	/// # Panics
	///
	/// If the relay cannot start.
	#[must_use]
	pub fn start() -> Self {
		Self::with(None, true)
	}

	/// A relay whose certificate nothing trusts.
	///
	/// # Panics
	///
	/// If the relay cannot start.
	#[must_use]
	pub fn untrusted() -> Self {
		Self::with(None, false)
	}

	/// A relay that forwards only for the endpoints `listed`, as `nibrelay` does with a list,
	/// which the endpoints trust.
	///
	/// # Panics
	///
	/// If the relay cannot start.
	#[must_use]
	pub fn listing(listed: &[[u8; 32]]) -> Self {
		Self::with(Some(listed), true)
	}

	fn with(listed: Option<&[[u8; 32]]>, trusted: bool) -> Self {
		/// Tells apart the folders of the relays of one process.
		static RELAYS: AtomicUsize = AtomicUsize::new(0);
		let folder = std::env::temp_dir().join(format!(
			"nibkeep-test-relay-{}-{}",
			std::process::id(),
			RELAYS.fetch_add(1, Ordering::Relaxed)
		));
		std::fs::create_dir_all(&folder).expect("makes the relay's folder");
		let access = match listed {
			None => Access::Open,
			Some(listed) => {
				let list = folder.join("relay.list");
				let lines: Vec<String> = listed.iter().map(crate::endpoint_text).collect();
				std::fs::write(&list, lines.join("\n")).expect("writes the list");
				Access::Listed(list)
			}
		};
		let settings =
			nibkeep_relay::testing::settings(&folder, access).expect("the relay's settings");
		let runtime = tokio::runtime::Builder::new_multi_thread()
			.worker_threads(2)
			.thread_name("test-relay")
			.enable_all()
			.build()
			.expect("a runtime");
		let relay = runtime
			.block_on(Local::start(settings, Arc::new(|_| {})))
			.expect("the relay starts");
		// As a replica's statement names it: no path.
		let url = format!("https://localhost:{}", relay.relay().https_address().port());
		let certificate = relay.certificate().to_vec();
		if trusted {
			let quic = relay.relay().quic_address().port();
			crate::trust_test_relay(&url, &certificate, Some(quic)).expect("trusts the relay");
		}
		Self {
			runtime,
			relay: Some(relay),
			folder,
			url,
			certificate,
		}
	}

	/// Where it is reached: `https://localhost:PORT`.
	#[must_use]
	pub fn url(&self) -> &str {
		&self.url
	}

	/// Its certificate, which signs itself, in DER.
	#[must_use]
	pub fn certificate(&self) -> &[u8] {
		&self.certificate
	}
}

impl Drop for TestRelay {
	fn drop(&mut self) {
		if let Some(relay) = self.relay.take() {
			let _ = self.runtime.block_on(relay.stop());
		}
		let _ = std::fs::remove_dir_all(&self.folder);
	}
}

/// A relay's mailboxes, served at a mailbox endpoint of their own on this computer, at a free
/// port, until it is dropped: kept in memory ([`MemoryMailboxes`]) unless the test gives
/// others, such as the relay's store in a folder.
pub struct TestMailbox<M = MemoryMailboxes> {
	key: Ed25519SigningKey,
	mailboxes: M,
	server: MailboxServer,
}

impl TestMailbox {
	/// Mailboxes in memory at the endpoint whose key's secret is `secret`, which signs their
	/// tokens.
	///
	/// # Panics
	///
	/// If the endpoint cannot start.
	#[must_use]
	pub fn start(secret: &[u8; 32]) -> Self {
		Self::serve(secret, MemoryMailboxes::new())
	}
}

impl<M: Mailboxes + Clone + Send + 'static> TestMailbox<M> {
	/// `mailboxes` at the endpoint whose key's secret is `secret`, which signs their tokens.
	///
	/// # Panics
	///
	/// If the endpoint cannot start.
	#[must_use]
	pub fn serve(secret: &[u8; 32], mailboxes: M) -> Self {
		Self::serve_each(secret, mailboxes, LONGEST_CONNECTION)
	}

	/// As [`TestMailbox::serve`] says, with connections that last for `longest` at most.
	///
	/// # Panics
	///
	/// If the endpoint cannot start.
	#[must_use]
	pub fn serve_each(secret: &[u8; 32], mailboxes: M, longest: Duration) -> Self {
		let network = Network::start_mailboxes(secret, None).expect("the endpoint starts");
		let started = MailboxServer::start_with(network, mailboxes.clone(), |_, _| {}, longest);
		let server = started.expect("it serves");
		Self {
			key: Ed25519SigningKey::from_bytes(secret),
			mailboxes,
			server,
		}
	}

	/// The mailbox endpoint's ID, which names the relay in links and tokens.
	#[must_use]
	pub fn endpoint(&self) -> [u8; 32] {
		self.server.endpoint()
	}

	/// The addresses the endpoint takes connections on.
	#[must_use]
	pub fn addresses(&self) -> Vec<SocketAddr> {
		self.server.addresses()
	}

	/// Its host and port, as a link names them: `127.0.0.1:PORT`.
	///
	/// # Panics
	///
	/// If the endpoint has no IPv4 port.
	#[must_use]
	pub fn at(&self) -> String {
		let port = self.server.network().port().expect("an IPv4 port");
		format!("127.0.0.1:{port}")
	}

	/// The mailboxes, as the tests look at them and set their clock.
	#[must_use]
	pub const fn mailboxes(&self) -> &M {
		&self.mailboxes
	}

	/// How many connections it is answering now.
	#[must_use]
	pub fn connections(&self) -> usize {
		self.server.connections()
	}

	/// A token for the mailbox `mailbox`, of `storage` bytes, that expires a day after the
	/// mailboxes' clock.
	#[must_use]
	pub fn token(&self, mailbox: MailboxId, storage: u64) -> Token {
		/// A day, in milliseconds.
		const DAY: u64 = 86_400_000;
		Token::sign(&self.key, mailbox, storage, self.mailboxes.now() + DAY)
	}

	/// A token for the mailbox `mailbox` of `plan`, with `serial`, that expires a day after the
	/// mailboxes' clock: one that renews the plan of a mailbox that a token of this relay's
	/// opened, if its serial is higher.
	#[must_use]
	pub fn plan_token(
		&self,
		mailbox: MailboxId,
		serial: u64,
		plan: nibkeep_sync::mailbox::Plan,
	) -> Token {
		/// A day, in milliseconds.
		const DAY: u64 = 86_400_000;
		Token::sign_plan(
			&self.key,
			&self.endpoint(),
			mailbox,
			serial,
			plan,
			self.mailboxes.now() + DAY,
		)
	}

	/// The link that gives `token`, as the relay's operator would.
	#[must_use]
	pub fn link(&self, token: Token) -> MailboxLink {
		MailboxLink {
			relay: self.endpoint(),
			at: self.at(),
			token,
		}
	}
}
