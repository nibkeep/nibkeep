//! Diffs in the unified format, as Git writes them.

use nibkeep_merge::unified;

const NAMES: (&str, &str) = ("a/f", "b/f");

/// A text of numbered lines, `count` of them, with a line feed after each.
fn numbered(count: usize) -> Vec<String> {
	(1..=count).map(|n| format!("line {n}\n")).collect()
}

#[test]
fn a_hunk_shows_its_context_and_its_ranges() {
	let old = numbered(20);
	let mut new = old.clone();
	new[9] = "LINE 10\n".to_owned();
	let (old, new) = (old.concat(), new.concat());
	assert_eq!(
		unified(&old, &new, 3, NAMES),
		"--- a/f\n+++ b/f\n@@ -7,7 +7,7 @@\n line 7\n line 8\n line 9\n-line 10\n+LINE 10\n line 11\n \
		 line 12\n line 13\n"
	);
	// A range of one line leaves out its length.
	assert_eq!(
		unified(&old, &new, 0, NAMES),
		"--- a/f\n+++ b/f\n@@ -10 +10 @@\n-line 10\n+LINE 10\n"
	);
	// More context than the text has: all of it.
	assert!(unified(&old, &new, usize::MAX, NAMES).contains("@@ -1,20 +1,20 @@\n line 1\n"));
}

#[test]
fn an_empty_range_names_the_line_before_it() {
	assert_eq!(
		unified("Old\n", "", 3, NAMES),
		"--- a/f\n+++ b/f\n@@ -1 +0,0 @@\n-Old\n"
	);
	assert_eq!(
		unified("", "New\n", 3, NAMES),
		"--- a/f\n+++ b/f\n@@ -0,0 +1 @@\n+New\n"
	);
	assert_eq!(
		unified("a\nb\n", "a\nx\nb\n", 0, NAMES),
		"--- a/f\n+++ b/f\n@@ -1,0 +2 @@\n+x\n"
	);
}

#[test]
fn hunks_whose_context_would_touch_are_joined() {
	let old = numbered(12);
	let changed = |at: &[usize]| {
		let mut new = old.clone();
		for &line in at {
			new[line] = format!("LINE {}\n", line + 1);
		}
		new.concat()
	};
	// Six lines between changes, with three of context on each side: one hunk.
	let joined = unified(&old.concat(), &changed(&[1, 8]), 3, NAMES);
	assert_eq!(joined.matches("@@ -").count(), 1, "{joined}");
	assert!(joined.contains("@@ -1,12 +1,12 @@"), "{joined}");
	// Seven: two.
	let apart = unified(&old.concat(), &changed(&[1, 9]), 3, NAMES);
	assert_eq!(apart.matches("@@ -").count(), 2, "{apart}");
	assert!(
		apart.contains("@@ -1,5 +1,5 @@") && apart.contains("@@ -7,6 +7,6 @@"),
		"{apart}"
	);
}

#[test]
fn a_last_line_without_a_line_feed_is_noted() {
	assert_eq!(
		unified("one\ntwo", "one\nTWO", 1, NAMES),
		"--- a/f\n+++ b/f\n@@ -1,2 +1,2 @@\n one\n-two\n\\ No newline at end of file\n+TWO\n\\ No \
		 newline at end of file\n"
	);
	assert_eq!(
		unified("one\n", "one", 0, NAMES),
		"--- a/f\n+++ b/f\n@@ -1 +1 @@\n-one\n+one\n\\ No newline at end of file\n"
	);
}

#[test]
fn equal_texts_have_headers_alone() {
	assert_eq!(unified("same\n", "same\n", 3, NAMES), "--- a/f\n+++ b/f\n");
}
