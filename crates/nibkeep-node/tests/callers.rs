//! Whom the holder of the sync role answers ([technical design](https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#105-the-sync-role)):
//! a device that no space lists is refused before the library opens; a known device syncs
//! while strangers flood the endpoint; one device syncs at most twice at once; and an error
//! of the system is a failure, never "busy".

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use crate::common::holders::{
	PATIENCE, Paired, Stops, Told, call, caller, clock, free_port, hold, paired, told, wait_until,
};
use crate::common::{library, today};
use nibkeep_model::{Value, fields};
use nibkeep_net::Protocol;
use nibkeep_node::{Edit, Library, Syncing};
use nibkeep_sync::{Reason, SyncError, Transport, TransportError};
use nibkeep_testkit::TestRng;

/// The address of a holder on `port` of this computer.
fn at(port: u16) -> [SocketAddr; 1] {
	[SocketAddr::from((Ipv4Addr::LOCALHOST, port))]
}

/// A device that no space of the desk lists, a known device whose sync fails as a lock file
/// of the desk's space cannot be opened, and the same device once it can: the first is
/// refused before the desk opens its library, which would fail; the second is told that the
/// sync failed, and the holder names the error. A database would not do in the lock file's
/// place: where the program has it open, `SQLite` may use a descriptor that a library closed
/// before left it, and never asks the system.
#[cfg(unix)]
#[test]
fn a_device_that_no_space_lists_is_refused_before_the_library_opens() {
	use std::os::unix::fs::PermissionsExt;

	let devices = paired("callers stranger");
	// Its own seed, or it would be the laptop.
	let mut rng = TestRng::new("callers stranger's own");
	let (_, stranger) = library("callers stranger's own", &mut rng);
	let (mut stranger, stranger_network) = caller(&stranger.close());
	let (mut laptop, laptop_network) = caller(&devices.laptop);
	let desk_endpoint = devices.desk.open().expect("opens").endpoint();
	let personal = devices.desk.open().expect("opens").personal_space();
	let gate = crate::common::replica_folder(&devices.desk_folder)
		.join("spaces")
		.join(personal.to_string())
		.join("gate");
	let port = free_port();
	let stop = AtomicBool::new(false);
	let told_here = Told::default();
	std::thread::scope(|scope| {
		scope.spawn(|| hold(&devices.desk, port, &stop, &told_here));
		let _stops = Stops(&stop);
		wait_until("the holder starts", || told(&told_here, "started", ""));
		// Opened now, the desk's library would fail.
		std::fs::set_permissions(&gate, std::fs::Permissions::from_mode(0o000)).expect("sets");
		let refused = call(&mut stranger, &stranger_network, (desk_endpoint, port));
		assert!(
			matches!(refused, Err(SyncError::Ended(Reason::Refused))),
			"{refused:?}"
		);
		let failed = call(&mut laptop, &laptop_network, (desk_endpoint, port));
		assert!(
			matches!(failed, Err(SyncError::Ended(Reason::Failed))),
			"{failed:?}"
		);
		wait_until("the holder names the error", || {
			told(&told_here, "refused: ", "Permission denied")
		});
		std::fs::set_permissions(&gate, std::fs::Permissions::from_mode(0o600)).expect("sets");
		call(&mut laptop, &laptop_network, (desk_endpoint, port)).expect("syncs");
		stop.store(true, Ordering::SeqCst);
	});
}

/// A known device syncs while strangers hold more connections than wait for their first
/// message, and others send what is no hello.
#[test]
fn a_known_device_syncs_while_strangers_flood_the_holder() {
	let devices = paired("callers flood");
	let mut rng = TestRng::new("callers flood's stranger");
	let (_, stranger) = library("callers flood's stranger", &mut rng);
	let (_, stranger_network) = caller(&stranger.close());
	let (mut laptop, laptop_network) = caller(&devices.laptop);
	let desk_endpoint = devices.desk.open().expect("opens").endpoint();
	let port = free_port();
	let stop = AtomicBool::new(false);
	let told_here = Told::default();
	std::thread::scope(|scope| {
		scope.spawn(|| hold(&devices.desk, port, &stop, &told_here));
		let _stops = Stops(&stop);
		wait_until("the holder starts", || told(&told_here, "started", ""));
		// Strangers that send what is no hello, each refused as it comes.
		for _ in 0..20 {
			let mut garbage = stranger_network
				.connect_at(desk_endpoint, &at(port), Protocol::Sync, PATIENCE)
				.expect("connects");
			let _ = garbage.send(b"no hello");
			garbage.close();
		}
		wait_until("what is no hello is refused", || {
			told(&told_here, "refused: ", "")
		});
		// Then more silent connections than wait for their first message: those over the
		// limit are closed at once.
		let mut silent = Vec::new();
		let mut closed = 0;
		for _ in 0..nibkeep_net::MOST_WAITING + 6 {
			match stranger_network.connect_at(desk_endpoint, &at(port), Protocol::Sync, PATIENCE) {
				Ok(connection) => silent.push(connection),
				Err(error) => {
					assert!(error.to_string().contains("too many"), "{error}");
					closed += 1;
				}
			}
		}
		// Closed as the holder takes them in, which a connection learns a moment later.
		wait_until("those over the limit are closed", || {
			let ended = silent
				.iter_mut()
				.map(nibkeep_sync::Transport::has_message)
				.filter(|ended| *ended)
				.count();
			closed + ended >= 6
		});
		let started = Instant::now();
		call(&mut laptop, &laptop_network, (desk_endpoint, port)).expect("syncs");
		assert!(
			started.elapsed() < Duration::from_secs(5),
			"{:?}",
			started.elapsed()
		);
		drop(silent);
		stop.store(true, Ordering::SeqCst);
	});
}

/// A connection that holds up the sync it carries after the hellos, on its second message,
/// until `release` is set: so that the holder answers it, with the library open, meanwhile.
struct Stalling<'a> {
	connection: nibkeep_net::Connection,
	sent: usize,
	stalled: &'a AtomicUsize,
	release: &'a AtomicBool,
}

impl Transport for Stalling<'_> {
	fn send(&mut self, message: &[u8]) -> Result<(), TransportError> {
		self.sent += 1;
		if self.sent == 2 {
			self.stalled.fetch_add(1, Ordering::SeqCst);
			while !self.release.load(Ordering::SeqCst) {
				std::thread::sleep(Duration::from_millis(20));
			}
		}
		self.connection.send(message)
	}

	fn receive(&mut self) -> Result<Vec<u8>, TransportError> {
		self.connection.receive()
	}

	fn has_message(&mut self) -> bool {
		self.connection.has_message()
	}

	fn binding(&self) -> [u8; 32] {
		self.connection.binding()
	}

	fn own_endpoint(&self) -> [u8; 32] {
		self.connection.own_endpoint()
	}

	fn peer_endpoint(&self) -> [u8; 32] {
		self.connection.peer_endpoint()
	}
}

/// While a device's two syncs are under way, its third is refused at once, as the holder is
/// busy; once they end, it syncs again.
#[test]
fn a_device_syncs_at_most_twice_at_once() {
	let devices = paired("callers twice");
	let (_, network) = caller(&devices.laptop);
	syncs_at_most_twice_at_once(&devices, [&network; 3], None);
}

/// A device that turned against its user calls from an endpoint of its own each time, and gets
/// no more places by that.
#[test]
fn a_device_syncs_at_most_twice_at_once_from_other_endpoints() {
	let devices = paired("callers many");
	let networks = [1, 2, 3].map(|secret| {
		nibkeep_net::Network::start(&[secret; 32], nibkeep_net::Options::LOCAL).expect("starts")
	});
	syncs_at_most_twice_at_once(&devices, networks.each_ref(), None);
}

/// Nor does it get more by stating another endpoint in its record.
#[test]
fn a_device_syncs_at_most_twice_at_once_from_an_endpoint_that_it_states_anew() {
	let devices = paired("callers restated");
	let (_, first) = caller(&devices.laptop);
	let [stated, other] = [1, 2].map(|secret| {
		nibkeep_net::Network::start(&[secret; 32], nibkeep_net::Options::LOCAL).expect("starts")
	});
	syncs_at_most_twice_at_once(&devices, [&first, &first, &stated], Some(&other));
}

/// Has the laptop state in its record that its endpoint is that of `network`, and tell the desk
/// by `other`.
fn state_endpoint(
	laptop: &mut Library,
	network: &nibkeep_net::Network,
	(other, desk): (&nibkeep_net::Network, ([u8; 32], u16)),
) {
	let personal = laptop.personal_space();
	let replicas = laptop.replicas().expect("lists");
	let replica = replicas
		.iter()
		.find(|replica| replica.this)
		.expect("is listed")
		.id;
	let endpoint = nibkeep_governance::endpoint_text(&network.endpoint());
	let edit = Edit::Set(fields::ENDPOINT, vec![Value::Text(endpoint)]);
	let rng = &mut TestRng::new("callers restated endpoint");
	laptop
		.edit_entity(personal, replica, vec![edit], &today(), clock(), rng)
		.expect("states it");
	call(laptop, other, desk).expect("syncs");
}

/// The laptop calls the desk by each of `networks` at once: the first two syncs are answered,
/// and the third once they end. If `restates` by another network, its record says by then that
/// it calls from the third.
fn syncs_at_most_twice_at_once(
	devices: &Paired,
	networks: [&nibkeep_net::Network; 3],
	restates: Option<&nibkeep_net::Network>,
) {
	let mut laptop = devices.laptop.open().expect("opens");
	let desk_endpoint = devices.desk.open().expect("opens").endpoint();
	let port = free_port();
	let stop = AtomicBool::new(false);
	let told_here = Told::default();
	let stalled = AtomicUsize::new(0);
	let release = AtomicBool::new(false);
	std::thread::scope(|scope| {
		scope.spawn(|| hold(&devices.desk, port, &stop, &told_here));
		let _stops = Stops(&stop);
		wait_until("the holder starts", || told(&told_here, "started", ""));
		let syncs: Vec<_> = networks[..2]
			.iter()
			.map(|network| {
				let (stalled, release) = (&stalled, &release);
				let closed = &devices.laptop;
				scope.spawn(move || {
					let mut library = closed.open().expect("opens");
					let connection = network
						.connect_at(desk_endpoint, &at(port), Protocol::Sync, PATIENCE)
						.expect("connects");
					let mut stalling = Stalling {
						connection,
						sent: 0,
						stalled,
						release,
					};
					let synced = nibkeep_sync::initiate(
						&mut stalling,
						&mut Syncing::new(&mut library, &clock),
					);
					stalling.connection.close();
					synced
				})
			})
			.collect();
		wait_until("both syncs are under way", || {
			stalled.load(Ordering::SeqCst) == 2
		});
		let answered = || {
			let told = told_here.lock().expect("locks");
			told.iter().filter(|line| *line == "answered").count()
		};
		if let Some(other) = restates {
			state_endpoint(&mut laptop, networks[2], (other, (desk_endpoint, port)));
			// Until the desk has read it, the laptop is known by its key there.
			wait_until("the desk counts it with the other two", || {
				call(&mut laptop, networks[2], (desk_endpoint, port)).is_err()
			});
		}
		let started = Instant::now();
		let third = call(&mut laptop, networks[2], (desk_endpoint, port));
		assert!(
			matches!(third, Err(SyncError::Ended(Reason::Busy))),
			"{third:?}"
		);
		assert!(
			started.elapsed() < Duration::from_secs(5),
			"{:?}",
			started.elapsed()
		);
		let before = answered();
		release.store(true, Ordering::SeqCst);
		for sync in syncs {
			sync.join().expect("ran").expect("syncs");
		}
		// Once the holder has seen both end.
		wait_until("both syncs end", || answered() == before + 2);
		call(&mut laptop, networks[2], (desk_endpoint, port)).expect("syncs");
		stop.store(true, Ordering::SeqCst);
	});
}
