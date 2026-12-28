//! The drafts that a user's replicas tell each other, as each keeps them: the latest record of
//! each replica in each space, and the parts that hold what the drafts do
//! ([specification], [technical design]).
//!
//! It is a database of its own, which names no blob of any space: a part comes with the record
//! that names it, and goes with the last one that does.
//!
//! [specification]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/storage.md#19-drafts-of-the-users-devices
//! [technical design]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#1511-drafts-on-the-persons-other-devices

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use getrandom::SysRng;
use getrandom::rand_core::UnwrapErr;
use nibkeep_base::{EntityId, Hash, Hasher, SpaceId};
use nibkeep_crypto::rand_core::CryptoRng;
use nibkeep_crypto::{BlobBlocks, Key, KeyId, SealedBlob, seal_compressed_blob};
use nibkeep_log::drafts::{DraftsOf, DraftsRecord};
use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::blobs::{ignore_missing, sync_directory};
use crate::{EncryptedDatabase, StoreError};

/// The database, in the replica's folder.
const DATABASE: &str = "drafts.sqlite";

/// The folder of the large parts, in the replica's folder.
const FILES: &str = "drafts";

/// The version of the database's tables, its `user_version`.
const VERSION: i64 = 1;

/// The largest part that is a row of the database, rather than a file of its own.
const LARGEST_ROW: u64 = 1 << 20;

/// How old a file is at least that no row names, and that no program is writing any more.
const LEFT_AFTER: Duration = Duration::from_hours(24);

const TABLES: &str = "
	CREATE TABLE IF NOT EXISTS records (
		space BLOB NOT NULL,
		replica BLOB NOT NULL,
		author BLOB NOT NULL,
		issued INTEGER NOT NULL,
		hash BLOB NOT NULL,
		record BLOB NOT NULL,
		PRIMARY KEY (space, replica)
	);
	CREATE TABLE IF NOT EXISTS names (
		sealed BLOB NOT NULL,
		space BLOB NOT NULL,
		replica BLOB NOT NULL,
		size INTEGER NOT NULL,
		PRIMARY KEY (sealed, space, replica)
	) WITHOUT ROWID;
	CREATE INDEX IF NOT EXISTS names_of ON names (space, replica);
	CREATE TABLE IF NOT EXISTS parts (
		sealed BLOB NOT NULL PRIMARY KEY,
		bytes BLOB,
		file TEXT
	);
	CREATE TABLE IF NOT EXISTS known (
		space BLOB NOT NULL,
		entity BLOB NOT NULL,
		content BLOB NOT NULL,
		purged INTEGER NOT NULL,
		PRIMARY KEY (space, entity, content)
	) WITHOUT ROWID;
	CREATE TABLE IF NOT EXISTS looked (
		space BLOB NOT NULL PRIMARY KEY,
		purges INTEGER NOT NULL
	) WITHOUT ROWID;
";

/// The drafts that a replica keeps, open.
#[derive(Debug)]
pub struct KeptDrafts {
	database: EncryptedDatabase,
	files: PathBuf,
}

/// Versions by their files and contents, each with whether it was purged.
pub type KnownVersions = BTreeMap<(EntityId, Hash), bool>;

/// Which record is kept of a replica's drafts in a space.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeptRecord {
	/// The space and the replica.
	pub of: DraftsOf,
	/// The key of the replica that issued it.
	pub author: KeyId,
	/// When it was issued, in milliseconds since 1970.
	pub issued: u64,
	/// The hash of its encoding.
	pub id: Hash,
}

/// A part made here, to save with the record that names it.
#[derive(Debug)]
pub struct NewPart {
	/// The sealed hash.
	pub sealed: Hash,
	/// The size of the sealed blob.
	pub size: u64,
	holds: Holds,
}

/// Where the bytes of a new part are.
#[derive(Debug)]
enum Holds {
	Bytes(Vec<u8>),
	/// In a file of the drafts' folder.
	File(String),
	/// In a file elsewhere on the disk, which stays as it is for good.
	Elsewhere(PathBuf),
}

/// The bytes of a part.
#[derive(Debug)]
pub enum PartBytes {
	/// Those of a row.
	Row(Cursor<Vec<u8>>),
	/// Those of a file.
	File(File),
}

impl Read for PartBytes {
	fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
		match self {
			Self::Row(bytes) => bytes.read(buffer),
			Self::File(file) => file.read(buffer),
		}
	}
}

impl Seek for PartBytes {
	fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
		match self {
			Self::Row(bytes) => bytes.seek(position),
			Self::File(file) => file.seek(position),
		}
	}
}

/// Writes on, and hashes and counts what it wrote.
struct Hashing<W> {
	inner: W,
	hasher: Hasher,
	written: u64,
}

impl<W> Hashing<W> {
	fn new(inner: W) -> Self {
		Self {
			inner,
			hasher: Hasher::new(),
			written: 0,
		}
	}
}

impl<W: Write> Write for Hashing<W> {
	fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
		let written = self.inner.write(buffer)?;
		self.hasher.update(&buffer[..written]);
		self.written += written as u64;
		Ok(written)
	}

	fn flush(&mut self) -> io::Result<()> {
		self.inner.flush()
	}
}

impl KeptDrafts {
	/// Opens the drafts in the replica's folder, under `key`, making their database if it is
	/// not there.
	///
	/// # Errors
	///
	/// Returns [`StoreError::Newer`] if a later version of NibKeep wrote them, and as
	/// [`EncryptedDatabase::open`].
	pub fn open(replica: &Path, key: &Key) -> Result<Self, StoreError> {
		let database = EncryptedDatabase::open(&replica.join(DATABASE), key, UnwrapErr(SysRng))?;
		let connection = database.connection();
		let version: i64 = connection
			.query_row("PRAGMA user_version", [], |row| row.get(0))
			.map_err(StoreError::Database)?;
		if version > VERSION {
			return Err(StoreError::Newer);
		}
		// What goes is overwritten, as it may be what a purge takes.
		connection
			.pragma_update(None, "secure_delete", true)
			.map_err(StoreError::Database)?;
		if version < VERSION {
			connection
				.execute_batch(&format!(
					"BEGIN IMMEDIATE; {TABLES} PRAGMA user_version = {VERSION}; COMMIT;"
				))
				.map_err(StoreError::Database)?;
		}
		Ok(Self {
			database,
			files: replica.join(FILES),
		})
	}

	/// Whether a replica keeps any drafts, whose folder is given.
	#[must_use]
	pub fn are_in(replica: &Path) -> bool {
		fs::symlink_metadata(replica.join(DATABASE)).is_ok()
	}

	/// Deletes all drafts in the replica's folder, as damaged ones, which the user's other
	/// replicas tell again.
	///
	/// # Errors
	///
	/// Returns an error if they cannot be deleted, as while another program has them open.
	pub fn delete(replica: &Path) -> Result<(), StoreError> {
		for name in ["drafts.sqlite-wal", "drafts.sqlite-shm", DATABASE] {
			ignore_missing(fs::remove_file(replica.join(name)))?;
		}
		ignore_missing(fs::remove_dir_all(replica.join(FILES)))?;
		Ok(())
	}

	/// Which records are kept.
	///
	/// # Errors
	///
	/// Returns an error if the database fails.
	pub fn records(&self) -> Result<Vec<KeptRecord>, StoreError> {
		self.rows(
			"SELECT space, replica, author, issued, hash FROM records ORDER BY space, replica",
			params![],
			|row| {
				Ok(KeptRecord {
					of: DraftsOf {
						space: SpaceId::from_bytes(row.get(0)?),
						replica: KeyId::from_bytes(row.get(1)?),
					},
					author: KeyId::from_bytes(row.get(2)?),
					issued: u64::try_from(row.get::<_, i64>(3)?).unwrap_or(0),
					id: hash_in(row, 4)?,
				})
			},
		)
	}

	/// The encoding of a record that is kept, by its hash.
	///
	/// # Errors
	///
	/// Returns an error if the database fails.
	pub fn record(&self, id: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
		(self.database.connection())
			.query_row(
				"SELECT record FROM records WHERE hash = ?1",
				params![id.to_multihash()],
				|row| row.get(0),
			)
			.optional()
			.map_err(StoreError::Database)
	}

	/// Keeps a record, with the `parts` of it that were made here, in place of the one kept of
	/// the same drafts, and deletes the parts that no record names any more. Returns whether it
	/// kept it: not one that is no later than the one kept.
	///
	/// # Errors
	///
	/// Returns an error if the database fails, or a part cannot be written.
	pub fn keep(&mut self, record: &DraftsRecord, parts: Vec<NewPart>) -> Result<bool, StoreError> {
		let mut made: Vec<String> = Vec::new();
		for part in &parts {
			if let Holds::File(name) = &part.holds {
				made.push(name.clone());
			}
		}
		let kept = self.keep_all(record, parts, &mut made);
		if !matches!(kept, Ok(true)) {
			self.remove(&made);
		}
		kept
	}

	fn keep_all(
		&mut self,
		record: &DraftsRecord,
		parts: Vec<NewPart>,
		made: &mut Vec<String>,
	) -> Result<bool, StoreError> {
		let of = record.of();
		let bytes = record.to_bytes();
		let id = Hash::of(&bytes);
		let issued = i64::try_from(record.issued()).unwrap_or(i64::MAX);
		let (space, replica) = (of.space.as_bytes(), of.replica.as_bytes());
		let transaction =
			(self.database.connection_mut().transaction()).map_err(StoreError::Database)?;
		let before: Option<(i64, Vec<u8>)> = transaction
			.query_row(
				"SELECT issued, hash FROM records WHERE space = ?1 AND replica = ?2",
				params![space, replica],
				|row| Ok((row.get(0)?, row.get(1)?)),
			)
			.optional()
			.map_err(StoreError::Database)?;
		if before.is_some_and(|before| before >= (issued, id.to_multihash())) {
			return Ok(false);
		}
		execute(
			&transaction,
			"INSERT OR REPLACE INTO records (space, replica, author, issued, hash, record)
			 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
			params![
				space,
				replica,
				record.author().id().as_bytes(),
				issued,
				id.to_multihash(),
				bytes
			],
		)?;
		execute(
			&transaction,
			"DELETE FROM names WHERE space = ?1 AND replica = ?2",
			params![space, replica],
		)?;
		for (sealed, size) in record.parts() {
			execute(
				&transaction,
				"INSERT INTO names (sealed, space, replica, size) VALUES (?1, ?2, ?3, ?4)",
				params![
					sealed.to_multihash(),
					space,
					replica,
					i64::try_from(*size).unwrap_or(i64::MAX)
				],
			)?;
		}
		for part in parts {
			let (bytes, file) = match part.holds {
				Holds::Bytes(bytes) => (Some(bytes), None),
				Holds::File(name) => (None, Some(name)),
				Holds::Elsewhere(path) => {
					let name = new_name(&mut UnwrapErr(SysRng));
					fs::create_dir_all(&self.files)?;
					let here = self.files.join(&name);
					made.push(name.clone());
					// Where the file system has no such links, a copy.
					if fs::hard_link(&path, &here).is_err() {
						fs::copy(&path, &here)?;
						File::options().write(true).open(&here)?.sync_all()?;
					}
					sync_directory(&self.files);
					(None, Some(name))
				}
			};
			insert_part(&transaction, &part.sealed, (bytes, file))?;
		}
		let gone = drop_unnamed(&transaction)?;
		let named = files_named(&transaction)?;
		sweep(&self.files, &named)?;
		transaction.commit().map_err(StoreError::Database)?;
		self.remove(&gone);
		self.truncate_log()?;
		Ok(true)
	}

	/// Seals a content of `length` bytes as a part, under a new key, to keep with the record
	/// that names it; returns what the content was, too.
	///
	/// # Errors
	///
	/// Returns an error if the content cannot be read, or the part cannot be written.
	pub fn seal(
		&self,
		(content, length): (impl Read, u64),
		rng: &mut impl CryptoRng,
	) -> Result<(SealedBlob, Key, NewPart), StoreError> {
		let key = Key::generate(rng);
		let blocks = BlobBlocks::Contents;
		if length <= LARGEST_ROW {
			let mut bytes = Vec::new();
			let sealed = seal_compressed_blob(&key, blocks, content, &mut bytes, rng)?;
			let size = bytes.len() as u64;
			let holds = if size > LARGEST_ROW {
				Holds::File(self.write(&mut bytes.as_slice())?.0)
			} else {
				Holds::Bytes(bytes)
			};
			let part = NewPart {
				sealed: sealed.sealed,
				size,
				holds,
			};
			return Ok((sealed, key, part));
		}
		let (name, file) = self.create()?;
		let mut writer = Hashing::new(io::BufWriter::new(file));
		let done =
			seal_compressed_blob(&key, blocks, content, &mut writer, rng).and_then(|sealed| {
				writer.flush()?;
				writer.inner.get_ref().sync_all()?;
				Ok(sealed)
			});
		let sealed = match done {
			Ok(sealed) => sealed,
			Err(error) => {
				self.remove(&[name]);
				return Err(StoreError::Io(error));
			}
		};
		sync_directory(&self.files);
		let part = NewPart {
			sealed: sealed.sealed,
			size: writer.written,
			holds: Holds::File(name),
		};
		Ok((sealed, key, part))
	}

	/// A part of a file that is a sealed blob already and stays as it is for good, as one of
	/// the saves', which the drafts then share.
	///
	/// # Errors
	///
	/// Returns an error if the file cannot be read.
	pub fn share(&self, path: PathBuf) -> Result<NewPart, StoreError> {
		let mut hashing = Hashing::new(io::sink());
		io::copy(&mut File::open(&path)?, &mut hashing)?;
		Ok(NewPart {
			sealed: hashing.hasher.finalize(),
			size: hashing.written,
			holds: Holds::Elsewhere(path),
		})
	}

	/// The parts that records name and that are not held.
	///
	/// # Errors
	///
	/// Returns an error if the database fails.
	pub fn lacking(&self) -> Result<BTreeSet<Hash>, StoreError> {
		let lacking = self.rows(
			"SELECT DISTINCT sealed FROM names WHERE sealed NOT IN (SELECT sealed FROM parts)",
			params![],
			|row| hash_in(row, 0),
		)?;
		Ok(lacking.into_iter().collect())
	}

	/// Whether a record names a part of this hash and size that is not held.
	///
	/// # Errors
	///
	/// Returns an error if the database fails.
	pub fn lacks(&self, sealed: &Hash, size: u64) -> Result<bool, StoreError> {
		(self.database.connection())
			.query_row(
				"SELECT EXISTS (SELECT 1 FROM names WHERE sealed = ?1 AND size = ?2)
				 AND NOT EXISTS (SELECT 1 FROM parts WHERE sealed = ?1)",
				params![sealed.to_multihash(), i64::try_from(size).unwrap_or(-1)],
				|row| row.get(0),
			)
			.map_err(StoreError::Database)
	}

	/// Whether a part is held.
	///
	/// # Errors
	///
	/// Returns an error if the database fails.
	pub fn holds(&self, sealed: &Hash) -> Result<bool, StoreError> {
		(self.database.connection())
			.query_row(
				"SELECT EXISTS (SELECT 1 FROM parts WHERE sealed = ?1)",
				params![sealed.to_multihash()],
				|row| row.get(0),
			)
			.map_err(StoreError::Database)
	}

	/// Takes a part from another replica, whose `size` bytes `bytes` reads; returns whether it
	/// kept it: only one that a record names and that is not held, and whose bytes have the
	/// sealed hash.
	///
	/// # Errors
	///
	/// Returns an error if the bytes cannot be read, or the part cannot be written.
	pub fn receive(
		&mut self,
		sealed: &Hash,
		size: u64,
		bytes: &mut dyn Read,
	) -> Result<bool, StoreError> {
		if !self.lacks(sealed, size)? {
			return Ok(false);
		}
		let mut bytes = bytes.take(size);
		let (row, file) = if size <= LARGEST_ROW {
			let mut row = Vec::new();
			bytes.read_to_end(&mut row)?;
			if row.len() as u64 != size || Hash::of(&row) != *sealed {
				return Ok(false);
			}
			(Some(row), None)
		} else {
			let (name, written, hash) = self.write_hashed(&mut bytes)?;
			if written != size || hash != *sealed {
				self.remove(&[name]);
				return Ok(false);
			}
			(None, Some(name))
		};
		let made: Vec<String> = file.iter().cloned().collect();
		let kept = self.insert_if_named(sealed, (row, file));
		if !matches!(kept, Ok(true)) {
			self.remove(&made);
		}
		kept
	}

	/// Keeps a part that came, if a record still names it and no other sync brought it.
	fn insert_if_named(
		&mut self,
		sealed: &Hash,
		part: (Option<Vec<u8>>, Option<String>),
	) -> Result<bool, StoreError> {
		let transaction =
			(self.database.connection_mut().transaction()).map_err(StoreError::Database)?;
		let wanted: bool = transaction
			.query_row(
				"SELECT EXISTS (SELECT 1 FROM names WHERE sealed = ?1)
				 AND NOT EXISTS (SELECT 1 FROM parts WHERE sealed = ?1)",
				params![sealed.to_multihash()],
				|row| row.get(0),
			)
			.map_err(StoreError::Database)?;
		if wanted {
			insert_part(&transaction, sealed, part)?;
			transaction.commit().map_err(StoreError::Database)?;
		}
		Ok(wanted)
	}

	/// The bytes of a part that is held, with its size.
	///
	/// # Errors
	///
	/// Returns an error if the database fails, or the part's file cannot be read.
	pub fn open_part(&self, sealed: &Hash) -> Result<Option<(u64, PartBytes)>, StoreError> {
		let row: Option<(Option<Vec<u8>>, Option<String>)> = (self.database.connection())
			.query_row(
				"SELECT bytes, file FROM parts WHERE sealed = ?1",
				params![sealed.to_multihash()],
				|row| Ok((row.get(0)?, row.get(1)?)),
			)
			.optional()
			.map_err(StoreError::Database)?;
		match row {
			None => Ok(None),
			Some((Some(bytes), _)) => Ok(Some((
				bytes.len() as u64,
				PartBytes::Row(Cursor::new(bytes)),
			))),
			Some((None, Some(name))) => {
				let file = File::open(self.files.join(name))?;
				Ok(Some((file.metadata()?.len(), PartBytes::File(file))))
			}
			Some((None, None)) => Err(StoreError::Damaged(
				"a part of a draft without its bytes".to_owned(),
			)),
		}
	}

	/// Reads every part that is held, and lets go of those that are not what a record names any
	/// more, which come again as those that never came do. Returns how many were read, and how
	/// many of those went.
	///
	/// # Errors
	///
	/// Returns an error if the database fails.
	pub fn check(&mut self) -> Result<(usize, usize), StoreError> {
		let sealed = self.rows("SELECT sealed FROM parts", params![], |row| hash_in(row, 0))?;
		let mut damaged = Vec::new();
		for part in &sealed {
			let is_whole = self.open_part(part).and_then(|held| {
				// One that went meanwhile is not damaged.
				let Some((_, mut bytes)) = held else {
					return Ok(true);
				};
				let mut hashing = Hashing::new(io::sink());
				io::copy(&mut bytes, &mut hashing)?;
				Ok(hashing.hasher.finalize() == *part)
			});
			match is_whole {
				Ok(true) => {}
				Ok(false) | Err(StoreError::Io(_) | StoreError::Damaged(_)) => damaged.push(part),
				Err(error) => return Err(error),
			}
		}
		let mut went = 0;
		for part in damaged {
			let file: Option<Option<String>> = (self.database.connection())
				.query_row(
					"DELETE FROM parts WHERE sealed = ?1 RETURNING file",
					params![part.to_multihash()],
					|row| row.get(0),
				)
				.optional()
				.map_err(StoreError::Database)?;
			went += usize::from(file.is_some());
			self.remove(&file.flatten().into_iter().collect::<Vec<_>>());
		}
		Ok((sealed.len(), went))
	}

	/// The versions, by their files and contents, that were found in a space of those that its
	/// drafts hold or were edited from, each with whether it was purged since.
	///
	/// # Errors
	///
	/// Returns an error if the database fails.
	pub fn known(&self, space: SpaceId) -> Result<KnownVersions, StoreError> {
		let known = self.rows(
			"SELECT entity, content, purged FROM known WHERE space = ?1",
			params![space.as_bytes()],
			|row| {
				let version = (EntityId::from_bytes(row.get(0)?), hash_in(row, 1)?);
				Ok((version, row.get(2)?))
			},
		)?;
		Ok(known.into_iter().collect())
	}

	/// How many purges of a space there were when its versions were last noted, if they were.
	///
	/// # Errors
	///
	/// Returns an error if the database fails.
	pub fn looked(&self, space: SpaceId) -> Result<Option<usize>, StoreError> {
		let purges: Option<i64> = (self.database.connection())
			.query_row(
				"SELECT purges FROM looked WHERE space = ?1",
				params![space.as_bytes()],
				|row| row.get(0),
			)
			.optional()
			.map_err(StoreError::Database)?;
		Ok(purges.and_then(|purges| usize::try_from(purges).ok()))
	}

	/// Notes which versions of a space are known, in place of those noted before, after so many
	/// `purges` in it.
	///
	/// # Errors
	///
	/// Returns an error if the database fails.
	pub fn note_known(
		&mut self,
		space: SpaceId,
		(purges, known): (usize, &KnownVersions),
	) -> Result<(), StoreError> {
		let transaction =
			(self.database.connection_mut().transaction()).map_err(StoreError::Database)?;
		execute(
			&transaction,
			"DELETE FROM known WHERE space = ?1",
			params![space.as_bytes()],
		)?;
		for ((entity, content), purged) in known {
			execute(
				&transaction,
				"INSERT INTO known (space, entity, content, purged) VALUES (?1, ?2, ?3, ?4)",
				params![
					space.as_bytes(),
					entity.as_bytes(),
					content.to_multihash(),
					purged
				],
			)?;
		}
		execute(
			&transaction,
			"INSERT OR REPLACE INTO looked (space, purges) VALUES (?1, ?2)",
			params![space.as_bytes(), i64::try_from(purges).unwrap_or(i64::MAX)],
		)?;
		transaction.commit().map_err(StoreError::Database)
	}

	/// Deletes the records of a space, with their parts.
	///
	/// # Errors
	///
	/// Returns an error if the database fails.
	pub fn forget_space(&mut self, space: SpaceId) -> Result<(), StoreError> {
		let transaction =
			(self.database.connection_mut().transaction()).map_err(StoreError::Database)?;
		for table in ["records", "names", "known", "looked"] {
			execute(
				&transaction,
				&format!("DELETE FROM {table} WHERE space = ?1"),
				params![space.as_bytes()],
			)?;
		}
		let gone = drop_unnamed(&transaction)?;
		transaction.commit().map_err(StoreError::Database)?;
		self.remove(&gone);
		self.truncate_log()
	}

	/// How many parts are held.
	///
	/// # Errors
	///
	/// Returns an error if the database fails.
	pub fn parts_held(&self) -> Result<usize, StoreError> {
		let count: i64 = (self.database.connection())
			.query_row("SELECT COUNT(*) FROM parts", [], |row| row.get(0))
			.map_err(StoreError::Database)?;
		Ok(usize::try_from(count).unwrap_or(0))
	}

	fn rows<T>(
		&self,
		sql: &str,
		values: impl rusqlite::Params,
		read: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
	) -> Result<Vec<T>, StoreError> {
		let mut statement =
			(self.database.connection().prepare_cached(sql)).map_err(StoreError::Database)?;
		let rows = statement
			.query_map(values, read)
			.and_then(Iterator::collect)
			.map_err(StoreError::Database)?;
		Ok(rows)
	}

	/// A new file of the drafts' folder, with its name.
	fn create(&self) -> Result<(String, File), StoreError> {
		fs::create_dir_all(&self.files)?;
		let name = new_name(&mut UnwrapErr(SysRng));
		let file = File::create_new(self.files.join(&name))?;
		Ok((name, file))
	}

	/// Writes a new file, to the disk, and returns its name.
	fn write(&self, bytes: &mut dyn Read) -> Result<(String, u64), StoreError> {
		let (name, size, _) = self.write_hashed(bytes)?;
		Ok((name, size))
	}

	fn write_hashed(&self, bytes: &mut dyn Read) -> Result<(String, u64, Hash), StoreError> {
		let (name, file) = self.create()?;
		let mut writer = Hashing::new(file);
		let written = io::copy(bytes, &mut writer).and_then(|_| writer.inner.sync_all());
		if let Err(error) = written {
			self.remove(&[name]);
			return Err(StoreError::Io(error));
		}
		sync_directory(&self.files);
		Ok((name, writer.written, writer.hasher.finalize()))
	}

	/// Deletes files that no row names; one that stays all the same goes with those that a
	/// crash leaves.
	fn remove(&self, names: &[String]) {
		for name in names {
			let _ = fs::remove_file(self.files.join(name));
		}
	}

	/// Empties the write-ahead log, so that what went is on the disk no more. One that another
	/// connection reads meanwhile is emptied after a later change.
	fn truncate_log(&self) -> Result<(), StoreError> {
		(self.database.connection())
			.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
			.map_err(StoreError::Database)
	}
}

/// Deletes the files that no row names, as a crash leaves them, but those that a program may
/// be writing now.
fn sweep(files: &Path, named: &BTreeSet<String>) -> Result<(), StoreError> {
	let entries = match fs::read_dir(files) {
		Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
		entries => entries?,
	};
	for entry in entries {
		let entry = entry?;
		let is_named = (entry.file_name().to_str()).is_some_and(|name| named.contains(name));
		let is_old = (entry.metadata().and_then(|found| found.modified())).is_ok_and(|at| {
			(SystemTime::now().duration_since(at)).is_ok_and(|age| age > LEFT_AFTER)
		});
		if !is_named && is_old {
			let _ = fs::remove_file(entry.path());
		}
	}
	Ok(())
}

fn new_name(rng: &mut impl CryptoRng) -> String {
	let mut name = [0; 16];
	rng.fill_bytes(&mut name);
	format!("{:032x}", u128::from_be_bytes(name))
}

fn execute(
	connection: &Connection,
	sql: &str,
	values: impl rusqlite::Params,
) -> Result<usize, StoreError> {
	connection
		.prepare_cached(sql)
		.and_then(|mut statement| statement.execute(values))
		.map_err(StoreError::Database)
}

fn insert_part(
	connection: &Connection,
	sealed: &Hash,
	(bytes, file): (Option<Vec<u8>>, Option<String>),
) -> Result<(), StoreError> {
	execute(
		connection,
		"INSERT OR REPLACE INTO parts (sealed, bytes, file) VALUES (?1, ?2, ?3)",
		params![sealed.to_multihash(), bytes, file],
	)?;
	Ok(())
}

/// Deletes the rows of the parts that no record names, and returns the files of those.
fn drop_unnamed(connection: &Connection) -> Result<Vec<String>, StoreError> {
	const UNNAMED: &str = "sealed NOT IN (SELECT sealed FROM names)";
	let mut statement = connection
		.prepare_cached(&format!(
			"SELECT file FROM parts WHERE file IS NOT NULL AND {UNNAMED}"
		))
		.map_err(StoreError::Database)?;
	let files = statement
		.query_map([], |row| row.get(0))
		.and_then(Iterator::collect)
		.map_err(StoreError::Database)?;
	execute(
		connection,
		&format!("DELETE FROM parts WHERE {UNNAMED}"),
		params![],
	)?;
	Ok(files)
}

fn files_named(connection: &Connection) -> Result<BTreeSet<String>, StoreError> {
	let mut statement = connection
		.prepare_cached("SELECT file FROM parts WHERE file IS NOT NULL")
		.map_err(StoreError::Database)?;
	statement
		.query_map([], |row| row.get(0))
		.and_then(Iterator::collect)
		.map_err(StoreError::Database)
}

fn hash_in(row: &Row<'_>, column: usize) -> rusqlite::Result<Hash> {
	let bytes: Vec<u8> = row.get(column)?;
	Hash::from_multihash(&bytes).map_err(|error| {
		rusqlite::Error::FromSqlConversionFailure(
			column,
			rusqlite::types::Type::Blob,
			Box::new(error),
		)
	})
}
