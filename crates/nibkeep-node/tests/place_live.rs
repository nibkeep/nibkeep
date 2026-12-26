//! Live folders on several devices: what is saved in one is recorded by itself, and what other
//! devices recorded is written into it by itself ([technical design: live places]).
//!
//! [technical design: live places]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#154-live-places

use std::fs;

use nibkeep_model::Value;
use nibkeep_node::{Dating, Edit, Library, NodeError, PlaceMode, Resolution};
use nibkeep_testkit::assert_empty;

use crate::common::copies::{DESK, Devices, LAPTOP};
use crate::common::this_day;

fn set_mode(devices: &mut Devices, device: usize, mode: PlaceMode) -> Result<(), NodeError> {
	let at = devices.tick();
	let library = &mut devices.libraries[device];
	let personal = library.personal_space();
	library.set_place_mode(personal, devices.folder, mode, at, &mut devices.rng)
}

/// The mode of the folder on a device, by its status and by the list of folders, which agree.
fn mode(devices: &Devices, device: usize) -> PlaceMode {
	let mode = devices.status(device).mode;
	let library = &devices.libraries[device];
	let personal = library.personal_space();
	let listed = library.folders_with_commits(personal).expect("lists");
	let listed = listed.iter().find(|listed| listed.id == devices.folder);
	assert_eq!(listed.expect("the folder").mode, Some(mode));
	let found = library.place_at(personal, &devices.roots[device]);
	let found = found.expect("looks").expect("a place");
	assert_eq!(found.mode, Some(mode));
	mode
}

fn lose_index(library: &Library) {
	fs::remove_file(library.directory().join("places.sqlite")).expect("loses the index");
}

#[test]
fn a_place_is_live_once_it_is_set_so_on_its_device_alone() {
	let mut devices = Devices::new("modes", 2, &[("a.txt", b"a")]);
	for device in [LAPTOP, DESK] {
		assert_eq!(mode(&devices, device), PlaceMode::Commits);
	}
	set_mode(&mut devices, LAPTOP, PlaceMode::Live).expect("sets it live");
	devices.sync_all();
	assert_eq!(mode(&devices, LAPTOP), PlaceMode::Live);
	assert_eq!(mode(&devices, DESK), PlaceMode::Commits);
	devices.reopen(LAPTOP);
	assert_eq!(mode(&devices, LAPTOP), PlaceMode::Live);
	// Once the index is lost, the place's own record says how it is kept.
	lose_index(&devices.libraries[LAPTOP]);
	devices.reopen(LAPTOP);
	assert_eq!(mode(&devices, LAPTOP), PlaceMode::Live);
	set_mode(&mut devices, LAPTOP, PlaceMode::Commits).expect("sets it back");
	assert_eq!(mode(&devices, LAPTOP), PlaceMode::Commits);
	lose_index(&devices.libraries[LAPTOP]);
	assert_eq!(mode(&devices, LAPTOP), PlaceMode::Commits);
}

#[test]
fn setting_the_mode_that_a_place_has_records_nothing() {
	let mut devices = Devices::new("same mode", 1, &[("a.txt", b"a")]);
	set_mode(&mut devices, LAPTOP, PlaceMode::Live).expect("sets it live");
	let changes = |devices: &Devices| {
		let library = &devices.libraries[LAPTOP];
		library.census(library.personal_space()).expect("counts")
	};
	let before = changes(&devices);
	set_mode(&mut devices, LAPTOP, PlaceMode::Live).expect("sets it again");
	assert_eq!(changes(&devices), before);
}

#[test]
fn no_other_replica_makes_a_place_live() {
	let mut devices = Devices::new("mode set elsewhere", 2, &[("a.txt", b"a")]);
	devices.sync_all();
	// The desk, turned against its user, says that the laptop's place is live.
	let laptop = &devices.libraries[LAPTOP];
	let personal = laptop.personal_space();
	let path = Value::Text(devices.roots[LAPTOP].display().to_string());
	let places = laptop.entities(personal, Some(&nibkeep_std::FOLDER_PLACE));
	let place = (places.expect("lists").iter())
		.find(|listed| {
			let view = laptop.entity(personal, listed.id, this_day());
			let view = view.expect("reads").expect("it is there");
			let paths = view.values(&nibkeep_std::PATH);
			paths.iter().any(|value| value.value == path)
		})
		.expect("the laptop's place")
		.id;
	let live = Value::Text("live".to_owned());
	let at = devices.tick();
	devices.libraries[DESK]
		.edit_entity(
			personal,
			place,
			vec![Edit::Set(nibkeep_std::PLACE_MODE, vec![live])],
			&Dating::on(this_day()),
			at,
			&mut devices.rng,
		)
		.expect("the desk says so");
	devices.sync_all();
	assert_eq!(mode(&devices, LAPTOP), PlaceMode::Commits);
	lose_index(&devices.libraries[LAPTOP]);
	assert_eq!(mode(&devices, LAPTOP), PlaceMode::Commits);
	// The laptop's own word replaces it.
	set_mode(&mut devices, LAPTOP, PlaceMode::Live).expect("sets it live");
	lose_index(&devices.libraries[LAPTOP]);
	assert_eq!(mode(&devices, LAPTOP), PlaceMode::Live);
}

#[test]
fn a_place_becomes_live_only_once_its_conflicts_are_settled() {
	let mut devices = Devices::new("mode with conflicts", 2, &[("notes.md", b"one\n")]);
	devices.edit(LAPTOP, "notes.md", b"one, the laptop's\n");
	devices.edit(DESK, "notes.md", b"one, the desk's\n");
	devices.sync_all();
	assert_eq!(devices.update(DESK).conflicts, ["notes.md"]);
	let refused = set_mode(&mut devices, DESK, PlaceMode::Live).expect_err("a conflict waits");
	assert!(
		matches!(&refused, NodeError::PlaceUnsettled(paths) if paths == &["notes.md"]),
		"{refused}"
	);
	assert_eq!(mode(&devices, DESK), PlaceMode::Commits);
	devices
		.resolve(DESK, "notes.md", Resolution::Mine)
		.expect("settles");
	set_mode(&mut devices, DESK, PlaceMode::Live).expect("sets it live");
	assert_empty!(devices.status(DESK).behind);
}
