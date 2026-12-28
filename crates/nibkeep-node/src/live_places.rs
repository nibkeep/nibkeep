//! Looking after the places of a replica, which the holder of the sync role does beside syncing
//! ([technical design: live places]): it hears that something changed in the folder of a live
//! one, or came into the space, and makes a pass of that place ([`Library::keep_in_step`]), and
//! another once what is still being saved is due. In a place by commits, a pass only keeps
//! what programs saved ([`Library::keep_saves`]).
//!
//! [technical design: live places]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#154-live-places

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use nibkeep_base::{EntityId, SpaceId};
use nibkeep_crypto::rand_core::CryptoRng;
use nibkeep_log::ChangeId;

use crate::watch::Watch;
use crate::{GitReader, Keeping, KeptInStep, Library, NodeError, Paces, PlaceMode};

/// How long a pass spends on recording at most, and as long on writing, so that commands wait no
/// longer for it, and the next can sync what it recorded.
const SHARE: Duration = Duration::from_secs(10);

/// How long one spends on keeping saves in a place by commits, where a person gives commands.
const SHARE_BY_COMMITS: Duration = Duration::from_secs(2);

/// How long a place rests after a pass at least: several changes at once take one.
const LEAST_REST: Duration = Duration::from_secs(1);

/// A pass that finds nothing to do still looks at every file of the place. The place rests for
/// this many times as long, so that programs that write into a large one all the time keep one
/// processor busy for a tenth of the time at most.
const REST_TIMES: u32 = 9;
const MOST_REST: Duration = Duration::from_mins(1);

/// How long until every file of a place is looked at, though nothing told of a change: where the
/// system tells, and where it does not.
const LOOK_HEARING: Duration = Duration::from_mins(10);
const LOOK_DEAF: Duration = Duration::from_secs(30);

/// How long after a pass failed the next is made, unless something changes, as when the drive of
/// a place is away.
const AFTER_FAILURE: Duration = Duration::from_mins(1);

/// How long after the last pass of a place what its folder holds is kept for the next one:
/// reading it anew takes a second for some 20,000 files, and keeping it, memory.
const REMEMBERS: Duration = Duration::from_mins(2);

/// What the program that runs the passes gives them: the wall clock, whether it ends, and what
/// reads Git, if it has that.
pub(crate) type Running<'a> = (
	&'a dyn Fn() -> u64,
	&'a dyn Fn() -> bool,
	Option<&'a GitReader>,
);

/// A pass of a live place, for the program that runs it to show.
#[derive(Debug)]
pub struct LivePass {
	/// The place's space.
	pub space: SpaceId,
	/// Its folder in the space; the space itself, if it holds all of it.
	pub folder: EntityId,
	/// Where it is on this device.
	pub directory: PathBuf,
	/// What the pass did, or why it failed.
	pub passed: Result<KeptInStep, NodeError>,
}

/// The places of a replica, and how each is.
#[derive(Default)]
pub(crate) struct WatchedPlaces(BTreeMap<(SpaceId, EntityId), WatchedPlace>);

struct WatchedPlace {
	directory: PathBuf,
	/// How it keeps in step: of one by commits, saves are only kept.
	mode: PlaceMode,
	/// Hears of changes in it, where the system tells of them.
	watch: Option<Watch>,
	/// When to try to listen again, after the system refused, as where a folder holds more
	/// folders than it watches.
	listens_at: Instant,
	/// How its files are being saved.
	paces: Paces,
	/// Whether something changed in it, or came for it, since the last pass began.
	stirred: bool,
	/// Of a place by commits, when a pass last may have found something new saved in it, if one
	/// did since that was last asked.
	saved: Option<Instant>,
	/// The last changes that the space held as the last pass began.
	heads: Option<BTreeSet<ChangeId>>,
	/// Whether the last pass left something that content still to come may settle.
	lacks: bool,
	/// When to look at it though nothing stirred it: when something that is being saved is due,
	/// or else when every file is to be looked at.
	look_at: Instant,
	/// When every file is to be looked at, not only what their folders list of them.
	look_at_all: Instant,
	/// Until when it rests, though something did.
	rests_until: Instant,
	/// When its paces forget what the folder holds.
	forgets_at: Instant,
	/// Whether a pass for what is due goes before the rest ends.
	hurries: bool,
	/// How long the last pass took that found nothing to do, of those that glance if it hears.
	quiet_pass: Duration,
	/// Why the last pass failed, if it did, which is told once.
	failed: Option<String>,
}

impl WatchedPlace {
	fn new((directory, mode): (PathBuf, PlaceMode), now: Instant) -> Self {
		Self {
			directory,
			mode,
			watch: None,
			listens_at: now,
			paces: Paces::new(),
			stirred: true,
			saved: None,
			heads: None,
			lacks: false,
			look_at: now,
			look_at_all: now,
			rests_until: now,
			forgets_at: now,
			hurries: true,
			quiet_pass: Duration::ZERO,
			failed: None,
		}
	}

	fn is_due(&self, now: Instant) -> bool {
		let rested = now >= self.rests_until;
		(rested && self.stirred) || ((rested || self.hurries) && now >= self.look_at)
	}

	/// Hears what the system tells of its folder since it was asked last.
	fn hear(&mut self) {
		let Some(watch) = &mut self.watch else {
			return;
		};
		let Ok(changed) = watch.changed() else {
			// It is looked at, and listened to anew.
			self.watch = None;
			self.stirred = true;
			return;
		};
		self.stirred |= changed;
	}

	/// Makes a pass that began at `began`, once the library was opened in `opened_in`, and
	/// returns what it did if that is to be told.
	fn pass(
		&mut self,
		(library, space, folder): (&mut Library, SpaceId, EntityId),
		(began, opened_in): (Instant, Duration),
		(now, stop, git): Running<'_>,
		rng: &mut impl CryptoRng,
	) -> Option<Result<KeptInStep, NodeError>> {
		// Before the pass looks at anything, so that nothing changes unseen.
		if self.watch.is_none() && began >= self.listens_at {
			self.watch = Watch::new(&self.directory).ok();
			self.listens_at = began + LOOK_HEARING;
		}
		self.hear();
		let glances = self.watch.is_some() && began < self.look_at_all;
		let hurried = began < self.rests_until;
		// What stirred it may be kept already, by a command that looked at it before.
		if self.stirred && !self.mode.is_live() {
			self.saved = Some(began);
		}
		self.stirred = false;
		// What the pass records makes others, which bring another pass, for what came meanwhile.
		self.heads = library.heads_of(space).ok();
		self.paces
			.set_open(self.watch.as_ref().and_then(Watch::open));
		let is_live = self.mode.is_live();
		let share = if is_live { SHARE } else { SHARE_BY_COMMITS };
		let mut keeping = Keeping::new()
			.paced(&mut self.paces, began)
			.for_at_most(share, stop);
		if let Some(git) = git {
			keeping = keeping.reading_git(git);
		}
		if glances {
			keeping = keeping.glancing();
		} else {
			let every = if self.watch.is_some() {
				LOOK_HEARING
			} else {
				LOOK_DEAF
			};
			self.look_at_all = began + every;
		}
		let passed = if is_live {
			library.keep_in_step(space, folder, keeping, now(), rng)
		} else {
			library.keep_saves(space, folder, keeping)
		};
		let took = opened_in + began.elapsed();
		self.passed(passed, took, (glances, hurried))
			.filter(|_| is_live)
	}

	/// Notes how a pass went that `took` a while, which `glances` or not, and `hurried` before the
	/// rest ended or not, and returns it if it did something to tell of.
	fn passed(
		&mut self,
		passed: Result<KeptInStep, NodeError>,
		took: Duration,
		(glances, hurried): (bool, bool),
	) -> Option<Result<KeptInStep, NodeError>> {
		let now = Instant::now();
		self.look_at = self.look_at_all.max(now);
		self.forgets_at = now + REMEMBERS;
		let kept = match passed {
			Ok(kept) => kept,
			Err(error) => {
				self.look_at = now + AFTER_FAILURE;
				self.look_at_all = self.look_at;
				let rest = took * REST_TIMES;
				self.rests_until = now + rest.clamp(LEAST_REST, MOST_REST);
				self.hurries = false;
				// Another program has the library to itself for a while.
				if error.in_use() {
					return None;
				}
				// The folder may be another by the next pass, as on a drive that was away.
				self.watch = None;
				self.listens_at = now;
				let why = error.to_string();
				let is_new = self.failed.as_ref() != Some(&why);
				self.failed = Some(why);
				return is_new.then_some(Err(error));
			}
		};
		self.failed = None;
		let updated = &kept.updated;
		self.lacks = !(updated.skipped.is_empty() && updated.waiting.is_empty());
		self.stirred |= kept.unfinished;
		let next = self.paces.next_look();
		self.look_at = next.map_or(self.look_at, |next| next.min(self.look_at));
		let did = did_something(&kept);
		// Of a pass such as the next will be, which glances where the system tells of changes.
		let is_quiet = !did && kept.saved.is_empty() && !kept.unfinished;
		if !kept.saved.is_empty() && !self.mode.is_live() {
			self.saved = Some(now);
		}
		if is_quiet && (glances || self.watch.is_none()) {
			self.quiet_pass = took;
		}
		// A pass that hurried for nothing, as the file was saved again, is the last to hurry until
		// one records something, or nothing is being saved.
		self.hurries = did || next.is_none() || (self.hurries && !hurried);
		let rest = if kept.unfinished {
			LEAST_REST
		} else {
			(self.quiet_pass * REST_TIMES).clamp(LEAST_REST, MOST_REST)
		};
		self.rests_until = now + rest;
		did.then_some(Ok(kept))
	}
}

/// Whether a pass changed something in the space or in the folder.
fn did_something(kept: &KeptInStep) -> bool {
	let updated = &kept.updated;
	!(kept.recorded.is_empty()
		&& kept.repositories.is_empty()
		&& kept.settled.is_empty()
		&& kept.renamed.is_empty()
		&& updated.written.is_empty()
		&& updated.moved.is_empty()
		&& updated.linked.is_empty()
		&& updated.deleted.is_empty()
		&& updated.merged.is_empty())
}

impl WatchedPlaces {
	/// Takes in which places the replica has now, and which spaces something came into since the
	/// last pass of a live one there. A space that cannot be read keeps those it had.
	pub(crate) fn take_in(&mut self, library: &Library) {
		let now = Instant::now();
		for space in library.spaces() {
			let (Ok(places), Ok(heads)) = (library.places(space), library.heads_of(space)) else {
				continue;
			};
			(self.0).retain(|(of, folder), place| {
				*of != space
					|| places.get(folder).is_some_and(|(directory, mode)| {
						(directory, mode) == (&place.directory, &place.mode)
					})
			});
			for (folder, there) in places {
				let place = (self.0.entry((space, folder)))
					.or_insert_with(|| WatchedPlace::new(there, now));
				// What came changes nothing in a place by commits before a pull.
				place.stirred |= place.mode.is_live() && place.heads.as_ref() != Some(&heads);
			}
		}
		let spaces = library.spaces();
		self.0.retain(|(space, _), _| spaces.contains(space));
	}

	/// Notes that content may have come, which some places wait for.
	pub(crate) fn content_came(&mut self) {
		for place in self.0.values_mut() {
			place.stirred |= place.lacks;
		}
	}

	/// Whether something new may have been saved in a place by commits since this was last asked.
	fn saves_came(&mut self) -> bool {
		let mut came = false;
		for place in self.0.values_mut() {
			came |= place.saved.take().is_some();
		}
		came
	}

	/// Whether a pass of a place is due.
	pub(crate) fn are_due(&mut self) -> bool {
		let now = Instant::now();
		let mut due = false;
		for place in self.0.values_mut() {
			place.hear();
			due |= place.is_due(now);
			if now >= place.forgets_at {
				place.paces.forget_state();
			}
		}
		due
	}

	/// Makes a pass of each place that is due, on a library that took a while to open, until
	/// `stop` says so, and returns those that did something, or failed for a new reason.
	pub(crate) fn pass(
		&mut self,
		(library, opened_in): (&mut Library, Duration),
		(now, stop, git): Running<'_>,
		rng: &mut impl CryptoRng,
	) -> Vec<LivePass> {
		let mut to_tell = Vec::new();
		for (&(space, folder), place) in &mut self.0 {
			let began = Instant::now();
			if stop() {
				break;
			}
			if !place.is_due(began) {
				continue;
			}
			let at = (&mut *library, space, folder);
			if let Some(passed) = place.pass(at, (began, opened_in), (now, stop, git), rng) {
				to_tell.push(LivePass {
					space,
					folder,
					directory: place.directory.clone(),
					passed,
				});
			}
		}
		to_tell
	}
}

/// When the holder of the sync role makes passes of the places, in runs on a thread of its
/// own, one at a time.
pub(crate) struct PassesDue {
	/// The places, but while a run has them.
	places: Option<WatchedPlaces>,
	/// Whether changes came into the replica since the places were listed, and whether a sync
	/// ended, which may have brought content that they wait for.
	changed: bool,
	synced: bool,
	/// Until when none runs, after one that could not.
	waits_until: Instant,
}

impl PassesDue {
	pub(crate) fn new() -> Self {
		Self {
			places: Some(WatchedPlaces::default()),
			changed: true,
			synced: false,
			waits_until: Instant::now(),
		}
	}

	/// Whether a run has the places.
	pub(crate) const fn is_running(&self) -> bool {
		self.places.is_none()
	}

	/// Notes that changes came into the replica.
	pub(crate) const fn came(&mut self) {
		self.changed = true;
	}

	/// Notes that a sync ended, whose content tells nothing to the library kept open.
	pub(crate) const fn synced(&mut self) {
		self.changed = true;
		self.synced = true;
	}

	/// The places for a run, if a pass of one is due. `library` says which there are.
	pub(crate) fn begins(&mut self, library: &Library) -> Option<WatchedPlaces> {
		if Instant::now() < self.waits_until {
			return None;
		}
		let places = self.places.as_mut()?;
		if std::mem::take(&mut self.changed) {
			places.take_in(library);
		}
		if std::mem::take(&mut self.synced) {
			places.content_came();
		}
		if places.are_due() {
			self.places.take()
		} else {
			None
		}
	}

	/// Takes the places back from a run, which waits for `wait` to be tried again if it could
	/// not be made. Returns whether something new may have been saved in a place by commits.
	pub(crate) fn ended(&mut self, mut places: WatchedPlaces, ran: bool, wait: Duration) -> bool {
		let saved = places.saves_came();
		self.places = Some(places);
		// What came meanwhile may be newer than what the passes saw.
		self.changed = true;
		if !ran {
			self.waits_until = Instant::now() + wait;
		}
		saved
	}
}
