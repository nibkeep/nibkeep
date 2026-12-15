//! An owner device of the person's that turned against them, at a mailbox of theirs
//! (`docs/spec/mailbox.md`, sections 5, 6 and 8; `docs/spec/sync.md`, section 8): what its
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
		let at = self.later(1_000);
		let connector = InProcess::new(
			self.relay.endpoint(),
			&self.relay.store,
			self.tablet.endpoint(),
		);
		let mut pipe = connector
			.reach_mailbox(self.relay.endpoint(), &AT.parse().expect("an address"))
			.expect("reaches the relay");
		let now = || at;
		let holder = Syncing::new(&mut self.tablet, &now);
		let outcome = MailboxSession::hello(&mut pipe, &holder, self.mailbox)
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
			logs: vec![self.personal],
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
/// sets the list, which takes the key out.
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
	// The tablet may use no log of the mailbox any more.
	let logs = person
		.as_tablet(|session| Ok(session.welcome().logs.clone()))
		.unwrap_or_default();
	assert!(logs.is_empty(), "{logs:?}");
}
