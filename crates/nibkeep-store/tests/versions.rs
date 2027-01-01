//! Versions of a file: which are kept as recipes and which whole, that each reads back, and what
//! is left when a version's change never comes.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::io::{Cursor, Read, Seek, SeekFrom};

use nibkeep_base::{EntityId, Hash, StatementId, cbor};
use nibkeep_model::{FieldName, Operation, Statement, Value};
use nibkeep_store::{Before, ContentReader, StoreError, StoredLog};
use nibkeep_testkit::noise;
use nibkeep_versions::{Piece, Recipe};
use proptest::prelude::*;

use crate::blobs::{Device, start};

pub(crate) const CONTENT: FieldName = FieldName::from_static("std.content");

/// A file, with the content and the statement of its newest version.
pub(crate) struct File {
	pub(crate) entity: EntityId,
	pub(crate) newest: Option<(Hash, StatementId)>,
}

impl Device {
	/// A new file, without a version yet.
	pub(crate) fn file(&mut self) -> File {
		File {
			entity: self.rng.entity_id(),
			newest: None,
		}
	}

	/// Keeps the content of a file's new version, as a program does before it commits it.
	pub(crate) fn keep(&mut self, stored: &mut StoredLog, file: &File, content: &[u8]) -> Hash {
		let mut reading = Cursor::new(content);
		let kept = match file.newest {
			None => stored.import_blob(&self.keys, reading, start(), &mut self.rng),
			Some((before, _)) => {
				let before = Before {
					entity: file.entity,
					field: &CONTENT,
					content: before,
				};
				let version = (&mut reading, before);
				let kept =
					stored.import_version(&self.keys, version, &|_| vec![], start(), &mut self.rng);
				kept.map(|(kept, length)| {
					assert_eq!(length, content.len() as u64);
					kept
				})
			}
		};
		assert_eq!(*kept.as_ref().expect("keeps it"), Hash::of(content));
		kept.expect("keeps it")
	}

	/// Commits the change that states a file's new version.
	pub(crate) fn state(
		&mut self,
		stored: &mut StoredLog,
		file: &mut File,
		(content, length): (Hash, usize),
	) -> Result<nibkeep_log::Parcel, StoreError> {
		let id = self.rng.statement_id();
		let value = Value::content_of(content, length as u64);
		let statement = Statement::new(id, file.entity, CONTENT, value);
		let operation = match file.newest {
			None => Operation::assert(statement),
			Some((_, before)) => Operation::replace(statement, [before]),
		};
		let parcel = stored.commit(
			&self.author,
			&self.keys,
			vec![operation],
			start(),
			&mut self.rng,
		)?;
		file.newest = Some((content, id));
		Ok(parcel)
	}

	/// Saves a new version of a file, and returns its change.
	pub(crate) fn save(
		&mut self,
		stored: &mut StoredLog,
		file: &mut File,
		content: &[u8],
	) -> nibkeep_log::Parcel {
		let hash = self.keep(stored, file, content);
		self.state(stored, file, (hash, content.len()))
			.expect("commits")
	}

	/// The space as it is open, and then as it opens again.
	pub(crate) fn now_and_later(&self, stored: StoredLog) -> impl Iterator<Item = StoredLog> {
		std::iter::once(stored).chain(std::iter::once_with(|| self.open()))
	}

	/// Reads a content whole, as the replica holds it.
	pub(crate) fn read(
		&self,
		stored: &StoredLog,
		content: &[u8],
	) -> Result<ContentReader, StoreError> {
		let hash = Hash::of(content);
		let mut reader = stored.open_content(&hash, &self.keys)?;
		assert_eq!(reader.len(), content.len() as u64);
		let mut read = Vec::new();
		reader.read_to_end(&mut read).expect("reads");
		assert!(read == content, "it reads back");
		assert!(stored.holds_content(&hash, &self.keys).expect("reads"));
		Ok(reader)
	}

	pub(crate) fn sources(&self, stored: &StoredLog, content: &[u8]) -> BTreeSet<Hash> {
		stored
			.sources_of(&Hash::of(content), &self.keys)
			.expect("reads")
	}
}

/// A page of prose with a number in each line, `lines` of them.
pub(crate) fn page(lines: usize) -> String {
	let mut page = String::new();
	for line in 0..lines {
		let times = line * 7;
		writeln!(
			page,
			"Line {line} of the page, which says {times} times so."
		)
		.expect("writes");
	}
	page
}

fn is_recipe(reader: &ContentReader) -> bool {
	matches!(reader, ContentReader::Recipe(_))
}

#[test]
fn a_small_edit_is_kept_as_a_recipe_beside_its_change() {
	let mut phone = Device::new("versions small edit");
	let mut stored = phone.open();
	let mut file = phone.file();
	let first = page(400);
	assert_eq!(
		phone.save(&mut stored, &mut file, first.as_bytes()).recipe,
		None
	);
	let second = first.replace("Line 200 of", "The best line of");
	let hash = phone.keep(&mut stored, &file, second.as_bytes());
	assert!(
		matches!(
			stored.open_content(&hash, &phone.keys),
			Err(StoreError::MissingBlob)
		),
		"nothing reads it before its change is committed"
	);
	let parcel = phone
		.state(&mut stored, &mut file, (hash, second.len()))
		.expect("commits");
	let recipe = parcel.recipe.as_ref().expect("has a recipe");
	assert!(recipe.byte_len() < 200, "{}", recipe.byte_len());
	assert_eq!(
		stored.sealed_blobs().expect("lists").len(),
		1,
		"no blob more"
	);
	for stored in phone.now_and_later(stored) {
		assert!(!is_recipe(
			&phone.read(&stored, first.as_bytes()).expect("opens")
		));
		let mut reader = phone.read(&stored, second.as_bytes()).expect("opens");
		assert!(is_recipe(&reader));
		assert!(!stored.holds_ordinary_blob(&hash).expect("reads"));
		assert_eq!(
			phone.sources(&stored, second.as_bytes()),
			BTreeSet::from([Hash::of(first.as_bytes())])
		);
		// From anywhere.
		reader.seek(SeekFrom::Start(9_000)).expect("seeks");
		let mut part = [0; 1_000];
		reader.read_exact(&mut part).expect("reads");
		assert_eq!(part, second.as_bytes()[9_000..10_000]);
	}
}

#[test]
fn recipes_go_on_until_a_blob_takes_less() {
	let mut phone = Device::new("versions many");
	let mut stored = phone.open();
	let mut file = phone.file();
	let mut content = page(300);
	let mut versions = vec![content.clone()];
	let mut whole = vec![
		phone
			.save(&mut stored, &mut file, content.as_bytes())
			.recipe
			.is_none(),
	];
	for edit in 0..120 {
		let line = format!("Line {} of", edit * 37 % 300);
		content = content.replace(&line, &format!("{line} (edited {edit})"));
		let parcel = phone.save(&mut stored, &mut file, content.as_bytes());
		whole.push(parcel.recipe.is_none());
		versions.push(content.clone());
	}
	let blobs = whole.iter().filter(|whole| **whole).count();
	assert!(
		(2..=16).contains(&blobs),
		"{blobs} of 121 versions are whole"
	);
	assert!(!whole[1] && !whole[2], "the first ones are recipes");
	for (version, whole) in versions.iter().zip(whole) {
		let reader = phone.read(&stored, version.as_bytes()).expect("opens");
		assert_eq!(is_recipe(&reader), !whole);
	}
	assert_eq!(stored.check_log_file(&|| false), Some(Vec::new()));
}

#[test]
fn much_new_text_is_a_blob_of_its_own_that_names_its_version() {
	for (name, added) in [("a row", 20_000), ("a file", 200_000)] {
		let mut phone = Device::new(&format!("versions much new, {name}"));
		let mut stored = phone.open();
		let mut file = phone.file();
		let first = noise("first", 300_000);
		phone.save(&mut stored, &mut file, &first);
		let mut second = first.clone();
		second.splice(100_000..100_000, noise("second", added));
		let hash = phone.keep(&mut stored, &file, &second);
		assert_eq!(
			stored.log().texts(&phone.keys).expect("reads").len(),
			0,
			"its key comes with the change"
		);
		let parcel = phone
			.state(&mut stored, &mut file, (hash, second.len()))
			.expect("commits");
		assert!(parcel.recipe.expect("has a recipe").byte_len() < 300);
		let texts = stored.log().texts(&phone.keys).expect("reads");
		assert_eq!(texts.len(), 1);
		assert_eq!(texts[0].1.version(), Some(hash));
		assert!(stored.holds_sealed(&texts[0].0), "in place");
		// A third version is read from both.
		let third = [&second[..], b"the end"].concat();
		phone.save(&mut stored, &mut file, &third);
		assert_eq!(stored.log().texts(&phone.keys).expect("reads").len(), 1);
		for stored in phone.now_and_later(stored) {
			for content in [&first, &second, &third] {
				phone.read(&stored, content).expect("opens");
			}
			assert_eq!(phone.sources(&stored, &third).len(), 2);
			let inventory = stored.blob_inventory(&BTreeSet::new()).expect("reads");
			assert_eq!(inventory.keyless, []);
			let text = texts[0].1.content;
			assert!(inventory.held.contains(&text), "a check reads it too");
			assert!(
				!stored.holds_blob(&text).expect("reads"),
				"it is no file's content"
			);
		}
	}
}

#[test]
fn a_version_whose_change_never_comes_leaves_nothing() {
	let mut phone = Device::new("versions never committed");
	let mut stored = phone.open();
	let mut file = phone.file();
	let first = noise("first", 300_000);
	phone.save(&mut stored, &mut file, &first);
	let mut second = first.clone();
	second.extend(noise("much", 200_000));
	phone.keep(&mut stored, &file, &second);
	let mut third = first.clone();
	third.extend(noise("less", 10_000));
	phone.keep(&mut stored, &file, &third);
	let being_written = || {
		let folder = phone.path.with_file_name("tmp");
		std::fs::read_dir(folder).map_or(0, Iterator::count)
	};
	assert_eq!(being_written(), 1, "the large text");
	drop(stored);
	assert_eq!(being_written(), 0);
	let stored = phone.open();
	assert_eq!(stored.log().texts(&phone.keys).expect("reads").len(), 0);
	for content in [&second, &third] {
		assert!(matches!(
			phone.read(&stored, content),
			Err(StoreError::MissingBlob)
		));
	}
	let inventory = stored.blob_inventory(&BTreeSet::new()).expect("reads");
	assert_eq!(
		inventory.keyless,
		[],
		"the small one is noted, and goes a day later"
	);
	let later = start() + 25 * 60 * 60 * 1_000;
	let blobs = nibkeep_store::ReplicaBlobs::of(&phone.root);
	blobs.settle_unnamed(later).expect("settles");
	assert_eq!(stored.sealed_blobs().expect("lists").len(), 1);
}

#[test]
fn a_crash_between_saving_and_placing_new_text_loses_nothing() {
	let mut phone = Device::new("versions crash");
	let mut stored = phone.open();
	let mut file = phone.file();
	let first = noise("first", 300_000);
	phone.save(&mut stored, &mut file, &first);
	let mut second = first.clone();
	second.extend(noise("much", 200_000));
	phone.save(&mut stored, &mut file, &second);
	let sealed = stored.log().texts(&phone.keys).expect("reads")[0].0;
	drop(stored);
	// As the crash left it: the file is still among those being written, under its name.
	let placed = nibkeep_store::place_in(&nibkeep_store::blob_directory(&phone.root), &sealed);
	let hex = placed.file_name().expect("a name").to_str().expect("text");
	let name = format!("blake3-{hex}");
	let staged = phone.path.with_file_name("tmp").join(name);
	std::fs::create_dir_all(staged.parent().expect("a folder")).expect("makes the folder");
	std::fs::rename(&placed, &staged).expect("moves it");
	let stored = phone.open();
	phone.read(&stored, &second).expect("opens");
	assert!(placed.exists());
}

#[test]
fn a_batch_saves_versions_with_their_new_text() {
	let mut phone = Device::new("versions batch");
	let mut stored = phone.open();
	let mut contents = Vec::new();
	let mut files: Vec<File> = (0..4).map(|_| phone.file()).collect();
	for (index, file) in files.iter_mut().enumerate() {
		let content = noise(&format!("file {index}"), 100_000);
		phone.save(&mut stored, file, &content);
		contents.push(content);
	}
	let mut kept = Vec::new();
	for (index, (file, content)) in files.iter().zip(&mut contents).enumerate() {
		content.extend(noise(
			&format!("more {index}"),
			[100, 10_000, 90_000, 0][index],
		));
		kept.push(phone.keep(&mut stored, file, content));
	}
	for abandon in [true, false] {
		let keys = phone.keys.clone();
		stored.begin_batch(&keys).expect("begins");
		for ((file, content), hash) in files.iter_mut().zip(&contents).zip(&kept).take(3) {
			let before = file.newest;
			phone
				.state(&mut stored, file, (*hash, content.len()))
				.expect("commits");
			if abandon {
				file.newest = before;
			}
		}
		if abandon {
			stored.abandon_batch();
			assert_eq!(stored.log().texts(&phone.keys).expect("reads").len(), 0);
			// They are kept again, as a program that tries once more does.
			for (file, content) in files.iter().zip(&contents) {
				phone.keep(&mut stored, file, content);
			}
		} else {
			stored.end_batch().expect("saves");
		}
	}
	for stored in phone.now_and_later(stored) {
		assert_eq!(stored.log().texts(&phone.keys).expect("reads").len(), 2);
		for content in &contents {
			phone.read(&stored, content).expect("opens");
		}
		let inventory = stored.blob_inventory(&BTreeSet::new()).expect("reads");
		assert_eq!(inventory.keyless, []);
	}
}

#[test]
fn a_content_that_the_file_had_before_is_not_kept_twice() {
	let mut phone = Device::new("versions back");
	let mut stored = phone.open();
	let mut file = phone.file();
	let first = page(400);
	let second = first.replace("Line 7 of", "Line seven of");
	let third = first.replace("Line 9 of", "Line nine of");
	for content in [&first, &second, &third] {
		phone.save(&mut stored, &mut file, content.as_bytes());
	}
	// Back to the second, then to the first: each is read as it was before.
	for content in [&second, &first] {
		let parcel = phone.save(&mut stored, &mut file, content.as_bytes());
		assert_eq!(parcel.recipe, None);
		phone.read(&stored, content.as_bytes()).expect("opens");
	}
	// Another file with the second's content has a source of its own, as the first file's may
	// be purged.
	let mut other = phone.file();
	phone.save(&mut stored, &mut other, b"Something else.\n");
	phone.save(&mut stored, &mut other, second.as_bytes());
	assert!(
		stored
			.holds_ordinary_blob(&Hash::of(second.as_bytes()))
			.expect("reads")
	);
}

#[test]
fn a_version_is_sealed_whole_where_a_recipe_would_not_do() {
	let mut phone = Device::new("versions whole");
	let mut stored = phone.open();
	// Nothing in common.
	let mut file = phone.file();
	phone.save(&mut stored, &mut file, &noise("one", 50_000));
	let other = noise("other", 50_000);
	assert_eq!(phone.save(&mut stored, &mut file, &other).recipe, None);
	// Less than half of what is held is used still.
	let less = &other[..20_000];
	assert_eq!(phone.save(&mut stored, &mut file, less).recipe, None);
	phone.read(&stored, less).expect("opens");
	// What the version before is read from is damaged.
	let more = [less, b"more"].concat();
	let sealed = (stored.held_copies(&Hash::of(less), false)).expect("reads")[0].0;
	drop(stored);
	let rows = rusqlite::Connection::open(phone.root.join("blobs.sqlite")).expect("opens");
	let sql = "UPDATE blobs SET bytes = zeroblob(length(bytes)) WHERE sealed = ?1";
	let changed = rows.execute(sql, [sealed.to_multihash()]);
	assert_eq!(changed.expect("writes"), 1);
	drop(rows);
	let mut stored = phone.open();
	assert_eq!(phone.save(&mut stored, &mut file, &more).recipe, None);
	phone.read(&stored, &more).expect("opens");
	// An empty content, and one after it.
	for content in [&b""[..], b"short", b"", &noise("two", 30_000)] {
		phone.save(&mut stored, &mut file, content);
		phone.read(&stored, content).expect("opens");
	}
}

#[test]
fn a_version_whose_source_was_purged_meanwhile_is_not_committed() {
	let mut phone = Device::new("versions purged");
	let mut stored = phone.open();
	let mut file = phone.file();
	let first = page(400);
	phone.save(&mut stored, &mut file, first.as_bytes());
	let second = first.replace("Line 7 of", "Line seven of");
	let hash = phone.keep(&mut stored, &file, second.as_bytes());
	stored
		.purge_blob(
			&phone.author,
			&phone.keys,
			&Hash::of(first.as_bytes()),
			start(),
			&mut phone.rng,
		)
		.expect("purges");
	let refused = phone.state(&mut stored, &mut file, (hash, second.len()));
	assert!(
		matches!(refused, Err(StoreError::MissingBlob)),
		"{refused:?}"
	);
	// Kept once more, it is whole.
	assert_eq!(
		phone.save(&mut stored, &mut file, second.as_bytes()).recipe,
		None
	);
	phone.read(&stored, second.as_bytes()).expect("opens");
}

#[test]
fn a_purge_tells_which_versions_it_would_leave_without_a_source() {
	let mut phone = Device::new("versions purge");
	let mut stored = phone.open();
	let mut file = phone.file();
	let first = noise("first", 50_000);
	let second = [&first[..], &noise("second", 10_000)].concat();
	let third = [&second[..], b"third"].concat();
	let mut statements = Vec::new();
	for content in [&first, &second, &third] {
		phone.save(&mut stored, &mut file, content);
		statements.push(file.newest.expect("has a version").1);
	}
	let [one, two, three] = [&first, &second, &third].map(|content| Hash::of(content));
	let left = |purged: &[usize], contents: &[Hash]| {
		let purged: Vec<StatementId> = purged.iter().map(|index| statements[*index]).collect();
		phone.left_without(&stored, &purged, contents)
	};
	assert_eq!(left(&[0], &[one]), BTreeSet::from([two, three]));
	// The third takes the second's new text too, which goes with the second.
	assert_eq!(left(&[1], &[two]), BTreeSet::from([three]));
	assert_eq!(left(&[2], &[three]), BTreeSet::new());
	assert_eq!(left(&[0, 1, 2], &[one, two, three]), BTreeSet::new());
	// Where that content stays, for another value, it is not this file's any more.
	assert_eq!(left(&[0], &[]), BTreeSet::from([two, three]));
	let texts = |contents: &[Hash]| {
		let sealed = stored.log().sealed_of(contents, false, &phone.keys);
		sealed.expect("reads").len()
	};
	assert_eq!([texts(&[one]), texts(&[two]), texts(&[three])], [1, 1, 0]);
	assert_eq!(
		(stored.named_by_versions((file.entity, &CONTENT), &phone.keys))
			.expect("reads")
			.len(),
		2
	);

	// A version sealed whole has a source of its own, and the purge leaves it.
	let sealed = stored.open_content(&three, &phone.keys).expect("opens");
	stored
		.import_blob(&phone.keys, sealed, start(), &mut phone.rng)
		.expect("seals it whole");
	let purge = (&[one, two][..], false);
	stored
		.purge_with_blobs(
			&phone.author,
			&phone.keys,
			&statements[..2],
			purge,
			start(),
			&mut phone.rng,
		)
		.expect("purges");
	assert_eq!(stored.log().texts(&phone.keys).expect("reads").len(), 0);
	assert!(!is_recipe(&phone.read(&stored, &third).expect("opens")));
	for gone in [&first, &second] {
		assert!(matches!(
			phone.read(&stored, gone),
			Err(StoreError::MissingBlob)
		));
	}
	assert_eq!(stored.sealed_blobs().expect("lists").len(), 1);
}

#[test]
fn a_version_stated_beside_a_purged_value_loses_its_recipe() {
	let mut phone = Device::new("versions purge beside");
	let mut stored = phone.open();
	let mut file = phone.file();
	let first = page(400);
	phone.save(&mut stored, &mut file, first.as_bytes());
	let second = first.replace("Line 7 of", "Line seven of");
	let hash = phone.keep(&mut stored, &file, second.as_bytes());
	let name = "org.nibkeep.name".parse().expect("a field name");
	let named = Statement::new(
		phone.rng.statement_id(),
		file.entity,
		name,
		Value::Text("a password".into()),
	);
	let purged = named.id;
	let value = Value::content_of(hash, second.len() as u64);
	let version = Statement::new(phone.rng.statement_id(), file.entity, CONTENT, value);
	let before = file.newest.expect("has a version").1;
	let operations = vec![
		Operation::assert(named),
		Operation::replace(version, [before]),
	];
	let parcel = stored
		.commit(
			&phone.author,
			&phone.keys,
			operations,
			start(),
			&mut phone.rng,
		)
		.expect("commits");
	assert!(parcel.recipe.is_some());
	assert_eq!(
		phone.left_without(&stored, &[purged], &[]),
		BTreeSet::from([hash])
	);
	// So does it where the version that the recipe names goes from the file.
	assert_eq!(
		phone.left_without(&stored, &[before], &[]),
		BTreeSet::from([hash])
	);
}

#[test]
fn a_version_of_a_wrong_length_is_not_committed_with_its_recipe() {
	let mut phone = Device::new("versions wrong length");
	let mut stored = phone.open();
	let mut file = phone.file();
	let first = page(400);
	phone.save(&mut stored, &mut file, first.as_bytes());
	let second = first.replace("Line 200 of", "The best line of");
	let hash = phone.keep(&mut stored, &file, second.as_bytes());
	let refused = phone.state(&mut stored, &mut file, (hash, second.len() + 1));
	assert!(matches!(refused, Err(StoreError::MissingBlob)));
	phone.save(&mut stored, &mut file, second.as_bytes());
	phone.read(&stored, second.as_bytes()).expect("opens");
}

#[test]
fn a_recipe_gives_only_a_version_of_its_length() {
	let mut phone = Device::new("versions other length");
	let mut stored = phone.open();
	let mut file = phone.file();
	let first = noise("first", 10_000);
	phone.save(&mut stored, &mut file, &first);
	let part = &first[..5_000];
	let from = Piece::Taken {
		content: 0,
		start: 0,
		length: 5_000,
	};
	let recipe = Recipe::new(&[Hash::of(&first)], [from]).expect("is one");
	// As a program that does not check it would record it.
	for (length, reads) in [(5_001, false), (5_000, true)] {
		let value = Value::content_of(Hash::of(part), length);
		let id = phone.rng.statement_id();
		let statement = Statement::new(id, file.entity, CONTENT, value);
		let operations = vec![Operation::assert(statement)];
		let with = (operations, Some(cbor::to_vec(&recipe)));
		stored
			.commit_with_recipe(&phone.author, &phone.keys, with, start(), &mut phone.rng)
			.expect("commits");
		assert_eq!(phone.read(&stored, part).is_ok(), reads);
	}
}

#[test]
fn the_sources_of_current_versions_pass_over_a_payload_that_does_not_read() {
	let mut phone = Device::new("versions unread payload");
	let mut stored = phone.open();
	let mut file = phone.file();
	let first = page(400);
	let mut changes = vec![phone.save(&mut stored, &mut file, first.as_bytes()).id()];
	// A device that turned against its user signs a change with a good key and a recipe that
	// opens, whose header names a sealed statement that the payload does not hold.
	let timestamp = nibkeep_time::Timestamp::new(start() + 1, 0);
	let mut draft =
		nibkeep_log::Draft::new([changes[0]], timestamp, nibkeep_log::Payload::default());
	let recipe = Recipe::new(
		&[Hash::of(first.as_bytes())],
		[Piece::Taken {
			content: 0,
			start: 0,
			length: 100,
		}],
	);
	draft.recipe = Some(cbor::to_vec(&recipe.expect("is one")));
	draft.record_keys = [(phone.rng.statement_id(), Hash::of(b"no key"))].into();
	let space = stored.log().space();
	let forged =
		nibkeep_log::Change::create(space, &phone.keys, &phone.author, &draft, &mut phone.rng);
	stored
		.receive(&forged, &phone.keys, start())
		.expect("takes it, and its payload adds nothing");
	assert!(
		stored.log().payload(forged.id(), &phone.keys).is_err(),
		"it does not read"
	);
	changes.push(forged.id());
	let second = first.replace("Line 200 of", "The best line of");
	changes.push(phone.save(&mut stored, &mut file, second.as_bytes()).id());
	let held: BTreeSet<Hash> = (stored.sealed_blobs().expect("lists"))
		.into_iter()
		.collect();
	assert_eq!(held.len(), 1);
	let sources = stored.sources_of_current(&changes, &phone.keys);
	assert_eq!(sources.expect("passes over it"), held);
}

#[test]
fn a_recipe_that_names_a_content_of_another_file_gives_nothing() {
	let mut phone = Device::new("versions names another");
	let mut stored = phone.open();
	let mut file = phone.file();
	let first = noise("first", 10_000);
	phone.save(&mut stored, &mut file, &first);
	let from = Piece::Taken {
		content: 0,
		start: 0,
		length: 5_000,
	};
	let recipe = Recipe::new(&[Hash::of(&first)], [from]).expect("is one");
	for (of, reads) in [(phone.rng.entity_id(), false), (file.entity, true)] {
		let value = Value::content_of(Hash::of(&first[..5_000]), 5_000);
		let statement = Statement::new(phone.rng.statement_id(), of, CONTENT, value);
		let with = (
			vec![Operation::assert(statement)],
			Some(cbor::to_vec(&recipe)),
		);
		stored
			.commit_with_recipe(&phone.author, &phone.keys, with, start(), &mut phone.rng)
			.expect("commits");
		assert_eq!(phone.read(&stored, &first[..5_000]).is_ok(), reads);
	}
}

#[test]
fn a_content_kept_for_one_file_is_not_committed_for_another() {
	let mut phone = Device::new("versions of another");
	let mut stored = phone.open();
	let mut file = phone.file();
	let first = page(400);
	phone.save(&mut stored, &mut file, first.as_bytes());
	let second = first.replace("Line 7 of", "Line seven of");
	let hash = phone.keep(&mut stored, &file, second.as_bytes());
	let mut other = phone.file();
	let refused = phone.state(&mut stored, &mut other, (hash, second.len()));
	assert!(
		matches!(refused, Err(StoreError::MissingBlob)),
		"{refused:?}"
	);
	// Its own file's change still takes it.
	phone
		.state(&mut stored, &mut file, (hash, second.len()))
		.expect("commits");
	phone.read(&stored, second.as_bytes()).expect("opens");
}

#[test]
fn another_replica_reads_a_version_once_it_has_what_the_recipe_names() {
	let mut phone = Device::new("versions sent");
	let laptop = phone.another("versions received");
	let mut stored = phone.open();
	let mut received = laptop.open();
	let mut file = phone.file();
	let first = noise("first", 100_000);
	let mut second = first.clone();
	second.splice(50_000..50_000, noise("new", 10_000));
	let mut parcels = Vec::new();
	for content in [&first, &second] {
		parcels.push(phone.save(&mut stored, &mut file, content));
	}
	for parcel in &parcels {
		received
			.receive(parcel, &laptop.keys, start())
			.expect("receives");
	}
	assert_eq!(laptop.sources(&received, &second).len(), 2);
	for sealed in stored.sealed_blobs().expect("lists") {
		let hash = Hash::of(&second);
		assert!(!received.holds_content(&hash, &laptop.keys).expect("reads"));
		assert!(matches!(
			laptop.read(&received, &second),
			Err(StoreError::MissingBlob)
		));
		for wrapped in (stored.log().wrapped_blob_keys_of(&sealed)).expect("reads") {
			received
				.receive_blob_key(sealed, wrapped, &laptop.keys)
				.expect("takes the key");
		}
		let (size, blob) = (stored.open_sealed_blob(&sealed).expect("opens")).expect("is held");
		received
			.receive_sealed_blob(&laptop.keys, sealed, size, blob)
			.expect("keeps it");
	}
	laptop.read(&received, &second).expect("opens");
}

proptest! {
	#![proptest_config(ProptestConfig::with_cases(24))]

	/// Whatever is done to a file, every version reads back, also after the space was opened
	/// again, and none is held twice.
	#[test]
	fn every_version_reads_back(
		seed in any::<u64>(),
		start_len in 0..60_000_usize,
		edits in prop::collection::vec((any::<prop::sample::Index>(), 0..9_000_usize, prop_oneof![
			3 => 0..200_usize,
			1 => 0..30_000_usize,
		], any::<bool>()), 1..25),
	) {
		let name = format!("versions random {seed}");
		let mut phone = Device::new(&name);
		let mut stored = phone.open();
		let mut file = phone.file();
		let mut content = page(start_len / 50).into_bytes();
		let mut versions = vec![content.clone()];
		phone.save(&mut stored, &mut file, &content);
		for (round, (at, gone, put, prose)) in edits.into_iter().enumerate() {
			let at = at.index(content.len() + 1);
			let end = (at + gone * usize::from(round % 3 == 0)).min(content.len());
			let new = if prose { page(put / 50).into_bytes() } else { noise(&format!("{seed} {round}"), put) };
			content.splice(at..end, new);
			phone.save(&mut stored, &mut file, &content);
			phone.read(&stored, &content).expect("opens");
			versions.push(content.clone());
		}
		drop(stored);
		let stored = phone.open();
		for version in &versions {
			phone.read(&stored, version).expect("opens");
		}
		let inventory = stored.blob_inventory(&BTreeSet::new()).expect("reads");
		prop_assert_eq!(inventory.keyless, []);
		prop_assert_eq!(stored.check_log_file(&|| false), Some(Vec::new()));
		drop(stored);
		let _ = std::fs::remove_dir_all(&phone.root);
	}
}
