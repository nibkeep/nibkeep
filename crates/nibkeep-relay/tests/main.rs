//! The crate's integration tests, one binary of them: each file is a module.

#![allow(clippy::disallowed_methods, clippy::disallowed_macros)] // Tests may.

mod access;
mod acme;
mod bucket;
mod certificate;
mod conformance;
mod copies;
mod forward;
mod life;
mod limits;
mod mailbox;
mod store;
mod transfer;

use std::net::SocketAddr;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use iroh::endpoint::presets;
use iroh::tls::CaTlsConfig;
use iroh::{Endpoint, RelayMap, RelayMode, SecretKey, Watcher as _};
use nibkeep_relay::forward::{Event, Events};
use nibkeep_relay::testing::Local;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{NamedGroup, RootCertStore};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

/// The protocol of the tests' connections between endpoints.
const ALPN: &[u8] = b"nibkeep-relay-tests/echo";

/// How long a test waits for what should come within moments.
const WAIT: Duration = Duration::from_secs(20);

/// A folder of the test's own, empty, under Cargo's folder for tests' files.
fn folder(name: &str) -> PathBuf {
	let folder = Path::new(env!("CARGO_TARGET_TMPDIR"))
		.join("nibkeep-relay")
		.join(name);
	let _ = std::fs::remove_dir_all(&folder);
	std::fs::create_dir_all(&folder).expect("a folder");
	folder
}

/// The size of a sealed blob, which is never empty.
fn sized(bytes: u64) -> NonZeroU64 {
	NonZeroU64::new(bytes).expect("no sealed blob is empty")
}

/// What a relay tells, as it comes.
fn events() -> (Events, UnboundedReceiver<Event>) {
	let (sender, receiver) = unbounded_channel();
	let events: Events = Arc::new(move |event| {
		let _ = sender.send(event);
	});
	(events, receiver)
}

/// Waits for the first event that `wanted` takes, passing over the others.
async fn wait_for(
	receiver: &mut UnboundedReceiver<Event>,
	wanted: impl Fn(&Event) -> bool,
) -> Event {
	let deadline = tokio::time::Instant::now() + WAIT;
	loop {
		let event = tokio::time::timeout_at(deadline, receiver.recv())
			.await
			.expect("the event within the time")
			.expect("the relay tells");
		if wanted(&event) {
			return event;
		}
	}
}

/// An endpoint with NibKeep's key exchange alone, as a replica's, whose home relay is the
/// local relay and which reaches others only through it: it has no addresses of its own.
async fn endpoint(relay: &Local, key: SecretKey) -> Endpoint {
	Endpoint::builder(presets::Empty)
		.crypto_provider(nibkeep_tls::provider())
		.secret_key(key)
		.relay_mode(RelayMode::Custom(RelayMap::from(relay.config())))
		.ca_tls_config(CaTlsConfig::custom_roots([relay.certificate().clone()]))
		.clear_ip_transports()
		.alpns(vec![ALPN.to_vec()])
		.bind()
		.await
		.expect("an endpoint")
}

/// A new endpoint key.
fn new_key() -> SecretKey {
	SecretKey::generate()
}

/// Waits until the endpoint is connected to its home relay, or was refused there: `Ok`
/// once connected, and the reason of the refusal otherwise.
async fn home_relay(endpoint: &Endpoint) -> Result<(), String> {
	let mut statuses = endpoint.home_relay_status();
	let deadline = Instant::now() + WAIT;
	loop {
		for status in statuses.get() {
			if status.is_connected() {
				return Ok(());
			}
			if let Some(reason) = status.auth_denied_reason() {
				return Err(reason.to_owned());
			}
		}
		assert!(
			Instant::now() < deadline,
			"neither connected to the relay nor refused: {:?}",
			statuses
				.get()
				.iter()
				.map(|status| status.last_error().map(ToString::to_string))
				.collect::<Vec<_>>()
		);
		tokio::time::sleep(Duration::from_millis(50)).await;
	}
}

/// A TLS 1.3 client of the relay's HTTPS port with `provider`, which asks for `localhost`
/// and trusts `root` alone: the key exchange it agreed on, or why it failed.
async fn tls_handshake(
	address: SocketAddr,
	provider: Arc<CryptoProvider>,
	root: &CertificateDer<'static>,
) -> Result<NamedGroup, String> {
	tls_handshake_with(address, "localhost", provider, root).await
}

/// As [`tls_handshake`], asking for the name `host`.
async fn tls_handshake_with(
	address: SocketAddr,
	host: &str,
	provider: Arc<CryptoProvider>,
	root: &CertificateDer<'static>,
) -> Result<NamedGroup, String> {
	let mut roots = RootCertStore::empty();
	roots.add(root.clone()).expect("a root");
	let config = rustls::ClientConfig::builder_with_provider(provider)
		.with_protocol_versions(&[&rustls::version::TLS13])
		.expect("TLS 1.3")
		.with_root_certificates(roots)
		.with_no_client_auth();
	let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
	let tcp = tokio::net::TcpStream::connect(address)
		.await
		.map_err(|error| error.to_string())?;
	let name = ServerName::try_from(host.to_owned()).map_err(|error| error.to_string())?;
	let tls = connector
		.connect(name, tcp)
		.await
		.map_err(|error| error.to_string())?;
	let (_, connection) = tls.get_ref();
	Ok(connection
		.negotiated_key_exchange_group()
		.expect("agreed")
		.name())
}
