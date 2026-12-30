//! Places by commits: folders of a space that NibKeep keeps on the disk with every version, as
//! Git tracks a working tree; commits of many files in one change, each with a revision; and
//! each replica's index of its copies ([technical design: places by commits]).
//!
//! [technical design: places by commits]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#155-places-by-commits

use crate::common;

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::common::{library, now, placed, placing, this_day, values};
use nibkeep_base::EntityId;
use nibkeep_model::{Value, fields};
use nibkeep_node::{
	Change, Commit, Edit, FolderPoint, Library, NodeError, PlaceChange, before_placing_at,
	resolved_path,
};
use nibkeep_std::{CONTENT, FILE, MESSAGE, PARENT_FOLDER, PARTS, REVISION, REVISION_OF};
use nibkeep_testkit::TestRng;

/// A folder of its own, as the file system resolves it.
fn scratch(name: &str) -> PathBuf {
	let made = nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), name);
	resolved_path(&made).expect("resolves")
}

/// Writes a file, with its folders, and makes it look written an hour ago, so that what
/// reads it again only because it was written a moment ago does not.
fn write(root: &Path, path: &str, content: &str) -> PathBuf {
	let path = root.join(path);
	fs::create_dir_all(path.parent().expect("a folder")).expect("makes folders");
	fs::write(&path, content).expect("writes");
	age(&path);
	path
}

/// Makes a file look written an hour ago.
fn age(path: &Path) {
	let hour_ago = SystemTime::now() - Duration::from_secs(3_600);
	fs::File::options()
		.write(true)
		.open(path)
		.and_then(|file| file.set_modified(hour_ago))
		.expect("ages");
}

/// The types of an entity, as the library shows them.
fn types(library: &Library, entity: EntityId) -> Vec<nibkeep_model::TypeName> {
	library
		.entity(library.personal_space(), entity, this_day())
		.expect("reads")
		.expect("the entity")
		.types
}

fn text(text: &str) -> Value {
	Value::Text(text.to_owned())
}

/// The changes, as `(path, change)`, for comparing.
fn changes(changes: &[PlaceChange]) -> Vec<(String, Change)> {
	changes
		.iter()
		.map(|change| (change.path.clone(), change.change.clone()))
		.collect()
}

/// A library with a place, a scratch folder that holds `files`.
fn with_folder(
	name: &str,
	files: &[(&str, &str)],
	rng: &mut TestRng,
) -> (Library, EntityId, PathBuf) {
	let (_, mut library) = library(name, rng);
	let root = scratch(&format!("{name}, place"));
	for (path, content) in files {
		write(&root, path, content);
	}
	let personal = library.personal_space();
	let started = library
		.start_place(personal, &root, Some("Start"), now() + 1_000, rng)
		.expect("starts");
	(library, started.folder, root)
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

#[test]
fn starting_a_folder_commits_its_files_in_parts_after_one_with_its_revision() {
	let mut rng = TestRng::new("place started");
	let (_, mut library) = library("place started", &mut rng);
	let root = scratch("place started, notes");
	write(&root, "notes.md", "# Notes\n");
	write(&root, "scripts/backup.sh", "#!/bin/sh\n");
	write(&root, ".github/workflows/ci.yml", "on: push\n");
	write(&root, ".env.example", "TOKEN=\n");
	#[cfg(unix)]
	{
		use std::os::unix::fs::{PermissionsExt, symlink};
		fs::set_permissions(
			root.join("scripts/backup.sh"),
			fs::Permissions::from_mode(0o755),
		)
		.expect("makes it executable");
		symlink("notes.md", root.join("latest.md")).expect("links");
	}
	let personal = library.personal_space();
	let preview = library
		.would_start_place((personal, None), &root)
		.expect("would start");
	assert_eq!(preview.files, if cfg!(unix) { 5 } else { 4 });
	assert_eq!(preview.bytes, 8 + 10 + 9 + 7);
	let changes_before = library.status().expect("status").spaces[0].changes;
	let started = library
		.start_place(personal, &root, Some("Start"), now() + 1_000, &mut rng)
		.expect("starts");
	assert_eq!(started.root, root);
	let mut expected = vec![
		(".env.example".to_owned(), Change::New),
		(".github/workflows/ci.yml".to_owned(), Change::New),
		("notes.md".to_owned(), Change::New),
		("scripts/backup.sh".to_owned(), Change::New),
	];
	if cfg!(unix) {
		expected.insert(2, ("latest.md".to_owned(), Change::New));
	}
	assert_eq!(changes(&started.committed.changes), expected);
	// A part for the folder, for each of the three in it, and for each file.
	assert_eq!(started.committed.parts, 4 + expected.len());

	// The folder is named after its place, which the library knows on this device.
	let folders = library.folders_with_commits(personal).expect("lists");
	assert_eq!(folders.len(), 1);
	assert_eq!(folders[0].id, started.folder);
	assert_eq!(
		folders[0].name.as_deref(),
		root.file_name().and_then(|name| name.to_str())
	);
	assert_eq!(folders[0].root.as_deref(), Some(root.as_path()));
	let found = library
		.place_at(personal, &root.join("scripts"))
		.expect("looks")
		.expect("finds the place from a folder inside it");
	assert_eq!(found.id, started.folder);
	assert!(
		library
			.place_at(personal, root.parent().expect("a parent"))
			.expect("looks")
			.is_none()
	);

	// Each file is a file of its own, in its folder, and the revision names the folder it is
	// of and holds the message.
	let notes = at_path(&library, started.folder, "notes.md");
	assert_eq!(types(&library, notes), [FILE]);
	assert_eq!(
		values(&library, notes, &PARENT_FOLDER),
		[Value::Reference(started.folder)]
	);
	assert_eq!(
		values(&library, notes, &fields::NAME),
		[Value::Name(nibkeep_model::Name::new("notes.md"))]
	);
	let revision = started.committed.revision.expect("a revision");
	assert_eq!(types(&library, revision), [REVISION]);
	assert_eq!(values(&library, revision, &MESSAGE), [text("Start")]);
	assert_eq!(
		values(&library, revision, &REVISION_OF),
		[Value::Reference(started.folder)]
	);
	#[cfg(unix)]
	{
		use nibkeep_std::{EXECUTABLE, LINK_TARGET, SYMBOLIC_LINK};
		let script = at_path(&library, started.folder, "scripts/backup.sh");
		assert_eq!(
			values(&library, script, &EXECUTABLE),
			[Value::Boolean(true)]
		);
		assert_eq!(values(&library, notes, &EXECUTABLE), []);
		let link = at_path(&library, started.folder, "latest.md");
		assert_eq!(types(&library, link), [SYMBOLIC_LINK]);
		assert_eq!(values(&library, link, &LINK_TARGET), [text("notes.md")]);
		assert_eq!(values(&library, link, &CONTENT), []);
	}
	// The change that makes the revision and one for each part, as the space has the types
	// already, and one that records the folder's place on this device, which is no part of it.
	let changes_after = library.status().expect("status").spaces[0].changes;
	assert_eq!(
		changes_after - changes_before,
		started.committed.parts + 2,
		"{changes_before} → {changes_after}"
	);
	let status = library
		.place_status(personal, started.folder)
		.expect("status");
	nibkeep_testkit::assert_empty!(status.changes);
}

#[test]
fn a_place_is_never_inside_another_nor_a_git_repository() {
	let mut rng = TestRng::new("places apart");
	let (mut library, _, root) = with_folder("places apart", &[("a.txt", "a")], &mut rng);
	let personal = library.personal_space();
	let inside = root.join("inside");
	fs::create_dir(&inside).expect("makes a folder");
	assert!(matches!(
		library.start_place(personal, &inside, None, now() + 2_000, &mut rng),
		Err(NodeError::PlaceInPlace(_))
	));
	assert!(matches!(
		library.would_start_place((personal, None), root.parent().expect("a parent")),
		Err(NodeError::PlaceInPlace(_))
	));
	let repository = scratch("places apart, repository");
	fs::create_dir(repository.join(".git")).expect("makes a repository");
	assert!(matches!(
		library.would_start_place((personal, None), &repository),
		Err(NodeError::GitRepositoryHere(_))
	));
}

#[test]
fn a_commit_records_new_files_versions_moves_and_deletions_in_a_part_each() {
	let mut rng = TestRng::new("place commit");
	let files = [
		("a.txt", "Alpha\n"),
		("b.txt", "Beta\n"),
		("c.txt", "Gamma\n"),
		("docs/d.txt", "Delta\n"),
	];
	let (mut library, folder, root) = with_folder("place commit", &files, &mut rng);
	let personal = library.personal_space();
	let a = at_path(&library, folder, "a.txt");
	let b = at_path(&library, folder, "b.txt");
	let d = at_path(&library, folder, "docs/d.txt");

	write(&root, "a.txt", "Alpha, again\n");
	fs::remove_file(root.join("c.txt")).expect("deletes");
	fs::rename(root.join("b.txt"), root.join("docs/b.txt")).expect("moves");
	write(&root, "e.txt", "Epsilon\n");
	let status = library.place_status(personal, folder).expect("status");
	assert_eq!(
		changes(&status.changes),
		[
			("a.txt".to_owned(), Change::Edited),
			("c.txt".to_owned(), Change::Deleted),
			(
				"docs/b.txt".to_owned(),
				Change::Moved {
					from: "b.txt".to_owned()
				}
			),
			("e.txt".to_owned(), Change::New),
		]
	);
	let changes_before = library.status().expect("status").spaces[0].changes;
	let committed = library
		.commit_place(
			personal,
			folder,
			&Commit::new(Some("Edit, move, delete")),
			now() + 2_000,
			&mut rng,
		)
		.expect("commits");
	assert_eq!(committed.changes, status.changes);
	assert_eq!(committed.parts, 4);
	assert_eq!(
		library.status().expect("status").spaces[0].changes,
		changes_before + 5,
		"a part for each, after the one that makes the revision"
	);

	// A new version keeps the file; a move keeps it too, with its old path in history.
	assert_eq!(at_path(&library, folder, "a.txt"), a);
	assert_eq!(at_path(&library, folder, "docs/b.txt"), b);
	assert_eq!(at_path(&library, folder, "docs/d.txt"), d);
	let history = library
		.history(personal, b, Some(&PARENT_FOLDER))
		.expect("reads")
		.expect("a history");
	let homes: Vec<&Value> = history.fields[0]
		.values
		.iter()
		.map(|past| &past.value)
		.collect();
	let docs = values(&library, d, &PARENT_FOLDER);
	assert_eq!(homes, [&Value::Reference(folder), &docs[0]]);
	let versions = library
		.history(personal, a, Some(&CONTENT))
		.expect("reads")
		.expect("a history");
	assert_eq!(versions.fields[0].values.len(), 2);
	let entries: Vec<String> = library
		.folder_entries(personal, folder)
		.expect("reads")
		.into_iter()
		.map(|entry| entry.path)
		.collect();
	assert_eq!(entries, ["a.txt", "docs/b.txt", "docs/d.txt", "e.txt"]);
	let deleted = library.deleted(personal).expect("lists");
	assert_eq!(deleted.len(), 1, "c.txt, which can be restored");
	nibkeep_testkit::assert_empty!(
		library
			.place_status(personal, folder)
			.expect("status")
			.changes
	);
	// Nothing to commit commits nothing.
	let nothing = library
		.commit_place(
			personal,
			folder,
			&Commit::new(None),
			now() + 3_000,
			&mut rng,
		)
		.expect("commits nothing");
	assert_eq!(nothing.revision, None);
	assert_eq!(nothing.parts, 0);
}

#[test]
fn two_files_with_one_content_stay_two_files_and_adding_it_elsewhere_takes_neither() {
	let mut rng = TestRng::new("place twins");
	let files = [("pkg/__init__.py", ""), ("pkg/sub/__init__.py", "")];
	let (mut library, folder, _) = with_folder("place twins", &files, &mut rng);
	let personal = library.personal_space();
	let first = at_path(&library, folder, "pkg/__init__.py");
	let second = at_path(&library, folder, "pkg/sub/__init__.py");
	assert_ne!(first, second);
	assert_eq!(
		values(&library, first, &CONTENT),
		values(&library, second, &CONTENT)
	);
	let elsewhere = scratch("place twins, elsewhere");
	let empty = write(&elsewhere, "empty.txt", "");
	let added = library
		.add_file(personal, &empty, now() + 2_000, &mut rng)
		.expect("adds");
	assert!(!added.known, "a new file, not one of the space's");
	assert_ne!(added.file, first);
	assert_ne!(added.file, second);
}

#[test]
fn a_folder_s_files_are_added_by_its_commits_and_checked_out_like_any_other() {
	let mut rng = TestRng::new("place apart from files");
	let (mut library, folder, root) = with_folder(
		"place apart from files",
		&[("notes.md", "# Notes\n")],
		&mut rng,
	);
	let personal = library.personal_space();
	// nib file add leaves places to their commits.
	assert!(matches!(
		library.add_file(personal, &root.join("notes.md"), now() + 2_000, &mut rng),
		Err(NodeError::InFolder(_))
	));
	// A file of it is checked out elsewhere as any file is.
	let notes = at_path(&library, folder, "notes.md");
	let out = scratch("place apart from files, out");
	library
		.checkout(personal, notes, &out, now() + 3_000, &mut rng)
		.expect("checks it out");
	assert_eq!(
		fs::read_to_string(out.join("notes.md")).expect("reads"),
		"# Notes\n"
	);
	let status = library.place_status(personal, folder).expect("status");
	nibkeep_testkit::assert_empty!(status.changes);
}

#[test]
fn every_version_is_sealed_into_the_store() {
	let mut rng = TestRng::new("place store");
	let (mut library, folder, root) = with_folder("place store", &[("a.txt", "First\n")], &mut rng);
	let personal = library.personal_space();
	let a = at_path(&library, folder, "a.txt");
	let Value::Blob { hash: first, .. } = values(&library, a, &CONTENT)[0] else {
		panic!("a blob");
	};
	write(&root, "a.txt", "Second\n");
	library
		.commit_place(
			personal,
			folder,
			&Commit::new(None),
			now() + 2_000,
			&mut rng,
		)
		.expect("commits");
	fs::remove_file(root.join("a.txt")).expect("deletes the copy");
	assert_eq!(
		library
			.file_content(personal, &first, 1_000)
			.expect("reads"),
		Some(b"First\n".to_vec())
	);
	let Value::Blob { hash: second, .. } = values(&library, a, &CONTENT)[0] else {
		panic!("a blob");
	};
	assert_eq!(
		library
			.file_content(personal, &second, 1_000)
			.expect("reads"),
		Some(b"Second\n".to_vec())
	);
}

#[test]
fn status_reads_only_what_changed_and_finds_the_same_once_its_index_is_lost() {
	let mut rng = TestRng::new("place index");
	let files: Vec<(String, String)> = (0..20)
		.map(|n| (format!("file-{n:02}.txt"), format!("Content {n}\n")))
		.collect();
	let borrowed: Vec<(&str, &str)> = files
		.iter()
		.map(|(path, content)| (path.as_str(), content.as_str()))
		.collect();
	let (library, folder, root) = with_folder("place index", &borrowed, &mut rng);
	let personal = library.personal_space();
	let status = library.place_status(personal, folder).expect("status");
	assert_eq!(status.read, 0, "nothing changed since the commit");
	nibkeep_testkit::assert_empty!(status.changes);

	write(&root, "file-03.txt", "Content three, longer\n");
	write(&root, "file-07.txt", "Content 7?\n");
	let status = library.place_status(personal, folder).expect("status");
	assert_eq!(status.read, 2, "only the files whose size or time changed");
	let expected = [
		("file-03.txt".to_owned(), Change::Edited),
		("file-07.txt".to_owned(), Change::Edited),
	];
	assert_eq!(changes(&status.changes), expected);

	// A file whose time alone changed is read, and found unchanged; the edits are known by the
	// saves that were kept of them.
	write(&root, "file-11.txt", "Content 11\n");
	let status = library.place_status(personal, folder).expect("status");
	assert_eq!(status.read, 1);
	assert_eq!(changes(&status.changes), expected);
	let status = library.place_status(personal, folder).expect("status");
	assert_eq!(status.read, 0, "what was found unchanged is not read again");

	// The index is derived: without it, every file the space holds is read. Unchanged ones
	// are found unchanged, a new one new, and an edited one edited from a version this
	// replica does not know.
	let mut library = library;
	library
		.commit_place(
			personal,
			folder,
			&Commit::new(None),
			now() + 2_000,
			&mut rng,
		)
		.expect("commits");
	write(&root, "file-05.txt", "Content 5, edited\n");
	write(&root, "new.txt", "New\n");
	let replica = library.close();
	let index = replica.directory().join("places.sqlite");
	assert!(index.exists(), "the index is in the replica's folder");
	fs::remove_file(&index).expect("loses the index");
	let library = replica.open().expect("opens");
	let status = library.place_status(personal, folder).expect("status");
	assert_eq!(
		status.read, 20,
		"every file the space holds, and no new one"
	);
	let found = [
		("file-05.txt".to_owned(), Change::Unknown),
		("new.txt".to_owned(), Change::New),
	];
	assert_eq!(changes(&status.changes), found);
	let status = library.place_status(personal, folder).expect("status");
	assert_eq!(
		status.read, 0,
		"what was found unchanged is in the index again"
	);
	assert_eq!(changes(&status.changes), found);
}

#[test]
fn a_copy_that_matches_no_version_is_committed_only_with_force() {
	let mut rng = TestRng::new("place unknown");
	let (library, folder, root) = with_folder("place unknown", &[("a.txt", "First\n")], &mut rng);
	let personal = library.personal_space();
	let replica = library.close();
	fs::remove_file(replica.directory().join("places.sqlite")).expect("loses the index");
	let mut library = replica.open().expect("opens");
	write(&root, "a.txt", "Edited from what?\n");
	let status = library.place_status(personal, folder).expect("status");
	assert_eq!(
		changes(&status.changes),
		[("a.txt".to_owned(), Change::Unknown)]
	);
	assert!(matches!(
		library.commit_place(personal, folder, &Commit::new(None), now() + 2_000, &mut rng),
		Err(NodeError::UnknownVersion(paths)) if paths == ["a.txt"]
	));
	library
		.commit_place(
			personal,
			folder,
			&Commit::new(None).with_force(),
			now() + 3_000,
			&mut rng,
		)
		.expect("commits with force");
	nibkeep_testkit::assert_empty!(
		library
			.place_status(personal, folder)
			.expect("status")
			.changes
	);
}

#[test]
fn edits_of_a_file_that_changed_elsewhere_are_committed_once_updated() {
	let mut rng = TestRng::new("place stale");
	let (mut library, folder, root) = with_folder("place stale", &[("a.txt", "First\n")], &mut rng);
	let personal = library.personal_space();
	let a = at_path(&library, folder, "a.txt");
	// Elsewhere, as by another device, the file moves.
	library
		.edit_entity(
			personal,
			a,
			placing(folder, "b.txt"),
			&common::today(),
			now() + 2_000,
			&mut rng,
		)
		.expect("moves it");
	let status = library.place_status(personal, folder).expect("status");
	assert_eq!(status.behind, ["a.txt", "b.txt"]);
	write(&root, "a.txt", "Second\n");
	assert!(matches!(
		library.commit_place(personal, folder, &Commit::new(None), now() + 3_000, &mut rng),
		Err(NodeError::PlaceStale(paths)) if paths == ["a.txt"]
	));
	// Forced too: an update brings the move, and the edit goes with it.
	let forced = Commit::new(None).with_force();
	assert!(matches!(
		library.commit_place(personal, folder, &forced, now() + 4_000, &mut rng),
		Err(NodeError::PlaceStale(_))
	));
	library.update_place(personal, folder).expect("updates");
	assert_eq!(
		fs::read_to_string(root.join("b.txt")).expect("reads"),
		"Second
"
	);
	let committed = library
		.commit_place(
			personal,
			folder,
			&Commit::new(None),
			now() + 5_000,
			&mut rng,
		)
		.expect("commits");
	assert_eq!(
		changes(&committed.changes),
		[("b.txt".to_owned(), Change::Edited)]
	);
}

#[test]
fn a_commit_of_some_paths_leaves_the_rest() {
	let mut rng = TestRng::new("place some paths");
	let files = [("a.txt", "a"), ("docs/b.txt", "b"), ("docs/c.txt", "c")];
	let (mut library, folder, root) = with_folder("place some paths", &files, &mut rng);
	let personal = library.personal_space();
	write(&root, "a.txt", "aa");
	write(&root, "docs/b.txt", "bb");
	write(&root, "docs/c.txt", "cc");
	let committed = library
		.commit_place(
			personal,
			folder,
			&Commit::new(None).with_paths(vec!["docs".to_owned()]),
			now() + 2_000,
			&mut rng,
		)
		.expect("commits");
	assert_eq!(
		changes(&committed.changes),
		[
			("docs/b.txt".to_owned(), Change::Edited),
			("docs/c.txt".to_owned(), Change::Edited),
		]
	);
	let status = library.place_status(personal, folder).expect("status");
	assert_eq!(
		changes(&status.changes),
		[("a.txt".to_owned(), Change::Edited)]
	);
}

#[test]
fn a_commit_takes_a_part_for_each_file_after_one_with_its_revision() {
	let mut rng = TestRng::new("place parts");
	let (_, mut library) = library("place parts", &mut rng);
	let root = scratch("place parts, files");
	for n in 0..60 {
		write(&root, &format!("file-{n:02}.txt"), &format!("{n}\n"));
	}
	let personal = library.personal_space();
	let started = library
		.start_place(personal, &root, None, now() + 1_000, &mut rng)
		.expect("starts");
	for n in 0..60 {
		write(&root, &format!("file-{n:02}.txt"), &format!("{n} again\n"));
	}
	let committed = library
		.commit_place(
			personal,
			started.folder,
			&Commit::new(Some("Everything")),
			now() + 2_000,
			&mut rng,
		)
		.expect("commits");
	assert_eq!(committed.parts, 60, "a part for each file");
	assert_eq!(committed.changes.len(), 60);
	// One revision for the commit, with its message and how many parts it has.
	let revision = committed.revision.expect("a revision");
	assert_eq!(values(&library, revision, &PARTS), [Value::Integer(60)]);
	assert_eq!(values(&library, revision, &MESSAGE), [text("Everything")]);
	let started_as = started.committed.revision.expect("a revision");
	assert_eq!(
		values(&library, started_as, &PARTS),
		[Value::Integer(61)],
		"the folder, and a part for each file"
	);
	let status = library
		.place_status(personal, started.folder)
		.expect("status");
	nibkeep_testkit::assert_empty!(status.changes);
	nibkeep_testkit::assert_empty!(status.cut_short);
}

#[test]
fn moving_in_a_folder_moves_the_copy_and_the_file_at_once() {
	let mut rng = TestRng::new("place move");
	let files = [("a.txt", "a"), ("docs/b.txt", "b"), ("docs/c.txt", "c")];
	let (mut library, folder, root) = with_folder("place move", &files, &mut rng);
	let personal = library.personal_space();
	let a = at_path(&library, folder, "a.txt");
	let b = at_path(&library, folder, "docs/b.txt");
	let moved = library
		.move_in_folder(
			personal,
			folder,
			("a.txt", "notes/a.md"),
			now() + 2_000,
			&mut rng,
		)
		.expect("moves");
	assert_eq!(
		changes(&moved.changes),
		[(
			"notes/a.md".to_owned(),
			Change::Moved {
				from: "a.txt".to_owned()
			}
		)]
	);
	assert!(!root.join("a.txt").exists());
	assert_eq!(
		fs::read_to_string(root.join("notes/a.md")).expect("reads"),
		"a"
	);
	assert_eq!(at_path(&library, folder, "notes/a.md"), a);
	assert_eq!(
		values(&library, a, &fields::NAME),
		[Value::Name(nibkeep_model::Name::new("a.md"))]
	);
	// A folder moves with every file in it.
	library
		.move_in_folder(
			personal,
			folder,
			("docs", "papers"),
			now() + 3_000,
			&mut rng,
		)
		.expect("moves a folder");
	assert_eq!(at_path(&library, folder, "papers/b.txt"), b);
	assert!(root.join("papers/c.txt").exists());
	assert!(!root.join("docs").exists());
	nibkeep_testkit::assert_empty!(
		library
			.place_status(personal, folder)
			.expect("status")
			.changes
	);
	// Nothing is moved onto what is there, nor out of the folder, nor into .nib or a .git.
	assert!(matches!(
		library.move_in_folder(
			personal,
			folder,
			("papers/b.txt", "papers/c.txt"),
			now() + 4_000,
			&mut rng
		),
		Err(NodeError::PlaceTaken(_))
	));
	for unsafe_path in [
		"../b.txt",
		".nib/b.txt",
		".GIT/b.txt",
		"x/.git/b.txt",
		"/b.txt",
	] {
		assert!(
			matches!(
				library.move_in_folder(
					personal,
					folder,
					("papers/b.txt", unsafe_path),
					now() + 5_000,
					&mut rng
				),
				Err(NodeError::UnsafePath(_))
			),
			"{unsafe_path}"
		);
	}
	assert!(matches!(
		library.move_in_folder(
			personal,
			folder,
			("missing.txt", "here.txt"),
			now() + 6_000,
			&mut rng
		),
		Err(NodeError::NotInFolder(_))
	));
}

#[test]
fn a_move_replaces_nothing_that_another_program_puts_in_its_place_meanwhile() {
	let mut rng = TestRng::new("place move raced");
	let files = [("a.txt", "a"), ("docs/b.txt", "b")];
	let (mut library, folder, root) = with_folder("place move raced", &files, &mut rng);
	let personal = library.personal_space();
	// A file comes to the place of a file and of a folder, each once the place was found free.
	for (from, to) in [("a.txt", "notes/a.md"), ("docs", "papers")] {
		let place = root.join(to);
		let arrives = place.clone();
		before_placing_at(&place, move || {
			fs::write(arrives, "another program's").expect("writes");
		});
		let moved = library.move_in_folder(personal, folder, (from, to), now() + 2_000, &mut rng);
		assert!(
			matches!(&moved, Err(NodeError::PlaceTaken(taken)) if *taken == place),
			"{to}: {moved:?}"
		);
		assert_eq!(
			fs::read_to_string(&place).expect("reads"),
			"another program's"
		);
	}
	assert_eq!(fs::read_to_string(root.join("a.txt")).expect("reads"), "a");
	assert_eq!(
		fs::read_to_string(root.join("docs/b.txt")).expect("reads"),
		"b"
	);
	let status = library.place_status(personal, folder).expect("status");
	assert_eq!(
		changes(&status.changes),
		[
			("notes/a.md".to_owned(), Change::New),
			("papers".to_owned(), Change::New),
		]
	);
}

#[test]
fn a_move_goes_back_if_a_link_comes_in_place_of_a_folder_on_its_way() {
	let mut rng = TestRng::new("place move relinked");
	let files = [("a.txt", "a"), ("notes/b.txt", "b")];
	let (mut library, folder, root) = with_folder("place move relinked", &files, &mut rng);
	let personal = library.personal_space();
	let outside = scratch("place move relinked, outside");
	let at = root.join("new");
	let to = outside.clone();
	before_placing_at(&at.join("a.txt"), move || {
		common::link_in_place_of(&at, &to);
	});
	let moved = library.move_in_folder(
		personal,
		folder,
		("a.txt", "new/a.txt"),
		now() + 2_000,
		&mut rng,
	);
	assert!(matches!(moved, Err(NodeError::UnsafePath(_))), "{moved:?}");
	assert_eq!(fs::read_to_string(root.join("a.txt")).expect("reads"), "a");
	assert_eq!(fs::read_dir(&outside).expect("lists").count(), 0);
}

#[test]
fn a_move_may_spell_a_name_in_other_case() {
	let mut rng = TestRng::new("place move case");
	let files = [("readme.md", "r"), ("docs/b.txt", "b")];
	let (mut library, folder, root) = with_folder("place move case", &files, &mut rng);
	let personal = library.personal_space();
	let readme = at_path(&library, folder, "readme.md");
	let mut at = now() + 2_000;
	for (from, to) in [("readme.md", "README.md"), ("docs", "Docs")] {
		at += 1_000;
		library
			.move_in_folder(personal, folder, (from, to), at, &mut rng)
			.expect("moves");
	}
	let mut names: Vec<_> = fs::read_dir(&root)
		.expect("lists")
		.map(|entry| entry.expect("an entry").file_name())
		.collect();
	names.sort();
	assert_eq!(names, ["Docs", "README.md"]);
	assert_eq!(at_path(&library, folder, "README.md"), readme);
	at_path(&library, folder, "Docs/b.txt");
	nibkeep_testkit::assert_empty!(
		library
			.place_status(personal, folder)
			.expect("status")
			.changes
	);
}

#[test]
fn removing_deletes_unedited_copies_for_the_next_commit_to_record() {
	let mut rng = TestRng::new("place remove");
	let files = [
		("a.txt", "a"),
		("docs/b.txt", "b"),
		("docs/deep/c.txt", "c"),
		("keep.txt", "k"),
		("stays.txt", "s"),
	];
	let (mut library, folder, root) = with_folder("place remove", &files, &mut rng);
	let personal = library.personal_space();
	let changes_before = library.status().expect("status").spaces[0].changes;
	let removed = library
		.remove_in_folder(personal, folder, &["a.txt".to_owned()], false)
		.expect("removes");
	assert_eq!(removed.removed, ["a.txt"]);
	assert!(!root.join("a.txt").exists());
	// A folder goes with the folder's files in it, and the folders they leave empty; a file
	// the space does not hold stays, and so does its folder.
	write(&root, "docs/new.txt", "not the space's");
	let removed = library
		.remove_in_folder(personal, folder, &["docs".to_owned()], false)
		.expect("removes");
	assert_eq!(removed.removed, ["docs/b.txt", "docs/deep/c.txt"]);
	assert!(!root.join("docs/deep").exists());
	assert!(root.join("docs/new.txt").exists());
	assert_eq!(
		library.status().expect("status").spaces[0].changes,
		changes_before,
		"nothing recorded"
	);
	let status = library.place_status(personal, folder).expect("status");
	assert_eq!(
		changes(&status.changes),
		[
			("a.txt".to_owned(), Change::Deleted),
			("docs/b.txt".to_owned(), Change::Deleted),
			("docs/deep/c.txt".to_owned(), Change::Deleted),
			("docs/new.txt".to_owned(), Change::New),
		]
	);
	// An edited copy stays, unless forced, as Git's rm keeps one, and so does every other
	// copy named with it.
	write(&root, "keep.txt", "edited");
	assert!(matches!(
		library.remove_in_folder(
			personal,
			folder,
			&["stays.txt".to_owned(), "keep.txt".to_owned()],
			false
		),
		Err(NodeError::EditedCopy(_))
	));
	assert!(root.join("keep.txt").exists());
	assert!(root.join("stays.txt").exists());
	let removed = library
		.remove_in_folder(personal, folder, &["keep.txt".to_owned()], true)
		.expect("removes");
	assert_eq!(removed.removed, ["keep.txt"]);
	assert!(!root.join("keep.txt").exists());
	// What the space does not hold is not removed.
	assert!(matches!(
		library.remove_in_folder(personal, folder, &["docs/new.txt".to_owned()], false),
		Err(NodeError::NotInFolder(_))
	));
	assert!(matches!(
		library.remove_in_folder(personal, folder, &["../a.txt".to_owned()], false),
		Err(NodeError::UnsafePath(_))
	));
	// The next commit records the deletions.
	let committed = library
		.commit_place(
			personal,
			folder,
			&Commit::new(Some("Removed")).with_paths(vec![
				"a.txt".to_owned(),
				"docs/b.txt".to_owned(),
				"docs/deep/c.txt".to_owned(),
				"keep.txt".to_owned(),
			]),
			now() + 2_000,
			&mut rng,
		)
		.expect("commits");
	assert_eq!(committed.changes.len(), 4);
	assert!(
		committed
			.changes
			.iter()
			.all(|change| change.change == Change::Deleted)
	);
}

#[cfg(unix)]
#[test]
fn a_move_never_goes_through_a_link() {
	let mut rng = TestRng::new("place move through link");
	let (mut library, folder, root) =
		with_folder("place move through link", &[("a.txt", "a")], &mut rng);
	let personal = library.personal_space();
	let outside = scratch("place move through link, outside");
	std::os::unix::fs::symlink(&outside, root.join("out")).expect("links");
	assert!(matches!(
		library.move_in_folder(
			personal,
			folder,
			("a.txt", "out/a.txt"),
			now() + 2_000,
			&mut rng
		),
		Err(NodeError::UnsafePath(_))
	));
	assert!(root.join("a.txt").exists());
	assert!(fs::read_dir(&outside).expect("reads").next().is_none());
}

#[test]
fn commits_leave_out_the_library_git_repositories_and_what_nibignore_names() {
	let mut rng = TestRng::new("place left out");
	let (_, mut library) = library("place left out", &mut rng);
	let root = scratch("place left out, files");
	write(&root, "notes.md", "# Notes\n");
	write(&root, ".nib/keys.cbor", "keys");
	write(&root, "project/.git/HEAD", "ref: refs/heads/main\n");
	write(&root, "project/src/main.rs", "fn main() {}\n");
	write(&root, "work/.git", "gitdir: ../somewhere\n");
	write(&root, "work/file.txt", "a worktree's\n");
	write(&root, ".nibignore", "target/\n*.log\n");
	write(&root, "target/debug/app", "binary");
	write(&root, "run.log", "log");
	write(&root, "docs/.nibignore", "!keep.log\n");
	write(&root, "docs/keep.log", "kept");
	let personal = library.personal_space();
	let started = library
		.start_place(personal, &root, None, now() + 1_000, &mut rng)
		.expect("starts");
	let paths: Vec<String> = started
		.committed
		.changes
		.iter()
		.map(|change| change.path.clone())
		.collect();
	assert_eq!(
		paths,
		[".nibignore", "docs/.nibignore", "docs/keep.log", "notes.md"]
	);
}

/// Rules of ignored files, each with its folder.
const RULES: [(&str, &str); 4] = [
	(
		"",
		"*.log\n!keep.log\nbuild/\n/root-only.txt\ndocs/**/*.tmp\n**/cache\na?c.txt\n[ab]*.bak\n\\#hash.txt\nspaced\\ \n",
	),
	("sub/", "*.md\n!README.md\n/local.txt\n"),
	// With what Windows' editors write, and what is easily misread.
	(
		"odd/",
		"\u{feff}first.txt\r\n*.CASE\r\nout/\n!out/kept.txt\n[!a]z.txt\nÅ*.txt\n",
	),
	("only/", "**\n!*/\n!*.txt\n"),
];

/// The files that they speak of.
const FILES: [&str; 42] = [
	"keep.log",
	"other.log",
	"build/out.o",
	"src/build/out.o",
	"root-only.txt",
	"src/root-only.txt",
	"docs/a/b/c.tmp",
	"docs/c.tmp",
	"other/c.tmp",
	"x/cache/file",
	"cache/file",
	"abc.txt",
	"axc.txt",
	"abbc.txt",
	"a1.bak",
	"b2.bak",
	"c3.bak",
	"#hash.txt",
	"spaced ",
	"spaced",
	"sub/notes.md",
	"sub/README.md",
	"sub/local.txt",
	"sub/deeper/local.txt",
	"sub/deeper/other.md",
	".hidden/file",
	"plain.txt",
	"Other.LOG",
	"KEEP.log",
	"Build/x.txt",
	"odd/first.txt",
	"odd/a.case",
	"odd/B.CASE",
	"odd/out/kept.txt",
	"odd/az.txt",
	"odd/bz.txt",
	"odd/Åland.txt",
	"odd/deep/er/c.Case",
	"odd/deep/er/c.bin",
	"only/a.txt",
	"only/deep/er/b.txt",
	"only/deep/er/b.bin",
];

#[test]
fn nibignore_leaves_out_what_git_would_and_nothing_else() {
	let Ok(version) = std::process::Command::new("git").arg("--version").output() else {
		eprintln!("Git is not installed: skipped");
		return;
	};
	assert!(version.status.success());
	let rules = [
		(
			"",
			"*.log\n!keep.log\nbuild/\n/root-only.txt\ndocs/**/*.tmp\n**/cache\na?c.txt\n[ab]*.bak\n\\#hash.txt\nspaced\\ \n",
		),
		("sub/", "*.md\n!README.md\n/local.txt\n"),
	];
	let files = [
		"keep.log",
		"other.log",
		"build/out.o",
		"src/build/out.o",
		"root-only.txt",
		"src/root-only.txt",
		"docs/a/b/c.tmp",
		"docs/c.tmp",
		"other/c.tmp",
		"x/cache/file",
		"cache/file",
		"abc.txt",
		"axc.txt",
		"abbc.txt",
		"a1.bak",
		"b2.bak",
		"c3.bak",
		"#hash.txt",
		"spaced ",
		"spaced",
		"sub/notes.md",
		"sub/README.md",
		"sub/local.txt",
		"sub/deeper/local.txt",
		"sub/deeper/other.md",
		".hidden/file",
		"plain.txt",
	];
	let tree_root = scratch("nibignore like git, place");
	let git_root = scratch("nibignore like git, git");
	for (folder, rule) in RULES {
		write(&tree_root, &format!("{folder}.nibignore"), rule);
		write(&git_root, &format!("{folder}.gitignore"), rule);
	}
	for path in FILES {
		write(&tree_root, path, "x");
		write(&git_root, path, "x");
	}
	let empty = git_root
		.parent()
		.expect("a parent")
		.join("nibignore like git, empty config");
	fs::write(&empty, "").expect("writes");
	let git = |arguments: &[&str]| {
		let output = std::process::Command::new("git")
			.args(arguments)
			.current_dir(&git_root)
			.env("GIT_CONFIG_GLOBAL", &empty)
			.env("GIT_CONFIG_NOSYSTEM", "1")
			.output()
			.expect("runs Git");
		assert!(output.status.success(), "{output:?}");
		String::from_utf8(output.stdout).expect("UTF-8")
	};
	git(&["init", "--quiet"]);
	let listed = git(&["ls-files", "--others", "--exclude-standard", "-z"]);
	let by_git: BTreeSet<String> = listed
		.split('\0')
		.filter(|path| !path.is_empty())
		.map(|path| path.replace(".gitignore", ".nibignore"))
		.collect();

	let mut rng = TestRng::new("nibignore like git");
	let (_, mut library) = library("nibignore like git", &mut rng);
	let personal = library.personal_space();
	let started = library
		.start_place(personal, &tree_root, None, now() + 1_000, &mut rng)
		.expect("starts");
	let by_folder: BTreeSet<String> = started
		.committed
		.changes
		.iter()
		.map(|change| change.path.clone())
		.collect();
	assert_eq!(by_folder, by_git);
}

#[test]
fn paths_never_leave_the_place_nor_name_the_library_or_git() {
	use nibkeep_node::is_safe_path;
	for safe in [
		"a.txt",
		"docs/a.txt",
		".github/workflows/ci.yml",
		".gitignore",
		".nibignore",
		"git/a",
		"nib",
		"a..b",
	] {
		assert!(is_safe_path(safe), "{safe}");
	}
	for unsafe_path in [
		"",
		"/a",
		"a/",
		"a//b",
		"./a",
		"a/./b",
		"..",
		"../a",
		"a/../../b",
		"a\\b",
		"a\0b",
		".git",
		".git/config",
		"x/.git/hooks/post-checkout",
		".GIT/config",
		".Git/config",
		".git./config",
		".git /config",
		".git::$INDEX_ALLOCATION/config",
		"git~1/config",
		".g\u{200c}it/config",
		".nib",
		".nib/keys.cbor",
		".NIB/keys.cbor",
		"nib~1/keys.cbor",
	] {
		assert!(!is_safe_path(unsafe_path), "{unsafe_path:?}");
	}
	// Only the composed form: what a Mac writes decomposed is recorded composed.
	assert!(is_safe_path("caf\u{e9}.txt"));
	assert!(!is_safe_path("cafe\u{301}.txt"));
}

#[test]
fn purging_one_file_of_a_commit_leaves_the_others_as_they_were_written() {
	let mut rng = TestRng::new("place purge one");
	let files = [
		("a.txt", "Alpha\n"),
		("b.txt", "Leaked\n"),
		("c.txt", "Gamma\n"),
	];
	let (mut library, folder, _root) = with_folder("place purge one", &files, &mut rng);
	let personal = library.personal_space();
	let (a, b, c) = (
		at_path(&library, folder, "a.txt"),
		at_path(&library, folder, "b.txt"),
		at_path(&library, folder, "c.txt"),
	);
	let history = |library: &Library, entity| {
		library
			.history(personal, entity, Some(&CONTENT))
			.expect("reads history")
	};
	let (a_before, c_before) = (history(&library, a), history(&library, c));
	let leaked = values(&library, b, &CONTENT)[0].clone();
	library
		.purge(
			personal,
			b,
			&CONTENT,
			Some(&leaked),
			now() + 2_000,
			&mut rng,
		)
		.expect("purges");
	// Each file was a part of its own, so the purge stated none of the others again: their
	// history is as it was, and so is a view of a moment before the purge.
	assert_eq!(history(&library, a), a_before);
	assert_eq!(history(&library, c), c_before);
	for entity in [a, c] {
		let past = history(&library, entity).expect("a history");
		let restated = past
			.fields
			.iter()
			.flat_map(|field| &field.values)
			.any(|value| value.restated.is_some());
		assert!(!restated, "{past:?}");
	}
	let then = scratch("place purge one, then");
	fs::remove_dir(&then).expect("removes");
	library
		.write_folder(
			personal,
			folder,
			&then,
			FolderPoint::AsOf(now() + 1_500),
			now() + 3_000,
			&mut rng,
		)
		.expect("writes");
	assert_eq!(
		fs::read_to_string(then.join("a.txt")).expect("reads"),
		"Alpha\n"
	);
	assert_eq!(
		fs::read_to_string(then.join("c.txt")).expect("reads"),
		"Gamma\n"
	);
	// The commit is still one, with its message.
	let log = library
		.folder_log(personal, folder, None)
		.expect("reads the log");
	let start: Vec<_> = log
		.iter()
		.filter(|entry| entry.message.as_deref() == Some("Start"))
		.collect();
	assert_eq!(start.len(), 1, "{log:?}");
	assert_eq!(start[0].part, None);
	// The purge stated again the statement that counts b.txt's part, so the commit is whole
	// still, and a view of its revision has the other files.
	nibkeep_testkit::assert_empty!(
		library
			.place_status(personal, folder)
			.expect("status")
			.cut_short
	);
	let at_revision = scratch("place purge one, at its revision");
	fs::remove_dir(&at_revision).expect("removes");
	let revision = start[0].revision.expect("a revision");
	library
		.write_folder(
			personal,
			folder,
			&at_revision,
			FolderPoint::Revision(revision),
			now() + 3_000,
			&mut rng,
		)
		.expect("writes");
	for (path, content) in [("a.txt", "Alpha\n"), ("c.txt", "Gamma\n")] {
		assert_eq!(
			fs::read_to_string(at_revision.join(path)).expect("reads"),
			content
		);
	}
}

#[test]
fn a_purge_deletes_the_copies_not_edited_and_takes_the_content_out_of_the_index() {
	let mut rng = TestRng::new("place purge");
	let files = [
		("a.txt", "Leaked token\n"),
		("b.txt", "Leaked token\n"),
		("c.txt", "Kept\n"),
	];
	let (mut library, folder, root) = with_folder("place purge", &files, &mut rng);
	let personal = library.personal_space();
	let a = at_path(&library, folder, "a.txt");
	write(&root, "b.txt", "Leaked token, and an edit\n");
	let leaked = values(&library, a, &CONTENT)[0].clone();
	let purge = library
		.purgeable(personal, a, &CONTENT, Some(&leaked))
		.expect("can purge");
	let copies: Vec<(PathBuf, bool)> = purge
		.place_copies
		.iter()
		.map(|copy| (copy.path.clone(), copy.edited))
		.collect();
	assert_eq!(
		copies,
		[(root.join("a.txt"), false), (root.join("b.txt"), true)]
	);
	let purge = library
		.purge(
			personal,
			a,
			&CONTENT,
			Some(&leaked),
			now() + 2_000,
			&mut rng,
		)
		.expect("purges");
	let deleted: Vec<bool> = purge.place_copies.iter().map(|copy| copy.deleted).collect();
	assert_eq!(deleted, [true, false]);
	assert!(!root.join("a.txt").exists(), "the copy as it was committed");
	assert_eq!(
		fs::read_to_string(root.join("b.txt")).expect("reads"),
		"Leaked token, and an edit\n",
		"an edited copy stays"
	);
	// The index no longer says what a.txt held, so its copy is not taken as deleted. The
	// edited copy was edited from content that is gone, so the person commits it knowingly.
	let status = library.place_status(personal, folder).expect("status");
	assert_eq!(
		changes(&status.changes),
		[("b.txt".to_owned(), Change::Unknown)]
	);
	nibkeep_testkit::assert_empty!(status.behind);
	assert!(matches!(
		library.commit_place(
			personal,
			folder,
			&Commit::new(None),
			now() + 3_000,
			&mut rng
		),
		Err(NodeError::UnknownVersion(_))
	));
	library
		.commit_place(
			personal,
			folder,
			&Commit::new(None).with_force(),
			now() + 4_000,
			&mut rng,
		)
		.expect("commits the edit");
	nibkeep_testkit::assert_empty!(
		library
			.place_status(personal, folder)
			.expect("status")
			.changes
	);
	// A copy of the purged content, made anywhere in the folder, is never committed.
	write(&root, "again.txt", "Leaked token\n");
	let status = library.place_status(personal, folder).expect("status");
	nibkeep_testkit::assert_empty!(status.changes);
	let committed = library
		.commit_place(
			personal,
			folder,
			&Commit::new(None),
			now() + 5_000,
			&mut rng,
		)
		.expect("commits nothing");
	nibkeep_testkit::assert_empty!(committed.changes);
}

#[test]
fn a_copy_with_none_of_its_files_is_not_taken_for_files_all_deleted() {
	let mut rng = TestRng::new("place emptied");
	let files = [("a.txt", "a"), ("docs/b.txt", "b")];
	let (mut library, folder, root) = with_folder("place emptied", &files, &mut rng);
	let personal = library.personal_space();
	// A folder that is gone, as when it moved, is no folder whose files were deleted.
	let moved = root.with_file_name("place emptied, moved");
	let _ = fs::remove_dir_all(&moved);
	fs::rename(&root, &moved).expect("moves the folder");
	assert!(matches!(
		library.place_status(personal, folder),
		Err(NodeError::PlaceGone(_))
	));
	assert!(matches!(
		library.commit_place(
			personal,
			folder,
			&Commit::new(None),
			now() + 2_000,
			&mut rng
		),
		Err(NodeError::PlaceGone(_))
	));
	// An empty folder in its place, as a drive that is not there leaves, is not emptied for
	// good unless the person says so.
	fs::create_dir(&root).expect("makes an empty folder");
	assert!(matches!(
		library.commit_place(
			personal,
			folder,
			&Commit::new(None),
			now() + 3_000,
			&mut rng
		),
		Err(NodeError::PlaceEmptied(_))
	));
	let committed = library
		.commit_place(
			personal,
			folder,
			&Commit::new(None).with_force(),
			now() + 4_000,
			&mut rng,
		)
		.expect("deletes them all");
	assert_eq!(committed.changes.len(), 2);
	nibkeep_testkit::assert_empty!(library.folder_entries(personal, folder).expect("reads"));
}

#[test]
fn a_file_that_nibignore_names_after_it_was_committed_stays_in_the_folder() {
	let mut rng = TestRng::new("place ignored later");
	let files = [("a.log", "first"), ("b.txt", "b")];
	let (library, folder, root) = with_folder("place ignored later", &files, &mut rng);
	let personal = library.personal_space();
	write(&root, ".nibignore", "*.log\n");
	write(&root, "a.log", "second, longer");
	write(&root, "c.log", "never taken");
	let status = library.place_status(personal, folder).expect("status");
	assert_eq!(
		changes(&status.changes),
		[
			(".nibignore".to_owned(), Change::New),
			("a.log".to_owned(), Change::Edited),
		]
	);
	fs::remove_file(root.join("a.log")).expect("deletes");
	let status = library.place_status(personal, folder).expect("status");
	assert_eq!(
		changes(&status.changes),
		[
			(".nibignore".to_owned(), Change::New),
			("a.log".to_owned(), Change::Deleted),
		]
	);
}

/// Sets a folder's permissions, on Unix.
#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
	use std::os::unix::fs::PermissionsExt;
	fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("sets permissions");
}

#[cfg(unix)]
#[test]
fn a_purged_copy_that_cannot_be_deleted_yet_is_never_committed_again() {
	let mut rng = TestRng::new("place purge held");
	let files = [("locked/token.txt", "Leaked token\n"), ("b.txt", "b")];
	let (mut library, folder, root) = with_folder("place purge held", &files, &mut rng);
	let personal = library.personal_space();
	let token = at_path(&library, folder, "locked/token.txt");
	let leaked = values(&library, token, &CONTENT)[0].clone();
	// Its folder lets nothing be deleted from it.
	set_mode(&root.join("locked"), 0o555);
	let purge = library
		.purge(
			personal,
			token,
			&CONTENT,
			Some(&leaked),
			now() + 2_000,
			&mut rng,
		)
		.expect("purges");
	assert_eq!(purge.place_copies.len(), 1);
	assert!(!purge.place_copies[0].deleted);
	assert!(root.join("locked/token.txt").exists());
	let status = library.place_status(personal, folder).expect("status");
	nibkeep_testkit::assert_empty!(status.changes);
	assert_eq!(status.skipped.len(), 1, "{:?}", status.skipped);
	let nothing = library
		.commit_place(
			personal,
			folder,
			&Commit::new(None),
			now() + 3_000,
			&mut rng,
		)
		.expect("commits nothing");
	nibkeep_testkit::assert_empty!(nothing.changes);
	// Once it can be, the next status deletes it.
	set_mode(&root.join("locked"), 0o755);
	let status = library.place_status(personal, folder).expect("status");
	assert!(!root.join("locked/token.txt").exists());
	nibkeep_testkit::assert_empty!(status.changes);
	nibkeep_testkit::assert_empty!(status.skipped);
}

#[cfg(target_os = "linux")]
#[test]
fn a_decomposed_name_on_the_disk_is_its_composed_path_in_the_folder() {
	let mut rng = TestRng::new("place decomposed");
	let files = [("cafe\u{301}/menu.txt", "Coffee\n"), ("b.txt", "b")];
	let (mut library, folder, root) = with_folder("place decomposed", &files, &mut rng);
	let personal = library.personal_space();
	let menu = at_path(&library, folder, "caf\u{e9}/menu.txt");
	// A `.nibignore` that names it later leaves it in the folder, found by its composed path.
	write(&root, ".nibignore", "caf\u{e9}/\n");
	let status = library.place_status(personal, folder).expect("status");
	assert_eq!(
		changes(&status.changes),
		[(".nibignore".to_owned(), Change::New)]
	);
	library
		.move_in_folder(
			personal,
			folder,
			("caf\u{e9}/menu.txt", "menu.txt"),
			now() + 2_000,
			&mut rng,
		)
		.expect("moves it");
	assert_eq!(at_path(&library, folder, "menu.txt"), menu);
	assert!(root.join("menu.txt").exists());
}

#[cfg(unix)]
#[test]
fn a_folder_that_cannot_be_read_is_not_taken_for_its_files_deleted() {
	let mut rng = TestRng::new("place unreadable");
	let files = [("docs/a.txt", "a"), ("docs/b.txt", "b"), ("c.txt", "c")];
	let (mut library, folder, root) = with_folder("place unreadable", &files, &mut rng);
	let personal = library.personal_space();
	set_mode(&root.join("docs"), 0o000);
	let status = library.place_status(personal, folder);
	let committed = library.commit_place(
		personal,
		folder,
		&Commit::new(None),
		now() + 2_000,
		&mut rng,
	);
	set_mode(&root.join("docs"), 0o755);
	let status = status.expect("status");
	nibkeep_testkit::assert_empty!(status.changes);
	let skipped: Vec<&str> = status
		.skipped
		.iter()
		.map(|(path, _)| path.as_str())
		.collect();
	assert_eq!(skipped, ["docs", "docs/a.txt", "docs/b.txt"]);
	nibkeep_testkit::assert_empty!(committed.expect("commits").changes);
	assert_eq!(
		library
			.folder_entries(personal, folder)
			.expect("reads")
			.len(),
		3
	);
}

#[test]
fn a_copy_emptied_with_a_purged_file_in_the_folder_is_still_not_taken_for_files_all_deleted() {
	let mut rng = TestRng::new("place emptied after purge");
	let files = [("a.txt", "Leaked\n"), ("b.txt", "b"), ("c.txt", "c")];
	let (mut library, folder, root) = with_folder("place emptied after purge", &files, &mut rng);
	let personal = library.personal_space();
	let a = at_path(&library, folder, "a.txt");
	let leaked = values(&library, a, &CONTENT)[0].clone();
	library
		.purge(
			personal,
			a,
			&CONTENT,
			Some(&leaked),
			now() + 2_000,
			&mut rng,
		)
		.expect("purges");
	fs::remove_dir_all(&root).expect("empties it");
	fs::create_dir(&root).expect("leaves an empty folder");
	assert!(matches!(
		library.commit_place(
			personal,
			folder,
			&Commit::new(None),
			now() + 3_000,
			&mut rng
		),
		Err(NodeError::PlaceEmptied(_))
	));
}

#[test]
fn no_place_is_in_the_library_s_own_folder_or_in_git_s() {
	let mut rng = TestRng::new("place reserved folders");
	let (directory, library) = library("place reserved folders", &mut rng);
	let personal = library.personal_space();
	let inside = directory.join("inside");
	fs::create_dir_all(&inside).expect("makes a folder");
	assert!(matches!(
		library.would_start_place((personal, None), &inside),
		Err(NodeError::NoPlaceAllowed(_))
	));
	let hooks = scratch("place reserved folders, repository").join(".git/hooks");
	fs::create_dir_all(&hooks).expect("makes a repository");
	assert!(matches!(
		library.would_start_place((personal, None), &hooks),
		Err(NodeError::NoPlaceAllowed(_))
	));
	// A place that holds the library leaves the library out, whatever its name.
	let holder = directory
		.parent()
		.expect("a parent")
		.join("place reserved folders, holder");
	let _ = fs::remove_dir_all(&holder);
	fs::create_dir_all(&holder).expect("makes a folder");
	write(&holder, "notes.md", "# Notes\n");
	let replica = library.close();
	let moved = holder.join("data");
	fs::rename(&directory, &moved).expect("moves the library");
	drop(replica);
	let mut library =
		Library::open(&moved, &nibkeep_node::Unlocker::Passphrase("correct horse")).expect("opens");
	let started = library
		.start_place(personal, &holder, None, now() + 1_000, &mut rng)
		.expect("starts");
	let paths: Vec<&str> = started
		.committed
		.changes
		.iter()
		.map(|change| change.path.as_str())
		.collect();
	assert_eq!(paths, ["notes.md"]);
}

#[cfg(unix)]
#[test]
fn a_link_named_on_the_command_line_is_the_link() {
	let mut rng = TestRng::new("place link named");
	let files = [("releases/v2/app", "app")];
	let (mut library, folder, root) = with_folder("place link named", &files, &mut rng);
	let personal = library.personal_space();
	std::os::unix::fs::symlink("releases/v2", root.join("current")).expect("links");
	library
		.commit_place(
			personal,
			folder,
			&Commit::new(None),
			now() + 2_000,
			&mut rng,
		)
		.expect("commits the link");
	assert_eq!(
		nibkeep_node::path_in_place(&root, &root.join("current")).expect("a path"),
		"current"
	);
	library
		.move_in_folder(
			personal,
			folder,
			("current", "latest"),
			now() + 3_000,
			&mut rng,
		)
		.expect("moves the link");
	assert!(root.join("releases/v2/app").exists(), "its target stays");
	assert!(
		fs::symlink_metadata(root.join("latest"))
			.expect("the link")
			.file_type()
			.is_symlink()
	);
}

#[test]
fn a_move_never_lands_on_a_path_that_the_folder_holds() {
	let mut rng = TestRng::new("place move onto held");
	let files = [("a.txt", "a"), ("b.txt", "b"), ("docs/c.txt", "c")];
	let (mut library, folder, root) = with_folder("place move onto held", &files, &mut rng);
	let personal = library.personal_space();
	fs::remove_file(root.join("b.txt")).expect("deletes the copy, not yet committed");
	for onto in ["b.txt", "docs", "b.txt/x"] {
		assert!(
			matches!(
				library.move_in_folder(personal, folder, ("a.txt", onto), now() + 2_000, &mut rng),
				Err(NodeError::PlaceTaken(_))
			),
			"{onto}"
		);
	}
	assert!(root.join("a.txt").exists());
}

#[test]
fn a_folder_replaced_by_a_file_deletes_what_was_in_it() {
	let mut rng = TestRng::new("place folder to file");
	let files = [("docs/a.txt", "a"), ("b.txt", "b")];
	let (library, folder, root) = with_folder("place folder to file", &files, &mut rng);
	let personal = library.personal_space();
	fs::remove_dir_all(root.join("docs")).expect("deletes the folder");
	write(&root, "docs", "now a file");
	let status = library.place_status(personal, folder).expect("status");
	assert_eq!(
		changes(&status.changes),
		[
			("docs".to_owned(), Change::New),
			("docs/a.txt".to_owned(), Change::Deleted),
		]
	);
}

#[test]
fn a_commit_whose_parts_have_not_come_is_listed_until_it_is_taken_as_it_is() {
	let mut rng = TestRng::new("place cut short");
	let (mut library, folder, root) = with_folder("place cut short", &[("a.txt", "a")], &mut rng);
	let personal = library.personal_space();
	// A commit of three parts, none of which came, as a sync cut short after it leaves it.
	let first = library
		.create_entity(
			personal,
			&[REVISION],
			vec![
				(REVISION_OF, Value::Reference(folder)),
				(PARTS, Value::Integer(3)),
			],
			now() + 2_000,
			&mut rng,
		)
		.expect("records the commit");
	let status = library.place_status(personal, folder).expect("status");
	assert_eq!(status.cut_short.len(), 1);
	assert_eq!(status.cut_short[0].revision, first);
	assert_eq!(
		(status.cut_short[0].made, status.cut_short[0].parts),
		(0, 3)
	);
	let taken = library
		.take_commits_in_part(personal, folder, now() + 3_000, &mut rng)
		.expect("takes it as it is");
	assert_eq!(taken, status.cut_short);
	assert_eq!(values(&library, first, &PARTS), [Value::Integer(0)]);
	write(&root, "a.txt", "aa");
	library
		.commit_place(
			personal,
			folder,
			&Commit::new(None),
			now() + 4_000,
			&mut rng,
		)
		.expect("commits");
	let status = library.place_status(personal, folder).expect("status");
	nibkeep_testkit::assert_empty!(status.cut_short);
	nibkeep_testkit::assert_empty!(status.changes);
}

#[test]
fn a_place_counts_only_on_the_replica_that_recorded_it() {
	let mut rng = TestRng::new("place root elsewhere");
	let (_, mut laptop) = library("place root elsewhere, laptop", &mut rng);
	let desk_directory =
		nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), "place root elsewhere, desk");
	fs::remove_dir(&desk_directory).expect("removes");
	let code = nibkeep_node::PairingCode::generate(&mut rng);
	let (paired, joined) = common::pair_with(&mut laptop, &desk_directory, &code, &code, &mut rng);
	paired.expect("the laptop paired");
	let mut desk = joined.expect("the desk joined").library;
	let personal = laptop.personal_space();
	let laptop_device = laptop.status().expect("status").device.id;
	// The desk, turned against its user, names a folder of the laptop's as a place of the
	// folder.
	let home = scratch("place root elsewhere, home");
	write(&home, "secret.txt", "keys");
	desk.install_standard(
		personal,
		&[nibkeep_std::FOLDER, nibkeep_std::FOLDER_PLACE],
		now() + 1_000,
		&mut rng,
	)
	.expect("installs the types");
	let folder = desk
		.create_entity(
			personal,
			&[nibkeep_std::FOLDER],
			vec![],
			now() + 2_000,
			&mut rng,
		)
		.expect("makes a folder");
	desk.create_entity(
		personal,
		&[nibkeep_std::FOLDER_PLACE],
		vec![
			(nibkeep_std::PLACE_OF, Value::Reference(folder)),
			(nibkeep_std::ON_DEVICE, Value::Reference(laptop_device)),
			(nibkeep_std::PATH, Value::Text(home.display().to_string())),
			(nibkeep_std::PLACE_MODE, Value::Text("commits".to_owned())),
		],
		now() + 3_000,
		&mut rng,
	)
	.expect("records the place");
	let (first, second) = common::sync_in_memory(&mut desk, &mut laptop, now() + 4_000, (1, 2));
	first.expect("the desk synced");
	second.expect("the laptop synced");
	assert!(laptop.place_at(personal, &home).expect("looks").is_none());
	laptop
		.add_file(personal, &home.join("secret.txt"), now() + 5_000, &mut rng)
		.expect("adds a file there, which is in no place");
}

#[test]
fn a_root_outlives_a_purge_made_on_another_device_and_the_purge_reaches_its_copy() {
	let mut rng = TestRng::new("place purged elsewhere");
	let files = [("token.txt", "Leaked token\n"), ("b.txt", "b")];
	let (mut laptop, folder, root) =
		with_folder("place purged elsewhere, laptop", &files, &mut rng);
	let desk_directory = nibkeep_testkit::empty_directory(
		env!("CARGO_TARGET_TMPDIR"),
		"place purged elsewhere, desk",
	);
	fs::remove_dir(&desk_directory).expect("removes");
	let code = nibkeep_node::PairingCode::generate(&mut rng);
	let (paired, joined) = common::pair_with(&mut laptop, &desk_directory, &code, &code, &mut rng);
	paired.expect("the laptop paired");
	let mut desk = joined.expect("the desk joined").library;
	let personal = laptop.personal_space();
	let token = at_path(&laptop, folder, "token.txt");
	let leaked = values(&laptop, token, &CONTENT)[0].clone();
	desk.purge(
		personal,
		token,
		&CONTENT,
		Some(&leaked),
		now() + 2_000,
		&mut rng,
	)
	.expect("the desk purges");
	let (first, second) = common::sync_in_memory(&mut desk, &mut laptop, now() + 3_000, (1, 2));
	first.expect("the desk synced");
	let synced = second.expect("the laptop synced");
	// The laptop's copy goes as the sync settles, and the space is still its folder.
	assert!(!root.join("token.txt").exists(), "{synced:?}");
	let status = laptop
		.place_status(personal, folder)
		.expect("still the laptop's folder");
	nibkeep_testkit::assert_empty!(status.changes);
	assert!(laptop.place_at(personal, &root).expect("looks").is_some());
}

#[test]
fn a_purge_that_comes_while_the_drive_is_away_reaches_the_copy_when_it_is_back() {
	let mut rng = TestRng::new("place purge drive away");
	let files = [("token.txt", "Leaked token\n"), ("b.txt", "b")];
	let (mut library, folder, root) = with_folder("place purge drive away", &files, &mut rng);
	let personal = library.personal_space();
	let token = at_path(&library, folder, "token.txt");
	let leaked = values(&library, token, &CONTENT)[0].clone();
	let away = root.with_file_name("place purge drive away, away");
	let _ = fs::remove_dir_all(&away);
	fs::rename(&root, &away).expect("the drive goes");
	fs::create_dir(&root).expect("an empty mount point");
	library
		.purge(
			personal,
			token,
			&CONTENT,
			Some(&leaked),
			now() + 2_000,
			&mut rng,
		)
		.expect("purges");
	assert!(matches!(
		library.commit_place(
			personal,
			folder,
			&Commit::new(None),
			now() + 3_000,
			&mut rng
		),
		Err(NodeError::PlaceEmptied(_))
	));
	fs::remove_dir(&root).expect("the mount point");
	fs::rename(&away, &root).expect("the drive is back");
	let status = library.place_status(personal, folder).expect("status");
	assert!(!root.join("token.txt").exists());
	nibkeep_testkit::assert_empty!(status.changes);
}

#[test]
fn a_folder_that_holds_a_checkout_does_not_move() {
	let mut rng = TestRng::new("place move checkout");
	let files = [("docs/a.txt", "a")];
	let (mut library, folder, root) = with_folder("place move checkout", &files, &mut rng);
	let personal = library.personal_space();
	let outside = scratch("place move checkout, outside");
	let report = write(&outside, "report.txt", "Report\n");
	let added = library
		.add_file(personal, &report, now() + 2_000, &mut rng)
		.expect("adds a file outside the place");
	library
		.checkout(
			personal,
			added.file,
			&root.join("docs"),
			now() + 3_000,
			&mut rng,
		)
		.expect("checks it out into the place");
	nibkeep_testkit::assert_empty!(
		library
			.place_status(personal, folder)
			.expect("status")
			.changes
	);
	assert!(matches!(
		library.move_in_folder(personal, folder, ("docs", "notes"), now() + 4_000, &mut rng),
		Err(NodeError::HoldsOtherCopies(_))
	));
	assert!(root.join("docs/report.txt").exists());
}

#[test]
fn a_file_deleted_and_restored_outside_a_commit_reaches_the_copy_with_a_pull() {
	let mut rng = TestRng::new("place file deleted apart");
	let files = [("a.txt", "a"), ("b.txt", "b")];
	let (mut library, folder, root) = with_folder("place file deleted apart", &files, &mut rng);
	let personal = library.personal_space();
	let a = at_path(&library, folder, "a.txt");
	let edit = |library: &mut Library, edit: Edit, at: u64, rng: &mut TestRng| {
		library
			.edit_entity(personal, a, vec![edit], &common::today(), now() + at, rng)
			.expect("edits");
	};
	edit(&mut library, Edit::Delete, 2_000, &mut rng);
	let status = library.place_status(personal, folder).expect("status");
	assert_eq!(status.behind, ["a.txt"]);
	nibkeep_testkit::assert_empty!(status.changes);
	assert!(root.join("a.txt").exists());
	let updated = library.update_place(personal, folder).expect("pulls");
	assert_eq!(updated.deleted, ["a.txt"]);
	assert!(!root.join("a.txt").exists());
	edit(&mut library, Edit::Restore, 3_000, &mut rng);
	let updated = library.update_place(personal, folder).expect("pulls");
	assert_eq!(updated.written, ["a.txt"]);
	assert_eq!(at_path(&library, folder, "a.txt"), a);
}

#[test]
fn a_folder_moves_with_every_file_that_competes_for_a_path_in_it() {
	let mut rng = TestRng::new("place move competing");
	let files = [("docs/a.txt", "a"), ("b.txt", "b")];
	let (mut library, folder, root) = with_folder("place move competing", &files, &mut rng);
	let personal = library.personal_space();
	let content = values(&library, at_path(&library, folder, "b.txt"), &CONTENT);
	let docs = values(
		&library,
		at_path(&library, folder, "docs/a.txt"),
		&PARENT_FOLDER,
	);
	let docs = docs[0].as_reference().expect("a folder");
	// Another device added a file at the same path, offline.
	let other = library
		.create_entity(
			personal,
			&[FILE],
			placed(docs, "a.txt")
				.into_iter()
				.chain([(CONTENT, content[0].clone())])
				.collect(),
			now() + 2_000,
			&mut rng,
		)
		.expect("adds a competing file");
	let status = library.place_status(personal, folder).expect("status");
	assert_eq!(status.behind, ["docs/a.txt"]);
	library
		.move_in_folder(personal, folder, ("docs", "notes"), now() + 3_000, &mut rng)
		.expect("moves");
	assert_eq!(
		values(&library, other, &PARENT_FOLDER),
		[Value::Reference(docs)]
	);
	assert_eq!(
		values(&library, docs, &fields::NAME),
		[Value::Name(nibkeep_model::Name::new("notes"))]
	);
	assert!(root.join("notes/a.txt").exists());
}
