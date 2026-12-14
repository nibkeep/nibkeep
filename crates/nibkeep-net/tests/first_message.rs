//! What an endpoint that takes connections waits for: each connection's first message
//! within 10 seconds, and no more connections from endpoints that it does not know at once
//! than may wait; one from an endpoint that it knows waits all the same.

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use iroh::endpoint::{Connection as Quic, SendStream};
use nibkeep_net::{MOST_WAITING, Network, Options, Protocol};
use nibkeep_sync::Transport;

use crate::kx;

const TIMEOUT: Duration = Duration::from_secs(20);

/// An endpoint of iroh's own, which connects as a replica does, with the secret `secret`.
async fn raw(secret: &[u8; 32]) -> iroh::Endpoint {
	iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
		.crypto_provider(kx::provider())
		.secret_key(iroh::SecretKey::from_bytes(secret))
		.bind()
		.await
		.expect("binds")
}

/// Connects `client` to `server` to sync, and sends two bytes of a message's length,
/// then nothing, on a stream that stays open while what this returns does: a stream that
/// goes ends. Or why the server closed the connection first.
async fn stall(
	client: &iroh::Endpoint,
	server: &Network,
	addresses: &[SocketAddr],
) -> Result<(Quic, SendStream), String> {
	let id = iroh::EndpointId::from_bytes(&server.endpoint()).expect("an endpoint ID");
	let address =
		iroh::EndpointAddr::from_parts(id, addresses.iter().copied().map(iroh::TransportAddr::Ip));
	let connection = client
		.connect(address, b"nibkeep/sync/2")
		.await
		.expect("connects");
	let stream = async {
		let (mut send, _) = connection.open_bi().await.ok()?;
		send.write_all(&[0, 0]).await.ok()?;
		Some(send)
	}
	.await;
	match stream {
		Some(stream) => Ok((connection, stream)),
		// A stream that the close reaches says only that the connection is lost, so the
		// connection says why: the close may come before the stream opens or after.
		None => Err(tokio::time::timeout(TIMEOUT, connection.closed())
			.await
			.map_or_else(|_| "not closed".to_owned(), |why| why.to_string())),
	}
}

#[test]
fn a_connection_without_its_first_message_in_time_is_closed_and_never_taken() {
	let server = Network::start(&[31; 32], Options::LOCAL).expect("starts");
	let addresses = server.local_addresses();
	let runtime = tokio::runtime::Runtime::new().expect("a runtime");
	let (waited, why) = runtime.block_on(async {
		let client = raw(&[32; 32]).await;
		let (connection, _stream) = stall(&client, &server, &addresses).await.expect("stalls");
		let started = Instant::now();
		let why = tokio::time::timeout(TIMEOUT, connection.closed())
			.await
			.expect("closed in time");
		(started.elapsed(), why.to_string())
	});
	assert!(
		(Duration::from_secs(9)..Duration::from_secs(13)).contains(&waited),
		"{waited:?}"
	);
	assert!(why.contains("no first message in time"), "{why}");
	assert!(
		server
			.accept(Some(Duration::from_millis(200)))
			.expect("waits")
			.is_none(),
		"taken"
	);
}

#[test]
fn connections_over_those_that_may_wait_are_closed_but_from_an_endpoint_known() {
	let server = Network::start(&[33; 32], Options::LOCAL).expect("starts");
	let addresses = server.local_addresses();
	let known = Network::start(&[34; 32], Options::LOCAL).expect("starts");
	server.know(BTreeSet::from([known.endpoint()]));
	let runtime = tokio::runtime::Runtime::new().expect("a runtime");
	let (stalled, closed) = runtime.block_on(async {
		let stranger = raw(&[35; 32]).await;
		let mut stalled = Vec::new();
		let mut closed = Vec::new();
		for _ in 0..MOST_WAITING + 4 {
			match stall(&stranger, &server, &addresses).await {
				Ok(stalling) => stalled.push(stalling),
				Err(why) => closed.push(why),
			}
		}
		// Those over the limit are closed at once; the others wait.
		let waits: Vec<_> = stalled
			.iter()
			.map(|(connection, _)| {
				let connection = connection.clone();
				tokio::spawn(async move {
					tokio::time::timeout(Duration::from_secs(3), connection.closed())
						.await
						.ok()
						.map(|why| why.to_string())
				})
			})
			.collect();
		for wait in waits {
			if let Some(why) = wait.await.expect("ran") {
				closed.push(why);
			}
		}
		(stalled, closed)
	});
	assert_eq!(closed.len(), 4, "{closed:?}");
	assert!(
		closed
			.iter()
			.all(|why| why.contains("too many connections wait")),
		"{closed:?}"
	);
	// A known endpoint's connection is taken meanwhile.
	std::thread::scope(|scope| {
		let taken = scope.spawn(|| {
			let mut connection = server
				.accept(Some(TIMEOUT))
				.expect("accepts")
				.expect("a connection");
			assert_eq!(connection.peer(), known.endpoint());
			assert_eq!(connection.first_message(), Some(&b"known"[..]));
			assert_eq!(connection.receive().expect("a message"), b"known");
			connection.close();
		});
		let mut connection = known
			.connect_at(server.endpoint(), &addresses, Protocol::Sync, TIMEOUT)
			.expect("connects");
		connection.send(b"known").expect("sends");
		connection.close();
		taken.join().expect("ran");
	});
	drop(stalled);
}
