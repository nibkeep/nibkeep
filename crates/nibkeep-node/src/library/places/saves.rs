//! What programs save in places, kept on this device by itself ([technical design: kept
//! saves]): each edit that a command finds, before anything is written over it, until a version
//! holds it, and afterwards for as long as there is room.
//!
//! A command keeps what it finds as well as it can, and goes on where it cannot.
//!
//! [technical design: kept saves]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#1510-kept-saves

mod back;
mod drafts;
mod secret;

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read};
use std::path::Path;
use std::time::{Duration, SystemTime};

use getrandom::SysRng;
use getrandom::rand_core::UnwrapErr;
use nibkeep_base::{EntityId, Hash, SpaceId};
use nibkeep_crypto::EncryptionKey;
use nibkeep_store::{Kept, Looks, PackWhen, Save, SaveId, Saved, Saves, StoreError, ToKeep};

use super::compare::{Compared, Pending, is_secret_there};
use super::index::{Index, SecretVersions, Unsettled, Version, is_untouched};
use super::layout::Layout;
use super::pace::{Limits, Pacing, Turn};
use super::secrecy::Rules;
use super::state::{FolderState, split};
use super::walk::{Found, FoundKind, SavedFile, hash_saved, is_passing, nanos, open_found};
use super::{Change, Keeping, KeptInStep, Purged};
use crate::NodeError;
use crate::library::Library;
use crate::library::verify::SavesReport;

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
	/// Whether it was only seen, and not read, and the version that it may hold the same as then,
	/// if there is one.
	unread: bool,
	version: Option<Version>,
}

impl FoundEdit {
	/// One that was only seen `at` a path: of `entity`, if it is known, in the copy that the
	/// index has at the path `held`, if it does, and as long as that was as a `version`, if so.
	pub(super) fn seen(
		path: String,
		at: Found,
		(entity, held, version): (Option<EntityId>, Option<String>, Option<Version>),
		secret: bool,
	) -> Self {
		Self {
			path,
			found: at,
			entity,
			held,
			secret,
			goes: false,
			unread: true,
			version,
		}
	}
}

/// How long keeping goes on, and the largest file that it keeps, but for what is about to be
/// written over.
#[derive(Clone, Copy)]
pub(super) struct Within<'a> {
	pub(super) turn: Turn<'a>,
	pub(super) largest: u64,
	/// How much of a file's old saves is put together into a pack at most.
	pub(super) packs: u64,
}

impl Within<'static> {
	/// What a command keeps.
	fn command() -> Self {
		Self {
			turn: Limits::of_command(AT_ONCE).turn(),
			largest: LARGEST_AT_ONCE,
			packs: LARGEST_AT_ONCE,
		}
	}
}

/// What came of keeping edits, by their paths.
#[derive(Debug, Default)]
pub(super) struct KeptEdits {
	/// The save of each.
	pub(super) saves: BTreeMap<String, SaveId>,
	/// Those whose last save held something else, so that this one is new.
	pub(super) new: BTreeSet<String>,
	/// Those that could not be kept, with why.
	pub(super) not_kept: Vec<(String, String)>,
	/// Those that a program saved meanwhile.
	pub(super) saved_again: BTreeSet<String>,
	/// Those that were left as the time was over.
	pub(super) left: BTreeSet<String>,
}

/// A file or link that a commit, or a version of a live place, recorded, or whose copy was found
/// to hold a version.
#[derive(Clone, Debug)]
pub(super) struct Became {
	pub(super) path: String,
	pub(super) entity: Option<EntityId>,
	/// The content of the version, if it is a file's.
	pub(super) content: Option<Hash>,
	/// Whether it is a secret file, and the ordinary one that it was, if it was made of one.
	pub(super) secret: bool,
	pub(super) was: Option<EntityId>,
}

/// The edits of files and links that comparing a place found, whose content is there to keep: but
/// for new files that programs write for a while, as their names say.
pub(super) fn edits_in(compared: &Compared) -> Vec<FoundEdit> {
	let holds_new = |pending: &&Pending| match pending.change {
		Change::New => pending.stale || !is_passing(split(&pending.path).1),
		Change::Edited | Change::Unknown => true,
		_ => pending.unsettled,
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
				unread: false,
				version: None,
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
pub(super) fn is_kept(save: &Save, found: &Found) -> bool {
	match (&save.saved, &found.kind) {
		(Saved::Link { target }, FoundKind::Link(now)) => target == now,
		(Saved::File { .. } | Saved::Secret { .. }, FoundKind::File) => is_as_kept(save, found),
		_ => false,
	}
}

/// The saves that this device keeps of what programs saved in its places, and those that the
/// person's other devices told it of: the person's alone, so [`Library::saves`], the one way to
/// them, gives none to an AI client.
#[derive(Clone, Copy)]
pub struct KeptSaves<'a> {
	library: &'a Library,
}

impl Library {
	/// The saves that this device keeps, and those that the person's other devices told it of.
	///
	/// # Errors
	///
	/// Returns [`NodeError::AiAgentMayNot`] if the library acts as an AI client: what the
	/// person's programs saved and no commit recorded is in no space that the client may read.
	pub fn saves(&self) -> Result<KeptSaves<'_>, NodeError> {
		self.check_reads_saves()?;
		Ok(KeptSaves { library: self })
	}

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

	/// A reader of what a save of a file holds. The caller holds the lock of the places.
	fn read_save(&self, save: &Save) -> Result<Box<dyn Read>, NodeError> {
		let Saved::File { content, .. } = &save.saved else {
			return Err(NodeError::NoSave(save.id));
		};
		if !self.spaces.contains_key(&save.space) {
			return Err(NodeError::NoSave(save.id));
		}
		if save.device.is_some() {
			let reader = self.open_draft(save)?;
			return Ok(Box::new(reader.ok_or(NodeError::NoSaveOf(save.id))?));
		}
		let reader = self.with_saves(|saves| saves.open_content(content))?;
		Ok(Box::new(reader.ok_or(NodeError::NoSave(save.id))?))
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
		self.keep_new(at, edits, compared, (Within::command(), None))
			.not_kept
	}

	/// Keeps the edits that comparing a place found, but those that are kept already, `within`
	/// some time; none that was only seen and holds what was purged, as `purged` says.
	fn keep_new(
		&self,
		at: (SpaceId, EntityId, &Index),
		edits: Vec<FoundEdit>,
		compared: &Compared,
		within: (Within<'_>, Option<&Purged>),
	) -> KeptEdits {
		let edits = (edits.into_iter())
			.filter(|edit| {
				!(compared.saved.get(&edit.path)).is_some_and(|save| is_kept(save, &edit.found))
			})
			.collect();
		self.keep(at, edits, compared.read_at, within)
	}

	/// Keeps what a pass of a place found due to be kept as a save, and the `edits` that it
	/// found and cannot record, in a turn of the pass.
	pub(super) fn keep_in_pass(
		&self,
		at: (SpaceId, EntityId, &Index),
		edits: Vec<FoundEdit>,
		(compared, purged): (&mut Compared, &Purged),
		pacing: &Pacing<'_>,
	) -> KeptEdits {
		let mut edits = edits;
		edits.append(&mut compared.to_keep);
		if edits.is_empty() {
			return KeptEdits::default();
		}
		let paths: Vec<String> = edits.iter().map(|edit| edit.path.clone()).collect();
		let within = Within {
			turn: pacing.turn(),
			largest: u64::MAX,
			packs: u64::MAX,
		};
		let kept = self.keep_new(at, edits, compared, (within, Some(purged)));
		for path in &paths {
			if kept.saved_again.contains(path) {
				pacing.rests_again(path);
			} else if !kept.left.contains(path) {
				pacing.kept(path);
			}
		}
		kept
	}

	/// Keeps what programs saved in the place by commits of a folder, once: each save of a file
	/// once that rests, as `keeping` paces them, until a commit records it. Nothing is
	/// recorded, and nothing written into the folder.
	///
	/// Of what it returns, [`KeptInStep::saved`] says what it kept, [`KeptInStep::waiting`] what
	/// it could not, with why, [`KeptInStep::resting`] what is still being saved, and
	/// [`KeptInStep::unfinished`] whether its time was over first.
	///
	/// # Errors
	///
	/// Returns [`NodeError::NoPlaceHere`] if the folder has no place on this device,
	/// [`NodeError::PlaceLive`] if it has a live one, [`NodeError::PlaceGone`] if its place is
	/// gone, [`NodeError::AiAgentMayNot`] if the library acts as an AI client, and an error if
	/// the space or the index cannot be read.
	pub fn keep_saves(
		&mut self,
		space: SpaceId,
		folder: EntityId,
		keeping: Keeping<'_>,
	) -> Result<KeptInStep, NodeError> {
		self.check_reads_saves()?;
		let _locked = self.lock_places()?;
		self.catch_up()?;
		let kept = self.kept_at(space, folder)?;
		let root = kept.directory;
		if kept.mode.is_live() {
			return Err(NodeError::PlaceLive(root.display().to_string()));
		}
		let pacing = Pacing::begin(keeping.paces, keeping.limits).only_keeping();
		let saved = self.keep_saves_of(space, (folder, &root), &pacing);
		pacing.end();
		saved
	}

	fn keep_saves_of(
		&self,
		space: SpaceId,
		(folder, root): (EntityId, &Path),
		pacing: &Pacing<'_>,
	) -> Result<KeptInStep, NodeError> {
		let index = self.index()?;
		let purged = self.learn_purges(space, &index)?;
		let recalled = (&purged, Some(pacing));
		let state = self.state_in_line_from(space, (folder, root), &index, recalled)?;
		let looking = (&purged, false, Some(pacing));
		let mut compared = self.compare_due(space, (folder, root), &state, &index, looking)?;
		let at = (space, folder, &index);
		let kept = self.keep_in_pass(at, Vec::new(), (&mut compared, &purged), pacing);
		let resting = (compared.resting.into_iter()).filter(|path| pacing.is_to_keep(path));
		let resting = resting.collect();
		self.remember_state(space, folder, state, pacing)?;
		Ok(KeptInStep {
			saved: kept.new.into_iter().collect(),
			resting,
			waiting: kept.not_kept,
			unfinished: !kept.left.is_empty(),
			..KeptInStep::default()
		})
	}

	/// Keeps copies that are about to be written over or deleted, those that were edited, by
	/// where each is on the disk; returns the save of each that is kept.
	pub(super) fn keep_copies<'a>(
		&self,
		(space, folder, index): (SpaceId, EntityId, &Index),
		(state, layout): (&FolderState, &Layout),
		copies: impl Iterator<Item = (&'a str, &'a Found, bool)>,
	) -> BTreeMap<String, SaveId> {
		let copies: Vec<(&str, &Found)> = copies
			.filter(|(_, _, edited)| *edited)
			.map(|(path, found, _)| (path, found))
			.collect();
		let rules = Rules::above(&copies);
		let edits = (copies.into_iter())
			.map(|(path, found)| {
				let in_space = layout.space_path(state, path);
				let current = state.by_path.get(&in_space);
				let entity = current.map(|current| current.entity);
				let file = (path, in_space.as_str());
				FoundEdit {
					path: path.to_owned(),
					found: found.clone(),
					entity,
					held: layout.held_path(path),
					secret: is_secret_there((file, entity, &found.kind), state, &rules),
					goes: true,
					unread: false,
					version: None,
				}
			})
			.collect();
		let read_at = nanos(SystemTime::now()).unwrap_or(0);
		let within = (Within::command(), None);
		self.keep((space, folder, index), edits, read_at, within)
			.saves
	}

	/// Keeps edits `within` some time, but for those about to be written over; and none that was
	/// only seen and holds what its version does, or what was purged, as `purged` says.
	fn keep(
		&self,
		(space, folder, index): (SpaceId, EntityId, &Index),
		mut edits: Vec<FoundEdit>,
		read_at: i64,
		(within, purged): (Within<'_>, Option<&Purged>),
	) -> KeptEdits {
		let mut done = KeptEdits::default();
		if edits.is_empty() {
			return done;
		}
		let any_secret = edits.iter().any(|edit| edit.secret);
		let secret_key = (any_secret.then(|| self.secret_saves_key()))
			.and_then(Result::ok)
			.flatten();
		// What is about to go first.
		edits.sort_by_key(|edit| !edit.goes);
		let conflicts = index.conflicts(folder).unwrap_or_default();
		let versions = index.secret_versions(folder).unwrap_or_default();
		let kept = self.with_saves(|saves| {
			let room = self.room_for_saves(saves)?;
			saves.change(|keeping| {
				for edit in &edits {
					if !edit.goes && (edit.found.size > within.largest || within.turn.is_over()) {
						done.left.insert(edit.path.clone());
						continue;
					}
					if let Some(why) = edit.why_not_sealed(secret_key.as_ref()) {
						done.not_kept.push((edit.path.clone(), why.to_owned()));
						continue;
					}
					match edit.holds_nothing_new(purged, within.turn) {
						Ok(false) => {}
						Ok(true) => continue,
						Err(error) => {
							done.failed(edit, &error, within.turn);
							continue;
						}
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
					let how = (secret_key.as_ref(), room / PART_OF_ROOM, edit.turn(within));
					match edit.keep(keeping, &to_keep, how) {
						Ok(kept @ (Kept::New(id) | Kept::Same(id))) => {
							done.saves.insert(edit.path.clone(), id);
							if matches!(kept, Kept::New(_)) {
								done.new.insert(edit.path.clone());
							}
							if !within.turn.is_over() {
								// What fails leaves the old ones as they are.
								let when = PackWhen::OnceDue { most: within.packs };
								let file = (folder, edit.path.as_str());
								let _ = keeping.pack(file, when, &mut UnwrapErr(SysRng));
							}
						}
						Ok(Kept::NoRoom) => {
							let why = "it takes more room than this device has for saves";
							done.not_kept.push((edit.path.clone(), why.to_owned()));
						}
						Err(StoreError::Io(error)) => done.failed(edit, &error, within.turn),
						Err(error) => return Err(error),
					}
				}
				keeping.make_room(room, &mut UnwrapErr(SysRng))
			})
		});
		if let Err(error) = kept {
			let why = error.to_string();
			let not_kept = (edits.into_iter()).map(|edit| (edit.path, why.clone()));
			return KeptEdits {
				not_kept: not_kept.collect(),
				..KeptEdits::default()
			};
		}
		done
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

	/// Notes what a version holds, recorded here or found to hold what a copy does: the saves
	/// until then are past, and those that hold what the version does go. Of what is a secret
	/// file now, those that were kept before anything said so go too, as only the library's key
	/// protects them. If that fails, they only count as not committed for longer.
	pub(super) fn note_became(&self, folder: EntityId, became: &[Became]) {
		if became.is_empty() || !self.has_saves() {
			return;
		}
		let mut go = self.sealed_as_recorded(folder, became);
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
		if !(go.is_empty() && became.iter().all(|one| !one.secret)) {
			let _ = self.with_saves(|saves| {
				let of_secrets = saves_of_secrets(saves, folder, became)?;
				go.extend(
					(of_secrets.iter())
						.filter(|save| matches!(save.saved, Saved::File { .. }))
						.map(|save| save.id),
				);
				if go.is_empty() {
					return Ok(());
				}
				saves.change(|keeping| keeping.purge(&go, &mut UnwrapErr(SysRng)))
			});
		}
	}

	/// The saves of secret files that hold what a version recorded of them does: only opened
	/// do they tell, as each is sealed anew. A commit of a secret file has the secrets unlocked;
	/// where they are locked, none is told, and each only becomes past.
	fn sealed_as_recorded(&self, folder: EntityId, became: &[Became]) -> Vec<SaveId> {
		if became.iter().all(|one| !one.secret) {
			return Vec::new();
		}
		let saves = self.with_saves(|saves| saves_of_secrets(saves, folder, became));
		(saves.unwrap_or_default().into_iter())
			.filter(|save| !save.is_past && matches!(save.saved, Saved::Secret { .. }))
			.filter(|save| {
				let recorded = (became.iter())
					.filter(|one| one.secret && one.is_of(save))
					.find_map(|one| one.content);
				recorded.is_some_and(|content| {
					(self.secret_in(save)).is_ok_and(|held| Hash::of(&held) == content)
				})
			})
			.map(|save| save.id)
			.collect()
	}

	/// Notes that all of a place was recorded but what is `left`, by path.
	pub(super) fn all_recorded_but(&self, folder: EntityId, left: &BTreeSet<&str>) {
		if !self.has_saves() {
			return;
		}
		let _ = self.with_saves(|saves| {
			if saves.last_open(folder)?.is_empty() {
				return Ok(());
			}
			saves.change(|keeping| keeping.all_past(folder, left))
		});
	}

	/// Deletes the saves of a space that a purge reaches: those that hold what was purged, and
	/// those that were edited from such a version, or became one. Of a secret file whose save
	/// goes so, those go too of which nothing tells what they hold, as the secrets are locked.
	pub(super) fn purge_saves(&self, space: SpaceId, purged: &Purged) -> Result<(), NodeError> {
		Saves::delete_set_aside(self.directory())?;
		if !self.has_saves() {
			return Ok(());
		}
		let all = self.with_saves(|saves| saves.of_space(space))?;
		let mut told: BTreeMap<(EntityId, Hash), bool> = BTreeMap::new();
		let mut go = Vec::new();
		// Of secret files, with the secrets locked: those of which nothing tells what they hold.
		let mut untold = Vec::new();
		let mut reached = BTreeSet::new();
		for save in all {
			let secret = matches!(save.saved, Saved::Secret { .. });
			let holds = match &save.saved {
				Saved::File { content, .. } => Some(*content),
				Saved::Secret { .. } => self.secret_in(&save).ok().map(|held| Hash::of(&held)),
				Saved::Link { .. } => None,
			};
			let mut goes = holds.is_some_and(|content| purged.contains(&content, secret));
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
				reached.extend(save.entity.filter(|_| secret));
			} else if secret && holds.is_none() {
				untold.extend(save.entity.map(|entity| (entity, save.id)));
			}
		}
		let untold = (untold.into_iter()).filter(|(entity, _)| reached.contains(entity));
		go.extend(untold.map(|(_, id)| id));

		if !go.is_empty() {
			self.with_saves(|saves| {
				saves.change(|keeping| keeping.purge(&go, &mut UnwrapErr(SysRng)))
			})?;
		}
		Ok(())
	}

	/// Reads every save that this device keeps, and tells which do not come back; and what it
	/// holds of the drafts of the user's devices.
	pub(crate) fn check_saves(&self) -> SavesReport {
		let mut report = SavesReport::default();
		// The saves are the person's: the report of an AI client's check says nothing of them.
		if self.check_reads_saves().is_err() {
			return report;
		}
		if self.has_saves() {
			let checked = (self.lock_places()).and_then(|_locked| {
				Ok(self.with_saves(|saves| Ok((saves.count()?, saves.check()?)))?)
			});
			match checked {
				Ok((checked, damaged)) => (report.checked, report.damaged) = (checked, damaged),
				Err(error) => report.failed = Some(error.to_string()),
			}
		}
		match self.check_drafts() {
			Ok((checked, damaged)) => {
				(report.of_drafts, report.drafts_damaged) = (checked, damaged);
			}
			Err(error) => {
				report.failed.get_or_insert(error.to_string());
			}
		}
		report
	}

	/// Deletes the saves of a space's places, and the drafts of its other devices, as this
	/// device drops the space.
	pub(crate) fn forget_saves(&self, space: SpaceId) -> Result<(), NodeError> {
		let _locked = self.lock_places()?;
		Saves::delete_set_aside(self.directory())?;
		if self.has_saves() {
			self.with_saves(|saves| saves.change(|keeping| keeping.forget_space(space)))?;
		}
		self.forget_drafts(space)
	}
}

impl KeptSaves<'_> {
	/// What programs saved in a folder's place on this device, the newest first, as far as it
	/// is kept: each save that a command found, or the program that keeps places in step, and
	/// that no version holds. None of it is synced.
	///
	/// # Errors
	///
	/// Returns an error if the folder is unknown, or the saves cannot be read.
	pub fn in_folder(&self, space: SpaceId, folder: EntityId) -> Result<Vec<Save>, NodeError> {
		let folder = self
			.library
			.space(space)?
			.stored
			.log()
			.state()
			.canonical(folder)?;
		if !self.library.has_saves() {
			return Ok(Vec::new());
		}
		let _locked = self.library.lock_places()?;
		Ok(self.library.with_saves(|saves| saves.of_folder(folder))?)
	}

	/// One of the saves that this device keeps, of any of its places.
	///
	/// # Errors
	///
	/// Returns [`NodeError::NoSave`] if it is not kept, or not any more, or is of a space that this
	/// library does not have open, and an error if the saves cannot be read.
	pub fn get(&self, id: SaveId) -> Result<Save, NodeError> {
		if !self.library.has_saves() {
			return Err(NodeError::NoSave(id));
		}
		let _locked = self.library.lock_places()?;
		self.library
			.with_saves(|saves| saves.get(id))?
			.filter(|save| self.library.spaces.contains_key(&save.space))
			.ok_or(NodeError::NoSave(id))
	}

	/// Deletes saves for good, so that nothing on this device holds any longer what only they
	/// held. A file that still holds it is kept again by the next look at its place.
	///
	/// # Errors
	///
	/// Returns [`NodeError::NoSave`] if one of them is not kept, and deletes none then, and an
	/// error if the saves cannot be read or written.
	pub fn delete(&self, saves: &[SaveId]) -> Result<(), NodeError> {
		for &id in saves {
			self.get(id)?;
		}
		let _locked = self.library.lock_places()?;
		let mut rng = UnwrapErr(SysRng);
		self.library
			.with_saves(|kept| kept.change(|keeping| keeping.purge(saves, &mut rng)))?;
		Ok(())
	}

	/// A reader of what a save of a file holds.
	///
	/// # Errors
	///
	/// Returns [`NodeError::NoSave`] if it is of no file, is not kept any more, or is of a space
	/// that this library does not have open, [`NodeError::NoSaveOf`] if another device told of it,
	/// and what it holds has not come, and an error if it cannot be read.
	pub fn open(&self, save: &Save) -> Result<Box<dyn Read>, NodeError> {
		let _locked = self.library.lock_places()?;
		self.library.read_save(save)
	}
}

/// The saves of the secret files among those that were recorded.
fn saves_of_secrets(
	saves: &Saves,
	folder: EntityId,
	became: &[Became],
) -> Result<Vec<Save>, StoreError> {
	let mut found = BTreeMap::new();
	for one in became.iter().filter(|one| one.secret) {
		for entity in BTreeSet::from([one.entity, one.was]) {
			let of_file = saves.of_file(folder, &one.path, entity)?;
			let of_file = of_file.into_iter().filter(|save| one.is_of(save));
			found.extend(of_file.map(|save| (save.id, save)));
		}
	}
	Ok(found.into_values().collect())
}

impl Became {
	/// Whether a save is of the file that this became.
	fn is_of(&self, save: &Save) -> bool {
		match save.entity {
			Some(entity) => Some(entity) == self.entity || Some(entity) == self.was,
			None => save.path == self.path,
		}
	}
}

impl FoundEdit {
	/// The turn in which it is read: what is about to be written over is read whatever stops
	/// the rest.
	fn turn<'a>(&self, within: Within<'a>) -> Turn<'a> {
		if self.goes {
			Turn::default()
		} else {
			within.turn
		}
	}

	/// Why it cannot be kept, if it is a secret file that nothing can be sealed to `key`: this
	/// device has none, or the file is too large to be sealed whole.
	fn why_not_sealed(&self, key: Option<&EncryptionKey>) -> Option<&'static str> {
		if !self.secret || self.found.kind != FoundKind::File {
			None
		} else if key.is_none() {
			Some("a secret file, and this device holds no secrets to seal it for")
		} else if self.found.size > secret::LARGEST {
			Some("a secret file of more than 16 MB")
		} else {
			None
		}
	}

	/// Keeps it as `save`, unless it takes more than `most` bytes: a secret file sealed to the
	/// key given.
	fn keep(
		&self,
		keeping: &mut nibkeep_store::Keeping<'_>,
		save: &ToKeep<'_>,
		(secret_key, most, turn): (Option<&EncryptionKey>, u64, Turn<'_>),
	) -> Result<Kept, StoreError> {
		if let FoundKind::Link(target) = &self.found.kind {
			return keeping.keep_link(save, target);
		}
		let mut file = SavedFile::new(&self.found, open_found(&self.found)?, turn)?;
		match secret_key.filter(|_| self.secret) {
			Some(key) => secret::keep(keeping, save, (file, key), most),
			None => keeping.keep(save, &mut file, most, &mut UnwrapErr(SysRng)),
		}
	}

	/// Whether one that was only seen holds what its version does, as one that a program saved
	/// with nothing changed, or what was purged.
	fn holds_nothing_new(&self, purged: Option<&Purged>, turn: Turn<'_>) -> io::Result<bool> {
		if let FoundKind::Link(now) = &self.found.kind {
			let version = self.version.as_ref();
			return Ok(matches!(version, Some(Version::Link { target }) if target == now));
		}
		let content = self.version.as_ref().and_then(Version::content);
		let purged = purged.filter(|purged| self.unread && !purged.is_empty());
		if content.is_none() && purged.is_none() {
			return Ok(false);
		}
		let hash = hash_saved(&self.found, turn)?;
		let was_purged = purged.is_some_and(|purged| purged.contains(&hash, self.secret));
		Ok(content == Some(hash) || was_purged)
	}
}

impl KeptEdits {
	/// Notes that a file could not be read: as the turn was stopped, as a program was saving
	/// it, or for good.
	fn failed(&mut self, edit: &FoundEdit, error: &io::Error, turn: Turn<'_>) {
		let path = edit.path.clone();
		let is_saved = matches!(
			error.kind(),
			io::ErrorKind::ResourceBusy | io::ErrorKind::NotFound
		);
		if !edit.goes && turn.is_stopped() {
			self.left.insert(path);
		} else if is_saved {
			self.saved_again.insert(path);
		} else {
			self.not_kept.push((path, error.to_string()));
		}
	}
}
