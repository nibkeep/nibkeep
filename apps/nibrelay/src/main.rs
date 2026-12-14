//! `nibrelay`: NibKeep's relay, a server with no keys, which forwards connections between
//! devices that cannot reach each other directly
//! ([technical design](https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#107-relays)).
//! It writes what it does to standard error, as plain lines for the system's journal, and
//! ends on SIGTERM, SIGINT and SIGHUP.

use std::fmt::{self, Write as _};
use std::io::Write as _;
use std::net::IpAddr;
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use clap::{Parser, ValueEnum};
use nibkeep_relay::forward::{
	Access, Acme, Certificate, Event, Events, HTTP_PORT, HTTPS_PORT, QUIC_PORT, Relay, Settings,
};
use tracing::field::{Field, Visit};
use tracing::{Level, Subscriber};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt as _};
use tracing_subscriber::registry::LookupSpan;

/// The program's name.
const PROGRAM: &str = "nibrelay";

/// The program's version, the engine's.
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The most that `--rate` takes, in KiB: iroh's relay counts bytes each second in 32 bits.
const MOST_RATE: u32 = u32::MAX / 1024;

/// NibKeep's relay: forwards connections between devices that cannot reach each other
/// directly, such as a NAS behind a router that forwards no port. It holds no keys and
/// reads no library: what it forwards is sealed. It writes what it does to standard error,
/// and ends on SIGTERM, SIGINT and SIGHUP.
#[derive(Debug, Parser)]
#[command(name = PROGRAM, bin_name = PROGRAM, version = VERSION)]
struct Arguments {
	/// The DNS name at which devices reach the relay, such as relay.example.org, which its
	/// certificate names.
	#[arg(long, value_name = "NAME", env = "NIBKEEP_RELAY_HOST")]
	host: String,
	/// The file of its certificate in PEM, followed by those that issued it, which a tool
	/// such as Certbot renews; it is read again when it changes. Without it and --key, the
	/// relay gets its certificate from Let's Encrypt.
	#[arg(
		long,
		value_name = "FILE",
		env = "NIBKEEP_RELAY_CERTIFICATE",
		requires = "key"
	)]
	certificate: Option<PathBuf>,
	/// The file of the certificate's private key in PEM, read again when it changes.
	#[arg(
		long,
		value_name = "FILE",
		env = "NIBKEEP_RELAY_KEY",
		requires = "certificate"
	)]
	key: Option<PathBuf>,
	/// The folder that keeps its account at Let's Encrypt and its certificate, so that a
	/// restart asks for no new one. Let's Encrypt reaches the relay at its HTTPS port, which
	/// must be 443 to the Internet.
	#[arg(
		long,
		value_name = "FOLDER",
		env = "NIBKEEP_RELAY_ACME_CACHE",
		conflicts_with = "certificate"
	)]
	acme_cache: Option<PathBuf>,
	/// Gets the certificate from Let's Encrypt's staging environment, which no device
	/// trusts, to try a setup without counting against Let's Encrypt's limits.
	#[arg(
		long,
		env = "NIBKEEP_RELAY_ACME_STAGING",
		conflicts_with = "certificate"
	)]
	acme_staging: bool,
	/// The address it takes connections at: by default every address of IPv6 and IPv4; on a
	/// server whose IPv6 is turned off, 0.0.0.0.
	#[arg(
		long,
		value_name = "ADDRESS",
		env = "NIBKEEP_RELAY_LISTEN",
		default_value = "::"
	)]
	listen: IpAddr,
	/// The TCP port of HTTPS, which carries the relay's connections. With 0, any free one.
	#[arg(long, value_name = "PORT", env = "NIBKEEP_RELAY_HTTPS_PORT", default_value_t = HTTPS_PORT)]
	https_port: u16,
	/// The TCP port of HTTP, which answers the checks for captive portals.
	#[arg(long, value_name = "PORT", env = "NIBKEEP_RELAY_HTTP_PORT", default_value_t = HTTP_PORT)]
	http_port: u16,
	/// The UDP port of QUIC address discovery, which tells a device the address it comes
	/// from; devices look for it at 7842.
	#[arg(long, value_name = "PORT", env = "NIBKEEP_RELAY_QUIC_PORT", default_value_t = QUIC_PORT)]
	quic_port: u16,
	/// For whom it forwards: open, for every device, with a limit on each connection's
	/// rate; or listed, for the devices that --list names.
	#[arg(
		long,
		value_enum,
		value_name = "WHO",
		env = "NIBKEEP_RELAY_ACCESS",
		default_value_t = Who::Open
	)]
	access: Who,
	/// The list of a listed relay: the endpoint ID of a device, in z-base-32, as a link
	/// names it, on each line; a # begins a comment. It is read again when it changes.
	#[arg(long, value_name = "FILE", env = "NIBKEEP_RELAY_LIST")]
	list: Option<PathBuf>,
	/// What each connection may send through the relay, in KiB each second; 0 sets no limit.
	/// By default 1024 for an open relay, and no limit for a listed one.
	#[arg(
		long,
		value_name = "KIB",
		env = "NIBKEEP_RELAY_RATE",
		value_parser = clap::value_parser!(u32).range(0..=i64::from(MOST_RATE))
	)]
	rate: Option<u32>,
}

/// For whom a relay forwards.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Who {
	/// Every device, with a limit on each connection's rate.
	Open,
	/// The devices that the list names.
	Listed,
}

fn main() -> ExitCode {
	let arguments = Arguments::parse();
	let settings = match settings(arguments) {
		Ok(settings) => settings,
		Err(why) => {
			line(&format!("{PROGRAM}: {why}"));
			return ExitCode::from(2);
		}
	};
	let _ = tracing::subscriber::set_global_default(
		tracing_subscriber::registry()
			.with(tracing_subscriber::filter::LevelFilter::DEBUG)
			.with(Lines),
	);
	let runtime = match tokio::runtime::Builder::new_multi_thread()
		.enable_all()
		.build()
	{
		Ok(runtime) => runtime,
		Err(error) => {
			line(&format!("{PROGRAM}: {error}"));
			return ExitCode::FAILURE;
		}
	};
	runtime.block_on(serve(settings))
}

/// The relay's settings from the arguments, or why they do not hold.
fn settings(arguments: Arguments) -> Result<Settings, String> {
	let given = |path: Option<PathBuf>| path.filter(|path| !path.as_os_str().is_empty());
	let certificate = match (given(arguments.certificate), given(arguments.key)) {
		(Some(certificate), Some(key)) => Certificate::Files { certificate, key },
		(None, None) => {
			let Some(cache) = given(arguments.acme_cache) else {
				return Err("the relay needs a certificate: --certificate FILE with --key FILE, or one from Let's Encrypt, which needs --acme-cache FOLDER".to_owned());
			};
			Certificate::Acme(Acme::lets_encrypt(cache, arguments.acme_staging))
		}
		_ => return Err("--certificate and --key go together".to_owned()),
	};
	let access = match (arguments.access, given(arguments.list)) {
		(Who::Open, None) => Access::Open,
		(Who::Listed, Some(list)) => Access::Listed(list),
		(Who::Open, Some(_)) => {
			return Err("--list is for a listed relay: add --access listed".to_owned());
		}
		(Who::Listed, None) => return Err("a listed relay needs its list: --list FILE".to_owned()),
	};
	let mut settings = Settings::new(arguments.host, certificate, access);
	settings.listen = arguments.listen;
	settings.ports.https = arguments.https_port;
	settings.ports.http = arguments.http_port;
	settings.ports.quic = arguments.quic_port;
	if let Some(rate) = arguments.rate {
		settings.rate = NonZeroU32::new(rate.saturating_mul(1024));
	}
	Ok(settings)
}

/// Runs the relay until a signal ends it, or it fails.
async fn serve(settings: Settings) -> ExitCode {
	line(&format!("{PROGRAM} {VERSION} {}.", what(&settings)));
	match &settings.certificate {
		Certificate::Files { certificate, .. } => line(&format!(
			"It serves the certificate in {}.",
			certificate.display()
		)),
		Certificate::Acme(acme) => line(&format!(
			"It gets its certificate for {} from {}, and keeps it in {}.",
			settings.host,
			acme.directory,
			acme.cache.display()
		)),
	}
	let events: Events = Arc::new(|event| line(&event_text(&event)));
	let mut relay = match Relay::start(settings, events).await {
		Ok(relay) => relay,
		Err(error) => {
			line(&format!("{PROGRAM} cannot start: {error}."));
			return ExitCode::FAILURE;
		}
	};
	// The URL as a replica's statement names the relay, with no path.
	line(&format!(
		"Taking connections for {}: HTTPS at {}, HTTP at {}, QUIC at {}.",
		relay.url().as_str().trim_end_matches('/'),
		relay.https_address(),
		relay.http_address(),
		relay.quic_address()
	));
	tokio::select! {
		() = stopped() => {
			match relay.stop().await {
				Ok(()) => {
					line("Stopped.");
					ExitCode::SUCCESS
				}
				Err(error) => {
					line(&format!("{}.", sentence(&error.to_string())));
					ExitCode::FAILURE
				}
			}
		}
		error = relay.ended() => {
			line(&format!("{}.", sentence(&error.to_string())));
			ExitCode::FAILURE
		}
	}
}

/// What the relay does, after its name and version.
fn what(settings: &Settings) -> String {
	let who = match &settings.access {
		Access::Open => "forwards for every device".to_owned(),
		Access::Listed(list) => format!("forwards for the devices that {} lists", list.display()),
	};
	match settings.rate {
		Some(rate) => format!(
			"{who}, each connection up to {} KiB each second",
			rate.get() / 1024
		),
		None => who,
	}
}

/// What the relay tells of an event.
fn event_text(event: &Event) -> String {
	match event {
		Event::Listed { endpoints: 1 } => "The list names 1 device.".to_owned(),
		Event::Listed { endpoints } => format!("The list names {endpoints} devices."),
		Event::ListNotRead(error) => {
			format!(
				"{}. The relay forwards for the devices it listed before.",
				sentence(&error.to_string())
			)
		}
		Event::CertificateRead => "It serves the certificate anew, from its files.".to_owned(),
		Event::CertificateNotRead(error) => format!(
			"{}. The relay serves the certificate it had.",
			sentence(&error.to_string())
		),
		Event::Refused {
			endpoint,
			others: 0,
		} => format!(
			"Refused the device {}, which the list does not name.",
			endpoint.to_z32()
		),
		Event::Refused { endpoint, others } => format!(
			"Refused the device {}, which the list does not name, and {others} more since the last device it named.",
			endpoint.to_z32()
		),
		event => format!("{event:?}"),
	}
}

/// `text` with its first letter in upper case, as an error that begins a line.
fn sentence(text: &str) -> String {
	let mut characters = text.chars();
	characters.next().map_or_else(String::new, |first| {
		first.to_uppercase().chain(characters).collect()
	})
}

/// Ends once a signal comes that ends the relay: SIGTERM, SIGINT or SIGHUP, as a service
/// manager, Ctrl-C and a closed terminal send them.
async fn stopped() {
	#[cfg(unix)]
	{
		use tokio::signal::unix::{SignalKind, signal};
		let (Ok(mut terminate), Ok(mut interrupt), Ok(mut hang_up)) = (
			signal(SignalKind::terminate()),
			signal(SignalKind::interrupt()),
			signal(SignalKind::hangup()),
		) else {
			line(&format!("{PROGRAM} cannot wait for signals."));
			return;
		};
		tokio::select! {
			_ = terminate.recv() => {}
			_ = interrupt.recv() => {}
			_ = hang_up.recv() => {}
		}
	}
	#[cfg(not(unix))]
	{
		let _ = tokio::signal::ctrl_c().await;
	}
}

/// Writes a line to standard error at once, unable to change what a terminal shows.
fn line(text: &str) {
	let mut printable = printable(text);
	printable.push('\n');
	let _ = std::io::stderr().write_all(printable.as_bytes());
}

/// `text` with its control characters as U+FFFD, as what a stranger sent may reach a line.
fn printable(text: &str) -> String {
	text.chars()
		.map(|character| {
			if character.is_control() {
				char::REPLACEMENT_CHARACTER
			} else {
				character
			}
		})
		.collect()
}

/// The spans of single connections, whose events are about those connections alone: their
/// failures are their peers', and the relay keeps no record of who connected.
const CONNECTIONS: [&str; 4] = ["conn", "qad-conn", "handler", "client-connection-actor"];

/// The span of the ACME client, which gets and renews the certificate.
const ACME: &str = "acme";

/// What iroh's relay server tells, as lines: its warnings and errors, but those of single
/// connections, and what its ACME client does.
struct Lines;

impl<S: Subscriber + for<'span> LookupSpan<'span>> Layer<S> for Lines {
	fn on_event(&self, event: &tracing::Event<'_>, context: Context<'_, S>) {
		let level = *event.metadata().level();
		let spans: Vec<&str> = context
			.event_scope(event)
			.into_iter()
			.flatten()
			.map(|span| span.name())
			.collect();
		if spans.iter().any(|name| CONNECTIONS.contains(name)) {
			return;
		}
		// In the ACME client's span, what it and iroh tell, and not the debug lines of the
		// HTTP and TLS crates that it calls.
		let target = event.metadata().target();
		let acme = spans.contains(&ACME)
			&& (target.starts_with("iroh_relay") || target.starts_with("tokio_rustls_acme"));
		if level > Level::WARN && !(acme && level <= Level::DEBUG) {
			return;
		}
		let mut fields = Fields::default();
		event.record(&mut fields);
		let kind = match (acme, level) {
			(true, Level::ERROR) => "Certificate error",
			(true, _) => "Certificate",
			(false, Level::ERROR) => "Error",
			(false, _) => "Warning",
		};
		line(&format!("{kind}: {}{}", fields.message, fields.others));
	}
}

/// An event's message, then its other fields as `name=value`.
#[derive(Default)]
struct Fields {
	message: String,
	others: String,
}

impl Visit for Fields {
	fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
		if field.name() == "message" {
			let _ = write!(self.message, "{value:?}");
		} else {
			let _ = write!(self.others, " {}={value:?}", field.name());
		}
	}
}
