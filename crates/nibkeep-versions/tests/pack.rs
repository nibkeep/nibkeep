//! The form of a pack, reading from one, comparing it with recipes, and making one.

use std::collections::BTreeMap;
use std::io::{Cursor, ErrorKind, Read};
use std::time::{Duration, Instant};

use nibkeep_base::Hash;
use nibkeep_base::cbor::{self, Value};
use nibkeep_versions::{Added, Base, MAX_LISTS_LEN, Pack, Packing, Piece, Recipe};
use proptest::prelude::*;

use crate::{all, compared, noise};

/// Comparing without a limit or a stop.
const FREELY: (u64, &dyn Fn() -> bool) = (u64::MAX, &|| false);

fn number(number: u64) -> Value {
	cbor::from_slice(&cbor::to_vec(&number)).expect("a number")
}

/// A pack of these contents, each with its length and its list of pieces, and this text.
fn written(contents: &[(Hash, u64, &[u8])], text: &[u8]) -> Vec<u8> {
	let entries = (contents.iter())
		.map(|(content, length, list)| {
			Value::Array(vec![
				Value::Bytes(content.to_multihash()),
				number(*length),
				number(list.len() as u64),
			])
		})
		.collect();
	let mut pack = cbor::encode(&Value::Array(vec![number(1), Value::Array(entries)]));
	for (_, _, list) in contents {
		pack.extend(*list);
	}
	pack.extend(text);
	pack
}

fn read(pack: &[u8]) -> Option<Pack> {
	Pack::read(Cursor::new(pack)).expect("reads")
}

/// What a pack gives for a content.
fn content(pack: &[u8], content: &Hash) -> Option<Vec<u8>> {
	let reader = read(pack)?.reader(content, Cursor::new(pack));
	reader.expect("reads").map(all)
}

/// The contents that were added to a pack being made, whole or by a recipe.
#[derive(Default)]
struct Made {
	packing: Packing,
	whole: BTreeMap<Hash, Vec<u8>>,
	last: Option<Vec<u8>>,
}

impl Made {
	/// Adds a content whole, compared with the one added last.
	fn whole(&mut self, content: &[u8]) {
		let before = self.last.take().map(|last| Base {
			content: Hash::of(&last),
			reader: Cursor::new(last),
		});
		let reader = Cursor::new(content.to_vec());
		let added = self.packing.add(Hash::of(content), reader, before);
		assert_eq!(added.expect("reads"), Added::Held);
		self.whole.insert(Hash::of(content), content.to_vec());
		self.last = Some(content.to_vec());
	}

	fn by_recipe(&mut self, content: &[u8], recipe: &Recipe) {
		assert_eq!(
			self.packing.add_by_recipe(Hash::of(content), recipe),
			Added::Held
		);
		self.last = Some(content.to_vec());
	}

	fn pack(self) -> Vec<u8> {
		let packed = self.packing.finish();
		let length = packed.len();
		let sources = (packed.sources().iter())
			.map(|source| Cursor::new(self.whole[source].clone()))
			.collect();
		let pack = all(packed.reader(sources).expect("its sources"));
		assert_eq!(pack.len() as u64, length);
		pack
	}
}

#[test]
fn a_pack_has_the_form_that_the_specification_gives() {
	let first = b"The first line of a file, which stays as it was.\n".repeat(4);
	let line = b"And one that came with the next version.\n";
	let second = [&first[..], line].concat();
	let recipe = Recipe::new(
		&[Hash::of(&first)],
		[
			Piece::Taken {
				content: 0,
				start: 0,
				length: 196,
			},
			Piece::New(line.to_vec()),
		],
	)
	.expect("a recipe");
	let mut made = Made::default();
	made.whole(&first);
	made.by_recipe(&second, &recipe);
	let pack = made.pack();
	// The start and the length of each piece, 7 bits in a byte: 196 is 0xc4 0x01. The second
	// version's text goes on where the first one's ends, so it is one piece of 237 bytes.
	let expected = written(
		&[
			(Hash::of(&first), 196, &[0, 0xc4, 1]),
			(Hash::of(&second), 237, &[0, 0xed, 1]),
		],
		&second,
	);
	assert_eq!(pack, expected);
	let held = read(&pack).expect("a pack");
	assert_eq!(
		held.contents().collect::<Vec<_>>(),
		[(&Hash::of(&first), 196), (&Hash::of(&second), 237)]
	);
	assert_eq!(held.length_of(&Hash::of(&second)), Some(237));
	assert_eq!(held.length_of(&Hash::of(line)), None);
	assert_eq!(content(&pack, &Hash::of(&first)), Some(first));
	assert_eq!(content(&pack, &Hash::of(&second)), Some(second));
	assert_eq!(content(&pack, &Hash::of(line)), None);
}

#[test]
fn what_has_not_the_form_of_a_pack_holds_nothing() {
	let (one, two) = (Hash::of(b"one"), Hash::of(b"two"));
	let good = written(&[(one, 3, &[0, 3]), (two, 3, &[3, 3])], b"onetwo");
	assert_eq!(content(&good, &two), Some(b"two".to_vec()));
	// One that ends in its start, or in its lists.
	let start = good.len() - 6;
	for length in 0..start {
		assert!(read(&good[..length]).is_none(), "{length} bytes");
	}
	// One whose text ends early lacks what comes after.
	let short = &good[..good.len() - 1];
	assert_eq!(content(short, &one), Some(b"one".to_vec()));
	assert_eq!(content(short, &two), None);
	// Another number, a longer form of a number, and no array.
	for (at, byte) in [(1, 2), (0, 0x83), (2, 0x42), (0, 0xa1)] {
		let mut bad = good.clone();
		bad[at] = byte;
		assert!(read(&bad).is_none(), "byte {at}");
	}
	let mut longer = good.clone();
	longer.splice(2..3, [0x98, 2]);
	assert!(read(&longer).is_none());
	// One content twice, and lists that are more than a pack may have.
	assert!(read(&written(&[(one, 3, &[0, 3]), (one, 3, &[0, 3])], b"one")).is_none());
	let many = Value::Array(vec![
		number(1),
		Value::Array(vec![Value::Array(vec![
			Value::Bytes(one.to_multihash()),
			number(3),
			number(MAX_LISTS_LEN as u64 + 1),
		])]),
	]);
	assert!(read(&cbor::encode(&many)).is_none());
	// Many contents, said and not there.
	assert!(read(&[0x82, 1, 0x9a, 0, 1, 0, 0]).is_none());
	assert!(read(&[0x82, 1, 0x9b, 255, 255, 255, 255, 255, 255, 255, 255]).is_none());
	assert!(read(&[]).is_none());
	assert!(read(&noise(1, 5000)).is_none());
}

#[test]
fn a_content_whose_list_or_text_is_wrong_is_not_read() {
	let content_of = |length, list: &[u8]| {
		let pack = written(&[(Hash::of(b"one"), length, list)], b"onetwo");
		let held = read(&pack).expect("a pack");
		let reader = held.reader(&Hash::of(b"one"), Cursor::new(&pack[..]));
		reader.expect("reads").map(|mut reader| {
			let mut bytes = Vec::new();
			reader.read_to_end(&mut bytes).map(|_| bytes)
		})
	};
	assert_eq!(
		content_of(3, &[0, 3]).expect("a list").ok(),
		Some(b"one".to_vec())
	);
	for (length, list) in [
		(3, &[0, 2][..]),
		(3, &[0, 3, 0, 3]),
		(3, &[4, 3]),
		(3, &[0]),
		(3, &[0, 0, 0, 3]),
		(3, &[0, 0x83, 0]),
		(3, &[]),
	] {
		assert!(content_of(length, list).is_none(), "{list:?}");
	}
	// Another text of the same length is found out as it was read.
	let wrong = content_of(3, &[3, 3]).expect("a list");
	assert_eq!(
		wrong.map_err(|error| error.kind()),
		Err(ErrorKind::InvalidData)
	);
}

#[test]
fn a_content_that_is_not_what_its_hash_says_is_not_packed() {
	let (old, new) = (noise(1, 5000), noise(2, 5000));
	let mut packing = Packing::default();
	let named = Hash::of(b"something else");
	let reader = |bytes: &[u8]| Cursor::new(bytes.to_vec());
	assert_eq!(
		packing.add(named, reader(&old), None).expect("reads"),
		Added::Not
	);
	assert_eq!(
		packing
			.add(Hash::of(&old), reader(&old), None)
			.expect("reads"),
		Added::Held
	);
	let before = Base {
		content: Hash::of(&old),
		reader: reader(&old),
	};
	assert_eq!(
		packing
			.add(named, reader(&new), Some(before))
			.expect("reads"),
		Added::Not
	);
	assert_eq!(packing.len(), 1);
	assert_eq!(packing.text_length(), 5000);
	// A recipe over what the pack does not hold, or past its end.
	let taken = |of: &[u8], length| {
		let piece = Piece::Taken {
			content: 0,
			start: 1,
			length,
		};
		Recipe::new(&[Hash::of(of)], [piece]).expect("a recipe")
	};
	assert_eq!(packing.add_by_recipe(named, &taken(&new, 10)), Added::Not);
	assert_eq!(packing.add_by_recipe(named, &taken(&old, 5000)), Added::Not);
	assert_eq!(
		packing.add_by_recipe(named, &taken(&old, 4999)),
		Added::Held
	);
}

#[test]
fn a_pack_put_together_otherwise_is_compared_by_its_text() {
	let old = noise(3, 3000);
	let new = [&old[..1500], b"between", &old[1500..]].concat();
	let found = compared(&new, &[&old], u64::MAX).expect("found");
	let recipe = found.recipe(Cursor::new(&new[..])).expect("reads");
	let recipe = recipe.expect("a recipe");
	// Each version is in the text by itself.
	let pack_of = |new: &[u8]| {
		let list_of = |start: u64, length: usize| {
			let mut list = Vec::new();
			for mut number in [start, length as u64] {
				while number >= 128 {
					list.push(u8::try_from(number % 128).expect("bits") | 128);
					number /= 128;
				}
				list.push(u8::try_from(number).expect("bits"));
			}
			list
		};
		written(
			&[
				(Hash::of(&old), 3000, &list_of(0, 3000)),
				(found.content, new.len() as u64, &list_of(3000, new.len())),
			],
			&[&old[..], new].concat(),
		)
	};
	let gives = |pack: &[u8]| {
		let held = read(pack).expect("a pack");
		let mut comparing = held.comparing(Cursor::new(pack), FREELY);
		let first = comparing.gives(&found.content, &recipe).expect("reads");
		let read = comparing.bytes_read();
		let again = comparing.gives(&found.content, &recipe).expect("reads");
		assert_eq!(first, again);
		(first, read, comparing.bytes_read() - read)
	};
	// What was compared is not read again, but for the new text.
	assert_eq!(gives(&pack_of(&new)), (Some(true), 6007, 7));
	for at in [0, 1499, 1503, 3006] {
		let mut wrong = new.clone();
		wrong[at] ^= 1;
		assert_eq!(gives(&pack_of(&wrong)).0, Some(false), "byte {at}");
	}
	assert_eq!(gives(&pack_of(&new[..3006])).0, Some(false));
	// One without the content that the recipe names tells nothing, and one without the version
	// does not give it.
	let alone = written(&[(found.content, 3, &[0, 3])], b"one");
	assert_eq!(gives(&alone).0, Some(false));
	let mut list = vec![0];
	list.extend([0xbf, 0x17]);
	let alone = written(&[(found.content, 3007, &list)], &new);
	assert_eq!(gives(&alone).0, None);
	assert_eq!(gives(&written(&[], b"")).0, Some(false));
}

/// An edit of a text of lines: at which line, how many go, and what comes.
fn edits() -> impl Strategy<Value = Vec<(prop::sample::Index, usize, Vec<String>)>> {
	let line = prop_oneof![
		3 => "[a-z ]{0,40}\n",
		1 => Just("the same line again\n".to_owned()),
		1 => "[a-z]{200,900}\n",
	];
	let edit = (
		any::<prop::sample::Index>(),
		0_usize..4,
		prop::collection::vec(line, 0..4),
	);
	prop::collection::vec(edit, 1..40)
}

proptest! {
	#![proptest_config(ProptestConfig::with_cases(256))]

	/// The versions of a file, kept as the engine keeps them, whole now and then and by recipes
	/// between, all come back from their pack, which holds what they share once.
	#[test]
	fn every_version_comes_back_from_its_pack(
		edits in edits(),
		whole_after in 1_usize..12,
	) {
		let mut lines: Vec<String> = (0..60)
			.map(|n| format!("line {n}: {:x?}\n", noise(n, 20)))
			.collect();
		let mut versions = vec![lines.concat().into_bytes()];
		for (at, gone, come) in edits {
			let at = at.index(lines.len() + 1);
			let end = (at + gone).min(lines.len());
			lines.splice(at..end, come);
			versions.push(lines.concat().into_bytes());
		}
		let mut made = Made::default();
		let mut recipes = Vec::new();
		let mut base = &versions[0];
		for (n, version) in versions.iter().enumerate() {
			if n % whole_after == 0 {
				made.whole(version);
				base = version;
				continue;
			}
			let found = compared(version, &[base], u64::MAX).expect("found");
			let recipe = found.recipe(Cursor::new(&version[..])).expect("reads");
			let recipe = recipe.expect("a recipe");
			made.by_recipe(version, &recipe);
			recipes.push((Hash::of(version), recipe));
		}
		let text = made.packing.text_length();
		let pack = made.pack();
		let held = read(&pack).expect("a pack");
		for version in &versions {
			let given = content(&pack, &Hash::of(version));
			prop_assert_eq!(given.as_ref(), Some(version));
			prop_assert_eq!(held.length_of(&Hash::of(version)), Some(version.len() as u64));
		}
		// They come back by comparing too, which reads nothing but the recipes' new text, unless
		// the file came back to a content that it had before. The pack holds that as it was made
		// first, and the recipe may take it from elsewhere, so both places are read.
		let mut comparing = held.comparing(Cursor::new(&pack[..]), FREELY);
		let mut most_read = 0;
		for (version, recipe) in &recipes {
			prop_assert_eq!(comparing.gives(version, recipe).expect("reads"), Some(true));
			let times = versions.iter().filter(|other| Hash::of(other) == *version).count();
			most_read += if times > 1 { 2 * recipe.length() } else { new_text(recipe) };
		}
		prop_assert!(comparing.bytes_read() <= most_read);
		// No more text than the first version, and what each later one brought: as it was kept, by
		// a recipe over the last whole one, or whole, compared with the one before it.
		let whole: u64 = (versions.windows(2).enumerate())
			.filter(|(n, _)| (n + 1) % whole_after == 0)
			.map(|(_, pair)| {
				let found = compared(&pair[1], &[&pair[0]], u64::MAX).expect("found");
				found.new_text_len()
			})
			.sum();
		let by_recipe: u64 = recipes.iter().map(|(_, recipe)| new_text(recipe)).sum();
		prop_assert!(text <= versions[0].len() as u64 + whole + by_recipe);
	}
}

/// How much new text a recipe holds.
fn new_text(recipe: &Recipe) -> u64 {
	(recipe.pieces().iter())
		.map(|piece| match piece {
			Piece::New(text) => text.len() as u64,
			Piece::Taken { .. } => 0,
		})
		.sum()
}

#[test]
fn what_recipes_bring_again_is_in_a_pack_once() {
	let (above, below) = (noise(4, 3000), noise(5, 3000));
	let first = [&above[..], &below].concat();
	let mut made = Made::default();
	made.whole(&first);
	// Someone writes on in the middle: each recipe over the first version holds all of it.
	let written = noise(6, 2000);
	let mut brought = 0;
	for length in (200..=2000).step_by(200) {
		let version = [&above[..], &written[..length], &below].concat();
		let found = compared(&version, &[&first], u64::MAX).expect("found");
		let recipe = found.recipe(Cursor::new(&version[..])).expect("reads");
		let recipe = recipe.expect("a recipe");
		brought += new_text(&recipe);
		made.by_recipe(&version, &recipe);
	}
	assert_eq!(brought, 11_000);
	assert_eq!(made.packing.text_length(), 6000 + 2000);
	// Then an edit elsewhere, after which the recipe holds the same text again.
	let version = [&above[..1000], b"!", &above[1000..], &written, &below].concat();
	let found = compared(&version, &[&first], u64::MAX).expect("found");
	let recipe = found.recipe(Cursor::new(&version[..])).expect("reads");
	made.by_recipe(&version, &recipe.expect("a recipe"));
	assert_eq!(made.packing.text_length(), 6000 + 2000 + 1);
}

#[test]
fn an_empty_version_is_in_a_pack_too() {
	let mut made = Made::default();
	made.whole(b"");
	made.whole(b"text\n");
	let recipe = Recipe::new(&[], []).expect("a recipe");
	let pack = made.pack();
	assert_eq!(content(&pack, &Hash::of(b"")), Some(Vec::new()));
	let held = read(&pack).expect("a pack");
	let mut comparing = held.comparing(Cursor::new(&pack[..]), FREELY);
	assert_eq!(
		comparing.gives(&Hash::of(b""), &recipe).expect("reads"),
		Some(true)
	);
}

/// Adds a content of 1,000 pieces to `packing`, taken in turn from the two ends of a first one,
/// and returns its hash.
fn in_many_pieces(packing: &mut Packing) -> Hash {
	let first = noise(7, 4000);
	let hash = Hash::of(&first);
	let added = packing.add(hash, Cursor::new(first.clone()), None);
	assert_eq!(added.expect("reads"), Added::Held);
	let taken = |start: u64| Piece::Taken {
		content: 0,
		start,
		length: 1,
	};
	let turns = (0..500).flat_map(|n| [taken(n), taken(3999 - n)]);
	let recipe = Recipe::new(&[hash], turns).expect("a recipe");
	let content: Vec<u8> = (0..500).flat_map(|n| [first[n], first[3999 - n]]).collect();
	let hash = Hash::of(&content);
	assert_eq!(packing.add_by_recipe(hash, &recipe), Added::Held);
	hash
}

#[test]
fn a_recipe_that_takes_a_content_many_times_is_left_at_the_limit() {
	let mut packing = Packing::default();
	let many = in_many_pieces(&mut packing);
	let recipe = |times: usize| {
		// Something between them, so that the pieces of the recipe are not one.
		let whole = Piece::Taken {
			content: 0,
			start: 0,
			length: 1000,
		};
		let pieces = (0..times).flat_map(|_| [whole.clone(), Piece::New(b"-".to_vec())]);
		Recipe::new(&[many], pieces).expect("a recipe")
	};
	// 1,001 pieces for each time: 1,048,576 are the most, and this would be 32,800,000.
	let started = Instant::now();
	let text = packing.text_length();
	assert_eq!(
		packing.add_by_recipe(Hash::of(b"too many"), &recipe(32_768)),
		Added::Not
	);
	assert!(started.elapsed() < Duration::from_secs(5));
	assert_eq!((packing.len(), packing.text_length()), (2, text));
	assert_eq!(
		packing.add_by_recipe(Hash::of(b"a few"), &recipe(20)),
		Added::Held
	);
}

#[test]
fn a_pack_being_made_takes_only_so_many_pieces_together() {
	let mut packing = Packing::default();
	let many = in_many_pieces(&mut packing);
	let taken = |content, length| Piece::Taken {
		content,
		start: 0,
		length,
	};
	// 1,000,000 pieces, less those that go on from the one before.
	let million = Recipe::new(
		&[many, Hash::of(&noise(7, 4000))],
		(0..1000).flat_map(|_| [taken(0, 1000), taken(1, 7)]),
	);
	let million = million.expect("a recipe");
	for n in 0_u32..8 {
		let hash = Hash::of(&n.to_be_bytes());
		assert_eq!(packing.add_by_recipe(hash, &million), Added::Held);
	}
	assert_eq!(
		packing.add_by_recipe(Hash::of(b"the ninth"), &million),
		Added::Full
	);
}

#[test]
fn comparing_ends_at_its_limit_and_when_stopped() {
	// The pack has each content twice in its text, once for the version and once for the
	// content that the recipe takes it from, a byte at a time from its end on.
	let old = noise(8, 3000);
	let new: Vec<u8> = old.iter().rev().copied().collect();
	let pack = written(
		&[
			(Hash::of(&old), 3000, &[0, 0xb8, 0x17]),
			(Hash::of(&new), 3000, &[0xb8, 0x17, 0xb8, 0x17]),
		],
		&[&old[..], &new].concat(),
	);
	let backwards = (0..3000).rev().map(|start| Piece::Taken {
		content: 0,
		start,
		length: 1,
	});
	let recipe = Recipe::new(&[Hash::of(&old)], backwards).expect("a recipe");
	let held = read(&pack).expect("a pack");
	let gives = |limits| {
		let mut comparing = held.comparing(Cursor::new(&pack[..]), limits);
		let first = comparing.gives(&Hash::of(&new), &recipe).expect("reads");
		(first, comparing.bytes_read())
	};
	assert_eq!(gives(FREELY), (Some(true), 6000));
	// The whole block that is opened counts, and each look, as well as what is read.
	let (first, read) = gives(((1 << 20) + 50_000, FREELY.1));
	assert_eq!(first, None);
	assert!((1_000..2_000).contains(&read), "{read}");
	assert_eq!(gives((1 << 20, FREELY.1)), (None, 0));
	assert_eq!(gives((u64::MAX, &|| true)), (None, 0));
}
