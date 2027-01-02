//! A mailbox lets go of the recipes and files that a pack of a file's old versions replaced: the
//! person's owner devices order it once the mailbox holds the pack, the others judge the order
//! after their sync, and a purge's order waits until the mailbox holds the pack made for it
//! ([Sync, section 8]). The mailbox is the relay's own store, on a clock that the tests set.
//!
//! [Sync, section 8]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/sync.md#8-mailboxes

use std::collections::BTreeSet;
use std::time::Duration;

use nibkeep_base::{ChangeId, EntityId, Hash, MailboxId, StatementId};
use nibkeep_crypto::Key;
use nibkeep_log::{Change, Draft, Parcel, Payload, SpaceKeys};
use nibkeep_model::{FieldName, Operation, Statement, TypeName, Value};
use nibkeep_net::testing::TestMailbox;
use nibkeep_node::mailbox::{MailboxSession, MailboxState, Order};
use nibkeep_node::{
	DEFAULT_KEPT, DeviceRole, MailboxSyncedWith, NetworkOptions, Syncing, Unlocker, mailbox_state,
};
use nibkeep_relay::mailbox::{MailboxStore, Settings};
use nibkeep_relay::testing::{TestClock, mailboxes};
use nibkeep_std::CONTENT;
use nibkeep_sync::{Holder as _, Holding, Peer};
use nibkeep_testkit::TestRng;
use nibkeep_time::Timestamp;

use crate::common::devices::{Devices, bytes};
use crate::common::{now, own_key, plant_blob_key, replica_keys, this_day};
use crate::mailboxes::{mailbox_link, open, through_mailboxes};
use crate::packs::edit;
use crate::versions::File;

const DAY: u64 = 24 * 60 * 60 * 1000;

/// The wait time of a mailbox.
const WAIT: u64 = 30 * DAY;

/// How many versions the file has: enough for a pack to be due.
const VERSIONS: usize = 100;

/// A NAS that keeps every version, and other devices of the person's, which sync through a
/// mailbox alone once they are paired.
struct Person {
	devices: Devices,
	relay: TestMailbox<MailboxStore>,
	store: MailboxStore,
	clock: TestClock,
	mailbox: MailboxId,
}

impl Person {
	fn new(name: &str, others: &[&str], kept: u64) -> Self {
		let mut devices = Devices::new(name, true);
		let folder = nibkeep_testkit::empty_directory(
			env!("CARGO_TARGET_TMPDIR"),
			&format!("{name}, mailbox"),
		);
		let clock = TestClock::at(now());
		let store = mailboxes(&folder, Settings::default(), &clock).expect("opens");
		let relay = TestMailbox::serve(&[31; 32], store.clone());
		let (mailbox, link) = mailbox_link(&relay, 1);
		let mut rng = TestRng::new(name);
		open(&mut devices.libraries[0], &link, kept, &mut rng);
		for other in others {
			devices.pair(other, None);
		}
		let mut person = Self {
			devices,
			relay,
			store,
			clock,
			mailbox,
		};
		// The NAS makes them all owner devices.
		for device in 0..=others.len() {
			person.sync(device);
		}
		person.sync(0);
		assert_eq!(person.state(0).owners.len(), others.len() + 1);
		person
	}

	/// Syncs a device with the mailbox, in which whatever is due then is carried out before.
	fn sync(&mut self, device: usize) -> MailboxSyncedWith {
		let at = self.devices.tick();
		self.clock.set(at);
		self.store.tick(at).expect("ticks");
		let mut synced = through_mailboxes(&mut self.devices.libraries[device], at);
		assert_eq!(synced.len(), 1);
		let synced = synced.remove(0);
		assert_eq!(synced.upkeep.failed, None);
		synced
	}

	/// Syncs a device, and returns what it ordered to be released: of how many recipes and of
	/// how many blobs.
	fn releases(&mut self, device: usize) -> (usize, usize) {
		released(&self.sync(device))
	}

	/// Pairs another device, which gets the files from the mailbox alone, and keeps every
	/// version that it can get.
	fn newcomer(&mut self) -> usize {
		let phone = self.devices.pair("phone", None);
		self.devices.mark(phone, DeviceRole::Archive, None);
		for _ in 0..2 {
			self.sync(0);
			self.sync(phone);
		}
		phone
	}

	/// The mailbox's state, as it answers a device.
	fn state(&mut self, device: usize) -> MailboxState {
		let library = &mut self.devices.libraries[device];
		let used = library.mailboxes_in_use().expect("reads").remove(0);
		let network = library.network(NetworkOptions::LOCAL).expect("starts");
		mailbox_state(library, &network, &used, &now)
			.expect("reads the state")
			.state
	}

	/// Has an infected device order the mailbox something; the order's number.
	fn order(&mut self, device: usize, order: &Order) -> Option<u64> {
		let library = &mut self.devices.libraries[device];
		let network = library.network(NetworkOptions::LOCAL).expect("starts");
		let mut connection = network
			.connect_mailbox(
				self.relay.endpoint(),
				&self.relay.addresses(),
				Duration::from_secs(10),
			)
			.expect("connects");
		let syncing = Syncing::new(library, &now);
		let mut session =
			MailboxSession::hello(&mut connection, &syncing, self.mailbox).expect("hello");
		let number = session.order(order.clone()).expect("answers");
		session.end().expect("ends");
		drop(syncing);
		connection.close();
		number
	}

	/// The changes whose recipes a device holds, and the sealed blobs of the personal space that
	/// it knows.
	fn known(&mut self, device: usize) -> (Vec<ChangeId>, Vec<Hash>) {
		let personal = self.devices.personal();
		let library = &mut self.devices.libraries[device];
		let (mut changes, mut blobs) = (Vec::new(), Vec::new());
		for holding in Syncing::new(library, &now)
			.holdings(personal)
			.expect("lists")
		{
			match holding {
				Holding::Change { id, .. } => changes.push(id),
				Holding::BlobKey { sealed, .. } => blobs.push(sealed),
				_ => {}
			}
		}
		(changes, blobs)
	}

	/// How many of the blobs that the NAS knows the mailbox holds.
	fn blobs_there(&mut self) -> usize {
		let personal = self.devices.personal();
		let (_, blobs) = self.known(0);
		// One may have several keys.
		(blobs.iter().collect::<BTreeSet<_>>().into_iter())
			.filter(|sealed| {
				let held = self.store.blob(self.mailbox, personal, sealed);
				held.expect("reads").is_some()
			})
			.count()
	}
}

/// How many recipes and how many blobs a sync ordered to be released.
fn released(synced: &MailboxSyncedWith) -> (usize, usize) {
	let mut count = (0, 0);
	for (_, order) in &synced.upkeep.ordered {
		match order {
			Order::ReleaseRecipes { changes, .. } => count.0 += changes.len(),
			Order::Release { blobs, .. } => count.1 += blobs.len(),
			_ => {}
		}
	}
	count
}

fn all() -> Vec<usize> {
	(0..VERSIONS).collect()
}

/// The person's devices, with a file of [`VERSIONS`] that the NAS packed and that the mailbox
/// holds, all as they were before the NAS's next sync.
fn packed(name: &str, others: &[&str], length: usize, kept: u64) -> (Person, File) {
	let mut person = Person::new(name, others, kept);
	let file = format!("{name}.bin");
	let mut file = File::new(&mut person.devices, 0, &file, bytes(1, length));
	edit(&mut person.devices, &mut file, VERSIONS);
	for device in 0..=others.len() {
		person.sync(device);
	}
	assert_eq!(person.devices.tend(0).made.len(), 1);
	(person, file)
}

#[test]
fn a_mailbox_lets_go_of_what_a_pack_replaced_and_a_new_device_reads_every_version() {
	let name = "releases";
	let (mut person, file) = packed(name, &["laptop"], 4_500, DEFAULT_KEPT);
	let laptop = 1;
	let before = person.blobs_there();
	assert!(before > 16, "{before}");
	let used = person.state(0).used;

	// The sync that brings the pack orders what it replaced.
	let (recipes, blobs) = person.releases(0);
	assert!(recipes > 50, "{recipes}");
	assert_eq!(blobs, before - 1, "all but the newest version's");
	assert_eq!(person.releases(0), (0, 0), "once");
	// The laptop, an owner device too, neither objects nor orders the same.
	for _ in 0..2 {
		let synced = person.sync(laptop);
		assert_eq!(released(&synced), (0, 0));
		assert_eq!(synced.upkeep.cancelled, [0; 0]);
		assert_eq!(synced.upkeep.objected, [0; 0]);
	}
	let orders = person.state(0).orders;
	assert!(orders.iter().all(|open| open.objections.is_empty()));
	assert_eq!(orders.len(), 2);

	person.devices.advance(WAIT);
	assert_eq!(person.releases(0), (0, 0));
	assert_eq!(person.state(0).orders, []);
	assert_eq!(person.blobs_there(), 2, "the pack, and the newest version");
	let left = person.state(0).used;
	assert!(left < used, "{left} of {used}");
	let counted = person.store.counted_and_recounted().expect("counts");
	for (counted, recounted) in counted.into_values() {
		assert_eq!(counted, recounted);
	}

	// A device that gets the file from the mailbox alone reads every version.
	let phone = person.newcomer();
	assert_eq!(file.held_on(&person.devices, phone), all());
	assert_eq!(person.releases(phone), (0, 0));
	assert_eq!(person.devices.blobs(phone), 2);
}

/// A device that may only read the space makes keys that call a photo, and what the newest
/// version is read from, versions that the pack gives. Neither the mailbox nor the NAS lets
/// them go.
#[test]
fn a_mailbox_keeps_what_forged_keys_call_a_packed_version() {
	let mut person = Person::new("releases, forged keys", &["laptop"], DEFAULT_KEPT);
	let laptop = 1;
	let photo = bytes(9, 3_000);
	let (_, content) = person.devices.add(0, "photo.jpg", &photo);
	let of_photo = person.devices.sealed(0);
	let mut file = File::new(&mut person.devices, 0, "forged keys.bin", bytes(1, 4_500));
	edit(&mut person.devices, &mut file, VERSIONS);
	for device in [0, laptop] {
		person.sync(device);
	}
	let before = person.blobs_there();
	assert_eq!(person.devices.tend(0).made.len(), 1);
	let needed: Vec<Hash> = person.devices.sealed(0).into_iter().collect();
	let personal = person.devices.personal();
	let claimed = [0, 1].map(|version: usize| Hash::of(&file.versions[version]));
	person.devices.while_closed(0, |folder, unlocker, rng| {
		for &sealed in &needed {
			for claimed in claimed {
				let key = rng.key();
				let forged = (claimed, key);
				plant_blob_key(folder, unlocker, personal, (sealed, None), forged, rng);
			}
		}
	});
	assert!(of_photo.iter().all(|sealed| needed.contains(sealed)));
	person.releases(0);
	person.sync(laptop);
	person.devices.advance(WAIT);
	for device in [0, laptop, 0] {
		person.sync(device);
		person.devices.tend(device);
	}
	assert_eq!(person.blobs_there(), before + 1, "all, with the pack");
	let phone = person.newcomer();
	assert_eq!(file.held_on(&person.devices, phone), all());
	let read = person.devices.libraries[phone].file_content(personal, &content, u64::MAX);
	assert_eq!(read.expect("reads"), Some(photo));
}

#[test]
fn a_pack_longer_than_the_mailbox_keeps_goes_there_if_its_versions_are_short() {
	// Versions of 4,500 bytes, in a mailbox that keeps 5,000: the pack is longer.
	let (mut person, file) = packed("releases, a long pack", &["laptop"], 4_500, 5_000);
	let before = person.blobs_there();
	assert_eq!(person.releases(0).1, before - 1);
	person.devices.advance(WAIT);
	person.sync(0);
	assert_eq!(person.blobs_there(), 2);
	// It is there for good, not for 30 days.
	person.devices.advance(3 * WAIT);
	person.sync(0);
	assert_eq!(person.blobs_there(), 2);
	person.sync(1);
	assert_eq!(file.held_on(&person.devices, 1), all());
}

/// Two devices packed the same versions, one of them more. The mailbox lets go of the smaller
/// pack, and is not given it again by a device that holds it still.
#[test]
fn a_pack_that_another_replaced_goes_too_and_stays_away() {
	let mut person = Person::new("releases, two packs", &["laptop"], DEFAULT_KEPT);
	let laptop = 1;
	person.devices.mark(laptop, DeviceRole::Archive, None);
	let mut file = File::new(&mut person.devices, 0, "two packs.bin", bytes(1, 4_500));
	edit(&mut person.devices, &mut file, VERSIONS);
	person.sync(0);
	person.sync(laptop);
	assert!(person.devices.pack(0).is_some());
	// The laptop, which does not know of the pack yet, records more versions and packs them all.
	let mut file = file.elsewhere(&mut person.devices, laptop);
	edit(&mut person.devices, &mut file, VERSIONS + 10);
	person.devices.pack(laptop).expect("packs");
	assert!(person.releases(0).0 > 50);
	// The sync that brings it the first pack orders that to go, with what else its own replaced.
	let (_, blobs) = person.releases(laptop);
	assert!(blobs > 0, "the first pack");
	for _ in 0..4 {
		for device in [0, laptop] {
			assert_eq!(person.releases(device), (0, 0));
			person.devices.tend(device);
		}
		person.devices.advance(WAIT);
	}
	assert_eq!(person.blobs_there(), 2, "one pack, and the newest version");
	let phone = person.newcomer();
	let every: Vec<usize> = (0..VERSIONS + 10).collect();
	assert_eq!(file.held_on(&person.devices, phone), every);
}

/// The NAS packed the versions before the mailbox held any of their recipes, which another
/// device sends it later.
#[test]
fn what_another_device_sends_after_the_order_goes_too() {
	let name = "releases, sent late";
	let mut person = Person::new(name, &["laptop"], DEFAULT_KEPT);
	let laptop = 1;
	let mut file = File::new(&mut person.devices, 0, "late.bin", bytes(1, 4_500));
	edit(&mut person.devices, &mut file, VERSIONS);
	person.devices.sync(0, laptop);
	assert_eq!(person.devices.tend(0).made.len(), 1);
	assert_eq!(person.releases(0).0, 0, "it held no recipe");
	let before = person.state(0).used;
	person.sync(laptop);
	assert!(person.state(0).used > before, "the laptop sent them");
	assert_eq!(person.releases(0).0, 0, "not yet");
	person.devices.advance(7 * DAY);
	let (recipes, _) = person.releases(0);
	assert!(recipes > 50, "{recipes}");
	assert_eq!(person.releases(0), (0, 0), "once");
	person.devices.advance(WAIT);
	person.sync(0);
	assert_eq!(person.state(0).orders, []);
	let phone = person.newcomer();
	assert_eq!(file.held_on(&person.devices, phone), all());
}

#[test]
fn a_purge_is_ordered_once_the_mailbox_holds_the_pack_made_for_it() {
	let (mut person, file) = packed("releases and a purge", &["laptop"], 4_500, DEFAULT_KEPT);
	let laptop = 1;
	person.sync(0);
	person.sync(laptop);
	file.purge(&mut person.devices, laptop, 3).expect("purges");
	let synced = person.sync(laptop);
	let purges = |synced: &MailboxSyncedWith| {
		let orders = synced.upkeep.ordered.iter();
		orders
			.filter(|(_, order)| matches!(order, Order::Purge { .. }))
			.count()
	};
	// The sync that brings the purge and the pack orders it.
	assert_eq!(purges(&synced), 1);
	let left: Vec<usize> = all().into_iter().filter(|version| *version != 3).collect();
	let phone = person.newcomer();
	assert_eq!(file.held_on(&person.devices, 0), left);
	assert_eq!(file.held_on(&person.devices, phone), left);
	for _ in 0..2 {
		assert_eq!(purges(&person.sync(laptop)), 0);
	}
	person.devices.advance(WAIT);
	for device in [0, laptop, phone] {
		let synced = person.sync(device);
		assert_eq!(synced.upkeep.cancelled, [0; 0]);
	}
	person.devices.advance(WAIT);
	person.sync(0);
	assert_eq!(
		person.blobs_there(),
		2,
		"the new pack, and the newest version"
	);
}

/// The purge of a whole file leaves nothing to pack, so its order waits for none.
#[test]
fn a_purge_of_a_whole_file_is_ordered_at_once() {
	let (mut person, file) = packed("releases and a file", &["laptop"], 4_500, DEFAULT_KEPT);
	person.sync(0);
	let (space, at) = (person.devices.personal(), person.devices.tick());
	let devices = &mut person.devices;
	devices.libraries[0]
		.purge(space, file.entity, &CONTENT, None, at, &mut devices.rng)
		.expect("purges");
	person.sync(0);
	let ordered = person.sync(0).upkeep.ordered;
	assert!((ordered.iter()).any(|(_, order)| matches!(order, Order::Purge { .. })));
	person.devices.advance(WAIT);
	person.sync(0);
	assert_eq!(person.blobs_there(), 0);
}

/// An infected owner device orders what is still needed to be released: the recipes of versions
/// that no pack holds, the pack that gives the others, and the newest version.
#[test]
fn an_owner_device_cancels_the_release_of_what_is_still_needed() {
	let name = "releases, infected";
	let (mut person, mut file) = packed(name, &["laptop", "tablet"], 4_500, DEFAULT_KEPT);
	let (laptop, tablet) = (1, 2);
	person.sync(0);
	// A version after the pack, read from a recipe.
	edit(&mut person.devices, &mut file, VERSIONS + 5);
	for device in [0, laptop, tablet] {
		person.sync(device);
	}
	let log = person.devices.personal();
	let (changes, blobs) = person.known(laptop);
	let open: Vec<Order> = (person.state(tablet).orders.into_iter())
		.map(|open| open.order)
		.collect();
	let mut wrong = Vec::new();
	for sealed in blobs {
		let order = Order::Release {
			log,
			blobs: vec![sealed],
		};
		let is_named = (open.iter())
			.any(|open| matches!(open, Order::Release { blobs, .. } if blobs.contains(&sealed)));
		if !is_named {
			wrong.extend(person.order(tablet, &order));
		}
	}
	assert!(wrong.len() >= 2, "the pack, and what is read whole");
	let named: Vec<ChangeId> = (open.iter())
		.flat_map(|order| match order {
			Order::ReleaseRecipes { changes, .. } => changes.clone(),
			_ => Vec::new(),
		})
		.collect();
	let changes: Vec<ChangeId> = (changes.into_iter())
		.filter(|change| !named.contains(change))
		.collect();
	let order = Order::ReleaseRecipes { log, changes };
	wrong.push(person.order(tablet, &order).expect("it holds one of them"));
	let mut cancelled = person.sync(laptop).upkeep.cancelled;
	cancelled.sort_unstable();
	wrong.sort_unstable();
	assert_eq!(cancelled, wrong);

	person.devices.advance(WAIT);
	person.sync(0);
	let phone = person.newcomer();
	let every: Vec<usize> = (0..file.versions.len()).collect();
	assert_eq!(file.held_on(&person.devices, phone), every);
}

/// A version made offline from what a pack replaced since: the mailbox is about to destroy what
/// it is read from, so the device that made it cancels the order as it comes back, and the rest
/// is ordered anew.
#[test]
fn a_version_made_offline_from_what_goes_stops_the_release() {
	let name = "releases, made offline";
	let mut person = Person::new(name, &["laptop"], DEFAULT_KEPT);
	let laptop = 1;
	let mut file = File::new(
		&mut person.devices,
		0,
		&format!("{name}.bin"),
		bytes(1, 4_500),
	);
	// Until the newest one is sealed whole, so that the next is read from it.
	edit(&mut person.devices, &mut file, 50);
	while file.blobs(&person.devices, 0).last() == Some(&0) {
		let versions = file.versions.len() + 1;
		edit(&mut person.devices, &mut file, versions);
	}
	person.sync(0);
	person.sync(laptop);
	let mut offline = file.elsewhere(&mut person.devices, laptop);
	offline.insert(&mut person.devices, b"a line made offline\n");
	assert_eq!(offline.blobs(&person.devices, laptop).last(), Some(&0));
	edit(&mut person.devices, &mut file, VERSIONS + 20);
	person.sync(0);
	assert_eq!(person.devices.tend(0).made.len(), 1);
	let (recipes, blobs) = person.releases(0);
	assert!(recipes > 50 && blobs > 10, "{recipes}, {blobs}");
	let ordered = person.state(0).orders.len();
	assert_eq!(ordered, 2);

	person.devices.advance(3 * DAY);
	let synced = person.sync(laptop);
	assert!(!synced.upkeep.cancelled.is_empty(), "{synced:?}");
	person.devices.advance(DAY);
	person.sync(0);
	person.sync(laptop);
	for _ in 0..2 {
		person.devices.advance(WAIT);
		for device in [0, laptop] {
			assert_eq!(person.sync(device).upkeep.cancelled, [0; 0]);
		}
	}
	assert_eq!(person.state(0).orders, []);
	let left = person.blobs_there();
	assert!(left < 10, "{left}");
	let phone = person.newcomer();
	let every: Vec<usize> = (0..file.versions.len()).collect();
	assert_eq!(file.held_on(&person.devices, phone), every);
	let made = Hash::of(offline.versions.last().expect("has one"));
	assert!(person.devices.holds(phone, &made));
}

/// A change with a recipe under a space key that nobody has, or a purge of the tablet's own
/// change that builds on one: what an infected tablet writes.
struct Unreadable {
	change: Parcel,
	purge: Parcel,
}

impl Unreadable {
	/// Has the infected tablet write them in the personal space about `entity`, whose value the
	/// change `purged` states.
	fn new(person: &mut Person, tablet: usize, entity: EntityId, purged: ChangeId) -> Self {
		let space = person.devices.personal();
		let folder = &person.devices.folders[tablet];
		let (replica, keys) = replica_keys(folder, &Unlocker::Passphrase("battery staple"), space);
		let on = person.known(tablet).0;
		let at = person.devices.tick();
		let rng = &mut person.devices.rng;
		let nobodys = SpaceKeys::new(4242, Key::generate(rng));
		let value = Value::content_of(Hash::of(b"x"), 1);
		let statement = Statement::new(StatementId::random(rng), entity, CONTENT, value);
		let payload = Payload {
			operations: vec![Operation::assert(statement)],
			..Payload::default()
		};
		let mut draft = Draft::new(on, Timestamp::new(at, 0), payload);
		draft.recipe = Some(vec![0x80]);
		let change = Change::create(space, &nobodys, &replica.signing, &draft, rng);
		let at = Timestamp::new(at + 1, 0);
		let mut draft = Draft::new([change.id()], at, Payload::default());
		draft.purges.changes.insert(purged);
		let purge = Change::create(space, &keys, &replica.signing, &draft, rng);
		Self { change, purge }
	}
}

/// Hands changes to a device as the replica `from` does.
fn hand(person: &mut Person, (from, to): (usize, usize), changes: &[&Parcel]) {
	let space = person.devices.personal();
	let from = Peer::Replica(own_key(&person.devices.libraries[from]).short());
	let at = person.devices.tick();
	let now = || at;
	let mut syncing = Syncing::new(&mut person.devices.libraries[to], &now);
	for change in changes {
		let took = syncing.receive_change(space, &from, (*change).clone());
		assert!(took.expect("takes it"), "it is new");
	}
	syncing.finish_space(space, false).expect("finishes");
}

/// An order that names a change that nobody can read is judged all the same, and keeps no other
/// order from being judged: that of what versions still need is cancelled.
#[test]
fn an_order_about_a_change_that_nobody_can_read_keeps_no_other_from_being_judged() {
	let name = "releases, unreadable";
	let (mut person, mut file) = packed(name, &["laptop", "tablet"], 4_500, DEFAULT_KEPT);
	let (laptop, tablet) = (1, 2);
	person.sync(0);
	edit(&mut person.devices, &mut file, VERSIONS + 5);
	for device in [0, laptop, tablet] {
		person.sync(device);
	}
	let log = person.devices.personal();
	let named: BTreeSet<ChangeId> = (person.state(tablet).orders.into_iter())
		.flat_map(|open| match open.order {
			Order::ReleaseRecipes { changes, .. } => changes,
			_ => Vec::new(),
		})
		.collect();
	let (mut needed, _) = person.known(laptop);
	needed.retain(|change| !named.contains(change));
	let made = Unreadable::new(&mut person, tablet, file.entity, needed[0]);
	for to in [tablet, laptop] {
		hand(&mut person, (tablet, to), &[&made.change]);
	}
	person.sync(tablet);
	let unreadable = vec![made.change.id()];
	for changes in [unreadable, needed] {
		let order = Order::ReleaseRecipes { log, changes };
		assert!(person.order(tablet, &order).is_some());
	}
	assert_eq!(person.sync(laptop).upkeep.cancelled.len(), 2);
	person.sync(0);
	person.devices.advance(WAIT);
	person.sync(0);
	let phone = person.newcomer();
	let every: Vec<usize> = (0..file.versions.len()).collect();
	assert_eq!(file.held_on(&person.devices, phone), every);
}

/// A purge that builds on a change that nobody can read stops no sync with a mailbox, nor the
/// orders that follow from a purge.
#[test]
fn a_purge_on_a_change_that_nobody_can_read_stops_no_sync_with_a_mailbox() {
	let mut person = Person::new(
		"releases, unreadable purge",
		&["laptop", "tablet"],
		DEFAULT_KEPT,
	);
	let (laptop, tablet) = (1, 2);
	let space = person.devices.personal();
	let title = FieldName::from_static("local.title");
	let note = |person: &mut Person, device: usize| {
		let at = person.devices.tick();
		let values = vec![(title.clone(), Value::Text("a note".to_owned()))];
		let types = [TypeName::from_static("local.note")];
		let (libraries, rng) = (&mut person.devices.libraries, &mut person.devices.rng);
		let made = libraries[device].create_entity(space, &types, values, at, rng);
		made.expect("creates")
	};
	let before: BTreeSet<ChangeId> = person.known(tablet).0.into_iter().collect();
	let gone = note(&mut person, tablet);
	let (known, _) = person.known(tablet);
	let purged = (known.iter()).find(|change| !before.contains(change));
	let made = Unreadable::new(&mut person, tablet, gone, *purged.expect("made the note"));
	for device in [tablet, 0, laptop] {
		person.sync(device);
	}
	for to in [tablet, laptop, 0] {
		hand(&mut person, (tablet, to), &[&made.change, &made.purge]);
	}
	for _ in 0..3 {
		let new = note(&mut person, 0);
		person.sync(0);
		person.sync(laptop);
		let library = &person.devices.libraries[laptop];
		let came = library.entity(space, new, this_day()).expect("reads");
		assert!(came.is_some(), "the laptop has what the NAS wrote");
		person.devices.advance(DAY);
	}
}
