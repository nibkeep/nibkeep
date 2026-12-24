//! Finding what of a content older ones hold.

use std::io::Cursor;

use nibkeep_base::{Hash, cbor};
use nibkeep_versions::{Compared, MAX_PIECES, MAX_RECIPE_LEN, Piece, Recipe, compare};
use proptest::prelude::*;

use crate::{all, compared, noise, put_together};

/// How much more than the edit itself a recipe takes at most, for each edit: two references
/// and what a window hides.
const FOR_EACH: usize = 100;

/// The recipe of what was found that holds the new text itself.
fn recipe(found: &Compared, new: &[u8]) -> Recipe {
	found
		.recipe(Cursor::new(new))
		.expect("reads")
		.expect("a recipe")
}

fn size(new: &[u8], old: &[&[u8]]) -> usize {
	let found = compared(new, old, u64::MAX).expect("few parts");
	let recipe = recipe(&found, new);
	let taken = cbor::to_vec(&recipe).len();
	assert_eq!(put_together(recipe, &found, old), new);
	taken
}

#[test]
fn an_edit_takes_little_more_than_itself() {
	let old = noise(1, 5_000_000);
	let mut new = old.clone();
	new.splice(2_000_000..2_000_000, noise(2, 60));
	new.splice(3_000_000..3_000_500, noise(3, 10));
	new.remove(4_000_000);
	let taken = size(&new, &[&old]);
	assert!(taken < 70 + 3 * FOR_EACH, "{taken}");
	assert!(size(&old, &[&old]) < 60, "the same content is one range");
}

#[test]
fn what_moved_is_found() {
	let old = noise(1, 100_000);
	let mut new = old[60_000..].to_vec();
	new.extend_from_slice(&old[..60_000]);
	assert!(size(&new, &[&old]) < 80);
	// And from several contents, up to the ends of each.
	let other = noise(2, 100_000);
	let new = [&other[..], &old[..], &other[50_000..]].concat();
	assert!(size(&new, &[&old, &other]) < 150);
}

/// A reader that counts what is read of it.
struct Counted<'a>(&'a [u8], &'a mut usize);

impl std::io::Read for Counted<'_> {
	fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
		let count = self.0.read(buffer)?;
		*self.1 += count;
		Ok(count)
	}
}

#[test]
fn a_content_that_is_new_is_given_up_early() {
	let old = noise(1, 100_000);
	assert_eq!(compared(&noise(2, 100_000), &[&old], 50_000), None);
	let mut read = 0;
	let new = noise(2, 1_000_000);
	let bases = vec![nibkeep_versions::Base {
		content: nibkeep_base::Hash::of(&old),
		reader: std::io::Cursor::new(old),
	}];
	let found = compare(Counted(&new, &mut read), bases, 10_000).expect("reads");
	assert_eq!(found, None);
	assert!(read < 200_000, "{read}");
}

#[test]
fn runs_of_one_byte_take_no_time_and_little_room() {
	let old = vec![0; 3_000_000];
	let mut new = old.clone();
	new[1_000_000] = 1;
	new.extend(vec![0; 1_000_000]);
	assert!(size(&new, &[&old]) < 400);
}

#[test]
fn small_and_empty_contents_are_no_trouble() {
	assert!(compared(b"", &[b""], 0).is_some());
	assert!(compared(b"", &[], 0).is_some());
	assert_eq!(compared(b"new", &[], 2), None);
	let found = compared(b"new", &[b"old"], 3).expect("a recipe");
	let recipe = recipe(&found, b"new");
	assert_eq!(recipe.pieces(), [Piece::New(b"new".to_vec())]);
	assert_eq!(put_together(recipe, &found, &[b"old"]), b"new");
}

#[test]
fn new_text_goes_into_a_content_of_its_own() {
	// More of it than is held at a time, before, between and after what the older one holds.
	let old = noise(1, 400_000);
	let texts = [noise(2, 900_000), noise(3, 300_000), noise(4, 5)];
	let new = [
		&texts[0][..],
		&old[..200_000],
		&texts[1],
		&old[200_000..],
		&texts[2],
	]
	.concat();
	let found = compared(&new, &[&old], u64::MAX).expect("few parts");
	assert_eq!(found.new_text_len(), 1_200_005);
	assert_eq!(
		found.recipe(Cursor::new(&new)).expect("reads"),
		None,
		"too long"
	);
	let text = all(found.new_text(Cursor::new(&new)));
	assert_eq!(text, texts.concat());
	let recipe = found.recipe_with(Hash::of(&text)).expect("a recipe");
	assert!(cbor::to_vec(&recipe).len() < 200);
	assert_eq!(recipe.contents(), [Hash::of(&text), Hash::of(&old)]);
	assert_eq!(put_together(recipe, &found, &[&old, &text]), new);
	// One that is shorter by the time that its new text is read.
	let mut read = found.new_text(Cursor::new(&new[..new.len() - 1]));
	assert!(std::io::copy(&mut read, &mut std::io::sink()).is_err());
}

#[test]
fn no_more_is_new_than_may_be() {
	let old = noise(1, 100_000);
	let new = [&old[..], &noise(2, 300_000)].concat();
	assert!(compared(&new, &[&old], 300_000).is_some());
	assert_eq!(compared(&new, &[&old], 299_999), None);
}

#[test]
fn more_parts_than_a_recipe_has_are_given_up() {
	let old = noise(1, 300 * (MAX_PIECES / 2 + 10));
	let mut new = old.clone();
	for at in (150..new.len()).step_by(300) {
		new[at] ^= 1;
	}
	assert_eq!(compared(&new, &[&old], u64::MAX), None);
	let less = &new[..300 * (MAX_PIECES / 4)];
	let found = compared(less, &[&old], u64::MAX).expect("few parts");
	let recipe = recipe(&found, less);
	assert!(cbor::to_vec(&recipe).len() < MAX_RECIPE_LEN);
	assert_eq!(put_together(recipe, &found, &[&old]), less);
}

/// A content made of words, so that parts of it repeat.
fn text(words: &[u8]) -> Vec<u8> {
	(words.iter())
		.flat_map(|word| format!("word {} of a line, {word}\n", word % 7).into_bytes())
		.collect()
}

proptest! {
	#[test]
	fn whatever_changed_the_recipe_gives_the_new_content(
		words in prop::collection::vec(any::<u8>(), 0..400),
		edits in prop::collection::vec((any::<prop::sample::Index>(), 0..200_usize, prop::collection::vec(any::<u8>(), 0..100)), 0..6),
		doubled in any::<bool>(),
	) {
		let old = text(&words);
		let mut new = old.clone();
		for (at, gone, put) in edits {
			let at = at.index(new.len() + 1);
			let end = (at + gone).min(new.len());
			new.splice(at..end, put);
		}
		let half = old.len() / 2;
		let bases: Vec<&[u8]> = if doubled { vec![&old[half..], b"", &old[..half]] } else { vec![&old] };
		let found = compared(&new, &bases, u64::MAX).expect("few parts");
		prop_assert_eq!(found.length, new.len() as u64);
		prop_assert_eq!(found.content, Hash::of(&new));
		let recipe = recipe(&found, &new);
		let read = cbor::from_slice(&cbor::to_vec(&recipe)).expect("reads");
		prop_assert_eq!(&recipe, &read);
		prop_assert_eq!(put_together(recipe, &found, &bases), new.clone());
		let text = all(found.new_text(Cursor::new(&new)));
		prop_assert_eq!(text.len() as u64, found.new_text_len());
		let apart = found.recipe_with(Hash::of(&text)).expect("a recipe");
		let bases = [&bases[..], &[&text]].concat();
		prop_assert_eq!(put_together(apart, &found, &bases), new);
	}
}
