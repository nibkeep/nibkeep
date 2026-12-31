//! Changes that a device cannot read. One that governs and comes without its payload keeps
//! nobody from being revoked or removed: a listing, a revocation and a change of roles build on
//! no such change, nor on what builds on one (`docs/spec/log.md`, section 8), and still count.
//! And one that comes before its space key stops no sync.

use std::collections::BTreeSet;
use std::path::Path;

use nibkeep_base::{EntityId, Hash, SpaceId, StatementId};
use nibkeep_crypto::{DecryptionKey, SigningKey, VerifyingKey};
use nibkeep_governance::{Listing, SpaceReplica, device_record, list_replica, replica_record};
use nibkeep_log::{Change, ChangeId, Draft, Kind, Parcel, Payload};
use nibkeep_model::{FieldName, Operation, Statement, TypeName, Value, fields};
use nibkeep_node::{Library, MemberRole, Syncing, Unlocker};
use nibkeep_sync::{Holder as _, Holding, Peer};
use nibkeep_testkit::{TestRng, noise};
use nibkeep_time::Timestamp;

use crate::common::devices::Devices;
use crate::common::in_process::settle;
use crate::common::infected::{MadeUp, sync_infected};
use crate::common::{
	invite_member, listed_there, now, own_key, own_record, pair_device, replica_keys,
	sync_in_memory, user_library,
};

const UNLOCKER: Unlocker<'static> = Unlocker::Passphrase("battery staple");

const LAPTOP: usize = 0;
const PHONE: usize = 1;
const BEN: usize = 2;
const CLEO: usize = 3;
const TABLET: usize = 4;

/// Ada's space, with her laptop and her phone, Ben as an editor and Cleo as a viewer.
struct People {
	devices: Vec<Library>,
	trip: SpaceId,
	ada: EntityId,
	ben: EntityId,
	cleo: EntityId,
	at: u64,
}

impl People {
	fn new(name: &str, rng: &mut TestRng) -> Self {
		let mut laptop = user_library("Ada", "laptop", rng);
		let mut ben = user_library("Ben", "tablet", rng);
		let mut cleo = user_library("Cleo", "netbook", rng);
		let phone = pair_device(&mut laptop, &format!("unread {name}"), "phone", rng);
		let mut at = now() + 60_000;
		let trip = laptop.create_space("Trip", at, rng).expect("makes it");
		at += 1_000;
		let ben_record = invite_member(&mut laptop, (trip, MemberRole::Editor), &mut ben, at);
		at += 1_000;
		let cleo_record = invite_member(&mut laptop, (trip, MemberRole::Viewer), &mut cleo, at);
		let ada = (laptop.members(trip).expect("lists").iter())
			.find(|member| member.this_user)
			.expect("a member")
			.record;
		let mut people = Self {
			devices: vec![laptop, phone, ben, cleo],
			trip,
			ada,
			ben: ben_record,
			cleo: cleo_record,
			at,
		};
		for _ in 0..3 {
			for with in [PHONE, BEN, CLEO] {
				people.sync(LAPTOP, with);
			}
		}
		people
	}

	fn tick(&mut self) -> u64 {
		self.at += 1_000;
		self.at
	}

	fn try_sync(&mut self, a: usize, b: usize) -> (bool, bool) {
		let at = self.tick();
		let [one, two] = self.devices.get_disjoint_mut([a, b]).expect("two devices");
		let (one, two) = sync_in_memory(one, two, at, (a, b));
		(one.is_ok(), two.is_ok())
	}

	fn sync(&mut self, a: usize, b: usize) {
		assert_eq!(self.try_sync(a, b), (true, true), "{a} and {b} sync");
	}

	/// A sync in which the infected device sends what it made up too.
	fn sync_with_infected(&mut self, infected: usize, honest: usize, changes: &[&Parcel]) {
		let at = self.tick();
		let trip = self.trip;
		let made = MadeUp {
			changes: changes
				.iter()
				.map(|change| (trip, *change, 1_000))
				.collect(),
			..MadeUp::default()
		};
		let [bad, good] = (self.devices)
			.get_disjoint_mut([infected, honest])
			.expect("two devices");
		let (_, _, gave) = sync_infected((bad, &made), good, true, at);
		let (synced, known) = gave.expect("syncs");
		settle(good, &synced, &known, (at, honest)).expect("settles");
	}

	/// A governing change that a device signs with its library's keys, on `on`, or else on
	/// all that it holds.
	fn governing(
		&mut self,
		by: usize,
		on: Option<ChangeId>,
		operations: Vec<Operation>,
		rng: &mut TestRng,
	) -> Parcel {
		let at = self.tick();
		let on = on.map_or_else(
			|| heads(&mut self.devices[by], self.trip, at),
			|on| BTreeSet::from([on]),
		);
		let (replica, _) = replica_keys(folder(&self.devices[by]), &UNLOCKER, self.trip);
		self.signed(&replica.signing, on, operations, rng)
	}

	/// A governing change that a key signs, on these parents.
	fn signed(
		&mut self,
		key: &SigningKey,
		on: BTreeSet<ChangeId>,
		operations: Vec<Operation>,
		rng: &mut TestRng,
	) -> Parcel {
		let at = self.tick();
		let (_, keys) = replica_keys(folder(&self.devices[PHONE]), &UNLOCKER, self.trip);
		let payload = Payload {
			operations,
			..Payload::default()
		};
		let mut draft = Draft::new(on, Timestamp::new(at, 0), payload);
		draft.kind = Kind::Governing;
		Change::create(self.trip, &keys, key, &draft, rng)
	}

	fn role(&self, device: usize, whose: EntityId) -> Option<MemberRole> {
		(self.devices[device]
			.members(self.trip)
			.expect("lists")
			.iter())
		.find(|member| member.record == whose)
		.map(|member| member.role)
	}

	/// Whether a key is listed in the space on a device, and revoked there.
	fn revoked(&self, device: usize, key: &VerifyingKey) -> Option<bool> {
		listed_there(&self.devices[device], self.trip, key)
	}

	/// Revokes the replica of `device` on Ada's laptop, as she does with `nib device revoke`.
	fn revoke(&mut self, by: usize, device: usize, rng: &mut TestRng) {
		let key = own_key(&self.devices[device]);
		let at = self.tick();
		let library = &mut self.devices[by];
		let replica = (library.replicas().expect("lists").into_iter())
			.find(|replica| replica.signing.as_ref() == Some(&key))
			.expect("Ada's")
			.id;
		library.revoke(&[replica], at, rng).expect("revokes");
	}

	/// The changes of the space that a device wrote, as it holds them, in their order.
	fn written_by(&mut self, device: usize) -> Vec<Parcel> {
		let at = self.at;
		let own = own_key(&self.devices[device]).id();
		let mut written = parcels(&mut self.devices[device], self.trip, at);
		written.retain(|parcel| parcel.change.author() == own);
		written.sort_by_key(|parcel| (parcel.change.timestamp(), parcel.change.id()));
		written
	}

	/// How many changes of the space a device wrote.
	fn wrote(&mut self, device: usize) -> usize {
		self.written_by(device).len()
	}
}

/// The folder of a library, whose replica's folder is somewhere in it.
fn folder(library: &Library) -> &Path {
	(library.directory().ancestors())
		.find(|folder| Library::replica_folder(folder).is_ok())
		.expect("a library")
}

/// Every change that a device holds of a space.
fn parcels(library: &mut Library, space: SpaceId, at: u64) -> Vec<Parcel> {
	let now = || at;
	let peer = Peer::Replica(own_key(library).short());
	let syncing = Syncing::new(library, &now);
	(syncing.holdings(space).expect("reads").into_iter())
		.filter_map(|holding| match holding {
			Holding::Change { id, .. } => syncing.parcel(space, &peer, id).expect("reads"),
			_ => None,
		})
		.collect()
}

/// The changes that no other change of a space builds on, as a device holds it.
fn heads(library: &mut Library, space: SpaceId, at: u64) -> BTreeSet<ChangeId> {
	let held = parcels(library, space, at);
	let below: BTreeSet<ChangeId> = (held.iter())
		.flat_map(|parcel| parcel.change.parents().iter().copied())
		.collect();
	(held.iter().map(|parcel| parcel.change.id()))
		.filter(|id| !below.contains(id))
		.collect()
}

/// Any statement that governs: what it says is never read.
fn anything(on: EntityId, rng: &mut TestRng) -> Vec<Operation> {
	let id = StatementId::random(rng);
	let value = Value::Text("192.0.2.7:53300".to_owned());
	let statement = Statement::new(id, on, fields::ADDRESS, value);
	vec![Operation::assert(statement)]
}

/// The key of a new device, and what lists it as a device of `member`'s.
fn new_device(
	space: SpaceId,
	member: EntityId,
	rng: &mut TestRng,
) -> (SigningKey, VerifyingKey, Vec<Operation>) {
	let signing = SigningKey::generate(rng);
	let verifying = signing.verifying_key();
	let encryption = DecryptionKey::generate(rng).encryption_key();
	let listing = Listing::sign(&signing, &encryption, space, (member, false)).to_text();
	let replica = SpaceReplica {
		record: replica_record(space, &verifying),
		device_record: device_record(space, &verifying),
		member,
		signing: &verifying,
		encryption: &encryption,
		listing: &listing,
		endpoint: None,
		device: "x",
		app: "nib",
		ai_agent: false,
	};
	let listed = list_replica(&replica, rng);
	(signing, verifying, listed.governing)
}

/// What Ada's phone sent her laptop before she revoked it there, and with which it goes on.
struct Lost {
	people: People,
	rng: TestRng,
	/// The phone's change that came without its payload, whole.
	unread: Parcel,
	/// The phone's listing of another device, which builds on it.
	listing: Parcel,
	/// The other device.
	second: SigningKey,
}

impl Lost {
	/// Whether the change without its payload `revokes` the laptop, or says nothing.
	fn new(name: &str, revokes: bool) -> Self {
		let mut rng = TestRng::new(&format!("unread {name}"));
		let mut people = People::new(name, &mut rng);
		let laptop = own_key(&people.devices[LAPTOP]);
		let operations = if revokes {
			let record = replica_record(people.trip, &laptop);
			nibkeep_governance::revoke(&[(record, laptop)], &mut rng)
		} else {
			anything(people.ada, &mut rng)
		};
		let unread = people.governing(PHONE, None, operations, &mut rng);
		let (second, _, operations) = new_device(people.trip, people.ada, &mut rng);
		let listing = people.governing(PHONE, Some(unread.change.id()), operations, &mut rng);
		let mut without = unread.clone();
		without.payload = None;
		people.sync_with_infected(PHONE, LAPTOP, &[&without, &listing]);
		assert_eq!(people.revoked(LAPTOP, &second.verifying_key()), Some(false));
		people.revoke(LAPTOP, PHONE, &mut rng);
		people.sync(LAPTOP, BEN);
		people.sync(LAPTOP, CLEO);
		Self {
			people,
			rng,
			unread,
			listing,
			second,
		}
	}

	/// Checks that neither the phone nor the device that it listed is in the space on
	/// `device`, and that the laptop is.
	fn check(&self, device: usize) {
		let people = &self.people;
		let phone = own_key(&people.devices[PHONE]);
		let laptop = own_key(&people.devices[LAPTOP]);
		assert_eq!(people.revoked(device, &phone), Some(true), "on {device}");
		let second = people.revoked(device, &self.second.verifying_key());
		assert_ne!(second, Some(false), "on {device}");
		assert_eq!(people.revoked(device, &laptop), Some(false), "on {device}");
	}

	/// Hands changes over to `device`, as from a member who holds them, but those that it
	/// refuses.
	fn hand(&mut self, device: usize, changes: &[Parcel]) {
		let people = &mut self.people;
		let at = people.tick();
		let now = || at;
		let from = Peer::Replica(own_key(&people.devices[3 - device]).short());
		let mut syncing = Syncing::new(&mut people.devices[device], &now);
		for change in changes {
			let _ = syncing.receive_change(people.trip, &from, change.clone());
		}
		drop(syncing);
		people.devices[device]
			.settle_keys(at, &mut self.rng)
			.expect("settles");
	}
}

#[test]
fn a_lost_device_is_revoked_in_a_space_with_what_it_listed_whatever_it_left_out() {
	for revokes in [false, true] {
		is_revoked_with_what_it_listed(Lost::new(
			&format!("with what it listed, {revokes}"),
			revokes,
		));
	}
}

/// Checks that what the lost device does counts for nobody, whatever comes of it when.
fn is_revoked_with_what_it_listed(mut lost: Lost) {
	for device in [LAPTOP, BEN, CLEO] {
		lost.check(device);
	}
	// The laptop is done with it: further syncs have it write nothing.
	let wrote = lost.people.wrote(LAPTOP);
	for with in [BEN, CLEO, BEN] {
		lost.people.sync(LAPTOP, with);
	}
	assert_eq!(lost.people.wrote(LAPTOP), wrote);
	// What the phone does since counts for nobody.
	let (trip, cleo) = (lost.people.trip, lost.people.cleo);
	let at = lost.people.tick();
	(lost.people.devices[PHONE])
		.give_role(trip, cleo, MemberRole::Admin, at, &mut lost.rng)
		.expect("its own library lets it");
	let sent = lost.people.written_by(PHONE);
	lost.hand(BEN, &sent);
	lost.people.sync(BEN, LAPTOP);
	assert_eq!(lost.people.role(BEN, cleo), Some(MemberRole::Viewer));
	assert_eq!(lost.people.role(LAPTOP, cleo), Some(MemberRole::Viewer));
	// And it is the same once the payload that it left out comes.
	let whole = [lost.unread.clone(), lost.listing.clone()];
	for device in [LAPTOP, BEN] {
		lost.hand(device, &whole);
	}
	lost.people.sync(LAPTOP, BEN);
	for device in [LAPTOP, BEN] {
		lost.check(device);
	}
}

#[test]
fn a_lost_device_that_left_a_payload_out_revokes_nobody_once_it_is_revoked() {
	// The phone itself, and the device that it listed.
	for by_second in [false, true] {
		let mut lost = Lost::new(&format!("revokes nobody, {by_second}"), false);
		let sent = if by_second {
			let laptop = own_key(&lost.people.devices[LAPTOP]);
			let record = replica_record(lost.people.trip, &laptop);
			let operations = nibkeep_governance::revoke(&[(record, laptop)], &mut lost.rng);
			let on = BTreeSet::from([lost.listing.change.id()]);
			let second = lost.second.clone();
			vec![lost.people.signed(&second, on, operations, &mut lost.rng)]
		} else {
			lost.people.revoke(PHONE, LAPTOP, &mut lost.rng);
			lost.people.written_by(PHONE)
		};
		let mut sent = sent;
		sent.insert(0, lost.listing.clone());
		sent.insert(0, lost.unread.clone());
		for device in [BEN, LAPTOP] {
			lost.hand(device, &sent);
			lost.check(device);
		}
		// What the laptop writes counts for Ben.
		let (trip, cleo) = (lost.people.trip, lost.people.cleo);
		let at = lost.people.tick();
		(lost.people.devices[LAPTOP])
			.give_role(trip, cleo, MemberRole::Editor, at, &mut lost.rng)
			.expect("gives it");
		lost.people.sync(LAPTOP, BEN);
		assert_eq!(lost.people.role(BEN, cleo), Some(MemberRole::Editor));
	}
}

#[test]
fn a_device_added_after_a_change_without_its_payload_removes_its_author() {
	for sender in [BEN, CLEO] {
		let name = format!("added after, {sender}");
		let mut rng = TestRng::new(&name);
		let mut people = People::new(&name, &mut rng);
		let trip = people.trip;
		let (whom, other, role) = if sender == BEN {
			(people.ben, people.cleo, MemberRole::Editor)
		} else {
			(people.cleo, people.ben, MemberRole::Viewer)
		};
		let operations = anything(whom, &mut rng);
		let mut change = people.governing(sender, None, operations, &mut rng);
		change.payload = None;
		people.sync_with_infected(sender, LAPTOP, &[&change]);
		let laptop = &mut people.devices[LAPTOP];
		let tablet = pair_device(laptop, &format!("unread {name}"), "tablet", &mut rng);
		people.devices.push(tablet);
		for _ in 0..3 {
			people.sync(LAPTOP, TABLET);
		}
		let at = people.tick();
		let tablet = &mut people.devices[TABLET];
		(tablet.give_role(trip, other, role, at, &mut rng)).expect("gives it");
		(tablet.remove_member(trip, whom, at + 1, &mut rng)).expect("removes");
		people.sync(LAPTOP, TABLET);
		for device in [TABLET, LAPTOP] {
			assert_eq!(people.role(device, other), Some(role), "on {device}");
			assert!(
				(people.role(device, whom)).is_none_or(|role| role == MemberRole::None),
				"on {device}"
			);
		}
	}
}

/// A purge, then a version of a file saved under a new space key before anything synced: the
/// other device gets the key only as the sync ends, which still ends well, and with the version.
#[test]
fn a_version_saved_under_a_new_space_key_comes_with_the_first_sync() {
	let name = "unread version";
	let mut devices = Devices::new(name, false);
	let phone = devices.pair("phone", None);
	let old = devices.pair("old phone", None);
	let personal = devices.personal();
	let (file, _) = devices.add(0, "map.bin", &noise("a map", 30_000));
	let at = devices.tick();
	let title = FieldName::from_static("local.title");
	let values = vec![(title.clone(), Value::Text("a note".to_owned()))];
	let types = [TypeName::from_static("local.note")];
	let (libraries, rng) = (&mut devices.libraries, &mut devices.rng);
	let note = libraries[0].create_entity(personal, &types, values, at, rng);
	let note = note.expect("creates");
	let at = devices.tick();
	devices.libraries[0]
		.purge(personal, note, &title, None, at, &mut devices.rng)
		.expect("purges");
	for with in [phone, old, phone] {
		devices.sync(0, with);
	}
	let out =
		nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), &format!("{name}, out"));
	let at = devices.tick();
	let checkout = devices.libraries[0]
		.checkout(personal, file, &out, at, &mut devices.rng)
		.expect("checks out");

	let revoked = own_record(&devices.libraries[old]);
	let at = devices.tick();
	(devices.libraries[0])
		.revoke(&[revoked], at, &mut devices.rng)
		.expect("revokes");
	for turn in 0..3 {
		let mut content = std::fs::read(&checkout.path).expect("reads");
		content[turn * 10..turn * 10 + 5].copy_from_slice(b"hello");
		std::fs::write(&checkout.path, &content).expect("writes");
		let at = devices.tick();
		devices.libraries[0]
			.record_edits(personal, checkout.checkout, false, at, &mut devices.rng)
			.expect("records");
		// Both ends of the sync say that it went well.
		devices.sync(0, phone);
		if turn == 0 {
			// The key came as that sync ended, and what it opens with it.
			devices.sync(0, phone);
		}
		assert!(devices.holds(phone, &Hash::of(&content)), "version {turn}");
	}
}
