//! Log files of version 1, which held each change whole, as its canonical encoding, in a table
//! whose rows moved to the end when they changed. A program that has the space alone writes such
//! a file anew, in the layout of today ([storage]); one that is damaged is repaired instead,
//! which writes it anew too. Copies of a replica may hold such files for as long as they are
//! kept, and are read as they are.
//!
//! [storage]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/storage.md#log-file-version-1

use std::fs::File;
use std::io::{self, Read as _};
use std::path::Path;

use nibkeep_base::cbor::{self, Value as Cbor};
use nibkeep_base::{Hash, SpaceId, StatementId};
use nibkeep_crypto::Key;
use nibkeep_log::{
	Accepted, Change, ChangeId, History as _, Parcel, Says, SealedPayload, SpaceKeys,
	WrappedBlobKey, WrappedChangeKey,
};
use rusqlite::types::Value;
use rusqlite::{Connection, OpenFlags, Row};

use crate::StoreError;
use crate::file::{
	APPLICATION_ID, BUSY_TIMEOUT, DEVICE_TABLES, LogFile, TAG_CONTEXT, VERSION_1, Writes, database,
	hash, payload_from, statement_id, status_from,
};
use crate::salvage::{Salvage, rows_of};

/// How many changes go into the new file in one transaction.
const TOGETHER: usize = 10_000;

/// The tables whose rows are as they were, besides those of what the device alone knows.
const SAME: [&str; 2] = ["purged", "wrapped_keys"];

/// Whether the file at `path` is a log file of version 1. A file that does not say is not one:
/// whoever opens it next tells what it is.
pub(crate) fn is_one(path: &Path) -> bool {
	match versions_in_header(path) {
		Ok((APPLICATION_ID, version)) if version > 0 => version == VERSION_1,
		// The first page of a file just made may be in its write-ahead log alone.
		Ok(_) => versions(path).is_ok_and(|found| found == (APPLICATION_ID, VERSION_1)),
		Err(_) => false,
	}
}

/// The application ID and the version that the header of the database at `path` says, without
/// opening it, which every opening of a space would take: a log file keeps its version for as
/// long as it lives.
fn versions_in_header(path: &Path) -> io::Result<(i64, i64)> {
	let mut header = [0; 72];
	let mut file = File::open(path)?;
	match file.read_exact(&mut header) {
		Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok((0, 0)),
		read => read?,
	}
	let number = |at: usize| {
		let mut bytes = [0; 4];
		bytes.copy_from_slice(&header[at..at + 4]);
		i64::from(i32::from_be_bytes(bytes))
	};
	Ok((number(68), number(60)))
}

/// The application ID and the version of the database at `path`.
fn versions(path: &Path) -> rusqlite::Result<(i64, i64)> {
	let connection = Connection::open_with_flags(
		path,
		OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
	)?;
	connection.busy_timeout(BUSY_TIMEOUT)?;
	Ok((
		connection.query_row("PRAGMA application_id", [], |row| row.get(0))?,
		connection.query_row("PRAGMA user_version", [], |row| row.get(0))?,
	))
}

/// The change in the row with this sequence, with its sealed payload, if both decode. Neither
/// is checked.
pub(crate) fn change(
	connection: &Connection,
	sequence: i64,
) -> Option<(Change, Option<SealedPayload>)> {
	let (encoded, payload): (Vec<u8>, Option<Vec<u8>>) = connection
		.prepare_cached("SELECT change, payload FROM changes WHERE sequence = ?1")
		.and_then(|mut query| query.query_row([sequence], |row| Ok((row.get(0)?, row.get(1)?))))
		.ok()?;
	let change = cbor::from_slice(&encoded).ok()?;
	Some((change, payload_from(payload).ok().flatten()))
}

/// Turns a row of the table `kept` into one of today, whose changes say that they have no
/// recipe; `None` if it does not have its form.
pub(crate) fn kept_row(row: &mut [Value]) -> Option<()> {
	let [Value::Integer(kind), _, _, Value::Blob(part), _] = row else {
		return None;
	};
	if *kind == 0 {
		let Ok(Cbor::Array(mut items)) = cbor::decode(part) else {
			return None;
		};
		if items.len() != 3 {
			return None;
		}
		items.push(Cbor::Null);
		*part = cbor::encode(&Cbor::Array(items));
	}
	Some(())
}

/// The error for a row that is not as a replica wrote it.
fn damaged(what: &str) -> StoreError {
	StoreError::Damaged(format!("the log file of version 1: {what}"))
}

/// The columns of a change's row, in the order that [`Old::read`] reads them.
const COLUMNS: &str = "id, change, tag, payload, depth, status";

/// A change's row.
struct Old {
	id: Vec<u8>,
	change: Vec<u8>,
	tag: Vec<u8>,
	payload: Option<Vec<u8>>,
	depth: Option<i64>,
	status: Option<i64>,
}

impl Old {
	fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
		Ok(Self {
			id: row.get(0)?,
			change: row.get(1)?,
			tag: row.get(2)?,
			payload: row.get(3)?,
			depth: row.get(4)?,
			status: row.get(5)?,
		})
	}

	/// The change, checked against its ID and the tag that the replica stored it with.
	fn change(&self, tags: &Key) -> Result<Change, StoreError> {
		if !tags.verify_tag(&self.change, &self.tag) {
			return Err(damaged("a change was not stored by this device"));
		}
		let change: Change =
			cbor::from_slice(&self.change).map_err(|_| damaged("a change does not read"))?;
		if change.id().hash().to_multihash() != self.id {
			return Err(damaged("a change does not have its ID"));
		}
		Ok(change)
	}
}

/// Writes what the log file `old` holds into `new`, an empty log file of today: every change,
/// with what became of it, and everything else that the file held. Each tag vouches for its
/// change, so no signature is checked again. The keys of the changes are wrapped as every
/// replica wraps them now, those that `keys` open.
///
/// # Errors
///
/// Returns [`StoreError::Damaged`] if a row does not read or is not as the replica wrote it, for
/// a repair, which takes in the others.
pub(crate) fn write_anew(
	old: &Salvage,
	new: &mut LogFile,
	space: SpaceId,
	keys: &SpaceKeys,
	storage: &Key,
) -> Result<(), StoreError> {
	let tags = storage.derive(TAG_CONTEXT);
	let from = old.connection();
	new.begin()?;
	write_changes(from, new, keys, &tags)?;
	let mut query = from
		.prepare("SELECT statement, change FROM holders")
		.map_err(database)?;
	let mut holders = query.query([]).map_err(database)?;
	while let Some(row) = holders.next().map_err(database)? {
		let read =
			(|| -> rusqlite::Result<(Vec<u8>, Vec<u8>)> { Ok((row.get(0)?, row.get(1)?)) })();
		let (statement, change) = read.map_err(database)?;
		let statement: StatementId = statement_id(&statement)?;
		new.set_holder(statement, ChangeId::from_hash(hash(&change)?))?;
	}
	for table in SAME.into_iter().chain(DEVICE_TABLES) {
		let (mut rows, error) = rows_of(from, table);
		if let Some(error) = error {
			return Err(database(error));
		}
		if table == "kept" {
			for row in &mut rows {
				kept_row(row).ok_or_else(|| damaged("a part kept from a purge"))?;
			}
		}
		new.take_rows(table, &rows)?;
	}
	write_blob_keys(from, new, space, keys)?;
	new.commit()
}

/// Writes the wrapped keys of sealed blobs, each with what it says, as far as `keys` open it, in
/// the transaction that has begun.
fn write_blob_keys(
	from: &Connection,
	new: &mut LogFile,
	space: SpaceId,
	keys: &SpaceKeys,
) -> Result<(), StoreError> {
	let mut query = from
		.prepare("SELECT sealed, wrapped_key FROM blob_keys ORDER BY sealed")
		.map_err(database)?;
	let mut rows = query.query([]).map_err(database)?;
	let mut of_one: Vec<(WrappedBlobKey, Says)> = Vec::new();
	let mut last: Option<Hash> = None;
	while let Some(row) = rows.next().map_err(database)? {
		let read =
			(|| -> rusqlite::Result<(Vec<u8>, Vec<u8>)> { Ok((row.get(0)?, row.get(1)?)) })();
		let (sealed, encoded) = read.map_err(database)?;
		let sealed = hash(&sealed)?;
		if let Some(last) = last.filter(|last| *last != sealed) {
			new.set_blob_keys(last, &of_one)?;
			of_one.clear();
		}
		last = Some(sealed);
		let wrapped: WrappedBlobKey =
			cbor::from_slice(&encoded).map_err(|_| damaged("a key of a blob does not read"))?;
		let says = wrapped.says(space, &sealed, keys);
		of_one.push((wrapped, says));
	}
	if let Some(last) = last {
		new.set_blob_keys(last, &of_one)?;
	}
	Ok(())
}

/// Writes the changes, in the transaction that has begun, and in others where they are many.
fn write_changes(
	from: &Connection,
	new: &mut LogFile,
	keys: &SpaceKeys,
	tags: &Key,
) -> Result<(), StoreError> {
	let mut wrapped = from
		.prepare("SELECT wrapped_key FROM change_keys WHERE change = ?1")
		.map_err(database)?;
	let mut keys_of = |change: &Change| -> Result<Vec<WrappedChangeKey>, StoreError> {
		let encoded: Vec<Vec<u8>> = wrapped
			.query_map([change.id().hash().to_multihash()], |row| row.get(0))
			.and_then(Iterator::collect)
			.map_err(database)?;
		let stored: Vec<WrappedChangeKey> = encoded
			.iter()
			.map(|key| cbor::from_slice(key).map_err(|_| damaged("a change key")))
			.collect::<Result<_, _>>()?;
		// One that opens is the change's, and all that the replica needs.
		let good = stored.iter().find_map(|key| key.rewrapped(change, keys));
		Ok(good.map_or(stored, |good| vec![good]))
	};
	// A change is later than those it builds on, so they come before it.
	let mut query = from
		.prepare(&format!(
			"SELECT {COLUMNS} FROM changes WHERE status IS NOT NULL ORDER BY millis, counter, id"
		))
		.map_err(database)?;
	let mut rows = query.query([]).map_err(database)?;
	let mut written = 0_usize;
	while let Some(row) = rows.next().map_err(database)? {
		let row = Old::read(row).map_err(database)?;
		let change = row.change(tags)?;
		let payload = payload_from(row.payload)?;
		if payload
			.as_ref()
			.is_some_and(|payload| payload.hash() != *change.payload_hash())
		{
			return Err(damaged("a sealed payload is not its change's"));
		}
		new.add(&Accepted {
			depth: row
				.depth
				.and_then(|depth| u64::try_from(depth).ok())
				.ok_or_else(|| damaged("a change's depth"))?,
			payload,
			recipe: None,
			keys: keys_of(&change)?,
			status: status_from(row.status.unwrap_or(-1))?,
			change,
		})?;
		written += 1;
		if written.is_multiple_of(TOGETHER) {
			new.commit()?;
			new.begin()?;
		}
	}
	drop(rows);
	let mut query = from
		.prepare(&format!(
			"SELECT {COLUMNS} FROM changes WHERE status IS NULL"
		))
		.map_err(database)?;
	let mut rows = query.query([]).map_err(database)?;
	let mut waiting = Vec::new();
	while let Some(row) = rows.next().map_err(database)? {
		let row = Old::read(row).map_err(database)?;
		let change = row.change(tags)?;
		waiting.push(Parcel {
			payload: payload_from(row.payload)?,
			recipe: None,
			keys: keys_of(&change)?,
			change,
		});
	}
	new.save(&Writes {
		changes: waiting,
		..Writes::default()
	})
}
