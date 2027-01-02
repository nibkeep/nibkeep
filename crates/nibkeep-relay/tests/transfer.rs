//! Backups of a relay's mailboxes, taken while it runs; moves of one mailbox to another
//! relay, with its rows and its blobs from the folder and the bucket; and the operator's
//! delete of a mailbox.

use std::collections::BTreeSet;
use std::io::Read as _;

use nibkeep_base::Hash;
use nibkeep_relay::mailbox::{
	Backup, EXPORT, Exported, MailboxError, MailboxStore, MailboxSummary, Settings, TransferError,
	endpoint_secret,
};
use nibkeep_relay::testing::mailboxes;
use nibkeep_sync::mailbox::{Caller, MailboxOffer, Mailboxes, Plan};

use crate::store::{World, wrapped};
use crate::{folder, sized};

/// Bytes as lowercase hexadecimal, as the folders name blobs.
fn hex(bytes: &[u8]) -> String {
	use std::fmt::Write as _;
	bytes.iter().fold(String::new(), |mut text, byte| {
		let _ = write!(text, "{byte:02x}");
		text
	})
}

impl World {
	/// Sends a blob's key and its first `upto` bytes, as the owner device: whether the mailbox
	/// holds it whole.
	fn part(&mut self, bytes: &[u8], sealed: Hash, upto: usize) -> bool {
		let caller = self.caller();
		self.store
			.receive_blob_key(&caller, self.space, sealed, wrapped(&mut self.rng))
			.expect("receives");
		let offer = MailboxOffer {
			sealed,
			size: sized(bytes.len() as u64),
			kept: true,
		};
		let mut rest = &bytes[..upto];
		self.store
			.receive_blob_from(&caller, self.space, &offer, 0, &mut rest)
			.expect("receives")
	}

	/// The mailbox, as the operator lists it.
	fn summary(&self) -> MailboxSummary {
		summary(&self.store, &self.caller())
	}

	/// A whole blob of 70,000 bytes in the bucket, one of 30,000 in the folder, and the first
	/// 20,000 bytes of one of 50,000: their bytes and sealed hashes.
	fn fill(&mut self) -> [(Vec<u8>, Hash); 3] {
		let moved = self.blob(70_000);
		assert!(self.upload(&moved.0, moved.1, true));
		assert_eq!(
			self.store.move_to_bucket(&|| false).expect("moves").blobs,
			1
		);
		let in_folder = self.blob(30_000);
		assert!(self.upload(&in_folder.0, in_folder.1, false));
		let part = self.blob(50_000);
		assert!(!self.part(&part.0, part.1, 20_000));
		[moved, in_folder, part]
	}
}

/// A mailbox of `store`, as the operator lists it.
fn summary(store: &MailboxStore, caller: &Caller) -> MailboxSummary {
	store
		.mailboxes()
		.expect("lists")
		.into_iter()
		.find(|summary| summary.mailbox == caller.mailbox)
		.expect("kept")
}

/// A blob's bytes, as the mailbox of `store` sends them to `caller`.
fn download(
	store: &MailboxStore,
	caller: &Caller,
	world: &World,
	sealed: &Hash,
) -> Result<Option<Vec<u8>>, MailboxError> {
	let mut store = store.clone();
	let Some((_, mut reader)) = store.blob_from(caller, world.space, sealed, 0)? else {
		return Ok(None);
	};
	let mut bytes = Vec::new();
	reader.read_to_end(&mut bytes).expect("reads");
	Ok(Some(bytes))
}

/// Where the mailbox of `store` takes a blob of 50,000 bytes from, once it asked for it.
fn takes_from(store: &MailboxStore, caller: &Caller, world: &World, sealed: Hash) -> Option<u64> {
	let mut store = store.clone();
	let wanted = store
		.wanted_blobs(caller, world.space, &BTreeSet::new(), 10)
		.expect("lists");
	assert!(wanted.contains(&sealed));
	let offer = MailboxOffer {
		sealed,
		size: sized(50_000),
		kept: true,
	};
	store
		.takes_blobs(caller, world.space, &[offer])
		.expect("answers")[0]
}

#[test]
fn a_backup_taken_while_the_relay_runs_is_the_relay_as_it_was() {
	let mut world = World::new("transfer-a-backup");
	let secret = endpoint_secret(&world.folder).expect("a key");
	let [moved, in_folder, part] = world.fill();
	let before = world.summary();
	let copy = folder("transfer-a-backup-copy");
	let backup = world.store.backup(&copy).expect("copies");
	assert_eq!(
		backup,
		Backup {
			files: 2,
			bytes: 50_000,
			in_bucket: 1,
			went: 0
		}
	);
	// The relay goes on.
	let later = world.blob(1_000);
	assert!(world.upload(&later.0, later.1, true));
	// A relay started on the copy, with the same bucket, is the relay as it was.
	world.store = mailboxes(&copy, Settings::default(), &world.clock).expect("opens");
	world
		.store
		.use_bucket(world.bucket.client().expect("a client"))
		.expect("takes it");
	world.folder = copy.clone();
	assert_eq!(endpoint_secret(&copy).expect("a key"), secret);
	assert_eq!(world.summary(), before);
	assert_eq!(world.download(&moved.1).expect("reads"), Some(moved.0));
	assert_eq!(
		world.download(&in_folder.1).expect("reads"),
		Some(in_folder.0)
	);
	assert_eq!(world.download(&later.1).expect("reads"), None);
	let caller = world.caller();
	assert_eq!(
		takes_from(&world.store, &caller, &world, part.1),
		Some(20_000)
	);
	world.assert_counted();
	// Its files and database are its owner's alone.
	for name in ["mailboxes.sqlite", "endpoint.key"] {
		assert!(nibkeep_testkit::is_private(&copy.join(name)), "{name}");
	}
}

#[test]
fn a_backup_leaves_out_a_blob_whose_file_went() {
	let mut world = World::new("transfer-a-backup-lost");
	let blob = world.blob(4_000);
	assert!(world.upload(&blob.0, blob.1, true));
	std::fs::remove_file(world.file(&blob.1)).expect("deletes");
	let copy = folder("transfer-a-backup-lost-copy");
	let backup = world.store.backup(&copy).expect("copies");
	assert_eq!((backup.files, backup.went), (0, 1));
	world.store = mailboxes(&copy, Settings::default(), &world.clock).expect("opens");
	assert_eq!(world.wanted(), vec![blob.1]);
	world.assert_counted();
}

#[test]
fn a_backup_or_an_export_needs_an_empty_folder() {
	let world = World::new("transfer-an-empty-folder");
	let copy = folder("transfer-an-empty-folder-copy");
	std::fs::write(copy.join("notes.txt"), "mine").expect("writes");
	assert!(matches!(
		world.store.backup(&copy),
		Err(TransferError::NotEmpty(_))
	));
	assert!(matches!(
		world.store.export(world.mailbox, &copy),
		Err(TransferError::NotEmpty(_))
	));
	assert_eq!(
		std::fs::read_to_string(copy.join("notes.txt")).expect("reads"),
		"mine"
	);
	// A mailbox that the relay does not keep leaves the folder as it was.
	let other = folder("transfer-an-empty-folder-other");
	let unknown = nibkeep_base::MailboxId::from_bytes([9; 16]);
	assert!(matches!(
		world.store.export(unknown, &other),
		Err(TransferError::NotKept(id)) if id == unknown
	));
	assert_eq!(std::fs::read_dir(&other).expect("reads").count(), 0);
}

/// A new device becomes an owner device of the world's mailbox by the recovery code given,
/// which the mailbox then keeps.
fn recovered_by_a_code(world: &mut World) -> nibkeep_crypto::KeyId {
	let code = nibkeep_crypto::KeyId::from_bytes([8; 32]);
	let copy = nibkeep_sync::mailbox::RecoveryCopy {
		keys: vec![code],
		file: b"file".to_vec(),
	};
	let owner = world.caller();
	let mut new = owner;
	new.key = world.rng.signing_key().short_key();
	world
		.store
		.set_recovery(&owner, Some(&copy))
		.expect("sets")
		.expect("takes");
	world
		.store
		.recover(&new, &code)
		.expect("asks")
		.expect("takes");
	code
}

#[test]
fn a_mailbox_moves_to_another_relay_with_its_rows_and_blobs() {
	let mut world = World::new("transfer-a-mailbox-moves");
	let [moved, in_folder, part] = world.fill();
	// Its plan goes with it, and what it used stays the relay's.
	let plan = Plan {
		storage: Some(3 << 30),
		forwards: false,
		ends: Some(world.clock.now() + 400 * 86_400_000),
	};
	assert!(world.store.set_plan(world.mailbox, &plan).expect("sets"));
	assert_ne!(
		world.store.usage(Some(world.mailbox), 0).expect("reads"),
		[]
	);
	let before = world.summary();
	assert_eq!(before.plan, plan);
	// So do its owner devices at their ages, the recovery file, and who used a code.
	let code = recovered_by_a_code(&mut world);
	let owner = world.caller();
	let state = |store: &mut MailboxStore| {
		let access = store.access(&owner).expect("reads").expect("may use");
		let state = store.state(&owner, &access).expect("reads");
		(state.owners, state.leaving, state.recovery, state.logs)
	};
	let kept = state(&mut world.store);
	let before = MailboxSummary {
		owners: 2,
		..before
	};
	let export = folder("transfer-a-mailbox-moves-export");
	let exported = world.store.export(world.mailbox, &export).expect("exports");
	assert_eq!(
		exported,
		Exported {
			logs: 1,
			blobs: 3,
			bytes: 120_000,
			lost: 0
		}
	);
	// Another relay, which keeps a mailbox of its own, whose log took the first row.
	let mut other = World::new("transfer-a-mailbox-moves-to");
	let own = other.blob(500);
	assert!(other.upload(&own.0, own.1, true));
	let imported = other.store.import(&export).expect("imports");
	assert_eq!(imported.mailbox, world.mailbox);
	assert_eq!(
		(
			imported.logs,
			imported.blobs,
			imported.bytes,
			imported.dropped
		),
		(1, 3, 120_000, 0)
	);
	let caller = world.caller();
	assert_eq!(summary(&other.store, &caller), before);
	assert_eq!(state(&mut other.store), kept);
	assert_eq!(other.store.find(&code).expect("looks").len(), 1);
	assert_eq!(
		other.store.usage(Some(world.mailbox), 0).expect("reads"),
		[]
	);
	for (bytes, sealed) in [&moved, &in_folder] {
		assert_eq!(
			download(&other.store, &caller, &world, sealed).expect("reads"),
			Some(bytes.clone())
		);
	}
	assert_eq!(
		takes_from(&other.store, &caller, &world, part.1),
		Some(20_000)
	);
	assert_eq!(other.download(&own.1).expect("reads"), Some(own.0));
	other.assert_counted();
	// Its whole blobs go to the other relay's bucket.
	let moved_there = other.store.move_to_bucket(&|| false).expect("moves");
	assert_eq!(moved_there.blobs, 3);
	other.deleted_all();
	// Its owner device opens it there with its token, as on the relay it left.
	let mut store = other.store.clone();
	assert!(store.open(&world.token, &caller).expect("opens"));
	// The operator of the relay it left deletes it there: no token opens it again.
	assert!(world.store.delete_mailbox(world.mailbox).expect("deletes"));
	assert!(!world.store.delete_mailbox(world.mailbox).expect("deletes"));
	assert_eq!(world.store.mailboxes().expect("lists"), Vec::new());
	assert!(!world.file(&in_folder.1).exists());
	world.deleted_all();
	assert_eq!(world.bucket.objects().len(), 0);
	assert!(!world.store.open(&world.token, &caller).expect("opens"));
	// Neither relay takes it again.
	assert!(matches!(
		other.store.import(&export),
		Err(TransferError::Kept(id)) if id == world.mailbox
	));
	assert!(matches!(
		world.store.import(&export),
		Err(TransferError::Closed(id)) if id == world.mailbox
	));
}

#[test]
fn an_import_drops_a_blob_whose_bytes_are_wrong_or_missing() {
	let mut world = World::new("transfer-wrong-bytes");
	let [moved, in_folder, part] = world.fill();
	let export = folder("transfer-wrong-bytes-export");
	world.store.export(world.mailbox, &export).expect("exports");
	let path = |sealed: &Hash| {
		export
			.join("blobs")
			.join(hex(world.space.as_bytes()))
			.join(hex(&nibkeep_base::cbor::to_vec(sealed)))
	};
	std::fs::write(path(&moved.1), vec![0; 70_000]).expect("writes");
	std::fs::remove_file(path(&part.1)).expect("deletes");
	let other = World::new("transfer-wrong-bytes-to");
	let imported = other.store.import(&export).expect("imports");
	assert_eq!((imported.blobs, imported.dropped), (1, 2));
	let caller = world.caller();
	assert_eq!(
		download(&other.store, &caller, &world, &moved.1).expect("reads"),
		None
	);
	assert_eq!(
		download(&other.store, &caller, &world, &in_folder.1).expect("reads"),
		Some(in_folder.0)
	);
	let mut store = other.store.clone();
	let wanted: BTreeSet<Hash> = store
		.wanted_blobs(&caller, world.space, &BTreeSet::new(), 10)
		.expect("lists")
		.into_iter()
		.collect();
	assert_eq!(wanted, BTreeSet::from([moved.1, part.1]));
	other.assert_counted();
}

#[test]
fn an_export_leaves_out_a_blob_whose_bytes_were_lost() {
	let mut world = World::new("transfer-lost-bytes");
	let [moved, in_folder, _] = world.fill();
	let key = world.bucket.objects().into_keys().next().expect("one");
	world
		.bucket
		.client()
		.expect("a client")
		.delete(&key)
		.expect("deletes");
	let export = folder("transfer-lost-bytes-export");
	let exported = world.store.export(world.mailbox, &export).expect("exports");
	assert_eq!((exported.blobs, exported.lost), (2, 1));
	// The relay that exports drops nothing as an export reads, as it may have been given a
	// wrong bucket; it drops the blob as it reads it itself.
	assert!(!world.wanted().contains(&moved.1));
	assert_eq!(world.download(&moved.1).expect("reads"), None);
	assert!(world.wanted().contains(&moved.1));
	world.assert_counted();
	let other = World::new("transfer-lost-bytes-to");
	let imported = other.store.import(&export).expect("imports");
	assert_eq!((imported.blobs, imported.dropped), (2, 0));
	let caller = world.caller();
	assert_eq!(
		download(&other.store, &caller, &world, &in_folder.1).expect("reads"),
		Some(in_folder.0)
	);
	other.assert_counted();
}

#[test]
fn an_export_of_the_version_before_is_taken() {
	let mut world = World::new("transfer-version-6");
	let [(bytes, sealed), _, _] = world.fill();
	let export = folder("transfer-version-6-export");
	world.store.export(world.mailbox, &export).expect("exports");
	// As a relay of before wrote it.
	let db = rusqlite::Connection::open(export.join(EXPORT)).expect("opens");
	db.execute_batch(
		"DROP INDEX IF EXISTS blobs_checked; ALTER TABLE blobs DROP COLUMN checked;
		DROP TABLE IF EXISTS damaged; DROP TABLE IF EXISTS marked; PRAGMA user_version = 6;",
	)
	.expect("writes");
	drop(db);
	let mut other = World::new("transfer-version-6-to");
	let imported = other.store.import(&export).expect("imports");
	assert_eq!((imported.blobs, imported.dropped), (3, 0));
	let caller = world.caller();
	let took = download(&other.store, &caller, &world, &sealed).expect("reads");
	assert_eq!(took, Some(bytes));
	// The import read the one that it keeps for good in full.
	let inventory = other
		.store
		.inventory(&caller, world.space, None)
		.expect("lists");
	assert_eq!(inventory.blobs, [(sealed, other.clock.now())]);
}

#[test]
fn an_import_refuses_what_is_no_export_of_this_version() {
	let mut world = World::new("transfer-refusals");
	world.fill();
	let other = World::new("transfer-refusals-to");
	let empty = folder("transfer-refusals-empty");
	assert!(matches!(
		other.store.import(&empty),
		Err(TransferError::NotAnExport(_))
	));
	let unrelated = folder("transfer-refusals-unrelated");
	rusqlite::Connection::open(unrelated.join(EXPORT))
		.expect("opens")
		.execute("CREATE TABLE notes (text TEXT)", [])
		.expect("writes");
	assert!(matches!(
		other.store.import(&unrelated),
		Err(TransferError::NotAnExport(_))
	));
	let export = folder("transfer-refusals-export");
	world.store.export(world.mailbox, &export).expect("exports");
	let db = rusqlite::Connection::open(export.join(EXPORT)).expect("opens");
	db.pragma_update(None, "user_version", 1).expect("writes");
	drop(db);
	assert!(matches!(
		other.store.import(&export),
		Err(TransferError::Version(1))
	));
	// It took nothing.
	assert_eq!(other.store.mailboxes().expect("lists").len(), 1);
}
