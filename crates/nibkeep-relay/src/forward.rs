//! The forward function: iroh's relay server, with NibKeep's key exchange, its certificate
//! from an ACME authority or from files, and its access open or listed
//! ([technical design](https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#107-relays)).
//!
//! A relay serves three ports. HTTPS carries iroh's relay protocol, through which
//! endpoints that cannot reach each other exchange QUIC's packets, sealed; HTTP answers
//! the checks for captive portals; QUIC tells an endpoint the address that its packets come
//! from, so that iroh can try a direct connection.

mod files;
mod list;
mod settled;

use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use iroh_base::{EndpointId, RelayUrl};
use iroh_relay::http::ProtocolVersion;
use iroh_relay::server::{
	AcmeConfig, CertConfig, ClientRateLimit, Limits, QuicConfig, RelayConfig, RelayUrls, Server,
	ServerConfig, TlsConfig,
};
use iroh_relay::tls::CaTlsConfig;
use rustls::pki_types::CertificateDer;
use tokio::task::JoinHandle;

pub use self::files::CertificateError;
pub use self::list::ListError;

/// The HTTPS port, which carries iroh's relay protocol, and where an ACME authority checks
/// the relay's name.
pub const HTTPS_PORT: u16 = 443;

/// The HTTP port, which answers the checks for captive portals.
pub const HTTP_PORT: u16 = 80;

/// The UDP port of QUIC address discovery: iroh's, where endpoints look for it.
pub const QUIC_PORT: u16 = iroh_relay::defaults::DEFAULT_RELAY_QUIC_PORT;

/// What an open relay lets each connection send, unless told otherwise: 1 MiB each second.
pub const OPEN_RATE: NonZeroU32 = NonZeroU32::new(1 << 20).expect("not zero");

/// The least rate that a relay takes, in bytes each second: iroh's relay counts what a
/// connection may send in tenths of a second.
pub const LEAST_RATE: u32 = 10;

/// How often a relay looks whether its list and its certificate's files changed.
pub const WATCH: Duration = Duration::from_secs(2);

/// Let's Encrypt's ACME directory.
pub const LETS_ENCRYPT: &str = "https://acme-v02.api.letsencrypt.org/directory";

/// The ACME directory of Let's Encrypt's staging environment, whose certificates no system
/// trusts, for trying a relay without its limits on new certificates.
pub const LETS_ENCRYPT_STAGING: &str = "https://acme-staging-v02.api.letsencrypt.org/directory";

/// How a relay runs.
#[derive(Debug, Clone)]
pub struct Settings {
	/// The DNS name at which devices reach the relay, such as `relay.example.org`, which its
	/// certificate names.
	pub host: String,
	/// Where its certificate comes from.
	pub certificate: Certificate,
	/// The address it takes connections at: by default `::`, every address of IPv6 and IPv4.
	pub listen: IpAddr,
	/// Its ports.
	pub ports: Ports,
	/// For whom it forwards.
	pub access: Access,
	/// For whom a listed relay forwards beside those its list names, as its mailboxes tell:
	/// asked for each endpoint that the list does not name, as it connects and then every
	/// five [`watch`](Self::watch), for one that they admit no more is let go.
	pub admits: Option<Admits>,
	/// What each connection may send through it, in bytes each second, at least
	/// [`LEAST_RATE`]; with `None`, as much as it can.
	pub rate: Option<NonZeroU32>,
	/// How often it looks whether its list and its certificate's files changed.
	pub watch: Duration,
}

impl Settings {
	/// A relay at `host`, on every address, at the usual ports, which looks every
	/// [`WATCH`] whether its files changed; an open relay limits each connection to
	/// [`OPEN_RATE`], and a listed one sets no limit.
	#[must_use]
	pub fn new(host: String, certificate: Certificate, access: Access) -> Self {
		let rate = matches!(access, Access::Open).then_some(OPEN_RATE);
		Self {
			host,
			certificate,
			listen: Ipv6Addr::UNSPECIFIED.into(),
			ports: Ports::default(),
			access,
			admits: None,
			rate,
			watch: WATCH,
		}
	}
}

/// Whether a listed relay forwards for an endpoint that its list does not name: one whose key
/// stands in a mailbox, or that presented a guest pass in the last hour
/// ([`MailboxStore::forwards`](crate::mailbox::MailboxStore::forwards)). It may block: the
/// relay asks it on a thread of its own.
#[derive(Clone)]
pub struct Admits(Arc<Asks>);

/// What tells an [`Admits`] about an endpoint.
type Asks = dyn Fn(&EndpointId) -> Option<bool> + Send + Sync;

impl Admits {
	/// Admits what `admits` says yes to. Where it says `None`, as it cannot tell now, such as
	/// while its store does not read, the relay lets no new endpoint in, and lets none of
	/// those connected go.
	pub fn new(admits: impl Fn(&EndpointId) -> Option<bool> + Send + Sync + 'static) -> Self {
		Self(Arc::new(admits))
	}
}

impl std::fmt::Debug for Admits {
	fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		formatter.write_str("Admits")
	}
}

/// A relay's ports; 0 takes any free one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ports {
	/// The TCP port of HTTPS, iroh's relay protocol.
	pub https: u16,
	/// The TCP port of HTTP, the checks for captive portals.
	pub http: u16,
	/// The UDP port of QUIC address discovery.
	pub quic: u16,
}

impl Default for Ports {
	fn default() -> Self {
		Self {
			https: HTTPS_PORT,
			http: HTTP_PORT,
			quic: QUIC_PORT,
		}
	}
}

/// Where a relay's certificate comes from.
#[derive(Debug, Clone)]
pub enum Certificate {
	/// From an ACME authority, which checks on the HTTPS port that the relay holds its name
	/// (TLS-ALPN-01), and renewed by it.
	Acme(Acme),
	/// From files in PEM, read again when they change: the certificate, followed by those
	/// that issued it, and its private key.
	Files {
		/// The certificate's file.
		certificate: PathBuf,
		/// The private key's file.
		key: PathBuf,
	},
}

/// A certificate from an ACME authority.
#[derive(Debug, Clone)]
pub struct Acme {
	/// The authority's ACME directory.
	pub directory: String,
	/// The folder that keeps the account and the certificate, so that a restart asks for no
	/// new certificate.
	pub cache: PathBuf,
	/// Roots that the authority's own certificate may come from, besides those that iroh
	/// embeds, such as a test authority's.
	pub roots: Vec<CertificateDer<'static>>,
}

impl Acme {
	/// Let's Encrypt, or its staging environment, keeping its account and certificate in
	/// `cache`.
	#[must_use]
	pub fn lets_encrypt(cache: PathBuf, staging: bool) -> Self {
		let directory = if staging {
			LETS_ENCRYPT_STAGING
		} else {
			LETS_ENCRYPT
		};
		Self {
			directory: directory.to_owned(),
			cache,
			roots: Vec::new(),
		}
	}
}

/// For whom a relay forwards.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Access {
	/// Every endpoint.
	Open,
	/// The endpoints that a file lists: an endpoint ID in z-base-32 on each line, as a link
	/// names a device; a `#` begins a comment. The relay reads it again when it changes.
	Listed(PathBuf),
}

/// What a relay tells as it runs.
#[derive(Debug)]
#[non_exhaustive]
pub enum Event {
	/// It read its list anew.
	Listed {
		/// How many endpoints the list names.
		endpoints: usize,
	},
	/// Its list changed, but does not read: it forwards for the endpoints it listed before.
	ListNotRead(ListError),
	/// It read its certificate and key anew.
	CertificateRead,
	/// Its certificate's files changed, but do not read as a certificate and its key: it
	/// serves the last pair that did.
	CertificateNotRead(CertificateError),
	/// It refused an endpoint that its list does not name. It tells this at most once
	/// each 10 seconds, as anyone can make keys and connect.
	Refused {
		/// The endpoint.
		endpoint: EndpointId,
		/// How many others it refused since it last told one.
		others: usize,
	},
}

/// Where a relay tells what it does.
pub type Events = Arc<dyn Fn(Event) + Send + Sync>;

/// Why a relay does not run.
#[derive(Debug, thiserror::Error)]
pub enum Error {
	/// The host is no DNS name.
	#[error("{0:?} is not a host name that a relay can have")]
	Host(String),
	/// The rate is below [`LEAST_RATE`].
	#[error("a relay takes a rate of at least {LEAST_RATE} bytes each second")]
	Rate,
	/// Its list does not read.
	#[error(transparent)]
	List(#[from] ListError),
	/// Its certificate and key do not read.
	#[error(transparent)]
	Certificate(#[from] CertificateError),
	/// Its server could not start, as when another program has one of its ports.
	#[error("{0}")]
	Start(String),
	/// Its server stopped by itself.
	#[error("the server stopped: {0}")]
	Stopped(String),
}

impl Error {
	/// Whether the settings do not hold, the files they name included, so that the relay
	/// cannot start until a person changes them: a service manager should not start it
	/// again by itself. Its server failing, as when another program has one of its ports,
	/// is not.
	#[must_use]
	pub fn is_settings(&self) -> bool {
		matches!(
			self,
			Self::Host(_) | Self::Rate | Self::List(_) | Self::Certificate(_)
		)
	}
}

/// A running relay, which stops when dropped.
#[derive(Debug)]
pub struct Relay {
	server: Server,
	url: RelayUrl,
	https: SocketAddr,
	http: SocketAddr,
	quic: SocketAddr,
	watchers: Watchers,
}

/// The tasks that watch a relay's files, which end when dropped.
#[derive(Debug, Default)]
struct Watchers(Vec<JoinHandle<()>>);

impl Drop for Watchers {
	fn drop(&mut self) {
		for watcher in &self.0 {
			watcher.abort();
		}
	}
}

impl Relay {
	/// Starts a relay; it tells `events` what it does. It must be called within Tokio's
	/// runtime, with I/O and time.
	///
	/// # Errors
	///
	/// If the settings do not hold, the list or the certificate do not read, or the server
	/// cannot start, as when another program has one of its ports.
	pub async fn start(settings: Settings, events: Events) -> Result<Self, Error> {
		let host = host_name(&settings.host)?;
		if settings.rate.is_some_and(|rate| rate.get() < LEAST_RATE) {
			return Err(Error::Rate);
		}
		let (certificate, files) = tls(&settings.certificate, &host).await?;
		let mut watchers = Watchers::default();
		let listed = match &settings.access {
			Access::Open => None,
			Access::Listed(path) => {
				let (listed, seen) =
					list::Listed::read(path.clone(), settings.admits.clone(), Arc::clone(&events))
						.await?;
				Some((Arc::new(listed), seen))
			}
		};
		let mut relay = RelayConfig::new((settings.listen, settings.ports.http));
		relay.tls = Some(TlsConfig::new(
			(settings.listen, settings.ports.https),
			certificate,
		));
		let mut limits = Limits::default();
		limits.client_rx = settings.rate.map(ClientRateLimit::new);
		relay.limits = limits;
		if let Some((listed, _)) = &listed {
			relay.access = Arc::clone(listed) as _;
		}
		// Endpoints sign the URL they reach the relay at, so that no other relay can pass
		// their signature on (iroh's relay protocol, version 3); a port is known once taken.
		relay.min_protocol_version = ProtocolVersion::V3;
		relay.relay_urls = Some(relay_urls(&host, settings.ports.https)?);
		let mut config = ServerConfig::default();
		config.relay = Some(relay);
		config.quic = Some(QuicConfig::new((settings.listen, settings.ports.quic)));
		config.metrics_addr = None;
		let server = Server::spawn(config)
			.await
			.map_err(|error| Error::Start(chain(&error)))?;
		let (Some(https), Some(http), Some(quic)) =
			(server.https_addr(), server.http_addr(), server.quic_addr())
		else {
			return Err(Error::Start("a port was not taken".to_owned()));
		};
		let service = server.relay_service().cloned();
		if let Some(service) = &service {
			service.set_relay_urls(relay_urls(&host, https.port())?);
		}
		let url = url(&host, https.port())?;
		if let Some((files, resolver, seen)) = files {
			watchers.0.push(tokio::spawn(files.watch(
				resolver,
				seen,
				settings.watch,
				Arc::clone(&events),
			)));
		}
		if let Some((listed, seen)) = listed {
			let clients = service.map(|service| service.clients().clone());
			if let (Some(admits), Some(clients)) = (&settings.admits, &clients) {
				watchers.0.push(tokio::spawn(list::watch_admitted(
					Arc::clone(&listed),
					admits.clone(),
					clients.clone(),
					settings.watch * 5,
				)));
			}
			watchers.0.push(tokio::spawn(list::watch(
				listed,
				seen,
				clients,
				settings.watch,
			)));
		}
		Ok(Self {
			server,
			url,
			https,
			http,
			quic,
			watchers,
		})
	}

	/// The relay's URL, as devices state it: `https://` and its host, with the HTTPS port
	/// where it is not 443.
	#[must_use]
	pub fn url(&self) -> &RelayUrl {
		&self.url
	}

	/// The address of its HTTPS port.
	#[must_use]
	pub fn https_address(&self) -> SocketAddr {
		self.https
	}

	/// The address of its HTTP port.
	#[must_use]
	pub fn http_address(&self) -> SocketAddr {
		self.http
	}

	/// The address of its QUIC port.
	#[must_use]
	pub fn quic_address(&self) -> SocketAddr {
		self.quic
	}

	/// Waits until the server stops by itself, as it does only when it fails.
	pub async fn ended(&mut self) -> Error {
		match self.server.join().await {
			Ok(Ok(())) => Error::Stopped("without an error".to_owned()),
			Ok(Err(error)) => Error::Stopped(chain(&error)),
			Err(error) => Error::Stopped(error.to_string()),
		}
	}

	/// Stops the relay, closing its connections.
	///
	/// # Errors
	///
	/// If its server had stopped already with an error.
	pub async fn stop(self) -> Result<(), Error> {
		let Self {
			server, watchers, ..
		} = self;
		drop(watchers);
		server
			.shutdown()
			.await
			.map_err(|error| Error::Stopped(chain(&error)))
	}
}

/// The certificate files that the relay watches, with the resolver that serves their pair
/// and what it last found in them.
type Watched = (files::Files, Arc<files::Resolver>, files::Seen);

/// The TLS of the HTTPS port, with its certificate from an ACME authority or from files,
/// and the files to watch.
async fn tls(
	certificate: &Certificate,
	host: &str,
) -> Result<(CertConfig, Option<Watched>), Error> {
	// The HTTPS port offers X25519 after the hybrid, for an ACME authority, which may
	// have no ML-KEM: the ACME client and the answer to the authority's check take this
	// provider too. A replica offers the hybrid alone, so it still agrees on that. QUIC
	// address discovery takes the same (technical design, 10.7).
	let provider = nibkeep_tls::provider_with_x25519();
	let builder = rustls::ServerConfig::builder_with_provider(Arc::clone(&provider))
		.with_protocol_versions(&[&rustls::version::TLS13])
		.map_err(|error| Error::Start(error.to_string()))?
		.with_no_client_auth();
	Ok(match certificate {
		Certificate::Acme(acme) => {
			let mut config = AcmeConfig::new(acme.directory.clone())
				.domains(vec![host.to_owned()])
				.cache_path(acme.cache.clone());
			if !acme.roots.is_empty() {
				config =
					config.tls_config(CaTlsConfig::default().with_extra_roots(acme.roots.clone()));
			}
			let certificate = CertConfig::LetsEncrypt {
				acme_config: config,
				server_config_builder: builder,
			};
			(certificate, None)
		}
		Certificate::Files { certificate, key } => {
			let files = files::Files::new(certificate.clone(), key.clone(), provider);
			let (resolver, seen) = files.resolver().await?;
			let resolver = Arc::new(resolver);
			let config = builder.with_cert_resolver(Arc::clone(&resolver) as _);
			(
				CertConfig::Manual {
					server_config: config,
				},
				Some((files, resolver, seen)),
			)
		}
	})
}

/// The host, as a relay's URL takes it: a DNS name in lowercase, which ends in no dot.
fn host_name(host: &str) -> Result<String, Error> {
	let lowercase = host.to_ascii_lowercase();
	let wrong = || Error::Host(host.to_owned());
	if lowercase.is_empty() || lowercase.ends_with('.') {
		return Err(wrong());
	}
	let url: RelayUrl = format!("https://{lowercase}/")
		.parse()
		.map_err(|_| wrong())?;
	// An IP address has no domain.
	if url.domain() == Some(lowercase.as_str()) && url.port().is_none() {
		Ok(lowercase)
	} else {
		Err(wrong())
	}
}

/// The relay's URL at `port`.
fn url(host: &str, port: u16) -> Result<RelayUrl, Error> {
	let text = if port == HTTPS_PORT {
		format!("https://{host}/")
	} else {
		format!("https://{host}:{port}/")
	};
	text.parse().map_err(|_| Error::Host(host.to_owned()))
}

/// The URLs at which endpoints reach the relay: at its port, and at 443, where a router or
/// a container may send that port to it.
fn relay_urls(host: &str, port: u16) -> Result<RelayUrls, Error> {
	RelayUrls::new([url(host, port)?, url(host, HTTPS_PORT)?])
		.map_err(|_| Error::Host(host.to_owned()))
}

/// An error and the errors under it, as one line.
fn chain(error: &dyn std::error::Error) -> String {
	let mut text = error.to_string();
	let mut source = error.source();
	while let Some(error) = source {
		let more = error.to_string();
		if !text.contains(&more) {
			text.push_str(": ");
			text.push_str(&more);
		}
		source = error.source();
	}
	text
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_host_is_a_dns_name_in_lowercase() {
		assert_eq!(
			host_name("Relay.Example.org").expect("a name"),
			"relay.example.org"
		);
		assert_eq!(host_name("localhost").expect("a name"), "localhost");
		for wrong in [
			"",
			"relay.example.org.",
			"relay.example.org:443",
			"relay.example.org/path",
			"https://relay.example.org",
			"192.0.2.1",
			"[2001:db8::1]",
			"two words",
		] {
			assert!(matches!(host_name(wrong), Err(Error::Host(_))), "{wrong}");
		}
	}

	#[test]
	fn the_url_names_the_port_where_it_is_not_443() {
		assert_eq!(
			url("relay.example.org", 443).expect("a URL").as_str(),
			"https://relay.example.org/"
		);
		assert_eq!(
			url("relay.example.org", 8443).expect("a URL").as_str(),
			"https://relay.example.org:8443/"
		);
		let urls: Vec<_> = relay_urls("relay.example.org", 8443)
			.expect("URLs")
			.iter()
			.map(str::to_owned)
			.collect();
		assert_eq!(urls.len(), 2, "{urls:?}");
		assert_eq!(
			relay_urls("relay.example.org", 443)
				.expect("URLs")
				.iter()
				.count(),
			1
		);
	}
}
