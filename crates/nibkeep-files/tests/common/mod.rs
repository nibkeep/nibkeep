//! A space whose devices record changes about files and folders, apart or in step.

use std::collections::BTreeSet;
use std::convert::Infallible;

use nibkeep_base::{ChangeId, EntityId, Hash, SpaceId, StatementId};
use nibkeep_files::{Changes, Contents, Folders, top};
use nibkeep_model::storage::{Infallibly as _, Origin};
use nibkeep_model::{
	FieldName, Name, Operation, Qualifiers, State, Statement, TypeName, Value, fields, migration,
};
use nibkeep_std::{CONTENT, FILE, FOLDER, PARENT_FOLDER};
use nibkeep_testkit::TestRng;
use nibkeep_time::Timestamp;

/// The paths of a folder that holds nothing.
pub(crate) const NOTHING: [&str; 0] = [];

/// A change, with the operations of its payload.
pub(crate) struct Change {
	pub(crate) at: Timestamp,
	/// The changes it builds on, all the way down, by their numbers.
	pub(crate) built_on: BTreeSet<usize>,
	pub(crate) operations: Vec<Operation>,
	/// The change that it purges, some of whose statements it states again.
	pub(crate) restates: Option<usize>,
}

/// Every change of a space, whichever device made it.
pub(crate) struct World {
	pub(crate) space: SpaceId,
	pub(crate) changes: Vec<Change>,
	rng: TestRng,
	/// How far apart a device's changes are: 0 for all at one time.
	pub(crate) tick: u64,
}

/// A device: the changes it holds, by their numbers.
#[derive(Clone, Default)]
pub(crate) struct Device(pub(crate) BTreeSet<usize>);

impl World {
	pub(crate) fn new(seed: &str) -> Self {
		let mut rng = TestRng::new(seed);
		Self {
			space: rng.space_id(),
			changes: Vec::new(),
			rng,
			tick: 1,
		}
	}

	pub(crate) fn top(&self) -> EntityId {
		top(self.space)
	}

	/// The ID of a change.
	pub(crate) fn id(number: usize) -> ChangeId {
		ChangeId::from_hash(Hash::of(&number.to_be_bytes()))
	}

	/// Records a change on a device, which builds on all that it holds.
	pub(crate) fn record(&mut self, on: &mut Device, operations: Vec<Operation>) -> usize {
		let latest = on.0.iter().map(|&n| self.changes[n].at.millis()).max();
		self.record_at(on, latest.unwrap_or(1000) + self.tick, operations)
	}

	pub(crate) fn record_at(
		&mut self,
		on: &mut Device,
		millis: u64,
		operations: Vec<Operation>,
	) -> usize {
		let number = self.changes.len();
		self.changes.push(Change {
			at: Timestamp::new(millis, 0),
			built_on: on.0.clone(),
			operations,
			restates: None,
		});
		on.0.insert(number);
		number
	}

	/// The state of the changes that a device holds, as a log builds it.
	pub(crate) fn state(&self, of: &Device) -> State {
		self.state_in_order(&of.0.iter().copied().collect::<Vec<_>>())
	}

	/// The state of these changes, applied in this order.
	pub(crate) fn state_in_order(&self, changes: &[usize]) -> State {
		let mut state = State::new();
		let purged: BTreeSet<usize> = changes
			.iter()
			.filter_map(|&n| self.changes[n].restates)
			.collect();
		for &n in changes {
			if purged.contains(&n) {
				continue;
			}
			let change = &self.changes[n];
			let hash = Some(*Self::id(n).hash());
			let origin = match change.restates {
				Some(source) => Origin::restated(self.changes[source].at, change.at, hash),
				None => Origin::new(change.at, hash),
			};
			for operation in &change.operations {
				state.apply_from(operation, origin).infallible();
			}
		}
		state
	}

	/// What a folder holds, as a device has it.
	pub(crate) fn contents(&self, of: &Device, folder: EntityId) -> Contents {
		let state = self.state(of);
		let folders = Folders::read(&state, self.space, self).infallible();
		folders.contents(folder).infallible()
	}

	/// The paths of everything in the space that a device shows, folders with a `/` after.
	pub(crate) fn paths(&self, of: &Device) -> Vec<String> {
		listed(&self.contents(of, self.top()))
	}

	/// The home of something, as a device has it.
	pub(crate) fn home(&self, of: &Device, entity: EntityId) -> EntityId {
		let state = self.state(of);
		let folders = Folders::read(&state, self.space, self).infallible();
		folders.home(entity).infallible()
	}

	/// The statement that `entity`'s `field` has `value`.
	pub(crate) fn statement(
		&mut self,
		entity: EntityId,
		field: FieldName,
		value: Value,
	) -> Statement {
		Statement::new(self.rng.statement_id(), entity, field, value)
	}

	pub(crate) fn entity(&mut self) -> EntityId {
		self.rng.entity_id()
	}

	/// The statements of an entity's field that a device holds and nothing superseded.
	pub(crate) fn current(
		&self,
		on: &Device,
		entity: EntityId,
		field: &FieldName,
	) -> Vec<StatementId> {
		let state = self.state(on);
		let current = state.current(entity, field).infallible();
		current.iter().map(|statement| statement.id).collect()
	}

	/// Makes something of a type, with a name, in a folder.
	pub(crate) fn make(
		&mut self,
		on: &mut Device,
		kind: &TypeName,
		name: &str,
		home: EntityId,
	) -> EntityId {
		let entity = self.entity();
		let mut said = vec![
			(fields::TYPE, Value::Text(kind.to_string())),
			(fields::NAME, Value::Name(Name::new(name))),
			(PARENT_FOLDER, Value::Reference(home)),
		];
		if *kind == FILE {
			said.push((CONTENT, content(name)));
		}
		let operations = said
			.into_iter()
			.map(|(field, value)| Operation::assert(self.statement(entity, field, value)))
			.collect();
		self.record(on, operations);
		entity
	}

	pub(crate) fn folder(&mut self, on: &mut Device, name: &str, home: EntityId) -> EntityId {
		self.make(on, &FOLDER, name, home)
	}

	pub(crate) fn file(&mut self, on: &mut Device, name: &str, home: EntityId) -> EntityId {
		self.make(on, &FILE, name, home)
	}

	/// Sets a field to a value, in place of what the device holds of it.
	pub(crate) fn put(
		&mut self,
		on: &mut Device,
		entity: EntityId,
		field: FieldName,
		value: Value,
	) -> usize {
		let current = self.current(on, entity, &field);
		let statement = self.statement(entity, field, value);
		self.record(on, vec![Operation::replace(statement, current)])
	}

	pub(crate) fn move_to(&mut self, on: &mut Device, entity: EntityId, home: EntityId) -> usize {
		self.put(on, entity, PARENT_FOLDER, Value::Reference(home))
	}

	pub(crate) fn rename(&mut self, on: &mut Device, entity: EntityId, name: &str) -> usize {
		self.put(on, entity, fields::NAME, Value::Name(Name::new(name)))
	}

	pub(crate) fn edit(&mut self, on: &mut Device, entity: EntityId, text: &str) -> usize {
		self.put(on, entity, CONTENT, content(text))
	}

	pub(crate) fn delete(&mut self, on: &mut Device, entity: EntityId) -> usize {
		self.put(on, entity, fields::DELETED, Value::Boolean(true))
	}

	pub(crate) fn restore(&mut self, on: &mut Device, entity: EntityId) -> usize {
		let deletions = self.current(on, entity, &fields::DELETED);
		self.record(on, vec![Operation::retract(entity, deletions)])
	}

	/// Purges a change that a device holds, but states again its statements of these fields.
	pub(crate) fn purge(&mut self, on: &mut Device, change: usize, keep: &[FieldName]) -> usize {
		let operations = self.changes[change]
			.operations
			.iter()
			.filter(|operation| match operation {
				Operation::Assert { statement, .. } => keep.contains(&statement.field),
				_ => false,
			})
			.cloned()
			.collect();
		let purge = self.record(on, operations);
		self.changes[purge].restates = Some(change);
		purge
	}

	/// A statement with the note that a migration wrote it from others.
	pub(crate) fn migrated(
		&mut self,
		entity: EntityId,
		field: FieldName,
		value: Value,
		from: &[StatementId],
	) -> Statement {
		let name = "std.trees-to-folders".parse().expect("a migration's name");
		let note = migration::note(&name, from.iter().copied()).expect("replaces some");
		self.statement(entity, field, value)
			.with_qualifiers(Qualifiers::new().with(fields::MIGRATED_FROM, note))
	}
}

impl Changes for World {
	type Error = Infallible;

	fn builds_on(&self, later: ChangeId, earlier: ChangeId) -> Result<bool, Infallible> {
		let number = |id| (0..self.changes.len()).find(|&n| Self::id(n) == id);
		Ok(match (number(later), number(earlier)) {
			(Some(later), Some(earlier)) => {
				later == earlier || self.changes[later].built_on.contains(&earlier)
			}
			_ => false,
		})
	}

	fn restated_from(
		&self,
		purge: ChangeId,
		_: StatementId,
	) -> Result<Option<ChangeId>, Infallible> {
		let number = (0..self.changes.len()).find(|&n| Self::id(n) == purge);
		Ok(number.and_then(|n| self.changes[n].restates.map(Self::id)))
	}
}

/// The content that a text is.
pub(crate) fn content(text: &str) -> Value {
	Value::content(Hash::of(text.as_bytes()))
}

/// Gives each of two devices what the other holds.
pub(crate) fn sync(one: &mut Device, other: &mut Device) {
	one.0.extend(&other.0);
	other.0.clone_from(&one.0);
}

/// The paths of what a folder holds, once for all the folders shown as one, with a `/`
/// after, and once for each file.
pub(crate) fn listed(contents: &Contents) -> Vec<String> {
	let mut listed = Vec::new();
	for (path, at) in &contents.paths {
		if !at.folders.is_empty() {
			listed.push(format!("{path}/"));
		}
		listed.extend(at.files.iter().map(|_| path.clone()));
	}
	listed
}
