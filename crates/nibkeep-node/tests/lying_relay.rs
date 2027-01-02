//! A relay that lies at a mailbox of the person's, in each way that a relay can
//! (`docs/spec/mailbox.md`, section 8): the devices take nothing forged from it, keep what
//! they hold, say that the sync with that mailbox failed where they can tell that it lied,
//! and come to hold the same once it answers honestly again. The relay is its own store, on
//! a clock that the tests set, behind [`Lying`]: reached over pipes in this process, and
//! over localhost through the mailbox server of `nibkeep-net`.

use std::collections::BTreeSet;
use std::fs;

use nibkeep_base::{ChangeId, EntityId, Hash, MailboxId, SpaceId};
use nibkeep_model::{FieldName, Value};
use nibkeep_net::testing::TestMailbox;
use nibkeep_node::mailbox::{Caller, MailboxLink, Order};
use nibkeep_node::{
	DEFAULT_KEPT, Library, MailboxConnector, MailboxSyncedWith, NetworkOptions, Syncing,
	open_mailbox, sync_with_mailboxes,
};
use nibkeep_relay::testing::{TestClock, mailboxes};
use nibkeep_sync::{Holder as _, Holding, Peer};
use nibkeep_testkit::TestRng;

use crate::common::devices::bytes;
use crate::common::in_process::sync_in_memory;
use crate::common::mailboxes::{InProcess, Lie, Lying, Relay, settings};
use crate::common::{now, own_key, pair_device, this_day, unique_folder, user_library};

/// Every way in which the relay lies.
const LIES: [Lie; 17] = [
	Lie::DropChanges,
	Lie::DropKeys,
	Lie::DropBlobs,
	Lie::DropLogs,
	Lie::OtherLog,
	Lie::ForgedChange,
	Lie::TamperedPayload,
	Lie::TamperedRecipe,
	Lie::SwappedKeys,
	Lie::WrongBlob,
	Lie::OldState,
	Lie::OldWelcome,
	Lie::MadeUpOrders,
	Lie::Refuses,
	Lie::Ends,
	Lie::FalseUse,
	Lie::FalseCopies,
];

/// The lies that a device can tell from the truth, so that its sync with the mailbox fails:
/// what the relay's own checks drop, and a connection refused or ended. A relay that leaves
/// out what it holds, or serves an old state, says what may be so; a change that no space's
/// key signed is one that a relay keeps, as an outsider may send it; and a blob with wrong
/// bytes is refused silently, as from a replica (`docs/Known-limits.md`, Relays).
const TOLD: [Lie; 5] = [
	Lie::OtherLog,
	Lie::TamperedPayload,
	Lie::TamperedRecipe,
	Lie::Refuses,
	Lie::Ends,
];

/// The laptop, which opened the person's mailbox and syncs with the relay as it is, and the
/// phone, which syncs with it as it lies; and a stranger's laptop, whose log at another
/// mailbox of the relay's it serves in place of the person's.
struct Person {
	laptop: Library,
	phone: Library,
	relay: Relay,
	lying: Lying,
	mailbox: MailboxId,
	personal: SpaceId,
	at: u64,
	/// Each file that a device added, with the seed and size of its bytes.
	files: Vec<(Hash, (u8, usize))>,
}

#[derive(Clone, Copy, Debug)]
enum Device {
	Laptop,
	Phone,
}

impl Person {
	fn new(test: &str) -> Self {
		let mut rng = TestRng::new(test);
		let mut laptop = user_library("Ada", "laptop", &mut rng);
		let mut phone = pair_device(&mut laptop, test, "phone", &mut rng);
		let at = now() + 1_000;
		let folder = nibkeep_testkit::empty_directory(
			env!("CARGO_TARGET_TMPDIR"),
			&unique_folder(&format!("{test}, relay")),
		);
		let relay = Relay::open(&folder, settings(30, 4 << 20), at, [31; 32]);
		let lying = Lying::new(&relay.store);
		let mailbox = MailboxId::from_bytes([31; 16]);
		open(&mut laptop, &relay, mailbox, at, &mut rng);
		let (first, second) = sync_in_memory(&mut laptop, &mut phone, at, (1, 2));
		first.expect("syncs");
		second.expect("syncs");
		// A stranger's laptop keeps a note at a mailbox of its own on the relay.
		let mut stranger = user_library("Bea", "laptop", &mut rng);
		let theirs = MailboxId::from_bytes([32; 16]);
		open(&mut stranger, &relay, theirs, at, &mut rng);
		note(&mut stranger, "a stranger's note", at + 1, &mut rng);
		let connector = InProcess::new(relay.endpoint(), &relay.store, stranger.endpoint());
		synced_once(&mut stranger, &connector, at + 2);
		lying.other_log(
			&Caller {
				mailbox: theirs,
				key: own_key(&stranger).short(),
				endpoint: stranger.endpoint(),
			},
			stranger.personal_space(),
		);
		let personal = laptop.personal_space();
		let mut person = Self {
			laptop,
			phone,
			relay,
			lying,
			mailbox,
			personal,
			at: at + 3,
			files: Vec::new(),
		};
		// Both are owner devices, and the phone holds what the laptop sent.
		person.sync(Device::Laptop);
		person.sync(Device::Phone);
		person
	}

	fn device(&mut self, device: Device) -> &mut Library {
		match device {
			Device::Laptop => &mut self.laptop,
			Device::Phone => &mut self.phone,
		}
	}

	/// The time a little later, on the relay's clock too.
	fn later(&mut self) -> u64 {
		self.at += 1_000;
		self.relay.tick(self.at);
		self.at
	}

	/// A device syncs with the mailboxes that it uses, the person's alone: the laptop with
	/// the relay as it is, the phone with the relay as it lies. The sync as a whole never
	/// fails; its sync with the mailbox may.
	fn sync(&mut self, device: Device) -> MailboxSyncedWith {
		let at = self.later();
		let endpoint = self.device(device).endpoint();
		let relay = self.relay.endpoint();
		let synced = match device {
			Device::Laptop => {
				let connector = InProcess::new(relay, &self.relay.store, endpoint);
				synced_once(&mut self.laptop, &connector, at)
			}
			Device::Phone => {
				let connector = InProcess::new(relay, &self.lying, endpoint);
				synced_once(&mut self.phone, &connector, at)
			}
		};
		assert_eq!(synced.mailbox.mailbox, self.mailbox);
		synced
	}

	/// A device adds a note and a file made from `seed`.
	fn adds(&mut self, device: Device, seed: u8) {
		let at = self.later();
		let mut rng = TestRng::new(&format!("{device:?} adds {seed}"));
		note(self.device(device), &format!("note {seed}"), at, &mut rng);
		let size = 200 + usize::from(seed) * 100;
		let content = add_file(self.device(device), (seed, size), at + 1, &mut rng);
		self.files.push((content, (seed, size)));
	}

	/// The changes that a device holds.
	fn changes(&mut self, device: Device) -> BTreeSet<ChangeId> {
		changes(self.device(device))
	}

	/// The `caller` that the phone is at the mailbox.
	fn phone_caller(&self) -> Caller {
		Caller {
			mailbox: self.mailbox,
			key: own_key(&self.phone).short(),
			endpoint: self.phone.endpoint(),
		}
	}

	/// The files that a device reads in full, of those added.
	fn readable(&self, device: Device) -> Vec<Hash> {
		let library = match device {
			Device::Laptop => &self.laptop,
			Device::Phone => &self.phone,
		};
		self.files
			.iter()
			.filter(|(content, (seed, size))| {
				library
					.file_content(self.personal, content, 1 << 20)
					.expect("reads")
					.is_some_and(|read| read == bytes(*seed, *size))
			})
			.map(|(content, _)| *content)
			.collect()
	}
}

/// The laptop of a library opens `mailbox` at `relay`, as the relay's operator gave it.
fn open(library: &mut Library, relay: &Relay, mailbox: MailboxId, at: u64, rng: &mut TestRng) {
	let link: MailboxLink = relay.link(relay.token(mailbox, 1 << 30));
	let connector = InProcess::new(relay.endpoint(), &relay.store, library.endpoint());
	open_mailbox(library, &connector, &link, DEFAULT_KEPT, &|| at, rng).expect("opens");
	// It counts as a copy, so that owner devices ask the relay what it keeps.
	let used = library.mailboxes_in_use().expect("reads").remove(0);
	library.count_mailbox(&used, true, at, rng).expect("marks");
	drop(connector.answered());
}

/// A library syncs with the one mailbox that it uses, through `connector`.
fn synced_once<C: MailboxConnector>(
	library: &mut Library,
	connector: &C,
	at: u64,
) -> MailboxSyncedWith {
	let records = library
		.sync_records(TestRng::new(&format!("records at {at}")))
		.expect("records");
	let mut rng = TestRng::new(&format!("mailboxes at {at}"));
	let mut synced = sync_with_mailboxes(library, connector, Some(&records), &|| at, &mut rng)
		.expect("the sync as a whole never fails");
	assert_eq!(synced.len(), 1, "{synced:?}");
	synced.remove(0)
}

fn note(library: &mut Library, text: &str, at: u64, rng: &mut TestRng) {
	note_in(library, library.personal_space(), text, at, rng);
}

/// Adds a note to a space; its entity.
fn note_in(
	library: &mut Library,
	space: SpaceId,
	text: &str,
	at: u64,
	rng: &mut TestRng,
) -> EntityId {
	library
		.create_entity(
			space,
			&["local.note".parse().expect("a type")],
			vec![(
				"local.title".parse().expect("a field"),
				Value::Text(text.to_owned()),
			)],
			at,
			rng,
		)
		.expect("makes a note")
}

/// Adds a file of `size` bytes made from `seed` to the personal space; returns its content's
/// hash.
fn add_file(library: &mut Library, seeded: (u8, usize), at: u64, rng: &mut TestRng) -> Hash {
	add_file_in(library, library.personal_space(), seeded, at, rng)
}

fn add_file_in(
	library: &mut Library,
	space: SpaceId,
	(seed, size): (u8, usize),
	at: u64,
	rng: &mut TestRng,
) -> Hash {
	let folder = nibkeep_testkit::empty_directory(
		env!("CARGO_TARGET_TMPDIR"),
		&unique_folder("lying relay's files"),
	);
	let path = folder.join(format!("file {seed}.bin"));
	fs::write(&path, bytes(seed, size)).expect("writes");
	library
		.add_file(space, &path, at, rng)
		.expect("adds")
		.content
}

/// The changes of the personal space that a library holds.
fn changes(library: &mut Library) -> BTreeSet<ChangeId> {
	changes_of(library, library.personal_space())
}

/// The changes of a space that a library holds.
fn changes_of(library: &mut Library, space: SpaceId) -> BTreeSet<ChangeId> {
	let now = || 0;
	Syncing::new(library, &now)
		.holdings(space)
		.expect("lists")
		.into_iter()
		.filter_map(|holding| match holding {
			Holding::Change { id, .. } => Some(id),
			_ => None,
		})
		.collect()
}

/// What a library shows of its personal space: each entity, and each change set aside.
fn shows(library: &Library) -> Vec<String> {
	let personal = library.personal_space();
	let mut lines: Vec<String> = library
		.entities(personal, None)
		.expect("lists")
		.iter()
		.map(|entity| {
			format!(
				"{:?}",
				library
					.entity(personal, entity.id, this_day())
					.expect("reads")
			)
		})
		.collect();
	lines.extend(
		library
			.set_aside()
			.expect("lists")
			.into_iter()
			.map(|set_aside| format!("set aside: {}", set_aside.change)),
	);
	lines.sort();
	lines
}

/// Whether a library verifies as sound.
fn sound(library: &mut Library, at: u64) -> bool {
	library.verify(at).expect("verifies").is_sound()
}

/// S1 through a mailbox that lies part of the time: before each lie, the laptop adds a note
/// and a file and sends them to the relay as it is; the phone adds its own, and syncs with
/// the relay as it lies. It takes nothing that the laptop does not hold, loses nothing,
/// and its sync with the mailbox fails where it can tell; once the relay answers honestly,
/// the two hold and show the same.
#[test]
fn devices_take_nothing_forged_from_a_relay_that_lies_and_converge_once_it_is_honest() {
	let mut person = Person::new("a relay that lies");
	let mut seed = 0;
	for lie in LIES {
		if lie == Lie::OldState {
			// It serves what it held before the laptop's last sync.
			let caller = person.phone_caller();
			person.lying.remember(&caller, person.personal);
		}
		seed += 1;
		person.adds(Device::Laptop, seed);
		person.sync(Device::Laptop);
		let held = person.changes(Device::Phone);
		let read = person.readable(Device::Phone);
		person.lying.tell(&[lie]);
		seed += 1;
		person.adds(Device::Phone, seed);
		let made: BTreeSet<ChangeId> = person
			.changes(Device::Phone)
			.difference(&held)
			.copied()
			.collect();
		let synced = person.sync(Device::Phone);

		// It takes nothing but what the laptop holds, and loses nothing.
		let now = person.changes(Device::Phone);
		let laptop = person.changes(Device::Laptop);
		let foreign: Vec<&ChangeId> = now
			.iter()
			.filter(|id| !laptop.contains(id) && !held.contains(id) && !made.contains(id))
			.collect();
		assert_eq!(foreign, Vec::<&ChangeId>::new(), "{lie:?}");
		assert!(held.is_subset(&now), "{lie:?}: the phone lost changes");
		let still = person.readable(Device::Phone);
		assert!(
			read.iter().all(|content| still.contains(content)),
			"{lie:?}: the phone lost files"
		);
		let at = person.later();
		assert!(sound(&mut person.phone, at), "{lie:?}");
		// It says that the sync with the mailbox failed where it can tell.
		assert_eq!(
			synced.synced.is_err(),
			TOLD.contains(&lie),
			"{lie:?}: {synced:?}"
		);

		// Honest again, the relay brings the two to hold and show the same.
		person.lying.tell(&[]);
		person.sync(Device::Phone);
		person.sync(Device::Laptop);
		let synced = person.sync(Device::Phone);
		assert!(synced.synced.is_ok(), "{lie:?}: {synced:?}");
		assert_eq!(
			person.changes(Device::Phone),
			person.changes(Device::Laptop),
			"{lie:?}"
		);
		assert_eq!(shows(&person.phone), shows(&person.laptop), "{lie:?}");
		let all: Vec<Hash> = person.files.iter().map(|(content, _)| *content).collect();
		assert_eq!(person.readable(Device::Phone), all, "{lie:?}");
		assert_eq!(person.readable(Device::Laptop), all, "{lie:?}");
	}
}

/// A relay lists a space that the person holds and did not put in its mailbox, with a change of
/// it that another device made: the phone takes that, and gives the relay nothing of the space.
/// Once the person puts it there, as another device's record says, the phone gives it too.
#[test]
fn a_device_gives_a_relay_nothing_of_a_space_that_its_person_did_not_put_there() {
	let mut person = Person::new("a relay that claims a space");
	let mut rng = TestRng::new("a space claimed");
	let at = person.later();
	let trip = (person.laptop)
		.create_space("Trip", at, &mut rng)
		.expect("makes");
	for at in at + 1..at + 5 {
		let (first, second) = sync_in_memory(&mut person.laptop, &mut person.phone, at, (3, 4));
		first.expect("syncs");
		second.expect("syncs");
	}
	// The phone holds a file, and a purge, that the mailbox could ask for and be told of.
	let at = person.later();
	let file = add_file_in(&mut person.phone, trip, (7, 700), at, &mut rng);
	let title: FieldName = "local.title".parse().expect("a field");
	let secret = Value::Text("a note to purge".to_owned());
	let entity = note_in(&mut person.phone, trip, "a note to purge", at + 1, &mut rng);
	(person.phone)
		.purge(trip, entity, &title, Some(&secret), at + 2, &mut rng)
		.expect("purges");
	let sealed: Vec<Hash> = Syncing::new(&mut person.phone, &|| 0)
		.holdings(trip)
		.expect("lists")
		.into_iter()
		.filter_map(|holding| match holding {
			Holding::BlobKey { sealed, .. } => Some(sealed),
			_ => None,
		})
		.collect::<BTreeSet<Hash>>()
		.into_iter()
		.collect();
	assert_ne!(sealed, [] as [Hash; 0]);
	// The laptop's own change, which the phone lacks, as the relay may have it.
	let before = changes_of(&mut person.laptop, trip);
	note_in(
		&mut person.laptop,
		trip,
		"from the laptop",
		at + 3,
		&mut rng,
	);
	let (own, mailbox) = (changes_of(&mut person.laptop, trip), person.mailbox);
	let made = *own.difference(&before).next().expect("one");
	let parcel = Syncing::new(&mut person.laptop, &|| 0)
		.parcel(trip, &Peer::Mailbox(mailbox), made)
		.expect("reads")
		.expect("held");
	let held = changes_of(&mut person.phone, trip);
	let change = *held.first().expect("a first change");
	person.lying.claim(
		trip,
		parcel,
		sealed.clone(),
		vec![
			Order::Purge { log: trip, change },
			Order::Release {
				log: trip,
				blobs: sealed,
			},
		],
	);
	person.lying.tell(&[Lie::ClaimedLog]);
	for _ in 0..2 {
		let synced = person.sync(Device::Phone);
		assert!(synced.synced.is_ok(), "{synced:?}");
		assert_eq!(person.lying.came(), Vec::<String>::new());
	}
	let now = changes_of(&mut person.phone, trip);
	assert!(now.contains(&made) && held.is_subset(&now));

	// The laptop puts the space in the mailbox. The phone learns it there, and gives what it
	// holds of the space from the next sync on.
	person.lying.tell(&[]);
	let record = (person.laptop)
		.named_mailboxes(person.personal)
		.expect("reads")
		.remove(0)
		.record;
	let at = person.later();
	(person.laptop)
		.name_mailbox(trip, &record, at, &mut rng)
		.expect("names");
	for device in [Device::Laptop, Device::Phone, Device::Phone, Device::Laptop] {
		assert!(person.sync(device).synced.is_ok());
	}
	assert_eq!(
		changes_of(&mut person.laptop, trip),
		changes_of(&mut person.phone, trip)
	);
	let read = (person.laptop).file_content(trip, &file, 1 << 20);
	assert_eq!(read.expect("reads"), Some(bytes(7, 700)));
}

/// The same over localhost, through the relay's mailbox server: the phone sends what it
/// adds through the relay as it is, which then lies to the laptop, and answers honestly
/// after; the two are never online together.
#[test]
fn devices_take_nothing_forged_from_a_relay_that_lies_over_localhost() {
	let test = "a relay that lies over localhost";
	let mut rng = TestRng::new(test);
	let folder = nibkeep_testkit::empty_directory(
		env!("CARGO_TARGET_TMPDIR"),
		&unique_folder(&format!("{test}, relay")),
	);
	let clock = TestClock::at(now());
	let store = mailboxes(&folder, settings(30, 4 << 20), &clock).expect("opens");
	let lying = Lying::new(&store);
	let relay = TestMailbox::serve(&[33; 32], lying.clone());
	let mut phone = user_library("Ada", "phone", &mut rng);
	let mut laptop = pair_device(&mut phone, test, "laptop", &mut rng);
	let personal = phone.personal_space();
	let mailbox = MailboxId::from_bytes([33; 16]);
	let link = relay.link(relay.token(mailbox, 1 << 30));
	let network = phone.network(NetworkOptions::LOCAL).expect("starts");
	open_mailbox(&mut phone, &network, &link, DEFAULT_KEPT, &now, &mut rng).expect("opens");
	drop(network);
	let (first, second) = sync_in_memory(&mut phone, &mut laptop, now() + 1_000, (0, 1));
	first.expect("syncs");
	second.expect("syncs");
	let through = |library: &mut Library, at: u64| -> MailboxSyncedWith {
		let network = library.network(NetworkOptions::LOCAL).expect("starts");
		synced_once(library, &network, at)
	};
	let mut at = now() + 2_000;
	let mut files = Vec::new();
	for (n, lie) in [
		Lie::TamperedPayload,
		Lie::TamperedRecipe,
		Lie::WrongBlob,
		Lie::ForgedChange,
		Lie::Ends,
	]
	.into_iter()
	.enumerate()
	{
		let told = TOLD.contains(&lie);
		let seed = u8::try_from(n).expect("few") + 1;
		at += 1_000;
		note(&mut phone, &format!("note {seed}"), at, &mut rng);
		let size = 300 + usize::from(seed) * 100;
		files.push((
			add_file(&mut phone, (seed, size), at + 1, &mut rng),
			(seed, size),
		));
		// The phone sends them before the relay lies; the relay lies to the laptop.
		assert!(through(&mut phone, at + 2).synced.is_ok());
		let held = changes(&mut laptop);
		let phone_holds = changes(&mut phone);
		lying.tell(&[lie]);
		let synced = through(&mut laptop, at + 3);
		assert_eq!(synced.synced.is_err(), told, "{lie:?}: {synced:?}");
		let now = changes(&mut laptop);
		assert!(held.is_subset(&now), "{lie:?}");
		assert!(
			now.is_subset(&phone_holds.union(&held).copied().collect()),
			"{lie:?}"
		);
		lying.tell(&[]);
		assert!(through(&mut laptop, at + 4).synced.is_ok(), "{lie:?}");
		assert_eq!(changes(&mut laptop), changes(&mut phone), "{lie:?}");
	}
	assert_eq!(shows(&laptop), shows(&phone));
	for (content, (seed, size)) in files {
		assert_eq!(
			laptop
				.file_content(personal, &content, 1 << 20)
				.expect("reads"),
			Some(bytes(seed, size))
		);
	}
}
