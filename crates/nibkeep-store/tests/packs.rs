//! Packs of a file's versions: that every version comes back from one, what a replica then does
//! without, and that it does without nothing that something still needs.

use std::collections::BTreeSet;

use nibkeep_base::{ChangeId, Hash, StatementId};
use nibkeep_model::{Operation, Qualifiers, Statement, Value};
use nibkeep_std::{HOLDS, PACK};
use nibkeep_store::{Made, StoreError, StoredLog};
use nibkeep_testkit::noise;
use nibkeep_versions::Packing;
use proptest::prelude::*;

use crate::blobs::{Device, start};
use crate::versions::{CONTENT, File, page};

/// Whether a device keeps a pack, whatever its length.
const KEEPS: &dyn Fn(Option<u64>) -> bool = &|_| true;
const ON: &dyn Fn() -> bool = &|| false;

impl Device {
	fn pack(&mut self, stored: &mut StoredLog, file: &File) -> Option<Made> {
		let by = (&self.author, &self.keys);
		stored
			.pack_versions(by, file.entity, (start(), ON), &mut self.rng)
			.expect("packs")
	}

	fn take_in(&self, stored: &mut StoredLog) -> usize {
		(stored.take_in_packs(&self.keys, KEEPS, ON).expect("reads")).len()
	}

	/// Lets go of all that packs make spare: how many recipes and blobs went.
	fn spare(&self, stored: &mut StoredLog) -> (usize, usize) {
		let spare = stored.packs(&self.keys).spare().expect("reads");
		let recipes = stored
			.drop_spare_recipes(&self.keys, &spare.recipes)
			.expect("drops");
		assert_eq!(recipes, spare.recipes.len());
		let sealed: Vec<Hash> = (stored.sealed_blobs().expect("lists").into_iter())
			.filter(|sealed| {
				let content = stored.log().content_of_sealed(sealed).expect("is known");
				spare.contents.contains(&content)
			})
			.collect();
		for sealed in &sealed {
			let holds = stored.holds_what_it_says(sealed, ON).expect("reads");
			assert_eq!(holds, Some(true));
		}
		let gone = stored.remove_spare_blobs(&self.keys, &sealed);
		assert_eq!(gone.expect("removes"), sealed);
		(recipes, sealed.len())
	}

	/// Writes a page into a file and edits it `edits` times, a line at a time. Returns the
	/// versions.
	fn edit(
		&mut self,
		stored: &mut StoredLog,
		file: &mut File,
		(name, edits): (&str, usize),
	) -> Vec<String> {
		let mut content = page(300).replace("the page", name);
		let mut versions = Vec::new();
		for edit in 0..edits {
			let line = format!("Line {} of", edit * 37 % 300);
			content = content.replace(&line, &format!("{line} (edited {edit})"));
			self.save(stored, file, content.as_bytes());
			versions.push(content.clone());
		}
		versions
	}
}

/// Sends another device of the space what it lacks: the changes with their recipes, and the
/// blobs' keys and those blobs that `sends` picks by their contents.
fn hand_over(
	from: &StoredLog,
	(to, stored): (&Device, &mut StoredLog),
	sends: impl Fn(&Hash) -> bool,
) {
	let mut changes = from.log().summaries().expect("reads");
	changes.sort_by_key(|summary| (summary.depth, summary.id));
	for summary in changes {
		let parcel = from.log().parcel(summary.id).expect("reads");
		stored
			.receive(&parcel.expect("is there"), &to.keys, start())
			.expect("receives");
	}
	for (sealed, wrapped) in from.log().wrapped_blob_keys() {
		stored
			.receive_blob_key(*sealed, wrapped.clone(), &to.keys)
			.expect("takes the key");
	}
	for sealed in from.sealed_blobs().expect("lists") {
		let content = from.log().content_of_sealed(&sealed).expect("is known");
		if sends(&content) {
			let (size, blob) = (from.open_sealed_blob(&sealed).expect("opens")).expect("held");
			stored
				.receive_sealed_blob(&to.keys, sealed, size, blob)
				.expect("keeps it");
		}
	}
}

/// The changes that the replica says it lacks something of.
fn incomplete(stored: &StoredLog) -> usize {
	(stored.log().summaries().expect("reads").iter())
		.filter(|summary| !summary.complete)
		.count()
}

/// The contents of the packs that statements refer to.
fn packs(stored: &StoredLog) -> BTreeSet<Hash> {
	use nibkeep_model::storage::Statements as _;
	(stored
		.log()
		.state()
		.storage()
		.in_field(&PACK)
		.expect("reads")
		.iter())
	.filter_map(|stated| stated.statement.value.as_content())
	.collect()
}

#[test]
fn old_versions_are_read_from_a_pack_and_what_held_them_goes() {
	let mut phone = Device::new("packs one");
	let mut stored = phone.open();
	let mut file = phone.file();
	let versions = phone.edit(&mut stored, &mut file, ("the page", 150));
	let blobs = stored.sealed_blobs().expect("lists").len();
	assert!(blobs > 3, "{blobs}");
	let made = phone.pack(&mut stored, &file).expect("makes one");
	assert!((100..150).contains(&made.versions), "{made:?}");
	let text: usize = versions.iter().map(String::len).sum();
	assert!(made.length < text as u64 / 20, "{made:?} of {text}");
	assert_eq!(phone.spare(&mut stored), (0, 0), "it was not read back yet");
	assert_eq!(phone.take_in(&mut stored), 1);
	assert_eq!(phone.take_in(&mut stored), 0, "once");
	let (recipes, gone) = phone.spare(&mut stored);
	assert_eq!(
		recipes + gone,
		made.versions,
		"each version was one of them"
	);
	assert_eq!(gone, blobs - 1, "all but what the newest is read from");
	assert_eq!(phone.spare(&mut stored), (0, 0));
	assert_eq!(phone.take_in(&mut stored), 0);
	for stored in phone.now_and_later(stored) {
		for version in &versions {
			phone.read(&stored, version.as_bytes()).expect("opens");
		}
		assert_eq!(stored.sealed_blobs().expect("lists").len(), 2);
		assert_eq!(incomplete(&stored), 0, "it lacks nothing");
		assert_eq!(stored.check_log_file(&|| false), Some(Vec::new()));
	}
}

#[test]
fn later_versions_get_a_pack_of_their_own() {
	let mut phone = Device::new("packs several");
	let mut stored = phone.open();
	let mut file = phone.file();
	let mut versions = BTreeSet::new();
	let mut packed = 0;
	for round in 0..3 {
		let page = format!("page {round}");
		versions.extend(phone.edit(&mut stored, &mut file, (&page, 80)));
		let made = phone.pack(&mut stored, &file).expect("makes one");
		assert!(made.versions >= 60, "{made:?}");
		packed += made.versions;
		assert_eq!(phone.pack(&mut stored, &file), None, "nothing is left");
		phone.take_in(&mut stored);
		phone.spare(&mut stored);
	}
	assert!(packed <= 240);
	assert_eq!(packs(&stored).len(), 3);
	for version in &versions {
		phone.read(&stored, version.as_bytes()).expect("opens");
	}
	assert_eq!(
		stored.sealed_blobs().expect("lists").len(),
		4,
		"three packs, and what the newest is read from"
	);
}

#[test]
fn a_replica_that_comes_later_needs_no_recipes_once_it_has_the_pack() {
	let mut phone = Device::new("packs sent");
	let mut stored = phone.open();
	let mut file = phone.file();
	let versions = phone.edit(&mut stored, &mut file, ("the page", 60));
	let made = phone.pack(&mut stored, &file).expect("makes one");
	phone.take_in(&mut stored);
	let (recipes, _) = phone.spare(&mut stored);
	let packs = packs(&stored);

	// One that takes the pack.
	let laptop = phone.another("packs received");
	let mut received = laptop.open();
	hand_over(&stored, (&laptop, &mut received), |content| {
		!packs.contains(content)
	});
	assert_eq!(incomplete(&received), recipes);
	assert_eq!(laptop.take_in(&mut received), 0);
	assert_eq!(incomplete(&received), recipes, "it is to come");
	hand_over(&stored, (&laptop, &mut received), |_| true);
	for version in &versions {
		laptop.read(&received, version.as_bytes()).expect("opens");
	}
	assert_eq!(laptop.take_in(&mut received), 1);
	assert_eq!(incomplete(&received), 0);
	for version in &versions {
		laptop.read(&received, version.as_bytes()).expect("opens");
	}

	// One that does not keep a pack of this length.
	let tablet = phone.another("packs not received");
	let mut received = tablet.open();
	hand_over(&stored, (&tablet, &mut received), |content| {
		!packs.contains(content)
	});
	let short = |length: Option<u64>| length.is_some_and(|length| length < made.length);
	let read = received.take_in_packs(&tablet.keys, &short, ON);
	assert_eq!(read.expect("reads").len(), 0);
	assert_eq!(incomplete(&received), 0, "it asks nobody for the recipes");
	assert_eq!(tablet.spare(&mut received), (0, 0));
	// Until it is to keep it.
	assert_eq!(tablet.take_in(&mut received), 0);
	assert_eq!(incomplete(&received), recipes);
}

#[test]
fn of_two_packs_of_the_same_versions_one_goes() {
	let mut phone = Device::new("packs two, one");
	let mut stored = phone.open();
	let mut file = phone.file();
	let mut versions = phone.edit(&mut stored, &mut file, ("the page", 60));
	let mut laptop = phone.another("packs two, another");
	let mut received = laptop.open();
	hand_over(&stored, (&laptop, &mut received), |_| true);
	let one = phone.pack(&mut stored, &file).expect("makes one");
	// The other's holds more versions.
	let mut same = File {
		entity: file.entity,
		newest: file.newest,
	};
	versions.extend(laptop.edit(&mut received, &mut same, ("a letter", 30)));
	let more = laptop.pack(&mut received, &file).expect("makes one");
	assert!(more.versions > one.versions);
	hand_over(&stored, (&laptop, &mut received), |_| true);
	hand_over(&received, (&phone, &mut stored), |_| true);
	for (device, stored) in [(&phone, &mut stored), (&laptop, &mut received)] {
		assert_eq!(device.take_in(stored), 1, "of one file");
		assert_eq!(packs(stored).len(), 2);
		device.spare(stored);
		let held: Vec<Hash> = (packs(stored).into_iter())
			.filter(|pack| stored.holds_ordinary_blob(pack))
			.collect();
		assert_eq!(held.len(), 1);
		assert_eq!(device.take_in(stored), 0);
		// It asks for the other no more, while it holds this one.
		let other = packs(stored).into_iter().find(|pack| *pack != held[0]);
		let other = other.expect("another");
		let is_spare = |stored: &StoredLog, pack: &Hash| {
			let packs = stored.packs(&device.keys);
			packs.is_spare(pack).expect("reads")
		};
		assert!(is_spare(stored, &other));
		assert!(!is_spare(stored, &held[0]));
		for version in &versions {
			device.read(stored, version.as_bytes()).expect("opens");
		}
		assert_eq!(incomplete(stored), 0);
		stored.remove_blob(&held[0]).expect("removes it");
		assert!(!is_spare(stored, &other), "now it needs it");
		device.take_in(stored);
		assert!(incomplete(stored) > 0, "and the recipes, while it has none");
	}
}

#[test]
fn a_pack_that_does_not_give_a_version_makes_nothing_of_it_spare() {
	let mut phone = Device::new("packs wrong");
	let mut stored = phone.open();
	let mut file = phone.file();
	let mut changes = Vec::new();
	let versions: Vec<Vec<u8>> = (0..4)
		.map(|n| noise(&format!("version {n}"), 5_000))
		.collect();
	for version in &versions {
		changes.push(phone.save(&mut stored, &mut file, version).id());
	}
	// It says that it holds three, and gives only the first as it is, as a program would whose
	// recipes are wrong.
	let mut packing = Packing::default();
	let of = |content: &[u8]| std::io::Cursor::new(content.to_vec());
	(packing.add(Hash::of(&versions[0]), of(&versions[0]), None)).expect("adds");
	let wrong = nibkeep_versions::Recipe::new(
		&[Hash::of(&versions[0])],
		[nibkeep_versions::Piece::Taken {
			content: 0,
			start: 0,
			length: 5_000,
		}],
	);
	packing.add_by_recipe(Hash::of(&versions[1]), &wrong.expect("is one"));
	let packed = packing.finish();
	let mut content = Vec::new();
	let mut reader = packed.reader(vec![of(&versions[0])]).expect("reads");
	std::io::Read::read_to_end(&mut reader, &mut content).expect("reads");
	let hash = phone.import(&mut stored, &content);
	let holds = nibkeep_files::holding(changes[..3].iter().copied());
	let value = Value::content_of(hash, content.len() as u64);
	let statement = Statement::new(phone.rng.statement_id(), file.entity, PACK, value)
		.with_qualifiers(Qualifiers::new().with(HOLDS, holds));
	stored
		.commit(
			&phone.author,
			&phone.keys,
			vec![Operation::assert(statement)],
			start(),
			&mut phone.rng,
		)
		.expect("commits");
	assert_eq!(phone.take_in(&mut stored), 1);
	let spare = stored.packs(&phone.keys).spare().expect("reads");
	assert_eq!(spare.contents, BTreeSet::from([Hash::of(&versions[0])]));
	assert_eq!(phone.spare(&mut stored), (0, 1));
	for version in &versions {
		phone.read(&stored, version).expect("opens");
	}
	// Nor does another pack take them again.
	assert_eq!(phone.pack(&mut stored, &file), None);
}

#[test]
fn what_something_else_needs_stays() {
	let mut phone = Device::new("packs needed");
	let mut stored = phone.open();
	let mut file = phone.file();
	let versions: Vec<Vec<u8>> = (0..5)
		.map(|n| noise(&format!("version {n}"), 5_000))
		.collect();
	for version in &versions {
		phone.save(&mut stored, &mut file, version);
	}
	// Another file holds the first, an album's cover is the second, and the file goes back to
	// the third.
	let hash = |n: usize| Hash::of(&versions[n]);
	let mut other = phone.file();
	phone.save(&mut stored, &mut other, &versions[0]);
	let cover = Statement::new(
		phone.rng.statement_id(),
		phone.rng.entity_id(),
		nibkeep_model::FieldName::from_static("app.example.cover"),
		Value::content_of(hash(1), 5_000),
	);
	let operations = vec![Operation::assert(cover)];
	stored
		.commit(
			&phone.author,
			&phone.keys,
			operations,
			start(),
			&mut phone.rng,
		)
		.expect("commits");
	let made = phone.pack(&mut stored, &file).expect("makes one");
	assert_eq!(made.versions, 4);
	phone.take_in(&mut stored);
	phone.save(&mut stored, &mut file, &versions[2]);
	let spare = stored.packs(&phone.keys).spare().expect("reads");
	assert_eq!(spare.contents, BTreeSet::from([hash(3)]));
	assert_eq!(phone.spare(&mut stored), (0, 1));
	for version in &versions {
		phone.read(&stored, version).expect("opens");
	}
}

#[test]
fn a_content_that_goes_before_its_change_comes_is_imported_again() {
	let mut phone = Device::new("packs raced");
	let mut stored = phone.open();
	let mut file = phone.file();
	let versions: Vec<Vec<u8>> = (0..4)
		.map(|n| noise(&format!("version {n}"), 5_000))
		.collect();
	for version in &versions {
		phone.save(&mut stored, &mut file, version);
	}
	phone.pack(&mut stored, &file).expect("makes one");
	phone.take_in(&mut stored);
	// The person puts an old version back as another program tidies up.
	let hash = phone.keep(&mut stored, &file, &versions[1]);
	let mut other = phone.open();
	assert_eq!(phone.spare(&mut other), (0, 3));
	let state = |phone: &mut Device, stored: &mut StoredLog, file: &mut File| {
		phone.state(stored, file, (hash, versions[1].len()))
	};
	let refused = state(&mut phone, &mut stored, &mut file);
	assert!(
		matches!(refused, Err(StoreError::MissingBlob)),
		"{refused:?}"
	);
	phone.keep(&mut stored, &file, &versions[1]);
	state(&mut phone, &mut stored, &mut file).expect("commits");
	assert!(stored.holds_apart(&hash, &phone.keys).expect("reads"));
	assert_eq!(phone.spare(&mut stored), (0, 0));
	assert_eq!(phone.spare(&mut other), (0, 0));
}

#[test]
fn a_pack_that_is_stopped_leaves_nothing() {
	let mut phone = Device::new("packs stopped");
	let mut stored = phone.open();
	let mut file = phone.file();
	let versions = phone.edit(&mut stored, &mut file, ("the page", 40));
	let blobs = stored.sealed_blobs().expect("lists");
	let changes = stored.log().summaries().expect("reads").len();
	for after in [0, 1, 5, 30, 100] {
		let asked = std::cell::Cell::new(0);
		let stop = || {
			asked.set(asked.get() + 1);
			asked.get() > after
		};
		let by = (&phone.author, &phone.keys);
		let made = stored.pack_versions(by, file.entity, (start(), &stop), &mut phone.rng);
		assert_eq!(made.expect("stops"), None, "after {after}");
	}
	assert_eq!(stored.sealed_blobs().expect("lists"), blobs);
	assert_eq!(stored.log().summaries().expect("reads").len(), changes);
	phone.pack(&mut stored, &file).expect("makes one");
	let stop = || true;
	let read = stored.take_in_packs(&phone.keys, KEEPS, &stop);
	assert_eq!(read.expect("stops").len(), 0);
	assert_eq!(phone.take_in(&mut stored), 1);
	phone.spare(&mut stored);
	for version in &versions {
		phone.read(&stored, version.as_bytes()).expect("opens");
	}
}

#[test]
fn a_change_whose_id_a_pack_names_with_another_is_told_apart_by_its_statement() {
	// Two versions that one change states, as a move writes them: the pack covers the one that
	// was replaced, and not the other.
	let mut phone = Device::new("packs one change");
	let mut stored = phone.open();
	let file = phone.file();
	let versions: Vec<Vec<u8>> = (0..3)
		.map(|n| noise(&format!("version {n}"), 5_000))
		.collect();
	let mut operations = Vec::new();
	let mut before: Option<StatementId> = None;
	for version in &versions {
		let hash = phone.import(&mut stored, version);
		let id = phone.rng.statement_id();
		let statement = Statement::new(id, file.entity, CONTENT, Value::content_of(hash, 5_000));
		operations.push(match before {
			None => Operation::assert(statement),
			Some(before) => Operation::replace(statement, [before]),
		});
		before = Some(id);
	}
	let moved = stored.commit(
		&phone.author,
		&phone.keys,
		operations,
		start(),
		&mut phone.rng,
	);
	let moved: ChangeId = moved.expect("commits").id();
	assert_eq!(
		phone.pack(&mut stored, &file).map(|made| made.versions),
		Some(2)
	);
	assert_ne!(stored.log().summaries().expect("reads").len(), 0, "{moved}");
	phone.take_in(&mut stored);
	assert_eq!(phone.spare(&mut stored), (0, 2));
	assert!(stored.holds_ordinary_blob(&Hash::of(&versions[2])));
	for version in &versions {
		phone.read(&stored, version).expect("opens");
	}
}

/// What is done to a file next.
#[derive(Clone, Debug)]
enum Step {
	/// Something is put in place of some of it.
	Edit(prop::sample::Index, usize, usize),
	/// It goes back to an old version.
	Back(prop::sample::Index),
	/// Its old versions are packed.
	Pack,
	/// The packs are taken in, and what they make spare goes.
	Tidy,
	/// The space is opened again.
	Open,
}

fn step() -> impl Strategy<Value = Step> {
	prop_oneof![
		8 => (any::<prop::sample::Index>(), 0..2_000_usize, prop_oneof![
			4 => 0..200_usize,
			1 => 0..20_000_usize,
		]).prop_map(|(at, gone, put)| Step::Edit(at, gone, put)),
		2 => any::<prop::sample::Index>().prop_map(Step::Back),
		1 => Just(Step::Pack),
		2 => Just(Step::Tidy),
		1 => Just(Step::Open),
	]
}

proptest! {
	#![proptest_config(ProptestConfig::with_cases(32))]

	/// Whatever is done to a file, and whenever its versions are packed, each reads back, and
	/// the newest never from a pack alone.
	#[test]
	fn every_version_reads_back_whenever_packs_are_made(
		seed in any::<u64>(),
		steps in prop::collection::vec(step(), 1..40),
	) {
		let mut phone = Device::new(&format!("packs random {seed}"));
		let mut stored = phone.open();
		let mut file = phone.file();
		let mut content = page(100).into_bytes();
		phone.save(&mut stored, &mut file, &content);
		let mut versions = vec![content.clone()];
		let last = steps.len() - 1;
		for (round, step) in steps.into_iter().enumerate() {
			let reads_all = round == last || matches!(step, Step::Tidy | Step::Open);
			match step {
				Step::Edit(at, gone, put) => {
					let at = at.index(content.len() + 1);
					let end = (at + gone * usize::from(round % 3 == 0)).min(content.len());
					content.splice(at..end, noise(&format!("{seed} {round}"), put));
					phone.save(&mut stored, &mut file, &content);
					versions.push(content.clone());
				}
				Step::Back(to) => {
					content.clone_from(to.get(&versions));
					phone.save(&mut stored, &mut file, &content);
				}
				Step::Pack => {
					phone.pack(&mut stored, &file);
				}
				Step::Tidy => {
					phone.take_in(&mut stored);
					phone.spare(&mut stored);
				}
				Step::Open => {
					drop(stored);
					stored = phone.open();
				}
			}
			prop_assert!(stored.holds_apart(&Hash::of(&content), &phone.keys).expect("reads"));
			phone.read(&stored, &content).expect("opens");
			for version in versions.iter().filter(|_| reads_all) {
				phone.read(&stored, version).expect("opens");
			}
			prop_assert_eq!(incomplete(&stored), 0);
		}
	}
}
