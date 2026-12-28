//! When a live place records a file that programs save: soon after a first save, at growing
//! gaps while saves go on, and once more after they stop, so that a file saved every few
//! seconds for an hour leaves some ten versions, which stay for good ([technical design: live
//! places]).
//!
//! [technical design: live places]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#154-live-places

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use nibkeep_base::{EntityId, SpaceId};
use nibkeep_log::ChangeId;

use super::own::OwnPlaces;
use super::repositories::{GitReader, GitRepository};
use super::state::FolderState;
use super::walk::{Found, nanos};

/// How long a file rests before its first save is recorded, so that a program that saves in
/// several steps, or by putting another file in its place, is done.
const FIRST_REST: Duration = Duration::from_secs(2);

/// How long after the last save the saving counts as over, and what it left is recorded.
const LAST_REST: Duration = Duration::from_secs(30);

/// How long a place on demand goes without another file gone before those that are gone count
/// as deleted. When an app stops showing the folder, Windows takes the files that are away one
/// by one, some thousands in a second, and says only at the end that no app shows it.
const GONE_REST: Duration = Duration::from_secs(10);

/// The gaps between the versions of a file while saves go on. The last one stays.
const GAPS: [Duration; 6] = [
	Duration::from_secs(30),
	Duration::from_mins(1),
	Duration::from_mins(2),
	Duration::from_mins(4),
	Duration::from_mins(8),
	Duration::from_mins(10),
];

/// The largest file whose every save is kept. One of a larger file is kept at the gaps of
/// versions, as it may take gigabytes.
const LARGEST_SAVE: u64 = 16 << 20;

/// How often a file is recorded that a program keeps open for writing.
const OPEN_GAP: Duration = Duration::from_hours(24);

/// Where the system does not tell whether a program has a file open for writing, one longer
/// than this rests for as long as [`LARGE_REST`], as programs pause while they write one.
const LARGE: u64 = 100_000_000;
const LARGE_REST: Duration = Duration::from_mins(1);

/// Whether the system tells that a program has a file open for writing.
const TELLS_WRITERS: bool = cfg!(windows);

/// How the files of a live place are being saved, which tells when each is due to be recorded:
/// whoever keeps the place in step holds it from one pass to the next. It knows only what it
/// saw, so with a new one the first save of each file is due once the file has rested.
#[derive(Debug, Default)]
pub struct Paces {
	/// The files and folders with changes not recorded yet, or recorded just now, by path.
	files: BTreeMap<String, Pace>,
	/// The files that programs have open for writing, by path, where whoever keeps the place in
	/// step was told so.
	open: Option<BTreeSet<String>>,
	/// What the folder held at the last pass, with what that was read from.
	state: Option<(Basis, FolderState)>,
	/// The Git repositories in it.
	repositories: SeenRepositories,
	/// In a place on demand, the files that were gone at the last look, by path, and since when
	/// no more of them are.
	gone: Option<(BTreeSet<String>, Instant)>,
	/// Whether saves are only kept, as in a place by commits.
	only_keeps: bool,
}

/// What tells that Git may say something else of a repository than before: how its `HEAD`, its
/// settings and the log of its `HEAD` are, of which one changes with the branch checked out,
/// with the remotes and what a branch follows, and with each commit.
type GitMark = [Facts; 3];

/// The Git repositories of a place, as its passes saw them.
#[derive(Debug, Default)]
struct SeenRepositories {
	/// By path, as at the last look; `None` before the first.
	marks: Option<BTreeMap<String, GitMark>>,
	/// Since when they are so, if that changed after the first look.
	since: Option<Instant>,
	/// What Git said of each, with the mark that it had then.
	said: BTreeMap<String, (GitMark, Option<GitRepository>)>,
	/// Whether what Git said of them as they are was recorded.
	taken: bool,
	/// Whether the last pass did not get to ask about each.
	asks_on: bool,
}

/// What tells whether a folder's state is still as it was read: the changes that the library
/// holds, told by the last ones of every space, as what moved to another is shown there.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Basis {
	pub(super) folder: EntityId,
	pub(super) heads: BTreeMap<SpaceId, BTreeSet<ChangeId>>,
	/// Whether the space's secrets were unlocked.
	pub(super) unlocked: bool,
	/// Which folders have places of their own on this device.
	pub(super) own_places: OwnPlaces,
}

impl Paces {
	/// With nothing seen yet.
	#[must_use]
	pub fn new() -> Self {
		Self::default()
	}

	/// When something that rests is due to be recorded, or kept as a save, if no program saves
	/// it again, or is to be looked at again: `None` if nothing is left to record or to keep.
	#[must_use]
	pub fn next_look(&self) -> Option<Instant> {
		let seen = &self.repositories;
		let rested = (seen.since.filter(|_| !seen.taken)).map(|since| since + FIRST_REST);
		let to_keep = self.files.values().filter_map(Pace::next_look_to_keep);
		(self.files.values())
			.filter(|pace| pace.unrecorded && !self.only_keeps)
			.map(Pace::next_look)
			.chain(to_keep)
			.chain(rested)
			.min()
	}

	/// Takes in which files programs have open for writing, by path in the place, as the system
	/// told; `None` if it did not tell, when each file is asked about where that can be done.
	pub fn set_open(&mut self, open: Option<BTreeSet<String>>) {
		self.open = open;
	}

	/// Forgets what the folder held at the last pass, which takes memory. The next pass reads it
	/// anew.
	pub(crate) fn forget_state(&mut self) {
		self.state = None;
	}
}

/// What the file system says of a file, by which a save is told from the one before: its
/// length, and when it was modified; `None` of one that is gone.
type Facts = Option<(u64, Option<i64>)>;

/// How one file is being saved.
#[derive(Clone, Debug)]
struct Pace {
	facts: Facts,
	/// The least rest before it is recorded at all.
	least_rest: Duration,
	/// Since when it is as `facts` say.
	since: Instant,
	/// When the first change was seen that is not recorded.
	begun: Instant,
	/// Since when no program has kept it from being recorded, while it was not.
	free: Instant,
	/// When it was recorded last since the saving began, and how often.
	recorded: Option<(Instant, usize)>,
	unrecorded: bool,
	/// When a save of it was kept last, and how often.
	kept: Option<(Instant, usize)>,
	/// Since when it has a save that is neither kept nor recorded, and that no program holds
	/// back, if it has one.
	unkept: Option<Instant>,
	/// Whether a program had it open for writing at the last look, and when that was.
	open: Option<Instant>,
	/// When it was due last, and how often since it was recorded, for one that cannot be.
	tried: Option<(Instant, u32)>,
	/// Whether the pass going on saw it changed.
	seen: bool,
}

impl Pace {
	fn new(facts: Facts, now: Instant) -> Self {
		Self {
			facts,
			least_rest: FIRST_REST,
			since: now,
			begun: now,
			free: now,
			recorded: None,
			unrecorded: true,
			kept: None,
			unkept: Some(now),
			open: None,
			tried: None,
			seen: true,
		}
	}

	/// Takes in how the file is at `now`, with a change that is not recorded, and returns
	/// whether it was saved since the last look. `tells` says whether the system tells that a
	/// program has it open for writing.
	fn look(&mut self, facts: Facts, tells: bool, now: Instant) -> bool {
		self.seen = true;
		let is_large = facts.is_some_and(|(length, _)| length > LARGE);
		self.least_rest = if is_large && !tells {
			LARGE_REST
		} else {
			FIRST_REST
		};
		if !self.unrecorded {
			self.unrecorded = true;
			self.begun = now;
			self.free = now;
		}
		let is_saved = self.facts != facts;
		if is_saved {
			self.facts = facts;
			self.since = now;
			self.tried = None;
			self.unkept.get_or_insert(now);
		}
		// Of one that is gone there is nothing to keep.
		self.unkept = self.unkept.filter(|_| facts.is_some());
		is_saved
	}

	/// Looks whether a program has the file open for writing, as `is_open` tells, where it `is_due`
	/// or was open and saved again.
	fn look_if_open(
		&mut self,
		(is_due, is_saved): (bool, bool),
		is_open: impl FnOnce() -> bool,
		now: Instant,
	) {
		if !(is_due || (is_saved && self.open.is_some())) {
			return;
		}
		let is_open = is_open();
		if !is_open && self.open.is_some() {
			self.free = now;
			self.unkept = self.unkept.map(|_| now);
		}
		self.open = is_open.then_some(now);
	}

	/// Has a file that is gone from a place on demand rest since no more files are.
	fn wait_with_others(&mut self, since: Instant) {
		self.least_rest = GONE_REST;
		self.since = self.since.max(since);
		self.free = self.free.max(since);
	}

	/// When the file is due, if it stays as it is, and no program has it open for writing.
	fn due_at(&self) -> Instant {
		self.due_after(self.recorded, self.free)
	}

	/// When it is due after it was taken at `last`, if it was, so many times, and has been free
	/// to be taken since `free`.
	fn due_after(&self, last: Option<(Instant, usize)>, free: Instant) -> Instant {
		let rested = self.since + self.least_rest;
		match last {
			// One that never rests is due all the same.
			None => rested.min(free + 2 * GAPS[0]),
			Some((last, times)) => {
				let gap = GAPS[times.clamp(1, GAPS.len()) - 1];
				let stopped = self.since + LAST_REST.max(self.least_rest);
				let never_rests = free.max(last) + 2 * gap;
				(last + gap).max(rested).min(stopped).min(never_rests)
			}
		}
	}

	/// When its save is due to be kept, if there is one that is not: once the file rests, and
	/// that of a large one at the gaps of its versions.
	fn due_to_keep_at(&self) -> Option<Instant> {
		let is_large = self.facts.is_some_and(|(length, _)| length > LARGEST_SAVE);
		let last = self.kept.max(self.recorded).filter(|_| is_large);
		Some(self.due_after(last, self.unkept?))
	}

	/// When a file that a program has open for writing is due all the same.
	fn due_open_at(&self) -> Instant {
		self.recorded.map_or(self.begun, |(last, _)| last) + OPEN_GAP
	}

	/// When to look again at a file that a program has open for writing. Where nothing tells
	/// that it was closed, that is as long after the last look as a part of the time it has been
	/// open.
	fn next_look_if_open(&self) -> Option<Instant> {
		let looked = self.open?;
		let wait = (looked - self.begun) / 8;
		let wait = wait.clamp(FIRST_REST, GAPS[GAPS.len() - 1]);
		Some((looked + wait).min(self.due_open_at().max(looked)))
	}

	/// When to look at the file again to keep a save of it, if there is one to keep.
	fn next_look_to_keep(&self) -> Option<Instant> {
		let due = self.due_to_keep_at()?;
		Some(self.next_look_if_open().unwrap_or(due))
	}

	/// When to look at the file again, though nothing says that it changed.
	fn next_look(&self) -> Instant {
		if let Some(next) = self.next_look_if_open() {
			return next;
		}
		match self.tried {
			// One that could not be recorded is tried again after a longer while each time.
			Some((tried, times)) => {
				let times = usize::try_from(times).unwrap_or(usize::MAX);
				tried + GAPS[times.clamp(1, GAPS.len()) - 1]
			}
			None => self.due_at(),
		}
	}
}

/// How long a pass may take over each of its long parts, and what stops it.
#[derive(Clone, Copy, Default)]
pub(super) struct Limits<'a> {
	/// How long it records what was saved, and how long it writes what arrived, at most, but for
	/// the first file.
	pub(super) share: Option<Duration>,
	/// Whether the program that runs it ends.
	pub(super) stop: Option<&'a dyn Fn() -> bool>,
	/// Whether it takes what the folders list of the files, rather than look at each.
	pub(super) glances: bool,
}

impl<'a> Limits<'a> {
	/// Of a command, which spends `share` on something.
	pub(super) fn of_command(share: Duration) -> Self {
		Self {
			share: Some(share),
			..Self::default()
		}
	}

	/// Begins a part of the pass.
	pub(super) fn turn(self) -> Turn<'a> {
		Turn {
			ends: self.share.map(|share| Instant::now() + share),
			stop: self.stop,
		}
	}
}

/// A part of a pass under way.
#[derive(Clone, Copy, Default)]
pub(crate) struct Turn<'a> {
	ends: Option<Instant>,
	stop: Option<&'a dyn Fn() -> bool>,
}

impl Turn<'_> {
	/// Whether the program that runs the pass ends, so that not even a file is read to its end.
	pub(crate) fn is_stopped(&self) -> bool {
		self.stop.is_some_and(|stop| stop())
	}

	/// Whether the rest is left for the next pass.
	pub(super) fn is_over(&self) -> bool {
		self.ends.is_some_and(|ends| Instant::now() >= ends) || self.is_stopped()
	}
}

/// How one pass of a live place goes about the programs that save its files.
pub(super) struct Pacing<'a> {
	/// The paces of the files, unless all that was saved is recorded at once.
	paces: Option<RefCell<&'a mut Paces>>,
	now: Instant,
	limits: Limits<'a>,
	/// Whether the place is one on demand.
	on_demand: bool,
	/// Whether saves are only kept, and nothing is recorded.
	only_keeps: bool,
}

impl<'a> Pacing<'a> {
	/// Begins a pass within `limits`, with the paces of the files and what time it is, unless
	/// all that was saved is recorded at once.
	pub(super) fn begin(paces: Option<(&'a mut Paces, Instant)>, limits: Limits<'a>) -> Self {
		let now = (paces.as_ref()).map_or_else(Instant::now, |(_, now)| *now);
		let paces = paces.map(|(paces, _)| {
			for pace in paces.files.values_mut() {
				pace.seen = false;
			}
			RefCell::new(paces)
		});
		Self {
			paces,
			now,
			limits,
			on_demand: false,
			only_keeps: false,
		}
	}

	/// The same, in a place by commits, where saves are only kept.
	pub(super) fn only_keeping(mut self) -> Self {
		self.only_keeps = true;
		if let Some(paces) = &mut self.paces {
			paces.get_mut().only_keeps = true;
		}
		self
	}

	/// Whether saves are only kept, and nothing is recorded.
	pub(super) const fn only_keeps(&self) -> bool {
		self.only_keeps
	}

	/// The same, in a place on demand if `on_demand` says so.
	pub(super) const fn in_place_on_demand(mut self, on_demand: bool) -> Self {
		self.on_demand = on_demand;
		self
	}

	/// Whether the place is one on demand.
	pub(super) const fn is_on_demand(&self) -> bool {
		self.on_demand
	}

	/// Whether it takes what the folders list of the files, rather than look at each.
	pub(super) const fn glances(&self) -> bool {
		self.limits.glances
	}

	/// Takes what the folder held when it was read last, by this pass or by the one before, if
	/// it was read from what is there now, `basis`.
	pub(super) fn recall(&self, basis: &Basis) -> Option<FolderState> {
		let (read_from, state) = self.paces.as_ref()?.borrow_mut().state.take()?;
		(read_from == *basis).then_some(state)
	}

	/// Keeps what the folder holds, read from `basis`. The merges of branches, and what is
	/// sealed, depend on the place's copy too, so those are read anew.
	pub(super) fn remember(&self, basis: Basis, state: FolderState) {
		if let Some(paces) = &self.paces
			&& state.branched.is_empty()
			&& state.sealed.is_empty()
		{
			paces.borrow_mut().state = Some((basis, state));
		}
	}

	/// Begins one of the long parts of the pass.
	pub(super) fn turn(&self) -> Turn<'a> {
		self.limits.turn()
	}

	/// Takes in which files of a place on demand are gone, by path, and moved nowhere in it,
	/// before it is asked whether their deletions are due.
	pub(super) fn set_gone(&self, gone: BTreeSet<String>) {
		if let Some(paces) = &self.paces {
			let mut paces = paces.borrow_mut();
			let since = match &paces.gone {
				Some((before, since)) if gone.is_subset(before) => *since,
				_ => self.now,
			};
			paces.gone = Some((gone, since));
		}
	}

	/// Whether all that was saved is recorded at once.
	pub(super) const fn is_at_once(&self) -> bool {
		self.paces.is_none()
	}

	/// Whether the change of a file is due to be recorded: `found` is what is there now,
	/// if it is not gone.
	pub(super) fn is_due(&self, path: &str, found: Option<&Found>) -> bool {
		let Some(paces) = &self.paces else {
			return true;
		};
		let facts = found.map(|found| (found.size, found.modified));
		let mut paces = paces.borrow_mut();
		let Paces {
			files, open, gone, ..
		} = &mut **paces;
		let pace = (files.entry(path.to_owned())).or_insert_with(|| Pace::new(facts, self.now));
		let is_saved = pace.look(facts, TELLS_WRITERS || open.is_some(), self.now);
		if let Some((gone, since)) = gone
			&& gone.contains(path)
		{
			pace.wait_with_others(*since);
		}
		let is_due = self.now >= pace.due_at();
		let is_open = || found.is_some_and(|found| is_open(path, found, open.as_ref()));
		pace.look_if_open((is_due, is_saved), is_open, self.now);
		// One that was just closed rests first.
		let is_due = is_due && self.now >= pace.due_at();
		if !is_due || (pace.open.is_some() && self.now < pace.due_open_at()) {
			return false;
		}
		// Asked for again in one pass, it is tried once.
		if pace.tried.is_none_or(|(tried, _)| tried != self.now) {
			let times = pace.tried.map_or(0, |(_, times)| times);
			pace.tried = Some((self.now, times.saturating_add(1)));
		}
		// A version holds it, or else the pass keeps what it could not record.
		pace.unkept = None;
		true
	}

	/// Whether the save of a file, `found` at a path, is due to be kept on this device: it is
	/// neither recorded nor kept, the file rests, and no program has it open for writing.
	pub(super) fn is_due_to_keep(&self, path: &str, found: &Found) -> bool {
		let Some(paces) = &self.paces else {
			return true;
		};
		let facts = Some((found.size, found.modified));
		let mut paces = paces.borrow_mut();
		let Paces { files, open, .. } = &mut **paces;
		let pace = (files.entry(path.to_owned())).or_insert_with(|| Pace::new(facts, self.now));
		let is_saved = pace.look(facts, TELLS_WRITERS || open.is_some(), self.now);
		let is_due = |pace: &Pace| (pace.due_to_keep_at()).is_some_and(|due| self.now >= due);
		let is_open = || is_open(path, found, open.as_ref());
		pace.look_if_open((is_due(pace), is_saved), is_open, self.now);
		is_due(pace) && (pace.open.is_none() || self.now >= pace.due_open_at())
	}

	/// Notes that the save at a path is kept, or cannot be until the file is saved again.
	pub(super) fn kept(&self, path: &str) {
		self.with_pace(path, |pace| {
			if pace.unkept.take().is_some() {
				let times = pace.kept.map_or(0, |(_, times)| times);
				pace.kept = Some((self.now, times.saturating_add(1)));
			}
		});
	}

	/// Whether a file has a save that is still to be kept, as far as this pass saw.
	pub(super) fn is_to_keep(&self, path: &str) -> bool {
		(self.paces.as_ref()).is_some_and(|paces| {
			(paces.borrow().files.get(path)).is_some_and(|pace| pace.unkept.is_some())
		})
	}

	/// Notes that a program saved the file at a path as its save was being kept, so that it
	/// rests first.
	pub(super) fn rests_again(&self, path: &str) {
		self.with_pace(path, |pace| {
			pace.since = self.now;
			pace.unkept = Some(self.now);
		});
	}

	fn with_pace(&self, path: &str, does: impl FnOnce(&mut Pace)) {
		if let Some(paces) = &self.paces
			&& let Some(pace) = paces.borrow_mut().files.get_mut(path)
		{
			does(pace);
		}
	}

	/// Whether the change of a folder is due: that it `is_there` now, or gone.
	pub(super) fn is_folder_due(&self, path: &str, is_there: bool) -> bool {
		let Some(paces) = &self.paces else {
			return true;
		};
		let facts = is_there.then_some((0, None));
		let mut paces = paces.borrow_mut();
		let pace =
			(paces.files.entry(format!("{path}/"))).or_insert_with(|| Pace::new(facts, self.now));
		pace.look(facts, true, self.now);
		// A folder has no saves.
		pace.unkept = None;
		let is_due = self.now >= pace.due_at();
		// Nothing keeps a folder's change from being recorded.
		pace.unrecorded &= !is_due;
		is_due
	}

	/// What Git says of the repositories `found` in the place at `root`, if something was done
	/// in one since that was recorded last, or one came or went, and they rest since: `git` is
	/// asked about those alone that it may say something new of, or about all where all that was
	/// saved is recorded at once. `None` where nothing is to be recorded yet.
	pub(super) fn repositories(
		&self,
		git: &GitReader,
		(root, found): (&Path, &[String]),
	) -> Option<Vec<GitRepository>> {
		let Some(paces) = &self.paces else {
			return Some(
				(found.iter())
					.filter_map(|path| git.read(root, path))
					.collect(),
			);
		};
		let mut paces = paces.borrow_mut();
		let seen = &mut paces.repositories;
		let marks: BTreeMap<String, GitMark> = (found.iter())
			.map(|path| (path.clone(), git_mark(&root.join(path))))
			.collect();
		if seen.marks.as_ref() != Some(&marks) {
			// Those there at the first look are taken for at rest.
			seen.since = seen.marks.is_some().then_some(self.now);
			seen.said.retain(|path, _| marks.contains_key(path));
			seen.marks = Some(marks);
			seen.taken = false;
		}
		seen.asks_on = false;
		let rests = (seen.since).is_some_and(|since| self.now < since + FIRST_REST);
		if seen.taken || rests {
			return None;
		}
		let turn = self.turn();
		for (path, mark) in seen.marks.iter().flatten() {
			if (seen.said.get(path)).is_some_and(|(before, _)| before == mark) {
				continue;
			}
			if turn.is_over() {
				seen.asks_on = true;
				return None;
			}
			let said = git.read(root, path);
			seen.said.insert(path.clone(), (*mark, said));
		}
		Some(
			(seen.said.values())
				.filter_map(|(_, said)| said.clone())
				.collect(),
		)
	}

	/// Whether the pass did not get to ask Git about each repository, so that another goes on.
	pub(super) fn asks_on(&self) -> bool {
		(self.paces.as_ref()).is_some_and(|paces| paces.borrow().repositories.asks_on)
	}

	/// Notes that what Git said of the repositories was recorded, if they rest.
	pub(super) fn repositories_taken(&self) {
		let Some(paces) = &self.paces else {
			return;
		};
		let seen = &mut paces.borrow_mut().repositories;
		let rests = (seen.since).is_some_and(|since| self.now < since + FIRST_REST);
		seen.taken |= seen.marks.is_some() && !rests && !seen.asks_on;
	}

	/// Notes that the change at a path was recorded, whose path ends in `/` if it is a folder.
	pub(super) fn recorded(&self, path: &str) {
		self.with_pace(path, |pace| {
			let times = pace.recorded.map_or(0, |(_, times)| times);
			pace.recorded = Some((self.now, times.saturating_add(1)));
			pace.unrecorded = false;
			pace.unkept = None;
			pace.tried = None;
		});
	}

	/// Ends the pass: forgets the files whose saving is over, and those that have no change
	/// left, as one put back as it was.
	pub(super) fn end(self) {
		let now = self.now;
		let Some(paces) = self.paces else {
			return;
		};
		paces.into_inner().files.retain(|_, pace| {
			if pace.unrecorded && pace.seen {
				return true;
			}
			pace.unrecorded = false;
			pace.unkept = None;
			pace.recorded.max(pace.kept).is_some() && now < pace.since + LAST_REST
		});
	}
}

/// How the files of the repository in `folder` are that tell of what was done in it.
fn git_mark(folder: &Path) -> GitMark {
	["HEAD", "config", "logs/HEAD"].map(|name| {
		let metadata = fs::symlink_metadata(folder.join(".git").join(name)).ok()?;
		Some((metadata.len(), metadata.modified().ok().and_then(nanos)))
	})
}

/// Whether a program has the file `found` at a path open for writing: one of those that are
/// `open`, where the system told of them.
fn is_open(path: &str, found: &Found, open: Option<&BTreeSet<String>>) -> bool {
	open.map_or_else(
		|| is_open_for_writing(&found.on_disk),
		|open| open.contains(path),
	)
}

/// Whether a program has a file open for writing, where the system tells.
fn is_open_for_writing(path: &Path) -> bool {
	#[cfg(windows)]
	{
		nibkeep_drives::is_open_for_writing(path).unwrap_or(false)
	}
	#[cfg(not(windows))]
	{
		let _ = path;
		false
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn paced(paces: &mut Paces, now: Instant) -> Pacing<'_> {
		Pacing::begin(Some((paces, now)), Limits::default())
	}

	#[test]
	fn files_gone_from_a_place_on_demand_wait_until_no_more_are() {
		let start = Instant::now();
		let mut paces = Paces::new();
		let mut due = Vec::new();
		// One goes each second for three minutes, and then no more.
		for second in 0..200 {
			let pacing = paced(&mut paces, start + Duration::from_secs(second));
			let gone: BTreeSet<String> = (0..=second.min(180)).map(|n| n.to_string()).collect();
			pacing.set_gone(gone.clone());
			let now: Vec<bool> = gone.iter().map(|path| pacing.is_due(path, None)).collect();
			pacing.end();
			if now.contains(&true) {
				assert!(!now.contains(&false), "all are due together");
				due.push(second);
			} else {
				let next = paces.next_look().expect("they wait");
				assert_eq!(
					next,
					start + Duration::from_secs(second.min(180)) + GONE_REST
				);
			}
		}
		assert_eq!(due.first(), Some(&190));
	}

	/// When, in seconds from the start, a file is recorded that is saved at these seconds, by
	/// a program that closes it each time.
	fn recorded_at(saves: &[u64]) -> Vec<u64> {
		let start = Instant::now();
		let mut paces = Paces::new();
		let mut recorded = Vec::new();
		let end = saves.last().copied().unwrap_or(0) + 3_600;
		let mut last_save = None;
		let mut clean = true;
		for second in 0..end {
			if saves.contains(&second) {
				last_save = Some(second);
				clean = false;
			}
			let pacing = paced(&mut paces, start + Duration::from_secs(second));
			let found = Found {
				size: 1,
				modified: last_save.and_then(|second| i64::try_from(second).ok()),
				..Found::nowhere()
			};
			if !clean && pacing.is_due("notes.md", Some(&found)) {
				pacing.recorded("notes.md");
				recorded.push(second);
				clean = true;
			}
			pacing.end();
		}
		assert_eq!(paces.next_look(), None);
		assert!(paces.files.is_empty(), "nothing is kept once it is over");
		recorded
	}

	#[test]
	fn a_first_save_is_recorded_at_once_and_the_last_after_the_saving_stops() {
		assert_eq!(recorded_at(&[10]), [12]);
		// Saves by hand, each some minutes after the one before.
		assert_eq!(recorded_at(&[10, 200, 500]), [12, 202, 502]);
		// The second comes 28 seconds after the first was recorded, at the end of the gap.
		assert_eq!(recorded_at(&[10, 20]), [12, 42]);
		// And where the gap is longer, 30 seconds after the last save.
		assert_eq!(recorded_at(&[10, 20, 45, 60]), [12, 42, 90]);
	}

	/// When, in seconds from the start, a save is kept of a file of this length that is saved
	/// every ten seconds for ten minutes, where nothing is recorded.
	fn kept_at(size: u64) -> Vec<u64> {
		let start = Instant::now();
		let mut paces = Paces::new();
		let mut kept = Vec::new();
		let mut kept_as = None;
		for second in 0..700 {
			let pacing = paced(&mut paces, start + Duration::from_secs(second)).only_keeping();
			let found = Found {
				size,
				modified: i64::try_from(second.min(600) / 10).ok(),
				..Found::nowhere()
			};
			if kept_as == Some(found.modified) {
				pacing.kept("film.mp4");
			} else if pacing.is_due_to_keep("film.mp4", &found) {
				pacing.kept("film.mp4");
				kept.push(second);
				kept_as = Some(found.modified);
			}
			pacing.end();
		}
		assert_eq!(paces.next_look(), None);
		kept
	}

	#[test]
	fn every_save_is_kept_but_of_a_large_file_only_some() {
		let every: Vec<u64> = (0..=60).map(|save| save * 10 + 2).collect();
		assert_eq!(kept_at(LARGEST_SAVE), every);
		assert_eq!(kept_at(LARGEST_SAVE + 1), [2, 32, 92, 212, 452, 630]);
	}

	#[test]
	fn an_hour_of_steady_saves_leaves_some_ten_versions() {
		let every_five: Vec<u64> = (0..720).map(|save| save * 5).collect();
		let recorded = recorded_at(&every_five);
		assert_eq!(recorded[..3], [2, 32, 92]);
		assert_eq!(recorded.last(), Some(&(719 * 5 + 30)));
		assert!((9..=11).contains(&recorded.len()), "{recorded:?}");
		// One saved each second, which never rests, too.
		let every_one: Vec<u64> = (0..3_600).collect();
		let recorded = recorded_at(&every_one);
		assert_eq!(recorded[0], 60);
		assert!((6..=11).contains(&recorded.len()), "{recorded:?}");
	}

	#[test]
	fn what_cannot_be_recorded_is_tried_less_and_less_often() {
		let start = Instant::now();
		let mut paces = Paces::new();
		let mut now = start;
		let mut waits = Vec::new();
		for _ in 0..9 {
			let pacing = paced(&mut paces, now);
			pacing.is_due("secret.env", None);
			pacing.end();
			let next = paces.next_look().expect("still to record");
			waits.push((next - now).as_secs());
			now = next;
		}
		assert_eq!(waits, [2, 30, 60, 120, 240, 480, 600, 600, 600]);
	}

	#[test]
	fn a_large_file_rests_for_a_minute_where_nothing_tells_that_it_is_written() {
		let start = Instant::now();
		let due_after = |length: u64, tells: bool| {
			let facts = Some((length, None));
			let mut pace = Pace::new(facts, start);
			pace.look(facts, tells, start);
			(pace.due_at() - start).as_secs()
		};
		assert_eq!(due_after(LARGE + 1, false), 60);
		assert_eq!(due_after(LARGE + 1, true), 2);
		assert_eq!(due_after(LARGE, false), 2);
	}

	#[test]
	fn a_change_that_was_undone_is_forgotten() {
		let mut paces = Paces::new();
		let now = Instant::now();
		let pacing = paced(&mut paces, now);
		assert!(!pacing.is_due("gone.txt", None));
		assert!(!pacing.is_folder_due("gone", false));
		pacing.end();
		assert_eq!(paces.next_look(), Some(now + FIRST_REST));
		paced(&mut paces, now + Duration::from_secs(1)).end();
		assert_eq!(paces.next_look(), None);
	}

	#[test]
	fn a_file_that_a_program_keeps_open_is_recorded_once_a_day() {
		let start = Instant::now();
		let mut pace = Pace::new(Some((1, None)), start);
		pace.open = Some(start + Duration::from_secs(10));
		assert_eq!(pace.next_look(), start + Duration::from_secs(12));
		pace.open = Some(start + Duration::from_hours(20));
		assert_eq!(
			pace.next_look(),
			start + Duration::from_hours(20) + Duration::from_mins(10)
		);
		assert_eq!(pace.due_open_at(), start + OPEN_GAP);
	}
}
