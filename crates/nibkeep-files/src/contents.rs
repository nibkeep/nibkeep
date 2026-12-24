//! What a folder holds, by path, and what the deletions in it took (`docs/spec/files.md`,
//! sections 2 and 3).

use std::collections::{BTreeMap, BTreeSet};

use nibkeep_base::{ChangeId, EntityId, StatementId};
use nibkeep_model::storage::Statements;
use nibkeep_model::{FieldName, Value, fields, migration};
use nibkeep_std::{CONTENT, EXECUTABLE, LINK_TARGET, PARENT_FOLDER, SIZE, TREE_PATH};
use nibkeep_time::Timestamp;
use unicode_normalization::UnicodeNormalization as _;

use crate::changes::{Changes, stated_by};
use crate::{DEEPEST, Folders, Kind};

/// The fields whose statements say what a file or folder is and where: what a deletion has
/// to have seen of it to take it. A path in a tree says its name and where it is.
const SHAPE: [FieldName; 6] = [
	fields::NAME,
	PARENT_FOLDER,
	TREE_PATH,
	CONTENT,
	LINK_TARGET,
	EXECUTABLE,
];

/// What a folder holds, at any depth, by path from it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Contents {
	/// The folders shown as the one asked for: itself, and those of its name and place, made
	/// apart from it. The first is where new things go. If the folder is deleted, itself
	/// alone.
	pub folders: Vec<EntityId>,
	/// Whether the folder is deleted, and all it holds.
	pub deleted: bool,
	/// What is at each path, with `/` between names, in composed form (NFC).
	pub paths: BTreeMap<String, AtPath>,
	/// What was deleted, by the path it had, as history shows it and a person restores it.
	pub taken: BTreeMap<String, AtPath>,
	/// What has no path, and why: of a folder without one, the folder alone.
	pub apart: Vec<(EntityId, NoPath)>,
	/// The paths of the folders that hold something in `apart`.
	pub holding_apart: BTreeSet<String>,
}

impl Contents {
	/// The folders in which nothing is but folders, each without those that are in it, by path.
	#[must_use]
	pub fn empty_folders(&self) -> Vec<EntityId> {
		let mut holds: BTreeSet<&str> = BTreeSet::new();
		let files = (self.paths.iter())
			.filter(|(_, at)| !at.files.is_empty())
			.filter_map(|(path, _)| folder_of(path));
		for folder in files.chain(self.holding_apart.iter().map(String::as_str)) {
			let mut way = Some(folder);
			while let Some(folder) = way
				&& holds.insert(folder)
			{
				way = folder_of(folder);
			}
		}
		let mut empty: Vec<(&str, &AtPath)> = Vec::new();
		for (path, at) in &self.paths {
			let within = |folder: &str| {
				(path.strip_prefix(folder)).is_some_and(|rest| rest.starts_with('/'))
			};
			if !at.folders.is_empty()
				&& !holds.contains(path.as_str())
				&& !empty.iter().any(|(folder, _)| within(folder))
			{
				empty.push((path, at));
			}
		}
		(empty.into_iter())
			.flat_map(|(_, at)| at.folders.iter().copied())
			.collect()
	}
}

/// The path of the folder that a path is in, or none for one at the top.
fn folder_of(path: &str) -> Option<&str> {
	path.rsplit_once('/').map(|(folder, _)| folder)
}

/// What is at one path. A folder there goes before every file, and the first of several is
/// the path's own.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AtPath {
	/// The folders, shown as one: the one made first, which takes in what is new, then the
	/// others in that order.
	pub folders: Vec<EntityId>,
	/// The files, links and repositories, each with what it is, in the order they were made.
	pub files: Vec<(EntityId, Kind)>,
}

/// Why something has no path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoPath {
	/// It has no name, or one that no path can hold: empty, `.`, `..`, or with `/` or a zero
	/// byte in it.
	Name,
	/// It is in more folders than [`DEEPEST`].
	Depth,
}

/// A deletion that may take what is inside what it deleted: the change that made it, or none
/// for one that came in no change, which saw everything.
type Deletion = Option<ChangeId>;

/// The deletions that take a thing, of itself or of a folder it is in: those that saw all of
/// it and of every folder on the way.
type Taken = BTreeSet<Deletion>;

/// A folder, with the deletions that take it.
type Under = (EntityId, Taken);

/// Something in a folder.
struct Child {
	entity: EntityId,
	kind: Kind,
	/// Its name in composed form, if a path can hold it.
	name: Option<String>,
	/// Whether no statement recorded it, when it was first recorded, and its ID, which order
	/// what is at one path.
	made: (bool, Option<Timestamp>, EntityId),
	taken: Taken,
}

impl Child {
	/// Whether it is there by itself. No deletion takes it, and it is no folder that only paths
	/// in a tree name, which is there while something in it is.
	fn is_there(&self) -> bool {
		let (unsaid, ..) = self.made;
		self.taken.is_empty() && !(unsaid && self.kind == Kind::Folder)
	}
}

/// Something found below the folder asked for.
struct Found {
	child: Child,
	/// Where the folder that it is in was found, if that is below the folder asked for.
	within: Option<usize>,
	/// Its path, or why it has none: nothing for what is in a folder that has none.
	path: Result<String, Option<NoPath>>,
	/// How many folders it is in.
	depth: usize,
}

impl<S: Statements, C: Changes> Folders<'_, S, C>
where
	C::Error: From<S::Error>,
{
	/// What a folder, or the top of the space, holds at any depth.
	///
	/// # Errors
	///
	/// Returns an error if the state or the log cannot be read.
	pub fn contents(&self, folder: EntityId) -> Result<Contents, C::Error> {
		let folder = self.canonical(folder)?;
		let depth = self.way_to(folder).len();
		let (shown_as, deleted) = self.shown_as(folder)?;
		// Everything below, each after the folder it is in.
		let mut found: Vec<Found> = Vec::new();
		for (folder, taken) in &shown_as {
			for child in self.children(*folder, taken)? {
				found.push(Found::in_folder(child, None, "", depth));
			}
		}
		let mut at = 0;
		while at < found.len() {
			if found[at].child.kind == Kind::Folder {
				let children = self.children(found[at].child.entity, &found[at].child.taken)?;
				let depth = found[at].depth + 1;
				for child in children {
					let next = match &found[at].path {
						Ok(path) => Found::in_folder(child, Some(at), path, depth),
						Err(_) => Found {
							child,
							within: Some(at),
							path: Err(None),
							depth,
						},
					};
					found.push(next);
				}
			}
			at += 1;
		}
		// So are the folders on the way to what is there.
		let mut shown: Vec<bool> = found.iter().map(|found| found.child.is_there()).collect();
		let mut holding_apart = BTreeSet::new();
		for at in (0..found.len()).rev() {
			if let (true, Some(within)) = (shown[at], found[at].within) {
				shown[within] = true;
				if let (Err(Some(_)), Ok(folder)) = (&found[at].path, &found[within].path) {
					holding_apart.insert(folder.clone());
				}
			}
		}
		let mut all: Vec<(Found, bool)> = found.into_iter().zip(shown).collect();
		all.sort_by_key(|(found, _)| found.child.made);
		let mut contents = Contents {
			folders: shown_as.into_iter().map(|(folder, _)| folder).collect(),
			deleted,
			holding_apart,
			..Contents::default()
		};
		for (Found { child, path, .. }, shown) in all {
			let path = match path {
				Ok(path) => path,
				Err(Some(why)) if shown => {
					contents.apart.push((child.entity, why));
					continue;
				}
				Err(_) => continue,
			};
			let paths = if shown {
				&mut contents.paths
			} else {
				&mut contents.taken
			};
			let there = paths.entry(path).or_default();
			if child.kind == Kind::Folder {
				there.folders.push(child.entity);
			} else {
				there.files.push((child.entity, child.kind));
			}
		}
		Ok(contents)
	}

	/// The folder at a path from the top of the space, with `/` between names: of several of
	/// one name and place, shown as one, the one made first. `None` if no folder is there, or
	/// none that is not deleted.
	///
	/// # Errors
	///
	/// Returns an error if the state or the log cannot be read.
	pub fn folder_at(&self, path: &str) -> Result<Option<EntityId>, C::Error> {
		let mut level = vec![(self.top(), Taken::new())];
		for name in path.split('/') {
			let name = Some(composed(name)).filter(|name| is_name(name));
			let mut next = Vec::new();
			for (folder, taken) in &level {
				for &inside in self.folders_in(*folder) {
					let child = self.child(inside, Kind::Folder, taken)?;
					if name.is_some() && child.name == name && self.is_shown(&child)? {
						next.push(child);
					}
				}
			}
			next.sort_by_key(|child| child.made);
			level = (next.into_iter())
				.map(|child| (child.entity, child.taken))
				.collect();
		}
		Ok(level.first().map(|(folder, _)| *folder))
	}

	/// The folders shown as one with `folder`, each with the deletions that take it, in the
	/// order they were made; and whether `folder` is deleted, with all it holds. A folder that
	/// is deleted, or whose name no path can hold, is shown with no other.
	fn shown_as(&self, folder: EntityId) -> Result<(Vec<Under>, bool), C::Error> {
		let mut level = vec![(self.top(), Taken::new())];
		let mut deleted = false;
		for step in self.way_to(folder) {
			let home = self.home(step)?;
			let Some(taken) = level
				.iter()
				.find(|(folder, _)| *folder == home)
				.map(|(_, taken)| taken)
			else {
				// The home of a step is the step before, which its level holds.
				break;
			};
			let own = self.child(step, Kind::Folder, taken)?;
			deleted = deleted || !self.is_shown(&own)?;
			let mut next = Vec::new();
			if !deleted && own.name.is_some() {
				for (folder, taken) in &level {
					for &beside in self.folders_in(*folder) {
						if beside == step {
							continue;
						}
						let child = self.child(beside, Kind::Folder, taken)?;
						if child.name == own.name && self.is_shown(&child)? {
							next.push(child);
						}
					}
				}
			}
			next.push(own);
			next.sort_by_key(|child| child.made);
			level = next
				.into_iter()
				.map(|child| (child.entity, child.taken))
				.collect();
		}
		Ok((level, deleted))
	}

	/// Whether a folder is there, by itself or as something in it is.
	fn is_shown(&self, folder: &Child) -> Result<bool, C::Error> {
		if folder.is_there() {
			return Ok(true);
		}
		let mut unread = vec![(folder.entity, folder.taken.clone())];
		while let Some((folder, taken)) = unread.pop() {
			for child in self.children(folder, &taken)? {
				if child.is_there() {
					return Ok(true);
				}
				if child.kind == Kind::Folder {
					unread.push((child.entity, child.taken));
				}
			}
		}
		Ok(false)
	}

	/// What is in a folder that the deletions `taken` take, itself or with a folder it is in.
	fn children(&self, folder: EntityId, taken: &Taken) -> Result<Vec<Child>, C::Error> {
		let mut children = Vec::new();
		for &inside in self.folders_in(folder) {
			children.push(self.child(inside, Kind::Folder, taken)?);
		}
		for entity in self.may_be_in(folder)? {
			if let Some(kind) = self.kind(entity)?
				&& kind != Kind::Folder
				&& self.home(entity)? == folder
			{
				children.push(self.child(entity, kind, taken)?);
			}
		}
		Ok(children)
	}

	/// The entities that may be in a folder and are no folders: those that a statement,
	/// current or replaced, put there; at the top, also those that none put anywhere.
	fn may_be_in(&self, folder: EntityId) -> Result<BTreeSet<EntityId>, C::Error> {
		let storage = self.state.storage();
		let mut entities = BTreeSet::new();
		if folder == self.top() {
			for kind in &Kind::IN_FOLDERS {
				for recorded in storage.typed(kind)? {
					entities.insert(self.canonical(recorded.statement.entity)?);
				}
			}
			return Ok(entities);
		}
		for member in self.members(folder)? {
			for recorded in storage.referring_in(member, &PARENT_FOLDER)? {
				entities.insert(self.canonical(recorded.statement.entity)?);
			}
		}
		entities.extend(self.trees.files_in.get(&folder).into_iter().flatten());
		Ok(entities)
	}

	/// What a folder holds as `entity`, which the deletions `taken` take, if they saw it.
	fn child(&self, entity: EntityId, kind: Kind, taken: &Taken) -> Result<Child, C::Error> {
		let said = self.state.last_written(entity, &fields::NAME)?;
		let name = match self.name_in_tree(entity, said.is_some()) {
			Some(name) => Some(composed(name)),
			None => said.and_then(|statement| statement.value.as_name_text().map(composed)),
		};
		let name = name.filter(|name| is_name(name));
		let mut first = None;
		for id in self.said(entity, &fields::TYPE)? {
			if let Some(recorded) = self.state.storage().get(id)?
				&& first.is_none_or(|first| recorded.at < first)
			{
				first = Some(recorded.at);
			}
		}
		Ok(Child {
			entity,
			kind,
			name,
			// A folder that a path in a tree names, and nothing else yet, is the newest.
			made: (first.is_none(), first, entity),
			taken: self.taken(entity, kind, taken)?,
		})
	}

	/// The deletions that take something: its own, and `inherited`, those that take the
	/// folder it is in, as far as they saw all that says what it is and where.
	fn taken(&self, entity: EntityId, kind: Kind, inherited: &Taken) -> Result<Taken, C::Error> {
		let storage = self.state.storage();
		let mut deletions = inherited.clone();
		for recorded in storage.current_of_field(entity, &fields::DELETED)? {
			if recorded.statement.value != Value::Boolean(true) {
				continue;
			}
			let changes = stated_by(self.state, self.changes, recorded.statement.id)?;
			if changes.is_empty() {
				deletions.insert(None);
			}
			deletions.extend(changes.into_iter().map(Some));
		}
		if deletions.is_empty() {
			return Ok(deletions);
		}
		// A secret file states its size again with each version, so that a replica without
		// the secrets knows of the version.
		let secret_size = (kind == Kind::SecretFile).then_some(SIZE);
		for field in SHAPE.iter().chain(&secret_size) {
			for id in self.last_said(entity, field)? {
				let mut kept = Taken::new();
				for deletion in deletions {
					let saw = match deletion {
						None => true,
						Some(change) => self.saw(change, id)?,
					};
					if saw {
						kept.insert(deletion);
					}
				}
				deletions = kept;
				if deletions.is_empty() {
					return Ok(deletions);
				}
			}
		}
		Ok(deletions)
	}

	/// The statements of one field of an entity that a deletion has to have seen: the current
	/// ones, and those that a retraction took away. Whoever replaced one had seen it, so a
	/// deletion that saw what replaced it saw it too, and a file with many versions is looked
	/// at as quickly as one with few.
	fn last_said(&self, entity: EntityId, field: &FieldName) -> Result<Vec<StatementId>, C::Error> {
		let storage = self.state.storage();
		let mut last = Vec::new();
		for member in self.members(entity)? {
			let current = storage.current_of_field(member, field)?;
			last.extend(current.into_iter().map(|recorded| recorded.statement.id));
			last.extend(storage.removed_of_field(member, field)?);
		}
		Ok(last)
	}

	/// Whether a deletion's change saw a statement: whether it builds on a change that made
	/// it. In place of a statement that a migration wrote, or that settled versions apart,
	/// count those that its note names, as every device writes it by itself, and nobody meant
	/// anything new by it. One that the state does not hold, as one purged, counts as seen.
	fn saw(&self, deletion: ChangeId, statement: StatementId) -> Result<bool, C::Error> {
		let mut looked_at = BTreeSet::new();
		let mut to_look_at = vec![statement];
		while let Some(id) = to_look_at.pop() {
			if !looked_at.insert(id) {
				continue;
			}
			let Some(recorded) = self.state.storage().get(id)? else {
				continue;
			};
			let note = recorded.statement.qualifiers.get(&fields::MIGRATED_FROM);
			if let Some((_, named)) = note.and_then(migration::read_note) {
				to_look_at.extend(named);
				continue;
			}
			let changes = stated_by(self.state, self.changes, id)?;
			let mut saw = changes.is_empty();
			for change in changes {
				if self.changes.builds_on(deletion, change)? {
					saw = true;
					break;
				}
			}
			if !saw {
				return Ok(false);
			}
		}
		Ok(true)
	}
}

impl Found {
	/// What was found in a folder with a path, `within`, which is in `depth` folders below
	/// the top, itself included.
	fn in_folder(child: Child, within: Option<usize>, folder: &str, depth: usize) -> Self {
		let path = match &child.name {
			None => Err(Some(NoPath::Name)),
			Some(_) if depth > DEEPEST => Err(Some(NoPath::Depth)),
			Some(name) if folder.is_empty() => Ok(name.clone()),
			Some(name) => Ok(format!("{folder}/{name}")),
		};
		Self {
			child,
			within,
			path,
			depth,
		}
	}
}

/// A name in Unicode's composed form (NFC), in which names are compared.
fn composed(name: &str) -> String {
	name.nfc().collect()
}

/// Whether a path can hold a name.
fn is_name(name: &str) -> bool {
	!matches!(name, "" | "." | "..") && !name.contains(['/', '\0'])
}
