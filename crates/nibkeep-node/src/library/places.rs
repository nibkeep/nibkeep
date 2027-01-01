//! Places by commits: folders of a space that this device keeps on its disk, whose changes a
//! person records and takes in as Git's working trees do ([technical design: places]). Where
//! things are in a space, and what a deletion takes, `nibkeep-files` tells. A commit is a
//! change that names the state of its folder, and the next changes of its author are its
//! parts, each about one entity. Each replica keeps the state of its copies in an index of
//! its own, which tells what to read.
//!
//! [technical design: places]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#151-places

mod apart;
mod arrange;
mod branches;
mod browse;
mod commit;
mod compare;
mod diff;
mod git;
mod history;
mod in_step;
pub(crate) mod index;
mod layout;
mod live;
mod locate;
mod on_demand;
mod own;
mod pace;
pub(super) mod paths;
mod patterns;
mod repositories;
mod resolve;
mod saves;
mod secrecy;
mod state;
mod taking_away;
mod update;
mod walk;
mod write;

pub use saves::KeptSaves;
pub(super) use state::LogChanges;

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use nibkeep_base::{EntityId, Hash, SpaceId, StatementId};
use nibkeep_crypto::rand_core::CryptoRng;
use nibkeep_files::{Commits, View, top};
use nibkeep_log::ChangeId;
use nibkeep_model::storage::{self, Statements as _};
use nibkeep_model::{FieldName, Name, State, TypeName, Value, fields};
use nibkeep_std::{
	CONTENT, EXECUTABLE, FILE, FOLDER, FOLDER_PLACE, GIT_REPOSITORY, LINK_TARGET, MEDIA_TYPE,
	ON_DEVICE, PARENT_FOLDER, PATH, PLACE_MODE, PLACE_OF, REVISION, REVISION_OF, SECRET_CONTENT,
	SECRET_FILE, SIZE, SYMBOLIC_LINK,
};
use nibkeep_store::LockFile;

use self::index::{
	Arrivals, Entry, INDEX_CONTEXT, Index, Kept, Listed, SecretVersions, Taken, Taking, Version,
};
use self::locate::{
	Blocked, Listings, Located, goes_through_folders, located, located_in, place_for_new, respelled,
};
use self::own::OwnPlaces;
use self::pace::{Basis, Pacing};
pub use self::repositories::{CloneFolder, GitReader, GitRepository, RecordedRepository, ToClone};
use self::state::{FolderState, clash_of, read_state, split};
use super::Library;
use super::entities::NewValue;
use super::media;
use crate::NodeError;
use crate::rename::{rename_new, rename_new_soon};

pub use self::apart::SettledClash;
pub use self::browse::{BrowsedFolders, InOpenFolder, OpenFolder};
pub use self::diff::{DIFF_CONTEXT, FileDiff};
pub use self::history::{BlameLine, FolderLogEntry, FolderPoint};
pub use self::in_step::{Keeping, KeptInStep, PlaceStanding};
pub use self::live::PlaceMode;
pub use self::on_demand::PlaceholderName;
pub use self::pace::Paces;
pub use self::paths::{REPLACED_LIBRARY, is_safe_path};
pub use self::resolve::{PlaceStage, PlaceStages, Resolution, Resolved, StageHolds};
pub use self::taking_away::TakenAway;
pub use self::update::Updated;
pub use self::write::{CopiesRemoved, Reverted, Written};

/// The file in the replica's folder that commits to its places lock, so that two programs
/// never commit to one copy at once.
const LOCK: &str = "places.lock";

/// The types that a place's records and its commits need.
const PLACE_TYPES: [TypeName; 7] = [
	FOLDER,
	FOLDER_PLACE,
	FILE,
	SECRET_FILE,
	SYMBOLIC_LINK,
	REVISION,
	GIT_REPOSITORY,
];

/// The fields of files, links and folders that commits record, which merge as the versions of
/// files do, and never compete ([specification: files and folders]).
///
/// [specification: files and folders]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/files.md
const FILE_FIELDS: [FieldName; 8] = [
	CONTENT,
	SECRET_CONTENT,
	LINK_TARGET,
	PARENT_FOLDER,
	EXECUTABLE,
	SIZE,
	MEDIA_TYPE,
	fields::NAME,
];

/// A folder of a space that has commits, and its place on this device, if it has one here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommittedFolder {
	/// The folder.
	pub id: EntityId,
	/// Its name: that of its folder when it started.
	pub name: Option<String>,
	/// Its folder on this device, if it has one.
	pub root: Option<PathBuf>,
	/// How that keeps in step with the space, if it has one.
	pub mode: Option<PlaceMode>,
}

/// Where a folder is, in its space and on this device.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FolderHere {
	/// Its path from the top of the space, with `/` between names; none if no path can hold
	/// its name, or that of a folder it is in.
	pub path: Option<String>,
	/// Its own folder on this device, if it has one.
	pub root: Option<PathBuf>,
	/// The folder on this device of the nearest folder that it is in, or of the whole space,
	/// if one of them has one.
	pub within: Option<PathBuf>,
}

/// A file or a link of a folder, as the library has it now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FolderEntry {
	/// The file or link.
	pub entity: EntityId,
	/// Its path in the folder.
	pub path: String,
	/// What it holds.
	pub kind: FolderEntryKind,
}

/// What a file or a link of a folder holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FolderEntryKind {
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
	/// not on this device ([technical design: secrets in folders]).
	///
	/// [technical design: secrets in folders]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#157-secrets-in-folders
	Sealed,
}

/// What a path of a folder's copy holds that the space does not, as a commit records it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaceChange {
	/// The path; of a move, where it went.
	pub path: String,
	/// What changed.
	pub change: Change,
}

/// What changed at a path of a folder's copy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
	/// A file or a link that the space does not hold.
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

/// What a folder's copy on this device holds that the space does not, and what the space holds
/// that the copy does not.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaceStatus {
	/// The folder.
	pub folder: EntityId,
	/// Its folder on this device.
	pub root: PathBuf,
	/// How it keeps in step with the space.
	pub mode: PlaceMode,
	/// What a commit would record, by path.
	pub changes: Vec<PlaceChange>,
	/// The paths that changed in the space since the copy was written, as by another device,
	/// to which an update would bring something: other versions, moves, additions, deletions
	/// and clashes. Of those among the changes, a commit waits for a pull.
	pub behind: Vec<String>,
	/// The conflicts that an update or a revert left in the copy, by path: those the person
	/// has to settle, and those settled that a commit has to record.
	pub conflicts: Vec<PlaceConflict>,
	/// What the copy holds that a commit cannot take, by path, with why.
	pub skipped: Vec<(String, String)>,
	/// The commits cut short, as by a crash, before all their parts were made: the next
	/// commit takes in the rest.
	pub cut_short: Vec<CutShort>,
	/// How many files were read in full: those whose size or time changed.
	pub read: usize,
	/// The folders of the copy that hold Git repositories, by their paths in it: what `nib`
	/// asks Git about, for a commit to record.
	pub repositories: Vec<String>,
	/// The folders in this one that have places of their own on this device, by path, each with
	/// its own place, to which this one has a link in its stead, or gets one by a pull. What
	/// changes in them is theirs.
	pub linked: Vec<(String, PathBuf)>,
	/// The paths among the changes that are secret files, or would go in as new ones, which
	/// a commit seals for the space's secrets ([technical design: secrets in folders]).
	///
	/// [technical design: secrets in folders]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#157-secrets-in-folders
	pub secret: Vec<String>,
	/// The secret files of the folder that this copy lacks, as this replica cannot read them:
	/// its secrets are locked, or not on this device.
	pub sealed: Vec<String>,
	/// The paths of the folder that the copy holds as they were written or committed, sorted:
	/// neither changes nor conflicts, and nothing that a commit cannot take. A folder is among
	/// them, with a `/` after its path, only where the copy has nothing in it that a commit
	/// takes.
	pub clean: Vec<String>,
	/// What `.nibignore` files leave out of the copy, sorted, as
	/// [`Library::place_status_ignored`] lists it, and empty from [`Library::place_status`]: a
	/// folder left out whole as one path ending in `/`, and a file as its path. A file that
	/// the space holds is never listed, though a `.nibignore` came to name it; a folder left
	/// out whole is, though the space holds files in it, which stay among the others.
	pub ignored: Vec<String>,
	/// The edits that this device could not keep by itself, by path, with why
	/// ([`KeptSaves::in_folder`]).
	pub not_kept: Vec<(String, String)>,
}

/// A conflict at a path of a folder's copy, whose three stages [`Library::place_stages`] gives,
/// and which [`Library::resolve_in_folder`] settles.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaceConflict {
	/// The path, where the copy has the file, or had it.
	pub path: String,
	/// What clashes.
	pub clashes: Vec<PlaceClash>,
	/// Whether the person settled it, and a commit has to record that.
	pub settled: bool,
}

/// What clashes in a conflict of a folder's copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaceClash {
	/// Versions of the content, or of a link's target.
	Content,
	/// Files added or moved to one path apart.
	Files,
	/// What a revert undoes and what later revisions changed.
	Revert,
}

/// The secret files of a folder, and its ordinary files that look secret
/// ([technical design: secrets in folders]).
///
/// [technical design: secrets in folders]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#157-secrets-in-folders
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FolderSecrets {
	/// The paths of its secret files, ordered.
	pub secret: Vec<String>,
	/// The paths of the secret files that this copy lacks, as this replica cannot read them.
	pub sealed: Vec<String>,
	/// The paths of its ordinary files that a built-in name or a `.nibsecret` file matches,
	/// as files committed before one did: they stay ordinary until made secret.
	pub looking_secret: Vec<String>,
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

/// What to commit to a folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Commit<'a> {
	message: Option<&'a str>,
	paths: Vec<String>,
	alone: Vec<String>,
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
			alone: Vec::new(),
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
	/// what changed of those the space records, which moved or are gone. Without it, a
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

	/// What Git says of the repositories `found`, if the commit was told or has what reads it.
	fn described(&self, found: &[String]) -> Option<Vec<GitRepository>> {
		self.repositories.map(|repositories| match repositories {
			Repositories::Given(given) => given.to_vec(),
			Repositories::Read(read) => read(found),
		})
	}

	/// Only what changed at these paths of the folder, or in these folders of it; a move
	/// counts if either of its ends does.
	#[must_use]
	pub fn with_paths(mut self, paths: Vec<String>) -> Self {
		self.paths = paths;
		self
	}

	/// Of these folders, only the change of the folder itself, that it is new, moved or
	/// deleted, and nothing of what is in it; beside what is at the paths of
	/// [`Commit::with_paths`], if it gives any.
	#[must_use]
	pub fn with_folders_alone(mut self, folders: Vec<String>) -> Self {
		self.alone = folders;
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

	/// Stops once this many parts are saved, or all of them if it has fewer, before the index
	/// of this device takes them in, as a crash would: for trying what devices do with a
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

	/// Whether it takes everything that changed.
	fn takes_all(&self) -> bool {
		self.paths.is_empty() && self.alone.is_empty()
	}

	/// Whether it takes what changed at `path`, which is one it names, or in a folder it
	/// names.
	fn takes(&self, path: &str) -> bool {
		self.takes_all()
			|| (self.paths.iter())
				.any(|given| layout::is_at_or_within(path, given.trim_end_matches('/')))
	}

	/// Whether it takes the change of the folder at `path` alone.
	fn takes_alone(&self, path: &str) -> bool {
		(self.alone.iter()).any(|given| path == given.trim_end_matches('/'))
	}
}

/// What a commit recorded.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Committed {
	/// The commit's revision; none if nothing changed.
	pub revision: Option<EntityId>,
	/// How many parts it has: the changes after the one that made the revision, each about
	/// one entity ([technical design: one entity per change]).
	///
	/// [technical design: one entity per change]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#62-one-entity-per-change
	pub parts: usize,
	/// What it recorded, by path.
	pub changes: Vec<PlaceChange>,
	/// What it recorded of Git repositories, by path.
	pub repositories: Vec<PlaceChange>,
	/// The paths of the secret files it recorded, new versions or new files, ordered.
	pub secret: Vec<String>,
	/// The paths of the changes of secret files that it left, as the secrets were locked or
	/// not on this device, which a later commit takes.
	pub left: Vec<String>,
	/// The paths of the new ordinary files that hold the content of a secret file of the
	/// folder, which the secrets do not protect there.
	pub unprotected: Vec<String>,
	/// The ordinary files it made secret, each now a new secret file at its path, whose old
	/// versions [`Library::purge_made_secret`] purges.
	pub made_secret: Vec<EntityId>,
}

/// How much a folder would take in, made a place.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartPreview {
	/// How many files and links.
	pub files: usize,
	/// How many bytes the files hold.
	pub bytes: u64,
	/// The folders that hold Git repositories, by their paths in it, which commits record as
	/// references.
	pub repositories: Vec<String>,
}

/// What starting a folder did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaceStarted {
	/// The folder.
	pub folder: EntityId,
	/// Its folder on this device, as the file system resolves it.
	pub root: PathBuf,
	/// Its first commit, of every file in the folder.
	pub committed: Committed,
}

impl Library {
	/// Whether [`Library::start_place_with`] could make the folder at `at` a place, in the
	/// folder `home` of the space, or at its top, and how much it would take in: for asking the
	/// person first, as it makes the files there the space's copies.
	///
	/// # Errors
	///
	/// As [`Library::start_place_with`], before it writes anything.
	pub fn would_start_place(
		&self,
		(space, home): (SpaceId, Option<EntityId>),
		at: &Path,
	) -> Result<StartPreview, NodeError> {
		let root = self.checked_new_root(at)?;
		self.check_folder(space, home.unwrap_or(top(space)))?;
		let walked = walk::walk(&root, &BTreeSet::new(), &self.apart());
		Ok(StartPreview {
			files: walked.found.len(),
			bytes: walked.found.values().map(|found| found.size).sum(),
			repositories: walked.repositories,
		})
	}

	/// Makes the folder at `at` a place: a folder of the space named after it, kept there by
	/// commits, and a first commit of every file in it, with `message`, in parts, as every
	/// commit is. The files there become the space's copies, which a purge of their content
	/// deletes where they were not edited, so apps ask the person first.
	///
	/// # Errors
	///
	/// Returns [`NodeError::PlaceInPlace`] if it is in a place on this device, or holds one;
	/// [`NodeError::GitRepositoryHere`] if it holds a Git repository, which commits record as
	/// references; the errors of [`Library::commit_place`] for secret files; and another error
	/// if it is no folder, or reading it or saving the changes fails.
	pub fn start_place(
		&mut self,
		space: SpaceId,
		at: &Path,
		message: Option<&str>,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<PlaceStarted, NodeError> {
		self.start_place_with((space, None), at, &Commit::new(message), wall_millis, rng)
	}

	/// Makes the folder at `at` a place, as [`Library::start_place`] does, in the folder `home`
	/// of the space, or at its top, with the first commit's message and the Git repositories in
	/// it, as Git describes them, from `commit`.
	///
	/// # Errors
	///
	/// As [`Library::start_place`], and [`NodeError::NotAFolder`] if `home` is none.
	pub fn start_place_with(
		&mut self,
		(space, home): (SpaceId, Option<EntityId>),
		at: &Path,
		commit: &Commit<'_>,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<PlaceStarted, NodeError> {
		self.check_not_revoked(space)?;
		let _locked = self.lock_places()?;
		let root = self.checked_new_root(at)?;
		let home = self.check_folder(space, home.unwrap_or(top(space)))?;
		self.install_standard(space, &PLACE_TYPES, wall_millis, rng)?;
		let name = root
			.file_name()
			.map(|name| name.to_string_lossy().into_owned())
			.filter(|name| !name.is_empty())
			.unwrap_or_else(|| "Folder".to_owned());
		// The commit's first part makes the folder.
		let (folder, making) = self.new_entity(
			space,
			&[FOLDER],
			vec![
				NewValue::new(fields::NAME, Value::Name(Name::new(&name))),
				NewValue::new(PARENT_FOLDER, Value::Reference(home)),
			],
			rng,
		)?;
		let (kept, place) = self.new_place(space, (folder, PlaceMode::Commits), &root, rng)?;
		let founding = commit::Founding {
			folder: making,
			place,
			kept,
		};
		let founding = Some(founding);
		let committed =
			self.commit_in(space, (folder, &root), commit, founding, (wall_millis, rng))?;
		Ok(PlaceStarted {
			folder,
			root,
			committed,
		})
	}

	/// The folders of a space that have commits and are not deleted, with their places on this
	/// device, ordered by name.
	///
	/// # Errors
	///
	/// Returns an error if the library has no such space, or the space cannot be read.
	pub fn folders_with_commits(&self, space: SpaceId) -> Result<Vec<CommittedFolder>, NodeError> {
		let open = self.space(space)?;
		let places = self.places_here(space)?;
		let mut folders = Vec::new();
		for folder in self.committed_folders(space)? {
			if open.stored.is_gone(folder)? {
				continue;
			}
			let kept = places.get(&folder);
			folders.push(CommittedFolder {
				id: folder,
				name: self.folder_name(space, folder)?,
				root: kept.map(|kept| kept.directory.clone()),
				mode: kept.map(|kept| kept.mode),
			});
		}
		folders.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
		Ok(folders)
	}

	/// The name of a folder of a space, or of the space for its top, if it has one.
	///
	/// # Errors
	///
	/// Returns an error if the library has no such space, or the space cannot be read.
	pub fn folder_name(
		&self,
		space: SpaceId,
		folder: EntityId,
	) -> Result<Option<String>, NodeError> {
		if folder == top(space) {
			self.space_name(space)
		} else {
			self.name(space, folder)
		}
	}

	/// Finds a folder in whichever space holds it, or in the space chosen, if one is: by its
	/// ID; by its path in the space, with `/` between names; or by the start of its ID, or its
	/// name, in any case, as [`Library::locate`] finds an entity, but among folders alone, so
	/// that a file or a Git repository of the name is never taken for it. Where no folder is
	/// found, a space's name or ID finds the whole space, by its top, once the space arrived.
	///
	/// # Errors
	///
	/// Returns [`NodeError::NotAFolder`] if the reference finds only what is no folder,
	/// [`NodeError::NoEntity`] if it finds nothing, and [`NodeError::Ambiguous`] if several
	/// folders match, in one space or in several.
	pub fn locate_folder(&self, reference: &str) -> Result<(SpaceId, EntityId), NodeError> {
		let spaces = match self.chosen {
			Some(chosen) => vec![chosen],
			None => self.spaces(),
		};
		let id = reference.parse::<EntityId>().ok();
		if let Some(&space) = spaces.iter().find(|space| Some(top(**space)) == id) {
			return Ok((space, top(space)));
		}
		let mut found = Vec::new();
		if id.is_none() {
			for &space in &spaces {
				let at = self.folder_at_path(space, reference)?;
				found.extend(at.map(|folder| (space, folder)));
			}
		}
		if let [only] = found.as_slice() {
			return Ok(*only);
		}
		let mut others = false;
		for &space in &spaces {
			if !found.is_empty() {
				break;
			}
			let candidates = match self.find_entity(space, reference) {
				Ok(entity) => vec![entity],
				Err(NodeError::Ambiguous { candidates, .. }) => candidates,
				Err(NodeError::NoEntity(_)) => continue,
				Err(error) => return Err(error),
			};
			for folder in candidates {
				if !self.own_types(space, folder)?.contains(&FOLDER) {
					others = true;
				} else if !found.contains(&(space, folder)) {
					found.push((space, folder));
				}
			}
		}
		// Of several folders of the name, one that commits name goes before those inside it.
		if found.len() > 1 {
			let mut kept = Vec::new();
			for &(space, folder) in &found {
				if self.committed_folders(space)?.contains(&folder) {
					kept.push((space, folder));
				}
			}
			if !kept.is_empty() {
				found = kept;
			}
		}
		if found.is_empty() {
			match self.find_space(reference) {
				Ok(space) if spaces.contains(&space) && self.has_arrived(space)? => {
					return Ok((space, top(space)));
				}
				Err(error @ NodeError::SpacesNamed(_)) => return Err(error),
				_ => {}
			}
		}
		match found.as_slice() {
			[only] => Ok(*only),
			[] if others => Err(NodeError::NotAFolder(reference.to_owned())),
			[] => Err(NodeError::NoEntity(reference.to_owned())),
			_ => Err(NodeError::Ambiguous {
				reference: reference.to_owned(),
				candidates: found.iter().map(|&(_, folder)| folder).collect(),
			}),
		}
	}

	/// The folder at a path from the top of a space, with `/` between names, if one is there.
	fn folder_at_path(&self, space: SpaceId, path: &str) -> Result<Option<EntityId>, NodeError> {
		let reading = self.reading_folders(space)?;
		self.space(space)?.stored.reading(|stored| {
			let state = read_once(stored.log().state());
			reading.folders(&state)?.folder_at(path)
		})
	}

	/// Where every folder of a space is that is not deleted, itself or with a folder that it
	/// is in. Several of one path are shown as one folder, and so are in one place.
	pub(super) fn whereabouts(
		&self,
		space: SpaceId,
	) -> Result<BTreeMap<EntityId, FolderHere>, NodeError> {
		let reading = self.reading_folders(space)?;
		let paths = self.space(space)?.stored.reading(|stored| {
			let state = read_once(stored.log().state());
			reading.folders(&state)?.folder_paths()
		})?;
		let roots = self.roots_here(space)?;
		let path_of = |folder: &EntityId| match paths.get(folder) {
			Some(path) => path.as_deref(),
			None => (*folder == top(space)).then_some(""),
		};
		let by_path: BTreeMap<&str, &PathBuf> = roots
			.iter()
			.filter_map(|(folder, root)| Some((path_of(folder)?, root)))
			.collect();
		let at = |path: &str| by_path.get(path).map(|root| (*root).clone());
		Ok(paths
			.iter()
			.map(|(&folder, path)| {
				let path = path.as_deref();
				let whereabouts = FolderHere {
					path: path.map(str::to_owned),
					root: path.map_or_else(|| roots.get(&folder).cloned(), at),
					within: path.and_then(|path| {
						path.rmatch_indices('/')
							.map(|(end, _)| &path[..end])
							.chain([""])
							.find_map(at)
					}),
				};
				(folder, whereabouts)
			})
			.collect())
	}

	/// The folder of a space whose place on this device holds `at`, or is it, if there is one.
	///
	/// # Errors
	///
	/// Returns an error if the library has no such space, or the space cannot be read.
	pub fn place_at(
		&self,
		space: SpaceId,
		at: &Path,
	) -> Result<Option<CommittedFolder>, NodeError> {
		let Some(at) = resolved(at) else {
			return Ok(None);
		};
		let places = self.places_here(space)?;
		let mut holding = places.into_iter();
		let Some((folder, kept)) = holding.find(|(_, kept)| at.starts_with(&kept.directory)) else {
			return Ok(None);
		};
		Ok(Some(CommittedFolder {
			id: folder,
			name: self.folder_name(space, folder)?,
			root: Some(kept.directory),
			mode: Some(kept.mode),
		}))
	}

	/// How many files, links, repositories and folders an entity holds, at any depth: none if
	/// it is no folder. A deletion of the folder would take them all, so a program that shows
	/// none of them asks this first ([files: deletions]).
	///
	/// # Errors
	///
	/// Returns an error if the library has no such space, or the space cannot be read.
	///
	/// [files: deletions]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/files.md#3-deletions
	pub fn held_in_folder(&self, space: SpaceId, folder: EntityId) -> Result<usize, NodeError> {
		let reading = self.reading_folders(space)?;
		self.space(space)?.stored.reading(|stored| {
			let state = read_once(stored.log().state());
			let folder = state.canonical(folder)?;
			let folders = reading.folders(&state)?;
			if !folders.is_folder(folder) {
				return Ok(0);
			}
			let contents = folders.contents(folder)?;
			let at_paths = (contents.paths.values()).map(|at| at.folders.len() + at.files.len());
			Ok(at_paths.sum::<usize>() + contents.apart.len())
		})
	}

	/// The files and links of a folder, as the library has them now, ordered by path. Of
	/// competing values, the one in the statement with the smallest ID.
	///
	/// # Errors
	///
	/// Returns an error if the library has no such space, or the space cannot be read.
	pub fn folder_entries(
		&self,
		space: SpaceId,
		folder: EntityId,
	) -> Result<Vec<FolderEntry>, NodeError> {
		let state = self.folder_state(space, folder)?;
		let mut entries: Vec<FolderEntry> = state
			.by_path
			.into_iter()
			.map(|(path, current)| FolderEntry {
				entity: current.entity,
				path,
				kind: match current.version {
					Some(Version::Link { target }) => FolderEntryKind::Link { target },
					Some(Version::File {
						content,
						executable,
					}) => FolderEntryKind::File {
						content: Some(content),
						executable,
					},
					None => FolderEntryKind::File {
						content: None,
						executable: false,
					},
				},
			})
			.chain(state.sealed.into_iter().map(|(path, entity)| FolderEntry {
				entity,
				path,
				kind: FolderEntryKind::Sealed,
			}))
			.collect();
		entries.sort_by(|a, b| a.path.cmp(&b.path));
		Ok(entries)
	}

	/// What the copy of a folder on this device holds that the space does not, and what the
	/// space holds that the copy does not. It reads only the files whose size or
	/// modification time changed since they were written or committed, and records what it
	/// found unchanged, so that it is not read again. It waits for a commit to the space that
	/// runs, and deletes the copies of content that a purge took away, as
	/// [`Library::settle_checkouts`] does after a sync.
	///
	/// # Errors
	///
	/// Returns [`NodeError::NoPlaceHere`] if the folder has no place on this device,
	/// [`NodeError::PlaceGone`] if its place is gone, and an error if the space or the index
	/// cannot be read.
	pub fn place_status(&self, space: SpaceId, folder: EntityId) -> Result<PlaceStatus, NodeError> {
		self.place_status_in(space, folder, false)
	}

	/// What [`Library::place_status`] says, and what `.nibignore` files leave out of the copy,
	/// which takes a second walk of its folder.
	///
	/// # Errors
	///
	/// As [`Library::place_status`].
	pub fn place_status_ignored(
		&self,
		space: SpaceId,
		folder: EntityId,
	) -> Result<PlaceStatus, NodeError> {
		self.place_status_in(space, folder, true)
	}

	/// What [`Library::place_status`] says, with what is ignored, if `ignored`.
	fn place_status_in(
		&self,
		space: SpaceId,
		folder: EntityId,
		ignored: bool,
	) -> Result<PlaceStatus, NodeError> {
		let _locked = self.lock_places()?;
		let kept = self.kept_at(space, folder)?;
		let (root, mode) = (kept.directory, kept.mode);
		let index = self.index()?;
		let purged = self.learn_purges(space, &index)?;
		let state = self.state_in_line(space, (folder, &root), &index, &purged)?;
		// Where content was purged, new files are read too, as a commit reads them, so that
		// one holding it is not shown as a change to commit.
		let read_new = !purged.is_empty();
		let compared = self.compare(space, (folder, &root), &state, &index, (&purged, read_new))?;
		self.take_compared(space, folder, &index, (&state, &compared))?;
		if compared.known {
			index.know(folder)?;
		}
		let edits = saves::edits_in(&compared);
		let not_kept = self.keep_edits((space, folder, &index), edits, &compared);
		let clean = compared.clean();
		let ignored = if ignored {
			let skipped: BTreeSet<&str> = (compared.skipped.iter())
				.map(|(path, _)| path.as_str())
				.collect();
			let taken = |path: &str| {
				compared.found.contains(path)
					|| skipped.contains(path)
					|| (state.by_path).contains_key(&compared.layout.space_path(&state, path))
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
		let mut changes: Vec<PlaceChange> = (compared.pending.iter())
			.filter(|pending| !pending.unsettled)
			.map(|pending| PlaceChange {
				path: pending.path.clone(),
				change: pending.change.clone(),
			})
			.collect();
		let listed = compare::folder_changes(&compared.folders_pending, &changes);
		changes.extend(listed);
		changes.sort_by(|a, b| a.path.cmp(&b.path));
		let mut behind = compared.behind;
		behind.extend(
			compared
				.pending
				.iter()
				.filter(|pending| pending.stale)
				.map(|pending| pending.path.clone()),
		);
		behind.extend(
			compared
				.folders_pending
				.iter()
				.filter(|folder| folder.stale)
				.map(|folder| format!("{}/", folder.path)),
		);
		Ok(PlaceStatus {
			folder,
			root,
			mode,
			changes,
			secret: compared
				.pending
				.iter()
				.filter(|pending| pending.secret && !pending.unsettled)
				.map(|pending| pending.path.clone())
				.collect(),
			sealed: {
				let folders = compared.layout.of_space(&state);
				let at = |path: &String| layout::on_disk(&folders, path);
				state.sealed.keys().map(at).collect()
			},
			behind: behind.into_iter().collect(),
			conflicts: compared.conflicts,
			skipped: compared
				.skipped
				.into_iter()
				.chain(compared.marked)
				.collect(),
			cut_short: self.cut_short(space, folder)?,
			read: compared.read,
			repositories: compared.repositories,
			linked: {
				let folders = compared.layout.of_space(&state);
				(state.linked.iter())
					.map(|(path, own)| (layout::on_disk(&folders, path), own.clone()))
					.collect()
			},
			clean,
			ignored,
			not_kept,
		})
	}

	/// Commits what changed in the copy of a folder on this device, or at the paths given: new
	/// files and links, new versions, moves, deletions and executable bits, in parts made one
	/// after another ([technical design: one entity per change]): a first that makes the commit's revision, with
	/// the message and how many parts there are, then a part for each entity it records,
	/// which names the revision. Every version is sealed into the store, whatever storage
	/// policies say. Returns nothing if nothing changed.
	///
	/// In a live place, every save is recorded by itself, so a commit records what is not yet,
	/// whatever paths it gives, as [`Library::keep_in_step`] does, and then names the state of
	/// the folder, with no parts; it returns nothing if nothing changed since the last one.
	///
	/// [technical design: one entity per change]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#62-one-entity-per-change
	///
	/// # Errors
	///
	/// Returns [`NodeError::PlaceStale`] if an update would bring something to a path it
	/// records, as another device's version, and [`NodeError::PlaceUnsettled`] if a conflict
	/// waits there for the person; [`NodeError::UnknownVersion`] if a copy was edited from a
	/// version this replica does not know, and [`NodeError::PlaceEmptied`] if every file of
	/// the folder is gone from its copy, unless the commit is forced;
	/// [`NodeError::NoPlaceHere`] if the folder has no place on this device, and
	/// [`NodeError::PlaceGone`] if its place is gone; [`NodeError::SecretsNeeded`] if a change
	/// of a secret file needs the secrets, locked or not set up, and the errors of setting up
	/// a shared space's secrets for its first secret file, such as [`NodeError::AdminsOnly`]
	/// or [`NodeError::SpaceSecretsElsewhere`], unless the commit leaves such changes;
	/// [`NodeError::AiAgentMayNot`] if the library acts as an AI client, as what the person has
	/// not committed is theirs; and an error if a file cannot be read or the changes saved.
	pub fn commit_place(
		&mut self,
		space: SpaceId,
		folder: EntityId,
		commit: &Commit<'_>,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<Committed, NodeError> {
		self.check_reads_saves()?;
		self.check_not_revoked(space)?;
		let _locked = self.lock_places()?;
		let Kept {
			directory, mode, ..
		} = self.kept_at(space, folder)?;
		self.install_standard(space, &PLACE_TYPES, wall_millis, rng)?;
		if mode.is_live() {
			let at = (folder, directory.as_path(), mode);
			return self.commit_live(space, at, commit, (wall_millis, rng));
		}
		let at = (folder, directory.as_path());
		self.commit_in(space, at, commit, None, (wall_millis, rng))
	}

	/// The secret files of a folder, and its ordinary files that a built-in name, or a
	/// `.nibsecret` file of this device's copy, matches: files committed before one did,
	/// which stay ordinary until a commit makes them secret.
	///
	/// # Errors
	///
	/// Returns [`NodeError::NotAFolder`] if `folder` is none, and an error if the space, the
	/// index or the copy cannot be read.
	pub fn folder_secrets(
		&self,
		space: SpaceId,
		folder: EntityId,
	) -> Result<FolderSecrets, NodeError> {
		let folder = self.check_folder(space, folder)?;
		let (state, rules) = match self.root_here(space, folder) {
			Ok(root) => {
				let index = self.index()?;
				let left_out = self.left_out(space, folder, &root, &index)?;
				let walked = walk::walk(&root, &left_out, &self.apart());
				let state = self.place_state(space, (folder, &root), Some(&index))?;
				(state, secrecy::Rules::of_copy(&walked.found))
			}
			Err(_) => (
				self.folder_state(space, folder)?,
				secrecy::Rules::built_in(),
			),
		};
		let mut listed = FolderSecrets {
			sealed: state.sealed.keys().cloned().collect(),
			..FolderSecrets::default()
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

	/// What purging the versions of an ordinary file that a commit made secret would take:
	/// the contents its versions held, current or past, that no other value holds as an
	/// ordinary file's, which [`Library::purge_made_secret`] purges; and those that another
	/// holds, which were never secret, and stay. A file that is not deleted, as one still in
	/// its folder, takes nothing.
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
			let stored = &self.space(space)?.stored;
			let state = stored.log().state();
			if !stored.is_gone(file)? {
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
	/// a commit made secret, as [`Library::would_purge_made_secret`] finds them, with what a
	/// photo among them said of itself, once the person agreed: the secret file at its path
	/// keeps its own sealed copy.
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
		if !made.purged.is_empty() {
			let storage = self.space(space)?.stored.log().state().storage();
			let mut said = Vec::new();
			for field in media::ABOUT_TAKING.iter().chain(&media::ABOUT_CONTENT) {
				said.extend(storage.of_field(file, field)?);
			}
			if !said.is_empty() {
				self.purge_statements(space, &said, (&[], false), wall_millis, rng)?;
			}
		}
		Ok(made)
	}

	/// Moves a file, a link or a folder with everything in it, on the disk and in the space at
	/// once, as one commit: from the path `from` in the place to `to`, which must be free, or
	/// spell `from` in other case. Nothing is replaced, not even what another program puts
	/// there meanwhile, but on a file system that cannot refuse to replace. Edits not
	/// committed move with the copy, and stay to commit. In a live place it makes no commit, as
	/// what is saved there is recorded by itself.
	///
	/// # Errors
	///
	/// Returns [`NodeError::NotInFolder`] if the space holds nothing at or under `from`,
	/// [`NodeError::UnsafePath`] if `to` is no path a folder may hold, would go through a link
	/// or names what cannot be written here, [`NodeError::PlaceTaken`] if something is at
	/// `to`, and an error if moving or saving fails.
	pub fn move_in_folder(
		&mut self,
		space: SpaceId,
		folder: EntityId,
		(from, to): (&str, &str),
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<Committed, NodeError> {
		self.check_not_revoked(space)?;
		let _locked = self.lock_places()?;
		let Kept {
			directory: root,
			mode,
			..
		} = self.kept_at(space, folder)?;
		if !is_safe_path(to) || !to.split('/').all(paths::fits_this_system) {
			return Err(NodeError::UnsafePath(to.to_owned()));
		}
		self.install_standard(space, &PLACE_TYPES, wall_millis, rng)?;
		let index = self.index()?;
		let purged = self.learn_purges(space, &index)?;
		let state = self.state_in_line(space, (folder, &root), &index, &purged)?;
		let compared = self.compare(space, (folder, &root), &state, &index, (&purged, false))?;
		self.take_compared(space, folder, &index, (&state, &compared))?;
		let entries = index.entries(folder)?;
		let layout = &compared.layout;
		let not_held = || NodeError::NotInFolder(from.to_owned());
		let held = layout.held_path(from).ok_or_else(not_held)?;
		// A folder that the place holds, or a file or a link.
		let is_folder = layout.folder_at(from).is_some();
		let entry = entries.get(&held).filter(|_| compared.found.contains(from));
		if from.is_empty() || (!is_folder && entry.is_none()) {
			return Err(not_held());
		}
		if to == from || layout::is_within(to, from) {
			return Err(NodeError::UnsafePath(to.to_owned()));
		}
		check_free(&state, layout, &entries, to)
			.map_err(|()| NodeError::PlaceTaken(root.join(to)))?;
		let apart = self.apart();
		let Located::Here(source) = located(&root, from, &apart) else {
			return Err(not_held());
		};
		self.check_copies_movable(space, (&root, folder, &index), (from, &held))?;
		// Where another device moved or deleted it, a pull comes first.
		let stayed = match entry {
			Some(entry) if !is_folder => state.at(entry.entity, &held),
			_ => state.folders.get(&held).is_some_and(|there| {
				layout
					.held
					.get(&held)
					.is_some_and(|held| held.entities.iter().any(|entity| there.contains(entity)))
			}),
		};
		if !stayed {
			return Err(NodeError::PlaceStale(vec![from.to_owned()]));
		}
		let copy = MovedCopy::moved(&root, source, (from, to), &apart)?;
		let (layout, mut folders) = layout.once_moved(&state, &root, (from, to));
		let change = Change::Moved { from: held.clone() };
		let mut files = Vec::new();
		match entry {
			Some(entry) if !is_folder => files.push(compare::Pending {
				held: Some(held),
				in_space: layout.space_path(&state, to),
				entity: Some(entry.entity),
				found: walk::look(&copy.target).ok(),
				base: Some(entry.version.clone()),
				heads: entry.heads.clone(),
				// Edits that are not committed stay so.
				alone: true,
				secret: state.is_secret(entry.entity),
				..compare::Pending::new(to.to_owned(), change)
			}),
			_ => folders.push(compare::PendingFolder {
				path: to.to_owned(),
				change: Change::Moved {
					from: format!("{held}/"),
				},
				held: Some(held),
				stale: false,
				on_disk: None,
			}),
		}
		let place = commit::Committing {
			folder,
			commit: &Commit::new(None),
			state: &state,
			layout: &layout,
			purged: &purged,
			read_at: compared.read_at,
			behind: compared.is_behind(),
			live: mode.is_live(),
		};
		// Saved all or none, as the copy is moved already.
		let takes = commit::Takes::moving(files, folders);
		let written =
			match self.save_taken(space, &place, (takes, None), &index, (wall_millis, rng)) {
				Ok(written) => written,
				Err(error) => {
					// The copy goes back where the space has it, unless something came there.
					copy.back();
					return Err(error);
				}
			};
		self.take_written(space, &place, written, &index)
	}
}

/// Tells which files and folders of a space are in some of its folders, at any depth, asking
/// of each folder once.
pub(super) struct KeptIn<'a> {
	open: &'a super::Space,
	top: EntityId,
	/// The folders that are such by their places on this device, and those that are none,
	/// whatever commits name them.
	here: BTreeSet<EntityId>,
	not: BTreeSet<EntityId>,
	/// Whether the folders that commits name count too.
	named: bool,
	/// What is known of each folder.
	known: BTreeMap<EntityId, bool>,
}

impl KeptIn<'_> {
	/// Whether a folder is one of them itself.
	pub(super) fn is_one(&self, folder: EntityId) -> Result<bool, NodeError> {
		if self.here.contains(&folder) {
			return Ok(true);
		}
		if !self.named || self.not.contains(&folder) {
			return Ok(false);
		}
		let state = self.open.stored.log().state();
		for member in state.merged(folder)? {
			let of = Value::Reference(member);
			if !self.open.stored.find(&REVISION_OF, &of)?.is_empty() {
				return Ok(true);
			}
		}
		Ok(false)
	}

	/// Whether `entity` is one of them, or in one.
	pub(super) fn holds(&mut self, entity: EntityId) -> Result<bool, NodeError> {
		let state = self.open.stored.log().state();
		let mut at = state.canonical(entity)?;
		let mut way = Vec::new();
		let mut holds = false;
		for depth in 0..nibkeep_files::DEEPEST {
			if let Some(&known) = self.known.get(&at) {
				holds = known;
				break;
			}
			// The first may be a file, which nothing is in.
			if depth > 0 {
				way.push(at);
			}
			if self.is_one(at)? {
				holds = true;
				break;
			}
			if at == self.top {
				break;
			}
			let home = state.last_written(at, &PARENT_FOLDER)?;
			at = match home.and_then(|home| home.value.as_reference()) {
				Some(home) => state.canonical(home)?,
				None => self.top,
			};
		}
		self.known
			.extend(way.into_iter().map(|folder| (folder, holds)));
		Ok(holds)
	}
}

/// A state, for a reader of what is current in many folders, that asks the state file each
/// thing but once.
pub(super) fn read_once<S: storage::Statements>(state: &State<S>) -> State<storage::Kept<'_, S>> {
	State::in_storage(storage::Kept::of_current(state.storage()))
}

/// Checks that nothing of a place, or of the space, is at the path `to` on the disk, or in the
/// way there, even where its copy is gone: one path holds one thing.
fn check_free(
	state: &FolderState,
	layout: &layout::Layout,
	entries: &BTreeMap<String, Entry>,
	to: &str,
) -> Result<(), ()> {
	let in_space = layout.space_path(state, to);
	let file_at = |path: &str| state.by_path.contains_key(path) || state.sealed.contains_key(path);
	let mut taken = file_at(&in_space)
		|| state.folders.contains_key(&in_space)
		|| (state.repositories.values()).any(|recorded| recorded.path == in_space)
		|| (layout.held_path(to))
			.is_some_and(|held| entries.contains_key(&held) || layout.held.contains_key(&held));
	let mut above = split(&in_space).0;
	while !above.is_empty() {
		taken |= file_at(above);
		above = split(above).0;
	}
	if taken { Err(()) } else { Ok(()) }
}

impl Library {
	/// Checks that what is at or under `from` in a place's copy, held at `held`, may move: no
	/// copy that NibKeep wrote there for other reasons, as a checkout, which is recorded by its
	/// path, which a move would leave behind; and no conflict, which is kept by its path too.
	fn check_copies_movable(
		&self,
		space: SpaceId,
		(root, folder, index): (&Path, EntityId, &Index),
		(from, held): (&str, &str),
	) -> Result<(), NodeError> {
		let left_out = self.left_out(space, folder, root, index)?;
		let mut others = left_out.iter();
		if others.any(|path| layout::is_at_or_within(path, from)) {
			return Err(NodeError::HoldsOtherCopies(from.to_owned()));
		}
		let unsettled: Vec<String> = index
			.conflicts(folder)?
			.into_keys()
			.filter(|path| layout::is_at_or_within(path, held))
			.collect();
		if !unsettled.is_empty() {
			return Err(NodeError::PlaceUnsettled(unsettled));
		}
		Ok(())
	}

	/// The folder at `at` as the file system resolves it, if it may become a place: a folder,
	/// in no place on this device and holding none, and holding no Git repository.
	fn checked_new_root(&self, folder: &Path) -> Result<PathBuf, NodeError> {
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
			return Err(NodeError::NoPlaceAllowed(root));
		}
		for &any in self.spaces.keys() {
			for other in self.roots_here(any)?.values() {
				if root.starts_with(other) || other.starts_with(&root) {
					return Err(NodeError::PlaceInPlace(root));
				}
			}
		}
		if fs::symlink_metadata(root.join(".git")).is_ok() || walk::is_bare(&root) {
			return Err(NodeError::GitRepositoryHere(root));
		}
		Ok(root)
	}

	/// The record of a new place of the folder `folder`, at `root` on this device, of the mode
	/// `mode`, as the index keeps it, and the operations that make it.
	fn new_place(
		&self,
		space: SpaceId,
		(folder, mode): (EntityId, PlaceMode),
		root: &Path,
		rng: &mut impl CryptoRng,
	) -> Result<(Kept, Vec<nibkeep_model::Operation>), NodeError> {
		let path = Value::Text(root.to_string_lossy().into_owned());
		let (place, operations) = self.new_entity(
			space,
			&[FOLDER_PLACE],
			vec![
				NewValue::new(PLACE_OF, Value::Reference(folder)),
				NewValue::new(ON_DEVICE, Value::Reference(self.info.device)),
				NewValue::new(PATH, path),
				NewValue::new(PLACE_MODE, Value::Text(mode.code().to_owned())),
			],
			rng,
		)?;
		let kept = Kept {
			place,
			directory: root.to_path_buf(),
			mode,
		};
		self.index()?.about_to_place(space, folder, &kept)?;
		Ok((kept, operations))
	}

	/// The folders of a space that commits name, or that have a place on this device.
	pub(super) fn committed_folders(
		&self,
		space: SpaceId,
	) -> Result<BTreeSet<EntityId>, NodeError> {
		let state = self.space(space)?.stored.log().state();
		let mut folders: BTreeSet<EntityId> = self.roots_here(space)?.into_keys().collect();
		let mut named = BTreeSet::from([top(space)]);
		for recorded in state.storage().typed(&FOLDER)? {
			named.insert(recorded.statement.entity);
		}
		for folder in named {
			if state.storage().is_referred_to_in(folder, &REVISION_OF)? {
				let folder = state.canonical(folder)?;
				if folder == top(space) || state.types(folder)?.contains(&FOLDER) {
					folders.insert(folder);
				}
			}
		}
		Ok(folders)
	}

	/// Which files and folders of a space are in a folder kept by commits, where each file is
	/// the one at its path, whatever its content: one that has a place by commits on this
	/// device, or that a commit names and that has no live place here.
	pub(super) fn kept_by_commits(&self, space: SpaceId) -> Result<KeptIn<'_>, NodeError> {
		let places = self.places_here(space)?;
		let (live, here) = (places.into_iter())
			.map(|(folder, kept)| (kept.mode.is_live(), folder))
			.partition::<Vec<_>, _>(|(is_live, _)| *is_live);
		let folders =
			|of: Vec<(bool, EntityId)>| of.into_iter().map(|(_, folder)| folder).collect();
		Ok(KeptIn {
			open: self.space(space)?,
			top: top(space),
			here: folders(here),
			not: folders(live),
			named: true,
			known: BTreeMap::new(),
		})
	}

	/// Which files and folders of a space are in a folder whose files this device keeps
	/// whatever their size: one that has a place here, but for a place on demand, whose files
	/// take no space unless the person says so.
	pub(super) fn kept_here(&self, space: SpaceId) -> Result<KeptIn<'_>, NodeError> {
		let places = self.places_here(space)?;
		Ok(KeptIn {
			open: self.space(space)?,
			top: top(space),
			here: (places.into_iter())
				.filter(|(_, kept)| kept.mode != PlaceMode::OnDemand)
				.map(|(folder, _)| folder)
				.collect(),
			not: BTreeSet::new(),
			named: false,
			known: BTreeMap::new(),
		})
	}

	/// Where the folders of a space that have a place on this device are, by folder.
	pub(super) fn roots_here(
		&self,
		space: SpaceId,
	) -> Result<BTreeMap<EntityId, PathBuf>, NodeError> {
		let places = self.places_here(space)?;
		Ok(places
			.into_iter()
			.map(|(folder, kept)| (folder, kept.directory))
			.collect())
	}

	/// The places of a space on this device, by folder. A place counts only on the replica that
	/// recorded it, so that no other names this one's folders: as this replica's index lists
	/// it, or was about to as a program stopped, while neither the record nor the folder is
	/// deleted. A space whose places the index
	/// does not list yet, as after it was lost, is listed once, by the records for this device
	/// whose values this replica stated itself, all of them ([`Library::is_own_word`]).
	pub(super) fn places_here(
		&self,
		space: SpaceId,
	) -> Result<BTreeMap<EntityId, Kept>, NodeError> {
		let open = self.space(space)?;
		let state = open.stored.log().state();
		let alive =
			|entity: EntityId| -> Result<bool, NodeError> { Ok(!open.stored.is_gone(entity)?) };
		let mut places = BTreeMap::new();
		let (has_index, recorded, placing, is_listed) = self.with_noted(|index| {
			Ok(match index {
				Some(index) => (
					true,
					index.places(space)?,
					index.placing(space)?,
					index.lists(space, Listed::Places)?,
				),
				None => (false, BTreeMap::new(), BTreeMap::new(), false),
			})
		})?;
		for (folder, kept) in recorded {
			// A viewer's record counts nowhere, so none is asked for.
			if alive(kept.place)? && alive(folder)? {
				places.insert(state.canonical(folder)?, kept);
			}
		}
		let mut found = Vec::new();
		for (folder, mut kept) in placing {
			let is_recorded = !state.current(kept.place, &PATH)?.is_empty();
			let folder = state.canonical(folder)?;
			if is_recorded && alive(kept.place)? && alive(folder)? && !places.contains_key(&folder)
			{
				kept.mode = self.mode_said(space, kept.place)?.unwrap_or(kept.mode);
				found.push((folder, kept.clone()));
				places.insert(folder, kept);
			}
		}
		if is_listed && found.is_empty() {
			return Ok(places);
		}
		let stated = if is_listed {
			Vec::new()
		} else {
			(open.stored).find(&ON_DEVICE, &Value::Reference(self.info.device))?
		};
		for place in stated {
			let place = state.canonical(place)?;
			if state.is_deleted(place)? || !state.types(place)?.contains(&FOLDER_PLACE) {
				continue;
			}
			let mut values = BTreeMap::new();
			let mut own = true;
			for field in [&PLACE_OF, &ON_DEVICE, &PATH] {
				let mut current = state.current(place, field)?;
				current.sort_by_key(|statement| statement.id);
				for statement in &current {
					own &= self.is_own_word(space, statement.id)?;
				}
				let first = current.first().map(|statement| statement.value.clone());
				values.insert(field.clone(), first);
			}
			let (true, Some(Some(Value::Reference(folder))), Some(Some(Value::Text(path)))) =
				(own, values.remove(&PLACE_OF), values.remove(&PATH))
			else {
				continue;
			};
			let folder = state.canonical(folder)?;
			if alive(folder)? && !places.contains_key(&folder) {
				let kept = Kept {
					place,
					directory: PathBuf::from(path),
					mode: self.mode_said(space, place)?.unwrap_or_default(),
				};
				found.push((folder, kept.clone()));
				places.insert(folder, kept);
			}
		}
		// What a batch records is not saved yet. A list that cannot be written now is made
		// again the next time.
		if !open.stored.in_batch() && (has_index || !found.is_empty()) {
			let _ = (self.index()).and_then(|index| index.list_places(space, &found));
		}
		Ok(places)
	}

	/// Whether `folder` is in a place on this device, of any space.
	pub(crate) fn in_any_place(&self, folder: &Path) -> Result<bool, NodeError> {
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

	/// A folder of a space, as the entity it is now; [`NodeError::NotAFolder`] if it is none.
	pub(super) fn check_folder(
		&self,
		space: SpaceId,
		folder: EntityId,
	) -> Result<EntityId, NodeError> {
		let stored = &self.space(space)?.stored;
		let state = stored.log().state();
		let folder = state.canonical(folder)?;
		let is_folder = folder == top(space) || state.types(folder)?.contains(&FOLDER);
		if !is_folder || stored.is_gone(folder)? {
			return Err(NodeError::NotAFolder(folder.to_string()));
		}
		Ok(folder)
	}

	/// The place of a folder on this device, which must be there: one that is gone, as when it
	/// moved, is never taken for one whose files were all deleted.
	fn root_here(&self, space: SpaceId, folder: EntityId) -> Result<PathBuf, NodeError> {
		Ok(self.kept_at(space, folder)?.directory)
	}

	/// The place of a folder on this device, as [`Library::root_here`] says, with its mode.
	fn kept_at(&self, space: SpaceId, folder: EntityId) -> Result<Kept, NodeError> {
		let folder = self.space(space)?.stored.log().state().canonical(folder)?;
		let kept = self
			.places_here(space)?
			.remove(&folder)
			.ok_or_else(|| NodeError::NoPlaceHere(folder.to_string()))?;
		// An index that was lost learns of the place again.
		let index = self.index()?;
		if index.places(space)?.get(&folder) != Some(&kept) {
			index.keep_place(space, folder, &kept)?;
		}
		if !fs::symlink_metadata(&kept.directory).is_ok_and(|metadata| metadata.is_dir()) {
			return Err(NodeError::PlaceGone(kept.directory));
		}
		if kept.mode == PlaceMode::OnDemand && !on_demand::is_possible_in(&kept.directory) {
			return Err(NodeError::NotOnDemand(kept.directory));
		}
		Ok(kept)
	}

	/// Whether a value of a field of `entity` is one of a file, which merges as versions of
	/// files do, rather than as other values.
	pub(crate) fn is_file_value<S: nibkeep_model::storage::Statements>(
		state: &State<S>,
		entity: EntityId,
		field: &FieldName,
	) -> Result<bool, NodeError>
	where
		NodeError: From<S::Error>,
	{
		if !FILE_FIELDS.contains(field) {
			return Ok(false);
		}
		let types = state.types(entity)?;
		Ok([FILE, SECRET_FILE, SYMBOLIC_LINK]
			.iter()
			.any(|kind| types.contains(kind)))
	}

	/// What clashes of the files and links of a space: of `candidates`, files with several
	/// versions, those that do not merge; and of the places on this device, the files at one
	/// path whose contents differ, which are one after another beside each other elsewhere.
	/// Merges that a place's copy holds are taken from its index rather than made again. Each
	/// clash is the file, the field whose values clash, of its content or target, or else its
	/// name, and the first of their statements. Files at one path are told once, by the path's
	/// own file.
	pub(crate) fn place_clashes(
		&self,
		space: SpaceId,
		candidates: &[EntityId],
	) -> Result<Vec<(EntityId, FieldName, StatementId)>, NodeError> {
		// Without the index, as where it cannot be opened now, merges are made again.
		let index = self.index_if_any().ok().flatten();
		let mut entries = Vec::new();
		for folder in self.roots_here(space)?.into_keys() {
			if let Some(index) = &index {
				entries.push((folder, index.entries(folder)?));
			}
		}
		let open = self.space(space)?;
		open.stored.reading(|stored| {
			let state = stored.log().state();
			let mut told = BTreeSet::new();
			let mut clashes = Vec::new();
			let mut tell = |read: &FolderState, entity: EntityId| -> Result<(), NodeError> {
				if !told.contains(&entity)
					&& let Some((field, first)) = clash_of(state, read, entity)?
				{
					told.insert(entity);
					clashes.push((entity, field, first));
				}
				Ok(())
			};
			let mut known: BTreeMap<EntityId, Entry> = BTreeMap::new();
			for (folder, entries) in entries {
				let reading = self.reading_folders(space)?.knowing(&entries);
				let read = read_state(state, folder, &reading)?;
				for path in &read.competing {
					if let Some(current) = read.by_path.get(path) {
						for entity in read.beside(current.entity) {
							tell(&read, entity)?;
						}
					}
				}
				known.extend(entries.into_values().map(|entry| (entry.entity, entry)));
			}
			for &entity in candidates {
				let entity = state.canonical(entity)?;
				if open.stored.is_gone(entity)? {
					continue;
				}
				let entries = (known.get(&entity).cloned())
					.map(|entry| (String::new(), entry))
					.into_iter()
					.collect();
				let reading = self.reading_folders(space)?.knowing(&entries);
				if let Some(read) = state::read_alone(state, entity, &reading)? {
					tell(&read, entity)?;
				}
			}
			Ok(clashes)
		})
	}

	/// The index of this replica's copies of folders. One that is damaged is deleted and made
	/// again, as all that it holds is derived.
	pub(crate) fn index(&self) -> Result<Index, NodeError> {
		let key = self.derived_key(INDEX_CONTEXT);
		let open = || Index::open(self.directory(), &key);
		match open() {
			Err(error) if Index::is_damage(&error) => {}
			opened => return opened,
		}
		// One that another program made again does not read either, while the old one is open.
		self.close_noted();
		match open() {
			Err(error) if Index::is_damage(&error) => {}
			opened => return opened,
		}
		let path = self.directory().join(index::INDEX);
		Index::delete(self.directory()).map_err(NodeError::file(&path))?;
		open()
	}

	/// The index of this replica's copies of folders, if it has one, as a replica that holds
	/// no copy, such as an AI agent's, has not.
	pub(crate) fn index_if_any(&self) -> Result<Option<Index>, NodeError> {
		if fs::symlink_metadata(self.directory().join(index::INDEX)).is_err() {
			return Ok(None);
		}
		self.index().map(Some)
	}

	/// The name of the device whose replica made a statement, as the personal space names
	/// it, if it says.
	fn device_name_of(&self, space: SpaceId, statement: StatementId) -> Option<String> {
		self.device_name_in(space, self.personal_space(), statement)
	}

	/// The name of the device whose replica made a statement of `space`, as the space `roster`
	/// names it, if it says. Each space records a replica and its device apart, under IDs
	/// derived for it: the personal space every replica of the user's, a shared space those
	/// of its members.
	fn device_name_in(
		&self,
		space: SpaceId,
		roster: SpaceId,
		statement: StatementId,
	) -> Option<String> {
		let named = || -> Result<Option<String>, NodeError> {
			let Some(key) = self.space(space)?.stored.log().author_of(statement)? else {
				return Ok(None);
			};
			let replica = nibkeep_governance::replica_record(roster, key);
			let state = self.space(roster)?.stored.log().state();
			let device = state
				.current(replica, &nibkeep_governance::ON_DEVICE)?
				.into_iter()
				.find_map(|statement| statement.value.as_reference());
			match device {
				Some(device) => self.name(roster, device),
				None => Ok(None),
			}
		};
		named().ok().flatten()
	}

	/// Takes the lock of this replica's folders if no other program holds it, until what it
	/// returns is dropped; `None` if another holds it.
	fn try_lock_places(&self) -> Result<Option<LockFile>, NodeError> {
		let path = self.directory().join(LOCK);
		let file = File::options()
			.create(true)
			.truncate(false)
			.write(true)
			.open(&path)
			.map(LockFile::new)
			.map_err(NodeError::file(&path))?;
		match file.try_lock() {
			Ok(()) => Ok(Some(file)),
			Err(std::fs::TryLockError::WouldBlock) => Ok(None),
			Err(std::fs::TryLockError::Error(error)) => Err(NodeError::file(&path)(error)),
		}
	}

	/// Takes the lock of this replica's folders as [`Library::try_lock_places`] does, but waits
	/// up to `most` for the program that holds it.
	fn lock_places_within(&self, most: Duration) -> Result<Option<LockFile>, NodeError> {
		let until = Instant::now() + most;
		loop {
			let locked = self.try_lock_places()?;
			if locked.is_some() || Instant::now() >= until {
				return Ok(locked);
			}
			std::thread::sleep(Duration::from_millis(20));
		}
	}

	/// Takes the lock of commits to this replica's folders, until what it returns is dropped.
	fn lock_places(&self) -> Result<LockFile, NodeError> {
		let path = self.directory().join(LOCK);
		let file = File::options()
			.create(true)
			.truncate(false)
			.write(true)
			.open(&path)
			.map(LockFile::new)
			.map_err(NodeError::file(&path))?;
		file.lock().map_err(NodeError::file(&path))?;
		Ok(file)
	}

	/// The files and links of a folder, as the library has them: branches of a file merged, and
	/// where they clash, the one in the statement with the smallest ID, the path listed among
	/// the competing. A path that no folder may hold, as a faulty or hostile replica could
	/// record, is left out, so that nothing is ever written there.
	fn folder_state(&self, space: SpaceId, folder: EntityId) -> Result<FolderState, NodeError> {
		let entries = match self.index_if_any()? {
			Some(index) => index.entries(folder)?,
			None => BTreeMap::new(),
		};
		self.folder_state_with(space, folder, (&entries, false), OwnPlaces::default())
	}

	/// What the place of a folder at `root` is to hold, as [`Library::folder_state`] reads the
	/// folder, but for what is in the folders with places of their own, to which it has links.
	fn place_state(
		&self,
		space: SpaceId,
		(folder, root): (EntityId, &Path),
		index: Option<&Index>,
	) -> Result<FolderState, NodeError> {
		let entries = match index {
			Some(index) => index.entries(folder)?,
			None => BTreeMap::new(),
		};
		let own_places = self.own_places(space, (folder, Some(root)), index)?;
		self.folder_state_with(space, folder, (&entries, false), own_places)
	}

	/// What the place of a folder is to hold, as [`Library::place_state`] reads it, but for the
	/// texts of the merges that this replica's copy holds, as its index says, which are not made
	/// again: what a status and a commit need.
	fn folder_state_known(
		&self,
		space: SpaceId,
		folder: EntityId,
		index: &Index,
	) -> Result<FolderState, NodeError> {
		let own_places = self.own_places(space, (folder, None), Some(index))?;
		self.folder_state_with(space, folder, (&index.entries(folder)?, true), own_places)
	}

	fn folder_state_with(
		&self,
		space: SpaceId,
		folder: EntityId,
		(entries, known): (&BTreeMap<String, Entry>, bool),
		own_places: OwnPlaces,
	) -> Result<FolderState, NodeError> {
		let open = self.space(space)?;
		let mut read = open.stored.reading(|stored| {
			let state = stored.log().state();
			let mut reading = self.reading_folders(space)?;
			reading.own_places = own_places;
			if known {
				reading = reading.knowing(entries);
			}
			let without = unsettled(&reading.changes)?.not_shown()?;
			let mut read = if without.is_empty() {
				read_state(&read_once(state), folder, &reading)?
			} else {
				// Nothing shows of a commit whose parts have not all arrived.
				let state = State::in_storage(storage::Kept::of_all(state.storage()));
				let whole = read_state(&state, folder, &reading)?;
				let holds = |change: ChangeId| Ok(!without.contains(&change));
				let shown = State::in_storage(View::new(&state, &reading.changes, holds));
				let mut read = read_state(&shown, folder, &reading)?;
				read.awaited = state::awaited(&whole, &read);
				read
			};
			read.read_up_to = stored.log().heads()?;
			Ok::<_, NodeError>(read)
		})?;
		if !read.sealed.is_empty() {
			read.fill_sealed(entries);
		}
		Ok(read)
	}

	/// What a folder with a place at `root` holds, as the library has it, once the place's copy
	/// and index are in line with what purges took away, and with what a commit or a pull did
	/// before something cut it short. The caller holds the lock of the places.
	fn state_in_line(
		&self,
		space: SpaceId,
		(folder, root): (EntityId, &Path),
		index: &Index,
		purged: &Purged,
	) -> Result<FolderState, NodeError> {
		self.state_in_line_from(space, (folder, root), index, (purged, None))
	}

	/// The state that [`Library::state_in_line`] returns, for a pass of a live place.
	fn state_in_line_from(
		&self,
		space: SpaceId,
		(folder, root): (EntityId, &Path),
		index: &Index,
		(purged, pacing): (&Purged, Option<&Pacing<'_>>),
	) -> Result<FolderState, NodeError> {
		let state = self.recalled_state(space, folder, index, pacing)?;
		if state.gone {
			return Err(NodeError::NoPlaceHere(folder.to_string()));
		}
		let settled = self.settle_place(space, (folder, root), index, (purged, &state))?;
		let followed = self.follow_cut_short(space, (folder, root), index, &state)?;
		if settled.is_empty() && !followed {
			return Ok(state);
		}
		self.folder_state_known(space, folder, index)
	}

	/// The state that [`Library::folder_state_known`] reads, but the one that the paces of a live
	/// place remember, if the library holds just what it held when that was read.
	fn recalled_state(
		&self,
		space: SpaceId,
		folder: EntityId,
		index: &Index,
		pacing: Option<&Pacing<'_>>,
	) -> Result<FolderState, NodeError> {
		if let Some(pacing) = pacing
			&& let Some(state) = pacing.recall(&self.basis(space, folder, index)?)
		{
			return Ok(state);
		}
		self.folder_state_known(space, folder, index)
	}

	/// Has the paces of a live place remember the state of its folder, for the next pass, or
	/// the next part of this one.
	fn remember_state(
		&self,
		space: SpaceId,
		folder: EntityId,
		state: FolderState,
		pacing: &Pacing<'_>,
	) -> Result<(), NodeError> {
		let basis = self.basis(space, folder, &self.index()?)?;
		if basis.heads.get(&space) == Some(&state.read_up_to)
			&& basis.own_places == state.own_places
		{
			pacing.remember(basis, state);
		}
		Ok(())
	}

	/// What the state of a folder is read from, as the library has it now.
	fn basis(&self, space: SpaceId, folder: EntityId, index: &Index) -> Result<Basis, NodeError> {
		let heads = (self.spaces.keys())
			.map(|&held| Ok((held, self.heads_of(held)?)))
			.collect::<Result<_, NodeError>>()?;
		Ok(Basis {
			folder,
			heads,
			unlocked: self.secrets_unlocked(space),
			own_places: self.own_places(space, (folder, None), Some(index))?,
		})
	}

	/// Takes into the index what comparing a place's copy found: copies that hold a version of
	/// the space, folders where they are, and what is no longer there. The saves that hold what
	/// those copies do are needed no longer.
	fn take_compared(
		&self,
		space: SpaceId,
		folder: EntityId,
		index: &Index,
		(state, compared): (&FolderState, &compare::Compared),
	) -> Result<(), NodeError> {
		index.take(
			folder,
			&Taking {
				removed: &compared.forgotten,
				set: &compared.refreshed,
				folders: Some(&compared.layout.held),
				..Taking::default()
			},
		)?;
		self.note_secrets(space, (folder, index), state, &compared.refreshed)?;
		self.note_became(folder, &compared.recorded);
		index.unmark(folder, &compared.unmarked)
	}

	/// Where the folders that a place holds are on the disk, as a walk of it finds them.
	fn layout_here(
		&self,
		space: SpaceId,
		(folder, root): (EntityId, &Path),
		state: &FolderState,
		index: &Index,
	) -> Result<layout::Layout, NodeError> {
		let apart = self.apart();
		let mut walked = walk::walk(root, &self.left_out(space, folder, root, index)?, &apart);
		let listings = Listings::apart(&apart);
		let there = (&mut walked.found, &mut walked.folders);
		let held = index.folders(folder)?;
		let links = own::take_links((root, &listings), (state, &held), there);
		compare::find_layout(
			(folder, root),
			state,
			index,
			(&walked.folders, &walked.found, &links),
			(&listings, &layout::Hashes::default()),
		)
	}

	/// What a place has taken in, with the last commit that this replica made of its folder,
	/// where a crash may have kept it from the index, or the index was lost.
	fn taken_in(
		&self,
		space: SpaceId,
		folder: EntityId,
		index: &Index,
	) -> Result<Taken, NodeError> {
		let mut taken = index.taken(folder)?;
		if taken == Taken::default() || index.was_recording(folder)? {
			let last = self.last_own_commit(space, folder)?;
			taken.commits.extend(last.map(|(change, _)| change));
		}
		Ok(taken)
	}

	/// The change of the last commit that this replica made of a folder, with its parts.
	fn last_own_commit(
		&self,
		space: SpaceId,
		folder: EntityId,
	) -> Result<Option<(ChangeId, BTreeSet<ChangeId>)>, NodeError> {
		let me = self.replica.signing.id();
		let reading = self.reading_folders(space)?;
		self.space(space)?.stored.reading(|stored| {
			let log = stored.log();
			let commits = Commits::read(log.state(), &reading.changes)?;
			for commit in commits.all().iter().rev() {
				let own = log
					.change(commit.change)?
					.is_some_and(|change| change.author() == me);
				if own && log.state().canonical(commit.of)? == folder {
					let parts = commits.parts(commit)?.into_iter().collect();
					return Ok(Some((commit.change, parts)));
				}
			}
			Ok(None)
		})
	}

	/// Records in the index which of the entries set are of secret files, with the sealed
	/// hashes of their content's secret blob keys, which the secrets tell while they are
	/// unlocked: what tells a purge of them while they are locked.
	fn note_secrets(
		&self,
		space: SpaceId,
		(folder, index): (EntityId, &Index),
		state: &FolderState,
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
		self.note_secret_versions(space, (folder, index), versions)
	}

	/// Records in the index versions of secret files, as [`Library::note_secrets`] does.
	fn note_secret_versions(
		&self,
		space: SpaceId,
		(folder, index): (EntityId, &Index),
		versions: impl IntoIterator<Item = (EntityId, Hash)>,
	) -> Result<(), NodeError> {
		let log = self.space(space)?.stored.log();
		for (entity, content) in versions {
			let sealed: BTreeSet<Hash> = (log.secret_blob_keys(&content))
				.map(|(sealed, _)| *sealed)
				.collect();
			index.note_secret(folder, (entity, content), &sealed)?;
		}
		Ok(())
	}

	/// The paths that NibKeep wrote into a place for other reasons, which commits
	/// leave out: the copies of checkouts on this device, and those the index marks.
	fn left_out(
		&self,
		space: SpaceId,
		folder: EntityId,
		root: &Path,
		index: &Index,
	) -> Result<BTreeSet<String>, NodeError> {
		let mut left_out: BTreeSet<String> = index.marked(folder)?.into_keys().collect();
		for checkout in self.checkouts(space)? {
			if let Ok(relative) = checkout.path.strip_prefix(root)
				&& let Ok(path) = paths::relative_path(relative)
			{
				left_out.insert(path);
			}
		}
		Ok(left_out)
	}

	/// The folders on the disk that a place never takes in: the library's own, whatever its
	/// name.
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
		let open = self.space(space)?;
		let log = open.stored.log();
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
		// One that is or was a secret file, whose sealed hashes this replica does not know.
		let mut was_secret = false;
		for id in state.storage().of_field(entity, &fields::TYPE)? {
			was_secret |= (state.statement(id)?)
				.is_some_and(|kind| kind.value.as_text() == Some(SECRET_FILE.as_str()));
		}
		if was_secret {
			return Ok(false);
		}
		if !(log.ordinary_blob_keys(&content, &open.keys)?).is_empty() {
			return Ok(false);
		}
		// Not by the file's versions, of which there may be thousands.
		let file = state.canonical(entity)?;
		for holding in state.storage().holding(&content)? {
			let statement = &holding.statement;
			if statement.field == CONTENT && state.canonical(statement.entity)? == file {
				return Ok(false);
			}
		}
		Ok(true)
	}

	/// How many changes and blobs of a space were purged, for telling whether a purge came
	/// since its folders' copies were last settled. A version that a recipe gave had no blob.
	fn purges_of(&self, space: SpaceId) -> Result<usize, NodeError> {
		let history = self.space(space)?.stored.log().history();
		let blobs = nibkeep_log::History::purged_blobs(history)?.len();
		Ok(blobs + nibkeep_log::History::purged_changes(history)?.len())
	}

	/// The contents that this replica learned were purged, having learned first, if a purge
	/// came since it last did, which of the contents of its folders' copies a purge took away.
	/// Purges name what they destroy by sealed hashes, so content is learned from the copies
	/// that held it, and from the purges made here.
	fn learn_purges(&self, space: SpaceId, index: &Index) -> Result<Purged, NodeError> {
		let count = self.purges_of(space)?;
		let roots = self.roots_here(space)?;
		let mut secret_versions = SecretVersions::new();
		for folder in roots.keys() {
			secret_versions.extend(index.secret_versions(*folder)?);
		}
		let came = index.settled(space)? != Some(count);
		if came {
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
			for folder in roots.keys() {
				for entry in index.entries(*folder)?.values() {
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
				for conflict in index.conflicts(*folder)?.values() {
					for source in &conflict.sources {
						learn(conflict.entity, *source, None)?;
					}
				}
			}
			index.add_purged(&learned)?;
			index.add_purged_secrets(&learned_secrets)?;
		}
		let purged = Purged {
			ordinary: index.purged()?,
			secret: index.purged_secrets()?,
			secret_versions,
		};
		// If a save that a purge takes cannot be deleted now, the next look tries again.
		if came && self.purge_saves(space, &purged).is_ok() {
			index.set_settled(space, count)?;
		}
		Ok(purged)
	}

	/// Whether a purge in a space may reach something that this replica keeps of its places: it
	/// has one, or saves of any.
	fn has_kept(&self, space: SpaceId) -> Result<bool, NodeError> {
		Ok(!self.roots_here(space)?.is_empty() || self.has_saves())
	}

	/// Records contents that a purge made here took away, of ordinary fields or of secret
	/// ones, so that no commit seals them again as such, wherever a copy of them is.
	pub(crate) fn note_purged(
		&self,
		space: SpaceId,
		(contents, secret): (&BTreeSet<Hash>, bool),
	) -> Result<(), NodeError> {
		if contents.is_empty() || !self.has_kept(space)? {
			return Ok(());
		}
		let _locked = self.lock_places()?;
		let index = self.index()?;
		if secret {
			index.add_purged_secrets(contents)
		} else {
			index.add_purged(contents)
		}
	}

	/// The copies of folders' files on this device whose version, as the index says, is one
	/// of `contents`, of secret files if `secret` says so and else of ordinary ones, and which
	/// are there, each with whether it was edited since, as its hash tells: what a purge of
	/// the content deletes, and what it keeps. A purge of one kind leaves the other.
	pub(crate) fn place_copies_holding(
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
		for (folder, root) in roots {
			let secret_versions = index.secret_versions(folder)?;
			let entries = index.entries(folder)?;
			let mut layout = None;
			for (path, entry) in entries {
				let Version::File { content, .. } = entry.version else {
					continue;
				};
				let holds = contents.contains(&content)
					|| entry.parts.iter().any(|part| contents.contains(part));
				if !holds || secret_versions.contains_key(&(entry.entity, content)) != secret {
					continue;
				}
				if layout.is_none() {
					let state = self.folder_state_known(space, folder, &index)?;
					layout = Some(self.layout_here(space, (folder, &root), &state, &index)?);
				}
				let path = layout
					.as_ref()
					.map_or(path.clone(), |layout| layout.disk(&path));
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

	/// Settles the copies of a space's folders on this device after purges, made here or
	/// received, as [`settle_place`] does each folder: only when a purge came since
	/// they were last settled, so that a sync that brings none costs nothing here, and only
	/// when no other program works on them, as a later status or commit settles them too.
	/// Returns the copies it deleted.
	pub(crate) fn settle_places_in(&self, space: SpaceId) -> Result<Vec<PathBuf>, NodeError> {
		let roots = self.roots_here(space)?;
		if !self.has_kept(space)? {
			return Ok(Vec::new());
		}
		let index = self.index()?;
		if index.settled(space)? == Some(self.purges_of(space)?) {
			return Ok(Vec::new());
		}
		let Some(_locked) = self.try_lock_places()? else {
			return Ok(Vec::new());
		};
		let purged = self.learn_purges(space, &index)?;
		let mut deleted = Vec::new();
		for (folder, root) in roots {
			if fs::symlink_metadata(&root).is_ok_and(|metadata| metadata.is_dir()) {
				let state = self.place_state(space, (folder, &root), Some(&index))?;
				let settling = (&purged, &state);
				deleted.extend(self.settle_place(space, (folder, &root), &index, settling)?);
			}
		}
		Ok(deleted)
	}

	/// Notes which commits of a space turned out to be whole, after a write or a sync, so that
	/// no later reading looks at their parts again. What fails is noted the next time.
	pub(crate) fn settle_commits(&mut self, space: SpaceId) {
		let whole = || {
			let open = self.space(space)?;
			let state = open.stored.log().state();
			let changes: LogChanges<'_> = open.stored.changes();
			let mut whole = Vec::new();
			for entity in state.storage().ordinary().unsettled()? {
				let commits = Commits::of(state, &changes, [entity])?;
				let mut all = true;
				for commit in commits.all() {
					all &= commits.has_all_parts(commit)?;
				}
				if all {
					whole.push(entity);
				}
			}
			Ok::<_, NodeError>(whole)
		};
		if let Ok(whole) = whole()
			&& let Some(open) = self.spaces.get_mut(&space)
		{
			let _ = open.stored.settle_commits(&whole);
		}
	}

	/// The commits of a folder that are not whole here: those with fewer parts here than they
	/// have, of which nothing shows until the rest arrives, or the person takes what did.
	fn cut_short(&self, space: SpaceId, folder: EntityId) -> Result<Vec<CutShort>, NodeError> {
		let reading = self.reading_folders(space)?;
		self.space(space)?.stored.reading(|stored| {
			let state = stored.log().state();
			let commits = unsettled(&reading.changes)?;
			let mut cut = Vec::new();
			for (commit, here) in commits.not_whole()? {
				if state.canonical(commit.of)? == folder {
					cut.push(CutShort {
						revision: commit.entity,
						parts: u64::try_from(commit.parts).unwrap_or(u64::MAX),
						made: u64::try_from(here).unwrap_or(u64::MAX),
					});
				}
			}
			Ok(cut)
		})
	}

	/// Settles the copy of a place after purges: deletes the copies whose version holds
	/// content in `purged`, where they are as they were written or committed, as their
	/// hashes tell, and takes that content out of the index, so that it no longer says what
	/// a purged file was; the content stays in the index's list of what was purged, so that
	/// no commit seals it again. An edited copy stays. A copy that cannot be reached, read or
	/// deleted keeps its entry, and is settled later. The caller holds the lock of the
	/// places. Returns the copies deleted.
	fn settle_place(
		&self,
		space: SpaceId,
		(folder, root): (EntityId, &Path),
		index: &Index,
		(purged, state): (&Purged, &FolderState),
	) -> Result<Vec<PathBuf>, NodeError> {
		let mut deleted = Vec::new();
		let mut removed = Vec::new();
		if purged.is_empty() {
			return Ok(deleted);
		}
		let entries = index.entries(folder)?;
		// The copies to settle: those whose entries hold purged content, of their kind, and
		// those at the folder's paths whose content is gone, which have none, as when their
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
		if !holding.is_empty() {
			let layout = self.layout_here(space, (folder, root), state, index)?;
			let apart = self.apart();
			for (path, content, secret) in holding {
				let at = layout.disk(&path);
				let (gone, copy) = settle_copy((root, &at, &apart), (content, secret), purged);
				if gone {
					removed.push(path);
				}
				deleted.extend(copy);
			}
			index.change(folder, &removed, &[])?;
		}
		// The stages made of purged content go, and their paths stay unsettled.
		for (path, mut conflict) in index.conflicts(folder)? {
			let purged = conflict
				.sources
				.iter()
				.any(|source| purged.contains(source, conflict.secret));
			if purged && !conflict.emptied {
				conflict.emptied = true;
				(conflict.base, conflict.ours, conflict.theirs) = (None, None, None);
				index.keep_conflict(folder, &path, &conflict)?;
			}
		}
		Ok(deleted)
	}
}

/// Settles the copy at a path after a purge, which holds `content`, secret or not, or if none
/// is known, whatever it holds; returns whether the index has nothing to say of it any more,
/// and the copy, if it was deleted.
fn settle_copy(
	(root, path, apart): (&Path, &str, &[PathBuf]),
	(content, secret): (Option<Hash>, bool),
	purged: &Purged,
) -> (bool, Option<PathBuf>) {
	let on_disk = match located(root, path, apart) {
		Located::Here(on_disk) => on_disk,
		Located::Absent => return (true, None),
		Located::Unknown(_) => return (false, None),
	};
	let Ok(at) = walk::look(&on_disk) else {
		return (false, None);
	};
	if at.kind != walk::FoundKind::File {
		// Not the purged content: a link, the person's own.
		return (true, None);
	}
	match walk::hash_found(&at) {
		Ok(found)
			if content.map_or(purged.contains(&found, secret), |content| found == content) =>
		{
			// Deleted only if it is still the file that was read, as a save made meanwhile
			// puts another in its place.
			if write::still_the_copy(&at) && fs::remove_file(&on_disk).is_ok() {
				super::checkouts::sync_folder_of(&on_disk);
				return (true, Some(on_disk));
			}
			(false, None)
		}
		Ok(_) => (true, None),
		Err(_) => (false, None),
	}
}

/// A copy that `nib mv` moved on the disk, until the space records it.
struct MovedCopy {
	source: PathBuf,
	target: PathBuf,
	/// Whether the move only spells its name in other case.
	respelled: bool,
}

impl MovedCopy {
	/// Moves the copy at `source`, the path `from` in the place `root`, to the path `to`, and
	/// saves the folders' entries: where nothing is, not even what another program puts there
	/// meanwhile, unless `to` spells `from` in other case, and through no link.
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
			Blocked::Unsafe | Blocked::Unwritable => unsafe_path(),
		})?;
		if let Some(parent) = target.parent() {
			write::make_folders(parent).map_err(NodeError::file(parent))?;
			// What made the folders may have raced a link into them.
			if place_for_new(root, to, apart).as_ref() != Ok(&target) {
				return Err(unsafe_path());
			}
		}
		rename_new_soon(&source, &target).map_err(|error| match error.kind() {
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
	/// Puts the index in line with what a pull, a revert or a commit did to the copy of a place
	/// before something cut it short, as a crash, which it had not recorded yet, so that
	/// nothing it did looks like a change made here: a copy that holds the version of a secret
	/// file that a pull noted it was about to write is recorded as written, which with
	/// the secrets locked nothing else tells; and a file whose version this replica's last
	/// commit recorded, which the index has otherwise, takes that version, and its copy is
	/// read again, as the person may have edited it since. What a comparison tells by itself,
	/// such as where files and folders went, it leaves to that. Returns whether it changed the
	/// index. The caller holds the lock of the places.
	fn follow_cut_short(
		&self,
		space: SpaceId,
		(folder, root): (EntityId, &Path),
		index: &Index,
		state: &FolderState,
	) -> Result<bool, NodeError> {
		let apart = self.apart();
		let writing = index.writing(folder)?;
		let was_recording = index.was_recording(folder)?;
		if writing.is_empty() && !was_recording {
			return Ok(false);
		}
		let layout = self.layout_here(space, (folder, root), state, index)?;
		// The folders that were moved may be held elsewhere now.
		let entries = index.entries(folder)?;
		// Before anything is read: a copy changed after this is read again.
		let read_at = walk::nanos(std::time::SystemTime::now()).unwrap_or(0);
		let listings = Listings::apart(&apart);
		let at = |held: &str| located_in(&listings, root, &layout.disk(held));
		// What a copy that holds the space's version builds on; of another version, not known.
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
				number: walk::Number::of(&on_disk),
				heads: seen(entity, version),
				parts: state.parts_of(entity),
				arrivals: Arrivals::default(),
			})
		};
		let mut removed: Vec<String> = Vec::new();
		let mut set: BTreeMap<String, Entry> = BTreeMap::new();
		for (path, entity, version) in &writing {
			let recorded = (entries.get(path))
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
					.filter(|(from, entry)| {
						entry.entity == *entity && *from != path && at(from) == Located::Absent
					})
					.map(|(from, _)| from.clone()),
			);
			set.insert(path.clone(), written);
		}
		if was_recording {
			// What the commit recorded of a copy that changed since its entry: only such a
			// copy can hold it.
			let changed = |path: &str, entry: Option<&Entry>| match (at(path), entry) {
				(Located::Here(on_disk), Some(entry)) => walk::look(&on_disk)
					.is_ok_and(|found| !entry.untouched(found.size, found.modified)),
				(Located::Here(_), None) => index.knows(folder).unwrap_or(false),
				(Located::Absent, Some(_)) => true,
				_ => false,
			};
			for (path, entity, version) in self.committed_here(space, folder, &entries, state)? {
				let entry = entries.get(&path);
				if set.contains_key(&path) || !changed(&path, entry) {
					continue;
				}
				// Read again, as what the copy holds now the index cannot tell.
				let entry = Entry {
					entity,
					heads: seen(entity, &version),
					parts: state.parts_of(entity),
					version,
					size: 0,
					modified: None,
					read_at,
					number: entry.and_then(|entry| entry.number),
					arrivals: Arrivals::default(),
				};
				set.insert(path, entry);
			}
		}
		let set: Vec<(String, Entry)> = set.into_iter().collect();
		let taken = self.taken_in(space, folder, index)?;
		index.take(
			folder,
			&Taking {
				removed: &removed,
				set: &set,
				taken: was_recording.then_some(&taken),
				..Taking::default()
			},
		)?;
		// Which of them are secret files, as the pull or the commit would have noted.
		self.note_secrets(space, (folder, index), state, &set)?;
		if !writing.is_empty() {
			index.forget_writing(folder)?;
		}
		Ok(true)
	}

	/// The files and links of a folder whose version this replica's last commit of it recorded,
	/// and nothing since, which the index has otherwise, or not at all: each with its version,
	/// and its held path, or where it has none, its path in the space. Files whose versions
	/// compete are left out.
	fn committed_here(
		&self,
		space: SpaceId,
		folder: EntityId,
		entries: &BTreeMap<String, Entry>,
		state: &FolderState,
	) -> Result<Vec<(String, EntityId, Version)>, NodeError> {
		let Some((_, parts)) = self.last_own_commit(space, folder)? else {
			return Ok(Vec::new());
		};
		let indexed: BTreeMap<EntityId, (&String, &Entry)> = entries
			.iter()
			.map(|(path, entry)| (entry.entity, (path, entry)))
			.collect();
		let recorded = self.space(space)?.stored.log().state().storage();
		let mut own = Vec::new();
		for (&entity, path) in &state.by_entity {
			if state.competing.contains(path) || state.branched.contains_key(&entity) {
				continue;
			}
			let Some(version) = state.own.get(&entity).cloned().flatten() else {
				continue;
			};
			let held = indexed.get(&entity);
			if held.is_some_and(|(_, entry)| entry.version == version) {
				continue;
			}
			let mut by_commit = false;
			for head in state.all_heads(entity) {
				by_commit |= (recorded.get(head)?)
					.and_then(|recorded| recorded.change)
					.is_some_and(|change| parts.contains(&ChangeId::from_hash(change)));
			}
			if by_commit {
				let path = held.map_or(path, |(held, _)| held).clone();
				own.push((path, entity, version));
			}
		}
		Ok(own)
	}
}

/// What this replica learned was purged of the contents of its folders' copies: of ordinary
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

/// A folder as the file system resolves it, without Windows' prefix of long paths.
fn resolved(folder: &Path) -> Option<PathBuf> {
	fs::canonicalize(folder).ok().map(super::files::plain)
}

/// The path in the place `root` of what is at `path`, a full path, whether or not it is there:
/// its folder as the file system resolves the part of it that is there, and the rest as
/// written, relative to the root; empty for the root itself.
///
/// # Errors
///
/// Returns [`NodeError::NotInFolder`] if the path is not in the place's folder, and
/// [`NodeError::UnsafePath`] if it is no path a folder may hold.
pub fn path_in_place(root: &Path, path: &Path) -> Result<String, NodeError> {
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
				.ok_or_else(|| NodeError::NotInFolder(shown()))?,
		);
		existing = existing
			.parent()
			.ok_or_else(|| NodeError::NotInFolder(shown()))?;
	};
	let mut full = resolved;
	full.extend(rest.iter().rev());
	let relative = full
		.strip_prefix(root)
		.map_err(|_| NodeError::NotInFolder(shown()))?;
	if relative.as_os_str().is_empty() {
		return Ok(String::new());
	}
	paths::relative_path(relative).map_err(|_| NodeError::UnsafePath(shown()))
}

/// The commits of a space that are not known to be whole, among them all that are not.
fn unsettled<'a>(changes: &'a LogChanges<'_>) -> Result<Commits<'a, LogChanges<'a>>, NodeError> {
	let state = changes.log().state();
	Commits::of(state, changes, state.storage().ordinary().unsettled()?)
}

#[cfg(test)]
mod tests {
	use std::fs;
	use std::path::PathBuf;

	use nibkeep_crypto::PassphraseParams;
	use nibkeep_testkit::TestRng;

	use super::PlaceMode;
	use super::index::Listed;
	use crate::{Commit, Library, NewLibrary, NewProtection, Unlocker};

	const NOW: u64 = 1_790_000_000_000;

	/// How much a status, a pull and a commit read of the state, in SQLite's steps, does not
	/// depend on how many commits came before, nor on how many versions a file had. A commit
	/// reads the recipes since a version was sealed whole last, so the most of 20 commits
	/// counts.
	#[test]
	fn everyday_actions_read_none_of_the_commits_before() {
		let mut rng = TestRng::new("many commits");
		let directory = nibkeep_testkit::empty_directory(
			std::env::temp_dir(),
			&format!("nibkeep-many-commits-{}", std::process::id()),
		);
		let passphrase = PassphraseParams::new(64, 1, 1).expect("valid");
		let protection = NewProtection::Passphrase("correct horse", passphrase);
		let new = NewLibrary::new("Ada", "laptop", "nib");
		let library = directory.join("library");
		let mut library =
			Library::create(&library, &new, &protection, NOW, &mut rng).expect("creates");
		let personal = library.personal_space();
		let root = directory.join("folder");
		fs::create_dir_all(root.join("docs")).expect("makes a folder");
		fs::write(root.join("docs/notes.md"), "notes\n").expect("writes");
		let folder = library
			.start_place(personal, &root, None, NOW, &mut rng)
			.expect("starts")
			.folder;
		let steps = |library: &Library| {
			let open = library.space(personal).expect("the space");
			open.stored.log().state().storage().ordinary().steps()
		};
		let mut read = Vec::new();
		for number in 1..=60_u64 {
			fs::write(root.join("docs/notes.md"), format!("notes {number}\n")).expect("writes");
			let mut counts = vec![steps(&library)];
			let status = library.place_status(personal, folder).expect("compares");
			assert_eq!(status.changes.len(), 1);
			counts.push(steps(&library));
			let at = NOW + number * 60_000;
			let committed = library
				.commit_place(personal, folder, &Commit::new(None), at, &mut rng)
				.expect("commits");
			assert_eq!(committed.parts, 1);
			counts.push(steps(&library));
			let pulled = library.update_place(personal, folder).expect("pulls");
			nibkeep_testkit::assert_empty!(pulled.written);
			counts.push(steps(&library));
			let took = |pair: &[u64]| pair[1] - pair[0];
			read.push(counts.windows(2).map(took).collect::<Vec<u64>>());
		}
		assert!(read[9].iter().all(|&steps| steps > 0));
		let most =
			|of: &[Vec<u64>]| [0, 1, 2].map(|action| of.iter().map(|took| took[action]).max());
		let (early, late) = (most(&read[9..29]), most(&read[39..59]));
		assert_eq!(late, early, "a status, a commit and a pull");
		drop(library);
		let _ = fs::remove_dir_all(&directory);
	}

	/// A place whose record is saved counts though the program stopped before the index had it,
	/// also if another program listed the space's places in between; one whose record was never
	/// saved does not.
	#[test]
	fn a_place_counts_from_its_record_on() {
		let mut rng = TestRng::new("place cut short");
		let directory = nibkeep_testkit::empty_directory(
			std::env::temp_dir(),
			&format!("nibkeep-place-cut-short-{}", std::process::id()),
		);
		let passphrase = PassphraseParams::new(64, 1, 1).expect("valid");
		let protection = NewProtection::Passphrase("correct horse", passphrase);
		let new = NewLibrary::new("Ada", "laptop", "nib");
		let at = directory.join("library");
		let mut library = Library::create(&at, &new, &protection, NOW, &mut rng).expect("creates");
		let personal = library.personal_space();
		let kept = directory.join("kept");
		fs::create_dir_all(&kept).expect("makes a folder");
		fs::write(kept.join("a.txt"), "a").expect("writes");
		let folder = (library.start_place(personal, &kept, None, NOW, &mut rng))
			.expect("starts")
			.folder;
		let index = library.index().expect("opens");
		index.forget_place(folder).expect("forgets");
		let root = directory.join("copy");
		let how = (folder, PlaceMode::Commits);
		let (_, operations) = (library.new_place(personal, how, &root, &mut rng)).expect("notes");
		let places = |library: &Library| -> Vec<PathBuf> {
			let places = library.places_here(personal).expect("reads");
			places.into_values().map(|kept| kept.directory).collect()
		};
		assert_eq!(places(&library), Vec::<PathBuf>::new(), "not recorded yet");
		let is_listed = index.lists(personal, Listed::Places).expect("reads");
		assert!(is_listed, "as another program that looked would have it");
		(library.commit(personal, operations, NOW, &mut rng)).expect("saves");
		drop((index, library));
		let unlocker = Unlocker::Passphrase("correct horse");
		let library = Library::open(&at, &unlocker).expect("opens");
		assert_eq!(places(&library), [root]);
		let index = library.index().expect("opens");
		assert_eq!(index.places(personal).expect("reads").len(), 1, "taken in");
		nibkeep_testkit::assert_empty!(index.placing(personal).expect("reads"));
		drop((index, library));
		let _ = fs::remove_dir_all(&directory);
	}
}
