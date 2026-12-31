//! The state file: a space's state kept on disk in an encrypted database, read as needed
//! ([technical design: the state file]).
//!
//! [technical design: the state file]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#75-the-state-file

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use nibkeep_base::cbor::{self, FromCbor, ToCbor, Value as Cbor};
use nibkeep_base::{EntityId, Hash, StatementId};
use nibkeep_crypto::Key;
use nibkeep_crypto::rand_core::CryptoRng;
use nibkeep_model::storage::{
	About, Held, Origin, Recorded, Removal, Scope, Statements, is_told_apart, told_apart,
};
use nibkeep_model::{FieldName, Qualifiers, Statement, TypeName, Value, fields};
use nibkeep_std::{CONTENT, PACK};
use nibkeep_time::Timestamp;
use rusqlite::{Row, params};

use crate::changes::{Changes, Of};
use crate::index::{Fields, Indexed, Noted, Postings, ValueKey};
use crate::{EncryptedDatabase, StoreError};

/// The version of the state file's format, which SQLite keeps as the database's
/// `user_version`. A new file has version 0 until its tables are made.
const FORMAT: i64 = 9;

/// How much of the state file SQLite keeps in memory, in KiB, taken as it is used: SQLite's
/// default of 2,000 KiB holds the index of statement IDs of some 20,000 statements, and
/// building the indexes of the search anew, as a purge or a field whose last writer wins
/// does, looks each statement up by ID and reads that index from the file over and over
/// once it has outgrown the cache. With 32 MiB, building them anew for 10,007 entities took
/// a third of the time, listing them a fifth less, and writing changes was as quick as
/// before, since a change's pages are written once at its commit whatever the cache holds.
const CACHE_KIB: i64 = 32 * 1024;

/// How much of the state file SQLite may keep in memory while a transaction writes it, in
/// KiB: the pages a transaction changed stay in the cache until it ends. Before entities were
/// numbered, a batch of 1,000 changes to entities spread through a file of 112 MB filled 32
/// MiB with them, and SQLite then read every other page from the file again each time it was
/// needed, 2.4 million reads in an import of 49,638 entities; with 128 MiB, it read 508. With
/// entities numbered, importing 119,645 entities and credits on a Windows laptop took 76
/// seconds with 128 MiB and 124 with 32, and the importing process peaked at 260 MB either
/// way. The cache is taken only as it is used, and shrinks back to [`CACHE_KIB`] when the
/// transaction ends.
const WRITING_CACHE_KIB: i64 = 128 * 1024;

/// How many pages the write-ahead log of the state file holds before a commit copies them
/// into the database, SQLite's checkpoint: ten times SQLite's default, so that a page that
/// many batches change is copied, and the database synchronized, a tenth as often. The
/// import above took 94 seconds with SQLite's default.
const CHECKPOINT_PAGES: i64 = 10_000;

/// The tables of the state file.
///
/// Statements are numbered as they come, and so are entities, fields and types as the file
/// first holds anything of them; rows and indexes refer to them by those numbers, which are
/// small and in the order of writing, where IDs are 16 random bytes: rows go to the end of
/// their tables rather than to random places, what is written together is kept together, and
/// the indexes stay small. Changes go by their numbers in the log file ([`Changes`]), whose
/// row there tells their time.
///
/// A row of `statements` tells everything of a statement but its value and qualifiers, which
/// `contents` keeps while it is current: once another statement replaced it, they are read
/// from the payload of its change. A value that is a reference, or an entity's type, its row
/// tells by itself, so that `contents` holds it only if it is qualified, and then for good:
/// where files were, and what is a folder, is read without a payload. `blobs` finds the
/// statements, current or not, that hold a content, by a number made of its hash.
///
/// An operation that superseded a statement that had not arrived, or that was held of another
/// entity, or one of the earlier form, which names no entity, is noted apart, with the entity
/// it named, so that a statement that arrives later is superseded as the operations about its
/// entity say. Where statements of several entities have one ID, which only a faulty replica
/// makes, each goes by an ID of its own, which `apart` tells with the one that operations name:
/// `supersessions`, `replaced` and `removed` hold what operations name, and the other tables
/// what the statements go by. So is every retraction of secret
/// statements, which supersedes none of the statements the file holds, all ordinary ones, and
/// only secret statements opened beside it: its entity is the single byte 1, which no entity's
/// 16 bytes are. A change that asserted a statement besides the one it is recorded by, as two
/// devices that run one migration at once both do, is noted too, so that a purge of the
/// statement takes it as well.
///
/// The one statement that replaced another is in the other's row; what else an ordinary
/// statement replaced, such as one that has not arrived, is in `replaced`. A secret one's is
/// sealed with it, and kept in memory once it is opened. Each retraction that named a statement
/// is kept with the entity it named, by which a value edited apart from its removal is found.
/// Of the fields of entities, by the entity their statements show under, those whose value
/// is a merge of edits made apart, or may be in conflict, are noted, so that neither a
/// search nor a list of conflicts reads every statement. The commits not known to be whole yet
/// are listed, so that finding those that are not reads no other: each is listed as the file
/// takes it in, and leaves the list for good once all its parts are here.
const TABLES: &str = "
	CREATE TABLE entities (
		n INTEGER PRIMARY KEY,
		id BLOB NOT NULL UNIQUE
	);
	CREATE TABLE fields (
		n INTEGER PRIMARY KEY,
		name TEXT NOT NULL UNIQUE
	);
	CREATE TABLE types (
		n INTEGER PRIMARY KEY,
		name TEXT NOT NULL UNIQUE
	);
	CREATE TABLE statements (
		n INTEGER PRIMARY KEY,
		id BLOB NOT NULL UNIQUE,
		entity INTEGER NOT NULL,
		field INTEGER NOT NULL,
		reference INTEGER,
		type INTEGER,
		change INTEGER NOT NULL,
		millis INTEGER,
		counter INTEGER,
		superseded INTEGER,
		replaced_by INTEGER
	);
	CREATE TABLE contents (
		n INTEGER PRIMARY KEY,
		content BLOB NOT NULL
	);
	CREATE TABLE blobs (
		hash INTEGER NOT NULL,
		n INTEGER NOT NULL,
		PRIMARY KEY (hash, n)
	) WITHOUT ROWID;
	CREATE TABLE asserted_again (
		id BLOB NOT NULL,
		change INTEGER NOT NULL,
		PRIMARY KEY (id, change)
	) WITHOUT ROWID;
	CREATE TABLE apart (
		goes_by BLOB PRIMARY KEY NOT NULL,
		id BLOB NOT NULL
	) WITHOUT ROWID;
	CREATE TABLE supersessions (
		id BLOB NOT NULL,
		entity BLOB NOT NULL,
		change INTEGER NOT NULL,
		PRIMARY KEY (id, entity)
	) WITHOUT ROWID;
	CREATE TABLE replaced (
		statement INTEGER NOT NULL,
		replaced BLOB NOT NULL,
		PRIMARY KEY (statement, replaced)
	) WITHOUT ROWID;
	CREATE TABLE removed (
		id BLOB NOT NULL,
		entity BLOB NOT NULL,
		change INTEGER NOT NULL,
		PRIMARY KEY (id, entity, change)
	) WITHOUT ROWID;
	CREATE TABLE mark (
		only INTEGER PRIMARY KEY NOT NULL CHECK (only = 0),
		change INTEGER NOT NULL,
		tag BLOB NOT NULL,
		later INTEGER NOT NULL
	) WITHOUT ROWID;
	CREATE TABLE unapplied (
		change INTEGER PRIMARY KEY
	);
	CREATE TABLE unsettled (
		entity INTEGER PRIMARY KEY
	);
	CREATE TABLE indexed (
		statement INTEGER PRIMARY KEY,
		entity INTEGER NOT NULL,
		shown INTEGER NOT NULL,
		deleted INTEGER NOT NULL,
		field INTEGER NOT NULL,
		value BLOB NOT NULL,
		words TEXT NOT NULL,
		name TEXT
	);
	CREATE TABLE under_deletions (
		entity INTEGER PRIMARY KEY,
		there INTEGER NOT NULL
	);
	CREATE TABLE words (
		word TEXT NOT NULL,
		statement INTEGER NOT NULL,
		PRIMARY KEY (word, statement)
	) WITHOUT ROWID;
	CREATE TABLE indexed_fields (
		only INTEGER PRIMARY KEY NOT NULL CHECK (only = 0),
		secret TEXT NOT NULL,
		last_writer_wins TEXT NOT NULL,
		codes TEXT NOT NULL,
		one_value TEXT NOT NULL
	) WITHOUT ROWID;
	CREATE TABLE noted_values (
		entity INTEGER NOT NULL,
		field INTEGER NOT NULL,
		merged INTEGER NOT NULL,
		conflict INTEGER NOT NULL,
		PRIMARY KEY (entity, field)
	) WITHOUT ROWID;
";

/// The indexes of the state file, which are not part of its version: an opened file that lacks
/// one gets it, as SQLite keeps every index a file has in step whichever program writes.
///
/// Of an entity's field, the current statements stand together before those superseded, as
/// null sorts first, so that reading them passes over none of the earlier ones. References are
/// found by their field, then by what they refer to, so that where everything was is read
/// without the rest. What is of a type is found so too: a space holds a commit for each time
/// its folders were committed, which reading its files and folders passes over. The packs and
/// the versions of files, current or not, stand apart by their entities ([`Listed`]), so that
/// looking for old versions to pack passes over nothing else.
const INDEXES: &str = "
	CREATE INDEX IF NOT EXISTS statements_of_field ON statements (entity, field, superseded);
	CREATE INDEX IF NOT EXISTS statements_by_reference ON statements (field, reference)
		WHERE reference IS NOT NULL;
	CREATE INDEX IF NOT EXISTS statements_in_field ON statements (field)
		WHERE superseded IS NULL;
	CREATE INDEX IF NOT EXISTS statements_of_type ON statements (type) WHERE type IS NOT NULL;
	CREATE INDEX IF NOT EXISTS packs_of ON statements (entity) WHERE field = 1;
	CREATE INDEX IF NOT EXISTS versions_of ON statements (entity) WHERE field = 2;
	CREATE INDEX IF NOT EXISTS statements_replaced_by ON statements (replaced_by)
		WHERE replaced_by IS NOT NULL;
	CREATE INDEX IF NOT EXISTS replaced_by ON replaced (replaced);
	CREATE INDEX IF NOT EXISTS removed_of_entity ON removed (entity);
	CREATE INDEX IF NOT EXISTS apart_by_id ON apart (id);
	CREATE INDEX IF NOT EXISTS indexed_by_value ON indexed (field, value);
	CREATE INDEX IF NOT EXISTS indexed_by_shown ON indexed (shown);
	CREATE INDEX IF NOT EXISTS indexed_by_name ON indexed (name) WHERE name IS NOT NULL;
	CREATE INDEX IF NOT EXISTS indexed_gone ON indexed (shown) WHERE deleted = 1;
	CREATE INDEX IF NOT EXISTS noted_conflicts ON noted_values (entity, field)
		WHERE conflict = 1;
";

/// A field that has the same number in every state file, so that an index of [`INDEXES`] holds
/// its statements alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Listed {
	/// The packs of files' versions.
	Packs = 1,
	/// The contents of files.
	Versions = 2,
}

impl Listed {
	const ALL: [(Self, FieldName); 2] = [(Self::Packs, PACK), (Self::Versions, CONTENT)];
}

/// The field of a commit's folder, which every commit has a value of
/// (`docs/spec/files.md`, section 8).
const COMMIT_OF: FieldName = FieldName::from_static("std.revision-of");

/// What the key is derived for that the numbers in `blobs` are made with, from the key that the
/// file's own is sealed under.
const CONTENTS_CONTEXT: &str = "nibkeep 2026-12 contents";

/// The columns that a statement of a known entity is read from, in the order [`Kept::of`]
/// reads them, from the tables of [`FROM_KEPT`]. Where the entity is not known, `e.id` comes
/// after them, from [`OF_ENTITY`], as [`Kept::from_row`] reads it.
const KEPT: &str = "s.id, s.field, r.id, t.name, s.change, s.millis, s.counter, s.superseded,
	c.content";

/// The tables that a statement is read from: the statements as `s`, and the entities referred
/// to, the types and the contents that go with each statement found, looked up by number.
const FROM_KEPT: &str = "FROM statements s LEFT JOIN entities r ON r.n = s.reference
	LEFT JOIN types t ON t.n = s.type
	LEFT JOIN contents c ON c.n = s.n";

/// The ID that operations name the statement by which goes by `?1`.
const NAMED: &str = "coalesce((SELECT id FROM apart WHERE goes_by = ?1), ?1)";

/// The entity of each statement found, looked up by number. A number that no entity has reads
/// as null, which is damage, rather than leaving the statement out.
const OF_ENTITY: &str = "LEFT JOIN entities e ON e.n = s.entity";

/// The columns that what is indexed of a statement is read from, in the order
/// [`IndexedRow::from_row`] reads them, from the tables of [`FROM_INDEXED`].
const INDEXED: &str = "e.id, shown.id, i.deleted, i.field, i.value, i.words, i.name";

/// The fields of an entity, `?1`, by number, as the table `held`, whose last row is null: each
/// after the last by one look into the index of fields, rather than a walk through every
/// statement of the entity.
const FIELDS_OF: &str = "WITH RECURSIVE held(field) AS (
		SELECT min(field) FROM statements WHERE entity = ?1
		UNION ALL
		SELECT (SELECT min(s.field) FROM statements s
				WHERE s.entity = ?1 AND s.field > held.field)
			FROM held WHERE held.field IS NOT NULL
	)";

/// The tables that what is indexed of a statement is read from, named as [`INDEXED`] names
/// them, with the statement as `s`, and the entities it is of and shows under looked up by
/// number for each row found, as [`FROM_KEPT`] looks them up.
const FROM_INDEXED: &str = "FROM indexed i JOIN statements s ON s.n = i.statement
	LEFT JOIN entities e ON e.n = i.entity
	LEFT JOIN entities shown ON shown.n = i.shown";

/// How many numbers of entities a state file keeps in memory once it has looked them up:
/// some 3 MB. Looking an entity's number up in the file made the queries of an entity's
/// fields, which search asks for each entity it finds, a quarter slower.
const NUMBERS_KEPT: usize = 1 << 16;

/// How far into the log file a state file goes: the last change that it covers, with that
/// change's tag, which tells whether it is the same log file, and the last note that it covers
/// of a change whose row changed later.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mark {
	/// The change's number.
	pub change: i64,
	/// The tag that the log file stored it with.
	pub tag: Vec<u8>,
	/// The number of the last row of `later`, or 0.
	pub later: i64,
}

/// The names of fields that were looked up, by number and the other way round: a space uses a
/// few hundred.
#[derive(Debug, Default)]
struct FieldNames {
	numbers: HashMap<FieldName, i64>,
	names: HashMap<i64, FieldName>,
	/// Those that the file holds nothing of, as the transaction that has begun sees it: most
	/// of the fields that a search asks each entity for are ones that the space does not use.
	/// Another program may add one once the transaction ended, so the next forgets them.
	missing: HashSet<FieldName>,
}

impl FieldNames {
	fn keep(&mut self, field: &FieldName, number: i64) {
		self.missing.remove(field);
		self.numbers.insert(field.clone(), number);
		self.names.insert(number, field.clone());
	}

	fn clear(&mut self) {
		self.numbers.clear();
		self.names.clear();
		self.missing.clear();
	}
}

/// A space's state on disk: the storage of a [`State`](nibkeep_model::State) in an
/// encrypted database of its own.
///
/// It is written only in transactions, which [`StateFile::begin`] and
/// [`StateFile::commit`] make, so that every operation is applied whole, and many, such as
/// the operations of many changes, are synchronized together. The first error in a
/// transaction ends it, leaving out what it wrote, so that no failure keeps the database's
/// write lock from other processes.
///
/// It goes with a log file, whose changes it names by number, and which holds the contents of
/// the statements that others replaced ([`Changes`]).
#[derive(Debug)]
pub struct StateFile {
	/// The database, unless it was closed to be made again, and could not be.
	database: Option<EncryptedDatabase>,
	path: PathBuf,
	/// The key of the numbers that `blobs` finds contents by.
	contents_key: Key,
	/// The changes that made its statements.
	changes: Arc<dyn Changes>,
	/// Whether the file turned out damaged: it is then deleted when it is dropped, so that
	/// it is made again, unless it is made again before.
	damaged: Cell<bool>,
	/// Whether the transaction that has begun wrote anything.
	wrote: Cell<bool>,
	/// Whether the transaction that has begun only brings up to date what the file derives
	/// from itself, such as the indexes, as one that [`StateFile::begin_derived`] begins:
	/// if it fails, the file is as it was, and lacks nothing of the log file.
	derived: Cell<bool>,
	/// Whether a transaction that wrote, and not only what the file derives from itself,
	/// ended in an error, so that the file lacks what the log file holds: nothing is read or
	/// written until a transaction begins anew, which building the log again from the files
	/// does.
	lost: Cell<bool>,
	/// The numbers of entities looked up lately, which never change once committed. Those of
	/// a transaction, or a part of one, that is left out are forgotten with it, as it may
	/// have numbered them; and all of them once there are [`NUMBERS_KEPT`].
	numbers: RefCell<HashMap<EntityId, i64>>,
	/// The names and numbers of fields looked up lately, forgotten as those of entities are.
	fields: RefCell<FieldNames>,
	/// How many steps SQLite took in the file's queries, as [`StateFile::steps`] says.
	steps: Cell<u64>,
}

impl Drop for StateFile {
	fn drop(&mut self) {
		if self.damaged.get() {
			self.database = None;
			let _ = remove_files(&self.path);
		}
	}
}

impl StateFile {
	/// Opens the state file at `path` with `key`, making it if it does not exist. `changes` are
	/// those of the log file that it goes with. `rng` makes the file's own key and the nonces
	/// of what is written, so it must be a cryptographically secure generator, such as the
	/// operating system's.
	///
	/// # Errors
	///
	/// Returns [`StoreError::State`] if the file has an earlier format version, is damaged
	/// or is not one that `key` opens, [`StoreError::Newer`] if it has a later one, and the
	/// other errors of [`EncryptedDatabase::open`].
	pub fn open(
		path: &Path,
		key: &Key,
		changes: Arc<dyn Changes>,
		rng: impl CryptoRng + Send + 'static,
	) -> Result<Self, StoreError> {
		Ok(Self {
			database: Some(open_database(path, key, rng)?),
			path: path.to_owned(),
			contents_key: key.derive(CONTENTS_CONTEXT),
			changes,
			damaged: Cell::new(false),
			wrote: Cell::new(false),
			derived: Cell::new(false),
			lost: Cell::new(false),
			numbers: RefCell::default(),
			fields: RefCell::default(),
			steps: Cell::new(0),
		})
	}

	/// Opens the state file at `path` with `key`, as [`StateFile::open`] does, and makes it
	/// again, empty, if it cannot be used: if it is damaged, of an earlier format, or not one
	/// that `key` opens, such as one cut short while it was made. `rng` makes a generator
	/// for each try. Only a process that has the space to itself may do this.
	///
	/// # Errors
	///
	/// Returns [`StoreError::Newer`] for a file of a later format, which stays as it is, and
	/// an error if the file cannot be opened or made again.
	pub fn open_or_make<R: CryptoRng + Send + 'static>(
		path: &Path,
		key: &Key,
		changes: &Arc<dyn Changes>,
		rng: impl Fn() -> R,
	) -> Result<Self, StoreError> {
		match Self::open(path, key, Arc::clone(changes), rng()) {
			Err(StoreError::State(_)) => {
				remove_files(path)?;
				Self::open(path, key, Arc::clone(changes), rng())
			}
			opened => opened,
		}
	}

	/// Deletes the state file and makes it again, empty, for example when it turned out
	/// to be damaged, or not to match the log file. Only a process that has the space to
	/// itself may do this.
	///
	/// # Errors
	///
	/// Returns an error if the file cannot be deleted or made again; the state file is
	/// then unusable until it is opened again.
	pub fn remake(
		&mut self,
		key: &Key,
		rng: impl CryptoRng + Send + 'static,
	) -> Result<(), StoreError> {
		// Closed before its files are deleted.
		self.database = None;
		remove_files(&self.path)?;
		self.damaged.set(false);
		self.wrote.set(false);
		self.derived.set(false);
		self.lost.set(false);
		self.forget_numbers();
		self.database = Some(open_database(&self.path, key, rng)?);
		self.contents_key = key.derive(CONTENTS_CONTEXT);
		Ok(())
	}

	/// A number that changes whenever another connection, of this program or another, commits
	/// a change to the file: SQLite's `data_version`.
	///
	/// # Errors
	///
	/// Returns an error if the database fails.
	pub fn data_version(&self) -> Result<i64, StoreError> {
		crate::file::data_version(self.connection()?).map_err(database_error)
	}

	/// How many steps SQLite's virtual machine took in the queries of the file since it was
	/// opened. They follow what the queries read and nothing else, so a test can tell by them,
	/// on any computer, whether something reads more as a library grows.
	#[must_use]
	pub const fn steps(&self) -> u64 {
		self.steps.get()
	}

	/// Counts the steps that a query took, and has it count anew.
	fn count_steps(&self, query: &rusqlite::Statement<'_>) {
		let steps = query.reset_status(rusqlite::StatementStatus::VmStep);
		self.steps
			.set(self.steps.get() + u64::try_from(steps).unwrap_or(0));
	}

	/// What SQLite's own check of the database finds wrong, nothing if it is sound: it reads
	/// every page in use, through the VFS, which authenticates each. Damage that it finds
	/// marks the file damaged, as any read that finds damage does.
	///
	/// # Errors
	///
	/// Returns an error if the database fails, or is damaged.
	pub(crate) fn integrity_problems(&self) -> Result<Vec<String>, StoreError> {
		let connection = self.connection()?;
		let checked = (|| -> rusqlite::Result<Vec<String>> {
			let mut query = connection.prepare("PRAGMA integrity_check")?;
			let rows = query.query_map([], |row| row.get::<_, String>(0))?;
			rows.filter(|row| row.as_ref().map_or(true, |row| row != "ok"))
				.collect()
		})();
		match checked {
			Ok(problems) => {
				if !problems.is_empty() {
					self.damaged.set(true);
				}
				Ok(problems)
			}
			Err(error) => Err(self.ending(database_error(error))),
		}
	}

	/// Keeps the file when it is dropped, though it was found damaged: another program has
	/// the space open, and only one that has it alone may delete the file.
	pub(crate) fn keep(&self) {
		self.damaged.set(false);
	}

	/// Whether reading or writing found the file damaged since it was opened or made
	/// again: it is then made again before it is used for anything but reading, or when it
	/// is dropped.
	#[must_use]
	pub fn is_damaged(&self) -> bool {
		self.damaged.get()
	}

	/// The connection to the database.
	pub(crate) fn connection(&self) -> Result<&rusqlite::Connection, StoreError> {
		if self.lost.get() {
			return Err(StoreError::State(
				"a transaction that wrote ended in an error: the state file is built again \
				 from the log before the next change"
					.to_owned(),
			));
		}
		self.database
			.as_ref()
			.map(EncryptedDatabase::connection)
			.ok_or(StoreError::Broken)
	}

	/// The entities of the commits not known to be whole yet, in the order in which the file
	/// first held anything of them.
	///
	/// # Errors
	///
	/// Returns an error if the database fails, or is damaged.
	pub fn unsettled(&self) -> Result<Vec<EntityId>, StoreError> {
		let sql = "SELECT e.id FROM unsettled u LEFT JOIN entities e ON e.n = u.entity
				ORDER BY u.entity";
		self.query(sql, [], |row| entity_id(row, 0))
	}

	/// Lists the entity that a statement is of, if it is a commit's.
	fn unsettle(&self, statement: StatementId) -> Result<(), StoreError> {
		let Some(commit_of) = self.held_field(&COMMIT_OF)? else {
			return Ok(());
		};
		self.write(
			"INSERT OR IGNORE INTO unsettled (entity)
				SELECT entity FROM statements s WHERE id = ?1 AND EXISTS (
					SELECT 1 FROM statements WHERE entity = s.entity AND field = ?2
				)",
			params![statement.as_bytes(), commit_of],
		)
	}

	/// Takes commits off the list of those not known to be whole, in a transaction.
	pub(crate) fn settle(&self, commits: &[EntityId]) -> Result<(), StoreError> {
		for commit in commits {
			if let Some(number) = self.held_number(*commit)? {
				self.write("DELETE FROM unsettled WHERE entity = ?1", [number])?;
			}
		}
		Ok(())
	}

	/// How far into the log file the state file goes, if it covers any of it.
	///
	/// # Errors
	///
	/// Returns an error if the database fails, or is damaged.
	pub fn mark(&self) -> Result<Option<Mark>, StoreError> {
		Ok(self
			.query("SELECT change, tag, later FROM mark", [], |row| {
				Ok(Mark {
					change: row.get(0).map_err(database_error)?,
					tag: row.get(1).map_err(database_error)?,
					later: row.get(2).map_err(database_error)?,
				})
			})?
			.pop())
	}

	/// Records how far into the log file the state file goes, in the transaction that
	/// takes in the changes up to there. `unapplied` are the numbers of the changes, of those
	/// after the last mark, whose operations it does not hold: those of a change that waits for
	/// its payload, or adds nothing.
	///
	/// # Errors
	///
	/// Returns [`StoreError::Transaction`] outside a transaction, and an error if the
	/// database fails.
	pub fn set_mark(
		&mut self,
		mark: &Mark,
		unapplied: impl IntoIterator<Item = i64>,
	) -> Result<(), StoreError> {
		for change in unapplied {
			self.write(
				"INSERT OR IGNORE INTO unapplied (change) VALUES (?1)",
				[change],
			)?;
		}
		self.write(
			"INSERT OR REPLACE INTO mark (only, change, tag, later) VALUES (0, ?1, ?2, ?3)",
			params![mark.change, mark.tag, mark.later],
		)
	}

	/// Whether the state file holds the operations of the change whose hash is `change`, as its
	/// mark says: what the transaction that has begun takes in counts once the mark covers it.
	///
	/// # Errors
	///
	/// Returns an error if the database fails, or is damaged.
	pub fn has_applied(&self, change: &Hash) -> Result<bool, StoreError> {
		let Some(number) = self.number_of_change(change)? else {
			return Ok(false);
		};
		self.exists(
			"SELECT 1 FROM mark WHERE change >= ?1
				AND NOT EXISTS (SELECT 1 FROM unapplied WHERE change = ?1)",
			[number],
		)
	}

	/// Records that the state file holds the operations of the change whose hash is
	/// `change`, in the transaction that applies them, if its mark covers the change already.
	///
	/// # Errors
	///
	/// Returns [`StoreError::Transaction`] outside a transaction, and an error if the
	/// database fails.
	pub fn note_applied(&self, change: &Hash) -> Result<(), StoreError> {
		match self.number_of_change(change)? {
			Some(number) => self.write("DELETE FROM unapplied WHERE change = ?1", [number]),
			None => Ok(()),
		}
	}

	/// Begins a transaction, which holds the database's write lock until it ends, so that
	/// what it reads stays as it is.
	///
	/// # Errors
	///
	/// Returns an error if the database fails, or if a transaction has begun already.
	pub fn begin(&mut self) -> Result<(), StoreError> {
		self.begin_writing(false)
	}

	/// Begins a transaction, as [`StateFile::begin`] does, that only brings up to date what
	/// the file derives from itself, such as the indexes: if it fails, the file is as it was,
	/// and lacks nothing of the log file, so it can still be read.
	///
	/// # Errors
	///
	/// Returns an error if the database fails, or if a transaction has begun already.
	pub(crate) fn begin_derived(&mut self) -> Result<(), StoreError> {
		self.begin_writing(true)
	}

	/// Begins a transaction that writes, and notes whether it only writes what the file
	/// derives from itself. Only one that may take in what the log holds lets a file that
	/// lacks some of it be read again: what the file derives from itself cannot make up for
	/// it.
	fn begin_writing(&mut self, derived: bool) -> Result<(), StoreError> {
		if self.in_transaction() {
			return Err(StoreError::Transaction);
		}
		if !derived {
			self.lost.set(false);
		}
		self.wrote.set(false);
		self.derived.set(derived);
		self.fields.borrow_mut().missing.clear();
		self.cache(WRITING_CACHE_KIB);
		let begun = self.execute("BEGIN IMMEDIATE");
		if begun.is_err() {
			self.cache(CACHE_KIB);
		}
		begun
	}

	/// Lets SQLite keep up to `kib` KiB of the file in memory, freeing what is beyond. A
	/// cache of another size costs memory or time, never data, so a failure is let pass.
	fn cache(&self, kib: i64) {
		if let Ok(connection) = self.connection() {
			let _ = connection.pragma_update(None, "cache_size", -kib);
		}
	}

	/// Notes that the transaction ended in an error, here or in SQLite: if it wrote, and not
	/// only what the file derives from itself, the file lacks what it took in, and the next
	/// transaction has to begin anew.
	fn note_ended(&self) {
		if self.wrote.get() && !self.derived.get() {
			self.lost.set(true);
		}
		self.wrote.set(false);
		self.derived.set(false);
	}

	/// Whether a transaction has begun and not ended.
	#[must_use]
	pub fn in_transaction(&self) -> bool {
		self.database
			.as_ref()
			.is_some_and(|database| !database.connection().is_autocommit())
	}

	/// Commits the transaction, and synchronizes the database.
	///
	/// # Errors
	///
	/// Returns an error if the database fails, or if no transaction has begun.
	pub fn commit(&self) -> Result<(), StoreError> {
		// An error ends the transaction too, as `ending` notes.
		let committed = self.execute("COMMIT");
		if committed.is_ok() {
			self.wrote.set(false);
			self.derived.set(false);
			self.cache(CACHE_KIB);
		}
		committed
	}

	/// Runs `read` in one transaction that only reads, so that its queries take the
	/// database's lock once, not each on its own, and all see it as it was when the first
	/// began. In a transaction begun already, `read` just runs.
	///
	/// # Errors
	///
	/// Returns the error of `read`, or an error if the database fails.
	pub(crate) fn reading<T, E: From<StoreError>>(
		&self,
		read: impl FnOnce() -> Result<T, E>,
	) -> Result<T, E> {
		if self.in_transaction() {
			return read();
		}
		self.fields.borrow_mut().missing.clear();
		self.execute("BEGIN DEFERRED")?;
		let result = read();
		// An error of the database may have ended the transaction already.
		if self.in_transaction() {
			let ended = self.execute("COMMIT");
			if result.is_ok() {
				ended?;
			}
		}
		result
	}

	/// Leaves out what was written since the transaction began, and ends it.
	///
	/// # Errors
	///
	/// Returns an error if the database fails, or if no transaction has begun.
	pub fn rollback(&mut self) -> Result<(), StoreError> {
		self.wrote.set(false);
		self.derived.set(false);
		self.forget_numbers();
		let rolled_back = self.execute("ROLLBACK");
		self.cache(CACHE_KIB);
		rolled_back
	}

	/// Marks where a part of the transaction that has begun starts, so that it can be left
	/// out alone.
	pub(crate) fn savepoint(&mut self, which: Savepoint) -> Result<(), StoreError> {
		self.writing()?;
		self.execute(which.begin())
	}

	/// Keeps what was written since the savepoint, in the transaction.
	pub(crate) fn release(&mut self, which: Savepoint) -> Result<(), StoreError> {
		self.execute(which.release())
	}

	/// Leaves out what was written since the savepoint, and keeps the transaction.
	pub(crate) fn rollback_to_savepoint(&mut self, which: Savepoint) -> Result<(), StoreError> {
		self.forget_numbers();
		self.execute(which.rollback())?;
		self.execute(which.release())
	}

	/// Runs a statement that begins or ends a transaction or a savepoint.
	fn execute(&self, sql: &str) -> Result<(), StoreError> {
		crate::file::run(self.connection()?, sql)
			.map_err(|error| self.ending(database_error(error)))
	}

	/// Ends the transaction, if one has begun, after an error in it, notes damage, and
	/// returns the error.
	fn ending(&self, error: StoreError) -> StoreError {
		// A file that lacks what the log file holds refuses to be read, which is no damage.
		if matches!(error, StoreError::State(_)) && !self.lost.get() {
			self.damaged.set(true);
		}
		if self.in_transaction()
			&& let Ok(connection) = self.connection()
		{
			// The error that ended the transaction is the one to report; rolling back fails
			// only if SQLite has already ended it.
			let _ = connection.execute_batch("ROLLBACK");
		}
		// Before the file may be noted as lacking what it took in, which keeps it from being
		// used.
		self.cache(CACHE_KIB);
		self.forget_numbers();
		// Whether the transaction ended here or SQLite ended it.
		self.note_ended();
		error
	}

	/// Checks that a write is in a transaction.
	fn writing(&self) -> Result<(), StoreError> {
		if self.in_transaction() {
			Ok(())
		} else {
			Err(StoreError::Transaction)
		}
	}

	/// Whether a query with `parameters` finds a row.
	fn exists(&self, sql: &str, parameters: impl rusqlite::Params) -> Result<bool, StoreError> {
		self.connection()?
			.prepare_cached(sql)
			.and_then(|mut statement| {
				let exists = statement.exists(parameters);
				self.count_steps(&statement);
				exists
			})
			.map_err(|error| self.ending(database_error(error)))
	}

	/// Runs a query with `parameters`, and collects what `read` makes of each row.
	fn query<T>(
		&self,
		sql: &str,
		parameters: impl rusqlite::Params,
		read: impl Fn(&Row<'_>) -> Result<T, StoreError>,
	) -> Result<Vec<T>, StoreError> {
		let rows = || {
			let mut statement = self
				.connection()?
				.prepare_cached(sql)
				.map_err(database_error)?;
			let mut rows = statement.query(parameters).map_err(database_error)?;
			let mut found = Vec::new();
			while let Some(row) = rows.next().map_err(database_error)? {
				found.push(read(row)?);
			}
			drop(rows);
			self.count_steps(&statement);
			Ok(found)
		};
		rows().map_err(|error| self.ending(error))
	}

	/// Runs a statement that writes, with `parameters`, and tells how many rows it changed.
	fn write_counting(
		&self,
		sql: &str,
		parameters: impl rusqlite::Params,
	) -> Result<usize, StoreError> {
		self.writing()?;
		self.wrote.set(true);
		self.connection()?
			.prepare_cached(sql)
			.and_then(|mut statement| {
				let changed = statement.execute(parameters);
				self.count_steps(&statement);
				changed
			})
			.map_err(|error| self.ending(database_error(error)))
	}

	/// Runs a statement that writes, with `parameters`.
	fn write(&self, sql: &str, parameters: impl rusqlite::Params) -> Result<(), StoreError> {
		self.write_counting(sql, parameters).map(|_| ())
	}

	/// Counts the rows of a query with `parameters`.
	fn count(&self, sql: &str, parameters: impl rusqlite::Params) -> Result<usize, StoreError> {
		let counts = self.query(sql, parameters, |row| {
			let count: i64 = row.get(0).map_err(database_error)?;
			usize::try_from(count).map_err(|_| damaged("a count is out of range"))
		})?;
		Ok(counts.into_iter().next().unwrap_or(0))
	}

	/// The number of the entity with this ID, which it gets when the file first holds
	/// anything of it, in a transaction that writes.
	fn entity_number(&self, entity: EntityId) -> Result<i64, StoreError> {
		if let Some(number) = self.held_number(entity)? {
			return Ok(number);
		}
		self.write("INSERT INTO entities (id) VALUES (?1)", [entity.as_bytes()])?;
		let number = self.connection()?.last_insert_rowid();
		self.keep_number(entity, number);
		Ok(number)
	}

	/// The number of the entity with this ID, if the file holds anything of it: as a
	/// parameter, `None` is null, which a query finds nothing equal to.
	fn held_number(&self, entity: EntityId) -> Result<Option<i64>, StoreError> {
		if let Some(&number) = self.numbers.borrow().get(&entity) {
			return Ok(Some(number));
		}
		let held = self
			.query(
				"SELECT n FROM entities WHERE id = ?1",
				[entity.as_bytes()],
				|row| row.get(0).map_err(database_error),
			)?
			.pop();
		if let Some(number) = held {
			self.keep_number(entity, number);
		}
		Ok(held)
	}

	fn keep_number(&self, entity: EntityId, number: i64) {
		let mut numbers = self.numbers.borrow_mut();
		if numbers.len() >= NUMBERS_KEPT {
			numbers.clear();
		}
		numbers.insert(entity, number);
	}

	/// Forgets the numbers of entities and fields looked up, as the transaction that may have
	/// given them, or a part of it, is left out.
	fn forget_numbers(&self) {
		self.numbers.borrow_mut().clear();
		self.fields.borrow_mut().clear();
	}

	/// The number of a field, which it gets when the file first holds anything of it, in a
	/// transaction that writes.
	fn field_number(&self, field: &FieldName) -> Result<i64, StoreError> {
		if let Some(number) = self.held_field(field)? {
			return Ok(number);
		}
		self.write("INSERT INTO fields (name) VALUES (?1)", [field.as_str()])?;
		let number = self.connection()?.last_insert_rowid();
		self.fields.borrow_mut().keep(field, number);
		Ok(number)
	}

	/// The statements of an entity's field, current or replaced, ordered by ID, each with
	/// whether it is current: with one query, and a look at the change that made each.
	pub(crate) fn all_of_field(
		&self,
		entity: EntityId,
		field: &FieldName,
	) -> Result<Vec<(Recorded<'static>, bool)>, StoreError> {
		let Some(held) = self.held_both(entity, field)? else {
			return Ok(Vec::new());
		};
		let mut kept = self.query(
			&format!("SELECT {KEPT} {FROM_KEPT} WHERE s.entity = ?1 AND s.field = ?2"),
			held,
			|row| Kept::of(entity, row),
		)?;
		kept.sort_unstable_by_key(|kept| kept.id);
		let mut all = Vec::with_capacity(kept.len());
		for kept in kept {
			let is_current = kept.superseded.is_none();
			all.extend(self.recorded(&kept)?.map(|recorded| (recorded, is_current)));
		}
		Ok(all)
	}

	/// How many statements the file holds of an entity's field, current or replaced.
	pub(crate) fn count_held(
		&self,
		entity: EntityId,
		field: &FieldName,
	) -> Result<usize, StoreError> {
		self.count(
			"SELECT count(*) FROM statements WHERE entity = ?1 AND field = ?2",
			params![self.held_number(entity)?, self.held_field(field)?],
		)
	}

	/// The entities with more than `least` statements of a field, current or replaced, with how
	/// many each has: by going through the index of that field alone.
	pub(crate) fn with_more_than(
		&self,
		least: usize,
		field: Listed,
	) -> Result<Vec<(EntityId, usize)>, StoreError> {
		// The number stands in the query itself, as SQLite takes such an index for no other.
		let field = field as i64;
		self.query(
			&format!(
				"SELECT id, statements FROM
					(SELECT entity, count(*) AS statements FROM statements WHERE field = {field}
						GROUP BY entity HAVING statements > ?1)
					JOIN entities ON n = entity ORDER BY id"
			),
			[i64::try_from(least).unwrap_or(i64::MAX)],
			|row| {
				let count: i64 = row.get(1).map_err(database_error)?;
				Ok((entity_id(row, 0)?, usize::try_from(count).unwrap_or(0)))
			},
		)
	}

	/// The number of a field, if the file holds anything of it; `None` as a parameter finds
	/// nothing, as [`StateFile::held_number`] says.
	fn held_field(&self, field: &FieldName) -> Result<Option<i64>, StoreError> {
		let reads_one_state = self.in_transaction();
		{
			let known = self.fields.borrow();
			if let Some(&number) = known.numbers.get(field) {
				return Ok(Some(number));
			}
			if reads_one_state && known.missing.contains(field) {
				return Ok(None);
			}
		}
		let held = self
			.query(
				"SELECT n FROM fields WHERE name = ?1",
				[field.as_str()],
				|row| row.get(0).map_err(database_error),
			)?
			.pop();
		match held {
			Some(number) => self.fields.borrow_mut().keep(field, number),
			None if reads_one_state => {
				self.fields.borrow_mut().missing.insert(field.clone());
			}
			None => {}
		}
		Ok(held)
	}

	/// The numbers of an entity and of a field, if the file holds anything of both: if not, it
	/// holds nothing of that entity's field, nor of what refers to the entity through it.
	fn held_both(
		&self,
		entity: EntityId,
		field: &FieldName,
	) -> Result<Option<[i64; 2]>, StoreError> {
		let Some(field) = self.held_field(field)? else {
			return Ok(None);
		};
		Ok(self.held_number(entity)?.map(|entity| [entity, field]))
	}

	/// The name of the field with this number.
	fn field_name(&self, number: i64) -> Result<FieldName, StoreError> {
		if let Some(name) = self.fields.borrow().names.get(&number) {
			return Ok(name.clone());
		}
		let name = self
			.query("SELECT name FROM fields WHERE n = ?1", [number], |row| {
				field_name(row, 0)
			})?
			.pop()
			.ok_or_else(|| self.ending(damaged("a field has no name")))?;
		self.fields.borrow_mut().keep(&name, number);
		Ok(name)
	}

	/// The names of the fields with these numbers, ordered.
	fn names_of(&self, numbers: Vec<i64>) -> Result<Vec<FieldName>, StoreError> {
		let mut names = numbers
			.into_iter()
			.map(|number| self.field_name(number))
			.collect::<Result<Vec<_>, _>>()?;
		names.sort();
		Ok(names)
	}

	/// The number of a type, which it gets when the file first holds an entity of it, in a
	/// transaction that writes.
	fn type_number(&self, name: &str) -> Result<i64, StoreError> {
		if let Some(number) = self
			.query("SELECT n FROM types WHERE name = ?1", [name], |row| {
				row.get(0).map_err(database_error)
			})?
			.pop()
		{
			return Ok(number);
		}
		self.write("INSERT INTO types (name) VALUES (?1)", [name])?;
		Ok(self.connection()?.last_insert_rowid())
	}

	/// The number of a change in the log file, if that holds it.
	fn number_of_change(&self, change: &Hash) -> Result<Option<i64>, StoreError> {
		(self.changes.number(change)).map_err(|error| self.ending(error))
	}

	/// The hash and the time of the change with this number, which a row names.
	fn change(&self, number: i64) -> Result<(Hash, Timestamp), StoreError> {
		let found = self.changes.change(number);
		found
			.and_then(|found| {
				found.ok_or_else(|| damaged("it names a change that the log file does not hold"))
			})
			.map_err(|error| self.ending(error))
	}

	/// The number of the change that an operation came in, which shows from `shown`, the time
	/// of the change, on.
	fn made_in(&self, change: Option<Hash>, shown: Timestamp) -> Result<i64, StoreError> {
		let number = match change {
			Some(change) => self.number_of_change(&change)?,
			None => None,
		};
		match number {
			Some(number) if self.change(number)?.1 == shown => Ok(number),
			_ => Err(self.ending(StoreError::NoChange)),
		}
	}

	/// The change made first of these, by their numbers, with its time.
	fn first_of(
		&self,
		changes: impl IntoIterator<Item = i64>,
	) -> Result<Option<(Timestamp, i64)>, StoreError> {
		let mut first = None;
		for number in changes {
			let made = (self.change(number)?.1, number);
			if first.is_none_or(|first| made < first) {
				first = Some(made);
			}
		}
		Ok(first)
	}

	/// What the rows of a statement hold, but for its content, if the file holds it.
	fn held(&self, id: StatementId) -> Result<Option<HeldRow>, StoreError> {
		Ok(self
			.query(
				"SELECT n, entity, superseded, reference IS NOT NULL OR type IS NOT NULL
					FROM statements WHERE id = ?1",
				[id.as_bytes()],
				|row| {
					Ok(HeldRow {
						number: row.get(0).map_err(database_error)?,
						entity: row.get(1).map_err(database_error)?,
						superseded: row.get(2).map_err(database_error)?,
						told: row.get(3).map_err(database_error)?,
					})
				},
			)?
			.pop())
	}

	/// The statements that `found`, which follows the tables of [`FROM_KEPT`] and
	/// [`OF_ENTITY`], finds with `parameters`, ordered by ID.
	fn recorded_in(
		&self,
		found: &str,
		parameters: impl rusqlite::Params,
	) -> Result<Vec<Recorded<'static>>, StoreError> {
		let sql = format!("SELECT {KEPT}, e.id {FROM_KEPT} {OF_ENTITY} {found}");
		let kept = self.query(&sql, parameters, Kept::from_row)?;
		self.recorded_of(kept)
	}

	/// The statements of an entity that `found`, which follows the tables of [`FROM_KEPT`],
	/// finds with `parameters`, ordered by ID.
	fn recorded_for(
		&self,
		entity: EntityId,
		found: &str,
		parameters: impl rusqlite::Params,
	) -> Result<Vec<Recorded<'static>>, StoreError> {
		let sql = format!("SELECT {KEPT} {FROM_KEPT} {found}");
		let kept = self.query(&sql, parameters, |row| Kept::of(entity, row))?;
		self.recorded_of(kept)
	}

	/// The number that `blobs` finds a content by, which nobody without the key foretells: so
	/// nobody can state many contents that share one.
	fn number_of_content(&self, content: &Hash) -> i64 {
		let mut first = [0; 8];
		first.copy_from_slice(&self.contents_key.tag(content.digest())[..8]);
		i64::from_be_bytes(first)
	}

	/// Those of `contents` that an entity of this type holds, or held, in a field, deleted or
	/// not: told without reading what the statements say, however many versions there are.
	pub(crate) fn held_in(
		&self,
		contents: BTreeSet<Hash>,
		(of_type, field): (&TypeName, &FieldName),
	) -> Result<BTreeSet<Hash>, StoreError> {
		let held: HashSet<i64> = self
			.query(
				"SELECT b.hash FROM blobs b JOIN statements s ON s.n = b.n
					WHERE s.field = ?1 AND s.entity IN (SELECT entity FROM statements
						WHERE type = (SELECT n FROM types WHERE name = ?2)
							AND superseded IS NULL)",
				params![self.held_field(field)?, of_type.as_str()],
				|row| row.get(0).map_err(database_error),
			)?
			.into_iter()
			.collect();
		let mut contents = contents;
		contents.retain(|content| held.contains(&self.number_of_content(content)));
		Ok(contents)
	}

	/// Every entity that the indexes mark as gone: deleted, itself or with a folder it is in.
	pub(crate) fn gone(&self) -> Result<BTreeSet<EntityId>, StoreError> {
		let gone = self.query(
			"SELECT id FROM entities WHERE n IN (SELECT shown FROM indexed WHERE deleted = 1)",
			[],
			|row| entity_id(row, 0),
		)?;
		Ok(gone.into_iter().collect())
	}

	/// Whether a deletion takes a folder, or a deletion of a folder what is in it, and then
	/// whether it is there all the same, as a folder is while something in it stays.
	pub(crate) fn under_deletion(&self, entity: EntityId) -> Result<Option<bool>, StoreError> {
		let there = self.query(
			"SELECT there FROM under_deletions WHERE entity = ?1",
			[self.held_number(entity)?],
			|row| row.get(0).map_err(database_error),
		)?;
		Ok(there.first().copied())
	}

	/// Whether [`StateFile::under_deletions`] lists anything.
	pub(crate) fn has_under_deletions(&self) -> Result<bool, StoreError> {
		let any = self.count(
			"SELECT count(*) FROM (SELECT 1 FROM under_deletions LIMIT 1)",
			[],
		)?;
		Ok(any > 0)
	}

	/// Everything that [`StateFile::under_deletion`] tells something of.
	pub(crate) fn under_deletions(&self) -> Result<Vec<EntityId>, StoreError> {
		self.query(
			"SELECT e.id FROM under_deletions u LEFT JOIN entities e ON e.n = u.entity",
			[],
			|row| entity_id(row, 0),
		)
	}

	/// Notes what [`StateFile::under_deletion`] tells of an entity.
	pub(crate) fn note_under_deletion(
		&self,
		entity: EntityId,
		there: Option<bool>,
	) -> Result<(), StoreError> {
		if self.under_deletion(entity)? == there {
			return Ok(());
		}
		let entity = self.entity_number(entity)?;
		match there {
			Some(there) => self.write(
				"INSERT OR REPLACE INTO under_deletions (entity, there) VALUES (?1, ?2)",
				params![entity, there],
			),
			None => self.write("DELETE FROM under_deletions WHERE entity = ?1", [entity]),
		}
	}

	/// Gives `see` the number of the change that made each value of an entity's field, the
	/// current ones first, and then the others, the one replaced last before those replaced
	/// earlier, until it returns `false`: however many values there are, no more is read.
	pub(crate) fn changes_back(
		&self,
		(entity, field): (EntityId, &FieldName),
		see: &mut dyn FnMut(i64) -> Result<bool, StoreError>,
	) -> Result<(), StoreError> {
		let Some(entity) = self.held_number(entity)? else {
			return Ok(());
		};
		let field = self.held_field(field)?;
		for sql in [
			"SELECT change FROM statements
				WHERE entity = ?1 AND field = ?2 AND superseded IS NULL",
			"SELECT change FROM statements
				WHERE entity = ?1 AND field = ?2 AND superseded IS NOT NULL
				ORDER BY superseded DESC",
		] {
			let mut statement = (self.connection()?.prepare_cached(sql))
				.map_err(|error| self.ending(database_error(error)))?;
			let mut rows = statement
				.query(params![entity, field])
				.map_err(|error| self.ending(database_error(error)))?;
			while let Some(row) = rows
				.next()
				.map_err(|error| self.ending(database_error(error)))?
			{
				let change = row
					.get(0)
					.map_err(|error| self.ending(database_error(error)))?;
				if !see(change)? {
					return Ok(());
				}
			}
		}
		Ok(())
	}

	/// The statements that rows keep, ordered by ID.
	fn recorded_of(&self, mut kept: Vec<Kept>) -> Result<Vec<Recorded<'static>>, StoreError> {
		kept.sort_unstable_by_key(|kept| kept.id);
		let mut all = Vec::with_capacity(kept.len());
		for kept in kept {
			all.extend(self.recorded(&kept)?);
		}
		Ok(all)
	}

	/// The statement that its rows keep, with its content from the change that made it if
	/// another statement replaced it; `None` if a purge took that from the log file, for which
	/// the state file is about to be made anew.
	fn recorded(&self, kept: &Kept) -> Result<Option<Recorded<'static>>, StoreError> {
		let field = self.field_name(kept.field)?;
		let origin = self.origin(kept.change, kept.at)?;
		let statement = if let Some(statement) = self.told_by(kept, &field)? {
			statement
		} else if kept.superseded.is_some() {
			let of = Of {
				id: self.named_by(kept.id)?,
				entity: kept.entity,
				field: &field,
				from: kept.at,
			};
			let made = self.changes.statement(kept.change, of);
			let Some(mut made) = made.map_err(|error| self.ending(error))? else {
				return Ok(None);
			};
			made.id = kept.id;
			made
		} else {
			return Err(self.ending(damaged("a statement has no content")));
		};
		Ok(Some(Recorded {
			statement: Cow::Owned(statement),
			at: origin.at,
			restated: origin.restated,
			change: origin.change,
		}))
	}

	/// The statement as the file itself tells it, if it holds what the statement says.
	fn told_by(&self, kept: &Kept, field: &FieldName) -> Result<Option<Statement>, StoreError> {
		let statement = |value| Statement::new(kept.id, kept.entity, field.clone(), value);
		let Some(content) = &kept.content else {
			return Ok(kept.told.clone().map(statement));
		};
		let (value, qualifiers) = read_content(content).map_err(|error| self.ending(error))?;
		Ok(Some(statement(value).with_qualifiers(qualifiers)))
	}

	/// When and by which change a statement was recorded, by what its row keeps: the number of
	/// the change, and the time of the change it came from, if that one is a purge that stated
	/// it again.
	fn origin(&self, change: i64, from: Option<Timestamp>) -> Result<Origin, StoreError> {
		let (change, made) = self.change(change)?;
		Ok(match from {
			Some(at) => Origin::restated(at, made, Some(change)),
			None => Origin::new(made, Some(change)),
		})
	}

	/// Has the statement of `entity` with the ID `id` go by one of its own, whether it is held
	/// or to come. What replaced it is noted by the ID that operations name.
	fn go_apart(&self, id: StatementId, entity: EntityId) -> Result<StatementId, StoreError> {
		let own = told_apart(id, entity);
		self.write(
			"INSERT OR IGNORE INTO apart (goes_by, id) VALUES (?1, ?2)",
			params![own.as_bytes(), id.as_bytes()],
		)?;
		let number = self.held_number(entity)?;
		if let Some(held) = self.held(id)?
			&& Some(held.entity) == number
			&& !is_told_apart(id)
		{
			self.write(
				"INSERT OR IGNORE INTO replaced (statement, replaced)
					SELECT replaced_by, ?2 FROM statements WHERE n = ?1 AND replaced_by IS NOT NULL",
				params![held.number, id.as_bytes()],
			)?;
			self.write(
				"UPDATE statements SET id = ?2, replaced_by = NULL WHERE n = ?1",
				params![held.number, own.as_bytes()],
			)?;
			self.write(
				"UPDATE asserted_again SET id = ?2 WHERE id = ?1",
				params![id.as_bytes(), own.as_bytes()],
			)?;
		}
		Ok(own)
	}

	/// What the rows hold of the statements that operations name by `id`: of one, but where
	/// statements of several entities have it.
	fn held_named(&self, id: StatementId) -> Result<Vec<HeldRow>, StoreError> {
		if !is_told_apart(id)
			&& let Some(held) = self.held(id)?
		{
			return Ok(vec![held]);
		}
		let mut all = Vec::new();
		for own in self.apart_of(id)? {
			all.extend(self.held(own)?);
		}
		Ok(all)
	}

	/// The IDs that statements go by which have the ID `id`, where several entities' do.
	fn apart_of(&self, id: StatementId) -> Result<Vec<StatementId>, StoreError> {
		self.query(
			"SELECT goes_by FROM apart WHERE id = ?1 ORDER BY goes_by",
			[id.as_bytes()],
			|row| statement_id(row, 0),
		)
	}

	/// Notes that the change with the number `by`, made at `at`, superseded a statement that
	/// the file holds, unless one made earlier did. Its content is then read from its change.
	fn supersede_held(&self, held: &HeldRow, (at, by): (Timestamp, i64)) -> Result<(), StoreError> {
		if let Some(earlier) = held.superseded
			&& self.change(earlier)?.1 <= at
		{
			return Ok(());
		}
		self.write(
			"UPDATE statements SET superseded = ?2 WHERE n = ?1",
			[held.number, by],
		)?;
		if held.superseded.is_none() && !held.told {
			self.write("DELETE FROM contents WHERE n = ?1", [held.number])?;
		}
		Ok(())
	}

	/// Keeps apart that the change with the number `by`, made at `at`, superseded the
	/// statement with this ID, if it is of the entity `named`, unless one made earlier did.
	fn supersede_apart(
		&self,
		id: StatementId,
		named: &[u8],
		(at, by): (Timestamp, i64),
	) -> Result<(), StoreError> {
		let earlier = self
			.query(
				"SELECT change FROM supersessions WHERE id = ?1 AND entity = ?2",
				params![id.as_bytes(), named],
				|row| row.get(0).map_err(database_error),
			)?
			.pop();
		if let Some(earlier) = earlier
			&& self.change(earlier)?.1 <= at
		{
			return Ok(());
		}
		self.write(
			"INSERT OR REPLACE INTO supersessions (id, entity, change) VALUES (?1, ?2, ?3)",
			params![id.as_bytes(), named, by],
		)
	}

	/// The number of the statement with this ID, if the state file holds one.
	pub(crate) fn statement_number(&self, id: StatementId) -> Result<Option<i64>, StoreError> {
		Ok(self
			.query(
				"SELECT n FROM statements WHERE id = ?1",
				[id.as_bytes()],
				|row| row.get(0).map_err(database_error),
			)?
			.pop())
	}
}

/// The savepoints of a transaction of the state file: the change being made, in a batch or
/// in a burst of changes, and the indexes built again, which nests in it.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Savepoint {
	Change,
	Indexes,
}

impl Savepoint {
	const fn begin(self) -> &'static str {
		match self {
			Self::Change => "SAVEPOINT change",
			Self::Indexes => "SAVEPOINT indexes",
		}
	}

	const fn release(self) -> &'static str {
		match self {
			Self::Change => "RELEASE change",
			Self::Indexes => "RELEASE indexes",
		}
	}

	const fn rollback(self) -> &'static str {
		match self {
			Self::Change => "ROLLBACK TO change",
			Self::Indexes => "ROLLBACK TO indexes",
		}
	}
}

/// SQLite's extended code for a read that found the data damaged, which the VFS gives when
/// a page does not authenticate.
const IOERR_DATA: i32 = rusqlite::ffi::SQLITE_IOERR_DATA;

/// What a failure of the database means for the state file: that it is damaged or not
/// one that its key opens, which building it again answers, or that the database failed.
fn database_error(error: rusqlite::Error) -> StoreError {
	match &error {
		rusqlite::Error::SqliteFailure(failure, _)
			if matches!(
				failure.code,
				rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase
			) || failure.extended_code == IOERR_DATA =>
		{
			damaged("SQLite found it damaged, or its key does not open it")
		}
		rusqlite::Error::InvalidColumnType(..)
		| rusqlite::Error::FromSqlConversionFailure(..)
		| rusqlite::Error::IntegralValueOutOfRange(..) => {
			damaged("a column holds a value of another type")
		}
		_ => StoreError::Database(error),
	}
}

/// Opens the encrypted database of a state file, making its tables if it is new.
fn open_database(
	path: &Path,
	key: &Key,
	rng: impl CryptoRng + Send + 'static,
) -> Result<EncryptedDatabase, StoreError> {
	// A file cut short within its first page reads as empty, and SQLite cannot make it again
	// over what is left: it is damaged. But SQLite says the same of a file that the system
	// does not open, as when the process has no more files to open, or may not write it:
	// an error of the system, which is no damage.
	let torn = |error: rusqlite::Error| {
		if error.sqlite_error_code() != Some(rusqlite::ErrorCode::CannotOpen)
			|| !std::fs::metadata(path).is_ok_and(|metadata| metadata.len() > 0)
		{
			return database_error(error);
		}
		match std::fs::OpenOptions::new()
			.read(true)
			.write(true)
			.open(path)
		{
			Ok(_) => damaged("SQLite cannot open what is left of it"),
			Err(error) => StoreError::Io(error),
		}
	};
	let mut database = EncryptedDatabase::open(path, key, rng).map_err(|error| match error {
		StoreError::Database(error) => torn(error),
		// Pages of another size, for example.
		StoreError::Damaged(_) => damaged("its pages are not as the VFS stores them"),
		error => error,
	})?;
	let transaction = database
		.connection_mut()
		.transaction()
		.map_err(database_error)?;
	let version: i64 = transaction
		.pragma_query_value(None, "user_version", |row| row.get(0))
		.map_err(database_error)?;
	let mut made = true;
	match version {
		// The file answers without them too, only slower: where they cannot be made now, as on
		// a full disk, the next opening tries again.
		FORMAT => match transaction.execute_batch(INDEXES).map_err(database_error) {
			Err(StoreError::Database(_)) => made = false,
			result => result?,
		},
		0 => {
			let tables: i64 = transaction
				.query_row("SELECT count(*) FROM sqlite_schema", [], |row| row.get(0))
				.map_err(database_error)?;
			if tables > 0 {
				return Err(damaged("it has tables but no format version"));
			}
			transaction.execute_batch(TABLES).map_err(database_error)?;
			for (listed, field) in Listed::ALL {
				transaction
					.execute(
						"INSERT INTO fields (n, name) VALUES (?1, ?2)",
						params![listed as i64, field.as_str()],
					)
					.map_err(database_error)?;
			}
			transaction.execute_batch(INDEXES).map_err(database_error)?;
			transaction
				.pragma_update(None, "user_version", FORMAT)
				.map_err(database_error)?;
		}
		// Only a newer program reads it, which may share the replica: it is never made anew.
		version if version > FORMAT => return Err(StoreError::Newer),
		_ => {
			return Err(StoreError::State(format!(
				"it has format version {version}, not {FORMAT}"
			)));
		}
	}
	if made {
		transaction.commit().map_err(database_error)?;
	} else {
		// It rolls back, if the error did not already.
		drop(transaction);
	}
	// A commit that a power cut loses is taken in again from the log file, so the state
	// file need not wait for the disk at every commit: the write-ahead log keeps it
	// consistent, possibly behind.
	database
		.connection()
		.pragma_update(None, "synchronous", "NORMAL")
		.map_err(database_error)?;
	database
		.connection()
		.pragma_update(None, "cache_size", -CACHE_KIB)
		.map_err(database_error)?;
	database
		.connection()
		.pragma_update(None, "wal_autocheckpoint", CHECKPOINT_PAGES)
		.map_err(database_error)?;
	Ok(database)
}

/// Deletes a state file and its write-ahead log and shared memory, if they are there.
pub(crate) fn remove_files(path: &Path) -> Result<(), StoreError> {
	for suffix in ["", "-wal", "-shm"] {
		let mut name = path.as_os_str().to_owned();
		name.push(suffix);
		match std::fs::remove_file(PathBuf::from(name)) {
			Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error.into()),
			_ => {}
		}
	}
	Ok(())
}

/// A statement ID from a column.
fn statement_id(row: &Row<'_>, column: usize) -> Result<StatementId, StoreError> {
	Ok(StatementId::from_bytes(sixteen(row, column)?))
}

/// An entity ID from a column.
fn entity_id(row: &Row<'_>, column: usize) -> Result<EntityId, StoreError> {
	Ok(EntityId::from_bytes(sixteen(row, column)?))
}

fn sixteen(row: &Row<'_>, column: usize) -> Result<[u8; 16], StoreError> {
	id_from(row.get(column).map_err(database_error)?)
}

fn id_from(bytes: Vec<u8>) -> Result<[u8; 16], StoreError> {
	bytes
		.try_into()
		.map_err(|_| damaged("an ID is not 16 bytes"))
}

/// The time in a column, whose milliseconds are kept as the bits of a signed number, which
/// `SQLite`'s integers are, and the next, its counter; `None` if both are null.
fn time_from(row: &Row<'_>, column: usize) -> Result<Option<Timestamp>, StoreError> {
	let millis: Option<i64> = row.get(column).map_err(database_error)?;
	let counter: Option<u32> = row.get(column + 1).map_err(database_error)?;
	match (millis, counter) {
		(Some(millis), Some(counter)) => Ok(Some(Timestamp::new(millis.cast_unsigned(), counter))),
		(None, None) => Ok(None),
		_ => Err(damaged("a statement is recorded at half a time")),
	}
}

/// A field name from a column.
fn field_name(row: &Row<'_>, column: usize) -> Result<FieldName, StoreError> {
	let name: String = row.get(column).map_err(database_error)?;
	name.parse()
		.map_err(|_| damaged("a field name is not valid"))
}

/// A statement's value and qualifiers as stored: the CBOR array `[value, qualifiers]`.
fn content(statement: &Statement) -> Vec<u8> {
	cbor::to_vec(&Cbor::Array(vec![
		statement.value.to_cbor(),
		statement.qualifiers.to_cbor(),
	]))
}

/// The value and the qualifiers that [`content`] stored.
fn read_content(bytes: &[u8]) -> Result<(Value, Qualifiers), StoreError> {
	let unreadable = || damaged("a statement cannot be read");
	let Cbor::Array(items) = cbor::from_slice::<Cbor>(bytes).map_err(|_| unreadable())? else {
		return Err(unreadable());
	};
	let [value, qualifiers] = items.as_slice() else {
		return Err(unreadable());
	};
	Ok((
		Value::from_cbor(value).map_err(|_| unreadable())?,
		Qualifiers::from_cbor(qualifiers).map_err(|_| unreadable())?,
	))
}

/// The name of the type that a statement gives its entity, if it gives one.
fn type_in(statement: &Statement) -> Option<&str> {
	if statement.field == fields::TYPE {
		statement.value.as_text()
	} else {
		None
	}
}

/// A statement as its rows keep it.
struct Kept {
	id: StatementId,
	entity: EntityId,
	/// The number of its field.
	field: i64,
	/// The reference or the type that its row tells, which is its whole content if `content` is
	/// not there.
	told: Option<Value>,
	/// The number of the change that it is recorded by.
	change: i64,
	/// The time of the change it came from, if that change is a purge that stated it again.
	at: Option<Timestamp>,
	/// The number of the change that superseded it first, if one did.
	superseded: Option<i64>,
	/// Its value and qualifiers, if the file keeps them.
	content: Option<Vec<u8>>,
}

impl Kept {
	/// From the columns [`KEPT`], and the ID of its entity after them.
	fn from_row(row: &Row<'_>) -> Result<Self, StoreError> {
		Self::of(entity_id(row, 9)?, row)
	}

	/// The statement of an entity, from the columns [`KEPT`].
	fn of(entity: EntityId, row: &Row<'_>) -> Result<Self, StoreError> {
		let reference: Option<Vec<u8>> = row.get(2).map_err(database_error)?;
		let of_type: Option<String> = row.get(3).map_err(database_error)?;
		let told = match (reference, of_type) {
			(Some(bytes), _) => Some(Value::Reference(EntityId::from_bytes(id_from(bytes)?))),
			(None, Some(name)) => Some(Value::Text(name)),
			(None, None) => None,
		};
		Ok(Self {
			id: statement_id(row, 0)?,
			entity,
			field: row.get(1).map_err(database_error)?,
			told,
			change: row.get(4).map_err(database_error)?,
			at: time_from(row, 5)?,
			superseded: row.get(7).map_err(database_error)?,
			content: row.get(8).map_err(database_error)?,
		})
	}
}

/// What the row of a statement tells that a write needs.
struct HeldRow {
	/// The statement's number.
	number: i64,
	/// The number of its entity.
	entity: i64,
	/// The number of the change that superseded it first, if one did.
	superseded: Option<i64>,
	/// Whether the row tells its value: a reference, or a type.
	told: bool,
}

/// The bytes that stand for what an operation names, in `supersessions` and `removed`: an
/// entity's, none for one of the earlier form, which names no entity, and one byte for a
/// retraction of secret statements.
fn named(scope: &Scope) -> &[u8] {
	match scope {
		Scope::Entity(entity) => entity.as_bytes(),
		Scope::Any => &[],
		Scope::Secret => SECRET_SCOPE,
	}
}

/// What an operation named, from the bytes that [`named`] gave.
fn scope_from(bytes: &[u8]) -> Result<Scope, StoreError> {
	match bytes {
		[] => Ok(Scope::Any),
		SECRET_SCOPE => Ok(Scope::Secret),
		bytes => {
			let bytes = bytes
				.try_into()
				.map_err(|_| damaged("a removal names no entity"))?;
			Ok(Scope::Entity(EntityId::from_bytes(bytes)))
		}
	}
}

fn damaged(what: &str) -> StoreError {
	StoreError::State(format!("it is damaged: {what}"))
}

impl Statements for StateFile {
	type Error = StoreError;

	fn get(&self, id: StatementId) -> Result<Option<Recorded<'_>>, StoreError> {
		Ok(self.recorded_in("WHERE s.id = ?1", [id.as_bytes()])?.pop())
	}

	/// From its row, which tells it without its content.
	fn about(&self, id: StatementId) -> Result<Option<About>, StoreError> {
		let row = self
			.query(
				"SELECT e.id, s.field, r.id, s.change, s.millis, s.counter FROM statements s
					LEFT JOIN entities e ON e.n = s.entity
					LEFT JOIN entities r ON r.n = s.reference
					WHERE s.id = ?1",
				[id.as_bytes()],
				|row| {
					let reference: Option<Vec<u8>> = row.get(2).map_err(database_error)?;
					Ok((
						entity_id(row, 0)?,
						row.get(1).map_err(database_error)?,
						reference
							.map(|bytes| id_from(bytes).map(EntityId::from_bytes))
							.transpose()?,
						row.get(3).map_err(database_error)?,
						time_from(row, 4)?,
					))
				},
			)?
			.pop();
		row.map(|(entity, field, reference, change, from)| {
			Ok(About {
				entity,
				field: self.field_name(field)?,
				reference,
				origin: self.origin(change, from)?,
			})
		})
		.transpose()
	}

	/// In one query, which tells of nearly every statement that no other has its ID.
	fn tell_apart(&mut self, id: StatementId, entity: EntityId) -> Result<StatementId, StoreError> {
		let (other, shared) = self
			.query(
				"SELECT (SELECT e.id FROM statements s JOIN entities e ON e.n = s.entity
						WHERE s.id = ?1),
					EXISTS (SELECT 1 FROM apart WHERE id = ?1)",
				[id.as_bytes()],
				|row| {
					let held: Option<Vec<u8>> = row.get(0).map_err(database_error)?;
					let held = held.map(|bytes| id_from(bytes).map(EntityId::from_bytes));
					let shared: bool = row.get(1).map_err(database_error)?;
					Ok((held.transpose()?, shared))
				},
			)?
			.pop()
			.unwrap_or_default();
		let other = other.filter(|held| *held != entity && !is_told_apart(id));
		if other.is_none() && !shared && !is_told_apart(id) {
			return Ok(id);
		}
		self.writing()?;
		if let Some(other) = other {
			self.go_apart(id, other)?;
		}
		self.go_apart(id, entity)
	}

	fn going_by(&self, id: StatementId) -> Result<Vec<StatementId>, StoreError> {
		let apart = self.apart_of(id)?;
		Ok(if apart.is_empty() { vec![id] } else { apart })
	}

	fn named_by(&self, id: StatementId) -> Result<StatementId, StoreError> {
		if !is_told_apart(id) {
			return Ok(id);
		}
		let named = self.query(
			"SELECT id FROM apart WHERE goes_by = ?1",
			[id.as_bytes()],
			|row| statement_id(row, 0),
		)?;
		Ok(named.into_iter().next().unwrap_or(id))
	}

	fn contains(&self, id: StatementId) -> Result<bool, StoreError> {
		self.exists("SELECT 1 FROM statements WHERE id = ?1", [id.as_bytes()])
	}

	fn asserted_again(&self, id: StatementId) -> Result<Vec<Hash>, StoreError> {
		let numbers: Vec<i64> = self.query(
			"SELECT change FROM asserted_again WHERE id = ?1",
			[id.as_bytes()],
			|row| row.get(0).map_err(database_error),
		)?;
		let mut changes = numbers
			.into_iter()
			.map(|number| Ok(self.change(number)?.0))
			.collect::<Result<Vec<_>, StoreError>>()?;
		changes.sort();
		Ok(changes)
	}

	fn all(&self) -> Result<Vec<Recorded<'_>>, StoreError> {
		self.recorded_in("", [])
	}

	fn is_superseded(&self, id: StatementId) -> Result<bool, StoreError> {
		// One query, for a statement held or one superseded before it arrived.
		self.exists(
			"SELECT 1 FROM statements WHERE id = ?1 AND superseded IS NOT NULL
				UNION ALL
				SELECT 1 FROM supersessions WHERE id = ?1
					AND NOT EXISTS (SELECT 1 FROM statements WHERE id = ?1)
					AND NOT EXISTS (SELECT 1 FROM apart WHERE id = ?1)",
			[id.as_bytes()],
		)
	}

	fn superseded_at(&self, id: StatementId) -> Result<Option<Timestamp>, StoreError> {
		let held = self
			.query(
				"SELECT superseded FROM statements WHERE id = ?1",
				[id.as_bytes()],
				|row| row.get(0).map_err(database_error),
			)?
			.pop();
		let by: Vec<i64> = match held {
			Some(superseded) => Option::into_iter(superseded).collect(),
			// Not arrived yet: superseded by any operation, if at all. No statement goes by an ID
			// that several have.
			None => self.query(
				"SELECT change FROM supersessions WHERE id = ?1
					AND NOT EXISTS (SELECT 1 FROM apart WHERE id = ?1)",
				[id.as_bytes()],
				|row| row.get(0).map_err(database_error),
			)?,
		};
		Ok(self.first_of(by)?.map(|(at, _)| at))
	}

	fn superseded_at_of(
		&self,
		id: StatementId,
		entity: EntityId,
		secret: bool,
	) -> Result<Option<Timestamp>, StoreError> {
		let by: Vec<i64> = self.query(
			&format!(
				"SELECT change FROM supersessions WHERE id = {NAMED}
					AND (entity = X'' OR entity = ?2 OR (?3 AND entity = ?4))"
			),
			params![id.as_bytes(), entity.as_bytes(), secret, SECRET_SCOPE],
			|row| row.get(0).map_err(database_error),
		)?;
		Ok(self.first_of(by)?.map(|(at, _)| at))
	}

	fn of_field(
		&self,
		entity: EntityId,
		field: &FieldName,
	) -> Result<Vec<StatementId>, StoreError> {
		let Some(held) = self.held_both(entity, field)? else {
			return Ok(Vec::new());
		};
		self.query(
			"SELECT id FROM statements WHERE entity = ?1 AND field = ?2 ORDER BY id",
			held,
			|row| statement_id(row, 0),
		)
	}

	/// In one query: a statement held is current while its row names no change that superseded
	/// it.
	fn count_current(&self, entity: EntityId, field: &FieldName) -> Result<usize, StoreError> {
		self.count(
			"SELECT count(*) FROM statements
				WHERE entity = ?1 AND field = ?2 AND superseded IS NULL",
			params![self.held_number(entity)?, self.held_field(field)?],
		)
	}

	/// In one query, which goes through the current statements of the field in the index of
	/// fields, without reading their rows, which are all over the file: a field with hundreds
	/// of values, such as the cast of a film, is looked at each time one is added.
	fn has_history(&self, entity: EntityId, field: &FieldName) -> Result<bool, StoreError> {
		self.exists(
			"SELECT 1 FROM statements s
				WHERE entity = ?1 AND field = ?2 AND superseded IS NULL
					AND (EXISTS (SELECT 1 FROM statements WHERE replaced_by = s.n)
						OR EXISTS (SELECT 1 FROM replaced WHERE statement = s.n))",
			params![self.held_number(entity)?, self.held_field(field)?],
		)
	}

	fn of_entity(
		&self,
		entity: EntityId,
	) -> Result<Vec<(FieldName, Vec<StatementId>)>, StoreError> {
		let rows: Vec<(i64, StatementId)> = self.query(
			"SELECT field, id FROM statements WHERE entity = ?1 ORDER BY field, id",
			[self.held_number(entity)?],
			|row| Ok((row.get(0).map_err(database_error)?, statement_id(row, 1)?)),
		)?;
		let mut fields: Vec<(FieldName, Vec<StatementId>)> = Vec::new();
		let mut last = None;
		for (field, id) in rows {
			match fields.last_mut() {
				Some((_, ids)) if last == Some(field) => ids.push(id),
				_ => fields.push((self.field_name(field)?, vec![id])),
			}
			last = Some(field);
		}
		fields.sort_by(|(one, _), (other, _)| one.cmp(other));
		Ok(fields)
	}

	/// In one query, and one more for each statement asserted again, which few are.
	fn whole(&self, entity: EntityId) -> Result<Vec<Held<'_>>, StoreError> {
		let rows = self.query(
			&format!(
				"SELECT {KEPT}, EXISTS (SELECT 1 FROM asserted_again a WHERE a.id = s.id)
					{FROM_KEPT} WHERE s.entity = ?1 ORDER BY s.id"
			),
			[self.held_number(entity)?],
			|row| {
				let again: bool = row.get(9).map_err(database_error)?;
				Ok((Kept::of(entity, row)?, again))
			},
		)?;
		let mut whole = Vec::with_capacity(rows.len());
		for (kept, again) in rows {
			let id = kept.id;
			let superseded = self.first_of(kept.superseded)?.map(|(at, _)| at);
			let field = self.field_name(kept.field)?;
			let origin = self.origin(kept.change, kept.at)?;
			let statement = self.told_by(&kept, &field)?;
			if statement.is_none() && superseded.is_none() {
				return Err(self.ending(damaged("a statement has no content")));
			}
			whole.push(Held {
				id,
				about: About {
					entity: kept.entity,
					field,
					reference: kept.told.as_ref().and_then(Value::as_reference),
					origin,
				},
				statement: statement.map(Cow::Owned),
				superseded,
				asserted_again: if again {
					self.asserted_again(id)?
				} else {
					Vec::new()
				},
				is_secret: false,
			});
		}
		Ok(whole)
	}

	fn current_fields(&self, entity: EntityId) -> Result<Vec<FieldName>, StoreError> {
		// Whether each has a current statement is told by one look into the index of fields.
		let numbers = self.query(
			&format!(
				"{FIELDS_OF} SELECT field FROM held
					WHERE field IS NOT NULL AND EXISTS (
						SELECT 1 FROM statements s WHERE s.entity = ?1
							AND s.field = held.field AND s.superseded IS NULL
					)"
			),
			[self.held_number(entity)?],
			|row| row.get(0).map_err(database_error),
		)?;
		self.names_of(numbers)
	}

	/// By a look for each field into the index of references, which begins with the field.
	fn referring_to(&self, entity: EntityId) -> Result<Vec<StatementId>, StoreError> {
		self.query(
			"SELECT id FROM statements
				WHERE field IN (SELECT n FROM fields) AND reference = ?1 ORDER BY id",
			[self.held_number(entity)?],
			|row| statement_id(row, 0),
		)
	}

	fn referring_in(
		&self,
		entity: EntityId,
		field: &FieldName,
	) -> Result<Vec<Recorded<'_>>, StoreError> {
		let Some(held) = self.held_both(entity, field)? else {
			return Ok(Vec::new());
		};
		self.recorded_in("WHERE s.field = ?2 AND s.reference = ?1", held)
	}

	fn is_referred_to_in(&self, entity: EntityId, field: &FieldName) -> Result<bool, StoreError> {
		self.exists(
			"SELECT 1 FROM statements WHERE field = ?2 AND reference = ?1",
			params![self.held_number(entity)?, self.held_field(field)?],
		)
	}

	fn current_of_field(
		&self,
		entity: EntityId,
		field: &FieldName,
	) -> Result<Vec<Recorded<'_>>, StoreError> {
		let Some(held) = self.held_both(entity, field)? else {
			return Ok(Vec::new());
		};
		let found = "WHERE s.entity = ?1 AND s.field = ?2 AND s.superseded IS NULL";
		self.recorded_for(entity, found, held)
	}

	fn current_of_entity(&self, entity: EntityId) -> Result<Vec<Recorded<'_>>, StoreError> {
		// Field by field, so that no superseded statement is walked past.
		let found = format!(
			"WHERE s.entity = ?1 AND s.superseded IS NULL
				AND s.field IN ({FIELDS_OF} SELECT field FROM held WHERE field IS NOT NULL)"
		);
		self.recorded_for(entity, &found, [self.held_number(entity)?])
	}

	fn current_referring_to(
		&self,
		entity: EntityId,
		field: &FieldName,
	) -> Result<Vec<Recorded<'_>>, StoreError> {
		let Some(held) = self.held_both(entity, field)? else {
			return Ok(Vec::new());
		};
		let found = "WHERE s.field = ?2 AND s.reference = ?1 AND s.superseded IS NULL";
		self.recorded_in(found, held)
	}

	fn current_in_field(&self, field: &FieldName) -> Result<Vec<Recorded<'_>>, StoreError> {
		self.recorded_in(
			"WHERE s.field = ?1 AND s.superseded IS NULL",
			[self.held_field(field)?],
		)
	}

	/// By looking through every statement: no index holds the replaced ones of a field, as few
	/// readers ask for them all, and each would take its place in it for good.
	fn in_field(&self, field: &FieldName) -> Result<Vec<Recorded<'_>>, StoreError> {
		self.recorded_in("WHERE s.field = ?1", [self.held_field(field)?])
	}

	fn references_in(&self, field: &FieldName) -> Result<Vec<Recorded<'_>>, StoreError> {
		self.recorded_in(
			"WHERE s.field = ?1 AND s.reference IS NOT NULL",
			[self.held_field(field)?],
		)
	}

	fn holding(&self, content: &Hash) -> Result<Vec<Recorded<'_>>, StoreError> {
		let mut holding = self.recorded_in(
			"WHERE s.n IN (SELECT n FROM blobs WHERE hash = ?1)",
			[self.number_of_content(content)],
		)?;
		holding.retain(
			|recorded| matches!(&recorded.statement.value, Value::Blob { hash, .. } if hash == content),
		);
		Ok(holding)
	}

	fn typed(&self, name: &TypeName) -> Result<Vec<Recorded<'_>>, StoreError> {
		self.recorded_in(
			"WHERE s.type = (SELECT n FROM types WHERE name = ?1)",
			[name.as_str()],
		)
	}

	fn said_of_typed(
		&self,
		name: &TypeName,
		field: &FieldName,
	) -> Result<Vec<Recorded<'_>>, StoreError> {
		self.recorded_in(
			"WHERE s.field = ?1 AND s.entity IN (SELECT entity FROM statements
				WHERE type = (SELECT n FROM types WHERE name = ?2))",
			params![self.held_field(field)?, name.as_str()],
		)
	}

	fn current_in_range(
		&self,
		first: EntityId,
		last: EntityId,
		fields: &[FieldName],
	) -> Result<Vec<Recorded<'_>>, StoreError> {
		let mut numbers = Vec::with_capacity(fields.len());
		for field in fields {
			numbers.extend(self.held_field(field)?);
		}
		if numbers.is_empty() {
			return Ok(Vec::new());
		}
		// The entities, found by the index of their IDs, then their rows, found by the index
		// of entities and fields, and of them those of the fields asked for.
		let asked: Vec<String> = (3..numbers.len() + 3).map(|n| format!("?{n}")).collect();
		let mut parameters: Vec<rusqlite::types::Value> = vec![
			first.as_bytes().to_vec().into(),
			last.as_bytes().to_vec().into(),
		];
		parameters.extend(numbers.into_iter().map(rusqlite::types::Value::from));
		let kept = self.query(
			&format!(
				"SELECT {KEPT}, e.id FROM entities e CROSS JOIN statements s ON s.entity = e.n
					LEFT JOIN entities r ON r.n = s.reference
					LEFT JOIN types t ON t.n = s.type
					LEFT JOIN contents c ON c.n = s.n
					WHERE e.id BETWEEN ?1 AND ?2 AND s.field IN ({})
						AND s.superseded IS NULL",
				asked.join(", ")
			),
			rusqlite::params_from_iter(parameters),
			Kept::from_row,
		)?;
		self.recorded_of(kept)
	}

	fn current_statements(&self) -> Result<Vec<Recorded<'_>>, StoreError> {
		self.recorded_in("WHERE s.superseded IS NULL", [])
	}

	fn entities(&self) -> Result<Vec<EntityId>, StoreError> {
		self.query(
			"SELECT id FROM entities e
				WHERE EXISTS (
					SELECT 1 FROM statements WHERE entity = e.n AND superseded IS NULL
				)
				ORDER BY id",
			[],
			|row| entity_id(row, 0),
		)
	}

	/// Every field that the file numbered. That is more than its statements have where it lacks
	/// one of those numbered beforehand, or a faulty replica gave the ID of a statement to one
	/// of another field.
	fn field_names(&self) -> Result<Vec<FieldName>, StoreError> {
		self.query("SELECT name FROM fields ORDER BY name", [], |row| {
			field_name(row, 0)
		})
	}

	fn described(&self) -> Result<Vec<EntityId>, StoreError> {
		self.query(
			"SELECT id FROM entities e
				WHERE EXISTS (SELECT 1 FROM statements WHERE entity = e.n)
				ORDER BY id",
			[],
			|row| entity_id(row, 0),
		)
	}

	fn put(&mut self, statement: &Statement, origin: Origin) -> Result<(), StoreError> {
		self.writing()?;
		let change = self.made_in(origin.change, origin.shown())?;
		let entity = self.entity_number(statement.entity)?;
		let field = self.field_number(&statement.field)?;
		let reference = match statement.value.as_reference() {
			Some(reference) => Some(self.entity_number(reference)?),
			None => None,
		};
		let of_type = match type_in(statement) {
			Some(name) => Some(self.type_number(name)?),
			None => None,
		};
		// Its change tells when it was recorded, unless that is a purge that stated it again.
		let at = origin.restated.map(|_| origin.at);
		let (millis, counter) = (
			at.map(|at| at.millis().cast_signed()),
			at.map(Timestamp::counter),
		);
		// A statement is superseded from the earliest operation about its entity, or of the
		// earlier form, that superseded it, before or after it arrived; one asserted anew
		// keeps the time it has.
		let held = self.held(statement.id)?;
		let superseded = match &held {
			Some(held) => held.superseded,
			None => {
				let apart: Vec<i64> = self.query(
					&format!(
						"SELECT change FROM supersessions
							WHERE id = {NAMED} AND entity IN (X'', ?2)"
					),
					params![statement.id.as_bytes(), statement.entity.as_bytes()],
					|row| row.get(0).map_err(database_error),
				)?;
				self.first_of(apart)?.map(|(_, by)| by)
			}
		};
		let number = if let Some(held) = held {
			self.write(
				"UPDATE statements SET entity = ?2, field = ?3, reference = ?4, type = ?5,
						change = ?6, millis = ?7, counter = ?8, superseded = ?9
					WHERE n = ?1",
				params![
					held.number,
					entity,
					field,
					reference,
					of_type,
					change,
					millis,
					counter,
					superseded
				],
			)?;
			self.write("DELETE FROM contents WHERE n = ?1", [held.number])?;
			held.number
		} else {
			self.write(
				"INSERT INTO statements
					(id, entity, field, reference, type, change, millis, counter, superseded)
					VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
				params![
					statement.id.as_bytes(),
					entity,
					field,
					reference,
					of_type,
					change,
					millis,
					counter,
					superseded
				],
			)?;
			self.connection()?.last_insert_rowid()
		};
		let kept = if reference.is_some() || of_type.is_some() {
			!statement.qualifiers.is_empty()
		} else {
			superseded.is_none()
		};
		if kept {
			self.write(
				"INSERT INTO contents (n, content) VALUES (?1, ?2)",
				params![number, content(statement)],
			)?;
		}
		// One that the statement had before another with its ID took its place, as only a faulty
		// replica makes, stays: what it finds is compared.
		if let Value::Blob { hash, .. } = &statement.value {
			self.write(
				"INSERT OR IGNORE INTO blobs (hash, n) VALUES (?1, ?2)",
				[self.number_of_content(hash), number],
			)?;
		}
		if statement.field == COMMIT_OF {
			self.unsettle(statement.id)?;
		}
		Ok(())
	}

	fn assert_again(&mut self, id: StatementId, change: Hash) -> Result<(), StoreError> {
		let Some(number) = self.number_of_change(&change)? else {
			return Err(self.ending(StoreError::NoChange));
		};
		self.write(
			"INSERT OR IGNORE INTO asserted_again (id, change) VALUES (?1, ?2)",
			params![id.as_bytes(), number],
		)?;
		// Another change may have made a commit of the same statements, or, on a faulty
		// replica, have stated under the ID of one of a commit's that it has more parts.
		self.unsettle(id)
	}

	fn supersede(
		&mut self,
		scope: Scope,
		ids: impl IntoIterator<Item = StatementId>,
		by: Origin,
	) -> Result<(), StoreError> {
		self.writing()?;
		let at = by.shown();
		let by = (at, self.made_in(by.change, at)?);
		let entity = match &scope {
			Scope::Entity(entity) => self.held_number(*entity)?,
			Scope::Any | Scope::Secret => None,
		};
		for id in ids {
			let mut held = self.held_named(id)?;
			held.retain(|held| match &scope {
				Scope::Entity(_) => Some(held.entity) == entity,
				Scope::Any => true,
				Scope::Secret => false,
			});
			for held in &held {
				self.supersede_held(held, by)?;
			}
			// Kept apart, with the earliest time of each scope, unless it holds for a
			// statement held of that entity alone: one that has not arrived, and one held of
			// another entity, beside which a statement of this one with its ID may arrive; and,
			// whatever the file holds, one of the earlier form, which holds for any statement,
			// and a retraction of secret statements, which holds for none it holds.
			if held.is_empty() || !matches!(scope, Scope::Entity(_)) {
				self.supersede_apart(id, named(&scope), by)?;
			}
		}
		Ok(())
	}

	fn replaced(&self, id: StatementId) -> Result<Vec<StatementId>, StoreError> {
		let rows = self.query(
			"SELECT before.id, 0, NULL FROM statements s JOIN statements before
					ON before.replaced_by = s.n
					WHERE s.id = ?1
				UNION SELECT r.replaced, EXISTS (SELECT 1 FROM apart WHERE id = r.replaced), e.id
					FROM statements s JOIN replaced r ON r.statement = s.n
					LEFT JOIN entities e ON e.n = s.entity
					WHERE s.id = ?1
				ORDER BY 1",
			[id.as_bytes()],
			|row| {
				let before = statement_id(row, 0)?;
				let shared: bool = row.get(1).map_err(database_error)?;
				Ok((
					before,
					if shared {
						Some(entity_id(row, 2)?)
					} else {
						None
					},
				))
			},
		)?;
		let mut replaced = Vec::with_capacity(rows.len());
		let mut shared = false;
		for (before, entity) in rows {
			shared |= entity.is_some();
			replaced.push(match entity {
				Some(entity) => self.goes_by(before, entity)?,
				None => before,
			});
		}
		if shared {
			replaced.sort_unstable();
			replaced.dedup();
		}
		Ok(replaced)
	}

	/// Of a statement that shares its ID, those of its own entity.
	fn replaced_by(&self, id: StatementId) -> Result<Vec<StatementId>, StoreError> {
		self.query(
			&format!(
				"SELECT later.id FROM statements s JOIN statements later ON later.n = s.replaced_by
						WHERE s.id = ?1
					UNION SELECT later.id FROM replaced r JOIN statements later
						ON later.n = r.statement
						WHERE r.replaced = {NAMED} AND ({NAMED} = ?1
							OR later.entity = (SELECT entity FROM statements WHERE id = ?1))
					ORDER BY 1"
			),
			[id.as_bytes()],
			|row| statement_id(row, 0),
		)
	}

	/// Of a statement that the file holds, as it is noted once the statement is recorded.
	fn note_replaced(
		&mut self,
		id: StatementId,
		replaced: impl IntoIterator<Item = StatementId>,
	) -> Result<(), StoreError> {
		let mut number = None;
		for before in replaced {
			let number = match number {
				Some(number) => number,
				None => *number.insert(
					self.statement_number(id)?
						.ok_or_else(|| self.ending(StoreError::NoChange))?,
				),
			};
			// None goes by an ID of this form that an operation names.
			let is_apart = is_told_apart(before);
			let noted = !is_apart
				&& self.write_counting(
					"UPDATE statements SET replaced_by = ?2 WHERE id = ?1 AND replaced_by IS NULL",
					params![before.as_bytes(), number],
				)? > 0;
			// Replaced by another too, or not arrived, or one of several that share an ID.
			if !noted
				&& (is_apart
					|| !self.exists(
						"SELECT 1 FROM statements WHERE id = ?1 AND replaced_by = ?2",
						params![before.as_bytes(), number],
					)?) {
				self.write(
					"INSERT OR IGNORE INTO replaced (statement, replaced) VALUES (?1, ?2)",
					params![number, before.as_bytes()],
				)?;
			}
		}
		Ok(())
	}

	fn removals(&self, id: StatementId) -> Result<Vec<Removal>, StoreError> {
		let rows: Vec<(Scope, i64)> = self.query(
			&format!("SELECT entity, change FROM removed WHERE id = {NAMED}"),
			[id.as_bytes()],
			|row| {
				let named: Vec<u8> = row.get(0).map_err(database_error)?;
				Ok((scope_from(&named)?, row.get(1).map_err(database_error)?))
			},
		)?;
		let mut removals = Vec::with_capacity(rows.len());
		for (scope, number) in rows {
			let (change, at) = self.change(number)?;
			removals.push(Removal {
				at,
				scope,
				change: Some(change),
			});
		}
		removals.sort();
		Ok(removals)
	}

	fn note_removed(
		&mut self,
		ids: impl IntoIterator<Item = StatementId>,
		removal: Removal,
	) -> Result<(), StoreError> {
		self.writing()?;
		let change = self.made_in(removal.change, removal.at)?;
		for id in ids {
			self.write(
				"INSERT OR IGNORE INTO removed (id, entity, change) VALUES (?1, ?2, ?3)",
				params![id.as_bytes(), named(&removal.scope), change],
			)?;
		}
		Ok(())
	}

	/// In one query, which looks at the retractions that named the entity, and at those of the
	/// earlier form, and then at what they name of the statements that share an ID. One of
	/// secret statements takes away none that the file holds.
	fn removed_of_field(
		&self,
		entity: EntityId,
		field: &FieldName,
	) -> Result<Vec<StatementId>, StoreError> {
		self.query(
			"SELECT s.id FROM removed r CROSS JOIN statements s ON s.id = r.id
					WHERE r.entity IN (?1, X'') AND s.entity = ?2 AND s.field = ?3
				UNION SELECT s.id FROM apart a CROSS JOIN removed r ON r.id = a.id
					CROSS JOIN statements s ON s.id = a.goes_by
					WHERE r.entity IN (?1, X'') AND s.entity = ?2 AND s.field = ?3
				ORDER BY 1",
			params![
				entity.as_bytes(),
				self.held_number(entity)?,
				self.held_field(field)?
			],
			|row| statement_id(row, 0),
		)
	}

	/// In one query, which looks at the retractions that named the entity, and at those of the
	/// earlier form, which programs no longer write. One of secret statements takes away none
	/// that the file holds.
	fn may_have_removed_edited(
		&self,
		entity: EntityId,
		field: &FieldName,
	) -> Result<bool, StoreError> {
		self.exists(
			"SELECT 1 FROM removed r CROSS JOIN statements s ON s.id = r.id
				WHERE r.entity IN (?1, X'')
					AND (s.replaced_by IS NOT NULL
						OR EXISTS (SELECT 1 FROM replaced WHERE replaced.replaced = r.id))
					AND s.entity = ?2 AND s.field = ?3
				UNION ALL SELECT 1 FROM apart a CROSS JOIN removed r ON r.id = a.id
					CROSS JOIN statements s ON s.id = a.goes_by
					WHERE r.entity IN (?1, X'') AND s.entity = ?2 AND s.field = ?3
						AND EXISTS (SELECT 1 FROM replaced p JOIN statements later
							ON later.n = p.statement
							WHERE p.replaced = a.id AND later.entity = s.entity)",
			params![
				entity.as_bytes(),
				self.held_number(entity)?,
				self.held_field(field)?
			],
		)
	}
}

/// What the table `supersessions` holds as the entity of a retraction of secret statements:
/// one byte, which no entity's 16 bytes are, nor the empty blob of the earlier form.
const SECRET_SCOPE: &[u8] = &[1];

/// The fields that a space treats specially, which its indexes are built with: those that
/// are secret on this replica, those whose last writer wins, those that hold codes, which
/// merge whole, and those that take one value.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SpecialFields {
	/// The fields that are secret on this replica.
	pub secret: BTreeSet<FieldName>,
	/// The fields whose last writer wins, which show only the value written last.
	pub last_writer_wins: BTreeSet<FieldName>,
	/// The fields that hold codes, whose edits made apart merge whole.
	pub codes: BTreeSet<FieldName>,
	/// The fields that take one value, whose values made apart compete.
	pub one_value: BTreeSet<FieldName>,
}

impl SpecialFields {
	/// The same, as the indexes take them.
	pub(crate) const fn fields(&self) -> Fields<'_> {
		Fields {
			secret: &self.secret,
			last_writer_wins: &self.last_writer_wins,
			codes: &self.codes,
			one_value: &self.one_value,
		}
	}
}

/// The fields an index was built with, as text: their names, one on each line.
fn field_list(fields: &BTreeSet<FieldName>) -> String {
	fields
		.iter()
		.map(FieldName::as_str)
		.collect::<Vec<_>>()
		.join("\n")
}

/// The fields of a list that [`field_list`] wrote.
fn parse_field_list(list: &str) -> Result<BTreeSet<FieldName>, StoreError> {
	list.lines()
		.map(|name| {
			name.parse()
				.map_err(|_| damaged("a field name is not valid"))
		})
		.collect()
}

/// The words of a statement as stored: separated by spaces, which no word holds.
fn parse_words(words: &str) -> Vec<String> {
	words
		.split(' ')
		.filter(|word| !word.is_empty())
		.map(str::to_owned)
		.collect()
}

/// The first text after every text that starts with `prefix`: the upper end of a range of
/// words that start with it, as SQLite compares text by its bytes. No word holds the
/// character that ends it, which is not one.
fn after_prefix(prefix: &str) -> String {
	format!("{prefix}\u{10FFFF}")
}

/// What is indexed of a statement, as its row keeps it, from the columns [`INDEXED`].
struct IndexedRow {
	entity: EntityId,
	shown: EntityId,
	deleted: bool,
	/// The number of its field.
	field: i64,
	value: ValueKey,
	words: Vec<String>,
	name: Option<String>,
}

impl IndexedRow {
	/// From the columns that start at `column`.
	fn from_row(row: &Row<'_>, column: usize) -> Result<Self, StoreError> {
		let words: String = row.get(column + 5).map_err(database_error)?;
		Ok(Self {
			entity: entity_id(row, column)?,
			shown: entity_id(row, column + 1)?,
			deleted: row.get(column + 2).map_err(database_error)?,
			field: row.get(column + 3).map_err(database_error)?,
			value: ValueKey(sixteen(row, column + 4)?),
			words: parse_words(&words),
			name: row.get(column + 6).map_err(database_error)?,
		})
	}
}

impl StateFile {
	/// What a row says is indexed of a statement.
	fn indexed_in(&self, row: IndexedRow) -> Result<Indexed, StoreError> {
		Ok(Indexed {
			entity: row.entity,
			shown: row.shown,
			deleted: row.deleted,
			words: row.words,
			name: row.name,
			value: (self.field_name(row.field)?, row.value),
		})
	}

	/// The special fields that the indexes were built with, if they were built.
	///
	/// # Errors
	///
	/// Returns an error if the database fails, or is damaged.
	pub(crate) fn indexed_fields(&self) -> Result<Option<SpecialFields>, StoreError> {
		let lists = self.query(
			"SELECT secret, last_writer_wins, codes, one_value FROM indexed_fields",
			[],
			|row| {
				let mut lists: [String; 4] = Default::default();
				for (column, list) in lists.iter_mut().enumerate() {
					*list = row.get(column).map_err(database_error)?;
				}
				Ok(lists)
			},
		)?;
		match lists.into_iter().next() {
			Some([secret, last, codes, one]) => Ok(Some(SpecialFields {
				secret: parse_field_list(&secret)?,
				last_writer_wins: parse_field_list(&last)?,
				codes: parse_field_list(&codes)?,
				one_value: parse_field_list(&one)?,
			})),
			None => Ok(None),
		}
	}

	/// Records the fields the indexes were built with, in the transaction that built them.
	///
	/// # Errors
	///
	/// Returns [`StoreError::Transaction`] outside a transaction, and an error if the
	/// database fails.
	pub(crate) fn set_indexed_fields(&self, special: &SpecialFields) -> Result<(), StoreError> {
		self.write(
			"INSERT OR REPLACE INTO indexed_fields
				(only, secret, last_writer_wins, codes, one_value)
				VALUES (0, ?1, ?2, ?3, ?4)",
			params![
				field_list(&special.secret),
				field_list(&special.last_writer_wins),
				field_list(&special.codes),
				field_list(&special.one_value),
			],
		)
	}

	/// Forgets which fields the indexes were built with, in a transaction that changes the
	/// state without them: they are then built again.
	///
	/// # Errors
	///
	/// Returns [`StoreError::Transaction`] outside a transaction, and an error if the
	/// database fails.
	pub(crate) fn forget_indexed_fields(&self) -> Result<(), StoreError> {
		self.write("DELETE FROM indexed_fields", [])
	}
}

impl Postings for StateFile {
	type Error = StoreError;
	/// A statement's number in the file, so that a search reads only the indexes, never the
	/// rows of the statements, which hold their values.
	type Key = i64;

	fn indexed(&self, id: StatementId) -> Result<Option<Indexed>, StoreError> {
		self.query(
			&format!("SELECT {INDEXED} {FROM_INDEXED} WHERE s.id = ?1"),
			[id.as_bytes()],
			|row| IndexedRow::from_row(row, 0),
		)?
		.pop()
		.map(|row| self.indexed_in(row))
		.transpose()
	}

	fn insert(&self, id: StatementId, indexed: &Indexed) -> Result<(), StoreError> {
		let Some(statement) = self.statement_number(id)? else {
			// A statement the state file does not hold, such as a secret opened in memory, is
			// not indexed: searches find what the file holds.
			return Ok(());
		};
		// A statement indexed already is indexed anew, its old words gone with its old row: a
		// faulty replica may give an ID to another text.
		self.remove_number(statement)?;
		let (entity, shown, field) = (
			self.entity_number(indexed.entity)?,
			self.entity_number(indexed.shown)?,
			self.field_number(&indexed.value.0)?,
		);
		self.write(
			"INSERT INTO indexed
				(statement, entity, shown, deleted, field, value, words, name)
				VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
			params![
				statement,
				entity,
				shown,
				indexed.deleted,
				field,
				indexed.value.1.0,
				indexed.words.join(" "),
				indexed.name,
			],
		)?;
		for word in &indexed.words {
			self.write(
				"INSERT OR IGNORE INTO words (word, statement) VALUES (?1, ?2)",
				params![word, statement],
			)?;
		}
		Ok(())
	}

	fn remove(&self, id: StatementId) -> Result<(), StoreError> {
		match self.statement_number(id)? {
			Some(statement) => self.remove_number(statement),
			None => Ok(()),
		}
	}
	fn clear(&self) -> Result<(), StoreError> {
		self.write("DELETE FROM words", [])?;
		self.write("DELETE FROM noted_values", [])?;
		self.write("DELETE FROM under_deletions", [])?;
		self.write("DELETE FROM indexed", [])
	}
	fn with_word(&self, word: &str) -> Result<Vec<(i64, EntityId)>, StoreError> {
		self.query(
			"SELECT w.statement, shown.id FROM words w
				JOIN indexed i ON i.statement = w.statement
				LEFT JOIN entities shown ON shown.n = i.shown
				WHERE w.word = ?1 AND i.deleted = 0",
			[word],
			|row| Ok((row.get(0).map_err(database_error)?, entity_id(row, 1)?)),
		)
	}

	fn word_count(&self, word: &str) -> Result<usize, StoreError> {
		self.count("SELECT count(*) FROM words WHERE word = ?1", [word])
	}

	fn with_prefix(&self, prefix: &str) -> Result<Vec<(i64, EntityId)>, StoreError> {
		self.query(
			"SELECT DISTINCT w.statement, shown.id FROM words w
				JOIN indexed i ON i.statement = w.statement
				LEFT JOIN entities shown ON shown.n = i.shown
				WHERE w.word >= ?1 AND w.word < ?2 AND i.deleted = 0",
			params![prefix, after_prefix(prefix)],
			|row| Ok((row.get(0).map_err(database_error)?, entity_id(row, 1)?)),
		)
	}

	fn prefix_count(&self, prefix: &str, at_most: usize) -> Result<usize, StoreError> {
		self.count(
			"SELECT count(*) FROM
				(SELECT 1 FROM words WHERE word >= ?1 AND word < ?2 LIMIT ?3)",
			params![
				prefix,
				after_prefix(prefix),
				i64::try_from(at_most).unwrap_or(i64::MAX)
			],
		)
	}

	fn shown_with_prefix(&self, entity: EntityId, prefix: &str) -> Result<Vec<i64>, StoreError> {
		let shown = self.query(
			"SELECT statement, words FROM indexed WHERE shown = ?1",
			[self.held_number(entity)?],
			|row| {
				let words: String = row.get(1).map_err(database_error)?;
				Ok((row.get::<_, i64>(0).map_err(database_error)?, words))
			},
		)?;
		Ok(shown
			.into_iter()
			.filter(|(_, words)| {
				words
					.split(' ')
					.any(|word| !word.is_empty() && word.starts_with(prefix))
			})
			.map(|(statement, _)| statement)
			.collect())
	}

	fn with_value(&self, field: &FieldName, value: &ValueKey) -> Result<Vec<EntityId>, StoreError> {
		self.query(
			"SELECT shown.id FROM indexed i LEFT JOIN entities shown ON shown.n = i.shown
				WHERE i.field = ?1 AND i.value = ?2 AND i.deleted = 0",
			params![self.held_field(field)?, value.0],
			|row| entity_id(row, 0),
		)
	}

	fn with_name(&self, lowered: &str) -> Result<Vec<EntityId>, StoreError> {
		self.query(
			"SELECT DISTINCT shown.id FROM indexed i LEFT JOIN entities shown ON shown.n = i.shown
				WHERE i.name = ?1
				ORDER BY shown.id",
			[lowered],
			|row| entity_id(row, 0),
		)
	}

	fn of_shown(&self, entity: EntityId) -> Result<Vec<(StatementId, Indexed)>, StoreError> {
		self.query(
			&format!("SELECT s.id, {INDEXED} {FROM_INDEXED} WHERE i.shown = ?1"),
			[self.held_number(entity)?],
			|row| Ok((statement_id(row, 0)?, IndexedRow::from_row(row, 1)?)),
		)?
		.into_iter()
		.map(|(id, row)| Ok((id, self.indexed_in(row)?)))
		.collect()
	}

	fn marked(&self, entity: EntityId) -> Result<Option<bool>, StoreError> {
		let number = self.held_number(entity)?;
		let marked = self.query(
			"SELECT deleted FROM indexed WHERE shown = ?1 LIMIT 1",
			[number],
			|row| row.get(0).map_err(database_error),
		)?;
		// Something of which nothing is indexed for now, as its last value was replaced.
		Ok(match marked.first() {
			Some(&marked) => Some(marked),
			None => self.under_deletion(entity)?.map(|there| !there),
		})
	}

	fn set_deleted(&self, entity: EntityId, deleted: bool) -> Result<(), StoreError> {
		self.write(
			"UPDATE indexed SET deleted = ?2 WHERE shown = ?1 AND deleted <> ?2",
			params![self.held_number(entity)?, deleted],
		)
	}

	fn remove_field(&self, field: &FieldName) -> Result<(), StoreError> {
		let field = self.held_field(field)?;
		self.write(
			"DELETE FROM words
				WHERE statement IN (SELECT statement FROM indexed WHERE field = ?1)",
			[field],
		)?;
		self.write("DELETE FROM noted_values WHERE field = ?1", [field])?;
		self.write("DELETE FROM indexed WHERE field = ?1", [field])
	}

	fn noted(&self, entity: EntityId, field: &FieldName) -> Result<Noted, StoreError> {
		let noted = self.query(
			"SELECT merged, conflict FROM noted_values WHERE entity = ?1 AND field = ?2",
			params![self.held_number(entity)?, self.held_field(field)?],
			|row| {
				Ok(Noted {
					merged: row.get(0).map_err(database_error)?,
					conflict: row.get(1).map_err(database_error)?,
				})
			},
		)?;
		Ok(noted.into_iter().next().unwrap_or_default())
	}

	fn note(&self, entity: EntityId, field: &FieldName, noted: Noted) -> Result<(), StoreError> {
		if noted.any() {
			let (entity, field) = (self.entity_number(entity)?, self.field_number(field)?);
			self.write(
				"INSERT OR REPLACE INTO noted_values (entity, field, merged, conflict)
					VALUES (?1, ?2, ?3, ?4)",
				params![entity, field, noted.merged, noted.conflict],
			)
		} else {
			self.write(
				"DELETE FROM noted_values WHERE entity = ?1 AND field = ?2",
				params![self.held_number(entity)?, self.held_field(field)?],
			)
		}
	}

	fn noted_fields(&self, entity: EntityId) -> Result<Vec<FieldName>, StoreError> {
		let numbers = self.query(
			"SELECT field FROM noted_values WHERE entity = ?1",
			[self.held_number(entity)?],
			|row| row.get(0).map_err(database_error),
		)?;
		self.names_of(numbers)
	}

	fn noted_conflicts(&self) -> Result<Vec<(EntityId, FieldName)>, StoreError> {
		let rows: Vec<(EntityId, i64)> = self.query(
			"SELECT e.id, v.field FROM noted_values v LEFT JOIN entities e ON e.n = v.entity
				WHERE v.conflict = 1",
			[],
			|row| Ok((entity_id(row, 0)?, row.get(1).map_err(database_error)?)),
		)?;
		let mut conflicts = rows
			.into_iter()
			.map(|(entity, field)| Ok((entity, self.field_name(field)?)))
			.collect::<Result<Vec<_>, StoreError>>()?;
		conflicts.sort();
		Ok(conflicts)
	}
}

impl StateFile {
	/// Takes the statement with this number out of the indexes, if it is in them.
	fn remove_number(&self, statement: i64) -> Result<(), StoreError> {
		let words = self.query(
			"SELECT words FROM indexed WHERE statement = ?1",
			[statement],
			|row| {
				let words: String = row.get(0).map_err(database_error)?;
				Ok(parse_words(&words))
			},
		)?;
		let Some(words) = words.into_iter().next() else {
			return Ok(());
		};
		for word in words {
			self.write(
				"DELETE FROM words WHERE word = ?1 AND statement = ?2",
				params![word, statement],
			)?;
		}
		self.write("DELETE FROM indexed WHERE statement = ?1", [statement])
	}
}

#[cfg(test)]
mod tests {
	use std::fs;

	use nibkeep_model::Operation;
	use nibkeep_testkit::TestRng;

	use super::*;
	use crate::MemoryChanges;

	/// A state file in a directory of its own, and the directory.
	fn opened(name: &str) -> (PathBuf, StateFile) {
		let directory = nibkeep_testkit::empty_directory(
			std::env::temp_dir(),
			&format!("nibkeep-state-file-{name}-{}", std::process::id()),
		);
		let key = TestRng::new(name).key();
		let state = open(&directory, &key, name);
		(directory, state)
	}

	/// Opens the state file in a directory, of a log whose changes [`made`] tells.
	fn open(directory: &Path, key: &Key, seed: &str) -> StateFile {
		let changes = MemoryChanges::default();
		for millis in 1..4 {
			let origin = made(millis);
			changes.add(origin.change.expect("a change"), origin.at, []);
		}
		let path = directory.join("state.sqlite");
		StateFile::open(&path, key, Arc::new(changes), TestRng::new(seed)).expect("opens")
	}

	/// The origin of what the change made at 1, 2 or 3 asserted.
	fn made(millis: u64) -> Origin {
		let change = Hash::of(&millis.to_be_bytes());
		Origin::new(Timestamp::new(millis, 0), Some(change))
	}

	/// An entity ID that starts with `first`.
	fn entity(first: u8) -> EntityId {
		let mut bytes = [0; 16];
		bytes[0] = first;
		EntityId::from_random_bytes(bytes)
	}

	/// A file that a program without some of the indexes of [`INDEXES`] made, or wrote to since,
	/// gets them when it is opened, keeps its version for that program, and answers as before.
	#[test]
	fn a_file_without_the_later_indexes_gets_them() {
		let (directory, mut state) = opened("later-indexes");
		let indexes = |state: &StateFile| {
			state
				.query(
					"SELECT name, sql FROM sqlite_schema WHERE type = 'index' ORDER BY name",
					[],
					|row| {
						let name: String = row.get(0).map_err(database_error)?;
						let sql: Option<String> = row.get(1).map_err(database_error)?;
						Ok((name, sql))
					},
				)
				.expect("lists")
		};
		let whole = indexes(&state);
		state
			.connection()
			.expect("open")
			.execute_batch(
				"DROP INDEX statements_of_field;
				DROP INDEX replaced_by;
				DROP INDEX statements_of_type;",
			)
			.expect("goes back");
		let before = indexes(&state);
		assert_ne!(before, whole);
		let field: FieldName = "org.example.x".parse().expect("a field name");
		let ids = [1, 2].map(|n| StatementId::from_random_bytes([n; 16]));
		state.begin().expect("begins");
		for id in ids {
			let statement = Statement::new(id, entity(1), field.clone(), Value::Integer(1));
			state.put(&statement, made(1)).expect("puts");
		}
		state
			.supersede(Scope::Entity(entity(1)), [ids[0]], made(2))
			.expect("supersedes");
		state.commit().expect("commits");
		let answers = |state: &StateFile| {
			let current = state.current_of_field(entity(1), &field).expect("reads");
			let current: Vec<StatementId> = current.iter().map(|each| each.statement.id).collect();
			assert_eq!(current, [ids[1]]);
			assert_eq!(state.of_field(entity(1), &field).expect("reads"), ids);
			let fields = state.current_fields(entity(1)).expect("reads");
			assert_eq!(fields, std::slice::from_ref(&field));
		};
		let again = |state: StateFile| {
			drop(state);
			open(&directory, &TestRng::new("later-indexes").key(), "again")
		};
		let run = |state: &StateFile, sql: &str| {
			let connection = state.connection().expect("open");
			connection.execute_batch(sql).expect("runs");
		};
		// Where one cannot be made, here as its name is taken, the file opens as it is.
		run(&state, "CREATE TABLE replaced_by (n INTEGER)");
		let state = again(state);
		assert_eq!(indexes(&state), before);
		answers(&state);
		run(&state, "DROP TABLE replaced_by");
		let state = again(state);
		assert_eq!(indexes(&state), whole);
		answers(&state);
		assert_eq!(
			state.integrity_problems().expect("checks"),
			Vec::<String>::new()
		);
		drop(state);
		let _ = fs::remove_dir_all(directory);
	}

	/// What another statement replaced takes a row of its numbers and no content, which is read
	/// from its change; a reference or a type keeps none at all, as its row tells it, unless it
	/// is qualified.
	#[test]
	fn a_replaced_statement_keeps_its_row_alone() {
		let (directory, state) = opened("replaced");
		drop(state);
		let id = |n: u8| StatementId::from_random_bytes([n; 16]);
		let since: FieldName = "org.example.since".parse().expect("a field name");
		let said = |n, field: FieldName, value| Statement::new(id(n), entity(1), field, value);
		let home: FieldName = "org.example.in".parse().expect("a field name");
		let qualified = said(4, home.clone(), Value::Reference(entity(3)))
			.with_qualifiers(Qualifiers::new().with(since, Value::Integer(7)));
		let first = [
			said(1, fields::NAME, Value::Text("Ada".to_owned())),
			said(
				2,
				fields::TYPE,
				Value::Text("org.example.person".to_owned()),
			),
			said(3, home, Value::Reference(entity(2))),
			qualified,
		];
		let last = said(5, fields::NAME, Value::Text("Ada Lovelace".to_owned()));
		let asserted = first.clone().map(Operation::assert);
		let (one, two) = (made(1), made(2));
		let changes = MemoryChanges::default();
		changes.add(one.change.expect("a change"), one.at, &asserted);
		changes.add(two.change.expect("a change"), two.at, []);
		let path = directory.join("state.sqlite");
		let key = TestRng::new("replaced").key();
		let state = StateFile::open(&path, &key, Arc::new(changes), TestRng::new("again"));
		let mut state = state.expect("opens again");
		let contents = |state: &StateFile| {
			state
				.query("SELECT n FROM contents ORDER BY n", [], |row| {
					row.get::<_, i64>(0).map_err(database_error)
				})
				.expect("lists")
		};
		state.begin().expect("begins");
		for statement in &first {
			state.put(statement, one).expect("puts");
		}
		state.put(&last, two).expect("puts");
		assert_eq!(contents(&state), [1, 4, 5]);
		let ids = first.iter().map(|statement| statement.id);
		state
			.supersede(Scope::Entity(entity(1)), ids, two)
			.expect("supersedes");
		state.commit().expect("commits");
		assert_eq!(contents(&state), [4, 5]);
		for statement in &first {
			let read = state
				.get(statement.id)
				.expect("reads")
				.expect("a statement");
			assert_eq!((read.statement.as_ref(), read.at), (statement, one.at));
			let at = state.superseded_at(statement.id).expect("reads");
			assert_eq!(at, Some(two.at));
		}
		drop(state);
		fs::remove_dir_all(&directory).expect("removes");
	}

	/// Finding what is of a type reads nothing of the rest, and finds a type that is qualified.
	#[test]
	fn what_is_of_a_type_is_found_without_the_rest() {
		let (directory, mut state) = opened("typed");
		let field: FieldName = "org.nibkeep.type".parse().expect("a field name");
		let [folder, other]: [TypeName; 2] =
			["std.folder", "std.revision"].map(|name| name.parse().expect("a type name"));
		let put = |state: &mut StateFile, n: u8, name: &TypeName, qualified: bool| {
			let id = StatementId::from_random_bytes([n; 16]);
			let value = Value::Text(name.as_str().to_owned());
			let mut statement = Statement::new(id, entity(n), field.clone(), value);
			if qualified {
				let note: FieldName = "org.example.note".parse().expect("a field name");
				statement.qualifiers.insert(note, Value::Integer(1));
			}
			state.put(&statement, made(1)).expect("puts");
			id
		};
		state.begin().expect("begins");
		let folders = [
			put(&mut state, 1, &folder, false),
			put(&mut state, 2, &folder, true),
		];
		put(&mut state, 3, &other, false);
		state.commit().expect("commits");
		let read = |state: &StateFile| {
			let before = state.steps();
			let found = state.typed(&folder).expect("reads");
			let found: Vec<StatementId> = found.iter().map(|each| each.statement.id).collect();
			assert_eq!(found, folders);
			state.steps() - before
		};
		let few = read(&state);
		state.begin().expect("begins");
		for n in 4..200 {
			put(&mut state, n, &other, n % 2 == 0);
		}
		state.commit().expect("commits");
		assert_eq!(read(&state), few);
		drop(state);
		let _ = fs::remove_dir_all(directory);
	}

	/// Which contents files hold is told by one look at each content and each file, however
	/// many there are of both, with no word of what each version said.
	#[test]
	fn the_contents_of_files_are_told_at_once() {
		let content = |n: u8, version: u8| Hash::of(&[n, version]);
		let file: TypeName = "std.file".parse().expect("a type name");
		let field = FieldName::from_static("std.content");
		let steps = |name: &str, files: u8| {
			let (_, mut state) = opened(name);
			let mut next = 0_u16;
			let mut put = |state: &mut StateFile, entity, field: &FieldName, value| {
				let mut id = [0; 16];
				id[..2].copy_from_slice(&next.to_be_bytes());
				next += 1;
				let id = StatementId::from_random_bytes(id);
				let statement = Statement::new(id, entity, field.clone(), value);
				state.put(&statement, made(1)).expect("puts");
				id
			};
			state.begin().expect("begins");
			for n in 0..files {
				let of_type = Value::Text(file.to_string());
				put(&mut state, entity(n), &fields::TYPE, of_type);
				let old = put(&mut state, entity(n), &field, Value::content(content(n, 0)));
				put(&mut state, entity(n), &field, Value::content(content(n, 1)));
				let scope = Scope::Entity(entity(n));
				state.supersede(scope, [old], made(2)).expect("supersedes");
			}
			// Something else holds one more, as a thumbnail does.
			put(
				&mut state,
				entity(255),
				&field,
				Value::content(content(255, 0)),
			);
			state.commit().expect("commits");
			let asked: BTreeSet<Hash> =
				[content(0, 0), content(0, 1), content(255, 0), content(9, 9)]
					.into_iter()
					.collect();
			let before = state.steps();
			let held = state.held_in(asked, (&file, &field)).expect("tells");
			assert_eq!(held, BTreeSet::from([content(0, 0), content(0, 1)]));
			state.steps() - before
		};
		let (few, many) = (steps("contents, few", 20), steps("contents, many", 200));
		assert!(many < few * 15, "{few} steps, then {many}");
	}

	#[test]
	fn commits_are_listed_until_they_are_settled() {
		let (directory, mut state) = opened("unsettled");
		let of = COMMIT_OF;
		let other: FieldName = "std.message".parse().expect("a field name");
		let put = |state: &mut StateFile, n: u8, field: &FieldName| {
			let id = StatementId::from_random_bytes([n; 16]);
			let statement = Statement::new(id, entity(n), field.clone(), Value::Integer(1));
			state.put(&statement, made(1)).expect("puts");
			id
		};
		let listed = |state: &StateFile| state.unsettled().expect("reads");
		state.begin().expect("begins");
		put(&mut state, 1, &other);
		let first = put(&mut state, 2, &other);
		let of_second = StatementId::from_random_bytes([22; 16]);
		let statement = Statement::new(of_second, entity(2), of.clone(), Value::Integer(1));
		state.put(&statement, made(1)).expect("puts");
		put(&mut state, 3, &of);
		state.commit().expect("commits");
		assert_eq!(listed(&state), [entity(2), entity(3)]);
		state.begin_derived().expect("begins");
		state.settle(&[entity(2), entity(9)]).expect("settles");
		state.commit().expect("commits");
		assert_eq!(listed(&state), [entity(3)]);
		// Another change that asserts any of a commit's statements again may have made one of
		// its own, or say something else of this one.
		state.begin().expect("begins");
		state
			.assert_again(first, made(3).change.expect("a change"))
			.expect("notes");
		state.commit().expect("commits");
		assert_eq!(listed(&state), [entity(2), entity(3)]);
		// What a transaction left out took off the list, or put on it, is as it was.
		state.begin().expect("begins");
		put(&mut state, 4, &of);
		state.settle(&[entity(3)]).expect("settles");
		state.rollback().expect("rolls back");
		assert_eq!(listed(&state), [entity(2), entity(3)]);
		drop(state);
		let _ = fs::remove_dir_all(directory);
	}

	#[test]
	fn entities_are_numbered_as_they_come_and_listed_by_id() {
		let (directory, mut state) = opened("numbered");
		let name: FieldName = "org.nibkeep.name".parse().expect("a field name");
		state.begin().expect("begins");
		// The IDs come in descending order, so that their numbers go the other way.
		for (n, first) in [0xc0_u8, 0x80, 0x40].into_iter().enumerate() {
			let id = StatementId::from_random_bytes([u8::try_from(n).expect("small"); 16]);
			let statement = Statement::new(id, entity(first), name.clone(), Value::Integer(1));
			state.put(&statement, made(1)).expect("puts");
		}
		// A reference numbers the entity it refers to too.
		let referring = Statement::new(
			StatementId::from_random_bytes([9; 16]),
			entity(0x80),
			"org.example.link".parse().expect("a field name"),
			Value::Reference(entity(0x20)),
		);
		state.put(&referring, made(2)).expect("puts");
		state.commit().expect("commits");
		let numbered = state
			.query("SELECT id FROM entities ORDER BY n", [], |row| {
				entity_id(row, 0)
			})
			.expect("reads");
		assert_eq!(
			numbered,
			[entity(0xc0), entity(0x80), entity(0x40), entity(0x20)]
		);
		assert_eq!(
			state.entities().expect("lists"),
			[entity(0x40), entity(0x80), entity(0xc0)]
		);
		assert_eq!(
			state.referring_to(entity(0x20)).expect("finds"),
			[referring.id]
		);
		let range = state
			.current_in_range(entity(0x40), entity(0x80), &[name])
			.expect("reads a range");
		let in_range: Vec<EntityId> = range
			.iter()
			.map(|recorded| recorded.statement.entity)
			.collect();
		assert_eq!(
			in_range,
			[entity(0x80), entity(0x40)],
			"ordered by statement ID"
		);
		drop(state);
		let _ = fs::remove_dir_all(directory);
	}

	#[test]
	fn a_number_left_out_with_a_change_is_forgotten() {
		let (directory, mut state) = opened("forgotten");
		let name: FieldName = "org.nibkeep.name".parse().expect("a field name");
		let at = made(1);
		state.begin().expect("begins");
		state
			.savepoint(Savepoint::Change)
			.expect("marks the change");
		let left_out = Statement::new(
			StatementId::from_random_bytes([1; 16]),
			entity(0x10),
			name.clone(),
			Value::Integer(1),
		);
		state.put(&left_out, at).expect("puts");
		state
			.rollback_to_savepoint(Savepoint::Change)
			.expect("leaves the change out");
		// The next entity takes the number that the one left out had.
		let kept = Statement::new(
			StatementId::from_random_bytes([2; 16]),
			entity(0x20),
			name.clone(),
			Value::Integer(2),
		);
		state.put(&kept, at).expect("puts");
		state.commit().expect("commits");
		let numbers = state
			.query("SELECT n, id FROM entities", [], |row| {
				let number: i64 = row.get(0).map_err(database_error)?;
				Ok((number, entity_id(row, 1)?))
			})
			.expect("reads");
		assert_eq!(numbers, [(1, entity(0x20))]);
		assert_eq!(state.of_field(entity(0x10), &name).expect("reads"), []);
		assert_eq!(
			state.of_field(entity(0x20), &name).expect("reads"),
			[kept.id]
		);
		drop(state);
		let _ = fs::remove_dir_all(directory);
	}

	/// A field that the file does not know is looked for once in a transaction, however many
	/// entities are asked for it, and again in the next, as another program may add it.
	#[test]
	fn a_missing_field_is_looked_for_once_in_each_transaction() {
		let (directory, mut state) = opened("missing-field");
		let mut other = open(&directory, &TestRng::new("missing-field").key(), "other");
		let [known, missing]: [FieldName; 2] =
			["org.nibkeep.known", "org.nibkeep.missing"].map(|name| name.parse().expect("a name"));
		let put = |state: &mut StateFile, id: u8, of: EntityId, field: &FieldName| {
			let id = StatementId::from_random_bytes([id; 16]);
			let statement = Statement::new(id, of, field.clone(), Value::Integer(1));
			state.begin().expect("begins");
			state.put(&statement, made(1)).expect("puts");
			state.commit().expect("commits");
			id
		};
		for n in 0..9 {
			put(&mut state, n, entity(n), &known);
		}
		let found = |state: &StateFile, of: EntityId| -> Vec<StatementId> {
			let found = state.current_of_field(of, &missing).expect("reads");
			found.iter().map(|each| each.statement.id).collect()
		};
		let read = |entities: u8| {
			let before = state.steps();
			let read: Result<(), StoreError> = state.reading(|| {
				for n in 0..entities {
					assert_eq!(found(&state, entity(n)), []);
					assert_eq!(state.referring_in(entity(n), &missing)?, []);
				}
				Ok(())
			});
			read.expect("reads");
			state.steps() - before
		};
		assert_eq!(read(9), read(1));

		let added = put(&mut other, 10, entity(0), &missing);
		let read: Result<_, StoreError> = state.reading(|| Ok(found(&state, entity(0))));
		assert_eq!(read.expect("reads"), [added]);
		assert_eq!(found(&state, entity(0)), [added]);

		// One that the transaction adds itself is no longer missing in it.
		let own: FieldName = "org.nibkeep.own".parse().expect("a name");
		state.begin().expect("begins");
		let of_own = |state: &StateFile| state.of_field(entity(1), &own).expect("reads");
		assert_eq!(of_own(&state), []);
		let id = StatementId::from_random_bytes([11; 16]);
		let statement = Statement::new(id, entity(1), own.clone(), Value::Integer(1));
		state.put(&statement, made(1)).expect("puts");
		assert_eq!(of_own(&state), [id]);
		state.commit().expect("commits");
		drop((state, other));
		let _ = fs::remove_dir_all(directory);
	}

	#[test]
	fn entities_found_by_name_are_listed_by_id() {
		let (directory, mut state) = opened("names");
		let title: FieldName = "org.nibkeep.title".parse().expect("a field name");
		let value = ValueKey([7; 16]);
		state.begin().expect("begins");
		// They come in descending order, and show under themselves or another.
		for (n, (first, shown)) in [(0xc0_u8, 0xc0_u8), (0x80, 0x10), (0x40, 0x40)]
			.into_iter()
			.enumerate()
		{
			let id = StatementId::from_random_bytes([u8::try_from(n).expect("small"); 16]);
			let statement = Statement::new(
				id,
				entity(first),
				title.clone(),
				Value::Text("Ada".to_owned()),
			);
			state.put(&statement, made(1)).expect("puts");
			let indexed = Indexed {
				entity: entity(first),
				shown: entity(shown),
				deleted: false,
				words: vec!["ada".to_owned()],
				name: Some("ada".to_owned()),
				value: (title.clone(), value),
			};
			state.insert(id, &indexed).expect("indexes");
		}
		state.commit().expect("commits");
		assert_eq!(
			state.with_name("ada").expect("finds"),
			[entity(0x10), entity(0x40), entity(0xc0)]
		);
		let mut by_value = state.with_value(&title, &value).expect("finds");
		by_value.sort();
		assert_eq!(by_value, [entity(0x10), entity(0x40), entity(0xc0)]);
		let shown: Vec<EntityId> = state
			.of_shown(entity(0x10))
			.expect("finds")
			.into_iter()
			.map(|(_, indexed)| indexed.entity)
			.collect();
		assert_eq!(shown, [entity(0x80)]);
		drop(state);
		let _ = fs::remove_dir_all(directory);
	}

	#[test]
	fn a_statement_is_planned_once_whatever_numbers_are_bound_to_it() {
		let (directory, state) = opened("planned once");
		let connection = state.connection().expect("a connection");
		let mut query = connection
			.prepare_cached(
				"SELECT id FROM statements WHERE entity = ?1 AND field = ?2 ORDER BY id",
			)
			.expect("prepares");
		for entity in [1_i64, 5, 0, 7, 1, 2] {
			query
				.query_map(params![entity, 1_i64], |row| row.get::<_, Vec<u8>>(0))
				.expect("reads")
				.for_each(drop);
		}
		assert_eq!(query.get_status(rusqlite::StatementStatus::RePrepare), 0);
		drop(query);
		drop(state);
		let _ = fs::remove_dir_all(directory);
	}

	#[test]
	fn the_cache_grows_while_the_file_is_written_and_shrinks_after() {
		let (directory, mut state) = opened("cache");
		let cache = |state: &StateFile| -> i64 {
			state
				.connection()
				.expect("a connection")
				.query_row("PRAGMA cache_size", [], |row| row.get(0))
				.expect("reads the cache size")
		};
		assert_eq!(cache(&state), -CACHE_KIB);
		state.begin().expect("begins");
		assert_eq!(cache(&state), -WRITING_CACHE_KIB);
		state.commit().expect("commits");
		assert_eq!(cache(&state), -CACHE_KIB);
		state.begin_derived().expect("begins");
		assert_eq!(cache(&state), -WRITING_CACHE_KIB);
		state.rollback().expect("rolls back");
		assert_eq!(cache(&state), -CACHE_KIB);
		state.begin_derived().expect("begins");
		assert!(state.write("INSERT INTO nowhere VALUES (1)", []).is_err());
		assert_eq!(cache(&state), -CACHE_KIB, "after an error too");
		// Reading alone keeps the cache as it is.
		let during = state
			.reading(|| Ok::<_, StoreError>(cache(&state)))
			.expect("reads");
		assert_eq!(during, -CACHE_KIB);
		drop(state);
		let _ = fs::remove_dir_all(directory);
	}

	#[test]
	fn a_failed_transaction_of_what_the_file_derives_leaves_it_readable() {
		let (directory, mut state) = opened("failed derived");
		state.begin_derived().expect("begins");
		assert!(state.write("INSERT INTO nowhere VALUES (1)", []).is_err());
		assert!(!state.in_transaction(), "the error ended the transaction");
		assert_eq!(state.mark().expect("still reads"), None);
		drop(state);
		let _ = fs::remove_dir_all(directory);
	}

	#[test]
	fn a_failed_transaction_that_wrote_refuses_reads_until_the_next() {
		let (directory, mut state) = opened("failed wrote");
		state.begin().expect("begins");
		assert!(state.write("INSERT INTO nowhere VALUES (1)", []).is_err());
		assert!(
			state.mark().is_err(),
			"the file may lack what the log file holds"
		);
		assert!(!state.is_damaged(), "refusing to be read is no damage");
		// Bringing the indexes up to date cannot make up for what the file lacks.
		assert!(state.begin_derived().is_err());
		assert!(state.mark().is_err());
		state.begin().expect("begins anew");
		assert_eq!(state.mark().expect("reads again"), None);
		drop(state);
		let _ = fs::remove_dir_all(directory);
	}

	#[test]
	fn a_transaction_that_sqlite_ended_is_noted_as_lost() {
		let (directory, mut state) = opened("ended by sqlite");
		state.begin().expect("begins");
		let mark = Mark {
			change: 1,
			tag: vec![0; 16],
			later: 0,
		};
		state.set_mark(&mark, []).expect("marks");
		// As SQLite rolls back on its own after some errors, such as a full disk.
		state
			.connection()
			.expect("a connection")
			.execute_batch("ROLLBACK")
			.expect("rolls back");
		// The error that SQLite answered with comes to the file after the transaction ended.
		assert!(state.count("SELECT count(*) FROM nowhere", []).is_err());
		assert!(
			state.mark().is_err(),
			"the file lacks what the transaction took in"
		);
		drop(state);
		let _ = fs::remove_dir_all(directory);
	}
}
