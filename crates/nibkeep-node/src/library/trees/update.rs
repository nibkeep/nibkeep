//! Updating a tree's copy: rebasing it on the tree as other devices left it, which is what a
//! pull does once it synced. A copy with no edits moves forward to what the tree shows, the
//! merge of branches too; edits not committed go on top of what arrived, and stay
//! uncommitted; and what clashes is kept in the index as three stages, until the person
//! settles it: text against text with Git's conflict markers in the copy, anything else with
//! this copy's version left as it is ([technical design: trees]).
//!
//! [technical design: trees]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#15-trees

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::time::SystemTime;

use nibkeep_base::{EntityId, Hash, SpaceId, StatementId};
use nibkeep_log::SpaceState;
use nibkeep_store::StateFile;

use super::branches::{Clashed, Folded, Merge, Piece, VERSIONS, merge, whole};
use super::compare::{is_executable, same_content};
use super::history::READ_LIMIT;
use super::index::{Clashes, Entry, Index, Unsettled, Version};
use super::locate::{Located, located};
use super::secrecy::{is_nibsecret, lines};
use super::walk::{Found, FoundKind, look, nanos, open_found};
use super::write::{Content, Place, copy_version, same_version, set_executable, undo_moves_at};
use super::{Change, CutShort, Purged, TreeState, settle_tree};
use crate::NodeError;
use crate::library::Library;
use crate::library::checkouts::sync_folder_of;

/// What updating a tree's copy did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Updated {
	/// The paths written: new versions, and files added elsewhere.
	pub written: Vec<String>,
	/// The copies moved, from where to where.
	pub moved: Vec<(String, String)>,
	/// The copies deleted, of files deleted elsewhere.
	pub deleted: Vec<String>,
	/// The copies where changes made apart merged cleanly, for the person to look over:
	/// branches of other devices, with nothing to commit, or edits not committed with what
	/// arrived, which stay to commit.
	pub merged: Vec<String>,
	/// The paths where this update found a clash, which [`Library::resolve_in_tree`]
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
	/// of secret files, as `FROM -> TO`, which could put a plain copy where something
	/// publishes it, and `.nibsecret` files that lose lines, by path, which could make new
	/// files ordinary ([technical design: secrets in trees]).
	///
	/// [technical design: secrets in trees]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#151-secrets-in-trees
	pub held: Vec<String>,
	/// The secret files not written, as this replica cannot read them: its secrets are
	/// locked, or not on this device.
	pub sealed: Vec<String>,
}

/// The tree as an update brings a copy to it.
pub(super) struct ToPull {
	/// The tree, without the commits of other devices whose parts have not all arrived.
	pub(super) state: TreeState,
	/// Those commits.
	waiting: Vec<CutShort>,
	/// Every commit cut short, by its revision.
	revisions: Vec<EntityId>,
}

/// A file or a link of the tree to bring to the copy.
struct Arriving {
	/// The path's own file or link.
	entity: EntityId,
	/// The path that the index keeps the copy's entry at, once this update's moves are done.
	path: String,
	/// Where the copy is: the path, or where the person moved it, not committed.
	at: String,
	/// The copy's entry, of this file or of another at its path.
	entry: Option<Entry>,
	/// The conflict at the copy, if there is one, and the path it was kept at.
	conflict: Option<(String, Unsettled)>,
	/// What the tree shows.
	version: Version,
	/// The statements behind it, and behind the others at its path.
	heads: BTreeSet<StatementId>,
	/// Of a file moved apart, from where, if that is known, and where the other side has it;
	/// and whether both sides are the tree's, rather than one a move not committed.
	moved_apart: Option<(Option<String>, String, bool)>,
	secret: bool,
}

/// What an update works with: the tree and its copy, and the index.
struct Here<'a> {
	space: SpaceId,
	tree: EntityId,
	place: Place<'a>,
	index: &'a Index,
	state: &'a TreeState,
	/// Whether the index holds the whole copy: else a copy that it has no entry of may be
	/// any version of its file.
	whole: bool,
	read_at: i64,
}

/// What an update changes in the index as it goes, written once it is done.
#[derive(Default)]
struct Changes {
	set: Vec<(String, Entry)>,
	removed: Vec<String>,
	/// The paths of the conflicts that are no more.
	settled: Vec<String>,
	/// The contents of secret files that conflicts were made of.
	sources: Vec<(EntityId, Hash)>,
	/// Whether a copy was left whose version the index does not know.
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
	holds: Option<Writes>,
	stages: [Option<Piece>; 3],
	/// Whether it merges changes made apart.
	merged: bool,
	what: Clashes,
	heads: BTreeSet<StatementId>,
	/// The file that the conflict is about, and the others at its path.
	owner: EntityId,
	others: Vec<EntityId>,
	/// Whether values of the tree clash.
	in_tree: bool,
}

/// Whether nothing arrived that the copy lacks, so that nothing is to do, but where what the
/// tree shows was recorded again, as by a device that made the same change, which the copy
/// then builds on too.
fn nothing_new(
	state: &TreeState,
	arrival: &Arriving,
	(updated, changes): (&mut Updated, &mut Changes),
) -> bool {
	if let Some((kept_at, conflict)) = &arrival.conflict {
		let nothing = arrival.heads.is_subset(&conflict.heads) && *kept_at == arrival.at;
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
	let same_place = state.at(entry.entity, &arrival.path);
	if holds && same_place && !clashes && arrival.moved_apart.is_none() {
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
	/// Nothing: it stays deleted, or not written.
	Absent,
	/// This device holds no copy of the content that it needs.
	Missing,
}

impl Library {
	/// Brings the copy of a tree on this device to the tree as the library has it, as other
	/// devices left it: a copy with no edits moves forward to what the tree shows, moves,
	/// additions and deletions too; edits made here and not committed go on top of what
	/// arrived, and stay uncommitted; and what clashes is kept as a conflict, which
	/// [`Library::resolve_in_tree`] settles. A commit of another device in several parts is
	/// left out until all its parts have arrived, unless `partial`, after which this copy
	/// keeps what it took. Nothing is recorded.
	///
	/// # Errors
	///
	/// Returns [`NodeError::NoTreeHere`] if the tree has no folder on this device,
	/// [`NodeError::TreeEmptied`] if the copy holds none of its files, as a drive that is not
	/// there leaves it, and an error if the space or the index cannot be read.
	pub fn update_tree(
		&self,
		space: SpaceId,
		tree: EntityId,
		partial: bool,
	) -> Result<Updated, NodeError> {
		self.update_tree_with(space, tree, (partial, false), None)
	}

	/// Brings the copy of a tree on this device to the tree, as [`Library::update_tree`]
	/// does, with what waits for the person's agreement too: moves of secret files, and
	/// `.nibsecret` files that lose lines, which [`Updated::held`] lists.
	///
	/// # Errors
	///
	/// As [`Library::update_tree`].
	pub fn update_tree_agreeing(
		&self,
		space: SpaceId,
		tree: EntityId,
		partial: bool,
	) -> Result<Updated, NodeError> {
		self.update_tree_with(space, tree, (partial, true), None)
	}

	/// Updates the copy of a tree as [`Library::update_tree_agreeing`] does, but stops once
	/// it has written `written` copies, after its moves and deletions, before it records
	/// anything, as a crash would: for trying what an update cut short leaves.
	///
	/// # Errors
	///
	/// As [`Library::update_tree`].
	pub fn update_tree_cut_after(
		&self,
		space: SpaceId,
		tree: EntityId,
		written: usize,
	) -> Result<Updated, NodeError> {
		self.update_tree_with(space, tree, (false, true), Some(written))
	}

	/// Brings the copy of a tree on this device to the tree, with what waits for the
	/// person's agreement if `agreed` says so; stops before it records anything, once it has
	/// written as many copies as `cut` says, if it says.
	fn update_tree_with(
		&self,
		space: SpaceId,
		tree: EntityId,
		(partial, agreed): (bool, bool),
		cut: Option<usize>,
	) -> Result<Updated, NodeError> {
		let _locked = self.lock_trees()?;
		let root = self.root_here(space, tree)?;
		let mut index = self.index()?;
		let purged = self.learn_purges(space, &index)?;
		let apart = self.apart();
		let place = Place {
			root: &root,
			apart: &apart,
		};
		let now = self.tree_state_known(space, tree, &index)?;
		settle_tree((tree, &root, &apart), &mut index, (&purged, &now))?;
		self.follow_cut_short(space, (tree, &root, &apart), &mut index, &now)?;
		let mut entries = index.entries(tree)?;
		// A copy with none of its files is more likely a drive that is not there than one
		// to write the whole tree into.
		if !entries.is_empty()
			&& entries
				.keys()
				.all(|path| located(&root, path, &apart) == Located::Absent)
		{
			return Err(NodeError::TreeEmptied(root));
		}
		for (path, entry) in &mut entries {
			// What the entries of an index made before they said so build on.
			if entry.heads.is_empty() {
				entry.heads = self.heads_holding(space, entry.entity, (path, &entry.version))?;
			}
		}
		let mut updated = Updated::default();
		let in_full: BTreeSet<EntityId> = now.by_entity.keys().copied().collect();
		// What this copy lacks of the secret files, as the tree is now, with the copies it
		// holds standing in.
		updated.sealed = now.sealed.keys().cloned().collect();
		let to_pull = if partial {
			let cut = self.cut_short(space, tree)?;
			ToPull {
				state: now,
				waiting: Vec::new(),
				revisions: cut.iter().map(|cut| cut.revision).collect(),
			}
		} else {
			self.state_to_pull(space, tree, now, &index)?
		};
		updated.waiting = to_pull.waiting;
		let state = to_pull.state;
		let here = Here {
			space,
			tree,
			place,
			index: &index,
			state: &state,
			whole: index.knows(tree)?,
			read_at: nanos(SystemTime::now()).unwrap_or(0),
		};
		let conflicts = index.conflicts(tree)?;
		let moved_here = self.moved_here(&here, &entries, &purged)?;
		let mut changes = Changes::default();
		let known = (&entries, &conflicts, &in_full);
		let mut plan = plan_update(&here, known, &moved_here);
		if !agreed {
			self.hold_back(&here, &entries, &mut plan, &mut updated)?;
		}
		let noted = note_writing(&index, tree, &plan.arriving)?;
		self.carry_out(&here, (&plan, known), cut, (&mut updated, &mut changes));
		if cut.is_some() {
			return Ok(updated);
		}
		let whole = here.whole;
		index.change(tree, &changes.removed, &changes.set)?;
		index.forget_conflicts(tree, &changes.settled)?;
		self.note_secrets(space, (tree, &index), &state, &changes.set)?;
		self.note_secret_versions(space, (tree, &index), changes.sources)?;
		self.settle_repositories(space, (tree, &index), &mut updated)?;
		if partial {
			index.take_parts(tree, &to_pull.revisions)?;
		}
		// A lost index holds the whole copy again only once every copy was looked at.
		if whole || (!changes.unknown && updated.skipped.is_empty()) {
			index.know(tree)?;
		}
		if noted {
			index.forget_writing(tree)?;
		}
		for list in [
			&mut updated.written,
			&mut updated.merged,
			&mut updated.conflicts,
			&mut updated.unsettled,
		] {
			list.sort();
			list.dedup();
		}
		Ok(updated)
	}

	/// Carries out an update's plan: deletions, then moves, all at once, then what arrives at
	/// each path, which stops once it has written as many copies as `cut` says, if it says.
	fn carry_out(
		&self,
		here: &Here<'_>,
		(plan, (entries, conflicts, in_full)): (&Plan, Known<'_>),
		cut: Option<usize>,
		(updated, changes): (&mut Updated, &mut Changes),
	) {
		let state = here.state;
		for (path, entry) in &plan.deleted {
			let conflict = conflicts.get(path);
			// One file that fails leaves the others to update.
			if let Err(error) = self.delete_copy(here, (path, entry, conflict), (updated, changes))
			{
				updated.skipped.push((path.clone(), error.to_string()));
			}
		}
		for (path, entry) in &plan.displaced {
			displace_copy(here.place, (path, entry), (updated, changes));
		}
		// Conflicts about files that the tree no longer holds, with no copy here.
		for (path, conflict) in conflicts {
			let gone = !state.by_entity.contains_key(&conflict.entity)
				&& !in_full.contains(&conflict.entity)
				&& !entries.contains_key(path);
			if gone && conflict.left.is_none() {
				changes.settled.push(path.clone());
			}
		}
		let failed = carry_out_moves(here.place, (entries, &plan.moves), (updated, changes));
		for (from, to) in &plan.renamed {
			if let Some(entry) = entries.get(from) {
				changes.removed.push(from.clone());
				changes.set.push((to.clone(), entry.clone()));
			}
		}
		for arrival in &plan.arriving {
			if cut.is_some_and(|cut| updated.written.len() >= cut) {
				break;
			}
			if failed.contains(&arrival.entity) {
				let why = "it could not be moved where the tree has it".to_owned();
				updated.skipped.push((arrival.path.clone(), why));
				continue;
			}
			// One file that fails leaves the others to update.
			if let Err(error) = self.arrive(here, arrival, (updated, changes)) {
				updated
					.skipped
					.push((arrival.path.clone(), error.to_string()));
			}
		}
	}

	/// The tree to bring a copy to, of the tree as it is `now`: without the commits of other
	/// devices whose parts have not all arrived. This replica's own commits cut short stay
	/// in, as its copy holds what they recorded, and so do those whose parts this copy took.
	pub(super) fn state_to_pull(
		&self,
		space: SpaceId,
		tree: EntityId,
		now: TreeState,
		index: &Index,
	) -> Result<ToPull, NodeError> {
		let cut = self.cut_short(space, tree)?;
		let revisions = cut.iter().map(|cut| cut.revision).collect();
		let this_replica = self.replica.signing.verifying_key();
		let taken = index.taken_parts(tree)?;
		let mut without = BTreeSet::new();
		let mut waiting = Vec::new();
		for cut in cut {
			if taken.contains(&cut.revision) {
				continue;
			}
			let changes = self.revision_changes(space, tree, cut.revision)?;
			let log = self.space(space)?.stored.log();
			let own = match changes.first() {
				Some(first) => log
					.change(*first)?
					.is_some_and(|change| *change.author() == this_replica),
				None => true,
			};
			if !own {
				without.extend(changes);
				waiting.push(cut);
			}
		}
		let state = if without.is_empty() {
			now
		} else {
			self.tree_state_without(space, tree, &without)?
		};
		Ok(ToPull {
			state,
			waiting,
			revisions,
		})
	}

	/// Where the person moved copies, not committed, by where the index has them, as a commit
	/// would find them: looked for only where a copy is gone from its path and something
	/// arrives at it.
	fn moved_here(
		&self,
		here: &Here<'_>,
		entries: &BTreeMap<String, Entry>,
		purged: &Purged,
	) -> Result<BTreeMap<String, String>, NodeError> {
		let place = here.place;
		let gone = entries.iter().any(|(path, entry)| {
			here.state.by_entity.contains_key(&entry.entity)
				&& !here.state.all_heads(entry.entity).is_subset(&entry.heads)
				&& located(place.root, path, place.apart) == Located::Absent
		});
		if !gone {
			return Ok(BTreeMap::new());
		}
		let copy = (here.tree, place.root);
		let compared = self.compare(here.space, copy, here.state, here.index, (purged, false))?;
		Ok(compared
			.pending
			.into_iter()
			.filter_map(|pending| match pending.change {
				Change::Moved { from } => Some((from, pending.path)),
				_ => None,
			})
			.collect())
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
			edited: settled.is_some() || (!unedited && (entry.is_some() || found.is_some())),
			before,
			from,
			from_parts,
			found,
		}))
	}

	/// Brings what the tree shows of a file or a link to its copy.
	fn arrive(
		&self,
		here: &Here<'_>,
		arrival: &Arriving,
		(updated, changes): (&mut Updated, &mut Changes),
	) -> Result<(), NodeError> {
		if nothing_new(here.state, arrival, (updated, changes)) {
			return Ok(());
		}
		let Some(mine) = self.mine(here, arrival, updated)? else {
			return Ok(());
		};
		if arrival.entry.is_none() && arrival.conflict.is_none() && !here.whole {
			self.arrive_unknown(here, arrival, &mine, (updated, changes));
			return Ok(());
		}
		let Some(mut outcome) = self.outcome(here, arrival, &mine)? else {
			let why = "this device holds no copy of its content".to_owned();
			updated.skipped.push((arrival.path.clone(), why));
			return Ok(());
		};
		let from_bit = is_executable(mine.from.as_ref());
		let tree_bit = is_executable(Some(&arrival.version));
		let copy_bit = mine.executable.unwrap_or(from_bit);
		let bit = whole(Some(&from_bit), &copy_bit, &tree_bit).unwrap_or(tree_bit);
		let conflict = self.conflict_of(here, arrival, (&mine, &mut outcome), bit, changes)?;
		// Kept before the copy is written, so that no commit takes in its markers, whatever
		// stops the update.
		if let Some(conflict) = &conflict {
			here.index.keep_conflict(here.tree, &arrival.at, conflict)?;
		}
		let wrote = match &outcome.holds {
			Some(holds) => self.write_mine(here, arrival, (&mine, holds, bit)),
			None => Ok(false),
		};
		let wrote = match wrote {
			Ok(wrote) => wrote,
			Err(why) => {
				updated.skipped.push((arrival.at.clone(), why));
				match &arrival.conflict {
					Some((kept_at, earlier)) if *kept_at == arrival.at => {
						here.index.keep_conflict(here.tree, kept_at, earlier)?;
					}
					_ => here
						.index
						.forget_conflicts(here.tree, std::slice::from_ref(&arrival.at))?,
				}
				return Ok(());
			}
		};
		if let Some((kept_at, _)) = &arrival.conflict
			&& (conflict.is_none() || *kept_at != arrival.at)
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
		if outcome.holds.is_some() || arrival.entry.is_some() {
			let now = match located(here.place.root, &arrival.at, here.place.apart) {
				Located::Here(on_disk) => look(&on_disk).ok(),
				Located::Absent | Located::Unknown(_) => None,
			};
			let as_tree = conflict.is_none()
				&& !mine.edited
				&& arrival.at == arrival.path
				&& outcome.holds.is_some();
			changes.set.push((
				arrival.path.clone(),
				Entry {
					entity: arrival.entity,
					version: arrival.version.clone(),
					size: now.as_ref().map_or(0, |now| now.size),
					modified: now.filter(|_| as_tree).and_then(|now| now.modified),
					read_at: here.read_at,
					heads: outcome.heads,
					parts: here.state.parts_of(arrival.entity),
				},
			));
		}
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
		let contested = state.contested.contains(&entity);
		// A copy that lacks a file which a device deleted while another changed it keeps
		// lacking it; a file new to the copy is written.
		let new_here = mine.piece.is_none()
			&& arrival.entry.is_none()
			&& arrival.conflict.is_none()
			&& !contested;
		let mut outcome = Outcome {
			holds: None,
			stages: [None, None, None],
			merged: false,
			what: Clashes {
				path: arrival.moved_apart.is_some(),
				..Clashes::default()
			},
			heads: arrival.heads.clone(),
			others: Vec::new(),
			owner: entity,
			in_tree: arrival
				.moved_apart
				.as_ref()
				.is_some_and(|(_, _, in_tree)| *in_tree),
		};
		match self.becoming(here, arrival, (mine, new_here))? {
			Becomes::Missing => return Ok(None),
			Becomes::Absent => {
				outcome.what.deletion = true;
				outcome.in_tree |= contested;
				let theirs = self.tree_piece(here, entity, &arrival.version)?;
				let base = self.base_piece(here, arrival, mine)?;
				outcome.stages = [base, None, theirs];
			}
			Becomes::Holds(piece, merged) => {
				outcome.stages = [None, Some(piece.clone()), Some(piece.clone())];
				if contested {
					outcome.what.deletion = true;
					outcome.in_tree = true;
					outcome.stages[2] = None;
				}
				if outcome.what.path {
					outcome.stages[0] = Some(piece.clone());
				}
				outcome.holds = Some(Writes::Piece(piece));
				outcome.merged = merged;
			}
			Becomes::Clash(found, taken, files) => {
				match taken {
					// Branches of the tree, up to the first that clashes: the others wait.
					Some(taken) => {
						outcome.what.content = true;
						outcome.in_tree = true;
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
							outcome.in_tree = true;
							outcome.owner = first;
							outcome.others = rest.to_vec();
							outcome.heads = files
								.iter()
								.filter_map(|file| state.heads.get(file))
								.flat_map(super::Heads::all)
								.chain(mine.before.iter().copied())
								.collect();
						}
					}
				}
				outcome.in_tree |= contested;
				outcome.what.deletion |= contested;
				let found = *found;
				outcome.holds = Some(match &found.marked {
					Some(marked) => Writes::Marked(marked.clone()),
					None => Writes::Piece(found.ours.clone()),
				});
				outcome.stages = [found.base, Some(found.ours), Some(found.theirs)];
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
			what.deletion |= before.deletion;
			what.path |= before.path;
			what.files |= before.files;
			outcome.in_tree |= earlier.in_tree;
			outcome.others.extend(earlier.others.iter().copied());
			outcome.others.push(earlier.entity);
			let owner = outcome.owner;
			// Each once, in their order: the other side's file last.
			let mut seen = BTreeSet::from([owner]);
			outcome.others.retain(|other| seen.insert(*other));
			outcome.heads.extend(earlier.heads.iter().copied());
		}
		let theirs_at = arrival
			.moved_apart
			.as_ref()
			.map_or(&arrival.at, |(_, theirs, _)| theirs);
		let base_at = arrival
			.moved_apart
			.as_ref()
			.and_then(|(from, _, _)| from.as_ref())
			.unwrap_or(&arrival.at);
		let [base, ours, theirs] = outcome.stages.clone();
		let staged = |piece: Option<Piece>, at: &String, bit: bool| {
			piece
				.map(|piece| self.stage_of(here.space, (piece, at, bit), arrival.secret))
				.transpose()
		};
		Ok(Some(Unsettled {
			entity: outcome.owner,
			clashes: outcome.what,
			settled: keeps_settlement,
			edited: mine.edited,
			in_tree: outcome.in_tree,
			secret: arrival.secret,
			emptied: false,
			heads: outcome.heads.clone(),
			before: mine.before.clone(),
			others: outcome.others.clone(),
			sources,
			left: outcome.holds.as_ref().map(|holds| holds.version(bit)),
			base: staged(base, base_at, is_executable(mine.from.as_ref()))?,
			ours: staged(ours, &arrival.at, bit)?,
			theirs: staged(theirs, theirs_at, bit)?,
		}))
	}

	/// What becomes of a copy that the index has no entry of, once the index was lost: one
	/// that holds what the tree shows is recorded, one that is not there is written, and
	/// another stays as it is.
	fn arrive_unknown(
		&self,
		here: &Here<'_>,
		arrival: &Arriving,
		mine: &Mine,
		(updated, changes): (&mut Updated, &mut Changes),
	) {
		let state = here.state;
		let path = &arrival.path;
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
			heads: heads.clone(),
			parts: if version == arrival.version {
				state.parts_of(arrival.entity)
			} else {
				Vec::new()
			},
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
				updated.kept.push((path.clone(), why));
			}
			return;
		}
		let content = state.content(&version, arrival.secret);
		match self.write_new(here.space, here.place, path, &content) {
			Ok(found) => {
				updated.written.push(path.clone());
				changes.set.push((path.clone(), entry(&found)));
			}
			Err(why) => updated.skipped.push((path.clone(), why)),
		}
	}

	/// What the tree shows of a file or a link, as a merge takes it; `None` if this device
	/// holds no copy of it.
	fn tree_piece(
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
	fn versions_among(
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
		(mine, new_here): (&Mine, bool),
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
		let fresh =
			new_here || (mine.piece.is_none() && !mine.edited && !state.contested.contains(&file));
		let (piece, merged) = match &mine.piece {
			None if !fresh => return Ok(Becomes::Absent),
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
			None => match self.tree_piece(here, file, &version)? {
				Some(piece) => (piece, branched.is_some()),
				None => return Ok(Becomes::Missing),
			},
			// A file that the tree does not hold is where one arrives.
			Some(piece) if of.is_none() => {
				if same_content(&piece.version, &version) {
					(piece.clone(), false)
				} else {
					let Some(theirs) = self.tree_piece(here, file, &version)? else {
						return Ok(Becomes::Missing);
					};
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
				let Some(theirs) = self.tree_piece(here, file, &version)? else {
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
		let Some(theirs) = self.tree_piece(here, rival, &theirs)? else {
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
		let text = match holds {
			Writes::Marked(text)
			| Writes::Piece(Piece {
				text: Some(text), ..
			}) => Some(text),
			Writes::Piece(_) => None,
		};
		let content = match text {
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

	/// Deletes the copy at `path` of a file deleted elsewhere, if it holds the version it was
	/// written or committed at, and is still the file read. An edited copy stays, and its
	/// edits clash with the deletion.
	fn delete_copy(
		&self,
		here: &Here<'_>,
		(path, entry, conflict): (&String, &Entry, Option<&Unsettled>),
		(updated, changes): (&mut Updated, &mut Changes),
	) -> Result<(), NodeError> {
		let place = here.place;
		let on_disk = match located(place.root, path, place.apart) {
			Located::Here(on_disk) => on_disk,
			Located::Absent => {
				// Deleted here too.
				changes.removed.push(path.clone());
				changes.settled.extend(conflict.map(|_| path.clone()));
				return Ok(());
			}
			Located::Unknown(why) => {
				updated.skipped.push((path.clone(), why));
				return Ok(());
			}
		};
		let read = look(&on_disk)
			.ok()
			.and_then(|found| copy_version(&found).map(|holds| (found, holds)));
		let Some((found, holds)) = read else {
			updated
				.skipped
				.push((path.clone(), "it cannot be read".to_owned()));
			return Ok(());
		};
		let secret = here.state.is_secret(entry.entity) || conflict.is_some_and(|at| at.secret);
		let mut ours = None;
		let unedited = match conflict {
			Some(conflict) if !conflict.settled => {
				let as_left = conflict
					.left
					.as_ref()
					.is_some_and(|left| same_content(&holds, left));
				if !as_left || conflict.emptied || conflict.clashes.revert {
					updated.unsettled.push(path.clone());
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
				updated.kept.push((path.clone(), why));
				return Ok(());
			}
			match fs::remove_file(&on_disk) {
				Ok(()) => {
					sync_folder_of(&on_disk);
					updated.deleted.push(path.clone());
					changes.removed.push(path.clone());
					changes.settled.extend(conflict.map(|_| path.clone()));
				}
				Err(error) => updated.skipped.push((path.clone(), error.to_string())),
			}
			return Ok(());
		}
		let piece = match ours {
			Some(piece) => piece,
			None => piece_found(&found, &holds)?,
		};
		let copy = (&found, &holds, piece);
		self.edited_and_deleted(here, (path, entry, secret), copy, (updated, changes))
	}

	/// Keeps the clash of a copy edited here, of a file deleted elsewhere, which stays: this
	/// copy's side is `piece`, which the copy that `found` is gets back if it held markers.
	fn edited_and_deleted(
		&self,
		here: &Here<'_>,
		(path, entry, secret): (&String, &Entry, bool),
		(found, holds, piece): (&Found, &Version, Piece),
		(updated, changes): (&mut Updated, &mut Changes),
	) -> Result<(), NodeError> {
		let bit = found
			.executable
			.unwrap_or(is_executable(Some(&entry.version)));
		let mut heads = entry.heads.clone();
		heads.extend(
			here.state
				.heads
				.get(&entry.entity)
				.into_iter()
				.flat_map(super::Heads::all),
		);
		let base = if entry.parts.is_empty() {
			self.piece_of(here.space, &entry.version, secret)?
		} else {
			None
		};
		let stage = |piece: Piece| self.stage_of(here.space, (piece, path, bit), secret);
		let mut sources = entry.parts.clone();
		if let Version::File { content, .. } = entry.version {
			sources.push(content);
		}
		if secret {
			let of = |source: &Hash| (entry.entity, *source);
			changes.sources.extend(sources.iter().map(of));
		}
		let kept = Unsettled {
			entity: entry.entity,
			clashes: Clashes {
				deletion: true,
				..Clashes::default()
			},
			settled: false,
			edited: true,
			in_tree: false,
			secret,
			emptied: false,
			heads: heads.clone(),
			before: entry.heads.clone(),
			others: Vec::new(),
			sources,
			left: Some(piece.version.with_bit(bit)),
			base: base.map(stage).transpose()?,
			ours: Some(stage(piece.clone())?),
			theirs: None,
		};
		here.index.keep_conflict(here.tree, path, &kept)?;
		// The markers of an earlier clash go: this copy's side is what is left to keep.
		if !same_content(holds, &piece.version)
			&& let Some(text) = &piece.text
			&& let Err(why) = self.write_over(here.space, found, &Content::bytes(text, bit, secret))
		{
			updated.skipped.push((path.clone(), why));
		}
		changes.set.push((
			path.clone(),
			Entry {
				heads,
				modified: None,
				..entry.clone()
			},
		));
		updated.conflicts.push(path.clone());
		Ok(())
	}

	/// Settles the Git repositories that this copy holds and that changed elsewhere: one
	/// deleted elsewhere keeps its folder, with the work it may hold, marked so that commits
	/// leave it out until the person deletes it or renames it to keep it; one moved
	/// elsewhere stays, listed, for the person to move.
	fn settle_repositories(
		&self,
		space: SpaceId,
		(tree, index): (EntityId, &Index),
		updated: &mut Updated,
	) -> Result<(), NodeError> {
		let recorded: BTreeMap<EntityId, String> = self
			.recorded_repositories(space, tree)?
			.into_iter()
			.map(|recorded| (recorded.entity, recorded.path))
			.collect();
		let mut gone = Vec::new();
		for (path, (entity, _)) in index.repositories(tree)? {
			match recorded.get(&entity) {
				Some(now) if *now == path => {}
				Some(now) => {
					let why =
						format!("a Git repository moved elsewhere to {now}: move its folder there");
					updated.kept.push((path, why));
				}
				None => {
					let why = "a Git repository deleted from the tree elsewhere, whose folder stays \
					           with its work until you delete it";
					index.mark(tree, &path, why)?;
					updated.kept.push((path.clone(), why.to_owned()));
					gone.push(path);
				}
			}
		}
		index.forget_repositories(tree, &gone)
	}

	/// Holds back, until the person agrees, what changed elsewhere that could expose a
	/// secret: a move of a secret file, which could put its plain copy where a web server or
	/// a sync program publishes it; and a `.nibsecret` file that loses lines, by an edit, a
	/// move or a deletion, which could make new files ordinary. Any replica of the space can
	/// make such changes, an AI agent's too. What it holds back stays as the copy has it.
	fn hold_back(
		&self,
		here: &Here<'_>,
		entries: &BTreeMap<String, Entry>,
		plan: &mut Plan,
		updated: &mut Updated,
	) -> Result<(), NodeError> {
		let mut held: BTreeSet<EntityId> = BTreeSet::new();
		plan.moves.retain(|(from, to)| {
			let Some(entry) = entries.get(from) else {
				return true;
			};
			if here.state.is_secret(entry.entity) || is_nibsecret(from) {
				updated.held.push(format!("{from} -> {to}"));
				held.insert(entry.entity);
				return false;
			}
			true
		});
		plan.deleted.retain(|(path, entry)| {
			if is_nibsecret(path) {
				updated.held.push(path.clone());
				held.insert(entry.entity);
				return false;
			}
			true
		});
		for arrival in &plan.arriving {
			if held.contains(&arrival.entity) || !is_nibsecret(&arrival.path) {
				continue;
			}
			let Some(entry) = &arrival.entry else {
				continue;
			};
			if same_content(&entry.version, &arrival.version) {
				continue;
			}
			let mine = Mine {
				piece: None,
				executable: None,
				edited: false,
				before: entry.heads.clone(),
				from: Some(entry.version.clone()),
				from_parts: Vec::new(),
				found: None,
			};
			let text =
				|piece: Option<Piece>| piece.and_then(|piece| piece.text).unwrap_or_default();
			let was = text(self.base_piece(here, arrival, &mine)?);
			let becomes = text(self.tree_piece(here, arrival.entity, &arrival.version)?);
			let was = String::from_utf8_lossy(&was);
			let becomes = String::from_utf8_lossy(&becomes);
			if !lines(&was).is_subset(&lines(&becomes)) {
				updated.held.push(arrival.path.clone());
				held.insert(arrival.entity);
			}
		}
		plan.arriving
			.retain(|arrival| !held.contains(&arrival.entity));
		updated.held.sort();
		Ok(())
	}
}

/// What an update writes into a copy.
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
fn piece_found(found: &Found, holds: &Version) -> Result<Piece, NodeError> {
	if found.kind != FoundKind::File || found.size > READ_LIMIT {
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

/// The contents of the tree that the stages of a conflict at a copy are made of.
fn sources(state: &TreeState, arrival: &Arriving, mine: &Mine, others: &[EntityId]) -> Vec<Hash> {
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

/// Deletes the copy at `path` of a file that moved elsewhere onto a path where another file's
/// copy is, whose clash the copy there shows; an edited copy stays, and is listed.
fn displace_copy(
	place: Place<'_>,
	(path, entry): (&String, &Entry),
	(updated, changes): (&mut Updated, &mut Changes),
) {
	let Located::Here(on_disk) = located(place.root, path, place.apart) else {
		changes.removed.push(path.clone());
		return;
	};
	let unedited = look(&on_disk).is_ok_and(|found| {
		copy_version(&found).is_some_and(|holds| same_version(&found, &holds, &entry.version))
			&& super::write::still_the_copy(&found)
	});
	if !unedited {
		let why = "edited here, and moved elsewhere onto a path that another file holds".to_owned();
		updated.kept.push((path.clone(), why));
		return;
	}
	match fs::remove_file(&on_disk) {
		Ok(()) => {
			sync_folder_of(&on_disk);
			updated.deleted.push(path.clone());
			changes.removed.push(path.clone());
		}
		Err(error) => updated.skipped.push((path.clone(), error.to_string())),
	}
}

/// Moves the copies of files moved elsewhere, all at once, so that swaps and chains
/// work, and returns the files whose copies could not be moved.
fn carry_out_moves(
	place: Place<'_>,
	(entries, moves): (&BTreeMap<String, Entry>, &[(String, String)]),
	(updated, changes): (&mut Updated, &mut Changes),
) -> BTreeSet<EntityId> {
	let at = undo_moves_at(place, moves, &mut updated.skipped);
	let mut failed = BTreeSet::new();
	for (from, to) in moves {
		let Some(entry) = entries.get(from) else {
			continue;
		};
		if at.get(from) == Some(to) {
			updated.moved.push((from.clone(), to.clone()));
			changes.removed.push(from.clone());
			changes.set.push((to.clone(), entry.clone()));
		} else {
			failed.insert(entry.entity);
		}
	}
	failed
}

/// Notes in the index the versions of secret files that an update is about to write: with
/// the secrets locked, only this tells a copy written here, before a crash cut the update
/// short, from one edited here. Returns whether it noted any.
fn note_writing(index: &Index, tree: EntityId, arriving: &[Arriving]) -> Result<bool, NodeError> {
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
	index.about_to_write(tree, &secrets)?;
	Ok(true)
}

/// What an update does, file by file.
#[derive(Default)]
struct Plan {
	/// The copies of files deleted elsewhere, with their entries.
	deleted: Vec<(String, Entry)>,
	/// The copies of files that moved elsewhere onto a path where another copy is.
	displaced: Vec<(String, Entry)>,
	/// The moves of copies.
	moves: Vec<(String, String)>,
	/// The entries that go to another path, whose copies stay, as the person moved them.
	renamed: Vec<(String, String)>,
	arriving: Vec<Arriving>,
}

/// Whether the copy at `path` is as the update left it that wrote `conflict`, so that the
/// person has not begun to settle it.
fn as_left(place: Place<'_>, path: &str, conflict: &Unsettled) -> bool {
	match (located(place.root, path, place.apart), &conflict.left) {
		(Located::Here(on_disk), Some(left)) => look(&on_disk)
			.ok()
			.and_then(|found| copy_version(&found))
			.is_some_and(|holds| same_content(&holds, left)),
		(Located::Absent, None) => true,
		_ => false,
	}
}

/// What an update looks up of the copy: the index's entries and conflicts, by path, and the
/// files that the tree holds, or would hold with every commit whole.
type Known<'a> = (
	&'a BTreeMap<String, Entry>,
	&'a BTreeMap<String, Unsettled>,
	&'a BTreeSet<EntityId>,
);

/// The copies of files deleted elsewhere, with their entries, but of those whose deletion
/// the copy knows of already, or that are only left out, with a commit not yet whole.
fn deleted_elsewhere(
	state: &TreeState,
	in_full: &BTreeSet<EntityId>,
	ours: &BTreeMap<EntityId, (&String, &Entry)>,
) -> Vec<(String, Entry)> {
	let mut deleted = Vec::new();
	for (entity, (path, entry)) in ours {
		if state.by_entity.contains_key(entity) || in_full.contains(entity) {
			continue;
		}
		let seen = state
			.heads
			.get(entity)
			.is_some_and(|heads| heads.all().all(|head| entry.heads.contains(&head)));
		if !seen {
			deleted.push(((*path).clone(), (*entry).clone()));
		}
	}
	deleted
}

/// What changed elsewhere, file by file: of the copy as the index has it, where the person
/// moved copies, not committed, by where the index has them.
fn plan_update(
	here: &Here<'_>,
	(entries, conflicts, in_full): Known<'_>,
	moved_here: &BTreeMap<String, String>,
) -> Plan {
	let state = here.state;
	let ours: BTreeMap<EntityId, (&String, &Entry)> = entries
		.iter()
		.map(|(path, entry)| (entry.entity, (path, entry)))
		.collect();
	let mut plan = Plan {
		deleted: deleted_elsewhere(state, in_full, &ours),
		..Plan::default()
	};
	for (&entity, shown) in &state.by_entity {
		let group = state.beside(entity);
		let own = ours.get(&entity);
		if group[0] != entity {
			if let Some((from, entry)) = own
				&& *from != shown
			{
				plan.displaced.push(((*from).clone(), (*entry).clone()));
			}
			continue;
		}
		// A file whose content was purged has nothing to write: settling deletes it.
		let Some(version) = state.own.get(&entity).cloned().flatten() else {
			continue;
		};
		let at_shown = group
			.iter()
			.filter_map(|other| ours.get(other))
			.find(|(path, _)| *path == shown);
		if let (Some((_, there)), Some((from, entry))) = (at_shown, own)
			&& there.entity != entity
		{
			plan.displaced.push(((*from).clone(), (*entry).clone()));
		}
		let other_path = |paths: &[String], not: &String| {
			paths
				.iter()
				.find(|path| *path != not)
				.cloned()
				.unwrap_or_else(|| not.clone())
		};
		let apart = state.paths.get(&entity);
		let mut arrival = Arriving {
			entity,
			path: shown.clone(),
			at: shown.clone(),
			entry: None,
			conflict: None,
			version,
			heads: state.all_heads(entity),
			moved_apart: apart.map(|(paths, from)| (from.clone(), other_path(paths, shown), true)),
			secret: state.is_secret(entity),
		};
		let Some((from, entry)) = at_shown.or(own) else {
			let conflict = conflicts.get(shown);
			arrival.conflict = conflict.map(|conflict| (shown.clone(), conflict.clone()));
			plan.arriving.push(arrival);
			continue;
		};
		arrival.entry = Some((*entry).clone());
		// Where the copy is, and where the tree has it: of a file moved apart, where this
		// copy has it, if that is one of its paths.
		let copy_at = moved_here.get(*from).unwrap_or(from);
		let conflict = conflicts.get(copy_at);
		arrival.conflict = conflict.map(|conflict| (copy_at.clone(), conflict.clone()));
		let goes = match apart {
			Some((paths, split)) if paths.contains(from) => {
				arrival.moved_apart = Some((split.clone(), other_path(paths, from), true));
				*from
			}
			_ => shown,
		};
		let began = conflict
			.is_some_and(|conflict| !conflict.settled && !as_left(here.place, copy_at, conflict));
		if goes == *from || began {
			arrival.path.clone_from(from);
			arrival.at.clone_from(copy_at);
			// A move not committed that clashed with the tree's still does.
			if let Some(conflict) = conflict
				&& conflict.clashes.path
				&& !conflict.in_tree
				&& !conflict.settled
				&& copy_at != *from
			{
				let base = conflict.base.as_ref().map(|base| base.path.clone());
				arrival.moved_apart = Some((base, (*from).clone(), false));
			}
		} else if copy_at == *from {
			plan.moves.push(((*from).clone(), goes.clone()));
		} else {
			plan.renamed.push(((*from).clone(), goes.clone()));
			if copy_at != goes {
				// Moved here to one path, not committed, and elsewhere to another.
				arrival.at.clone_from(copy_at);
				arrival.moved_apart = Some((Some((*from).clone()), goes.clone(), false));
			}
		}
		plan.arriving.push(arrival);
	}
	plan
}
