//! The small sealed blobs of a replica, as rows of one database, `blobs.sqlite`, which its
//! spaces share: a file for each would take time to make, and room of its own on the disk
//! ([technical design](https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#79-blobs)).
//!
//! Every write is made under the replica's blob lock. A blob that a space wrote is noted as
//! unnamed until its key is saved, so that one whose key a crash lost is told from one whose key
//! has not come yet.
//!
//! A database that SQLite finds damaged is marked so, for a program that has it alone to write it
//! anew with the blobs that still read ([`repair`]).

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use nibkeep_base::Hash;
use rusqlite::{
	Connection, ErrorCode, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, ffi,
	params,
};

use crate::blobs::{BlobLock, ignore_missing, sync_directory};
use crate::file::{APPLICATION_ID, steady_plans, synchronize_fully};

/// The most bytes that a sealed blob kept as a row has.
pub(crate) const LARGEST: usize = 64 * 1024;

/// The database, in the replica's folder.
pub(crate) const DATABASE: &str = "blobs.sqlite";

/// The file beside it that every program holds shared while it has the database open.
const OPEN: &str = "blobs.open";

/// The mark beside it that a program found it damaged, until it is repaired.
const MARK: &str = "blobs.damaged";

/// The database that a repair writes, until it takes the damaged one's place.
const REPAIRED: &str = "blobs.repaired";

/// The version of the database's layout.
const VERSION: i64 = 1;

/// The tables of the database.
const TABLES: &str = "
CREATE TABLE blobs (
	n INTEGER PRIMARY KEY,
	sealed BLOB NOT NULL UNIQUE,
	bytes BLOB NOT NULL
);
CREATE TABLE unnamed (
	n INTEGER PRIMARY KEY,
	saved INTEGER NOT NULL
);
";

/// How long to wait for another connection that holds the database.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// How often a program looks whether a repair that holds the database is done.
const REPAIR_STEP: Duration = Duration::from_millis(50);

/// How many blobs are looked for one by one at most: past them, listing all is quicker.
const ASKED: usize = 64;

/// How many rows in a row that do not read a repair passes over one by one, before it searches
/// for the next that reads twice as far each time.
const PASSED_OVER: u32 = 10_000;

/// How many bytes of blobs a repair writes in one transaction, about.
const TOGETHER: usize = 8 * 1024 * 1024;

/// The small sealed blobs of a replica.
pub(crate) struct SmallBlobs {
	/// The replica's folder.
	folder: PathBuf,
	/// The database, once it was needed and there was one.
	open: RefCell<Option<Opened>>,
	/// The blobs written here whose keys were saved since, no longer unnamed: the next write
	/// says so in the database.
	named: RefCell<Vec<Hash>>,
}

/// The database, open.
struct Opened {
	connection: Connection,
	/// Held shared while the database is open, so that a repair waits before it puts a new one
	/// in its place. After the connection, so that it goes after it.
	_open: File,
}

/// A small sealed blob to save.
pub(crate) struct SmallBlob {
	pub(crate) sealed: Hash,
	pub(crate) bytes: Vec<u8>,
	/// When it was sealed here, in milliseconds since 1970, as its key is saved only after it;
	/// `None` for one whose key comes on its own.
	pub(crate) unnamed: Option<u64>,
}

impl SmallBlobs {
	/// Those of the replica in `folder`.
	pub(crate) fn of(folder: &Path) -> Self {
		Self {
			folder: folder.to_owned(),
			open: RefCell::new(None),
			named: RefCell::new(Vec::new()),
		}
	}

	/// Closes the database, until it is needed again.
	pub(crate) fn close(&self) {
		*self.open.borrow_mut() = None;
	}

	/// Passes on what reading or writing gave. If SQLite found the database damaged, marks it
	/// so, and closes it, so that a repair need not wait for this program.
	fn noting<T>(&self, result: io::Result<T>) -> io::Result<T> {
		if result.as_ref().is_err_and(is_damage) {
			self.close();
			// A mark that cannot be written now is, as the next read meets the damage.
			let _ = fs::write(self.folder.join(MARK), []);
		}
		result
	}

	/// Runs `read` on the database, or returns `None` if the replica has none yet.
	fn read<T>(
		&self,
		read: impl FnOnce(&Connection) -> rusqlite::Result<T>,
	) -> io::Result<Option<T>> {
		self.noting(self.read_open(read))
	}

	fn read_open<T>(
		&self,
		read: impl FnOnce(&Connection) -> rusqlite::Result<T>,
	) -> io::Result<Option<T>> {
		let mut open = self.open.borrow_mut();
		if open.is_none() {
			if !self.folder.join(DATABASE).is_file() {
				return Ok(None);
			}
			*open = Some(Opened::new(&self.folder)?);
		}
		let Some(opened) = open.as_ref() else {
			return Ok(None);
		};
		read(&opened.connection).map(Some).map_err(io::Error::other)
	}

	/// Runs `write` in a transaction of the database, which is made if there is none, under the
	/// blob lock.
	fn write<T>(
		&self,
		_lock: &BlobLock,
		write: impl FnOnce(&Transaction<'_>) -> rusqlite::Result<T>,
	) -> io::Result<T> {
		self.noting(self.write_open(write))
	}

	fn write_open<T>(
		&self,
		write: impl FnOnce(&Transaction<'_>) -> rusqlite::Result<T>,
	) -> io::Result<T> {
		let mut open = self.open.borrow_mut();
		let opened = match open.as_mut() {
			Some(opened) => opened,
			None => open.insert(Opened::new(&self.folder)?),
		};
		let transaction = opened
			.connection
			.transaction_with_behavior(TransactionBehavior::Immediate)
			.map_err(io::Error::other)?;
		write(&transaction)
			.and_then(|written| transaction.commit().map(|()| written))
			.map_err(io::Error::other)
	}

	/// Whether a blob is here.
	pub(crate) fn holds(&self, sealed: &Hash) -> io::Result<bool> {
		let found = self.read(|connection| {
			connection
				.prepare_cached("SELECT 1 FROM blobs WHERE sealed = ?1")?
				.exists(params![sealed.to_multihash()])
		})?;
		Ok(found.unwrap_or(false))
	}

	/// Of these blobs, those that are here.
	pub(crate) fn held_of(&self, sealed: &[Hash]) -> io::Result<BTreeSet<Hash>> {
		if sealed.len() > ASKED {
			let all: BTreeSet<Hash> = self.all()?.into_iter().collect();
			return Ok(sealed
				.iter()
				.filter(|sealed| all.contains(sealed))
				.copied()
				.collect());
		}
		let mut held = BTreeSet::new();
		for sealed in sealed {
			if self.holds(sealed)? {
				held.insert(*sealed);
			}
		}
		Ok(held)
	}

	/// The bytes of a blob, if it is here.
	pub(crate) fn get(&self, sealed: &Hash) -> io::Result<Option<Vec<u8>>> {
		let found = self.read(|connection| {
			connection
				.prepare_cached("SELECT bytes FROM blobs WHERE sealed = ?1")?
				.query_row(params![sealed.to_multihash()], |row| row.get(0))
				.optional()
		})?;
		Ok(found.flatten())
	}

	/// Every blob here.
	pub(crate) fn all(&self) -> io::Result<Vec<Hash>> {
		let found = self.read(|connection| {
			connection
				.prepare_cached("SELECT sealed FROM blobs")?
				.query_map([], |row| row.get::<_, Vec<u8>>(0))?
				.collect::<rusqlite::Result<Vec<Vec<u8>>>>()
		})?;
		// One whose hash does not read is no blob of any space.
		Ok(found
			.unwrap_or_default()
			.iter()
			.filter_map(|sealed| Hash::from_multihash(sealed).ok())
			.collect())
	}

	/// The blobs of the algorithm of `like` whose digests start with `byte`, in order, each
	/// with its size.
	pub(crate) fn starting_with(&self, like: &Hash, byte: u8) -> io::Result<Vec<(Hash, u64)>> {
		let whole = like.to_multihash();
		let mut first = whole[..whole.len() - like.digest().len()].to_vec();
		first.push(byte);
		// Every multihash that starts so sorts before this one, as digests are shorter.
		let mut last = first.clone();
		last.resize(whole.len() + 1, 0xff);
		let found = self.read(|connection| {
			connection
				.prepare_cached(
					"SELECT sealed, length(bytes) FROM blobs WHERE sealed BETWEEN ?1 AND ?2 \
					 ORDER BY sealed",
				)?
				.query_map(params![first, last], |row| {
					Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, i64>(1)?))
				})?
				.collect::<rusqlite::Result<Vec<(Vec<u8>, i64)>>>()
		})?;
		Ok(found
			.unwrap_or_default()
			.into_iter()
			.filter_map(|(sealed, size)| {
				let sealed = Hash::from_multihash(&sealed).ok()?;
				Some((sealed, u64::try_from(size).unwrap_or(0)))
			})
			.collect())
	}

	/// Saves blobs together, those that are here already passed over.
	pub(crate) fn put(
		&self,
		lock: &BlobLock,
		blobs: impl IntoIterator<Item = SmallBlob>,
	) -> io::Result<()> {
		let named = self.named.borrow().clone();
		self.write(lock, |transaction| {
			forget_unnamed(transaction, &named)?;
			blobs
				.into_iter()
				.try_for_each(|blob| add(transaction, &blob))
		})?;
		self.named.borrow_mut().clear();
		Ok(())
	}

	/// Notes that the keys of these blobs, written here, are saved now.
	pub(crate) fn note_named(&self, sealed: impl IntoIterator<Item = Hash>) {
		self.named.borrow_mut().extend(sealed);
	}

	/// The blobs whose writers have not said that they saved their keys, each with when it was
	/// sealed, in milliseconds since 1970.
	pub(crate) fn unnamed(&self) -> io::Result<Vec<(Hash, u64)>> {
		let found = self.read(|connection| {
			connection
				.prepare_cached(
					"SELECT blobs.sealed, unnamed.saved FROM unnamed JOIN blobs USING (n)",
				)?
				.query_map([], |row| {
					Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, i64>(1)?))
				})?
				.collect::<rusqlite::Result<Vec<(Vec<u8>, i64)>>>()
		})?;
		Ok(found
			.unwrap_or_default()
			.into_iter()
			.filter_map(|(sealed, saved)| {
				let sealed = Hash::from_multihash(&sealed).ok()?;
				Some((sealed, u64::try_from(saved).unwrap_or(0)))
			})
			.collect())
	}

	/// Notes in the database that these blobs have their keys.
	pub(crate) fn name(&self, lock: &BlobLock, sealed: &[Hash]) -> io::Result<()> {
		if sealed.is_empty() {
			return Ok(());
		}
		self.write(lock, |transaction| forget_unnamed(transaction, sealed))
	}

	/// Deletes these blobs, so that nothing of them is left in the database's files, and gives
	/// the room they took back to the disk. Returns whether any was here.
	pub(crate) fn remove(&self, lock: &BlobLock, sealed: &[Hash]) -> io::Result<bool> {
		if self.held_of(sealed)?.is_empty() {
			return Ok(false);
		}
		self.write(lock, |transaction| {
			forget_unnamed(transaction, sealed)?;
			let mut delete = transaction.prepare_cached("DELETE FROM blobs WHERE sealed = ?1")?;
			for sealed in sealed {
				delete.execute(params![sealed.to_multihash()])?;
			}
			Ok(())
		})?;
		// A reader can hold this up. What stays is unreadable without its key, and goes with
		// what is deleted next.
		let _ = self.read(|connection| {
			connection
				.prepare("PRAGMA incremental_vacuum")?
				.query_map([], |_| Ok(()))?
				.for_each(drop);
			connection.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
		});
		Ok(true)
	}
}

impl Opened {
	/// Opens the database in a replica's folder, or makes one. Waits a while for a repair.
	fn new(folder: &Path) -> io::Result<Self> {
		let open = open_file(folder)?;
		let began = Instant::now();
		loop {
			match open.try_lock_shared() {
				Ok(()) => break,
				Err(TryLockError::WouldBlock) if began.elapsed() < BUSY_TIMEOUT => {
					std::thread::sleep(REPAIR_STEP);
				}
				Err(error) => return Err(error.into()),
			}
		}
		let connection = connect(&folder.join(DATABASE))?;
		Ok(Self {
			connection,
			_open: open,
		})
	}
}

/// Opens the file that every program holds shared while it has the database open, or makes it.
fn open_file(folder: &Path) -> io::Result<File> {
	OpenOptions::new()
		.read(true)
		.write(true)
		.create(true)
		.truncate(false)
		.open(folder.join(OPEN))
}

/// Whether an error says that the database is damaged.
fn is_damage(error: &io::Error) -> bool {
	error
		.get_ref()
		.and_then(|error| error.downcast_ref::<rusqlite::Error>())
		.and_then(rusqlite::Error::sqlite_error_code)
		.is_some_and(|code| matches!(code, ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase))
}

/// Opens the database at `path`, or makes one there, with the settings of a log file. One of
/// a version that this program does not know is refused before anything is written to it.
fn connect(path: &Path) -> io::Result<Connection> {
	let other = io::Error::other::<rusqlite::Error>;
	let mut connection = Connection::open(path).map_err(other)?;
	connection.busy_timeout(BUSY_TIMEOUT).map_err(other)?;
	steady_plans(&connection).map_err(other)?;
	if marks(&connection).map_err(other)? == (0, 0) {
		// Before anything is written, as it counts only for an empty database.
		connection
			.pragma_update(None, "auto_vacuum", "INCREMENTAL")
			.map_err(other)?;
		let transaction = connection
			.transaction_with_behavior(TransactionBehavior::Immediate)
			.map_err(other)?;
		// Another program may have made it meanwhile.
		if marks(&transaction).map_err(other)? == (0, 0) {
			transaction
				.execute_batch(&format!(
					"PRAGMA application_id = {APPLICATION_ID}; PRAGMA user_version = {VERSION}; \
					 {TABLES}"
				))
				.map_err(other)?;
		}
		transaction.commit().map_err(other)?;
	}
	match marks(&connection).map_err(other)? {
		(APPLICATION_ID, VERSION) => {}
		(APPLICATION_ID, version) if version > VERSION => {
			return Err(io::Error::new(
				io::ErrorKind::Unsupported,
				"blobs.sqlite is of a version that this program does not read",
			));
		}
		_ => {
			return Err(other(rusqlite::Error::SqliteFailure(
				ffi::Error::new(ffi::SQLITE_NOTADB),
				Some("blobs.sqlite is not marked as a database of small blobs".to_owned()),
			)));
		}
	}
	connection
		.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))
		.map_err(other)?;
	synchronize_fully(&connection).map_err(other)?;
	connection
		.pragma_update(None, "secure_delete", true)
		.map_err(other)?;
	Ok(connection)
}

/// A database's application ID and user version.
fn marks(connection: &Connection) -> rusqlite::Result<(i64, i64)> {
	let read =
		|pragma: &str| connection.query_row(&format!("PRAGMA {pragma}"), [], |row| row.get(0));
	Ok((read("application_id")?, read("user_version")?))
}

/// Adds a blob, unless it is here.
fn add(transaction: &Transaction<'_>, blob: &SmallBlob) -> rusqlite::Result<()> {
	let added = transaction
		.prepare_cached("INSERT OR IGNORE INTO blobs (sealed, bytes) VALUES (?1, ?2)")?
		.execute(params![blob.sealed.to_multihash(), blob.bytes])?;
	match blob.unnamed {
		// Its key comes on its own, whoever wrote it before.
		None => forget_unnamed(transaction, &[blob.sealed])?,
		Some(saved) if added > 0 => {
			transaction
				.prepare_cached("INSERT OR REPLACE INTO unnamed (n, saved) VALUES (?1, ?2)")?
				.execute(params![
					transaction.last_insert_rowid(),
					i64::try_from(saved).unwrap_or(i64::MAX)
				])?;
		}
		Some(_) => {}
	}
	Ok(())
}

/// Takes out the notes that these blobs' keys are not saved.
fn forget_unnamed(transaction: &Transaction<'_>, sealed: &[Hash]) -> rusqlite::Result<()> {
	let mut forget = transaction
		.prepare_cached("DELETE FROM unnamed WHERE n = (SELECT n FROM blobs WHERE sealed = ?1)")?;
	for sealed in sealed {
		forget.execute(params![sealed.to_multihash()])?;
	}
	Ok(())
}

/// What a repair of the database of small blobs did ([`crate::ReplicaBlobs::repair`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RepairedBlobs {
	/// How many blobs it kept: those that still read and have their sealed hashes.
	pub kept: usize,
	/// How many it lost, of those that the damaged database still named. Other replicas give
	/// them again when the replica syncs.
	pub lost: usize,
}

/// Whether a program found the database in a replica's folder damaged, and none repaired it yet.
pub(crate) fn found_damaged(folder: &Path) -> bool {
	folder.join(MARK).is_file()
}

/// What SQLite finds wrong in the database in a replica's folder, read in full, which marks it
/// for a repair; nothing if there is none.
pub(crate) fn check(folder: &Path) -> io::Result<Vec<String>> {
	let blobs = SmallBlobs::of(folder);
	let found = blobs.read(|connection| {
		connection
			.prepare("PRAGMA integrity_check")?
			.query_map([], |row| row.get::<_, String>(0))?
			.collect::<rusqlite::Result<Vec<String>>>()
	});
	let problems = match found {
		Ok(found) => found.unwrap_or_default(),
		Err(error) if is_damage(&error) => vec![error.to_string()],
		Err(error) => return Err(error),
	};
	let problems: Vec<String> = problems.into_iter().filter(|found| found != "ok").collect();
	if !problems.is_empty() {
		fs::write(folder.join(MARK), [])?;
	}
	Ok(problems)
}

/// Writes the database in a replica's folder anew with the blobs of it that still read and have
/// their sealed hashes, and puts it in place, under the blob lock; `None` if a program has it
/// open. A crash leaves the damaged one, still marked, or the new one.
pub(crate) fn repair(folder: &Path, _lock: &BlobLock) -> io::Result<Option<RepairedBlobs>> {
	let open = open_file(folder)?;
	match open.try_lock() {
		Ok(()) => {}
		Err(TryLockError::WouldBlock) => return Ok(None),
		Err(TryLockError::Error(error)) => return Err(error),
	}
	let (damaged, new) = (folder.join(DATABASE), folder.join(REPAIRED));
	// What a repair that a crash cut short left.
	remove_database(&new)?;
	let mut connection = connect(&new)?;
	let repaired = salvage(&damaged, &mut connection)?;
	// Moves the write-ahead log into the file, so that it is whole by itself.
	let mode: String = connection
		.query_row("PRAGMA journal_mode = DELETE", [], |row| row.get(0))
		.map_err(io::Error::other)?;
	if mode != "delete" {
		return Err(io::Error::other("the repaired database keeps its log"));
	}
	connection
		.close()
		.map_err(|(_, error)| io::Error::other(error))?;
	// The damaged one's log would count as the new one's.
	for path in logs_of(&damaged) {
		ignore_missing(fs::remove_file(path))?;
	}
	fs::rename(&new, &damaged)?;
	sync_directory(folder);
	ignore_missing(fs::remove_file(folder.join(MARK)))?;
	Ok(Some(repaired))
}

/// The files that SQLite keeps beside the database at `path`.
fn logs_of(path: &Path) -> [PathBuf; 3] {
	["-wal", "-shm", "-journal"].map(|end| {
		let mut name = path.as_os_str().to_owned();
		name.push(end);
		PathBuf::from(name)
	})
}

/// Deletes the database at `path` with the files beside it, if it is there.
fn remove_database(path: &Path) -> io::Result<()> {
	for path in logs_of(path).iter().map(PathBuf::as_path).chain([path]) {
		ignore_missing(fs::remove_file(path))?;
	}
	Ok(())
}

/// Copies into `new` each blob of the database at `damaged` that reads and has its sealed hash,
/// with whether its key was not saved yet. Each row is found as the first after the one before,
/// so that damage in one part of the file leaves the others readable.
fn salvage(damaged: &Path, new: &mut Connection) -> io::Result<RepairedBlobs> {
	let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
	// One that SQLite opens in no way has nothing that reads.
	let Ok(old) = Connection::open_with_flags(damaged, flags) else {
		return Ok(RepairedBlobs::default());
	};
	let unnamed: BTreeMap<i64, i64> = rows(&old, "SELECT n, saved FROM unnamed", |row| {
		Ok((row.get(0)?, row.get(1)?))
	});
	let mut lost: BTreeSet<Vec<u8>> = rows(&old, "SELECT sealed FROM blobs", |row| row.get(0));
	let mut kept = 0;
	let mut save = |blobs: &mut Vec<SmallBlob>| -> io::Result<()> {
		let transaction = new.transaction().map_err(io::Error::other)?;
		for blob in blobs.drain(..) {
			add(&transaction, &blob).map_err(io::Error::other)?;
			lost.remove(&blob.sealed.to_multihash());
			kept += 1;
		}
		transaction.commit().map_err(io::Error::other)
	};
	let (mut blobs, mut bytes_of_blobs) = (Vec::new(), 0);
	if let Ok(mut next) =
		old.prepare("SELECT n, sealed, bytes FROM blobs WHERE n >= ?1 ORDER BY n LIMIT 1")
	{
		// The search starts at the next number: one for what comes after the last would read
		// the last again, which may be on a damaged page.
		let (mut from, mut misses) = (1_i64, 0_u32);
		loop {
			let found = next
				.query_row([from], |row| {
					Ok((
						row.get::<_, i64>(0)?,
						row.get::<_, Option<Vec<u8>>>(1)?,
						row.get::<_, Option<Vec<u8>>>(2)?,
					))
				})
				.optional();
			match found {
				// A row that is not past the last ends it, as it would loop, and so does the
				// largest number.
				Ok(Some((n, sealed, bytes))) if n >= from && n < i64::MAX => {
					(from, misses) = (n + 1, 0);
					let sealed = sealed.and_then(|sealed| Hash::from_multihash(&sealed).ok());
					if let (Some(sealed), Some(bytes)) = (sealed, bytes)
						&& Hash::of(&bytes) == sealed
					{
						bytes_of_blobs += bytes.len();
						blobs.push(SmallBlob {
							sealed,
							bytes,
							unnamed: unnamed.get(&n).and_then(|saved| u64::try_from(*saved).ok()),
						});
					}
				}
				Ok(_) => break,
				Err(_) => {
					let step = 1_i64 << misses.saturating_sub(PASSED_OVER).min(62);
					misses += 1;
					match from.checked_add(step) {
						Some(further) => from = further,
						None => break,
					}
				}
			}
			if bytes_of_blobs >= TOGETHER {
				save(&mut blobs)?;
				bytes_of_blobs = 0;
			}
		}
	}
	save(&mut blobs)?;
	Ok(RepairedBlobs {
		kept,
		lost: lost.len(),
	})
}

/// The rows that a query gives, up to the first that does not read.
fn rows<T, C: FromIterator<T>>(
	connection: &Connection,
	sql: &str,
	read: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
) -> C {
	let Ok(mut query) = connection.prepare(sql) else {
		return C::from_iter([]);
	};
	let Ok(rows) = query.query_map([], read) else {
		return C::from_iter([]);
	};
	rows.map_while(Result::ok).collect()
}
