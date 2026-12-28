//! What the indexes mark as gone, kept up as changes arrive, whatever happens to the state
//! file: always what the folders of the space say (`docs/spec/files.md`, section 3).

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

use nibkeep_base::{EntityId, SpaceId, StatementId};
use nibkeep_crypto::SigningKey;
use nibkeep_files::{Gone, top};
use nibkeep_log::{Log, SpaceKeys};
use nibkeep_model::storage::Statements;
use nibkeep_model::{FieldName, Name, Operation, State, Statement, Value, fields};
use nibkeep_std::{CONTENT, FILE, FOLDER, PARENT_FOLDER, PERSON};
use nibkeep_store::{StoreError, StoredLog, log_path};
use nibkeep_testkit::{TestRng, millis_at};
use nibkeep_time::Clock;
use proptest::prelude::*;

const DRIFT: u64 = 3_600_000;

/// A space on this device's disk, and in the memory of another device, which both write to.
struct Space {
	rng: TestRng,
	keys: SpaceKeys,
	id: SpaceId,
	path: PathBuf,
	author: SigningKey,
	other: (SigningKey, Log),
	wall: u64,
}

impl Space {
	fn new(name: &str) -> Self {
		let mut rng = TestRng::new(name);
		let id = rng.space_id();
		let keys = SpaceKeys::new(0, rng.key());
		let directory = nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), name);
		Self {
			id,
			keys,
			path: log_path(&directory, id),
			author: rng.signing_key(),
			other: (rng.signing_key(), Log::new(id, Clock::new(DRIFT))),
			wall: millis_at("2026-12-20", 12, 0),
			rng,
		}
	}

	fn open(&self) -> StoredLog {
		let key = nibkeep_testkit::storage_key();
		StoredLog::open(&self.path, self.id, &self.keys, &key, DRIFT, []).expect("opens")
	}

	/// Has a device make the changes that `act` gives for what it holds.
	fn change(&mut self, stored: &mut StoredLog, here: bool, act: Act) {
		self.wall += 1_000;
		let operations = if here {
			operations(stored.log().state(), self.id, &mut self.rng, act)
		} else {
			operations(self.other.1.state(), self.id, &mut self.rng, act)
		};
		if operations.is_empty() {
			return;
		}
		if here {
			stored
				.commit(
					&self.author,
					&self.keys,
					operations,
					self.wall,
					&mut self.rng,
				)
				.expect("commits");
		} else {
			let (author, log) = &mut self.other;
			log.commit(author, &self.keys, operations, self.wall, &mut self.rng)
				.expect("commits");
		}
	}

	/// Gives each device what the other has, here in one batch or one change at a time.
	fn sync(&mut self, stored: &mut StoredLog, in_batch: bool) {
		let theirs = self.other.1.parcels().expect("reads");
		let ours = stored.log().parcels().expect("reads");
		if in_batch {
			stored.begin_batch(&self.keys).expect("begins");
		}
		for parcel in &theirs {
			if !stored.log().contains(parcel.id()).expect("reads") {
				match stored.receive(parcel, &self.keys, self.wall) {
					// Some come only between batches, as a sync takes them in.
					Err(StoreError::InBatch) => {
						stored.end_batch().expect("ends");
						(stored.receive(parcel, &self.keys, self.wall)).expect("receives");
						stored.begin_batch(&self.keys).expect("begins again");
					}
					received => drop(received.expect("receives")),
				}
			}
		}
		if in_batch {
			stored.end_batch().expect("ends");
		}
		for parcel in ours {
			if !self.other.1.contains(parcel.id()).expect("reads") {
				(self.other.1.receive(parcel, &self.keys, self.wall)).expect("receives");
			}
		}
	}

	/// Purges one of the statements that this device holds of files and folders.
	fn purge(&mut self, stored: &mut StoredLog, which: u8) {
		let mut held: Vec<StatementId> = Vec::new();
		for field in [fields::DELETED, fields::NAME, PARENT_FOLDER, CONTENT] {
			let current = stored.log().state().storage().current_in_field(&field);
			held.extend((current.expect("reads").iter()).map(|recorded| recorded.statement.id));
		}
		let Some(&statement) = held.get(usize::from(which) % held.len().max(1)) else {
			return;
		};
		self.wall += 1_000;
		stored
			.purge(
				&self.author,
				&self.keys,
				&[statement],
				self.wall,
				&mut self.rng,
			)
			.expect("purges");
	}

	/// Checks what the indexes mark against what the folders of the space say of each entity.
	fn check(&self, stored: &StoredLog) -> Result<(), TestCaseError> {
		let state = stored.log().state();
		let changes = stored.changes::<StoreError>();
		let gone = Gone::from(state, self.id, &changes);
		let mut expected = BTreeSet::new();
		let mut files = BTreeSet::new();
		for entity in state.entities().expect("reads") {
			let is_gone = gone.holds(entity).expect("reads");
			prop_assert_eq!(stored.is_gone(entity).expect("reads"), is_gone);
			if is_gone {
				expected.insert(entity);
			} else if state.types(entity).expect("reads").contains(&FILE) {
				files.insert(entity);
			}
		}
		prop_assert_eq!(stored.gone().expect("reads"), expected);
		let found = stored.find(&fields::TYPE, &Value::Text(FILE.to_string()));
		let found: BTreeSet<EntityId> = found.expect("finds").into_iter().collect();
		prop_assert_eq!(found, files);
		Ok(())
	}

	/// This device's one file with this name, whatever became of it.
	fn named(stored: &StoredLog, name: &str) -> EntityId {
		let named = stored.named(name).expect("reads").expect("can tell");
		assert_eq!(named.len(), 1, "{name}");
		named[0]
	}
}

#[derive(Clone, Copy, Debug)]
enum Act {
	Folder(u8, u8),
	File(u8, u8),
	Person(u8),
	Move(u8, u8),
	Edit(u8),
	Delete(u8),
	Restore(u8),
	Merge(u8, u8),
	Unmerge(u8),
	BecomeFolder(u8),
}

/// What a device does to what it holds, as operations; none where it holds nothing to do
/// that to.
fn operations<S: Statements>(
	state: &State<S>,
	space: SpaceId,
	rng: &mut TestRng,
	act: Act,
) -> Vec<Operation>
where
	S::Error: std::fmt::Debug,
{
	let all: Vec<EntityId> = state.entities().expect("reads").into_iter().collect();
	let folders: Vec<EntityId> = (all.iter().copied())
		.filter(|entity| state.types(*entity).expect("reads").contains(&FOLDER))
		.collect();
	let pick =
		|from: &[EntityId], n: u8| (!from.is_empty()).then(|| from[usize::from(n) % from.len()]);
	let home = |n: u8| pick(&folders, n).unwrap_or_else(|| top(space));
	let current = |entity: EntityId, field: &FieldName| -> Vec<StatementId> {
		let current = state.current(entity, field).expect("reads");
		current.iter().map(|statement| statement.id).collect()
	};
	let mut set = |entity: EntityId, field: FieldName, value: Value| {
		let replaced = current(entity, &field);
		let statement = Statement::new(rng.statement_id(), entity, field, value);
		Operation::replace(statement, replaced)
	};
	let text = |text: &str| Value::Text(text.to_owned());
	let named = |name: String| Value::Name(Name::new(name));
	match act {
		Act::Folder(name, within) | Act::File(name, within) => {
			let of = if matches!(act, Act::Folder(..)) {
				FOLDER
			} else {
				FILE
			};
			let entity = EntityId::from_random_bytes([name.wrapping_add(within); 16]);
			// One that it holds already is said again to be there.
			vec![
				set(entity, fields::TYPE, text(of.as_str())),
				set(entity, fields::NAME, named(format!("thing {name}"))),
				set(entity, PARENT_FOLDER, Value::Reference(home(within))),
			]
		}
		Act::Person(name) => {
			let entity = EntityId::from_random_bytes([name; 16]);
			vec![
				set(entity, fields::TYPE, text(PERSON.as_str())),
				set(entity, fields::NAME, named(format!("person {name}"))),
			]
		}
		Act::Move(what, to) => (pick(&all, what).into_iter())
			.map(|entity| set(entity, PARENT_FOLDER, Value::Reference(home(to))))
			.collect(),
		Act::Edit(what) => (pick(&all, what).into_iter())
			.map(|entity| set(entity, CONTENT, text(&format!("version {what}"))))
			.collect(),
		Act::Delete(what) => (pick(&all, what).into_iter())
			.map(|entity| set(entity, fields::DELETED, Value::Boolean(true)))
			.collect(),
		Act::Restore(what) => (pick(&all, what).into_iter())
			.filter_map(|entity| {
				let deletions = current(entity, &fields::DELETED);
				(!deletions.is_empty()).then(|| Operation::retract(entity, deletions))
			})
			.collect(),
		Act::Merge(from, into) => (pick(&all, from).into_iter().zip(pick(&all, into)))
			.filter(|(from, into)| from != into)
			.map(|(from, into)| set(from, fields::MERGED_INTO, Value::Reference(into)))
			.collect(),
		Act::Unmerge(what) => {
			let merges = state.storage().current_in_field(&fields::MERGED_INTO);
			let merges: Vec<(EntityId, StatementId)> = (merges.expect("reads").iter())
				.map(|recorded| (recorded.statement.entity, recorded.statement.id))
				.collect();
			(merges
				.get(usize::from(what) % merges.len().max(1))
				.into_iter())
			.map(|&(entity, id)| Operation::retract(entity, vec![id]))
			.collect()
		}
		Act::BecomeFolder(what) => (pick(&all, what).into_iter())
			.map(|entity| set(entity, fields::TYPE, text(FOLDER.as_str())))
			.collect(),
	}
}

#[derive(Clone, Copy, Debug)]
enum Step {
	/// One of the devices, this one if `true`, does something.
	Act(bool, Act),
	/// The devices give each other what they have, in a batch if `true`.
	Sync(bool),
	/// The space is closed and opened, with its state file, if `true`, lost meanwhile.
	Reopen(bool),
	Purge(u8),
}

fn step() -> impl Strategy<Value = Step> {
	// Few of each, so that they meet.
	let one = || 0..12_u8;
	let act = prop_oneof![
		3 => (one(), one()).prop_map(|(name, home)| Act::Folder(name, home)),
		3 => (one(), one()).prop_map(|(name, home)| Act::File(name, home)),
		1 => one().prop_map(Act::Person),
		4 => (one(), one()).prop_map(|(what, home)| Act::Move(what, home)),
		3 => one().prop_map(Act::Edit),
		5 => one().prop_map(Act::Delete),
		3 => one().prop_map(Act::Restore),
		1 => (one(), one()).prop_map(|(from, into)| Act::Merge(from, into)),
		1 => one().prop_map(Act::Unmerge),
		1 => one().prop_map(Act::BecomeFolder),
	];
	prop_oneof![
		20 => (any::<bool>(), act).prop_map(|(here, act)| Step::Act(here, act)),
		4 => any::<bool>().prop_map(Step::Sync),
		1 => any::<bool>().prop_map(Step::Reopen),
		1 => one().prop_map(Step::Purge),
	]
}

proptest! {
	#![proptest_config(ProptestConfig::with_cases(48))]

	#[test]
	fn the_indexes_mark_what_the_folders_say_is_gone(
		steps in prop::collection::vec(step(), 1..40),
	) {
		let mut space = Space::new("gone, random");
		let mut stored = space.open();
		for step in steps {
			match step {
				Step::Act(here, act) => space.change(&mut stored, here, act),
				Step::Sync(in_batch) => space.sync(&mut stored, in_batch),
				Step::Reopen(lost) => {
					drop(stored);
					if lost {
						fs::remove_file(space.path.with_file_name("state.sqlite")).expect("deletes");
					}
					stored = space.open();
				}
				Step::Purge(which) => space.purge(&mut stored, which),
			}
			space.check(&stored)?;
		}
	}
}

#[test]
fn a_file_that_became_something_else_keeps_no_deleted_folder() {
	let mut space = Space::new("gone, no file any more");
	let mut stored = space.open();
	// A file moved into the folder after its deletion keeps it there, until it is a person.
	for act in [
		Act::Folder(0, 5),
		Act::File(4, 0),
		Act::Delete(1),
		Act::Move(0, 0),
		Act::Person(4),
	] {
		space.change(&mut stored, true, act);
		space.check(&stored).expect("is as the folders say");
	}
	assert_eq!(stored.gone().expect("reads").len(), 1);
}

/// The operations that make a folder or a file.
fn made(rng: &mut TestRng, of: &str, name: &str, home: EntityId) -> (EntityId, Vec<Operation>) {
	let entity = rng.entity_id();
	let mut said = |field: FieldName, value: Value| {
		Operation::assert(Statement::new(rng.statement_id(), entity, field, value))
	};
	let operations = vec![
		said(fields::TYPE, Value::Text(of.to_owned())),
		said(fields::NAME, Value::Name(Name::new(name))),
		said(PARENT_FOLDER, Value::Reference(home)),
	];
	(entity, operations)
}

#[test]
fn another_program_that_has_the_space_open_sees_what_went_with_a_folder() {
	let mut space = Space::new("gone, several programs");
	let mut stored = space.open();
	let (folder, mut operations) = made(&mut space.rng, FOLDER.as_str(), "Trips", top(space.id));
	let (file, in_it) = made(&mut space.rng, FILE.as_str(), "plan.md", folder);
	operations.extend(in_it);
	let commit = |space: &mut Space, stored: &mut StoredLog, operations: Vec<Operation>| {
		space.wall += 1_000;
		stored
			.commit(
				&space.author,
				&space.keys,
				operations,
				space.wall,
				&mut space.rng,
			)
			.expect("commits");
	};
	commit(&mut space, &mut stored, operations);
	let mut other = space.open();
	assert!(!other.is_gone(file).expect("reads"));
	let deletion = Statement::new(
		space.rng.statement_id(),
		folder,
		fields::DELETED,
		Value::Boolean(true),
	);
	let deleted = deletion.id;
	commit(&mut space, &mut stored, vec![Operation::assert(deletion)]);
	other.catch_up(&space.keys).expect("takes in what came");
	for stored in [&stored, &other] {
		assert!(stored.is_gone(file).expect("reads"));
		assert_eq!(
			stored.gone().expect("reads"),
			BTreeSet::from([folder, file])
		);
		// Found by its name all the same, to restore it.
		assert_eq!(Space::named(stored, "plan.md"), file);
	}
	// The other program brings the folder back.
	commit(
		&mut space,
		&mut other,
		vec![Operation::retract(folder, vec![deleted])],
	);
	stored.catch_up(&space.keys).expect("takes in what came");
	for stored in [&stored, &other] {
		assert!(!stored.is_gone(file).expect("reads"));
		assert!(stored.gone().expect("reads").is_empty());
	}
}
