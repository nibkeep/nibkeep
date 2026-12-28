//! Tests of recipes and packs: their forms, reading by them, making them, and finding what
//! changed.

mod compare;
mod pack;
mod recipe;

use std::io::{Cursor, Read};

use nibkeep_base::Hash;
use nibkeep_versions::{Base, Compared, Recipe, RecipeReader, compare};

/// Finds what of `new` the older contents hold.
fn compared(new: &[u8], old: &[&[u8]], most_new: u64) -> Option<Compared> {
	let bases = (old.iter())
		.map(|content| Base {
			content: Hash::of(content),
			reader: Cursor::new(content.to_vec()),
		})
		.collect();
	compare(new, bases, most_new).expect("reads")
}

/// What a recipe of what was found gives, read from the older contents.
fn put_together(recipe: Recipe, found: &Compared, old: &[&[u8]]) -> Vec<u8> {
	let sources = (recipe.contents().iter())
		.map(|hash| {
			let content = old.iter().find(|content| Hash::of(content) == *hash);
			Cursor::new(content.expect("one of them").to_vec())
		})
		.collect();
	let reader = RecipeReader::new(recipe, sources, found.content, found.length);
	all(reader.expect("goes together"))
}

/// Everything that a reader gives.
fn all(mut reader: impl Read) -> Vec<u8> {
	let mut bytes = Vec::new();
	reader.read_to_end(&mut bytes).expect("reads");
	bytes
}

/// Bytes that look like nothing, the same for each seed.
fn noise(seed: u64, length: usize) -> Vec<u8> {
	let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
	(0..length)
		.map(|_| {
			state ^= state << 13;
			state ^= state >> 7;
			state ^= state << 17;
			state.to_le_bytes()[3]
		})
		.collect()
}
