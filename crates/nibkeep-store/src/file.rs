//! The log file of a space: an SQLite database.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use nibkeep_base::cbor::{self, FromCbor, ToCbor, Value as Cbor};
use nibkeep_base::{EntityId, Hash, SpaceId, StatementId};
use nibkeep_crypto::Key;
use nibkeep_files::Start;
use nibkeep_log::{
	Accepted, BlobKeys, Change, ChangeId, ChangeParts, Claim, History, Kept, Kind, Parcel, RULES,
	Says, SealedPayload, SealedRecipe, SpaceKeys, Status, Summary, WrappedBlobKey,
	WrappedChangeKey, WrappedKey,
};
use nibkeep_model::FieldName;
use nibkeep_time::Timestamp;
use parking_lot::ReentrantMutexGuard;
use rusqlite::config::DbConfig;
use rusqlite::{Connection, ErrorCode, OptionalExtension, TransactionBehavior, params};

use crate::blob_keys::{CLAIMS_CONTEXT, OF_BLOB, TABLE};
use crate::changes::LogRows;
use crate::damage::{self, Damage};
use crate::rows::{self, BY_ID, COLUMNS, ChangeRow, JOINED, RowChange};
use crate::{Mark, StoreError, lines};

/// The application ID that marks a log file: `NIBK`.
pub(crate) const APPLICATION_ID: i64 = 0x4E49_424B;

/// The version of the file format.
const VERSION: i64 = 2;

/// The version before it, whose files are written anew ([`crate::version1`]).
pub(crate) const VERSION_1: i64 = 1;

/// The table of the changes that seal each secret statement, by their headers.
const HOLDERS: &str = "
	CREATE TABLE holders (
		statement BLOB NOT NULL,
		n INTEGER NOT NULL,
		PRIMARY KEY (statement, n)
	) WITHOUT ROWID";

/// Notes that a change holds a sealed statement.
const HOLDS: &str = "INSERT INTO holders (statement, n) VALUES (?1, ?2)";

/// The table of the version of the log's rules by which the changes were decided
/// ([`nibkeep_log::RULES`]), which a file made before it was kept gets when it is opened.
const RULES_TABLE: &str = "
	CREATE TABLE IF NOT EXISTS rules (
		only INTEGER PRIMARY KEY CHECK (only = 0),
		version INTEGER NOT NULL
	)";

/// The tables of a log file.
///
/// A row of `changes` is an accepted change, taken apart ([`crate::rows`]), with the tag this
/// replica stored it with, its sealed payload and its key as far as the replica has them, its
/// depth and what became of its payload (`status`: 0 pending, 1 applied, 2 adding nothing, 3 set
/// aside). Its number is never given again, and one whose row changes later gets a row of
/// `later`, so that a state file finds what changed since it last looked.
///
/// The replicas' accounts of what they hold are indexed by the hash of each page, by which a
/// sync asks for it.
///
/// A row of `packs` is what the replica found of a pack ([`PackRow`]). The purges that wait for
/// another source of what they leave are written by nothing yet.
///
/// Beside them is the table of the wrapped keys of sealed blobs ([`crate::blob_keys`]).
const TABLES: &str = "
	CREATE TABLE changes (
		n INTEGER PRIMARY KEY AUTOINCREMENT,
		id BLOB NOT NULL,
		line INTEGER NOT NULL,
		epoch INTEGER NOT NULL,
		parents BLOB,
		millis INTEGER NOT NULL,
		counter INTEGER NOT NULL,
		depth INTEGER NOT NULL,
		status INTEGER NOT NULL,
		kind INTEGER NOT NULL,
		signature BLOB NOT NULL,
		tag BLOB NOT NULL,
		rest BLOB,
		payload_hash BLOB,
		key_hash BLOB NOT NULL,
		recipe_hash BLOB,
		key BLOB,
		payload BLOB
	);
	CREATE INDEX changes_by_id ON changes (substr(id, 1, 8));
	CREATE INDEX changes_by_line ON changes (line);
	CREATE INDEX changes_pending ON changes (n) WHERE status = 0;
	CREATE INDEX changes_purging ON changes (n) WHERE status = 1 AND rest IS NOT NULL;
	CREATE INDEX changes_governing ON changes (n) WHERE kind = 1;
	CREATE INDEX changes_set_aside ON changes (n) WHERE status = 3;
	CREATE TABLE authors (
		a INTEGER PRIMARY KEY,
		id BLOB NOT NULL,
		key BLOB NOT NULL UNIQUE
	);
	CREATE TABLE lines (
		line INTEGER PRIMARY KEY,
		author INTEGER NOT NULL
	);
	CREATE INDEX lines_by_author ON lines (author);
	CREATE TABLE seen (
		line INTEGER NOT NULL,
		other INTEGER NOT NULL,
		n INTEGER NOT NULL,
		up_to INTEGER NOT NULL,
		PRIMARY KEY (line, other, n)
	) WITHOUT ROWID;
	CREATE TABLE epochs (
		e INTEGER PRIMARY KEY,
		epoch BLOB NOT NULL UNIQUE
	);
	CREATE TABLE waiting (
		id BLOB PRIMARY KEY NOT NULL,
		change BLOB NOT NULL,
		tag BLOB NOT NULL,
		payload BLOB,
		recipe BLOB
	) WITHOUT ROWID;
	CREATE TABLE change_keys (
		change BLOB NOT NULL,
		wrapped_key BLOB NOT NULL,
		PRIMARY KEY (change, wrapped_key)
	) WITHOUT ROWID;
	CREATE TABLE recipes (
		n INTEGER PRIMARY KEY,
		sealed BLOB NOT NULL
	);
	CREATE TABLE packs (
		statement BLOB PRIMARY KEY NOT NULL,
		sealed BLOB,
		held INTEGER NOT NULL,
		whole INTEGER NOT NULL,
		settled INTEGER,
		versions BLOB NOT NULL,
		rest BLOB NOT NULL,
		changes BLOB NOT NULL
	) WITHOUT ROWID;
	CREATE TABLE later (
		s INTEGER PRIMARY KEY AUTOINCREMENT,
		n INTEGER NOT NULL
	);
	CREATE TABLE heads (
		n INTEGER PRIMARY KEY
	);
	CREATE TABLE purged (
		kind INTEGER NOT NULL,
		id BLOB NOT NULL,
		PRIMARY KEY (kind, id)
	) WITHOUT ROWID;
	CREATE TABLE wrapped_keys (
		statement BLOB NOT NULL,
		wrapped_key BLOB NOT NULL,
		PRIMARY KEY (statement, wrapped_key)
	) WITHOUT ROWID;
	CREATE TABLE verified_blobs (
		sealed BLOB PRIMARY KEY,
		verified INTEGER NOT NULL
	) WITHOUT ROWID;
	CREATE TABLE accounts (
		author BLOB NOT NULL,
		page INTEGER NOT NULL,
		issued INTEGER NOT NULL,
		id BLOB NOT NULL,
		bytes BLOB NOT NULL,
		PRIMARY KEY (author, page)
	) WITHOUT ROWID;
	CREATE INDEX accounts_by_id ON accounts (id);
	CREATE TABLE backup_accounts (
		author BLOB NOT NULL,
		backup BLOB NOT NULL,
		page INTEGER NOT NULL,
		issued INTEGER NOT NULL,
		id BLOB NOT NULL,
		bytes BLOB NOT NULL,
		PRIMARY KEY (author, backup, page)
	) WITHOUT ROWID;
	CREATE INDEX backup_accounts_by_id ON backup_accounts (id);
	CREATE TABLE damaged_blobs (
		sealed BLOB PRIMARY KEY,
		found INTEGER NOT NULL
	) WITHOUT ROWID;
	CREATE TABLE place_checks (
		path TEXT NOT NULL,
		content BLOB NOT NULL,
		checked INTEGER NOT NULL,
		held INTEGER NOT NULL,
		PRIMARY KEY (path, content)
	) WITHOUT ROWID;
	CREATE TABLE opened (
		file BLOB PRIMARY KEY,
		opened INTEGER NOT NULL
	) WITHOUT ROWID;
	CREATE TABLE kept (
		kind INTEGER NOT NULL,
		id BLOB NOT NULL,
		purge BLOB NOT NULL,
		part BLOB NOT NULL,
		received INTEGER NOT NULL,
		PRIMARY KEY (kind, id)
	) WITHOUT ROWID;
	CREATE INDEX kept_by_purge ON kept (purge);
	CREATE TABLE waits (
		since INTEGER PRIMARY KEY,
		wait INTEGER NOT NULL
	);
";

/// Numbers the rows of `later` from a random number on, below 2^40, so that a state file from
/// before the log file was written anew, as by a repair, is told not to go with it.
const LATER_FROM: &str = "INSERT INTO sqlite_sequence (name, seq)
	VALUES ('later', abs(random() % 1099511627776));";

/// A check of a plain copy on this device, an original kept where it was found or the copy of
/// a checkout, read in full against the content it should hold ([technical design: checking
/// and repair]).
///
/// [technical design: checking and repair]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#97-checking-and-repair
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaceCheck {
	/// The copy's full path.
	pub path: String,
	/// The content it should hold.
	pub content: Hash,
	/// When it was read, in milliseconds since 1970.
	pub checked: u64,
	/// Whether it held the content.
	pub held: bool,
}

/// A page of a replica's account of what it holds in the space, as the log file keeps it:
/// the latest of each page of each replica ([technical design: where the copies are]).
///
/// [technical design: where the copies are]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#96-where-the-copies-are
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredPage {
	/// The key ID of the replica that issued it.
	pub author: [u8; 32],
	/// The backup whose account it is a page of, by its record's ID; `None` for the author's
	/// own account.
	pub backup: Option<[u8; 16]>,
	/// Which page it is, by its number.
	pub page: u16,
	/// When it was issued, in milliseconds since 1970.
	pub issued: u64,
	/// The hash of its encoding.
	pub id: Hash,
	/// Its encoding.
	pub bytes: Vec<u8>,
}

/// A page of a replica's account, as the log file keeps it, without its encoding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredPageId {
	/// The key ID of the replica that issued it.
	pub author: [u8; 32],
	/// The backup whose account it is a page of, by its record's ID; `None` for the author's
	/// own account.
	pub backup: Option<[u8; 16]>,
	/// Which page it is, by its number.
	pub page: u16,
	/// When it was issued, in milliseconds since 1970.
	pub issued: u64,
	/// The hash of its encoding.
	pub id: Hash,
}

impl StoredPageId {
	/// The page, with its encoding.
	#[must_use]
	pub const fn with(self, bytes: Vec<u8>) -> StoredPage {
		StoredPage {
			author: self.author,
			backup: self.backup,
			page: self.page,
			issued: self.issued,
			id: self.id,
			bytes,
		}
	}
}

/// What the table `purged` holds: purged changes, secret statements and sealed blobs.
const PURGED_CHANGE: i64 = 0;
const PURGED_STATEMENT: i64 = 1;
const PURGED_BLOB: i64 = 2;

/// The context of the key that tags stored changes, derived from the replica's storage key.
pub(crate) const TAG_CONTEXT: &str = "nibkeep 2026-10 stored changes";

/// How long to wait for another connection that holds the database.
pub(crate) const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// How many rows the check of a log file reads between two looks at whether to stop.
const CHECK_STEP: usize = 256;

/// The tables of what this device alone knows, which no other replica could give back: a
/// repair takes over what still reads of them, and a file of version 1 written anew all.
pub(crate) const DEVICE_TABLES: [&str; 8] = [
	"verified_blobs",
	"accounts",
	"backup_accounts",
	"damaged_blobs",
	"place_checks",
	"opened",
	"kept",
	"waits",
];

/// What one save writes to the log file, besides what the log writes to it as its history.
#[derive(Default)]
pub(crate) struct Writes {
	/// Changes to add if they wait for their parents, with their sealed payloads and wrapped
	/// keys as far as the log has them: the accepted ones are in the file already.
	pub(crate) changes: Vec<Parcel>,
	/// Waiting changes whose sealed payloads or wrapped keys changed; the log saves what it
	/// has of accepted ones itself.
	pub(crate) completed: Vec<Parcel>,
	/// Changes to remove: waiting changes that were rejected for good.
	pub(crate) rejected: Vec<ChangeId>,
	/// When the replica last checked sealed blobs it holds, in milliseconds since 1970.
	pub(crate) verified: Vec<(Hash, u64)>,
	/// Sealed blobs that the replica no longer holds, whose checks are forgotten.
	pub(crate) unheld: Vec<Hash>,
	/// Sealed blobs that a check found damaged, with when.
	pub(crate) damaged: Vec<(Hash, u64)>,
	/// Checks of plain copies on this device.
	pub(crate) places: Vec<PlaceCheck>,
	/// Files opened on this device, by their IDs, with when, in milliseconds since 1970.
	pub(crate) opened: Vec<(EntityId, u64)>,
	/// What purges destroyed that this replica keeps apart while it waits, by the purge that
	/// destroyed each part, with when it took the purge in.
	pub(crate) kept: Vec<KeptRow>,
	/// Parts kept apart that go: given back, or destroyed as their wait ended.
	pub(crate) unkept: Vec<Kept>,
	/// How long this device waits before purging, from each time on, in milliseconds,
	/// replacing what was stored: kept in the personal space's log file.
	pub(crate) waits: Option<Vec<(u64, u64)>>,
	/// What the replica found of packs, replacing what was stored.
	pub(crate) packs: Vec<PackRow>,
	/// The statements of packs of which it is to know nothing any more.
	pub(crate) unknown_packs: Vec<StatementId>,
	/// The changes whose recipes go, as a pack gives what they give.
	pub(crate) spare_recipes: Vec<ChangeId>,
	/// The changes whose recipes go for good, as they name what a purge takes.
	pub(crate) purged_recipes: Vec<ChangeId>,
	/// The changes whose recipes went for good by a purge that counts no more, so that the
	/// replica takes them again.
	pub(crate) wanted_recipes: Vec<ChangeId>,
	/// The packs of files that the replica looked at, with what it found nothing more of.
	pub(crate) settled_packs: Vec<(StatementId, Settled)>,
}

/// What a replica found nothing more of to do without, when it looked at a file whose old
/// versions it reads from packs. A later version changes nothing about it, as no pack that was
/// there before gives it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Settled {
	/// No recipe of its versions is spare, but sealed blobs are, which go by themselves.
	Recipes,
	/// Nothing is.
	Whole,
}

impl Settled {
	const fn code(self) -> i64 {
		match self {
			Self::Recipes => 1,
			Self::Whole => 2,
		}
	}

	const fn from_code(code: i64) -> Option<Self> {
		match code {
			1 => Some(Self::Recipes),
			2 => Some(Self::Whole),
			_ => None,
		}
	}
}

/// What the replica found of a pack of a file's versions, by the statement that refers to it
/// (`docs/spec/files.md`, section 6).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PackRow {
	/// The statement.
	pub(crate) statement: StatementId,
	/// The sealed copy of the pack that was read back; none for a pack that the replica does
	/// not keep.
	pub(crate) sealed: Option<Hash>,
	/// Whether the replica held the copy when it looked last.
	pub(crate) held: bool,
	/// Whether the replica knew what each change says that the pack names. If not, the pack may
	/// cover more versions by now.
	pub(crate) whole: bool,
	/// What the replica found nothing more of that the file's packs make spare, if it looked
	/// since it read this one back.
	pub(crate) settled: Option<Settled>,
	/// The versions that came back, in ascending order.
	pub(crate) versions: BTreeSet<StatementId>,
	/// The other versions that the pack covers.
	pub(crate) rest: BTreeSet<StatementId>,
	/// The numbers of the changes whose recipes the replica needs no more, as each version that
	/// they state came back, or is in the pack that the replica does not keep.
	pub(crate) changes: BTreeSet<i64>,
}

/// A part of what a purge destroyed, which a replica that waits keeps apart in its log file
/// ([technical design: copies that wait]).
///
/// [technical design: copies that wait]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#911-copies-that-wait
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeptRow {
	/// The purge that destroyed it.
	pub purge: ChangeId,
	/// What it was.
	pub part: Kept,
	/// When the replica took the purge in, in milliseconds since 1970.
	pub received: u64,
}

/// How the `kept` table names a part: its kind, 0 for a change, 1 for a secret statement's
/// record keys, 2 for a sealed blob's keys, and the bytes of what it is of.
fn kept_key(part: &Kept) -> (i64, Vec<u8>) {
	match part {
		Kept::Change(parcel) => (0, parcel.id().hash().to_multihash()),
		Kept::RecordKeys(statement, _) => (1, statement.as_bytes().to_vec()),
		Kept::BlobKeys(sealed, _) => (2, sealed.to_multihash()),
	}
}

/// A kept part in CBOR: a change as `[change, sealed payload or null, wrapped keys, sealed
/// recipe or null]`, and keys as the array of the wrapped keys. No change has a recipe yet.
fn kept_part(part: &Kept) -> Vec<u8> {
	let value = match part {
		Kept::Change(parcel) => Cbor::Array(vec![
			parcel.change.to_cbor(),
			parcel.payload.as_ref().map_or(Cbor::Null, ToCbor::to_cbor),
			Cbor::Array(parcel.keys.iter().map(ToCbor::to_cbor).collect()),
			parcel.recipe.as_ref().map_or(Cbor::Null, ToCbor::to_cbor),
		]),
		Kept::RecordKeys(_, keys) => Cbor::Array(keys.iter().map(ToCbor::to_cbor).collect()),
		Kept::BlobKeys(_, keys) => Cbor::Array(keys.iter().map(ToCbor::to_cbor).collect()),
	};
	cbor::encode(&value)
}

/// Reads a kept part from its row.
fn read_kept(kind: i64, id: &[u8], part: &[u8]) -> Result<Kept, StoreError> {
	let damaged = || StoreError::Damaged("a part kept from a purge does not read".to_owned());
	let value = cbor::decode(part).map_err(|_| damaged())?;
	let read = match kind {
		0 => {
			let Cbor::Array(items) = &value else {
				return Err(damaged());
			};
			let [change, payload, keys, recipe] = items.as_slice() else {
				return Err(damaged());
			};
			let change = Change::from_cbor(change).map_err(|_| damaged())?;
			if *change.id().hash() != hash(id)? {
				return Err(damaged());
			}
			let payload = match payload {
				Cbor::Null => None,
				payload => Some(SealedPayload::from_cbor(payload).map_err(|_| damaged())?),
			};
			let recipe = match recipe {
				Cbor::Null => None,
				recipe => Some(SealedRecipe::from_cbor(recipe).map_err(|_| damaged())?),
			};
			let keys = Vec::<WrappedChangeKey>::from_cbor(keys).map_err(|_| damaged())?;
			Kept::Change(Box::new(Parcel {
				change,
				payload,
				recipe,
				keys,
			}))
		}
		1 => Kept::RecordKeys(
			statement_id(id)?,
			Vec::<WrappedKey>::from_cbor(&value).map_err(|_| damaged())?,
		),
		2 => Kept::BlobKeys(
			hash(id)?,
			Vec::<WrappedBlobKey>::from_cbor(&value).map_err(|_| damaged())?,
		),
		_ => return Err(damaged()),
	};
	Ok(read)
}

impl Writes {
	pub(crate) fn is_empty(&self) -> bool {
		self.changes.is_empty()
			&& self.completed.is_empty()
			&& self.rejected.is_empty()
			&& self.verified.is_empty()
			&& self.unheld.is_empty()
			&& self.damaged.is_empty()
			&& self.places.is_empty()
			&& self.opened.is_empty()
			&& self.kept.is_empty()
			&& self.unkept.is_empty()
			&& self.waits.is_none()
			&& self.packs.is_empty()
			&& self.unknown_packs.is_empty()
			&& self.spare_recipes.is_empty()
			&& self.purged_recipes.is_empty()
			&& self.wanted_recipes.is_empty()
			&& self.settled_packs.is_empty()
	}
}

/// The log file of a space, which holds its history: an SQLite database.
///
/// It is written in transactions, which the stored log begins and commits,
/// so that what one call to the log changes is saved whole. Every change read from it is
/// checked against its stored ID and the tag this replica stored it with.
pub struct LogFile {
	/// Its rows, which the state file beside it reads too.
	rows: Arc<LogRows>,
	/// Whether the transaction that has begun wrote anything.
	wrote: Cell<bool>,
	/// The number of the first change that the transaction that has begun accepted: what
	/// changes of the rows from there on needs no row of `later`, as nobody has seen them.
	first_new: Cell<Option<i64>>,
	/// The key that the numbers are made with by which a blob is found by what its keys say.
	claims: Key,
	/// The wrapped keys of small blobs sealed here that wait to be saved with them.
	gathered: BlobKeys,
	/// Whether the keys that the log gives now wait so.
	gathering: bool,
	/// How many wrapped keys of blobs were read since the file was opened.
	blob_keys_read: Cell<usize>,
	/// What [`LogFile::stated_aside`] gives, until something may have changed of it.
	aside: RefCell<Option<Arc<StatedAside>>>,
}

/// The contents that the changes which are set aside state, each with these changes, the
/// entities that they state it of, and the fields.
pub(crate) type StatedAside = BTreeMap<Hash, Vec<(ChangeId, EntityId, FieldName)>>;

impl std::fmt::Debug for LogFile {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("LogFile").finish_non_exhaustive()
	}
}

impl LogFile {
	/// Opens the log file, creating it if it does not exist, with the replica's storage key.
	/// A file that is not a log file of this version is refused before anything is written
	/// to it.
	pub(crate) fn open(path: &Path, space: SpaceId, storage: &Key) -> Result<Self, StoreError> {
		let mut connection = Connection::open(path).map_err(database)?;
		connection.busy_timeout(BUSY_TIMEOUT).map_err(database)?;
		prepare_once(&connection).map_err(database)?;
		initialize(&mut connection)?;
		let mode: String = connection
			.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))
			.map_err(database)?;
		if !mode.eq_ignore_ascii_case("wal") {
			return Err(StoreError::Unsupported("write-ahead logging"));
		}
		synchronize_fully(&connection).map_err(database)?;
		connection
			.pragma_update(None, "secure_delete", true)
			.map_err(database)?;
		let tags = storage.derive(TAG_CONTEXT);
		Ok(Self {
			rows: Arc::new(LogRows::new(connection, path, space, tags)),
			wrote: Cell::new(false),
			first_new: Cell::new(None),
			claims: storage.derive(CLAIMS_CONTEXT),
			gathered: BlobKeys::default(),
			gathering: false,
			blob_keys_read: Cell::new(0),
			aside: RefCell::new(None),
		})
	}

	/// The key that the numbers are made with by which a blob is found by what its keys say.
	pub(crate) const fn claims(&self) -> &Key {
		&self.claims
	}

	/// The wrapped keys of small blobs that wait in memory to be saved with them.
	pub(crate) const fn gathered(&self) -> &BlobKeys {
		&self.gathered
	}

	/// Has the wrapped keys of blobs that the log gives from now on wait in memory, until
	/// [`LogFile::save_gathered_keys`] writes them; or no longer, if `on` is false.
	pub(crate) const fn gather_keys(&mut self, on: bool) {
		self.gathering = on;
	}

	/// Whether the wrapped keys of this blob wait in memory.
	pub(crate) fn gathers(&self, sealed: &Hash) -> bool {
		self.gathering || !self.gathered.of(sealed).is_empty()
	}

	/// Has these wrapped keys wait in memory.
	pub(crate) fn gather(&mut self, sealed: Hash, keys: &[(WrappedBlobKey, Says)]) {
		self.gathered.set(sealed, keys);
	}

	/// Takes the wrapped keys that wait in memory, which are then nowhere else.
	pub(crate) fn take_gathered(&mut self) -> BlobKeys {
		std::mem::take(&mut self.gathered)
	}

	/// How many wrapped keys of blobs were read since the file was opened: opening a space
	/// reads none but those that it could not open before.
	#[must_use]
	pub const fn blob_keys_read(&self) -> usize {
		self.blob_keys_read.get()
	}

	/// Counts a wrapped key that was read.
	pub(crate) fn count_blob_key(&self) {
		self.blob_keys_read.update(|read| read + 1);
	}

	/// Takes the space keys that a call gave, by which the state file reads the contents of
	/// replaced statements.
	pub(crate) fn learn(&self, keys: &SpaceKeys) {
		if self.rows.learn(keys) {
			self.aside.take();
		}
	}

	/// The keys that [`LogFile::learn`] took, without any key of secrets.
	pub(crate) fn known_keys(&self) -> Option<Arc<SpaceKeys>> {
		self.rows.known_keys()
	}

	/// Forgets what was kept of the changes that were read, which another program may have
	/// purged since.
	pub(crate) fn forget_read(&self) {
		self.rows.forget();
		self.aside.take();
	}

	/// The contents that the changes which are set aside state, if they were gathered
	/// ([`LogFile::keep_stated_aside`]) since a change was last set aside, came to count, or
	/// lost or got its payload.
	pub(crate) fn stated_aside(&self) -> Option<Arc<StatedAside>> {
		self.aside.borrow().clone()
	}

	/// Keeps them in memory.
	pub(crate) fn keep_stated_aside(&self, aside: &Arc<StatedAside>) {
		*self.aside.borrow_mut() = Some(Arc::clone(aside));
	}

	/// Its rows, for the state file beside it.
	pub(crate) fn rows(&self) -> Arc<LogRows> {
		Arc::clone(&self.rows)
	}

	/// The connection to the file.
	pub(crate) fn connection(&self) -> ReentrantMutexGuard<'_, Connection> {
		self.rows.connection()
	}

	/// Where the file is.
	pub(crate) fn path(&self) -> &Path {
		self.rows.path()
	}

	/// The store error for a database error, as [`LogRows::failed`] says.
	pub(crate) fn failed(&self, error: rusqlite::Error) -> StoreError {
		self.rows.failed(error)
	}

	/// The error for damage that a read found, as [`LogRows::damaged`] says.
	pub(crate) fn damaged(&self, what: impl Into<String>) -> StoreError {
		self.rows.damaged(what)
	}

	/// What a read gave, as [`LogRows::noted`] says.
	pub(crate) fn noted<T>(&self, read: Result<T, StoreError>) -> Result<T, StoreError> {
		self.rows.noted(read)
	}

	/// Begins a transaction, which holds the database's write lock until it ends, waiting
	/// for it while another program holds it.
	pub(crate) fn begin(&mut self) -> Result<(), StoreError> {
		if self.in_transaction() {
			return Err(StoreError::Transaction);
		}
		self.wrote.set(false);
		self.first_new.set(None);
		self.run("BEGIN IMMEDIATE")
	}

	/// Begins a transaction as [`LogFile::begin`] does, unless another program holds the
	/// write lock: whether it began.
	pub(crate) fn begin_now(&mut self) -> Result<bool, StoreError> {
		self.connection()
			.busy_timeout(Duration::ZERO)
			.map_err(|error| self.failed(error))?;
		let began = self.begin();
		let waits = self.connection().busy_timeout(BUSY_TIMEOUT);
		if let Err(error) = waits {
			if began.is_ok() {
				let _ = self.rollback();
			}
			return Err(database(error));
		}
		match began {
			Ok(()) => Ok(true),
			Err(error) if error.busy() => Ok(false),
			Err(error) => Err(error),
		}
	}

	/// A number that changes whenever another connection, of this program or another, commits
	/// a change to the file, as [`data_version`] reads it.
	pub(crate) fn data_version(&self) -> Result<i64, StoreError> {
		data_version(&self.connection()).map_err(|error| self.failed(error))
	}

	/// Whether the transaction that has begun wrote anything.
	pub(crate) fn wrote(&self) -> bool {
		self.in_transaction() && self.wrote.get()
	}

	/// Begins a transaction for many small reads, which ends with [`LogFile::end_reading`]: with
	/// one for each, the locks take longer than the reads.
	pub(crate) fn begin_reading(&self) -> Result<(), StoreError> {
		self.run("BEGIN DEFERRED")
	}

	/// Ends what [`LogFile::begin_reading`] began, if an error did not end it already.
	pub(crate) fn end_reading(&self) {
		if self.in_transaction() {
			let _ = self.run("COMMIT");
		}
	}

	/// Whether a transaction has begun and not ended.
	pub(crate) fn in_transaction(&self) -> bool {
		!self.connection().is_autocommit()
	}

	/// How many rows it wrote since it was opened.
	pub(crate) fn rows_written(&self) -> u64 {
		self.connection().total_changes()
	}

	/// Commits the transaction.
	pub(crate) fn commit(&mut self) -> Result<(), StoreError> {
		self.run("COMMIT")
	}

	/// Leaves out what was written since the transaction began, and ends it.
	pub(crate) fn rollback(&mut self) -> Result<(), StoreError> {
		self.forget_read();
		self.run("ROLLBACK")
	}

	/// Marks where a change of a batch begins, in the transaction that has begun, so that a
	/// change that is refused can be left out alone.
	pub(crate) fn savepoint(&mut self) -> Result<(), StoreError> {
		self.wrote.set(false);
		self.run("SAVEPOINT change")
	}

	/// Keeps what was written since the savepoint, in the transaction.
	pub(crate) fn release(&mut self) -> Result<(), StoreError> {
		self.run("RELEASE change")
	}

	/// Leaves out what was written since the savepoint, and keeps the transaction.
	pub(crate) fn rollback_to_savepoint(&mut self) -> Result<(), StoreError> {
		self.forget_read();
		self.run("ROLLBACK TO change")?;
		self.run("RELEASE change")
	}

	/// Runs a statement that begins or ends a transaction or a savepoint.
	fn run(&self, sql: &str) -> Result<(), StoreError> {
		run(&self.connection(), sql).map_err(|error| self.failed(error))
	}

	/// The version of the log's rules by which the statuses of the changes were decided: 0 if
	/// the file does not say, as one written by a program from before it did.
	pub(crate) fn rules(&self) -> Result<u32, StoreError> {
		self.connection()
			.prepare_cached("SELECT version FROM rules")
			.and_then(|mut query| query.query_row([], |row| row.get(0)).optional())
			.map(Option::unwrap_or_default)
			.map_err(|error| self.failed(error))
	}

	/// Notes by which version of the log's rules the statuses are decided, in the transaction
	/// that has begun.
	pub(crate) fn set_rules(&self, version: u32) -> Result<(), StoreError> {
		self.write(
			"INSERT OR REPLACE INTO rules (only, version) VALUES (0, ?1)",
			[version],
		)
		.map(drop)
	}

	/// Writes anew which changes hold each sealed statement, from the changes' headers, in the
	/// transaction that has begun: a file from before every one of them was kept has one for
	/// each statement.
	pub(crate) fn write_holders_anew(&self) -> Result<(), StoreError> {
		self.write("DROP TABLE holders", [])?;
		self.write(HOLDERS, [])?;
		let sealing: Vec<(i64, Vec<StatementId>)> = {
			let connection = self.connection();
			let mut query = connection
				.prepare("SELECT n, rest FROM changes WHERE rest IS NOT NULL")
				.map_err(|error| self.failed(error))?;
			let mut rows = query.query([]).map_err(|error| self.failed(error))?;
			let mut sealing = Vec::new();
			while let Some(row) = rows.next().map_err(|error| self.failed(error))? {
				let read = (|| Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?)))();
				let (n, rest) = read.map_err(|error| self.failed(error))?;
				let sealed = ChangeParts::sealed_in(&rest)
					.map_err(|error| self.damaged(format!("a stored change: {error}")))?;
				sealing.push((n, sealed));
			}
			sealing
		};
		for (n, sealed) in sealing {
			for statement in sealed {
				self.write(HOLDS, params![statement.as_bytes().as_slice(), n])?;
			}
		}
		Ok(())
	}

	/// Runs a statement that writes, inside a transaction.
	pub(crate) fn write(
		&self,
		sql: &str,
		parameters: impl rusqlite::Params,
	) -> Result<usize, StoreError> {
		if !self.in_transaction() {
			return Err(StoreError::Transaction);
		}
		self.wrote.set(true);
		self.connection()
			.prepare_cached(sql)
			.and_then(|mut statement| statement.execute(parameters))
			.map_err(|error| self.failed(error))
	}

	/// How many changes were read, and checked against their tags, since the file was
	/// opened: opening a space reads only those that changed since its state file last
	/// caught up.
	#[must_use]
	pub fn changes_read(&self) -> usize {
		self.rows.changes_read()
	}

	/// The row of an accepted change.
	fn row_of(&self, id: ChangeId) -> Result<Option<ChangeRow>, StoreError> {
		rows::find(&self.connection(), id).map_err(|error| self.failed(error))
	}

	/// The number of an accepted change.
	pub(crate) fn number_of(&self, id: ChangeId) -> Result<Option<i64>, StoreError> {
		self.rows.number_of(id)
	}

	/// The changes waiting for their parents, with their sealed payloads and wrapped keys.
	pub(crate) fn waiting(&self) -> Result<Vec<Parcel>, StoreError> {
		let connection = self.connection();
		let mut query = connection
			.prepare("SELECT id, change, tag, payload, recipe FROM waiting")
			.map_err(|error| self.failed(error))?;
		let rows = query
			.query_map([], |row| {
				Ok((
					row.get::<_, Vec<u8>>(0)?,
					row.get::<_, Vec<u8>>(1)?,
					row.get::<_, Vec<u8>>(2)?,
					row.get::<_, Option<Vec<u8>>>(3)?,
					row.get::<_, Option<Vec<u8>>>(4)?,
				))
			})
			.map_err(|error| self.failed(error))?;
		let mut waiting = Vec::new();
		for row in rows {
			let (id, encoded, tag, payload, recipe) = row.map_err(|error| self.failed(error))?;
			self.rows.count_read();
			waiting.push(Parcel {
				change: self.noted(decode_waiting(&self.rows.tags, &id, &encoded, &tag))?,
				payload: self.noted(payload_from(payload))?,
				recipe: self.noted(recipe_from(recipe))?,
				keys: self.rows.keys_of(&id)?,
			});
		}
		Ok(waiting)
	}

	/// The changes with this status that a state file that goes as far as `mark` has not seen
	/// so: those accepted after it, and those whose rows changed after it, in the order of
	/// their numbers.
	fn since(&self, mark: Option<&Mark>, status: Status) -> Result<Vec<ChangeId>, StoreError> {
		let (change, later) = mark.map_or((0, 0), |mark| (mark.change, mark.later));
		let connection = self.connection();
		let mut query = connection
			.prepare_cached(
				"SELECT n, id FROM changes WHERE n > ?1 AND status = ?3
				UNION SELECT c.n, c.id FROM later l JOIN changes c ON c.n = l.n
					WHERE l.s > ?2 AND c.status = ?3
				ORDER BY 1",
			)
			.map_err(|error| self.failed(error))?;
		let rows = query
			.query_map([change, later, status_to(status)], |row| {
				row.get::<_, Vec<u8>>(1)
			})
			.map_err(|error| self.failed(error))?;
		let mut ids = Vec::new();
		for row in rows {
			ids.push(self.noted(rows::change_id(&row.map_err(|error| self.failed(error))?))?);
		}
		Ok(ids)
	}

	/// The changes applied after `mark`, as [`LogFile::since`] finds them.
	pub(crate) fn applied_since(&self, mark: Option<&Mark>) -> Result<Vec<ChangeId>, StoreError> {
		self.since(mark, Status::Applied)
	}

	/// The changes pending after `mark`, as [`LogFile::since`] finds them.
	pub(crate) fn pending_since(&self, mark: Option<&Mark>) -> Result<Vec<ChangeId>, StoreError> {
		self.since(mark, Status::Pending)
	}

	/// The changes that came to add nothing after `mark`, as [`LogFile::since`] finds them.
	pub(crate) fn ignored_since(&self, mark: Option<&Mark>) -> Result<Vec<ChangeId>, StoreError> {
		self.since(mark, Status::Ignored)
	}

	/// The changes that came not to count, for now, after `mark`, as [`LogFile::since`] finds
	/// them.
	pub(crate) fn set_aside_since(&self, mark: Option<&Mark>) -> Result<Vec<ChangeId>, StoreError> {
		self.since(mark, Status::SetAside)
	}

	/// The numbers of the changes accepted after the one with the number `mark` whose
	/// operations no state holds, as they are not applied.
	pub(crate) fn unapplied_after(&self, mark: i64) -> Result<Vec<i64>, StoreError> {
		self.connection()
			.prepare_cached("SELECT n FROM changes WHERE n > ?1 AND status <> 1")
			.and_then(|mut query| {
				let rows = query.query_map([mark], |row| row.get(0))?;
				rows.collect()
			})
			.map_err(|error| self.failed(error))
	}

	/// The last number that the file gave to a row of a table that never gives one again, or
	/// 0, also after the row is gone.
	fn last_number(&self, table: &str) -> Result<i64, StoreError> {
		let last: Option<i64> = self
			.connection()
			.prepare_cached("SELECT seq FROM sqlite_sequence WHERE name = ?1")
			.and_then(|mut query| query.query_row([table], |row| row.get(0)).optional())
			.map_err(|error| self.failed(error))?;
		Ok(last.unwrap_or(0))
	}

	/// Whether the file is the one that a state file with this mark goes with, and tells all
	/// that changed in it since: the change with the mark's number has its tag; the file gave a
	/// row of `later` the mark's number; and the next such row is still there, if one was given
	/// a number. A power cut may take the last commits of a state file, but none of the log
	/// file's, which may have let go of rows that the state file then lacks again. A file
	/// written anew gives its changes the tags they had, but numbers `later` from another start.
	pub(crate) fn goes_with(&self, mark: &Mark) -> Result<bool, StoreError> {
		let tag: Option<Vec<u8>> = self
			.connection()
			.prepare_cached("SELECT tag FROM changes WHERE n = ?1")
			.and_then(|mut query| query.query_row([mark.change], |row| row.get(0)).optional())
			.map_err(|error| self.failed(error))?;
		if tag.as_ref() != Some(&mark.tag) {
			return Ok(false);
		}
		let last = self.last_number("later")?;
		Ok(last == mark.later
			|| last > mark.later
				&& self.exists("SELECT 1 FROM later WHERE s = ?1", mark.later + 1)?)
	}

	/// The latest time of an accepted change, from which the space's clock resumes: that of a
	/// head, as a change is later than those it builds on.
	pub(crate) fn latest(&self) -> Result<Option<Timestamp>, StoreError> {
		let latest: Option<(i64, u32)> = self
			.connection()
			.query_row(
				"SELECT c.millis, c.counter FROM heads h JOIN changes c ON c.n = h.n
					ORDER BY c.millis DESC, c.counter DESC LIMIT 1",
				[],
				|row| Ok((row.get(0)?, row.get(1)?)),
			)
			.optional()
			.map_err(|error| self.failed(error))?;
		Ok(latest.map(|(millis, counter)| Timestamp::new(millis.cast_unsigned(), counter)))
	}

	/// How far the file goes, if it holds an accepted change.
	pub(crate) fn last(&self) -> Result<Option<Mark>, StoreError> {
		let last: Option<(i64, Vec<u8>)> = self
			.connection()
			.prepare_cached("SELECT n, tag FROM changes ORDER BY n DESC LIMIT 1")
			.and_then(|mut query| {
				query
					.query_row([], |row| Ok((row.get(0)?, row.get(1)?)))
					.optional()
			})
			.map_err(|error| self.failed(error))?;
		last.map(|(change, tag)| {
			Ok(Mark {
				change,
				tag,
				later: self.last_number("later")?,
			})
		})
		.transpose()
	}

	/// Lets go of the rows of `later` that the state file covered as it was last closed, which
	/// `mark` tells: for a program that has the space alone, so that no other state file asks
	/// for them.
	pub(crate) fn forget_later(&mut self, mark: &Mark) -> Result<(), StoreError> {
		if !self.exists("SELECT 1 FROM later WHERE s <= ?1", mark.later)? {
			return Ok(());
		}
		self.begin()?;
		self.write("DELETE FROM later WHERE s <= ?1", [mark.later])?;
		self.commit()
	}

	/// The statements and the wrapped record keys in the rows of `wrapped_keys` that a query
	/// finds.
	fn record_keys_in(
		&self,
		sql: &str,
		parameters: impl rusqlite::Params,
	) -> Result<Vec<(StatementId, WrappedKey)>, StoreError> {
		let rows: Vec<(Vec<u8>, Vec<u8>)> = (self.connection().prepare_cached(sql))
			.and_then(|mut query| {
				(query.query_map(parameters, |row| Ok((row.get(0)?, row.get(1)?)))?).collect()
			})
			.map_err(|error| self.failed(error))?;
		(rows.iter())
			.map(|(statement, encoded)| {
				let wrapped = cbor::from_slice(encoded)
					.map_err(|error| self.damaged(format!("a stored key: {error}")))?;
				Ok((self.noted(statement_id(statement))?, wrapped))
			})
			.collect()
	}

	/// When the replica last checked a sealed blob, in milliseconds since 1970.
	pub(crate) fn verified(&self, sealed: &Hash) -> Result<Option<u64>, StoreError> {
		let verified: Option<i64> = self
			.connection()
			.query_row(
				"SELECT verified FROM verified_blobs WHERE sealed = ?1",
				params![sealed.to_multihash()],
				|row| row.get(0),
			)
			.optional()
			.map_err(|error| self.failed(error))?;
		Ok(verified.and_then(|verified| u64::try_from(verified).ok()))
	}

	/// When the replica last checked each sealed blob that it checked, in milliseconds since
	/// 1970.
	pub(crate) fn checks(&self) -> Result<BTreeMap<Hash, u64>, StoreError> {
		let connection = self.connection();
		let mut statement = connection
			.prepare_cached("SELECT sealed, verified FROM verified_blobs")
			.map_err(|error| self.failed(error))?;
		let rows = statement
			.query_map([], |row| {
				Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, i64>(1)?))
			})
			.map_err(|error| self.failed(error))?;
		let mut checks = BTreeMap::new();
		for row in rows {
			let (sealed, verified) = row.map_err(|error| self.failed(error))?;
			checks.insert(
				self.noted(hash(&sealed))?,
				u64::try_from(verified).unwrap_or(0),
			);
		}
		Ok(checks)
	}

	/// The sealed blobs that the replica's checks found damaged, with when each was last
	/// found so, in milliseconds since 1970.
	pub(crate) fn damaged_blobs(&self) -> Result<BTreeMap<Hash, u64>, StoreError> {
		let connection = self.connection();
		let mut statement = connection
			.prepare_cached("SELECT sealed, found FROM damaged_blobs")
			.map_err(|error| self.failed(error))?;
		let rows = statement
			.query_map([], |row| {
				Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, i64>(1)?))
			})
			.map_err(|error| self.failed(error))?;
		let mut damaged = BTreeMap::new();
		for row in rows {
			let (sealed, found) = row.map_err(|error| self.failed(error))?;
			damaged.insert(
				self.noted(hash(&sealed))?,
				u64::try_from(found).unwrap_or(0),
			);
		}
		Ok(damaged)
	}

	/// The latest check of each plain copy on this device, by its path and the content it
	/// should hold.
	pub(crate) fn place_checks(&self) -> Result<Vec<PlaceCheck>, StoreError> {
		let connection = self.connection();
		let mut statement = connection
			.prepare_cached("SELECT path, content, checked, held FROM place_checks")
			.map_err(|error| self.failed(error))?;
		let rows = statement
			.query_map([], |row| {
				Ok((
					row.get::<_, String>(0)?,
					row.get::<_, Vec<u8>>(1)?,
					row.get::<_, i64>(2)?,
					row.get::<_, bool>(3)?,
				))
			})
			.map_err(|error| self.failed(error))?;
		let mut checks = Vec::new();
		for row in rows {
			let (path, content, checked, held) = row.map_err(|error| self.failed(error))?;
			checks.push(PlaceCheck {
				path,
				content: self.noted(hash(&content))?,
				checked: u64::try_from(checked).unwrap_or(0),
				held,
			});
		}
		Ok(checks)
	}

	/// When each file was last opened on this device, by its ID, in milliseconds since 1970.
	pub(crate) fn opened(&self) -> Result<BTreeMap<EntityId, u64>, StoreError> {
		let connection = self.connection();
		let mut statement = connection
			.prepare_cached("SELECT file, opened FROM opened")
			.map_err(|error| self.failed(error))?;
		let rows = statement
			.query_map([], |row| {
				Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, i64>(1)?))
			})
			.map_err(|error| self.failed(error))?;
		let mut opened = BTreeMap::new();
		for row in rows {
			let (file, at) = row.map_err(|error| self.failed(error))?;
			if let Ok(bytes) = <[u8; 16]>::try_from(file.as_slice()) {
				opened.insert(EntityId::from_bytes(bytes), u64::try_from(at).unwrap_or(0));
			}
		}
		Ok(opened)
	}

	/// The pages of the replicas' accounts that the log file keeps: the latest of each.
	pub(crate) fn account_pages(&self) -> Result<Vec<StoredPage>, StoreError> {
		let connection = self.connection();
		let mut statement = connection
			.prepare_cached("SELECT author, page, issued, id, bytes FROM accounts")
			.map_err(|error| self.failed(error))?;
		let rows = statement
			.query_map([], |row| {
				Ok((
					row.get::<_, Vec<u8>>(0)?,
					row.get::<_, i64>(1)?,
					row.get::<_, i64>(2)?,
					row.get::<_, Vec<u8>>(3)?,
					row.get::<_, Vec<u8>>(4)?,
				))
			})
			.map_err(|error| self.failed(error))?;
		let mut pages = Vec::new();
		for row in rows {
			let (author, page, issued, id, bytes) = row.map_err(|error| self.failed(error))?;
			let damaged = || self.damaged("a stored page of an account");
			pages.push(StoredPage {
				author: author.try_into().map_err(|_| damaged())?,
				backup: None,
				page: u16::try_from(page).map_err(|_| damaged())?,
				issued: u64::try_from(issued).map_err(|_| damaged())?,
				id: self.noted(hash(&id))?,
				bytes,
			});
		}
		Ok(pages)
	}

	/// The pages of the replicas' accounts that the log file keeps, without their
	/// encodings.
	pub(crate) fn account_page_ids(&self) -> Result<Vec<StoredPageId>, StoreError> {
		let connection = self.connection();
		let mut statement = connection
			.prepare_cached("SELECT author, page, issued, id FROM accounts")
			.map_err(|error| self.failed(error))?;
		let rows = statement
			.query_map([], |row| {
				Ok((
					row.get::<_, Vec<u8>>(0)?,
					row.get::<_, i64>(1)?,
					row.get::<_, i64>(2)?,
					row.get::<_, Vec<u8>>(3)?,
				))
			})
			.map_err(|error| self.failed(error))?;
		let mut pages = Vec::new();
		for row in rows {
			let (author, page, issued, id) = row.map_err(|error| self.failed(error))?;
			let damaged = || self.damaged("a stored page of an account");
			pages.push(StoredPageId {
				author: author.try_into().map_err(|_| damaged())?,
				backup: None,
				page: u16::try_from(page).map_err(|_| damaged())?,
				issued: u64::try_from(issued).map_err(|_| damaged())?,
				id: self.noted(hash(&id))?,
			});
		}
		Ok(pages)
	}

	/// The encoding of the page of an account whose hash is `id`, if the log file keeps it.
	pub(crate) fn account_page(&self, id: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
		let own = self
			.connection()
			.query_row(
				"SELECT bytes FROM accounts WHERE id = ?1",
				params![id.to_multihash()],
				|row| row.get(0),
			)
			.optional()
			.map_err(|error| self.failed(error))?;
		if own.is_some() {
			return Ok(own);
		}
		self.connection()
			.query_row(
				"SELECT bytes FROM backup_accounts WHERE id = ?1",
				params![id.to_multihash()],
				|row| row.get(0),
			)
			.optional()
			.map_err(|error| self.failed(error))
	}

	/// The pages of the accounts of backups that the log file keeps: the latest of each page
	/// of each backup that each replica issued.
	pub(crate) fn backup_account_pages(&self) -> Result<Vec<StoredPage>, StoreError> {
		let connection = self.connection();
		let mut statement = connection
			.prepare_cached("SELECT author, backup, page, issued, id, bytes FROM backup_accounts")
			.map_err(|error| self.failed(error))?;
		let rows = statement
			.query_map([], |row| {
				Ok((
					row.get::<_, Vec<u8>>(0)?,
					row.get::<_, Vec<u8>>(1)?,
					row.get::<_, i64>(2)?,
					row.get::<_, i64>(3)?,
					row.get::<_, Vec<u8>>(4)?,
					row.get::<_, Vec<u8>>(5)?,
				))
			})
			.map_err(|error| self.failed(error))?;
		let mut pages = Vec::new();
		for row in rows {
			let (author, backup, page, issued, id, bytes) =
				row.map_err(|error| self.failed(error))?;
			let damaged = || self.damaged("a stored page of a backup's account");
			pages.push(StoredPage {
				author: author.try_into().map_err(|_| damaged())?,
				backup: Some(backup.try_into().map_err(|_| damaged())?),
				page: u16::try_from(page).map_err(|_| damaged())?,
				issued: u64::try_from(issued).map_err(|_| damaged())?,
				id: self.noted(hash(&id))?,
				bytes,
			});
		}
		Ok(pages)
	}

	/// The pages of the accounts of backups that the log file keeps, without their
	/// encodings.
	pub(crate) fn backup_account_page_ids(&self) -> Result<Vec<StoredPageId>, StoreError> {
		let connection = self.connection();
		let mut statement = connection
			.prepare_cached("SELECT author, backup, page, issued, id FROM backup_accounts")
			.map_err(|error| self.failed(error))?;
		let rows = statement
			.query_map([], |row| {
				Ok((
					row.get::<_, Vec<u8>>(0)?,
					row.get::<_, Vec<u8>>(1)?,
					row.get::<_, i64>(2)?,
					row.get::<_, i64>(3)?,
					row.get::<_, Vec<u8>>(4)?,
				))
			})
			.map_err(|error| self.failed(error))?;
		let mut pages = Vec::new();
		for row in rows {
			let (author, backup, page, issued, id) = row.map_err(|error| self.failed(error))?;
			let damaged = || self.damaged("a stored page of a backup's account");
			pages.push(StoredPageId {
				author: author.try_into().map_err(|_| damaged())?,
				backup: Some(backup.try_into().map_err(|_| damaged())?),
				page: u16::try_from(page).map_err(|_| damaged())?,
				issued: u64::try_from(issued).map_err(|_| damaged())?,
				id: self.noted(hash(&id))?,
			});
		}
		Ok(pages)
	}

	/// Keeps each of these pages that is later than the page of its replica and number that
	/// the log file keeps, or that it keeps none of: issued later, or at the same time with
	/// a larger hash. Returns how many it kept.
	pub(crate) fn save_account_pages(&mut self, pages: &[StoredPage]) -> Result<usize, StoreError> {
		if pages.is_empty() {
			return Ok(0);
		}
		let own = !self.in_transaction();
		if own {
			self.begin()?;
		}
		let saved = pages.iter().try_fold(0, |kept, page| {
			let issued = i64::try_from(page.issued).unwrap_or(i64::MAX);
			let written = match &page.backup {
				None => self.write(
					"INSERT INTO accounts (author, page, issued, id, bytes)
						VALUES (?1, ?2, ?3, ?4, ?5)
						ON CONFLICT (author, page) DO UPDATE
						SET issued = excluded.issued, id = excluded.id, bytes = excluded.bytes
						WHERE (excluded.issued, excluded.id) > (accounts.issued, accounts.id)",
					params![
						page.author.as_slice(),
						page.page,
						issued,
						page.id.to_multihash(),
						page.bytes
					],
				)?,
				Some(backup) => self.write(
					"INSERT INTO backup_accounts (author, backup, page, issued, id, bytes)
						VALUES (?1, ?2, ?3, ?4, ?5, ?6)
						ON CONFLICT (author, backup, page) DO UPDATE
						SET issued = excluded.issued, id = excluded.id, bytes = excluded.bytes
						WHERE (excluded.issued, excluded.id)
							> (backup_accounts.issued, backup_accounts.id)",
					params![
						page.author.as_slice(),
						backup.as_slice(),
						page.page,
						issued,
						page.id.to_multihash(),
						page.bytes
					],
				)?,
			};
			Ok::<_, StoreError>(kept + written)
		});
		if own {
			match saved {
				Ok(_) => self.commit()?,
				Err(error) => {
					let _ = self.rollback();
					return Err(error);
				}
			}
		}
		saved
	}

	/// Writes what one operation changed besides the history: in the transaction that has
	/// begun, or else in one of its own.
	pub(crate) fn save(&mut self, writes: &Writes) -> Result<(), StoreError> {
		if writes.is_empty() {
			return Ok(());
		}
		let own = !self.in_transaction();
		if own {
			self.begin()?;
		}
		let saved = self.save_in_transaction(writes);
		if own {
			match saved {
				Ok(()) => self.commit()?,
				Err(error) => {
					let _ = self.rollback();
					return Err(error);
				}
			}
		}
		saved
	}

	fn save_in_transaction(&self, writes: &Writes) -> Result<(), StoreError> {
		for parcel in &writes.changes {
			// One that was accepted has its row already.
			if self.number_of(parcel.id())?.is_some() {
				continue;
			}
			let encoded = cbor::to_vec(&parcel.change);
			let tag = self.rows.tags.short_tag(&encoded);
			let id = parcel.id().hash().to_multihash();
			let inserted = self.write(
				"INSERT OR IGNORE INTO waiting (id, change, tag, payload, recipe)
					VALUES (?1, ?2, ?3, ?4, ?5)",
				params![
					id,
					encoded,
					tag.as_slice(),
					parcel.payload.as_ref().map(cbor::to_vec),
					parcel.recipe.as_ref().map(cbor::to_vec)
				],
			)?;
			if inserted > 0 {
				self.replace_change_keys(&id, &parcel.keys)?;
			}
		}
		for parcel in &writes.completed {
			let id = parcel.id().hash().to_multihash();
			self.write(
				"UPDATE waiting SET payload = ?2, recipe = ?3 WHERE id = ?1",
				params![
					id,
					parcel.payload.as_ref().map(cbor::to_vec),
					parcel.recipe.as_ref().map(cbor::to_vec)
				],
			)?;
			self.replace_change_keys(&id, &parcel.keys)?;
		}
		for id in &writes.rejected {
			let id = id.hash().to_multihash();
			self.write("DELETE FROM waiting WHERE id = ?1", params![id])?;
			self.replace_change_keys(&id, &[])?;
		}
		self.save_records_of_device(writes)
	}

	/// Saves what this device alone knows: its checks, and when it opened each file.
	fn save_records_of_device(&self, writes: &Writes) -> Result<(), StoreError> {
		for (sealed, verified) in &writes.verified {
			self.write(
				"INSERT OR REPLACE INTO verified_blobs (sealed, verified) VALUES (?1, ?2)",
				params![
					sealed.to_multihash(),
					i64::try_from(*verified).unwrap_or(i64::MAX)
				],
			)?;
		}
		for sealed in &writes.unheld {
			self.write(
				"DELETE FROM verified_blobs WHERE sealed = ?1",
				params![sealed.to_multihash()],
			)?;
			self.write(
				"DELETE FROM damaged_blobs WHERE sealed = ?1",
				params![sealed.to_multihash()],
			)?;
		}
		for (sealed, found) in &writes.damaged {
			self.write(
				"INSERT OR REPLACE INTO damaged_blobs (sealed, found) VALUES (?1, ?2)",
				params![
					sealed.to_multihash(),
					i64::try_from(*found).unwrap_or(i64::MAX)
				],
			)?;
		}
		for check in &writes.places {
			self.write(
				"INSERT OR REPLACE INTO place_checks (path, content, checked, held)
					VALUES (?1, ?2, ?3, ?4)",
				params![
					check.path,
					check.content.to_multihash(),
					i64::try_from(check.checked).unwrap_or(i64::MAX),
					check.held
				],
			)?;
		}
		for (file, at) in &writes.opened {
			self.write(
				"INSERT OR REPLACE INTO opened (file, opened) VALUES (?1, ?2)",
				params![
					file.as_bytes().as_slice(),
					i64::try_from(*at).unwrap_or(i64::MAX)
				],
			)?;
		}
		for row in &writes.kept {
			let (kind, id) = kept_key(&row.part);
			// Kept once: by the first purge that destroyed it.
			self.write(
				"INSERT OR IGNORE INTO kept (kind, id, purge, part, received)
					VALUES (?1, ?2, ?3, ?4, ?5)",
				params![
					kind,
					id,
					row.purge.hash().to_multihash(),
					kept_part(&row.part),
					i64::try_from(row.received).unwrap_or(i64::MAX)
				],
			)?;
		}
		self.forget_kept(&writes.unkept)?;
		self.save_packs(writes)?;
		if let Some(waits) = &writes.waits {
			self.write("DELETE FROM waits", [])?;
			for (since, wait) in waits {
				self.write(
					"INSERT OR REPLACE INTO waits (since, wait) VALUES (?1, ?2)",
					params![
						i64::try_from(*since).unwrap_or(i64::MAX),
						i64::try_from(*wait).unwrap_or(i64::MAX)
					],
				)?;
			}
		}
		Ok(())
	}

	/// Saves what the replica found of packs, and deletes the recipes that nothing needs.
	fn save_packs(&self, writes: &Writes) -> Result<(), StoreError> {
		for statement in &writes.unknown_packs {
			self.write(
				"DELETE FROM packs WHERE statement = ?1",
				[statement.as_bytes().as_slice()],
			)?;
		}
		for row in &writes.packs {
			self.write(
				"INSERT OR REPLACE INTO packs
					(statement, sealed, held, whole, settled, versions, rest, changes)
					VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
				params![
					row.statement.as_bytes().as_slice(),
					row.sealed.map(|sealed| sealed.to_multihash()),
					row.held,
					row.whole,
					row.settled.map(Settled::code),
					joined(&row.versions),
					joined(&row.rest),
					cbor::encode(&Cbor::Array(
						(row.changes.iter())
							.map(|n| n.unsigned_abs().to_cbor())
							.collect()
					)),
				],
			)?;
		}
		// The blobs that were spare may all have gone now, which the next look tells.
		if !writes.unheld.is_empty() {
			self.write(
				"UPDATE packs SET settled = NULL WHERE settled = ?1",
				[Settled::Recipes.code()],
			)?;
		}
		for (statement, settled) in &writes.settled_packs {
			self.write(
				"UPDATE packs SET settled = ?2 WHERE statement = ?1 AND held = 1",
				params![statement.as_bytes().as_slice(), settled.code()],
			)?;
		}
		let spare = writes.spare_recipes.iter().map(|change| (change, false));
		let purged = writes.purged_recipes.iter().map(|change| (change, true));
		for (&change, for_good) in spare.chain(purged) {
			let Some(n) = self.number_of(change)? else {
				continue;
			};
			let is_here = self.recipe_len(n)?.is_some();
			if !is_here && !for_good {
				continue;
			}
			self.rows.forget();
			if is_here {
				self.write(
					"UPDATE changes SET recipe_hash = ?2 WHERE n = ?1",
					params![n, self.recipe_name_of(n)?],
				)?;
			}
			if for_good {
				self.write(
					"INSERT OR REPLACE INTO recipes (n, sealed) VALUES (?1, x'')",
					[n],
				)?;
			} else {
				self.write("DELETE FROM recipes WHERE n = ?1", [n])?;
			}
			self.note_later(n)?;
		}
		for &change in &writes.wanted_recipes {
			if let Some(n) = self.number_of(change)? {
				self.write("DELETE FROM recipes WHERE n = ?1 AND sealed = x''", [n])?;
				self.note_later(n)?;
			}
		}
		Ok(())
	}

	/// What the replica found of the pack that a statement refers to.
	pub(crate) fn pack_row(&self, statement: StatementId) -> Result<Option<PackRow>, StoreError> {
		let found = self.pack_rows_where("WHERE statement = ?1", [statement.as_bytes().as_slice()]);
		Ok(found?.pop())
	}

	/// What the replica found of the packs, in the order of the statements that refer to them.
	pub(crate) fn pack_rows(&self) -> Result<Vec<PackRow>, StoreError> {
		self.pack_rows_where("", [])
	}

	fn pack_rows_where(
		&self,
		which: &str,
		parameters: impl rusqlite::Params,
	) -> Result<Vec<PackRow>, StoreError> {
		let connection = self.connection();
		let mut query = connection
			.prepare_cached(&format!(
				"SELECT statement, sealed, held, whole, versions, rest, changes, settled FROM packs {which}
					ORDER BY statement"
			))
			.map_err(|error| self.failed(error))?;
		let rows = query
			.query_map(parameters, |row| {
				Ok((
					row.get::<_, Vec<u8>>(0)?,
					row.get::<_, Option<Vec<u8>>>(1)?,
					row.get::<_, bool>(2)?,
					row.get::<_, bool>(3)?,
					row.get::<_, Vec<u8>>(4)?,
					row.get::<_, Vec<u8>>(5)?,
					row.get::<_, Vec<u8>>(6)?,
					row.get::<_, Option<i64>>(7)?,
				))
			})
			.map_err(|error| self.failed(error))?;
		let mut packs = Vec::new();
		for row in rows {
			let (statement, sealed, held, whole, versions, rest, changes, settled) =
				row.map_err(|error| self.failed(error))?;
			let changes: Vec<u64> = cbor::from_slice(&changes)
				.map_err(|_| self.damaged("the changes of a pack do not read"))?;
			packs.push(PackRow {
				statement: self.noted(statement_id(&statement))?,
				sealed: (sealed.map(|sealed| self.noted(hash(&sealed)))).transpose()?,
				held,
				whole,
				settled: settled.and_then(Settled::from_code),
				versions: self.noted(parted(&versions))?,
				rest: self.noted(parted(&rest))?,
				changes: (changes.into_iter())
					.filter_map(|n| i64::try_from(n).ok())
					.collect(),
			});
		}
		Ok(packs)
	}

	/// Has every file with a pack looked at again for what is spare of it: what a purge took away
	/// may have been the last that needed a content which a pack gives too.
	fn unsettle_packs(&self) -> Result<(), StoreError> {
		self.write(
			"UPDATE packs SET settled = NULL WHERE settled IS NOT NULL",
			[],
		)?;
		Ok(())
	}

	/// The packs that the replica holds and read back, by the statements that refer to them, each
	/// with what is known to be spare no more, as [`PackRow`] says, without what it holds of each
	/// version.
	pub(crate) fn settled_packs(&self) -> Result<Vec<(StatementId, Option<Settled>)>, StoreError> {
		let connection = self.connection();
		let mut query = connection
			.prepare_cached("SELECT statement, settled FROM packs WHERE held = 1")
			.map_err(|error| self.failed(error))?;
		let rows = query
			.query_map([], |row| {
				Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Option<i64>>(1)?))
			})
			.map_err(|error| self.failed(error))?;
		let mut packs = Vec::new();
		for row in rows {
			let (statement, settled) = row.map_err(|error| self.failed(error))?;
			packs.push((
				self.noted(statement_id(&statement))?,
				settled.and_then(Settled::from_code),
			));
		}
		Ok(packs)
	}

	/// How long this device waits before purging, from each time on, in milliseconds, in the
	/// order of those times.
	pub(crate) fn waits(&self) -> Result<Vec<(u64, u64)>, StoreError> {
		let connection = self.connection();
		let mut statement = connection
			.prepare_cached("SELECT since, wait FROM waits ORDER BY since")
			.map_err(|error| self.failed(error))?;
		let rows = statement
			.query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))
			.map_err(|error| self.failed(error))?;
		let mut waits = Vec::new();
		for row in rows {
			let (since, wait) = row.map_err(|error| self.failed(error))?;
			waits.push((
				u64::try_from(since).unwrap_or(0),
				u64::try_from(wait).unwrap_or(0),
			));
		}
		Ok(waits)
	}

	/// What this replica keeps apart of what purges destroyed, as it waits, with when it took
	/// each purge in.
	pub(crate) fn kept(&self) -> Result<Vec<KeptRow>, StoreError> {
		let connection = self.connection();
		let mut statement = connection
			.prepare_cached("SELECT kind, id, purge, part, received FROM kept")
			.map_err(|error| self.failed(error))?;
		let rows = statement
			.query_map([], |row| {
				Ok((
					row.get::<_, i64>(0)?,
					row.get::<_, Vec<u8>>(1)?,
					row.get::<_, Vec<u8>>(2)?,
					row.get::<_, Vec<u8>>(3)?,
					row.get::<_, i64>(4)?,
				))
			})
			.map_err(|error| self.failed(error))?;
		let mut kept = Vec::new();
		for row in rows {
			let (kind, id, purge, part, received) = row.map_err(|error| self.failed(error))?;
			kept.push(KeptRow {
				purge: ChangeId::from_hash(self.noted(hash(&purge))?),
				part: self.noted(read_kept(kind, &id, &part))?,
				received: u64::try_from(received).unwrap_or(0),
			});
		}
		Ok(kept)
	}

	/// The sealed hashes of the blobs whose keys this replica keeps apart.
	pub(crate) fn kept_blobs(&self) -> Result<BTreeSet<Hash>, StoreError> {
		let connection = self.connection();
		let mut statement = connection
			.prepare_cached("SELECT id FROM kept WHERE kind = 2")
			.map_err(|error| self.failed(error))?;
		let rows = statement
			.query_map([], |row| row.get::<_, Vec<u8>>(0))
			.map_err(|error| self.failed(error))?;
		let mut kept = BTreeSet::new();
		for row in rows {
			kept.insert(self.noted(hash(&row.map_err(|error| self.failed(error))?))?);
		}
		Ok(kept)
	}

	/// Whether this replica keeps anything apart of what purges destroyed.
	pub(crate) fn keeps_any(&self) -> Result<bool, StoreError> {
		self.connection()
			.prepare_cached("SELECT 1 FROM kept LIMIT 1")
			.and_then(|mut statement| statement.exists([]))
			.map_err(|error| self.failed(error))
	}

	/// Forgets these kept parts, in the transaction that has begun.
	pub(crate) fn forget_kept(&self, parts: &[Kept]) -> Result<(), StoreError> {
		for part in parts {
			let (kind, id) = kept_key(part);
			self.write(
				"DELETE FROM kept WHERE kind = ?1 AND id = ?2",
				params![kind, id],
			)?;
		}
		Ok(())
	}

	/// Replaces the wrapped keys stored beside a change, known by the bytes of its ID.
	fn replace_change_keys(
		&self,
		change: &[u8],
		keys: &[WrappedChangeKey],
	) -> Result<(), StoreError> {
		self.write("DELETE FROM change_keys WHERE change = ?1", params![change])?;
		for key in keys {
			self.write(
				"INSERT OR IGNORE INTO change_keys (change, wrapped_key) VALUES (?1, ?2)",
				params![change, cbor::to_vec(key)],
			)?;
		}
		Ok(())
	}

	/// What SQLite's own check of the database finds wrong: nothing if it is sound.
	pub(crate) fn integrity_problems(&self) -> Result<Vec<String>, StoreError> {
		let connection = self.connection();
		let mut query = connection
			.prepare("PRAGMA integrity_check")
			.map_err(|error| self.failed(error))?;
		let rows = query
			.query_map([], |row| row.get::<_, String>(0))
			.map_err(|error| self.failed(error))?;
		let mut problems = Vec::new();
		for row in rows {
			let row = row.map_err(|error| self.failed(error))?;
			if row != "ok" {
				problems.push(row);
			}
		}
		Ok(problems)
	}

	/// Moves everything in the write-ahead log into the database file and truncates the
	/// log, so that no older copy of deleted data remains. Returns whether it got that
	/// far; another connection that reads the database can hold it up.
	pub(crate) fn truncate_wal(&self) -> Result<bool, StoreError> {
		let busy: i64 = self
			.connection()
			.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))
			.map_err(|error| self.failed(error))?;
		Ok(busy == 0)
	}

	/// Reads the whole file and tells what it finds wrong, nothing if it is sound: SQLite's
	/// own check of the database; each change, put together again, against its tag and ID, which
	/// covers its sealed payload and recipe, and its status, its depth and its place from its
	/// parents'; that each recipe is a change's; and every waiting change, stored key, author,
	/// page of an account and part kept from a purge, which must decode. What the file derives
	/// from the changes, such as the heads, is not checked. Returns `None` if `stop` said to
	/// stop first. Damage it finds is noted for a repair ([`crate::damage`]).
	pub(crate) fn check(&self, stop: &dyn Fn() -> bool) -> Option<Vec<String>> {
		let mut problems = self
			.integrity_problems()
			.unwrap_or_else(|error| vec![error.to_string()]);
		if stop() {
			return None;
		}
		match self.check_changes(stop) {
			Ok(Some(found)) => problems.extend(found),
			Ok(None) => return None,
			Err(error) => problems.push(damage_text(error)),
		}
		let decoded = [
			self.check_waiting(),
			self.check_recipes(),
			self.check_authors(),
			self.decodes::<WrappedChangeKey>("SELECT wrapped_key FROM change_keys", "change key"),
			self.decodes::<WrappedKey>("SELECT wrapped_key FROM wrapped_keys", "key"),
			self.decodes::<WrappedBlobKey>("SELECT wrapped_key FROM blob_keys", "blob key"),
			self.kept().map(drop),
			self.account_pages().map(drop),
			self.backup_account_pages().map(drop),
		];
		problems.extend(decoded.into_iter().filter_map(Result::err).map(damage_text));
		if !problems.is_empty() {
			damage::note(self.path(), Damage::Log);
		}
		Some(problems)
	}

	/// Checks every accepted change, as [`LogFile::check`] says.
	fn check_changes(&self, stop: &dyn Fn() -> bool) -> Result<Option<Vec<String>>, StoreError> {
		let connection = self.connection();
		let mut query = connection
			.prepare(&format!("SELECT {COLUMNS} FROM {JOINED} ORDER BY c.n"))
			.map_err(|error| self.failed(error))?;
		let mut rows = query.query([]).map_err(|error| self.failed(error))?;
		let mut problems = Vec::new();
		let mut read = 0_usize;
		while let Some(row) = rows.next().map_err(|error| self.failed(error))? {
			read += 1;
			if read.is_multiple_of(CHECK_STEP) && stop() {
				return Ok(None);
			}
			let checked = match ChangeRow::read(row) {
				Ok(row) => self.check_row(&row),
				Err(error) => Err(format!("a stored change does not read: {error}")),
			};
			if let Err(problem) = checked {
				problems.push(problem);
			}
		}
		Ok(Some(problems))
	}

	/// Checks a change's row, as [`LogFile::check`] says: what is wrong with it, if anything.
	fn check_row(&self, row: &ChangeRow) -> Result<(), String> {
		let change = self.rows.change_in(row).map_err(damage_text)?.change;
		let id = change.id();
		let wrong = |what: &str| format!("the stored change {id}: {what}");
		let sound =
			|checked: Result<(), StoreError>| checked.map_err(|error| wrong(&damage_text(error)));
		sound(status_from(row.status).map(drop))?;
		sound(row.key(id).map(drop))?;
		let mut deepest = 0_u64;
		for parent in change.parents() {
			match History::depth(self, *parent) {
				Ok(Some(found)) => deepest = deepest.max(found),
				Ok(None) => return Err(wrong("a parent of it is missing")),
				Err(error) => return Err(wrong(&damage_text(error))),
			}
			match History::builds_on(self, id, *parent) {
				Ok(Some(true)) => {}
				Ok(_) => return Err(wrong("its place does not follow its parents'")),
				Err(error) => return Err(wrong(&damage_text(error))),
			}
		}
		if i64::try_from(deepest + 1) != Ok(row.depth) {
			return Err(wrong("its stored depth does not follow from its parents'"));
		}
		Ok(())
	}

	/// Checks the changes that wait for their parents, each against its tag and ID, and its
	/// sealed payload and recipe against what its header names them by.
	fn check_waiting(&self) -> Result<(), StoreError> {
		for parcel in self.waiting()? {
			if let Some(payload) = &parcel.payload
				&& payload.hash() != *parcel.change.payload_hash()
			{
				return Err(self.damaged(format!(
					"the stored change {}: its sealed payload is not its own",
					parcel.id()
				)));
			}
			if let Some(recipe) = &parcel.recipe
				&& Some(recipe.name()) != parcel.change.recipe()
			{
				return Err(self.damaged(format!(
					"the stored change {}: its sealed recipe is not its own",
					parcel.id()
				)));
			}
		}
		Ok(())
	}

	/// Checks that each recipe is that of a change whose payload is there; that it is the one
	/// its change names, the change's tag tells.
	fn check_recipes(&self) -> Result<(), StoreError> {
		let astray: bool = self
			.connection()
			.query_row(
				"SELECT EXISTS (SELECT 1 FROM recipes r LEFT JOIN changes c ON c.n = r.n
					WHERE c.payload IS NULL)",
				[],
				|row| row.get(0),
			)
			.map_err(|error| self.failed(error))?;
		if astray {
			return Err(self.damaged("a stored recipe has no change"));
		}
		Ok(())
	}

	/// Checks the ID of each author's key.
	fn check_authors(&self) -> Result<(), StoreError> {
		let connection = self.connection();
		let mut query = connection
			.prepare("SELECT id, key FROM authors")
			.map_err(|error| self.failed(error))?;
		let mut authors = query.query([]).map_err(|error| self.failed(error))?;
		while let Some(row) = authors.next().map_err(|error| self.failed(error))? {
			let read =
				(|| -> rusqlite::Result<(Vec<u8>, Vec<u8>)> { Ok((row.get(0)?, row.get(1)?)) })();
			let (id, key) = read.map_err(|error| self.failed(error))?;
			if rows::author_id(&key).is_none_or(|of_key| of_key.as_bytes().as_slice() != id) {
				return Err(self.damaged("a stored author's key"));
			}
		}
		Ok(())
	}

	/// Reads the column that a query gives, and tells whether each of its values decodes as
	/// a `T`, the `what` that it holds.
	fn decodes<T: FromCbor>(&self, sql: &str, what: &str) -> Result<(), StoreError> {
		let connection = self.connection();
		let mut query = connection
			.prepare(sql)
			.map_err(|error| self.failed(error))?;
		let mut rows = query.query([]).map_err(|error| self.failed(error))?;
		while let Some(row) = rows.next().map_err(|error| self.failed(error))? {
			let encoded: Vec<u8> = row.get(0).map_err(|error| self.failed(error))?;
			cbor::from_slice::<T>(&encoded)
				.map_err(|error| self.damaged(format!("a stored {what}: {error}")))?;
		}
		Ok(())
	}

	/// Takes in the rows of what this device alone knows, as a repair read them from the
	/// damaged file ([`crate::salvage::Salvage::device_rows`]), in a transaction of its own: a row that does
	/// not go in is left out, and the others go in all the same.
	pub(crate) fn take_device_rows(
		&mut self,
		rows: &[(&str, Vec<Vec<rusqlite::types::Value>>)],
	) -> Result<(), StoreError> {
		self.begin()?;
		for (table, rows) in rows {
			let Some(first) = rows.first() else {
				continue;
			};
			let marks = vec!["?"; first.len()].join(", ");
			let sql = format!("INSERT OR IGNORE INTO {table} VALUES ({marks})");
			for row in rows {
				self.savepoint()?;
				match self.write(&sql, rusqlite::params_from_iter(row.iter())) {
					Ok(_) => self.release()?,
					Err(_) => self.rollback_to_savepoint()?,
				}
			}
		}
		self.commit()
	}

	/// Takes in the rows of a table that a file of version 1 held as this one does, in the
	/// transaction that has begun ([`crate::version1`]).
	pub(crate) fn take_rows(
		&self,
		table: &str,
		rows: &[Vec<rusqlite::types::Value>],
	) -> Result<(), StoreError> {
		let Some(first) = rows.first() else {
			return Ok(());
		};
		let marks = vec!["?"; first.len()].join(", ");
		let sql = format!("INSERT INTO {table} VALUES ({marks})");
		for row in rows {
			self.write(&sql, rusqlite::params_from_iter(row.iter()))?;
		}
		Ok(())
	}

	/// The accepted changes whose digests a query finds, ordered by their IDs.
	fn ids(&self, sql: &str) -> Result<Vec<ChangeId>, StoreError> {
		let connection = self.connection();
		let mut query = connection
			.prepare_cached(sql)
			.map_err(|error| self.failed(error))?;
		let rows = query
			.query_map([], |row| row.get::<_, Vec<u8>>(0))
			.map_err(|error| self.failed(error))?;
		let mut ids = Vec::new();
		for row in rows {
			ids.push(self.noted(rows::change_id(&row.map_err(|error| self.failed(error))?))?);
		}
		ids.sort_unstable();
		Ok(ids)
	}

	/// The accepted changes whose IDs start with these bytes, ordered by their IDs.
	pub(crate) fn starting(&self, start: Start) -> Result<Vec<ChangeId>, StoreError> {
		let connection = self.connection();
		let mut query = connection
			.prepare_cached("SELECT id FROM changes WHERE substr(id, 1, 8) = ?1 ORDER BY id")
			.map_err(|error| self.failed(error))?;
		let rows = query
			.query_map([start.as_slice()], |row| row.get::<_, Vec<u8>>(0))
			.map_err(|error| self.failed(error))?;
		rows.map(|row| {
			let id = row.map_err(|error| self.failed(error))?;
			self.noted(rows::change_id(&id))
		})
		.collect()
	}

	/// The hashes that the table `purged` holds of a kind, in their order.
	fn purged_hashes(&self, kind: i64) -> Result<Vec<Hash>, StoreError> {
		let connection = self.connection();
		let mut query = connection
			.prepare_cached("SELECT id FROM purged WHERE kind = ?1 ORDER BY id")
			.map_err(|error| self.failed(error))?;
		let rows = query
			.query_map([kind], |row| row.get::<_, Vec<u8>>(0))
			.map_err(|error| self.failed(error))?;
		let mut hashes = Vec::new();
		for row in rows {
			hashes.push(self.noted(hash(&row.map_err(|error| self.failed(error))?))?);
		}
		Ok(hashes)
	}

	/// Whether a query with one parameter finds a row.
	pub(crate) fn exists(
		&self,
		sql: &str,
		parameter: impl rusqlite::ToSql,
	) -> Result<bool, StoreError> {
		self.connection()
			.prepare_cached(sql)
			.and_then(|mut statement| statement.exists([parameter]))
			.map_err(|error| self.failed(error))
	}

	/// The number of the row of a small table whose column holds `value`, or that of a new row,
	/// which `insert` writes.
	fn numbered(
		&self,
		find: &str,
		insert: &str,
		value: &[u8],
		parameters: impl rusqlite::Params,
	) -> Result<i64, StoreError> {
		let found: Option<i64> = self
			.connection()
			.prepare_cached(find)
			.and_then(|mut query| query.query_row([value], |row| row.get(0)).optional())
			.map_err(|error| self.failed(error))?;
		if let Some(found) = found {
			return Ok(found);
		}
		self.write(insert, parameters)?;
		Ok(self.connection().last_insert_rowid())
	}

	/// Keeps beside an accepted change the wrapped keys that its row does not hold, in place of
	/// those kept there before.
	fn keep_beside(&self, id: ChangeId, keys: &[WrappedChangeKey]) -> Result<(), StoreError> {
		let beside = if key_in_row(id, keys).is_some() {
			&[]
		} else {
			keys
		};
		self.replace_change_keys(&id.hash().to_multihash(), beside)
	}

	/// Notes that the row of the change with the number `n` changed, for a state file that
	/// covers it: not if this very transaction accepted it.
	fn note_later(&self, n: i64) -> Result<(), StoreError> {
		if self.first_new.get().is_none_or(|first| n < first) {
			self.write("INSERT INTO later (n) VALUES (?1)", [n])?;
		}
		Ok(())
	}

	/// The hash of the sealed payload in the row of the change with the number `n`, which its
	/// row is to hold in its place once the payload goes; or the one that it holds already.
	fn payload_hash_of(&self, n: i64) -> Result<Vec<u8>, StoreError> {
		let row = rows::at(&self.connection(), n)
			.map_err(|error| self.failed(error))?
			.ok_or_else(|| self.damaged("a stored change is gone"))?;
		let hash = row
			.payload()
			.and_then(|payload| row.payload_hash(payload.as_ref()));
		Ok(self.noted(hash)?.digest().to_vec())
	}

	/// What the header of the change with this number names its recipe by, if it has one, for
	/// the row to say once the recipe goes.
	fn recipe_name_of(&self, n: i64) -> Result<Option<Vec<u8>>, StoreError> {
		let row = rows::at(&self.connection(), n)
			.map_err(|error| self.failed(error))?
			.ok_or_else(|| self.damaged("a stored change is gone"))?;
		let name = row
			.recipe()
			.and_then(|recipe| row.recipe_name(recipe.as_ref()));
		Ok(self.noted(name)?.map(|name| name.as_bytes().to_vec()))
	}

	/// How many bytes the sealed recipe takes of the change with this number, if the file has
	/// one.
	pub(crate) fn recipe_len(&self, n: i64) -> Result<Option<u64>, StoreError> {
		self.connection()
			.prepare_cached("SELECT length(sealed) FROM recipes WHERE n = ?1 AND sealed != x''")
			.and_then(|mut query| query.query_row([n], |row| row.get::<_, i64>(0)).optional())
			.map(|length| length.map(i64::unsigned_abs))
			.map_err(|error| self.failed(error))
	}

	/// Whether the header of the change with this number names a recipe that did not go for good,
	/// whether or not this replica has it.
	pub(crate) fn is_recipe_elsewhere(&self, n: i64) -> Result<bool, StoreError> {
		self.connection()
			.prepare_cached(
				"SELECT IFNULL(
					(SELECT sealed != x'' FROM recipes WHERE n = ?1),
					recipe_hash IS NOT NULL
				) FROM changes WHERE n = ?1",
			)
			.and_then(|mut query| query.query_row([n], |row| row.get(0)).optional())
			.map(Option::unwrap_or_default)
			.map_err(|error| self.failed(error))
	}

	/// The number of the change accepted last, or 0 if there is none.
	pub(crate) fn last_change(&self) -> Result<i64, StoreError> {
		self.connection()
			.prepare_cached("SELECT IFNULL(MAX(n), 0) FROM changes")
			.and_then(|mut query| query.query_row([], |row| row.get(0)))
			.map_err(|error| self.failed(error))
	}

	/// The packs that the replica read back, held still or not, by the statements that refer to
	/// them, each with its sealed copy and whether the replica holds it, but those that nothing
	/// came back from.
	pub(crate) fn packs_read_back(&self) -> Result<Vec<(StatementId, Hash, bool)>, StoreError> {
		let connection = self.connection();
		let mut query = connection
			.prepare_cached(
				"SELECT statement, sealed, held FROM packs
				WHERE sealed IS NOT NULL AND versions != x''",
			)
			.map_err(|error| self.failed(error))?;
		let rows = query
			.query_map([], |row| {
				Ok((
					row.get::<_, Vec<u8>>(0)?,
					row.get::<_, Vec<u8>>(1)?,
					row.get::<_, bool>(2)?,
				))
			})
			.map_err(|error| self.failed(error))?;
		let mut packs = Vec::new();
		for row in rows {
			let (statement, sealed, held) = row.map_err(|error| self.failed(error))?;
			packs.push((
				self.noted(statement_id(&statement))?,
				self.noted(hash(&sealed))?,
				held,
			));
		}
		Ok(packs)
	}

	/// Whether the recipe of the change with this number went for good, so that this replica
	/// needs it from nobody.
	pub(crate) fn is_recipe_gone(&self, n: i64) -> Result<bool, StoreError> {
		self.connection()
			.prepare_cached("SELECT 1 FROM recipes WHERE n = ?1 AND sealed = x''")
			.and_then(|mut query| query.exists([n]))
			.map_err(|error| self.failed(error))
	}

	/// The changes whose recipes went for good.
	pub(crate) fn gone_recipes(&self) -> Result<Vec<ChangeId>, StoreError> {
		LogFile::ids(
			self,
			"SELECT id FROM changes WHERE n IN (SELECT n FROM recipes WHERE sealed = x'')",
		)
	}

	/// Writes the recipe of the change with this number.
	fn write_recipe(&self, n: i64, recipe: &SealedRecipe) -> Result<(), StoreError> {
		self.write(
			"INSERT OR REPLACE INTO recipes (n, sealed) VALUES (?1, ?2)",
			params![n, recipe.to_bytes()],
		)?;
		Ok(())
	}
}

/// The wrapped key that the row of a change holds, if that is all that the replica has of its
/// keys, as mostly; the others are stored beside it.
fn key_in_row(id: ChangeId, keys: &[WrappedChangeKey]) -> Option<&[u8]> {
	match keys {
		[key] => key.to_stored(id),
		_ => None,
	}
}

impl History for LogFile {
	type Error = StoreError;

	fn get(&self, id: ChangeId) -> Result<Option<Cow<'_, Accepted>>, StoreError> {
		let Some(row) = self.row_of(id)? else {
			return Ok(None);
		};
		let RowChange {
			change,
			payload,
			recipe,
		} = self.rows.change_in(&row)?;
		Ok(Some(Cow::Owned(Accepted {
			change,
			depth: u64::try_from(row.depth)
				.map_err(|_| self.damaged("a stored depth is negative"))?,
			payload,
			recipe,
			keys: self.rows.keys_in(id, &row)?,
			status: self.noted(status_from(row.status))?,
		})))
	}

	fn change(&self, id: ChangeId) -> Result<Option<Cow<'_, Change>>, StoreError> {
		self.row_of(id)?
			.map(|row| Ok(Cow::Owned(self.rows.change_in(&row)?.change)))
			.transpose()
	}

	fn builds_on(&self, later: ChangeId, earlier: ChangeId) -> Result<Option<bool>, StoreError> {
		let told = (|| {
			let Some(later) = lines::placed(&self.connection(), later)? else {
				return Ok(None);
			};
			let Some(earlier) = lines::placed(&self.connection(), earlier)? else {
				return Ok(None);
			};
			lines::follows(&self.connection(), later, earlier).map(Some)
		})();
		told.map_err(|error| self.failed(error))
	}

	fn next_of_author(
		&self,
		change: ChangeId,
		at_most: usize,
	) -> Result<Vec<ChangeId>, StoreError> {
		lines::next_of_author(&self.connection(), change, at_most)
			.map_err(|error| self.failed(error))?
			.iter()
			.map(|id| self.noted(rows::change_id(id)))
			.collect()
	}

	fn status(&self, id: ChangeId) -> Result<Option<Status>, StoreError> {
		let status: Option<i64> = self
			.connection()
			.prepare_cached(&format!("SELECT c.status FROM changes c WHERE {BY_ID}"))
			.and_then(|mut query| {
				query
					.query_row([id.hash().digest()], |row| row.get(0))
					.optional()
			})
			.map_err(|error| self.failed(error))?;
		status.map(status_from).transpose()
	}

	fn depth(&self, id: ChangeId) -> Result<Option<u64>, StoreError> {
		let depth: Option<i64> = self
			.connection()
			.prepare_cached(&format!("SELECT c.depth FROM changes c WHERE {BY_ID}"))
			.and_then(|mut statement| {
				statement
					.query_row([id.hash().digest()], |row| row.get(0))
					.optional()
			})
			.map_err(|error| self.failed(error))?;
		depth
			.map(|depth| {
				u64::try_from(depth).map_err(|_| self.damaged("a stored depth is negative"))
			})
			.transpose()
	}

	fn contains(&self, id: ChangeId) -> Result<bool, StoreError> {
		Ok(self.number_of(id)?.is_some())
	}

	fn ids(&self) -> Result<Vec<ChangeId>, StoreError> {
		LogFile::ids(self, "SELECT id FROM changes")
	}

	fn summaries(&self) -> Result<Vec<Summary>, StoreError> {
		// The changes whose recipes a pack stands for.
		let packed: HashSet<i64> = (self.pack_rows()?.into_iter())
			.flat_map(|row| row.changes)
			.collect();
		// The changes whose keys are not in their rows: few, or none.
		let mut beside = BTreeSet::new();
		{
			let connection = self.connection();
			let mut query = connection
				.prepare_cached("SELECT DISTINCT change FROM change_keys")
				.map_err(|error| self.failed(error))?;
			let rows = query
				.query_map([], |row| row.get::<_, Vec<u8>>(0))
				.map_err(|error| self.failed(error))?;
			for row in rows {
				beside.insert(self.noted(hash(&row.map_err(|error| self.failed(error))?))?);
			}
		}
		let connection = self.connection();
		let mut query = connection
			.prepare_cached(
				"SELECT id, millis, depth, payload IS NOT NULL, key IS NOT NULL, n,
					recipe_hash IS NULL OR status NOT IN (1, 2)
						OR EXISTS (SELECT 1 FROM recipes WHERE recipes.n = changes.n)
					FROM changes",
			)
			.map_err(|error| self.failed(error))?;
		let rows = query
			.query_map([], |row| {
				Ok((
					row.get::<_, Vec<u8>>(0)?,
					row.get::<_, i64>(1)?,
					row.get::<_, i64>(2)?,
					row.get::<_, bool>(3)?,
					row.get::<_, bool>(4)?,
					row.get::<_, i64>(5)?,
					row.get::<_, bool>(6)?,
				))
			})
			.map_err(|error| self.failed(error))?;
		let mut summaries = Vec::new();
		for row in rows {
			let (id, millis, depth, payload, key, n, recipe) =
				row.map_err(|error| self.failed(error))?;
			let number = |value: i64| {
				u64::try_from(value).map_err(|_| self.damaged("a stored change's numbers"))
			};
			let id = self.noted(rows::change_id(&id))?;
			summaries.push(Summary {
				id,
				millis: number(millis)?,
				depth: number(depth)?,
				complete: payload
					&& (recipe || packed.contains(&n))
					&& (key || beside.contains(id.hash())),
			});
		}
		summaries.sort_unstable_by_key(|summary| summary.id);
		Ok(summaries)
	}

	fn count(&self) -> Result<usize, StoreError> {
		let count: i64 = self
			.connection()
			.query_row("SELECT count(*) FROM changes", [], |row| row.get(0))
			.map_err(|error| self.failed(error))?;
		usize::try_from(count).map_err(|_| self.damaged("a count"))
	}

	fn heads(&self) -> Result<BTreeSet<ChangeId>, StoreError> {
		// A head whose row is gone is damage, which fails here rather than going unseen.
		Ok(LogFile::ids(
			self,
			"SELECT coalesce(c.id, x'') FROM heads h LEFT JOIN changes c ON c.n = h.n",
		)?
		.into_iter()
		.collect())
	}

	fn pending(&self) -> Result<Vec<ChangeId>, StoreError> {
		LogFile::ids(self, "SELECT id FROM changes WHERE status = 0")
	}

	fn governing(&self) -> Result<Vec<ChangeId>, StoreError> {
		LogFile::ids(self, "SELECT id FROM changes WHERE kind = 1")
	}

	fn set_aside(&self) -> Result<Vec<ChangeId>, StoreError> {
		LogFile::ids(self, "SELECT id FROM changes WHERE status = 3")
	}

	fn purging(&self) -> Result<Vec<ChangeId>, StoreError> {
		let connection = self.connection();
		let mut query = connection
			.prepare_cached("SELECT id, rest FROM changes WHERE status = 1 AND rest IS NOT NULL")
			.map_err(|error| self.failed(error))?;
		let rows = query
			.query_map([], |row| {
				Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?))
			})
			.map_err(|error| self.failed(error))?;
		let mut purging = Vec::new();
		for row in rows {
			let (id, rest) = row.map_err(|error| self.failed(error))?;
			let purges = ChangeParts::purges_in(&rest)
				.map_err(|error| self.damaged(format!("a stored change: {error}")))?;
			if !purges.changes.is_empty() {
				purging.push(self.noted(rows::change_id(&id))?);
			}
		}
		purging.sort_unstable();
		Ok(purging)
	}

	fn holders(&self, statement: StatementId) -> Result<Vec<ChangeId>, StoreError> {
		let holders: Vec<Vec<u8>> = self
			.connection()
			.prepare_cached(
				"SELECT coalesce(c.id, x'') FROM holders h LEFT JOIN changes c ON c.n = h.n
					WHERE h.statement = ?1",
			)
			.and_then(|mut query| {
				query
					.query_map([statement.as_bytes().as_slice()], |row| row.get(0))?
					.collect()
			})
			.map_err(|error| self.failed(error))?;
		let mut changes = Vec::new();
		for holder in holders {
			changes.push(self.noted(rows::change_id(&holder))?);
		}
		changes.sort_unstable();
		Ok(changes)
	}

	fn sealed(&self) -> Result<Vec<StatementId>, StoreError> {
		let connection = self.connection();
		let mut query = connection
			.prepare_cached("SELECT DISTINCT statement FROM holders ORDER BY statement")
			.map_err(|error| self.failed(error))?;
		let rows = query
			.query_map([], |row| row.get::<_, Vec<u8>>(0))
			.map_err(|error| self.failed(error))?;
		let mut sealed = Vec::new();
		for row in rows {
			sealed.push(self.noted(statement_id(&row.map_err(|error| self.failed(error))?))?);
		}
		Ok(sealed)
	}

	fn purged_changes(&self) -> Result<Vec<ChangeId>, StoreError> {
		Ok(self
			.purged_hashes(PURGED_CHANGE)?
			.into_iter()
			.map(ChangeId::from_hash)
			.collect())
	}

	fn is_change_purged(&self, id: ChangeId) -> Result<bool, StoreError> {
		self.exists(
			&format!("SELECT 1 FROM purged WHERE kind = {PURGED_CHANGE} AND id = ?1"),
			id.hash().to_multihash(),
		)
	}

	fn is_statement_purged(&self, statement: StatementId) -> Result<bool, StoreError> {
		self.exists(
			&format!("SELECT 1 FROM purged WHERE kind = {PURGED_STATEMENT} AND id = ?1"),
			statement.as_bytes().as_slice(),
		)
	}

	fn purged_statements(&self) -> Result<Vec<StatementId>, StoreError> {
		let connection = self.connection();
		let mut query = connection
			.prepare_cached("SELECT id FROM purged WHERE kind = ?1 ORDER BY id")
			.map_err(|error| self.failed(error))?;
		let rows = query
			.query_map([PURGED_STATEMENT], |row| row.get::<_, Vec<u8>>(0))
			.map_err(|error| self.failed(error))?;
		let mut statements = Vec::new();
		for row in rows {
			statements.push(self.noted(statement_id(&row.map_err(|error| self.failed(error))?))?);
		}
		Ok(statements)
	}

	fn purged_blobs(&self) -> Result<Vec<Hash>, StoreError> {
		self.purged_hashes(PURGED_BLOB)
	}

	fn blob_keys(&self, sealed: &Hash) -> Result<Vec<WrappedBlobKey>, StoreError> {
		self.keys_of_blob(sealed)
	}

	fn has_blob_key(&self, sealed: &Hash) -> Result<bool, StoreError> {
		self.has_key_of_blob(sealed)
	}

	fn blob_keys_are(
		&self,
		sealed: &Hash,
		keys: &[(WrappedBlobKey, Says)],
	) -> Result<bool, StoreError> {
		self.keys_of_blob_are(sealed, keys)
	}

	fn record_keys(&self, statement: StatementId) -> Result<Vec<WrappedKey>, StoreError> {
		let found = self.record_keys_in(
			"SELECT statement, wrapped_key FROM wrapped_keys WHERE statement = ?1",
			params![statement.as_bytes().as_slice()],
		)?;
		Ok(found.into_iter().map(|(_, key)| key).collect())
	}

	fn all_record_keys(&self) -> Result<Vec<(StatementId, WrappedKey)>, StoreError> {
		self.record_keys_in(
			"SELECT statement, wrapped_key FROM wrapped_keys ORDER BY statement",
			[],
		)
	}

	fn set_record_keys(
		&mut self,
		statement: StatementId,
		keys: &[WrappedKey],
	) -> Result<(), StoreError> {
		let statement = statement.as_bytes().as_slice();
		self.write(
			"DELETE FROM wrapped_keys WHERE statement = ?1",
			params![statement],
		)?;
		for wrapped in keys {
			self.write(
				"INSERT INTO wrapped_keys (statement, wrapped_key) VALUES (?1, ?2)",
				params![statement, cbor::to_vec(wrapped)],
			)?;
		}
		Ok(())
	}

	fn blobs_claimed(&self, claim: Claim) -> Result<Vec<Hash>, StoreError> {
		self.blobs_with_claim(claim)
	}

	fn keys_claimed(&self, claim: Claim) -> Result<Vec<(Hash, Vec<WrappedBlobKey>)>, StoreError> {
		self.keys_with_claim(claim)
	}

	fn blobs_claimed_alike(&self) -> Result<Vec<Hash>, StoreError> {
		self.blobs_with_a_claim_shared()
	}

	fn keyed_blobs(&self) -> Result<Vec<Hash>, StoreError> {
		self.blobs_with_keys()
	}

	fn all_blob_keys(&self) -> Result<Vec<(Hash, WrappedBlobKey)>, StoreError> {
		self.keys_of_blobs()
	}

	fn is_blob_purged(&self, sealed: &Hash) -> Result<bool, StoreError> {
		self.exists(
			&format!("SELECT 1 FROM purged WHERE kind = {PURGED_BLOB} AND id = ?1"),
			sealed.to_multihash(),
		)
	}

	fn add(&mut self, accepted: &Accepted) -> Result<(), StoreError> {
		let change = &accepted.change;
		let id = change.id();
		let parts = change.to_parts();
		let mut parents = Vec::new();
		for parent in change.parents() {
			let placed =
				lines::placed(&self.connection(), *parent).map_err(|error| self.failed(error))?;
			parents.push(placed.ok_or_else(|| self.damaged("a parent of a change is missing"))?);
		}
		let author = change.author();
		let author = self.numbered(
			"SELECT a FROM authors WHERE key = ?1",
			"INSERT INTO authors (id, key) VALUES (?1, ?2)",
			&parts.author,
			params![author.as_bytes().as_slice(), parts.author],
		)?;
		let epoch = cbor::to_vec(&parts.epoch);
		let epoch = self.numbered(
			"SELECT e FROM epochs WHERE epoch = ?1",
			"INSERT INTO epochs (epoch) VALUES (?1)",
			&epoch,
			[&epoch],
		)?;
		let joined = lines::join(&self.connection(), author, &parents)
			.map_err(|error| self.failed(error))?;
		let n = self.last_number("changes")? + 1;
		let mut numbers: Vec<i64> = parents.iter().map(|parent| parent.n).collect();
		numbers.sort_unstable();
		// The log keeps no payload that is not the change's.
		let payload = accepted.payload.as_ref().map(SealedPayload::to_bytes);
		let payload_hash = payload.is_none().then(|| parts.payload_hash.digest());
		let recipe_hash = (parts.recipe.as_ref())
			.filter(|_| accepted.recipe.is_none())
			.map(|name| name.as_bytes().as_slice());
		self.write(
			"INSERT INTO changes (n, id, line, epoch, parents, millis, counter, depth, status, kind,
					signature, tag, rest, payload_hash, key_hash, key, payload, recipe_hash)
				VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17,
					?18)",
			params![
				n,
				id.hash().digest(),
				joined.line,
				epoch,
				rows::parents_column(n, &numbers),
				parts.timestamp.millis().cast_signed(),
				parts.timestamp.counter(),
				i64::try_from(accepted.depth).unwrap_or(i64::MAX),
				status_to(accepted.status),
				kind_to(parts.kind),
				parts.signature,
				self.rows.tags.short_tag(&cbor::to_vec(change)).as_slice(),
				parts.rest,
				payload_hash,
				parts.key_hash.digest(),
				key_in_row(id, &accepted.keys),
				payload,
				recipe_hash,
			],
		)?;
		if let Some(recipe) = &accepted.recipe {
			self.write_recipe(n, recipe)?;
		}
		if accepted.status == Status::SetAside {
			self.aside.take();
		}
		if self.first_new.get().is_none_or(|first| n < first) {
			self.first_new.set(Some(n));
		}
		lines::note_seen(&self.connection(), n, &joined).map_err(|error| self.failed(error))?;
		for parent in numbers {
			self.write("DELETE FROM heads WHERE n = ?1", [parent])?;
		}
		self.write("INSERT INTO heads (n) VALUES (?1)", [n])?;
		for statement in change.sealed().keys() {
			self.write(HOLDS, params![statement.as_bytes().as_slice(), n])?;
		}
		// It waits no longer, if it did.
		let encoded = id.hash().to_multihash();
		self.write("DELETE FROM waiting WHERE id = ?1", [&encoded])?;
		self.keep_beside(id, &accepted.keys)
	}

	fn update(
		&mut self,
		id: ChangeId,
		payload: Option<&SealedPayload>,
		keys: &[WrappedChangeKey],
		status: Status,
	) -> Result<(), StoreError> {
		let Some(n) = self.number_of(id)? else {
			return Ok(());
		};
		if status == Status::SetAside || History::status(self, id)? == Some(Status::SetAside) {
			self.aside.take();
		}
		let payload_hash = match payload {
			Some(_) => None,
			None => Some(self.payload_hash_of(n)?),
		};
		self.write(
			"UPDATE changes SET payload = ?2, payload_hash = ?3, key = ?4, status = ?5
				WHERE n = ?1",
			params![
				n,
				payload.map(SealedPayload::to_bytes),
				payload_hash,
				key_in_row(id, keys),
				status_to(status)
			],
		)?;
		self.keep_beside(id, keys)?;
		self.note_later(n)
	}

	fn keep_recipe(&mut self, id: ChangeId, recipe: &SealedRecipe) -> Result<(), StoreError> {
		let Some(n) = self.number_of(id)? else {
			return Ok(());
		};
		// One that went for good never comes back.
		if self.is_recipe_gone(n)? {
			return Ok(());
		}
		self.write_recipe(n, recipe)?;
		self.write("UPDATE changes SET recipe_hash = NULL WHERE n = ?1", [n])?;
		self.note_later(n)
	}

	fn purge_change(&mut self, id: ChangeId) -> Result<(), StoreError> {
		self.write(
			"INSERT OR IGNORE INTO purged (kind, id) VALUES (?1, ?2)",
			params![PURGED_CHANGE, id.hash().to_multihash()],
		)?;
		let Some(n) = self.number_of(id)? else {
			return Ok(());
		};
		self.rows.forget();
		if History::status(self, id)? == Some(Status::SetAside) {
			self.aside.take();
		}
		self.write(
			"UPDATE changes SET payload = NULL, payload_hash = ?2, recipe_hash = ?3, key = NULL,
				status = CASE status WHEN 3 THEN 3 ELSE 2 END WHERE n = ?1",
			params![n, self.payload_hash_of(n)?, self.recipe_name_of(n)?],
		)?;
		self.write("DELETE FROM recipes WHERE n = ?1", [n])?;
		self.keep_beside(id, &[])?;
		self.unsettle_packs()?;
		self.note_later(n)
	}

	fn purge_statement(&mut self, statement: StatementId) -> Result<(), StoreError> {
		self.write(
			"INSERT OR IGNORE INTO purged (kind, id) VALUES (?1, ?2)",
			params![PURGED_STATEMENT, statement.as_bytes().as_slice()],
		)?;
		self.unsettle_packs()
	}

	fn set_blob_keys(
		&mut self,
		sealed: Hash,
		keys: &[(WrappedBlobKey, Says)],
	) -> Result<(), StoreError> {
		self.set_keys_of_blob(sealed, keys)
	}

	fn purge_blob(&mut self, sealed: Hash) -> Result<(), StoreError> {
		self.write(
			"INSERT OR IGNORE INTO purged (kind, id) VALUES (?1, ?2)",
			params![PURGED_BLOB, sealed.to_multihash()],
		)?;
		Ok(())
	}

	fn unpurge_change(&mut self, id: ChangeId) -> Result<(), StoreError> {
		self.write(
			"DELETE FROM purged WHERE kind = ?1 AND id = ?2",
			params![PURGED_CHANGE, id.hash().to_multihash()],
		)?;
		let Some(n) = self.number_of(id)? else {
			return Ok(());
		};
		self.write(
			"UPDATE changes SET status = 0 WHERE n = ?1 AND status = 2",
			[n],
		)?;
		self.note_later(n)
	}

	fn unpurge_statement(&mut self, statement: StatementId) -> Result<(), StoreError> {
		self.write(
			"DELETE FROM purged WHERE kind = ?1 AND id = ?2",
			params![PURGED_STATEMENT, statement.as_bytes().as_slice()],
		)?;
		Ok(())
	}

	fn unpurge_blob(&mut self, sealed: Hash) -> Result<(), StoreError> {
		self.write(
			"DELETE FROM purged WHERE kind = ?1 AND id = ?2",
			params![PURGED_BLOB, sealed.to_multihash()],
		)?;
		Ok(())
	}

	fn clear(&mut self) -> Result<(), StoreError> {
		// The file is the history: what it holds stays.
		Ok(())
	}
}

/// A change's kind, as its column holds it.
const fn kind_to(kind: Kind) -> i64 {
	match kind {
		Kind::Ordinary => 0,
		Kind::Governing => 1,
	}
}

/// A sealed payload from its column.
pub(crate) fn payload_from(payload: Option<Vec<u8>>) -> Result<Option<SealedPayload>, StoreError> {
	payload
		.map(|payload| cbor::from_slice(&payload))
		.transpose()
		.map_err(|error| StoreError::Damaged(format!("a stored payload: {error}")))
}

/// A sealed recipe from its column.
pub(crate) fn recipe_from(recipe: Option<Vec<u8>>) -> Result<Option<SealedRecipe>, StoreError> {
	recipe
		.map(|recipe| cbor::from_slice(&recipe))
		.transpose()
		.map_err(|error| StoreError::Damaged(format!("a stored recipe: {error}")))
}

/// Checks that a change that the replica stored, whose encoding is `encoded`, has the tag it was
/// stored with, with `tags`, the key that tags the changes that the replica stores.
pub(crate) fn check_change(tags: &Key, encoded: &[u8], tag: &[u8]) -> Result<(), StoreError> {
	if tags.verify_short_tag(encoded, tag) {
		Ok(())
	} else {
		Err(StoreError::Damaged(
			"a stored change was not stored by this device".to_owned(),
		))
	}
}

/// Reads a change that waits for its parents from its row, checked against its tag and its ID.
fn decode_waiting(tags: &Key, id: &[u8], encoded: &[u8], tag: &[u8]) -> Result<Change, StoreError> {
	check_change(tags, encoded, tag)?;
	let change: Change = cbor::from_slice(encoded)
		.map_err(|error| StoreError::Damaged(format!("a stored change: {error}")))?;
	if change.id().hash().to_multihash() != id {
		return Err(StoreError::Damaged(
			"a stored change does not have its ID".to_owned(),
		));
	}
	Ok(change)
}

/// What damage an error tells of, without the words that say it is damage, for a list of
/// what the check of a log file found wrong.
fn damage_text(error: StoreError) -> String {
	match error {
		StoreError::Damaged(what) => what,
		error => error.to_string(),
	}
}

/// Of these sealed blobs, those that the log file `log`, of another space of the replica,
/// holds a wrapped key for now, read through a connection of its own that only reads.
pub(crate) fn blob_keys_in(log: &Path, sealed: &[Hash]) -> rusqlite::Result<Vec<Hash>> {
	let connection = Connection::open_with_flags(
		log,
		rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
	)?;
	connection.busy_timeout(BUSY_TIMEOUT)?;
	prepare_once(&connection)?;
	let mut query =
		connection.prepare(&format!("SELECT 1 FROM blob_keys WHERE {OF_BLOB} LIMIT 1"))?;
	let mut found = Vec::new();
	for sealed in sealed {
		let row: Option<i64> = query
			.query_row(params![sealed.to_multihash()], |row| row.get(0))
			.optional()?;
		if row.is_some() {
			found.push(*sealed);
		}
	}
	Ok(found)
}

/// Of these sealed blobs, those whose keys the log file at `log` keeps apart, as a purge
/// destroyed them while its replica waits.
pub(crate) fn kept_blobs_in(log: &Path, sealed: &[Hash]) -> rusqlite::Result<Vec<Hash>> {
	let connection = Connection::open_with_flags(
		log,
		rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
	)?;
	connection.busy_timeout(BUSY_TIMEOUT)?;
	let exists: bool = connection
		.prepare("SELECT 1 FROM sqlite_schema WHERE name = 'kept'")?
		.exists([])?;
	if !exists {
		return Ok(Vec::new());
	}
	let mut query = connection.prepare("SELECT 1 FROM kept WHERE kind = 2 AND id = ?1")?;
	let mut found = Vec::new();
	for sealed in sealed {
		if query.exists(params![sealed.to_multihash()])? {
			found.push(*sealed);
		}
	}
	Ok(found)
}

/// A statement's ID from its 16 bytes.
pub(crate) fn statement_id(bytes: &[u8]) -> Result<StatementId, StoreError> {
	let bytes: [u8; 16] = bytes.try_into().map_err(|_| {
		StoreError::Damaged("a stored statement ID has the wrong length".to_owned())
	})?;
	Ok(StatementId::from_bytes(bytes))
}

/// Statements' IDs one after another, as a row holds several.
fn joined(statements: &BTreeSet<StatementId>) -> Vec<u8> {
	(statements.iter())
		.flat_map(|statement| *statement.as_bytes())
		.collect()
}

/// The statements' IDs that a row holds one after another.
fn parted(bytes: &[u8]) -> Result<BTreeSet<StatementId>, StoreError> {
	bytes.chunks(16).map(statement_id).collect()
}

/// A hash from its bytes, a multihash.
pub(crate) fn hash(bytes: &[u8]) -> Result<Hash, StoreError> {
	Hash::from_multihash(bytes)
		.map_err(|error| StoreError::Damaged(format!("a stored hash: {error}")))
}

/// What became of a payload, as its column holds it.
const fn status_to(status: Status) -> i64 {
	match status {
		Status::Pending => 0,
		Status::Applied => 1,
		Status::Ignored => 2,
		Status::SetAside => 3,
	}
}

pub(crate) fn status_from(status: i64) -> Result<Status, StoreError> {
	match status {
		0 => Ok(Status::Pending),
		1 => Ok(Status::Applied),
		2 => Ok(Status::Ignored),
		3 => Ok(Status::SetAside),
		_ => Err(StoreError::Damaged("a stored status".to_owned())),
	}
}

/// Checks that the file is a log file of this version, or makes an empty file one. Writes
/// nothing to a file that is neither.
fn initialize(connection: &mut Connection) -> Result<(), StoreError> {
	let transaction = connection
		.transaction_with_behavior(TransactionBehavior::Immediate)
		.map_err(database)?;
	let application_id: i64 = transaction
		.query_row("PRAGMA application_id", [], |row| row.get(0))
		.map_err(database)?;
	let version: i64 = transaction
		.query_row("PRAGMA user_version", [], |row| row.get(0))
		.map_err(database)?;
	match (application_id, version) {
		(APPLICATION_ID, VERSION) => transaction.execute_batch(RULES_TABLE).map_err(database)?,
		(0, 0) => {
			let objects: i64 = transaction
				.query_row("SELECT count(*) FROM sqlite_schema", [], |row| row.get(0))
				.map_err(database)?;
			if objects > 0 {
				return Err(StoreError::NotALog);
			}
			transaction
				.execute_batch(&format!(
					"PRAGMA application_id = {APPLICATION_ID}; PRAGMA user_version = {VERSION}; {TABLES} {HOLDERS}; {RULES_TABLE}; INSERT INTO rules (only, version) VALUES (0, {RULES}); {TABLE} {LATER_FROM}"
				))
				.map_err(database)?;
		}
		// Only a newer program reads it, and nothing is written to it.
		(APPLICATION_ID, version) if version > VERSION => return Err(StoreError::Newer),
		// A program that has the space alone writes it anew first ([`crate::version1`]).
		(APPLICATION_ID, VERSION_1) => return Err(StoreError::InUse),
		_ => return Err(StoreError::NotALog),
	}
	transaction.commit().map_err(database)
}

/// Has every commit and checkpoint reach the disk before it returns: full synchronization,
/// and on Apple's systems, where a plain sync leaves data in the drive's cache, `F_FULLFSYNC`.
pub(crate) fn synchronize_fully(connection: &Connection) -> rusqlite::Result<()> {
	for (pragma, value) in [
		("synchronous", "FULL"),
		("fullfsync", "ON"),
		("checkpoint_fullfsync", "ON"),
	] {
		connection.pragma_update(None, pragma, value)?;
	}
	Ok(())
}

/// How many prepared statements a connection keeps to run them again. rusqlite keeps 16, and
/// drops the one that ran longest ago, so of a few more that run in turn it keeps none. Each
/// change runs some 20 on the log file and up to 60 on the state file, some of them in a form
/// for each number of fields asked for. With 16 kept, SQLite prepared most of them anew for
/// each change, which took half of an import's time on the log file and a fifth on the state
/// file. Statements are prepared only when they are run, so room left unused costs nothing.
const STATEMENTS_KEPT: usize = 128;

/// Has SQLite prepare each statement of a connection once, however often it runs, and whatever
/// values are bound to it.
///
/// The latter is its query planner stability guarantee. Without it, SQLite 3.54 prepares a
/// statement again whenever a number compared with a column changes between 0 or 1 and any
/// other, which made the state file's reads eight times slower; no statement of NibKeep needs a
/// plan made for its values.
pub(crate) fn prepare_once(connection: &Connection) -> rusqlite::Result<()> {
	connection.set_prepared_statement_cache_capacity(STATEMENTS_KEPT);
	connection
		.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_QPSG, true)
		.map(|_| ())
}

/// Runs a statement that returns nothing, such as one that begins or ends a transaction or a
/// savepoint, prepared once for all the times it runs.
pub(crate) fn run(connection: &Connection, sql: &str) -> rusqlite::Result<()> {
	connection.prepare_cached(sql)?.execute([]).map(drop)
}

/// Turns a database error into a store error: a file that is not a database is not a log.
/// SQLite's count of the changes that other connections, of this program or another,
/// committed to a database since this connection opened it: when it moves, another wrote.
pub(crate) fn data_version(connection: &Connection) -> rusqlite::Result<i64> {
	connection.query_row("PRAGMA data_version", [], |row| row.get(0))
}

pub(crate) fn database(error: rusqlite::Error) -> StoreError {
	match error.sqlite_error_code() {
		Some(ErrorCode::NotADatabase) => StoreError::NotALog,
		_ => StoreError::Database(error),
	}
}
