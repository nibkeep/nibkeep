//! A relay's mailboxes in their folder, on a clock that the tests set: each rule of what a
//! mailbox takes and keeps, of destroy orders and of guest passes
//! ([Mailboxes](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/mailbox.md), sections 5
//! to 7), and the same state once the database is opened again. The tests of
//! [`with_a_bucket`] run those with blobs again, their whole blobs moved to a bucket.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::path::PathBuf;

use nibkeep_base::cbor::{self, ToCbor as _, Value};
use nibkeep_base::{ChangeId, Hash, MailboxId, SpaceId, StatementId};
use nibkeep_crypto::{Ed25519SigningKey, KeyId, SigningKey};
use nibkeep_log::{
	AccountPage, Change, Draft, Kind, PageBody, Parcel, Payload, Purges, SpaceKeys, WrappedBlobKey,
	WrappedKey,
};
use nibkeep_relay::mailbox::{self, MailboxStore, Renewal, Settings, Ticked};
use nibkeep_relay::testing::{FakeBucket, TestClock, mailboxes};
use nibkeep_sync::mailbox::{
	Access, Caller, GuestPass, JOIN_LIFETIME, Leaving, LeavingOwner, MOST_JOINS, MOST_OF_ONE_KEY,
	MOST_OF_ONE_MAILBOX, MOST_ORDERS, MOST_OWNERS, MOST_PASSES, MailboxOffer, MailboxState,
	Mailboxes, Order, PASS_LIFETIME, Plan, RecoveryCopy, RecoveryJoin, Refusal, Token,
};
use nibkeep_sync::{Holding, item_id};
use nibkeep_testkit::{TestRng, millis_at};
use nibkeep_time::Timestamp;

use crate::folder;

use std::io::Read as _;

/// A day, in milliseconds.
const DAY: u64 = 86_400_000;

/// A gibibyte.
const GIB: u64 = 1 << 30;

/// The relay's clock when a test begins.
fn start() -> u64 {
	millis_at("2027-01-15", 12, 0)
}

thread_local! {
	/// Whether the test's mailboxes keep whole blobs in a bucket, as [`with_a_bucket`] sets.
	static WITH_A_BUCKET: Cell<bool> = const { Cell::new(false) };
}

/// A replica: its key and its endpoint.
#[derive(Clone)]
struct Device {
	key: SigningKey,
	endpoint: [u8; 32],
}

impl Device {
	fn id(&self) -> KeyId {
		self.key.id()
	}
}

/// A relay's mailboxes in a folder of the test's, with one mailbox, opened by its owner
/// device, and one log in it.
struct World {
	rng: TestRng,
	clock: TestClock,
	settings: Settings,
	store: MailboxStore,
	relay: Ed25519SigningKey,
	mailbox: MailboxId,
	space: SpaceId,
	keys: SpaceKeys,
	root: Parcel,
	owner: Device,
	/// The time of the next change.
	millis: u64,
	/// The bucket where whole blobs go, with [`with_a_bucket`].
	bucket: Option<FakeBucket>,
}

impl World {
	/// A world whose mailbox has room for `storage` bytes beside the log's first change.
	fn new(name: &str, settings: Settings, storage: u64) -> Self {
		let mut rng = TestRng::new(name);
		let clock = TestClock::at(start());
		let bucket = WITH_A_BUCKET
			.get()
			.then(|| FakeBucket::start().expect("a bucket"));
		let folder = match bucket {
			Some(_) => crate::folder(&format!("{name}-in-a-bucket")),
			None => crate::folder(name),
		};
		let store = mailboxes(&folder, settings, &clock).expect("opens");
		if let Some(bucket) = &bucket {
			store
				.use_bucket(bucket.client().expect("a client"))
				.expect("takes it");
		}
		let relay = Ed25519SigningKey::from_bytes(&rng.bytes());
		let owner = Device {
			key: rng.signing_key(),
			endpoint: rng.bytes(),
		};
		let space = rng.space_id();
		let keys = SpaceKeys::new(0, rng.key());
		let mut draft = Draft::new([], Timestamp::new(start() - DAY, 0), Payload::default());
		draft.kind = Kind::Governing;
		let root = Change::create(space, &keys, &owner.key, &draft, &mut rng);
		let mut world = Self {
			mailbox: MailboxId::from_random_bytes(rng.bytes()),
			rng,
			clock,
			settings,
			store,
			relay,
			space,
			keys,
			root,
			owner,
			millis: start() - DAY,
			bucket,
		};
		let root_bytes = cbor::to_vec(&world.root.change).len()
			+ world
				.root
				.payload
				.as_ref()
				.map_or(0, |payload| cbor::to_vec(payload).len())
			+ world
				.root
				.keys
				.iter()
				.map(|key| cbor::to_vec(key).len())
				.sum::<usize>();
		let token = world.token(storage.saturating_add(root_bytes as u64));
		let owner = world.owner.clone();
		assert!(
			world
				.store
				.open(&token, &world.caller(&owner))
				.expect("opens")
		);
		world.set_list(&[]);
		world
	}

	fn token(&self, storage: u64) -> Token {
		Token::sign(&self.relay, self.mailbox, storage, self.clock.now() + DAY)
	}

	fn device(&mut self) -> Device {
		Device {
			key: self.rng.signing_key(),
			endpoint: self.rng.bytes(),
		}
	}

	fn caller(&self, device: &Device) -> Caller {
		Caller {
			mailbox: self.mailbox,
			key: device.key.short_key(),
			endpoint: device.endpoint,
		}
	}

	/// Sets the log's access list, as the owner device.
	fn set_list(&mut self, list: &[&Device]) {
		let caller = self.caller(&self.owner.clone());
		let mut list: Vec<KeyId> = list.iter().map(|device| device.id()).collect();
		list.sort();
		self.store
			.set_log(&caller, self.space, self.root.id(), &list)
			.expect("sets")
			.expect("takes");
	}

	/// A change by `author` on `parents`, a second after the last.
	fn change(&mut self, author: &Device, parents: &[ChangeId], purges: Purges) -> Parcel {
		self.millis += 1_000;
		let mut draft = Draft::new(
			parents.iter().copied(),
			Timestamp::new(self.millis, 0),
			Payload::default(),
		);
		draft.purges = purges;
		Change::create(self.space, &self.keys, &author.key, &draft, &mut self.rng)
	}

	/// A change by `author` on `parents`, a second after the last, with a recipe of `len` bytes
	/// at least.
	fn version(&mut self, author: &Device, parents: &[ChangeId], len: usize) -> Parcel {
		self.millis += 1_000;
		let mut draft = Draft::new(
			parents.iter().copied(),
			Timestamp::new(self.millis, 0),
			Payload::default(),
		);
		let (bytes, _) = self.blob(len);
		draft.recipe = Some(bytes);
		Change::create(self.space, &self.keys, &author.key, &draft, &mut self.rng)
	}

	fn send(&mut self, from: &Device, parcel: Parcel) -> bool {
		let caller = self.caller(from);
		self.store
			.receive_change(&caller, self.space, parcel, false)
			.expect("receives")
	}

	/// Sends a change without its recipe, as `from`, which says that it does without that.
	fn send_without(&mut self, from: &Device, parcel: &Parcel) -> bool {
		let caller = self.caller(from);
		let parcel = Parcel {
			recipe: None,
			..parcel.clone()
		};
		self.store
			.receive_change(&caller, self.space, parcel, true)
			.expect("receives")
	}

	/// The change as the mailbox sends it to `to`, which it listed it to as `complete`.
	fn parcel(&mut self, to: &Device, id: ChangeId, complete: bool) -> Option<Parcel> {
		let caller = self.caller(to);
		self.store
			.parcel(&caller, self.space, id, complete)
			.expect("reads")
	}

	/// Whether the mailbox lists a change to `to` as complete.
	fn complete_to(&mut self, to: &Device, id: ChangeId) -> bool {
		self.holdings(to).iter().any(
			|holding| matches!(holding, Holding::Change { id: listed, complete: true, .. } if *listed == id),
		)
	}

	fn holdings(&mut self, of: &Device) -> Vec<Holding> {
		let caller = self.caller(of);
		self.store.holdings(&caller, self.space).expect("lists")
	}

	/// How the mailbox lists a change to the owner: its depth and whether it is complete.
	fn listed(&mut self, id: ChangeId) -> Option<(u64, bool)> {
		let owner = self.owner.clone();
		self.holdings(&owner)
			.into_iter()
			.find_map(|holding| match holding {
				Holding::Change {
					id: listed,
					depth,
					complete,
					..
				} if listed == id => Some((depth, complete)),
				_ => None,
			})
	}

	fn state(&mut self, of: &Device) -> MailboxState {
		let caller = self.caller(of);
		let access = self.store.access(&caller).expect("reads").expect("may use");
		self.store.state(&caller, &access).expect("reads")
	}

	fn order(&mut self, order: &Order) -> Option<u64> {
		let caller = self.caller(&self.owner.clone());
		self.store
			.order(&caller, order)
			.expect("orders")
			.expect("takes")
	}

	fn tick(&self) -> Ticked {
		let ticked = self.store.tick(self.clock.now()).expect("ticks");
		self.check_bucket();
		ticked
	}

	/// Moves the whole blobs to the bucket, with [`with_a_bucket`], as the relay's mover does.
	fn move_blobs(&self) {
		if self.bucket.is_some() {
			self.store.move_to_bucket(&|| false).expect("moves");
			self.check_bucket();
		}
	}

	/// With [`with_a_bucket`], deletes what goes from the bucket, as the relay does, and
	/// checks that the bucket holds the objects that the database names, and no other.
	fn check_bucket(&self) {
		let Some(bucket) = &self.bucket else {
			return;
		};
		self.store.delete_from_bucket(&|| false).expect("deletes");
		let (named, out) = self.store.named_objects().expect("names");
		assert!(out.is_empty(), "objects left to delete: {out:?}");
		let held: BTreeSet<String> = bucket.objects().into_keys().collect();
		assert_eq!(held, named);
		assert_eq!(bucket.open_uploads(), 0);
	}

	/// The mailbox counted what it holds as it went as a count anew does.
	fn assert_counted(&self) {
		for (mailbox, (counted, recounted)) in self.store.counted_and_recounted().expect("counts") {
			assert_eq!(counted, recounted, "the use of {mailbox}");
		}
	}

	/// Opens the database again, as the relay does at a restart.
	fn reopen(&mut self) {
		self.store = mailboxes(&self.folder(), self.settings, &self.clock).expect("opens again");
		if let Some(bucket) = &self.bucket {
			self.store
				.use_bucket(bucket.client().expect("a client"))
				.expect("takes it");
		}
	}

	fn folder(&self) -> PathBuf {
		self.store.folder().to_owned()
	}

	/// A blob of `size` random bytes, and its sealed hash.
	fn blob(&mut self, size: usize) -> (Vec<u8>, Hash) {
		let mut bytes = vec![0; size];
		for chunk in bytes.chunks_mut(32) {
			let random: [u8; 32] = self.rng.bytes();
			chunk.copy_from_slice(&random[..chunk.len()]);
		}
		let sealed = Hash::of(&bytes);
		(bytes, sealed)
	}

	/// A wrapped key, which the relay cannot tell from a good one: random bytes.
	fn wrapped<T: cbor::FromCbor>(&mut self) -> T {
		let nonce: [u8; 24] = self.rng.bytes();
		let ciphertext: [u8; 48] = self.rng.bytes();
		let value = Value::Array(vec![
			0_u8.to_cbor(),
			Value::Array(vec![
				1_u8.to_cbor(),
				Value::Bytes(nonce.to_vec()),
				Value::Bytes(ciphertext.to_vec()),
			]),
		]);
		cbor::from_slice(&cbor::encode(&value)).expect("a wrapped key")
	}

	/// Sends a blob's key and then the blob as `from`, labelled `kept` or temporary: whether
	/// the mailbox holds it whole.
	fn upload(&mut self, from: &Device, bytes: &[u8], sealed: Hash, kept: bool) -> bool {
		let caller = self.caller(from);
		let key: WrappedBlobKey = self.wrapped();
		self.store
			.receive_blob_key(&caller, self.space, sealed, key)
			.expect("receives");
		let offer = MailboxOffer {
			sealed,
			size: bytes.len() as u64,
			kept,
		};
		let taken = self
			.store
			.takes_blobs(&caller, self.space, std::slice::from_ref(&offer))
			.expect("answers");
		let Some(Some(offset)) = taken.first().copied() else {
			return false;
		};
		let mut rest = &bytes[usize::try_from(offset).expect("an offset")..];
		let whole = self
			.store
			.receive_blob_from(&caller, self.space, &offer, offset, &mut rest)
			.expect("receives");
		self.move_blobs();
		whole
	}

	/// The blob's bytes, as the mailbox sends them to `to`.
	fn download(&mut self, to: &Device, sealed: &Hash) -> Option<Vec<u8>> {
		let caller = self.caller(to);
		let (_, mut reader) = self
			.store
			.blob_from(&caller, self.space, sealed, 0)
			.expect("reads")?;
		let mut bytes = Vec::new();
		reader.read_to_end(&mut bytes).expect("reads the file");
		Some(bytes)
	}

	/// From which offset the mailbox takes a new blob that `from` offers, and of which an owner
	/// device gave the key.
	fn takes(&mut self, from: &Device, size: u64, kept: bool) -> Option<u64> {
		let caller = self.caller(from);
		let (_, sealed) = self.blob(16);
		let owner = self.owner.clone();
		self.blob_key(&owner, sealed);
		self.store
			.takes_blobs(&caller, self.space, &[MailboxOffer { sealed, size, kept }])
			.expect("answers")[0]
	}
}

#[test]
fn a_token_opens_a_mailbox_for_its_first_replica_alone() {
	let mut world = World::new("mailbox opens once", Settings::default(), GIB);
	let token = world.token(GIB);
	let owner = world.owner.clone();
	let other = world.device();
	assert!(
		world
			.store
			.open(&token, &world.caller(&owner))
			.expect("opens")
	);
	assert!(
		!world
			.store
			.open(&token, &world.caller(&other))
			.expect("refuses")
	);
	let access = world.store.access(&world.caller(&owner)).expect("reads");
	assert_eq!(
		access,
		Some(Access {
			owner: true,
			may_return: false,
			logs: vec![world.space],
			stands: vec![world.space],
			takes: true,
		})
	);
	assert_eq!(
		world.store.access(&world.caller(&other)).expect("reads"),
		None
	);
	// A replica on the list may use the log, and no other.
	world.set_list(&[&other]);
	assert_eq!(
		world.store.access(&world.caller(&other)).expect("reads"),
		Some(Access {
			owner: false,
			may_return: false,
			logs: vec![world.space],
			stands: vec![world.space],
			takes: true,
		})
	);
	let state = world.state(&owner);
	// The token's limit, with room for the log's first change.
	assert!(
		state
			.storage
			.is_some_and(|storage| (GIB..GIB + 65_536).contains(&storage)),
		"{:?}",
		state.storage
	);
	assert_eq!(state.wait, mailbox::WAIT_DAYS);
	assert_eq!(state.owners, vec![owner.id()]);
	assert_eq!(state.logs[0].list, vec![other.id()]);
	// Another first change for the log breaks the protocol.
	let wrong = world.change(&owner, &[], Purges::default()).id();
	let refused = world
		.store
		.set_log(&world.caller(&owner), world.space, wrong, &[])
		.expect("answers");
	assert!(matches!(refused, Err(Refusal::Broken(_))), "{refused:?}");
	world.reopen();
	assert_eq!(world.state(&owner), state);
}

#[test]
fn changes_wait_for_their_parents_and_go_after_thirty_days() {
	let mut world = World::new("mailbox waiting", Settings::default(), GIB);
	let owner = world.owner.clone();
	let root = world.root.clone();
	let child = world.change(&owner, &[root.id()], Purges::default());
	let grandchild = world.change(&owner, &[child.id()], Purges::default());
	// The grandchild waits, and is listed.
	assert!(world.send(&owner, grandchild.clone()));
	assert_eq!(
		world.listed(grandchild.id()).map(|(_, done)| done),
		Some(true)
	);
	assert!(world.send(&owner, root.clone()));
	assert!(world.send(&owner, child.clone()));
	assert_eq!(world.listed(root.id()), Some((1, true)));
	assert_eq!(world.listed(child.id()), Some((2, true)));
	assert_eq!(world.listed(grandchild.id()), Some((3, true)));
	// A change whose parent never comes goes after 30 days, with its payload and key.
	let missing = ChangeId::from_hash(Hash::of(b"never comes"));
	let orphan = world.change(&owner, &[missing], Purges::default());
	assert!(world.send(&owner, orphan.clone()));
	world.clock.advance(30 * DAY - 1);
	assert_eq!(world.tick().changes, 0);
	world.clock.advance(1);
	assert_eq!(world.tick().changes, 1);
	assert_eq!(world.listed(orphan.id()), None);
	assert!(world.listed(grandchild.id()).is_some());
	world.assert_counted();
	world.reopen();
	assert_eq!(world.listed(grandchild.id()), Some((3, true)));
}

#[test]
fn a_change_is_complete_once_its_author_or_an_owner_gave_a_key() {
	let mut world = World::new("mailbox keys", Settings::default(), GIB);
	let owner = world.owner.clone();
	let author = world.device();
	let other = world.device();
	world.set_list(&[&author, &other]);
	let root = world.root.clone();
	assert!(world.send(&owner, root.clone()));
	let change = world.change(&author, &[root.id()], Purges::default());
	// Another replica gives a wrong key first: the change is not complete.
	let mut wrong = change.clone();
	wrong.keys = world.change(&other, &[root.id()], Purges::default()).keys;
	assert!(world.send(&other, wrong.clone()));
	assert_eq!(world.listed(change.id()), Some((2, false)));
	// It cannot replace its own key.
	let mut again = change.clone();
	again.keys = world.change(&other, &[root.id()], Purges::default()).keys;
	assert!(!world.send(&other, again));
	// The author's key completes it, and spoils nothing: the mailbox sends both.
	assert!(world.send(&author, change.clone()));
	assert_eq!(world.listed(change.id()), Some((2, true)));
	let parcel = world
		.store
		.parcel(&world.caller(&other), world.space, change.id(), true)
		.expect("reads")
		.expect("holds it");
	assert_eq!(parcel.keys.len(), 2);
	assert!(parcel.keys.contains(&change.keys[0]));
	assert!(parcel.keys.contains(&wrong.keys[0]));
	assert_eq!(parcel.payload, change.payload);
	// An owner device's key completes a change too.
	let by_other = world.change(&other, &[root.id()], Purges::default());
	let mut from_owner = by_other.clone();
	from_owner.keys = world.change(&owner, &[root.id()], Purges::default()).keys;
	assert!(world.send(&owner, from_owner));
	assert_eq!(world.listed(by_other.id()), Some((2, true)));
	world.assert_counted();
}

#[test]
fn a_payload_with_another_hash_is_dropped() {
	let mut world = World::new("mailbox payload hash", Settings::default(), GIB);
	let owner = world.owner.clone();
	let root = world.root.clone();
	assert!(world.send(&owner, root.clone()));
	let change = world.change(&owner, &[root.id()], Purges::default());
	let mut wrong = change.clone();
	wrong.payload = world
		.change(&owner, &[root.id()], Purges::default())
		.payload;
	assert!(world.send(&owner, wrong));
	assert_eq!(world.listed(change.id()), Some((2, false)));
	let parcel = world
		.store
		.parcel(&world.caller(&owner), world.space, change.id(), true)
		.expect("reads")
		.expect("holds it");
	assert_eq!(parcel.payload, None);
	// The right payload completes it.
	assert!(world.send(&owner, change.clone()));
	assert_eq!(world.listed(change.id()), Some((2, true)));
	world.assert_counted();
}

#[test]
fn a_change_is_complete_once_the_mailbox_holds_the_recipe_that_its_header_names() {
	let mut world = World::new("mailbox recipes", Settings::default(), GIB);
	let owner = world.owner.clone();
	let root = world.root.clone();
	assert!(world.send(&owner, root.clone()));
	let version = world.version(&owner, &[root.id()], 500);
	let other = world.version(&owner, &[root.id()], 500);
	// Without its recipe, and with another's, which is dropped.
	let mut wrong = version.clone();
	wrong.recipe = None;
	assert!(world.send(&owner, wrong.clone()));
	assert_eq!(world.listed(version.id()), Some((2, false)));
	wrong.recipe.clone_from(&other.recipe);
	assert!(!world.send(&owner, wrong));
	assert_eq!(world.listed(version.id()), Some((2, false)));
	let held = world.parcel(&owner, version.id(), false);
	assert_eq!(held.expect("holds it").recipe, None);
	world.assert_counted();
	// Its own completes it, and goes with it, after a restart too.
	let used = world.state(&owner).used;
	assert!(world.send(&owner, version.clone()));
	assert_eq!(world.listed(version.id()), Some((2, true)));
	assert!(world.state(&owner).used > used + 500);
	world.reopen();
	assert_eq!(world.listed(version.id()), Some((2, true)));
	let held = world.parcel(&owner, version.id(), true);
	assert_eq!(held.expect("holds it"), version);
	assert!(!world.send(&owner, version.clone()), "nothing new");
	world.assert_counted();
	// A change that waits for its parent keeps its recipe too.
	let later = world.version(&owner, &[other.id()], 500);
	assert!(world.send(&owner, later.clone()));
	assert!(world.complete_to(&owner, later.id()));
	assert!(world.send(&owner, other.clone()));
	assert_eq!(world.listed(later.id()), Some((3, true)));
	let held = world.parcel(&owner, later.id(), true);
	assert_eq!(held.expect("holds it"), later);
	world.assert_counted();
}

#[test]
fn a_recipe_goes_with_the_change_that_a_purge_names_or_that_waited_too_long() {
	let mut world = World::new("mailbox recipes purged", Settings::default(), GIB);
	let owner = world.owner.clone();
	let root = world.root.clone();
	assert!(world.send(&owner, root.clone()));
	let empty = world.state(&owner).used;
	// One that waits for a change that never comes goes after 30 days, with its recipe.
	let missing = world.version(&owner, &[root.id()], 500);
	let waiting = world.version(&owner, &[missing.id()], 500);
	assert!(world.send(&owner, waiting));
	assert!(world.state(&owner).used > empty + 500);
	world.clock.set(start() + 30 * DAY);
	world.tick();
	assert_eq!(world.state(&owner).used, empty);
	world.assert_counted();
	// What a purge names is hidden at once, and taken no more.
	let version = world.version(&owner, &[root.id()], 500);
	assert!(world.send(&owner, version.clone()));
	let purges = Purges {
		changes: [version.id()].into(),
		..Purges::default()
	};
	let purge = world.change(&owner, &[version.id()], purges);
	assert!(world.send(&owner, purge.clone()));
	let order = Order::Purge {
		log: world.space,
		change: purge.id(),
	};
	world.order(&order).expect("an order");
	for passed in [false, true] {
		if passed {
			world.clock.set(start() + 60 * DAY);
			assert_eq!(world.tick().orders, 1);
		}
		assert_eq!(world.listed(version.id()), Some((2, false)));
		let held = world.parcel(&owner, version.id(), false);
		let held = held.expect("holds the header");
		assert_eq!((held.payload, held.recipe), (None, None));
		assert!(!world.send(&owner, version.clone()));
		assert!(!world.send_without(&owner, &version));
		assert!(!world.complete_to(&owner, version.id()));
		world.assert_counted();
	}
}

#[test]
fn a_mailbox_notes_who_does_without_a_recipe_for_that_replica_alone() {
	let mut world = World::new("mailbox without recipes", Settings::default(), GIB);
	let owner = world.owner.clone();
	let author = world.device();
	let other = world.device();
	world.set_list(&[&author, &other]);
	let root = world.root.clone();
	assert!(world.send(&owner, root.clone()));
	let version = world.version(&author, &[root.id()], 500);
	let to = |world: &mut World| {
		[&owner, &author, &other].map(|device| world.complete_to(device, version.id()))
	};
	assert!(world.send_without(&author, &version));
	assert_eq!(to(&mut world), [false, true, false]);
	// It is told again, and so are others, of whose keys none completes the change.
	assert!(!world.send_without(&author, &version));
	assert!(world.send_without(&other, &version) || version.keys.is_empty());
	world.reopen();
	assert_eq!(to(&mut world), [false, true, true]);
	world.assert_counted();
	// To ask for the change that it listed as not complete says nothing of the recipe, as a
	// replica does in the same sync as it says that it does without it. To ask for the one
	// that it listed as complete says that the replica lacks the recipe now.
	for (complete, listed) in [(false, true), (true, false)] {
		let held = world.parcel(&other, version.id(), complete);
		assert_eq!(held.expect("holds it").recipe, None);
		assert_eq!(world.complete_to(&other, version.id()), listed);
	}
	assert_eq!(to(&mut world), [false, true, false]);
	// A replica whose key the relay forgot is known no more.
	let caller = world.caller(&author);
	let welcomed = world.store.welcome(&caller).expect("reads");
	assert!(welcomed.is_some());
	world.set_list(&[&other]);
	world.clock.advance(30 * DAY);
	world.tick();
	world.set_list(&[&author, &other]);
	assert_eq!(to(&mut world), [false; 3]);
	assert!(!world.send_without(&author, &version));
	assert_eq!(to(&mut world), [false, true, false]);
	// Once the recipe comes, the change is complete to all, and the notes go.
	assert!(world.send(&owner, version.clone()));
	assert_eq!(to(&mut world), [true; 3]);
	assert!(!world.send_without(&author, &version), "nothing to note");
	let held = world.parcel(&author, version.id(), true);
	assert_eq!(held.expect("holds it").recipe, version.recipe);
	assert_eq!(to(&mut world), [true; 3]);
	world.assert_counted();
}

#[test]
fn a_recipe_that_does_not_fit_leaves_its_change_not_complete() {
	let mut world = World::new("mailbox recipes room", Settings::default(), 4_000);
	let owner = world.owner.clone();
	let root = world.root.clone();
	assert!(world.send(&owner, root.clone()));
	// A temporary file goes for it.
	let (temporary, temporary_hash) = world.blob(1_000);
	assert!(world.upload(&owner, &temporary, temporary_hash, false));
	let fits = world.version(&owner, &[root.id()], 1_200);
	assert!(world.send(&owner, fits.clone()));
	assert!(world.complete_to(&owner, fits.id()));
	let larger = world.version(&owner, &[root.id()], 2_500);
	assert!(world.send(&owner, larger.clone()));
	assert!(!world.complete_to(&owner, larger.id()));
	assert_eq!(world.download(&owner, &temporary_hash), Some(temporary));
	let small = world.version(&owner, &[root.id()], 600);
	assert!(world.send(&owner, small.clone()));
	assert!(world.complete_to(&owner, small.id()));
	assert_eq!(world.download(&owner, &temporary_hash), None);
	world.assert_counted();
	// Nor is one kept past what its sender may upload in a day.
	let settings = Settings {
		upload: 16_000,
		..Settings::default()
	};
	let mut world = World::new("mailbox recipes uploads", settings, GIB);
	let owner = world.owner.clone();
	let root = world.root.clone();
	assert!(world.send(&owner, root.clone()));
	let [first, version] = [6_000; 2].map(|len| world.version(&owner, &[root.id()], len));
	assert!(world.send(&owner, first.clone()));
	assert!(world.complete_to(&owner, first.id()));
	assert!(world.send(&owner, version.clone()));
	assert!(!world.complete_to(&owner, version.id()));
	world.clock.advance(DAY);
	assert!(world.send(&owner, version.clone()));
	assert!(world.complete_to(&owner, version.id()));
	world.assert_counted();
}

#[test]
fn the_storage_limit_takes_temporary_files_first_then_only_headers_and_keys() {
	// Room for three blobs of 4 KiB and their keys.
	let storage = 3 * 4096 + 800;
	let mut world = World::new("mailbox storage", Settings::default(), storage);
	let owner = world.owner.clone();
	let root = world.root.clone();
	assert!(world.send(&owner, root.clone()));
	let (first, first_hash) = world.blob(4096);
	let (second, second_hash) = world.blob(4096);
	let (kept, kept_hash) = world.blob(4096);
	assert!(world.upload(&owner, &first, first_hash, false));
	world.clock.advance(1_000);
	assert!(world.upload(&owner, &second, second_hash, false));
	world.clock.advance(1_000);
	assert!(world.upload(&owner, &kept, kept_hash, true));
	// A fourth needs room: the oldest temporary file goes.
	let (fourth, fourth_hash) = world.blob(4096);
	assert!(world.upload(&owner, &fourth, fourth_hash, true));
	assert_eq!(world.download(&owner, &first_hash), None);
	assert_eq!(world.download(&owner, &second_hash), Some(second));
	assert_eq!(world.download(&owner, &kept_hash), Some(kept));
	// One that would not fit even without the temporary files is not taken, and none goes.
	assert_eq!(world.takes(&owner, 8192, true), None);
	assert!(world.download(&owner, &second_hash).is_some());
	// Once only kept files are left, payloads are not taken, but headers and keys are.
	let (fifth, fifth_hash) = world.blob(4096);
	assert!(world.upload(&owner, &fifth, fifth_hash, true));
	assert!(world.download(&owner, &second_hash).is_none());
	let mut over = 0;
	let mut parent = root.id();
	for _ in 0..40 {
		let change = world.change(&owner, &[parent], Purges::default());
		parent = change.id();
		assert!(world.send(&owner, change.clone()));
		if !world.listed(change.id()).expect("listed").1 {
			over += 1;
			let parcel = world
				.store
				.parcel(&world.caller(&owner), world.space, change.id(), true)
				.expect("reads")
				.expect("holds the header");
			assert_eq!(parcel.payload, None);
			assert_eq!(parcel.keys.len(), 1, "the key is taken");
		}
	}
	assert!(over > 0, "the mailbox filled up");
	world.assert_counted();
}

#[test]
fn the_upload_limit_resets_at_midnight_in_utc_and_counts_an_added_key_against_its_adder() {
	let settings = Settings {
		upload: 10_000,
		..Settings::default()
	};
	let mut world = World::new("mailbox upload limit", settings, GIB);
	world.clock.set(millis_at("2027-01-15", 23, 0));
	let owner = world.owner.clone();
	let listed = world.device();
	let added = world.device();
	world.set_list(&[&listed]);
	let caller = world.caller(&listed);
	world
		.store
		.add_key(&caller, world.space, added.id())
		.expect("adds")
		.expect("takes");
	// A key that another added adds none.
	let third = world.device();
	let refused = world
		.store
		.add_key(&world.caller(&added), world.space, third.id())
		.expect("answers");
	assert_eq!(refused, Err(Refusal::NotAllowed));
	let (bytes, sealed) = world.blob(8_000);
	assert!(world.upload(&added, &bytes, sealed, true));
	// What the added key uploaded counts against the replica that added it.
	assert!(world.state(&listed).uploaded >= 8_000);
	assert_eq!(world.state(&added).uploaded, world.state(&listed).uploaded);
	assert_eq!(world.takes(&listed, 4_000, true), None);
	assert_eq!(world.takes(&added, 4_000, true), None);
	// The owner device has a limit of its own.
	assert_eq!(world.takes(&owner, 4_000, true), Some(0));
	world.clock.set(millis_at("2027-01-16", 0, 0) - 1);
	assert_eq!(world.takes(&listed, 4_000, true), None);
	world.clock.set(millis_at("2027-01-16", 0, 0));
	assert_eq!(world.takes(&listed, 4_000, true), Some(0));
	assert_eq!(world.state(&listed).uploaded, 0);
	// Over the limit, no more headers are taken either.
	world.clock.set(millis_at("2027-01-16", 1, 0));
	let root = world.root.clone();
	assert!(world.send(&listed, root.clone()));
	let left = 10_000 - world.state(&listed).uploaded;
	let (bytes, sealed) = world.blob(usize::try_from(left).expect("a size") - 600);
	assert!(world.upload(&listed, &bytes, sealed, true));
	let mut taken = 0;
	let mut parent = root.id();
	for _ in 0..10 {
		let change = world.change(&listed, &[parent], Purges::default());
		parent = change.id();
		if world.send(&listed, change) {
			taken += 1;
		}
	}
	assert!(taken < 10, "the limit held headers back");
	assert!(world.state(&listed).uploaded <= 10_000);
	world.assert_counted();
}

#[test]
fn a_mailbox_takes_so_much_a_day_from_all_its_replicas_whatever_keys_come_and_go() {
	let settings = Settings {
		upload: 10_000,
		..Settings::default()
	};
	let mut world = World::new("mailbox daily limit", settings, GIB);
	let owner = world.owner.clone();
	let most = 10_000 * mailbox::MOST_LIMITS;
	// An owner device lists one key after another, each with an upload limit of its own.
	let mut taken = 0;
	for _ in 0..mailbox::MOST_LIMITS + 4 {
		let device = world.device();
		world.set_list(&[&device]);
		let (bytes, sealed) = world.blob(9_000);
		if world.upload(&device, &bytes, sealed, true) {
			taken += 9_000;
		}
		assert!(world.state(&device).uploaded <= 10_000);
	}
	assert!(taken > most / 2, "{taken}");
	assert!(taken <= most, "{taken}");
	// Then it takes no more of any, the owner device included, whose state says so.
	let left = 10_000 - world.state(&owner).uploaded;
	assert_eq!(world.takes(&owner, left + 1, true), None);
	// Until the relay's midnight.
	world.clock.advance(DAY);
	assert_eq!(world.takes(&owner, 9_000, true), Some(0));
	world.assert_counted();
}

#[test]
fn a_mailbox_lists_wrapped_keys_by_their_items_and_reads_each_as_it_is_asked_for() {
	let mut world = World::new("mailbox lists items", Settings::default(), GIB);
	let owner = world.owner.clone();
	let caller = world.caller(&owner);
	let space = world.space;
	let sealed = [Hash::of(b"one"), Hash::of(b"two")];
	for sealed in sealed {
		let key: WrappedBlobKey = world.wrapped();
		(world.store.receive_blob_key(&caller, space, sealed, key)).expect("receives");
	}
	let statement = StatementId::from_bytes([7; 16]);
	let key: WrappedKey = world.wrapped();
	(world
		.store
		.receive_record_key(&caller, space, statement, key))
	.expect("receives");
	let listed = world.store.listed(&caller, space).expect("lists");
	assert_eq!((listed.record_keys.len(), listed.blob_keys.len()), (1, 2));
	assert!(
		!listed
			.whole
			.iter()
			.any(|holding| matches!(holding, Holding::RecordKey { .. } | Holding::BlobKey { .. }))
	);
	for item in listed.record_keys.iter().chain(&listed.blob_keys) {
		let read = world.store.key(&caller, space, item).expect("reads");
		assert_eq!(read.as_ref().map(item_id), Some(*item));
	}
	assert_eq!(
		world.store.key(&caller, space, &[9; 32]).expect("reads"),
		None
	);
	// One that an order hides since is not read, nor listed.
	let hides = Order::BadItems {
		log: space,
		items: vec![listed.record_keys[0]],
	};
	world.order(&hides).expect("orders");
	let read = world.store.key(&caller, space, &listed.record_keys[0]);
	assert_eq!(read.expect("reads"), None);
	let again = world.store.listed(&caller, space).expect("lists");
	assert_eq!(again.record_keys, Vec::<[u8; 32]>::new());
	assert_eq!(again.blob_keys, listed.blob_keys);
}

#[test]
fn temporary_files_go_after_thirty_days_and_parts_after_a_week() {
	let mut world = World::new("mailbox temporary", Settings::default(), GIB);
	let owner = world.owner.clone();
	let (temporary, temporary_hash) = world.blob(1000);
	let (kept, kept_hash) = world.blob(1000);
	assert!(world.upload(&owner, &temporary, temporary_hash, false));
	assert!(world.upload(&owner, &kept, kept_hash, true));
	// A part that a cut transfer left, which goes on from its end.
	let (part, part_hash) = world.blob(3000);
	let caller = world.caller(&owner);
	let key: WrappedBlobKey = world.wrapped();
	world
		.store
		.receive_blob_key(&caller, world.space, part_hash, key)
		.expect("receives");
	let offer = MailboxOffer {
		sealed: part_hash,
		size: 3000,
		kept: true,
	};
	assert_eq!(
		world
			.store
			.takes_blobs(&caller, world.space, std::slice::from_ref(&offer))
			.expect("answers"),
		vec![Some(0)]
	);
	let mut first = &part[..1200];
	assert!(
		!world
			.store
			.receive_blob_from(&caller, world.space, &offer, 0, &mut first)
			.expect("receives")
	);
	world.reopen();
	assert_eq!(
		world
			.store
			.takes_blobs(&caller, world.space, std::slice::from_ref(&offer))
			.expect("answers"),
		vec![Some(1200)]
	);
	world.assert_counted();
	world.clock.advance(7 * DAY);
	assert_eq!(world.tick().files, 1, "the part");
	assert_eq!(
		world
			.store
			.takes_blobs(&caller, world.space, std::slice::from_ref(&offer))
			.expect("answers"),
		vec![Some(0)]
	);
	world.clock.set(start() + 30 * DAY);
	assert_eq!(world.tick().files, 1, "the temporary file");
	assert_eq!(world.download(&owner, &temporary_hash), None);
	assert_eq!(world.download(&owner, &kept_hash), Some(kept));
	// The mailbox asks for the temporary file no more.
	let wanted = world
		.store
		.wanted_blobs(&caller, world.space, &BTreeSet::new(), 10)
		.expect("lists");
	assert!(!wanted.contains(&temporary_hash), "{wanted:?}");
	assert!(wanted.contains(&part_hash));
	world.assert_counted();
	// But it takes it as a replica offers it, for 30 days again.
	assert!(world.upload(&owner, &temporary, temporary_hash, false));
	assert_eq!(world.download(&owner, &temporary_hash), Some(temporary));
	world.clock.advance(30 * DAY - 1);
	assert_eq!(world.tick().files, 0);
	world.clock.advance(1);
	assert_eq!(world.tick().files, 1, "the temporary file again");
	let wanted = world
		.store
		.wanted_blobs(&caller, world.space, &BTreeSet::new(), 10)
		.expect("lists");
	assert!(!wanted.contains(&temporary_hash), "{wanted:?}");
	world.assert_counted();
}

#[test]
fn a_blob_that_the_mailbox_holds_takes_the_label_that_it_is_offered_with() {
	let mut world = World::new("mailbox labels", Settings::default(), GIB);
	let owner = world.owner.clone();
	let blobs: Vec<(Vec<u8>, Hash)> = (0..3).map(|_| world.blob(1000)).collect();
	for (bytes, sealed) in &blobs {
		assert!(world.upload(&owner, bytes, *sealed, false));
	}
	let used = world.state(&owner).used;
	let offer = |sealed: Hash, size: u64, kept: bool| MailboxOffer { sealed, size, kept };
	world.clock.advance(20 * DAY);
	// Offered as temporary, it counts as having come now; as kept, it stays for good, also as
	// a replica offers it as temporary later.
	for (at, kept) in [(0, false), (1, true), (1, false)] {
		let offer = offer(blobs[at].1, 1000, kept);
		assert_eq!(world.takes_offer(&owner, &offer), Some(1000), "its size");
		assert!(world.receive(&owner, &offer, 1000, &[]));
	}
	// One of another size is not that blob, and one without a key is of no log.
	assert_eq!(
		world.takes_offer(&owner, &offer(blobs[0].1, 999, true)),
		None
	);
	assert_eq!(
		world.takes_offer(&owner, &offer(blobs[0].1, 1001, true)),
		None
	);
	let (_, keyless) = world.blob(16);
	assert_eq!(world.takes_offer(&owner, &offer(keyless, 16, true)), None);
	assert_eq!(world.state(&owner).used, used);
	world.assert_counted();
	world.clock.advance(10 * DAY);
	assert_eq!(world.tick().files, 1, "the one not offered again");
	assert_eq!(world.download(&owner, &blobs[2].1), None);
	world.clock.advance(20 * DAY);
	assert_eq!(world.tick().files, 1, "the one offered as temporary");
	assert_eq!(world.download(&owner, &blobs[0].1), None);
	world.clock.advance(100 * DAY);
	world.tick();
	assert_eq!(
		world.download(&owner, &blobs[1].1),
		Some(blobs[1].0.clone())
	);
	world.assert_counted();
}

#[test]
fn a_temporary_file_that_becomes_a_kept_one_counts_as_uploaded() {
	let settings = Settings {
		upload: 20_000,
		..Settings::default()
	};
	let mut world = World::new("mailbox label limit", settings, GIB);
	let owner = world.owner.clone();
	let infected = world.device();
	world.set_list(&[&infected]);
	let mut offers = Vec::new();
	for _ in 0..2 {
		let (bytes, sealed) = world.blob(9_000);
		assert!(world.upload(&owner, &bytes, sealed, false));
		offers.push(MailboxOffer {
			sealed,
			size: 9_000,
			kept: true,
		});
	}
	// A day later, a replica of the log makes them kept files, as far as its limit goes.
	world.clock.advance(DAY);
	let (spare, sealed) = world.blob(5_000);
	assert!(world.upload(&infected, &spare, sealed, false));
	let before = world.state(&infected).uploaded;
	let caller = world.caller(&infected);
	let taken = world.store.takes_blobs(&caller, world.space, &offers);
	assert_eq!(taken.expect("answers"), [Some(9_000), None]);
	assert!(world.receive(&infected, &offers[0], 9_000, &[]));
	assert_eq!(world.state(&infected).uploaded, before + 9_000);
	assert!(!world.receive(&infected, &offers[1], 9_000, &[]));
	// Of a kept file, or offered as a temporary one, a label costs nothing.
	assert!(world.receive(&infected, &offers[0], 9_000, &[]));
	let temporary = MailboxOffer {
		kept: false,
		..offers[1]
	};
	assert_eq!(world.takes_offer(&infected, &temporary), Some(9_000));
	assert!(world.receive(&infected, &temporary, 9_000, &[]));
	assert_eq!(world.state(&infected).uploaded, before + 9_000);
	world.assert_counted();
	world.clock.advance(30 * DAY);
	assert_eq!(world.tick().files, 2, "the one refused, and the spare one");
	assert!(world.download(&owner, &offers[0].sealed).is_some());
	assert_eq!(world.download(&owner, &offers[1].sealed), None);
}

/// A log with a caption and a purge of it, both accepted: the purge's parcel.
fn purged(world: &mut World) -> (Parcel, Parcel) {
	let owner = world.owner.clone();
	let root = world.root.clone();
	assert!(world.send(&owner, root.clone()));
	let caption = world.change(&owner, &[root.id()], Purges::default());
	assert!(world.send(&owner, caption.clone()));
	let purges = Purges {
		changes: [caption.id()].into(),
		..Purges::default()
	};
	let purge = world.change(&owner, &[caption.id()], purges);
	assert!(world.send(&owner, purge.clone()));
	(caption, purge)
}

#[test]
fn a_purge_hides_at_once_and_destroys_after_the_wait_for_good() {
	let mut world = World::new("mailbox purge", Settings::default(), GIB);
	let owner = world.owner.clone();
	let (caption, purge) = purged(&mut world);
	let before = world.state(&owner).used;
	let order = Order::Purge {
		log: world.space,
		change: purge.id(),
	};
	let number = world.order(&order).expect("an order");
	// The same order gets the same number; a change that purges nothing is not taken.
	assert_eq!(world.order(&order), Some(number));
	assert_eq!(
		world.order(&Order::Purge {
			log: world.space,
			change: caption.id(),
		}),
		None
	);
	// What it names is hidden at once, and not counted.
	assert_eq!(world.listed(caption.id()), Some((2, false)));
	let parcel = world
		.store
		.parcel(&world.caller(&owner), world.space, caption.id(), true)
		.expect("reads")
		.expect("holds the header");
	assert_eq!((parcel.payload, parcel.keys.len()), (None, 0));
	assert!(world.state(&owner).used < before);
	assert!(!world.send(&owner, caption.clone()));
	let state = world.state(&owner);
	assert_eq!(state.orders.len(), 1);
	assert_eq!(state.orders[0].due, Some(start() + 30 * DAY));
	world.assert_counted();
	// Nothing goes before the wait time has passed.
	world.clock.set(start() + 30 * DAY - 1);
	assert_eq!(world.tick().orders, 0);
	world.clock.set(start() + 30 * DAY);
	assert_eq!(world.tick().orders, 1);
	assert_eq!(world.state(&owner).orders, []);
	// What it destroyed is taken from no replica again, after a restart too.
	world.reopen();
	assert!(!world.send(&owner, caption.clone()));
	assert_eq!(world.listed(caption.id()), Some((2, false)));
	world.assert_counted();
}

#[test]
fn an_objection_stops_an_order_a_lift_starts_its_wait_again_and_a_cancel_lists_all_again() {
	let mut world = World::new("mailbox objections", Settings::default(), GIB);
	let owner = world.owner.clone();
	let replica = world.device();
	world.set_list(&[&replica]);
	let (caption, purge) = purged(&mut world);
	let number = world
		.order(&Order::Purge {
			log: world.space,
			change: purge.id(),
		})
		.expect("an order");
	let caller = world.caller(&replica);
	world
		.store
		.object(&caller, number)
		.expect("objects")
		.expect("takes");
	let state = world.state(&replica);
	assert_eq!(state.orders[0].due, None);
	assert_eq!(state.orders[0].objections, vec![replica.id()]);
	world.clock.set(start() + 40 * DAY);
	assert_eq!(world.tick().orders, 0, "a stopped order destroys nothing");
	// A lift opens it again, with the whole wait time from then on.
	let owner_caller = world.caller(&owner);
	world
		.store
		.lift(&owner_caller, number)
		.expect("lifts")
		.expect("takes");
	let state = world.state(&owner);
	assert_eq!(state.orders[0].due, Some(start() + 70 * DAY));
	assert_eq!(state.orders[0].objections, []);
	world.clock.set(start() + 70 * DAY - 1);
	assert_eq!(world.tick().orders, 0);
	// A cancel lists and sends what it named again.
	world
		.store
		.cancel(&owner_caller, number)
		.expect("cancels")
		.expect("takes");
	assert_eq!(world.listed(caption.id()), Some((2, true)));
	world.clock.set(start() + 80 * DAY);
	assert_eq!(world.tick().orders, 0);
	assert_eq!(world.listed(caption.id()), Some((2, true)));
	world.assert_counted();
}

#[test]
fn bad_items_go_with_what_builds_on_them() {
	let mut world = World::new("mailbox bad items", Settings::default(), GIB);
	let owner = world.owner.clone();
	let outsider = world.device();
	world.set_list(&[&outsider]);
	let root = world.root.clone();
	assert!(world.send(&owner, root.clone()));
	let bad = world.change(&outsider, &[root.id()], Purges::default());
	let on_bad = world.change(&owner, &[bad.id()], Purges::default());
	let good = world.change(&owner, &[root.id()], Purges::default());
	for parcel in [&bad, &on_bad, &good] {
		assert!(world.send(&outsider, parcel.clone()));
	}
	let (depth, complete) = world.listed(bad.id()).expect("listed");
	let item = item_id(&Holding::Change {
		id: bad.id(),
		millis: 0,
		depth,
		complete,
	});
	world
		.order(&Order::BadItems {
			log: world.space,
			items: vec![item],
		})
		.expect("an order");
	assert_eq!(world.listed(bad.id()), None);
	assert_eq!(world.listed(on_bad.id()), None);
	assert!(world.listed(good.id()).is_some());
	// Nothing new builds on it meanwhile.
	let later = world.change(&owner, &[bad.id()], Purges::default());
	assert!(!world.send(&owner, later.clone()));
	world.clock.set(start() + 30 * DAY);
	assert_eq!(world.tick().orders, 1);
	assert!(!world.send(&outsider, bad.clone()));
	assert!(!world.send(&owner, later));
	assert_eq!(world.listed(bad.id()), None);
	assert!(world.listed(good.id()).is_some());
	world.assert_counted();
}

#[test]
fn a_released_kept_file_becomes_temporary_once_the_wait_time_ends() {
	let mut world = World::new("mailbox release", Settings::default(), GIB);
	let owner = world.owner.clone();
	let (kept, sealed) = world.blob(2000);
	assert!(world.upload(&owner, &kept, sealed, true));
	world
		.order(&Order::Release {
			log: world.space,
			blobs: vec![sealed],
		})
		.expect("an order");
	// Released, it is sent until the wait time ends.
	assert_eq!(world.download(&owner, &sealed), Some(kept));
	world.clock.set(start() + 30 * DAY);
	let ticked = world.tick();
	assert_eq!((ticked.orders, ticked.files), (1, 1));
	assert_eq!(world.download(&owner, &sealed), None);
	world.assert_counted();
}

#[test]
fn released_recipes_go_once_the_wait_time_ends_and_leave_their_changes_complete() {
	let mut world = World::new("mailbox release recipes", Settings::default(), GIB);
	let owner = world.owner.clone();
	let root = world.root.clone();
	assert!(world.send(&owner, root.clone()));
	let versions: Vec<Parcel> = (0..3)
		.map(|_| world.version(&owner, &[root.id()], 500))
		.collect();
	let [released, cancelled, never_held] = versions.as_slice() else {
		unreachable!("three versions");
	};
	assert!(world.send(&owner, released.clone()));
	assert!(world.send(&owner, cancelled.clone()));
	let without = Parcel {
		recipe: None,
		..never_held.clone()
	};
	assert!(world.send(&owner, without));
	let order_of = |of: &[&Parcel]| Order::ReleaseRecipes {
		log: world.space,
		changes: of.iter().map(|version| version.id()).collect(),
	};
	let (one, two) = (
		order_of(&[released, never_held]),
		order_of(&[released, cancelled]),
	);
	assert_eq!(world.order(&order_of(&[never_held, &root])), None);
	let number = world.order(&one).expect("an order");
	assert_eq!(world.order(&one), Some(number), "the same order");
	let taken_back = world.order(&two).expect("another order");
	let used = world.state(&owner).used;
	let recipe = |world: &mut World, version: &Parcel| {
		let held = world.parcel(&owner, version.id(), true);
		held.expect("holds it").recipe
	};
	// It hides nothing until the wait time ends.
	for version in [released, cancelled] {
		assert_eq!(world.listed(version.id()), Some((2, true)));
		assert_eq!(recipe(&mut world, version), version.recipe);
	}
	let caller = world.caller(&owner);
	(world.store.cancel(&caller, taken_back).expect("cancels")).expect("takes");
	world.clock.set(start() + 30 * DAY);
	assert_eq!(world.tick().orders, 1);
	world.assert_counted();
	assert!(world.state(&owner).used < used - 500);
	world.reopen();
	// The change stays, complete, and no replica brings its recipe back.
	for _ in 0..2 {
		assert_eq!(world.listed(released.id()), Some((2, true)));
		assert_eq!(recipe(&mut world, released), None);
		assert!(!world.send(&owner, released.clone()));
		assert!(!world.send_without(&owner, released));
	}
	assert_eq!(recipe(&mut world, cancelled), cancelled.recipe);
	// One that the mailbox did not hold is not released: it still comes.
	assert_eq!(world.listed(never_held.id()), Some((2, false)));
	assert!(world.send(&owner, never_held.clone()));
	assert_eq!(recipe(&mut world, never_held), never_held.recipe);
	assert_eq!(
		world.order(&one),
		Some(taken_back + 1),
		"it holds one of them"
	);
	world.assert_counted();
}

#[test]
fn a_removed_log_and_a_closed_mailbox_hold_nothing_and_the_token_opens_it_no_more() {
	let mut world = World::new("mailbox close", Settings::default(), GIB);
	let owner = world.owner.clone();
	let replica = world.device();
	world.set_list(&[&replica]);
	let root = world.root.clone();
	assert!(world.send(&owner, root.clone()));
	let (bytes, sealed) = world.blob(1000);
	assert!(world.upload(&owner, &bytes, sealed, true));
	world
		.order(&Order::RemoveLog { log: world.space })
		.expect("an order");
	assert_eq!(world.holdings(&owner), []);
	assert!(!world.send(&owner, root.clone()));
	assert_eq!(world.download(&owner, &sealed), None);
	world.clock.set(start() + 30 * DAY);
	assert_eq!(world.tick().orders, 1);
	assert_eq!(world.state(&owner).logs, []);
	// The log may be added again, anew.
	world.set_list(&[&replica]);
	assert!(world.send(&owner, root.clone()));
	assert_eq!(world.listed(root.id()), Some((1, true)));
	let number = world.order(&Order::Close).expect("an order");
	assert_eq!(world.holdings(&owner), []);
	// Replicas still read the state and object.
	let replica_caller = world.caller(&replica);
	world
		.store
		.object(&replica_caller, number)
		.expect("objects")
		.expect("takes");
	let owner_caller = world.caller(&owner);
	world
		.store
		.lift(&owner_caller, number)
		.expect("lifts")
		.expect("takes");
	world.clock.set(start() + 60 * DAY);
	assert_eq!(world.tick().orders, 1);
	assert_eq!(world.store.access(&owner_caller).expect("reads"), None);
	assert_eq!(world.store.mailboxes().expect("lists"), []);
	let token = world.token(GIB);
	assert!(!world.store.open(&token, &owner_caller).expect("refuses"));
	assert_eq!(
		std::fs::read_dir(world.folder().join(mailbox::BLOBS))
			.expect("lists")
			.count(),
		0
	);
}

#[test]
fn a_mailbox_holds_sixty_four_orders_at_once() {
	let mut world = World::new("mailbox orders", Settings::default(), GIB);
	let owner = world.owner.clone();
	let caller = world.caller(&owner);
	let mut logs = Vec::new();
	for _ in 0..=MOST_ORDERS {
		let log = world.rng.space_id();
		world
			.store
			.set_log(&caller, log, world.root.id(), &[])
			.expect("sets")
			.expect("takes");
		logs.push(log);
	}
	for log in &logs[..MOST_ORDERS] {
		assert!(world.order(&Order::RemoveLog { log: *log }).is_some());
	}
	assert_eq!(
		world.order(&Order::RemoveLog {
			log: logs[MOST_ORDERS]
		}),
		None
	);
}

#[test]
fn a_guest_pass_works_once_for_an_hour_and_sixteen_are_open_at_most() {
	let mut world = World::new("mailbox passes", Settings::default(), GIB);
	let owner = world.owner.clone();
	let caller = world.caller(&owner);
	let mut passes = Vec::new();
	for _ in 0..MOST_PASSES {
		passes.push(
			world
				.store
				.guest_pass(&caller)
				.expect("asks")
				.expect("a pass"),
		);
	}
	assert_eq!(
		world.store.guest_pass(&caller).expect("asks"),
		Err(Refusal::Busy)
	);
	let guest: [u8; 32] = world.rng.bytes();
	let until = world
		.store
		.present(&passes[0].pass, &guest)
		.expect("presents")
		.expect("it works");
	assert_eq!(until, start() + PASS_LIFETIME);
	assert!(world.store.forwards(&guest).expect("reads"));
	assert_eq!(
		world
			.store
			.present(&passes[0].pass, &guest)
			.expect("presents"),
		None
	);
	world.reopen();
	assert!(world.store.forwards(&guest).expect("reads"));
	// An hour on, the passes have expired, and the guest is forwarded no more.
	world.clock.advance(PASS_LIFETIME + 1);
	assert_eq!(
		world
			.store
			.present(&passes[1].pass, &guest)
			.expect("presents"),
		None
	);
	assert!(!world.store.forwards(&guest).expect("reads"));
	world.tick();
	assert!(world.store.guest_pass(&caller).expect("asks").is_ok());
}

#[test]
fn the_relay_forwards_for_the_endpoints_that_proved_a_listed_key() {
	let mut world = World::new("mailbox endpoints", Settings::default(), GIB);
	let owner = world.owner.clone();
	let replica = world.device();
	let outsider = world.device();
	world.set_list(&[&replica]);
	for device in [&owner, &replica, &outsider] {
		let caller = world.caller(device);
		world.store.welcome(&caller).expect("welcomes");
	}
	assert!(world.store.forwards(&owner.endpoint).expect("reads"));
	assert!(world.store.forwards(&replica.endpoint).expect("reads"));
	assert!(!world.store.forwards(&outsider.endpoint).expect("reads"));
	// It knows the same ones, so that strangers do not keep them out.
	assert_eq!(
		world.store.known_endpoints().expect("reads"),
		BTreeSet::from([owner.endpoint, replica.endpoint])
	);
	// Off the list, the replica's endpoint is forwarded for no more, though it says hello.
	world.set_list(&[]);
	assert!(!world.store.forwards(&replica.endpoint).expect("reads"));
	let caller = world.caller(&replica);
	assert!(world.store.welcome(&caller).expect("welcomes").is_some());
	assert!(!world.store.forwards(&replica.endpoint).expect("reads"));
	assert_eq!(
		world.store.known_endpoints().expect("reads"),
		BTreeSet::from([owner.endpoint])
	);
	world.reopen();
	assert!(world.store.forwards(&owner.endpoint).expect("reads"));
}

#[test]
fn a_record_key_of_a_purged_statement_is_taken_no_more() {
	let mut world = World::new("mailbox record keys", Settings::default(), GIB);
	let owner = world.owner.clone();
	let root = world.root.clone();
	assert!(world.send(&owner, root.clone()));
	let statement = StatementId::from_bytes(world.rng.bytes());
	let caller = world.caller(&owner);
	let key: WrappedKey = world.wrapped();
	assert!(
		world
			.store
			.receive_record_key(&caller, world.space, statement, key.clone())
			.expect("receives")
	);
	// The same key again is not new.
	assert!(
		!world
			.store
			.receive_record_key(&caller, world.space, statement, key)
			.expect("receives")
	);
	assert!(world.holdings(&owner).iter().any(|holding| matches!(
		holding,
		Holding::RecordKey { statement: of, .. } if *of == statement
	)));
	world.assert_counted();
}

#[test]
fn the_endpoint_key_and_the_database_are_made_readable_by_their_owner_alone() {
	let folder = folder("mailbox endpoint key");
	let secret = mailbox::endpoint_secret(&folder).expect("makes it");
	assert_eq!(mailbox::endpoint_secret(&folder).expect("reads it"), secret);
	drop(mailbox::MailboxStore::open(&folder, Settings::default()).expect("opens"));
	for name in [mailbox::ENDPOINT_KEY, mailbox::DATABASE] {
		assert!(nibkeep_testkit::is_private(&folder.join(name)), "{name}");
	}
	#[cfg(unix)]
	{
		use std::os::unix::fs::PermissionsExt as _;
		let mode = |name: &str| {
			std::fs::metadata(folder.join(name))
				.expect("the file")
				.permissions()
				.mode()
				& 0o777
		};
		assert_eq!(mode(mailbox::ENDPOINT_KEY), 0o600);
		assert_eq!(mode(mailbox::DATABASE), 0o600);
		assert_eq!(mode(mailbox::BLOBS), 0o700);
	}
	// One that others can read is no secret any more, so the relay does not start with it.
	nibkeep_testkit::let_others_read(&folder.join(mailbox::ENDPOINT_KEY));
	let refused = mailbox::endpoint_secret(&folder).expect_err("others read it");
	assert_eq!(refused.kind(), std::io::ErrorKind::PermissionDenied);
	assert!(refused.to_string().contains("others can read"), "{refused}");
}

#[test]
fn each_replica_has_ten_thousand_changes_waiting_at_most() {
	let mut world = World::new("mailbox waiting limit", Settings::default(), GIB);
	let owner = world.owner.clone();
	let replica = world.device();
	world.set_list(&[&replica]);
	let missing = ChangeId::from_hash(Hash::of(b"never comes"));
	for _ in 0..nibkeep_log::MAX_WAITING_PER_UPLOADER {
		let change = world.change(&replica, &[missing], Purges::default());
		assert!(world.send(&replica, change));
	}
	let one_more = world.change(&replica, &[missing], Purges::default());
	assert!(!world.send(&replica, one_more.clone()));
	// Another replica's changes still wait.
	assert!(world.send(&owner, one_more));
	world.assert_counted();
}

#[test]
fn a_mailbox_keeps_the_latest_page_of_each_author_and_number() {
	let mut world = World::new("mailbox pages", Settings::default(), GIB);
	let owner = world.owner.clone();
	let caller = world.caller(&owner);
	let page = |world: &mut World, issued: u64, byte: u8| {
		let body = PageBody::Blobs(byte, Vec::new());
		AccountPage::issue(
			world.space,
			&world.keys,
			&owner.key,
			(issued, &body),
			&mut world.rng,
		)
		.to_bytes()
	};
	let first = page(&mut world, start(), 1);
	let later = page(&mut world, start() + 1, 1);
	let other = page(&mut world, start(), 2);
	let pages = |world: &mut World| {
		let mut issued: Vec<u64> = world
			.holdings(&owner)
			.into_iter()
			.filter_map(|holding| match holding {
				Holding::Account { issued, .. } => Some(issued),
				_ => None,
			})
			.collect();
		issued.sort_unstable();
		issued
	};
	let receive = |world: &mut World, page: &[u8]| {
		world
			.store
			.receive_page(&caller, world.space, page.to_vec())
			.expect("receives")
	};
	assert!(receive(&mut world, &first));
	assert!(receive(&mut world, &other));
	assert!(receive(&mut world, &later));
	// The later page replaced the first, which comes back no more.
	assert!(!receive(&mut world, &first));
	assert_eq!(pages(&mut world), vec![start(), start() + 1]);
	// One that does not read is not taken.
	assert!(!receive(&mut world, b"not a page"));
	world.assert_counted();
}

#[test]
fn every_header_received_counts_against_the_upload_limit_rejected_or_not() {
	let settings = Settings {
		upload: 20_000,
		..Settings::default()
	};
	let mut world = World::new("mailbox rejected headers", settings, GIB);
	let listed = world.device();
	world.set_list(&[&listed]);
	// Changes without parents that govern nothing, each by a key of its own: the relay
	// rejects them for good, and keeps their IDs so as not to take them again.
	let mut header = 0;
	let mut over = false;
	for sent in 1..=200_u64 {
		let stranger = world.device();
		world.millis += 1_000;
		let draft = Draft::new([], Timestamp::new(world.millis, 0), Payload::default());
		let change = Change::create(
			world.space,
			&world.keys,
			&stranger.key,
			&draft,
			&mut world.rng,
		);
		header = cbor::to_vec(&change.change).len() as u64;
		assert!(!world.send(&listed, change));
		let uploaded = world.state(&listed).uploaded;
		assert!(uploaded <= 20_000);
		if uploaded + header > 20_000 {
			over = true;
			assert!(sent < 200);
			break;
		}
		assert_eq!(uploaded, sent * header, "each rejected header counts");
	}
	assert!(over, "the rejected headers took the day's limit");
	// Over it, the replica sends nothing more that day, not even a change that the relay
	// would take.
	let root = world.root.clone();
	assert!(!world.send(&listed, root.clone()));
	assert!(world.listed(root.id()).is_none());
	world.clock.advance(DAY);
	assert!(world.send(&listed, root));
	assert!(header > 0);
	world.assert_counted();
}

/// Bytes that come once `first` ran, as when another connection does something meanwhile.
struct Meanwhile<'a, F: FnMut()> {
	bytes: &'a [u8],
	first: Option<F>,
}

impl<'a, F: FnMut()> Meanwhile<'a, F> {
	const fn new(bytes: &'a [u8], first: F) -> Self {
		Self {
			bytes,
			first: Some(first),
		}
	}
}

impl<F: FnMut()> std::io::Read for Meanwhile<'_, F> {
	fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
		if let Some(mut first) = self.first.take() {
			first();
		}
		self.bytes.read(buffer)
	}
}

impl World {
	/// Sends a key of the blob `sealed` as `from`.
	fn blob_key(&mut self, from: &Device, sealed: Hash) {
		let caller = self.caller(from);
		let key: WrappedBlobKey = self.wrapped();
		self.store
			.receive_blob_key(&caller, self.space, sealed, key)
			.expect("receives");
	}

	/// Sends `bytes` of an offered blob from `offset` on, as `from`: whether it is whole.
	fn receive(&mut self, from: &Device, offer: &MailboxOffer, offset: u64, bytes: &[u8]) -> bool {
		let caller = self.caller(from);
		let mut bytes = bytes;
		let whole = self
			.store
			.receive_blob_from(&caller, self.space, offer, offset, &mut bytes)
			.expect("receives");
		self.move_blobs();
		whole
	}

	fn takes_offer(&mut self, from: &Device, offer: &MailboxOffer) -> Option<u64> {
		let caller = self.caller(from);
		self.store
			.takes_blobs(&caller, self.space, std::slice::from_ref(offer))
			.expect("answers")[0]
	}
}

#[test]
fn blob_bytes_count_as_they_come_against_the_count_of_the_day_on_every_connection() {
	let settings = Settings {
		upload: 10_000,
		..Settings::default()
	};
	let mut world = World::new("mailbox blob limit", settings, GIB);
	let owner = world.owner.clone();
	let (first, first_hash) = world.blob(6_000);
	let (second, second_hash) = world.blob(6_000);
	world.blob_key(&owner, first_hash);
	world.blob_key(&owner, second_hash);
	let offer = |sealed| MailboxOffer {
		sealed,
		size: 6_000,
		kept: true,
	};
	// Each connection is told that it may send its blob whole.
	assert_eq!(world.takes_offer(&owner, &offer(first_hash)), Some(0));
	assert_eq!(world.takes_offer(&owner, &offer(second_hash)), Some(0));
	// The second comes while the first does: together they would go over the limit.
	let caller = world.caller(&owner);
	let space = world.space;
	let mut other = world.store.clone();
	let second_whole = std::cell::Cell::new(None);
	let mut reading = Meanwhile::new(&first, || {
		let mut rest = &second[..];
		second_whole.set(Some(
			other
				.receive_blob_from(&caller, space, &offer(second_hash), 0, &mut rest)
				.expect("receives"),
		));
	});
	assert!(
		world
			.store
			.receive_blob_from(&caller, space, &offer(first_hash), 0, &mut reading)
			.expect("receives")
	);
	assert_eq!(
		second_whole.get(),
		Some(false),
		"the second stops at the limit"
	);
	assert!(world.state(&owner).uploaded <= 10_000);
	world.assert_counted();
}

#[test]
fn a_mailbox_takes_no_empty_blob_and_notes_none() {
	let mut world = World::new("mailbox empty blob", Settings::default(), GIB);
	let owner = world.owner.clone();
	let empty = MailboxOffer {
		sealed: Hash::of(b""),
		size: 0,
		kept: true,
	};
	world.blob_key(&owner, empty.sealed);
	assert_eq!(world.takes_offer(&owner, &empty), None);
	// Nor from a replica that sends it all the same.
	assert!(!world.receive(&owner, &empty, 0, &[]));
	let caller = world.caller(&owner);
	let wanted = world
		.store
		.wanted_blobs(&caller, world.space, &BTreeSet::new(), 10)
		.expect("lists");
	assert_eq!(wanted, [empty.sealed], "it holds nothing of it");
	// No part of it waits either, which would keep out one of another size.
	let other = MailboxOffer { size: 10, ..empty };
	assert_eq!(world.takes_offer(&owner, &other), Some(0));
	world.assert_counted();
}

#[test]
fn a_blob_that_comes_over_midnight_leaves_the_count_of_the_new_day_alone() {
	let settings = Settings {
		upload: 10_000,
		..Settings::default()
	};
	let mut world = World::new("mailbox blob midnight", settings, GIB);
	world.clock.set(millis_at("2027-01-15", 23, 59));
	let owner = world.owner.clone();
	let (first, first_hash) = world.blob(6_000);
	let (second, second_hash) = world.blob(3_000);
	world.blob_key(&owner, first_hash);
	world.blob_key(&owner, second_hash);
	let first_offer = MailboxOffer {
		sealed: first_hash,
		size: 6_000,
		kept: true,
	};
	let second_offer = MailboxOffer {
		sealed: second_hash,
		size: 3_000,
		kept: true,
	};
	// Midnight passes while the first comes, and the replica uploads the second meanwhile.
	let caller = world.caller(&owner);
	let space = world.space;
	let clock = world.clock.clone();
	let mut other = world.store.clone();
	let mut reading = Meanwhile::new(&first, || {
		clock.set(millis_at("2027-01-16", 0, 1));
		let mut rest = &second[..];
		assert!(
			other
				.receive_blob_from(&caller, space, &second_offer, 0, &mut rest)
				.expect("receives")
		);
	});
	assert!(
		world
			.store
			.receive_blob_from(&caller, space, &first_offer, 0, &mut reading)
			.expect("receives")
	);
	assert_eq!(
		world.state(&owner).uploaded,
		3_000,
		"the new day counts the second"
	);
	world.assert_counted();
}

#[test]
fn a_blob_takes_its_size_and_label_from_the_transfer_that_completes_it() {
	let mut world = World::new("mailbox blob label", Settings::default(), GIB);
	let owner = world.owner.clone();
	let infected = world.device();
	world.set_list(&[&infected]);
	let (bytes, sealed) = world.blob(5_000);
	world.blob_key(&owner, sealed);
	world.blob_key(&infected, sealed);
	let honest = MailboxOffer {
		sealed,
		size: 5_000,
		kept: true,
	};
	let lying = MailboxOffer {
		sealed,
		size: 1,
		kept: false,
	};
	// A transfer cut after 1,200 bytes leaves a part.
	assert_eq!(world.takes_offer(&owner, &honest), Some(0));
	assert!(!world.receive(&owner, &honest, 0, &bytes[..1_200]));
	// An offer of it as one byte, temporary, is not taken, and the part stays.
	assert_eq!(world.takes_offer(&infected, &lying), None);
	assert!(!world.receive(&infected, &lying, 0, &bytes[..1]));
	// Nor does a transfer that begins anywhere but at the part's end cut it.
	assert!(!world.receive(&owner, &honest, 0, &bytes[..10]));
	assert_eq!(world.takes_offer(&owner, &honest), Some(1_200));
	// While the honest transfer goes on, the lying offer comes again: it changes nothing.
	let caller = world.caller(&owner);
	let other_caller = world.caller(&infected);
	let space = world.space;
	let mut other = world.store.clone();
	let mut reading = Meanwhile::new(&bytes[1_200..], || {
		let mut one = &bytes[..1];
		assert!(
			!other
				.receive_blob_from(&other_caller, space, &lying, 0, &mut one)
				.expect("receives")
		);
	});
	assert!(
		world
			.store
			.receive_blob_from(&caller, space, &honest, 1_200, &mut reading)
			.expect("receives")
	);
	// Whole, of its size, and kept: thirty days on, it stays.
	let (size, _) = world
		.store
		.blob_from(&caller, space, &sealed, 0)
		.expect("reads")
		.expect("whole");
	assert_eq!(size, 5_000);
	world.clock.advance(31 * DAY);
	world.tick();
	assert_eq!(world.download(&owner, &sealed), Some(bytes));
	world.assert_counted();
}

#[test]
fn a_blob_that_a_connection_still_sends_is_not_taken_from_another() {
	let mut world = World::new("mailbox blob claimed", Settings::default(), GIB);
	let owner = world.owner.clone();
	let (sent, sent_hash) = world.blob(5_000);
	let (_, free_hash) = world.blob(3_000);
	world.blob_key(&owner, sent_hash);
	world.blob_key(&owner, free_hash);
	let offers = [(sent_hash, 5_000), (free_hash, 3_000)].map(|(sealed, size)| MailboxOffer {
		sealed,
		size,
		kept: true,
	});
	// A transfer cut after 1,200 bytes leaves a part.
	assert!(!world.receive(&owner, &offers[0], 0, &sent[..1_200]));
	// While one connection sends the rest, as one that was lost but did not time out yet, the
	// replica connects anew: the mailbox takes the other blob alone, as it would drop the bytes
	// of this one.
	let caller = world.caller(&owner);
	let space = world.space;
	let mut other = world.store.clone();
	let taken = std::cell::RefCell::new(Vec::new());
	let mut reading = Meanwhile::new(&sent[1_200..2_000], || {
		*taken.borrow_mut() = other.takes_blobs(&caller, space, &offers).expect("answers");
	});
	assert!(
		!world
			.store
			.receive_blob_from(&caller, space, &offers[0], 1_200, &mut reading)
			.expect("receives")
	);
	assert_eq!(*taken.borrow(), [None, Some(0)]);
	// Once that connection ended, the blob goes on from the end of what it brought.
	assert_eq!(world.takes_offer(&owner, &offers[0]), Some(2_000));
	assert!(world.receive(&owner, &offers[0], 2_000, &sent[2_000..]));
	assert_eq!(world.download(&owner, &sent_hash), Some(sent));
	world.assert_counted();
}

#[test]
fn a_second_transfer_of_a_blob_on_its_way_is_refused_and_the_first_goes_on() {
	let mut world = World::new("mailbox blob twice", Settings::default(), GIB);
	let owner = world.owner.clone();
	let laptop = world.device();
	world.set_list(&[&laptop]);
	let (bytes, sealed) = world.blob(3_000);
	world.blob_key(&owner, sealed);
	let offer = MailboxOffer {
		sealed,
		size: 3_000,
		kept: true,
	};
	// Two devices of one user upload the same photo at once.
	let (caller, other_caller, space) = (world.caller(&owner), world.caller(&laptop), world.space);
	let mut other = world.store.clone();
	let mut reading = Meanwhile::new(&bytes, || {
		let mut all = bytes.as_slice();
		assert!(
			!other
				.receive_blob_from(&other_caller, space, &offer, 0, &mut all)
				.expect("receives")
		);
	});
	assert!(
		world
			.store
			.receive_blob_from(&caller, space, &offer, 0, &mut reading)
			.expect("receives")
	);
	assert_eq!(world.download(&laptop, &sealed), Some(bytes));
	world.assert_counted();
}

#[test]
fn temporary_files_go_for_room_only_as_bytes_that_count_come() {
	let storage = 9_000;
	let mut world = World::new("mailbox room", Settings::default(), storage);
	let owner = world.owner.clone();
	let infected = world.device();
	world.set_list(&[&infected]);
	let root = world.root.clone();
	assert!(world.send(&owner, root));
	// A temporary file that leaves ten bytes of room.
	let key: WrappedBlobKey = world.wrapped();
	let key_size = cbor::to_vec(&key).len() as u64;
	let (photo, photo_hash) = world.blob(usize::try_from(storage - key_size - 10).expect("a size"));
	assert!(world.upload(&owner, &photo, photo_hash, false));
	// An offer of a blob that never comes is taken, as room can be made; but nothing goes
	// for it, nor when no byte of it comes.
	let (_, fake) = world.blob(16);
	world.blob_key(&infected, fake);
	let offer = MailboxOffer {
		sealed: fake,
		size: 8_000,
		kept: true,
	};
	assert_eq!(world.takes_offer(&infected, &offer), Some(0));
	assert_eq!(world.download(&owner, &photo_hash).as_ref(), Some(&photo));
	assert!(!world.receive(&infected, &offer, 0, &[]));
	assert_eq!(world.download(&owner, &photo_hash).as_ref(), Some(&photo));
	// Nor for the payload of a change that the relay rejects.
	let stranger = world.device();
	world.millis += 1_000;
	let draft = Draft::new([], Timestamp::new(world.millis, 0), Payload::default());
	let change = Change::create(
		world.space,
		&world.keys,
		&stranger.key,
		&draft,
		&mut world.rng,
	);
	assert!(!world.send(&infected, change));
	assert_eq!(world.download(&owner, &photo_hash), Some(photo));
	world.assert_counted();
}

#[test]
fn what_an_order_hides_is_not_counted_when_it_expires() {
	let mut world = World::new("mailbox hidden expiry", Settings::default(), GIB);
	let owner = world.owner.clone();
	let caller = world.caller(&owner);
	// A wait time longer than a change waits, so that the orders are not carried out.
	world
		.store
		.set_wait(&caller, 60)
		.expect("sets")
		.expect("takes");
	let root = world.root.clone();
	assert!(world.send(&owner, root.clone()));
	// A part of a blob, which a purge then names.
	let (bytes, sealed) = world.blob(3_000);
	world.blob_key(&owner, sealed);
	let offer = MailboxOffer {
		sealed,
		size: 3_000,
		kept: true,
	};
	assert!(!world.receive(&owner, &offer, 0, &bytes[..1_200]));
	let purges = Purges {
		blobs: [sealed].into(),
		..Purges::default()
	};
	let purge = world.change(&owner, &[root.id()], purges);
	assert!(world.send(&owner, purge.clone()));
	world
		.order(&Order::Purge {
			log: world.space,
			change: purge.id(),
		})
		.expect("an order");
	// A change that waits, which an order of bad items names.
	let missing = ChangeId::from_hash(Hash::of(b"never comes"));
	let waiting = world.change(&owner, &[missing], Purges::default());
	assert!(world.send(&owner, waiting.clone()));
	let (depth, complete) = world.listed(waiting.id()).expect("listed");
	let item = item_id(&Holding::Change {
		id: waiting.id(),
		millis: 0,
		depth,
		complete,
	});
	world
		.order(&Order::BadItems {
			log: world.space,
			items: vec![item],
		})
		.expect("an order");
	world.assert_counted();
	// The part goes after a week, the waiting change after thirty days.
	world.clock.advance(7 * DAY);
	assert_eq!(world.tick().files, 1);
	world.assert_counted();
	world.clock.set(start() + 30 * DAY);
	assert_eq!(world.tick().changes, 1);
	world.assert_counted();
}

impl World {
	fn set_owners(&mut self, owners: &[&Device]) {
		self.set_owners_as(&self.owner.clone(), owners);
	}

	/// Sets the owner devices as `by`, in this order.
	fn set_owners_as(&mut self, by: &Device, owners: &[&Device]) {
		self.try_owners(by, owners).expect("takes");
	}

	fn try_owners(&mut self, by: &Device, owners: &[&Device]) -> Result<(), Refusal> {
		let caller = self.caller(by);
		let owners: Vec<KeyId> = owners.iter().map(|device| device.id()).collect();
		self.store.set_owners(&caller, &owners).expect("sets")
	}

	fn access(&mut self, of: &Device) -> Option<Access> {
		let caller = self.caller(of);
		self.store.access(&caller).expect("reads")
	}
}

#[test]
fn an_infected_owner_device_keeps_the_others_from_changing_the_mailbox_only_while_it_is_older() {
	let mut world = World::new("mailbox infected owner", Settings::default(), GIB);
	let computer = world.owner.clone();
	let infected = world.device();
	let tablet = world.device();
	let phone = world.device();
	world.set_owners(&[&computer, &infected, &tablet]);
	world.set_list(&[&phone]);
	let root = world.root.clone();
	assert!(world.send(&computer, root.clone()));
	// It takes all the others off, and orders all that the mailbox holds destroyed.
	world.clock.advance(DAY);
	world.set_owners_as(&infected, &[&infected]);
	let caller = world.caller(&infected);
	world
		.store
		.set_log(&caller, world.space, root.id(), &[])
		.expect("sets")
		.expect("takes");
	let number = world
		.store
		.order(&caller, &Order::Close)
		.expect("orders")
		.expect("takes")
		.expect("an order");
	// They change nothing meanwhile, but read, and object: nothing is destroyed.
	let until = world.clock.now() + 30 * DAY;
	for (device, older) in [(&computer, true), (&tablet, false), (&phone, false)] {
		let access = world.access(device).expect("it may read");
		assert!(!access.owner);
		assert_eq!(access.may_return, older);
		assert_eq!((access.logs.len(), access.stands.len()), (1, 0));
		let change = world.change(device, &[root.id()], Purges::default());
		assert!(!world.send(device, change));
		assert_eq!(world.takes(device, 10, true), None);
		let caller = world.caller(device);
		world
			.store
			.object(&caller, number)
			.expect("objects")
			.expect("takes");
	}
	let state = world.state(&infected);
	assert_eq!(state.owners, [infected.id()]);
	assert_eq!(state.orders[0].due, None);
	let mut leaving = vec![
		LeavingOwner {
			key: computer.id(),
			until,
			by: infected.id(),
			older: true,
		},
		LeavingOwner {
			key: tablet.id(),
			until,
			by: infected.id(),
			older: false,
		},
	];
	leaving.sort();
	assert_eq!(state.leaving, leaving);
	assert_eq!(
		state.logs[0].leaving,
		[Leaving {
			key: phone.id(),
			until,
			by: infected.id(),
		}]
	);
	assert_eq!(
		world.try_owners(&tablet, &[&tablet]),
		Err(Refusal::NotAllowed)
	);
	// The computer, older than it, takes itself and the tablet back, and removes it: for good,
	// as it is younger.
	world.reopen();
	world.set_owners_as(&computer, &[&computer, &tablet]);
	assert_eq!(world.state(&computer).owners, [computer.id(), tablet.id()]);
	assert_eq!(
		world.try_owners(&infected, &[&infected]),
		Err(Refusal::NotAllowed)
	);
	let caller = world.caller(&computer);
	world
		.store
		.cancel(&caller, number)
		.expect("cancels")
		.expect("takes");
	world.clock.set(until + DAY);
	world.tick();
	assert_eq!(world.listed(root.id()), Some((1, true)));
	assert_eq!(world.access(&infected), None, "forgotten");
	assert_eq!(world.access(&phone), None, "its list names it no more");
}

#[test]
fn what_hangs_on_a_removed_key_goes_with_it() {
	let mut world = World::new("mailbox removed key", Settings::default(), GIB);
	let owner = world.owner.clone();
	let stolen = world.device();
	let guest = world.device();
	world.set_owners(&[&owner, &stolen]);
	let root = world.root.clone();
	assert!(world.send(&owner, root.clone()));
	// A change of the owner's, whose key the stolen device alone gave, and one of its own.
	let mut theirs = world.change(&owner, &[root.id()], Purges::default());
	let keys = std::mem::take(&mut theirs.keys);
	assert!(world.send(&owner, theirs.clone()));
	theirs.keys = keys;
	assert!(world.send(&stolen, theirs.clone()));
	let its = world.change(&stolen, &[root.id()], Purges::default());
	assert!(world.send(&stolen, its.clone()));
	assert_eq!(world.listed(theirs.id()), Some((2, true)));
	let caller = world.caller(&stolen);
	world
		.store
		.add_key(&caller, world.space, guest.id())
		.expect("adds")
		.expect("takes");
	let ask = |world: &mut World, device: &Device| {
		let caller = world.caller(device);
		world.store.guest_pass(&caller).expect("asks").expect("one")
	};
	let (presented, left) = (ask(&mut world, &stolen), ask(&mut world, &stolen));
	let of_guest = ask(&mut world, &guest);
	let endpoint: [u8; 32] = world.rng.bytes();
	assert!(
		world
			.store
			.present(&presented.pass, &endpoint)
			.expect("presents")
			.is_some()
	);
	for device in [&owner, &stolen, &guest] {
		let caller = world.caller(device);
		world.store.welcome(&caller).expect("welcomes");
		assert!(world.store.forwards(&device.endpoint).expect("reads"));
	}
	world.set_owners(&[&owner]);
	// The relay forwards for it no more, nor for the key that it added; nor does that key, or
	// a pass that nobody presented, work.
	assert!(!world.store.forwards(&stolen.endpoint).expect("reads"));
	assert!(!world.store.forwards(&guest.endpoint).expect("reads"));
	assert_eq!(world.access(&guest), None);
	for pass in [left, of_guest] {
		assert_eq!(
			world
				.store
				.present(&pass.pass, &endpoint)
				.expect("presents"),
			None
		);
	}
	// Its wrapped key makes no other author's change complete, and its own change stays so.
	assert_eq!(world.listed(theirs.id()), Some((2, false)));
	assert_eq!(world.listed(its.id()), Some((2, true)));
	// On the log's list, it uses that log as a replica there, also with the key that it adds.
	world.set_owners(&[&owner, &stolen]);
	world.set_list(&[&stolen]);
	world
		.store
		.add_key(&caller, world.space, guest.id())
		.expect("adds")
		.expect("takes");
	world.set_owners(&[&owner]);
	let access = world.access(&stolen).expect("listed");
	assert_eq!((access.owner, access.stands.len()), (false, 1));
	assert!(world.access(&guest).is_some());
	world.set_list(&[]);
	assert_eq!(world.access(&guest), None);
	world.assert_counted();
}

#[test]
fn a_key_that_no_longer_stands_gets_no_pass_and_stops_no_order_of_a_log_it_cannot_read() {
	let mut world = World::new("mailbox standing", Settings::default(), GIB);
	let owner = world.owner.clone();
	let (listed, outsider) = (world.device(), world.device());
	world.set_list(&[&listed]);
	assert!(world.send(&owner, world.root.clone()));
	let log = world.space;
	let number = world.order(&Order::RemoveLog { log }).expect("an order");
	let caller = world.caller(&listed);
	// Its key goes after the protocol looked, and before the store writes.
	let access = world.access(&listed).expect("listed");
	assert_eq!(access.stands, [log]);
	world.set_list(&[]);
	assert_eq!(
		world.store.guest_pass(&caller).expect("asks"),
		Err(Refusal::NotAllowed)
	);
	// A key removed still objects, as it may read the log; one that never could does not.
	let stranger = world.caller(&outsider);
	assert_eq!(
		world.store.object(&stranger, number).expect("objects"),
		Err(Refusal::NotAllowed)
	);
	assert_eq!(world.state(&owner).orders[0].objections, []);
	assert_eq!(
		world.store.object(&caller, number).expect("objects"),
		Ok(())
	);
	assert_eq!(world.state(&owner).orders[0].objections, [listed.id()]);
	// An order that is gone meanwhile stays gone.
	let by_owner = world.caller(&owner);
	world
		.store
		.cancel(&by_owner, number)
		.expect("cancels")
		.expect("takes");
	assert_eq!(
		world.store.object(&caller, number).expect("objects"),
		Ok(())
	);
	assert_eq!(world.state(&owner).orders, []);
}

#[test]
fn a_guest_pass_goes_with_the_key_or_the_log_that_let_it_be_asked() {
	let settings = Settings {
		wait: 1,
		..Settings::default()
	};
	let mut world = World::new("mailbox passes of keys gone", settings, GIB);
	let (listed, first, second) = (world.device(), world.device(), world.device());
	world.set_list(&[&listed]);
	let adds = |world: &mut World, key: &Device| {
		let caller = world.caller(&listed);
		let space = world.space;
		world
			.store
			.add_key(&caller, space, key.id())
			.expect("adds")
			.expect("takes");
	};
	let ask = |world: &mut World, device: &Device| {
		let caller = world.caller(device);
		world.store.guest_pass(&caller).expect("asks").expect("one")
	};
	let works = |world: &mut World, pass: &GuestPass| {
		let endpoint: [u8; 32] = world.rng.bytes();
		world
			.store
			.present(&pass.pass, &endpoint)
			.expect("presents")
			.is_some()
	};
	// The same key added again keeps its pass; another in its place takes it away.
	adds(&mut world, &first);
	let pass = ask(&mut world, &first);
	adds(&mut world, &first);
	assert!(works(&mut world, &pass));
	let pass = ask(&mut world, &first);
	adds(&mut world, &second);
	assert!(!works(&mut world, &pass));

	// So does the end of the only log that the key stands in.
	let space = world.space;
	assert!(world.order(&Order::RemoveLog { log: space }).is_some());
	world.clock.set(start() + DAY - 1_000);
	let pass = ask(&mut world, &second);
	world.clock.set(start() + DAY + 1_000);
	world.tick();
	assert!(!works(&mut world, &pass));
}

#[test]
fn a_blob_of_a_key_removed_meanwhile_stops_at_its_part() {
	let mut world = World::new("mailbox removed blob", Settings::default(), GIB);
	let owner = world.owner.clone();
	let stolen = world.device();
	world.set_owners(&[&owner, &stolen]);
	// Three mebibytes, of which the first comes before the owner removes the key.
	let (bytes, sealed) = world.blob(3 << 20);
	world.blob_key(&stolen, sealed);
	let offer = MailboxOffer {
		sealed,
		size: bytes.len() as u64,
		kept: true,
	};
	assert_eq!(world.takes_offer(&stolen, &offer), Some(0));
	let (caller, remover) = (world.caller(&stolen), world.caller(&owner));
	let mut other = world.store.clone();
	let mut removing = Removing {
		bytes: &bytes,
		read: 0,
		at: 3 << 19,
		remove: Some(Box::new(move || {
			other
				.set_owners(&remover, &[remover.key.id()])
				.expect("sets")
				.expect("takes");
		})),
	};
	let whole = world
		.store
		.receive_blob_from(&caller, world.space, &offer, 0, &mut removing)
		.expect("receives");
	assert!(!whole);
	assert_eq!(world.takes_offer(&owner, &offer), Some(1 << 20));
	world.assert_counted();
}

/// A blob's bytes, at whose byte `at` something happens.
struct Removing<'a> {
	bytes: &'a [u8],
	read: usize,
	at: usize,
	remove: Option<Box<dyn FnOnce()>>,
}

impl std::io::Read for Removing<'_> {
	fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
		if self.read >= self.at
			&& let Some(remove) = self.remove.take()
		{
			remove();
		}
		let read = (&self.bytes[self.read..]).read(buffer)?;
		self.read += read;
		Ok(read)
	}
}

#[test]
fn a_key_named_again_stands_at_its_age() {
	let mut world = World::new("mailbox named again", Settings::default(), GIB);
	let owner = world.owner.clone();
	let laptop = world.device();
	let phone = world.device();
	world.set_owners(&[&owner, &laptop, &phone]);
	world.set_list(&[&phone]);
	world.clock.advance(DAY);
	world.set_owners(&[&owner, &phone]);
	world.set_list(&[]);
	world.clock.advance(10 * DAY);
	world.set_owners(&[&owner, &phone, &laptop]);
	world.set_list(&[&phone]);
	let state = world.state(&laptop);
	assert_eq!(state.owners, [owner.id(), laptop.id(), phone.id()]);
	assert_eq!(
		(state.leaving, state.logs[0].leaving.clone()),
		(vec![], vec![])
	);
	world.clock.advance(40 * DAY);
	world.tick();
	assert!(world.access(&laptop).is_some_and(|access| access.owner));
	assert_eq!(world.state(&owner).logs[0].list, [phone.id()]);
}

#[test]
fn a_mailbox_keeps_sixty_four_removed_owner_devices_at_most_the_oldest() {
	let mut world = World::new("mailbox leaving limit", Settings::default(), GIB);
	let owner = world.owner.clone();
	let laptop = world.device();
	world.set_owners(&[&owner, &laptop]);
	world.clock.advance(DAY);
	// The laptop is taken off, and then keys made for the purpose, set by set.
	world.set_owners(&[&owner]);
	for _ in 0..3 {
		world.clock.advance(1_000);
		let made: Vec<Device> = (0..MOST_OWNERS - 1).map(|_| world.device()).collect();
		let mut set: Vec<&Device> = vec![&owner];
		set.extend(&made);
		world.set_owners(&set);
		world.set_owners(&[&owner]);
	}
	let leaving = world.state(&owner).leaving;
	assert_eq!(leaving.len(), MOST_OWNERS);
	assert!(
		leaving.iter().any(|leaving| leaving.key == laptop.id()),
		"the oldest stays"
	);
	assert!(world.access(&laptop).is_some());
}

#[test]
fn a_shorter_wait_time_holds_once_the_current_one_has_passed() {
	let mut world = World::new("mailbox shorter wait", Settings::default(), GIB);
	let owner = world.owner.clone();
	let caller = world.caller(&owner);
	let set_wait = |world: &mut World, days| {
		world
			.store
			.set_wait(&caller, days)
			.expect("sets")
			.expect("takes");
	};
	// A longer one holds at once.
	set_wait(&mut world, 60);
	assert_eq!(world.state(&owner).wait, 60);
	// A shorter one, only once the 60 days have passed.
	set_wait(&mut world, 30);
	assert_eq!(world.state(&owner).wait, 60);
	world.clock.advance(60 * DAY - 1);
	world.tick();
	assert_eq!(world.state(&owner).wait, 60);
	let (_, purge) = purged(&mut world);
	let order = Order::Purge {
		log: world.space,
		change: purge.id(),
	};
	world.order(&order).expect("an order");
	assert_eq!(
		world.state(&owner).orders[0].due,
		Some(start() + 120 * DAY - 1)
	);
	world.clock.advance(1);
	world.tick();
	assert_eq!(world.state(&owner).wait, 30);
	// A longer one meanwhile puts the shorter one off.
	set_wait(&mut world, 40);
	set_wait(&mut world, 30);
	set_wait(&mut world, 50);
	world.clock.advance(40 * DAY);
	world.tick();
	assert_eq!(world.state(&owner).wait, 50);
}

#[test]
fn a_lift_opens_only_a_stopped_order() {
	let mut world = World::new("mailbox lift open", Settings::default(), GIB);
	let owner = world.owner.clone();
	let (_, purge) = purged(&mut world);
	let number = world
		.order(&Order::Purge {
			log: world.space,
			change: purge.id(),
		})
		.expect("an order");
	// Lifted while open, the order keeps its time.
	world.clock.advance(20 * DAY);
	let caller = world.caller(&owner);
	world
		.store
		.lift(&caller, number)
		.expect("lifts")
		.expect("takes");
	assert_eq!(world.state(&owner).orders[0].due, Some(start() + 30 * DAY));
}

#[test]
fn passes_count_until_they_expire_presented_or_not_and_a_closing_mailbox_gives_none() {
	let mut world = World::new("mailbox passes presented", Settings::default(), GIB);
	let owner = world.owner.clone();
	let caller = world.caller(&owner);
	for _ in 0..MOST_PASSES {
		let pass = world
			.store
			.guest_pass(&caller)
			.expect("asks")
			.expect("a pass");
		let guest: [u8; 32] = world.rng.bytes();
		assert!(
			world
				.store
				.present(&pass.pass, &guest)
				.expect("presents")
				.is_some()
		);
	}
	assert_eq!(
		world.store.guest_pass(&caller).expect("asks"),
		Err(Refusal::Busy)
	);
	world.clock.advance(PASS_LIFETIME + 1);
	assert!(world.store.guest_pass(&caller).expect("asks").is_ok());
	world.order(&Order::Close).expect("an order");
	assert_eq!(
		world.store.guest_pass(&caller).expect("asks"),
		Err(Refusal::NotAllowed)
	);
}

#[test]
fn a_token_opens_its_mailbox_again_only_for_an_owner_device() {
	let mut world = World::new("mailbox token again", Settings::default(), GIB);
	let owner = world.owner.clone();
	let laptop = world.device();
	let token = world.token(GIB);
	let caller = world.caller(&owner);
	assert!(world.store.open(&token, &caller).expect("opens"));
	world.set_owners(&[&laptop]);
	// Removed, it is none any more, though it may still read.
	assert!(world.access(&owner).is_some());
	assert!(!world.store.open(&token, &caller).expect("refuses"));
}

#[test]
fn one_key_holds_four_connections_at_most_whatever_its_endpoints() {
	let mut world = World::new("mailbox connections", Settings::default(), GIB);
	let owner = world.owner.clone();
	let mut held = Vec::new();
	for _ in 0..MOST_OF_ONE_KEY {
		let mut store = world.store.clone();
		let caller = Caller {
			endpoint: world.rng.bytes(),
			..world.caller(&owner)
		};
		assert!(store.connect(&caller).expect("connects"));
		held.push(store);
	}
	let mut fifth = world.store.clone();
	let caller = world.caller(&owner);
	assert!(!fifth.connect(&caller).expect("connects"));
	// Another key has places of its own; and one that ends gives its place back.
	let other = world.device();
	assert!(
		world
			.store
			.clone()
			.connect(&world.caller(&other))
			.expect("connects")
	);
	held.pop();
	assert!(fifth.connect(&caller).expect("connects"));
}

#[test]
fn one_mailbox_holds_sixteen_connections_at_most_whatever_its_keys() {
	let mut world = World::new("mailbox entered", Settings::default(), GIB);
	let mut held = Vec::new();
	for _ in 0..MOST_OF_ONE_MAILBOX {
		let device = world.device();
		let mut store = world.store.clone();
		assert!(store.enter(&world.caller(&device)).expect("enters"));
		held.push(store);
	}
	let owner = world.owner.clone();
	let caller = world.caller(&owner);
	let mut one_more = world.store.clone();
	assert!(!one_more.enter(&caller).expect("enters"));
	// Another mailbox has places of its own; and one that ends gives its place back.
	let elsewhere = Caller {
		mailbox: MailboxId::from_random_bytes(world.rng.bytes()),
		..caller
	};
	assert!(world.store.clone().enter(&elsewhere).expect("enters"));
	held.pop();
	assert!(one_more.enter(&caller).expect("enters"));
}

#[test]
fn headers_and_keys_take_a_mailbox_only_a_little_over_its_storage_limit() {
	const LIMIT: u64 = 1 << 20;
	// Beside the limit there is room for the log's first change, which was not sent.
	const MOST: u64 = 2 * LIMIT + 16 * 1024;
	let mut world = World::new("mailbox over its limit", Settings::default(), LIMIT);
	let owner = world.owner.clone();
	let caller = world.caller(&owner);
	// Headers of some 370 KB, by the parents that they name.
	let mut headers = 0_u64;
	let mut refused = None;
	for _ in 0..10 {
		let parents: Vec<ChangeId> = (0..10_000)
			.map(|_| ChangeId::from_hash(Hash::of(&world.rng.bytes::<32>())))
			.collect();
		let mut change = world.change(&owner, &parents, Purges::default());
		change.payload = None;
		let bytes = cbor::to_vec(&change.change).len() as u64;
		if world.send(&owner, change.clone()) {
			assert!(refused.is_none());
			headers += bytes;
		} else {
			refused = Some(change);
		}
	}
	let refused = refused.expect("the mailbox is full");
	assert!((LIMIT..=MOST).contains(&headers), "{headers}");
	world.assert_counted();
	// The keys take the rest of it, and then none is taken either.
	let mut keys = 0_u64;
	loop {
		let statement = StatementId::from_bytes(world.rng.bytes());
		let key: WrappedKey = world.wrapped();
		let bytes = cbor::to_vec(&key).len() as u64;
		if !world
			.store
			.receive_record_key(&caller, world.space, statement, key)
			.expect("receives")
		{
			break;
		}
		keys += bytes;
		assert!(headers + keys <= MOST, "{headers} and {keys}");
	}
	world.assert_counted();
	// A larger plan takes what the full mailbox did not.
	let token = world.plan_token(2, Plan::lasting(GIB));
	assert!(world.store.open(&token, &caller).expect("renews"));
	assert!(world.send(&owner, refused));
}

#[test]
fn the_waiting_changes_of_an_added_key_count_against_the_replica_that_added_it() {
	let mut world = World::new("mailbox added waiting", Settings::default(), GIB);
	let listed = world.device();
	world.set_list(&[&listed]);
	let missing = ChangeId::from_hash(Hash::of(b"never comes"));
	let half = nibkeep_log::MAX_WAITING_PER_UPLOADER / 2;
	// The listed replica, then a key that it added, then another in that one's place.
	let mut taken = 0;
	for round in 0..3 {
		let sender = if round == 0 {
			listed.clone()
		} else {
			let added = world.device();
			let caller = world.caller(&listed);
			world
				.store
				.add_key(&caller, world.space, added.id())
				.expect("adds")
				.expect("takes");
			added
		};
		for _ in 0..half {
			let change = world.change(&sender, &[missing], Purges::default());
			if world.send(&sender, change) {
				taken += 1;
			}
		}
	}
	assert_eq!(taken, nibkeep_log::MAX_WAITING_PER_UPLOADER);
}

#[test]
fn the_state_shows_what_the_limit_counts() {
	let settings = Settings {
		upload: 100_000,
		..Settings::default()
	};
	let mut world = World::new("mailbox uploaded payer", settings, GIB);
	let owner = world.owner.clone();
	let replica = world.device();
	let adder = world.device();
	let caller = world.caller(&owner);
	// Added to this log by a listed replica, and listed in another log.
	world.set_list(&[&adder]);
	world
		.store
		.add_key(&world.caller(&adder), world.space, replica.id())
		.expect("adds")
		.expect("takes");
	let other_log = world.rng.space_id();
	world
		.store
		.set_log(&caller, other_log, world.root.id(), &[replica.id()])
		.expect("sets")
		.expect("takes");
	// A replica on a list counts against its own limit, in every log.
	let (bytes, sealed) = world.blob(5_000);
	assert!(world.upload(&replica, &bytes, sealed, true));
	assert!(world.state(&replica).uploaded >= 5_000);
	assert_eq!(world.state(&adder).uploaded, 0);
}

#[test]
fn a_purge_of_a_change_that_it_does_not_build_on_is_taken_and_may_be_ordered() {
	let mut world = World::new("mailbox purge beside", Settings::default(), GIB);
	let owner = world.owner.clone();
	let root = world.root.clone();
	assert!(world.send(&owner, root.clone()));
	let left = world.change(&owner, &[root.id()], Purges::default());
	let right = world.change(&owner, &[root.id()], Purges::default());
	assert!(world.send(&owner, left.clone()));
	assert!(world.send(&owner, right.clone()));
	// Replicas reject it, as what it purges is no ancestor of it; the relay does not check.
	let beside = world.change(
		&owner,
		&[left.id()],
		Purges {
			changes: BTreeSet::from([right.id()]),
			..Purges::default()
		},
	);
	assert!(world.send(&owner, beside.clone()));
	assert_eq!(world.listed(beside.id()), Some((3, true)));
	// An owner device may order it, which hides what it names until the owner devices cancel
	// the order.
	world
		.order(&Order::Purge {
			log: world.space,
			change: beside.id(),
		})
		.expect("an order");
	assert_eq!(world.listed(right.id()), Some((2, false)));
	world.assert_counted();
}

impl World {
	/// A token of the relay's for the mailbox, of `serial` and `plan`.
	fn plan_token(&self, serial: u64, plan: Plan) -> Token {
		Token::sign_plan(
			&self.relay,
			&self.relay_key(),
			self.mailbox,
			serial,
			plan,
			self.clock.now() + DAY,
		)
	}

	fn relay_key(&self) -> [u8; 32] {
		*self.relay.verifying_key().as_bytes()
	}
}

#[test]
fn a_later_token_of_the_plans_issuer_renews_it_for_any_owner_device_or_the_operator() {
	let mut world = World::new("mailbox renew", Settings::default(), GIB);
	let owner = world.owner.clone();
	let laptop = world.device();
	world.set_owners(&[&owner, &laptop]);
	let laptop_caller = world.caller(&laptop);
	// Another owner device presents a later token: the plan takes its terms.
	let later = Plan {
		storage: Some(2 * GIB),
		forwards: false,
		ends: Some(start() + 365 * DAY),
	};
	let token = world.plan_token(2, later);
	assert!(world.store.open(&token, &laptop_caller).expect("renews"));
	assert_eq!(world.store.plan(world.mailbox).expect("reads"), Some(later));
	let state = world.state(&laptop);
	assert_eq!(
		(state.storage, state.forwards, state.ends, state.destroys),
		(Some(2 * GIB), false, Some(start() + 365 * DAY), None)
	);
	// An earlier one works as a hello, and changes nothing.
	let first = world.token(GIB);
	assert!(
		world
			.store
			.open(&first, &laptop_caller)
			.expect("says hello")
	);
	assert_eq!(world.store.plan(world.mailbox).expect("reads"), Some(later));
	// A replica that is no owner device gets nothing, whatever the token.
	let outsider = world.device();
	let outsider_caller = world.caller(&outsider);
	let third = world.plan_token(3, Plan::lasting(GIB));
	assert!(!world.store.open(&third, &outsider_caller).expect("refuses"));
	assert_eq!(world.store.plan(world.mailbox).expect("reads"), Some(later));
}

#[test]
fn a_listed_issuers_tokens_work_but_renew_no_plan_of_another_issuer() {
	let mut world = World::new("mailbox issuers", Settings::default(), GIB);
	let owner = world.owner.clone();
	let laptop_caller = world.caller(&owner);
	let third = world.plan_token(3, Plan::lasting(GIB));
	let set = Plan {
		storage: Some(5 * GIB),
		forwards: true,
		ends: Some(start() + 30 * DAY),
	};
	// Another issuer signs no token of the plan's, listed or not.
	let other = Ed25519SigningKey::from_bytes(&world.rng.bytes());
	let issuer = *other.verifying_key().as_bytes();
	let relay = world.relay_key();
	let signed = |key: &Ed25519SigningKey, relay: &[u8; 32]| {
		Token::sign_plan(
			key,
			relay,
			world.mailbox,
			9,
			Plan::lasting(9 * GIB),
			start() + DAY,
		)
	};
	let foreign = signed(&other, &relay);
	// Nor does the plan's own issuer, in a token for another relay.
	let elsewhere = signed(&world.relay, &issuer);
	assert_eq!(
		world.store.renew(&elsewhere, &relay).expect("renews"),
		Renewal::OtherRelay
	);
	assert_eq!(
		world.store.renew(&foreign, &relay).expect("renews"),
		Renewal::NotWorking
	);
	assert!(world.store.trust(&issuer).expect("lists"));
	assert!(!world.store.trust(&issuer).expect("lists"));
	assert!(world.store.trusts(&issuer).expect("reads"));
	assert_eq!(
		world.store.renew(&foreign, &relay).expect("renews"),
		Renewal::OtherIssuer
	);
	assert!(!world.store.open(&foreign, &laptop_caller).expect("refuses"));
	// The operator gives the relay a later token of its own.
	assert_eq!(
		world.store.renew(&third, &relay).expect("renews"),
		Renewal::Renewed
	);
	assert_eq!(
		world.store.renew(&third, &relay).expect("renews"),
		Renewal::Current
	);
	assert_eq!(
		world.store.plan(world.mailbox).expect("reads"),
		Some(Plan::lasting(GIB))
	);
	// Or sets the plan directly: a later token still renews it.
	assert!(world.store.set_plan(world.mailbox, &set).expect("sets"));
	assert_eq!(world.store.plan(world.mailbox).expect("reads"), Some(set));
	let fourth = world.plan_token(4, Plan::lasting(3 * GIB));
	assert_eq!(
		world.store.renew(&fourth, &relay).expect("renews"),
		Renewal::Renewed
	);
	// A token of a mailbox that none opened renews nothing.
	let unknown = Token::sign_plan(
		&world.relay,
		&relay,
		MailboxId::from_bytes([3; 16]),
		2,
		Plan::lasting(GIB),
		start() + DAY,
	);
	assert_eq!(
		world.store.renew(&unknown, &relay).expect("renews"),
		Renewal::NoMailbox
	);
	assert!(
		!world
			.store
			.set_plan(MailboxId::from_bytes([3; 16]), &set)
			.expect("sets")
	);
	// The list holds as the relay restarts.
	world.reopen();
	assert!(world.store.trusts(&issuer).expect("reads"));
	assert_eq!(
		world.store.issuers().expect("lists"),
		BTreeSet::from([issuer])
	);
	assert!(world.store.distrust(&issuer).expect("unlists"));
	assert!(!world.store.distrust(&issuer).expect("unlists"));
	assert!(!world.store.trusts(&issuer).expect("reads"));
	assert_eq!(
		world.store.plan(world.mailbox).expect("reads"),
		Some(Plan::lasting(3 * GIB))
	);
}

#[test]
fn a_mailbox_whose_plan_ended_takes_nothing_gives_what_it_holds_and_goes_after_the_wait() {
	let mut world = World::new("mailbox ended", Settings::default(), GIB);
	let owner = world.owner.clone();
	let replica = world.device();
	world.set_list(&[&replica]);
	let ends = start() + DAY;
	let plan = Plan {
		storage: Some(GIB),
		forwards: true,
		ends: Some(ends),
	};
	let relay = world.relay_key();
	assert_eq!(
		world
			.store
			.renew(&world.plan_token(2, plan), &relay)
			.expect("renews"),
		Renewal::Renewed
	);
	let root = world.root.clone();
	assert!(world.send(&owner, root.clone()));
	let (bytes, sealed) = world.blob(1000);
	assert!(world.upload(&owner, &bytes, sealed, true));
	for device in [&owner, &replica] {
		let caller = world.caller(device);
		world.store.welcome(&caller).expect("welcomes");
	}
	assert!(world.store.forwards(&replica.endpoint).expect("reads"));

	// Once the plan ended, it takes nothing.
	world.clock.set(ends);
	let child = world.change(&owner, &[root.id()], Purges::default());
	assert!(!world.send(&owner, child.clone()));
	assert!(!world.send(&replica, child.clone()));
	let (more, more_sealed) = world.blob(100);
	assert!(!world.upload(&owner, &more, more_sealed, true));
	assert_eq!(world.takes(&owner, 100, false), None);
	let caller = world.caller(&owner);
	let key: WrappedKey = world.wrapped();
	assert!(
		!world
			.store
			.receive_record_key(&caller, world.space, world.rng.statement_id(), key)
			.expect("receives")
	);
	let (_, wanted_sealed) = world.blob(10);
	let wanted_key: WrappedBlobKey = world.wrapped();
	assert!(
		!world
			.store
			.receive_blob_key(&caller, world.space, wanted_sealed, wanted_key)
			.expect("receives")
	);
	assert_eq!(
		world
			.store
			.wanted_blobs(&caller, world.space, &BTreeSet::new(), 10)
			.expect("asks"),
		[]
	);
	// It gives what it holds, and its state says when it goes.
	assert_eq!(world.listed(root.id()), Some((1, true)));
	assert_eq!(world.download(&replica, &sealed), Some(bytes));
	let state = world.state(&replica);
	assert_eq!(state.ends, Some(ends));
	assert_eq!(state.destroys, Some(ends + 30 * DAY));
	assert!(state.ended());
	// It forwards for none of its replicas, and gives no guest pass.
	assert!(!world.store.forwards(&replica.endpoint).expect("reads"));
	assert!(!world.store.forwards(&owner.endpoint).expect("reads"));
	assert_eq!(
		world.store.guest_pass(&caller).expect("asks"),
		Err(Refusal::NotAllowed)
	);
	// Owner devices still order, as they may destroy what it holds.
	world
		.order(&Order::Release {
			log: world.space,
			blobs: vec![sealed],
		})
		.expect("an order");
	let listed = world.store.mailboxes().expect("lists");
	assert_eq!(listed[0].destroys, Some(ends + 30 * DAY));

	// The mailbox's own wait time does not put the end off.
	let set = world.store.set_wait(&caller, 60).expect("sets");
	assert_eq!(set, Ok(()));
	world.clock.set(ends + 30 * DAY - 1);
	assert_eq!(world.tick().ended, 0);
	world.clock.set(ends + 30 * DAY);
	assert_eq!(world.tick().ended, 1);
	assert_eq!(world.store.access(&caller).expect("reads"), None);
	assert_eq!(world.store.mailboxes().expect("lists"), []);
	// No token opens it again.
	let token = world.plan_token(3, Plan::lasting(GIB));
	assert!(!world.store.open(&token, &caller).expect("refuses"));
	assert_eq!(
		world.store.renew(&token, &relay).expect("renews"),
		Renewal::NoMailbox
	);
	assert_eq!(
		std::fs::read_dir(world.folder().join(mailbox::BLOBS))
			.expect("lists")
			.count(),
		0
	);
}

#[test]
fn a_renewal_before_the_mailbox_goes_brings_it_back() {
	let mut world = World::new("mailbox ended renewed", Settings::default(), GIB);
	let owner = world.owner.clone();
	let ends = start() + DAY;
	let plan = Plan {
		storage: Some(GIB),
		forwards: true,
		ends: Some(ends),
	};
	let caller = world.caller(&owner);
	assert!(
		world
			.store
			.open(&world.plan_token(2, plan), &caller)
			.expect("renews")
	);
	world.clock.set(ends + 10 * DAY);
	let root = world.root.clone();
	assert!(!world.send(&owner, root.clone()));
	// A token that ended works no more: the relay takes none.
	let token = world.plan_token(3, plan);
	assert!(!token.works_at(world.clock.now()));
	let renewed = Plan {
		storage: Some(GIB),
		forwards: true,
		ends: Some(ends + 365 * DAY),
	};
	assert!(
		world
			.store
			.open(&world.plan_token(4, renewed), &caller)
			.expect("renews")
	);
	assert!(world.send(&owner, root));
	assert_eq!(world.state(&owner).destroys, None);
	world.clock.set(ends + 60 * DAY);
	assert_eq!(world.tick().ended, 0);
	assert!(world.access(&owner).is_some());
}

#[test]
fn a_plan_that_the_operator_ended_takes_no_token_of_a_device() {
	let mut world = World::new("mailbox ended by hand", Settings::default(), GIB);
	let owner = world.owner.clone();
	let caller = world.caller(&owner);
	let relay = world.relay_key();
	let plan = |world: &World| world.store.plan(world.mailbox).expect("reads");
	let running = Plan {
		storage: Some(GIB),
		forwards: true,
		ends: Some(start() + 300 * DAY),
	};
	// Tokens signed before the operator ends the plan, of higher serials than the plan's.
	let [second, third, fourth] = [2, 3, 4].map(|serial| world.plan_token(serial, running));
	let ended = Plan {
		ends: Some(world.clock.now()),
		..running
	};
	assert!(world.store.set_plan(world.mailbox, &ended).expect("sets"));
	// They work as a hello, and renew nothing, also once the relay restarted.
	assert!(world.store.open(&second, &caller).expect("says hello"));
	assert_eq!(plan(&world), Some(ended));
	world.reopen();
	assert!(world.store.open(&third, &caller).expect("says hello"));
	assert_eq!(plan(&world), Some(ended));
	assert!(world.state(&owner).ended());
	// Nor do they where the operator changes another of the plan's terms.
	let larger = Plan {
		storage: Some(2 * GIB),
		..ended
	};
	let set = (world.store).set_terms(world.mailbox, larger.storage, larger.forwards);
	assert!(set.expect("sets"));
	assert!(world.store.open(&third, &caller).expect("says hello"));
	assert_eq!(plan(&world), Some(larger));
	// A token that the operator gives the relay does, and those of devices after it.
	assert_eq!(
		world.store.renew(&second, &relay).expect("renews"),
		Renewal::Renewed
	);
	assert_eq!(plan(&world), Some(running));
	let shorter = Plan {
		ends: Some(start() + 200 * DAY),
		..running
	};
	let fifth = world.plan_token(5, shorter);
	assert!(world.store.open(&fifth, &caller).expect("renews"));
	assert_eq!(plan(&world), Some(shorter));
	assert_eq!(
		world.store.renew(&fourth, &relay).expect("renews"),
		Renewal::Current
	);
	// A day that the operator sets stands as well. Those of devices work again once the
	// operator sets a plan without an end.
	assert!(world.store.set_plan(world.mailbox, &running).expect("sets"));
	let between = world.plan_token(5, Plan::lasting(GIB));
	assert!(world.store.open(&between, &caller).expect("says hello"));
	assert_eq!(plan(&world), Some(running));
	let lasting = Plan::lasting(GIB);
	assert!(world.store.set_plan(world.mailbox, &lasting).expect("sets"));
	let sixth = world.plan_token(6, shorter);
	assert!(world.store.open(&sixth, &caller).expect("renews"));
	assert_eq!(plan(&world), Some(shorter));
	// An end that a token set is not the operator's, though they change the plan's other terms.
	world.clock.set(start() + 200 * DAY);
	let set = (world.store).set_terms(world.mailbox, Some(GIB / 2), true);
	assert!(set.expect("sets"));
	assert!(world.state(&owner).ended());
	let seventh = world.plan_token(7, running);
	assert!(world.store.open(&seventh, &caller).expect("renews"));
	assert_eq!(plan(&world), Some(running));
}

#[test]
fn a_plan_without_forwarding_gives_no_guest_pass_and_forwards_for_none() {
	let mut world = World::new("mailbox no forwarding", Settings::default(), GIB);
	let owner = world.owner.clone();
	let caller = world.caller(&owner);
	world.store.welcome(&caller).expect("welcomes");
	assert!(world.store.forwards(&owner.endpoint).expect("reads"));
	let plan = Plan {
		storage: Some(GIB),
		forwards: false,
		ends: None,
	};
	assert!(world.store.set_plan(world.mailbox, &plan).expect("sets"));
	assert!(!world.store.forwards(&owner.endpoint).expect("reads"));
	assert_eq!(
		world.store.guest_pass(&caller).expect("asks"),
		Err(Refusal::NotAllowed)
	);
	// It takes and gives all the same.
	let root = world.root.clone();
	assert!(world.send(&owner, root.clone()));
	assert_eq!(world.listed(root.id()), Some((1, true)));
	assert!(!world.state(&owner).forwards);
}

/// How many files of blobs the world's mailbox has in the relay's folder.
fn blob_files(world: &World) -> usize {
	let mut mailboxes = world
		.folder()
		.join(mailbox::BLOBS)
		.read_dir()
		.expect("lists");
	let mailbox = mailboxes.next().expect("the mailbox's").expect("reads");
	std::fs::read_dir(mailbox.path())
		.expect("lists")
		.flat_map(|log| log.expect("reads").path().read_dir().expect("lists"))
		.count()
}

#[test]
fn a_plan_that_keeps_nothing_forwards_takes_nothing_and_lets_go_after_the_wait() {
	let mut world = World::new("mailbox keeps nothing", Settings::default(), GIB);
	let owner = world.owner.clone();
	let replica = world.device();
	world.set_list(&[&replica]);
	let root = world.root.clone();
	let (secret, purge) = purged(&mut world);
	let (bytes, sealed) = world.blob(1_000);
	assert!(world.upload(&owner, &bytes, sealed, true));
	let (other, other_sealed) = world.blob(1_000);
	assert!(world.upload(&owner, &other, other_sealed, true));
	let copy = RecoveryCopy {
		keys: vec![KeyId::from_bytes([9; 32])],
		file: b"file".to_vec(),
	};
	let caller = world.caller(&owner);
	world
		.store
		.set_recovery(&caller, Some(&copy))
		.expect("sets")
		.expect("takes");
	// What a purge destroyed stays destroyed, whatever the plan does.
	world
		.order(&Order::Purge {
			log: world.space,
			change: purge.id(),
		})
		.expect("an order");
	world.clock.advance(30 * DAY);
	assert_eq!(world.tick().orders, 1);
	let nothing = Plan {
		storage: None,
		forwards: false,
		ends: None,
	};
	assert!(
		!world
			.store
			.set_plan(world.mailbox, &nothing)
			.expect("answers"),
		"a plan that gives nothing is none"
	);
	let stopped = world.clock.now();
	assert!(
		world
			.store
			.open(&world.plan_token(2, Plan::forwarding()), &caller)
			.expect("renews")
	);
	// It takes nothing more, and gives what it holds.
	let child = world.change(&owner, &[root.id()], Purges::default());
	assert!(!world.send(&owner, child.clone()));
	assert_eq!(world.takes(&owner, 10, true), None);
	assert_eq!(world.download(&replica, &sealed), Some(bytes));
	let caller_of_replica = world.caller(&replica);
	world.store.welcome(&caller_of_replica).expect("welcomes");
	assert!(world.store.forwards(&replica.endpoint).expect("reads"));
	assert!(world.store.guest_pass(&caller).expect("asks").is_ok());
	let state = world.state(&owner);
	assert_eq!(state.storage, None);
	assert_eq!(state.empties, Some(stopped + 30 * DAY));
	assert_eq!(
		world.store.mailboxes().expect("lists")[0].empties,
		Some(stopped + 30 * DAY)
	);
	// Another token of the same plan does not put it off.
	world.clock.advance(29 * DAY);
	assert!(
		world
			.store
			.open(&world.plan_token(3, Plan::forwarding()), &caller)
			.expect("renews")
	);
	assert_eq!(world.tick().emptied, 0);
	world.clock.advance(DAY);
	assert_eq!(world.tick().emptied, 1);
	assert_eq!(world.tick().emptied, 0);
	world.reopen();
	let state = world.state(&owner);
	assert_eq!((state.used, state.empties), (0, None));
	assert_eq!(state.logs[0].list, [replica.id()]);
	assert_eq!(state.recovery.expect("an owner's").keys, []);
	assert_eq!(world.holdings(&owner), []);
	world.assert_counted();
	assert_eq!(blob_files(&world), 0, "no blob's file is left");
	// With storage again, the replicas send all anew, but for what the purge destroyed.
	assert!(
		world
			.store
			.open(&world.plan_token(4, Plan::lasting(GIB)), &caller)
			.expect("renews")
	);
	assert!(world.send(&owner, root.clone()));
	world.send(&owner, secret.clone());
	assert_eq!(world.listed(root.id()), Some((1, true)));
	assert_eq!(world.listed(secret.id()), Some((2, false)), "purged");
	world.assert_counted();
}

#[test]
fn a_plan_that_keeps_again_before_the_wait_passed_lets_nothing_go() {
	let mut world = World::new("mailbox keeps again", Settings::default(), GIB);
	let owner = world.owner.clone();
	let root = world.root.clone();
	assert!(world.send(&owner, root.clone()));
	let set = |world: &World, plan: Plan| {
		assert!(world.store.set_plan(world.mailbox, &plan).expect("sets"));
	};
	set(&world, Plan::forwarding());
	world.clock.advance(20 * DAY);
	set(&world, Plan::lasting(GIB));
	world.clock.advance(5 * DAY);
	set(&world, Plan::forwarding());
	world.clock.advance(29 * DAY);
	assert_eq!(world.tick().emptied, 0);
	assert_eq!(world.listed(root.id()), Some((1, true)));
	// A plan that ends meanwhile destroys the mailbox as any other does.
	set(
		&world,
		Plan {
			ends: Some(world.clock.now() + 1),
			..Plan::forwarding()
		},
	);
	world.clock.advance(31 * DAY);
	let ticked = world.tick();
	assert_eq!((ticked.ended, ticked.emptied), (1, 0));
	assert_eq!(world.store.mailboxes().expect("lists"), []);
}

#[test]
fn a_mailbox_keeps_a_recovery_file_that_makes_owner_devices() {
	let mut world = World::new("mailbox recovery", Settings::default(), GIB);
	let owner = world.owner.clone();
	let caller = world.caller(&owner);
	let (code, other) = (KeyId::from_bytes([8; 32]), KeyId::from_bytes([9; 32]));
	let new = world.device();
	let caller_of_new = world.caller(&new);
	assert_eq!(world.store.find(&code).expect("looks"), []);
	assert_eq!(
		world.store.recover(&caller_of_new, &code).expect("asks"),
		Err(Refusal::NotAllowed)
	);
	for (keys, file) in [(vec![other], b"first"), (vec![code, other], b"later")] {
		let copy = RecoveryCopy {
			keys,
			file: file.to_vec(),
		};
		world
			.store
			.set_recovery(&caller, Some(&copy))
			.expect("sets")
			.expect("takes");
	}
	world.reopen();
	let found = world.store.find(&code).expect("looks");
	assert_eq!(found.len(), 1);
	assert_eq!(
		(found[0].mailbox, found[0].file.as_slice()),
		(world.mailbox, b"later".as_slice())
	);
	assert_eq!(world.state(&owner).used, 0, "it counts against no limit");
	world
		.store
		.recover(&caller_of_new, &code)
		.expect("asks")
		.expect("takes");
	let state = world.state(&new);
	assert_eq!(state.owners, [owner.id(), new.id()]);
	let recovery = state.recovery.expect("an owner's");
	assert_eq!(
		(recovery.keys, recovery.by),
		(vec![code, other], Some(owner.id()))
	);
	let join = RecoveryJoin {
		key: new.id(),
		recovery: code,
		at: start(),
	};
	assert_eq!(recovery.joins, [join]);
	// Neither the device itself, nor the file going, takes the note of it away.
	let caller_of_new = world.caller(&new);
	world
		.store
		.set_recovery(&caller_of_new, None)
		.expect("sets")
		.expect("takes");
	world.set_owners(&[&owner]);
	let recovery = world.state(&owner).recovery.expect("an owner's");
	assert_eq!((recovery.keys, recovery.by), (vec![], None));
	assert_eq!(recovery.joins, [join]);
	world.clock.advance(JOIN_LIFETIME - 1);
	world.tick();
	assert_eq!(world.state(&owner).recovery.expect("its").joins, [join]);
	world.clock.advance(1);
	world.tick();
	assert_eq!(world.state(&owner).recovery.expect("its").joins, []);
}

#[test]
fn a_removed_owner_device_does_not_come_back_by_a_recovery_key_that_it_set() {
	let mut world = World::new("mailbox recovery stolen", Settings::default(), GIB);
	let owner = world.owner.clone();
	let stolen = world.device();
	world.set_owners(&[&owner, &stolen]);
	let (code, its_own) = (KeyId::from_bytes([8; 32]), KeyId::from_bytes([9; 32]));
	let kept = |world: &mut World| {
		let owner = world.owner.clone();
		let recovery = world.state(&owner).recovery.expect("an owner's");
		(recovery.keys, recovery.by)
	};
	// All that the stolen device alone gave goes with it.
	world.set_recovery(&stolen, &[code, its_own]);
	world.set_owners(&[&owner]);
	assert_eq!(kept(&mut world), (vec![], None));
	// A key that another gave before it stays, and its own goes.
	world.set_recovery(&owner, &[code]);
	world.set_owners(&[&owner, &stolen]);
	world.set_recovery(&stolen, &[code, its_own]);
	world.set_owners(&[&owner]);
	assert_eq!(kept(&mut world), (vec![code], Some(stolen.id())));
	let another = world.device();
	for device in [&stolen, &another] {
		assert_eq!(
			world.recover(device, its_own),
			Err(Refusal::NotAllowed),
			"by the key that went"
		);
	}
	assert_eq!(world.store.find(&its_own).expect("looks"), []);
	// The file that a device sets which stands stays, whoever else goes.
	world.set_recovery(&owner, &[code]);
	world.set_owners(&[&owner, &another]);
	world.set_owners(&[&owner]);
	world.reopen();
	assert_eq!(kept(&mut world), (vec![code], Some(owner.id())));
}

/// The other way round: the person's computer gave the code, and is lost with a phone, which a
/// thief uses. The device that comes back by the code takes both off, and the thief takes it
/// off in turn, as the older of the two: the code brings it back each time.
#[test]
fn a_thief_takes_no_recovery_key_away_by_taking_devices_off() {
	let mut world = World::new("mailbox recovery thief", Settings::default(), GIB);
	let owner = world.owner.clone();
	let thief = world.device();
	world.set_owners(&[&owner, &thief]);
	let code = KeyId::from_bytes([8; 32]);
	world.set_recovery(&owner, &[code]);
	let back = world.device();
	for _ in 0..3 {
		assert_eq!(world.recover(&back, code), Ok(()));
		for (by, stands) in [(&back, &back), (&thief, &thief)] {
			let caller = world.caller(by);
			world
				.store
				.set_owners(&caller, &[stands.id()])
				.expect("sets")
				.expect("may");
			if by.id() == back.id() {
				world.set_recovery(&back, &[code]);
			}
		}
	}
	assert_eq!(world.recover(&back, code), Ok(()));
	// Once the relay forgot the computer, the device that stands and gave the file vouches for
	// the code.
	let caller = world.caller(&back);
	world
		.store
		.set_owners(&caller, &[back.id()])
		.expect("sets")
		.expect("may");
	world.set_recovery(&back, &[code]);
	world.clock.advance(31 * DAY);
	world.tick();
	assert_eq!(world.recover(&back, code), Ok(()));
	// And where none does, the code opens nothing.
	let caller = world.caller(&back);
	let other = world.device();
	world
		.store
		.set_owners(&caller, &[back.id(), other.id()])
		.expect("sets")
		.expect("may");
	world.set_recovery(&other, &[KeyId::from_bytes([9; 32])]);
	world
		.store
		.set_owners(&caller, &[back.id()])
		.expect("sets")
		.expect("may");
	assert_eq!(
		world.recover(&other, KeyId::from_bytes([9; 32])),
		Err(Refusal::NotAllowed)
	);
}

#[test]
fn a_mailbox_that_takes_nothing_takes_no_recovery_file_but_gives_it_up() {
	let ended = |world: &World| Plan {
		ends: Some(world.clock.now() + 1),
		..Plan::lasting(GIB)
	};
	for plan in [&ended, &|_: &World| Plan::forwarding()] as [&dyn Fn(&World) -> Plan; 2] {
		let mut world = World::new("recovery without a plan", Settings::default(), GIB);
		let owner = world.owner.clone();
		let code = KeyId::from_bytes([8; 32]);
		world.set_recovery(&owner, &[code]);
		let plan = plan(&world);
		assert!(world.store.set_plan(world.mailbox, &plan).expect("sets"));
		world.clock.advance(2);
		let caller = world.caller(&owner);
		let copy = RecoveryCopy {
			keys: vec![code, KeyId::from_bytes([9; 32])],
			file: b"another".to_vec(),
		};
		let set = world.store.set_recovery(&caller, Some(&copy));
		assert_eq!(set.expect("answers"), Err(Refusal::NotAllowed));
		assert_eq!(world.store.find(&copy.keys[1]).expect("finds"), []);
		let found = world.store.find(&code).expect("finds");
		assert_eq!(found[0].file, b"file");
		let taken = world.store.set_recovery(&caller, None);
		assert_eq!(taken.expect("answers"), Ok(()));
		assert_eq!(world.store.find(&code).expect("finds"), []);
	}
}

impl World {
	/// Sets the recovery file as `by`, an owner device, with `keys` that open it.
	fn set_recovery(&mut self, by: &Device, keys: &[KeyId]) {
		let copy = RecoveryCopy {
			keys: keys.to_vec(),
			file: b"file".to_vec(),
		};
		let caller = self.caller(by);
		self.store
			.set_recovery(&caller, Some(&copy))
			.expect("sets")
			.expect("takes");
	}

	/// What the mailbox answers `device`, which asks to become an owner device by `code`.
	fn recover(&mut self, device: &Device, code: KeyId) -> Result<(), Refusal> {
		let caller = self.caller(device);
		self.store.recover(&caller, &code).expect("asks")
	}
}

#[test]
fn a_mailbox_notes_the_last_sixteen_devices_that_used_a_code() {
	let mut world = World::new("mailbox joins", Settings::default(), GIB);
	let owner = world.owner.clone();
	let code = KeyId::from_bytes([8; 32]);
	let copy = RecoveryCopy {
		keys: vec![code],
		file: b"file".to_vec(),
	};
	let caller = world.caller(&owner);
	world
		.store
		.set_recovery(&caller, Some(&copy))
		.expect("sets")
		.expect("takes");
	let mut joined = Vec::new();
	for _ in 0..=MOST_JOINS {
		world.clock.advance(1_000);
		let device = world.device();
		let caller = world.caller(&device);
		world
			.store
			.recover(&caller, &code)
			.expect("asks")
			.expect("takes");
		joined.push(device.id());
	}
	let state = world.state(&owner);
	assert_eq!(state.owners.len(), MOST_JOINS + 2);
	joined.reverse();
	joined.truncate(MOST_JOINS);
	assert_eq!(
		state
			.recovery
			.expect("an owner's")
			.joins
			.iter()
			.map(|join| join.key)
			.collect::<Vec<_>>(),
		joined
	);
	// Closing the mailbox takes all of it away.
	world.order(&Order::Close).expect("an order");
	assert_eq!(world.store.find(&code).expect("looks").len(), 1);
	world.clock.advance(30 * DAY);
	world.tick();
	assert_eq!(world.store.find(&code).expect("looks"), []);
}

#[test]
fn the_relay_counts_what_each_mailbox_took_gave_and_answered_by_day() {
	let mut world = World::new("mailbox usage", Settings::default(), GIB);
	let owner = world.owner.clone();
	let replica = world.device();
	world.set_list(&[&replica]);
	let caller = world.caller(&replica);
	world.store.welcome(&caller).expect("welcomes");
	world.store.welcome(&caller).expect("welcomes");
	let root = world.root.clone();
	assert!(world.send(&owner, root.clone()));
	let (bytes, sealed) = world.blob(1000);
	assert!(world.upload(&owner, &bytes, sealed, true));
	let taken = world.state(&owner).uploaded;
	assert!(taken > 1000);
	assert_eq!(world.download(&replica, &sealed), Some(bytes));
	let parcel = world
		.store
		.parcel(&caller, world.space, root.id(), true)
		.expect("reads")
		.expect("holds it");
	let parcel_bytes = cbor::to_vec(&parcel.change).len()
		+ parcel
			.payload
			.as_ref()
			.map_or(0, |payload| cbor::to_vec(payload).len())
		+ parcel
			.keys
			.iter()
			.map(|key| cbor::to_vec(key).len())
			.sum::<usize>();
	let today = start() / DAY;
	let usage = world.store.usage(None, today).expect("reads");
	assert_eq!(
		usage,
		[mailbox::Usage {
			mailbox: world.mailbox,
			day: today,
			taken,
			given: 1000 + parcel_bytes as u64,
			connections: 2,
		}]
	);
	// The next day counts anew, and a mailbox that went keeps its use until it is old.
	world.clock.set((today + 1) * DAY + 1);
	world.store.welcome(&caller).expect("welcomes");
	world.order(&Order::Close).expect("an order");
	let days = world
		.store
		.usage(Some(world.mailbox), today)
		.expect("reads");
	assert_eq!(
		days.iter()
			.map(|day| (day.day, day.connections))
			.collect::<Vec<_>>(),
		[(today, 2), (today + 1, 1)]
	);
	world.clock.advance(30 * DAY);
	assert_eq!(world.tick().orders, 1);
	assert_eq!(world.store.usage(None, 0).expect("reads").len(), 2);
	world.clock.set((today + mailbox::USAGE_DAYS + 1) * DAY);
	world.tick();
	assert_eq!(
		world
			.store
			.usage(None, 0)
			.expect("reads")
			.iter()
			.map(|day| day.day)
			.collect::<Vec<_>>(),
		[today + 1]
	);
	assert_eq!(
		world
			.store
			.usage(Some(MailboxId::from_bytes([3; 16])), 0)
			.expect("reads"),
		[]
	);
}

/// A measurement for the decision on item numbers (`docs/Technical-design.md`, section
/// 10.9): what a sync with nothing new costs the relay, which reads the log's whole set, for
/// a log of 100,000 changes. Run it by hand, in release:
/// `cargo test --release -p nibkeep-relay --features testing --test tests -- --ignored --nocapture whole_set`.
#[test]
#[ignore = "a measurement, run by hand in release"]
fn a_sync_with_nothing_new_reads_the_logs_whole_set() {
	const CHANGES: usize = 100_000;
	let mut world = World::new("mailbox whole set", Settings::default(), 64 * GIB);
	world.clock.set(start() + 3 * DAY);
	let owner = world.owner.clone();
	let root = world.root.clone();
	let mut parent = root.id();
	assert!(world.send(&owner, root));
	let filling = std::time::Instant::now();
	for _ in 0..CHANGES {
		let change = world.change(&owner, &[parent], Purges::default());
		parent = change.id();
		assert!(world.send(&owner, change));
	}
	eprintln!("{CHANGES} changes taken in {:?}", filling.elapsed());
	let mut times: Vec<std::time::Duration> = (0..11)
		.map(|_| {
			let reading = std::time::Instant::now();
			let held = world.holdings(&owner);
			let took = reading.elapsed();
			assert_eq!(held.len(), CHANGES + 1);
			took
		})
		.collect();
	times.sort_unstable();
	eprintln!(
		"the set of {} changes read in {:?} (median of 11, fastest {:?})",
		CHANGES + 1,
		times[5],
		times[0]
	);
}

/// The tests with blobs again, their whole blobs moved to a bucket as they come, and what goes
/// deleted from there at each tick.
mod with_a_bucket {
	use super::WITH_A_BUCKET;

	macro_rules! again {
		($($test:ident),* $(,)?) => {$(
			#[test]
			fn $test() {
				WITH_A_BUCKET.set(true);
				super::$test();
			}
		)*};
	}

	again!(
		the_storage_limit_takes_temporary_files_first_then_only_headers_and_keys,
		the_upload_limit_resets_at_midnight_in_utc_and_counts_an_added_key_against_its_adder,
		a_mailbox_takes_so_much_a_day_from_all_its_replicas_whatever_keys_come_and_go,
		temporary_files_go_after_thirty_days_and_parts_after_a_week,
		a_blob_that_the_mailbox_holds_takes_the_label_that_it_is_offered_with,
		a_temporary_file_that_becomes_a_kept_one_counts_as_uploaded,
		a_recipe_that_does_not_fit_leaves_its_change_not_complete,
		a_released_kept_file_becomes_temporary_once_the_wait_time_ends,
		a_removed_log_and_a_closed_mailbox_hold_nothing_and_the_token_opens_it_no_more,
		blob_bytes_count_as_they_come_against_the_count_of_the_day_on_every_connection,
		a_blob_that_comes_over_midnight_leaves_the_count_of_the_new_day_alone,
		a_blob_takes_its_size_and_label_from_the_transfer_that_completes_it,
		a_second_transfer_of_a_blob_on_its_way_is_refused_and_the_first_goes_on,
		temporary_files_go_for_room_only_as_bytes_that_count_come,
		what_an_order_hides_is_not_counted_when_it_expires,
		the_state_shows_what_the_limit_counts,
		a_mailbox_whose_plan_ended_takes_nothing_gives_what_it_holds_and_goes_after_the_wait,
	);
}
