//! A space whose devices record changes about files and folders, apart or in step.

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;

use nibkeep_base::{ChangeId, EntityId, Hash, SpaceId, StatementId};
use nibkeep_files::{
	AtPath, Changes, Contents, Folders, Kind, Listing, Start, View, start_of, top,
};
use nibkeep_model::storage::{Infallibly as _, Kept, Origin, Statements};
use nibkeep_model::{
	FieldName, Name, Operation, Qualifiers, State, Statement, TypeName, Value, fields, migration,
};
use nibkeep_std::{CONTENT, FILE, FOLDER, IN_FOLDER, LOGIN, PARENT_FOLDER};
use nibkeep_testkit::TestRng;
use nibkeep_time::Timestamp;

/// The paths of a folder that holds nothing.
pub(crate) const NOTHING: [&str; 0] = [];

/// A change, with the operations of its payload.
pub(crate) struct Change {
	/// The device that made it.
	pub(crate) who: usize,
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
	/// The number of each change, by its ID.
	numbers: BTreeMap<ChangeId, usize>,
	rng: TestRng,
	/// How far apart a device's changes are: 0 for all at one time.
	pub(crate) tick: u64,
}

/// A device, with the changes it holds, by their numbers.
#[derive(Clone, Default)]
pub(crate) struct Device {
	/// Its number, by which the changes it makes are its own.
	pub(crate) who: usize,
	pub(crate) holds: BTreeSet<usize>,
	/// The changes it holds whose payloads have yet to arrive.
	pub(crate) awaits: BTreeSet<usize>,
}

impl Device {
	pub(crate) fn of(who: usize) -> Self {
		Self {
			who,
			..Self::default()
		}
	}
}

/// What the log of a device answers.
pub(crate) struct Here<'a> {
	world: &'a World,
	device: &'a Device,
}

impl World {
	pub(crate) fn new(seed: &str) -> Self {
		let mut rng = TestRng::new(seed);
		Self {
			space: rng.space_id(),
			changes: Vec::new(),
			numbers: BTreeMap::new(),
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
		let latest = on.holds.iter().map(|&n| self.changes[n].at.millis()).max();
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
			who: on.who,
			at: Timestamp::new(millis, 0),
			built_on: on.holds.clone(),
			operations,
			restates: None,
		});
		self.numbers.insert(Self::id(number), number);
		on.holds.insert(number);
		number
	}

	/// What the log of a device answers.
	pub(crate) fn here<'a>(&'a self, device: &'a Device) -> Here<'a> {
		Here {
			world: self,
			device,
		}
	}

	/// The state of the changes that a device holds, as a log builds it.
	pub(crate) fn state(&self, of: &Device) -> State {
		let changes: Vec<usize> = of.holds.difference(&of.awaits).copied().collect();
		self.state_in_order(of, &changes)
	}

	/// The state of these changes of a device, applied in this order. What a purge that it
	/// holds states again counts with the change it came from.
	pub(crate) fn state_in_order(&self, of: &Device, changes: &[usize]) -> State {
		let mut state = State::new();
		self.apply_in_order(&mut state, of, changes).infallible();
		state
	}

	/// Applies these changes of a device to a state, in this order, as
	/// [`World::state_in_order`] says.
	pub(crate) fn apply_in_order<S: Statements>(
		&self,
		state: &mut State<S>,
		of: &Device,
		changes: &[usize],
	) -> Result<(), S::Error> {
		let purged = |n: usize| {
			let mut held = of.holds.iter().copied();
			held.find(|&purge| self.changes[purge].restates == Some(n))
		};
		for &n in changes {
			if self.changes[n].restates.is_some() {
				continue;
			}
			let n = purged(n).unwrap_or(n);
			let change = &self.changes[n];
			let hash = Some(*Self::id(n).hash());
			let origin = match change.restates {
				Some(source) => Origin::restated(self.changes[source].at, change.at, hash),
				None => Origin::new(change.at, hash),
			};
			for operation in &change.operations {
				state.apply_from(operation, origin)?;
			}
		}
		Ok(())
	}

	/// What a folder holds, as a device has it.
	pub(crate) fn contents(&self, of: &Device, folder: EntityId) -> Contents {
		self.contents_of(of, &of.holds, folder)
	}

	/// What a folder holds, as some of the changes of a device have it.
	pub(crate) fn contents_of(
		&self,
		of: &Device,
		changes: &BTreeSet<usize>,
		folder: EntityId,
	) -> Contents {
		let in_order: Vec<usize> = changes.difference(&of.awaits).copied().collect();
		let state = self.state_in_order(of, &in_order);
		let here = self.here(of);
		let folders = Folders::read(&state, self.space, &here).infallible();
		let contents = folders.contents(folder).infallible();
		// So does a reader that keeps what it reads, as the library's does.
		for kept in [
			Kept::of_current(state.storage()),
			Kept::of_all(state.storage()),
		] {
			let state = State::in_storage(kept);
			let folders = Folders::read(&state, self.space, &here).infallible();
			assert_eq!(folders.contents(folder).infallible(), contents);
		}
		// The state of all that the device holds shows the same, seen as these changes leave it.
		let all = self.state(of);
		let holds = |change: ChangeId| {
			let number = self.numbers.get(&change).copied();
			Ok(number.is_some_and(|number| changes.contains(&number)))
		};
		let view = State::in_storage(View::new(&all, &here, holds));
		let folders = Folders::read(&view, self.space, &here).infallible();
		assert_eq!(folders.contents(folder).infallible(), contents);
		check_listing(&folders.listing(folder).infallible(), &contents);
		contents
	}

	/// The paths of everything in the space that a device shows, folders with a `/` after.
	pub(crate) fn paths(&self, of: &Device) -> Vec<String> {
		listed(&self.contents(of, self.top()))
	}

	/// The folder at a path from the top, as a device has it.
	pub(crate) fn folder_at(&self, of: &Device, path: &str) -> Option<EntityId> {
		let state = self.state(of);
		let here = self.here(of);
		let folders = Folders::read(&state, self.space, &here).infallible();
		folders.folder_at(path).infallible()
	}

	/// The folders that a device shows, with their paths from the top.
	pub(crate) fn folder_paths(&self, of: &Device) -> BTreeMap<EntityId, Option<String>> {
		let state = self.state(of);
		let here = self.here(of);
		let folders = Folders::read(&state, self.space, &here).infallible();
		folders.folder_paths().infallible()
	}

	/// The home of something, as a device has it.
	pub(crate) fn home(&self, of: &Device, entity: EntityId) -> EntityId {
		let state = self.state(of);
		let here = self.here(of);
		let folders = Folders::read(&state, self.space, &here).infallible();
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

	/// Makes a login in a folder, a record that has no home.
	pub(crate) fn login(&mut self, on: &mut Device, folder: EntityId) -> EntityId {
		let login = self.entity();
		let operations = [
			(fields::TYPE, Value::Text(LOGIN.to_string())),
			(IN_FOLDER, Value::Reference(folder)),
		]
		.map(|(field, value)| Operation::assert(self.statement(login, field, value)));
		self.record(on, operations.into());
		login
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
		let name = "std.one-home".parse().expect("a migration's name");
		let note = migration::note(&name, from.iter().copied()).expect("replaces some");
		self.statement(entity, field, value)
			.with_qualifiers(Qualifiers::new().with(fields::MIGRATED_FROM, note))
	}
}

impl Changes for Here<'_> {
	type Error = Infallible;

	fn builds_on(&self, later: ChangeId, earlier: ChangeId) -> Result<bool, Infallible> {
		Ok(match (self.number(later), self.number(earlier)) {
			(Some(later), Some(earlier)) => {
				later == earlier || self.world.changes[later].built_on.contains(&earlier)
			}
			_ => false,
		})
	}

	fn restated_from(
		&self,
		purge: ChangeId,
		_: StatementId,
	) -> Result<Option<ChangeId>, Infallible> {
		let purge = self.number(purge);
		Ok(purge.and_then(|n| self.world.changes[n].restates.map(World::id)))
	}

	fn removal_restated_from(
		&self,
		purge: ChangeId,
		statement: StatementId,
	) -> Result<Option<ChangeId>, Infallible> {
		self.restated_from(purge, statement)
	}

	fn next_of_author(
		&self,
		change: ChangeId,
		at_most: usize,
	) -> Result<Vec<ChangeId>, Infallible> {
		let Some(change) = self.number(change) else {
			return Ok(Vec::new());
		};
		// No two changes of one device share a time but where a test has them all at one.
		let order = |n: usize| (self.world.changes[n].at, n);
		let author = self.world.changes[change].who;
		let mut next: Vec<usize> = self
			.device
			.holds
			.iter()
			.copied()
			.filter(|&n| self.world.changes[n].who == author && order(n) > order(change))
			.collect();
		next.sort_by_key(|&n| order(n));
		next.truncate(at_most);
		Ok(next.into_iter().map(World::id).collect())
	}

	fn starting(&self, start: Start) -> Result<Vec<ChangeId>, Infallible> {
		let held = self.device.holds.iter().map(|&n| World::id(n));
		Ok(held.filter(|&id| start_of(id) == start).collect())
	}

	fn is_awaited(&self, change: ChangeId) -> Result<bool, Infallible> {
		Ok(self
			.number(change)
			.is_none_or(|n| self.device.awaits.contains(&n)))
	}
}

impl Here<'_> {
	/// The number of a change that the device holds.
	fn number(&self, id: ChangeId) -> Option<usize> {
		let number = self.world.numbers.get(&id).copied();
		number.filter(|n| self.device.holds.contains(n))
	}
}

/// The content that a text is.
pub(crate) fn content(text: &str) -> Value {
	Value::content(Hash::of(text.as_bytes()))
}

/// Gives each of two devices what the other holds.
pub(crate) fn sync(one: &mut Device, other: &mut Device) {
	one.holds.extend(&other.holds);
	other.holds.clone_from(&one.holds);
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

/// Checks that a folder lists what its contents say is in it, and how much is in the folders
/// there.
pub(crate) fn check_listing(listing: &Listing, contents: &Contents) {
	assert_eq!(listing.folders, contents.folders);
	assert_eq!(listing.deleted, contents.deleted);
	let held = if contents.deleted {
		&contents.taken
	} else {
		&contents.paths
	};
	let own: BTreeMap<&String, &AtPath> = held
		.iter()
		.filter(|(path, _)| !path.contains('/'))
		.collect();
	assert_eq!(listing.names.iter().collect::<BTreeMap<_, _>>(), own);
	let of_records = (contents.of_records.iter()).filter(|path| !path.contains('/'));
	assert_eq!(
		listing.of_records.iter().collect::<Vec<_>>(),
		of_records.collect::<Vec<_>>()
	);
	for (path, at) in own {
		// What has no path is in `apart`, which does not say in which folder it is.
		let below = held
			.iter()
			.filter_map(|(other, at)| Some((other.strip_prefix(path)?.strip_prefix('/')?, at)));
		let (mut folders, mut others) = (0, 0);
		for (name, at) in below {
			if !name.contains('/') {
				folders += at.folders.len();
				others += at.files.len();
			}
		}
		let inside = |is_folder: bool| -> usize {
			(at.folders.iter())
				.flat_map(|folder| &listing.inside[folder])
				.filter(|(kind, _)| (**kind == Kind::Folder) == is_folder)
				.map(|(_, count)| count)
				.sum()
		};
		if contents.apart.is_empty() {
			assert_eq!((inside(true), inside(false)), (folders, others), "{path}");
		} else {
			assert!(inside(true) >= folders && inside(false) >= others, "{path}");
		}
	}
}
