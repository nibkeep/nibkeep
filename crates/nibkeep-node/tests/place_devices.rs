//! Folders on several devices: a folder written on a device that joined the library, and
//! `update`, which brings a copy to the space as other devices left it, with competing values
//! written out: text merged three ways, anything else side by side ([technical design: places by commits]).
//!
//! [technical design: places by commits]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#155-places-by-commits

use crate::common;

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::common::copies::edit_unseen;
use crate::common::{library, now, sync_in_memory};
use nibkeep_base::EntityId;
use nibkeep_node::{
	Change, Commit, FolderPoint, Library, NodeError, PairingCode, Written, before_placing_at,
	resolved_path,
};
use nibkeep_testkit::TestRng;

/// A folder of its own, as the file system resolves it.
fn scratch(name: &str) -> PathBuf {
	let made = nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), name);
	resolved_path(&made).expect("resolves")
}

/// A new folder's place, where nothing is yet.
fn new_folder(name: &str) -> PathBuf {
	let made = scratch(name);
	fs::remove_dir(&made).expect("removes");
	made
}

/// Writes a file and makes it look written an hour ago.
fn write(root: &Path, path: &str, content: &[u8]) {
	let path = root.join(path);
	fs::create_dir_all(path.parent().expect("a folder")).expect("makes folders");
	fs::write(&path, content).expect("writes");
	age(&path, 3_600);
}

/// Makes a file look written some seconds ago.
fn age(path: &Path, seconds: u64) {
	let then = SystemTime::now() - Duration::from_secs(seconds);
	fs::File::options()
		.write(true)
		.open(path)
		.and_then(|file| file.set_modified(then))
		.expect("ages");
}

/// The paths of a copy's conflicts.
fn competing(status: &nibkeep_node::PlaceStatus) -> Vec<String> {
	status
		.conflicts
		.iter()
		.map(|conflict| conflict.path.clone())
		.collect()
}

fn read(root: &Path, path: &str) -> String {
	fs::read_to_string(root.join(path)).expect("reads")
}

/// Two devices with copies of one folder: the laptop, which started it with `files`, and the
/// desk, which joined the library and wrote the folder.
struct Two {
	laptop: Library,
	desk: Library,
	folder: EntityId,
	on_laptop: PathBuf,
	on_desk: PathBuf,
	at: u64,
	rng: TestRng,
}

impl Two {
	fn new(name: &str, files: &[(&str, &[u8])]) -> Self {
		let mut rng = TestRng::new(name);
		let (_, mut laptop) = library(&format!("{name}, laptop"), &mut rng);
		let on_laptop = scratch(&format!("{name}, on laptop"));
		for (path, content) in files {
			write(&on_laptop, path, content);
		}
		let personal = laptop.personal_space();
		let folder = laptop
			.start_place(personal, &on_laptop, Some("Start"), now() + 1_000, &mut rng)
			.expect("starts")
			.folder;
		let desk_directory = new_folder(&format!("{name}, desk"));
		let code = PairingCode::generate(&mut rng);
		let (paired, joined) =
			common::pair_with(&mut laptop, &desk_directory, &code, &code, &mut rng);
		paired.expect("the laptop paired");
		let mut desk = joined.expect("the desk joined").library;
		let on_desk = new_folder(&format!("{name}, on desk"));
		desk.write_folder(
			personal,
			folder,
			&on_desk,
			FolderPoint::Now,
			now() + 70_000,
			&mut rng,
		)
		.expect("the desk writes its copy");
		Self {
			laptop,
			desk,
			folder,
			on_laptop,
			on_desk,
			at: now() + 80_000,
			rng,
		}
	}

	fn tick(&mut self) -> u64 {
		self.at += 1_000;
		self.at
	}

	fn commit_on_laptop(&mut self, message: &str) {
		let at = self.tick();
		let personal = self.laptop.personal_space();
		self.laptop
			.commit_place(
				personal,
				self.folder,
				&Commit::new(Some(message)),
				at,
				&mut self.rng,
			)
			.expect("the laptop commits");
	}

	fn commit_on_desk(&mut self, message: &str) {
		let at = self.tick();
		let personal = self.desk.personal_space();
		self.desk
			.commit_place(
				personal,
				self.folder,
				&Commit::new(Some(message)),
				at,
				&mut self.rng,
			)
			.expect("the desk commits");
	}

	fn sync(&mut self) {
		let at = self.tick();
		let (first, second) = sync_in_memory(&mut self.laptop, &mut self.desk, at, (1, 2));
		first.expect("the laptop synced");
		second.expect("the desk synced");
	}
}

/// The laptop, with a folder of `files` whose `later` versions it committed next, its copy, and
/// a desk that joined the library and has no copy of the folder yet.
fn joined(
	name: &str,
	files: &[(&str, &[u8])],
	later: &[(&str, &[u8])],
) -> (Library, PathBuf, Library, EntityId, TestRng) {
	let mut rng = TestRng::new(name);
	let (_, mut laptop) = library(&format!("{name}, laptop"), &mut rng);
	let on_laptop = scratch(&format!("{name}, on laptop"));
	for (path, content) in files {
		write(&on_laptop, path, content);
	}
	let personal = laptop.personal_space();
	let folder = laptop
		.start_place(personal, &on_laptop, Some("Start"), now() + 1_000, &mut rng)
		.expect("starts")
		.folder;
	if !later.is_empty() {
		for (path, content) in later {
			write(&on_laptop, path, content);
		}
		commit(&mut laptop, folder, now() + 2_000, &mut rng);
	}
	let desk_directory = new_folder(&format!("{name}, desk"));
	let code = PairingCode::generate(&mut rng);
	let (paired, joined) = common::pair_with(&mut laptop, &desk_directory, &code, &code, &mut rng);
	paired.expect("the laptop paired");
	let desk = joined.expect("the desk joined").library;
	(laptop, on_laptop, desk, folder, rng)
}

#[test]
fn a_folder_written_into_a_folder_that_holds_files_keeps_every_one_of_them() {
	let name = "place written over files";
	let (_laptop, _, mut desk, folder, mut rng) = joined(
		name,
		&[
			(".nibignore", b"local.md\n"),
			("new.txt", b"new\n"),
			("notes.md", b"notes\n"),
			("old.txt", b"old, first\n"),
			("same.txt", b"same\n"),
		],
		&[("old.txt", b"old, the second version\n")],
	);
	let on_desk = scratch(&format!("{name}, on desk"));
	write(&on_desk, "same.txt", b"same\n");
	write(&on_desk, "old.txt", b"old, first\n");
	write(&on_desk, "notes.md", b"my own notes\n");
	write(&on_desk, "mine.txt", b"mine\n");
	write(&on_desk, "local.md", b"left out\n");
	let personal = desk.personal_space();
	let written = desk
		.write_folder(
			personal,
			folder,
			&on_desk,
			FolderPoint::Now,
			now() + 70_000,
			&mut rng,
		)
		.expect("writes over what is there");
	assert_eq!(written.written, [".nibignore", "new.txt"]);
	assert_eq!(written.found, ["same.txt"]);
	assert_eq!(written.older, ["old.txt"]);
	assert_eq!(written.differing, ["notes.md"]);
	// What .nibignore leaves out is not the folder's, nor one of its new files.
	assert_eq!(written.others, ["mine.txt"]);
	nibkeep_testkit::assert_empty!(written.skipped);
	// Nothing that was there changed.
	assert_eq!(read(&on_desk, "notes.md"), "my own notes\n");
	assert_eq!(read(&on_desk, "old.txt"), "old, first\n");
	assert_eq!(read(&on_desk, "mine.txt"), "mine\n");
	assert_eq!(read(&on_desk, "local.md"), "left out\n");
	// A file that differed is an edit of the space's version, and one the space does not have
	// is new; the older version is behind, and an update writes the folder's.
	let status = desk.place_status(personal, folder).expect("status");
	let changes: Vec<(&str, &Change)> = status
		.changes
		.iter()
		.map(|change| (change.path.as_str(), &change.change))
		.collect();
	assert_eq!(
		changes,
		[("mine.txt", &Change::New), ("notes.md", &Change::Edited)]
	);
	assert_eq!(status.behind, ["old.txt"]);
	nibkeep_testkit::assert_empty!(competing(&status));
	let updated = desk.update_place(personal, folder).expect("updates");
	assert_eq!(updated.written, ["old.txt"]);
	assert_eq!(read(&on_desk, "old.txt"), "old, the second version\n");
	assert_eq!(read(&on_desk, "notes.md"), "my own notes\n");
}

#[test]
fn a_file_that_differed_where_the_folder_was_written_is_committed_as_its_next_version() {
	let name = "place written over a file, committed";
	let (mut laptop, on_laptop, mut desk, folder, mut rng) =
		joined(name, &[("notes.md", b"notes\n")], &[]);
	let on_desk = scratch(&format!("{name}, on desk"));
	write(&on_desk, "notes.md", b"my own notes\n");
	let personal = desk.personal_space();
	desk.write_folder(
		personal,
		folder,
		&on_desk,
		FolderPoint::Now,
		now() + 70_000,
		&mut rng,
	)
	.expect("writes over what is there");
	commit(&mut desk, folder, now() + 80_000, &mut rng);
	sync_two(&mut laptop, &mut desk, now() + 90_000);
	let updated = laptop
		.update_place(personal, folder)
		.expect("the laptop updates");
	assert_eq!(updated.written, ["notes.md"]);
	assert_eq!(read(&on_laptop, "notes.md"), "my own notes\n");
	// One file, with a new version: nothing competes, on either device.
	for library in [&laptop, &desk] {
		let status = library.place_status(personal, folder).expect("status");
		nibkeep_testkit::assert_empty!(competing(&status));
		nibkeep_testkit::assert_empty!(status.changes);
	}
}

#[test]
fn a_restore_of_a_file_that_differed_where_the_folder_was_written_keeps_it() {
	let name = "place written over a file, restored";
	let (_laptop, _, mut desk, folder, mut rng) = joined(name, &[("notes.md", b"notes\n")], &[]);
	let on_desk = scratch(&format!("{name}, on desk"));
	write(&on_desk, "notes.md", b"my own notes\n");
	let personal = desk.personal_space();
	desk.write_folder(
		personal,
		folder,
		&on_desk,
		FolderPoint::Now,
		now() + 70_000,
		&mut rng,
	)
	.expect("writes over what is there");
	let restored = desk
		.restore_in_folder(personal, folder, "notes.md", FolderPoint::Now)
		.expect("restores");
	assert_eq!(read(&on_desk, "notes.md"), "notes\n");
	let save = desk
		.saves()
		.expect("the person's")
		.get(restored.kept[0].1)
		.expect("is kept");
	desk.saves()
		.expect("the person's")
		.restore(&save)
		.expect("restores");
	assert_eq!(read(&on_desk, "notes.md"), "my own notes\n");
}

/// The desk's copy of a folder that holds `files`, written where `prepare` put something
/// first, with what writing it did.
fn written_over(
	name: &str,
	files: &[(&str, &[u8])],
	prepare: impl FnOnce(&Path),
) -> (
	Library,
	PathBuf,
	Library,
	PathBuf,
	EntityId,
	Result<Written, NodeError>,
) {
	let (laptop, on_laptop, mut desk, folder, mut rng) = joined(name, files, &[]);
	let on_desk = scratch(&format!("{name}, on desk"));
	prepare(&on_desk);
	let personal = desk.personal_space();
	let written = desk.write_folder(
		personal,
		folder,
		&on_desk,
		FolderPoint::Now,
		now() + 70_000,
		&mut rng,
	);
	(laptop, on_laptop, desk, on_desk, folder, written)
}

#[test]
fn a_file_that_would_be_secret_where_the_space_s_is_not_stays_out_of_commits() {
	let name = "place written over a file secret here";
	let (mut laptop, on_laptop, mut desk, on_desk, folder, written) =
		written_over(name, &[("notes.md", b"notes\n")], |on_desk| {
			write(on_desk, ".nibsecret", b"notes.md\n");
			write(on_desk, "notes.md", b"my secret notes\n");
		});
	let written = written.expect("writes over what is there");
	nibkeep_testkit::assert_empty!(written.differing);
	assert_eq!(written.skipped.len(), 1, "{written:?}");
	assert_eq!(written.skipped[0].0, "notes.md");
	assert_eq!(read(&on_desk, "notes.md"), "my secret notes\n");
	let personal = desk.personal_space();
	let mut rng = TestRng::new(name);
	commit(&mut desk, folder, now() + 80_000, &mut rng);
	sync_two(&mut laptop, &mut desk, now() + 90_000);
	laptop
		.update_place(personal, folder)
		.expect("the laptop updates");
	// The notes stayed here: the laptop has the folder's, and nothing competes with them.
	assert_eq!(read(&on_laptop, "notes.md"), "notes\n");
	let status = laptop.place_status(personal, folder).expect("status");
	nibkeep_testkit::assert_empty!(competing(&status));
}

#[cfg(unix)]
#[test]
fn a_file_that_cannot_be_read_where_the_folder_was_written_stays_out_of_commits() {
	use std::os::unix::fs::PermissionsExt as _;
	let name = "place written over an unreadable file";
	let (_laptop, _, mut desk, on_desk, folder, written) =
		written_over(name, &[("notes.md", b"notes\n")], |on_desk| {
			write(on_desk, "notes.md", b"mine\n");
			let locked = fs::Permissions::from_mode(0o000);
			fs::set_permissions(on_desk.join("notes.md"), locked).expect("locks");
		});
	let unlocked = fs::Permissions::from_mode(0o644);
	fs::set_permissions(on_desk.join("notes.md"), unlocked).expect("unlocks");
	let written = written.expect("writes over what is there");
	if written.differing == ["notes.md"] {
		// Read all the same, as by a user whom no permission stops.
		return;
	}
	assert_eq!(written.skipped.len(), 1, "{written:?}");
	assert_eq!(written.skipped[0].0, "notes.md");
	// Readable now, it is still no new file of its own, which a commit would add.
	let personal = desk.personal_space();
	let status = desk.place_status(personal, folder).expect("status");
	nibkeep_testkit::assert_empty!(status.changes);
	nibkeep_testkit::assert_empty!(competing(&status));
	let mut rng = TestRng::new(name);
	commit(&mut desk, folder, now() + 80_000, &mut rng);
	assert_eq!(read(&on_desk, "notes.md"), "mine\n");
}

#[cfg(unix)]
#[test]
fn an_executable_bit_or_a_link_where_the_folder_was_written_is_an_edit() {
	use std::os::unix::fs::PermissionsExt as _;
	let name = "place written over a bit and a link";
	let (_laptop, _, desk, on_desk, folder, written) = written_over(
		name,
		&[("run.sh", b"echo run\n"), ("notes.md", b"notes\n")],
		|on_desk| {
			write(on_desk, "run.sh", b"echo run\n");
			let executable = fs::Permissions::from_mode(0o755);
			fs::set_permissions(on_desk.join("run.sh"), executable).expect("sets the bit");
			write(on_desk, "elsewhere.md", b"elsewhere\n");
			std::os::unix::fs::symlink("elsewhere.md", on_desk.join("notes.md")).expect("links");
		},
	);
	let written = written.expect("writes over what is there");
	assert_eq!(written.differing, ["notes.md", "run.sh"]);
	nibkeep_testkit::assert_empty!(written.older);
	let personal = desk.personal_space();
	let status = desk.place_status(personal, folder).expect("status");
	let changes: Vec<(&str, &Change)> = status
		.changes
		.iter()
		.map(|change| (change.path.as_str(), &change.change))
		.collect();
	assert_eq!(
		changes,
		[
			("elsewhere.md", &Change::New),
			("notes.md", &Change::Edited),
			("run.sh", &Change::Executable(true)),
		]
	);
	// An update leaves both as they are.
	desk.update_place(personal, folder).expect("updates");
	assert!(on_desk.join("notes.md").is_symlink());
	assert_eq!(read(&on_desk, "elsewhere.md"), "elsewhere\n");
}

#[test]
fn a_folder_is_not_written_into_the_folder_of_another_library() {
	let name = "place written over another library";
	let (_laptop, _, _desk, on_desk, _tree, written) =
		written_over(name, &[("notes.md", b"notes\n")], |on_desk| {
			fs::create_dir_all(on_desk.join(".nib").join("replicas")).expect("makes one");
		});
	assert!(
		matches!(written, Err(NodeError::OtherLibraryHere(_))),
		"{written:?}"
	);
	assert!(!on_desk.join("notes.md").exists());
}

#[test]
fn a_past_value_with_no_content_behind_it_makes_no_copy_an_older_version() {
	use nibkeep_node::Edit;
	let name = "place written over a value with no content";
	let (mut laptop, _, mut desk, folder, mut rng) =
		joined(name, &[("config.yml", b"the space's\n")], &[]);
	let personal = desk.personal_space();
	// Another device states a content it holds nothing of, the desk's file's, and takes it
	// back, as any replica of the space may write, an AI agent's too.
	let file = laptop.folder_entries(personal, folder).expect("lists")[0].entity;
	for (content, at) in [(&b"the desk's\n"[..], 60_000), (b"the space's\n", 61_000)] {
		let value = nibkeep_model::Value::content(nibkeep_base::Hash::of(content));
		laptop
			.edit_entity(
				personal,
				file,
				vec![Edit::Set(nibkeep_std::CONTENT, vec![value])],
				&common::today(),
				now() + at,
				&mut rng,
			)
			.expect("edits");
	}
	sync_two(&mut laptop, &mut desk, now() + 62_000);
	let on_desk = scratch(&format!("{name}, on desk"));
	write(&on_desk, "config.yml", b"the desk's\n");
	let written = desk
		.write_folder(
			personal,
			folder,
			&on_desk,
			FolderPoint::Now,
			now() + 70_000,
			&mut rng,
		)
		.expect("writes over what is there");
	nibkeep_testkit::assert_empty!(written.older);
	assert_eq!(written.differing, ["config.yml"]);
	// So no update writes over it, which nothing could bring back.
	desk.update_place(personal, folder).expect("updates");
	assert_eq!(read(&on_desk, "config.yml"), "the desk's\n");
}

#[test]
fn a_folder_is_not_written_where_a_checkout_has_its_copy_at_one_of_its_paths() {
	let name = "place written over a checkout";
	let (_laptop, _, mut desk, folder, mut rng) = joined(name, &[("list.txt", b"Milk.\n")], &[]);
	let personal = desk.personal_space();
	let files = scratch(&format!("{name}, files"));
	write(&files, "list.txt", b"Milk.\n");
	let file = desk
		.add_file(personal, &files.join("list.txt"), now() + 60_000, &mut rng)
		.expect("adds")
		.file;
	let on_desk = scratch(&format!("{name}, on desk"));
	desk.checkout(personal, file, &on_desk, now() + 61_000, &mut rng)
		.expect("checks out");
	let refused = desk.write_folder(
		personal,
		folder,
		&on_desk,
		FolderPoint::Now,
		now() + 70_000,
		&mut rng,
	);
	assert!(
		matches!(refused, Err(NodeError::HoldsOtherCopies(_))),
		"{refused:?}"
	);
	assert!(desk.place_at(personal, &on_desk).expect("looks").is_none());
	// A checkout elsewhere in the folder is left out of commits, and no hindrance.
	let other = scratch(&format!("{name}, other"));
	fs::create_dir(other.join("kept")).expect("makes a folder");
	desk.checkout(
		personal,
		file,
		&other.join("kept"),
		now() + 71_000,
		&mut rng,
	)
	.expect("checks out");
	let written = desk
		.write_folder(
			personal,
			folder,
			&other,
			FolderPoint::Now,
			now() + 72_000,
			&mut rng,
		)
		.expect("writes beside the checkout");
	assert_eq!(written.written, ["list.txt"]);
	nibkeep_testkit::assert_empty!(written.others);
}

#[test]
fn update_brings_what_another_device_committed() {
	let mut two = Two::new(
		"place update",
		&[
			("notes.md", b"one\n"),
			("old.txt", b"old\n"),
			("move/me.txt", b"me\n"),
		],
	);
	write(&two.on_laptop, "notes.md", b"one, edited\n");
	write(&two.on_laptop, "new.txt", b"new\n");
	fs::remove_file(two.on_laptop.join("old.txt")).expect("deletes");
	fs::create_dir(two.on_laptop.join("moved")).expect("makes a folder");
	fs::rename(
		two.on_laptop.join("move/me.txt"),
		two.on_laptop.join("moved/me.txt"),
	)
	.expect("moves");
	two.commit_on_laptop("Changes");
	two.sync();
	let personal = two.desk.personal_space();
	let status = two.desk.place_status(personal, two.folder).expect("status");
	assert!(!status.behind.is_empty(), "{status:?}");
	let updated = two
		.desk
		.update_place(personal, two.folder)
		.expect("updates");
	assert_eq!(updated.written, ["new.txt", "notes.md"]);
	assert_eq!(updated.deleted, ["old.txt"]);
	assert_eq!(
		updated.moved,
		[("move/me.txt".to_owned(), "moved/me.txt".to_owned())]
	);
	assert_eq!(read(&two.on_desk, "notes.md"), "one, edited\n");
	assert!(!two.on_desk.join("old.txt").exists());
	assert_eq!(read(&two.on_desk, "moved/me.txt"), "me\n");
	let status = two.desk.place_status(personal, two.folder).expect("status");
	nibkeep_testkit::assert_empty!(status.changes);
	nibkeep_testkit::assert_empty!(status.behind);
}

#[test]
fn an_edit_here_is_merged_with_a_newer_version_from_elsewhere() {
	let mut two = Two::new(
		"place update merge",
		&[("notes.md", b"one\ntwo\nthree\nfour\n")],
	);
	write(&two.on_laptop, "notes.md", b"ONE\ntwo\nthree\nfour\n");
	two.commit_on_laptop("Laptop");
	two.sync();
	write(&two.on_desk, "notes.md", b"one\ntwo\nthree\nFOUR\n");
	let personal = two.desk.personal_space();
	let updated = two
		.desk
		.update_place(personal, two.folder)
		.expect("updates");
	assert_eq!(updated.merged, ["notes.md"]);
	assert_eq!(read(&two.on_desk, "notes.md"), "ONE\ntwo\nthree\nFOUR\n");
	// What it merged is an edit of the newer version, to commit, not a conflict.
	two.commit_on_desk("Desk");
	two.sync();
	let personal = two.laptop.personal_space();
	two.laptop
		.update_place(personal, two.folder)
		.expect("updates");
	assert_eq!(read(&two.on_laptop, "notes.md"), "ONE\ntwo\nthree\nFOUR\n");
}

#[test]
fn edits_of_different_words_on_one_line_merge_and_a_word_edited_twice_is_marked() {
	let mut two = Two::new(
		"place update words",
		&[
			("recipe.md", b"Mix flor, milk and two eggs.\n"),
			("plan.md", b"Run at six.\n"),
		],
	);
	write(
		&two.on_laptop,
		"recipe.md",
		b"Mix flor, milk and two eggs. Serve with jam.\n",
	);
	write(&two.on_laptop, "plan.md", b"Run at seven.\n");
	two.commit_on_laptop("Laptop");
	two.sync();
	write(
		&two.on_desk,
		"recipe.md",
		b"Mix flour, milk and two eggs.\n",
	);
	write(&two.on_desk, "plan.md", b"Swim at eight.\n");
	let personal = two.desk.personal_space();
	let updated = two
		.desk
		.update_place(personal, two.folder)
		.expect("updates");
	assert_eq!(updated.merged, ["recipe.md"]);
	assert_eq!(updated.conflicts, ["plan.md"]);
	assert_eq!(
		read(&two.on_desk, "recipe.md"),
		"Mix flour, milk and two eggs. Serve with jam.\n"
	);
	// The swim merges; the hour, changed on both, is marked on its line, with the base.
	assert_eq!(
		read(&two.on_desk, "plan.md"),
		"<<<<<<< ours\nSwim at eight.\n||||||| original\nSwim at six.\n=======\nSwim at \
		 seven.\n>>>>>>> theirs\n"
	);
}

#[test]
fn an_edited_copy_never_loses_its_edits_whatever_its_size_and_time() {
	let mut two = Two::new(
		"place update keeps edits",
		&[("notes.md", b"aaaa\nkeep\nbbbb\n")],
	);
	// The desk's edit keeps the copy's size and time, so that they tell nothing.
	let on_desk = two.on_desk.join("notes.md");
	let before = fs::metadata(&on_desk)
		.expect("reads")
		.modified()
		.expect("a time");
	fs::write(&on_desk, b"aaaa\nkeep\nBBBB\n").expect("edits");
	fs::File::options()
		.write(true)
		.open(&on_desk)
		.and_then(|file| file.set_modified(before))
		.expect("keeps its time");
	write(&two.on_laptop, "notes.md", b"AAAA\nkeep\nbbbb\n");
	two.commit_on_laptop("Laptop");
	two.sync();
	let personal = two.desk.personal_space();
	two.desk
		.update_place(personal, two.folder)
		.expect("updates");
	assert_eq!(read(&two.on_desk, "notes.md"), "AAAA\nkeep\nBBBB\n");
}

/// Two devices, with an edit of `notes.md` on the laptop that only the hash of its copy tells,
/// and none of `plan.md` and `rest.md`.
fn edited_unseen(name: &str) -> Two {
	let two = Two::new(
		name,
		&[
			("notes.md", b"aaaa\n"),
			("plan.md", b"plan\n"),
			("rest.md", b"rest\n"),
		],
	);
	edit_unseen(&two.on_laptop.join("notes.md"), b"AAAA\n");
	let personal = two.laptop.personal_space();
	let status = two.laptop.place_status(personal, two.folder);
	// Its size and time tell nothing, as a status that reads no copy shows.
	nibkeep_testkit::assert_empty!(status.expect("status").changes);
	two
}

#[test]
fn an_edit_that_only_its_hash_tells_stays_when_the_folder_is_taken_away() {
	let mut two = edited_unseen("place taken away, edited unseen");
	let at = two.tick();
	let personal = two.laptop.personal_space();
	let taken = (two.laptop).take_away_place(personal, two.folder, at, &mut two.rng);
	let left = fs::read(two.on_laptop.join("notes.md")).ok();
	assert_eq!(left.as_deref(), Some(&b"AAAA\n"[..]), "the edit: {taken:?}");
	match taken {
		Ok(taken) => {
			assert_eq!(taken.left, ["notes.md"]);
			assert!(!two.on_laptop.join("plan.md").exists());
		}
		Err(NodeError::PlaceNotRecorded(paths)) => assert_eq!(paths, ["notes.md"]),
		Err(error) => panic!("{error}"),
	}
}

#[test]
fn an_edit_that_only_its_hash_tells_outlives_a_purge_of_the_version_under_it() {
	let mut two = edited_unseen("place purged elsewhere, edited unseen");
	let personal = two.desk.personal_space();
	let entries = two.desk.folder_entries(personal, two.folder);
	for entry in entries.expect("lists") {
		if entry.path == "rest.md" {
			continue;
		}
		let content = fs::read(two.on_desk.join(&entry.path)).expect("reads");
		let content = nibkeep_model::Value::content(nibkeep_base::Hash::of(&content));
		let at = two.tick();
		(two.desk)
			.purge(
				personal,
				entry.entity,
				&nibkeep_std::CONTENT,
				Some(&content),
				at,
				&mut two.rng,
			)
			.expect("purges");
	}
	two.sync();
	assert!(!two.on_laptop.join("plan.md").exists());
	assert_eq!(read(&two.on_laptop, "notes.md"), "AAAA\n");
	(two.laptop)
		.update_place(personal, two.folder)
		.expect("updates");
	assert_eq!(read(&two.on_laptop, "notes.md"), "AAAA\n");
}

#[test]
fn an_edit_that_only_its_hash_tells_outlives_a_deletion_on_another_device() {
	let mut two = edited_unseen("place deleted elsewhere, edited unseen");
	for path in ["notes.md", "plan.md"] {
		fs::remove_file(two.on_desk.join(path)).expect("deletes");
	}
	two.commit_on_desk("Desk deletes");
	two.sync();
	let personal = two.laptop.personal_space();
	let updated = (two.laptop)
		.update_place(personal, two.folder)
		.expect("updates");
	assert_eq!(updated.deleted, ["plan.md"]);
	assert_eq!(read(&two.on_laptop, "notes.md"), "AAAA\n");
}

#[cfg(unix)]
#[test]
fn an_edit_that_only_its_hash_tells_outlives_a_link_that_another_device_puts_there() {
	let mut two = edited_unseen("place linked elsewhere, edited unseen");
	for path in ["notes.md", "plan.md"] {
		let on_desk = two.on_desk.join(path);
		fs::remove_file(&on_desk).expect("deletes");
		std::os::unix::fs::symlink("elsewhere.md", &on_desk).expect("links");
	}
	two.commit_on_desk("Desk links");
	two.sync();
	let personal = two.laptop.personal_space();
	(two.laptop)
		.update_place(personal, two.folder)
		.expect("updates");
	let link = fs::read_link(two.on_laptop.join("plan.md"));
	assert_eq!(link.expect("a link"), Path::new("elsewhere.md"));
	assert!(kept_somewhere(&two, "AAAA\n"));
}

/// Whether the laptop has `text` in a file of its copy, or in a save.
fn kept_somewhere(two: &Two, text: &str) -> bool {
	let copies = fs::read_dir(&two.on_laptop).expect("lists");
	let saves = crate::place_saves::texts(&two.laptop, two.folder);
	(copies.filter_map(|entry| fs::read_to_string(entry.ok()?.path()).ok()))
		.chain(saves.into_iter().map(|(_, saved, _)| saved))
		.any(|held| held == text)
}

#[test]
fn an_edit_that_only_its_hash_tells_is_kept_as_a_save_when_a_command_writes_over_it() {
	let two = edited_unseen("place restored, edited unseen");
	let personal = two.laptop.personal_space();
	let refused =
		(two.laptop).remove_in_folder(personal, two.folder, &["notes.md".to_owned()], false);
	assert!(
		matches!(refused, Err(NodeError::EditedCopy(_))),
		"{refused:?}"
	);
	assert_eq!(read(&two.on_laptop, "notes.md"), "AAAA\n");
	(two.laptop)
		.restore_in_folder(personal, two.folder, "notes.md", FolderPoint::Now)
		.expect("restores");
	assert_eq!(read(&two.on_laptop, "notes.md"), "aaaa\n");
	assert!(kept_somewhere(&two, "AAAA\n"));
	edit_unseen(&two.on_laptop.join("plan.md"), b"PLAN\n");
	(two.laptop)
		.remove_in_folder(personal, two.folder, &["plan.md".to_owned()], true)
		.expect("deletes");
	assert!(!two.on_laptop.join("plan.md").exists());
	assert!(kept_somewhere(&two, "PLAN\n"));
}

#[test]
fn an_edit_that_only_its_hash_tells_from_a_save_is_not_taken_for_that_save() {
	let mut two = Two::new(
		"place edited over a save, unseen",
		&[("notes.md", b"aaaa\nkeep\nbbbb\n")],
	);
	let personal = two.laptop.personal_space();
	let on_laptop = two.on_laptop.join("notes.md");
	fs::write(&on_laptop, b"aaaa\nkeep\nBBBB, one\n").expect("edits");
	age(&on_laptop, 1_800);
	(two.laptop)
		.keep_saves(personal, two.folder, nibkeep_node::Keeping::new())
		.expect("keeps a save");
	assert!(kept_somewhere(&two, "aaaa\nkeep\nBBBB, one\n"));
	edit_unseen(&on_laptop, b"aaaa\nkeep\nBBBB, two\n");
	// Merged with what comes, and kept before a command writes over it.
	write(&two.on_desk, "notes.md", b"AAAA\nkeep\nbbbb\n");
	two.commit_on_desk("Desk");
	two.sync();
	(two.laptop)
		.update_place(personal, two.folder)
		.expect("updates");
	assert_eq!(read(&two.on_laptop, "notes.md"), "AAAA\nkeep\nBBBB, two\n");
	age(&on_laptop, 900);
	(two.laptop)
		.keep_saves(personal, two.folder, nibkeep_node::Keeping::new())
		.expect("keeps a save");
	edit_unseen(&on_laptop, b"AAAA\nkeep\nBBBB, six\n");
	(two.laptop)
		.restore_in_folder(personal, two.folder, "notes.md", FolderPoint::Now)
		.expect("restores");
	assert_eq!(read(&two.on_laptop, "notes.md"), "AAAA\nkeep\nbbbb\n");
	assert!(kept_somewhere(&two, "AAAA\nkeep\nBBBB, six\n"));
}

#[test]
fn competing_versions_are_listed_as_competing_alone_on_both_devices() {
	// Each device holds its own version: both are behind the clash, which a pull brings, and
	// list no change.
	let mut two = Two::new(
		"place status competing alone",
		&[("notes.md", b"one\n"), ("photo.bin", &[0])],
	);
	write(&two.on_laptop, "notes.md", b"laptop\n");
	write(&two.on_laptop, "photo.bin", &[1]);
	two.commit_on_laptop("Laptop");
	write(&two.on_desk, "notes.md", b"desk\n");
	write(&two.on_desk, "photo.bin", &[2]);
	two.commit_on_desk("Desk");
	two.sync();
	let personal = two.laptop.personal_space();
	for library in [&two.laptop, &two.desk] {
		let status = library.place_status(personal, two.folder).expect("status");
		assert_eq!(status.behind, ["notes.md", "photo.bin"]);
		nibkeep_testkit::assert_empty!(status.conflicts);
		nibkeep_testkit::assert_empty!(status.changes);
	}
}

#[cfg(unix)]
#[test]
fn an_executable_bit_taken_away_while_another_device_deleted_the_file_keeps_it() {
	use std::os::unix::fs::PermissionsExt as _;
	let mut two = Two::new("place deleted apart, bit taken away", &[("a.txt", b"a\n")]);
	write(&two.on_laptop, "run.sh", b"echo run\n");
	fs::set_permissions(
		two.on_laptop.join("run.sh"),
		fs::Permissions::from_mode(0o755),
	)
	.expect("makes it executable");
	two.commit_on_laptop("Laptop adds a script");
	two.sync();
	let personal = two.laptop.personal_space();
	two.desk
		.update_place(personal, two.folder)
		.expect("updates");
	// Apart: the laptop takes the bit away, the desk deletes the file.
	fs::set_permissions(
		two.on_laptop.join("run.sh"),
		fs::Permissions::from_mode(0o644),
	)
	.expect("takes the bit away");
	two.commit_on_laptop("Laptop takes the bit away");
	fs::remove_file(two.on_desk.join("run.sh")).expect("deletes");
	two.commit_on_desk("Desk deletes");
	two.sync();
	// The deletion did not see the bit taken away, so the file stays, and nothing clashes.
	for (library, behind) in [(&two.laptop, &[][..]), (&two.desk, &["run.sh"][..])] {
		let status = library.place_status(personal, two.folder).expect("status");
		assert_eq!(status.behind, behind);
		nibkeep_testkit::assert_empty!(status.conflicts);
	}
	for (library, root) in [(&two.laptop, &two.on_laptop), (&two.desk, &two.on_desk)] {
		library.update_place(personal, two.folder).expect("updates");
		let status = library.place_status(personal, two.folder).expect("status");
		nibkeep_testkit::assert_empty!(status.conflicts);
		nibkeep_testkit::assert_empty!(status.changes);
		nibkeep_testkit::assert_empty!(status.behind);
		let mode = fs::metadata(root.join("run.sh"))
			.expect("kept")
			.permissions()
			.mode();
		assert_eq!(mode & 0o111, 0, "{mode:o}");
	}
}

/// Syncs two libraries.
fn sync_two(first: &mut Library, second: &mut Library, at: u64) {
	let (one, other) = sync_in_memory(first, second, at, (1, 2));
	one.expect("the first synced");
	other.expect("the second synced");
}

/// Commits a library's copy of the folder.
fn commit(library: &mut Library, folder: EntityId, at: u64, rng: &mut TestRng) {
	let personal = library.personal_space();
	library
		.commit_place(personal, folder, &Commit::new(None), at, rng)
		.expect("commits");
}

#[test]
fn a_commit_in_several_parts_is_written_elsewhere_only_whole() {
	let mut two = Two::new(
		"place update parts",
		&[("a.txt", b"a\n"), ("b.txt", b"b\n"), ("c.txt", b"c\n")],
	);
	for path in ["a.txt", "b.txt", "c.txt"] {
		write(&two.on_laptop, path, format!("{path}, again\n").as_bytes());
	}
	let at = two.tick();
	let personal = two.laptop.personal_space();
	// As a crash would, the commit stops after its first file.
	two.laptop
		.commit_place(
			personal,
			two.folder,
			&Commit::new(Some("Parts")).cut_after(1),
			at,
			&mut two.rng,
		)
		.expect("commits a part");
	two.sync();
	let updated = two
		.desk
		.update_place(personal, two.folder)
		.expect("updates");
	nibkeep_testkit::assert_empty!(updated.written);
	assert_eq!(updated.waiting.len(), 1);
	assert_eq!(read(&two.on_desk, "a.txt"), "a\n");
	let at = two.tick();
	let cut = two
		.desk
		.take_commits_in_part(personal, two.folder, at, &mut two.rng)
		.expect("takes what arrived");
	assert_eq!(cut.len(), 1);
	assert_eq!((cut[0].made, cut[0].parts), (1, 3));
	let updated = two
		.desk
		.update_place(personal, two.folder)
		.expect("updates in part");
	assert_eq!(updated.written, ["a.txt"]);
	nibkeep_testkit::assert_empty!(updated.waiting);
	// Every device takes it so from then on.
	two.sync();
	let status = two
		.laptop
		.place_status(personal, two.folder)
		.expect("status");
	nibkeep_testkit::assert_empty!(status.cut_short);
}

#[test]
fn a_file_moved_and_edited_elsewhere_is_moved_and_written_here() {
	let mut two = Two::new(
		"place update move edit",
		&[("a.txt", b"one\n"), ("b.txt", b"b\n")],
	);
	fs::rename(two.on_laptop.join("a.txt"), two.on_laptop.join("c.txt")).expect("moves");
	write(&two.on_laptop, "c.txt", b"one, edited\n");
	two.commit_on_laptop("Move and edit");
	two.sync();
	let personal = two.desk.personal_space();
	let updated = two
		.desk
		.update_place(personal, two.folder)
		.expect("updates");
	nibkeep_testkit::assert_empty!(updated.conflicts);
	assert_eq!(read(&two.on_desk, "c.txt"), "one, edited\n");
	assert!(!two.on_desk.join("c.txt.conflict-laptop").exists());
}

/// Writes `content` at `path`, as another program, right before an update renames a copy to
/// it.
fn arrives(root: &Path, path: &str, content: &'static str) {
	let place = root.join(path);
	let at = place.clone();
	before_placing_at(&place, move || fs::write(at, content).expect("writes"));
}

#[test]
fn an_update_moves_no_copy_onto_what_another_program_puts_there_meanwhile() {
	let mut two = Two::new(
		"place update move raced",
		&[("a.txt", b"A\n"), ("b.txt", b"B\n")],
	);
	fs::rename(two.on_laptop.join("a.txt"), two.on_laptop.join("c.txt")).expect("moves");
	two.commit_on_laptop("Move");
	two.sync();
	let personal = two.desk.personal_space();
	let update = |two: &Two| {
		two.desk
			.update_place(personal, two.folder)
			.expect("updates")
	};
	arrives(&two.on_desk, "c.txt", "another program's\n");
	let updated = update(&two);
	nibkeep_testkit::assert_empty!(updated.moved);
	let skipped = |why: &str| ("a.txt".to_owned(), why.to_owned());
	assert!(
		updated
			.skipped
			.contains(&skipped("something is in its place")),
		"{:?}",
		updated.skipped
	);
	assert_eq!(read(&two.on_desk, "a.txt"), "A\n");
	assert_eq!(read(&two.on_desk, "c.txt"), "another program's\n");

	// Something comes to the place it left, too: the copy waits beside it, and the update says
	// where.
	fs::remove_file(two.on_desk.join("c.txt")).expect("deletes");
	arrives(&two.on_desk, "c.txt", "another program's\n");
	arrives(&two.on_desk, "a.txt", "another's too\n");
	let updated = update(&two);
	nibkeep_testkit::assert_empty!(updated.moved);
	assert_eq!(read(&two.on_desk, "a.txt"), "another's too\n");
	assert_eq!(read(&two.on_desk, "c.txt"), "another program's\n");
	let waits = fs::read_dir(&two.on_desk)
		.expect("lists")
		.map(|entry| entry.expect("an entry").path())
		.find(|path| fs::read(path).is_ok_and(|content| content == b"A\n"))
		.expect("the copy");
	let said = updated
		.skipped
		.iter()
		.any(|(path, why)| path == "a.txt" && why.contains(&waits.display().to_string()));
	assert!(said, "{:?}", updated.skipped);

	// It goes back once the place is free.
	fs::remove_file(two.on_desk.join("a.txt")).expect("deletes");
	fs::remove_file(two.on_desk.join("c.txt")).expect("deletes");
	two.desk.place_status(personal, two.folder).expect("status");
	assert_eq!(read(&two.on_desk, "a.txt"), "A\n");
	assert_eq!(
		update(&two).moved,
		[("a.txt".to_owned(), "c.txt".to_owned())]
	);
	assert_eq!(read(&two.on_desk, "c.txt"), "A\n");
}

#[test]
fn an_update_moves_no_copy_through_a_link_that_comes_on_its_way_meanwhile() {
	let mut two = Two::new(
		"place update move relinked",
		&[("a.txt", b"A\n"), ("b.txt", b"B\n")],
	);
	fs::create_dir(two.on_laptop.join("new")).expect("makes a folder");
	fs::rename(two.on_laptop.join("a.txt"), two.on_laptop.join("new/a.txt")).expect("moves");
	two.commit_on_laptop("Move");
	two.sync();
	let outside = scratch("place update move relinked, outside");
	let (at, to) = (two.on_desk.join("new"), outside.clone());
	before_placing_at(&at.join("a.txt"), move || {
		common::link_in_place_of(&at, &to);
	});
	let updated = two
		.desk
		.update_place(two.desk.personal_space(), two.folder)
		.expect("updates");
	nibkeep_testkit::assert_empty!(updated.moved);
	assert_eq!(read(&two.on_desk, "a.txt"), "A\n");
	assert_eq!(fs::read_dir(&outside).expect("lists").count(), 0);
}

#[test]
fn an_update_writes_nothing_through_a_link_that_comes_on_its_way_meanwhile() {
	let mut two = Two::new("place update write relinked", &[("a.txt", b"A\n")]);
	write(&two.on_laptop, "new/b.txt", b"B\n");
	two.commit_on_laptop("Add");
	two.sync();
	let outside = scratch("place update write relinked, outside");
	let (at, to) = (two.on_desk.join("new"), outside.clone());
	before_placing_at(&at.join("b.txt"), move || {
		common::link_in_place_of(&at, &to);
	});
	let updated = two
		.desk
		.update_place(two.desk.personal_space(), two.folder)
		.expect("updates");
	assert_eq!(updated.written, ["new/"]);
	assert_eq!(
		updated.skipped,
		[(
			"new/b.txt".to_owned(),
			"its way goes through a link".to_owned()
		)]
	);
	assert_eq!(fs::read_dir(&outside).expect("lists").count(), 0);
}

/// Two devices, with a link on the laptop in place of the folder `sub`, to a folder outside that
/// holds what `sub` did, which is returned; and what the desk then committed: an edit, a new
/// file, a deletion and a move in `sub`, and an edit of `top.txt`.
fn linked_outside(name: &str) -> (Two, PathBuf) {
	let mut two = Two::new(
		name,
		&[
			("sub/edited.txt", b"one\n"),
			("sub/gone.txt", b"gone\n"),
			("sub/moved.txt", b"moved\n"),
			("top.txt", b"top\n"),
		],
	);
	let outside = scratch(&format!("{name}, outside"));
	let sub = two.on_laptop.join("sub");
	for file in ["edited.txt", "gone.txt", "moved.txt"] {
		fs::rename(sub.join(file), outside.join(file)).expect("moves");
	}
	common::link_in_place_of(&sub, &outside);
	write(&two.on_desk, "sub/edited.txt", b"two\n");
	write(&two.on_desk, "sub/new.txt", b"new\n");
	fs::remove_file(two.on_desk.join("sub/gone.txt")).expect("deletes");
	fs::rename(
		two.on_desk.join("sub/moved.txt"),
		two.on_desk.join("away.txt"),
	)
	.expect("moves");
	write(&two.on_desk, "top.txt", b"top, again\n");
	two.commit_on_desk("Desk");
	two.sync();
	(two, outside)
}

#[test]
fn an_update_changes_nothing_behind_a_link_that_is_in_place_of_a_folder() {
	let (two, outside) = linked_outside("place update linked outside");
	let before = common::files(&outside);
	assert_eq!(before.len(), 3);
	let personal = two.laptop.personal_space();
	(two.laptop)
		.update_place(personal, two.folder)
		.expect("updates");
	assert_eq!(common::files(&outside), before);
	assert_eq!(read(&two.on_laptop, "top.txt"), "top, again\n");
}

#[test]
fn a_live_place_changes_nothing_behind_a_link_that_is_in_place_of_a_folder() {
	let (mut two, outside) = linked_outside("place live linked outside");
	let before = common::files(&outside);
	let personal = two.laptop.personal_space();
	let at = two.tick();
	let live = nibkeep_node::PlaceMode::Live;
	(two.laptop)
		.set_place_mode(personal, two.folder, live, at, &mut two.rng)
		.expect("sets it live");
	for _ in 0..2 {
		let (at, keeping) = (two.tick(), nibkeep_node::Keeping::new());
		(two.laptop)
			.keep_in_step(personal, two.folder, keeping, at, &mut two.rng)
			.expect("keeps in step");
	}
	assert_eq!(common::files(&outside), before);
	assert_eq!(read(&two.on_laptop, "top.txt"), "top, again\n");
}

#[test]
fn no_command_changes_anything_behind_a_link_that_is_in_place_of_a_folder() {
	let (mut two, outside) = linked_outside("place commands linked outside");
	let before = common::files(&outside);
	let personal = two.laptop.personal_space();
	let first = (two.laptop)
		.folder_log(personal, two.folder, None)
		.expect("reads")
		.last()
		.and_then(|entry| entry.revision)
		.expect("a revision");
	// Each refuses the paths in `sub`, or skips them.
	for path in ["sub", "sub/edited.txt", "sub/gone.txt", "sub/new.txt"] {
		for point in [FolderPoint::Now, FolderPoint::Revision(first)] {
			let _ = (two.laptop).restore_in_folder(personal, two.folder, path, point);
			assert_eq!(common::files(&outside), before, "{path} at {point:?}");
		}
		for force in [false, true] {
			let paths = [path.to_owned()];
			let _ = (two.laptop).remove_in_folder(personal, two.folder, &paths, force);
			assert_eq!(common::files(&outside), before, "{path}, forced: {force}");
		}
	}
	let at = two.tick();
	let _ = (two.laptop).take_away_place(personal, two.folder, at, &mut two.rng);
	assert_eq!(common::files(&outside), before);
}

#[test]
fn a_folder_is_written_through_no_link_that_is_there() {
	let name = "place written linked outside";
	let (_laptop, _, mut desk, folder, mut rng) = joined(
		name,
		&[
			("sub/deep/new.txt", b"new\n"),
			("sub/there.txt", b"the space's\n"),
			("top.txt", b"top\n"),
		],
		&[],
	);
	let outside = scratch(&format!("{name}, outside"));
	write(&outside, "there.txt", b"mine\n");
	let on_desk = scratch(&format!("{name}, on desk"));
	fs::create_dir(on_desk.join("sub")).expect("makes a folder");
	common::link_in_place_of(&on_desk.join("sub"), &outside);
	let before = common::files(&outside);
	let personal = desk.personal_space();
	desk.write_folder(
		personal,
		folder,
		&on_desk,
		FolderPoint::Now,
		now() + 70_000,
		&mut rng,
	)
	.expect("writes the rest");
	assert_eq!(common::files(&outside), before);
	assert!(!outside.join("deep").exists());
	assert_eq!(read(&on_desk, "top.txt"), "top\n");
}

#[cfg(unix)]
#[test]
fn an_update_writes_nothing_into_the_file_behind_a_link_that_is_in_place_of_a_copy() {
	let mut two = Two::new("place update linked file", &[("a.txt", b"A\n")]);
	let outside = scratch("place update linked file, outside").join("a.txt");
	fs::rename(two.on_laptop.join("a.txt"), &outside).expect("moves");
	std::os::unix::fs::symlink(&outside, two.on_laptop.join("a.txt")).expect("links");
	write(&two.on_desk, "a.txt", b"A, again\n");
	two.commit_on_desk("Desk");
	two.sync();
	let personal = two.laptop.personal_space();
	(two.laptop)
		.update_place(personal, two.folder)
		.expect("updates");
	assert_eq!(fs::read(&outside).expect("reads"), b"A\n");
}

#[test]
fn a_swap_elsewhere_is_a_swap_here() {
	let mut two = Two::new("place update swap", &[("a.txt", b"A\n"), ("b.txt", b"B\n")]);
	fs::rename(two.on_laptop.join("a.txt"), two.on_laptop.join("c.txt")).expect("moves");
	fs::rename(two.on_laptop.join("b.txt"), two.on_laptop.join("a.txt")).expect("moves");
	fs::rename(two.on_laptop.join("c.txt"), two.on_laptop.join("b.txt")).expect("moves");
	two.commit_on_laptop("Swap");
	two.sync();
	let personal = two.desk.personal_space();
	let updated = two
		.desk
		.update_place(personal, two.folder)
		.expect("updates");
	nibkeep_testkit::assert_empty!(updated.conflicts);
	assert_eq!(read(&two.on_desk, "a.txt"), "B\n");
	assert_eq!(read(&two.on_desk, "b.txt"), "A\n");
}

#[test]
fn update_leaves_deletions_and_moves_made_here_and_not_committed() {
	let mut two = Two::new(
		"place update keeps local",
		&[("a.txt", b"a\n"), ("old.txt", b"old\n"), ("c.txt", b"c\n")],
	);
	write(&two.on_laptop, "c.txt", b"c, edited\n");
	two.commit_on_laptop("Laptop");
	two.sync();
	fs::remove_file(two.on_desk.join("old.txt")).expect("deletes here");
	fs::rename(two.on_desk.join("a.txt"), two.on_desk.join("renamed.txt")).expect("moves here");
	let personal = two.desk.personal_space();
	two.desk
		.update_place(personal, two.folder)
		.expect("updates");
	assert!(!two.on_desk.join("old.txt").exists());
	assert!(!two.on_desk.join("a.txt").exists());
	assert_eq!(read(&two.on_desk, "c.txt"), "c, edited\n");
}

#[test]
fn competing_versions_are_committed_over_only_once_written_out() {
	let mut two = Two::new(
		"place commit competing",
		&[("notes.md", b"one\ntwo\nthree\nfour\n")],
	);
	write(&two.on_laptop, "notes.md", b"ONE\ntwo\nthree\nfour\n");
	two.commit_on_laptop("Laptop");
	write(&two.on_desk, "notes.md", b"one\ntwo\nthree\nFOUR\n");
	two.commit_on_desk("Desk");
	two.sync();
	let personal = two.desk.personal_space();
	// Untouched, the copy is no change: nothing is recorded over the laptop's version.
	let at = two.tick();
	let committed = two
		.desk
		.commit_place(personal, two.folder, &Commit::new(None), at, &mut two.rng)
		.expect("commits");
	nibkeep_testkit::assert_empty!(committed.changes);
	// Edited before an update, it is refused.
	write(&two.on_desk, "notes.md", b"one\ntwo\nthree\nFOUR!\n");
	let at = two.tick();
	assert!(matches!(
		two.desk
			.commit_place(personal, two.folder, &Commit::new(None), at, &mut two.rng),
		Err(nibkeep_node::NodeError::PlaceStale(_))
	));
	two.desk
		.update_place(personal, two.folder)
		.expect("updates");
	assert_eq!(read(&two.on_desk, "notes.md"), "ONE\ntwo\nthree\nFOUR!\n");
	two.commit_on_desk("Merged");
}

#[test]
fn competing_versions_merge_from_the_version_both_started_from() {
	let mut two = Two::new(
		"place common base",
		&[("notes.md", b"one\nkeep\ntwo\nkeep\nthree\n")],
	);
	// The desk commits twice, the laptop once, apart.
	write(&two.on_desk, "notes.md", b"ONE\nkeep\ntwo\nkeep\nthree\n");
	two.commit_on_desk("Desk, first");
	write(&two.on_laptop, "notes.md", b"one\nkeep\nTWO\nkeep\nthree\n");
	two.commit_on_laptop("Laptop");
	write(&two.on_desk, "notes.md", b"ONE\nkeep\ntwo\nkeep\nTHREE\n");
	two.commit_on_desk("Desk, second");
	two.sync();
	let personal = two.desk.personal_space();
	two.desk
		.update_place(personal, two.folder)
		.expect("updates");
	assert_eq!(
		read(&two.on_desk, "notes.md"),
		"ONE\nkeep\nTWO\nkeep\nTHREE\n"
	);
}

/// Updates the desk's copy, and then the laptop's, with nothing left to settle by hand.
fn update_both(two: &mut Two) {
	let personal = two.desk.personal_space();
	for library in [&mut two.desk, &mut two.laptop] {
		let updated = library.update_place(personal, two.folder).expect("updates");
		nibkeep_testkit::assert_empty!(updated.conflicts);
	}
}

#[test]
fn versions_that_split_where_two_devices_merged_the_same_pair_merge_from_both_merged() {
	let lines = |first: &str, third: &str, fifth: &str| {
		format!(
			"{first}
k1
l2
k2
{third}
k3
l4
k4
{fifth}
"
		)
	};
	let mut two = Two::new(
		"place split twice",
		&[("notes.md", lines("l1", "l3", "l5").as_bytes())],
	);
	// Each changes a line apart, and each merges both changes and commits the merge.
	write(
		&two.on_laptop,
		"notes.md",
		lines("L1", "l3", "l5").as_bytes(),
	);
	two.commit_on_laptop("Laptop, first");
	write(&two.on_desk, "notes.md", lines("l1", "l3", "D5").as_bytes());
	two.commit_on_desk("Desk, first");
	two.sync();
	update_both(&mut two);
	assert_eq!(read(&two.on_laptop, "notes.md"), lines("L1", "l3", "D5"));
	two.commit_on_laptop("Laptop, merged");
	two.commit_on_desk("Desk, merged");
	// The laptop takes its first change back; the desk changes another line.
	write(
		&two.on_laptop,
		"notes.md",
		lines("l1", "l3", "D5").as_bytes(),
	);
	two.commit_on_laptop("Laptop, taken back");
	write(&two.on_desk, "notes.md", lines("L1", "D3", "D5").as_bytes());
	two.commit_on_desk("Desk, second");
	two.sync();
	// Where the versions split, at both changes merged, the line taken back was changed on
	// the laptop alone: it stays taken back, though the desk's change was made last.
	update_both(&mut two);
	assert_eq!(read(&two.on_desk, "notes.md"), lines("l1", "D3", "D5"));
	assert_eq!(read(&two.on_laptop, "notes.md"), lines("l1", "D3", "D5"));
}

#[test]
fn blame_follows_each_line_into_the_version_it_came_from_through_a_merge() {
	let mut two = Two::new(
		"place blame merge",
		&[(
			"notes.md",
			b"a
b
c
d
e
",
		)],
	);
	let personal = two.laptop.personal_space();
	let folder = two.folder;
	let commit_on = |library: &mut Library, at: u64, rng: &mut TestRng| {
		library
			.commit_place(personal, folder, &Commit::new(None), at, rng)
			.expect("commits")
			.revision
			.expect("a revision")
	};
	write(
		&two.on_laptop,
		"notes.md",
		b"A
b
c
d
e
",
	);
	let laptop = commit_on(&mut two.laptop, two.at + 1_000, &mut two.rng);
	write(
		&two.on_desk,
		"notes.md",
		b"a
b
c
d
E
",
	);
	let desk = commit_on(&mut two.desk, two.at + 2_000, &mut two.rng);
	two.at += 2_000;
	two.sync();
	two.laptop
		.update_place(personal, two.folder)
		.expect("updates");
	write(
		&two.on_laptop,
		"notes.md",
		b"A
b
C
d
E
",
	);
	let merged = commit_on(&mut two.laptop, two.at + 1_000, &mut two.rng);
	let first = two
		.laptop
		.folder_log(personal, two.folder, None)
		.expect("reads")
		.last()
		.and_then(|entry| entry.revision)
		.expect("the first revision");
	let blame = two
		.laptop
		.folder_blame(personal, two.folder, "notes.md")
		.expect("blames");
	let lines: Vec<(&str, Option<EntityId>)> = blame
		.iter()
		.map(|line| (line.text.as_str(), line.revision))
		.collect();
	assert_eq!(
		lines,
		[
			("A", Some(laptop)),
			("b", Some(first)),
			("C", Some(merged)),
			("d", Some(first)),
			("E", Some(desk)),
		]
	);
}

#[test]
fn a_device_s_own_commit_cut_short_stays_in_its_copy() {
	let mut two = Two::new(
		"place own cut short",
		&[("a.txt", b"a\n"), ("b.txt", b"b\n")],
	);
	write(&two.on_laptop, "a.txt", b"a, again\n");
	write(&two.on_laptop, "b.txt", b"b, again\n");
	let at = two.tick();
	let personal = two.laptop.personal_space();
	two.laptop
		.commit_place(
			personal,
			two.folder,
			&Commit::new(None).cut_after(1),
			at,
			&mut two.rng,
		)
		.expect("commits a part");
	let updated = two
		.laptop
		.update_place(personal, two.folder)
		.expect("updates");
	assert_eq!(updated.waiting.len(), 1);
	assert_eq!(read(&two.on_laptop, "a.txt"), "a, again\n");
	assert_eq!(read(&two.on_laptop, "b.txt"), "b, again\n");
}

impl Two {
	/// The desk's index of copies, lost.
	fn with_desk_index_lost(self) -> Self {
		let Self {
			laptop,
			desk,
			folder,
			on_laptop,
			on_desk,
			at,
			rng,
		} = self;
		let replica = desk.close();
		fs::remove_file(replica.directory().join("places.sqlite")).expect("loses the index");
		let desk = replica.open().expect("opens");
		Self {
			laptop,
			desk,
			folder,
			on_laptop,
			on_desk,
			at,
			rng,
		}
	}
}

#[test]
fn a_second_update_merges_nothing_again() {
	let mut two = Two::new("place update twice", &[("notes.md", b"one\n")]);
	write(&two.on_laptop, "notes.md", b"laptop\n");
	two.commit_on_laptop("Laptop");
	write(&two.on_desk, "notes.md", b"desk\n");
	two.commit_on_desk("Desk");
	two.sync();
	let personal = two.desk.personal_space();
	let first = two
		.desk
		.update_place(personal, two.folder)
		.expect("updates");
	assert_eq!(first.conflicts, ["notes.md"]);
	let marked = read(&two.on_desk, "notes.md");
	assert!(marked.contains("<<<<<<<"), "{marked}");
	let second = two
		.desk
		.update_place(personal, two.folder)
		.expect("updates again");
	nibkeep_testkit::assert_empty!(second.conflicts);
	assert_eq!(read(&two.on_desk, "notes.md"), marked);
}

#[test]
fn after_the_index_is_lost_an_update_puts_no_copy_of_a_file_beside_itself() {
	let mut two = Two::new(
		"place update index lost",
		&[("notes.md", b"one\n"), ("b.txt", b"b\n")],
	);
	write(&two.on_laptop, "b.txt", b"b, edited\n");
	two.commit_on_laptop("Laptop");
	write(&two.on_desk, "notes.md", b"one, edited here\n");
	two.sync();
	let mut two = two.with_desk_index_lost();
	let personal = two.desk.personal_space();
	let updated = two
		.desk
		.update_place(personal, two.folder)
		.expect("updates");
	nibkeep_testkit::assert_empty!(updated.conflicts);
	// A copy that holds a version of its file is moved on to the newest.
	assert_eq!(updated.written, ["b.txt"]);
	assert_eq!(read(&two.on_desk, "b.txt"), "b, edited\n");
	let kept: Vec<&str> = updated.kept.iter().map(|(path, _)| path.as_str()).collect();
	assert_eq!(kept, ["notes.md"]);
	assert_eq!(read(&two.on_desk, "notes.md"), "one, edited here\n");
	assert!(!two.on_desk.join("notes.md.conflict-laptop").exists());
	assert!(!two.on_desk.join("b.txt.conflict-laptop").exists());
	let _ = two.tick();
}

#[test]
fn parts_taken_as_they_are_stay_after_another_update() {
	let mut two = Two::new(
		"place partial kept",
		&[("a.txt", b"a\n"), ("b.txt", b"b\n")],
	);
	write(&two.on_laptop, "a.txt", b"a, again\n");
	write(&two.on_laptop, "b.txt", b"b, again\n");
	let at = two.tick();
	let personal = two.laptop.personal_space();
	two.laptop
		.commit_place(
			personal,
			two.folder,
			&Commit::new(None).cut_after(1),
			at,
			&mut two.rng,
		)
		.expect("commits a part");
	two.sync();
	let at = two.tick();
	two.desk
		.take_commits_in_part(personal, two.folder, at, &mut two.rng)
		.expect("takes what arrived");
	let partial = two
		.desk
		.update_place(personal, two.folder)
		.expect("updates");
	let written: Vec<String> = partial.written.clone();
	assert_eq!(written.len(), 1, "{partial:?}");
	let content = read(&two.on_desk, &written[0]);
	let plain = two
		.desk
		.update_place(personal, two.folder)
		.expect("updates");
	nibkeep_testkit::assert_empty!(plain.written);
	assert_eq!(read(&two.on_desk, &written[0]), content);
}

#[test]
fn a_deletion_of_a_file_whose_versions_compete_waits_for_an_update() {
	let mut two = Two::new(
		"place delete competing",
		&[("notes.md", b"one\ntwo\nthree\n"), ("b.txt", b"b\n")],
	);
	write(&two.on_laptop, "notes.md", b"ONE\ntwo\nthree\n");
	two.commit_on_laptop("Laptop");
	write(&two.on_desk, "notes.md", b"one\ntwo\nTHREE\n");
	two.commit_on_desk("Desk");
	two.sync();
	fs::remove_file(two.on_desk.join("notes.md")).expect("deletes");
	let personal = two.desk.personal_space();
	let at = two.tick();
	assert!(matches!(
		two.desk
			.commit_place(personal, two.folder, &Commit::new(None), at, &mut two.rng),
		Err(nibkeep_node::NodeError::PlaceStale(_))
	));
}

#[test]
fn a_file_deleted_here_and_moved_elsewhere_is_not_written_back_after_a_status() {
	let mut two = Two::new(
		"place deleted here moved there",
		&[("x.txt", b"x\n"), ("b.txt", b"b\n")],
	);
	fs::rename(two.on_laptop.join("x.txt"), two.on_laptop.join("y.txt")).expect("moves");
	two.commit_on_laptop("Move");
	two.sync();
	fs::remove_file(two.on_desk.join("x.txt")).expect("deletes here");
	let personal = two.desk.personal_space();
	two.desk.place_status(personal, two.folder).expect("status");
	two.desk
		.update_place(personal, two.folder)
		.expect("updates");
	assert!(!two.on_desk.join("y.txt").exists());
	assert!(!two.on_desk.join("x.txt").exists());
}

#[test]
fn another_device_s_commit_stays_left_out_after_a_commit_here() {
	let mut two = Two::new(
		"place cut short then commit here",
		&[("a.txt", b"a\n"), ("b.txt", b"b\n")],
	);
	write(&two.on_laptop, "a.txt", b"a, again\n");
	write(&two.on_laptop, "b.txt", b"b, again\n");
	let at = two.tick();
	let personal = two.laptop.personal_space();
	two.laptop
		.commit_place(
			personal,
			two.folder,
			&Commit::new(None).cut_after(1),
			at,
			&mut two.rng,
		)
		.expect("commits a part");
	two.sync();
	write(&two.on_desk, "c.txt", b"c\n");
	two.commit_on_desk("Desk");
	let updated = two
		.desk
		.update_place(personal, two.folder)
		.expect("updates");
	assert_eq!(updated.waiting.len(), 1, "{updated:?}");
	assert_eq!(read(&two.on_desk, "a.txt"), "a\n");
	assert_eq!(read(&two.on_desk, "b.txt"), "b\n");
}

#[test]
fn a_folder_written_with_parts_of_a_commit_keeps_them_after_an_update() {
	let name = "place write keeps parts";
	let mut rng = TestRng::new(name);
	let (_, mut laptop) = library(&format!("{name}, laptop"), &mut rng);
	let on_laptop = scratch(&format!("{name}, on laptop"));
	write(&on_laptop, "a.txt", b"a\n");
	write(&on_laptop, "b.txt", b"b\n");
	let personal = laptop.personal_space();
	let folder = laptop
		.start_place(personal, &on_laptop, Some("Start"), now() + 1_000, &mut rng)
		.expect("starts")
		.folder;
	write(&on_laptop, "a.txt", b"a, again\n");
	write(&on_laptop, "g.txt", b"g\n");
	laptop
		.commit_place(
			personal,
			folder,
			&Commit::new(None).cut_after(1),
			now() + 2_000,
			&mut rng,
		)
		.expect("commits a part");
	let desk_directory = new_folder(&format!("{name}, desk"));
	let code = PairingCode::generate(&mut rng);
	let (paired, joined) = common::pair_with(&mut laptop, &desk_directory, &code, &code, &mut rng);
	paired.expect("the laptop paired");
	let mut desk = joined.expect("the desk joined").library;
	let on_desk = new_folder(&format!("{name}, on desk"));
	desk.write_folder(
		personal,
		folder,
		&on_desk,
		FolderPoint::Now,
		now() + 70_000,
		&mut rng,
	)
	.expect("the desk writes its copy");
	let written: Vec<String> = ["a.txt", "b.txt", "g.txt"]
		.iter()
		.filter(|path| on_desk.join(path).exists())
		.map(|path| read(&on_desk, path))
		.collect();
	desk.update_place(personal, folder).expect("updates");
	let after: Vec<String> = ["a.txt", "b.txt", "g.txt"]
		.iter()
		.filter(|path| on_desk.join(path).exists())
		.map(|path| read(&on_desk, path))
		.collect();
	assert_eq!(after, written);
}

#[test]
fn a_competing_file_with_no_copy_here_is_written_with_its_versions_merged() {
	let mut two = Two::new(
		"place competing no copy",
		&[("notes.md", b"one\ntwo\nthree\n"), ("b.txt", b"b\n")],
	);
	write(&two.on_laptop, "notes.md", b"ONE\ntwo\nthree\n");
	two.commit_on_laptop("Laptop");
	write(&two.on_desk, "notes.md", b"one\ntwo\nTHREE\n");
	two.commit_on_desk("Desk");
	two.sync();
	fs::remove_file(two.on_desk.join("notes.md")).expect("deletes");
	let replica_lost = two.with_desk_index_lost();
	let mut two = replica_lost;
	let personal = two.desk.personal_space();
	two.desk
		.update_place(personal, two.folder)
		.expect("updates");
	assert_eq!(read(&two.on_desk, "notes.md"), "ONE\ntwo\nTHREE\n");
	let at = two.tick();
	two.desk
		.commit_place(personal, two.folder, &Commit::new(None), at, &mut two.rng)
		.expect("commits without force");
}

#[test]
fn a_move_made_on_both_devices_deletes_nothing() {
	let mut two = Two::new("place same move", &[("x.txt", b"x\n"), ("b.txt", b"b\n")]);
	fs::rename(two.on_laptop.join("x.txt"), two.on_laptop.join("y.txt")).expect("moves");
	two.commit_on_laptop("Move");
	two.sync();
	fs::rename(two.on_desk.join("x.txt"), two.on_desk.join("y.txt")).expect("moves here too");
	two.commit_on_desk("Move too");
	two.sync();
	let personal = two.laptop.personal_space();
	two.laptop
		.update_place(personal, two.folder)
		.expect("updates");
	two.desk
		.update_place(personal, two.folder)
		.expect("updates");
	assert_eq!(read(&two.on_laptop, "y.txt"), "x\n");
	assert_eq!(read(&two.on_desk, "y.txt"), "x\n");
}

#[test]
fn an_untouched_copy_whose_versions_compete_blocks_no_commit() {
	let mut two = Two::new(
		"place competing untouched",
		&[("notes.md", b"one\ntwo\nthree\n"), ("b.txt", b"b\n")],
	);
	write(&two.on_laptop, "notes.md", b"ONE\ntwo\nthree\n");
	two.commit_on_laptop("Laptop");
	write(&two.on_desk, "notes.md", b"one\ntwo\nTHREE\n");
	two.commit_on_desk("Desk");
	two.sync();
	write(&two.on_desk, "b.txt", b"b, edited\n");
	two.commit_on_desk("Only b");
	let personal = two.desk.personal_space();
	let status = two.desk.place_status(personal, two.folder).expect("status");
	assert_eq!(status.behind, ["notes.md"]);
}

/// Whether each entry of the log, by its message, is in the copy here.
fn in_copy(library: &Library, folder: EntityId) -> Vec<(String, Option<bool>)> {
	let personal = library.personal_space();
	library
		.folder_log(personal, folder, None)
		.expect("logs")
		.into_iter()
		.map(|entry| (entry.message.unwrap_or_default(), entry.in_copy))
		.collect()
}

#[test]
fn the_log_marks_what_a_pull_would_bring_to_the_copy_here() {
	let mut two = Two::new(
		"place log in copy",
		&[("notes.md", b"one\n"), ("old.txt", b"old\n")],
	);
	write(&two.on_laptop, "notes.md", b"one, edited\n");
	two.commit_on_laptop("Edit");
	write(&two.on_laptop, "new.txt", b"new\n");
	fs::remove_file(two.on_laptop.join("old.txt")).expect("deletes");
	two.commit_on_laptop("Add and delete");
	two.sync();
	let pulled = |pulled: bool| {
		vec![
			("Add and delete".to_owned(), Some(pulled)),
			("Edit".to_owned(), Some(pulled)),
			("Start".to_owned(), Some(true)),
		]
	};
	assert_eq!(in_copy(&two.laptop, two.folder), pulled(true));
	assert_eq!(in_copy(&two.desk, two.folder), pulled(false));
	// An edit here waits for the pull too, and is listed as behind.
	write(&two.on_desk, "notes.md", b"one\nand two\n");
	let personal = two.desk.personal_space();
	let status = two.desk.place_status(personal, two.folder).expect("status");
	assert_eq!(status.behind, ["new.txt", "notes.md", "old.txt"]);
	two.desk.update_place(personal, two.folder).expect("pulls");
	assert_eq!(in_copy(&two.desk, two.folder), pulled(true));
}

#[test]
fn the_log_marks_nothing_of_a_folder_with_no_copy_here() {
	let (_, _, desk, folder, _) = joined("place log no copy", &[("a.txt", b"a\n")], &[]);
	assert_eq!(in_copy(&desk, folder), [("Start".to_owned(), None)]);
}

#[test]
fn the_log_marks_a_commit_that_brings_nothing_new_until_a_pull() {
	let mut two = Two::new("place log added alike", &[("b.txt", b"b\n")]);
	write(&two.on_laptop, "notes.md", b"same\n");
	two.commit_on_laptop("Laptop adds");
	write(&two.on_desk, "notes.md", b"same\n");
	two.commit_on_desk("Desk adds");
	two.sync();
	// The desk's copy holds the same already, so no file waits for a pull.
	let personal = two.desk.personal_space();
	let status = two.desk.place_status(personal, two.folder).expect("status");
	nibkeep_testkit::assert_empty!(status.behind);
	let marked = |pulled: bool| {
		vec![
			("Desk adds".to_owned(), Some(true)),
			("Laptop adds".to_owned(), Some(pulled)),
			("Start".to_owned(), Some(true)),
		]
	};
	assert_eq!(in_copy(&two.desk, two.folder), marked(false));
	let updated = two.desk.update_place(personal, two.folder).expect("pulls");
	nibkeep_testkit::assert_empty!(updated.written);
	assert_eq!(in_copy(&two.desk, two.folder), marked(true));
}

#[test]
fn the_log_takes_what_a_conflict_holds_as_in_the_copy() {
	let mut two = Two::new("place log conflict", &[("notes.md", b"one\n")]);
	write(&two.on_laptop, "notes.md", b"ONE\n");
	two.commit_on_laptop("Laptop");
	write(&two.on_desk, "notes.md", b"one!\n");
	two.commit_on_desk("Desk");
	two.sync();
	let marks = |library: &Library| {
		in_copy(library, two.folder)
			.into_iter()
			.filter(|(message, _)| message != "Start")
			.collect::<Vec<_>>()
	};
	assert_eq!(
		marks(&two.desk),
		[
			("Desk".to_owned(), Some(true)),
			("Laptop".to_owned(), Some(false))
		]
	);
	let personal = two.desk.personal_space();
	let updated = two.desk.update_place(personal, two.folder).expect("pulls");
	assert_eq!(updated.conflicts, ["notes.md"]);
	// The pull brought the laptop's version into the conflict: no pull brings more.
	assert_eq!(
		marks(&two.desk),
		[
			("Desk".to_owned(), Some(true)),
			("Laptop".to_owned(), Some(true))
		]
	);
}
