//! What a purge of some versions of a file takes, and what the versions that stay are read
//! from after it (`docs/spec/files.md`, section 7).

use std::collections::BTreeSet;

use nibkeep_base::{ChangeId, Hash, StatementId};
use nibkeep_crypto::Key;
use nibkeep_log::{Change, Draft, History as _, Payload, SpaceKeys};
use nibkeep_model::{Operation, Statement, Value};
use nibkeep_store::{StoreError, StoredLog};
use nibkeep_time::Timestamp;
use nibkeep_versions::{Piece, Recipe};

use crate::blobs::{Device, start};
use crate::packs::{hand_over, packs, state_falsely};
use crate::versions::{CONTENT, File, page};

impl Device {
	/// The contents of versions that a purge would leave without a source.
	pub(crate) fn left_without(
		&self,
		stored: &StoredLog,
		purged: &[StatementId],
		contents: &[Hash],
	) -> BTreeSet<Hash> {
		let contents = contents.iter().copied().collect();
		let going = stored.going(purged, &contents, &self.keys).expect("reads");
		stored.left_by(&going, &self.keys).expect("reads").without
	}

	fn purge(&mut self, stored: &mut StoredLog, purged: &[StatementId], contents: &[Hash]) {
		stored
			.purge_with_blobs(
				&self.author,
				&self.keys,
				purged,
				(contents, false),
				start(),
				&mut self.rng,
			)
			.expect("purges");
	}

	/// Gives versions of a file that a purge leaves without a source a pack together, and those
	/// that it takes none of a sealed copy each: how many went into packs.
	fn give_sources(
		&mut self,
		stored: &mut StoredLog,
		purged: &[StatementId],
		contents: &[Hash],
	) -> usize {
		let contents = contents.iter().copied().collect();
		let going = stored.going(purged, &contents, &self.keys).expect("reads");
		let mut left = stored.left_by(&going, &self.keys).expect("reads").without;
		let mut packed = BTreeSet::new();
		for (file, versions) in stored.old_versions(&left, &going).expect("reads") {
			let versions = versions.into_keys().collect();
			let by = (&self.author, &self.keys);
			packed.extend(
				stored
					.pack_these(by, (file, &versions, &going), start(), &mut self.rng)
					.expect("packs"),
			);
		}
		self.take_in(stored);
		left.retain(|content| !packed.contains(content));
		for content in left {
			let reader = stored.open_content(&content, &self.keys).expect("opens");
			stored
				.import_blob(&self.keys, reader, start(), &mut self.rng)
				.expect("seals");
		}
		let after = stored.left_by(&going, &self.keys).expect("reads");
		// The word of a sealed copy's key is good here, as this device sealed them all.
		assert!(
			after.without.is_empty() && after.to_come.is_empty(),
			"{after:?}"
		);
		packed.len()
	}
}

/// A file with this many versions, each with a line edited: their contents and statements.
pub(crate) fn edited(
	device: &mut Device,
	stored: &mut StoredLog,
	versions: usize,
) -> (File, Vec<String>, Vec<StatementId>) {
	let mut file = device.file();
	let (mut contents, mut statements) = (Vec::new(), Vec::new());
	let mut content = page(300);
	for edit in 0..versions {
		content = content.replace(&format!("Line {edit} of"), &format!("Row {edit} of"));
		device.save(stored, &mut file, content.as_bytes());
		contents.push(content.clone());
		statements.push(file.newest.expect("it was saved").1);
	}
	(file, contents, statements)
}

/// How many changes the replica says it lacks something of, but those that were purged.
fn lacking(stored: &StoredLog) -> usize {
	let is_purged = |id| (stored.log().history().is_change_purged(id)).expect("reads");
	(stored.log().summaries().expect("reads").iter())
		.filter(|summary| !summary.complete && !is_purged(summary.id))
		.count()
}

fn hash(content: &str) -> Hash {
	Hash::of(content.as_bytes())
}

/// The numbers of the versions that a device reads.
pub(crate) fn read(device: &Device, stored: &StoredLog, versions: &[String]) -> Vec<usize> {
	(versions.iter().enumerate())
		.filter(|(_, version)| device.read(stored, version.as_bytes()).is_ok())
		.map(|(number, _)| number)
		.collect()
}

pub(crate) fn all_but(versions: usize, purged: &[usize]) -> Vec<usize> {
	(0..versions).filter(|at| !purged.contains(at)).collect()
}

#[test]
fn versions_that_lose_their_pack_go_into_another_together() {
	let mut phone = Device::new("purges packed");
	let mut stored = phone.open();
	let (file, versions, statements) = edited(&mut phone, &mut stored, 60);
	let made = phone.pack(&mut stored, &file).expect("makes one");
	phone.take_in(&mut stored);
	phone.spare(&mut stored);
	let going = stored.packs_covering(&statements[3..4]).expect("reads");
	let purged = [statements[3], going[0].0];
	let contents = [hash(&versions[3]), going[0].1];
	assert_eq!(
		phone.give_sources(&mut stored, &purged, &contents),
		made.versions - 1
	);
	phone.purge(&mut stored, &purged, &contents);
	assert_eq!(read(&phone, &stored, &versions), all_but(60, &[3]));
	phone.take_in(&mut stored);
	phone.spare(&mut stored);
	assert_eq!(packs(&stored).len(), 1);
	assert!(!packs(&stored).contains(&going[0].1));
	assert_eq!(read(&phone, &stored, &versions), all_but(60, &[3]));
	assert_eq!(lacking(&stored), 0);
	drop(stored);
	let stored = phone.open();
	assert_eq!(read(&phone, &stored, &versions), all_but(60, &[3]));
}

#[test]
fn versions_read_from_a_purged_blob_go_into_a_pack_and_the_newest_is_sealed_whole() {
	let mut phone = Device::new("purges recipes");
	let mut stored = phone.open();
	let (_, versions, statements) = edited(&mut phone, &mut stored, 5);
	assert_eq!(stored.sealed_blobs().expect("lists").len(), 1);
	let contents = [hash(&versions[0])];
	assert_eq!(
		phone.give_sources(&mut stored, &statements[..1], &contents),
		3
	);
	phone.purge(&mut stored, &statements[..1], &contents);
	assert_eq!(read(&phone, &stored, &versions), all_but(5, &[0]));
	// A pack, and the newest version.
	assert_eq!(stored.sealed_blobs().expect("lists").len(), 2);
}

/// What another file's recipe and pack say that they give is no source of a version that a
/// purge takes the source of.
#[test]
fn a_version_that_only_another_file_says_it_gives_gets_a_source() {
	for reads_back in [false, true] {
		let mut phone = Device::new(&format!("purges false {reads_back}"));
		let mut stored = phone.open();
		let (_, versions, statements) = edited(&mut phone, &mut stored, 5);
		let mut laptop = phone.another(&format!("purges false {reads_back}, infected"));
		let mut there = laptop.open();
		hand_over(&stored, (&laptop, &mut there), |_| true);
		for before in [true, false] {
			let than = (before, statements[2]);
			state_falsely(&mut laptop, &mut there, versions[2].as_bytes(), than);
		}
		hand_over(&there, (&phone, &mut stored), |_| true);
		if reads_back {
			phone.take_in(&mut stored);
		}
		let contents = [hash(&versions[0])];
		let left = phone.left_without(&stored, &statements[..1], &contents);
		let going = (stored.going(&statements[..1], &contents.into(), &phone.keys)).expect("reads");
		let to_come = (stored.left_by(&going, &phone.keys).expect("reads")).to_come;
		let needing: BTreeSet<Hash> = left.union(&to_come).copied().collect();
		assert_eq!(needing, versions[1..].iter().map(|it| hash(it)).collect());
		assert_eq!(left.contains(&hash(&versions[2])), reads_back);
	}
}

/// The changes that state versions.
fn changes(stored: &StoredLog, statements: &[StatementId]) -> Vec<ChangeId> {
	(statements.iter())
		.map(|statement| {
			let state = stored.log().state();
			let recorded = nibkeep_model::storage::Statements::get(state.storage(), *statement);
			let change = recorded.expect("reads").expect("is there").change;
			ChangeId::from_hash(change.expect("a change states it"))
		})
		.collect()
}

fn recipes(stored: &StoredLog, changes: &[ChangeId]) -> Vec<bool> {
	(changes.iter())
		.map(|change| {
			let parcel = stored.log().parcel(*change).expect("reads");
			parcel.expect("is there").recipe.is_some()
		})
		.collect()
}

#[test]
fn a_recipe_that_names_what_was_purged_goes_for_good() {
	let mut phone = Device::new("purges recipes, one");
	let mut stored = phone.open();
	let (mut file, mut versions, statements) = edited(&mut phone, &mut stored, 3);
	let mut laptop = phone.another("purges recipes, another");
	let mut received = laptop.open();
	hand_over(&stored, (&laptop, &mut received), |_| true);
	let later = changes(&stored, &statements[1..]);
	assert_eq!(recipes(&stored, &later), [true, true]);
	let before = (stored.log().parcel(later[1]).expect("reads")).expect("is there");

	let contents = [hash(&versions[0])];
	phone.give_sources(&mut stored, &statements[..1], &contents);
	phone.purge(&mut stored, &statements[..1], &contents);
	assert_eq!(recipes(&stored, &later), [false, false]);
	assert_eq!(lacking(&stored), 0, "it needs them from nobody");
	// It takes none again, also once it opened its files anew.
	drop(stored);
	let mut stored = phone.open();
	stored
		.receive(&before, &phone.keys, start())
		.expect("receives");
	assert_eq!(recipes(&stored, &later), [false, false]);
	assert_eq!(read(&phone, &stored, &versions), all_but(3, &[0]));

	// A version that the laptop made meanwhile is read from the purged one too.
	versions.push(versions[2].replace("Line 200 of", "Row 200 of"));
	laptop.save(&mut received, &mut file, versions[3].as_bytes());
	let made = changes(&received, &[file.newest.expect("it was saved").1]);
	hand_over(&received, (&phone, &mut stored), |_| true);
	assert_eq!(recipes(&stored, &made), [true]);
	assert_eq!(read(&phone, &stored, &versions), all_but(4, &[0, 3]));
	assert_eq!(
		let_go(&phone, &mut stored, [made[0]]),
		0,
		"it has no other source"
	);
	// Once the laptop took the purge in, and sealed it whole, the phone needs it no more.
	let reader = (received.open_content(&hash(&versions[3]), &laptop.keys)).expect("opens");
	received
		.import_blob(&laptop.keys, reader, start(), &mut laptop.rng)
		.expect("seals");
	hand_over(&stored, (&laptop, &mut received), |_| true);
	assert_eq!(recipes(&received, &made), [false]);
	assert_eq!(read(&laptop, &received, &versions), all_but(4, &[0]));
	hand_over(&received, (&phone, &mut stored), |_| true);
	assert_eq!(let_go(&phone, &mut stored, [made[0]]), 1);
	assert_eq!(recipes(&stored, &made), [false]);
	assert_eq!(read(&phone, &stored, &versions), all_but(4, &[0]));

	// Nor does a tablet that gets all from the laptop, which has no recipe to give.
	let tablet = phone.another("purges recipes, a third");
	let mut came = tablet.open();
	hand_over(&received, (&tablet, &mut came), |_| true);
	assert!(lacking(&came) > 0);
	let all: BTreeSet<ChangeId> = came
		.log()
		.summaries()
		.expect("reads")
		.iter()
		.map(|it| it.id)
		.collect();
	assert!(let_go(&tablet, &mut came, all) > 0);
	assert_eq!(read(&tablet, &came, &versions), all_but(4, &[0]));
}

/// The changes that came, or were read now, may leave a recipe that nothing can come of: how
/// many a device lets go of.
fn let_go(
	device: &Device,
	stored: &mut StoredLog,
	changes: impl Into<BTreeSet<ChangeId>>,
) -> usize {
	stored
		.let_go_of_recipes((&changes.into(), &BTreeSet::new()), &device.keys)
		.expect("lets go")
}

/// A version that came before the space key it was sealed with stops nothing, and its recipe is
/// judged once the key came.
#[test]
fn a_recipe_under_a_key_that_came_later_goes_once_the_change_is_read() {
	let mut phone = Device::new("purges later key, one");
	let mut stored = phone.open();
	let (mut file, mut versions, statements) = edited(&mut phone, &mut stored, 3);
	let mut laptop = phone.another("purges later key, another");
	let mut received = laptop.open();
	hand_over(&stored, (&laptop, &mut received), |_| true);
	// The laptop saves a version under a new key while the phone purges what it is read from.
	laptop.keys.insert(7, Key::generate(&mut laptop.rng));
	versions.push(versions[2].replace("Line 200 of", "Row 200 of"));
	laptop.save(&mut received, &mut file, versions[3].as_bytes());
	let made = changes(&received, &[file.newest.expect("it was saved").1]);
	let contents = [hash(&versions[0])];
	phone.give_sources(&mut stored, &statements[..1], &contents);
	phone.purge(&mut stored, &statements[..1], &contents);
	hand_over(&received, (&phone, &mut stored), |_| true);
	assert_eq!(let_go(&phone, &mut stored, [made[0]]), 0, "nobody can tell");
	assert_eq!(recipes(&stored, &made), [true]);

	// A copy of the version sealed whole comes, and then the key of both.
	let mut tablet = laptop.another("purges later key, a third");
	let mut whole = tablet.open();
	tablet.import(&mut whole, versions[3].as_bytes());
	hand_over(&whole, (&phone, &mut stored), |_| true);
	phone.keys = laptop.keys.clone();
	let read_now = stored.open_changes(&phone.keys).expect("opens them");
	let known_now = stored.open_blob_keys(&phone.keys).expect("opens them");
	assert_eq!(read_now, BTreeSet::from([made[0]]));
	assert_eq!(known_now, BTreeSet::from([hash(&versions[3])]));
	assert_eq!(let_go(&phone, &mut stored, read_now), 1);
	assert_eq!(recipes(&stored, &made), [false]);
	assert_eq!(lacking(&stored), 0, "it needs it from nobody");
	assert_eq!(read(&phone, &stored, &versions), all_but(4, &[0]));
}

/// A change that nobody can read, as its key is nobody's or its payload is none, stops neither
/// the purge of a change that it builds on, nor its own, nor what a replica does after one.
#[test]
fn a_change_that_nobody_can_read_stops_no_purge() {
	for fits in [true, false] {
		let mut phone = Device::new(&format!("purges unreadable {fits}"));
		let mut stored = phone.open();
		let (file, versions, statements) = edited(&mut phone, &mut stored, 5);
		let known = phone.keys.clone();
		let others = SpaceKeys::new(7, Key::generate(&mut phone.rng));
		let id = phone.rng.statement_id();
		let value = Value::content_of(Hash::of(b"x"), 1);
		let payload = Payload {
			operations: vec![Operation::assert(Statement::new(
				id,
				file.entity,
				CONTENT,
				value,
			))],
			..Payload::default()
		};
		let made = changes(&stored, &statements);
		let whole = Piece::Taken {
			content: 0,
			start: 0,
			length: 1,
		};
		let recipe = Recipe::new(&[hash(&versions[4])], [whole]).expect("is one");
		let mut draft = Draft::new([made[4]], Timestamp::new(start() + 1_000, 0), payload);
		draft.recipe = Some(nibkeep_base::cbor::to_vec(&recipe));
		if !fits {
			// Its header tells of a secret that the payload does not hold.
			draft.record_keys.insert(id, Hash::of(b"no key"));
		}
		let keys = if fits { &others } else { &known };
		let unreadable = Change::create(phone.space, keys, &phone.author, &draft, &mut phone.rng);
		let mut parcels = vec![unreadable];
		for (later, purged) in [made[0], parcels[0].id()].into_iter().enumerate() {
			let on = parcels.last().expect("has one").id();
			let at = Timestamp::new(start() + 2_000 + later as u64, 0);
			let mut draft = Draft::new([on], at, Payload::default());
			draft.purges.changes.insert(purged);
			let author = &phone.author;
			parcels.push(Change::create(
				phone.space,
				&known,
				author,
				&draft,
				&mut phone.rng,
			));
		}
		for parcel in &parcels {
			if let Some(going) = stored.going_with(parcel, &phone.keys).expect("reads") {
				stored.left_by(&going, &phone.keys).expect("reads");
				let packs = stored.packs_before(parcel.id(), &phone.keys);
				assert_eq!(packs.expect("reads"), BTreeSet::new());
			}
			(stored.receive(parcel, &phone.keys, start() + 9_000)).expect("takes it");
			let packs = stored.packs_before(parcel.id(), &phone.keys);
			assert_eq!(packs.expect("reads"), BTreeSet::new());
			let_go(&phone, &mut stored, [parcel.id()]);
			assert_eq!(stored.stale_packs().expect("reads"), []);
		}
		for stored in phone.now_and_later(stored) {
			assert!(read(&phone, &stored, &versions).contains(&4));
		}
	}
}

/// A change that came with another change's key before its space key did is one that nobody can
/// read once the space key is there: it stops nothing either.
#[test]
fn a_change_with_a_false_key_stops_no_purge() {
	let mut phone = Device::new("purges false key");
	let mut stored = phone.open();
	let (file, versions, statements) = edited(&mut phone, &mut stored, 5);
	let made = changes(&stored, &statements);
	let later = SpaceKeys::new(7, Key::generate(&mut phone.rng));
	let mut change = |on: ChangeId, at: u64, purged: Option<ChangeId>| {
		let value = Value::content_of(Hash::of(b"x"), 1);
		let id = phone.rng.statement_id();
		let statement = Statement::new(id, file.entity, CONTENT, value);
		let mut payload = Payload::default();
		if purged.is_none() {
			payload.operations.push(Operation::assert(statement));
		}
		let mut draft = Draft::new([on], Timestamp::new(start() + at, 0), payload);
		draft.recipe = purged.is_none().then(|| vec![0x80]);
		draft.purges.changes.extend(purged);
		Change::create(phone.space, &later, &phone.author, &draft, &mut phone.rng)
	};
	let mut unreadable = change(made[4], 1_000, None);
	let mut purge = change(unreadable.id(), 2_000, Some(made[0]));
	let other = change(made[4], 3_000, None);
	unreadable.keys.clone_from(&other.keys);
	purge.keys.clone_from(&other.keys);
	for parcel in [&unreadable, &purge] {
		(stored.receive(parcel, &phone.keys, start() + 9_000)).expect("takes it");
	}
	let (epoch, key) = later.newest();
	phone.keys.insert(epoch, key.clone());
	let judge = |stored: &mut StoredLog| {
		for parcel in [&unreadable, &purge] {
			if let Some(going) = stored.going_with(parcel, &phone.keys).expect("reads") {
				stored.left_by(&going, &phone.keys).expect("reads");
			}
			let packs = stored.packs_before(parcel.id(), &phone.keys);
			assert_eq!(packs.expect("reads"), BTreeSet::new());
			let_go(&phone, stored, [parcel.id()]);
			assert_eq!(stored.stale_packs().expect("reads"), []);
		}
	};
	judge(&mut stored);
	stored.open_changes(&phone.keys).expect("opens them");
	judge(&mut stored);
	for stored in phone.now_and_later(stored) {
		assert!(read(&phone, &stored, &versions).contains(&4));
	}
}

#[test]
fn a_pack_made_without_knowing_of_a_purge_is_found() {
	let mut phone = Device::new("purges apart, one");
	let mut stored = phone.open();
	let (file, versions, statements) = edited(&mut phone, &mut stored, 20);
	let mut laptop = phone.another("purges apart, another");
	let mut received = laptop.open();
	hand_over(&stored, (&laptop, &mut received), |_| true);
	// The laptop packs all of them while the phone purges one.
	laptop.pack(&mut received, &file).expect("makes one");
	laptop.take_in(&mut received);
	let contents = [hash(&versions[4])];
	phone.give_sources(&mut stored, &statements[4..5], &contents);
	phone.purge(&mut stored, &statements[4..5], &contents);
	assert_eq!(stored.stale_packs().expect("reads"), []);
	assert_eq!(received.stale_packs().expect("reads"), []);
	hand_over(&received, (&phone, &mut stored), |_| true);
	hand_over(&stored, (&laptop, &mut received), |_| true);
	for (device, stored) in [(&mut phone, &mut stored), (&mut laptop, &mut received)] {
		device.take_in(stored);
		let stale = stored.stale_packs().expect("reads");
		let [pack] = &stale[..] else {
			panic!("one holds it: {stale:?}");
		};
		assert_eq!((pack.file, pack.only_packs), (file.entity, true));
		assert_eq!(pack.statements.len(), 1);
	}
	let pack = stored.stale_packs().expect("reads").remove(0);
	let contents = [pack.content];
	phone.give_sources(&mut stored, &pack.statements, &contents);
	phone.purge(&mut stored, &pack.statements, &contents);
	assert_eq!(stored.stale_packs().expect("reads"), []);
	hand_over(&stored, (&laptop, &mut received), |_| true);
	assert_eq!(received.stale_packs().expect("reads"), []);
	for (device, stored) in [(&phone, &stored), (&laptop, &received)] {
		assert_eq!(read(device, stored, &versions), all_but(20, &[4]));
		let gone = device.read(stored, versions[4].as_bytes());
		assert!(matches!(gone, Err(StoreError::MissingBlob)));
	}
}
