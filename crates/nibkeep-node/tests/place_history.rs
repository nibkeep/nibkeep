//! The history of folders: the log, diffs and blame, read from the library's history; going
//! back by restoring and reverting, which write the copy and record nothing; and writing a
//! folder into a folder of its own, as it is, at a revision or as of a moment
//! ([technical design: places by commits]).
//!
//! [technical design: places by commits]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#155-places-by-commits

use crate::common;

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::common::{library, now, placing, today, values};
use nibkeep_base::EntityId;
use nibkeep_model::{FieldName, Value, fields};
use nibkeep_node::{
	Change, Commit, Edit, FolderPoint, Library, NodeError, PlaceChange, before_placing_at,
	declare_free_space, resolved_path,
};
use nibkeep_std::{CONTENT, MEDIA_TYPE, PARENT_FOLDER, SIZE};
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

/// Writes a file, with its folders, and makes it look written an hour ago.
fn write(root: &Path, path: &str, content: &str) -> PathBuf {
	let path = root.join(path);
	fs::create_dir_all(path.parent().expect("a folder")).expect("makes folders");
	fs::write(&path, content).expect("writes");
	let hour_ago = SystemTime::now() - Duration::from_secs(3_600);
	fs::File::options()
		.write(true)
		.open(&path)
		.and_then(|file| file.set_modified(hour_ago))
		.expect("ages");
	path
}

fn read(root: &Path, path: &str) -> String {
	fs::read_to_string(root.join(path)).expect("reads")
}

fn changes(changes: &[PlaceChange]) -> Vec<(String, Change)> {
	changes
		.iter()
		.map(|change| (change.path.clone(), change.change.clone()))
		.collect()
}

/// The entity at a path of a folder, as the library has it now.
fn at_path(library: &Library, folder: EntityId, path: &str) -> EntityId {
	let personal = library.personal_space();
	library
		.folder_entries(personal, folder)
		.expect("reads")
		.into_iter()
		.find(|entry| entry.path == path)
		.unwrap_or_else(|| panic!("nothing at {path}"))
		.entity
}

/// A folder with three commits: the first, then an edit and a new file, then a move and a
/// deletion; the revisions are returned.
fn with_history(name: &str, rng: &mut TestRng) -> (Library, EntityId, PathBuf, Vec<EntityId>) {
	let (_, mut library) = library(name, rng);
	let root = scratch(&format!("{name}, place"));
	write(&root, "notes.md", "one\ntwo\nthree\nfour\n");
	write(&root, "old.txt", "Old\n");
	write(&root, "keep.txt", "Keep\n");
	let personal = library.personal_space();
	let started = library
		.start_place(personal, &root, Some("Start"), now() + 1_000, rng)
		.expect("starts");
	let folder = started.folder;
	let mut revisions: Vec<EntityId> = started.committed.revision.into_iter().collect();
	write(&root, "notes.md", "one\nTWO\nthree\nfour\n");
	write(&root, "new.txt", "New\n");
	let second = library
		.commit_place(
			personal,
			folder,
			&Commit::new(Some("Second")),
			now() + 2_000,
			rng,
		)
		.expect("commits");
	revisions.extend(second.revision);
	fs::rename(root.join("keep.txt"), root.join("kept/keep.txt")).unwrap_or_else(|_| {
		fs::create_dir(root.join("kept")).expect("makes a folder");
		fs::rename(root.join("keep.txt"), root.join("kept/keep.txt")).expect("moves");
	});
	fs::remove_file(root.join("old.txt")).expect("deletes");
	write(&root, "notes.md", "one\nTWO\nthree\nFOUR\n");
	let third = library
		.commit_place(
			personal,
			folder,
			&Commit::new(Some("Third")),
			now() + 3_000,
			rng,
		)
		.expect("commits");
	revisions.extend(third.revision);
	(library, folder, root, revisions)
}

/// A version of a file is one statement, of its content, which says how many bytes it has: its
/// size, which files had apart before, is taken away, and its media type stays while it is the
/// same.
#[test]
fn a_version_records_its_content_and_nothing_else() {
	let mut rng = TestRng::new("one statement");
	let (_, mut library) = library("one statement", &mut rng);
	let root = scratch("one statement, place");
	write(&root, "page.pdf", "%PDF-1.7 one\n");
	let personal = library.personal_space();
	let started = library
		.start_place(personal, &root, Some("Start"), now() + 1_000, &mut rng)
		.expect("starts");
	let folder = started.folder;
	let page = at_path(&library, folder, "page.pdf");
	let recorded = |library: &Library| -> Vec<(FieldName, usize)> {
		let history = library.history(personal, page, None).expect("reads");
		let fields = history.expect("the file").fields.into_iter();
		fields
			.map(|field| (field.field, field.values.len()))
			.collect()
	};
	let times = |count| {
		let mut all = vec![
			(fields::NAME, 1),
			(fields::TYPE, 1),
			(CONTENT, count),
			(MEDIA_TYPE, 1),
			(PARENT_FOLDER, 1),
		];
		all.sort();
		all
	};
	assert_eq!(recorded(&library), times(1));
	write(&root, "page.pdf", "%PDF-1.7 two, longer\n");
	commit(&mut library, folder, now() + 2_000, &mut rng);
	assert_eq!(recorded(&library), times(2));

	// As a program from before recorded it.
	let apart = Edit::Set(SIZE, vec![Value::Integer(21)]);
	library
		.edit_entity(
			personal,
			page,
			vec![apart],
			&today(),
			now() + 3_000,
			&mut rng,
		)
		.expect("edits");
	write(&root, "page.pdf", "%PDF-1.7 three\n");
	commit(&mut library, folder, now() + 4_000, &mut rng);
	assert_eq!(values(&library, page, &SIZE), []);
	let content = nibkeep_base::Hash::of(b"%PDF-1.7 three\n");
	assert_eq!(
		values(&library, page, &CONTENT),
		[Value::content_of(content, 15)]
	);
}

#[test]
fn the_log_lists_each_change_to_the_folder_newest_first_with_its_message() {
	let mut rng = TestRng::new("place log");
	let (mut library, folder, _root, revisions) = with_history("place log", &mut rng);
	let personal = library.personal_space();
	// A change made otherwise, as with nib edit, is listed without a revision.
	let new = at_path(&library, folder, "new.txt");
	library
		.edit_entity(
			personal,
			new,
			placing(folder, "renamed.txt"),
			&today(),
			now() + 4_000,
			&mut rng,
		)
		.expect("moves it as nib edit would");
	let log = library.folder_log(personal, folder, None).expect("reads");
	let messages: Vec<Option<&str>> = log.iter().map(|entry| entry.message.as_deref()).collect();
	assert_eq!(
		messages,
		[None, Some("Third"), Some("Second"), Some("Start")]
	);
	assert_eq!(log[0].revision, None);
	assert_eq!(log[1].revision, Some(revisions[2]));
	assert_eq!(
		changes(&log[0].changes),
		[(
			"renamed.txt".to_owned(),
			Change::Moved {
				from: "new.txt".to_owned()
			}
		)]
	);
	assert_eq!(
		changes(&log[1].changes),
		[
			(
				"kept/keep.txt".to_owned(),
				Change::Moved {
					from: "keep.txt".to_owned()
				}
			),
			("notes.md".to_owned(), Change::Edited),
			("old.txt".to_owned(), Change::Deleted),
		]
	);
	assert_eq!(log[3].changes.len(), 3);
	let author = log[1].author.as_ref().expect("an author");
	assert_eq!(author.user.name.as_deref(), Some("Ada"));
	assert!(log.windows(2).all(|pair| pair[0].at >= pair[1].at));

	// The log of a path follows its file across moves.
	let kept = library
		.folder_log(personal, folder, Some("kept/keep.txt"))
		.expect("reads");
	let messages: Vec<Option<&str>> = kept.iter().map(|entry| entry.message.as_deref()).collect();
	assert_eq!(messages, [Some("Third"), Some("Start")]);
}

#[test]
fn a_diff_compares_the_copy_with_the_folder_or_two_points_of_it() {
	let mut rng = TestRng::new("place diff");
	let (library, folder, root, revisions) = with_history("place diff", &mut rng);
	let personal = library.personal_space();
	write(&root, "notes.md", "one\nTWO\nthree\nFOUR\nfive\n");
	fs::write(root.join("picture.bin"), [0_u8, 1, 2, 3]).expect("writes");
	let diffs = library.folder_diff(personal, folder, None).expect("diffs");
	let shown: Vec<(&str, &Change)> = diffs
		.iter()
		.map(|diff| (diff.path.as_str(), &diff.change))
		.collect();
	assert_eq!(
		shown,
		[("notes.md", &Change::Edited), ("picture.bin", &Change::New)]
	);
	let patch = diffs[0].patch.as_deref().expect("a text diff");
	assert!(patch.contains("+five"), "{patch}");
	assert!(diffs[1].binary, "a file with a zero byte is no text");

	// Between two revisions, as their authors had the folder.
	let diffs = library
		.folder_diff(
			personal,
			folder,
			Some((
				FolderPoint::Revision(revisions[0]),
				FolderPoint::Revision(revisions[2]),
			)),
		)
		.expect("diffs");
	let shown: Vec<(&str, &Change)> = diffs
		.iter()
		.map(|diff| (diff.path.as_str(), &diff.change))
		.collect();
	assert_eq!(
		shown,
		[
			(
				"kept/keep.txt",
				&Change::Moved {
					from: "keep.txt".to_owned()
				}
			),
			("new.txt", &Change::New),
			("notes.md", &Change::Edited),
			("old.txt", &Change::Deleted),
		]
	);
	let patch = diffs[2].patch.as_deref().expect("a text diff");
	assert!(
		patch.contains("-two") && patch.contains("+TWO") && patch.contains("+FOUR"),
		"{patch}"
	);
}

#[test]
fn a_revision_s_diff_shows_what_it_changed_and_nothing_else() {
	let mut rng = TestRng::new("place revision diff");
	let (library, folder, _root, revisions) = with_history("place revision diff", &mut rng);
	let personal = library.personal_space();
	let diffs = library
		.revision_diff(personal, revisions[2], false)
		.expect("diffs")
		.expect("a revision");
	let shown: Vec<(&str, &Change)> = diffs
		.iter()
		.map(|diff| (diff.path.as_str(), &diff.change))
		.collect();
	assert_eq!(
		shown,
		[
			(
				"kept/keep.txt",
				&Change::Moved {
					from: "keep.txt".to_owned()
				}
			),
			("notes.md", &Change::Edited),
			("old.txt", &Change::Deleted),
		]
	);
	// Its own edit alone, from the version the revision's author edited.
	let patch = diffs[1].patch.as_deref().expect("a text diff");
	assert!(
		patch.contains("-four") && patch.contains("+FOUR"),
		"{patch}"
	);
	assert!(!patch.contains("-two"), "{patch}");
	// The first revision adds every file.
	let first = library
		.revision_diff(personal, revisions[0], false)
		.expect("diffs")
		.expect("a revision");
	assert!(first.iter().all(|diff| diff.change == Change::New));
	assert_eq!(first.len(), 3);
	// Of an entity that is no revision, there is none.
	assert_eq!(
		library
			.revision_diff(personal, folder, false)
			.expect("reads"),
		None
	);
}

#[test]
fn a_diff_shows_as_many_unchanged_lines_around_a_change_as_asked() {
	let mut rng = TestRng::new("place diff context");
	let (library, folder, root, revisions) = with_history("place diff context", &mut rng);
	let personal = library.personal_space();
	let patch = |diffs: &[nibkeep_node::FileDiff], path: &str| {
		let diff = diffs.iter().find(|diff| diff.path == path).expect("a diff");
		diff.patch.clone().expect("a text diff")
	};
	// Three lines unless asked, as Git shows.
	assert_eq!(nibkeep_node::DIFF_CONTEXT, 3);
	let unasked = library
		.revision_diff(personal, revisions[2], false)
		.expect("diffs")
		.expect("a revision");
	assert!(
		patch(&unasked, "notes.md").contains(" TWO\n"),
		"{unasked:?}"
	);
	// None: the changed lines alone.
	let none = library
		.revision_diff_with_context(personal, revisions[2], (false, 0))
		.expect("diffs")
		.expect("a revision");
	let none = patch(&none, "notes.md");
	assert!(none.contains("@@ -4 +4 @@\n-four\n+FOUR\n"), "{none}");
	assert!(!none.contains("three"), "{none}");
	// One, and the copy's diff takes it too.
	write(&root, "notes.md", "ONE\nTWO\nthree\nFOUR\n");
	let one = library
		.folder_diff_with_context(personal, folder, None, (false, 1))
		.expect("diffs");
	let one = patch(&one, "notes.md");
	assert!(one.contains("@@ -1,2 +1,2 @@\n-one\n+ONE\n TWO\n"), "{one}");
	assert!(!one.contains("three"), "{one}");
	// More than the file has: all of it, between two revisions too.
	let all = library
		.folder_diff_with_context(
			personal,
			folder,
			Some((
				FolderPoint::Revision(revisions[1]),
				FolderPoint::Revision(revisions[2]),
			)),
			(false, usize::MAX),
		)
		.expect("diffs");
	let all = patch(&all, "notes.md");
	assert!(
		all.contains("@@ -1,4 +1,4 @@\n one\n TWO\n three\n"),
		"{all}"
	);
}

#[test]
fn blame_names_the_revision_that_last_changed_each_line_across_moves() {
	let mut rng = TestRng::new("place blame");
	let (mut library, folder, root, revisions) = with_history("place blame", &mut rng);
	let personal = library.personal_space();
	library
		.move_in_folder(
			personal,
			folder,
			("notes.md", "docs/notes.md"),
			now() + 4_000,
			&mut rng,
		)
		.expect("moves");
	write(&root, "docs/notes.md", "one\nTWO\nthree\nFOUR\nfive\n");
	let fourth = library
		.commit_place(
			personal,
			folder,
			&Commit::new(Some("Fourth")),
			now() + 5_000,
			&mut rng,
		)
		.expect("commits");
	let blame = library
		.folder_blame(personal, folder, "docs/notes.md")
		.expect("blames");
	let lines: Vec<(&str, Option<EntityId>)> = blame
		.iter()
		.map(|line| (line.text.as_str(), line.revision))
		.collect();
	assert_eq!(
		lines,
		[
			("one", Some(revisions[0])),
			("TWO", Some(revisions[1])),
			("three", Some(revisions[0])),
			("FOUR", Some(revisions[2])),
			("five", Some(fourth.revision.expect("a revision"))),
		]
	);
	assert!(blame.iter().all(|line| line.author.is_some()));
}

#[test]
fn a_view_of_a_moment_between_a_commit_s_parts_shows_the_folder_before_it() {
	let mut rng = TestRng::new("place moment apart");
	let (_, mut library) = library("place moment apart", &mut rng);
	let root = scratch("place moment apart, files");
	for path in ["a.txt", "b.txt"] {
		write(&root, path, "before\n");
	}
	let personal = library.personal_space();
	let started = library
		.start_place(personal, &root, None, now() + 1_000, &mut rng)
		.expect("starts");
	for path in ["a.txt", "b.txt"] {
		write(&root, path, "after\n");
	}
	// The commit and a.txt's part at its moment, and b.txt's part later, as the parts of
	// another device's commit may say.
	let committed = library
		.commit_place(
			personal,
			started.folder,
			&Commit::new(Some("Both")).cut_after(1),
			now() + 2_000,
			&mut rng,
		)
		.expect("commits");
	assert_eq!(committed.revision, None, "it is not whole");
	let a = library
		.folder_entries(personal, started.folder)
		.expect("reads")
		.into_iter()
		.find(|entry| entry.path == "a.txt")
		.expect("a.txt")
		.entity;
	let after = values(&library, a, &CONTENT);
	let b = library
		.folder_entries(personal, started.folder)
		.expect("reads")
		.into_iter()
		.find(|entry| entry.path == "b.txt")
		.expect("b.txt")
		.entity;
	library
		.edit_entity(
			personal,
			b,
			vec![Edit::Set(CONTENT, after)],
			&today(),
			now() + 5_000,
			&mut rng,
		)
		.expect("records the last part");
	// Between its parts, the folder is as it was before the commit; after them, with it.
	for (moment, a) in [(now() + 3_000, "before\n"), (now() + 6_000, "after\n")] {
		let into = new_folder(&format!("place moment apart, at {moment}"));
		library
			.write_folder(
				personal,
				started.folder,
				&into,
				FolderPoint::AsOf(moment),
				now() + 7_000,
				&mut rng,
			)
			.expect("writes");
		assert_eq!(read(&into, "a.txt"), a, "at {moment}");
	}
}

#[test]
fn a_view_of_a_moment_shows_a_commit_in_parts_whole_or_not_at_all() {
	let mut rng = TestRng::new("place moment");
	let (_, mut library) = library("place moment", &mut rng);
	let root = scratch("place moment, files");
	let files = ["a.txt", "b.txt", "c.txt", "d.txt", "e.txt"];
	for path in files {
		write(&root, path, "before\n");
	}
	let personal = library.personal_space();
	let started = library
		.start_place(personal, &root, None, now() + 1_000, &mut rng)
		.expect("starts");
	for path in files {
		write(&root, path, "after\n");
	}
	let committed = library
		.commit_place(
			personal,
			started.folder,
			&Commit::new(Some("All")),
			now() + 2_000,
			&mut rng,
		)
		.expect("commits");
	assert_eq!(committed.parts, files.len(), "a part for each file");
	// The parts share the moment of the commit: a moment before it shows none of them,
	// and its moment shows all.
	for (moment, content) in [(now() + 1_999, "before\n"), (now() + 2_000, "after\n")] {
		let into = new_folder(&format!("place moment, at {moment}"));
		library
			.write_folder(
				personal,
				started.folder,
				&into,
				FolderPoint::AsOf(moment),
				now() + 3_000,
				&mut rng,
			)
			.expect("writes");
		for path in files {
			assert_eq!(read(&into, path), content, "{path} at {moment}");
		}
	}
	// The log shows the commit once, with its message and every file.
	let log = library
		.folder_log(personal, started.folder, None)
		.expect("reads the log");
	assert_eq!(log[0].revision, committed.revision);
	assert_eq!(log[0].message.as_deref(), Some("All"));
	assert_eq!(log[0].part, None, "every part is here");
	assert_eq!(log[0].changes.len(), files.len());
}

#[test]
fn a_folder_is_written_into_a_folder_of_its_own_as_it_is_or_was() {
	let mut rng = TestRng::new("place write");
	let (library, folder, _root, revisions) = with_history("place write", &mut rng);
	let personal = library.personal_space();
	let first = new_folder("place write, first");
	let mut library = library;
	let written = library
		.write_folder(
			personal,
			folder,
			&first,
			FolderPoint::Revision(revisions[0]),
			now() + 4_000,
			&mut rng,
		)
		.expect("writes");
	assert_eq!(written.written, ["keep.txt", "notes.md", "old.txt"]);
	assert_eq!(read(&first, "notes.md"), "one\ntwo\nthree\nfour\n");
	// A picture of the past, not a copy to commit from.
	assert!(library.place_at(personal, &first).expect("looks").is_none());
	let second = new_folder("place write, second");
	library
		.write_folder(
			personal,
			folder,
			&second,
			FolderPoint::AsOf(now() + 2_500),
			now() + 4_000,
			&mut rng,
		)
		.expect("writes");
	assert_eq!(read(&second, "notes.md"), "one\nTWO\nthree\nfour\n");
	assert!(second.join("new.txt").exists());
	// Never over what is there, nor the folder as it is where this device has its copy.
	assert!(matches!(
		library.write_folder(
			personal,
			folder,
			&first,
			FolderPoint::Revision(revisions[1]),
			now() + 5_000,
			&mut rng
		),
		Err(NodeError::FolderNotEmpty(_))
	));
	assert!(matches!(
		library.write_folder(
			personal,
			folder,
			&new_folder("place write, now"),
			FolderPoint::Now,
			now() + 5_000,
			&mut rng
		),
		Err(NodeError::PlaceHereAlready(_))
	));
}

#[test]
fn a_folder_written_at_a_revision_holds_what_its_author_had_and_nothing_concurrent() {
	let mut rng = TestRng::new("place write at revision");
	let (_, mut laptop) = library("place write at revision, laptop", &mut rng);
	let root = scratch("place write at revision, place");
	write(&root, "a.txt", "a\n");
	write(&root, "c.txt", "c\n");
	let personal = laptop.personal_space();
	let folder = laptop
		.start_place(personal, &root, None, now() + 1_000, &mut rng)
		.expect("starts")
		.folder;
	let desk_directory = new_folder("place write at revision, desk");
	let code = nibkeep_node::PairingCode::generate(&mut rng);
	let (paired, joined) = common::pair_with(&mut laptop, &desk_directory, &code, &code, &mut rng);
	paired.expect("the laptop paired");
	let mut desk = joined.expect("the desk joined").library;
	// Offline, the desk moves a.txt, before the laptop's next commit, which does not see it.
	let a = at_path(&desk, folder, "a.txt");
	desk.edit_entity(
		personal,
		a,
		placing(folder, "b.txt"),
		&today(),
		now() + 2_000,
		&mut rng,
	)
	.expect("moves it");
	write(&root, "c.txt", "c, edited\n");
	let commit = laptop
		.commit_place(
			personal,
			folder,
			&Commit::new(Some("Edit c")),
			now() + 3_000,
			&mut rng,
		)
		.expect("commits");
	let (first, second) = common::sync_in_memory(&mut desk, &mut laptop, now() + 4_000, (1, 2));
	first.expect("the desk synced");
	second.expect("the laptop synced");
	let at = new_folder("place write at revision, at");
	laptop
		.write_folder(
			personal,
			folder,
			&at,
			FolderPoint::Revision(commit.revision.expect("a revision")),
			now() + 5_000,
			&mut rng,
		)
		.expect("writes");
	assert!(
		at.join("a.txt").exists(),
		"the desk's move is no part of it"
	);
	assert!(!at.join("b.txt").exists());
	assert_eq!(read(&at, "c.txt"), "c, edited\n");
	// As of a moment, the library's record includes what came from the desk by then: the
	// devices' clocks moved on to the pairing's.
	let as_of = new_folder("place write at revision, as of");
	laptop
		.write_folder(
			personal,
			folder,
			&as_of,
			FolderPoint::AsOf(now() + 120_000),
			now() + 5_000,
			&mut rng,
		)
		.expect("writes");
	assert!(as_of.join("b.txt").exists());
}

#[test]
fn a_device_without_a_copy_writes_the_folder_as_it_is_and_keeps_it() {
	let mut rng = TestRng::new("place written elsewhere");
	let (_, mut laptop) = library("place written elsewhere, laptop", &mut rng);
	let root = scratch("place written elsewhere, place");
	write(&root, "notes.md", "# Notes\n");
	write(&root, "docs/plan.md", "Plan\n");
	let personal = laptop.personal_space();
	let folder = laptop
		.start_place(personal, &root, None, now() + 1_000, &mut rng)
		.expect("starts")
		.folder;
	let desk_directory = new_folder("place written elsewhere, desk");
	let code = nibkeep_node::PairingCode::generate(&mut rng);
	let (paired, joined) = common::pair_with(&mut laptop, &desk_directory, &code, &code, &mut rng);
	paired.expect("the laptop paired");
	let mut desk = joined.expect("the desk joined").library;
	let copy = new_folder("place written elsewhere, copy");
	let written = desk
		.write_folder(
			personal,
			folder,
			&copy,
			FolderPoint::Now,
			now() + 2_000,
			&mut rng,
		)
		.expect("writes");
	assert_eq!(written.written, ["docs/plan.md", "notes.md"]);
	assert_eq!(read(&copy, "docs/plan.md"), "Plan\n");
	let here = desk
		.place_at(personal, &copy)
		.expect("looks")
		.expect("the desk's copy");
	assert_eq!(here.id, folder);
	let status = desk.place_status(personal, folder).expect("status");
	nibkeep_testkit::assert_empty!(status.changes);
	nibkeep_testkit::assert_empty!(status.behind);
}

#[test]
fn restore_writes_an_older_version_or_a_deleted_file_into_the_copy_and_records_nothing() {
	let mut rng = TestRng::new("place restore");
	let (mut library, folder, root, revisions) = with_history("place restore", &mut rng);
	let personal = library.personal_space();
	let changes_before = library.status().expect("status").spaces[0].changes;
	// A file deleted from the space comes back into the copy, to commit.
	let restored = library
		.restore_in_folder(personal, folder, "old.txt", FolderPoint::Now)
		.expect("restores");
	assert_eq!(restored.written, ["old.txt"]);
	assert_eq!(read(&root, "old.txt"), "Old\n");
	// An older version, as a revision's author had it.
	library
		.restore_in_folder(
			personal,
			folder,
			"notes.md",
			FolderPoint::Revision(revisions[0]),
		)
		.expect("restores");
	assert_eq!(read(&root, "notes.md"), "one\ntwo\nthree\nfour\n");
	assert_eq!(
		library.status().expect("status").spaces[0].changes,
		changes_before,
		"nothing recorded"
	);
	let status = library.place_status(personal, folder).expect("status");
	assert_eq!(
		changes(&status.changes),
		[
			("notes.md".to_owned(), Change::Edited),
			("old.txt".to_owned(), Change::New),
		]
	);
	// What a revision's author had at a path is what is restored there.
	assert!(matches!(
		library.restore_in_folder(
			personal,
			folder,
			"kept/keep.txt",
			FolderPoint::Revision(revisions[0])
		),
		Err(NodeError::NotInFolder(_))
	));
	// Committing a deleted file restored brings back its file, with its history.
	let old_before = library
		.folder_log(personal, folder, Some("old.txt"))
		.expect("reads")
		.len();
	library
		.commit_place(
			personal,
			folder,
			&Commit::new(None).with_paths(vec!["old.txt".to_owned()]),
			now() + 4_000,
			&mut rng,
		)
		.expect("commits");
	let old_after = library
		.folder_log(personal, folder, Some("old.txt"))
		.expect("reads")
		.len();
	assert_eq!(old_after, old_before + 1, "the same file, with its history");
}

#[test]
fn revert_undoes_a_revision_alone_keeping_what_later_revisions_changed() {
	let mut rng = TestRng::new("place revert");
	let (library, folder, root, revisions) = with_history("place revert", &mut rng);
	let personal = library.personal_space();
	let changes_before = library.status().expect("status").spaces[0].changes;
	let reverted = library
		.revert_in_folder(personal, folder, revisions[1])
		.expect("reverts the second revision");
	nibkeep_testkit::assert_empty!(reverted.conflicts);
	// Its edit of line two goes; the third revision's edit of line four stays.
	assert_eq!(read(&root, "notes.md"), "one\ntwo\nthree\nFOUR\n");
	assert!(!root.join("new.txt").exists(), "the file it added goes");
	assert_eq!(
		library.status().expect("status").spaces[0].changes,
		changes_before,
		"nothing recorded"
	);
	// Reverting the third: the moved file goes back, the deleted one comes back.
	write(&root, "notes.md", "one\nTWO\nthree\nFOUR\n");
	write(&root, "new.txt", "New\n");
	let reverted = library
		.revert_in_folder(personal, folder, revisions[2])
		.expect("reverts the third revision");
	nibkeep_testkit::assert_empty!(reverted.conflicts);
	assert!(root.join("keep.txt").exists());
	assert!(!root.join("kept/keep.txt").exists());
	assert_eq!(read(&root, "old.txt"), "Old\n");
	assert_eq!(read(&root, "notes.md"), "one\nTWO\nthree\nfour\n");
}

#[test]
fn revert_marks_where_later_edits_clash() {
	let mut rng = TestRng::new("place revert clash");
	let (mut library, folder, root, revisions) = with_history("place revert clash", &mut rng);
	let personal = library.personal_space();
	write(&root, "notes.md", "one\nTwo, again\nthree\nFOUR\n");
	library
		.commit_place(
			personal,
			folder,
			&Commit::new(Some("Fourth")),
			now() + 4_000,
			&mut rng,
		)
		.expect("commits");
	let reverted = library
		.revert_in_folder(personal, folder, revisions[1])
		.expect("reverts");
	assert_eq!(reverted.conflicts, ["notes.md"]);
	let merged = read(&root, "notes.md");
	assert!(
		merged.contains("<<<<<<<") && merged.contains(">>>>>>>"),
		"{merged}"
	);
	assert!(
		merged.contains("Two, again") && merged.contains("two"),
		"{merged}"
	);
}

#[test]
fn what_a_change_says_is_never_written_outside_the_place_or_into_git_or_the_library() {
	let mut rng = TestRng::new("place write unsafe");
	let (_, mut library) = library("place write unsafe", &mut rng);
	let root = scratch("place write unsafe, place");
	write(&root, "a.txt", "a");
	write(&root, "b.txt", "b");
	write(&root, "c.txt", "c");
	let personal = library.personal_space();
	let folder = library
		.start_place(personal, &root, None, now() + 1_000, &mut rng)
		.expect("starts")
		.folder;
	// As a hostile replica could, paths that leave the folder or name Git's folder.
	let git = common::make_folder(&mut library, (folder, ".git"), now() + 2_000, &mut rng);
	let nib = common::make_folder(&mut library, (folder, ".nib"), now() + 2_000, &mut rng);
	for (path, home, name) in [
		("a.txt", folder, "../escaped.txt"),
		("b.txt", git, "post-checkout"),
		("c.txt", nib, "keys.cbor"),
	] {
		let entity = at_path(&library, folder, path);
		library
			.edit_entity(
				personal,
				entity,
				placing(home, name),
				&today(),
				now() + 2_000,
				&mut rng,
			)
			.expect("records the path");
	}
	let parent = new_folder("place write unsafe, parent");
	fs::create_dir(&parent).expect("makes a folder");
	let copy = parent.join("copy");
	let written = library
		.write_folder(
			personal,
			folder,
			&copy,
			FolderPoint::AsOf(now() + 3_000),
			now() + 3_000,
			&mut rng,
		)
		.expect("writes");
	nibkeep_testkit::assert_empty!(written.written);
	assert!(!parent.join("escaped.txt").exists());
	assert!(!copy.join(".git").exists());
	assert!(!copy.join(".nib").exists());
}

/// Names that a hostile replica could give files: each leads out of the place, some only on
/// Windows, or into Git's folder or the library's.
const HOSTILE: [&str; 11] = [
	"..",
	"../escaped.txt",
	"a/../../escaped.txt",
	"a\\..\\..\\escaped.txt",
	"C:escaped.txt",
	".git",
	".GIT",
	"GIT~1",
	".nib",
	".nib/keys.cbor",
	"tool/.git/config",
];

/// A place, alone in a folder, whose files a hostile replica gave [`HOSTILE`] names, or put into
/// folders of such names, once each was committed and then edited. The place takes none of it in
/// by itself. `good.txt` was moved to `better.txt` by the same means.
struct Hostile {
	library: Library,
	folder: EntityId,
	parent: PathBuf,
	root: PathBuf,
	/// The revision that edited every file.
	edited: EntityId,
	at: u64,
	rng: TestRng,
}

impl Hostile {
	fn new(name: &str) -> Self {
		let mut rng = TestRng::new(name);
		let (_, mut library) = library(name, &mut rng);
		let parent = scratch(&format!("{name}, parent"));
		let root = parent.join("copy");
		write(&root, "tool/.git/HEAD", "ref: refs/heads/main\n");
		write(&root, "tool/.git/config", "Git's\n");
		let in_folders = [
			("in-up", "escaped.txt"),
			("in-git", "config"),
			("in-nib", "x"),
		];
		let files: Vec<String> = (0..HOSTILE.len())
			.map(|number| format!("{number}.txt"))
			.chain(in_folders.map(|(file, _)| file.to_owned()))
			.chain(["good.txt".to_owned()])
			.collect();
		for file in &files {
			write(&root, file, "first\n");
		}
		let personal = library.personal_space();
		let folder = library
			.start_place(personal, &root, None, now() + 1_000, &mut rng)
			.expect("starts")
			.folder;
		for file in &files {
			write(&root, file, "first\nsecond\n");
		}
		let at = now() + 2_000;
		let edited = commit(&mut library, folder, at, &mut rng);
		let at = at + 1_000;
		let mut folder_in =
			|inside, name| common::make_folder(&mut library, (inside, name), at, &mut rng);
		let tool = folder_in(folder, "tool");
		let homes = [
			folder_in(folder, ".."),
			folder_in(tool, ".git"),
			folder_in(folder, ".nib"),
		];
		let named = (files.iter().zip(HOSTILE)).map(|(file, name)| (file.as_str(), folder, name));
		let placed = (in_folders.into_iter().zip(homes))
			.map(|((file, name), home)| (file, home, name))
			.chain([("good.txt", folder, "better.txt")]);
		for (file, home, name) in named.chain(placed) {
			let entity = at_path(&library, folder, file);
			library
				.edit_entity(
					personal,
					entity,
					placing(home, name),
					&today(),
					at,
					&mut rng,
				)
				.expect("records the path");
		}
		Self {
			library,
			folder,
			parent,
			root,
			edited,
			at,
			rng,
		}
	}

	fn update(&self) {
		(self.library)
			.update_place(self.library.personal_space(), self.folder)
			.expect("updates");
	}

	/// Asserts that nothing is beside the place, nor in it where Git or the library would look,
	/// nor where the name with a drive leads on Windows; and that `better.txt` came and holds
	/// `text`, so that names were taken in.
	fn assert_nothing_escaped(&self, text: &str) {
		let names = |folder: &Path| -> Vec<String> {
			let mut names: Vec<String> = (fs::read_dir(folder).expect("lists"))
				.map(|entry| entry.expect("an entry").file_name())
				.map(|name| name.to_string_lossy().into_owned())
				.collect();
			names.sort();
			names
		};
		assert_eq!(names(&self.parent), ["copy"]);
		let held = names(&self.root);
		for name in &held {
			let lower = name.to_ascii_lowercase();
			assert!(
				![".git", "git~1", ".nib"].contains(&lower.as_str()),
				"{held:?}"
			);
		}
		assert_eq!(names(&self.root.join("tool/.git")), ["HEAD", "config"]);
		assert_eq!(read(&self.root, "tool/.git/config"), "Git's\n");
		assert!(!Path::new("C:escaped.txt").exists());
		assert_eq!(read(&self.root, "better.txt"), text);
	}
}

#[test]
fn an_update_writes_no_hostile_name_outside_the_place_or_into_git_or_the_library() {
	let hostile = Hostile::new("place hostile names, update");
	hostile.update();
	hostile.assert_nothing_escaped("first\nsecond\n");
}

#[test]
fn a_live_place_writes_no_hostile_name_outside_it_or_into_git_or_the_library() {
	let mut hostile = Hostile::new("place hostile names, live");
	let personal = hostile.library.personal_space();
	let (folder, at) = (hostile.folder, hostile.at);
	(hostile.library)
		.set_place_mode(
			personal,
			folder,
			nibkeep_node::PlaceMode::Live,
			at + 1_000,
			&mut hostile.rng,
		)
		.expect("sets it live");
	for pass in 2..4 {
		(hostile.library)
			.keep_in_step(
				personal,
				folder,
				nibkeep_node::Keeping::new(),
				at + pass * 1_000,
				&mut hostile.rng,
			)
			.expect("keeps in step");
	}
	hostile.assert_nothing_escaped("first\nsecond\n");
}

#[test]
fn a_restore_writes_no_hostile_name_outside_the_place_or_into_git_or_the_library() {
	let hostile = Hostile::new("place hostile names, restore");
	let personal = hostile.library.personal_space();
	hostile.update();
	fs::remove_file(hostile.root.join("better.txt")).expect("deletes");
	let listed: Vec<String> = (hostile.library)
		.folder_entries(personal, hostile.folder)
		.expect("lists")
		.into_iter()
		.map(|entry| entry.path)
		.collect();
	// A folder may hold it, but for one on Windows, so that nothing but the writing refuses it.
	assert!(listed.iter().any(|path| path == "C:escaped.txt"));
	for path in (listed.iter().map(String::as_str)).chain(HOSTILE) {
		for point in [FolderPoint::Now, FolderPoint::AsOf(hostile.at)] {
			// Refused or skipped, as the name is.
			let _ = (hostile.library).restore_in_folder(personal, hostile.folder, path, point);
		}
	}
	hostile.assert_nothing_escaped("first\nsecond\n");
}

#[test]
fn a_revert_writes_no_hostile_name_outside_the_place_or_into_git_or_the_library() {
	let hostile = Hostile::new("place hostile names, revert");
	let personal = hostile.library.personal_space();
	hostile.update();
	(hostile.library)
		.revert_in_folder(personal, hostile.folder, hostile.edited)
		.expect("reverts");
	hostile.assert_nothing_escaped("first\n");
}

/// A folder with one commit of `files` and the library, as bytes; the first revision is
/// returned.
fn with_bytes(
	name: &str,
	files: &[(&str, &[u8])],
	rng: &mut TestRng,
) -> (Library, EntityId, PathBuf, EntityId) {
	let (_, mut library) = library(name, rng);
	let root = scratch(&format!("{name}, place"));
	for (path, bytes) in files {
		let path = root.join(path);
		fs::create_dir_all(path.parent().expect("a folder")).expect("makes folders");
		fs::write(&path, bytes).expect("writes");
	}
	let personal = library.personal_space();
	let started = library
		.start_place(personal, &root, None, now() + 1_000, rng)
		.expect("starts");
	(
		library,
		started.folder,
		root,
		started.committed.revision.expect("a revision"),
	)
}

/// Commits what changed, at a moment.
fn commit(library: &mut Library, folder: EntityId, at: u64, rng: &mut TestRng) -> EntityId {
	let personal = library.personal_space();
	library
		.commit_place(personal, folder, &Commit::new(None), at, rng)
		.expect("commits")
		.revision
		.expect("a revision")
}

#[test]
fn revert_keeps_text_in_any_encoding_byte_for_byte() {
	let mut rng = TestRng::new("place revert encoding");
	// Latin-1: no zero byte, so text, but not UTF-8.
	let latin = b"caf\xe9 one\ntwo\nkept\nna\xefve four\n";
	let (mut library, folder, root, _) =
		with_bytes("place revert encoding", &[("notes.txt", latin)], &mut rng);
	let personal = library.personal_space();
	fs::write(
		root.join("notes.txt"),
		b"caf\xe9 one\nTWO\nkept\nna\xefve four\n",
	)
	.expect("writes");
	let second = commit(&mut library, folder, now() + 2_000, &mut rng);
	fs::write(
		root.join("notes.txt"),
		b"caf\xe9 one\nTWO\nkept\nna\xefve FOUR\n",
	)
	.expect("writes");
	commit(&mut library, folder, now() + 3_000, &mut rng);
	let reverted = library
		.revert_in_folder(personal, folder, second)
		.expect("reverts");
	nibkeep_testkit::assert_empty!(reverted.conflicts);
	assert_eq!(
		fs::read(root.join("notes.txt")).expect("reads"),
		b"caf\xe9 one\ntwo\nkept\nna\xefve FOUR\n"
	);
}

#[test]
fn revert_never_writes_over_edits_not_committed() {
	let mut rng = TestRng::new("place revert edited");
	let (library, folder, root, revisions) = with_history("place revert edited", &mut rng);
	let personal = library.personal_space();
	write(&root, "notes.md", "one\nTWO\nthree\nFOUR\nmine\n");
	assert!(matches!(
		library.revert_in_folder(personal, folder, revisions[1]),
		Err(NodeError::EditedCopy(_))
	));
	assert_eq!(read(&root, "notes.md"), "one\nTWO\nthree\nFOUR\nmine\n");
}

#[cfg(unix)]
#[test]
fn revert_of_a_file_made_a_link_brings_the_file_back() {
	let mut rng = TestRng::new("place revert link");
	let (mut library, folder, root, _) = with_bytes(
		"place revert link",
		&[("x", b"a file\n"), ("target.txt", b"target\n")],
		&mut rng,
	);
	let personal = library.personal_space();
	fs::remove_file(root.join("x")).expect("deletes");
	std::os::unix::fs::symlink("target.txt", root.join("x")).expect("links");
	let linked = commit(&mut library, folder, now() + 2_000, &mut rng);
	let reverted = library
		.revert_in_folder(personal, folder, linked)
		.expect("reverts");
	nibkeep_testkit::assert_empty!(reverted.conflicts);
	let metadata = fs::symlink_metadata(root.join("x")).expect("something at x");
	assert!(metadata.is_file(), "{reverted:?}");
	assert_eq!(read(&root, "x"), "a file\n");
}

#[cfg(unix)]
#[test]
fn revert_of_an_executable_bit_takes_it_back() {
	use std::os::unix::fs::PermissionsExt;
	let mut rng = TestRng::new("place revert executable");
	let (mut library, folder, root, _) = with_bytes(
		"place revert executable",
		&[("run.sh", b"#!/bin/sh\n")],
		&mut rng,
	);
	let personal = library.personal_space();
	fs::set_permissions(root.join("run.sh"), fs::Permissions::from_mode(0o755)).expect("chmod");
	let chmod = commit(&mut library, folder, now() + 2_000, &mut rng);
	library
		.revert_in_folder(personal, folder, chmod)
		.expect("reverts");
	let mode = fs::metadata(root.join("run.sh"))
		.expect("reads")
		.permissions()
		.mode();
	assert_eq!(mode & 0o111, 0, "{mode:o}");
}

#[cfg(unix)]
#[test]
fn an_executable_bit_taken_away_shows_in_the_log_and_reverts() {
	use nibkeep_std::EXECUTABLE;
	use std::os::unix::fs::PermissionsExt;
	let mut rng = TestRng::new("place log executable cleared");
	let (mut library, folder, root, _) = with_bytes(
		"place log executable cleared",
		&[("run.sh", b"#!/bin/sh\n")],
		&mut rng,
	);
	let personal = library.personal_space();
	fs::set_permissions(root.join("run.sh"), fs::Permissions::from_mode(0o755)).expect("chmod");
	commit(&mut library, folder, now() + 2_000, &mut rng);
	fs::set_permissions(root.join("run.sh"), fs::Permissions::from_mode(0o644)).expect("chmod");
	let cleared = commit(&mut library, folder, now() + 3_000, &mut rng);
	// Taken away, the bit is stated false, rather than retracted with nothing in its place.
	let script = at_path(&library, folder, "run.sh");
	assert_eq!(
		common::values(&library, script, &EXECUTABLE),
		[Value::Boolean(false)]
	);
	let log = library.folder_log(personal, folder, None).expect("reads");
	assert_eq!(log[0].revision, Some(cleared));
	assert_eq!(
		changes(&log[0].changes),
		[("run.sh".to_owned(), Change::Executable(false))]
	);
	library
		.revert_in_folder(personal, folder, cleared)
		.expect("reverts");
	let mode = fs::metadata(root.join("run.sh"))
		.expect("reads")
		.permissions()
		.mode();
	assert_eq!(mode & 0o111, 0o111, "{mode:o}");
}

#[test]
fn edits_that_no_save_can_keep_go_beside_the_copy() {
	let mut rng = TestRng::new("place restore aside");
	let files: [(&str, &[u8]); 1] = [("kept/keep.txt", b"Keep\n")];
	let (library, folder, root, _) = with_bytes("place restore aside", &files, &mut rng);
	let personal = library.personal_space();
	// A copy with edits not committed that no save can keep has them beside it, as Mercurial's
	// revert does, under a name of its own each time.
	declare_free_space(library.directory(), Some(0));
	write(&root, "kept/keep.txt", "Keep, edited\n");
	let restored = library
		.restore_in_folder(personal, folder, "kept/keep.txt", FolderPoint::Now)
		.expect("restores");
	assert_eq!(restored.written, ["kept/keep.txt"]);
	assert_eq!(
		restored.aside,
		[("kept/keep.txt".to_owned(), "kept/keep.txt.orig".to_owned())]
	);
	assert_eq!(read(&root, "kept/keep.txt"), "Keep\n");
	assert_eq!(read(&root, "kept/keep.txt.orig"), "Keep, edited\n");
	write(&root, "kept/keep.txt", "Keep, edited again\n");
	let restored = library
		.restore_in_folder(personal, folder, "kept/keep.txt", FolderPoint::Now)
		.expect("restores");
	assert_eq!(
		restored.aside,
		[(
			"kept/keep.txt".to_owned(),
			"kept/keep.txt.orig-2".to_owned()
		)]
	);
	assert_eq!(read(&root, "kept/keep.txt.orig"), "Keep, edited\n");
	assert_eq!(read(&root, "kept/keep.txt.orig-2"), "Keep, edited again\n");
	declare_free_space(library.directory(), None);
	// No commit takes in the edits set aside: the status shows them until they are gone.
	let status = library.place_status(personal, folder).expect("status");
	nibkeep_testkit::assert_empty!(status.changes);
	let shown: Vec<&str> = status
		.skipped
		.iter()
		.map(|(path, _)| path.as_str())
		.collect();
	assert_eq!(shown, ["kept/keep.txt.orig", "kept/keep.txt.orig-2"]);
}

#[test]
fn edits_a_restore_keeps_never_take_a_path_of_the_folder() {
	let mut rng = TestRng::new("place restore beside");
	let (library, folder, root, _) = with_bytes(
		"place restore beside",
		&[
			(
				"docs/a.txt",
				b"a
",
			),
			(
				"docs/a.txt.orig",
				b"the space's
",
			),
		],
		&mut rng,
	);
	let personal = library.personal_space();
	// The folder's own docs/a.txt.orig is not here, and docs/a.txt is edited.
	fs::remove_file(root.join("docs/a.txt.orig")).expect("deletes");
	fs::write(
		root.join("docs/a.txt"),
		"edited
",
	)
	.expect("writes");
	declare_free_space(library.directory(), Some(0));
	let restored = library
		.restore_in_folder(personal, folder, "docs", FolderPoint::Now)
		.expect("restores");
	declare_free_space(library.directory(), None);
	assert_eq!(
		restored.aside,
		[("docs/a.txt".to_owned(), "docs/a.txt.orig-2".to_owned())]
	);
	assert_eq!(
		read(&root, "docs/a.txt"),
		"a
"
	);
	assert_eq!(
		read(&root, "docs/a.txt.orig"),
		"the space's
"
	);
	assert_eq!(
		read(&root, "docs/a.txt.orig-2"),
		"edited
"
	);
}

#[test]
fn restore_brings_back_the_file_deleted_last_at_a_path() {
	let mut rng = TestRng::new("place restore latest");
	let (mut library, folder, root, _) = with_bytes(
		"place restore latest",
		&[("notes.txt", b"first\n"), ("keep.txt", b"k")],
		&mut rng,
	);
	let personal = library.personal_space();
	fs::remove_file(root.join("notes.txt")).expect("deletes");
	commit(&mut library, folder, now() + 2_000, &mut rng);
	fs::write(root.join("notes.txt"), "second\n").expect("writes");
	commit(&mut library, folder, now() + 3_000, &mut rng);
	fs::remove_file(root.join("notes.txt")).expect("deletes");
	commit(&mut library, folder, now() + 4_000, &mut rng);
	library
		.restore_in_folder(personal, folder, "notes.txt", FolderPoint::Now)
		.expect("restores");
	assert_eq!(read(&root, "notes.txt"), "second\n");
}

#[test]
fn what_is_sealed_for_the_secrets_is_never_written_in_plain() {
	let mut rng = TestRng::new("place secret content");
	let (mut library, folder, root, _) = with_bytes(
		"place secret content",
		&[("a.txt", b"a"), ("b.txt", b"b")],
		&mut rng,
	);
	let personal = library.personal_space();
	library
		.set_up_secrets(
			&nibkeep_node::NewProtection::Passphrase(
				"tr0ub4dor",
				nibkeep_node::PassphraseParams::new(64, 1, 1).expect("valid"),
			),
			now() + 2_000,
			&mut rng,
		)
		.expect("sets up the secrets");
	let secret = library
		.add_secret_file(
			personal,
			"passport.pdf",
			b"s3ntinel".as_slice(),
			&[],
			now() + 3_000,
			&mut rng,
		)
		.expect("adds a secret file");
	// As a hostile replica could, a file of the folder names the secret content.
	let a = at_path(&library, folder, "a.txt");
	library
		.edit_entity(
			personal,
			a,
			vec![Edit::Set(
				nibkeep_std::CONTENT,
				vec![Value::content(secret.content)],
			)],
			&today(),
			now() + 4_000,
			&mut rng,
		)
		.expect("names it");
	fs::remove_file(root.join("a.txt")).expect("deletes the copy");
	let restored = library
		.restore_in_folder(personal, folder, "a.txt", FolderPoint::Now)
		.expect("restores what it can");
	nibkeep_testkit::assert_empty!(restored.written);
	assert!(!root.join("a.txt").exists());
}

#[test]
fn a_file_moved_to_another_folder_is_in_that_one_alone() {
	let mut rng = TestRng::new("place changed");
	let (mut library, folder, _root, _) = with_bytes(
		"place changed",
		&[("a.txt", b"a"), ("b.txt", b"b")],
		&mut rng,
	);
	let personal = library.personal_space();
	let top = nibkeep_files::top(personal);
	let other = common::make_folder(&mut library, (top, "other"), now() + 2_000, &mut rng);
	let a = at_path(&library, folder, "a.txt");
	library
		.edit_entity(
			personal,
			a,
			placing(other, "a.txt"),
			&today(),
			now() + 3_000,
			&mut rng,
		)
		.expect("moves it to the other folder");
	let paths: Vec<String> = library
		.folder_entries(personal, folder)
		.expect("reads")
		.into_iter()
		.map(|entry| entry.path)
		.collect();
	assert_eq!(paths, ["b.txt"]);
	assert!(matches!(
		library.write_folder(
			personal,
			a,
			&new_folder("place changed, not a folder"),
			FolderPoint::Now,
			now() + 4_000,
			&mut rng
		),
		Err(NodeError::NotAFolder(_))
	));
}

#[test]
fn a_restore_sets_edits_aside_onto_nothing_that_comes_there_meanwhile() {
	let mut rng = TestRng::new("place restore raced");
	let (library, folder, root, _) =
		with_bytes("place restore raced", &[("a.txt", b"a\n")], &mut rng);
	let personal = library.personal_space();
	write(&root, "a.txt", "a, edited\n");
	let place = root.join("a.txt.orig");
	let arrives = place.clone();
	before_placing_at(&place, move || {
		fs::write(arrives, "another program's\n").expect("writes");
	});
	declare_free_space(library.directory(), Some(0));
	let restored = library
		.restore_in_folder(personal, folder, "a.txt", FolderPoint::Now)
		.expect("restores the rest");
	declare_free_space(library.directory(), None);
	nibkeep_testkit::assert_empty!(restored.written);
	assert_eq!(
		restored.skipped,
		[("a.txt".to_owned(), "something is in its place".to_owned())]
	);
	assert_eq!(read(&root, "a.txt"), "a, edited\n");
	assert_eq!(read(&root, "a.txt.orig"), "another program's\n");
}

#[test]
fn nibkeep_own_leftovers_are_left_out_and_names_like_them_are_not() {
	let mut rng = TestRng::new("place leftovers");
	let (mut library, folder, root, _) = with_bytes(
		"place leftovers",
		&[(".nib-settings.json", b"{}"), ("a.txt", b"a")],
		&mut rng,
	);
	let personal = library.personal_space();
	assert_eq!(
		library
			.folder_entries(personal, folder)
			.expect("reads")
			.len(),
		2
	);
	fs::write(
		root.join(".nib-tree-0123456789abcdef"),
		"a crash's leftover",
	)
	.expect("writes");
	let clone = root.join(".nib-clone-0123456789abcdef/clone");
	fs::create_dir_all(clone.join(".git")).expect("makes a folder");
	fs::write(clone.join("code.rs"), "a clone cut short").expect("writes");
	let status = library.place_status(personal, folder).expect("status");
	nibkeep_testkit::assert_empty!(status.changes);
	let _ = &mut library;
}

#[test]
fn revert_refuses_a_copy_behind_the_folder() {
	let mut rng = TestRng::new("place revert behind");
	let (mut library, folder, _root, revisions) = with_history("place revert behind", &mut rng);
	let personal = library.personal_space();
	// Elsewhere, as by another device, notes.md gets a newer version.
	let notes = at_path(&library, folder, "notes.md");
	let kept = at_path(&library, folder, "kept/keep.txt");
	let newer = library
		.entity(personal, kept, common::this_day())
		.expect("reads")
		.expect("an entity")
		.values(&nibkeep_std::CONTENT)[0]
		.value
		.clone();
	library
		.edit_entity(
			personal,
			notes,
			vec![Edit::Set(nibkeep_std::CONTENT, vec![newer])],
			&today(),
			now() + 4_000,
			&mut rng,
		)
		.expect("gives it a newer version");
	assert!(matches!(
		library.revert_in_folder(personal, folder, revisions[1]),
		Err(NodeError::PlaceStale(paths)) if paths == ["notes.md"]
	));
}

#[test]
fn revert_reports_what_it_cannot_undo() {
	let mut rng = TestRng::new("place revert reports");
	let (library, folder, root, revisions) = with_history("place revert reports", &mut rng);
	let personal = library.personal_space();
	fs::remove_file(root.join("notes.md")).expect("deletes the copy");
	let reverted = library
		.revert_in_folder(personal, folder, revisions[1])
		.expect("reverts");
	let skipped: Vec<&str> = reverted
		.skipped
		.iter()
		.map(|(path, _)| path.as_str())
		.collect();
	assert_eq!(skipped, ["notes.md"]);
}

#[cfg(unix)]
#[test]
fn revert_keeps_an_executable_bit_that_a_later_revision_set_and_refuses_one_not_committed() {
	use std::os::unix::fs::PermissionsExt;
	let mut rng = TestRng::new("place revert later bit");
	let (mut library, folder, root, _) =
		with_bytes("place revert later bit", &[("run.sh", b"one\n")], &mut rng);
	let personal = library.personal_space();
	fs::write(root.join("run.sh"), "two\n").expect("writes");
	let edit = commit(&mut library, folder, now() + 2_000, &mut rng);
	let executable = fs::Permissions::from_mode(0o755);
	fs::set_permissions(root.join("run.sh"), executable).expect("chmod");
	commit(&mut library, folder, now() + 3_000, &mut rng);
	library
		.revert_in_folder(personal, folder, edit)
		.expect("reverts");
	assert_eq!(read(&root, "run.sh"), "one\n");
	let mode = fs::metadata(root.join("run.sh"))
		.expect("reads")
		.permissions()
		.mode();
	assert_ne!(mode & 0o100, 0, "the later bit stays: {mode:o}");
	// A bit not committed is an edit, which a restore keeps as a save, with its bit.
	commit(&mut library, folder, now() + 4_000, &mut rng);
	fs::set_permissions(root.join("run.sh"), fs::Permissions::from_mode(0o644)).expect("chmod");
	let restored = library
		.restore_in_folder(personal, folder, "run.sh", FolderPoint::Revision(edit))
		.expect("restores");
	assert_eq!(read(&root, "run.sh"), "two\n");
	let save = library
		.saves()
		.expect("the person's")
		.get(restored.kept[0].1)
		.expect("is kept");
	assert!(!save.executable, "the edit's bit stays with it");
	library
		.saves()
		.expect("the person's")
		.restore(&save)
		.expect("restores");
	let mode = fs::metadata(root.join("run.sh"))
		.expect("reads")
		.permissions()
		.mode();
	assert_eq!(mode & 0o100, 0, "{mode:o}");
}

#[cfg(unix)]
#[test]
fn a_file_brought_back_over_a_link_is_that_file_again() {
	let mut rng = TestRng::new("place revert revives");
	let (mut library, folder, root, _) = with_bytes(
		"place revert revives",
		&[("x", b"a file\n"), ("target.txt", b"target\n")],
		&mut rng,
	);
	let personal = library.personal_space();
	let file = at_path(&library, folder, "x");
	fs::remove_file(root.join("x")).expect("deletes");
	std::os::unix::fs::symlink("target.txt", root.join("x")).expect("links");
	let linked = commit(&mut library, folder, now() + 2_000, &mut rng);
	library
		.revert_in_folder(personal, folder, linked)
		.expect("reverts");
	commit(&mut library, folder, now() + 3_000, &mut rng);
	assert_eq!(at_path(&library, folder, "x"), file);
}

#[test]
fn revert_undoes_a_swap_of_two_files() {
	let mut rng = TestRng::new("place revert swap");
	let (mut library, folder, root, _) = with_bytes(
		"place revert swap",
		&[("a.txt", b"A\n"), ("b.txt", b"B\n")],
		&mut rng,
	);
	let personal = library.personal_space();
	fs::rename(root.join("a.txt"), root.join("c.txt")).expect("moves");
	fs::rename(root.join("b.txt"), root.join("a.txt")).expect("moves");
	fs::rename(root.join("c.txt"), root.join("b.txt")).expect("moves");
	let swapped = commit(&mut library, folder, now() + 2_000, &mut rng);
	assert_eq!(read(&root, "a.txt"), "B\n");
	let reverted = library
		.revert_in_folder(personal, folder, swapped)
		.expect("reverts");
	nibkeep_testkit::assert_empty!(reverted.skipped);
	assert_eq!(read(&root, "a.txt"), "A\n");
	assert_eq!(read(&root, "b.txt"), "B\n");
}

#[test]
fn nothing_is_made_where_a_folder_may_not_be_written() {
	let mut rng = TestRng::new("place write nowhere");
	let (mut library, folder, _root, revisions) = with_history("place write nowhere", &mut rng);
	let personal = library.personal_space();
	let repository = scratch("place write nowhere, repository");
	fs::create_dir(repository.join(".git")).expect("makes a repository");
	let inside = repository.join(".git/x/y");
	assert!(matches!(
		library.write_folder(
			personal,
			folder,
			&inside,
			FolderPoint::Revision(revisions[0]),
			now() + 4_000,
			&mut rng
		),
		Err(NodeError::NoPlaceAllowed(_))
	));
	assert!(!repository.join(".git/x").exists());
}
