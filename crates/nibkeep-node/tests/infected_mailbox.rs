//! An owner device of the person's that turned against them, at a mailbox of theirs
//! (`docs/spec/mailbox.md`, sections 5, 6, 8 and 9; `docs/spec/sync.md`, section 8): what its
//! requests do, and what the person's other devices must still hold. The relay is the
//! relay's own store, on a clock that the tests set, reached over pipes in this process.

use std::fs;

use nibkeep_base::{Hash, MailboxId, SpaceId};
use nibkeep_node::mailbox::{MailboxSession, MailboxState, Order};
use nibkeep_node::{
	DEFAULT_KEPT, Library, MailboxConnector, MailboxSyncedWith, Syncing, open_mailbox,
	sync_with_mailboxes,
};
use nibkeep_relay::mailbox::MailboxError;
use nibkeep_sync::{Holder as _, Holding};
use nibkeep_testkit::TestRng;

use crate::common::devices::bytes;
use crate::common::in_process::{Pipe, sync_in_memory};
use crate::common::mailboxes::{AT, DAY, InProcess, Relay, settings};
use crate::common::{now, own_key, own_record, pair_device, unique_folder, user_library};

/// The wait of the relay's mailboxes, in days.
const WAIT: u32 = 1;

/// The laptop, which opened the person's mailbox, the phone, which syncs with it, and the
/// tablet, which turned against the person: all three owner devices of the mailbox.
struct Person {
	laptop: Library,
	phone: Library,
	tablet: Library,
	relay: Relay,
	mailbox: MailboxId,
	personal: SpaceId,
	at: u64,
	rng: TestRng,
}

impl Person {
	fn new(test: &str) -> Self {
		let mut rng = TestRng::new(test);
		let mut laptop = user_library("Ada", "laptop", &mut rng);
		let mut phone = pair_device(&mut laptop, test, "phone", &mut rng);
		let mut tablet = pair_device(&mut laptop, test, "tablet", &mut rng);
		let at = now() + 1_000;
		let folder = nibkeep_testkit::empty_directory(
			env!("CARGO_TARGET_TMPDIR"),
			&unique_folder(&format!("{test}, relay")),
		);
		let relay = Relay::open(&folder, settings(WAIT, 4 << 20), at, [21; 32]);
		let mailbox = MailboxId::from_bytes([21; 16]);
		let link = relay.link(relay.token(mailbox, 1 << 30));
		let connector = InProcess::new(relay.endpoint(), &relay.store, laptop.endpoint());
		open_mailbox(
			&mut laptop,
			&connector,
			&link,
			DEFAULT_KEPT,
			&|| at,
			&mut rng,
		)
		.expect("opens");
		drop(connector.answered());
		let personal = laptop.personal_space();
		for other in [&mut phone, &mut tablet] {
			let (first, second) = sync_in_memory(&mut laptop, other, at, (1, 2));
			first.expect("syncs");
			second.expect("syncs");
		}
		let mut person = Self {
			laptop,
			phone,
			tablet,
			relay,
			mailbox,
			personal,
			at,
			rng,
		};
		// The owner devices are the person's three.
		person.through_mailbox(Device::Laptop);
		assert_eq!(person.state().owners.len(), 3);
		person
	}

	fn device(&mut self, device: Device) -> &mut Library {
		match device {
			Device::Laptop => &mut self.laptop,
			Device::Phone => &mut self.phone,
			Device::Tablet => &mut self.tablet,
		}
	}

	/// The time a little later, on the relay's clock too, carrying out what falls due.
	fn later(&mut self, by: u64) -> u64 {
		self.at += by;
		self.relay.tick(self.at);
		self.at
	}

	/// An honest device syncs with the mailboxes that it uses: the person's alone.
	fn through_mailbox(&mut self, device: Device) -> MailboxSyncedWith {
		let at = self.later(1_000);
		let endpoint = self.device(device).endpoint();
		let connector = InProcess::new(self.relay.endpoint(), &self.relay.store, endpoint);
		let library = self.device(device);
		let records = library
			.sync_records(TestRng::new(&format!("records at {at}")))
			.expect("records");
		let mut rng = TestRng::new(&format!("mailboxes at {at}"));
		let mut synced = sync_with_mailboxes(library, &connector, Some(&records), &|| at, &mut rng)
			.expect("syncs");
		drop(connector.answered());
		assert_eq!(synced.len(), 1, "{synced:?}");
		synced.remove(0)
	}

	/// The tablet connects to the person's mailbox, as any replica of theirs, and does what
	/// `requests` says.
	fn as_tablet<T>(
		&mut self,
		requests: impl FnOnce(&mut MailboxSession<'_, Pipe>) -> Result<T, nibkeep_node::SyncError>,
	) -> Result<T, nibkeep_node::SyncError> {
		self.as_infected(Device::Tablet, requests)
	}

	/// One of the person's devices connects to their mailbox, and does what `requests` says,
	/// as one that turned against them.
	fn as_infected<T>(
		&mut self,
		device: Device,
		requests: impl FnOnce(&mut MailboxSession<'_, Pipe>) -> Result<T, nibkeep_node::SyncError>,
	) -> Result<T, nibkeep_node::SyncError> {
		let at = self.later(1_000);
		let endpoint = self.device(device).endpoint();
		let connector = InProcess::new(self.relay.endpoint(), &self.relay.store, endpoint);
		let mut pipe = connector
			.reach_mailbox(self.relay.endpoint(), &AT.parse().expect("an address"))
			.expect("reaches the relay");
		let now = || at;
		let mailbox = self.mailbox;
		let holder = Syncing::new(self.device(device), &now);
		let outcome = MailboxSession::hello(&mut pipe, &holder, mailbox)
			.and_then(|mut session| requests(&mut session));
		drop(holder);
		drop(pipe);
		drop(connector.answered());
		outcome
	}

	/// The mailbox's state, as an owner device of the relay's own reads it.
	fn state(&self) -> MailboxState {
		let mut store = self.relay.store.clone();
		let caller = nibkeep_node::mailbox::Caller {
			mailbox: self.mailbox,
			key: own_key(&self.laptop).short(),
			endpoint: self.laptop.endpoint(),
		};
		let access = nibkeep_node::mailbox::Access {
			owner: true,
			may_return: false,
			logs: vec![self.personal],
			stands: vec![self.personal],
			takes: true,
		};
		nibkeep_node::mailbox::Mailboxes::state(&mut store, &caller, &access).expect("reads")
	}

	/// Whether the mailbox still holds a sealed blob of the personal space.
	fn holds_blob(&self, sealed: &Hash) -> Result<bool, MailboxError> {
		Ok(self
			.relay
			.store
			.blob(self.mailbox, self.personal, sealed)?
			.is_some())
	}
}

#[derive(Clone, Copy, Debug)]
enum Device {
	Laptop,
	Phone,
	Tablet,
}

/// Adds a file of `size` bytes made from `seed` to the personal space; returns its content's
/// hash.
fn add_file(library: &mut Library, (seed, size): (u8, usize), at: u64, rng: &mut TestRng) -> Hash {
	let folder = nibkeep_testkit::empty_directory(
		env!("CARGO_TARGET_TMPDIR"),
		&unique_folder("infected files"),
	);
	let path = folder.join(format!("file {seed}.bin"));
	fs::write(&path, bytes(seed, size)).expect("writes");
	let personal = library.personal_space();
	library
		.add_file(personal, &path, at, rng)
		.expect("adds")
		.content
}

/// The sealed blobs of the personal space that a library holds the keys of.
fn sealed_blobs(library: &mut Library) -> Vec<Hash> {
	let personal = library.personal_space();
	let now = || 0;
	Syncing::new(library, &now)
		.holdings(personal)
		.expect("lists")
		.into_iter()
		.filter_map(|holding| match holding {
			Holding::BlobKey { sealed, .. } => Some(sealed),
			_ => None,
		})
		.collect()
}

/// An infected owner device orders kept files released, which no honest device does: the
/// person's other owner devices cancel the order, as their records keep those files there,
/// so the files stay for the devices that lack them.
#[test]
fn an_owner_device_cancels_the_release_of_files_that_it_keeps() {
	let mut person = Person::new("infected release");
	let at = person.later(1_000);
	let personal = person.personal;
	let content = add_file(&mut person.laptop, (3, 4_000), at, &mut person.rng);
	person.through_mailbox(Device::Laptop);
	let blobs = sealed_blobs(&mut person.laptop);
	assert_eq!(blobs.len(), 1);
	assert!(person.holds_blob(&blobs[0]).expect("reads"));

	let order = Order::Release {
		log: personal,
		blobs: blobs.clone(),
	};
	let number = person
		.as_tablet(|session| session.order(order))
		.expect("orders")
		.expect("a number");
	// The laptop syncs within the wait, and cancels it.
	let synced = person.through_mailbox(Device::Laptop);
	assert_eq!(synced.upkeep.cancelled, [number], "{synced:?}");
	assert_eq!(person.state().orders.len(), 0);

	// Long after, the file is there still, and the phone, which never met the laptop since,
	// takes it.
	person.later(u64::from(WAIT) * DAY + 31 * DAY);
	assert!(person.holds_blob(&blobs[0]).expect("reads"));
	person.through_mailbox(Device::Phone);
	assert_eq!(sealed_blobs(&mut person.phone), blobs);
	assert_eq!(
		person
			.phone
			.file_content(personal, &content, 1 << 20)
			.expect("reads"),
		Some(bytes(3, 4_000))
	);
}

/// An infected owner device adds its own key to a log's access list, so that it may use the
/// log once it is no owner device: the next honest owner device's sync after its revocation
/// takes it off both, so the mailbox takes nothing more from it, though it may read until the
/// wait has passed.
#[test]
fn a_key_that_a_revoked_device_added_leaves_the_list_at_the_next_sync() {
	let mut person = Person::new("infected added key");
	let personal = person.personal;
	let own = own_key(&person.tablet).id();
	person
		.as_tablet(|session| session.add_key(personal, own))
		.expect("adds its key");
	let named = |state: &MailboxState| {
		state
			.logs
			.iter()
			.filter(|log| log.log == personal)
			.flat_map(|log| log.added.iter())
			.any(|added| added.key == own || added.by == own)
	};
	assert!(named(&person.state()));

	let at = person.later(1_000);
	let tablet = own_record(&person.tablet);
	person
		.laptop
		.revoke(&[tablet], at, &mut person.rng)
		.expect("revokes");
	let synced = person.through_mailbox(Device::Laptop);
	assert!(synced.upkeep.owners, "{synced:?}");
	let state = person.state();
	assert!(!state.owners.contains(&own));
	assert!(!named(&state), "{state:?}");
	assert!(
		state.leaving.iter().any(|leaving| leaving.key == own),
		"{state:?}"
	);
	// The relay refuses it at once, whatever it asks, and takes none of what it sends; it may
	// read for the wait alone, and say hello no more then.
	for ask in 0..4 {
		let refused = person.as_tablet(|session| match ask {
			0 => session.set_owners(vec![own]),
			1 => session.add_key(personal, own),
			2 => session.order(Order::Close).map(drop),
			_ => session.guest_pass().map(drop),
		});
		assert!(
			matches!(refused, Err(nibkeep_node::SyncError::Ended(_))),
			"{ask}: {refused:?}"
		);
	}
	let (logs, takes) = person
		.as_tablet(|session| {
			let welcome = session.welcome();
			Ok((welcome.logs.clone(), welcome.takes.clone()))
		})
		.expect("says hello");
	assert_eq!((logs, takes), (vec![personal], vec![]));
	person.later(u64::from(WAIT) * DAY + DAY);
	let state = person.state();
	assert!(state.leaving.is_empty(), "{state:?}");
	assert!(
		state.logs.iter().all(|log| log.leaving.is_empty()),
		"{state:?}"
	);
	let logs = person
		.as_tablet(|session| Ok(session.welcome().logs.clone()))
		.unwrap_or_default();
	assert!(logs.is_empty(), "{logs:?}");
}

/// An infected owner device sets the owner devices to itself alone, and orders the mailbox
/// closed. A device that was an owner device before it takes its place back at its next sync,
/// with the others, and cancels the order: the mailbox carries on, and brings the phone the
/// laptop's file. Once the person revokes the infected device, the mailbox refuses it.
#[test]
fn an_owner_device_cannot_take_the_mailbox_from_those_before_it() {
	let mut person = Person::new("infected owners");
	let at = person.later(1_000);
	let personal = person.personal;
	let content = add_file(&mut person.laptop, (4, 300), at, &mut person.rng);
	person.through_mailbox(Device::Laptop);

	let own = own_key(&person.tablet).id();
	let take = |person: &mut Person| {
		person
			.as_tablet(|session| {
				session.set_owners(vec![own])?;
				session.order(Order::Close)
			})
			.expect("sets the owners and orders the mailbox closed")
			.expect("a number")
	};
	let number = take(&mut person);
	assert_eq!(person.state().owners, [own]);
	let at = person.later(1_000);
	let late = add_file(&mut person.laptop, (7, 400), at, &mut person.rng);
	let synced = person.through_mailbox(Device::Laptop);
	// It takes its place back and syncs again: its person learns of it, and its file is there.
	let off = synced.notices.taken_off.clone().expect("taken off");
	assert_eq!((off.by, off.device.as_deref()), (own, Some("tablet")));
	assert!(off.older && off.returned, "{off:?}");
	assert!(synced.upkeep.owner && synced.upkeep.owners, "{synced:?}");
	assert_eq!(synced.upkeep.cancelled, [number], "{synced:?}");
	assert_eq!(synced.upkeep.failed, None);
	let sent: usize = synced
		.synced
		.as_ref()
		.expect("synced")
		.logs
		.iter()
		.map(|log| log.sent.blobs)
		.sum();
	assert_eq!(sent, 1, "{synced:?}");
	let state = person.state();
	assert_eq!(state.owners.len(), 3, "{state:?}");
	assert!(state.leaving.is_empty(), "{state:?}");
	assert_eq!(state.orders, []);

	person.later(u64::from(WAIT) * DAY + DAY);
	let synced = person.through_mailbox(Device::Phone);
	assert!(synced.synced.is_ok(), "{synced:?}");
	for (content, whole) in [(content, bytes(4, 300)), (late, bytes(7, 400))] {
		let held = person.phone.file_content(personal, &content, 1 << 20);
		assert_eq!(held.expect("reads"), Some(whole));
	}

	// It does it again, until the person revokes it: then it comes back no more.
	take(&mut person);
	let at = person.later(1_000);
	let tablet = own_record(&person.tablet);
	person
		.laptop
		.revoke(&[tablet], at, &mut person.rng)
		.expect("revokes");
	let synced = person.through_mailbox(Device::Laptop);
	assert!(synced.notices.taken_off.is_some_and(|off| off.returned));
	let state = person.state();
	assert!(!state.owners.contains(&own), "{state:?}");
	assert!(
		person
			.as_tablet(|session| session.set_owners(vec![own]))
			.is_err()
	);
	assert_eq!(person.state().owners, state.owners);
}

/// An infected owner device takes off one that became one after it. That one only takes from
/// the mailbox then, tells its person who did it and until when, and keeps the mailbox from
/// being closed by an objection; an owner device before the infected one brings it back.
#[test]
fn a_device_taken_off_by_one_before_it_waits_for_another_to_bring_it_back() {
	let mut person = Person::new("infected older owner");
	let own = own_key(&person.phone).id();
	let number = person
		.as_infected(Device::Phone, |session| {
			session.set_owners(vec![own])?;
			session.order(Order::Close)
		})
		.expect("sets the owners and orders the mailbox closed")
		.expect("a number");
	let at = person.later(1_000);
	add_file(&mut person.tablet, (8, 300), at, &mut person.rng);
	let synced = person.through_mailbox(Device::Tablet);
	let off = synced.notices.taken_off.clone().expect("taken off");
	assert_eq!((off.by, off.device.as_deref()), (own, Some("phone")));
	assert!(!off.older && !off.returned, "{off:?}");
	assert_eq!(off.until, person.state().leaving[0].until);
	assert_eq!(synced.upkeep.objected, [number], "{synced:?}");
	assert_eq!(synced.counts().expect("syncs").1, 0, "{synced:?}");
	assert_eq!(person.state().owners, [own]);

	// The order waits for the objection, past the wait; the laptop, older than both, brings
	// the tablet back, whose file then goes there.
	person.later(u64::from(WAIT) * DAY - 10_000);
	assert_eq!(person.state().orders[0].due, None);
	let synced = person.through_mailbox(Device::Laptop);
	assert!(synced.notices.taken_off.is_some_and(|off| off.returned));
	assert_eq!(synced.upkeep.cancelled, [number]);
	let synced = person.through_mailbox(Device::Tablet);
	assert_eq!(synced.notices.taken_off, None);
	assert!(synced.counts().expect("syncs").1 > 0, "{synced:?}");
}

/// The person revokes a stolen device on one that came after it, then on one that was before:
/// at the mailbox, as in the log, the first leaves the stolen device able to come back, and
/// the second does not.
#[test]
fn a_stolen_device_comes_back_no_more_once_an_older_one_revoked_it_too() {
	let mut person = Person::new("infected, removed by a younger one");
	let stolen = own_key(&person.phone).id();
	let [laptop, tablet] = [&person.laptop, &person.tablet].map(|library| own_key(library).id());
	let phone = own_record(&person.phone);
	let removal = |person: &Person| {
		let leaving = person.state().leaving;
		assert_eq!(leaving.len(), 1, "{leaving:?}");
		(leaving[0].key, leaving[0].by, leaving[0].older)
	};
	let at = person.later(1_000);
	person
		.tablet
		.revoke(&[phone], at, &mut person.rng)
		.expect("revokes");
	person.through_mailbox(Device::Tablet);
	assert_eq!(removal(&person), (stolen, tablet, true));
	// The laptop learns of it, and leaves it: the phone could revoke the tablet back.
	let synced = person.through_mailbox(Device::Laptop);
	assert!(!synced.upkeep.owners, "{synced:?}");
	assert_eq!(removal(&person), (stolen, tablet, true));

	let at = person.later(1_000);
	let until = person.state().leaving[0].until;
	person
		.laptop
		.revoke(&[phone], at, &mut person.rng)
		.expect("revokes");
	let synced = person.through_mailbox(Device::Laptop);
	assert!(synced.upkeep.owners, "{synced:?}");
	assert_eq!(removal(&person), (stolen, laptop, false));
	assert_eq!(person.state().leaving[0].until, until);
	assert!(
		person
			.as_infected(Device::Phone, |session| session.set_owners(vec![stolen]))
			.is_err()
	);
	assert_eq!(person.state().owners, [laptop, tablet]);
	// Once.
	let synced = person.through_mailbox(Device::Laptop);
	assert!(!synced.upkeep.owners, "{synced:?}");
}

/// A device that was away for long knows neither who was revoked nor who was added meanwhile:
/// its sync brings no revoked device back, and takes no new one off.
#[test]
fn a_device_that_was_away_undoes_nothing_of_what_the_others_set() {
	let mut person = Person::new("infected, a device away");
	let revoked = own_key(&person.tablet).id();
	let at = person.later(1_000);
	let tablet = own_record(&person.tablet);
	person
		.laptop
		.revoke(&[tablet], at, &mut person.rng)
		.expect("revokes");
	let added = pair_device(
		&mut person.laptop,
		"infected, a device away",
		"new",
		&mut person.rng,
	);
	let added = own_key(&added).id();
	person.through_mailbox(Device::Laptop);
	let before = person.state();
	assert!(before.owners.contains(&added) && !before.owners.contains(&revoked));

	let synced = person.through_mailbox(Device::Phone);
	assert!(synced.upkeep.owner, "{synced:?}");
	assert!(!synced.upkeep.owners, "{synced:?}");
	assert_eq!(synced.upkeep.logs, []);
	let after = person.state();
	assert_eq!((after.owners, after.logs), (before.owners, before.logs));
}

/// An infected owner device orders bad items that name a change of its own that no other
/// device holds yet, which the mailbox hides at once, then gives the change to the phone
/// directly: the phone's changes since build on it. The laptop cancels the order, which
/// NibKeep never makes, so the mailbox keeps taking them, and the laptop gets them there.
#[test]
fn an_owner_device_cancels_an_order_of_bad_items() {
	let mut person = Person::new("infected bad items");
	let personal = person.personal;
	let held = |person: &Person| -> Vec<Holding> {
		let mut store = person.relay.store.clone();
		let caller = nibkeep_node::mailbox::Caller {
			mailbox: person.mailbox,
			key: own_key(&person.laptop).short(),
			endpoint: person.laptop.endpoint(),
		};
		nibkeep_node::mailbox::Mailboxes::holdings(&mut store, &caller, personal).expect("lists")
	};
	let before = held(&person);
	let at = person.later(1_000);
	add_file(&mut person.tablet, (5, 200), at, &mut person.rng);
	person.through_mailbox(Device::Tablet);
	let mut items: Vec<[u8; 32]> = held(&person)
		.iter()
		.filter(|holding| matches!(holding, Holding::Change { .. }) && !before.contains(holding))
		.flat_map(|holding| {
			let Holding::Change {
				id, millis, depth, ..
			} = holding
			else {
				unreachable!()
			};
			[true, false].map(|complete| {
				nibkeep_sync::item_id(&Holding::Change {
					id: *id,
					millis: *millis,
					depth: *depth,
					complete,
				})
			})
		})
		.collect();
	items.sort_unstable();
	assert_ne!(items.len(), 0);
	let number = person
		.as_tablet(|session| {
			session.order(Order::BadItems {
				log: personal,
				items,
			})
		})
		.expect("orders")
		.expect("a number");
	let synced = person.through_mailbox(Device::Laptop);
	assert_eq!(synced.upkeep.cancelled, [number], "{synced:?}");

	// The wait passes; the tablet gives the phone its change, and the phone adds a file.
	person.later(u64::from(WAIT) * DAY + DAY);
	let at = person.later(1_000);
	let (first, second) = sync_in_memory(&mut person.tablet, &mut person.phone, at, (1, 2));
	first.expect("syncs");
	second.expect("syncs");
	let at = person.later(1_000);
	let content = add_file(&mut person.phone, (6, 300), at, &mut person.rng);
	person.through_mailbox(Device::Phone);
	person.through_mailbox(Device::Laptop);
	assert_eq!(
		person
			.laptop
			.file_content(personal, &content, 1 << 20)
			.expect("reads"),
		Some(bytes(6, 300))
	);
	// It holds every change that the phone holds, the tablet's among them.
	let changes = |library: &mut Library| -> Vec<Holding> {
		let now = || 0;
		Syncing::new(library, &now)
			.holdings(personal)
			.expect("lists")
			.into_iter()
			.filter(|holding| matches!(holding, Holding::Change { .. }))
			.collect()
	};
	assert_eq!(changes(&mut person.laptop), changes(&mut person.phone));
}
