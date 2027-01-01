//! `nibsync`: syncs the libraries that the person chose with their other devices, from
//! login, with no window ([technical design](https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#106-syncing-from-login)).
//! With `--version`, it tells the engine's version, so that the newest copy runs. With
//! `--service`, it serves one library as a system service, such as on a NAS: with no login
//! session and no keystore, its keys unlocked by a key file.

// No console window on Windows, where the login starts it.
#![cfg_attr(windows, windows_subsystem = "windows")]

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clap::Parser;
use getrandom::SysRng;
use getrandom::rand_core::UnwrapErr;
use nibkeep_cli::RustDecoders;
use nibkeep_git::Git;
use nibkeep_node::at_login::{self, ENGINE_VERSION, LoginEntry, SERVICE_PROGRAM, ServiceOptions};
use nibkeep_node::pointer::LIBRARY_DATA;
use nibkeep_node::{BackgroundOptions, DEFAULT_PORT, NetworkOptions, service};

fn main() -> ExitCode {
	// A relay that tests run, which only a build with debug assertions trusts.
	if let Err(error) = nibkeep_node::trust_test_relay_from_environment() {
		say_failed(&error.to_string());
		return ExitCode::FAILURE;
	}
	let mut arguments = std::env::args_os().skip(1);
	match arguments.next() {
		None => {}
		Some(argument) if argument == "--version" && arguments.next().is_none() => {
			println!("{SERVICE_PROGRAM} {ENGINE_VERSION}");
			return ExitCode::SUCCESS;
		}
		Some(_) => return serve_service(AsService::parse()),
	}
	// As the replicas it opens record it, beside the other programs.
	nibkeep_node::name_program(SERVICE_PROGRAM);
	let (Some(settings), Ok(program)) = (at_login::settings_folder(), std::env::current_exe())
	else {
		say_failed("there is no home folder here");
		return ExitCode::FAILURE;
	};
	let stop = stop_on_signals();
	let network = NetworkOptions {
		discovery: true,
		port: Some(DEFAULT_PORT),
		accept: true,
		direct: true,
	};
	let mut background = BackgroundOptions::new(SERVICE_PROGRAM, network);
	reading_places(&mut background);
	let mut options = ServiceOptions::new(program, background);
	options.entry = LoginEntry::platform();
	// Tests keep it from the computer's keystore, as they keep apps.
	if !at_login::app::kept_away() {
		options.locked = keystore_locked();
	}
	#[cfg(all(
		unix,
		not(any(target_os = "macos", target_os = "ios", target_os = "android"))
	))]
	linux::end_with_session(Arc::clone(&stop));
	match at_login::serve_at_login(&settings, &options, now, || UnwrapErr(SysRng), &stop) {
		Ok(_) => ExitCode::SUCCESS,
		Err(error) => {
			say_failed(&error.to_string());
			ExitCode::FAILURE
		}
	}
}

/// Gives the holder of the sync role what live places need: the person's Git, which reads the
/// repositories in them, and what makes thumbnails of the pictures that they record.
fn reading_places(background: &mut BackgroundOptions) {
	background.git = Some(Git::person().into_reader());
	background.thumbnailer = Some(Arc::new(RustDecoders));
}

/// Syncs the libraries that you turned on with nib sync --at-login on, from login, with no
/// window, when started with no arguments. With --service, it serves one library as a system
/// service instead.
#[derive(Debug, Parser)]
#[command(name = SERVICE_PROGRAM, bin_name = SERVICE_PROGRAM, version = ENGINE_VERSION)]
struct AsService {
	/// Serves one library as a system service, such as on a NAS: with no login session, no
	/// keystore and no login entry, its keys unlocked by a key file, never its secrets. It
	/// takes connections at one UDP port, announces itself on the home network, writes what
	/// it does to standard error, and ends on SIGTERM or SIGINT. While the library cannot be
	/// opened, it tries again.
	#[arg(long, required = true)]
	service: bool,
	/// The library: the folder that holds it in its folder .nib, as nib --library takes it.
	/// Without it, the one that the environment variable `NIBKEEP_LIBRARY` names.
	#[arg(long, value_name = "FOLDER")]
	library: Option<PathBuf>,
	/// The key file that nib init --key-file made, which unlocks the library's keys.
	#[arg(long, value_name = "FILE", env = "NIBKEEP_KEY_FILE")]
	key_file: Option<PathBuf>,
	/// The UDP port to take connections on, and no other: the one that the router forwards
	/// to this computer. It ends if another program has it. With 0, any free one.
	#[arg(
		long,
		value_name = "PORT",
		env = "NIBKEEP_PORT",
		default_value_t = DEFAULT_PORT
	)]
	port: u16,
}

/// Runs `nibsync --service`: serves one library, until stopped, writing what it does to
/// standard error, as plain lines for the system's journal.
fn serve_service(arguments: AsService) -> ExitCode {
	let given = |path: Option<PathBuf>| path.filter(|path| !path.as_os_str().is_empty());
	// An empty NIBKEEP_LIBRARY names none, as for nib.
	let library = arguments
		.library
		.or_else(|| std::env::var_os("NIBKEEP_LIBRARY").map(PathBuf::from));
	let (Some(library), Some(key_file)) = (given(library), given(arguments.key_file)) else {
		say_failed(
			"--service needs the library, with --library FOLDER or NIBKEEP_LIBRARY, and its key file, with --key-file FILE or NIBKEEP_KEY_FILE",
		);
		return ExitCode::from(2);
	};
	let folder = match std::path::absolute(&library) {
		Ok(folder) => folder,
		Err(error) => {
			say_failed(&format!("{}: {error}", library.display()));
			return ExitCode::FAILURE;
		}
	};
	let directory = folder.join(LIBRARY_DATA);
	let key = match nibkeep_cli::read_key_file(&key_file) {
		Ok(key) => key,
		Err(error) => {
			say_failed(&error.to_string());
			return ExitCode::FAILURE;
		}
	};
	// As the replicas it opens record it, beside the other programs.
	nibkeep_node::name_program(SERVICE_PROGRAM);
	let stop = stop_on_signals();
	let port = (arguments.port != 0).then_some(arguments.port);
	let mut options = service::Options::new(port);
	reading_places(&mut options.background);
	log(&format!(
		"{SERVICE_PROGRAM} {ENGINE_VERSION} serves the library in {}.\n",
		folder.display()
	));
	let ended = service::serve(
		&directory,
		&key,
		&options,
		(now, || UnwrapErr(SysRng)),
		&stop,
		move |event| log(&nibkeep_cli::service::event_text(&event, &folder)),
	);
	log(&nibkeep_cli::service::ended_text(&ended));
	match ended {
		service::Ended::Stopped => ExitCode::SUCCESS,
		service::Ended::PortTaken { .. } => ExitCode::FAILURE,
	}
}

/// Says on standard error why the program ends, as [`log`] writes it.
fn say_failed(why: &str) {
	log(&format!("{SERVICE_PROGRAM}: {why}\n"));
}

/// Writes lines to standard error at once, with what another device wrote, such as its
/// name, and what a path or an error holds, unable to change what a terminal shows.
#[expect(clippy::disallowed_macros, reason = "the text is printable")]
fn log(text: &str) {
	if !text.is_empty() {
		eprint!("{}", nibkeep_cli::printable(text));
	}
}

/// A flag that SIGINT, SIGTERM and SIGHUP set, as Ctrl-C and the system's service manager
/// send them, and Windows' Ctrl-C and closing of the console.
fn stop_on_signals() -> Arc<AtomicBool> {
	let stop = Arc::new(AtomicBool::new(false));
	{
		let stop = Arc::clone(&stop);
		let _ = ctrlc::set_handler(move || stop.store(true, Ordering::SeqCst));
	}
	stop
}

/// How often it tries again to reach the platform's keystore, which may not be there yet at
/// login, as before the session's bus starts.
const KEYSTORE_LOOK: Duration = Duration::from_secs(5);

/// Whether the keystore holds an entry locked: as long as the platform's keystore cannot be
/// reached, every entry counts as locked, and a thread tries again to reach it; on Linux, the
/// Secret Service then tells.
fn keystore_locked() -> Arc<at_login::KeyringLocked> {
	let ready = Arc::new(AtomicBool::new(nibkeep_cli::platform_keystore()));
	if !ready.load(Ordering::SeqCst) {
		let ready = Arc::clone(&ready);
		std::thread::spawn(move || {
			while !nibkeep_cli::platform_keystore() {
				std::thread::sleep(KEYSTORE_LOOK);
			}
			ready.store(true, Ordering::SeqCst);
		});
	}
	Arc::new(move |service, account| {
		if !ready.load(Ordering::SeqCst) {
			return true;
		}
		#[cfg(all(
			unix,
			not(any(target_os = "macos", target_os = "ios", target_os = "android"))
		))]
		return linux::keyring_locked(service, account);
		#[cfg(not(all(
			unix,
			not(any(target_os = "macos", target_os = "ios", target_os = "android"))
		)))]
		{
			let _ = (service, account);
			false
		}
	})
}

/// The wall clock, in milliseconds since 1970.
fn now() -> u64 {
	SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.map_or(0, |since| {
			u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
		})
}

#[cfg(all(
	unix,
	not(any(target_os = "macos", target_os = "ios", target_os = "android"))
))]
mod linux {
	//! Linux and the other systems with a Secret Service and logind.

	use std::collections::HashMap;
	use std::ffi::OsString;
	use std::process::Stdio;
	use std::sync::Arc;
	use std::sync::atomic::{AtomicBool, Ordering};
	use std::time::Duration;

	use nibkeep_node::programs;
	use secret_service::EncryptionType;
	use secret_service::blocking::SecretService;

	/// How often it asks logind whether its session is closing.
	const SESSION_LOOK: Duration = Duration::from_secs(10);

	/// Whether the Secret Service holds the keystore's entry of `service` and `account`
	/// locked, as GNOME Keyring does after an automatic login: it lists entries locked and
	/// unlocked without a prompt, which reading the key would show. An entry it does not
	/// list, as another provider may while it is closed, counts as not locked, and opening
	/// the library then finds no key.
	pub(super) fn keyring_locked(service: &str, account: &str) -> bool {
		let Ok(secrets) = SecretService::connect(EncryptionType::Plain) else {
			return false;
		};
		let attributes = HashMap::from([("service", service), ("username", account)]);
		secrets
			.search_items(attributes)
			.is_ok_and(|found| found.unlocked.is_empty() && !found.locked.is_empty())
	}

	/// How many times in a row logind may know no such session before the service takes it
	/// that the session is gone, as logind may not answer for a moment, as while it restarts.
	const GONE_AFTER: u32 = 3;

	/// Sets `stop` once logind says that this program's session is closing, or knows it no
	/// more, three times in a row once it knew it: a system may leave a session's programs
	/// running after the person logs out, as logind does unless told to kill them. Where it
	/// knows no session, or there is no `loginctl`, it never does.
	pub(super) fn end_with_session(stop: Arc<AtomicBool>) {
		let Some(session) = std::env::var_os("XDG_SESSION_ID").filter(|id| !id.is_empty()) else {
			return;
		};
		std::thread::spawn(move || {
			let (mut known, mut unknown) = (false, 0);
			while !stop.load(Ordering::SeqCst) {
				match state(&session) {
					Err(()) => return,
					Ok(Some(state)) if state == "closing" => break,
					Ok(Some(_)) => (known, unknown) = (true, 0),
					Ok(None) => unknown += 1,
				}
				if known && unknown >= GONE_AFTER {
					break;
				}
				std::thread::sleep(SESSION_LOOK);
			}
			stop.store(true, Ordering::SeqCst);
		});
	}

	/// The state of a session, as logind tells it: `None` if it knows none such; an error if
	/// there is no `loginctl` to ask.
	fn state(session: &OsString) -> Result<Option<String>, ()> {
		let shown = programs::installed("loginctl")
			.arg("show-session")
			.arg(session)
			.args(["--property=State", "--value"])
			.stdin(Stdio::null())
			.stderr(Stdio::null())
			.output()
			.map_err(|_| ())?;
		Ok(shown
			.status
			.success()
			.then(|| String::from_utf8_lossy(&shown.stdout).trim().to_owned()))
	}
}
