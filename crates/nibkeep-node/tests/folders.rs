//! Folders kept by commits, on devices that commit apart: each is a thing of its own, so an
//! empty one is kept, renaming one is a single change whatever is in it, and a pull moves the
//! copy with all that is in it ([technical design: places by commits]).
//!
//! [technical design: places by commits]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#155-places-by-commits

use std::fs;

use crate::common::copies::{DESK, Devices, LAPTOP, THIRD, scratch};
use crate::common::{contents_with_length, link_in_place_of, placed, this_day, values};
use nibkeep_base::EntityId;
use nibkeep_model::Value;
use nibkeep_node::{
	Behind, Change, Commit, Dating, Edit, FolderPoint, InOpenFolder, Listed, MoveHistory,
	MoveSecrets, PlaceChange, Written, before_placing_at, declare_free_space,
};
use nibkeep_std::{FILE, PARENT_FOLDER};
use nibkeep_testkit::assert_empty;

const DOCS: [(&str, &[u8]); 4] = [
	("docs/a.md", b"a\n"),
	("docs/b.md", b"b\n"),
	("docs/old/c.md", b"c\n"),
	("notes.md", b"notes\n"),
];

fn change(path: &str, change: Change) -> PlaceChange {
	PlaceChange {
		path: path.to_owned(),
		change,
	}
}

fn moved(from: &str, to: &str) -> PlaceChange {
	let from = from.to_owned();
	change(to, Change::Moved { from })
}

fn pair(from: &str, to: &str) -> (String, String) {
	(from.to_owned(), to.to_owned())
}

#[test]
fn an_empty_folder_is_committed_and_made_on_the_other_devices() {
	let mut devices = Devices::new("empty folder", 2, &[("notes.md", b"notes\n")]);
	devices.make(LAPTOP, "drafts/2026");
	assert_eq!(
		devices.status(LAPTOP).changes,
		[change("drafts/2026/", Change::New)]
	);
	assert_eq!(devices.commit(LAPTOP).parts, 2);
	let library = &devices.libraries[LAPTOP];
	assert_eq!(contents_with_length(library, &[nibkeep_std::FILE]), 1);
	devices.assert_clean(LAPTOP);
	devices.sync_all();
	assert_eq!(devices.status(DESK).behind, ["drafts/2026/"]);
	assert_eq!(devices.update(DESK).written, ["drafts/2026/"]);
	assert!(devices.holds(DESK, "drafts/2026"));
	devices.assert_clean(DESK);
	// Deleted there, it goes here.
	devices.remove(DESK, "drafts");
	assert_eq!(
		devices.status(DESK).changes,
		[change("drafts/", Change::Deleted)]
	);
	assert_eq!(devices.commit(DESK).parts, 1);
	devices.sync_all();
	devices.update(LAPTOP);
	assert_eq!(devices.files(LAPTOP), ["notes.md"]);
	devices.assert_clean(LAPTOP);
}

#[test]
fn a_folder_that_holds_only_what_is_left_out_is_not_recorded() {
	let mut devices = Devices::new(
		"only left out",
		1,
		&[(".nibignore", b"*.tmp\n"), ("notes.md", b"notes\n")],
	);
	devices.write(LAPTOP, "cache/deep/x.tmp", b"x");
	assert_empty!(devices.status(LAPTOP).changes);
	assert_eq!(devices.commit(LAPTOP).revision, None);
	devices.write(LAPTOP, "cache/kept.md", b"kept\n");
	assert_eq!(devices.commit(LAPTOP).parts, 2);
	assert_eq!(
		devices.tree_paths(LAPTOP),
		[".nibignore", "cache/kept.md", "notes.md"]
	);
}

#[test]
fn renaming_a_folder_is_one_change_whatever_is_in_it() {
	let mut devices = Devices::new("renamed", 2, &DOCS);
	devices.rename(LAPTOP, "docs", "papers");
	assert_eq!(devices.status(LAPTOP).changes, [moved("docs/", "papers/")]);
	let committed = devices.commit(LAPTOP);
	assert_eq!(committed.parts, 1);
	assert_eq!(committed.changes, [moved("docs/", "papers/")]);
	devices.assert_clean(LAPTOP);
	devices.sync_all();
	// An edit there goes along, and so does what the folder's commits do not know.
	devices.write(DESK, "docs/a.md", b"a, edited\n");
	devices.write(DESK, "docs/new.md", b"new\n");
	let updated = devices.update(DESK);
	assert_eq!(updated.moved, [pair("docs/", "papers/")]);
	assert_empty!(updated.written);
	assert!(!devices.holds(DESK, "docs"));
	assert_eq!(devices.read(DESK, "papers/a.md"), "a, edited\n");
	assert_eq!(devices.read(DESK, "papers/old/c.md"), "c\n");
	let status = devices.status(DESK);
	assert_eq!(
		status.changes,
		[
			change("papers/a.md", Change::Edited),
			change("papers/new.md", Change::New)
		]
	);
	assert_empty!(status.behind);
	devices.commit(DESK);
	devices.sync_all();
	assert_eq!(
		devices.update(LAPTOP).written,
		["papers/a.md", "papers/new.md"]
	);
	devices.assert_clean(LAPTOP);
}

#[test]
#[cfg_attr(
	target_os = "android",
	ignore = "F2FS on phones gives a folder no number to know it by after such a move"
)]
fn a_folder_is_committed_alone_and_what_is_in_it_waits() {
	let mut devices = Devices::new("alone", 2, &DOCS);
	devices.make(LAPTOP, "drafts");
	devices.commit(LAPTOP);
	devices.sync_all();
	devices.update(DESK);
	devices.rename(LAPTOP, "docs", "papers");
	devices.rename(LAPTOP, "papers/old", "papers/older");
	devices.write(LAPTOP, "papers/a.md", b"a, edited\n");
	devices.write(LAPTOP, "papers/new.md", b"new\n");
	devices.remove(LAPTOP, "drafts");
	devices.make(LAPTOP, "empty");
	let alone = |folder: &str| Commit::new(None).with_folders_alone(vec![folder.to_owned()]);
	let committed = devices.try_commit(LAPTOP, &alone("papers/"));
	assert_eq!(
		committed.expect("commits").changes,
		[moved("docs/", "papers/")]
	);
	assert_eq!(
		devices.status(LAPTOP).changes,
		[
			change("drafts/", Change::Deleted),
			change("empty/", Change::New),
			change("papers/a.md", Change::Edited),
			change("papers/new.md", Change::New),
			moved("papers/old/", "papers/older/"),
		]
	);
	// Beside paths, and of a new and of a deleted folder.
	for (folder, expected) in [
		("drafts", change("drafts/", Change::Deleted)),
		("empty", change("empty/", Change::New)),
	] {
		let committed = devices.try_commit(LAPTOP, &alone(folder));
		assert_eq!(committed.expect("commits").changes, [expected]);
	}
	let beside = alone("papers/older").with_paths(vec!["papers/new.md".to_owned()]);
	let committed = devices.try_commit(LAPTOP, &beside).expect("commits");
	assert_eq!(
		committed.changes,
		[
			change("papers/new.md", Change::New),
			moved("papers/old/", "papers/older/"),
		]
	);
	devices.sync_all();
	devices.update(DESK);
	assert_eq!(devices.read(DESK, "papers/a.md"), "a\n");
	assert_eq!(devices.read(DESK, "papers/older/c.md"), "c\n");
	devices.commit(LAPTOP);
	devices.assert_clean(LAPTOP);
}

#[test]
#[cfg_attr(
	target_os = "android",
	ignore = "F2FS on phones gives a folder no number to know it by after such a move"
)]
fn what_is_in_a_renamed_folder_is_committed_and_the_new_name_waits() {
	let mut devices = Devices::new("name waits", 2, &DOCS);
	devices.rename(LAPTOP, "docs", "papers");
	devices.write(LAPTOP, "papers/a.md", b"a, edited\n");
	devices.write(LAPTOP, "papers/new.md", b"new\n");
	devices.remove(LAPTOP, "papers/old");
	let within = ["papers/a.md", "papers/new.md", "papers/old/c.md"].map(str::to_owned);
	devices
		.try_commit(LAPTOP, &Commit::new(None).with_paths(within.to_vec()))
		.expect("commits");
	assert_eq!(devices.status(LAPTOP).changes, [moved("docs/", "papers/")]);
	devices.sync_all();
	devices.update(DESK);
	assert_eq!(
		devices.tree_paths(DESK),
		["docs/a.md", "docs/b.md", "docs/new.md", "notes.md"]
	);
	assert_eq!(devices.read(DESK, "docs/a.md"), "a, edited\n");
	assert!(devices.is_file(DESK, "docs/new.md"));
	assert!(!devices.holds(DESK, "docs/old"));
}

#[test]
fn a_deleted_folder_goes_with_the_last_file_committed_of_it() {
	let mut devices = Devices::new("last file", 1, &DOCS);
	devices.make(LAPTOP, "docs/empty");
	devices.commit(LAPTOP);
	devices.remove(LAPTOP, "docs");
	let mut deletes = |path: &str| {
		let commit = Commit::new(None).with_paths(vec![path.to_owned()]);
		devices.try_commit(LAPTOP, &commit).expect("commits");
		devices.status(LAPTOP).changes
	};
	assert_eq!(
		deletes("docs/a.md"),
		[
			change("docs/b.md", Change::Deleted),
			change("docs/old/c.md", Change::Deleted)
		]
	);
	assert_eq!(
		deletes("docs/old/c.md"),
		[change("docs/b.md", Change::Deleted)]
	);
	assert_empty!(deletes("docs/b.md"));
	devices.assert_clean(LAPTOP);
}

#[test]
fn a_folder_renamed_on_one_device_takes_in_what_another_puts_into_it() {
	let mut devices = Devices::new("renamed and filled", 2, &DOCS);
	devices.rename(LAPTOP, "docs", "papers");
	devices.commit(LAPTOP);
	devices.write(DESK, "docs/new.md", b"new\n");
	devices.write(DESK, "docs/a.md", b"a, edited\n");
	devices.commit(DESK);
	devices.sync_all();
	for device in [LAPTOP, DESK] {
		assert_empty!(devices.update(device).conflicts);
		assert_eq!(devices.files(device), ["notes.md", "papers"]);
		assert_eq!(devices.read(device, "papers/new.md"), "new\n");
		assert_eq!(devices.read(device, "papers/a.md"), "a, edited\n");
		devices.assert_clean(device);
	}
}

#[test]
fn a_folder_moves_into_a_new_one_and_loses_and_gains_files_on_the_way() {
	moves_with_edits(&mut Devices::new("moved into a new one", 2, &DOCS));
}

#[test]
fn a_folder_that_moved_with_edits_is_told_where_the_disk_gives_no_numbers() {
	let mut devices = Devices::new("moved without numbers", 2, &DOCS);
	devices.forget_numbers(LAPTOP);
	moves_with_edits(&mut devices);
}

/// Moves a folder into a new one on the laptop, deletes a file of it and adds one, and commits
/// that as a move, which the desk follows.
fn moves_with_edits(devices: &mut Devices) {
	devices.rename(LAPTOP, "docs", "archive/2026/docs");
	devices.delete(LAPTOP, "archive/2026/docs/b.md");
	devices.write(LAPTOP, "archive/2026/docs/d.md", b"d\n");
	devices.rename(LAPTOP, "notes.md", "archive/notes.md");
	let expected = [
		moved("docs/", "archive/2026/docs/"),
		change("archive/2026/docs/b.md", Change::Deleted),
		change("archive/2026/docs/d.md", Change::New),
		moved("notes.md", "archive/notes.md"),
	];
	assert_eq!(devices.status(LAPTOP).changes, expected);
	// Two new folders, and a part for each change.
	assert_eq!(devices.commit(LAPTOP).parts, 6);
	devices.assert_clean(LAPTOP);
	devices.sync_all();
	devices.update(DESK);
	assert_eq!(devices.files(DESK), ["archive"]);
	assert_eq!(
		devices.tree_paths(DESK),
		[
			"archive/2026/docs/a.md",
			"archive/2026/docs/d.md",
			"archive/2026/docs/old/c.md",
			"archive/notes.md"
		]
	);
	assert!(!devices.holds(DESK, "archive/2026/docs/b.md"));
	assert_eq!(devices.read(DESK, "archive/2026/docs/d.md"), "d\n");
	devices.assert_clean(DESK);
}

#[test]
fn a_folder_with_little_of_another_is_no_move_of_it_where_the_disk_gives_no_numbers() {
	let devices = Devices::new("little of another", 1, &DOCS);
	devices.forget_numbers(LAPTOP);
	// A third of what was in the folder is in a new one.
	devices.rename(LAPTOP, "docs/a.md", "papers/a.md");
	devices.remove(LAPTOP, "docs");
	assert_eq!(
		devices.status(LAPTOP).changes,
		[
			change("docs/b.md", Change::Deleted),
			change("docs/old/c.md", Change::Deleted),
			moved("docs/a.md", "papers/a.md"),
		]
	);
	// Most of it is, among much that is new.
	devices.write(LAPTOP, "papers/b.md", b"b\n");
	for name in ["d.md", "e.md", "f.md"] {
		devices.write(LAPTOP, &format!("papers/{name}"), name.as_bytes());
	}
	let changes = devices.status(LAPTOP).changes;
	assert!(!changes.contains(&moved("docs/", "papers/")), "{changes:?}");
	assert!(changes.contains(&moved("docs/b.md", "papers/b.md")));
	// With two new files less, most of it is what the other held.
	devices.delete(LAPTOP, "papers/f.md");
	devices.delete(LAPTOP, "papers/e.md");
	let changes = devices.status(LAPTOP).changes;
	assert!(changes.contains(&moved("docs/", "papers/")), "{changes:?}");
}

#[test]
fn a_folder_renamed_in_case_alone_is_renamed_everywhere() {
	let mut devices = Devices::new("renamed in case", 2, &DOCS);
	devices.rename(LAPTOP, "docs", "Docs");
	assert_eq!(devices.status(LAPTOP).changes, [moved("docs/", "Docs/")]);
	devices.commit(LAPTOP);
	devices.sync_all();
	assert_eq!(devices.update(DESK).moved, [pair("docs/", "Docs/")]);
	assert_eq!(devices.files(DESK), ["Docs", "notes.md"]);
	devices.assert_clean(DESK);
	devices.assert_clean(LAPTOP);
}

#[test]
fn a_folder_deleted_with_all_that_is_in_it_is_one_change() {
	let mut devices = Devices::new("deleted whole", 2, &DOCS);
	devices.remove(LAPTOP, "docs");
	let expected = [
		change("docs/a.md", Change::Deleted),
		change("docs/b.md", Change::Deleted),
		change("docs/old/c.md", Change::Deleted),
	];
	assert_eq!(devices.status(LAPTOP).changes, expected);
	let committed = devices.commit(LAPTOP);
	assert_eq!(committed.parts, 1);
	assert_eq!(committed.changes, expected);
	assert_eq!(devices.tree_paths(LAPTOP), ["notes.md"]);
	devices.sync_all();
	// What the desk keeps there for itself stays, and its folder with it.
	devices.write(DESK, "docs/mine.md", b"mine\n");
	let updated = devices.update(DESK);
	assert_eq!(updated.deleted, ["docs/a.md", "docs/b.md", "docs/old/c.md"]);
	assert!(!devices.holds(DESK, "docs/old"));
	assert_eq!(devices.read(DESK, "docs/mine.md"), "mine\n");
	// Committed, it is in a folder again.
	devices.commit(DESK);
	devices.sync_all();
	devices.update(LAPTOP);
	assert_eq!(devices.read(LAPTOP, "docs/mine.md"), "mine\n");
	assert_eq!(devices.tree_paths(LAPTOP), ["docs/mine.md", "notes.md"]);
	devices.assert_clean(LAPTOP);
	devices.assert_clean(DESK);
}

#[test]
fn deleting_a_folder_leaves_what_the_person_has_not_seen_in_it() {
	let mut devices = Devices::new("deleted unseen", 2, &DOCS);
	devices.edit(DESK, "docs/unseen.md", b"unseen\n");
	devices.sync_all();
	// The laptop holds the desk's file, and has not pulled it.
	devices.remove(LAPTOP, "docs");
	assert_eq!(devices.status(LAPTOP).behind, ["docs/unseen.md"]);
	devices.commit(LAPTOP);
	assert_eq!(devices.tree_paths(LAPTOP), ["docs/unseen.md", "notes.md"]);
	assert_eq!(devices.update(LAPTOP).written, ["docs/unseen.md"]);
	devices.assert_clean(LAPTOP);
	devices.sync_all();
	assert_eq!(
		devices.update(DESK).deleted,
		["docs/a.md", "docs/b.md", "docs/old/c.md"]
	);
	assert_eq!(devices.read(DESK, "docs/unseen.md"), "unseen\n");
	devices.assert_clean(DESK);
}

#[test]
fn a_folder_deleted_on_one_device_stays_with_what_another_changed_in_it() {
	let mut devices = Devices::new("deleted apart", 2, &DOCS);
	devices.remove(LAPTOP, "docs");
	devices.commit(LAPTOP);
	devices.edit(DESK, "docs/old/c.md", b"c, edited\n");
	devices.sync_all();
	for device in [LAPTOP, DESK] {
		assert_empty!(devices.update(device).conflicts);
		assert_eq!(devices.read(device, "docs/old/c.md"), "c, edited\n");
		assert!(!devices.holds(device, "docs/a.md"));
		assert_eq!(devices.tree_paths(device), ["docs/old/c.md", "notes.md"]);
		devices.assert_clean(device);
	}
}

/// The names of what a library lists.
fn names(listed: Vec<Listed>) -> Vec<String> {
	(listed.into_iter())
		.map(|listed| listed.name.expect("a name"))
		.collect()
}

impl Devices {
	/// Asserts that a device lists these files, finds them by a word of their names, and
	/// counts them and the copies they need, and no others.
	fn assert_lists(&mut self, device: usize, files: &[&str]) {
		let at = self.tick();
		let library = &self.libraries[device];
		let personal = library.personal_space();
		let listed = library.entities(personal, Some(&FILE)).expect("lists");
		assert_eq!(names(listed), files);
		let mut found = library.search_first(personal, "md", 10, |_, _| Ok(true));
		let found = std::mem::take(&mut found.as_mut().expect("finds").listed);
		let mut found = names(found);
		found.sort();
		assert_eq!(found, files);
		let everything = library.entities(personal, None).expect("lists");
		let census = library.census(personal).expect("counts");
		assert_eq!(census.things, everything.len());
		assert_eq!(census.types[&FILE], files.len());
		let policies = library.check_policies(personal, at).expect("checks");
		let counted: usize = policies.policies.iter().map(|count| count.files).sum();
		assert_eq!(counted, files.len());
	}

	/// Deletes or restores something of a device's library, as an app does, outside a commit.
	fn change(&mut self, device: usize, entity: EntityId, edit: Edit) {
		let at = self.tick();
		let dating = Dating::today(at, 0).expect("a day");
		let library = &mut self.libraries[device];
		let personal = library.personal_space();
		library
			.edit_entity(personal, entity, vec![edit], &dating, at, &mut self.rng)
			.expect("edits");
	}

	fn is_deleted(&self, device: usize, entity: EntityId) -> bool {
		let library = &self.libraries[device];
		let view = library.entity(library.personal_space(), entity, this_day());
		view.expect("reads").expect("it is known").deleted
	}

	/// Checks what a device lists and counts as deleted, by name.
	fn assert_restorable(&self, device: usize, expected: &[&str]) {
		let library = &self.libraries[device];
		let personal = library.personal_space();
		assert_eq!(names(library.deleted(personal).expect("lists")), expected);
		let counted = library.census(personal).expect("counts").deleted;
		assert_eq!(counted, expected.len());
	}
}

#[test]
fn what_went_with_a_deleted_folder_is_in_no_list() {
	let mut devices = Devices::new("gone from lists", 2, &DOCS);
	devices.assert_lists(LAPTOP, &["a.md", "b.md", "c.md", "notes.md"]);
	let file = devices.entity(LAPTOP, "docs/old/c.md");
	devices.remove(LAPTOP, "docs");
	devices.commit(LAPTOP);
	devices.sync_all();
	for device in [LAPTOP, DESK] {
		devices.assert_lists(device, &["notes.md"]);
		assert!(devices.is_deleted(device, file));
		// The folder stands for all that went with it, among what can be restored.
		devices.assert_restorable(device, &["docs"]);
	}
	// It stays so for a library opened again, and until the folder is back.
	devices.reopen(LAPTOP);
	devices.assert_lists(LAPTOP, &["notes.md"]);
	let library = &devices.libraries[LAPTOP];
	let docs = library.deleted(library.personal_space()).expect("lists")[0].id;
	devices.change(LAPTOP, docs, Edit::Restore);
	devices.sync_all();
	for device in [LAPTOP, DESK] {
		devices.assert_lists(device, &["a.md", "b.md", "c.md", "notes.md"]);
		assert!(!devices.is_deleted(device, file));
		assert_eq!(devices.tree_paths(device).len(), DOCS.len());
	}
}

#[test]
fn a_file_changed_apart_from_its_deletion_is_listed_until_it_is_deleted_again() {
	let files = [&DOCS[..], &[("kept.md", b"kept\n")]].concat();
	let mut devices = Devices::new("listed, changed apart", 2, &files);
	let (notes, a) = (
		devices.entity(LAPTOP, "notes.md"),
		devices.entity(LAPTOP, "docs/a.md"),
	);
	devices.remove(LAPTOP, "docs");
	devices.delete(LAPTOP, "notes.md");
	devices.commit(LAPTOP);
	devices.write(DESK, "docs/a.md", b"a, edited\n");
	devices.edit(DESK, "notes.md", b"notes, edited\n");
	devices.sync_all();
	for device in [LAPTOP, DESK] {
		devices.assert_lists(device, &["a.md", "kept.md", "notes.md"]);
		assert!(!devices.is_deleted(device, notes));
		assert!(!devices.is_deleted(device, a));
	}
	devices.change(LAPTOP, notes, Edit::Delete);
	devices.change(DESK, a, Edit::Delete);
	devices.sync_all();
	for device in [LAPTOP, DESK] {
		devices.assert_lists(device, &["kept.md"]);
		devices.update(device);
		assert_eq!(devices.tree_paths(device), ["kept.md"]);
		assert_eq!(devices.files(device), ["kept.md"]);
		devices.assert_clean(device);
	}
}

#[test]
fn what_went_with_a_folder_is_restored_by_itself() {
	let mut devices = Devices::new("restored by itself", 2, &DOCS);
	let (a, b) = (
		devices.entity(LAPTOP, "docs/a.md"),
		devices.entity(LAPTOP, "docs/b.md"),
	);
	let c = devices.entity(LAPTOP, "docs/old/c.md");
	let library = &devices.libraries[LAPTOP];
	let held = values(library, c, &PARENT_FOLDER);
	let old = held[0].as_reference().expect("a folder");
	// One is deleted by itself before the folder is.
	devices.delete(LAPTOP, "docs/b.md");
	devices.commit(LAPTOP);
	devices.remove(LAPTOP, "docs");
	devices.commit(LAPTOP);
	devices.sync_all();
	devices.update(DESK);
	assert_eq!(devices.files(DESK), ["notes.md"]);
	devices.assert_restorable(DESK, &["b.md", "docs"]);
	// The folders on its way are back with it, and nothing else that was in them, which can be
	// restored by itself from then on.
	for (entity, paths, left) in [
		(b, &["docs/b.md", "notes.md"][..], &["a.md", "old"][..]),
		(old, &["docs/b.md", "docs/old/c.md", "notes.md"], &["a.md"]),
		(
			a,
			&["docs/a.md", "docs/b.md", "docs/old/c.md", "notes.md"],
			&[],
		),
	] {
		devices.change(LAPTOP, entity, Edit::Restore);
		devices.sync_all();
		for device in [LAPTOP, DESK] {
			assert!(!devices.is_deleted(device, entity));
			devices.assert_restorable(device, left);
			devices.update(device);
			assert_eq!(devices.tree_paths(device), paths);
			for path in paths {
				assert!(devices.is_file(device, path), "{path}");
			}
			devices.assert_clean(device);
		}
	}
	devices.assert_lists(DESK, &["a.md", "b.md", "c.md", "notes.md"]);
}

#[test]
fn a_file_added_again_after_its_folder_went_is_a_new_one() {
	let mut rng = nibkeep_testkit::TestRng::new("added again");
	let (_, mut library) = crate::common::library("added again", &mut rng);
	let personal = library.personal_space();
	let files = nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), "added again, files");
	let path = files.join("ticket.txt");
	fs::write(&path, b"seat 12\n").expect("writes");
	let now = crate::common::now();
	let added = library.add_file(personal, &path, now, &mut rng);
	let ticket = added.expect("adds").file;
	let (trips, _) = library
		.folder_named(personal, ("Trips", None), None, now, &mut rng)
		.expect("makes a folder");
	let dating = Dating::today(now, 0).expect("a day");
	let home = Edit::Set(PARENT_FOLDER, vec![Value::Reference(trips)]);
	for (entity, edit) in [(ticket, home), (trips, Edit::Delete)] {
		library
			.edit_entity(personal, entity, vec![edit], &dating, now, &mut rng)
			.expect("edits");
	}
	let again = library.add_file(personal, &path, now + 1_000, &mut rng);
	let again = again.expect("adds");
	assert!(!again.known);
	assert_ne!(again.file, ticket);
	let (made, new) = library
		.folder_named(personal, ("Trips", None), None, now, &mut rng)
		.expect("makes another");
	assert!(new);
	assert_ne!(made, trips);
}

#[test]
fn a_folder_deleted_and_not_committed_comes_back_with_an_edit_from_elsewhere() {
	let mut devices = Devices::new("deleted, not committed", 2, &DOCS);
	devices.edit(LAPTOP, "docs/a.md", b"a, edited\n");
	devices.sync_all();
	devices.remove(DESK, "docs");
	assert_eq!(devices.update(DESK).written, ["docs/a.md"]);
	assert_eq!(devices.read(DESK, "docs/a.md"), "a, edited\n");
	assert_eq!(
		devices.status(DESK).changes,
		[
			change("docs/b.md", Change::Deleted),
			change("docs/old/c.md", Change::Deleted)
		]
	);
	devices.commit(DESK);
	devices.assert_clean(DESK);
	assert_eq!(devices.tree_paths(DESK), ["docs/a.md", "notes.md"]);
}

#[test]
fn folders_of_one_name_made_apart_are_one_and_move_as_one() {
	let mut devices = Devices::new("made apart", 3, &[("notes.md", b"notes\n")]);
	devices.edit(LAPTOP, "docs/a.md", b"a\n");
	devices.edit(DESK, "docs/b.md", b"b\n");
	devices.sync_all();
	for device in [LAPTOP, DESK, THIRD] {
		assert_empty!(devices.update(device).conflicts);
		assert_eq!(
			devices.tree_paths(device),
			["docs/a.md", "docs/b.md", "notes.md"]
		);
		assert_eq!(devices.read(device, "docs/a.md"), "a\n");
		assert_eq!(devices.read(device, "docs/b.md"), "b\n");
		devices.assert_clean(device);
	}
	// Two folders are behind the one shown, so its move is two changes.
	devices.rename(THIRD, "docs", "papers");
	let committed = devices.commit(THIRD);
	assert_eq!(committed.changes, [moved("docs/", "papers/")]);
	assert_eq!(committed.parts, 2);
	devices.sync_all();
	for device in [LAPTOP, DESK, THIRD] {
		devices.update(device);
		assert_eq!(devices.files(device), ["notes.md", "papers"]);
		devices.assert_clean(device);
	}
}

#[test]
fn folders_that_change_places_do_so_on_the_other_devices() {
	let files: [(&str, &[u8]); 4] = [
		("a/one.md", b"one\n"),
		("b/two.md", b"two\n"),
		("c/three.md", b"three\n"),
		("notes.md", b"notes\n"),
	];
	let mut devices = Devices::new("changed places", 2, &files);
	// a and b swap, and c goes into b.
	devices.rename(LAPTOP, "a", "x");
	devices.rename(LAPTOP, "b", "a");
	devices.rename(LAPTOP, "x", "b");
	devices.rename(LAPTOP, "c", "b/c");
	devices.commit(LAPTOP);
	devices.assert_clean(LAPTOP);
	devices.sync_all();
	devices.write(DESK, "a/one.md", b"one, edited\n");
	let updated = devices.update(DESK);
	assert_empty!(updated.skipped);
	assert_eq!(devices.files(DESK), ["a", "b", "notes.md"]);
	assert_eq!(devices.read(DESK, "a/two.md"), "two\n");
	assert_eq!(devices.read(DESK, "b/one.md"), "one, edited\n");
	assert_eq!(devices.read(DESK, "b/c/three.md"), "three\n");
	assert_eq!(
		devices.status(DESK).changes,
		[change("b/one.md", Change::Edited)]
	);
	// And a chain: one takes the name that another leaves.
	devices.commit(DESK);
	devices.rename(DESK, "a", "z");
	devices.rename(DESK, "b", "a");
	devices.commit(DESK);
	devices.sync_all();
	devices.update(LAPTOP);
	assert_eq!(devices.files(LAPTOP), ["a", "notes.md", "z"]);
	assert_eq!(devices.read(LAPTOP, "a/one.md"), "one, edited\n");
	assert_eq!(devices.read(LAPTOP, "z/two.md"), "two\n");
	devices.assert_clean(LAPTOP);
}

#[test]
fn a_folder_moves_onto_nothing_and_waits_until_its_place_is_free() {
	let mut devices = Devices::new("place taken", 2, &DOCS);
	devices.rename(LAPTOP, "docs", "papers");
	devices.commit(LAPTOP);
	devices.sync_all();
	devices.write(DESK, "papers", b"a file of the desk's\n");
	let updated = devices.update(DESK);
	assert_empty!(updated.moved);
	assert_eq!(updated.skipped.len(), 1, "{updated:?}");
	assert_eq!(devices.read(DESK, "papers"), "a file of the desk's\n");
	assert_eq!(devices.read(DESK, "docs/a.md"), "a\n");
	// What waits looks like no change made here.
	devices.delete(DESK, "papers");
	assert_empty!(devices.status(DESK).changes);
	assert_eq!(devices.update(DESK).moved, [pair("docs/", "papers/")]);
	devices.assert_clean(DESK);
}

/// Windows renames no folder while a program has a file in it open; other systems do.
#[test]
fn a_folder_with_an_open_file_moves_once_it_can() {
	let mut devices = Devices::new("open file", 2, &DOCS);
	devices.rename(LAPTOP, "docs", "papers");
	devices.write(LAPTOP, "papers/b.md", b"b, edited\n");
	devices.commit(LAPTOP);
	devices.sync_all();
	let open = std::fs::File::open(devices.roots[DESK].join("docs/old/c.md")).expect("opens");
	let updated = devices.update(DESK);
	let status = devices.status(DESK);
	assert_empty!(status.changes);
	if updated.moved.is_empty() {
		assert!(!updated.skipped.is_empty(), "{updated:?}");
		assert!(!status.behind.is_empty(), "{status:?}");
	}
	drop(open);
	devices.update(DESK);
	assert_eq!(devices.files(DESK), ["notes.md", "papers"]);
	assert_eq!(devices.read(DESK, "papers/b.md"), "b, edited\n");
	assert_eq!(devices.read(DESK, "papers/old/c.md"), "c\n");
	devices.assert_clean(DESK);
}

#[test]
fn a_folder_moved_here_and_not_committed_stays_where_the_person_put_it() {
	moves_on_both(&mut Devices::new("moved on both", 2, &DOCS));
}

#[test]
fn a_folder_moved_on_both_stays_where_it_was_put_where_the_disks_give_no_numbers() {
	let mut devices = Devices::new("moved on both without numbers", 2, &DOCS);
	devices.forget_numbers(LAPTOP);
	devices.forget_numbers(DESK);
	moves_on_both(&mut devices);
}

/// Moves a folder on the laptop, with an edit, and elsewhere on the desk, whose move stays.
fn moves_on_both(devices: &mut Devices) {
	devices.rename(LAPTOP, "docs", "papers");
	devices.edit(LAPTOP, "papers/a.md", b"a, edited\n");
	devices.sync_all();
	devices.rename(DESK, "docs", "mine");
	let updated = devices.update(DESK);
	assert_empty!(updated.conflicts);
	assert_eq!(devices.files(DESK), ["mine", "notes.md"]);
	assert_eq!(devices.read(DESK, "mine/a.md"), "a, edited\n");
	assert_eq!(devices.status(DESK).changes, [moved("papers/", "mine/")]);
	devices.commit(DESK);
	devices.sync_all();
	assert_eq!(devices.update(LAPTOP).moved, [pair("papers/", "mine/")]);
	devices.assert_clean(LAPTOP);
	devices.assert_clean(DESK);
}

#[test]
fn a_pull_cut_short_among_folders_leaves_nothing_that_looks_changed_here() {
	let mut devices = Devices::new("cut short", 4, &DOCS);
	devices.rename(LAPTOP, "docs", "papers");
	devices.rename(LAPTOP, "notes.md", "papers/old/notes.md");
	devices.write(LAPTOP, "papers/a.md", b"a, edited\n");
	devices.write(LAPTOP, "new/d.md", b"d\n");
	devices.commit(LAPTOP);
	devices.sync_all();
	for (written, copy) in [DESK, THIRD, 3].into_iter().enumerate() {
		let library = &devices.libraries[copy];
		library
			.update_place_cut_after(library.personal_space(), devices.folder, written)
			.expect("pulls in part");
		devices.reopen(copy);
		assert_empty!(devices.status(copy).changes);
		devices.update(copy);
		assert_eq!(devices.files(copy), ["new", "papers"]);
		assert_eq!(devices.read(copy, "papers/a.md"), "a, edited\n");
		assert_eq!(devices.read(copy, "papers/old/notes.md"), "notes\n");
		assert_eq!(devices.read(copy, "new/d.md"), "d\n");
		devices.assert_clean(copy);
	}
}

/// The name under which a move puts a copy aside while others are moved.
fn aside(name: &str) -> String {
	let mut hasher = blake3::Hasher::new();
	hasher.update(b"moved aside\0");
	hasher.update(name.as_bytes());
	format!(".nib-tree-{}", &hasher.finalize().to_hex()[..16])
}

#[test]
fn a_copy_that_a_pull_cut_short_left_aside_goes_to_a_place_that_is_free() {
	let files: [(&str, &[u8]); 2] = [("a.md", b"a\n"), ("docs/b.md", b"b\n")];
	let mut devices = Devices::new("left aside", 4, &files);
	devices.rename(LAPTOP, "a.md", "docs/a.md");
	devices.commit(LAPTOP);
	devices.sync_all();
	for device in [DESK, THIRD, 3] {
		devices.rename(device, "a.md", &aside("a.md"));
	}
	// Its own place is free: it goes back, and the pull moves it on.
	assert_empty!(devices.status(DESK).changes);
	assert_eq!(devices.read(DESK, "a.md"), "a\n");
	assert_eq!(devices.update(DESK).moved, [pair("a.md", "docs/a.md")]);
	devices.assert_clean(DESK);
	// Something came there since: it goes on to the place that the space has for it.
	devices.write(THIRD, "a.md", b"another\n");
	let status = devices.status(THIRD);
	assert_eq!(status.changes, [change("a.md", Change::New)]);
	assert_empty!(status.behind);
	assert_eq!(devices.read(THIRD, "docs/a.md"), "a\n");
	devices.commit(THIRD);
	devices.update(THIRD);
	devices.assert_clean(THIRD);
	// Both are taken: it stays where it is, and the status names it, until one is free.
	devices.write(3, "a.md", b"another\n");
	devices.write(3, "docs/a.md", b"a third\n");
	let named: Vec<String> = (devices.status(3).skipped.into_iter())
		.map(|(path, _)| path)
		.collect();
	assert_eq!(named, ["a.md"]);
	assert!(devices.holds(3, &aside("a.md")));
	devices.delete(3, "docs/a.md");
	assert_empty!(devices.status(3).skipped);
	assert_eq!(devices.read(3, "docs/a.md"), "a\n");
	assert!(!devices.holds(3, &aside("a.md")));
}

#[test]
fn a_copy_left_aside_goes_on_through_no_link_that_comes_on_its_way_meanwhile() {
	let mut devices = Devices::new("left aside relinked", 2, &[("a.md", b"a\n")]);
	devices.rename(LAPTOP, "a.md", "new/a.md");
	devices.commit(LAPTOP);
	devices.sync_all();
	// Its own place is taken, and the one that the space has for it is in a folder.
	devices.rename(DESK, "a.md", &aside("a.md"));
	devices.write(DESK, "a.md", b"another\n");
	devices.make(DESK, "new");
	let outside = scratch("left aside relinked, outside");
	let (at, to) = (devices.roots[DESK].join("new"), outside.clone());
	before_placing_at(&at.join("a.md"), move || link_in_place_of(&at, &to));
	let skipped = devices.status(DESK).skipped;
	assert!(fs::symlink_metadata(devices.roots[DESK].join("new")).is_ok_and(|at| !at.is_dir()));
	assert_eq!(fs::read_dir(&outside).expect("lists").count(), 0);
	assert_eq!(devices.read(DESK, &aside("a.md")), "a\n");
	let skipped: Vec<String> = skipped.into_iter().map(|(path, _)| path).collect();
	assert_eq!(skipped, ["a.md"]);
}

#[test]
fn a_folder_with_a_secret_file_moves_only_once_agreed() {
	let files: [(&str, &[u8]); 2] = [("deploy/.env", b"TOKEN=1\n"), ("notes.md", b"notes\n")];
	let mut devices = Devices::with_secrets("secret folder", 2, &files);
	devices.rename(LAPTOP, "deploy", "public");
	devices.commit(LAPTOP);
	devices.sync_all();
	let updated = devices.update(DESK);
	assert_eq!(updated.held, ["deploy/ -> public/"]);
	assert_empty!(updated.moved);
	assert_eq!(devices.read(DESK, "deploy/.env"), "TOKEN=1\n");
	assert_empty!(devices.status(DESK).changes);
	let library = &devices.libraries[DESK];
	let updated = library
		.update_place_agreeing(library.personal_space(), devices.folder)
		.expect("pulls");
	assert_eq!(updated.moved, [pair("deploy/", "public/")]);
	assert_eq!(devices.read(DESK, "public/.env"), "TOKEN=1\n");
	assert!(!devices.holds(DESK, "deploy"));
	devices.assert_clean(DESK);
}

#[test]
fn the_log_and_the_diff_tell_of_a_folder_once() {
	let mut devices = Devices::new("log of folders", 1, &DOCS);
	devices.rename(LAPTOP, "docs", "papers");
	devices.make(LAPTOP, "empty");
	let revision = devices.commit(LAPTOP).revision.expect("a revision");
	let library = &devices.libraries[LAPTOP];
	let personal = library.personal_space();
	let log = library
		.folder_log(personal, devices.folder, None)
		.expect("reads");
	let expected = [change("empty/", Change::New), moved("docs/", "papers/")];
	assert_eq!(log[0].changes, expected);
	assert_eq!(log[0].revision, Some(revision));
	let diffs = library
		.revision_diff(personal, revision, false)
		.expect("diffs")
		.expect("a revision");
	let told: Vec<PlaceChange> = diffs
		.into_iter()
		.map(|diff| change(&diff.path, diff.change))
		.collect();
	assert_eq!(told, expected);
	// The log of a file follows it through the folder's move.
	let of_file = library
		.folder_log(personal, devices.folder, Some("papers/a.md"))
		.expect("reads");
	assert_eq!(of_file.len(), 2);
}

#[test]
fn reverting_a_folder_s_move_puts_it_back_with_what_is_in_it_now() {
	let mut devices = Devices::new("revert a move", 1, &DOCS);
	devices.rename(LAPTOP, "docs", "papers");
	devices.make(LAPTOP, "empty");
	let revision = devices.commit(LAPTOP).revision.expect("a revision");
	devices.edit(LAPTOP, "papers/a.md", b"a, edited\n");
	let library = &devices.libraries[LAPTOP];
	let reverted = library
		.revert_in_folder(library.personal_space(), devices.folder, revision)
		.expect("reverts");
	assert_eq!(reverted.moved, [pair("papers/", "docs/")]);
	assert_empty!(reverted.conflicts);
	assert_eq!(devices.files(LAPTOP), ["docs", "notes.md"]);
	assert_eq!(devices.read(LAPTOP, "docs/a.md"), "a, edited\n");
	assert_eq!(
		devices.status(LAPTOP).changes,
		[moved("papers/", "docs/"), change("empty/", Change::Deleted)]
	);
	devices.commit(LAPTOP);
	devices.assert_clean(LAPTOP);
}

#[test]
fn removing_and_restoring_files_takes_away_and_makes_their_folders() {
	let mut devices = Devices::new("remove and restore", 1, &DOCS);
	let before = devices.first_commit();
	let library = &devices.libraries[LAPTOP];
	let personal = library.personal_space();
	library
		.remove_in_folder(personal, devices.folder, &["docs/old".to_owned()], false)
		.expect("removes");
	assert!(!devices.holds(LAPTOP, "docs/old"));
	assert_eq!(
		devices.status(LAPTOP).changes,
		[change("docs/old/c.md", Change::Deleted)]
	);
	devices.commit(LAPTOP);
	devices.assert_clean(LAPTOP);
	devices.restore(LAPTOP, "docs/old", FolderPoint::Revision(before));
	assert_eq!(devices.read(LAPTOP, "docs/old/c.md"), "c\n");
	devices.commit(LAPTOP);
	devices.assert_clean(LAPTOP);
	assert_eq!(
		devices.tree_paths(LAPTOP),
		["docs/a.md", "docs/b.md", "docs/old/c.md", "notes.md"]
	);
}

/// What a restore of a path as the space has it did on the laptop.
fn restored(devices: &Devices, path: &str) -> Written {
	let library = &devices.libraries[LAPTOP];
	library
		.restore_in_folder(
			library.personal_space(),
			devices.folder,
			path,
			FolderPoint::Now,
		)
		.expect("restores")
}

#[test]
#[cfg_attr(
	target_os = "android",
	ignore = "F2FS on phones gives a folder no number to know it by after such a move"
)]
fn restoring_a_folder_renamed_here_brings_it_back_with_what_is_in_it() {
	let mut devices = Devices::new("restore renamed", 1, &DOCS);
	devices.rename(LAPTOP, "docs", "papers");
	devices.rename(LAPTOP, "papers/old", "papers/older");
	devices.write(LAPTOP, "papers/a.md", b"a, edited\n");
	devices.write(LAPTOP, "papers/new.md", b"new\n");
	let back = restored(&devices, "docs");
	assert_eq!(
		back.moved,
		[pair("papers/", "docs/"), pair("docs/older/", "docs/old/")]
	);
	// Its files are as the space has them, with the edits kept, and what is new stays.
	assert_eq!(back.written, ["docs/a.md"]);
	assert_eq!(devices.read(LAPTOP, "docs/a.md"), "a\n");
	assert_eq!(back.kept.len(), 1);
	assert_eq!(back.kept[0].0, "docs/a.md");
	assert!(!devices.holds(LAPTOP, "papers"));
	assert_eq!(
		devices.status(LAPTOP).changes,
		[change("docs/new.md", Change::New)]
	);
	devices.commit(LAPTOP);
	devices.assert_clean(LAPTOP);
}

#[test]
fn restoring_a_renamed_folder_by_its_name_here_leaves_it_there() {
	let devices = Devices::new("restore by name here", 1, &DOCS);
	devices.rename(LAPTOP, "docs", "papers");
	devices.write(LAPTOP, "papers/a.md", b"a, edited\n");
	// With no room for a save, the edits are set aside.
	declare_free_space(devices.libraries[LAPTOP].directory(), Some(0));
	let written = restored(&devices, "papers");
	declare_free_space(devices.libraries[LAPTOP].directory(), None);
	assert_eq!(written.written, ["papers/a.md"]);
	assert_empty!(written.moved);
	assert_eq!(devices.status(LAPTOP).changes, [moved("docs/", "papers/")]);
	// The edits set aside go along with the folder, and stay out of commits.
	devices.rename(LAPTOP, "papers", "articles");
	assert_eq!(
		devices.status(LAPTOP).changes,
		[moved("docs/", "articles/")]
	);
	// The whole copy, as the space has it, has the folder back.
	assert_eq!(restored(&devices, "").moved, [pair("articles/", "docs/")]);
	assert_empty!(devices.status(LAPTOP).changes);
	assert_eq!(devices.read(LAPTOP, "docs/a.md.orig"), "a, edited\n");
}

#[test]
fn a_renamed_folder_stays_where_something_took_its_place() {
	let devices = Devices::new("restore, taken", 1, &DOCS);
	devices.rename(LAPTOP, "docs", "papers");
	devices.write(LAPTOP, "docs", b"a file\n");
	let written = restored(&devices, "docs");
	assert_empty!(written.moved);
	assert!(
		written.skipped.iter().any(|(path, _)| path == "papers/"),
		"{written:?}"
	);
	assert_eq!(devices.read(LAPTOP, "docs"), "a file\n");
	assert_eq!(devices.read(LAPTOP, "papers/a.md"), "a\n");
}

#[test]
#[cfg_attr(
	target_os = "android",
	ignore = "F2FS on phones gives a folder no number to know it by after such a move"
)]
fn a_status_lists_the_folders_that_are_empty_and_did_not_change() {
	let mut devices = Devices::new("empty and clean", 1, &DOCS);
	for folder in ["empty/inner", "left", "docs/none"] {
		fs::create_dir_all(devices.roots[LAPTOP].join(folder)).expect("makes a folder");
	}
	devices.commit(LAPTOP);
	devices.write(LAPTOP, "left/build.log", b"log\n");
	devices.write(LAPTOP, ".nibignore", b"*.log\n");
	fs::create_dir(devices.roots[LAPTOP].join("new")).expect("makes a folder");
	let status = devices.status(LAPTOP);
	assert_eq!(
		status.clean,
		[
			"docs/a.md",
			"docs/b.md",
			"docs/none/",
			"docs/old/c.md",
			"empty/inner/",
			"left/",
			"notes.md"
		]
	);
	assert_eq!(
		status.changes,
		[
			change(".nibignore", Change::New),
			change("new/", Change::New)
		]
	);
	// One that moved is a change, and those in it went along.
	devices.rename(LAPTOP, "empty", "hollow");
	devices.rename(LAPTOP, "left", "right");
	let clean = devices.status(LAPTOP).clean;
	assert!(clean.contains(&"hollow/inner/".to_owned()), "{clean:?}");
	assert!(!clean.contains(&"right/".to_owned()), "{clean:?}");
}

#[test]
fn a_file_named_as_a_folder_is_named_and_kept() {
	let mut devices = Devices::new("file and folder", 2, &[("notes.md", b"notes\n")]);
	devices.edit(LAPTOP, "docs", b"a file\n");
	devices.edit(DESK, "docs/a.md", b"a\n");
	devices.sync_all();
	// The folder goes before the file, which the space keeps, and which every device names.
	for device in [LAPTOP, DESK] {
		devices.update(device);
		assert_eq!(devices.files(device), ["docs", "notes.md"]);
		assert_eq!(devices.read(device, "docs/a.md"), "a\n");
		let skipped = devices.status(device).skipped;
		let named: Vec<&String> = skipped.iter().map(|(path, _)| path).collect();
		assert_eq!(named, ["docs"]);
		assert_empty!(devices.status(device).changes);
	}
	// Once the folder has another name, the file is written.
	devices.rename(DESK, "docs", "papers");
	devices.commit(DESK);
	devices.sync_all();
	for device in [LAPTOP, DESK] {
		devices.update(device);
		assert_eq!(devices.read(device, "docs"), "a file\n");
		assert_eq!(devices.read(device, "papers/a.md"), "a\n");
		devices.assert_clean(device);
	}
}

#[test]
fn what_moved_to_another_space_is_no_longer_in_its_folder() {
	let mut devices = Devices::new("moved to a space", 1, &[("notes.md", b"notes\n")]);
	let at = devices.tick();
	let library = &mut devices.libraries[LAPTOP];
	let personal = library.personal_space();
	let top = nibkeep_files::top(personal);
	let folder = crate::common::make_folder(library, (top, "photos"), at, &mut devices.rng);
	let [home, name] = placed(folder, "hut.txt");
	let file = library
		.create_entity(
			personal,
			&[nibkeep_std::FILE],
			vec![home, name],
			at,
			&mut devices.rng,
		)
		.expect("makes a file");
	assert_eq!(
		values(library, file, &PARENT_FOLDER),
		[Value::Reference(folder)]
	);
	let shared = library
		.create_space("Family", at, &mut devices.rng)
		.expect("makes a space");
	let paths = |devices: &Devices, folder| -> Vec<String> {
		let library = &devices.libraries[LAPTOP];
		let entries = library.folder_entries(personal, folder).expect("reads");
		entries.into_iter().map(|entry| entry.path).collect()
	};
	// What a window shows of a folder: the names in it, and how much is in its folders.
	let shown = |devices: &Devices, folder| -> Vec<(String, usize)> {
		let library = &devices.libraries[LAPTOP];
		let open = library.open_folder(personal, folder).expect("opens");
		let held = |thing: &InOpenFolder| (thing.name.clone(), thing.inside.values().sum());
		open.things.iter().map(held).collect()
	};
	assert_eq!(paths(&devices, folder), ["hut.txt"]);
	assert_eq!(shown(&devices, folder), [("hut.txt".to_owned(), 0)]);
	assert!(shown(&devices, top).contains(&("photos".to_owned(), 1)));
	let library = &mut devices.libraries[LAPTOP];
	library
		.move_entity(
			personal,
			file,
			shared,
			MoveHistory::Bring,
			Behind::Keep,
			MoveSecrets::Bring,
			at,
			&mut devices.rng,
		)
		.expect("moves it");
	assert_empty!(paths(&devices, folder));
	assert_empty!(shown(&devices, folder));
	assert!(shown(&devices, top).contains(&("photos".to_owned(), 0)));

	// A folder goes with all that is in it, and its path leads to where it is now.
	let library = &mut devices.libraries[LAPTOP];
	library
		.move_entity(
			personal,
			folder,
			shared,
			MoveHistory::Bring,
			Behind::Keep,
			MoveSecrets::Bring,
			at,
			&mut devices.rng,
		)
		.expect("moves it");
	let names = |devices: &Devices| shown(devices, top).into_iter().map(|(name, _)| name);
	assert!(!names(&devices).any(|name| name == "photos"));
	let library = &devices.libraries[LAPTOP];
	let (space, _) = library.locate_folder("photos").expect("finds one");
	assert_eq!(space, shared);
}
