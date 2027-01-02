//! What makes a mailbox a copy that counts
//! ([Mailboxes, section 5](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/mailbox.md#5-what-a-mailbox-takes-and-keeps)):
//! the inventory of the files that it keeps for good, the proofs that it has them now, and
//! the check that reads each again every 4 weeks, as a disk loses bytes without a word.

use std::collections::{BTreeSet, HashMap};
use std::io::{self, Read as _};
use std::time::{Duration, Instant};

use nibkeep_base::{Hash, Hasher, SpaceId};
use nibkeep_sync::mailbox::{Caller, Inventory, MOST_IN_INVENTORY, Order};
use nibkeep_sync::{BlobBytes, Challenge};
use rusqlite::{Connection, params};

use super::blobs::Claim;
use super::headers::{bytes, decoded};
use super::objects::{self, Place, Read, Waiting};
use super::store::wait_days;
use crate::bucket::BucketError;

use super::{DAY, MailboxError, MailboxStore, PRESENT, hidden_all, log_row, orders, plans};

/// How long after the relay last read a kept file it reads it again.
const CHECK_EVERY: u64 = 28 * DAY;

/// How long the relay tells that it found a blob damaged, as a replica does of its own.
const DAMAGE_TOLD: u64 = 28 * DAY;

/// The wait before a blob that could not be read is read again: an hour, doubled at each
/// failure in a row, up to a day.
const UNREAD_WAIT: u64 = DAY / 24;

/// How many times a disk may fail to give a blob's bytes, with no read between that gave them,
/// before they are lost.
const DISK_FAILURES: u32 = 3;

/// How many of the kept files last read 4 weeks ago a check looks at in one go, as the mailboxes
/// wait for the database meanwhile.
const LOOKED_AT: usize = 1024;

/// How long the relay reads for the proofs of one request, after which it gives no more of them:
/// well within the time that a replica waits for the answer.
const PROVES_FOR: Duration = Duration::from_secs(60);

/// How many bytes the check reads before it rests.
const AT_ONCE: u64 = 4 << 20;

/// How many times as long as it read the check rests, so that it takes a fifth of what the
/// disk gives, and leaves the rest to the devices.
const RESTS: u32 = 4;

/// What a pass of [`MailboxStore::check_blobs`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Checked {
	/// The blobs that it read and found intact.
	pub intact: usize,
	/// The bytes that it read.
	pub bytes: u64,
	/// The blobs whose bytes it found damaged or lost, which the mailboxes dropped, so that
	/// they ask for them again.
	pub damaged: usize,
	/// The blobs that it could not read, which it tries again later.
	pub unread: usize,
	/// Why it read none of those in the folder, which it tries again at the next pass, if so: the
	/// folder is not the one that holds them, as where its volume is not mounted.
	pub folder: Option<String>,
	/// Why it read none of those that the bucket holds, or no more of them, which it tries again
	/// at the next pass, if so: the bucket does not answer, or holds none of the objects that it
	/// is to hold.
	pub bucket: Option<String>,
}

/// A blob that the check could not read, which it leaves for later.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Later {
	/// How many times in a row it was not read, for whatever reason.
	tries: u32,
	/// How many of them as its disk failed to give its bytes.
	disk: u32,
	/// When it is read again.
	next: u64,
}

impl Later {
	/// Leaves the blob for a later check once more, `by_disk` if its disk failed to give its
	/// bytes; after longer each time, and a day at most.
	fn again(&mut self, now: u64, by_disk: bool) {
		let wait = UNREAD_WAIT.saturating_mul(1 << self.tries.min(5)).min(DAY);
		self.tries = self.tries.saturating_add(1);
		self.disk += u32::from(by_disk);
		self.next = now.saturating_add(wait);
	}
}

/// Those blobs, by the row of their log and their sealed hash.
pub(super) type Unreadable = HashMap<(i64, Vec<u8>), Later>;

/// Where a pass of the check is among the files that it is to read: when the last one that it
/// looked at was last read, with the row of its log and its sealed hash.
type At = (u64, i64, Vec<u8>);

/// A kept file to check, with its object in the bucket if it is there.
type Due = (Waiting, Option<String>);

/// The kept files of a log that count as copies, read at one moment.
struct Counted<'a> {
	db: &'a Connection,
	mailbox: &'a [u8],
	space: SpaceId,
	log: i64,
	/// The blobs that an open or stopped order is to release.
	released: BTreeSet<Hash>,
}

/// What makes a blob of the log `?1` one that counts: kept and whole, with a wrapped key, and
/// not hidden by an order, nor its key. `?2` is the mailbox, and `?3` the space's ID.
const COUNTS: &str = "b.log = ?1 AND b.whole = 1 AND b.kept = 1
	AND NOT EXISTS (SELECT 1 FROM hidden AS h WHERE h.mailbox = ?2 AND h.log = ?3
		AND h.kind = 4 AND h.id = b.sealed)
	AND EXISTS (SELECT 1 FROM blob_keys AS k WHERE k.log = b.log AND k.sealed = b.sealed
		AND NOT EXISTS (SELECT 1 FROM hidden AS h WHERE h.mailbox = ?2 AND h.log = ?3
			AND h.kind = 6 AND h.id = k.item))";

impl<'a> Counted<'a> {
	/// The log's, or `None` where the mailbox counts none: it does not hold the log, an order
	/// hides all of it, or its plan ended or keeps nothing.
	fn of(
		db: &'a Connection,
		mailbox: &'a [u8],
		space: SpaceId,
		now: u64,
	) -> rusqlite::Result<Option<Self>> {
		let Some(row) = log_row(db, mailbox, space)? else {
			return Ok(None);
		};
		if hidden_all(db, mailbox, space)?
			|| !plans::plan(db, mailbox)?.is_some_and(|held| held.plan.takes(now))
		{
			return Ok(None);
		}
		let released = (orders::states(db, mailbox)?.into_iter())
			.filter_map(|state| match state.order {
				Order::Release { log, blobs } if log == space => Some(blobs),
				_ => None,
			})
			.flatten()
			.collect();
		Ok(Some(Self {
			db,
			mailbox,
			space,
			log: row.id,
			released,
		}))
	}

	/// At most `most` of them after `after`, sorted, each with when it was last read.
	fn listed(&self, after: Option<&Hash>, most: usize) -> rusqlite::Result<Vec<(Hash, u64)>> {
		let mut query = self.db.prepare_cached(&format!(
			"SELECT b.sealed, b.checked FROM blobs AS b
			WHERE {COUNTS} AND b.sealed > ?4 ORDER BY b.sealed"
		))?;
		let after = after.map_or_default(bytes);
		let mut rows = query.query(params![
			self.log,
			self.mailbox,
			self.space.as_bytes(),
			after
		])?;
		let mut listed = Vec::new();
		while listed.len() < most
			&& let Some(row) = rows.next()?
		{
			let sealed: Hash = decoded(&row.get::<_, Vec<u8>>(0)?)?;
			if !self.released.contains(&sealed) {
				listed.push((sealed, row.get(1)?));
			}
		}
		Ok(listed)
	}

	/// The size of one of them, and where its bytes are.
	fn place(&self, sealed: &Hash) -> rusqlite::Result<Option<(u64, Place)>> {
		if self.released.contains(sealed) {
			return Ok(None);
		}
		let key = bytes(sealed);
		let mut query = self.db.prepare_cached(&format!(
			"SELECT b.size FROM blobs AS b WHERE {COUNTS} AND b.sealed = ?4"
		))?;
		let mut rows = query.query(params![self.log, self.mailbox, self.space.as_bytes(), key])?;
		let Some(row) = rows.next()? else {
			return Ok(None);
		};
		let place = objects::object_of(self.db, self.log, &key)?;
		Ok(Some((
			row.get(0)?,
			place.map_or(Place::Folder, Place::Bucket),
		)))
	}

	/// How many of the log's blobs were found damaged, and how many of those the mailbox does
	/// not hold whole again, but those that it is to hold no more.
	fn damage(&self) -> rusqlite::Result<(u64, u64)> {
		self.db
			.prepare_cached(
				"SELECT COUNT(*), COUNT(*) FILTER (WHERE
					NOT EXISTS (SELECT 1 FROM blobs AS b
						WHERE b.log = d.log AND b.sealed = d.sealed AND b.whole = 1)
					AND EXISTS (SELECT 1 FROM blob_keys AS k
						WHERE k.log = d.log AND k.sealed = d.sealed)
					AND NOT EXISTS (SELECT 1 FROM hidden AS h WHERE h.mailbox = ?2
						AND h.log = ?3 AND h.kind = 4 AND h.id = d.sealed))
				FROM damaged AS d WHERE d.log = ?1",
			)?
			.query_row(
				params![self.log, self.mailbox, self.space.as_bytes()],
				|row| Ok((row.get(0)?, row.get(1)?)),
			)
	}
}

/// What the mailbox keeps of a log for good, as [`Mailboxes::inventory`] says.
///
/// [`Mailboxes::inventory`]: nibkeep_sync::mailbox::Mailboxes::inventory
pub(super) fn inventory(
	store: &MailboxStore,
	caller: &Caller,
	log: SpaceId,
	after: Option<&Hash>,
) -> Result<Inventory, MailboxError> {
	store.read(|db| {
		let mailbox = caller.mailbox.as_bytes();
		let Some(counted) = Counted::of(db, mailbox, log, store.time())? else {
			return Ok(Inventory::default());
		};
		// Without a wait time, an order would destroy them at once, unseen.
		if wait_days(db, mailbox, store.settings().wait)? == 0 {
			return Ok(Inventory::default());
		}
		let (damaged, unrepaired) = counted.damage()?;
		Ok(Inventory {
			damaged,
			unrepaired,
			blobs: counted.listed(after, MOST_IN_INVENTORY)?,
		})
	})
}

/// The answers to challenges, as [`Mailboxes::prove`] says. The database is not held while
/// the bytes are read.
///
/// [`Mailboxes::prove`]: nibkeep_sync::mailbox::Mailboxes::prove
pub(super) fn prove(
	store: &MailboxStore,
	caller: &Caller,
	log: SpaceId,
	challenges: &[Challenge],
) -> Result<Vec<Option<[u8; 32]>>, MailboxError> {
	let mailbox = caller.mailbox.as_bytes();
	let wait = store.settings().wait;
	let places = store.read(|db| {
		// Without a wait time, an order would destroy the blob at once, unseen.
		if wait_days(db, mailbox, wait)? == 0 {
			return Ok(None);
		}
		let Some(counted) = Counted::of(db, mailbox, log, store.time())? else {
			return Ok(None);
		};
		let places: Vec<Option<(u64, Place)>> = challenges
			.iter()
			.map(|challenge| {
				if challenge.plain {
					Ok(None)
				} else {
					counted.place(&challenge.sealed)
				}
			})
			.collect::<Result<_, _>>()?;
		Ok(Some((counted.log, places)))
	})?;
	let Some((row, places)) = places else {
		return Ok(vec![None; challenges.len()]);
	};
	let blob = (mailbox.as_slice(), log.as_bytes().as_slice(), row);
	let began = Instant::now();
	let mut bucket = true;
	let mut answers = Vec::with_capacity(challenges.len());
	for (challenge, place) in challenges.iter().zip(places) {
		answers.push(match place {
			// A bucket that does not answer takes long to say so, each time.
			Some((_, Place::Bucket(_))) if !bucket => None,
			Some((size, place)) if began.elapsed() < PROVES_FOR => {
				match answer(store, blob, challenge, size, &place) {
					Err(MailboxError::Bucket(_)) => {
						bucket = false;
						None
					}
					answered => answered?,
				}
			}
			_ => None,
		});
	}
	Ok(answers)
}

/// The answer to one challenge from a blob's bytes; `None` if a range ends past them, or they
/// went or do not read: a proof that fails keeps the asker's own copy, and no more. An error
/// where the database or the bucket fails.
fn answer(
	store: &MailboxStore,
	blob: (&[u8], &[u8], i64),
	challenge: &Challenge,
	size: u64,
	place: &Place,
) -> Result<Option<[u8; 32]>, MailboxError> {
	let fits = (challenge.ranges.iter())
		.all(|range| range.offset.saturating_add(u64::from(range.len)) <= size);
	if !fits {
		return Ok(None);
	}
	let key = bytes(&challenge.sealed);
	let mut failed = None;
	let answer = challenge.answer(|offset, out| {
		let length = out.len() as u64;
		match objects::read_range(store, blob, &key, size, (offset, length), place.clone()) {
			Ok(Read::Bytes(mut reader)) => reader.read_exact(out),
			Ok(Read::Gone) => Err(io::ErrorKind::NotFound.into()),
			// A file's failure is the blob's.
			Err(MailboxError::File(error)) => Err(error),
			Err(error) => {
				failed = Some(error);
				Err(io::ErrorKind::Other.into())
			}
		}
	});
	match failed {
		Some(error) => Err(error),
		None => Ok(answer.ok()),
	}
}

/// Notes that a kept file was lost or damaged, as the mailbox drops it.
pub(super) fn note_damage(
	db: &Connection,
	log: i64,
	sealed: &[u8],
	now: u64,
) -> rusqlite::Result<()> {
	db.prepare_cached("INSERT OR REPLACE INTO damaged (log, sealed, found) VALUES (?1, ?2, ?3)")?
		.execute(params![log, sealed, now])?;
	Ok(())
}

/// Forgets the damage found 4 weeks ago.
pub(super) fn forget(db: &Connection, now: u64) -> rusqlite::Result<()> {
	db.prepare_cached("DELETE FROM damaged WHERE found <= ?1")?
		.execute([now.saturating_sub(DAMAGE_TOLD)])?;
	Ok(())
}

/// What a read of a whole blob's bytes came to.
enum Found {
	/// Its bytes, of its hash.
	Intact,
	/// Other bytes, or fewer.
	Other,
	/// None: lost, and dropped as such, or it went meanwhile.
	Gone,
	/// Nothing, as the check stopped.
	Stopped,
}

/// Why a blob was not read.
enum Unread {
	/// Its disk failed to give its bytes.
	Disk,
	/// The bucket that holds it does not answer.
	Bucket(MailboxError),
	/// Something else failed, which says nothing of the bytes.
	Other(MailboxError),
}

/// Whether a file failed as its disk cannot give the bytes: EIO, or the file system's word that
/// it is damaged there, EBADMSG and EUCLEAN on Linux; on Windows, a CRC error, a failure of the
/// device, or a file that is corrupted.
fn disk_failed(error: &io::Error) -> bool {
	let codes: &[i32] = if cfg!(windows) {
		&[23, 1117, 1392]
	} else if cfg!(target_os = "linux") {
		&[5, 74, 117]
	} else {
		&[5]
	};
	(error.raw_os_error()).is_some_and(|code| codes.contains(&code))
}

/// The kept files to check, in the order of the index on when each was last read, which has to
/// be named: SQLite would rather take one that it then sorts.
const DUE: &str = "SELECT b.log, b.sealed, l.mailbox, l.log, b.size, i.object, b.checked
	FROM blobs AS b INDEXED BY blobs_checked CROSS JOIN logs AS l ON l.id = b.log
	LEFT JOIN in_bucket AS i ON i.log = b.log AND i.sealed = b.sealed
	WHERE b.whole = 1 AND b.kept = 1 AND b.checked <= ?1
		AND (b.checked, b.log, b.sealed) > (?2, ?3, ?4)
	ORDER BY b.checked, b.log, b.sealed LIMIT ?5";

impl MailboxStore {
	/// Reads the kept files that the relay last read 4 weeks ago or more, the longest first,
	/// and compares them with their hashes: notes those intact, and drops those damaged or
	/// lost, so that their mailboxes ask replicas for them again. With `bucket`, also those
	/// whose bytes the bucket holds, which it may charge for. It rests four times as long as
	/// it reads, by `rest`, which waits so long at most and says whether to stop.
	///
	/// A blob is damaged only once a second read, which no connection's write can disturb,
	/// says so too; one that its disk fails to give, after a third failure, hours apart, if the
	/// disk works else. What
	/// else fails, as the bucket, says nothing of the blob, which the check tries again later.
	/// Where the bucket does not answer, or holds none of the objects that it is to hold, the
	/// pass reads the other files alone, as a wrong bucket would have every blob dropped as lost;
	/// and those of the bucket alone where the folder is not the one that holds the files.
	///
	/// # Errors
	///
	/// Returns an error if the database fails. What was checked before stays noted.
	pub fn check_blobs(
		&self,
		bucket: bool,
		rest: &dyn Fn(Duration) -> bool,
	) -> Result<Checked, MailboxError> {
		let mut checked = Checked {
			folder: match self.files_are_there() {
				Ok(true) => None,
				Ok(false) => Some(format!("its file `{PRESENT}` is missing")),
				Err(MailboxError::File(error)) => Some(error.to_string()),
				Err(error) => return Err(error),
			},
			..Checked::default()
		};
		let now = self.time();
		// Those read or gone since are forgotten once their time came and went.
		(self.unread()).retain(|_, later| later.next.saturating_add(2 * DAY) > now);
		let mut folder = checked.folder.is_none();
		let mut bucket = bucket && self.bucket().is_some();
		let mut asked = false;
		let before = self.time().saturating_sub(CHECK_EVERY);
		let mut at = (0, i64::MIN, Vec::new());
		loop {
			let now = self.time();
			let (due, next) = self.due_for_check((folder, bucket), (before, now), &at)?;
			for (blob, object) in due {
				if rest(Duration::ZERO) {
					return Ok(checked);
				}
				if object.is_some() && !asked {
					asked = true;
					checked.bucket = match self.bucket_holds_its_objects() {
						Ok(true) => None,
						Ok(false) => Some(BucketError::HoldsNone.to_string()),
						Err(error @ MailboxError::Database(_)) => return Err(error),
						Err(error) => Some(error.to_string()),
					};
					bucket = checked.bucket.is_none();
				}
				if !(if object.is_some() { bucket } else { folder }) {
					continue;
				}
				let key = (blob.log, blob.sealed.clone());
				match self.check_one(&blob, object.as_deref(), &mut checked, rest) {
					Ok(Found::Intact) => {
						checked.intact += 1;
						self.unread().remove(&key);
						let now = self.time();
						self.write(|db, _| {
							db.prepare_cached(
								"UPDATE blobs SET checked = ?3
								WHERE log = ?1 AND sealed = ?2 AND whole = 1",
							)?
							.execute(params![
								blob.log,
								blob.sealed,
								now
							])?;
							Ok(())
						})?;
					}
					Ok(Found::Other) => {
						checked.damaged += 1;
						self.unread().remove(&key);
					}
					// It went, or a connection or the mover has it now: later.
					Ok(Found::Gone) => {
						self.not_read(key, now, false);
					}
					Ok(Found::Stopped) => return Ok(checked),
					Err(Unread::Other(error @ MailboxError::Database(_))) => return Err(error),
					Err(Unread::Disk) => {
						let failures = self.not_read(key.clone(), now, true);
						if failures < DISK_FAILURES {
							checked.unread += 1;
						} else if let Err(error) = self.disk_works() {
							// The whole disk fails, which says nothing of one file.
							checked.unread += 1;
							checked.folder = Some(error.to_string());
							folder = false;
						} else if self.drop_lost(&blob, None)? {
							checked.damaged += 1;
							self.unread().remove(&key);
						}
					}
					// The rest of them would wait for it too, one after the other.
					Err(Unread::Bucket(error)) => {
						checked.unread += 1;
						self.not_read(key, now, false);
						checked.bucket = Some(error.to_string());
						bucket = false;
					}
					Err(Unread::Other(_)) => {
						checked.unread += 1;
						self.not_read(key, now, false);
					}
				}
			}
			match next {
				Some(next) => at = next,
				None => return Ok(checked),
			}
		}
	}

	fn unread(&self) -> std::sync::MutexGuard<'_, Unreadable> {
		(self.shared.unread.lock()).unwrap_or_else(std::sync::PoisonError::into_inner)
	}

	/// Leaves a blob for a later check, as this one could not read it, `by_disk` if its disk
	/// failed to give its bytes. Returns how many times the disk did since the check last read it.
	fn not_read(&self, blob: (i64, Vec<u8>), now: u64, by_disk: bool) -> u32 {
		let mut unread = self.unread();
		let later = unread.entry(blob).or_default();
		later.again(now, by_disk);
		later.disk
	}

	/// Of the next [`LOOKED_AT`] kept files after `at` that the relay last read at `before` or
	/// earlier, the longest unread first: those to check `now`, each with its object in the
	/// bucket, of those in the `folder`, in the `bucket`, or both; and where the last of them
	/// was, if more follow.
	fn due_for_check(
		&self,
		(folder, bucket): (bool, bool),
		(before, now): (u64, u64),
		at: &At,
	) -> Result<(Vec<Due>, Option<At>), MailboxError> {
		let (mut due, last) = self.read(|db| {
			let mut query = db.prepare_cached(DUE)?;
			let mut rows = query.query(params![before, at.0, at.1, at.2, LOOKED_AT])?;
			let (mut due, mut last, mut seen) = (Vec::new(), None, 0);
			while let Some(row) = rows.next()? {
				seen += 1;
				last = Some((row.get(6)?, row.get(0)?, row.get(1)?));
				let object: Option<String> = row.get(5)?;
				if !(if object.is_some() { bucket } else { folder }) {
					continue;
				}
				let blob = Waiting {
					log: row.get(0)?,
					sealed: row.get(1)?,
					mailbox: row.get(2)?,
					space: row.get(3)?,
					size: row.get(4)?,
				};
				due.push((blob, object));
			}
			Ok((due, last.filter(|_| seen == LOOKED_AT)))
		})?;
		let unread = self.unread();
		if !unread.is_empty() {
			due.retain(|(blob, _)| {
				(unread.get(&(blob.log, blob.sealed.clone()))).is_none_or(|later| later.next <= now)
			});
		}
		Ok((due, last))
	}

	/// Reads one blob, and drops it if it is damaged: twice, the second time while no
	/// connection and no mover writes it.
	fn check_one(
		&self,
		blob: &Waiting,
		object: Option<&str>,
		checked: &mut Checked,
		rest: &dyn Fn(Duration) -> bool,
	) -> Result<Found, Unread> {
		match self.read_whole(blob, object, checked, rest)? {
			Found::Other => {}
			found => return Ok(found),
		}
		let claim = Claim::take(&self.shared.writing, (blob.log, blob.sealed.clone()));
		if claim.is_none() {
			return Ok(Found::Gone);
		}
		// Where its bytes are now.
		let object = self
			.read(|db| Ok(objects::object_of(db, blob.log, &blob.sealed)?))
			.map_err(Unread::Other)?;
		match self.read_whole(blob, object.as_deref(), checked, rest)? {
			Found::Other => {
				let dropped = self
					.drop_lost(blob, object.as_deref())
					.map_err(Unread::Other)?;
				Ok(if dropped { Found::Other } else { Found::Gone })
			}
			found => Ok(found),
		}
	}

	/// Reads a blob's bytes where they are, and compares them with its hash.
	fn read_whole(
		&self,
		blob: &Waiting,
		object: Option<&str>,
		checked: &mut Checked,
		rest: &dyn Fn(Duration) -> bool,
	) -> Result<Found, Unread> {
		let of = |error| match error {
			MailboxError::File(error) if disk_failed(&error) => Unread::Disk,
			error => Unread::Other(error),
		};
		let sealed: Hash = decoded(&blob.sealed).map_err(|error| of(error.into()))?;
		let log = (blob.mailbox.as_slice(), blob.space.as_slice(), blob.log);
		let failed = |error| match object {
			Some(object) => self.bucket_failed((blob, object), error),
			None => Err(of(error)),
		};
		let place = object.map_or(Place::Folder, |object| Place::Bucket(object.to_owned()));
		let read = match objects::read_from(self, log, &blob.sealed, blob.size, 0, place) {
			Ok(read) => read,
			Err(error @ MailboxError::Database(_)) => return Err(Unread::Other(error)),
			Err(error) => return failed(error),
		};
		let mut reader: BlobBytes<'_> = match read {
			Read::Bytes(reader) => reader,
			// Lost, and dropped already, or gone by an order.
			Read::Gone => {
				let lost = self
					.read(|db| Ok(is_noted(db, blob.log, &blob.sealed)?))
					.map_err(Unread::Other)?;
				if lost {
					checked.damaged += 1;
				}
				return Ok(Found::Gone);
			}
		};
		let mut hasher = Hasher::new();
		let mut buffer = vec![0; 64 * 1024];
		let mut length = 0;
		let (mut began, mut since) = (Instant::now(), 0);
		loop {
			let count = match reader.read(&mut buffer) {
				Ok(count) => count,
				Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
				Err(error) => return failed(error.into()),
			};
			hasher.update(&buffer[..count]);
			length += count as u64;
			since += count as u64;
			checked.bytes += count as u64;
			if count == 0 || since >= AT_ONCE {
				if rest(began.elapsed().saturating_mul(RESTS)) {
					return Ok(Found::Stopped);
				}
				(began, since) = (Instant::now(), 0);
			}
			if count == 0 {
				break;
			}
		}
		Ok(if (hasher.finalize(), length) == (sealed, blob.size) {
			Found::Intact
		} else {
			Found::Other
		})
	}

	/// What a blob is whose object in the bucket did not read, by `error`: another one where the
	/// bucket says that the object has another size, as one cut short; else not read, by the
	/// bucket's fault where it does not answer at all.
	fn bucket_failed(
		&self,
		(blob, object): (&Waiting, &str),
		error: MailboxError,
	) -> Result<Found, Unread> {
		match self.bucket().map(|bucket| bucket.head(object)) {
			Some(Ok(Some(size))) if size != blob.size => Ok(Found::Other),
			// It is not there, but neither are the others: the bucket is not the mailboxes'.
			Some(Ok(None)) => Err(Unread::Bucket(error)),
			Some(Ok(_)) => Err(Unread::Other(error)),
			// It may fail for this object alone.
			Some(Err(_)) if self.bucket().is_some_and(|bucket| bucket.check().is_ok()) => {
				Err(Unread::Other(error))
			}
			Some(Err(_)) | None => Err(Unread::Bucket(error)),
		}
	}
}

/// Whether damage to a blob that the mailbox does not hold is noted.
fn is_noted(db: &Connection, log: i64, sealed: &[u8]) -> rusqlite::Result<bool> {
	db.prepare_cached(
		"SELECT EXISTS (SELECT 1 FROM damaged WHERE log = ?1 AND sealed = ?2)
			AND NOT EXISTS (SELECT 1 FROM blobs WHERE log = ?1 AND sealed = ?2)",
	)?
	.query_row(params![log, sealed], |row| row.get(0))
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::mailbox::schema;

	#[test]
	fn a_blob_that_does_not_read_is_tried_again_after_longer_each_time() {
		let mut later = Later::default();
		let waits: Vec<u64> = (0..7)
			.map(|n| {
				later.again(0, n == 2);
				later.next / UNREAD_WAIT
			})
			.collect();
		assert_eq!(waits, [1, 2, 4, 8, 16, 24, 24]);
		// Only its disk's failures count towards losing it.
		assert_eq!(later.disk, 1);
	}

	#[test]
	fn the_files_to_check_come_by_their_index_without_a_sort() {
		let mut db = rusqlite::Connection::open_in_memory().expect("opens");
		schema::prepare(&mut db).expect("prepares").expect("new");
		let mut query = (db.prepare(&format!("EXPLAIN QUERY PLAN {DUE}"))).expect("prepares");
		let of = params![1, 0, i64::MIN, Vec::<u8>::new(), 10];
		let steps: Vec<String> = (query.query_map(of, |row| row.get(3)).expect("plans"))
			.collect::<Result<_, _>>()
			.expect("plans");
		assert!(
			steps[0].starts_with("SEARCH b USING") && steps[0].contains("INDEX blobs_checked"),
			"{steps:?}"
		);
		assert!(
			!steps.iter().any(|step| step.contains("TEMP B-TREE")),
			"{steps:?}"
		);
	}
}
