//! Settling the conflicts of a folder's copy: the three stages that the index keeps of each,
//! and choosing between them ([technical design: places by commits]).
//!
//! [technical design: places by commits]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#155-places-by-commits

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
use super::index::{Index, Stage, Unsettled, Version};
use super::layout::{Layout, is_at_or_within};
use super::locate::{Located, located};
use super::secrecy::Rules;
use super::walk::{Found, look, open_found, walk};
use super::write::{Content, Place, copy_version, set_executable, still_the_copy};
use super::{FolderState, is_safe_path};
use crate::NodeError;
use crate::library::Library;
use crate::library::checkouts::sync_folder_of;

/// The context of the key, derived from a space's secrets, that seals the text of the stages
/// of a secret file's conflict in the index.
const STAGE_CONTEXT: &str = "nibkeep 2026-11 tree conflict stage";

/// How a conflict of a folder's copy is settled.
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
	/// This copy's side, and the other side written at this path of the folder, as a new file.
	TheirsAs(&'a str),
}

/// What settling conflicts did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Resolved {
	/// The paths settled.
	pub settled: Vec<String>,
	/// Those among them that a commit has to record, as values of the folder clashed.
	pub to_commit: Vec<String>,
}

/// The three stages of a conflict, as Git's index keeps them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaceStages {
	/// What both sides changed; `None` if they share nothing, or it is not known.
	pub base: Option<PlaceStage>,
	/// This copy's side; `None` if it deleted the file.
	pub ours: Option<PlaceStage>,
	/// The other side; `None` if it deleted the file.
	pub theirs: Option<PlaceStage>,
}

/// One stage of a conflict. What merged cleanly is in all three, so that taking either side
/// keeps the other's clean changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaceStage {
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
	/// A stage that holds `piece`, its text sealed for the space's secrets if it is of a secret
	/// file.
	pub(super) fn stage_of(
		&self,
		space: SpaceId,
		(piece, executable): (Piece, bool),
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

	/// The three stages of the conflict at a path of a folder's copy on this device; `None` if
	/// there is no conflict. One whose content a purge took has none.
	///
	/// # Errors
	///
	/// Returns [`NodeError::SecretsLocked`] if it is of a secret file and the secrets are
	/// locked, [`NodeError::AiAgentMayNot`] if the library acts as an AI client, as this copy's
	/// stage may be in no commit, and an error if the space or the index cannot be read.
	pub fn place_stages(
		&self,
		space: SpaceId,
		folder: EntityId,
		path: &str,
	) -> Result<Option<PlaceStages>, NodeError> {
		self.check_reads_saves()?;
		let index = self.index()?;
		let mut conflicts = index.conflicts(folder)?;
		if conflicts.is_empty() {
			return Ok(None);
		}
		let root = self.root_here(space, folder)?;
		let state = self.folder_state_known(space, folder, &index)?;
		let layout = self.layout_here(space, (folder, &root), &state, &index)?;
		let held = layout.held_path(path);
		let Some(conflict) = held.and_then(|held| conflicts.remove(&held)) else {
			return Ok(None);
		};
		let shown = |side: &Option<Stage>| -> Result<Option<PlaceStage>, NodeError> {
			let Some(side) = side else {
				return Ok(None);
			};
			let piece = self
				.stage_piece(space, side, conflict.secret)?
				.ok_or(NodeError::SecretsLocked)?;
			Ok(Some(PlaceStage {
				executable: is_executable(Some(&side.version)),
				holds: match (piece.text, piece.version) {
					(Some(text), _) => StageHolds::Text(text),
					(None, Version::File { content, .. }) => StageHolds::Blob(content),
					(None, Version::Link { target }) => StageHolds::Link(target),
				},
			}))
		};
		Ok(Some(PlaceStages {
			base: shown(&conflict.base)?,
			ours: shown(&conflict.ours)?,
			theirs: shown(&conflict.theirs)?,
		}))
	}

	/// Settles the conflict at `path` of a folder's copy on this device, or those in the
	/// folder there, the whole copy for an empty path: as the copy has it, or by writing the
	/// side chosen into it. It records nothing. Where values in the space clashed, the next
	/// commit records what the copy holds, whatever that is.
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
	pub fn resolve_in_folder(
		&self,
		space: SpaceId,
		folder: EntityId,
		path: &str,
		how: Resolution<'_>,
	) -> Result<Resolved, NodeError> {
		let _locked = self.lock_places()?;
		let root = self.root_here(space, folder)?;
		let index = self.index()?;
		let apart = self.apart();
		let place = Place {
			root: &root,
			apart: &apart,
		};
		let state = self.folder_state_known(space, folder, &index)?;
		let layout = self.layout_here(space, (folder, &root), &state, &index)?;
		// The conflicts, by where their copies are on the disk, each with its held path.
		let chosen: BTreeMap<String, (String, Unsettled)> = (index.conflicts(folder)?.into_iter())
			.map(|(held, conflict)| (layout.disk(&held), (held, conflict)))
			.filter(|(at, _)| path.is_empty() || is_at_or_within(at, path))
			.collect();
		if chosen.is_empty() {
			return Err(NodeError::NothingToSettle(path.to_owned()));
		}
		if let Resolution::TheirsAs(name) = how {
			let holding = (folder, &index, &state, &layout);
			self.check_name_for_theirs(space, place, holding, &chosen, (path, name))?;
		}
		// Every one is looked at before any is written.
		for (at, (_, conflict)) in &chosen {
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
		if !matches!(how, Resolution::Copy { .. }) {
			let copies: Vec<(&str, Found)> = (chosen.keys())
				.filter_map(|at| match located(&root, at, &apart) {
					Located::Here(on_disk) => Some((at.as_str(), look(&on_disk).ok()?)),
					_ => None,
				})
				.collect();
			let edited = copies.iter().map(|(at, found)| (*at, found, true));
			self.keep_copies((space, folder, &index), (&state, &layout), edited);
		}
		let mut resolved = Resolved::default();
		for (at, (held, mut conflict)) in chosen {
			let side = match how {
				Resolution::Copy { .. } => None,
				Resolution::Mine | Resolution::TheirsAs(_) => Some(conflict.ours.clone()),
				Resolution::Theirs => Some(conflict.theirs.clone()),
			};
			// The other side under its own name first, so that a name which this system does not
			// take leaves the copy as it was.
			let named = match (how, &conflict.theirs) {
				(Resolution::TheirsAs(name), Some(theirs)) => {
					Some(self.write_stage(space, place, (name, theirs, conflict.secret))?)
				}
				_ => None,
			};
			if let Some(side) = side
				&& let Err(error) = self.take_side(space, place, (&at, &conflict), side.as_ref())
			{
				// Else the name would be taken at the next try.
				if let Some(named) = named
					&& still_the_copy(&named)
				{
					let _ = fs::remove_file(&named.on_disk);
				}
				return Err(error);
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
			if conflict.in_space {
				conflict.settled = true;
				index.keep_conflict(folder, &held, &conflict)?;
				resolved.to_commit.push(at.clone());
			} else {
				index.forget_conflicts(folder, std::slice::from_ref(&held))?;
			}
			resolved.settled.push(at);
		}
		Ok(resolved)
	}

	/// Checks that the other side of the one conflict at `path` can go under `name`: a free
	/// path that a folder may hold, where a secret file's content stays secret.
	fn check_name_for_theirs(
		&self,
		space: SpaceId,
		place: Place<'_>,
		(folder, index, state, layout): (EntityId, &Index, &FolderState, &Layout),
		chosen: &BTreeMap<String, (String, Unsettled)>,
		(path, name): (&str, &str),
	) -> Result<(), NodeError> {
		let one = chosen.get(path).filter(|_| chosen.len() == 1);
		let Some((_, conflict)) = one else {
			return Err(NodeError::OneConflictOnly(path.to_owned()));
		};
		if !is_safe_path(name) {
			return Err(NodeError::UnsafePath(name.to_owned()));
		}
		if conflict.emptied {
			return Err(NodeError::StagesPurged(path.to_owned()));
		}
		if conflict.theirs.is_none() {
			return Err(NodeError::NothingOfTheirs(path.to_owned()));
		}
		let in_space = layout.space_path(state, name);
		if state.by_path.contains_key(&in_space)
			|| state.folders.contains_key(&in_space)
			|| located(place.root, name, place.apart) != Located::Absent
		{
			return Err(NodeError::PlaceTaken(place.root.join(name)));
		}
		if conflict.secret {
			let left_out = self.left_out(space, folder, place.root, index)?;
			let rules = Rules::of_copy(&walk(place.root, &left_out, place.apart).found);
			if !rules.is_secret(name) && !state.secret_paths.contains(&in_space) {
				return Err(NodeError::NotASecretName(name.to_owned()));
			}
		}
		Ok(())
	}

	/// Writes a stage at a path where nothing is, and returns what is there then.
	fn write_stage(
		&self,
		space: SpaceId,
		place: Place<'_>,
		(path, stage, secret): (&str, &Stage, bool),
	) -> Result<Found, NodeError> {
		let piece = self
			.stage_piece(space, stage, secret)?
			.ok_or(NodeError::SecretsLocked)?;
		let content = match &piece.text {
			Some(text) => Content::bytes(text, is_executable(Some(&stage.version)), secret),
			None => Content::of(&stage.version, secret),
		};
		self.write_new(space, place, path, &content)
			.map_err(|why| NodeError::NotWritten(path.to_owned(), why))
	}

	/// Makes the copy at `at` hold a side of its conflict, or deletes it where the side has no
	/// file.
	fn take_side(
		&self,
		space: SpaceId,
		place: Place<'_>,
		(at, conflict): (&str, &Unsettled),
		side: Option<&Stage>,
	) -> Result<(), NodeError> {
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
			return Ok(());
		};
		let Some(found) = found else {
			return (self.write_stage(space, place, (at, side, conflict.secret))).map(drop);
		};
		let piece = self
			.stage_piece(space, side, conflict.secret)?
			.ok_or(NodeError::SecretsLocked)?;
		let bit = is_executable(Some(&side.version));
		let holds = copy_version(&found).ok_or_else(|| not_written("it cannot be read".into()))?;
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
		Ok(())
	}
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
