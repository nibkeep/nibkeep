//! Trees as Git: what devices commit apart merges and is shown, with nothing to commit; edits
//! not committed are rebased on what arrived; and what clashes is kept in the index as three
//! stages, until the person settles it ([technical design: trees]).
//!
//! [technical design: trees]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#15-trees

use crate::common;

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::common::{library, now, sync_in_memory};
use nibkeep_base::EntityId;
use nibkeep_node::{
	Change, Commit, Committed, Library, NodeError, PairingCode, Resolution, StageHolds, TreeChange,
	TreeClash, TreePoint, TreeStages, TreeStatus, Unlocker, Updated, resolved_path,
};
use nibkeep_testkit::{TestRng, assert_empty};
use std::cell::RefCell;

const LAPTOP: usize = 0;
const DESK: usize = 1;
const THIRD: usize = 2;

fn folder(name: &str) -> PathBuf {
	let made = nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), name);
	resolved_path(&made).expect("resolves")
}

fn new_folder(name: &str) -> PathBuf {
	let made = folder(name);
	fs::remove_dir(&made).expect("removes");
	made
}

/// Devices with copies of one tree: the laptop, which started it, and those that joined the
/// library and cloned it.
struct Devices {
	name: String,
	libraries: Vec<Library>,
	directories: Vec<PathBuf>,
	roots: Vec<PathBuf>,
	tree: EntityId,
	at: u64,
	rng: TestRng,
}

impl Devices {
	fn new(name: &str, count: usize, files: &[(&str, &[u8])]) -> Self {
		let name = format!("tree conflicts, {name}");
		let mut rng = TestRng::new(&name);
		let (directory, mut laptop) = library(&format!("{name}, laptop"), &mut rng);
		let root = folder(&format!("{name}, on laptop"));
		for (path, content) in files {
			write_at(&root, path, content);
		}
		let personal = laptop.personal_space();
		let tree = laptop
			.start_tree(personal, &root, Some("Start"), now() + 1_000, &mut rng)
			.expect("starts")
			.tree;
		let mut devices = Self {
			name,
			libraries: vec![laptop],
			directories: vec![directory],
			roots: vec![root],
			tree,
			at: now() + 80_000,
			rng,
		};
		for number in 1..count {
			devices.join(["laptop", "desk", "third", "fourth"][number]);
		}
		devices
	}

	/// A device that joins the library and clones the tree.
	fn join(&mut self, device: &str) -> usize {
		let directory = new_folder(&format!("{}, {device}", self.name));
		let code = PairingCode::generate(&mut self.rng);
		let (paired, joined) = common::pair_named(
			&mut self.libraries[LAPTOP],
			&directory,
			device,
			(&code, &code),
			&mut self.rng,
		);
		paired.expect("the laptop paired");
		let mut library = joined.expect("the device joined").library;
		let root = new_folder(&format!("{}, on {device}", self.name));
		let at = self.tick();
		let personal = library.personal_space();
		library
			.write_tree(
				personal,
				self.tree,
				&root,
				TreePoint::Now,
				at,
				&mut self.rng,
			)
			.expect("clones");
		self.libraries.push(library);
		self.directories.push(directory);
		self.roots.push(root);
		self.libraries.len() - 1
	}

	fn tick(&mut self) -> u64 {
		self.at += 1_000;
		self.at
	}

	fn write(&self, device: usize, path: &str, content: &[u8]) {
		write_at(&self.roots[device], path, content);
	}

	fn read(&self, device: usize, path: &str) -> String {
		fs::read_to_string(self.roots[device].join(path)).expect("reads")
	}

	fn holds(&self, device: usize, path: &str) -> bool {
		self.roots[device].join(path).exists()
	}

	fn delete(&self, device: usize, path: &str) {
		fs::remove_file(self.roots[device].join(path)).expect("deletes");
	}

	fn rename(&self, device: usize, from: &str, to: &str) {
		let to = self.roots[device].join(to);
		fs::create_dir_all(to.parent().expect("a folder")).expect("makes folders");
		fs::rename(self.roots[device].join(from), to).expect("moves");
	}

	/// The names of the files in a device's folder.
	fn files(&self, device: usize) -> Vec<String> {
		let mut names: Vec<String> = fs::read_dir(&self.roots[device])
			.expect("lists")
			.map(|entry| {
				entry
					.expect("an entry")
					.file_name()
					.to_string_lossy()
					.into_owned()
			})
			.collect();
		names.sort();
		names
	}

	fn try_commit(&mut self, device: usize, commit: &Commit<'_>) -> Result<Committed, NodeError> {
		let at = self.tick();
		let library = &mut self.libraries[device];
		let personal = library.personal_space();
		library.commit_tree(personal, self.tree, commit, at, &mut self.rng)
	}

	fn commit(&mut self, device: usize) -> Committed {
		self.try_commit(device, &Commit::new(None))
			.expect("commits")
	}

	/// Writes a file and commits it.
	fn edit(&mut self, device: usize, path: &str, content: &[u8]) {
		self.write(device, path, content);
		self.commit(device);
	}

	fn sync(&mut self, one: usize, other: usize) {
		let at = self.tick();
		let (first, last) = (one.min(other), one.max(other));
		let (head, tail) = self.libraries.split_at_mut(last);
		let (a, b) = sync_in_memory(&mut head[first], &mut tail[0], at, (first + 1, last + 1));
		a.expect("the first synced");
		b.expect("the second synced");
	}

	/// Syncs every device with every other, until each has what all have.
	fn sync_all(&mut self) {
		for _ in 0..2 {
			for one in 0..self.libraries.len() {
				for other in one + 1..self.libraries.len() {
					self.sync(one, other);
				}
			}
		}
	}

	fn update(&self, device: usize) -> Updated {
		let library = &self.libraries[device];
		library
			.update_tree(library.personal_space(), self.tree, false)
			.expect("updates")
	}

	fn status(&self, device: usize) -> TreeStatus {
		let library = &self.libraries[device];
		library
			.tree_status(library.personal_space(), self.tree)
			.expect("status")
	}

	/// Asserts that a device's copy has nothing to commit, to pull or to settle.
	fn assert_clean(&self, device: usize) {
		let status = self.status(device);
		assert_empty!(status.changes);
		assert_empty!(status.behind);
		assert_empty!(status.conflicts);
	}

	/// The paths of a device's conflicts, each with what clashes, and whether it is settled.
	/// The conflicts of the library as a whole, as a device lists them: each tree's file's
	/// name, with the field that clashes.
	fn listed(&self, device: usize) -> Vec<(String, String)> {
		let library = &self.libraries[device];
		let personal = library.personal_space();
		library
			.conflicts(personal, common::this_day())
			.expect("lists")
			.into_iter()
			.map(|conflict| {
				assert!(conflict.clash);
				let name = library
					.name(personal, conflict.entity)
					.expect("reads")
					.unwrap_or_default();
				(name, conflict.field.to_string())
			})
			.collect()
	}

	fn conflicts(&self, device: usize) -> Vec<(String, Vec<TreeClash>, bool)> {
		self.status(device)
			.conflicts
			.into_iter()
			.map(|conflict| (conflict.path, conflict.clashes, conflict.settled))
			.collect()
	}

	fn resolve(
		&self,
		device: usize,
		path: &str,
		how: Resolution<'_>,
	) -> Result<Vec<String>, NodeError> {
		let library = &self.libraries[device];
		library
			.resolve_in_tree(library.personal_space(), self.tree, path, how)
			.map(|resolved| resolved.settled)
	}

	fn stages(&self, device: usize, path: &str) -> TreeStages {
		let library = &self.libraries[device];
		library
			.tree_stages(library.personal_space(), self.tree, path)
			.expect("reads")
			.expect("a conflict")
	}

	/// The paths of the tree, as a device has it.
	fn tree_paths(&self, device: usize) -> Vec<String> {
		let library = &self.libraries[device];
		library
			.tree_entries(library.personal_space(), self.tree)
			.expect("lists")
			.into_iter()
			.map(|entry| entry.path)
			.collect()
	}
}

/// Writes a file and makes it look written an hour ago.
fn write_at(root: &Path, path: &str, content: &[u8]) {
	let path = root.join(path);
	fs::create_dir_all(path.parent().expect("a folder")).expect("makes folders");
	fs::write(&path, content).expect("writes");
	fs::File::options()
		.write(true)
		.open(&path)
		.and_then(|file| file.set_modified(SystemTime::now() - Duration::from_secs(3_600)))
		.expect("ages");
}

fn one(path: &str, clash: TreeClash, settled: bool) -> Vec<(String, Vec<TreeClash>, bool)> {
	vec![(path.to_owned(), vec![clash], settled)]
}

fn change(path: &str, change: Change) -> TreeChange {
	TreeChange {
		path: path.to_owned(),
		change,
	}
}

fn text(stage: Option<&nibkeep_node::TreeStage>) -> Option<String> {
	stage.map(|stage| match &stage.holds {
		StageHolds::Text(text) => String::from_utf8_lossy(text).into_owned(),
		other => format!("{other:?}"),
	})
}

const THREE: &[u8] = b"one\n\ntwo\n\nthree\n";

/// Two devices that each committed an edit of one line of `notes.md`, apart, and synced.
fn edited_apart(name: &str, count: usize, laptop: &[u8], desk: &[u8]) -> Devices {
	let mut devices = Devices::new(
		name,
		count,
		&[("notes.md", THREE), ("other.md", b"other\n")],
	);
	devices.edit(LAPTOP, "notes.md", laptop);
	devices.edit(DESK, "notes.md", desk);
	devices.sync_all();
	devices
}

const MARKED: &str = "one\n\n<<<<<<< ours\ntwo, the laptop's\n||||||| original\ntwo\n=======\ntwo, the desk's\n>>>>>>> theirs\n\nthree\n";

/// The laptop's and the desk's edits of one line, which clash.
fn clashing(name: &str, count: usize) -> Devices {
	edited_apart(
		name,
		count,
		b"one\n\ntwo, the laptop's\n\nthree\n",
		b"one\n\ntwo, the desk's\n\nthree\n",
	)
}

#[test]
fn branches_that_merge_are_shown_merged_with_nothing_to_commit() {
	let mut devices = edited_apart(
		"branches merge",
		3,
		b"one, the laptop's\n\ntwo\n\nthree\n",
		b"one\n\ntwo\n\nthree, the desk's\n",
	);
	let merged = "one, the laptop's\n\ntwo\n\nthree, the desk's\n";
	for device in [LAPTOP, DESK, THIRD] {
		assert_eq!(devices.status(device).behind, ["notes.md"]);
		let updated = devices.update(device);
		assert_eq!(updated.merged, ["notes.md"]);
		assert_empty!(updated.conflicts);
		assert_eq!(devices.read(device, "notes.md"), merged);
		devices.assert_clean(device);
		assert_eq!(devices.commit(device).revision, None);
		// A second update merges nothing again.
		assert_eq!(devices.update(device), Updated::default());
	}
	// A clone writes the merge, and a restore too.
	let fourth = devices.join("fourth");
	assert_eq!(devices.read(fourth, "notes.md"), merged);
	devices.assert_clean(fourth);
	devices.write(DESK, "notes.md", b"spoiled\n");
	let desk = &devices.libraries[DESK];
	let personal = desk.personal_space();
	desk.restore_in_tree(personal, devices.tree, "notes.md", TreePoint::Now)
		.expect("restores");
	assert_eq!(devices.read(DESK, "notes.md"), merged);
	// Blame names the branch that each line came from.
	let blamed = desk
		.tree_blame(personal, devices.tree, "notes.md")
		.expect("blames");
	let lines: Vec<&str> = blamed.iter().map(|line| line.text.trim_end()).collect();
	assert_eq!(
		lines,
		["one, the laptop's", "", "two", "", "three, the desk's"]
	);
	assert_ne!(blamed[0].revision, blamed[4].revision);
	assert_ne!(blamed[0].revision, blamed[2].revision);
	// The next commit of the file records the merge, and the branches end.
	devices.delete(DESK, "notes.md.orig");
	devices.edit(
		DESK,
		"notes.md",
		b"one, the laptop's\n\ntwo, later\n\nthree, the desk's\n",
	);
	devices.sync_all();
	let updated = devices.update(THIRD);
	assert_eq!(updated.written, ["notes.md"]);
	assert_empty!(updated.merged);
	assert_eq!(
		devices.read(THIRD, "notes.md"),
		"one, the laptop's\n\ntwo, later\n\nthree, the desk's\n"
	);
	devices.assert_clean(THIRD);
}

#[test]
fn a_diff_of_an_edited_copy_of_a_merge_shows_the_edit_alone() {
	let devices = edited_apart(
		"diff of a merge",
		2,
		b"one, the laptop's\n\ntwo\n\nthree\n",
		b"one\n\ntwo\n\nthree, the desk's\n",
	);
	devices.update(DESK);
	devices.write(
		DESK,
		"notes.md",
		b"one, the laptop's\n\ntwo, mine\n\nthree, the desk's\n",
	);
	let desk = &devices.libraries[DESK];
	let diffs = desk
		.tree_diff(desk.personal_space(), devices.tree, None)
		.expect("diffs");
	assert_eq!(diffs.len(), 1);
	let patch = diffs[0].patch.as_deref().expect("a patch");
	let changed: Vec<&str> = patch
		.lines()
		.filter(|line| line.starts_with(['+', '-']) && !line.starts_with("+++ "))
		.filter(|line| !line.starts_with("--- "))
		.collect();
	assert_eq!(changed, ["-two", "+two, mine"]);
}

#[test]
fn an_index_that_was_lost_finds_a_copy_of_a_merge_unchanged() {
	let devices = edited_apart(
		"lost index of a merge",
		2,
		b"one, the laptop's\n\ntwo\n\nthree\n",
		b"one\n\ntwo\n\nthree, the desk's\n",
	);
	devices.update(DESK);
	fs::remove_file(devices.libraries[DESK].directory().join("trees.sqlite")).expect("loses it");
	devices.assert_clean(DESK);
}

#[test]
fn edits_not_committed_go_on_top_of_what_arrived_and_stay_uncommitted() {
	let mut devices = Devices::new("rebased", 2, &[("notes.md", THREE)]);
	devices.edit(LAPTOP, "notes.md", b"one, the laptop's\n\ntwo\n\nthree\n");
	devices.sync_all();
	devices.write(DESK, "notes.md", b"one\n\ntwo\n\nthree, mine\n");
	let updated = devices.update(DESK);
	assert_eq!(updated.merged, ["notes.md"]);
	assert_eq!(
		devices.read(DESK, "notes.md"),
		"one, the laptop's\n\ntwo\n\nthree, mine\n"
	);
	let status = devices.status(DESK);
	assert_eq!(status.changes, [change("notes.md", Change::Edited)]);
	assert_empty!(status.behind);
	assert_empty!(status.conflicts);
	devices.commit(DESK);
	devices.sync_all();
	assert_eq!(devices.update(LAPTOP).written, ["notes.md"]);
	devices.assert_clean(LAPTOP);
}

#[test]
fn edits_not_committed_go_on_top_of_branches_that_merge() {
	let devices = edited_apart(
		"rebased on branches",
		3,
		b"one, the laptop's\n\ntwo\n\nthree\n",
		b"one\n\ntwo\n\nthree, the desk's\n",
	);
	devices.write(THIRD, "notes.md", b"one\n\ntwo, mine\n\nthree\n");
	devices.update(THIRD);
	assert_eq!(
		devices.read(THIRD, "notes.md"),
		"one, the laptop's\n\ntwo, mine\n\nthree, the desk's\n"
	);
	assert_eq!(
		devices.status(THIRD).changes,
		[change("notes.md", Change::Edited)]
	);
}

#[test]
fn text_that_clashes_gets_markers_and_three_stages_until_it_is_settled() {
	let mut devices = clashing("text clashes", 3);
	let updated = devices.update(LAPTOP);
	assert_eq!(updated.conflicts, ["notes.md"]);
	assert_eq!(devices.read(LAPTOP, "notes.md"), MARKED);
	assert_eq!(devices.files(LAPTOP), ["notes.md", "other.md"]);
	assert_eq!(
		devices.conflicts(LAPTOP),
		one("notes.md", TreeClash::Content, false)
	);
	assert_empty!(devices.status(LAPTOP).changes);
	let stages = devices.stages(LAPTOP, "notes.md");
	assert_eq!(
		text(stages.base.as_ref()).as_deref(),
		Some("one\n\ntwo\n\nthree\n")
	);
	assert_eq!(
		text(stages.ours.as_ref()).as_deref(),
		Some("one\n\ntwo, the laptop's\n\nthree\n")
	);
	assert_eq!(
		text(stages.theirs.as_ref()).as_deref(),
		Some("one\n\ntwo, the desk's\n\nthree\n")
	);
	// On the desk, its own version is ours.
	devices.update(DESK);
	assert_eq!(
		text(devices.stages(DESK, "notes.md").ours.as_ref()).as_deref(),
		Some("one\n\ntwo, the desk's\n\nthree\n")
	);
	// A commit that records the path is refused, forced too; one of other paths is not.
	for commit in [Commit::new(None), Commit::new(None).with_force()] {
		let refused = devices.try_commit(LAPTOP, &commit);
		assert!(
			matches!(&refused, Err(NodeError::TreeUnsettled(paths)) if paths == &["notes.md"]),
			"{refused:?}"
		);
	}
	devices.write(LAPTOP, "other.md", b"other, edited\n");
	devices
		.try_commit(
			LAPTOP,
			&Commit::new(None).with_paths(vec!["other.md".to_owned()]),
		)
		.expect("commits the other path");
	// Markers are never settled unforced.
	let refused = devices.resolve(LAPTOP, "notes.md", Resolution::Copy { force: false });
	assert!(
		matches!(&refused, Err(NodeError::MarkersLeft(path)) if path == "notes.md"),
		"{refused:?}"
	);
	devices.write(LAPTOP, "notes.md", b"one\n\ntwo, both\n\nthree\n");
	let settled = devices.resolve(LAPTOP, "notes.md", Resolution::Copy { force: false });
	assert_eq!(settled.expect("settles"), ["notes.md"]);
	assert_eq!(
		devices.conflicts(LAPTOP),
		one("notes.md", TreeClash::Content, true)
	);
	assert_eq!(
		devices.status(LAPTOP).changes,
		[change("notes.md", Change::Edited)]
	);
	devices.commit(LAPTOP);
	devices.assert_clean(LAPTOP);
	// The desk, which had not begun to settle it, takes the settlement; so does the third.
	devices.sync_all();
	for device in [DESK, THIRD] {
		let updated = devices.update(device);
		assert_empty!(updated.conflicts);
		assert_eq!(
			devices.read(device, "notes.md"),
			"one\n\ntwo, both\n\nthree\n"
		);
		devices.assert_clean(device);
	}
}

#[test]
fn a_side_chosen_is_a_change_to_commit_even_with_the_same_content() {
	let mut devices = clashing("a side chosen", 2);
	devices.update(LAPTOP);
	devices
		.resolve(LAPTOP, "notes.md", Resolution::Mine)
		.expect("settles");
	assert_eq!(
		devices.read(LAPTOP, "notes.md"),
		"one\n\ntwo, the laptop's\n\nthree\n"
	);
	assert_eq!(
		devices.status(LAPTOP).changes,
		[change("notes.md", Change::Edited)]
	);
	assert!(devices.commit(LAPTOP).revision.is_some());
	devices.assert_clean(LAPTOP);
	devices.sync_all();
	devices.update(DESK);
	assert_eq!(
		devices.read(DESK, "notes.md"),
		"one\n\ntwo, the laptop's\n\nthree\n"
	);
	devices.assert_clean(DESK);
}

#[test]
fn a_clash_of_edits_not_committed_is_settled_without_a_commit() {
	let mut devices = Devices::new("edits not committed clash", 2, &[("notes.md", THREE)]);
	devices.edit(LAPTOP, "notes.md", b"one\n\ntwo, the laptop's\n\nthree\n");
	devices.sync_all();
	devices.write(DESK, "notes.md", b"one\n\ntwo, mine\n\nthree, mine\n");
	assert_eq!(devices.update(DESK).conflicts, ["notes.md"]);
	assert_eq!(
		text(devices.stages(DESK, "notes.md").ours.as_ref()).as_deref(),
		Some("one\n\ntwo, mine\n\nthree, mine\n")
	);
	// Theirs keeps what merged: my edit of another line.
	devices
		.resolve(DESK, "notes.md", Resolution::Theirs)
		.expect("settles");
	assert_eq!(
		devices.read(DESK, "notes.md"),
		"one\n\ntwo, the laptop's\n\nthree, mine\n"
	);
	let status = devices.status(DESK);
	assert_empty!(status.conflicts);
	assert_eq!(status.changes, [change("notes.md", Change::Edited)]);
	// With nothing of mine left, there is nothing to commit.
	devices.write(DESK, "notes.md", b"one\n\ntwo, the laptop's\n\nthree\n");
	devices.assert_clean(DESK);
}

#[test]
fn what_is_no_text_keeps_this_copy_s_version_until_the_person_chooses() {
	let name = "no text";
	let mut devices = Devices::new(name, 2, &[("photo.bin", b"\0first")]);
	devices.edit(LAPTOP, "photo.bin", b"\0the laptop's");
	devices.edit(DESK, "photo.bin", b"\0the desk's");
	devices.sync_all();
	for device in [LAPTOP, DESK] {
		assert_eq!(devices.update(device).conflicts, ["photo.bin"]);
		assert_eq!(devices.files(device), ["photo.bin"]);
	}
	assert_eq!(devices.read(LAPTOP, "photo.bin"), "\0the laptop's");
	assert_eq!(devices.read(DESK, "photo.bin"), "\0the desk's");
	// Mine at the path, and theirs under another name, as a new file.
	devices
		.resolve(DESK, "photo.bin", Resolution::TheirsAs("laptop.bin"))
		.expect("settles");
	assert_eq!(devices.read(DESK, "photo.bin"), "\0the desk's");
	assert_eq!(devices.read(DESK, "laptop.bin"), "\0the laptop's");
	assert_eq!(
		devices.status(DESK).changes,
		[
			change("laptop.bin", Change::New),
			change("photo.bin", Change::Edited)
		]
	);
	devices.commit(DESK);
	devices.sync_all();
	devices.update(LAPTOP);
	assert_eq!(devices.read(LAPTOP, "photo.bin"), "\0the desk's");
	assert_eq!(devices.read(LAPTOP, "laptop.bin"), "\0the laptop's");
	devices.assert_clean(LAPTOP);
}

#[test]
fn theirs_of_what_is_no_text_is_written_over_mine() {
	let mut devices = Devices::new("theirs of no text", 2, &[("photo.bin", b"\0first")]);
	devices.edit(LAPTOP, "photo.bin", b"\0the laptop's");
	devices.edit(DESK, "photo.bin", b"\0the desk's");
	devices.sync_all();
	devices.update(DESK);
	devices
		.resolve(DESK, "photo.bin", Resolution::Theirs)
		.expect("settles");
	assert_eq!(devices.read(DESK, "photo.bin"), "\0the laptop's");
	devices.commit(DESK);
	devices.sync_all();
	devices.update(LAPTOP);
	devices.assert_clean(LAPTOP);
	devices.assert_clean(DESK);
}

#[test]
fn a_commit_of_a_path_that_is_behind_is_refused_forced_too() {
	let mut devices = Devices::new(
		"behind",
		2,
		&[("notes.md", THREE), ("other.md", b"other\n")],
	);
	devices.edit(LAPTOP, "notes.md", b"one, the laptop's\n\ntwo\n\nthree\n");
	devices.sync_all();
	devices.write(DESK, "notes.md", b"one\n\ntwo\n\nthree, mine\n");
	devices.write(DESK, "other.md", b"other, mine\n");
	for commit in [Commit::new(None), Commit::new(None).with_force()] {
		let refused = devices.try_commit(DESK, &commit);
		assert!(
			matches!(&refused, Err(NodeError::TreeStale(paths)) if paths == &["notes.md"]),
			"{refused:?}"
		);
	}
	// A path that is not behind is committed.
	devices
		.try_commit(
			DESK,
			&Commit::new(None).with_paths(vec!["other.md".to_owned()]),
		)
		.expect("commits");
	devices.update(DESK);
	devices.commit(DESK);
	devices.assert_clean(DESK);
}

#[test]
fn a_commit_names_the_versions_its_copy_builds_on() {
	let mut devices = Devices::new(
		"names what it builds on",
		2,
		&[("a.txt", b"a\n"), ("notes.md", THREE)],
	);
	// The laptop's commit is cut short after its part about a.txt or notes.md: no pull of
	// the desk's brings it, so it blocks no commit there.
	devices.write(LAPTOP, "a.txt", b"a, edited\n");
	devices.write(LAPTOP, "notes.md", b"one, the laptop's\n\ntwo\n\nthree\n");
	devices.write(LAPTOP, "z.txt", b"z\n");
	devices
		.try_commit(LAPTOP, &Commit::new(None).cut_after(3))
		.expect("commits in part");
	devices.sync_all();
	devices.write(DESK, "notes.md", b"one\n\ntwo\n\nthree, the desk's\n");
	devices.commit(DESK);
	// Once the rest arrives, both count: the desk's commit replaced only what it built on.
	devices.commit(LAPTOP);
	devices.sync_all();
	for device in [LAPTOP, DESK] {
		devices.update(device);
		assert_eq!(
			devices.read(device, "notes.md"),
			"one, the laptop's\n\ntwo\n\nthree, the desk's\n"
		);
		devices.assert_clean(device);
	}
}

#[test]
fn a_move_on_one_device_and_an_edit_on_another_both_count() {
	let mut devices = Devices::new("move and edit", 3, &[("notes.md", THREE)]);
	devices.rename(LAPTOP, "notes.md", "docs/notes.md");
	devices.commit(LAPTOP);
	devices.edit(DESK, "notes.md", b"one\n\ntwo\n\nthree, the desk's\n");
	devices.sync_all();
	for device in [LAPTOP, DESK, THIRD] {
		let updated = devices.update(device);
		assert_empty!(updated.conflicts);
		assert!(!devices.holds(device, "notes.md"));
		assert_eq!(
			devices.read(device, "docs/notes.md"),
			"one\n\ntwo\n\nthree, the desk's\n"
		);
		devices.assert_clean(device);
	}
}

#[test]
fn a_move_not_committed_and_an_edit_from_elsewhere_both_count() {
	let mut devices = Devices::new("move not committed", 2, &[("notes.md", THREE), ("b", b"b")]);
	devices.edit(LAPTOP, "notes.md", b"one, the laptop's\n\ntwo\n\nthree\n");
	devices.sync_all();
	devices.rename(DESK, "notes.md", "moved.md");
	let updated = devices.update(DESK);
	assert_empty!(updated.conflicts);
	assert!(!devices.holds(DESK, "notes.md"));
	assert_eq!(
		devices.read(DESK, "moved.md"),
		"one, the laptop's\n\ntwo\n\nthree\n"
	);
	let from = "notes.md".to_owned();
	assert_eq!(
		devices.status(DESK).changes,
		[change("moved.md", Change::Moved { from })]
	);
	devices.commit(DESK);
	devices.sync_all();
	assert_eq!(
		devices.update(LAPTOP).moved,
		[("notes.md".to_owned(), "moved.md".to_owned())]
	);
	devices.assert_clean(LAPTOP);
}

#[test]
fn two_moves_of_one_file_to_different_paths_clash() {
	let mut devices = Devices::new("two moves", 2, &[("notes.md", THREE)]);
	devices.rename(LAPTOP, "notes.md", "laptop.md");
	devices.commit(LAPTOP);
	devices.rename(DESK, "notes.md", "desk.md");
	devices.commit(DESK);
	devices.sync_all();
	for (device, path) in [(LAPTOP, "laptop.md"), (DESK, "desk.md")] {
		assert_eq!(devices.update(device).conflicts, [path]);
		assert_eq!(devices.files(device), [path]);
		assert_eq!(devices.conflicts(device), one(path, TreeClash::Path, false));
		let listed = devices.listed(device);
		assert_eq!(listed.len(), 1);
		assert_eq!(listed[0].1, "std.tree-path");
	}
	let stages = devices.stages(DESK, "desk.md");
	let path = |stage: Option<nibkeep_node::TreeStage>| stage.expect("a stage").path;
	assert_eq!(path(stages.base), "notes.md");
	assert_eq!(path(stages.ours), "desk.md");
	assert_eq!(path(stages.theirs), "laptop.md");
	devices.write(DESK, "desk.md", b"edited\n");
	let refused = devices.try_commit(DESK, &Commit::new(None));
	assert!(
		matches!(refused, Err(NodeError::TreeUnsettled(_))),
		"{refused:?}"
	);
	assert_eq!(
		devices
			.resolve(DESK, "desk.md", Resolution::Theirs)
			.expect("settles"),
		["laptop.md"]
	);
	assert_eq!(devices.files(DESK), ["laptop.md"]);
	assert_eq!(devices.read(DESK, "laptop.md"), "edited\n");
	devices.commit(DESK);
	devices.assert_clean(DESK);
	devices.sync_all();
	devices.update(LAPTOP);
	assert_eq!(devices.files(LAPTOP), ["laptop.md"]);
	assert_eq!(devices.read(LAPTOP, "laptop.md"), "edited\n");
	devices.assert_clean(LAPTOP);
}

#[test]
fn two_moves_of_one_file_to_one_path_do_not_clash() {
	let mut devices = Devices::new("two moves alike", 2, &[("notes.md", THREE)]);
	for device in [LAPTOP, DESK] {
		devices.rename(device, "notes.md", "moved.md");
		devices.commit(device);
	}
	devices.sync_all();
	for device in [LAPTOP, DESK] {
		assert_empty!(devices.update(device).conflicts);
		devices.assert_clean(device);
	}
}

#[test]
fn an_edit_and_a_deletion_clash_and_each_copy_keeps_its_version() {
	let mut devices = Devices::new("edit and deletion", 3, &[("notes.md", THREE), ("b", b"b")]);
	devices.edit(LAPTOP, "notes.md", b"one, the laptop's\n\ntwo\n\nthree\n");
	devices.delete(DESK, "notes.md");
	devices.commit(DESK);
	devices.sync_all();
	for device in [LAPTOP, DESK, THIRD] {
		assert_eq!(devices.update(device).conflicts, ["notes.md"]);
		assert_eq!(
			devices.conflicts(device),
			one("notes.md", TreeClash::Deletion, false)
		);
		assert_eq!(
			devices.listed(device),
			[("notes.md".to_owned(), "std.content".to_owned())]
		);
		// The copy that deleted it keeps it deleted; the third moves on to the edit.
		assert_eq!(devices.holds(device, "notes.md"), device != DESK);
		assert_empty!(devices.status(device).behind);
	}
	assert_eq!(
		devices.read(THIRD, "notes.md"),
		"one, the laptop's\n\ntwo\n\nthree\n"
	);
	assert!(devices.stages(DESK, "notes.md").ours.is_none());
	assert!(devices.stages(LAPTOP, "notes.md").theirs.is_none());
	// The desk takes the edit after all.
	devices
		.resolve(DESK, "notes.md", Resolution::Theirs)
		.expect("settles");
	assert_eq!(
		devices.read(DESK, "notes.md"),
		"one, the laptop's\n\ntwo\n\nthree\n"
	);
	assert!(devices.commit(DESK).revision.is_some());
	devices.sync_all();
	for device in [LAPTOP, DESK, THIRD] {
		assert_empty!(devices.update(device).conflicts);
		assert!(devices.holds(device, "notes.md"));
		devices.assert_clean(device);
		assert_empty!(devices.listed(device));
	}
}

#[test]
fn a_deletion_chosen_over_an_edit_goes_everywhere() {
	let mut devices = Devices::new("deletion chosen", 2, &[("notes.md", THREE), ("b", b"b")]);
	devices.edit(LAPTOP, "notes.md", b"one, the laptop's\n\ntwo\n\nthree\n");
	devices.delete(DESK, "notes.md");
	devices.commit(DESK);
	devices.sync_all();
	devices.update(DESK);
	devices
		.resolve(DESK, "notes.md", Resolution::Mine)
		.expect("settles");
	assert_eq!(
		devices.status(DESK).changes,
		[change("notes.md", Change::Deleted)]
	);
	assert!(devices.commit(DESK).revision.is_some());
	devices.assert_clean(DESK);
	devices.update(LAPTOP);
	devices.sync_all();
	devices.update(LAPTOP);
	assert!(!devices.holds(LAPTOP, "notes.md"));
	devices.assert_clean(LAPTOP);
	assert_eq!(devices.tree_paths(LAPTOP), ["b"]);
	// Deleted again on purpose, it is in conflict with nothing.
	for device in [LAPTOP, DESK] {
		assert_empty!(devices.listed(device));
	}
}

#[test]
fn a_deletion_not_committed_clashes_with_an_edit_from_elsewhere() {
	let mut devices = Devices::new(
		"deletion not committed",
		2,
		&[("notes.md", THREE), ("b", b"b")],
	);
	devices.edit(LAPTOP, "notes.md", b"one, the laptop's\n\ntwo\n\nthree\n");
	devices.sync_all();
	devices.delete(DESK, "notes.md");
	assert_eq!(devices.update(DESK).conflicts, ["notes.md"]);
	assert!(!devices.holds(DESK, "notes.md"));
	assert_eq!(
		devices.conflicts(DESK),
		one("notes.md", TreeClash::Deletion, false)
	);
	devices
		.resolve(DESK, "notes.md", Resolution::Copy { force: false })
		.expect("settles");
	let status = devices.status(DESK);
	assert_empty!(status.conflicts);
	assert_eq!(status.changes, [change("notes.md", Change::Deleted)]);
	devices.commit(DESK);
	devices.sync_all();
	devices.update(LAPTOP);
	assert!(!devices.holds(LAPTOP, "notes.md"));
}

#[test]
fn a_deletion_whose_file_changed_while_it_was_saved_waits_for_a_pull() {
	let mut devices = Devices::new(
		"deletion while a sync arrives",
		2,
		&[("notes.md", THREE), ("b", b"b")],
	);
	devices.edit(
		DESK,
		"notes.md",
		b"one, the desk's

two

three
",
	);
	devices.delete(LAPTOP, "notes.md");
	// While the laptop commits, its nibsync takes in the desk's edit, through a handle of
	// its own on the laptop's replica.
	let syncing = RefCell::new(
		Library::open(
			&devices.directories[LAPTOP],
			&Unlocker::Passphrase("correct horse"),
		)
		.expect("opens the laptop's replica again"),
	);
	let desk = RefCell::new(devices.libraries.remove(DESK));
	let at = devices.tick();
	let meanwhile = || {
		let (a, b) = sync_in_memory(
			&mut syncing.borrow_mut(),
			&mut desk.borrow_mut(),
			at,
			(1, 2),
		);
		a.expect("the laptop synced");
		b.expect("the desk synced");
	};
	let committed = devices
		.try_commit(LAPTOP, &Commit::new(None).meanwhile(&meanwhile))
		.expect("commits");
	drop(syncing);
	devices.libraries.insert(DESK, desk.into_inner());
	assert_eq!(committed.behind, ["notes.md"]);
	assert_empty!(committed.changes);
	assert!(!devices.holds(LAPTOP, "notes.md"));
	// The deletion waits for the edit, which a pull brings to clash with it.
	let status = devices.status(LAPTOP);
	assert_empty!(status.cut_short);
	assert_eq!(status.changes, [change("notes.md", Change::Deleted)]);
	let refused = devices.try_commit(LAPTOP, &Commit::new(None));
	assert!(
		matches!(refused, Err(NodeError::TreeStale(_))),
		"{refused:?}"
	);
	assert_eq!(devices.update(LAPTOP).conflicts, ["notes.md"]);
	assert_eq!(
		devices.conflicts(LAPTOP),
		one("notes.md", TreeClash::Deletion, false)
	);
	// The desk still holds its edit, and the commit, which counts every part, is whole there.
	devices.sync_all();
	devices.update(DESK);
	assert_eq!(
		devices.read(DESK, "notes.md"),
		"one, the desk's

two

three
"
	);
	assert_empty!(devices.status(DESK).cut_short);
}

#[test]
fn a_deletion_of_two_files_at_one_path_waits_whole_when_a_sync_changed_one() {
	let mut devices = Devices::new(
		"deletion of a double while a sync arrives",
		3,
		&[("b", b"b")],
	);
	// The laptop and the desk add the same file apart, which the laptop shows as one; the
	// third device holds only the laptop's.
	devices.edit(LAPTOP, "plan.md", b"the plan\n");
	devices.sync(LAPTOP, THIRD);
	devices.update(THIRD);
	devices.edit(DESK, "plan.md", b"the plan\n");
	devices.sync(LAPTOP, DESK);
	assert_empty!(devices.update(LAPTOP).conflicts);
	devices.edit(THIRD, "plan.md", b"the plan, edited\n");
	devices.delete(LAPTOP, "plan.md");
	// While the laptop commits, its nibsync takes in the third device's edit of one of the
	// two files.
	let syncing = RefCell::new(
		Library::open(
			&devices.directories[LAPTOP],
			&Unlocker::Passphrase("correct horse"),
		)
		.expect("opens the laptop's replica again"),
	);
	let third = RefCell::new(devices.libraries.remove(THIRD));
	let at = devices.tick();
	let meanwhile = || {
		let (a, b) = sync_in_memory(
			&mut syncing.borrow_mut(),
			&mut third.borrow_mut(),
			at,
			(1, 3),
		);
		a.expect("the laptop synced");
		b.expect("the third device synced");
	};
	let committed = devices
		.try_commit(LAPTOP, &Commit::new(None).meanwhile(&meanwhile))
		.expect("commits");
	drop(syncing);
	devices.libraries.insert(THIRD, third.into_inner());
	assert_eq!(committed.behind, ["plan.md"]);
	assert_empty!(committed.changes);
	// Neither file is deleted: the path stays in the copy's index, and the deletion waits
	// for the edit, which a pull brings to clash with it.
	assert_eq!(devices.tree_paths(LAPTOP), ["b", "plan.md"]);
	let status = devices.status(LAPTOP);
	assert_empty!(status.cut_short);
	assert_eq!(status.changes, [change("plan.md", Change::Deleted)]);
	assert_eq!(devices.update(LAPTOP).conflicts, ["plan.md"]);
	assert_eq!(
		devices.conflicts(LAPTOP),
		one("plan.md", TreeClash::Deletion, false)
	);
}

#[test]
fn a_copy_deleted_here_of_what_another_device_deleted_too_needs_no_commit() {
	let mut devices = Devices::new("deleted on both", 2, &[("a.txt", b"a"), ("b.txt", b"b")]);
	devices.delete(DESK, "a.txt");
	devices.commit(DESK);
	devices.sync_all();
	devices.delete(LAPTOP, "a.txt");
	let status = devices.status(LAPTOP);
	assert_empty!(status.changes);
	assert_empty!(status.behind);
	devices.write(LAPTOP, "b.txt", b"bb");
	devices
		.try_commit(LAPTOP, &Commit::new(None))
		.expect("commits without force");
}

#[test]
fn an_edit_not_committed_clashes_with_a_deletion_from_elsewhere() {
	let mut devices = Devices::new(
		"edit not committed, deleted",
		2,
		&[("notes.md", THREE), ("b", b"b")],
	);
	devices.delete(LAPTOP, "notes.md");
	devices.commit(LAPTOP);
	devices.sync_all();
	devices.write(DESK, "notes.md", b"mine\n");
	assert_eq!(devices.update(DESK).conflicts, ["notes.md"]);
	assert_eq!(devices.read(DESK, "notes.md"), "mine\n");
	let refused = devices.try_commit(DESK, &Commit::new(None));
	assert!(
		matches!(refused, Err(NodeError::TreeUnsettled(_))),
		"{refused:?}"
	);
	devices
		.resolve(DESK, "notes.md", Resolution::Mine)
		.expect("settles");
	devices.commit(DESK);
	devices.assert_clean(DESK);
	devices.sync_all();
	devices.update(LAPTOP);
	assert_eq!(devices.read(LAPTOP, "notes.md"), "mine\n");
	devices.assert_clean(LAPTOP);
}

#[test]
fn one_path_added_twice_with_the_same_content_is_one_file() {
	let mut devices = Devices::new("added alike", 3, &[("b", b"b")]);
	devices.edit(LAPTOP, "plan.md", b"the plan\n");
	devices.edit(DESK, "plan.md", b"the plan\n");
	devices.sync_all();
	for device in [LAPTOP, DESK, THIRD] {
		assert_empty!(devices.update(device).conflicts);
		assert_eq!(devices.files(device), ["b", "plan.md"]);
		assert_eq!(devices.tree_paths(device), ["b", "plan.md"]);
		devices.assert_clean(device);
	}
	// The next commit of the path deletes the double, wherever it is made.
	devices.delete(DESK, "plan.md");
	devices.commit(DESK);
	devices.sync_all();
	for device in [LAPTOP, DESK, THIRD] {
		devices.update(device);
		assert_eq!(devices.files(device), ["b"]);
		assert_eq!(devices.tree_paths(device), ["b"]);
		devices.assert_clean(device);
	}
}

#[test]
fn one_path_added_twice_with_different_content_clashes_and_one_file_stays() {
	let mut devices = Devices::new("added apart", 2, &[("b", b"b")]);
	devices.edit(LAPTOP, "plan.md", b"the laptop's\n");
	devices.edit(DESK, "plan.md", b"the desk's\n");
	devices.sync_all();
	assert_eq!(devices.update(DESK).conflicts, ["plan.md"]);
	assert_eq!(devices.update(LAPTOP).conflicts, ["plan.md"]);
	assert_eq!(
		devices.read(DESK, "plan.md"),
		"<<<<<<< ours\nthe desk's\n||||||| original\n=======\nthe laptop's\n>>>>>>> theirs\n"
	);
	assert_eq!(
		devices.conflicts(DESK),
		one("plan.md", TreeClash::Files, false)
	);
	assert!(devices.stages(DESK, "plan.md").base.is_none());
	assert_eq!(devices.files(DESK), ["b", "plan.md"]);
	// Both settle it apart, each its own way: one file stays, with two versions.
	devices
		.resolve(DESK, "plan.md", Resolution::Mine)
		.expect("settles");
	devices.commit(DESK);
	devices.assert_clean(DESK);
	devices
		.resolve(LAPTOP, "plan.md", Resolution::Mine)
		.expect("settles");
	devices.commit(LAPTOP);
	devices.sync_all();
	// The laptop's file was recorded first, and stays on both; the laptop chose what it
	// held, which is no change of it, so the desk's choice counts.
	for device in [LAPTOP, DESK] {
		assert_eq!(devices.tree_paths(device), ["b", "plan.md"]);
		assert_empty!(devices.update(device).conflicts);
		assert_eq!(devices.read(device, "plan.md"), "the desk's\n");
		devices.assert_clean(device);
	}
}

#[test]
fn the_library_lists_files_added_at_one_path_apart_unless_alike() {
	let mut devices = Devices::new("added apart, listed", 2, &[("b", b"b")]);
	devices.edit(LAPTOP, "plan.md", b"the laptop's\n");
	devices.edit(DESK, "plan.md", b"the desk's\n");
	devices.edit(LAPTOP, "same.md", b"same\n");
	devices.edit(DESK, "same.md", b"same\n");
	devices.sync_all();
	// One conflict for the path, before a pull and after it, as the tree's own status has.
	let wanted = [("plan.md".to_owned(), "std.tree-path".to_owned())];
	for device in [LAPTOP, DESK] {
		assert_eq!(devices.listed(device), wanted);
	}
	devices.update(DESK);
	assert_eq!(devices.listed(DESK), wanted);
	// Settled and committed, it goes, on every device.
	devices
		.resolve(DESK, "plan.md", Resolution::Mine)
		.expect("settles");
	devices.commit(DESK);
	devices.sync_all();
	for device in [LAPTOP, DESK] {
		assert_empty!(devices.listed(device));
	}
}

#[test]
fn the_library_lists_a_file_whose_branches_clash_not_one_whose_branches_merge() {
	let merging = edited_apart(
		"branches merge, listed",
		2,
		b"one, the laptop's\n\ntwo\n\nthree\n",
		b"one\n\ntwo\n\nthree, the desk's\n",
	);
	let clashing = clashing("branches clash, listed", 2);
	// Before a pull, which makes the merge, and after it, which keeps it in the index.
	for pulled in [false, true] {
		for device in [LAPTOP, DESK] {
			if pulled {
				merging.update(device);
				clashing.update(device);
			}
			assert_empty!(merging.listed(device));
			assert_eq!(
				clashing.listed(device),
				[("notes.md".to_owned(), "std.content".to_owned())]
			);
		}
	}
}

#[test]
fn a_new_file_here_and_one_added_elsewhere_at_its_path_clash_unless_alike() {
	let mut devices = Devices::new("new here, added elsewhere", 2, &[("b", b"b")]);
	devices.write(LAPTOP, "plan.md", b"the laptop's\n");
	devices.write(LAPTOP, "same.md", b"same\n");
	devices.commit(LAPTOP);
	devices.sync_all();
	devices.write(DESK, "plan.md", b"mine\n");
	devices.write(DESK, "same.md", b"same\n");
	assert_eq!(devices.update(DESK).conflicts, ["plan.md"]);
	assert_eq!(devices.files(DESK), ["b", "plan.md", "same.md"]);
	devices.write(DESK, "plan.md", b"the laptop's\nmine\n");
	devices
		.resolve(DESK, "plan.md", Resolution::Copy { force: false })
		.expect("settles");
	let status = devices.status(DESK);
	assert_empty!(status.conflicts);
	assert_eq!(status.changes, [change("plan.md", Change::Edited)]);
	devices.commit(DESK);
	devices.sync_all();
	devices.update(LAPTOP);
	assert_eq!(devices.read(LAPTOP, "plan.md"), "the laptop's\nmine\n");
	assert_eq!(devices.tree_paths(LAPTOP), ["b", "plan.md", "same.md"]);
	devices.assert_clean(LAPTOP);
}

#[cfg(unix)]
#[test]
fn an_executable_bit_set_on_one_device_and_an_edit_on_another_both_count() {
	use std::os::unix::fs::PermissionsExt;
	let mut devices = Devices::new("bit and edit", 3, &[("run.sh", b"echo\n")]);
	let mode = |devices: &Devices, device: usize| {
		fs::metadata(devices.roots[device].join("run.sh"))
			.expect("looks")
			.permissions()
			.mode()
			& 0o111
	};
	fs::set_permissions(
		devices.roots[LAPTOP].join("run.sh"),
		fs::Permissions::from_mode(0o755),
	)
	.expect("sets the bit");
	devices.commit(LAPTOP);
	devices.edit(DESK, "run.sh", b"echo, the desk's\n");
	devices.sync_all();
	for device in [LAPTOP, DESK, THIRD] {
		assert_empty!(devices.update(device).conflicts);
		assert_eq!(devices.read(device, "run.sh"), "echo, the desk's\n");
		assert_ne!(mode(&devices, device), 0);
		devices.assert_clean(device);
	}
}

#[test]
fn a_pull_goes_on_past_a_path_that_the_person_began_to_settle() {
	let mut devices = clashing("past an unsettled path", 2);
	devices.update(DESK);
	devices.write(DESK, "notes.md", b"one\n\nhalf settled\n\nthree\n");
	devices.edit(LAPTOP, "other.md", b"other, the laptop's\n");
	devices.update(LAPTOP);
	devices
		.resolve(LAPTOP, "notes.md", Resolution::Mine)
		.expect("settles");
	devices.commit(LAPTOP);
	devices.sync_all();
	let updated = devices.update(DESK);
	assert_eq!(updated.written, ["other.md"]);
	assert_eq!(updated.unsettled, ["notes.md"]);
	assert_eq!(
		devices.read(DESK, "notes.md"),
		"one\n\nhalf settled\n\nthree\n"
	);
	// Once settled here, it is behind the other settlement, which the next pull brings.
	devices
		.resolve(DESK, "notes.md", Resolution::Copy { force: false })
		.expect("settles");
	let refused = devices.try_commit(DESK, &Commit::new(None));
	assert!(
		matches!(refused, Err(NodeError::TreeStale(_))),
		"{refused:?}"
	);
	assert_eq!(devices.update(DESK).conflicts, ["notes.md"]);
	devices
		.resolve(DESK, "notes.md", Resolution::Mine)
		.expect("settles");
	assert_eq!(
		devices.read(DESK, "notes.md"),
		"one\n\nhalf settled\n\nthree\n"
	);
	devices.commit(DESK);
	devices.sync_all();
	devices.update(LAPTOP);
	assert_eq!(
		devices.read(LAPTOP, "notes.md"),
		"one\n\nhalf settled\n\nthree\n"
	);
	devices.assert_clean(LAPTOP);
}

#[test]
fn three_branches_that_clash_are_settled_one_at_a_time() {
	let mut devices = Devices::new("three branches", 3, &[("notes.md", THREE)]);
	for (device, name) in [(LAPTOP, "laptop"), (DESK, "desk"), (THIRD, "third")] {
		let content = format!("one\n\ntwo, the {name}'s\n\nthree\n");
		devices.edit(device, "notes.md", content.as_bytes());
	}
	devices.sync_all();
	assert_eq!(devices.update(LAPTOP).conflicts, ["notes.md"]);
	let marked = devices.read(LAPTOP, "notes.md");
	assert_eq!(marked.matches("<<<<<<<").count(), 1, "{marked}");
	devices
		.resolve(LAPTOP, "notes.md", Resolution::Mine)
		.expect("settles");
	// The third branch is still to come.
	let refused = devices.try_commit(LAPTOP, &Commit::new(None));
	assert!(
		matches!(refused, Err(NodeError::TreeStale(_))),
		"{refused:?}"
	);
	assert_eq!(devices.update(LAPTOP).conflicts, ["notes.md"]);
	devices
		.resolve(LAPTOP, "notes.md", Resolution::Mine)
		.expect("settles");
	devices.commit(LAPTOP);
	devices.assert_clean(LAPTOP);
	devices.sync_all();
	for device in [DESK, THIRD] {
		assert_empty!(devices.update(device).conflicts);
		assert_eq!(
			devices.read(device, "notes.md"),
			"one\n\ntwo, the laptop's\n\nthree\n"
		);
		devices.assert_clean(device);
	}
}

#[test]
fn a_clone_of_a_tree_with_a_clash_is_behind_it_until_a_pull() {
	let mut devices = clashing("clone with a clash", 2);
	let third = devices.join("third");
	assert_eq!(devices.status(third).behind, ["notes.md"]);
	assert_eq!(devices.update(third).conflicts, ["notes.md"]);
	assert_eq!(
		devices.read(third, "notes.md").matches("<<<<<<<").count(),
		1
	);
}

#[test]
fn a_revert_that_clashes_is_settled_as_any_conflict() {
	let mut devices = Devices::new(
		"revert",
		1,
		&[("notes.md", THREE), ("photo.bin", b"\0first")],
	);
	devices.write(LAPTOP, "notes.md", b"one\n\ntwo, second\n\nthree\n");
	devices.write(LAPTOP, "photo.bin", b"\0second");
	let second = devices.commit(LAPTOP).revision.expect("a revision");
	devices.write(LAPTOP, "notes.md", b"one\n\ntwo, third\n\nthree\n");
	devices.write(LAPTOP, "photo.bin", b"\0third");
	devices.commit(LAPTOP);
	let laptop = &devices.libraries[LAPTOP];
	let reverted = laptop
		.revert_in_tree(laptop.personal_space(), devices.tree, second)
		.expect("reverts");
	assert_eq!(reverted.conflicts, ["notes.md", "photo.bin"]);
	assert_eq!(devices.files(LAPTOP), ["notes.md", "photo.bin"]);
	assert_eq!(devices.read(LAPTOP, "photo.bin"), "\0third");
	assert_eq!(
		devices.conflicts(LAPTOP),
		[
			("notes.md".to_owned(), vec![TreeClash::Revert], false),
			("photo.bin".to_owned(), vec![TreeClash::Revert], false)
		]
	);
	let refused = devices.try_commit(LAPTOP, &Commit::new(None));
	assert!(
		matches!(refused, Err(NodeError::TreeUnsettled(_))),
		"{refused:?}"
	);
	// A folder settles what is in it, the empty path the whole copy.
	assert_eq!(
		devices
			.resolve(LAPTOP, "", Resolution::Theirs)
			.expect("settles"),
		["notes.md", "photo.bin"]
	);
	assert_eq!(devices.read(LAPTOP, "notes.md"), "one\n\ntwo\n\nthree\n");
	assert_eq!(devices.read(LAPTOP, "photo.bin"), "\0first");
	assert_empty!(devices.status(LAPTOP).conflicts);
	devices.commit(LAPTOP);
	devices.assert_clean(LAPTOP);
}

#[test]
fn only_a_conflict_is_settled() {
	let devices = Devices::new("nothing to settle", 1, &[("notes.md", THREE)]);
	let refused = devices.resolve(LAPTOP, "notes.md", Resolution::Mine);
	assert!(
		matches!(&refused, Err(NodeError::NothingToSettle(path)) if path == "notes.md"),
		"{refused:?}"
	);
}

#[test]
fn a_purge_of_a_branch_deletes_the_copies_of_the_merge() {
	let mut devices = edited_apart(
		"purged branch",
		2,
		b"one, the laptop's\n\ntwo\n\nthree\n",
		b"one\n\ntwo\n\nthree, the desk's\n",
	);
	devices.update(LAPTOP);
	devices.update(DESK);
	purge_version(&mut devices, b"one\n\ntwo\n\nthree, the desk's\n");
	devices.sync_all();
	for device in [LAPTOP, DESK] {
		devices.status(device);
		assert!(!devices.holds(device, "notes.md"));
		devices.update(device);
		assert_eq!(
			devices.read(device, "notes.md"),
			"one, the laptop's\n\ntwo\n\nthree\n"
		);
		devices.assert_clean(device);
	}
}

#[test]
fn a_purge_empties_the_stages_that_held_the_content_and_the_path_stays_unsettled() {
	let mut devices = clashing("purged stage", 2);
	devices.update(DESK);
	devices.write(DESK, "notes.md", b"half settled\n");
	purge_version(&mut devices, b"one\n\ntwo, the laptop's\n\nthree\n");
	devices.sync_all();
	assert_eq!(
		devices.conflicts(DESK),
		one("notes.md", TreeClash::Content, false)
	);
	let stages = devices.stages(DESK, "notes.md");
	assert_eq!(
		(stages.base, stages.ours, stages.theirs),
		(None, None, None)
	);
	let refused = devices.resolve(DESK, "notes.md", Resolution::Theirs);
	assert!(
		matches!(refused, Err(NodeError::StagesPurged(_))),
		"{refused:?}"
	);
	devices
		.resolve(DESK, "notes.md", Resolution::Copy { force: false })
		.expect("settles by hand");
	devices.update(DESK);
}

/// Purges, on the laptop, the version of `notes.md` that holds `content`.
fn purge_version(devices: &mut Devices, content: &[u8]) {
	let at = devices.tick();
	let laptop = &mut devices.libraries[LAPTOP];
	let personal = laptop.personal_space();
	let file = laptop
		.tree_entries(personal, devices.tree)
		.expect("lists")
		.into_iter()
		.find(|entry| entry.path == "notes.md")
		.expect("the file")
		.entity;
	let value = nibkeep_model::Value::content(nibkeep_base::Hash::of(content));
	laptop
		.purge(
			personal,
			file,
			&nibkeep_std::CONTENT,
			Some(&value),
			at,
			&mut devices.rng,
		)
		.expect("purges");
}
