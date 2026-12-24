//! The form of a recipe, and reading by one.

use std::io::{Cursor, ErrorKind, Read, Seek, SeekFrom};

use nibkeep_base::Hash;
use nibkeep_base::cbor::{self, Value};
use nibkeep_versions::{MAX_PIECES, MAX_RECIPE_LEN, Piece, Recipe, RecipeReader};

use crate::all;

fn taken(content: usize, start: u64, length: u64) -> Piece {
	Piece::Taken {
		content,
		start,
		length,
	}
}

fn new(text: &str) -> Piece {
	Piece::New(text.as_bytes().to_vec())
}

#[test]
fn a_recipe_has_the_form_that_the_specification_gives() {
	let hash = Hash::of(b"a file");
	let recipe = Recipe::new(
		&[hash],
		[taken(0, 0, 5000), new("a line\n"), taken(0, 5000, 7000)],
	)
	.expect("a recipe");
	let int = |number: u64| cbor::from_slice::<Value>(&cbor::to_vec(&number)).expect("a number");
	let written = Value::Array(vec![
		Value::Array(vec![Value::Bytes(hash.to_multihash())]),
		Value::Array(vec![
			Value::Array(vec![int(0), int(0), int(5000)]),
			Value::Bytes(b"a line\n".to_vec()),
			Value::Array(vec![int(0), int(5000), int(7000)]),
		]),
	]);
	assert_eq!(cbor::to_vec(&recipe), cbor::encode(&written));
	assert_eq!(
		cbor::from_slice::<Recipe>(&cbor::to_vec(&recipe)),
		Ok(recipe.clone())
	);
	assert_eq!(recipe.length(), 12_007);
	assert_eq!(recipe.taken(), [12_000]);
}

#[test]
fn a_recipe_is_brought_into_its_form() {
	let (one, two, three) = (Hash::of(b"1"), Hash::of(b"2"), Hash::of(b"3"));
	let recipe = Recipe::new(
		&[one, two, three, two],
		[
			new(""),
			taken(3, 0, 5),
			taken(3, 5, 5),
			new("a"),
			new("b"),
			taken(0, 7, 1),
			taken(1, 9, 3),
			taken(2, 1, 0),
		],
	)
	.expect("a recipe");
	assert_eq!(recipe.contents(), [two, one], "in the order they are named");
	assert_eq!(
		recipe.pieces(),
		[taken(0, 0, 10), new("ab"), taken(1, 7, 1), taken(0, 9, 3)]
	);
	assert_eq!(recipe.taken(), [12, 1], "each byte once");
}

#[test]
fn what_breaks_the_form_is_no_recipe() {
	let (one, two) = (Hash::of(b"1"), Hash::of(b"2"));
	let bytes = |hash: &Hash| Value::Bytes(hash.to_multihash());
	let int = |number: u64| cbor::from_slice::<Value>(&cbor::to_vec(&number)).expect("a number");
	let range = |a, b, c| Value::Array(vec![int(a), int(b), int(c)]);
	let reads = |contents: Vec<Value>, pieces: Vec<Value>| {
		let value = Value::Array(vec![Value::Array(contents), Value::Array(pieces)]);
		cbor::from_slice::<Recipe>(&cbor::encode(&value)).is_ok()
	};
	assert!(reads(vec![], vec![]), "an empty content");
	assert!(reads(vec![bytes(&one)], vec![range(0, 0, 1)]));
	assert!(
		!reads(vec![bytes(&one)], vec![]),
		"a content that no piece names"
	);
	assert!(
		!reads(vec![bytes(&one)], vec![range(1, 0, 1)]),
		"no such content"
	);
	assert!(
		!reads(vec![bytes(&one)], vec![range(0, 0, 0)]),
		"an empty range"
	);
	assert!(!reads(vec![], vec![Value::Bytes(vec![])]), "an empty text");
	assert!(
		!reads(vec![bytes(&one)], vec![range(0, u64::MAX, 1)]),
		"past every end"
	);
	assert!(
		!reads(
			vec![bytes(&one), bytes(&two)],
			vec![range(1, 0, 1), range(0, 0, 1)]
		),
		"another order"
	);
	assert!(
		!reads(
			vec![bytes(&one), bytes(&one)],
			vec![range(0, 0, 1), range(1, 0, 1)]
		),
		"a content twice"
	);
	let many = |count: usize| (0..count as u64).map(|at| range(0, at * 2, 1)).collect();
	assert!(reads(vec![bytes(&one)], many(MAX_PIECES)));
	assert!(
		!reads(vec![bytes(&one)], many(MAX_PIECES + 1)),
		"too many pieces"
	);
	assert!(Recipe::new(&[], [Piece::New(vec![0; MAX_RECIPE_LEN - 100])]).is_some());
	assert!(
		Recipe::new(&[], [Piece::New(vec![0; MAX_RECIPE_LEN])]).is_none(),
		"too long"
	);
}

#[test]
fn a_reader_starts_anywhere_and_checks_what_it_reads() {
	let old: Vec<u8> = (0..=255).collect();
	let recipe = Recipe::new(
		&[Hash::of(&old)],
		[taken(0, 10, 100), new("new"), taken(0, 200, 50)],
	)
	.expect("a recipe");
	let whole = [&old[10..110], b"new", &old[200..250]].concat();
	let with = |old: &[u8], hash: Hash, length: u64| {
		RecipeReader::new(
			recipe.clone(),
			vec![Cursor::new(old.to_vec())],
			hash,
			length,
		)
	};
	let mut reader = with(&old, Hash::of(&whole), 153).expect("goes together");
	assert_eq!(reader.len(), 153);
	for start in [0, 5, 99, 100, 101, 103, 152, 153, 400] {
		reader.seek(SeekFrom::Start(start as u64)).expect("seeks");
		let mut rest = Vec::new();
		reader.read_to_end(&mut rest).expect("reads");
		assert_eq!(rest, whole.get(start..).unwrap_or_default(), "from {start}");
	}
	let kind = |read: std::io::Result<Vec<u8>>| read.expect_err("does not read").kind();
	let read = |old: &[u8], hash, length| {
		with(old, hash, length).and_then(|mut reader| {
			let mut bytes = Vec::new();
			reader.read_to_end(&mut bytes).map(|_| bytes)
		})
	};
	let hash = Hash::of(&whole);
	assert_eq!(
		kind(read(&old, hash, 152)),
		ErrorKind::InvalidData,
		"another length"
	);
	assert_eq!(
		kind(read(&old[..249], hash, 153)),
		ErrorKind::InvalidData,
		"too short"
	);
	assert_eq!(
		kind(read(&old, Hash::of(b"other"), 153)),
		ErrorKind::InvalidData
	);
	let mut other = old.clone();
	other[50] ^= 1;
	assert_eq!(
		kind(read(&other, hash, 153)),
		ErrorKind::InvalidData,
		"another content"
	);
}

#[test]
fn a_recipe_of_nothing_gives_an_empty_content() {
	let recipe = Recipe::new(&[], []).expect("a recipe");
	let none: Vec<Cursor<Vec<u8>>> = Vec::new();
	let reader = RecipeReader::new(recipe.clone(), none, Hash::of(b""), 0).expect("goes together");
	assert!(reader.is_empty());
	assert_eq!(all(reader), b"");
	let none: Vec<Cursor<Vec<u8>>> = Vec::new();
	let mut wrong = RecipeReader::new(recipe, none, Hash::of(b"x"), 0).expect("goes together");
	assert!(wrong.read(&mut [0]).is_err());
}
