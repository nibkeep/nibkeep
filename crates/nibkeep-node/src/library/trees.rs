//! Trees: folders whose files NibKeep tracks by their paths in them, with every version, as
//! Git tracks a working tree ([technical design: trees]). A tree is an entity of its own, with a
//! root on each device that holds a copy of it; each of its files is a file of its own,
//! whatever its content, with its path; a commit is a change for each of its parts, a first
//! that makes its revision, with its message, then one for each entity it records
//! ([technical design: one entity per change]); and each replica keeps the state of its copy in an index of its
//! own, which tells what to read.
//!
//! [technical design: trees]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#15-trees
//! [technical design: one entity per change]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#62-one-entity-per-change

mod branches;
mod commit;
mod compare;
mod diff;
mod git;
mod history;
mod index;
mod locate;
mod paths;
mod repositories;
mod resolve;
mod secrecy;
mod update;
mod walk;
mod write;

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

use nibkeep_base::{EntityId, Hash, SpaceId, StatementId};
use nibkeep_crypto::rand_core::CryptoRng;
use nibkeep_model::storage::Statements as _;
use nibkeep_model::{FieldName, Name, Statement, TypeName, Value, fields};
use nibkeep_std::{
	COMMITTED_IN, CONTENT, EXECUTABLE, FILE, GIT_REPOSITORY, IN_TREE, LINK_TARGET, MEDIA_TYPE,
	ON_DEVICE, PARTS, PATH, REVISION, ROOT_OF, SECRET_CONTENT, SECRET_FILE, SIZE, SYMBOLIC_LINK,
	TREE, TREE_PATH, TREE_ROOT,
};

use nibkeep_log::{ChangeId, Log};
use nibkeep_store::{LogFile, StateFile};

use self::commit::moving;
use self::index::{Entry, INDEX_CONTEXT, Index, SecretVersions, Version};
use self::locate::{
	Blocked, Listings, Located, goes_through_folders, located, located_in, place_for_new, respelled,
};
pub use self::repositories::{CloneFolder, GitRepository, RecordedRepository, ToClone};
use super::Library;
use super::entities::NewValue;
use crate::NodeError;
use crate::rename::rename_new;

pub use self::diff::{DIFF_CONTEXT, FileDiff};
pub use self::history::{BlameLine, TreeLogEntry, TreePoint};
pub use self::paths::is_safe_tree_path;
pub use self::resolve::{Resolution, Resolved, StageHolds, TreeStage, TreeStages};
pub use self::update::Updated;
pub use self::write::{CopiesRemoved, Reverted, Written};

/// The file in the replica's folder that commits to its trees lock, so that two programs
/// never commit to one copy at once.
const LOCK: &str = "trees.lock";

/// The types that a tree's records need.
const TREE_TYPES: [TypeName; 7] = [
	TREE,
	TREE_ROOT,
	FILE,
	SECRET_FILE,
	SYMBOLIC_LINK,
	REVISION,
	GIT_REPOSITORY,
];

/// The fields that a tree records of its files and links, besides the tree they are in,
/// which only a commit changes.
pub(crate) const TREE_FILE_FIELDS: [FieldName; 9] = [
	CONTENT,
	SECRET_CONTENT,
	LINK_TARGET,
	TREE_PATH,
	EXECUTABLE,
	SIZE,
	MEDIA_TYPE,
	COMMITTED_IN,
	fields::NAME,
];

/// A tree of a space, and where its folder is on this device, if it has a root here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tree {
	/// The tree.
	pub id: EntityId,
	/// Its name: that of its folder when it started.
	pub name: Option<String>,
	/// Its folder on this device, if it has one.
	pub root: Option<PathBuf>,
}

/// A file or a link of a tree, as the library has it now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeEntry {
	/// The file or link.
	pub entity: EntityId,
	/// Its path in the tree.
	pub path: String,
	/// What it holds.
	pub kind: TreeEntryKind,
}

/// What a file or a link of a tree holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TreeEntryKind {
	/// A file: its content, unless a purge took it away, and whether it is executable.
	File {
		/// The hash of its content: of branches that merged, the hash of their merge, which
		/// no blob holds.
		content: Option<Hash>,
		/// Whether it is executable.
		executable: bool,
	},
	/// A symbolic link, and what it points to.
	Link {
		/// Its target, as it was written.
		target: String,
	},
	/// A secret file whose content this replica cannot read now: its secrets are locked, or
	/// not on this device ([technical design: secrets in trees]).
	///
	/// [technical design: secrets in trees]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#151-secrets-in-trees
	Sealed,
}

/// What a path of a tree's copy holds that the tree does not, as a commit records it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeChange {
	/// The path; of a move, where it went.
	pub path: String,
	/// What changed.
	pub change: Change,
}

/// What changed at a path of a tree's copy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
	/// A file or a link that the tree does not hold.
	New,
	/// A new version: other content, another target, or a file that became a link or the
	/// other way round.
	Edited,
	/// The same content, executable now or no longer.
	Executable(bool),
	/// Deleted from the copy.
	Deleted,
	/// Moved from another path, with the same content, as Git finds exact renames.
	Moved {
		/// Where it was.
		from: String,
	},
	/// Edited from a version that this replica does not know, as after its index was lost:
	/// a commit records it only with force.
	Unknown,
}

/// What a tree's copy on this device holds that the tree does not, and what the tree holds
/// that the copy does not.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeStatus {
	/// The tree.
	pub tree: EntityId,
	/// Its folder on this device.
	pub root: PathBuf,
	/// What a commit would record, by path.
	pub changes: Vec<TreeChange>,
	/// The paths that changed in the tree since the copy was written, as by another device,
	/// to which an update would bring something: other versions, moves, additions, deletions
	/// and clashes. Of those among the changes, a commit waits for a pull.
	pub behind: Vec<String>,
	/// The conflicts that an update or a revert left in the copy, by path: those the person
	/// has to settle, and those settled that a commit has to record.
	pub conflicts: Vec<TreeConflict>,
	/// What the copy holds that a commit cannot take, by path, with why.
	pub skipped: Vec<(String, String)>,
	/// The commits cut short, as by a crash, before all their parts were made: the next
	/// commit takes in the rest.
	pub cut_short: Vec<CutShort>,
	/// How many files were read in full: those whose size or time changed.
	pub read: usize,
	/// The folders of the copy that hold Git repositories, by their paths in the tree: what
	/// `nib` asks Git about, for a commit to record.
	pub repositories: Vec<String>,
	/// The paths among the changes that are secret files, or would go in as new ones, which
	/// a commit seals for the space's secrets ([technical design: secrets in trees]).
	///
	/// [technical design: secrets in trees]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#151-secrets-in-trees
	pub secret: Vec<String>,
	/// The secret files of the tree that this copy lacks, as this replica cannot read them:
	/// its secrets are locked, or not on this device.
	pub sealed: Vec<String>,
	/// The paths of the tree that the copy holds as they were written or committed, sorted:
	/// neither changes nor conflicts, and nothing that a commit cannot take.
	pub clean: Vec<String>,
	/// What `.nibignore` files leave out of the copy, sorted, as
	/// [`Library::tree_status_ignored`] lists it, and empty from [`Library::tree_status`]: a
	/// folder left out whole as one path ending in `/`, and a file as its path. A file that
	/// the tree holds is never listed, though a `.nibignore` came to name it; a folder left
	/// out whole is, though the tree holds files in it, which stay among the others.
	pub ignored: Vec<String>,
}

/// A conflict at a path of a tree's copy, whose three stages [`Library::tree_stages`] gives,
/// and which [`Library::resolve_in_tree`] settles.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeConflict {
	/// The path, where the copy has the file, or had it.
	pub path: String,
	/// What clashes.
	pub clashes: Vec<TreeClash>,
	/// Whether the person settled it, and a commit has to record that.
	pub settled: bool,
}

/// What clashes in a conflict of a tree's copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TreeClash {
	/// Versions of the content, or of a link's target.
	Content,
	/// A deletion and a change made apart from it.
	Deletion,
	/// Paths that the file was moved to apart.
	Path,
	/// Files added or moved to one path apart.
	Files,
	/// What a revert undoes and what later revisions changed.
	Revert,
}

/// The secret files of a tree, and its ordinary files that look secret
/// ([technical design: secrets in trees]).
///
/// [technical design: secrets in trees]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#151-secrets-in-trees
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TreeSecrets {
	/// The paths of its secret files, ordered.
	pub secret: Vec<String>,
	/// The paths of the secret files that this copy lacks, as this replica cannot read them.
	pub sealed: Vec<String>,
	/// The paths of its ordinary files that a built-in name or a `.nibsecret` file matches,
	/// as files committed before one did: they stay ordinary until made secret.
	pub looking_secret: Vec<String>,
}

/// Where a secret file of a tree is: the tree whose commit made it, which it belongs to for
/// good, and its path there ([technical design: secrets in trees]).
///
/// [technical design: secrets in trees]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#151-secrets-in-trees
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InTree {
	/// The tree.
	pub tree: EntityId,
	/// Its path in the tree, its last if it was deleted from the tree; of competing paths,
	/// the one in the statement with the smallest ID, as [`Library::tree_entries`] gives it.
	/// None if no path that a tree may hold.
	pub path: Option<String>,
}

/// What purging the versions of an ordinary file that a commit made secret takes, and what
/// it leaves.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MadeSecret {
	/// The contents purged, which no other value holds as an ordinary file's, in the order
	/// the file had them.
	pub purged: Vec<Hash>,
	/// The contents left, which another value holds as an ordinary file's, as they were never
	/// secret.
	pub kept: Vec<Hash>,
}

/// A commit that was cut short.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CutShort {
	/// Its revision.
	pub revision: EntityId,
	/// How many parts it was to have.
	pub parts: u64,
	/// How many it has.
	pub made: u64,
}

/// What to commit to a tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Commit<'a> {
	message: Option<&'a str>,
	paths: Vec<String>,
	force: bool,
	cut_after: Option<usize>,
	repositories: Option<Repositories<'a>>,
	secret: Vec<String>,
	ordinary: Vec<String>,
	leave_secrets: bool,
	meanwhile: Option<Meanwhile<'a>>,
}

/// What runs while a commit saves, as another program writing to the replica then would.
#[derive(Clone, Copy)]
struct Meanwhile<'a>(&'a dyn Fn());

impl std::fmt::Debug for Meanwhile<'_> {
	fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		formatter.write_str("Meanwhile")
	}
}

impl PartialEq for Meanwhile<'_> {
	fn eq(&self, other: &Self) -> bool {
		std::ptr::addr_eq(self.0, other.0)
	}
}

impl Eq for Meanwhile<'_> {}

/// Where a commit learns what Git says of the repositories in a copy.
#[derive(Clone, Copy)]
enum Repositories<'a> {
	/// As given.
	Given(&'a [GitRepository]),
	/// From what reads them, given the folders found.
	Read(&'a dyn Fn(&[String]) -> Vec<GitRepository>),
}

impl std::fmt::Debug for Repositories<'_> {
	fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::Given(repositories) => {
				formatter.debug_tuple("Given").field(repositories).finish()
			}
			Self::Read(_) => formatter.write_str("Read"),
		}
	}
}

impl PartialEq for Repositories<'_> {
	fn eq(&self, other: &Self) -> bool {
		match (self, other) {
			(Self::Given(a), Self::Given(b)) => a == b,
			(Self::Read(a), Self::Read(b)) => std::ptr::addr_eq(*a, *b),
			_ => false,
		}
	}
}

impl Eq for Repositories<'_> {}

impl<'a> Commit<'a> {
	/// Everything that changed, with a message or without.
	#[must_use]
	pub fn new(message: Option<&'a str>) -> Self {
		Self {
			message,
			paths: Vec::new(),
			force: false,
			cut_after: None,
			repositories: None,
			secret: Vec::new(),
			ordinary: Vec::new(),
			leave_secrets: false,
			meanwhile: None,
		}
	}

	/// Records the Git repositories in the copy as Git describes them: those found new, and
	/// what changed of those the tree records, which moved or are gone. Without it, a
	/// commit leaves repositories as they are.
	#[must_use]
	pub fn with_repositories(mut self, repositories: &'a [GitRepository]) -> Self {
		self.repositories = Some(Repositories::Given(repositories));
		self
	}

	/// Records the Git repositories in the copy as `read` describes the folders that the
	/// commit finds holding them, as with [`Commit::with_repositories`]: for a program that
	/// asks Git only once the folder is walked.
	#[must_use]
	pub fn with_repositories_read_by(
		mut self,
		read: &'a dyn Fn(&[String]) -> Vec<GitRepository>,
	) -> Self {
		self.repositories = Some(Repositories::Read(read));
		self
	}

	/// Only what changed at these paths of the tree, or in these folders of it; a move
	/// counts if either of its ends does.
	#[must_use]
	pub fn with_paths(mut self, paths: Vec<String>) -> Self {
		self.paths = paths;
		self
	}

	/// Records what was edited from a version this replica does not know, and the deletion
	/// of every file of a copy that holds none. A path that is behind or unsettled is refused
	/// all the same: an update brings it, and settling it says which side counts.
	#[must_use]
	pub fn with_force(mut self) -> Self {
		self.force = true;
		self
	}

	/// Takes in as secret files the new files at these paths, which no built-in name or
	/// `.nibsecret` file makes secret; and makes secret the ordinary files committed there:
	/// each becomes a new secret file, the old one deleted, whose versions
	/// [`Library::purge_made_secret`] purges once the person agrees.
	#[must_use]
	pub fn with_secret(mut self, paths: Vec<String>) -> Self {
		self.secret = paths;
		self
	}

	/// Takes in as ordinary files the new files at these paths, which would be secret.
	#[must_use]
	pub fn with_ordinary(mut self, paths: Vec<String>) -> Self {
		self.ordinary = paths;
		self
	}

	/// Commits the rest where a change of a secret file cannot be sealed, as the secrets are
	/// locked or not on this device, which leaves those changes for a later commit.
	#[must_use]
	pub fn leaving_secrets(mut self) -> Self {
		self.leave_secrets = true;
		self
	}

	/// Stops after this many parts, as a crash would: for trying what devices do with a
	/// commit cut short.
	#[must_use]
	pub fn cut_after(mut self, parts: usize) -> Self {
		self.cut_after = Some(parts);
		self
	}

	/// Runs `during` once the copy is read and before the commit is saved, as another
	/// program that writes to the replica then would, such as `nibsync` taking in a sync:
	/// for trying what a commit does with what arrives while it saves.
	#[must_use]
	pub fn meanwhile(mut self, during: &'a dyn Fn()) -> Self {
		self.meanwhile = Some(Meanwhile(during));
		self
	}
}

/// What a commit recorded.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Committed {
	/// The commit's revision, which its first part made; none if nothing changed.
	pub revision: Option<EntityId>,
	/// How many parts it made, a change for each: the first, with the revision, and one for
	/// each entity it recorded ([technical design: one entity per change]).
	///
	/// [technical design: one entity per change]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#62-one-entity-per-change
	pub parts: usize,
	/// What it recorded, by path.
	pub changes: Vec<TreeChange>,
	/// What it recorded of Git repositories, by path.
	pub repositories: Vec<TreeChange>,
	/// The paths of the secret files it recorded, new versions or new files, ordered.
	pub secret: Vec<String>,
	/// The paths of the changes of secret files that it left, as the secrets were locked or
	/// not on this device, which a later commit takes.
	pub left: Vec<String>,
	/// The paths of the files whose deletion it left, as another device's change of the
	/// file arrived while it saved: a pull brings that change, and a later commit the
	/// deletion, if the person still wants it. Ordered as recorded.
	pub behind: Vec<String>,
	/// The paths of the new ordinary files that hold the content of a secret file of the
	/// tree, which the secrets do not protect there.
	pub unprotected: Vec<String>,
	/// The ordinary files it made secret, each now a new secret file at its path, whose old
	/// versions [`Library::purge_made_secret`] purges.
	pub made_secret: Vec<EntityId>,
}

/// How much a tree would take in if it started in a folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartPreview {
	/// How many files and links.
	pub files: usize,
	/// How many bytes the files hold.
	pub bytes: u64,
	/// The folders that hold Git repositories, by their paths in the tree, which it records
	/// as references.
	pub repositories: Vec<String>,
}

/// What starting a tree did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeStarted {
	/// The tree.
	pub tree: EntityId,
	/// Its folder on this device, as the file system resolves it.
	pub root: PathBuf,
	/// Its first commit, of every file in the folder.
	pub committed: Committed,
}

/// A file or a link of a tree, as the state says.
#[derive(Clone, Debug)]
struct Current {
	entity: EntityId,
	/// Its version, or `None` for a file whose content a purge took away.
	version: Option<Version>,
}

/// The files and links of a tree, and its Git repositories, as the state says.
#[derive(Debug, Default)]
struct TreeState {
	by_path: BTreeMap<String, Current>,
	by_entity: BTreeMap<EntityId, String>,
	/// The paths whose values in the tree clash with each other.
	competing: BTreeSet<String>,
	/// The deleted files and links, by their last paths: what a file restored at its path
	/// is again.
	deleted: BTreeMap<String, Current>,
	/// The version of each file and link that is not deleted, its own, also of one that
	/// competes for its path with another.
	own: BTreeMap<EntityId, Option<Version>>,
	/// The files and links with several versions, as when two devices committed one file
	/// apart, and what became of them.
	branched: BTreeMap<EntityId, Branched>,
	/// The texts of merges of branches, by their hashes, which no blob holds.
	texts: BTreeMap<Hash, Vec<u8>>,
	/// The paths of the files and links that two devices moved apart, which clash, with the
	/// path they moved it from, if that is known: each is at its place at any of them.
	paths: BTreeMap<EntityId, (Vec<String>, Option<String>)>,
	/// The files and links deleted on one device while another gave them a new version,
	/// before either saw the other, which clash: they stay until a commit settles them,
	/// keeping them, or deleting them again.
	contested: BTreeSet<EntityId>,
	/// The statements behind each file and link, deleted ones too.
	heads: BTreeMap<EntityId, Heads>,
	/// The files and links at each path that holds several, the one recorded first before
	/// the others: the path's own.
	rivals: BTreeMap<String, Vec<EntityId>>,
	/// The secret files of the tree, whose content only the space's secrets open.
	secret: BTreeSet<EntityId>,
	/// The secret files whose versions this replica cannot read now, as its secrets are
	/// locked or not on this device, and of which its copy holds nothing, by path.
	sealed: BTreeMap<String, EntityId>,
	/// Every path that a secret file of the tree has had: a new file there is secret too.
	secret_paths: BTreeSet<String>,
	/// The Git repositories that the tree records, at the paths that a tree may hold.
	repositories: BTreeMap<EntityId, repositories::Recorded>,
}

/// The current statements behind a file or a link, by what they say.
#[derive(Clone, Debug, Default)]
struct Heads {
	/// Of its content, or its target.
	content: Vec<StatementId>,
	path: Vec<StatementId>,
	executable: Vec<StatementId>,
	deletions: Vec<StatementId>,
}

impl Heads {
	fn all(&self) -> impl Iterator<Item = StatementId> {
		[&self.content, &self.path, &self.executable, &self.deletions]
			.into_iter()
			.flatten()
			.copied()
	}
}

/// What became of the versions of a file or a link that has several.
#[derive(Clone, Debug)]
struct Branched {
	/// The versions, each once, in the order of their statements' IDs.
	versions: Vec<Version>,
	/// Whether they clash.
	clash: bool,
	/// Whether this device cannot read what their merge needs: the first stands in.
	missing: bool,
}

impl TreeState {
	/// Takes in a Git repository as the state records it, if it does, at a path that a tree
	/// may hold.
	fn take_repository(&mut self, recorded: Option<repositories::Recorded>) {
		let recorded = recorded.filter(|recorded| is_safe_tree_path(&recorded.path));
		self.repositories
			.extend(recorded.map(|recorded| (recorded.entity, recorded)));
	}

	/// The text of a version that no blob holds, as it merges branches.
	fn text_of(&self, version: &Version) -> Option<&[u8]> {
		match version {
			Version::File { content, .. } => self.texts.get(content).map(Vec::as_slice),
			Version::Link { .. } => None,
		}
	}

	/// What to write of a version of the tree.
	fn content<'a>(&'a self, version: &'a Version, secret: bool) -> write::Content<'a> {
		match (self.text_of(version), version) {
			(Some(text), Version::File { executable, .. }) => {
				write::Content::bytes(text, *executable, secret)
			}
			_ => write::Content::of(version, secret),
		}
	}

	/// The contents that the version the tree shows of a file merges, if no blob holds it.
	fn parts_of(&self, entity: EntityId) -> Vec<Hash> {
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
	fn beside(&self, entity: EntityId) -> Vec<EntityId> {
		self.by_entity
			.get(&entity)
			.and_then(|path| self.rivals.get(path))
			.cloned()
			.unwrap_or_else(|| vec![entity])
	}

	/// Whether two files or links at one path are one to the person: the same content or
	/// target, both secret or neither.
	fn alike(&self, one: EntityId, other: EntityId) -> bool {
		let own = |entity| self.own.get(&entity).and_then(Option::as_ref);
		self.is_secret(one) == self.is_secret(other)
			&& matches!((own(one), own(other)), (Some(a), Some(b)) if compare::same_content(a, b))
	}

	/// The other files and links at the path of `entity` that clash with it.
	fn clashing_beside(&self, entity: EntityId) -> Vec<EntityId> {
		self.beside(entity)
			.into_iter()
			.filter(|other| *other != entity && !self.alike(entity, *other))
			.collect()
	}

	/// The statements behind a file or a link, and behind the others at its path: what a copy
	/// that has all of them has seen.
	fn all_heads(&self, entity: EntityId) -> BTreeSet<StatementId> {
		self.beside(entity)
			.iter()
			.filter_map(|beside| self.heads.get(beside))
			.flat_map(Heads::all)
			.collect()
	}

	/// Whether values of the tree clash at a file or a link.
	fn clashes(&self, entity: EntityId) -> bool {
		self.branched
			.get(&entity)
			.is_some_and(|branched| branched.clash)
			|| self.paths.contains_key(&entity)
			|| self.contested.contains(&entity)
			|| !self.clashing_beside(entity).is_empty()
	}

	/// The statements that a copy holding the first of what clashes at a file builds on, with
	/// the version it holds: what a clone writes, for the next update to bring the rest.
	fn first_of(&self, entity: EntityId) -> (BTreeSet<StatementId>, Option<Version>) {
		let own = self.own.get(&entity).cloned().flatten();
		let Some(heads) = self.heads.get(&entity) else {
			return (BTreeSet::new(), own);
		};
		let branched = self.branched.get(&entity).filter(|branched| branched.clash);
		let first = |ids: &[StatementId], alone: bool| -> Vec<StatementId> {
			ids.iter()
				.copied()
				.take(if alone { 1 } else { ids.len() })
				.collect()
		};
		let seen = first(&heads.content, branched.is_some())
			.into_iter()
			.chain(first(&heads.path, self.paths.contains_key(&entity)))
			.chain(heads.executable.iter().copied())
			.collect();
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
	/// its copy here held when it was last written or committed, as the index says, so that
	/// the copy is neither written over nor deleted, and nothing of it is taken for a change,
	/// until the secrets open what the tree holds.
	fn fill_sealed(&mut self, entries: &BTreeMap<String, Entry>) {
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

	/// Whether a file of the tree is a secret one.
	fn is_secret(&self, entity: EntityId) -> bool {
		self.secret.contains(&entity)
	}

	/// Whether `entity` is at `path`: its path, or one of those that compete.
	fn at(&self, entity: EntityId, path: &str) -> bool {
		self.by_entity.get(&entity).is_some_and(|at| at == path)
			|| self
				.paths
				.get(&entity)
				.is_some_and(|(paths, _)| paths.iter().any(|at| at == path))
	}

	/// Whether the state holds `version` of `entity`, wherever it is.
	fn has_version(&self, entity: EntityId, version: &Version) -> bool {
		self.own
			.get(&entity)
			.is_some_and(|own| own.as_ref() == Some(version))
	}
}

impl Library {
	/// Whether a tree could start in `folder`, and how much it would take in: for asking the
	/// person first, as [`Library::start_tree`] makes the folder's files the tree's copies.
	///
	/// # Errors
	///
	/// As [`Library::start_tree`], before it writes anything.
	pub fn would_start_tree(
		&self,
		space: SpaceId,
		folder: &Path,
	) -> Result<StartPreview, NodeError> {
		let root = self.checked_new_root(space, folder)?;
		let walked = walk::walk(&root, &BTreeSet::new(), &self.apart());
		Ok(StartPreview {
			files: walked.found.len(),
			bytes: walked.found.values().map(|found| found.size).sum(),
			repositories: walked.repositories,
		})
	}

	/// Starts a tree in `folder`: a tree named after the folder, its root on this device,
	/// and a first commit of every file in it, with `message`, in parts, as every commit is.
	/// The folder's files become the tree's copies, which a purge of
	/// their content deletes where they were not edited, so apps ask the person first.
	///
	/// # Errors
	///
	/// Returns [`NodeError::TreeInTree`] if the folder is in a tree's folder on this device,
	/// or holds one; [`NodeError::GitRepositoryHere`] if it holds a Git repository, which
	/// trees record as references; the errors of [`Library::commit_tree`] for secret files;
	/// and another error if it is no folder, or reading it or saving the changes fails.
	pub fn start_tree(
		&mut self,
		space: SpaceId,
		folder: &Path,
		message: Option<&str>,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<TreeStarted, NodeError> {
		self.start_tree_with(space, folder, &Commit::new(message), wall_millis, rng)
	}

	/// Starts a tree in `folder`, as [`Library::start_tree`] does, with the first commit's
	/// message and the Git repositories in the folder, as Git describes them, from `commit`.
	///
	/// # Errors
	///
	/// As [`Library::start_tree`].
	pub fn start_tree_with(
		&mut self,
		space: SpaceId,
		folder: &Path,
		commit: &Commit<'_>,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<TreeStarted, NodeError> {
		self.check_not_revoked(space)?;
		let _locked = self.lock_trees()?;
		let root = self.checked_new_root(space, folder)?;
		self.install_standard(space, &TREE_TYPES, wall_millis, rng)?;
		let name = root
			.file_name()
			.map(|name| name.to_string_lossy().into_owned())
			.filter(|name| !name.is_empty());
		let mut values = Vec::new();
		if let Some(name) = name {
			values.push(NewValue::new(fields::NAME, Value::Name(Name::new(&name))));
		}
		let (tree, founded) = self.new_entity(space, &[TREE], values, rng)?;
		let (root_entity, rooted) = self.new_entity(
			space,
			&[TREE_ROOT],
			vec![
				NewValue::new(ROOT_OF, Value::Reference(tree)),
				NewValue::new(ON_DEVICE, Value::Reference(self.info.device)),
				NewValue::new(PATH, Value::Text(root.to_string_lossy().into_owned())),
			],
			rng,
		)?;
		// The root is this device's own record, saved with the commit, which no other device
		// waits for.
		let founding = vec![(Some(tree), founded), (None, rooted)];
		let committed =
			self.commit_in(space, (tree, &root), commit, founding, (wall_millis, rng))?;
		self.index()?.set_root(tree, root_entity, &root)?;
		Ok(TreeStarted {
			tree,
			root,
			committed,
		})
	}

	/// The trees of a space that are not deleted, with their folders on this device, ordered
	/// by name.
	///
	/// # Errors
	///
	/// Returns an error if the library has no such space, or the space cannot be read.
	pub fn trees(&self, space: SpaceId) -> Result<Vec<Tree>, NodeError> {
		let open = self.space(space)?;
		let state = open.stored.log().state();
		let roots = self.roots_here(space)?;
		let mut trees = Vec::new();
		for tree in super::entities::with_type(&open.stored, &TREE)? {
			let tree = state.canonical(tree)?;
			if state.is_deleted(tree)? || trees.iter().any(|known: &Tree| known.id == tree) {
				continue;
			}
			trees.push(Tree {
				id: tree,
				name: self.name(space, tree)?,
				root: roots.get(&tree).cloned(),
			});
		}
		trees.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
		Ok(trees)
	}

	/// Finds a tree in whichever space holds it, or in the space chosen, if one is, by its
	/// ID, the start of its ID, or its name, in any case, as [`Library::locate`] finds an
	/// entity, but among trees alone: a space, a Git repository or a file that has the
	/// tree's name is never taken for it.
	///
	/// # Errors
	///
	/// Returns [`NodeError::NotATree`] if the reference finds only what is no tree,
	/// [`NodeError::NoEntity`] if it finds nothing, and [`NodeError::Ambiguous`] if several
	/// trees match, in one space or in several.
	pub fn locate_tree(&self, reference: &str) -> Result<(SpaceId, EntityId), NodeError> {
		let spaces = match self.chosen {
			Some(chosen) => vec![chosen],
			None => self.spaces(),
		};
		let mut found = Vec::new();
		let mut others = false;
		for space in spaces {
			let candidates = match self.find_entity(space, reference) {
				Ok(entity) => vec![entity],
				Err(NodeError::Ambiguous { candidates, .. }) => candidates,
				Err(NodeError::NoEntity(_)) => continue,
				Err(error) => return Err(error),
			};
			for tree in candidates {
				if !self.own_types(space, tree)?.contains(&TREE) {
					others = true;
				} else if !found.contains(&(space, tree)) {
					found.push((space, tree));
				}
			}
		}
		match found.as_slice() {
			[only] => Ok(*only),
			[] if others => Err(NodeError::NotATree(reference.to_owned())),
			[] => Err(NodeError::NoEntity(reference.to_owned())),
			_ => Err(NodeError::Ambiguous {
				reference: reference.to_owned(),
				candidates: found.iter().map(|&(_, tree)| tree).collect(),
			}),
		}
	}

	/// The tree whose folder on this device holds `folder`, or is it, if there is one.
	///
	/// # Errors
	///
	/// Returns an error if the library has no such space, or the space cannot be read.
	pub fn tree_at(&self, space: SpaceId, folder: &Path) -> Result<Option<Tree>, NodeError> {
		let Some(folder) = resolved(folder) else {
			return Ok(None);
		};
		let roots = self.roots_here(space)?;
		let Some((&tree, root)) = roots.iter().find(|(_, root)| folder.starts_with(root)) else {
			return Ok(None);
		};
		Ok(Some(Tree {
			id: tree,
			name: self.name(space, tree)?,
			root: Some(root.clone()),
		}))
	}

	/// The files and links of a tree, as the library has them now, ordered by path. Of
	/// competing values, the one in the statement with the smallest ID.
	///
	/// # Errors
	///
	/// Returns an error if the library has no such space, or the space cannot be read.
	pub fn tree_entries(
		&self,
		space: SpaceId,
		tree: EntityId,
	) -> Result<Vec<TreeEntry>, NodeError> {
		let state = self.tree_state(space, tree)?;
		let mut entries: Vec<TreeEntry> = state
			.by_path
			.into_iter()
			.map(|(path, current)| TreeEntry {
				entity: current.entity,
				path,
				kind: match current.version {
					Some(Version::Link { target }) => TreeEntryKind::Link { target },
					Some(Version::File {
						content,
						executable,
					}) => TreeEntryKind::File {
						content: Some(content),
						executable,
					},
					None => TreeEntryKind::File {
						content: None,
						executable: false,
					},
				},
			})
			.chain(state.sealed.into_iter().map(|(path, entity)| TreeEntry {
				entity,
				path,
				kind: TreeEntryKind::Sealed,
			}))
			.collect();
		entries.sort_by(|a, b| a.path.cmp(&b.path));
		Ok(entries)
	}

	/// What the copy of a tree on this device holds that the tree does not, and what the
	/// tree holds that the copy does not. It reads only the files whose size or
	/// modification time changed since they were written or committed, and records what it
	/// found unchanged, so that it is not read again. It waits for a commit to the tree that
	/// runs, and deletes the copies of content that a purge took away, as
	/// [`Library::settle_checkouts`] does after a sync.
	///
	/// # Errors
	///
	/// Returns [`NodeError::NoTreeHere`] if the tree has no folder on this device,
	/// [`NodeError::TreeFolderGone`] if its folder is gone, and an error if the space or the
	/// index cannot be read.
	pub fn tree_status(&self, space: SpaceId, tree: EntityId) -> Result<TreeStatus, NodeError> {
		self.tree_status_in(space, tree, false)
	}

	/// What [`Library::tree_status`] says, and what `.nibignore` files leave out of the copy,
	/// which takes a second walk of its folder.
	///
	/// # Errors
	///
	/// As [`Library::tree_status`].
	pub fn tree_status_ignored(
		&self,
		space: SpaceId,
		tree: EntityId,
	) -> Result<TreeStatus, NodeError> {
		self.tree_status_in(space, tree, true)
	}

	/// What [`Library::tree_status`] says, with what is ignored, if `ignored`.
	fn tree_status_in(
		&self,
		space: SpaceId,
		tree: EntityId,
		ignored: bool,
	) -> Result<TreeStatus, NodeError> {
		let _locked = self.lock_trees()?;
		let root = self.root_here(space, tree)?;
		let mut index = self.index()?;
		let purged = self.learn_purges(space, &index)?;
		let state = self.tree_state_known(space, tree, &index)?;
		let apart = self.apart();
		settle_tree((tree, &root, &apart), &mut index, (&purged, &state))?;
		self.follow_cut_short(space, (tree, &root, &apart), &mut index, &state)?;
		let state = self.state_to_pull(space, tree, state, &index)?.state;
		// Where content was purged, new files are read too, as a commit reads them, so that
		// one holding it is not shown as a change to commit.
		let read_new = !purged.is_empty();
		let compared = self.compare(space, (tree, &root), &state, &index, (&purged, read_new))?;
		index.change(tree, &compared.forgotten, &compared.refreshed)?;
		self.note_secrets(space, (tree, &index), &state, &compared.refreshed)?;
		index.unmark(tree, &compared.unmarked)?;
		if compared.known {
			index.know(tree)?;
		}
		// A file found is clean unless it is a change, a conflict, or what a commit cannot
		// take: a file the tree does not hold is a new one, a change.
		let clean = {
			let changed: BTreeSet<&str> = (compared.pending.iter())
				.map(|pending| pending.path.as_str())
				.chain(
					compared
						.conflicts
						.iter()
						.map(|conflict| conflict.path.as_str()),
				)
				.chain(compared.skipped.iter().map(|(path, _)| path.as_str()))
				.collect();
			(compared.found.iter())
				.filter(|path| !changed.contains(path.as_str()))
				.cloned()
				.collect()
		};
		let ignored = if ignored {
			let skipped: BTreeSet<&str> = (compared.skipped.iter())
				.map(|(path, _)| path.as_str())
				.collect();
			let taken = |path: &str| {
				compared.found.contains(path)
					|| skipped.contains(path)
					|| state.by_path.contains_key(path)
			};
			walk::ignored(
				&root,
				(&compared.left_out, &self.apart()),
				&compared.folders,
				&taken,
			)
		} else {
			Vec::new()
		};
		// What a pull would bring something to: the copies as they are, and edited ones,
		// whose commits wait for it.
		let mut behind = compared.behind;
		behind.extend(
			compared
				.pending
				.iter()
				.filter(|pending| pending.stale)
				.map(|pending| pending.path.clone()),
		);
		Ok(TreeStatus {
			tree,
			root,
			changes: compared
				.pending
				.iter()
				.filter(|pending| !pending.unsettled)
				.map(|pending| TreeChange {
					path: pending.path.clone(),
					change: pending.change.clone(),
				})
				.collect(),
			secret: compared
				.pending
				.iter()
				.filter(|pending| pending.secret && !pending.unsettled)
				.map(|pending| pending.path.clone())
				.collect(),
			sealed: state.sealed.keys().cloned().collect(),
			behind: behind.into_iter().collect(),
			conflicts: compared.conflicts,
			skipped: compared
				.skipped
				.into_iter()
				.chain(compared.marked)
				.collect(),
			cut_short: self.cut_short(space, tree)?,
			read: compared.read,
			repositories: compared.repositories,
			clean,
			ignored,
		})
	}

	/// Commits what changed in the copy of a tree on this device, or at the paths given: new
	/// files and links, new versions, moves, deletions and executable bits, in parts made one
	/// after another ([technical design: one entity per change]): a first that makes the commit's revision, with
	/// the message and how many parts there are, then a part for each entity it records,
	/// which names the revision. Every version is sealed into the store, whatever storage
	/// policies say. Returns nothing if nothing changed.
	///
	/// [technical design: one entity per change]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#62-one-entity-per-change
	///
	/// # Errors
	///
	/// Returns [`NodeError::TreeStale`] if an update would bring something to a path it
	/// records, as another device's version, and [`NodeError::TreeUnsettled`] if a conflict
	/// waits there for the person; [`NodeError::UnknownVersion`] if a copy was
	/// edited from a version this replica does not know, and [`NodeError::TreeEmptied`] if
	/// every file of the tree is gone from its copy, unless the commit is forced;
	/// [`NodeError::NoTreeHere`] if the tree has no folder on this device, and
	/// [`NodeError::TreeFolderGone`] if its folder is gone; [`NodeError::SecretsNeeded`] if a
	/// change of a secret file needs the secrets, locked or not set up, and the errors of
	/// setting up a shared space's secrets for its first secret file, such as
	/// [`NodeError::AdminsOnly`] or [`NodeError::SpaceSecretsElsewhere`], unless the commit
	/// leaves such changes; and an error if a file cannot be read or the changes saved.
	pub fn commit_tree(
		&mut self,
		space: SpaceId,
		tree: EntityId,
		commit: &Commit<'_>,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<Committed, NodeError> {
		self.check_not_revoked(space)?;
		let _locked = self.lock_trees()?;
		let root = self.root_here(space, tree)?;
		self.install_standard(space, &TREE_TYPES, wall_millis, rng)?;
		self.commit_in(space, (tree, &root), commit, Vec::new(), (wall_millis, rng))
	}

	/// The secret files of a tree, and its ordinary files that a built-in name, or a
	/// `.nibsecret` file of this device's copy, matches: files committed before one did,
	/// which stay ordinary until a commit makes them secret.
	///
	/// # Errors
	///
	/// Returns [`NodeError::NotATree`] if `tree` is none, and an error if the space, the
	/// index or the copy cannot be read.
	pub fn tree_secrets(&self, space: SpaceId, tree: EntityId) -> Result<TreeSecrets, NodeError> {
		let tree = self.check_tree(space, tree)?;
		let state = self.tree_state(space, tree)?;
		let rules = match self.root_here(space, tree) {
			Ok(root) => {
				let index = self.index()?;
				let left_out = self.left_out(space, tree, &root, &index)?;
				secrecy::Rules::of_copy(&walk::walk(&root, &left_out, &self.apart()).found)
			}
			Err(_) => secrecy::Rules::built_in(),
		};
		let mut listed = TreeSecrets {
			sealed: state.sealed.keys().cloned().collect(),
			..TreeSecrets::default()
		};
		for (path, current) in &state.by_path {
			if state.is_secret(current.entity) {
				listed.secret.push(path.clone());
			} else if matches!(current.version, Some(Version::File { .. })) && rules.is_secret(path)
			{
				listed.looking_secret.push(path.clone());
			}
		}
		listed.secret.extend(listed.sealed.iter().cloned());
		listed.secret.sort();
		listed.secret.dedup();
		Ok(listed)
	}

	/// The tree that a secret file belongs to, and its path there, if it is a tree's: the
	/// tree whose commit made it, whatever changes said later of its tree, as any replica of
	/// the space may say them, an AI agent's too. A secret file that no commit of a tree
	/// made, as a password record's, is no tree's, whatever its tree and path say. A file
	/// deleted from its tree is still the tree's. It needs neither the secrets nor a copy of
	/// the tree on this device.
	///
	/// # Errors
	///
	/// Returns an error if the library has no such space, or the space cannot be read.
	pub fn secret_file_in_tree(
		&self,
		space: SpaceId,
		file: EntityId,
	) -> Result<Option<InTree>, NodeError> {
		self.space(space)?.stored.reading(|stored| {
			let state = stored.log().state();
			let file = state.canonical(file)?;
			let Secrecy::Of(tree) = secret_file_of(state, file)? else {
				return Ok(None);
			};
			let mut statements = state.current(file, &TREE_PATH)?;
			statements.sort_by_key(|statement| statement.id);
			let path = statements
				.iter()
				.find_map(|statement| match &statement.value {
					Value::Text(path) => Some(path.clone()),
					_ => None,
				})
				.filter(|path| is_safe_tree_path(path));
			Ok(Some(InTree { tree, path }))
		})
	}

	/// What purging the versions of an ordinary file that a commit made secret would take:
	/// the contents its versions held, current or past, that no other value holds as an
	/// ordinary file's, which [`Library::purge_made_secret`] purges; and those that another
	/// holds, which were never secret, and stay. A file that is not deleted, as one still in
	/// its tree, takes nothing.
	///
	/// # Errors
	///
	/// The errors of [`Library::purgeable`].
	pub fn would_purge_made_secret(
		&self,
		space: SpaceId,
		file: EntityId,
	) -> Result<MadeSecret, NodeError> {
		let mut contents: Vec<(Option<nibkeep_time::Timestamp>, Hash)> = Vec::new();
		{
			let state = self.space(space)?.stored.log().state();
			if !state.is_deleted(state.canonical(file)?)? {
				return Ok(MadeSecret::default());
			}
			for id in state.storage().of_field(file, &CONTENT)? {
				if let Some(recorded) = state.storage().get(id)?
					&& let Value::Blob { hash: content, .. } = recorded.statement.value
					&& contents.iter().all(|(_, known)| *known != content)
				{
					contents.push((state.recorded(id)?, content));
				}
			}
		}
		contents.sort();
		let mut made = MadeSecret::default();
		for (_, content) in contents {
			let purge = self.purgeable(space, file, &CONTENT, Some(&Value::content(content)))?;
			if purge.also.is_empty() {
				made.purged.push(content);
			} else {
				made.kept.push(content);
			}
		}
		Ok(made)
	}

	/// Purges, for good and everywhere, the contents of the versions of an ordinary file that
	/// a commit made secret, as [`Library::would_purge_made_secret`] finds them, once the
	/// person agreed: the secret file at its path keeps its own sealed copy.
	///
	/// # Errors
	///
	/// The errors of [`Library::purge`].
	pub fn purge_made_secret(
		&mut self,
		space: SpaceId,
		file: EntityId,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<MadeSecret, NodeError> {
		let made = self.would_purge_made_secret(space, file)?;
		for content in &made.purged {
			let value = Value::content(*content);
			self.purge(space, file, &CONTENT, Some(&value), wall_millis, rng)?;
		}
		Ok(made)
	}

	/// Moves a file or a link of a tree, or a folder with everything in it, on the disk and
	/// in the tree at once, as one commit: from the path `from` of the tree to `to`, which
	/// must be free, or spell `from` in other case. Nothing is replaced, not even what
	/// another program puts there meanwhile, but on a file system that cannot refuse to
	/// replace. Edits not committed move with the copy, and stay to commit.
	///
	/// # Errors
	///
	/// Returns [`NodeError::NotInTree`] if the tree holds nothing at or under `from`,
	/// [`NodeError::UnsafePath`] if `to` is no path a tree may hold, would go through a link
	/// or names what cannot be written here, [`NodeError::PlaceTaken`] if something is at
	/// `to`, and an error if moving or saving fails.
	pub fn move_in_tree(
		&mut self,
		space: SpaceId,
		tree: EntityId,
		(from, to): (&str, &str),
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<Committed, NodeError> {
		self.check_not_revoked(space)?;
		let _locked = self.lock_trees()?;
		let root = self.root_here(space, tree)?;
		if !is_safe_tree_path(to) || !to.split('/').all(paths::fits_this_system) {
			return Err(NodeError::UnsafePath(to.to_owned()));
		}
		self.install_standard(space, &TREE_TYPES, wall_millis, rng)?;
		let state = self.tree_state(space, tree)?;
		let mut index = self.index()?;
		let entries = index.entries(tree)?;
		let under = |path: &str| path == from || path.starts_with(&format!("{from}/"));
		let moved_to = |path: &str| format!("{to}{}", &path[from.len()..]);
		// Every file and link there, those that compete for one path too.
		let moved: Vec<(String, String, EntityId)> = state
			.by_entity
			.iter()
			.filter(|(_, path)| under(path))
			.map(|(entity, path)| (path.clone(), moved_to(path), *entity))
			.collect();
		if moved.is_empty() {
			return Err(NodeError::NotInTree(from.to_owned()));
		}
		if to == from || to.starts_with(&format!("{from}/")) {
			return Err(NodeError::UnsafePath(to.to_owned()));
		}
		// The tree holds nothing at `to`, nor in it, nor a file on its way, even where its
		// copy is gone: one path holds one file.
		let clashes = |path: &String| {
			path == to || path.starts_with(&format!("{to}/")) || to.starts_with(&format!("{path}/"))
		};
		if state.by_path.keys().chain(entries.keys()).any(clashes) {
			return Err(NodeError::PlaceTaken(root.join(to)));
		}
		let apart = self.apart();
		let Located::Here(source) = located(&root, from, &apart) else {
			return Err(NodeError::NotInTree(from.to_owned()));
		};
		self.check_tree_movable((space, tree), (&root, &index), from)?;
		let copy = MovedCopy::moved(&root, source, (from, to), &apart)?;
		let mut parts: Vec<(EntityId, Vec<nibkeep_model::Operation>)> = Vec::new();
		let mut changes = Vec::new();
		let mut removed = Vec::new();
		let mut set = Vec::new();
		let mut made: Vec<(EntityId, StatementId)> = Vec::new();
		{
			let open = self.space(space)?;
			let space_state = open.stored.log().state();
			for (old, new, entity) in &moved {
				let operations = moving(space_state, *entity, (old, new), None, rng)?;
				made.extend(commit::asserted(&operations).map(|id| (*entity, id)));
				parts.push((*entity, operations));
				changes.push(TreeChange {
					path: new.clone(),
					change: Change::Moved { from: old.clone() },
				});
			}
			// The index's entries move with the copies, whatever the tree holds.
			for (old, entry) in entries.iter().filter(|(path, _)| under(path)) {
				removed.push(old.clone());
				let mut entry = entry.clone();
				let here = made.iter().filter(|(entity, _)| *entity == entry.entity);
				entry.heads.extend(here.map(|(_, id)| *id));
				set.push((moved_to(old), entry));
			}
		}
		// A move is a commit in parts, a part for each file after one with its revision
		// (technical design: one entity per change), saved all or none, as the copy is moved already.
		let count = parts.len() + 1;
		let saved = self.batch_whole(space, |library| {
			let (revision, made) = library.revision_operations(space, tree, None, count, rng)?;
			library.commit(space, made, wall_millis, rng)?;
			for (entity, operations) in parts {
				let operations =
					library.part_operations(space, revision, entity, operations, rng)?;
				library.commit(space, operations, wall_millis, rng)?;
			}
			Ok(revision)
		});
		let revision = match saved {
			Ok(revision) => revision,
			Err(error) => {
				// The copy goes back where the tree has it, unless something came there.
				copy.back();
				return Err(error);
			}
		};
		changes.sort_by(|a, b| a.path.cmp(&b.path));
		changes.dedup();
		index.change(tree, &removed, &set)?;
		Ok(Committed {
			revision: Some(revision),
			parts: count,
			changes,
			..Committed::default()
		})
	}
}

impl Library {
	/// Checks that what is at or under `from` in a tree's copy may move: no copy that NibKeep
	/// wrote there for other reasons, as a checkout, which is recorded by its path, which a
	/// move would leave behind; and no conflict, which is kept by its path too.
	fn check_tree_movable(
		&self,
		(space, tree): (SpaceId, EntityId),
		(root, index): (&Path, &Index),
		from: &str,
	) -> Result<(), NodeError> {
		let under = |path: &str| path == from || path.starts_with(&format!("{from}/"));
		if self
			.left_out(space, tree, root, index)?
			.iter()
			.any(|path| under(path))
		{
			return Err(NodeError::HoldsOtherCopies(from.to_owned()));
		}
		let unsettled: Vec<String> = index
			.conflicts(tree)?
			.into_keys()
			.filter(|path| under(path))
			.collect();
		if !unsettled.is_empty() {
			return Err(NodeError::TreeUnsettled(unsettled));
		}
		Ok(())
	}

	/// The folder `folder` as the file system resolves it, if a tree may start there: a
	/// folder, in no tree's folder on this device and holding none, and holding no Git
	/// repository.
	fn checked_new_root(&self, space: SpaceId, folder: &Path) -> Result<PathBuf, NodeError> {
		let root = fs::canonicalize(folder).map_err(NodeError::file(folder))?;
		let root = super::files::plain(root);
		if !root.is_dir() {
			return Err(NodeError::file(&root)(io::ErrorKind::NotADirectory.into()));
		}
		// Never in the library's own folder, nor in any folder that a system reads as `.git`
		// or `.nib`.
		let in_reserved = root.components().any(|component| match component {
			std::path::Component::Normal(name) => paths::is_reserved(&name.to_string_lossy()),
			_ => false,
		});
		if in_reserved || self.apart().iter().any(|apart| root.starts_with(apart)) {
			return Err(NodeError::NotATreeFolder(root));
		}
		let _ = space;
		for &any in self.spaces.keys() {
			for other in self.roots_here(any)?.values() {
				if root.starts_with(other) || other.starts_with(&root) {
					return Err(NodeError::TreeInTree(root));
				}
			}
		}
		if fs::symlink_metadata(root.join(".git")).is_ok() || walk::is_bare(&root) {
			return Err(NodeError::GitRepositoryHere(root));
		}
		Ok(root)
	}

	/// The folders of the trees of a space on this device, by tree. A root counts only on
	/// the replica that recorded it, so that no replica names another's folders: as this
	/// replica's index lists it, with its folder, while the root and its tree are not deleted;
	/// or else, as after the index was lost, a root on this device whose values this replica
	/// wrote, all of them.
	fn roots_here(&self, space: SpaceId) -> Result<BTreeMap<EntityId, PathBuf>, NodeError> {
		let open = self.space(space)?;
		let state = open.stored.log().state();
		let alive = |entity: EntityId| -> Result<bool, NodeError> {
			Ok(!state.is_deleted(state.canonical(entity)?)?)
		};
		let mut roots = BTreeMap::new();
		let recorded = if self.directory().join(index::INDEX).exists() {
			self.index()?.roots()?
		} else {
			BTreeMap::new()
		};
		for (tree, (root, folder)) in &recorded {
			let in_space = !state.types(*root)?.is_empty();
			if in_space && alive(*root)? && alive(*tree)? {
				roots.insert(state.canonical(*tree)?, folder.clone());
			}
		}
		let this_replica = self.replica.signing.id();
		for root in open
			.stored
			.find(&ON_DEVICE, &Value::Reference(self.info.device))?
		{
			let root = state.canonical(root)?;
			if state.is_deleted(root)? || !state.types(root)?.contains(&TREE_ROOT) {
				continue;
			}
			let mut values = BTreeMap::new();
			let mut own = true;
			for field in [&ROOT_OF, &ON_DEVICE, &PATH] {
				let mut current = state.current(root, field)?;
				current.sort_by_key(|statement| statement.id);
				for statement in &current {
					own &= open.stored.log().author_of(statement.id)? == Some(this_replica);
				}
				let first = current.first().map(|statement| statement.value.clone());
				values.insert(field.clone(), first);
			}
			let (true, Some(Some(Value::Reference(tree))), Some(Some(Value::Text(path)))) =
				(own, values.remove(&ROOT_OF), values.remove(&PATH))
			else {
				continue;
			};
			let tree = state.canonical(tree)?;
			if alive(tree)? {
				roots.entry(tree).or_insert_with(|| PathBuf::from(path));
			}
		}
		Ok(roots)
	}

	/// Whether `folder` is in a tree's folder on this device, of any space.
	pub(crate) fn in_any_tree(&self, folder: &Path) -> Result<bool, NodeError> {
		let Some(folder) = resolved(folder) else {
			return Ok(false);
		};
		for &space in self.spaces.keys() {
			if self
				.roots_here(space)?
				.values()
				.any(|root| folder.starts_with(root))
			{
				return Ok(true);
			}
		}
		Ok(false)
	}

	/// A tree of a space, as the entity it is now; [`NodeError::NotATree`] if it is none.
	pub(super) fn check_tree(&self, space: SpaceId, tree: EntityId) -> Result<EntityId, NodeError> {
		let state = self.space(space)?.stored.log().state();
		let tree = state.canonical(tree)?;
		if state.is_deleted(tree)? || !state.types(tree)?.contains(&TREE) {
			return Err(NodeError::NotATree(tree.to_string()));
		}
		Ok(tree)
	}

	/// The folder of a tree on this device, which must be there: a folder that is gone, as
	/// when it moved, is never taken for one whose files were all deleted.
	fn root_here(&self, space: SpaceId, tree: EntityId) -> Result<PathBuf, NodeError> {
		let tree = self.space(space)?.stored.log().state().canonical(tree)?;
		let root = self
			.roots_here(space)?
			.remove(&tree)
			.ok_or_else(|| NodeError::NoTreeHere(tree.to_string()))?;
		if !fs::symlink_metadata(&root).is_ok_and(|metadata| metadata.is_dir()) {
			return Err(NodeError::TreeFolderGone(root));
		}
		Ok(root)
	}

	/// Whether a value of a field of `entity` is one that a tree records of its files, which
	/// merges as the tree's merge says, rather than as other values do.
	pub(crate) fn is_tree_file_value<S: nibkeep_model::storage::Statements>(
		state: &nibkeep_model::State<S>,
		entity: EntityId,
		field: &FieldName,
	) -> Result<bool, NodeError>
	where
		NodeError: From<S::Error>,
	{
		Ok(TREE_FILE_FIELDS.contains(field) && Library::is_tree_file(state, entity)?)
	}

	/// Whether `entity` is a file or a link of a tree, deleted or not.
	pub(crate) fn is_tree_file<S: nibkeep_model::storage::Statements>(
		state: &nibkeep_model::State<S>,
		entity: EntityId,
	) -> Result<bool, NodeError>
	where
		NodeError: From<S::Error>,
	{
		let types = state.types(entity)?;
		let kind = [FILE, SECRET_FILE, SYMBOLIC_LINK]
			.iter()
			.any(|kind| types.contains(kind));
		Ok(kind && !state.current(entity, &IN_TREE)?.is_empty())
	}

	/// What clashes of the files and links of a space's trees, as each tree's own status tells
	/// it: of `candidates`, files whose values may clash, and of every file that shares a path
	/// of its tree with another, which the paths and trees of all files, read at once, tell.
	/// Each tree is read once, for those of its files, with the merges that this replica's
	/// copy of it holds taken from its index rather than made again. Each clash is the file,
	/// the field whose values clash, of its content or target, or else of its path, the first
	/// of their statements, and whether a deletion clashes with them. Files at one path that
	/// clash are told once, by the path's own file, and a file in several trees once.
	pub(crate) fn tree_clashes(
		&self,
		space: SpaceId,
		candidates: &[EntityId],
	) -> Result<Vec<(EntityId, FieldName, StatementId, bool)>, NodeError> {
		// Without the index, as where it cannot be opened now, merges are made again.
		let index = self.index_if_any().ok().flatten();
		let open = self.space(space)?;
		open.stored.reading(|stored| {
			let state = stored.log().state();
			let storage = state.storage();
			let mut canonical: BTreeMap<EntityId, EntityId> = BTreeMap::new();
			let mut canonical_tree = |tree: EntityId| -> Result<EntityId, NodeError> {
				if let Some(&known) = canonical.get(&tree) {
					return Ok(known);
				}
				let found = state.canonical(tree)?;
				canonical.insert(tree, found);
				Ok(found)
			};
			let mut by_tree: BTreeMap<EntityId, BTreeSet<EntityId>> = BTreeMap::new();
			for &entity in candidates {
				for statement in state.current(entity, &IN_TREE)? {
					if let Some(tree) = statement.value.as_reference() {
						by_tree
							.entry(canonical_tree(tree)?)
							.or_default()
							.insert(entity);
					}
				}
			}
			// Files deleted for good keep their paths, and clash with none.
			let deleted: BTreeSet<EntityId> = storage
				.current_in_field(&fields::DELETED)?
				.into_iter()
				.filter(|recorded| recorded.statement.value == Value::Boolean(true))
				.map(|recorded| recorded.statement.entity)
				.collect();
			let mut trees_of: BTreeMap<EntityId, Vec<EntityId>> = BTreeMap::new();
			for recorded in storage.current_in_field(&IN_TREE)? {
				let entity = recorded.statement.entity;
				if let Some(tree) = recorded.statement.value.as_reference()
					&& !deleted.contains(&entity)
				{
					trees_of
						.entry(entity)
						.or_default()
						.push(canonical_tree(tree)?);
				}
			}
			let mut at_path: BTreeMap<(EntityId, String), BTreeSet<EntityId>> = BTreeMap::new();
			for recorded in storage.current_in_field(&TREE_PATH)? {
				let Value::Text(path) = &recorded.statement.value else {
					continue;
				};
				let entity = recorded.statement.entity;
				for &tree in trees_of.get(&entity).into_iter().flatten() {
					at_path
						.entry((tree, path.clone()))
						.or_default()
						.insert(entity);
				}
			}
			for ((tree, _), there) in at_path {
				if there.len() > 1 {
					by_tree.entry(tree).or_default().extend(there);
				}
			}
			let mut told = BTreeSet::new();
			let mut clashes = Vec::new();
			for (tree, entities) in by_tree {
				let entries = match &index {
					Some(index) => index.entries(tree)?,
					None => BTreeMap::new(),
				};
				let mut reading = self.reading_trees(space)?;
				reading.known = entries
					.values()
					.filter(|entry| !entry.parts.is_empty())
					.map(|entry| (entry.entity, entry))
					.collect();
				let entities: Vec<EntityId> = entities.into_iter().collect();
				let read = read_tree_state(state, tree, &entities, &reading)?;
				for entity in entities {
					if told.contains(&entity) {
						continue;
					}
					if let Some((field, first, removal)) = clash_of(state, &read, entity)? {
						told.insert(entity);
						clashes.push((entity, field, first, removal));
					}
				}
			}
			Ok(clashes)
		})
	}

	/// The index of this replica's copies of trees.
	fn index(&self) -> Result<Index, NodeError> {
		Index::open(self.directory(), &self.derived_key(INDEX_CONTEXT))
	}

	/// The index of this replica's copies of trees, if it has one, as a replica that holds
	/// no copy, such as an AI agent's, has not.
	fn index_if_any(&self) -> Result<Option<Index>, NodeError> {
		if fs::symlink_metadata(self.directory().join(index::INDEX)).is_err() {
			return Ok(None);
		}
		self.index().map(Some)
	}

	/// The name of the device whose replica made a statement, as the personal space names
	/// it, if it says.
	fn device_name_of(
		&self,
		space: SpaceId,
		statement: nibkeep_base::StatementId,
	) -> Option<String> {
		let named = || -> Result<Option<String>, NodeError> {
			let Some(key) = self.space(space)?.stored.log().author_of(statement)? else {
				return Ok(None);
			};
			// The personal space records the device of every replica of the user's, each
			// space its own record of the replica, under an ID derived for that space.
			let personal = self.personal_space();
			let replica = nibkeep_governance::replica_record(personal, key);
			let roster = self.space(personal)?.stored.log().state();
			let device = roster
				.current(replica, &nibkeep_governance::ON_DEVICE)?
				.into_iter()
				.find_map(|statement| statement.value.as_reference());
			match device {
				Some(device) => self.name(personal, device),
				None => Ok(None),
			}
		};
		named().ok().flatten()
	}

	/// Takes the lock of this replica's trees if no other program holds it, until what it
	/// returns is dropped; `None` if another holds it.
	fn try_lock_trees(&self) -> Result<Option<File>, NodeError> {
		let path = self.directory().join(LOCK);
		let file = File::options()
			.create(true)
			.truncate(false)
			.write(true)
			.open(&path)
			.map_err(NodeError::file(&path))?;
		match file.try_lock() {
			Ok(()) => Ok(Some(file)),
			Err(std::fs::TryLockError::WouldBlock) => Ok(None),
			Err(std::fs::TryLockError::Error(error)) => Err(NodeError::file(&path)(error)),
		}
	}

	/// Takes the lock of commits to this replica's trees, until what it returns is dropped.
	fn lock_trees(&self) -> Result<File, NodeError> {
		let path = self.directory().join(LOCK);
		let file = File::options()
			.create(true)
			.truncate(false)
			.write(true)
			.open(&path)
			.map_err(NodeError::file(&path))?;
		file.lock().map_err(NodeError::file(&path))?;
		Ok(file)
	}

	/// The files and links of a tree, as the library has them: branches of a file merged, and
	/// where they clash, the one in the statement with the smallest ID, the path listed among
	/// the competing. A path that no tree may hold, as a faulty or hostile replica could
	/// record, is left out, so that nothing is ever written there.
	fn tree_state(&self, space: SpaceId, tree: EntityId) -> Result<TreeState, NodeError> {
		let entries = match self.index_if_any()? {
			Some(index) => index.entries(tree)?,
			None => BTreeMap::new(),
		};
		self.tree_state_with(space, tree, (&entries, false))
	}

	/// The files and links of a tree, as [`Library::tree_state`] reads them, but for the texts
	/// of the merges that this replica's copy holds, as its index says, which are not made
	/// again: what a status and a commit need.
	fn tree_state_known(
		&self,
		space: SpaceId,
		tree: EntityId,
		index: &Index,
	) -> Result<TreeState, NodeError> {
		self.tree_state_with(space, tree, (&index.entries(tree)?, true))
	}

	fn tree_state_with(
		&self,
		space: SpaceId,
		tree: EntityId,
		(entries, known): (&BTreeMap<String, Entry>, bool),
	) -> Result<TreeState, NodeError> {
		let open = self.space(space)?;
		let mut read = open.stored.reading(|stored| {
			let state = stored.log().state();
			let entities = tree_entities(state, tree)?;
			let mut reading = self.reading_trees(space)?;
			if known {
				reading.known = entries
					.values()
					.filter(|entry| !entry.parts.is_empty())
					.map(|entry| (entry.entity, entry))
					.collect();
			}
			read_tree_state(state, tree, &entities, &reading)
		})?;
		if !read.sealed.is_empty() {
			read.fill_sealed(entries);
		}
		Ok(read)
	}

	/// What reading a state of a tree of a space needs beside the state.
	fn reading_trees(&self, space: SpaceId) -> Result<Reading<'_>, NodeError> {
		let log = self.space(space)?.stored.log();
		Ok(Reading {
			library: self,
			space,
			log,
			changes: Changes::of(log),
			known: BTreeMap::new(),
		})
	}

	/// Records in the index which of the entries set are of secret files, with the sealed
	/// hashes of their content's secret blob keys, which the secrets tell while they are
	/// unlocked: what tells a purge of them while they are locked.
	fn note_secrets(
		&self,
		space: SpaceId,
		(tree, index): (EntityId, &Index),
		state: &TreeState,
		set: &[(String, Entry)],
	) -> Result<(), NodeError> {
		let versions = set
			.iter()
			.filter(|(_, entry)| state.is_secret(entry.entity))
			.flat_map(|(_, entry)| {
				let own = match entry.version {
					Version::File { content, .. } => Some(content),
					Version::Link { .. } => None,
				};
				// What a merge merges too, which tells a purge of it.
				own.into_iter()
					.chain(entry.parts.iter().copied())
					.map(|content| (entry.entity, content))
			});
		self.note_secret_versions(space, (tree, index), versions)
	}

	/// Records in the index versions of secret files, as [`Library::note_secrets`] does.
	fn note_secret_versions(
		&self,
		space: SpaceId,
		(tree, index): (EntityId, &Index),
		versions: impl IntoIterator<Item = (EntityId, Hash)>,
	) -> Result<(), NodeError> {
		let log = self.space(space)?.stored.log();
		for (entity, content) in versions {
			let sealed: BTreeSet<Hash> = log
				.blob_keys(&content)
				.filter(|(sealed, _)| log.is_secret_blob(sealed))
				.map(|(sealed, _)| *sealed)
				.collect();
			index.note_secret(tree, (entity, content), &sealed)?;
		}
		Ok(())
	}

	/// The paths that NibKeep wrote into a tree's folder for other reasons, which commits
	/// leave out: the copies of checkouts on this device, and those the index marks.
	fn left_out(
		&self,
		space: SpaceId,
		tree: EntityId,
		root: &Path,
		index: &Index,
	) -> Result<BTreeSet<String>, NodeError> {
		let mut left_out: BTreeSet<String> = index.marked(tree)?.into_keys().collect();
		for checkout in self.checkouts(space)? {
			if let Ok(relative) = checkout.path.strip_prefix(root)
				&& let Ok(path) = paths::tree_path_of(relative)
			{
				left_out.insert(path);
			}
		}
		Ok(left_out)
	}

	/// The folders that a tree never takes in: the library's own, whatever its name.
	fn apart(&self) -> Vec<PathBuf> {
		self.library_directory()
			.and_then(|directory| fs::canonicalize(directory).ok())
			.map(super::files::plain)
			.into_iter()
			.collect()
	}

	/// Whether content that the index holds of a file was purged. Of an ordinary file:
	/// no key of an ordinary blob opens it any more, and no value of the file, current or
	/// past, holds it. Of a secret file: a purge destroyed every secret blob key whose sealed
	/// hash its copy was written or committed with, which this replica tells with its secrets
	/// locked too; one whose sealed hashes it does not know, it cannot tell, and keeps.
	fn is_purged(
		&self,
		space: SpaceId,
		(entity, content): (EntityId, Hash),
		secret_versions: &SecretVersions,
	) -> Result<bool, NodeError> {
		let log = self.space(space)?.stored.log();
		if let Some(sealed) = secret_versions.get(&(entity, content)) {
			if sealed.is_empty() {
				return Ok(false);
			}
			for sealed in sealed {
				if !nibkeep_log::History::is_blob_purged(log.history(), sealed)? {
					return Ok(false);
				}
			}
			return Ok(true);
		}
		let state = log.state();
		if secret_file_of(state, entity)? != Secrecy::Ordinary {
			return Ok(false);
		}
		if log
			.blob_keys(&content)
			.any(|(sealed, _)| !log.is_secret_blob(sealed))
		{
			return Ok(false);
		}
		for entity in state.merged(state.canonical(entity)?)? {
			for id in state.storage().of_field(entity, &CONTENT)? {
				if state
					.statement(id)?
					.is_some_and(|statement| statement.value.as_content() == Some(content))
				{
					return Ok(false);
				}
			}
		}
		Ok(true)
	}

	/// How many blobs of a space were purged, for telling whether a purge came since its
	/// trees' copies were last settled.
	fn purges_of(&self, space: SpaceId) -> Result<usize, NodeError> {
		let log = self.space(space)?.stored.log();
		Ok(nibkeep_log::History::purged_blobs(log.history())?.len())
	}

	/// The contents that this replica learned were purged, having learned first, if a purge
	/// came since it last did, which of the contents of its trees' copies a purge took away.
	/// Purges name what they destroy by sealed hashes, so content is learned from the copies
	/// that held it, and from the purges made here.
	fn learn_purges(&self, space: SpaceId, index: &Index) -> Result<Purged, NodeError> {
		let purges = self.purges_of(space)?;
		let roots = self.roots_here(space)?;
		let mut secret_versions = SecretVersions::new();
		for tree in roots.keys() {
			secret_versions.extend(index.secret_versions(*tree)?);
		}
		if index.settled(space)? != Some(purges) {
			let mut learned = BTreeSet::new();
			let mut learned_secrets = BTreeSet::new();
			let mut learn = |entity: EntityId, content: Hash, also: Option<Hash>| {
				if !self.is_purged(space, (entity, content), &secret_versions)? {
					return Ok::<_, NodeError>(());
				}
				if secret_versions.contains_key(&(entity, content)) {
					learned_secrets.extend([Some(content), also].into_iter().flatten());
				} else {
					learned.extend([Some(content), also].into_iter().flatten());
				}
				Ok(())
			};
			for tree in roots.keys() {
				for entry in index.entries(*tree)?.values() {
					let Version::File { content, .. } = entry.version else {
						continue;
					};
					if entry.parts.is_empty() {
						learn(entry.entity, content, None)?;
					}
					// A merge goes with any of what it merges.
					for part in &entry.parts {
						learn(entry.entity, *part, Some(content))?;
					}
				}
				for conflict in index.conflicts(*tree)?.values() {
					for source in &conflict.sources {
						learn(conflict.entity, *source, None)?;
					}
				}
			}
			index.add_purged(&learned)?;
			index.add_purged_secrets(&learned_secrets)?;
			index.set_settled(space, purges)?;
		}
		Ok(Purged {
			ordinary: index.purged()?,
			secret: index.purged_secrets()?,
			secret_versions,
		})
	}

	/// Records contents that a purge made here took away, of ordinary fields or of secret
	/// ones, so that no commit seals them again as such, wherever a copy of them is.
	pub(crate) fn note_purged(
		&self,
		space: SpaceId,
		(contents, secret): (&BTreeSet<Hash>, bool),
	) -> Result<(), NodeError> {
		if contents.is_empty() || self.roots_here(space)?.is_empty() {
			return Ok(());
		}
		let _locked = self.lock_trees()?;
		let index = self.index()?;
		if secret {
			index.add_purged_secrets(contents)
		} else {
			index.add_purged(contents)
		}
	}

	/// The copies of trees' files on this device whose version, as the index says, is one
	/// of `contents`, of secret files if `secret` says so and else of ordinary ones, and which
	/// are there, each with whether it was edited since, as its hash tells: what a purge of
	/// the content deletes, and what it keeps. A purge of one kind leaves the other.
	pub(crate) fn tree_copies_holding(
		&self,
		space: SpaceId,
		contents: &BTreeSet<Hash>,
		secret: bool,
	) -> Result<Vec<(PathBuf, bool)>, NodeError> {
		let roots = self.roots_here(space)?;
		let mut holding = Vec::new();
		if roots.is_empty() || contents.is_empty() {
			return Ok(holding);
		}
		let index = self.index()?;
		for (tree, root) in roots {
			let secret_versions = index.secret_versions(tree)?;
			for (path, entry) in index.entries(tree)? {
				let Version::File { content, .. } = entry.version else {
					continue;
				};
				let holds = contents.contains(&content)
					|| entry.parts.iter().any(|part| contents.contains(part));
				if !holds || secret_versions.contains_key(&(entry.entity, content)) != secret {
					continue;
				}
				let Located::Here(on_disk) = located(&root, &path, &self.apart()) else {
					continue;
				};
				if let Ok(at) = walk::look(&on_disk)
					&& at.kind == walk::FoundKind::File
				{
					let edited = walk::hash_found(&at).map_or(true, |found| found != content);
					holding.push((on_disk, edited));
				}
			}
		}
		holding.sort();
		Ok(holding)
	}

	/// Settles the copies of a space's trees on this device after purges, made here or
	/// received, as [`settle_tree`] does each tree: only when a purge came since
	/// they were last settled, so that a sync that brings none costs nothing here, and only
	/// when no other program works on them, as a later status or commit settles them too.
	/// Returns the copies it deleted.
	pub(crate) fn settle_trees_in(&self, space: SpaceId) -> Result<Vec<PathBuf>, NodeError> {
		let roots = self.roots_here(space)?;
		if roots.is_empty() {
			return Ok(Vec::new());
		}
		let mut index = self.index()?;
		if index.settled(space)? == Some(self.purges_of(space)?) {
			return Ok(Vec::new());
		}
		let Some(_locked) = self.try_lock_trees()? else {
			return Ok(Vec::new());
		};
		let purged = self.learn_purges(space, &index)?;
		let apart = self.apart();
		let mut deleted = Vec::new();
		for (tree, root) in roots {
			if fs::symlink_metadata(&root).is_ok_and(|metadata| metadata.is_dir()) {
				let state = self.tree_state(space, tree)?;
				let settling = (&purged, &state);
				let place = (tree, root.as_path(), apart.as_slice());
				deleted.extend(settle_tree(place, &mut index, settling)?);
			}
		}
		Ok(deleted)
	}

	/// The commits to a tree that were cut short: those with fewer parts here than their
	/// revisions say, after which the replica that made them made no other commit to the
	/// tree, which would have taken in the rest.
	fn cut_short(&self, space: SpaceId, tree: EntityId) -> Result<Vec<CutShort>, NodeError> {
		let open = self.space(space)?;
		let state = open.stored.log().state();
		// Each commit, by its revision: who made it, when, and how many parts it has.
		let mut commits = Vec::new();
		for revision in open.stored.find(&IN_TREE, &Value::Reference(tree))? {
			if !state.types(revision)?.contains(&REVISION) {
				continue;
			}
			let first = |field: &FieldName| -> Result<Option<Statement>, NodeError> {
				Ok(state
					.current(revision, field)?
					.into_iter()
					.min_by_key(|statement| statement.id)
					.map(std::borrow::Cow::into_owned))
			};
			let Some(in_tree) = first(&IN_TREE)? else {
				continue;
			};
			let parts = match first(&PARTS)?.map(|statement| statement.value) {
				Some(Value::Integer(parts)) => u64::try_from(parts).ok(),
				_ => None,
			};
			// By the full time of the change, which orders changes made in one millisecond
			// too.
			let made_at = state.recorded(in_tree.id)?;
			let made_by = open.stored.log().author_of(in_tree.id)?;
			commits.push((revision, made_by, made_at, parts));
		}
		// When each replica made its last commit: only a later commit of the same replica
		// takes in the rest, as another device's knows nothing of it.
		let mut last: Vec<(nibkeep_crypto::KeyId, Option<nibkeep_time::Timestamp>)> = Vec::new();
		for (_, made_by, made_at, _) in &commits {
			let Some(made_by) = made_by else {
				continue;
			};
			match last.iter_mut().find(|(by, _)| by == made_by) {
				Some((_, at)) => *at = (*at).max(*made_at),
				None => last.push((*made_by, *made_at)),
			}
		}
		let mut cut = Vec::new();
		for (revision, made_by, made_at, parts) in commits {
			let Some(parts) = parts else {
				continue;
			};
			let later = made_by
				.is_some_and(|made_by| last.iter().any(|(by, at)| *by == made_by && *at > made_at));
			if later {
				continue;
			}
			let here = history::parts_here(state, revision)?.len() + 1;
			let made = u64::try_from(here).unwrap_or(u64::MAX);
			if made < parts {
				cut.push(CutShort {
					revision,
					parts,
					made,
				});
			}
		}
		Ok(cut)
	}
}

/// Settles the copy of a tree after purges: deletes the copies whose version holds
/// content in `purged`, where they are as they were written or committed, as their
/// hashes tell, and takes that content out of the index, so that it no longer says what
/// a purged file was; the content stays in the index's list of what was purged, so that
/// no commit seals it again. An edited copy stays. A copy that cannot be reached, read or
/// deleted keeps its entry, and is settled later. The caller holds the lock of the
/// trees. Returns the copies deleted.
fn settle_tree(
	(tree, root, apart): (EntityId, &Path, &[PathBuf]),
	index: &mut Index,
	(purged, state): (&Purged, &TreeState),
) -> Result<Vec<PathBuf>, NodeError> {
	let mut deleted = Vec::new();
	let mut removed = Vec::new();
	if purged.is_empty() {
		return Ok(deleted);
	}
	let entries = index.entries(tree)?;
	// The copies to settle: those whose entries hold purged content, of their kind, and
	// those at the tree's paths whose content is gone, which have none, as when their
	// entries went while their drive was away; these are deleted only if they hold purged
	// content of their file's kind.
	let mut holding: Vec<(String, Option<Hash>, bool)> = entries
		.iter()
		.filter_map(|(path, entry)| match entry.version {
			Version::File { content, .. } if purged.holds(entry) => {
				Some((path.clone(), Some(content), purged.is_secret(entry)))
			}
			_ => None,
		})
		.collect();
	holding.extend(
		state
			.by_path
			.iter()
			.filter(|(path, current)| current.version.is_none() && !entries.contains_key(*path))
			.map(|(path, current)| (path.clone(), None, state.is_secret(current.entity))),
	);
	for (path, content, secret) in holding {
		let on_disk = match located(root, &path, apart) {
			Located::Here(on_disk) => on_disk,
			Located::Absent => {
				removed.push(path);
				continue;
			}
			Located::Unknown(_) => continue,
		};
		let Ok(at) = walk::look(&on_disk) else {
			continue;
		};
		if at.kind != walk::FoundKind::File {
			// Not the purged content: a link, the person's own.
			removed.push(path);
			continue;
		}
		match walk::hash_found(&at) {
			Ok(found)
				if content.map_or(purged.contains(&found, secret), |content| found == content) =>
			{
				// Deleted only if it is still the file that was read, as a save made
				// meanwhile puts another in its place.
				let unchanged = walk::look(&on_disk).is_ok_and(|now| {
					now.identity == at.identity
						&& now.size == at.size
						&& now.modified == at.modified
				});
				if unchanged && fs::remove_file(&on_disk).is_ok() {
					super::checkouts::sync_folder_of(&on_disk);
					deleted.push(on_disk);
					removed.push(path);
				}
			}
			Ok(_) => removed.push(path),
			Err(_) => {}
		}
	}
	index.change(tree, &removed, &[])?;
	// The stages made of purged content go, and their paths stay unsettled.
	for (path, mut conflict) in index.conflicts(tree)? {
		let purged = conflict
			.sources
			.iter()
			.any(|source| purged.contains(source, conflict.secret));
		if purged && !conflict.emptied {
			conflict.emptied = true;
			(conflict.base, conflict.ours, conflict.theirs) = (None, None, None);
			index.keep_conflict(tree, &path, &conflict)?;
		}
	}
	Ok(deleted)
}

/// A copy that `nib mv` moved on the disk, until the tree records it.
struct MovedCopy {
	source: PathBuf,
	target: PathBuf,
	/// Whether the move only spells its name in other case.
	respelled: bool,
}

impl MovedCopy {
	/// Moves the copy at `source`, the path `from` of the tree at `root`, to the path `to`,
	/// and saves the folders' entries: where nothing is, not even what another program puts
	/// there meanwhile, unless `to` spells `from` in other case, and through no link.
	fn moved(
		root: &Path,
		source: PathBuf,
		(from, to): (&str, &str),
		apart: &[PathBuf],
	) -> Result<Self, NodeError> {
		let taken = || NodeError::PlaceTaken(root.join(to));
		let unsafe_path = || NodeError::UnsafePath(to.to_owned());
		if let Some(target) = respelled(root, (from, to), apart) {
			fs::rename(&source, &target).map_err(NodeError::file(&source))?;
			// Linux renames nothing where its file system finds one file by both names.
			if !matches!(located(root, to, apart), Located::Here(_)) {
				return Err(taken());
			}
			save_move(&source, &target);
			return Ok(Self {
				source,
				target,
				respelled: true,
			});
		}
		let target = place_for_new(root, to, apart).map_err(|why| match why {
			Blocked::Taken => taken(),
			Blocked::Unsafe => unsafe_path(),
		})?;
		if let Some(parent) = target.parent() {
			write::make_folders(parent).map_err(NodeError::file(parent))?;
			// What made the folders may have raced a link into them.
			if place_for_new(root, to, apart).as_ref() != Ok(&target) {
				return Err(unsafe_path());
			}
		}
		rename_new(&source, &target).map_err(|error| match error.kind() {
			io::ErrorKind::AlreadyExists => taken(),
			_ => NodeError::file(&source)(error),
		})?;
		let copy = Self {
			source,
			target,
			respelled: false,
		};
		// A link that came in place of a folder on its way took it elsewhere.
		if !goes_through_folders(root, &copy.target) {
			copy.back();
			return Err(unsafe_path());
		}
		save_move(&copy.source, &copy.target);
		Ok(copy)
	}

	/// Moves the copy back where it was, unless something came there.
	fn back(&self) {
		let _ = if self.respelled {
			fs::rename(&self.target, &self.source)
		} else {
			rename_new(&self.target, &self.source)
		};
	}
}

/// Saves the entries of the folders that a move took a copy from and put it into, before
/// what records the move, which a power cut must not keep without them.
fn save_move(source: &Path, target: &Path) {
	super::checkouts::sync_folder_of(source);
	super::checkouts::sync_folder_of(target);
}

impl Library {
	/// Puts the index in line with what an update, a revert or a commit did to the copy of a
	/// tree before something cut it short, as a crash, which it had not recorded yet, so that
	/// nothing it did looks like a change made here: the copies that moves left aside go
	/// back to their paths, where those are free; a copy that holds the version of a secret
	/// file that an update noted it was about to write is recorded as written, which with
	/// the secrets locked nothing else tells; a file whose version or path this replica's own
	/// commit set last, which the index has otherwise, takes the tree's, and its copy is read
	/// again; and an entry whose copy is gone from its path, of a file or link that the tree
	/// has at another path, where the copy holds the entry's version and the index has
	/// nothing, goes there, as the move it was. Otherwise a copy could look deleted at one
	/// path and new at the other, which a commit would record as another file, or edited
	/// from a version older than the tree's, which a commit would refuse. The caller holds
	/// the lock of the trees.
	fn follow_cut_short(
		&self,
		space: SpaceId,
		(tree, root, apart): (EntityId, &Path, &[PathBuf]),
		index: &mut Index,
		state: &TreeState,
	) -> Result<(), NodeError> {
		let entries = index.entries(tree)?;
		write::bring_back_aside(write::Place { root, apart }, entries.keys());
		// Before anything is read: a copy changed after this is read again.
		let read_at = walk::nanos(std::time::SystemTime::now()).unwrap_or(0);
		let listings = Listings::apart(apart);
		let at = |path: &str| located_in(&listings, root, path);
		let gone = |path: &str| at(path) == Located::Absent;
		// What a copy that holds the tree's version builds on; of another version, not known.
		let seen = |entity: EntityId, version: &Version| {
			if state.has_version(entity, version) && !state.clashes(entity) {
				state.all_heads(entity)
			} else {
				BTreeSet::new()
			}
		};
		let holding = |path: &str, (entity, version): (EntityId, &Version)| {
			let Located::Here(on_disk) = at(path) else {
				return None;
			};
			let found = walk::look(&on_disk).ok()?;
			let holds = write::copy_version(&found)?;
			write::same_version(&found, &holds, version).then(|| Entry {
				entity,
				version: version.clone(),
				size: found.size,
				modified: found.modified,
				read_at,
				heads: seen(entity, version),
				parts: state.parts_of(entity),
			})
		};
		let mut removed: Vec<String> = Vec::new();
		let mut set: BTreeMap<String, Entry> = BTreeMap::new();
		let writing = index.writing(tree)?;
		for (path, entity, version) in &writing {
			let recorded = entries
				.get(path)
				.is_some_and(|entry| entry.entity == *entity && entry.version == *version);
			if recorded {
				continue;
			}
			let Some(written) = holding(path, (*entity, version)) else {
				continue;
			};
			// The entry at a path that the file moved from, whose copy went.
			removed.extend(
				entries
					.iter()
					.filter(|(from, entry)| entry.entity == *entity && *from != path && gone(from))
					.map(|(from, _)| from.clone()),
			);
			set.insert(path.clone(), written);
		}
		// What a commit of this replica's made of a copy that changed since its entry: only
		// such a copy can hold what the commit recorded.
		let changed = |path: &str, entry: Option<&Entry>| match (at(path), entry) {
			(Located::Here(on_disk), Some(entry)) => {
				walk::look(&on_disk).is_ok_and(|found| !entry.untouched(found.size, found.modified))
			}
			(Located::Here(_), None) => index.knows(tree).unwrap_or(false),
			(Located::Absent, Some(_)) => true,
			_ => false,
		};
		for (path, entity, version) in self.committed_here(space, &entries, state, &changed)? {
			let from = entries
				.iter()
				.find(|(_, entry)| entry.entity == entity)
				.map(|(from, _)| from.clone());
			let moved = from.as_ref().filter(|from| **from != path);
			if set.contains_key(&path)
				|| moved.is_some_and(|from| !gone(from) || entries.contains_key(&path))
			{
				continue;
			}
			removed.extend(moved.cloned());
			// Read again, as what the copy holds now the index cannot tell.
			let entry = Entry {
				entity,
				heads: seen(entity, &version),
				parts: state.parts_of(entity),
				version,
				size: 0,
				modified: None,
				read_at,
			};
			set.insert(path, entry);
		}
		moved_alone(state, &entries, (&holding, &gone), (&mut removed, &mut set));
		let set: Vec<(String, Entry)> = set.into_iter().collect();
		index.change(tree, &removed, &set)?;
		// Which of them are secret files, as the update or the commit would have noted.
		self.note_secrets(space, (tree, index), state, &set)?;
		if !writing.is_empty() {
			index.forget_writing(tree)?;
		}
		Ok(())
	}

	/// The files and links of a tree whose version or path the index has otherwise than the
	/// tree, or not at all, where the copy `changed` since its entry, of which a part of this
	/// replica's own commit set the version and path last, rather than any other change: each
	/// with its path and version in the tree. Files whose versions or paths compete are left
	/// out.
	fn committed_here(
		&self,
		space: SpaceId,
		entries: &BTreeMap<String, Entry>,
		state: &TreeState,
		changed: &dyn Fn(&str, Option<&Entry>) -> bool,
	) -> Result<Vec<(String, EntityId, Version)>, NodeError> {
		let indexed: BTreeMap<EntityId, (&String, &Entry)> = entries
			.iter()
			.map(|(path, entry)| (entry.entity, (path, entry)))
			.collect();
		let differing: Vec<(String, EntityId, Version)> = state
			.by_entity
			.iter()
			.filter(|(entity, path)| {
				!state.competing.contains(*path) && !state.branched.contains_key(*entity)
			})
			.filter_map(|(entity, path)| {
				let version = state.own.get(entity).cloned().flatten()?;
				let differs = match indexed.get(entity) {
					Some((at, entry)) => {
						(*at != path || entry.version != version) && changed(at, Some(entry))
					}
					None => changed(path, None),
				};
				differs.then(|| (path.clone(), *entity, version))
			})
			.collect();
		if differing.is_empty() {
			return Ok(differing);
		}
		let open = self.space(space)?;
		let log = open.stored.log();
		let state_now = log.state();
		let me = self.replica.signing.id();
		let change_of = |id| -> Result<Option<Hash>, NodeError> {
			Ok(state_now
				.storage()
				.get(id)?
				.and_then(|recorded| recorded.change))
		};
		let fields = [
			&TREE_PATH,
			&CONTENT,
			&SECRET_CONTENT,
			&LINK_TARGET,
			&EXECUTABLE,
		];
		let mut own = Vec::new();
		for (path, entity, version) in differing {
			// The newest of what makes its path and version, which a part of a commit made
			// with the commit's revision: not another change of this replica's.
			let mut last = None;
			for field in fields {
				for statement in state_now.current(entity, field)? {
					let at = state_now.recorded(statement.id)?;
					if last.as_ref().is_none_or(|(when, _)| at > *when) {
						last = Some((at, statement.id));
					}
				}
			}
			let Some((_, newest)) = last else {
				continue;
			};
			let change = change_of(newest)?;
			let mut in_commit = false;
			for part in state_now.current(entity, &COMMITTED_IN)? {
				in_commit |= change.is_some() && change_of(part.id)? == change;
			}
			if in_commit && log.author_of(newest)? == Some(me) {
				own.push((path, entity, version));
			}
		}
		Ok(own)
	}
}

/// Takes in the entries whose copies are gone from their paths, of files or links that the
/// tree has at other paths, where the copy at that path holds the entry's version and nothing
/// else took it in: the move it was, which a crash cut short.
#[allow(
	clippy::type_complexity,
	reason = "what follow_cut_short tells, passed along"
)]
fn moved_alone(
	state: &TreeState,
	entries: &BTreeMap<String, Entry>,
	(holding, gone): (
		&dyn Fn(&str, (EntityId, &Version)) -> Option<Entry>,
		&dyn Fn(&str) -> bool,
	),
	(removed, set): (&mut Vec<String>, &mut BTreeMap<String, Entry>),
) {
	for (path, entry) in entries {
		let Some(now_at) = state.by_entity.get(&entry.entity) else {
			continue;
		};
		if now_at == path
			|| entries.contains_key(now_at)
			|| set.contains_key(now_at)
			|| removed.contains(path)
			|| !gone(path)
		{
			continue;
		}
		let Some(mut moved) = holding(now_at, (entry.entity, &entry.version)) else {
			continue;
		};
		if moved.heads.is_empty() {
			// It moved alone: it still builds on the version it was written at.
			moved.heads.clone_from(&entry.heads);
			moved.parts.clone_from(&entry.parts);
			let paths = state.heads.get(&entry.entity).map(|heads| &heads.path);
			moved.heads.extend(paths.into_iter().flatten());
		}
		removed.push(path.clone());
		set.insert(now_at.clone(), moved);
	}
}

/// What this replica learned was purged of the contents of its trees' copies: of ordinary
/// files and of secret files apart, as a purge of one kind leaves the same content in the
/// other ([technical design: secret files]).
///
/// [technical design: secret files]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#95-secret-files
#[derive(Debug, Default)]
struct Purged {
	ordinary: BTreeSet<Hash>,
	secret: BTreeSet<Hash>,
	/// The versions of secret files that this replica's copies were written or committed at,
	/// which tell an entry of a secret file from one of an ordinary file.
	secret_versions: SecretVersions,
}

impl Purged {
	/// Whether nothing was purged.
	fn is_empty(&self) -> bool {
		self.ordinary.is_empty() && self.secret.is_empty()
	}

	/// Whether content was purged from fields of the kind given, secret or ordinary.
	fn contains(&self, content: &Hash, secret: bool) -> bool {
		if secret {
			self.secret.contains(content)
		} else {
			self.ordinary.contains(content)
		}
	}

	/// Whether an entry of the index is of a secret file's version.
	fn is_secret(&self, entry: &Entry) -> bool {
		matches!(entry.version, Version::File { content, .. }
			if self.secret_versions.contains_key(&(entry.entity, content)))
	}

	/// Whether the version that an entry of the index holds was purged.
	fn holds(&self, entry: &Entry) -> bool {
		match entry.version {
			Version::File { content, .. } => self.contains(&content, self.is_secret(entry)),
			Version::Link { .. } => false,
		}
	}
}

/// The path and version of an entity in a state, if the state holds it at a path; of a file
/// that competes for its path with another, the version is the path's.
fn version_of(state: &TreeState, entity: EntityId) -> Option<(String, Option<Version>)> {
	let path = state.by_entity.get(&entity)?;
	Some((path.clone(), state.own.get(&entity).cloned().flatten()))
}

/// The entities that are in a tree, deleted ones too, as the state the space has now
/// says: every state of the tree is read for them, as an entity never leaves its tree.
fn tree_entities<S: nibkeep_model::storage::Statements>(
	state: &nibkeep_model::State<S>,
	tree: EntityId,
) -> Result<Vec<EntityId>, NodeError>
where
	NodeError: From<S::Error>,
{
	let tree = state.canonical(tree)?;
	let mut entities = BTreeSet::new();
	// The value index leaves deleted entities out, so the statements that refer to the tree
	// are read instead, current or past.
	for id in state.storage().referring_to(tree)? {
		if let Some(recorded) = state.storage().get(id)?
			&& recorded.statement.field == IN_TREE
		{
			entities.insert(state.canonical(recorded.statement.entity)?);
		}
	}
	Ok(entities.into_iter().collect())
}

/// What the log tells of its changes, for telling a deletion that saw a version from one that
/// did not: the changes that each change builds on, found once for each, and whether a purge
/// took a change away.
pub(super) struct Changes<'a> {
	log: &'a Log<StateFile, LogFile>,
	built_on: RefCell<BTreeMap<Hash, BTreeSet<Hash>>>,
}

impl<'a> Changes<'a> {
	/// What `log` tells of its changes.
	pub(super) fn of(log: &'a Log<StateFile, LogFile>) -> Self {
		Self {
			log,
			built_on: RefCell::default(),
		}
	}

	/// Whether the change whose hash is `later` is the one whose hash is `earlier`, or
	/// builds on it.
	fn saw(&self, earlier: Hash, later: Hash) -> Result<bool, NodeError> {
		if earlier == later {
			return Ok(true);
		}
		if let Some(built_on) = self.built_on.borrow().get(&later) {
			return Ok(built_on.contains(&earlier));
		}
		let mut built_on = BTreeSet::new();
		let mut waiting = vec![ChangeId::from_hash(later)];
		while let Some(id) = waiting.pop() {
			let Some(change) = self.log.change(id)? else {
				continue;
			};
			for parent in change.parents() {
				if built_on.insert(*parent.hash()) {
					waiting.push(*parent);
				}
			}
		}
		let saw = built_on.contains(&earlier);
		self.built_on.borrow_mut().insert(later, built_on);
		Ok(saw)
	}

	/// Whether a purge took away the change whose hash is `change`, stating again what of it
	/// stays.
	fn purged(&self, change: Hash) -> Result<bool, NodeError> {
		let status = nibkeep_log::History::status(self.log.history(), ChangeId::from_hash(change))?;
		Ok(status == Some(nibkeep_log::Status::Ignored))
	}
}

/// What reading a state of a tree needs beside the state: the space's log as it is now, with
/// the histories of all that a past or partial state holds, and the content of versions, for
/// the merges of branches.
pub(super) struct Reading<'a> {
	library: &'a Library,
	space: SpaceId,
	log: &'a Log<StateFile, LogFile>,
	changes: Changes<'a>,
	/// The merges that this replica's copy holds, by file, which are not made again.
	known: BTreeMap<EntityId, &'a Entry>,
}

impl Reading<'_> {
	/// What the versions of a file or a link, each with its statement, merge to: the version
	/// to show, with the executable bit `executable`, its text if no blob holds it, and what
	/// became of them, if they are several.
	#[allow(clippy::type_complexity, reason = "three results, read once")]
	fn merged(
		&self,
		(entity, secret): (EntityId, bool),
		versions: &[(StatementId, Version)],
		executable: bool,
	) -> Result<(Option<Version>, Option<Vec<u8>>, Option<Branched>), NodeError> {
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
		let mut history = self
			.library
			.branches(self.space, self.log.state(), (entity, secret));
		let Some(shown) = history.shown(&heads, nibkeep_merge::Side::Ours)? else {
			return Ok((all.first().cloned(), None, branched(false, true)));
		};
		let version = shown.piece.version.with_bit(executable);
		let text = shown.piece.text.filter(|_| !all.contains(&version));
		Ok((Some(version), text, branched(shown.clash, false)))
	}
}

/// The files and links among `entities`, as `state` says, as [`Library::tree_state`] reads
/// them; and the deleted ones, by their last paths. A file deleted while another device gave
/// it a new version, moved it or changed its executable bit, before either saw the other,
/// stays among the competing. Where the space's secrets are locked, a secret file whose
/// content shows not is sealed, rather than purged.
fn read_tree_state<S: nibkeep_model::storage::Statements>(
	state: &nibkeep_model::State<S>,
	tree: EntityId,
	entities: &[EntityId],
	reading: &Reading<'_>,
) -> Result<TreeState, NodeError>
where
	NodeError: From<S::Error>,
{
	let tree = state.canonical(tree)?;
	let readable = reading.library.secrets_unlocked(reading.space);
	let live = reading.log.state();
	let mut read = TreeState::default();
	// Of the deleted at each path, the one deleted last, with when.
	let mut deleted_at: BTreeMap<String, nibkeep_time::Timestamp> = BTreeMap::new();
	let mut at_path: BTreeMap<String, Vec<EntityId>> = BTreeMap::new();
	for &entity in entities {
		let (is_link, is_secret) = match kind_in_tree(state, entity, tree)? {
			None => continue,
			Some(Kind::Repository) => {
				read.take_repository(repositories::read_repository(state, entity, tree)?);
				continue;
			}
			Some(kind) => (kind == Kind::Link, kind == Kind::Secret),
		};
		let values = |field: &FieldName| -> Result<Vec<(StatementId, Value)>, NodeError> {
			let mut statements = state.current(entity, field)?;
			statements.sort_by_key(|statement| statement.id);
			Ok(statements
				.into_iter()
				.map(|statement| (statement.id, statement.value.clone()))
				.collect())
		};
		let texts = |field: &FieldName| -> Result<Vec<(StatementId, String)>, NodeError> {
			Ok(values(field)?
				.into_iter()
				.filter_map(|(id, value)| match value {
					Value::Text(text) => Some((id, text)),
					_ => None,
				})
				.collect())
		};
		let path_heads = texts(&TREE_PATH)?;
		if is_secret {
			read.secret.insert(entity);
			read.secret_paths.extend(all_paths(state, entity)?);
		}
		let Some((path, moved_apart, moved_from)) =
			branches::merged_path(live, entity, &path_heads)?
		else {
			continue;
		};
		if !is_safe_tree_path(&path) {
			continue;
		}
		let (bits, executable, versions) = versions_of(state, live, (entity, is_link, is_secret))?;
		let deletions: Vec<(StatementId, Value)> = values(&fields::DELETED)?;
		read.heads.insert(
			entity,
			Heads {
				content: versions.iter().map(|(id, _)| *id).collect(),
				path: path_heads.iter().map(|(id, _)| *id).collect(),
				executable: bits.iter().map(|(id, _)| *id).collect(),
				deletions: deletions.iter().map(|(id, _)| *id).collect(),
			},
		);
		let deleted = state.is_deleted(entity)?;
		if is_secret && versions.is_empty() && !deleted && !readable {
			// Sealed, not purged: which version the tree holds, the secrets alone tell.
			read.sealed.insert(path, entity);
			continue;
		}
		// A file whose content was purged has no version to keep.
		let contested =
			deleted && !versions.is_empty() && unseen_deletions(state, entity, &reading.changes)?;
		if deleted && !contested {
			let version = versions.first().map(|(_, version)| version.clone());
			note_deleted(
				state,
				(&mut read, &mut deleted_at),
				path,
				Current { entity, version },
			)?;
			continue;
		}
		let (version, text, branched) =
			reading.merged((entity, is_secret), &versions, executable)?;
		if let (Some(text), Some(Version::File { content, .. })) = (text, &version) {
			read.texts.insert(*content, text);
		}
		if contested {
			read.contested.insert(entity);
			read.competing.insert(path.clone());
		}
		if let Some(branched) = branched {
			if branched.clash {
				read.competing.insert(path.clone());
			}
			read.branched.insert(entity, branched);
		}
		read.own.insert(entity, version);
		// The paths of a file whose paths clash are all competing, its own among them.
		let mut paths = distinct(path_heads.into_iter().map(|(_, path)| path).collect());
		paths.retain(|path| is_safe_tree_path(path));
		if moved_apart && paths.len() > 1 {
			read.competing.extend(paths.iter().cloned());
			read.paths.insert(entity, (paths, moved_from));
		}
		at_path.entry(path.clone()).or_default().push(entity);
		read.by_entity.insert(entity, path);
	}
	place_at_paths(state, &mut read, at_path)?;
	Ok(read)
}

/// What clashes of a tree's file or link that `read` holds: the field whose values clash, of
/// its content or target, or else of its path, the first of their statements, and whether a
/// deletion clashes with them. `None` if nothing does, and for a file that clashes only with
/// others at its path and is not the path's own, which tells that clash.
fn clash_of<S: nibkeep_model::storage::Statements>(
	state: &nibkeep_model::State<S>,
	read: &TreeState,
	entity: EntityId,
) -> Result<Option<(FieldName, StatementId, bool)>, NodeError>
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
	let moved = read.paths.contains_key(&entity);
	let contested = read.contested.contains(&entity);
	if !(content || moved || contested) && read.beside(entity).first() != Some(&entity) {
		return Ok(None);
	}
	let (ids, field) = if content || (contested && !moved) {
		let first = heads.content.first().copied();
		let statement = match first {
			Some(first) => state.statement(first)?,
			None => None,
		};
		let field = statement.map_or(CONTENT, |statement| statement.field.clone());
		(&heads.content, field)
	} else {
		(&heads.path, TREE_PATH)
	};
	let first = ids.first().or(heads.deletions.first()).copied();
	Ok(first.map(|first| (field, first, contested)))
}

/// The executable bits of a file of a tree, with what they merge to, and its versions, with
/// their statements, of its content, or of a link's target.
#[allow(clippy::type_complexity, reason = "three results, read once")]
fn versions_of<S: nibkeep_model::storage::Statements>(
	state: &nibkeep_model::State<S>,
	live: &nibkeep_log::SpaceState<StateFile>,
	(entity, is_link, is_secret): (EntityId, bool, bool),
) -> Result<(Vec<(StatementId, bool)>, bool, Vec<(StatementId, Version)>), NodeError>
where
	NodeError: From<S::Error>,
{
	let values = |field: &FieldName| -> Result<Vec<(StatementId, Value)>, NodeError> {
		let mut statements = state.current(entity, field)?;
		statements.sort_by_key(|statement| statement.id);
		Ok(statements
			.into_iter()
			.map(|statement| (statement.id, statement.value.clone()))
			.collect())
	};
	let bits: Vec<(StatementId, bool)> = values(&EXECUTABLE)?
		.into_iter()
		.filter_map(|(id, value)| match value {
			Value::Boolean(set) => Some((id, set)),
			_ => None,
		})
		.collect();
	let executable = branches::merged_bit(live, entity, &bits)?;
	let field = match (is_link, is_secret) {
		(true, _) => &LINK_TARGET,
		(false, true) => &SECRET_CONTENT,
		(false, false) => &CONTENT,
	};
	let versions = values(field)?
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
		.collect();
	Ok((bits, executable, versions))
}

/// Puts the files and links read at their paths, `at_path` saying which are at each: of
/// several at one path, the one recorded first is the path's own, so that every device keeps
/// the same, and the others its rivals.
fn place_at_paths<S: nibkeep_model::storage::Statements>(
	state: &nibkeep_model::State<S>,
	read: &mut TreeState,
	at_path: BTreeMap<String, Vec<EntityId>>,
) -> Result<(), NodeError>
where
	NodeError: From<S::Error>,
{
	for (path, mut there) in at_path {
		if there.len() > 1 {
			// The one recorded first is the path's own, so that every device keeps the same.
			let mut ordered = Vec::with_capacity(there.len());
			for entity in there {
				ordered.push((first_recorded(state, entity)?, entity));
			}
			ordered.sort();
			there = ordered.into_iter().map(|(_, entity)| entity).collect();
		}
		let entity = there[0];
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
	Ok(())
}

/// When a file or a link was first recorded, as its first type was.
fn first_recorded<S: nibkeep_model::storage::Statements>(
	state: &nibkeep_model::State<S>,
	entity: EntityId,
) -> Result<Option<nibkeep_time::Timestamp>, NodeError>
where
	NodeError: From<S::Error>,
{
	let mut first = None;
	for id in state.storage().of_field(entity, &fields::TYPE)? {
		let at = state.recorded(id)?;
		if first.is_none_or(|first| at < first) {
			first = Some(at);
		}
	}
	Ok(first.flatten())
}

/// The values, each once, in their order: one value stated twice, as by two devices that
/// settled one competition apart, is one value, not two that compete.
fn distinct<T: PartialEq>(values: Vec<T>) -> Vec<T> {
	let mut kept = Vec::new();
	for value in values {
		if !kept.contains(&value) {
			kept.push(value);
		}
	}
	kept
}

/// Notes a deleted file or link at its last path, unless one deleted later was there.
fn note_deleted<S: nibkeep_model::storage::Statements>(
	state: &nibkeep_model::State<S>,
	(read, deleted_at): (
		&mut TreeState,
		&mut BTreeMap<String, nibkeep_time::Timestamp>,
	),
	path: String,
	deleted: Current,
) -> Result<(), NodeError>
where
	NodeError: From<S::Error>,
{
	let when = state
		.current(deleted.entity, &fields::DELETED)?
		.iter()
		.filter_map(|statement| state.recorded(statement.id).ok().flatten())
		.max();
	let later = match (when, deleted_at.get(&path)) {
		(Some(when), Some(known)) => when > *known,
		(Some(_) | None, None) => true,
		(None, Some(_)) => false,
	};
	if later {
		if let Some(when) = when {
			deleted_at.insert(path.clone(), when);
		}
		read.deleted.insert(path, deleted);
	}
	Ok(())
}

/// Whether a deleted file or link has a version, a path or an executable bit that none of its
/// deletions saw: one recorded by a change that no change that deleted it builds on, as when one device deleted it while another gave it a new version, moved it
/// or took its bit away, before either saw the other. A version that a purge stated again
/// counts as seen, whichever change it came in.
fn unseen_deletions<S: nibkeep_model::storage::Statements>(
	state: &nibkeep_model::State<S>,
	entity: EntityId,
	changes: &Changes<'_>,
) -> Result<bool, NodeError>
where
	NodeError: From<S::Error>,
{
	let mut deletions = Vec::new();
	for statement in state.current(entity, &fields::DELETED)? {
		if statement.value != Value::Boolean(true) {
			continue;
		}
		// A deletion that came in no change saw everything.
		let Some(change) = state
			.storage()
			.get(statement.id)?
			.and_then(|recorded| recorded.change)
		else {
			return Ok(false);
		};
		deletions.push(change);
	}
	if deletions.is_empty() {
		return Ok(false);
	}
	for field in [
		&CONTENT,
		&SECRET_CONTENT,
		&LINK_TARGET,
		&EXECUTABLE,
		&TREE_PATH,
	] {
		for statement in state.current(entity, field)? {
			let Some(recorded) = state.storage().get(statement.id)? else {
				continue;
			};
			let (Some(change), None) = (recorded.change, recorded.restated) else {
				continue;
			};
			if changes.purged(change)? {
				continue;
			}
			let mut seen = false;
			for deletion in &deletions {
				if changes.saw(change, *deletion)? {
					seen = true;
					break;
				}
			}
			if !seen {
				return Ok(true);
			}
		}
	}
	Ok(false)
}

/// What an entity of a tree is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
	File,
	Secret,
	Link,
	Repository,
}

/// What an entity is in a tree, if it is a file, a link or a Git repository of it. A secret
/// file is the tree's whose commit made it, for good, whatever changes said later of its
/// tree or its types, as any replica may say them; an entity once in the tree whose tree is
/// another now is the other's.
fn kind_in_tree<S: nibkeep_model::storage::Statements>(
	state: &nibkeep_model::State<S>,
	entity: EntityId,
	tree: EntityId,
) -> Result<Option<Kind>, NodeError>
where
	NodeError: From<S::Error>,
{
	match secret_file_of(state, entity)? {
		Secrecy::Of(of) if of == tree => return Ok(Some(Kind::Secret)),
		Secrecy::Of(_) | Secrecy::OfNone => return Ok(None),
		Secrecy::Ordinary => {}
	}
	let mut in_tree = false;
	for statement in state.current(entity, &IN_TREE)? {
		if let Value::Reference(of) = statement.value {
			in_tree |= state.canonical(of)? == tree;
		}
	}
	if !in_tree {
		return Ok(None);
	}
	let types = state.types(entity)?;
	let kinds = [
		(SYMBOLIC_LINK, Kind::Link),
		(FILE, Kind::File),
		(GIT_REPOSITORY, Kind::Repository),
	];
	Ok(kinds
		.into_iter()
		.find(|(name, _)| types.contains(name))
		.map(|(_, kind)| kind))
}

/// The earliest of some statements of an entity, by time and then ID, with its value and
/// the change it came in.
type Earliest = Option<(
	(Option<nibkeep_time::Timestamp>, nibkeep_base::StatementId),
	Value,
	Option<Hash>,
)>;

/// Whether an entity is a secret file, and of which tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Secrecy {
	/// It never was a secret file.
	Ordinary,
	/// A secret file of the tree whose commit made it.
	Of(EntityId),
	/// A secret file that no commit of a tree made, as a password record's, which a
	/// change took into a tree later: never a tree's.
	OfNone,
}

/// Whether an entity is a secret file, as its history says: one that any statement, current
/// or past, gave the type of secret files is one for good. It is the tree's that the first
/// statement of its tree names, if the change that made the entity stated it too, as a
/// commit does; else no tree's. So a file of a tree that a change made secret later stays
/// in its tree, and is never sealed as ordinary again.
fn secret_file_of<S: nibkeep_model::storage::Statements>(
	state: &nibkeep_model::State<S>,
	entity: EntityId,
) -> Result<Secrecy, NodeError>
where
	NodeError: From<S::Error>,
{
	let storage = state.storage();
	// The earliest of some statements of the entity, with the change it came in.
	let earliest = |field: &FieldName,
	                keep: &dyn Fn(&Value) -> bool|
	 -> Result<Option<(Value, Option<Hash>)>, NodeError> {
		let mut first: Earliest = None;
		for id in storage.of_field(entity, field)? {
			let Some(recorded) = storage.get(id)? else {
				continue;
			};
			if !keep(&recorded.statement.value) {
				continue;
			}
			let at = (state.recorded(id)?, id);
			if first.as_ref().is_none_or(|(known, _, _)| at < *known) {
				first = Some((at, recorded.statement.value.clone(), recorded.change));
			}
		}
		Ok(first.map(|(_, value, change)| (value, change)))
	};
	let secret_type = SECRET_FILE;
	if earliest(&fields::TYPE, &|value| {
		value.as_text() == Some(secret_type.as_str())
	})?
	.is_none()
	{
		return Ok(Secrecy::Ordinary);
	}
	// The change that made the entity, which gave it its first type.
	let Some((_, made_in)) = earliest(&fields::TYPE, &|_| true)? else {
		return Ok(Secrecy::OfNone);
	};
	match earliest(&IN_TREE, &|value| matches!(value, Value::Reference(_)))? {
		Some((Value::Reference(tree), Some(change))) if made_in == Some(change) => {
			Ok(Secrecy::Of(state.canonical(tree)?))
		}
		_ => Ok(Secrecy::OfNone),
	}
}

/// Every path that a file of a tree had, current or past.
fn all_paths<S: nibkeep_model::storage::Statements>(
	state: &nibkeep_model::State<S>,
	entity: EntityId,
) -> Result<Vec<String>, NodeError>
where
	NodeError: From<S::Error>,
{
	let storage = state.storage();
	let mut paths = Vec::new();
	for id in storage.of_field(entity, &TREE_PATH)? {
		if let Some(recorded) = storage.get(id)?
			&& let Value::Text(path) = &recorded.statement.value
		{
			paths.push(path.clone());
		}
	}
	Ok(paths)
}

/// The path in the tree at `root` of what is at `path`, a full path, whether or not it is
/// there: its folder as the file system resolves the part of it that is there, and the rest
/// as written, relative to the root; empty for the root itself.
///
/// # Errors
///
/// Returns [`NodeError::NotInTree`] if the path is not in the tree's folder, and
/// [`NodeError::UnsafePath`] if it is no path a tree may hold.
pub fn tree_path_at(root: &Path, path: &Path) -> Result<String, NodeError> {
	let shown = || path.display().to_string();
	// A link is named as itself, never as what it points to: its folder is resolved, and
	// its own name kept.
	let mut existing = path;
	let mut rest = Vec::new();
	if let (Some(std::path::Component::Normal(name)), Some(parent)) =
		(path.components().next_back(), path.parent())
	{
		rest.push(name);
		existing = parent;
	}
	let resolved = loop {
		if let Some(resolved) = resolved(existing) {
			break resolved;
		}
		rest.push(
			existing
				.file_name()
				.ok_or_else(|| NodeError::NotInTree(shown()))?,
		);
		existing = existing
			.parent()
			.ok_or_else(|| NodeError::NotInTree(shown()))?;
	};
	let mut full = resolved;
	full.extend(rest.iter().rev());
	let relative = full
		.strip_prefix(root)
		.map_err(|_| NodeError::NotInTree(shown()))?;
	if relative.as_os_str().is_empty() {
		return Ok(String::new());
	}
	paths::tree_path_of(relative).map_err(|_| NodeError::UnsafePath(shown()))
}

/// A folder as the file system resolves it, without Windows' prefix of long paths.
fn resolved(folder: &Path) -> Option<PathBuf> {
	fs::canonicalize(folder).ok().map(super::files::plain)
}
