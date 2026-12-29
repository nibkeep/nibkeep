//! Sealed blobs as files: parts that go on from their end, the storage limit, and the
//! temporary files that time and room take.

use std::collections::HashSet;
use std::fs;
use std::io::{self, Read, Seek as _, SeekFrom, Write as _};
use std::sync::{Mutex, PoisonError};

use nibkeep_base::{Hash, Hasher, SpaceId};
use nibkeep_sync::BlobBytes;
use nibkeep_sync::mailbox::{Caller, MailboxOffer};
use rusqlite::{Connection, OptionalExtension as _, params};

use super::headers::bytes;
use super::store::count_upload;
use super::{
	DAY, Hide, MailboxError, MailboxStore, PART_LIFETIME, TEMPORARY, Work, add_used, hidden,
	hidden_all, keys, space_id,
};

/// A blob that one connection writes, or the mover moves: no other writes it until this is
/// dropped.
pub(super) struct Claim<'a> {
	writing: &'a Mutex<HashSet<(i64, Vec<u8>)>>,
	blob: (i64, Vec<u8>),
}

impl<'a> Claim<'a> {
	pub(super) fn take(
		writing: &'a Mutex<HashSet<(i64, Vec<u8>)>>,
		blob: (i64, Vec<u8>),
	) -> Option<Self> {
		let claimed = writing
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.insert(blob.clone());
		// Made only once claimed: a claim that is dropped gives the blob up.
		claimed.then(|| Self { writing, blob })
	}

	/// Whether a claim on the blob stands.
	fn stands(writing: &Mutex<HashSet<(i64, Vec<u8>)>>, blob: &(i64, Vec<u8>)) -> bool {
		writing
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.contains(blob)
	}
}

impl Drop for Claim<'_> {
	fn drop(&mut self) {
		self.writing
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.remove(&self.blob);
	}
}

/// A blob's row: its whole size, the bytes written, whether they are whole, and whether it is a
/// kept file.
#[derive(Clone, Copy)]
struct Row {
	size: u64,
	written: u64,
	whole: bool,
	kept: bool,
}

impl Row {
	/// What a blob that is whole counts of the sender's upload limit once it is labelled
	/// `kept`: its size if that makes a temporary file a kept one, which no longer goes by
	/// itself, so that labels fill a mailbox no faster than uploads do.
	const fn label_counts(&self, kept: bool) -> u64 {
		if kept && !self.kept { self.size } else { 0 }
	}
}

fn row(db: &Connection, log: i64, sealed: &[u8]) -> rusqlite::Result<Option<Row>> {
	db.prepare_cached(
		"SELECT size, written, whole, kept FROM blobs WHERE log = ?1 AND sealed = ?2",
	)?
	.query_row(params![log, sealed], |row| {
		Ok(Row {
			size: row.get(0)?,
			written: row.get(1)?,
			whole: row.get(2)?,
			kept: row.get(3)?,
		})
	})
	.optional()
}

/// Whether the mailbox holds a wrapped key for a blob that no order hides.
fn keyed(
	db: &Connection,
	mailbox: &[u8],
	(space, log): (SpaceId, i64),
	sealed: &[u8],
) -> rusqlite::Result<bool> {
	let mut keys =
		db.prepare_cached("SELECT item FROM blob_keys WHERE log = ?1 AND sealed = ?2")?;
	let items = keys.query_map(params![log, sealed], |row| row.get::<_, Vec<u8>>(0))?;
	for item in items {
		if !hidden(db, mailbox, space, Hide::Item, &item?)? {
			return Ok(true);
		}
	}
	Ok(false)
}

/// Deletes a blob, whole or a part, and its file once the transaction is committed; the
/// bytes it took.
pub(super) fn delete(
	store: &MailboxStore,
	db: &Connection,
	work: &mut Work,
	mailbox: &[u8],
	space: &[u8],
	log: i64,
	sealed: &[u8],
) -> rusqlite::Result<i64> {
	let Some(held) = row(db, log, sealed)? else {
		return Ok(0);
	};
	db.prepare_cached("DELETE FROM blobs WHERE log = ?1 AND sealed = ?2")?
		.execute(params![log, sealed])?;
	work.files.push(store.blob_path(mailbox, space, sealed));
	Ok(i64::try_from(held.written).unwrap_or(i64::MAX))
}

/// Deletes a temporary file, which the mailbox then asks for no more; the bytes it took that
/// the mailbox counts.
fn let_go(
	store: &MailboxStore,
	db: &Connection,
	work: &mut Work,
	(mailbox, space, log): (&[u8], &[u8], i64),
	sealed: &[u8],
) -> rusqlite::Result<i64> {
	let freed = delete(store, db, work, mailbox, space, log, sealed)?;
	db.prepare_cached("INSERT OR IGNORE INTO gone (log, sealed) VALUES (?1, ?2)")?
		.execute(params![log, sealed])?;
	let space = space_id(space)?;
	let counted =
		!hidden_all(db, mailbox, space)? && !hidden(db, mailbox, space, Hide::Blob, sealed)?;
	Ok(if counted { freed } else { 0 })
}

/// A temporary file that may go for room: its log's row and space ID, its sealed hash, and
/// its size.
type Evictable = Vec<(i64, Vec<u8>, Vec<u8>, u64)>;

/// How many bytes over its storage limit a mailbox would be with `bytes` more, and the
/// temporary files that no order hides, the oldest first, which may go for room.
fn over_by(db: &Connection, mailbox: &[u8], bytes: u64) -> rusqlite::Result<(u64, Evictable)> {
	// Nothing new needs no room, though headers and keys took the mailbox over its limit.
	if bytes == 0 {
		return Ok((0, Vec::new()));
	}
	// A mailbox that keeps nothing has no room.
	let (storage, used): (u64, u64) = db
		.prepare_cached("SELECT IFNULL(storage, 0), used FROM mailboxes WHERE mailbox = ?1")?
		.query_row([mailbox], |row| Ok((row.get(0)?, row.get(1)?)))?;
	let over = used.saturating_add(bytes).saturating_sub(storage);
	if over == 0 {
		return Ok((0, Vec::new()));
	}
	let mut query = db.prepare_cached(
		"SELECT b.log, l.log, b.sealed, b.written FROM blobs AS b JOIN logs AS l
		ON l.id = b.log WHERE l.mailbox = ?1 AND b.whole = 1 AND b.kept = 0
		ORDER BY b.came, b.sealed",
	)?;
	let rows = query.query_map([mailbox], |row| {
		Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
	})?;
	let mut counted: Evictable = Vec::new();
	for candidate in rows {
		let candidate: (i64, Vec<u8>, Vec<u8>, u64) = candidate?;
		let space = space_id(&candidate.1)?;
		if !hidden_all(db, mailbox, space)?
			&& !hidden(db, mailbox, space, Hide::Blob, &candidate.2)?
		{
			counted.push(candidate);
		}
	}
	Ok((over, counted))
}

/// Whether `bytes` more would fit in a mailbox, once the temporary files that may go for
/// room went. It deletes none.
pub(super) fn fits(db: &Connection, mailbox: &[u8], bytes: u64) -> rusqlite::Result<bool> {
	let (over, evictable) = over_by(db, mailbox, bytes)?;
	Ok(evictable.iter().map(|candidate| candidate.3).sum::<u64>() >= over)
}

/// Whether `bytes` more of a change's header or of a wrapped key may come into a mailbox:
/// these come also while it is full, so that its log stays whole, but take it over its
/// storage limit by an eighth of that at most, or by 1 MiB where that is more.
pub(super) fn fits_beside(db: &Connection, mailbox: &[u8], bytes: u64) -> rusqlite::Result<bool> {
	const LEAST: u64 = 1 << 20;
	let (over, evictable) = over_by(db, mailbox, bytes)?;
	if over <= LEAST {
		return Ok(true);
	}
	let storage: u64 = db
		.prepare_cached("SELECT IFNULL(storage, 0) FROM mailboxes WHERE mailbox = ?1")?
		.query_row([mailbox], |row| row.get(0))?;
	Ok(over <= storage / 8 || evictable.iter().map(|candidate| candidate.3).sum::<u64>() >= over)
}

/// Makes room for `bytes` more in a mailbox, deleting temporary files, the oldest first, that
/// no order hides; whether they fit. It deletes none if deleting all would not do. Called
/// only for bytes that came and count, so that nothing goes for room that is never taken.
pub(super) fn room_for(
	store: &MailboxStore,
	db: &Connection,
	work: &mut Work,
	mailbox: &[u8],
	bytes: u64,
) -> rusqlite::Result<bool> {
	let (mut over, candidates) = over_by(db, mailbox, bytes)?;
	if over == 0 {
		return Ok(true);
	}
	let evictable: u64 = candidates.iter().map(|candidate| candidate.3).sum();
	if evictable < over {
		return Ok(false);
	}
	let mut freed = 0;
	for (log, space, sealed, written) in candidates {
		if over == 0 {
			break;
		}
		freed += let_go(store, db, work, (mailbox, &space, log), &sealed)?;
		over = over.saturating_sub(written);
	}
	add_used(db, mailbox, -freed)?;
	Ok(true)
}

/// Deletes the temporary files that came 30 days ago and the parts not written for a week,
/// in every mailbox; how many.
pub(super) fn expire(
	store: &MailboxStore,
	db: &Connection,
	work: &mut Work,
	now: u64,
) -> Result<usize, MailboxError> {
	// Each blob by its mailbox, space ID, log's row and sealed hash, and whether whole.
	type Old = Vec<(Vec<u8>, Vec<u8>, i64, Vec<u8>, bool)>;
	let old: Old = {
		let mut query = db.prepare(
			"SELECT l.mailbox, l.log, b.log, b.sealed, b.whole FROM blobs AS b
			JOIN logs AS l ON l.id = b.log
			WHERE (b.whole = 1 AND b.kept = 0 AND b.came <= ?1)
				OR (b.whole = 0 AND b.touched <= ?2)",
		)?;
		let rows = query.query_map(
			params![
				now.saturating_sub(TEMPORARY),
				now.saturating_sub(PART_LIFETIME)
			],
			|row| {
				Ok((
					row.get(0)?,
					row.get(1)?,
					row.get(2)?,
					row.get(3)?,
					row.get(4)?,
				))
			},
		)?;
		rows.collect::<Result<_, _>>()?
	};
	let writing = store
		.shared
		.writing
		.lock()
		.unwrap_or_else(PoisonError::into_inner)
		.clone();
	let mut count = 0;
	for (mailbox, space, log, sealed, whole) in old {
		if writing.contains(&(log, sealed.clone())) {
			continue;
		}
		let freed = if whole {
			let_go(store, db, work, (&mailbox, &space, log), &sealed)?
		} else {
			// A part that an order hides is not counted.
			let counted = !hidden_all(db, &mailbox, space_id(&space)?)?
				&& !hidden(db, &mailbox, space_id(&space)?, Hide::Blob, &sealed)?;
			let freed = delete(store, db, work, &mailbox, &space, log, &sealed)?;
			if counted { freed } else { 0 }
		};
		add_used(db, &mailbox, -freed)?;
		count += 1;
	}
	Ok(count)
}

/// Reads a whole blob that the mailbox may send, from `offset` on.
pub(super) fn read<'a>(
	store: &'a MailboxStore,
	caller: &Caller,
	log: SpaceId,
	sealed: &Hash,
	offset: u64,
) -> Result<Option<(u64, BlobBytes<'a>)>, MailboxError> {
	let key = bytes(sealed);
	let mailbox = caller.mailbox.as_bytes();
	let found = store.read(|db| {
		let Some(row) = super::log_row(db, mailbox, log)? else {
			return Ok(None);
		};
		if hidden_all(db, mailbox, log)? || hidden(db, mailbox, log, Hide::Blob, &key)? {
			return Ok(None);
		}
		let Some(held) = self::row(db, row.id, &key)?.filter(|held| held.whole) else {
			return Ok(None);
		};
		// Sent only while a key that no order hides opens it.
		if !keyed(db, mailbox, (log, row.id), &key)? {
			return Ok(None);
		}
		let place = super::objects::object_of(db, row.id, &key)?
			.map_or(super::objects::Place::Folder, super::objects::Place::Bucket);
		Ok(Some((row.id, held.size, place)))
	})?;
	let Some((row, size, place)) = found else {
		return Ok(None);
	};
	// Deleted since, by an order or for room, or lost.
	match super::objects::read_from(
		store,
		(mailbox, log.as_bytes(), row),
		&key,
		size,
		offset,
		place,
	)? {
		super::objects::Read::Bytes(reader) => Ok(Some((size, reader))),
		super::objects::Read::Gone => Ok(None),
	}
}

/// For each offer, the offset from which the mailbox takes the blob, as
/// [`Mailboxes::takes_blobs`] says: the end of the part that it holds, or of a blob that it
/// holds whole, whose label it takes alone. It takes none that another connection writes, or
/// the mover moves, as [`receive`] would drop its bytes. It plans within the
/// sender's upload limit and the room that the mailbox has or can make, but sets nothing
/// aside and deletes nothing: the bytes count, and make room, as they come.
///
/// [`Mailboxes::takes_blobs`]: nibkeep_sync::mailbox::Mailboxes::takes_blobs
pub(super) fn takes(
	store: &MailboxStore,
	caller: &Caller,
	log: SpaceId,
	offers: &[MailboxOffer],
) -> Result<Vec<Option<u64>>, MailboxError> {
	let now = store.time();
	let limit = store.settings().upload;
	store.read(|db| {
		let mailbox = caller.mailbox.as_bytes();
		let Some(row) = super::log_row(db, mailbox, log)? else {
			return Ok(vec![None; offers.len()]);
		};
		if hidden_all(db, mailbox, log)?
			|| !keys::takes_from(db, mailbox, row.id, caller.key.id(), now)?
		{
			return Ok(vec![None; offers.len()]);
		}
		let payer = super::store::payer(db, mailbox, caller.key.id())?;
		let allowed = limit.saturating_sub(super::store::uploaded(db, mailbox, payer, now)?);
		// What the offers taken so far count of the sender's limit, and the room they take.
		let (mut planned, mut room) = (0_u64, 0_u64);
		let mut taken = Vec::with_capacity(offers.len());
		for offer in offers {
			let blob = (row.id, bytes(&offer.sealed));
			if Claim::stands(&store.shared.writing, &blob) {
				taken.push(None);
				continue;
			}
			let (_, key) = blob;
			let held = self::row(db, row.id, &key)?;
			let part = held.map_or(0, |held| held.written);
			// No sealed blob is empty.
			if offer.size == 0
				|| part > offer.size
				|| held.is_some_and(|held| held.whole && held.size != offer.size)
				|| hidden(db, mailbox, log, Hide::Blob, &key)?
				|| !keyed(db, mailbox, (log, row.id), &key)?
			{
				taken.push(None);
				continue;
			}
			let rest = offer.size - part;
			let whole = held.filter(|held| held.whole);
			let counts = whole.map_or(rest, |held| held.label_counts(offer.kept));
			let fits = planned.saturating_add(counts) <= allowed
				&& (whole.is_some() || fits(db, mailbox, room.saturating_add(rest))?);
			if !fits {
				taken.push(None);
				continue;
			}
			planned += counts;
			room += rest;
			taken.push(Some(part));
		}
		Ok(taken)
	})
}

/// How many bytes of a blob the mailbox sets aside at once while they come: counted against
/// the sender's upload limit before they come, and given back if they do not.
const SLICE: u64 = 1 << 20;

/// What a step of a blob's transfer comes to.
enum Step {
	/// Take at most so many bytes more, set aside on the day given.
	Take(u64, u64),
	/// All the blob's bytes are there: check their hash.
	Check,
	/// Stop, the part kept, or none if it was not taken: whether the blob is whole.
	Stop(bool),
	/// Stop, and cut the file back to the part, as the bytes that came are not kept.
	CutBack,
}

/// A transfer of a blob's bytes, which one connection holds alone.
struct Transfer<'a> {
	store: &'a MailboxStore,
	caller: &'a Caller,
	log: SpaceId,
	/// The log's row.
	row: i64,
	key: Vec<u8>,
	offer: &'a MailboxOffer,
	/// The end of the part.
	at: u64,
}

impl Transfer<'_> {
	fn mailbox(&self) -> &[u8] {
		self.caller.mailbox.as_bytes()
	}

	/// Whether the mailbox counts the blob's bytes: no order hides it.
	fn counted(&self, db: &Connection) -> rusqlite::Result<bool> {
		Ok(!hidden_all(db, self.mailbox(), self.log)?
			&& !hidden(db, self.mailbox(), self.log, Hide::Blob, &self.key)?)
	}

	/// Whether the mailbox still takes the blob from the replica: as [`Self::counted`], with a
	/// wrapped key for it, and as its plan and the replica's key let it.
	fn taken(&self, db: &Connection, now: u64) -> rusqlite::Result<bool> {
		Ok(self.counted(db)?
			&& keyed(db, self.mailbox(), (self.log, self.row), &self.key)?
			&& keys::takes_from(db, self.mailbox(), self.row, self.caller.key.id(), now)?)
	}

	/// Begins: the part must end where the replica begins, so that no transfer cuts what
	/// another wrote, nor gives the blob a size or a label. Of a blob that is whole, it takes
	/// the label.
	fn begin(&self, db: &Connection, now: u64) -> rusqlite::Result<Option<Step>> {
		if self.offer.size == 0 || !self.taken(db, now)? {
			return Ok(Some(Step::Stop(false)));
		}
		match self::row(db, self.row, &self.key)? {
			Some(held) if held.whole => {
				return Ok(Some(Step::Stop(self.label(db, held, now)?)));
			}
			Some(held) if held.written != self.at || held.written > self.offer.size => {
				return Ok(Some(Step::Stop(false)));
			}
			Some(_) => {}
			None if self.at != 0 => return Ok(Some(Step::Stop(false))),
			None => {
				db.prepare_cached(
					"INSERT INTO blobs (log, sealed, size, kept, came, written, whole, touched)
					VALUES (?1, ?2, ?3, ?4, ?5, 0, 0, ?5)",
				)?
				.execute(params![
					self.row,
					self.key,
					self.offer.size,
					self.offer.kept,
					now
				])?;
			}
		}
		Ok(None)
	}

	/// Labels a blob that is whole as it is offered: a kept file from now on, or a temporary
	/// one that came now. A kept file stays one. Whether the sender's upload limit allows it.
	fn label(&self, db: &Connection, held: Row, now: u64) -> rusqlite::Result<bool> {
		let payer = super::store::payer(db, self.mailbox(), self.caller.key.id())?;
		let counts = held.label_counts(self.offer.kept);
		let limit = self.store.settings().upload;
		if !super::store::may_upload(db, self.mailbox(), payer, counts, (limit, now))? {
			return Ok(false);
		}
		count_upload(db, self.mailbox(), payer, counts, now)?;
		db.prepare_cached(
			"UPDATE blobs SET came = IIF(kept OR ?3, came, ?4), kept = kept OR ?3
			WHERE log = ?1 AND sealed = ?2",
		)?
		.execute(params![self.row, self.key, self.offer.kept, now])?;
		Ok(true)
	}

	/// Settles the bytes that came, `came` of those set aside, and sets the next aside.
	fn step(
		&mut self,
		db: &Connection,
		work: &mut Work,
		came: Option<(u64, u64, u64, bool)>,
		now: u64,
	) -> rusqlite::Result<Step> {
		let mailbox = self.mailbox().to_vec();
		let payer = super::store::payer(db, &mailbox, self.caller.key.id())?;
		if let Some((set_aside, day, count, cut)) = came {
			super::store::give_back(db, &mailbox, payer, set_aside - count, day)?;
			let held = self::row(db, self.row, &self.key)?;
			if !held.is_some_and(|held| !held.whole && held.written == self.at) {
				// An order deleted the part meanwhile.
				work.files.push(
					self.store
						.blob_path(&mailbox, self.log.as_bytes(), &self.key),
				);
				return Ok(Step::Stop(false));
			}
			// Room is made only for bytes that came, and count. A key removed meanwhile, or a
			// plan that ended, stops the blob at its part.
			if !self.taken(db, now)? || !room_for(self.store, db, work, &mailbox, count)? {
				return Ok(Step::CutBack);
			}
			add_used(db, &mailbox, i64::try_from(count).unwrap_or(i64::MAX))?;
			self.at += count;
			db.prepare_cached(
				"UPDATE blobs SET written = ?3, touched = ?4 WHERE log = ?1 AND sealed = ?2",
			)?
			.execute(params![self.row, self.key, self.at, now])?;
			if cut || count < set_aside {
				return Ok(Step::Stop(false));
			}
		}
		if self.at == self.offer.size {
			return Ok(Step::Check);
		}
		let limit = self.store.settings().upload;
		let allowed = limit.saturating_sub(super::store::uploaded(db, &mailbox, payer, now)?);
		let next = SLICE.min(self.offer.size - self.at).min(allowed);
		if next == 0 {
			return Ok(Step::Stop(false));
		}
		count_upload(db, &mailbox, payer, next, now)?;
		Ok(Step::Take(next, now / DAY))
	}

	/// Ends once all the bytes are there and their hash and length are `hashed`: the blob is
	/// whole, of the size and with the label of this transfer, if they are its bytes; else
	/// none of them is kept.
	fn end(
		&self,
		db: &Connection,
		work: &mut Work,
		hashed: (Hash, u64),
		now: u64,
	) -> rusqlite::Result<bool> {
		let mailbox = self.mailbox();
		let held = self::row(db, self.row, &self.key)?;
		if !held.is_some_and(|held| !held.whole && held.written == self.at) {
			return Ok(false);
		}
		if hashed == (self.offer.sealed, self.at) {
			db.prepare_cached(
				"UPDATE blobs SET size = ?3, kept = ?4, whole = 1, came = ?5
				WHERE log = ?1 AND sealed = ?2",
			)?
			.execute(params![self.row, self.key, self.at, self.offer.kept, now])?;
			// Held again: it goes anew as temporary files do.
			db.prepare_cached("DELETE FROM gone WHERE log = ?1 AND sealed = ?2")?
				.execute(params![self.row, self.key])?;
			return Ok(true);
		}
		// Bytes that are not the blob's: none of them is kept.
		let counted = self.counted(db)?;
		let freed = delete(
			self.store,
			db,
			work,
			mailbox,
			self.log.as_bytes(),
			self.row,
			&self.key,
		)?;
		if counted {
			add_used(db, mailbox, -freed)?;
		}
		Ok(false)
	}
}

/// Takes a blob's bytes from `offset` on, as [`Mailboxes::receive_blob_from`] says, in
/// slices: each is counted against the sender's upload limit, by the day on which it is set
/// aside, before it comes, and takes room once it came. The database is not held while they
/// come.
///
/// [`Mailboxes::receive_blob_from`]: nibkeep_sync::mailbox::Mailboxes::receive_blob_from
pub(super) fn receive(
	store: &MailboxStore,
	caller: &Caller,
	log: SpaceId,
	offer: &MailboxOffer,
	offset: u64,
	reading: &mut dyn Read,
) -> Result<bool, MailboxError> {
	let mailbox = caller.mailbox.as_bytes();
	let key = bytes(&offer.sealed);
	let Some(row) = store.read(|db| Ok(super::log_row(db, mailbox, log)?.map(|row| row.id)))?
	else {
		return Ok(false);
	};
	// No other connection writes the blob meanwhile, nor does the time delete its part.
	let Some(_claim) = Claim::take(&store.shared.writing, (row, key.clone())) else {
		return Ok(false);
	};
	let mut transfer = Transfer {
		store,
		caller,
		log,
		row,
		key,
		offer,
		at: offset,
	};
	let path = store.blob_path(mailbox, log.as_bytes(), &transfer.key);
	let begun = store.write(|db, work| {
		let now = store.time();
		match transfer.begin(db, now)? {
			Some(step) => Ok(step),
			None => Ok(transfer.step(db, work, None, now)?),
		}
	})?;
	let mut file = None;
	let mut step = begun;
	let mut buffer = vec![0; 64 * 1024];
	loop {
		match step {
			Step::Stop(whole) => return Ok(whole),
			Step::CutBack => {
				if let Some(file) = &file {
					cut_back(file, transfer.at)?;
				}
				return Ok(false);
			}
			Step::Check => break,
			Step::Take(set_aside, day) => {
				let part = match &mut file {
					Some(part) => part,
					None => file.insert(open_part(&path, transfer.at)?),
				};
				let (count, cut) = write_part(part, set_aside, reading, &mut buffer)?;
				step =
					store.write(|db, work| {
						Ok(transfer.step(
							db,
							work,
							Some((set_aside, day, count, cut)),
							store.time(),
						)?)
					})?;
			}
		}
	}
	drop(file);
	let hashed = hash_of(&path, transfer.at)?;
	store.write(|db, work| Ok(transfer.end(db, work, hashed, store.time())?))
}

/// Opens a part's file to write at its end, `at`, cutting off what lies past it: bytes
/// that a transfer wrote but the database did not count.
fn open_part(path: &std::path::Path, at: u64) -> io::Result<fs::File> {
	if let Some(folder) = path.parent() {
		super::private_folder(folder)?;
	}
	let mut options = fs::OpenOptions::new();
	options.write(true).create(true).truncate(false);
	#[cfg(unix)]
	std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
	let mut file = options.open(path)?;
	file.set_len(at)?;
	file.seek(SeekFrom::Start(at))?;
	Ok(file)
}

/// Cuts a part's file back to its end, `at`, past which the bytes are not kept.
fn cut_back(file: &fs::File, at: u64) -> io::Result<()> {
	file.set_len(at)?;
	file.sync_data()
}

/// Writes at most `most` bytes from `reading` at the file's end: how many, and whether the
/// connection gave out first.
fn write_part(
	file: &mut fs::File,
	most: u64,
	reading: &mut dyn Read,
	buffer: &mut [u8],
) -> io::Result<(u64, bool)> {
	let mut count: u64 = 0;
	let mut cut = false;
	while count < most {
		let room = usize::try_from(most - count)
			.unwrap_or(usize::MAX)
			.min(buffer.len());
		match reading.read(&mut buffer[..room]) {
			Ok(0) => break,
			Ok(read) => {
				file.write_all(&buffer[..read])?;
				count += read as u64;
			}
			Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
			// The connection failed: what came stays as a part.
			Err(_) => {
				cut = true;
				break;
			}
		}
	}
	file.sync_data()?;
	Ok((count, cut))
}

/// The hash of a file's first `length` bytes, and how many it has of them.
fn hash_of(path: &std::path::Path, length: u64) -> io::Result<(Hash, u64)> {
	let mut file = fs::File::open(path)?.take(length);
	let mut hasher = Hasher::new();
	let mut buffer = vec![0; 64 * 1024];
	let mut count: u64 = 0;
	loop {
		let read = file.read(&mut buffer)?;
		if read == 0 {
			return Ok((hasher.finalize(), count));
		}
		hasher.update(&buffer[..read]);
		count += read as u64;
	}
}
