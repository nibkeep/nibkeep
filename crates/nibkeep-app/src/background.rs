//! Syncing in the background, as a phone's system starts it now and then while the app is
//! closed ([technical design](https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#105-the-sync-role)):
//! a *run* opens the library by the keystore, takes the sync role if no other program holds
//! it, syncs with the devices it finds and its mailboxes for a while
//! ([`nibkeep_node::hold_until`]), lets go, and records how it went. It asks the person
//! nothing, and never opens the secrets. The platform's code starts it, as from Android's
//! `WorkManager` or an iPhone's background task, and tells it to stop when the platform's
//! time is up, or the app comes to the screen.
//!
//! Beside the library's folder, in the app's own folder, are two files of the library's
//! folder's name: `NAME.background.json`, which says whether the person turned syncing in
//! the background off, as it is on by default; and `NAME.background-run.json`, which says
//! how the last run went.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, TryLockError};
use std::time::{Duration, Instant};

use getrandom::SysRng;
use getrandom::rand_core::UnwrapErr;
use nibkeep_base::EntityId;
use nibkeep_node::{
	DEFAULT_PORT, Held, HeldUntil, Holding, KEYSTORE_SERVICE, Library, NetworkOptions, NodeError,
	Pace, Protection, Role, Unlocker, Until, resolved_path,
};
use serde_json::{Value as Json, json};

use crate::held::{WAIT_FOR_OTHERS, with_open};
use crate::keystore::{keystore, lost};
use crate::setup::{Protect, data, declare_phone};
use crate::{Failure, app, take, wall_millis};

/// How long a run may take, unless the request says: two minutes, well within Android's ten.
const RUN_TIME: Duration = Duration::from_mins(2);

/// How long a run may take at most, whatever the request says.
const MOST_TIME: Duration = Duration::from_mins(9);

/// Set to stop the run under way, as when the platform's time is up, or the app comes to
/// the screen.
static STOP: AtomicBool = AtomicBool::new(false);

/// Held while a run is under way: one at a time in a process.
static RUNNING: Mutex<()> = Mutex::new(());

/// The operations of syncing in the background, which [`answer`] answers.
pub const OPERATIONS: [&str; 6] = [
	"background_sync",
	"stop_background_sync",
	"background_sync_state",
	"background_sync_on",
	"background_sync_off",
	"keep_key_in_keystore",
];

/// Answers a request of syncing in the background.
///
/// # Errors
///
/// A [`Failure::Request`] for an operation it does not know, and as the operation fails.
pub fn answer(op: &str, request: &mut Json) -> Result<Json, Failure> {
	match op {
		"background_sync" => Ok(run(request)),
		"stop_background_sync" => {
			stop();
			Ok(json!({}))
		}
		"background_sync_state" => state(&take(request, "folder")),
		"background_sync_on" => turn(&take(request, "folder"), true),
		"background_sync_off" => turn(&take(request, "folder"), false),
		"keep_key_in_keystore" => keep_key_in_keystore(request),
		_ => Err(Failure::Request(format!("there is no operation {op}"))),
	}
}

/// Tells the run under way, if any, to stop: it lets go of the role within a few seconds,
/// as its syncs end at their next message. The app does so as it starts syncing itself.
pub fn stop() {
	STOP.store(true, Ordering::SeqCst);
}

/// The file of `folder`'s, beside it, whose name ends with `ending`.
fn beside(folder: &str, ending: &str) -> PathBuf {
	let folder = Path::new(folder);
	let name = folder
		.file_name()
		.map_or_else(|| "library".into(), |name| name.to_string_lossy());
	folder.with_file_name(format!("{name}.{ending}"))
}

/// The file that says whether syncing in the background is off.
fn setting(folder: &str) -> PathBuf {
	beside(folder, "background.json")
}

/// The file that says how the last run went.
fn last_run(folder: &str) -> PathBuf {
	beside(folder, "background-run.json")
}

/// Reads a small JSON file, or `None` if there is none, or it does not read.
fn read(path: &Path) -> Option<Json> {
	serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// Writes a small JSON file whole: to a file beside it first, then in its place.
fn write(path: &Path, json: &Json) -> Result<(), Failure> {
	let written = path.with_extension("json.new");
	let failed = |error: std::io::Error| {
		Failure::Request(format!("{} cannot be written: {error}", path.display()))
	};
	std::fs::write(&written, json.to_string()).map_err(failed)?;
	std::fs::rename(&written, path).map_err(failed)
}

/// Whether the person left syncing in the background on for the library in `folder`.
fn is_on(folder: &str) -> bool {
	read(&setting(folder)).is_none_or(|setting| setting["on"] != false)
}

/// Whether the library in `directory` opens by the keystore, which asks the person nothing.
fn by_keystore(directory: &Path) -> bool {
	matches!(
		Library::protection(directory),
		Ok(Protection::Keystore { service, .. }) if service == KEYSTORE_SERVICE
	)
}

/// For the library in the request's `folder`: whether syncing in the background is on,
/// whether its key is in the keystore, which a run needs, and how the last run went, as
/// [`run`] answers it, if one did.
///
/// # Errors
///
/// None yet: a library that is not there has its key in no keystore.
pub fn state(folder: &str) -> Result<Json, Failure> {
	Ok(json!({
		"on": is_on(folder),
		"keystore": by_keystore(&data(folder)),
		"last": read(&last_run(folder)),
	}))
}

/// Turns syncing in the background on or off for the library in `folder`: its state then,
/// as [`state`] says.
///
/// # Errors
///
/// Where the setting cannot be written.
pub fn turn(folder: &str, on: bool) -> Result<Json, Failure> {
	write(&setting(folder), &json!({"on": on}))?;
	state(folder)
}

/// Puts the key of the library unlocked, the one in the request's `folder`, in the keystore,
/// once its `passphrase`, typed by the person, opens that library, as it must not be done by
/// someone who only has the phone: syncing in the background needs it there, as nobody is
/// there to type the passphrase.
///
/// # Errors
///
/// A wrong passphrase, [`Failure::Locked`] if the library in `folder` is locked, also while
/// another is unlocked, and where there is no keystore here, or the engine fails.
pub fn keep_key_in_keystore(request: &mut Json) -> Result<Json, Failure> {
	let passphrase = take(request, "passphrase");
	let directory = data(&take(request, "folder"));
	if passphrase.is_empty() {
		return Err(Failure::Node(NodeError::Keys(
			nibkeep_node::KeysError::WrongPassphrase,
		)));
	}
	drop(Library::open(
		&directory,
		&Unlocker::Passphrase(&passphrase),
	)?);
	let protection = Protect {
		passphrase: "",
		keystore: true,
	}
	.new_protection()?;
	with_open(|library| {
		if !library
			.library_directory()
			.is_some_and(|unlocked| same_folder(unlocked, &directory))
		{
			return Err(Failure::Locked);
		}
		library.protect(&protection, &mut UnwrapErr(SysRng))?;
		Ok(json!({}))
	})
}

/// Whether two paths are of one folder that is there, however each is written.
fn same_folder(one: &Path, other: &Path) -> bool {
	match (resolved_path(one), resolved_path(other)) {
		(Ok(one), Ok(other)) => one == other,
		_ => false,
	}
}

/// How a run went, for the status file and the app.
struct Outcome {
	/// In a word: `synced`, `alone`, `ended`, `stopped`, `held`, `running`, `off`,
	/// `keystore`, `key_lost`, `no_devices`, `no_library`, `busy` or `failed`.
	word: &'static str,
	/// What the engine said, for `failed`.
	error: Option<String>,
	/// The devices it synced with, or tried to.
	synced: Vec<Json>,
}

impl Outcome {
	const fn of(word: &'static str) -> Self {
		Self {
			word,
			error: None,
			synced: Vec::new(),
		}
	}

	fn failed(error: &NodeError) -> Self {
		Self {
			word: "failed",
			error: Some(error.to_string()),
			synced: Vec::new(),
		}
	}

	/// Whether the status file records it: not a run that did nothing, as when another
	/// program syncs, which would hide how the last run that synced went; nor one stopped
	/// before it synced with any device, as when the app comes to the screen.
	fn recorded(&self) -> bool {
		match self.word {
			"held" | "running" | "off" => false,
			"stopped" => !self.synced.is_empty(),
			_ => true,
		}
	}
}

/// A run, as the platform's code starts it: for the library in the request's `folder`, on a
/// phone whose ID is `id` and `disk`, as [`declare_phone`] takes them, for at most
/// `seconds`, two minutes by default; `why` it runs, such as `periodic`, goes to the status
/// file. Answers how it went: `outcome`, a word as the module says, with `error` for one
/// that failed; `synced`, the devices it synced with, each with its `device` name, what it
/// `received` and `sent`, and its `error`, if it failed; and when it `started` and `ended`.
pub fn run(request: &mut Json) -> Json {
	let folder = take(request, "folder");
	let why = take(request, "why");
	let seconds = request["seconds"]
		.as_u64()
		.map_or(RUN_TIME, Duration::from_secs)
		.min(MOST_TIME);
	let mut phone = json!({
		"folder": folder.as_str(),
		"id": take(request, "id").as_str(),
		"disk": take(request, "disk").as_str(),
	});
	let started = wall_millis();
	let outcome = match RUNNING.try_lock() {
		Ok(_running) => {
			STOP.store(false, Ordering::SeqCst);
			// The app syncs already, as it is on the screen; its own thread may wait for the role.
			if crate::syncing::serving_here() {
				Outcome::of("held")
			} else {
				if phone["id"] != "" {
					declare_phone(&mut phone);
				}
				sync_for_a_while(&folder, Instant::now() + seconds)
			}
		}
		Err(TryLockError::WouldBlock) => Outcome::of("running"),
		Err(TryLockError::Poisoned(_)) => Outcome::of("failed"),
	};
	let answer = json!({
		"outcome": outcome.word,
		"error": outcome.error,
		"synced": outcome.synced,
		"why": if why.is_empty() { "periodic" } else { why.as_str() },
		"started": started,
		"ended": wall_millis(),
	});
	if outcome.recorded() {
		let _ = write(&last_run(&folder), &answer);
	}
	answer
}

/// Whether the library is on no other device, and uses no mailbox.
fn nobody_to_sync_with(library: &Library) -> Result<bool, NodeError> {
	Ok(library.peers()?.is_empty() && library.mailboxes_in_use()?.is_empty())
}

/// Opens the library in `folder` by the keystore, and holds its sync role until `end`, at
/// the latest, unless another program holds it: how it went.
fn sync_for_a_while(folder: &str, end: Instant) -> Outcome {
	let directory = data(folder);
	if !is_on(folder) {
		return Outcome::of("off");
	}
	if !Library::exists(&directory) {
		return Outcome::of("no_library");
	}
	if !by_keystore(&directory) || !keystore() {
		return Outcome::of("keystore");
	}
	let library = match nibkeep_node::retry_in_use(WAIT_FOR_OTHERS, || {
		Library::open(&directory, &Unlocker::Keystore)
	}) {
		Ok(library) => library,
		Err(error) if lost(&error) => return Outcome::of("key_lost"),
		Err(error) if error.in_use() => return Outcome::of("busy"),
		Err(error) => return Outcome::failed(&error),
	};
	match nobody_to_sync_with(&library) {
		Ok(true) => return Outcome::of("no_devices"),
		Ok(false) => {}
		Err(error) => return Outcome::failed(&error),
	}
	// Without the secrets, which syncing never needs.
	let closed = library.close().without_secrets();
	let role = match Role::take(&closed) {
		Ok(Some(role)) => role,
		Ok(None) => return Outcome::of("held"),
		Err(error) => return Outcome::failed(&error),
	};
	let holding = Holding {
		program: app().name,
		network: NetworkOptions {
			discovery: true,
			port: Some(DEFAULT_PORT),
			accept: true,
			direct: true,
		},
		known: Vec::new(),
		quiet: Holding::QUIET,
		appear_wait: Holding::APPEAR_WAIT,
		check: Pace::DEFAULT,
		git: None,
		thumbnailer: None,
		stop: &STOP,
		now: &wall_millis,
	};
	let mut synced = Synced::default();
	let held = nibkeep_node::hold_until(
		&closed,
		role,
		&holding,
		&Until::at(end),
		&|| UnwrapErr(SysRng),
		&mut |held| synced.note(held),
	);
	let word = match held {
		Ok(HeldUntil::Settled) => "synced",
		Ok(HeldUntil::Alone) => "alone",
		Ok(HeldUntil::Ended) => "ended",
		Ok(HeldUntil::Stopped) => "stopped",
		Err(error) => return Outcome::failed(&error),
	};
	Outcome {
		word,
		error: None,
		synced: synced.rows(),
	}
}

/// The syncs of a run, by the device's replica.
#[derive(Default)]
struct Synced(Vec<(EntityId, Json)>);

impl Synced {
	/// Notes what the holder did, if it synced.
	fn note(&mut self, held: Held) {
		let (replica, synced) = match held {
			Held::Synced(with) => (Some(with.replica), with.synced),
			Held::Answered(answered) => (answered.replica, answered.synced),
			_ => return,
		};
		let Some(replica) = replica else {
			return;
		};
		let (received, sent, error) = match &synced {
			Ok(synced) => {
				let (received, sent) = synced.spaces.iter().fold((0, 0), |(got, gave), space| {
					(got + space.received.changes, gave + space.sent.changes)
				});
				(received, sent, None)
			}
			Err(error) => (0, 0, Some(error.to_string())),
		};
		if !self.0.iter().any(|(id, _)| *id == replica.id) {
			self.0.push((
				replica.id,
				json!({
					"device": replica.device_name,
					"app": replica.name,
					"received": 0,
					"sent": 0,
					"error": null,
				}),
			));
		}
		let Some((_, row)) = self.0.iter_mut().find(|(id, _)| *id == replica.id) else {
			return;
		};
		let add = |row: &mut Json, name: &str, more: usize| {
			row[name] = json!(row[name].as_u64().unwrap_or(0) + more as u64);
		};
		add(row, "received", received);
		add(row, "sent", sent);
		// The last sync with the device says whether it failed.
		row["error"] = json!(error);
	}

	fn rows(self) -> Vec<Json> {
		self.0.into_iter().map(|(_, row)| row).collect()
	}
}
