//! The relay's mailboxes: serving them at their endpoint, the work that time brings, and
//! the operator's commands, which make a link and list them
//! ([technical design](https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#109-mailboxes)).

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use nibkeep_base::MailboxId;
use nibkeep_crypto::Ed25519SigningKey;
use nibkeep_net::{MailboxServer, Network};
use nibkeep_relay::mailbox::{
	DATABASE, ENDPOINT_KEY, MailboxError, MailboxStore, MailboxSummary, Settings, endpoint_secret,
};
use nibkeep_sync::SyncError;
use nibkeep_sync::mailbox::{MailboxLink, Token, z_base_32};
use nibkeep_time::Day;

use crate::{Held, SETTINGS_DO_NOT_HOLD, line};

/// How often the relay does the work that time brings: destroying what orders destroy once
/// the wait time ends, and deleting temporary files and changes whose time is up.
const TICK: Duration = Duration::from_secs(60);

/// A day, in milliseconds.
const DAY: u64 = 86_400_000;

/// What the relay's mailboxes need: their folder, their endpoint's port, and what the
/// operator set for every mailbox.
#[derive(Debug, Clone)]
pub(crate) struct MailboxSettings {
	pub folder: PathBuf,
	pub port: u16,
	pub settings: Settings,
	/// The bucket where whole blobs go, if one is named.
	pub bucket: crate::bucket::BucketOptions,
}

/// Why the mailboxes do not start.
pub(crate) enum NotStarted {
	/// Their folder or its files do not hold: a person must change them.
	Settings(String),
	/// Something failed, such as a port that another program has.
	Failed(String),
}

/// The mailboxes, served at their endpoint, with a thread that does what time brings, until
/// dropped.
pub(crate) struct Serving {
	store: MailboxStore,
	server: Option<MailboxServer>,
	stop: Option<Sender<()>>,
	ticking: Option<JoinHandle<()>>,
	/// What takes whole blobs to the bucket, if the mailboxes have one.
	mover: Option<crate::bucket::Mover>,
	port: u16,
}

impl Serving {
	/// Opens the mailboxes in their folder, with the endpoint's key that it keeps, made at
	/// the first start, and serves them at their port. Call it outside any Tokio runtime:
	/// the endpoint runs one of its own.
	pub(crate) fn start(settings: &MailboxSettings) -> Result<Self, NotStarted> {
		let store = MailboxStore::open(&settings.folder, settings.settings).map_err(|error| {
			NotStarted::Settings(format!(
				"cannot open the mailboxes in {}: {error}",
				settings.folder.display()
			))
		})?;
		crate::bucket::attach(&store, &settings.bucket)?;
		let secret = endpoint_secret(&settings.folder).map_err(|error| {
			NotStarted::Settings(format!(
				"cannot read or make the mailboxes' key in {}: {error}",
				settings.folder.display()
			))
		})?;
		let network = Network::start_mailboxes(&secret, Some(settings.port)).map_err(|error| {
			NotStarted::Failed(format!(
				"cannot take the mailboxes' UDP port {}: {error}",
				settings.port
			))
		})?;
		// What a connection's peer did wrong is its own, and names a device: only what fails
		// of the relay's own is told.
		let held = Mutex::new(Held::default());
		let answered = move |_: [u8; 32], result: &Result<_, SyncError>| {
			if let Err(SyncError::Holder(error)) = result {
				tell(&held, &format!("Error: the mailboxes failed: {error}."));
			}
		};
		let server = MailboxServer::start(network, store.clone(), answered)
			.map_err(|error| NotStarted::Failed(format!("cannot serve the mailboxes: {error}")))?;
		let (stop, stopped) = mpsc::channel();
		let ticking = {
			let store = store.clone();
			std::thread::Builder::new()
				.name("mailbox-time".to_owned())
				.spawn(move || tick(&store, &stopped))
				.map_err(|error| NotStarted::Failed(format!("cannot start a thread: {error}")))?
		};
		let mover = crate::bucket::Mover::start(&store)?;
		// The port it took, where it was to take any free one.
		let port = match settings.port {
			0 => server
				.addresses()
				.first()
				.map_or(0, std::net::SocketAddr::port),
			port => port,
		};
		Ok(Self {
			store,
			server: Some(server),
			stop: Some(stop),
			ticking: Some(ticking),
			mover,
			port,
		})
	}

	/// The store, which the forwarding asks whom else it forwards for.
	pub(crate) fn store(&self) -> &MailboxStore {
		&self.store
	}

	/// What the relay tells of its mailboxes as it starts.
	pub(crate) fn lines(&self) -> [String; 2] {
		let settings = self.store.settings();
		let wait = match settings.wait {
			1 => "1 day".to_owned(),
			days => format!("{days} days"),
		};
		let bucket = self
			.store
			.bucket()
			.map_or_default(|bucket| format!(" Whole blobs go to the bucket {}.", bucket.place()));
		let endpoint = self
			.server
			.as_ref()
			.map_or_default(|server| z_base_32(&server.endpoint()));
		[
			format!(
				"It keeps mailboxes in {}, with a wait time of {wait}; each replica may upload {} a day to a mailbox.{bucket}",
				self.store.folder().display(),
				size_text(settings.upload)
			),
			format!(
				"Taking mailboxes' connections for the endpoint {endpoint} at UDP port {}.",
				self.port
			),
		]
	}
}

impl Drop for Serving {
	fn drop(&mut self) {
		drop(self.mover.take());
		drop(self.stop.take());
		if let Some(ticking) = self.ticking.take() {
			let _ = ticking.join();
		}
		drop(self.server.take());
	}
}

/// Tells a line, at most once in 10 seconds, with a count of those held back.
pub(crate) fn tell(held: &Mutex<Held>, text: &str) {
	let told = held
		.lock()
		.unwrap_or_else(PoisonError::into_inner)
		.tell(Instant::now());
	match told {
		Some(0) => line(text),
		Some(more) => line(&format!(
			"{text} (and {more} more like it since the last one told)"
		)),
		None => {}
	}
}

/// Does the work that time brings at once, as the relay may have been stopped a while, and
/// then every [`TICK`], until `stopped` is dropped.
fn tick(store: &MailboxStore, stopped: &mpsc::Receiver<()>) {
	loop {
		if let Err(error) = store.tick(store.time()) {
			line(&format!(
				"Error: the mailboxes' timed work failed: {error}. It is tried again in a minute."
			));
		}
		match stopped.recv_timeout(TICK) {
			Err(RecvTimeoutError::Timeout) => {}
			Ok(()) | Err(RecvTimeoutError::Disconnected) => return,
		}
	}
}

/// What the operator asks of the mailboxes.
#[derive(Debug, Clone, clap::Subcommand)]
pub(crate) enum MailboxCommand {
	/// Makes a link that opens a new mailbox, for the person who is to own it, and writes it
	/// to standard output. Whoever uses it first owns the mailbox, so give it to that person
	/// alone. It needs the folder of --mailboxes, which the relay made as it started.
	Link {
		/// The mailbox's storage limit, such as 50GiB or 500MB.
		#[arg(long, value_name = "SIZE", value_parser = parse_size)]
		storage: u64,
		/// For how many days the link opens a mailbox; once it opened one, it opens no other.
		#[arg(long, value_name = "DAYS", default_value_t = 7, value_parser = clap::value_parser!(u16).range(1..=365))]
		days: u16,
		/// The host and port at which devices reach the mailboxes, if not --host at
		/// --mailbox-port, such as where a router forwards another port to the relay.
		#[arg(long, value_name = "HOST:PORT")]
		at: Option<String>,
	},
	/// Lists the mailboxes that links opened, with their use, on standard output.
	List,
	/// Backs the mailboxes up, moves one to another relay, or deletes one.
	#[command(flatten)]
	Moves(crate::moves::MoveCommand),
}

/// Runs the operator's `command` on the mailboxes in `folder`, whose endpoint devices reach
/// at `host` and `port`.
pub(crate) fn run(
	command: MailboxCommand,
	folder: Option<&Path>,
	host: Option<&str>,
	port: u16,
	bucket: &crate::bucket::BucketOptions,
) -> ExitCode {
	let result = match folder {
		None => Err(Fault::Settings(
			"the mailboxes' folder is needed: --mailboxes FOLDER".to_owned(),
		)),
		Some(folder) => match command {
			MailboxCommand::Link { storage, days, at } => {
				let at = at.or_else(|| host.map(|host| format!("{host}:{port}")));
				link(folder, storage, days, at)
			}
			MailboxCommand::List => list(folder),
			MailboxCommand::Moves(command) => {
				crate::moves::run(command, folder, host, port, bucket)
			}
		},
	};
	match result {
		Ok(()) => ExitCode::SUCCESS,
		Err(Fault::Settings(why)) => {
			line(&format!("{}: {why}", crate::PROGRAM));
			ExitCode::from(SETTINGS_DO_NOT_HOLD)
		}
		Err(Fault::Failed(why)) => {
			line(&format!("{}: {why}", crate::PROGRAM));
			ExitCode::FAILURE
		}
	}
}

/// Why a command failed.
pub(crate) enum Fault {
	/// What it was given does not hold.
	Settings(String),
	/// Something failed.
	Failed(String),
}

/// Makes a link for a mailbox of `storage` bytes that opens it for `days` days.
fn link(folder: &Path, storage: u64, days: u16, at: Option<String>) -> Result<(), Fault> {
	if !folder.join(ENDPOINT_KEY).is_file() {
		return Err(Fault::Settings(format!(
			"{} holds no mailboxes' key: start the relay with --mailboxes {0} first",
			folder.display()
		)));
	}
	let Some(at) = at.filter(|at| !at.is_empty()) else {
		return Err(Fault::Settings(
			"the link needs the relay's name: --host NAME, or --at HOST:PORT".to_owned(),
		));
	};
	if storage == 0 {
		return Err(Fault::Settings(
			"--storage needs more than nothing".to_owned(),
		));
	}
	let secret = endpoint_secret(folder).map_err(|error| {
		Fault::Failed(format!(
			"cannot read the mailboxes' key in {}: {error}",
			folder.display()
		))
	})?;
	let mut bytes = [0; 16];
	getrandom::fill(&mut bytes).map_err(|error| Fault::Failed(error.to_string()))?;
	let key = Ed25519SigningKey::from_bytes(&secret);
	let expires = now().saturating_add(u64::from(days) * DAY);
	let token = Token::sign(&key, MailboxId::from_random_bytes(bytes), storage, expires);
	let link = MailboxLink {
		relay: *key.verifying_key().as_bytes(),
		at,
		token,
	};
	println!("{link}");
	line(&format!(
		"A link for a mailbox of {}, which opens one until {} UTC. Whoever uses it first owns the mailbox: give it to its owner alone.",
		size_text(storage),
		moment(expires)
	));
	Ok(())
}

/// Lists the mailboxes in `folder`.
fn list(folder: &Path) -> Result<(), Fault> {
	if !folder.join(DATABASE).is_file() {
		return Err(Fault::Settings(format!(
			"{} holds no mailboxes: start the relay with --mailboxes {0} first",
			folder.display()
		)));
	}
	let failed = |error: MailboxError| Fault::Failed(format!("{error}"));
	let store = MailboxStore::open(folder, Settings::default()).map_err(failed)?;
	let mailboxes = store.mailboxes().map_err(failed)?;
	print!("{}", table(&mailboxes));
	Ok(())
}

/// The mailboxes as a table, a line for each.
fn table(mailboxes: &[MailboxSummary]) -> String {
	if mailboxes.is_empty() {
		return "No mailbox is open.\n".to_owned();
	}
	let mut rows = vec![[
		"MAILBOX".to_owned(),
		"OPENED (UTC)".to_owned(),
		"USED".to_owned(),
		"STORAGE".to_owned(),
		"LOGS".to_owned(),
		"OWNERS".to_owned(),
		"ORDERS".to_owned(),
		String::new(),
	]];
	for mailbox in mailboxes {
		rows.push([
			mailbox.mailbox.to_string(),
			moment(mailbox.opened),
			size_text(mailbox.used),
			size_text(mailbox.storage),
			mailbox.logs.to_string(),
			mailbox.owners.to_string(),
			mailbox.orders.to_string(),
			if mailbox.closing { "closing" } else { "" }.to_owned(),
		]);
	}
	let mut widths = [0; 8];
	for row in &rows {
		for (width, cell) in widths.iter_mut().zip(row) {
			*width = (*width).max(cell.chars().count());
		}
	}
	let mut text = String::new();
	for row in &rows {
		let cells: Vec<String> = row
			.iter()
			.zip(widths)
			.map(|(cell, width)| format!("{cell:width$}"))
			.collect();
		text.push_str(cells.join("  ").trim_end());
		text.push('\n');
	}
	text
}

/// The milliseconds since 1970 now.
fn now() -> u64 {
	std::time::SystemTime::now()
		.duration_since(std::time::UNIX_EPOCH)
		.map_or(0, |since| {
			u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
		})
}

/// A moment, given in milliseconds since 1970, as its day and minute in UTC.
fn moment(millis: u64) -> String {
	let second = Day::second_of_day(millis, 0);
	Day::from_unix_millis(millis, 0).map_or_else(String::new, |day| {
		format!("{day} {:02}:{:02}", second / 3600, second / 60 % 60)
	})
}

/// A size as people read it: bytes, or KiB, MiB, GiB or TiB with a decimal where it is
/// below 10.
pub(crate) fn size_text(bytes: u64) -> String {
	const UNITS: [&str; 4] = ["KiB", "MiB", "GiB", "TiB"];
	if bytes < 1024 {
		return format!("{bytes} B");
	}
	let mut unit = 0;
	let mut scale: u64 = 1024;
	while unit + 1 < UNITS.len() && bytes >= scale * 1024 {
		unit += 1;
		scale *= 1024;
	}
	// In tenths, rounded down, so that a size never reads as more than it is.
	let tenths = u128::from(bytes) * 10 / u128::from(scale);
	if tenths < 100 && tenths % 10 != 0 {
		format!("{}.{} {}", tenths / 10, tenths % 10, UNITS[unit])
	} else {
		format!("{} {}", tenths / 10, UNITS[unit])
	}
}

/// A size as people write it: a number, with a decimal point or not, and a unit, with a
/// space between them or not: B, or KB, MB, GB and TB in powers of 1000, or KiB, MiB, GiB
/// and TiB in powers of 1024, in either case.
pub(crate) fn parse_size(text: &str) -> Result<u64, String> {
	let text = text.trim();
	let split = text
		.find(|character: char| !(character.is_ascii_digit() || character == '.'))
		.unwrap_or(text.len());
	let (number, unit) = text.split_at(split);
	let scale: u64 = match unit.trim().to_ascii_lowercase().as_str() {
		"b" => 1,
		"kb" => 1000,
		"mb" => 1000_u64.pow(2),
		"gb" => 1000_u64.pow(3),
		"tb" => 1000_u64.pow(4),
		"kib" => 1 << 10,
		"mib" => 1 << 20,
		"gib" => 1 << 30,
		"tib" => 1 << 40,
		_ => {
			return Err(format!(
				"{text:?} is no size: a number and a unit, such as 50GiB, 500MB or 1TB"
			));
		}
	};
	let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
	let not_a_number = || format!("{text:?} is no size: {number:?} is no number");
	if whole.is_empty() && fraction.is_empty() || fraction.len() > 6 || fraction.contains('.') {
		return Err(not_a_number());
	}
	let whole: u128 = if whole.is_empty() {
		0
	} else {
		whole.parse().map_err(|_| not_a_number())?
	};
	let digits = u32::try_from(fraction.len()).map_err(|_| not_a_number())?;
	let fraction: u128 = if fraction.is_empty() {
		0
	} else {
		fraction.parse().map_err(|_| not_a_number())?
	};
	let too_large = || format!("{text:?} is more than a relay keeps");
	let bytes = whole
		.checked_mul(u128::from(scale))
		.and_then(|whole| whole.checked_add(fraction * u128::from(scale) / 10_u128.pow(digits)))
		.ok_or_else(too_large)?;
	u64::try_from(bytes).map_err(|_| too_large())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn sizes_read_in_either_unit_and_case_and_are_written_in_powers_of_1024() {
		assert_eq!(parse_size("50GiB"), Ok(50 << 30));
		assert_eq!(parse_size("500 MB"), Ok(500_000_000));
		assert_eq!(parse_size("1.5 tib"), Ok(3 << 39));
		assert_eq!(parse_size("0.5KB"), Ok(500));
		assert_eq!(parse_size(".5 KiB"), Ok(512));
		assert_eq!(parse_size("1024 b"), Ok(1024));
		for wrong in [
			"",
			"50",
			"GiB",
			"1.2.3 GB",
			"5 PB",
			"-1 GB",
			"1e3 MB",
			"99999999 TiB",
			// More than 128 bits hold, once scaled.
			"340282366920938463463374607431768211455 TiB",
			"300000000000000000000000000000000000.5 KiB",
		] {
			assert!(parse_size(wrong).is_err(), "{wrong:?}");
		}
		assert_eq!(size_text(0), "0 B");
		assert_eq!(size_text(1023), "1023 B");
		assert_eq!(size_text(1536), "1.5 KiB");
		assert_eq!(size_text(50 << 30), "50 GiB");
		assert_eq!(size_text((10 << 30) - 1), "9.9 GiB");
		assert_eq!(size_text(5 << 40), "5 TiB");
		assert_eq!(size_text(3000 << 40), "3000 TiB");
	}

	#[test]
	fn the_upload_limit_by_default_is_the_relays() {
		use clap::Parser as _;
		let arguments = crate::Arguments::parse_from(["nibrelay"]);
		assert_eq!(arguments.upload_limit, nibkeep_relay::mailbox::UPLOAD);
	}

	#[test]
	fn a_moment_is_its_day_and_minute_in_utc() {
		// 2027-01-15 at 12:34:56 UTC.
		assert_eq!(moment(1_800_016_496_000), "2027-01-15 12:34");
		assert_eq!(moment(0), "1970-01-01 00:00");
	}

	#[test]
	fn mailboxes_are_listed_in_a_table_of_aligned_columns() {
		let mailbox = MailboxSummary {
			mailbox: MailboxId::from_bytes([7; 16]),
			opened: 0,
			storage: 50 << 30,
			used: 1536 << 20,
			logs: 3,
			owners: 2,
			orders: 0,
			closing: true,
		};
		let text = table(&[mailbox]);
		let lines: Vec<&str> = text.lines().collect();
		assert_eq!(lines.len(), 2, "{text}");
		assert!(lines[0].starts_with("MAILBOX "), "{text}");
		assert!(lines[1].ends_with("  closing"), "{text}");
		assert_eq!(lines[0].find("USED"), lines[1].find("1.5 GiB"), "{text}");
		assert_eq!(table(&[]), "No mailbox is open.\n");
	}
}
