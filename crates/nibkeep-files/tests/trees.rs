//! Trees, the earlier shape of folders: read as the folders that they are turned into, before,
//! while and after that is done.

use std::collections::{BTreeMap, BTreeSet};

use nibkeep_base::{EntityId, StatementId};
use nibkeep_files::{Commits, Folders, Kind, NoPath};
use nibkeep_model::migration::{self, Migrating, Migration};
use nibkeep_model::storage::{Infallibly as _, Statements as _};
use nibkeep_model::{FieldName, Name, Operation, Qualifiers, Statement, TypeName, Value, fields};
use nibkeep_std::{
	COMMITTED_IN, CONTENT, FILE, FOLDER, IN_TREE, LINK_TARGET, PARENT_FOLDER, PARTS, REVISION,
	SYMBOLIC_LINK, TREE, TREE_PATH, TREES_TO_FOLDERS, folder_of_tree_path,
};

use crate::common::{Device, NOTHING, World, content, listed, sync};

impl World {
	/// Records a new entity, with these values.
	fn new_entity(&mut self, on: &mut Device, said: Vec<(FieldName, Value)>) -> EntityId {
		let entity = self.entity();
		let operations = (said.into_iter())
			.map(|(field, value)| Operation::assert(self.statement(entity, field, value)))
			.collect();
		self.record(on, operations);
		entity
	}

	fn tree(&mut self, on: &mut Device, name: &str) -> EntityId {
		self.new_entity(
			on,
			vec![
				(fields::TYPE, Value::Text(TREE.to_string())),
				(fields::NAME, Value::Name(Name::new(name))),
			],
		)
	}

	/// Records a file at a path of a tree, as a commit to it did.
	fn tree_file(&mut self, on: &mut Device, tree: EntityId, path: &str) -> EntityId {
		self.in_tree(on, (tree, path), &FILE, (CONTENT, content(path)))
	}

	fn in_tree(
		&mut self,
		on: &mut Device,
		(tree, path): (EntityId, &str),
		kind: &TypeName,
		holds: (FieldName, Value),
	) -> EntityId {
		let name = path.rsplit('/').next().expect("a name");
		self.new_entity(
			on,
			vec![
				(fields::TYPE, Value::Text(kind.to_string())),
				(fields::NAME, Value::Name(Name::new(name))),
				(IN_TREE, Value::Reference(tree)),
				(TREE_PATH, Value::Text(path.to_owned())),
				holds,
			],
		)
	}

	/// Moves something to a path in its tree, as a commit to it did.
	fn move_in_folder(&mut self, on: &mut Device, entity: EntityId, path: &str) {
		self.put(on, entity, TREE_PATH, Value::Text(path.to_owned()));
	}

	/// Commits to a tree, with so many parts, the first of which is this change.
	fn commit_to(&mut self, on: &mut Device, tree: EntityId, parts: i64) -> (usize, EntityId) {
		let revision = self.new_entity(
			on,
			vec![
				(fields::TYPE, Value::Text(REVISION.to_string())),
				(IN_TREE, Value::Reference(tree)),
				(PARTS, Value::Integer(parts)),
			],
		);
		(self.changes.len() - 1, revision)
	}

	/// Records a part of a commit to a tree: a new version of a file.
	fn part(&mut self, on: &mut Device, file: EntityId, text: &str, of: EntityId) -> usize {
		let mut operations = Vec::new();
		for (field, value) in [
			(CONTENT, content(text)),
			(COMMITTED_IN, Value::Reference(of)),
		] {
			let current = self.current(on, file, &field);
			let statement = self.statement(file, field, value);
			operations.push(Operation::replace(statement, current));
		}
		self.record(on, operations)
	}

	/// Turns the trees that a device holds into folders, as a person asks for, without those of
	/// their folders in which everything is deleted.
	fn turn_into_folders(&mut self, on: &mut Device) {
		let trees = self.typed(on, &TREE);
		self.make_folders(on, &trees);
		for tree in trees {
			let empty = self.contents(on, tree).empty_folders();
			if !empty.is_empty() {
				let mut operations = Vec::new();
				for folder in empty {
					let gone = self.statement(folder, fields::DELETED, Value::Boolean(true));
					let note = migration::note_of_label(&TREES_TO_FOLDERS);
					operations.push(Operation::assert(noted(gone, note)));
				}
				self.record(on, operations);
			}
		}
	}

	/// Turns these trees into folders, and runs the migration.
	fn make_folders(&mut self, on: &mut Device, trees: &BTreeSet<EntityId>) {
		for &tree in trees {
			let types = self.current(on, tree, &fields::TYPE);
			let value = Value::Text(FOLDER.to_string());
			let id = migration::statement_id(self.space, &TREES_TO_FOLDERS, types.clone(), 0);
			let note = migration::note(&TREES_TO_FOLDERS, types.clone()).expect("a type");
			let statement = noted(Statement::new(id, tree, fields::TYPE, value), note);
			self.record(on, vec![Operation::replace(statement, types)]);
		}
		self.migrate(on);
	}

	/// The entities of a type that a device holds, current or not.
	fn typed(&self, on: &Device, kind: &TypeName) -> BTreeSet<EntityId> {
		let state = self.state(on);
		let mut typed = BTreeSet::new();
		for entity in state.entities().infallible() {
			if state.types(entity).infallible().contains(kind) {
				typed.insert(entity);
			}
		}
		typed
	}

	/// Runs the migration on what still names a tree that is a folder, as a library does by
	/// itself, with a change for each entity.
	fn migrate(&mut self, on: &mut Device) {
		let migration = nibkeep_std::migrations()
			.into_iter()
			.find(|migration| migration.name == TREES_TO_FOLDERS)
			.expect("a standard migration");
		let trees = self.typed(on, &FOLDER);
		let state = self.state(on);
		for entity in state.entities().infallible() {
			let types = state.types(entity).infallible();
			let last = state.storage().of_field(entity, &IN_TREE).infallible();
			let last = (last.into_iter())
				.filter_map(|id| state.storage().get(id).infallible())
				.max_by_key(|recorded| (recorded.at, recorded.statement.id));
			let Some(Value::Reference(tree)) = last.map(|last| last.statement.value.clone()) else {
				continue;
			};
			if trees.contains(&tree) && migration.of_types.iter().any(|kind| types.contains(kind)) {
				self.migrate_one(on, &migration, (entity, tree));
			}
		}
	}

	fn migrate_one(
		&mut self,
		on: &mut Device,
		migration: &Migration,
		(entity, tree): (EntityId, EntityId),
	) {
		let state = self.state(on);
		let current = |fields: &[FieldName]| -> Vec<Statement> {
			let mut found = Vec::new();
			for field in fields {
				found.extend(state.current_recorded(entity, field).infallible());
			}
			found.sort_by_key(|recorded| (recorded.at, recorded.statement.id));
			(found.into_iter())
				.map(|recorded| recorded.statement.into_owned())
				.collect()
		};
		let (given, kept) = (current(&migration.replaces), current(&migration.reads));
		if given.is_empty() {
			return;
		}
		let migrating =
			Migrating::new(self.space, &migration.name, entity, (&given, &kept)).naming(tree);
		let mut changes: BTreeMap<EntityId, Vec<Operation>> = BTreeMap::new();
		let mut order = Vec::new();
		let mut counts: BTreeMap<(EntityId, BTreeSet<StatementId>), u64> = BTreeMap::new();
		let mut replaced = BTreeSet::new();
		for write in (migration.run)(&migrating) {
			let to = write.made.as_ref().map_or(entity, |made| {
				let of = made.of.unwrap_or(entity);
				migration::entity_id(self.space, &migration.name, of, &made.label)
			});
			let n = counts.entry((to, write.replaces.clone())).or_default();
			let from = write.replaces.iter().copied();
			let (id, note) = if write.replaces.is_empty() {
				(
					migration::labelled_statement_id(self.space, &migration.name, to, *n),
					migration::note_of_label(&migration.name),
				)
			} else {
				(
					migration::statement_id(self.space, &migration.name, from.clone(), *n),
					migration::note(&migration.name, from).expect("some"),
				)
			};
			*n += 1;
			let known = !state
				.storage()
				.of_field(to, &write.field)
				.infallible()
				.is_empty();
			if write.replaces.is_empty() && known {
				continue;
			}
			if !order.contains(&to) {
				order.push(to);
			}
			let supersedes: BTreeSet<StatementId> = if write.replaces.is_empty() {
				BTreeSet::new()
			} else {
				replaced.extend(write.replaces.iter().copied());
				let wrote_before = current(std::slice::from_ref(&write.field));
				(wrote_before.iter().map(|statement| statement.id))
					.chain(write.replaces.iter().copied())
					.collect()
			};
			let statement = Statement::new(id, to, write.field, write.value);
			let operation = Operation::replace(noted(statement, note), supersedes);
			changes.entry(to).or_default().push(operation);
		}
		let left: BTreeSet<StatementId> = (given.iter().map(|statement| statement.id))
			.filter(|id| !replaced.contains(id))
			.collect();
		if !left.is_empty() {
			let retraction = Operation::retract(entity, left);
			changes.entry(entity).or_default().push(retraction);
		}
		order.retain(|to| *to != entity);
		order.push(entity);
		for to in order {
			self.record(on, changes.remove(&to).unwrap_or_default());
		}
	}
}

/// A statement with the note of the migration.
fn noted(statement: Statement, note: Value) -> Statement {
	statement.with_qualifiers(Qualifiers::new().with(fields::MIGRATED_FROM, note))
}

#[test]
fn a_tree_shows_as_the_folders_that_it_is_turned_into() {
	let mut world = World::new("a tree");
	let mut laptop = Device::default();
	let tree = world.tree(&mut laptop, "Site");
	let index = world.tree_file(&mut laptop, tree, "index.md");
	let deep = world.tree_file(&mut laptop, tree, "blog/2026/first.md");
	world.tree_file(&mut laptop, tree, "blog/about.md");
	let target = (LINK_TARGET, Value::Text("index.md".to_owned()));
	let link = world.in_tree(&mut laptop, (tree, "blog/home"), &SYMBOLIC_LINK, target);
	let top = world.top();
	world.file(&mut laptop, "notes.txt", top);
	let shown = [
		"Site/",
		"Site/blog/",
		"Site/blog/2026/",
		"Site/blog/2026/first.md",
		"Site/blog/about.md",
		"Site/blog/home",
		"Site/index.md",
		"notes.txt",
	];
	assert_eq!(world.paths(&laptop), shown);
	let before = world.contents(&laptop, tree);
	assert_eq!(before.folders, [tree]);
	assert_eq!(before.paths["index.md"].files, [(index, Kind::File)]);
	assert_eq!(before.paths["blog/home"].files, [(link, Kind::Link)]);
	let blog = folder_of_tree_path(world.space, tree, "blog");
	let year = folder_of_tree_path(world.space, tree, "blog/2026");
	assert_eq!(before.paths["blog/2026"].folders, [year]);
	assert_eq!(world.home(&laptop, deep), year);
	assert_eq!(world.home(&laptop, year), blog);
	assert_eq!(world.home(&laptop, blog), tree);
	// Turned into folders, it shows the same, by the same entities.
	world.turn_into_folders(&mut laptop);
	assert!(world.typed(&laptop, &TREE).is_empty());
	assert_eq!(
		world.typed(&laptop, &FOLDER),
		BTreeSet::from([tree, blog, year])
	);
	for entity in [index, deep, link] {
		for field in [IN_TREE, TREE_PATH, COMMITTED_IN] {
			assert_eq!(world.current(&laptop, entity, &field), []);
		}
		assert_eq!(world.current(&laptop, entity, &PARENT_FOLDER).len(), 1);
		assert_eq!(world.current(&laptop, entity, &fields::NAME).len(), 1);
	}
	assert_eq!(world.contents(&laptop, tree), before);
	assert_eq!(world.paths(&laptop), shown);
}

#[test]
fn devices_that_turn_a_tree_into_folders_apart_write_the_same() {
	let mut world = World::new("turned apart");
	let (mut laptop, mut desktop) = (Device::of(0), Device::of(1));
	let tree = world.tree(&mut laptop, "Site");
	world.tree_file(&mut laptop, tree, "blog/first.md");
	sync(&mut laptop, &mut desktop);
	// One of them has a file that the other lacks.
	world.tree_file(&mut desktop, tree, "blog/second.md");
	world.turn_into_folders(&mut laptop);
	world.turn_into_folders(&mut desktop);
	let blog = folder_of_tree_path(world.space, tree, "blog");
	sync(&mut laptop, &mut desktop);
	let shown = [
		"Site/",
		"Site/blog/",
		"Site/blog/first.md",
		"Site/blog/second.md",
	];
	assert_eq!(world.paths(&laptop), shown);
	for (entity, field) in [
		(tree, fields::TYPE),
		(blog, fields::TYPE),
		(blog, fields::NAME),
		(blog, PARENT_FOLDER),
	] {
		assert_eq!(world.current(&laptop, entity, &field).len(), 1, "{field}");
	}
}

#[test]
fn what_a_device_put_in_a_tree_later_goes_where_the_folder_is_now() {
	let mut world = World::new("later");
	let (mut laptop, mut desktop) = (Device::of(0), Device::of(1));
	let tree = world.tree(&mut laptop, "Site");
	let first = world.tree_file(&mut laptop, tree, "blog/first.md");
	sync(&mut laptop, &mut desktop);
	world.turn_into_folders(&mut laptop);
	let blog = folder_of_tree_path(world.space, tree, "blog");
	world.rename(&mut laptop, blog, "Posts");
	// The other device knows nothing of it, and moves the file that the first one turned.
	world.record_at(&mut desktop, 5000, vec![]);
	world.tree_file(&mut desktop, tree, "blog/second.md");
	world.tree_file(&mut desktop, tree, "drafts/third.md");
	world.move_in_folder(&mut desktop, first, "drafts/first.md");
	sync(&mut laptop, &mut desktop);
	let shown = [
		"Site/",
		"Site/Posts/",
		"Site/Posts/second.md",
		"Site/drafts/",
		"Site/drafts/first.md",
		"Site/drafts/third.md",
	];
	assert_eq!(world.paths(&laptop), shown);
	world.migrate(&mut laptop);
	assert_eq!(world.current(&laptop, first, &TREE_PATH), []);
	assert_eq!(world.current(&laptop, first, &PARENT_FOLDER).len(), 1);
	assert_eq!(world.paths(&laptop), shown);
}

#[test]
fn the_path_given_last_counts() {
	let mut world = World::new("last path");
	let (mut laptop, mut desktop) = (Device::of(0), Device::of(1));
	let tree = world.tree(&mut laptop, "Site");
	let file = world.tree_file(&mut laptop, tree, "page.md");
	sync(&mut laptop, &mut desktop);
	world.move_in_folder(&mut laptop, file, "one/page.md");
	world.record_at(&mut desktop, 5000, vec![]);
	world.move_in_folder(&mut desktop, file, "two/other.md");
	sync(&mut laptop, &mut desktop);
	let shown = ["two/", "two/other.md"];
	assert_eq!(listed(&world.contents(&laptop, tree)), shown);
	world.turn_into_folders(&mut laptop);
	assert_eq!(listed(&world.contents(&laptop, tree)), shown);
}

#[test]
fn a_deletion_in_a_tree_takes_what_it_saw_before_and_after() {
	let mut world = World::new("deleted in a tree");
	let (mut laptop, mut desktop) = (Device::of(0), Device::of(1));
	let tree = world.tree(&mut laptop, "Site");
	let gone = world.tree_file(&mut laptop, tree, "old/gone.md");
	let kept = world.tree_file(&mut laptop, tree, "old/kept.md");
	let moved = world.tree_file(&mut laptop, tree, "old/moved.md");
	sync(&mut laptop, &mut desktop);
	for file in [gone, kept, moved] {
		world.delete(&mut laptop, file);
	}
	world.edit(&mut desktop, kept, "edited meanwhile");
	world.move_in_folder(&mut desktop, moved, "new/moved.md");
	sync(&mut laptop, &mut desktop);
	let shown = ["new/", "new/moved.md", "old/", "old/kept.md"];
	let before = world.contents(&laptop, tree);
	assert_eq!(listed(&before), shown);
	assert_eq!(before.taken["old/gone.md"].files, [(gone, Kind::File)]);
	world.turn_into_folders(&mut laptop);
	assert_eq!(world.contents(&laptop, tree), before);
}

#[test]
fn a_folder_of_a_tree_in_which_everything_was_deleted_is_not_there() {
	let mut world = World::new("empty in a tree");
	let (mut laptop, mut desktop) = (Device::of(0), Device::of(1));
	let tree = world.tree(&mut laptop, "Site");
	world.tree_file(&mut laptop, tree, "index.md");
	let first = world.tree_file(&mut laptop, tree, "old/first.md");
	let deep = world.tree_file(&mut laptop, tree, "old/deep/second.md");
	let last = world.tree_file(&mut laptop, tree, "blog/last.md");
	world.tree_file(&mut laptop, tree, "blog/2026/kept.md");
	let gone = world.tree_file(&mut laptop, tree, "blog/2025/gone.md");
	sync(&mut laptop, &mut desktop);
	for file in [first, deep, last, gone] {
		world.delete(&mut laptop, file);
	}
	let shown = ["blog/", "blog/2026/", "blog/2026/kept.md", "index.md"];
	let before = world.contents(&laptop, tree);
	assert_eq!(listed(&before), shown);
	assert_eq!(before.empty_folders(), []);
	assert_eq!(before.taken["old/first.md"].files, [(first, Kind::File)]);
	world.turn_into_folders(&mut laptop);
	assert_eq!(world.contents(&laptop, tree), before);
	// What another device edited meanwhile comes back, with the folders on its way.
	world.edit(&mut desktop, deep, "edited meanwhile");
	sync(&mut laptop, &mut desktop);
	let shown = [
		"blog/",
		"blog/2026/",
		"blog/2026/kept.md",
		"index.md",
		"old/",
		"old/deep/",
		"old/deep/second.md",
	];
	for device in [&laptop, &desktop] {
		assert_eq!(listed(&world.contents(device, tree)), shown);
	}
	// A folder that the person empties later stays, as every folder does.
	let kept = world.contents(&laptop, tree).paths["blog/2026/kept.md"].files[0].0;
	world.delete(&mut laptop, kept);
	assert_eq!(
		listed(&world.contents(&laptop, tree)),
		[
			"blog/",
			"blog/2026/",
			"index.md",
			"old/",
			"old/deep/",
			"old/deep/second.md"
		]
	);
	let year = folder_of_tree_path(world.space, tree, "blog/2026");
	let blog = folder_of_tree_path(world.space, tree, "blog");
	assert_eq!(world.contents(&laptop, tree).empty_folders(), [blog]);
	assert_eq!(world.contents(&laptop, blog).empty_folders(), [year]);
}

#[test]
fn a_folder_that_holds_a_file_without_a_path_is_not_empty() {
	let mut world = World::new("no path in a folder");
	let mut laptop = Device::default();
	let top = world.top();
	let outer = world.folder(&mut laptop, "outer", top);
	let inner = world.folder(&mut laptop, "inner", outer);
	let beside = world.folder(&mut laptop, "beside", outer);
	assert_eq!(world.contents(&laptop, top).empty_folders(), [outer]);
	let nameless = world.file(&mut laptop, "..", inner);
	let contents = world.contents(&laptop, top);
	assert_eq!(contents.apart, [(nameless, NoPath::Name)]);
	assert_eq!(contents.empty_folders(), [beside]);
}

#[test]
fn a_deleted_tree_stays_deleted_but_for_what_nobody_saw() {
	let mut world = World::new("deleted tree");
	let (mut laptop, mut desktop) = (Device::of(0), Device::of(1));
	let tree = world.tree(&mut laptop, "Site");
	world.tree_file(&mut laptop, tree, "blog/first.md");
	sync(&mut laptop, &mut desktop);
	world.delete(&mut laptop, tree);
	assert_eq!(world.paths(&laptop), NOTHING);
	let mut alone = laptop.clone();
	world.turn_into_folders(&mut alone);
	assert_eq!(world.paths(&alone), NOTHING);
	// A file that another device put there meanwhile brings its folders back.
	world.tree_file(&mut desktop, tree, "blog/second.md");
	sync(&mut laptop, &mut desktop);
	let shown = ["Site/", "Site/blog/", "Site/blog/second.md"];
	assert_eq!(world.paths(&laptop), shown);
	world.turn_into_folders(&mut laptop);
	assert_eq!(world.paths(&laptop), shown);
}

#[test]
fn a_path_that_no_folder_can_hold_leaves_only_its_last_name() {
	let mut world = World::new("odd paths");
	let mut laptop = Device::default();
	let tree = world.tree(&mut laptop, "Site");
	for path in ["../up.md", "a//double.md", "/root.md", "a/./dot.md"] {
		world.tree_file(&mut laptop, tree, path);
	}
	let deep = format!("{}deep.md", "x/".repeat(300));
	world.tree_file(&mut laptop, tree, &deep);
	let nameless = world.tree_file(&mut laptop, tree, "a/..");
	let shown = ["deep.md", "dot.md", "double.md", "root.md", "up.md"];
	for turned in [false, true] {
		if turned {
			world.turn_into_folders(&mut laptop);
		}
		let contents = world.contents(&laptop, tree);
		assert_eq!(listed(&contents), shown);
		assert_eq!(contents.apart, [(nameless, NoPath::Name)]);
	}
}

#[test]
fn what_names_a_tree_without_a_path_is_in_no_folder() {
	let mut world = World::new("no path");
	let mut laptop = Device::default();
	let tree = world.tree(&mut laptop, "Site");
	let other = world.entity();
	let said = |tree| {
		vec![
			(fields::TYPE, Value::Text(FILE.to_string())),
			(IN_TREE, Value::Reference(tree)),
			(CONTENT, content("lost")),
		]
	};
	world.new_entity(&mut laptop, said(tree));
	// Nor is one that names no tree at all.
	let mut lost = said(other);
	lost.push((TREE_PATH, Value::Text("lost.md".to_owned())));
	world.new_entity(&mut laptop, lost);
	assert_eq!(world.paths(&laptop), ["Site/"]);
}

#[test]
fn a_commit_to_a_tree_names_the_state_that_its_last_part_left() {
	let mut world = World::new("commits to a tree");
	let mut laptop = Device::default();
	let tree = world.tree(&mut laptop, "Site");
	let page = world.tree_file(&mut laptop, tree, "page.md");
	let other = world.tree_file(&mut laptop, tree, "other.md");
	let (first, revision) = world.commit_to(&mut laptop, tree, 3);
	let parts = [
		world.part(&mut laptop, page, "one", revision),
		world.part(&mut laptop, other, "one", revision),
	];
	let up_to_first: BTreeSet<usize> = laptop.holds.clone();
	let (second, revision) = world.commit_to(&mut laptop, tree, 2);
	world.part(&mut laptop, page, "two", revision);
	world.delete(&mut laptop, other);
	for turned in [false, true] {
		if turned {
			world.turn_into_folders(&mut laptop);
		}
		let state = world.state(&laptop);
		let here = world.here(&laptop);
		let commits = Commits::read(&state, &here).infallible();
		let made: Vec<_> = commits.all().iter().map(|commit| commit.change).collect();
		assert_eq!(made, [World::id(first), World::id(second)]);
		let commit = &commits.all()[0];
		assert_eq!((commit.of, commit.parts), (tree, 2));
		assert_eq!(commits.parts(commit).infallible(), parts.map(World::id));
		assert!(commits.has_all_parts(commit).infallible());
		let holds = commits.state_of(World::id(first)).infallible();
		let held: BTreeSet<usize> = (laptop.holds.iter().copied())
			.filter(|&n| holds.contains(World::id(n), &here).infallible())
			.collect();
		assert_eq!(held, up_to_first);
		let contents = world.contents_of(&laptop, &held, tree);
		assert_eq!(listed(&contents), ["other.md", "page.md"]);
	}
}

#[test]
fn a_moment_between_two_parts_shows_nothing_of_a_commit_to_a_tree() {
	let mut world = World::new("between two parts");
	let mut laptop = Device::default();
	let tree = world.tree(&mut laptop, "Site");
	let page = world.tree_file(&mut laptop, tree, "page.md");
	let (_, revision) = world.commit_to(&mut laptop, tree, 3);
	let first = world.part(&mut laptop, page, "one", revision);
	let then = laptop.holds.clone();
	let second = world.part(&mut laptop, page, "two", revision);
	// What names the commit later is none of its parts.
	let later = world.part(&mut laptop, page, "three", revision);
	let state = world.state(&laptop);
	let here = world.here(&laptop);
	let commits = Commits::read(&state, &here).infallible();
	let parts = commits.parts(&commits.all()[0]).infallible();
	assert_eq!(parts, [first, second].map(World::id));
	let without = commits
		.not_shown_in(|change| Ok(then.iter().any(|&n| World::id(n) == change)))
		.infallible();
	assert_eq!(without, BTreeSet::from([World::id(first)]));
	assert_eq!(commits.not_shown().infallible(), BTreeSet::new());
	assert!(!without.contains(&World::id(later)));
}

#[test]
fn nothing_is_hidden_of_a_commit_to_a_tree_that_was_cut_short() {
	let mut world = World::new("cut short");
	let mut laptop = Device::default();
	let tree = world.tree(&mut laptop, "Site");
	let page = world.tree_file(&mut laptop, tree, "page.md");
	let (_, revision) = world.commit_to(&mut laptop, tree, 5);
	world.part(&mut laptop, page, "one", revision);
	let state = world.state(&laptop);
	let here = world.here(&laptop);
	let commits = Commits::read(&state, &here).infallible();
	assert!(!commits.has_all_parts(&commits.all()[0]).infallible());
	assert_eq!(commits.not_shown().infallible(), BTreeSet::new());
	assert_eq!(commits.not_whole().infallible(), []);
	let folders = Folders::read(&state, world.space, &here).infallible();
	assert_eq!(listed(&folders.contents(tree).infallible()), ["page.md"]);
}
