//! Recovering a library on a new device from a recovery code and the mailboxes that a relay
//! keeps, after its person lost every device (`docs/spec/identity.md`, section 11;
//! `docs/spec/mailbox.md`, section 8): the library comes back, also while a thief who holds
//! one of the devices does at the mailbox what it may; the new device takes its place at the
//! mailbox, and the lost ones lose theirs; and a relay that lies gives back less, never
//! something else. The relay is the relay's own store, reached over pipes in this process.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use nibkeep_base::{EntityId, Hash, MailboxId, SpaceId};
use nibkeep_crypto::RecoveryCode;
use nibkeep_model::{FieldName, Value};
use nibkeep_node::mailbox::{
	Caller, MailboxState, Mailboxes as _, Order, Plan, RecoveryCopy, RecoveryLink,
};
use nibkeep_node::{
	Address, DEFAULT_KEPT, Joining, Library, MailboxConnector, MailboxRecord, MailboxSyncedWith,
	NewBackup, NodeError, Recovered, RecoveredFrom, RecoveryRelay, Syncing, Unlocker,
	join_mailboxes, open_mailbox, sync_with_mailboxes,
};
use nibkeep_sync::{Transport, TransportError};
use nibkeep_testkit::TestRng;

use crate::common::devices::{bytes, on_disk};
use crate::common::in_process::{Pipe, pipes, sync_in_memory};
use crate::common::mailboxes::{AT, DAY, InProcess, Relay, settings};
use crate::common::{now, own_key, pair_device, protection, this_day, unique_folder, user_library};

/// The wait of the relay's mailboxes, in days.
const WAIT: u32 = 1;

/// The laptop, which opened the person's mailbox, and the phone, whose library comes from it;
/// and a code of the person's, which the laptop made.
struct Person {
	laptop: Library,
	phone: Library,
	relay: Relay,
	mailbox: MailboxId,
	record: MailboxRecord,
	personal: SpaceId,
	code: RecoveryCode,
	at: u64,
	rng: TestRng,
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
		let relay = Relay::open(&folder, settings(WAIT, 64 << 20), at, [23; 32]);
		let mailbox = MailboxId::from_bytes([23; 16]);
		let link = relay.link(relay.token(mailbox, 1 << 30));
		let connector = InProcess::new(relay.endpoint(), &relay.store, laptop.endpoint());
		let record = open_mailbox(
			&mut laptop,
			&connector,
			&link,
			DEFAULT_KEPT,
			&|| at,
			&mut rng,
		)
		.expect("opens");
		let code = RecoveryCode::generate(&mut rng);
		laptop
			.add_recovery_code(&code, false, at, &mut rng)
			.expect("names the code");
		let (first, second) = sync_in_memory(&mut laptop, &mut phone, at, (1, 2));
		first.expect("syncs");
		second.expect("syncs");
		let personal = laptop.personal_space();
		let mut person = Self {
			laptop,
			phone,
			relay,
			mailbox,
			record,
			personal,
			code,
			at,
			rng,
		};
		assert!(person.laptop_syncs().upkeep.recovery);
		let recovery = person.state().recovery.expect("a recovery file");
		assert_eq!(recovery.keys, [person.code.signing_key().short_key().id()]);
		person
	}

	fn later(&mut self, by: u64) -> u64 {
		self.at += by;
		self.relay.tick(self.at);
		self.at
	}

	fn laptop_syncs(&mut self) -> MailboxSyncedWith {
		let at = self.later(1_000);
		through_mailbox(&mut self.laptop, &self.relay, at)
	}

	fn phone_syncs(&mut self) -> MailboxSyncedWith {
		let at = self.later(1_000);
		through_mailbox(&mut self.phone, &self.relay, at)
	}

	/// The mailbox's state, as one of its owner devices reads it.
	fn state(&self) -> MailboxState {
		let mut store = self.relay.store.clone();
		for library in [&self.laptop, &self.phone] {
			let caller = caller(library, self.mailbox);
			if let Some(access) = store.access(&caller).expect("reads") {
				return store.state(&caller, &access).expect("reads");
			}
		}
		panic!("neither device may read the mailbox");
	}

	/// A note in `space`, written on the laptop.
	fn note(&mut self, space: SpaceId, text: &str) -> EntityId {
		let at = self.later(1_000);
		self.laptop
			.create_entity(
				space,
				&[],
				vec![(field(), Value::Text(text.to_owned()))],
				at,
				&mut self.rng,
			)
			.expect("writes")
	}

	/// A file of `size` bytes in the personal space, added on the laptop.
	fn file(&mut self, seed: u8, size: usize) -> Hash {
		let at = self.later(1_000);
		let folder = nibkeep_testkit::empty_directory(
			env!("CARGO_TARGET_TMPDIR"),
			&unique_folder("files to recover"),
		);
		let path = folder.join(format!("file {seed}.bin"));
		fs::write(&path, bytes(seed, size)).expect("writes");
		self.laptop
			.add_file(self.personal, &path, at, &mut self.rng)
			.expect("adds")
			.content
	}

	/// Recovers the library in `directory` with `code` from the relay's mailboxes, reached
	/// over `connector`.
	fn recover(
		&mut self,
		directory: &std::path::Path,
		connector: &impl MailboxConnector,
		code: &RecoveryCode,
	) -> Result<(Library, Recovered), NodeError> {
		let joining = Joining::new("new laptop", "nib", &mut self.rng).expect("names");
		let at = self.later(1_000);
		let relay = RecoveryRelay::new(connector, &self.link()).expect("an address");
		Library::recover(
			directory,
			(nibkeep_node::RecoverySource::Relay(relay), code),
			joining,
			(&protection(), None),
			&|| at,
			&mut self.rng,
		)
	}

	fn link(&self) -> RecoveryLink {
		RecoveryLink {
			relay: self.relay.endpoint(),
			at: AT.to_owned(),
		}
	}

	/// The relay, as a new device without an endpoint of its own reaches it.
	fn reached(&self) -> InProcess<nibkeep_relay::mailbox::MailboxStore> {
		InProcess::new(self.relay.endpoint(), &self.relay.store, [9; 32])
	}

	/// The recovered `library` joins its mailbox again, and syncs.
	fn joins(
		&mut self,
		library: &mut Library,
		connector: &impl MailboxConnector,
	) -> MailboxSyncedWith {
		let at = self.later(1_000);
		let mut joined = join_mailboxes(
			library,
			(connector, None),
			&self.code,
			&|| at,
			&mut self.rng,
		)
		.expect("reads its mailboxes");
		assert_eq!(joined.len(), 1, "{joined:?}");
		joined.remove(0)
	}
}

/// A caller of `mailbox` with the key of `library`.
fn caller(library: &Library, mailbox: MailboxId) -> Caller {
	Caller {
		mailbox,
		key: own_key(library).short(),
		endpoint: library.endpoint(),
	}
}

fn through_mailbox(library: &mut Library, relay: &Relay, at: u64) -> MailboxSyncedWith {
	let connector = InProcess::new(relay.endpoint(), &relay.store, library.endpoint());
	let mut rng = TestRng::new(&format!("a mailbox's sync at {at}"));
	let mut synced =
		sync_with_mailboxes(library, &connector, None, &|| at, &mut rng).expect("syncs");
	assert_eq!(synced.len(), 1, "{synced:?}");
	synced.remove(0)
}

/// An empty folder on a new computer's disk.
fn new_computer(name: &str) -> PathBuf {
	let directory =
		nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), &format!("{name}, new"));
	on_disk(&directory, &format!("{name} new"));
	directory
}

fn field() -> FieldName {
	"local.note".parse().expect("a field name")
}

fn notes(library: &Library, space: SpaceId, entity: EntityId) -> Vec<Value> {
	library
		.entity(space, entity, this_day())
		.expect("reads")
		.map_or_default(|entity| {
			entity
				.values(&field())
				.iter()
				.map(|shown| shown.value.clone())
				.collect()
		})
}

fn holds_file(library: &Library, content: &Hash) -> bool {
	library
		.file_content(library.personal_space(), content, u64::MAX)
		.expect("reads")
		.is_some()
}

#[test]
fn a_library_comes_back_from_its_code_and_its_mailbox() {
	let mut person = Person::new("recovered from a mailbox");
	let personal = person.personal;
	let at = person.later(1_000);
	let trip = person
		.laptop
		.create_space("Trip", at, &mut person.rng)
		.expect("makes");
	let record = person.record.clone();
	person
		.laptop
		.name_mailbox(trip, &record, at + 1, &mut person.rng)
		.expect("names");
	let boiler = person.note(personal, "the boiler's code is 4711");
	let train = person.note(trip, "the night train");
	let content = person.file(3, 20_000);
	for _ in 0..2 {
		assert!(person.laptop_syncs().synced.is_ok());
	}

	// Both devices are lost. With the code and the relay's link alone, the library is back.
	let directory = new_computer("recovered from a mailbox");
	let connector = person.reached();
	let code = person.code.clone();
	let (mut library, recovered) = person
		.recover(&directory, &connector, &code)
		.expect("recovers");
	assert_eq!(
		recovered.from,
		RecoveredFrom::Mailboxes {
			at: AT.parse().expect("an address"),
			mailboxes: vec![person.mailbox],
		}
	);
	assert_eq!(recovered.revoked.len(), 2, "the laptop and the phone");
	assert_eq!(recovered.spaces, [trip]);
	assert_eq!(recovered.missing, []);
	let text = |text: &str| vec![Value::Text(text.to_owned())];
	assert_eq!(
		notes(&library, personal, boiler),
		text("the boiler's code is 4711")
	);
	assert_eq!(notes(&library, trip, train), text("the night train"));
	assert!(holds_file(&library, &content));

	// It takes its place at the mailbox, which takes nothing more from the lost ones.
	let joined = person.joins(&mut library, &connector);
	assert!(joined.synced.is_ok(), "{joined:?}");
	assert!(joined.upkeep.owner && joined.upkeep.owners, "{joined:?}");
	assert_eq!(joined.upkeep.failed, None);
	assert_eq!(joined.notices.codes_used, []);
	let own = own_key(&library).id();
	let state = person.state();
	assert_eq!(state.owners, [own]);
	assert_eq!(state.leaving.len(), 2, "{state:?}");
	let recovery = state.recovery.expect("the recovery file stays");
	assert_eq!(recovery.by, Some(own));
	// The phone, found again, takes the news from the mailbox, and is revoked.
	let synced = person.phone_syncs();
	assert_eq!(synced.notices.taken_off.expect("taken off").by, own);
	assert!(
		person
			.phone
			.replicas()
			.expect("lists")
			.iter()
			.any(|replica| replica.this && replica.revoked)
	);

	// The code brings back, too, what the new device wrote, after it was lost as well.
	let at = person.later(1_000);
	let later = library
		.create_entity(
			personal,
			&[],
			vec![(field(), Value::Text("written since".to_owned()))],
			at,
			&mut person.rng,
		)
		.expect("writes");
	through_mailbox(&mut library, &person.relay, at + 1);
	drop(library);
	let mut again = Library::open(&directory, &Unlocker::Passphrase("battery staple"))
		.expect("opens as any library");
	assert!(
		through_mailbox(&mut again, &person.relay, at + 2)
			.synced
			.is_ok()
	);
	drop(again);
	let second = new_computer("recovered from a mailbox again");
	let (library, recovered) = person
		.recover(&second, &connector, &code)
		.expect("recovers");
	assert_eq!(recovered.revoked.len(), 1, "the new laptop");
	assert_eq!(notes(&library, personal, later), text("written since"));
	assert_eq!(notes(&library, trip, train), text("the night train"));
	assert!(holds_file(&library, &content));
}

/// A thief with the phone orders at the mailbox that all be destroyed, and hides the changes
/// as bad items; and, once the person's new device is back, removes it from the owner
/// devices, as the mailbox lets a device do that the new one has not removed yet. The person
/// still gets everything, and the phone loses its place.
#[test]
fn a_thief_at_the_mailbox_keeps_nothing_from_coming_back() {
	let mut person = Person::new("recovered beside a thief");
	let personal = person.personal;
	let written = person.note(personal, "where the will is");
	let content = person.file(5, 30_000);
	assert!(person.laptop_syncs().synced.is_ok());

	let mut store = person.relay.store.clone();
	let thief = caller(&person.phone, person.mailbox);
	let items: Vec<[u8; 32]> = store
		.holdings(&thief, personal)
		.expect("lists")
		.iter()
		.map(nibkeep_sync::item_id)
		.collect();
	for order in [
		Order::BadItems {
			log: personal,
			items: {
				let mut items = items;
				items.sort_unstable();
				items
			},
		},
		Order::RemoveLog { log: personal },
		Order::Close,
	] {
		store
			.order(&thief, &order)
			.expect("orders")
			.expect("an owner device may");
	}
	assert_eq!(store.holdings(&thief, personal).expect("lists"), []);

	let directory = new_computer("recovered beside a thief");
	let connector = person.reached();
	let code = person.code.clone();
	let (mut library, recovered) = person
		.recover(&directory, &connector, &code)
		.expect("recovers");
	assert_eq!(recovered.revoked.len(), 2);
	assert_eq!(
		notes(&library, personal, written),
		[Value::Text("where the will is".to_owned())]
	);
	assert!(holds_file(&library, &content));
	assert_eq!(person.state().orders, []);

	// The thief takes it off right after it joined: it joins again.
	let racing = Racing {
		connector,
		relay: person.relay.store.clone(),
		thief,
		reached: AtomicUsize::new(0),
		races: 1,
	};
	let joined = person.joins(&mut library, &racing);
	assert!(joined.synced.is_ok(), "{joined:?}");
	assert_eq!(joined.notices.taken_off, None, "{joined:?}");
	assert_eq!(person.state().owners, [own_key(&library).id()]);
	assert!(
		person
			.relay
			.store
			.clone()
			.set_owners(
				&caller(&person.phone, person.mailbox),
				&[own_key(&person.phone).id()]
			)
			.expect("reads")
			.is_ok(),
		"the phone was an owner device before the new one"
	);
	// The thief may do that until the wait is over, and takes nothing away: the person's
	// device says who did it, and the code brings it back each time.
	let synced = through_mailbox(&mut library, &person.relay, person.at + 1);
	let off = synced.notices.taken_off.expect("taken off");
	assert_eq!((off.device.as_deref(), off.older), (Some("phone"), false));
	let connector = person.reached();
	let joined = person.joins(&mut library, &connector);
	assert_eq!(joined.notices.taken_off, None);
	assert_eq!(person.state().owners, [own_key(&library).id()]);
}

/// A relay reached over pipes where a thief's device sets the owner devices to itself alone
/// before the second connection, and before each one after it up to `races` times.
struct Racing {
	connector: InProcess<nibkeep_relay::mailbox::MailboxStore>,
	relay: nibkeep_relay::mailbox::MailboxStore,
	thief: Caller,
	reached: AtomicUsize,
	races: usize,
}

impl MailboxConnector for Racing {
	type Connection = Pipe;

	fn reach_mailbox(&self, relay: [u8; 32], at: &Address) -> Result<Pipe, NodeError> {
		let before = self.reached.fetch_add(1, Ordering::SeqCst);
		if (1..=self.races).contains(&before) {
			let own = self.thief.key.id();
			self.relay
				.clone()
				.set_owners(&self.thief, &[own])
				.expect("sets")
				.expect("an owner device may");
		}
		self.connector.reach_mailbox(relay, at)
	}
}

/// One end of a connection that does something before one of its messages goes, or fails as it
/// waits for one.
struct Watched<'a> {
	pipe: Pipe,
	/// How many messages went, and before which one `then` runs.
	sent: usize,
	before: usize,
	then: Box<dyn Fn() + 'a>,
	/// How many messages come before the connection fails.
	left: usize,
}

impl Transport for Watched<'_> {
	fn send(&mut self, message: &[u8]) -> Result<(), TransportError> {
		self.sent += 1;
		if self.sent == self.before {
			(self.then)();
		}
		self.pipe.send(message)
	}

	fn receive(&mut self) -> Result<Vec<u8>, TransportError> {
		match self.left.checked_sub(1) {
			None => Err(TransportError("cut".to_owned())),
			Some(left) => {
				self.left = left;
				self.pipe.receive()
			}
		}
	}

	fn has_message(&mut self) -> bool {
		self.left == 0 || self.pipe.has_message()
	}

	fn binding(&self) -> [u8; 32] {
		self.pipe.binding()
	}

	fn own_endpoint(&self) -> [u8; 32] {
		self.pipe.own_endpoint()
	}

	fn peer_endpoint(&self) -> [u8; 32] {
		self.pipe.peer_endpoint()
	}
}

/// A relay where a thief's device sets the owner devices to itself alone right after the
/// mailbox took the code of the second connection, which is the first to take anything.
struct Interrupting {
	connector: InProcess<nibkeep_relay::mailbox::MailboxStore>,
	relay: nibkeep_relay::mailbox::MailboxStore,
	thief: Caller,
	reached: AtomicUsize,
}

impl MailboxConnector for Interrupting {
	type Connection = Watched<'static>;

	fn reach_mailbox(&self, relay: [u8; 32], at: &Address) -> Result<Self::Connection, NodeError> {
		let before = self.reached.fetch_add(1, Ordering::SeqCst);
		let (store, thief) = (self.relay.clone(), self.thief);
		Ok(Watched {
			pipe: self.connector.reach_mailbox(relay, at)?,
			sent: 0,
			before: if before == 1 { 2 } else { usize::MAX },
			then: Box::new(move || {
				store
					.clone()
					.set_owners(&thief, &[thief.key.id()])
					.expect("sets")
					.expect("an owner device may");
			}),
			left: usize::MAX,
		})
	}
}

#[test]
fn a_thief_that_takes_the_new_device_off_midway_does_not_end_the_recovery() {
	let mut person = Person::new("recovered, taken off midway");
	let personal = person.personal;
	let written = person.note(personal, "where the will is");
	assert!(person.laptop_syncs().synced.is_ok());
	let mut store = person.relay.store.clone();
	let thief = caller(&person.phone, person.mailbox);
	store
		.order(&thief, &Order::RemoveLog { log: personal })
		.expect("orders")
		.expect("an owner device may");
	let connector = Interrupting {
		connector: person.reached(),
		relay: store,
		thief,
		reached: AtomicUsize::new(0),
	};
	let directory = new_computer("recovered, taken off midway");
	let code = person.code.clone();
	let (library, _) = person
		.recover(&directory, &connector, &code)
		.expect("recovers");
	assert_eq!(
		notes(&library, personal, written),
		[Value::Text("where the will is".to_owned())]
	);
	assert!(connector.reached.load(Ordering::SeqCst) >= 3, "tried again");
	assert_eq!(person.state().orders, []);
}

/// As above, once the library is back and joins its mailbox again: the thief takes the device
/// off in the middle of the sync that follows the code.
#[test]
fn a_thief_that_takes_the_device_off_midway_does_not_end_its_joining() {
	let mut person = Person::new("joining, taken off midway");
	let personal = person.personal;
	assert!(person.laptop_syncs().synced.is_ok());
	let directory = new_computer("joining, taken off midway");
	let code = person.code.clone();
	let connector = person.reached();
	let (mut library, _) = person
		.recover(&directory, &connector, &code)
		.expect("recovers");
	let mut store = person.relay.store.clone();
	let thief = caller(&person.phone, person.mailbox);
	// The device cancels it as it syncs, which only an owner device may.
	store
		.order(&thief, &Order::RemoveLog { log: personal })
		.expect("orders")
		.expect("an owner device may");
	let connector = Interrupting {
		connector: person.reached(),
		relay: store,
		thief,
		reached: AtomicUsize::new(0),
	};
	let joined = person.joins(&mut library, &connector);
	assert!(joined.synced.is_ok(), "{joined:?}");
	assert!(connector.reached.load(Ordering::SeqCst) >= 4, "tried again");
	assert_eq!(person.state().orders, []);
}

#[test]
fn a_mailbox_that_fails_keeps_nothing_of_the_others_from_coming_back() {
	let mut person = Person::new("recovered beside a broken mailbox");
	let personal = person.personal;
	// A second mailbox, opened later, so that the relay names it first.
	let broken = MailboxId::from_bytes([24; 16]);
	let at = person.later(1_000);
	let link = person.relay.link(person.relay.token(broken, 1 << 30));
	let connector = InProcess::new(
		person.relay.endpoint(),
		&person.relay.store,
		person.laptop.endpoint(),
	);
	open_mailbox(
		&mut person.laptop,
		&connector,
		&link,
		DEFAULT_KEPT,
		&|| at,
		&mut person.rng,
	)
	.expect("opens");
	let written = person.note(personal, "where the will is");
	let at = person.later(1_000);
	let synced = sync_with_mailboxes(
		&mut person.laptop,
		&connector,
		None,
		&|| at,
		&mut person.rng,
	)
	.expect("syncs");
	assert_eq!(synced.len(), 2);
	assert!(synced.iter().all(|with| with.synced.is_ok()), "{synced:?}");
	// It has no place for another owner device: a lost one filled it.
	let full: Vec<_> = std::iter::once(own_key(&person.laptop).id())
		.chain((100..163).map(|n| nibkeep_crypto::KeyId::from_bytes([n; 32])))
		.collect();
	person
		.relay
		.store
		.clone()
		.set_owners(&caller(&person.laptop, broken), &full)
		.expect("sets")
		.expect("may");

	let directory = new_computer("recovered beside a broken mailbox");
	let connector = person.reached();
	let code = person.code.clone();
	let (library, recovered) = person
		.recover(&directory, &connector, &code)
		.expect("recovers");
	assert_eq!(
		notes(&library, personal, written),
		[Value::Text("where the will is".to_owned())]
	);
	assert!(
		matches!(
			&recovered.from,
			RecoveredFrom::Mailboxes { mailboxes, .. } if *mailboxes == [person.mailbox]
		),
		"{:?}",
		recovered.from
	);
	// With no other, its failure is the recovery's.
	person
		.relay
		.store
		.clone()
		.set_recovery(&caller(&person.laptop, person.mailbox), None)
		.expect("sets")
		.expect("may");
	let directory = new_computer("recovered from a broken mailbox");
	let failed = person.recover(&directory, &connector, &code).err();
	assert!(matches!(failed, Some(NodeError::Sync(_))), "{failed:?}");
}

/// A sync that fails counts what it took, so that a recovery that tries again goes on with
/// what came of it.
#[test]
fn a_sync_that_is_cut_tells_what_came_before() {
	let mut person = Person::new("what came of a sync that was cut");
	for n in 0..20 {
		person.note(person.personal, &format!("note {n}"));
	}
	let at = person.later(1_000);
	let now = move || at;
	let kept = person.laptop.changes_kept().expect("counts");
	let mut before = person.phone.changes_kept().expect("counts");
	assert!(before < kept);
	let mut cut = 0;
	for left in 0.. {
		let (mut connecting, pipe) = pipes(person.laptop.endpoint(), person.phone.endpoint());
		let mut answering = Watched {
			pipe,
			sent: 0,
			before: usize::MAX,
			then: Box::new(|| {}),
			left,
		};
		let (laptop, phone) = (&mut person.laptop, &mut person.phone);
		let (answered, came) = std::thread::scope(|scope| {
			scope.spawn(move || {
				let _ = nibkeep_sync::initiate(&mut connecting, &mut Syncing::new(laptop, &now));
			});
			let mut syncing = Syncing::new(phone, &now);
			let answered = nibkeep_sync::respond(&mut answering, &mut syncing);
			drop(answering);
			(answered, syncing.came())
		});
		let after = person.phone.changes_kept().expect("counts");
		assert!(came >= after - before, "{came} of {}", after - before);
		cut += usize::from(answered.is_err() && came > 0);
		before = after;
		if answered.is_ok() {
			break;
		}
	}
	assert_eq!(before, kept);
	assert!(cut > 0, "some sync was cut after changes came");
}

#[test]
fn what_opens_nothing_writes_nothing_and_says_why() {
	let mut person = Person::new("no way back from a mailbox");
	let directory = new_computer("no way back from a mailbox");
	let connector = person.reached();
	let unknown = RecoveryCode::generate(&mut person.rng);
	let refused = person
		.recover(&directory, &connector, &unknown)
		.map(|(_, recovered)| recovered);
	assert!(
		matches!(refused, Err(NodeError::NoMailboxForCode(_))),
		"{refused:?}"
	);
	// Revoked, a code opens no mailbox from the next sync on: not even the file is given.
	let code = person.code.clone();
	let name = RecoveryCode::name_of(&code.signing_key().verifying_key());
	let at = person.later(1_000);
	person
		.laptop
		.revoke_recovery_code(&name, at, &mut person.rng)
		.expect("revokes");
	assert!(person.laptop_syncs().upkeep.recovery);
	assert_eq!(person.state().recovery.map_or_default(|held| held.keys), []);
	let refused = person
		.recover(&directory, &connector, &code)
		.map(|(_, recovered)| recovered);
	assert!(
		matches!(refused, Err(NodeError::NoMailboxForCode(_))),
		"{refused:?}"
	);

	// An infected owner device, or a relay, puts a file that the code did not sign.
	let newer = RecoveryCode::generate(&mut person.rng);
	let key = newer.signing_key().short_key().id();
	person
		.relay
		.store
		.clone()
		.set_recovery(
			&caller(&person.phone, person.mailbox),
			Some(&RecoveryCopy {
				keys: vec![key],
				file: b"no recovery file".to_vec(),
			}),
		)
		.expect("sets")
		.expect("an owner device may");
	let refused = person
		.recover(&directory, &connector, &newer)
		.map(|(_, recovered)| recovered);
	assert!(
		matches!(refused, Err(NodeError::RecoveryFileChanged)),
		"{refused:?}"
	);
	// The next sync of an honest device takes it away, as no code of the person's stands.
	assert!(person.laptop_syncs().upkeep.recovery);
	assert_eq!(person.state().recovery.map_or_default(|held| held.keys), []);
	assert!(
		fs::read_dir(&directory).map_or(true, |mut entries| entries.next().is_none()),
		"nothing was written"
	);
}

/// A device that another took off the mailbox reads nothing of its recovery file, and still
/// names the codes that it read there last.
#[test]
fn a_device_taken_off_still_names_the_mailbox_that_its_code_opens() {
	let mut person = Person::new("which mailboxes a code opens, taken off");
	let name = RecoveryCode::name_of(&person.code.signing_key().verifying_key());
	let at = person.later(1_000);
	let (first, second) = sync_in_memory(&mut person.laptop, &mut person.phone, at, (3, 4));
	first.expect("syncs");
	second.expect("syncs");
	let on_phone = person
		.phone
		.sync_records(TestRng::new("records of the phone"))
		.expect("records");
	let phone_lists = |person: &mut Person| {
		let at = person.later(1_000);
		let connector = InProcess::new(
			person.relay.endpoint(),
			&person.relay.store,
			person.phone.endpoint(),
		);
		let synced = sync_with_mailboxes(
			&mut person.phone,
			&connector,
			Some(&on_phone),
			&|| at,
			&mut person.rng,
		)
		.expect("syncs");
		assert!(synced[0].synced.is_ok(), "{synced:?}");
		let recorded = on_phone.mailboxes().expect("reads");
		assert_eq!(recorded[&person.mailbox].notices, synced[0].notices);
		let listed = person.phone.recovery_mailboxes(&on_phone).expect("reads");
		(
			synced[0].notices.taken_off.is_some(),
			listed
				.into_iter()
				.map(|listed| listed.codes)
				.collect::<Vec<_>>(),
		)
	};
	assert_eq!(phone_lists(&mut person), (false, vec![vec![name.clone()]]));
	let laptop = caller(&person.laptop, person.mailbox);
	person
		.relay
		.store
		.clone()
		.set_owners(&laptop, &[laptop.key.id()])
		.expect("sets")
		.expect("may");
	assert_eq!(phone_lists(&mut person), (true, vec![vec![name]]));
}

#[test]
fn a_code_names_the_mailboxes_that_bring_the_library_back() {
	let mut person = Person::new("which mailboxes a code opens");
	let records = person
		.laptop
		.sync_records(TestRng::new("records"))
		.expect("records");
	let name = RecoveryCode::name_of(&person.code.signing_key().verifying_key());
	let listed = |person: &Person| {
		person
			.laptop
			.recovery_mailboxes(&records)
			.expect("reads")
			.into_iter()
			.map(|listed| (listed.link, listed.codes))
			.collect::<Vec<_>>()
	};
	// Before a recorded sync, it waits; after one, it opens the mailbox.
	assert_eq!(listed(&person), [(person.link(), vec![])]);
	let sync = |person: &mut Person| {
		let at = person.later(1_000);
		let connector = InProcess::new(
			person.relay.endpoint(),
			&person.relay.store,
			person.laptop.endpoint(),
		);
		let synced = sync_with_mailboxes(
			&mut person.laptop,
			&connector,
			Some(&records),
			&|| at,
			&mut person.rng,
		)
		.expect("syncs");
		assert!(synced[0].synced.is_ok(), "{synced:?}");
	};
	sync(&mut person);
	assert_eq!(listed(&person), [(person.link(), vec![name.clone()])]);
	// A second code stands, and replaces the first once the mailbox is synced with.
	let newer = RecoveryCode::generate(&mut person.rng);
	let at = person.later(1_000);
	person
		.laptop
		.add_recovery_code(&newer, false, at, &mut person.rng)
		.expect("names the code");
	assert_eq!(listed(&person), [(person.link(), vec![name])]);
	sync(&mut person);
	let newer = RecoveryCode::name_of(&newer.signing_key().verifying_key());
	assert_eq!(listed(&person), [(person.link(), vec![newer])]);
	// One whose plan only forwards keeps no file, and is not named.
	let forwards = Plan {
		storage: None,
		..Plan::lasting(0)
	};
	assert!(
		person
			.relay
			.store
			.set_plan(person.mailbox, &forwards)
			.expect("sets")
	);
	sync(&mut person);
	assert_eq!(listed(&person), []);
}

#[test]
fn a_revoked_code_leaves_a_mailbox_whose_plan_ended() {
	let mut person = Person::new("a code revoked after the plan");
	let newer = RecoveryCode::generate(&mut person.rng);
	let sync = |person: &mut Person| {
		let synced = person.laptop_syncs();
		assert!(synced.synced.is_ok(), "{synced:?}");
	};
	// Whether the code finds the mailbox, and whether the newer one does.
	let old = person.code.clone();
	let found = |person: &Person| {
		[&old, &newer].map(|code| {
			let found = person.relay.store.clone().find(&code.signing_key().id());
			!found.expect("finds").is_empty()
		})
	};
	assert_eq!(found(&person), [true, false]);
	let ended = Plan {
		ends: Some(person.later(1_000)),
		..Plan::lasting(1 << 30)
	};
	let set = person.relay.store.set_plan(person.mailbox, &ended);
	assert!(set.expect("sets"));
	// A newer code replaces the old one, as no backup waits for it. The file goes, as the
	// mailbox takes no other, and the sync does not fail over it.
	let at = person.later(1_000);
	person
		.laptop
		.add_recovery_code(&newer, false, at, &mut person.rng)
		.expect("names the code");
	sync(&mut person);
	assert_eq!(found(&person), [false, false]);
	// A new plan takes the file for the code that stands.
	let set = (person.relay.store).set_plan(person.mailbox, &Plan::lasting(1 << 30));
	assert!(set.expect("sets"));
	sync(&mut person);
	assert_eq!(found(&person), [false, true]);
}

#[test]
fn the_link_that_opened_the_mailbox_names_its_relay_as_well() {
	let link = RecoveryLink {
		relay: [7; 32],
		at: AT.to_owned(),
	};
	let read = |text: &str| nibkeep_node::read_recovery_link(text);
	assert_eq!(read(&format!(" {link}\n")).expect("reads"), link);
	let person = Person::new("the link that opened a mailbox");
	let opened = person.relay.link(person.relay.token(person.mailbox, 1));
	assert_eq!(read(&opened.to_string()).expect("reads"), person.link());
	for text in [
		"",
		"nibkeep:recover/",
		"nibkeep:pair/abc",
		"/media/ada/Backup",
	] {
		assert!(
			matches!(read(text), Err(NodeError::NotARecoveryLink)),
			"{text}"
		);
	}
}

/// Someone who found the code becomes an owner device of the mailbox with it: the person's
/// devices say so, until the code is revoked.
#[test]
fn a_code_used_by_a_device_that_is_none_of_the_persons_is_told() {
	let mut person = Person::new("a code that someone found");
	let directory = new_computer("a code that someone found");
	let code = person.code.clone();
	let connector = person.reached();
	let joining = Joining::new("finder", "nib", &mut person.rng).expect("names");
	let at = person.later(1_000);
	let relay = RecoveryRelay::new(&connector, &person.link()).expect("an address");
	let found = Library::start_recovery(
		&directory,
		(nibkeep_node::RecoverySource::Relay(relay), &code),
		joining,
		&protection(),
		&|| at,
		&mut person.rng,
	)
	.expect("starts");
	drop(found);
	let name = RecoveryCode::name_of(&code.signing_key().verifying_key());
	let synced = person.laptop_syncs();
	assert_eq!(synced.notices.codes_used.len(), 1, "{synced:?}");
	assert_eq!(synced.notices.codes_used[0].code, name);
	assert!(synced.upkeep.owners, "the finder is taken off: {synced:?}");
	let at = person.later(1_000);
	person
		.laptop
		.revoke_recovery_code(&name, at, &mut person.rng)
		.expect("revokes");
	let synced = person.laptop_syncs();
	assert_eq!(synced.notices.codes_used, []);
	let refused = person
		.recover(&directory, &connector, &code)
		.map(|(_, recovered)| recovered);
	assert!(
		matches!(refused, Err(NodeError::NoMailboxForCode(_))),
		"{refused:?}"
	);
}

/// A library that came back from a backup joins its mailbox with the same code, and a mailbox
/// whose plan ended gives back what it holds, though it takes nothing.
#[test]
fn a_library_from_a_backup_joins_its_mailbox_and_an_ended_plan_still_gives() {
	let mut person = Person::new("recovered beside its mailbox");
	let personal = person.personal;
	let folder = nibkeep_testkit::empty_directory(
		env!("CARGO_TARGET_TMPDIR"),
		"recovered beside its mailbox, backup",
	)
	.join("Backup");
	let at = person.later(1_000);
	let backup = person
		.laptop
		.add_backup(
			&folder,
			&NewBackup {
				name: "Blue stick".to_owned(),
				..NewBackup::default()
			},
			at,
			&mut person.rng,
		)
		.expect("adds")
		.backup;
	person
		.laptop
		.update_backup(&backup, &folder, &|| at, &|| false)
		.expect("updates")
		.expect("not held by another");
	// Written since the backup, and in the mailbox alone.
	let written = person.note(personal, "since the backup");
	assert!(person.laptop_syncs().synced.is_ok());

	let code = person.code.clone();
	let directory = new_computer("recovered beside its mailbox");
	let joining = Joining::new("new laptop", "nib", &mut person.rng).expect("names");
	let at = person.later(1_000);
	let (mut library, _) = Library::recover(
		&directory,
		(&folder, &code),
		joining,
		(&protection(), None),
		&|| at,
		&mut person.rng,
	)
	.expect("recovers");
	assert_eq!(notes(&library, personal, written), []);
	let connector = person.reached();
	let joined = person.joins(&mut library, &connector);
	assert!(joined.synced.is_ok(), "{joined:?}");
	assert_eq!(person.state().owners, [own_key(&library).id()]);
	// The laptop, revoked by a device that had not seen it, wrote it: it waits for the
	// person's review, as with any device that was lost.
	let waiting: Vec<_> = library
		.set_aside()
		.expect("reads")
		.into_iter()
		.filter(|aside| aside.acceptable)
		.map(|aside| aside.change)
		.collect();
	let at = person.later(1_000);
	library
		.accept_set_aside(&waiting, at, &mut person.rng)
		.expect("accepts");
	assert_eq!(
		notes(&library, personal, written),
		[Value::Text("since the backup".to_owned())]
	);
	assert!(
		through_mailbox(&mut library, &person.relay, at + 1)
			.synced
			.is_ok()
	);
	drop(library);

	let ends = person.later(1_000);
	let ended = Plan {
		ends: Some(ends),
		..Plan::lasting(1 << 30)
	};
	assert!(
		person
			.relay
			.store
			.set_plan(person.mailbox, &ended)
			.expect("sets")
	);
	let directory = new_computer("recovered from an ended plan");
	let (mut library, recovered) = person
		.recover(&directory, &connector, &code)
		.expect("recovers");
	assert_eq!(recovered.revoked.len(), 1);
	assert_eq!(
		notes(&library, personal, written),
		[Value::Text("since the backup".to_owned())]
	);
	let joined = person.joins(&mut library, &connector);
	assert!(joined.notices.ended.is_some(), "{joined:?}");
	assert_eq!(joined.counts().expect("syncs").1, 0, "{joined:?}");
	// The relay destroys the mailbox once its wait is over, and the code finds none.
	person.later(u64::from(WAIT) * DAY + DAY);
	let directory = new_computer("recovered too late");
	let refused = person
		.recover(&directory, &connector, &code)
		.map(|(_, recovered)| recovered);
	assert!(
		matches!(refused, Err(NodeError::NoMailboxForCode(_))),
		"{refused:?}"
	);
}
