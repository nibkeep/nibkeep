//! The later versions of a file, most of which are recipes over the blobs of those before them:
//! every device that keeps a version keeps what it is read from, and a purge, a move, a backup
//! and an export leave the versions readable
//! ([technical design: versions]).
//!
//! [technical design: versions]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#152-versions

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

use nibkeep_base::{EntityId, Hash};
use nibkeep_log::{Change, Draft, Payload};
use nibkeep_model::Value;
use nibkeep_net::testing::TestMailbox;
use nibkeep_node::{
	Behind, DeviceRole, ExportKind, FolderPoint, MoveHistory, MoveSecrets, NewBackup, NodeError,
	Purge, Syncing, Unlocker,
};
use nibkeep_relay::mailbox::{MailboxStore, Settings};
use nibkeep_relay::testing::{TestClock, mailboxes};
use nibkeep_std::CONTENT;
use nibkeep_sync::{Holder as _, Peer};
use nibkeep_testkit::{TestRng, noise};
use nibkeep_time::Timestamp;

use crate::common::copies::{self, DESK, LAPTOP};
use crate::common::devices::{Devices, bytes};
use crate::common::infected::heads;
use crate::common::{now, replica_keys};
use crate::mailboxes::{mailbox_link, open, sealed_blobs, through_mailboxes};
use crate::packs::edit;

/// A day, in milliseconds.
const DAY: u64 = 24 * 60 * 60 * 1000;

/// A file on a device, checked out there for its edits, with the contents of its versions.
pub(crate) struct File {
	pub(crate) entity: EntityId,
	pub(crate) on: usize,
	pub(crate) checkout: EntityId,
	pub(crate) path: PathBuf,
	pub(crate) versions: Vec<Vec<u8>>,
}

impl File {
	/// Adds a file on device `on`, and checks it out there.
	pub(crate) fn new(devices: &mut Devices, on: usize, name: &str, first: Vec<u8>) -> Self {
		let (entity, _) = devices.add(on, name, &first);
		let out = nibkeep_testkit::empty_directory(
			env!("CARGO_TARGET_TMPDIR"),
			&format!("{name}, checked out"),
		);
		let (space, at) = (devices.personal(), devices.tick());
		let checked_out = devices.libraries[on]
			.checkout(space, entity, &out, at, &mut devices.rng)
			.expect("checks out");
		Self {
			entity,
			on,
			checkout: checked_out.checkout,
			path: checked_out.path,
			versions: vec![first],
		}
	}

	/// The same file, checked out on another device, which edits it apart.
	pub(crate) fn elsewhere(&self, devices: &mut Devices, on: usize) -> Self {
		let name = self.path.file_name().expect("has a name").display();
		let out = nibkeep_testkit::empty_directory(
			env!("CARGO_TARGET_TMPDIR"),
			&format!("{name}, checked out on {on}"),
		);
		let (space, at) = (devices.personal(), devices.tick());
		let checked_out = devices.libraries[on]
			.checkout(space, self.entity, &out, at, &mut devices.rng)
			.expect("checks out");
		Self {
			entity: self.entity,
			on,
			checkout: checked_out.checkout,
			path: checked_out.path,
			versions: self.versions.clone(),
		}
	}

	/// Records a new version of it.
	pub(crate) fn edit(&mut self, devices: &mut Devices, version: Vec<u8>) {
		fs::write(&self.path, &version).expect("edits");
		let (space, at) = (devices.personal(), devices.tick());
		let recorded = devices.libraries[self.on]
			.record_edits(space, self.checkout, false, at, &mut devices.rng)
			.expect("records");
		assert_eq!(recorded.version, Some(Hash::of(&version)));
		self.versions.push(version);
	}

	/// Adds bytes in the middle of its newest version, as a new one.
	pub(crate) fn insert(&mut self, devices: &mut Devices, new: &[u8]) {
		let mut version = self.versions.last().expect("has a version").clone();
		let middle = version.len() / 2;
		version.splice(middle..middle, new.iter().copied());
		self.edit(devices, version);
	}

	/// The versions that a device holds, by their numbers.
	pub(crate) fn held_on(&self, devices: &Devices, device: usize) -> Vec<usize> {
		let holds = |content: &Vec<u8>| devices.holds(device, &Hash::of(content));
		(self.versions.iter().enumerate())
			.filter(|(_, content)| holds(content))
			.map(|(number, _)| number)
			.collect()
	}

	/// What a purge of a version on a device would take away.
	pub(crate) fn purgeable(&self, devices: &Devices, device: usize, version: usize) -> Purge {
		let value = Value::content(Hash::of(&self.versions[version]));
		devices.libraries[device]
			.purgeable(devices.personal(), self.entity, &CONTENT, Some(&value))
			.expect("reads")
	}

	/// How many sealed blobs each version has of its own, new text of it included.
	pub(crate) fn blobs(&self, devices: &Devices, device: usize) -> Vec<usize> {
		(0..self.versions.len())
			.map(|version| self.purgeable(devices, device, version).blobs)
			.collect()
	}

	/// Purges a version on a device.
	pub(crate) fn purge(
		&self,
		devices: &mut Devices,
		device: usize,
		version: usize,
	) -> Result<Purge, NodeError> {
		let value = Value::content(Hash::of(&self.versions[version]));
		let (space, at) = (devices.personal(), devices.tick());
		let library = &mut devices.libraries[device];
		library.purge(
			space,
			self.entity,
			&CONTENT,
			Some(&value),
			at,
			&mut devices.rng,
		)
	}
}

#[test]
fn later_versions_take_little_and_read_on_every_device() {
	let mut devices = Devices::new("versions synced", true);
	let laptop = devices.pair("laptop", None);
	let mut file = File::new(&mut devices, 0, "synced.bin", bytes(1, 100_000));
	file.insert(&mut devices, b"a line\n");
	file.insert(&mut devices, &noise("a chapter", 20_000));
	file.insert(&mut devices, b"another line\n");
	assert_eq!(file.blobs(&devices, 0), [1, 0, 1, 0]);
	devices.sync(0, laptop);
	assert_eq!(file.blobs(&devices, laptop), [1, 0, 1, 0]);
	assert_eq!(file.held_on(&devices, laptop), [0, 1, 2, 3]);
	// The laptop edits on, over what came.
	let mut there = File {
		on: laptop,
		..File::new(&mut devices, laptop, "other.bin", bytes(2, 1_000))
	};
	let (space, at) = (devices.personal(), devices.tick());
	let out = there.path.with_file_name("synced.bin");
	let checked_out = devices.libraries[laptop]
		.checkout(space, file.entity, &out, at, &mut devices.rng)
		.expect("checks out");
	assert_eq!(fs::read(&out).expect("reads"), file.versions[3]);
	(there.entity, there.checkout, there.path) = (file.entity, checked_out.checkout, out);
	there.versions = file.versions.clone();
	there.insert(&mut devices, b"from the laptop\n");
	devices.sync(0, laptop);
	assert_eq!(there.blobs(&devices, 0), [1, 0, 1, 0, 0]);
	assert_eq!(there.held_on(&devices, 0), [0, 1, 2, 3, 4]);
}

#[test]
fn an_everyday_device_keeps_what_the_current_version_is_read_from() {
	let mut devices = Devices::new("versions everyday", true);
	let laptop = devices.pair("laptop", Some(10_000_000));
	let phone = devices.pair("phone", Some(0));
	// An archive node too, which gets the file only later, once its marks stand.
	let desk = devices.pair("desk", None);
	devices.mark(desk, DeviceRole::Archive, None);
	devices.record_endpoints();
	devices.sync(desk, 0);
	let mut file = File::new(&mut devices, 0, "everyday.bin", bytes(1, 100_000));
	file.insert(&mut devices, &noise("a chapter", 20_000));
	file.insert(&mut devices, b"a line\n");
	devices.sync(laptop, 0);
	devices.sync(phone, 0);
	assert_eq!(file.held_on(&devices, laptop), [0, 1, 2]);
	assert_eq!(file.held_on(&devices, phone), Vec::<usize>::new());
	devices.marks_stand(&[laptop, phone]);
	// Nothing of it goes while the newest version is read from it.
	assert_eq!(devices.remove(laptop).copies, 0);
	assert_eq!(file.held_on(&devices, laptop), [0, 1, 2]);

	// Opened on the phone, it comes with all that it is read from.
	let (space, at) = (devices.personal(), devices.tick());
	let holders = devices.libraries[phone]
		.holders_of(space, file.entity)
		.expect("reads");
	assert!(!holders.is_empty(), "the NAS has all of it");
	devices.libraries[phone]
		.record_opened(space, file.entity, at)
		.expect("records");
	devices.sync(phone, 0);
	assert_eq!(file.held_on(&devices, phone), [0, 1, 2]);
	// And goes again later, as other files do, once the phone knows that the laptop has it.
	devices.advance(DAY);
	devices.sync(laptop, 0);
	devices.sync(phone, 0);
	let removed = devices.remove(phone);
	assert_eq!(removed.copies, 2, "{removed:?}");
	assert_eq!(file.held_on(&devices, phone), Vec::<usize>::new());

	// A version with nothing in common is sealed whole, and the laptop lets the others go. The
	// NAS keeps all.
	file.edit(&mut devices, bytes(3, 90_000));
	devices.sync(laptop, 0);
	let removed = devices.remove(laptop);
	assert_eq!(
		removed.copies, 0,
		"no other device than the NAS has them: {removed:?}"
	);
	devices.sync(desk, 0);
	// The desk's account lists what came once it is issued again, and travels by the NAS.
	devices.advance(DAY);
	devices.sync(desk, 0);
	devices.sync(laptop, 0);
	let removed = devices.remove(laptop);
	assert_eq!(removed.copies, 2, "{removed:?}");
	assert_eq!(file.held_on(&devices, laptop), [3]);
	assert_eq!(file.held_on(&devices, 0), [0, 1, 2, 3]);
}

/// A file whose second version a phone made, and whose third the laptop made on that one. The
/// NAS then revoked the phone without knowing what it wrote, which so is set aside. Another
/// file has what the phone wrote as its second version.
struct OnRevoked {
	devices: Devices,
	laptop: usize,
	file: File,
	other: File,
	/// The blob that the phone sealed.
	sealed: BTreeSet<Hash>,
}

impl OnRevoked {
	fn new(name: &str) -> Self {
		let mut devices = Devices::new(name, true);
		let laptop = devices.pair("laptop", None);
		let phone = devices.pair("phone", None);
		let file = File::new(
			&mut devices,
			laptop,
			&format!("{name}.bin"),
			bytes(1, 100_000),
		);
		devices.sync(0, laptop);
		devices.sync(laptop, phone);
		let mut on_phone = file.elsewhere(&mut devices, phone);
		on_phone.edit(&mut devices, bytes(2, 4_500));
		let before = devices.sealed(laptop);
		devices.sync(laptop, phone);
		let sealed = &devices.sealed(laptop) - &before;
		assert_eq!(sealed.len(), 1);
		let mut file = on_phone.elsewhere(&mut devices, laptop);
		file.insert(&mut devices, b"a line\n");
		assert_eq!(file.blobs(&devices, laptop), [1, 1, 0]);
		let mut other = File::new(
			&mut devices,
			laptop,
			&format!("{name}, another.bin"),
			bytes(3, 1_000),
		);
		other.edit(&mut devices, bytes(2, 4_500));

		let replica = (devices.libraries[0].replicas().expect("lists").into_iter())
			.find(|replica| replica.device_name.as_deref() == Some("phone"))
			.expect("the phone")
			.id;
		let at = devices.tick();
		devices.libraries[0]
			.revoke(&[replica], at, &mut devices.rng)
			.expect("revokes");
		devices.sync(0, laptop);
		devices.sync(0, laptop);
		Self {
			devices,
			laptop,
			file,
			other,
			sealed,
		}
	}

	/// Fails unless both devices hold these versions of the file.
	fn holds(&self, versions: &[usize]) {
		for device in [0, self.laptop] {
			assert_eq!(
				self.file.held_on(&self.devices, device),
				versions,
				"{device}"
			);
		}
	}
}

#[test]
fn a_version_made_on_one_of_a_device_that_was_revoked_stays_readable() {
	let mut it = OnRevoked::new("versions on a revoked one's");
	it.holds(&[0, 1, 2]);
	// A purge of that content from the other file takes no version of this one.
	(it.other.purge(&mut it.devices, it.laptop, 1)).expect("purges");
	it.devices.sync(0, it.laptop);
	it.holds(&[0, 2]);
}

/// Nor does a purge of the revoked device's changes alone, which leaves the content to the
/// other file.
#[test]
fn a_version_made_on_one_that_was_set_aside_and_purged_stays_readable() {
	let mut it = OnRevoked::new("versions on a purged one's");
	let (space, at) = (it.devices.personal(), it.devices.tick());
	let laptop = &mut it.devices.libraries[it.laptop];
	let set_aside = laptop.set_aside_in(space).expect("lists");
	assert!(!set_aside.is_empty(), "what the phone wrote");
	let on = heads(laptop, space, at);
	let folder = &it.devices.folders[it.laptop];
	let (replica, keys) = replica_keys(folder, &Unlocker::Passphrase("battery staple"), space);
	let mut draft = Draft::new(on, Timestamp::new(at, 0), Payload::default());
	(draft.purges.changes).extend(set_aside.iter().map(|aside| aside.change));
	let rng = &mut it.devices.rng;
	let purge = Change::create(space, &keys, &replica.signing, &draft, rng);
	let from = Peer::Replica(replica.signing.verifying_key().short());
	for device in [0, it.laptop] {
		let now = || at;
		let mut syncing = Syncing::new(&mut it.devices.libraries[device], &now);
		let took = syncing.receive_change(space, &from, purge.clone());
		assert!(took.expect("takes it"), "it is new");
		syncing.finish_space(space, false).expect("finishes");
	}
	it.devices.sync(0, it.laptop);
	it.holds(&[0, 1, 2]);
	(it.other.purge(&mut it.devices, it.laptop, 1)).expect("purges");
	it.devices.sync(0, it.laptop);
	it.holds(&[0, 2]);
}

/// What such a version is read from stays, though a pack gives it to the other file.
#[test]
fn a_pack_of_another_file_takes_no_source_of_a_version_made_on_a_revoked_one() {
	let mut it = OnRevoked::new("versions on a packed one's");
	edit(&mut it.devices, &mut it.other, 100);
	it.devices.sync(0, it.laptop);
	let packed = it.devices.pack(0).expect("keeps every version");
	assert_eq!(packed.made.len(), 1, "{packed:?}");
	let removed = it.devices.remove(0);
	assert!(removed.packed > 10, "{removed:?}");
	let held = it.devices.sealed(0);
	assert!(held.is_superset(&it.sealed), "{removed:?}");
	it.holds(&[0, 1, 2]);
}

#[test]
fn a_purge_of_a_version_leaves_the_others_readable() {
	let mut devices = Devices::new("versions purged", true);
	let laptop = devices.pair("laptop", None);
	let mut file = File::new(&mut devices, 0, "purged.bin", bytes(1, 100_000));
	file.insert(&mut devices, b"a password\n");
	file.insert(&mut devices, &noise("a chapter", 20_000));
	file.insert(&mut devices, b"a line\n");
	devices.sync(0, laptop);

	// One that others are not read from takes nothing else with it.
	file.purge(&mut devices, 0, 1).expect("purges");
	assert_eq!(file.held_on(&devices, 0), [0, 2, 3]);
	let blobs = |devices: &Devices, device, version| {
		let purge: Purge = file.purgeable(devices, device, version);
		purge.blobs
	};
	assert_eq!(
		[0, 2, 3].map(|version| blobs(&devices, 0, version)),
		[1, 1, 0]
	);
	// The new text of the third goes with it, which the fourth is read from too.
	file.purge(&mut devices, 0, 2).expect("purges");
	assert_eq!(file.held_on(&devices, 0), [0, 3]);
	assert_eq!([0, 3].map(|version| blobs(&devices, 0, version)), [1, 1]);
	// The first is what nothing is read from any more.
	file.purge(&mut devices, 0, 0).expect("purges");
	assert_eq!(file.held_on(&devices, 0), [3]);
	devices.sync(0, laptop);
	assert_eq!(file.held_on(&devices, laptop), [3]);
	assert_eq!(blobs(&devices, laptop, 3), 1);
}

#[test]
fn a_purge_that_would_lose_another_version_is_refused_where_it_is_not_held() {
	let mut devices = Devices::new("versions not held", true);
	let phone = devices.pair("phone", Some(0));
	let mut file = File::new(&mut devices, 0, "not held.bin", bytes(1, 100_000));
	file.insert(&mut devices, b"a line\n");
	devices.sync(phone, 0);
	assert_eq!(file.held_on(&devices, phone), Vec::<usize>::new());
	let refused = file.purge(&mut devices, phone, 0);
	assert!(matches!(refused, Err(NodeError::NotHere(_))), "{refused:?}");
	devices.sync(phone, 0);
	assert_eq!(file.held_on(&devices, 0), [0, 1]);
	// The whole file goes from there all the same.
	let (space, at) = (devices.personal(), devices.tick());
	devices.libraries[phone]
		.purge(space, file.entity, &CONTENT, None, at, &mut devices.rng)
		.expect("purges");
	devices.sync(phone, 0);
	assert_eq!(file.held_on(&devices, 0), Vec::<usize>::new());
}

#[test]
fn a_backup_gives_back_every_version() {
	let mut devices = Devices::new("versions backup", true);
	let laptop = devices.pair("laptop", None);
	devices.sync(0, laptop);
	let mut file = File::new(&mut devices, 0, "backed up.bin", bytes(1, 100_000));
	file.insert(&mut devices, b"a line\n");
	file.insert(&mut devices, &noise("a chapter", 20_000));
	let folder = nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), "versions, backup")
		.join("Backup");
	let new = NewBackup {
		name: "Blue stick".to_owned(),
		..NewBackup::default()
	};
	let at = devices.tick();
	let backup = devices.libraries[0]
		.add_backup(&folder, &new, at, &mut devices.rng)
		.expect("adds")
		.backup;
	for device in [0, laptop] {
		let at = devices.tick();
		devices.libraries[device]
			.update_backup(&backup, &folder, &|| at, &|| false)
			.expect("updates")
			.expect("not held by another");
	}
	assert_eq!(file.held_on(&devices, laptop), [0, 1, 2]);
	assert_eq!(file.blobs(&devices, laptop), [1, 0, 1]);
}

#[test]
fn a_move_and_an_export_carry_every_version() {
	let mut devices = Devices::new("versions moved", true);
	let mut file = File::new(&mut devices, 0, "moved.bin", bytes(1, 100_000));
	file.insert(&mut devices, b"a line\n");
	file.insert(&mut devices, &noise("a chapter", 20_000));
	let exported = nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), "versions, out")
		.join("Export");
	let personal = devices.personal();
	let export = devices.libraries[0]
		.export(personal, &exported, ExportKind::Full)
		.expect("exports");
	assert_eq!((export.files, export.missing_files), (3, Vec::new()));
	let checked = devices.libraries[0]
		.verify_export(&exported)
		.expect("reads");
	assert_eq!(checked.problems, []);

	let at = devices.tick();
	let library = &mut devices.libraries[0];
	let household = library
		.create_space("Household", at, &mut devices.rng)
		.expect("creates");
	library
		.move_entity(
			personal,
			file.entity,
			household,
			MoveHistory::Bring,
			Behind::Purge,
			MoveSecrets::Bring,
			at + 1,
			&mut devices.rng,
		)
		.expect("moves");
	for content in &file.versions {
		let read = library
			.file_content(household, &Hash::of(content), u64::MAX)
			.expect("reads");
		assert_eq!(read.map(|read| Hash::of(&read)), Some(Hash::of(content)));
	}
}

#[test]
fn a_check_finds_a_damaged_source_and_names_the_file() {
	let mut devices = Devices::new("versions damaged", true);
	let laptop = devices.pair("laptop", None);
	let mut file = File::new(&mut devices, 0, "damaged.bin", bytes(1, 100_000));
	file.insert(&mut devices, b"a line\n");
	devices.sync(0, laptop);
	devices.mark(0, DeviceRole::Archive, None);
	crate::common::devices::damage_blobs(
		&crate::common::replica_folder(&devices.nas).join("blobs"),
	);
	let at = devices.tick();
	let reports = devices.libraries[0].verify(at).expect("checks");
	assert!(
		format!("{reports:?}").contains("DamagedBlob"),
		"{reports:?}"
	);
	assert_eq!(file.held_on(&devices, 0), Vec::<usize>::new());
	// The laptop's copy heals both versions.
	devices.sync(0, laptop);
	assert_eq!(file.held_on(&devices, 0), [0, 1]);
}

/// How many sealed blobs a version of a file in a folder has of its own on a device.
fn blobs_of(devices: &copies::Devices, device: usize, path: &str, version: &str) -> usize {
	let library = &devices.libraries[device];
	let file = devices.entity(device, path);
	let value = Value::content(Hash::of(version.as_bytes()));
	library
		.purgeable(library.personal_space(), file, &CONTENT, Some(&value))
		.expect("reads")
		.blobs
}

#[test]
fn commits_make_recipes_that_other_copies_pull_and_merge() {
	let lines = |of: &str| -> Vec<String> {
		let noise = noise(of, 64 * 400);
		noise
			.chunks(64)
			.map(|line| format!("{}\n", Hash::of(line)))
			.collect()
	};
	let first = lines("a long note");
	let mut devices = copies::Devices::new(
		"versions committed",
		2,
		&[("note.md", first.concat().as_bytes())],
	);
	assert_eq!(blobs_of(&devices, LAPTOP, "note.md", &first.concat()), 1);
	let edited = |at: usize, line: &str| {
		let mut edited = first.clone();
		edited[at] = format!("{line}\n");
		edited
	};
	let on_laptop = edited(10, "from the laptop").concat();
	devices.edit(LAPTOP, "note.md", on_laptop.as_bytes());
	assert_eq!(blobs_of(&devices, LAPTOP, "note.md", &on_laptop), 0);
	devices.sync(LAPTOP, DESK);
	devices.update(DESK);
	assert_eq!(devices.read(DESK, "note.md"), on_laptop);

	// Edited apart, the two merge over a base that is a recipe.
	let mut newer = edited(10, "from the laptop");
	newer[200] = "again from the laptop\n".to_owned();
	let mut other = edited(10, "from the laptop");
	other[300] = "from the desk\n".to_owned();
	devices.edit(LAPTOP, "note.md", newer.concat().as_bytes());
	devices.edit(DESK, "note.md", other.concat().as_bytes());
	devices.sync(LAPTOP, DESK);
	devices.update(DESK);
	newer[300].clone_from(&other[300]);
	assert_eq!(devices.read(DESK, "note.md"), newer.concat());
	devices.update(LAPTOP);
	assert_eq!(devices.read(LAPTOP, "note.md"), newer.concat());
	devices.assert_clean(LAPTOP);
	// Restored, the first version is what the blob holds.
	let start = devices.first_commit();
	devices.restore(DESK, "note.md", FolderPoint::Revision(start));
	assert_eq!(devices.read(DESK, "note.md"), first.concat());
}

/// A device that syncs only through a mailbox reads the later versions of a file, which come as
/// recipes, though the content that they are made from was a temporary file there, and went:
/// the device that records a version offers the mailbox that content again.
#[test]
fn what_a_mailbox_refuses_for_a_day_is_offered_again() {
	let name = "versions refused by a mailbox";
	let folder = nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), name);
	let clock = TestClock::at(now());
	let settings = Settings {
		upload: 180_000,
		..Settings::default()
	};
	let store = mailboxes(&folder, settings, &clock).expect("opens");
	let relay = TestMailbox::serve(&[13; 32], store.clone());
	let (_, link) = mailbox_link(&relay, 1);
	let mut devices = Devices::new(name, true);
	let laptop = devices.pair("laptop", None);
	let phone = devices.pair("phone", None);
	let mut rng = TestRng::new(name);
	open(&mut devices.libraries[laptop], &link, 1_000, &mut rng);
	devices.sync(laptop, 0);
	devices.sync(phone, 0);
	let sync = |devices: &mut Devices, device: usize| {
		let at = devices.tick();
		clock.set(at);
		let synced = through_mailboxes(&mut devices.libraries[device], at);
		let logs = &synced[0].synced.as_ref().expect("synced").logs;
		logs.iter().map(|log| log.sent.blobs).sum::<usize>()
	};
	// What the library holds already takes much of the first day's uploads.
	sync(&mut devices, laptop);
	devices.advance(DAY);
	let first = bytes(1, 100_000);
	let mut file = File::new(&mut devices, laptop, "refused.bin", first);
	assert_eq!(sync(&mut devices, laptop), 1);
	devices.advance(40 * DAY);
	store.tick(devices.tick()).expect("ticks");
	// The temporary file went. On the day of an edit, another file takes what the laptop may
	// upload, so the mailbox refuses what the edit's version is read from, that day alone.
	File::new(&mut devices, laptop, "another.bin", bytes(2, 100_000));
	file.insert(&mut devices, b"a line\n");
	assert_eq!(sync(&mut devices, laptop), 1);
	devices.advance(DAY);
	assert_eq!(sync(&mut devices, laptop), 1, "offered again");
	assert_eq!(sync(&mut devices, laptop), 0);
	sync(&mut devices, phone);
	assert_eq!(file.held_on(&devices, phone), [0, 1]);
}

#[test]
fn later_versions_reach_a_device_that_syncs_only_through_a_mailbox() {
	let name = "versions through a mailbox";
	let folder = nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), name);
	let clock = TestClock::at(now());
	let store = mailboxes(&folder, Settings::default(), &clock).expect("opens");
	let relay = TestMailbox::serve(&[12; 32], store.clone());
	let (mailbox, link) = mailbox_link(&relay, 1);
	let mut devices = Devices::new(name, true);
	let laptop = devices.pair("laptop", None);
	let phone = devices.pair("phone", None);
	let space = devices.personal();
	open(
		&mut devices.libraries[laptop],
		&link,
		1_000,
		&mut TestRng::new(name),
	);
	devices.sync(laptop, 0);
	devices.sync(phone, 0);
	// The laptop syncs with the mailbox: how many blobs, and bytes of them, it sent.
	let sync = |devices: &mut Devices, device: usize| {
		let at = devices.tick();
		clock.set(at);
		let synced = through_mailboxes(&mut devices.libraries[device], at);
		let logs = &synced[0].synced.as_ref().expect("synced").logs;
		let sent = logs.iter().map(|log| log.sent);
		sent.fold((0, 0), |(blobs, bytes), sent| {
			(blobs + sent.blobs, bytes + sent.blob_bytes)
		})
	};
	let mut file = File::new(
		&mut devices,
		laptop,
		"through a mailbox.bin",
		bytes(1, 100_000),
	);
	assert_eq!(sync(&mut devices, laptop).0, 1);
	let held = |store: &MailboxStore, devices: &Devices| {
		let blobs = sealed_blobs(&devices.libraries[laptop]);
		let held =
			(blobs.iter()).filter_map(|sealed| store.blob(mailbox, space, sealed).expect("reads"));
		held.map(|(bytes, kept)| (bytes.len() > 50_000, kept))
			.collect::<Vec<_>>()
	};
	assert_eq!(held(&store, &devices), [(true, false)], "a temporary file");
	// An edit within the 30 days sends no content again: the mailbox holds it whole.
	devices.advance(20 * DAY);
	file.insert(&mut devices, b"a line\n");
	assert_eq!(sync(&mut devices, laptop), (0, 0));
	// But the file is there for 30 days from then on, which a later sync does not change.
	devices.advance(20 * DAY);
	store.tick(devices.tick()).expect("ticks");
	assert_eq!(held(&store, &devices), [(true, false)]);
	assert_eq!(sync(&mut devices, laptop), (0, 0));
	devices.advance(10 * DAY);
	store.tick(devices.tick()).expect("ticks");
	assert_eq!(held(&store, &devices), []);
	assert_eq!(sync(&mut devices, laptop), (0, 0), "nothing changed");
	// The next edit brings it back, with new text of a size that is sealed apart, once.
	file.insert(&mut devices, &noise("a chapter", 20_000));
	let (blobs, sent) = sync(&mut devices, laptop);
	assert_eq!(blobs, 2);
	assert!((120_000..140_000).contains(&sent), "{sent}");
	assert_eq!(sync(&mut devices, laptop), (0, 0));
	sync(&mut devices, phone);
	assert_eq!(file.held_on(&devices, phone), [0, 1, 2]);
	for (counted, recounted) in store.counted_and_recounted().expect("counts").into_values() {
		assert_eq!(counted, recounted);
	}
}
