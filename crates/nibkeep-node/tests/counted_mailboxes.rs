//! A mailbox as a counted copy ([policies, sections 5 and 7]): once its person marks it as kept
//! away from home, the files that it keeps for good count as copies, as its owner devices'
//! accounts of it say; and one may stand for a copy that a device removes, once the relay has
//! proven it, with others. The mailbox is the relay's own store, in this process.
//!
//! [policies, sections 5 and 7]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/policies.md#7-removing-copies

use std::path::{Path, PathBuf};

use nibkeep_base::{EntityId, Hash, MailboxId, SpaceId};
use nibkeep_log::{AccountPage, BackupHead, PageBody};
use nibkeep_node::mailbox::{Mailboxes, Plan};
use nibkeep_node::{
	DEFAULT_KEPT, DeviceRole, DropRefusal, FileCopy, Library, MailboxSyncedWith, MemberRole,
	NodeError, Removed, Syncing, Unlocker, UsedMailbox, move_mailbox, open_mailbox,
	remove_with_mailboxes, sync_with_mailboxes,
};
use nibkeep_relay::mailbox::{PRESENT, Settings};
use nibkeep_store::StoredLog;
use nibkeep_sync::Holder as _;
use nibkeep_testkit::TestRng;

use crate::common::devices::{self, ACCOUNTS_AGAIN, Devices, MARKS_STAND, bytes};
use crate::common::in_process::PASSPHRASE;
use crate::common::mailboxes::{DAY, InProcess, Lie, Lying, Relay};
use crate::common::{
	invite_member, now, replica_folder, replica_keys, sync_in_memory, user_library,
};
use crate::mailboxes::sealed_blobs;

const HOUR: u64 = 3_600_000;

const MAILBOX: [u8; 16] = [51; 16];

/// A NAS that is an archive node, a desk and a laptop, each on a disk of its own, with a mailbox
/// of 1 GiB, which hold a file that the policy Critical asks for, and a smaller one.
struct Home {
	devices: Devices,
	relay: Relay,
	relay_folder: PathBuf,
	lying: Lying,
	file: EntityId,
	content: Hash,
}

const NAS: usize = 0;
const DESK: usize = 1;
const LAPTOP: usize = 2;

impl Home {
	fn new(name: &str) -> Self {
		Self::with_critical(name, 90_000)
	}

	/// As [`Home::new`], with the critical file of `size` bytes.
	fn with_critical(name: &str, size: usize) -> Self {
		let mut devices = Devices::new(name, true);
		let folder = nibkeep_testkit::empty_directory(
			env!("CARGO_TARGET_TMPDIR"),
			&format!("{name}, relay"),
		);
		let relay = Relay::open(&folder, Settings::default(), now(), [41; 32]);
		let lying = Lying::new(&relay.store);
		let link = relay.link(relay.token(MailboxId::from_bytes(MAILBOX), 1 << 30));
		let nas = &mut devices.libraries[NAS];
		let connector = InProcess::new(relay.endpoint(), &relay.store, nas.endpoint());
		open_mailbox(nas, &connector, &link, DEFAULT_KEPT, &now, &mut devices.rng).expect("opens");
		assert_eq!(devices.pair("desk", None), DESK);
		assert_eq!(devices.pair("laptop", None), LAPTOP);
		devices.record_endpoints();
		let (file, content) = devices.add(NAS, "critical.bin", &bytes(1, size));
		devices.add(NAS, "small.bin", &bytes(2, 20_000));
		let space = devices.personal();
		let critical = (devices.libraries[NAS].find_policy(space, "Critical")).expect("Critical");
		let at = devices.tick();
		devices.libraries[NAS]
			.set_policy(space, file, Some(critical), at, &mut devices.rng)
			.expect("sets");
		let mut home = Self {
			devices,
			relay,
			relay_folder: folder,
			lying,
			file,
			content,
		};
		home.among_devices();
		home
	}

	/// The devices sync with the NAS, until each knows what the others hold.
	fn among_devices(&mut self) {
		for _ in 0..2 {
			self.devices.advance(ACCOUNTS_AGAIN);
			for device in [DESK, LAPTOP] {
				self.devices.sync(device, NAS);
			}
		}
	}

	fn used(&self) -> UsedMailbox {
		self.used_mailbox(MAILBOX)
	}

	fn used_mailbox(&self, mailbox: [u8; 16]) -> UsedMailbox {
		let used = (self.devices.libraries[NAS].mailboxes_in_use()).expect("reads");
		(used.into_iter())
			.find(|used| used.mailbox == MailboxId::from_bytes(mailbox))
			.expect("used")
	}

	/// Marks the mailbox from the NAS, or takes the mark back.
	fn mark(&mut self, away: bool) {
		self.mark_on(NAS, away);
	}

	fn mark_on(&mut self, device: usize, away: bool) {
		self.mark_one(device, &self.used(), away);
	}

	fn mark_one(&mut self, device: usize, used: &UsedMailbox, away: bool) {
		let at = self.devices.tick();
		self.devices.libraries[device]
			.count_mailbox(used, away, at, &mut self.devices.rng)
			.expect("marks");
	}

	/// Syncs a device with the mailbox as `mailboxes` answer, and with any other of the person's
	/// there; returns what the sync with it did, and how many connections they made.
	fn sync_with<M: Mailboxes + Clone + Send + 'static>(
		&mut self,
		device: usize,
		mailboxes: &M,
	) -> (MailboxSyncedWith, usize) {
		let at = self.devices.tick();
		self.relay.tick(at);
		let library = &mut self.devices.libraries[device];
		let connector = InProcess::new(self.relay.endpoint(), mailboxes, library.endpoint());
		let records = library
			.sync_records(TestRng::new(&format!("records at {at}")))
			.expect("records");
		let rng = &mut self.devices.rng;
		let synced = sync_with_mailboxes(library, &connector, Some(&records), &|| at, rng);
		let mut synced = synced.expect("syncs");
		for other in synced.split_off(1) {
			assert!(other.synced.is_ok(), "{other:?}");
			assert_eq!(other.upkeep.failed, None);
		}
		(synced.remove(0), connector.answered().len())
	}

	/// Syncs a device with the mailbox as it is; returns how many connections it made.
	fn sync(&mut self, device: usize) -> usize {
		let store = self.relay.store.clone();
		let (synced, connections) = self.sync_with(device, &store);
		assert!(synced.synced.is_ok(), "{synced:?}");
		assert_eq!(synced.upkeep.failed, None);
		connections
	}

	/// The mailbox holds all that the NAS does, and the NAS accounts for it, as the others hear.
	fn settle(&mut self) {
		for _ in 0..2 {
			self.sync(NAS);
			self.devices.advance(HOUR);
		}
		self.sync(NAS);
		self.among_devices();
	}

	/// The copies of the critical file as a device knows them.
	fn copies(&self, device: usize) -> Vec<FileCopy> {
		let space = self.devices.personal();
		(self.devices.libraries[device].copies_of(space, self.file, self.devices.at))
			.expect("reads")
	}

	/// The copy in the mailbox, as a device knows it.
	fn in_mailbox(&self, device: usize) -> Option<FileCopy> {
		let mut copies = self.copies(device);
		copies.retain(|copy| !copy.disk.mailboxes.is_empty());
		assert!(copies.len() < 2, "{copies:?}");
		copies.pop()
	}

	/// A pass of removals on a device, which finds the devices `others` on its network, and the
	/// relay as `mailboxes` answer.
	fn remove<M: Mailboxes + Clone + Send + 'static>(
		&mut self,
		device: usize,
		others: &[usize],
		mailboxes: &M,
	) -> (Removed, Vec<Result<(), NodeError>>) {
		self.remove_around(device, others, mailboxes, (|_| {}, |_| {}))
	}

	/// As [`Home::remove`], once `before` ran after the pass was planned, and `after` after the
	/// devices proved their copies.
	fn remove_around<M: Mailboxes + Clone + Send + 'static>(
		&mut self,
		device: usize,
		others: &[usize],
		mailboxes: &M,
		(before, after): (impl FnOnce(&mut Self), impl FnOnce(&mut Self)),
	) -> (Removed, Vec<Result<(), NodeError>>) {
		let found = (others.iter())
			.map(|other| self.devices.libraries[*other].endpoint())
			.collect();
		let mut removals = self.devices.plan_removals_finding(device, &found);
		before(self);
		self.devices.prove(device, &mut removals);
		after(self);
		let at = self.devices.tick();
		self.relay.tick(at);
		let library = &mut self.devices.libraries[device];
		let records = library
			.sync_records(TestRng::new(&format!("records at {at}")))
			.expect("records");
		let connector = InProcess::new(self.relay.endpoint(), mailboxes, library.endpoint());
		let (removed, asked) = remove_with_mailboxes(
			library,
			&connector,
			(removals, &records),
			(&|| at, &|| false),
			&mut self.devices.rng,
		)
		.expect("removes");
		(removed, asked.into_iter().map(|(_, asked)| asked).collect())
	}

	/// The laptop keeps nothing but the smaller file, and its marks stand.
	fn laptop_lets_go(&mut self) {
		self.devices
			.mark(LAPTOP, DeviceRole::Everyday, Some(25_000));
		self.devices.marks_stand(&[LAPTOP]);
		// The checks of 30 days ago count still; the relay's, and the accounts, go on.
		self.settle();
	}
}

/// The files of the blobs that a relay keeps in `folder`.
fn blob_files(folder: &Path) -> Vec<PathBuf> {
	let mut found = Vec::new();
	let mut folders = vec![folder.join("blobs")];
	while let Some(folder) = folders.pop() {
		for entry in std::fs::read_dir(folder).expect("lists") {
			let path = entry.expect("lists").path();
			if path.is_dir() {
				folders.push(path);
			} else if !path.ends_with(PRESENT) {
				found.push(path);
			}
		}
	}
	found
}

/// The ID that pages about a mailbox name (log format, section 11).
fn account_id(used: &UsedMailbox) -> EntityId {
	let material = [used.relay.as_slice(), used.mailbox.as_bytes()].concat();
	let key = blake3::derive_key("nibkeep 2027-01 mailbox account", &material);
	let mut id = [0; 16];
	id.copy_from_slice(&key[..16]);
	id[6] = id[6] & 0x0f | 0x80;
	id[8] = id[8] & 0x3f | 0x80;
	EntityId::from_bytes(id)
}

/// The log of a space that the library in `folder`, which is closed, keeps.
fn stored(folder: &Path, unlocker: &Unlocker<'_>, space: SpaceId) -> StoredLog {
	let (replica, keys) = replica_keys(folder, unlocker, space);
	let path = nibkeep_store::log_path(&replica_folder(folder), space);
	StoredLog::open(&path, space, &keys, &replica.storage, 600_000, []).expect("opens the log")
}

/// The pages about backups and mailboxes that the library in `folder` keeps of a space.
fn account_pages(folder: &Path, unlocker: &Unlocker<'_>, space: SpaceId) -> Vec<Vec<u8>> {
	let stored = stored(folder, unlocker, space);
	let pages = stored.backup_account_pages().expect("reads");
	pages.into_iter().map(|page| page.bytes).collect()
}

#[test]
fn a_mailbox_counts_as_a_copy_once_its_person_marks_it() {
	let mut home = Home::new("counted, marked");
	home.settle();
	assert_eq!(home.in_mailbox(NAS), None);
	// A sync makes one connection: a mailbox that is not marked is not asked what it keeps.
	home.devices.advance(DAY);
	home.sync(NAS);
	home.devices.advance(DAY);
	assert_eq!(home.sync(NAS), 1);

	home.mark(true);
	home.settle();
	for device in [NAS, DESK, LAPTOP] {
		let copy = home.in_mailbox(device).expect("in the mailbox");
		assert!(copy.counts, "{copy:?}");
		assert!(copy.disk.away && !copy.disk.archive && !copy.disk.here);
		assert_eq!(copy.disk.mailboxes[0].host, "127.0.0.1");
		assert_eq!(home.copies(device).len(), 4);
	}
	// Critical asks for a copy away from home, which only the mailbox has; and the mailbox
	// holds every change.
	let (space, at) = (home.devices.personal(), home.devices.at);
	let check = (home.devices.libraries[LAPTOP].check_policies(space, at)).expect("checks");
	assert!(check.files.iter().all(|file| file.away == 1), "{check:?}");
	assert_eq!(check.changes.away, 1, "{:?}", check.changes);

	// The mark taken back, it counts no longer, on any device.
	home.mark(false);
	assert_eq!(home.in_mailbox(NAS), None);
	home.sync(NAS);
	home.among_devices();
	for device in [NAS, DESK, LAPTOP] {
		assert_eq!(home.in_mailbox(device), None, "device {device}");
	}
}

#[test]
fn an_account_of_a_mailbox_is_written_only_when_it_says_something_new() {
	let mut home = Home::new("counted, rarely");
	home.mark(true);
	home.settle();
	let space = home.devices.personal();
	let checked = |home: &Home| home.in_mailbox(NAS).expect("counted").held;
	let first = checked(&home);
	// Within a day of the last look, a sync that moves nothing asks for nothing.
	assert_eq!(home.sync(NAS), 1);
	home.devices.advance(DAY);
	assert_eq!(home.sync(NAS), 2);
	assert_eq!(home.sync(NAS), 1);
	// The relay reads its files anew after 4 weeks; the account tells of it in its own time,
	// while the copies count, and so every device's does, whichever looks.
	for day in 2..60 {
		home.devices.advance(DAY);
		home.relay.clock.set(home.devices.at);
		home.relay
			.store
			.check_blobs(true, &|_| false)
			.expect("checks");
		home.sync(if day % 2 == 0 { NAS } else { DESK });
		if day % 10 == 0 {
			home.among_devices();
		}
		let copy = home.in_mailbox(NAS).expect("counted");
		assert!(copy.counts, "day {day}: {copy:?}");
		if day < 40 {
			assert_eq!(copy.held, first, "day {day}");
		}
	}
	assert_ne!(checked(&home), first);
	// A new file is told of an hour after the last look, in the syncs after it came.
	home.devices.advance(DAY);
	home.sync(NAS);
	let (file, _) = home.devices.add(NAS, "more.bin", &bytes(3, 5_000));
	home.sync(NAS);
	home.devices.advance(HOUR);
	home.sync(NAS);
	let copies = home.devices.libraries[NAS]
		.copies_of(space, file, home.devices.at)
		.expect("reads");
	assert!(copies.iter().any(|copy| !copy.disk.mailboxes.is_empty()));
}

#[test]
fn a_mailbox_that_lost_a_file_or_whose_plan_ended_counts_for_less() {
	let mut home = Home::new("counted, lost");
	home.mark(true);
	home.settle();
	// The relay finds a file gone from its disk, as it reads what it keeps every 4 weeks.
	let blobs = blob_files(&home.relay_folder);
	for path in blobs {
		std::fs::remove_file(path).expect("removes");
	}
	home.devices.advance(28 * DAY);
	home.relay.clock.set(home.devices.at);
	let checked = home
		.relay
		.store
		.check_blobs(true, &|_| false)
		.expect("checks");
	assert!(checked.damaged >= 2, "{checked:?}");
	// The next sync of a device brings them again, and the account tells of both.
	home.settle();
	let copy = home.in_mailbox(NAS).expect("again");
	assert_eq!(copy.disk.damaged, checked.damaged as u64);
	assert_eq!(copy.disk.unrepaired, 0);

	// A plan that ended keeps nothing for long, and counts as no copy.
	let used = home.used();
	let store = home.relay.store.clone();
	let listed = |home: &mut Home, after: u64, connections: usize| {
		home.devices.advance(after);
		assert_eq!(home.sync(NAS), connections);
		// Nor does it count for the space's changes, all of which it held.
		let space = home.devices.personal();
		let checked = home.devices.libraries[NAS].check_policies(space, home.devices.at);
		let away = checked.expect("checks").changes.away;
		assert_eq!(away > 0, home.in_mailbox(NAS).is_some());
		away > 0
	};
	assert!(listed(&mut home, DAY, 2));
	let plan = store.plan(used.mailbox).expect("reads").expect("a plan");
	let ended = Plan {
		ends: Some(home.devices.at),
		..plan
	};
	store.set_plan(used.mailbox, &ended).expect("sets");
	// So soon after the last look, the account says so at the next sync, which asks nothing for
	// it; and it is not written again.
	let pages = |home: &mut Home| {
		let (space, mut pages) = (home.devices.personal(), Vec::new());
		home.devices.while_closed(NAS, |folder, unlocker, _| {
			pages = account_pages(folder, unlocker, space);
		});
		pages
	};
	assert!(!listed(&mut home, 0, 1));
	let written = pages(&mut home);
	assert!(!listed(&mut home, DAY, 1));
	assert_eq!(pages(&mut home), written);
	// Renewed soon after, it counts again an hour after the last look, not a day.
	store.set_plan(used.mailbox, &plan).expect("sets");
	assert!(listed(&mut home, 0, 2));
	store.set_plan(used.mailbox, &ended).expect("sets");
	assert!(!listed(&mut home, 0, 1));
	store.set_plan(used.mailbox, &plan).expect("sets");
	assert!(listed(&mut home, HOUR, 2));

	// So on a device that hears from another that the plan ended, and sees it renewed.
	home.devices.advance(DAY);
	assert_eq!(home.sync(DESK), 2);
	home.devices.advance(HOUR);
	assert_eq!(home.sync(DESK), 1);
	store.set_plan(used.mailbox, &ended).expect("sets");
	assert!(!listed(&mut home, 0, 1));
	home.among_devices();
	assert_eq!(home.in_mailbox(DESK), None);
	store.set_plan(used.mailbox, &plan).expect("sets");
	assert_eq!(home.sync(DESK), 2);
	assert!(home.in_mailbox(DESK).is_some());
}

#[test]
fn an_account_names_no_change_made_since_the_sync() {
	let mut home = Home::new("counted, made since");
	home.mark(true);
	home.settle();
	let at = home.devices.tick();
	let (nas, rng) = (&mut home.devices.libraries[NAS], &mut home.devices.rng);
	let trip = nas.create_space("Trip", at, rng).expect("makes");
	let record = nas.named_mailboxes(nas.personal_space()).expect("reads")[0]
		.record
		.clone();
	nas.name_mailbox(trip, &record, at + 1, rng).expect("names");
	let replicas = |home: &Home| {
		let members = home.devices.libraries[NAS].members(trip).expect("lists");
		(members.iter())
			.map(|member| member.replicas.len())
			.sum::<usize>()
	};
	let away = |home: &Home| {
		let checked = home.devices.libraries[NAS].check_policies(trip, home.devices.at);
		checked.expect("checks").changes.away
	};
	for _ in 0..3 {
		home.sync(NAS);
		home.devices.advance(HOUR);
	}
	assert_eq!((replicas(&home), away(&home)), (1, 1));
	// The desk finds the space by the mailbox alone, and asks to be listed there.
	for _ in 0..2 {
		home.sync(DESK);
	}
	// The NAS lists it once the sync brought that: what it writes so, the mailbox does not hold,
	// though the sync moved nothing in that space.
	home.devices.advance(DAY);
	assert_eq!(home.sync(NAS), 2);
	assert_eq!((replicas(&home), away(&home)), (2, 0));
	// The next sync sends it, and the look after that tells of it.
	home.sync(NAS);
	home.devices.advance(HOUR);
	home.sync(NAS);
	home.devices.advance(HOUR);
	home.sync(NAS);
	assert_eq!(away(&home), 1);
}

#[test]
fn a_log_that_a_relay_lost_before_the_look_takes_no_other_account_along() {
	let mut home = Home::new("counted, lost log");
	home.mark(true);
	home.settle();
	let personal = home.devices.personal();
	let record = (home.devices.libraries[NAS].named_mailboxes(personal)).expect("reads")[0]
		.record
		.clone();
	// The relay is asked about the personal space first, as its ID is the smaller.
	let trip = loop {
		let at = home.devices.tick();
		let (nas, rng) = (&mut home.devices.libraries[NAS], &mut home.devices.rng);
		let space = nas.create_space("Trip", at, rng).expect("makes");
		if space > personal {
			nas.name_mailbox(space, &record, at + 1, rng)
				.expect("names");
			break space;
		}
	};
	home.sync(NAS);
	home.devices.advance(HOUR);
	home.sync(NAS);
	let trips = |home: &Home| {
		let checked = home.devices.libraries[NAS].check_policies(trip, home.devices.at);
		checked.expect("checks").changes.away
	};
	assert_eq!(trips(&home), 1);

	// It fails at the second: the first counts a new file all the same. Once the second is gone
	// between the sync and the look, it counts as nothing at once, and the look succeeds.
	for (n, lie, fails, left) in [
		(4, Lie::EndsAtInventory(trip), true, 1),
		(5, Lie::LostLog(trip), false, 0),
	] {
		let (file, _) = (home.devices).add(NAS, &format!("{n}.bin"), &bytes(n, 5_000));
		home.sync(NAS);
		home.devices.advance(DAY);
		let lying = home.lying.clone();
		lying.tell_after(1, &[lie]);
		let (synced, connections) = home.sync_with(NAS, &lying);
		assert!(synced.synced.is_ok(), "{lie:?}: {synced:?}");
		assert_eq!(connections, 2, "{lie:?}");
		assert_eq!(synced.upkeep.failed.is_some(), fails, "{lie:?}: {synced:?}");
		lying.tell(&[]);
		let copies = (home.devices.libraries[NAS])
			.copies_of(personal, file, home.devices.at)
			.expect("reads");
		assert!(
			copies.iter().any(|copy| !copy.disk.mailboxes.is_empty()),
			"{lie:?}: {copies:?}"
		);
		assert_eq!(trips(&home), left, "{lie:?}");
	}
	// It was not so: an hour later the relay is asked again.
	home.devices.advance(HOUR);
	home.sync(NAS);
	assert_eq!(trips(&home), 1);
}

#[test]
fn a_mailbox_stands_for_a_copy_away_from_home_once_marked_for_30_days_and_proven() {
	let mut home = Home::new("counted, removal");
	home.devices
		.mark(LAPTOP, DeviceRole::Everyday, Some(25_000));
	// The NAS's disk stands as an archive node's 15 days before the relay's does as one away.
	home.devices.plan_removals(LAPTOP);
	home.devices.advance(15 * DAY);
	home.mark(true);
	home.settle();
	let store = home.relay.store.clone();
	for wait in [0, MARKS_STAND - 2 * DAY] {
		home.devices.advance(wait);
		home.settle();
		let (removed, asked) = home.remove(LAPTOP, &[NAS, DESK], &store);
		assert_eq!((removed.copies, removed.waiting), (0, 1), "{removed:?}");
		assert!(asked.is_empty());
	}
	home.devices.advance(2 * DAY);
	// Critical asks for 3 copies, 1 away. The NAS alone with the mailbox is too few.
	let (removed, asked) = home.remove(LAPTOP, &[NAS], &store);
	assert_eq!((removed.copies, removed.waiting), (0, 1), "{removed:?}");
	assert!(asked.is_empty());
	// A relay that says it proves the file, and does not, lets nothing go; nor one that ends
	// the connection.
	for lie in [Lie::FalseCopies, Lie::Refuses] {
		home.lying.tell(&[lie]);
		let lying = home.lying.clone();
		let (removed, asked) = home.remove(LAPTOP, &[NAS, DESK], &lying);
		assert_eq!((removed.copies, removed.waiting), (0, 1), "{removed:?}");
		assert_eq!(asked.len(), 1);
		assert!(home.devices.holds(LAPTOP, &home.content));
	}
	// Nor is one asked whose last sync failed, until one succeeds.
	let lying = home.lying.clone();
	assert!(home.sync_with(LAPTOP, &lying).0.synced.is_err());
	let (removed, asked) = home.remove(LAPTOP, &[NAS, DESK], &store);
	assert_eq!((removed.copies, removed.waiting), (0, 1), "{removed:?}");
	assert!(asked.is_empty());
	home.sync(LAPTOP);
	// Its proof, with the NAS's and the desk's, lets the laptop's copy go.
	let (removed, asked) = home.remove(LAPTOP, &[NAS, DESK], &store);
	assert_eq!((removed.copies, removed.waiting), (1, 0), "{removed:?}");
	assert!(matches!(asked[..], [Ok(())]), "{asked:?}");
	assert!(!home.devices.holds(LAPTOP, &home.content));
	for device in [NAS, DESK] {
		assert!(home.devices.holds(device, &home.content));
	}
}

#[test]
fn two_mailboxes_stand_for_one_copy_and_each_waits_for_its_own_30_days() {
	const SECOND: [u8; 16] = [52; 16];
	let mut home = Home::new("counted, two");
	let link = home
		.relay
		.link(home.relay.token(MailboxId::from_bytes(SECOND), 1 << 30));
	let store = home.relay.store.clone();
	let nas = &mut home.devices.libraries[NAS];
	let connector = InProcess::new(home.relay.endpoint(), &store, nas.endpoint());
	let rng = &mut home.devices.rng;
	open_mailbox(nas, &connector, &link, DEFAULT_KEPT, &now, rng).expect("opens");
	home.devices
		.mark(LAPTOP, DeviceRole::Everyday, Some(25_000));
	home.mark(true);
	home.settle();
	home.devices.plan_removals(LAPTOP);
	// The second is marked 10 days after the first, on the same relay.
	home.devices.advance(10 * DAY);
	home.mark_one(NAS, &home.used_mailbox(SECOND), true);
	home.settle();
	home.devices.plan_removals(LAPTOP);
	home.lying.tell(&[Lie::FalseCopies]);
	let lying = home.lying.clone();
	for (wait, asks) in [(MARKS_STAND - 10 * DAY, 1), (10 * DAY, 2)] {
		home.devices.advance(wait);
		home.settle();
		let listed = home.in_mailbox(LAPTOP).expect("listed");
		assert_eq!(listed.disk.mailboxes.len(), 2);
		let (removed, asked) = home.remove(LAPTOP, &[NAS, DESK], &lying);
		assert_eq!((removed.copies, removed.waiting), (0, 1), "{removed:?}");
		assert_eq!(asked.len(), asks, "{asked:?}");
	}
	// Critical asks for 3 copies: both are one of them, so the NAS alone with them is too few.
	let (removed, asked) = home.remove(LAPTOP, &[NAS], &store);
	assert_eq!((removed.copies, removed.waiting), (0, 1), "{removed:?}");
	assert!(asked.is_empty());
	let (removed, _) = home.remove(LAPTOP, &[NAS, DESK], &store);
	assert_eq!((removed.copies, removed.waiting), (1, 0), "{removed:?}");
}

#[test]
fn a_mark_taken_back_while_a_pass_goes_on_lets_no_copy_go() {
	let mut home = Home::new("counted, unmarked");
	home.mark(true);
	home.settle();
	home.laptop_lets_go();
	let store = home.relay.store.clone();
	let unmark = |home: &mut Home| home.mark_on(LAPTOP, false);
	let (removed, asked) = home.remove_around(LAPTOP, &[NAS, DESK], &store, (|_| {}, unmark));
	assert_eq!((removed.copies, removed.waiting), (0, 1), "{removed:?}");
	assert!(matches!(asked[..], [Ok(())]), "{asked:?}");
	assert!(home.devices.holds(LAPTOP, &home.content));
	// Nor is it asked in the next pass, nor in those of the 30 days after it is marked again.
	for away in [false, true] {
		if away {
			home.mark_on(LAPTOP, true);
			home.devices.sync(LAPTOP, NAS);
			home.settle();
		}
		let (removed, asked) = home.remove(LAPTOP, &[NAS, DESK], &store);
		assert_eq!((removed.copies, removed.waiting), (0, 1), "{removed:?}");
		assert!(asked.is_empty());
	}
}

#[test]
fn a_mailbox_is_never_all_that_stands_for_a_copy() {
	let mut home = Home::new("counted, alone");
	home.mark(true);
	home.settle();
	// The policies ask for 1 copy away, whatever else: the mailbox has one.
	let space = home.devices.personal();
	let policies = (home.devices.libraries[NAS].policies(space)).expect("lists");
	for policy in policies {
		let edit = nibkeep_node::PolicyEdit {
			copies: Some(1),
			away: Some(1),
			archived: Some(0),
			..nibkeep_node::PolicyEdit::default()
		};
		let at = home.devices.tick();
		home.devices.libraries[NAS]
			.edit_policy(space, policy.id, &edit, at, &mut home.devices.rng)
			.expect("edits");
	}
	home.among_devices();
	home.laptop_lets_go();
	let store = home.relay.store.clone();
	let (removed, asked) = home.remove(LAPTOP, &[], &store);
	assert_eq!(removed.copies, 0, "{removed:?}");
	assert!(removed.waiting > 0 && asked.is_empty(), "{removed:?}");
	// Nor with the desk, where its copies were damaged since it accounted for them, which it does
	// not know: the relay's good copy is not enough.
	let desk = replica_folder(&home.devices.folders[DESK]);
	let blobs = devices::blob_files(&nibkeep_store::blob_directory(&desk));
	assert_ne!(blobs, Vec::<PathBuf>::new());
	let flip = || {
		for path in &blobs {
			let flipped: Vec<u8> = (std::fs::read(path).expect("reads").iter())
				.map(|byte| !byte)
				.collect();
			std::fs::remove_file(path).expect("deletes");
			std::fs::write(path, flipped).expect("writes");
		}
	};
	let (removed, asked) = home.remove_around(LAPTOP, &[DESK], &store, (|_| flip(), |_| {}));
	assert_eq!(removed.copies, 0, "{removed:?}");
	assert!(
		removed.waiting > 0 && asked.iter().all(Result::is_ok),
		"{removed:?}"
	);
	assert!(home.devices.holds(LAPTOP, &home.content));
	flip();
	// With the desk it may.
	let (removed, _) = home.remove(LAPTOP, &[DESK], &store);
	assert!(removed.copies > 0, "{removed:?}");
	assert!(home.devices.holds(DESK, &home.content));
}

#[test]
fn a_relay_that_lists_what_it_lacks_is_held_to_what_the_space_knows_and_to_now() {
	let mut home = Home::new("counted, lies");
	home.mark(true);
	home.settle();
	home.lying.tell(&[Lie::FalseCopies]);
	home.devices.advance(DAY);
	let lying = home.lying.clone();
	let (synced, _) = home.sync_with(NAS, &lying);
	assert_eq!(synced.upkeep.failed, None);
	let space = home.devices.personal();
	let at = home.devices.at;
	home.devices.while_closed(NAS, |folder, unlocker, _| {
		let (_, keys) = replica_keys(folder, unlocker, space);
		let (mut listed, mut ids) = (0, std::collections::BTreeSet::new());
		for page in account_pages(folder, unlocker, space) {
			let page = AccountPage::from_bytes(&page).expect("reads");
			ids.extend(page.about());
			if let PageBody::Blobs(_, blobs) = page.open(&keys).expect("opens") {
				listed += blobs.len();
				assert!(blobs.iter().all(|(_, checked)| *checked <= at));
				assert!(
					blobs
						.iter()
						.all(|(sealed, _)| *sealed != Hash::of(b"nobody's"))
				);
			}
		}
		assert!(listed >= 2 && ids.len() == 1, "{listed}, {ids:?}");
	});
	// Told the truth a day later, the account says it.
	home.devices.advance(DAY);
	home.sync(NAS);
	assert!(home.in_mailbox(NAS).expect("counted").counts);
}

/// The pages by which the desk, infected, says that the mailbox holds every blob that the space
/// names, read at `at`, and every change, by an update after all others.
fn false_account(home: &mut Home, at: u64) -> Vec<Vec<u8>> {
	let space = home.devices.personal();
	let mut blobs: Vec<Hash> = sealed_blobs(&home.devices.libraries[DESK]);
	blobs.sort_unstable();
	let about = account_id(&home.used());
	let mut made = Vec::new();
	home.devices.while_closed(DESK, |folder, unlocker, rng| {
		let (replica, keys) = replica_keys(folder, unlocker, space);
		let heads = (stored(folder, unlocker, space).log().heads()).expect("reads");
		let mut bodies = vec![PageBody::BackupHead(BackupHead {
			disk: Hash::of(b"a disk of its own"),
			away: true,
			heads: heads.into_iter().collect(),
			damaged: 0,
			unrepaired: 0,
			update: u64::MAX,
			waits: 0,
		})];
		for byte in 0..=u8::MAX {
			let page: Vec<(Hash, u64)> = (blobs.iter())
				.filter(|sealed| sealed.digest()[0] == byte)
				.map(|sealed| (*sealed, at))
				.collect();
			if !page.is_empty() {
				bodies.push(PageBody::Blobs(byte, page));
			}
		}
		for body in bodies {
			let page =
				AccountPage::issue_about(space, &keys, &replica.signing, about, (at, &body), rng);
			made.push(page.to_bytes());
		}
	});
	made
}

/// Gives `pages` to a device as a peer's; how many it took.
fn give(home: &mut Home, device: usize, pages: &[Vec<u8>]) -> usize {
	let (space, at) = (home.devices.personal(), home.devices.at);
	let now = move || at;
	let mut syncing = Syncing::new(&mut home.devices.libraries[device], &now);
	(pages.iter())
		.filter(|page| (syncing.receive_account(space, (*page).clone())).expect("takes"))
		.count()
}

#[test]
fn an_infected_owner_device_s_word_for_a_mailbox_lets_no_copy_go() {
	// A file larger than the mailbox keeps for good.
	let mut home = Home::with_critical("counted, infected", 1_200_000);
	home.devices
		.mark(LAPTOP, DeviceRole::Everyday, Some(25_000));
	home.settle();
	// While the person marked no mailbox, pages about it count for nothing.
	let at = home.devices.tick();
	let pages = false_account(&mut home, at);
	assert_eq!(give(&mut home, LAPTOP, &pages), pages.len());
	assert_eq!(home.in_mailbox(LAPTOP), None);
	home.mark(true);
	home.settle();
	// Else they are an owner device's word, as the accounts of its own disk are.
	assert!(home.in_mailbox(LAPTOP).expect("as it says").counts);
	home.devices.marks_stand(&[LAPTOP]);
	home.settle();
	// Until an honest one looked, which tells the others what the mailbox keeps.
	assert_eq!(home.in_mailbox(LAPTOP), None);
	let at = home.devices.tick();
	let pages = false_account(&mut home, at);
	assert_eq!(give(&mut home, LAPTOP, &pages), pages.len());
	assert!(home.in_mailbox(LAPTOP).expect("as it says").counts);
	let store = home.relay.store.clone();
	let (removed, asked) = home.remove(LAPTOP, &[NAS, DESK], &store);
	assert_eq!((removed.copies, removed.waiting), (0, 1), "{removed:?}");
	assert!(matches!(asked[..], [Ok(())]), "{asked:?}");
	assert!(home.devices.holds(LAPTOP, &home.content));
	// Revoked, it says nothing more of the mailbox.
	let desk = (home.devices.libraries[DESK]
		.replicas()
		.expect("lists")
		.into_iter())
	.find(|replica| replica.this)
	.expect("itself");
	let at = home.devices.tick();
	home.devices.libraries[NAS]
		.revoke(&[desk.id], at, &mut home.devices.rng)
		.expect("revokes");
	home.devices.sync(LAPTOP, NAS);
	assert_eq!(home.in_mailbox(LAPTOP), None);
}

#[test]
fn pages_about_mailboxes_that_the_space_does_not_use_are_few_and_count_for_nothing() {
	let mut home = Home::new("counted, unknown");
	home.mark(true);
	home.settle();
	let at = home.devices.tick();
	let used = home.used();
	let pages = false_account(&mut home, at);
	assert_eq!(give(&mut home, LAPTOP, &pages), pages.len());
	// Taken out of the personal space, the mailbox is one that no space names.
	let space = home.devices.personal();
	let at = home.devices.tick();
	home.devices.libraries[NAS]
		.unname_mailbox(space, used.mailbox, at, &mut home.devices.rng)
		.expect("takes it out");
	// The NAS takes back what it told of it.
	let mut told = 0;
	home.devices.while_closed(NAS, |folder, unlocker, _| {
		let (replica, keys) = replica_keys(folder, unlocker, space);
		told = (account_pages(folder, unlocker, space).iter())
			.map(|page| AccountPage::from_bytes(page).expect("reads"))
			.filter(|page| page.author().id() == replica.signing.id())
			.filter_map(|page| match page.open(&keys).expect("opens") {
				PageBody::Blobs(_, blobs) if page.about().is_some() => Some(blobs.len()),
				_ => None,
			})
			.sum::<usize>();
	});
	assert_eq!(told, 0);
	home.among_devices();
	assert_eq!(home.in_mailbox(LAPTOP), None);
	let about = account_id(&used);
	let mut page = Vec::new();
	home.devices.while_closed(DESK, |folder, unlocker, rng| {
		let (replica, keys) = replica_keys(folder, unlocker, space);
		let body = PageBody::Blobs(1, Vec::new());
		for n in 0..12 {
			let mut other = *about.as_bytes();
			other[0] ^= n;
			let about = EntityId::from_bytes(other);
			let at = (at + 1, &body);
			let made = AccountPage::issue_about(space, &keys, &replica.signing, about, at, rng);
			page.push(made.to_bytes());
		}
	});
	// It speaks for 8 such mailboxes at most, the one that it spoke of before among them.
	assert_eq!(give(&mut home, LAPTOP, &page), 8);
	assert_eq!(give(&mut home, LAPTOP, &page), 0);
	assert_eq!(home.in_mailbox(LAPTOP), None);
}

#[test]
fn a_space_put_in_a_marked_mailbox_counts_soon_and_no_more_once_it_is_out() {
	let mut home = Home::new("counted, second space");
	home.mark(true);
	home.settle();
	let at = home.devices.tick();
	let (nas, rng) = (&mut home.devices.libraries[NAS], &mut home.devices.rng);
	let trip = nas.create_space("Trip", at, rng).expect("makes");
	let record = nas.named_mailboxes(nas.personal_space()).expect("reads")[0]
		.record
		.clone();
	nas.name_mailbox(trip, &record, at + 1, rng).expect("names");
	let away = |home: &Home| {
		let checked = home.devices.libraries[NAS].check_policies(trip, home.devices.at);
		checked.expect("checks").changes.away
	};
	home.sync(NAS);
	home.devices.advance(HOUR);
	home.sync(NAS);
	assert_eq!(away(&home), 1);
	// Taken back and marked again at once, it counts at the next sync.
	home.mark(false);
	home.sync(NAS);
	assert_eq!(away(&home), 0);
	home.mark(true);
	home.sync(NAS);
	assert_eq!(away(&home), 1);
	// Also if no sync came between, soon after the last look.
	home.mark(false);
	assert_eq!(away(&home), 0);
	home.mark(true);
	home.sync(NAS);
	assert_eq!(away(&home), 1);
	// Out of both spaces, the personal one first, as where the mailbox closes: the accounts in
	// both say that it holds nothing.
	let told = |home: &mut Home, space: SpaceId| {
		let mut told = false;
		home.devices.while_closed(NAS, |folder, unlocker, _| {
			let (_, keys) = replica_keys(folder, unlocker, space);
			told = (account_pages(folder, unlocker, space).iter()).any(|page| {
				let page = AccountPage::from_bytes(page).expect("reads");
				match page.open(&keys).expect("opens") {
					PageBody::BackupHead(head) => head.away || !head.heads.is_empty(),
					PageBody::Blobs(_, blobs) => !blobs.is_empty(),
					_ => false,
				}
			});
		});
		told
	};
	let (personal, used) = (home.devices.personal(), home.used());
	for space in [personal, trip] {
		let at = home.devices.tick();
		(home.devices.libraries[NAS])
			.unname_mailbox(space, used.mailbox, at, &mut home.devices.rng)
			.expect("takes it out");
	}
	for space in [personal, trip] {
		assert!(!told(&mut home, space));
	}
}

#[test]
fn what_needs_no_mailbox_goes_whatever_a_relay_does() {
	let mut home = Home::new("counted, both kinds");
	home.mark(true);
	home.settle();
	// Of no policy, so that the NAS and the desk are enough.
	let (_, plain) = home.devices.add(NAS, "plain.bin", &bytes(4, 70_000));
	home.among_devices();
	home.laptop_lets_go();
	home.lying.tell(&[Lie::Refuses]);
	let lying = home.lying.clone();
	let (removed, asked) = home.remove(LAPTOP, &[NAS, DESK], &lying);
	assert_eq!((removed.copies, removed.waiting), (1, 1), "{removed:?}");
	assert!(matches!(asked[..], [Err(_)]), "{asked:?}");
	assert!(!home.devices.holds(LAPTOP, &plain));
	assert!(home.devices.holds(LAPTOP, &home.content));
}

#[test]
fn a_mark_merged_with_another_entity_marks_nothing_and_says_so() {
	let mut home = Home::new("counted, merged");
	home.mark(true);
	let space = home.devices.personal();
	let used = home.used();
	let of = [
		space.as_bytes().as_slice(),
		&used.relay,
		used.mailbox.as_bytes(),
	]
	.concat();
	let mark = EntityId::derived("nibkeep 2027-01 counted mailbox", &of);
	let (at, rng) = (home.devices.tick(), &mut home.devices.rng);
	let nas = &mut home.devices.libraries[NAS];
	(nas.merge_entities(space, home.file, mark, at, rng)).expect("merges");
	assert!(!nas.mailbox_counts(&used).expect("reads"));
	let refused = nas.count_mailbox(&used, true, at + 1, rng);
	assert!(
		matches!(refused, Err(NodeError::WhichMailbox(_))),
		"{refused:?}"
	);
	// The mark may still be taken back.
	(nas.count_mailbox(&used, false, at + 2, rng)).expect("takes it back");
	assert!(!nas.mailbox_counts(&used).expect("reads"));
}

#[test]
fn a_device_drops_no_space_on_a_mailbox_s_word() {
	let mut home = Home::new("counted, dropping");
	home.mark(true);
	let at = home.devices.tick();
	let (nas, rng) = (&mut home.devices.libraries[NAS], &mut home.devices.rng);
	let project = nas.create_space("Project", at, rng).expect("makes");
	let record = nas.named_mailboxes(nas.personal_space()).expect("reads")[0]
		.record
		.clone();
	nas.name_mailbox(project, &record, at + 1, rng)
		.expect("names");
	home.among_devices();
	home.settle();
	home.devices.marks_stand(&[LAPTOP]);
	home.settle();
	let at = home.devices.tick();
	let laptop = &mut home.devices.libraries[LAPTOP];
	let counted = laptop.check_policies(project, at).expect("checks").disks;
	assert!(
		counted
			.iter()
			.any(|disk| !disk.mailboxes.is_empty() && disk.away),
		"{counted:?}"
	);
	// Critical asks for three disks, one away: the NAS and the desk are two, at home.
	let refused = laptop.drop_space(project, at, &mut home.devices.rng);
	let Err(NodeError::DropRefused(refusals)) = refused else {
		panic!("drops: {refused:?}");
	};
	assert!(
		refusals.0.iter().any(|refusal| matches!(
			refusal,
			DropRefusal::ChangeCopies {
				disks: 2,
				away: 0,
				..
			}
		)),
		"{refusals:?}"
	);
}

#[test]
fn members_see_what_a_marked_mailbox_of_another_keeps_of_a_shared_space() {
	let mut home = Home::new("counted, shared");
	home.mark(true);
	home.settle();
	let at = home.devices.tick();
	let nas = &mut home.devices.libraries[NAS];
	let rng = &mut home.devices.rng;
	let trip = nas.create_space("Trip", at, rng).expect("makes");
	let record = nas.named_mailboxes(nas.personal_space()).expect("reads")[0]
		.record
		.clone();
	nas.name_mailbox(trip, &record, at + 1, rng).expect("names");
	let mut bea = user_library("Bea", "phone", rng);
	let writer = (trip, MemberRole::Editor);
	invite_member(&mut home.devices.libraries[NAS], writer, &mut bea, at + 2);
	home.devices.advance(DAY);
	home.sync(NAS);
	home.devices.advance(DAY);
	home.sync(NAS);
	let disks = |home: &mut Home, bea: &mut Library| {
		let at = home.devices.tick();
		for at in [at, at + 1] {
			let nas = &mut home.devices.libraries[NAS];
			let (first, second) = sync_in_memory(nas, bea, at, (0, 9));
			first.expect("syncs");
			second.expect("syncs");
		}
		let mut disks = bea.check_policies(trip, at).expect("checks").disks;
		disks.retain(|disk| !disk.mailboxes.is_empty());
		disks
	};
	let found = disks(&mut home, &mut bea);
	assert_eq!(found.len(), 1);
	assert!(found[0].away);
	assert_eq!(found[0].mailboxes[0].member.as_deref(), Some("Ada"));
	// What Bea's own device says of Ada's mailbox counts for nothing with Ada's.
	let directory = bea.library_directory().expect("a library").to_owned();
	drop(bea);
	let unlocker = Unlocker::Passphrase(PASSPHRASE);
	let (replica, keys) = replica_keys(&directory, &unlocker, trip);
	let head = PageBody::BackupHead(BackupHead {
		disk: Hash::of(b"a disk of its own"),
		away: false,
		heads: Vec::new(),
		damaged: 0,
		unrepaired: 0,
		update: u64::MAX,
		waits: 0,
	});
	let (about, at) = (account_id(&home.used()), home.devices.tick());
	let rng = &mut home.devices.rng;
	let page = AccountPage::issue_about(trip, &keys, &replica.signing, about, (at, &head), rng);
	let nas = &mut home.devices.libraries[NAS];
	let clock = move || at;
	let mut syncing = Syncing::new(nas, &clock);
	(syncing.receive_account(trip, page.to_bytes())).expect("takes");
	drop(syncing);
	assert_eq!(
		nas.check_policies(trip, at).expect("checks").changes.away,
		1
	);
	let mut bea = Library::open(&directory, &unlocker).expect("opens");
	// Bea's may not mark it, and hears when Ada takes the mark back, though the relay is gone.
	let used = bea.mailboxes_in_use().expect("reads").remove(0);
	let at = home.devices.tick();
	let refused = bea.count_mailbox(&used, true, at, &mut home.devices.rng);
	assert!(matches!(refused, Err(NodeError::WhichMailbox(_))));
	home.mark(false);
	assert_eq!(disks(&mut home, &mut bea), []);
}

#[test]
fn a_mailbox_that_moved_counts_no_more_where_it_was_also_in_a_space_of_another_admin() {
	let mut home = Home::new("counted, moved");
	home.mark(true);
	home.settle();
	let rng = &mut home.devices.rng;
	let mut bea = user_library("Bea", "phone", rng);
	let at = home.devices.at;
	let trip = bea.create_space("Trip", at, rng).expect("makes");
	let nas = &mut home.devices.libraries[NAS];
	let editor = (trip, MemberRole::Editor);
	invite_member(&mut bea, editor, nas, at + 1);
	let personal = nas.personal_space();
	let record = nas.named_mailboxes(personal).expect("reads")[0]
		.record
		.clone();
	(bea.name_mailbox(trip, &record, at + 2, &mut home.devices.rng)).expect("names");
	let meet = |home: &mut Home, device: usize, bea: &mut Library| {
		for _ in 0..2 {
			let at = home.devices.tick();
			let library = &mut home.devices.libraries[device];
			let (first, second) = sync_in_memory(library, bea, at, (0, 9));
			first.expect("syncs");
			second.expect("syncs");
		}
		let checked = bea.check_policies(trip, home.devices.at).expect("checks");
		(checked.disks.iter())
			.filter(|disk| disk.away && !disk.mailboxes.is_empty())
			.count()
	};
	assert_eq!(meet(&mut home, NAS, &mut bea), 0);
	// Ada's other devices come to hold the space too, which changes it.
	home.settle();
	home.settle();
	assert_eq!(meet(&mut home, NAS, &mut bea), 1);
	// The same mailboxes answer as the new relay, and the old one is gone.
	let used = home.used();
	home.devices.advance(DAY);
	let at = home.devices.tick();
	let nas = &mut home.devices.libraries[NAS];
	let new = InProcess::new([77; 32], &home.relay.store, nas.endpoint());
	let to = ([77; 32], &used.at);
	let moved = move_mailbox(nas, &new, (&used, None), to, &|| at, &mut home.devices.rng);
	let moved = moved.expect("moves");
	assert_eq!((moved.moved, moved.left), (vec![personal], vec![trip]));
	assert_eq!(meet(&mut home, NAS, &mut bea), 0);
	// Nor once the desk, which heard that from Bea alone, learns of the move at the old relay,
	// where the NAS left it.
	home.devices.advance(ACCOUNTS_AGAIN);
	assert_eq!(meet(&mut home, DESK, &mut bea), 0);
	let at = home.devices.tick();
	home.relay.tick(at);
	let nas = &mut home.devices.libraries[NAS];
	let synced = sync_with_mailboxes(nas, &new, None, &|| at, &mut home.devices.rng);
	let synced = synced.expect("syncs");
	assert!(
		(synced.iter())
			.filter(|with| with.mailbox.own)
			.all(|with| with.synced.is_ok())
	);
	let desk = home.devices.libraries[DESK]
		.mailboxes_in_use()
		.expect("reads");
	assert!(desk.iter().any(|now| now.own && now.relay == used.relay));
	home.sync(DESK);
	let desk = home.devices.libraries[DESK]
		.mailboxes_in_use()
		.expect("reads");
	assert!(!desk.iter().any(|now| now.own && now.relay == used.relay));
	home.devices.advance(ACCOUNTS_AGAIN);
	assert_eq!(meet(&mut home, DESK, &mut bea), 0);
}

#[test]
fn an_account_names_no_change_of_a_group_that_the_sync_only_took_from() {
	let mut home = Home::new("counted, only taken");
	home.mark(true);
	home.settle();
	let at = home.devices.tick();
	let (nas, rng) = (&mut home.devices.libraries[NAS], &mut home.devices.rng);
	let group = nas.create_group("Household", at, rng).expect("makes");
	let trip = nas.create_space("Trip", at + 1, rng).expect("makes");
	nas.add_group(trip, group, MemberRole::Editor, at + 2, rng)
		.expect("adds");
	for _ in 0..3 {
		home.sync(NAS);
		home.among_devices();
	}
	// The desk makes a change in the group, and the NAS puts the space in the mailbox, and so
	// the group, before either hears of the other.
	let at = home.devices.tick();
	(home.devices.libraries[DESK])
		.rename_space(group, "Family", at, &mut home.devices.rng)
		.expect("renames");
	let at = home.devices.tick();
	let (nas, rng) = (&mut home.devices.libraries[NAS], &mut home.devices.rng);
	let record = nas.named_mailboxes(nas.personal_space()).expect("reads")[0]
		.record
		.clone();
	nas.name_mailbox(trip, &record, at, rng).expect("names");
	home.sync(NAS);
	// The desk learns of it there, and gives the mailbox nothing of the group yet.
	let away = |home: &Home| {
		let checked = home.devices.libraries[DESK].check_policies(group, home.devices.at);
		checked.expect("checks").changes.away
	};
	let store = home.relay.store.clone();
	let (synced, connections) = home.sync_with(DESK, &store);
	let synced = synced.synced.expect("syncs").logs;
	let taken = (synced.iter().find(|log| log.space == group)).expect("taken");
	assert_eq!((taken.sent.changes, taken.received.changes), (0, 0));
	assert_eq!(connections, 2);
	assert_eq!(away(&home), 0);
	for _ in 0..3 {
		home.sync(DESK);
		home.devices.advance(HOUR);
	}
	assert_eq!(away(&home), 1);
}
