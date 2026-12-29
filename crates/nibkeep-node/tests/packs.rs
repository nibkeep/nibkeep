//! Packs of a file's old versions: a replica that keeps every version makes one once enough is
//! stored twice, every device then does without what the pack holds, and purges, moves, exports
//! and backups treat it as the storage that it is ([technical design: packing]).
//!
//! [technical design: packing]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#153-packing

use std::cell::Cell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use nibkeep_base::Hash;
use nibkeep_node::{
	Behind, DeviceRole, ExportKind, Held, Holding, MoveHistory, MoveSecrets, NetworkOptions,
	NewBackup, Pace, PacksTended, Role, hold,
};
use nibkeep_std::{CONTENT, PACK};
use nibkeep_store::Damage;
use nibkeep_testkit::{TestRng, noise};

use crate::common::devices::{ACCOUNTS_AGAIN, Devices, bytes};
use crate::common::{replica_folder, this_day};
use crate::versions::File;

/// A day, in milliseconds.
const DAY: u64 = 24 * 60 * 60 * 1000;

/// How many versions the files have: enough for a pack to be due.
const VERSIONS: usize = 100;

/// How long the files are.
const LENGTH: usize = 4_500;

/// Adds a file on device `on`, and edits it until it has [`VERSIONS`].
fn edited(devices: &mut Devices, on: usize, name: &str) -> File {
	let mut file = File::new(devices, on, name, bytes(1, LENGTH));
	edit(devices, &mut file, VERSIONS);
	file
}

/// Edits a file until it has this many versions, each with a passage of its own anew: so it is
/// sealed whole again every few versions, though most of it was there before.
pub(crate) fn edit(devices: &mut Devices, file: &mut File, versions: usize) {
	for version in file.versions.len()..versions {
		let mut content = file.versions.last().expect("has one").clone();
		let passage = noise(&format!("passage {version}"), 400);
		let at = version * 900 % (LENGTH - passage.len());
		content[at..at + passage.len()].copy_from_slice(&passage);
		file.edit(devices, content);
	}
}

/// How many of a file's versions a device holds sealed whole, the newest left out, and what it
/// is read from.
fn sealed_whole(devices: &Devices, device: usize, file: &File) -> usize {
	let blobs = file.blobs(devices, device);
	let newest = blobs.iter().rposition(|count| *count > 0).unwrap_or(0);
	blobs[..newest].iter().sum()
}

impl Devices {
	/// Does the work on packs that is due on a device.
	pub(crate) fn tend(&mut self, device: usize) -> PacksTended {
		self.tend_up_to(device, Some(u64::MAX))
	}

	fn tend_up_to(&mut self, device: usize, making: Option<u64>) -> PacksTended {
		let at = self.tick();
		let records = self.libraries[device]
			.sync_records(TestRng::new(&format!("packs of {device} at {at}")))
			.expect("opens");
		let tended = self.libraries[device]
			.tend_packs(&records, making, (&|| at, &|| false), &mut self.rng)
			.expect("tends packs");
		assert_eq!(tended.failed, Vec::<String>::new());
		tended
	}

	/// Packs the old versions of the personal space on a device, as its person asks.
	pub(crate) fn pack(&mut self, device: usize) -> Option<PacksTended> {
		let (space, at) = (self.personal(), self.tick());
		self.libraries[device]
			.pack_space(space, (&|| at, &|| false), &mut self.rng)
			.expect("packs")
	}

	/// How many packs a file has, as a device knows it.
	pub(crate) fn packs_of(&self, device: usize, file: &File) -> usize {
		let history = self.libraries[device]
			.history(self.personal(), file.entity, None)
			.expect("reads")
			.expect("is there");
		let packs = history.fields.iter().filter(|of| of.field == PACK);
		packs.map(|of| of.values.len()).sum()
	}

	/// How many sealed blobs a device holds, each found intact, with nothing else wrong.
	pub(crate) fn blobs(&mut self, device: usize) -> usize {
		let at = self.tick();
		let report = self.libraries[device].verify(at).expect("reads");
		(report.spaces.iter())
			.map(|space| {
				assert!(space.problems.is_empty(), "{:?}", space.problems);
				space.blobs
			})
			.sum()
	}
}

fn all() -> Vec<usize> {
	(0..VERSIONS).collect()
}

#[test]
fn old_versions_go_into_a_pack_once_enough_is_stored_twice() {
	let mut devices = Devices::new("packs due", true);
	let laptop = devices.pair("laptop", None);
	let mut file = File::new(&mut devices, 0, "due.bin", bytes(1, LENGTH));
	edit(&mut devices, &mut file, 60);
	devices.sync(laptop, 0);
	assert_eq!(devices.tend(0), PacksTended::default(), "too early");
	edit(&mut devices, &mut file, VERSIONS);
	devices.sync(laptop, 0);
	let whole = sealed_whole(&devices, 0, &file);
	assert!(whole > 16, "{whole}");

	// The laptop leaves it to the NAS, which keeps every version, but not on its battery.
	assert_eq!(devices.tend(laptop), PacksTended::default());
	let waits = devices.tend_up_to(0, Some(10_000));
	assert!(waits.made.is_empty() && waits.again.is_some(), "{waits:?}");
	assert_eq!(devices.tend_up_to(0, None).made, []);
	let tended = devices.tend(0);
	let [made] = &tended.made[..] else {
		panic!("one is due: {tended:?}");
	};
	assert_eq!(made.file, file.entity);
	assert!(made.versions > 80, "{made:?}");
	assert!(made.length < 60_000, "each passage once: {made:?}");
	assert_eq!(tended.recipes, made.versions - whole, "{made:?}");
	assert_eq!(devices.tend(0), PacksTended::default(), "it is made");

	// What it holds goes without a proof of others', also on the laptop once it came there: an
	// everyday device, which held what an earlier newest version was read from.
	let removed = devices.remove(0);
	assert_eq!((removed.packed, removed.copies), (whole, 0));
	assert_eq!(devices.remove(laptop).packed, 0, "it has none yet");
	devices.sync(laptop, 0);
	assert_eq!(devices.remove(laptop).packed, 1);
	for device in [0, laptop] {
		assert_eq!(devices.blobs(device), 2, "the newest, and the pack");
		assert_eq!(file.held_on(&devices, device), all());
	}
	devices.sync(laptop, 0);
	assert_eq!(devices.remove(0).packed, 0, "nothing came again");

	// A device that joins later fetches the pack and the newest version alone.
	let phone = devices.pair("phone", Some(1_000_000));
	devices.sync(phone, 0);
	assert_eq!(devices.blobs(phone), 2);
	assert_eq!(file.held_on(&devices, phone), all());

	// Later versions get a pack of their own.
	edit(&mut devices, &mut file, 2 * VERSIONS);
	let tended = devices.tend(0);
	assert_eq!(tended.made.len(), 1, "{tended:?}");
	devices.remove(0);
	assert_eq!(devices.blobs(0), 3);
	assert_eq!(file.held_on(&devices, 0).len(), 2 * VERSIONS);
}

#[test]
fn a_pack_that_ended_the_program_is_not_begun_again_at_once() {
	let mut devices = Devices::new("packs begun", true);
	let mut file = edited(&mut devices, 0, "begun.bin");
	let at = devices.tick();
	// Asked to stop as it makes the pack, or ended by it: `asked` counts the looks.
	let tend = |devices: &mut Devices, ends: usize, how: fn() -> bool| {
		let records = devices.libraries[0]
			.sync_records(TestRng::new(&format!("packs that end {ends}")))
			.expect("opens");
		let asked = Cell::new(0);
		let stop = || {
			asked.set(asked.get() + 1);
			asked.get() > ends && how()
		};
		let (library, rng) = (&mut devices.libraries[0], &mut devices.rng);
		let run =
			AssertUnwindSafe(|| library.tend_packs(&records, Some(u64::MAX), (&|| at, &stop), rng));
		let ended = catch_unwind(run).ok();
		(
			ended.map(|tended| tended.expect("tends packs")),
			asked.get(),
		)
	};
	let (stopped, _) = tend(&mut devices, 20, || true);
	assert_eq!(stopped, Some(PacksTended::default()));
	let (ended, asked) = tend(&mut devices, 20, || panic!("the program ends"));
	assert_eq!((ended, asked), (None, 21), "it was due still, and it began");
	let (left, asked) = tend(&mut devices, usize::MAX, || false);
	assert_eq!(left, Some(PacksTended::default()));
	assert!(asked < 20, "it does not begin: {asked}");

	// With twice as many versions it does, and so it does when a person asks.
	edit(&mut devices, &mut file, 2 * VERSIONS);
	assert_eq!(devices.tend(0).made.len(), 1);
	assert_eq!(file.held_on(&devices, 0).len(), 2 * VERSIONS);
}

#[test]
fn two_devices_that_could_make_a_pack_take_turns() {
	let mut devices = Devices::new("packs in turn", true);
	let desk = devices.pair("desk", None);
	devices.mark(desk, DeviceRole::Archive, None);
	let file = edited(&mut devices, 0, "in turn.bin");
	devices.sync(0, desk);
	// Each tells what it holds, a minute later, and hears it of the other.
	devices.advance(61_000);
	devices.sync(0, desk);
	devices.sync(0, desk);
	let made = [0, desk].map(|device| devices.tend(device));
	let counts = made.each_ref().map(|tended| tended.made.len());
	let (first, second) = match counts {
		[1, 0] => (0, desk),
		[0, 1] => (desk, 0),
		_ => panic!("one of the two makes it: {made:?}"),
	};
	let waits = if first == 0 { &made[1] } else { &made[0] };
	assert!(waits.again.is_some(), "it looks again later");
	// The pack did not reach the other within a day, so that one makes its own. One of the two
	// is enough for both.
	devices.advance(DAY);
	assert_eq!(devices.tend(second).made.len(), 1);
	devices.sync(0, desk);
	for device in [0, desk] {
		// Both packs have one content, so one of its sealed copies goes, on one of the two the
		// one that was read back there: what it gives goes once the other was read back too.
		for _ in 0..2 {
			devices.tend(device);
			devices.remove(device);
			assert_eq!(file.held_on(&devices, device), all());
		}
	}
	let one_pack = devices.blobs(0);
	assert_eq!(one_pack, 2, "a pack, and the newest version");
	assert_eq!(devices.blobs(desk), one_pack);
}

#[test]
fn a_purge_of_a_packed_version_takes_the_pack_and_leaves_the_others() {
	let mut devices = Devices::new("packs purged", true);
	let laptop = devices.pair("laptop", None);
	let file = edited(&mut devices, 0, "purged.bin");
	devices.sync(0, laptop);
	devices.tend(0);
	devices.sync(0, laptop);
	for device in [0, laptop] {
		devices.remove(device);
		assert_eq!(devices.blobs(device), 2);
		assert_eq!(file.held_on(&devices, device), all());
	}
	let would = file.purgeable(&devices, laptop, 3);
	assert_eq!(
		would.statements.len(),
		3,
		"its own, the pack's, and the checkout's"
	);
	file.purge(&mut devices, laptop, 3).expect("purges");
	let left: Vec<usize> = all().into_iter().filter(|version| *version != 3).collect();
	assert_eq!(file.held_on(&devices, laptop), left);
	devices.sync(0, laptop);
	assert_eq!(file.held_on(&devices, 0), left);
	// The laptop put them into another, which the NAS took.
	for device in [0, laptop] {
		assert_eq!(devices.packs_of(device, &file), 1);
		devices.remove(device);
		assert_eq!(devices.blobs(device), 2);
		assert_eq!(file.held_on(&devices, device), left);
	}
	devices.advance(DAY);
	assert_eq!(devices.tend(0), PacksTended::default());
	// All of the file goes, with that pack.
	let (space, at) = (devices.personal(), devices.tick());
	devices.libraries[0]
		.purge(space, file.entity, &CONTENT, None, at, &mut devices.rng)
		.expect("purges");
	devices.sync(0, laptop);
	for device in [0, laptop] {
		assert_eq!(file.held_on(&devices, device), Vec::<usize>::new());
		assert_eq!(devices.blobs(device), 0);
	}
}

#[test]
fn a_purge_of_a_pack_alone_leaves_every_version() {
	let mut devices = Devices::new("packs alone purged", true);
	let file = edited(&mut devices, 0, "alone.bin");
	devices.tend(0);
	devices.remove(0);
	assert_eq!(devices.blobs(0), 2);
	let (space, at) = (devices.personal(), devices.tick());
	devices.libraries[0]
		.purge(space, file.entity, &PACK, None, at, &mut devices.rng)
		.expect("purges");
	assert_eq!(file.held_on(&devices, 0), all());
}

#[test]
fn a_move_and_an_export_leave_packs_behind_and_carry_every_version() {
	let mut devices = Devices::new("packs moved", true);
	let file = edited(&mut devices, 0, "moved.bin");
	devices.tend(0);
	devices.remove(0);
	let exported =
		nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), "packs, out").join("Export");
	let personal = devices.personal();
	let export = devices.libraries[0]
		.export(personal, &exported, ExportKind::Full)
		.expect("exports");
	assert_eq!((export.files, export.missing_files), (VERSIONS, Vec::new()));
	let checked = devices.libraries[0]
		.verify_export(&exported)
		.expect("reads");
	assert_eq!(checked.problems, []);

	let at = devices.tick();
	let library = &mut devices.libraries[0];
	let household = library
		.create_space("Household", at, &mut devices.rng)
		.expect("creates");
	let moved = library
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
		let hash = nibkeep_base::Hash::of(content);
		let read = library
			.file_content(household, &hash, u64::MAX)
			.expect("reads");
		assert_eq!(read.as_ref(), Some(content));
	}
	let shown = library
		.entity(household, moved, this_day())
		.expect("reads")
		.expect("is there");
	assert!((shown.fields.iter()).all(|field| field.field != PACK));
	// What it left goes, with the pack, and counts as the same that moved.
	for left in [file.entity, file.checkout] {
		library
			.purge_behind(personal, left, at + 2, &mut devices.rng)
			.expect("purges");
	}
	assert_eq!(file.held_on(&devices, 0), Vec::<usize>::new());
}

#[test]
fn what_a_move_left_goes_once_a_pack_gives_it_where_it_went() {
	// No archive node: each version needs two copies, on the NAS and the laptop.
	let mut devices = Devices::new("packs of what moved", false);
	let laptop = devices.pair("laptop", None);
	devices.record_endpoints();
	let mut file = File::new(
		&mut devices,
		laptop,
		"moved and packed.bin",
		bytes(1, LENGTH),
	);
	edit(&mut devices, &mut file, 40);
	let shared: usize = file.blobs(&devices, laptop)[..39].iter().sum();
	let (personal, at) = (devices.personal(), devices.tick());
	let household = devices.libraries[laptop]
		.create_space("Household", at, &mut devices.rng)
		.expect("creates");
	let sync = |devices: &mut Devices| {
		devices.advance(ACCOUNTS_AGAIN);
		devices.sync(laptop, 0);
		devices.sync(laptop, 0);
	};
	sync(&mut devices);
	let at = devices.tick();
	devices.libraries[laptop]
		.move_entity(
			personal,
			file.entity,
			household,
			MoveHistory::Bring,
			Behind::Purge,
			MoveSecrets::Bring,
			at,
			&mut devices.rng,
		)
		.expect("moves");
	sync(&mut devices);
	// The NAS packs the old versions there before the laptop's next pass, and lets go of the
	// blobs that the move brought.
	let at = devices.tick();
	let packed = devices.libraries[0]
		.pack_space(household, (&|| at, &|| false), &mut devices.rng)
		.expect("packs")
		.expect("nobody else does");
	let [made] = &packed.made[..] else {
		panic!("the moved file's: {packed:?}");
	};
	// The move states every version in one change, and each is packed after the one before it.
	assert!(made.length < 25_000, "each passage once: {made:?}");
	// The old space still has keys for the blobs that it held whole, so those wait for it.
	assert_eq!(devices.remove(0).packed, made.versions - shared);
	sync(&mut devices);
	let removed = devices.remove(laptop);
	assert!(removed.moves > 0, "{removed:?}");
	assert_eq!(file.held_on(&devices, laptop), Vec::<usize>::new());
	for content in &file.versions {
		let read = devices.libraries[laptop]
			.file_content(household, &Hash::of(content), u64::MAX)
			.expect("reads");
		assert_eq!(read.as_ref(), Some(content));
	}
	sync(&mut devices);
	// The NAS holds the copies that it proved for ten minutes.
	devices.advance(600_000);
	assert_eq!(devices.remove(0).packed, shared);
}

#[test]
fn a_backup_holds_packs_in_place_of_what_they_give() {
	let mut devices = Devices::new("packs backup", true);
	let laptop = devices.pair("laptop", None);
	devices.sync(0, laptop);
	let folder = nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), "packs, backup")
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
	let update = |devices: &mut Devices, device: usize| {
		let at = devices.tick();
		devices.libraries[device]
			.update_backup(&backup, &folder, &|| at, &|| false)
			.expect("updates")
			.expect("not held by another")
	};
	let file = edited(&mut devices, 0, "backed up.bin");
	assert!(update(&mut devices, 0).held > 16);
	devices.tend(0);
	devices.remove(0);
	let written = update(&mut devices, 0).written;
	assert_eq!(written.blobs, 1, "the pack: {written:?}");
	// As small packs are merged, what the pack gives leaves the backup.
	for note in 0..18 {
		devices.add(
			0,
			&format!("note {note}"),
			format!("Note {note}").as_bytes(),
		);
		update(&mut devices, 0);
	}
	let held = update(&mut devices, 0).held;
	assert_eq!(held, 18 + 2, "the notes, the pack and the newest version");
	let taken = update(&mut devices, laptop).taken;
	assert_eq!(taken.blobs, 18 + 2, "{taken:?}");
	assert_eq!(file.held_on(&devices, laptop), all());
	assert_eq!(devices.remove(0).packed, 0, "nothing came back to the NAS");
}

#[test]
fn the_holder_of_the_sync_role_packs_and_removes_what_the_pack_replaces() {
	let mut devices = Devices::new("packs held", true);
	let file = edited(&mut devices, 0, "held.bin");
	let at = devices.tick();
	let closed = devices.libraries.remove(0).close();
	let stop = AtomicBool::new(false);
	let role = Role::take(&closed).expect("takes").expect("free");
	let holding = Holding {
		program: "test",
		network: NetworkOptions {
			discovery: false,
			direct: true,
			port: None,
			accept: true,
		},
		known: Vec::new(),
		quiet: Duration::from_millis(200),
		appear_wait: Duration::from_millis(200),
		check: Pace {
			wait: Duration::from_millis(500),
			..Pace::DEFAULT
		},
		git: None,
		thumbnailer: None,
		stop: &stop,
		now: &|| at,
	};
	let (mut made, mut packed) = (Vec::new(), 0);
	let began = Instant::now();
	let rng = || TestRng::new("the holder's threads");
	hold(&closed, role, &holding, &rng, &mut |held| {
		match held {
			Held::Packed(tended) => made.extend(tended.expect("tends packs").made),
			Held::Removed(pass) => packed += pass.expect("removes").removed.packed,
			_ => {}
		}
		if packed > 0 || began.elapsed() > Duration::from_secs(60) {
			stop.store(true, Ordering::SeqCst);
		}
	})
	.expect("holds");
	assert_eq!(made.len(), 1, "{made:?}");
	assert_eq!(made[0].file, file.entity);
	assert!(packed > 16, "{packed}");
	devices.libraries.push(closed.open().expect("opens"));
	assert_eq!(devices.blobs(0), 2);
	assert_eq!(file.held_on(&devices, 0), all());
}

#[test]
fn a_repair_of_the_log_file_leaves_every_packed_version_readable() {
	let mut devices = Devices::new("packs repaired", false);
	let file = edited(&mut devices, 0, "repaired.bin");
	assert_eq!(devices.tend(0).made.len(), 1);
	devices.remove(0);
	assert_eq!(devices.blobs(0), 2);
	let space = devices.personal();
	// The new log file knows nothing of what was read back.
	devices.libraries[0]
		.repair_space(space, Damage::Log)
		.expect("repairs");
	assert_eq!(file.held_on(&devices, 0), all());
	assert_eq!(devices.tend(0).made, [], "the versions are packed");
	devices.remove(0);
	assert_eq!(devices.blobs(0), 2);
	assert_eq!(file.held_on(&devices, 0), all());
}

/// A file on device 0 that is long and shrinks to little, so that it is often sealed whole.
/// A twelfth of it is new each time: a pack of the old ones is longer than those that every
/// device keeps.
fn long(devices: &mut Devices) -> File {
	let length = 1 << 20;
	let lines = |version: u8| noise(&format!("line {version}"), 64).repeat(length / 12 / 64);
	let first = lines(0).repeat(12);
	let mut file = File::new(devices, 0, "long.txt", first);
	for version in 1..30_u8 {
		let mut content = file.versions.last().expect("has one").clone();
		let new = lines(version);
		let at = usize::from(version % 12) * new.len();
		content[at..at + new.len()].copy_from_slice(&new);
		file.edit(devices, content);
	}
	file
}

/// Flips a bit of a device's copy of the pack, the longest of its small blobs.
fn damage_pack(devices: &Devices, device: usize) {
	let database = replica_folder(&devices.folders[device]).join("blobs.sqlite");
	let database = rusqlite::Connection::open(database).expect("opens");
	let (sealed, mut bytes): (Vec<u8>, Vec<u8>) = database
		.query_row(
			"SELECT sealed, bytes FROM blobs ORDER BY length(bytes) DESC LIMIT 1",
			[],
			|row| Ok((row.get(0)?, row.get(1)?)),
		)
		.expect("reads");
	let middle = bytes.len() / 2;
	bytes[middle] ^= 1;
	database
		.execute(
			"UPDATE blobs SET bytes = ?1 WHERE sealed = ?2",
			rusqlite::params![bytes, sealed],
		)
		.expect("writes");
}

#[test]
fn a_long_pack_stays_on_the_devices_that_keep_every_version() {
	let mut devices = Devices::new("packs long", true);
	let desk = devices.pair("desk", None);
	devices.mark(desk, DeviceRole::Archive, None);
	let laptop = devices.pair("laptop", None);
	let mut file = long(&mut devices);
	let old: Vec<usize> = (0..file.versions.len()).collect();
	devices.sync(0, desk);
	devices.sync(0, laptop);
	assert_eq!(devices.pack(laptop), None, "it keeps only some versions");
	let packed = devices.pack(0).expect("keeps every version");
	assert_eq!(packed.made.len(), 1);
	assert!(packed.made[0].length > 3 << 20, "{packed:?}");
	// The newest version is read from few blobs, which with it give few others.
	let (newest, few) = (devices.blobs(laptop), file.held_on(&devices, laptop));
	assert!(newest < 4 && few.len() < 4, "{newest} {few:?}");
	devices.sync(0, desk);
	devices.sync(0, laptop);
	for device in [0, desk] {
		devices.tend(device);
		devices.remove(device);
		assert_eq!(devices.blobs(device), newest + 1, "on {device}");
		assert_eq!(file.held_on(&devices, device), old, "on {device}");
	}
	devices.tend(laptop);
	assert_eq!(file.held_on(&devices, laptop), few);
	assert_eq!(devices.blobs(laptop), newest);

	// A copy of the pack that is found damaged comes again.
	damage_pack(&devices, desk);
	let at = devices.tick();
	let report = devices.libraries[desk].verify(at).expect("reads");
	assert_eq!(report.problems(), 1);
	assert_eq!(file.held_on(&devices, desk), few);
	devices.sync(desk, 0);
	assert_eq!(file.held_on(&devices, desk), old);

	// An old version that is made current again is there for a device without the pack.
	let again = file.versions[2].clone();
	file.edit(&mut devices, again);
	devices.sync(0, laptop);
	let held = file.held_on(&devices, laptop);
	assert!(held.contains(&2) && held.contains(&old.len()), "{held:?}");
}

#[test]
fn a_version_made_offline_on_what_was_packed_meanwhile_opens_everywhere() {
	let mut devices = Devices::new("packs apart", true);
	let laptop = devices.pair("laptop", None);
	let phone = devices.pair("phone", None);
	let mut file = edited(&mut devices, 0, "apart.bin");
	devices.sync(0, laptop);
	// The laptop goes offline, and edits its copy of the newest version, which is read from a
	// blob that the NAS packs meanwhile, once later versions need it no more.
	let (space, at) = (devices.personal(), devices.tick());
	let out = nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), "packs apart, out");
	let copy = devices.libraries[laptop]
		.checkout(space, file.entity, &out, at, &mut devices.rng)
		.expect("checks out");
	let mut apart = file.versions.last().expect("has one").clone();
	apart.extend(noise("made offline", 40));
	std::fs::write(&copy.path, &apart).expect("edits");
	let at = devices.tick();
	devices.libraries[laptop]
		.record_edits(space, copy.checkout, false, at, &mut devices.rng)
		.expect("records");
	edit(&mut devices, &mut file, VERSIONS + 30);
	assert_eq!(devices.tend(0).made.len(), 1);
	devices.remove(0);
	let versions: Vec<usize> = (0..file.versions.len()).collect();
	for _ in 0..2 {
		devices.sync(0, laptop);
		devices.sync(0, phone);
	}
	assert_eq!(file.held_on(&devices, 0), versions);
	for device in [0, laptop, phone] {
		devices.tend(device);
		devices.remove(device);
		assert!(devices.holds(device, &Hash::of(&apart)), "on {device}");
		assert!(devices.blobs(device) < 8, "on {device}");
	}
	assert_eq!(file.held_on(&devices, 0), versions);
}
