//! The service mode of `nibsync` ([technical design](https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#106-syncing-from-login)):
//! one library, whose keys a key file unlocks, served at one fixed port with no keystore;
//! opened again and again until it can be, and given up at once for a port that another
//! program has.

use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::common::{now, pair_with};
use nibkeep_governance::{NAME, PERSON};
use nibkeep_model::{Name, Value};
use nibkeep_node::at_login::SERVICE_PROGRAM;
use nibkeep_node::service::{self, Ended, Event, Options};
use nibkeep_node::{
	Background, BackgroundOptions, Closed, KeysError, Library, NetworkOptions, NewLibrary,
	NewProtection, NodeError, PairingCode, PassphraseParams, Unlocker,
};
use nibkeep_testkit::TestRng;

/// What a key file holds, as `nib init --key-file` writes it.
const KEY: &str = "4f1c0a5e9b2d7c3e8f6a1b0c9d2e3f4a5b6c7d8e9f0a1b2c3d4e5f6a7b8c9d0e";

/// How long a test waits for what the service does.
const PATIENCE: Duration = Duration::from_secs(30);

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
	let started = Instant::now();
	while !done() {
		assert!(started.elapsed() < PATIENCE, "{what}: not in time");
		std::thread::sleep(Duration::from_millis(50));
	}
}

fn directory(name: &str) -> PathBuf {
	nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), name)
}

fn free_port() -> u16 {
	UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
		.and_then(|socket| socket.local_addr())
		.expect("binds")
		.port()
}

fn clock() -> u64 {
	now() + 120_000
}

/// A new library, its keys protected by the key, as a NAS's are.
fn nas_library(directory: &Path, rng: &mut TestRng) -> Library {
	Library::create(
		directory,
		&NewLibrary::new("Ada", "nas", "nib"),
		&NewProtection::Passphrase(KEY, PassphraseParams::new(64, 1, 1).expect("valid")),
		now(),
		rng,
	)
	.expect("creates")
}

fn open_nas(directory: &Path) -> Library {
	Library::open(directory, &Unlocker::Passphrase(KEY)).expect("opens")
}

/// The program that holds the role of a library's replica, once it runs an endpoint.
fn holder(library: &Library) -> Option<String> {
	library
		.sync_records(TestRng::new("a reader"))
		.expect("records")
		.holder()
		.expect("reads")
		.filter(|holder| holder.port.is_some())
		.map(|holder| holder.program)
}

fn found(library: &Library, word: &str) -> usize {
	library
		.search(library.personal_space(), word)
		.expect("searches")
		.len()
}

fn add_person(library: &mut Library, name: &str, rng: &mut TestRng) {
	let personal = library.personal_space();
	library
		.create_entity(
			personal,
			&[PERSON],
			vec![(NAME, Value::Name(Name::new(name)))],
			now() + 180_000,
			rng,
		)
		.expect("adds");
}

/// Options that take connections at `port` alone, with no discovery, and know where the
/// other replica is.
fn options(port: u16, other: ([u8; 32], u16)) -> Options {
	let mut options = Options::new(Some(port));
	options.background.network.discovery = false;
	options.background.known = vec![(
		other.0,
		vec![SocketAddr::from((Ipv4Addr::LOCALHOST, other.1))],
	)];
	options.background.quiet = Duration::from_millis(200);
	options.background.appear_wait = Duration::from_millis(200);
	options.look = Duration::from_millis(100);
	options
}

/// The service on a thread of its own, with what it told, as lines; a test that fails
/// stops it.
struct Running {
	stop: Arc<AtomicBool>,
	told: Arc<Mutex<Vec<String>>>,
	thread: Option<JoinHandle<Ended>>,
}

impl Running {
	fn start(directory: &Path, key: &'static str, options: Options) -> Self {
		let stop = Arc::new(AtomicBool::new(false));
		let told = Arc::new(Mutex::new(Vec::new()));
		let thread = {
			let (directory, stop, told) =
				(directory.to_owned(), Arc::clone(&stop), Arc::clone(&told));
			std::thread::spawn(move || {
				service::serve(
					&directory,
					key,
					&options,
					(clock, || TestRng::new("the service")),
					&stop,
					move |event| {
						told.lock()
							.unwrap_or_else(PoisonError::into_inner)
							.push(said(&event));
					},
				)
			})
		};
		Self {
			stop,
			told,
			thread: Some(thread),
		}
	}

	fn told(&self) -> Vec<String> {
		self.told
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.clone()
	}

	fn ended(&self) -> bool {
		self.thread.as_ref().is_none_or(JoinHandle::is_finished)
	}

	/// Waits until it ends by itself.
	fn end(mut self) -> Ended {
		wait_until("the service ends", || self.ended());
		self.thread
			.take()
			.expect("runs")
			.join()
			.expect("did not panic")
	}

	/// Stops it, and waits until it let go.
	fn stop(self) -> Ended {
		self.stop.store(true, Ordering::SeqCst);
		self.end()
	}
}

impl Drop for Running {
	fn drop(&mut self) {
		self.stop.store(true, Ordering::SeqCst);
		if let Some(thread) = self.thread.take() {
			let _ = thread.join();
		}
	}
}

/// An event in a word or two, for the tests to compare.
fn said(event: &Event<'_>) -> String {
	match event {
		Event::NotOpened { error, .. } => format!("not opened: {error}"),
		Event::State(state) if state.holding => "holding".to_owned(),
		Event::State(state) => format!("not holding: {:?}", state.failed),
		Event::Held(nibkeep_node::Held::Started { port, refused }) => {
			format!("started at {port:?}, refused {refused:?}")
		}
		Event::Held(_) => "held".to_owned(),
	}
}

/// A NAS's library, and a desk paired with it, closed.
fn nas_and_desk(name: &str) -> (PathBuf, Closed) {
	let mut rng = TestRng::new(name);
	let nas = directory(&format!("{name} nas"));
	let mut library = nas_library(&nas, &mut rng);
	let desk = directory(&format!("{name} desk"));
	std::fs::remove_dir(&desk).expect("removes");
	let code = PairingCode::generate(&mut rng);
	let (paired, joined) = pair_with(&mut library, &desk, &code, &code, &mut rng);
	paired.expect("paired");
	(nas, joined.expect("joined").library.close())
}

#[test]
fn the_service_holds_the_role_and_syncs_both_ways() {
	let (nas, desk) = nas_and_desk("service syncs");
	let ports = [free_port(), free_port()];
	let endpoints = [
		open_nas(&nas).endpoint(),
		desk.open().expect("opens").endpoint(),
	];
	let running = Running::start(&nas, KEY, options(ports[0], (endpoints[1], ports[1])));
	wait_until("the service holds the role", || {
		holder(&open_nas(&nas)).as_deref() == Some(SERVICE_PROGRAM)
	});
	assert!(
		running
			.told()
			.contains(&format!("started at {:?}, refused None", Some(ports[0]))),
		"{:?}",
		running.told()
	);
	assert!(running.told().contains(&"holding".to_owned()));

	// A change on the desk reaches the NAS, and one made on the NAS, by another program,
	// reaches the desk.
	let mut desk_options = BackgroundOptions::new(
		"desk",
		NetworkOptions {
			discovery: false,
			port: Some(ports[1]),
			accept: true,
			direct: true,
		},
	);
	desk_options.known = vec![(
		endpoints[0],
		vec![SocketAddr::from((Ipv4Addr::LOCALHOST, ports[0]))],
	)];
	desk_options.quiet = Duration::from_millis(200);
	desk_options.appear_wait = Duration::from_millis(200);
	let desk_app = Background::start(desk.without_secrets(), desk_options, clock, || {
		TestRng::new("the desk's app")
	});
	let mut rng = TestRng::new("service syncs");
	add_person(&mut desk.open().expect("opens"), "Ursula Kroeber", &mut rng);
	wait_until("the desk's person reaches the NAS", || {
		found(&open_nas(&nas), "Kroeber") == 1
	});
	add_person(&mut open_nas(&nas), "Octavia Butler", &mut rng);
	wait_until("the NAS's person reaches the desk", || {
		found(&desk.open().expect("opens"), "Butler") == 1
	});
	desk_app.wait();

	// Stopped, it lets go of the role.
	assert_eq!(running.stop(), Ended::Stopped);
	assert_eq!(holder(&open_nas(&nas)), None, "let go");
}

#[test]
fn a_port_that_another_program_has_ends_the_service_at_once() {
	let mut rng = TestRng::new("service port taken");
	let nas = directory("service port taken");
	drop(nas_library(&nas, &mut rng));
	let taken = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).expect("binds");
	let port = taken.local_addr().expect("an address").port();
	let ended = Running::start(&nas, KEY, options(port, ([0; 32], free_port()))).end();
	assert!(
		matches!(&ended, Ended::PortTaken { port: at, .. } if *at == port),
		"{ended:?}"
	);
	assert_eq!(holder(&open_nas(&nas)), None, "it never held the role");
}

#[test]
fn the_service_tries_again_until_the_library_opens() {
	let nas = directory("service tries again");
	let running = Running::start(&nas, KEY, options(free_port(), ([0; 32], free_port())));
	wait_until("it tried twice", || {
		running
			.told()
			.iter()
			.filter(|told| *told == "not opened: there is no library here")
			.count()
			>= 2
	});
	// A wrong key opens nothing either.
	let mut rng = TestRng::new("service tries again");
	drop(
		Library::create(
			&nas,
			&NewLibrary::new("Ada", "nas", "nib"),
			&NewProtection::Passphrase(
				"correct horse",
				PassphraseParams::new(64, 1, 1).expect("valid"),
			),
			now(),
			&mut rng,
		)
		.expect("creates"),
	);
	let wrong = format!(
		"not opened: {}",
		NodeError::Keys(KeysError::WrongPassphrase)
	);
	wait_until("it says the key is wrong", || {
		running.told().contains(&wrong)
	});
	assert!(!running.ended(), "it goes on trying");
	assert_eq!(running.stop(), Ended::Stopped);
}
