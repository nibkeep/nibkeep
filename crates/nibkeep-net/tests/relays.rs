//! Endpoints that reach each other through a relay: `nibrelay`'s server in this process, on
//! 127.0.0.1, with a certificate of its own for `localhost` that the endpoints trust as tests
//! do. The endpoints here send nothing over IP themselves, so all they send goes through it.

use std::net::{Ipv4Addr, TcpListener};
use std::sync::Arc;
use std::time::Duration;

use rustls::pki_types::PrivateKeyDer;
use rustls::pki_types::pem::PemObject as _;

use nibkeep_net::testing::{REACHES_RELAY, TestRelay};
use nibkeep_net::{NetError, Network, Options, Protocol, RelayAway, RelayState};
use nibkeep_sync::Transport;

const TIMEOUT: Duration = Duration::from_secs(20);

/// An endpoint that sends and takes packets only through relays.
const RELAYED: Options = Options {
	direct: false,
	..Options::LOCAL
};

/// Sends a message each way over a connection from `client` to `server`, which `connect`
/// opens, and checks that both sides are bound alike.
fn exchange(
	server: &Network,
	client: &Network,
	connect: impl FnOnce() -> Result<nibkeep_net::Connection, NetError>,
) {
	std::thread::scope(|scope| {
		let accepted = scope.spawn(|| {
			let mut connection = server
				.accept(Some(TIMEOUT))
				.expect("accepts")
				.expect("a connection");
			assert_eq!(connection.peer(), client.endpoint());
			assert_eq!(connection.receive().expect("a message"), b"hello");
			connection.send(b"goodbye").expect("sends");
			let binding = connection.binding();
			connection.close();
			binding
		});
		let mut connection = connect().expect("connects");
		assert_eq!(connection.peer(), server.endpoint());
		connection.send(b"hello").expect("sends");
		assert_eq!(connection.receive().expect("an answer"), b"goodbye");
		let binding = connection.binding();
		connection.close();
		assert_eq!(binding, accepted.join().expect("the server ran"));
	});
}

#[test]
fn an_endpoint_is_reached_through_its_relay_alone() {
	let relay = TestRelay::start();
	let server = Network::start(&[21; 32], RELAYED).expect("starts");
	server
		.set_relay(Some(relay.url()))
		.expect("takes the relay");
	server
		.wait_for_relay(REACHES_RELAY)
		.expect("reaches its relay");
	assert_eq!(server.relay().as_deref(), Some(relay.url()));
	assert!(server.local_addresses().is_empty(), "no socket of its own");
	// The client has no relay of its own, and knows no address of the server's.
	let client = Network::start(&[22; 32], RELAYED).expect("starts");
	exchange(&server, &client, || {
		client.connect_through(
			server.endpoint(),
			&[],
			Some(relay.url()),
			Protocol::Sync,
			TIMEOUT,
		)
	});
}

#[test]
fn an_endpoint_follows_a_change_of_its_relay() {
	let (first, second) = (TestRelay::start(), TestRelay::start());
	let server = Network::start(&[23; 32], RELAYED).expect("starts");
	let client = Network::start(&[24; 32], RELAYED).expect("starts");
	server
		.set_relay(Some(first.url()))
		.expect("takes the relay");
	server
		.wait_for_relay(REACHES_RELAY)
		.expect("reaches its relay");
	exchange(&server, &client, || {
		client.connect_through(
			server.endpoint(),
			&[],
			Some(first.url()),
			Protocol::Sync,
			TIMEOUT,
		)
	});
	server
		.set_relay(Some(second.url()))
		.expect("takes the other");
	server
		.wait_for_relay(REACHES_RELAY)
		.expect("reaches the other");
	assert_eq!(server.relay().as_deref(), Some(second.url()));
	exchange(&server, &client, || {
		client.connect_through(
			server.endpoint(),
			&[],
			Some(second.url()),
			Protocol::Sync,
			TIMEOUT,
		)
	});
	// iroh lets go of the first once it has been idle for a minute.
	server.set_relay(None).expect("takes none");
	assert_eq!(server.relay(), None);
}

#[test]
fn a_relay_that_does_not_read_is_passed_over_and_the_addresses_tried() {
	let server = Network::start(&[28; 32], Options::LOCAL).expect("starts");
	let client = Network::start(&[29; 32], Options::LOCAL).expect("starts");
	// A name that URLs read as an IP address, which iroh would take for another host.
	exchange(&server, &client, || {
		client.connect_through(
			server.endpoint(),
			&server.local_addresses(),
			Some("https://0x7f.1"),
			Protocol::Sync,
			TIMEOUT,
		)
	});
}

#[test]
fn an_endpoint_with_addresses_is_reached_through_its_relay_too() {
	let relay = TestRelay::start();
	let server = Network::start(&[26; 32], Options::LOCAL).expect("starts");
	server
		.set_relay(Some(relay.url()))
		.expect("takes the relay");
	server
		.wait_for_relay(REACHES_RELAY)
		.expect("reaches its relay");
	let client = Network::start(&[27; 32], Options::LOCAL).expect("starts");
	// An address where nothing answers, and the relay.
	let nowhere = "127.0.0.1:9".parse().expect("an address");
	exchange(&server, &client, || {
		client.connect_through(
			server.endpoint(),
			&[nowhere],
			Some(relay.url()),
			Protocol::Sync,
			TIMEOUT,
		)
	});
}

/// The relay's certificate must chain to a root that the endpoint trusts: the public ones,
/// and in tests those of the test relays.
#[test]
fn a_relay_whose_certificate_is_not_trusted_is_not_reached() {
	let relay = TestRelay::untrusted();
	let server = Network::start(&[28; 32], RELAYED).expect("starts");
	server
		.set_relay(Some(relay.url()))
		.expect("takes the relay");
	let error = server
		.wait_for_relay(Duration::from_secs(8))
		.expect_err("never reaches it");
	assert!(matches!(error, RelayAway::NotReached(_)), "{error:?}");
	assert_ne!(error.to_string(), "");
	// Nor does it refuse, as far as the endpoint can tell.
	assert_eq!(server.relay_refusal(relay.url(), TIMEOUT), None);
	let other = Network::start(&[35; 32], RELAYED).expect("starts");
	assert_eq!(other.relay_refusal(relay.url(), TIMEOUT), None);
}

/// A program that people use trusts a test relay only where a build with debug assertions is
/// asked to, by the relay and its certificate's file, as `nib` takes them from
/// `NIBKEEP_TEST_RELAY`; with no QUIC address discovery, which the HTTPS probes do without.
#[test]
fn a_test_relay_is_trusted_as_given_with_its_certificate_file() {
	let relay = TestRelay::untrusted();
	let folder = std::env::temp_dir().join(format!("nibkeep-test-relay-{}", std::process::id()));
	std::fs::create_dir_all(&folder).expect("makes a folder");
	let file = folder.join("relay certificate.der");
	std::fs::write(&file, relay.certificate()).expect("writes");
	for wrong in [
		String::new(),
		relay.url().to_owned(),
		format!("{} {}", relay.url(), folder.join("none").display()),
		format!("http://localhost {}", file.display()),
	] {
		assert!(
			nibkeep_net::trust_test_relay_given(&wrong).is_err(),
			"{wrong}"
		);
	}
	nibkeep_net::trust_test_relay_given(&format!("{} {}", relay.url(), file.display()))
		.expect("trusts it");
	std::fs::remove_dir_all(&folder).expect("removes");
	let server = Network::start(&[29; 32], RELAYED).expect("starts");
	server
		.set_relay(Some(relay.url()))
		.expect("takes the relay");
	server.wait_for_relay(REACHES_RELAY).expect("reaches it");
	let client = Network::start(&[30; 32], RELAYED).expect("starts");
	exchange(&server, &client, || {
		client.connect_through(
			server.endpoint(),
			&[],
			Some(relay.url()),
			Protocol::Sync,
			TIMEOUT,
		)
	});
}

/// A server on 127.0.0.1 whose TLS offers X25519 alone, as a relay's would without the
/// hybrid key exchange, with a certificate for `localhost` that the endpoints trust: where it
/// is reached, `https://localhost:PORT`.
fn classical_server() -> String {
	let folder = std::env::temp_dir().join(format!("nibkeep-classical-{}", std::process::id()));
	std::fs::create_dir_all(&folder).expect("makes a folder");
	let (_, key, certificate) =
		nibkeep_relay::testing::self_signed(&folder).expect("a certificate");
	let key = PrivateKeyDer::from_pem_file(&key).expect("its key");
	std::fs::remove_dir_all(&folder).expect("removes");
	let provider = rustls::crypto::CryptoProvider {
		kx_groups: vec![rustls::crypto::ring::kx_group::X25519],
		..rustls::crypto::ring::default_provider()
	};
	let config = Arc::new(
		rustls::ServerConfig::builder_with_provider(Arc::new(provider))
			.with_protocol_versions(&[&rustls::version::TLS13])
			.expect("TLS 1.3")
			.with_no_client_auth()
			.with_single_cert(vec![certificate.clone()], key)
			.expect("a certificate and its key"),
	);
	let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("listens");
	let url = format!(
		"https://localhost:{}",
		listener.local_addr().expect("an address").port()
	);
	nibkeep_net::trust_test_relay(&url, &certificate, None).expect("trusts it");
	std::thread::spawn(move || {
		for mut stream in listener.incoming().flatten() {
			let config = Arc::clone(&config);
			std::thread::spawn(move || {
				if let Ok(mut connection) = rustls::ServerConnection::new(config) {
					let _ = connection.complete_io(&mut stream);
				}
			});
		}
	});
	url
}

/// A relay whose TLS offers only classical key exchanges shares no key exchange with a
/// replica, which offers X25519MLKEM768 alone.
#[test]
fn a_relay_without_the_hybrid_key_exchange_is_not_reached() {
	let relay = classical_server();
	let server = Network::start(&[29; 32], RELAYED).expect("starts");
	server.set_relay(Some(&relay)).expect("takes the relay");
	assert!(server.wait_for_relay(Duration::from_secs(8)).is_err());
}

/// A relay that lists the endpoints it forwards for forwards nothing for another.
#[test]
fn a_relay_that_refuses_the_caller_does_not_reach_the_peer() {
	let relay = TestRelay::listing(&[nibkeep_net::endpoint_of(&[30; 32])]);
	let client = Network::start(&[31; 32], RELAYED).expect("starts");
	let server = Network::start(&[30; 32], RELAYED).expect("starts");
	server
		.set_relay(Some(relay.url()))
		.expect("takes the relay");
	server
		.wait_for_relay(REACHES_RELAY)
		.expect("reaches its relay");
	assert!(
		client
			.connect_through(
				server.endpoint(),
				&[],
				Some(relay.url()),
				Protocol::Sync,
				Duration::from_secs(5),
			)
			.is_err()
	);
}

/// What a relay that lists the endpoints it forwards for says to another.
const NOT_LISTED: &str = "not listed on this relay";

/// An endpoint whose home relay does not list it learns so, and not only that it is away.
#[test]
fn a_home_relay_that_refuses_the_endpoint_says_so() {
	let relay = TestRelay::listing(&[]);
	let server = Network::start(&[36; 32], RELAYED).expect("starts");
	server
		.set_relay(Some(relay.url()))
		.expect("takes the relay");
	let started = std::time::Instant::now();
	while !matches!(server.relay_state(), Some((_, RelayState::Refused(_)))) {
		assert!(
			started.elapsed() < REACHES_RELAY,
			"{:?}",
			server.relay_state()
		);
		std::thread::sleep(Duration::from_millis(100));
	}
	assert_eq!(
		server.wait_for_relay(Duration::from_millis(500)),
		Err(RelayAway::Refused(NOT_LISTED.to_owned()))
	);
	assert_eq!(
		server.relay_refusal(relay.url(), TIMEOUT).as_deref(),
		Some(NOT_LISTED)
	);
}

/// While a try to reach the home relay is under way, the endpoint waits for how it ends.
#[test]
fn a_home_relay_asked_while_it_is_tried_is_waited_for() {
	let relay = TestRelay::listing(&[nibkeep_net::endpoint_of(&[44; 32])]);
	let refused = Network::start(&[45; 32], RELAYED).expect("starts");
	refused
		.set_relay(Some(relay.url()))
		.expect("takes the relay");
	assert_eq!(
		refused.relay_refusal(relay.url(), REACHES_RELAY).as_deref(),
		Some(NOT_LISTED)
	);
	let listed = Network::start(&[44; 32], RELAYED).expect("starts");
	listed
		.set_relay(Some(relay.url()))
		.expect("takes the relay");
	assert_eq!(listed.relay_refusal(relay.url(), REACHES_RELAY), None);
	assert!(matches!(
		listed.relay_state(),
		Some((_, RelayState::Connected))
	));
}

/// iroh tells nothing of a peer's relay that refuses the caller, so the caller asks it.
#[test]
fn a_peers_relay_that_refuses_the_caller_says_so_when_asked() {
	let relay = TestRelay::listing(&[nibkeep_net::endpoint_of(&[37; 32])]);
	let refused = Network::start(&[38; 32], RELAYED).expect("starts");
	assert_eq!(
		refused.relay_refusal(relay.url(), TIMEOUT).as_deref(),
		Some(NOT_LISTED)
	);
	let listed = Network::start(&[37; 32], RELAYED).expect("starts");
	assert_eq!(listed.relay_refusal(relay.url(), TIMEOUT), None);
	// Nor does one that is not there, or no relay at all.
	let gone = relay.url().to_owned();
	drop(relay);
	assert_eq!(refused.relay_refusal(&gone, TIMEOUT), None);
	assert_eq!(refused.relay_refusal("https://0x7f.1", TIMEOUT), None);
}

/// Asking a relay leaves the endpoint's own connection to it in place: its peers reach it
/// there before and after.
#[test]
fn asking_a_relay_leaves_connections_through_it() {
	let relay = TestRelay::start();
	let server = Network::start(&[39; 32], RELAYED).expect("starts");
	server
		.set_relay(Some(relay.url()))
		.expect("takes the relay");
	server
		.wait_for_relay(REACHES_RELAY)
		.expect("reaches its relay");
	let client = Network::start(&[40; 32], RELAYED).expect("starts");
	for _ in 0..2 {
		exchange(&server, &client, || {
			client.connect_through(
				server.endpoint(),
				&[],
				Some(relay.url()),
				Protocol::Sync,
				TIMEOUT,
			)
		});
		// The client is connected to the relay as this asks, and the server as its home.
		assert_eq!(client.relay_refusal(relay.url(), TIMEOUT), None);
		assert_eq!(server.relay_refusal(relay.url(), TIMEOUT), None);
	}
}

#[test]
fn a_relay_is_https_with_a_host_and_nothing_else() {
	let network = Network::start(&[32; 32], RELAYED).expect("starts");
	for wrong in [
		"http://relay.example.org",
		"relay.example.org",
		"https://",
		"https://relay.example.org/path",
		"https://relay.example.org/?query",
		"https://user@relay.example.org",
		"https://relay.example.org#part",
		"https://relay.123",
		"https://nas.example.0x1",
		"https://0x7f.1",
		"https://xn--a.example.org",
	] {
		assert!(network.set_relay(Some(wrong)).is_err(), "{wrong}");
	}
	assert_eq!(network.relay(), None);
	for right in [
		"https://relay.example.org:8443",
		"https://Relay.Example.org",
		"https://203.0.113.9",
		"https://[2001:db8::9]:8443",
		"https://localhost:1",
	] {
		network.set_relay(Some(right)).expect(right);
		assert!(nibkeep_net::reads_as_relay(right), "{right}");
	}
	assert!(!nibkeep_net::reads_as_relay("https://0x7f.1"));
}

/// Without direct connections, an endpoint has no socket of its own to announce.
#[test]
fn discovery_needs_direct_connections() {
	let started = Network::start(
		&[33; 32],
		Options {
			discovery: true,
			..RELAYED
		},
	);
	assert!(matches!(started, Err(NetError::Start(_))));
}
