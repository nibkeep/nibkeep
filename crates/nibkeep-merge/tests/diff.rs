//! Diffs, and their limits.

use nibkeep_merge::{Hunk, diff, lines, merge};

#[test]
fn equal_sequences_have_no_hunk() {
	assert_eq!(diff::<u8>(&[], &[]), []);
	assert_eq!(diff(&[1, 2, 3], &[1, 2, 3]), []);
}

#[test]
fn a_hunk_replaces_a_run_of_tokens() {
	assert_eq!(
		diff(&[], &[1, 2]),
		[Hunk {
			old: 0..0,
			new: 0..2
		}]
	);
	assert_eq!(
		diff(&[1, 2], &[]),
		[Hunk {
			old: 0..2,
			new: 0..0
		}]
	);
	assert_eq!(
		diff(&["a", "b", "c", "d"], &["a", "x", "y", "d", "e"]),
		[
			Hunk {
				old: 1..3,
				new: 1..3
			},
			Hunk {
				old: 4..4,
				new: 4..5
			}
		]
	);
}

#[test]
fn lines_keep_their_line_feeds() {
	assert_eq!(lines(b""), Vec::<&[u8]>::new());
	assert_eq!(lines(b"\n"), [&b"\n"[..]]);
	assert_eq!(lines(b"a\n\nb"), [&b"a\n"[..], b"\n", b"b"]);
}

#[test]
fn a_few_changes_in_a_long_text_are_found_exactly() {
	let old: Vec<String> = (0..200_000).map(|n| format!("line {n}\n")).collect();
	let mut new = old.clone();
	new[50_000] = "changed\n".to_owned();
	new.insert(150_000, "added\n".to_owned());
	new.remove(190_000);
	assert_eq!(
		diff(&old, &new),
		[
			Hunk {
				old: 50_000..50_001,
				new: 50_000..50_001
			},
			Hunk {
				old: 150_000..150_000,
				new: 150_000..150_001
			},
			Hunk {
				old: 189_999..190_000,
				new: 190_000..190_000
			},
		]
	);
}

#[test]
fn texts_with_nothing_in_common_are_one_hunk() {
	let old: Vec<u32> = (0..100_000).collect();
	let new: Vec<u32> = (100_000..180_000).collect();
	assert_eq!(
		diff(&old, &new),
		[Hunk {
			old: 0..100_000,
			new: 0..80_000
		}]
	);
}

/// Numbers from a simple generator, the same on every run.
fn numbers(seed: u64, count: usize, kinds: u64) -> Vec<u64> {
	let mut state = seed;
	(0..count)
		.map(|_| {
			state = state
				.wrapping_mul(6_364_136_223_846_793_005)
				.wrapping_add(1_442_695_040_888_963_407);
			(state >> 33) % kinds
		})
		.collect()
}

#[test]
fn a_diff_past_its_limits_still_turns_one_text_into_the_other() {
	// Two long texts of two tokens, alike in nothing but chance: a search of the fewest
	// changes would take billions of steps.
	let old = numbers(1, 60_000, 2);
	let new = numbers(2, 60_000, 2);
	let hunks = diff(&old, &new);
	let mut made = Vec::new();
	let mut at = 0;
	for hunk in &hunks {
		made.extend_from_slice(&old[at..hunk.old.start]);
		made.extend_from_slice(&new[hunk.new.clone()]);
		at = hunk.old.end;
	}
	made.extend_from_slice(&old[at..]);
	assert_eq!(made, new);
	// Every device finds the same.
	assert_eq!(diff(&old, &new), hunks);
}

#[test]
fn a_merge_past_its_limits_clashes_where_both_changed() {
	let lines = |seed| -> String {
		numbers(seed, 40_000, 2)
			.iter()
			.map(|&n| if n == 0 { "0\n" } else { "1\n" })
			.collect()
	};
	let (base, ours) = (lines(3), lines(4));
	let theirs = format!("{base}end\n");
	let merged = merge(base.as_bytes(), ours.as_bytes(), theirs.as_bytes());
	// The line that theirs added stays, merged or in a clash, and every device finds the same.
	assert!(
		merged
			.taking(nibkeep_merge::Side::Theirs)
			.ends_with(b"\nend\n")
	);
	assert_eq!(
		merge(base.as_bytes(), ours.as_bytes(), theirs.as_bytes()),
		merged
	);
}
