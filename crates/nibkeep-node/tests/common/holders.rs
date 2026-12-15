//! A holder of the sync role, and the devices that call it, for the tests of whom it
//! answers.

use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use nibkeep_net::Network;
use nibkeep_node::{Closed, Held, Holding, Library, NetworkOptions, PairingCode, Role, Syncing};
use nibkeep_sync::{SyncError, Synced};
use nibkeep_testkit::TestRng;

use super::{library, now, pair_with};

/// How long a test waits for what a holder does.
pub(crate) const PATIENCE: Duration = Duration::from_secs(30);

/// Waits until `done` says so, or fails after [`PATIENCE`].
pub(crate) fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
	let started = Instant::now();
	while !done() {
		assert!(started.elapsed() < PATIENCE, "{what}: not in time");
		std::thread::sleep(Duration::from_millis(50));
	}
}

/// The clock of the holders and the devices that call them.
pub(crate) fn clock() -> u64 {
	now() + 120_000
}

/// A UDP port that is free now, on this computer.
pub(crate) fn free_port() -> u16 {
	UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
		.and_then(|socket| socket.local_addr())
		.expect("binds")
		.port()
}

/// Sets a flag as it goes, so that a test that fails stops the holders it started.
pub(crate) struct Stops<'a>(pub(crate) &'a AtomicBool);

impl Drop for Stops<'_> {
	fn drop(&mut self) {
		self.0.store(true, Ordering::SeqCst);
	}
}

/// A laptop's library and a desk's paired with it, both closed, in their folders.
pub(crate) struct Paired {
	pub(crate) laptop: Closed,
	pub(crate) desk: Closed,
	pub(crate) desk_folder: PathBuf,
}

/// A library on a laptop, and one on a desk paired with it.
pub(crate) fn paired(name: &str) -> Paired {
	let mut rng = TestRng::new(name);
	let (_, mut laptop) = library(&format!("{name} laptop"), &mut rng);
	let desk_folder =
		nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), &format!("{name} desk"));
	std::fs::remove_dir(&desk_folder).expect("removes");
	let code = PairingCode::generate(&mut rng);
	let (sponsored, joined) = pair_with(&mut laptop, &desk_folder, &code, &code, &mut rng);
	sponsored.expect("paired");
	Paired {
		laptop: laptop.close(),
		desk: joined.expect("joined").library.close(),
		desk_folder,
	}
}

/// What a holder told, in short: `started`, `failed: …`, `answered` or `refused: …`.
pub(crate) type Told = Mutex<Vec<String>>;

/// Whether a holder told something that begins with `start` and holds `part`.
pub(crate) fn told(told: &Told, start: &str, part: &str) -> bool {
	told.lock()
		.expect("locks")
		.iter()
		.any(|line| line.starts_with(start) && line.contains(part))
}

/// Holds the role of `closed` on `port` until `stop` is set, noting what it tells in
/// `told`.
///
/// # Panics
///
/// If the holder ends with an error.
pub(crate) fn hold(closed: &Closed, port: u16, stop: &AtomicBool, told: &Told) {
	let network = NetworkOptions {
		discovery: false,
		port: Some(port),
		accept: true,
		direct: true,
	};
	hold_with(closed, network, stop, told);
}

/// Holds the role of `closed` with an endpoint that sends and takes packets only through
/// relays, until `stop` is set, noting what it tells in `told`.
///
/// # Panics
///
/// If the holder ends with an error.
pub(crate) fn hold_relayed(closed: &Closed, stop: &AtomicBool, told: &Told) {
	hold_with(closed, RELAYED, stop, told);
}

/// An endpoint that sends and takes packets only through relays, and takes connections.
pub(crate) const RELAYED: NetworkOptions = NetworkOptions {
	discovery: false,
	port: None,
	accept: true,
	direct: false,
};

/// Holds the role of `closed` with an endpoint as `network` says, until `stop` is set,
/// noting what it tells in `told`.
fn hold_with(closed: &Closed, network: NetworkOptions, stop: &AtomicBool, told: &Told) {
	let role = Role::take(closed).expect("takes").expect("free");
	let holding = Holding {
		program: "test",
		network,
		known: Vec::new(),
		quiet: Duration::from_millis(200),
		appear_wait: Duration::from_millis(200),
		check: nibkeep_node::Pace::DEFAULT,
		stop,
		now: &clock,
	};
	nibkeep_node::hold(
		closed,
		role,
		&holding,
		&|| TestRng::new("a holder's thread"),
		&mut |held| {
			let line = match held {
				Held::Started { .. } => "started".to_owned(),
				Held::Failed(error) => format!("failed: {error}"),
				Held::Answered(answered) => match answered.synced {
					Ok(_) => "answered".to_owned(),
					Err(error) => format!("refused: {error}"),
				},
				Held::Relay { relay, reached } => match reached {
					Ok(()) => format!("relay {relay}: reached"),
					Err(why) => format!("relay {relay}: {why}"),
				},
				other => format!("{other:?}"),
			};
			told.lock().expect("locks").push(line);
		},
	)
	.expect("holds");
}

/// A device that calls holders: a library of its own, and an endpoint that only connects.
pub(crate) fn caller(closed: &Closed) -> (Library, Network) {
	let library = closed.open().expect("opens");
	let network = library
		.network(NetworkOptions {
			discovery: false,
			port: None,
			accept: false,
			direct: true,
		})
		.expect("starts");
	(library, network)
}

/// Syncs `library` once, over `network`, with the holder whose endpoint is `endpoint`, on
/// `port` of this computer.
///
/// # Panics
///
/// If it cannot connect.
pub(crate) fn call(
	library: &mut Library,
	network: &Network,
	(endpoint, port): ([u8; 32], u16),
) -> Result<Synced, SyncError> {
	let mut connection = network
		.connect_at(
			endpoint,
			&[SocketAddr::from((Ipv4Addr::LOCALHOST, port))],
			nibkeep_net::Protocol::Sync,
			PATIENCE,
		)
		.expect("connects");
	let synced = nibkeep_sync::initiate(&mut connection, &mut Syncing::new(library, &clock));
	connection.close();
	synced
}
