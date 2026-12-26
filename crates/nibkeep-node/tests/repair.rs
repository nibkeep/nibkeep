//! Repairing a damaged log file: the regular check finds the damage, the library takes in
//! again what still reads, alone, and a sync brings back what was lost; opening and
//! verifying repair too, and the holder of the sync role repairs between syncs. A damaged
//! database of small blobs likewise ([technical design: checking and repair]).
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

/// The number of the last change stored in the log file at `log`.
fn last_row(log: &Path) -> i64 {
	rusqlite::Connection::open(log)
		.expect("opens")
		.query_row("SELECT max(n) FROM changes", [], |row| row.get(0))
		.expect("reads")
}

/// Flips a bit in the signature of each change stored after the row `after`, up to the row
/// `last`, in the closed log file at `log`. Returns how many it damaged.
fn damage_rows(log: &Path, after: i64, last: i64) -> usize {
	let connection = rusqlite::Connection::open(log).expect("opens");
	let rows: Vec<(i64, Vec<u8>)> = connection
		.prepare("SELECT n, signature FROM changes WHERE n > ?1 AND n <= ?2")
		.expect("prepares")
		.query_map([after, last], |row| Ok((row.get(0)?, row.get(1)?)))
		.expect("reads")
		.collect::<Result<_, _>>()
		.expect("reads");
	for (n, mut signature) in rows.iter().cloned() {
		let middle = signature.len() / 2;
		signature[middle] ^= 0x08;
		connection
			.execute(
				"UPDATE changes SET signature = ?1 WHERE n = ?2",
				rusqlite::params![signature, n],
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
	repairs: &Mutex<Vec<Held>>,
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
		git: None,
		thumbnailer: None,
		stop,
		now: &clock,
	};
	nibkeep_node::hold(
		closed,
		role,
		&holding,
		&|| TestRng::new("a holder's thread"),
		&mut |held| {
			if matches!(held, Held::Repaired { .. } | Held::RepairedSmallBlobs(_)) {
				repairs.lock().expect("locks").push(held);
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
			assert!(
				matches!(
					&repairs[0],
					Held::Repaired { space, repaired: Ok(Repair::Log(Repaired { lost, .. })) }
						if *space == damaged.space && *lost == damaged.changes
				),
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
	let before = ask(&desk);
	let repairs = desk.repair_found();
	assert!(
		matches!(&repairs[..], [(space, repaired)] if *space == damaged.space && lost(repaired, damaged.changes)),
		"{repairs:?}"
	);
	assert!(!marked.exists(), "the mark goes with the repair");
	assert_eq!(ask(&desk), before + 2, "it asked for a sync");
	assert_eq!(desk.damage_found(), Vec::new());

	let mut laptop = damaged.laptop.open().expect("opens");
	sync(&mut laptop, &mut desk, now() + 110_000);
	assert_eq!(found(&desk, "Grace"), 1);
	assert_eq!(found(&desk, "Hedy"), 1);
}

/// How many small files the laptop adds for the tests of their blobs' database.
const SMALL: usize = 60;

/// A laptop's library and a desk's, paired, which both hold [`SMALL`] small files, closed, with
/// the desk's folder. A round of checks began on the desk so long ago that all of it is due.
fn with_small_files(name: &str, rng: &mut TestRng) -> (Closed, Closed, PathBuf) {
	let (_, mut laptop) = library(&format!("{name} laptop"), rng);
	let directory =
		nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), &format!("{name} desk"));
	fs::remove_dir(&directory).expect("removes");
	let code = PairingCode::generate(rng);
	let (paired, joined) = pair_with(&mut laptop, &directory, &code, &code, rng);
	paired.expect("paired");
	let mut desk = joined.expect("joined").library;
	let space = laptop.personal_space();
	let folder =
		nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), &format!("{name} files"));
	for n in 0..SMALL {
		let path = folder.join(format!("note {n}.txt"));
		fs::write(&path, nibkeep_testkit::noise(&n.to_string(), 3_000)).expect("writes");
		laptop
			.add_file(space, &path, now() + 50_000, rng)
			.expect("adds");
	}
	sync(&mut laptop, &mut desk, now() + 55_000);
	let records = desk.sync_records(TestRng::new("records")).expect("records");
	desk.check_copies(
		&records,
		&|| now() - nibkeep_node::ROUND_MILLIS,
		QUICK,
		&|| false,
	)
	.expect("begins a round");
	let desk = desk.close();
	assert_eq!(small_blobs(&directory), SMALL);
	(laptop.close(), desk, directory)
}

/// Asks the holder of a library's sync role for a sync, and returns the ask's number, which
/// tells how many came before.
fn ask(library: &Library) -> i64 {
	let records = library.sync_records(TestRng::new("asks"));
	let asked = records.expect("records").ask(None, now());
	asked.expect("asks")
}

/// How many small blobs the database of a replica holds, read past the store.
fn small_blobs(directory: &Path) -> usize {
	let count: i64 = rusqlite::Connection::open(blob_database(directory))
		.expect("opens")
		.query_row("SELECT count(*) FROM blobs", [], |row| row.get(0))
		.expect("reads");
	usize::try_from(count).expect("a count")
}

fn blob_database(directory: &Path) -> PathBuf {
	Library::replica_folder(directory)
		.expect("a replica")
		.join("blobs.sqlite")
}

/// Writes over some pages of the rows of the closed database of a replica's small blobs.
fn damage_small_blobs(directory: &Path) {
	let path = blob_database(directory);
	let mut bytes = fs::read(&path).expect("reads");
	bytes[30 * 4096..40 * 4096].fill(0xa5);
	fs::write(path, bytes).expect("writes");
}

#[test]
fn verifying_repairs_a_damaged_database_of_small_blobs() {
	let mut rng = TestRng::new("small blobs verified");
	let (laptop, desk, directory) = with_small_files("small blobs verified", &mut rng);
	let (mut laptop, mut desk) = (laptop.open().expect("opens"), desk.open().expect("opens"));
	damage_small_blobs(&directory);
	let before = ask(&desk);
	let report = desk.verify(now() + 60_000).expect("verifies");
	assert!(
		matches!(report.small_blobs.as_slice(), [Problem::SmallBlobs(_), ..]),
		"{report:?}"
	);
	let repaired = report.repaired_blobs.expect("repaired");
	assert_eq!(repaired.kept + repaired.lost, SMALL);
	assert!((5..=10).contains(&repaired.lost), "{repaired:?}");
	assert!(!desk.small_blobs_damaged());
	assert_eq!(small_blobs(&directory), repaired.kept);
	// It asked for a sync, and the next one brings back what was lost.
	assert_eq!(ask(&desk), before + 2);
	sync(&mut laptop, &mut desk, now() + 70_000);
	assert_eq!(small_blobs(&directory), SMALL);
	assert!(desk.verify(now() + 80_000).expect("verifies").is_sound());
}

#[test]
fn a_library_that_opens_repairs_small_blobs_found_damaged_before() {
	let mut rng = TestRng::new("small blobs opened");
	let (laptop, desk, directory) = with_small_files("small blobs opened", &mut rng);
	let before = {
		let desk = desk.open().expect("opens");
		damage_small_blobs(&directory);
		for n in 0..SMALL {
			let content = nibkeep_base::Hash::of(&nibkeep_testkit::noise(&n.to_string(), 3_000));
			let _ = desk.file_content(desk.personal_space(), &content, u64::MAX);
		}
		assert!(desk.small_blobs_damaged(), "a read met the damage");
		ask(&desk)
	};
	let mut desk = desk.open().expect("opens");
	assert!(!desk.small_blobs_damaged());
	assert_eq!(ask(&desk), before + 2, "it asked for a sync");
	let kept = small_blobs(&directory);
	assert!((SMALL - 10..SMALL).contains(&kept), "{kept} kept");
	sync(
		&mut laptop.open().expect("opens"),
		&mut desk,
		now() + 70_000,
	);
	assert_eq!(small_blobs(&directory), SMALL);
}

#[test]
fn the_holder_repairs_small_blobs_that_its_check_finds_damaged_and_syncs() {
	holder_repairs_small_blobs("the holder repairs small blobs", false);
}

#[test]
fn the_holder_repairs_small_blobs_found_damaged_before_it_opened_the_library_and_syncs() {
	holder_repairs_small_blobs("the holder repairs small blobs found before", true);
}

/// Has the desk's holder repair its database of small blobs, which a program found damaged
/// before the holder began if `found_before`, and then hold them all again.
fn holder_repairs_small_blobs(name: &str, found_before: bool) {
	let mut rng = TestRng::new(name);
	let (laptop, desk, directory) = with_small_files(name, &mut rng);
	let endpoints = [
		laptop.open().expect("opens").endpoint(),
		desk.open().expect("opens").endpoint(),
	];
	damage_small_blobs(&directory);
	if found_before {
		let mark = blob_database(&directory).with_file_name("blobs.damaged");
		fs::write(mark, []).expect("writes");
	}
	let ports = [free_port(), free_port()];
	let stop = AtomicBool::new(false);
	let (repairs, ignored) = (Mutex::new(Vec::new()), Mutex::new(Vec::new()));
	std::thread::scope(|scope| {
		scope.spawn(|| {
			let other = (endpoints[1], ports[1]);
			hold(&laptop, (ports[0], other), Pace::DEFAULT, &stop, &ignored);
		});
		scope.spawn(|| {
			let other = (endpoints[0], ports[0]);
			hold(&desk, (ports[1], other), QUICK, &stop, &repairs);
		});
		let _stops = Stops(&stop);
		wait_until("the desk's holder repairs its small blobs", || {
			(repairs.lock().expect("locks").iter()).any(
				|held| matches!(held, Held::RepairedSmallBlobs(Ok(repaired)) if repaired.lost > 0),
			)
		});
		wait_until("the desk holds all again", || {
			small_blobs(&directory) == SMALL
		});
		stop.store(true, Ordering::SeqCst);
	});
}
