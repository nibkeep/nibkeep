//! Saves that are kept with nobody asked, by the program that looks after the places of a
//! device ([technical design: kept saves]): each of a place by commits, and in a live place
//! those between two versions.
//!
//! [technical design: kept saves]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#1510-kept-saves

use std::fs;
#[cfg(windows)]
use std::io::Write as _;
use std::time::{Duration, Instant};

use nibkeep_node::{Change, Commit, Keeping, KeptInStep, NodeError, Paces, PlaceChange, PlaceMode};
use nibkeep_testkit::assert_empty;

use crate::common::{FILES_HAVE_NUMBERS, now};
use crate::place_saves::{Place, expected};
use crate::place_saves_secret::{SECRETS, all_held, with_secret};

/// A place, with the passes that a program makes of it.
struct Kept {
	place: Place,
	paces: Paces,
	start: Instant,
}

impl Kept {
	fn new(name: &str) -> Self {
		Self::of(Place::new(name))
	}

	fn of(place: Place) -> Self {
		Self {
			place,
			paces: Paces::new(),
			start: Instant::now(),
		}
	}

	/// A pass some seconds after the start, of a place by commits.
	fn pass(&mut self, second: u64) -> KeptInStep {
		let personal = self.place.library.personal_space();
		let now = self.start + Duration::from_secs(second);
		let keeping = Keeping::new().paced(&mut self.paces, now);
		(self.place.library)
			.keep_saves(personal, self.place.folder, keeping)
			.expect("keeps saves")
	}

	/// A pass of a live place.
	fn live_pass(&mut self, second: u64) -> KeptInStep {
		let place = &mut self.place;
		let personal = place.library.personal_space();
		let moment = self.start + Duration::from_secs(second);
		let keeping = Keeping::new().paced(&mut self.paces, moment);
		place
			.library
			.keep_in_step(personal, place.folder, keeping, now(), &mut place.rng)
			.expect("keeps in step")
	}

	fn make_live(&mut self) {
		let place = &mut self.place;
		let personal = place.library.personal_space();
		place
			.library
			.set_place_mode(
				personal,
				place.folder,
				PlaceMode::Live,
				now(),
				&mut place.rng,
			)
			.expect("sets the mode");
	}

	/// How long after the start the next look is due, in seconds.
	fn next_look(&self) -> Option<u64> {
		(self.paces.next_look()).map(|next| (next - self.start).as_secs())
	}
}

fn changes(changes: &[(&str, Change)]) -> Vec<PlaceChange> {
	(changes.iter())
		.map(|(path, change)| PlaceChange {
			path: (*path).to_owned(),
			change: change.clone(),
		})
		.collect()
}

#[test]
fn each_save_is_kept_once_its_file_rests_and_nothing_is_recorded() {
	let mut kept = Kept::new("saves unasked");
	assert_eq!(kept.pass(0), KeptInStep::default());
	assert_eq!(kept.next_look(), None);
	kept.place.write("a.md", "a, first\n");
	kept.place.write("new.md", "new\n");
	let pass = kept.pass(10);
	assert_eq!(pass.resting, ["a.md", "new.md"]);
	assert_empty!(pass.saved);
	assert_eq!(kept.next_look(), Some(12));
	let pass = kept.pass(12);
	assert_eq!(pass.saved, ["a.md", "new.md"]);
	assert_empty!(pass.resting);
	// Each save after that too, however soon it comes.
	kept.place.write("a.md", "a, second\n");
	assert_empty!(kept.pass(13).saved);
	assert_eq!(kept.pass(15).saved, ["a.md"]);
	assert_eq!(kept.next_look(), None);
	assert_eq!(kept.pass(16), KeptInStep::default());
	let saves = [
		("a.md", "a, second\n", false),
		("new.md", "new\n", false),
		("a.md", "a, first\n", false),
	];
	assert_eq!(kept.place.saves(), expected(&saves));
	// Another program that begins anew finds them kept, and reads nothing.
	kept.paces = Paces::new();
	assert_eq!(kept.pass(20), KeptInStep::default());
	assert_eq!(kept.next_look(), None);
	let status = kept.place.status();
	assert_eq!(status.read, 0);
	let edited = [("a.md", Change::Edited), ("new.md", Change::New)];
	assert_eq!(status.changes, changes(&edited));
}

#[test]
fn what_holds_nothing_new_is_not_kept() {
	let mut kept = Kept::new("saves unasked, of nothing new");
	kept.pass(0);
	// Saved with nothing changed, and what programs write for a while.
	kept.place.write("a.md", "a.md\n");
	kept.place.write(".b.md.swp", "an editor's own\n");
	kept.place.write("film.mp4.part", "the first half\n");
	kept.pass(10);
	assert_empty!(kept.pass(12).saved);
	assert_eq!(kept.next_look(), None);
	assert_eq!(kept.pass(13), KeptInStep::default());
	assert_eq!(kept.place.saves(), []);
	// A file renamed holds what it held; what is saved into it then is of the same file, where
	// the file system tells.
	let of_c = kept.place.root.join("c.md");
	fs::rename(&of_c, kept.place.root.join("d.md")).expect("renames");
	kept.pass(20);
	assert_empty!(kept.pass(22).saved);
	kept.place.write("d.md", "c, renamed and edited\n");
	kept.pass(30);
	assert_eq!(kept.pass(32).saved, ["d.md"]);
	let personal = kept.place.library.personal_space();
	let save = &(kept.place.library)
		.saves()
		.expect("the person's")
		.in_folder(personal, kept.place.folder)
		.expect("lists")[0];
	assert_eq!(save.entity.is_some(), FILES_HAVE_NUMBERS);
	assert_eq!(save.from.len(), usize::from(FILES_HAVE_NUMBERS));
}

#[test]
fn a_file_saved_all_the_time_is_kept_each_minute() {
	let mut kept = Kept::new("saves unasked, all the time");
	kept.pass(0);
	let mut at = Vec::new();
	for second in 1..=150 {
		kept.place.write("a.md", &format!("a, at {second}\n"));
		if !kept.pass(second).saved.is_empty() {
			at.push(second);
		}
	}
	assert_eq!(at, [61, 122]);
	assert_empty!(kept.pass(151).saved);
	assert_eq!(kept.pass(152).saved, ["a.md"]);
}

/// Only Windows tells so of a file, without having listened from the start.
#[cfg(windows)]
#[test]
fn a_file_that_a_program_writes_is_kept_once_it_is_closed() {
	let mut kept = Kept::new("saves unasked, open");
	kept.pass(0);
	let mut log = fs::File::create(kept.place.root.join("log.txt")).expect("creates");
	log.write_all(b"one\n").expect("writes");
	kept.pass(10);
	assert_empty!(kept.pass(12).saved);
	assert!(kept.next_look() > Some(12));
	assert_empty!(kept.pass(80).saved);
	log.write_all(b"two\n").expect("writes");
	drop(log);
	kept.pass(90);
	assert_eq!(kept.pass(92).saved, ["log.txt"]);
	let whole = [("log.txt", "one\ntwo\n", false)];
	assert_eq!(kept.place.saves(), expected(&whole));
}

#[test]
fn a_live_place_keeps_the_saves_between_two_versions() {
	let mut kept = Kept::new("saves between versions");
	kept.make_live();
	kept.live_pass(0);
	let mut recorded = Vec::new();
	let mut saved = Vec::new();
	for (second, text) in [
		(10, Some("first\n")),
		(12, None),
		(20, Some("second\n")),
		(22, None),
		(25, Some("third\n")),
		(27, None),
		(28, None),
		(42, None),
	] {
		if let Some(text) = text {
			kept.place.write("a.md", text);
		}
		let pass = kept.live_pass(second);
		recorded.extend((!pass.recorded.is_empty()).then_some(second));
		saved.extend((!pass.saved.is_empty()).then_some(second));
	}
	assert_eq!((recorded, saved), (vec![12, 42], vec![22, 27]));
	assert_eq!(kept.next_look(), None);
	// The version that came holds the third, and the second is past.
	assert_eq!(kept.place.saves(), expected(&[("a.md", "second\n", true)]));
}

#[test]
fn the_edits_of_a_secret_file_are_kept_while_the_secrets_are_locked() {
	for live in [false, true] {
		let name = format!("saves unasked of a secret, live {live}");
		let mut kept = Kept::of(with_secret(&name, "TOKEN=one\n"));
		if live {
			kept.make_live();
		}
		let pass = if live { Kept::live_pass } else { Kept::pass };
		pass(&mut kept, 0);
		kept.place.library.lock_secrets();
		for (second, content) in [(100, "TOKEN=two\n"), (200, "TOKEN=three\n")] {
			kept.place.write(".env", content);
			let mut saved = Vec::new();
			for later in 0..5 {
				let pass = pass(&mut kept, second + later);
				assert_empty!(pass.recorded);
				saved.extend(pass.saved);
			}
			assert_eq!(saved, [".env"], "live: {live}");
		}
		assert!((kept.place.library).unlock_secrets(&SECRETS).is_ok());
		assert_eq!(all_held(&kept.place), ["TOKEN=three\n", "TOKEN=two\n"]);
		if live {
			// Once they are unlocked, a version holds the last one.
			let recorded = (300..305).flat_map(|second| pass(&mut kept, second).recorded);
			assert_eq!(recorded.count(), 1);
			assert_eq!(all_held(&kept.place), ["TOKEN=two\n"]);
		}
	}
}

#[test]
fn an_edit_that_was_undone_in_a_live_place_is_past() {
	let mut kept = Kept::new("saves of what was undone");
	kept.make_live();
	kept.live_pass(0);
	kept.place.write("a.md", "first\n");
	kept.live_pass(10);
	assert_eq!(kept.live_pass(12).recorded.len(), 1);
	kept.place.write("a.md", "second\n");
	kept.live_pass(20);
	assert_eq!(kept.live_pass(22).saved, ["a.md"]);
	kept.place.write("a.md", "first\n");
	for second in [23, 25, 42, 60] {
		kept.live_pass(second);
	}
	assert_eq!(kept.next_look(), None);
	assert_eq!(kept.place.saves(), expected(&[("a.md", "second\n", true)]));
}

#[test]
fn a_new_copy_of_what_was_purged_is_not_kept() {
	let mut kept = Kept::new("saves unasked, purged");
	kept.place.write("a.md", "a plan to forget\n");
	kept.place.commit(&Commit::new(Some("Plan")));
	kept.place.write("a.md", "a\n");
	kept.place.commit(&Commit::new(Some("Forget it")));
	kept.pass(0);
	kept.place.purge_version(b"a plan to forget\n");
	kept.place.write("copy.md", "a plan to forget\n");
	kept.place.write("other.md", "another plan\n");
	kept.pass(10);
	assert_eq!(kept.pass(12).saved, ["other.md"]);
	assert_eq!(kept.next_look(), None);
}

#[test]
fn a_live_place_is_kept_in_step_instead() {
	let mut kept = Kept::new("saves unasked, live");
	kept.make_live();
	let personal = kept.place.library.personal_space();
	let folder = kept.place.folder;
	let failed = (kept.place.library).keep_saves(personal, folder, Keeping::new());
	assert!(matches!(failed, Err(NodeError::PlaceLive(_))), "{failed:?}");
}
