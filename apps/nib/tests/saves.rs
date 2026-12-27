//! What programs save between commits, which a device keeps by itself: listed, compared,
//! brought back and purged by commands that name a save as `save:12` ([technical design: kept
//! saves]).
//!
//! [technical design: kept saves]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#1510-kept-saves

use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime};

use crate::common::{Test, library, pair_on_localhost, sync_on_localhost};
use nibkeep_cli::CliError;
use nibkeep_node::{Library, NodeError};

/// Writes a file as if some minutes ago, so that what reads it again only because it was
/// written a moment ago does not.
fn write(root: &Path, path: &str, content: &str, minutes: u64) {
	let path = root.join(path);
	fs::create_dir_all(path.parent().expect("a folder")).expect("makes folders");
	fs::write(&path, content).expect("writes");
	let then = SystemTime::now() - Duration::from_mins(minutes);
	(fs::File::options().write(true).open(&path))
		.and_then(|file| file.set_modified(then))
		.expect("ages");
}

/// A place whose `notes.md` was saved twice since its commit, and `docs/plan.md` once.
fn with_saves(name: &str) -> Test {
	let mut test = library(name);
	let here = test.here.clone();
	write(&here, "notes.md", "# Notes\n", 90);
	test.nib(&["init", "--yes", "--message", "Start"])
		.expect("starts");
	for (minutes, path, content) in [
		(80, "notes.md", "# Notes\none\n"),
		(70, "docs/plan.md", "Plan\n"),
		(60, "notes.md", "# Notes\none\ntwo\n"),
	] {
		write(&here, path, content, minutes);
		test.nib(&["status"]).expect("looks");
	}
	test
}

/// The lines of a list of saves, without their times.
fn listed(output: &str) -> Vec<String> {
	(output.lines())
		.map(|line| {
			let (name, rest) = line.split_once("  ").expect("a name");
			let (_, what) = rest.split_once("  ").expect("a time");
			format!("{name} {what}")
		})
		.collect()
}

#[test]
fn log_lists_the_saves_that_this_device_kept() {
	let mut test = with_saves("saves listed");
	let saves = test.nib(&["log", "--saves"]).expect("lists");
	assert_eq!(
		listed(&saves),
		[
			"save:3 notes.md, 16 bytes",
			"save:2 docs/plan.md, 5 bytes",
			"save:1 notes.md, 12 bytes",
		]
	);
	let saves = test.nib(&["log", "--saves", "docs"]).expect("lists");
	assert_eq!(listed(&saves), ["save:2 docs/plan.md, 5 bytes"]);
	let saves = test.json(&["log", "--saves", "notes.md"]);
	assert_eq!(saves.as_array().map(Vec::len), Some(2));
	assert_eq!(saves[0]["save"], "save:3");
	assert_eq!(saves[0]["length"], 16);
	assert_eq!(saves[0]["past"], false);
	assert!(saves[0]["at"].is_string());
	// A commit takes the last of each into the history, and the one before it stays.
	test.nib(&["commit", "-m", "Both"]).expect("commits");
	let saves = test.nib(&["log", "--saves"]).expect("lists");
	assert_eq!(
		listed(&saves),
		["save:1 notes.md, 12 bytes, recorded since"]
	);
	test.nib(&["purge", "save:1", "--yes"]).expect("purges");
	assert_eq!(
		test.nib(&["log", "--saves"]).expect("lists"),
		"No saves are kept\n"
	);
}

#[test]
fn saves_are_shown_and_compared_as_revisions_are() {
	let mut test = with_saves("saves compared");
	let shown = test.nib(&["show", "save:3"]).expect("shows");
	assert!(shown.starts_with("save:3  "), "{shown}");
	assert!(
		shown.contains("\n+two\n") && !shown.contains("+one"),
		"{shown}"
	);
	let shown = test.json(&["show", "save:1"]);
	assert_eq!(shown["save"], "save:1");
	assert_eq!(shown["diff"][0]["path"], "notes.md");
	let patch = shown["diff"][0]["patch"].as_str().expect("a patch");
	assert!(patch.ends_with("\n # Notes\n+one\n"), "{patch}");
	// One against the copy as it is now, and two against each other, either way round.
	let here = test.here.clone();
	write(&here, "notes.md", "# Notes\none\ntwo\nthree\n", 50);
	let diff = test.nib(&["diff", "save:1", "-U", "0"]).expect("compares");
	assert!(diff.ends_with("\n+two\n+three\n"), "{diff}");
	let diff = test.nib(&["diff", "save:3", "save:1"]).expect("compares");
	assert!(diff.ends_with("\n one\n-two\n"), "{diff}");
	let diff = test
		.nib(&["diff", "--from", "save:1", "--to", "save:1"])
		.expect("compares");
	assert_eq!(diff, "No differences\n");
	for wrong in [
		&["diff", "save:1", "notes.md"][..],
		&["diff", "save:1", "save:2", "save:3"],
		&["diff", "save:1", "--", "notes.md"],
	] {
		let refused = test.nib(wrong);
		assert!(matches!(refused, Err(CliError::DiffOfSaves)), "{refused:?}");
	}
	let refused = test.nib(&["show", "save:99"]);
	assert!(
		matches!(refused, Err(CliError::Node(NodeError::NoSave(_)))),
		"{refused:?}"
	);
}

#[test]
fn restore_brings_a_save_back_and_keeps_what_it_writes_over() {
	let mut test = with_saves("saves restored");
	let here = test.here.clone();
	write(&here, "notes.md", "# Notes\nthree\n", 50);
	assert_eq!(
		test.nib(&["restore", "save:1"]).expect("restores"),
		"restored  notes.md, your edits kept as save:4\nNothing is recorded: nib commit records what you keep.\n"
	);
	let read = |path: &str| fs::read_to_string(here.join(path)).expect("reads");
	assert_eq!(read("notes.md"), "# Notes\none\n");
	assert!(!here.join("notes.md.orig").exists());
	// As with a revision, by the file and the save it is to be as.
	let restored = test.json(&["restore", "notes.md", "--at", "save:4"]);
	assert_eq!(restored["written"], serde_json::json!(["notes.md"]));
	assert_eq!(restored["kept"][0]["path"], "notes.md");
	assert_eq!(read("notes.md"), "# Notes\nthree\n");
	let refused = test.nib(&["restore", "docs/plan.md", "--at", "save:1"]);
	assert!(
		matches!(refused, Err(CliError::SaveOfAnother(..))),
		"{refused:?}"
	);
	assert_eq!(read("docs/plan.md"), "Plan\n");
	assert_eq!(
		test.nib(&["restore", "save:4"]).expect("restores"),
		"notes.md is as save:4 already\n"
	);
}

#[test]
fn purging_saves_asks_first_and_takes_only_those_named() {
	let mut test = with_saves("saves purged");
	let (said, refused) = test.nib_printing(&["purge", "save:1", "save:3"]);
	assert!(
		said.starts_with("Would purge save:1, of notes.md from "),
		"{said}"
	);
	assert!(matches!(refused, Err(CliError::Unconfirmed)), "{refused:?}");
	assert_eq!(
		test.nib(&["purge", "save:1", "save:3", "--yes"])
			.expect("purges"),
		"Purged 2 saves\n"
	);
	let saves = test.nib(&["log", "--saves"]).expect("lists");
	assert!(
		!saves.contains("save:1 ") && !saves.contains("save:3 "),
		"{saves}"
	);
	let refused = test.nib(&["purge", "save:2", "notes.md", "--yes"]);
	assert!(
		matches!(refused, Err(CliError::PurgeOfSaves)),
		"{refused:?}"
	);
	let refused = test.nib(&["purge", "notes", "--yes"]);
	assert!(
		matches!(refused, Err(CliError::PurgeOfNothing)),
		"{refused:?}"
	);
}

#[test]
fn the_saves_of_a_secret_file_show_and_go_back_with_the_secrets_alone() {
	let mut test = library("saves of a secret file");
	let here = test.here.clone();
	write(&here, "notes.md", "# Notes\n", 90);
	test.nib(&["init", "--yes", "--message", "Start"])
		.expect("starts");
	write(&here, ".env", "TOKEN=one\n", 85);
	// A device with no secrets has nothing to seal it for, and says so.
	let status = test.nib(&["status"]).expect("tells");
	assert!(
		status.contains("not kept  .env, as a save on this device: a secret file, and this"),
		"{status}"
	);
	test.passphrases = ["secrets passphrase", "secrets passphrase"].into();
	test.nib(&["commit", "-m", "The token"]).expect("commits");
	write(&here, ".env", "TOKEN=two\n", 80);
	let status = test.nib(&["status"]).expect("looks");
	assert!(!status.contains("holds no secrets"), "{status}");
	write(&here, ".env", "TOKEN=three\n", 70);
	test.nib(&["status"]).expect("looks");
	let saves = test.nib(&["log", "--saves"]).expect("lists");
	assert_eq!(
		listed(&saves),
		["save:2 .env, a secret file", "save:1 .env, a secret file"]
	);
	assert_eq!(test.json(&["log", "--saves"])[0]["secret"], true);
	for command in [
		&["show", "save:1"][..],
		&["diff", "save:1"],
		&["diff", "save:1", "save:2"],
	] {
		let shown = test.nib(command).expect("shows");
		assert!(
			shown.contains(".env") && !shown.contains("TOKEN"),
			"{shown}"
		);
	}
	test.passphrases = ["secrets passphrase"].into();
	let shown = test
		.nib(&["diff", "--secrets", "save:1", "-U", "0"])
		.expect("compares");
	assert!(shown.ends_with("\n-TOKEN=two\n+TOKEN=three\n"), "{shown}");
	// Nobody types the passphrase: nothing is written.
	let read = || fs::read_to_string(here.join(".env")).expect("reads");
	let refused = test.nib(&["restore", "save:1"]);
	assert!(
		matches!(refused, Err(CliError::Node(NodeError::SecretsLocked))),
		"{refused:?}"
	);
	assert_eq!(read(), "TOKEN=three\n");
	test.passphrases = ["secrets passphrase"].into();
	let restored = test.nib(&["restore", "save:1"]).expect("restores");
	assert!(restored.starts_with("restored  .env"), "{restored}");
	assert_eq!(read(), "TOKEN=two\n");
}

#[test]
fn verify_names_a_damaged_save_and_how_it_goes() {
	let mut test = with_saves("a damaged save");
	let here = test.here.clone();
	// Too long for a row of the database.
	let noise: Vec<u8> = (0..400_000_u64)
		.flat_map(|n| n.wrapping_mul(0x9E37_79B9_7F4A_7C15).to_le_bytes())
		.collect();
	fs::write(here.join("noise.bin"), noise).expect("writes");
	test.nib(&["status"]).expect("looks");
	assert_eq!(test.json(&["verify"])["saves"]["checked"], 4);
	let replica =
		nibkeep_node::Library::replica_folder(&test.here.join(".nib")).expect("a replica");
	let file = (fs::read_dir(replica.join("saves")).expect("lists"))
		.next()
		.expect("a file")
		.expect("lists")
		.path();
	fs::remove_file(file).expect("removes");
	let (said, failed) = test.nib_printing(&["verify"]);
	assert!(matches!(failed, Err(CliError::Unsound(1))), "{failed:?}");
	let names = "save:4, of noise.bin, is damaged and does not come back; nib purge save:4 --yes deletes it";
	assert!(said.contains(names), "{said}");
	test.nib(&["purge", "save:4", "--yes"]).expect("purges");
	test.nib(&["verify"]).expect("is sound");
}

/// Another device of the person's, paired with `first` under the name `device`, with a copy of
/// the folder that `first` made its place.
fn paired(first: &Test, name: &str, device: &str) -> Test {
	let open = || {
		Library::open(&first.here.join(".nib"), &nibkeep_node::Unlocker::Keystore).expect("opens")
	};
	let mut second = Test::with_keystore(name);
	pair_on_localhost(
		&mut open(),
		&second.here.join(".nib"),
		(device, None),
		&nibkeep_node::NewProtection::Keystore {
			service: nibkeep_node::KEYSTORE_SERVICE,
		},
		later(),
		&mut nibkeep_testkit::TestRng::new(name),
	);
	sync_on_localhost(&second, first, later);
	let folder = first
		.here
		.file_name()
		.and_then(|name| name.to_str())
		.expect("a name")
		.to_owned();
	let copy = second.here.join("copy");
	second
		.nib(&["clone", &folder, copy.to_str().expect("UTF-8")])
		.expect("clones");
	second
}

/// The time at which the devices pair and sync, after what the tests did.
fn later() -> u64 {
	nibkeep_testkit::millis_at("2026-10-12", 11, 0)
}

#[test]
fn what_another_device_did_not_commit_is_listed_shown_restored_and_purged() {
	let mut laptop = with_saves("saves told laptop");
	let mut desk = paired(&laptop, "saves told desk", "Ada's desk");
	let library_folder = desk.here.clone();
	desk.here = library_folder.join("copy");
	let saves = desk.nib(&["log", "--saves"]).expect("lists");
	// The last save of each file, and no other, by the device that the test's library is on.
	let told = listed(&saves);
	let device = told[0]
		.split_once('@')
		.and_then(|(_, rest)| rest.split_once(' '))
		.expect("a device")
		.0
		.to_owned();
	assert_eq!(
		told,
		[
			format!("save:3@{device} notes.md, 16 bytes"),
			format!("save:2@{device} docs/plan.md, 5 bytes"),
		]
	);
	let json = desk.json(&["log", "--saves", "notes.md"]);
	assert_eq!(json.as_array().expect("a list").len(), 1);
	assert_eq!(json[0]["save"], format!("save:3@{device}"));
	assert!(json[0]["device"].is_string(), "{json}");
	assert_eq!(
		laptop.json(&["log", "--saves"])[0]["device"],
		serde_json::Value::Null
	);

	let edits = format!("save:3@{device}");
	let shown = desk.nib(&["show", &edits]).expect("shows");
	assert!(shown.starts_with(&edits), "{shown}");
	assert!(shown.contains("+two\n"), "{shown}");
	let compared = desk.nib(&["diff", &edits]).expect("compares");
	assert!(compared.contains("-two\n"), "{compared}");
	let restored = desk.nib(&["restore", &edits]).expect("restores");
	assert!(restored.starts_with("restored  notes.md"), "{restored}");
	let read = |path: &str| fs::read_to_string(library_folder.join("copy").join(path));
	assert_eq!(read("notes.md").expect("reads"), "# Notes\none\ntwo\n");
	// However the device's name is typed.
	let plan = format!("save:2@{}", device.to_uppercase());
	desk.nib(&["restore", &plan]).expect("restores");
	assert_eq!(read("docs/plan.md").expect("reads"), "Plan\n");

	let (said, refused) = desk.nib_printing(&["purge", &edits]);
	assert!(
		said.starts_with(&format!("Would purge {edits}, of notes.md from ")),
		"{said}"
	);
	assert!(matches!(refused, Err(CliError::Unconfirmed)), "{refused:?}");
	assert_eq!(
		desk.nib(&["purge", &edits, "--yes"]).expect("purges"),
		"Purged 1 save\nA device whose own copy still differs from the space tells of it again.\n"
	);
	let refused = desk.nib(&["show", &edits]);
	assert!(
		matches!(refused, Err(CliError::Node(NodeError::NoSaveOf(_)))),
		"{refused:?}"
	);
	let refused = desk.nib(&["show", "save:3@phone"]);
	assert!(
		matches!(&refused, Err(CliError::NoDeviceOfSaves(name)) if name == "phone"),
		"{refused:?}"
	);

	// The desk's own saves go by its name on the laptop, as a shell takes it.
	desk.nib(&["status"]).expect("looks");
	desk.here = library_folder;
	sync_on_localhost(&laptop, &desk, later);
	let saves = laptop.nib(&["log", "--saves", "docs"]).expect("lists");
	assert!(saves.contains("@Ada-s-desk  "), "{saves}");
}
