//! Relays, as an endpoint reaches them: what reads as one, the settings of its home relay,
//! and the roots that a relay's certificate must chain to.

use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use iroh::dns::DnsResolver;
use iroh::tls::CaTlsConfig;
use iroh::{RelayConfig, RelayUrl, SecretKey};
use iroh_relay::client::{ClientBuilder, ConnectError};
use iroh_relay::protos::handshake;
use rustls::pki_types::CertificateDer;

use crate::NetError;

/// A relay that tests run, which endpoints trust beside the public roots.
struct TestRelay {
	/// Where it is reached, as iroh takes it.
	url: RelayUrl,
	/// Its certificate, which signs itself.
	certificate: CertificateDer<'static>,
	/// The UDP port of its QUIC address discovery, if it has one.
	quic_port: Option<u16>,
}

/// The relays that tests run, as [`trust_test_relay`] was told of them.
static TEST_RELAYS: Mutex<Vec<TestRelay>> = Mutex::new(Vec::new());

/// Trusts the relay at `relay`, `https://` and a host, whose certificate is `certificate`,
/// in DER or PEM, beside the public roots: for tests, which run relays of their own. Every
/// endpoint started after this trusts it, in the whole process. `quic_port` is the UDP port of
/// its QUIC address discovery, if it has one, in place of iroh's default; tests run it at
/// any port. A program that people use never calls this but where a person runs a build
/// with debug assertions and asks for it.
///
/// # Errors
///
/// Returns an error if `relay` does not read as a relay, or `certificate` as a certificate.
pub fn trust_test_relay(
	relay: &str,
	certificate: &[u8],
	quic_port: Option<u16>,
) -> Result<(), NetError> {
	use rustls::pki_types::pem::PemObject as _;
	let url = parse(relay)?;
	let certificate = if certificate.starts_with(b"-----") {
		CertificateDer::from_pem_slice(certificate)
			.map_err(|error| NetError::Start(format!("not a certificate: {error}")))?
	} else {
		CertificateDer::from(certificate.to_vec())
	};
	TEST_RELAYS
		.lock()
		.unwrap_or_else(PoisonError::into_inner)
		.push(TestRelay {
			url,
			certificate,
			quic_port,
		});
	Ok(())
}

/// The environment variable that names a relay to trust as tests do, in a build with debug
/// assertions of `nib` or `nibsync`: the relay, a space, and the file of its certificate,
/// in DER or PEM, as [`trust_test_relay_given`] takes them.
pub const TEST_RELAY_VARIABLE: &str = "NIBKEEP_TEST_RELAY";

/// Trusts the relay that [`TEST_RELAY_VARIABLE`] names, if it names one, as
/// [`trust_test_relay_given`] does; only in a build with debug assertions, so that nothing
/// leads a program that people use to trust another certificate.
///
/// # Errors
///
/// Returns an error if the variable is set but names no relay and certificate.
pub fn trust_test_relay_from_environment() -> Result<(), NetError> {
	if !cfg!(debug_assertions) {
		return Ok(());
	}
	match std::env::var(TEST_RELAY_VARIABLE) {
		Ok(given) if !given.is_empty() => trust_test_relay_given(&given).map_err(|error| {
			let why = match error {
				NetError::Start(why) | NetError::Connect(why) => why,
				error => error.to_string(),
			};
			NetError::Start(format!("{TEST_RELAY_VARIABLE}: {why}"))
		}),
		_ => Ok(()),
	}
}

/// Trusts a relay as tests do, given as `RELAY FILE`: the relay, `https://` and a host, a
/// space, and the file of its certificate, in DER or PEM, as [`trust_test_relay`] takes
/// them, with no QUIC address discovery.
///
/// # Errors
///
/// Returns an error if the relay does not read as one, or the file cannot be read or holds
/// no certificate.
pub fn trust_test_relay_given(given: &str) -> Result<(), NetError> {
	let Some((relay, file)) = given.split_once(' ') else {
		return Err(NetError::Start(
			"give a relay, a space and the file of its certificate".to_owned(),
		));
	};
	let certificate = std::fs::read(file)
		.map_err(|error| NetError::Start(format!("cannot read {file}: {error}")))?;
	trust_test_relay(relay, &certificate, None)
}

/// The roots that a relay's certificate must chain to: those that iroh embeds, Mozilla's,
/// and the certificates of the relays that tests run.
pub(crate) fn roots() -> CaTlsConfig {
	let tests = TEST_RELAYS.lock().unwrap_or_else(PoisonError::into_inner);
	CaTlsConfig::embedded().with_extra_roots(tests.iter().map(|relay| relay.certificate.clone()))
}

/// The settings of a home relay: its QUIC address discovery at iroh's default port, or at a
/// test relay's own.
pub(crate) fn config(url: &RelayUrl) -> RelayConfig {
	let mut config = RelayConfig::from(url.clone());
	let tests = TEST_RELAYS.lock().unwrap_or_else(PoisonError::into_inner);
	if let Some(relay) = tests.iter().rev().find(|relay| relay.url == *url) {
		match (&mut config.quic, relay.quic_port) {
			(Some(quic), Some(port)) => quic.port = port,
			(quic, _) => *quic = None,
		}
	}
	config
}

/// How many characters of a relay's reason are told: a relay may send any text.
const LONGEST_REASON: usize = 200;

/// The reason that a relay gives for refusing an endpoint, as it is told: on one line, and not
/// longer than people read.
pub(crate) fn reason(given: &str) -> String {
	given
		.chars()
		.filter(|character| !character.is_control())
		.take(LONGEST_REASON)
		.collect()
}

/// Connects to the relay at `url` as the endpoint of `secret`, for up to `timeout`, and ends
/// the connection: the reason that the relay gives if it refuses the endpoint.
pub(crate) async fn refusal(
	url: RelayUrl,
	secret: SecretKey,
	resolver: DnsResolver,
	timeout: Duration,
) -> Option<String> {
	let tls = roots().client_config(nibkeep_tls::provider()).ok()?;
	let client = ClientBuilder::new(url, secret, resolver).tls_client_config(tls);
	match tokio::time::timeout(timeout, client.connect()).await {
		Ok(Err(ConnectError::Handshake {
			source: handshake::Error::ServerDeniedAuth { reason: given, .. },
			..
		})) => Some(reason(&given)),
		_ => None,
	}
}

/// Reads a relay: `https://` and a host, with a port after a colon, and nothing else.
pub(crate) fn parse(text: &str) -> Result<RelayUrl, NetError> {
	let wrong = || {
		NetError::Connect(format!(
			"{text:?} is not a relay: give https:// and a host, such as \
			 https://relay.example.org or https://relay.example.org:8443"
		))
	};
	let rest = text.strip_prefix("https://").ok_or_else(wrong)?;
	if rest.is_empty() || rest.contains(['/', '?', '#', '@']) {
		return Err(wrong());
	}
	let url: RelayUrl = text.parse().map_err(|_| wrong())?;
	// The host must read as it is written: a name that URLs read as an IP address, such as
	// `0x7f.1`, would reach another host than the one stated, and one that they refuse, such
	// as `relay.123` or a wrong `xn--` label, reaches none.
	let read = url.host_str().unwrap_or_default();
	let written = written_host(rest);
	let same = match (ip_of(written), ip_of(read)) {
		(Some(written), Some(read)) => written == read,
		(None, None) => !read.is_empty() && read.eq_ignore_ascii_case(written),
		_ => false,
	};
	if !same {
		return Err(wrong());
	}
	Ok(url)
}

/// The host of a relay's text after `https://`: an IPv6 address with its brackets, or what
/// comes before the port.
fn written_host(rest: &str) -> &str {
	if rest.starts_with('[') {
		rest.find(']').map_or(rest, |end| &rest[..=end])
	} else {
		rest.rsplit_once(':').map_or(rest, |(host, _)| host)
	}
}

/// The IP address that a host is, if it is one, as a URL writes it.
fn ip_of(host: &str) -> Option<std::net::IpAddr> {
	host.strip_prefix('[')
		.and_then(|host| host.strip_suffix(']'))
		.unwrap_or(host)
		.parse()
		.ok()
}
