//! The test vectors of the specification, `docs/spec/merge.md`, section 5, as it writes them.

use nibkeep_merge::{Clash, Hunk, Labels, Piece, diff, merge};

/// A piece of a merge as the vectors write it.
enum Expected {
	Clean(&'static str),
	Clash(&'static str, &'static str, &'static str),
}

/// Checks the merge of three texts against the pieces the vectors give.
fn check(base: &str, ours: &str, theirs: &str, expected: &[Expected]) {
	let expected: Vec<Piece> = expected
		.iter()
		.map(|piece| match piece {
			Expected::Clean(text) => Piece::Clean(text.as_bytes().to_vec()),
			Expected::Clash(base, ours, theirs) => Piece::Clash(Clash {
				base: base.as_bytes().to_vec(),
				ours: ours.as_bytes().to_vec(),
				theirs: theirs.as_bytes().to_vec(),
			}),
		})
		.collect();
	assert_eq!(
		merge(base.as_bytes(), ours.as_bytes(), theirs.as_bytes()).pieces(),
		expected,
		"{base:?}, {ours:?}, {theirs:?}"
	);
}

/// Bytes written in hexadecimal.
fn hex(text: &str) -> Vec<u8> {
	(0..text.len())
		.step_by(2)
		.map(|at| u8::from_str_radix(&text[at..at + 2], 16).expect("hexadecimal"))
		.collect()
}

#[test]
fn every_vector_merges_as_the_specification_says() {
	use Expected::{Clash, Clean};
	check(
		"Mix flor, milk and two eggs. Fry on a hot pan.\n",
		"Mix flour, milk and two eggs. Fry on a hot pan.\n",
		"Mix flor, milk and two eggs. Fry on a hot pan. Serve with jam.\n",
		&[Clean(
			"Mix flour, milk and two eggs. Fry on a hot pan. Serve with jam.\n",
		)],
	);
	check(
		"Mix flor, milk and two eggs.\n",
		"Mix flour, milk and three eggs.\n",
		"Mix flor, milk and 2 eggs. Serve with jam.\n",
		&[
			Clean("Mix flour, milk and "),
			Clash("two", "three", "2"),
			Clean(" eggs. Serve with jam.\n"),
		],
	);
	check(
		"Call foo twice.\nThen stop.\n",
		"Call bar twice.\nThen stop.\n",
		"Call bar twice.\nThen rest.\n",
		&[Clean("Call bar twice.\nThen rest.\n")],
	);
	check(
		"one\ntwo\n",
		"ONE\ntwo\n",
		"one\nTWO\n",
		&[Clean("ONE\nTWO\n")],
	);
	check(
		"a\nc\n",
		"a\nb1\nc\n",
		"a\nb2\nc\n",
		&[Clean("a\n"), Clash("", "b1\n", "b2\n"), Clean("c\n")],
	);
	check(
		"Milk\nEggs\n",
		"Milk\n",
		"Milk\nTwo eggs\n",
		&[Clean("Milk\n"), Clash("Eggs\n", "", "Two eggs\n")],
	);
	check(
		"a big red car",
		"a red car",
		"a big blue car",
		&[
			Clean("a "),
			Clash("big red", "red", "big blue"),
			Clean(" car"),
		],
	);
	let [base, ours, theirs] = [
		"636166e9206175206c6169740a",
		"636166e9206e6f69720a",
		"436166e9206175206c6169740a",
	]
	.map(hex);
	assert_eq!(
		merge(&base, &ours, &theirs).pieces(),
		[Piece::Clash(nibkeep_merge::Clash { base, ours, theirs })]
	);
}

#[test]
fn the_vector_with_markers_is_written_as_the_specification_says() {
	let merged = merge(
		b"Mix flor, milk and two eggs.\n",
		b"Mix flour, milk and three eggs.\n",
		b"Mix flor, milk and 2 eggs. Serve with jam.\n",
	);
	let labels = Labels {
		ours: "ours",
		base: "base",
		theirs: "theirs",
	};
	assert_eq!(
		String::from_utf8(merged.marked(&labels)).expect("UTF-8"),
		"<<<<<<< ours\nMix flour, milk and three eggs. Serve with jam.\n||||||| base\nMix flour, milk \
		 and two eggs. Serve with jam.\n=======\nMix flour, milk and 2 eggs. Serve with jam.\n>>>>>>> \
		 theirs\n"
	);
}

#[test]
fn of_two_shortest_diffs_the_search_takes_the_one_the_specification_says() {
	assert_eq!(
		diff(&["a", "b"], &["b", "a"]),
		[
			Hunk {
				old: 0..1,
				new: 0..0
			},
			Hunk {
				old: 2..2,
				new: 1..2
			}
		]
	);
}
