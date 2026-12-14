//! Repairing a damaged log file: the regular check finds the damage, the library takes in
//! again what still reads, alone, and a sync brings back what was lost; opening and
//! verifying repair too, and the holder of the sync role repairs between syncs
//! ([technical design: checking and repair]).
//!
//! [technical design: checking and repair]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#97-checking-and-repair

use std::fs;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::common::{library, now, pair_with, sync_in_memory};
use nibkeep_base::SpaceId;
use nibkeep_governance::{NAME, PERSON};
use nibkeep_model::{Name, Value};
use nibkeep_node::{
	Closed, Damage, Held, Holding, Library, NetworkOptions, Pace, PairingCode, Problem, Repair,
	Repaired, Role, Unlocker,
};
use nibkeep_store::log_path;
use nibkeep_testkit::{TestRng, child};

/// Set in a child, to the directory of the library it opens.
const CHILD: &str = "NIBKEEP_REPAIR_CHILD";

/// A pace that never rests, for tests.
const QUICK: Pace = Pace {
	wait: Duration::ZERO,
	rest: 0,
	run_for: Duration::from_secs(60),
};

/// A laptop's library and a desk's, paired, each holding a file and knowing two people that
/// the laptop added one after the other, with the desk's log file damaged where the first
/// came in: closed, with the desk's directory, the personal space, the desk's log file, and
/// how many changes the damage took.
struct Damaged {
	laptop: Closed,
	desk: Closed,
	directory: PathBuf,
	space: SpaceId,
	log: PathBuf,
	changes: usize,
}

fn damaged(name: &str, rng: &mut TestRng) -> Damaged {
	let (_, mut laptop) = library(&format!("{name} laptop"), rng);
	let directory =
		nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), &format!("{name} desk"));
	fs::remove_dir(&directory).expect("removes");
	let code = PairingCode::generate(rng);
	let (paired, joined) = pair_with(&mut laptop, &directory, &code, &code, rng);
	paired.expect("paired");
	let mut desk = joined.expect("joined").library;
	let space = laptop.personal_space();
	// A file, whose key the repair keeps.
	let folder =
		nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), &format!("{name} files"));
	let letter = folder.join("letter.txt");
	fs::write(&letter, b"Dear Grace, the compiler works.").expect("writes");
	laptop
		.add_file(space, &letter, now() + 50_000, rng)
		.expect("adds");
	sync(&mut laptop, &mut desk, now() + 55_000);
	let log = log_path(desk.directory(), space);
	let before = last_row(&log);
	add_person(&mut laptop, "Grace Hopper", now() + 60_000, rng);
	sync(&mut laptop, &mut desk, now() + 70_000);
	let grace = last_row(&log);
	// The second builds on the first, so that it waits for it once the first is lost.
	add_person(&mut laptop, "Hedy Lamarr", now() + 80_000, rng);
	sync(&mut laptop, &mut desk, now() + 90_000);
	let desk = desk.close();
	let changes = damage_rows(&log, before, grace);
	assert!(changes > 0);
	Damaged {
		laptop: laptop.close(),
		desk,
		directory,
		space,
		log,
		changes,
	}
}

fn add_person(library: &mut Library, name: &str, at: u64, rng: &mut TestRng) {
	let personal = library.personal_space();
	library
		.create_entity(
			personal,
			&[PERSON],
			vec![(NAME, Value::Name(Name::new(name)))],
			at,
			rng,
		)
		.expect("adds");
}

fn sync(first: &mut Library, second: &mut Library, at: u64) {
	let (first, second) = sync_in_memory(first, second, at, (0, 1));
	first.expect("syncs");
	second.expect("syncs");
}

/// How many entities a search for `word` finds in a library's personal space.
fn found(library: &Library, word: &str) -> usize {
	library
		.search(library.personal_space(), word)
		.expect("searches")
		.len()
}

/// The sequence of the last change stored in the log file at `log`.
fn last_row(log: &Path) -> i64 {
	rusqlite::Connection::open(log)
		.expect("opens")
		.query_row("SELECT max(sequence) FROM changes", [], |row| row.get(0))
		.expect("reads")
}

/// Flips a bit in each change stored after the row `after`, up to the row `last`, in the
/// closed log file at `log`. Returns how many it damaged.
fn damage_rows(log: &Path, after: i64, last: i64) -> usize {
	let connection = rusqlite::Connection::open(log).expect("opens");
	let rows: Vec<(i64, Vec<u8>)> = connection
		.prepare("SELECT sequence, change FROM changes WHERE sequence > ?1 AND sequence <= ?2")
		.expect("prepares")
		.query_map([after, last], |row| Ok((row.get(0)?, row.get(1)?)))
		.expect("reads")
		.collect::<Result<_, _>>()
		.expect("reads");
	for (sequence, mut change) in rows.iter().cloned() {
		let middle = change.len() / 2;
		change[middle] ^= 0x08;
		connection
			.execute(
				"UPDATE changes SET change = ?1 WHERE sequence = ?2",
				rusqlite::params![change, sequence],
			)
			.expect("writes");
	}
	rows.len()
}

/// Whether a repair lost `changes` of the space's log file, and kept the rest.
fn lost(repaired: &Result<Repair, nibkeep_node::NodeError>, changes: usize) -> bool {
	matches!(repaired, Ok(Repair::Log(Repaired { lost, kept })) if *lost == changes && *kept > 0)
}

#[test]
fn a_check_finds_a_damaged_log_file_and_a_repair_and_a_sync_bring_it_all_back() {
	let mut rng = TestRng::new("repair after a check");
	let damaged = damaged("repair after a check", &mut rng);
	let mut desk = damaged.desk.open().expect("opens");
	assert_eq!(found(&desk, "Grace"), 1, "the state file knows her still");
	let records = desk.sync_records(TestRng::new("records")).expect("records");
	let run = desk
		.check_copies(&records, &|| now() + 100_000, QUICK, &|| false)
		.expect("checks");
	assert_eq!(run.damaged_logs, 1, "{run:?}");
	assert!(run.logs >= 1);
	assert_eq!(desk.damage_found(), [(damaged.space, Damage::Log)]);

	let repairs = desk.repair_found();
	assert_eq!(repairs.len(), 1);
	assert_eq!(repairs[0].0, damaged.space);
	assert!(lost(&repairs[0].1, damaged.changes), "{repairs:?}");
	assert_eq!(desk.damage_found(), Vec::new());
	assert_eq!(found(&desk, "Grace"), 0);
	assert_eq!(found(&desk, "Hedy"), 0, "her change waits for Grace's");

	let mut laptop = damaged.laptop.open().expect("opens");
	sync(&mut laptop, &mut desk, now() + 110_000);
	assert_eq!(found(&desk, "Grace"), 1);
	assert_eq!(found(&desk, "Hedy"), 1);
	let report = desk.verify(now() + 120_000).expect("verifies");
	assert!(report.is_sound(), "{report:?}");
}

#[test]
fn opening_a_space_whose_damage_it_meets_repairs_it_first() {
	let mut rng = TestRng::new("repair as it opens");
	let damaged = damaged("repair as it opens", &mut rng);
	// Without its state file, opening reads every change.
	for file in ["state.sqlite", "state.sqlite-wal", "state.sqlite-shm"] {
		let _ = fs::remove_file(damaged.log.with_file_name(file));
	}
	let mut desk = damaged.desk.open().expect("opens");
	assert_eq!(desk.damage_found(), Vec::new());
	assert_eq!(found(&desk, "Grace"), 0);
	let mut laptop = damaged.laptop.open().expect("opens");
	sync(&mut laptop, &mut desk, now() + 110_000);
	assert_eq!(found(&desk, "Grace"), 1);
	assert_eq!(found(&desk, "Hedy"), 1);
}

#[test]
fn verifying_repairs_a_damaged_log_file_once_no_other_program_has_it_open() {
	let mut rng = TestRng::new("repair as it verifies");
	let damaged = damaged("repair as it verifies", &mut rng);
	let mut desk = damaged.desk.open().expect("opens");

	// Another program has the space open: the repair waits.
	let other = damaged.desk.open().expect("opens");
	let report = desk.verify(now() + 100_000).expect("verifies");
	let space = report
		.spaces
		.iter()
		.find(|space| space.id == damaged.space)
		.expect("the personal space");
	assert!(
		space
			.problems
			.iter()
			.any(|problem| matches!(problem, Problem::Database(_))),
		"{space:?}"
	);
	assert!(space.problems.contains(&Problem::RepairWaits), "{space:?}");
	assert_eq!(space.repaired, None);
	let repairs = desk.repair_found();
	assert!(
		matches!(&repairs[..], [(_, Err(error))] if error.in_use()),
		"{repairs:?}"
	);
	drop(other);

	let report = desk.verify(now() + 110_000).expect("verifies");
	let space = report
		.spaces
		.iter()
		.find(|space| space.id == damaged.space)
		.expect("the personal space");
	assert!(
		matches!(space.repaired, Some(Repair::Log(Repaired { lost, .. })) if lost == damaged.changes),
		"{space:?}"
	);
	assert!(!space.problems.contains(&Problem::RepairWaits));
	let mut laptop = damaged.laptop.open().expect("opens");
	sync(&mut laptop, &mut desk, now() + 120_000);
	assert_eq!(found(&desk, "Hedy"), 1);
	assert!(desk.verify(now() + 130_000).expect("verifies").is_sound());
}

/// A UDP port that is free now, on this computer.
fn free_port() -> u16 {
	UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
		.and_then(|socket| socket.local_addr())
		.expect("binds")
		.port()
}

/// Holds the role of `closed` until `stop` is set, on `port`, with the other replica at
/// `other`, checking at the pace `check`; tells `repairs` of the repairs it makes.
fn hold(
	closed: &Closed,
	(port, other): (u16, ([u8; 32], u16)),
	check: Pace,
	stop: &AtomicBool,
	repairs: &Mutex<Vec<(SpaceId, Result<Repair, String>)>>,
) {
	let role = Role::take(closed).expect("takes").expect("free");
	let clock = || now() + 200_000;
	let holding = Holding {
		program: "test",
		network: NetworkOptions {
			discovery: false,
			port: Some(port),
			accept: true,
			direct: true,
		},
		known: vec![(
			other.0,
			vec![SocketAddr::from((Ipv4Addr::LOCALHOST, other.1))],
		)],
		quiet: Duration::from_millis(200),
		appear_wait: Duration::from_millis(200),
		check,
		stop,
		now: &clock,
	};
	nibkeep_node::hold(
		closed,
		role,
		&holding,
		&|| TestRng::new("a holder's thread"),
		&mut |held| {
			if let Held::Repaired { space, repaired } = held {
				repairs
					.lock()
					.expect("locks")
					.push((space, repaired.map_err(|error| error.to_string())));
			}
		},
	)
	.expect("holds");
}

/// Sets a flag as it goes, so that a test that fails stops the holders it started.
struct Stops<'a>(&'a AtomicBool);

impl Drop for Stops<'_> {
	fn drop(&mut self) {
		self.0.store(true, Ordering::SeqCst);
	}
}

/// Waits until `done` says so, or fails after half a minute.
fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
	let started = Instant::now();
	while !done() {
		assert!(
			started.elapsed() < Duration::from_secs(30),
			"{what}: not in time"
		);
		std::thread::sleep(Duration::from_millis(50));
	}
}

#[test]
fn the_holder_repairs_a_log_file_that_its_check_finds_damaged_and_syncs() {
	let mut rng = TestRng::new("the holder repairs");
	let damaged = damaged("the holder repairs", &mut rng);
	let endpoints = [
		damaged.laptop.open().expect("opens").endpoint(),
		damaged.desk.open().expect("opens").endpoint(),
	];
	let ports = [free_port(), free_port()];
	let stop = AtomicBool::new(false);
	let repairs = Mutex::new(Vec::new());
	let ignored = Mutex::new(Vec::new());
	std::thread::scope(|scope| {
		scope.spawn(|| {
			hold(
				&damaged.laptop,
				(ports[0], (endpoints[1], ports[1])),
				Pace::DEFAULT,
				&stop,
				&ignored,
			);
		});
		scope.spawn(|| {
			hold(
				&damaged.desk,
				(ports[1], (endpoints[0], ports[0])),
				QUICK,
				&stop,
				&repairs,
			);
		});
		let _stops = Stops(&stop);
		// Nothing here opens the desk's library meanwhile, which would hold up the repair.
		wait_until("the desk's holder repairs its log file", || {
			!repairs.lock().expect("locks").is_empty()
		});
		{
			let repairs = repairs.lock().expect("locks");
			assert_eq!(repairs[0].0, damaged.space);
			assert!(
				matches!(&repairs[0].1, Ok(Repair::Log(Repaired { lost, .. })) if *lost == damaged.changes),
				"{repairs:?}"
			);
		}
		// It then syncs, which brings back what the repair lost.
		wait_until("the desk knows both again", || {
			let desk = damaged.desk.open().expect("opens");
			found(&desk, "Grace") == 1 && found(&desk, "Hedy") == 1
		});
		stop.store(true, Ordering::SeqCst);
	});
}

#[test]
#[cfg_attr(target_os = "ios", ignore = "an iOS app may not start a process")]
fn damage_that_another_program_found_is_repaired_by_this_one() {
	if let Some(directory) = std::env::var_os(CHILD) {
		// Another program, such as an app, whose check finds the damage while the space is
		// open elsewhere, and which ends without repairing it.
		let mut desk = Library::open(
			Path::new(&directory),
			&Unlocker::Passphrase(crate::common::in_process::PASSPHRASE),
		)
		.expect("opens");
		let records = desk.sync_records(TestRng::new("records")).expect("records");
		let run = desk
			.check_copies(&records, &|| now() + 100_000, QUICK, &|| false)
			.expect("checks");
		assert_eq!(run.damaged_logs, 1, "{run:?}");
		std::process::exit(0);
	}
	let mut rng = TestRng::new("another program finds it");
	let damaged = damaged("another program finds it", &mut rng);
	let errors = nibkeep_testkit::empty_directory(
		env!("CARGO_TARGET_TMPDIR"),
		"another program finds it, errors",
	);
	// This program has the space open meanwhile, as the holder of the sync role does.
	let mut desk = damaged.desk.open().expect("opens");
	assert_eq!(desk.damage_found(), Vec::new());
	let status = Command::new(std::env::current_exe().expect("this test"))
		.args(["--exact", &nibkeep_testkit::this_test(), "--nocapture"])
		.env(CHILD, &damaged.directory)
		.stdout(Stdio::null())
		.stderr(child::errors(&errors))
		.status()
		.expect("runs the other program");
	assert!(status.success(), "{}", child::errors_written(&errors));

	// What it found outlives it, on the disk, for this program to repair, as the holder of
	// the sync role does between syncs.
	let marked = damaged.log.with_file_name("damage");
	assert_eq!(fs::read_to_string(&marked).ok().as_deref(), Some("log"));
	assert_eq!(desk.damage_found(), [(damaged.space, Damage::Log)]);
	let repairs = desk.repair_found();
	assert!(
		matches!(&repairs[..], [(space, repaired)] if *space == damaged.space && lost(repaired, damaged.changes)),
		"{repairs:?}"
	);
	assert!(!marked.exists(), "the mark goes with the repair");
	assert_eq!(desk.damage_found(), Vec::new());

	let mut laptop = damaged.laptop.open().expect("opens");
	sync(&mut laptop, &mut desk, now() + 110_000);
	assert_eq!(found(&desk, "Grace"), 1);
	assert_eq!(found(&desk, "Hedy"), 1);
}
