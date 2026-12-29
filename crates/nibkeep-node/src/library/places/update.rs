//! Pulling into a place: bringing its copy to the folder as other devices left it, once it
//! synced. Folders come first, moved here with all that is in them, and then files: a copy with
//! no edits moves forward to what the space shows, the merge of branches too; edits not
//! committed go on top of what arrived, and stay uncommitted; and what clashes is kept in the
//! index as three stages, until the person settles it: text against text with Git's conflict
//! markers in the copy, anything else with this copy's version left as it is
//! ([technical design: places]).
//!
//! [technical design: places]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#151-places

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use nibkeep_base::{EntityId, Hash, SpaceId, StatementId};
use nibkeep_crypto::rand_core::CryptoRng;
use nibkeep_log::SpaceState;
use nibkeep_model::Value;
use nibkeep_std::PARTS;
use nibkeep_store::StateFile;

use super::arrange::{Arranged, Holding, arrange, guarded_moves};
use super::branches::{Clashed, Folded, Merge, Piece, VERSIONS, merge, whole};
use super::commit::replacing;
use super::compare::{Compared, is_executable, same_content};
use super::history::READ_LIMIT;
use super::index::{Arrivals, Clashes, Entry, Index, Taken, Taking, Unsettled, Version};
use super::layout::is_within;
use super::locate::{Located, located};
use super::own;
use super::pace::{Pacing, Turn};
use super::secrecy::{could_expose, is_nibsecret};
use super::state::{FolderState, Heads, joined, split};
use super::walk::{Found, FoundKind, Number, look, nanos, open_found};
use super::write::{
	Content, Place, aside_path, copy_version, same_version, set_executable, undo_moves_at,
};
use super::{Change, CutShort, PlaceMode, saves};
use crate::NodeError;
use crate::library::Library;
use crate::library::checkouts::sync_folder_of;

/// What updating a folder's copy did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Updated {
	/// The paths written: new versions, and files added elsewhere; and folders added elsewhere
	/// in which nothing else is listed, each with a `/` after its path.
	pub written: Vec<String>,
	/// The copies moved, from where to where, and the folders, each with a `/` after its paths,
	/// with all that is in them.
	pub moved: Vec<(String, String)>,
	/// The copies deleted, of files deleted elsewhere; and folders deleted elsewhere in which
	/// nothing else is listed, each with a `/` after its path.
	pub deleted: Vec<String>,
	/// The folders with places of their own on this device to which there is a link now, by
	/// path, each with its own place; also where a copy of the folder was before.
	pub linked: Vec<(String, PathBuf)>,
	/// The copies where changes made apart merged cleanly, for the person to look over:
	/// branches of other devices, with nothing to commit, or edits not committed with what
	/// arrived, which stay to commit.
	pub merged: Vec<String>,
	/// The paths where this update found a clash, which [`Library::resolve_in_folder`]
	/// settles.
	pub conflicts: Vec<String>,
	/// The paths whose conflicts wait for the person from before, left as they are.
	pub unsettled: Vec<String>,
	/// The copies kept as they are, with why.
	pub kept: Vec<(String, String)>,
	/// The paths not written, with why.
	pub skipped: Vec<(String, String)>,
	/// The commits of other devices whose parts have not all arrived, which are left out
	/// until they have.
	pub waiting: Vec<CutShort>,
	/// What changed elsewhere that waits for the person to agree before it is written: moves
	/// of secret files, and of folders with one in them, as `FROM -> TO`, and secret files that
	/// came into the folder from outside it, by path, which could put a plain copy where
	/// something publishes it; and `.nibsecret` files whose change, as a line that is gone or an
	/// exception, could make new files ordinary, by path ([technical design: secrets in folders]).
	///
	/// [technical design: secrets in folders]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#157-secrets-in-folders
	pub held: Vec<String>,
	/// The secret files not written, as this replica cannot read them: its secrets are
	/// locked, or not on this device.
	pub sealed: Vec<String>,
	/// Whether it ended before everything that arrived was written, as the time of a pass that
	/// keeps a live place in step was over ([`Library::keep_in_step`]).
	pub unfinished: bool,
}

/// A file or a link of the folder to bring to the copy.
struct Arriving {
	/// The path's own file or link.
	entity: EntityId,
	/// The path that the place holds it by, once this pull's moves are done.
	path: String,
	/// Where its copy is on the disk, or goes.
	at: String,
	/// The copy's entry, of this file or of another at its path.
	entry: Option<Entry>,
	/// The conflict at the copy, if there is one, and the path it was kept at.
	conflict: Option<(String, Unsettled)>,
	/// What the space shows.
	version: Version,
	/// The statements behind it, and behind the others at its path.
	heads: BTreeSet<StatementId>,
	secret: bool,
}

/// What a pull works with: the folder and its copy, and the index.
struct Here<'a> {
	space: SpaceId,
	folder: EntityId,
	place: Place<'a>,
	index: &'a Index,
	state: &'a FolderState,
	/// Whether the index holds the whole copy: else a copy that it has no entry of may be
	/// any version of its file.
	whole: bool,
	/// How the place is kept in step. In a live one nobody is asked: a copy whose changes are
	/// not recorded yet stays as it is, and nothing is left as a conflict.
	mode: PlaceMode,
	/// What is still being saved in a live place, by path, to which nothing is brought yet.
	resting: &'a BTreeSet<String>,
	read_at: i64,
	/// Whether the person agreed to what could expose a secret.
	agreed: bool,
}

/// How often an update reads a place, whose copies of folders with places of their own turn
/// into links, before it goes on with it as it is.
const MOST_READS: usize = 4;

impl Updated {
	/// Puts the paths in order, each once.
	fn sort(&mut self) {
		for list in [
			&mut self.written,
			&mut self.merged,
			&mut self.conflicts,
			&mut self.unsettled,
		] {
			list.sort();
			list.dedup();
		}
	}
}

/// What an update changes in the index as it goes, written once it is done.
#[derive(Default)]
struct Changes {
	set: Vec<(String, Entry)>,
	removed: Vec<String>,
	/// Of those set, the placeholders, which carry the names of what they hold.
	named: Vec<String>,
	/// The paths of the conflicts that are no more.
	settled: Vec<String>,
	/// The contents of secret files that conflicts were made of.
	sources: Vec<(EntityId, Hash)>,
	/// Whether a copy was left whose version the index does not know, or that was not looked
	/// at.
	unknown: bool,
}

/// This copy's side of what arrives at it.
struct Mine {
	/// What it holds; `None` if it is not there.
	piece: Option<Piece>,
	/// Its executable bit, where the system says.
	executable: Option<bool>,
	/// Whether it holds changes not committed.
	edited: bool,
	/// The statements it builds on.
	before: BTreeSet<StatementId>,
	/// What it was written at.
	from: Option<Version>,
	/// The contents that version merges.
	from_parts: Vec<Hash>,
	/// The copy on the disk, if it is there.
	found: Option<Found>,
}

/// What an arrival makes of a copy: what it is to hold, the three stages' content, and what
/// clashes, with the statements and the files at its path that a settlement takes in.
struct Outcome {
	holds: Writes,
	stages: [Option<Piece>; 3],
	/// Whether it merges changes made apart.
	merged: bool,
	what: Clashes,
	heads: BTreeSet<StatementId>,
	/// The file that the conflict is about, and the others at its path.
	owner: EntityId,
	others: Vec<EntityId>,
	/// Whether values in the space clash.
	in_space: bool,
}

/// The index's entry of a copy that something was brought to: of `version`, which it is not
/// known to hold as it is unless `as_shown`, built on `heads`.
fn entry_now(
	here: &Here<'_>,
	arrival: &Arriving,
	(version, as_shown): (Version, bool),
	(heads, arrivals): (BTreeSet<StatementId>, Arrivals),
) -> Entry {
	let now = match located(here.place.root, &arrival.at, here.place.apart) {
		Located::Here(on_disk) => look(&on_disk).ok(),
		Located::Absent | Located::Unknown(_) => None,
	};
	Entry {
		entity: arrival.entity,
		version,
		size: now.as_ref().map_or(0, |now| now.size),
		modified: now
			.as_ref()
			.filter(|_| as_shown)
			.and_then(|now| now.modified),
		read_at: here.read_at,
		number: now.and_then(|now| Number::of(&now.on_disk)),
		heads,
		parts: here.state.parts_of(arrival.entity),
		arrivals,
	}
}

/// Notes that a live place holds what arrived, a `version` built on `heads`: its copy was as
/// `mine` says before, and was written, if it says so.
fn arrived(
	here: &Here<'_>,
	arrival: &Arriving,
	(mine, wrote): (&Mine, bool),
	(version, heads): (Version, BTreeSet<StatementId>),
	(updated, changes): (&mut Updated, &mut Changes),
) {
	let merges = (here.state.branched.get(&arrival.entity)).is_some_and(|branched| !branched.clash);
	if wrote && merges {
		updated.merged.push(arrival.at.clone());
	} else if wrote {
		updated.written.push(arrival.at.clone());
	}
	let arrivals = match &arrival.entry {
		Some(entry) if wrote && mine.found.is_some() => {
			entry.arrivals.with(here.read_at, &mine.before)
		}
		Some(entry) if !wrote => entry.arrivals.clone(),
		_ => Arrivals::default(),
	};
	let entry = entry_now(here, arrival, (version, true), (heads, arrivals));
	changes.set.push((arrival.path.clone(), entry));
}

/// Whether a file of an unsettled conflict of files at one path is no longer there, as once
/// another device renamed or deleted it.
fn is_apart_now(state: &FolderState, arrival: &Arriving, conflict: &Unsettled) -> bool {
	let there = state.beside(arrival.entity);
	let mut files = conflict.others.iter().chain([&conflict.entity]);
	!conflict.settled
		&& conflict.clashes.files
		&& conflict.in_space
		&& files.any(|file| !there.contains(file))
}

/// Whether nothing arrived that the copy lacks, so that nothing is to do, but where what the
/// space shows was recorded again, as by a device that made the same change, which the copy
/// then builds on too.
fn nothing_new(
	state: &FolderState,
	arrival: &Arriving,
	(updated, changes): (&mut Updated, &mut Changes),
) -> bool {
	if let Some((kept_at, conflict)) = &arrival.conflict {
		let nothing = arrival.heads.is_subset(&conflict.heads)
			&& *kept_at == arrival.path
			&& !is_apart_now(state, arrival, conflict);
		if nothing && !conflict.settled {
			updated.unsettled.push(arrival.at.clone());
		}
		return nothing;
	}
	let Some(entry) = &arrival.entry else {
		return false;
	};
	let holds = entry.version == arrival.version;
	let clashes = state.clashes(arrival.entity);
	if arrival.heads.is_subset(&entry.heads) && (holds || clashes) {
		return true;
	}
	if holds && !clashes {
		let mut entry = entry.clone();
		entry.entity = arrival.entity;
		entry.heads.clone_from(&arrival.heads);
		changes.set.push((arrival.path.clone(), entry));
		return true;
	}
	false
}

/// What a copy's content becomes.
enum Becomes {
	/// This, with whether it merges changes made apart.
	Holds(Piece, bool),
	/// A clash: the statements of versions taken in, of the branches brought, and the files
	/// at the path taken in beside this copy's.
	Clash(Box<Clashed>, Option<Vec<StatementId>>, Vec<EntityId>),
	/// This device holds no copy of the content that it needs.
	Missing,
}

impl Library {
	/// Brings the copy of a folder on this device to what the library has, as other devices
	/// left it: folders and files that moved elsewhere move here, a copy with no edits moves
	/// forward to what the space shows, and what was added or deleted elsewhere is added or
	/// deleted here; edits made here and not committed go on top of what arrived, and stay
	/// uncommitted, and so do moves; and what clashes is kept as a conflict, which
	/// [`Library::resolve_in_folder`] settles. A commit of another device whose parts have not all
	/// arrived is left out until they have, unless [`Library::take_commits_in_part`] took what
	/// did. Nothing is recorded.
	///
	/// In a live place, where [`Library::keep_in_step`] does this by itself, a copy whose
	/// changes are not recorded yet stays as it is, and nothing is left as a conflict.
	///
	/// # Errors
	///
	/// Returns [`NodeError::NoPlaceHere`] if the folder has no place on this device,
	/// [`NodeError::PlaceEmptied`] if the copy holds none of its files, as a drive that is not
	/// there leaves it, and an error if the space or the index cannot be read.
	pub fn update_place(&self, space: SpaceId, folder: EntityId) -> Result<Updated, NodeError> {
		self.update_place_with(space, folder, false, None)
	}

	/// Brings the copy of a folder on this device to what the library has, as
	/// [`Library::update_place`] does, with what waits for the person's agreement too, which
	/// [`Updated::held`] lists.
	///
	/// # Errors
	///
	/// As [`Library::update_place`].
	pub fn update_place_agreeing(
		&self,
		space: SpaceId,
		folder: EntityId,
	) -> Result<Updated, NodeError> {
		self.update_place_with(space, folder, true, None)
	}

	/// Updates the copy of a folder as [`Library::update_place_agreeing`] does, but stops once
	/// it has written `written` copies, after its moves and deletions, before it records what
	/// it wrote, as a crash would: for trying what a pull cut short leaves.
	///
	/// # Errors
	///
	/// As [`Library::update_place`].
	pub fn update_place_cut_after(
		&self,
		space: SpaceId,
		folder: EntityId,
		written: usize,
	) -> Result<Updated, NodeError> {
		self.update_place_with(space, folder, true, Some(written))
	}

	/// Forgets the numbers that the file system knows the files and folders of a place by, as
	/// if it gave none: for trying how moves are told on one that does not.
	///
	/// # Errors
	///
	/// Returns an error if the index of the places cannot be read or written.
	pub fn forget_file_numbers(&self, space: SpaceId, folder: EntityId) -> Result<(), NodeError> {
		let _locked = self.lock_places()?;
		self.root_here(space, folder)?;
		self.index()?.forget_numbers(folder)
	}

	/// Takes the commits of a folder that are not whole here as they are, with the parts that
	/// arrived: it records of each how many those are, so that every device shows them, and
	/// what comes of it later is a change like any other. Returns the commits, as they were.
	///
	/// # Errors
	///
	/// Returns an error if the space cannot be read or written.
	pub fn take_commits_in_part(
		&mut self,
		space: SpaceId,
		folder: EntityId,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<Vec<CutShort>, NodeError> {
		let cut = self.cut_short(space, folder)?;
		if cut.is_empty() {
			return Ok(cut);
		}
		self.check_not_revoked(space)?;
		self.batch(space, |library| {
			for cut in &cut {
				let made = Value::Integer(i64::try_from(cut.made).unwrap_or(i64::MAX));
				let state = library.space(space)?.stored.log().state();
				let operation = replacing(state, cut.revision, PARTS, made, rng)?;
				library.commit(space, vec![operation], wall_millis, rng)?;
			}
			Ok(())
		})?;
		Ok(cut)
	}

	/// Brings the copy of a folder on this device to what the library has, with what waits for
	/// the person's agreement if `agreed` says so; stops before it records what it wrote, once
	/// it has written as many copies as `cut` says, if it says.
	fn update_place_with(
		&self,
		space: SpaceId,
		folder: EntityId,
		agreed: bool,
		cut: Option<usize>,
	) -> Result<Updated, NodeError> {
		let _locked = self.lock_places()?;
		let kept = self.kept_at(space, folder)?;
		self.update_in(
			space,
			(folder, kept.directory),
			(kept.mode, None),
			(agreed, cut),
		)
	}

	/// Updates the copy of a folder at `root`, kept in step as `mode` says, as
	/// [`Library::update_place_with`] does, but brings nothing to what a pacing says is still
	/// being saved. The caller holds the lock of the places.
	pub(super) fn update_in(
		&self,
		space: SpaceId,
		(folder, root): (EntityId, PathBuf),
		(mode, pacing): (PlaceMode, Option<&Pacing<'_>>),
		(agreed, cut): (bool, Option<usize>),
	) -> Result<Updated, NodeError> {
		let index = self.index()?;
		let (state, compared, turned) =
			self.look_and_turn(space, (folder, &root), &index, pacing)?;
		// The edits, before anything is merged into them.
		let edits = saves::edits_in(&compared);
		self.keep_edits((space, folder, &index), edits, &compared);
		let moved_here = moves_here(&compared);
		let entries = self.entries_with_heads(space, folder, &index)?;
		let conflicts = index.conflicts(folder)?;
		let repositories = index.repositories(folder)?;
		let marked = index.marked(folder)?;
		let mut others = self.left_out(space, folder, &root, &index)?;
		others.retain(|path| !marked.contains_key(path));
		let apart = self.apart();
		let here = Here {
			space,
			folder,
			place: Place {
				root: &root,
				apart: &apart,
			},
			index: &index,
			state: &state,
			whole: index.knows(folder)?,
			mode,
			resting: &compared.resting,
			read_at: nanos(SystemTime::now()).unwrap_or(0),
			agreed,
		};
		let mut updated = Updated {
			// What this copy lacks of the secret files, with the copies it holds standing in.
			sealed: state.sealed.keys().cloned().collect(),
			waiting: self.cut_short(space, folder)?,
			..turned
		};
		let holding = Holding {
			place: here.place,
			state: &state,
			layout: &compared.layout,
			entries: &entries,
			moved_here: &moved_here,
			others: &others,
		};
		// What went elsewhere goes first, out of the way of what comes.
		let gone = self.delete_gone(&here, &holding, (&conflicts, agreed), &mut updated)?;
		let arranged = arrange_folders(&holding, here.resting, agreed, &mut updated);
		index.take_renamed(folder, &arranged.renamed)?;
		let plan = plan_update(
			&here,
			(&holding, &gone),
			(&arranged, &conflicts),
			(agreed, &mut updated),
		);
		let noted = note_writing(&index, folder, &plan.arriving)?;
		let mut changes = Changes::default();
		let ends = (cut, pacing.map(Pacing::turn));
		self.carry_out(&here, plan, ends, (&mut updated, &mut changes));
		if cut.is_some() {
			return Ok(updated);
		}
		let held = held_now(&entries, &gone, &arranged, &changes);
		clear_folders(here.place, &arranged, &mut updated);
		index.take(
			folder,
			&Taking {
				renamed: &[],
				removed: &changes.removed,
				set: &changes.set,
				named: &changes.named,
				folders: Some(&arranged.folders(
					(&state, &compared.layout),
					(&root, &apart),
					&held,
				)),
				taken: (!updated.unfinished).then_some(&Taken {
					up_to: state.read_up_to.clone(),
					commits: BTreeSet::new(),
				}),
			},
		)?;
		index.forget_conflicts(folder, &changes.settled)?;
		self.note_secrets(space, (folder, &index), &state, &changes.set)?;
		self.note_secret_versions(space, (folder, &index), changes.sources)?;
		settle_repositories(&here, (&repositories, &arranged), &mut updated)?;
		// A lost index holds the whole copy again only once every copy was looked at.
		if here.whole || (!changes.unknown && updated.skipped.is_empty()) {
			index.know(folder)?;
		}
		if noted {
			index.forget_writing(folder)?;
		}
		if let Some(pacing) = pacing {
			self.remember_state(space, folder, state, pacing)?;
		}
		updated.sort();
		Ok(updated)
	}

	/// Reads what a place is to hold and compares it with what it holds, which its index then
	/// has, and turns copies into links and back, as [`Library::turn_links`] says, which the
	/// update returned lists.
	fn look_and_turn(
		&self,
		space: SpaceId,
		(folder, root): (EntityId, &Path),
		index: &Index,
		pacing: Option<&Pacing<'_>>,
	) -> Result<(FolderState, Compared, Updated), NodeError> {
		let purged = self.learn_purges(space, index)?;
		let at = (folder, root);
		let mut turned = Updated::default();
		let mut looks = 0;
		loop {
			let state = self.state_in_line_from(space, at, index, (&purged, pacing))?;
			let compared = self.compare_due(space, at, &state, index, (&purged, false, pacing))?;
			// A copy with none of its files is more likely a drive that is not there than one
			// to write the whole folder into.
			let holds = |path: &String| !compared.forgotten.contains(path);
			if compared.present == 0
				&& moves_here(&compared).is_empty()
				&& index.entries(folder)?.keys().any(holds)
			{
				return Err(NodeError::PlaceEmptied(root.to_path_buf()));
			}
			self.take_compared(space, folder, index, (&state, &compared))?;
			let held = (&state, &compared.layout);
			looks += 1;
			if !self.turn_links(space, (folder, root, index), held, &mut turned)?
				|| looks == MOST_READS
			{
				return Ok((state, compared, turned));
			}
			(turned.kept, turned.skipped) = Default::default();
		}
	}

	/// The copies that a place holds, as its index has them, each with the statements it builds
	/// on, looked for where the index does not say.
	fn entries_with_heads(
		&self,
		space: SpaceId,
		folder: EntityId,
		index: &Index,
	) -> Result<BTreeMap<String, Entry>, NodeError> {
		let mut entries = index.entries(folder)?;
		for entry in entries.values_mut() {
			if entry.heads.is_empty() {
				entry.heads = self.heads_holding(space, entry.entity, &entry.version)?;
			}
		}
		Ok(entries)
	}

	/// Deletes the copies of what was deleted elsewhere, or moved out of the folder, and takes
	/// them out of the index; returns their held paths, with those of the edited copies, which
	/// stay as new files. What the parts here of a commit that is not whole say something of is
	/// left as it is.
	fn delete_gone(
		&self,
		here: &Here<'_>,
		holding: &Holding<'_>,
		(conflicts, agreed): (&BTreeMap<String, Unsettled>, bool),
		updated: &mut Updated,
	) -> Result<BTreeSet<String>, NodeError> {
		let state = here.state;
		let is_gone = |entity: &EntityId| {
			!state.by_entity.contains_key(entity) && !state.awaited.contains_key(entity)
		};
		let mut changes = Changes::default();
		for (path, entry) in holding.entries {
			if !is_gone(&entry.entity) {
				continue;
			}
			let at = (holding.moved_here.get(path)).cloned();
			let at = at.unwrap_or_else(|| holding.layout.disk(path));
			if here.resting.contains(&at) {
				continue;
			}
			if is_nibsecret(path) && !agreed {
				updated.held.push(at);
				continue;
			}
			let gone = (path.as_str(), at.as_str(), entry, conflicts.get(path));
			// One file that fails leaves the others to update.
			if let Err(error) = self.delete_copy(here, gone, (updated, &mut changes)) {
				updated.skipped.push((at, error.to_string()));
			}
		}
		// Conflicts about files that the folder no longer holds, with no copy here.
		for (path, conflict) in conflicts {
			let at = holding.layout.disk(path);
			if is_gone(&conflict.entity)
				&& !holding.entries.contains_key(path)
				&& located(here.place.root, &at, here.place.apart) == Located::Absent
			{
				changes.settled.push(path.clone());
			}
		}
		here.index.change(here.folder, &changes.removed, &[])?;
		here.index.forget_conflicts(here.folder, &changes.settled)?;
		Ok(changes.removed.into_iter().collect())
	}

	/// Carries out a pull's plan: moves, all at once, and then what arrives at each path, which
	/// stops once it has written as many copies as `cut` says, if it says, and once the `turn` is
	/// over, but for the first copy.
	fn carry_out(
		&self,
		here: &Here<'_>,
		plan: Plan,
		(cut, turn): (Option<usize>, Option<Turn<'_>>),
		(updated, changes): (&mut Updated, &mut Changes),
	) {
		for copy in &plan.displaced {
			displace_copy(here.place, copy, (updated, changes));
		}
		let stayed = carry_out_moves(here.place, &plan.moves, (updated, changes));
		for (from, to, entry) in plan.renamed {
			changes.removed.push(from);
			changes.set.push((to, entry));
		}
		// What is new in a place on demand comes last, as there may be much of it.
		let is_new = |arrival: &Arriving| {
			let state = here.state;
			here.mode == PlaceMode::OnDemand
				&& cut.is_none()
				&& arrival.entry.is_none()
				&& arrival.conflict.is_none()
				&& !here.resting.contains(&arrival.at)
				&& !state.branched.contains_key(&arrival.entity)
				&& !state.clashes(arrival.entity)
		};
		let (new, others) = plan.arriving.into_iter().partition(is_new);
		let ends = (cut, turn);
		self.arrive_each(here, (others, &stayed), ends, (updated, changes));
		if !updated.unfinished {
			let left = self.show_arriving(here, new, turn, (updated, changes));
			self.arrive_each(here, (left, &stayed), ends, (updated, changes));
		}
	}

	/// Brings what arrives to each of these paths, until it ends as [`Library::carry_out`] says;
	/// what could not move as planned has `stayed` where it was.
	fn arrive_each(
		&self,
		here: &Here<'_>,
		(arriving, stayed): (Vec<Arriving>, &BTreeMap<EntityId, &Copied>),
		(cut, turn): (Option<usize>, Option<Turn<'_>>),
		(updated, changes): (&mut Updated, &mut Changes),
	) {
		for mut arrival in arriving {
			if cut.is_some_and(|cut| updated.written.len() >= cut) {
				break;
			}
			if turn.is_some_and(|turn| {
				turn.is_stopped() || (!updated.written.is_empty() && turn.is_over())
			}) {
				updated.unfinished = true;
				changes.unknown = true;
				break;
			}
			if let Some(going) = stayed.get(&arrival.entity) {
				// What came of it goes to its copy where it is.
				arrival.path.clone_from(&going.held);
				arrival.at.clone_from(&going.at);
			}
			// One file that fails leaves the others to update.
			if let Err(error) = self.arrive(here, &arrival, (updated, changes)) {
				updated.skipped.push((arrival.at, error.to_string()));
			}
		}
	}

	/// Puts the files that are `new` in a place on demand there, together, until the `turn` is
	/// over, but for the first of them. Returns those that are to arrive by themselves: what is
	/// no such file, and what something is in the way of.
	fn show_arriving(
		&self,
		here: &Here<'_>,
		new: Vec<Arriving>,
		turn: Option<Turn<'_>>,
		(updated, changes): (&mut Updated, &mut Changes),
	) -> Vec<Arriving> {
		let mut left = Vec::new();
		let what =
			|arrival: &Arriving| (arrival.at.clone(), arrival.entity, arrival.version.clone());
		let is_over = |has_begun: bool| {
			turn.is_some_and(|turn| turn.is_stopped() || (has_begun && turn.is_over()))
		};
		let to = (here.place, here.state);
		let all = self.show_together(here.space, to, (new, what), is_over, |arrival, made| {
			let Some(Ok(found)) = made else {
				left.push(arrival);
				return;
			};
			updated.written.push(arrival.at);
			if found.away {
				changes.named.push(arrival.path.clone());
			}
			let entry = Entry {
				entity: arrival.entity,
				version: arrival.version,
				size: found.size,
				modified: found.modified,
				read_at: here.read_at,
				number: Number::of(&found.on_disk),
				heads: arrival.heads,
				parts: here.state.parts_of(arrival.entity),
				arrivals: Arrivals::default(),
			};
			changes.set.push((arrival.path, entry));
		});
		if !all {
			updated.unfinished = true;
			changes.unknown = true;
		}
		left
	}

	/// This copy's side of what arrives at it: what the disk holds; or of a conflict that the
	/// person has not begun to settle, what it held before, so that the update starts again
	/// from that. `None` if it is to be left as it is, which `updated` says.
	fn mine(
		&self,
		here: &Here<'_>,
		arrival: &Arriving,
		updated: &mut Updated,
	) -> Result<Option<Mine>, NodeError> {
		let at = &arrival.at;
		let found = match located(here.place.root, at, here.place.apart) {
			Located::Here(on_disk) => match look(&on_disk) {
				Ok(found) => Some(found),
				Err(why) => {
					updated.skipped.push((at.clone(), why));
					return Ok(None);
				}
			},
			Located::Absent => None,
			Located::Unknown(why) => {
				updated.skipped.push((at.clone(), why));
				return Ok(None);
			}
		};
		// Read whatever its size and time say, as an edit may keep both.
		let holds = match &found {
			Some(found) => {
				let Some(holds) = copy_version(found) else {
					let why = "it cannot be read".to_owned();
					updated.skipped.push((at.clone(), why));
					return Ok(None);
				};
				Some(holds)
			}
			None => None,
		};
		let executable = found.as_ref().and_then(|found| found.executable);
		let entry = arrival.entry.as_ref();
		let from = entry.map(|entry| entry.version.clone());
		let from_parts = entry.map_or_default(|entry| entry.parts.clone());
		if let Some((_, conflict)) = &arrival.conflict
			&& !conflict.settled
		{
			let as_left = match (&holds, &conflict.left) {
				(Some(holds), Some(left)) => same_content(holds, left),
				(None, None) => true,
				_ => false,
			};
			let mut ours = None;
			if let Some(stage) = &conflict.ours {
				let Some(piece) = self.stage_piece(here.space, stage, conflict.secret)? else {
					updated.unsettled.push(at.clone());
					return Ok(None);
				};
				ours = Some(piece);
			}
			if !as_left || conflict.emptied || conflict.clashes.revert {
				updated.unsettled.push(at.clone());
				return Ok(None);
			}
			let bit = conflict
				.ours
				.as_ref()
				.map(|stage| is_executable(Some(&stage.version)));
			return Ok(Some(Mine {
				piece: ours,
				executable: executable.and(bit),
				edited: conflict.edited,
				before: conflict.before.clone(),
				from: conflict.base.as_ref().map(|stage| stage.version.clone()),
				from_parts,
				found,
			}));
		}
		let piece = match (&found, &holds) {
			(Some(found), Some(holds)) => Some(piece_found(found, holds)?),
			_ => None,
		};
		let settled = arrival.conflict.as_ref().map(|(_, conflict)| conflict);
		let unedited = match (&found, &holds, &from) {
			(Some(found), Some(holds), Some(from)) => same_version(found, holds, from),
			_ => false,
		};
		let before = match (settled, entry) {
			(Some(conflict), _) => conflict.heads.clone(),
			(None, Some(entry)) => entry.heads.clone(),
			(None, None) => BTreeSet::new(),
		};
		Ok(Some(Mine {
			piece,
			executable,
			// One that the person deleted is written again with what arrived.
			edited: settled.is_some() || (!unedited && found.is_some()),
			before,
			from,
			from_parts,
			found,
		}))
	}

	/// Brings what the space shows of a file or a link to its copy.
	fn arrive(
		&self,
		here: &Here<'_>,
		arrival: &Arriving,
		(updated, changes): (&mut Updated, &mut Changes),
	) -> Result<(), NodeError> {
		if here.resting.contains(&arrival.at)
			|| nothing_new(here.state, arrival, (updated, changes))
		{
			return Ok(());
		}
		let Some(mine) = self.mine(here, arrival, updated)? else {
			return Ok(());
		};
		if arrival.entry.is_none() && arrival.conflict.is_none() && !here.whole {
			return self.arrive_unknown(here, arrival, &mine, (updated, changes));
		}
		// A conflict is there only where the person's own command left it, which they settle.
		if here.mode.is_live() && arrival.conflict.is_none() {
			return self.arrive_live(here, arrival, &mine, (updated, changes));
		}
		let Some(mut outcome) = self.outcome(here, arrival, &mine)? else {
			let why = "this device holds no copy of its content".to_owned();
			updated.skipped.push((arrival.at.clone(), why));
			return Ok(());
		};
		if is_held_back(here, arrival, (&mine, &outcome.holds), updated) {
			return Ok(());
		}
		let from_bit = is_executable(mine.from.as_ref());
		let space_bit = is_executable(Some(&arrival.version));
		let copy_bit = mine.executable.unwrap_or(from_bit);
		let bit = whole(Some(&from_bit), &copy_bit, &space_bit).unwrap_or(space_bit);
		let conflict = self.conflict_of(here, arrival, (&mine, &mut outcome), bit, changes)?;
		// Kept before the copy is written, so that no commit takes in its markers, whatever
		// stops the update.
		if let Some(conflict) = &conflict {
			here.index
				.keep_conflict(here.folder, &arrival.path, conflict)?;
		}
		let wrote = match self.write_mine(here, arrival, (&mine, &outcome.holds, bit)) {
			Ok(wrote) => wrote,
			Err(why) => {
				updated.skipped.push((arrival.at.clone(), why));
				match &arrival.conflict {
					Some((kept_at, earlier)) if *kept_at == arrival.path => {
						here.index.keep_conflict(here.folder, kept_at, earlier)?;
					}
					_ => here
						.index
						.forget_conflicts(here.folder, std::slice::from_ref(&arrival.path))?,
				}
				return Ok(());
			}
		};
		if let Some((kept_at, _)) = &arrival.conflict
			&& (conflict.is_none() || *kept_at != arrival.path)
		{
			changes.settled.push(kept_at.clone());
		}
		match &conflict {
			Some(conflict) if !conflict.settled => updated.conflicts.push(arrival.at.clone()),
			_ if !wrote => {}
			_ if outcome.merged => updated.merged.push(arrival.at.clone()),
			_ => updated.written.push(arrival.at.clone()),
		}
		// The copy now builds on what arrived; what it holds besides is to commit.
		let as_shown = conflict.is_none() && !mine.edited;
		let built_on = (outcome.heads, Arrivals::default());
		let entry = entry_now(here, arrival, (arrival.version.clone(), as_shown), built_on);
		changes.set.push((arrival.path.clone(), entry));
		Ok(())
	}

	/// Brings what the space shows of a file or a link to its copy in a live place: over a
	/// copy that is as this device wrote or recorded it last, and over no other, which the
	/// next pass records first. Of versions that clash and were not settled apart, as on a
	/// viewer's device, it is the first.
	fn arrive_live(
		&self,
		here: &Here<'_>,
		arrival: &Arriving,
		mine: &Mine,
		(updated, changes): (&mut Updated, &mut Changes),
	) -> Result<(), NodeError> {
		let state = here.state;
		let entity = arrival.entity;
		let branched = state.branched.get(&entity);
		let (heads, version) = if state.clashes(entity) {
			let (heads, first) = state.first_of(entity);
			(heads, first.unwrap_or_else(|| arrival.version.clone()))
		} else {
			(arrival.heads.clone(), arrival.version.clone())
		};
		let same = (mine.found.as_ref().zip(mine.piece.as_ref())).is_some_and(|(found, piece)| {
			let holds = piece.version.with_bit(found.executable.unwrap_or(false));
			same_version(found, &holds, &version)
		});
		let of_another = (arrival.entry.as_ref()).is_some_and(|entry| entry.entity != entity);
		if mine.found.is_some() && !same && (mine.edited || of_another) {
			let why = if of_another {
				"another file has its path in the space"
			} else {
				"it changed here, which is not recorded yet"
			};
			updated.kept.push((arrival.at.clone(), why.to_owned()));
			return Ok(());
		}
		let shown = if here.mode == PlaceMode::OnDemand {
			self.shown_of(here.space, state, (&arrival.at, entity, &version))?
		} else {
			None
		};
		if let Some(shown) = shown
			&& !same
		{
			let content = state.content(&version, arrival.secret);
			let made = match &mine.found {
				Some(found) => self.show_over(here.space, (found, &content), &shown),
				None => (self.show_new(here.space, here.place, (&arrival.at, &content), &shown))
					.map(|made| made.away),
			};
			match made {
				Ok(is_named) => {
					if is_named {
						changes.named.push(arrival.path.clone());
					}
					let copy = (mine, true);
					arrived(here, arrival, copy, (version, heads), (updated, changes));
				}
				Err(why) => updated.skipped.push((arrival.at.clone(), why)),
			}
			return Ok(());
		}
		let piece = if branched.is_some_and(|branched| branched.missing) {
			None
		} else if branched.is_some_and(|branched| branched.clash) {
			self.piece_of(here.space, &version, arrival.secret)?
		} else {
			self.space_piece(here, entity, &version)?
		};
		let Some(piece) = piece else {
			let why = "this device holds no copy of its content".to_owned();
			updated.skipped.push((arrival.at.clone(), why));
			return Ok(());
		};
		let holds = Writes::Piece(piece);
		if is_held_back(here, arrival, (mine, &holds), updated) {
			return Ok(());
		}
		let bit = is_executable(Some(&version));
		let wrote = match self.write_mine(here, arrival, (mine, &holds, bit)) {
			Ok(wrote) => wrote,
			Err(why) => {
				updated.skipped.push((arrival.at.clone(), why));
				return Ok(());
			}
		};
		arrived(
			here,
			arrival,
			(mine, wrote),
			(version, heads),
			(updated, changes),
		);
		Ok(())
	}

	/// What an arrival makes of a copy, and what clashes; `None` if this device holds no
	/// copy of the content that it needs.
	fn outcome(
		&self,
		here: &Here<'_>,
		arrival: &Arriving,
		mine: &Mine,
	) -> Result<Option<Outcome>, NodeError> {
		let state = here.state;
		let entity = arrival.entity;
		let outcome = |holds: Writes| Outcome {
			holds,
			stages: [None, None, None],
			merged: false,
			what: Clashes::default(),
			heads: arrival.heads.clone(),
			others: Vec::new(),
			owner: entity,
			in_space: false,
		};
		let (found, taken, files) = match self.becoming(here, arrival, mine)? {
			Becomes::Missing => return Ok(None),
			Becomes::Holds(piece, merged) => {
				return Ok(Some(Outcome {
					stages: [None, Some(piece.clone()), Some(piece.clone())],
					merged,
					..outcome(Writes::Piece(piece))
				}));
			}
			Becomes::Clash(found, taken, files) => (*found, taken, files),
		};
		let mut outcome = outcome(match &found.marked {
			Some(marked) => Writes::Marked(marked.clone()),
			None => Writes::Piece(found.ours.clone()),
		});
		outcome.stages = [found.base, Some(found.ours), Some(found.theirs)];
		match taken {
			// Branches of the file, up to the first that clashes: the others wait.
			Some(taken) => {
				outcome.what.content = true;
				outcome.in_space = true;
				let content = state.heads.get(&entity).map(|heads| &heads.content);
				outcome.heads.retain(|head| {
					taken.contains(head)
						|| mine.before.contains(head)
						|| !content.is_some_and(|content| content.contains(head))
				});
			}
			None if files.is_empty() && mine.from.is_some() => outcome.what.content = true,
			// Files at one path, up to the first that clashes.
			None => {
				outcome.what.files = true;
				if let Some((&first, rest)) = files.split_first() {
					outcome.in_space = true;
					outcome.owner = first;
					outcome.others = rest.to_vec();
					outcome.heads = files
						.iter()
						.filter_map(|file| state.heads.get(file))
						.flat_map(Heads::all)
						.chain(mine.before.iter().copied())
						.collect();
				}
			}
		}
		Ok(Some(outcome))
	}

	/// The conflict that an arrival leaves at a copy, if anything clashes, or if the person
	/// settled it before and has not committed it yet, with its stages.
	fn conflict_of(
		&self,
		here: &Here<'_>,
		arrival: &Arriving,
		(mine, outcome): (&Mine, &mut Outcome),
		bit: bool,
		changes: &mut Changes,
	) -> Result<Option<Unsettled>, NodeError> {
		let earlier = arrival
			.conflict
			.as_ref()
			.map(|(_, conflict)| conflict)
			.filter(|conflict| conflict.settled);
		// A settlement not committed stays one, with what arrived in it.
		let keeps_settlement = earlier.is_some() && !outcome.what.any();
		if !outcome.what.any() && !keeps_settlement {
			return Ok(None);
		}
		let sources = sources(here.state, arrival, mine, &outcome.others);
		if arrival.secret {
			let of = |source: &Hash| (arrival.entity, *source);
			changes.sources.extend(sources.iter().map(of));
		}
		if let Some(earlier) = earlier {
			// What it settled before is still to be recorded.
			let before = earlier.clashes;
			let what = &mut outcome.what;
			what.content |= before.content;
			what.files |= before.files;
			outcome.in_space |= earlier.in_space;
			outcome.others.extend(earlier.others.iter().copied());
			outcome.others.push(earlier.entity);
			let owner = outcome.owner;
			// Each once, in their order: the other side's file last.
			let mut seen = BTreeSet::from([owner]);
			outcome.others.retain(|other| seen.insert(*other));
			outcome.heads.extend(earlier.heads.iter().copied());
		}
		let [base, ours, theirs] = outcome.stages.clone();
		let staged = |piece: Option<Piece>, bit: bool| {
			piece
				.map(|piece| self.stage_of(here.space, (piece, bit), arrival.secret))
				.transpose()
		};
		Ok(Some(Unsettled {
			entity: outcome.owner,
			clashes: outcome.what,
			settled: keeps_settlement,
			edited: mine.edited,
			in_space: outcome.in_space,
			secret: arrival.secret,
			emptied: false,
			heads: outcome.heads.clone(),
			before: mine.before.clone(),
			others: outcome.others.clone(),
			sources,
			left: Some(outcome.holds.version(bit)),
			base: staged(base, is_executable(mine.from.as_ref()))?,
			ours: staged(ours, bit)?,
			theirs: staged(theirs, bit)?,
		}))
	}

	/// What becomes of a copy that the index has no entry of, once the index was lost: one
	/// that holds what the space shows is recorded, one that is not there is written, and
	/// another stays as it is.
	fn arrive_unknown(
		&self,
		here: &Here<'_>,
		arrival: &Arriving,
		mine: &Mine,
		(updated, changes): (&mut Updated, &mut Changes),
	) -> Result<(), NodeError> {
		let state = here.state;
		let (path, at) = (&arrival.path, &arrival.at);
		// Of what clashes, the first, as a clone writes it: the next update brings the rest.
		let (heads, version) = if state.clashes(arrival.entity) {
			let (heads, version) = state.first_of(arrival.entity);
			(heads, version.unwrap_or_else(|| arrival.version.clone()))
		} else {
			(arrival.heads.clone(), arrival.version.clone())
		};
		let entry = |found: &Found| Entry {
			entity: arrival.entity,
			version: version.clone(),
			size: found.size,
			modified: found.modified,
			read_at: here.read_at,
			number: Number::of(&found.on_disk),
			heads: heads.clone(),
			parts: if version == arrival.version {
				state.parts_of(arrival.entity)
			} else {
				Vec::new()
			},
			arrivals: Arrivals::default(),
		};
		if let (Some(found), Some(piece)) = (&mine.found, &mine.piece) {
			let holds = piece.version.with_bit(found.executable.unwrap_or(false));
			if same_version(found, &holds, &version) {
				changes.set.push((path.clone(), entry(found)));
			} else {
				changes.unknown = true;
				let why = "which version it holds is not known, as the index of copies was lost: \
				           commit it, or restore it"
					.to_owned();
				updated.kept.push((at.clone(), why));
			}
			return Ok(());
		}
		if is_nibsecret(at)
			&& let Some(piece) = self.piece_of(here.space, &version, arrival.secret)?
			&& is_held_back(here, arrival, (mine, &Writes::Piece(piece)), updated)
		{
			changes.unknown = true;
			return Ok(());
		}
		let content = state.content(&version, arrival.secret);
		let shown = if here.mode == PlaceMode::OnDemand {
			self.shown_of(here.space, state, (at, arrival.entity, &version))
		} else {
			Ok(None)
		};
		let made = match shown {
			Ok(Some(shown)) => self.show_new(here.space, here.place, (at, &content), &shown),
			Ok(None) => self.write_new(here.space, here.place, at, &content),
			Err(error) => Err(error.to_string()),
		};
		match made {
			Ok(found) => {
				updated.written.push(at.clone());
				changes.set.push((path.clone(), entry(&found)));
				if found.away {
					changes.named.push(path.clone());
				}
			}
			Err(why) => updated.skipped.push((at.clone(), why)),
		}
		Ok(())
	}

	/// What the space shows of a file or a link, as a merge takes it; `None` if this device
	/// holds no copy of it.
	fn space_piece(
		&self,
		here: &Here<'_>,
		file: EntityId,
		version: &Version,
	) -> Result<Option<Piece>, NodeError> {
		let state = here.state;
		if let Some(text) = state.text_of(version) {
			return Ok(Some(Piece {
				version: version.with_bit(false),
				text: Some(text.to_vec()),
			}));
		}
		let secret = state.is_secret(file);
		if !state.parts_of(file).is_empty()
			&& let Some(heads) = state.heads.get(&file)
		{
			let live = self.space(here.space)?.stored.log().state();
			let mut history = self.branches(here.space, live, (file, secret));
			let shown = history.shown(&heads.content, nibkeep_merge::Side::Ours)?;
			return Ok(shown.map(|shown| shown.piece));
		}
		self.piece_of(here.space, version, secret)
	}

	/// The statements among `before` that recorded versions of a file or a link.
	pub(super) fn versions_among(
		live: &SpaceState<StateFile>,
		file: EntityId,
		before: &BTreeSet<StatementId>,
	) -> Result<Vec<StatementId>, NodeError> {
		let mut versions = Vec::new();
		for &id in before {
			if live.statement(id)?.is_some_and(|statement| {
				statement.entity == file && VERSIONS.contains(&statement.field)
			}) {
				versions.push(id);
			}
		}
		Ok(versions)
	}

	/// What this copy's side builds on, as a merge takes it: the versions it was written at,
	/// merged, what clashed between them taking the side of their base; `None` if it builds
	/// on nothing, or this device cannot read it.
	fn base_piece(
		&self,
		here: &Here<'_>,
		arrival: &Arriving,
		mine: &Mine,
	) -> Result<Option<Piece>, NodeError> {
		let live = self.space(here.space)?.stored.log().state();
		for file in here.state.beside(arrival.entity) {
			let versions = Self::versions_among(live, file, &mine.before)?;
			if !versions.is_empty() {
				let secret = here.state.is_secret(file);
				let mut history = self.branches(here.space, live, (file, secret));
				let shown = history.shown(&versions, nibkeep_merge::Side::Base)?;
				return Ok(shown.map(|shown| shown.piece));
			}
		}
		match &mine.from {
			Some(from) => self.piece_of(here.space, from, arrival.secret),
			None => Ok(None),
		}
	}

	/// What the content of a copy becomes with what arrives at it: first of its own file, and
	/// then of the others at its path, up to the first clash.
	fn becoming(
		&self,
		here: &Here<'_>,
		arrival: &Arriving,
		mine: &Mine,
	) -> Result<Becomes, NodeError> {
		let state = here.state;
		let live = self.space(here.space)?.stored.log().state();
		let group = state.beside(arrival.entity);
		// The file that the copy is of, if it is one of those at the path.
		let conflict = arrival.conflict.as_ref().map(|(_, conflict)| conflict);
		let of = conflict
			.map(|conflict| conflict.entity)
			.or_else(|| arrival.entry.as_ref().map(|entry| entry.entity))
			.filter(|of| group.contains(of));
		let file = of.unwrap_or(arrival.entity);
		let Some(version) = state.own.get(&file).cloned().flatten() else {
			return Ok(Becomes::Missing);
		};
		let secret = state.is_secret(file);
		let branched = state.branched.get(&file);
		if branched.is_some_and(|branched| branched.missing) {
			return Ok(Becomes::Missing);
		}
		let branches_clash = branched.is_some_and(|branched| branched.clash);
		let content = state
			.heads
			.get(&file)
			.map_or_default(|heads| heads.content.clone());
		let (piece, merged) = match &mine.piece {
			None if branches_clash => {
				let mut history = self.branches(here.space, live, (file, secret));
				let Some(first) = history.piece(content[0])? else {
					return Ok(Becomes::Missing);
				};
				match history.onto((first, None), &content[..1], &content)? {
					Folded::Clean(piece) => (piece, true),
					Folded::Clash(found, mut taken) => {
						taken.push(content[0]);
						return Ok(Becomes::Clash(found, Some(taken), Vec::new()));
					}
					Folded::Missing => return Ok(Becomes::Missing),
				}
			}
			None => match self.space_piece(here, file, &version)? {
				Some(piece) => (piece, branched.is_some()),
				None => return Ok(Becomes::Missing),
			},
			// A file that the space does not hold there is where one arrives.
			Some(piece) if of.is_none() => {
				if same_content(&piece.version, &version) {
					(piece.clone(), false)
				} else {
					let Some(theirs) = self.space_piece(here, file, &version)? else {
						return Ok(Becomes::Missing);
					};
					// The file of a conflict that has another path now is written there.
					if conflict.is_some() && !mine.edited {
						return self.beside_others(here, arrival, (file, theirs, false));
					}
					let found = Box::new(clash_of(piece, &theirs, true));
					return Ok(Becomes::Clash(found, None, Vec::new()));
				}
			}
			Some(piece) if branches_clash => {
				let before = Self::versions_among(live, file, &mine.before)?;
				let base = self.base_piece(here, arrival, mine)?;
				let mut history = self.branches(here.space, live, (file, secret));
				let onto = (piece.clone(), base.as_ref());
				match history.onto(onto, &before, &content)? {
					Folded::Clean(merged) => (merged, true),
					Folded::Clash(found, taken) => {
						return Ok(Becomes::Clash(found, Some(taken), Vec::new()));
					}
					Folded::Missing => return Ok(Becomes::Missing),
				}
			}
			Some(piece) if same_content(&piece.version, &version) => (piece.clone(), false),
			Some(piece) if mine.edited && content.iter().all(|head| mine.before.contains(head)) => {
				(piece.clone(), false)
			}
			Some(piece) => {
				let Some(theirs) = self.space_piece(here, file, &version)? else {
					return Ok(Becomes::Missing);
				};
				if mine.edited {
					let Some(base) = self.base_piece(here, arrival, mine)? else {
						return Ok(Becomes::Missing);
					};
					match merge(Some(&base), piece, &theirs) {
						Merge::Clean(merged) => (merged, true),
						Merge::Clash(found) => {
							return Ok(Becomes::Clash(found, None, Vec::new()));
						}
					}
				} else {
					(theirs, branched.is_some())
				}
			}
		};
		self.beside_others(here, arrival, (file, piece, merged))
	}

	/// What the content of a copy of `file`, which is to hold `piece`, becomes with the other
	/// files at its path, but those that a settlement decided against: the first that is not
	/// alike clashes with it.
	fn beside_others(
		&self,
		here: &Here<'_>,
		arrival: &Arriving,
		(file, piece, merged): (EntityId, Piece, bool),
	) -> Result<Becomes, NodeError> {
		let state = here.state;
		let group = state.beside(arrival.entity);
		let conflict = arrival.conflict.as_ref().map(|(_, conflict)| conflict);
		let decided = |other: &EntityId| {
			conflict.is_some_and(|conflict| {
				conflict.settled && (conflict.entity == *other || conflict.others.contains(other))
			})
		};
		let rival = group
			.iter()
			.find(|other| **other != file && !state.alike(file, **other) && !decided(other));
		let Some(&rival) = rival else {
			return Ok(Becomes::Holds(piece, merged));
		};
		let Some(theirs) = state.own.get(&rival).cloned().flatten() else {
			return Ok(Becomes::Holds(piece, merged));
		};
		let Some(theirs) = self.space_piece(here, rival, &theirs)? else {
			return Ok(Becomes::Missing);
		};
		// A secret and an ordinary file are never merged into one copy.
		let mergeable = state.is_secret(rival) == state.is_secret(file);
		// This copy's file first, the other side's last, and those alike to either between.
		let mut files: Vec<EntityId> = group
			.iter()
			.copied()
			.filter(|other| {
				*other != file
					&& *other != rival
					&& (state.alike(file, *other) || state.alike(rival, *other))
			})
			.collect();
		files.sort();
		files.insert(0, file);
		files.push(rival);
		let found = Box::new(clash_of(&piece, &theirs, mergeable));
		Ok(Becomes::Clash(found, None, files))
	}

	/// Writes what a copy is to hold, with its executable bit, where it is or is to be;
	/// returns whether anything changed, or why nothing was written.
	fn write_mine(
		&self,
		here: &Here<'_>,
		arrival: &Arriving,
		(mine, holds, bit): (&Mine, &Writes, bool),
	) -> Result<bool, String> {
		let version = holds.version(bit);
		let content = match holds.text() {
			Some(text) => Content::bytes(text, bit, arrival.secret),
			None => Content::of(&version, arrival.secret),
		};
		let Some(found) = &mine.found else {
			return self
				.write_new(here.space, here.place, &arrival.at, &content)
				.map(|_| true);
		};
		let on_disk = copy_version(found).ok_or("it cannot be read")?;
		if same_content(&on_disk, &version) {
			if found.executable.is_none_or(|executable| executable == bit) {
				return Ok(false);
			}
			return set_executable(&found.on_disk, bit).map(|()| true);
		}
		self.write_over(here.space, found, &content).map(|()| true)
	}

	/// Deletes the copy at `at` on the disk of a file deleted elsewhere, which is held at
	/// `path`, if it holds the version it was written or committed at, and is still the file
	/// read. An edited copy stays, as a file new to the folder, which a commit makes the same
	/// file again.
	fn delete_copy(
		&self,
		here: &Here<'_>,
		(path, at, entry, conflict): (&str, &str, &Entry, Option<&Unsettled>),
		(updated, changes): (&mut Updated, &mut Changes),
	) -> Result<(), NodeError> {
		let place = here.place;
		let mut forget = || {
			changes.removed.push(path.to_owned());
			changes.settled.extend(conflict.map(|_| path.to_owned()));
		};
		let on_disk = match located(place.root, at, place.apart) {
			Located::Here(on_disk) => on_disk,
			Located::Absent => {
				// Deleted here too.
				forget();
				return Ok(());
			}
			Located::Unknown(why) => {
				updated.skipped.push((at.to_owned(), why));
				return Ok(());
			}
		};
		let read = look(&on_disk)
			.ok()
			.and_then(|found| copy_version(&found).map(|holds| (found, holds)));
		let Some((found, holds)) = read else {
			let why = "it cannot be read".to_owned();
			updated.skipped.push((at.to_owned(), why));
			return Ok(());
		};
		let mut ours = None;
		let unedited = match conflict {
			Some(conflict) if !conflict.settled => {
				let as_left = conflict
					.left
					.as_ref()
					.is_some_and(|left| same_content(&holds, left));
				if !as_left || conflict.emptied || conflict.clashes.revert {
					updated.unsettled.push(at.to_owned());
					return Ok(());
				}
				if let Some(stage) = &conflict.ours {
					ours = self.stage_piece(here.space, stage, conflict.secret)?;
				}
				!conflict.edited
			}
			Some(_) => false,
			None => same_version(&found, &holds, &entry.version),
		};
		if unedited {
			// Deleted only if it is still the file read, as a save made meanwhile replaces it.
			if !super::write::still_the_copy(&found) {
				let why = "it changed meanwhile".to_owned();
				updated.kept.push((at.to_owned(), why));
				return Ok(());
			}
			match fs::remove_file(&on_disk) {
				Ok(()) => {
					sync_folder_of(&on_disk);
					updated.deleted.push(at.to_owned());
					forget();
				}
				Err(error) => updated.skipped.push((at.to_owned(), error.to_string())),
			}
			return Ok(());
		}
		// The markers of a clash go: this copy's side is what is left to keep.
		if let Some(piece) = ours
			&& !same_content(&holds, &piece.version)
			&& let Some(text) = &piece.text
		{
			let secret = here.state.is_secret(entry.entity) || conflict.is_some_and(|at| at.secret);
			let bit = found
				.executable
				.unwrap_or(is_executable(Some(&entry.version)));
			let content = Content::bytes(text, bit, secret);
			if let Err(why) = self.write_over(here.space, &found, &content) {
				updated.skipped.push((at.to_owned(), why));
				return Ok(());
			}
		}
		forget();
		let why = "it was deleted elsewhere, and edited here: it stays, as a new file".to_owned();
		updated.kept.push((at.to_owned(), why));
		Ok(())
	}
}

/// Whether what a `.nibsecret` file here is to hold, as `holds` says, waits until the person
/// agrees, which `updated` then says: where it could make new files ordinary that what is there
/// makes secret, or holds no text that this device can read, to tell. Any replica of the space
/// can make such a change, an AI agent's too. What is there stays as it is.
fn is_held_back(
	here: &Here<'_>,
	arrival: &Arriving,
	(mine, holds): (&Mine, &Writes),
	updated: &mut Updated,
) -> bool {
	if here.agreed || !(is_nibsecret(&arrival.path) || is_nibsecret(&arrival.at)) {
		return false;
	}
	let there = mine.piece.as_ref().filter(|_| mine.found.is_some());
	if there.is_some_and(|there| same_content(&there.version, &holds.version(false))) {
		return false;
	}
	let was = match there {
		Some(there) => there.text.as_deref(),
		None => Some([].as_slice()),
	};
	let is_safe = was.zip(holds.text()).is_some_and(|(was, becomes)| {
		!could_expose(
			&String::from_utf8_lossy(was),
			&String::from_utf8_lossy(becomes),
		)
	});
	if !is_safe {
		updated.held.push(arrival.at.clone());
	}
	!is_safe
}

/// Brings the folders of a place to where the space has them, but those with a secret file in
/// them, unless the person agreed: another device's move could put its plain copy where a web
/// server or a sync program publishes it.
fn arrange_folders(
	holding: &Holding<'_>,
	resting: &BTreeSet<String>,
	agreed: bool,
	updated: &mut Updated,
) -> Arranged {
	let mut stay = BTreeSet::new();
	if !agreed {
		let holds_secret = |within: &str| {
			(holding.entries.range(within.to_owned()..))
				.take_while(|(file, _)| file.starts_with(within))
				.any(|(file, entry)| {
					holding.state.by_entity.contains_key(&entry.entity)
						&& (holding.state.is_secret(entry.entity) || is_nibsecret(file))
				})
		};
		for (held, path) in guarded_moves(holding, &holds_secret) {
			let at = holding.layout.disk(&held);
			updated.held.push(format!("{at}/ -> {path}/"));
			stay.insert(held);
		}
	}
	if !resting.is_empty() {
		// One with a file that is still being saved moves once the file rests.
		let holds_resting = |within: &str| {
			let within = format!("{}/", holding.layout.disk(within.trim_end_matches('/')));
			(resting.range(within.clone()..).next()).is_some_and(|path| path.starts_with(&within))
		};
		let moves = guarded_moves(holding, &holds_resting);
		stay.extend(moves.into_iter().map(|(held, _)| held));
	}
	let arranged = arrange(holding, stay);
	let folder = |(from, to): &(String, String)| (format!("{from}/"), format!("{to}/"));
	updated.moved.extend(arranged.moved.iter().map(folder));
	updated.linked.extend(arranged.linked.iter().cloned());
	updated.skipped.extend(arranged.skipped.iter().cloned());
	arranged
}

/// Removes a folder, if it is empty, or a link to one, never what is behind that.
fn remove_folder(on_disk: &Path) -> io::Result<()> {
	fs::remove_dir(on_disk).or_else(|error| match own::leads_to(on_disk) {
		Some(_) => fs::remove_file(on_disk),
		None => Err(error),
	})
}

/// Removes the folders of a place that the space shows no more, once they are empty, the
/// innermost first, and lists them, and the new ones, where nothing in them is listed.
fn clear_folders(place: Place<'_>, arranged: &Arranged, updated: &mut Updated) {
	let kept: BTreeSet<&String> = arranged.seats.values().map(|seat| &seat.disk).collect();
	let mut left: Vec<&String> = (arranged.left.values())
		.filter(|at| !kept.contains(at))
		.collect();
	left.sort_by_key(|at| std::cmp::Reverse(at.matches('/').count()));
	let mut cleared = Vec::new();
	for at in left {
		if let Located::Here(on_disk) = located(place.root, at, place.apart)
			&& remove_folder(&on_disk).is_ok()
		{
			sync_folder_of(&on_disk);
			cleared.push(at.clone());
		}
	}
	let listed = |list: &[String], at: &str| list.iter().any(|path| is_within(path, at));
	// The outermost of those with nothing listed in them stands for what was in it.
	let outermost: Vec<String> = (cleared.iter())
		.filter(|at| !listed(&updated.deleted, at))
		.filter(|at| !cleared.iter().any(|other| is_within(at, other)))
		.map(|at| format!("{at}/"))
		.collect();
	updated.deleted.extend(outermost);
	let moved: Vec<String> = updated.moved.iter().map(|(_, to)| to.clone()).collect();
	let empty: Vec<String> = (arranged.made.iter())
		.filter(|at| {
			let lists = [
				&updated.written,
				&updated.merged,
				&updated.conflicts,
				&moved,
			];
			!lists.iter().any(|list| listed(list, at)) && !listed(&arranged.made, at)
		})
		.map(|at| format!("{at}/"))
		.collect();
	updated.written.extend(empty);
}

/// What a pull writes into a copy.
enum Writes {
	/// What a side or a merge holds.
	Piece(Piece),
	/// A text with Git's conflict markers.
	Marked(Vec<u8>),
}

impl Writes {
	/// The version that the copy holds once it is written.
	fn version(&self, executable: bool) -> Version {
		match self {
			Self::Piece(piece) => piece.version.with_bit(executable),
			Self::Marked(text) => Version::File {
				content: Hash::of(text),
				executable,
			},
		}
	}

	/// Its text, if it is one.
	fn text(&self) -> Option<&[u8]> {
		match self {
			Self::Piece(piece) => piece.text.as_deref(),
			Self::Marked(text) => Some(text),
		}
	}
}

/// The clash of two files at one path, which share no version: of text, each side whole
/// between the markers, if they may be merged into one copy.
fn clash_of(ours: &Piece, theirs: &Piece, mergeable: bool) -> Clashed {
	let whole = Clashed {
		base: None,
		ours: ours.clone(),
		theirs: theirs.clone(),
		marked: None,
	};
	if !mergeable {
		return whole;
	}
	match merge(None, ours, theirs) {
		Merge::Clash(found) => *found,
		Merge::Clean(_) => whole,
	}
}

/// What a copy holds, as a merge takes it.
pub(super) fn piece_found(found: &Found, holds: &Version) -> Result<Piece, NodeError> {
	// Nothing is brought to merge it: where files are on demand, what is away is not edited.
	if found.kind != FoundKind::File || found.size > READ_LIMIT || found.away {
		return Ok(Piece::whole(holds));
	}
	let mut bytes = Vec::new();
	open_found(found)
		.and_then(|file| {
			io::Read::read_to_end(&mut io::Read::take(file, READ_LIMIT + 1), &mut bytes)
		})
		.map_err(NodeError::file(&found.on_disk))?;
	if bytes.len() as u64 > READ_LIMIT {
		return Ok(Piece::whole(holds));
	}
	Ok(Piece::of_bytes(bytes))
}

/// The contents in the space that the stages of a conflict at a copy are made of.
fn sources(state: &FolderState, arrival: &Arriving, mine: &Mine, others: &[EntityId]) -> Vec<Hash> {
	let content = |version: &Version| match version {
		Version::File { content, .. } => Some(*content),
		Version::Link { .. } => None,
	};
	let mut sources: Vec<Hash> = mine.from_parts.clone();
	sources.extend(mine.from.as_ref().and_then(content));
	for file in std::iter::once(&arrival.entity).chain(others) {
		match state.branched.get(file) {
			Some(branched) => sources.extend(branched.versions.iter().filter_map(content)),
			None => sources.extend(
				state
					.own
					.get(file)
					.and_then(Option::as_ref)
					.and_then(content),
			),
		}
	}
	sources.sort();
	sources.dedup();
	sources
}

/// Deletes the copy of a file that moved elsewhere onto a path where another file's copy is,
/// whose clash the copy there shows; an edited copy stays, and is listed.
fn displace_copy(
	place: Place<'_>,
	copy: &Copied,
	(updated, changes): (&mut Updated, &mut Changes),
) {
	let Located::Here(on_disk) = located(place.root, &copy.at, place.apart) else {
		changes.removed.push(copy.held.clone());
		return;
	};
	let unedited = look(&on_disk).is_ok_and(|found| {
		copy_version(&found).is_some_and(|holds| same_version(&found, &holds, &copy.entry.version))
			&& super::write::still_the_copy(&found)
	});
	if !unedited {
		let why = "edited here, and moved elsewhere onto a path that another file holds".to_owned();
		updated.kept.push((copy.at.clone(), why));
		return;
	}
	match fs::remove_file(&on_disk) {
		Ok(()) => {
			sync_folder_of(&on_disk);
			updated.deleted.push(copy.at.clone());
			changes.removed.push(copy.held.clone());
		}
		Err(error) => updated.skipped.push((copy.at.clone(), error.to_string())),
	}
}

/// Moves the copies of files moved elsewhere, all at once, so that swaps and chains
/// work, and returns those that could not be moved, by file.
fn carry_out_moves<'a>(
	place: Place<'_>,
	moves: &'a [Going],
	(updated, changes): (&mut Updated, &mut Changes),
) -> BTreeMap<EntityId, &'a Copied> {
	let on_disk: Vec<(String, String)> = (moves.iter())
		.map(|going| (going.from.at.clone(), going.at.clone()))
		.collect();
	let went = undo_moves_at(place, &on_disk, &mut updated.skipped);
	let mut stayed = BTreeMap::new();
	for going in moves {
		let Going {
			from,
			held,
			at,
			file,
		} = going;
		if went.get(&from.at) == Some(at) {
			updated.moved.push((from.shown.clone(), at.clone()));
			changes.removed.push(from.held.clone());
			changes.set.push((held.clone(), from.entry.clone()));
		} else {
			stayed.insert(*file, from);
		}
	}
	stayed
}

/// Notes in the index the versions of secret files that a pull is about to write: with
/// the secrets locked, only this tells a copy written here, before a crash cut the update
/// short, from one edited here. Returns whether it noted any.
fn note_writing(index: &Index, folder: EntityId, arriving: &[Arriving]) -> Result<bool, NodeError> {
	let secrets: Vec<(String, EntityId, Version)> = arriving
		.iter()
		.filter(|arrival| {
			arrival.secret
				&& arrival
					.entry
					.as_ref()
					.is_none_or(|entry| entry.version != arrival.version)
		})
		.map(|arrival| {
			(
				arrival.path.clone(),
				arrival.entity,
				arrival.version.clone(),
			)
		})
		.collect();
	if secrets.is_empty() {
		return Ok(false);
	}
	index.about_to_write(folder, &secrets)?;
	Ok(true)
}

/// A copy that the place holds.
#[derive(Clone)]
struct Copied {
	/// The path that the place holds it by now.
	held: String,
	/// Where it is on the disk, or would be, of one that the person deleted.
	at: String,
	/// Where it is to the person: its path on the disk, but of one put aside, the path it had.
	shown: String,
	/// Whether the person moved it, by itself, and has not committed that.
	moved_here: bool,
	entry: Entry,
}

/// A copy that goes where another device moved its file.
struct Going {
	/// The file that it is of, as the space shows it at its path.
	file: EntityId,
	from: Copied,
	/// The path that the place holds it by from then on.
	held: String,
	/// Where it goes on the disk.
	at: String,
}

/// What a pull does, file by file.
#[derive(Default)]
struct Plan {
	/// The copies of files that moved elsewhere onto a path where another copy is.
	displaced: Vec<Copied>,
	moves: Vec<Going>,
	/// The entries that go to another held path, whose copies stay where they are, or are
	/// deleted, as the person did it.
	renamed: Vec<(String, String, Entry)>,
	arriving: Vec<Arriving>,
}

/// Whether the copy at `at` on the disk is as the pull left it that wrote `conflict`, so that
/// the person has not begun to settle it.
fn as_left(place: Place<'_>, at: &str, conflict: &Unsettled) -> bool {
	match (located(place.root, at, place.apart), &conflict.left) {
		(Located::Here(on_disk), Some(left)) => look(&on_disk)
			.ok()
			.and_then(|found| copy_version(&found))
			.is_some_and(|holds| same_content(&holds, left)),
		(Located::Absent, None) => true,
		_ => false,
	}
}

/// Settles the Git repositories that this copy holds, by their held paths before, and that
/// changed elsewhere: one deleted elsewhere keeps its folder, with the work it may hold,
/// marked so that commits leave it out until the person deletes it or renames it to keep
/// it; one moved elsewhere, but with a folder that it is in, stays, listed, for the person
/// to move.
fn settle_repositories(
	here: &Here<'_>,
	(repositories, arranged): (&BTreeMap<String, (EntityId, String)>, &Arranged),
	updated: &mut Updated,
) -> Result<(), NodeError> {
	let mut gone = Vec::new();
	for (before, (entity, _)) in repositories {
		let (held, at) = (arranged.held(before), arranged.disk(before));
		let Some(recorded) = here.state.repositories.get(entity) else {
			let why = "a Git repository deleted from the folder elsewhere, whose own folder \
			           stays with its work until you delete it";
			here.index.mark(here.folder, &held, why)?;
			updated.kept.push((at, why.to_owned()));
			gone.push(held);
			continue;
		};
		let (folder, name) = split(&recorded.path);
		let seat = arranged.seats.get(folder);
		if seat.is_some_and(|seat| joined(&seat.held, name) != held) {
			let now = &recorded.path;
			let why = format!("a Git repository moved elsewhere to {now}: move its folder there");
			updated.kept.push((at, why));
		}
	}
	here.index.forget_repositories(here.folder, &gone)
}

/// The moves that a person made in the copy: where each file was held, and where it is.
fn moves_here(compared: &Compared) -> BTreeMap<String, String> {
	(compared.pending.iter())
		.filter_map(|pending| match &pending.change {
			Change::Moved { from } => Some((from.clone(), pending.path.clone())),
			_ => None,
		})
		.collect()
}

/// The held paths of the copies that the place holds, once it is brought up to date.
fn held_now(
	entries: &BTreeMap<String, Entry>,
	gone: &BTreeSet<String>,
	arranged: &Arranged,
	changes: &Changes,
) -> BTreeSet<String> {
	(entries.keys())
		.filter(|before| !gone.contains(*before))
		.map(|before| arranged.held(before))
		.filter(|held| !changes.removed.contains(held))
		.chain(changes.set.iter().map(|(held, _)| held.clone()))
		.collect()
}

/// The copies that the place holds, but those that are `gone`, by their entities, once the
/// folders are where the space has them.
fn copies_here(
	holding: &Holding<'_>,
	gone: &BTreeSet<String>,
	arranged: &Arranged,
) -> BTreeMap<EntityId, Copied> {
	(holding.entries.iter())
		.filter(|(before, _)| !gone.contains(*before))
		.map(|(before, entry)| {
			let at = arranged.disk(before);
			let copied = Copied {
				held: arranged.held(before),
				shown: at.clone(),
				at,
				moved_here: holding.moved_here.contains_key(before),
				entry: entry.clone(),
			};
			(entry.entity, copied)
		})
		.collect()
}

/// Whether a copy is at a path on the disk, as far as can be told: no folder.
fn is_there(here: &Here<'_>, at: &str) -> bool {
	match located(here.place.root, at, here.place.apart) {
		Located::Here(on_disk) => look(&on_disk).is_ok(),
		Located::Absent => false,
		Located::Unknown(_) => true,
	}
}

/// What changed elsewhere, file by file, once the folders are where the space has them: of
/// the copies that the place holds, but those that are `gone`. A secret file moves only once
/// the person agreed, and until then, what is new of it goes to its copy where it is; and so
/// does one that came into the folder from outside, which is not written until then.
fn plan_update(
	here: &Here<'_>,
	(holding, gone): (&Holding<'_>, &BTreeSet<String>),
	(arranged, conflicts): (&Arranged, &BTreeMap<String, Unsettled>),
	(agreed, updated): (bool, &mut Updated),
) -> Plan {
	let state = here.state;
	let ours = copies_here(holding, gone, arranged);
	let held_here: BTreeSet<&str> = ours.values().map(|copy| copy.held.as_str()).collect();
	let conflicts: BTreeMap<String, &Unsettled> = (conflicts.iter())
		.map(|(before, conflict)| (arranged.held(before), conflict))
		.collect();
	let conflict_at = |held: &String| {
		let conflict = conflicts.get(held)?;
		Some((held.clone(), (*conflict).clone()))
	};
	let mut plan = Plan::default();
	for (&entity, shown) in &state.by_entity {
		let (folder, name) = split(shown);
		// What is in a folder that cannot be here waits with it.
		let Some(seat) = arranged.seats.get(folder) else {
			continue;
		};
		let (held, at) = (joined(&seat.held, name), joined(&seat.disk, name));
		let group = state.beside(entity);
		let own = ours.get(&entity);
		// What is still being saved stays where it is.
		let rests = own.is_some_and(|own| here.resting.contains(&own.at));
		if group[0] != entity {
			plan.displaced
				.extend(own.filter(|own| own.held != held && !rests).cloned());
			continue;
		}
		// A file whose content was purged has nothing to write: settling deletes it.
		let Some(version) = state.own.get(&entity).cloned().flatten() else {
			continue;
		};
		let there = group
			.iter()
			.filter_map(|other| ours.get(other))
			.find(|copy| copy.held == held);
		if there.is_some_and(|there| there.entry.entity != entity) {
			plan.displaced.extend(own.filter(|_| !rests).cloned());
		}
		let mut arrival = Arriving {
			entity,
			path: held.clone(),
			at: at.clone(),
			entry: None,
			conflict: None,
			version,
			heads: state.all_heads(entity),
			secret: state.is_secret(entity),
		};
		let Some(copy) = there.or(own) else {
			if state.brought.contains(&entity) && !agreed {
				updated.held.push(at);
				continue;
			}
			// One at a copy of another file goes with that copy.
			if !held_here.contains(held.as_str()) {
				arrival.conflict = conflict_at(&held);
			}
			plan.arriving.push(arrival);
			continue;
		};
		arrival.entry = Some(copy.entry.clone());
		arrival.conflict = conflict_at(&copy.held);
		let mut from = copy.clone();
		let mut remains = copy.held == held;
		if !remains {
			// One that made way for a folder waits aside.
			let aside = aside_path(&copy.at);
			if is_there(here, &aside) {
				from.at = aside;
			}
			let present = is_there(here, &from.at);
			let began = (arrival.conflict.as_ref())
				.is_some_and(|(_, at)| !at.settled && !as_left(here.place, &copy.at, at));
			if began || rests {
				remains = true;
			} else if copy.moved_here || !present || copy.at == at {
				let renamed = (copy.held.clone(), held.clone(), copy.entry.clone());
				plan.renamed.push(renamed);
				if copy.moved_here {
					arrival.at.clone_from(&copy.at);
				}
			} else if !agreed && (arrival.secret || is_nibsecret(&copy.held) || is_nibsecret(&held))
			{
				updated.held.push(format!("{} -> {at}", copy.at));
				remains = true;
			} else {
				plan.moves.push(Going {
					file: entity,
					from,
					held,
					at,
				});
			}
		}
		if remains {
			arrival.path.clone_from(&copy.held);
			arrival.at.clone_from(&copy.at);
		}
		plan.arriving.push(arrival);
	}
	plan
}
