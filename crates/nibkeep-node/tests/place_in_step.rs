//! Live places kept in step: what is saved in one is recorded by itself, and what other
//! devices recorded is written into it, with nobody asked ([technical design: live places]).
//!
//! [technical design: live places]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#154-live-places

use std::collections::{BTreeMap, BTreeSet};
use std::fs;

use nibkeep_base::Hash;
use nibkeep_node::{
	Change, Commit, FolderPoint, Keeping, KeptInStep, MemberRole, NodeError, PlaceChange,
	PlaceMode, Resolution,
};
use nibkeep_testkit::{TestRng, assert_empty};

use crate::common::copies::{DESK, Devices, LAPTOP, THIRD, new_folder, scratch, write_at};
use crate::common::{self, now};

/// Devices with copies of one folder, of which these are live.
fn live(name: &str, count: usize, live: &[usize], files: &[(&str, &[u8])]) -> Devices {
	let mut devices = Devices::new(name, count, files);
	for &device in live {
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
		&Keeping::new(),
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
	fs::write(root.join("plan.txt"), "Olga's\n").expect("writes");
	fs::write(root.join("list.txt"), "Olga's\n").expect("writes");
	olga.commit_place(space, folder, &Commit::new(None), at + 1_000, &mut rng)
		.expect("commits");
	at = common::sync_rounds(&mut olga, &mut vera, at + 2_000, 2) + 1_000;
	let kept = vera
		.keep_in_step(space, folder, &Keeping::new(), at, &mut rng)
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
