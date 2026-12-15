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
	Hide, MailboxError, MailboxStore, PART_LIFETIME, TEMPORARY, Work, add_used, hidden, hidden_all,
	space_id,
};

/// A blob that one connection writes: no other writes it until this is dropped.
struct Claim<'a> {
	writing: &'a Mutex<HashSet<(i64, Vec<u8>)>>,
	blob: (i64, Vec<u8>),
}

impl<'a> Claim<'a> {
	fn take(writing: &'a Mutex<HashSet<(i64, Vec<u8>)>>, blob: (i64, Vec<u8>)) -> Option<Self> {
		let mut claimed = writing.lock().unwrap_or_else(PoisonError::into_inner);
		claimed
			.insert(blob.clone())
			.then_some(Self { writing, blob })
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

/// A blob's row: its whole size, the bytes written, and whether they are whole.
#[derive(Clone, Copy)]
struct Row {
	size: u64,
	written: u64,
	whole: bool,
}

fn row(db: &Connection, log: i64, sealed: &[u8]) -> rusqlite::Result<Option<Row>> {
	db.prepare_cached("SELECT size, written, whole FROM blobs WHERE log = ?1 AND sealed = ?2")?
		.query_row(params![log, sealed], |row| {
			Ok(Row {
				size: row.get(0)?,
				written: row.get(1)?,
				whole: row.get(2)?,
			})
		})
		.optional()
}

/// Whether a temporary file went from the log before, by time or for room: the mailbox asks
/// for it no more, and takes it again only as a kept file.
fn gone(db: &Connection, log: i64, sealed: &[u8]) -> rusqlite::Result<bool> {
	db.prepare_cached("SELECT EXISTS (SELECT 1 FROM gone WHERE log = ?1 AND sealed = ?2)")?
		.query_row(params![log, sealed], |row| row.get(0))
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

/// Makes room for `bytes` more in a mailbox, deleting temporary files, the oldest first, that
/// no order hides; whether they fit. It deletes none if deleting all would not do.
pub(super) fn room_for(
	store: &MailboxStore,
	db: &Connection,
	work: &mut Work,
	mailbox: &[u8],
	bytes: u64,
) -> rusqlite::Result<bool> {
	let (storage, used): (u64, u64) = db
		.prepare_cached("SELECT storage, used FROM mailboxes WHERE mailbox = ?1")?
		.query_row([mailbox], |row| Ok((row.get(0)?, row.get(1)?)))?;
	let mut over = used.saturating_add(bytes).saturating_sub(storage);
	if over == 0 {
		return Ok(true);
	}
	let candidates: Vec<(i64, Vec<u8>, Vec<u8>, u64)> = {
		let mut query = db.prepare_cached(
			"SELECT b.log, l.log, b.sealed, b.written FROM blobs AS b JOIN logs AS l
			ON l.id = b.log WHERE l.mailbox = ?1 AND b.whole = 1 AND b.kept = 0
			ORDER BY b.came, b.sealed",
		)?;
		let rows = query.query_map([mailbox], |row| {
			Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
		})?;
		let mut counted: Vec<(i64, Vec<u8>, Vec<u8>, u64)> = Vec::new();
		for candidate in rows {
			let candidate: (i64, Vec<u8>, Vec<u8>, u64) = candidate?;
			let space = space_id(&candidate.1)?;
			if !hidden_all(db, mailbox, space)?
				&& !hidden(db, mailbox, space, Hide::Blob, &candidate.2)?
			{
				counted.push(candidate);
			}
		}
		counted
	};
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
			delete(store, db, work, &mailbox, &space, log, &sealed)?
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
	let size = store.read(|db| {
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
		let mut keys =
			db.prepare_cached("SELECT item FROM blob_keys WHERE log = ?1 AND sealed = ?2")?;
		let items = keys.query_map(params![row.id, key], |row| row.get::<_, Vec<u8>>(0))?;
		for item in items {
			if !hidden(db, mailbox, log, Hide::Item, &item?)? {
				return Ok(Some(held.size));
			}
		}
		Ok(None)
	})?;
	let Some(size) = size else {
		return Ok(None);
	};
	let mut file = match fs::File::open(store.blob_path(mailbox, log.as_bytes(), &key)) {
		Ok(file) => file,
		// Deleted since, by an order or for room.
		Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
		Err(error) => return Err(error.into()),
	};
	file.seek(SeekFrom::Start(offset.min(size)))?;
	let reader: BlobBytes<'a> = Box::new(file.take(size.saturating_sub(offset)));
	Ok(Some((size, reader)))
}

/// For each offer, the offset from which the mailbox takes the blob, as
/// [`Mailboxes::takes_blobs`] says.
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
	store.write(|db, work| {
		let mailbox = caller.mailbox.as_bytes();
		let Some(row) = super::log_row(db, mailbox, log)? else {
			return Ok(vec![None; offers.len()]);
		};
		if hidden_all(db, mailbox, log)? {
			return Ok(vec![None; offers.len()]);
		}
		let payer = super::store::payer(db, mailbox, row.id, caller.key.id())?;
		let allowed = limit.saturating_sub(super::store::uploaded(db, mailbox, payer, now)?);
		let mut planned: u64 = 0;
		let mut taken = Vec::with_capacity(offers.len());
		for offer in offers {
			let key = bytes(&offer.sealed);
			let held = self::row(db, row.id, &key)?;
			if held.is_some_and(|held| held.whole)
				|| hidden(db, mailbox, log, Hide::Blob, &key)?
				|| (!offer.kept && gone(db, row.id, &key)?)
			{
				taken.push(None);
				continue;
			}
			let part = held
				.filter(|held| held.size == offer.size)
				.map_or(0, |held| held.written);
			let rest = offer.size.saturating_sub(part);
			let fits = planned.saturating_add(rest) <= allowed
				&& room_for(store, db, work, mailbox, planned.saturating_add(rest))?;
			if !fits {
				taken.push(None);
				continue;
			}
			planned += rest;
			taken.push(Some(part));
		}
		Ok(taken)
	})
}

/// What a blob's bytes came to.
enum Came {
	/// The bytes, `count` of them after `from`, and whether the connection gave out first.
	Bytes { from: u64, count: u64, cut: bool },
	/// None: the mailbox does not take the blob.
	Refused,
}

/// Takes a blob's bytes from `offset` on, as [`Mailboxes::receive_blob_from`] says. The
/// database is not held while they come.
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
	let now = store.time();
	let limit = store.settings().upload;
	let mailbox = caller.mailbox.as_bytes();
	let key = bytes(&offer.sealed);
	let path = store.blob_path(mailbox, log.as_bytes(), &key);
	// Set aside what the mailbox will take: the part, and how many bytes more.
	let begun = store.write(|db, _| {
		let Some(row) = super::log_row(db, mailbox, log)? else {
			return Ok(None);
		};
		if hidden_all(db, mailbox, log)? || hidden(db, mailbox, log, Hide::Blob, &key)? {
			return Ok(None);
		}
		let payer = super::store::payer(db, mailbox, row.id, caller.key.id())?;
		let allowed = limit.saturating_sub(super::store::uploaded(db, mailbox, payer, now)?);
		match self::row(db, row.id, &key)? {
			Some(held) if held.whole => return Ok(Some((row.id, payer, 0, 0, true))),
			Some(held) if held.size == offer.size && offset <= held.written => {
				// What lies past the offset is written again.
				let cut = held.written - offset;
				db.prepare_cached(
					"UPDATE blobs SET written = ?3, touched = ?4 WHERE log = ?1 AND sealed = ?2",
				)?
				.execute(params![row.id, key, offset, now])?;
				add_used(db, mailbox, -i64::try_from(cut).unwrap_or(i64::MAX))?;
			}
			Some(_) if offset > 0 => return Ok(None),
			held => {
				// A part of another size, or none: it begins anew, labelled by this offer.
				if let Some(held) = held {
					add_used(
						db,
						mailbox,
						-i64::try_from(held.written).unwrap_or(i64::MAX),
					)?;
				}
				db.prepare_cached(
					"INSERT OR REPLACE INTO blobs
					(log, sealed, size, kept, came, written, whole, touched)
					VALUES (?1, ?2, ?3, ?4, ?5, 0, 0, ?5)",
				)?
				.execute(params![row.id, key, offer.size, offer.kept, now])?;
			}
		}
		let most = offer.size.saturating_sub(offset).min(allowed);
		Ok(Some((row.id, payer, offset, most, false)))
	})?;
	let Some((row, payer, from, most, whole)) = begun else {
		return Ok(false);
	};
	if whole {
		return Ok(true);
	}
	let Some(_claim) = Claim::take(&store.shared.writing, (row, key.clone())) else {
		// Another connection writes it now.
		return Ok(false);
	};
	let came = write_part(&path, from, most, reading)?;
	let Came::Bytes { from, count, cut } = came else {
		return Ok(false);
	};
	let end = from + count;
	let sealed = if !cut && end == offer.size {
		Some(hash_of(&path)?)
	} else {
		None
	};
	store.write(|db, work| {
		let updated = db
			.prepare_cached(
				"UPDATE blobs SET written = ?3, touched = ?4 WHERE log = ?1 AND sealed = ?2
				AND whole = 0",
			)?
			.execute(params![row, key, end, now])?;
		count_upload(db, mailbox, payer, count, now)?;
		if updated == 0 {
			// An order or the time deleted the part meanwhile.
			work.files.push(path.clone());
			return Ok(false);
		}
		add_used(db, mailbox, i64::try_from(count).unwrap_or(i64::MAX))?;
		match sealed {
			Some(hash) if hash == offer.sealed => {
				db.prepare_cached(
					"UPDATE blobs SET whole = 1, came = ?3 WHERE log = ?1 AND sealed = ?2",
				)?
				.execute(params![row, key, now])?;
				let kept: bool = db
					.prepare_cached("SELECT kept FROM blobs WHERE log = ?1 AND sealed = ?2")?
					.query_row(params![row, key], |row| row.get(0))?;
				if kept {
					db.prepare_cached("DELETE FROM gone WHERE log = ?1 AND sealed = ?2")?
						.execute(params![row, key])?;
				}
				Ok(true)
			}
			Some(_) => {
				// Bytes that are not the blob's: none of them is kept.
				let freed = delete(store, db, work, mailbox, log.as_bytes(), row, &key)?;
				add_used(db, mailbox, -freed)?;
				Ok(false)
			}
			None => Ok(false),
		}
	})
}

/// Writes at most `most` bytes from `reading` into a part's file at `from`.
fn write_part(
	path: &std::path::Path,
	from: u64,
	most: u64,
	reading: &mut dyn Read,
) -> Result<Came, MailboxError> {
	if let Some(folder) = path.parent() {
		super::private_folder(folder)?;
	}
	let mut options = fs::OpenOptions::new();
	options.write(true).create(true).truncate(false);
	#[cfg(unix)]
	std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
	let mut file = options.open(path)?;
	file.set_len(from)?;
	file.seek(SeekFrom::Start(from))?;
	if most == 0 {
		return Ok(Came::Refused);
	}
	let mut buffer = vec![0; 64 * 1024];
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
	Ok(Came::Bytes { from, count, cut })
}

/// The hash of a file's bytes.
fn hash_of(path: &std::path::Path) -> io::Result<Hash> {
	let mut file = fs::File::open(path)?;
	let mut hasher = Hasher::new();
	let mut buffer = vec![0; 64 * 1024];
	loop {
		let read = file.read(&mut buffer)?;
		if read == 0 {
			return Ok(hasher.finalize());
		}
		hasher.update(&buffer[..read]);
	}
}
