//! The wrapped keys of sealed blobs in the log file: opening a space reads none of them, each
//! blob is found by what its keys say, and what the file says of a key is only a hint that the
//! key itself is checked against ([storage: blob keys]).
//!
//! [storage: blob keys]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/storage.md#2-the-log-file

use std::io::Read as _;

use nibkeep_base::Hash;
use nibkeep_crypto::{BLOB_CHUNK_LEN, Key};
use nibkeep_log::SpaceKeys;
use nibkeep_store::{StoreError, StoredLog};
use nibkeep_testkit::TestRng;
use rusqlite::Connection;

use crate::blobs::Device;

/// The content of a blob, read whole.
fn read(stored: &StoredLog, content: &Hash) -> Result<Vec<u8>, StoreError> {
	let mut bytes = Vec::new();
	stored.open_blob(content)?.read_to_end(&mut bytes)?;
	Ok(bytes)
}

/// Imports some small contents.
fn import(device: &mut Device, stored: &mut StoredLog, count: usize) -> Vec<Hash> {
	(0..count)
		.map(|number| device.import(stored, format!("content {number}").as_bytes()))
		.collect()
}

/// What `sql` gives of the closed log file of a device, a number in each row.
fn numbers(device: &Device, sql: &str) -> Vec<Option<i64>> {
	let file = Connection::open(&device.path).expect("opens");
	let mut query = file.prepare(sql).expect("prepares");
	let rows = query.query_map([], |row| row.get(0)).expect("reads");
	rows.collect::<Result<_, _>>().expect("reads")
}

#[test]
fn opening_a_space_reads_no_blob_key_and_reading_a_content_one() {
	let mut device = Device::new("opens without blob keys");
	let mut stored = device.open();
	let contents = import(&mut device, &mut stored, 50);
	drop(stored);

	let stored = device.open();
	let read_so_far = || stored.log().history().blob_keys_read();
	assert_eq!(read_so_far(), 0);
	assert_eq!(read(&stored, &contents[7]).expect("reads"), b"content 7");
	assert_eq!(read_so_far(), 1);
	// Nor does it look at others where there is none.
	let unknown = Hash::of(b"never imported");
	assert!(!stored.holds_blob(&unknown).expect("reads"));
	assert_eq!(stored.sealed_blobs().expect("lists").len(), 50);
	assert_eq!(read_so_far(), 1);
	// What looks at all of them reads each once.
	assert_eq!(stored.opened_blob_keys().expect("reads").len(), 50);
	assert_eq!(read_so_far(), 51);
}

#[test]
fn opening_a_space_reads_the_keys_that_waited_until_they_open() {
	let mut phone = Device::new("reads what waited");
	let mut on_phone = phone.open();
	let contents = import(&mut phone, &mut on_phone, 3);
	let mut newcomer = phone.another("reads what waited, the newcomer");
	let newest = TestRng::new("the newest space key").key();
	let mut all = newcomer.keys.clone();
	all.insert(1, newest.clone());
	newcomer.keys = SpaceKeys::new(1, newest);
	let mut on_newcomer = newcomer.open();
	phone.send(&on_phone, &mut on_newcomer, &newcomer);
	drop(on_newcomer);
	let on_newcomer = newcomer.open();
	assert_eq!(on_newcomer.log().history().blob_keys_read(), 3);
	assert!(!on_newcomer.holds_blob(&contents[0]).expect("reads"));
	drop(on_newcomer);
	// Once the older space key is there, they open, and are read no more.
	newcomer.keys = all;
	for expected in [3, 0] {
		let on_newcomer = newcomer.open();
		assert_eq!(on_newcomer.log().history().blob_keys_read(), expected);
		let found = on_newcomer
			.log()
			.ordinary_blob_keys(&contents[0], &newcomer.keys);
		assert_eq!(found.expect("reads").len(), 1);
	}
}

#[test]
fn a_wrong_hint_never_gives_another_content_and_a_check_mends_it() {
	let mut device = Device::new("a wrong hint");
	let mut stored = device.open();
	let contents = import(&mut device, &mut stored, 3);
	drop(stored);
	// The first two contents lead to each other's blobs, and the third nowhere.
	let told = numbers(&device, "SELECT content FROM blob_keys ORDER BY k");
	let file = Connection::open(&device.path).expect("opens");
	for (k, says, content) in [(1, 1, told[1]), (2, 1, told[0]), (3, 0, None)] {
		file.execute(
			"UPDATE blob_keys SET says = ?2, content = ?3 WHERE k = ?1",
			(k, says, content),
		)
		.expect("writes");
	}
	drop(file);

	let mut stored = device.open();
	assert!(
		stored.holds_blob(&contents[2]).expect("reads"),
		"opening it told the file what it says"
	);
	for content in &contents[..2] {
		assert!(matches!(
			read(&stored, content),
			Err(StoreError::MissingBlob)
		));
	}
	let mended = stored.check_blob_keys(&device.keys).expect("checks");
	assert_eq!(mended.len(), 2);
	assert_eq!(stored.check_blob_keys(&device.keys).expect("checks"), []);
	for (number, content) in contents.iter().enumerate() {
		let expected = format!("content {number}");
		assert_eq!(read(&stored, content).expect("reads"), expected.as_bytes());
	}
}

#[test]
fn the_log_file_shows_no_content_hash_and_nothing_of_a_secret_one() {
	let mut device = Device::new("shows no content");
	let mut stored = device.open();
	let content = device.import(&mut stored, b"a letter");
	let secret = device.import_secret(&mut stored, b"a letter");
	assert_eq!(content, secret);
	let large = vec![7; BLOB_CHUNK_LEN + 10];
	let scan = device.import_secret(&mut stored, &large);
	drop(stored);
	let bytes = device.database_bytes();
	for hash in [content, scan] {
		// Not even the part of it that would be a number.
		let first = &hash.digest()[..8];
		assert!(!bytes.windows(8).any(|bytes| bytes == first));
	}
	let kinds = numbers(&device, "SELECT says FROM blob_keys ORDER BY k");
	assert_eq!(kinds, [Some(1), Some(3), Some(3)]);
	let told = numbers(&device, "SELECT content FROM blob_keys ORDER BY k");
	assert!(told[0].is_some());
	assert_eq!(told[1..], [None, None]);
	let versions = numbers(&device, "SELECT version FROM blob_keys");
	assert_eq!(versions, [None; 3]);
}

#[test]
fn the_number_of_a_content_is_the_one_of_the_specification() {
	let device = Device::new("the number of a content");
	let storage = Key::from_bytes(std::array::from_fn(|at| {
		u8::try_from(at).expect("is small")
	}));
	let mut stored = StoredLog::open(
		&device.path,
		device.space,
		&device.keys,
		&storage,
		600_000,
		[],
	)
	.expect("opens");
	let mut rng = TestRng::new("the number of a content");
	(stored.import_blob(&device.keys, &b"nibkeep"[..], 0, &mut rng)).expect("imports");
	drop(stored);
	let number = numbers(&device, "SELECT content FROM blob_keys");
	assert_eq!(number, [Some(-6_171_108_828_112_545_467)]);
}

#[test]
fn contents_sealed_twice_are_found_also_before_they_are_saved() {
	let mut device = Device::new("sealed twice");
	let mut other = device.another("sealed twice elsewhere");
	let (mut stored, mut elsewhere) = (device.open(), other.open());
	import(&mut device, &mut stored, 3);
	device.import_secret(&mut stored, b"content 2");
	let saved = other.import(&mut elsewhere, b"content 1");
	let gathered = other.import(&mut elsewhere, b"content 7");
	let keys = device.keys.clone();
	let twice = |stored: &StoredLog| (stored.log().contents_sealed_twice(&keys)).expect("reads");
	assert!(twice(&stored).is_empty());
	for (sealed, wrapped) in elsewhere.log().wrapped_blob_keys().expect("reads") {
		(stored.receive_blob_key(sealed, wrapped, &keys)).expect("keeps the key");
	}
	assert_eq!(twice(&stored).into_keys().collect::<Vec<_>>(), [saved]);
	stored.gather_blobs();
	assert_eq!(device.import(&mut stored, b"content 7"), gathered);
	let before = twice(&stored);
	assert_eq!(before.len(), 2);
	for content in [saved, gathered] {
		assert_eq!(before[&content].len(), 2);
		assert!(before[&content].is_sorted());
	}
	stored.save_blobs(&keys).expect("saves");
	assert_eq!(twice(&stored), before);
}

#[test]
fn keys_held_in_memory_are_found_and_stay_when_the_log_is_built_again() {
	let mut device = Device::new("found before they are saved");
	let mut stored = device.open();
	let mut other = device.open();
	stored.unlock_secrets(&device.secrets()).expect("unlocks");
	stored.gather_blobs();
	let content = device.import(&mut stored, b"an ordinary one");
	let secret = device.import_secret(&mut stored, b"a secret one");
	let holds = |stored: &StoredLog| {
		[content, secret].map(|content| stored.holds_blob(&content).expect("reads"))
	};
	assert_eq!(holds(&stored), [true; 2]);
	assert_eq!(holds(&other), [false; 2]);
	assert_eq!(numbers(&device, "SELECT k FROM blob_keys"), []);
	// Another program writes, so the log is built again from the files.
	let third = device.import(&mut other, b"another program's");
	assert!(stored.catch_up(&device.secrets()).expect("catches up"));
	assert_eq!(holds(&stored), [true; 2]);
	assert!(stored.has_secret_blob_key(&secret));
	assert_eq!(stored.opened_blob_keys().expect("reads").len(), 3);
	stored.save_blobs(&device.secrets()).expect("saves");
	assert_eq!(numbers(&device, "SELECT k FROM blob_keys").len(), 3);
	assert_eq!(read(&stored, &third).expect("reads"), b"another program's");
	assert_eq!(read(&stored, &secret).expect("reads"), b"a secret one");
	drop(stored);
	assert_eq!(
		holds(&device.open()),
		[true, false],
		"the secrets are locked"
	);
}

#[test]
fn unlocking_the_secrets_again_writes_nothing() {
	let mut device = Device::new("unlocks twice");
	let mut stored = device.open();
	device.import_secret(&mut stored, b"a letter");
	drop(stored);
	let mut stored = device.open();
	let watch = Connection::open(&device.path).expect("opens");
	let version = || -> i64 {
		(watch.query_row("PRAGMA data_version", [], |row| row.get(0))).expect("reads")
	};
	let before = version();
	for _ in 0..2 {
		stored.unlock_secrets(&device.secrets()).expect("unlocks");
		stored.lock_secrets();
	}
	assert_eq!(version(), before);
}
