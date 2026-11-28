//! The rules of a merge, case by case.

use nibkeep_merge::{Clash, Labels, Piece, Side, merge};

/// Merges three texts.
fn merging(base: &str, ours: &str, theirs: &str) -> nibkeep_merge::Merged {
	merge(base.as_bytes(), ours.as_bytes(), theirs.as_bytes())
}

/// The merged text, which must have no clash.
fn clean(base: &str, ours: &str, theirs: &str) -> String {
	let merged = merging(base, ours, theirs);
	String::from_utf8(merged.text().expect("nothing clashes")).expect("UTF-8")
}

/// A clash of three texts.
fn clash(base: &str, ours: &str, theirs: &str) -> Piece {
	Piece::Clash(Clash {
		base: base.into(),
		ours: ours.into(),
		theirs: theirs.into(),
	})
}

/// The labels that the tests write markers with.
const LABELS: Labels<'static> = Labels {
	ours: "ours",
	base: "base",
	theirs: "theirs",
};

#[test]
fn a_fixed_spelling_and_an_added_sentence_in_one_paragraph_both_count() {
	assert_eq!(
		clean(
			"Mix flor, milk and two eggs. Fry on a hot pan.\n",
			"Mix flour, milk and two eggs. Fry on a hot pan.\n",
			"Mix flor, milk and two eggs. Fry on a hot pan. Serve with jam.\n",
		),
		"Mix flour, milk and two eggs. Fry on a hot pan. Serve with jam.\n"
	);
}

#[test]
fn a_change_made_alike_on_both_sides_counts_once() {
	assert_eq!(clean("foo\n", "bar\n", "bar\n"), "bar\n");
	// Beside other changes, on the same line too.
	assert_eq!(
		clean(
			"Call foo twice.\nThen stop.\n",
			"Call bar twice.\nThen stop.\n",
			"Call bar twice.\nThen rest.\n",
		),
		"Call bar twice.\nThen rest.\n"
	);
	assert_eq!(
		clean("Call foo twice.", "Call bar twice!", "Call bar twice."),
		"Call bar twice!"
	);
}

#[test]
fn edits_to_different_parts_of_one_paragraph_merge() {
	assert_eq!(
		clean(
			"The quick brown fox jumps over the lazy dog.",
			"The quick red fox jumps over the lazy dog.",
			"The quick brown fox jumps over the sleepy dog.",
		),
		"The quick red fox jumps over the sleepy dog."
	);
}

#[test]
fn edits_to_neighbouring_lines_merge_by_words() {
	assert_eq!(
		clean("one\ntwo\n", "ONE\ntwo\n", "one\nTWO\n"),
		"ONE\nTWO\n"
	);
}

#[test]
fn edits_that_touch_the_same_words_clash_and_the_rest_still_merges() {
	let merged = merging(
		"Mix flor, milk and two eggs.\n",
		"Mix flour, milk and three eggs.\n",
		"Mix flor, milk and 2 eggs. Serve with jam.\n",
	);
	assert_eq!(
		merged.pieces(),
		[
			Piece::Clean(b"Mix flour, milk and ".to_vec()),
			clash("two", "three", "2"),
			Piece::Clean(b" eggs. Serve with jam.\n".to_vec()),
		]
	);
	assert!(!merged.is_clean());
	assert_eq!(merged.text(), None);
	assert_eq!(
		merged.taking(Side::Theirs),
		b"Mix flour, milk and 2 eggs. Serve with jam.\n"
	);
	assert_eq!(
		merged.taking(Side::Base),
		b"Mix flour, milk and two eggs. Serve with jam.\n"
	);
}

#[test]
fn two_insertions_at_one_place_clash_unless_alike() {
	assert_eq!(
		merging("a\nc\n", "a\nb1\nc\n", "a\nb2\nc\n").pieces(),
		[
			Piece::Clean(b"a\n".to_vec()),
			clash("", "b1\n", "b2\n"),
			Piece::Clean(b"c\n".to_vec()),
		]
	);
	assert_eq!(clean("a\nc\n", "a\nb\nc\n", "a\nb\nc\n"), "a\nb\nc\n");
	// At the end of a text, as two sentences added to one paragraph.
	assert_eq!(
		merging("Fry.", "Fry. Eat.", "Fry. Rest.").pieces(),
		[Piece::Clean(b"Fry.".to_vec()), clash("", " Eat.", " Rest."),]
	);
}

#[test]
fn an_edit_and_a_removal_of_one_line_clash() {
	assert_eq!(
		merging("Milk\nEggs\n", "Milk\n", "Milk\nTwo eggs\n").pieces(),
		[
			Piece::Clean(b"Milk\n".to_vec()),
			clash("Eggs\n", "", "Two eggs\n"),
		]
	);
}

#[test]
fn a_change_beside_a_deletion_clashes() {
	// The deletion of "big " touches "red".
	let merged = merging("a big red car", "a red car", "a big blue car");
	assert!(!merged.is_clean(), "{merged:?}");
}

#[test]
fn a_side_left_unchanged_gives_the_other() {
	for (base, changed) in [
		("", "new\n"),
		("old\n", ""),
		("one\ntwo\nthree\n", "one\n2\nthree\nfour"),
	] {
		assert_eq!(clean(base, changed, base), changed);
		assert_eq!(clean(base, base, changed), changed);
	}
}

#[test]
fn text_that_is_not_utf8_merges_by_lines_alone() {
	let base = b"caf\xe9 au lait\nthen\n";
	let ours = b"caf\xe9 noir\nthen\n";
	let theirs = b"Caf\xe9 au lait\nthen\n";
	assert_eq!(
		merge(base, ours, theirs).pieces(),
		[
			Piece::Clash(Clash {
				base: b"caf\xe9 au lait\n".to_vec(),
				ours: b"caf\xe9 noir\n".to_vec(),
				theirs: b"Caf\xe9 au lait\n".to_vec(),
			}),
			Piece::Clean(b"then\n".to_vec()),
		]
	);
	// Lines apart still merge.
	assert_eq!(
		merge(b"\xe9\nx\n\xe8\n", b"\xc9\nx\n\xe8\n", b"\xe9\nx\n\xc8\n").text(),
		Some(b"\xc9\nx\n\xc8\n".to_vec())
	);
}

#[test]
fn line_ends_stay_as_each_side_wrote_them() {
	assert_eq!(
		clean(
			"one\r\ntwo\r\n",
			"ONE\r\ntwo\r\n",
			"one\r\ntwo\r\nthree\r\n"
		),
		"ONE\r\ntwo\r\nthree\r\n"
	);
	// A carriage return and its line feed are one word: a change of one is no clash of words.
	assert_eq!(clean("one two\r\n", "one 2\r\n", "1 two\r\n"), "1 2\r\n");
}

#[test]
fn words_follow_unicode_word_boundaries() {
	// "don't", "3.14" and an emoji with its modifier are one word each.
	assert_eq!(
		clean(
			"I don't know 3.14 👍🏽 yes",
			"I do not know 3.14 👍🏽 yes",
			"I don't know 3.15 👍🏽 yes"
		),
		"I do not know 3.15 👍🏽 yes"
	);
	// Han characters are a word each.
	assert_eq!(clean("我爱猫", "你爱猫", "我爱狗"), "你爱狗");
}

#[test]
fn words_are_parted_by_the_unicode_version_the_specification_names() {
	// Another version could part words otherwise, so that two builds show two merges of
	// the same edits: moving to it is a new version of the specification.
	assert_eq!(unicode_segmentation::UNICODE_VERSION, (17, 0, 0));
}

#[test]
fn clean_pieces_are_joined_and_never_empty() {
	let merged = merging("a\nb\nc\n", "A\nb\nc\n", "a\nb\nC\n");
	assert_eq!(merged.pieces(), [Piece::Clean(b"A\nb\nC\n".to_vec())]);
	assert_eq!(merge(b"", b"", b"").pieces(), []);
}

#[test]
fn markers_go_around_whole_lines_with_the_base_shown() {
	let merged = merging(
		"Mix flor, milk and two eggs.\nFry.\n",
		"Mix flour, milk and three eggs.\nFry.\n",
		"Mix flor, milk and 2 eggs.\nFry.\n",
	);
	assert_eq!(
		String::from_utf8(merged.marked(&LABELS)).expect("UTF-8"),
		"<<<<<<< ours\n\
		 Mix flour, milk and three eggs.\n\
		 ||||||| base\n\
		 Mix flour, milk and two eggs.\n\
		 =======\n\
		 Mix flour, milk and 2 eggs.\n\
		 >>>>>>> theirs\n\
		 Fry.\n"
	);
}

#[test]
fn clashes_on_one_line_share_their_markers_and_others_get_their_own() {
	let merged = merging(
		"one two three\nfour\nfive six\n",
		"ONE two THREE\nfour\nFIVE six\n",
		"1 two 3\nfour\n5 six\n",
	);
	assert_eq!(merged.clashes().count(), 3);
	assert_eq!(
		String::from_utf8(merged.marked(&LABELS)).expect("UTF-8"),
		"<<<<<<< ours\nONE two THREE\n||||||| base\none two three\n=======\n1 two 3\n>>>>>>> theirs\n\
		 four\n\
		 <<<<<<< ours\nFIVE six\n||||||| base\nfive six\n=======\n5 six\n>>>>>>> theirs\n"
	);
}

#[test]
fn a_side_that_ends_without_a_line_feed_gets_one_before_the_next_marker() {
	let merged = merging("a\nb", "a\nB", "a\n2");
	assert_eq!(
		String::from_utf8(merged.marked(&LABELS)).expect("UTF-8"),
		"a\n<<<<<<< ours\nB\n||||||| base\nb\n=======\n2\n>>>>>>> theirs\n"
	);
	// An empty side writes nothing, and an empty label leaves its marker alone.
	let merged = merging("a\nb\n", "a\n", "a\nc\n");
	let labels = Labels {
		ours: "",
		base: "",
		theirs: "",
	};
	assert_eq!(
		String::from_utf8(merged.marked(&labels)).expect("UTF-8"),
		"a\n<<<<<<<\n|||||||\nb\n=======\nc\n>>>>>>>\n"
	);
}

#[test]
fn a_clean_merge_writes_no_marker() {
	let merged = merging("a\nb\n", "A\nb\n", "a\nB\n");
	assert_eq!(merged.marked(&LABELS), b"A\nB\n");
}
