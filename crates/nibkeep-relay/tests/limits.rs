//! The limits of how much a mailbox keeps, each with a test that goes up to it: what comes at
//! the limit is taken, and one more is not. Where a limit counts what keys leave behind, keys
//! that come and go do not get around it
//! ([Mailboxes](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/mailbox.md), sections 4
//! to 8). The limits of orders, passes, owner devices, joins and waiting changes are in
//! [`mailbox`](crate::mailbox).

use nibkeep_base::{ChangeId, Hash, MailboxId, SpaceId};
use nibkeep_crypto::{Ed25519SigningKey, KeyId, SigningKey};
use nibkeep_relay::mailbox::{MailboxStore, Settings};
use nibkeep_relay::testing::{TestClock, mailboxes};
use nibkeep_sync::mailbox::{
	Caller, MOST_FOUND, MOST_LISTED, MOST_LOGS, MOST_OBJECTIONS, MailboxState, Mailboxes as _,
	Order, OrderState, RecoveryCopy, Refusal, Token,
};
use nibkeep_testkit::{TestRng, millis_at};

use crate::folder;

/// A day, in milliseconds.
const DAY: u64 = 86_400_000;

/// A relay's mailboxes in a folder of the test's, with one mailbox, opened by its owner device.
struct World {
	rng: TestRng,
	clock: TestClock,
	store: MailboxStore,
	relay: Ed25519SigningKey,
	mailbox: MailboxId,
	owner: SigningKey,
}

impl World {
	fn new(name: &str) -> Self {
		let mut rng = TestRng::new(name);
		let clock = TestClock::at(millis_at("2027-01-15", 12, 0));
		let store = mailboxes(&folder(name), Settings::default(), &clock).expect("opens");
		let mut world = Self {
			clock,
			store,
			relay: Ed25519SigningKey::from_bytes(&rng.bytes()),
			mailbox: MailboxId::from_random_bytes(rng.bytes()),
			owner: rng.signing_key(),
			rng,
		};
		world.open(world.mailbox);
		world
	}

	/// Opens a mailbox for the owner device.
	fn open(&mut self, mailbox: MailboxId) {
		let token = Token::sign(&self.relay, mailbox, 1 << 30, self.clock.now() + DAY);
		let caller = Caller {
			mailbox,
			..self.caller(&self.owner)
		};
		assert!(self.store.open(&token, &caller).expect("opens"));
	}

	fn caller(&self, key: &SigningKey) -> Caller {
		Caller {
			mailbox: self.mailbox,
			key: key.short_key(),
			endpoint: [1; 32],
		}
	}

	/// So many new keys, sorted by their IDs, as an access list names them.
	fn keys(&mut self, count: usize) -> Vec<SigningKey> {
		let mut keys: Vec<SigningKey> = (0..count).map(|_| self.rng.signing_key()).collect();
		keys.sort_by_key(SigningKey::id);
		keys
	}

	/// What the mailbox answers `by`, which sets the access list of `log` to `list`.
	fn set_log(
		&mut self,
		by: &SigningKey,
		log: SpaceId,
		list: &[SigningKey],
	) -> Result<(), Refusal> {
		let caller = self.caller(by);
		let first = ChangeId::from_hash(Hash::of(log.as_bytes()));
		(self.store.set_log(&caller, log, first, &ids(list))).expect("sets")
	}

	/// Has the owner device make an order, and gives its number.
	fn order(&mut self, order: &Order) -> u64 {
		let caller = self.caller(&self.owner);
		let number = self.store.order(&caller, order).expect("orders");
		number.expect("may").expect("takes it")
	}

	fn state(&mut self) -> MailboxState {
		let caller = self.caller(&self.owner);
		let access = self.store.access(&caller).expect("reads");
		let state = self.store.state(&caller, &access.expect("an owner device"));
		state.expect("reads")
	}

	/// Whether the mailbox still answers `key`.
	fn knows(&mut self, key: &SigningKey) -> bool {
		let caller = self.caller(key);
		self.store.access(&caller).expect("reads").is_some()
	}

	/// Lets time pass, and the relay do what it brings.
	fn pass(&self, millis: u64) {
		self.clock.advance(millis);
		self.store.tick(self.clock.now()).expect("ticks");
	}
}

fn ids(keys: &[SigningKey]) -> Vec<KeyId> {
	keys.iter().map(SigningKey::id).collect()
}

#[test]
fn a_mailbox_holds_two_hundred_and_fifty_six_logs_whoever_added_them() {
	let mut world = World::new("limits logs");
	let owner = world.owner.clone();
	let phone = world.rng.signing_key();
	let set_owners = |world: &mut World, owners: &[KeyId]| {
		let caller = world.caller(&owner);
		let set = world.store.set_owners(&caller, owners).expect("sets");
		set.expect("an owner device may");
	};
	set_owners(&mut world, &[owner.id(), phone.id()]);
	let logs: Vec<SpaceId> = (0..MOST_LOGS).map(|_| world.rng.space_id()).collect();
	for (n, log) in logs.iter().enumerate() {
		let by = if n % 2 == 0 { &owner } else { &phone };
		assert_eq!(world.set_log(by, *log, &[]), Ok(()));
	}
	let one_more = world.rng.space_id();
	let refused = |world: &mut World, by: &SigningKey| {
		matches!(world.set_log(by, one_more, &[]), Err(Refusal::Broken(_)))
	};
	assert!(refused(&mut world, &owner));
	assert!(refused(&mut world, &phone));
	// The lists of those that it holds are set as before.
	let listed = world.keys(1);
	assert_eq!(world.set_log(&phone, logs[0], &listed), Ok(()));
	// The logs of a device that was removed count on.
	set_owners(&mut world, &[owner.id()]);
	assert!(refused(&mut world, &owner));
	// So does one whose removal is ordered, until the wait time has passed.
	world.order(&Order::RemoveLog { log: logs[1] });
	assert!(refused(&mut world, &owner));
	world.pass(30 * DAY - 1);
	assert!(refused(&mut world, &owner));
	world.pass(1);
	assert_eq!(world.state().logs.len(), MOST_LOGS - 1);
	assert_eq!(world.set_log(&owner, one_more, &[]), Ok(()));
	assert!(matches!(
		world.set_log(&owner, logs[1], &[]),
		Err(Refusal::Broken(_))
	));
	assert_eq!(world.state().logs.len(), MOST_LOGS);
}

#[test]
fn a_log_keeps_two_hundred_and_fifty_six_keys_removed_from_its_list_those_that_joined_first() {
	let mut world = World::new("limits listed");
	let owner = world.owner.clone();
	let log = world.rng.space_id();
	// A whole list, and then another in its place, whose keys joined a second later.
	let first = world.keys(MOST_LISTED);
	assert_eq!(world.set_log(&owner, log, &first), Ok(()));
	assert_eq!(world.state().logs[0].list, ids(&first));
	world.pass(1_000);
	let second = world.keys(MOST_LISTED);
	assert_eq!(world.set_log(&owner, log, &second), Ok(()));
	// All of the first may still read and object: so many are kept, beside a whole list.
	let removed = |world: &mut World| -> Vec<KeyId> {
		let leaving = world.state().logs.remove(0).leaving;
		leaving.iter().map(|leaving| leaving.key).collect()
	};
	assert_eq!(removed(&mut world), ids(&first));
	// One more is removed. It joined last, so it is the one forgotten.
	assert_eq!(world.set_log(&owner, log, &second[1..]), Ok(()));
	assert_eq!(removed(&mut world), ids(&first));
	assert!(!world.knows(&second[0]));
	// However many come and go, those that joined first stay.
	for _ in 0..2 {
		world.pass(1_000);
		let made = world.keys(MOST_LISTED);
		assert_eq!(world.set_log(&owner, log, &made), Ok(()));
	}
	assert_eq!(world.set_log(&owner, log, &[]), Ok(()));
	assert_eq!(removed(&mut world), ids(&first));
	assert!(world.knows(&first[0]));
	// Another log keeps as many of its own.
	let other = world.rng.space_id();
	assert_eq!(world.set_log(&owner, other, &second), Ok(()));
	assert_eq!(world.set_log(&owner, other, &[]), Ok(()));
	let logs = world.state().logs;
	assert!(logs.iter().all(|log| log.leaving.len() == MOST_LISTED));
	// Once the wait time has passed, the relay forgets them all.
	world.pass(30 * DAY);
	assert!(!world.knows(&first[0]) && !world.knows(&second[0]));
}

#[test]
fn an_order_names_two_hundred_and_fifty_six_objections_whatever_keys_come_and_go() {
	let mut world = World::new("limits objections");
	let owner = world.owner.clone();
	let log = world.rng.space_id();
	let listed = world.keys(MOST_OBJECTIONS);
	assert_eq!(world.set_log(&owner, log, &listed), Ok(()));
	let number = world.order(&Order::RemoveLog { log });
	let object = |world: &mut World, key: &SigningKey| {
		let caller = world.caller(key);
		let objected = world.store.object(&caller, number).expect("objects");
		objected.expect("a key that reads the log may");
	};
	let order = |world: &mut World| -> OrderState { world.state().orders.remove(0) };
	for key in &listed {
		object(&mut world, key);
	}
	let stopped = order(&mut world);
	assert_eq!((stopped.due, stopped.objections), (None, ids(&listed)));
	// One more, and another of one that is named already, leave it as it is.
	object(&mut world, &owner);
	object(&mut world, &listed[0]);
	let stopped = order(&mut world);
	assert_eq!((stopped.due, stopped.objections), (None, ids(&listed)));
	// The objections of keys that were removed stay named, so new keys make no room for more.
	let others = world.keys(1);
	assert_eq!(world.set_log(&owner, log, &others), Ok(()));
	object(&mut world, &others[0]);
	assert_eq!(order(&mut world).objections, ids(&listed));
	// Nor does the order go on once the relay forgot who objected.
	world.pass(30 * DAY);
	assert!(!world.knows(&listed[0]));
	let stopped = order(&mut world);
	assert_eq!((stopped.due, stopped.objections), (None, ids(&listed)));
	// Lifted, it names none, and the next that objects stops it and is named.
	let caller = world.caller(&owner);
	assert_eq!(world.store.lift(&caller, number).expect("lifts"), Ok(()));
	let open = order(&mut world);
	assert_eq!(open.due, Some(world.clock.now() + 30 * DAY));
	assert_eq!(open.objections, []);
	object(&mut world, &others[0]);
	let stopped = order(&mut world);
	assert_eq!((stopped.due, stopped.objections), (None, ids(&others)));
}

#[test]
fn a_code_finds_the_sixteen_mailboxes_that_were_opened_last() {
	let mut world = World::new("limits found");
	let code = KeyId::from_bytes(world.rng.bytes());
	let copy = |n: usize| RecoveryCopy {
		keys: vec![code],
		file: format!("file {n}").into_bytes(),
	};
	let mut mailboxes = vec![world.mailbox];
	for _ in 0..MOST_FOUND {
		world.pass(1_000);
		let mailbox = MailboxId::from_random_bytes(world.rng.bytes());
		world.open(mailbox);
		mailboxes.push(mailbox);
	}
	// The files are set in another order than the mailboxes were opened in.
	let set = |world: &mut World, n: usize, copy: Option<&RecoveryCopy>| {
		let caller = Caller {
			mailbox: mailboxes[n],
			..world.caller(&world.owner)
		};
		let set = world.store.set_recovery(&caller, copy).expect("sets");
		set.expect("an owner device may");
	};
	for n in (1..=MOST_FOUND).rev() {
		set(&mut world, n, Some(&copy(n)));
	}
	let found = |world: &mut World| -> Vec<(MailboxId, Vec<u8>)> {
		let found = world.store.find(&code).expect("looks");
		found
			.into_iter()
			.map(|found| (found.mailbox, found.file))
			.collect()
	};
	let these = |which: &[usize]| -> Vec<(MailboxId, Vec<u8>)> {
		which
			.iter()
			.map(|n| (mailboxes[*n], copy(*n).file))
			.collect()
	};
	let last: Vec<usize> = (1..=MOST_FOUND).rev().collect();
	assert_eq!(found(&mut world), these(&last));
	// One more, the first that was opened, is not among them.
	set(&mut world, 0, Some(&copy(0)));
	assert_eq!(found(&mut world), these(&last));
	// It opens by the code all the same, for one that knows the mailbox.
	let device = world.rng.signing_key();
	let caller = world.caller(&device);
	assert_eq!(world.store.recover(&caller, &code).expect("asks"), Ok(()));
	// Once one of the others gives its file up, it takes the place at the end.
	set(&mut world, MOST_FOUND, None);
	let rest: Vec<usize> = (0..MOST_FOUND).rev().collect();
	assert_eq!(found(&mut world), these(&rest));
}
