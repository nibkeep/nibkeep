//! Commits: when one is whole, and the state it names, whatever a device holds besides.

use std::collections::{BTreeMap, BTreeSet};

use nibkeep_base::{ChangeId, EntityId};
use nibkeep_files::{ChangeSet, Commits, Folders, name_of_change};
use nibkeep_model::storage::Infallibly as _;
use nibkeep_model::{Name, Operation, Value, fields};
use nibkeep_std::{
	BUILDS_ON, CONTENT, FILE, IN_TREE, PARENT_FOLDER, PARTS, REVISION, REVISION_OF, UP_TO,
};

use crate::common::{Device, NOTHING, World, content, listed, sync};

/// What a commit says it builds on.
#[derive(Clone, Debug, Default)]
struct On {
	up_to: BTreeSet<usize>,
	commits: BTreeSet<usize>,
}

impl World {
	/// Commits a state of the whole space, with so many parts to follow.
	fn commit(&mut self, on: &mut Device, builds_on: &On, parts: i64) -> usize {
		let revision = self.entity();
		let mut said = vec![
			(fields::TYPE, Value::Text(REVISION.to_string())),
			(REVISION_OF, Value::Reference(self.top())),
			(PARTS, Value::Integer(parts)),
		];
		for (field, changes) in [(BUILDS_ON, &builds_on.commits), (UP_TO, &builds_on.up_to)] {
			said.extend(
				changes
					.iter()
					.map(|&n| (field.clone(), name_of_change(Self::id(n)))),
			);
		}
		let operations = said
			.into_iter()
			.map(|(field, value)| Operation::assert(self.statement(revision, field, value)))
			.collect();
		self.record(on, operations)
	}

	/// The entity that a change made.
	fn made(&self, change: usize) -> EntityId {
		self.changes[change].operations[0]
			.entity()
			.expect("an entity")
	}

	/// Says on a commit that so many of its parts are enough.
	fn take(&mut self, on: &mut Device, commit: usize, parts: i64) -> usize {
		let commit = self.made(commit);
		let enough = self.statement(commit, PARTS, Value::Integer(parts));
		self.record(on, vec![Operation::assert(enough)])
	}

	/// The changes of a device that a set holds.
	fn of_set(&self, of: &Device, set: &ChangeSet) -> BTreeSet<usize> {
		let here = self.here(of);
		of.holds
			.iter()
			.copied()
			.filter(|&n| set.contains(Self::id(n), &here).infallible())
			.collect()
	}

	/// The changes of a device that it shows.
	fn shown(&self, of: &Device) -> BTreeSet<usize> {
		let state = self.state(of);
		let here = self.here(of);
		let commits = Commits::read(&state, &here).infallible();
		let hidden = commits.not_shown().infallible();
		// What all its last changes build on shows the same.
		let set = commits.shown(self.heads(of)).infallible();
		assert_eq!(set.without, hidden);
		let shown = self.of_set(of, &set);
		let hides = |n: &usize| hidden.contains(&Self::id(*n));
		assert!(of.holds.iter().all(|n| shown.contains(n) != hides(n)));
		shown
	}

	/// The changes of a device that no other builds on.
	fn heads(&self, of: &Device) -> BTreeSet<ChangeId> {
		of.holds
			.iter()
			.filter(|n| {
				!of.holds
					.iter()
					.any(|later| self.changes[*later].built_on.contains(n))
			})
			.map(|&n| Self::id(n))
			.collect()
	}

	/// The state that a commit names, as a device has it.
	fn state_named(&self, of: &Device, commit: usize) -> BTreeSet<usize> {
		let state = self.state(of);
		let here = self.here(of);
		let commits = Commits::read(&state, &here).infallible();
		self.of_set(of, &commits.state_of(Self::id(commit)).infallible())
	}

	/// The paths that these changes give.
	fn paths_of(&self, of: &Device, changes: &BTreeSet<usize>) -> Vec<String> {
		listed(&self.contents_of(of, changes, self.top()))
	}

	fn paths_shown(&self, of: &Device) -> Vec<String> {
		self.paths_of(of, &self.shown(of))
	}
}

#[test]
fn a_commit_names_the_state_its_folder_had() {
	let mut world = World::new("a state");
	let (mut laptop, mut desktop) = (Device::of(0), Device::of(1));
	let top = world.top();
	let first = world.commit(&mut laptop, &On::default(), 2);
	let a = world.folder(&mut laptop, "a", top);
	let file = world.file(&mut laptop, "file", a);
	sync(&mut laptop, &mut desktop);
	let second = world.commit(&mut desktop, &On::default(), 1);
	world.rename(&mut desktop, file, "renamed");
	let empty = world.commit(&mut desktop, &On::default(), 0);
	world.delete(&mut desktop, a);
	sync(&mut laptop, &mut desktop);
	for (commit, holds) in [
		(first, ["a/", "a/file"].as_slice()),
		(second, &["a/", "a/renamed"]),
		(empty, &["a/", "a/renamed"]),
	] {
		let state = world.state_named(&laptop, commit);
		assert!(state.contains(&commit));
		assert_eq!(world.paths_of(&laptop, &state), holds);
	}
	assert_eq!(world.paths_shown(&laptop), NOTHING);
	let state = world.state(&laptop);
	let here = world.here(&laptop);
	let commits = Commits::read(&state, &here).infallible();
	let made: Vec<ChangeId> = commits.all().iter().map(|commit| commit.change).collect();
	assert_eq!(made, [first, second, empty].map(World::id));
	assert_eq!(commits.all()[0].entity, world.made(first));
	assert_eq!(commits.all()[0].of, top);
	// A change that made no commit names no state.
	let other = commits.state_of(World::id(first + 1)).infallible();
	assert_eq!(other, ChangeSet::default());
}

#[test]
fn a_commit_shows_nothing_until_all_of_it_is_here() {
	let mut world = World::new("until whole");
	let (mut laptop, mut desktop) = (Device::of(0), Device::of(1));
	let top = world.top();
	let file = world.file(&mut laptop, "file", top);
	sync(&mut laptop, &mut desktop);
	let commit = world.commit(&mut laptop, &On::default(), 3);
	world.rename(&mut laptop, file, "renamed");
	let a = world.folder(&mut laptop, "a", top);
	world.move_to(&mut laptop, file, a);
	world.file(&mut laptop, "later", top);
	for change in commit..commit + 3 {
		desktop.holds.insert(change);
		assert_eq!(world.paths_shown(&desktop), ["file"]);
	}
	desktop.holds.insert(commit + 3);
	assert_eq!(world.paths_shown(&desktop), ["a/", "a/renamed"]);
	sync(&mut laptop, &mut desktop);
	assert_eq!(world.paths_shown(&desktop), ["a/", "a/renamed", "later"]);
	// A part whose payload has yet to come is as one that is not here.
	desktop.awaits.insert(commit + 2);
	assert_eq!(world.paths_shown(&desktop), ["file", "later"]);
}

#[test]
fn a_device_names_the_commits_it_holds_in_part() {
	let mut world = World::new("named in part");
	let (mut laptop, mut desktop) = (Device::of(0), Device::of(1));
	let top = world.top();
	let whole = world.commit(&mut laptop, &On::default(), 1);
	world.file(&mut laptop, "whole", top);
	let cut_short = world.commit(&mut laptop, &On::default(), 3);
	for name in ["one", "two", "three"] {
		world.file(&mut laptop, name, top);
	}
	sync(&mut laptop, &mut desktop);
	let not_whole = |world: &World, device: &Device| -> Vec<(ChangeId, usize)> {
		let state = world.state(device);
		let here = world.here(device);
		let commits = Commits::read(&state, &here).infallible();
		let found = commits.not_whole().infallible();
		found
			.into_iter()
			.map(|(commit, here)| (commit.change, here))
			.collect()
	};
	assert_eq!(not_whole(&world, &desktop), []);
	desktop.holds.remove(&(cut_short + 3));
	assert_eq!(not_whole(&world, &desktop), [(World::id(cut_short), 2)]);
	// Whether a commit has all its parts, read of its entity alone.
	let has_all = |world: &World, device: &Device, commit: usize| {
		let state = world.state(device);
		let here = world.here(device);
		let commits = Commits::of(&state, &here, [world.made(commit)]).infallible();
		assert_eq!(commits.all().len(), 1);
		let commit = commits.get(World::id(commit)).expect("the commit");
		commits.has_all_parts(commit).infallible()
	};
	assert!(has_all(&world, &desktop, whole));
	assert!(!has_all(&world, &desktop, cut_short));
	assert!(has_all(&world, &laptop, cut_short));
	laptop.awaits.insert(cut_short + 1);
	assert!(!has_all(&world, &laptop, cut_short));
	laptop.awaits.clear();
	// In a smaller set, a commit that is whole here may not be.
	let state = world.state(&laptop);
	let here = world.here(&laptop);
	let commits = Commits::read(&state, &here).infallible();
	let hidden = |without: usize| {
		let holds = |change| Ok(change != World::id(without));
		commits.not_shown_in(holds).infallible()
	};
	assert_eq!(
		hidden(cut_short + 2),
		[cut_short + 1, cut_short + 3].map(World::id).into()
	);
	assert_eq!(hidden(whole + 1), BTreeSet::new());
	// Without the commit itself, its parts are changes as any other.
	assert_eq!(hidden(cut_short), BTreeSet::new());
	// Taken in part, it is whole, though the rest may still come.
	world.take(&mut desktop, cut_short, 2);
	assert_eq!(not_whole(&world, &desktop), []);
	assert!(!has_all(&world, &desktop, cut_short));
}

#[test]
fn a_person_takes_a_commit_in_part() {
	let mut world = World::new("in part");
	let (mut laptop, mut desktop) = (Device::of(0), Device::of(1));
	let top = world.top();
	let commit = world.commit(&mut laptop, &On::default(), 3);
	for name in ["one", "two", "three"] {
		world.file(&mut laptop, name, top);
	}
	desktop.holds.extend(commit..commit + 3);
	// Neither more parts than are here, nor more than there are, are enough.
	world.take(&mut desktop, commit, 5);
	world.take(&mut desktop, commit, 3);
	assert_eq!(world.paths_shown(&desktop), NOTHING);
	let before = world.commit(&mut desktop, &On::default(), 0);
	world.take(&mut desktop, commit, 2);
	assert_eq!(world.paths_shown(&desktop), ["one", "two"]);
	let after = world.commit(&mut desktop, &On::default(), 0);
	// Once the rest comes, all of it shows, but each state stays what it was.
	sync(&mut laptop, &mut desktop);
	for device in [&laptop, &desktop] {
		assert_eq!(world.paths_shown(device), ["one", "three", "two"]);
		let state = world.state_named(device, before);
		assert_eq!(world.paths_of(device, &state), NOTHING);
		let state = world.state_named(device, after);
		assert_eq!(world.paths_of(device, &state), ["one", "two"]);
	}
}

#[test]
fn a_commit_leaves_out_what_its_folder_did_not_show() {
	let mut world = World::new("not shown");
	let (mut laptop, mut desktop) = (Device::of(0), Device::of(1));
	let top = world.top();
	world.file(&mut laptop, "pulled", top);
	sync(&mut laptop, &mut desktop);
	let pulled = 0;
	world.file(&mut laptop, "not pulled", top);
	sync(&mut laptop, &mut desktop);
	let on = On {
		up_to: [pulled].into(),
		..On::default()
	};
	let first = world.commit(&mut desktop, &on, 1);
	world.file(&mut desktop, "first", top);
	let on = On {
		commits: [first].into(),
		..On::default()
	};
	let second = world.commit(&mut desktop, &on, 1);
	world.file(&mut desktop, "second", top);
	let state = world.state_named(&desktop, second);
	assert_eq!(
		world.paths_of(&desktop, &state),
		["first", "pulled", "second"]
	);
	assert_eq!(world.paths_shown(&desktop).len(), 4);
}

#[test]
fn sets_joined_hold_what_either_holds() {
	let mut world = World::new("joined");
	let mut laptop = Device::of(0);
	let top = world.top();
	let commit = world.commit(&mut laptop, &On::default(), 3);
	for name in ["one", "two", "three"] {
		world.file(&mut laptop, name, top);
	}
	let state = world.state(&laptop);
	let here = world.here(&laptop);
	let commits = Commits::read(&state, &here).infallible();
	let shown = |change: usize| commits.shown([World::id(change)].into()).infallible();
	let [none, one, two, all] = [0, 1, 2, 3].map(|parts| shown(commit + parts));
	let whole: BTreeSet<usize> = (commit..=commit + 3).collect();
	for (first, second, holds) in [
		(&two, &all, &whole),
		(&all, &two, &whole),
		(&one, &two, &[commit].into()),
		(&two, &none, &[commit].into()),
		(&ChangeSet::default(), &two, &[commit].into()),
	] {
		let mut joined = first.clone();
		joined.join(second.clone(), &here).infallible();
		assert_eq!(world.of_set(&laptop, &joined), *holds);
	}
	// A part that is in one of them by itself is in both together.
	let mut joined = two.clone();
	let by_itself = ChangeSet {
		with: [World::id(commit + 2)].into(),
		..ChangeSet::default()
	};
	joined.join(by_itself, &here).infallible();
	assert_eq!(world.of_set(&laptop, &joined), [commit, commit + 2].into());
}

#[test]
fn only_what_the_change_of_a_commit_says_counts() {
	let mut world = World::new("said later");
	let (mut laptop, mut infected) = (Device::of(0), Device::of(1));
	let top = world.top();
	let a = world.folder(&mut laptop, "a", top);
	let commit = world.commit(&mut laptop, &On::default(), 1);
	world.file(&mut laptop, "file", a);
	sync(&mut laptop, &mut infected);
	let (state, paths) = (
		world.state_named(&laptop, commit),
		world.paths_shown(&laptop),
	);
	let revision = world.made(commit);
	for (field, value) in [
		(REVISION_OF, Value::Reference(a)),
		(PARTS, Value::Integer(100)),
		(PARTS, Value::Integer(-1)),
		(UP_TO, name_of_change(World::id(0))),
		(BUILDS_ON, name_of_change(World::id(0))),
	] {
		world.put(&mut infected, revision, field, value);
	}
	// Nor does saying that the entity is a commit make another of it that hides anything of
	// the first.
	let kind = world.statement(revision, fields::TYPE, Value::Text(REVISION.to_string()));
	let of = world.statement(revision, REVISION_OF, Value::Reference(top));
	let parts = world.statement(revision, PARTS, Value::Integer(100));
	let operations = [kind, of, parts].map(Operation::assert);
	world.record(&mut infected, operations.into());
	sync(&mut laptop, &mut infected);
	assert_eq!(world.state_named(&laptop, commit), state);
	assert_eq!(world.paths_shown(&laptop), paths);
}

#[test]
fn a_commit_names_only_what_it_builds_on() {
	let mut world = World::new("only before");
	let (mut laptop, mut infected) = (Device::of(0), Device::of(1));
	let top = world.top();
	let start = world.commit(&mut infected, &On::default(), 0);
	let apart = world.commit(&mut laptop, &On::default(), 1);
	world.file(&mut laptop, "apart", top);
	let itself = world.changes.len();
	let on = On {
		up_to: [apart + 1, itself].into(),
		commits: [apart, itself, itself + 1].into(),
	};
	let commit = world.commit(&mut infected, &on, 0);
	let back = On {
		commits: [commit].into(),
		..On::default()
	};
	let last = world.commit(&mut infected, &back, -1);
	sync(&mut laptop, &mut infected);
	assert_eq!(world.state_named(&laptop, commit), [commit].into());
	assert_eq!(world.state_named(&laptop, last), [commit, last].into());
	assert_eq!(world.state_named(&laptop, start), [start].into());
}

#[test]
fn a_commit_that_never_ends_hides_only_its_authors_changes() {
	let mut world = World::new("never ends");
	let (mut laptop, mut infected) = (Device::of(0), Device::of(1));
	let top = world.top();
	world.file(&mut infected, "before", top);
	world.commit(&mut infected, &On::default(), i64::MAX);
	world.file(&mut infected, "hidden", top);
	sync(&mut laptop, &mut infected);
	world.file(&mut laptop, "shown", top);
	sync(&mut laptop, &mut infected);
	world.commit(&mut infected, &On::default(), 0);
	assert_eq!(world.paths_shown(&infected), ["before", "shown"]);
}

#[test]
fn a_purge_leaves_a_commit_what_it_was() {
	let mut world = World::new("purged");
	let mut laptop = Device::of(0);
	let top = world.top();
	let commit = world.commit(&mut laptop, &On::default(), 2);
	world.file(&mut laptop, "one", top);
	let version = world.changes.len();
	world.file(&mut laptop, "two", top);
	world.file(&mut laptop, "three", top);
	let before = world.state_named(&laptop, commit);
	// The commit's own change, as for a password in its message, and one of its parts.
	let keep = [fields::TYPE, REVISION_OF, PARTS];
	world.purge(&mut laptop, commit, &keep);
	let keep = [fields::TYPE, fields::NAME, PARENT_FOLDER];
	world.purge(&mut laptop, version, &keep);
	let after = world.state_named(&laptop, commit);
	assert_eq!(after, before);
	assert_eq!(world.paths_of(&laptop, &after), ["one", "two"]);
	assert_eq!(world.paths_shown(&laptop), ["one", "three", "two"]);
}

#[test]
fn a_revision_of_a_tree_is_none_of_these() {
	let mut world = World::new("a tree's");
	let mut laptop = Device::of(0);
	let tree = world.entity();
	let revision = world.entity();
	let operations = [
		(fields::TYPE, Value::Text(REVISION.to_string())),
		(IN_TREE, Value::Reference(tree)),
		(PARTS, Value::Integer(5)),
	]
	.map(|(field, value)| Operation::assert(world.statement(revision, field, value)));
	world.record(&mut laptop, operations.into());
	let top = world.top();
	world.file(&mut laptop, "file", top);
	// Nor is another entity that only says what it is a revision of.
	let file = world.file(&mut laptop, "another", top);
	world.put(&mut laptop, file, REVISION_OF, Value::Reference(top));
	let state = world.state(&laptop);
	let here = world.here(&laptop);
	let commits = Commits::read(&state, &here).infallible();
	assert_eq!(commits.all(), []);
	assert_eq!(world.paths_shown(&laptop), ["another", "file"]);
}

/// Where a device keeps the space on its disk.
struct Place {
	device: Device,
	live: bool,
	/// The changes it has taken in.
	took_in: BTreeSet<usize>,
	/// What its next commit builds on.
	on: On,
	/// What a person did in it since the last commit.
	edits: Vec<Edit>,
}

/// What a person does in a folder.
#[derive(Clone, Debug)]
enum Edit {
	New(EntityId, bool, String, EntityId),
	Set(EntityId, nibkeep_model::FieldName, Value),
	Delete(EntityId),
}

/// Random histories of places, live and by commits, whose syncs are cut short.
struct Histories {
	world: World,
	/// What the next random number comes from.
	random: u64,
	places: Vec<Place>,
	/// The changes that a place had taken in when it made each change of its own.
	saw: BTreeMap<usize, BTreeSet<usize>>,
	/// Each commit, with the state it named and what its folder showed.
	named: Vec<(usize, BTreeSet<usize>, Vec<String>)>,
	/// How often a commit was here in part, was taken so, and was refused.
	in_part: usize,
	taken: usize,
	refused: usize,
}

impl Histories {
	fn pick(&mut self, of: usize) -> usize {
		self.random ^= self.random << 13;
		self.random ^= self.random >> 7;
		self.random ^= self.random << 17;
		usize::try_from((self.random >> 13) % of.max(1) as u64).expect("small")
	}

	/// The entities in a folder, itself included, as these changes have it.
	fn inside(
		&self,
		who: usize,
		changes: &BTreeSet<usize>,
		folder: EntityId,
	) -> BTreeSet<EntityId> {
		let contents = self
			.world
			.contents_of(&self.places[who].device, changes, folder);
		let mut inside = BTreeSet::from([folder]);
		for at in contents.paths.values().chain(contents.taken.values()) {
			inside.extend(&at.folders);
			inside.extend(at.files.iter().map(|(file, _)| file));
		}
		inside
	}

	/// Records operations on a place, whose folder already shows them.
	fn record(&mut self, who: usize, operations: Vec<Operation>) -> usize {
		let change = self.world.record(&mut self.places[who].device, operations);
		self.places[who].took_in.insert(change);
		let saw = self.places[who].took_in.clone();
		self.saw.insert(change, saw);
		change
	}

	/// Records an edit as the changes that a program writes, and says how many.
	fn write(&mut self, who: usize, edit: Edit) -> usize {
		let took_in = self.places[who].took_in.clone();
		let state = self.world.state_in_order(
			&self.places[who].device,
			&took_in.iter().copied().collect::<Vec<_>>(),
		);
		let replacing = |world: &mut World, entity, field: nibkeep_model::FieldName, value| {
			let current = state.current(entity, &field).infallible();
			let current: Vec<_> = current.iter().map(|statement| statement.id).collect();
			Operation::replace(world.statement(entity, field, value), current)
		};
		match edit {
			Edit::New(entity, folder, name, home) => {
				let kind = if folder { nibkeep_std::FOLDER } else { FILE };
				let mut said = vec![
					(fields::TYPE, Value::Text(kind.to_string())),
					(fields::NAME, Value::Name(Name::new(&name))),
					(PARENT_FOLDER, Value::Reference(home)),
				];
				if !folder {
					said.push((CONTENT, content(&name)));
				}
				let operations = said
					.into_iter()
					.map(|(field, value)| replacing(&mut self.world, entity, field, value))
					.collect();
				self.record(who, operations);
				1
			}
			Edit::Set(entity, field, value) => {
				let operation = replacing(&mut self.world, entity, field, value);
				self.record(who, vec![operation]);
				1
			}
			Edit::Delete(entity) => {
				let holds = self.places[who].device.holds.clone();
				let shown = self.world.shown(&self.places[who].device);
				let mine = self.inside(who, &took_in, entity);
				let mut under = mine.clone();
				under.extend(self.inside(who, &holds, entity));
				under.extend(self.inside(who, &shown, entity));
				let unseen: BTreeSet<EntityId> = holds
					.difference(&took_in)
					.flat_map(|&n| &self.world.changes[n].operations)
					.filter_map(Operation::entity)
					.collect();
				let one_by_one = !under.is_disjoint(&unseen);
				let deleted: Vec<EntityId> = if one_by_one {
					let here = self.world.here(&self.places[who].device);
					let folders = Folders::read(&state, self.world.space, &here).infallible();
					mine.into_iter()
						.filter(|inside| !folders.is_folder(*inside) && !unseen.contains(inside))
						.collect()
				} else {
					vec![entity]
				};
				for &entity in &deleted {
					let gone = replacing(
						&mut self.world,
						entity,
						fields::DELETED,
						Value::Boolean(true),
					);
					self.record(who, vec![gone]);
				}
				deleted.len()
			}
		}
	}

	/// The pass of a live place, or a pull.
	fn pull(&mut self, who: usize) {
		let shown = self.world.shown(&self.places[who].device);
		let hidden: Vec<usize> = self.places[who]
			.device
			.holds
			.difference(&shown)
			.copied()
			.collect();
		self.in_part += usize::from(!hidden.is_empty());
		if !hidden.is_empty() && self.pick(4) == 0 {
			// A person takes what is here of a commit.
			let state = self.world.state(&self.places[who].device);
			let here = self.world.here(&self.places[who].device);
			let commits = Commits::read(&state, &here).infallible();
			let part = World::id(hidden[0]);
			let commit = commits
				.all()
				.iter()
				.find(|commit| commits.parts(commit).infallible().contains(&part))
				.expect("a part of a commit");
			let entity = commit.entity;
			let parts = commits.parts(commit).infallible().len();
			let enough = Value::Integer(i64::try_from(parts).expect("few"));
			let enough = self.world.statement(entity, PARTS, enough);
			self.world.record(
				&mut self.places[who].device,
				vec![Operation::assert(enough)],
			);
			self.taken += 1;
		}
		let shown = self.world.shown(&self.places[who].device);
		let heads = self.world.heads(&self.places[who].device);
		let place = &mut self.places[who];
		place.took_in = shown;
		place.on = On {
			up_to: place
				.device
				.holds
				.iter()
				.copied()
				.filter(|&n| heads.contains(&World::id(n)))
				.collect(),
			commits: BTreeSet::new(),
		};
	}

	/// Commits what a person did in a place, unless a pull would bring something to it.
	fn commit(&mut self, who: usize) {
		let shown = self.world.shown(&self.places[who].device);
		let unseen: BTreeSet<EntityId> = shown
			.difference(&self.places[who].took_in)
			.flat_map(|&n| &self.world.changes[n].operations)
			.filter_map(Operation::entity)
			.collect();
		let stale = |edit: &Edit| matches!(edit, Edit::Set(entity, ..) if unseen.contains(entity));
		if self.places[who].edits.iter().any(stale) {
			self.refused += 1;
			return;
		}
		// What it builds on is said only where all that the device shows is something else.
		let on = if shown == self.places[who].took_in {
			On::default()
		} else {
			self.places[who].on.clone()
		};
		let commit = self.world.commit(&mut self.places[who].device, &on, 0);
		self.places[who].took_in.insert(commit);
		let mut parts = 0;
		for edit in std::mem::take(&mut self.places[who].edits) {
			parts += self.write(who, edit);
		}
		let parts = Value::Integer(i64::try_from(parts).expect("few"));
		for operation in &mut self.world.changes[commit].operations {
			if let Operation::Assert { statement, .. } = operation
				&& statement.field == PARTS
			{
				statement.value = parts.clone();
			}
		}
		self.places[who].on = On {
			up_to: BTreeSet::new(),
			commits: [commit].into(),
		};
		let place = &self.places[who];
		let paths = self.world.paths_of(&place.device, &place.took_in);
		self.named.push((commit, place.took_in.clone(), paths));
	}

	/// What a person does in a place, by what it shows.
	fn edit(&mut self, who: usize, step: usize) {
		let place = &self.places[who];
		let contents = self
			.world
			.contents_of(&place.device, &place.took_in, self.world.top());
		let busy: BTreeSet<EntityId> = place
			.edits
			.iter()
			.map(|edit| match edit {
				Edit::New(entity, ..) | Edit::Set(entity, ..) | Edit::Delete(entity) => *entity,
			})
			.collect();
		let mut folders = vec![self.world.top()];
		let mut files = Vec::new();
		for at in contents.paths.values() {
			folders.extend(at.folders.iter().filter(|folder| !busy.contains(folder)));
			files.extend(
				at.files
					.iter()
					.map(|(file, _)| *file)
					.filter(|file| !busy.contains(file)),
			);
		}
		let all: Vec<EntityId> = folders[1..].iter().chain(&files).copied().collect();
		let home = folders[self.pick(folders.len())];
		let kind = self.pick(6);
		let edit = match kind {
			0 | 1 => Edit::New(self.world.entity(), kind == 0, format!("n{step}"), home),
			2 if !files.is_empty() => {
				let file = files[self.pick(files.len())];
				Edit::Set(file, CONTENT, content(&step.to_string()))
			}
			_ if all.is_empty() => return,
			3 => {
				let name = Value::Name(Name::new(format!("m{step}")));
				Edit::Set(all[self.pick(all.len())], fields::NAME, name)
			}
			4 => {
				let moved = all[self.pick(all.len())];
				Edit::Set(moved, PARENT_FOLDER, Value::Reference(home))
			}
			5 => Edit::Delete(all[self.pick(all.len())]),
			_ => return,
		};
		if self.places[who].live {
			self.write(who, edit);
		} else {
			self.places[who].edits.push(edit);
		}
	}

	fn sync(&mut self, who: usize, other: usize) {
		let theirs = self.places[other].device.holds.clone();
		let lacks: Vec<usize> = theirs
			.difference(&self.places[who].device.holds)
			.copied()
			.collect();
		if self.pick(4) != 0 {
			// Cut short: the first of what it lacks, each after what it builds on.
			let some = self.pick(lacks.len() + 1);
			self.places[who].device.holds.extend(&lacks[..some]);
			return;
		}
		self.places[who].device.holds.extend(lacks);
		let all = self.places[who].device.holds.clone();
		self.places[other].device.holds = all;
	}
}

#[test]
fn random_commits_name_what_their_folders_held() {
	let (mut named, mut in_part, mut taken, mut refused, mut gone) = (0, 0, 0, 0, 0);
	for seed in 0..40_u64 {
		let mut histories = Histories {
			world: World::new(&format!("commits {seed}")),
			random: (seed + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15),
			places: [true, false, seed % 2 == 0]
				.into_iter()
				.enumerate()
				.map(|(who, live)| Place {
					device: Device::of(who),
					live,
					took_in: BTreeSet::new(),
					on: On::default(),
					edits: Vec::new(),
				})
				.collect(),
			saw: BTreeMap::new(),
			named: Vec::new(),
			in_part: 0,
			taken: 0,
			refused: 0,
		};
		// Every device has joined the space, and a place takes in what is there as it is made.
		let first = histories
			.world
			.record(&mut histories.places[0].device, Vec::new());
		for who in 0..3 {
			histories.places[who].device.holds.insert(first);
			histories.pull(who);
		}
		for step in 0..60 {
			let who = histories.pick(3);
			match histories.pick(20) {
				0..=4 => {
					let other = histories.pick(3);
					if other != who {
						histories.sync(who, other);
						if histories.pick(2) == 0 {
							histories.pull(who);
						}
					}
				}
				5..=7 => histories.pull(who),
				8..=10 => {
					if histories.places[who].live {
						histories.pull(who);
					}
					histories.commit(who);
				}
				_ => {
					for more in 0..3 {
						histories.edit(who, step * 3 + more);
					}
				}
			}
		}
		let mut all = Device::of(0);
		for place in &histories.places {
			all.holds.extend(&place.device.holds);
		}
		let world = &histories.world;
		assert_eq!(world.shown(&all), all.holds, "every commit is whole");
		for place in &histories.places {
			check_the_rest_tells_as_much(world, &place.device);
		}
		for (commit, state, paths) in &histories.named {
			let again = world.state_named(&all, *commit);
			assert_eq!(again, *state, "seed {seed}, commit {commit}");
			assert_eq!(world.paths_of(&all, &again), *paths);
		}
		gone += check_nothing_is_lost(&histories, &all, seed);
		named += histories.named.len();
		in_part += histories.in_part;
		taken += histories.taken;
		refused += histories.refused;
	}
	// The histories did what they are about.
	let done = format!(
		"{named} commits, {in_part} in part, {taken} taken, {refused} refused, {gone} gone"
	);
	assert!(
		named > 200 && in_part > 20 && taken > 5 && refused > 2 && gone > 100,
		"{done}"
	);
}

/// Checks that the commits that have not all their parts tell alone what a device does not show.
fn check_the_rest_tells_as_much(world: &World, device: &Device) {
	let state = world.state(device);
	let here = world.here(device);
	let all = Commits::read(&state, &here).infallible();
	let rest: Vec<EntityId> = (all.all().iter())
		.filter(|commit| !all.has_all_parts(commit).infallible())
		.map(|commit| commit.entity)
		.collect();
	let rest = Commits::of(&state, &here, rest).infallible();
	assert_eq!(rest.not_shown().infallible(), all.not_shown().infallible());
	assert_eq!(rest.not_whole().infallible(), all.not_whole().infallible());
}

/// Checks that whatever is gone, in the end, was deleted by someone whose folder showed every
/// version of it, and says how many files are.
fn check_nothing_is_lost(histories: &Histories, all: &Device, seed: u64) -> usize {
	let world = &histories.world;
	let state = world.state(all);
	let here = world.here(all);
	let folders = Folders::read(&state, world.space, &here).infallible();
	let contents = folders.contents(world.top()).infallible();
	let mut gone = 0;
	for (file, _) in contents.taken.values().flat_map(|at| &at.files) {
		gone += 1;
		let mut way = BTreeSet::from([*file]);
		let mut at = *file;
		while at != world.top() {
			at = folders.home(at).infallible();
			way.insert(at);
		}
		let about = |n: usize, field: &nibkeep_model::FieldName, entities: &BTreeSet<EntityId>| {
			world.changes[n].operations.iter().any(|operation| {
				matches!(operation, Operation::Assert { statement, .. }
					if statement.field == *field && entities.contains(&statement.entity))
			})
		};
		for &version in &all.holds {
			if !about(version, &CONTENT, &[*file].into()) {
				continue;
			}
			let was_seen = all.holds.iter().any(|&deletion| {
				about(deletion, &fields::DELETED, &way)
					&& histories.saw[&deletion].contains(&version)
			});
			assert!(was_seen, "seed {seed}: change {version} of {file} is lost");
		}
	}
	gone
}
