//! `nibrelay`: NibKeep's relay, a server with no keys, which forwards connections between
//! devices that cannot reach each other directly
//! ([technical design](https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#107-relays)).
//! With `--mailboxes`, it also keeps mailboxes for replicas that are seldom online at the
//! same time. It writes what it does to standard error, as plain lines for the system's
//! journal, and ends on SIGTERM, SIGINT and SIGHUP.

mod bucket;
mod mailboxes;
mod moves;

use std::collections::HashMap;
use std::fmt::{self, Write as _};
use std::io::Write as _;
use std::net::IpAddr;
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use clap::{Parser, Subcommand, ValueEnum};
use nibkeep_relay::forward::{
	Access, Acme, Admits, Certificate, Event, Events, HTTP_PORT, HTTPS_PORT, QUIC_PORT, Relay,
	Settings,
};
use nibkeep_relay::mailbox::{self, WAIT_DAYS};
use nibkeep_sync::mailbox::MAILBOX_PORT;
use tracing::callsite::Identifier;
use tracing::field::{Field, Visit};
use tracing::{Level, Metadata, Subscriber};
use tracing_subscriber::filter::filter_fn;
use tracing_subscriber::layer::{Context, Layer, SubscriberExt as _};
use tracing_subscriber::registry::LookupSpan;

/// The program's name.
const PROGRAM: &str = "nibrelay";

/// The program's version, the engine's.
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The most that `--rate` takes, in KiB: iroh's relay counts bytes each second in 32 bits.
const MOST_RATE: u32 = u32::MAX / 1024;

/// The status with which it ends when its settings do not hold, the files they name
/// included: a service manager should not start it again until a person changes them.
const SETTINGS_DO_NOT_HOLD: u8 = 2;

/// NibKeep's relay: forwards connections between devices that cannot reach each other
/// directly, such as a NAS behind a router that forwards no port, and, with --mailboxes,
/// keeps mailboxes for replicas that are seldom online at the same time. It holds no keys
/// and reads no library: what it forwards and keeps is sealed. It writes what it does to
/// standard error, and ends on SIGTERM, SIGINT and SIGHUP.
#[derive(Debug, Parser)]
#[command(name = PROGRAM, bin_name = PROGRAM, version = VERSION)]
struct Arguments {
	/// What to do other than serve.
	#[command(subcommand)]
	command: Option<Command>,
	/// The DNS name at which devices reach the relay, such as relay.example.org, which its
	/// certificate names.
	#[arg(long, value_name = "NAME", env = "NIBKEEP_RELAY_HOST", global = true)]
	host: Option<String>,
	/// The file of its certificate in PEM, followed by those that issued it, which a tool
	/// such as Certbot renews; it is read again when it changes. Without it and --key, the
	/// relay gets its certificate from Let's Encrypt, which needs --acme-cache.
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
	/// The folder of its mailboxes, which turns them on: it keeps the mailbox endpoint's key,
	/// made at the first start, the mailboxes' database and their files. Back it up with
	/// `nibrelay mailbox backup`.
	#[arg(
		long,
		value_name = "FOLDER",
		env = "NIBKEEP_RELAY_MAILBOXES",
		global = true
	)]
	mailboxes: Option<PathBuf>,
	/// The UDP port of the mailbox endpoint.
	#[arg(
		long,
		value_name = "PORT",
		env = "NIBKEEP_RELAY_MAILBOX_PORT",
		default_value_t = MAILBOX_PORT,
		global = true
	)]
	mailbox_port: u16,
	/// How many days a mailbox keeps what an order destroys, so that a person can stop an
	/// order that was not theirs: at most 30. Owner devices may set a mailbox's longer.
	#[arg(
		long,
		value_name = "DAYS",
		env = "NIBKEEP_RELAY_WAIT_DAYS",
		default_value_t = WAIT_DAYS,
		value_parser = clap::value_parser!(u32).range(0..=i64::from(WAIT_DAYS))
	)]
	wait_days: u32,
	/// What each replica may upload to a mailbox in a day, counted from midnight in UTC, such
	/// as 1GiB or 500MB.
	#[arg(
		long,
		value_name = "SIZE",
		env = "NIBKEEP_RELAY_UPLOAD_LIMIT",
		default_value = "1GiB",
		value_parser = mailboxes::parse_size
	)]
	upload_limit: u64,
	/// The bucket where the mailboxes keep whole blobs.
	#[command(flatten)]
	bucket: bucket::BucketOptions,
	/// Whether the relay reads the files in the bucket again every 4 weeks, to find those
	/// damaged or lost, which a bucket's service may charge for. It always does for those on
	/// its disk.
	#[arg(
		long,
		value_name = "on|off",
		env = "NIBKEEP_RELAY_CHECK_BUCKET",
		default_value = "on",
		value_parser = mailboxes::parse_switch,
		action = clap::ArgAction::Set
	)]
	check_bucket: bool,
}

/// What `nibrelay` does other than serve.
#[derive(Debug, Clone, Subcommand)]
enum Command {
	/// Makes links that open mailboxes, or lists them.
	#[command(subcommand)]
	Mailbox(mailboxes::MailboxCommand),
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
	let mut arguments = Arguments::parse();
	if let Some(Command::Mailbox(command)) = arguments.command.take() {
		return mailboxes::run(
			command,
			given(arguments.mailboxes).as_deref(),
			arguments.host.as_deref().filter(|host| !host.is_empty()),
			arguments.mailbox_port,
			&arguments.bucket,
		);
	}
	let (mut settings, mailbox_settings) = match settings(arguments) {
		Ok(settings) => settings,
		Err(why) => {
			line(&format!("{PROGRAM}: {why}"));
			return ExitCode::from(SETTINGS_DO_NOT_HOLD);
		}
	};
	// The mailboxes' endpoint runs a runtime of its own, so it starts before the relay's.
	let serving = match mailbox_settings.map(|settings| mailboxes::Serving::start(&settings)) {
		None => None,
		Some(Ok(serving)) => Some(serving),
		Some(Err(mailboxes::NotStarted::Settings(why))) => {
			line(&format!("{PROGRAM}: {why}."));
			return ExitCode::from(SETTINGS_DO_NOT_HOLD);
		}
		Some(Err(mailboxes::NotStarted::Failed(why))) => {
			line(&format!("{PROGRAM}: {why}."));
			return ExitCode::FAILURE;
		}
	};
	if let Some(serving) = &serving {
		let store = serving.store().clone();
		settings.admits = Some(Admits::new(move |endpoint| {
			store.forwards(endpoint.as_bytes()).ok()
		}));
	}
	let _ = tracing::subscriber::set_global_default(
		tracing_subscriber::registry().with(Lines::new(line).with_filter(filter_fn(needed))),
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
	let ended = runtime.block_on(serve(settings, serving.as_ref()));
	// The mailboxes' endpoint stops its own runtime, which it may not do in the relay's.
	drop(serving);
	ended.unwrap_or_else(|| {
		line("Stopped.");
		ExitCode::SUCCESS
	})
}

/// A path that was given, and not as an empty variable.
fn given(path: Option<PathBuf>) -> Option<PathBuf> {
	path.filter(|path| !path.as_os_str().is_empty())
}

/// The relay's settings from the arguments, with its mailboxes' if they are on, or why they
/// do not hold.
fn settings(
	arguments: Arguments,
) -> Result<(Settings, Option<mailboxes::MailboxSettings>), String> {
	let Some(host) = arguments.host.filter(|host| !host.is_empty()) else {
		return Err(
			"the relay needs the DNS name at which devices reach it: --host NAME".to_owned(),
		);
	};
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
	let mailboxes = given(arguments.mailboxes).map(|folder| mailboxes::MailboxSettings {
		folder,
		port: arguments.mailbox_port,
		settings: mailbox::Settings {
			wait: arguments.wait_days,
			upload: arguments.upload_limit,
		},
		bucket: arguments.bucket,
		check_bucket: arguments.check_bucket,
	});
	let mut settings = Settings::new(host, certificate, access);
	settings.listen = arguments.listen;
	settings.ports.https = arguments.https_port;
	settings.ports.http = arguments.http_port;
	settings.ports.quic = arguments.quic_port;
	if let Some(rate) = arguments.rate {
		settings.rate = NonZeroU32::new(rate.saturating_mul(1024));
	}
	Ok((settings, mailboxes))
}

/// Runs the relay, with its mailboxes if they are served, until a signal ends it, or it
/// fails: `None` once it stopped as a signal asked, and the status to end with otherwise.
async fn serve(settings: Settings, mailboxes: Option<&mailboxes::Serving>) -> Option<ExitCode> {
	let stopped = match signals() {
		Ok(stopped) => stopped,
		Err(error) => {
			line(&format!("{PROGRAM} cannot wait for signals: {error}."));
			return Some(ExitCode::FAILURE);
		}
	};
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
	let [kept, taking] = mailboxes.map_or_default(mailboxes::Serving::lines);
	if mailboxes.is_some() {
		line(&kept);
	}
	let events: Events = Arc::new(|event| line(&event_text(&event)));
	let mut relay = match Relay::start(settings, events).await {
		Ok(relay) => relay,
		Err(error) => {
			line(&format!("{PROGRAM} cannot start: {error}."));
			return Some(if error.is_settings() {
				ExitCode::from(SETTINGS_DO_NOT_HOLD)
			} else {
				ExitCode::FAILURE
			});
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
	if mailboxes.is_some() {
		line(&taking);
	}
	tokio::select! {
		signal = stopped => {
			if let Err(error) = signal {
				line(&format!("{PROGRAM} cannot wait for signals: {error}."));
				let _ = relay.stop().await;
				return Some(ExitCode::FAILURE);
			}
			match relay.stop().await {
				Ok(()) => None,
				Err(error) => {
					line(&format!("{}.", sentence(&error.to_string())));
					Some(ExitCode::FAILURE)
				}
			}
		}
		error = relay.ended() => {
			line(&format!("{}.", sentence(&error.to_string())));
			Some(ExitCode::FAILURE)
		}
	}
}

/// What the relay does, after its name and version.
fn what(settings: &Settings) -> String {
	let who = match (&settings.access, settings.admits.is_some()) {
		(Access::Open, _) => "forwards for every device".to_owned(),
		(Access::Listed(list), false) => {
			format!("forwards for the devices that {} lists", list.display())
		}
		(Access::Listed(list), true) => format!(
			"forwards for the devices that {} lists and those of its mailboxes",
			list.display()
		),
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

/// What ends once a signal comes that ends the relay: SIGTERM, SIGINT or SIGHUP, as a
/// service manager, Ctrl-C and a closed terminal send them. It waits for them from now, so
/// that the relay does not start if it cannot.
#[cfg(unix)]
fn signals() -> std::io::Result<impl Future<Output = std::io::Result<()>>> {
	use tokio::signal::unix::{SignalKind, signal};
	let mut terminate = signal(SignalKind::terminate())?;
	let mut interrupt = signal(SignalKind::interrupt())?;
	let mut hang_up = signal(SignalKind::hangup())?;
	Ok(async move {
		tokio::select! {
			_ = terminate.recv() => {}
			_ = interrupt.recv() => {}
			_ = hang_up.recv() => {}
		}
		Ok(())
	})
}

/// What ends once Ctrl-C comes.
#[cfg(not(unix))]
#[allow(clippy::unnecessary_wraps)] // As on Unix.
fn signals() -> std::io::Result<impl Future<Output = std::io::Result<()>>> {
	Ok(tokio::signal::ctrl_c())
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

/// The crate of iroh's endpoint, which the mailboxes' endpoint runs.
const IROH: &str = "iroh";

/// The span of the ACME client, which gets and renews the certificate.
const ACME: &str = "acme";

/// The module of iroh's relay server that runs the ACME client and the HTTP port's answers
/// to the checks for captive portals.
const SERVER: &str = "iroh_relay::server";

/// What iroh tells, at the HTTP port, of a request it could not answer, as one that is no
/// HTTP: outside any connection's span, though the failure is the stranger's.
const CAPTIVE_PORTAL_FAILED: &str = "Failed to serve connection";

/// How often at most the relay tells a line from the same place in iroh's code: strangers
/// cause some, and each one told would let anyone fill the journal, until the journal
/// drops lines that matter.
const TELL_AGAIN: Duration = Duration::from_secs(10);

/// Whether [`Lines`] may need what a place in the code tells, decided once for each
/// place, so that iroh makes no span and builds no event that it would not print: the
/// spans of single connections and of the ACME client, to know where an event is; the
/// warnings and errors; and what the ACME client tells of its progress.
fn needed(metadata: &Metadata<'_>) -> bool {
	let target = metadata.target();
	let level = *metadata.level();
	if metadata.is_span() {
		let name = metadata.name();
		return target.starts_with("iroh_relay") && (CONNECTIONS.contains(&name) || name == ACME);
	}
	// iroh's endpoint, the mailboxes', tells of single connections, and of itself as it
	// closes; what fails of its own, the mailboxes tell.
	if target == IROH || target.starts_with(&format!("{IROH}::")) {
		return false;
	}
	// Its debug lines tell the ACME client's events, and its own requests' responses
	// whole, which are not needed.
	level <= Level::WARN
		|| (target == SERVER && level <= Level::DEBUG)
		|| (target.starts_with("tokio_rustls_acme") && level <= Level::INFO)
}

/// What iroh's relay server tells, as lines: its warnings and errors, but those of single
/// connections, each place in its code at most once in [`TELL_AGAIN`]; and what its ACME
/// client does.
struct Lines {
	/// Writes a line.
	write: fn(&str),
	/// The lines held back, by the place in the code that tells them.
	held: Mutex<HashMap<Identifier, Held>>,
}

impl Lines {
	/// Lines that `write` writes.
	fn new(write: fn(&str)) -> Self {
		Self {
			write,
			held: Mutex::default(),
		}
	}
}

impl<S: Subscriber + for<'span> LookupSpan<'span>> Layer<S> for Lines {
	fn on_event(&self, event: &tracing::Event<'_>, context: Context<'_, S>) {
		let metadata = event.metadata();
		let level = *metadata.level();
		let spans: Vec<&str> = context
			.event_scope(event)
			.into_iter()
			.flatten()
			.map(|span| span.name())
			.collect();
		if spans.iter().any(|name| CONNECTIONS.contains(name)) {
			return;
		}
		// In the ACME client's span, what it and iroh tell, and not the lines of the HTTP
		// and TLS crates that it calls.
		let target = metadata.target();
		let acme = spans.contains(&ACME)
			&& (target.starts_with("iroh_relay") || target.starts_with("tokio_rustls_acme"));
		if level > Level::WARN && !acme {
			return;
		}
		let mut fields = Fields::default();
		event.record(&mut fields);
		if !acme && target == SERVER && fields.message.starts_with(CAPTIVE_PORTAL_FAILED) {
			return;
		}
		// The ACME client's lines come of the relay's own requests, a few for each
		// certificate, with a wait that doubles after each failure: none is held back.
		let more = if acme {
			0
		} else {
			let told = self
				.held
				.lock()
				.unwrap_or_else(PoisonError::into_inner)
				.entry(metadata.callsite())
				.or_default()
				.tell(Instant::now());
			let Some(more) = told else { return };
			more
		};
		let kind = match (acme, level) {
			(true, Level::ERROR) => "Certificate error",
			(true, _) => "Certificate",
			(false, Level::ERROR) => "Error",
			(false, _) => "Warning",
		};
		let mut text = format!("{kind}: {}{}", fields.message, fields.others);
		if more > 0 {
			let _ = write!(text, " (and {more} more like it since the last one told)");
		}
		(self.write)(&text);
	}
}

/// The lines from one place in the code that the relay held back.
#[derive(Debug, Default)]
struct Held {
	/// When it last told one.
	told: Option<Instant>,
	/// How many it held back since.
	untold: usize,
}

impl Held {
	/// Counts a line at `now`: whether to tell it, with how many it held back before.
	fn tell(&mut self, now: Instant) -> Option<usize> {
		if self
			.told
			.is_some_and(|told| now.saturating_duration_since(told) < TELL_AGAIN)
		{
			self.untold += 1;
			return None;
		}
		self.told = Some(now);
		Some(std::mem::take(&mut self.untold))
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

#[cfg(test)]
mod tests {
	use std::cell::RefCell;

	use super::*;

	thread_local! {
		/// The lines written on this thread.
		static WRITTEN: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
	}

	/// The lines that `tell` makes the relay write, as it filters iroh's spans and events.
	fn lines(tell: impl FnOnce()) -> Vec<String> {
		WRITTEN.with_borrow_mut(Vec::clear);
		let lines =
			Lines::new(|text| WRITTEN.with_borrow_mut(|written| written.push(text.to_owned())));
		let subscriber = tracing_subscriber::registry().with(lines.with_filter(filter_fn(needed)));
		tracing::subscriber::with_default(subscriber, tell);
		WRITTEN.with_borrow_mut(std::mem::take)
	}

	#[test]
	fn lines_from_one_place_are_told_at_most_once_in_ten_seconds_with_a_count_of_the_others() {
		let start = Instant::now();
		let mut held = Held::default();
		assert_eq!(held.tell(start), Some(0));
		for second in 1..10 {
			assert_eq!(held.tell(start + Duration::from_secs(second)), None);
		}
		assert_eq!(held.tell(start + TELL_AGAIN), Some(9));
		assert_eq!(held.tell(start + TELL_AGAIN * 3), Some(0));

		let told = lines(|| {
			for _ in 0..100 {
				tracing::warn!(target: "iroh_relay::server::http_server", "failed to accept");
			}
			tracing::error!(target: "iroh_relay::server", "another error");
		});
		assert_eq!(told, ["Warning: failed to accept", "Error: another error"]);
	}

	#[test]
	fn what_strangers_cause_is_not_told() {
		let told = lines(|| {
			tracing::error!(
				target: "iroh_relay::server",
				"Failed to serve connection: {:?}",
				"invalid HTTP method parsed"
			);
			let connection = tracing::info_span!(target: "iroh_relay::server::http_server", "conn");
			connection.in_scope(|| {
				tracing::warn!(target: "iroh_relay::server::http_server", "TLS failed");
			});
			let quic = tracing::info_span!(target: "iroh_relay::quic", "qad-conn");
			quic.in_scope(|| tracing::error!(target: "iroh_relay::quic", "QUIC failed"));
			tracing::error!(target: "iroh::socket::transports::relay", "relay_recv_channel closed");
			tracing::info!(target: "iroh_relay::server", "serving");
			tracing::debug!(target: "iroh_relay::server", "Connection opened");
		});
		assert!(told.is_empty(), "{told:?}");
	}

	#[test]
	fn the_acme_client_tells_its_progress_and_not_its_responses() {
		let told = lines(|| {
			let acme = tracing::info_span!(target: "iroh_relay::server", "acme");
			acme.in_scope(|| {
				tracing::info!(target: "tokio_rustls_acme::state", "trigger challenge");
				tracing::debug!(target: "tokio_rustls_acme::acme", body = "{}", "response");
				tracing::debug!(target: "hyper::client", "sending");
				tracing::debug!(target: "iroh_relay::server", "acme event: CertCacheStore");
				tracing::debug!(target: "iroh_relay::server", "acme event: DeployedNewCert");
				tracing::error!(target: "iroh_relay::server", "error: Order");
			});
		});
		assert_eq!(
			told,
			[
				"Certificate: trigger challenge",
				"Certificate: acme event: CertCacheStore",
				"Certificate: acme event: DeployedNewCert",
				"Certificate error: error: Order",
			]
		);
	}

	#[test]
	fn iroh_makes_no_span_and_builds_no_event_that_lines_do_not_need() {
		let mut needed = Vec::new();
		lines(|| {
			needed = vec![
				// What iroh does for each read of each connection.
				!tracing::info_span!(target: "iroh_relay::server::streams", "rate_limited_poll_read")
					.is_disabled(),
				tracing::enabled!(target: "iroh_relay::server::client", Level::DEBUG),
				tracing::enabled!(target: "iroh_relay::server::client", Level::INFO),
				tracing::enabled!(target: "tokio_rustls_acme::acme", Level::DEBUG),
				tracing::enabled!(target: "hyper::proto", Level::DEBUG),
			];
			assert!(
				!tracing::info_span!(target: "iroh_relay::server::http_server", "conn")
					.is_disabled()
			);
			assert!(!tracing::info_span!(target: "iroh_relay::server", "acme").is_disabled());
			assert!(tracing::enabled!(target: "hyper::proto", Level::WARN));
		});
		assert_eq!(needed, [false; 5]);
	}
}
