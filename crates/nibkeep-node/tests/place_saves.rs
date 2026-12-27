//! What programs save in a place, which the device keeps by itself: every save that a command
//! finds, each until a version holds it, and all of them out of the way of nothing but a purge
//! ([technical design: kept saves]).
//!
//! [technical design: kept saves]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#1510-kept-saves

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use nibkeep_base::{EntityId, Hash};
use nibkeep_model::Value;
use nibkeep_node::{
	Commit, FolderPoint, Library, PlaceStatus, Resolution, Save, declare_free_space, resolved_path,
};
use nibkeep_std::CONTENT;
use nibkeep_testkit::TestRng;

use crate::common::copies::{DESK, Devices, LAPTOP};
use crate::common::{library, now};

/// Writes a file as if some minutes ago.
fn write_aged(path: &Path, content: &str, minutes: u64) {
	fs::write(path, content).expect("writes");
	let time = SystemTime::now() - Duration::from_mins(minutes);
	(fs::File::options().write(true).open(path))
		.and_then(|file| file.set_modified(time))
		.expect("ages");
}

/// A library with one place, of a few files that are committed.
struct Place {
	library: Library,
	folder: EntityId,
	root: PathBuf,
	rng: TestRng,
	/// How many minutes ago the last file was written.
	ago: u64,
}

impl Place {
	fn new(name: &str) -> Self {
		let mut rng = TestRng::new(name);
		let (_, mut library) = library(name, &mut rng);
		let made = nibkeep_testkit::empty_directory(
			env!("CARGO_TARGET_TMPDIR"),
			&format!("{name}, place"),
		);
		let root = resolved_path(&made).expect("resolves");
		for name in ["a.md", "b.md", "c.md"] {
			write_aged(&root.join(name), &format!("{name}\n"), 700);
		}
		let personal = library.personal_space();
		let folder = library
			.start_place(personal, &root, Some("Start"), now(), &mut rng)
			.expect("starts")
			.folder;
		Self {
			library,
			folder,
			root,
			rng,
			ago: 600,
		}
	}

	/// Writes a file as if some time ago, each time a minute later.
	fn write(&mut self, path: &str, content: &str) {
		self.ago -= 1;
		write_aged(&self.root.join(path), content, self.ago);
	}

	fn status(&self) -> PlaceStatus {
		(self.library)
			.place_status(self.library.personal_space(), self.folder)
			.expect("tells")
	}

	fn commit(&mut self, commit: &Commit<'_>) {
		let personal = self.library.personal_space();
		self.library
			.commit_place(personal, self.folder, commit, now(), &mut self.rng)
			.expect("commits");
	}

	fn saves(&self) -> Vec<(String, String, bool)> {
		texts(&self.library, self.folder)
	}
}

fn list(library: &Library, folder: EntityId) -> Vec<Save> {
	(library.saves_in_folder(library.personal_space(), folder)).expect("lists")
}

/// The path of each save, what it holds, and whether it is past, the newest first.
fn texts(library: &Library, folder: EntityId) -> Vec<(String, String, bool)> {
	(list(library, folder).into_iter())
		.map(|save| {
			let mut text = String::new();
			(library.open_save(&save).expect("opens"))
				.read_to_string(&mut text)
				.expect("reads");
			(save.path, text, save.is_past)
		})
		.collect()
}

fn expected(saves: &[(&str, &str, bool)]) -> Vec<(String, String, bool)> {
	(saves.iter())
		.map(|&(path, text, past)| (path.to_owned(), text.to_owned(), past))
		.collect()
}

#[test]
fn a_status_keeps_every_edit_once() {
	let mut place = Place::new("saves of a status");
	place.status();
	assert_eq!(place.saves(), []);
	place.write("a.md", "a, edited\n");
	place.write("new.md", "new\n");
	assert_eq!(place.status().read, 1);
	let kept = [("new.md", "new\n", false), ("a.md", "a, edited\n", false)];
	assert_eq!(place.saves(), expected(&kept));
	// What was kept is known by its looks, so it is not read again.
	assert_eq!(place.status().read, 0);
	assert_eq!(place.saves(), expected(&kept));
	place.write("a.md", "a, edited again\n");
	let status = place.status();
	assert_eq!((status.read, status.not_kept), (1, Vec::new()));
	let saves = place.saves();
	assert_eq!(saves.len(), 3);
	assert_eq!(
		saves[0],
		expected(&[("a.md", "a, edited again\n", false)])[0]
	);
	// Each says which version it was edited from, and of what file.
	let list = list(&place.library, place.folder);
	assert_eq!(list[0].from, [Hash::of(b"a.md\n")]);
	assert!(list[0].entity.is_some());
	assert_eq!((list[1].from.len(), list[1].entity), (0, None));
}

#[test]
fn what_a_commit_records_is_past_and_what_it_leaves_is_not() {
	let mut place = Place::new("saves and commits");
	place.write("a.md", "a, draft\n");
	place.write("b.md", "b, draft\n");
	place.status();
	place.write("a.md", "a, final\n");
	// The commit itself keeps nothing of what it records, and what it leaves.
	place.write("c.md", "c, draft\n");
	place.commit(&Commit::new(Some("One file")).with_paths(vec!["a.md".to_owned()]));
	let kept = [
		("c.md", "c, draft\n", false),
		("b.md", "b, draft\n", false),
		("a.md", "a, draft\n", true),
	];
	let mut saves = place.saves();
	saves.sort_by(|a, b| b.cmp(a));
	assert_eq!(saves, expected(&kept));
	let list = list(&place.library, place.folder);
	let became = |path: &str| {
		list.iter()
			.find(|save| save.path == path)
			.expect("is kept")
			.became
	};
	assert_eq!(became("a.md"), Some(Hash::of(b"a, final\n")));
	assert_eq!(became("b.md"), None);
	// One that moved is the same file, and an edit undone by hand goes with the next commit.
	fs::rename(place.root.join("b.md"), place.root.join("moved.md")).expect("moves");
	place.write("c.md", "c.md\n");
	place.commit(&Commit::new(Some("All")));
	let kept = [("c.md", "c, draft\n", true), ("a.md", "a, draft\n", true)];
	let mut saves = place.saves();
	saves.sort_by(|a, b| b.cmp(a));
	assert_eq!(saves, expected(&kept));
}

#[test]
fn a_restore_and_a_forced_removal_keep_the_edits_they_take() {
	let mut place = Place::new("saves and removals");
	let personal = place.library.personal_space();
	place.write("a.md", "a, edited\n");
	(place.library)
		.restore_in_folder(personal, place.folder, "a.md", FolderPoint::Now)
		.expect("restores");
	place.write("b.md", "b, edited\n");
	(place.library)
		.remove_in_folder(personal, place.folder, &["b.md".to_owned()], true)
		.expect("removes");
	let kept = [
		("b.md", "b, edited\n", false),
		("a.md", "a, edited\n", false),
	];
	assert_eq!(place.saves(), expected(&kept));
}

#[test]
fn a_pull_and_a_settlement_keep_the_edits_they_write_over() {
	let mut devices = Devices::new(
		"saves and pulls",
		2,
		&[("notes.md", b"one\n\ntwo\n\nthree\n")],
	);
	devices.edit(LAPTOP, "notes.md", b"one, the laptop's\n\ntwo\n\nthree\n");
	devices.sync_all();
	devices.write(DESK, "notes.md", b"one\n\ntwo\n\nthree, the desk's\n");
	assert_eq!(devices.update(DESK).merged, ["notes.md"]);
	let merged = "one, the laptop's\n\ntwo\n\nthree, the desk's\n";
	assert_eq!(devices.read(DESK, "notes.md"), merged);
	let folder = devices.folder;
	let of_desk = |devices: &Devices| -> Vec<String> {
		(texts(&devices.libraries[DESK], folder).into_iter())
			.map(|(_, text, _)| text)
			.collect()
	};
	assert_eq!(of_desk(&devices), ["one\n\ntwo\n\nthree, the desk's\n"]);
	// A clash, partly settled by hand, and then one side taken after all.
	devices.edit(
		LAPTOP,
		"notes.md",
		b"one, again\n\ntwo\n\nthree, the laptop's\n",
	);
	devices.sync_all();
	assert_eq!(devices.update(DESK).conflicts, ["notes.md"]);
	devices.write(DESK, "notes.md", b"settled by hand, nearly\n");
	let desk = &devices.libraries[DESK];
	desk.resolve_in_folder(
		desk.personal_space(),
		folder,
		"notes.md",
		Resolution::Theirs,
	)
	.expect("settles");
	let saves = of_desk(&devices);
	assert_eq!(saves[0], "settled by hand, nearly\n");
	assert!(saves.contains(&merged.to_owned()), "{saves:?}");
}

#[test]
fn a_purge_reaches_the_saves_around_the_version_it_takes() {
	let mut place = Place::new("saves and purges");
	for (draft, committed) in [
		("draft one\n", "one\n"),
		("draft hunter2\n", "password hunter2\n"),
		("draft without\n", "without\n"),
		("draft four\n", "four\n"),
	] {
		place.write("a.md", draft);
		place.status();
		place.write("a.md", committed);
		place.commit(&Commit::new(Some(committed)));
	}
	place.write("a.md", "being written\n");
	place.status();
	let before: Vec<String> = place.saves().into_iter().map(|(_, text, _)| text).collect();
	let drafts = [
		"being written\n",
		"draft four\n",
		"draft without\n",
		"draft hunter2\n",
		"draft one\n",
	];
	assert_eq!(before, drafts);
	place.purge_version(b"password hunter2\n");
	place.status();
	let after: Vec<String> = place.saves().into_iter().map(|(_, text, _)| text).collect();
	// The draft that became the version, and the one edited from it.
	assert_eq!(after, ["being written\n", "draft four\n", "draft one\n"]);
}

impl Place {
	/// Purges the version of `a.md` that holds `content`.
	fn purge_version(&mut self, content: &[u8]) {
		let personal = self.library.personal_space();
		let entity = (self.library.folder_entries(personal, self.folder))
			.expect("lists")
			.into_iter()
			.find(|entry| entry.path == "a.md")
			.expect("is there")
			.entity;
		let values = [Value::content_of(Hash::of(content), content.len() as u64)];
		let rng = &mut self.rng;
		(self.library)
			.purge_values(personal, (entity, &CONTENT), &values, now(), rng)
			.expect("purges");
	}
}

#[test]
fn a_save_that_there_is_no_room_for_is_told() {
	let mut place = Place::new("saves without room");
	place.write("a.md", "a, edited\n");
	declare_free_space(place.library.directory(), Some(100));
	let status = place.status();
	declare_free_space(place.library.directory(), None);
	let paths: Vec<&str> = (status.not_kept.iter())
		.map(|(path, _)| path.as_str())
		.collect();
	assert_eq!(paths, ["a.md"]);
	assert_eq!(place.saves(), []);
	assert_eq!(place.status().not_kept, []);
	assert_eq!(place.saves().len(), 1);
}

#[cfg(unix)]
#[test]
fn a_link_is_kept_by_its_target() {
	let mut place = Place::new("saves of links");
	std::os::unix::fs::symlink("a.md", place.root.join("link")).expect("links");
	place.write("a.md", "a, edited\n");
	place.status();
	let saves = list(&place.library, place.folder);
	assert!(saves.iter().any(|save| {
		save.path == "link"
			&& matches!(&save.saved, nibkeep_node::Saved::Link { target } if target == "a.md")
	}));
}

#[test]
fn damaged_saves_stop_no_command() {
	let mut place = Place::new("damaged saves");
	place.write("a.md", "a, edited\n");
	place.status();
	assert_eq!(place.saves().len(), 1);
	let database = place.library.directory().join("saves.sqlite");
	fs::write(&database, vec![7; 20_000]).expect("damages");
	place.write("a.md", "a, edited again\n");
	assert_eq!(place.status().changes.len(), 1);
	// They are put aside, and new ones are kept.
	place.status();
	let kept = [("a.md", "a, edited again\n", false)];
	assert_eq!(place.saves(), expected(&kept));
	assert!(place.library.directory().join("saves.damaged").exists());
}
