//! What a folder of a space holds, as the space's statements say: its files, links, folders
//! and Git repositories by path, with the versions of each merged, and what was deleted from
//! it. Where things are, and what a deletion takes, `nibkeep-files` tells
//! ([specification: files and folders]).
//!
//! [specification: files and folders]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/files.md

use std::cell::{OnceCell, RefCell};
use std::collections::{BTreeMap, BTreeSet};

use nibkeep_base::{EntityId, Hash, SpaceId, StatementId};
use nibkeep_files::{AtPath, Changes, Contents, Folders, Kind, NoPath};
use nibkeep_log::{ChangeId, History as _, Log, Status};
use nibkeep_model::storage::Statements;
use nibkeep_model::{FieldName, Name, Operation, State, Value, fields};
use nibkeep_std::{
	CONTENT, EXECUTABLE, IN_TREE, LINK_TARGET, PARENT_FOLDER, SECRET_CONTENT, SECRET_FILE,
	TREE_PATH,
};
use nibkeep_store::{LogFile, StateFile};
use nibkeep_time::Timestamp;

use super::compare::PendingFolder;
use super::index::{Entry, Version};
use super::turning::way_in_tree;
use super::{Change, branches, compare, is_safe_path, layout, repositories, write};
use crate::NodeError;
use crate::library::{Library, Space};

/// A file or a link in a folder, as the state says.
#[derive(Clone, Debug)]
pub(super) struct Current {
	pub(super) entity: EntityId,
	/// Its version, or `None` for a file whose content a purge took away.
	pub(super) version: Option<Version>,
}

/// What a folder holds, as the state says.
#[derive(Debug, Default)]
pub(super) struct FolderState {
	pub(super) by_path: BTreeMap<String, Current>,
	pub(super) by_entity: BTreeMap<EntityId, String>,
	/// The folders at each path, shown as one, the one where new things go first; at the
	/// empty path, the folder itself.
	pub(super) folders: BTreeMap<String, Vec<EntityId>>,
	/// The path of each folder.
	pub(super) folder_at: BTreeMap<EntityId, String>,
	/// Whether the folder itself is deleted, with all it holds.
	pub(super) gone: bool,
	/// The paths whose values clash with each other.
	pub(super) competing: BTreeSet<String>,
	/// The deleted files and links, by their last paths: what a file restored at its path
	/// is again.
	pub(super) deleted: BTreeMap<String, Current>,
	/// The version of each file and link that is not deleted, its own, also of one that
	/// shares its path with another.
	pub(super) own: BTreeMap<EntityId, Option<Version>>,
	/// The files and links with several versions, as when two devices committed one file
	/// apart, and what became of them.
	pub(super) branched: BTreeMap<EntityId, Branched>,
	/// The texts of merges of branches, by their hashes, which no blob holds.
	pub(super) texts: BTreeMap<Hash, Vec<u8>>,
	/// The statements behind each file and link.
	pub(super) heads: BTreeMap<EntityId, Heads>,
	/// The files and links at each path that holds several, the one recorded first before
	/// the others: the path's own.
	pub(super) rivals: BTreeMap<String, Vec<EntityId>>,
	/// The secret files, whose content only the space's secrets open.
	pub(super) secret: BTreeSet<EntityId>,
	/// The secret files that were made outside the folder, and which another device's change
	/// brought into it: written only once the person agrees.
	pub(super) brought: BTreeSet<EntityId>,
	/// The secret files whose versions this replica cannot read now, as its secrets are
	/// locked or not on this device, and of which its copy holds nothing, by path.
	pub(super) sealed: BTreeMap<String, EntityId>,
	/// Every path that a secret file has had here: a new file there is secret too.
	pub(super) secret_paths: BTreeSet<String>,
	/// The Git repositories, at the paths that a folder on disk may hold.
	pub(super) repositories: BTreeMap<EntityId, repositories::Recorded>,
	/// What the folder holds that no place shows, by path or by name, with why.
	pub(super) unshown: Vec<(String, String)>,
	/// What the parts here of commits that are not whole say something of, with its path then:
	/// none of it is shown, and no deletion may take it unseen.
	pub(super) awaited: BTreeMap<EntityId, String>,
	/// The last changes that the space held when this was read.
	pub(super) read_up_to: BTreeSet<ChangeId>,
}

/// The current statements behind a file or a link, by what they say.
#[derive(Clone, Debug, Default)]
pub(super) struct Heads {
	/// Of its content, or its target.
	pub(super) content: Vec<StatementId>,
	pub(super) executable: Vec<StatementId>,
}

impl Heads {
	pub(super) fn all(&self) -> impl Iterator<Item = StatementId> {
		self.content.iter().chain(&self.executable).copied()
	}
}

/// What became of the versions of a file or a link that has several.
#[derive(Clone, Debug)]
pub(super) struct Branched {
	/// The versions, each once, in the order of their statements' IDs.
	pub(super) versions: Vec<Version>,
	/// Whether they clash.
	pub(super) clash: bool,
	/// Whether this device cannot read what their merge needs: the first stands in.
	pub(super) missing: bool,
}

impl FolderState {
	/// What a folder that a commit is about to make holds: nothing.
	pub(super) fn of_new_folder(folder: EntityId) -> Self {
		Self {
			folders: BTreeMap::from([(String::new(), vec![folder])]),
			folder_at: BTreeMap::from([(folder, String::new())]),
			..Self::default()
		}
	}

	/// The text of a version that no blob holds, as it merges branches.
	pub(super) fn text_of(&self, version: &Version) -> Option<&[u8]> {
		match version {
			Version::File { content, .. } => self.texts.get(content).map(Vec::as_slice),
			Version::Link { .. } => None,
		}
	}

	/// What to write of a version.
	pub(super) fn content<'a>(&'a self, version: &'a Version, secret: bool) -> write::Content<'a> {
		match (self.text_of(version), version) {
			(Some(text), Version::File { executable, .. }) => {
				write::Content::bytes(text, *executable, secret)
			}
			_ => write::Content::of(version, secret),
		}
	}

	/// The contents that the version shown of a file merges, if no blob holds it.
	pub(super) fn parts_of(&self, entity: EntityId) -> Vec<Hash> {
		let own = self.own.get(&entity).and_then(Option::as_ref);
		match (self.branched.get(&entity), own) {
			(Some(branched), Some(own))
				if !branched.missing
					&& !branched.clash
					&& !branched
						.versions
						.iter()
						.any(|version| compare::same_content(version, own)) =>
			{
				branched
					.versions
					.iter()
					.filter_map(|version| match version {
						Version::File { content, .. } => Some(*content),
						Version::Link { .. } => None,
					})
					.collect()
			}
			_ => Vec::new(),
		}
	}

	/// The files and links at the path of `entity`, itself among them, the path's own first.
	pub(super) fn beside(&self, entity: EntityId) -> Vec<EntityId> {
		self.by_entity
			.get(&entity)
			.and_then(|path| self.rivals.get(path))
			.cloned()
			.unwrap_or_else(|| vec![entity])
	}

	/// Whether two files or links at one path are one to the person: the same content or
	/// target, both secret or neither.
	pub(super) fn alike(&self, one: EntityId, other: EntityId) -> bool {
		let own = |entity| self.own.get(&entity).and_then(Option::as_ref);
		self.is_secret(one) == self.is_secret(other)
			&& matches!((own(one), own(other)), (Some(a), Some(b)) if compare::same_content(a, b))
	}

	/// The other files and links at the path of `entity` that clash with it.
	pub(super) fn clashing_beside(&self, entity: EntityId) -> Vec<EntityId> {
		self.beside(entity)
			.into_iter()
			.filter(|other| *other != entity && !self.alike(entity, *other))
			.collect()
	}

	/// The statements behind a file or a link, and behind the others at its path: what a copy
	/// that has all of them has seen.
	pub(super) fn all_heads(&self, entity: EntityId) -> BTreeSet<StatementId> {
		self.beside(entity)
			.iter()
			.filter_map(|beside| self.heads.get(beside))
			.flat_map(Heads::all)
			.collect()
	}

	/// Whether versions clash at a file or a link, its own or those of the files at its path.
	pub(super) fn clashes(&self, entity: EntityId) -> bool {
		self.branched
			.get(&entity)
			.is_some_and(|branched| branched.clash)
			|| !self.clashing_beside(entity).is_empty()
	}

	/// The statements that a copy holding the first of what clashes at a file builds on, with
	/// the version it holds: what a clone writes, for the next pull to bring the rest.
	pub(super) fn first_of(&self, entity: EntityId) -> (BTreeSet<StatementId>, Option<Version>) {
		let own = self.own.get(&entity).cloned().flatten();
		let Some(heads) = self.heads.get(&entity) else {
			return (BTreeSet::new(), own);
		};
		let branched = self.branched.get(&entity).filter(|branched| branched.clash);
		let content = if branched.is_some() {
			heads.content.iter().take(1)
		} else {
			heads.content.iter().take(heads.content.len())
		};
		let seen = content.chain(&heads.executable).copied().collect();
		let version = match (branched, &own) {
			(Some(branched), Some(own)) => branched
				.versions
				.first()
				.map(|first| first.with_bit(compare::is_executable(Some(own)))),
			_ => own,
		};
		(seen, version)
	}

	/// Stands in, for each secret file that this replica cannot read now, the version that
	/// its copy here held when it was last written or recorded, as the index says, so that
	/// the copy is neither written over nor deleted, and nothing of it is taken for a change,
	/// until the secrets open what the space holds.
	pub(super) fn fill_sealed(&mut self, entries: &BTreeMap<String, Entry>) {
		for (path, entity) in std::mem::take(&mut self.sealed) {
			let Some(entry) = entries.values().find(|entry| entry.entity == entity) else {
				self.sealed.insert(path, entity);
				continue;
			};
			let version = Some(entry.version.clone());
			self.own.insert(entity, version.clone());
			// The statements of its content are sealed too: the copy builds on those it did.
			let heads = self.heads.entry(entity).or_default();
			let known: BTreeSet<StatementId> = heads.all().collect();
			heads.content = entry.heads.difference(&known).copied().collect();
			if let Some(there) = self.by_path.get(&path) {
				let first = there.entity;
				self.competing.insert(path.clone());
				self.rivals
					.entry(path.clone())
					.or_insert_with(|| vec![first])
					.push(entity);
			} else {
				self.by_path
					.insert(path.clone(), Current { entity, version });
			}
			self.by_entity.insert(entity, path);
		}
	}

	/// Whether a file is a secret one.
	pub(super) fn is_secret(&self, entity: EntityId) -> bool {
		self.secret.contains(&entity)
	}

	/// Whether `entity` is at `path`.
	pub(super) fn at(&self, entity: EntityId, path: &str) -> bool {
		self.by_entity.get(&entity).is_some_and(|at| at == path)
	}

	/// Whether the state holds `version` of `entity`, wherever it is.
	pub(super) fn has_version(&self, entity: EntityId, version: &Version) -> bool {
		self.own
			.get(&entity)
			.is_some_and(|own| own.as_ref() == Some(version))
	}

	/// The path and version of an entity, if the folder holds it; of a file that shares its
	/// path with another, its own version.
	pub(super) fn version_of(&self, entity: EntityId) -> Option<(String, Option<Version>)> {
		let path = self.by_entity.get(&entity)?;
		Some((path.clone(), self.own.get(&entity).cloned().flatten()))
	}
}

/// Whether what is at `was` in the state `before` and at `now` in `after`, a file or a folder,
/// is in one folder in both, by one name: moved, if at all, with a folder that it is in.
pub(super) fn stayed(
	(before, was): (&FolderState, &str),
	(after, now): (&FolderState, &str),
) -> bool {
	let ((was_in, was), (is_in, is)) = (split(was), split(now));
	let same_folder = || {
		let (Some(before), Some(after)) = (before.folders.get(was_in), after.folders.get(is_in))
		else {
			return was_in == is_in;
		};
		before.iter().any(|folder| after.contains(folder))
	};
	was == is && same_folder()
}

/// How the folders in a folder differ between two states of it: those made, deleted, and
/// moved or renamed by themselves, each at its later path, or where it was.
pub(super) fn folders_between(before: &FolderState, after: &FolderState) -> Vec<PendingFolder> {
	let mut changed: BTreeMap<String, Change> = BTreeMap::new();
	let known = |state: &FolderState, folders: &[EntityId]| {
		(folders.iter()).any(|folder| state.folder_at.contains_key(folder))
	};
	for (path, folders) in &after.folders {
		if !path.is_empty() && !known(before, folders) {
			changed.insert(path.clone(), Change::New);
		}
	}
	for (path, folders) in &before.folders {
		if !path.is_empty() && !known(after, folders) {
			changed.insert(path.clone(), Change::Deleted);
		}
	}
	for (folder, was) in &before.folder_at {
		if let Some(now) = after.folder_at.get(folder)
			&& !stayed((before, was), (after, now))
		{
			let from = format!("{was}/");
			changed.insert(now.clone(), Change::Moved { from });
		}
	}
	(changed.into_iter())
		.map(|(path, change)| PendingFolder {
			path,
			held: None,
			change,
			stale: false,
			on_disk: None,
		})
		.collect()
}

/// What the log knows of the changes of a space, for the rules of `nibkeep-files`. What it
/// tells is kept, as many statements came in one change.
pub(in crate::library) struct LogChanges<'a> {
	open: &'a Space,
	built_on: RefCell<BTreeMap<(ChangeId, ChangeId), bool>>,
	purges: RefCell<BTreeMap<ChangeId, Again>>,
}

/// What a purge states again, by the change that each came from: nothing for a change that is
/// no purge, or whose payload this replica lacks.
#[derive(Default)]
struct Again {
	statements: BTreeMap<StatementId, ChangeId>,
	retractions: BTreeMap<StatementId, ChangeId>,
}

impl<'a> LogChanges<'a> {
	/// What the log of a space that is open tells of its changes.
	pub(in crate::library) fn of(open: &'a Space) -> Self {
		Self {
			open,
			built_on: RefCell::default(),
			purges: RefCell::default(),
		}
	}

	pub(super) fn log(&self) -> &'a Log<StateFile, LogFile> {
		self.open.stored.log()
	}

	/// What `of` finds in what a change states again.
	fn again(
		&self,
		purge: ChangeId,
		of: impl Fn(&Again) -> Option<ChangeId>,
	) -> Result<Option<ChangeId>, NodeError> {
		if let Some(again) = self.purges.borrow().get(&purge) {
			return Ok(of(again));
		}
		let mut again = Again::default();
		let is_purge = self
			.log()
			.change(purge)?
			.is_some_and(|change| !change.purges().is_empty());
		if is_purge && let Some(payload) = self.log().payload(purge, &self.open.keys)? {
			for (from, restated) in payload.restated {
				again
					.statements
					.extend(restated.sealed.keys().map(|&id| (id, from)));
				for operation in &restated.operations {
					match operation {
						Operation::Assert { statement, .. } => {
							again.statements.insert(statement.id, from);
						}
						Operation::Retract { statements, .. }
						| Operation::RetractSecret { statements } => {
							again
								.retractions
								.extend(statements.iter().map(|&id| (id, from)));
						}
						Operation::Unknown(_) => {}
					}
				}
			}
		}
		let found = of(&again);
		self.purges.borrow_mut().insert(purge, again);
		Ok(found)
	}
}

impl Changes for LogChanges<'_> {
	type Error = NodeError;

	fn builds_on(&self, later: ChangeId, earlier: ChangeId) -> Result<bool, NodeError> {
		if later == earlier {
			return Ok(true);
		}
		if let Some(&known) = self.built_on.borrow().get(&(later, earlier)) {
			return Ok(known);
		}
		let builds_on = self.log().is_ancestor_of(earlier, later)?;
		self.built_on
			.borrow_mut()
			.insert((later, earlier), builds_on);
		Ok(builds_on)
	}

	fn restated_from(
		&self,
		purge: ChangeId,
		statement: StatementId,
	) -> Result<Option<ChangeId>, NodeError> {
		self.again(purge, |again| again.statements.get(&statement).copied())
	}

	fn removal_restated_from(
		&self,
		purge: ChangeId,
		statement: StatementId,
	) -> Result<Option<ChangeId>, NodeError> {
		self.again(purge, |again| again.retractions.get(&statement).copied())
	}

	fn next_of_author(&self, change: ChangeId, at_most: usize) -> Result<Vec<ChangeId>, NodeError> {
		Ok(self.log().next_of_author(change, at_most)?)
	}

	fn is_awaited(&self, change: ChangeId) -> Result<bool, NodeError> {
		Ok(self.log().history().status(change)? == Some(Status::Pending))
	}
}

/// What reading a state of a folder needs beside the state: the space's log as it is now, with
/// the histories of all that a past or partial state holds, and the content of versions, for
/// the merges of branches.
pub(super) struct Reading<'a> {
	pub(super) library: &'a Library,
	pub(super) space: SpaceId,
	pub(super) open: &'a Space,
	pub(super) changes: LogChanges<'a>,
	/// The merges that this replica's copy holds, by file, which are not made again.
	pub(super) known: BTreeMap<EntityId, &'a Entry>,
}

impl Library {
	/// What reading states of folders of a space needs beside the states.
	pub(super) fn reading_folders(&self, space: SpaceId) -> Result<Reading<'_>, NodeError> {
		let open = self.space(space)?;
		Ok(Reading {
			library: self,
			space,
			open,
			changes: LogChanges::of(open),
			known: BTreeMap::new(),
		})
	}
}

/// What the versions of a file merge to: the version to show, its text if no blob holds it,
/// and what became of the versions, if they are several.
type Merged = (Option<Version>, Option<Vec<u8>>, Option<Branched>);

impl<'a> Reading<'a> {
	/// Takes the merges that the copy's entries hold as made already.
	pub(super) fn knowing(mut self, entries: &'a BTreeMap<String, Entry>) -> Self {
		self.known = entries
			.values()
			.filter(|entry| !entry.parts.is_empty())
			.map(|entry| (entry.entity, entry))
			.collect();
		self
	}

	/// What the versions of a file or a link, each with its statement, merge to, with the
	/// executable bit `executable`.
	fn merged(
		&self,
		(entity, secret): (EntityId, bool),
		versions: &[(StatementId, Version)],
		executable: bool,
	) -> Result<Merged, NodeError> {
		let all = distinct(
			versions
				.iter()
				.map(|(_, version)| version.clone())
				.collect(),
		);
		if all.len() < 2 {
			return Ok((all.into_iter().next(), None, None));
		}
		let branched = |clash: bool, missing: bool| {
			Some(Branched {
				versions: all.clone(),
				clash,
				missing,
			})
		};
		if let Some(entry) = self.known.get(&entity) {
			let same = all.len() == entry.parts.len()
				&& all.iter().all(
					|version| matches!(version, Version::File { content, .. } if entry.parts.contains(content)),
				);
			if same && versions.iter().all(|(id, _)| entry.heads.contains(id)) {
				let version = entry.version.with_bit(executable);
				return Ok((Some(version), None, branched(false, false)));
			}
		}
		let heads: Vec<StatementId> = versions.iter().map(|(id, _)| *id).collect();
		let live = self.open.stored.log().state();
		let mut history = self.library.branches(self.space, live, (entity, secret));
		let Some(shown) = history.shown(&heads, nibkeep_merge::Side::Ours)? else {
			return Ok((all.first().cloned(), None, branched(false, true)));
		};
		let version = shown.piece.version.with_bit(executable);
		let text = shown.piece.text.filter(|_| !all.contains(&version));
		Ok((Some(version), text, branched(shown.clash, false)))
	}
}

/// What `folder`, or the top of the space, holds in `state`: versions made apart are merged,
/// and where they clash, the one in the statement with the smallest ID stands, its path among
/// the competing. What has a path that nothing may be written at, as a faulty or hostile
/// replica could record, is left out, and listed. Where the space's secrets are locked, a
/// secret file whose content shows not is sealed, rather than purged.
pub(super) fn read_state<S: Statements>(
	state: &State<S>,
	folder: EntityId,
	reading: &Reading<'_>,
) -> Result<FolderState, NodeError>
where
	NodeError: From<S::Error>,
{
	let folders = Folders::read(state, reading.space, &reading.changes)?;
	let mut contents = folders.contents(folder)?;
	leave_out_moved(state, reading, &mut contents)?;
	let mut read = FolderState {
		gone: contents.deleted,
		..FolderState::default()
	};
	for &folder in &contents.folders {
		read.folder_at.insert(folder, String::new());
	}
	read.folders.insert(String::new(), contents.folders);
	let secrets = OnceCell::new();
	for (path, at) in contents.paths {
		if !is_safe_path(&path) {
			read.unshown.push((path, UNSAFE.to_owned()));
			continue;
		}
		let blocked = !at.folders.is_empty();
		for &folder in &at.folders {
			read.folder_at.insert(folder, path.clone());
		}
		if blocked {
			read.folders.insert(path.clone(), at.folders);
		}
		let mut there = Vec::new();
		for (entity, kind) in at.files {
			if blocked {
				let why = "a folder has its name, so rename one of them".to_owned();
				read.unshown.push((path.clone(), why));
			} else if kind == Kind::Repository {
				let recorded = repositories::read_repository(state, entity, &path)?;
				read.repositories.insert(entity, recorded);
			} else if read_file(state, reading, (entity, kind), &path, &mut read)? {
				there.push(entity);
			}
		}
		put_at_path(&mut read, path, there);
	}
	for (path, at) in contents.taken {
		if is_safe_path(&path)
			&& let Some((deleted, kind)) = deleted_last(state, &at)?
		{
			if kind == Kind::SecretFile {
				read.secret.insert(deleted.entity);
			}
			read.deleted.insert(path, deleted);
		}
	}
	for (entity, why) in contents.apart {
		let name = state
			.last_written(entity, &fields::NAME)?
			.and_then(|name| name.value.as_name_text().map(str::to_owned))
			.unwrap_or_else(|| entity.to_string());
		let why = match why {
			NoPath::Name => UNSAFE,
			NoPath::Depth => "it is in too many folders",
		};
		read.unshown.push((name, why.to_owned()));
	}
	read_secret_places(state, reading, (&folders, folder), (&secrets, &mut read))?;
	Ok(read)
}

/// Takes out of a folder's contents what moved to another space that this replica holds, which
/// is shown there, with all that was in it ([specification: deletions]).
///
/// [specification: deletions]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/files.md
pub(super) fn leave_out_moved<S: Statements>(
	state: &State<S>,
	reading: &Reading<'_>,
	contents: &mut Contents,
) -> Result<(), NodeError>
where
	NodeError: From<S::Error>,
{
	let mut moved = BTreeSet::new();
	for recorded in state.storage().in_field(&fields::MOVED_INTO)? {
		let entity = state.canonical(recorded.statement.entity)?;
		if !state.current(entity, &fields::MOVED_INTO)?.is_empty()
			&& reading.library.moved_into(reading.space, entity)?.is_some()
		{
			moved.insert(entity);
		}
	}
	if moved.is_empty() {
		return Ok(());
	}
	let mut gone: Vec<String> = Vec::new();
	for (path, at) in &mut contents.paths {
		// Each path comes after that of the folder it is in.
		if gone.iter().any(|folder| layout::is_within(path, folder)) {
			(at.folders, at.files) = Default::default();
			continue;
		}
		let was_folder = !at.folders.is_empty();
		at.folders.retain(|folder| !moved.contains(folder));
		at.files.retain(|(file, _)| !moved.contains(file));
		if was_folder && at.folders.is_empty() {
			gone.push(path.clone());
		}
	}
	(contents.paths).retain(|_, at| !(at.folders.is_empty() && at.files.is_empty()));
	Ok(())
}

/// Why something at a path that nothing may be written at is not shown.
const UNSAFE: &str = "no file on a disk may have its name";

/// Reads the file or link `entity`, at `path`, into `read`; `false` if it is sealed, so that
/// nothing can be shown of it.
fn read_file<S: Statements>(
	state: &State<S>,
	reading: &Reading<'_>,
	(entity, kind): (EntityId, Kind),
	path: &str,
	read: &mut FolderState,
) -> Result<bool, NodeError>
where
	NodeError: From<S::Error>,
{
	let is_secret = kind == Kind::SecretFile;
	if is_secret {
		read.secret.insert(entity);
	}
	let live = reading.open.stored.log().state();
	let (bits, executable, versions) = versions_of(state, live, (entity, kind))?;
	read.heads.insert(
		entity,
		Heads {
			content: versions.iter().map(|(id, _)| *id).collect(),
			executable: bits.iter().map(|(id, _)| *id).collect(),
		},
	);
	if is_secret && versions.is_empty() && !reading.library.secrets_unlocked(reading.space) {
		// Sealed, not purged: which version the space holds, the secrets alone tell.
		read.sealed.insert(path.to_owned(), entity);
		return Ok(false);
	}
	let (version, text, branched) = reading.merged((entity, is_secret), &versions, executable)?;
	if let (Some(text), Some(Version::File { content, .. })) = (text, &version) {
		read.texts.insert(*content, text);
	}
	if let Some(branched) = branched {
		if branched.clash {
			read.competing.insert(path.to_owned());
		}
		read.branched.insert(entity, branched);
	}
	read.own.insert(entity, version);
	read.by_entity.insert(entity, path.to_owned());
	Ok(true)
}

/// Puts the files and links read at their path, the one recorded first before the others: the
/// path's own, so that every device keeps the same, and the others its rivals.
fn put_at_path(read: &mut FolderState, path: String, there: Vec<EntityId>) {
	let Some(&entity) = there.first() else {
		return;
	};
	let version = read.own.get(&entity).cloned().flatten();
	read.by_path
		.insert(path.clone(), Current { entity, version });
	if there.len() > 1 {
		read.rivals.insert(path.clone(), there);
		if !read.clashing_beside(entity).is_empty() {
			read.competing.insert(path);
		}
	}
}

/// Of the files and links that were at a path, the one deleted last, with the first of its
/// versions and its kind: one that went with its folder last of all.
fn deleted_last<S: Statements>(
	state: &State<S>,
	at: &AtPath,
) -> Result<Option<(Current, Kind)>, NodeError>
where
	NodeError: From<S::Error>,
{
	let mut last: Option<((bool, Option<Timestamp>), EntityId, Kind)> = None;
	for &(entity, kind) in &at.files {
		if kind == Kind::Repository {
			continue;
		}
		let when = deleted_at(state, entity)?;
		let when = (when.is_none(), when);
		if last.is_none_or(|(known, ..)| when >= known) {
			last = Some((when, entity, kind));
		}
	}
	let Some((_, entity, kind)) = last else {
		return Ok(None);
	};
	let executable = state
		.last_written(entity, &EXECUTABLE)?
		.is_some_and(|bit| bit.value == Value::Boolean(true));
	let version = versions_in(state, (entity, kind), executable)?
		.into_iter()
		.next()
		.map(|(_, version)| version);
	Ok(Some((Current { entity, version }, kind)))
}

/// When something was deleted last by a deletion of its own.
pub(super) fn deleted_at<S: Statements>(
	state: &State<S>,
	entity: EntityId,
) -> Result<Option<Timestamp>, NodeError>
where
	NodeError: From<S::Error>,
{
	let mut last = None;
	for deletion in state.current(entity, &fields::DELETED)? {
		if deletion.value == Value::Boolean(true) {
			last = last.max(state.recorded(deletion.id)?);
		}
	}
	Ok(last)
}

/// The executable bits of a file, with what they merge to, and its versions, with their
/// statements, of its content, or of a link's target.
#[allow(clippy::type_complexity, reason = "three results, read once")]
fn versions_of<S: Statements>(
	state: &State<S>,
	live: &nibkeep_log::SpaceState<StateFile>,
	(entity, kind): (EntityId, Kind),
) -> Result<(Vec<(StatementId, bool)>, bool, Vec<(StatementId, Version)>), NodeError>
where
	NodeError: From<S::Error>,
{
	let bits: Vec<(StatementId, bool)> = values(state, entity, &EXECUTABLE)?
		.into_iter()
		.filter_map(|(id, value)| match value {
			Value::Boolean(set) => Some((id, set)),
			_ => None,
		})
		.collect();
	let executable = branches::merged_bit(live, entity, &bits)?;
	let versions = versions_in(state, (entity, kind), executable)?;
	Ok((bits, executable, versions))
}

/// The versions of a file or a link, with their statements, in the order of their IDs, each
/// with the executable bit given.
fn versions_in<S: Statements>(
	state: &State<S>,
	(entity, kind): (EntityId, Kind),
	executable: bool,
) -> Result<Vec<(StatementId, Version)>, NodeError>
where
	NodeError: From<S::Error>,
{
	let is_link = kind == Kind::Link;
	let field = match kind {
		Kind::Link => &LINK_TARGET,
		Kind::SecretFile => &SECRET_CONTENT,
		_ => &CONTENT,
	};
	Ok(values(state, entity, field)?
		.into_iter()
		.filter_map(|(id, value)| match value {
			Value::Text(target) if is_link => Some((id, Version::Link { target })),
			Value::Blob { hash: content, .. } if !is_link => Some((
				id,
				Version::File {
					content,
					executable,
				},
			)),
			_ => None,
		})
		.collect())
}

/// The current values of a field, each with its statement, in the order of their IDs.
fn values<S: Statements>(
	state: &State<S>,
	entity: EntityId,
	field: &FieldName,
) -> Result<Vec<(StatementId, Value)>, NodeError>
where
	NodeError: From<S::Error>,
{
	let mut statements = state.current(entity, field)?;
	statements.sort_by_key(|statement| statement.id);
	Ok(statements
		.into_iter()
		.map(|statement| (statement.id, statement.value.clone()))
		.collect())
}

/// The values, each once, in their order: one value stated twice, as by two devices that
/// settled one clash apart, is one value, not two that compete.
fn distinct<T: PartialEq>(values: Vec<T>) -> Vec<T> {
	let mut kept = Vec::new();
	for value in values {
		if !kept.contains(&value) {
			kept.push(value);
		}
	}
	kept
}

/// Reads into `read` every path that a secret file of the space has had in the folder, and
/// which of the secret files there were made outside it.
fn read_secret_places<S: Statements>(
	state: &State<S>,
	reading: &Reading<'_>,
	(folders, folder): (&Folders<'_, S, LogChanges<'_>>, EntityId),
	(all, read): (&OnceCell<BTreeSet<EntityId>>, &mut FolderState),
) -> Result<(), NodeError>
where
	NodeError: From<S::Error>,
{
	let mut found = BTreeSet::new();
	for recorded in state.storage().typed(&SECRET_FILE)? {
		found.insert(state.canonical(recorded.statement.entity)?);
	}
	for &secret in all.get_or_init(|| found) {
		let mut names = BTreeSet::new();
		for id in state.storage().of_field(secret, &fields::NAME)? {
			if let Some(recorded) = state.storage().get(id)?
				&& let Some(name) = recorded.statement.value.as_name_text()
			{
				names.insert(Name::new(name).full().to_owned());
			}
		}
		let mut homes = BTreeSet::from([folders.home(secret)?]);
		// In a tree, the earlier shape of a folder, its path said where it was.
		let mut trees = BTreeSet::new();
		for id in state.storage().of_field(secret, &IN_TREE)? {
			if let Some(recorded) = state.storage().get(id)?
				&& let Value::Reference(tree) = recorded.statement.value
			{
				trees.insert(state.canonical(tree)?);
			}
		}
		if !trees.is_empty() {
			for id in state.storage().of_field(secret, &TREE_PATH)? {
				let recorded = state.storage().get(id)?;
				let Some(path) =
					(recorded.as_ref()).and_then(|path| path.statement.value.as_text())
				else {
					continue;
				};
				let name = path.rsplit_once('/').map_or(path, |(_, name)| name);
				names.insert(name.to_owned());
				for &tree in &trees {
					if let Some(at) = read.folder_at.get(&tree) {
						read.secret_paths.insert(joined(at, path));
					}
					if let Some(&home) = way_in_tree(reading.space, tree, path).first() {
						homes.insert(state.canonical(home)?);
					}
				}
			}
		}
		for id in state.storage().of_field(secret, &PARENT_FOLDER)? {
			if let Some(recorded) = state.storage().get(id)?
				&& let Value::Reference(home) = recorded.statement.value
			{
				homes.insert(state.canonical(home)?);
			}
		}
		for home in homes {
			let Some(at) = read.folder_at.get(&home) else {
				continue;
			};
			for name in &names {
				read.secret_paths.insert(joined(at, name));
			}
		}
		if (read.by_entity.contains_key(&secret)
			|| read.sealed.values().any(|sealed| *sealed == secret))
			&& !made_inside(state, reading, secret, (folder, &read.folders[""]))?
		{
			read.brought.insert(secret);
		}
	}
	Ok(())
}

/// Whether a file was in the folder `folder`, or in one shown as it, at any depth, when it was
/// made: by the homes that the change which made it had seen, as another replica can state a
/// home, but no change that this one builds on.
fn made_inside<S: Statements>(
	state: &State<S>,
	reading: &Reading<'_>,
	file: EntityId,
	(folder, shown_as): (EntityId, &[EntityId]),
) -> Result<bool, NodeError>
where
	NodeError: From<S::Error>,
{
	let storage = state.storage();
	let mut made = None;
	for id in storage.of_field(file, &fields::TYPE)? {
		if let Some(recorded) = storage.get(id)? {
			let at = (recorded.at, id);
			if made.is_none_or(|(known, _)| at < known) {
				made = Some((at, change_of(reading, &recorded)?));
			}
		}
	}
	let made = made.and_then(|(_, change)| change);
	let top = nibkeep_files::top(reading.space);
	let mut at = file;
	let mut looked_at = BTreeSet::new();
	while looked_at.insert(at) {
		if at == folder || shown_as.contains(&at) {
			return Ok(true);
		}
		if at == top {
			return Ok(false);
		}
		// The home it had then, or in a tree, the earlier shape of a folder, those that its path
		// went through: the last that the change had seen.
		let home = last_seen(state, reading, (at, &PARENT_FOLDER), made)?;
		let path = last_seen(state, reading, (at, &TREE_PATH), made)?;
		let in_tree = path.filter(|(at, _)| home.as_ref().is_none_or(|(known, _)| at > known));
		let way = if let Some((_, Value::Text(path))) = in_tree
			&& let Some((_, Value::Reference(tree))) =
				last_seen(state, reading, (at, &IN_TREE), made)?
		{
			way_in_tree(reading.space, state.canonical(tree)?, &path)
		} else if let Some((_, Value::Reference(home))) = home {
			vec![home]
		} else {
			vec![top]
		};
		for home in way {
			at = state.canonical(home)?;
			if at == folder || shown_as.contains(&at) {
				return Ok(true);
			}
		}
	}
	Ok(false)
}

/// A value, with when it was recorded and in which statement.
type Said = ((Timestamp, StatementId), Value);

/// The last value of a field of `entity` that the change `made` had seen, with when it was
/// recorded.
fn last_seen<S: Statements>(
	state: &State<S>,
	reading: &Reading<'_>,
	(entity, field): (EntityId, &FieldName),
	made: Option<ChangeId>,
) -> Result<Option<Said>, NodeError>
where
	NodeError: From<S::Error>,
{
	let storage = state.storage();
	let mut last: Option<Said> = None;
	for id in storage.of_field(entity, field)? {
		let Some(recorded) = storage.get(id)? else {
			continue;
		};
		let seen = match (made, change_of(reading, &recorded)?) {
			(Some(made), Some(change)) => reading.changes.builds_on(made, change)?,
			(_, None) => true,
			(None, Some(_)) => false,
		};
		let when = (recorded.at, id);
		if seen && last.as_ref().is_none_or(|(known, _)| when > *known) {
			last = Some((when, recorded.statement.value.clone()));
		}
	}
	Ok(last)
}

/// The change that a statement came in, or the one it came from if a purge states it again.
pub(super) fn change_of(
	reading: &Reading<'_>,
	recorded: &nibkeep_model::storage::Recorded<'_>,
) -> Result<Option<ChangeId>, NodeError> {
	let Some(change) = recorded.change.map(ChangeId::from_hash) else {
		return Ok(None);
	};
	if recorded.restated.is_none() {
		return Ok(Some(change));
	}
	let from = reading
		.changes
		.restated_from(change, recorded.statement.id)?;
	Ok(Some(from.unwrap_or(change)))
}

/// The path of `name` in the folder at `folder`, which is empty for the topmost.
pub(super) fn joined(folder: &str, name: &str) -> String {
	if folder.is_empty() {
		name.to_owned()
	} else {
		format!("{folder}/{name}")
	}
}

/// The folder that a path is in, empty for the topmost, and its last name.
pub(super) fn split(path: &str) -> (&str, &str) {
	path.rsplit_once('/').unwrap_or(("", path))
}

/// What a file or a link is by itself, wherever it is: at the empty path. `None` if it is none.
pub(super) fn read_alone<S: Statements>(
	state: &State<S>,
	entity: EntityId,
	reading: &Reading<'_>,
) -> Result<Option<FolderState>, NodeError>
where
	NodeError: From<S::Error>,
{
	let folders = Folders::read(state, reading.space, &reading.changes)?;
	let Some(kind @ (Kind::File | Kind::SecretFile | Kind::Link)) = folders.kind(entity)? else {
		return Ok(None);
	};
	let mut read = FolderState::default();
	if read_file(state, reading, (entity, kind), "", &mut read)? {
		put_at_path(&mut read, String::new(), vec![entity]);
	}
	Ok(Some(read))
}

/// What differs between a folder's state with the parts of commits that are not whole,
/// `whole`, and the one shown: what those parts say something of, each with its path in the
/// first, or else in the second.
pub(super) fn awaited(whole: &FolderState, shown: &FolderState) -> BTreeMap<EntityId, String> {
	let mut awaited = BTreeMap::new();
	for state in [shown, whole] {
		for (&entity, path) in &state.by_entity {
			let same = whole.by_entity.get(&entity) == shown.by_entity.get(&entity)
				&& whole.all_heads(entity) == shown.all_heads(entity);
			if !same {
				awaited.insert(entity, path.clone());
			}
		}
		for (&entity, path) in &state.folder_at {
			if whole.folder_at.get(&entity) != shown.folder_at.get(&entity) {
				awaited.insert(entity, path.clone());
			}
		}
		for (&entity, recorded) in &state.repositories {
			let path = |state: &FolderState| {
				(state.repositories.get(&entity)).map(|recorded| recorded.path.clone())
			};
			if path(whole) != path(shown) {
				awaited.insert(entity, recorded.path.clone());
			}
		}
	}
	awaited
}

/// What clashes of a file or link that `read` holds: the field whose values clash, of its
/// content or target, or else its name, which another file at its path has too, and the first
/// of their statements. `None` if nothing does, and for a file that clashes only with others
/// at its path and is not the path's own, which tells that clash.
pub(super) fn clash_of<S: Statements>(
	state: &State<S>,
	read: &FolderState,
	entity: EntityId,
) -> Result<Option<(FieldName, StatementId)>, NodeError>
where
	NodeError: From<S::Error>,
{
	let Some(heads) = read.heads.get(&entity) else {
		return Ok(None);
	};
	if !read.clashes(entity) {
		return Ok(None);
	}
	let content = read
		.branched
		.get(&entity)
		.is_some_and(|branched| branched.clash);
	if !content && read.beside(entity).first() != Some(&entity) {
		return Ok(None);
	}
	if content && let Some(&first) = heads.content.first() {
		let statement = state.statement(first)?;
		let field = statement.map_or(CONTENT, |statement| statement.field.clone());
		return Ok(Some((field, first)));
	}
	let name = state.last_written(entity, &fields::NAME)?;
	Ok(name.map(|name| (fields::NAME, name.id)))
}
