//! A relay for tests, of this crate and of others: on 127.0.0.1, at free ports, with a
//! certificate for `localhost` that it makes itself, which a test's endpoints trust. And a
//! relay's mailboxes in a folder, on a clock that the test sets ([`TestClock`],
//! [`mailboxes`]). And a bucket with an S3 interface, in the test's process
//! ([`FakeBucket`]).
//!
//! ```no_run
//! # async fn example(folder: &std::path::Path) -> Result<(), Box<dyn std::error::Error>> {
//! use std::sync::Arc;
//!
//! use nibkeep_relay::forward::Access;
//! use nibkeep_relay::testing::{self, Local};
//!
//! let relay = Local::start(testing::settings(folder, Access::Open)?, Arc::new(|_| {})).await?;
//! // An endpoint takes `relay.config()` into its relay map, and `relay.certificate()` as
//! // the only root it trusts for it.
//! # Ok(())
//! # }
//! ```

#![allow(clippy::disallowed_methods, clippy::disallowed_macros)] // Tests may.

mod bucket;

use std::io;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use iroh_base::RelayUrl;
use iroh_relay::{RelayConfig, RelayQuicConfig};
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject as _;

use crate::forward::{
	Access, Certificate, CertificateError, Error, Events, Ports, Relay, Settings,
};
use crate::mailbox::{self, Clock, MailboxError, MailboxStore};

pub use bucket::FakeBucket;

/// A relay's clock that a test sets, in milliseconds since 1970. Clones share it.
#[derive(Clone, Debug, Default)]
pub struct TestClock(Arc<AtomicU64>);

impl TestClock {
	/// A clock at `now`.
	#[must_use]
	pub fn at(now: u64) -> Self {
		Self(Arc::new(AtomicU64::new(now)))
	}

	/// The time now.
	#[must_use]
	pub fn now(&self) -> u64 {
		self.0.load(Ordering::SeqCst)
	}

	/// Sets the time.
	pub fn set(&self, now: u64) {
		self.0.store(now, Ordering::SeqCst);
	}

	/// Moves the time on by `millis`.
	pub fn advance(&self, millis: u64) {
		self.0.fetch_add(millis, Ordering::SeqCst);
	}

	/// The clock, as [`MailboxStore`] takes one.
	#[must_use]
	pub fn clock(&self) -> Clock {
		let time = self.0.clone();
		Arc::new(move || time.load(Ordering::SeqCst))
	}
}

/// A relay's mailboxes in `folder`, as [`MailboxStore::open`] keeps them, on `clock`. Opened
/// again on the same folder, they hold what they held.
///
/// ```no_run
/// # fn example(folder: &std::path::Path) -> Result<(), nibkeep_relay::mailbox::MailboxError> {
/// use nibkeep_relay::mailbox::Settings;
/// use nibkeep_relay::testing::{TestClock, mailboxes};
///
/// let clock = TestClock::at(1_800_000_000_000);
/// let store = mailboxes(folder, Settings::default(), &clock)?;
/// // `store` answers connections as `nibkeep_sync::mailbox::Mailboxes`, behind
/// // `nibkeep_net::MailboxServer` or `nibkeep_sync::mailbox::respond_mailbox`.
/// clock.advance(31 * 86_400_000);
/// store.tick(clock.now())?;
/// # Ok(())
/// # }
/// ```
///
/// # Errors
///
/// As [`MailboxStore::open`].
pub fn mailboxes(
	folder: &Path,
	settings: mailbox::Settings,
	clock: &TestClock,
) -> Result<MailboxStore, MailboxError> {
	MailboxStore::open_with_clock(folder, settings, clock.clock())
}

/// The settings of a relay for tests: at `localhost`, on 127.0.0.1, at free ports, with a
/// new certificate for `localhost`, which it writes into `folder` as `relay.pem` and
/// `relay.key`, and with no limit on the rate. It looks at its files every 50 ms.
///
/// # Errors
///
/// If the files cannot be written.
pub fn settings(folder: &Path, access: Access) -> io::Result<Settings> {
	let (certificate, key, _) = self_signed(folder)?;
	let mut settings = Settings::new(
		"localhost".to_owned(),
		Certificate::Files { certificate, key },
		access,
	);
	settings.listen = Ipv4Addr::LOCALHOST.into();
	settings.ports = Ports {
		https: 0,
		http: 0,
		quic: 0,
	};
	settings.rate = None;
	settings.watch = Duration::from_millis(50);
	Ok(settings)
}

/// Writes a new self-signed certificate for `localhost` and its key into `folder`, in PEM,
/// as `relay.pem` and `relay.key`; returns their paths and the certificate.
///
/// # Errors
///
/// If the files cannot be written.
pub fn self_signed(folder: &Path) -> io::Result<(PathBuf, PathBuf, CertificateDer<'static>)> {
	let made = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()])
		.map_err(io::Error::other)?;
	let certificate = folder.join("relay.pem");
	let key = folder.join("relay.key");
	std::fs::write(&certificate, made.cert.pem())?;
	std::fs::write(&key, made.signing_key.serialize_pem())?;
	Ok((certificate, key, made.cert.der().clone()))
}

/// A running relay for tests, which stops when dropped.
#[derive(Debug)]
pub struct Local {
	relay: Relay,
	certificate: CertificateDer<'static>,
}

impl Local {
	/// Starts a relay whose certificate is in files, as [`settings`] writes it.
	///
	/// # Errors
	///
	/// As [`Relay::start`] has them.
	pub async fn start(settings: Settings, events: Events) -> Result<Self, Error> {
		let Certificate::Files { certificate, .. } = &settings.certificate else {
			return Err(Error::Start(
				"a relay for tests takes its certificate from files".to_owned(),
			));
		};
		let certificate = CertificateDer::from_pem_file(certificate)
			.map_err(|_| CertificateError::NoCertificate(certificate.clone()))?;
		let relay = Relay::start(settings, events).await?;
		Ok(Self { relay, certificate })
	}

	/// The relay.
	#[must_use]
	pub fn relay(&self) -> &Relay {
		&self.relay
	}

	/// Its URL, `https://localhost:PORT/`.
	#[must_use]
	pub fn url(&self) -> &RelayUrl {
		self.relay.url()
	}

	/// The certificate it started with, which a test's endpoints take as their only root.
	#[must_use]
	pub fn certificate(&self) -> &CertificateDer<'static> {
		&self.certificate
	}

	/// The relay as iroh's relay map takes it: its URL and its QUIC port.
	#[must_use]
	pub fn config(&self) -> RelayConfig {
		RelayConfig::new(
			self.url().clone(),
			Some(RelayQuicConfig::new(self.relay.quic_address().port())),
		)
	}

	/// Stops the relay.
	///
	/// # Errors
	///
	/// As [`Relay::stop`] has them.
	pub async fn stop(self) -> Result<(), Error> {
		self.relay.stop().await
	}
}
