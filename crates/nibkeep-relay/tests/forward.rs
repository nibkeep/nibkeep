//! Forwarding between endpoints, and the TLS that a relay speaks with them.

use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::{Duration, Instant};

use iroh::endpoint::presets;
use iroh::tls::CaTlsConfig;
use iroh::{Endpoint, EndpointAddr, RelayMap, RelayMode, Watcher as _};
use nibkeep_relay::forward::Access;
use nibkeep_relay::testing::{self, Local};
use rustls::NamedGroup;
use rustls::crypto::CryptoProvider;

use crate::{ALPN, WAIT, endpoint, events, folder, home_relay, new_key, tls_handshake};

/// Echoes every stream of every connection that the endpoint takes, until it closes.
fn serve_echo(endpoint: Endpoint) {
	tokio::spawn(async move {
		while let Some(incoming) = endpoint.accept().await {
			tokio::spawn(async move {
				let Ok(connection) = incoming.await else {
					return;
				};
				while let Ok((mut send, mut receive)) = connection.accept_bi().await {
					let Ok(data) = receive.read_to_end(4 << 20).await else {
						return;
					};
					let _ = send.write_all(&data).await;
					let _ = send.finish();
				}
			});
		}
	});
}

/// Sends `size` bytes to `to` and reads them back; returns how long that took.
async fn echo(from: &Endpoint, to: EndpointAddr, size: usize) -> Duration {
	let started = Instant::now();
	let connection = tokio::time::timeout(WAIT, from.connect(to, ALPN))
		.await
		.expect("connects within the time")
		.expect("connects");
	let (mut send, mut receive) = connection.open_bi().await.expect("a stream");
	let data: Vec<u8> = (0..size)
		.map(|index| u8::try_from(index % 251).expect("below 251"))
		.collect();
	send.write_all(&data).await.expect("sent");
	send.finish().expect("finished");
	let back = tokio::time::timeout(WAIT, receive.read_to_end(size * 2))
		.await
		.expect("answers within the time")
		.expect("answers");
	assert_eq!(back, data);
	let elapsed = started.elapsed();
	connection.close(0u32.into(), b"done");
	elapsed
}

#[tokio::test(flavor = "multi_thread")]
async fn two_replicas_endpoints_reach_each_other_through_the_relay_alone() {
	let folder = folder("forward-through-the-relay");
	let (events, _) = events();
	let relay = Local::start(
		testing::settings(&folder, Access::Open).expect("settings"),
		events,
	)
	.await
	.expect("a relay");
	let a = endpoint(&relay, new_key()).await;
	let b = endpoint(&relay, new_key()).await;
	assert_eq!(home_relay(&a).await, Ok(()));
	assert_eq!(home_relay(&b).await, Ok(()));
	serve_echo(b.clone());
	// Neither has an address of its own, so only the relay can carry their connection.
	let to = EndpointAddr::new(b.id()).with_relay_url(relay.url().clone());
	echo(&a, to.clone(), 256 << 10).await;
	// Both ways.
	serve_echo(a.clone());
	echo(
		&b,
		EndpointAddr::new(a.id()).with_relay_url(relay.url().clone()),
		1024,
	)
	.await;
	a.close().await;
	b.close().await;
	relay.stop().await.expect("stops");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_relay_limits_the_rate_of_each_connection() {
	let folder = folder("forward-rate");
	let (events, _) = events();
	let mut settings = testing::settings(&folder, Access::Open).expect("settings");
	let rate = 128 << 10;
	settings.rate = NonZeroU32::new(rate);
	let relay = Local::start(settings, events).await.expect("a relay");
	let a = endpoint(&relay, new_key()).await;
	let b = endpoint(&relay, new_key()).await;
	serve_echo(b.clone());
	let size = 384 << 10;
	let elapsed = echo(
		&a,
		EndpointAddr::new(b.id()).with_relay_url(relay.url().clone()),
		size,
	)
	.await;
	// Each side sends the data once; what one may send at once is a tenth of a second's worth.
	let least = Duration::from_secs_f64(
		f64::from(u32::try_from(size).expect("small")) / f64::from(rate) - 0.1,
	);
	assert!(
		elapsed >= least,
		"{size} bytes went there and back in {elapsed:?}"
	);
	a.close().await;
	b.close().await;
}

/// ring's provider with X25519 alone, as a client that knows no post-quantum key exchange.
fn classical() -> Arc<CryptoProvider> {
	Arc::new(CryptoProvider {
		kx_groups: vec![rustls::crypto::ring::kx_group::X25519],
		..rustls::crypto::ring::default_provider()
	})
}

/// The HTTPS port takes X25519 too, for certificate authorities, and a
/// replica, which offers X25519MLKEM768 alone, still agrees on it.
#[tokio::test(flavor = "multi_thread")]
async fn the_https_port_agrees_on_the_hybrid_with_replicas_and_on_x25519_with_others() {
	let folder = folder("forward-https-groups");
	let (events, _) = events();
	let relay = Local::start(
		testing::settings(&folder, Access::Open).expect("settings"),
		events,
	)
	.await
	.expect("a relay");
	let https = relay.relay().https_address();
	assert_eq!(
		tls_handshake(https, nibkeep_tls::provider(), relay.certificate()).await,
		Ok(NamedGroup::X25519MLKEM768)
	);
	assert_eq!(
		tls_handshake(
			https,
			nibkeep_tls::provider_with_x25519(),
			relay.certificate()
		)
		.await,
		Ok(NamedGroup::X25519MLKEM768)
	);
	assert_eq!(
		tls_handshake(https, classical(), relay.certificate()).await,
		Ok(NamedGroup::X25519)
	);
}

/// Waits until the endpoint learns its address from the relay's QUIC port.
async fn observed_address(endpoint: &Endpoint) -> Option<SocketAddr> {
	let mut reports = endpoint.net_report();
	let deadline = Instant::now() + WAIT;
	while Instant::now() < deadline {
		if let Some(address) = reports.get().and_then(|report| report.global_v4) {
			return Some(address.into());
		}
		tokio::time::sleep(Duration::from_millis(50)).await;
	}
	None
}

/// The QUIC port tells an endpoint the address it came from, so that iroh can try a direct
/// connection; it takes the HTTPS port's TLS settings, X25519 included.
#[tokio::test(flavor = "multi_thread")]
async fn the_quic_port_tells_an_endpoint_its_address() {
	let folder = folder("forward-quic");
	let (events, _) = events();
	let relay = Local::start(
		testing::settings(&folder, Access::Open).expect("settings"),
		events,
	)
	.await
	.expect("a relay");
	for provider in [nibkeep_tls::provider(), classical()] {
		let endpoint = Endpoint::builder(presets::Empty)
			.crypto_provider(provider)
			.relay_mode(RelayMode::Custom(RelayMap::from(relay.config())))
			.ca_tls_config(CaTlsConfig::custom_roots([relay.certificate().clone()]))
			.bind()
			.await
			.expect("an endpoint");
		let observed = observed_address(&endpoint)
			.await
			.expect("an observed address");
		assert!(observed.ip().is_loopback(), "{observed}");
		endpoint.close().await;
	}
}
