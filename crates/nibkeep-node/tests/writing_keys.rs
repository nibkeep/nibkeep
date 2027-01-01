//! Which key a device writes with ([identity, "Writing"](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/identity.md#4-revoking-replicas)):
//! nothing that it seals knowing that a device was revoked is under a key that this device
//! holds, whichever of its programs learned of it, and however the sync ended that told of it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use nibkeep_base::{EntityId, Hash};
use nibkeep_crypto::ShortKey;
use nibkeep_governance::{NAME, PERSON};
use nibkeep_log::{Change, ChangeId, Log, Parcel};
use nibkeep_model::{Name, Value};
use nibkeep_node::{Library, Syncing, Unlocker};
use nibkeep_sync::{Holder as _, Holding, Peer};
use nibkeep_testkit::{SetAtEnd, TestRng};
use nibkeep_time::Clock;

use crate::common::{self, changes_of, keys_since, own_key, own_record, pair_device, sync_rounds};

/// How often one program writes beside another that revokes a device.
const RACES: u64 = 12;

/// The record of the device `phone`, as `library` lists it.
fn record_of(library: &Library, phone: &Library) -> EntityId {
	let lost = own_key(phone).id();
	(library.replicas().expect("lists").into_iter())
		.find(|replica| (replica.signing.as_ref()).is_some_and(|key| key.id() == lost))
		.expect("lists it")
		.id
}

fn revoke(library: &mut Library, phone: &Library, at: u64, rng: &mut TestRng) {
	let lost = record_of(library, phone);
	library.revoke(&[lost], at, rng).expect("revokes");
}

/// The number of the space key that wraps the key of each blob that a library holds.
fn blob_keys_of(library: &mut Library, at: u64) -> BTreeMap<Hash, u64> {
	let personal = library.personal_space();
	let now = move || at;
	let holdings = Syncing::new(library, &now).holdings(personal);
	(holdings.expect("reads").into_iter())
		.filter_map(|holding| match holding {
			Holding::BlobKey { sealed, key } => Some((sealed, key.epoch())),
			_ => None,
		})
		.collect()
}

/// The changes of the personal space that a library holds, parents first, as a sync gives them
/// to `taker`.
fn parcels_of(library: &mut Library, taker: ShortKey, at: u64) -> Vec<Parcel> {
	let personal = library.personal_space();
	let now = move || at;
	let syncing = Syncing::new(library, &now);
	let mut ids: Vec<_> = (syncing.holdings(personal).expect("reads").into_iter())
		.filter_map(|holding| match holding {
			Holding::Change { id, depth, .. } => Some((depth, id)),
			_ => None,
		})
		.collect();
	ids.sort();
	let parcel = |(_, id)| syncing.parcel(personal, &Peer::Replica(taker), id);
	(ids.into_iter())
		.map(|id| parcel(id).expect("reads").expect("holds it"))
		.collect()
}

/// Hands `to` the changes of `from`, as a sync does, runs `during`, and breaks off.
fn sync_that_breaks_off(from: &mut Library, to: &mut Library, at: u64, during: impl FnOnce()) {
	let personal = from.personal_space();
	let (sender, taker) = (own_key(from).short(), own_key(to).short());
	let now = move || at;
	let parcels = parcels_of(from, taker, at);
	let mut syncing = Syncing::new(to, &now);
	for parcel in parcels {
		syncing
			.receive_change(personal, &Peer::Replica(sender), parcel)
			.expect("takes");
	}
	during();
}

/// What a library wrote since it held `before`, knowing of a governing change that came since,
/// is under a new key.
fn wrote_with_a_new_key(library: &mut Library, before: &BTreeMap<ChangeId, Change>, at: u64) {
	let (personal, own) = (library.personal_space(), own_key(library).id());
	let holds = changes_of(library, personal, at);
	let keys = keys_since(before, &holds, own);
	assert!(!keys.is_empty(), "it wrote something");
	assert!(
		!keys.contains(&0),
		"the phone holds the first key: {keys:?}"
	);
}

/// Two devices in step, the phone that is to be lost, and the time.
struct Devices {
	laptop: Library,
	desk: Library,
	phone: Library,
	directory: std::path::PathBuf,
	at: u64,
	rng: TestRng,
}

fn devices(name: &str) -> Devices {
	let mut rng = TestRng::new(name);
	let (directory, mut laptop) = common::library(name, &mut rng);
	let mut phone = pair_device(&mut laptop, name, "phone", &mut rng);
	let mut desk = pair_device(&mut laptop, name, "desk", &mut rng);
	let at = sync_rounds(&mut laptop, &mut desk, common::now(), 2);
	let at = sync_rounds(&mut laptop, &mut phone, at, 2);
	Devices {
		laptop,
		desk,
		phone,
		directory,
		at,
		rng,
	}
}

fn open(directory: &Path) -> Library {
	Library::open(directory, &Unlocker::Passphrase("correct horse")).expect("opens")
}

fn create_person(library: &mut Library, name: &str, at: u64, rng: &mut TestRng) {
	let personal = library.personal_space();
	let name = vec![(NAME, Value::Name(Name::new(name)))];
	(library.create_entity(personal, &[PERSON], name, at, rng)).expect("adds");
}

#[test]
fn what_one_program_seals_after_another_revoked_a_device_is_closed_to_that_device() {
	let mut rng = TestRng::new("sealed beside");
	let (directory, mut one) = common::library("sealed beside", &mut rng);
	let mut phone = pair_device(&mut one, "sealed beside", "phone", &mut rng);
	let at = sync_rounds(&mut one, &mut phone, common::now(), 1);
	let personal = one.personal_space();
	let folder =
		nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), "sealed beside files");
	let (note, out) = (folder.join("note.bin"), folder.join("out"));
	std::fs::write(&note, nibkeep_testkit::noise("note", 50_000)).expect("writes");
	let added = one.add_file(personal, &note, at, &mut rng).expect("adds");
	let checked = one.checkout(personal, added.file, &out, at, &mut rng);
	let checked = checked.expect("checks out");
	let known: BTreeSet<Hash> = blob_keys_of(&mut one, at).into_keys().collect();
	let mut other = open(&directory);
	revoke(&mut other, &phone, at, &mut rng);

	// A blob, an edit of a file, and a file, each the first that this program seals since.
	one.import_blob(personal, &b"after it"[..], at, &mut rng)
		.expect("seals");
	std::fs::write(&checked.path, nibkeep_testkit::noise("edited", 60_000)).expect("edits");
	one.record_edits(personal, checked.checkout, false, at, &mut rng)
		.expect("records");
	std::fs::write(&note, nibkeep_testkit::noise("another", 40_000)).expect("writes");
	one.add_file(personal, &note, at, &mut rng).expect("adds");
	let mut keys = blob_keys_of(&mut one, at);
	keys.retain(|sealed, _| !known.contains(sealed));
	assert!(keys.len() >= 3, "{keys:?}");
	assert!(keys.values().all(|&key| key != 0), "{keys:?}");
}

#[test]
fn a_device_writes_with_a_new_key_after_a_sync_that_broke_off() {
	let mut devices = devices("broke off");
	let (at, rng) = (devices.at, &mut devices.rng);
	let personal = devices.desk.personal_space();
	let before = changes_of(&mut devices.desk, personal, at);
	revoke(&mut devices.laptop, &devices.phone, at, rng);
	sync_that_breaks_off(&mut devices.laptop, &mut devices.desk, at, || ());
	create_person(&mut devices.desk, "Grace Hopper", at, rng);
	wrote_with_a_new_key(&mut devices.desk, &before, at);

	// It took the laptop's key, rather than make one of its own.
	let of = |library: &mut Library| {
		let own = own_key(library).id();
		let holds = changes_of(library, personal, at);
		(holds.values())
			.filter(|change| change.author() == own)
			.filter(|change| change.kind() == nibkeep_log::Kind::Governing)
			.count()
	};
	let governed = of(&mut devices.desk);
	create_person(&mut devices.desk, "Ada Lovelace", at, rng);
	assert_eq!(of(&mut devices.desk), governed);
}

#[test]
fn a_program_writes_with_a_new_key_beside_a_sync_that_goes_on_and_when_opened_later() {
	let mut devices = devices("goes on");
	let (at, rng) = (devices.at, &mut devices.rng);
	let personal = devices.laptop.personal_space();
	let mut beside = open(&devices.directory);
	let before = changes_of(&mut devices.laptop, personal, at);
	revoke(&mut devices.desk, &devices.phone, at, rng);
	sync_that_breaks_off(&mut devices.desk, &mut devices.laptop, at, || {
		create_person(&mut beside, "Grace Hopper", at, rng);
		wrote_with_a_new_key(&mut beside, &before, at);
	});
	drop((devices.laptop, beside));
	let mut again = open(&devices.directory);
	create_person(&mut again, "Ada Lovelace", at, rng);
	wrote_with_a_new_key(&mut again, &before, at);
}

/// The numbers of the space keys that a library's log gives to the device `phone`.
fn given_to(library: &mut Library, directory: &Path, phone: EntityId, at: u64) -> BTreeSet<u64> {
	let personal = library.personal_space();
	let unlocker = Unlocker::Passphrase("correct horse");
	let (_, keys) = common::replica_keys(directory, &unlocker, personal);
	let mut log = Log::new(personal, Clock::new(600_000));
	log.expect_governed();
	for parcel in parcels_of(library, own_key(library).short(), at) {
		log.receive(parcel, &keys, at).expect("takes");
	}
	let roster = log.roster(&keys).expect("reads");
	(roster.given_to(phone).iter())
		.filter(|gift| gift.counts)
		.map(|gift| gift.sealed.epoch)
		.collect()
}

/// A program that has not read what another wrote since revokes a device, after the other
/// revoked the phone.
#[test]
fn a_new_key_is_given_to_none_that_another_program_revoked_before() {
	let Devices {
		laptop: mut one,
		desk,
		phone,
		directory,
		at,
		mut rng,
	} = devices("revoked by two programs");
	let personal = one.personal_space();
	let mut other = open(&directory);
	let (lost, desk) = (record_of(&one, &phone), record_of(&one, &desk));
	let before = changes_of(&mut one, personal, at);
	other.revoke(&[lost], at, &mut rng).expect("revokes");
	one.revoke(&[desk], at, &mut rng).expect("revokes");
	create_person(&mut one, "Grace Hopper", at, &mut rng);
	let own = own_key(&one).id();
	let holds = changes_of(&mut one, personal, at);
	let used = keys_since(&before, &holds, own);
	assert_eq!(used.len(), 1);
	for ended in [lost, desk] {
		let given = given_to(&mut one, &directory, ended, at);
		assert!(!given.contains(&used[0]), "{ended} was given {given:?}");
	}
	let own = own_record(&one);
	let given = given_to(&mut one, &directory, own, at);
	assert!(given.contains(&used[0]), "{given:?}");
}

/// One writes without a pause, for a second, while the other revokes the phone, so that some
/// change is made just as the revocation is saved.
#[test]
fn no_change_made_as_another_program_revokes_a_device_is_open_to_that_device() {
	for race in 0..RACES {
		let name = format!("races {race}");
		let mut rng = TestRng::new(&name);
		let (directory, mut one) = common::library(&name, &mut rng);
		let mut phone = pair_device(&mut one, &name, "phone", &mut rng);
		let at = sync_rounds(&mut one, &mut phone, common::now(), 1);
		let mut other = open(&directory);
		let personal = one.personal_space();
		create_person(&mut one, "Before", at, &mut rng);
		other.catch_up().expect("catches up");
		let before = changes_of(&mut one, personal, at);
		let lost = [record_of(&other, &phone)];
		let done = AtomicBool::new(false);
		std::thread::scope(|scope| {
			scope.spawn(|| {
				let _done = SetAtEnd(&done);
				let mut rng = TestRng::new(&format!("races, revoking {race}"));
				std::thread::sleep(Duration::from_millis(3 + race % 7));
				other.revoke(&lost, at, &mut rng).expect("revokes");
			});
			let started = Instant::now();
			while !done.load(Ordering::SeqCst) {
				let began = Instant::now();
				create_person(&mut one, "Writes on", at, &mut rng);
				// SQLite only looks now and then whether a lock is free, and gives up after five
				// seconds, which a slow computer reaches: the other gets its turn.
				if started.elapsed() > Duration::from_secs(1) {
					std::thread::sleep(began.elapsed().max(Duration::from_millis(20)));
				}
			}
		});
		create_person(&mut one, "Writes later", at, &mut rng);
		wrote_with_a_new_key(&mut one, &before, at);
	}
}
