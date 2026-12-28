//! Small sealed blobs, which are rows of one database that a replica's spaces share: saved
//! together, noted until their keys are saved, moved there from files, set aside and kept
//! apart as files, deleted without a trace, read from a copy of the replica, and saved from a
//! database that was damaged.

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

use nibkeep_base::Hash;
use nibkeep_log::WrappedBlobKey;
use nibkeep_store::{
	CopiedBlobs, RepairedBlobs, ReplicaBlobs, SealedCheck, StoreError, StoredLog, place_in,
};
use rusqlite::Connection;

use crate::blobs::{Device, contains, hex, large, read, rows, start};

const DAY: u64 = 24 * 60 * 60 * 1000;

/// The replica's database of small blobs, opened beside the store.
fn database(device: &Device) -> Connection {
	Connection::open(device.root.join("blobs.sqlite")).expect("opens")
}

/// The sealed hashes of the rows noted as without a saved key.
fn unnamed(device: &Device) -> Vec<Hash> {
	let database = database(device);
	let mut query = database
		.prepare("SELECT sealed FROM blobs JOIN unnamed USING (n) ORDER BY n")
		.expect("reads");
	let sealed = query
		.query_map([], |row| row.get::<_, Vec<u8>>(0))
		.expect("reads");
	sealed
		.map(|sealed| Hash::from_multihash(&sealed.expect("reads")).expect("a hash"))
		.collect()
}

/// The sealed hash of the copy that a space holds of a content.
fn sealed_of(stored: &StoredLog, content: &Hash) -> Hash {
	stored.held_copies(content, false).expect("reads")[0].0
}

/// The bytes of a sealed blob that a space holds.
fn sealed_bytes(stored: &StoredLog, sealed: &Hash) -> Vec<u8> {
	let mut bytes = Vec::new();
	let (size, mut blob) = stored
		.open_sealed_blob(sealed)
		.expect("reads")
		.expect("holds it");
	std::io::Read::read_to_end(&mut blob, &mut bytes).expect("reads");
	assert_eq!(size, bytes.len() as u64);
	bytes
}

/// Everything in the files of the replica's database of small blobs.
fn database_bytes(device: &Device) -> Vec<u8> {
	let mut bytes = fs::read(device.root.join("blobs.sqlite")).expect("reads");
	bytes.extend(fs::read(device.root.join("blobs.sqlite-wal")).unwrap_or_default());
	bytes
}

/// Takes a small blob out of the database, and puts it in a file, as earlier versions kept
/// each.
fn put_in_file(device: &Device, sealed: &Hash) -> PathBuf {
	let database = database(device);
	let bytes: Vec<u8> = database
		.query_row(
			"DELETE FROM blobs WHERE sealed = ?1 RETURNING bytes",
			[sealed.to_multihash()],
			|row| row.get(0),
		)
		.expect("a row");
	let file = place_in(&device.blobs(), sealed);
	fs::create_dir_all(file.parent().expect("a directory")).expect("creates");
	fs::write(&file, bytes).expect("writes");
	file
}

#[test]
fn a_small_blob_is_a_row_and_a_large_one_a_file() {
	let mut device = Device::new("rows and files");
	let mut stored = device.open();
	assert!(
		!device.root.join("blobs.sqlite").exists(),
		"made once needed"
	);
	let photo = device.import(&mut stored, &large("a photo"));
	assert!(!device.root.join("blobs.sqlite").exists());
	let note = device.import(&mut stored, b"a note");
	let sealed = sealed_of(&stored, &note);
	assert_eq!(device.blob_files().len(), 1, "the photo");
	let held = rows(&device.root);
	assert_eq!(held.len(), 1, "the note");
	assert_eq!(held[0].0, sealed.to_multihash());
	assert_eq!(Hash::of(&held[0].1), sealed, "the sealed blob as it is");
	assert!(!contains(&database_bytes(&device), b"a note"));
	assert!(!contains(&database_bytes(&device), note.digest()));
	let marks: (i64, i64, i64) = database(&device)
		.query_row(
			"SELECT * FROM pragma_application_id, pragma_user_version, pragma_auto_vacuum",
			[],
			|row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
		)
		.expect("reads");
	assert_eq!(marks, (0x4E49_424B, 1, 2));
	drop(stored);
	let stored = device.open();
	assert_eq!(read(&stored, &note), b"a note");
	assert_eq!(read(&stored, &photo), large("a photo"));
	assert_eq!(stored.sealed_blobs().expect("lists").len(), 2);
	assert!(matches!(
		stored.check_sealed_blob(&sealed, &|| false),
		Ok(SealedCheck::Intact(_))
	));
}

#[test]
fn the_largest_row_holds_64_kib_and_one_byte_more_is_a_file() {
	let mut device = Device::new("the largest row");
	let mut stored = device.open();
	// Sealed as it is: a version byte, a nonce and a tag more.
	let most = 64 * 1024 - 33;
	device.import(&mut stored, &large("most")[..most]);
	assert_eq!(
		(rows(&device.root).len(), device.blob_files().len()),
		(1, 0)
	);
	assert_eq!(rows(&device.root)[0].1.len(), 64 * 1024);
	device.import(&mut stored, &large("more")[..=most]);
	assert_eq!(
		(rows(&device.root).len(), device.blob_files().len()),
		(1, 1)
	);
}

#[test]
fn blobs_held_in_memory_are_saved_together_before_a_change_names_them() {
	let mut device = Device::new("saved together");
	let mut stored = device.open();
	stored.gather_blobs();
	let notes: Vec<Hash> = (0..20)
		.map(|n| device.import(&mut stored, format!("note {n}").as_bytes()))
		.collect();
	let photo = device.import(&mut stored, &large("among them"));
	assert!(!device.root.join("blobs.sqlite").exists());
	// Read here meanwhile, but given to no other replica, which would count on them.
	assert!(
		notes
			.iter()
			.all(|note| stored.holds_blob(note).expect("reads"))
	);
	assert_eq!(read(&stored, &notes[7]), b"note 7");
	assert_eq!(device.import(&mut stored, b"note 7"), notes[7]);
	let sealed = sealed_of(&stored, &notes[7]);
	assert!(stored.open_sealed_blob(&sealed).expect("reads").is_none());
	assert_eq!(stored.sealed_blobs().expect("lists").len(), 1, "the photo");
	// Another part of the program wrote, so the log is read again before the keys are saved.
	let mut other = device.open();
	let theirs = device.import(&mut other, b"from another part");
	stored.save_blobs(&device.keys).expect("saves");
	assert_eq!(rows(&device.root).len(), 21);
	assert_eq!(stored.sealed_blobs().expect("lists").len(), 22);
	drop((stored, other));

	let mut stored = device.open();
	for (n, note) in notes.iter().enumerate() {
		assert_eq!(read(&stored, note), format!("note {n}").as_bytes());
		assert_eq!(stored.blob_verified(note).expect("reads"), Some(start()));
	}
	assert!(
		stored.holds_blob(&photo).expect("reads") && stored.holds_blob(&theirs).expect("reads")
	);
	// What is still in memory as a change is saved goes first.
	stored.gather_blobs();
	let named = device.import(&mut stored, b"named by a change");
	stored
		.purge_blob(
			&device.author,
			&device.keys,
			&notes[0],
			start(),
			&mut device.rng,
		)
		.expect("purges");
	drop(stored);
	let stored = device.open();
	assert!(stored.holds_blob(&named).expect("reads"));
	assert!(!stored.holds_blob(&notes[0]).expect("reads"));
}

#[test]
fn a_row_is_noted_until_its_key_is_saved() {
	let mut device = Device::new("noted until named");
	let mut stored = device.open();
	let first = device.import(&mut stored, b"first");
	assert_eq!(unnamed(&device), [sealed_of(&stored, &first)]);
	// The next write there says that the first has its key.
	let second = device.import(&mut stored, b"second");
	assert_eq!(unnamed(&device), [sealed_of(&stored, &second)]);

	// As if a crash had come before the key of another was saved.
	let lost = Hash::of(b"a sealed blob whose key was lost");
	let late = Hash::of(b"a sealed blob whose key comes late");
	let saved = i64::try_from(start()).expect("fits");
	let database = database(&device);
	database
		.execute(
			"INSERT OR REPLACE INTO unnamed SELECT n, ?1 FROM blobs",
			[saved],
		)
		.expect("notes all");
	for sealed in [lost, late] {
		database
			.execute(
				"INSERT INTO blobs (sealed, bytes) VALUES (?1, x'00')",
				[sealed.to_multihash()],
			)
			.expect("adds");
	}
	database
		.execute(
			"INSERT INTO unnamed SELECT n, ?2 FROM blobs WHERE sealed = ?1",
			rusqlite::params![lost.to_multihash(), saved],
		)
		.expect("notes the lost one");
	// Nothing is lost with what a crash cut short, so only the other counts as keyless.
	let inventory = stored.blob_inventory(&BTreeSet::new()).expect("lists");
	assert_eq!(inventory.keyless, [late]);
	let replica = ReplicaBlobs::of(&device.root);
	replica.settle_unnamed(start() + DAY - 1).expect("settles");
	assert_eq!(unnamed(&device), [lost], "one that a key names is settled");
	assert_eq!(rows(&device.root).len(), 4, "and the lost one waits a day");
	replica.settle_unnamed(start() + DAY).expect("settles");
	nibkeep_testkit::assert_empty!(unnamed(&device));
	let left: Vec<Vec<u8>> = rows(&device.root)
		.into_iter()
		.map(|(sealed, _)| sealed)
		.collect();
	assert_eq!(left.len(), 3);
	assert!(
		left.contains(&late.to_multihash()),
		"its key may still come"
	);
	assert_eq!(read(&stored, &first), b"first");
}

#[test]
fn a_small_blob_in_a_file_is_read_there_and_moves_into_a_row() {
	let mut device = Device::new("moves into a row");
	let mut stored = device.open();
	let hash = device.import(&mut stored, b"a note");
	let sealed = sealed_of(&stored, &hash);
	let file = put_in_file(&device, &sealed);
	assert_eq!(rows(&device.root).len(), 0);
	assert_eq!(read(&stored, &hash), b"a note");
	assert_eq!(stored.sealed_blobs().expect("lists"), [sealed]);
	let replica = ReplicaBlobs::of(&device.root);
	let byte = sealed.digest()[0];
	let size = fs::metadata(&file).expect("a file").len();
	let listed = replica.starting_with(&sealed, byte).expect("lists");
	assert_eq!(listed, [(sealed, size)]);

	stored.move_blob_to_row(&sealed).expect("moves");
	assert!(!file.exists());
	assert_eq!(rows(&device.root).len(), 1);
	assert_eq!(read(&stored, &hash), b"a note");
	assert_eq!(
		replica.starting_with(&sealed, byte).expect("lists"),
		[(sealed, size)]
	);
	nibkeep_testkit::assert_empty!(
		replica
			.starting_with(&sealed, byte.wrapping_add(1))
			.expect("lists")
	);

	// A damaged one stays where it is, for a check to find, and a large one is no row.
	let file = put_in_file(&device, &sealed);
	fs::write(&file, b"damaged").expect("writes");
	stored.move_blob_to_row(&sealed).expect("looks");
	assert!(file.exists());
	let photo = device.import(&mut stored, &large("a photo"));
	let photo = sealed_of(&stored, &photo);
	stored.move_blob_to_row(&photo).expect("looks");
	assert!(place_in(&device.blobs(), &photo).is_file());
}

#[test]
fn a_damaged_row_is_set_aside_as_a_file_and_replaced() {
	let mut device = Device::new("a damaged row");
	let mut stored = device.open();
	let hash = device.import(&mut stored, b"a note");
	let sealed = sealed_of(&stored, &hash);
	let bytes = sealed_bytes(&stored, &sealed);
	database(&device)
		.execute("UPDATE blobs SET bytes = x'0102'", [])
		.expect("damages");
	assert_eq!(
		stored.check_sealed_blob(&sealed, &|| false).expect("reads"),
		SealedCheck::Damaged
	);
	assert!(stored.set_aside_blob(&sealed).expect("moves"));
	let aside = device
		.root
		.join("damaged/blake3")
		.join(hex(sealed.digest()));
	assert_eq!(fs::read(&aside).expect("a file"), [1, 2]);
	assert!(!stored.holds_sealed(&sealed));
	assert_eq!(rows(&device.root).len(), 0);
	assert!(
		stored
			.receive_sealed_blob(&device.keys, sealed, bytes.len() as u64, bytes.as_slice())
			.expect("takes it")
	);
	assert!(!aside.exists());
	assert_eq!(read(&stored, &hash), b"a note");
	nibkeep_testkit::assert_empty!(unnamed(&device), "its key was there first");

	// One that a check took for damaged goes back into a row.
	assert!(stored.set_aside_blob(&sealed).expect("moves"));
	assert!(matches!(
		stored.recheck_aside_blob(&sealed, &|| false),
		Ok(SealedCheck::Intact(_))
	));
	assert!(!aside.exists());
	assert_eq!(rows(&device.root).len(), 1);
	assert_eq!(read(&stored, &hash), b"a note");
}

#[test]
fn deleted_rows_leave_no_trace_and_give_their_room_back() {
	let mut device = Device::new("rows deleted");
	let mut family = device.other_space("rows deleted, the family's");
	let mut stored = device.open();
	let mut in_family = family.open();
	let notes: Vec<Hash> = (0..30)
		.map(|n| device.import(&mut stored, &large(&format!("note {n}"))[..30_000]))
		.collect();
	let shared = &large("note 0")[..30_000];
	family.import_sharing(&mut in_family, &stored, shared);
	let before = database_bytes(&device).len();
	let sealed: Vec<Hash> = notes.iter().map(|note| sealed_of(&stored, note)).collect();
	let bytes = sealed_bytes(&stored, &sealed[1]);
	// One that another space keeps a key for stays.
	let removed = stored.remove_sealed_blobs(&sealed).expect("removes");
	assert_eq!(removed.len(), 29);
	assert_eq!(rows(&device.root).len(), 1);
	assert_eq!(read(&in_family, &notes[0]), shared);
	let after = database_bytes(&device).len();
	assert!(after < before / 5, "{after} of {before} bytes");
	assert!(!contains(&database_bytes(&device), &bytes[..32]));
	assert!(!contains(
		&database_bytes(&device),
		&bytes[bytes.len() - 32..]
	));

	// And so with a purge, once the last space that keeps it purges it.
	let (author, keys) = (&device.author, &device.keys);
	stored
		.purge_blob(author, keys, &notes[0], start(), &mut device.rng)
		.expect("purges");
	assert_eq!(rows(&device.root).len(), 1);
	assert_eq!(read(&in_family, &notes[0]), shared);
	in_family
		.purge_blob(
			&family.author,
			&family.keys,
			&notes[0],
			start(),
			&mut family.rng,
		)
		.expect("purges");
	assert_eq!(rows(&device.root).len(), 0);
}

#[test]
fn a_purged_row_is_kept_apart_as_a_file_until_restored() {
	let mut device = Device::new("a row kept apart");
	let mut stored = device.open();
	stored.keep_destroyed(true);
	let hash = device.import(&mut stored, b"a note");
	let sealed = sealed_of(&stored, &hash);
	let kept = device.root.join("kept/blake3").join(hex(sealed.digest()));
	let purge = stored
		.purge_blob(
			&device.author,
			&device.keys,
			&hash,
			start(),
			&mut device.rng,
		)
		.expect("purges");
	assert_eq!(rows(&device.root).len(), 0);
	assert!(kept.is_file());
	stored
		.restore_kept(
			&device.author,
			&device.keys,
			(purge.id(), &nibkeep_log::Restores::default()),
			start() + 1_000,
			&mut device.rng,
		)
		.expect("restores")
		.expect("something was kept");
	assert!(!kept.exists());
	assert_eq!(rows(&device.root).len(), 1);
	assert_eq!(read(&stored, &hash), b"a note");
}

#[test]
fn received_blobs_are_checked_and_saved_together() {
	let mut phone = Device::new("sends rows");
	let laptop = phone.another("receives rows");
	let mut on_phone = phone.open();
	for n in 0..5 {
		phone.import(&mut on_phone, format!("note {n}").as_bytes());
	}
	let keys: Vec<(Hash, WrappedBlobKey)> = on_phone.log().wrapped_blob_keys().expect("reads");
	let mut on_laptop = laptop.open();
	for (sealed, key) in &keys {
		on_laptop
			.receive_blob_key(*sealed, key.clone(), &laptop.keys)
			.expect("keeps the key");
	}
	on_laptop.gather_blobs();
	for (sealed, _) in &keys {
		let bytes = sealed_bytes(&on_phone, sealed);
		let size = bytes.len() as u64;
		let mut other = bytes.clone();
		other[20] ^= 1;
		assert!(
			!on_laptop
				.receive_sealed_blob(&laptop.keys, *sealed, size, other.as_slice())
				.expect("reads")
		);
		assert!(
			on_laptop
				.receive_sealed_blob(&laptop.keys, *sealed, size, bytes.as_slice())
				.expect("keeps it")
		);
		assert!(
			!on_laptop
				.receive_sealed_blob(&laptop.keys, *sealed, size, bytes.as_slice())
				.expect("has it")
		);
		assert!(!on_laptop.holds_sealed(sealed), "not saved yet");
	}
	on_laptop.save_blobs(&laptop.keys).expect("saves");
	assert_eq!(rows(&laptop.root).len(), 5);
	nibkeep_testkit::assert_empty!(unnamed(&laptop));
	assert!(
		keys.iter()
			.all(|(sealed, _)| on_laptop.holds_sealed(sealed))
	);
}

#[test]
fn a_copy_of_a_replica_gives_its_small_blobs_and_stays_as_it_is() {
	let mut device = Device::new("a copy's rows");
	let mut stored = device.open();
	let note = device.import(&mut stored, b"a note");
	let photo = device.import(&mut stored, &large("a photo"));
	let (note, photo) = (sealed_of(&stored, &note), sealed_of(&stored, &photo));
	let before = database_bytes(&device);
	let private = device.root.join(".private");
	let open = |copied: &CopiedBlobs, sealed: &Hash| -> Option<Hash> {
		let mut bytes = Vec::new();
		std::io::Read::read_to_end(&mut copied.open(sealed)?, &mut bytes).expect("reads");
		Some(Hash::of(&bytes))
	};
	let copied = CopiedBlobs::of(device.root.clone(), private.clone());
	assert_eq!(open(&copied, &photo), Some(photo));
	assert!(!private.exists(), "copied once a small one is asked for");
	assert_eq!(open(&copied, &note), Some(note));
	assert_eq!(open(&copied, &Hash::of(b"another")), None);
	drop(copied);
	assert_eq!(database_bytes(&device), before);

	// One whose schema would run something is no database of small blobs.
	drop(stored);
	database(&device)
		.execute_batch("CREATE VIEW others AS SELECT * FROM blobs")
		.expect("adds a view");
	let copied = CopiedBlobs::of(device.root.clone(), private);
	assert_eq!(open(&copied, &note), None);
	assert_eq!(open(&copied, &photo), Some(photo));
}

#[test]
fn a_database_of_a_later_version_is_refused_and_not_written() {
	let mut device = Device::new("later rows");
	let mut stored = device.open();
	let hash = device.import(&mut stored, b"a note");
	drop(stored);
	database(&device)
		.execute_batch("PRAGMA user_version = 2")
		.expect("marks");
	let mut stored = device.open();
	assert!(!stored.holds_blob(&hash).expect("reads"));
	let refused = stored.import_blob(&device.keys, &b"another"[..], start(), &mut device.rng);
	assert!(matches!(refused, Err(StoreError::Io(_))), "{refused:?}");
	assert_eq!(rows(&device.root).len(), 1);
	let version: i64 = database(&device)
		.query_row("PRAGMA user_version", [], |row| row.get(0))
		.expect("reads");
	assert_eq!(version, 2);
}

/// A device that holds `count` small blobs, closed, with their sealed hashes, and their bytes.
fn with_small(name: &str, count: usize) -> (Device, Vec<(Hash, Vec<u8>)>) {
	let mut device = Device::new(name);
	let mut stored = device.open();
	stored.gather_blobs();
	let contents: Vec<Hash> = (0..count)
		.map(|n| {
			let content = nibkeep_testkit::noise(&format!("{name} {n}"), 3_000);
			device.import(&mut stored, &content)
		})
		.collect();
	stored.save_blobs(&device.keys).expect("saves");
	let blobs = contents
		.iter()
		.map(|content| {
			let sealed = sealed_of(&stored, content);
			(sealed, sealed_bytes(&stored, &sealed))
		})
		.collect();
	(device, blobs)
}

/// Writes over pages of the closed database of small blobs, by their numbers.
fn write_over(device: &Device, pages: std::ops::Range<usize>) {
	const PAGE: usize = 4096;
	let path = device.root.join("blobs.sqlite");
	let mut bytes = fs::read(&path).expect("reads");
	bytes[(pages.start - 1) * PAGE..(pages.end - 1) * PAGE].fill(0xa5);
	fs::write(path, bytes).expect("writes");
}

#[test]
fn a_damaged_database_is_written_anew_with_what_still_reads() {
	let (device, blobs) = with_small("small, damaged", 200);
	// Fifteen pages in the middle of the rows.
	write_over(&device, 60..75);
	let mut stored = device.open();
	let replica = ReplicaBlobs::of(&device.root);
	assert!(!replica.found_damaged(), "nobody read it yet");
	let unread = blobs
		.iter()
		.filter(|(sealed, _)| stored.open_sealed_blob(sealed).is_err())
		.count();
	assert_eq!(unread, 15, "a row on each page");
	assert!(replica.found_damaged(), "the reads marked it");

	// It waits for every program that has the database open, and then is made good.
	let other = device.open();
	let kept_open = blobs
		.iter()
		.find(|(sealed, _)| matches!(other.open_sealed_blob(sealed), Ok(Some(_))))
		.expect("one that reads");
	stored.close_small_blobs();
	assert!(matches!(replica.repair(), Err(StoreError::InUse)));
	assert_eq!(&sealed_bytes(&other, &kept_open.0), &kept_open.1);
	drop(other);
	let repaired = replica.repair().expect("repairs");
	assert_eq!(
		repaired,
		RepairedBlobs {
			kept: 200 - unread,
			lost: unread
		}
	);
	assert!(!replica.found_damaged());
	assert_eq!(
		replica.check_database().expect("reads"),
		Vec::<String>::new()
	);
	assert!(!device.root.join("blobs.repaired").exists());

	// The others are blobs that the replica lacks, and come again as any.
	for (sealed, bytes) in &blobs {
		if stored.holds_sealed(sealed) {
			assert_eq!(&sealed_bytes(&stored, sealed), bytes);
			continue;
		}
		assert!(
			stored
				.receive_sealed_blob(&device.keys, *sealed, bytes.len() as u64, bytes.as_slice())
				.expect("keeps it")
		);
	}
	assert_eq!(rows(&device.root).len(), 200);
}

#[test]
fn a_database_that_does_not_open_is_replaced_by_an_empty_one() {
	let (device, blobs) = with_small("small, unreadable", 3);
	write_over(&device, 1..2);
	// What a repair that a crash cut short left counts for nothing.
	fs::write(device.root.join("blobs.repaired"), "half a file").expect("writes");
	let mut stored = device.open();
	assert!(stored.open_sealed_blob(&blobs[0].0).is_err());
	let replica = ReplicaBlobs::of(&device.root);
	assert!(replica.found_damaged());
	assert_eq!(replica.repair().expect("repairs"), RepairedBlobs::default());
	let (sealed, bytes) = &blobs[0];
	assert!(!stored.holds_sealed(sealed));
	assert!(
		stored
			.receive_sealed_blob(&device.keys, *sealed, bytes.len() as u64, bytes.as_slice())
			.expect("keeps it")
	);
	assert_eq!(rows(&device.root).len(), 1);
}

#[test]
fn a_repair_drops_a_blob_whose_bytes_changed_and_keeps_the_notes() {
	let (device, blobs) = with_small("small, changed", 4);
	{
		let database = database(&device);
		database
			.execute(
				"UPDATE blobs SET bytes = zeroblob(length(bytes)) WHERE sealed = ?1",
				[blobs[0].0.to_multihash()],
			)
			.expect("damages");
		database
			.execute(
				"INSERT OR REPLACE INTO unnamed SELECT n, 5 FROM blobs WHERE sealed = ?1",
				[blobs[1].0.to_multihash()],
			)
			.expect("notes");
		database
			.execute(
				"DELETE FROM unnamed WHERE n <> (SELECT n FROM blobs WHERE sealed = ?1)",
				[blobs[1].0.to_multihash()],
			)
			.expect("takes the others out");
	}
	let replica = ReplicaBlobs::of(&device.root);
	assert_eq!(
		replica.check_database().expect("reads"),
		Vec::<String>::new()
	);
	assert_eq!(
		replica.repair().expect("repairs"),
		RepairedBlobs { kept: 3, lost: 1 }
	);
	assert_eq!(unnamed(&device), [blobs[1].0]);
}

#[test]
fn a_damaged_index_loses_no_blob() {
	let (device, blobs) = with_small("small, index", 200);
	let root: isize = database(&device)
		.query_row(
			"SELECT rootpage FROM sqlite_schema WHERE type = 'index'",
			[],
			|row| row.get(0),
		)
		.expect("reads");
	let root = root.unsigned_abs();
	write_over(&device, root..root + 1);
	let replica = ReplicaBlobs::of(&device.root);
	let found = replica.check_database().expect("reads");
	assert!(matches!(found.as_slice(), [_, ..]), "nothing found");
	assert!(replica.found_damaged(), "the check marked it");
	assert_eq!(replica.repair().expect("repairs").kept, 200);
	let stored = device.open();
	assert!(blobs.iter().all(|(sealed, _)| stored.holds_sealed(sealed)));
}
