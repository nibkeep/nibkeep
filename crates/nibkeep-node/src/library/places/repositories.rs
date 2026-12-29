//! The Git repositories in a folder: references, recorded by their remotes, branches, what
//! a branch follows on a remote, and the commit only if the person pinned it, as `nib` reads
//! them from the person's own Git; never file by file. The engine knows nothing of Git: it
//! records what `nib` gives it, with no credential, and says what a clone may take from what
//! other devices recorded ([technical design: places by commits]).
//!
//! Each copy keeps what Git said of each repository when it last recorded or cloned it, so
//! that a commit records only what changed here since: devices whose clones differ, as one
//! that took fewer remotes, never undo each other's records.
//!
//! [technical design: places by commits]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#155-places-by-commits

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use getrandom::SysRng;
use getrandom::rand_core::UnwrapErr;
use nibkeep_base::{EntityId, SpaceId, StatementId};
use nibkeep_crypto::rand_core::CryptoRng;
use nibkeep_model::storage::Statements;
use nibkeep_model::{FieldName, Operation, State, Value, fields};
use nibkeep_std::{
	GIT_BRANCH, GIT_COMMIT, GIT_REMOTE, GIT_REPOSITORY, GIT_UPSTREAM, GIT_UPSTREAM_BRANCH,
	PARENT_FOLDER,
};
use nibkeep_store::LockFile;

use super::commit::{clearing, deleting, replacing};
use super::git::{cloneable, is_commit, is_safe_name, recordable_address};
use super::index::{Index, Taken, Taking};
use super::layout::Layout;
use super::locate::{
	Blocked, Listings, Located, goes_through_folders, holds_git, located, place_for_new,
};
use super::paths::fits_this_system;
use super::state::{FolderState, split, stayed};
use super::walk::walk;
use super::{Change, Commit, Committed, FileDiff, PLACE_TYPES, PlaceChange, is_safe_path};
use crate::NodeError;
use crate::library::Library;
use crate::library::checkouts::{sync_folder_of, temporary_for};
use crate::library::entities::NewValue;
use crate::library::policies;
use crate::rename::{rename_new, rename_new_folder};

/// What Git says of a repository in a folder's copy: what `nib` reads from the person's Git,
/// and gives a commit to record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitRepository {
	/// The folder that holds it, as a path in the place.
	pub path: String,
	/// Its remotes, each by its name and address, credentials and all: a commit takes them
	/// out.
	pub remotes: Vec<(String, String)>,
	/// The branch it has checked out, if any.
	pub branch: Option<String>,
	/// The name of the remote that the branch follows, if it follows one.
	pub upstream: Option<String>,
	/// The name of the branch that it follows there.
	pub upstream_branch: Option<String>,
	/// The commit it has checked out, in full, which a commit records if it is pinned.
	pub commit: Option<String>,
}

/// What asks the person's Git about the repositories in a folder, by their paths there. The
/// engine runs no Git: a program that keeps live places in step hands it this, as
/// `nibkeep-git` makes it.
#[derive(Clone)]
pub struct GitReader(Arc<Reading>);

type Reading = dyn Fn(&Path, &[String]) -> Vec<GitRepository> + Send + Sync;

impl GitReader {
	/// One that reads with `read`, given the folder, and the paths in it of the folders that
	/// hold repositories. A repository that it leaves out stays as the space records it.
	pub fn new(
		read: impl Fn(&Path, &[String]) -> Vec<GitRepository> + Send + Sync + 'static,
	) -> Self {
		Self(Arc::new(read))
	}

	/// What Git says of the repository at `path` in the folder at `root`.
	pub(super) fn read(&self, root: &Path, path: &str) -> Option<GitRepository> {
		(self.0)(root, &[path.to_owned()]).pop()
	}
}

impl std::fmt::Debug for GitReader {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("GitReader").finish_non_exhaustive()
	}
}

/// A Git repository that a folder records.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedRepository {
	/// Its entity.
	pub entity: EntityId,
	/// Its folder, as a path in the folder.
	pub path: String,
	/// Its remotes, each by its name and address, ordered by name.
	pub remotes: Vec<(String, String)>,
	/// Its branch.
	pub branch: Option<String>,
	/// The remote that its branch follows.
	pub upstream: Option<String>,
	/// The name of the branch that it follows there, if it is another than its own.
	pub upstream_branch: Option<String>,
	/// The commit it is pinned at, if the person pinned it.
	pub pinned: Option<String>,
	/// Whether this device's copy of the space holds it.
	pub here: bool,
}

/// A repository that this device's copy of a folder does not hold: what a clone would take,
/// and where it comes from, or why it may not be cloned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToClone {
	/// Its entity, which [`Library::prepare_clone`] and [`Library::repository_cloned`] take.
	pub entity: EntityId,
	/// Its folder, as a path in the folder.
	pub path: String,
	/// The remote to clone from: of those a clone may take, the one its branch follows, or
	/// else `origin`, or else the first by name.
	pub remote: String,
	/// That remote's address.
	pub address: String,
	/// The other remotes to add, those a clone may take.
	pub others: Vec<(String, String)>,
	/// The branch to check out.
	pub branch: Option<String>,
	/// That branch's name on the remote to clone from, if it is another there.
	pub remote_branch: Option<String>,
	/// The commit to check out the branch at, if it is pinned.
	pub pinned: Option<String>,
	/// The device whose replica recorded the address, as the space names it.
	pub recorded_by: String,
	/// Why it may not be cloned, if it may not.
	pub refused: Option<String>,
}

/// Where Git makes a clone before it goes to its place: in a hidden folder of its own beside
/// that, which commits leave out, so that nothing half made is ever at the place. Beside
/// it, as the person's Git may have settings for the folder around it, such as the key to
/// connect with. Dropped, it is removed with what Git left in it, and with the folders made
/// for the clone, if nothing else came into them.
#[derive(Debug)]
pub struct CloneFolder {
	/// The folder for Git to clone into, empty.
	pub folder: PathBuf,
	/// The hidden folder that holds it, and the lock.
	hidden: PathBuf,
	/// The folders made to hold the clone's place, from the outermost, none of which was
	/// there.
	made: Vec<PathBuf>,
	/// Held while the clone runs, which tells it from one that was stopped.
	lock: Option<LockFile>,
}

/// The name of the folder that Git clones into, in the hidden folder.
const CLONE: &str = "clone";

/// The name of the file in the hidden folder that a running clone holds locked.
const LOCK: &str = "lock";

impl Drop for CloneFolder {
	fn drop(&mut self) {
		let _ = fs::remove_dir_all(&self.folder);
		let _ = fs::remove_file(self.hidden.join(LOCK));
		// Closed first, as some file systems on Windows keep an open file's name until then.
		self.lock = None;
		let _ = fs::remove_dir(&self.hidden);
		for folder in self.made.iter().rev() {
			if fs::remove_dir(folder).is_err() {
				break;
			}
		}
	}
}

/// Removes the hidden folder `hidden` of a clone that was stopped, if there is one; `false` if
/// it is still there, as its clone runs, the file system does not tell, a program holds a
/// file in it, or it holds what no clone put there: its name alone does not make a folder one
/// to delete. The caller holds the lock of the places.
pub(super) fn remove_stopped_clone(hidden: &Path) -> bool {
	if !fs::symlink_metadata(hidden).is_ok_and(|metadata| metadata.is_dir()) {
		return true;
	}
	let is_of_a_clone = fs::read_dir(hidden).is_ok_and(|mut entries| {
		entries.all(|entry| {
			entry.is_ok_and(|entry| entry.file_name() == CLONE || entry.file_name() == LOCK)
		})
	});
	if !is_of_a_clone {
		return false;
	}
	let stopped = match File::options().write(true).open(hidden.join(LOCK)) {
		Ok(lock) => LockFile::new(lock).try_lock().is_ok(),
		Err(error) => error.kind() == io::ErrorKind::NotFound,
	};
	stopped && fs::remove_dir_all(hidden).is_ok()
}

/// A repository as the space records it, with the statements that say so.
#[derive(Clone, Debug)]
pub(super) struct Recorded {
	pub(super) entity: EntityId,
	pub(super) path: String,
	/// Its remotes, by name, each with every address recorded for it and its statement,
	/// competing values too, the smallest statement's first: the one a clone takes.
	remotes: BTreeMap<String, Vec<(String, StatementId)>>,
	branch: Option<String>,
	upstream: Option<String>,
	upstream_branch: Option<String>,
	pinned: Option<String>,
	/// Every statement that says what it is, where, or what a clone takes: who made them
	/// tells whether a clone may trust them.
	statements: Vec<StatementId>,
}

impl Recorded {
	/// What it says of the repository, its path aside.
	fn record(&self) -> Record {
		Record {
			remotes: self
				.remotes
				.iter()
				.map(|(name, values)| {
					let addresses = values.iter().map(|(address, _)| address.clone());
					(name.clone(), addresses.collect())
				})
				.collect(),
			branch: self.branch.clone(),
			upstream: self.upstream.clone(),
			upstream_branch: self.upstream_branch.clone(),
			pinned: self.pinned.clone(),
		}
	}
}

/// What a folder records of a repository, its path aside, as a diff compares it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Record {
	/// Its remotes, by name, each with every address recorded for it.
	remotes: BTreeMap<String, Vec<String>>,
	branch: Option<String>,
	upstream: Option<String>,
	upstream_branch: Option<String>,
	pinned: Option<String>,
}

impl Record {
	/// What a commit records of a repository found new.
	fn new(repository: &GitRepository) -> Self {
		let said = Snapshot::of(repository);
		Self {
			remotes: said
				.remotes
				.into_iter()
				.map(|(name, address)| (name, vec![address]))
				.collect(),
			branch: said.branch,
			upstream: said.upstream,
			upstream_branch: said.upstream_branch,
			pinned: None,
		}
	}

	/// As a diff shows it: a line for each remote, then the branch, with the branch it
	/// follows on a remote, if any, and the pinned commit. A value that another device
	/// recorded may hold line breaks, which would forge lines, or other control characters:
	/// none of them shows.
	fn text(&self) -> String {
		let mut text = String::new();
		let mut line = |key: &str, value: &str| {
			text.push_str(key);
			text.push(' ');
			text.push_str(&value.replace(char::is_control, "\u{fffd}"));
			text.push('\n');
		};
		for (name, addresses) in &self.remotes {
			for address in addresses {
				line("remote", &format!("{name} {address}"));
			}
		}
		if let Some(branch) = &self.branch {
			match &self.upstream {
				Some(remote) => {
					let there = self.upstream_branch.as_ref().unwrap_or(branch);
					line("branch", &format!("{branch} -> {remote}/{there}"));
				}
				None => line("branch", branch),
			}
		}
		if let Some(commit) = &self.pinned {
			line("commit", commit);
		}
		text
	}
}

/// A change to what a folder records of a repository: one that a commit made, or would make.
#[derive(Clone, Debug)]
pub(super) struct RecordChange {
	pub(super) change: PlaceChange,
	before: Record,
	after: Record,
}

impl RecordChange {
	/// `change` at `path`, from what the space records before it to what it records after.
	fn new(path: &str, change: Change, (before, after): (Record, Record)) -> Self {
		Self {
			change: PlaceChange {
				path: path.to_owned(),
				change,
			},
			before,
			after,
		}
	}

	/// What changed between two states of a folder of what each records of a repository, if
	/// anything did.
	fn between(before: Option<&Recorded>, after: Option<&Recorded>) -> Option<Self> {
		let (path, change) = match (before, after) {
			(None, None) => return None,
			(None, Some(after)) => (&after.path, Change::New),
			(Some(before), None) => (&before.path, Change::Deleted),
			(Some(before), Some(after)) if before.path != after.path => {
				let from = before.path.clone();
				(&after.path, Change::Moved { from })
			}
			(Some(before), Some(after)) if before.record() == after.record() => return None,
			(Some(_), Some(after)) => (&after.path, Change::Edited),
		};
		let records = (
			before.map_or_default(Recorded::record),
			after.map_or_default(Recorded::record),
		);
		Some(Self::new(path, change, records))
	}

	/// How it shows in a diff, with `context` unchanged lines around each change.
	pub(super) fn diff(self, context: usize) -> FileDiff {
		let PlaceChange { path, change } = self.change;
		let (before, after) = (self.before.text(), self.after.text());
		let patch = (before != after).then(|| {
			let from = match &change {
				Change::Moved { from } => from.as_str(),
				_ => path.as_str(),
			};
			nibkeep_merge::unified(
				&before,
				&after,
				context,
				(&format!("a/{from}"), &format!("b/{path}")),
			)
		});
		FileDiff {
			path,
			change,
			patch,
			binary: false,
			secret: false,
			repository: true,
		}
	}
}

/// What changed of a folder's repositories between two of its states.
pub(super) fn repositories_between(older: &FolderState, newer: &FolderState) -> Vec<RecordChange> {
	let (before, after) = (&older.repositories, &newer.repositories);
	let entities: BTreeSet<&EntityId> = before.keys().chain(after.keys()).collect();
	entities
		.into_iter()
		.filter_map(|entity| {
			let (was, now) = (before.get(entity), after.get(entity));
			// One that went along in a folder is told by the folder.
			if let (Some(was), Some(now)) = (was, now)
				&& stayed((older, &was.path), (newer, &now.path))
			{
				let mut was = was.clone();
				was.path.clone_from(&now.path);
				return RecordChange::between(Some(&was), Some(now));
			}
			RecordChange::between(was, now)
		})
		.collect()
}

/// What Git said of a repository when this copy last recorded or cloned it: what a commit
/// tells what changed here from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Snapshot {
	remotes: BTreeMap<String, String>,
	branch: Option<String>,
	upstream: Option<String>,
	/// Only if it is another than the branch's own name, as it is recorded.
	upstream_branch: Option<String>,
	head: Option<String>,
}

impl Snapshot {
	/// What Git says now.
	fn of(repository: &GitRepository) -> Self {
		let remotes = recordable_remotes(repository);
		// Git takes an address there too: only a remote's name is recorded.
		let upstream = repository
			.upstream
			.clone()
			.filter(|upstream| remotes.contains_key(upstream));
		let upstream_branch = repository
			.upstream_branch
			.clone()
			.filter(|there| upstream.is_some() && repository.branch.as_ref() != Some(there));
		Self {
			remotes,
			branch: repository.branch.clone(),
			upstream,
			upstream_branch,
			head: repository.commit.clone(),
		}
	}

	/// As the index keeps it: a line for each remote, then the branch, upstream, the
	/// branch's name there if it is another, and commit, none of which holds a line break.
	fn to_record(&self) -> String {
		let mut lines: Vec<String> = self
			.remotes
			.iter()
			.map(|(name, address)| format!("remote {name} {address}"))
			.collect();
		for (key, value) in [
			("branch", &self.branch),
			("upstream", &self.upstream),
			("upstream-branch", &self.upstream_branch),
			("head", &self.head),
		] {
			if let Some(value) = value.as_ref().filter(|value| !value.contains('\n')) {
				lines.push(format!("{key} {value}"));
			}
		}
		lines.join("\n")
	}

	/// As the index keeps it.
	fn from_record(record: &str) -> Self {
		let mut snapshot = Self::default();
		for line in record.lines() {
			let Some((key, rest)) = line.split_once(' ') else {
				continue;
			};
			match key {
				"remote" => {
					if let Some((name, address)) = rest.split_once(' ') {
						snapshot.remotes.insert(name.to_owned(), address.to_owned());
					}
				}
				"branch" => snapshot.branch = Some(rest.to_owned()),
				"upstream" => snapshot.upstream = Some(rest.to_owned()),
				"upstream-branch" => snapshot.upstream_branch = Some(rest.to_owned()),
				"head" => snapshot.head = Some(rest.to_owned()),
				_ => {}
			}
		}
		snapshot
	}
}

/// What a commit records of one repository.
pub(super) struct RepositoryPart {
	pub(super) entity: EntityId,
	pub(super) operations: Vec<Operation>,
	/// Where it goes on the disk, of a new one, or of one that moved from the held path
	/// given: its home and its name, which the commit adds.
	pub(super) placed: Option<(Option<String>, String)>,
	/// The held path of one that is deleted.
	pub(super) deleted: Option<String>,
}

/// What a commit records of a place's repositories, and what it changes in the index.
#[derive(Default)]
pub(super) struct Plan {
	pub(super) parts: Vec<RepositoryPart>,
	/// What that changes, by path.
	pub(super) changes: Vec<RecordChange>,
	/// The repositories this copy holds after it, by path on the disk, with what Git said of
	/// each.
	pub(super) hold: Vec<(String, EntityId, String)>,
	/// The held paths of repositories it no longer holds.
	pub(super) forget: Vec<String>,
}

impl Plan {
	/// Whether it changes nothing, in the space or in the index.
	pub(super) fn is_empty(&self) -> bool {
		self.parts.is_empty()
			&& self.changes.is_empty()
			&& self.hold.is_empty()
			&& self.forget.is_empty()
	}
}

/// Where a commit's plan of repositories looks: the copy's folder, the folders apart, the
/// commit, which chooses the paths, what the space holds, and where its folders are on the
/// disk.
pub(super) struct Scope<'a> {
	pub(super) root: &'a Path,
	pub(super) apart: &'a [PathBuf],
	pub(super) commit: &'a Commit<'a>,
	pub(super) state: &'a FolderState,
	pub(super) layout: &'a Layout,
}

/// What `state` records of the repository `entity`, which is at `path`.
pub(super) fn read_repository<S: Statements>(
	state: &State<S>,
	entity: EntityId,
	path: &str,
) -> Result<Recorded, NodeError>
where
	NodeError: From<S::Error>,
{
	let first = |field: &FieldName| -> Result<Option<String>, NodeError> {
		let mut statements = state.current(entity, field)?;
		statements.sort_by_key(|statement| statement.id);
		Ok(statements
			.into_iter()
			.find_map(|statement| match &statement.value {
				Value::Text(text) => Some(text.clone()),
				_ => None,
			}))
	};
	let mut remotes: BTreeMap<String, Vec<(String, StatementId)>> = BTreeMap::new();
	let mut current = state.current(entity, &GIT_REMOTE)?;
	current.sort_by_key(|statement| statement.id);
	for statement in current {
		if let Value::Text(text) = &statement.value
			&& let Some((name, address)) = text.split_once(' ')
		{
			remotes
				.entry(name.to_owned())
				.or_default()
				.push((address.to_owned(), statement.id));
		}
	}
	let mut statements = Vec::new();
	for field in [&fields::NAME, &PARENT_FOLDER] {
		statements.extend(state.last_written(entity, field)?.map(|last| last.id));
	}
	for field in [
		GIT_REMOTE,
		GIT_BRANCH,
		GIT_UPSTREAM,
		GIT_UPSTREAM_BRANCH,
		GIT_COMMIT,
	] {
		statements.extend(
			state
				.current(entity, &field)?
				.iter()
				.map(|statement| statement.id),
		);
	}
	let branch = first(&GIT_BRANCH)?;
	// Only the name of the branch recorded: a `nib` that does not know the field, or two
	// devices' edits merged, may leave that of another beside it.
	let mut named = state.current(entity, &GIT_UPSTREAM_BRANCH)?;
	named.sort_by_key(|statement| statement.id);
	let upstream_branch = named.iter().find_map(|statement| match &statement.value {
		Value::Text(text) => text
			.split_once(' ')
			.filter(|(here, _)| Some(*here) == branch.as_deref())
			.map(|(_, there)| there.to_owned()),
		_ => None,
	});
	Ok(Recorded {
		entity,
		path: path.to_owned(),
		remotes,
		branch,
		upstream: first(&GIT_UPSTREAM)?,
		upstream_branch,
		pinned: first(&GIT_COMMIT)?,
		statements,
	})
}

/// The name that a branch has on the remote it follows, as it is recorded: after the
/// branch's own, which says whose it is.
fn named_there(branch: &str, there: &str) -> String {
	format!("{branch} {there}")
}

/// The remotes of what Git says, as they are recorded: with no credential, by name, and
/// none whose name could not be told from its address, nor any with a control character.
fn recordable_remotes(repository: &GitRepository) -> BTreeMap<String, String> {
	let plain = |text: &str| !text.chars().any(char::is_control);
	repository
		.remotes
		.iter()
		.filter(|(name, address)| {
			!name.is_empty() && !name.contains(char::is_whitespace) && plain(name) && plain(address)
		})
		.map(|(name, address)| (name.clone(), recordable_address(address)))
		.filter(|(_, address)| !address.contains(char::is_whitespace))
		.collect()
}

/// Adds to `plan` what records what changed of a repository here since `before`: remotes
/// added, changed or removed here, the branch with what it follows if either changed here,
/// and the commit of a pinned one if it moved here. What changed elsewhere stays. Returns
/// what the space records of it then.
fn changed<S: Statements>(
	state: &State<S>,
	(recorded, repository, before): (&Recorded, &GitRepository, &Snapshot),
	plan: &mut Plan,
	rng: &mut impl CryptoRng,
) -> Result<Record, NodeError>
where
	NodeError: From<S::Error>,
{
	let entity = recorded.entity;
	let now = Snapshot::of(repository);
	let mut after = recorded.record();
	let mut operations = Vec::new();
	// Only the remotes added, changed or removed here: other devices' stay, competing
	// values too, unless this one records the name again.
	let mut retracted = Vec::new();
	for (name, address) in &now.remotes {
		if before.remotes.get(name) == Some(address) {
			continue;
		}
		let values = recorded.remotes.get(name).map_or_default(Vec::as_slice);
		retracted.extend(
			values
				.iter()
				.filter(|(other, _)| other != address)
				.map(|(_, statement)| *statement),
		);
		if !values.iter().any(|(other, _)| other == address) {
			let value = Value::Text(format!("{name} {address}"));
			operations.push(policies::assert(entity, GIT_REMOTE, value, rng));
		}
		after.remotes.insert(name.clone(), vec![address.clone()]);
	}
	for name in before.remotes.keys() {
		if !now.remotes.contains_key(name)
			&& let Some(values) = recorded.remotes.get(name)
		{
			retracted.extend(values.iter().map(|(_, statement)| *statement));
			after.remotes.remove(name);
		}
	}
	if !retracted.is_empty() {
		operations.push(Operation::retract(entity, retracted));
	}
	// What a branch follows is recorded with it, as what another device's branch follows
	// says nothing of the one here; and so nothing of it is where the space records another
	// branch than the one that stayed checked out here.
	let follows = now.upstream != before.upstream || now.upstream_branch != before.upstream_branch;
	if now.branch != before.branch || (follows && now.branch == recorded.branch) {
		let there = |branch: &Option<String>, there: &Option<String>| {
			Some(named_there(branch.as_ref()?, there.as_ref()?))
		};
		for (field, here, recorded) in [
			(GIT_BRANCH, now.branch.clone(), recorded.branch.clone()),
			(
				GIT_UPSTREAM,
				now.upstream.clone(),
				recorded.upstream.clone(),
			),
			(
				GIT_UPSTREAM_BRANCH,
				there(&now.branch, &now.upstream_branch),
				there(&recorded.branch, &recorded.upstream_branch),
			),
		] {
			match here {
				// Also a name that is of another branch than the one recorded.
				None => operations.extend(clearing(state, entity, &field)?),
				Some(value) if Some(&value) != recorded.as_ref() => {
					operations.push(replacing(state, entity, field, Value::Text(value), rng)?);
				}
				Some(_) => {}
			}
		}
		after.branch.clone_from(&now.branch);
		after.upstream.clone_from(&now.upstream);
		after.upstream_branch.clone_from(&now.upstream_branch);
	}
	if recorded.pinned.is_some()
		&& let Some(commit) = now.head.as_ref().filter(|commit| is_commit(commit))
		&& before.head.as_ref() != Some(commit)
		&& recorded.pinned.as_ref() != Some(commit)
	{
		let value = Value::Text(commit.clone());
		operations.push(replacing(state, entity, GIT_COMMIT, value, rng)?);
		after.pinned = Some(commit.clone());
	}
	if !operations.is_empty() {
		plan.parts.push(RepositoryPart {
			entity,
			operations,
			placed: None,
			deleted: None,
		});
		let records = (recorded.record(), after.clone());
		plan.changes
			.push(RecordChange::new(&repository.path, Change::Edited, records));
	}
	Ok(after)
}

/// Whether a path of a folder is inside a folder that holds a Git repository here, or that
/// the space records as one, or one the index marks: a clone never goes into another.
fn inside_repository(
	root: &Path,
	path: &str,
	(recorded, marked): (&[Recorded], &BTreeMap<String, String>),
) -> bool {
	folders_of(path).any(|folder| {
		marked.contains_key(folder)
			|| recorded.iter().any(|other| other.path == folder)
			|| fs::symlink_metadata(root.join(folder).join(".git")).is_ok()
	})
}

/// Whether the repository this copy held at `path` is surely gone from here, as the disk
/// says: no folder there, or one with no `.git` any longer. A folder that cannot be
/// read says nothing.
fn gone_here(scope: &Scope<'_>, path: &str) -> bool {
	match located(scope.root, path, scope.apart) {
		Located::Absent => true,
		Located::Here(folder) => {
			fs::symlink_metadata(&folder).is_ok_and(|metadata| metadata.is_dir())
				&& matches!(
					fs::symlink_metadata(folder.join(".git")),
					Err(error) if error.kind() == std::io::ErrorKind::NotFound
				)
		}
		Located::Unknown(_) => false,
	}
}

/// Why a clone cannot go to the path `path` of the folder at `root`.
fn not_there(why: Blocked, (root, path): (&Path, &str)) -> NodeError {
	match why {
		Blocked::Taken => NodeError::PlaceTaken(root.join(path)),
		Blocked::Unsafe | Blocked::Unwritable => NodeError::UnsafePath(path.to_owned()),
	}
}

/// The folders that hold `path` in a place, from the outermost.
fn folders_of(path: &str) -> impl Iterator<Item = &str> {
	path.match_indices('/').map(move |(at, _)| &path[..at])
}

impl Library {
	/// The repositories that a folder records, in the order of their paths, each with whether
	/// this device's copy holds it.
	///
	/// # Errors
	///
	/// Returns an error if the space or the index cannot be read.
	pub fn folder_repositories(
		&self,
		space: SpaceId,
		folder: EntityId,
	) -> Result<Vec<RecordedRepository>, NodeError> {
		let held: BTreeSet<EntityId> = match self.index_if_any()? {
			Some(index) => index
				.repositories(folder)?
				.into_values()
				.map(|(entity, _)| entity)
				.collect(),
			None => BTreeSet::new(),
		};
		Ok(self
			.recorded_repositories(space, folder)?
			.into_iter()
			.map(|recorded| RecordedRepository {
				entity: recorded.entity,
				here: held.contains(&recorded.entity),
				path: recorded.path,
				remotes: recorded
					.remotes
					.into_iter()
					.filter_map(|(name, values)| {
						values
							.into_iter()
							.next()
							.map(|(address, _)| (name, address))
					})
					.collect(),
				branch: recorded.branch,
				upstream: recorded.upstream,
				upstream_branch: recorded.upstream_branch,
				pinned: recorded.pinned,
			})
			.collect())
	}

	/// The folders of a place that hold Git repositories, by their paths in it: what `nib`
	/// asks Git about before a commit. The place is walked, and nothing is read.
	///
	/// # Errors
	///
	/// Returns [`NodeError::NoPlaceHere`] if the space has no folder on this device, and an
	/// error if the space or the index cannot be read.
	pub fn place_repositories(
		&self,
		space: SpaceId,
		folder: EntityId,
	) -> Result<Vec<String>, NodeError> {
		let root = self.root_here(space, folder)?;
		let index = self.index()?;
		let left_out = self.left_out(space, folder, &root, &index)?;
		Ok(walk(&root, &left_out, &self.apart()).repositories)
	}

	/// The repositories that a folder holds, as the space says, in the order of their paths; not
	/// those in folders with places of their own, if it has a place here.
	pub(super) fn recorded_repositories(
		&self,
		space: SpaceId,
		folder: EntityId,
	) -> Result<Vec<Recorded>, NodeError> {
		let state = match self.index_if_any()? {
			Some(index) => self.folder_state_known(space, folder, &index)?,
			None => self.folder_state(space, folder)?,
		};
		let mut recorded: Vec<Recorded> = state.repositories.into_values().collect();
		recorded.sort_by(|a, b| a.path.cmp(&b.path));
		Ok(recorded)
	}

	/// The repositories that a folder holds, each with the path that it has in its place here,
	/// or would have, rather than in the space; what the index marks there, by those paths too;
	/// and where the place's folders are on the disk.
	#[allow(clippy::type_complexity, reason = "three results, read once")]
	fn repositories_here(
		&self,
		space: SpaceId,
		(folder, root, index): (EntityId, &Path, &Index),
	) -> Result<(Vec<Recorded>, BTreeMap<String, String>, Layout), NodeError> {
		let state = self.place_state(space, (folder, root), Some(index))?;
		let layout = self.layout_here(space, (folder, root), &state, index)?;
		let places = layout.of_space(&state);
		let mut recorded: Vec<Recorded> = (state.repositories.into_values())
			.map(|mut recorded| {
				let (folder, name) = split(&recorded.path);
				if let Some(folder) = places.get(folder) {
					recorded.path = super::state::joined(folder, name);
				}
				recorded
			})
			.collect();
		recorded.sort_by(|a, b| a.path.cmp(&b.path));
		let marked = index.marked(folder)?.into_iter();
		let marked = marked
			.map(|(held, why)| (layout.disk(&held), why))
			.collect();
		Ok((recorded, marked, layout))
	}

	/// What a commit would record of a folder's repositories, for a status: of those `found`
	/// in the copy, what Git says of them, in `described`, as [`Library::commit_place`]
	/// records it with [`Commit::with_repositories`](super::Commit::with_repositories).
	///
	/// # Errors
	///
	/// Returns [`NodeError::NoPlaceHere`] if the space has no folder on this device, and an
	/// error if the space or the index cannot be read.
	pub fn repository_changes(
		&self,
		space: SpaceId,
		folder: EntityId,
		(found, described): (&[String], &[GitRepository]),
	) -> Result<Vec<PlaceChange>, NodeError> {
		let changes = self.record_changes(space, folder, (found, described))?;
		Ok(changes.into_iter().map(|changed| changed.change).collect())
	}

	/// What [`Library::repository_changes`] says, with the records before and after.
	pub(super) fn record_changes(
		&self,
		space: SpaceId,
		folder: EntityId,
		(found, described): (&[String], &[GitRepository]),
	) -> Result<Vec<RecordChange>, NodeError> {
		let root = self.root_here(space, folder)?;
		let apart = self.apart();
		let index = self.index()?;
		// None here, and none that was: most folders, whose state need not be read for it.
		if described.is_empty() && index.repositories(folder)?.is_empty() {
			return Ok(Vec::new());
		}
		let state = self.place_state(space, (folder, &root), Some(&index))?;
		let layout = self.layout_here(space, (folder, &root), &state, &index)?;
		let scope = Scope {
			root: &root,
			apart: &apart,
			commit: &Commit::new(None),
			state: &state,
			layout: &layout,
		};
		// The statements it would make are thrown away: any randomness will do.
		let mut rng = UnwrapErr(SysRng);
		let plan = self.plan_repositories(
			space,
			(folder, &index, &scope),
			(found, described),
			&mut rng,
		)?;
		Ok(plan.changes)
	}

	/// What a commit records of a folder's repositories: of those `found` in the copy, what
	/// Git says of them, in `described`, against what the space records and what this copy
	/// last recorded or cloned of each. A repository found that Git did not describe stays
	/// as it is. One this copy held whose folder is surely gone, or no longer holds a
	/// repository, moved, if one found new has the remotes it had, or else is deleted; a
	/// move counts if either of its ends is chosen, as a file's does. One found where this
	/// copy held a repository that moved or was deleted elsewhere is left for the person.
	pub(super) fn plan_repositories(
		&self,
		space: SpaceId,
		(folder, index, scope): (EntityId, &Index, &Scope<'_>),
		(found, described): (&[String], &[GitRepository]),
		rng: &mut impl CryptoRng,
	) -> Result<Plan, NodeError> {
		let (space_holds, layout) = (scope.state, scope.layout);
		let by_path: BTreeMap<&str, &Recorded> = space_holds
			.repositories
			.values()
			.map(|recorded| (recorded.path.as_str(), recorded))
			.collect();
		let held = index.repositories(folder)?;
		let found: BTreeSet<&str> = found.iter().map(String::as_str).collect();
		let mut plan = Plan::default();
		let mut new = Vec::new();
		let open = self.space(space)?;
		let state = open.stored.log().state();
		// What the space holds of one that this copy holds, unless another device moved it.
		let recorded_at = |held: &str, entity: &EntityId| {
			(space_holds.repositories.get(entity)).filter(|recorded| recorded.path == held)
		};
		for repository in described {
			let path = repository.path.as_str();
			if !found.contains(path) || !is_safe_path(path) {
				continue;
			}
			let now = Snapshot::of(repository).to_record();
			let here = layout.held_path(path);
			if let Some(here) = here
				&& let Some((entity, record)) = held.get(&here)
			{
				// Moved or deleted elsewhere: the person settles it, not a commit.
				if let Some(recorded) = recorded_at(&here, entity)
					&& scope.commit.takes(path)
				{
					let before = Snapshot::from_record(record);
					changed(state, (recorded, repository, &before), &mut plan, rng)?;
					plan.hold.push((path.to_owned(), *entity, now));
				}
				continue;
			}
			match by_path.get(layout.space_path(space_holds, path).as_str()) {
				// Where the space records it, as a clone made outside NibKeep or a lost index
				// leaves it: held from now on, and nothing recorded.
				Some(recorded) => plan.hold.push((path.to_owned(), recorded.entity, now)),
				None => new.push(repository),
			}
		}
		for (at, (entity, record)) in &held {
			let path = layout.disk(at);
			if found.contains(path.as_str()) || !gone_here(scope, &path) {
				continue;
			}
			let recorded = recorded_at(at, entity);
			let before = Snapshot::from_record(record);
			let moved = recorded.and_then(|_| {
				new.iter().position(|repository| {
					!before.remotes.is_empty() && recordable_remotes(repository) == before.remotes
				})
			});
			let chosen = |other: &str| scope.commit.takes(&path) || scope.commit.takes(other);
			match (recorded, moved) {
				(Some(recorded), Some(position)) if chosen(&new[position].path) => {
					let repository = new.remove(position);
					plan.forget.push(at.clone());
					let mut edits = Plan::default();
					let after = changed(state, (recorded, repository, &before), &mut edits, rng)?;
					let edits = edits.parts.into_iter().flat_map(|part| part.operations);
					plan.parts.push(RepositoryPart {
						entity: *entity,
						operations: edits.collect(),
						placed: Some((Some(at.clone()), repository.path.clone())),
						deleted: None,
					});
					let now = Snapshot::of(repository).to_record();
					plan.hold.push((repository.path.clone(), *entity, now));
					let moved = Change::Moved { from: at.clone() };
					let records = (recorded.record(), after);
					plan.changes
						.push(RecordChange::new(&repository.path, moved, records));
				}
				// A move to a place not chosen waits for a commit that chooses it.
				(Some(_), Some(position)) => {
					new.remove(position);
				}
				// What is gone from a copy that goes, as its folder has a place of its own, is
				// deleted nowhere else.
				(Some(recorded), None) if space_holds.is_leaving(&recorded.path) => {
					plan.forget.push(at.clone());
				}
				(Some(recorded), None) if scope.commit.takes(&path) => {
					plan.forget.push(at.clone());
					plan.parts.push(RepositoryPart {
						entity: *entity,
						operations: vec![deleting(*entity, rng)],
						placed: None,
						deleted: Some(at.clone()),
					});
					let records = (recorded.record(), Record::default());
					plan.changes
						.push(RecordChange::new(&path, Change::Deleted, records));
				}
				(None, _) if scope.commit.takes(&path) => plan.forget.push(at.clone()),
				(Some(_) | None, _) => {}
			}
		}
		self.plan_new_repositories(space, (new, scope), &mut plan, rng)?;
		plan.changes
			.sort_by(|a, b| a.change.path.cmp(&b.change.path));
		Ok(plan)
	}

	/// Adds to what a commit records the repositories that are `new` in the copy.
	fn plan_new_repositories(
		&self,
		space: SpaceId,
		(new, scope): (Vec<&GitRepository>, &Scope<'_>),
		plan: &mut Plan,
		rng: &mut impl CryptoRng,
	) -> Result<(), NodeError> {
		for repository in new {
			if !scope.commit.takes(&repository.path) {
				continue;
			}
			let (entity, operations) = self.new_repository(space, repository, rng)?;
			plan.parts.push(RepositoryPart {
				entity,
				operations,
				placed: Some((None, repository.path.clone())),
				deleted: None,
			});
			let now = Snapshot::of(repository).to_record();
			plan.hold.push((repository.path.clone(), entity, now));
			let records = (Record::default(), Record::new(repository));
			plan.changes
				.push(RecordChange::new(&repository.path, Change::New, records));
		}
		Ok(())
	}

	/// The operations that record a repository found new, but for its home and its name.
	fn new_repository(
		&self,
		space: SpaceId,
		repository: &GitRepository,
		rng: &mut impl CryptoRng,
	) -> Result<(EntityId, Vec<Operation>), NodeError> {
		let mut values = Vec::new();
		let said = Snapshot::of(repository);
		for (name, address) in &said.remotes {
			values.push(NewValue::new(
				GIT_REMOTE,
				Value::Text(format!("{name} {address}")),
			));
		}
		if let Some(branch) = said.branch {
			values.push(NewValue::new(GIT_BRANCH, Value::Text(branch)));
		}
		if let Some(upstream) = said.upstream {
			values.push(NewValue::new(GIT_UPSTREAM, Value::Text(upstream)));
		}
		if let (Some(branch), Some(there)) = (&repository.branch, said.upstream_branch) {
			let value = Value::Text(named_there(branch, &there));
			values.push(NewValue::new(GIT_UPSTREAM_BRANCH, value));
		}
		self.new_entity(space, &[GIT_REPOSITORY], values, rng)
	}

	/// Pins the repository at `path` of a folder at `commit`, a full commit as Git names it,
	/// or with `None` takes its pin away, as a revision of its own: a pinned repository is
	/// cloned at that commit, and commits keep it as Git says it is.
	///
	/// # Errors
	///
	/// Returns [`NodeError::NoRepository`] if the space records no repository at `path`,
	/// [`NodeError::NotACommit`] if `commit` is no full commit, and an error if saving
	/// fails.
	pub fn pin_repository(
		&mut self,
		space: SpaceId,
		folder: EntityId,
		path: &str,
		commit: Option<&str>,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<Committed, NodeError> {
		self.check_not_revoked(space)?;
		let _locked = self.lock_places()?;
		let recorded = self
			.recorded_repositories(space, folder)?
			.into_iter()
			.find(|recorded| recorded.path == path)
			.ok_or_else(|| NodeError::NoRepository(path.to_owned()))?;
		if let Some(commit) = commit
			&& !is_commit(commit)
		{
			return Err(NodeError::NotACommit(commit.to_owned()));
		}
		if recorded.pinned.as_deref() == commit {
			return Ok(Committed::default());
		}
		self.install_standard(space, &PLACE_TYPES, wall_millis, rng)?;
		let operations = {
			let state = self.space(space)?.stored.log().state();
			match commit {
				Some(commit) => {
					let value = Value::Text(commit.to_owned());
					vec![replacing(state, recorded.entity, GIT_COMMIT, value, rng)?]
				}
				None => clearing(state, recorded.entity, &GIT_COMMIT)?,
			}
		};
		let message = match commit {
			Some(commit) => format!("Pin {path} at {}", &commit[..12]),
			None => format!("Unpin {path}"),
		};
		// A commit of one part, the pin. It takes nothing into the place here, so it says what
		// the place had seen, if the space holds more.
		let place = if self.roots_here(space)?.contains_key(&folder) {
			let index = self.index()?;
			let seen = self.taken_in(space, folder, &index)?;
			Some((index, seen))
		} else {
			None
		};
		let seen = place.as_ref().map(|(_, seen)| seen);
		let parts = vec![(recorded.entity, operations)];
		let saved = self.batch_whole(space, |library| {
			library.save_commit(
				space,
				(folder, Some(&message), seen),
				(parts, None),
				(wall_millis, rng),
			)
		})?;
		self.settle_commits(space);
		self.migrate_quietly(space, wall_millis, rng);
		if let Some((index, _)) = place {
			let taken = Taken {
				up_to: BTreeSet::new(),
				commits: BTreeSet::from([saved.change]),
			};
			let taking = Taking {
				taken: Some(&taken),
				..Taking::default()
			};
			index.take(folder, &taking)?;
		}
		Ok(Committed {
			revision: Some(saved.revision),
			parts: saved.parts,
			changes: Vec::new(),
			repositories: vec![PlaceChange {
				path: path.to_owned(),
				change: Change::Edited,
			}],
			..Committed::default()
		})
	}

	/// The repositories that a folder records and this device's copy does not hold, and that
	/// are not at their paths: what writing or updating the copy would clone, each with the
	/// remote it comes from and the device that recorded it, or why it may not be cloned, as
	/// when something that holds no Git repository is at its path. One deleted here, which
	/// the index says the copy held, is not listed, nor one whose folder holds a repository.
	///
	/// # Errors
	///
	/// Returns [`NodeError::NoPlaceHere`] if the space has no folder on this device, and an
	/// error if the space or the index cannot be read.
	pub fn repositories_to_clone(
		&self,
		space: SpaceId,
		folder: EntityId,
	) -> Result<Vec<ToClone>, NodeError> {
		let root = self.root_here(space, folder)?;
		let apart = self.apart();
		let index = self.index()?;
		let held: BTreeSet<EntityId> = index
			.repositories(folder)?
			.into_values()
			.map(|(entity, _)| entity)
			.collect();
		// Where they are takes reading the whole folder: only where one may be missing.
		if self.records_no_others(space, &held)? {
			return Ok(Vec::new());
		}
		let (recorded, marked, _) = self.repositories_here(space, (folder, &root, &index))?;
		let mut to_clone = Vec::new();
		for repository in &recorded {
			if held.contains(&repository.entity) || marked.contains_key(&repository.path) {
				continue;
			}
			// A repository there is left as it is. Anything else there is too, but listed with
			// why it may not be cloned, as one inside another repository, or that cannot be
			// looked at, is.
			let there = match is_safe_path(&repository.path)
				.then(|| located(&root, &repository.path, &apart))
			{
				Some(Located::Here(folder)) => Some(holds_git(&Listings::apart(&apart), &folder)),
				_ => None,
			};
			if there == Some(true) {
				continue;
			}
			let nested = inside_repository(&root, &repository.path, (&recorded, &marked));
			let mut listed = self.to_clone(space, repository, nested);
			if there == Some(false) && listed.refused.is_none() {
				let why = "something that holds no Git repository is at its path";
				listed.refused = Some(why.to_owned());
			}
			to_clone.push(listed);
		}
		Ok(to_clone)
	}

	/// Whether a space records no Git repositories but these.
	fn records_no_others(
		&self,
		space: SpaceId,
		these: &BTreeSet<EntityId>,
	) -> Result<bool, NodeError> {
		let state = self.space(space)?.stored.log().state();
		for recorded in state.storage().typed(&GIT_REPOSITORY)? {
			if !these.contains(&state.canonical(recorded.statement.entity)?) {
				return Ok(false);
			}
		}
		Ok(true)
	}

	/// Whether a person's replica made a statement: one that the space lists and has not
	/// revoked, and no AI agent's. One it cannot tell is not trusted, as one that a purge stated
	/// again, which the purger signed, whoever made it.
	fn made_by_person(&self, space: SpaceId, statement: StatementId) -> bool {
		if self.is_restated(space, statement).unwrap_or(true) {
			return false;
		}
		let Ok(open) = self.space(space) else {
			return false;
		};
		open.stored
			.reading(|stored| -> Result<bool, NodeError> {
				let log = stored.log();
				let Some(key) = log.author_of(statement)? else {
					return Ok(false);
				};
				Ok(log.is_listed(&key, &open.keys)?
					&& !log.is_revoked(&key, &open.keys)?
					&& !log.is_ai_agent(&key, &open.keys)?)
			})
			.unwrap_or(false)
	}

	/// What a clone of a recorded repository takes, or why it may not: never what an AI
	/// agent's replica, or one the space does not know, recorded of it.
	fn to_clone(&self, space: SpaceId, recorded: &Recorded, nested: bool) -> ToClone {
		let trusted = recorded
			.statements
			.iter()
			.all(|statement| self.made_by_person(space, *statement));
		let may_take = |name: &str, address: &str| is_safe_name(name) && cloneable(address).is_ok();
		// The address a clone takes of a remote: of the statement with the smallest ID.
		let first = |name: &str| {
			recorded
				.remotes
				.get(name)
				.and_then(|values| values.first())
				.map(|(address, statement)| (address.clone(), *statement))
		};
		// Of the remotes a clone may take: the one the branch follows, or else `origin`, or
		// else the first by name.
		let preferred: Vec<&String> = recorded
			.upstream
			.iter()
			.filter(|upstream| recorded.remotes.contains_key(*upstream))
			.chain(
				recorded
					.remotes
					.get_key_value("origin")
					.map(|(name, _)| name),
			)
			.chain(recorded.remotes.keys())
			.collect();
		let chosen = preferred
			.iter()
			.find(|name| first(name).is_some_and(|(address, _)| may_take(name, &address)))
			.or_else(|| preferred.first())
			.map(|name| (*name).clone());
		let (remote, address, statement) = match chosen
			.as_ref()
			.and_then(|name| first(name).map(|first| (name, first)))
		{
			Some((name, (address, statement))) => (name.clone(), address.clone(), Some(statement)),
			None => (String::new(), String::new(), None),
		};
		// Only the remote that the branch follows has it by that name.
		let remote_branch = recorded.upstream_branch.clone().filter(|there| {
			recorded.upstream.as_ref() == Some(&remote)
				&& recorded
					.branch
					.as_ref()
					.is_some_and(|branch| branch != there)
		});
		let refused = if statement.is_none() {
			Some("it has no remote".to_owned())
		} else if !is_safe_path(&recorded.path) || recorded.path.contains(char::is_control) {
			Some("its path is not one a folder may hold".to_owned())
		} else if !recorded.path.split('/').all(fits_this_system) {
			Some(Blocked::Unwritable.why().to_owned())
		} else if !trusted {
			Some(
				"an AI agent's replica, or one this library does not know, recorded part of it"
					.to_owned(),
			)
		} else if nested {
			Some("it is inside another Git repository".to_owned())
		} else if let Err(why) = cloneable(&address) {
			Some(why.to_owned())
		} else if !is_safe_name(&remote) {
			Some("its remote's name could be read as an option".to_owned())
		} else if recorded
			.branch
			.iter()
			.chain(&remote_branch)
			.any(|branch| !is_safe_name(branch))
		{
			Some("its branch's name could be read as an option".to_owned())
		} else if recorded
			.pinned
			.as_ref()
			.is_some_and(|pinned| !is_commit(pinned))
		{
			Some("its pinned commit is not one".to_owned())
		} else {
			None
		};
		let others = recorded
			.remotes
			.keys()
			.filter(|name| **name != remote)
			.filter_map(|name| first(name).map(|(other, _)| (name.clone(), other)))
			.filter(|(name, other)| may_take(name, other))
			.collect();
		let recorded_by = statement
			.and_then(|statement| self.device_name_of(space, statement))
			.unwrap_or_else(|| "another device".to_owned());
		ToClone {
			entity: recorded.entity,
			path: recorded.path.clone(),
			remote,
			address,
			others,
			branch: recorded.branch.clone(),
			remote_branch,
			pinned: recorded.pinned.clone(),
			recorded_by,
			refused,
		}
	}

	/// Makes the folder for Git to clone into, empty, hidden beside the clone's place, once
	/// that is checked as a file's is, parents and all: never through a link, outside the
	/// place, into `.nib`, a `.git` or the library's own folder, nor inside another Git
	/// repository. What the space records must still be what `to` says, as the person agreed
	/// to it. [`Library::repository_cloned`] then puts the clone in its place.
	///
	/// # Errors
	///
	/// Returns [`NodeError::RepositoryChanged`] if the record is no longer what `to` says,
	/// or a clone may not take it now, [`NodeError::UnsafePath`] if its place is no safe
	/// one, [`NodeError::PlaceTaken`] if something is there, [`NodeError::CloneRuns`] if
	/// another program clones it, and an error if a folder cannot be made.
	pub fn prepare_clone(
		&self,
		space: SpaceId,
		folder: EntityId,
		to: &ToClone,
	) -> Result<CloneFolder, NodeError> {
		let _locked = self.lock_places()?;
		let root = self.root_here(space, folder)?;
		let apart = self.apart();
		let (all, marked, _) = self.repositories_here(space, (folder, &root, &self.index()?))?;
		let changed = || NodeError::RepositoryChanged(to.path.clone());
		let recorded = all
			.iter()
			.find(|recorded| recorded.entity == to.entity)
			.ok_or_else(changed)?;
		let path = recorded.path.as_str();
		let nested = inside_repository(&root, path, (&all, &marked));
		// As it was asked about, and still one a clone may take.
		let now = self.to_clone(space, recorded, nested);
		if now != *to || now.refused.is_some() {
			return Err(changed());
		}
		if !is_safe_path(path) || path.contains(char::is_control) {
			return Err(NodeError::UnsafePath(path.to_owned()));
		}
		let blocked = |why| not_there(why, (&root, path));
		let target = place_for_new(&root, path, &apart).map_err(blocked)?;
		let mut made: Vec<PathBuf> = target
			.ancestors()
			.skip(1)
			.take_while(|folder| folder.starts_with(&root) && *folder != root)
			.filter(|folder| fs::symlink_metadata(folder).is_err())
			.map(Path::to_path_buf)
			.collect();
		made.reverse();
		if let Some(parent) = target.parent() {
			fs::create_dir_all(parent).map_err(NodeError::file(parent))?;
		}
		// What made the folders may have raced a link into them.
		if place_for_new(&root, path, &apart).map_err(blocked)? != target {
			return Err(NodeError::UnsafePath(path.to_owned()));
		}
		let hidden = temporary_for(&target, CLONE);
		if !remove_stopped_clone(&hidden) {
			return Err(NodeError::CloneRuns {
				path: path.to_owned(),
				hidden,
			});
		}
		fs::create_dir(&hidden).map_err(NodeError::file(&hidden))?;
		let mut place = CloneFolder {
			folder: hidden.join(CLONE),
			hidden,
			made,
			lock: None,
		};
		let lock = place.hidden.join(LOCK);
		let held = File::create_new(&lock).map_err(NodeError::file(&lock))?;
		let held = LockFile::new(held);
		match held.try_lock() {
			// A file system without locks tells no other program that the clone runs.
			Ok(()) | Err(TryLockError::Error(_)) => {}
			Err(error @ TryLockError::WouldBlock) => {
				return Err(NodeError::file(&lock)(error.into()));
			}
		}
		place.lock = Some(held);
		fs::create_dir(&place.folder).map_err(NodeError::file(&place.folder))?;
		Ok(place)
	}

	/// Puts the clone that Git made in `place` at the path of the repository that `to` names,
	/// checked again as [`Library::prepare_clone`] checks it, where nothing came meanwhile,
	/// and notes that this device's copy of the space holds it, with what Git says of the
	/// clone, `described`: no longer one to clone, and one whose folder gone later is
	/// deleted. A clone that cannot go there, or cannot be noted, is removed.
	///
	/// # Errors
	///
	/// Returns [`NodeError::RepositoryChanged`] if the folder no longer records it at that
	/// path, as when another device moved or deleted it meanwhile, [`NodeError::UnsafePath`]
	/// if its way goes through a link now, [`NodeError::PlaceTaken`] if something came to its
	/// place, and an error if it cannot be moved there or the index cannot be written.
	pub fn repository_cloned(
		&self,
		space: SpaceId,
		folder: EntityId,
		(to, described): (&ToClone, &GitRepository),
		place: CloneFolder,
	) -> Result<(), NodeError> {
		let _locked = self.lock_places()?;
		let root = self.root_here(space, folder)?;
		let index = self.index()?;
		let (all, _, layout) = self.repositories_here(space, (folder, &root, &index))?;
		let still = all
			.iter()
			.any(|recorded| recorded.entity == to.entity && recorded.path == to.path);
		if !still {
			return Err(NodeError::RepositoryChanged(to.path.clone()));
		}
		let target = place_for_new(&root, &to.path, &self.apart())
			.map_err(|why| not_there(why, (&root, &to.path)))?;
		rename_new_folder(&place.folder, &target).map_err(|error| match error.kind() {
			io::ErrorKind::AlreadyExists => NodeError::PlaceTaken(target.clone()),
			_ => NodeError::file(&target)(error),
		})?;
		// A link that came in place of a folder on its way took it elsewhere: back to where
		// dropping `place` removes it.
		if !goes_through_folders(&root, &target) {
			let _ = rename_new_folder(&target, &place.folder);
			return Err(NodeError::UnsafePath(to.path.clone()));
		}
		sync_folder_of(&target);
		let record = Snapshot::of(described).to_record();
		let held_at = layout.held_path(&to.path);
		let held_at = held_at.unwrap_or_else(|| to.path.clone());
		let held = index.hold_repository(folder, &held_at, (to.entity, &record));
		if held.is_err() {
			// Back to where dropping `place` removes it.
			let _ = rename_new(&target, &place.folder);
		}
		// Its hidden folder goes while the places are locked.
		drop(place);
		held
	}
}

#[cfg(test)]
mod tests {
	use super::{GitRepository, Snapshot, folders_of};

	#[test]
	fn what_git_said_is_kept_and_read_back_as_it_was() {
		let said = Snapshot::of(&GitRepository {
			path: "proj".to_owned(),
			remotes: vec![
				(
					"origin".to_owned(),
					"https://u:t@example.com/p.git".to_owned(),
				),
				(
					"bad name".to_owned(),
					"https://example.com/x.git".to_owned(),
				),
				("lines".to_owned(), "https://example.com/\ny.git".to_owned()),
			],
			branch: Some("main".to_owned()),
			upstream: Some("origin".to_owned()),
			upstream_branch: Some("trunk".to_owned()),
			commit: Some("a".repeat(40)),
		});
		assert_eq!(said.remotes.len(), 1);
		assert_eq!(said.remotes["origin"], "https://example.com/p.git");
		assert_eq!(Snapshot::from_record(&said.to_record()), said);
	}

	#[test]
	fn a_path_s_folders_are_listed_from_the_outermost() {
		assert_eq!(folders_of("a/b/c").collect::<Vec<_>>(), ["a", "a/b"]);
		assert_eq!(folders_of("c").count(), 0);
	}
}
