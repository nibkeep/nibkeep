//! Backups of the mailboxes, which a relay copies while it runs, and moves of one mailbox
//! between relays: an export of its rows and blobs, which another relay imports. The
//! operator also deletes a mailbox at once.
//!
//! An export copies rows by the columns that the database lists, so that it carries what a
//! later version adds: a table with a `mailbox` column by that column, and one with a `log`
//! column by the logs of the mailbox, whose rows the import numbers anew. A table with
//! neither is the relay's own, as are those of [`LEFT_OUT`].

use std::collections::HashMap;
use std::fs;
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};

use nibkeep_base::{Hash, Hasher, MailboxId};
use rusqlite::types::Value;
use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior, params};

use super::headers::decoded;
use super::objects::{self, Place, Read};
use super::schema::{self, OLDEST, VERSION};
use super::{
	BLOBS, DATABASE, ENDPOINT_KEY, MailboxError, MailboxStore, PRESENT, hex, private_file,
	private_folder, recount,
};

/// The database of a mailbox's export, beside its folder [`BLOBS`].
pub const EXPORT: &str = "mailbox.sqlite";

/// The tables that an export leaves out: the guest passes, guests, endpoints and the day's
/// uploads, which last an hour or a day; the closed mailboxes; what each mailbox took and
/// gave there, which is the exporting relay's to count; and what names the objects of its
/// bucket.
const LEFT_OUT: [&str; 8] = [
	"passes",
	"guests",
	"endpoints",
	"uploads",
	"closed",
	"usage",
	"in_bucket",
	"objects_out",
];

/// Why a backup, an export or an import failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum TransferError {
	/// The mailboxes' database, files or bucket failed.
	#[error(transparent)]
	Store(#[from] MailboxError),
	/// The folder to copy to holds files already.
	#[error("{0} is not empty: give a new folder, or an empty one")]
	NotEmpty(PathBuf),
	/// The folder's path is not one that the database takes.
	#[error("{0} is not a path of UTF-8 text")]
	Path(PathBuf),
	/// The relay keeps no such mailbox.
	#[error("this relay keeps no mailbox {0}")]
	NotKept(MailboxId),
	/// The relay that imports keeps the mailbox already.
	#[error("this relay keeps the mailbox {0} already")]
	Kept(MailboxId),
	/// An order or the operator closed the mailbox on the relay that imports.
	#[error("the mailbox {0} was closed on this relay, which takes it no more")]
	Closed(MailboxId),
	/// The folder holds no export of a mailbox.
	#[error("{0} holds no export of a mailbox")]
	NotAnExport(PathBuf),
	/// The export was made by a relay whose database is of another version.
	#[error("the export's database is of version {0}, and this relay's of version {VERSION}")]
	Version(i64),
}

impl From<rusqlite::Error> for TransferError {
	fn from(error: rusqlite::Error) -> Self {
		Self::Store(error.into())
	}
}

impl From<io::Error> for TransferError {
	fn from(error: io::Error) -> Self {
		Self::Store(error.into())
	}
}

/// What a backup copied.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Backup {
	/// The blobs' files that it copied, whole or parts.
	pub files: usize,
	/// Their bytes.
	pub bytes: u64,
	/// The whole blobs whose bytes the bucket holds: the copy names their objects, which
	/// stay there.
	pub in_bucket: u64,
	/// The blobs whose files went while it copied, which the copy holds no more.
	pub went: usize,
}

/// What an export copied.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Exported {
	/// The mailbox's logs.
	pub logs: usize,
	/// Its blobs, whole or parts, from the folder or the bucket.
	pub blobs: usize,
	/// Their bytes.
	pub bytes: u64,
	/// The blobs whose bytes went while it copied, or were lost, which the export holds no
	/// more: the relay that imports it asks for them again. The relay that exports drops
	/// them only as it reads them itself.
	pub lost: usize,
}

/// What an import took.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Imported {
	/// The mailbox.
	pub mailbox: MailboxId,
	/// Its logs.
	pub logs: usize,
	/// Its blobs, whole or parts.
	pub blobs: usize,
	/// Their bytes.
	pub bytes: u64,
	/// The blobs whose bytes the export lacked or held wrong, which the mailbox asks for
	/// again.
	pub dropped: usize,
}

/// A blob as a copy lists it: its space, its log's row, its sealed hash, and the length of
/// its bytes, which is its size once whole.
struct Listed {
	space: Vec<u8>,
	log: i64,
	sealed: Vec<u8>,
	length: u64,
	whole: bool,
}

impl MailboxStore {
	/// Copies the mailboxes to `folder`, new or empty, while the relay runs: the database as it
	/// is at one moment, the endpoint's key, and the blobs' files. Objects of the bucket stay
	/// there, and the copy names them. A relay started on the copy, with the same bucket, is
	/// the relay as it was then.
	///
	/// # Errors
	///
	/// Returns an error if the folder is not empty, or the database or a file fails; what it
	/// copied is removed again.
	pub fn backup(&self, folder: &Path) -> Result<Backup, TransferError> {
		let fresh = Fresh::make(folder)?;
		let copy = fresh.path.join(DATABASE);
		empty_private_file(&copy)?;
		let path = copy
			.to_str()
			.ok_or_else(|| TransferError::Path(copy.clone()))?;
		self.lock().execute("VACUUM INTO ?1", [path])?;
		// Opened to write, as Windows flushes no file opened only to read.
		fs::OpenOptions::new().write(true).open(&copy)?.sync_all()?;
		let key = self.shared.folder.join(ENDPOINT_KEY);
		match fs::File::open(&key) {
			Ok(mut file) => {
				copy_bytes(&mut file, &fresh.path.join(ENDPOINT_KEY), u64::MAX)?;
			}
			Err(error) if error.kind() == io::ErrorKind::NotFound => {}
			Err(error) => return Err(error.into()),
		}
		let blobs = fresh.path.join(BLOBS);
		private_folder(&blobs)?;
		private_file(&blobs.join(PRESENT))?;
		let db = Connection::open(&copy)?;
		let mut backup = Backup::default();
		let mut emptied = Vec::new();
		let listed: Vec<(Vec<u8>, Listed, Option<String>)> = {
			let mut query = db.prepare(
				"SELECT l.mailbox, l.log, b.log, b.sealed, b.size, b.written, b.whole,
					(SELECT object FROM in_bucket AS i WHERE i.log = b.log AND i.sealed = b.sealed)
				FROM blobs AS b JOIN logs AS l ON l.id = b.log",
			)?;
			let rows = query.query_map([], |row| {
				let whole: bool = row.get(6)?;
				let length: i64 = if whole { row.get(4)? } else { row.get(5)? };
				Ok((
					row.get(0)?,
					Listed {
						space: row.get(1)?,
						log: row.get(2)?,
						sealed: row.get(3)?,
						length: u64::try_from(length).unwrap_or(0),
						whole,
					},
					row.get(7)?,
				))
			})?;
			rows.collect::<Result<_, _>>()?
		};
		for (mailbox, blob, object) in listed {
			if object.is_some() {
				continue;
			}
			let from = self.blob_path(&mailbox, &blob.space, &blob.sealed);
			let to = fresh
				.path
				.join(BLOBS)
				.join(hex(&mailbox))
				.join(hex(&blob.space))
				.join(hex(&blob.sealed));
			let copied = match fs::File::open(&from) {
				Ok(mut file) => copy_bytes(&mut file, &to, blob.length)?.1 == blob.length,
				Err(error) if error.kind() == io::ErrorKind::NotFound => false,
				Err(error) => return Err(error.into()),
			};
			if copied {
				backup.files += 1;
				backup.bytes += blob.length;
				continue;
			}
			let _ = fs::remove_file(&to);
			// A whole blob that the mover took to the bucket meanwhile is there.
			let moved = if blob.whole {
				self.read(|live| Ok(objects::object_of(live, blob.log, &blob.sealed)?))?
			} else {
				None
			};
			if let Some(object) = moved {
				db.execute(
					"INSERT INTO in_bucket (log, sealed, object) VALUES (?1, ?2, ?3)",
					params![blob.log, blob.sealed, object],
				)?;
				db.execute("DELETE FROM objects_out WHERE object = ?1", [object])?;
			} else {
				db.execute(
					"DELETE FROM blobs WHERE log = ?1 AND sealed = ?2",
					params![blob.log, blob.sealed],
				)?;
				emptied.push(mailbox);
				backup.went += 1;
			}
		}
		emptied.sort();
		emptied.dedup();
		for mailbox in emptied {
			recount(&db, &mailbox)?;
		}
		backup.in_bucket = db.query_row("SELECT COUNT(*) FROM in_bucket", [], |row| row.get(0))?;
		drop(db);
		fresh.keep()?;
		Ok(backup)
	}

	/// Copies one mailbox to `folder`, new or empty, for another relay to import: its rows, in
	/// a database of their own, as they are at one moment, and its blobs' bytes, from the
	/// folder or the bucket. The mailbox stays on this relay.
	///
	/// # Errors
	///
	/// Returns an error if the relay keeps no such mailbox, the folder is not empty, or the
	/// database, a file or the bucket fails; what it copied is removed again.
	pub fn export(&self, mailbox: MailboxId, folder: &Path) -> Result<Exported, TransferError> {
		let id = mailbox.as_bytes();
		let fresh = Fresh::make(folder)?;
		let path = fresh.path.join(EXPORT);
		empty_private_file(&path)?;
		{
			let mut export = Connection::open(&path)?;
			schema::prepare(&mut export)?.map_err(MailboxError::Version)?;
		}
		let places = export_rows(&self.lock(), &path, mailbox)?;
		let export = Connection::open(&path)?;
		let mut exported = Exported {
			logs: export.query_row("SELECT COUNT(*) FROM logs", [], |row| row.get(0))?,
			..Exported::default()
		};
		for blob in listed(&export, id)? {
			let to = fresh
				.path
				.join(BLOBS)
				.join(hex(&blob.space))
				.join(hex(&blob.sealed));
			let place = places
				.get(&(blob.log, blob.sealed.clone()))
				.map_or(Place::Folder, |object| Place::Bucket(object.clone()));
			if self.export_blob(id, &blob, place, &to)? {
				exported.blobs += 1;
				exported.bytes += blob.length;
			} else {
				let _ = fs::remove_file(&to);
				export.execute(
					"DELETE FROM blobs WHERE log = ?1 AND sealed = ?2",
					params![blob.log, blob.sealed],
				)?;
				exported.lost += 1;
			}
		}
		if exported.lost > 0 {
			recount(&export, id)?;
		}
		drop(export);
		fresh.keep()?;
		Ok(exported)
	}

	/// Copies a blob's bytes of a mailbox to the file `to` of an export: whether they were all
	/// there.
	fn export_blob(
		&self,
		mailbox: &[u8],
		blob: &Listed,
		place: Place,
		to: &Path,
	) -> Result<bool, TransferError> {
		if blob.whole {
			let read = objects::read_or_keep(
				self,
				(mailbox, &blob.space, blob.log),
				&blob.sealed,
				blob.length,
				(0, blob.length),
				place,
				false,
			)?;
			return Ok(match read {
				Read::Bytes(mut reader) => {
					copy_bytes(&mut reader, to, blob.length)?.1 == blob.length
				}
				Read::Gone => false,
			});
		}
		// A part is in the folder, its bytes past `written` not counted.
		match fs::File::open(self.blob_path(mailbox, &blob.space, &blob.sealed)) {
			Ok(mut file) => Ok(copy_bytes(&mut file, to, blob.length)?.1 == blob.length),
			Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
			Err(error) => Err(error.into()),
		}
	}

	/// Takes the mailbox that another relay exported to `folder`, which this relay must
	/// neither keep nor have closed: its rows, its logs numbered anew, and its blobs' bytes,
	/// whose whole blobs it checks. A whole blob whose bytes the export lacks or holds wrong
	/// is dropped, so that the mailbox asks for it again.
	///
	/// # Errors
	///
	/// Returns an error if the folder holds no export, its database is of another version,
	/// this relay keeps or closed the mailbox, or the database or a file fails; it then takes
	/// nothing.
	pub fn import(&self, folder: &Path) -> Result<Imported, TransferError> {
		let folder = std::path::absolute(folder)?;
		let path = folder.join(EXPORT);
		let not_an_export = || TransferError::NotAnExport(folder.clone());
		if !path.is_file() {
			return Err(not_an_export());
		}
		let export = Connection::open_with_flags(
			&path,
			OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
		)?;
		let tables: i64 = export.query_row(
			"SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'mailboxes'",
			[],
			|row| row.get(0),
		)?;
		if tables == 0 {
			return Err(not_an_export());
		}
		let version: i64 = export.query_row("PRAGMA user_version", [], |row| row.get(0))?;
		if !(OLDEST..=VERSION).contains(&version) {
			return Err(TransferError::Version(version));
		}
		let ids: Vec<Vec<u8>> = {
			let mut query = export
				.prepare("SELECT mailbox FROM mailboxes LIMIT 2")
				.map_err(|_| not_an_export())?;
			let rows = query.query_map([], |row| row.get(0))?;
			rows.collect::<Result<_, _>>()?
		};
		let [id] = ids.as_slice() else {
			return Err(not_an_export());
		};
		let id: [u8; 16] = id.as_slice().try_into().map_err(|_| not_an_export())?;
		let mailbox = MailboxId::from_bytes(id);
		self.read(|db| Ok(takes(db, mailbox)))??;
		let blobs = listed(&export, &id)?;
		drop(export);
		// The files first, which a failure removes again.
		let taken = Taken {
			path: self.mailbox_folder(&id),
			done: false,
		};
		let mut imported = Imported {
			mailbox,
			logs: 0,
			blobs: 0,
			bytes: 0,
			dropped: 0,
		};
		let mut dropped = Vec::new();
		for blob in &blobs {
			let from = folder
				.join(BLOBS)
				.join(hex(&blob.space))
				.join(hex(&blob.sealed));
			if self.import_blob(&id, blob, &from)? {
				imported.blobs += 1;
				imported.bytes += blob.length;
			} else {
				dropped.push((blob.log, blob.sealed.clone()));
			}
		}
		imported.dropped = dropped.len();
		let db = self.lock();
		let attached = Attached::new(&db, &path, "import")?;
		let mut taken = taken;
		let transaction = Transaction::new_unchecked(&db, TransactionBehavior::Immediate)?;
		if let Err(error) = takes(&transaction, mailbox) {
			// Another import took it meanwhile, and its files are those of the folder now.
			taken.done = matches!(error, TransferError::Kept(_));
			return Err(error);
		}
		transaction.execute(
			"CREATE TEMP TABLE log_map (old INTEGER PRIMARY KEY, new INTEGER NOT NULL)",
			[],
		)?;
		imported.logs = import_logs(&transaction, &id)?;
		import_rows(&transaction, &id)?;
		for (log, sealed) in &dropped {
			transaction.execute(
				"DELETE FROM main.blobs WHERE sealed = ?2
				AND log = (SELECT new FROM temp.log_map WHERE old = ?1)",
				params![log, sealed],
			)?;
		}
		// Their bytes were read just now.
		transaction.execute(
			"UPDATE main.blobs SET checked = ?1
			WHERE whole = 1 AND log IN (SELECT new FROM temp.log_map)",
			[self.time()],
		)?;
		transaction.execute("DROP TABLE temp.log_map", [])?;
		recount(&transaction, &id)?;
		if taken.path.is_dir() {
			sync_folders(&taken.path)?;
		}
		transaction.commit()?;
		drop(attached);
		drop(db);
		taken.keep();
		Ok(imported)
	}

	/// Copies a blob's bytes from the file `from` of an export to the mailbox's folder, and
	/// checks a whole blob's hash: whether they were all there, and right.
	fn import_blob(
		&self,
		mailbox: &[u8],
		blob: &Listed,
		from: &Path,
	) -> Result<bool, TransferError> {
		let to = self.blob_path(mailbox, &blob.space, &blob.sealed);
		let copied = match fs::File::open(from) {
			Ok(mut file) => {
				let (hash, length) = copy_bytes(&mut file, &to, blob.length)?;
				length == blob.length && (!blob.whole || decoded::<Hash>(&blob.sealed)? == hash)
			}
			Err(error) if error.kind() == io::ErrorKind::NotFound => false,
			Err(error) => return Err(error.into()),
		};
		if !copied {
			let _ = fs::remove_file(&to);
		}
		Ok(copied)
	}

	/// Closes a mailbox at once, as the operator does: destroys all it holds, whose files go
	/// now and whose objects the bucket deletes next, and the mailbox, whose token opens it no
	/// more. Whether the relay kept it.
	///
	/// # Errors
	///
	/// Returns an error if the database fails.
	pub fn delete_mailbox(&self, mailbox: MailboxId) -> Result<bool, MailboxError> {
		let id = mailbox.as_bytes();
		let now = self.time();
		self.write(|db, work| {
			if !kept(db, id)? {
				return Ok(false);
			}
			super::orders::close(self, db, work, id, now)?;
			Ok(true)
		})
	}
}

/// Copies a mailbox's rows to the export attached as `export`, as they are at one moment:
/// where the bucket holds its whole blobs, by their log's row and sealed hash.
fn export_rows(
	db: &Connection,
	path: &Path,
	mailbox: MailboxId,
) -> Result<HashMap<(i64, Vec<u8>), String>, TransferError> {
	let id = mailbox.as_bytes();
	let attached = Attached::new(db, path, "export")?;
	let transaction = Transaction::new_unchecked(db, TransactionBehavior::Deferred)?;
	if !kept(&transaction, id)? {
		return Err(TransferError::NotKept(mailbox));
	}
	for table in tables(&transaction, "main")? {
		let columns = columns(&transaction, "main", &table)?;
		let list = columns
			.iter()
			.map(|column| quoted(column))
			.collect::<Vec<_>>()
			.join(", ");
		let table = quoted(&table);
		let filter = if columns.iter().any(|column| column == "mailbox") {
			"mailbox = ?1"
		} else if columns.iter().any(|column| column == "log") {
			"log IN (SELECT id FROM main.logs WHERE mailbox = ?1)"
		} else {
			continue;
		};
		transaction.execute(
			&format!(
				"INSERT INTO export.{table} ({list}) SELECT {list} FROM main.{table} WHERE {filter}"
			),
			[id],
		)?;
	}
	let places = {
		let mut query = transaction.prepare(
			"SELECT log, sealed, object FROM main.in_bucket
			WHERE log IN (SELECT id FROM main.logs WHERE mailbox = ?1)",
		)?;
		let rows = query.query_map([id], |row| Ok(((row.get(0)?, row.get(1)?), row.get(2)?)))?;
		rows.collect::<Result<_, _>>()?
	};
	transaction.commit()?;
	drop(attached);
	Ok(places)
}

/// Copies the rows of the mailbox from the export attached as `import`, but its logs, which
/// `temp.log_map` numbers anew.
fn import_rows(db: &Connection, mailbox: &[u8]) -> rusqlite::Result<()> {
	for table in tables(db, "import")? {
		if table == "logs" {
			continue;
		}
		let columns = columns(db, "import", &table)?;
		let list = columns
			.iter()
			.map(|column| quoted(column))
			.collect::<Vec<_>>();
		let table = quoted(&table);
		if columns.iter().any(|column| column == "mailbox") {
			let list = list.join(", ");
			db.execute(
				&format!(
					"INSERT INTO main.{table} ({list}) SELECT {list} FROM import.{table} \
					WHERE mailbox = ?1"
				),
				[mailbox],
			)?;
		} else if columns.iter().any(|column| column == "log") {
			let values = columns
				.iter()
				.zip(&list)
				.map(|(column, quoted)| {
					if column == "log" {
						"m.new".to_owned()
					} else {
						format!("t.{quoted}")
					}
				})
				.collect::<Vec<_>>()
				.join(", ");
			let list = list.join(", ");
			db.execute(
				&format!(
					"INSERT INTO main.{table} ({list}) SELECT {values} FROM import.{table} AS t \
					JOIN temp.log_map AS m ON m.old = t.log"
				),
				[],
			)?;
		}
	}
	Ok(())
}

/// Whether the relay keeps a mailbox.
fn kept(db: &Connection, mailbox: &[u8]) -> rusqlite::Result<bool> {
	db.prepare_cached("SELECT EXISTS (SELECT 1 FROM main.mailboxes WHERE mailbox = ?1)")?
		.query_row([mailbox], |row| row.get(0))
}

/// Whether the relay takes a mailbox from another: one it neither keeps nor closed.
fn takes(db: &Connection, mailbox: MailboxId) -> Result<(), TransferError> {
	let id = mailbox.as_bytes();
	if kept(db, id)? {
		return Err(TransferError::Kept(mailbox));
	}
	let closed: bool = db
		.prepare_cached("SELECT EXISTS (SELECT 1 FROM main.closed WHERE mailbox = ?1)")?
		.query_row([id], |row| row.get(0))?;
	if closed {
		return Err(TransferError::Closed(mailbox));
	}
	Ok(())
}

/// The blobs of a mailbox in an export, or in the database of `db`.
fn listed(db: &Connection, mailbox: &[u8]) -> rusqlite::Result<Vec<Listed>> {
	let mut query = db.prepare(
		"SELECT l.log, b.log, b.sealed, b.size, b.written, b.whole
		FROM blobs AS b JOIN logs AS l ON l.id = b.log WHERE l.mailbox = ?1",
	)?;
	let rows = query.query_map([mailbox], |row| {
		let whole: bool = row.get(5)?;
		let length: i64 = if whole { row.get(3)? } else { row.get(4)? };
		Ok(Listed {
			space: row.get(0)?,
			log: row.get(1)?,
			sealed: row.get(2)?,
			length: u64::try_from(length).unwrap_or(0),
			whole,
		})
	})?;
	rows.collect()
}

/// Copies the mailbox's logs of the attached export, each under a row of its own here, which
/// `temp.log_map` maps from the export's: how many.
fn import_logs(db: &Connection, mailbox: &[u8]) -> rusqlite::Result<usize> {
	let columns: Vec<String> = columns(db, "import", "logs")?
		.into_iter()
		.filter(|column| column != "id")
		.collect();
	let list = columns
		.iter()
		.map(|column| quoted(column))
		.collect::<Vec<_>>();
	let rows: Vec<(i64, Vec<Value>)> = {
		let mut query = db.prepare(&format!(
			"SELECT id, {} FROM import.logs WHERE mailbox = ?1",
			list.join(", ")
		))?;
		let rows = query.query_map([mailbox], |row| {
			let values = (1..=columns.len())
				.map(|at| row.get(at))
				.collect::<rusqlite::Result<_>>()?;
			Ok((row.get(0)?, values))
		})?;
		rows.collect::<Result<_, _>>()?
	};
	let marks = (1..=columns.len())
		.map(|at| format!("?{at}"))
		.collect::<Vec<_>>()
		.join(", ");
	let mut insert = db.prepare(&format!(
		"INSERT INTO main.logs ({}) VALUES ({marks})",
		list.join(", ")
	))?;
	let mut map = db.prepare("INSERT INTO temp.log_map (old, new) VALUES (?1, ?2)")?;
	for (old, values) in &rows {
		insert.execute(rusqlite::params_from_iter(values))?;
		map.execute(params![old, db.last_insert_rowid()])?;
	}
	Ok(rows.len())
}

/// The tables of a database, but SQLite's own and those an export leaves out.
fn tables(db: &Connection, schema: &str) -> rusqlite::Result<Vec<String>> {
	let mut query = db.prepare(&format!(
		"SELECT name FROM {}.sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' \
		ORDER BY name",
		quoted(schema)
	))?;
	let rows = query.query_map([], |row| row.get::<_, String>(0))?;
	let mut tables = rows.collect::<rusqlite::Result<Vec<_>>>()?;
	tables.retain(|table| !LEFT_OUT.contains(&table.as_str()));
	Ok(tables)
}

/// A table's columns, in their order.
fn columns(db: &Connection, schema: &str, table: &str) -> rusqlite::Result<Vec<String>> {
	let mut query = db.prepare("SELECT name FROM pragma_table_info(?1, ?2) ORDER BY cid")?;
	let rows = query.query_map([table, schema], |row| row.get(0))?;
	rows.collect()
}

/// A name, quoted for SQL.
fn quoted(name: &str) -> String {
	format!("\"{}\"", name.replace('"', "\"\""))
}

/// A database attached to the store's connection under a name, until dropped.
struct Attached<'a> {
	db: &'a Connection,
	name: &'static str,
}

impl<'a> Attached<'a> {
	fn new(db: &'a Connection, path: &Path, name: &'static str) -> Result<Self, TransferError> {
		// Absolute, so that SQLite takes no path for a URI.
		let path = std::path::absolute(path)?;
		let text = path
			.to_str()
			.ok_or_else(|| TransferError::Path(path.clone()))?;
		db.execute(&format!("ATTACH DATABASE ?1 AS {name}"), [text])?;
		Ok(Self { db, name })
	}
}

impl Drop for Attached<'_> {
	fn drop(&mut self) {
		let _ = self
			.db
			.execute(&format!("DETACH DATABASE {}", self.name), []);
	}
}

/// A folder that a backup or an export fills, new or empty, whose contents go again unless
/// it succeeds.
struct Fresh {
	path: PathBuf,
	done: bool,
}

impl Fresh {
	fn make(path: &Path) -> Result<Self, TransferError> {
		let path = std::path::absolute(path)?;
		match fs::read_dir(&path) {
			Ok(mut entries) => {
				if entries.next().is_some() {
					return Err(TransferError::NotEmpty(path));
				}
			}
			Err(error) if error.kind() == io::ErrorKind::NotFound => {}
			Err(error) => return Err(error.into()),
		}
		private_folder(&path)?;
		Ok(Self { path, done: false })
	}

	/// Keeps what was copied, once it is on the disk.
	fn keep(mut self) -> io::Result<()> {
		sync_folders(&self.path)?;
		self.done = true;
		Ok(())
	}
}

impl Drop for Fresh {
	fn drop(&mut self) {
		if self.done {
			return;
		}
		if let Ok(entries) = fs::read_dir(&self.path) {
			for entry in entries.flatten() {
				let path = entry.path();
				let _ = if path.is_dir() {
					fs::remove_dir_all(&path)
				} else {
					fs::remove_file(&path)
				};
			}
		}
	}
}

/// The folder of a mailbox that an import fills, which goes again unless it succeeds.
struct Taken {
	path: PathBuf,
	done: bool,
}

impl Taken {
	fn keep(mut self) {
		self.done = true;
	}
}

impl Drop for Taken {
	fn drop(&mut self) {
		if !self.done {
			let _ = fs::remove_dir_all(&self.path);
		}
	}
}

/// Makes an empty file, readable by its owner alone.
fn empty_private_file(path: &Path) -> io::Result<()> {
	nibkeep_drives::make_private_file(path).map(drop)
}

/// Copies at most `length` bytes of `from` to the file `to`, readable by its owner alone, in
/// folders made as needed: their hash and how many there were.
fn copy_bytes(from: &mut dyn io::Read, to: &Path, length: u64) -> io::Result<(Hash, u64)> {
	if let Some(folder) = to.parent() {
		private_folder(folder)?;
	}
	super::private_file(to)?;
	let mut file = fs::OpenOptions::new().write(true).truncate(true).open(to)?;
	let mut from = io::Read::take(from, length);
	let mut hasher = Hasher::new();
	let mut buffer = vec![0; 64 * 1024];
	let mut count: u64 = 0;
	loop {
		let read = match from.read(&mut buffer) {
			Ok(0) => break,
			Ok(read) => read,
			Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
			Err(error) => return Err(error),
		};
		hasher.update(&buffer[..read]);
		file.write_all(&buffer[..read])?;
		count += read as u64;
	}
	file.sync_data()?;
	Ok((hasher.finalize(), count))
}

/// Writes the folders under `folder`, and it, to the disk, so that the files they name stay.
fn sync_folders(folder: &Path) -> io::Result<()> {
	for entry in fs::read_dir(folder)? {
		let entry = entry?;
		if entry.file_type()?.is_dir() {
			sync_folders(&entry.path())?;
		}
	}
	#[cfg(unix)]
	fs::File::open(folder)?.sync_all()?;
	Ok(())
}
