//! A relay in this process, for tests: iroh's relay server on 127.0.0.1, whose HTTPS port
//! takes X25519MLKEM768 and X25519 as a relay's does (`nibkeep_tls::provider_with_x25519`),
//! with a certificate for `localhost` that it makes itself, and QUIC address discovery at
//! any free port. The endpoints started after it trust it, as [`crate::trust_test_relay`]
//! says, unless it is one that nothing trusts.

use std::net::Ipv4Addr;
use std::sync::Arc;

use iroh::EndpointId;
use iroh_relay::server::{
	Access, AccessControl, CertConfig, ClientRequest, QuicConfig, RelayConfig, Server,
	ServerConfig, TlsConfig,
};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::runtime::Runtime;

/// A relay that runs in this process until it is dropped.
pub struct TestRelay {
	runtime: Runtime,
	server: Option<Server>,
	url: String,
	certificate: Vec<u8>,
}

/// Whom a test relay forwards for.
#[derive(Debug)]
struct Refusing(Option<EndpointId>);

impl AccessControl for Refusing {
	fn on_connect(&self, request: &ClientRequest) -> impl Future<Output = Access> + Send {
		std::future::ready(if Some(request.endpoint_id()) == self.0 {
			Access::Deny {
				reason: Some("refused in a test".to_owned()),
			}
		} else {
			Access::Allow
		})
	}
}

impl TestRelay {
	/// A relay that forwards for every endpoint, which the endpoints trust.
	///
	/// # Panics
	///
	/// If the relay cannot start.
	#[must_use]
	pub fn start() -> Self {
		Self::with(nibkeep_tls::provider_with_x25519(), true, None)
	}

	/// A relay whose certificate nothing trusts.
	///
	/// # Panics
	///
	/// If the relay cannot start.
	#[must_use]
	pub fn untrusted() -> Self {
		Self::with(nibkeep_tls::provider_with_x25519(), false, None)
	}

	/// A relay whose TLS offers only ring's classical key exchanges, as the program of
	/// `iroh-relay` does, which the endpoints trust.
	///
	/// # Panics
	///
	/// If the relay cannot start.
	#[must_use]
	pub fn classical() -> Self {
		Self::with(
			Arc::new(rustls::crypto::ring::default_provider()),
			true,
			None,
		)
	}

	/// A relay that refuses the endpoint `refused`, and forwards for every other.
	///
	/// # Panics
	///
	/// If the relay cannot start.
	#[must_use]
	pub fn refusing(refused: [u8; 32]) -> Self {
		let refused = EndpointId::from_bytes(&refused).expect("an endpoint ID");
		Self::with(nibkeep_tls::provider_with_x25519(), true, Some(refused))
	}

	fn with(provider: Arc<CryptoProvider>, trusted: bool, refused: Option<EndpointId>) -> Self {
		let runtime = tokio::runtime::Builder::new_multi_thread()
			.worker_threads(2)
			.thread_name("test-relay")
			.enable_all()
			.build()
			.expect("a runtime");
		let generated = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()])
			.expect("a certificate");
		let certificate = generated.cert.der().clone();
		let key = PrivateKeyDer::from(PrivatePkcs8KeyDer::from(
			generated.signing_key.serialize_der(),
		));
		let server_config = rustls::ServerConfig::builder_with_provider(provider)
			.with_protocol_versions(&[&rustls::version::TLS13])
			.expect("TLS 1.3")
			.with_no_client_auth()
			.with_single_cert(vec![certificate.clone()], key)
			.expect("a certificate and its key");
		let mut relay = RelayConfig::new((Ipv4Addr::LOCALHOST, 0));
		relay.tls = Some(TlsConfig::new(
			(Ipv4Addr::LOCALHOST, 0),
			CertConfig::Manual { server_config },
		));
		relay.access = Arc::new(Refusing(refused));
		let mut config = ServerConfig::default();
		config.relay = Some(relay);
		config.quic = Some(QuicConfig::new((Ipv4Addr::LOCALHOST, 0)));
		config.metrics_addr = None;
		let server = runtime
			.block_on(Server::spawn(config))
			.expect("the relay starts");
		let https = server.https_addr().expect("an HTTPS port");
		let quic = server.quic_addr().map(|address| address.port());
		let url = format!("https://localhost:{}", https.port());
		let certificate = CertificateDer::into_owned(certificate).to_vec();
		if trusted {
			crate::trust_test_relay(&url, &certificate, quic).expect("trusts the relay");
		}
		Self {
			runtime,
			server: Some(server),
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
		if let Some(server) = self.server.take() {
			let _ = self.runtime.block_on(server.shutdown());
		}
	}
}
