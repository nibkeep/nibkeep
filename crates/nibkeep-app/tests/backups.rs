//! The person's backups: made in a folder and updated at once, updated again, renamed,
//! marked away from home, not found once their drive is pulled out, and removed.

use serde_json::{Value as Json, json};

use std::path::PathBuf;

use crate::fetching::add;
use crate::{ask, folder, made, turn};

/// Makes a library under `name` with two files, and a backup of it in a new folder, named
/// "NibKeep backup", on a drive: the drive's folder, the backup's, and what adding it
/// answered.
fn backed_up(name: &str) -> (PathBuf, PathBuf, Json) {
	made(name);
	let files = folder(&format!("{name}, its files"));
	std::fs::write(files.join("notes.txt"), "Plant the tulips.").expect("writes");
	std::fs::write(files.join("film.mkv"), vec![7; 30_000]).expect("writes");
	add(&files, "notes.txt");
	add(&files, "film.mkv");
	assert_eq!(ask(&json!({"op": "backups"})), json!({"backups": []}));
	let drive = folder(&format!("{name}, a drive"));
	let backup = drive.join("NibKeep backup");
	let added = ask(&json!({"op": "add_backup", "folder": backup}));
	(drive, backup, added)
}

#[test]
fn backups_are_made_updated_renamed_and_marked_away() {
	let _turn = turn();
	// Made in a new folder, named after it, and updated at once.
	let (_, backup, added) = backed_up("backs up");
	assert_eq!(added["update"], 1, "{added}");
	assert!(
		added["written"]["blobs"]
			.as_u64()
			.is_some_and(|blobs| blobs >= 2),
		"{added}"
	);
	assert_eq!(added["on_share"], false, "{added}");
	assert_eq!(added["elsewhere"], json!([]), "{added}");
	let id = added["id"].as_str().expect("an ID").to_owned();
	let listed = ask(&json!({"op": "backups"}));
	let first = &listed["backups"][0];
	assert_eq!(
		(&first["id"], &first["name"], &first["away"]),
		(&json!(id), &json!("NibKeep backup"), &json!(false)),
		"{listed}"
	);
	assert_eq!(
		first["spaces"].as_array().map(Vec::len),
		Some(1),
		"{listed}"
	);
	assert_eq!(first["update"], 1, "{listed}");
	assert!(
		first["held"].as_u64().is_some_and(|held| held >= 2),
		"{listed}"
	);
	assert_eq!(first["damaged"], 0, "{listed}");
	assert!(first["to_check"].is_u64(), "{listed}");
	assert!(first["updated"].is_u64(), "{listed}");
	let found = first["folder"].as_str().expect("a folder");
	assert_eq!(
		std::fs::canonicalize(found).expect("resolves"),
		std::fs::canonicalize(&backup).expect("resolves")
	);
	// Its disk holds copies of the space's files.
	let copies = ask(&json!({"op": "space_copies"}));
	assert!(
		copies["disks"]
			.as_array()
			.expect("disks")
			.iter()
			.any(|disk| disk["backups"] == json!(["NibKeep backup"])),
		"{copies}"
	);
	// A folder that holds something is no place for another; a request names one.
	let taken = ask(&json!({"op": "add_backup", "folder": backup}));
	assert_eq!(taken["kind"], "engine", "{taken}");
	assert_eq!(ask(&json!({"op": "add_backup"}))["kind"], "request");
	// Updated again, nothing more is written.
	let again = ask(&json!({"op": "update_backup", "id": id}));
	assert_eq!(
		(&again["update"], &again["written"]["blobs"]),
		(&json!(2), &json!(0)),
		"{again}"
	);
	// Renamed and kept away from home; what is not given stays.
	assert_eq!(
		ask(&json!({"op": "edit_backup", "id": id, "name": "At the office", "away": true})),
		json!({})
	);
	assert_eq!(ask(&json!({"op": "edit_backup", "id": id})), json!({}));
	let edited = &ask(&json!({"op": "backups"}))["backups"][0];
	assert_eq!(
		(&edited["name"], &edited["away"]),
		(&json!("At the office"), &json!(true)),
		"{edited}"
	);
	assert_eq!(ask(&json!({"op": "lock"})), json!({}));
	assert_eq!(ask(&json!({"op": "backups"}))["kind"], "locked");
}

#[test]
fn backups_that_this_device_does_not_find_are_not_updated_and_are_removed() {
	let _turn = turn();
	let (drive, _, added) = backed_up("backs up elsewhere");
	let id = added["id"].as_str().expect("an ID").to_owned();
	// Its drive pulled out, it is not found, and an update says so.
	let aside = drive.with_file_name("backs up elsewhere, a drive pulled out");
	if aside.exists() {
		std::fs::remove_dir_all(&aside).expect("removes");
	}
	std::fs::rename(&drive, &aside).expect("moves");
	let lost = &ask(&json!({"op": "backups"}))["backups"][0];
	assert_eq!(
		(&lost["folder"], &lost["update"], &lost["held"]),
		(&Json::Null, &Json::Null, &Json::Null),
		"{lost}"
	);
	assert!(lost["updated"].is_u64(), "{lost}");
	assert_eq!(
		ask(&json!({"op": "update_backup", "id": id})),
		json!({
			"error": "This device does not find the backup NibKeep backup: plug in its drive, or connect its share.",
			"kind": "not_here",
		})
	);
	// Removed, its record goes, and its folder stays.
	assert_eq!(ask(&json!({"op": "remove_backup", "id": id})), json!({}));
	assert_eq!(ask(&json!({"op": "backups"})), json!({"backups": []}));
	assert!(aside.join("NibKeep backup").is_dir());
	// A backup that is none is refused.
	for op in ["update_backup", "edit_backup", "remove_backup"] {
		let gone = ask(&json!({"op": op, "id": id}));
		assert_eq!(gone["kind"], "engine", "{op}: {gone}");
		let none = ask(&json!({"op": op, "id": "the attic"}));
		assert_eq!(none["kind"], "request", "{op}: {none}");
	}
	assert_eq!(ask(&json!({"op": "lock"})), json!({}));
	let locked = ask(&json!({"op": "add_backup", "folder": drive}));
	assert_eq!(locked["kind"], "locked", "{locked}");
	assert!(!drive.exists(), "nothing made while locked");
}
