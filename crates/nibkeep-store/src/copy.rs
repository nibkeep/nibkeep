//! Reading what a copy of a replica holds, which another computer may have written, as
//! untrusted as what another replica sends: its log file, copied with its write-ahead log
//! into a private folder and read there with SQLite's defensive settings, and its sealed
//! blobs (technical design: copies of a replica). Nothing of the copy is written to.

use std::cell::OnceCell;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use nibkeep_base::{Hash, SpaceId, StatementId};
use nibkeep_log::{Parcel, WrappedBlobKey, WrappedKey};
use rusqlite::config::DbConfig;
use rusqlite::{Connection, OpenFlags};

use crate::StoreError;
use crate::blobs::{HeldBlob, blob_directory, place_in};
use crate::file::{APPLICATION_ID, database, hash, statement_id};
use crate::salvage::{Layout, Place, change_at};
use crate::small::DATABASE;

/// The tables that a log file has, which a copy's must have, as tables.
const TABLES: &[&str] = &["changes", "change_keys", "wrapped_keys", "blob_keys"];

/// Those that a log file has besides, since each accepted change is taken apart in it.
const TABLES_APART: &[&str] = &["authors", "lines", "epochs", "waiting", "recipes"];

/// How many times the copy's files are copied again while they keep changing.
const TRIES: usize = 5;

/// What a copy's log holds, item by item.
#[derive(Debug)]
pub enum CopiedItem {
	/// A change, with its sealed payload and wrapped keys if the copy holds them, boxed, as
	/// it is much larger than the other items.
	Change(Box<Parcel>),
	/// A wrapped key of a secret statement.
	RecordKey(StatementId, WrappedKey),
	/// A wrapped key of a blob, by the blob's sealed hash.
	BlobKey(Hash, WrappedBlobKey),
	/// A sealed blob that the copy keeps a key for, and may hold ([`CopiedBlobs::open`]), by
	/// its sealed hash.
	Blob(Hash),
}

/// The sealed blobs of a copy of a replica, which its spaces share. The large ones are read
/// from its files, and the small ones from a private copy of its database, made once one is
/// asked for that is in no file.
pub struct CopiedBlobs {
	/// The copy's folder.
	replica: PathBuf,
	/// A folder of the caller's own, for the private copy.
	private: PathBuf,
	/// The private copy, once it was made: `None` if the copy has no such database, or one
	/// that does not read.
	small: OnceCell<Option<Connection>>,
}

impl CopiedBlobs {
	/// Those of the copy in the folder `replica`. `private` is a folder of the caller's own,
	/// for a private copy of the small ones, which the caller deletes after this is dropped.
	#[must_use]
	pub const fn of(replica: PathBuf, private: PathBuf) -> Self {
		Self {
			replica,
			private,
			small: OnceCell::new(),
		}
	}

	/// Opens a sealed blob of the copy, if it holds it. Its bytes are as untrusted as the rest
	/// of the copy, until they are checked against its sealed hash.
	#[must_use]
	pub fn open(&self, sealed: &Hash) -> Option<HeldBlob> {
		if let Ok(file) = fs::File::open(place_in(&blob_directory(&self.replica), sealed)) {
			return Some(HeldBlob::file(file));
		}
		let small = self.small.get_or_init(|| {
			let database = self.replica.join(DATABASE);
			if !database.is_file() {
				return None;
			}
			let copied = snapshot(&database, &self.private).ok()?;
			open_untrusted(&copied, &["blobs"]).ok()
		});
		small
			.as_ref()?
			.prepare_cached("SELECT bytes FROM blobs WHERE sealed = ?1")
			.and_then(|mut find| find.query_row([sealed.to_multihash()], |row| row.get(0)))
			.ok()
			.map(HeldBlob::small)
	}
}

/// Reads what a copy of a replica holds in one space, whose log file is `log`, item by item:
/// the changes in the order the copy got them, which gives each before what builds on it, then
/// the keys of statements and blobs, then which sealed blobs it has keys for. The log file and its write-ahead
/// log are copied together into `private`, a folder of the caller's own, again if they
/// changed meanwhile, and read there, never trusting their schema. Neither the change's tags,
/// which only the copy's keys check, nor anything else is trusted: `take` checks each item,
/// as it checks what another replica sends.
///
/// # Errors
///
/// Returns an error if the log file cannot be copied, is not a log file, or fails SQLite's
/// check of its integrity; or what `take` returns.
pub fn take_copied_log<E: From<StoreError>>(
	log: &Path,
	space: SpaceId,
	private: &Path,
	take: &mut dyn FnMut(CopiedItem) -> Result<(), E>,
) -> Result<(), E> {
	let copied = snapshot(log, private)?;
	let connection = open_untrusted(&copied, TABLES)?;
	let layout = Layout::of(&connection).map_err(database)?;
	if layout == Layout::Apart {
		has_tables(&connection, TABLES_APART)?;
	}
	read_changes(&connection, layout, space, take)?;
	read_items(&connection, take)
}

/// Reads the changes of a copy's log, opened as [`open_untrusted`] opens it: those that it
/// accepted, in the order it did, then those that wait for their parents. A row that does not go
/// together, or not to the change whose ID it has, gives nothing.
fn read_changes<E: From<StoreError>>(
	connection: &Connection,
	layout: Layout,
	space: SpaceId,
	take: &mut dyn FnMut(CopiedItem) -> Result<(), E>,
) -> Result<(), E> {
	let sql = match layout {
		Layout::Whole => "SELECT sequence, id FROM changes ORDER BY sequence",
		Layout::Apart => "SELECT n, id FROM changes ORDER BY n",
	};
	let mut changes = connection.prepare(sql).map_err(database)?;
	let mut rows = changes.query([]).map_err(database)?;
	while let Some(row) = rows.next().map_err(database)? {
		let n: i64 = row.get(0).map_err(database)?;
		let id: Vec<u8> = row.get(1).map_err(database)?;
		// In what order they were made does not matter here.
		let Some(parcel) = change_at(connection, layout, space, &Place::Accepted(0, 0, n)) else {
			continue;
		};
		let own = match layout {
			Layout::Whole => parcel.id().hash().to_multihash(),
			Layout::Apart => parcel.id().hash().digest().to_vec(),
		};
		if own == id {
			take(CopiedItem::Change(Box::new(parcel)))?;
		}
	}
	if layout == Layout::Whole {
		return Ok(());
	}
	let mut waiting = connection
		.prepare("SELECT id FROM waiting")
		.map_err(database)?;
	let mut rows = waiting.query([]).map_err(database)?;
	while let Some(row) = rows.next().map_err(database)? {
		let id: Vec<u8> = row.get(0).map_err(database)?;
		let place = Place::Beside(id.clone());
		if let Some(parcel) = change_at(connection, layout, space, &place)
			&& parcel.id().hash().to_multihash() == id
		{
			take(CopiedItem::Change(Box::new(parcel)))?;
		}
	}
	Ok(())
}

/// Reads what a copy's log holds besides its changes.
fn read_items<E: From<StoreError>>(
	connection: &Connection,
	take: &mut dyn FnMut(CopiedItem) -> Result<(), E>,
) -> Result<(), E> {
	let mut statements = connection
		.prepare("SELECT statement, wrapped_key FROM wrapped_keys")
		.map_err(database)?;
	let mut rows = statements.query([]).map_err(database)?;
	while let Some(row) = rows.next().map_err(database)? {
		let statement: Vec<u8> = row.get(0).map_err(database)?;
		let encoded: Vec<u8> = row.get(1).map_err(database)?;
		if let (Ok(statement), Ok(key)) = (
			statement_id(&statement),
			nibkeep_base::cbor::from_slice(&encoded),
		) {
			take(CopiedItem::RecordKey(statement, key))?;
		}
	}
	drop(rows);
	let mut blob_keys = connection
		.prepare("SELECT sealed, wrapped_key FROM blob_keys")
		.map_err(database)?;
	let mut rows = blob_keys.query([]).map_err(database)?;
	while let Some(row) = rows.next().map_err(database)? {
		let sealed: Vec<u8> = row.get(0).map_err(database)?;
		let encoded: Vec<u8> = row.get(1).map_err(database)?;
		if let (Ok(sealed), Ok(key)) = (hash(&sealed), nibkeep_base::cbor::from_slice(&encoded)) {
			take(CopiedItem::BlobKey(sealed, key))?;
		}
	}
	drop(rows);
	// The copy's sealed blobs of the space: those it keeps keys for.
	let mut keyed = connection
		.prepare("SELECT DISTINCT sealed FROM blob_keys ORDER BY sealed")
		.map_err(database)?;
	let mut rows = keyed.query([]).map_err(database)?;
	while let Some(row) = rows.next().map_err(database)? {
		let sealed: Vec<u8> = row.get(0).map_err(database)?;
		if let Ok(sealed) = hash(&sealed) {
			take(CopiedItem::Blob(sealed))?;
		}
	}
	Ok(())
}

/// What tells that a file changed: its length and when it was last written.
fn stamp(path: &Path) -> Option<(u64, SystemTime)> {
	let metadata = fs::metadata(path).ok()?;
	Some((metadata.len(), metadata.modified().ok()?))
}

/// Copies a database, a copy's log file or that of its small blobs, with its write-ahead log
/// into `private`, again while either changes meanwhile, a few times at most: a program that
/// syncs the copy's folder may be writing them. Returns the private copy.
fn snapshot(file: &Path, private: &Path) -> Result<PathBuf, StoreError> {
	let wal = with_suffix(file, "-wal");
	let copied = private.join("copied.sqlite");
	let copied_wal = with_suffix(&copied, "-wal");
	fs::create_dir_all(private)?;
	for _ in 0..TRIES {
		let before = (stamp(file), stamp(&wal));
		for stale in [&copied, &copied_wal, &with_suffix(&copied, "-shm")] {
			let _ = fs::remove_file(stale);
		}
		fs::copy(file, &copied)?;
		if wal.exists() {
			fs::copy(&wal, &copied_wal)?;
		}
		if (stamp(file), stamp(&wal)) == before {
			break;
		}
	}
	Ok(copied)
}

/// A path with a suffix after its file name, as SQLite names a database's other files.
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
	let mut name = path.as_os_str().to_owned();
	name.push(suffix);
	PathBuf::from(name)
}

/// Opens a database that another computer may have written, so that nothing in it runs:
/// SQLite's defensive mode, no triggers or views, a schema it does not trust, and a check
/// of its integrity and of its `tables` before anything is read.
fn open_untrusted(path: &Path, tables: &[&str]) -> Result<Connection, StoreError> {
	let connection = Connection::open_with_flags(
		path,
		OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
	)
	.map_err(database)?;
	for (setting, on) in [
		(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true),
		(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false),
		(DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER, false),
		(DbConfig::SQLITE_DBCONFIG_ENABLE_VIEW, false),
		(DbConfig::SQLITE_DBCONFIG_ENABLE_QPSG, true),
	] {
		connection.set_db_config(setting, on).map_err(database)?;
	}
	let application_id: i64 = connection
		.query_row("PRAGMA application_id", [], |row| row.get(0))
		.map_err(database)?;
	if application_id != APPLICATION_ID {
		return Err(StoreError::Damaged(
			"the copy's file is no file of a replica".to_owned(),
		));
	}
	let check: String = connection
		.query_row("PRAGMA quick_check", [], |row| row.get(0))
		.map_err(database)?;
	if check != "ok" {
		return Err(StoreError::Damaged(format!(
			"the copy's file is damaged: {check}"
		)));
	}
	has_tables(&connection, tables)?;
	// Such a file has tables and indexes only: a trigger or a view would run when it is used.
	let others: i64 = connection
		.query_row(
			"SELECT count(*) FROM sqlite_schema WHERE type NOT IN ('table', 'index')",
			[],
			|row| row.get(0),
		)
		.map_err(database)?;
	if others > 0 {
		return Err(StoreError::Damaged(
			"the copy's file has triggers or views, which no file of a replica has".to_owned(),
		));
	}
	Ok(connection)
}

/// Checks that a database that another computer may have written has these tables, as tables.
fn has_tables(connection: &Connection, tables: &[&str]) -> Result<(), StoreError> {
	for table in tables {
		let kind: Option<String> = connection
			.query_row(
				"SELECT type FROM sqlite_schema WHERE name = ?1",
				[table],
				|row| row.get(0),
			)
			.ok();
		if kind.as_deref() != Some("table") {
			return Err(StoreError::Damaged(format!(
				"the copy's file has no table {table}"
			)));
		}
	}
	Ok(())
}
