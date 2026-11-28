//! Diffs of texts in the unified format, as `diff -u` and `git diff` write them.

use std::fmt::Write as _;

use crate::diff::diff;
use crate::merge::lines;

/// The changes from `old` to `new` in the unified format, under the headers `--- {from}`
/// and `+++ {to}`: each hunk with `context` unchanged lines around its changes, hunks whose
/// context would touch joined into one, as Git joins them, and a line that ends a text
/// without a line feed followed by `\ No newline at end of file`.
///
/// ```
/// let patch = nibkeep_merge::unified("one\ntwo\n", "one\nTWO\n", 3, ("a/notes", "b/notes"));
/// assert_eq!(patch, "--- a/notes\n+++ b/notes\n@@ -1,2 +1,2 @@\n one\n-two\n+TWO\n");
/// ```
#[must_use]
pub fn unified(old: &str, new: &str, context: usize, (from, to): (&str, &str)) -> String {
	let old_lines = lines(old.as_bytes());
	let new_lines = lines(new.as_bytes());
	let hunks = diff(&old_lines, &new_lines);
	let mut patch = format!("--- {from}\n+++ {to}\n");
	let mut next = 0;
	while next < hunks.len() {
		// The hunks whose context touches, joined.
		let first = next;
		while next + 1 < hunks.len()
			&& hunks[next + 1].old.start - hunks[next].old.end <= context.saturating_mul(2)
		{
			next += 1;
		}
		let last = &hunks[next];
		next += 1;
		let before = hunks[first].old.start.min(context);
		let after = (old_lines.len() - last.old.end).min(context);
		let old_start = hunks[first].old.start - before;
		let new_start = hunks[first].new.start - before;
		let old_length = last.old.end + after - old_start;
		let new_length = last.new.end + after - new_start;
		let _ = writeln!(
			patch,
			"@@ -{} +{} @@",
			range(old_start, old_length),
			range(new_start, new_length)
		);
		let mut old_at = old_start;
		for hunk in &hunks[first..next] {
			for line in &old_lines[old_at..hunk.old.start] {
				write_line(&mut patch, ' ', line);
			}
			for line in &old_lines[hunk.old.clone()] {
				write_line(&mut patch, '-', line);
			}
			for line in &new_lines[hunk.new.clone()] {
				write_line(&mut patch, '+', line);
			}
			old_at = hunk.old.end;
		}
		for line in &old_lines[old_at..old_at + after] {
			write_line(&mut patch, ' ', line);
		}
	}
	patch
}

/// A hunk's range in its header: its first line, counted from 1, and how many lines it
/// takes, left out if one. An empty range names the line before it.
fn range(start: usize, length: usize) -> String {
	match length {
		0 => format!("{start},0"),
		1 => format!("{}", start + 1),
		_ => format!("{},{length}", start + 1),
	}
}

/// Writes a line of a hunk after its sign.
fn write_line(patch: &mut String, sign: char, line: &[u8]) {
	patch.push(sign);
	// The lines of a `str` split at line feeds are UTF-8 too.
	patch.push_str(&String::from_utf8_lossy(line));
	if !line.ends_with(b"\n") {
		patch.push_str("\n\\ No newline at end of file\n");
	}
}
