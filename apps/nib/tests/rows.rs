//! What `nib` prints of one thing stays on one row, whatever reads it: a line break in a name
//! or a value shows as an escape, as an infected device may write one to make one entity look
//! like two. A text that has lines of its own, such as a file's, keeps them.

use std::fs;

use crate::common::{Reader, Test, library};

/// A name that would add a row to a list, with an entity that is not there.
const NAME: &str = "Ada\n00000000  Bob  std.person";
/// The same, as [`NAME`] shows in a row.
const NAME_SHOWN: &str = "Ada\\n00000000  Bob  std.person";

/// What `nib` prints for these arguments to another program, and on a terminal.
fn printed(test: &mut Test, arguments: &[&str]) -> [String; 2] {
	[Reader::Program, Reader::Terminal].map(|reader| {
		test.reader = reader;
		test.nib(arguments).expect("runs")
	})
}

/// Whether what `nib` printed shows the name, and no row that the name added.
fn one_row(printed: &str) -> bool {
	printed.contains(NAME_SHOWN)
		&& !printed
			.lines()
			.any(|line| line.trim_start().starts_with("00000000"))
}

#[test]
fn an_entity_stays_on_one_row_whatever_its_name() {
	let mut test = library("rows entity");
	let added = test.json(&["new", "person", &format!("name={NAME}")]);
	let id = added["id"].as_str().expect("an ID").to_owned();
	let row = format!("{}  {NAME_SHOWN}  std.person", &id[..8]);
	for command in [["list", "person"], ["find", "ada"]] {
		for printed in printed(&mut test, &command) {
			assert!(one_row(&printed), "{command:?}: {printed:?}");
			assert!(
				printed.lines().any(|line| line == row),
				"{command:?}: {printed:?}"
			);
		}
	}
	for command in [["show", &id], ["history", &id]] {
		for printed in printed(&mut test, &command) {
			assert!(one_row(&printed), "{command:?}: {printed:?}");
		}
	}
	// JSON holds the name as it is.
	test.reader = Reader::Program;
	assert_eq!(test.json(&["show", &id])["name"], NAME);
}

#[test]
fn a_value_shows_each_line_break_that_it_holds() {
	let mut test = library("rows value");
	let content = "a\nb\r\nc\rd\u{b}e\u{c}f\u{85}g\u{2028}h\u{2029}i\tj\n";
	let added = test.json(&[
		"new",
		"person",
		"name=Ada",
		&format!("local.note={content}"),
	]);
	let id = added["id"].as_str().expect("an ID").to_owned();
	let shown = "a\\nb\\r\\nc\\rd\\u{b}e\\u{c}f\\u{85}g\\u{2028}h\\u{2029}i\tj\\n";
	for command in [["show", &id], ["history", &id]] {
		for printed in printed(&mut test, &command) {
			assert!(
				printed.lines().any(|line| line.ends_with(shown)),
				"{command:?}: {printed:?}"
			);
		}
	}
}

#[test]
fn spaces_and_groups_stay_on_one_row_each_whatever_their_names() {
	let mut test = library("rows spaces");
	let group = format!("Household {NAME}");
	test.nib(&["space", "new", "--group", &group])
		.expect("makes the group");
	test.nib(&["space", "new", NAME]).expect("makes the space");
	test.nib(&["space", "add-group", NAME, &group])
		.expect("adds the group");
	test.nib(&["--space", NAME, "new", "person", "name=Ada"])
		.expect("adds a person");
	let commands: [&[&str]; 4] = [
		&["status"],
		&["verify"],
		&["space", "show", NAME],
		&["space", "show", &group],
	];
	for command in commands {
		for printed in printed(&mut test, command) {
			assert!(one_row(&printed), "{command:?}: {printed:?}");
		}
	}
	// The parts of a space stay set in under their headings.
	let shown = test.nib(&["space", "show", NAME]).expect("shows");
	assert!(
		shown.contains(&format!(
			"\n\nGroups:\n  Household {NAME_SHOWN}: editor\n    "
		)),
		"{shown:?}"
	);
}

#[test]
fn an_author_stays_on_one_row_whatever_their_name() {
	let mut test = Test::with_keystore("rows author");
	test.nib(&["init", "--name", NAME]).expect("starts");
	let added = test.json(&["new", "person", "name=Sam"]);
	let id = added["id"].as_str().expect("an ID").to_owned();
	let (folder, committed) = with_file(&mut test, "one\ntwo\n", "Start");
	let commands: [&[&str]; 5] = [
		&["status"],
		&["history", &id],
		&["log"],
		&["blame", "notes.md"],
		&["show", &committed],
	];
	test.here = folder;
	for command in commands {
		for printed in printed(&mut test, command) {
			assert!(
				printed.lines().all(|line| !line.starts_with("00000000")),
				"{command:?}: {printed:?}"
			);
		}
	}
	for command in [["log", "notes.md"], ["blame", "notes.md"]] {
		let printed = test.nib(&command).expect("runs");
		assert!(printed.contains(NAME_SHOWN), "{command:?}: {printed:?}");
	}
}

/// Makes a place of a scratch folder, with a file `notes.md` of `content`, committed with
/// `message`; and returns the folder and the revision.
fn with_file(test: &mut Test, content: &str, message: &str) -> (std::path::PathBuf, String) {
	let folder = test.here.join("place");
	fs::create_dir_all(&folder).expect("makes the folder");
	fs::write(folder.join("notes.md"), content).expect("writes");
	let named = folder.to_str().expect("Unicode").to_owned();
	let committed = test.json(&["init", &named, "--yes", "--message", message]);
	let revision = committed["revision"].as_str().expect("a revision");
	(folder, revision.to_owned())
}

#[test]
fn a_text_with_lines_of_its_own_keeps_them() {
	let mut test = library("rows texts");
	// A file's line may hold a form feed, or a carriage return that ends no line.
	let content = "one\n\u{c}two\rthree\n";
	let (folder, first) = with_file(&mut test, "one\n", "Start\n\nWith one line.");
	test.here.clone_from(&folder);
	fs::write(folder.join("notes.md"), content).expect("writes");
	let second = test.json(&["commit", "--message", "More"])["revision"]
		.as_str()
		.expect("a revision")
		.to_owned();
	let log = test.nib(&["log"]).expect("logs");
	assert!(
		log.contains("\n    Start\n    \n    With one line.\n"),
		"{log:?}"
	);
	let diff = test.nib(&["diff", &first, &second]).expect("diffs");
	assert!(diff.ends_with("\n one\n+\u{c}two\rthree\n"), "{diff:?}");
	let blame = test.nib(&["blame", "notes.md"]).expect("blames");
	assert!(blame.ends_with("  \u{c}two\rthree\n"), "{blame:?}");
	assert_eq!(blame.lines().count(), 2, "{blame:?}");
}

#[test]
fn a_secret_is_printed_as_it_is() {
	let mut test = library("rows secret");
	test.nib(&["type", "add", "key", "title:text", "private:text:secret"])
		.expect("adds the type");
	test.nib(&["new", "key", "title=Server"])
		.expect("adds the key");
	// As a private key has lines, which a script that reads it needs.
	test.answer(&[
		"tr0ub4dor",
		"tr0ub4dor",
		"BEGIN\nkey\nEND",
		"BEGIN\nkey\nEND",
	]);
	test.nib(&["secret", "set", "Server", "private"])
		.expect("sets");
	test.answer(&["tr0ub4dor"]);
	assert_eq!(
		test.nib(&["secret", "show", "Server", "private"])
			.expect("shows"),
		"BEGIN\nkey\nEND\n"
	);
}
