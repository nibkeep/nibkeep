//! What holds of every merge and every diff.

use nibkeep_merge::{Hunk, Labels, Merged, Piece, diff, merge};
use proptest::prelude::*;

/// Tokens that texts are made of: few, so that texts share many, with spaces, line ends and
/// letters beyond ASCII among them.
const TOKENS: &[&str] = &["a", "b", "foo", " ", "\n", "\r\n", ".", "é", "猫", "don't"];

/// A text of the tokens.
fn tokens() -> impl Strategy<Value = Vec<&'static str>> {
	prop::collection::vec(prop::sample::select(TOKENS), 0..40)
}

/// Edits of a text: where, how many tokens to delete, and what to insert.
fn edits() -> impl Strategy<Value = Vec<(usize, usize, Vec<&'static str>)>> {
	prop::collection::vec(
		(
			any::<usize>(),
			0..4_usize,
			prop::collection::vec(prop::sample::select(TOKENS), 0..4),
		),
		0..4,
	)
}

/// The text with the edits made, from the last place to the first.
fn edited(base: &[&str], edits: &[(usize, usize, Vec<&str>)]) -> String {
	let mut text = base.to_vec();
	let mut edits: Vec<_> = edits
		.iter()
		.map(|(at, deleted, inserted)| (at % (base.len() + 1), *deleted, inserted))
		.collect();
	edits.sort_by_key(|(at, _, _)| std::cmp::Reverse(*at));
	for (at, deleted, inserted) in edits {
		let at = at.min(text.len());
		let end = (at + deleted).min(text.len());
		text.splice(at..end, inserted.iter().copied());
	}
	text.concat()
}

/// The merge with its sides swapped back.
fn swapped(merged: &Merged) -> Vec<Piece> {
	merged
		.pieces()
		.iter()
		.map(|piece| match piece {
			Piece::Clean(text) => Piece::Clean(text.clone()),
			Piece::Clash(clash) => Piece::Clash(nibkeep_merge::Clash {
				base: clash.base.clone(),
				ours: clash.theirs.clone(),
				theirs: clash.ours.clone(),
			}),
		})
		.collect()
}

/// `old` with the hunks of a diff to `new` applied.
fn applied<T: Clone>(old: &[T], new: &[T], hunks: &[Hunk]) -> Vec<T> {
	let mut made = Vec::new();
	let mut at = 0;
	for hunk in hunks {
		made.extend_from_slice(&old[at..hunk.old.start]);
		made.extend_from_slice(&new[hunk.new.clone()]);
		at = hunk.old.end;
	}
	made.extend_from_slice(&old[at..]);
	made
}

/// The length of the longest sequence common to both.
fn common(a: &[u8], b: &[u8]) -> usize {
	let mut lengths = vec![vec![0; b.len() + 1]; a.len() + 1];
	for i in (0..a.len()).rev() {
		for j in (0..b.len()).rev() {
			lengths[i][j] = if a[i] == b[j] {
				lengths[i + 1][j + 1] + 1
			} else {
				lengths[i + 1][j].max(lengths[i][j + 1])
			};
		}
	}
	lengths[0][0]
}

const LABELS: Labels<'static> = Labels {
	ours: "ours",
	base: "base",
	theirs: "theirs",
};

proptest! {
	#[test]
	fn a_side_left_unchanged_gives_the_other(base in tokens(), changes in edits()) {
		let changed = edited(&base, &changes);
		let base = base.concat();
		let changed = changed.as_bytes();
		prop_assert_eq!(merge(base.as_bytes(), changed, base.as_bytes()).text(), Some(changed.to_vec()));
		prop_assert_eq!(merge(base.as_bytes(), base.as_bytes(), changed).text(), Some(changed.to_vec()));
	}

	#[test]
	fn a_change_made_alike_on_both_sides_counts_once(base in tokens(), changes in edits()) {
		let changed = edited(&base, &changes);
		let base = base.concat();
		prop_assert_eq!(
			merge(base.as_bytes(), changed.as_bytes(), changed.as_bytes()).text(),
			Some(changed.into_bytes())
		);
	}

	#[test]
	fn the_sides_are_treated_alike(base in tokens(), mine in edits(), other in edits()) {
		let ours = edited(&base, &mine);
		let theirs = edited(&base, &other);
		let base = base.concat();
		let one = merge(base.as_bytes(), ours.as_bytes(), theirs.as_bytes());
		let other = merge(base.as_bytes(), theirs.as_bytes(), ours.as_bytes());
		prop_assert_eq!(one.pieces(), &swapped(&other)[..]);
		// So a clean merge comes out the same whichever side goes first.
		prop_assert_eq!(one.text(), other.text());
	}

	#[test]
	fn the_pieces_hold_both_sides_changes(base in tokens(), mine in edits(), other in edits()) {
		let ours = edited(&base, &mine);
		let theirs = edited(&base, &other);
		let base = base.concat();
		let merged = merge(base.as_bytes(), ours.as_bytes(), theirs.as_bytes());
		let mut clean_before = false;
		for piece in merged.pieces() {
			match piece {
				Piece::Clean(text) => {
					prop_assert!(!text.is_empty() && !clean_before);
					clean_before = true;
				}
				Piece::Clash(clash) => {
					prop_assert!(clash.ours != clash.theirs);
					clean_before = false;
				}
			}
		}
		if merged.is_clean() {
			prop_assert_eq!(merged.marked(&LABELS), merged.text().expect("clean"));
		} else {
			let marked = String::from_utf8(merged.marked(&LABELS)).expect("UTF-8");
			prop_assert!(marked.contains("<<<<<<< ours\n"));
		}
	}

	#[test]
	fn texts_with_independent_sides_merge_without_failing(
		base in tokens(),
		ours in tokens(),
		theirs in tokens(),
	) {
		let [base, ours, theirs] = [base, ours, theirs].map(|text| text.concat());
		let one = merge(base.as_bytes(), ours.as_bytes(), theirs.as_bytes());
		let other = merge(base.as_bytes(), theirs.as_bytes(), ours.as_bytes());
		prop_assert_eq!(one.pieces(), &swapped(&other)[..]);
		let _ = one.marked(&LABELS);
	}

	#[test]
	fn edits_of_lines_apart_both_count(
		count in 3..30_usize,
		first in any::<usize>(),
		gap in 2..10_usize,
	) {
		let base: Vec<String> = (0..count).map(|n| format!("line {n}\n")).collect();
		let first = first % (count - 2);
		let second = (first + gap).min(count - 1);
		prop_assume!(second >= first + 2);
		let mut ours = base.clone();
		ours[first] = "ours\n".to_owned();
		let mut theirs = base.clone();
		theirs[second] = "theirs\n".to_owned();
		let mut both = ours.clone();
		both[second] = "theirs\n".to_owned();
		prop_assert_eq!(
			merge(base.concat().as_bytes(), ours.concat().as_bytes(), theirs.concat().as_bytes()).text(),
			Some(both.concat().into_bytes())
		);
	}

	#[test]
	fn a_diff_turns_one_sequence_into_the_other_with_the_fewest_changes(
		old in prop::collection::vec(0..3_u8, 0..120),
		new in prop::collection::vec(0..3_u8, 0..120),
	) {
		let hunks = diff(&old, &new);
		prop_assert_eq!(applied(&old, &new, &hunks), new.clone());
		let changed: usize = hunks.iter().map(|hunk| hunk.old.len() + hunk.new.len()).sum();
		prop_assert_eq!(changed, old.len() + new.len() - 2 * common(&old, &new));
		for pair in hunks.windows(2) {
			prop_assert!(pair[0].old.end < pair[1].old.start);
			prop_assert!(pair[0].new.end < pair[1].new.start);
		}
		for hunk in &hunks {
			prop_assert!(!hunk.old.is_empty() || !hunk.new.is_empty());
		}
	}
}
