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
use nibkeep_crypto::rand_core::Rng as _;
use nibkeep_model::{FieldName, Value};
use nibkeep_node::{
	Change, Commit, FileDiff, FolderPoint, Library, NodeError, PlaceStatus, Resolution, Save,
	declare_free_space, resolved_path,
};
use nibkeep_std::CONTENT;
use nibkeep_testkit::TestRng;

use crate::common::copies::{DESK, Devices, LAPTOP};
use crate::common::{library, now};

/// Writes a file as if some minutes ago.
pub(crate) fn write_aged(path: &Path, content: &str, minutes: u64) {
	fs::write(path, content).expect("writes");
	let time = SystemTime::now() - Duration::from_mins(minutes);
	(fs::File::options().write(true).open(path))
		.and_then(|file| file.set_modified(time))
		.expect("ages");
}

/// A library with one place, of a few files that are committed.
pub(crate) struct Place {
	pub(crate) library: Library,
	pub(crate) folder: EntityId,
	pub(crate) root: PathBuf,
	pub(crate) rng: TestRng,
	/// How many minutes ago the last file was written.
	ago: u64,
}

impl Place {
	pub(crate) fn new(name: &str) -> Self {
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
	pub(crate) fn write(&mut self, path: &str, content: &str) {
		self.ago -= 1;
		write_aged(&self.root.join(path), content, self.ago);
	}

	pub(crate) fn status(&self) -> PlaceStatus {
		(self.library)
			.place_status(self.library.personal_space(), self.folder)
			.expect("tells")
	}

	pub(crate) fn commit(&mut self, commit: &Commit<'_>) {
		let personal = self.library.personal_space();
		self.library
			.commit_place(personal, self.folder, commit, now(), &mut self.rng)
			.expect("commits");
	}

	pub(crate) fn read(&self, path: &str) -> String {
		fs::read_to_string(self.root.join(path)).expect("reads")
	}

	pub(crate) fn saves(&self) -> Vec<(String, String, bool)> {
		texts(&self.library, self.folder)
	}
}

pub(crate) fn list(library: &Library, folder: EntityId) -> Vec<Save> {
	list_in(library, library.personal_space(), folder)
}

/// Those of a folder of `space`.
fn list_in(library: &Library, space: nibkeep_base::SpaceId, folder: EntityId) -> Vec<Save> {
	let saves = library.saves().expect("the person's");
	saves.in_folder(space, folder).expect("lists")
}

/// The path of each save, what it holds, and whether it is past, the newest first.
pub(crate) fn texts(library: &Library, folder: EntityId) -> Vec<(String, String, bool)> {
	(list(library, folder).into_iter())
		.map(|save| {
			let mut text = String::new();
			(library
				.saves()
				.expect("the person's")
				.open(&save)
				.expect("opens"))
			.read_to_string(&mut text)
			.expect("reads");
			(save.path, text, save.is_past)
		})
		.collect()
}

pub(crate) fn expected(saves: &[(&str, &str, bool)]) -> Vec<(String, String, bool)> {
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
fn what_another_device_records_is_past_here_too_and_an_undone_edit_is_not() {
	let mut devices = Devices::new(
		"saves recorded elsewhere",
		2,
		&[("notes.md", b"one\n"), ("undone.md", b"one\n")],
	);
	let folder = devices.folder;
	for text in ["draft\n", "two\n"] {
		devices.write(DESK, "notes.md", text.as_bytes());
		devices.status(DESK);
	}
	devices.write(DESK, "undone.md", b"undone\n");
	devices.status(DESK);
	devices.write(DESK, "undone.md", b"one\n");
	// The laptop commits what the desk has saved last.
	devices.edit(LAPTOP, "notes.md", b"two\n");
	devices.sync_all();
	devices.update(DESK);
	assert_eq!(devices.status(DESK).changes, []);
	// The save that the version holds goes, and the one before it is past. Nothing recorded the
	// undone edit, so it stays until a commit takes the whole place.
	let kept = [
		("undone.md", "undone\n", false),
		("notes.md", "draft\n", true),
	];
	assert_eq!(texts(&devices.libraries[DESK], folder), expected(&kept));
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
	let removed = (place.library)
		.remove_in_folder(personal, place.folder, &["b.md".to_owned()], true)
		.expect("removes");
	let kept = [
		("b.md", "b, edited\n", false),
		("a.md", "a, edited\n", false),
	];
	assert_eq!(place.saves(), expected(&kept));
	let newest = list(&place.library, place.folder)[0].id;
	assert_eq!(removed.kept, [("b.md".to_owned(), newest)]);
}

#[test]
fn a_new_file_named_goes_by_force_once_a_save_of_it_is_kept() {
	let mut place = Place::new("saves of new files removed");
	let personal = place.library.personal_space();
	fs::create_dir(place.root.join("drafts")).expect("makes a folder");
	place.write("drafts/new.md", "never committed\n");
	place.write("drafts/other.md", "another\n");
	let new = ["drafts/new.md".to_owned()];
	let refused = (place.library).remove_in_folder(personal, place.folder, &new, false);
	assert!(
		matches!(refused, Err(NodeError::NotInFolder(_))),
		"{refused:?}"
	);
	let removed = (place.library)
		.remove_in_folder(personal, place.folder, &new, true)
		.expect("removes");
	assert_eq!(removed.removed, new);
	assert_eq!(removed.kept.len(), 1);
	assert!(!place.root.join("drafts/new.md").exists());
	// Nothing goes that was not named, and what went comes back.
	assert!(place.root.join("drafts/other.md").exists());
	let save = list(&place.library, place.folder).remove(0);
	place
		.library
		.saves()
		.expect("the person's")
		.restore(&save)
		.expect("restores");
	assert_eq!(place.read("drafts/new.md"), "never committed\n");
	// A folder that it leaves empty goes too, unless the space holds the folder.
	let both = [new[0].clone(), "drafts/other.md".to_owned()];
	let remove = |place: &Place, paths: &[String]| {
		(place.library)
			.remove_in_folder(personal, place.folder, paths, true)
			.expect("removes")
	};
	assert_eq!(remove(&place, &both).kept.len(), 2);
	assert!(!place.root.join("drafts").exists());
	fs::create_dir(place.root.join("empty")).expect("makes a folder");
	place.commit(&Commit::new(Some("An empty folder")));
	place.write("empty/new.md", "never committed either\n");
	remove(&place, &["empty/new.md".to_owned()]);
	assert!(place.root.join("empty").exists());
}

#[test]
fn a_new_file_that_cannot_be_kept_stays() {
	let mut place = Place::new("new files that stay");
	let personal = place.library.personal_space();
	// A secret file, on a device that holds no secrets to seal it for.
	place.write(".env", "TOKEN=one\n");
	let removed = (place.library)
		.remove_in_folder(personal, place.folder, &[".env".to_owned()], true)
		.expect("tells");
	assert_eq!((removed.removed.len(), removed.kept.len()), (0, 0));
	assert_eq!(removed.skipped[0].0, ".env");
	assert_eq!(place.read(".env"), "TOKEN=one\n");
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
	pub(crate) fn purge_version(&mut self, content: &[u8]) {
		self.purge_version_of(("a.md", &CONTENT), content);
	}

	pub(crate) fn purge_version_of(&mut self, (path, field): (&str, &FieldName), content: &[u8]) {
		let personal = self.library.personal_space();
		let entity = (self.library.folder_entries(personal, self.folder))
			.expect("lists")
			.into_iter()
			.find(|entry| entry.path == path)
			.expect("is there")
			.entity;
		let values = [Value::content_of(Hash::of(content), content.len() as u64)];
		let rng = &mut self.rng;
		(self.library)
			.purge_values(personal, (entity, field), &values, now(), rng)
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

#[test]
fn checking_the_library_reads_the_saves_and_names_a_damaged_one() {
	let mut place = Place::new("saves checked");
	assert_eq!(
		place.library.verify(now()).expect("checks").saves.checked,
		0
	);
	place.write("a.md", "a, edited\n");
	// More than the database takes itself.
	let mut noise = vec![0; 2 << 20];
	place.rng.fill_bytes(&mut noise);
	fs::write(place.root.join("video"), noise).expect("writes");
	place.status();
	let report = place.library.verify(now()).expect("checks");
	assert!(report.is_sound(), "{report:?}");
	assert_eq!(report.saves.checked, 2);
	let file = (fs::read_dir(place.library.directory().join("saves")).expect("lists"))
		.next()
		.expect("a file")
		.expect("lists")
		.path();
	let mut sealed = fs::read(&file).expect("reads");
	sealed[1_000_000] ^= 1;
	fs::write(&file, sealed).expect("damages");
	let report = place.library.verify(now()).expect("checks");
	assert_eq!(report.problems(), 1);
	let damaged = &report.saves.damaged;
	assert_eq!(damaged[0].path, "video");
	place
		.library
		.saves()
		.expect("the person's")
		.delete(&[damaged[0].id])
		.expect("deletes");
	assert!(place.library.verify(now()).expect("checks").is_sound());
}

/// The save of a text, and the text of a diff without its two headers.
fn save_of(place: &Place, text: &str) -> Save {
	(list(&place.library, place.folder).into_iter())
		.find(|save| {
			let mut held = String::new();
			(place
				.library
				.saves()
				.expect("the person's")
				.open(save)
				.expect("opens"))
			.read_to_string(&mut held)
			.expect("reads");
			held == text
		})
		.expect("is kept")
}

fn hunks(diffs: &[FileDiff]) -> Vec<(&str, &Change, String)> {
	(diffs.iter())
		.map(|diff| {
			let patch = diff.patch.as_deref().unwrap_or_default();
			let lines = patch.lines().skip(3).collect::<Vec<_>>().join("\n");
			(diff.path.as_str(), &diff.change, lines)
		})
		.collect()
}

#[test]
fn a_save_comes_back_and_what_was_there_is_kept_first() {
	let mut place = Place::new("saves come back");
	place.write("a.md", "a, first\n");
	place.status();
	place.write("a.md", "a, second\n");
	place.status();
	place.write("a.md", "a, third\n");
	// The third was never looked at: bringing the first back keeps it.
	let first = save_of(&place, "a, first\n");
	let written = place
		.library
		.saves()
		.expect("the person's")
		.restore(&first)
		.expect("restores");
	assert_eq!(written.written, ["a.md"]);
	assert_eq!(written.aside, []);
	let third = save_of(&place, "a, third\n");
	assert_eq!(written.kept, [("a.md".to_owned(), third.id)]);
	assert_eq!(place.read("a.md"), "a, first\n");
	assert_eq!(place.status().changes.len(), 1);
	// Once more writes nothing, as the file holds it.
	let again = place
		.library
		.saves()
		.expect("the person's")
		.restore(&first)
		.expect("restores");
	assert_eq!((again.written.len(), again.kept.len()), (0, 0));
	place
		.library
		.saves()
		.expect("the person's")
		.restore(&third)
		.expect("restores");
	assert_eq!(place.read("a.md"), "a, third\n");
}

#[test]
fn a_save_comes_back_where_its_file_is_now() {
	let mut place = Place::new("saves of moved files");
	let personal = place.library.personal_space();
	place.write("a.md", "a, first\n");
	place.status();
	let first = save_of(&place, "a, first\n");
	place.write("a.md", "a, final\n");
	place.commit(&Commit::new(Some("Final")));
	fs::create_dir(place.root.join("docs")).expect("makes");
	fs::rename(place.root.join("a.md"), place.root.join("docs/plan.md")).expect("moves");
	place.commit(&Commit::new(Some("Moved")));
	assert_eq!(
		place
			.library
			.saves()
			.expect("the person's")
			.restore(&first)
			.expect("restores")
			.written,
		["docs/plan.md"]
	);
	assert_eq!(place.read("docs/plan.md"), "a, first\n");
	// A file that is gone comes back, with its folder.
	(place.library)
		.remove_in_folder(personal, place.folder, &["docs".to_owned()], true)
		.expect("removes");
	assert!(!place.root.join("docs").exists());
	place
		.library
		.saves()
		.expect("the person's")
		.restore(&first)
		.expect("restores");
	assert_eq!(place.read("docs/plan.md"), "a, first\n");
	// So does one that the space never had.
	place.write("new.md", "new\n");
	place.status();
	fs::remove_file(place.root.join("new.md")).expect("deletes");
	let new = save_of(&place, "new\n");
	place
		.library
		.saves()
		.expect("the person's")
		.restore(&new)
		.expect("restores");
	assert_eq!(place.read("new.md"), "new\n");
}

#[test]
fn saves_compare_with_each_other_and_with_the_copy() {
	let mut place = Place::new("saves compared");
	place.write("a.md", "one\n");
	place.status();
	place.write("a.md", "one\ntwo\n");
	place.status();
	place.write("new.md", "new\n");
	place.status();
	place.write("a.md", "one\ntwo\nthree\n");
	let (one, two) = (save_of(&place, "one\n"), save_of(&place, "one\ntwo\n"));
	let library = &place.library;
	let edited = Change::Edited;
	let to_copy = library
		.saves()
		.expect("the person's")
		.diff((&one, None), (false, 0))
		.expect("tells");
	let lines = "+two\n+three".to_owned();
	assert_eq!(hunks(&to_copy), [("a.md", &edited, lines)]);
	let between = library
		.saves()
		.expect("the person's")
		.diff((&one, Some(&two)), (false, 0))
		.expect("tells");
	assert_eq!(hunks(&between), [("a.md", &edited, "+two".to_owned())]);
	let same = library
		.saves()
		.expect("the person's")
		.diff((&two, Some(&two)), (false, 0));
	nibkeep_testkit::assert_empty!(same.expect("tells"));
	// What each changed: from the version, from the save before it, or from nothing.
	let changed = library
		.saves()
		.expect("the person's")
		.change(&one, (false, 0))
		.expect("tells");
	let lines = "-a.md\n+one".to_owned();
	assert_eq!(hunks(&changed), [("a.md", &edited, lines)]);
	let changed = library
		.saves()
		.expect("the person's")
		.change(&two, (false, 0))
		.expect("tells");
	assert_eq!(hunks(&changed), [("a.md", &edited, "+two".to_owned())]);
	let changed = library
		.saves()
		.expect("the person's")
		.change(&save_of(&place, "new\n"), (false, 0))
		.expect("tells");
	assert_eq!(
		hunks(&changed),
		[("new.md", &Change::New, "+new".to_owned())]
	);
}

#[test]
fn a_save_can_be_deleted_for_good() {
	let mut place = Place::new("saves deleted");
	for text in ["one\n", "one\nhunter2\n", "one\ntwo\n"] {
		place.write("a.md", text);
		place.status();
	}
	let goes = save_of(&place, "one\nhunter2\n");
	place
		.library
		.saves()
		.expect("the person's")
		.delete(&[goes.id])
		.expect("deletes");
	let kept = [("a.md", "one\ntwo\n", false), ("a.md", "one\n", false)];
	assert_eq!(place.saves(), expected(&kept));
	assert!(matches!(
		place.library.saves().expect("the person's").get(goes.id),
		Err(NodeError::NoSave(id)) if id == goes.id
	));
	assert!(
		place
			.library
			.saves()
			.expect("the person's")
			.delete(&[goes.id])
			.is_err()
	);
}

/// Not of another space, which it does not keep, nor of the personal one: what the person has
/// not committed is theirs alone.
#[test]
fn an_ai_client_gets_no_save() {
	let mut rng = TestRng::new("place saves of an AI client");
	let (_, mut library) = library("place saves of an AI client", &mut rng);
	let shared = library
		.create_space("Family", now(), &mut rng)
		.expect("makes a space");
	let mut places = Vec::new();
	for space in [library.personal_space(), shared] {
		let made = nibkeep_testkit::empty_directory(
			env!("CARGO_TARGET_TMPDIR"),
			&format!("place saves of an AI client, place {}", places.len()),
		);
		let root = resolved_path(&made).expect("resolves");
		write_aged(&root.join("a.md"), "a\n", 700);
		let folder = library
			.start_place(space, &root, Some("Start"), now() + 1_000, &mut rng)
			.expect("starts")
			.folder;
		write_aged(&root.join("diary.md"), "not for agents\n", 60);
		library.place_status(space, folder).expect("tells");
		assert_eq!(list_in(&library, space, folder).len(), 1);
		places.push((space, folder));
	}
	library.enable_ai_agents(&mut rng).expect("allows");
	library
		.act_as_ai_agent("a client", now() + 3_000, &mut rng)
		.expect("acts");
	// None is reached but through these, whatever else the library comes to do with them.
	let may_not = |error| matches!(error, NodeError::AiAgentMayNot(_));
	assert!(library.saves().map(drop).is_err_and(may_not));
	for (space, folder) in places {
		assert!((library.folder_diff(space, folder, None).map(drop)).is_err_and(may_not));
		let read = |_: &[String]| Vec::new();
		let copy = library.place_diff(space, folder, (false, 3), &read);
		assert!(copy.map(drop).is_err_and(may_not));
		let kept = library.keep_saves(space, folder, nibkeep_node::Keeping::new());
		assert!(kept.map(drop).is_err_and(may_not));
		let stages = library.place_stages(space, folder, "diary.md");
		assert!(stages.map(drop).is_err_and(may_not));
		let commit = nibkeep_node::Commit::new(None);
		let committed = library.commit_place(space, folder, &commit, now() + 4_000, &mut rng);
		assert!(committed.map(drop).is_err_and(may_not));
	}
	// Nor does a check of the library tell of them.
	let report = library.verify(now() + 5_000).expect("checks");
	assert_eq!(report.saves, nibkeep_node::SavesReport::default());
}
