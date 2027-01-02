//! Replicas that sync through mailboxes, stores on relays that hold no keys
//! (`docs/spec/sync.md`, section 8; `docs/spec/mailbox.md`; `docs/spec/identity.md`, section
//! 12): `TestMailbox` serves an in-memory relay's mailboxes at a mailbox endpoint on this
//! computer, and the libraries connect to it over localhost.

use std::fs;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use nibkeep_base::{Hash, MailboxId, SpaceId, StatementId};
use nibkeep_crypto::Ed25519SigningKey;
use nibkeep_model::{
	FieldDef, FieldName, Operation, Statement, TypeDef, TypeName, Value, ValueKind,
};
use nibkeep_net::testing::TestMailbox;
use nibkeep_node::mailbox::{MailboxSession, MailboxState, Mailboxes as _, Order, Plan, Token};
use nibkeep_node::{
	Address, DEFAULT_KEPT, ForwardsAlone, HeldUntil, Library, LinkKind, MailboxAsk, MailboxRecord,
	MailboxSyncedWith, MemberRole, NetworkOptions, NodeError, PlanEnded, Relay, Syncing, Unlocker,
	UsedMailbox, ask_mailbox, join_by_link, link_with_guest, mailbox_state, move_mailbox,
	open_mailbox, renew_mailbox, sync_with_mailboxes,
};
use nibkeep_relay::mailbox::Settings;
use nibkeep_relay::testing::{TestClock, mailboxes};
use nibkeep_testkit::{TestRng, free_port};

use crate::common::copies::{DESK, Devices, LAPTOP};
use crate::common::devices::bytes;
use crate::common::holders::{
	A_WHILE, Paired, Stops, Told, clock, hold, hold_for_a_while, paired, told, wait_until,
};
use crate::common::{
	forge, invite_member, now, own_key, own_record, pair_device, protection, sync_in_memory,
	unique_folder, user_library,
};

/// A type of the tests, with a title.
const BOOK: TypeName = TypeName::from_static("local.book");

fn name(text: &str) -> FieldName {
	text.parse().expect("a field")
}

fn text(text: &str) -> Value {
	Value::Text(text.to_owned())
}

/// The mailbox `n` of a relay, and the link that opens it, of 1 GiB.
pub(crate) fn mailbox_link<M>(
	relay: &TestMailbox<M>,
	n: u8,
) -> (MailboxId, nibkeep_node::mailbox::MailboxLink)
where
	M: nibkeep_node::mailbox::Mailboxes + Clone + Send + 'static,
{
	let mailbox = MailboxId::from_bytes([n; 16]);
	(mailbox, relay.link(relay.token(mailbox, 1 << 30)))
}

/// Opens the mailbox of `link` from `library`, keeping files of up to `kept` bytes for good.
pub(crate) fn open(
	library: &mut Library,
	link: &nibkeep_node::mailbox::MailboxLink,
	kept: u64,
	rng: &mut TestRng,
) -> MailboxRecord {
	let network = library.network(NetworkOptions::LOCAL).expect("starts");
	open_mailbox(library, &network, link, kept, &now, rng).expect("opens")
}

/// Syncs `library` with every mailbox that it uses, at `at`; each sync must succeed.
pub(crate) fn through_mailboxes(library: &mut Library, at: u64) -> Vec<MailboxSyncedWith> {
	let network = library.network(NetworkOptions::LOCAL).expect("starts");
	let records = library
		.sync_records(TestRng::new(&format!("records at {at}")))
		.expect("records");
	let mut rng = TestRng::new(&format!("mailboxes at {at}"));
	let synced =
		sync_with_mailboxes(library, &network, Some(&records), &|| at, &mut rng).expect("syncs");
	for with in &synced {
		assert!(with.synced.is_ok(), "{with:?}");
	}
	synced
}

/// The one mailbox that `library` uses.
fn the_mailbox(library: &Library) -> UsedMailbox {
	let mut used = library.mailboxes_in_use().expect("reads");
	assert_eq!(used.len(), 1, "{used:?}");
	used.remove(0)
}

/// The mailbox's state, as it answers `library`.
fn state(library: &mut Library) -> MailboxState {
	let used = the_mailbox(library);
	let network = library.network(NetworkOptions::LOCAL).expect("starts");
	mailbox_state(library, &network, &used, &now)
		.expect("reads the state")
		.state
}

/// The sealed blobs that a replica holds, of every space.
pub(crate) fn sealed_blobs(library: &Library) -> Vec<Hash> {
	let blobs = nibkeep_store::ReplicaBlobs::of(library.directory());
	(0..=u8::MAX)
		.flat_map(|byte| blobs.starting_with(&Hash::of(b"any"), byte).expect("lists"))
		.map(|(sealed, _)| sealed)
		.collect()
}

/// Adds a file of `size` bytes, made from `seed`, to a space; returns its content's hash.
fn add_file(library: &mut Library, space: SpaceId, (seed, size): (u8, usize), at: u64) -> Hash {
	let folder = nibkeep_testkit::empty_directory(
		env!("CARGO_TARGET_TMPDIR"),
		&unique_folder("mailbox files"),
	);
	let path = folder.join(format!("file {seed}.bin"));
	fs::write(&path, bytes(seed, size)).expect("writes");
	let mut rng = TestRng::new(&format!("file {seed}"));
	library
		.add_file(space, &path, at, &mut rng)
		.expect("adds")
		.content
}

/// Defines the book type in a space, and adds a book titled `title`; returns it.
fn add_book(
	library: &mut Library,
	space: SpaceId,
	title: &str,
	at: u64,
	rng: &mut TestRng,
) -> nibkeep_base::EntityId {
	let book =
		TypeDef::new(BOOK, 1).with_field(name("local.title"), FieldDef::new(ValueKind::Text));
	library.define_type(space, &book, at, rng).expect("defines");
	library
		.create_entity(
			space,
			&[BOOK],
			vec![(name("local.title"), text(title))],
			at + 1,
			rng,
		)
		.expect("creates")
}

#[test]
fn two_devices_never_online_together_sync_a_change_and_files_through_a_mailbox() {
	let relay = TestMailbox::start(&[1; 32]);
	two_devices_sync_through(&relay, "through a mailbox", |mailbox, log, sealed| {
		relay.mailboxes().blob(mailbox, log, sealed)
	});
}

/// The same through the relay's own store, in a folder, as `nibrelay` keeps mailboxes.
#[test]
fn two_devices_never_online_together_sync_a_change_and_files_through_a_relays_store() {
	let folder = nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), "relay's store, S1");
	let clock = TestClock::at(now());
	let store = mailboxes(&folder, Settings::default(), &clock).expect("opens");
	let relay = TestMailbox::serve(&[11; 32], store.clone());
	two_devices_sync_through(&relay, "through a relay's store", |mailbox, log, sealed| {
		store.blob(mailbox, log, sealed).expect("reads")
	});
	// What the store counted as it went is what it holds.
	for (counted, recounted) in store.counted_and_recounted().expect("counts").into_values() {
		assert_eq!(counted, recounted);
	}
}

/// A folder that two devices commit to, never online together, syncs whole through a mailbox:
/// each pulls what the other committed, and edits made apart merge.
#[test]
fn a_folders_commits_reach_the_other_device_through_a_mailbox() {
	let relay = TestMailbox::start(&[26; 32]);
	let (_, link) = mailbox_link(&relay, 1);
	let files: [(&str, &[u8]); 2] = [
		("list.md", b"one\ntwo\nthree\nfour\nfive\n"),
		("src/main.rs", b"fn main() {}\n"),
	];
	let mut devices = Devices::new("through a mailbox", 2, &files);
	let mut rng = TestRng::new("a folder through a mailbox");
	open(&mut devices.libraries[LAPTOP], &link, 1_000, &mut rng);
	// The desk learns of the mailbox in the last sync that the two have with each other.
	devices.sync(LAPTOP, DESK);
	let sync = |devices: &mut Devices, device: usize| {
		let at = devices.tick();
		through_mailboxes(&mut devices.libraries[device], at);
	};

	devices.write(LAPTOP, "src/lib.rs", b"//! New.\n");
	devices.rename(LAPTOP, "src/main.rs", "src/bin.rs");
	devices.edit(LAPTOP, "list.md", b"ONE\ntwo\nthree\nfour\nfive\n");
	sync(&mut devices, LAPTOP);
	// The desk edits the same file before it hears of that.
	devices.write(DESK, "list.md", b"one\ntwo\nthree\nfour\nFIVE\n");
	sync(&mut devices, DESK);
	devices.update(DESK);
	let merged = "ONE\ntwo\nthree\nfour\nFIVE\n";
	assert_eq!(devices.read(DESK, "list.md"), merged);
	assert_eq!(devices.read(DESK, "src/lib.rs"), "//! New.\n");
	assert_eq!(devices.read(DESK, "src/bin.rs"), "fn main() {}\n");
	assert!(!devices.holds(DESK, "src/main.rs"));
	devices.commit(DESK);
	sync(&mut devices, DESK);

	sync(&mut devices, LAPTOP);
	devices.update(LAPTOP);
	assert_eq!(devices.read(LAPTOP, "list.md"), merged);
	for device in [LAPTOP, DESK] {
		devices.assert_clean(device);
	}
	assert_eq!(devices.tree_paths(LAPTOP), devices.tree_paths(DESK));
}

/// What is not committed goes from device to device alone, and holds up no sync with a mailbox.
#[test]
fn drafts_go_to_no_mailbox() {
	let relay = TestMailbox::start(&[35; 32]);
	let (_, link) = mailbox_link(&relay, 1);
	let mut devices = Devices::new("drafts and a mailbox", 2, &[("list.md", b"one\n")]);
	let mut rng = TestRng::new("drafts and a mailbox");
	open(&mut devices.libraries[LAPTOP], &link, 1_000, &mut rng);
	devices.sync(LAPTOP, DESK);
	devices.write(LAPTOP, "list.md", b"one, edited\n");
	devices.status(LAPTOP);
	let told = |devices: &Devices| {
		let desk = &devices.libraries[DESK];
		(desk
			.saves()
			.expect("the person's")
			.on_other_devices(desk.personal_space(), devices.folder))
		.expect("lists")
		.len()
	};
	for (syncs, comes) in [(false, 0), (true, 1)] {
		if syncs {
			devices.sync(LAPTOP, DESK);
		}
		for device in [LAPTOP, DESK, LAPTOP] {
			let at = devices.tick();
			through_mailboxes(&mut devices.libraries[device], at);
		}
		assert_eq!(told(&devices), comes);
	}
}

/// Two replicas of one user, never online at the same time once the second has learnt of
/// the mailbox, sync a change and files through `relay`'s mailbox: a small file kept, a large
/// one temporary, as the record says. `blob` reads a sealed blob that the mailbox holds, with
/// whether it is a kept file.
fn two_devices_sync_through<M>(
	relay: &TestMailbox<M>,
	test: &str,
	blob: impl Fn(MailboxId, SpaceId, &Hash) -> Option<(Vec<u8>, bool)>,
) where
	M: nibkeep_node::mailbox::Mailboxes + Clone + Send + 'static,
{
	let mut rng = TestRng::new(test);
	let mut phone = user_library("Ada", "phone", &mut rng);
	let mut laptop = pair_device(&mut phone, test, "laptop", &mut rng);
	let (mailbox, link) = mailbox_link(relay, 1);
	let personal = phone.personal_space();
	// The phone opens the mailbox, which keeps files of up to 1,000 bytes for good.
	let record = open(&mut phone, &link, 1_000, &mut rng);
	assert_eq!(
		(record.mailbox, record.relay, record.kept),
		(mailbox, relay.endpoint(), 1_000)
	);
	assert_eq!(
		phone
			.named_mailboxes(personal)
			.expect("reads")
			.into_iter()
			.map(|named| named.record)
			.collect::<Vec<_>>(),
		vec![record]
	);
	// The laptop learns of it in one last sync with the phone; from here on, the two are
	// never online at the same time.
	let (first, second) = sync_in_memory(&mut phone, &mut laptop, now() + 1_000, (0, 1));
	first.expect("syncs");
	second.expect("syncs");
	let used = the_mailbox(&laptop);
	assert!(used.own);
	assert_eq!(used.logs, vec![personal]);

	let book = add_book(
		&mut phone,
		personal,
		"Leviathan Wakes",
		now() + 2_000,
		&mut rng,
	);
	let small = add_file(&mut phone, personal, (1, 400), now() + 3_000);
	let large = add_file(&mut phone, personal, (2, 5_000), now() + 4_000);
	let synced = through_mailboxes(&mut phone, now() + 5_000);
	assert_eq!(synced.len(), 1);
	assert!(synced[0].upkeep.owner);
	assert_eq!(synced[0].upkeep.logs, vec![personal]);
	assert!(synced[0].counts().expect("synced").1 > 0);
	// The mailbox holds both sealed files: the small one kept, the large one temporary.
	let mut held: Vec<(usize, bool)> = sealed_blobs(&phone)
		.iter()
		.filter_map(|sealed| blob(mailbox, personal, sealed))
		.map(|(bytes, kept)| (bytes.len(), kept))
		.collect();
	held.sort_unstable();
	assert_eq!(held.len(), 2, "{held:?}");
	assert!(held[0].0 <= 1_000 && held[0].1, "{held:?}");
	assert!(held[1].0 > 1_000 && !held[1].1, "{held:?}");

	let synced = through_mailboxes(&mut laptop, now() + 6_000);
	assert!(synced[0].upkeep.owner, "the phone made both devices owners");
	assert!(synced[0].counts().expect("synced").0 > 0);
	assert!(
		laptop
			.entity(personal, book, crate::common::this_day())
			.expect("a space")
			.is_some()
	);
	for (content, (seed, size)) in [(small, (1, 400)), (large, (2, 5_000))] {
		assert_eq!(
			laptop
				.file_content(personal, &content, 1 << 20)
				.expect("reads"),
			Some(bytes(seed, size))
		);
	}
	// What the laptop does comes back the same way.
	let back = add_file(&mut laptop, personal, (3, 300), now() + 7_000);
	through_mailboxes(&mut laptop, now() + 8_000);
	through_mailboxes(&mut phone, now() + 9_000);
	assert_eq!(
		phone.file_content(personal, &back, 1 << 20).expect("reads"),
		Some(bytes(3, 300))
	);
}

#[test]
fn a_space_learned_through_the_mailbox_is_neither_removed_nor_a_failure() {
	let mut rng = TestRng::new("a space learned through a mailbox");
	let mut phone = user_library("Ada", "phone", &mut rng);
	let mut laptop = pair_device(
		&mut phone,
		"a space learned through a mailbox",
		"laptop",
		&mut rng,
	);
	let relay = TestMailbox::start(&[5; 32]);
	let (_, link) = mailbox_link(&relay, 5);
	let record = open(&mut phone, &link, DEFAULT_KEPT, &mut rng);
	let (first, second) = sync_in_memory(&mut phone, &mut laptop, now() + 1_000, (0, 1));
	first.expect("syncs");
	second.expect("syncs");
	// From here on the two are never online together. The phone makes a space and puts it
	// in the mailbox; the laptop learns of the space from the personal space's log, through
	// the mailbox, and holds it empty until its next sync there, which brings it. Neither
	// sync fails, nor orders the space's log removed.
	let trip = phone
		.create_space("Trip", now() + 2_000, &mut rng)
		.expect("makes");
	phone
		.name_mailbox(trip, &record, now() + 3_000, &mut rng)
		.expect("names");
	through_mailboxes(&mut phone, now() + 4_000);
	let mut at = now() + 5_000;
	for _ in 0..2 {
		let synced = through_mailboxes(&mut laptop, at);
		assert!(
			!synced[0]
				.upkeep
				.ordered
				.iter()
				.any(|(_, order)| matches!(order, Order::RemoveLog { .. })),
			"{synced:?}"
		);
		at += 1_000;
	}
	assert!(
		!state(&mut laptop)
			.orders
			.iter()
			.any(|open| matches!(open.order, Order::RemoveLog { .. }))
	);
	assert_eq!(laptop.named_mailboxes(trip).expect("reads").len(), 1);
	// The phone lists the laptop, which asked through the mailbox, and sends the listing at
	// its next sync; the laptop then uses the mailbox for the space too.
	through_mailboxes(&mut phone, at);
	through_mailboxes(&mut phone, at + 1_000);
	through_mailboxes(&mut laptop, at + 2_000);
	assert!(the_mailbox(&laptop).logs.contains(&trip));
}

/// Purges a book that `laptop`, an owner device, adds to `personal`, and checks that its
/// syncs with the mailbox order the purge once, from `at`; returns the time they reached.
fn a_purge_is_ordered_once(
	laptop: &mut Library,
	personal: SpaceId,
	mut at: u64,
	rng: &mut TestRng,
) -> u64 {
	// A purge that counts is ordered once: not before the mailbox holds it, then once.
	let book = add_book(laptop, personal, "Leviathan wakes", at, rng);
	at += 1_000;
	through_mailboxes(laptop, at);
	laptop
		.purge(
			personal,
			book,
			&name("local.title"),
			Some(&text("Leviathan wakes")),
			at + 1,
			rng,
		)
		.expect("purges");
	let mut purges = Vec::new();
	for _ in 0..3 {
		at += 1_000;
		let synced = through_mailboxes(laptop, at);
		purges.extend(
			synced[0]
				.upkeep
				.ordered
				.iter()
				.filter(|(_, order)| matches!(order, Order::Purge { .. }))
				.cloned(),
		);
	}
	assert_eq!(purges.len(), 1, "{purges:?}");
	let read = state(laptop);
	assert_eq!(
		read.orders
			.iter()
			.filter(|open| matches!(open.order, Order::Purge { .. }))
			.count(),
		1
	);
	at
}

#[test]
fn a_purge_that_a_restore_undid_is_no_longer_ordered() {
	let mut devices = crate::common::devices::Devices::new("a purge undone", true);
	let laptop = devices.pair("laptop", None);
	let (photo, _) = devices.add(laptop, "photo.jpg", &bytes(7, 2_000));
	devices.sync(laptop, 0);
	let relay = TestMailbox::start(&[8; 32]);
	let (_, link) = mailbox_link(&relay, 8);
	let at = devices.tick();
	let network = devices.libraries[laptop]
		.network(NetworkOptions::LOCAL)
		.expect("starts");
	open_mailbox(
		&mut devices.libraries[laptop],
		&network,
		&link,
		DEFAULT_KEPT,
		&|| at,
		&mut devices.rng,
	)
	.expect("opens");
	drop(network);
	devices.sync(laptop, 0);
	// The laptop purges the photo and orders the mailbox to carry the purge out.
	let space = devices.personal();
	let at = devices.tick();
	devices.libraries[laptop]
		.purge(
			space,
			photo,
			&nibkeep_std::CONTENT,
			None,
			at,
			&mut devices.rng,
		)
		.expect("purges");
	let mut ordered = Vec::new();
	for _ in 0..2 {
		let at = devices.tick();
		ordered.extend(
			through_mailboxes(&mut devices.libraries[laptop], at)[0]
				.upkeep
				.ordered
				.iter()
				.map(|(number, _)| *number),
		);
	}
	assert_eq!(ordered.len(), 1);
	// The NAS, an archive node, kept what the purge destroyed, and stops the purge: the
	// restore counts, the purge keeps nothing purged, and the NAS, an owner device too,
	// cancels the order as it syncs with the mailbox.
	devices.sync(laptop, 0);
	let waiting = devices.libraries[0].waiting_purges().expect("lists");
	assert_eq!(waiting.len(), 1);
	let at = devices.tick();
	devices.libraries[0]
		.stop_purge(&waiting, at, &mut devices.rng)
		.expect("stops it");
	let at = devices.tick();
	let synced = through_mailboxes(&mut devices.libraries[0], at);
	assert_eq!(synced[0].upkeep.cancelled, ordered, "{synced:?}");
	// Nor does the laptop, which takes the restore through the mailbox, order it again.
	let at = devices.tick();
	through_mailboxes(&mut devices.libraries[laptop], at);
	let at = devices.tick();
	let synced = through_mailboxes(&mut devices.libraries[laptop], at);
	assert_eq!(synced[0].upkeep.ordered, [], "{synced:?}");
	assert!(
		!state(&mut devices.libraries[laptop])
			.orders
			.iter()
			.any(|open| matches!(open.order, Order::Purge { .. }))
	);
}

#[test]
fn an_owner_device_keeps_the_mailbox_in_step() {
	let mut rng = TestRng::new("mailbox upkeep");
	let mut laptop = user_library("Ada", "laptop", &mut rng);
	let phone = pair_device(&mut laptop, "mailbox upkeep", "phone", &mut rng);
	let relay = TestMailbox::start(&[2; 32]);
	let (_, link) = mailbox_link(&relay, 2);
	let personal = laptop.personal_space();
	let record = open(&mut laptop, &link, DEFAULT_KEPT, &mut rng);
	let mut at = now() + 1_000;
	through_mailboxes(&mut laptop, at);
	// The owner devices are the user's two, the laptop, which paired the phone, first, and the
	// personal space's log lists nobody else.
	let owners = vec![own_key(&laptop).id(), own_key(&phone).id()];
	let read = state(&mut laptop);
	assert_eq!(read.owners, owners);
	assert_eq!(
		read.logs
			.iter()
			.map(|log| (log.log, log.list.len()))
			.collect::<Vec<_>>(),
		vec![(personal, 0)]
	);

	// A device paired later is an owner device from the next sync on, and one revoked is
	// none from the sync after its revocation.
	let tablet = pair_device(&mut laptop, "mailbox upkeep", "tablet", &mut rng);
	at += 1_000;
	assert!(through_mailboxes(&mut laptop, at)[0].upkeep.owners);
	assert_eq!(state(&mut laptop).owners.len(), 3);
	laptop
		.revoke(&[own_record(&tablet)], at + 1, &mut rng)
		.expect("revokes");
	at += 1_000;
	assert!(through_mailboxes(&mut laptop, at)[0].upkeep.owners);
	assert_eq!(state(&mut laptop).owners, owners);
	at += 1_000;
	assert!(!through_mailboxes(&mut laptop, at)[0].upkeep.owners);

	at = a_purge_is_ordered_once(&mut laptop, personal, at, &mut rng);

	// An order to remove a log that a space still names is cancelled.
	let used = the_mailbox(&laptop);
	let network = laptop.network(NetworkOptions::LOCAL).expect("starts");
	let made = ask_mailbox(
		&mut laptop,
		&network,
		&used,
		&MailboxAsk::RemoveLogs(vec![personal]),
		&now,
	)
	.expect("orders");
	drop(network);
	assert_eq!(made.len(), 1);
	at += 1_000;
	let synced = through_mailboxes(&mut laptop, at);
	assert_eq!(synced[0].upkeep.cancelled, made);
	assert!(
		!state(&mut laptop)
			.orders
			.iter()
			.any(|open| matches!(open.order, Order::RemoveLog { .. }))
	);

	// A space put in the mailbox has its log there, and once it is taken out, its log is
	// ordered removed after the next sync, once.
	let trip = laptop.create_space("Trip", at, &mut rng).expect("makes");
	laptop
		.name_mailbox(trip, &record, at + 1, &mut rng)
		.expect("names");
	at += 1_000;
	let synced = through_mailboxes(&mut laptop, at);
	assert!(synced[0].upkeep.logs.contains(&trip));
	assert!(state(&mut laptop).logs.iter().any(|log| log.log == trip));
	assert!(
		laptop
			.unname_mailbox(trip, record.mailbox, at + 1, &mut rng)
			.expect("takes out")
	);
	at += 1_000;
	let synced = through_mailboxes(&mut laptop, at);
	assert_eq!(
		synced[0].upkeep.ordered,
		vec![(
			synced[0].upkeep.ordered[0].0,
			Order::RemoveLog { log: trip }
		)]
	);
	at += 1_000;
	let synced = through_mailboxes(&mut laptop, at);
	assert_eq!(synced[0].upkeep.ordered, []);
	assert_eq!(synced[0].upkeep.cancelled, [0_u64; 0]);
}

/// Ada and Bo, each on a laptop, share a space, in which Ada is an admin and Bo `role`; Ada
/// opened a mailbox and put the space in it, and Bo knows.
struct Shared {
	ada: Library,
	bo: Library,
	bo_member: nibkeep_base::EntityId,
	space: SpaceId,
	relay: TestMailbox,
	mailbox: MailboxId,
	at: u64,
	rng: TestRng,
}

fn shared(test: &str, role: MemberRole) -> Shared {
	let mut rng = TestRng::new(test);
	let mut ada = user_library("Ada", "laptop", &mut rng);
	let mut bo = user_library("Bo", "laptop", &mut rng);
	let space = ada.create_space("Trip", now(), &mut rng).expect("makes");
	let bo_member = invite_member(&mut ada, (space, role), &mut bo, now() + 1_000);
	let relay = TestMailbox::start(&[3; 32]);
	let (mailbox, link) = mailbox_link(&relay, 3);
	let record = open(&mut ada, &link, DEFAULT_KEPT, &mut rng);
	ada.name_mailbox(space, &record, now() + 2_000, &mut rng)
		.expect("names");
	let (first, second) = sync_in_memory(&mut ada, &mut bo, now() + 3_000, (0, 1));
	first.expect("syncs");
	second.expect("syncs");
	Shared {
		ada,
		bo,
		bo_member,
		space,
		relay,
		mailbox,
		at: now() + 4_000,
		rng,
	}
}

#[test]
fn two_people_share_a_space_through_a_mailbox_that_one_owns() {
	let Shared {
		mut ada,
		mut bo,
		bo_member,
		space,
		relay: _relay,
		mut at,
		..
	} = shared("a shared space through a mailbox", MemberRole::Editor);
	// Bo uses Ada's mailbox for the space alone, as Ada is a member there.
	let used = the_mailbox(&bo);
	assert!(!used.own);
	assert_eq!(used.owner_name.as_deref(), Some("Ada"));
	assert_eq!(used.logs, vec![space]);
	assert!(used.spaces.iter().all(|used| used.by_other));
	assert!(the_mailbox(&ada).spaces.iter().all(|used| !used.by_other));

	let from_ada = add_file(&mut ada, space, (4, 600), at);
	at += 1_000;
	through_mailboxes(&mut ada, at);
	// The space's log lists Bo's replica, and the personal space's nobody.
	let read = state(&mut ada);
	let bo_key = own_key(&bo).id();
	let lists: Vec<(SpaceId, Vec<_>)> = read
		.logs
		.iter()
		.map(|log| (log.log, log.list.clone()))
		.collect();
	assert!(lists.contains(&(space, vec![bo_key])), "{lists:?}");
	assert!(
		lists.contains(&(ada.personal_space(), Vec::new())),
		"{lists:?}"
	);

	at += 1_000;
	let synced = through_mailboxes(&mut bo, at);
	assert!(!synced[0].upkeep.owner);
	assert_eq!(
		synced[0]
			.synced
			.as_ref()
			.expect("synced")
			.logs
			.iter()
			.map(|log| log.space)
			.collect::<Vec<_>>(),
		vec![space]
	);
	assert_eq!(
		bo.file_content(space, &from_ada, 1 << 20).expect("reads"),
		Some(bytes(4, 600))
	);
	let from_bo = add_file(&mut bo, space, (5, 700), at + 1);
	at += 1_000;
	through_mailboxes(&mut bo, at);
	at += 1_000;
	through_mailboxes(&mut ada, at);
	assert_eq!(
		ada.file_content(space, &from_bo, 1 << 20).expect("reads"),
		Some(bytes(5, 700))
	);

	// Once Bo is removed, the list no longer names Bo's replica.
	ada.remove_member(space, bo_member, at, &mut TestRng::new("removes"))
		.expect("removes");
	at += 1_000;
	through_mailboxes(&mut ada, at);
	let read = state(&mut ada);
	assert!(
		read.logs
			.iter()
			.any(|log| log.log == space && log.list.is_empty()),
		"{read:?}"
	);
}

/// Orders a mailbox something as `library`, an owner device; the order's number.
fn order_as(library: &mut Library, relay: &TestMailbox, mailbox: MailboxId, order: Order) -> u64 {
	let network = library.network(NetworkOptions::LOCAL).expect("starts");
	let mut connection = network
		.connect_mailbox(
			relay.endpoint(),
			&relay.addresses(),
			Duration::from_secs(10),
		)
		.expect("connects");
	let syncing = Syncing::new(library, &now);
	let mut session = MailboxSession::hello(&mut connection, &syncing, mailbox).expect("hello");
	let number = session.order(order).expect("orders").expect("taken");
	session.end().expect("ends");
	drop(syncing);
	connection.close();
	number
}

#[test]
fn a_member_objects_to_the_release_of_a_file_that_nothing_replaced() {
	let Shared {
		mut ada,
		mut bo,
		space,
		relay,
		mailbox,
		mut at,
		..
	} = shared("an objection to a release", MemberRole::Viewer);
	let before = sealed_blobs(&ada);
	add_file(&mut ada, space, (6, 800), at);
	for library in [&mut ada, &mut bo] {
		at += 1_000;
		through_mailboxes(library, at);
	}
	let blobs: Vec<Hash> = (sealed_blobs(&ada).into_iter())
		.filter(|sealed| !before.contains(sealed))
		.collect();
	assert_eq!(blobs.len(), 1);
	// An infected device of Ada's, an owner device, has the mailbox release it.
	let order = Order::Release { log: space, blobs };
	let number = order_as(&mut ada, &relay, mailbox, order);
	for objected in [vec![number], Vec::new()] {
		at += 1_000;
		assert_eq!(
			through_mailboxes(&mut bo, at)[0].upkeep.objected,
			objected,
			"once"
		);
	}
	let read = state(&mut ada);
	assert_eq!(read.orders[0].due, None);
	// Ada's own device cancels it.
	at += 1_000;
	assert_eq!(
		through_mailboxes(&mut ada, at)[0].upkeep.cancelled,
		[number]
	);
	assert_eq!(state(&mut ada).orders, []);
}

#[test]
fn a_replica_objects_to_an_order_of_a_purge_that_does_not_count() {
	let Shared {
		mut ada,
		mut bo,
		space,
		relay,
		mailbox,
		mut at,
		mut rng,
		..
	} = shared("an objection", MemberRole::Editor);
	let book = add_book(&mut ada, space, "Leviathan wakes", at, &mut rng);
	at += 1_000;
	through_mailboxes(&mut ada, at);
	at += 1_000;
	through_mailboxes(&mut bo, at);
	// Bo, an editor, purges a value that Ada wrote: a purge that does not count.
	bo.purge(
		space,
		book,
		&name("local.title"),
		Some(&text("Leviathan wakes")),
		at + 1,
		&mut rng,
	)
	.expect("purges");
	let before = relay.mailboxes().changes(mailbox, space);
	at += 1_000;
	through_mailboxes(&mut bo, at);
	let purge = relay
		.mailboxes()
		.changes(mailbox, space)
		.into_iter()
		.find(|change| !before.contains(change))
		.expect("the purge came");
	// An infected device of Ada's, an owner device, orders the mailbox to carry it out.
	let order = Order::Purge {
		log: space,
		change: purge,
	};
	let number = order_as(&mut ada, &relay, mailbox, order);
	// Bo objects as it syncs, once, which stops the order.
	at += 1_000;
	assert_eq!(
		through_mailboxes(&mut bo, at)[0].upkeep.objected,
		vec![number]
	);
	at += 1_000;
	assert_eq!(
		through_mailboxes(&mut bo, at)[0].upkeep.objected,
		[0_u64; 0]
	);
	let read = state(&mut ada);
	let order = read
		.orders
		.iter()
		.find(|open| open.number == number)
		.expect("the order stands");
	assert_eq!(order.due, None);
	assert_eq!(order.objections, vec![own_key(&bo).id()]);
	// Ada's own device, once it holds the purge, cancels the order.
	at += 1_000;
	through_mailboxes(&mut ada, at);
	at += 1_000;
	assert_eq!(
		through_mailboxes(&mut ada, at)[0].upkeep.cancelled,
		vec![number]
	);
}

#[test]
fn only_an_admin_names_a_mailbox_and_two_stand_at_most() {
	let Shared {
		mut ada,
		mut bo,
		space,
		relay,
		mut at,
		mut rng,
		..
	} = shared("records of mailboxes", MemberRole::Editor);
	let named = ada.named_mailboxes(space).expect("reads");
	assert_eq!(named.len(), 1);
	let first = named[0].record.clone();
	let other = |n: u8| MailboxRecord {
		mailbox: MailboxId::from_bytes([n; 16]),
		..first.clone()
	};
	// An editor may not put the space in a mailbox.
	assert!(matches!(
		bo.name_mailbox(space, &other(10), at, &mut rng),
		Err(NodeError::AdminsOnly(_))
	));
	// An editor's record, written as an infected device could, counts nowhere.
	let directory = bo.library_directory().expect("a folder").to_owned();
	let entity = bo.named_mailboxes(space).expect("reads").remove(0).entity;
	drop(bo);
	forge(
		&directory,
		&Unlocker::Passphrase("battery staple"),
		(
			space,
			vec![Operation::assert(Statement::new(
				StatementId::random(&mut rng),
				entity,
				name("org.nibkeep.mailbox"),
				Value::Text(other(11).to_string()),
			))],
		),
		(None, at),
		&mut rng,
	);
	let mut bo = Library::open(&directory, &Unlocker::Passphrase("battery staple")).expect("opens");
	at += 1_000;
	let (first_sync, second_sync) = sync_in_memory(&mut bo, &mut ada, at, (0, 1));
	first_sync.expect("syncs");
	second_sync.expect("syncs");
	for library in [&ada, &bo] {
		let named: Vec<MailboxRecord> = library
			.named_mailboxes(space)
			.expect("reads")
			.into_iter()
			.map(|named| named.record)
			.collect();
		assert_eq!(named, vec![first.clone()]);
	}
	// Two stand: a third is refused, and changing the size of one replaces it.
	ada.name_mailbox(space, &other(12), at + 1, &mut rng)
		.expect("names a second");
	assert!(matches!(
		ada.name_mailbox(space, &other(13), at + 2, &mut rng),
		Err(NodeError::TwoMailboxes)
	));
	let smaller = MailboxRecord {
		kept: 10,
		..first.clone()
	};
	ada.name_mailbox(space, &smaller, at + 3, &mut rng)
		.expect("replaces");
	let named: Vec<MailboxRecord> = ada
		.named_mailboxes(space)
		.expect("reads")
		.into_iter()
		.map(|named| named.record)
		.collect();
	assert_eq!(named, vec![other(12), smaller.clone()]);
	// Of more than two that count, as replicas that wrote at once make, the two of the
	// earliest changes stand: a third, forged by an admin's device, is skipped.
	let directory = ada.library_directory().expect("a folder").to_owned();
	let own = ada.named_mailboxes(space).expect("reads")[0].entity;
	drop(ada);
	forge(
		&directory,
		&Unlocker::Passphrase("battery staple"),
		(
			space,
			vec![Operation::assert(Statement::new(
				StatementId::random(&mut rng),
				own,
				name("org.nibkeep.mailbox"),
				Value::Text(other(14).to_string()),
			))],
		),
		(None, at + 4),
		&mut rng,
	);
	let ada = Library::open(&directory, &Unlocker::Passphrase("battery staple")).expect("opens");
	let named: Vec<MailboxRecord> = ada
		.named_mailboxes(space)
		.expect("reads")
		.into_iter()
		.map(|named| named.record)
		.collect();
	assert_eq!(named, vec![other(12), smaller]);
	drop(relay);
}

#[test]
fn a_retraction_on_ones_own_record_takes_no_mailbox_away() {
	// A viewer retracts the space's record of the mailbox in a change scoped to their own
	// member record, and an editor supersedes it by a statement there: governance lets both
	// count, as they touch only the author's own record, and neither removes the record.
	for (role, supersedes) in [(MemberRole::Viewer, false), (MemberRole::Editor, true)] {
		let Shared {
			mut ada,
			bo,
			bo_member,
			space,
			relay,
			mailbox,
			mut at,
			mut rng,
		} = shared(&format!("own retraction by a {role:?}"), role);
		let named = ada.named_mailboxes(space).expect("reads").remove(0);
		let operation = if supersedes {
			Operation::Assert {
				statement: Statement::new(
					StatementId::random(&mut rng),
					bo_member,
					name("org.nibkeep.seen"),
					text("a change"),
				),
				supersedes: std::collections::BTreeSet::from([named.statement]),
				any_entity: false,
			}
		} else {
			Operation::Retract {
				entity: Some(bo_member),
				statements: std::collections::BTreeSet::from([named.statement]),
			}
		};
		let directory = bo.library_directory().expect("a folder").to_owned();
		drop(bo);
		forge(
			&directory,
			&Unlocker::Passphrase("battery staple"),
			(space, vec![operation]),
			(None, at),
			&mut rng,
		);
		let mut bo =
			Library::open(&directory, &Unlocker::Passphrase("battery staple")).expect("opens");
		at += 1_000;
		let (first_sync, second_sync) = sync_in_memory(&mut bo, &mut ada, at, (0, 1));
		first_sync.expect("syncs");
		second_sync.expect("syncs");
		for library in [&ada, &bo] {
			let named: Vec<MailboxId> = library
				.named_mailboxes(space)
				.expect("reads")
				.into_iter()
				.map(|named| named.record.mailbox)
				.collect();
			assert_eq!(named, vec![mailbox], "{role:?}");
		}
		// So Ada's device, an owner device, orders no removal of the space's log.
		at += 1_000;
		let synced = through_mailboxes(&mut ada, at);
		assert!(
			!synced[0]
				.upkeep
				.ordered
				.iter()
				.any(|(_, order)| matches!(order, Order::RemoveLog { .. })),
			"{role:?}: {synced:?}"
		);
		drop(relay);
	}
}

#[test]
fn the_personal_space_says_where_a_mailbox_of_ones_own_is_and_that_it_is() {
	let mut rng = TestRng::new("whose mailbox");
	let mut ada = user_library("Ada", "laptop", &mut rng);
	let mut bo = user_library("Bo", "laptop", &mut rng);
	let space = ada.create_space("Trip", now(), &mut rng).expect("makes");
	invite_member(&mut ada, (space, MemberRole::Admin), &mut bo, now() + 1_000);
	// Bo, an admin, names Ada's mailbox in the space, with an address of no relay, before
	// Ada names it in her personal space.
	let relay = TestMailbox::start(&[3; 32]);
	let (mailbox, link) = mailbox_link(&relay, 3);
	let wrong = MailboxRecord {
		relay: link.relay,
		at: "127.0.0.1:9".parse().expect("an address"),
		mailbox,
		owner: ada.user_id(),
		kept: DEFAULT_KEPT,
	};
	bo.name_mailbox(space, &wrong, now() + 2_000, &mut rng)
		.expect("names");
	let (first, second) = sync_in_memory(&mut bo, &mut ada, now() + 3_000, (0, 1));
	first.expect("syncs");
	second.expect("syncs");
	let network = ada.network(NetworkOptions::LOCAL).expect("starts");
	let record = open_mailbox(
		&mut ada,
		&network,
		&link,
		DEFAULT_KEPT,
		&|| now() + 4_000,
		&mut rng,
	)
	.expect("opens");
	drop(network);
	// Ada's personal space says where it is, whatever an earlier record elsewhere says.
	let used = the_mailbox(&ada);
	assert!(used.own);
	assert_eq!(used.at, record.at);
	through_mailboxes(&mut ada, now() + 5_000);

	// Bo names in the space a mailbox of his own, on a relay of his, as Ada's; and the relay
	// answers Ada's device as an owner device, as Bo set it to.
	let other_relay = TestMailbox::start(&[7; 32]);
	let (other, other_link) = mailbox_link(&other_relay, 7);
	let bos = open(&mut bo, &other_link, DEFAULT_KEPT, &mut rng);
	bo.name_mailbox(
		space,
		&MailboxRecord {
			owner: ada.user_id(),
			..bos.clone()
		},
		now() + 6_000,
		&mut rng,
	)
	.expect("names");
	let network = bo.network(NetworkOptions::LOCAL).expect("starts");
	let mut connection = network
		.connect_mailbox(
			other_relay.endpoint(),
			&other_relay.addresses(),
			Duration::from_secs(10),
		)
		.expect("connects");
	let ada_key = own_key(&ada).id();
	let bo_key = own_key(&bo).id();
	let syncing = Syncing::new(&mut bo, &now);
	let mut session = MailboxSession::hello(&mut connection, &syncing, other).expect("hello");
	session.set_owners(vec![bo_key, ada_key]).expect("sets");
	session.end().expect("ends");
	drop(syncing);
	connection.close();
	drop(network);
	let (first, second) = sync_in_memory(&mut bo, &mut ada, now() + 7_000, (0, 1));
	first.expect("syncs");
	second.expect("syncs");
	// Ada's device uses it for the space, as another's, and keeps nothing in step there.
	let used = ada.mailboxes_in_use().expect("reads");
	let bos_used = used
		.iter()
		.find(|used| used.mailbox == other)
		.expect("uses Bo's");
	assert!(!bos_used.own);
	assert_eq!(bos_used.logs, vec![space]);
	let synced = through_mailboxes(&mut ada, now() + 8_000);
	let with = synced
		.iter()
		.find(|with| with.mailbox.mailbox == other)
		.expect("synced");
	assert!(!with.upkeep.owner, "{with:?}");
	assert!(!with.upkeep.owners, "{with:?}");
	drop((relay, other_relay));
}

#[test]
fn a_mailbox_whose_owner_is_no_member_is_not_used() {
	let Shared {
		mut ada,
		mut bo,
		bo_member,
		space,
		mut at,
		mut rng,
		..
	} = shared("an owner who left", MemberRole::Admin);
	assert_eq!(bo.mailboxes_in_use().expect("reads").len(), 1);
	// Bo, an admin, puts the space in a mailbox of someone who is no member there.
	let named = bo.named_mailboxes(space).expect("reads").remove(0).record;
	let stranger = MailboxRecord {
		mailbox: MailboxId::from_bytes([20; 16]),
		owner: nibkeep_base::EntityId::from_bytes([21; 16]),
		..named
	};
	bo.name_mailbox(space, &stranger, at, &mut rng)
		.expect("names");
	assert_eq!(bo.named_mailboxes(space).expect("reads").len(), 2);
	let used = bo.mailboxes_in_use().expect("reads");
	assert_eq!(used.len(), 1);
	assert_eq!(used[0].owner, ada.user_id());
	// Once Ada leaves the space, Bo no longer uses Ada's mailbox.
	at += 1_000;
	let (first, second) = sync_in_memory(&mut bo, &mut ada, at, (0, 1));
	first.expect("syncs");
	second.expect("syncs");
	let ada_member = bo
		.members(space)
		.expect("lists")
		.into_iter()
		.find(|member| member.record != bo_member)
		.expect("Ada")
		.record;
	bo.remove_member(space, ada_member, at + 1, &mut rng)
		.expect("removes");
	assert_eq!(bo.mailboxes_in_use().expect("reads"), []);
}

#[test]
fn a_mailbox_of_a_member_through_a_group_with_no_role_is_not_used() {
	let mut rng = TestRng::new("an owner through a group");
	let mut mona = user_library("Mona", "laptop", &mut rng);
	let mut sam = user_library("Sam", "phone", &mut rng);
	let mut at = now() + 100_000;
	let household = mona
		.create_group("Household", at, &mut rng)
		.expect("makes it");
	let family = mona
		.create_space("Family", at + 100, &mut rng)
		.expect("makes it");
	at += 2_000;
	invite_member(&mut mona, (household, MemberRole::Editor), &mut sam, at);
	at += 2_000;
	mona.add_group(family, household, MemberRole::Editor, at, &mut rng)
		.expect("adds the group");
	// Mona names a mailbox of Sam's in the family, of which Sam is a member through the
	// household.
	let record = MailboxRecord {
		relay: [1; 32],
		at: "127.0.0.1:9".parse().expect("an address"),
		mailbox: MailboxId::from_bytes([30; 16]),
		owner: sam.user_id(),
		kept: DEFAULT_KEPT,
	};
	mona.name_mailbox(family, &record, at + 100, &mut rng)
		.expect("names");
	let used = mona.mailboxes_in_use().expect("reads");
	assert_eq!(used.len(), 1, "{used:?}");
	// Once the household's role in the family is none, the household gives Sam no role there.
	mona.remove_group(family, household, at + 200, &mut rng)
		.expect("takes it out");
	assert_eq!(mona.mailboxes_in_use().expect("reads"), []);
}

#[test]
fn a_link_carries_a_guest_pass_for_the_relay_of_a_mailbox_in_use() {
	let mut rng = TestRng::new("a guest pass");
	let mut phone = user_library("Ada", "phone", &mut rng);
	let relay = TestMailbox::start(&[4; 32]);
	let (_, link) = mailbox_link(&relay, 4);
	open(&mut phone, &link, DEFAULT_KEPT, &mut rng);
	let network = phone.network(NetworkOptions::LOCAL).expect("starts");
	// A link whose relay is on another host carries no pass.
	let elsewhere: Relay = "https://relay.example.org".parse().expect("a relay");
	let made = link_with_guest(
		&mut phone,
		&network,
		(LinkKind::Pair, Some(elsewhere)),
		&now,
	)
	.expect("makes a link");
	assert_eq!(made.guest, None);
	// One whose relay is on the mailbox's host carries one, which the joiner presents.
	let same: Relay = "https://127.0.0.1:8443".parse().expect("a relay");
	let made = link_with_guest(&mut phone, &network, (LinkKind::Pair, Some(same)), &now)
		.expect("makes a link");
	let guest = made.guest.clone().expect("a pass");
	assert_eq!(guest.relay, relay.endpoint());
	let shown = made.to_string();
	assert!(shown.contains("&guest="), "{shown}");
	let read: nibkeep_node::Link = shown.parse().expect("reads");
	assert_eq!(read, made);
	let joining = nibkeep_node::Joining::new("laptop", "nib", &mut rng).expect("names");
	let joiner_network = joining.network(NetworkOptions::LOCAL).expect("starts");
	let code = nibkeep_node::PairingCode::generate(&mut rng);
	let directory = nibkeep_testkit::empty_directory(
		env!("CARGO_TARGET_TMPDIR"),
		&unique_folder("guest joiner"),
	);
	// Nobody shows the code, so pairing fails; but the pass was presented first.
	let joined = join_by_link(
		&directory,
		joining,
		&joiner_network,
		(&code, &read),
		&protection(),
		&now,
		&mut rng,
	);
	assert!(joined.is_err());
	assert!(
		relay
			.mailboxes()
			.forwards(&joiner_network.endpoint())
			.is_some()
	);
}

#[test]
fn the_holder_of_the_sync_role_syncs_with_the_mailboxes() {
	let devices = paired("a holder through a mailbox");
	let mut rng = TestRng::new("a holder through a mailbox");
	let relay = TestMailbox::start(&[5; 32]);
	let (_, link) = mailbox_link(&relay, 5);
	// The laptop opens the mailbox, and the desk learns of it.
	{
		let mut laptop = devices.laptop.open().expect("opens");
		let mut desk = devices.desk.open().expect("opens");
		open(&mut laptop, &link, DEFAULT_KEPT, &mut rng);
		let (first, second) = sync_in_memory(&mut laptop, &mut desk, clock(), (0, 1));
		first.expect("syncs");
		second.expect("syncs");
	}
	// While the desk is away, the laptop leaves a file in the mailbox.
	let content = {
		let mut laptop = devices.laptop.open().expect("opens");
		let personal = laptop.personal_space();
		let content = add_file(&mut laptop, personal, (6, 800), clock());
		through_mailboxes(&mut laptop, clock());
		content
	};
	// The desk takes the role, and syncs with the mailbox.
	let stop = AtomicBool::new(false);
	let on_desk = Told::default();
	std::thread::scope(|scope| {
		scope.spawn(|| hold(&devices.desk, free_port(), &stop, &on_desk));
		let _stops = Stops(&stop);
		wait_until("the desk syncs with the mailbox", || {
			told(&on_desk, "Mailbox(", "synced: Ok(")
		});
		stop.store(true, Ordering::SeqCst);
	});
	let mut desk = devices.desk.open().expect("opens");
	let personal = desk.personal_space();
	assert_eq!(
		desk.file_content(personal, &content, 1 << 20)
			.expect("reads"),
		Some(bytes(6, 800))
	);
	let records = desk.sync_records(TestRng::new("records")).expect("records");
	let recorded = records.mailboxes().expect("reads");
	assert_eq!(recorded.len(), 1);
	assert!(
		recorded
			.values()
			.all(|record| record.error.is_none() && record.received > 0)
	);
	// A relay that is not reached is a sync of that mailbox that failed, and the rest goes on.
	drop(relay);
	let network = desk.network(NetworkOptions::LOCAL).expect("starts");
	let synced = sync_with_mailboxes(&mut desk, &network, Some(&records), &clock, &mut rng)
		.expect("syncs the rest");
	assert_eq!(synced.len(), 1);
	assert!(
		matches!(synced[0].synced, Err(NodeError::NotReached { .. })),
		"{:?}",
		synced[0].synced
	);
	let recorded = records.mailboxes().expect("reads");
	assert!(recorded.values().all(|record| record.error.is_some()));
}

/// A laptop and a desk that use one mailbox on `relay`, in which the laptop left a file that
/// the desk has not seen: the devices, and the file's content.
fn a_file_left_in_a_mailbox(name: &str, relay: &TestMailbox) -> (Paired, Hash) {
	let devices = paired(name);
	let mut rng = TestRng::new(name);
	let (_, link) = mailbox_link(relay, 5);
	let mut laptop = devices.laptop.open().expect("opens");
	{
		let mut desk = devices.desk.open().expect("opens");
		open(&mut laptop, &link, DEFAULT_KEPT, &mut rng);
		let (first, second) = sync_in_memory(&mut laptop, &mut desk, clock(), (0, 1));
		first.expect("syncs");
		second.expect("syncs");
	}
	let personal = laptop.personal_space();
	let content = add_file(&mut laptop, personal, (6, 800), clock());
	through_mailboxes(&mut laptop, clock());
	(devices, content)
}

/// Whether the desk of `devices` holds the file `content`, as [`a_file_left_in_a_mailbox`]
/// made it.
fn desk_holds(devices: &Paired, content: &Hash) -> bool {
	let desk = devices.desk.open().expect("opens");
	let read = desk
		.file_content(desk.personal_space(), content, 1 << 20)
		.expect("reads");
	read == Some(bytes(6, 800))
}

#[test]
fn a_holder_for_a_while_that_finds_nobody_syncs_with_its_mailboxes_and_lets_go() {
	let relay = TestMailbox::start(&[6; 32]);
	let (devices, content) = a_file_left_in_a_mailbox("for a while, a mailbox", &relay);
	let on_desk = Told::default();
	let (why, took) = hold_for_a_while(&devices.desk, Vec::new(), A_WHILE, &on_desk);
	assert!(told(&on_desk, "Mailbox(", "synced: Ok("), "{on_desk:?}");
	assert_eq!(why, HeldUntil::Settled, "it was not alone");
	assert!(took < A_WHILE, "let go once settled, after {took:?}");
	assert!(desk_holds(&devices, &content), "the file came");
}

#[test]
fn a_holder_for_a_while_that_finds_a_device_syncs_with_its_mailboxes_too() {
	let relay = TestMailbox::start(&[7; 32]);
	let name = "for a while, a device and a mailbox";
	let (devices, _) = a_file_left_in_a_mailbox(name, &relay);
	let laptop = devices.laptop.open().expect("opens").endpoint();
	let port = free_port();
	let known = vec![(laptop, vec![SocketAddr::from((Ipv4Addr::LOCALHOST, port))])];
	let stop = AtomicBool::new(false);
	let (on_laptop, on_desk) = (Told::default(), Told::default());
	let (why, took) = std::thread::scope(|scope| {
		scope.spawn(|| hold(&devices.laptop, port, &stop, &on_laptop));
		let _stops = Stops(&stop);
		wait_until("the laptop's holder starts", || {
			told(&on_laptop, "started", "")
		});
		hold_for_a_while(&devices.desk, known, A_WHILE, &on_desk)
	});
	assert!(told(&on_desk, "Synced(", "synced: Ok("), "{on_desk:?}");
	assert!(told(&on_desk, "Mailbox(", "synced: Ok("), "{on_desk:?}");
	assert_eq!(why, HeldUntil::Settled);
	assert!(took < A_WHILE, "let go once settled, after {took:?}");
}

#[test]
fn a_holder_for_a_while_ends_a_call_to_a_mailbox_at_its_end() {
	let relay = TestMailbox::start(&[8; 32]);
	let (devices, _) = a_file_left_in_a_mailbox("for a while, a silent relay", &relay);
	// At the relay's address, nothing answers any more, so that the call waits for seconds.
	let at: SocketAddr = relay.at().parse().expect("an address");
	drop(relay);
	// The relay's endpoint may close its socket a moment after it is dropped.
	let mut silent = None;
	wait_until("the relay's port is free", || {
		silent = UdpSocket::bind(at).ok();
		silent.is_some()
	});
	let on_desk = Told::default();
	let time = Duration::from_secs(5);
	let (why, took) = hold_for_a_while(&devices.desk, Vec::new(), time, &on_desk);
	drop(silent);
	assert_eq!(why, HeldUntil::Ended);
	assert!(
		took < time + Duration::from_secs(5),
		"the call ended at the end, after {took:?}"
	);
}

/// A mailbox is reached over UDP alone, which some networks block: where nothing answers, a
/// device says so, as its other connections may work there.
#[test]
fn a_mailbox_that_does_not_answer_says_that_it_needs_udp() {
	let mut rng = TestRng::new("a silent mailbox");
	let mut phone = user_library("Ada", "phone", &mut rng);
	let relay = TestMailbox::start(&[31; 32]);
	let (_, mut link) = mailbox_link(&relay, 31);
	// What a firewall that drops UDP leaves of the relay.
	let silent = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("binds");
	link.at = silent.local_addr().expect("an address").to_string();
	let network = phone.network(NetworkOptions::LOCAL).expect("starts");
	let opened = open_mailbox(&mut phone, &network, &link, DEFAULT_KEPT, &now, &mut rng);
	assert!(
		matches!(&opened, Err(NodeError::NotReached { why, .. }) if why.contains("UDP")),
		"{opened:?}"
	);
}

/// What a relay refuses, a device tells of in the words of a mailbox: nothing of pairing or
/// of a device that was revoked, which a relay knows nothing of.
fn told_of_the_mailbox(refused: &NodeError, relay: &TestMailbox) {
	let text = refused.to_string();
	assert!(text.contains(&relay.at()), "{text}");
	for wrong in ["paired", "revoked", "other device ended"] {
		assert!(!text.contains(wrong), "{text}");
	}
}

#[test]
fn a_link_that_the_relay_refuses_is_told_as_such() {
	let mut rng = TestRng::new("refused links");
	let mut phone = user_library("Ada", "phone", &mut rng);
	let mut other = user_library("Bob", "phone", &mut rng);
	let relay = TestMailbox::start(&[32; 32]);
	let (mailbox, link) = mailbox_link(&relay, 32);
	// A service, whose tokens the relay does not take, as its operator lists no issuer.
	let stranger = Ed25519SigningKey::from_bytes(&[33; 32]);
	let of_the_stranger = |serial, storage| {
		let plan = Plan::lasting(storage);
		let token = Token::sign_plan(
			&stranger,
			&relay.endpoint(),
			mailbox,
			serial,
			plan,
			u64::MAX,
		);
		relay.link(token)
	};
	let network = phone.network(NetworkOptions::LOCAL).expect("starts");

	// Of an issuer that the relay does not take.
	let unlisted = of_the_stranger(1, 1 << 30);
	// Opened by another person's device.
	let (_, taken) = mailbox_link(&relay, 33);
	open(&mut other, &taken, DEFAULT_KEPT, &mut rng);
	for link in [&unlisted, &taken] {
		let refused = open_mailbox(&mut phone, &network, link, DEFAULT_KEPT, &now, &mut rng)
			.expect_err("refuses");
		assert!(
			matches!(refused, NodeError::MailboxLinkRefused(_)),
			"{refused:?}"
		);
		told_of_the_mailbox(&refused, &relay);
	}
	assert_eq!(phone.mailboxes_in_use().expect("reads"), Vec::new());

	// One that expired, by the relay's clock.
	let clock = relay.mailboxes().now();
	relay.mailboxes().set_now(clock + 2 * DAY);
	let expired = open_mailbox(&mut phone, &network, &link, DEFAULT_KEPT, &now, &mut rng);
	assert!(
		matches!(expired, Err(NodeError::MailboxLinkRefused(_))),
		"{expired:?}"
	);

	// A renewal that the relay refuses is told alike.
	let (_, link) = mailbox_link(&relay, 32);
	open(&mut phone, &link, DEFAULT_KEPT, &mut rng);
	let renewal = of_the_stranger(2, 2 << 30);
	let refused = renew_mailbox(&mut phone, &network, &renewal, &now).expect_err("refuses");
	assert!(
		matches!(refused, NodeError::MailboxLinkRefused(_)),
		"{refused:?}"
	);
	told_of_the_mailbox(&refused, &relay);
}

#[test]
fn a_mailbox_that_refuses_the_device_is_told_as_such() {
	let mut rng = TestRng::new("a refused device");
	let mut phone = user_library("Ada", "phone", &mut rng);
	let relay = TestMailbox::start(&[34; 32]);
	let (_, link) = mailbox_link(&relay, 34);
	open(&mut phone, &link, DEFAULT_KEPT, &mut rng);
	// The relay keeps no such mailbox, as one that was closed.
	let gone = UsedMailbox {
		mailbox: MailboxId::from_bytes([35; 16]),
		..the_mailbox(&phone)
	};
	let network = phone.network(NetworkOptions::LOCAL).expect("starts");
	let refused = mailbox_state(&mut phone, &network, &gone, &now).expect_err("refuses");
	assert!(
		matches!(refused, NodeError::MailboxRefused(_)),
		"{refused:?}"
	);
	told_of_the_mailbox(&refused, &relay);
	let synced = nibkeep_node::sync_with_mailbox(&mut phone, &network, gone, None, &now, &mut rng);
	assert!(
		matches!(synced.synced, Err(NodeError::MailboxRefused(_))),
		"{:?}",
		synced.synced
	);
}

/// A day, in milliseconds.
const DAY: u64 = 86_400_000;

/// The relay's own store in a folder of the test's, on a clock at [`now`].
fn relays_store(test: &str) -> (nibkeep_relay::mailbox::MailboxStore, TestClock) {
	let folder = nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), test);
	let clock = TestClock::at(now());
	let store = mailboxes(&folder, Settings::default(), &clock).expect("opens");
	(store, clock)
}

/// Whether `library` holds `entity` in its personal space.
fn holds(library: &Library, entity: nibkeep_base::EntityId) -> bool {
	library
		.entity(library.personal_space(), entity, crate::common::this_day())
		.expect("a space")
		.is_some()
}

#[test]
fn a_mailbox_whose_plan_ended_is_only_taken_from_until_a_link_renews_it() {
	let test = "a plan that ended";
	let mut rng = TestRng::new(test);
	let (store, clock) = relays_store("relay's store, plan ended");
	let relay = TestMailbox::serve(&[21; 32], store.clone());
	let mut phone = user_library("Ada", "phone", &mut rng);
	let mut laptop = pair_device(&mut phone, test, "laptop", &mut rng);
	let (mailbox, link) = mailbox_link(&relay, 21);
	let personal = phone.personal_space();
	open(&mut phone, &link, DEFAULT_KEPT, &mut rng);
	let (first, second) = sync_in_memory(&mut phone, &mut laptop, now() + 1_000, (0, 1));
	first.expect("syncs");
	second.expect("syncs");
	let early = add_book(
		&mut phone,
		personal,
		"Caliban's War",
		now() + 2_000,
		&mut rng,
	);
	through_mailboxes(&mut phone, now() + 3_000);

	// The plan ends: the phone's sync sends nothing, and tells when the mailbox goes.
	let ends = clock.now() + 1_000;
	let ended = Plan {
		storage: Some(1 << 30),
		forwards: true,
		ends: Some(ends),
	};
	let ending = relay.plan_token(mailbox, 2, ended);
	assert_eq!(
		store.renew(&ending, &relay.endpoint()).expect("renews"),
		nibkeep_relay::mailbox::Renewal::Renewed
	);
	clock.advance(1_000);
	let late = add_book(
		&mut phone,
		personal,
		"Abaddon's Gate",
		now() + 4_000,
		&mut rng,
	);
	let synced = through_mailboxes(&mut phone, now() + 5_000);
	assert_eq!(
		synced[0].notices.ended,
		Some(PlanEnded {
			ended: ends,
			destroys: ends + 30 * DAY,
		})
	);
	assert_eq!(synced[0].counts(), Ok((0, 0)));
	// The laptop still takes what the mailbox holds.
	let synced = through_mailboxes(&mut laptop, now() + 6_000);
	assert!(synced[0].notices.ended.is_some());
	assert!(synced[0].counts().expect("synced").0 > 0);
	assert!(holds(&laptop, early));
	assert!(!holds(&laptop, late));

	// A link of the relay's renews the plan; one of a mailbox that the phone does not use
	// renews none.
	let network = phone.network(NetworkOptions::LOCAL).expect("starts");
	let other = relay.link(relay.plan_token(MailboxId::from_bytes([9; 16]), 3, ended));
	assert!(matches!(
		renew_mailbox(&mut phone, &network, &other, &now),
		Err(NodeError::WhichMailbox(_))
	));
	let renewal = relay.link(relay.plan_token(mailbox, 3, Plan::lasting(2 << 30)));
	let state = renew_mailbox(&mut phone, &network, &renewal, &now).expect("renews");
	assert_eq!(
		(state.storage, state.forwards, state.ends, state.destroys),
		(Some(2 << 30), true, None, None)
	);
	// Again, it changes nothing.
	renew_mailbox(&mut phone, &network, &renewal, &now).expect("says hello");
	drop(network);
	let synced = through_mailboxes(&mut phone, now() + 7_000);
	assert_eq!(synced[0].notices.ended, None);
	assert!(synced[0].counts().expect("synced").1 > 0);
	through_mailboxes(&mut laptop, now() + 8_000);
	assert!(holds(&laptop, late));
}

#[test]
fn a_mailbox_whose_plan_only_forwards_takes_nothing_and_is_no_failure() {
	let test = "a plan that only forwards";
	let mut rng = TestRng::new(test);
	let (store, clock) = relays_store("relay's store, forwards alone");
	let relay = TestMailbox::serve(&[25; 32], store.clone());
	let mut phone = user_library("Ada", "phone", &mut rng);
	let mut laptop = pair_device(&mut phone, test, "laptop", &mut rng);
	let mailbox = MailboxId::from_bytes([25; 16]);
	let personal = phone.personal_space();
	let link = relay.link(relay.plan_token(mailbox, 1, Plan::forwarding()));
	open(&mut phone, &link, DEFAULT_KEPT, &mut rng);
	let (first, second) = sync_in_memory(&mut phone, &mut laptop, now() + 1_000, (0, 1));
	first.expect("syncs");
	second.expect("syncs");
	let book = add_book(&mut phone, personal, "Tiamat", now() + 2_000, &mut rng);
	let synced_phone = through_mailboxes(&mut phone, now() + 3_000);
	assert_eq!(
		synced_phone[0].notices.forwards_alone,
		Some(ForwardsAlone { empties: None })
	);
	assert_eq!(synced_phone[0].counts(), Ok((0, 0)));
	// It knows the person's devices and the log, so that the relay forwards for them.
	let read = state(&mut phone);
	assert_eq!((read.storage, read.used, read.owners.len()), (None, 0, 2));
	assert_eq!(read.logs.len(), 1);
	for device in [&mut laptop, &mut phone] {
		let synced = through_mailboxes(device, now() + 4_000);
		assert_eq!(synced[0].notices.ended, None);
		assert!(store.forwards(&device.endpoint()).expect("reads"));
	}
	assert!(!holds(&laptop, book));

	// With a plan that keeps, it takes; and with none again, the person's devices still take
	// what it holds, until the relay lets it go.
	for (serial, plan) in [(2, Plan::lasting(1 << 30)), (3, Plan::forwarding())] {
		let network = phone.network(NetworkOptions::LOCAL).expect("starts");
		let link = relay.link(relay.plan_token(mailbox, serial, plan));
		renew_mailbox(&mut phone, &network, &link, &now).expect("renews");
		drop(network);
		if serial == 2 {
			let synced = through_mailboxes(&mut phone, now() + 5_000);
			assert!(synced[0].counts().expect("syncs").1 > 0);
			assert_eq!(synced[0].notices.forwards_alone, None);
		}
	}
	let late = add_book(&mut phone, personal, "Auberon", now() + 6_000, &mut rng);
	let synced = through_mailboxes(&mut phone, now() + 7_000);
	assert_eq!(synced[0].counts(), Ok((0, 0)));
	let synced = through_mailboxes(&mut laptop, now() + 8_000);
	assert_eq!(
		synced[0].notices.forwards_alone,
		Some(ForwardsAlone {
			empties: Some(clock.now() + 30 * DAY)
		})
	);
	assert!(holds(&laptop, book));
	assert!(!holds(&laptop, late));
}

#[test]
fn a_mailbox_moved_to_another_relay_is_synced_there_once_its_records_name_it() {
	let test = "a moved mailbox";
	let mut rng = TestRng::new(test);
	// Both relays keep the mailbox, as its operator copied it to the new one.
	let (store, _clock) = relays_store("relay's store, moved");
	let old = TestMailbox::serve(&[22; 32], store.clone());
	let new = TestMailbox::serve(&[23; 32], store.clone());
	let mut phone = user_library("Ada", "phone", &mut rng);
	let mut laptop = pair_device(&mut phone, test, "laptop", &mut rng);
	let (mailbox, link) = mailbox_link(&old, 22);
	let personal = phone.personal_space();
	open(&mut phone, &link, DEFAULT_KEPT, &mut rng);
	let (first, second) = sync_in_memory(&mut phone, &mut laptop, now() + 1_000, (0, 1));
	first.expect("syncs");
	second.expect("syncs");
	through_mailboxes(&mut laptop, now() + 2_000);

	// A relay that does not keep the mailbox takes no move.
	let used = the_mailbox(&phone);
	let network = phone.network(NetworkOptions::LOCAL).expect("starts");
	let records = phone
		.sync_records(TestRng::new("records of the move"))
		.expect("records");
	let nowhere = TestMailbox::start(&[24; 32]);
	let nowhere_at: Address = nowhere.at().parse().expect("an address");
	assert!(
		move_mailbox(
			&mut phone,
			&network,
			(&used, Some(&records)),
			(nowhere.endpoint(), &nowhere_at),
			&|| now() + 3_000,
			&mut rng,
		)
		.is_err()
	);
	assert_eq!(the_mailbox(&phone).relay, old.endpoint());

	// The phone moves its records to the new relay, and leaves them at the old one.
	let at: Address = new.at().parse().expect("an address");
	let moved = move_mailbox(
		&mut phone,
		&network,
		(&used, Some(&records)),
		(new.endpoint(), &at),
		&|| now() + 4_000,
		&mut rng,
	)
	.expect("moves");
	drop(network);
	assert_eq!(moved.moved, vec![personal]);
	assert_eq!(moved.left, Vec::<SpaceId>::new());
	assert!(moved.old.synced.is_ok(), "{:?}", moved.old);
	let used = the_mailbox(&phone);
	assert_eq!(
		(used.relay, used.mailbox, &used.at),
		(new.endpoint(), mailbox, &at)
	);
	// The laptop, which syncs only with the mailbox, learns of the move at the old relay.
	through_mailboxes(&mut laptop, now() + 5_000);
	assert_eq!(the_mailbox(&laptop).relay, new.endpoint());
	// The new relay takes the tokens of the plan's issuer, but only those that are for itself:
	// a renewal link for the old relay renews nothing any more, and the phone says so.
	let issuer = Ed25519SigningKey::from_bytes(&[22; 32]);
	assert_eq!(issuer.verifying_key().as_bytes(), &old.endpoint());
	assert!(store.trust(&old.endpoint()).expect("lists"));
	let outdated = old.link(old.plan_token(mailbox, 2, Plan::lasting(3 << 30)));
	let renewal = new.link(Token::sign_plan(
		&issuer,
		&new.endpoint(),
		mailbox,
		2,
		Plan::lasting(2 << 30),
		u64::MAX,
	));
	// From then on both sync at the new one, as the old one keeps the mailbox no more.
	drop(old);
	let network = phone.network(NetworkOptions::LOCAL).expect("starts");
	assert!(matches!(
		renew_mailbox(&mut phone, &network, &outdated, &now),
		Err(NodeError::WhichMailbox(_))
	));
	let state = renew_mailbox(&mut phone, &network, &renewal, &now).expect("renews");
	assert_eq!(state.storage, Some(2 << 30));
	drop(network);
	let book = add_book(&mut phone, personal, "Cibola Burn", now() + 6_000, &mut rng);
	through_mailboxes(&mut phone, now() + 7_000);
	through_mailboxes(&mut laptop, now() + 8_000);
	assert!(holds(&laptop, book));
	assert_eq!(
		phone
			.named_mailboxes(personal)
			.expect("reads")
			.into_iter()
			.map(|named| (named.record.relay, named.record.mailbox))
			.collect::<Vec<_>>(),
		vec![(new.endpoint(), mailbox)]
	);
}
