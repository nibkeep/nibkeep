//! Diffs of a tree: the copy on this device against the tree, or two points of the tree's
//! history, file by file, with unified diffs of text and only which versions differ for the
//! rest ([technical design: trees]).
//!
//! [technical design: trees]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#15-trees

use std::collections::BTreeSet;
use std::io::Read;

use nibkeep_base::{EntityId, Hash, SpaceId};

use super::compare::{PendingFolder, folder_changes};
use super::history::{READ_LIMIT, TreePoint};
use super::index::Version;
use super::repositories::repositories_between;
use super::state::{folders_between, stayed};
use super::walk::open_found;
use super::{Change, GitRepository, TreeChange, TreeState};
use crate::NodeError;
use crate::library::Library;

/// How many of a file's first bytes tell whether it is text: as many as Git reads.
const TEXT_HEAD: usize = 8_000;

/// How many unchanged lines a diff shows around each change, unless asked for another
/// number: three, as Git and Mercurial show.
pub const DIFF_CONTEXT: usize = 3;

/// How one file, link, folder or Git repository of a tree differs between two points.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileDiff {
	/// Its path at the later point, or where it was, if it is gone then; of a folder with a
	/// `/` after it.
	pub path: String,
	/// What changed.
	pub change: Change,
	/// The unified diff of its text, if both versions are text that this device holds and
	/// they differ.
	pub patch: Option<String>,
	/// Whether a version is no text, so that only which versions differ is told.
	pub binary: bool,
	/// Whether it is a secret file, whose lines a diff shows only when asked for, with the
	/// secrets unlocked
	/// ([technical design: secrets in trees](https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#151-secrets-in-trees)).
	pub secret: bool,
	/// Whether it is a Git repository, whose text is what the tree records of it, a line
	/// each: its remotes, its branch, the remote that the branch follows, and its commit if
	/// it is pinned. What is in the repository is Git's, and no diff of a tree shows it.
	pub repository: bool,
}

/// What a diff shows of each file's lines.
#[derive(Clone, Copy)]
struct Shown {
	/// Whether the lines of secret files show, read with the secrets unlocked.
	secrets: bool,
	/// How many unchanged lines show around each change.
	context: usize,
}

/// What one side of a diff holds at a path.
enum Side<'a> {
	/// Nothing.
	Nothing,
	/// A version that the library holds.
	Version(&'a Version),
	/// The text of a merge of branches, which no blob holds.
	Text(&'a [u8]),
	/// The copy on the disk, as it was found.
	Copy(&'a super::walk::Found),
}

/// Adds what changed of folders to the diffs of what is in them, where these do not tell it.
fn add_folders(folders: &[PendingFolder], diffs: &mut Vec<FileDiff>) {
	let listed: Vec<TreeChange> = (diffs.iter())
		.map(|diff| TreeChange {
			path: diff.path.clone(),
			change: diff.change.clone(),
		})
		.collect();
	let changed = folder_changes(folders, &listed).into_iter();
	diffs.extend(changed.map(|changed| FileDiff {
		path: changed.path,
		change: changed.change,
		patch: None,
		binary: false,
		secret: false,
		repository: false,
	}));
}

impl Library {
	/// How a tree differs: with `between` given, from its first point to its second, as
	/// each is read ([`TreePoint`]); without, the copy on this device from the tree as the
	/// library has it now, what a commit would record. Files are paired by what they are,
	/// so that a move shows as one.
	///
	/// # Errors
	///
	/// Returns [`NodeError::NoRevision`] if a revision is not the tree's,
	/// [`NodeError::NoTreeHere`] if the copy is asked for and the tree has none here, and an
	/// error if the space or the copy cannot be read.
	pub fn tree_diff(
		&self,
		space: SpaceId,
		tree: EntityId,
		between: Option<(TreePoint, TreePoint)>,
	) -> Result<Vec<FileDiff>, NodeError> {
		self.tree_diff_with(space, tree, between, false)
	}

	/// How a tree differs, as [`Library::tree_diff`] tells it, with the lines of secret files
	/// too if `secrets` says so, which this device reads with the secrets unlocked; without,
	/// a secret file shows only that it changed.
	///
	/// # Errors
	///
	/// As [`Library::tree_diff`].
	pub fn tree_diff_with(
		&self,
		space: SpaceId,
		tree: EntityId,
		between: Option<(TreePoint, TreePoint)>,
		secrets: bool,
	) -> Result<Vec<FileDiff>, NodeError> {
		self.tree_diff_with_context(space, tree, between, (secrets, DIFF_CONTEXT))
	}

	/// How a tree differs, as [`Library::tree_diff_with`] tells it, with `context` unchanged
	/// lines around each change in place of [`DIFF_CONTEXT`]: none shows the changed lines
	/// alone, and as many as a file has show all of it.
	///
	/// # Errors
	///
	/// As [`Library::tree_diff`].
	pub fn tree_diff_with_context(
		&self,
		space: SpaceId,
		tree: EntityId,
		between: Option<(TreePoint, TreePoint)>,
		(secrets, context): (bool, usize),
	) -> Result<Vec<FileDiff>, NodeError> {
		let shown = Shown { secrets, context };
		let mut diffs = match between {
			Some((from, to)) => {
				let before = self.tree_state_at(space, tree, from)?;
				let after = self.tree_state_at(space, tree, to)?;
				self.diff_states(space, (&before, &after), shown)?
			}
			None => self.diff_copy(space, tree, shown)?.0,
		};
		diffs.sort_by(|a, b| a.path.cmp(&b.path));
		Ok(diffs)
	}

	/// How the copy of a tree on this device differs from the tree as the library has it
	/// now, as [`Library::tree_diff_with_context`] tells it, with its Git repositories too,
	/// which that one leaves out: `read` describes those in the folders found, for a program
	/// that asks Git only once the folder is walked.
	///
	/// # Errors
	///
	/// As [`Library::tree_diff`].
	pub fn tree_copy_diff(
		&self,
		space: SpaceId,
		tree: EntityId,
		(secrets, context): (bool, usize),
		read: &dyn Fn(&[String]) -> Vec<GitRepository>,
	) -> Result<Vec<FileDiff>, NodeError> {
		let (mut diffs, found) = self.diff_copy(space, tree, Shown { secrets, context })?;
		let changed = self.record_changes(space, tree, (&found, &read(&found)))?;
		diffs.extend(changed.into_iter().map(|changed| changed.diff(context)));
		diffs.sort_by(|a, b| a.path.cmp(&b.path));
		Ok(diffs)
	}

	/// What a revision changed, as `git show` shows a commit: from the tree as its author
	/// had it without its commit's parts to the tree with them, so that changes made
	/// meanwhile on other devices do not slip in. `None` if `revision` is no revision of a
	/// tree.
	///
	/// # Errors
	///
	/// Returns an error if the space cannot be read.
	pub fn revision_diff(
		&self,
		space: SpaceId,
		revision: EntityId,
		secrets: bool,
	) -> Result<Option<Vec<FileDiff>>, NodeError> {
		self.revision_diff_with_context(space, revision, (secrets, DIFF_CONTEXT))
	}

	/// What a revision changed, as [`Library::revision_diff`] tells it, with `context`
	/// unchanged lines around each change in place of [`DIFF_CONTEXT`].
	///
	/// # Errors
	///
	/// As [`Library::revision_diff`].
	pub fn revision_diff_with_context(
		&self,
		space: SpaceId,
		revision: EntityId,
		(secrets, context): (bool, usize),
	) -> Result<Option<Vec<FileDiff>>, NodeError> {
		let Some(tree) = self.tree_of_revision(space, revision)? else {
			return Ok(None);
		};
		let (after, before) = self.states_of_commit(space, tree, revision)?;
		let shown = Shown { secrets, context };
		let mut diffs = self.diff_states(space, (&before, &after), shown)?;
		diffs.sort_by(|a, b| a.path.cmp(&b.path));
		Ok(Some(diffs))
	}

	/// How the tree differs between two of its states.
	fn diff_states(
		&self,
		space: SpaceId,
		(before, after): (&TreeState, &TreeState),
		shown: Shown,
	) -> Result<Vec<FileDiff>, NodeError> {
		let entities: BTreeSet<EntityId> = before
			.by_entity
			.keys()
			.chain(after.by_entity.keys())
			.copied()
			.collect();
		let mut diffs = Vec::new();
		for entity in entities {
			let (path, change, old, new) =
				match (before.version_of(entity), after.version_of(entity)) {
					(None, Some((path, new))) => (path, Change::New, None, new),
					(Some((path, old)), None) => (path, Change::Deleted, old, None),
					(Some((from, old)), Some((path, new))) => {
						// One that went along in a folder is told by the folder.
						let change = if !stayed((before, &from), (after, &path)) {
							Change::Moved { from }
						} else if old == new {
							continue;
						} else {
							Change::Edited
						};
						(path, change, old, new)
					}
					(None, None) => continue,
				};
			let secret = before.is_secret(entity) || after.is_secret(entity);
			// With the secrets locked, a secret file's versions are known nowhere but in the
			// copy, which stands in for now alone: it is left out.
			if secret && !self.secrets_unlocked(space) {
				continue;
			}
			let old = old
				.as_ref()
				.map_or(Side::Nothing, |old| side_of(before, old));
			let new = new
				.as_ref()
				.map_or(Side::Nothing, |new| side_of(after, new));
			diffs.push(self.file_diff(space, (path, change), (&old, &new), (secret, shown))?);
		}
		let repositories = repositories_between(before, after).into_iter();
		diffs.extend(repositories.map(|changed| changed.diff(shown.context)));
		add_folders(&folders_between(before, after), &mut diffs);
		Ok(diffs)
	}

	/// How the copy of a tree on this device differs from the tree as the library has it,
	/// but for its Git repositories, whose folders it returns too.
	fn diff_copy(
		&self,
		space: SpaceId,
		tree: EntityId,
		shown: Shown,
	) -> Result<(Vec<FileDiff>, Vec<String>), NodeError> {
		let _locked = self.lock_trees()?;
		let root = self.root_here(space, tree)?;
		let index = self.index()?;
		let purged = self.learn_purges(space, &index)?;
		let state = self.tree_state(space, tree)?;
		let compared = self.compare(space, (tree, &root), &state, &index, (&purged, false))?;
		let mut diffs = Vec::new();
		for pending in &compared.pending {
			let base = pending.base.clone().or_else(|| {
				let entity = pending.entity?;
				state.own.get(&entity).cloned().flatten()
			});
			let old = match (&pending.change, &base) {
				(Change::New, _) | (_, None) => Side::Nothing,
				(_, Some(version)) => side_of(&state, version),
			};
			let new = match &pending.found {
				Some(found) => Side::Copy(found),
				None => Side::Nothing,
			};
			let path = pending.path.clone();
			let at = (path, pending.change.clone());
			diffs.push(self.file_diff(space, at, (&old, &new), (pending.secret, shown))?);
		}
		add_folders(&compared.folders_pending, &mut diffs);
		Ok((diffs, compared.repositories))
	}

	/// How one file differs between two sides; of a secret file, only that it changed unless
	/// `shown` asks for the lines of secret files.
	fn file_diff(
		&self,
		space: SpaceId,
		(path, change): (String, Change),
		(old, new): (&Side<'_>, &Side<'_>),
		(secret, shown): (bool, Shown),
	) -> Result<FileDiff, NodeError> {
		if secret && !shown.secrets {
			return Ok(FileDiff {
				path,
				change,
				patch: None,
				binary: false,
				secret,
				repository: false,
			});
		}
		let old_bytes = self.side_bytes(space, old, secret)?;
		let new_bytes = self.side_bytes(space, new, secret)?;
		let binary = [&old_bytes, &new_bytes]
			.iter()
			.any(|bytes| bytes.as_ref().is_some_and(|bytes| !is_text(bytes)));
		let unified = match (&old_bytes, &new_bytes) {
			(Some(old_bytes), Some(new_bytes)) if !binary && old_bytes != new_bytes => {
				let from = match &change {
					Change::Moved { from } => from.as_str(),
					_ => path.as_str(),
				};
				let old_text = String::from_utf8_lossy(old_bytes);
				let new_text = String::from_utf8_lossy(new_bytes);
				Some(nibkeep_merge::unified(
					&old_text,
					&new_text,
					shown.context,
					(&format!("a/{from}"), &format!("b/{path}")),
				))
			}
			_ => None,
		};
		Ok(FileDiff {
			path,
			change,
			patch: unified,
			binary,
			secret,
			repository: false,
		})
	}

	/// What a side holds, as bytes: nothing as empty, a link as its target, a version as
	/// this device holds its content, if it does and it is no larger than a diff reads, and
	/// the copy as it is. A secret file's version is read only with the secrets unlocked.
	fn side_bytes(
		&self,
		space: SpaceId,
		side: &Side<'_>,
		secret: bool,
	) -> Result<Option<Vec<u8>>, NodeError> {
		Ok(match side {
			Side::Nothing => Some(Vec::new()),
			Side::Text(text) => Some(text.to_vec()),
			Side::Version(Version::Link { target }) => Some(target.clone().into_bytes()),
			Side::Version(Version::File { content, .. }) => {
				self.version_bytes(space, content, secret)?
			}
			Side::Copy(found) => match &found.kind {
				super::walk::FoundKind::Link(target) => Some(target.clone().into_bytes()),
				super::walk::FoundKind::File => {
					let mut bytes = Vec::new();
					open_found(found)
						.and_then(|file| file.take(READ_LIMIT + 1).read_to_end(&mut bytes))
						.ok()
						.filter(|_| bytes.len() as u64 <= READ_LIMIT)
						.map(|_| bytes)
				}
			},
		})
	}

	/// The content with the hash `content`, as this device holds it, if no larger than a
	/// diff reads.
	pub(super) fn content_bytes(
		&self,
		space: SpaceId,
		content: &Hash,
	) -> Result<Option<Vec<u8>>, NodeError> {
		self.file_content(space, content, READ_LIMIT)
	}
}

/// What a side of a diff holds of a version of a state of the tree.
fn side_of<'a>(state: &'a TreeState, version: &'a Version) -> Side<'a> {
	state
		.text_of(version)
		.map_or(Side::Version(version), Side::Text)
}

/// Whether content is text: its first 8,000 bytes hold no zero byte, as Git decides.
pub(super) fn is_text(bytes: &[u8]) -> bool {
	!bytes[..bytes.len().min(TEXT_HEAD)].contains(&0)
}

/// The names that conflict markers give the three versions of a file.
pub(super) const MARKERS: nibkeep_merge::Labels<'static> = nibkeep_merge::Labels {
	ours: "ours",
	base: "original",
	theirs: "theirs",
};

#[cfg(test)]
mod tests {
	use super::is_text;

	#[test]
	fn text_is_what_holds_no_zero_byte_in_its_first_eight_thousand() {
		assert!(is_text(b"notes\n"));
		assert!(is_text(&[0xff, 0xfe, b'a']));
		assert!(!is_text(&[b'a', 0, b'b']));
		let mut late = vec![b'a'; 8_000];
		late.push(0);
		assert!(is_text(&late));
	}
}
