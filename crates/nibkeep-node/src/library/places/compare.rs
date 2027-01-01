//! Comparing the copy of a folder on this device with the space and with the index: what a
//! commit would record, what changed in the space since the copy was written, and which
//! copies are a version the space knows ([technical design: places]).
//!
//! [technical design: places]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#151-places

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use std::{fs, io};

use nibkeep_base::{EntityId, Hash, SpaceId, StatementId};
use nibkeep_model::Value;
use nibkeep_model::storage::Statements as _;
use nibkeep_std::{CONTENT, LINK_TARGET, SECRET_CONTENT};
use nibkeep_store::{Save, Saved};

use super::index::{Arrivals, Entry, Index, Unsettled, Version};
use super::layout::{Hashes, Layout, OnDisk};
use super::locate::{Listings, Located, located_in, place_for_new};
use super::own::{self, Links};
use super::pace::Pacing;
use super::repositories::remove_stopped_clone;
use super::saves::{Became, FoundEdit, is_kept};
use super::secrecy::{Rules, is_nibsecret};
use super::state::{Current, FolderState, split};
use super::walk::{Found, FoundKind, Number, Walked, glance, is_passing, look, nanos, walk};
use super::write::{Place, aside_path, rename_within};
use super::{Change, PlaceChange, PlaceClash, PlaceConflict, Purged, layout};
use crate::NodeError;
use crate::library::Library;

/// Looks at the paths on the disk that the space or the index holds and that the walk did not
/// reach, as where a `.nibignore` came to name them, name by name as their folders list them;
/// returns the paths that cannot be told, which are neither changes nor gone. Counts how many
/// are there, or may be.
fn look_tracked(
	tracked: &BTreeMap<String, Option<&Entry>>,
	(root, listings): (&Path, &Listings),
	(purged, left_out): (&Purged, &BTreeSet<String>),
	(found, compared): (&mut BTreeMap<String, Found>, &mut Compared),
) -> BTreeSet<String> {
	let mut unreachable = BTreeSet::new();
	for (path, entry) in tracked {
		// Copies whose content a purge took away, which could not be deleted yet, are
		// neither changes to commit nor the space's to write.
		if entry.is_some_and(|entry| purged.holds(entry)) {
			let why = "its content was purged; it is deleted once it can be".to_owned();
			compared.skipped.push((path.clone(), why));
			unreachable.insert(path.clone());
			continue;
		}
		if found.contains_key(path) || left_out.contains(path) {
			continue;
		}
		match located_in(listings, root, path) {
			Located::Here(on_disk) => match look(&on_disk) {
				Ok(at) => {
					found.insert(path.clone(), at);
				}
				Err(why) => {
					compared.skipped.push((path.clone(), why));
					unreachable.insert(path.clone());
				}
			},
			Located::Absent => {}
			// What cannot be read is not taken as gone.
			Located::Unknown(why) => {
				compared.skipped.push((path.clone(), why));
				unreachable.insert(path.clone());
			}
		}
	}
	compared.present = (tracked.keys())
		.filter(|path| found.contains_key(*path) || unreachable.contains(*path))
		.count();
	unreachable
}

/// Puts the copies that a pull cut short left aside back at their paths, or where something
/// came there since, at those that the space has for them now, from which the index holds them
/// from then on. One whose places are both taken waits, listed.
fn bring_back_aside(
	place: Place<'_>,
	(aside, places, state): (&BTreeSet<String>, &BTreeMap<String, String>, &FolderState),
	(entries, found): (&mut BTreeMap<String, Entry>, &mut BTreeMap<String, Found>),
	compared: &mut Compared,
) {
	if aside.is_empty() {
		return;
	}
	let waiting: Vec<(String, String, String)> = (entries.keys())
		.filter_map(|held| {
			let at = compared.layout.disk(held);
			let aside_at = aside_path(&at);
			aside
				.contains(&aside_at)
				.then(|| (held.clone(), at, aside_at))
		})
		.collect();
	for (held, at, aside_at) in waiting {
		let now = (entries.get(&held))
			.and_then(|entry| state.by_entity.get(&entry.entity))
			.map(|path| layout::on_disk(places, path))
			.and_then(|now| Some((compared.layout.held_path(&now)?, now)))
			.filter(|(held, _)| !entries.contains_key(held));
		let goes = std::iter::once((held.clone(), at.clone())).chain(now);
		let went = goes.into_iter().find(|(_, to)| {
			let source = place.root.join(&aside_at);
			let target = place_for_new(place.root, to, place.apart);
			target.is_ok_and(|target| rename_within(place.root, &source, &target).is_ok())
		});
		let Some((now, to)) = went else {
			let why = "a pull that was cut short left it aside, and something is in its place";
			compared.skipped.push((at, why.to_owned()));
			continue;
		};
		if let Ok(at) = look(&place.root.join(&to)) {
			found.insert(to, at);
		}
		if now != held
			&& let Some(entry) = entries.remove(&held)
		{
			compared.forgotten.push(held);
			compared.refreshed.push((now.clone(), entry.clone()));
			entries.insert(now, entry);
		}
	}
}

/// Shows what NibKeep wrote beside copies, until it is gone or renamed, when its mark goes, and
/// takes it out of what was found: one whose folder the person moved went along.
fn show_marked(
	marked: BTreeMap<String, String>,
	(root, listings): (&Path, &Listings),
	(found, compared): (&mut BTreeMap<String, Found>, &mut Compared),
) {
	for (path, why) in marked {
		let at = compared.layout.disk(&path);
		found.remove(&at);
		if located_in(listings, root, &at) == Located::Absent {
			compared.unmarked.push(path);
		} else {
			let why = format!("{why}; rename it to keep it in the space");
			compared.marked.push((at, why));
		}
	}
}

/// A change to a file or a link that a commit would record, with what it needs.
#[derive(Clone, Debug)]
#[expect(
	clippy::struct_excessive_bools,
	reason = "facts of a change, each by itself"
)]
pub(super) struct Pending {
	/// Where it is on the disk, or would be, of one that is gone.
	pub(super) path: String,
	/// Where the place holds it, if it does.
	pub(super) held: Option<String>,
	/// The path that the space has, or would have, for what is there on the disk.
	pub(super) in_space: String,
	pub(super) change: Change,
	/// The file or link it changes, as the index or the state names it.
	pub(super) entity: Option<EntityId>,
	/// What the copy holds there, if anything.
	pub(super) found: Option<Found>,
	/// The hash of the copy's content, if it was read.
	pub(super) hash: Option<Hash>,
	/// The version that the change is from, if it is from one.
	pub(super) base: Option<Version>,
	/// Whether a pull would bring something to what it changes.
	pub(super) stale: bool,
	/// Whether a conflict waits there for the person.
	pub(super) unsettled: bool,
	/// Whether a move is of the copy's place alone: of a file that was edited too, whose edit
	/// is a change of its own, or stays for a later commit.
	pub(super) alone: bool,
	/// The statements that the copy builds on, which a commit replaces; empty if they are
	/// not known, or there are none.
	pub(super) heads: BTreeSet<StatementId>,
	/// What it settles, if it records the settlement of a conflict.
	pub(super) settles: Option<Settles>,
	/// Whether it is of a secret file, or would go in as one, as the place's rules say
	/// without what a commit chooses.
	pub(super) secret: bool,
	/// What arrived over the copy that it edits, in a live place.
	pub(super) arrivals: Arrivals,
	/// Whether its save is taken for one of an older version than the copy's last, by an
	/// editor that still held that: `heads` are then those of the older one.
	pub(super) doubted: bool,
	/// Whether the folder no longer holds the file or link that it changes, deleted elsewhere
	/// or moved out: recording it brings that back, or goes with it.
	pub(super) gone: bool,
}

impl Pending {
	/// A change at `path` on the disk, of nothing known yet.
	pub(super) fn new(path: String, change: Change) -> Self {
		Self {
			path,
			held: None,
			in_space: String::new(),
			change,
			entity: None,
			found: None,
			hash: None,
			base: None,
			stale: false,
			unsettled: false,
			alone: false,
			heads: BTreeSet::new(),
			settles: None,
			secret: false,
			arrivals: Arrivals::default(),
			doubted: false,
			gone: false,
		}
	}
}

/// A change to a folder that a commit would record.
#[derive(Clone, Debug)]
pub(super) struct PendingFolder {
	/// Where it is on the disk, or would be, of one that is gone.
	pub(super) path: String,
	/// Where the place holds it, if it does.
	pub(super) held: Option<String>,
	/// New, moved or deleted.
	pub(super) change: Change,
	/// Whether a pull would bring something to it.
	pub(super) stale: bool,
	/// Its full path, of a new one.
	pub(super) on_disk: Option<PathBuf>,
}

/// What a change settles: the other files at its path, which go.
#[derive(Clone, Debug)]
pub(super) struct Settles {
	pub(super) others: Vec<EntityId>,
}

/// How a copy stands to the space.
pub(super) enum Standing {
	/// It builds on all that the space holds of its file.
	Current,
	/// It holds what the space does, recorded again since, as by another device that made the
	/// same change: it builds on these statements.
	Same(BTreeSet<StatementId>),
	/// A pull would bring something; of a move that waits for the person's agreement, as
	/// `held` says, nothing that a commit has to wait for.
	Behind { held: bool },
}

impl Standing {
	/// How the copy whose entry is `entry`, held at `path`, stands to the space.
	pub(super) fn of(state: &FolderState, path: &str, entry: &Entry) -> Self {
		let entity = entry.entity;
		if !state.by_entity.contains_key(&entity) {
			// Deleted, or moved out of the folder.
			return Self::Behind { held: false };
		}
		let now = state.all_heads(entity);
		let holds = state.has_version(entity, &entry.version);
		let clashes = state.clashes(entity);
		// Where another device moved it, or a folder it is in.
		let stayed = state.at(entity, path);
		if stayed && !entry.heads.is_empty() && now.is_subset(&entry.heads) && (holds || clashes) {
			return Self::Current;
		}
		// A file with no version that a pull could write, as one whose content was purged,
		// or one that a change made secret with none of a secret file's, brings nothing.
		let nothing = state.own.get(&entity).is_some_and(Option::is_none);
		if (holds || nothing) && !clashes && stayed {
			return Self::Same(now);
		}
		let held = holds && !clashes && (state.is_secret(entity) || is_nibsecret(path));
		Self::Behind { held }
	}

	pub(super) const fn is_behind(&self) -> bool {
		matches!(self, Self::Behind { .. })
	}

	const fn is_stale(&self) -> bool {
		matches!(self, Self::Behind { held: false })
	}

	/// The statements that the copy whose entry is `entry` builds on.
	fn heads(self, entry: &Entry) -> BTreeSet<StatementId> {
		match self {
			Self::Same(now) => now,
			Self::Current | Self::Behind { .. } => entry.heads.clone(),
		}
	}
}

/// What comparing a folder's copy with the space and the index found.
#[derive(Debug, Default)]
pub(super) struct Compared {
	/// The changes to files and links, by their paths on the disk.
	pub(super) pending: Vec<Pending>,
	/// The changes to folders, by their paths on the disk.
	pub(super) folders_pending: Vec<PendingFolder>,
	/// Where a pull would bring something, by path on the disk; a folder's ends in `/`.
	pub(super) behind: BTreeSet<String>,
	/// The conflicts of the copy, by path.
	pub(super) conflicts: Vec<PlaceConflict>,
	pub(super) skipped: Vec<(String, String)>,
	pub(super) read: usize,
	/// The entries to write to the index, by held path: copies found as a version of the
	/// space.
	pub(super) refreshed: Vec<(String, Entry)>,
	/// Whether the index holds the whole copy, so that a path it lacks was never written
	/// here.
	pub(super) known: bool,
	/// The paths of a live place where something changed that is not due to be recorded yet,
	/// a folder's with a `/` at its end.
	pub(super) resting: BTreeSet<String>,
	/// How many of the space's files the copy holds, or may hold where it cannot be read:
	/// none, when its drive is not there.
	pub(super) present: usize,
	/// When the comparison began, before it read anything.
	pub(super) read_at: i64,
	/// The held paths whose entries the index no longer needs: copies deleted here of what the
	/// space deleted or moved too.
	pub(super) forgotten: Vec<String>,
	/// The marked paths whose copies are gone, which the index no longer needs to mark.
	pub(super) unmarked: Vec<String>,
	/// What NibKeep wrote beside copies, which commits leave out, with why: shown as what a
	/// commit cannot take, but nothing left unknown.
	pub(super) marked: Vec<(String, String)>,
	/// The folders that hold Git repositories, by path on the disk.
	pub(super) repositories: Vec<String>,
	/// The folders that the walk went into, by path on the disk, each with its full path.
	pub(super) folders: BTreeMap<String, PathBuf>,
	/// The paths at which the copy holds a file or a link that could be read.
	pub(super) found: BTreeSet<String>,
	/// What the walk left out whatever `.nibignore` files say: the paths NibKeep wrote there
	/// for other reasons.
	pub(super) left_out: BTreeSet<String>,
	/// What makes the copy's new files secret: the built-in names, and its `.nibsecret`
	/// files.
	pub(super) rules: Rules,
	/// Where the folders that the place holds are on the disk.
	pub(super) layout: Layout,
	/// The last save kept of each path since a version was recorded there.
	pub(super) saved: BTreeMap<String, Save>,
	/// What was saved, is not due to be recorded yet, and is due to be kept as a save.
	pub(super) to_keep: Vec<FoundEdit>,
	/// The copies that hold a version, and whose last save holds it too, though no commit here
	/// recorded it: that save is not needed any longer, and those before it are past.
	pub(super) recorded: Vec<Became>,
}

/// What a path is compared with: the index's entries, the space's state, and whether the
/// index holds the whole copy.
struct Against<'a> {
	state: &'a FolderState,
	known: bool,
	read_at: i64,
	hashes: &'a Hashes<'a>,
}

/// The numbers that the copy of `entry` is known by, if its file system gives one: that of the
/// copy as the index has it, and, where a number goes by when a file was changed, that of the
/// copy as its last `save` found it.
fn numbers_of(entry: &Entry, save: Option<&Save>) -> impl Iterator<Item = Number> {
	let saved = || entry.number?.changed(save?.looks.modified?);
	entry.number.into_iter().chain(saved())
}

/// A file or a link that the index holds and that is gone from its place on the disk.
struct Gone {
	/// Where the place holds it.
	held: String,
	/// Where it would be on the disk.
	path: String,
	entry: Entry,
}

impl Gone {
	/// Whether it is known by `number`, as [`numbers_of`] says.
	fn is_known_by(&self, number: Number, hashes: &Hashes<'_>) -> bool {
		numbers_of(&self.entry, hashes.last_save(&self.path)).any(|known| known == number)
	}

	/// The content of the copy, which was found `at` another path by its number, if it is as the
	/// index has it. Only a number that tells for certain spares reading it.
	fn content_at(&self, at: &Found) -> Option<Hash> {
		let is_certain = self.entry.number.is_some_and(Number::is_certain);
		match self.entry.version {
			Version::File { content, .. }
				if is_certain && self.entry.untouched(at.size, at.modified) =>
			{
				Some(content)
			}
			_ => None,
		}
	}
}

impl Compared {
	/// Whether the space holds what the copy lacks.
	pub(super) fn is_behind(&self) -> bool {
		!self.behind.is_empty()
			|| self.pending.iter().any(|pending| pending.stale)
			|| self.folders_pending.iter().any(|folder| folder.stale)
	}

	/// The files that did not change, and [`Compared::empty_folders`], in order. A file found is
	/// clean unless it is a change, a conflict, or what a commit cannot take: a file the space
	/// does not hold is a new one, a change.
	pub(super) fn clean(&self) -> Vec<String> {
		let changed = self.not_clean();
		let mut clean: Vec<String> = (self.found.iter())
			.filter(|path| !changed.contains(path.as_str()))
			.cloned()
			.chain(self.empty_folders())
			.collect();
		clean.sort();
		clean
	}

	/// The paths with a change or a conflict, and of what a commit cannot take.
	fn not_clean(&self) -> BTreeSet<&str> {
		(self.pending.iter())
			.map(|pending| pending.path.as_str())
			.chain((self.conflicts.iter()).map(|conflict| conflict.path.as_str()))
			.chain(self.skipped.iter().map(|(path, _)| path.as_str()))
			.collect()
	}

	/// Takes in the last save of each path, and which of them a version holds: of the copies that
	/// hold a version as the index has them, or will, those whose last save holds it too, as where
	/// another device recorded the same, or the secrets had to be unlocked to tell that a secret
	/// file's copy is as the space has it. A save that holds something else, as of an edit that
	/// was undone, stays open until a commit.
	fn take_saves(
		&mut self,
		saved: BTreeMap<String, Save>,
		(entries, found): (&BTreeMap<String, Entry>, &BTreeMap<String, Found>),
		state: &FolderState,
	) {
		if saved.is_empty() {
			return;
		}
		let not_clean = self.not_clean();
		let refreshed: BTreeMap<&String, &Entry> = (self.refreshed.iter())
			.map(|(held, entry)| (held, entry))
			.collect();
		let recorded = saved.iter().filter_map(|(path, save)| {
			if not_clean.contains(path.as_str()) || self.resting.contains(path) {
				return None;
			}
			let at = found.get(path)?;
			let held = self.layout.held_path(path)?;
			let entry = (refreshed.get(&held).copied()).or_else(|| entries.get(&held))?;
			let content = entry.version.content();
			// The looks tell it without the secrets, and the content where the file had just been
			// written as it was kept, so that its looks tell nothing.
			let holds_it = is_kept(save, at)
				|| matches!(save.saved, Saved::File { content: kept, .. } if content == Some(kept));
			holds_it.then(|| Became {
				path: path.clone(),
				entity: Some(entry.entity),
				content,
				secret: state.is_secret(entry.entity),
				was: None,
			})
		});
		self.recorded = recorded.collect();
		self.saved = saved;
	}

	/// The folders of the space that are here where the space has them, and in which the copy
	/// has nothing that a commit takes, each with a `/` after its path.
	fn empty_folders(&self) -> impl Iterator<Item = String> {
		let changed: BTreeSet<&String> = (self.folders_pending.iter())
			.map(|folder| &folder.path)
			.collect();
		(self.folders.keys())
			.filter(move |at| {
				let within = format!("{at}/");
				let first = |path: Option<&String>| path.is_some_and(|it| it.starts_with(&within));
				!at.is_empty()
					&& self.layout.folder_at(at).is_some()
					&& !changed.contains(at)
					&& !first(self.found.range(within.clone()..).next())
					&& !self.repositories.iter().any(|path| first(Some(path)))
					&& !first((self.folders.range(within.clone()..).next()).map(|(path, _)| path))
			})
			.map(|at| format!("{at}/"))
	}
}

/// Walks the place at `root`, by a glance where a pacing says that this will do.
fn walk_paced(
	pacing: Option<&Pacing<'_>>,
	entries: &BTreeMap<String, Entry>,
	(root, left_out, apart): (&Path, &BTreeSet<String>, &[PathBuf]),
) -> Walked {
	if pacing.is_some_and(Pacing::glances) {
		glance_beside(entries, root, left_out, apart)
	} else {
		walk(root, left_out, apart)
	}
}

/// Walks the place at `root` by what its folders list of the files, and looks at each file itself
/// that is not as the index has it by that.
fn glance_beside(
	entries: &BTreeMap<String, Entry>,
	root: &Path,
	left_out: &BTreeSet<String>,
	apart: &[PathBuf],
) -> Walked {
	let mut walked = glance(root, left_out, apart);
	let skipped = &mut walked.skipped;
	walked.found.retain(|path, at| {
		let is_held = entries.get(path).is_some_and(|entry| {
			at.kind == FoundKind::File && at.size == entry.size && at.modified == entry.modified
		});
		if is_held {
			return true;
		}
		match look(&at.on_disk) {
			Ok(looked) => {
				*at = looked;
				true
			}
			Err(why) => {
				skipped.push((path.clone(), why));
				false
			}
		}
	});
	walked
}

/// Finds what changed in a place and is not due yet, which joins those `seen`, so that it is
/// neither read nor taken for gone: a file that is gone too, while one with its number at
/// another path is not due. In a place by commits, whose saves are only kept, no save is due to
/// be recorded. Without a pacing, everything is.
///
/// What is due to be kept as a save meanwhile joins those to keep, but for what `kept`, the
/// last save of each path, holds already.
fn hold_back(
	(pacing, kept): (Option<&Pacing<'_>>, &BTreeMap<String, Save>),
	(entries, found, state): (
		&BTreeMap<String, Entry>,
		&BTreeMap<String, Found>,
		&FolderState,
	),
	seen: &mut BTreeSet<String>,
	compared: &mut Compared,
) {
	let Some(pacing) = pacing else {
		return;
	};
	if pacing.is_on_demand() {
		pacing.set_gone(gone_from((entries, found), &compared.layout));
	}
	let is_due = |path: &str, at: Option<&Found>| {
		if pacing.only_keeps() {
			at.is_none()
		} else {
			pacing.is_due(path, at)
		}
	};
	let mut held_paths = BTreeSet::new();
	let mut gone: BTreeMap<Number, Vec<(&String, &Entry)>> = BTreeMap::new();
	let mut resting = BTreeSet::new();
	let mut saved = Vec::new();
	for (held, entry) in entries {
		let path = compared.layout.disk(held);
		if seen.contains(&path) {
			continue;
		}
		let there = (found.get(&path)).filter(|_| compared.layout.is_there(split(held).0));
		let as_held = there.is_some_and(|at| {
			at.size == entry.size && at.modified.is_some() && at.modified == entry.modified
		});
		if !as_held && !is_due(&path, there) {
			resting.insert(path.clone());
			if Standing::of(state, held, entry).is_behind() {
				compared.behind.insert(path.clone());
			}
			saved.extend(there.map(|at| (path.clone(), at, Some((held, entry)))));
		} else if there.is_none() {
			for number in numbers_of(entry, kept.get(&path)) {
				gone.entry(number).or_default().push((held, entry));
			}
		}
		held_paths.insert(path);
	}
	for (path, at) in found {
		if held_paths.contains(path) || seen.contains(path) || is_due(path, Some(at)) {
			continue;
		}
		resting.insert(path.clone());
		let from = (!gone.is_empty())
			.then(|| Number::of(&at.on_disk))
			.flatten()
			.and_then(|number| gone.get(&number));
		let moved = from.into_iter().flatten();
		resting.extend(moved.map(|(held, _)| compared.layout.disk(held)));
		if from.is_some() || !is_passing(split(path).1) {
			saved.push((
				path.clone(),
				at,
				from.and_then(|from| from.first().copied()),
			));
		}
	}
	seen.extend(resting.iter().cloned());
	compared.resting = resting;
	for (path, at, from) in saved {
		let is_kept = at.away || kept.get(&path).is_some_and(|save| is_kept(save, at));
		if is_kept {
			pacing.kept(&path);
		} else if pacing.is_due_to_keep(&path, at) {
			let edit = edit_seen((path, at, from), state, compared);
			compared.to_keep.push(edit);
		}
	}
}

/// An edit that was seen at a path of the disk, and not read: `from` is what the index holds of
/// the copy that it was made in.
fn edit_seen(
	(path, at, from): (String, &Found, Option<(&String, &Entry)>),
	state: &FolderState,
	compared: &Compared,
) -> FoundEdit {
	let in_space = compared.layout.space_path(state, &path);
	let entity = match from {
		Some((_, entry)) => Some(entry.entity),
		None => (state.by_path.get(&in_space)).map(|current| current.entity),
	};
	let file = (path.as_str(), in_space.as_str());
	let secret = is_secret_there((file, entity, &at.kind), state, &compared.rules);
	// One of another length holds something else for certain.
	let version = from
		.filter(|(_, entry)| entry.size == at.size)
		.map(|(_, entry)| entry.version.clone());
	let held = from.map(|(held, _)| held.clone());
	FoundEdit::seen(path, at.clone(), (entity, held, version), secret)
}

/// Leaves out of what a live place holds the files that programs write for a while, as their
/// names say, but for those that the place holds or `tracked` has, by path on the disk, and one
/// that such a file was renamed to.
fn leave_out_passing(
	tracked: &BTreeMap<String, Option<&Entry>>,
	found: &mut BTreeMap<String, Found>,
	compared: &mut Compared,
) {
	let is_new = |path: &str| is_passing(split(path).1) && !tracked.contains_key(path);
	compared.skipped.retain(|(path, _)| !is_new(path));
	if !found.keys().any(|path| is_new(path)) {
		return;
	}
	let renamed: BTreeSet<Number> = (tracked.iter())
		.filter(|(path, _)| !found.contains_key(*path))
		.filter_map(|(_, entry)| entry.as_ref()?.number)
		.collect();
	found.retain(|path, at| {
		!is_new(path)
			|| (!renamed.is_empty()
				&& Number::of(&at.on_disk).is_some_and(|number| renamed.contains(&number)))
	});
}

/// The paths on the disk of the files that the index holds and that are neither there nor,
/// as their numbers tell, at another path of the place.
fn gone_from(
	(entries, found): (&BTreeMap<String, Entry>, &BTreeMap<String, Found>),
	layout: &Layout,
) -> BTreeSet<String> {
	let held: BTreeMap<String, &Entry> = (entries.iter())
		.map(|(held, entry)| (layout.disk(held), entry))
		.collect();
	let mut gone: Vec<(&String, &Entry)> = (held.iter())
		.filter(|(path, _)| !found.contains_key(*path))
		.map(|(path, entry)| (path, *entry))
		.collect();
	if !gone.is_empty() {
		let numbers: BTreeSet<Number> = (found.iter())
			.filter(|(path, _)| !held.contains_key(*path))
			.filter_map(|(_, at)| Number::of(&at.on_disk))
			.collect();
		gone.retain(|(_, entry)| (entry.number).is_none_or(|number| !numbers.contains(&number)));
	}
	gone.into_iter().map(|(path, _)| path.clone()).collect()
}

/// Leaves out the changes of a live place's folders that are not due yet. One that something
/// due is in is due with it, and one that is gone waits for what was in it.
fn hold_folders_back(pacing: Option<&Pacing<'_>>, compared: &mut Compared) {
	let Some(pacing) = pacing.filter(|pacing| !pacing.only_keeps()) else {
		return;
	};
	let resting = &mut compared.resting;
	let mut due: BTreeSet<String> = (compared.pending.iter().map(|pending| &pending.path))
		.chain(&compared.repositories)
		.cloned()
		.collect();
	let mut left = Vec::new();
	// The deepest first.
	for folder in std::mem::take(&mut compared.folders_pending)
		.into_iter()
		.rev()
	{
		let within = format!("{}/", folder.path);
		let holds = |paths: &BTreeSet<String>| {
			(paths.range(within.clone()..).next()).is_some_and(|path| path.starts_with(&within))
		};
		let is_there = folder.change != Change::Deleted;
		let has_rested = pacing.is_folder_due(&folder.path, is_there);
		let is_due = if is_there {
			has_rested || holds(&due)
		} else {
			has_rested && !holds(resting)
		};
		if is_due || folder.stale {
			due.insert(within);
			left.push(folder);
		} else {
			resting.insert(within);
		}
	}
	left.reverse();
	compared.folders_pending = left;
}

/// Compares the copies that the index holds, where their folders are now, and says which are
/// gone. Those in `seen` cannot be looked at, and the others looked at join them.
fn compare_held(
	entries: &BTreeMap<String, Entry>,
	found: &BTreeMap<String, Found>,
	against: &Against<'_>,
	seen: &mut BTreeSet<String>,
	compared: &mut Compared,
) -> Vec<Gone> {
	let unreachable = seen.clone();
	let mut gone = Vec::new();
	for (held, entry) in entries {
		let path = compared.layout.disk(held);
		if unreachable.contains(&path) {
			continue;
		}
		let there = found
			.get(&path)
			.filter(|_| compared.layout.is_there(split(held).0));
		if let Some(at) = there {
			seen.insert(path.clone());
			compare_indexed((held, entry), (path, at), against, compared);
		} else {
			gone.push(Gone {
				held: held.clone(),
				path,
				entry: entry.clone(),
			});
		}
	}
	gone
}

/// Takes copies that are where the space has their files now, and which the index holds where
/// they were, as after a pull that was cut short, out of those that are `gone`: they are held
/// there from now on.
fn take_moved(
	(entries, found): (&BTreeMap<String, Entry>, &BTreeMap<String, Found>),
	places: &BTreeMap<String, String>,
	against: &Against<'_>,
	seen: &mut BTreeSet<String>,
	(gone, compared): (&mut Vec<Gone>, &mut Compared),
) {
	gone.retain(|gone| {
		let now = against.state.by_entity.get(&gone.entry.entity);
		let there = now.and_then(|path| {
			let path = layout::on_disk(places, path);
			let held = compared.layout.held_path(&path)?;
			let at = found.get(&path)?;
			let free = !seen.contains(&path) && !entries.contains_key(&held);
			let is_copy = free && is_copy_of(&gone.entry, (&path, at), against.hashes);
			is_copy.then_some((path, held, at))
		});
		let Some((path, held, at)) = there else {
			return true;
		};
		seen.insert(path.clone());
		compared.forgotten.push(gone.held.clone());
		compared.refreshed.push((held.clone(), gone.entry.clone()));
		compare_indexed((&held, &gone.entry), (path, at), against, compared);
		false
	});
}

/// Finds the path that the space has for each change, and whether a pull would bring something
/// there: a file where another device made a folder; or one deleted of which another device's
/// commit says something that has not all arrived.
fn place_in_space(state: &FolderState, compared: &mut Compared) {
	for pending in &mut compared.pending {
		pending.in_space = compared.layout.space_path(state, &pending.path);
		pending.stale |= match pending.change {
			Change::New | Change::Moved { .. } => state.folders.contains_key(&pending.in_space),
			Change::Deleted => {
				(pending.entity).is_some_and(|entity| state.awaited.contains_key(&entity))
			}
			_ => false,
		};
	}
}

/// Forgets what is gone from the copy of a folder that has a place of its own: the copy goes
/// too, so nothing of that is a deletion.
fn forget_leaving(state: &FolderState, compared: &mut Compared) {
	if state.leaving.is_empty() {
		return;
	}
	let forgotten = &mut compared.forgotten;
	compared.pending.retain(|pending| {
		let is_forgotten = pending.change == Change::Deleted && state.is_leaving(&pending.in_space);
		if is_forgotten {
			forgotten.extend(pending.held.clone());
		}
		!is_forgotten
	});
}

impl Library {
	/// Compares the copy of a folder at `root` with the space's state of it and the index: what
	/// a commit would record, what changed in the space meanwhile, and the index's entries to
	/// write for copies found as a version of the space.
	///
	/// No copy that holds content in `purged`, of the kind it would be, is ever a change to
	/// commit. With `read_new`, every new file is read, as a commit must to tell whether it
	/// holds purged content. What stopped clones left in the copy goes; the caller holds the
	/// lock of the places.
	pub(super) fn compare(
		&self,
		space: SpaceId,
		(folder, root): (EntityId, &Path),
		state: &FolderState,
		index: &Index,
		(purged, read_new): (&Purged, bool),
	) -> Result<Compared, NodeError> {
		let looking = (purged, read_new, None);
		self.compare_due(space, (folder, root), state, index, looking)
	}

	/// Compares a live place as [`Library::compare`] does, but takes no change that is not due
	/// yet, where a [`Pacing`] tells: such a file is neither read nor missed, and
	/// [`Compared::resting`] lists it.
	pub(super) fn compare_due(
		&self,
		space: SpaceId,
		(folder, root): (EntityId, &Path),
		state: &FolderState,
		index: &Index,
		(purged, read_new, pacing): (&Purged, bool, Option<&Pacing<'_>>),
	) -> Result<Compared, NodeError> {
		// Before anything is read: a copy changed after this is read again.
		let read_at = nanos(SystemTime::now()).unwrap_or(0);
		let left_out = self.left_out(space, folder, root, index)?;
		let mut entries = index.entries(folder)?;
		let Walked {
			mut found,
			skipped,
			repositories,
			mut folders,
			clones,
			aside,
		} = walk_paced(pacing, &entries, (root, &left_out, &self.apart()));
		for hidden in clones {
			remove_stopped_clone(&hidden);
		}
		let listings = Listings::apart(&self.apart());
		let saved = self.last_saves(folder);
		let hashes = Hashes::new(pacing.map(Pacing::turn), &saved);
		let there = (&mut found, &mut folders);
		let links = own::take_links((root, &listings), (state, &index.folders(folder)?), there);
		let layout = find_layout(
			(folder, root),
			state,
			index,
			(&folders, &found, &links),
			(&listings, &hashes),
		)?;
		let mut compared = Compared {
			skipped,
			repositories,
			folders,
			known: index.knows(folder)?,
			read_at,
			rules: Rules::of_copy(&found),
			layout,
			..Compared::default()
		};
		compared.skipped.extend(state.unshown.iter().cloned());
		let marked = index.marked(folder)?;
		show_marked(marked, (root, &listings), (&mut found, &mut compared));
		// A path the space holds stays in it whatever `.nibignore` came to say, so it is looked
		// at where the walk did not go: name by name, as its folders list them.
		let places = compared.layout.of_space(state);
		own::leave_out_beside_links((state, &links), &places, &mut found, &mut compared);
		let apart = self.apart();
		let place = Place {
			root,
			apart: &apart,
		};
		let aside = (&aside, &places, state);
		bring_back_aside(place, aside, (&mut entries, &mut found), &mut compared);
		let in_state: BTreeMap<String, &Current> = (state.by_path.iter())
			.map(|(path, current)| (layout::on_disk(&places, path), current))
			.collect();
		let held = (entries.iter()).map(|(held, entry)| (compared.layout.disk(held), Some(entry)));
		let shown = in_state.keys().map(|path| (path.clone(), None));
		let tracked: BTreeMap<String, Option<&Entry>> = shown.chain(held).collect();
		if (index.places(space)?.get(&folder)).is_some_and(|kept| kept.mode.is_live()) {
			leave_out_passing(&tracked, &mut found, &mut compared);
		}
		let conflicts = index.conflicts(folder)?;
		// What was looked at, first what cannot be reached.
		let mut seen = look_tracked(
			&tracked,
			(root, &listings),
			(purged, &left_out),
			(&mut found, &mut compared),
		);
		let against = Against {
			state,
			known: compared.known,
			read_at,
			hashes: &hashes,
		};
		// The copies that the index holds, where their folders are now.
		hold_back(
			(pacing, &saved),
			(&entries, &found, state),
			&mut seen,
			&mut compared,
		);
		let mut gone = compare_held(&entries, &found, &against, &mut seen, &mut compared);
		take_moved(
			(&entries, &found),
			&places,
			&against,
			&mut seen,
			(&mut gone, &mut compared),
		);
		self.compare_the_rest(
			space,
			(in_state, &gone),
			(&entries, &found),
			&conflicts,
			&against,
			(&mut seen, &mut compared),
		)?;
		let new = not_seen(&found, &seen);
		pair_moves((new, gone), &against, read_new, &mut compared);
		settle_changes((state, &conflicts, purged), pacing, &found, &mut compared);
		compared.read = hashes.read();
		compared.take_saves(saved, (&entries, &found), state);
		// Moved, not copied: what a status lists of every file is told from it.
		compared.found = found.into_keys().collect();
		compared.left_out = left_out;
		Ok(compared)
	}

	/// Compares what the space holds where the index has nothing: a copy there, which joins
	/// those `seen`, or else what a pull is to write.
	fn compare_the_rest(
		&self,
		space: SpaceId,
		(in_state, gone): (BTreeMap<String, &Current>, &[Gone]),
		(entries, found): (&BTreeMap<String, Entry>, &BTreeMap<String, Found>),
		conflicts: &BTreeMap<String, Unsettled>,
		against: &Against<'_>,
		(seen, compared): (&mut BTreeSet<String>, &mut Compared),
	) -> Result<(), NodeError> {
		let missing: BTreeSet<&String> = gone.iter().map(|gone| &gone.path).collect();
		for (path, current) in in_state {
			let held = compared.layout.held_path(&path);
			let is_held = held.as_ref().is_some_and(|held| entries.contains_key(held));
			if seen.contains(&path) || is_held || missing.contains(&path) {
				continue;
			}
			if let Some(at) = found.get(&path) {
				seen.insert(path.clone());
				self.compare_unindexed(space, current, (path, at), against, compared)?;
			} else if current.version.is_some()
				&& !held.is_some_and(|held| conflicts.contains_key(&held))
			{
				// A file whose content a purge took away has nothing to write.
				compared.behind.insert(path);
			}
		}
		Ok(())
	}

	/// Compares the copy at a path that the index does not hold, where the space holds
	/// `current`.
	fn compare_unindexed(
		&self,
		space: SpaceId,
		current: &Current,
		(path, at): (String, &Found),
		against: &Against<'_>,
		compared: &mut Compared,
	) -> Result<(), NodeError> {
		let state = against.state;
		let version = current.version.as_ref();
		// The executable bit that the copy has, or where the system keeps none, the one
		// recorded.
		let executable = at.executable.unwrap_or(is_executable(version));
		let Some((copy, hash)) = copy_of(&path, at, (None, executable), against, compared) else {
			return Ok(());
		};
		let held = compared.layout.held_path(&path);
		let looked = Looked {
			path,
			held,
			at,
			copy,
			hash,
			executable,
			read_at: against.read_at,
		};
		let from = (current.entity, version);
		let seen = || (false, state.all_heads(current.entity));
		if version.is_none() {
			// The content it was edited from was purged: which version it was, nobody knows.
			let change = looked.pending(Change::Unknown, from, seen());
			compared.pending.push(change);
		} else if version == Some(&looked.copy) {
			let entry = looked.as_space(state, current.entity);
			looked.refresh(entry, compared);
		} else if against.known {
			// Never written here: added here and elsewhere, which a pull tells apart.
			let unseen = (true, BTreeSet::new());
			let change = looked.pending(Change::New, from, unseen);
			compared.pending.push(change);
		} else if let Some(past) =
			self.past_version(space, current.entity, (&looked.copy, looked.at.away))?
		{
			// The copy holds an older version: the space changed since it was written.
			compared.behind.insert(looked.path.clone());
			let heads = self.heads_holding(space, current.entity, &past)?;
			let entry = looked.entry((current.entity, past), (heads, Vec::new()));
			looked.refresh(entry, compared);
		} else if version.is_some_and(|version| same_content(&looked.copy, version)) {
			let change = Change::Executable(looked.executable);
			compared.pending.push(looked.pending(change, from, seen()));
		} else {
			let change = looked.pending(Change::Unknown, from, seen());
			compared.pending.push(change);
		}
		Ok(())
	}

	/// The version of a file of a space that a copy holds, if it is one the file had, and
	/// one whose content the store holds: its content then, with the copy's executable bit.
	/// A value with no content behind it, as any replica of the space may state, an AI
	/// agent's too, or none but by a key's word, which reading the store's copy tells, makes
	/// no copy an older version, which an update would write over beyond recall. Of a file on
	/// demand whose content is `away` nothing would be lost, so its name is enough.
	pub(super) fn past_version(
		&self,
		space: SpaceId,
		entity: EntityId,
		(copy, away): (&Version, bool),
	) -> Result<Option<Version>, NodeError> {
		let Version::File { content, .. } = copy else {
			return Ok(None);
		};
		let Some(history) = self.history(space, entity, Some(&CONTENT))? else {
			return Ok(None);
		};
		let had = history
			.fields
			.iter()
			.flat_map(|field| &field.values)
			.any(|past| past.value.as_content() == Some(*content));
		let reads = |mut reader| io::copy(&mut reader, &mut io::sink()).is_ok();
		// What a file on demand stands for is as the space has it, wherever its content is.
		let held = had && (away || self.space(space)?.open_any(content).is_ok_and(reads));
		Ok(held.then(|| copy.clone()))
	}

	/// The statements, current or past, that gave a file or a link the version that a copy
	/// holds: what the copy builds on, where the index does not say.
	pub(super) fn heads_holding(
		&self,
		space: SpaceId,
		entity: EntityId,
		version: &Version,
	) -> Result<BTreeSet<StatementId>, NodeError> {
		let state = self.space(space)?.stored.log().state();
		let storage = state.storage();
		let (fields, value) = match version {
			Version::File { content, .. } => {
				(vec![CONTENT, SECRET_CONTENT], Value::content(*content))
			}
			Version::Link { target } => (vec![LINK_TARGET], Value::Text(target.clone())),
		};
		let mut heads = BTreeSet::new();
		for field in fields {
			for id in storage.of_field(entity, &field)? {
				if storage
					.get(id)?
					.is_some_and(|recorded| recorded.statement.value.is_same(&value))
				{
					heads.insert(id);
				}
			}
		}
		Ok(heads)
	}
}

/// Where the folders that a place holds are on the disk, as a walk found it. Folders that are
/// on the disk where the space has them now, and which the index holds where they were, as
/// after a pull that was cut short, are held there from now on.
pub(super) fn find_layout(
	(folder, root): (EntityId, &Path),
	state: &FolderState,
	index: &Index,
	(folders, found, links): (&BTreeMap<String, PathBuf>, &BTreeMap<String, Found>, &Links),
	(listings, hashes): (&Listings, &Hashes<'_>),
) -> Result<Layout, NodeError> {
	let is_there = |path: &str| match located_in(listings, root, path) {
		Located::Here(at) => fs::symlink_metadata(at).is_ok_and(|metadata| metadata.is_dir()),
		Located::Absent => false,
		// What cannot be read is not taken as gone.
		Located::Unknown(_) => true,
	};
	let there = OnDisk {
		folders,
		found,
		links,
		is_there: &is_there,
		hashes,
	};
	let mut tried = 0;
	loop {
		let held = index.folders(folder)?;
		let most = held.len();
		let mut layout = Layout::find(held, &index.entries(folder)?, there);
		layout.adopt(state, (folders, links));
		let in_line = layout.in_line(state);
		if in_line.is_empty() || tried > most {
			return Ok(layout);
		}
		index.rename_folders(folder, &in_line)?;
		tried += 1;
	}
}

/// A copy as a comparison found it: at its path, what it holds, with its hash if it was read,
/// and its executable bit.
struct Looked<'a> {
	path: String,
	/// Where the place holds it, or would: `None` if it is in a folder that is new here.
	held: Option<String>,
	at: &'a Found,
	copy: Version,
	hash: Option<Hash>,
	executable: bool,
	/// When the comparison began.
	read_at: i64,
}

impl Looked<'_> {
	/// The index's entry of the copy, as found, holding `version` of `entity`, built on
	/// `heads`, which merges `parts`.
	fn entry(
		&self,
		(entity, version): (EntityId, Version),
		(heads, parts): (BTreeSet<StatementId>, Vec<Hash>),
	) -> Entry {
		Entry {
			entity,
			version,
			size: self.at.size,
			modified: self.at.modified,
			read_at: self.read_at,
			number: Number::of(&self.at.on_disk),
			heads,
			parts,
			arrivals: Arrivals::default(),
		}
	}

	/// The entry of a copy that holds the space's version: of what clashes, the first, as a
	/// clone writes it, so that a pull brings the rest.
	fn as_space(&self, state: &FolderState, entity: EntityId) -> Entry {
		let version = self.copy.clone();
		if state.clashes(entity) {
			self.entry((entity, version), (state.first_of(entity).0, Vec::new()))
		} else {
			let built_on = (state.all_heads(entity), state.parts_of(entity));
			self.entry((entity, version), built_on)
		}
	}

	/// Takes the copy as found, with what the index holds of it from now on.
	fn refresh(self, entry: Entry, compared: &mut Compared) {
		if let Some(held) = self.held {
			compared.refreshed.push((held, entry));
		}
	}

	/// A change of the copy to commit, from `base`, of `entity`, refused if `refused` says,
	/// built on `heads`.
	fn pending(
		&self,
		change: Change,
		(entity, base): (EntityId, Option<&Version>),
		(refused, heads): (bool, BTreeSet<StatementId>),
	) -> Pending {
		Pending {
			held: self.held.clone(),
			entity: Some(entity),
			found: Some(self.at.clone()),
			hash: self.hash,
			base: base.cloned(),
			stale: refused,
			heads,
			..Pending::new(self.path.clone(), change)
		}
	}
}

/// Compares the copy found at `path` on the disk, which the index holds at `held` as `entry`.
fn compare_indexed(
	(held, entry): (&str, &Entry),
	(path, at): (String, &Found),
	against: &Against<'_>,
	compared: &mut Compared,
) {
	let state = against.state;
	// This copy's file, where another shares its path, else what the space holds there.
	let own = state.at(entry.entity, held).then(|| Current {
		entity: entry.entity,
		version: state.own.get(&entry.entity).cloned().flatten(),
	});
	let current = own.or_else(|| {
		let path = compared.layout.space_path(state, &path);
		state.by_path.get(&path).cloned()
	});
	let executable = at.executable.unwrap_or(is_executable(Some(&entry.version)));
	let untouched = same_kind(&entry.version, &at.kind) && entry.untouched(at.size, at.modified);
	let known = match entry.version {
		Version::File { content, .. } if untouched => Some(content),
		_ => None,
	};
	let Some((copy, hash)) = copy_of(&path, at, (known, executable), against, compared) else {
		return;
	};
	let looked = Looked {
		path,
		held: Some(held.to_owned()),
		at,
		copy,
		hash,
		executable,
		read_at: against.read_at,
	};
	let standing = Standing::of(state, held, entry);
	// Of files alike at one path, the path's own.
	let entity = match standing {
		Standing::Same(_) => state.beside(entry.entity)[0],
		_ => entry.entity,
	};
	let from = (entity, Some(&entry.version));
	if standing.is_behind() && looked.copy == entry.version {
		compared.behind.insert(looked.path.clone());
	}
	let refused = standing.is_stale();
	if looked.copy == entry.version {
		if !untouched || matches!(standing, Standing::Same(_)) || entity != entry.entity {
			let built_on = (standing.heads(entry), entry.parts.clone());
			let mut refreshed = looked.entry((entity, looked.copy.clone()), built_on);
			refreshed.arrivals.clone_from(&entry.arrivals);
			looked.refresh(refreshed, compared);
		}
	} else if let Some(current) = current
		.filter(|current| current.version.as_ref() == Some(&looked.copy))
		.filter(|current| !state.clashes(current.entity))
	{
		// The copy holds the space's version, as a commit or a write here left it before the
		// index was told.
		let refreshed = looked.as_space(state, current.entity);
		looked.refresh(refreshed, compared);
	} else {
		let change = if same_content(&looked.copy, &entry.version) {
			Change::Executable(looked.executable)
		} else {
			Change::Edited
		};
		let mut change = looked.pending(change, from, (refused, standing.heads(entry)));
		change.arrivals.clone_from(&entry.arrivals);
		compared.pending.push(change);
	}
}

/// Whether what was found at a path is the copy that an entry is of, moved there: the same
/// file by its number, or one with the same content or target.
fn is_copy_of(entry: &Entry, (path, at): (&str, &Found), hashes: &Hashes<'_>) -> bool {
	if !same_kind(&entry.version, &at.kind) {
		return false;
	}
	if entry.number.is_some() && entry.number == Number::of(&at.on_disk) {
		return true;
	}
	match (&entry.version, &at.kind) {
		(Version::File { content, .. }, FoundKind::File) => {
			at.size == entry.size && hashes.of(path, at).is_ok_and(|hash| hash == *content)
		}
		(Version::Link { target }, FoundKind::Link(there)) => target == there,
		_ => false,
	}
}

/// The version that the copy at a path holds, and its hash if it was read: of a file whose
/// content the index knows, as it says, and of another, as reading it tells; `None` if it
/// cannot be read, which is recorded.
fn copy_of(
	path: &str,
	at: &Found,
	(known, executable): (Option<Hash>, bool),
	against: &Against<'_>,
	compared: &mut Compared,
) -> Option<(Version, Option<Hash>)> {
	let file = |content| Version::File {
		content,
		executable,
	};
	match (&at.kind, known) {
		(FoundKind::Link(target), _) => {
			let target = target.clone();
			Some((Version::Link { target }, None))
		}
		(FoundKind::File, Some(content)) => Some((file(content), None)),
		(FoundKind::File, None) => match against.hashes.of(path, at) {
			Ok(content) => Some((file(content), Some(content))),
			Err(why) => {
				compared.skipped.push((path.to_owned(), why));
				None
			}
		},
	}
}

/// Whether two versions are of one kind: both files, or both links.
fn of_one_kind(one: Option<&Version>, other: Option<&Version>) -> bool {
	matches!(
		(one, other),
		(Some(Version::File { .. }), Some(Version::File { .. }))
			| (Some(Version::Link { .. }), Some(Version::Link { .. }))
	)
}

/// The file that stays of several at one path once their clash is settled, and those that go:
/// of one kind, secret or not, the one recorded first, so that two devices that settle it
/// apart keep the same; of different kinds, the one whose side the person chose.
fn kept_of(state: &FolderState, conflict: &Unsettled) -> (EntityId, Vec<EntityId>) {
	let all: Vec<EntityId> = std::iter::once(conflict.entity)
		.chain(conflict.others.iter().copied())
		.collect();
	let own = |entity: EntityId| state.own.get(&entity).and_then(Option::as_ref);
	let alike = all.iter().all(|&other| {
		state.is_secret(other) == state.is_secret(conflict.entity)
			&& of_one_kind(own(other), own(conflict.entity))
	});
	let kept = if alike {
		state
			.beside(conflict.entity)
			.into_iter()
			.find(|entity| all.contains(entity))
			.unwrap_or(conflict.entity)
	} else {
		conflict.entity
	};
	(
		kept,
		all.into_iter().filter(|other| *other != kept).collect(),
	)
}

/// The changes of folders to list beside `listed`, the changes of files, each with a `/` after
/// its path: a move always; a new folder only where nothing in it is listed; and a deleted
/// one only where no deletion in it is, nor of a folder it is in.
pub(super) fn folder_changes(
	folders: &[PendingFolder],
	listed: &[PlaceChange],
) -> Vec<PlaceChange> {
	let mut coming: BTreeSet<&str> = BTreeSet::new();
	let mut going: BTreeSet<&str> = BTreeSet::new();
	for change in listed {
		if change.change == Change::Deleted {
			going.insert(&change.path);
		} else {
			coming.insert(&change.path);
		}
	}
	let deleted: BTreeSet<&str> = (folders.iter())
		.filter(|folder| folder.change == Change::Deleted)
		.map(|folder| folder.path.as_str())
		.collect();
	coming.extend(
		(folders.iter())
			.filter(|folder| folder.change != Change::Deleted)
			.map(|folder| folder.path.as_str()),
	);
	let any_in = |paths: &BTreeSet<&str>, folder: &str| {
		let within = format!("{folder}/");
		(paths.range(within.as_str()..).next()).is_some_and(|path| path.starts_with(&within))
	};
	(folders.iter())
		.filter(|folder| match folder.change {
			Change::New => !any_in(&coming, &folder.path),
			Change::Deleted => {
				let mut at = split(&folder.path).0;
				while !at.is_empty() {
					if deleted.contains(at) {
						return false;
					}
					at = split(at).0;
				}
				!any_in(&going, &folder.path)
			}
			_ => true,
		})
		.map(|folder| PlaceChange {
			path: format!("{}/", folder.path),
			change: folder.change.clone(),
		})
		.collect()
}

/// The folders among `new` that a commit records: those that hold something that it takes, at
/// any depth, and those that hold nothing at all. One in which `.nibignore` or NibKeep leaves
/// out all there is stays out, as a build's output.
fn with_something<'a>(compared: &Compared, new: &'a BTreeSet<String>) -> Vec<&'a String> {
	let mut held: BTreeSet<&str> = BTreeSet::new();
	let here = (compared.pending.iter())
		.filter(|pending| pending.found.is_some())
		.map(|pending| pending.path.as_str())
		.chain(compared.repositories.iter().map(String::as_str));
	for path in here {
		let mut at = split(path).0;
		while !at.is_empty() && held.insert(at) {
			at = split(at).0;
		}
	}
	let mut recorded = Vec::new();
	// The folders in one come before it.
	for path in new.iter().rev() {
		let is_empty = || {
			let on_disk = compared.folders.get(path)?;
			Some(fs::read_dir(on_disk).ok()?.next().is_none())
		};
		if held.contains(path.as_str()) || is_empty().unwrap_or(false) {
			held.insert(split(path).0);
			recorded.push(path);
		}
	}
	recorded.reverse();
	recorded
}

/// What is in the folder and was not looked at: the files that are new there.
fn not_seen(found: &BTreeMap<String, Found>, seen: &BTreeSet<String>) -> Vec<(String, Found)> {
	(found.iter())
		.filter(|(path, _)| !seen.contains(*path))
		.map(|(path, at)| (path.clone(), at.clone()))
		.collect()
}

/// Finds what changed of the folders themselves: those new, moved or gone here, and those to
/// which a pull would bring something.
fn compare_folders(state: &FolderState, compared: &mut Compared) {
	let layout = &compared.layout;
	// Where the space has a folder that the place holds, if it still has it.
	let in_space = |held: &str| {
		(layout.held.get(held)?.entities.iter()).find_map(|entity| state.folder_at.get(entity))
	};
	let mut pending = Vec::new();
	for (held, path) in layout.moved() {
		pending.push(PendingFolder {
			path: path.to_owned(),
			held: Some(held.to_owned()),
			change: Change::Moved {
				from: format!("{held}/"),
			},
			stale: in_space(held).is_none_or(|now| now != held),
			on_disk: None,
		});
	}
	let mut behind = Vec::new();
	let mut forgotten = Vec::new();
	for held in layout.gone() {
		match in_space(held) {
			// Deleted there too.
			None => forgotten.push(held.to_owned()),
			// No deletion here takes a folder away that has a place of its own.
			Some(now) if state.holds_own_place(now) => {
				behind.push(layout.disk(held));
				forgotten.push(held.to_owned());
			}
			Some(now) => pending.push(PendingFolder {
				path: layout.disk(held),
				held: Some(held.to_owned()),
				change: Change::Deleted,
				stale: now != held,
				on_disk: None,
			}),
		}
	}
	for path in with_something(compared, &layout.new) {
		pending.push(PendingFolder {
			path: path.clone(),
			held: None,
			change: Change::New,
			stale: state.by_path.contains_key(&layout.space_path(state, path)),
			on_disk: compared.folders.get(path).cloned(),
		});
	}
	// What a pull would do to folders that nothing else tells: one another device made, moved
	// or deleted, with nothing in it that came, moved or went.
	let told = |path: &str, behind: &BTreeSet<String>| {
		let within = format!("{path}/");
		behind
			.range(within.clone()..)
			.next()
			.is_some_and(|behind| behind.starts_with(&within))
	};
	for (held, folder) in (layout.held.iter()).filter(|(held, _)| layout.is_there(held)) {
		let now = in_space(held);
		let leads_elsewhere = (folder.leads_to.as_ref())
			.is_some_and(|to| now.is_some_and(|now| state.linked.get(now) != Some(to)));
		if leads_elsewhere || !held.is_empty() && now.is_none_or(|now| now != held) {
			behind.push(layout.disk(held));
		}
	}
	// A copy whose folder has a place of its own is behind until a link is in its stead.
	behind.extend(state.leaving.keys().map(|path| {
		let held = (layout.held.keys()).find(|held| in_space(held) == Some(path));
		held.map_or_else(|| path.clone(), |held| layout.disk(held))
	}));
	let held: BTreeSet<EntityId> = (layout.held.values())
		.flat_map(|folder| folder.entities.iter().copied())
		.collect();
	for (path, at) in layout.of_space(state) {
		let known = state.folders[&path]
			.iter()
			.any(|entity| held.contains(entity));
		if !known && !compared.folders.contains_key(&at) {
			behind.push(at);
		}
	}
	// The deepest first: a folder that holds one listed is told by it.
	behind.sort();
	for path in behind.into_iter().rev() {
		if !told(&path, &compared.behind) {
			compared.behind.insert(format!("{path}/"));
		}
	}
	for held in forgotten {
		compared.layout.forget(&held);
	}
	pending.sort_by(|a, b| a.path.cmp(&b.path));
	compared.folders_pending = pending;
}

/// Takes in the conflicts of the copy: a change at a path with one that waits for the person
/// is unsettled, which no commit records; a settled one is a change to commit, whatever the
/// copy holds, which records the settlement.
fn apply_conflicts(
	conflicts: &BTreeMap<String, Unsettled>,
	state: &FolderState,
	found: &BTreeMap<String, Found>,
	compared: &mut Compared,
) {
	for (held, conflict) in conflicts {
		let path = compared.layout.disk(held);
		let clashes = [
			(conflict.clashes.content, PlaceClash::Content),
			(conflict.clashes.files, PlaceClash::Files),
			(conflict.clashes.revert, PlaceClash::Revert),
		];
		compared.conflicts.push(PlaceConflict {
			path: path.clone(),
			clashes: clashes
				.into_iter()
				.filter_map(|(clashes, what)| clashes.then_some(what))
				.collect(),
			settled: conflict.settled,
		});
		// What came since the conflict was written, which a pull takes in.
		let more = !state.by_entity.contains_key(&conflict.entity)
			|| !state.all_heads(conflict.entity).is_subset(&conflict.heads);
		if more {
			compared.behind.insert(path.clone());
		}
		let at = found.get(&path);
		let position = compared.pending.iter().rposition(|pending| {
			pending.path == path
				|| matches!(&pending.change, Change::Moved { from } if from == held)
		});
		let position = position.unwrap_or_else(|| {
			let change = if at.is_some() {
				Change::Edited
			} else {
				Change::Deleted
			};
			compared.pending.push(Pending {
				held: Some(held.clone()),
				in_space: compared.layout.space_path(state, &path),
				entity: Some(conflict.entity),
				found: at.cloned(),
				base: conflict.left.clone(),
				..Pending::new(path.clone(), change)
			});
			compared.pending.len() - 1
		});
		let pending = &mut compared.pending[position];
		pending.stale = more;
		if !conflict.settled {
			pending.unsettled = true;
			continue;
		}
		let (kept, others) = kept_of(state, conflict);
		pending.entity = Some(kept);
		pending.heads.clone_from(&conflict.heads);
		if pending.found.is_some() && !matches!(pending.change, Change::Moved { .. }) {
			pending.change = Change::Edited;
		}
		pending.settles = Some(Settles { others });
	}
	// What the paths of unsettled conflicts hold is not behind beside them.
	compared.pending.sort_by(|a, b| a.path.cmp(&b.path));
}

/// Pairs what is new in a copy with what is gone from it, as moves: by the numbers that the
/// file system knows files by, which stay with a file that was edited too, and then by the
/// same content, or the same link's target. The rest stays new or deleted. Only a new file
/// that moved so, or of the size of one that is gone, is read.
fn pair_moves(
	(new, gone): (Vec<(String, Found)>, Vec<Gone>),
	against: &Against<'_>,
	read_new: bool,
	compared: &mut Compared,
) {
	let state = against.state;
	// A copy deleted here of what the space no longer holds, deleted there too, or moved
	// where this comparison found its copy, needs nothing committed.
	let found_elsewhere: BTreeSet<EntityId> = compared
		.refreshed
		.iter()
		.map(|(_, entry)| entry.entity)
		.collect();
	let (mut gone, agreed): (Vec<Gone>, Vec<Gone>) = gone.into_iter().partition(|gone| {
		let entity = gone.entry.entity;
		state.by_entity.contains_key(&entity) && !found_elsewhere.contains(&entity)
	});
	compared
		.forgotten
		.extend(agreed.into_iter().map(|gone| gone.held));
	let mut moved: Vec<Option<(Gone, bool)>> = Vec::new();
	let numbered = gone.iter().any(|gone| gone.entry.number.is_some());
	for (_, at) in &new {
		let number = numbered.then(|| Number::of(&at.on_disk)).flatten();
		let position = number.and_then(|number| {
			(gone.iter()).position(|gone| {
				gone.is_known_by(number, against.hashes) && same_kind(&gone.entry.version, &at.kind)
			})
		});
		moved.push(position.map(|position| (gone.remove(position), true)));
	}
	let sizes: BTreeSet<u64> = gone.iter().map(|gone| gone.entry.size).collect();
	for ((path, at), mut from) in new.into_iter().zip(moved) {
		let wanted = from.is_some() || read_new || sizes.contains(&at.size);
		let known = (from.as_ref()).and_then(|(gone, _)| gone.content_at(&at));
		let copy = if wanted || matches!(at.kind, FoundKind::Link(_)) {
			let executable = at.executable.unwrap_or(false);
			match copy_of(&path, &at, (known, executable), against, compared) {
				Some(copy) => Some(copy),
				None => continue,
			}
		} else {
			None
		};
		if from.is_none()
			&& let Some((copy, _)) = &copy
		{
			let name = split(&path).1;
			let same = |gone: &Gone| same_content(copy, &gone.entry.version);
			let position = (gone.iter())
				.position(|gone| same(gone) && split(&gone.held).1 == name)
				.or_else(|| gone.iter().position(same));
			from = position.map(|position| (gone.remove(position), false));
		}
		let hash = copy.as_ref().and_then(|(_, hash)| *hash);
		let Some((from, by_number)) = from else {
			compared.pending.push(Pending {
				found: Some(at),
				hash,
				..Pending::new(path, Change::New)
			});
			continue;
		};
		let standing = Standing::of(state, &from.held, &from.entry);
		let edited =
			by_number && copy.is_some_and(|(copy, _)| !same_content(&copy, &from.entry.version));
		let moved = Pending {
			held: Some(from.held.clone()),
			entity: Some(from.entry.entity),
			found: Some(at),
			hash,
			base: Some(from.entry.version.clone()),
			stale: standing.is_behind(),
			alone: edited,
			heads: standing.heads(&from.entry),
			arrivals: from.entry.arrivals.clone(),
			..Pending::new(path, Change::Moved { from: from.held })
		};
		let version = edited.then(|| Pending {
			change: Change::Edited,
			alone: false,
			..moved.clone()
		});
		compared.pending.push(moved);
		compared.pending.extend(version);
	}
	for gone in gone {
		let standing = Standing::of(state, &gone.held, &gone.entry);
		compared.pending.push(Pending {
			held: Some(gone.held),
			entity: Some(gone.entry.entity),
			base: Some(gone.entry.version.clone()),
			stale: standing.is_behind(),
			heads: standing.heads(&gone.entry),
			..Pending::new(gone.path, Change::Deleted)
		});
	}
}

/// Settles which changes are of secret files, leaves out those that hold purged content of
/// their kind, which is never committed again, from whichever copy, and tells whether the
/// index holds the whole copy again: an index lost, and rebuilt, does once every copy is a
/// version it knows.
fn settle_secrets_and_purges(state: &FolderState, purged: &Purged, compared: &mut Compared) {
	for pending in &mut compared.pending {
		pending.secret = secrecy(pending, state, &compared.rules);
	}
	let (kept, refused): (Vec<Pending>, Vec<Pending>) = std::mem::take(&mut compared.pending)
		.into_iter()
		.partition(|pending| {
			pending
				.hash
				.is_none_or(|hash| !purged.contains(&hash, pending.secret))
		});
	compared.pending = kept;
	for pending in refused {
		let why = "it holds content that was purged".to_owned();
		compared.skipped.push((pending.path, why));
	}
	compared.pending.sort_by(|a, b| a.path.cmp(&b.path));
	compared.known |= compared
		.pending
		.iter()
		.all(|pending| pending.change != Change::Unknown);
}

/// Whether a change is of a secret file, or would take in one, as the place's rules say: a
/// file still in the space is what its first commit made it; a new file is secret if a
/// built-in name or a `.nibsecret` file matches its path, or a secret file of the folder had
/// it. A link is never secret.
pub(super) fn secrecy(pending: &Pending, state: &FolderState, rules: &Rules) -> bool {
	let file = (pending.path.as_str(), pending.in_space.as_str());
	let kind = (pending.found.as_ref()).map_or(&FoundKind::File, |found| &found.kind);
	let is_known = (pending.entity).is_some_and(|entity| state.by_entity.contains_key(&entity));
	(pending.change != Change::Deleted || is_known)
		&& is_secret_there((file, pending.entity, kind), state, rules)
}

/// Whether what is at a path, on the disk and in the space, is a secret file, or would go in as
/// one, as [`secrecy`] says.
pub(super) fn is_secret_there(
	((path, in_space), entity, kind): ((&str, &str), Option<EntityId>, &FoundKind),
	state: &FolderState,
	rules: &Rules,
) -> bool {
	if matches!(kind, FoundKind::Link(_)) {
		return false;
	}
	match entity.filter(|entity| state.by_entity.contains_key(entity)) {
		Some(entity) => state.is_secret(entity),
		None => rules.is_secret(path) || state.secret_paths.contains(in_space),
	}
}

/// Tells of the changes that comparing found what the space, the conflicts of the place and
/// the purges make of them, and of its folders which changed.
fn settle_changes(
	(state, conflicts, purged): (&FolderState, &BTreeMap<String, Unsettled>, &Purged),
	pacing: Option<&Pacing<'_>>,
	found: &BTreeMap<String, Found>,
	compared: &mut Compared,
) {
	place_in_space(state, compared);
	forget_leaving(state, compared);
	compare_folders(state, compared);
	hold_folders_back(pacing, compared);
	apply_conflicts(conflicts, state, found, compared);
	settle_secrets_and_purges(state, purged, compared);
}

/// Whether a version is that of an executable file.
pub(super) fn is_executable(version: Option<&Version>) -> bool {
	matches!(
		version,
		Some(Version::File {
			executable: true,
			..
		})
	)
}

/// Whether two versions hold the same content, or the same target, whatever their
/// executable bits.
pub(super) fn same_content(a: &Version, b: &Version) -> bool {
	match (a, b) {
		(Version::File { content: a, .. }, Version::File { content: b, .. }) => a == b,
		(Version::Link { target: a }, Version::Link { target: b }) => a == b,
		_ => false,
	}
}

/// Whether a version and what is on the disk are both files or both links.
fn same_kind(version: &Version, found: &FoundKind) -> bool {
	matches!(
		(version, found),
		(Version::File { .. }, FoundKind::File) | (Version::Link { .. }, FoundKind::Link(_))
	)
}
