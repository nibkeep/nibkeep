//! Live places kept in step: what is saved in one is recorded by itself, and what other
//! devices recorded is written into it, with nobody asked ([technical design: live places]).
//!
//! [technical design: live places]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#154-live-places

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::time::{Duration, Instant, SystemTime};

use nibkeep_base::Hash;
use nibkeep_model::{Name, Value, fields};
use nibkeep_node::{
	Change, Commit, Edit, FolderPoint, Keeping, KeptInStep, MemberRole, NodeError, Paces,
	PlaceChange, PlaceMode, PlaceStanding, Resolution,
};
use nibkeep_testkit::{TestRng, assert_empty};

use crate::common::copies::{DESK, Devices, LAPTOP, THIRD, new_folder, scratch, write_at};
use crate::common::{self, no_bursts, now};

/// Devices with copies of one folder, of which these are live.
fn live(name: &str, count: usize, live: &[usize], files: &[(&str, &[u8])]) -> Devices {
	let mut devices = Devices::new(name, count, files);
	for &device in live {
		// Another program opens it too, in some tests.
		devices.libraries[device].set_ticks(&no_bursts());
		set_live(&mut devices, device);
	}
	devices.sync_all();
	devices
}

fn set_live(devices: &mut Devices, device: usize) {
	let at = devices.tick();
	let library = &mut devices.libraries[device];
	let personal = library.personal_space();
	library
		.set_place_mode(
			personal,
			devices.folder,
			PlaceMode::Live,
			at,
			&mut devices.rng,
		)
		.expect("sets it live");
}

fn try_pass(devices: &mut Devices, device: usize) -> Result<KeptInStep, NodeError> {
	let at = devices.tick();
	let library = &mut devices.libraries[device];
	let personal = library.personal_space();
	library.keep_in_step(
		personal,
		devices.folder,
		Keeping::new(),
		at,
		&mut devices.rng,
	)
}

/// One pass of a device's live place, which leaves nothing waiting.
fn pass(devices: &mut Devices, device: usize) -> KeptInStep {
	let kept = try_pass(devices, device).expect("keeps in step");
	assert_empty!(kept.waiting);
	assert_empty!(kept.updated.conflicts);
	assert_empty!(kept.updated.skipped);
	kept
}

/// Passes and syncs until every live place has what all have.
fn settle_all(devices: &mut Devices, live: &[usize]) {
	for _ in 0..3 {
		for &device in live {
			pass(devices, device);
		}
		devices.sync_all();
	}
	for &device in live {
		let kept = pass(devices, device);
		assert_eq!(kept, KeptInStep::default(), "nothing is left to do");
		devices.assert_clean(device);
	}
}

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

/// The files of a device's folder and of the folders in it, with what they hold.
fn held(devices: &Devices, device: usize) -> BTreeMap<String, String> {
	let root = &devices.roots[device];
	(common::files(root).into_iter())
		.map(|(path, bytes)| {
			let path = path.strip_prefix(root).unwrap_or(&path);
			let path = path.to_string_lossy().replace('\\', "/");
			(path, String::from_utf8(bytes).expect("text"))
		})
		.collect()
}

#[test]
fn what_is_saved_in_a_live_place_is_in_the_other_with_nobody_asked() {
	if !common::FILES_HAVE_NUMBERS {
		return;
	}
	let both = [LAPTOP, DESK];
	let mut devices = live(
		"in step",
		2,
		&both,
		&[
			("notes.md", b"one\n"),
			("old/plan.txt", b"plan\n"),
			("gone/a.txt", b"a\n"),
			("gone/in/b.txt", b"b\n"),
		],
	);
	devices.write(LAPTOP, "notes.md", b"one\ntwo\n");
	devices.rename(LAPTOP, "old", "new");
	devices.write(LAPTOP, "new/list.txt", b"list\n");
	devices.rename(LAPTOP, "new/plan.txt", "plan.txt");
	fs::remove_dir_all(devices.roots[LAPTOP].join("gone")).expect("deletes the folder");
	let kept = pass(&mut devices, LAPTOP);
	assert_eq!(
		kept.recorded,
		[
			change("gone/a.txt", Change::Deleted),
			change("gone/in/b.txt", Change::Deleted),
			moved("old/", "new/"),
			change("new/list.txt", Change::New),
			change("notes.md", Change::Edited),
			moved("old/plan.txt", "plan.txt"),
		]
	);
	devices.sync_all();
	let kept = pass(&mut devices, DESK);
	assert_empty!(kept.recorded);
	assert_eq!(held(&devices, DESK), held(&devices, LAPTOP));
	assert!(!devices.holds(DESK, "old") && !devices.holds(DESK, "gone"));
	devices.delete(DESK, "notes.md");
	assert_eq!(
		pass(&mut devices, DESK).recorded,
		[change("notes.md", Change::Deleted)]
	);
	devices.sync_all();
	assert_eq!(pass(&mut devices, LAPTOP).updated.deleted, ["notes.md"]);
	assert!(!devices.holds(LAPTOP, "notes.md"));
	settle_all(&mut devices, &both);
}

#[test]
fn a_quiet_pass_records_nothing() {
	let mut devices = live("in step, quiet", 1, &[LAPTOP], &[("notes.md", b"one\n")]);
	let changes = |devices: &Devices| {
		let library = &devices.libraries[LAPTOP];
		let personal = library.personal_space();
		library
			.folder_log(personal, devices.folder, None)
			.expect("reads")
			.len()
	};
	let before = changes(&devices);
	assert_eq!(pass(&mut devices, LAPTOP), KeptInStep::default());
	assert_eq!(changes(&devices), before);
}

#[test]
fn a_live_place_and_one_by_commits_serve_one_folder() {
	let mut devices = live(
		"in step with commits",
		2,
		&[LAPTOP],
		&[("notes.md", b"one\n\ntwo\n")],
	);
	// What the desk commits is on the laptop by itself.
	devices.edit(DESK, "notes.md", b"one\n\ntwo, by the desk\n");
	devices.edit(DESK, "src/main.rs", b"fn main() {}\n");
	devices.sync_all();
	pass(&mut devices, LAPTOP);
	assert_eq!(held(&devices, LAPTOP), held(&devices, DESK));
	// What the laptop saved waits on the desk for a pull.
	devices.write(LAPTOP, "notes.md", b"one, saved\n\ntwo, by the desk\n");
	pass(&mut devices, LAPTOP);
	devices.sync_all();
	assert_eq!(devices.read(DESK, "notes.md"), "one\n\ntwo, by the desk\n");
	assert_eq!(devices.status(DESK).behind, ["notes.md"]);
	assert_eq!(devices.update(DESK).written, ["notes.md"]);
	devices.assert_clean(DESK);
	assert_eq!(held(&devices, LAPTOP), held(&devices, DESK));
}

#[test]
fn edits_made_apart_merge_in_both_places() {
	let both = [LAPTOP, DESK];
	let mut devices = live(
		"in step, merged",
		2,
		&both,
		&[("notes.md", b"one\n\ntwo\n")],
	);
	devices.write(LAPTOP, "notes.md", b"one, here\n\ntwo\n");
	devices.write(DESK, "notes.md", b"one\n\ntwo, there\n");
	for device in both {
		pass(&mut devices, device);
	}
	devices.sync_all();
	for device in both {
		let kept = pass(&mut devices, device);
		assert_eq!(kept.updated.merged, ["notes.md"]);
		assert_empty!(kept.recorded);
		assert_eq!(
			devices.read(device, "notes.md"),
			"one, here\n\ntwo, there\n"
		);
	}
	settle_all(&mut devices, &both);
}

#[test]
fn a_save_over_what_arrived_unseen_merges_with_it() {
	let mut devices = live(
		"in step, unseen",
		2,
		&[LAPTOP],
		&[("notes.md", b"one\n\ntwo\n")],
	);
	devices.edit(DESK, "notes.md", b"one\n\ntwo, there\n");
	devices.sync_all();
	// It is in the library already, but not in the folder yet, as the person saves.
	devices.write(LAPTOP, "notes.md", b"one, here\n\ntwo\n");
	let kept = pass(&mut devices, LAPTOP);
	assert_eq!(kept.recorded, [change("notes.md", Change::Edited)]);
	assert_eq!(
		devices.read(LAPTOP, "notes.md"),
		"one, here\n\ntwo, there\n"
	);
	settle_all(&mut devices, &[LAPTOP]);
}

#[test]
fn versions_that_clash_become_two_files_in_every_place() {
	let both = [LAPTOP, DESK];
	let mut devices = live("in step, clash", 2, &both, &[("notes.md", b"as it was\n")]);
	devices.write(LAPTOP, "notes.md", b"the laptop's\n");
	devices.write(DESK, "notes.md", b"the desk's\n");
	for device in both {
		pass(&mut devices, device);
	}
	devices.sync_all();
	let settled = pass(&mut devices, LAPTOP).settled;
	assert_eq!(settled.len(), 1);
	assert_eq!(pass(&mut devices, DESK).settled, settled);
	settle_all(&mut devices, &both);
	let files = held(&devices, LAPTOP);
	assert_eq!(files, held(&devices, DESK));
	assert_eq!(files.len(), 2);
	let texts: BTreeSet<&str> = files.values().map(String::as_str).collect();
	assert_eq!(texts, ["the desk's\n", "the laptop's\n"].into());
}

#[test]
fn two_files_made_at_one_path_apart_are_both_there() {
	let both = [LAPTOP, DESK];
	let mut devices = live("in step, one path", 2, &both, &[("a.txt", b"a\n")]);
	devices.write(LAPTOP, "plan.txt", b"the laptop's\n");
	devices.write(DESK, "plan.txt", b"the desk's\n");
	// Files alike at one path are one to the person.
	for device in both {
		devices.write(device, "same.txt", b"the same\n");
		pass(&mut devices, device);
	}
	devices.sync_all();
	let renamed = pass(&mut devices, DESK).renamed;
	assert_eq!(
		renamed,
		[("plan.txt".to_owned(), "plan (2).txt".to_owned())]
	);
	settle_all(&mut devices, &both);
	let files = held(&devices, LAPTOP);
	assert_eq!(files, held(&devices, DESK));
	let names: Vec<&str> = files.keys().map(String::as_str).collect();
	assert_eq!(names, ["a.txt", "plan (2).txt", "plan.txt", "same.txt"]);
	// The one recorded first keeps its name.
	assert_eq!(files["plan.txt"], "the laptop's\n");
	assert_eq!(files["plan (2).txt"], "the desk's\n");
}

#[test]
fn an_edit_outlives_a_deletion_made_apart() {
	let both = [LAPTOP, DESK];
	let files: [(&str, &[u8]); 2] = [("a.txt", b"a\n"), ("b.txt", b"b\n")];
	let mut devices = live("in step, deleted apart", 2, &both, &files);
	devices.write(LAPTOP, "a.txt", b"a, edited\n");
	devices.delete(DESK, "a.txt");
	devices.write(DESK, "b.txt", b"b, edited\n");
	pass(&mut devices, DESK);
	pass(&mut devices, LAPTOP);
	devices.sync_all();
	// The laptop deletes a file whose edit is in its library and not in its folder yet.
	devices.delete(LAPTOP, "b.txt");
	let kept = pass(&mut devices, LAPTOP);
	assert_empty!(kept.recorded);
	assert_eq!(devices.read(LAPTOP, "b.txt"), "b, edited\n");
	settle_all(&mut devices, &both);
	for device in both {
		assert_eq!(devices.read(device, "a.txt"), "a, edited\n");
		assert_eq!(devices.read(device, "b.txt"), "b, edited\n");
	}
}

#[test]
fn a_file_that_another_device_deleted_goes_unless_it_was_edited_here() {
	let both = [LAPTOP, DESK];
	let files: [(&str, &[u8]); 3] = [("a.txt", b"a\n"), ("b.txt", b"b\n"), ("c.txt", b"c\n")];
	let mut devices = live("in step, deleted there", 2, &both, &files);
	devices.delete(DESK, "a.txt");
	devices.delete(DESK, "b.txt");
	pass(&mut devices, DESK);
	devices.sync_all();
	devices.write(LAPTOP, "b.txt", b"b, still wanted\n");
	let kept = pass(&mut devices, LAPTOP);
	assert_eq!(kept.updated.deleted, ["a.txt"]);
	settle_all(&mut devices, &both);
	let files = held(&devices, DESK);
	assert_eq!(files.len(), 2);
	assert_eq!(files["b.txt"], "b, still wanted\n");
}

/// What an editor on the laptop makes of a save, after the desk's version of `text` arrived
/// over the one that the editor holds; what the laptop's folder holds then.
fn saved_by_stale_editor(
	name: &str,
	(was, there, saved): (&[u8], &[u8], &[u8]),
) -> (Devices, String) {
	let both = [LAPTOP, DESK];
	let mut devices = live(name, 2, &both, &[("notes.md", was)]);
	devices.write(DESK, "notes.md", there);
	pass(&mut devices, DESK);
	devices.sync_all();
	pass(&mut devices, LAPTOP);
	assert_eq!(devices.read(LAPTOP, "notes.md").as_bytes(), there);
	devices.write(LAPTOP, "notes.md", saved);
	let kept = pass(&mut devices, LAPTOP);
	assert_eq!(kept.recorded, [change("notes.md", Change::Edited)]);
	let holds = devices.read(LAPTOP, "notes.md");
	(devices, holds)
}

const WAS: &[u8] = b"one\n\ntwo\n\nthree\n";
const THERE: &[u8] = b"one\n\ntwo, by the desk\n\nthree\n";

#[test]
fn a_save_of_an_older_text_merges_with_what_arrived_over_it() {
	let saved: &[u8] = b"one\n\ntwo\n\nthree, by the laptop\n";
	let (mut devices, holds) = saved_by_stale_editor("stale editor", (WAS, THERE, saved));
	assert_eq!(holds, "one\n\ntwo, by the desk\n\nthree, by the laptop\n");
	settle_all(&mut devices, &[LAPTOP, DESK]);
	assert_eq!(devices.read(DESK, "notes.md"), holds);
}

#[test]
fn what_arrived_and_is_undone_twice_stays_undone() {
	let there = String::from_utf8(THERE.to_vec()).expect("text");
	let (mut devices, holds) = saved_by_stale_editor("undone twice", (WAS, THERE, WAS));
	assert_eq!(holds, there, "an editor may have held the older text");
	devices.write(LAPTOP, "notes.md", WAS);
	pass(&mut devices, LAPTOP);
	assert_eq!(devices.read(LAPTOP, "notes.md").as_bytes(), WAS);
	settle_all(&mut devices, &[LAPTOP, DESK]);
	assert_eq!(devices.read(DESK, "notes.md").as_bytes(), WAS);
}

#[test]
fn an_edit_of_what_arrived_is_taken_as_it_is() {
	// It keeps one of the desk's two changes, so its editor had them.
	let there: &[u8] = b"one, by the desk\n\ntwo, by the desk\n\nthree\n";
	let saved: &[u8] = b"one, by the desk\n\ntwo\n\nthree\n";
	let (mut devices, holds) = saved_by_stale_editor("edit of arrived", (WAS, there, saved));
	assert_eq!(holds.as_bytes(), saved);
	settle_all(&mut devices, &[LAPTOP, DESK]);
	assert_eq!(devices.read(DESK, "notes.md").as_bytes(), saved);
}

#[test]
fn a_viewer_s_place_is_written_and_what_is_saved_there_stays_there() {
	let mut rng = TestRng::new("in step, viewer");
	let mut olga = common::user_library("Olga", "laptop", &mut rng);
	let mut vera = common::user_library("Vera", "phone", &mut rng);
	let space = olga
		.create_space("Family", now() + 1_000, &mut rng)
		.expect("makes a space");
	common::invite_member(
		&mut olga,
		(space, MemberRole::Viewer),
		&mut vera,
		now() + 10_000,
	);
	let mut at = now() + 20_000;
	let root = scratch("in step, viewer, on Olga's");
	write_at(&root, "plan.txt", b"as it was\n");
	write_at(&root, "list.txt", b"list\n");
	let folder = olga
		.start_place(space, &root, Some("Start"), at, &mut rng)
		.expect("starts")
		.folder;
	at = common::sync_rounds(&mut olga, &mut vera, at + 1_000, 2) + 1_000;
	let copy = new_folder("in step, viewer, on Vera's");
	vera.write_folder(space, folder, &copy, FolderPoint::Now, at, &mut rng)
		.expect("clones");
	vera.set_place_mode(space, folder, PlaceMode::Live, at, &mut rng)
		.expect("sets it live");
	fs::write(copy.join("list.txt"), "Vera's\n").expect("writes");
	// Saved moments before each pass, by its time, so that each reads it again.
	let list = fs::File::options().write(true).open(copy.join("list.txt"));
	let soon = SystemTime::now() + Duration::from_secs(600);
	(list.and_then(|list| list.set_modified(soon))).expect("sets its time");
	fs::write(root.join("plan.txt"), "Olga's\n").expect("writes");
	fs::write(root.join("list.txt"), "Olga's\n").expect("writes");
	olga.commit_place(space, folder, &Commit::new(None), at + 1_000, &mut rng)
		.expect("commits");
	at = common::sync_rounds(&mut olga, &mut vera, at + 2_000, 2) + 1_000;
	let kept = vera
		.keep_in_step(space, folder, Keeping::new(), at, &mut rng)
		.expect("keeps in step");
	assert_empty!(kept.recorded);
	assert_eq!(kept.updated.written, ["plan.txt"]);
	let waiting: Vec<&str> = (kept.waiting.iter())
		.map(|(path, _)| path.as_str())
		.collect();
	assert_eq!(waiting, ["list.txt"]);
	let read = |name: &str| fs::read_to_string(copy.join(name)).expect("reads");
	assert_eq!(read("plan.txt"), "Olga's\n");
	assert_eq!(read("list.txt"), "Vera's\n");
	// No version will hold it, so it is kept as a save, once.
	assert_eq!(kept.saved, ["list.txt"]);
	let kept = vera
		.keep_in_step(space, folder, Keeping::new(), at + 1_000, &mut rng)
		.expect("keeps in step");
	assert_empty!(kept.saved);
	let saves = vera
		.saves()
		.expect("the person's")
		.in_folder(space, folder)
		.expect("lists");
	assert_eq!((saves.len(), saves[0].is_past), (1, false));
}

#[test]
fn a_commit_in_a_live_place_names_what_it_holds_and_records_nothing_again() {
	let mut devices = live("in step, commit", 2, &[LAPTOP], &[("notes.md", b"one\n")]);
	devices.write(LAPTOP, "notes.md", b"two\n");
	pass(&mut devices, LAPTOP);
	devices.write(LAPTOP, "notes.md", b"three\n");
	// What is not recorded yet is recorded first, whatever the commit is of.
	let committed = devices
		.try_commit(LAPTOP, &Commit::new(Some("Third")))
		.expect("commits");
	assert_eq!(committed.parts, 0);
	let revision = committed.revision.expect("a commit");
	devices.write(LAPTOP, "notes.md", b"four\n");
	pass(&mut devices, LAPTOP);
	devices.sync_all();
	devices.update(DESK);
	for device in [LAPTOP, DESK] {
		assert_eq!(devices.read(device, "notes.md"), "four\n");
		let library = &devices.libraries[device];
		let log = library
			.folder_log(library.personal_space(), devices.folder, None)
			.expect("reads");
		let named = log.iter().find(|entry| entry.revision == Some(revision));
		assert_eq!(named.expect("listed").message.as_deref(), Some("Third"));
	}
	devices.restore(DESK, "notes.md", FolderPoint::Revision(revision));
	assert_eq!(devices.read(DESK, "notes.md"), "three\n");
}

#[test]
fn what_programs_write_for_a_while_is_not_recorded() {
	let files: [(&str, &[u8]); 2] = [("notes.md", b"one\n"), ("kept.tmp", b"kept\n")];
	let mut devices = live("in step, passing", 2, &[LAPTOP], &files);
	let passing = [
		".DS_Store",
		".notes.md.swp",
		".~lock.Report.odt#",
		"Desktop.ini",
		"Film.mkv.crdownload",
		"~$Report.docx",
	];
	for path in passing {
		devices.write(LAPTOP, path, path.as_bytes());
	}
	devices.write(LAPTOP, "real.txt", b"real\n");
	// One that a commit took stays recorded, and so do its edits.
	devices.write(LAPTOP, "kept.tmp", b"edited\n");
	let recorded = pass(&mut devices, LAPTOP).recorded;
	let paths: Vec<&str> = recorded.iter().map(|change| change.path.as_str()).collect();
	assert_eq!(paths, ["kept.tmp", "real.txt"]);
	devices.assert_clean(LAPTOP);
	let library = &devices.libraries[LAPTOP];
	let status = library
		.place_status_ignored(library.personal_space(), devices.folder)
		.expect("status");
	assert_eq!(status.ignored, passing);
	// It is recorded once it has its own name, and one that is renamed to such a name stays.
	devices.rename(LAPTOP, "Film.mkv.crdownload", "Film.mkv");
	devices.rename(LAPTOP, "notes.md", "notes.md.tmp");
	let recorded = pass(&mut devices, LAPTOP).recorded;
	let from = "notes.md".to_owned();
	let change = |path: &str, change| nibkeep_node::PlaceChange {
		path: path.to_owned(),
		change,
	};
	assert_eq!(
		recorded,
		[
			change("Film.mkv", Change::New),
			change("notes.md.tmp", Change::Moved { from }),
		]
	);
	devices.sync_all();
	devices.update(DESK);
	assert_eq!(
		devices.files(DESK),
		["Film.mkv", "kept.tmp", "notes.md.tmp", "real.txt"]
	);
}

#[test]
fn a_pull_in_a_live_place_leaves_no_conflict() {
	let mut devices = live("in step, pull", 2, &[LAPTOP], &[("notes.md", b"one\n")]);
	devices.edit(DESK, "notes.md", b"the desk's\n");
	devices.write(LAPTOP, "notes.md", b"the laptop's\n");
	devices.sync_all();
	let updated = devices.update(LAPTOP);
	assert_empty!(updated.conflicts);
	assert_eq!(devices.read(LAPTOP, "notes.md"), "the laptop's\n");
	settle_all(&mut devices, &[LAPTOP]);
	assert_eq!(devices.files(LAPTOP).len(), 2);
	assert_eq!(devices.update(LAPTOP), nibkeep_node::Updated::default());
}

#[test]
fn a_place_whose_drive_is_away_records_no_deletion() {
	let mut devices = live("in step, away", 1, &[LAPTOP], &[("notes.md", b"one\n")]);
	devices.delete(LAPTOP, "notes.md");
	let kept = try_pass(&mut devices, LAPTOP);
	assert!(matches!(kept, Err(NodeError::PlaceEmptied(_))), "{kept:?}");
	assert_eq!(devices.tree_paths(LAPTOP), ["notes.md"]);
}

#[test]
fn a_place_by_commits_is_not_kept_in_step() {
	let mut devices = Devices::new("in step, by commits", 1, &[("notes.md", b"one\n")]);
	devices.write(LAPTOP, "notes.md", b"two\n");
	let kept = try_pass(&mut devices, LAPTOP);
	assert!(matches!(kept, Err(NodeError::PlaceNotLive(_))), "{kept:?}");
	assert_eq!(
		devices.status(LAPTOP).changes,
		[change("notes.md", Change::Edited)]
	);
}

#[test]
fn a_secret_file_waits_for_the_secrets() {
	let mut devices = Devices::with_secrets("in step, secret", 1, &[("a.txt", b"a\n")]);
	set_live(&mut devices, LAPTOP);
	devices.reopen(LAPTOP);
	devices.write(LAPTOP, ".env", b"KEY=1\n");
	devices.write(LAPTOP, "a.txt", b"a, edited\n");
	let kept = try_pass(&mut devices, LAPTOP).expect("keeps in step");
	assert_eq!(kept.recorded, [change("a.txt", Change::Edited)]);
	assert_eq!(kept.waiting.len(), 1);
	assert_eq!(kept.waiting[0].0, ".env");
	let secrets = nibkeep_node::Unlocker::Passphrase("tr0ub4dor");
	devices.libraries[LAPTOP]
		.unlock_secrets(&secrets)
		.expect("unlocks");
	assert_eq!(
		pass(&mut devices, LAPTOP).recorded,
		[change(".env", Change::New)]
	);
	devices.assert_clean(LAPTOP);
}

/// Whether some version of some file of the folder held a text, as a device has it.
fn was_held(devices: &Devices, device: usize, texts: &BTreeSet<String>) -> BTreeSet<String> {
	let library = &devices.libraries[device];
	let personal = library.personal_space();
	(texts.iter())
		.filter(|text| {
			let content = Hash::of(text.as_bytes());
			library
				.file_content(personal, &content, 1_000)
				.is_ok_and(|read| read.as_deref() == Some(text.as_bytes()))
		})
		.cloned()
		.collect()
}

#[test]
fn devices_that_save_at_random_end_alike_and_lose_no_text() {
	saves_at_random(0..2, &[LAPTOP, DESK, THIRD]);
}

#[test]
fn more_devices_that_save_at_random_end_alike_and_lose_no_text() {
	saves_at_random(2..4, &[LAPTOP, DESK, THIRD]);
}

#[test]
fn devices_with_places_of_both_modes_end_alike_and_lose_no_text() {
	saves_at_random(4..5, &[LAPTOP, DESK]);
}

#[test]
fn more_devices_with_places_of_both_modes_end_alike_and_lose_no_text() {
	saves_at_random(5..6, &[LAPTOP, DESK]);
}

#[test]
fn paced_devices_that_save_at_random_end_alike_and_lose_no_text() {
	paced_saves_at_random(0..2);
}

#[test]
fn more_paced_devices_that_save_at_random_end_alike_and_lose_no_text() {
	paced_saves_at_random(2..4);
}

/// Records what a device's place holds, and takes in what arrived: by a pass where it is live,
/// and else as a person does, who commits, pulls, and keeps their own side of each conflict.
/// Returns whether what was there was recorded as it was.
fn round(devices: &mut Devices, device: usize, live: &[usize]) -> bool {
	if live.contains(&device) {
		pass(devices, device);
		return true;
	}
	let recorded = match devices.try_commit(device, &Commit::new(None)) {
		Ok(_) => true,
		Err(NodeError::PlaceStale(_) | NodeError::PlaceUnsettled(_)) => false,
		Err(error) => panic!("commits: {error}"),
	};
	// Settling one conflict may show the next.
	for _ in 0..8 {
		devices.update(device);
		for (path, _, settled) in devices.conflicts(device) {
			if !settled {
				(devices.resolve(device, &path, Resolution::Mine)).expect("resolves");
			}
		}
		match devices.try_commit(device, &Commit::new(None)) {
			Ok(_) if devices.status(device).behind.is_empty() => return recorded,
			Ok(_) | Err(NodeError::PlaceStale(_) | NodeError::PlaceUnsettled(_)) => {}
			Err(error) => panic!("commits: {error}"),
		}
	}
	panic!("{device} settles");
}

/// Has three devices, of which these are `live` and the others by commits, save, move, delete
/// and sync at random, once for each of `seeds`, and checks that they end alike, with no text
/// lost.
fn saves_at_random(seeds: std::ops::Range<u32>, live_ones: &[usize]) {
	for seed in seeds {
		let name = format!("in step at random {seed}");
		let all = [LAPTOP, DESK, THIRD];
		let mut devices = live(
			&name,
			3,
			live_ones,
			&[
				("a.md", b"one\n\ntwo\n\nthree\n"),
				("in/b.md", b"b\n"),
				("stays", b""),
			],
		);
		let mut random = TestRng::new(&name);
		let mut pick = |below: usize| {
			let mut bytes = [0; 4];
			nibkeep_crypto::rand_core::Rng::fill_bytes(&mut random, &mut bytes);
			usize::try_from(u32::from_le_bytes(bytes)).expect("fits") % below
		};
		let mut saved = BTreeSet::new();
		for step in 0..40 {
			let device = all[pick(3)];
			let mut files: Vec<String> = held(&devices, device).into_keys().collect();
			// A folder that holds nothing at all is taken for a drive that is away.
			files.retain(|path| path != "stays");
			match (pick(10), files.is_empty()) {
				(0..4, false) => {
					let path = &files[pick(files.len())];
					let mut lines: Vec<String> = (devices.read(device, path).split("\n\n"))
						.map(str::to_owned)
						.collect();
					let line = pick(lines.len());
					lines[line] = format!("said in step {step}");
					let text = lines.join("\n\n");
					devices.write(device, path, text.as_bytes());
					if round(&mut devices, device, live_ones) {
						saved.insert(text);
					}
				}
				(4, false) => {
					let path = &files[pick(files.len())];
					let to = ["a.md", "c.md", "in/c.md", "out/a.md"][pick(4)];
					if !devices.holds(device, to) {
						devices.rename(device, path, to);
					}
				}
				(5, false) => devices.delete(device, &files[pick(files.len())]),
				(6, _) => {
					let path = ["a.md", "d.md", "in/d.md"][pick(3)];
					let text = format!("made in step {step}\n");
					devices.write(device, path, text.as_bytes());
					if round(&mut devices, device, live_ones) {
						saved.insert(text);
					}
				}
				(7, _) => {
					let (one, other) = [(0, 1), (0, 2), (1, 2)][pick(3)];
					devices.sync(one, other);
				}
				_ => {
					round(&mut devices, device, live_ones);
				}
			}
		}
		for _ in 0..3 {
			for device in all {
				round(&mut devices, device, live_ones);
			}
			devices.sync_all();
		}
		settle_all(&mut devices, live_ones);
		if !live_ones.contains(&THIRD) {
			devices.update(THIRD);
			devices.assert_clean(THIRD);
		}
		let files = held(&devices, LAPTOP);
		for device in [DESK, THIRD] {
			assert_eq!(held(&devices, device), files, "{name}");
		}
		assert_eq!(was_held(&devices, LAPTOP, &saved), saved, "{name}");
	}
}

#[test]
fn a_save_of_a_text_from_before_several_arrivals_merges_with_them_all() {
	let both = [LAPTOP, DESK];
	let texts = [
		"one\n\ntwo\n\nthree\n\nfour\n",
		"one\n\ntwo, by the desk\n\nthree\n\nfour\n",
		"one\n\ntwo, by the desk\n\nthree, by the desk\n\nfour\n",
	];
	for (which, saved) in [
		"one, by the laptop\n\ntwo\n\nthree\n\nfour\n",
		"one, by the laptop\n\ntwo, by the desk\n\nthree\n\nfour\n",
	]
	.into_iter()
	.enumerate()
	{
		let name = format!("in step, before several {which}");
		let mut devices = live(&name, 2, &both, &[("notes.md", texts[0].as_bytes())]);
		for text in &texts[1..] {
			devices.write(DESK, "notes.md", text.as_bytes());
			pass(&mut devices, DESK);
			devices.sync_all();
			pass(&mut devices, LAPTOP);
			assert_eq!(devices.read(LAPTOP, "notes.md"), *text);
		}
		devices.write(LAPTOP, "notes.md", saved.as_bytes());
		pass(&mut devices, LAPTOP);
		let all = "one, by the laptop\n\ntwo, by the desk\n\nthree, by the desk\n\nfour\n";
		assert_eq!(devices.read(LAPTOP, "notes.md"), all, "from text {which}");
		settle_all(&mut devices, &both);
		assert_eq!(devices.read(DESK, "notes.md"), all);
	}
}

#[test]
fn a_version_that_was_restored_stays() {
	let both = [LAPTOP, DESK];
	let mut devices = live("in step, restored", 2, &both, &[("notes.md", WAS)]);
	let revision = devices
		.try_commit(LAPTOP, &Commit::new(Some("As it was")))
		.expect("commits")
		.revision
		.expect("a commit");
	devices.sync_all();
	devices.write(DESK, "notes.md", THERE);
	pass(&mut devices, DESK);
	devices.sync_all();
	pass(&mut devices, LAPTOP);
	assert_eq!(devices.read(LAPTOP, "notes.md").as_bytes(), THERE);
	// No editor held the older text: the person asked for it.
	devices.restore(LAPTOP, "notes.md", FolderPoint::Revision(revision));
	pass(&mut devices, LAPTOP);
	assert_eq!(devices.read(LAPTOP, "notes.md").as_bytes(), WAS);
	settle_all(&mut devices, &both);
	assert_eq!(devices.read(DESK, "notes.md").as_bytes(), WAS);
}

#[test]
fn a_place_by_commits_gets_the_names_that_a_live_one_gives() {
	for first in [LAPTOP, DESK] {
		let name = format!("in step, names, {first} first");
		let mut devices = live(&name, 2, &[DESK], &[("a.txt", b"a\n")]);
		devices.write(LAPTOP, "plan.txt", b"the laptop's\n");
		devices.write(DESK, "plan.txt", b"the desk's\n");
		for device in [first, 1 - first] {
			if device == LAPTOP {
				devices.commit(LAPTOP);
			} else {
				pass(&mut devices, DESK);
			}
		}
		devices.sync_all();
		assert_eq!(devices.update(LAPTOP).conflicts, ["plan.txt"]);
		assert_eq!(pass(&mut devices, DESK).renamed.len(), 1);
		devices.sync_all();
		let updated = devices.update(LAPTOP);
		assert_empty!(updated.conflicts);
		assert_empty!(updated.unsettled);
		assert_empty!(devices.conflicts(LAPTOP));
		let files = held(&devices, LAPTOP);
		let texts = ["the laptop's\n", "the desk's\n"];
		// The one recorded first keeps its name.
		assert_eq!(files["plan.txt"], texts[first]);
		assert_eq!(files["plan (2).txt"], texts[1 - first]);
		settle_all(&mut devices, &[DESK]);
		assert_eq!(held(&devices, DESK), files);
		devices.assert_clean(LAPTOP);
	}
}

#[test]
fn a_conflict_that_the_person_began_to_settle_waits_for_them() {
	let mut devices = live("in step, begun", 2, &[DESK], &[("a.txt", b"a\n")]);
	devices.write(LAPTOP, "plan.txt", b"the laptop's\n");
	devices.commit(LAPTOP);
	devices.write(DESK, "plan.txt", b"the desk's\n");
	pass(&mut devices, DESK);
	devices.sync_all();
	assert_eq!(devices.update(LAPTOP).conflicts, ["plan.txt"]);
	devices.write(LAPTOP, "plan.txt", b"both, by the person\n");
	pass(&mut devices, DESK);
	devices.sync_all();
	assert_eq!(devices.update(LAPTOP).unsettled, ["plan.txt"]);
	assert_eq!(devices.read(LAPTOP, "plan.txt"), "both, by the person\n");
	assert_eq!(devices.read(LAPTOP, "plan (2).txt"), "the desk's\n");
}

#[test]
fn a_file_whose_path_a_folder_has_gets_a_name_of_its_own() {
	let both = [LAPTOP, DESK];
	let mut devices = live("in step, folder", 2, &both, &[("a.txt", b"a\n")]);
	devices.write(LAPTOP, "trip", b"a file\n");
	pass(&mut devices, LAPTOP);
	devices.write(DESK, "trip/plan.txt", b"in a folder\n");
	pass(&mut devices, DESK);
	devices.sync_all();
	assert_eq!(
		pass(&mut devices, DESK).renamed,
		[("trip".to_owned(), "trip (2)".to_owned())]
	);
	devices.sync_all();
	settle_all(&mut devices, &both);
	let files = held(&devices, LAPTOP);
	assert_eq!(files, held(&devices, DESK));
	assert_eq!(files["trip (2)"], "a file\n");
	assert_eq!(files["trip/plan.txt"], "in a folder\n");
}

/// When, in tests of when saves are recorded, a pass is made: some seconds after the start.
fn after(start: Instant, seconds: u64) -> Instant {
	start + Duration::from_secs(seconds)
}

/// One pass of a device's live place at a moment, which records only what is due.
fn paced(devices: &mut Devices, device: usize, paces: &mut Paces, now: Instant) -> KeptInStep {
	keep(devices, device, Keeping::new().paced(paces, now))
}

/// A paced pass that takes what the folders list of the files, where they do.
fn glance(devices: &mut Devices, device: usize, paces: &mut Paces, now: Instant) -> KeptInStep {
	keep(devices, device, Keeping::new().paced(paces, now).glancing())
}

/// A pass of a device's live place that leaves nothing waiting.
fn keep(devices: &mut Devices, device: usize, keeping: Keeping<'_>) -> KeptInStep {
	let at = devices.tick();
	let library = &mut devices.libraries[device];
	let personal = library.personal_space();
	let kept = library
		.keep_in_step(personal, devices.folder, keeping, at, &mut devices.rng)
		.expect("keeps in step");
	assert_empty!(kept.waiting);
	kept
}

#[test]
fn a_save_is_recorded_once_the_file_rests_and_then_at_growing_gaps() {
	let mut devices = live("in step, paced", 1, &[LAPTOP], &[("notes.md", b"0\n")]);
	let (mut paces, start) = (Paces::new(), Instant::now());
	let kept = paced(&mut devices, LAPTOP, &mut paces, start);
	assert_eq!(kept, KeptInStep::default());
	assert_eq!(paces.next_look(), None);
	let edited = [change("notes.md", Change::Edited)];
	// When it is saved, or only looked at, and whether that records it.
	for (second, saves, records) in [
		(10, true, false),
		(11, false, false),
		(12, false, true),
		(20, true, false),
		(41, true, false),
		// The first gap is over since 42, but the file was saved just now.
		(42, false, false),
		(43, false, true),
		(44, false, false),
	] {
		if saves {
			let text = format!("saved at {second}\n");
			devices.write(LAPTOP, "notes.md", text.as_bytes());
		}
		let kept = paced(&mut devices, LAPTOP, &mut paces, after(start, second));
		if records {
			assert_eq!(kept.recorded, edited, "at {second}");
			assert_empty!(kept.resting);
			assert_eq!(paces.next_look(), None);
		} else {
			assert_empty!(kept.recorded, "at {second}");
			let rests = second < 43;
			assert_eq!(kept.resting.is_empty(), !rests, "at {second}");
			assert_eq!(paces.next_look().is_some(), rests);
		}
	}
	devices.assert_clean(LAPTOP);
}

#[test]
fn nothing_is_written_over_a_file_that_is_still_being_saved() {
	let both = [LAPTOP, DESK];
	let mut devices = live(
		"in step, still saved",
		2,
		&both,
		&[("notes.md", WAS), ("other.md", b"other\n")],
	);
	devices.write(DESK, "notes.md", THERE);
	devices.write(DESK, "other.md", b"other, by the desk\n");
	pass(&mut devices, DESK);
	devices.sync_all();
	let saved = b"one\n\ntwo\n\nthree, by the laptop\n";
	devices.write(LAPTOP, "notes.md", saved);
	let (mut paces, start) = (Paces::new(), Instant::now());
	let kept = paced(&mut devices, LAPTOP, &mut paces, start);
	assert_eq!(kept.resting, ["notes.md"]);
	assert_empty!(kept.updated.kept);
	assert_eq!(
		kept.updated.written,
		["other.md"],
		"what rests holds up no other"
	);
	assert_eq!(devices.read(LAPTOP, "notes.md").as_bytes(), saved);
	let kept = paced(&mut devices, LAPTOP, &mut paces, after(start, 2));
	assert_eq!(kept.recorded, [change("notes.md", Change::Edited)]);
	let merged = "one\n\ntwo, by the desk\n\nthree, by the laptop\n";
	assert_eq!(devices.read(LAPTOP, "notes.md"), merged);
	settle_all(&mut devices, &both);
	assert_eq!(devices.read(DESK, "notes.md"), merged);
}

#[test]
fn a_program_that_saves_by_replacing_the_file_makes_one_edit() {
	let mut devices = live("in step, replaced", 1, &[LAPTOP], &[("notes.md", b"0\n")]);
	let file = devices.entity(LAPTOP, "notes.md");
	let (mut paces, start) = (Paces::new(), Instant::now());
	// As many editors do: a new file beside it, the old one out of the way, and the new one
	// in its place, each step seen by a pass.
	devices.write(LAPTOP, "notes.md~new", b"1\n");
	let mut resting = paced(&mut devices, LAPTOP, &mut paces, start).resting;
	assert_eq!(resting, ["notes.md~new"]);
	devices.rename(LAPTOP, "notes.md", "notes.md~old");
	resting = paced(&mut devices, LAPTOP, &mut paces, after(start, 1)).resting;
	assert_eq!(resting, ["notes.md", "notes.md~new", "notes.md~old"]);
	devices.rename(LAPTOP, "notes.md~new", "notes.md");
	devices.delete(LAPTOP, "notes.md~old");
	let mut recorded = Vec::new();
	for second in 2..8 {
		let at = after(start, second);
		recorded.extend(paced(&mut devices, LAPTOP, &mut paces, at).recorded);
	}
	assert_eq!(recorded, [change("notes.md", Change::Edited)]);
	assert_eq!(devices.entity(LAPTOP, "notes.md"), file);
	devices.assert_clean(LAPTOP);
}

#[test]
fn deletions_moves_and_folders_rest_too() {
	if !common::FILES_HAVE_NUMBERS {
		return;
	}
	let mut devices = live(
		"in step, resting folders",
		1,
		&[LAPTOP],
		&[
			("a.md", b"a\n"),
			("b.md", b"b\n"),
			("gone/c.md", b"c\n"),
			("d.md", b"d\n"),
		],
	);
	let moving = devices.entity(LAPTOP, "b.md");
	let (mut paces, start) = (Paces::new(), Instant::now());
	devices.delete(LAPTOP, "a.md");
	devices.write(LAPTOP, "new/e.md", b"e\n");
	fs::create_dir(devices.roots[LAPTOP].join("bare")).expect("makes the folder");
	devices.rename(LAPTOP, "b.md", "new/b.md");
	fs::remove_dir_all(devices.roots[LAPTOP].join("gone")).expect("deletes the folder");
	let kept = paced(&mut devices, LAPTOP, &mut paces, start);
	assert_empty!(kept.recorded);
	assert_eq!(
		kept.resting,
		[
			"a.md",
			"b.md",
			"bare/",
			"gone/",
			"gone/c.md",
			"new/b.md",
			"new/e.md"
		]
	);
	// One put back is no change.
	devices.write(LAPTOP, "a.md", b"a\n");
	// And one moved that is saved on and on is not taken for deleted meanwhile.
	devices.write(LAPTOP, "new/b.md", b"b, saved\n");
	let kept = paced(&mut devices, LAPTOP, &mut paces, after(start, 2));
	assert_eq!(
		kept.recorded,
		[
			change("bare/", Change::New),
			change("gone/c.md", Change::Deleted),
			change("new/e.md", Change::New),
		]
	);
	assert_eq!(kept.resting, ["a.md", "b.md", "new/b.md"]);
	let kept = paced(&mut devices, LAPTOP, &mut paces, after(start, 4));
	assert_eq!(kept.recorded[0], moved("b.md", "new/b.md"));
	assert_empty!(kept.resting);
	assert_eq!(devices.entity(LAPTOP, "new/b.md"), moving);
	paced(&mut devices, LAPTOP, &mut paces, after(start, 60));
	assert_eq!(paces.next_look(), None);
	devices.assert_clean(LAPTOP);
}

#[cfg(windows)]
#[test]
fn a_file_that_a_program_keeps_open_waits_until_it_is_closed_or_a_day_is_over() {
	use std::io::Write as _;

	let mut devices = live("in step, open", 1, &[LAPTOP], &[("a.md", b"a\n")]);
	let (mut paces, start) = (Paces::new(), Instant::now());
	let mut open = fs::File::create(devices.roots[LAPTOP].join("video.mp4")).expect("makes");
	open.write_all(b"the first half").expect("writes");
	for second in [0, 2, 60, 3_600] {
		let kept = paced(&mut devices, LAPTOP, &mut paces, after(start, second));
		assert_empty!(kept.recorded, "at {second}");
		assert_eq!(kept.resting, ["video.mp4"]);
		let next = paces.next_look().expect("still to record");
		assert!(next > after(start, second));
		assert!(next <= after(start, second + 600));
	}
	open.write_all(b", and the second").expect("writes");
	drop(open);
	let at = after(start, 3_610);
	assert_empty!(paced(&mut devices, LAPTOP, &mut paces, at).recorded);
	let new = [change("video.mp4", Change::New)];
	let at = after(start, 3_612);
	assert_eq!(paced(&mut devices, LAPTOP, &mut paces, at).recorded, new);
	// A log that a program keeps open is recorded once a day, as it is then.
	let path = devices.roots[LAPTOP].join("a.md");
	let mut log = fs::OpenOptions::new()
		.append(true)
		.open(path)
		.expect("opens");
	log.write_all(b"a line\n").expect("writes");
	let begun = 4_000;
	for (hours, records) in [(0, false), (23, false), (24, true), (25, false)] {
		let at = after(start, begun + hours * 3_600);
		let recorded = paced(&mut devices, LAPTOP, &mut paces, at).recorded;
		assert_eq!(recorded.len(), usize::from(records), "after {hours} hours");
	}
	assert_eq!(devices.read(LAPTOP, "a.md"), "a\na line\n");
}

/// Has three devices with live places save, move, delete and sync at random, as
/// [`saves_at_random`] does, with passes that record only what is due by a clock that goes on
/// some seconds each time, and checks that they end alike, with no text lost that rested.
fn paced_saves_at_random(seeds: std::ops::Range<u32>) {
	for seed in seeds {
		let name = format!("in step at random, paced {seed}");
		let all = [LAPTOP, DESK, THIRD];
		let mut devices = live(
			&name,
			3,
			&all,
			&[
				("a.md", b"one\n\ntwo\n\nthree\n"),
				("in/b.md", b"b\n"),
				("stays", b""),
			],
		);
		let mut random = TestRng::new(&name);
		let mut pick = |below: usize| {
			let mut bytes = [0; 4];
			nibkeep_crypto::rand_core::Rng::fill_bytes(&mut random, &mut bytes);
			usize::try_from(u32::from_le_bytes(bytes)).expect("fits") % below
		};
		let mut paces = all.map(|_| Paces::new());
		let mut now = Instant::now();
		let mut saved = BTreeSet::new();
		// Every file as it is when it is recorded stays in the history.
		let mut round = |devices: &mut Devices, device: usize, now: Instant| {
			let was = held(devices, device);
			let pass = if device == THIRD { glance } else { paced };
			let kept = pass(devices, device, &mut paces[device], now);
			for recorded in &kept.recorded {
				if matches!(recorded.change, Change::New | Change::Edited) {
					saved.extend(was.get(&recorded.path).cloned());
				}
			}
			for path in &kept.resting {
				assert_eq!(
					held(devices, device).get(path),
					was.get(path),
					"{name}: {path} is being saved"
				);
			}
		};
		for step in 0..50 {
			now += Duration::from_millis([200, 1_000, 3_000, 40_000][pick(4)]);
			let device = all[pick(3)];
			let mut files: Vec<String> = held(&devices, device).into_keys().collect();
			files.retain(|path| path != "stays");
			match (pick(10), files.is_empty()) {
				(0..4, false) => {
					let path = &files[pick(files.len())];
					let text = devices.read(device, path);
					let mut lines: Vec<&str> = text.split("\n\n").collect();
					let said = format!("said in step {step}");
					let line = pick(lines.len());
					lines[line] = &said;
					devices.write(device, path, lines.join("\n\n").as_bytes());
				}
				(4, false) => {
					let path = &files[pick(files.len())];
					let to = ["a.md", "c.md", "in/c.md", "out/a.md"][pick(4)];
					if !devices.holds(device, to) {
						devices.rename(device, path, to);
					}
				}
				(5, false) => devices.delete(device, &files[pick(files.len())]),
				(6, _) => {
					let path = ["a.md", "d.md", "in/d.md"][pick(3)];
					let text = format!("made in step {step}\n");
					devices.write(device, path, text.as_bytes());
				}
				(7, _) => {
					let (one, other) = [(0, 1), (0, 2), (1, 2)][pick(3)];
					devices.sync(one, other);
				}
				_ => {}
			}
			round(&mut devices, device, now);
		}
		for _ in 0..6 {
			now += Duration::from_mins(20);
			for device in all {
				round(&mut devices, device, now);
				now += Duration::from_secs(3);
				round(&mut devices, device, now);
			}
			devices.sync_all();
		}
		for device in all {
			round(&mut devices, device, now);
			devices.assert_clean(device);
		}
		for paces in &paces {
			assert_eq!(paces.next_look(), None, "{name}");
		}
		let files = held(&devices, LAPTOP);
		for device in [DESK, THIRD] {
			assert_eq!(held(&devices, device), files, "{name}");
		}
		assert_eq!(was_held(&devices, LAPTOP, &saved), saved, "{name}");
	}
}

#[test]
fn a_version_says_when_its_file_was_modified_unless_that_was_just_now() {
	let mut devices = live("in step, modified", 1, &[LAPTOP], &[("a.md", b"a\n")]);
	// The first was written an hour before its commit; `write_at` says so.
	devices.write(LAPTOP, "a.md", b"a, saved just now\n");
	fs::write(devices.roots[LAPTOP].join("a.md"), b"a, saved now\n").expect("writes");
	pass(&mut devices, LAPTOP);
	let old = std::time::UNIX_EPOCH + Duration::from_secs(1_790_000_000);
	fs::write(devices.roots[LAPTOP].join("a.md"), b"a, from long ago\n").expect("writes");
	fs::File::options()
		.write(true)
		.open(devices.roots[LAPTOP].join("a.md"))
		.and_then(|file| file.set_modified(old))
		.expect("ages");
	pass(&mut devices, LAPTOP);
	let library = &devices.libraries[LAPTOP];
	let file = devices.entity(LAPTOP, "a.md");
	let content = nibkeep_std::CONTENT;
	let history = library
		.history(library.personal_space(), file, Some(&content))
		.expect("reads")
		.expect("a file");
	let modified: Vec<Option<String>> = (history.fields[0].values.iter())
		.map(|value| value.modified.as_ref().map(ToString::to_string))
		.collect();
	assert_eq!(modified.len(), 3);
	assert!(modified[0].is_some());
	assert_eq!(
		modified[1..],
		[None, Some("2026-09-21T14:13:20Z".to_owned())]
	);
}

#[test]
fn what_is_still_being_saved_moves_once_it_rests() {
	let both = [LAPTOP, DESK];
	let files: [(&str, &[u8]); 3] = [("a.md", b"a\n"), ("in/b.md", b"b\n"), ("in/c.md", b"c\n")];
	let mut devices = live("in step, moved and saved", 2, &both, &files);
	devices.rename(DESK, "a.md", "b.md");
	devices.rename(DESK, "in", "out");
	pass(&mut devices, DESK);
	devices.sync_all();
	devices.write(LAPTOP, "a.md", b"a, saved\n");
	devices.write(LAPTOP, "in/b.md", b"b, saved\n");
	let (mut paces, start) = (Paces::new(), Instant::now());
	let kept = paced(&mut devices, LAPTOP, &mut paces, start);
	assert_eq!(kept.resting, ["a.md", "in/b.md"]);
	assert_empty!(kept.updated.moved);
	assert_eq!(devices.read(LAPTOP, "a.md"), "a, saved\n");
	assert_eq!(devices.read(LAPTOP, "in/b.md"), "b, saved\n");
	assert_eq!(devices.read(LAPTOP, "in/c.md"), "c\n");
	paced(&mut devices, LAPTOP, &mut paces, after(start, 2));
	assert!(!devices.holds(LAPTOP, "a.md"));
	assert_eq!(devices.read(LAPTOP, "b.md"), "a, saved\n");
	assert_eq!(devices.read(LAPTOP, "out/b.md"), "b, saved\n");
	settle_all(&mut devices, &both);
	assert_eq!(devices.read(DESK, "b.md"), "a, saved\n");
	assert_eq!(devices.read(DESK, "out/b.md"), "b, saved\n");
}

#[test]
fn passes_with_one_memory_see_what_changed_since_the_last() {
	let files: [(&str, &[u8]); 3] = [("a.md", b"a\n"), ("b.md", b"b\n"), ("in/c.md", b"c\n")];
	let mut devices = live("in step, remembering", 2, &[LAPTOP, DESK], &files);
	let (mut paces, start) = (Paces::new(), Instant::now());
	let mut second = 0;
	let mut look = |devices: &mut Devices| {
		second += 60;
		let mut kept = glance(devices, LAPTOP, &mut paces, after(start, second));
		if !kept.resting.is_empty() {
			assert_empty!(kept.recorded);
			kept = glance(devices, LAPTOP, &mut paces, after(start, second + 2));
		}
		kept
	};
	assert_eq!(look(&mut devices), KeptInStep::default());
	assert_eq!(look(&mut devices), KeptInStep::default());
	// What is saved here: in a file of the same size, in a new one, and by a deletion.
	devices.write(LAPTOP, "a.md", b"A\n");
	assert_eq!(
		look(&mut devices).recorded,
		[change("a.md", Change::Edited)]
	);
	devices.write(LAPTOP, "in/d.md", b"d\n");
	assert_eq!(
		look(&mut devices).recorded,
		[change("in/d.md", Change::New)]
	);
	devices.delete(LAPTOP, "b.md");
	assert_eq!(
		look(&mut devices).recorded,
		[change("b.md", Change::Deleted)]
	);
	assert_eq!(look(&mut devices), KeptInStep::default());
	// What another device recorded.
	settle_all(&mut devices, &[DESK]);
	devices.write(DESK, "in/c.md", b"c, on the desk\n");
	pass(&mut devices, DESK);
	assert_eq!(look(&mut devices), KeptInStep::default());
	devices.sync_all();
	assert_eq!(look(&mut devices).updated.written, ["in/c.md"]);
	assert_eq!(look(&mut devices), KeptInStep::default());
	// What another program on this device recorded in the space, which this one was not told of.
	devices.write(LAPTOP, "e.md", b"e\n");
	devices.with_another_program(LAPTOP, |devices| {
		let recorded = pass(devices, LAPTOP).recorded;
		assert_eq!(recorded, [change("e.md", Change::New)]);
	});
	assert_eq!(look(&mut devices), KeptInStep::default());
	devices.write(LAPTOP, "e.md", b"E\n");
	assert_eq!(
		look(&mut devices).recorded,
		[change("e.md", Change::Edited)]
	);
}

#[test]
fn a_pass_whose_time_is_over_leaves_the_rest_to_the_next() {
	let both = [LAPTOP, DESK];
	let mut devices = live("in step, for a while", 2, &both, &[("stays", b"")]);
	let names: Vec<String> = (0..5).map(|which| format!("in/{which}.md")).collect();
	for name in &names {
		devices.write(LAPTOP, name, name.as_bytes());
	}
	let for_no_time = |devices: &mut Devices, device: usize, stop: &dyn Fn() -> bool| {
		let at = devices.tick();
		let library = &mut devices.libraries[device];
		let personal = library.personal_space();
		let keeping = Keeping::new().for_at_most(Duration::ZERO, stop);
		library
			.keep_in_step(personal, devices.folder, keeping, at, &mut devices.rng)
			.expect("keeps in step")
	};
	// Each pass records one file, however short its time.
	for (which, name) in names.iter().enumerate() {
		let kept = for_no_time(&mut devices, LAPTOP, &|| false);
		assert!(kept.unfinished);
		let recorded: Vec<&str> = (kept.recorded.iter().map(|change| &*change.path))
			.filter(|path| !path.ends_with('/'))
			.collect();
		assert_eq!(recorded, [name], "pass {which}");
	}
	assert_eq!(pass(&mut devices, LAPTOP), KeptInStep::default());
	devices.sync_all();
	// Nothing is begun once the program ends.
	let kept = for_no_time(&mut devices, DESK, &|| true);
	assert!(kept.unfinished);
	assert_eq!(kept.updated.written, ["in/"], "the folder alone");
	// And each writes one.
	let mut all_written = Vec::new();
	for _ in &names {
		let kept = for_no_time(&mut devices, DESK, &|| false);
		assert_eq!(kept.updated.written.len(), 1, "{kept:?}");
		all_written.extend(kept.updated.written);
	}
	all_written.sort();
	assert_eq!(all_written, names);
	settle_all(&mut devices, &both);
	// A file that is read as the program ends is not recorded in part.
	devices.write(LAPTOP, "in/0.md", b"0, edited\n");
	let kept = for_no_time(&mut devices, LAPTOP, &|| true);
	assert_empty!(kept.recorded);
	assert_eq!(
		pass(&mut devices, LAPTOP).recorded,
		[change("in/0.md", Change::Edited)]
	);
}

/// How the last pass of a device's live place left it.
fn standing(devices: &Devices, device: usize) -> Option<PlaceStanding> {
	let library = &devices.libraries[device];
	library
		.place_standing(library.personal_space(), devices.folder)
		.expect("reads how the place stands")
}

/// The paths that wait in a place, as its last pass left it.
fn waits(devices: &Devices, device: usize) -> Vec<String> {
	let standing = standing(devices, device).expect("a pass was made");
	assert_eq!(standing.waiting, standing.waits.len());
	standing.waits.into_iter().map(|(path, _)| path).collect()
}

#[test]
fn how_a_live_place_stands_is_known_to_every_program() {
	let mut devices = live(
		"stands",
		1,
		&[LAPTOP],
		&[("a.txt", b"a\n"), ("b.txt", b"b\n")],
	);
	assert_eq!(standing(&devices, LAPTOP), None);
	devices.with_another_program(LAPTOP, |devices| {
		pass(devices, LAPTOP);
	});
	assert_eq!(standing(&devices, LAPTOP), Some(PlaceStanding::default()));

	// A save that is not due yet.
	let mut paces = Paces::new();
	let start = Instant::now();
	paced(&mut devices, LAPTOP, &mut paces, start);
	devices.write(LAPTOP, "a.txt", b"a\nsaved\n");
	let kept = paced(&mut devices, LAPTOP, &mut paces, after(start, 1));
	assert_eq!(kept.resting, ["a.txt"]);
	let resting = standing(&devices, LAPTOP).expect("a pass was made");
	assert!(resting.goes_on && resting.failed.is_none() && resting.waiting == 0);
	paced(&mut devices, LAPTOP, &mut paces, after(start, 60));
	assert_eq!(standing(&devices, LAPTOP), Some(PlaceStanding::default()));

	// A pass that failed, and one that went well after it.
	let away = new_folder("stands, away");
	fs::rename(&devices.roots[LAPTOP], &away).expect("moves the folder");
	try_pass(&mut devices, LAPTOP).expect_err("the folder is gone");
	let failed = standing(&devices, LAPTOP).expect("a pass was made");
	assert!(failed.failed.is_some(), "{failed:?}");
	fs::rename(&away, &devices.roots[LAPTOP]).expect("moves it back");
	pass(&mut devices, LAPTOP);
	assert_eq!(standing(&devices, LAPTOP), Some(PlaceStanding::default()));

	// A place by commits stands as its commits and pulls left it.
	let at = devices.tick();
	let folder = devices.folder;
	let library = &mut devices.libraries[LAPTOP];
	let personal = library.personal_space();
	library
		.set_place_mode(personal, folder, PlaceMode::Commits, at, &mut devices.rng)
		.expect("sets it");
	assert_eq!(standing(&devices, LAPTOP), None);
	set_live(&mut devices, LAPTOP);
	assert_eq!(standing(&devices, LAPTOP), None);
}

#[test]
fn what_a_place_cannot_hold_waits_in_every_pass_until_it_can() {
	let mut devices = live("stands, waits", 2, &[LAPTOP, DESK], &[("a.txt", b"a\n")]);
	devices.write(LAPTOP, "b.txt", b"b\n");
	pass(&mut devices, LAPTOP);
	let b = devices.entity(LAPTOP, "b.txt");
	let rename = |devices: &mut Devices, name: &str| {
		let at = devices.tick();
		let library = &mut devices.libraries[LAPTOP];
		let personal = library.personal_space();
		let edits = vec![Edit::Set(fields::NAME, vec![Value::Name(Name::new(name))])];
		library
			.edit_entity(personal, b, edits, &common::today(), at, &mut devices.rng)
			.expect("renames");
		devices.sync_all();
	};
	rename(&mut devices, "..");
	for _ in 0..3 {
		try_pass(&mut devices, DESK).expect("keeps in step");
		assert_eq!(waits(&devices, DESK), [".."]);
	}
	rename(&mut devices, "c.txt");
	for _ in 0..2 {
		try_pass(&mut devices, DESK).expect("keeps in step");
		assert_empty!(waits(&devices, DESK));
	}
	assert_eq!(devices.read(DESK, "c.txt"), "b\n");
}
