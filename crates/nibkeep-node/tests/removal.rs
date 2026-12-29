//! An everyday device removes the copies of files that it no longer keeps, only once other
//! disks whose copies together meet each file's policy have proven, right then, that they
//! hold theirs; a device that proved a copy holds it for 10 minutes, and two devices that
//! remove one file at once each hold it for the other ([technical design: the planner]).
//!
//! [technical design: the planner]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#99-the-planner

use crate::common;

use std::collections::BTreeSet;
use std::fs;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::common::devices::{ACCOUNTS_AGAIN, Devices, MARKS_STAND, blob_files, bytes};
use crate::common::holders::{Stops, caller};
use crate::common::replica_folder;
use nibkeep_base::{EntityId, Hash, SpaceId};
use nibkeep_crypto::Key;
use nibkeep_node::{
	Address, Addresses, Behind, DeviceRole, Kept, MoveHistory, MoveSecrets, Needs, NewProtection,
	PolicyEdit, Problem,
};
use nibkeep_testkit::TestRng;

/// A day, in milliseconds.
const DAY: u64 = 86_400_000;

/// How long a device holds a copy that it proved, in milliseconds: 10 minutes.
const HOLD_FOR: u64 = 600_000;

/// How often the holder of the sync role runs a pass of removals, in milliseconds: every
/// 5 minutes.
const PASSES_EVERY: u64 = 300_000;

/// A NAS that is an archive node, a desk and a laptop, each on a disk of its own, which all
/// hold an older and a newer file of 30,000 bytes that the NAS added, so that the others hold
/// them sealed alone, and know of each other's copies. The NAS has been an archive node for
/// 30 days as the desk and the laptop see it, so that its disk stands as one for their
/// removals. Returns the devices, the desk, the laptop, the older file with its content, and
/// the newer's content.
fn three(name: &str) -> (Devices, usize, usize, (EntityId, Hash), Hash) {
	let (mut devices, desk, laptop, older, newer) = three_just_marked(name);
	devices.marks_stand(&[desk, laptop]);
	(devices, desk, laptop, older, newer)
}

/// The devices of [`three`], whose removals have not yet found the NAS to be an archive
/// node.
fn three_just_marked(name: &str) -> (Devices, usize, usize, (EntityId, Hash), Hash) {
	let mut devices = Devices::new(name, true);
	let desk = devices.pair("desk", None);
	let laptop = devices.pair("laptop", None);
	devices.record_endpoints();
	let (file, older) = devices.add(0, "older.bin", &bytes(1, 90_000));
	let (_, newer) = devices.add(0, "newer.bin", &bytes(2, 90_000));
	devices.sync(laptop, 0);
	devices.sync(desk, 0);
	// Their accounts list what came, and travel through the NAS.
	devices.advance(ACCOUNTS_AGAIN);
	devices.sync(desk, 0);
	devices.sync(laptop, 0);
	devices.sync(desk, 0);
	for device in [0, desk, laptop] {
		assert!(devices.holds(device, &older));
		assert!(devices.holds(device, &newer));
	}
	(devices, desk, laptop, (file, older), newer)
}

/// Gives a device room for one of the files, the newer.
fn keeps_one(devices: &mut Devices, device: usize) {
	devices.mark(device, DeviceRole::Everyday, Some(105_000));
}

#[test]
fn a_device_removes_a_file_it_no_longer_keeps_once_other_disks_prove_theirs() {
	let (mut devices, desk, laptop, (_, older), newer) = three("removal, removes");
	keeps_one(&mut devices, laptop);
	let removed = devices.remove(laptop);
	assert_eq!(removed.copies, 1, "{removed:?}");
	assert!(removed.bytes > 90_000);
	assert_eq!(removed.waiting, 0);
	assert!(!devices.holds(laptop, &older));
	assert!(devices.holds(laptop, &newer));
	// The NAS, as Standard asks an archive node, and the desk keep theirs, and hold them for
	// 10 minutes, as they proved them.
	assert!(devices.holds(0, &older));
	assert!(devices.holds(desk, &older));
	assert_eq!(devices.held_for_others(0).len(), 1);
	assert_eq!(devices.held_for_others(desk).len(), 1);
	devices.advance(HOLD_FOR);
	assert!(devices.held_for_others(0).is_empty());
	// A sync does not bring it back, and a pass after finds nothing more to remove.
	devices.sync(laptop, 0);
	assert!(!devices.holds(laptop, &older));
	assert_eq!(devices.remove(laptop).copies, 0);
}

#[test]
fn a_device_that_waits_removes_nothing_before_its_wait_has_passed() {
	// The NAS's disk stands as an archive node's 30 days after the laptop first found it one,
	// 10 days before the laptop's own wait ends: from then on, the wait is all that keeps
	// the copy. (Copies' checks count for 8 weeks, so the test stays within them.)
	let (mut devices, _, laptop, (_, older), _) = three_just_marked("removal, waits");
	devices.plan_removals(laptop);
	devices.advance(10 * DAY);
	// The laptop was an archive node, which waits 30 days: no longer one, it still waits
	// that long before it lets a copy go on the other devices' proofs.
	devices.mark(laptop, DeviceRole::Archive, None);
	keeps_one(&mut devices, laptop);
	let removed = devices.remove(laptop);
	assert_eq!(removed.copies, 0, "{removed:?}");
	assert!(removed.waiting >= 1, "{removed:?}");
	assert!(devices.holds(laptop, &older));
	devices.advance(29 * DAY);
	assert_eq!(devices.remove(laptop).copies, 0);
	// Once 30 days have passed since it found that it no longer keeps the file, it goes.
	devices.advance(2 * DAY);
	devices.sync(laptop, 0);
	let removed = devices.remove(laptop);
	assert_eq!(removed.copies, 1, "{removed:?}");
	assert!(!devices.holds(laptop, &older));
}

#[test]
fn an_account_that_lists_a_copy_is_not_enough() {
	let (mut devices, desk, laptop, (_, older), _) = three("removal, accounts are claims");
	// The desk no longer keeps the older file, and loses its copy, while its account, as the
	// laptop has it, still lists it.
	keeps_one(&mut devices, desk);
	let folder = replica_folder(&devices.folders[desk]);
	for file in blob_files(&folder.join("blobs")) {
		fs::remove_file(file).expect("removes");
	}
	keeps_one(&mut devices, laptop);
	let removed = devices.remove(laptop);
	assert_eq!(removed.copies, 0);
	assert_eq!(removed.waiting, 1);
	assert!(devices.holds(laptop, &older));
	assert!(!devices.holds(desk, &older));
	// The NAS proved its copy, and holds it all the same.
	assert_eq!(devices.held_for_others(0).len(), 1);
}

#[test]
fn a_device_that_lost_a_copy_it_keeps_gets_it_back_from_the_remover_before_it_proves() {
	let (mut devices, desk, laptop, (_, older), _) = three("removal, repaired first");
	// The desk loses its copies, which it keeps: the remover's sync gives them back first,
	// checked, so the desk proves what it holds then, and keeps it.
	let folder = replica_folder(&devices.folders[desk]);
	for file in blob_files(&folder.join("blobs")) {
		fs::remove_file(file).expect("removes");
	}
	keeps_one(&mut devices, laptop);
	assert_eq!(devices.remove(laptop).copies, 1);
	assert!(!devices.holds(laptop, &older));
	assert!(devices.holds(desk, &older));
	assert!(devices.holds(0, &older));
}

#[test]
fn two_devices_that_remove_one_file_at_once_hold_it_for_each_other() {
	let (mut devices, desk, laptop, (_, older), _) = three("removal, at once");
	keeps_one(&mut devices, laptop);
	keeps_one(&mut devices, desk);
	let mut laptops = devices.plan_removals(laptop);
	let mut desks = devices.plan_removals(desk);
	devices.prove(laptop, &mut laptops);
	devices.prove(desk, &mut desks);
	// Each proved the other's copy, so holds its own: neither removes.
	assert_eq!(devices.remove_proven(laptop, &laptops).copies, 0);
	assert_eq!(devices.remove_proven(desk, &desks).copies, 0);
	assert!(devices.holds(laptop, &older));
	assert!(devices.holds(desk, &older));
	// Five minutes on, the passes run again: each holds the file for the other still, so
	// neither asks the other, which would hold it there anew, and the holds can end.
	devices.advance(PASSES_EVERY);
	assert_eq!(devices.remove(laptop).copies, 0);
	assert_eq!(devices.remove(desk).copies, 0);
	// Once the holds end, one removes first; the other then holds the file for it, and
	// after that finds its copy unproven.
	devices.advance(HOLD_FOR - PASSES_EVERY);
	assert_eq!(devices.remove(laptop).copies, 1);
	assert_eq!(devices.remove(desk).copies, 0);
	devices.advance(PASSES_EVERY);
	assert_eq!(devices.remove(desk).copies, 0);
	devices.advance(PASSES_EVERY);
	assert_eq!(devices.remove(desk).copies, 0);
	assert!(devices.holds(desk, &older));
	assert!(devices.holds(0, &older));
	assert!(!devices.holds(laptop, &older));
}

#[test]
fn a_file_whose_policy_needs_a_copy_away_from_home_stays_while_no_disk_away_holds_it() {
	let (mut devices, _, laptop, (file, older), _) = three("removal, away");
	let space = devices.personal();
	let critical = devices.libraries[laptop]
		.policies(space)
		.expect("lists")
		.into_iter()
		.find(|policy| policy.name.as_deref() == Some("Critical"))
		.expect("a Critical policy")
		.id;
	let at = devices.tick();
	devices.libraries[laptop]
		.set_policy(space, file, Some(critical), at, &mut devices.rng)
		.expect("sets");
	keeps_one(&mut devices, laptop);
	let removed = devices.remove(laptop);
	assert_eq!(removed.copies, 0);
	assert_eq!(removed.waiting, 1);
	assert!(devices.holds(laptop, &older));
}

/// A NAS that is an archive node, a desk, a laptop and a phone, each on a disk of its own,
/// which all hold an older file of 90,000 bytes, Critical, and a newer one, Standard, that
/// the NAS added, and know of each other's copies. Returns the devices, the desk, the laptop,
/// the phone, and the older file's content.
fn four_with_a_critical_file(name: &str) -> (Devices, usize, usize, usize, Hash) {
	let mut devices = Devices::new(name, true);
	let desk = devices.pair("desk", None);
	let laptop = devices.pair("laptop", None);
	let phone = devices.pair("phone", None);
	devices.record_endpoints();
	let (file, older) = devices.add(0, "older.bin", &bytes(15, 90_000));
	devices.add(0, "newer.bin", &bytes(16, 90_000));
	let space = devices.personal();
	let critical = devices.libraries[0]
		.find_policy(space, "Critical")
		.expect("Critical");
	let at = devices.tick();
	devices.libraries[0]
		.set_policy(space, file, Some(critical), at, &mut devices.rng)
		.expect("sets");
	for device in [desk, laptop, phone] {
		devices.sync(device, 0);
	}
	// Their accounts list what came, and travel through the NAS.
	devices.advance(ACCOUNTS_AGAIN);
	for _ in 0..2 {
		for device in [desk, laptop, phone] {
			devices.sync(device, 0);
		}
	}
	for device in [0, desk, laptop, phone] {
		assert!(devices.holds(device, &older), "device {device}");
	}
	(devices, desk, laptop, phone, older)
}

#[test]
fn a_device_that_says_it_is_an_archive_node_kept_away_stands_for_no_copy_before_30_days() {
	// A device that turned against its user can mark its own device, in the personal space
	// that its key writes, as an archive node kept away from home, and say so in its
	// accounts. Another device lets no copy go on its word before 30 days have passed since
	// it first found it so, and keeps its own copy meanwhile, as the honest devices keep
	// theirs; a person who looks at the devices sees the marks in that while. The phone here
	// claims both.
	let (mut devices, desk, laptop, phone, older) =
		four_with_a_critical_file("removal, claims to be away");
	// The NAS's disk stands as an archive node's 15 days before the phone's would, so that at
	// the end what the phone claims is all that waits: the archive node that Critical asks
	// for is there, the disk away is not.
	devices.plan_removals(laptop);
	devices.advance(15 * DAY);
	devices.mark_away(phone, DeviceRole::Archive);
	devices.advance(ACCOUNTS_AGAIN);
	devices.sync(phone, 0);
	devices.sync(laptop, 0);
	keeps_one(&mut devices, laptop);
	// Critical asks for three other disks, one away from home: the phone's is not one yet.
	let removed = devices.remove(laptop);
	assert_eq!(removed.copies, 0, "{removed:?}");
	assert_eq!(removed.waiting, 1, "{removed:?}");
	devices.advance(MARKS_STAND - DAY);
	let removed = devices.remove(laptop);
	assert_eq!(removed.copies, 0, "{removed:?}");
	for device in [0, desk, laptop, phone] {
		assert!(devices.holds(device, &older), "device {device}");
	}
	// Once the phone has said so for 30 days, its disk stands as kept away, and its proof,
	// with the NAS's and the desk's, lets the laptop's copy go. They keep theirs.
	devices.advance(DAY);
	let removed = devices.remove(laptop);
	assert_eq!(removed.copies, 1, "{removed:?}");
	assert!(!devices.holds(laptop, &older));
	for device in [0, desk, phone] {
		assert!(devices.holds(device, &older), "device {device}");
		assert_eq!(devices.held_for_others(device).len(), 1, "device {device}");
	}
}

#[test]
fn a_device_newly_marked_as_an_archive_node_stands_for_no_copy_before_30_days() {
	let (mut devices, _, laptop, (_, older), _) = three_just_marked("removal, new archive node");
	keeps_one(&mut devices, laptop);
	// Standard asks for a copy on an archive node: the NAS's disk is not one yet.
	let removed = devices.remove(laptop);
	assert_eq!(removed.copies, 0, "{removed:?}");
	assert_eq!(removed.waiting, 1, "{removed:?}");
	devices.advance(MARKS_STAND - DAY);
	assert_eq!(devices.remove(laptop).copies, 0);
	assert!(devices.holds(laptop, &older));
	devices.advance(DAY);
	assert_eq!(devices.remove(laptop).copies, 1);
	assert!(!devices.holds(laptop, &older));
}

#[test]
fn a_mark_that_lapses_starts_its_30_days_again() {
	let (mut devices, _, laptop, (_, older), _) = three_just_marked("removal, mark lapses");
	keeps_one(&mut devices, laptop);
	assert_eq!(devices.remove(laptop).copies, 0);
	// Twenty days on, the NAS is an everyday device for a while, then an archive node again.
	devices.advance(20 * DAY);
	for role in [DeviceRole::Everyday, DeviceRole::Archive] {
		devices.mark(0, role, None);
		devices.advance(ACCOUNTS_AGAIN);
		devices.sync(laptop, 0);
		devices.sync(laptop, 0);
		assert_eq!(devices.remove(laptop).copies, 0);
	}
	// Its disk stands as an archive node's 30 days after the laptop found it one again, not
	// after it first did.
	devices.advance(MARKS_STAND - DAY);
	assert_eq!(devices.remove(laptop).copies, 0);
	assert!(devices.holds(laptop, &older));
	devices.advance(DAY);
	assert_eq!(devices.remove(laptop).copies, 1);
	assert!(!devices.holds(laptop, &older));
}

/// Has `device` state `entries` as its addresses, and the laptop read them, through the NAS.
fn state_addresses(devices: &mut Devices, (device, laptop): (usize, usize), entries: &[String]) {
	let stated = Addresses {
		direct: entries
			.iter()
			.map(|entry| entry.parse::<Address>().expect("an address"))
			.collect(),
		relay: None,
	};
	let at = devices.tick();
	devices.libraries[device]
		.state_addresses(&stated, at, &mut devices.rng)
		.expect("states");
	if device != 0 {
		devices.sync(device, 0);
	}
	devices.sync(laptop, 0);
}

#[test]
fn a_device_not_found_on_the_network_proves_its_copies_at_its_addresses() {
	let (mut devices, desk, laptop, (_, older), _) = three("removal, at addresses");
	keeps_one(&mut devices, laptop);
	// The desk alone is found on the network: the NAS, whose copy Standard asks for, as an
	// archive node's, can prove none.
	let desk_found = BTreeSet::from([devices.libraries[desk].endpoint()]);
	let removed = devices.remove_finding(laptop, &desk_found);
	assert_eq!(removed.copies, 0, "{removed:?}");
	assert_eq!(removed.waiting, 1, "{removed:?}");
	assert!(devices.held_for_others(0).is_empty());
	// Once it states an address, the laptop reaches it there, and it proves its copy.
	state_addresses(
		&mut devices,
		(0, laptop),
		&["nas.example.org:53300".to_owned()],
	);
	let removed = devices.remove_finding(laptop, &desk_found);
	assert_eq!(removed.copies, 1, "{removed:?}");
	assert!(!devices.holds(laptop, &older));
	assert_eq!(devices.held_for_others(0).len(), 1);
	assert_eq!(devices.held_for_others(desk).len(), 1);
}

#[test]
fn a_pass_reaches_the_devices_that_prove_at_the_addresses_they_state() {
	let (mut devices, desk, laptop, (_, older), newer) = three("removal, reached at addresses");
	keeps_one(&mut devices, laptop);
	// The NAS and the desk state where they take connections; the laptop finds neither on
	// its network.
	let ports = [free_port(), free_port()];
	for (device, port) in [(0, ports[0]), (desk, ports[1])] {
		state_addresses(
			&mut devices,
			(device, laptop),
			&[format!("127.0.0.1:{port}")],
		);
	}
	let space = devices.personal();
	let at = devices.tick();
	let clock = move || at;
	let closed: Vec<nibkeep_node::Closed> = devices
		.libraries
		.drain(..)
		.map(nibkeep_node::Library::close)
		.collect();
	let stop = AtomicBool::new(false);
	std::thread::scope(|scope| {
		for (device, port) in [(0, ports[0]), (desk, ports[1])] {
			let (closed, stop, clock) = (&closed[device], &stop, &clock);
			scope.spawn(move || {
				run_holder(
					closed,
					(port, Vec::new()),
					nibkeep_node::Pace::DEFAULT,
					(stop, clock),
				);
			});
		}
		let _stops = Stops(&stop);
		let (mut library, network) = caller(&closed[laptop]);
		let records = library
			.sync_records(nibkeep_testkit::TestRng::new("the laptop's records"))
			.expect("opens");
		let mut rng = nibkeep_testkit::TestRng::new("the laptop's pass");
		let started = Instant::now();
		loop {
			let pass = nibkeep_node::remove_unkept(
				&mut library,
				&network,
				&records,
				(&BTreeSet::new(), &BTreeSet::new()),
				(&clock, &|| false),
				&mut rng,
			)
			.expect("runs a pass");
			if pass.removed.copies == 1 {
				// Both were reached at their addresses, and proved their copies there.
				assert_eq!(pass.synced.len(), 2, "{pass:?}");
				assert!(
					pass.synced.iter().all(|with| with.synced.is_ok()),
					"{pass:?}"
				);
				break;
			}
			assert!(
				started.elapsed() < Duration::from_secs(60),
				"not removed in time: {pass:?}"
			);
			std::thread::sleep(Duration::from_millis(200));
		}
		let holds = |content: &Hash| {
			library
				.file_content(space, content, u64::MAX)
				.expect("reads")
				.is_some()
		};
		assert!(!holds(&older));
		assert!(holds(&newer));
		stop.store(true, Ordering::SeqCst);
	});
}

#[test]
fn nothing_is_removed_while_no_device_is_an_archive_node() {
	let mut devices = Devices::new("removal, no archive node", false);
	let laptop = devices.pair("laptop", Some(105_000));
	devices.record_endpoints();
	let (_, older) = devices.add(laptop, "older.bin", &bytes(3, 90_000));
	devices.add(laptop, "newer.bin", &bytes(4, 90_000));
	devices.sync(laptop, 0);
	let removed = devices.remove(laptop);
	assert_eq!(removed, nibkeep_node::Removed::default());
	assert!(devices.holds(laptop, &older));
}

/// Holds the role of `closed` until `stop` is set, on `port`, with the other replicas at
/// `others`, checking and removing at the pace `check`, with the wall clock `now`.
fn run_holder(
	closed: &nibkeep_node::Closed,
	(port, others): (u16, Vec<([u8; 32], u16)>),
	check: nibkeep_node::Pace,
	(stop, now): (&AtomicBool, &(dyn Fn() -> u64 + Sync)),
) {
	let role = nibkeep_node::Role::take(closed)
		.expect("takes")
		.expect("free");
	let holding = nibkeep_node::Holding {
		program: "test",
		network: nibkeep_node::NetworkOptions {
			discovery: false,
			port: Some(port),
			accept: true,
			direct: true,
		},
		known: others
			.into_iter()
			.map(|(endpoint, port)| {
				(
					endpoint,
					vec![SocketAddr::from((Ipv4Addr::LOCALHOST, port))],
				)
			})
			.collect(),
		quiet: Duration::from_millis(200),
		appear_wait: Duration::from_millis(200),
		check,
		git: None,
		thumbnailer: None,
		stop,
		now,
	};
	nibkeep_node::hold(
		closed,
		role,
		&holding,
		&|| nibkeep_testkit::TestRng::new("a holder's thread"),
		&mut |_| {},
	)
	.expect("holds");
}

/// A UDP port that is free now, on this computer.
fn free_port() -> u16 {
	UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
		.and_then(|socket| socket.local_addr())
		.expect("binds")
		.port()
}

#[test]
fn the_holder_of_the_sync_role_removes_over_the_network() {
	let (mut devices, _, laptop, (_, older), newer) = three("removal, holder");
	keeps_one(&mut devices, laptop);
	let space = devices.personal();
	let at = devices.tick();
	let clock = move || at;
	let endpoints: Vec<[u8; 32]> = devices
		.libraries
		.iter()
		.map(nibkeep_node::Library::endpoint)
		.collect();
	let closed: Vec<nibkeep_node::Closed> = devices
		.libraries
		.drain(..)
		.map(nibkeep_node::Library::close)
		.collect();
	let ports: Vec<u16> = closed.iter().map(|_| free_port()).collect();
	let others = |device: usize| -> Vec<([u8; 32], u16)> {
		(0..closed.len())
			.filter(|other| *other != device)
			.map(|other| (endpoints[other], ports[other]))
			.collect()
	};
	// The laptop removes at once; the others only answer.
	let quick = nibkeep_node::Pace {
		wait: Duration::ZERO,
		rest: 0,
		run_for: Duration::from_secs(10),
	};
	let holds = |device: usize, content: &Hash| {
		closed[device]
			.open()
			.expect("opens")
			.file_content(space, content, u64::MAX)
			.expect("reads")
			.is_some()
	};
	let stop = AtomicBool::new(false);
	std::thread::scope(|scope| {
		for device in 0..closed.len() {
			let pace = if device == laptop {
				quick
			} else {
				nibkeep_node::Pace::DEFAULT
			};
			let (closed, port, others) = (&closed[device], ports[device], others(device));
			let (stop, clock) = (&stop, &clock);
			scope.spawn(move || run_holder(closed, (port, others), pace, (stop, clock)));
		}
		let started = Instant::now();
		while holds(laptop, &older) {
			assert!(
				started.elapsed() < Duration::from_secs(60),
				"not removed in time"
			);
			std::thread::sleep(Duration::from_millis(100));
		}
		stop.store(true, Ordering::SeqCst);
	});
	assert!(holds(laptop, &newer));
	assert!(holds(0, &older));
	assert!(holds(1, &older));
}

#[test]
fn a_damaged_copy_of_a_file_no_longer_kept_comes_again_and_then_goes() {
	let (mut devices, _, laptop, (_, older), newer) = three("removal, damaged first");
	keeps_one(&mut devices, laptop);
	// The laptop's copies are damaged; a check moves them aside.
	let folder = replica_folder(&devices.folders[laptop]);
	for file in blob_files(&folder.join("blobs")) {
		let mut data = fs::read(&file).expect("reads");
		data[100] ^= 1;
		fs::write(&file, data).expect("writes");
	}
	let at = devices.tick();
	devices.libraries[laptop].verify(at).expect("verifies");
	assert!(!devices.holds(laptop, &older));
	// A sync brings back even the one it no longer keeps, so that the damaged copy goes.
	devices.sync(laptop, 0);
	assert!(devices.holds(laptop, &older));
	assert!(devices.holds(laptop, &newer));
	assert_eq!(
		blob_files(&folder.join("damaged")),
		Vec::<std::path::PathBuf>::new()
	);
	// Then it goes the planner's way.
	assert_eq!(devices.remove(laptop).copies, 1);
	assert!(!devices.holds(laptop, &older));
}

#[test]
fn every_device_settles_on_the_smaller_of_two_sealed_copies_of_a_content() {
	// No archive node: every device keeps every file, and still lets a twin go.
	let mut devices = Devices::new("removal, twins", false);
	let laptop = devices.pair("laptop", None);
	let desk = devices.pair("desk", None);
	devices.record_endpoints();
	// Both add the same content before they sync: two sealed copies of it.
	devices.add(laptop, "same.txt", &bytes(7, 73_000));
	devices.add(desk, "same again.txt", &bytes(7, 73_000));
	let blobs = |devices: &Devices, device: usize| -> Vec<std::ffi::OsString> {
		blob_files(&replica_folder(&devices.folders[device]).join("blobs"))
			.into_iter()
			.filter_map(|file| file.file_name().map(std::ffi::OsStr::to_owned))
			.collect()
	};
	let (laptops, desks) = (blobs(&devices, laptop), blobs(&devices, desk));
	assert_eq!(laptops.len(), 1);
	assert_ne!(laptops, desks);
	let smaller = laptops.clone().min(desks);
	for _ in 0..2 {
		devices.sync(laptop, 0);
		devices.sync(desk, 0);
	}
	for device in [0, laptop, desk] {
		devices.remove(device);
	}
	for device in [0, laptop, desk] {
		assert_eq!(blobs(&devices, device), smaller, "device {device}");
	}
	// The twin does not come back.
	devices.sync(laptop, 0);
	devices.sync(desk, 0);
	for device in [0, laptop, desk] {
		assert_eq!(blobs(&devices, device), smaller, "device {device}");
	}
}

/// A sealed blob of `content` under a key of its own, whose sealed hash is smaller than
/// `than`, as whoever seals can seal again until it is.
fn sealed_smaller(content: &[u8], than: &Hash, rng: &mut TestRng) -> (Hash, Vec<u8>, Key) {
	loop {
		let (key, mut bytes) = (rng.key(), Vec::new());
		let sealed = nibkeep_crypto::seal_blob(&key, content, &mut bytes, rng)
			.expect("seals")
			.sealed;
		if sealed < *than {
			return (sealed, bytes, key);
		}
	}
}

/// Adds files of 3,000 bytes on `device` until one's sealed hash is on the side of `other`
/// that `smaller` says; returns its content and its sealed hash.
fn add_beside(
	devices: &mut Devices,
	device: usize,
	(other, smaller): (Hash, bool),
) -> (Hash, Hash) {
	for seed in 100.. {
		let before = devices.sealed(device);
		let (_, content) = devices.add(device, &format!("{seed}.bin"), &bytes(seed, 3_000));
		let sealed = *devices
			.sealed(device)
			.difference(&before)
			.next()
			.expect("one more");
		if (sealed < other) == smaller {
			return (content, sealed);
		}
	}
	unreachable!("a sealed hash falls on either side soon");
}

#[test]
fn garbage_that_a_key_claims_to_be_a_photo_takes_no_good_copy() {
	// No archive node: every device keeps every file.
	let mut devices = Devices::new("removal, garbage", false);
	let laptop = devices.pair("laptop", None);
	let desk = devices.pair("desk", None);
	devices.record_endpoints();
	let (_, photo) = devices.add(laptop, "photo.jpg", &bytes(7, 3_000));
	let good = *devices.sealed(laptop).first().expect("the photo");
	for _ in 0..2 {
		devices.sync(laptop, 0);
		devices.sync(desk, 0);
	}
	// The desk turns against its person: it seals garbage until the sealed hash is smaller
	// than the photo's, and wraps its key as one of the photo.
	let personal = devices.personal();
	let (garbage, sealed, key) = sealed_smaller(b"garbage", &good, &mut devices.rng);
	devices.while_closed(desk, |folder, unlocker, rng| {
		common::plant_blob_key(
			folder,
			unlocker,
			personal,
			(garbage, Some(&sealed)),
			(photo, key),
			rng,
		);
	});
	for device in [desk, laptop] {
		devices.advance(ACCOUNTS_AGAIN);
		devices.sync(device, 0);
	}
	for device in [0, laptop] {
		assert!(
			devices.sealed(device).contains(&garbage),
			"it came to device {device}"
		);
	}
	for device in [0, laptop] {
		devices.remove(device);
		assert!(
			devices.sealed(device).contains(&good),
			"the photo's only good copy on device {device} went"
		);
		assert!(devices.holds(device, &photo));
	}
	// The garbage counts as no copy of the photo from then on, though the desk offers it
	// again, and a device that lacks the photo gets the good copy.
	devices.advance(ACCOUNTS_AGAIN);
	devices.sync(desk, 0);
	devices.sync(laptop, 0);
	for device in [0, laptop] {
		assert_eq!(devices.remove(device).copies, 0);
		assert!(devices.holds(device, &photo));
		// Its key is not taken again, so no pass reads it again.
		let at = devices.tick();
		let report = devices.libraries[device].verify(at).expect("verifies");
		assert_eq!(
			report.spaces[0].problems,
			[Problem::KeylessBlob(garbage)],
			"device {device}"
		);
	}
	let phone = devices.pair("phone", None);
	devices.sync(phone, 0);
	assert!(devices.holds(phone, &photo));
}

#[test]
fn a_check_by_hand_drops_the_key_of_garbage_and_a_sync_brings_the_photo() {
	let mut devices = Devices::new("removal, garbage alone", false);
	let desk = devices.pair("desk", None);
	let (_, photo) = devices.add(desk, "photo.jpg", &bytes(7, 3_000));
	let good = *devices.sealed(desk).first().expect("the photo");
	let personal = devices.personal();
	let (garbage, sealed, key) = sealed_smaller(b"garbage", &good, &mut devices.rng);
	devices.while_closed(desk, |folder, unlocker, rng| {
		common::plant_blob_key(
			folder,
			unlocker,
			personal,
			(garbage, Some(&sealed)),
			(photo, key),
			rng,
		);
	});
	// Of two copies of one content, the NAS asks only for the one with the smaller hash.
	devices.record_endpoints();
	assert_eq!(devices.sealed(0), [garbage].into());
	assert!(!devices.holds(0, &photo));
	let at = devices.tick();
	let report = devices.libraries[0].verify(at).expect("verifies");
	assert_eq!(report.spaces[0].problems, [Problem::WrongBlobKey(photo)]);
	// Another program syncs, which knows nothing of the check, and is offered the key again.
	devices.open_as_another_program(0);
	devices.sync(desk, 0);
	assert!(devices.holds(0, &photo));
}

#[test]
fn a_pass_told_to_stop_reads_no_copies_and_leaves_them_to_the_next() {
	let mut devices = Devices::new("removal, twins stopped", false);
	let laptop = devices.pair("laptop", None);
	devices.record_endpoints();
	devices.add(0, "same.txt", &bytes(7, 3_000));
	devices.add(laptop, "same again.txt", &bytes(7, 3_000));
	for _ in 0..2 {
		devices.sync(laptop, 0);
	}
	// Whichever of the two holds the copy with the larger sealed hash was sent the smaller.
	let both = [0, laptop]
		.into_iter()
		.find(|device| devices.sealed(*device).len() == 2)
		.expect("one holds both");
	let removals = devices.plan_removals(both);
	let at = devices.tick();
	let records = devices.libraries[both]
		.sync_records(TestRng::new("records of a pass told to stop"))
		.expect("opens");
	let removed = devices.libraries[both]
		.remove_proven(&removals, &records, (at, &|| true), &mut devices.rng)
		.expect("removes");
	assert_eq!((removed.copies, removed.waiting), (0, 1), "{removed:?}");
	assert!(removed.more);
	assert_eq!(devices.sealed(both).len(), 2);
	assert_eq!(devices.remove(both).copies, 1);
	assert_eq!(devices.sealed(both).len(), 1);
}

#[test]
fn a_damaged_copy_takes_no_intact_one() {
	let mut devices = Devices::new("removal, damaged twin", false);
	let laptop = devices.pair("laptop", None);
	devices.record_endpoints();
	let (_, content) = devices.add(0, "same.txt", &bytes(7, 3_000));
	devices.add(laptop, "same again.txt", &bytes(7, 3_000));
	for _ in 0..2 {
		devices.sync(laptop, 0);
	}
	let both = [0, laptop]
		.into_iter()
		.find(|device| devices.sealed(*device).len() == 2)
		.expect("one holds both");
	let sealed = devices.sealed(both);
	let (smaller, larger) = (*sealed.first().expect("one"), *sealed.last().expect("two"));
	devices.damage(both, &smaller);
	// It is moved aside, and the larger stays until a sync brought it again.
	let removed = devices.remove(both);
	assert_eq!((removed.copies, removed.waiting), (0, 1), "{removed:?}");
	assert_eq!(devices.sealed(both), [larger].into());
	assert!(devices.holds(both, &content));
	devices.sync(laptop, 0);
	assert_eq!(devices.sealed(both), sealed);
	assert_eq!(devices.remove(both).copies, 1);
	assert_eq!(devices.sealed(both), [smaller].into());
	assert!(devices.holds(both, &content));
}

/// A NAS with a photo, and a laptop with a document whose sealed hash is smaller than the
/// photo's, or larger, as `smaller` says. An infected device sent the NAS the document's
/// sealed blob with a key of its making, which calls it the photo. Returns the devices, the
/// laptop, and the content and the sealed hash of the photo and of the document.
fn document_called_a_photo(
	name: &str,
	smaller: bool,
) -> (Devices, usize, (Hash, Hash), (Hash, Hash)) {
	let mut devices = Devices::new(name, false);
	let laptop = devices.pair("laptop", None);
	devices.record_endpoints();
	let (_, photo) = devices.add(0, "photo.jpg", &bytes(7, 3_000));
	let photos = *devices.sealed(0).first().expect("the photo");
	let (document, documents) = add_beside(&mut devices, laptop, (photos, smaller));
	let sealed = devices.sealed_bytes(laptop, &documents);
	let personal = devices.personal();
	let key = devices.rng.key();
	devices.while_closed(0, |folder, unlocker, rng| {
		common::plant_blob_key(
			folder,
			unlocker,
			personal,
			(documents, Some(&sealed)),
			(photo, key),
			rng,
		);
	});
	(devices, laptop, (photo, photos), (document, documents))
}

#[test]
fn a_forged_key_of_a_good_copy_takes_neither_it_nor_another() {
	for smaller in [true, false] {
		let (mut devices, laptop, (photo, photos), (document, documents)) =
			document_called_a_photo(&format!("removal, forged key {smaller}"), smaller);
		// The laptop brings the document's own key, beside the forged one.
		devices.sync(laptop, 0);
		for _ in 0..2 {
			assert_eq!(devices.remove(0).copies, 0);
			let sealed = devices.sealed(0);
			assert!(sealed.contains(&photos), "the photo went");
			assert!(sealed.contains(&documents), "the document went");
		}
		// The forged key is gone, so the document opens with its own.
		assert!(devices.holds(0, &photo));
		assert!(devices.holds(0, &document));
	}
}

#[test]
fn a_good_copy_whose_only_key_here_is_forged_waits_for_its_own() {
	for smaller in [true, false] {
		let (mut devices, laptop, (photo, photos), (document, documents)) =
			document_called_a_photo(&format!("removal, forged key alone {smaller}"), smaller);
		// The laptop let its own copy go, as the NAS proved those bytes.
		devices.lose(laptop, &documents);
		devices.remove(0);
		assert!(devices.sealed(0).contains(&photos), "the photo went");
		assert!(devices.holds(0, &photo));
		// The document's last copy is there still, and opens once its own key comes.
		devices.sync(laptop, 0);
		assert!(devices.holds(0, &document));
		devices.advance(ACCOUNTS_AGAIN);
		devices.sync(laptop, 0);
		assert!(devices.sealed(laptop).contains(&documents));
	}
}

/// A NAS and a laptop that holds the secrets, and a space of the user's own besides the
/// personal one, "Archive", into which the laptop moves a secret file it adds, which no
/// origin holds; the move asks for a purge of what it leaves behind. Returns the devices, the
/// laptop, the archive, and the file in each space.
fn moved_secret_file(name: &str) -> (Devices, usize, SpaceId, (EntityId, EntityId)) {
	// No archive node: Standard asks for two copies, and no archive node's yet.
	let mut devices = Devices::new(name, false);
	let laptop = devices.pair("laptop", None);
	devices.record_endpoints();
	let personal = devices.personal();
	let at = devices.tick();
	devices.libraries[laptop]
		.set_up_secrets(
			&NewProtection::Passphrase(
				"tr0ub4dor",
				nibkeep_node::PassphraseParams::new(64, 1, 1).expect("valid"),
			),
			at,
			&mut devices.rng,
		)
		.expect("sets up");
	let at = devices.tick();
	let archive = devices.libraries[laptop]
		.create_space("Archive", at, &mut devices.rng)
		.expect("makes the space");
	let at = devices.tick();
	let added = devices.libraries[laptop]
		.add_secret_file(
			personal,
			"passport.pdf",
			bytes(5, 80_000).as_slice(),
			&[],
			at,
			&mut devices.rng,
		)
		.expect("adds");
	devices.sync(laptop, 0);
	devices.sync(laptop, 0);
	let at = devices.tick();
	let moved = devices.libraries[laptop]
		.move_entity(
			personal,
			added.file,
			archive,
			MoveHistory::Bring,
			Behind::Purge,
			MoveSecrets::Bring,
			at,
			&mut devices.rng,
		)
		.expect("moves");
	devices.sync(laptop, 0);
	devices.sync(laptop, 0);
	(devices, laptop, archive, (added.file, moved))
}

/// Whether the laptop opens a secret file of a space.
fn opens(devices: &Devices, laptop: usize, (space, file): (SpaceId, EntityId)) -> bool {
	devices.libraries[laptop]
		.open_secret_file(space, file)
		.is_ok_and(|mut reader| {
			let mut bytes = Vec::new();
			std::io::Read::read_to_end(&mut reader, &mut bytes).is_ok() && !bytes.is_empty()
		})
}

#[test]
fn what_a_move_leaves_behind_is_purged_once_its_copies_where_it_went_are_proven() {
	let (mut devices, laptop, archive, (left, moved)) = moved_secret_file("removal, moves");
	let personal = devices.personal();
	// The NAS holds the new entity, but the purge waits for its copy there to be proven, so
	// what was left behind is still there.
	assert!(opens(&devices, laptop, (personal, left)));
	assert!(opens(&devices, laptop, (archive, moved)));
	devices.advance(ACCOUNTS_AGAIN);
	devices.sync(laptop, 0);
	let removed = devices.remove(laptop);
	assert_eq!(removed.moves, 1, "{removed:?}");
	assert!(!opens(&devices, laptop, (personal, left)));
	assert!(opens(&devices, laptop, (archive, moved)));
	assert_eq!(devices.remove(laptop).moves, 0);
}

#[test]
fn what_a_move_leaves_behind_stays_while_too_few_copies_where_it_went_are_proven() {
	let (mut devices, laptop, archive, (left, moved)) =
		moved_secret_file("removal, moves unproven");
	let personal = devices.personal();
	// The NAS's copies are damaged, every byte, as its account still lists them intact: it
	// holds them, so asks for none, and proves none.
	let folder = replica_folder(&devices.folders[0]);
	for file in blob_files(&folder.join("blobs")) {
		let data: Vec<u8> = fs::read(&file)
			.expect("reads")
			.iter()
			.map(|byte| byte ^ 0x5a)
			.collect();
		fs::write(&file, data).expect("writes");
	}
	devices.advance(ACCOUNTS_AGAIN);
	assert_eq!(devices.remove(laptop).moves, 0);
	assert!(opens(&devices, laptop, (personal, left)));
	assert!(opens(&devices, laptop, (archive, moved)));
}

/// A NAS that is an archive node and a laptop, which both hold an older and a newer file of the
/// NAS, whose policy asks for two copies, and of which the laptop has room for the newer alone.
/// Returns the devices, the laptop, and the older file with its content.
fn two_that_hold_a_file(name: &str) -> (Devices, usize, (EntityId, Hash)) {
	let mut devices = Devices::new(name, true);
	let laptop = devices.pair("laptop", None);
	devices.record_endpoints();
	let older = devices.add(0, "older.bin", &bytes(1, 90_000));
	devices.add(0, "newer.bin", &bytes(2, 90_000));
	devices.sync(laptop, 0);
	devices.advance(ACCOUNTS_AGAIN);
	devices.sync(laptop, 0);
	devices.marks_stand(&[laptop]);
	keeps_one(&mut devices, laptop);
	devices.sync(laptop, 0);
	(devices, laptop, older)
}

/// Has the NAS ask of every policy one copy, and as many of archive nodes as `archived`.
fn ask_for_one_copy(devices: &mut Devices, archived: u32) {
	let space = devices.personal();
	let policies = devices.libraries[0].policies(space).expect("lists");
	for policy in policies {
		let at = devices.tick();
		let edit = PolicyEdit {
			copies: Some(1),
			away: Some(0),
			archived: Some(archived),
			..PolicyEdit::default()
		};
		devices.libraries[0]
			.edit_policy(space, policy.id, &edit, at, &mut devices.rng)
			.expect("edits");
	}
}

/// Asserts that the laptop, which has just learned that a file needs fewer copies, removes its
/// own only once it has known that for 30 days.
fn goes_after_30_days(devices: &mut Devices, laptop: usize, content: &Hash) {
	devices.check_copies(0);
	devices.advance(ACCOUNTS_AGAIN);
	for wait in [0, DAY, MARKS_STAND - 2 * DAY] {
		devices.advance(wait);
		devices.sync(laptop, 0);
		let removed = devices.remove(laptop);
		assert_eq!(
			(removed.copies, removed.waiting),
			(0, 1),
			"{wait}: {removed:?}"
		);
		assert!(devices.holds(laptop, content), "{wait}");
	}
	devices.advance(2 * DAY);
	devices.sync(laptop, 0);
	let removed = devices.remove(laptop);
	assert_eq!(removed.copies, 1, "{removed:?}");
	assert!(!devices.holds(laptop, content));
}

#[test]
fn a_policy_that_another_device_lowers_lets_no_copy_go_before_30_days() {
	let (mut devices, laptop, (_, older)) = two_that_hold_a_file("removal, a lowered policy");
	// It waits for a second copy elsewhere, however long that takes.
	assert_eq!(devices.remove(laptop).copies, 0);
	devices.advance(2 * MARKS_STAND);
	devices.sync(laptop, 0);
	assert_eq!(devices.remove(laptop).copies, 0);
	ask_for_one_copy(&mut devices, 1);
	devices.sync(laptop, 0);
	goes_after_30_days(&mut devices, laptop, &older);
}

#[test]
fn a_policy_lowered_before_a_device_first_looks_lets_no_copy_go_either() {
	let (mut devices, laptop, (_, older)) = two_that_hold_a_file("removal, lowered before");
	ask_for_one_copy(&mut devices, 1);
	devices.sync(laptop, 0);
	goes_after_30_days(&mut devices, laptop, &older);
}

#[test]
fn a_policy_lowered_twice_starts_its_30_days_again() {
	let (mut devices, laptop, (_, older)) = two_that_hold_a_file("removal, lowered twice");
	ask_for_one_copy(&mut devices, 1);
	devices.sync(laptop, 0);
	assert_eq!(devices.remove(laptop).copies, 0);
	devices.advance(MARKS_STAND - DAY);
	ask_for_one_copy(&mut devices, 0);
	devices.sync(laptop, 0);
	goes_after_30_days(&mut devices, laptop, &older);
}

#[test]
fn a_file_given_a_weaker_policy_elsewhere_keeps_its_copies_for_30_days() {
	let (mut devices, laptop, (file, older)) = two_that_hold_a_file("removal, a weaker policy");
	let space = devices.personal();
	assert_eq!(devices.remove(laptop).copies, 0);
	// Another policy, made for it, as a rule that speaks of it would do.
	let at = devices.tick();
	let needs = Needs {
		copies: 1,
		away: 0,
		archived: 0,
		kept: Kept::Store,
	};
	let weak = devices.libraries[0]
		.add_policy(space, "Weak", needs, at, &mut devices.rng)
		.expect("makes a policy");
	devices.libraries[0]
		.set_policy(space, file, Some(weak), at + 1, &mut devices.rng)
		.expect("sets");
	devices.sync(laptop, 0);
	goes_after_30_days(&mut devices, laptop, &older);
}

/// A NAS that is an archive node, a desk and a laptop, which all hold sealed a film that the
/// laptop added, whose original stays where it was found on the laptop, and whose policy then
/// turns to Replaceable: one copy, kept in place. Returns the devices, the desk, the laptop,
/// and the film's original.
fn film_kept_in_place(name: &str) -> (Devices, usize, usize, std::path::PathBuf) {
	let mut devices = Devices::new(name, true);
	let desk = devices.pair("desk", None);
	let laptop = devices.pair("laptop", None);
	devices.record_endpoints();
	let (file, _) = devices.add(laptop, "film.mkv", &bytes(9, 100_000));
	devices.sync(laptop, 0);
	devices.sync(desk, 0);
	let space = devices.personal();
	let replaceable = devices.libraries[laptop]
		.policies(space)
		.expect("lists")
		.into_iter()
		.find(|policy| policy.name.as_deref() == Some("Replaceable"))
		.expect("a Replaceable policy")
		.id;
	let at = devices.tick();
	devices.libraries[laptop]
		.set_policy(space, file, Some(replaceable), at, &mut devices.rng)
		.expect("sets");
	devices.advance(ACCOUNTS_AGAIN);
	for _ in 0..2 {
		devices.sync(laptop, 0);
		devices.sync(desk, 0);
	}
	let original = devices.original(laptop, "film.mkv");
	assert!(original.is_file());
	(devices, desk, laptop, original)
}

/// Has every device try a pass, which removes nothing yet, as each just learned that the film
/// needs less, and wait 30 days, as the NAS, an archive node, does for any copy; then the others
/// sync with the NAS again.
fn nas_waits_out(devices: &mut Devices, desk: usize, laptop: usize) {
	let early = devices.remove(0);
	assert_eq!(early.copies, 0, "{early:?}");
	assert!(early.waiting >= 1, "{early:?}");
	for device in [desk, laptop] {
		assert_eq!(devices.remove(device).copies, 0, "device {device}");
	}
	devices.advance(30 * DAY);
	devices.sync(laptop, 0);
	devices.sync(desk, 0);
}

/// How many sealed blobs a device holds.
fn sealed_here(devices: &Devices, device: usize) -> usize {
	blob_files(&replica_folder(&devices.folders[device]).join("blobs")).len()
}

#[test]
fn a_file_whose_policy_turns_to_in_place_leaves_the_store_once_its_original_is_proven() {
	let (mut devices, desk, laptop, original) = film_kept_in_place("removal, leaves the store");
	for device in [0, desk, laptop] {
		assert_eq!(sealed_here(&devices, device), 1, "device {device}");
	}
	// Nothing leaves the store on another device's proof before each has waited.
	nas_waits_out(&mut devices, desk, laptop);
	// The NAS and the desk let theirs go once the laptop proves its original; the laptop on
	// its own original, unchanged. Each pass asks every disk that may prove, which then
	// holds its copy for a while, so the passes are apart.
	for device in [0, desk, laptop] {
		let removed = devices.remove(device);
		assert_eq!(removed.copies, 1, "device {device}: {removed:?}");
		devices.advance(HOLD_FOR);
	}
	for device in [0, desk, laptop] {
		assert_eq!(sealed_here(&devices, device), 0, "device {device}");
	}
	// A sync brings none back, and the original is there as it was.
	devices.sync(laptop, 0);
	devices.sync(desk, 0);
	for device in [0, desk, laptop] {
		assert_eq!(sealed_here(&devices, device), 0, "device {device}");
	}
	assert_eq!(fs::read(&original).expect("reads"), bytes(9, 100_000));
}

#[test]
fn the_last_sealed_copy_of_a_file_kept_in_place_stays_while_its_original_is_changed() {
	let (mut devices, desk, laptop, original) = film_kept_in_place("removal, original changed");
	// The NAS, which waits, has found that it no longer keeps the film, a wait ago.
	nas_waits_out(&mut devices, desk, laptop);
	// The original is edited: the laptop no longer holds the content there, and proves
	// nothing, as its account, which the others have, still says it does.
	fs::write(&original, bytes(10, 101_000)).expect("writes");
	// The NAS lets its copy go on the desk's, which proves; the desk's is then the last,
	// which neither the laptop's original nor the NAS's copy, gone, stands for.
	assert_eq!(devices.remove(0).copies, 1);
	devices.advance(HOLD_FOR);
	assert_eq!(devices.remove(desk).copies, 0);
	assert_eq!(sealed_here(&devices, desk), 1);
}

/// How many origins a space holds that are neither deleted nor moved, as a device lists them:
/// records of where files were found.
fn origins_in(devices: &Devices, device: usize, space: SpaceId) -> usize {
	devices.libraries[device]
		.entities(space, Some(&nibkeep_std::ORIGIN))
		.expect("lists")
		.into_iter()
		.filter(|listed| {
			devices.libraries[device]
				.moved_into(space, listed.id)
				.expect("reads")
				.is_none()
		})
		.count()
}

#[test]
fn a_moved_file_takes_its_original_along_and_its_content_leaves_the_old_space() {
	let mut devices = Devices::new("removal, origin moves", false);
	let laptop = devices.pair("laptop", None);
	devices.record_endpoints();
	let personal = devices.personal();
	let at = devices.tick();
	let archive = devices.libraries[laptop]
		.create_space("Archive", at, &mut devices.rng)
		.expect("makes the space");
	// The laptop adds a letter: its original stays where it was found there.
	let (file, content) = devices.add(laptop, "letter.pdf", &bytes(11, 80_000));
	for _ in 0..2 {
		devices.sync(laptop, 0);
	}
	assert_eq!(origins_in(&devices, laptop, personal), 1);
	let at = devices.tick();
	let moved = devices.libraries[laptop]
		.move_entity(
			personal,
			file,
			archive,
			MoveHistory::Bring,
			Behind::Purge,
			MoveSecrets::Leave,
			at,
			&mut devices.rng,
		)
		.expect("moves");
	// The laptop holds the new space, so its original is told of there, and nowhere else.
	assert_eq!(origins_in(&devices, laptop, archive), 1);
	assert_eq!(origins_in(&devices, laptop, personal), 0);
	devices.sync(laptop, 0);
	devices.advance(ACCOUNTS_AGAIN);
	devices.sync(laptop, 0);
	devices.sync(laptop, 0);
	let removed = devices.remove(laptop);
	assert!(removed.moves >= 1, "{removed:?}");
	devices.sync(laptop, 0);
	// The old space no longer reads the content, nothing there holding it; the new one does.
	let nas_reads = |devices: &Devices, space| {
		devices.libraries[0]
			.file_content(space, &content, u64::MAX)
			.expect("reads")
			.is_some()
	};
	assert!(!nas_reads(&devices, personal));
	assert!(nas_reads(&devices, archive));
	assert_eq!(origins_in(&devices, laptop, archive), 1);
	assert_eq!(origins_in(&devices, 0, archive), 1);
	assert!(
		devices.libraries[laptop]
			.moved_into(personal, file)
			.expect("reads")
			.is_some_and(|(space, entity)| space == archive && entity == moved)
	);
}

#[test]
fn an_original_on_another_device_stays_out_of_the_new_space_and_is_purged() {
	let mut devices = Devices::new("removal, origin stays out", false);
	let laptop = devices.pair("laptop", None);
	devices.record_endpoints();
	let personal = devices.personal();
	let at = devices.tick();
	let archive = devices.libraries[laptop]
		.create_space("Archive", at, &mut devices.rng)
		.expect("makes the space");
	// The laptop adds a letter, whose origin then says it was found on another member's
	// device, which no replica of the user's is on.
	let (file, content) = devices.add(laptop, "letter.pdf", &bytes(12, 80_000));
	let origin = devices.libraries[laptop]
		.entities(personal, Some(&nibkeep_std::ORIGIN))
		.expect("lists")
		.first()
		.expect("an origin")
		.id;
	let at = devices.tick();
	devices.libraries[laptop]
		.edit_entity(
			personal,
			origin,
			vec![nibkeep_node::Edit::Set(
				nibkeep_std::FOUND_ON,
				vec![nibkeep_model::Value::Reference(EntityId::from_bytes(
					[9; 16],
				))],
			)],
			&common::today(),
			at,
			&mut devices.rng,
		)
		.expect("edits");
	for _ in 0..2 {
		devices.sync(laptop, 0);
	}
	let at = devices.tick();
	devices.libraries[laptop]
		.move_entity(
			personal,
			file,
			archive,
			MoveHistory::Bring,
			Behind::Purge,
			MoveSecrets::Leave,
			at,
			&mut devices.rng,
		)
		.expect("moves");
	// It stays out of the new space.
	assert_eq!(origins_in(&devices, laptop, archive), 0);
	devices.sync(laptop, 0);
	devices.advance(ACCOUNTS_AGAIN);
	devices.sync(laptop, 0);
	devices.sync(laptop, 0);
	let removed = devices.remove(laptop);
	assert!(removed.moves >= 1, "{removed:?}");
	devices.sync(laptop, 0);
	// It was purged with what stayed behind, so nothing there holds the content any more.
	assert!(
		devices.libraries[0]
			.file_content(personal, &content, u64::MAX)
			.expect("reads")
			.is_none()
	);
	assert!(
		devices.libraries[0]
			.file_content(archive, &content, u64::MAX)
			.expect("reads")
			.is_some()
	);
	assert_eq!(origins_in(&devices, 0, archive), 0);
}

#[test]
fn a_move_without_history_leaves_an_origin_of_an_older_version_behind() {
	let mut devices = Devices::new("removal, origin of an older version", false);
	let laptop = devices.pair("laptop", None);
	devices.record_endpoints();
	let personal = devices.personal();
	let at = devices.tick();
	let archive = devices.libraries[laptop]
		.create_space("Archive", at, &mut devices.rng)
		.expect("makes the space");
	// The laptop adds a letter, whose origin records the first version, then edits it
	// through a checkout into a second.
	let (file, first) = devices.add(laptop, "letter.txt", &bytes(13, 80_000));
	let folder = nibkeep_testkit::empty_directory(
		env!("CARGO_TARGET_TMPDIR"),
		"removal, origin of an older version, checkouts",
	);
	let at = devices.tick();
	let checked_out = devices.libraries[laptop]
		.checkout(personal, file, &folder, at, &mut devices.rng)
		.expect("checks out");
	fs::write(&checked_out.path, bytes(14, 81_000)).expect("writes");
	let at = devices.tick();
	let edits = devices.libraries[laptop]
		.record_edits(personal, checked_out.checkout, false, at, &mut devices.rng)
		.expect("records");
	let second = edits.version.expect("a new version");
	let at = devices.tick();
	devices.libraries[laptop]
		.end_checkout(personal, checked_out.checkout, at, &mut devices.rng)
		.expect("ends");
	devices.sync(laptop, 0);
	devices.sync(laptop, 0);
	let at = devices.tick();
	devices.libraries[laptop]
		.move_entity(
			personal,
			file,
			archive,
			MoveHistory::Leave,
			Behind::Purge,
			MoveSecrets::Leave,
			at,
			&mut devices.rng,
		)
		.expect("moves");
	// The origin names the first version, which the move leaves: it stays, and the new
	// space never sees that version.
	assert_eq!(origins_in(&devices, laptop, archive), 0);
	devices.sync(laptop, 0);
	devices.sync(laptop, 0);
	let reads = |devices: &Devices, space, content: &Hash| {
		devices.libraries[0]
			.file_content(space, content, u64::MAX)
			.expect("reads")
			.is_some()
	};
	assert!(!reads(&devices, archive, &first));
	assert!(reads(&devices, archive, &second));
}
