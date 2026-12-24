//! Trees, the earlier shape of folders with commits, and what becomes of them
//! (`docs/spec/files.md`, section 10): they read as folders; nothing is recorded in one until a
//! person turns the space's trees into folders; then their files, history and secret files are
//! as they were, and each device's copy is a place, with the edits it had.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use nibkeep_base::{EntityId, StatementId};
use nibkeep_crypto::PassphraseParams;
use nibkeep_model::{Name, Value, fields};
use nibkeep_node::{
	Change, Commit, Edit, FolderLogEntry, FolderPoint, InFolder, Library, MemberRole,
	NewProtection, NodeError, PairingCode, PlaceChange, PlaceStatus, Unlocker, resolved_path,
};
use nibkeep_std::{
	COMMITTED_IN, CONTENT, FILE, FOLDER, IN_TREE, PARENT_FOLDER, TREE, TREE_PATH,
	folder_of_tree_path,
};
use nibkeep_testkit::TestRng;
use rusqlite::params;

use crate::common::old_trees::{Did, OldEntry, OldTree, has_old_index, old_index};
use crate::common::{
	invite_member, library, now, pair_ai_agent_named, pair_with, sync_in_memory, sync_rounds,
	this_day, today, user_library,
};

const PASSPHRASE: Unlocker<'static> = Unlocker::Passphrase("correct horse");

fn scratch(name: &str) -> PathBuf {
	let made = nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), name);
	resolved_path(&made).expect("resolves")
}

/// Writes a file, with its folders, and makes it look written an hour ago.
fn write(root: &Path, path: &str, content: &str) {
	let path = root.join(path);
	fs::create_dir_all(path.parent().expect("a folder")).expect("makes folders");
	fs::write(&path, content).expect("writes");
	let hour_ago = SystemTime::now() - Duration::from_secs(3_600);
	fs::File::options()
		.write(true)
		.open(&path)
		.and_then(|file| file.set_modified(hour_ago))
		.expect("ages");
}

fn paths(library: &Library, tree: EntityId) -> Vec<String> {
	let entries = library.folder_entries(library.personal_space(), tree);
	(entries.expect("reads").into_iter())
		.map(|entry| entry.path)
		.collect()
}

fn log(library: &Library, tree: EntityId) -> Vec<FolderLogEntry> {
	let log = library.folder_log(library.personal_space(), tree, None);
	(log.expect("reads").into_iter())
		.map(|entry| FolderLogEntry {
			// Known only where the folder has a place.
			in_copy: None,
			..entry
		})
		.collect()
}

fn status(library: &Library, tree: EntityId) -> PlaceStatus {
	library
		.place_status(library.personal_space(), tree)
		.expect("reads")
}

fn changes(changes: &[PlaceChange]) -> Vec<(&str, Change)> {
	(changes.iter())
		.map(|change| (change.path.as_str(), change.change.clone()))
		.collect()
}

/// The current statements of a field, and its values.
fn said(
	library: &Library,
	entity: EntityId,
	field: &nibkeep_model::FieldName,
) -> Vec<(Vec<StatementId>, Value)> {
	let entity = library.entity(library.personal_space(), entity, this_day());
	(entity
		.expect("reads")
		.expect("the entity")
		.values(field)
		.iter())
	.map(|shown| (shown.statements.clone(), shown.value.clone()))
	.collect()
}

/// A library with a tree of three commits: files in folders and a link; then an edit, a move and
/// a deletion; then a file that takes the path of the deleted one.
fn with_history(name: &str, rng: &mut TestRng) -> (PathBuf, Library, OldTree) {
	let (directory, mut library) = library(name, rng);
	let mut old = OldTree::new(&mut library, "Site", now() + 1_000, rng);
	let first = [
		("readme.md", Did::Wrote("one\ntwo\n")),
		("pages/start.md", Did::Wrote("Start\n")),
		("pages/more/about.md", Did::Wrote("About\n")),
		("pages/latest", Did::Linked("start.md")),
	];
	old.commit(&mut library, "Start", &first, rng);
	let second = [
		("readme.md", Did::Wrote("one\nTWO\n")),
		("pages/more/about.md", Did::Moved("about/us.md")),
		("pages/start.md", Did::Deleted),
	];
	old.commit(&mut library, "Second", &second, rng);
	let third = [("pages/start.md", Did::Wrote("Again\n"))];
	old.commit(&mut library, "Third", &third, rng);
	(directory, library, old)
}

fn turn(library: &mut Library, at: u64, rng: &mut TestRng) -> Vec<nibkeep_node::EarlierTree> {
	let personal = library.personal_space();
	library
		.turn_trees_into_folders(personal, at, rng)
		.expect("turns")
}

#[test]
fn a_tree_turned_into_a_folder_holds_what_it_held_with_its_history() {
	let mut rng = TestRng::new("turned with history");
	let (_, mut library, old) = with_history("turned with history", &mut rng);
	let personal = library.personal_space();
	let held = ["about/us.md", "pages/latest", "pages/start.md", "readme.md"];
	assert_eq!(paths(&library, old.tree), held);
	// What the folder held at each commit, and between two of them, by how that differs from
	// what it holds now.
	let states = |library: &Library| -> Vec<Vec<nibkeep_node::FileDiff>> {
		(old.revisions.iter())
			.map(|&revision| FolderPoint::Revision(revision))
			.chain([FolderPoint::AsOf(now() + 2_500)])
			.map(|point| {
				let between = Some((point, FolderPoint::Now));
				library
					.folder_diff(personal, old.tree, between)
					.expect("reads")
			})
			.collect()
	};
	let blame = |library: &Library| {
		library
			.folder_blame(personal, old.tree, "readme.md")
			.expect("reads")
	};
	let of_file = |library: &Library, path: &str| {
		library
			.folder_log(personal, old.tree, Some(path))
			.expect("reads")
	};
	let before = (
		log(&library, old.tree),
		states(&library),
		blame(&library),
		of_file(&library, "about/us.md"),
		of_file(&library, "pages"),
	);
	let messages: Vec<_> = (before.0.iter())
		.map(|entry| entry.message.as_deref().unwrap_or("-"))
		.collect();
	assert_eq!(messages, ["Third", "Second", "Start"]);
	let from = "pages/more/about.md".to_owned();
	assert_eq!(
		changes(&before.0[1].changes),
		[
			("about/us.md", Change::Moved { from }),
			("pages/start.md", Change::Deleted),
			("readme.md", Change::Edited),
		]
	);
	assert_eq!(blame(&library)[1].revision, Some(old.revisions[1]));

	let earlier = library.earlier_trees(personal).expect("reads");
	assert_eq!(earlier.len(), 1);
	assert_eq!(earlier[0].id, old.tree);
	assert_eq!(earlier[0].name.as_deref(), Some("Site"));
	assert_eq!((earlier[0].files, earlier[0].deleted), (4, false));
	assert_eq!(turn(&mut library, now() + 10_000, &mut rng), earlier);
	assert_eq!(library.earlier_trees(personal).expect("reads"), []);

	assert_eq!(paths(&library, old.tree), held);
	let after = (
		log(&library, old.tree),
		states(&library),
		blame(&library),
		of_file(&library, "about/us.md"),
		of_file(&library, "pages"),
	);
	assert_eq!(after, before);
	// Each thing says where it is by its home and its name alone.
	let types = library
		.entity(personal, old.tree, this_day())
		.expect("reads")
		.expect("the folder")
		.types;
	assert_eq!(types, [FOLDER]);
	let pages = folder_of_tree_path(personal, old.tree, "pages");
	for (path, home) in [("pages/start.md", pages), ("readme.md", old.tree)] {
		let file = old.files[path];
		assert_eq!(
			said(&library, file, &PARENT_FOLDER)[0].1,
			Value::Reference(home)
		);
		for field in [&IN_TREE, &TREE_PATH, &COMMITTED_IN] {
			assert_eq!(said(&library, file, field), [], "{field} of {path}");
		}
	}
	// A second time there is nothing to turn.
	let changes_kept = library.changes_kept().expect("counts");
	assert_eq!(turn(&mut library, now() + 11_000, &mut rng), []);
	assert_eq!(library.changes_kept().expect("counts"), changes_kept);
	let report = library.verify(now() + 12_000).expect("verifies");
	assert!(report.spaces[0].problems.is_empty(), "{report:?}");
}

#[test]
fn nothing_is_recorded_in_a_tree_before_it_is_turned() {
	let mut rng = TestRng::new("not turned");
	let (_, mut library, mut old) = with_history("not turned", &mut rng);
	let personal = library.personal_space();
	let around = scratch("not turned, folder");
	let root = around.join("site");
	write(&root, "readme.md", "Mine\n");
	old.root(&mut library, &root, &mut rng);
	let refused = |result: Result<(), NodeError>| {
		assert!(
			matches!(&result, Err(NodeError::EarlierTree(name)) if name == "Site"),
			"{result:?}"
		);
	};
	let top = nibkeep_files::top(personal);
	for of in [old.tree, top] {
		refused(library.place_status(personal, of).map(drop));
	}
	let commit = Commit::new(Some("Mine"));
	refused(
		library
			.commit_place(personal, old.tree, &commit, now() + 9_000, &mut rng)
			.map(drop),
	);
	let elsewhere = scratch("not turned, elsewhere");
	let copy = library.write_folder(
		personal,
		old.tree,
		&elsewhere,
		FolderPoint::Now,
		now() + 9_000,
		&mut rng,
	);
	refused(copy.map(drop));
	// Its folder is found, and starts no other.
	refused(library.place_at(personal, &root).map(drop));
	refused(library.would_start_place((personal, None), &root).map(drop));
	refused(
		library
			.would_start_place((personal, None), &around)
			.map(drop),
	);
	// Only a person's word turns it: not what moves other values by itself.
	assert_eq!(
		library
			.migrate(personal, now() + 9_500, &mut rng)
			.expect("migrates"),
		[]
	);
	assert_eq!(library.earlier_trees(personal).expect("reads").len(), 1);
	assert_eq!(
		library.earlier_trees(personal).expect("reads")[0].folder,
		Some(root)
	);
}

/// The first text of each file of [`with_copy`].
const FILES: [(&str, &str); 3] = [
	("readme.md", "one\ntwo\n"),
	("pages/start.md", "Start\n"),
	("pages/about.md", "About\n"),
];

/// What completes the earlier index of a tree.
type Completes<'a> = &'a dyn Fn(&rusqlite::Connection, &OldTree);

/// A library with a tree of [`FILES`], whose folder on this device is there with its files,
/// and, with `index`, the earlier index of it, which `more` completes.
fn with_copy(
	name: &str,
	index: Option<Completes<'_>>,
	rng: &mut TestRng,
) -> (PathBuf, Library, OldTree, PathBuf) {
	let (directory, mut library) = library(name, rng);
	let personal = library.personal_space();
	let mut old = OldTree::new(&mut library, "Site", now() + 1_000, rng);
	old.commit(
		&mut library,
		"Start",
		&FILES.map(|(path, text)| (path, Did::Wrote(text))),
		rng,
	);
	let root = scratch(&format!("{name}, folder"));
	for (path, text) in FILES {
		write(&root, path, text);
	}
	let record = old.root(&mut library, &root, rng);
	if let Some(more) = index {
		let entries: Vec<OldEntry<'_>> = (FILES.iter())
			.map(|&(path, text)| {
				let entity = old.files[path];
				let heads = [&CONTENT, &TREE_PATH]
					.iter()
					.flat_map(|field| said(&library, entity, field))
					.flat_map(|(statements, _)| statements)
					.collect();
				OldEntry {
					path,
					entity,
					text,
					heads,
				}
			})
			.collect();
		drop(library);
		old_index(
			&directory,
			&PASSPHRASE,
			(personal, old.tree, record, &root),
			&entries,
			|connection| more(connection, &old),
		);
		library = Library::open(&directory, &PASSPHRASE).expect("opens");
	}
	(directory, library, old, root)
}

#[test]
fn a_trees_folder_on_this_device_is_a_place_with_the_edits_it_had() {
	let mut rng = TestRng::new("a place with edits");
	let nothing_more = |_: &rusqlite::Connection, _: &OldTree| {};
	let (directory, mut library, old, root) =
		with_copy("a place with edits", Some(&nothing_more), &mut rng);
	assert!(has_old_index(&directory));
	let personal = library.personal_space();
	write(&root, "readme.md", "one\nMINE\n");
	write(&root, "new.md", "New\n");
	fs::rename(root.join("pages/about.md"), root.join("about.md")).expect("moves");
	let turned = turn(&mut library, now() + 10_000, &mut rng);
	assert_eq!(turned[0].folder.as_ref(), Some(&root));
	assert!(!has_old_index(&directory));
	let found = library
		.place_at(personal, &root)
		.expect("reads")
		.expect("a place");
	assert_eq!((found.id, found.root.as_ref()), (old.tree, Some(&root)));
	let now_there = status(&library, old.tree);
	assert_eq!(now_there.behind, [""; 0]);
	assert_eq!(now_there.conflicts, []);
	let from = "pages/about.md".to_owned();
	let expected = [
		("about.md", Change::Moved { from }),
		("new.md", Change::New),
		("readme.md", Change::Edited),
	];
	assert_eq!(changes(&now_there.changes), expected);
	let commit = Commit::new(Some("Mine"));
	let committed = library
		.commit_place(personal, old.tree, &commit, now() + 20_000, &mut rng)
		.expect("commits");
	assert_eq!(changes(&committed.changes), expected);
	assert_eq!(status(&library, old.tree).changes, []);
	assert_eq!(
		paths(&library, old.tree),
		["about.md", "new.md", "pages/start.md", "readme.md"]
	);
	// The commit builds on those of the tree.
	let messages: Vec<_> = (log(&library, old.tree).into_iter())
		.map(|entry| entry.message.unwrap_or_default())
		.collect();
	assert_eq!(messages, ["Mine", "Start"]);
}

#[test]
fn folders_in_which_everything_was_deleted_do_not_come_back() {
	let mut rng = TestRng::new("emptied folders");
	let nothing_more = |_: &rusqlite::Connection, _: &OldTree| {};
	let (_, mut library, mut old, root) =
		with_copy("emptied folders", Some(&nothing_more), &mut rng);
	let personal = library.personal_space();
	let added = [
		("old/first.md", Did::Wrote("First\n")),
		("old/deep/second.md", Did::Wrote("Second\n")),
	];
	old.commit(&mut library, "Add", &added, &mut rng);
	let first = old.files["old/first.md"];
	let deleted = [
		("old/first.md", Did::Deleted),
		("old/deep/second.md", Did::Deleted),
	];
	old.commit(&mut library, "Delete", &deleted, &mut rng);
	let held = paths(&library, old.tree);
	let before = log(&library, old.tree);
	turn(&mut library, now() + 10_000, &mut rng);
	assert_eq!(paths(&library, old.tree), held);
	assert_eq!(log(&library, old.tree), before);
	let now_there = status(&library, old.tree);
	assert_eq!((now_there.changes, now_there.behind), (vec![], vec![]));
	library.update_place(personal, old.tree).expect("pulls");
	assert!(!root.join("old").exists());
	// A file that is written there again is the one it was.
	write(&root, "old/first.md", "First\n");
	let commit = Commit::new(Some("Again"));
	library
		.commit_place(personal, old.tree, &commit, now() + 20_000, &mut rng)
		.expect("commits");
	assert_eq!(status(&library, old.tree).changes, []);
	let there = library.folder_entries(personal, old.tree).expect("reads");
	let again = there.iter().find(|entry| entry.path == "old/first.md");
	assert_eq!(again.map(|entry| entry.entity), Some(first));
	assert!(!there.iter().any(|entry| entry.path.starts_with("old/deep")));
}

#[test]
fn an_empty_folder_that_a_person_made_beside_a_tree_stays() {
	let mut rng = TestRng::new("empty beside a tree");
	let (_, mut library) = library("empty beside a tree", &mut rng);
	let personal = library.personal_space();
	let mut old = OldTree::new(&mut library, "Site", now() + 1_000, &mut rng);
	let added = [
		("readme.md", Did::Wrote("one\n")),
		("photos/first.md", Did::Wrote("First\n")),
	];
	old.commit(&mut library, "Start", &added, &mut rng);
	let deleted = [("photos/first.md", Did::Deleted)];
	old.commit(&mut library, "Delete", &deleted, &mut rng);
	// A folder of the tree's name, with an empty one in it: both show as one with the tree.
	let mut made = |name: &str, home: Option<EntityId>| {
		let mut values = vec![(fields::NAME, Value::Name(Name::new(name)))];
		values.extend(home.map(|home| (PARENT_FOLDER, Value::Reference(home))));
		library
			.create_entity(personal, &[FOLDER], values, now() + 5_000, &mut rng)
			.expect("makes a folder")
	};
	let beside = made("Site", None);
	let photos = made("photos", Some(beside));
	turn(&mut library, now() + 10_000, &mut rng);
	let of_tree = folder_of_tree_path(personal, old.tree, "photos");
	let is_deleted = |entity| {
		let found = library.entity(personal, entity, this_day());
		found.expect("reads").expect("the folder").deleted
	};
	assert!(is_deleted(of_tree));
	assert!(!is_deleted(photos));
}

#[test]
fn a_trees_folder_is_a_place_also_where_its_index_was_lost() {
	let mut rng = TestRng::new("a place without an index");
	let (_, mut library, old, root) = with_copy("a place without an index", None, &mut rng);
	let personal = library.personal_space();
	write(&root, "readme.md", "one\nMINE\n");
	turn(&mut library, now() + 10_000, &mut rng);
	let trees = library.folders_with_commits(personal).expect("reads");
	assert_eq!(trees[0].root.as_ref(), Some(&root));
	// Nobody knows which version the copy was edited from, so nothing is written over it.
	assert_eq!(
		changes(&status(&library, old.tree).changes),
		[("readme.md", Change::Unknown)]
	);
}

#[test]
fn what_a_copy_had_in_conflict_stays_so() {
	let mut rng = TestRng::new("a place in conflict");
	let more = |connection: &rusqlite::Connection, old: &OldTree| {
		// Of the file's content, and of a path alone, which clashes no more.
		for (path, clashes) in [("readme.md", 0b0001 | 0b0100), ("pages/start.md", 0b0100)] {
			let tree = old.tree.as_bytes().as_slice();
			let nothing: &[u8] = &[];
			connection
				.execute(
					"INSERT INTO unsettled (tree, path, entity, clashes, settled, edited, in_tree,
					 secret, emptied, heads, before, others, sources, left_content, left_target,
					 left_executable)
					 VALUES (?1, ?2, ?3, ?4, 0, 1, 0, 0, 0, ?5, ?5, ?5, ?5, NULL, NULL, 0)",
					params![
						tree,
						path,
						old.files[path].as_bytes().as_slice(),
						clashes,
						nothing
					],
				)
				.expect("notes a conflict");
			for (stage, text) in [(1, "one\ntwo\n"), (2, "one\nOURS\n"), (3, "one\nTHEIRS\n")] {
				let content = nibkeep_base::Hash::of(text.as_bytes()).to_multihash();
				connection
					.execute(
						"INSERT INTO stages (tree, path, stage, at, content, target, executable,
						 text) VALUES (?1, ?2, ?3, ?2, ?4, NULL, 0, ?5)",
						params![tree, path, stage, content, text.as_bytes()],
					)
					.expect("notes a stage");
			}
		}
	};
	let (_, mut library, old, root) = with_copy("a place in conflict", Some(&more), &mut rng);
	let personal = library.personal_space();
	write(
		&root,
		"readme.md",
		"one\n<<<<<<< mine\nOURS\n=======\nTHEIRS\n>>>>>>> theirs\n",
	);
	turn(&mut library, now() + 10_000, &mut rng);
	let conflicts = status(&library, old.tree).conflicts;
	let paths: Vec<&str> = (conflicts.iter()).map(|one| one.path.as_str()).collect();
	assert_eq!(paths, ["readme.md"]);
	assert_eq!(conflicts[0].clashes, [nibkeep_node::PlaceClash::Content]);
	let commit = Commit::new(Some("Too soon"));
	let refused = library.commit_place(personal, old.tree, &commit, now() + 20_000, &mut rng);
	assert!(
		matches!(refused, Err(NodeError::PlaceUnsettled(_))),
		"{refused:?}"
	);
}

#[test]
fn a_secret_file_of_a_tree_stays_secret_and_one_that_was_made_there() {
	let mut rng = TestRng::new("secrets of a tree");
	let (_, mut library) = library("secrets of a tree", &mut rng);
	let personal = library.personal_space();
	let secrets =
		NewProtection::Passphrase("tr0ub4dor", PassphraseParams::new(64, 1, 1).expect("valid"));
	library
		.set_up_secrets(&secrets, now() + 500, &mut rng)
		.expect("sets up the secrets");
	let mut old = OldTree::new(&mut library, "Site", now() + 1_000, &mut rng);
	let did = [
		("deploy/live/server.key", Did::WroteSecret("s3ntinel")),
		("readme.md", Did::Wrote("Hello\n")),
	];
	old.commit(&mut library, "Start", &did, &mut rng);
	let did = [("deploy/live/server.key", Did::Moved("deploy/server.key"))];
	old.commit(&mut library, "Move", &did, &mut rng);
	turn(&mut library, now() + 10_000, &mut rng);
	let file = old.files["deploy/server.key"];
	let secret = library.folder_secrets(personal, old.tree).expect("reads");
	assert_eq!(secret.secret, ["deploy/server.key"]);
	// A clone writes it, as it was made in the tree, and asks nobody.
	let root = scratch("secrets of a tree, clone");
	fs::remove_dir(&root).expect("removes");
	let written = library
		.write_folder(
			personal,
			old.tree,
			&root,
			FolderPoint::Now,
			now() + 20_000,
			&mut rng,
		)
		.expect("writes");
	assert_eq!(written.skipped, []);
	let copy = fs::read_to_string(root.join("deploy/server.key")).expect("reads");
	assert_eq!(copy, "s3ntinel");
	assert_eq!(
		library
			.secret_file_in_folder(personal, file)
			.expect("reads"),
		Some(InFolder {
			folder: old.tree,
			path: Some("deploy/server.key".to_owned())
		})
	);
	// Every path that it had there stays one of a secret file.
	fs::create_dir(root.join("deploy/live")).expect("makes a folder");
	write(&root, "deploy/live/server.key", "another");
	let now_there = status(&library, old.tree);
	assert_eq!(now_there.secret, ["deploy/live/server.key"]);
}

#[test]
fn another_device_makes_its_place_once_the_tree_it_had_is_a_folder() {
	let mut rng = TestRng::new("two devices");
	let (_, mut laptop, mut old, on_laptop) = with_copy("two devices", None, &mut rng);
	let personal = laptop.personal_space();
	let desk_directory = scratch("two devices, desk");
	fs::remove_dir(&desk_directory).expect("removes");
	let code = PairingCode::generate(&mut rng);
	let (paired, joined) = pair_with(&mut laptop, &desk_directory, &code, &code, &mut rng);
	paired.expect("the laptop paired");
	let mut desk = joined.expect("the desk joined").library;
	let mut at = now() + 80_000;
	let mut sync = |laptop: &mut Library, desk: &mut Library| {
		at += 1_000;
		let (first, second) = sync_in_memory(laptop, desk, at, (1, 2));
		first.expect("the laptop synced");
		second.expect("the desk synced");
		at
	};
	let on_desk = scratch("two devices, on desk");
	for (path, text) in FILES {
		write(&on_desk, path, text);
	}
	old.root(&mut desk, &on_desk, &mut rng);
	let at = sync(&mut laptop, &mut desk);
	// Neither device takes the other's folder for its own.
	let folder_of = |library: &Library| {
		let trees = library.earlier_trees(personal).expect("reads");
		trees[0].folder.clone()
	};
	assert_eq!(folder_of(&laptop).as_ref(), Some(&on_laptop));
	assert_eq!(folder_of(&desk).as_ref(), Some(&on_desk));
	// The desk, before it hears of the folder, records a file in the tree, as an app that
	// was cut short did, and the laptop puts it where it belongs.
	turn(&mut laptop, at + 100, &mut rng);
	old.commit(
		&mut desk,
		"Late",
		&[("pages/late.md", Did::Wrote("Late\n"))],
		&mut rng,
	);
	write(&on_desk, "readme.md", "Desk\n");
	sync(&mut laptop, &mut desk);
	sync(&mut laptop, &mut desk);
	let held = [
		"pages/about.md",
		"pages/late.md",
		"pages/start.md",
		"readme.md",
	];
	for library in [&laptop, &desk] {
		assert_eq!(paths(library, old.tree), held);
		assert_eq!(library.earlier_trees(personal).expect("reads"), []);
		let late = old.files["pages/late.md"];
		assert_eq!(said(library, late, &TREE_PATH), []);
		let trees = library.folders_with_commits(personal).expect("reads");
		assert_eq!(trees.len(), 1);
	}
	let root = |library: &Library| {
		library.folders_with_commits(personal).expect("reads")[0]
			.root
			.clone()
	};
	assert_eq!(root(&laptop).as_ref(), Some(&on_laptop));
	assert_eq!(root(&desk).as_ref(), Some(&on_desk));
	let on_desk_now = status(&desk, old.tree);
	assert_eq!(
		changes(&on_desk_now.changes),
		[("readme.md", Change::Unknown)]
	);
	assert_eq!(on_desk_now.behind, ["pages/late.md"]);
}

#[test]
fn a_deleted_tree_is_a_deleted_folder() {
	let mut rng = TestRng::new("a deleted tree");
	let (_, mut library, old) = with_history("a deleted tree", &mut rng);
	let personal = library.personal_space();
	let delete = vec![Edit::Delete];
	library
		.edit_entity(
			personal,
			old.tree,
			delete,
			&today(),
			now() + 9_000,
			&mut rng,
		)
		.expect("deletes");
	let earlier = library.earlier_trees(personal).expect("reads");
	assert!(earlier[0].deleted);
	turn(&mut library, now() + 10_000, &mut rng);
	assert_eq!(library.folders_with_commits(personal).expect("reads"), []);
	assert!(
		library
			.deleted(personal)
			.expect("reads")
			.iter()
			.any(|gone| { gone.id == old.tree })
	);
}

#[test]
fn only_a_person_who_may_edit_the_space_turns_its_trees() {
	let mut rng = TestRng::new("who may turn trees");
	let mut ada = user_library("Ada", "laptop, trees", &mut rng);
	let mut ben = user_library("Ben", "phone, trees", &mut rng);
	let mut at = now() + 100_000;
	let shared = ada.create_space("Shared", at, &mut rng).expect("makes it");
	let name = |name: &str| (fields::NAME, Value::Name(Name::new(name)));
	let tree = ada
		.create_entity(shared, &[TREE], vec![name("Site")], at + 100, &mut rng)
		.expect("records a tree");
	let values = vec![
		name("start.md"),
		(IN_TREE, Value::Reference(tree)),
		(TREE_PATH, Value::Text("pages/start.md".to_owned())),
	];
	let start = ada
		.create_entity(shared, &[FILE], values, at + 200, &mut rng)
		.expect("records a file");
	invite_member(&mut ada, (shared, MemberRole::Viewer), &mut ben, at + 2_000);
	at = sync_rounds(&mut ada, &mut ben, at + 3_000, 1);
	let earlier = |library: &Library| library.earlier_trees(shared).expect("reads").len();
	assert_eq!((earlier(&ada), earlier(&ben)), (1, 1));

	// A viewer reads the tree as a folder, and turns nothing.
	let refused = ben.turn_trees_into_folders(shared, at + 100, &mut rng);
	assert!(
		matches!(refused, Err(NodeError::MayNotMigrate)),
		"{refused:?}"
	);
	// Nor does an AI agent, whose replica writes no notes.
	let directory = scratch("who may turn trees, agent");
	fs::remove_dir(&directory).expect("removes");
	let code = PairingCode::generate(&mut rng);
	let names = ("laptop", "Claude");
	let (paired, joined) = pair_ai_agent_named(&mut ada, &directory, names, &code, &mut rng);
	paired.expect("the laptop paired");
	let mut agent = joined.expect("the agent joined").library;
	let personal = agent.personal_space();
	let refused = agent.turn_trees_into_folders(personal, at + 200, &mut rng);
	assert!(
		matches!(refused, Err(NodeError::AiAgentMayNot(_))),
		"{refused:?}"
	);

	// Once an admin turned it, it is a folder on the viewer's device too.
	ada.turn_trees_into_folders(shared, at + 300, &mut rng)
		.expect("turns");
	sync_rounds(&mut ada, &mut ben, at + 1_000, 1);
	assert_eq!((earlier(&ada), earlier(&ben)), (0, 0));
	for library in [&ada, &ben] {
		let entries = library.folder_entries(shared, tree).expect("reads");
		let held: Vec<_> = (entries.iter())
			.map(|entry| (entry.path.as_str(), entry.entity))
			.collect();
		assert_eq!(held, [("pages/start.md", start)]);
	}
}
