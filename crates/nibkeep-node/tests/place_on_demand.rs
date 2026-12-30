//! Places on demand: live places whose files take no space on the disk until a program opens
//! them ([technical design: files on demand]). In these tests no app gives the contents, so
//! whatever reads a file that is away fails.
//!
//! [technical design: files on demand]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#159-files-on-demand

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use nibkeep_base::{EntityId, Hash};
use nibkeep_drives::{
	Placeholder, is_away, is_kept_here, keep_here, make_placeholder, name_placeholder,
	placeholder_at, register_sync_root, unregister_sync_root,
};
use nibkeep_node::{
	Change, DeviceMarks, DeviceRole, FolderPoint, Keeping, KeptInStep, NodeError, Paces,
	PlaceChange, PlaceMode, PlaceholderName, Written,
};
use nibkeep_std::{FILE, PHOTO, TAKEN};
use nibkeep_testkit::assert_empty;
use nibkeep_testkit::media::Photo;

use crate::common::copies::{DESK, Devices, LAPTOP, edit_unseen, new_folder, write_at};
use crate::common::this_day;

/// Folders registered for files on demand, as an app does, until the test ends.
#[derive(Default)]
struct Registered(Vec<PathBuf>);

impl Registered {
	fn folder(&mut self, name: &str) -> PathBuf {
		let root = new_folder(name);
		fs::create_dir_all(&root).expect("makes a folder");
		register_sync_root(&root, "NibKeep's tests").expect("registers");
		self.0.push(root.clone());
		root
	}
}

impl Drop for Registered {
	fn drop(&mut self) {
		for root in &self.0 {
			let _ = unregister_sync_root(root);
		}
	}
}

/// A laptop whose folder is live, and a desk whose folder is on demand, which holds no content of
/// a file unless a test has it keep them.
struct OnDemand {
	devices: Devices,
	registered: Registered,
}

impl OnDemand {
	fn new(name: &str, files: &[(&str, &[u8])]) -> Self {
		Self::holding(name, files, false)
	}

	fn holding(name: &str, files: &[(&str, &[u8])], holds: bool) -> Self {
		let devices = Devices::new(&format!("on demand, {name}"), 1, files);
		let mut test = Self {
			devices,
			registered: Registered::default(),
		};
		let root = (test.registered).folder(&format!("on demand, {name}, shown on desk"));
		if !holds {
			test.mark(LAPTOP, DeviceRole::Archive, None);
			test.keep_elsewhere();
		}
		test.devices.join_without_copy("desk", root);
		if !holds {
			test.mark(DESK, DeviceRole::Everyday, Some(0));
			test.devices.sync_all();
		}
		test.set_mode(LAPTOP, PlaceMode::Live)
			.expect("sets it live");
		for (path, content) in files {
			assert_eq!(test.holds_content(content), holds, "{path}");
		}
		test
	}

	fn mark(&mut self, device: usize, role: DeviceRole, keeps: Option<u64>) {
		let at = self.devices.tick();
		let library = &mut self.devices.libraries[device];
		let replicas = library.replicas().expect("lists");
		let this = (replicas.into_iter().find(|replica| replica.this))
			.and_then(|replica| replica.device)
			.expect("a device");
		let marks = DeviceMarks {
			role,
			away: false,
			keeps,
			waits: None,
		};
		library
			.set_device_marks(this, marks, at, &mut self.devices.rng)
			.expect("marks");
	}

	/// Whether the desk's library holds a content.
	fn holds_content(&self, content: &[u8]) -> bool {
		let library = &self.devices.libraries[DESK];
		(library.file_content(library.personal_space(), &Hash::of(content), u64::MAX))
			.expect("reads")
			.is_some()
	}

	/// Has the files that the laptop holds be of the kind that stays where it is, which a device
	/// that joins does not ask for.
	fn keep_elsewhere(&mut self) {
		let at = self.devices.tick();
		let library = &mut self.devices.libraries[LAPTOP];
		let personal = library.personal_space();
		library
			.install_policies(personal, None, at, &mut self.devices.rng)
			.expect("installs");
		let replaceable = library
			.find_policy(personal, "Replaceable")
			.expect("installed");
		let entries = library.folder_entries(personal, self.devices.folder);
		for entry in entries.expect("lists") {
			library
				.set_policy(
					personal,
					entry.entity,
					Some(replaceable),
					at,
					&mut self.devices.rng,
				)
				.expect("sets");
		}
	}

	fn try_show(&mut self) -> Result<Written, NodeError> {
		self.show_within(None)
	}

	/// Shows the folder on the desk, writing for no longer than `share`, if it is given.
	fn show_within(&mut self, share: Option<Duration>) -> Result<Written, NodeError> {
		let at = self.devices.tick();
		let root = self.devices.roots[DESK].clone();
		let library = &mut self.devices.libraries[DESK];
		let personal = library.personal_space();
		library.write_folder_on_demand(
			personal,
			self.devices.folder,
			(&root, share),
			at,
			&mut self.devices.rng,
		)
	}

	/// Shows the folder on the desk.
	fn show(&mut self) -> Written {
		let written = self.try_show().expect("shows it");
		assert_empty!(written.skipped);
		written
	}

	fn set_mode(&mut self, device: usize, mode: PlaceMode) -> Result<(), NodeError> {
		let at = self.devices.tick();
		let library = &mut self.devices.libraries[device];
		let personal = library.personal_space();
		library.set_place_mode(
			personal,
			self.devices.folder,
			mode,
			at,
			&mut self.devices.rng,
		)
	}

	fn end(&mut self, device: usize) {
		let at = self.devices.tick();
		let library = &mut self.devices.libraries[device];
		let personal = library.personal_space();
		let ended = library
			.end_place(personal, self.devices.folder, at, &mut self.devices.rng)
			.expect("ends it");
		assert_eq!(ended, self.devices.roots[device]);
	}

	fn try_pass(&mut self, device: usize) -> Result<KeptInStep, NodeError> {
		let at = self.devices.tick();
		let library = &mut self.devices.libraries[device];
		let personal = library.personal_space();
		library.keep_in_step(
			personal,
			self.devices.folder,
			Keeping::new(),
			at,
			&mut self.devices.rng,
		)
	}

	fn pass(&mut self, device: usize) -> KeptInStep {
		let kept = self.try_pass(device).expect("keeps in step");
		assert_empty!(kept.waiting);
		assert_empty!(kept.updated.skipped);
		assert_empty!(kept.updated.kept);
		kept
	}

	/// Has the desk take in what the laptop's folder holds now.
	fn bring(&mut self) -> KeptInStep {
		self.pass(LAPTOP);
		self.devices.sync_all();
		self.pass(DESK)
	}

	fn at(&self, path: &str) -> PathBuf {
		self.devices.roots[DESK].join(path)
	}

	/// The size of a file of the desk whose content is not on the disk, and what it stands for;
	/// `None` if the content is there.
	fn away(&self, path: &str) -> Option<(u64, PlaceholderName)> {
		let metadata = fs::symlink_metadata(self.at(path)).expect("a file");
		is_away(&metadata).then(|| (metadata.len(), name_of(&self.at(path)).0))
	}

	fn assert_stands_for(&self, path: &str, content: &[u8]) {
		let name = PlaceholderName {
			entity: self.devices.entity(LAPTOP, path),
			content: Some(Hash::of(content)),
		};
		let away = self.away(path).expect("it is away");
		assert_eq!(away, (content.len() as u64, name), "{path}");
	}

	/// The desk's folder has nothing to record or to bring, and a pass there does nothing.
	fn assert_in_step(&mut self) {
		assert_eq!(self.pass(DESK), KeptInStep::default(), "nothing is left");
		self.devices.assert_clean(DESK);
	}
}

/// The name of a file, and whether it is in step with it.
fn name_of(at: &Path) -> (PlaceholderName, bool) {
	let found = placeholder_at(at).expect("reads").expect("a placeholder");
	let name = PlaceholderName::from_bytes(&found.name).expect("a name of ours");
	(name, found.in_step)
}

fn change(path: &str, change: Change) -> PlaceChange {
	PlaceChange {
		path: path.to_owned(),
		change,
	}
}

/// Has a file have been saved an hour ago, so that its time tells that it was not changed.
fn age(at: &Path) {
	let file = fs::File::options().write(true).open(at).expect("opens");
	file.set_modified(SystemTime::now() - Duration::from_hours(1))
		.expect("sets its time");
}

#[test]
fn a_folder_is_shown_without_the_contents_that_this_device_lacks() {
	let mut test = OnDemand::new(
		"shown",
		&[
			("film.mkv", &[7; 5_000]),
			("docs/plan.txt", b"plan\n"),
			("empty.txt", b""),
		],
	);
	let mut written = test.show().written;
	written.sort();
	assert_eq!(written, ["docs/plan.txt", "empty.txt", "film.mkv"]);
	test.assert_stands_for("film.mkv", &[7; 5_000]);
	test.assert_stands_for("docs/plan.txt", b"plan\n");
	let library = &test.devices.libraries[DESK];
	let mode = library.place_mode(library.personal_space(), test.devices.folder);
	assert_eq!(mode.expect("reads"), PlaceMode::OnDemand);
	let live = library.live_places(library.personal_space());
	assert_eq!(live.expect("reads").len(), 1, "it keeps itself in step");
	test.assert_in_step();
	// The folder has its name too, by which File Explorer shows it as in step.
	assert!(name_of(&test.at("docs")).1);
	assert!(name_of(&test.at("film.mkv")).1);
}

#[test]
fn what_arrives_takes_no_space_and_nothing_is_read() {
	let mut test = OnDemand::new(
		"arrives",
		&[
			("film.mkv", &[7; 5_000]),
			("notes.md", b"one\n"),
			("old.txt", b"old\n"),
			("plan.txt", b"plan\n"),
		],
	);
	test.show();
	test.devices.write(LAPTOP, "film.mkv", &[8; 6_000]);
	test.devices.write(LAPTOP, "new/list.txt", b"list\n");
	test.devices.rename(LAPTOP, "plan.txt", "new/plan.txt");
	test.devices.delete(LAPTOP, "old.txt");
	let kept = test.bring();
	assert_empty!(kept.recorded);
	assert_eq!(kept.updated.written, ["film.mkv", "new/list.txt"]);
	assert_eq!(kept.updated.deleted, ["old.txt"]);
	test.assert_stands_for("film.mkv", &[8; 6_000]);
	test.assert_stands_for("new/list.txt", b"list\n");
	test.assert_stands_for("new/plan.txt", b"plan\n");
	test.assert_stands_for("notes.md", b"one\n");
	assert!(!test.devices.holds(DESK, "old.txt"));
	test.assert_in_step();
	// One that moved is shown as in step again.
	assert!(name_of(&test.at("new/plan.txt")).1);
}

#[test]
fn an_empty_file_is_on_the_disk_whatever_was_there_before() {
	let files: [(&str, &[u8]); 2] = [("a.txt", b"a\n"), ("kept.txt", b"kept\n")];
	let mut test = OnDemand::new("empty", &files);
	test.show();
	keep_here(&test.at("kept.txt")).expect("keeps it");
	for path in ["a.txt", "kept.txt", "new.txt"] {
		test.devices.write(LAPTOP, path, b"");
	}
	let kept = test.bring();
	assert_empty!(kept.recorded);
	assert_eq!(kept.updated.written, ["a.txt", "kept.txt", "new.txt"]);
	for path in ["a.txt", "kept.txt", "new.txt"] {
		assert_eq!(test.away(path), None, "{path}");
		// No app gives any content here.
		assert_eq!(test.devices.read(DESK, path), "", "{path}");
		let name = PlaceholderName {
			entity: test.devices.entity(LAPTOP, path),
			content: Some(Hash::of(b"")),
		};
		assert_eq!(name_of(&test.at(path)), (name, true), "{path}");
		let metadata = fs::symlink_metadata(test.at(path)).expect("a file");
		assert_eq!(is_kept_here(&metadata), path == "kept.txt", "{path}");
	}
	test.assert_in_step();
	test.devices.write(LAPTOP, "a.txt", b"a, again\n");
	test.bring();
	test.assert_stands_for("a.txt", b"a, again\n");
	test.assert_in_step();
}

#[test]
fn a_file_shows_when_it_was_last_modified() {
	let mut test = OnDemand::new("time", &[("a.txt", b"a\n")]);
	test.show();
	let lately = SystemTime::now() - Duration::from_hours(3 * 24);
	test.devices.write(LAPTOP, "photo.jpg", &[9; 300]);
	let photo = test.devices.roots[LAPTOP].join("photo.jpg");
	let file = fs::File::options().write(true).open(photo);
	file.expect("opens").set_modified(lately).expect("sets it");
	test.bring();
	let shown = fs::symlink_metadata(test.at("photo.jpg")).expect("a file");
	let apart = |one: SystemTime, other: SystemTime| {
		(one.duration_since(other)).unwrap_or_else(|error| error.duration())
	};
	assert!(apart(shown.modified().expect("a time"), lately) < Duration::from_secs(1));
}

#[test]
fn what_the_person_does_with_files_that_are_away_is_recorded_without_reading_them() {
	let mut test = OnDemand::new(
		"moved",
		&[
			("film.mkv", &[7; 5_000]),
			("gone.txt", b"gone\n"),
			("trip/a.jpg", &[1; 900]),
			("trip/b.jpg", &[2; 900]),
		],
	);
	test.show();
	test.assert_in_step();
	test.devices.rename(DESK, "film.mkv", "films/film.mkv");
	test.devices.rename(DESK, "trip", "journey");
	test.devices.delete(DESK, "gone.txt");
	let kept = test.pass(DESK);
	let from = |path: &str| Change::Moved {
		from: path.to_owned(),
	};
	assert_eq!(
		kept.recorded,
		[
			change("films/film.mkv", from("film.mkv")),
			change("gone.txt", Change::Deleted),
			change("journey/", from("trip/")),
		]
	);
	test.devices.sync_all();
	test.pass(LAPTOP);
	assert!(test.devices.is_file(LAPTOP, "films/film.mkv"));
	assert!(test.devices.is_file(LAPTOP, "journey/b.jpg"));
	assert!(!test.devices.holds(LAPTOP, "gone.txt"));
	test.assert_stands_for("films/film.mkv", &[7; 5_000]);
	test.assert_in_step();
	assert!(name_of(&test.at("films/film.mkv")).1);
}

#[test]
fn a_file_saved_there_is_recorded_and_can_give_its_space_back() {
	let mut test = OnDemand::new("saved", &[("notes.md", b"one\n"), ("list.txt", b"list\n")]);
	test.show();
	// As an editor saves: another file, put in the place of the one that was there.
	write_at(&test.devices.roots[DESK], "saving", b"one\ntwo\n");
	fs::rename(test.at("saving"), test.at("notes.md")).expect("saves");
	age(&test.at("notes.md"));
	write_at(&test.devices.roots[DESK], "new.txt", b"new\n");
	age(&test.at("new.txt"));
	let kept = test.pass(DESK);
	assert_eq!(
		kept.recorded,
		[
			change("new.txt", Change::New),
			change("notes.md", Change::Edited),
		]
	);
	test.devices.sync_all();
	test.pass(LAPTOP);
	assert_eq!(test.devices.read(LAPTOP, "notes.md"), "one\ntwo\n");
	for (path, content) in [("notes.md", &b"one\ntwo\n"[..]), ("new.txt", b"new\n")] {
		let named = PlaceholderName {
			entity: test.devices.entity(DESK, path),
			content: Some(Hash::of(content)),
		};
		assert_eq!(name_of(&test.at(path)), (named, true));
		assert_eq!(test.away(path), None, "its content is still there");
	}
	test.assert_in_step();
	// An edit of a file that has a name is told by reading it.
	fs::write(test.at("notes.md"), "one\ntwo\nthree\n").expect("saves");
	age(&test.at("notes.md"));
	let kept = test.pass(DESK);
	assert_eq!(kept.recorded, [change("notes.md", Change::Edited)]);
	let (name, in_step) = name_of(&test.at("notes.md"));
	assert_eq!(name.content, Some(Hash::of(b"one\ntwo\nthree\n")));
	assert!(in_step);
	// What arrives next takes its space.
	test.devices.sync_all();
	test.pass(LAPTOP);
	test.devices.write(LAPTOP, "notes.md", b"four\n");
	test.bring();
	test.assert_stands_for("notes.md", b"four\n");
	test.assert_in_step();
}

#[test]
fn an_edit_that_only_its_hash_tells_never_gives_its_space_back() {
	use std::os::windows::fs::OpenOptionsExt as _;
	let mut test = OnDemand::new("saved, edited unseen", &[("notes.md", b"one\n")]);
	test.show();
	let new = test.at("new.txt");
	write_at(&test.devices.roots[DESK], "new.txt", b"aaaa\n");
	age(&new);
	// While a program keeps it from being replaced, it is recorded and gets no name.
	let held = (fs::File::options().read(true).share_mode(1).open(&new)).expect("opens");
	let kept = test.pass(DESK);
	assert_eq!(kept.recorded, [change("new.txt", Change::New)]);
	assert!(placeholder_at(&new).expect("reads").is_none());
	drop(held);
	edit_unseen(&new, b"AAAA\n");
	// Nor does it get that of the version it does not hold, with which Windows may drop it.
	assert_empty!(test.pass(DESK).recorded);
	assert!(placeholder_at(&new).expect("reads").is_none());
	assert_eq!(fs::read(&new).expect("reads"), b"AAAA\n");
	// One that holds the version is named, whatever else changed of it.
	fs::write(&new, "aaaa, and more\n").expect("saves");
	age(&new);
	assert_eq!(
		test.pass(DESK).recorded,
		[change("new.txt", Change::Edited)]
	);
	let (name, in_step) = name_of(&new);
	assert_eq!(name.content, Some(Hash::of(b"aaaa, and more\n")));
	assert!(in_step);
}

#[test]
fn what_an_app_that_ends_takes_with_it_is_no_deletion() {
	let mut test = OnDemand::new(
		"unregistered",
		&[("film.mkv", &[7; 5_000]), ("a.txt", b"a\n")],
	);
	test.show();
	write_at(&test.devices.roots[DESK], "own.txt", b"own\n");
	age(&test.at("own.txt"));
	test.pass(DESK);
	unregister_sync_root(&test.devices.roots[DESK]).expect("ends");
	assert!(!test.devices.holds(DESK, "film.mkv"), "Windows took it");
	assert!(test.devices.is_file(DESK, "own.txt"));
	for _ in 0..2 {
		let refused = test.try_pass(DESK);
		assert!(
			matches!(refused, Err(NodeError::NotOnDemand(_))),
			"{refused:?}"
		);
	}
	let refused = test.set_mode(DESK, PlaceMode::Live);
	assert!(
		matches!(refused, Err(NodeError::NotOnDemand(_))),
		"{refused:?}"
	);
	test.devices.sync_all();
	test.pass(LAPTOP);
	assert!(test.devices.is_file(LAPTOP, "film.mkv"));
	// The place ends all the same, and its files are the person's.
	test.end(DESK);
	test.devices.sync_all();
	test.pass(LAPTOP);
	assert!(test.devices.is_file(LAPTOP, "own.txt"));
	assert!(test.devices.is_file(LAPTOP, "film.mkv"));
}

#[test]
fn a_folder_in_it_can_have_a_place_of_its_own() {
	let files: [(&str, &[u8]); 2] = [("docs/plan.txt", b"plan\n"), ("a.txt", b"a\n")];
	let mut test = OnDemand::holding("own place", &files, true);
	test.show();
	test.assert_in_step();
	let docs = name_of(&test.at("docs")).0.entity;
	let own = new_folder("on demand, own place, docs on desk");
	let at = test.devices.tick();
	let library = &mut test.devices.libraries[DESK];
	let personal = library.personal_space();
	library
		.write_folder(
			personal,
			docs,
			&own,
			FolderPoint::Now,
			at,
			&mut test.devices.rng,
		)
		.expect("clones");
	test.pass(DESK);
	assert_eq!(fs::read_link(test.at("docs")).expect("a link"), own);
	assert_eq!(test.devices.read(DESK, "docs/plan.txt"), "plan\n");
	test.assert_stands_for("a.txt", b"a\n");
	test.assert_in_step();
	// Once its own place ends, the folder is in this one again.
	let at = test.devices.tick();
	let library = &mut test.devices.libraries[DESK];
	(library.end_place(personal, docs, at, &mut test.devices.rng)).expect("ends");
	test.pass(DESK);
	test.assert_stands_for("docs/plan.txt", b"plan\n");
	assert!(own.join("plan.txt").is_file());
	test.assert_in_step();
}

#[test]
fn a_deletion_waits_until_no_more_files_go_and_a_move_does_not() {
	let mut test = OnDemand::new(
		"paced",
		&[("a.txt", b"a\n"), ("b.txt", b"b\n"), ("c.txt", b"c\n")],
	);
	test.show();
	let start = Instant::now();
	let mut paces = Paces::new();
	let mut pass_at = |test: &mut OnDemand, second: u64| {
		let at = test.devices.tick();
		let library = &mut test.devices.libraries[DESK];
		let personal = library.personal_space();
		let now = start + Duration::from_secs(second);
		let keeping = Keeping::new().paced(&mut paces, now);
		library
			.keep_in_step(
				personal,
				test.devices.folder,
				keeping,
				at,
				&mut test.devices.rng,
			)
			.expect("keeps in step")
			.recorded
	};
	assert_empty!(pass_at(&mut test, 0));
	test.devices.delete(DESK, "a.txt");
	test.devices.rename(DESK, "c.txt", "d.txt");
	assert_empty!(pass_at(&mut test, 1));
	let from = "c.txt".to_owned();
	assert_eq!(
		pass_at(&mut test, 4),
		[change("d.txt", Change::Moved { from })]
	);
	// Another goes before the first has waited long enough, so both wait anew.
	test.devices.delete(DESK, "b.txt");
	assert_empty!(pass_at(&mut test, 10));
	assert_empty!(pass_at(&mut test, 19));
	assert_eq!(
		pass_at(&mut test, 20),
		[
			change("a.txt", Change::Deleted),
			change("b.txt", Change::Deleted),
		]
	);
}

#[test]
fn a_folder_that_was_shown_before_is_taken_in_as_it_is() {
	let mut test = OnDemand::new(
		"again",
		&[
			("same.mkv", &[7; 5_000]),
			("older.mkv", &[1; 4_000]),
			("notes.md", b"one\ntwo\nthree\n"),
			("missing.txt", b"missing\n"),
		],
	);
	let name = |path: &str, content: &[u8]| {
		let name = PlaceholderName {
			entity: test.devices.entity(LAPTOP, path),
			content: Some(Hash::of(content)),
		};
		name.to_bytes()
	};
	let away = |path: &str, content: &[u8]| {
		let shown = Placeholder {
			name: &name(path, content),
			size: content.len() as u64,
			modified: SystemTime::now(),
		};
		make_placeholder(&test.at(path), &shown).expect("makes it");
	};
	away("same.mkv", &[7; 5_000]);
	away("older.mkv", &[1; 4_000]);
	// Edited, from the version that its name says, while nothing kept the folder in step.
	let notes = test.at("notes.md");
	fs::write(&notes, "one\ntwo\nthree\n").expect("writes");
	let metadata = fs::symlink_metadata(&notes).expect("a file");
	let seen = (metadata.len(), metadata.modified().ok());
	let named = name("notes.md", b"one\ntwo\nthree\n");
	name_placeholder(&notes, seen, &named, false).expect("names it");
	fs::write(&notes, "one\ntwo\nthree, edited\n").expect("edits it");
	age(&notes);
	// Meanwhile the laptop went on.
	test.devices.write(LAPTOP, "older.mkv", &[2; 4_500]);
	test.devices
		.write(LAPTOP, "notes.md", b"one, edited\ntwo\nthree\n");
	test.pass(LAPTOP);
	test.devices.sync_all();

	let written = test.show();
	assert_eq!(written.found, ["same.mkv"]);
	assert_eq!(written.older, ["older.mkv"]);
	assert_eq!(written.differing, ["notes.md"]);
	assert_eq!(written.written, ["missing.txt"]);
	let kept = test.pass(DESK);
	assert_eq!(kept.recorded, [change("notes.md", Change::Edited)]);
	test.assert_stands_for("same.mkv", &[7; 5_000]);
	test.assert_stands_for("older.mkv", &[2; 4_500]);
	test.assert_stands_for("missing.txt", b"missing\n");
	// Both edits are in what every device shows.
	test.devices.sync_all();
	test.pass(LAPTOP);
	assert_eq!(
		test.devices.read(LAPTOP, "notes.md"),
		"one, edited\ntwo\nthree, edited\n"
	);
}

#[test]
fn a_large_folder_is_shown_in_steps_and_nothing_in_it_counts_as_deleted() {
	let files: [(&str, &[u8]); 4] = [
		("a.txt", b"a"),
		("folder/b.txt", b"b"),
		("folder/c.txt", b"c"),
		("notes.txt", b"notes"),
	];
	let mut test = OnDemand::new("in steps", &files);
	// What was there already is taken in first, whatever the time.
	fs::write(test.at("notes.txt"), "notes, edited before").expect("writes");
	let written = test.show_within(Some(Duration::ZERO)).expect("begins");
	assert!(written.unfinished);
	assert_empty!(written.written);
	assert_eq!(written.differing, ["notes.txt"]);
	assert!(!test.at("folder/b.txt").exists());
	// The passes write the rest, each at least a file.
	let mut passes = 0;
	loop {
		let at = test.devices.tick();
		let library = &mut test.devices.libraries[DESK];
		let keeping = Keeping::new().for_at_most(Duration::ZERO, &|| false);
		let kept = library
			.keep_in_step(
				library.personal_space(),
				test.devices.folder,
				keeping,
				at,
				&mut test.devices.rng,
			)
			.expect("keeps in step");
		let recorded: Vec<&str> = (kept.recorded.iter())
			.map(|change| change.path.as_str())
			.collect();
		assert_eq!(
			recorded,
			if passes == 0 {
				vec!["notes.txt"]
			} else {
				vec![]
			}
		);
		passes += 1;
		if !kept.unfinished {
			break;
		}
		assert!(passes < 10, "never done");
	}
	assert!(passes > 1);
	test.assert_in_step();
	for (path, content) in &files[..3] {
		test.assert_stands_for(path, content);
	}
	test.devices.sync_all();
	test.pass(LAPTOP);
	assert_eq!(
		test.devices.read(LAPTOP, "notes.txt"),
		"notes, edited before"
	);
	assert_eq!(test.devices.read(LAPTOP, "folder/b.txt"), "b");
}

#[test]
fn a_text_merged_here_and_the_files_of_rules_are_on_the_disk() {
	let mut test = OnDemand::holding(
		"whole",
		&[
			(".nibignore", b"*.tmp\n"),
			("notes.md", b"one\ntwo\nthree\n"),
			("plan.txt", b"plan\n"),
		],
		true,
	);
	test.show();
	assert_eq!(test.devices.read(DESK, ".nibignore"), "*.tmp\n");
	assert_eq!(test.away(".nibignore"), None);
	test.assert_stands_for("plan.txt", b"plan\n");
	age(&test.at(".nibignore"));
	test.assert_in_step();
	assert!(name_of(&test.at(".nibignore")).1);
	// Edits of the two, made apart, merge in both places, and no version holds the merge.
	test.devices
		.write(LAPTOP, "notes.md", b"one, there\ntwo\nthree\n");
	write_at(
		&test.devices.roots[DESK],
		"saving",
		b"one\ntwo\nthree, here\n",
	);
	fs::rename(test.at("saving"), test.at("notes.md")).expect("saves");
	age(&test.at("notes.md"));
	test.pass(DESK);
	test.pass(LAPTOP);
	test.devices.sync_all();
	let kept = test.pass(DESK);
	assert_eq!(kept.updated.merged, ["notes.md"]);
	let merged = "one, there\ntwo\nthree, here\n";
	assert_eq!(test.devices.read(DESK, "notes.md"), merged);
	test.assert_in_step();
	// The next version takes its place.
	test.devices.sync_all();
	test.pass(LAPTOP);
	test.devices.write(LAPTOP, "notes.md", b"four\n");
	test.pass(LAPTOP);
	test.devices.sync_all();
	test.pass(DESK);
	test.assert_stands_for("notes.md", b"four\n");
	test.assert_in_step();
}

#[test]
fn a_file_that_the_person_keeps_here_arrives_with_its_content() {
	let files: [(&str, &[u8]); 2] = [("a.txt", b"a\n"), ("b.txt", b"b\n")];
	let mut test = OnDemand::holding("kept", &files, true);
	test.show();
	keep_here(&test.at("a.txt")).expect("keeps it");
	test.devices.write(LAPTOP, "a.txt", b"a, edited\n");
	test.devices.write(LAPTOP, "b.txt", b"b, edited\n");
	test.pass(LAPTOP);
	test.devices.sync_all();
	test.pass(DESK);
	assert_eq!(test.devices.read(DESK, "a.txt"), "a, edited\n");
	let metadata = fs::symlink_metadata(test.at("a.txt")).expect("a file");
	assert!(is_kept_here(&metadata), "it stays kept");
	assert!(name_of(&test.at("a.txt")).1);
	test.assert_stands_for("b.txt", b"b, edited\n");
	test.assert_in_step();

	// Where this device lacks the content, the file stands for it, and stays kept.
	let mut test = OnDemand::new("kept, lacking", &[("film.mkv", &[7; 5_000])]);
	test.show();
	keep_here(&test.at("film.mkv")).expect("keeps it");
	test.devices.write(LAPTOP, "film.mkv", &[8; 6_000]);
	test.bring();
	assert!(!test.holds_content(&[8; 6_000]));
	test.assert_stands_for("film.mkv", &[8; 6_000]);
	let metadata = fs::symlink_metadata(test.at("film.mkv")).expect("a file");
	assert!(is_kept_here(&metadata), "it stays kept");
	test.assert_in_step();
}

#[test]
fn an_older_version_restored_there_is_recorded_without_its_content() {
	let mut test = OnDemand::new("older", &[("film.mkv", &[7; 5_000])]);
	test.show();
	test.devices.write(LAPTOP, "film.mkv", &[8; 6_000]);
	test.bring();
	test.assert_stands_for("film.mkv", &[8; 6_000]);
	// An app puts the first version there, which this device does not hold.
	let entity: EntityId = test.devices.entity(DESK, "film.mkv");
	let name = PlaceholderName {
		entity,
		content: Some(Hash::of(&[7; 5_000])),
	};
	let shown = Placeholder {
		name: &name.to_bytes(),
		size: 5_000,
		modified: SystemTime::now() - Duration::from_hours(1),
	};
	fs::remove_file(test.at("film.mkv")).expect("removes");
	make_placeholder(&test.at("film.mkv"), &shown).expect("makes it");
	let kept = test.pass(DESK);
	assert_eq!(kept.recorded, [change("film.mkv", Change::Edited)]);
	test.assert_in_step();
	test.devices.sync_all();
	test.pass(LAPTOP);
	let film = fs::read(test.devices.roots[LAPTOP].join("film.mkv"));
	assert_eq!(film.expect("reads"), [7; 5_000]);
}

#[test]
fn a_photo_away_that_the_person_puts_in_another_folder_says_what_it_said() {
	let mut photo = Photo {
		make: "Apple",
		model: "iPhone 12 Pro",
		taken: "2020:06:19 21:04:00",
		offset: Some("+02:00"),
		size: (4032, 3024),
		orientation: None,
		place: None,
	}
	.jpeg();
	photo.resize(6_000, 0);
	let mut test = OnDemand::new("photo", &[("lake.jpg", &photo), ("in/a.txt", b"a\n")]);
	test.show();
	test.assert_stands_for("lake.jpg", &photo);
	let name = PlaceholderName {
		entity: test.devices.entity(DESK, "lake.jpg"),
		content: Some(Hash::of(&photo)),
	};
	let shown = Placeholder {
		name: &name.to_bytes(),
		size: 6_000,
		modified: SystemTime::now() - Duration::from_hours(1),
	};
	make_placeholder(&test.at("in/copy.jpg"), &shown).expect("makes it");
	let kept = test.pass(DESK);
	assert_eq!(kept.recorded, [change("in/copy.jpg", Change::New)]);
	let library = &test.devices.libraries[DESK];
	let copy = test.devices.entity(DESK, "in/copy.jpg");
	let view = library.entity(library.personal_space(), copy, this_day());
	let view = view.expect("reads").expect("the copy");
	assert_eq!(view.types, [FILE, PHOTO]);
	assert!(view.fields.iter().any(|shown| shown.field == TAKEN));
}

#[test]
fn a_place_becomes_one_on_demand_and_back_only_where_nothing_is_lost() {
	let mut test = OnDemand::holding("modes", &[("a.txt", b"a\n")], true);
	// A folder that no app registered takes no such files.
	let refused = test.set_mode(LAPTOP, PlaceMode::OnDemand);
	assert!(
		matches!(refused, Err(NodeError::NotOnDemand(_))),
		"{refused:?}"
	);
	test.show();
	for mode in [PlaceMode::Live, PlaceMode::Commits] {
		let refused = test.set_mode(DESK, mode);
		assert!(
			matches!(refused, Err(NodeError::PlaceOnDemand(_))),
			"{refused:?}"
		);
	}
	// With every content there it may.
	write_at(&test.devices.roots[DESK], "saving", b"b\n");
	fs::rename(test.at("saving"), test.at("a.txt")).expect("saves");
	age(&test.at("a.txt"));
	test.pass(DESK);
	test.set_mode(DESK, PlaceMode::Live).expect("sets it live");
	test.devices.write(LAPTOP, "c.txt", b"c\n");
	test.pass(LAPTOP);
	test.devices.sync_all();
	test.pass(DESK);
	assert_eq!(test.devices.read(DESK, "c.txt"), "c\n");
	test.set_mode(DESK, PlaceMode::OnDemand)
		.expect("sets it on demand");
	test.devices.write(LAPTOP, "c.txt", b"c, edited\n");
	test.pass(LAPTOP);
	test.devices.sync_all();
	test.pass(DESK);
	test.assert_stands_for("c.txt", b"c, edited\n");
}

#[test]
fn files_go_from_the_disk_with_their_folder_whether_or_not_their_content_is_there() {
	let files: [(&str, &[u8]); 2] = [("a.txt", b"a\n"), ("in/b.txt", b"b\n")];
	let mut test = OnDemand::new("taken away", &files);
	test.show();
	let library = &test.devices.libraries[DESK];
	let place = (test.devices.roots[DESK].clone(), PlaceMode::OnDemand);
	let places = library.places(library.personal_space()).expect("lists");
	assert_eq!(places, [(test.devices.folder, place)].into());
	// Both a file written here, whose content is there, and those that are away.
	test.devices.write(DESK, "here.txt", b"here\n");
	test.pass(DESK);
	assert_eq!(test.away("here.txt"), None);
	let at = test.devices.tick();
	let library = &mut test.devices.libraries[DESK];
	let personal = library.personal_space();
	let taken = library
		.take_away_place(personal, test.devices.folder, at, &mut test.devices.rng)
		.expect("takes it away");
	assert_eq!((taken.removed, taken.left), (3, Vec::new()));
	assert_empty!(library.places(personal).expect("lists"));
	assert_empty!(test.devices.files(DESK));
	test.devices.sync_all();
	let kept = test.pass(LAPTOP);
	assert_empty!(kept.updated.deleted);
	assert_eq!(kept.updated.written, ["here.txt"]);
}

#[test]
fn an_emptied_folder_gets_its_files_back() {
	let files: [(&str, &[u8]); 2] = [("a.txt", b"a\n"), ("in/b.txt", b"b\n")];
	let mut test = OnDemand::new("emptied", &files);
	test.show();
	test.pass(DESK);
	test.devices.delete(DESK, "a.txt");
	test.devices.remove(DESK, "in");
	let kept = test.pass(DESK);
	assert_empty!(kept.recorded);
	assert_eq!(kept.updated.written, ["a.txt", "in/b.txt"]);
	for (path, content) in files {
		test.assert_stands_for(path, content);
	}
	test.assert_in_step();
	// One of them deleted alone is gone.
	test.devices.remove(DESK, "in");
	let kept = test.pass(DESK);
	assert_eq!(kept.recorded, [change("in/b.txt", Change::Deleted)]);
}
