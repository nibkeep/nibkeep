//! Views of some of a space's changes, read from the file that a library keeps a state in,
//! which tells of the statements it holds in ways of its own.

use std::collections::BTreeSet;
use std::sync::Arc;

use nibkeep_base::{ChangeId, EntityId, StatementId};
use nibkeep_files::{Changes, Start, View};
use nibkeep_model::storage::{Infallibly as _, Statements};
use nibkeep_model::{FieldName, State, fields};
use nibkeep_std::{CONTENT, PARENT_FOLDER};
use nibkeep_store::{MemoryChanges, StateFile, StoreError};
use nibkeep_testkit::{TestRng, empty_directory};

use crate::common::{Device, Here, World, sync};

/// What the log of a device answers, where reading may fail.
struct Stored<'a>(Here<'a>);

impl Changes for Stored<'_> {
	type Error = StoreError;

	fn builds_on(&self, later: ChangeId, earlier: ChangeId) -> Result<bool, StoreError> {
		Ok(self.0.builds_on(later, earlier).infallible())
	}

	fn restated_from(
		&self,
		purge: ChangeId,
		statement: StatementId,
	) -> Result<Option<ChangeId>, StoreError> {
		Ok(self.0.restated_from(purge, statement).infallible())
	}

	fn removal_restated_from(
		&self,
		purge: ChangeId,
		statement: StatementId,
	) -> Result<Option<ChangeId>, StoreError> {
		Ok(self.0.removal_restated_from(purge, statement).infallible())
	}

	fn next_of_author(&self, of: ChangeId, at_most: usize) -> Result<Vec<ChangeId>, StoreError> {
		Ok(self.0.next_of_author(of, at_most).infallible())
	}

	fn starting(&self, start: Start) -> Result<Vec<ChangeId>, StoreError> {
		Ok(self.0.starting(start).infallible())
	}

	fn is_awaited(&self, change: ChangeId) -> Result<bool, StoreError> {
		Ok(self.0.is_awaited(change).infallible())
	}
}

/// The current values of a field, by the IDs of their statements.
fn current<S: Statements>(
	state: &State<S>,
	(entity, field): (EntityId, &FieldName),
) -> Result<Vec<StatementId>, S::Error> {
	let current = state.current(entity, field)?;
	Ok(current.iter().map(|statement| statement.id).collect())
}

#[test]
fn a_view_of_a_state_file_shows_what_each_set_of_changes_left() {
	let mut world = World::new("view of a state file");
	let (mut laptop, mut desk) = (Device::of(0), Device::of(1));
	let docs = world.folder(&mut laptop, "docs", world.top());
	let notes = world.file(&mut laptop, "notes.md", docs);
	sync(&mut laptop, &mut desk);
	world.rename(&mut laptop, notes, "plan.md");
	world.edit(&mut laptop, notes, "the laptop's");
	world.edit(&mut desk, notes, "the desk's");
	world.move_to(&mut desk, notes, world.top());
	world.delete(&mut desk, docs);
	sync(&mut laptop, &mut desk);
	world.restore(&mut laptop, docs);
	world.edit(&mut laptop, notes, "both");

	let directory = empty_directory(env!("CARGO_TARGET_TMPDIR"), "view of a state file");
	let mut rng = TestRng::new("view of a state file, its key");
	let made = MemoryChanges::default();
	for (number, change) in world.changes.iter().enumerate() {
		let id = *World::id(number).hash();
		match change.restates {
			None => made.add(id, change.at, &change.operations),
			Some(source) => {
				made.add(id, change.at, []);
				made.state_again(id, world.changes[source].at, &change.operations);
			}
		}
	}
	let path = directory.join("state.sqlite");
	let file = StateFile::open(&path, &rng.key(), Arc::new(made), rng);
	let mut stored = State::in_storage(file.expect("makes a state file"));
	let every: Vec<usize> = (0..world.changes.len()).collect();
	stored.storage_mut().begin().expect("begins");
	(world.apply_in_order(&mut stored, &laptop, &every)).expect("applies");
	stored.storage().commit().expect("commits");
	let here = Stored(world.here(&laptop));
	for first in 0..=every.len() {
		let some = &every[..first];
		let left = world.state_in_order(&laptop, some);
		let ids: BTreeSet<ChangeId> = some.iter().map(|&number| World::id(number)).collect();
		let holds = |change: ChangeId| Ok::<_, StoreError>(ids.contains(&change));
		let view = State::in_storage(View::new(&stored, &here, holds));
		for entity in [docs, notes] {
			for field in [fields::NAME, PARENT_FOLDER, CONTENT, fields::DELETED] {
				let of = (entity, &field);
				let shown = current(&view, of).expect("reads");
				assert_eq!(shown, current(&left, of).infallible(), "{first}: {field}");
			}
		}
	}
}
