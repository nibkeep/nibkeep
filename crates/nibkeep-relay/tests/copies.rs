//! What makes a mailbox a copy that counts: the inventory of the files that it keeps for
//! good, the proofs that it has them, the check that reads them again every 4 weeks, and a
//! database of an earlier relay, which this one brings to its own version.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::time::Duration;

use nibkeep_base::Hash;
use nibkeep_relay::mailbox::{BLOBS, Checked, DATABASE, MailboxError, PRESENT, Settings};
use nibkeep_relay::testing::{FakeBucket, mailboxes};
use nibkeep_sync::mailbox::{Inventory, Mailboxes as _, Order, Plan};
use nibkeep_sync::{Challenge, Range};
use nibkeep_testkit::millis_at;

use crate::folder;
use crate::store::World;

/// A day, in milliseconds.
const DAY: u64 = 86_400_000;

impl World {
	fn inventory(&mut self) -> Inventory {
		let caller = self.caller();
		let inventory = self.store.inventory(&caller, self.space, None);
		inventory.expect("lists")
	}

	fn listed(&mut self) -> Vec<Hash> {
		let inventory = self.inventory();
		inventory.blobs.iter().map(|(sealed, _)| *sealed).collect()
	}

	/// Whether the mailbox proves that it has `bytes`, by a fresh challenge.
	fn proves(&mut self, bytes: &[u8]) -> bool {
		let sealed = Hash::of(bytes);
		let challenge = Challenge::random(sealed, bytes.len() as u64, &mut self.rng);
		let expected = challenge.answer_from(bytes);
		let answers = self.prove(&[challenge]);
		assert!(answers[0].is_none() || answers[0] == expected);
		answers[0].is_some()
	}

	fn prove(&mut self, challenges: &[Challenge]) -> Vec<Option<[u8; 32]>> {
		let caller = self.caller();
		(self.store.prove(&caller, self.space, challenges)).expect("answers")
	}

	fn order(&mut self, order: &Order) -> u64 {
		let caller = self.caller();
		let number = self.store.order(&caller, order).expect("orders");
		number.expect("takes").expect("a number")
	}

	fn cancel(&mut self, number: u64) {
		let caller = self.caller();
		(self.store.cancel(&caller, number).expect("cancels")).expect("takes");
	}

	/// Checks the files without a rest.
	fn check(&self) -> Checked {
		self.store.check_blobs(true, &|_| false).expect("checks")
	}
}

fn sorted(hashes: &[Hash]) -> Vec<Hash> {
	let sorted: BTreeSet<Hash> = hashes.iter().copied().collect();
	sorted.into_iter().collect()
}

#[test]
fn an_inventory_lists_the_kept_files_that_stay() {
	let mut world = World::new("copies-inventory");
	let (one, one_hash) = world.blob(3_000);
	let (two, two_hash) = world.blob(20_000);
	let (temporary, temporary_hash) = world.blob(2_000);
	assert!(world.upload(&one, one_hash, true));
	world.store.move_to_bucket(&|| false).expect("moves");
	assert!(world.upload(&two, two_hash, true));
	assert!(world.upload(&temporary, temporary_hash, false));
	let now = world.clock.now();
	let both = sorted(&[one_hash, two_hash]);
	let inventory = world.inventory();
	assert_eq!((inventory.damaged, inventory.unrepaired), (0, 0));
	assert_eq!(world.listed(), both);
	assert!(inventory.blobs.iter().all(|(_, checked)| *checked == now));
	// Those after one, for the next part.
	let caller = world.caller();
	let rest = (world.store).inventory(&caller, world.space, Some(&both[0]));
	assert_eq!(rest.expect("lists").blobs, [(both[1], now)]);
	// It proves those in its bucket and in its folder, and no temporary one.
	assert!(world.proves(&one) && world.proves(&two));
	assert!(!world.proves(&temporary));
	// One that an order releases is not one to count on, also while the order is stopped.
	let space = world.space;
	let release = Order::Release {
		log: space,
		blobs: vec![one_hash],
	};
	let number = world.order(&release);
	assert_eq!(world.listed(), [two_hash]);
	(world.store.object(&caller, number).expect("objects")).expect("takes");
	assert_eq!(world.listed(), [two_hash]);
	assert!(!world.proves(&one));
	world.cancel(number);
	assert_eq!(world.listed(), both);
	// Nor what an order hides.
	for order in [Order::RemoveLog { log: space }, Order::Close] {
		let number = world.order(&order);
		assert_eq!(world.inventory(), Inventory::default());
		assert!(!world.proves(&one) && !world.proves(&two));
		world.cancel(number);
		assert_eq!(world.listed(), both);
	}
	// A temporary file that is kept from now on counts from now on.
	assert!(world.upload(&temporary, temporary_hash, true));
	assert!(world.listed().contains(&temporary_hash) && world.proves(&temporary));
}

#[test]
fn a_mailbox_whose_plan_ended_or_keeps_nothing_counts_nothing() {
	let mut world = World::new("copies-plans");
	let (bytes, sealed) = world.blob(3_000);
	assert!(world.upload(&bytes, sealed, true));
	let plan = world.token.plan;
	let ended = Plan {
		ends: Some(world.clock.now()),
		..plan
	};
	let nothing = Plan {
		storage: None,
		..plan
	};
	for none in [ended, nothing] {
		assert!(world.store.set_plan(world.mailbox, &none).expect("sets"));
		assert_eq!(world.inventory(), Inventory::default());
		assert!(!world.proves(&bytes));
		// The devices still take what it holds.
		assert!(world.download(&sealed).expect("reads").is_some());
		assert!(world.store.set_plan(world.mailbox, &plan).expect("sets"));
		assert_eq!(world.listed(), [sealed]);
	}
}

#[test]
fn a_relay_without_a_wait_time_counts_nothing() {
	let mut world = World::new("copies-no-wait");
	let (bytes, sealed) = world.blob(3_000);
	assert!(world.upload(&bytes, sealed, true));
	let settings = Settings {
		wait: 0,
		..Settings::default()
	};
	world.store = mailboxes(&world.folder, settings, &world.clock).expect("opens");
	assert_eq!(world.inventory(), Inventory::default());
	assert!(!world.proves(&bytes));
	// An owner device set a longer one for its mailbox.
	let caller = world.caller();
	(world.store.set_wait(&caller, 30).expect("sets")).expect("takes");
	assert_eq!(world.listed(), [sealed]);
	assert!(world.proves(&bytes));
}

#[test]
fn a_challenge_of_what_the_mailbox_does_not_hold_gets_no_answer() {
	let mut world = World::new("copies-challenges");
	let (bytes, sealed) = world.blob(100_000);
	assert!(world.upload(&bytes, sealed, true));
	let fair = Challenge::random(sealed, bytes.len() as u64, &mut world.rng);
	let past_its_end = Challenge {
		ranges: vec![Range {
			offset: 99_999,
			len: 2,
		}],
		..fair.clone()
	};
	let plain = Challenge {
		plain: true,
		..fair.clone()
	};
	let other = Challenge {
		sealed: Hash::of(b"other"),
		..fair.clone()
	};
	let at_the_last = Challenge {
		ranges: vec![Range {
			offset: u64::MAX - 1,
			len: 1,
		}],
		..fair.clone()
	};
	let expected = fair.answer_from(&bytes);
	let answers = world.prove(&[past_its_end, fair, plain, other, at_the_last]);
	assert_eq!(answers, [None, expected, None, None, None]);
	// A file that went proves nothing, and is asked for again.
	std::fs::remove_file(world.file(&sealed)).expect("deletes");
	assert!(!world.proves(&bytes));
	assert_eq!(world.wanted(), [sealed]);
	assert_eq!(world.inventory().unrepaired, 1);
}

#[test]
fn a_check_finds_damage_on_the_disk_and_in_the_bucket() {
	let mut world = World::new("copies-check");
	let (in_bucket, in_bucket_hash) = world.blob(30_000);
	let (good, good_hash) = world.blob(20_000);
	assert!(world.upload(&in_bucket, in_bucket_hash, true));
	assert!(world.upload(&good, good_hash, true));
	world.store.move_to_bucket(&|| false).expect("moves");
	let (on_disk, on_disk_hash) = world.blob(10_000);
	let (cut, cut_hash) = world.blob(10_000);
	assert!(world.upload(&on_disk, on_disk_hash, true));
	assert!(world.upload(&cut, cut_hash, true));
	assert_eq!(world.check(), Checked::default(), "nothing is due yet");
	// A bit changes on the disk, one file is cut short, and an object changes.
	let mut changed = on_disk.clone();
	changed[7_777] ^= 1;
	std::fs::write(world.file(&on_disk_hash), &changed).expect("writes");
	std::fs::write(world.file(&cut_hash), &cut[..9_000]).expect("writes");
	let object = (world.bucket.objects().into_iter())
		.find(|(_, bytes)| *bytes == in_bucket)
		.expect("there")
		.0;
	let mut changed = in_bucket.clone();
	changed[1] ^= 1;
	let client = world.bucket.client().expect("a client");
	client.put(&object, changed).expect("puts");
	world.clock.advance(28 * DAY);
	let checked = world.check();
	assert_eq!((checked.intact, checked.damaged, checked.unread), (1, 3, 0));
	// Each damaged one was read twice, and the good one once.
	assert_eq!(checked.bytes, 2 * (30_000 + 10_000 + 9_000) + 20_000);
	let now = world.clock.now();
	let inventory = world.inventory();
	assert_eq!((inventory.damaged, inventory.unrepaired), (3, 3));
	assert_eq!(inventory.blobs, [(good_hash, now)]);
	let damaged = sorted(&[in_bucket_hash, on_disk_hash, cut_hash]);
	assert_eq!(sorted(&world.wanted()), damaged);
	world.assert_counted();
	world.deleted_all();
	assert_eq!(world.check(), Checked::default(), "all was checked");
	// They come again, and the damage is told for 4 weeks.
	assert!(world.upload(&on_disk, on_disk_hash, true));
	assert!(world.upload(&cut, cut_hash, true));
	let inventory = world.inventory();
	assert_eq!((inventory.damaged, inventory.unrepaired), (3, 1));
	world.clock.advance(28 * DAY);
	world.store.tick(world.clock.now()).expect("ticks");
	let inventory = world.inventory();
	assert_eq!((inventory.damaged, inventory.unrepaired), (0, 0));
	assert_eq!(world.check().intact, 3);
}

#[test]
fn damage_to_a_blob_that_is_to_go_is_not_one_to_repair() {
	let mut world = World::new("copies-damage-released");
	let (bytes, sealed) = world.blob(10_000);
	assert!(world.upload(&bytes, sealed, true));
	std::fs::remove_file(world.file(&sealed)).expect("deletes");
	world.clock.advance(28 * DAY);
	assert_eq!(world.check().damaged, 1);
	assert_eq!(world.inventory().unrepaired, 1);
	// The log is emptied with its damage, as its plan keeps nothing.
	let plan = Plan {
		storage: None,
		..world.token.plan
	};
	assert!(world.store.set_plan(world.mailbox, &plan).expect("sets"));
	world.clock.advance(30 * DAY);
	world.store.tick(world.clock.now()).expect("ticks");
	assert!(
		world
			.store
			.set_plan(world.mailbox, &world.token.plan)
			.expect("sets")
	);
	assert_eq!(world.inventory(), Inventory::default());
}

#[test]
fn a_check_leaves_what_it_may_not_or_cannot_read() {
	let mut world = World::new("copies-check-failures");
	let (in_bucket, in_bucket_hash) = world.blob(30_000);
	assert!(world.upload(&in_bucket, in_bucket_hash, true));
	world.store.move_to_bucket(&|| false).expect("moves");
	let (on_disk, on_disk_hash) = world.blob(10_000);
	assert!(world.upload(&on_disk, on_disk_hash, true));
	world.clock.advance(28 * DAY);
	// An operator who turned it off for the bucket pays for no read.
	let reads = world.bucket.requests("GET");
	let checked = (world.store.check_blobs(false, &|_| false)).expect("checks");
	assert_eq!((checked.intact, checked.damaged), (1, 0));
	assert_eq!(world.bucket.requests("GET"), reads);
	// A bucket that fails, or is another, drops nothing, and holds up no file of the folder.
	let (more, more_hash) = world.blob(10_000);
	assert!(world.upload(&more, more_hash, true));
	let now = world.clock.now();
	world.clock.advance(28 * DAY);
	world.bucket.set_failing(true);
	let checked = world.check();
	assert_eq!((checked.intact, checked.damaged), (2, 0));
	assert!(checked.bucket.is_some());
	// Nor do proofs of files of the folder wait for it.
	let challenge = Challenge::random(in_bucket_hash, 30_000, &mut world.rng);
	let other = Challenge::random(more_hash, 10_000, &mut world.rng);
	let expected = other.answer_from(&more);
	assert_eq!(world.prove(&[challenge, other]), [None, expected]);
	world.bucket.set_failing(false);
	let other = FakeBucket::start().expect("a bucket");
	let store = mailboxes(&world.folder, Settings::default(), &world.clock).expect("opens");
	(store.use_bucket(other.client().expect("a client"))).expect("takes it");
	let checked = store.check_blobs(true, &|_| false).expect("checks");
	assert_eq!((checked.intact, checked.damaged), (0, 0));
	assert!(checked.bucket.is_some());
	let inventory = world.inventory();
	assert_eq!(inventory.blobs.len(), 3);
	assert!(
		(inventory.blobs.iter())
			.all(|(sealed, checked)| (*checked > now) == (*sealed != in_bucket_hash))
	);
	let checked = world.check();
	assert_eq!((checked.intact, checked.bucket), (1, None));
}

#[test]
fn a_bucket_that_lost_one_object_is_checked_for_the_others() {
	let mut world = World::new("copies-check-lost-objects");
	let blobs: Vec<_> = (0..3).map(|n| world.blob(10_000 + n)).collect();
	for (bytes, sealed) in &blobs {
		assert!(world.upload(bytes, *sealed, true));
	}
	world.store.move_to_bucket(&|| false).expect("moves");
	let client = world.bucket.client().expect("a client");
	let of = |world: &World, bytes: &[u8]| {
		(world.bucket.objects().into_iter())
			.find(|(_, held)| *held == bytes)
			.expect("there")
			.0
	};
	// One went, and one is cut short.
	client.delete(&of(&world, &blobs[0].0)).expect("deletes");
	let cut = of(&world, &blobs[1].0);
	client
		.put(&cut, blobs[1].0[..9_000].to_vec())
		.expect("puts");
	world.clock.advance(28 * DAY);
	let checked = world.check();
	assert_eq!((checked.intact, checked.damaged, checked.unread), (1, 2, 0));
	assert_eq!(checked.bucket, None);
	assert_eq!(world.listed(), [blobs[2].1]);
	assert_eq!(sorted(&world.wanted()), sorted(&[blobs[0].1, blobs[1].1]));
}

#[test]
fn a_bucket_that_stops_answering_holds_up_no_other_file() {
	let mut world = World::new("copies-check-bucket-stops");
	for n in 0..5 {
		let (bytes, sealed) = world.blob(10_000 + n);
		assert!(world.upload(&bytes, sealed, true));
	}
	world.store.move_to_bucket(&|| false).expect("moves");
	for n in 0..3 {
		let (bytes, sealed) = world.blob(20_000 + n);
		assert!(world.upload(&bytes, sealed, true));
	}
	world.clock.advance(28 * DAY);
	// It fails once the check read one object.
	let before = world.bucket.requests("GET");
	let stop = |_| {
		if world.bucket.requests("GET") > before {
			world.bucket.set_failing(true);
		}
		false
	};
	let checked = world.store.check_blobs(true, &stop).expect("checks");
	assert_eq!((checked.intact, checked.damaged, checked.unread), (4, 0, 1));
	assert!(checked.bucket.is_some());
	assert_eq!(world.listed().len(), 8);
}

#[test]
fn a_bucket_that_lost_every_object_while_the_relay_runs_loses_no_file() {
	let mut world = World::new("copies-check-bucket-empty");
	let blobs: Vec<_> = (0..3).map(|n| world.blob(10_000 + n)).collect();
	for (bytes, sealed) in &blobs {
		assert!(world.upload(bytes, *sealed, true));
	}
	world.store.move_to_bucket(&|| false).expect("moves");
	world.clock.advance(28 * DAY);
	let client = world.bucket.client().expect("a client");
	let before = world.bucket.requests("GET");
	let emptied = Cell::new(false);
	// They go once the check read one of them.
	let stop = |_| {
		if world.bucket.requests("GET") > before && !emptied.replace(true) {
			for (object, _) in world.bucket.objects() {
				client.delete(&object).expect("deletes");
			}
		}
		false
	};
	let checked = world.store.check_blobs(true, &stop).expect("checks");
	assert_eq!((checked.intact, checked.damaged), (1, 0));
	assert!(checked.bucket.is_some());
	assert!(blobs.iter().all(|(bytes, _)| !world.proves(bytes)));
	assert_eq!(world.listed().len(), 3);
}

#[test]
fn a_bucket_that_fails_for_one_object_is_checked_for_the_others() {
	let mut world = World::new("copies-check-bucket-one-fails");
	let blobs: Vec<_> = (0..3).map(|n| world.blob(10_000 + n)).collect();
	for (bytes, sealed) in &blobs {
		assert!(world.upload(bytes, *sealed, true));
	}
	world.store.move_to_bucket(&|| false).expect("moves");
	// The first that the relay looks for, whichever that is.
	let first = world.bucket.objects().into_iter().next().expect("there");
	world.bucket.set_failing_for(Some(&first.0));
	world.clock.advance(28 * DAY);
	assert!(world.store.bucket_holds_its_objects().expect("checks"));
	let checked = world.check();
	assert_eq!((checked.intact, checked.damaged, checked.unread), (2, 0, 1));
	assert_eq!(checked.bucket, None);
	assert_eq!(world.listed().len(), 3);
}

#[test]
fn no_file_is_lost_while_their_folder_is_not_mounted() {
	let mut world = World::new("copies-check-not-mounted");
	let (bytes, sealed) = world.blob(10_000);
	let (moved, moved_hash) = world.blob(11_000);
	assert!(world.upload(&moved, moved_hash, true));
	world.store.move_to_bucket(&|| false).expect("moves");
	assert!(world.upload(&bytes, sealed, true));
	// The relay starts with an empty folder in its place.
	let (folder, aside) = (world.folder.join(BLOBS), world.folder.join("aside"));
	std::fs::rename(&folder, &aside).expect("moves");
	let open = |world: &World| mailboxes(&world.folder, Settings::default(), &world.clock);
	world.store = open(&world).expect("opens");
	world
		.store
		.use_bucket(world.bucket.client().expect("a client"))
		.expect("gives");
	world.clock.advance(28 * DAY);
	// Neither a proof, nor an upload that makes the log's folder again, nor the check loses it,
	// and the files in the bucket are checked all the same.
	assert!(!world.proves(&bytes));
	let (new, new_hash) = world.blob(12_000);
	assert!(world.upload(&new, new_hash, true));
	let checked = world.check();
	assert_eq!((checked.intact, checked.damaged, checked.unread), (1, 0, 0));
	assert!(checked.folder.expect("says why").contains(PRESENT));
	assert_eq!(world.listed().len(), 3);
	assert_eq!(world.wanted(), []);
	// Mounted again, while the relay runs, it is there; what came meanwhile is not.
	std::fs::remove_dir_all(&folder).expect("deletes");
	std::fs::rename(&aside, &folder).expect("moves back");
	assert!(world.proves(&bytes));
	assert_eq!(world.check().folder, None);
	assert!(!world.proves(&new));
	assert_eq!(world.wanted(), [new_hash]);
	// Lost for good, as its operator says by the file.
	std::fs::remove_dir_all(&folder).expect("deletes");
	std::fs::create_dir(&folder).expect("makes");
	world.clock.advance(28 * DAY);
	assert_eq!(world.check().damaged, 0);
	std::fs::write(folder.join(PRESENT), "").expect("writes");
	assert_eq!(world.check().damaged, 1);
	assert_eq!(sorted(&world.wanted()), sorted(&[new_hash, sealed]));
}

#[test]
fn a_folder_from_before_the_mark_gets_it_if_it_holds_what_it_is_to_hold() {
	let mut world = World::new("copies-mark");
	let (bytes, sealed) = world.blob(10_000);
	assert!(world.upload(&bytes, sealed, true));
	let (folder, aside) = (world.folder.join(BLOBS), world.folder.join("aside"));
	std::fs::remove_file(folder.join(PRESENT)).expect("deletes");
	let db = rusqlite::Connection::open(world.folder.join(DATABASE)).expect("opens");
	db.execute_batch("DELETE FROM marked; UPDATE blobs SET checked = 0;")
		.expect("writes");
	std::fs::rename(&folder, &aside).expect("moves");
	let open = |world: &World| mailboxes(&world.folder, Settings::default(), &world.clock);
	world.store = open(&world).expect("opens");
	world.clock.advance(28 * DAY);
	assert!(world.check().folder.is_some());
	// A file that came since does not make the folder the right one.
	let (new, new_hash) = world.blob(12_000);
	assert!(world.upload(&new, new_hash, true));
	let checked = world.check();
	assert_eq!((checked.damaged, checked.folder.is_some()), (0, true));
	assert!(!folder.join(PRESENT).exists());
	std::fs::remove_dir_all(&folder).expect("deletes");
	std::fs::rename(&aside, &folder).expect("moves back");
	let checked = world.check();
	assert_eq!((checked.intact, checked.folder), (1, None));
	assert!(folder.join(PRESENT).exists());
}

/// A file whose disk fails to read it, as `/proc/self/mem` fails at its start, where nothing is.
#[cfg(target_os = "linux")]
#[test]
fn a_file_is_lost_once_its_disk_failed_to_read_it_three_times() {
	let mut world = World::new("copies-check-disk-fails");
	let (bytes, sealed) = world.blob(10_000);
	assert!(world.upload(&bytes, sealed, true));
	let file = world.file(&sealed);
	std::fs::remove_file(&file).expect("deletes");
	world.clock.advance(28 * DAY);
	// What does not read for another reason, as a folder, is never lost.
	std::fs::create_dir(&file).expect("makes");
	for _ in 0..4 {
		let checked = world.check();
		assert_eq!((checked.damaged, checked.unread), (0, 1), "{checked:?}");
		assert_eq!(world.check().unread, 0, "not at once again");
		world.clock.advance(DAY);
	}
	std::fs::remove_dir(&file).expect("deletes");
	std::os::unix::fs::symlink("/proc/self/mem", &file).expect("links");
	for (damaged, unread) in [(0, 1), (0, 1), (1, 0)] {
		assert_eq!(world.listed().len(), 1);
		let checked = world.check();
		assert_eq!(
			(checked.damaged, checked.unread),
			(damaged, unread),
			"{checked:?}"
		);
		world.clock.advance(DAY);
	}
	assert_eq!(world.listed(), []);
	assert_eq!(world.wanted(), [sealed]);
}

#[test]
fn a_check_rests_longer_than_it_reads_and_stops_when_told() {
	let mut world = World::new("copies-check-rests");
	let blobs: Vec<_> = (0..3).map(|_| world.blob(9 << 20)).collect();
	for (bytes, sealed) in &blobs {
		assert!(world.upload(bytes, *sealed, true));
	}
	world.clock.advance(28 * DAY);
	// It asks before each blob, and rests after each 4 MiB and at the blob's end.
	let asked = Cell::new(0);
	let rested = Cell::new(Duration::ZERO);
	let began = std::time::Instant::now();
	let stop = |wait: Duration| {
		asked.set(asked.get() + 1);
		rested.set(rested.get() + wait);
		asked.get() == 6
	};
	let checked = world.store.check_blobs(true, &stop).expect("checks");
	assert_eq!(asked.get(), 6);
	assert!(rested.get() > Duration::ZERO && rested.get() <= 4 * began.elapsed());
	assert_eq!((checked.intact, checked.damaged), (1, 0));
	assert!(checked.bytes < (9 << 20) + (5 << 20));
	// The next goes on with those left.
	assert_eq!(world.check().intact, 2);
}

#[test]
fn a_database_of_version_6_is_brought_to_this_version() {
	let name = "copies-version-6";
	let old = folder(name);
	let now = millis_at("2027-01-15", 12, 0);
	{
		let db = rusqlite::Connection::open(old.join(DATABASE)).expect("opens");
		db.execute_batch(include_str!("data/mailboxes-6.sql"))
			.expect("makes the tables");
		db.pragma_update(None, "user_version", 6).expect("writes");
		db.execute_batch(
			"INSERT INTO logs (id, mailbox, log, first) VALUES (1, x'01', x'02', x'03');
			INSERT INTO blobs (log, sealed, size, kept, came, written, whole, touched)
				VALUES (1, x'04', 5, 1, 6, 5, 1, 6);",
		)
		.expect("writes");
	}
	let clock = nibkeep_relay::testing::TestClock::at(now);
	drop(mailboxes(&old, Settings::default(), &clock).expect("opens"));
	let new = folder("copies-version-new");
	drop(mailboxes(&new, Settings::default(), &clock).expect("opens"));
	// The same tables and indexes as those of a new database, column by column.
	let shape = |folder: &std::path::Path| {
		let db = rusqlite::Connection::open(folder.join(DATABASE)).expect("opens");
		let version: i64 = db
			.query_row("PRAGMA user_version", [], |row| row.get(0))
			.expect("reads");
		let mut query = db
			.prepare(
				"SELECT m.type || ' ' || m.name || ' ' || IFNULL(c.name || ' ' || c.type || ' '
					|| c.\"notnull\" || ' ' || IFNULL(c.dflt_value, '-') || ' ' || c.pk, '')
				FROM sqlite_master AS m LEFT JOIN pragma_table_xinfo(m.name) AS c
				ORDER BY m.type, m.name, c.cid",
			)
			.expect("prepares");
		let rows = query
			.query_map([], |row| row.get::<_, String>(0))
			.expect("reads");
		(version, rows.collect::<Result<Vec<_>, _>>().expect("reads"))
	};
	assert_eq!(shape(&old), shape(&new));
	// What came before was never checked, so the check begins with it.
	let db = rusqlite::Connection::open(old.join(DATABASE)).expect("opens");
	let checked: u64 = db
		.query_row("SELECT checked FROM blobs", [], |row| row.get(0))
		.expect("reads");
	assert_eq!(checked, 0);
	db.pragma_update(None, "user_version", 5).expect("writes");
	drop(db);
	assert!(matches!(
		mailboxes(&old, Settings::default(), &clock),
		Err(MailboxError::Version(5))
	));
}

/// A measurement for the technical design (section 10.9): what an owner device that asks what
/// the mailbox keeps of a log costs the relay, for 50,000 small files, with a pass of the
/// monthly check and the hour's look for one, which finds nothing to read. Run it by hand, in
/// release:
/// `cargo test --release -p nibkeep-relay --features testing --test tests -- --ignored --nocapture what_a_listing`.
#[test]
#[ignore = "a measurement, run by hand in release"]
fn what_a_listing_a_proof_and_a_check_of_many_files_cost() {
	const FILES: usize = 50_000;
	let median = |mut times: Vec<Duration>| {
		times.sort_unstable();
		times[times.len() / 2]
	};
	let mut world = World::new("copies-measure");
	let mut last = Vec::new();
	let filling = std::time::Instant::now();
	for _ in 0..FILES {
		let (bytes, sealed) = world.blob(4_000);
		assert!(world.upload(&bytes, sealed, true));
		last = bytes;
	}
	eprintln!("{FILES} files taken in {:?}", filling.elapsed());
	let caller = world.caller();
	let listing = (0..11).map(|_| {
		let began = std::time::Instant::now();
		let (mut after, mut listed) = (None, 0);
		loop {
			let page =
				(world.store.inventory(&caller, world.space, after.as_ref())).expect("lists");
			listed += page.blobs.len();
			let Some((sealed, _)) = page.blobs.last() else {
				break;
			};
			after = Some(*sealed);
		}
		assert_eq!(listed, FILES);
		began.elapsed()
	});
	eprintln!("all of them listed in {:?}", median(listing.collect()));
	let proving = (0..101).map(|_| {
		let began = std::time::Instant::now();
		assert!(world.proves(&last));
		began.elapsed()
	});
	eprintln!("one proven in {:?}", median(proving.collect()));
	let began = std::time::Instant::now();
	assert_eq!(world.check().intact, 0);
	eprintln!("a check with none to read in {:?}", began.elapsed());
	world.clock.advance(28 * DAY);
	let began = std::time::Instant::now();
	eprintln!("{:?}", world.check());
	eprintln!(
		"a check of all of them, without its rests, in {:?}",
		began.elapsed()
	);
}
