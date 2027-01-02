//! The relay's mailboxes: serving them at their endpoint, the work that time brings, and
//! the operator's commands, which make links, list the mailboxes and their use, and set
//! their plans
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
	BLOBS, DATABASE, ENDPOINT_KEY, MailboxError, MailboxStore, MailboxSummary, PRESENT, Renewal,
	Settings, Usage, endpoint_secret,
};
use nibkeep_sync::SyncError;
use nibkeep_sync::mailbox::{MailboxLink, Plan, Token, from_z_base_32, z_base_32};
use nibkeep_time::Day;

use crate::{Held, SETTINGS_DO_NOT_HOLD, line};

/// How often the relay does the work that time brings: destroying what orders destroy once
/// the wait time ends, and deleting temporary files and changes whose time is up.
const TICK: Duration = Duration::from_secs(60);

/// How often the relay looks for kept files that it last read 4 weeks ago.
const CHECK: Duration = Duration::from_hours(1);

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
	/// Whether the relay also reads the whole blobs in the bucket again every 4 weeks.
	pub check_bucket: bool,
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
	/// What reads kept files again, and how it is told to stop.
	checking: Option<(Sender<()>, JoinHandle<()>)>,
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
		let checking = {
			let (stop, stopped) = mpsc::channel();
			let (store, bucket) = (store.clone(), settings.check_bucket);
			let thread = std::thread::Builder::new()
				.name("mailbox-check".to_owned())
				.spawn(move || check(&store, bucket, &stopped))
				.map_err(|error| NotStarted::Failed(format!("cannot start a thread: {error}")))?;
			Some((stop, thread))
		};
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
			checking,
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
		if let Some((stop, thread)) = self.checking.take() {
			drop(stop);
			let _ = thread.join();
		}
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

/// Reads again, every hour, the kept files that the relay last read 4 weeks ago, until
/// `stopped` is dropped: a pass that failed is told, and the next goes on.
fn check(store: &MailboxStore, bucket: bool, stopped: &mpsc::Receiver<()>) {
	let stops =
		|wait: Duration| !matches!(stopped.recv_timeout(wait), Err(RecvTimeoutError::Timeout));
	// A relay that starts has other work first.
	let mut wait = TICK;
	while !stops(wait) {
		wait = CHECK;
		match store.check_blobs(bucket, &stops) {
			Ok(checked) => {
				if checked.damaged > 0 {
					line(&format!(
						"Warning: {} of the mailboxes' kept files were damaged or lost on this relay's disk or bucket: the mailboxes ask their devices for them again.",
						checked.damaged
					));
				}
				if checked.unread > 0 {
					line(&format!(
						"Warning: {} of the mailboxes' kept files could not be read to check them: the relay tries again later.",
						checked.unread
					));
				}
				if let Some(why) = checked.folder {
					line(&format!(
						"Warning: the mailboxes' files in {} could not be checked: {why}. If they are on a volume of its own, mount it. If they are lost for good, make an empty file {} there: the mailboxes then ask their devices for them again.",
						store.folder().join(BLOBS).display(),
						PRESENT
					));
				}
				if let Some(why) = checked.bucket {
					line(&format!(
						"Warning: the mailboxes' files in the bucket could not be checked: {why}. The relay tries again in an hour."
					));
				}
			}
			Err(error) => line(&format!(
				"Error: the check of the mailboxes' kept files failed: {error}. It is tried again in an hour."
			)),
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
		/// The mailbox's storage limit, such as 50GiB or 500MB; or `none`, for a mailbox that
		/// keeps nothing: the relay then only forwards for its owner's devices.
		#[arg(long, value_name = "SIZE|none", value_parser = parse_storage)]
		storage: Storage,
		/// For how many days the link opens a mailbox; once it opened one, it opens no other.
		#[arg(long, value_name = "DAYS", default_value_t = 7, value_parser = clap::value_parser!(u16).range(1..=365))]
		days: u16,
		/// The host and port at which devices reach the mailboxes, if not --host at
		/// --mailbox-port, such as where a router forwards another port to the relay.
		#[arg(long, value_name = "HOST:PORT")]
		at: Option<String>,
		/// The day on which the mailbox's plan ends, at midnight in UTC, such as 2027-12-31:
		/// it then takes nothing, and the relay destroys it once its wait time has passed,
		/// unless the plan is renewed. Without it, the plan has no end.
		#[arg(long, value_name = "DAY", value_parser = parse_end)]
		ends: Option<End>,
		/// Whether the relay forwards for the mailbox's replicas, where it forwards only for
		/// those listed.
		#[arg(
			long,
			value_name = "on|off",
			default_value = "on",
			value_parser = parse_switch,
			action = clap::ArgAction::Set
		)]
		forwarding: bool,
	},
	/// Lists the mailboxes that links opened, with their plans and use, on standard output.
	List,
	/// Sets a mailbox's plan: what is not given stays. A later token of the plan's issuer
	/// still renews it, but where --ends set its end: that end stands until `nibrelay mailbox
	/// renew` takes a later token, or --ends sets another.
	Plan {
		/// The mailbox's ID, as `nibrelay mailbox list` gives it.
		mailbox: MailboxId,
		/// The storage limit, such as 50GiB or 500MB; or `none`, to keep nothing: the mailbox
		/// then takes nothing more, and the relay destroys what it holds once its wait time has
		/// passed, unless the plan keeps again before.
		#[arg(long, value_name = "SIZE|none", value_parser = parse_storage)]
		storage: Option<Storage>,
		/// The day on which the plan ends, at midnight in UTC, such as 2027-12-31; `now`, to
		/// end it now; or `never`. A token that a device presents does not change a day set
		/// here, nor `now`, whenever it was signed.
		#[arg(long, value_name = "DAY", value_parser = parse_end)]
		ends: Option<End>,
		/// Whether the relay forwards for the mailbox's replicas.
		#[arg(long, value_name = "on|off", value_parser = parse_switch)]
		forwarding: Option<bool>,
	},
	/// Renews plans with tokens, as a service that sells plans gives them: reads tokens, or
	/// links that hold them, one a line, from standard input. A token renews the plan of a
	/// mailbox that the relay keeps if the plan's issuer signed it and its serial is higher.
	Renew,
	/// Lists what each mailbox took, gave and answered on each day, in UTC.
	Usage {
		/// The mailbox's ID; without it, every mailbox.
		mailbox: Option<MailboxId>,
		/// How many days, today included.
		#[arg(long, value_name = "DAYS", default_value_t = 30, value_parser = clap::value_parser!(u16).range(1..=92))]
		days: u16,
		/// Writes a JSON object a line, for programs.
		#[arg(long)]
		json: bool,
	},
	/// Lists, adds or removes the keys whose tokens the relay takes besides its own: those of
	/// a service that sells plans.
	#[command(subcommand)]
	Issuer(IssuerCommand),
	/// Backs the mailboxes up, moves one to another relay, or deletes one.
	#[command(flatten)]
	Moves(crate::moves::MoveCommand),
}

/// What the operator does with the keys whose tokens the relay takes.
#[derive(Debug, Clone, clap::Subcommand)]
pub(crate) enum IssuerCommand {
	/// Adds a key, in z-base-32, as the service that signs the tokens gives it.
	Add {
		/// The key.
		key: String,
	},
	/// Removes a key: its tokens open and renew no mailbox from now on, and the plans that
	/// they set stay.
	Remove {
		/// The key.
		key: String,
	},
	/// Lists the keys, the relay's own first.
	List,
}

/// What a plan lets a mailbox keep: a storage limit, in bytes, or nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Storage(Option<u64>);

/// When a plan ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum End {
	/// It has no end.
	Never,
	/// It ends at these milliseconds since 1970.
	At(u64),
}

impl End {
	const fn millis(self) -> Option<u64> {
		match self {
			Self::Never => None,
			Self::At(millis) => Some(millis),
		}
	}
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
			MailboxCommand::Link {
				storage,
				days,
				at,
				ends,
				forwarding,
			} => {
				let at = at.or_else(|| host.map(|host| format!("{host}:{port}")));
				let plan = Plan {
					storage: storage.0,
					forwards: forwarding,
					ends: ends.and_then(End::millis),
				};
				link(folder, plan, days, at)
			}
			MailboxCommand::List => list(folder),
			MailboxCommand::Plan {
				mailbox,
				storage,
				ends,
				forwarding,
			} => set_plan(folder, mailbox, storage, ends, forwarding),
			MailboxCommand::Renew => renew(folder, std::io::stdin().lock()),
			MailboxCommand::Usage {
				mailbox,
				days,
				json,
			} => usage(folder, mailbox, days, json),
			MailboxCommand::Issuer(command) => issuer(folder, command),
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

/// Makes a link for a mailbox of `plan` that opens it for `days` days.
fn link(folder: &Path, plan: Plan, days: u16, at: Option<String>) -> Result<(), Fault> {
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
	if !plan.gives_something() {
		return Err(gives_nothing());
	}
	if plan.ended(now()) {
		return Err(Fault::Settings(
			"--ends needs a day to come: a plan that ended opens no mailbox".to_owned(),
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
	let relay = *key.verifying_key().as_bytes();
	let mailbox = MailboxId::from_random_bytes(bytes);
	let token = Token::sign_plan(&key, &relay, mailbox, 1, plan, expires);
	let link = MailboxLink { relay, at, token };
	println!("{link}");
	line(&format!(
		"A link for a mailbox of {}, which opens one until {} UTC. Whoever uses it first owns the mailbox: give it to its owner alone.",
		plan_text(&plan),
		moment(expires)
	));
	Ok(())
}

/// Why a plan that keeps nothing and forwards for nobody is none.
fn gives_nothing() -> Fault {
	Fault::Settings(
		"a plan with --storage none and --forwarding off gives nothing: turn forwarding on, or \
		 end the plan with --ends"
			.to_owned(),
	)
}

/// A plan as people read it: its storage limit, its forwarding, and its end.
fn plan_text(plan: &Plan) -> String {
	let gives = match (plan.storage, plan.forwards) {
		(None, _) => "forwarding alone".to_owned(),
		(Some(storage), true) => format!("{} with forwarding", size_text(storage)),
		(Some(storage), false) => format!("{} without forwarding", size_text(storage)),
	};
	match plan.ends {
		None => format!("{gives}, without end"),
		Some(ends) => format!("{gives}, until {} UTC", moment(ends)),
	}
}

/// Opens the mailboxes in `folder` for a command, which the relay made as it started.
fn store(folder: &Path) -> Result<MailboxStore, Fault> {
	if !folder.join(DATABASE).is_file() {
		return Err(Fault::Settings(format!(
			"{} holds no mailboxes: start the relay with --mailboxes {0} first",
			folder.display()
		)));
	}
	Ok(MailboxStore::open(folder, Settings::default())?)
}

impl From<MailboxError> for Fault {
	fn from(error: MailboxError) -> Self {
		Self::Failed(error.to_string())
	}
}

/// The relay's endpoint key, which signs the links that its operator makes.
fn relay_key(folder: &Path) -> Result<[u8; 32], Fault> {
	let secret = endpoint_secret(folder).map_err(|error| {
		Fault::Failed(format!(
			"cannot read the mailboxes' key in {}: {error}",
			folder.display()
		))
	})?;
	Ok(*Ed25519SigningKey::from_bytes(&secret)
		.verifying_key()
		.as_bytes())
}

/// Sets what is given of a mailbox's plan.
fn set_plan(
	folder: &Path,
	mailbox: MailboxId,
	storage: Option<Storage>,
	ends: Option<End>,
	forwarding: Option<bool>,
) -> Result<(), Fault> {
	let store = store(folder)?;
	let Some(mut plan) = store.plan(mailbox)? else {
		return Err(Fault::Settings(format!(
			"the relay keeps no mailbox {mailbox}"
		)));
	};
	plan.storage = storage.map_or(plan.storage, |storage| storage.0);
	plan.forwards = forwarding.unwrap_or(plan.forwards);
	plan.ends = ends.map_or(plan.ends, End::millis);
	if !plan.gives_something() {
		return Err(gives_nothing());
	}
	let set = if ends.is_some() {
		store.set_plan(mailbox, &plan)?
	} else {
		store.set_terms(mailbox, plan.storage, plan.forwards)?
	};
	if !set {
		return Err(Fault::Settings(format!(
			"the relay keeps no mailbox {mailbox}"
		)));
	}
	line(&format!("The plan of {mailbox} is {}.", plan_text(&plan)));
	if ends.is_some() && plan.ends.is_some() {
		line(
			"This end stands: only `nibrelay mailbox renew`, with a later token, or another --ends changes it.",
		);
	}
	let empties = store
		.mailboxes()?
		.into_iter()
		.find(|summary| summary.mailbox == mailbox)
		.and_then(|summary| summary.empties);
	if let Some(empties) = empties {
		line(&format!(
			"The mailbox takes nothing more. Its devices may fetch what it holds until {} UTC; the relay then destroys it.",
			moment(empties)
		));
	}
	Ok(())
}

/// Renews plans with the tokens that `input` holds, one a line: tells what each did, and
/// fails if one did not work.
fn renew(folder: &Path, input: impl std::io::BufRead) -> Result<(), Fault> {
	let store = store(folder)?;
	let relay = relay_key(folder)?;
	let mut refused = 0_usize;
	for (number, text) in input.lines().enumerate() {
		let text =
			text.map_err(|error| Fault::Failed(format!("cannot read the tokens: {error}")))?;
		let text = text.trim();
		if text.is_empty() {
			continue;
		}
		let token = text
			.parse::<MailboxLink>()
			.map(|link| link.token)
			.ok()
			.or_else(|| Token::from_text(text));
		let Some(token) = token else {
			line(&format!(
				"Line {}: no token, nor a link to a mailbox.",
				number + 1
			));
			refused += 1;
			continue;
		};
		let mailbox = token.mailbox;
		let told = match store.renew(&token, &relay)? {
			Renewal::Renewed => format!("renewed: {}", plan_text(&token.plan)),
			Renewal::Current => "its plan has this token's terms, or later ones".to_owned(),
			Renewal::NoMailbox => {
				refused += 1;
				"the relay keeps no such mailbox: none opened it yet, or it is gone".to_owned()
			}
			Renewal::NotWorking => {
				refused += 1;
				"the token does not work: its issuer is not listed, its signature does not check, or its time is over".to_owned()
			}
			Renewal::OtherRelay => {
				refused += 1;
				"the token is for another relay".to_owned()
			}
			Renewal::OtherIssuer => {
				refused += 1;
				"another issuer signs the mailbox's plan".to_owned()
			}
			_ => {
				refused += 1;
				"the token renews nothing".to_owned()
			}
		};
		println!("{mailbox}: {told}");
	}
	match refused {
		0 => Ok(()),
		1 => Err(Fault::Failed("1 line renewed no plan".to_owned())),
		more => Err(Fault::Failed(format!("{more} lines renewed no plan"))),
	}
}

/// Lists what mailboxes took and gave on each of the last `days` days.
fn usage(folder: &Path, mailbox: Option<MailboxId>, days: u16, json: bool) -> Result<(), Fault> {
	let store = store(folder)?;
	let today = now() / DAY;
	let from = today.saturating_sub(u64::from(days) - 1);
	let usage = store.usage(mailbox, from)?;
	if json {
		for day in &usage {
			println!("{}", usage_json(day));
		}
	} else {
		print!("{}", usage_table(&usage));
	}
	Ok(())
}

/// A mailbox's use on a day, as a JSON object.
fn usage_json(usage: &Usage) -> String {
	format!(
		r#"{{"mailbox":"{}","day":"{}","taken":{},"given":{},"connections":{}}}"#,
		usage.mailbox,
		day_text(usage.day),
		usage.taken,
		usage.given,
		usage.connections
	)
}

/// A day, counted from 1970, as its date.
fn day_text(day: u64) -> String {
	i64::try_from(day)
		.ok()
		.and_then(Day::from_days_since_epoch)
		.map_or_else(String::new, |day| day.to_string())
}

/// The use of mailboxes as a table, a line for each mailbox and day.
fn usage_table(usage: &[Usage]) -> String {
	if usage.is_empty() {
		return "No mailbox took or gave anything on these days.\n".to_owned();
	}
	let mut rows =
		vec![["MAILBOX", "DAY (UTC)", "TAKEN", "GIVEN", "CONNECTIONS"].map(str::to_owned)];
	for day in usage {
		rows.push([
			day.mailbox.to_string(),
			day_text(day.day),
			size_text(day.taken),
			size_text(day.given),
			day.connections.to_string(),
		]);
	}
	aligned(&rows)
}

/// Lists, adds or removes the keys whose tokens the relay takes.
fn issuer(folder: &Path, command: IssuerCommand) -> Result<(), Fault> {
	let store = store(folder)?;
	let key = |text: &str| {
		from_z_base_32(text.trim()).ok_or_else(|| {
			Fault::Settings(format!(
				"{text:?} is no key: 52 letters and digits of z-base-32"
			))
		})
	};
	match command {
		IssuerCommand::Add { key: text } => {
			let issuer = key(&text)?;
			if issuer == relay_key(folder)? {
				line("The relay takes the tokens of its own key already.");
			} else if store.trust(&issuer)? {
				line(&format!(
					"The relay takes the tokens of {} from now on.",
					z_base_32(&issuer)
				));
			} else {
				line(&format!(
					"The relay takes the tokens of {} already.",
					z_base_32(&issuer)
				));
			}
		}
		IssuerCommand::Remove { key: text } => {
			let issuer = key(&text)?;
			if store.distrust(&issuer)? {
				line(&format!(
					"The relay takes no token of {} from now on; the plans that its tokens set stay.",
					z_base_32(&issuer)
				));
			} else {
				return Err(Fault::Settings(format!(
					"{} is not listed",
					z_base_32(&issuer)
				)));
			}
		}
		IssuerCommand::List => {
			println!("{}  (the relay's own)", z_base_32(&relay_key(folder)?));
			for issuer in store.issuers()? {
				println!("{}", z_base_32(&issuer));
			}
		}
	}
	Ok(())
}

/// Lists the mailboxes in `folder`.
fn list(folder: &Path) -> Result<(), Fault> {
	let mailboxes = store(folder)?.mailboxes()?;
	print!("{}", table(&mailboxes));
	Ok(())
}

/// The mailboxes as a table, a line for each.
fn table(mailboxes: &[MailboxSummary]) -> String {
	if mailboxes.is_empty() {
		return "No mailbox is open.\n".to_owned();
	}
	let mut rows = vec![
		[
			"MAILBOX",
			"OPENED (UTC)",
			"USED",
			"STORAGE",
			"FORWARDING",
			"PLAN ENDS (UTC)",
			"LOGS",
			"OWNERS",
			"ORDERS",
			"",
		]
		.map(str::to_owned),
	];
	for mailbox in mailboxes {
		let note = match (mailbox.destroys, mailbox.empties) {
			_ if mailbox.closing => "closing".to_owned(),
			(Some(destroys), _) => format!("ended, goes {}", moment(destroys)),
			(None, Some(empties)) => format!("emptied {}", moment(empties)),
			(None, None) => String::new(),
		};
		rows.push([
			mailbox.mailbox.to_string(),
			moment(mailbox.opened),
			size_text(mailbox.used),
			mailbox
				.plan
				.storage
				.map_or_else(|| "none".to_owned(), size_text),
			if mailbox.plan.forwards { "on" } else { "off" }.to_owned(),
			mailbox.plan.ends.map_or_else(|| "never".to_owned(), moment),
			mailbox.logs.to_string(),
			mailbox.owners.to_string(),
			mailbox.orders.to_string(),
			note,
		]);
	}
	aligned(&rows)
}

/// Rows as lines of aligned columns.
fn aligned<const N: usize>(rows: &[[String; N]]) -> String {
	let mut widths = [0; N];
	for row in rows {
		for (width, cell) in widths.iter_mut().zip(row) {
			*width = (*width).max(cell.chars().count());
		}
	}
	let mut text = String::new();
	for row in rows {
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

/// When a plan ends, as the operator writes it: a day, as 2027-12-31, at midnight in UTC;
/// `now`; or `never`.
pub(crate) fn parse_end(text: &str) -> Result<End, String> {
	match text.trim().to_ascii_lowercase().as_str() {
		"never" => Ok(End::Never),
		"now" => Ok(End::At(now())),
		day => day
			.parse::<Day>()
			.ok()
			.and_then(|day| u64::try_from(day.days_since_epoch()).ok())
			.and_then(|days| days.checked_mul(DAY))
			.map(End::At)
			.ok_or_else(|| format!("{text:?} is no day: a date such as 2027-12-31, now or never")),
	}
}

/// A switch as the operator writes it: `on` or `off`.
pub(crate) fn parse_switch(text: &str) -> Result<bool, String> {
	match text.trim().to_ascii_lowercase().as_str() {
		"on" => Ok(true),
		"off" => Ok(false),
		_ => Err(format!("{text:?} is neither on nor off")),
	}
}

/// What a mailbox keeps, as the operator writes it: a size, or `none`.
pub(crate) fn parse_storage(text: &str) -> Result<Storage, String> {
	if text.trim().eq_ignore_ascii_case("none") {
		return Ok(Storage(None));
	}
	match parse_size(text)? {
		0 => Err("a mailbox that keeps nothing is --storage none".to_owned()),
		bytes => Ok(Storage(Some(bytes))),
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
	fn a_storage_limit_is_a_size_or_none() {
		assert_eq!(parse_storage("None"), Ok(Storage(None)));
		assert_eq!(parse_storage("1 KiB"), Ok(Storage(Some(1024))));
		let nothing = parse_storage("0 GB").expect_err("no limit");
		assert!(nothing.contains("--storage none"), "{nothing}");
		assert_eq!(
			plan_text(&Plan::forwarding()),
			"forwarding alone, without end"
		);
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
			plan: Plan::lasting(50 << 30),
			destroys: None,
			empties: None,
			used: 1536 << 20,
			logs: 3,
			owners: 2,
			orders: 0,
			closing: true,
		};
		let text = table(std::slice::from_ref(&mailbox));
		let lines: Vec<&str> = text.lines().collect();
		assert_eq!(lines.len(), 2, "{text}");
		assert!(lines[0].starts_with("MAILBOX "), "{text}");
		assert!(lines[1].ends_with("  closing"), "{text}");
		assert_eq!(lines[0].find("USED"), lines[1].find("1.5 GiB"), "{text}");
		assert_eq!(table(&[]), "No mailbox is open.\n");
		let emptied = MailboxSummary {
			plan: Plan::forwarding(),
			empties: Some(1_800_016_496_000),
			closing: false,
			..mailbox
		};
		let text = table(&[emptied]);
		assert!(text.ends_with("  emptied 2027-01-15 12:34\n"), "{text}");
		assert!(text.contains("  none     on "), "{text}");
	}
}
