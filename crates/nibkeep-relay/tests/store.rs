//! The mailboxes' store with a bucket: whole blobs that move there and leave the folder, in
//! one request or in parts; a bucket that fails and comes back; objects that go with their
//! blobs, and those that a mover left; and blobs whose bytes were lost, which a mailbox
//! drops so that it asks for them again.

use std::collections::BTreeSet;
use std::io::Read as _;
use std::path::PathBuf;

use nibkeep_base::{Hash, MailboxId, SpaceId};
use nibkeep_crypto::{Ed25519SigningKey, SigningKey};
use nibkeep_log::{Change, Draft, Kind, Parcel, Payload, SpaceKeys, WrappedBlobKey};
use nibkeep_relay::bucket::{BucketError, LEAST_PART};
use nibkeep_relay::mailbox::{MailboxError, MailboxStore, Objects, Settings};
use nibkeep_relay::testing::{FakeBucket, TestClock, mailboxes};
use nibkeep_sync::mailbox::{Caller, MailboxOffer, Mailboxes, Token};
use nibkeep_testkit::{TestRng, millis_at};
use nibkeep_time::Timestamp;

use crate::{folder, sized};

/// A day, in milliseconds.
const DAY: u64 = 86_400_000;

/// A relay's mailboxes with a bucket, one mailbox, opened by its owner device, and one log.
pub(crate) struct World {
	pub(crate) rng: TestRng,
	pub(crate) clock: TestClock,
	pub(crate) folder: PathBuf,
	pub(crate) store: MailboxStore,
	pub(crate) bucket: FakeBucket,
	pub(crate) mailbox: MailboxId,
	pub(crate) space: SpaceId,
	pub(crate) owner: SigningKey,
	/// The token that opened the mailbox.
	pub(crate) token: Token,
}

impl World {
	pub(crate) fn new(name: &str) -> Self {
		let mut rng = TestRng::new(name);
		let clock = TestClock::at(millis_at("2027-01-15", 12, 0));
		let folder = folder(name);
		let store = mailboxes(&folder, Settings::default(), &clock).expect("opens");
		let bucket = FakeBucket::start().expect("a bucket");
		store
			.use_bucket(bucket.client().expect("a client"))
			.expect("takes it");
		let relay = Ed25519SigningKey::from_bytes(&rng.bytes());
		let owner = rng.signing_key();
		let space = rng.space_id();
		let keys = SpaceKeys::new(0, rng.key());
		let mut draft = Draft::new([], Timestamp::new(clock.now() - DAY, 0), Payload::default());
		draft.kind = Kind::Governing;
		let root: Parcel = Change::create(space, &keys, &owner, &draft, &mut rng);
		let mailbox = MailboxId::from_random_bytes(rng.bytes());
		let token = Token::sign(&relay, mailbox, 1 << 30, clock.now() + DAY);
		let mut world = Self {
			rng,
			clock,
			folder,
			store,
			bucket,
			mailbox,
			space,
			owner,
			token,
		};
		let caller = world.caller();
		assert!(world.store.open(&world.token, &caller).expect("opens"));
		world
			.store
			.set_log(&caller, space, root.id(), &[])
			.expect("sets")
			.expect("takes");
		world
	}

	pub(crate) fn caller(&self) -> Caller {
		Caller {
			mailbox: self.mailbox,
			key: self.owner.short_key(),
			endpoint: [7; 32],
		}
	}

	/// A blob of `size` random bytes, and its sealed hash.
	pub(crate) fn blob(&mut self, size: usize) -> (Vec<u8>, Hash) {
		let mut bytes = vec![0; size];
		for chunk in bytes.chunks_mut(32) {
			let random: [u8; 32] = self.rng.bytes();
			chunk.copy_from_slice(&random[..chunk.len()]);
		}
		let sealed = Hash::of(&bytes);
		(bytes, sealed)
	}

	/// Sends a blob's key and the blob, as the owner device: whether the mailbox holds it whole.
	pub(crate) fn upload(&mut self, bytes: &[u8], sealed: Hash, kept: bool) -> bool {
		let caller = self.caller();
		let key: WrappedBlobKey = wrapped(&mut self.rng);
		self.store
			.receive_blob_key(&caller, self.space, sealed, key)
			.expect("receives");
		let offer = MailboxOffer {
			sealed,
			size: sized(bytes.len() as u64),
			kept,
		};
		let mut rest = bytes;
		self.store
			.receive_blob_from(&caller, self.space, &offer, 0, &mut rest)
			.expect("receives")
	}

	/// The blob's bytes, as the mailbox sends them.
	pub(crate) fn download(&mut self, sealed: &Hash) -> Result<Option<Vec<u8>>, MailboxError> {
		let caller = self.caller();
		let Some((_, mut reader)) = self.store.blob_from(&caller, self.space, sealed, 0)? else {
			return Ok(None);
		};
		let mut bytes = Vec::new();
		reader.read_to_end(&mut bytes).expect("reads");
		Ok(Some(bytes))
	}

	/// The blobs that the mailbox asks for.
	pub(crate) fn wanted(&mut self) -> Vec<Hash> {
		let caller = self.caller();
		self.store
			.wanted_blobs(&caller, self.space, &BTreeSet::new(), 10)
			.expect("lists")
	}

	/// The file of a blob in the folder.
	pub(crate) fn file(&self, sealed: &Hash) -> PathBuf {
		let hex = |bytes: &[u8]| {
			use std::fmt::Write as _;
			bytes.iter().fold(String::new(), |mut text, byte| {
				let _ = write!(text, "{byte:02x}");
				text
			})
		};
		self.folder
			.join("blobs")
			.join(hex(self.mailbox.as_bytes()))
			.join(hex(self.space.as_bytes()))
			.join(hex(&nibkeep_base::cbor::to_vec(sealed)))
	}

	pub(crate) fn objects(&self) -> Objects {
		self.store.objects().expect("reads")
	}

	/// Deletes what goes from the bucket, and checks that it holds what the database names.
	pub(crate) fn deleted_all(&self) {
		let deleted = self.store.delete_from_bucket(&|| false).expect("deletes");
		assert_eq!(deleted.left, 0);
		let (named, out) = self.store.named_objects().expect("names");
		assert!(out.is_empty());
		let held: BTreeSet<String> = self.bucket.objects().into_keys().collect();
		assert_eq!(held, named);
		assert_eq!(self.bucket.open_uploads(), 0);
	}

	pub(crate) fn assert_counted(&self) {
		for (mailbox, (counted, recounted)) in self.store.counted_and_recounted().expect("counts") {
			assert_eq!(counted, recounted, "the use of {mailbox}");
		}
	}
}

/// A wrapped key, which the relay cannot tell from a good one: random bytes.
pub(crate) fn wrapped<T: nibkeep_base::cbor::FromCbor>(rng: &mut TestRng) -> T {
	use nibkeep_base::cbor::{self, ToCbor as _, Value};
	let nonce: [u8; 24] = rng.bytes();
	let ciphertext: [u8; 48] = rng.bytes();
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

#[test]
fn a_whole_blob_moves_to_the_bucket_and_leaves_the_folder() {
	let mut world = World::new("store-a-whole-blob-moves");
	let (bytes, sealed) = world.blob(70_000);
	assert!(world.upload(&bytes, sealed, true));
	assert!(world.file(&sealed).is_file());
	assert_eq!(
		world.objects(),
		Objects {
			blobs: 0,
			waiting: 1,
			to_delete: 0
		}
	);
	let moved = world.store.move_to_bucket(&|| false).expect("moves");
	assert_eq!((moved.blobs, moved.bytes, moved.dropped), (1, 70_000, 0));
	assert!(!world.file(&sealed).exists());
	assert_eq!(
		world.objects(),
		Objects {
			blobs: 1,
			waiting: 0,
			to_delete: 0
		}
	);
	let held = world.bucket.objects();
	assert_eq!(held.len(), 1);
	let (key, object) = held.into_iter().next().expect("one");
	// A random name, which says nothing of the mailbox, the space or the blob.
	assert_eq!(key.len(), 32);
	assert_eq!(object, bytes);
	let gets = world.bucket.requests("GET");
	assert_eq!(world.download(&sealed).expect("reads"), Some(bytes.clone()));
	assert_eq!(world.bucket.requests("GET"), gets + 1);
	// From an offset too, as a transfer that goes on does.
	let caller = world.caller();
	let (size, mut reader) = world
		.store
		.blob_from(&caller, world.space, &sealed, 69_000)
		.expect("reads")
		.expect("holds it");
	let mut rest = Vec::new();
	reader.read_to_end(&mut rest).expect("reads");
	drop(reader);
	assert_eq!((size, rest.as_slice()), (70_000, &bytes[69_000..]));
	assert_eq!(
		world.store.move_to_bucket(&|| false).expect("moves").blobs,
		0
	);
	world.deleted_all();
	world.assert_counted();
}

#[test]
fn a_large_blob_goes_up_in_parts() {
	let mut world = World::new("store-a-large-blob-in-parts");
	let size = usize::try_from(2 * LEAST_PART + 12_345).expect("a size");
	let (bytes, sealed) = world.blob(size);
	assert!(world.upload(&bytes, sealed, false));
	assert_eq!(
		world.store.move_to_bucket(&|| false).expect("moves").blobs,
		1
	);
	assert_eq!(world.bucket.requests("POST"), 2);
	assert_eq!(world.bucket.requests("PUT"), 3);
	assert_eq!(world.download(&sealed).expect("reads"), Some(bytes));
	world.deleted_all();
}

#[test]
fn a_bucket_that_fails_keeps_blobs_in_the_folder_until_it_comes_back() {
	let mut world = World::new("store-a-bucket-that-fails");
	let (bytes, sealed) = world.blob(5_000);
	assert!(world.upload(&bytes, sealed, true));
	world.bucket.set_failing(true);
	let error = world.store.move_to_bucket(&|| false).expect_err("fails");
	assert!(
		matches!(
			error,
			MailboxError::Bucket(BucketError::Refused { status: 503, .. })
		),
		"{error}"
	);
	assert!(world.file(&sealed).is_file());
	assert_eq!(world.download(&sealed).expect("reads"), Some(bytes.clone()));
	// What the failed move began waits to be deleted, which fails too while the bucket does.
	assert_eq!(world.objects().to_delete, 1);
	let deleted = world.store.delete_from_bucket(&|| false).expect("tries");
	assert_eq!((deleted.objects, deleted.left), (0, 1));
	world.bucket.set_failing(false);
	// The blob and the delete wait a minute before they are tried again.
	assert_eq!(
		world.store.move_to_bucket(&|| false).expect("waits").blobs,
		0
	);
	assert_eq!(
		world
			.store
			.delete_from_bucket(&|| false)
			.expect("waits")
			.objects,
		0
	);
	world.clock.advance(60_000);
	assert_eq!(
		world.store.move_to_bucket(&|| false).expect("moves").blobs,
		1
	);
	assert!(!world.file(&sealed).exists());
	world.deleted_all();
	assert_eq!(world.download(&sealed).expect("reads"), Some(bytes.clone()));
	// A read while the bucket is down fails, and the blob stays.
	world.bucket.set_failing(true);
	assert!(matches!(
		world.download(&sealed),
		Err(MailboxError::Bucket(_))
	));
	world.bucket.set_failing(false);
	assert_eq!(world.download(&sealed).expect("reads"), Some(bytes));
}

#[test]
fn a_blob_that_goes_leaves_its_object_to_delete() {
	let mut world = World::new("store-a-blob-that-goes");
	let (bytes, sealed) = world.blob(4_000);
	assert!(world.upload(&bytes, sealed, false));
	world.store.move_to_bucket(&|| false).expect("moves");
	assert_eq!(world.bucket.objects().len(), 1);
	// A temporary file goes after 30 days.
	world.clock.advance(31 * DAY);
	assert_eq!(world.store.tick(world.clock.now()).expect("ticks").files, 1);
	assert_eq!(
		world.objects(),
		Objects {
			blobs: 0,
			waiting: 0,
			to_delete: 1
		}
	);
	assert_eq!(world.download(&sealed).expect("reads"), None);
	world.deleted_all();
	assert!(world.bucket.objects().is_empty());
	world.assert_counted();
}

#[test]
fn an_upload_that_a_mover_left_is_abandoned_and_deleted() {
	let mut world = World::new("store-an-upload-left");
	let size = usize::try_from(2 * LEAST_PART + 1).expect("a size");
	let (bytes, sealed) = world.blob(size);
	assert!(world.upload(&bytes, sealed, true));
	// The mover stops after the first part, as the relay does when it stops.
	let parts = std::cell::Cell::new(0);
	let stop = || {
		parts.set(parts.get() + 1);
		parts.get() > 1
	};
	assert_eq!(world.store.move_to_bucket(&stop).expect("stops").blobs, 0);
	assert_eq!(world.bucket.open_uploads(), 1);
	assert!(world.file(&sealed).is_file());
	world.deleted_all();
	assert_eq!(world.bucket.open_uploads(), 0);
	// A mover that ends without a word, as at a power cut, leaves an upload that is taken for
	// one left after an hour.
	let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
		let parts = std::cell::Cell::new(0);
		world
			.store
			.move_to_bucket(&|| {
				parts.set(parts.get() + 1);
				assert!(parts.get() < 2, "the relay ends");
				false
			})
			.expect("moves");
	}));
	assert!(crashed.is_err());
	assert_eq!(world.bucket.open_uploads(), 1);
	assert_eq!(
		world
			.store
			.delete_from_bucket(&|| false)
			.expect("waits")
			.objects,
		0
	);
	assert_eq!(world.bucket.open_uploads(), 1);
	world.clock.advance(61 * 60_000);
	world.deleted_all();
	assert_eq!(
		world.store.move_to_bucket(&|| false).expect("moves").blobs,
		1
	);
	assert_eq!(world.download(&sealed).expect("reads"), Some(bytes));
	world.deleted_all();
}

#[test]
fn a_blob_whose_bytes_were_lost_is_dropped_and_asked_for_again() {
	let mut world = World::new("store-a-blob-lost");
	let (in_bucket, in_bucket_hash) = world.blob(3_000);
	let (in_folder, in_folder_hash) = world.blob(2_000);
	let (wrong, wrong_hash) = world.blob(1_000);
	assert!(world.upload(&in_bucket, in_bucket_hash, true));
	world.store.move_to_bucket(&|| false).expect("moves");
	assert!(world.upload(&in_folder, in_folder_hash, true));
	assert!(world.upload(&wrong, wrong_hash, true));
	assert_eq!(world.wanted(), Vec::<Hash>::new());
	// Another program deletes the object, and the folder's file goes.
	let key = world.bucket.objects().into_keys().next().expect("one");
	let client = world.bucket.client().expect("a client");
	client.delete(&key).expect("deletes");
	std::fs::remove_file(world.file(&in_folder_hash)).expect("deletes");
	assert_eq!(world.download(&in_bucket_hash).expect("reads"), None);
	assert_eq!(world.download(&in_folder_hash).expect("reads"), None);
	// A file whose bytes changed is dropped as the mover reads it.
	std::fs::write(world.file(&wrong_hash), vec![0; 1_000]).expect("writes");
	let moved = world.store.move_to_bucket(&|| false).expect("moves");
	assert_eq!((moved.blobs, moved.dropped), (0, 1));
	let wanted: BTreeSet<Hash> = world.wanted().into_iter().collect();
	assert_eq!(
		wanted,
		BTreeSet::from([in_bucket_hash, in_folder_hash, wrong_hash])
	);
	world.deleted_all();
	assert!(world.bucket.objects().is_empty());
	world.assert_counted();
	// They come again.
	assert!(world.upload(&in_bucket, in_bucket_hash, true));
	assert_eq!(
		world.download(&in_bucket_hash).expect("reads"),
		Some(in_bucket)
	);
}

#[test]
fn mailboxes_whose_blobs_are_in_a_bucket_need_it() {
	let mut world = World::new("store-without-its-bucket");
	let (bytes, sealed) = world.blob(1_000);
	assert!(world.upload(&bytes, sealed, true));
	world.store.move_to_bucket(&|| false).expect("moves");
	world.store = mailboxes(&world.folder, Settings::default(), &world.clock).expect("opens");
	assert_eq!(world.objects().blobs, 1);
	assert!(matches!(
		world.download(&sealed),
		Err(MailboxError::Bucket(BucketError::NotGiven))
	));
	assert!(matches!(
		world.store.move_to_bucket(&|| false),
		Err(MailboxError::Bucket(BucketError::NotGiven))
	));
	let client = world.bucket.client().expect("a client");
	world.store.use_bucket(client.clone()).expect("takes it");
	assert!(matches!(
		world.store.use_bucket(client),
		Err(MailboxError::Bucket(BucketError::Given))
	));
	assert_eq!(world.download(&sealed).expect("reads"), Some(bytes));
}

#[test]
fn a_bucket_that_holds_none_of_the_named_objects_is_told_apart() {
	let mut world = World::new("store-a-wrong-bucket");
	assert!(world.store.bucket_holds_its_objects().expect("checks"));
	let (bytes, sealed) = world.blob(2_000);
	assert!(world.upload(&bytes, sealed, true));
	world.store.move_to_bucket(&|| false).expect("moves");
	assert!(world.store.bucket_holds_its_objects().expect("checks"));
	// The same mailboxes given another bucket, as by a wrong prefix.
	let other = FakeBucket::start().expect("a bucket");
	let store = mailboxes(&world.folder, Settings::default(), &world.clock).expect("opens");
	store
		.use_bucket(other.client().expect("a client"))
		.expect("takes it");
	assert!(!store.bucket_holds_its_objects().expect("checks"));
}
