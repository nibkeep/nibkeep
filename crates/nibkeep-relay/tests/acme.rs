//! A certificate from an ACME authority, against Pebble, Let's Encrypt's test authority,
//! started by hand as `docs/Development.md` says: Pebble checks that the relay holds its
//! name with its own TLS client, which may offer X25519 alone.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use nibkeep_relay::forward::{Access, Acme, Certificate, Ports, Relay, Settings};
use rustls::NamedGroup;
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject as _;

use crate::{events, folder, tls_handshake_with};

/// Pebble's ACME directory.
const DIRECTORY: &str = "https://localhost:14000/dir";
/// The relay's name, which Pebble's hosts file sends to 127.0.0.1.
const HOST: &str = "relay.pebble.localhost";
/// The port at which Pebble checks a name by TLS-ALPN-01, its default.
const PORT: u16 = 5001;

/// A certificate in PEM from the folder that `NIBKEEP_RELAY_PEBBLE` names.
fn pebble(file: &str) -> CertificateDer<'static> {
	let folder = std::env::var_os("NIBKEEP_RELAY_PEBBLE")
		.map(PathBuf::from)
		.expect("NIBKEEP_RELAY_PEBBLE names the folder of Pebble's roots");
	CertificateDer::from_pem_file(folder.join(file)).expect("a certificate in PEM")
}

#[tokio::test]
#[ignore = "needs Pebble, as docs/Development.md says"]
async fn a_relay_gets_its_certificate_from_an_acme_authority() {
	// Pebble's own certificate, from its test authority, and the root it issues under.
	let (own, issuer) = (pebble("minica.pem"), pebble("root.pem"));
	let acme = Acme {
		directory: DIRECTORY.to_owned(),
		cache: folder("acme").join("cache"),
		roots: vec![own],
	};
	let mut settings = Settings::new(HOST.to_owned(), Certificate::Acme(acme), Access::Open);
	settings.listen = [127, 0, 0, 1].into();
	settings.ports = Ports {
		https: PORT,
		http: 0,
		quic: 0,
	};
	let (events, _) = events();
	let relay = Relay::start(settings, events).await.expect("started");

	// Until the certificate comes, the relay serves none that Pebble issued.
	let start = Instant::now();
	let agreed = loop {
		let error = match tls_handshake_with(
			relay.https_address(),
			HOST,
			nibkeep_tls::provider(),
			&issuer,
		)
		.await
		{
			Ok(agreed) => break agreed,
			Err(error) => error,
		};
		assert!(
			start.elapsed() < Duration::from_secs(60),
			"no certificate: {error}"
		);
		tokio::time::sleep(Duration::from_millis(250)).await;
	};
	assert_eq!(agreed, NamedGroup::X25519MLKEM768);
	relay.stop().await.expect("stopped");
}
