//! A folder that is live on two computers of the person's: what is saved in it on either is
//! soon on the other, with no commit and no pull, while `nib sync --serve` runs on both; and
//! each says what it did.

use std::fs;
use std::time::{Duration, Instant};

use nibkeep_end_to_end::EndToEnd;

use crate::common::{paired, synced};

/// How long a save may take to reach the other computer.
const PATIENCE: Duration = Duration::from_secs(60);

fn wait_until(what: &str, done: impl Fn() -> bool) {
	let started = Instant::now();
	while !done() {
		assert!(started.elapsed() < PATIENCE, "{what}: not in time");
		std::thread::sleep(Duration::from_millis(100));
	}
}

#[test]
#[ignore = "end-to-end: cargo end-to-end"]
fn what_is_saved_in_a_live_folder_is_soon_on_the_other_computer() {
	let test = EndToEnd::new("live folders");
	let (laptop, desktop) = paired(&test);
	let here = laptop.library().join("notes");
	fs::create_dir(&here).expect("makes a folder");
	fs::write(here.join("plan.md"), "The plan\n").expect("writes");
	laptop.nib(&["init", "notes", "--yes", "--live"]).ok();
	synced(&laptop, &desktop).ok();
	desktop.nib(&["clone", "notes", "--live"]).ok();
	let there = desktop.library().join("notes");

	let mut on_laptop = laptop.start(&["sync", "--serve"]);
	let on_desktop = desktop.start(&["sync", "--serve"]);
	fs::write(here.join("list.md"), "Bread\n").expect("writes");
	on_laptop.wait_for(r"notes: 1 change recorded\.");
	wait_until("the new file on the desktop", || {
		fs::read(there.join("list.md")).is_ok_and(|text| text == b"Bread\n")
	});
	fs::write(there.join("list.md"), "Bread\nMilk\n").expect("writes");
	wait_until("the edit on the laptop", || {
		fs::read(here.join("list.md")).is_ok_and(|text| text == b"Bread\nMilk\n")
	});
	fs::remove_file(here.join("plan.md")).expect("deletes");
	wait_until("the deletion on the desktop", || {
		!there.join("plan.md").exists()
	});
	let _ = on_laptop.kill();
	let _ = on_desktop.kill();
	// Each save is a version, on both.
	for device in [&laptop, &desktop] {
		let listed = device.nib(&["--json", "log", "list.md", "--folder", "notes"]);
		let versions = listed.ok().json();
		assert_eq!(versions.as_array().expect("entries").len(), 2, "{versions}");
	}
}
