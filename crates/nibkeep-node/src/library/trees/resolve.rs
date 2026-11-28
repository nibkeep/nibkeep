//! Settling the conflicts of a tree's copy: the three stages that the index keeps of each,
//! and choosing between them ([technical design: trees]).
//!
//! [technical design: trees]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#15-trees

use std::collections::BTreeMap;
use std::fs;
use std::io;

use getrandom::SysRng;
use getrandom::rand_core::UnwrapErr;
use nibkeep_base::{EntityId, Hash, SpaceId, cbor};
use nibkeep_crypto::Envelope;

use super::branches::Piece;
use super::compare::{is_executable, same_content};
use super::history::READ_LIMIT;
use super::index::{Entry, Index, Stage, Unsettled, Version};
use super::locate::{Located, located};
use super::secrecy::Rules;
use super::walk::{look, open_found, walk};
use super::write::{Content, Place, copy_version, set_executable, undo_moves_at};
use super::{TreeState, is_safe_tree_path};
use crate::NodeError;
use crate::library::Library;
use crate::library::checkouts::sync_folder_of;

/// The context of the key, derived from a space's secrets, that seals the text of the stages
/// of a secret file's conflict in the index.
const STAGE_CONTEXT: &str = "nibkeep 2026-11 tree conflict stage";

/// How a conflict of a tree's copy is settled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resolution<'a> {
	/// As the copy has it now, deleted if it is not there.
	Copy {
		/// Whether text that still holds conflict markers is taken too.
		force: bool,
	},
	/// This copy's side.
	Mine,
	/// The other side.
	Theirs,
	/// This copy's side, and the other side written at this path of the tree, as a new file.
	TheirsAs(&'a str),
}

/// What settling conflicts did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Resolved {
	/// The paths settled, where their copies are now.
	pub settled: Vec<String>,
	/// Those among them that a commit has to record, as values of the tree clashed.
	pub to_commit: Vec<String>,
}

/// The three stages of a conflict, as Git's index keeps them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeStages {
	/// What both sides changed; `None` if they share nothing, or it is not known.
	pub base: Option<TreeStage>,
	/// This copy's side; `None` if it deleted the file.
	pub ours: Option<TreeStage>,
	/// The other side; `None` if it deleted the file.
	pub theirs: Option<TreeStage>,
}

/// One stage of a conflict. What merged cleanly is in all three, so that taking either side
/// keeps the other's clean changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeStage {
	/// Its path in the tree.
	pub path: String,
	/// Whether it is executable.
	pub executable: bool,
	/// What it holds.
	pub holds: StageHolds,
}

/// What a stage of a conflict holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StageHolds {
	/// Text.
	Text(Vec<u8>),
	/// Content that is no text, or too large to merge, by its hash.
	Blob(Hash),
	/// A link, and what it points to.
	Link(String),
}

impl Library {
	/// A stage that holds `piece` at `path`, its text sealed for the space's secrets if it is
	/// of a secret file.
	pub(super) fn stage_of(
		&self,
		space: SpaceId,
		(piece, path, executable): (Piece, &str, bool),
		secret: bool,
	) -> Result<Stage, NodeError> {
		let text = match piece.text {
			Some(text) if secret => {
				let open = self.space(space)?;
				let (epoch, key) = open.keys.newest_secrets().ok_or(NodeError::SecretsLocked)?;
				let mut rng = UnwrapErr(SysRng);
				let sealed = Envelope::seal(&key.derive(STAGE_CONTEXT), &text, &[], &mut rng);
				let mut bytes = epoch.to_be_bytes().to_vec();
				bytes.extend(cbor::to_vec(&sealed));
				Some(bytes)
			}
			text => text,
		};
		Ok(Stage {
			path: path.to_owned(),
			version: piece.version.with_bit(executable),
			text,
		})
	}

	/// What a stage holds, as a merge takes it; `None` if it is of a secret file whose
	/// secrets are locked or not on this device.
	pub(super) fn stage_piece(
		&self,
		space: SpaceId,
		stage: &Stage,
		secret: bool,
	) -> Result<Option<Piece>, NodeError> {
		let text = match &stage.text {
			Some(sealed) if secret => {
				let Some((epoch, sealed)) = sealed.split_first_chunk::<8>() else {
					return Ok(None);
				};
				let open = self.space(space)?;
				let (Some(key), Ok(sealed)) = (
					open.keys.secrets(u64::from_be_bytes(*epoch)),
					cbor::from_slice::<Envelope>(sealed),
				) else {
					return Ok(None);
				};
				match sealed.open(&key.derive(STAGE_CONTEXT), &[]) {
					Ok(text) => Some(text.to_vec()),
					Err(_) => return Ok(None),
				}
			}
			text => text.clone(),
		};
		Ok(Some(Piece {
			version: stage.version.with_bit(false),
			text,
		}))
	}

	/// The three stages of the conflict at a path of a tree's copy on this device; `None` if
	/// there is no conflict. One whose content a purge took has none.
	///
	/// # Errors
	///
	/// Returns [`NodeError::SecretsLocked`] if it is of a secret file and the secrets are
	/// locked, and an error if the space or the index cannot be read.
	pub fn tree_stages(
		&self,
		space: SpaceId,
		tree: EntityId,
		path: &str,
	) -> Result<Option<TreeStages>, NodeError> {
		let Some(conflict) = self.index()?.conflicts(tree)?.remove(path) else {
			return Ok(None);
		};
		let shown = |stage: &Option<Stage>| -> Result<Option<TreeStage>, NodeError> {
			let Some(stage) = stage else {
				return Ok(None);
			};
			let piece = self
				.stage_piece(space, stage, conflict.secret)?
				.ok_or(NodeError::SecretsLocked)?;
			Ok(Some(TreeStage {
				path: stage.path.clone(),
				executable: is_executable(Some(&stage.version)),
				holds: match (piece.text, piece.version) {
					(Some(text), _) => StageHolds::Text(text),
					(None, Version::File { content, .. }) => StageHolds::Blob(content),
					(None, Version::Link { target }) => StageHolds::Link(target),
				},
			}))
		};
		Ok(Some(TreeStages {
			base: shown(&conflict.base)?,
			ours: shown(&conflict.ours)?,
			theirs: shown(&conflict.theirs)?,
		}))
	}

	/// Settles the conflict at `path` of a tree's copy on this device, or those in the folder
	/// there, the whole copy for an empty path: as the copy has it, or by writing the side
	/// chosen into it. It records nothing. Where values of the tree clashed, the next commit
	/// records what the copy holds, whatever that is.
	///
	/// # Errors
	///
	/// Returns [`NodeError::NothingToSettle`] if there is no conflict,
	/// [`NodeError::MarkersLeft`] if the copy is taken as it is and still holds conflict
	/// markers, unless forced, [`NodeError::StagesPurged`] if a side is chosen whose content
	/// a purge took, [`NodeError::SecretsLocked`] if it is of a secret file and the secrets
	/// are locked, [`NodeError::OneConflictOnly`], [`NodeError::NothingOfTheirs`],
	/// [`NodeError::NotASecretName`],
	/// [`NodeError::UnsafePath`] or [`NodeError::PlaceTaken`] if the other side cannot go
	/// under the name asked for, and [`NodeError::NotWritten`] if writing fails.
	pub fn resolve_in_tree(
		&self,
		space: SpaceId,
		tree: EntityId,
		path: &str,
		how: Resolution<'_>,
	) -> Result<Resolved, NodeError> {
		let _locked = self.lock_trees()?;
		let root = self.root_here(space, tree)?;
		let mut index = self.index()?;
		let apart = self.apart();
		let place = Place {
			root: &root,
			apart: &apart,
		};
		let under = |candidate: &str| {
			path.is_empty() || candidate == path || candidate.starts_with(&format!("{path}/"))
		};
		let chosen: BTreeMap<String, Unsettled> = index
			.conflicts(tree)?
			.into_iter()
			.filter(|(candidate, _)| under(candidate))
			.collect();
		if chosen.is_empty() {
			return Err(NodeError::NothingToSettle(path.to_owned()));
		}
		if let Resolution::TheirsAs(name) = how {
			self.check_name_for_theirs((space, tree), place, (&index, &chosen), (path, name))?;
		}
		// Every one is looked at before any is written.
		for (at, conflict) in &chosen {
			match how {
				Resolution::Copy { force: true } => {}
				Resolution::Copy { force: false } => {
					if holds_markers(place, at) && !conflict.settled {
						return Err(NodeError::MarkersLeft(at.clone()));
					}
				}
				_ if conflict.emptied => return Err(NodeError::StagesPurged(at.clone())),
				_ if conflict.secret && !self.secrets_unlocked(space) => {
					return Err(NodeError::SecretsLocked);
				}
				_ => {}
			}
		}
		let mut resolved = Resolved::default();
		for (at, mut conflict) in chosen {
			let side = match how {
				Resolution::Copy { .. } => None,
				Resolution::Mine | Resolution::TheirsAs(_) => Some(conflict.ours.clone()),
				Resolution::Theirs => Some(conflict.theirs.clone()),
			};
			let now_at = match side {
				None => at.clone(),
				Some(side) => self.take_side(space, place, (&at, &conflict), side.as_ref())?,
			};
			// The other side under its own name, once this side is in place.
			if let (Resolution::TheirsAs(name), Some(theirs)) = (how, &conflict.theirs) {
				self.write_stage(space, place, (name, theirs, conflict.secret))?;
			}
			// Of files of different kinds at one path, the one whose side was chosen stays.
			if how == Resolution::Theirs
				&& conflict.clashes.files
				&& let Some(theirs) = conflict.others.last().copied()
			{
				let mine = std::mem::replace(&mut conflict.entity, theirs);
				conflict.others.retain(|other| *other != theirs);
				conflict.others.push(mine);
			}
			if now_at != at {
				index.forget_conflicts(tree, std::slice::from_ref(&at))?;
				move_entry(&mut index, tree, (&at, &now_at), &conflict)?;
			}
			if conflict.in_tree {
				conflict.settled = true;
				index.keep_conflict(tree, &now_at, &conflict)?;
				resolved.to_commit.push(now_at.clone());
			} else {
				index.forget_conflicts(tree, std::slice::from_ref(&now_at))?;
				// A deletion elsewhere that the person took: the tree holds nothing there.
				if conflict.clashes.deletion
					&& conflict.theirs.is_none()
					&& located(place.root, &now_at, place.apart) == Located::Absent
				{
					index.change(tree, std::slice::from_ref(&now_at), &[])?;
				}
			}
			resolved.settled.push(now_at);
		}
		Ok(resolved)
	}

	/// Checks that the other side of the one conflict at `path` can go under `name`: a free
	/// path that a tree may hold, where a secret file's content stays secret.
	fn check_name_for_theirs(
		&self,
		(space, tree): (SpaceId, EntityId),
		place: Place<'_>,
		(index, chosen): (&Index, &BTreeMap<String, Unsettled>),
		(path, name): (&str, &str),
	) -> Result<(), NodeError> {
		let Some(conflict) = chosen.get(path).filter(|_| chosen.len() == 1) else {
			return Err(NodeError::OneConflictOnly(path.to_owned()));
		};
		if !is_safe_tree_path(name) {
			return Err(NodeError::UnsafePath(name.to_owned()));
		}
		if conflict.emptied {
			return Err(NodeError::StagesPurged(path.to_owned()));
		}
		if conflict.theirs.is_none() {
			return Err(NodeError::NothingOfTheirs(path.to_owned()));
		}
		let state: TreeState = self.tree_state_known(space, tree, index)?;
		if state.by_path.contains_key(name)
			|| located(place.root, name, place.apart) != Located::Absent
		{
			return Err(NodeError::PlaceTaken(place.root.join(name)));
		}
		if conflict.secret {
			let left_out = self.left_out(space, tree, place.root, index)?;
			let rules = Rules::of_copy(&walk(place.root, &left_out, place.apart).found);
			if !rules.is_secret(name) && !state.secret_paths.contains(name) {
				return Err(NodeError::NotASecretName(name.to_owned()));
			}
		}
		Ok(())
	}

	/// Writes a stage at a path where nothing is.
	fn write_stage(
		&self,
		space: SpaceId,
		place: Place<'_>,
		(path, stage, secret): (&str, &Stage, bool),
	) -> Result<(), NodeError> {
		let piece = self
			.stage_piece(space, stage, secret)?
			.ok_or(NodeError::SecretsLocked)?;
		let content = match &piece.text {
			Some(text) => Content::bytes(text, is_executable(Some(&stage.version)), secret),
			None => Content::of(&stage.version, secret),
		};
		self.write_new(space, place, path, &content)
			.map(drop)
			.map_err(|why| NodeError::NotWritten(path.to_owned(), why))
	}

	/// Makes the copy at `at` hold a side of its conflict, at that side's path, or deletes it
	/// where the side deleted the file; returns where the copy is then.
	fn take_side(
		&self,
		space: SpaceId,
		place: Place<'_>,
		(at, conflict): (&str, &Unsettled),
		side: Option<&Stage>,
	) -> Result<String, NodeError> {
		let not_written = |why: String| NodeError::NotWritten(at.to_owned(), why);
		let found = match located(place.root, at, place.apart) {
			Located::Here(on_disk) => Some(look(&on_disk).map_err(not_written)?),
			Located::Absent => None,
			Located::Unknown(why) => return Err(not_written(why)),
		};
		let Some(side) = side else {
			if let Some(found) = found {
				fs::remove_file(&found.on_disk).map_err(|error| not_written(error.to_string()))?;
				sync_folder_of(&found.on_disk);
			}
			return Ok(at.to_owned());
		};
		let goes = if conflict.clashes.path {
			side.path.as_str()
		} else {
			at
		};
		let Some(found) = found else {
			self.write_stage(space, place, (goes, side, conflict.secret))?;
			return Ok(goes.to_owned());
		};
		// Where only the paths clash, the copy keeps what it holds.
		let content_clashes = conflict.clashes.content
			|| conflict.clashes.files
			|| conflict.clashes.revert
			|| conflict.clashes.deletion;
		if content_clashes {
			let piece = self
				.stage_piece(space, side, conflict.secret)?
				.ok_or(NodeError::SecretsLocked)?;
			let bit = is_executable(Some(&side.version));
			let holds =
				copy_version(&found).ok_or_else(|| not_written("it cannot be read".into()))?;
			if !same_content(&holds, &side.version) {
				let content = match &piece.text {
					Some(text) => Content::bytes(text, bit, conflict.secret),
					None => Content::of(&side.version, conflict.secret),
				};
				self.write_over(space, &found, &content)
					.map_err(not_written)?;
			} else if found.executable.is_some_and(|executable| executable != bit) {
				set_executable(&found.on_disk, bit).map_err(not_written)?;
			}
		}
		if goes == at {
			return Ok(at.to_owned());
		}
		let mut skipped = Vec::new();
		let moves = [(at.to_owned(), goes.to_owned())];
		if !undo_moves_at(place, &moves, &mut skipped).contains_key(at) {
			let why = skipped.pop().map_or_else(String::new, |(_, why)| why);
			return Err(NodeError::NotWritten(goes.to_owned(), why));
		}
		Ok(goes.to_owned())
	}
}

/// Moves the index's entry of a copy that settling a clash of paths moved, if it has one
/// where the copy was: with the paths of both sides seen, none is there to move elsewhere.
fn move_entry(
	index: &mut Index,
	tree: EntityId,
	(from, to): (&String, &String),
	conflict: &Unsettled,
) -> Result<(), NodeError> {
	let entries = index.entries(tree)?;
	let Some(entry) = entries
		.get(from)
		.filter(|entry| entry.entity == conflict.entity)
	else {
		return Ok(());
	};
	let entry: Entry = entry.clone();
	index.change(tree, std::slice::from_ref(from), &[(to.clone(), entry)])
}

/// Whether the copy at a path is text that holds Git's conflict markers: a line that opens a
/// clash, or one that closes it.
fn holds_markers(place: Place<'_>, path: &str) -> bool {
	let Located::Here(on_disk) = located(place.root, path, place.apart) else {
		return false;
	};
	let mut bytes = Vec::new();
	let read = look(&on_disk).ok().and_then(|found| {
		let file = open_found(&found).ok()?;
		io::Read::read_to_end(&mut io::Read::take(file, READ_LIMIT), &mut bytes).ok()
	});
	read.is_some()
		&& bytes
			.split(|byte| *byte == b'\n')
			.any(|line| line.starts_with(b"<<<<<<< ") || line.starts_with(b">>>>>>> "))
}
