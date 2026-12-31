//! Packs of a file's versions: that every version comes back from one, what a replica then does
//! without, and that it does without nothing that something still needs.

use std::collections::{BTreeMap, BTreeSet};

use nibkeep_base::{ChangeId, EntityId, Hash, StatementId};
use nibkeep_model::{Operation, Qualifiers, Statement, Value};
use nibkeep_std::{HOLDS, PACK};
use nibkeep_store::{Made, OpenedCheck, Packed, Spare, StoreError, StoredLog};
use nibkeep_testkit::noise;
use nibkeep_versions::Packing;
use proptest::prelude::*;

use crate::blobs::{Device, forged_key, forged_text_key, start};
use crate::versions::{CONTENT, File, page};

/// Whether a device keeps a pack, whatever its length.
pub(crate) const KEEPS: &dyn Fn(Option<u64>) -> bool = &|_| true;
pub(crate) const ON: &dyn Fn() -> bool = &|| false;

impl Device {
	pub(crate) fn pack(&mut self, stored: &mut StoredLog, file: &File) -> Option<Made> {
		let by = (&self.author, &self.keys);
		let packed = stored.pack_versions(by, (file.entity, 0), (start(), ON), &mut self.rng);
		match packed.expect("packs") {
			Packed::Made(made) => Some(made),
			Packed::Not => None,
			Packed::TooLittle => panic!("no length was asked for"),
		}
	}

	pub(crate) fn take_in(&self, stored: &mut StoredLog) -> usize {
		(stored
			.take_in_packs(
				(self.author.verifying_key().id(), &self.keys),
				KEEPS,
				(u64::MAX, ON),
			)
			.expect("reads"))
		.0
		.len()
	}

	/// Lets go of all that packs make spare: how many recipes and blobs went.
	pub(crate) fn spare(&self, stored: &mut StoredLog) -> (usize, usize) {
		let spare = stored.packs(&self.keys).spare().expect("reads");
		let recipes = stored.drop_spare_recipes(&self.keys).expect("drops");
		assert_eq!(recipes, spare.recipes.len());
		let sealed: Vec<Hash> = spare.blobs.into_keys().collect();
		for sealed in &sealed {
			let holds = stored.check_opened_blob((sealed, false), &self.keys, ON);
			assert!(matches!(holds.expect("reads"), OpenedCheck::Holds { .. }));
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

/// The contents of the sealed blobs that are spare.
fn contents_of(spare: &Spare) -> Vec<Hash> {
	spare.blobs.values().copied().collect()
}

/// Sends another device of the space what it lacks: the changes with their recipes, and the
/// blobs' keys and those blobs that `sends` picks by their contents.
pub(crate) fn hand_over(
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
	for (sealed, wrapped) in from.log().wrapped_blob_keys().expect("reads") {
		stored
			.receive_blob_key(sealed, wrapped, &to.keys)
			.expect("takes the key");
	}
	for sealed in from.sealed_blobs().expect("lists") {
		let content = (from.content_of_sealed(&sealed).expect("reads")).expect("is known");
		if sends(&content) {
			let (size, blob) = (from.open_sealed_blob(&sealed).expect("opens")).expect("held");
			stored
				.receive_sealed_blob(&to.keys, sealed, size, blob)
				.expect("keeps it");
		}
	}
}

/// The statements of a file's versions.
fn contents_stated(stored: &StoredLog, file: EntityId) -> Vec<StatementId> {
	use nibkeep_model::storage::Statements as _;
	(stored.log().state().storage())
		.of_field(file, &CONTENT)
		.expect("reads")
}

/// The changes that the replica says it lacks something of.
fn incomplete(stored: &StoredLog) -> usize {
	(stored.log().summaries().expect("reads").iter())
		.filter(|summary| !summary.complete)
		.count()
}

/// The contents of the packs that statements refer to.
pub(crate) fn packs(stored: &StoredLog) -> BTreeSet<Hash> {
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

/// What a mailbox lets go of as it holds a pack is told on a replica that did without it since,
/// and nothing of it once the mailbox holds no pack.
#[test]
fn what_the_packs_in_a_mailbox_replaced_there_is_known_after_it_went_here() {
	let mut phone = Device::new("packs in a mailbox");
	let mut stored = phone.open();
	let mut file = phone.file();
	phone.edit(&mut stored, &mut file, ("the page", 150));
	phone.pack(&mut stored, &file).expect("makes one");
	assert_eq!(stored.packs_read_back().expect("reads"), []);
	phone.take_in(&mut stored);
	let here = stored.packs(&phone.keys).spare().expect("reads");
	phone.spare(&mut stored);
	for stored in phone.now_and_later(stored) {
		let there = |is_there: &dyn Fn(&Hash) -> bool| {
			let packs = stored.packs_in_mailbox(is_there, &phone.keys);
			packs.spare_in(file.entity).expect("reads")
		};
		let spare = there(&|_| true);
		assert_eq!(spare.recipes, here.recipes);
		assert_eq!(spare.blobs, here.blobs);
		let none = there(&|_| false);
		assert!(none.recipes.is_empty() && none.blobs.is_empty(), "{none:?}");

		let [pack] = stored.packs_read_back().expect("reads")[..] else {
			panic!("one was read back");
		};
		assert!(pack.is_held);
		assert_eq!((pack.file, pack.versions), (file.entity, 150));
		assert!((stored.is_of_short_versions(pack.statement, 1 << 20)).expect("reads"));
		assert!(!(stored.is_of_short_versions(pack.statement, 1_000)).expect("reads"));

		// It agrees that all this goes, and neither the pack nor what the newest version is
		// read from.
		let packs = stored.packs_supposing(&|_| false, &phone.keys);
		for change in &here.recipes {
			assert!(packs.lets_recipe_go(*change).expect("reads"));
		}
		for sealed in here.blobs.keys() {
			assert!(packs.lets_blob_go(sealed).expect("reads"));
		}
		for sealed in stored.sealed_blobs().expect("lists") {
			assert!(!packs.lets_blob_go(&sealed).expect("reads"));
		}
		let kept = (stored.log().summaries().expect("reads").iter())
			.filter(|summary| !packs.lets_recipe_go(summary.id).expect("reads"))
			.count();
		let whole = here.blobs.len();
		assert_eq!(
			kept,
			150 - whole - 1 - here.recipes.len(),
			"the newest ones"
		);
	}
}

/// A replica that lacks a pack says nothing against what it replaced only where it may lack it.
#[test]
fn a_replica_judges_what_goes_by_the_packs_that_it_may_lack() {
	let mut phone = Device::new("packs judged");
	let mut stored = phone.open();
	let mut file = phone.file();
	phone.edit(&mut stored, &mut file, ("the page", 150));
	phone.pack(&mut stored, &file).expect("makes one");
	phone.take_in(&mut stored);
	let spare = stored.packs(&phone.keys).spare().expect("reads");
	let pack = packs(&stored);
	let laptop = phone.another("packs judged, laptop");
	let mut there = laptop.open();
	hand_over(&stored, (&laptop, &mut there), |content| {
		!pack.contains(content)
	});
	let agrees = |there: &StoredLog, may_lack: bool| {
		let supposed = move |_: Option<u64>| may_lack;
		let packs = there.packs_supposing(&supposed, &laptop.keys);
		let recipes = spare.recipes.iter().map(|it| packs.lets_recipe_go(*it));
		let blobs = spare.blobs.keys().map(|it| packs.lets_blob_go(it));
		let agreed: BTreeSet<bool> = (recipes.chain(blobs))
			.map(|agreed| agreed.expect("reads"))
			.collect();
		agreed.into_iter().collect::<Vec<bool>>()
	};
	assert_eq!(agrees(&there, false), [false], "the pack should have come");
	assert_eq!(agrees(&there, true), [true]);
	// It came, and is to be read back first.
	hand_over(&stored, (&laptop, &mut there), |content| {
		pack.contains(content)
	});
	laptop.take_in(&mut there);
	assert_eq!(agrees(&there, false), [true]);
}

/// The blobs that the packs in a mailbox or on a backup make spare there, and those of `sealed`
/// that this replica agrees to let go, as if each were there.
fn goes_elsewhere(
	(device, stored): (&Device, &StoredLog),
	sealed: &[Hash],
) -> (BTreeSet<Hash>, BTreeSet<Hash>) {
	let mut spare = BTreeSet::new();
	for packs in [
		stored.packs_in_mailbox(&|_| true, &device.keys),
		stored.packs_elsewhere(&|_| true, &device.keys),
	] {
		spare.extend(packs.spare().expect("reads").blobs.into_keys());
	}
	let packs = stored.packs_supposing(&|_| true, &device.keys);
	let agreed = (sealed.iter().copied())
		.filter(|sealed| packs.lets_blob_go(sealed).expect("reads"))
		.collect();
	(spare, agreed)
}

/// States a file of `device` whose second version, an old one, has the hash of `claimed` and the bytes of
/// something else as long, by its recipe and by a pack of the file: as an infected device that
/// may edit the space can. The statement of that version comes `before` this one, or after it.
pub(crate) fn state_falsely(
	device: &mut Device,
	stored: &mut StoredLog,
	claimed: &[u8],
	(before, than): (bool, StatementId),
) {
	use nibkeep_versions::{Piece, Recipe};
	let mut file = device.file();
	let garbage = noise(&format!("garbage {before}"), claimed.len());
	let mut changes = vec![device.save(stored, &mut file, &garbage).id()];
	let from = Piece::Taken {
		content: 0,
		start: 0,
		length: claimed.len() as u64,
	};
	let recipe = Recipe::new(&[Hash::of(&garbage)], [from]).expect("is one");
	let id = loop {
		let id = device.rng.statement_id();
		if (id < than) == before {
			break id;
		}
	};
	let value = Value::content_of(Hash::of(claimed), claimed.len() as u64);
	let version = Statement::new(id, file.entity, CONTENT, value);
	let (_, first) = file.newest.expect("was saved");
	let with = (
		vec![Operation::replace(version, [first])],
		Some(nibkeep_base::cbor::to_vec(&recipe)),
	);
	let stated =
		stored.commit_with_recipe(&device.author, &device.keys, with, start(), &mut device.rng);
	changes.push(stated.expect("commits").id());
	let newest = noise(&format!("newest {before}"), 100);
	file.newest = Some((Hash::of(claimed), id));
	let kept = device.import(stored, &newest);
	(device.state(stored, &mut file, (kept, newest.len()))).expect("commits");
	let mut packing = Packing::default();
	let of = || std::io::Cursor::new(garbage.clone());
	(packing.add(Hash::of(&garbage), of(), None)).expect("adds");
	packing.add_by_recipe(Hash::of(claimed), &recipe);
	let mut pack = Vec::new();
	let mut reader = packing.finish().reader(vec![of()]).expect("reads");
	std::io::Read::read_to_end(&mut reader, &mut pack).expect("reads");
	let value = Value::content_of(device.import(stored, &pack), pack.len() as u64);
	let holds = nibkeep_files::holding(changes);
	let statement = Statement::new(device.rng.statement_id(), file.entity, PACK, value)
		.with_qualifiers(Qualifiers::new().with(HOLDS, holds));
	let operations = vec![Operation::assert(statement)];
	(stored.commit(
		&device.author,
		&device.keys,
		operations,
		start(),
		&mut device.rng,
	))
	.expect("commits");
}

/// Files of an infected device's say that their recipes and packs give a version of another
/// file, which this replica reads by a recipe. It reads the version all the same, whether or not
/// it read the packs back, and lets nothing go for them.
#[test]
fn a_version_reads_whatever_another_file_says_gives_it() {
	let mut phone = Device::new("packs false");
	let mut stored = phone.open();
	let mut file = phone.file();
	let versions = phone.edit(&mut stored, &mut file, ("the page", 60));
	let ids = contents_stated(&stored, file.entity);
	let mut laptop = phone.another("packs false, infected");
	let mut there = laptop.open();
	hand_over(&stored, (&laptop, &mut there), |_| true);
	let version = versions[2].as_bytes();
	for before in [true, false] {
		state_falsely(&mut laptop, &mut there, version, (before, ids[2]));
	}
	for reads_back in [false, true] {
		hand_over(&there, (&phone, &mut stored), |_| true);
		if reads_back {
			assert_eq!(phone.take_in(&mut stored), 2);
			assert_eq!(stored.packs_giving(&Hash::of(version)).expect("reads"), []);
		}
		for version in &versions {
			phone.read(&stored, version.as_bytes()).expect("opens");
		}
	}
	phone.pack(&mut stored, &file).expect("makes one");
	phone.take_in(&mut stored);
	phone.spare(&mut stored);
	for stored in phone.now_and_later(stored) {
		for version in &versions {
			phone.read(&stored, version.as_bytes()).expect("opens");
		}
	}
}

/// Any device of a space makes a key that says anything of any blob. So a blob goes from
/// nowhere, unread, on the word of one key of several.
#[test]
fn a_blob_whose_keys_disagree_goes_from_nowhere() {
	let mut phone = Device::new("packs and forged keys");
	let mut stored = phone.open();
	let mut file = phone.file();
	let versions = phone.edit(&mut stored, &mut file, ("the page", 60));
	// Another file, whose only version is read from new text of its own beside its first one.
	let mut other = phone.file();
	let first = noise("another file", 90_000);
	phone.save(&mut stored, &mut other, &first);
	let line = noise("its new line", 40_000);
	let mut second = first.clone();
	second.splice(50_000..50_000, line.iter().copied());
	phone.save(&mut stored, &mut other, &second);
	let mut note = phone.file();
	phone.save(&mut stored, &mut note, b"a note");
	phone.pack(&mut stored, &file).expect("makes one");
	phone.take_in(&mut stored);
	let (spare, _) = goes_elsewhere((&phone, &stored), &[]);
	let &gone = spare.first().expect("one goes");
	let sealed_of = |stored: &StoredLog, content: &[u8]| {
		let keys = (stored.log()).ordinary_blob_keys(&Hash::of(content), &phone.keys);
		keys.expect("reads")[0].clone()
	};
	let texts = (stored.log().texts_of(&Hash::of(&second), &phone.keys)).expect("reads");
	let [(text, text_key)] = &texts[..] else {
		panic!("one new text: {texts:?}");
	};
	let (whole, whole_key) = sealed_of(&stored, &first);
	let (noted, _) = sealed_of(&stored, b"a note");
	let needed = [*text, whole, noted];
	let nothing = BTreeSet::new();
	assert_eq!(
		goes_elsewhere((&phone, &stored), &needed),
		(spare.clone(), nothing.clone())
	);

	// They say that the pack gives what these blobs hold.
	let packed = Hash::of(versions[0].as_bytes());
	let mut rng = nibkeep_testkit::TestRng::new("packs and forged keys, forged");
	let mut forged = Vec::new();
	for sealed in needed {
		let key = forged_key(&phone, (sealed, packed), rng.key(), &mut rng);
		forged.push((sealed, key));
	}
	let whole_text = (*text, text_key.content);
	let key = forged_key(&phone, whole_text, text_key.key.clone(), &mut rng);
	forged.push((*text, key));
	let of = |of: &Hash, content| (*of, content, Some(packed));
	let text_of = |sealed: &Hash, key: &nibkeep_log::BlobKey, rng: &mut _| {
		forged_text_key(&phone, of(sealed, key.content), key.key.clone(), rng)
	};
	forged.push((*text, text_of(text, text_key, &mut rng)));
	forged.push((whole, text_of(&whole, &whole_key, &mut rng)));
	for forged_first in [false, true] {
		for (sealed, wrapped) in &forged {
			let laptop = phone.another(&format!("packs and forged keys, laptop {forged_first}"));
			let mut there = laptop.open();
			if forged_first {
				(there.receive_blob_key(*sealed, wrapped.clone(), &laptop.keys)).expect("takes it");
			}
			hand_over(&stored, (&laptop, &mut there), |_| true);
			(there.receive_blob_key(*sealed, wrapped.clone(), &laptop.keys)).expect("takes it");
			laptop.take_in(&mut there);
			assert_eq!(
				goes_elsewhere((&laptop, &there), &needed),
				(spare.clone(), nothing.clone())
			);
			let here = there.packs(&laptop.keys).spare().expect("reads").blobs;
			assert!(!here.contains_key(sealed), "nor from here");
			let removed = there.remove_spare_blobs(&laptop.keys, &needed);
			assert_eq!(removed.expect("removes none"), []);
			for content in [&first[..], &second, b"a note"] {
				laptop.read(&there, content).expect("opens");
			}
		}
	}

	// Nor one that goes otherwise, while a key of it says something else, or a secret one may.
	let secrets = phone.secrets();
	let mut infected = nibkeep_log::Log::new(phone.space, nibkeep_time::Clock::new(3_600_000));
	(infected.add_secret_blob_key(packed, gone, rng.key(), &secrets, &mut rng)).expect("adds it");
	let secret = infected
		.wrapped_blob_keys_of(&gone)
		.expect("reads")
		.remove(0);
	let other = forged_key(&phone, (gone, Hash::of(&first)), rng.key(), &mut rng);
	for (name, wrapped) in [("secret", secret), ("another", other)] {
		let laptop = phone.another(&format!("packs and forged keys, {name}"));
		let mut there = laptop.open();
		hand_over(&stored, (&laptop, &mut there), |_| true);
		laptop.take_in(&mut there);
		assert!((goes_elsewhere((&laptop, &there), &[gone]).1).contains(&gone));
		(there.receive_blob_key(gone, wrapped, &laptop.keys)).expect("takes it");
		let (goes, agreed) = goes_elsewhere((&laptop, &there), &[gone]);
		assert!(!goes.contains(&gone) && agreed.is_empty(), "{name}");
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
	let read = received.take_in_packs(
		(tablet.author.verifying_key().id(), &tablet.keys),
		&short,
		(u64::MAX, ON),
	);
	assert_eq!(read.expect("reads").0.len(), 0);
	assert_eq!(incomplete(&received), 0, "it asks nobody for the recipes");
	assert_eq!(tablet.spare(&mut received), (0, 0));
	// Until it is to keep it.
	assert_eq!(tablet.take_in(&mut received), 0);
	assert_eq!(incomplete(&received), recipes);
}

#[test]
fn a_long_pack_is_fetched_while_it_could_make_a_blob_spare() {
	let mut phone = Device::new("packs long");
	let mut stored = phone.open();
	let mut file = phone.file();
	phone.edit(&mut stored, &mut file, ("the page", 60));
	let laptop = phone.another("packs long, received");
	let mut received = laptop.open();
	hand_over(&stored, (&laptop, &mut received), |_| true);
	let longer = |stored: &StoredLog, most: u64| {
		let packs = stored.packs_if_fetched(&laptop.keys);
		packs.longer_than(most).expect("reads")
	};
	assert_eq!(longer(&received, 0).len(), 0);
	let made = phone.pack(&mut stored, &file).expect("makes one");
	let pack = *packs(&stored).first().expect("it is stated");
	// The laptop holds the old blobs, and only hears of the pack.
	hand_over(&stored, (&laptop, &mut received), |content| {
		*content != pack
	});
	assert_eq!(longer(&received, made.length), [].into());
	assert_eq!(longer(&received, made.length - 1), [(pack, true)].into());
	assert_eq!(laptop.spare(&mut received), (0, 0), "it has none yet");
	hand_over(&stored, (&laptop, &mut received), |_| true);
	let whole = received.take_in_packs(
		(laptop.author.verifying_key().id(), &laptop.keys),
		KEEPS,
		(made.length / 100, ON),
	);
	assert_eq!(whole.expect("reads").0.len(), 0, "it is left for later");
	assert_eq!(longer(&received, 0), [(pack, true)].into());
	assert_eq!(laptop.take_in(&mut received), 1);
	assert_eq!(longer(&received, 0), [(pack, true)].into());
	let (_, gone) = laptop.spare(&mut received);
	assert!(gone > 1, "{gone}");
	// Nothing keeps it now but the versions themselves.
	assert_eq!(longer(&received, 0), [(pack, false)].into());
}

#[test]
fn something_else_does_without_what_its_own_packs_give() {
	let mut phone = Device::new("packs elsewhere");
	let mut stored = phone.open();
	let mut file = phone.file();
	phone.edit(&mut stored, &mut file, ("the page", 60));
	let mut there: BTreeSet<Hash> = stored.sealed_blobs().expect("lists").into_iter().collect();
	phone.pack(&mut stored, &file).expect("makes one");
	phone.take_in(&mut stored);
	let here = stored.packs(&phone.keys).spare().expect("reads");
	assert!(here.blobs.len() > 1);
	let elsewhere = |there: &BTreeSet<Hash>| {
		let is_there = |sealed: &Hash| there.contains(sealed);
		let packs = stored.packs_elsewhere(&is_there, &phone.keys);
		let change = here.recipes.first().expect("one is spare");
		(
			packs.spare().expect("reads").blobs,
			packs.needs_no_recipe(*change).expect("reads"),
		)
	};
	assert_eq!(elsewhere(&there), ([].into(), false), "it has no pack");
	let pack = *packs(&stored).first().expect("it is stated");
	there.extend(
		(stored.held_copies(&pack, false).expect("reads"))
			.into_iter()
			.map(|(sealed, _)| sealed),
	);
	assert_eq!(elsewhere(&there), (here.blobs.clone(), true));
	let one = *here.blobs.first_key_value().expect("one is spare").0;
	there.remove(&one);
	assert_eq!(elsewhere(&there).0.len(), here.blobs.len() - 1);
}

/// A backup that lacks the newest pack reads the versions of another device by recipes that name
/// what an older pack gives, also once this replica let go of those recipes.
#[test]
fn something_else_keeps_what_recipes_gone_here_name() {
	let mut phone = Device::new("packs elsewhere, recipes gone");
	let mut stored = phone.open();
	let mut file = phone.file();
	let versions = phone.edit(&mut stored, &mut file, ("the page", 40));
	// Another device had this version when it went on.
	let mut apart = File {
		entity: file.entity,
		newest: file.newest,
	};
	let mut go_on = |stored: &mut StoredLog, file: &mut File, what: &str| {
		let mut content = versions.last().expect("one").clone();
		for edit in 0..80 {
			let line = format!("Line {} of", edit * 41 % 300);
			content = content.replace(&line, &format!("{line} ({what} {edit})"));
			phone.save(stored, file, content.as_bytes());
		}
		phone.pack(stored, file).expect("makes one");
		phone.take_in(stored);
		packs(stored)
	};
	let first = go_on(&mut stored, &mut file, "here");
	let later = go_on(&mut stored, &mut apart, "there");
	let there: BTreeSet<Hash> = (stored.sealed_blobs().expect("lists").into_iter())
		.filter(|sealed| {
			let content = (stored.content_of_sealed(sealed).expect("reads")).expect("is known");
			!later.contains(&content) || first.contains(&content)
		})
		.collect();
	let spare_there = |stored: &StoredLog| {
		let is_there = |sealed: &Hash| there.contains(sealed);
		let packs = stored.packs_elsewhere(&is_there, &phone.keys);
		packs.spare().expect("reads").blobs
	};
	let before = spare_there(&stored);
	let dropped = stored.drop_spare_recipes(&phone.keys).expect("drops");
	assert!(dropped > 100, "of both packs, but {dropped}");
	for (sealed, content) in spare_there(&stored) {
		assert!(before.contains_key(&sealed), "{content} is needed there");
	}
}

#[test]
fn files_with_many_loose_versions_are_found_until_they_are_packed() {
	let mut phone = Device::new("packs loose");
	let mut stored = phone.open();
	let mut page = phone.file();
	phone.edit(&mut stored, &mut page, ("the page", 80));
	// One that is another content each time.
	let mut video = phone.file();
	for take in 0..8 {
		phone.save(
			&mut stored,
			&mut video,
			&noise(&format!("take {take}"), 30_000),
		);
	}
	let blobs = stored.sealed_blobs().expect("lists").len();
	let mut small = phone.file();
	phone.save(&mut stored, &mut small, b"once");
	phone.save(&mut stored, &mut small, b"twice");
	let with = |stored: &StoredLog, least| {
		let found: BTreeMap<_, _> = (stored.with_versions(least).expect("reads"))
			.into_iter()
			.map(|(file, counts)| (file, (counts.versions, counts.packs)))
			.collect();
		found
	};
	let mut all = [
		(page.entity, (80, 0)),
		(video.entity, (8, 0)),
		(small.entity, (2, 0)),
	];
	assert_eq!(with(&stored, 1), all.into());
	assert_eq!(with(&stored, 2), all[..2].iter().copied().collect());
	assert_eq!(with(&stored, 80), [].into());
	let loose = |stored: &StoredLog, file: &File| {
		let loose = stored.loose_versions(file.entity, &phone.keys);
		loose.expect("reads").expect("is a file")
	};
	let found = [loose(&stored, &page), loose(&stored, &video)];
	assert_eq!(found[0].blobs + found[1].blobs, blobs - 2, "not the newest");
	assert!(found[0].versions > found[0].blobs, "{found:?}");
	assert_eq!((found[1].versions, found[1].blobs), (7, 7));
	for found in &found {
		let times = found.sealed / found.newest;
		assert!((1..=found.blobs as u64).contains(&times), "{found:?}");
		assert!(found.length > found.sealed / 2, "{found:?}");
		assert!(found.is_all && found.last.is_some(), "{found:?}");
	}
	let by = (&phone.author, &phone.keys);
	let mut pack = |stored: &mut StoredLog, file: &File, shrinks_by| {
		let packed =
			stored.pack_versions(by, (file.entity, shrinks_by), (start(), ON), &mut phone.rng);
		packed.expect("packs")
	};
	assert_eq!(pack(&mut stored, &video, 2), Packed::TooLittle);
	assert_eq!(pack(&mut stored, &video, 1), Packed::TooLittle);
	assert_eq!(pack(&mut stored, &small, 1), Packed::Not);
	let Packed::Made(made) = pack(&mut stored, &page, 2) else {
		panic!("is not packed");
	};
	assert!(made.sealed <= made.replaces / 2, "{made:?}");
	let packed = loose(&stored, &page);
	assert_eq!((packed.blobs, packed.sealed), (0, 0));
	assert!(
		packed.versions < 5,
		"recipes over what the newest is read from: {packed:?}"
	);
	all[0].1 = (80, 1);
	assert_eq!(with(&stored, 1), all.into(), "a packed version stays one");
}

#[test]
fn a_purge_takes_the_packs_of_a_version_and_leaves_the_others_without_them() {
	let mut phone = Device::new("packs purged");
	let mut stored = phone.open();
	let mut file = phone.file();
	let (mut versions, mut statements) = (Vec::new(), Vec::new());
	let mut content = page(300);
	for edit in 0..60 {
		content = content.replace(&format!("Line {edit} of"), &format!("Row {edit} of"));
		phone.save(&mut stored, &mut file, content.as_bytes());
		versions.push(Hash::of(content.as_bytes()));
		statements.push(file.newest.expect("it was saved").1);
	}
	let made = phone.pack(&mut stored, &file).expect("makes one");
	phone.take_in(&mut stored);
	phone.spare(&mut stored);
	let covering = |purged: &[StatementId]| stored.packs_covering(purged).expect("reads");
	let newest = *statements.last().expect("there are some");
	assert_eq!(covering(&[newest]), []);
	assert_eq!(covering(&statements).len(), 1);
	let packs = covering(&statements[3..4]);
	let [(_, pack)] = packs[..] else {
		panic!("one covers it: {packs:?}");
	};
	let left = phone.left_without(&stored, &[statements[3], packs[0].0], &[versions[3], pack]);
	let packed: BTreeSet<Hash> = versions[..made.versions].iter().copied().collect();
	assert_eq!(left.len(), made.versions - 1);
	assert!(left.is_subset(&packed) && !left.contains(&versions[3]));
	// A purge of the pack alone leaves every version that it held.
	let left = phone.left_without(&stored, &[packs[0].0], &[pack]);
	assert_eq!(left, packed);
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
			.filter(|pack| stored.holds_ordinary_blob(pack).expect("reads"))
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
	assert_eq!(contents_of(&spare), [Hash::of(&versions[0])]);
	assert_eq!(phone.spare(&mut stored), (0, 1));
	for version in &versions {
		phone.read(&stored, version).expect("opens");
	}
	// Nor does another pack take them again.
	assert_eq!(phone.pack(&mut stored, &file), None);
}

#[test]
fn a_version_whose_recipe_gives_another_length_is_left_out_of_a_pack() {
	let mut phone = Device::new("packs other length");
	let mut stored = phone.open();
	let mut file = phone.file();
	let before = phone.edit(&mut stored, &mut file, ("the page", 5));
	// As an infected device would record it, which wants no pack of the file to be made.
	let first = Hash::of(before[0].as_bytes());
	let from = nibkeep_versions::Piece::Taken {
		content: 0,
		start: 0,
		length: 5_000,
	};
	let recipe = nibkeep_versions::Recipe::new(&[first], [from]).expect("is one");
	let hash = Hash::of(&before[0].as_bytes()[..5_000]);
	let (_, newest) = file.newest.expect("was saved");
	let wrong = Statement::new(
		phone.rng.statement_id(),
		file.entity,
		CONTENT,
		Value::content_of(hash, 5_001),
	);
	file.newest = Some((hash, wrong.id));
	let with = (
		vec![Operation::replace(wrong, [newest])],
		Some(nibkeep_base::cbor::to_vec(&recipe)),
	);
	stored
		.commit_with_recipe(&phone.author, &phone.keys, with, start(), &mut phone.rng)
		.expect("commits");
	let mut after = phone.edit(&mut stored, &mut file, ("another page", 5));
	after.extend(phone.edit(&mut stored, &mut file, ("a third page", 1)));
	let made = phone.pack(&mut stored, &file).expect("makes one");
	assert_eq!(made.versions, 5 + 5);
	assert_eq!(phone.take_in(&mut stored), 1);
	phone.spare(&mut stored);
	for version in before.iter().chain(&after) {
		phone.read(&stored, version.as_bytes()).expect("opens");
	}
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
	// the third. A checkout once held the fourth, of which a thumbnail was made, and neither
	// needs it.
	let hash = |n: usize| Hash::of(&versions[n]);
	let mut other = phone.file();
	phone.save(&mut stored, &mut other, &versions[0]);
	let checkout = phone.rng.entity_id();
	let mut operations = Vec::new();
	for (entity, field, value) in [
		(
			phone.rng.entity_id(),
			nibkeep_model::FieldName::from_static("app.example.cover"),
			Value::content_of(hash(1), 5_000),
		),
		(
			checkout,
			nibkeep_model::fields::TYPE,
			Value::Text(nibkeep_std::CHECKOUT.to_string()),
		),
		(checkout, CONTENT, Value::content_of(hash(3), 5_000)),
		(
			phone.rng.entity_id(),
			nibkeep_std::THUMBNAIL_OF,
			Value::content(hash(3)),
		),
	] {
		let statement = Statement::new(phone.rng.statement_id(), entity, field, value);
		operations.push(Operation::assert(statement));
	}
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
	assert_eq!(contents_of(&spare), [hash(3)]);
	assert_eq!(phone.spare(&mut stored), (0, 1));
	for version in &versions {
		phone.read(&stored, version).expect("opens");
	}
}

#[test]
fn what_becomes_spare_later_is_found() {
	let mut phone = Device::new("packs later");
	let mut stored = phone.open();
	let mut file = phone.file();
	let versions: Vec<Vec<u8>> = (0..5)
		.map(|n| noise(&format!("version {n}"), 5_000))
		.collect();
	for version in &versions {
		phone.save(&mut stored, &mut file, version);
	}
	let mut other = phone.file();
	phone.save(&mut stored, &mut other, &versions[0]);
	phone.pack(&mut stored, &file).expect("makes one");
	phone.take_in(&mut stored);
	assert_eq!(phone.spare(&mut stored), (0, 3));
	// Noted, so that it is not looked at again.
	assert_eq!(phone.spare(&mut stored), (0, 0));
	assert_eq!(phone.spare(&mut stored), (0, 0));
	// An old version is the newest once more, then is not, and is packed again.
	phone.save(&mut stored, &mut file, &versions[2]);
	phone.save(&mut stored, &mut file, &noise("another", 5_000));
	assert_eq!(phone.spare(&mut stored), (0, 0));
	assert_eq!(phone.spare(&mut stored), (0, 0));
	phone.pack(&mut stored, &file).expect("makes one");
	phone.take_in(&mut stored);
	assert_eq!(phone.spare(&mut stored), (0, 2));
	assert_eq!(phone.spare(&mut stored), (0, 0));
	// The other file is purged, which alone held the first version's blob.
	let needed = contents_stated(&stored, other.entity);
	assert_eq!(needed.len(), 1);
	stored
		.purge(&phone.author, &phone.keys, &needed, start(), &mut phone.rng)
		.expect("purges");
	assert_eq!(phone.spare(&mut stored), (0, 1));
	assert_eq!(phone.spare(&mut stored), (0, 0));
	for version in &versions {
		phone.read(&stored, version).expect("opens");
	}
}

/// How much a look at the packs reads of the state, in SQLite's steps, once a version was saved
/// since the last: after `edits` versions, with the blobs that the pack made spare there still
/// or not.
fn read_by_a_look(edits: usize, blobs_wait: bool) -> u64 {
	let mut phone = Device::new(&format!("packs look {edits} {blobs_wait}"));
	let mut stored = phone.open();
	let mut file = phone.file();
	phone.edit(&mut stored, &mut file, ("the page", edits));
	phone.pack(&mut stored, &file).expect("makes one");
	let steps = |stored: &StoredLog| stored.log().state().storage().ordinary().steps();
	let look = |phone: &Device, stored: &mut StoredLog| {
		let before = steps(stored);
		phone.take_in(stored);
		let dropped = stored.drop_spare_recipes(&phone.keys).expect("drops");
		(dropped, steps(stored) - before)
	};
	assert!(look(&phone, &mut stored).0 > 0);
	if !blobs_wait {
		assert!(phone.spare(&mut stored).1 > 0);
	}
	assert_eq!(look(&phone, &mut stored).0, 0);
	assert_eq!(blobs_wait, phone.spare(&mut stored).1 > 0);
	look(&phone, &mut stored);
	phone.edit(&mut stored, &mut file, ("another page", 1));
	let (dropped, read) = look(&phone, &mut stored);
	assert_eq!(dropped, 0);
	read
}

#[test]
fn a_look_at_the_packs_reads_no_old_version_again() {
	for blobs_wait in [false, true] {
		let [few, many] = [70, 210].map(|edits| read_by_a_look(edits, blobs_wait));
		assert_eq!(few, many, "blobs wait: {blobs_wait}");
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
		let made = stored.pack_versions(by, (file.entity, 1), (start(), &stop), &mut phone.rng);
		assert_eq!(made.expect("stops"), Packed::Not, "after {after}");
	}
	assert_eq!(stored.sealed_blobs().expect("lists"), blobs);
	assert_eq!(stored.log().summaries().expect("reads").len(), changes);
	phone.pack(&mut stored, &file).expect("makes one");
	let stop = || true;
	let read = stored.take_in_packs(
		(phone.author.verifying_key().id(), &phone.keys),
		KEEPS,
		(u64::MAX, &stop),
	);
	assert_eq!(read.expect("stops").0.len(), 0);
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
	assert!(
		stored
			.holds_ordinary_blob(&Hash::of(&versions[2]))
			.expect("reads")
	);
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
