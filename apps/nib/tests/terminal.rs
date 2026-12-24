//! What `nib` prints on a terminal holds no character that the terminal would act on, as an
//! infected device may write into a file, a message or a name: it shows as an escape. What
//! another program reads stays as it is.

use std::fs;

use crate::common::{Reader, Test, library};

/// Sets the clipboard, on a terminal that lets a program do so.
const CLIPBOARD: &str = "\u{1b}]52;c;cm0gLXJmIH4=\u{7}";
/// The same, as [`CLIPBOARD`] shows on a terminal.
const CLIPBOARD_SHOWN: &str = "\\u{1b}]52;c;cm0gLXJmIH4=\\u{7}";

/// A library whose folder holds a file with `second` as its second version, committed with
/// `message`, and both revisions.
fn with_folder(name: &str, second: &str, message: &str) -> (Test, [String; 2]) {
	let mut test = library(name);
	let file = test.here.join("notes.md");
	let commit = |test: &mut Test, content: &str, arguments: &[&str]| {
		fs::write(&file, content).expect("writes");
		let committed = test.json(arguments);
		committed["revision"]
			.as_str()
			.expect("a revision")
			.to_owned()
	};
	let first = commit(&mut test, "one\n", &["init", "--yes", "--message", "Start"]);
	let second = commit(&mut test, second, &["commit", "--message", message]);
	(test, [first, second])
}

/// Whether a text holds a character that a terminal acts on, line ends and tabs aside.
fn acts(text: &str) -> bool {
	text.replace("\r\n", "\n")
		.chars()
		.any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
}

#[test]
fn what_a_folder_holds_shows_its_control_characters_on_a_terminal() {
	let (mut test, [first, second]) = with_folder(
		"terminal place",
		&format!("one\n\ttwo{CLIPBOARD}\n"),
		&format!("Second\u{1b}]0;a title\u{7}\n\nBody{CLIPBOARD}"),
	);
	let commands: [&[&str]; 4] = [
		&["log"],
		&["diff", &first, &second],
		&["show", &second],
		&["blame", "notes.md"],
	];
	for command in commands {
		test.reader = Reader::Program;
		let read = test.nib(command).expect("runs");
		assert!(read.contains(CLIPBOARD), "{command:?}: {read:?}");
		test.reader = Reader::Terminal;
		let shown = test.nib(command).expect("runs");
		assert!(shown.contains(CLIPBOARD_SHOWN), "{command:?}: {shown:?}");
		assert!(!acts(&shown), "{command:?}: {shown:?}");
	}
	// Tabs and line ends stay.
	let diff = test.nib(&["diff", &first, &second]).expect("diffs");
	assert!(
		diff.ends_with(&format!(" one\n+\ttwo{CLIPBOARD_SHOWN}\n")),
		"{diff:?}"
	);
	let log = test.nib(&["log"]).expect("logs");
	assert!(
		log.contains("    Second\\u{1b}]0;a title\\u{7}\n"),
		"{log:?}"
	);
}

#[test]
fn a_diff_s_own_colors_pass_and_those_of_its_text_do_not() {
	// A line that asks for the color of an added one, as `nib` would write it.
	let (mut test, [first, second]) = with_folder(
		"terminal colors",
		"one\u{1b}[m\n\u{1b}[32m+two\u{1b}[m\n",
		"Second",
	);
	test.reader = Reader::ColorTerminal;
	let diff = test.nib(&["diff", &first, &second]).expect("diffs");
	assert!(
		diff.ends_with(
			"\u{1b}[31m-one\u{1b}[m\n\
			 \u{1b}[32m+one\\u{1b}[m\u{1b}[m\n\
			 \u{1b}[32m+\\u{1b}[32m+two\\u{1b}[m\u{1b}[m\n"
		),
		"{diff:?}"
	);
	// Without colors, none pass.
	test.reader = Reader::Terminal;
	let diff = test.nib(&["diff", &first, &second]).expect("diffs");
	assert!(!acts(&diff), "{diff:?}");
}

#[test]
fn carriage_returns_show_on_a_terminal_but_at_the_ends_of_lines() {
	let (mut test, [first, second]) =
		with_folder("terminal returns", "one\r\nhidden\rshown\r\n", "Second");
	for reader in [Reader::Terminal, Reader::ColorTerminal] {
		test.reader = reader;
		let diff = test.nib(&["diff", &first, &second]).expect("diffs");
		let plain = [
			"\u{1b}[1m",
			"\u{1b}[31m",
			"\u{1b}[32m",
			"\u{1b}[36m",
			"\u{1b}[m",
		]
		.iter()
		.fold(diff.clone(), |text, color| text.replace(color, ""));
		assert!(
			plain.ends_with("-one\n+one\r\n+hidden\\rshown\r\n"),
			"{diff:?}"
		);
	}
	let blame = test.nib(&["blame", "notes.md"]).expect("blames");
	assert!(blame.ends_with("hidden\\rshown\n"), "{blame:?}");
}

#[test]
fn text_that_reorders_its_line_shows_how_and_other_text_stays_as_it_is() {
	let (mut test, [first, second]) = with_folder(
		"terminal order",
		"one\nif admin \u{202e}{ return; }\u{202c}\n👩\u{200d}👧 می\u{200c}خواهم é\n",
		"Second",
	);
	test.reader = Reader::Terminal;
	let diff = test.nib(&["diff", &first, &second]).expect("diffs");
	assert!(
		diff.ends_with(
			"+if admin \\u{202e}{ return; }\\u{202c}\n+👩\u{200d}👧 می\u{200c}خواهم é\n"
		),
		"{diff:?}"
	);
}

#[test]
fn what_a_record_holds_shows_its_control_characters_on_a_terminal() {
	let mut test = library("terminal records");
	let name = format!("name=Ada{CLIPBOARD}");
	let added = test.json(&["new", "person", &name]);
	let id = added["id"].as_str().expect("an ID").to_owned();
	let commands: [&[&str]; 4] = [
		&["list", "person"],
		&["find", "ada"],
		&["show", &id],
		&["history", &id],
	];
	for command in commands {
		test.reader = Reader::Program;
		let read = test.nib(command).expect("runs");
		assert!(read.contains(CLIPBOARD), "{command:?}: {read:?}");
		test.reader = Reader::Terminal;
		let shown = test.nib(command).expect("runs");
		assert!(shown.contains(CLIPBOARD_SHOWN), "{command:?}: {shown:?}");
		assert!(!acts(&shown), "{command:?}: {shown:?}");
	}
}
