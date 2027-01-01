//! A certificate and its key from files, read again when they change.

use std::path::Path;

use nibkeep_relay::forward::{Access, Certificate, CertificateError, Error, Event};
use nibkeep_relay::testing::{self, Local};
use rustls::NamedGroup;
use rustls::pki_types::CertificateDer;

use crate::{events, folder, tls_handshake, wait_for};

/// Writes a new certificate for localhost and its key into the files that the settings
/// name, the certificate first, as a renewal would; returns the certificate.
fn renew(certificate: &Path, key: &Path) -> CertificateDer<'static> {
	let scratch = certificate.with_extension("new");
	std::fs::create_dir_all(&scratch).expect("a folder");
	let (new_certificate, new_key, der) = testing::self_signed(&scratch).expect("a certificate");
	std::fs::rename(new_certificate, certificate).expect("moved");
	std::fs::rename(new_key, key).expect("moved");
	der
}

/// The files of the settings' certificate.
fn files(settings: &nibkeep_relay::forward::Settings) -> (std::path::PathBuf, std::path::PathBuf) {
	match &settings.certificate {
		Certificate::Files { certificate, key } => (certificate.clone(), key.clone()),
		Certificate::Acme(_) => panic!("a certificate from files"),
	}
}

#[tokio::test(flavor = "multi_thread")]
async fn a_renewed_certificate_is_served_without_a_restart() {
	let folder = folder("certificate-renewed");
	let settings = testing::settings(&folder, Access::Open).expect("settings");
	let (certificate, key) = files(&settings);
	let (events, mut seen) = events();
	let relay = Local::start(settings, events).await.expect("a relay");
	let https = relay.relay().https_address();
	let first = relay.certificate().clone();
	assert_eq!(
		tls_handshake(https, nibkeep_tls::provider(), &first).await,
		Ok(NamedGroup::X25519MLKEM768)
	);
	let second = renew(&certificate, &key);
	let read = wait_for(&mut seen, |event| {
		matches!(event, Event::CertificateRead | Event::CertificateNotRead(_))
	})
	.await;
	assert!(matches!(read, Event::CertificateRead), "{read:?}");
	assert_eq!(
		tls_handshake(https, nibkeep_tls::provider(), &second).await,
		Ok(NamedGroup::X25519MLKEM768)
	);
	assert!(
		tls_handshake(https, nibkeep_tls::provider(), &first)
			.await
			.is_err()
	);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_certificate_whose_key_has_not_come_yet_leaves_the_last_pair() {
	let folder = folder("certificate-half-renewed");
	let settings = testing::settings(&folder, Access::Open).expect("settings");
	let (certificate, key) = files(&settings);
	let (events, mut seen) = events();
	let relay = Local::start(settings, events).await.expect("a relay");
	let https = relay.relay().https_address();
	let first = relay.certificate().clone();
	// The new certificate comes first; its key is still in the scratch folder.
	let scratch = folder.join("renewal");
	std::fs::create_dir_all(&scratch).expect("a folder");
	let (new_certificate, new_key, second) = testing::self_signed(&scratch).expect("a certificate");
	std::fs::rename(&new_certificate, &certificate).expect("moved");
	let refused = wait_for(&mut seen, |event| {
		matches!(event, Event::CertificateRead | Event::CertificateNotRead(_))
	})
	.await;
	assert!(
		matches!(
			refused,
			Event::CertificateNotRead(CertificateError::Mismatch { .. })
		),
		"{refused:?}"
	);
	assert!(
		tls_handshake(https, nibkeep_tls::provider(), &first)
			.await
			.is_ok()
	);
	// Then its key.
	std::fs::rename(&new_key, &key).expect("moved");
	let read = wait_for(&mut seen, |event| {
		matches!(event, Event::CertificateRead | Event::CertificateNotRead(_))
	})
	.await;
	assert!(matches!(read, Event::CertificateRead), "{read:?}");
	assert!(
		tls_handshake(https, nibkeep_tls::provider(), &second)
			.await
			.is_ok()
	);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_relay_does_not_start_without_a_certificate_and_its_key() {
	let folder = folder("certificate-missing");
	let settings = testing::settings(&folder, Access::Open).expect("settings");
	let (certificate, key) = files(&settings);
	let (events, _) = events();

	std::fs::remove_file(&key).expect("removed");
	let started = Local::start(settings.clone(), events.clone()).await;
	assert!(
		matches!(
			started,
			Err(Error::Certificate(CertificateError::Read { .. }))
		),
		"{started:?}"
	);
	// A key file that holds a certificate holds no key.
	std::fs::copy(&certificate, &key).expect("copied");
	let started = Local::start(settings.clone(), events.clone()).await;
	assert!(
		matches!(started, Err(Error::Certificate(CertificateError::NoKey(_)))),
		"{started:?}"
	);
	std::fs::write(&certificate, "").expect("written");
	let started = Local::start(settings, events).await;
	assert!(
		matches!(
			started,
			Err(Error::Certificate(CertificateError::NoCertificate(_)))
		),
		"{started:?}"
	);
}
