//! What programs save between commits, which a device keeps by itself: listed, compared,
//! brought back and purged by commands that name a save as `save:12` ([technical design: kept
//! saves]).
//!
//! [technical design: kept saves]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#1510-kept-saves

use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime};

use crate::common::{Test, library};
use nibkeep_cli::CliError;
use nibkeep_node::NodeError;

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
