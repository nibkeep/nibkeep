//! When a live place records a file that programs save: soon after a first save, at growing
//! gaps while saves go on, and once more after they stop, so that a file saved every few
//! seconds for an hour leaves some ten versions, which stay for good ([technical design: live
//! places]).
//!
//! [technical design: live places]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#154-live-places

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

use super::walk::Found;

/// How long a file rests before its first save is recorded, so that a program that saves in
/// several steps, or by putting another file in its place, is done.
const FIRST_REST: Duration = Duration::from_secs(2);

/// How long after the last save the saving counts as over, and what it left is recorded.
const LAST_REST: Duration = Duration::from_secs(30);

/// The gaps between the versions of a file while saves go on. The last one stays.
const GAPS: [Duration; 6] = [
	Duration::from_secs(30),
	Duration::from_mins(1),
	Duration::from_mins(2),
	Duration::from_mins(4),
	Duration::from_mins(8),
	Duration::from_mins(10),
];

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
#[derive(Clone, Debug, Default)]
pub struct Paces {
	/// The files and folders with changes not recorded yet, or recorded just now, by path.
	files: BTreeMap<String, Pace>,
}

impl Paces {
	/// With nothing seen yet.
	#[must_use]
	pub fn new() -> Self {
		Self::default()
	}

	/// When something that rests is due to be recorded, if no program saves it again, or is
	/// to be looked at again: `None` if nothing is left to record.
	#[must_use]
	pub fn next_look(&self) -> Option<Instant> {
		(self.files.values())
			.filter(|pace| pace.unrecorded)
			.map(Pace::next_look)
			.min()
	}
}

/// What the file system says of a file, by which a save is told from the one before: its
/// length, and when it was modified; `None` of one that is gone.
type Facts = Option<(u64, Option<i64>)>;

/// How one file is being saved.
#[derive(Clone, Debug)]
struct Pace {
	facts: Facts,
	/// Since when it is as `facts` say.
	since: Instant,
	/// When the first change was seen that is not recorded.
	begun: Instant,
	/// Since when no program has kept it from being recorded, while it was not.
	free: Instant,
	/// When it was recorded last since the saving began, and how often.
	recorded: Option<(Instant, usize)>,
	unrecorded: bool,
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
			since: now,
			begun: now,
			free: now,
			recorded: None,
			unrecorded: true,
			open: None,
			tried: None,
			seen: true,
		}
	}

	/// Takes in how the file is at `now`, with a change that is not recorded, and returns
	/// whether it was saved since the last look.
	fn look(&mut self, facts: Facts, now: Instant) -> bool {
		self.seen = true;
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
		}
		is_saved
	}

	/// The least rest before the file is recorded at all.
	fn least_rest(&self) -> Duration {
		let is_large = self.facts.is_some_and(|(length, _)| length > LARGE);
		if is_large && !TELLS_WRITERS {
			LARGE_REST
		} else {
			FIRST_REST
		}
	}

	/// When the file is due, if it stays as it is, and no program has it open for writing.
	fn due_at(&self) -> Instant {
		let rested = self.since + self.least_rest();
		match self.recorded {
			// One that never rests is due all the same.
			None => rested.min(self.free + 2 * GAPS[0]),
			Some((last, times)) => {
				let gap = GAPS[times.clamp(1, GAPS.len()) - 1];
				let stopped = self.since + LAST_REST.max(self.least_rest());
				let never_rests = self.free.max(last) + 2 * gap;
				(last + gap).max(rested).min(stopped).min(never_rests)
			}
		}
	}

	/// When a file that a program has open for writing is due all the same.
	fn due_open_at(&self) -> Instant {
		self.recorded.map_or(self.begun, |(last, _)| last) + OPEN_GAP
	}

	/// When to look at the file again, though nothing says that it changed.
	fn next_look(&self) -> Instant {
		if let Some(looked) = self.open {
			// Where nothing tells that it was closed, as long after as a part of the time it
			// has been open.
			let wait = (looked - self.begun) / 8;
			let wait = wait.clamp(FIRST_REST, GAPS[GAPS.len() - 1]);
			return (looked + wait).min(self.due_open_at().max(looked));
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

/// The paces of a place's files during one pass.
#[derive(Debug)]
pub(super) struct Pacing<'a> {
	paces: RefCell<&'a mut Paces>,
	now: Instant,
}

impl<'a> Pacing<'a> {
	/// Begins a pass at `now`.
	pub(super) fn begin(paces: &'a mut Paces, now: Instant) -> Self {
		for pace in paces.files.values_mut() {
			pace.seen = false;
		}
		Self {
			paces: RefCell::new(paces),
			now,
		}
	}

	/// Whether the change of a file is due to be recorded: `found` is what is there now,
	/// if it is not gone.
	pub(super) fn is_due(&self, path: &str, found: Option<&Found>) -> bool {
		let facts = found.map(|found| (found.size, found.modified));
		let mut paces = self.paces.borrow_mut();
		let pace =
			(paces.files.entry(path.to_owned())).or_insert_with(|| Pace::new(facts, self.now));
		let is_saved = pace.look(facts, self.now);
		let is_due = self.now >= pace.due_at();
		if is_due || (is_saved && pace.open.is_some()) {
			let is_open = found.is_some_and(|found| is_open_for_writing(&found.on_disk));
			if !is_open && pace.open.is_some() {
				pace.free = self.now;
			}
			pace.open = is_open.then_some(self.now);
		}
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
		true
	}

	/// Whether the change of a folder is due: that it `is_there` now, or gone.
	pub(super) fn is_folder_due(&self, path: &str, is_there: bool) -> bool {
		let facts = is_there.then_some((0, None));
		let mut paces = self.paces.borrow_mut();
		let pace =
			(paces.files.entry(format!("{path}/"))).or_insert_with(|| Pace::new(facts, self.now));
		pace.look(facts, self.now);
		let is_due = self.now >= pace.due_at();
		// Nothing keeps a folder's change from being recorded.
		pace.unrecorded &= !is_due;
		is_due
	}

	/// Notes that the change at a path was recorded, whose path ends in `/` if it is a folder.
	pub(super) fn recorded(&self, path: &str) {
		let mut paces = self.paces.borrow_mut();
		if let Some(pace) = paces.files.get_mut(path) {
			let times = pace.recorded.map_or(0, |(_, times)| times);
			pace.recorded = Some((self.now, times.saturating_add(1)));
			pace.unrecorded = false;
			pace.tried = None;
		}
	}

	/// Ends the pass: forgets the files whose saving is over, and those that have no change
	/// left, as one put back as it was.
	pub(super) fn end(self) {
		let now = self.now;
		self.paces.into_inner().files.retain(|_, pace| {
			if pace.unrecorded && pace.seen {
				return true;
			}
			pace.unrecorded = false;
			pace.recorded.is_some() && now < pace.since + LAST_REST
		});
	}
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
			let pacing = Pacing::begin(&mut paces, start + Duration::from_secs(second));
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
			let pacing = Pacing::begin(&mut paces, now);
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
		let rests = if TELLS_WRITERS { 2 } else { 60 };
		let pace = Pace::new(Some((LARGE + 1, None)), start);
		assert_eq!(pace.due_at(), start + Duration::from_secs(rests));
		let pace = Pace::new(Some((LARGE, None)), start);
		assert_eq!(pace.due_at(), start + Duration::from_secs(2));
	}

	#[test]
	fn a_change_that_was_undone_is_forgotten() {
		let mut paces = Paces::new();
		let now = Instant::now();
		let pacing = Pacing::begin(&mut paces, now);
		assert!(!pacing.is_due("gone.txt", None));
		assert!(!pacing.is_folder_due("gone", false));
		pacing.end();
		assert_eq!(paces.next_look(), Some(now + FIRST_REST));
		Pacing::begin(&mut paces, now + Duration::from_secs(1)).end();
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
