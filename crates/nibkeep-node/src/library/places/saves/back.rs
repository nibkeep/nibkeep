//! Comparing the saves that a device keeps, and bringing them back.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read as _;
use std::path::Path;

use nibkeep_base::{EntityId, Hash};
use nibkeep_store::{Save, Saved};

use crate::NodeError;
use crate::library::Library;
use crate::library::checkouts::copy_checked;
use crate::library::places::diff::{FileDiff, Shown, Side};
use crate::library::places::index::{Entry, Index, Version};
use crate::library::places::layout::Layout;
use crate::library::places::locate::{Located, located};
use crate::library::places::walk::{Found, look};
use crate::library::places::write::{
	Content, Place, Written, bytes_into, copy_version, make_link, recorded_version, same_version,
	set_executable, written_at,
};
use crate::library::places::{Change, FolderState};

/// How the file of a save is in its place now.
struct Now {
	path: String,
	/// The copy there, if there is one.
	found: Option<Found>,
}

/// Whether two saves are of one file.
fn are_of_one(one: &Save, other: &Save) -> bool {
	one.path == other.path || (one.entity.is_some() && one.entity == other.entity)
}

impl Library {
	/// What a save holds, as a version would; `None` of a secret file while the secrets are
	/// locked.
	fn version_of(&self, save: &Save) -> Option<Version> {
		let content = match &save.saved {
			Saved::Link { target } => {
				let target = target.clone();
				return Some(Version::Link { target });
			}
			Saved::File { content, .. } => *content,
			Saved::Secret { .. } => Hash::of(&self.secret_in(save).ok()?),
		};
		Some(Version::File {
			content,
			executable: save.executable,
		})
	}

	/// Writes a save back into its place, where its file is now, or where it was if it is
	/// gone. Edits there that no commit recorded are first kept as a save themselves
	/// ([`Written::kept`]), or moved beside the file if they cannot be ([`Written::aside`]).
	/// It records nothing, as [`Library::restore_in_folder`] does not.
	///
	/// # Errors
	///
	/// Returns [`NodeError::NoPlaceHere`] if its folder has no place here any more,
	/// [`NodeError::EditedCopy`] if the copy to write over cannot be read,
	/// [`NodeError::SecretsLocked`] if it is of a secret file and the secrets are locked,
	/// [`NodeError::AiAgentMayNot`] if the library acts as an AI client, and an error if the
	/// save or the index cannot be read, or the index cannot be written.
	pub fn restore_save(&self, save: &Save) -> Result<Written, NodeError> {
		self.check_reads_saves()?;
		let _locked = self.lock_places()?;
		if matches!(save.saved, Saved::Secret { .. }) {
			self.secret_in(save)?;
		}
		let (space, folder) = (save.space, save.folder);
		let root = self.root_here(space, folder)?;
		let index = self.index()?;
		let entries = index.entries(folder)?;
		let state = self.place_state(space, (folder, &root), Some(&index))?;
		let layout = self.layout_here(space, (folder, &root), &state, &index)?;
		let apart = self.apart();
		let place = Place {
			root: &root,
			apart: &apart,
		};
		let mut written = Written::default();
		let path = self.path_now(save, (&index, &layout), place)?;
		let found = match located(&root, &path, &apart) {
			Located::Absent => None,
			Located::Unknown(why) => {
				written.skipped.push((path, why));
				return Ok(written);
			}
			Located::Here(on_disk) => {
				Some(look(&on_disk).map_err(|_| NodeError::EditedCopy(path.clone()))?)
			}
		};
		let version = self.version_of(save);
		let mut edited = false;
		if let Some(found) = &found {
			let holds = copy_version(found);
			let is = |other: &Version| {
				(holds.as_ref()).is_some_and(|holds| same_version(found, holds, other))
			};
			if version.as_ref().is_some_and(is) {
				return Ok(written);
			}
			edited = !recorded_version((&entries, &state, &layout), &path).is_some_and(is);
		}
		index.forget_arrivals(folder, layout.held_path(&path))?;
		let content = Content::Save(save);
		let done = match &found {
			None => self.write_new(space, place, &path, &content).map(drop),
			Some(found) if !edited => self.write_over(space, found, &content),
			Some(found) => {
				let copy = [(path.as_str(), found, true)].into_iter();
				let kept = self.keep_copies((space, folder, &index), (&state, &layout), copy);
				let held = |name: &str| is_held((&state, &entries, &layout), name);
				let at = (&index, folder, place, &layout);
				let content = (&content, kept.get(&path).copied());
				self.write_over_edits(space, at, ((&path, found), &held), content, &mut written)?
			}
		};
		match done {
			Ok(()) => written.written.push(path),
			Err(why) => written.skipped.push((path, why)),
		}
		Ok(written)
	}

	/// How the file of a save differs from it, to another save, or to its copy as it is now:
	/// nothing where both hold the same. `secrets` and the unchanged lines shown are as in
	/// [`Library::folder_diff_with_context`].
	///
	/// # Errors
	///
	/// Returns [`NodeError::NoPlaceHere`] if the copy is asked for and there is none here any
	/// more, [`NodeError::AiAgentMayNot`] if the library acts as an AI client, and an error if a
	/// save cannot be read.
	pub fn save_diff(
		&self,
		(from, to): (&Save, Option<&Save>),
		(secrets, context): (bool, usize),
	) -> Result<Vec<FileDiff>, NodeError> {
		self.check_reads_saves()?;
		let _locked = self.lock_places()?;
		let now = match to {
			Some(_) => None,
			None => Some(self.copy_of(from)?),
		};
		let (path, holds, side) = match (to, &now) {
			(Some(to), _) => (&to.path, self.version_of(to), Side::Save(to)),
			(None, Some(Now { path, found })) => match found {
				Some(found) => (path, copy_version(found), Side::Copy(found)),
				None => (path, None, Side::Nothing),
			},
			(None, None) => return Ok(Vec::new()),
		};
		let change = if matches!(side, Side::Nothing) {
			Change::Deleted
		} else if *path == from.path {
			if holds.is_some() && holds == self.version_of(from) {
				return Ok(Vec::new());
			}
			Change::Edited
		} else {
			Change::Moved {
				from: from.path.clone(),
			}
		};
		let is_secret = |save: &Save| matches!(save.saved, Saved::Secret { .. });
		let secret = is_secret(from) || to.is_some_and(is_secret);
		let shown = Shown { secrets, context };
		let sides = (&Side::Save(from), &side);
		let at = (path.clone(), change);
		Ok(vec![self.file_diff(
			from.space,
			at,
			sides,
			(secret, shown),
		)?])
	}

	/// What a save changed: how it differs from the save of the file before it, or, if it is the
	/// first since a version, from that version. `secrets` and the unchanged lines shown are as
	/// in [`Library::folder_diff_with_context`].
	///
	/// # Errors
	///
	/// Returns [`NodeError::AiAgentMayNot`] if the library acts as an AI client, and an error if
	/// a save or the space cannot be read.
	pub fn save_change(
		&self,
		save: &Save,
		(secrets, context): (bool, usize),
	) -> Result<Vec<FileDiff>, NodeError> {
		self.check_reads_saves()?;
		let _locked = self.lock_places()?;
		let before = (self.own_saves_like(save)?.into_iter())
			.find(|other| other.id < save.id && are_of_one(other, save) && other.from == save.from);
		let version = save.from.first().map(|&content| Version::File {
			content,
			executable: save.executable,
		});
		let (change, side) = match (&before, &version) {
			(Some(before), _) if before.path == save.path => (Change::Edited, Side::Save(before)),
			(Some(before), _) => {
				let from = before.path.clone();
				(Change::Moved { from }, Side::Save(before))
			}
			(None, Some(version)) => (Change::Edited, Side::Version(version)),
			(None, None) if save.entity.is_some() => (Change::Edited, Side::Nothing),
			(None, None) => (Change::New, Side::Nothing),
		};
		let secret = matches!(save.saved, Saved::Secret { .. });
		let shown = Shown { secrets, context };
		let sides = (&side, &Side::Save(save));
		let at = (save.path.clone(), change);
		Ok(vec![self.file_diff(
			save.space,
			at,
			sides,
			(secret, shown),
		)?])
	}

	/// The saves of a save's file, the newest first: none of one that another device told of, of
	/// which this one knows no others.
	fn own_saves_like(&self, save: &Save) -> Result<Vec<Save>, NodeError> {
		if save.device.is_some() {
			return Ok(Vec::new());
		}
		Ok(self.with_saves(|saves| saves.of_file(save.folder, &save.path, save.entity))?)
	}

	/// The copy of a save's file as it is now.
	fn copy_of(&self, save: &Save) -> Result<Now, NodeError> {
		let (space, folder) = (save.space, save.folder);
		let root = self.root_here(space, folder)?;
		let index = self.index()?;
		let state = self.place_state(space, (folder, &root), Some(&index))?;
		let layout = self.layout_here(space, (folder, &root), &state, &index)?;
		let apart = self.apart();
		let place = Place {
			root: &root,
			apart: &apart,
		};
		let path = self.path_now(save, (&index, &layout), place)?;
		let found = match located(&root, &path, &apart) {
			Located::Here(on_disk) => {
				Some(look(&on_disk).map_err(|_| NodeError::EditedCopy(path.clone()))?)
			}
			Located::Absent | Located::Unknown(_) => None,
		};
		Ok(Now { path, found })
	}

	/// Where the file of a save is in its place now, or would be: where the place holds it, or
	/// where it was saved last if it is there instead, as one that was moved since.
	fn path_now(
		&self,
		save: &Save,
		(index, layout): (&Index, &Layout),
		place: Place<'_>,
	) -> Result<String, NodeError> {
		let is_there =
			|path: &str| !matches!(located(place.root, path, place.apart), Located::Absent);
		let Some(entity) = save.entity else {
			return Ok(save.path.clone());
		};
		let held = path_held(&index.entries(save.folder)?, entity).map(|held| layout.disk(&held));
		if let Some(held) = &held
			&& is_there(held)
		{
			return Ok(held.clone());
		}
		let last = (self.own_saves_like(save)?.into_iter())
			.find(|other| other.entity == Some(entity))
			.map_or_else(|| save.path.clone(), |other| other.path);
		Ok(match held {
			Some(held) if !is_there(&last) => held,
			_ => last,
		})
	}

	/// What a save holds, if it is no larger than `limit`: a link's target, or the content of a
	/// file, of a secret one only with the secrets unlocked. The caller holds the lock of the
	/// places.
	pub(in crate::library::places) fn save_bytes(
		&self,
		save: &Save,
		limit: u64,
	) -> Result<Option<Vec<u8>>, NodeError> {
		match &save.saved {
			Saved::Link { target } => return Ok(Some(target.clone().into_bytes())),
			Saved::File { length, .. } if *length <= limit => {}
			Saved::File { .. } => return Ok(None),
			Saved::Secret { .. } => {
				let held = self.secret_in(save).ok();
				let held = held.filter(|held| held.len() as u64 <= limit);
				return Ok(held.map(|held| held.to_vec()));
			}
		}
		let mut bytes = Vec::new();
		(self.read_save(save)?.read_to_end(&mut bytes)).map_err(nibkeep_store::StoreError::Io)?;
		Ok(Some(bytes))
	}

	/// Writes what a save holds at `temporary`, which nothing is at, checked against its hash,
	/// and saves it to the disk. The caller holds the lock of the places.
	pub(in crate::library::places) fn save_into(
		&self,
		save: &Save,
		temporary: &Path,
	) -> Result<(), String> {
		let content = match &save.saved {
			Saved::Link { target } => return make_link(target, temporary),
			Saved::File { content, .. } => content,
			Saved::Secret { .. } => {
				let held = self.secret_in(save).map_err(|error| error.to_string())?;
				return bytes_into(&held, temporary, true)
					.and_then(|()| set_executable(temporary, save.executable));
			}
		};
		let mut reader = self.read_save(save).map_err(|error| error.to_string())?;
		let mut file = File::create_new(temporary).map_err(|error| error.to_string())?;
		let matches =
			copy_checked(&mut reader, &mut file, content).map_err(|error| error.to_string())?;
		if !matches {
			return Err("its content does not match its hash".to_owned());
		}
		(file.sync_all().map_err(|error| error.to_string()))
			.and_then(|()| set_executable(temporary, save.executable))
	}
}

/// The path at which a place holds a file.
fn path_held(entries: &BTreeMap<String, Entry>, entity: EntityId) -> Option<String> {
	(entries.iter())
		.find(|(_, entry)| entry.entity == entity)
		.map(|(path, _)| path.clone())
}

/// Whether the space or the index has a file at a path on the disk, which no copy set aside may
/// take.
fn is_held(
	(state, entries, layout): (&FolderState, &BTreeMap<String, Entry>, &Layout),
	path: &str,
) -> bool {
	state.by_path.contains_key(&layout.space_path(state, path)) || written_at(entries, layout, path)
}
