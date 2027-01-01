//! Large inputs for the fuzz targets, made here, as files of them would be too large to keep:
//! what lies just under and just over the limits of the readers, and the longest that a
//! stranger can send.

use std::io::{Cursor, Read};

use nibkeep_base::cbor::{self, FREE_ITEMS, MAX_DEPTH, Map, MapKey, ToCbor, Value};
use nibkeep_base::{EntityId, Hash, SpaceId, StatementId};
use nibkeep_crypto::{BlobBlocks, Key, SigningKey, seal_compressed_blob};
use nibkeep_testkit::TestRng;

/// The longest input that the fuzzer makes, as `docs/Development.md` runs it.
pub const FUZZED: usize = 1 << 20;

/// The longest message that a device takes from another, which is the most that a stranger
/// sends at once.
const MESSAGE: usize = 16 << 20;

/// A large input: what it is, and how it is made, when it is needed.
pub type Large = (&'static str, fn() -> Vec<u8>);

/// The large inputs of a target.
pub fn inputs(target: &str) -> &'static [Large] {
	match target {
		"cbor" => &[
			("small-items", || small_items(MOST_SMALL)),
			("too-many-items", || small_items(FUZZED - 5)),
			("message-of-small-items", || small_items(MESSAGE - 5)),
			("message-of-items", || {
				array(MESSAGE / cbor::BYTES_AN_ITEM - 4, &"abc".to_cbor())
			}),
			("arrays-of-the-rest", arrays_of_the_rest),
			("deepest", || nested(MAX_DEPTH)),
			("too-deep", || nested(MAX_DEPTH + 1)),
		],
		"log" => &[
			("account", || account(64_000)),
			("account-too-long", || account(66_000)),
			("drafts", || drafts(20_000)),
			("drafts-too-long", || drafts(30_000)),
			("change", || change(30_000, 1 << 20)),
			("recipe", || recipe(65_536)),
			("recipe-too-long", || recipe(65_538)),
		],
		"model" => &[("operation", operation)],
		"crypto" => &[
			("longer-content", || compressed(&vec![0; 4 << 20])),
			("table-of-the-rest", table_of_the_rest),
		],
		"pack" => &[
			("contents", || contents(20_000)),
			("pieces", || pieces(1 << 20)),
			("too-many-pieces", || pieces((1 << 20) + 1)),
			("contents-without-end", || pack(1 << 18, &[], &[], &[])),
			("too-many-contents", || pack((1 << 18) + 1, &[], &[], &[])),
		],
		"merge" => &[
			("other-lines", || texts(b"\n")),
			("other-words", || texts(b" ")),
		],
		"text" => &[
			("languages", || text(7, "en,")),
			("tag", || text(8, "en-")),
			("date", || text(0, "1")),
			("sealed-space-key", || text(9, "A")),
		],
		"encrypted" => &[("rows", rows)],
		_ => &[],
	}
}

/// Checks that an input reads if it is within a limit, and not if it is past it.
fn reads(read: bool, within: bool) {
	assert_eq!(read, within, "an input at a limit reads if it is within it");
}

/// The most items of a byte that a value holds: the array is one, and the bytes before the
/// last allow the rest.
const MOST_SMALL: usize = FREE_ITEMS + FREE_ITEMS / (cbor::BYTES_AN_ITEM - 1) - 8;

/// The start of an array that says it holds `count` items.
fn array_of(count: usize) -> Vec<u8> {
	let count = u32::try_from(count).expect("fits");
	[&[0x9a], &count.to_be_bytes()[..]].concat()
}

/// An array of `count` items, each `item`.
fn array(count: usize, item: &Value) -> Vec<u8> {
	let mut bytes = array_of(count);
	bytes.extend(cbor::encode(item).repeat(count));
	bytes
}

fn small_items(count: usize) -> Vec<u8> {
	let bytes = array(count, &0_u8.to_cbor());
	reads(cbor::decode(&bytes).is_ok(), count <= MOST_SMALL);
	bytes
}

/// Arrays in one another, as deep as they may be, each of which says that it holds as many
/// items as bytes follow.
fn arrays_of_the_rest() -> Vec<u8> {
	let mut bytes = Vec::new();
	for level in 1..=MAX_DEPTH {
		bytes.extend(array_of(FUZZED - level * 5));
	}
	bytes.resize(FUZZED, 0);
	bytes
}

/// A long text in `levels` arrays.
fn nested(levels: usize) -> Vec<u8> {
	let mut bytes = vec![0x81; levels];
	bytes.extend(cbor::encode(&"a".repeat(FUZZED / 2).to_cbor()));
	reads(cbor::decode(&bytes).is_ok(), levels <= MAX_DEPTH);
	bytes
}

/// A page of an account that tells of `count` plain copies, and opens if it is not too long.
fn account(count: u128) -> Vec<u8> {
	use nibkeep_log::{AccountPage, MAX_PAGE_LEN, PageBody};

	let content = Hash::of(b"a film");
	let copies = (0..count)
		.map(|number| {
			let file = EntityId::from_bytes(number.to_be_bytes());
			(file, content, 1_762_000_000_000)
		})
		.collect();
	let page = AccountPage::issue(
		SpaceId::from_bytes([2; 16]),
		&nibkeep_fuzz::space_keys(),
		&SigningKey::from_bytes(&[8; 32]),
		(1_762_000_000_000, &PageBody::Copies(0, copies)),
		&mut TestRng::new("a long page"),
	);
	let bytes = page.to_bytes();
	let read = AccountPage::from_bytes(&bytes).is_ok();
	reads(read, bytes.len() <= MAX_PAGE_LEN);
	[&[6], &bytes[..]].concat()
}

/// A record of `count` files that are not committed, which opens if it is not too long.
fn drafts(count: u64) -> Vec<u8> {
	use nibkeep_log::drafts::{
		Draft, DraftContent, DraftPart, DraftsOf, DraftsRecord, MAX_DRAFTS_LEN,
	};

	let drafts: Vec<Draft> = (0..count)
		.map(|number| Draft {
			number,
			at: 1_762_000_000_000,
			folder: EntityId::from_bytes([4; 16]),
			path: format!("docs/{number}.md"),
			entity: None,
			executable: false,
			content: DraftContent::File {
				content: Hash::of(&number.to_be_bytes()),
				length: 6,
				part: DraftPart {
					sealed: Hash::of(&number.to_le_bytes()),
					size: 120,
					key: Key::from_slice(&[9; 32]).expect("32 bytes"),
				},
			},
			from: Vec::new(),
		})
		.collect();
	let signing = SigningKey::from_bytes(&[8; 32]);
	let of = DraftsOf {
		space: SpaceId::from_bytes([5; 16]),
		replica: signing.id(),
	};
	let record = DraftsRecord::issue(
		(SpaceId::from_bytes([2; 16]), &nibkeep_fuzz::space_keys()),
		&signing,
		of,
		(1_762_000_000_000, &drafts),
		&mut TestRng::new("a long record"),
	);
	let bytes = record.to_bytes();
	let read = DraftsRecord::from_bytes(&bytes).is_ok();
	reads(read, bytes.len() <= MAX_DRAFTS_LEN);
	[&[7], &bytes[..]].concat()
}

/// A change of `count` statements, with a recipe of `recipe` bytes, and its payload and key.
fn change(count: usize, recipe: usize) -> Vec<u8> {
	use nibkeep_log::Log;
	use nibkeep_model::Operation;
	use nibkeep_time::Clock;

	let mut rng = TestRng::new("a long change");
	let operations = (0..count)
		.map(|_| Operation::assert(statement(StatementId::random(&mut rng))))
		.collect();
	let (space, author) = (rng.space_id(), rng.signing_key());
	let parcel = Log::new(space, Clock::new(3_600_000))
		.commit_with_recipe(
			&author,
			&nibkeep_fuzz::space_keys(),
			(operations, Some(vec![7; recipe])),
			1_800_000_000_000,
			&mut rng,
		)
		.expect("commits");
	assert!(
		parcel.recipe.is_some(),
		"a recipe no longer than one may be"
	);
	[&[4], &nibkeep_fuzz::write_parcel(&parcel)[..]].concat()
}

/// A recipe of `count` pieces, which reads if they are not too many.
fn recipe(count: u64) -> Vec<u8> {
	use nibkeep_versions::{MAX_PIECES, Recipe};

	let pieces = (0..count)
		.map(|number| {
			let start = 2 * number;
			Value::Array(vec![0_u8.to_cbor(), start.to_cbor(), 1_u8.to_cbor()])
		})
		.collect();
	let contents = Value::Array(vec![Hash::of(b"the first version").to_cbor()]);
	let bytes = cbor::encode(&Value::Array(vec![contents, Value::Array(pieces)]));
	let read = cbor::from_slice::<Recipe>(&bytes).is_ok();
	reads(read, count <= MAX_PIECES as u64);
	[&[8], &bytes[..]].concat()
}

fn statement(id: StatementId) -> nibkeep_model::Statement {
	nibkeep_model::Statement::new(
		id,
		EntityId::from_bytes([3; 16]),
		"local.title".parse().expect("a field name"),
		nibkeep_model::Value::Text("Leviathan Wakes".to_owned()),
	)
}

/// An operation that replaces as many statements as its length allows.
fn operation() -> Vec<u8> {
	let mut rng = TestRng::new("a long operation");
	let replaced: Vec<StatementId> = (0..50_000).map(|_| StatementId::random(&mut rng)).collect();
	let operation =
		nibkeep_model::Operation::replace(statement(StatementId::random(&mut rng)), replaced);
	[&[2], &cbor::to_vec(&operation)[..]].concat()
}

/// A content sealed compressed, with the key that the target reads it with.
fn compressed(content: &[u8]) -> Vec<u8> {
	let mut sealed = vec![2];
	seal_compressed_blob(
		&Key::from_slice(&[7; 32]).expect("32 bytes"),
		BlobBlocks::Contents,
		content,
		&mut sealed,
		&mut TestRng::new("a compressed blob"),
	)
	.expect("seals");
	sealed
}

/// A compressed blob whose table is said to take all the room that a table may take there.
fn table_of_the_rest() -> Vec<u8> {
	let mut sealed = compressed(nibkeep_fuzz::blob_content());
	sealed.resize(MESSAGE, 0);
	// A block takes at least 17 bytes and 3 in the table, which holds 25 more.
	let blocks = (MESSAGE - 100) / 20;
	let table = u32::try_from(25 + 3 * blocks).expect("fits");
	sealed.extend(table.to_be_bytes());
	sealed
}

/// A pack that says it holds `count` contents, and holds these: each one's hash and length,
/// and the length of its list. Then come the lists, and the text.
fn pack(count: usize, entries: &[(Hash, usize, usize)], lists: &[u8], text: &[u8]) -> Vec<u8> {
	let mut bytes = vec![0x82, 1];
	let count = u64::try_from(count).expect("fits");
	let mut header = cbor::encode(&count.to_cbor());
	header[0] |= 0x80;
	bytes.extend(header);
	for (content, length, list) in entries {
		bytes.extend(cbor::encode(&Value::Array(vec![
			content.to_cbor(),
			(*length as u64).to_cbor(),
			(*list as u64).to_cbor(),
		])));
	}
	bytes.extend(lists);
	bytes.extend(text);
	bytes
}

/// A pack of `count` short contents, each a piece of the text of its own.
fn contents(count: u32) -> Vec<u8> {
	use nibkeep_versions::Packing;

	let contents: Vec<_> = (0..count)
		.map(|number| number.to_be_bytes().repeat(2))
		.collect();
	let mut packing = Packing::default();
	for content in &contents {
		let reader = Cursor::new(content.clone());
		packing.add(Hash::of(content), reader, None).expect("reads");
	}
	let sources = contents.into_iter().map(Cursor::new).collect();
	let mut packed = packing.finish().reader(sources).expect("its sources");
	let mut bytes = Vec::new();
	packed.read_to_end(&mut bytes).expect("reads");
	bytes
}

/// A pack of one content that is a text of one byte, `count` times.
fn pieces(count: usize) -> Vec<u8> {
	let content = Hash::of(&vec![b'a'; count]);
	let list = [0, 1].repeat(count);
	pack(1, &[(content, count, list.len())], &list, b"a")
}

/// Three texts that differ in every one of their parts, which `between` separates.
fn texts(between: &[u8]) -> Vec<u8> {
	let text = |step: u32| {
		let parts = (0..10_000_u32).map(|part| (part * step).to_string().into_bytes());
		parts.collect::<Vec<_>>().join(between)
	};
	[text(3), text(5), text(7)].join(&0xff)
}

/// As much text as the fuzzer makes, of one short text again and again.
fn text(choice: u8, again: &str) -> Vec<u8> {
	let long = again.repeat((FUZZED - 1) / again.len());
	[&[choice], long.trim_end_matches([',', '-']).as_bytes()].concat()
}

/// The pages of a database with an index of many rows, which stock SQLite wrote.
fn rows() -> Vec<u8> {
	let directory = nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), "many rows");
	let path = directory.join("rows.sqlite");
	let connection = rusqlite::Connection::open(&path).expect("creates");
	connection
		.execute_batch(
			"PRAGMA page_size = 4096;
			 PRAGMA journal_mode = WAL;
			 CREATE TABLE rows (n INTEGER PRIMARY KEY, value TEXT NOT NULL);
			 CREATE INDEX values_of_rows ON rows (value);
			 WITH RECURSIVE numbers (n) AS
			 	(SELECT 1 UNION ALL SELECT n + 1 FROM numbers WHERE n < 10000)
			 INSERT INTO rows (value) SELECT 'the row ' || n FROM numbers;
			 PRAGMA wal_checkpoint(TRUNCATE);",
		)
		.expect("writes");
	drop(connection);
	[&[1], &std::fs::read(&path).expect("reads")[..]].concat()
}

/// The inputs that a seed becomes when each list, map, text and run of bytes in it is made as
/// long as the fuzzer makes one, a list by its own items again and again, and a map by its own
/// entries under more keys. A seed that holds no CBOR becomes none.
pub fn grown(seed: &[u8]) -> Vec<Vec<u8>> {
	// The value may come after a byte or two that choose what the target reads.
	let Some((start, value)) = (0..=2.min(seed.len()))
		.find_map(|start| Some((start, cbor::decode(&seed[start..]).ok()?)))
		.filter(|(_, value)| matches!(value, Value::Array(_) | Value::Map(_)))
	else {
		return Vec::new();
	};
	let mut grown = Vec::new();
	grow(&value, &mut |value| {
		grown.push([&seed[..start], &cbor::encode(&value)[..]].concat());
	});
	grown
}

/// Gives `give` the value with each part of it made long, one at a time.
fn grow(value: &Value, give: &mut dyn FnMut(Value)) {
	match value {
		Value::Array(items) if !items.is_empty() => {
			let times = FUZZED / cbor::encoded_len(value);
			give(Value::Array(vec![items.clone(); times].concat()));
			for (index, item) in items.iter().enumerate() {
				grow(item, &mut |item| {
					let mut items = items.clone();
					items[index] = item;
					give(Value::Array(items));
				});
			}
		}
		Value::Map(map) if !map.is_empty() => {
			give(Value::Map(with_more_keys(map)));
			for (key, item) in map {
				grow(item, &mut |item| {
					let mut map = map.clone();
					map.insert(key.clone(), item);
					give(Value::Map(map));
				});
			}
		}
		Value::Text(text) if !text.is_empty() => {
			give(Value::Text(text.repeat(FUZZED / text.len())));
		}
		Value::Bytes(bytes) if !bytes.is_empty() => {
			give(Value::Bytes(bytes.repeat(FUZZED / bytes.len())));
		}
		_ => {}
	}
}

/// The entries of a map, and each again and again under a key of its own, which reads where the
/// first does: a field's name stays one with a number at its end. A map keeps its keys in the
/// order in which canonical CBOR writes them.
fn with_more_keys(map: &Map) -> Map {
	/// The most bytes that a number at its end adds to a key, whose length may take one more.
	const NUMBER: usize = "-000000".len() + 1;
	let times = FUZZED / (cbor::encoded_len(&Value::Map(map.clone())) + map.len() * NUMBER);
	let mut more = map.clone();
	for time in 1..times {
		for (key, item) in map {
			let key = match key {
				MapKey::Text(text) => MapKey::from(format!("{text}-{time:06}")),
				MapKey::Integer(_) => MapKey::from((1_u64 << 24) + more.len() as u64),
			};
			more.insert(key, item.clone());
		}
	}
	more
}
