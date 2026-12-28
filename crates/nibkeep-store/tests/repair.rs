//! Checking a space's log file and state file in full, and repairing a damaged log file from
//! what still reads of it, so that other replicas give back only what was lost
//! ([technical design: checking and repair]).
//!
//! [technical design: checking and repair]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#97-checking-and-repair

use std::fs;
use std::path::{Path, PathBuf};

use nibkeep_base::{EntityId, Hash};
use nibkeep_crypto::SigningKey;
use nibkeep_log::{ChangeId, History, Parcel, Received, SpaceKeys};
use nibkeep_model::{FieldName, Operation, Statement, Value};
use nibkeep_store::{Damage, PlaceCheck, Repaired, StoreError, StoredLog, found_damaged, log_path};
use nibkeep_testkit::{TestRng, millis_at};

const DRIFT: u64 = 3_600_000;

fn start() -> u64 {
	millis_at("2026-10-10", 10, 0)
}

fn name() -> FieldName {
	"org.nibkeep.name".parse().expect("a field name")
}

/// A device with a space of its own.
struct Setup {
	rng: TestRng,
	keys: SpaceKeys,
	author: SigningKey,
	path: PathBuf,
	space: nibkeep_base::SpaceId,
}

fn setup(test: &str) -> Setup {
	let mut rng = TestRng::new(test);
	let space = rng.space_id();
	let keys = SpaceKeys::new(0, rng.key());
	let author = rng.signing_key();
	let directory = nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), test);
	Setup {
		rng,
		keys,
		author,
		path: log_path(&directory, space),
		space,
	}
}

fn open(setup: &Setup) -> Result<StoredLog, StoreError> {
	StoredLog::open(
		&setup.path,
		setup.space,
		&setup.keys,
		&nibkeep_testkit::storage_key(),
		DRIFT,
		[],
	)
}

fn repair(setup: &Setup) -> Result<Repaired, StoreError> {
	StoredLog::repair(
		&setup.path,
		setup.space,
		&setup.keys,
		&nibkeep_testkit::storage_key(),
		DRIFT,
		[],
		false,
	)
}

/// Commits a change that names a new entity `text`, at `at`, building on what the log holds.
fn commit(setup: &mut Setup, stored: &mut StoredLog, text: &str, at: u64) -> (EntityId, Parcel) {
	let entity = setup.rng.entity_id();
	let operation = Operation::assert(Statement::new(
		setup.rng.statement_id(),
		entity,
		name(),
		Value::Text(text.into()),
	));
	let parcel = stored
		.commit(
			&setup.author,
			&setup.keys,
			vec![operation],
			at,
			&mut setup.rng,
		)
		.expect("commits");
	(entity, parcel)
}

/// The name that the state gives an entity, if any.
fn named(stored: &StoredLog, entity: EntityId) -> Option<String> {
	stored
		.log()
		.state()
		.current(entity, &name())
		.expect("reads")
		.iter()
		.find_map(|statement| match &statement.value {
			Value::Text(text) => Some(text.clone()),
			_ => None,
		})
}

/// Runs `sql` on the closed log file at `path`, with `parameters`.
fn write_to_log(path: &Path, sql: &str, parameters: impl rusqlite::Params) {
	let connection = rusqlite::Connection::open(path).expect("opens");
	connection.execute(sql, parameters).expect("writes");
}

/// What the mark in the space's folder says, that a program found the space damaged and left
/// it for one that repairs it, if there is one.
fn mark(setup: &Setup) -> Option<String> {
	fs::read_to_string(setup.path.with_file_name("damage")).ok()
}

/// Flips a bit in the stored signature of a change, in the closed log file at `path`.
fn damage_change(path: &Path, id: ChangeId) {
	let id = id.hash().digest();
	let connection = rusqlite::Connection::open(path).expect("opens");
	let mut bytes: Vec<u8> = connection
		.query_row("SELECT signature FROM changes WHERE id = ?1", [id], |row| {
			row.get(0)
		})
		.expect("reads");
	let middle = bytes.len() / 2;
	bytes[middle] ^= 0x04;
	connection
		.execute(
			"UPDATE changes SET signature = ?1 WHERE id = ?2",
			rusqlite::params![bytes, id],
		)
		.expect("writes");
}

#[test]
fn a_change_damaged_in_the_log_file_is_found_and_a_repair_takes_in_the_rest_again() {
	let mut setup = setup("repair, damaged change");
	let mut stored = open(&setup).expect("opens");
	let (first, _) = commit(&mut setup, &mut stored, "Ada", start());
	let (second, lost) = commit(&mut setup, &mut stored, "Grace", start() + 1_000);
	let (third, _) = commit(&mut setup, &mut stored, "Hedy", start() + 2_000);
	// What only this device knows, which a repair keeps.
	let check = PlaceCheck {
		path: "/home/ada/letter.txt".to_owned(),
		content: Hash::of(b"Dear Grace"),
		checked: start(),
		held: true,
	};
	stored
		.record_checks(Vec::new(), Vec::new(), vec![check.clone()])
		.expect("records");
	assert_eq!(
		stored.check_log_file(&|| false),
		Some(Vec::new()),
		"nothing is wrong yet"
	);
	drop(stored);

	// A bit flips in the second change, which the state file covers already, so that opening
	// does not read it: the check of the whole file finds it.
	damage_change(&setup.path, lost.id());
	let stored = open(&setup).expect("opens");
	let problems = stored.check_log_file(&|| false).expect("not stopped");
	assert_eq!(problems.len(), 1, "{problems:?}");
	assert_eq!(found_damaged(&setup.path), Some(Damage::Log));

	// Not while the space is open.
	assert!(matches!(repair(&setup), Err(StoreError::InUse)));
	drop(stored);
	assert_eq!(
		repair(&setup).expect("repairs"),
		Repaired { kept: 2, lost: 1 }
	);
	assert_eq!(found_damaged(&setup.path), None);
	assert!(
		!setup.path.with_file_name("tmp").join("repair").exists(),
		"what it built in goes"
	);

	// The first change is as it was; the third waits for the second, which another replica
	// gives back.
	let mut stored = open(&setup).expect("opens");
	assert_eq!(named(&stored, first).as_deref(), Some("Ada"));
	assert_eq!(named(&stored, second), None);
	assert_eq!(named(&stored, third), None);
	assert_eq!(stored.place_checks().expect("reads"), [check]);
	assert_eq!(
		stored
			.receive(&lost, &setup.keys, start() + 3_000)
			.expect("receives"),
		Received::Accepted(vec![lost.id(), stored_third(&stored)])
	);
	assert_eq!(named(&stored, second).as_deref(), Some("Grace"));
	assert_eq!(named(&stored, third).as_deref(), Some("Hedy"));
	assert_eq!(stored.check_log_file(&|| false), Some(Vec::new()));
}

/// The ID of the change that the log's one head is, once all is accepted.
fn stored_third(stored: &StoredLog) -> ChangeId {
	let heads = stored.log().history().heads().expect("reads");
	assert_eq!(heads.len(), 1);
	heads.into_iter().next().expect("a head")
}

#[test]
fn a_column_damaged_without_a_trace_is_found_and_decided_again_by_a_repair() {
	let mut setup = setup("repair, damaged column");
	let mut stored = open(&setup).expect("opens");
	commit(&mut setup, &mut stored, "Ada", start());
	let (_, second) = commit(&mut setup, &mut stored, "Grace", start() + 1_000);
	drop(stored);
	write_to_log(
		&setup.path,
		"UPDATE changes SET depth = 7 WHERE id = ?1",
		[second.id().hash().digest()],
	);
	let stored = open(&setup).expect("opens");
	let problems = stored.check_log_file(&|| false).expect("not stopped");
	assert_eq!(problems.len(), 1, "{problems:?}");
	assert!(problems[0].contains("depth"), "{problems:?}");
	drop(stored);
	assert_eq!(
		repair(&setup).expect("repairs"),
		Repaired { kept: 2, lost: 0 }
	);
	let stored = open(&setup).expect("opens");
	assert_eq!(
		stored.log().history().depth(second.id()).expect("reads"),
		Some(2)
	);
	assert_eq!(stored.check_log_file(&|| false), Some(Vec::new()));
}

#[test]
fn a_damaged_state_file_is_found_by_its_check_and_made_anew() {
	let mut setup = setup("repair, damaged state file");
	let mut stored = open(&setup).expect("opens");
	let mut entities = Vec::new();
	for index in 0..200_u64 {
		let (entity, _) = commit(
			&mut setup,
			&mut stored,
			&format!("Ada Lovelace, the {index}th of her name"),
			start() + index * 1_000,
		);
		entities.push(entity);
	}
	assert_eq!(
		stored.check_state_file().expect("checks"),
		Vec::<String>::new()
	);
	drop(stored);
	let state = setup.path.with_file_name("state.sqlite");
	let mut bytes = fs::read(&state).expect("reads");
	// Among the rows, which opening the file does not read, as it does the tables' own pages.
	let rows = bytes.len() / 4 * 3;
	bytes[rows] ^= 0x10;
	fs::write(&state, &bytes).expect("writes");

	// A program that shares the space finds it, and leaves it for one that has it alone.
	let other = open(&setup).expect("opens");
	let stored = open(&setup).expect("opens");
	assert!(stored.check_state_file().is_err());
	drop(stored);
	assert_eq!(found_damaged(&setup.path), Some(Damage::State));
	assert_eq!(mark(&setup).as_deref(), Some("state"));
	drop(other);
	// The first that has it alone makes it anew, from the log file.
	let stored = open(&setup).expect("opens");
	assert_eq!(found_damaged(&setup.path), None);
	assert_eq!(mark(&setup), None);
	assert_eq!(
		stored.check_state_file().expect("checks"),
		Vec::<String>::new()
	);
	assert_eq!(
		named(&stored, entities[199]).as_deref(),
		Some("Ada Lovelace, the 199th of her name")
	);
}

#[test]
fn what_a_repair_cut_short_left_goes_as_the_space_opens_alone() {
	let mut setup = setup("repair, cut short");
	let mut stored = open(&setup).expect("opens");
	let (entity, _) = commit(&mut setup, &mut stored, "Ada", start());
	drop(stored);
	let left = setup.path.with_file_name("tmp").join("repair");
	fs::create_dir_all(left.join("spaces")).expect("creates");
	fs::write(left.join("spaces").join("log.sqlite"), b"half a file").expect("writes");
	let stored = open(&setup).expect("opens");
	assert!(!left.exists());
	assert_eq!(named(&stored, entity).as_deref(), Some("Ada"));
}

#[test]
fn a_check_of_the_log_file_stops_when_asked() {
	let mut setup = setup("repair, stopped check");
	let mut stored = open(&setup).expect("opens");
	for index in 0..300_u64 {
		commit(&mut setup, &mut stored, "Ada", start() + index * 1_000);
	}
	assert_eq!(stored.check_log_file(&|| true), None);
}

#[test]
fn a_change_whose_tag_alone_is_damaged_is_taken_in_again() {
	let mut setup = setup("repair, damaged tag");
	let mut stored = open(&setup).expect("opens");
	commit(&mut setup, &mut stored, "Ada", start());
	let (second, parcel) = commit(&mut setup, &mut stored, "Grace", start() + 1_000);
	// So that opening, which reads the heads, does not meet the damage.
	commit(&mut setup, &mut stored, "Hedy", start() + 2_000);
	drop(stored);
	write_to_log(
		&setup.path,
		"UPDATE changes SET tag = zeroblob(length(tag)) WHERE id = ?1",
		[parcel.id().hash().digest()],
	);
	let stored = open(&setup).expect("opens");
	let problems = stored.check_log_file(&|| false).expect("not stopped");
	assert_eq!(problems.len(), 1, "{problems:?}");
	drop(stored);
	// Its signature checks out as the repair takes it in again, as from another replica.
	assert_eq!(
		repair(&setup).expect("repairs"),
		Repaired { kept: 3, lost: 0 }
	);
	let stored = open(&setup).expect("opens");
	assert_eq!(named(&stored, second).as_deref(), Some("Grace"));
	assert_eq!(stored.check_log_file(&|| false), Some(Vec::new()));
}

#[test]
fn a_repair_passes_a_number_far_beyond_the_others() {
	let mut setup = setup("repair, far number");
	let mut stored = open(&setup).expect("opens");
	let (first, _) = commit(&mut setup, &mut stored, "Ada", start());
	let (_, parcel) = commit(&mut setup, &mut stored, "Grace", start() + 1_000);
	commit(&mut setup, &mut stored, "Hedy", start() + 2_000);
	drop(stored);
	write_to_log(
		&setup.path,
		"UPDATE changes SET n = 4611686018427387904 WHERE id = ?1",
		[parcel.id().hash().digest()],
	);
	// A row says its parent by how far before it that is: neither the row nor its child tells
	// its parent any longer.
	assert_eq!(
		repair(&setup).expect("repairs"),
		Repaired { kept: 1, lost: 2 }
	);
	let stored = open(&setup).expect("opens");
	assert_eq!(named(&stored, first).as_deref(), Some("Ada"));
}

#[test]
fn a_change_made_while_the_clock_was_ahead_is_kept_by_a_repair() {
	let mut setup = setup("repair, clock ahead");
	let mut stored = open(&setup).expect("opens");
	commit(&mut setup, &mut stored, "Ada", start());
	let wall = u64::try_from(
		std::time::SystemTime::now()
			.duration_since(std::time::UNIX_EPOCH)
			.expect("after the epoch")
			.as_millis(),
	)
	.expect("fits");
	let (ahead, _) = commit(&mut setup, &mut stored, "Grace", wall + 10 * DRIFT);
	drop(stored);
	assert_eq!(
		repair(&setup).expect("repairs"),
		Repaired { kept: 2, lost: 0 }
	);
	let stored = open(&setup).expect("opens");
	assert_eq!(named(&stored, ahead).as_deref(), Some("Grace"));
}

#[test]
fn damage_found_while_another_program_has_the_space_open_is_marked_for_the_one_that_repairs() {
	let mut setup = setup("repair, marked");
	let mut stored = open(&setup).expect("opens");
	commit(&mut setup, &mut stored, "Ada", start());
	let (_, lost) = commit(&mut setup, &mut stored, "Grace", start() + 1_000);
	drop(stored);
	damage_change(&setup.path, lost.id());
	assert_eq!(mark(&setup), None);

	let other = open(&setup).expect("opens");
	let stored = open(&setup).expect("opens");
	let problems = stored.check_log_file(&|| false).expect("not stopped");
	assert_eq!(problems.len(), 1, "{problems:?}");
	assert_eq!(mark(&setup).as_deref(), Some("log"));
	drop(stored);
	drop(other);
	assert_eq!(
		repair(&setup).expect("repairs"),
		Repaired { kept: 1, lost: 1 }
	);
	assert_eq!(mark(&setup), None);
	assert_eq!(found_damaged(&setup.path), None);
}

#[test]
fn a_mark_that_another_program_left_is_found_and_goes_with_the_repair() {
	let mut setup = setup("repair, marked by another");
	let mut stored = open(&setup).expect("opens");
	commit(&mut setup, &mut stored, "Ada", start());
	let (_, lost) = commit(&mut setup, &mut stored, "Grace", start() + 1_000);
	drop(stored);
	damage_change(&setup.path, lost.id());
	let marked = setup.path.with_file_name("damage");

	// Another program found the damage, and ended as it wrote the mark: one that says
	// nothing clear asks for the larger repair.
	fs::write(&marked, b"").expect("writes");
	assert_eq!(found_damaged(&setup.path), Some(Damage::Log));
	fs::write(&marked, b"log").expect("writes");
	assert_eq!(found_damaged(&setup.path), Some(Damage::Log));

	// A state file made anew leaves it: the log file still waits for its repair.
	StoredLog::remove_damaged_state(&setup.path).expect("removes");
	assert_eq!(mark(&setup).as_deref(), Some("log"));
	assert_eq!(
		repair(&setup).expect("repairs"),
		Repaired { kept: 1, lost: 1 }
	);
	assert_eq!(mark(&setup), None);
	assert_eq!(found_damaged(&setup.path), None);
}

#[test]
fn a_state_file_marked_damaged_is_made_anew_by_the_next_program_that_has_the_space_alone() {
	let mut setup = setup("repair, state marked");
	let mut stored = open(&setup).expect("opens");
	let (entity, _) = commit(&mut setup, &mut stored, "Ada", start());
	drop(stored);
	fs::write(setup.path.with_file_name("damage"), b"state").expect("writes");
	assert_eq!(found_damaged(&setup.path), Some(Damage::State));

	let stored = open(&setup).expect("opens");
	assert_eq!(mark(&setup), None);
	assert_eq!(found_damaged(&setup.path), None);
	assert_eq!(named(&stored, entity).as_deref(), Some("Ada"));
}
