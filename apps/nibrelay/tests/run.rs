//! `nibrelay` running on this computer, with a certificate from files, as the end-to-end
//! tests of `nib` run it.

use std::ffi::OsString;
use std::time::Duration;

use iroh::endpoint::presets;
use iroh::tls::CaTlsConfig;
use iroh::{
	Endpoint, EndpointAddr, RelayConfig, RelayMap, RelayMode, RelayUrl, SecretKey, Watcher as _,
};
use iroh_relay::RelayQuicConfig;
use rustls::pki_types::CertificateDer;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use crate::{Running, WAIT, folder};

/// The protocol of the tests' connections.
const ALPN: &[u8] = b"nibrelay-tests/echo";

/// The arguments that run a relay for `localhost` on 127.0.0.1, at free ports.
const LOCAL: [&str; 10] = [
	"--host",
	"localhost",
	"--listen",
	"127.0.0.1",
	"--https-port",
	"0",
	"--http-port",
	"0",
	"--quic-port",
	"0",
];

/// The relay's URL and QUIC port, from its line of the ports.
fn relay(line: &str) -> RelayConfig {
	let url: RelayUrl = line
		.split("for ")
		.nth(1)
		.and_then(|rest| rest.split_once(": "))
		.and_then(|(url, _)| url.parse().ok())
		.expect("its URL");
	let quic = Running::address(line, "QUIC");
	RelayConfig::new(url, Some(RelayQuicConfig::new(quic.port())))
}

/// An endpoint with NibKeep's key exchange that reaches others only through the relay.
async fn endpoint(relay: &RelayConfig, root: &CertificateDer<'static>, key: SecretKey) -> Endpoint {
	Endpoint::builder(presets::Empty)
		.crypto_provider(nibkeep_tls::provider())
		.secret_key(key)
		.relay_mode(RelayMode::Custom(RelayMap::from(relay.clone())))
		.ca_tls_config(CaTlsConfig::custom_roots([root.clone()]))
		.clear_ip_transports()
		.alpns(vec![ALPN.to_vec()])
		.bind()
		.await
		.expect("an endpoint")
}

/// Waits until the endpoint is connected to its home relay: `Ok`, or the reason the relay
/// refused it.
async fn home_relay(endpoint: &Endpoint) -> Result<(), String> {
	let mut statuses = endpoint.home_relay_status();
	let deadline = std::time::Instant::now() + WAIT;
	loop {
		for status in statuses.get() {
			if status.is_connected() {
				return Ok(());
			}
			if let Some(reason) = status.auth_denied_reason() {
				return Err(reason.to_owned());
			}
		}
		assert!(std::time::Instant::now() < deadline, "not connected");
		tokio::time::sleep(Duration::from_millis(50)).await;
	}
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn it_forwards_with_a_certificate_from_files_and_ends_on_sigterm() {
	let folder = folder("run-files");
	let (certificate, key, root) =
		nibkeep_relay::testing::self_signed(&folder).expect("a certificate");
	let (certificate, key) = (
		certificate.to_str().expect("UTF-8").to_owned(),
		key.to_str().expect("UTF-8").to_owned(),
	);
	let mut arguments = LOCAL.to_vec();
	arguments.extend(["--certificate", &certificate, "--key", &key]);
	let mut running = Running::start(&arguments, &[]);
	let started = running.line("nibrelay ");
	assert_eq!(
		started,
		format!(
			"nibrelay {} forwards for every device, each connection up to 1024 KiB each second.",
			env!("CARGO_PKG_VERSION")
		)
	);
	assert_eq!(
		running.line("It serves"),
		format!("It serves the certificate in {certificate}.")
	);
	let ports = running.line("Taking connections");
	// The URL as a replica's statement names the relay, with no path.
	let https = Running::address(&ports, "HTTPS");
	assert!(
		ports.starts_with(&format!(
			"Taking connections for https://localhost:{}: HTTPS at ",
			https.port()
		)),
		"{ports}"
	);
	let relay = relay(&ports);

	let (a, b) = (
		endpoint(&relay, &root, SecretKey::generate()).await,
		endpoint(&relay, &root, SecretKey::generate()).await,
	);
	assert_eq!(home_relay(&a).await, Ok(()));
	assert_eq!(home_relay(&b).await, Ok(()));
	let server = b.clone();
	tokio::spawn(async move {
		let Some(incoming) = server.accept().await else {
			return;
		};
		let Ok(connection) = incoming.await else {
			return;
		};
		let Ok((mut send, mut receive)) = connection.accept_bi().await else {
			return;
		};
		let Ok(data) = receive.read_to_end(1 << 20).await else {
			return;
		};
		let _ = send.write_all(&data).await;
		let _ = send.finish();
		connection.closed().await;
	});
	let connection = tokio::time::timeout(
		WAIT,
		a.connect(
			EndpointAddr::new(b.id()).with_relay_url(relay.url.clone()),
			ALPN,
		),
	)
	.await
	.expect("within the time")
	.expect("connects");
	let (mut send, mut receive) = connection.open_bi().await.expect("a stream");
	send.write_all(b"through the relay").await.expect("sent");
	send.finish().expect("finished");
	let back = receive.read_to_end(1024).await.expect("answered");
	assert_eq!(back, b"through the relay");
	connection.close(0u32.into(), b"done");
	a.close().await;
	b.close().await;

	// What scanners send to the HTTP port, as the start of TLS, is theirs to fail: the
	// relay tells nothing of it.
	let http = Running::address(&ports, "HTTP");
	for _ in 0..20 {
		let mut stream = tokio::net::TcpStream::connect(http)
			.await
			.expect("connected");
		stream
			.write_all(b"\x16\x03\x01\x02\x00\x01\x00\x01\xfc\x03\x03\r\n\r\n")
			.await
			.expect("sent");
		let mut answer = Vec::new();
		let _ = tokio::time::timeout(WAIT, stream.read_to_end(&mut answer)).await;
	}

	let (status, rest) = running.end("TERM");
	assert_eq!(status, Some(0));
	assert_eq!(rest, ["Stopped."]);
}

#[cfg(unix)]
#[test]
fn sigint_and_sighup_end_it_with_status_0() {
	let folder = folder("run-signals");
	let (certificate, key, _) =
		nibkeep_relay::testing::self_signed(&folder).expect("a certificate");
	for signal in ["INT", "HUP"] {
		let mut running = Running::start(
			&LOCAL,
			&[
				(
					"NIBKEEP_RELAY_CERTIFICATE",
					certificate.clone().into_os_string(),
				),
				("NIBKEEP_RELAY_KEY", key.clone().into_os_string()),
			],
		);
		running.line("Taking connections");
		assert_eq!(running.signal(signal), Some(0), "SIG{signal}");
	}
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_listed_relay_takes_its_settings_from_the_environment_and_names_whom_it_refused() {
	let folder = folder("run-listed");
	let (certificate, key, root) =
		nibkeep_relay::testing::self_signed(&folder).expect("a certificate");
	let (listed, unlisted) = (SecretKey::generate(), SecretKey::generate());
	let list = folder.join("devices");
	std::fs::write(&list, format!("{}  # a phone\n", listed.public().to_z32())).expect("written");
	let variables = [
		("NIBKEEP_RELAY_HOST", OsString::from("localhost")),
		("NIBKEEP_RELAY_CERTIFICATE", certificate.into_os_string()),
		("NIBKEEP_RELAY_KEY", key.into_os_string()),
		("NIBKEEP_RELAY_LISTEN", OsString::from("127.0.0.1")),
		("NIBKEEP_RELAY_HTTPS_PORT", OsString::from("0")),
		("NIBKEEP_RELAY_HTTP_PORT", OsString::from("0")),
		("NIBKEEP_RELAY_QUIC_PORT", OsString::from("0")),
		("NIBKEEP_RELAY_ACCESS", OsString::from("listed")),
		("NIBKEEP_RELAY_LIST", list.clone().into_os_string()),
		("NIBKEEP_RELAY_RATE", OsString::from("512")),
	];
	let mut running = Running::start(&[], &variables);
	assert_eq!(
		running.line("nibrelay "),
		format!(
			"nibrelay {} forwards for the devices that {} lists, each connection up to 512 KiB each second.",
			env!("CARGO_PKG_VERSION"),
			list.display()
		)
	);
	assert_eq!(running.line("The list"), "The list names 1 device.");
	let relay = relay(&running.line("Taking connections"));
	let refused = endpoint(&relay, &root, unlisted.clone()).await;
	assert_eq!(
		home_relay(&refused).await,
		Err("not listed on this relay".to_owned())
	);
	assert_eq!(
		running.line("Refused"),
		format!(
			"Refused the device {}, which the list does not name.",
			unlisted.public().to_z32()
		)
	);
	refused.close().await;
	let taken = endpoint(&relay, &root, listed).await;
	assert_eq!(home_relay(&taken).await, Ok(()));
	taken.close().await;
	std::fs::write(&list, "not a device\n").expect("written");
	assert_eq!(
		running.line("Line"),
		format!(
			"Line 1 of the list {} is not an endpoint ID in z-base-32. The relay forwards for the devices it listed before.",
			list.display()
		)
	);
	assert_eq!(running.signal("TERM"), Some(0));
}
