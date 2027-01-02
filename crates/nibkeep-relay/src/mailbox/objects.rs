//! Whole blobs in a bucket with an S3 interface: the mover that takes them there from the
//! folder, the deletes of the objects that no blob names any more, and their reads.
//!
//! A blob comes to the folder, part after part, as before. Once it is whole and checked, the
//! mover uploads it to an object of a random key, and then, in one transaction, the database
//! names the object and the folder's file goes. So no device waits for the bucket, and a cut
//! upload loses nothing. An object that the mover writes is first named in `objects_out`,
//! the objects to delete, as is the object of any blob that goes: so the bucket holds no
//! object for good that no row names.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io::{self, Read as _};
use std::sync::{Mutex, OnceLock, PoisonError};

use nibkeep_base::{Hash, Hasher};
use nibkeep_sync::BlobBytes;
use rusqlite::{Connection, OptionalExtension as _, params};

use super::blobs::Claim;
use super::headers::decoded;
use super::{DAY, Hide, MailboxError, MailboxStore, add_used, hex, hidden, hidden_all, space_id};
use crate::bucket::{Bucket, BucketError};

/// A minute, in milliseconds.
const MINUTE: u64 = 60_000;

/// How long an object that the mover writes may go without a write before it is taken for
/// one that a mover left, as when the relay stopped, and deleted.
const STALE: u64 = 60 * MINUTE;

/// How many times a part of an upload is sent before the upload fails.
const PART_TRIES: u32 = 3;

/// How many rows a pass reads at once.
pub(super) const BATCH: usize = 64;

/// The blobs whose move failed, by their log's row and sealed hash: how many times in a row,
/// and when the mover tries them again.
pub(super) type Failed = HashMap<(i64, Vec<u8>), (u32, u64)>;

/// The bucket of a relay's mailboxes, and the blobs whose move failed.
#[derive(Default)]
pub(super) struct State {
	bucket: OnceLock<Bucket>,
	failed: Mutex<Failed>,
}

/// What the database names in the bucket.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Objects {
	/// The blobs whose bytes are in the bucket.
	pub blobs: u64,
	/// The whole blobs that wait in the folder for the mover.
	pub waiting: u64,
	/// The objects to delete there, but those that the mover is writing.
	pub to_delete: u64,
}

/// Keys of objects in the bucket.
#[cfg(feature = "testing")]
pub type Names = std::collections::BTreeSet<String>;

/// What a pass of the mover did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Moved {
	/// The blobs that went to the bucket.
	pub blobs: usize,
	/// Their bytes.
	pub bytes: u64,
	/// The blobs whose file was lost or held other bytes, which the mailboxes dropped, so that
	/// they ask for them again.
	pub dropped: usize,
}

/// What a pass of deletes did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Deleted {
	/// The objects deleted from the bucket.
	pub objects: usize,
	/// The objects still to delete, as the bucket failed or the pass stopped.
	pub left: usize,
}

/// The wait before a failed move or delete is tried again: a minute, doubled at each failure
/// in a row, up to a day.
fn backoff(tries: u32) -> u64 {
	MINUTE.saturating_mul(1 << tries.min(11)).min(DAY)
}

/// The key of an object in the bucket that names no mailbox, space or blob: 16 random bytes.
fn new_key() -> Result<String, MailboxError> {
	let mut bytes = [0; 16];
	getrandom::fill(&mut bytes).map_err(io::Error::other)?;
	Ok(hex(&bytes))
}

/// The object that holds a whole blob's bytes, if the bucket does.
pub(super) fn object_of(
	db: &Connection,
	log: i64,
	sealed: &[u8],
) -> rusqlite::Result<Option<String>> {
	db.prepare_cached("SELECT object FROM in_bucket WHERE log = ?1 AND sealed = ?2")?
		.query_row(params![log, sealed], |row| row.get(0))
		.optional()
}

/// A whole blob that waits for the mover, or for the check: its log's row, sealed hash,
/// mailbox, space and size.
pub(super) struct Waiting {
	pub(super) log: i64,
	pub(super) sealed: Vec<u8>,
	pub(super) mailbox: Vec<u8>,
	pub(super) space: Vec<u8>,
	pub(super) size: u64,
}

impl MailboxStore {
	/// Keeps the mailboxes' whole blobs in `bucket` from now on: [`MailboxStore::move_to_bucket`]
	/// takes them there, and reads take them from there.
	///
	/// # Errors
	///
	/// Returns [`BucketError::Given`] if the mailboxes were given a bucket before.
	pub fn use_bucket(&self, bucket: Bucket) -> Result<(), MailboxError> {
		self.shared
			.objects
			.bucket
			.set(bucket)
			.map_err(|_| BucketError::Given.into())
	}

	/// The bucket of the mailboxes, if they were given one.
	#[must_use]
	pub fn bucket(&self) -> Option<&Bucket> {
		self.shared.objects.bucket.get()
	}

	fn given_bucket(&self) -> Result<&Bucket, MailboxError> {
		self.bucket()
			.ok_or(MailboxError::Bucket(BucketError::NotGiven))
	}

	/// What the database names in a bucket, whether the mailboxes were given one or not: a
	/// relay that holds blobs in a bucket cannot serve them without it.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be read.
	pub fn objects(&self) -> Result<Objects, MailboxError> {
		self.read(|db| {
			Ok(db.query_row(
				"SELECT (SELECT COUNT(*) FROM in_bucket),
					(SELECT COUNT(*) FROM blobs AS b WHERE b.whole = 1 AND NOT EXISTS
						(SELECT 1 FROM in_bucket AS i WHERE i.log = b.log AND i.sealed = b.sealed)),
					(SELECT COUNT(*) FROM objects_out WHERE writing IS NULL)",
				[],
				|row| {
					Ok(Objects {
						blobs: row.get(0)?,
						waiting: row.get(1)?,
						to_delete: row.get(2)?,
					})
				},
			)?)
		})
	}

	/// Moves the whole blobs of the folder to the bucket, the oldest first, until none is
	/// left or `stop` says so; a blob whose move failed waits a minute, then longer, before
	/// it is tried again. It ends at the first failure, as the bucket may be down; a blob's
	/// failure does not hold the others up for long.
	///
	/// # Errors
	///
	/// Returns an error if the mailboxes have no bucket, the database fails, or the bucket
	/// fails a move. What was moved before stays moved.
	pub fn move_to_bucket(&self, stop: &dyn Fn() -> bool) -> Result<Moved, MailboxError> {
		let bucket = self.given_bucket()?;
		let mut moved = Moved::default();
		loop {
			let now = self.time();
			let waiting = self.waiting(now)?;
			if waiting.is_empty() {
				return Ok(moved);
			}
			// A pass that moved nothing ends it: the blobs left are written by connections.
			let before = moved;
			for blob in waiting {
				if stop() {
					return Ok(moved);
				}
				let key = (blob.log, blob.sealed.clone());
				match self.move_one(bucket, &blob, stop) {
					Ok(Some(true)) => {
						self.failed().remove(&key);
						moved.blobs += 1;
						moved.bytes += blob.size;
					}
					Ok(Some(false)) => {
						self.failed().remove(&key);
						moved.dropped += 1;
					}
					Ok(None) => {}
					Err(error) => {
						let mut failed = self.failed();
						let tries = failed.get(&key).map_or(0, |(tries, _)| *tries) + 1;
						failed.insert(key, (tries, now.saturating_add(backoff(tries - 1))));
						return Err(error);
					}
				}
			}
			if moved == before {
				return Ok(moved);
			}
		}
	}

	/// Whether the bucket holds an object that the database names, if it names any, of the first
	/// and the last few: a bucket given by a wrong URL, bucket or prefix holds none, and reads
	/// from it would drop every blob as lost, while one that lost an object holds others. An
	/// object's key is random, so one of it is the relay's, whatever its size.
	///
	/// # Errors
	///
	/// Returns an error if the mailboxes have no bucket, the database fails, or the bucket
	/// does not answer.
	pub fn bucket_holds_its_objects(&self) -> Result<bool, MailboxError> {
		self.bucket_holds_others_than(None)
	}

	/// Whether the bucket holds an object that the database names, as
	/// [`Self::bucket_holds_its_objects`] says, other than `missing`, if it names any other.
	fn bucket_holds_others_than(&self, missing: Option<&str>) -> Result<bool, MailboxError> {
		let bucket = self.given_bucket()?;
		let named: BTreeSet<String> = self.read(|db| {
			let mut named = BTreeSet::new();
			for order in ["", "ORDER BY log DESC, sealed DESC"] {
				let query =
					format!("SELECT object FROM in_bucket WHERE object IS NOT ?1 {order} LIMIT 8");
				let mut query = db.prepare(&query)?;
				for object in query.query_map([missing], |row| row.get(0))? {
					named.insert(object?);
				}
			}
			Ok(named)
		})?;
		if named.is_empty() {
			return Ok(true);
		}
		let mut failed = None;
		for object in named {
			match bucket.head(&object) {
				Ok(Some(_)) => return Ok(true),
				Ok(None) => {}
				// It may refuse one object alone, as one that it lost a part of.
				Err(error @ BucketError::Refused { .. }) => failed = Some(error),
				Err(error) => return Err(error.into()),
			}
		}
		failed.map_or(Ok(false), |error| Err(error.into()))
	}

	/// Whether the disk of the folder of the blobs works, by a file that this makes, stores and
	/// deletes there: the system may answer from its memory what was there before.
	pub(super) fn disk_works(&self) -> io::Result<()> {
		let trial = self.shared.folder.join(super::BLOBS).join("trial");
		super::private_file(&trial)?;
		(fs::OpenOptions::new().write(true).open(&trial)).and_then(|file| file.sync_all())?;
		fs::remove_file(&trial)
	}

	/// Whether the folder of the blobs is the one that holds them, by its file [`PRESENT`]. That
	/// is made in a folder that was never marked: of a new relay, or of one that kept mailboxes
	/// before the mark, if it holds any of the files that are looked for there: the first and
	/// the last 8 of those that came before it, which no check has read.
	pub(super) fn files_are_there(&self) -> Result<bool, MailboxError> {
		let folder = self.shared.folder.join(super::BLOBS);
		let present = folder.join(super::PRESENT);
		let there = fs::exists(&present)?;
		let (marked, named) = self.read(|db| {
			let marked: bool =
				db.query_row("SELECT EXISTS (SELECT 1 FROM marked)", [], |row| row.get(0))?;
			let mut named: Vec<(Vec<u8>, Vec<u8>, Vec<u8>)> = Vec::new();
			if !marked && !there {
				for order in ["", "ORDER BY b.log DESC, b.sealed DESC"] {
					let mut query = db.prepare(&format!(
						"SELECT l.mailbox, l.log, b.sealed FROM blobs AS b
							JOIN logs AS l ON l.id = b.log
						WHERE b.whole = 1 AND b.checked = 0 AND NOT EXISTS (SELECT 1 FROM in_bucket AS i
							WHERE i.log = b.log AND i.sealed = b.sealed)
						{order} LIMIT 8"
					))?;
					let rows =
						query.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
					for row in rows {
						named.push(row?);
					}
				}
			}
			Ok((marked, named))
		})?;
		if marked {
			return Ok(there);
		}
		if !there {
			let found = (named.iter())
				.any(|(mailbox, log, sealed)| self.blob_path(mailbox, log, sealed).is_file());
			if !found && !named.is_empty() {
				return Ok(false);
			}
			super::private_file(&present)?;
			// Stored before the database says that it is there.
			fs::OpenOptions::new()
				.write(true)
				.open(&present)?
				.sync_all()?;
			#[cfg(unix)]
			fs::File::open(&folder)?.sync_all()?;
		}
		let now = self.time();
		self.write(|db, _| {
			db.execute("INSERT INTO marked (at) VALUES (?1)", [now])?;
			Ok(())
		})?;
		Ok(true)
	}

	fn failed(&self) -> std::sync::MutexGuard<'_, Failed> {
		self.shared
			.objects
			.failed
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
	}

	/// The whole blobs that wait for the mover, but those whose move failed a short while ago.
	fn waiting(&self, now: u64) -> Result<Vec<Waiting>, MailboxError> {
		let failed = self.failed().clone();
		self.read(|db| {
			let mut query = db.prepare_cached(
				"SELECT b.log, b.sealed, l.mailbox, l.log, b.size FROM blobs AS b
				JOIN logs AS l ON l.id = b.log
				WHERE b.whole = 1 AND NOT EXISTS
					(SELECT 1 FROM in_bucket AS i WHERE i.log = b.log AND i.sealed = b.sealed)
				ORDER BY b.came, b.log, b.sealed",
			)?;
			let rows = query.query_map([], |row| {
				Ok(Waiting {
					log: row.get(0)?,
					sealed: row.get(1)?,
					mailbox: row.get(2)?,
					space: row.get(3)?,
					size: row.get(4)?,
				})
			})?;
			let mut waiting = Vec::new();
			for blob in rows {
				let blob = blob?;
				if failed
					.get(&(blob.log, blob.sealed.clone()))
					.is_some_and(|(_, next)| *next > now)
				{
					continue;
				}
				waiting.push(blob);
				if waiting.len() == BATCH {
					break;
				}
			}
			Ok(waiting)
		})
	}

	/// Moves one blob: `Some(true)` once the bucket holds it, `Some(false)` if its file was lost
	/// or held other bytes, so that the mailbox dropped it, and `None` if it went meanwhile
	/// or a connection writes it.
	fn move_one(
		&self,
		bucket: &Bucket,
		blob: &Waiting,
		stop: &dyn Fn() -> bool,
	) -> Result<Option<bool>, MailboxError> {
		// No connection writes the blob anew while it moves.
		let Some(_claim) = Claim::take(&self.shared.writing, (blob.log, blob.sealed.clone()))
		else {
			return Ok(None);
		};
		let key = new_key()?;
		let begun = self.write(|db, _| {
			if !whole_on_disk(db, blob.log, &blob.sealed)? {
				return Ok(false);
			}
			db.prepare_cached("INSERT INTO objects_out (object, writing) VALUES (?1, ?2)")?
				.execute(params![key, self.time()])?;
			Ok(true)
		})?;
		if !begun {
			return Ok(None);
		}
		let path = self.blob_path(&blob.mailbox, &blob.space, &blob.sealed);
		let sealed: Hash = decoded(&blob.sealed)?;
		let uploaded = match fs::File::open(&path) {
			Ok(file) => self.upload(bucket, &key, file, blob.size, stop),
			Err(error) if error.kind() == io::ErrorKind::NotFound && self.files_are_there()? => {
				Ok(Upload::Lost)
			}
			Err(error) => Err(error.into()),
		};
		let uploaded = match uploaded {
			Ok(Upload::Done(hash)) if hash == (sealed, blob.size) => match bucket.head(&key) {
				Ok(Some(size)) if size == blob.size => Upload::Done(hash),
				Ok(_) => {
					self.let_object_go(&key)?;
					return Err(BucketError::Answer(
						"an object without the size it was given".to_owned(),
					)
					.into());
				}
				Err(error) => {
					self.let_object_go(&key)?;
					return Err(error.into());
				}
			},
			Ok(Upload::Done(_)) => Upload::Lost,
			Ok(other) => other,
			Err(error) => {
				self.let_object_go(&key)?;
				return Err(error);
			}
		};
		match uploaded {
			Upload::Done(_) => self.write(|db, work| {
				let named = whole_on_disk(db, blob.log, &blob.sealed)?;
				if named {
					db.prepare_cached(
						"INSERT INTO in_bucket (log, sealed, object) VALUES (?1, ?2, ?3)",
					)?
					.execute(params![blob.log, blob.sealed, key])?;
					db.prepare_cached("DELETE FROM objects_out WHERE object = ?1")?
						.execute([&key])?;
					work.files.push(path.clone());
				} else {
					let_go(db, &key)?;
				}
				Ok(named.then_some(true))
			}),
			Upload::Stopped => {
				self.let_object_go(&key)?;
				Ok(None)
			}
			Upload::Lost => {
				self.let_object_go(&key)?;
				let dropped = self.drop_lost(blob, None)?;
				Ok(dropped.then_some(false))
			}
		}
	}

	/// Uploads `size` bytes of `file` to `key`, by one request or in parts: their hash and
	/// length once done.
	fn upload(
		&self,
		bucket: &Bucket,
		key: &str,
		mut file: fs::File,
		size: u64,
		stop: &dyn Fn() -> bool,
	) -> Result<Upload, MailboxError> {
		let mut hasher = Hasher::new();
		let Some(part) = bucket.parts_of(size) else {
			let mut bytes = Vec::new();
			(&mut file).take(size).read_to_end(&mut bytes)?;
			if bytes.len() as u64 != size {
				return Ok(Upload::Lost);
			}
			hasher.update(&bytes);
			let hash = (hasher.finalize(), size);
			bucket.put(key, bytes)?;
			return Ok(Upload::Done(hash));
		};
		let upload = bucket.start_upload(key)?;
		self.write(|db, _| {
			db.prepare_cached("UPDATE objects_out SET upload = ?2 WHERE object = ?1")?
				.execute(params![key, upload])?;
			Ok(())
		})?;
		let mut etags = Vec::new();
		let mut sent: u64 = 0;
		while sent < size {
			if stop() {
				return Ok(Upload::Stopped);
			}
			let mut bytes = Vec::new();
			(&mut file)
				.take(part.min(size - sent))
				.read_to_end(&mut bytes)?;
			if bytes.is_empty() {
				return Ok(Upload::Lost);
			}
			hasher.update(&bytes);
			sent += bytes.len() as u64;
			let number = u32::try_from(etags.len() + 1).unwrap_or(u32::MAX);
			let mut tries = 0;
			let etag = loop {
				match bucket.upload_part(key, &upload, number, bytes.clone()) {
					Ok(etag) => break etag,
					Err(error) => {
						tries += 1;
						if tries == PART_TRIES || error.refuses_the_keys() {
							return Err(error.into());
						}
					}
				}
			};
			etags.push(etag);
			self.write(|db, _| {
				db.prepare_cached("UPDATE objects_out SET writing = ?2 WHERE object = ?1")?
					.execute(params![key, self.time()])?;
				Ok(())
			})?;
		}
		bucket.finish_upload(key, &upload, &etags)?;
		self.write(|db, _| {
			db.prepare_cached("UPDATE objects_out SET upload = NULL WHERE object = ?1")?
				.execute([key])?;
			Ok(())
		})?;
		Ok(Upload::Done((hasher.finalize(), sent)))
	}

	/// Leaves an object that the mover wrote to be deleted.
	fn let_object_go(&self, key: &str) -> Result<(), MailboxError> {
		self.write(|db, _| Ok(let_go(db, key)?))
	}

	/// Drops a whole blob whose bytes were lost, in the folder or the bucket, if it is still
	/// where they were sought: at `object`, or in the folder for `None`. The mailbox then asks
	/// replicas for it again, and tells of the damage for 4 weeks if it was a kept file.
	/// Whether it dropped it.
	pub(super) fn drop_lost(
		&self,
		blob: &Waiting,
		object: Option<&str>,
	) -> Result<bool, MailboxError> {
		self.write(|db, work| {
			let (whole, kept): (bool, bool) = db
				.prepare_cached("SELECT whole, kept FROM blobs WHERE log = ?1 AND sealed = ?2")?
				.query_row(params![blob.log, blob.sealed], |row| {
					Ok((row.get(0)?, row.get(1)?))
				})
				.optional()?
				.unwrap_or_default();
			if !whole || object_of(db, blob.log, &blob.sealed)?.as_deref() != object {
				return Ok(false);
			}
			let space = space_id(&blob.space)?;
			let counted = !hidden_all(db, &blob.mailbox, space)?
				&& !hidden(db, &blob.mailbox, space, Hide::Blob, &blob.sealed)?;
			let freed = super::blobs::delete(
				self,
				db,
				work,
				&blob.mailbox,
				&blob.space,
				blob.log,
				&blob.sealed,
			)?;
			if counted {
				add_used(db, &blob.mailbox, -freed)?;
			}
			if kept {
				super::copies::note_damage(db, blob.log, &blob.sealed, self.time())?;
			}
			Ok(true)
		})
	}

	/// Deletes the objects that no blob names from the bucket, but those that a mover writes,
	/// until none is left or `stop` says so. It ends at the first failure, as the bucket may
	/// be down; the object waits a minute, then longer, before it is tried again.
	///
	/// # Errors
	///
	/// Returns an error if the mailboxes have no bucket or the database fails. A failure of
	/// the bucket is no error: the objects are left to delete.
	pub fn delete_from_bucket(&self, stop: &dyn Fn() -> bool) -> Result<Deleted, MailboxError> {
		let bucket = self.given_bucket()?;
		let mut deleted = Deleted::default();
		loop {
			let now = self.time();
			let due: Vec<(String, Option<String>, u32)> = self.read(|db| {
				let mut query = db.prepare_cached(
					"SELECT object, upload, tries FROM objects_out
					WHERE next <= ?1 AND (writing IS NULL OR writing <= ?2)
					ORDER BY next, object LIMIT ?3",
				)?;
				let rows = query
					.query_map(params![now, now.saturating_sub(STALE), BATCH], |row| {
						Ok((row.get(0)?, row.get(1)?, row.get(2)?))
					})?;
				Ok(rows.collect::<Result<_, _>>()?)
			})?;
			if due.is_empty() || stop() {
				deleted.left = self.left_to_delete()?;
				return Ok(deleted);
			}
			for (object, upload, tries) in due {
				let done = match &upload {
					Some(upload) => bucket.abort_upload(&object, upload),
					None => Ok(()),
				}
				.and_then(|()| bucket.delete(&object));
				if done.is_err() {
					self.write(|db, _| {
						db.prepare_cached(
							"UPDATE objects_out SET tries = ?2, next = ?3, writing = NULL
							WHERE object = ?1",
						)?
						.execute(params![
							object,
							tries + 1,
							now.saturating_add(backoff(tries))
						])?;
						Ok(())
					})?;
					deleted.left = self.left_to_delete()?;
					return Ok(deleted);
				}
				self.write(|db, _| {
					db.prepare_cached("DELETE FROM objects_out WHERE object = ?1")?
						.execute([&object])?;
					Ok(())
				})?;
				deleted.objects += 1;
			}
		}
	}

	fn left_to_delete(&self) -> Result<usize, MailboxError> {
		self.read(|db| {
			Ok(db.query_row(
				"SELECT COUNT(*) FROM objects_out WHERE writing IS NULL",
				[],
				|row| row.get(0),
			)?)
		})
	}

	/// The keys of the objects that the database names: those of blobs, and those to delete,
	/// as tests compare them with what the bucket holds.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be read.
	#[cfg(feature = "testing")]
	pub fn named_objects(&self) -> Result<(Names, Names), MailboxError> {
		self.read(|db| {
			let names = |sql: &str| -> rusqlite::Result<Names> {
				let mut query = db.prepare(sql)?;
				let rows = query.query_map([], |row| row.get(0))?;
				rows.collect()
			};
			Ok((
				names("SELECT object FROM in_bucket")?,
				names("SELECT object FROM objects_out")?,
			))
		})
	}
}

/// What an upload to the bucket came to.
enum Upload {
	/// The bucket holds the bytes, of this hash and length.
	Done((Hash, u64)),
	/// The file was lost, or shorter than its blob.
	Lost,
	/// The mover stopped before the end.
	Stopped,
}

/// Whether a blob is whole and its bytes in the folder.
fn whole_on_disk(db: &Connection, log: i64, sealed: &[u8]) -> rusqlite::Result<bool> {
	db.prepare_cached(
		"SELECT EXISTS (SELECT 1 FROM blobs AS b WHERE b.log = ?1 AND b.sealed = ?2
			AND b.whole = 1 AND NOT EXISTS
			(SELECT 1 FROM in_bucket AS i WHERE i.log = b.log AND i.sealed = b.sealed))",
	)?
	.query_row(params![log, sealed], |row| row.get(0))
}

/// Leaves an object to delete at once.
fn let_go(db: &Connection, key: &str) -> rusqlite::Result<()> {
	db.prepare_cached("UPDATE objects_out SET writing = NULL, next = 0 WHERE object = ?1")?
		.execute([key])?;
	Ok(())
}

/// Where a whole blob's bytes are.
#[derive(Clone)]
pub(super) enum Place {
	/// In the folder.
	Folder,
	/// In the bucket, at this object.
	Bucket(String),
}

/// What [`read_from`] read.
pub(super) enum Read<'a> {
	/// The bytes from the offset on.
	Bytes(BlobBytes<'a>),
	/// They were lost, and the blob dropped, or it went meanwhile.
	Gone,
}

/// Reads a whole blob of `size` bytes from `offset` on, where `place` says it is; or, if its
/// file went meanwhile, where the database says it is now. A blob whose bytes were lost is
/// dropped, so that the mailbox asks for it again.
pub(super) fn read_from<'a>(
	store: &'a MailboxStore,
	blob: (&[u8], &[u8], i64),
	sealed: &[u8],
	size: u64,
	offset: u64,
	place: Place,
) -> Result<Read<'a>, MailboxError> {
	let offset = offset.min(size);
	read_or_keep(
		store,
		blob,
		sealed,
		size,
		(offset, size - offset),
		place,
		true,
	)
}

/// As [`read_from`], but only `length` bytes from `offset` on, which the blob has.
pub(super) fn read_range<'a>(
	store: &'a MailboxStore,
	blob: (&[u8], &[u8], i64),
	sealed: &[u8],
	size: u64,
	range: (u64, u64),
	place: Place,
) -> Result<Read<'a>, MailboxError> {
	read_or_keep(store, blob, sealed, size, range, place, true)
}

/// As [`read_from`], but a blob whose bytes are missing is dropped only if `heal` says so:
/// an export, which may have been given another bucket by mistake, drops nothing.
pub(super) fn read_or_keep<'a>(
	store: &'a MailboxStore,
	(mailbox, space, log): (&[u8], &[u8], i64),
	sealed: &[u8],
	size: u64,
	(offset, length): (u64, u64),
	place: Place,
	heal: bool,
) -> Result<Read<'a>, MailboxError> {
	let blob = Waiting {
		log,
		sealed: sealed.to_vec(),
		mailbox: mailbox.to_vec(),
		space: space.to_vec(),
		size,
	};
	let object = match place {
		Place::Bucket(object) => object,
		Place::Folder => {
			match fs::File::open(store.blob_path(mailbox, space, sealed)) {
				Ok(mut file) => {
					use std::io::Seek as _;
					file.seek(io::SeekFrom::Start(offset))?;
					return Ok(Read::Bytes(Box::new(file.take(length))));
				}
				Err(error) if error.kind() == io::ErrorKind::NotFound => {}
				Err(error) => return Err(error.into()),
			}
			// Moved to the bucket meanwhile, gone, or lost.
			let Some(object) = store.read(|db| Ok(object_of(db, log, sealed)?))? else {
				if heal && store.files_are_there()? {
					store.drop_lost(&blob, None)?;
				}
				return Ok(Read::Gone);
			};
			object
		}
	};
	let bucket = store.given_bucket()?;
	if let Some(reader) = bucket.read_from(&object, offset, length)? {
		Ok(Read::Bytes(Box::new(reader)))
	} else {
		if heal {
			// As one made anew, or whose service started without its disks.
			if !store.bucket_holds_others_than(Some(&object))? {
				return Err(BucketError::HoldsNone.into());
			}
			store.drop_lost(&blob, Some(&object))?;
		}
		Ok(Read::Gone)
	}
}

/// The whole bytes of a blob of a mailbox's log, wherever they are, for tests.
#[cfg(feature = "testing")]
pub(super) fn bytes(
	store: &MailboxStore,
	mailbox: nibkeep_base::MailboxId,
	log: nibkeep_base::SpaceId,
	sealed: &[u8],
) -> Result<Vec<u8>, MailboxError> {
	let found = store.read(|db| {
		let Some(row) = super::log_row(db, mailbox.as_bytes(), log)? else {
			return Ok(None);
		};
		let size: Option<u64> = db
			.prepare_cached("SELECT size FROM blobs WHERE log = ?1 AND sealed = ?2")?
			.query_row(params![row.id, sealed], |row| row.get(0))
			.optional()?;
		match size {
			Some(size) => Ok(Some((row.id, size, object_of(db, row.id, sealed)?))),
			None => Ok(None),
		}
	})?;
	let Some((row, size, object)) = found else {
		return Err(io::Error::from(io::ErrorKind::NotFound).into());
	};
	let place = object.map_or(Place::Folder, Place::Bucket);
	match read_from(
		store,
		(mailbox.as_bytes(), log.as_bytes(), row),
		sealed,
		size,
		0,
		place,
	)? {
		Read::Bytes(mut reader) => {
			let mut bytes = Vec::new();
			reader.read_to_end(&mut bytes)?;
			Ok(bytes)
		}
		Read::Gone => Err(io::Error::from(io::ErrorKind::NotFound).into()),
	}
}
