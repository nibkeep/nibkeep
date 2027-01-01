//! Folders as Git: what devices commit apart merges and is shown, with nothing to commit; edits
//! not committed are rebased on what arrived; and what clashes is kept in the index as three
//! stages, until the person settles it ([technical design: places by commits]).
//!
//! [technical design: places by commits]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#155-places-by-commits

use crate::common::copies::{DESK, Devices, LAPTOP, THIRD};
use nibkeep_node::{
	Change, Commit, FolderPoint, NodeError, PlaceChange, PlaceClash, Resolution, StageHolds,
	Updated,
};
use nibkeep_testkit::assert_empty;

fn one(path: &str, clash: PlaceClash, settled: bool) -> Vec<(String, Vec<PlaceClash>, bool)> {
	vec![(path.to_owned(), vec![clash], settled)]
}

fn change(path: &str, change: Change) -> PlaceChange {
	PlaceChange {
		path: path.to_owned(),
		change,
	}
}

fn text(stage: Option<&nibkeep_node::PlaceStage>) -> Option<String> {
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
	desk.restore_in_folder(personal, devices.folder, "notes.md", FolderPoint::Now)
		.expect("restores");
	assert_eq!(devices.read(DESK, "notes.md"), merged);
	// Blame names the branch that each line came from.
	let blamed = desk
		.folder_blame(personal, devices.folder, "notes.md")
		.expect("blames");
	let lines: Vec<&str> = blamed.iter().map(|line| line.text.trim_end()).collect();
	assert_eq!(
		lines,
		["one, the laptop's", "", "two", "", "three, the desk's"]
	);
	assert_ne!(blamed[0].revision, blamed[4].revision);
	assert_ne!(blamed[0].revision, blamed[2].revision);
	// The next commit of the file records the merge, and the branches end.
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
		.folder_diff(desk.personal_space(), devices.folder, None)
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
	let mut devices = edited_apart(
		"lost index of a merge",
		2,
		b"one, the laptop's\n\ntwo\n\nthree\n",
		b"one\n\ntwo\n\nthree, the desk's\n",
	);
	devices.update(DESK);
	devices.lose_index(DESK);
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
		one("notes.md", PlaceClash::Content, false)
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
			matches!(&refused, Err(NodeError::PlaceUnsettled(paths)) if paths == &["notes.md"]),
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
		one("notes.md", PlaceClash::Content, true)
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
			matches!(&refused, Err(NodeError::PlaceStale(paths)) if paths == &["notes.md"]),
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
		.try_commit(LAPTOP, &Commit::new(None).cut_after(2))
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
fn of_two_moves_of_one_file_to_different_paths_the_last_counts() {
	let mut devices = Devices::new("two moves", 2, &[("notes.md", THREE)]);
	devices.rename(LAPTOP, "notes.md", "laptop.md");
	devices.commit(LAPTOP);
	devices.rename(DESK, "notes.md", "desk.md");
	devices.commit(DESK);
	devices.write(DESK, "desk.md", b"edited\n");
	devices.sync_all();
	for device in [LAPTOP, DESK] {
		assert_empty!(devices.update(device).conflicts);
		assert_eq!(devices.files(device), ["desk.md"]);
		assert_empty!(devices.listed(device));
	}
	assert_eq!(devices.read(DESK, "desk.md"), "edited\n");
	devices.commit(DESK);
	devices.assert_clean(DESK);
	devices.sync_all();
	devices.update(LAPTOP);
	assert_eq!(devices.read(LAPTOP, "desk.md"), "edited\n");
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
fn a_file_edited_on_one_device_and_deleted_on_another_stays_with_the_edit() {
	let mut devices = Devices::new("edit and deletion", 3, &[("notes.md", THREE), ("b", b"b")]);
	devices.edit(LAPTOP, "notes.md", b"one, the laptop's\n\ntwo\n\nthree\n");
	devices.delete(DESK, "notes.md");
	devices.commit(DESK);
	devices.sync_all();
	for device in [LAPTOP, DESK, THIRD] {
		let updated = devices.update(device);
		assert_empty!(updated.conflicts);
		assert_empty!(updated.deleted);
		assert_eq!(
			devices.read(device, "notes.md"),
			"one, the laptop's\n\ntwo\n\nthree\n"
		);
		devices.assert_clean(device);
		assert_empty!(devices.listed(device));
	}
	// Deleted once more, with the edit seen, it goes everywhere.
	devices.delete(DESK, "notes.md");
	devices.commit(DESK);
	devices.sync_all();
	for device in [LAPTOP, DESK, THIRD] {
		devices.update(device);
		assert!(!devices.holds(device, "notes.md"));
		assert_eq!(devices.tree_paths(device), ["b"]);
		devices.assert_clean(device);
	}
}

#[test]
fn a_file_deleted_and_not_committed_comes_back_with_an_edit_from_elsewhere() {
	let mut devices = Devices::new(
		"deletion not committed",
		2,
		&[("notes.md", THREE), ("other.md", b"other\n"), ("b", b"b")],
	);
	devices.edit(LAPTOP, "notes.md", b"one, the laptop's\n\ntwo\n\nthree\n");
	devices.sync_all();
	devices.delete(DESK, "notes.md");
	devices.delete(DESK, "other.md");
	let refused = devices.try_commit(DESK, &Commit::new(None));
	assert!(
		matches!(&refused, Err(NodeError::PlaceStale(paths)) if paths == &["notes.md"]),
		"{refused:?}"
	);
	let updated = devices.update(DESK);
	assert_empty!(updated.conflicts);
	assert_eq!(updated.written, ["notes.md"]);
	assert_eq!(
		devices.read(DESK, "notes.md"),
		"one, the laptop's\n\ntwo\n\nthree\n"
	);
	// The deletion of what nobody edited stays, to commit.
	assert!(!devices.holds(DESK, "other.md"));
	assert_eq!(
		devices.status(DESK).changes,
		[change("other.md", Change::Deleted)]
	);
}

#[test]
fn a_commit_of_what_changed_while_it_was_saved_is_refused_whole() {
	let mut devices = Devices::new(
		"deletion while a sync arrives",
		2,
		&[("notes.md", THREE), ("b", b"b")],
	);
	devices.edit(DESK, "notes.md", b"one, the desk's\n\ntwo\n\nthree\n");
	devices.delete(LAPTOP, "notes.md");
	devices.write(LAPTOP, "b", b"b, edited");
	let refused = devices.commit_while_syncing(LAPTOP, DESK);
	assert!(
		matches!(&refused, Err(NodeError::PlaceStale(paths)) if paths == &["notes.md"]),
		"{refused:?}"
	);
	// Nothing of it was saved.
	let status = devices.status(LAPTOP);
	assert_empty!(status.cut_short);
	assert_eq!(
		status.changes,
		[
			change("b", Change::Edited),
			change("notes.md", Change::Deleted)
		]
	);
	assert_eq!(devices.update(LAPTOP).written, ["notes.md"]);
	assert_eq!(
		devices.read(LAPTOP, "notes.md"),
		"one, the desk's\n\ntwo\n\nthree\n"
	);
	devices.commit(LAPTOP);
	devices.sync_all();
	devices.update(DESK);
	assert_eq!(devices.read(DESK, "b"), "b, edited");
	devices.assert_clean(DESK);
	devices.assert_clean(LAPTOP);
}

#[test]
fn a_deletion_of_two_files_at_one_path_is_refused_when_a_sync_changed_one() {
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
	let refused = devices.commit_while_syncing(LAPTOP, THIRD);
	assert!(
		matches!(&refused, Err(NodeError::PlaceStale(paths)) if paths == &["plan.md"]),
		"{refused:?}"
	);
	// Neither file is deleted.
	assert_eq!(devices.tree_paths(LAPTOP), ["b", "plan.md"]);
	assert_empty!(devices.status(LAPTOP).cut_short);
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
fn a_file_edited_and_not_committed_stays_when_another_device_deletes_it() {
	let mut devices = Devices::new(
		"edit not committed, deleted",
		2,
		&[("notes.md", THREE), ("b", b"b")],
	);
	let was = devices.entity(DESK, "notes.md");
	devices.delete(LAPTOP, "notes.md");
	devices.commit(LAPTOP);
	devices.sync_all();
	devices.write(DESK, "notes.md", b"mine\n");
	let updated = devices.update(DESK);
	assert_empty!(updated.conflicts);
	assert_eq!(updated.kept.len(), 1);
	assert_eq!(updated.kept[0].0, "notes.md");
	assert_eq!(devices.read(DESK, "notes.md"), "mine\n");
	assert_eq!(
		devices.status(DESK).changes,
		[change("notes.md", Change::New)]
	);
	devices.commit(DESK);
	devices.assert_clean(DESK);
	// It is the same file again, with its history.
	assert_eq!(devices.entity(DESK, "notes.md"), was);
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
		one("plan.md", PlaceClash::Files, false)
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
	// One conflict for the path, before a pull and after it, as the space's own status has.
	let wanted = [("plan.md".to_owned(), "org.nibkeep.name".to_owned())];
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
		std::fs::metadata(devices.roots[device].join("run.sh"))
			.expect("looks")
			.permissions()
			.mode()
			& 0o111
	};
	std::fs::set_permissions(
		devices.roots[LAPTOP].join("run.sh"),
		std::fs::Permissions::from_mode(0o755),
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
		matches!(refused, Err(NodeError::PlaceStale(_))),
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
		matches!(refused, Err(NodeError::PlaceStale(_))),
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
fn a_clone_of_a_folder_with_a_clash_is_behind_it_until_a_pull() {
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
		.revert_in_folder(laptop.personal_space(), devices.folder, second)
		.expect("reverts");
	assert_eq!(reverted.conflicts, ["notes.md", "photo.bin"]);
	assert_eq!(devices.files(LAPTOP), ["notes.md", "photo.bin"]);
	assert_eq!(devices.read(LAPTOP, "photo.bin"), "\0third");
	assert_eq!(
		devices.conflicts(LAPTOP),
		[
			("notes.md".to_owned(), vec![PlaceClash::Revert], false),
			("photo.bin".to_owned(), vec![PlaceClash::Revert], false)
		]
	);
	let refused = devices.try_commit(LAPTOP, &Commit::new(None));
	assert!(
		matches!(refused, Err(NodeError::PlaceUnsettled(_))),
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
		one("notes.md", PlaceClash::Content, false)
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

/// The desk's copy with a conflict at `notes.md`, whose other side is refused each of `names`,
/// and stays as it was.
fn refuses_for_theirs(name: &str, names: &[&str]) -> Devices {
	let devices = clashing(name, 2);
	devices.update(DESK);
	let (marked, conflicts) = (devices.read(DESK, "notes.md"), devices.conflicts(DESK));
	assert!(marked.contains("<<<<<<<"), "{marked}");
	let files = devices.files(DESK);
	for name in names {
		let refused = devices.resolve(DESK, "notes.md", Resolution::TheirsAs(name));
		assert!(refused.is_err(), "{name}: {refused:?}");
		let now = devices.read(DESK, "notes.md");
		assert_eq!(now, marked, "{name}: refused, but the marked copy changed");
		assert_eq!(devices.conflicts(DESK), conflicts, "{name}");
		assert_eq!(devices.files(DESK), files, "{name}");
	}
	devices
}

#[test]
fn the_other_side_never_goes_under_a_name_that_leaves_the_folder() {
	let outside = nibkeep_testkit::empty_directory(
		env!("CARGO_TARGET_TMPDIR"),
		"copies, theirs as a hostile name, outside",
	);
	let whole = outside.join("escaped.txt");
	let whole = whole.to_str().expect("text");
	let leading_there = "../copies, theirs as a hostile name, outside/escaped.txt";
	let through = format!("a/../{leading_there}");
	let devices = refuses_for_theirs(
		"theirs as a hostile name",
		&[
			"",
			"..",
			whole,
			leading_there,
			&through,
			&through.replace('/', "\\"),
			".git",
			".git/config",
			".GIT/config",
			"GIT~1/config",
			".nib",
			"in/.nib/keys.cbor",
		],
	);
	assert_empty!(crate::common::files(&outside));
	devices
		.resolve(DESK, "notes.md", Resolution::TheirsAs("theirs.md"))
		.expect("a name of the folder's own is taken");
	assert!(devices.is_file(DESK, "theirs.md"));
}

#[test]
fn a_name_for_the_other_side_that_leads_through_a_link_changes_nothing() {
	let outside = nibkeep_testkit::empty_directory(
		env!("CARGO_TARGET_TMPDIR"),
		"copies, theirs through a link, outside",
	);
	let devices = clashing("theirs through a link", 2);
	devices.update(DESK);
	devices.make(DESK, "linked");
	crate::common::link_in_place_of(&devices.roots[DESK].join("linked"), &outside);
	let marked = devices.read(DESK, "notes.md");
	let name = Resolution::TheirsAs("linked/theirs.md");
	let refused = devices.resolve(DESK, "notes.md", name);
	assert!(refused.is_err(), "{refused:?}");
	assert_empty!(crate::common::files(&outside));
	let now = devices.read(DESK, "notes.md");
	assert_eq!(now, marked, "refused, but the marked copy changed");
}

/// Windows reads the first as a path on its drive, and the second as a part of `other.md`.
#[cfg(windows)]
#[test]
fn a_name_for_the_other_side_that_windows_reads_as_another_path_changes_nothing() {
	refuses_for_theirs(
		"theirs as another path",
		&["C:nibkeep-odd-theirs", "other.md:hidden", "NUL"],
	);
	assert!(!std::path::Path::new("C:nibkeep-odd-theirs").exists());
}

/// Purges, on the laptop, the version of `notes.md` that holds `content`.
fn purge_version(devices: &mut Devices, content: &[u8]) {
	let at = devices.tick();
	let laptop = &mut devices.libraries[LAPTOP];
	let personal = laptop.personal_space();
	let file = laptop
		.folder_entries(personal, devices.folder)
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
