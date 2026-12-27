//! Keeping a live place in step with its space, one pass at a time: what programs saved in the
//! folder is recorded first, each file by a change of its own; then what clashes is settled
//! apart, with nobody asked; and then what arrived is written
//! ([technical design: live places]).
//!
//! [technical design: live places]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#154-live-places

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

use nibkeep_base::{EntityId, SpaceId};
use nibkeep_crypto::rand_core::CryptoRng;
use nibkeep_files::free_name;
use nibkeep_log::ChangeId;
use nibkeep_merge::Side;
use nibkeep_model::{Name, Value, fields};
use nibkeep_std::{SECRET_FILE, SYMBOLIC_LINK};
use unicode_normalization::UnicodeNormalization as _;

use super::branches::{Merge, Piece, merge};
use super::commit::{Committing, Takes, ToRecord, emptied, replacing, with_secrets};
use super::compare::{Compared, Pending, PendingFolder, folder_changes, secrecy};
use super::index::{Index, Taken, Taking, Version};
use super::pace::{Limits, Paces, Pacing};
use super::repositories::GitReader;
use super::saves::{FoundEdit, edits_in};
use super::state::{FolderState, joined, split};
use super::update::piece_found;
use super::walk::{FoundKind, nanos};
use super::{Change, Commit, Committed, Kept, PLACE_TYPES, PlaceChange, PlaceMode, Purged};
use super::{SettledClash, Updated, on_demand};
use crate::library::Library;
use crate::{MemberRole, NodeError};

/// How to keep a live place in step.
#[derive(Default)]
pub struct Keeping<'a> {
	agreed: bool,
	git: Option<&'a GitReader>,
	pub(super) paces: Option<(&'a mut Paces, Instant)>,
	pub(super) limits: Limits<'a>,
}

impl<'a> Keeping<'a> {
	/// With nobody asked: what waits for the person's agreement stays as it is. Everything
	/// that was saved is recorded at once.
	#[must_use]
	pub fn new() -> Self {
		Self::default()
	}

	/// With what waits for the person's agreement: that every file of the place was deleted,
	/// what was edited from a version that this replica does not know, and what
	/// [`Updated::held`] lists.
	#[must_use]
	pub fn agreed(mut self) -> Self {
		self.agreed = true;
		self
	}

	/// With each save recorded when it is due at `now`, by how the files were being saved in
	/// the passes before, which `paces` holds: nothing while a program still writes a file.
	/// What is not due yet stays as it is ([`KeptInStep::resting`]), and
	/// [`Paces::next_look`] says when to look again.
	#[must_use]
	pub fn paced(mut self, paces: &'a mut Paces, now: Instant) -> Self {
		self.paces = Some((paces, now));
		self
	}

	/// Records the Git repositories in the folder too, as `git` reads them: their remotes and
	/// branches, and the commits of those that are pinned. With [`Keeping::paced`], it is asked
	/// only about those in which something was done, once they rest. Without it, what the space
	/// records of repositories stays as it is.
	#[must_use]
	pub fn reading_git(mut self, git: &'a GitReader) -> Self {
		self.git = Some(git);
		self
	}

	/// With at most `share` spent on recording what was saved, and as long on writing what
	/// arrived, but for the first file of each, and with nothing begun once `stop` says so, when
	/// a file being read is left too. What is left waits for the next pass
	/// ([`KeptInStep::unfinished`]).
	#[must_use]
	pub fn for_at_most(mut self, share: Duration, stop: &'a dyn Fn() -> bool) -> Self {
		self.limits.share = Some(share);
		self.limits.stop = Some(stop);
		self
	}

	/// Where the system lists the size and time of a folder's files with their names, as
	/// Windows does, takes a file for unchanged by them, and opens none to look at it. That
	/// may miss, for a while, the change of one that a program keeps open, or that has several
	/// names. So this is for a pass after the system told of a change, with others that look
	/// at each file now and then.
	#[must_use]
	pub fn glancing(mut self) -> Self {
		self.limits.glances = true;
		self
	}
}

/// What keeping a live place in step did. Where it did something, that may have left more for
/// the next pass.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KeptInStep {
	/// What was saved in the folder and is recorded now, by path.
	pub recorded: Vec<PlaceChange>,
	/// What it recorded of Git repositories, by path.
	pub repositories: Vec<PlaceChange>,
	/// The files whose versions clashed, which were settled apart.
	pub settled: Vec<SettledClash>,
	/// The files renamed in the space, as another has their path: the path, and the new one.
	pub renamed: Vec<(String, String)>,
	/// What was written into the folder.
	pub updated: Updated,
	/// What was saved in the folder and no version holds, and is kept as a save on this device
	/// now, by path.
	pub saved: Vec<String>,
	/// What was saved and is not due to be recorded yet, by path; a folder's ends in `/`.
	pub resting: Vec<String>,
	/// What stays as it is, by path, with why: what was saved and cannot be recorded, and what
	/// the space holds and the folder does not show.
	pub waiting: Vec<(String, String)>,
	/// Whether its time was over before everything was recorded and written, so that another
	/// pass goes on with the rest.
	pub unfinished: bool,
}

/// How the last pass of a live place left it, whichever program made it
/// ([`Library::place_standing`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlaceStanding {
	/// Why the pass failed, if it did.
	pub failed: Option<String>,
	/// Whether it left something to the next pass by itself: what is still being saved, or
	/// what its time was over for.
	pub goes_on: bool,
	/// What stays as it is until something changes, by path, with why: what cannot be
	/// recorded, and what the folder does not show of the space. At most the first 1,000.
	pub waits: Vec<(String, String)>,
	/// How much waits in all.
	pub waiting: usize,
}

impl PlaceStanding {
	/// The most that is kept of what waits: enough to show, though all of a large folder does.
	const MOST: usize = 1_000;

	fn failed(error: &NodeError) -> Self {
		Self {
			failed: Some(error.to_string()),
			..Self::default()
		}
	}

	/// How a pass left its place.
	fn after(passed: &Result<KeptInStep, NodeError>) -> Self {
		let kept = match passed {
			Ok(kept) => kept,
			Err(error) => return Self::failed(error),
		};
		let updated = &kept.updated;
		let mut waits: BTreeMap<&str, &str> = BTreeMap::new();
		for (path, why) in [&kept.waiting, &updated.skipped, &updated.kept]
			.into_iter()
			.flatten()
		{
			waits.entry(path).or_insert(why);
		}
		for path in &updated.held {
			waits.entry(path).or_insert(HELD);
		}
		Self {
			failed: None,
			goes_on: kept.unfinished || !kept.resting.is_empty(),
			waiting: waits.len(),
			waits: (waits.into_iter().take(Self::MOST))
				.map(|(path, why)| (path.to_owned(), why.to_owned()))
				.collect(),
		}
	}
}

/// What recording the saves of a live place did.
#[derive(Default)]
struct Saves {
	/// What it recorded, as a commit lists it.
	committed: Committed,
	/// The files whose saves it kept, by path, and those of which some were kept before that no
	/// version had come after.
	saved: Vec<String>,
	open: BTreeSet<String>,
	/// The changes that are not due yet.
	resting: Vec<String>,
	/// The changes that it left, with why.
	waiting: Vec<(String, String)>,
	/// What could not be compared, with why, which the update tells too, if there is one.
	skipped: Vec<(String, String)>,
	/// The last changes of the space that the place is in line with once they are recorded, if
	/// nothing is left to settle or to write; `None` if something may be.
	up_to: Option<BTreeSet<ChangeId>>,
	/// Whether its time was over before everything was recorded.
	unfinished: bool,
}

impl Saves {
	/// Notes that the changes at these paths wait, and why.
	fn waits(&mut self, paths: &[String], why: &str) {
		(self.waiting).extend(paths.iter().map(|path| (path.clone(), why.to_owned())));
	}
}

/// How a pass of a live place records.
struct Passing<'a, 'p> {
	/// What it takes, as a commit chooses.
	commit: &'a Commit<'a>,
	/// Whether the person asked for the commit, which what no commit takes then stops.
	asked: bool,
	/// Which saves are due, and for how long it may go on.
	pacing: &'a Pacing<'p>,
	/// What reads Git, unless the commit says it, or nothing does.
	git: Option<&'a GitReader>,
	/// The place's mode, a live one.
	mode: PlaceMode,
}

/// What a live place's comparison leaves to record.
#[derive(Default)]
struct ToSave {
	files: Vec<Pending>,
	folders: Vec<PendingFolder>,
	/// The paths with a conflict that a command of the person's left.
	unsettled: Vec<String>,
	/// The paths edited from a version that this replica does not know.
	unknown: Vec<String>,
}

/// How often a pass looks at a place again where something came into the space, to what it was
/// about to record, before it leaves the rest to the next pass.
const MOST_LOOKS: usize = 3;

/// The most files that one pass renames, as whoever may write to a space could make any number
/// of one name.
const MOST_RENAMED: usize = 1_000;

/// How long after something arrived a save of the text it replaced still counts as made by an
/// editor that had not seen it: a program may stay open for days, but a text put back a
/// month later is one that the person wants.
const LONGEST_HELD: Duration = Duration::from_hours(7 * 24);

/// Why a change waits on a replica that may not write to the space.
const READ_ONLY: &str = "this device may read the space, but not change it";

/// Why something that arrived waits for the person's agreement ([`Updated::held`]).
const HELD: &str = "it needs your agreement, as it may put a secret where others read it";

/// Why a change waits whose base nobody knows.
const UNKNOWN: &str =
	"which version it was edited from is not known, as the index of copies was lost";

impl Library {
	/// Keeps the live place of a folder in step with its space, once: records what was saved in
	/// it since the last pass, settles apart what clashes, and writes what other devices
	/// recorded, with nobody asked.
	///
	/// - Each file, link and folder is recorded by a change of its own, on top of what the copy
	///   was written from, so that what arrived meanwhile stays, and merges. What was edited
	///   here comes back where it was deleted elsewhere, and so does what was deleted here and
	///   edited elsewhere.
	/// - Where an editor held an older text than the folder, and its save puts that back
	///   wherever what arrived had changed it, the save counts as an edit of the older text.
	///   Undoing the same once more counts as meant.
	/// - Versions that clash become files of their own, as [`Library::settle_apart`] says, and
	///   of files at one path, each but the first gets a name of its own.
	/// - A copy whose changes are not recorded, whatever the reason, is never written over.
	///
	/// A replica that may not write to the space, as a viewer's, records nothing.
	///
	/// # Errors
	///
	/// Returns [`NodeError::NoPlaceHere`] if the folder has no place on this device,
	/// [`NodeError::PlaceNotLive`] if it has one by commits, [`NodeError::PlaceGone`] if its
	/// place is gone, [`NodeError::PlaceEmptied`] if every file of the folder is gone from it,
	/// as a drive that is not there leaves it, unless the person agreed, or its files are on
	/// demand and come back, and an error if the space or the index cannot be read or written.
	pub fn keep_in_step(
		&mut self,
		space: SpaceId,
		folder: EntityId,
		keeping: Keeping<'_>,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<KeptInStep, NodeError> {
		let _locked = self.lock_places()?;
		self.catch_up()?;
		self.check_not_revoked(space)?;
		let kept = self.kept_at(space, folder);
		if let Err(error @ (NodeError::PlaceGone(_) | NodeError::NotOnDemand(_))) = &kept {
			let standing = PlaceStanding::failed(error);
			self.index()?.set_standing(folder, Some(&standing))?;
		}
		let Kept {
			directory, mode, ..
		} = kept?;
		if !mode.is_live() {
			return Err(NodeError::PlaceNotLive(directory.display().to_string()));
		}
		let mut commit = Commit::new(None).leaving_secrets();
		if keeping.agreed {
			commit = commit.with_force();
		}
		let pacing = Pacing::begin(keeping.paces, keeping.limits)
			.in_place_on_demand(mode == PlaceMode::OnDemand);
		let how = Passing {
			commit: &commit,
			asked: false,
			pacing: &pacing,
			git: keeping.git,
			mode,
		};
		let passed = self.pass(space, (folder, &directory), &how, (wall_millis, rng));
		pacing.end();
		let passed = passed.map(|(kept, _)| kept);
		// Where another program has the library to itself for a while, the place stands as before.
		if !passed.as_ref().is_err_and(NodeError::in_use) {
			let standing = PlaceStanding::after(&passed);
			self.index()?.set_standing(folder, Some(&standing))?;
		}
		passed
	}

	/// How the last pass of a live place left it, whichever program made it: `None` if it had
	/// none since it is live, or is by commits.
	///
	/// # Errors
	///
	/// Returns [`NodeError::NoPlaceHere`] if the folder has no place on this device, and an
	/// error if the space or the index cannot be read.
	pub fn place_standing(
		&self,
		space: SpaceId,
		folder: EntityId,
	) -> Result<Option<PlaceStanding>, NodeError> {
		if !self.places_here(space)?.contains_key(&folder) {
			return Err(NodeError::NoPlaceHere(folder.to_string()));
		}
		self.index()?.standing(folder)
	}

	/// Commits in the live place of a folder at `root`, as [`Library::commit_place`] says:
	/// records what is not recorded yet, and names the state that this makes. The caller holds
	/// the lock of the places.
	pub(super) fn commit_live(
		&mut self,
		space: SpaceId,
		(folder, root, mode): (EntityId, &Path, PlaceMode),
		commit: &Commit<'_>,
		(wall_millis, rng): (u64, &mut impl CryptoRng),
	) -> Result<Committed, NodeError> {
		let how = Passing {
			commit,
			asked: true,
			pacing: &Pacing::begin(None, Limits::default()),
			git: None,
			mode,
		};
		let (_, mut committed) =
			self.pass(space, (folder, root), &how, (wall_millis, &mut *rng))?;
		let heads = self.space(space)?.stored.log().heads()?;
		if let Some((change, parts)) = self.last_own_commit(space, folder)?
			&& (heads.iter()).all(|head| *head == change || parts.contains(head))
		{
			return Ok(committed);
		}
		let saved = self.batch_whole(space, |library| {
			let named = (folder, commit.message, None);
			library.save_commit(space, named, (Vec::new(), None), (wall_millis, rng))
		})?;
		self.settle_commits(space);
		committed.revision = Some(saved.revision);
		self.in_line_up_to(space, folder, BTreeSet::from([saved.change]))?;
		Ok(committed)
	}

	/// One pass of a live place: what [`Library::keep_in_step`] does, with what it recorded as
	/// a commit lists it.
	fn pass(
		&mut self,
		space: SpaceId,
		(folder, root): (EntityId, &Path),
		how: &Passing<'_, '_>,
		(wall_millis, rng): (u64, &mut impl CryptoRng),
	) -> Result<(KeptInStep, Committed), NodeError> {
		let (mut kept, committed) =
			self.record_and_bring(space, (folder, root), how, (wall_millis, rng))?;
		if how.mode == PlaceMode::OnDemand {
			let index = self.index()?;
			kept.unfinished |=
				self.name_what_it_holds(space, (folder, root), &index, how.pacing)?;
		}
		Ok((kept, committed))
	}

	/// Records what was saved in a live place, and writes what arrived.
	fn record_and_bring(
		&mut self,
		space: SpaceId,
		(folder, root): (EntityId, &Path),
		how: &Passing<'_, '_>,
		(wall_millis, rng): (u64, &mut impl CryptoRng),
	) -> Result<(KeptInStep, Committed), NodeError> {
		if self.may_record(space)? {
			self.install_standard(space, &PLACE_TYPES, wall_millis, rng)?;
		}
		let mut looks = 1;
		let saves = loop {
			match self.record_saves(space, (folder, root), how, (wall_millis, &mut *rng)) {
				Err(NodeError::PlaceStale(_)) if looks < MOST_LOOKS => looks += 1,
				// The system still has the folder, so no drive is away: its files come back.
				Err(NodeError::PlaceEmptied(_))
					if how.mode == PlaceMode::OnDemand && !how.asked && looks < MOST_LOOKS =>
				{
					self.index()?.forget_copies(folder)?;
					looks += 1;
				}
				saves => break saves?,
			}
		};
		self.settle_saves(folder, &saves);
		for recorded in &saves.committed.changes {
			how.pacing.recorded(&recorded.path);
			if let Change::Moved { from } = &recorded.change {
				how.pacing.recorded(from);
			}
		}
		how.pacing.repositories_taken();
		let mut kept = KeptInStep {
			recorded: saves.committed.changes.clone(),
			repositories: saves.committed.repositories.clone(),
			saved: saves.saved,
			resting: saves.resting,
			waiting: saves.waiting,
			unfinished: saves.unfinished,
			..KeptInStep::default()
		};
		if let Some(up_to) = saves.up_to {
			self.in_line_up_to(space, folder, up_to)?;
			kept.waiting.extend(saves.skipped);
			return Ok((kept, saves.committed));
		}
		let index = self.index()?;
		let mut state = self.recalled_state(space, folder, &index, Some(how.pacing))?;
		kept.settled = self.settle_clashes(space, &state, (wall_millis, &mut *rng))?;
		if !kept.settled.is_empty() {
			state = self.folder_state_known(space, folder, &index)?;
		}
		self.rename_beside(space, &state, &mut kept, (wall_millis, rng))?;
		self.remember_state(space, folder, state, how.pacing)?;
		let at = (folder, root.to_path_buf());
		kept.updated = self.update_in(
			space,
			at,
			(how.mode, Some(how.pacing)),
			(how.commit.force, None),
		)?;
		kept.unfinished |= kept.updated.unfinished;
		let KeptInStep {
			updated, waiting, ..
		} = &mut kept;
		// What waits is told once.
		for told in [&mut updated.kept, &mut updated.skipped] {
			told.retain(|(path, _)| !waiting.iter().any(|(waits, _)| waits == path));
		}
		Ok((kept, saves.committed))
	}

	/// Whether this replica's changes to a space count, as an editor's or an admin's do.
	fn may_record(&self, space: SpaceId) -> Result<bool, NodeError> {
		Ok(matches!(
			self.own_role(space)?,
			MemberRole::Admin | MemberRole::Editor
		))
	}

	/// Says in the index that a place has taken in all that the changes `up_to` build on.
	fn in_line_up_to(
		&self,
		space: SpaceId,
		folder: EntityId,
		up_to: BTreeSet<ChangeId>,
	) -> Result<(), NodeError> {
		let index = self.index()?;
		let taken = Taken {
			up_to,
			commits: BTreeSet::new(),
		};
		if self.taken_in(space, folder, &index)? == taken {
			return Ok(());
		}
		index.take(
			folder,
			&Taking {
				taken: Some(&taken),
				..Taking::default()
			},
		)
	}

	/// Records what was saved in a live place, each file by a change of its own.
	fn record_saves(
		&mut self,
		space: SpaceId,
		(folder, root): (EntityId, &Path),
		&Passing {
			commit,
			asked,
			pacing,
			git,
			mode,
		}: &Passing<'_, '_>,
		(wall_millis, rng): (u64, &mut impl CryptoRng),
	) -> Result<Saves, NodeError> {
		let index = self.index()?;
		let purged = self.learn_purges(space, &index)?;
		let recalled = (&purged, Some(pacing));
		let state = self.state_in_line_from(space, (folder, root), &index, recalled)?;
		let read_new = !purged.is_empty();
		let looking = (&purged, read_new, Some(pacing));
		let mut compared = self.compare_due(space, (folder, root), &state, &index, looking)?;
		if mode == PlaceMode::OnDemand {
			self.check_shown(root, &compared, pacing)?;
		}
		let mut saves = Saves {
			resting: compared.resting.iter().cloned().collect(),
			skipped: std::mem::take(&mut compared.skipped),
			open: compared.saved.keys().cloned().collect(),
			..Saves::default()
		};
		self.take_compared(space, folder, &index, (&state, &compared))?;
		let mut behind = compared.is_behind() || !index.knows(folder)? || is_unsettled(&state);
		let up_to = |behind: bool| (!behind).then(|| state.read_up_to.clone());
		let edits = edits_in(&compared);
		if !self.may_record(space)? {
			saves.waiting.extend(all_waiting(&compared));
			let looked = (&mut compared, &purged);
			self.keep_waiting((space, folder, &index), edits, looked, (pacing, &mut saves));
			saves.up_to = up_to(behind);
			self.remember_state(space, folder, state, pacing)?;
			return Ok(saves);
		}
		let found = &compared.repositories;
		let described = match git {
			Some(git) => pacing.repositories(git, (root, found)),
			None => commit.described(found),
		};
		let repositories = self.repositories_to_commit(
			space,
			(folder, root, &index),
			(found, described, commit),
			(&state, &compared.layout),
			rng,
		)?;
		saves.unfinished = git.is_some() && pacing.asks_on();
		if emptied(&compared, &repositories) && !commit.force {
			return Err(NodeError::PlaceEmptied(root.to_path_buf()));
		}
		let mut to_save = self.to_save(space, &state, &mut compared, commit.force)?;
		if asked && !to_save.unsettled.is_empty() {
			return Err(NodeError::PlaceUnsettled(to_save.unsettled));
		}
		if asked && !to_save.unknown.is_empty() {
			return Err(NodeError::UnknownVersion(to_save.unknown));
		}
		self.add_made_secret(root, (&state, &compared.layout, commit), &mut to_save.files);
		let unlocked =
			self.secrets_for_commit(space, &to_save.files, (&state, commit), (wall_millis, rng))?;
		let (files, left) = with_secrets(to_save.files, (&state, commit), unlocked)?;
		saves.waits(&to_save.unsettled, "it has a conflict to settle");
		saves.waits(&to_save.unknown, UNKNOWN);
		saves.waits(&left, "it is a secret file, and the secrets are locked");
		let looked = (&mut compared, &purged);
		self.keep_waiting((space, folder, &index), edits, looked, (pacing, &mut saves));
		if files.is_empty() && to_save.folders.is_empty() && repositories.is_empty() {
			if compared.known {
				index.know(folder)?;
			}
			saves.committed.left = left;
			saves.up_to = up_to(behind);
			self.remember_state(space, folder, state, pacing)?;
			return Ok(saves);
		}
		let turn = pacing.turn();
		let mut files = self.sealing_together(space, |library| {
			let how = (&purged, Some(turn));
			library.seal_copies(space, files, how, (wall_millis, &mut *rng))
		})?;
		saves.unfinished |= turn.is_over();
		behind |= self.doubt_saves(space, &mut files)?;
		let place = Committing {
			folder,
			commit,
			state: &state,
			layout: &compared.layout,
			purged: &purged,
			read_at: compared.read_at,
			behind,
			live: true,
		};
		let taking = Takes {
			files,
			folders: to_save.folders,
			repositories,
		};
		let mut written =
			self.save_taken(space, &place, (taking, None), &index, (wall_millis, rng))?;
		saves.up_to = written.up_to.take().filter(|_| !behind);
		saves.committed = self.take_written(space, &place, written, &index)?;
		if compared.known {
			index.know(folder)?;
		}
		saves.committed.left = left;
		Ok(saves)
	}

	/// Keeps as saves what a pass of a live place does not record: of the `edits` it found,
	/// those that wait, and what is due to be kept between two versions.
	fn keep_waiting(
		&self,
		at: (SpaceId, EntityId, &Index),
		mut edits: Vec<FoundEdit>,
		looked: (&mut Compared, &Purged),
		(pacing, saves): (&Pacing<'_>, &mut Saves),
	) {
		let waiting: BTreeSet<&String> = saves.waiting.iter().map(|(path, _)| path).collect();
		edits.retain(|edit| waiting.contains(&edit.path));
		let kept = self.keep_in_pass(at, edits, looked, pacing);
		saves.saved = kept.saves.into_keys().collect();
		saves.unfinished |= !kept.left.is_empty();
	}

	/// Notes that a live place needs none of the saves kept of its files any longer but of those
	/// that wait, or are still being saved: every other holds what a version does.
	fn settle_saves(&self, folder: EntityId, saves: &Saves) {
		if saves.open.is_empty() || saves.unfinished {
			return;
		}
		let not_recorded = (saves.waiting.iter().chain(&saves.skipped)).map(|(path, _)| path);
		let left: BTreeSet<&str> = (saves.resting.iter())
			.chain(not_recorded)
			.map(String::as_str)
			.collect();
		if (saves.open.iter()).any(|path| !left.contains(path.as_str())) {
			self.all_recorded_but(folder, &left);
		}
	}

	/// Checks that an app still shows a folder on demand, once a pass looked at it. One that
	/// stops has the system take the files that are away, and none of that is a deletion of the
	/// person's.
	fn check_shown(
		&self,
		root: &Path,
		compared: &Compared,
		pacing: &Pacing<'_>,
	) -> Result<(), NodeError> {
		let deletes = (compared.pending.iter()).any(|each| each.change == Change::Deleted);
		// Where a pacing waits, no deletion is due while files go.
		let looks_twice = pacing.is_at_once() && deletes;
		if (looks_twice && on_demand::loses_files(root, &compared.left_out, &self.apart()))
			|| !on_demand::is_possible_in(root)
		{
			return Err(NodeError::NotOnDemand(root.to_path_buf()));
		}
		Ok(())
	}

	/// What a live place records of what changed in it, and what waits. A deletion of what
	/// changed elsewhere is no part of it, as that is written again; a file made where another
	/// device made one is a file of its own; and an edit of what the folder no longer holds is
	/// one of the same file, wherever that is now.
	fn to_save(
		&self,
		space: SpaceId,
		state: &FolderState,
		compared: &mut Compared,
		force: bool,
	) -> Result<ToSave, NodeError> {
		let mut to_save = ToSave::default();
		for mut pending in std::mem::take(&mut compared.pending) {
			if pending.unsettled {
				to_save.unsettled.push(pending.path);
				continue;
			}
			if pending.change == Change::Unknown && !force {
				to_save.unknown.push(pending.path);
				continue;
			}
			if pending.stale && pending.change == Change::Deleted {
				continue;
			}
			if let Some(entity) = pending.entity {
				let is_other = pending.stale && pending.change == Change::New;
				if is_other || !self.takes_change(space, state, entity, &mut pending)? {
					pending = Pending {
						held: pending.held,
						in_space: pending.in_space,
						found: pending.found,
						hash: pending.hash,
						stale: true,
						..Pending::new(pending.path, Change::New)
					};
					pending.secret = secrecy(&pending, state, &compared.rules);
				}
			}
			to_save.files.push(pending);
		}
		to_save.folders = std::mem::take(&mut compared.folders_pending);
		(to_save.folders).retain(|folder| !(folder.stale && folder.change == Change::Deleted));
		Ok(to_save)
	}

	/// Whether a change found in a live place is recorded of `entity`, the file or link that
	/// the copy was of: not where that changed elsewhere, and is of another kind than what is
	/// there now, or went to another space. Notes in the change if the folder no longer holds
	/// it.
	fn takes_change(
		&self,
		space: SpaceId,
		state: &FolderState,
		entity: EntityId,
		pending: &mut Pending,
	) -> Result<bool, NodeError> {
		if !pending.stale {
			return Ok(true);
		}
		let types = self.space(space)?.stored.log().state().types(entity)?;
		let is_link =
			(pending.found.as_ref()).is_some_and(|found| matches!(found.kind, FoundKind::Link(_)));
		if types.is_empty()
			|| types.contains(&SYMBOLIC_LINK) != is_link
			|| self.moved_into(space, entity)?.is_some()
		{
			return Ok(false);
		}
		if !state.by_entity.contains_key(&entity) {
			pending.gone = true;
			pending.secret = types.contains(&SECRET_FILE);
		}
		Ok(true)
	}

	/// Finds the saves among `files` of editors that still held an older version than the
	/// copy's last, which something arrived over since, and has each build on the version that
	/// it was made from, so that the two merge. Returns whether there were any. One that was
	/// saved again since it was sealed is taken out, for the next pass.
	fn doubt_saves(&self, space: SpaceId, files: &mut Vec<ToRecord>) -> Result<bool, NodeError> {
		let now = nanos(SystemTime::now()).unwrap_or(0);
		let longest = i64::try_from(LONGEST_HELD.as_nanos()).unwrap_or(i64::MAX);
		let live = self.space(space)?.stored.log().state();
		let mut any = false;
		let mut changed = BTreeSet::new();
		for (pending, sealed) in &mut *files {
			let (Some(entity), Some(found), Some(sealed)) =
				(pending.entity, &pending.found, sealed)
			else {
				continue;
			};
			let mut before = (pending.arrivals.replaced.iter())
				.filter(|(at, _)| now.saturating_sub(*at) <= longest)
				.peekable();
			if pending.change != Change::Edited || before.peek().is_none() {
				continue;
			}
			let holds = Version::File {
				content: sealed.hash,
				executable: false,
			};
			let Some(saved) = piece_found(found, &holds)
				.ok()
				.filter(|saved| saved.version == holds)
			else {
				changed.insert(pending.path.clone());
				continue;
			};
			let mut history = self.branches(space, live, (entity, pending.secret));
			let mut text_at = |heads| -> Result<Option<Piece>, NodeError> {
				let versions = Self::versions_among(live, entity, heads)?;
				if versions.is_empty() {
					return Ok(None);
				}
				let shown = history.shown(&versions, Side::Base)?;
				Ok(shown.map(|shown| shown.piece))
			};
			let Some(arrived) = text_at(&pending.heads)? else {
				continue;
			};
			// The oldest first, as a text that puts one back puts back those since too.
			for (_, heads) in before {
				if let Some(was) = text_at(heads)?
					&& puts_back(&was, &arrived, &saved)
				{
					pending.heads.clone_from(heads);
					pending.doubted = true;
					any = true;
					break;
				}
			}
		}
		files.retain(|(pending, _)| !changed.contains(&pending.path));
		Ok(any)
	}

	/// Renames, in the space, every file and link of a folder whose path another has, a folder
	/// or one that was recorded before it, so that each has a path of its own on every device;
	/// files that are one to the person get one name. On a replica that may write no change
	/// unasked, they wait.
	fn rename_beside(
		&mut self,
		space: SpaceId,
		state: &FolderState,
		kept: &mut KeptInStep,
		(wall_millis, rng): (u64, &mut impl CryptoRng),
	) -> Result<(), NodeError> {
		let beside = beside(state);
		if beside.is_empty() {
			return Ok(());
		}
		if !self.may_write_notes(space)? {
			(kept.waiting).extend(beside.into_iter().map(|(path, _)| {
				let why = "another file or a folder has its path";
				(path.to_owned(), why.to_owned())
			}));
			return Ok(());
		}
		let mut taken: BTreeSet<String> = (state.by_path.keys())
			.chain(state.folders.keys())
			.chain(state.sealed.keys())
			.chain(state.repositories.values().map(|recorded| &recorded.path))
			.map(|path| as_compared(path))
			.collect();
		let mut named = Vec::new();
		for (path, files) in beside {
			let (folder, name) = split(path);
			let name = free_name(name, |name| {
				!taken.contains(&as_compared(&joined(folder, name)))
			});
			let to = joined(folder, &name);
			taken.insert(as_compared(&to));
			kept.renamed.push((path.to_owned(), to));
			named.extend(files.into_iter().map(|file| (file, name.clone())));
		}
		self.batch_whole(space, |library| {
			for (file, name) in named {
				let state = library.space(space)?.stored.log().state();
				let name = Value::Name(Name::new(&name));
				let operation = replacing(state, file, fields::NAME, name, rng)?;
				library.commit(space, vec![operation], wall_millis, rng)?;
			}
			Ok(())
		})
	}
}

/// The files and links whose path another has, those alike together, by that path.
fn beside(state: &FolderState) -> Vec<(&str, Vec<EntityId>)> {
	let mut found = Vec::new();
	for (path, there) in &state.rivals {
		let mut apart: Vec<Vec<EntityId>> = Vec::new();
		for &file in there.iter().take(MOST_RENAMED) {
			// Of one whose content a purge took away, nothing is left to show.
			if state.own.get(&file).is_none_or(Option::is_none) {
				continue;
			}
			match (apart.iter_mut()).find(|alike| state.alike(alike[0], file)) {
				Some(alike) => alike.push(file),
				None => apart.push(vec![file]),
			}
		}
		found.extend(
			apart
				.into_iter()
				.skip(1)
				.map(|files| (path.as_str(), files)),
		);
	}
	for (path, there) in &state.hidden {
		found.extend(there.iter().map(|&file| (path.as_str(), vec![file])));
	}
	found.truncate(MOST_RENAMED);
	found
}

/// Whether something in a folder is to settle: versions that clash, or files at one path.
fn is_unsettled(state: &FolderState) -> bool {
	(state.branched.values()).any(|branched| branched.clash) || !beside(state).is_empty()
}

/// Every change found in a place, waiting, as this replica may not record any.
fn all_waiting(compared: &Compared) -> Vec<(String, String)> {
	let files: Vec<PlaceChange> = (compared.pending.iter())
		.map(|pending| PlaceChange {
			path: pending.path.clone(),
			change: pending.change.clone(),
		})
		.collect();
	let folders = folder_changes(&compared.folders_pending, &files);
	let mut paths: Vec<String> = (files.into_iter().chain(folders))
		.map(|change| change.path)
		.collect();
	paths.sort();
	paths.dedup();
	(paths.into_iter())
		.map(|path| (path, READ_ONLY.to_owned()))
		.collect()
}

/// A path as systems that take names for one another compare them.
fn as_compared(path: &str) -> String {
	path.nfc().collect::<String>().to_lowercase()
}

/// Whether what an editor saved is an edit of `was`, though the file held `arrived`: whether
/// it has the text of `was` wherever `arrived` had changed it.
fn puts_back(was: &Piece, arrived: &Piece, saved: &Piece) -> bool {
	// Both sides' changes to `was` are then apart, and to go back from `arrived` to `was`
	// takes nothing that the save did not do.
	let apart = merge(Some(was), saved, arrived);
	let back = merge(Some(arrived), saved, was);
	match (apart, back) {
		(Merge::Clean(_), Merge::Clean(back)) => {
			back.version == saved.version && was.version != arrived.version
		}
		_ => false,
	}
}
