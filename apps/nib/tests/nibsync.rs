//! `nibsync` as a program of its own: it tells its version, and of two copies, the one
//! that the list names runs, and the other gives way
//! ([technical design](https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#106-syncing-from-login)).

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crate::common::Test;
use nibkeep_node::at_login::{
	AtLogin, ENGINE_VERSION, Served, ServiceStatus, Serving, service_running, service_version,
};

/// How long a test waits for a copy.
const PATIENCE: Duration = Duration::from_secs(60);

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
	let started = Instant::now();
	while !done() {
		assert!(started.elapsed() < PATIENCE, "{what}: not in time");
		std::thread::sleep(Duration::from_millis(50));
	}
}

/// The program that the tests built.
fn built() -> PathBuf {
	PathBuf::from(env!("CARGO_BIN_EXE_nibsync"))
}

/// A copy of the program in `folder`, as an app would ship one.
fn copy_into(folder: &Path) -> PathBuf {
	std::fs::create_dir_all(folder).expect("makes");
	let copy = folder.join(built().file_name().expect("a name"));
	if std::fs::hard_link(built(), &copy).is_err() {
		std::fs::copy(built(), &copy).expect("copies");
	}
	copy
}

/// A copy running on `state`, kept from the computer's keystore, killed when dropped.
struct Running(Child);

impl Running {
	fn start(program: &Path, state: &Path) -> Self {
		let child = Command::new(program)
			.env("NIBKEEP_STATE", state)
			.env("NIBKEEP_NO_KEYSTORE", "1")
			.env("NIBKEEP_NO_LOGIN_ENTRY", "1")
			.stdin(Stdio::null())
			.stdout(Stdio::null())
			.stderr(Stdio::null())
			.spawn()
			.expect("starts");
		Self(child)
	}

	fn ended(&mut self) -> bool {
		self.0.try_wait().expect("waits").is_some()
	}
}

impl Drop for Running {
	fn drop(&mut self) {
		let _ = self.0.kill();
		let _ = self.0.wait();
	}
}

#[test]
fn it_tells_its_version() {
	assert_eq!(service_version(&built()).as_deref(), Some(ENGINE_VERSION));
	assert_eq!(service_version(Path::new("/nowhere/nibsync")), None);
	let refused = Command::new(built())
		.arg("--sync")
		.stderr(Stdio::null())
		.status()
		.expect("runs");
	assert_eq!(refused.code(), Some(2));
}

/// What a program says of a failure holds no character that a terminal would act on.
#[test]
fn what_failed_shows_its_control_characters() {
	let test = Test::new("control characters");
	let shown = "\\u{1b}[31m";
	let nib = PathBuf::from(env!("CARGO_BIN_EXE_nib"));
	for (program, arguments) in [(built(), &[][..]), (nib, &["status"][..])] {
		let ran = Command::new(&program)
			.args(arguments)
			.current_dir(&test.here)
			.env("NIBKEEP_TEST_RELAY", "https://localhost gone\u{1b}[31m")
			.env("NIBKEEP_LIBRARY", &test.here)
			.env("NIBKEEP_STATE", test.here.join("state"))
			.env("NIBKEEP_NO_KEYSTORE", "1")
			.env("NIBKEEP_NO_LOGIN_ENTRY", "1")
			.stdin(Stdio::null())
			.output()
			.expect("runs");
		assert_eq!(ran.status.code(), Some(1), "{program:?}");
		let said = String::from_utf8(ran.stderr).expect("UTF-8");
		assert!(
			said.contains(&format!("cannot read gone{shown}: ")),
			"{said:?}"
		);
		assert!(!said.contains('\u{1b}') && said.ends_with('\n'), "{said:?}");
	}
	// A folder of state that is a file.
	#[cfg(unix)]
	{
		let state = test.here.join("state\u{1b}[31m");
		std::fs::write(&state, "").expect("writes");
		let ran = Command::new(built())
			.env("NIBKEEP_STATE", &state)
			.env("NIBKEEP_NO_KEYSTORE", "1")
			.env("NIBKEEP_NO_LOGIN_ENTRY", "1")
			.stdin(Stdio::null())
			.output()
			.expect("runs");
		assert_eq!(ran.status.code(), Some(1));
		let said = String::from_utf8(ran.stderr).expect("UTF-8");
		assert!(said.contains(&format!("state{shown}")), "{said:?}");
		assert!(!said.contains('\u{1b}') && said.ends_with('\n'), "{said:?}");
	}
}

#[test]
fn of_two_copies_the_one_the_list_names_runs() {
	// A library that is not here, which a copy keeps listed, and tries again now and then.
	let test = Test::new("two copies");
	let directory = std::path::absolute(test.here.join("gone").join(".nib")).expect("absolute");
	let state = test.here.join("state");
	let (editors, passwords) = (
		copy_into(&test.here.join("editor")),
		copy_into(&test.here.join("passwords")),
	);
	AtLogin::edit(&state, |list| {
		list.program = Some(editors.clone());
		list.add(Served {
			replica: nibkeep_base::EntityId::from_bytes([7; 16]),
			directory: directory.clone(),
		});
	})
	.expect("lists");
	let serving = || {
		ServiceStatus::read(&state)
			.expect("reads")
			.and_then(|status| status.of(&directory).cloned())
	};

	let mut first = Running::start(&editors, &state);
	wait_until("the named copy runs", || {
		serving() == Some(Serving::NotHere) && service_running(&state).expect("looks")
	});
	let mut other = Running::start(&passwords, &state);
	wait_until("a copy that the list does not name ends", || other.ended());
	assert!(!first.ended());

	AtLogin::edit(&state, |list| list.program = Some(passwords.clone())).expect("names");
	let mut second = Running::start(&passwords, &state);
	wait_until("the first ends once the list names the second", || {
		first.ended()
	});
	wait_until("the second runs", || {
		serving() == Some(Serving::NotHere) && service_running(&state).expect("looks")
	});
	assert!(!second.ended());

	// With no library left, it ends, and says nothing more.
	AtLogin::edit(&state, |list| list.libraries.clear()).expect("empties");
	wait_until("the second ends", || second.ended());
	assert!(!service_running(&state).expect("looks"));
	assert_eq!(ServiceStatus::read(&state).expect("reads"), None);
}

/// `nibsync --service` with these arguments, kept from the computer's keystore and from
/// libraries and key files that the environment names, with what it writes to standard
/// error read as it goes.
struct Service {
	child: Child,
	stderr: std::sync::Arc<std::sync::Mutex<String>>,
	reader: Option<std::thread::JoinHandle<()>>,
}

impl Service {
	fn start(arguments: &[&str]) -> Self {
		use std::io::Read;
		let mut child = Command::new(built())
			.arg("--service")
			.args(arguments)
			.env("NIBKEEP_NO_KEYSTORE", "1")
			.env("NIBKEEP_NO_LOGIN_ENTRY", "1")
			.env("NIBKEEP_LIBRARY", "")
			.env_remove("NIBKEEP_KEY_FILE")
			.env_remove("NIBKEEP_PORT")
			.stdin(Stdio::null())
			.stdout(Stdio::null())
			.stderr(Stdio::piped())
			.spawn()
			.expect("starts");
		let stderr = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
		let reader = {
			let (mut pipe, stderr) = (child.stderr.take().expect("a pipe"), stderr.clone());
			std::thread::spawn(move || {
				let mut chunk = [0; 4096];
				while let Ok(read) = pipe.read(&mut chunk) {
					if read == 0 {
						break;
					}
					stderr
						.lock()
						.expect("not poisoned")
						.push_str(&String::from_utf8_lossy(&chunk[..read]));
				}
			})
		};
		Self {
			child,
			stderr,
			reader: Some(reader),
		}
	}

	fn stderr(&self) -> String {
		self.stderr.lock().expect("not poisoned").clone()
	}

	/// Waits until it ends, and returns its exit code and all it wrote.
	fn end(mut self) -> (Option<i32>, String) {
		wait_until("the service ends", || {
			self.child.try_wait().expect("waits").is_some()
		});
		let status = self.child.wait().expect("waits");
		if let Some(reader) = self.reader.take() {
			reader.join().expect("read");
		}
		(status.code(), self.stderr())
	}
}

impl Drop for Service {
	fn drop(&mut self) {
		let _ = self.child.kill();
		let _ = self.child.wait();
	}
}

/// A key file in the test's folder, as nib init --key-file writes one.
fn key_file(test: &Test) -> PathBuf {
	let key = test.here.join("key");
	nibkeep_testkit::write_private(
		&key,
		"4f1c0a5e9b2d7c3e8f6a1b0c9d2e3f4a5b6c7d8e9f0a1b2c3d4e5f6a7b8c9d0e\n",
	);
	key
}

#[test]
fn the_service_needs_a_library_and_its_key_file() {
	let test = Test::new("service needs");
	let key = key_file(&test);
	let library = test.here.to_str().expect("UTF-8");
	for arguments in [
		&[][..],
		&["--library", library][..],
		&["--key-file", key.to_str().expect("UTF-8")][..],
	] {
		let (code, said) = Service::start(arguments).end();
		assert_eq!(code, Some(2), "{arguments:?}: {said}");
		assert_eq!(
			said,
			"nibsync: --service needs the library, with --library FOLDER or NIBKEEP_LIBRARY, and its key file, with --key-file FILE or NIBKEEP_KEY_FILE\n"
		);
	}
	#[cfg(unix)]
	{
		use std::os::unix::fs::PermissionsExt;
		std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644))
			.expect("lets others read it");
		let (code, said) = Service::start(&[
			"--library",
			library,
			"--key-file",
			key.to_str().expect("UTF-8"),
		])
		.end();
		assert_eq!(code, Some(1), "{said}");
		assert_eq!(
			said,
			format!(
				"nibsync: others can read the key file {}; make it yours alone, such as with chmod 600\n",
				key.display()
			)
		);
	}
}

#[test]
fn the_service_ends_at_once_where_another_program_has_its_port() {
	let test = Test::new("service port taken");
	let key = key_file(&test);
	let taken = std::net::UdpSocket::bind((std::net::Ipv4Addr::UNSPECIFIED, 0)).expect("binds");
	let port = taken.local_addr().expect("an address").port().to_string();
	let (code, said) = Service::start(&[
		"--library",
		test.here.to_str().expect("UTF-8"),
		"--key-file",
		key.to_str().expect("UTF-8"),
		"--port",
		&port,
	])
	.end();
	assert_eq!(code, Some(1), "{said}");
	assert!(
		said.contains(&format!(
			"\nThe UDP port {port} cannot be used ("
		)) && said.ends_with(
			"). The router forwards one port to this computer, so nibsync takes no other: stop the program that has it, or give nibsync another port with --port, and forward that one.\n"
		),
		"{said}"
	);
}

/// It tries again while the library cannot be opened, and SIGTERM, as the system's service
/// manager sends it, ends it cleanly.
#[cfg(unix)]
#[test]
fn the_service_tries_again_until_sigterm_stops_it() {
	let test = Test::new("service sigterm");
	let key = key_file(&test);
	let service = Service::start(&[
		"--library",
		test.here.to_str().expect("UTF-8"),
		"--key-file",
		key.to_str().expect("UTF-8"),
		"--port",
		"0",
	]);
	wait_until("it tries to open the library", || {
		service
			.stderr()
			.contains(": there is no library here. Trying again in 2 s.\n")
	});
	let sent = Command::new("kill")
		.args(["-TERM", &service.child.id().to_string()])
		.status()
		.expect("runs kill");
	assert!(sent.success());
	let (code, said) = service.end();
	assert_eq!(code, Some(0), "{said}");
	let folder = std::path::absolute(&test.here).expect("absolute");
	assert!(
		said.starts_with(&format!(
			"nibsync {ENGINE_VERSION} serves the library in {}.\nCannot open the library in {}: there is no library here. Trying again in 2 s.\n",
			folder.display(),
			folder.display()
		)),
		"{said}"
	);
	assert!(said.ends_with("\nStopped.\n"), "{said}");
}

#[test]
fn the_service_tells_whether_it_reached_its_relay() {
	use nibkeep_node::service::Event;
	use nibkeep_node::{Held, RelayAway};
	let folder = Path::new("/srv/library");
	let reached = Held::Relay {
		relay: "https://relay.example.org".to_owned(),
		reached: Ok(()),
	};
	assert_eq!(
		nibkeep_cli::service::event_text(&Event::Held(&reached), folder),
		"Reached the relay https://relay.example.org: devices that do not find this one reach it through there.\n"
	);
	let away = Held::Relay {
		relay: "https://relay.example.org".to_owned(),
		reached: Err(RelayAway::NotReached(
			"the relay did not answer in time".to_owned(),
		)),
	};
	assert_eq!(
		nibkeep_cli::service::event_text(&Event::Held(&away), folder),
		"The relay https://relay.example.org cannot be reached (the relay did not answer in time): devices that do not find this one reach it there once it can be.\n"
	);
	let refused = Held::Relay {
		relay: "https://relay.example.org".to_owned(),
		reached: Err(RelayAway::Refused("not listed on this relay".to_owned())),
	};
	assert_eq!(
		nibkeep_cli::service::event_text(&Event::Held(&refused), folder),
		"The relay https://relay.example.org does not forward for this device (not listed on this relay): devices that do not find this one cannot reach it there until the relay's operator lets it.\n"
	);
}
