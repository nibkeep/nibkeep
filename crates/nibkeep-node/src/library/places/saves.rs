//! What programs save in places, kept on this device by itself ([technical design: kept
//! saves]): each edit that a command finds, before anything is written over it, until a version
//! holds it, and afterwards for as long as there is room.
//!
//! A command keeps what it finds as well as it can, and goes on where it cannot.
//!
//! [technical design: kept saves]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#1510-kept-saves

mod back;

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::time::{Duration, Instant, SystemTime};

use getrandom::SysRng;
use getrandom::rand_core::UnwrapErr;
use nibkeep_base::{EntityId, Hash, SpaceId};
use nibkeep_store::{Kept, Looks, Save, SaveId, Saved, SavedContent, Saves, StoreError, ToKeep};

use super::compare::{Compared, Pending};
use super::index::{Index, SecretVersions, Unsettled, is_untouched};
use super::layout::Layout;
use super::pace::Turn;
use super::state::FolderState;
use super::walk::{Found, FoundKind, SavedFile, nanos, open_found};
use super::{Change, Purged};
use crate::NodeError;
use crate::library::Library;

/// The context of the key that the saves are encrypted under.
const CONTEXT: &str = "nibkeep 2026-12 saves";

/// The saves take at most one part in this many of the disk.
const PART_OF_DISK: u64 = 20;

/// One save takes at most one part in this many of that.
const PART_OF_ROOM: u64 = 10;

/// How long a command keeps saves, and the largest that it keeps: the rest is left to the next
/// one, or to the program that keeps places in step, but for what is about to be written over.
const AT_ONCE: Duration = Duration::from_secs(1);
const LARGEST_AT_ONCE: u64 = 16 << 20;

/// An edit found in a place, to keep.
#[derive(Clone, Debug)]
pub(super) struct FoundEdit {
	/// Where it is on the disk.
	pub(super) path: String,
	found: Found,
	entity: Option<EntityId>,
	/// The path of the index's entry of it.
	held: Option<String>,
	secret: bool,
	/// Whether it is about to be written over, so that it is kept however long that takes.
	goes: bool,
}

/// A file or link that a commit, or a version of a live place, recorded.
#[derive(Clone, Debug)]
pub(super) struct Became {
	pub(super) path: String,
	pub(super) entity: Option<EntityId>,
	/// The content of the version, if it is a file's.
	pub(super) content: Option<Hash>,
}

/// The edits of files and links that comparing a place found, whose content is there to keep.
pub(super) fn edits_in(compared: &Compared) -> Vec<FoundEdit> {
	let holds_new = |pending: &&Pending| {
		matches!(
			pending.change,
			Change::New | Change::Edited | Change::Unknown
		) || pending.unsettled
	};
	(compared.pending.iter())
		.filter(holds_new)
		.filter_map(|pending| {
			let found = pending.found.as_ref().filter(|found| !found.away)?;
			Some(FoundEdit {
				path: pending.path.clone(),
				found: found.clone(),
				entity: pending.entity,
				held: pending.held.clone(),
				secret: pending.secret,
				goes: pending.stale || pending.unsettled,
			})
		})
		.collect()
}

/// Whether the file that was found is as it was when a save of it was kept, as its size and
/// time tell.
pub(super) fn is_as_kept(save: &Save, found: &Found) -> bool {
	let looks = save.looks;
	is_untouched(
		(looks.size, looks.modified, looks.read_at),
		(found.size, found.modified),
	)
}

/// Whether a save of what was found is kept already, as far as can be told without reading it.
fn is_kept(save: &Save, found: &Found) -> bool {
	match (&save.saved, &found.kind) {
		(Saved::Link { target }, FoundKind::Link(now)) => target == now,
		(Saved::File { .. } | Saved::Secret { .. }, FoundKind::File) => is_as_kept(save, found),
		_ => false,
	}
}

impl Library {
	/// Whether this replica has kept saves.
	pub(super) fn has_saves(&self) -> bool {
		Saves::are_in(self.directory())
	}

	/// Does something with the saves, making them if there are none. Damaged ones are moved
	/// aside, so that the next command finds new ones. The caller holds the lock of the places.
	fn with_saves<T>(
		&self,
		does: impl FnOnce(&mut Saves) -> Result<T, StoreError>,
	) -> Result<T, StoreError> {
		let done = Saves::open(self.directory(), &self.derived_key(CONTEXT))
			.and_then(|mut saves| does(&mut saves));
		if let Err(error) = &done
			&& Saves::is_damage(error)
		{
			Saves::set_aside(self.directory())?;
		}
		done
	}

	/// The last save of each path of a place since a version was recorded there. What cannot
	/// be read is none, as this only spares reading files.
	pub(super) fn last_saves(&self, folder: EntityId) -> BTreeMap<String, Save> {
		if !self.has_saves() {
			return BTreeMap::new();
		}
		self.with_saves(|saves| saves.last_open(folder))
			.unwrap_or_default()
	}

	/// What programs saved in a folder's place on this device, the newest first, as far as it
	/// is kept: each save that a command found, or the program that keeps places in step, and
	/// that no version holds. None of it is synced.
	///
	/// # Errors
	///
	/// Returns an error if the folder is unknown, or the saves cannot be read.
	pub fn saves_in_folder(
		&self,
		space: SpaceId,
		folder: EntityId,
	) -> Result<Vec<Save>, NodeError> {
		let folder = self.space(space)?.stored.log().state().canonical(folder)?;
		if !self.has_saves() {
			return Ok(Vec::new());
		}
		let _locked = self.lock_places()?;
		Ok(self.with_saves(|saves| saves.of_folder(folder))?)
	}

	/// One of the saves that this device keeps, of any of its places.
	///
	/// # Errors
	///
	/// Returns [`NodeError::NoSave`] if it is not kept, or not any more, and an error if the
	/// saves cannot be read.
	pub fn save(&self, id: SaveId) -> Result<Save, NodeError> {
		if !self.has_saves() {
			return Err(NodeError::NoSave(id));
		}
		let _locked = self.lock_places()?;
		self.with_saves(|saves| saves.get(id))?
			.ok_or(NodeError::NoSave(id))
	}

	/// Deletes saves for good, so that nothing on this device holds any longer what only they
	/// held. A file that still holds it is kept again by the next look at its place.
	///
	/// # Errors
	///
	/// Returns [`NodeError::NoSave`] if one of them is not kept, and deletes none then, and an
	/// error if the saves cannot be read or written.
	pub fn delete_saves(&self, saves: &[SaveId]) -> Result<(), NodeError> {
		for &id in saves {
			self.save(id)?;
		}
		let _locked = self.lock_places()?;
		let mut rng = UnwrapErr(SysRng);
		self.with_saves(|kept| kept.change(|keeping| keeping.purge(saves, &mut rng)))?;
		Ok(())
	}

	/// A reader of what a save of a file holds.
	///
	/// # Errors
	///
	/// Returns [`NodeError::NoSave`] if it is of no file, or is not kept any more, and an error
	/// if it cannot be read.
	pub fn open_save(&self, save: &Save) -> Result<SavedContent, NodeError> {
		let Saved::File { content, .. } = &save.saved else {
			return Err(NodeError::NoSave(save.id));
		};
		let _locked = self.lock_places()?;
		self.with_saves(|saves| saves.open_content(content))?
			.ok_or(NodeError::NoSave(save.id))
	}

	/// Keeps the edits that comparing a place found, but those that are kept already; returns
	/// those that could not be, with why. A command keeps for [`AT_ONCE`], and longer only
	/// what is about to be written over.
	pub(super) fn keep_edits(
		&self,
		at: (SpaceId, EntityId, &Index),
		edits: Vec<FoundEdit>,
		compared: &Compared,
	) -> Vec<(String, String)> {
		let edits = (edits.into_iter())
			.filter(|edit| {
				!(compared.saved.get(&edit.path)).is_some_and(|save| is_kept(save, &edit.found))
			})
			.collect();
		self.keep(at, edits, compared.read_at).1
	}

	/// Keeps copies that are about to be written over or deleted, those that were edited, by
	/// where each is on the disk; returns the save of each that is kept.
	pub(super) fn keep_copies<'a>(
		&self,
		(space, folder, index): (SpaceId, EntityId, &Index),
		(state, layout): (&FolderState, &Layout),
		copies: impl Iterator<Item = (&'a str, &'a Found, bool)>,
	) -> BTreeMap<String, SaveId> {
		let edits = copies
			.filter(|(_, _, edited)| *edited)
			.map(|(path, found, _)| {
				let current = state.by_path.get(&layout.space_path(state, path));
				let entity = current.map(|current| current.entity);
				FoundEdit {
					path: path.to_owned(),
					found: found.clone(),
					entity,
					held: layout.held_path(path),
					secret: entity.is_some_and(|entity| state.is_secret(entity)),
					goes: true,
				}
			})
			.collect();
		let read_at = nanos(SystemTime::now()).unwrap_or(0);
		self.keep((space, folder, index), edits, read_at).0
	}

	/// Keeps edits; returns the save of each by its path, and those that could not be kept,
	/// with why.
	fn keep(
		&self,
		(space, folder, index): (SpaceId, EntityId, &Index),
		mut edits: Vec<FoundEdit>,
		read_at: i64,
	) -> (BTreeMap<String, SaveId>, Vec<(String, String)>) {
		edits.retain(|edit| !edit.secret);
		if edits.is_empty() {
			return (BTreeMap::new(), Vec::new());
		}
		// What is about to go first.
		edits.sort_by_key(|edit| !edit.goes);
		let ends = Instant::now() + AT_ONCE;
		let conflicts = index.conflicts(folder).unwrap_or_default();
		let versions = index.secret_versions(folder).unwrap_or_default();
		let mut not_kept = Vec::new();
		let mut held = BTreeMap::new();
		let kept = self.with_saves(|saves| {
			let room = self.room_for_saves(saves)?;
			saves.change(|keeping| {
				for edit in &edits {
					let is_large = edit.found.size > LARGEST_AT_ONCE;
					if !edit.goes && (is_large || Instant::now() >= ends) {
						continue;
					}
					let from = self
						.edited_from(space, (folder, index), (&conflicts, &versions), edit)
						.unwrap_or_default();
					let to_keep = ToKeep {
						space,
						folder,
						path: &edit.path,
						entity: edit.entity,
						executable: edit.found.executable.unwrap_or(false),
						looks: Looks {
							size: edit.found.size,
							modified: edit.found.modified,
							read_at,
						},
						from: &from,
						kept_at: u64::try_from(read_at / 1_000_000).unwrap_or(0),
					};
					let kept = match &edit.found.kind {
						FoundKind::Link(target) => keeping.keep_link(&to_keep, target),
						FoundKind::File => open_found(&edit.found)
							.and_then(|file| SavedFile::new(&edit.found, file, Turn::default()))
							.map_err(StoreError::Io)
							.and_then(|mut file| {
								let most = room / PART_OF_ROOM;
								keeping.keep(&to_keep, &mut file, most, &mut UnwrapErr(SysRng))
							}),
					};
					match kept {
						Ok(Kept::New(id) | Kept::Same(id)) => {
							held.insert(edit.path.clone(), id);
						}
						Ok(Kept::NoRoom) => {
							let why = "it takes more room than this device has for saves";
							not_kept.push((edit.path.clone(), why.to_owned()));
						}
						// Saved again or gone meanwhile: the next look finds what is there.
						Err(StoreError::Io(error)) if is_passing(&error) => {}
						Err(StoreError::Io(error)) => {
							not_kept.push((edit.path.clone(), error.to_string()));
						}
						Err(error) => return Err(error),
					}
				}
				keeping.make_room(room, &mut UnwrapErr(SysRng))
			})
		});
		if let Err(error) = kept {
			let why = error.to_string();
			let not_kept = (edits.into_iter()).map(|edit| (edit.path, why.clone()));
			return (BTreeMap::new(), not_kept.collect());
		}
		(held, not_kept)
	}

	/// How many bytes the saves may take together: a part of the disk, and no more than what
	/// they leave free.
	fn room_for_saves(&self, saves: &Saves) -> Result<u64, StoreError> {
		let folder = self.directory();
		let free = crate::place::available_space(folder)?;
		let of_disk = fs4::total_space(folder)? / PART_OF_DISK;
		Ok(of_disk.min(saves.taken()?.saturating_add(free) / 2))
	}

	/// The contents of the versions that an edit was made from, of which a purge takes it along:
	/// that of the copy as it was recorded, or what was merged into it, and the sides of its
	/// conflict. Only those that can be told to be purged once they are.
	fn edited_from(
		&self,
		space: SpaceId,
		(folder, index): (EntityId, &Index),
		(conflicts, versions): (&BTreeMap<String, Unsettled>, &SecretVersions),
		edit: &FoundEdit,
	) -> Result<Vec<Hash>, NodeError> {
		let (Some(entity), Some(held)) = (edit.entity, &edit.held) else {
			return Ok(Vec::new());
		};
		let mut contents = BTreeSet::new();
		if let Some(entry) = index.entry(folder, held)? {
			if entry.parts.is_empty() {
				contents.extend(entry.version.content());
			}
			contents.extend(entry.parts);
		}
		if let Some(conflict) = conflicts.get(held) {
			contents.extend(&conflict.sources);
		}
		let mut from = Vec::new();
		for content in contents {
			if !self.is_purged(space, (entity, content), versions)? {
				from.push(content);
			}
		}
		Ok(from)
	}

	/// Notes what a commit, or a version of a live place, recorded: the saves until then are
	/// past, and those that hold what the version does go. If that fails, they only count as
	/// not committed for longer.
	pub(super) fn note_became(&self, folder: EntityId, became: &[Became]) {
		if became.is_empty() || !self.has_saves() {
			return;
		}
		let _ = self.with_saves(|saves| {
			let open = saves.last_open(folder)?;
			let entities: BTreeSet<EntityId> =
				open.values().filter_map(|save| save.entity).collect();
			let is_of_one = |one: &&Became| {
				open.contains_key(&one.path)
					|| one.entity.is_some_and(|entity| entities.contains(&entity))
			};
			let of_saves: Vec<&Became> = became.iter().filter(is_of_one).collect();
			if of_saves.is_empty() {
				return Ok(());
			}
			saves.change(|keeping| {
				for one in &of_saves {
					keeping.became(folder, &one.path, one.entity, one.content.as_ref())?;
				}
				Ok(())
			})
		});
	}

	/// Notes that all of a place was recorded but the edits that are `left`.
	pub(super) fn all_recorded_but(&self, folder: EntityId, left: &[FoundEdit]) {
		if !self.has_saves() {
			return;
		}
		let left = left.iter().map(|edit| edit.path.as_str()).collect();
		let _ = self.with_saves(|saves| {
			if saves.last_open(folder)?.is_empty() {
				return Ok(());
			}
			saves.change(|keeping| keeping.all_past(folder, &left))
		});
	}

	/// Deletes the saves of a space that a purge reaches: those that hold what was purged, and
	/// those that were edited from such a version, or became one.
	pub(super) fn purge_saves(&self, space: SpaceId, purged: &Purged) -> Result<(), NodeError> {
		Saves::delete_set_aside(self.directory())?;
		if !self.has_saves() {
			return Ok(());
		}
		let all = self.with_saves(|saves| saves.of_space(space))?;
		let mut told: BTreeMap<(EntityId, Hash), bool> = BTreeMap::new();
		let mut go = Vec::new();
		for save in all {
			let secret = matches!(save.saved, Saved::Secret { .. });
			let mut goes = match &save.saved {
				Saved::File { content, .. } => purged.contains(content, secret),
				_ => false,
			};
			for content in save.from.iter().chain(&save.became) {
				goes = goes || purged.contains(content, secret);
				if let Some(entity) = save.entity.filter(|_| !goes) {
					let of = (entity, *content);
					if let Entry::Vacant(new) = told.entry(of) {
						new.insert(self.is_purged(space, of, &purged.secret_versions)?);
					}
					goes = told[&of];
				}
			}
			if goes {
				go.push(save.id);
			}
		}
		if !go.is_empty() {
			self.with_saves(|saves| {
				saves.change(|keeping| keeping.purge(&go, &mut UnwrapErr(SysRng)))
			})?;
		}
		Ok(())
	}

	/// Deletes the saves of a space's places, as this device drops the space.
	pub(crate) fn forget_saves(&self, space: SpaceId) -> Result<(), NodeError> {
		let _locked = self.lock_places()?;
		Saves::delete_set_aside(self.directory())?;
		if self.has_saves() {
			self.with_saves(|saves| saves.change(|keeping| keeping.forget_space(space)))?;
		}
		Ok(())
	}
}

/// Whether a file could not be read only as a program was saving it.
fn is_passing(error: &io::Error) -> bool {
	matches!(
		error.kind(),
		io::ErrorKind::ResourceBusy | io::ErrorKind::NotFound
	)
}
