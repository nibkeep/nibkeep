//! Three-way merges of text: by lines, then by words where lines clash.

use std::hash::Hash;
use std::ops::Range;

use unicode_segmentation::UnicodeSegmentation;

use crate::diff::{Budget, Hunk, diff_within};

/// What a three-way merge gives: the merged text, in pieces, with the clashes in place.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Merged {
	pieces: Vec<Piece>,
}

/// A piece of a merged text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Piece {
	/// Text that neither side changed, that one side changed, or that both changed alike.
	Clean(Vec<u8>),
	/// Text that the two sides changed apart.
	Clash(Clash),
}

/// Text that the two sides of a merge changed apart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Clash {
	/// What the base held.
	pub base: Vec<u8>,
	/// What the first side made of it.
	pub ours: Vec<u8>,
	/// What the second side made of it.
	pub theirs: Vec<u8>,
}

/// One of the three texts of a merge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
	/// The text that both sides changed.
	Base,
	/// The first side.
	Ours,
	/// The second side.
	Theirs,
}

/// The names that conflict markers give the three texts of a merge.
#[derive(Clone, Copy, Debug)]
pub struct Labels<'a> {
	/// After `<<<<<<<`.
	pub ours: &'a str,
	/// After `|||||||`.
	pub base: &'a str,
	/// After `>>>>>>>`.
	pub theirs: &'a str,
}

impl Merged {
	/// The pieces of the merged text, in order. No two clean pieces are next to each other,
	/// and none is empty.
	#[must_use]
	pub fn pieces(&self) -> &[Piece] {
		&self.pieces
	}

	/// Whether nothing clashed.
	#[must_use]
	pub fn is_clean(&self) -> bool {
		self.clashes().next().is_none()
	}

	/// The clashes, in order.
	pub fn clashes(&self) -> impl Iterator<Item = &Clash> {
		self.pieces.iter().filter_map(|piece| match piece {
			Piece::Clean(_) => None,
			Piece::Clash(clash) => Some(clash),
		})
	}

	/// The merged text, if nothing clashed.
	#[must_use]
	pub fn text(&self) -> Option<Vec<u8>> {
		self.is_clean().then(|| self.taking(Side::Ours))
	}

	/// The merged text with each clash settled for one side.
	#[must_use]
	pub fn taking(&self, side: Side) -> Vec<u8> {
		let mut text = Vec::new();
		for piece in &self.pieces {
			text.extend_from_slice(match piece {
				Piece::Clean(clean) => clean,
				Piece::Clash(clash) => clash.side(side),
			});
		}
		text
	}

	/// The merged text with Git's conflict markers around the clashes, the base's text
	/// shown, as `git merge-file --diff3` writes them. Markers start lines, so each clash is
	/// widened to the lines it touches, with what merged cleanly on them in all three texts:
	/// the texts between the markers differ in the clashes alone, and taking one of them
	/// keeps the other side's clean changes. Clashes that share a line go between one pair
	/// of markers, and a side that ends without a line feed gets one before the next marker.
	///
	/// ```
	/// use nibkeep_merge::{Labels, merge};
	///
	/// let merged = merge(b"Mix two eggs.\n", b"Mix three eggs.\n", b"Mix 2 eggs.\n");
	/// let labels = Labels { ours: "phone", base: "base", theirs: "laptop" };
	/// assert_eq!(
	///     String::from_utf8(merged.marked(&labels)).unwrap(),
	///     "<<<<<<< phone\nMix three eggs.\n||||||| base\nMix two eggs.\n=======\n\
	///      Mix 2 eggs.\n>>>>>>> laptop\n"
	/// );
	/// ```
	#[must_use]
	pub fn marked(&self, labels: &Labels<'_>) -> Vec<u8> {
		let mut text: Vec<u8> = Vec::new();
		// Where the text that markers no longer reach back into starts.
		let mut settled = 0;
		// The three sides of the clashes of the current line, while it lasts.
		let mut open: Option<[Vec<u8>; 3]> = None;
		for piece in &self.pieces {
			match (piece, &mut open) {
				(Piece::Clash(clash), Some(sides)) => {
					for (side, part) in sides.iter_mut().zip(clash.parts()) {
						side.extend_from_slice(part);
					}
				}
				(Piece::Clash(clash), None) => {
					// From the start of the line the clash is on.
					let line = text[settled..]
						.iter()
						.rposition(|&byte| byte == b'\n')
						.map_or(settled, |end| settled + end + 1);
					let before = text.split_off(line);
					let mut sides = [before.clone(), before.clone(), before];
					for (side, part) in sides.iter_mut().zip(clash.parts()) {
						side.extend_from_slice(part);
					}
					open = Some(sides);
				}
				(Piece::Clean(clean), Some(sides)) => {
					let Some(end) = clean.iter().position(|&byte| byte == b'\n') else {
						for side in sides.iter_mut() {
							side.extend_from_slice(clean);
						}
						continue;
					};
					for side in sides.iter_mut() {
						side.extend_from_slice(&clean[..=end]);
					}
					write_markers(&mut text, sides, labels);
					open = None;
					settled = text.len();
					text.extend_from_slice(&clean[end + 1..]);
				}
				(Piece::Clean(clean), None) => text.extend_from_slice(clean),
			}
		}
		if let Some(sides) = &open {
			write_markers(&mut text, sides, labels);
		}
		text
	}
}

/// Writes one clash between conflict markers: ours, the base and theirs.
fn write_markers(text: &mut Vec<u8>, [ours, base, theirs]: &[Vec<u8>; 3], labels: &Labels<'_>) {
	write_marker(text, "<<<<<<<", labels.ours);
	write_side(text, ours);
	write_marker(text, "|||||||", labels.base);
	write_side(text, base);
	write_marker(text, "=======", "");
	write_side(text, theirs);
	write_marker(text, ">>>>>>>", labels.theirs);
}

/// Writes a conflict marker's line.
fn write_marker(text: &mut Vec<u8>, marker: &str, label: &str) {
	text.extend_from_slice(marker.as_bytes());
	if !label.is_empty() {
		text.push(b' ');
		text.extend_from_slice(label.as_bytes());
	}
	text.push(b'\n');
}

/// Writes one side of a clash, ended by a line feed.
fn write_side(text: &mut Vec<u8>, side: &[u8]) {
	text.extend_from_slice(side);
	if side.last().is_some_and(|&byte| byte != b'\n') {
		text.push(b'\n');
	}
}

impl Side {
	/// Where the side is in the arrays of a merge: the base, ours, theirs.
	const fn index(self) -> usize {
		match self {
			Self::Base => 0,
			Self::Ours => 1,
			Self::Theirs => 2,
		}
	}
}

impl Clash {
	/// The text of one side.
	#[must_use]
	pub fn side(&self, side: Side) -> &[u8] {
		match side {
			Side::Base => &self.base,
			Side::Ours => &self.ours,
			Side::Theirs => &self.theirs,
		}
	}

	/// Ours, the base and theirs, in the order that markers write them.
	fn parts(&self) -> [&[u8]; 3] {
		[&self.ours, &self.base, &self.theirs]
	}
}

/// Merges the changes that two sides made to a text: `ours` and `theirs`, each made from
/// `base`.
///
/// - **By lines,** each with its line feed: a run of lines that one side changed takes its
///   change, and one that both changed alike takes it once.
/// - **Then by words,** where both sides changed a run of lines apart and the three texts
///   of the run are UTF-8: its words, as Unicode's word boundaries part them, merge as its
///   lines did. Text that is not UTF-8 merges by lines alone.
/// - **What clashes:** changes of either side that overlap or touch, unless they are alike.
///   So two insertions at one place clash, and so does a change next to a deletion.
///
/// The merge treats both sides alike: swapping them swaps the sides of each clash and
/// changes nothing else.
///
/// ```
/// use nibkeep_merge::merge;
///
/// let base = "Mix flor, milk and two eggs. Fry on a hot pan.\n";
/// let phone = "Mix flour, milk and two eggs. Fry on a hot pan.\n";
/// let laptop = "Mix flor, milk and two eggs. Fry on a hot pan. Serve with jam.\n";
/// let merged = merge(base.as_bytes(), phone.as_bytes(), laptop.as_bytes());
/// assert_eq!(
///     merged.text().unwrap(),
///     b"Mix flour, milk and two eggs. Fry on a hot pan. Serve with jam.\n"
/// );
/// ```
#[must_use]
pub fn merge(base: &[u8], ours: &[u8], theirs: &[u8]) -> Merged {
	let mut budget = Budget::new();
	let mut pieces = Pieces::default();
	let split = [base, ours, theirs].map(lines);
	for region in regions(&split[0], &split[1], &split[2], &mut budget) {
		match region {
			Region::Same(side, range) => pieces.clean(&split[side.index()][range].concat()),
			Region::Clash(ranges) => {
				let texts = [0, 1, 2].map(|side| split[side][ranges[side].clone()].concat());
				if let [Ok(base), Ok(ours), Ok(theirs)] =
					texts.each_ref().map(|text| std::str::from_utf8(text))
				{
					merge_words([base, ours, theirs], &mut budget, &mut pieces);
				} else {
					let [base, ours, theirs] = texts;
					pieces.clash(Clash { base, ours, theirs });
				}
			}
		}
	}
	Merged {
		pieces: pieces.pieces,
	}
}

/// Merges by words three texts whose lines clashed.
fn merge_words(texts: [&str; 3], budget: &mut Budget, pieces: &mut Pieces) {
	let words = texts.map(|text| text.split_word_bounds().collect::<Vec<&str>>());
	for region in regions(&words[0], &words[1], &words[2], budget) {
		match region {
			Region::Same(side, range) => {
				pieces.clean(words[side.index()][range].concat().as_bytes());
			}
			Region::Clash(ranges) => {
				let [base, ours, theirs] =
					[0, 1, 2].map(|side| words[side][ranges[side].clone()].concat().into_bytes());
				pieces.clash(Clash { base, ours, theirs });
			}
		}
	}
}

/// The lines of a text, each with the line feed that ends it; the last one has none if the
/// text does not end with one.
///
/// ```
/// assert_eq!(nibkeep_merge::lines(b"one\r\ntwo"), [&b"one\r\n"[..], b"two"]);
/// ```
#[must_use]
pub fn lines(text: &[u8]) -> Vec<&[u8]> {
	text.split_inclusive(|&byte| byte == b'\n').collect()
}

/// The pieces of a merge as they are found, the clean ones joined.
#[derive(Default)]
struct Pieces {
	pieces: Vec<Piece>,
}

impl Pieces {
	fn clean(&mut self, text: &[u8]) {
		if text.is_empty() {
			return;
		}
		if let Some(Piece::Clean(last)) = self.pieces.last_mut() {
			last.extend_from_slice(text);
		} else {
			self.pieces.push(Piece::Clean(text.to_vec()));
		}
	}

	fn clash(&mut self, clash: Clash) {
		self.pieces.push(Piece::Clash(clash));
	}
}

/// A run of tokens in a three-way merge.
#[derive(Debug)]
enum Region {
	/// Tokens taken from one side: unchanged ones from the base, changed ones from the side
	/// that changed them, ours where both changed them alike.
	Same(Side, Range<usize>),
	/// Tokens that the sides changed apart, in the base, ours and theirs.
	Clash([Range<usize>; 3]),
}

/// The runs of a three-way merge of sequences of tokens.
fn regions<T: Hash + Eq>(base: &[T], ours: &[T], theirs: &[T], budget: &mut Budget) -> Vec<Region> {
	let changes = [
		diff_within(base, ours, budget),
		diff_within(base, theirs, budget),
	];
	let mut regions = Vec::new();
	// Where the base, ours and theirs have been merged up to.
	let mut at = [0, 0, 0];
	let mut next = [0, 0];
	loop {
		let starts = [0, 1].map(|side| changes[side].get(next[side]).map(|hunk| hunk.old.start));
		let start = match starts {
			[Some(mine), Some(other)] => mine.min(other),
			[Some(start), None] | [None, Some(start)] => start,
			[None, None] => break,
		};
		// The hunks of either side that overlap or touch the run, which grows with them.
		let first = next;
		let mut end = start;
		loop {
			let joining = (0..2).find(|&side| {
				changes[side]
					.get(next[side])
					.is_some_and(|hunk| hunk.old.start <= end)
			});
			let Some(side) = joining else { break };
			end = end.max(changes[side][next[side]].old.end);
			next[side] += 1;
		}
		if start > at[0] {
			regions.push(Region::Same(Side::Base, at[0]..start));
			let same = start - at[0];
			at = at.map(|position| position + same);
		}
		// Each side's text over the run: its unchanged tokens, and what its hunks put in.
		let ends = [0, 1].map(|side| {
			let hunks: &[Hunk] = &changes[side][first[side]..next[side]];
			let old: usize = hunks.iter().map(|hunk| hunk.old.len()).sum();
			let new: usize = hunks.iter().map(|hunk| hunk.new.len()).sum();
			at[side + 1] + (end - start - old) + new
		});
		let ranges = [start..end, at[1]..ends[0], at[2]..ends[1]];
		let region = if first[0] == next[0] {
			Region::Same(Side::Theirs, ranges[2].clone())
		} else if first[1] == next[1] || ours[ranges[1].clone()] == theirs[ranges[2].clone()] {
			Region::Same(Side::Ours, ranges[1].clone())
		} else {
			Region::Clash(ranges)
		};
		regions.push(region);
		at = [end, ends[0], ends[1]];
	}
	if at[0] < base.len() {
		regions.push(Region::Same(Side::Base, at[0]..base.len()));
	}
	regions
}
