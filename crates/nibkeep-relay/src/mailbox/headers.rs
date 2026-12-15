//! A log's header log, kept in the mailboxes' database: [`SqlHeaderStore`].

use std::borrow::Cow;
use std::collections::BTreeSet;

use nibkeep_base::cbor::{self, FromCbor, ToCbor};
use nibkeep_base::{ChangeId, StatementId};
use nibkeep_log::{Change, HeaderStore, Rejection, SealedPayload, Uploader, WaitingChange};
use rusqlite::types::Type;
use rusqlite::{Connection, OptionalExtension as _, params};

/// The header log of one log of a mailbox, in the tables of a transaction that the caller
/// holds. It counts the bytes that it adds and removes, so that the mailbox's use follows.
pub(super) struct SqlHeaderStore<'c> {
	db: &'c Connection,
	log: i64,
	/// The bytes of headers and payloads added, less those removed.
	pub(super) delta: i64,
}

impl<'c> SqlHeaderStore<'c> {
	pub(super) const fn new(db: &'c Connection, log: i64) -> Self {
		Self { db, log, delta: 0 }
	}
}

/// What the database holds, decoded as what it should be.
pub(super) fn decoded<T: FromCbor>(bytes: &[u8]) -> rusqlite::Result<T> {
	cbor::from_slice(bytes)
		.map_err(|error| rusqlite::Error::FromSqlConversionFailure(0, Type::Blob, Box::new(error)))
}

/// An ID as the database keeps it.
pub(super) fn bytes<T: ToCbor + ?Sized>(value: &T) -> Vec<u8> {
	cbor::to_vec(value)
}

fn length(bytes: &[u8]) -> i64 {
	i64::try_from(bytes.len()).unwrap_or(i64::MAX)
}

impl HeaderStore for SqlHeaderStore<'_> {
	type Error = rusqlite::Error;

	fn accepted(&self, id: ChangeId) -> rusqlite::Result<Option<Cow<'_, Change>>> {
		let header: Option<Vec<u8>> = self
			.db
			.prepare_cached("SELECT header FROM accepted WHERE log = ?1 AND id = ?2")?
			.query_row(params![self.log, bytes(&id)], |row| row.get(0))
			.optional()?;
		header
			.map(|header| decoded::<Change>(&header).map(Cow::Owned))
			.transpose()
	}

	fn depth(&self, id: ChangeId) -> rusqlite::Result<Option<u64>> {
		self.db
			.prepare_cached("SELECT depth FROM accepted WHERE log = ?1 AND id = ?2")?
			.query_row(params![self.log, bytes(&id)], |row| row.get(0))
			.optional()
	}

	fn parents(&self, id: ChangeId) -> rusqlite::Result<Option<Vec<ChangeId>>> {
		if self.depth(id)?.is_none() {
			return Ok(None);
		}
		let mut statement = self
			.db
			.prepare_cached("SELECT parent FROM parents WHERE log = ?1 AND child = ?2")?;
		let parents = statement
			.query_map(params![self.log, bytes(&id)], |row| {
				row.get::<_, Vec<u8>>(0)
			})?
			.map(|parent| decoded(&parent?))
			.collect::<rusqlite::Result<Vec<ChangeId>>>()?;
		Ok(Some(parents))
	}

	fn sealing(&self, statement: StatementId) -> rusqlite::Result<Vec<ChangeId>> {
		let mut query = self
			.db
			.prepare_cached("SELECT change FROM sealing WHERE log = ?1 AND statement = ?2")?;
		query
			.query_map(params![self.log, statement.as_bytes()], |row| {
				row.get::<_, Vec<u8>>(0)
			})?
			.map(|change| decoded(&change?))
			.collect()
	}

	fn accept(&mut self, change: &Change, depth: u64) -> rusqlite::Result<()> {
		let id = bytes(&change.id());
		let header = cbor::to_vec(change);
		let inserted = self
			.db
			.prepare_cached(
				"INSERT OR IGNORE INTO accepted (log, id, header, depth, millis, author)
				VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
			)?
			.execute(params![
				self.log,
				id,
				header,
				depth,
				change.timestamp().millis(),
				change.author().as_bytes(),
			])?;
		if inserted == 0 {
			return Ok(());
		}
		self.delta += length(&header);
		let mut parents = self.db.prepare_cached(
			"INSERT OR IGNORE INTO parents (log, child, parent) VALUES (?1, ?2, ?3)",
		)?;
		for parent in change.parents() {
			parents.execute(params![self.log, id, bytes(parent)])?;
		}
		let mut sealing = self.db.prepare_cached(
			"INSERT OR IGNORE INTO sealing (log, statement, change) VALUES (?1, ?2, ?3)",
		)?;
		for statement in change.sealed().keys() {
			sealing.execute(params![self.log, statement.as_bytes(), id])?;
		}
		Ok(())
	}

	fn rejection(&self, id: ChangeId) -> rusqlite::Result<Option<Rejection>> {
		let code: Option<u8> = self
			.db
			.prepare_cached("SELECT why FROM rejected WHERE log = ?1 AND id = ?2")?
			.query_row(params![self.log, bytes(&id)], |row| row.get(0))
			.optional()?;
		// A reason that this version does not know still rejects.
		Ok(code.map(|code| Rejection::from_code(code).unwrap_or(Rejection::RejectedParent)))
	}

	fn reject(&mut self, id: ChangeId, why: Rejection) -> rusqlite::Result<()> {
		self.db
			.prepare_cached("INSERT OR REPLACE INTO rejected (log, id, why) VALUES (?1, ?2, ?3)")?
			.execute(params![self.log, bytes(&id), why.code()])?;
		Ok(())
	}

	fn waiting(&self, id: ChangeId) -> rusqlite::Result<Option<Cow<'_, WaitingChange>>> {
		let row: Option<(Vec<u8>, Vec<u8>, u64)> = self
			.db
			.prepare_cached(
				"SELECT header, uploader, since FROM waiting WHERE log = ?1 AND id = ?2",
			)?
			.query_row(params![self.log, bytes(&id)], |row| {
				Ok((row.get(0)?, row.get(1)?, row.get(2)?))
			})
			.optional()?;
		row.map(|(header, uploader, since)| {
			Ok(Cow::Owned(WaitingChange {
				change: decoded(&header)?,
				uploader: Uploader(uploader.as_slice().try_into().map_err(|_| {
					rusqlite::Error::FromSqlConversionFailure(
						1,
						Type::Blob,
						"an uploader that is not 32 bytes".into(),
					)
				})?),
				since,
			}))
		})
		.transpose()
	}

	fn wait(&mut self, waiting: &WaitingChange) -> rusqlite::Result<()> {
		let change = &waiting.change;
		let id = bytes(&change.id());
		let mut deepest = 0_u64;
		for parent in change.parents() {
			let depth: Option<u64> = self
				.db
				.prepare_cached(
					"SELECT depth FROM accepted WHERE log = ?1 AND id = ?2
					UNION ALL SELECT depth FROM waiting WHERE log = ?1 AND id = ?2",
				)?
				.query_row(params![self.log, bytes(parent)], |row| row.get(0))
				.optional()?;
			deepest = deepest.max(depth.unwrap_or(0));
		}
		let header = cbor::to_vec(change);
		let inserted = self
			.db
			.prepare_cached(
				"INSERT OR IGNORE INTO waiting
				(log, id, header, depth, millis, author, uploader, since)
				VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
			)?
			.execute(params![
				self.log,
				id,
				header,
				deepest + 1,
				change.timestamp().millis(),
				change.author().as_bytes(),
				waiting.uploader.0,
				waiting.since,
			])?;
		if inserted == 0 {
			return Ok(());
		}
		self.delta += length(&header);
		let mut on = self.db.prepare_cached(
			"INSERT OR IGNORE INTO waiting_on (log, parent, child) VALUES (?1, ?2, ?3)",
		)?;
		for parent in change.parents() {
			on.execute(params![self.log, bytes(parent), id])?;
		}
		Ok(())
	}

	fn unwait(&mut self, id: ChangeId) -> rusqlite::Result<Option<WaitingChange>> {
		let Some(waiting) = self.waiting(id)?.map(Cow::into_owned) else {
			return Ok(None);
		};
		let key = bytes(&id);
		self.db
			.prepare_cached("DELETE FROM waiting WHERE log = ?1 AND id = ?2")?
			.execute(params![self.log, key])?;
		self.db
			.prepare_cached("DELETE FROM waiting_on WHERE log = ?1 AND child = ?2")?
			.execute(params![self.log, key])?;
		self.delta -= length(&cbor::to_vec(&waiting.change));
		Ok(Some(waiting))
	}

	fn waiting_on(&self, parent: ChangeId) -> rusqlite::Result<Vec<ChangeId>> {
		let mut query = self
			.db
			.prepare_cached("SELECT child FROM waiting_on WHERE log = ?1 AND parent = ?2")?;
		let children = query
			.query_map(params![self.log, bytes(&parent)], |row| {
				row.get::<_, Vec<u8>>(0)
			})?
			.map(|child| decoded(&child?))
			.collect::<rusqlite::Result<BTreeSet<ChangeId>>>()?;
		Ok(children.into_iter().collect())
	}

	fn waiting_from(&self, uploader: Uploader) -> rusqlite::Result<usize> {
		self.db
			.prepare_cached("SELECT COUNT(*) FROM waiting WHERE log = ?1 AND uploader = ?2")?
			.query_row(params![self.log, uploader.0], |row| row.get(0))
	}

	fn waiting_until(&self, until: u64) -> rusqlite::Result<Vec<ChangeId>> {
		let mut query = self.db.prepare_cached(
			"SELECT id FROM waiting WHERE log = ?1 AND since <= ?2 ORDER BY since, id",
		)?;
		query
			.query_map(params![self.log, until], |row| row.get::<_, Vec<u8>>(0))?
			.map(|id| decoded(&id?))
			.collect()
	}

	fn payload(&self, id: ChangeId) -> rusqlite::Result<Option<Cow<'_, SealedPayload>>> {
		let payload: Option<Vec<u8>> = self
			.db
			.prepare_cached("SELECT payload FROM payloads WHERE log = ?1 AND id = ?2")?
			.query_row(params![self.log, bytes(&id)], |row| row.get(0))
			.optional()?;
		payload
			.map(|payload| decoded(&payload).map(Cow::Owned))
			.transpose()
	}

	fn has_payload(&self, id: ChangeId) -> rusqlite::Result<bool> {
		self.db
			.prepare_cached("SELECT EXISTS (SELECT 1 FROM payloads WHERE log = ?1 AND id = ?2)")?
			.query_row(params![self.log, bytes(&id)], |row| row.get(0))
	}

	fn keep_payload(&mut self, id: ChangeId, payload: &SealedPayload) -> rusqlite::Result<()> {
		let encoded = cbor::to_vec(payload);
		let inserted = self
			.db
			.prepare_cached(
				"INSERT OR IGNORE INTO payloads (log, id, payload) VALUES (?1, ?2, ?3)",
			)?
			.execute(params![self.log, bytes(&id), encoded])?;
		if inserted > 0 {
			self.delta += length(&encoded);
		}
		Ok(())
	}

	fn drop_payload(&mut self, id: ChangeId) -> rusqlite::Result<()> {
		let key = bytes(&id);
		let size: Option<i64> = self
			.db
			.prepare_cached("SELECT LENGTH(payload) FROM payloads WHERE log = ?1 AND id = ?2")?
			.query_row(params![self.log, key], |row| row.get(0))
			.optional()?;
		if let Some(size) = size {
			self.db
				.prepare_cached("DELETE FROM payloads WHERE log = ?1 AND id = ?2")?
				.execute(params![self.log, key])?;
			self.delta -= size;
		}
		Ok(())
	}
}
