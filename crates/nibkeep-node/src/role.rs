//! The sync role ([technical design](https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#105-the-sync-role)): one program
//! on each replica syncs it for all, the one that holds the lock on `sync.lock` in the
//! replica's folder. The holder runs the replica's endpoint, answers the replicas that
//! connect, and connects to them as changes come and replicas appear. The others ask it
//! through `sync.sqlite`, an encrypted database beside it, where it records what it does.
//! A program that pairs borrows the network, by locking `sync.lent`.

mod answers;
mod releases;

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions, TryLockError};
use std::net::SocketAddr;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};

use nibkeep_base::{ChangeId, EntityId, Hash, MailboxId, SpaceId};
use nibkeep_crypto::KeyId;
use nibkeep_crypto::rand_core::CryptoRng;
use nibkeep_log::Parcel;
use nibkeep_net::{Connection, NetError, Network, Options, Protocol, RelayAway, RelayState};
use nibkeep_store::{Counts, EncryptedDatabase, LockFile, RepairedBlobs};
use nibkeep_sync::{PackItem, PackReader, Reason, SyncError, pack_item};
use rusqlite::{OptionalExtension, params};

use answers::Answers;
pub(crate) use releases::{Judged, PackThere};

use crate::library::accounts::DiskMarks;
use crate::library::backups::{Backup, BackupUpdate};
use crate::library::callers::{Caller, Callers};
use crate::library::checking::{CheckRun, Pace, Part, Round};
use crate::library::packs::PacksTended;
use crate::library::repair::Repair;
use crate::live_places::{LivePass, PassesDue, WatchedPlaces};
use crate::locks::take_alone;
use crate::mailboxes::{MailboxNotices, MailboxSyncedWith, sync_mailboxes_in};
use crate::network::{
	Answered, RemovalPass, SyncedWith, answer_connection, remove_unkept, retry_in_use,
	sync_with_found,
};
use crate::{Closed, GitReader, Library, Needs, NodeError, Thumbnailer, ThumbnailsMade};

/// The file whose lock is the sync role.
const ROLE: &str = "sync.lock";

/// The file that a program locks while it borrows the network to pair.
const LENT: &str = "sync.lent";

/// The database through which programs ask the holder, and read what it did.
const RECORDS: &str = "sync.sqlite";

/// The context of the key of the records, derived from the replica's storage key.
const RECORDS_CONTEXT: &str = "nibkeep 2026-10 sync records";

/// How long a step of the holder waits for a connection, between looking at the rest.
const STEP: Duration = Duration::from_millis(250);

/// How long a program waits to open the library, for a program that has it to itself.
const OPEN_WAIT: Duration = Duration::from_secs(10);

/// How long a program that borrows the network tries to lock `sync.lent`, which the holder
/// looks at for a moment now and then, before it takes it that another borrows it.
const LENT_TRY: Duration = Duration::from_secs(2);

/// How soon a pass of removals that had room for no more is followed by another.
const REMOVE_SOON: Duration = Duration::from_secs(10);

/// How often the holder connects to a replica that states addresses and that it does not
/// find on the network, unless it synced with it meanwhile.
const ADDRESS_EVERY: Duration = Duration::from_mins(5);

/// How long the holder's endpoint may be away from its relay, from when it takes it or loses
/// it, before the holder tells so.
const RELAY_PATIENCE: Duration = Duration::from_secs(30);

/// How long a program that borrows the network waits for the holder to stop its endpoint,
/// once the syncs under way end.
const LEND_WAIT: Duration = Duration::from_mins(1);

/// How many files the syncs that the holders in the process answer hold open, by estimate.
static ANSWER_FILES: Mutex<usize> = Mutex::new(0);

/// How many files a library opened to answer a sync holds open, about, with `spaces` spaces:
/// each space's log and state databases, their journals, its lock and its gate; and the
/// library's own.
const fn answer_files(spaces: usize) -> usize {
	6 * spaces + 8
}

/// How many files the syncs answered in the process may hold open at once: half of what
/// the process may open, as the system says, which leaves the rest to the holder's own
/// work and the program's; no limit where the system says none.
fn files_for_answers() -> Option<usize> {
	#[cfg(unix)]
	return rustix::process::getrlimit(rustix::process::Resource::Nofile)
		.current
		.and_then(|most| usize::try_from(most).ok())
		.map(|most| most / 2);
	#[cfg(not(unix))]
	return None;
}

/// The files that a sync answered holds open, by estimate, counted until it ends.
struct FilesTaken(usize);

impl FilesTaken {
	/// Takes `files` for a sync to answer, if the process has as many to spare, or if no
	/// other sync answered holds any: so one sync is always answered.
	fn take(files: usize) -> Option<Self> {
		let Some(most) = files_for_answers() else {
			return Some(Self(0));
		};
		let mut taken = ANSWER_FILES.lock().unwrap_or_else(PoisonError::into_inner);
		if *taken > 0 && *taken + files > most {
			return None;
		}
		*taken += files;
		Some(Self(files))
	}
}

impl Drop for FilesTaken {
	fn drop(&mut self) {
		*ANSWER_FILES.lock().unwrap_or_else(PoisonError::into_inner) -= self.0;
	}
}

/// The sync role of a replica, held: the lock on its `sync.lock`, which the system lets go
/// of when the program ends, even by a crash.
#[derive(Debug)]
pub struct Role {
	_lock: LockFile,
}

fn open_lock(path: &Path) -> Result<LockFile, NodeError> {
	OpenOptions::new()
		.read(true)
		.write(true)
		.create(true)
		.truncate(false)
		.open(path)
		.map(LockFile::new)
		.map_err(NodeError::file(path))
}

/// Takes the lock on a file alone, unless another holds it: whether it did.
fn try_alone(file: &File, path: &Path) -> Result<bool, NodeError> {
	match file.try_lock() {
		Ok(()) => Ok(true),
		Err(TryLockError::WouldBlock) => Ok(false),
		Err(TryLockError::Error(error)) => Err(NodeError::file(path)(error)),
	}
}

impl Role {
	/// Takes the sync role of a closed library's replica, unless another program, or
	/// another part of this one, holds it.
	///
	/// # Errors
	///
	/// Returns an error if the lock's file cannot be opened or locked.
	pub fn take(closed: &Closed) -> Result<Option<Self>, NodeError> {
		Self::take_at(closed.directory())
	}

	/// Takes the sync role of the replica in `directory`, as [`Role::take`] does.
	fn take_at(directory: &Path) -> Result<Option<Self>, NodeError> {
		let path = directory.join(ROLE);
		let file = open_lock(&path)?;
		// Another may hold it for a moment only to see whether a program holds the role.
		let taken = take_alone(&file).map_err(NodeError::file(&path))?;
		Ok(taken.then_some(Self { _lock: file }))
	}

	/// Whether a program holds the sync role of the replica in `directory`: its lock, taken
	/// for a moment, tells.
	fn held_at(directory: &Path) -> Result<bool, NodeError> {
		let path = directory.join(ROLE);
		let file = open_lock(&path)?;
		Ok(!try_alone(&file, &path)?)
	}

	/// Waits for the sync role, taking it as soon as the program that holds it lets go, or
	/// ends, until `stop` is set.
	///
	/// # Errors
	///
	/// Returns an error if the lock's file cannot be opened or locked.
	pub fn wait(closed: &Closed, stop: &AtomicBool) -> Result<Option<Self>, NodeError> {
		loop {
			if let Some(role) = Self::take(closed)? {
				return Ok(Some(role));
			}
			if stop.load(Ordering::SeqCst) {
				return Ok(None);
			}
			std::thread::sleep(STEP);
		}
	}
}

/// What the holder of the sync role records of itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HolderRecord {
	/// The program that holds the role, as it names itself.
	pub program: String,
	/// The UDP port its endpoint takes connections on, or `None` while it runs none, as
	/// while another program borrows the network to pair.
	pub port: Option<u16>,
	/// Since when it holds the role.
	pub since: u64,
}

/// What the replica records of its last sync with a mailbox, or try.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MailboxSyncRecord {
	/// When it last synced, or tried to.
	pub synced: u64,
	/// How many changes the replica kept as that sync began.
	pub kept: usize,
	/// How many changes that sync brought here.
	pub received: usize,
	/// How many it sent there.
	pub sent: usize,
	/// Why it failed, if it did.
	pub error: Option<String>,
	/// The IDs of the recovery keys of the person's codes that bring the library back from
	/// the mailbox, as it last said to this replica; `None` where it never did, as it tells
	/// its owner devices alone.
	pub recovery: Option<Vec<KeyId>>,
	/// What that sync told the person.
	pub notices: MailboxNotices,
}

/// What the holder of the sync role records of another replica.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReplicaRecord {
	/// Whether it is on the network now.
	pub present: bool,
	/// When it was last seen on the network.
	pub seen: Option<u64>,
	/// When it last synced, or tried to.
	pub synced: Option<u64>,
	/// How many changes that sync brought here.
	pub received: usize,
	/// How many it sent there.
	pub sent: usize,
	/// Why it failed, if it did.
	pub error: Option<String>,
}

/// The records of the sync role, in `sync.sqlite` beside its lock, encrypted under a key of
/// the replica's: who holds the role, what other programs ask it, and what it did.
pub struct Records {
	database: EncryptedDatabase,
	/// The replica's folder, where the role's lock is.
	directory: PathBuf,
}

const TABLES: &str = "
CREATE TABLE IF NOT EXISTS holder (
	one INTEGER PRIMARY KEY CHECK (one = 1),
	program TEXT NOT NULL,
	port INTEGER,
	since INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS asks (
	n INTEGER PRIMARY KEY,
	replica BLOB,
	asked INTEGER NOT NULL,
	done INTEGER
);
CREATE TABLE IF NOT EXISTS replicas (
	replica BLOB PRIMARY KEY,
	present INTEGER NOT NULL DEFAULT 0,
	seen INTEGER,
	synced INTEGER,
	received INTEGER NOT NULL DEFAULT 0,
	sent INTEGER NOT NULL DEFAULT 0,
	error TEXT
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS checking (
	one INTEGER PRIMARY KEY CHECK (one = 1),
	began INTEGER NOT NULL,
	blobs_total INTEGER NOT NULL,
	blobs_read INTEGER NOT NULL,
	blobs_after BLOB,
	blobs_done INTEGER NOT NULL,
	plain_total INTEGER NOT NULL,
	plain_read INTEGER NOT NULL,
	plain_after BLOB,
	plain_done INTEGER NOT NULL,
	last INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS holds (
	sealed BLOB PRIMARY KEY,
	until INTEGER NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS removing (
	sealed BLOB PRIMARY KEY,
	until INTEGER NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS unkept (
	sealed BLOB PRIMARY KEY,
	since INTEGER NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS marks (
	space BLOB NOT NULL,
	disk BLOB NOT NULL,
	archive INTEGER,
	away INTEGER,
	PRIMARY KEY (space, disk)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS needs (
	space BLOB NOT NULL,
	kind INTEGER NOT NULL,
	what BLOB NOT NULL,
	needs BLOB,
	before BLOB,
	until INTEGER,
	PRIMARY KEY (space, kind, what)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS packing (
	file BLOB PRIMARY KEY,
	since INTEGER,
	versions INTEGER,
	packs INTEGER,
	until INTEGER
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS backups (
	backup BLOB PRIMARY KEY,
	folder TEXT NOT NULL,
	updated INTEGER,
	kept INTEGER
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS mailboxes (
	mailbox BLOB PRIMARY KEY,
	synced INTEGER NOT NULL,
	kept INTEGER NOT NULL DEFAULT 0,
	received INTEGER NOT NULL DEFAULT 0,
	sent INTEGER NOT NULL DEFAULT 0,
	error TEXT,
	recovery BLOB,
	notices TEXT
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS ordered (
	mailbox BLOB NOT NULL,
	log BLOB NOT NULL,
	change BLOB NOT NULL,
	PRIMARY KEY (mailbox, log, change)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS packs_there (
	mailbox BLOB NOT NULL,
	log BLOB NOT NULL,
	statement BLOB NOT NULL,
	sealed BLOB NOT NULL,
	versions INTEGER NOT NULL,
	PRIMARY KEY (mailbox, log, statement)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS released (
	mailbox BLOB NOT NULL,
	log BLOB NOT NULL,
	named BLOB NOT NULL,
	again INTEGER NOT NULL,
	PRIMARY KEY (mailbox, log, named)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS judged (
	mailbox BLOB NOT NULL,
	number INTEGER NOT NULL,
	progress INTEGER NOT NULL,
	at INTEGER NOT NULL,
	PRIMARY KEY (mailbox, number)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS held_back (
	space BLOB NOT NULL,
	change BLOB NOT NULL,
	item BLOB NOT NULL,
	PRIMARY KEY (space, change)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS offers (
	mailbox BLOB NOT NULL,
	log BLOB NOT NULL,
	sealed BLOB NOT NULL,
	PRIMARY KEY (mailbox, log, sealed)
) WITHOUT ROWID;
";

/// The columns `archive` and `away` of a row of `marks`, as SQLite holds them.
type MarkRow = (Option<i64>, Option<i64>);

/// Since when a disk has been marked as an archive node's, and as kept away from home, as
/// the passes of removals found every replica on it saying so ([`Records::mark_disks`]): in
/// milliseconds since 1970, each while it is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct MarkedSince {
	pub(crate) archive: Option<u64>,
	pub(crate) away: Option<u64>,
}

/// What the table `needs` tells what is asked of: a policy, by its entity; any file of the
/// space that nothing else is asked of, by nothing; or a content, by its hash.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AskedOf {
	Policy = 0,
	AnyFile = 1,
	Content = 2,
}

/// What a replica found of a file's old versions when no pack of them was due, so that it reads
/// them again only once one can be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PackingLook {
	/// How many versions and packs the file had.
	pub(crate) counts: Counts,
	/// How many versions it has at least once a pack can be due, if its packs stay as they are.
	pub(crate) until: usize,
}

/// A row of the table `needs`: what is asked of something now, and the strictest that was asked
/// of it before, with when it was last found to change.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct NeedsRow {
	needs: Option<Needs>,
	before: Option<(Needs, u64)>,
}

impl NeedsRow {
	/// What the row becomes once `needs` is found asked at `at`, where `usual` stands for `None`,
	/// and what was asked counts for `window` after it last changed.
	fn after(self, needs: Option<Needs>, usual: Option<Needs>, (at, window): (u64, u64)) -> Self {
		let before = self
			.before
			.filter(|(_, until)| until.saturating_add(window) > at);
		if self.needs == needs {
			return Self { needs, before };
		}
		let was = self.needs.or(usual);
		let strictest = before
			.map(|(asked, _)| asked)
			.into_iter()
			.chain(was)
			.reduce(Needs::strictest);
		Self {
			needs,
			before: strictest.map(|asked| (asked, at)),
		}
	}
}

impl PackingLook {
	/// Whether no pack can be due of the file as it is now: not told if it has fewer versions
	/// or other packs, as after a purge, which may leave versions out of every pack.
	pub(crate) fn stands(&self, now: Counts) -> bool {
		now.packs == self.counts.packs && (self.counts.versions..self.until).contains(&now.versions)
	}
}

/// How long a replica holds a sealed blob that it proved to another, so that it does not
/// remove it meanwhile, and how long a mark of a blob it is removing stands at most:
/// 10 minutes ([technical design: the planner]).
///
/// [technical design: the planner]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#99-the-planner
pub(crate) const HOLD_FOR: u64 = 600_000;

fn database(error: rusqlite::Error) -> NodeError {
	NodeError::Store(nibkeep_store::StoreError::Database(error))
}

fn millis(at: u64) -> i64 {
	i64::try_from(at).unwrap_or(i64::MAX)
}

fn unsigned(value: Option<i64>) -> Option<u64> {
	value.and_then(|value| u64::try_from(value).ok())
}

impl Library {
	/// Takes the sync role of the library's replica, as [`Role::take`] does: for a program
	/// that has it open.
	///
	/// # Errors
	///
	/// Returns an error if the lock's file cannot be opened or locked.
	pub fn take_role(&self) -> Result<Option<Role>, NodeError> {
		Role::take_at(self.directory())
	}

	/// Whether the replica has records of its sync role yet.
	pub(crate) fn has_sync_records(&self) -> bool {
		self.directory().join(RECORDS).exists()
	}

	/// The records of the replica's sync role, which programs read and write through an
	/// encrypted database beside its lock; `rng` makes the database's own key and nonces.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be opened or made.
	pub fn sync_records(&self, rng: impl CryptoRng + Send + 'static) -> Result<Records, NodeError> {
		let key = self.derived_key(RECORDS_CONTEXT);
		let opened = EncryptedDatabase::open(&self.directory().join(RECORDS), &key, rng)?;
		opened
			.connection()
			.execute_batch(TABLES)
			.map_err(database)?;
		Ok(Records {
			database: opened,
			directory: self.directory().to_path_buf(),
		})
	}
}

impl Records {
	/// Who holds the role, as it recorded, if any program does: a record that a program
	/// left as it ended, as by a crash or as an app quits, says nothing once its lock is
	/// free.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be read, or the lock's file opened.
	pub fn holder(&self) -> Result<Option<HolderRecord>, NodeError> {
		if !Role::held_at(&self.directory)? {
			return Ok(None);
		}
		self.database
			.connection()
			.query_row(
				"SELECT program, port, since FROM holder WHERE one = 1",
				[],
				|row| {
					Ok(HolderRecord {
						program: row.get(0)?,
						port: row
							.get::<_, Option<i64>>(1)?
							.and_then(|port| u16::try_from(port).ok()),
						since: unsigned(row.get(2)?).unwrap_or(0),
					})
				},
			)
			.optional()
			.map_err(database)
	}

	fn set_holder(&self, program: &str, port: Option<u16>, since: u64) -> Result<(), NodeError> {
		self.database
			.connection()
			.execute(
				"INSERT INTO holder (one, program, port, since) VALUES (1, ?1, ?2, ?3)
				 ON CONFLICT (one) DO UPDATE SET program = ?1, port = ?2, since = ?3",
				params![program, port, millis(since)],
			)
			.map(drop)
			.map_err(database)
	}

	/// Clears who holds the role, and who is on the network, which only a holder that runs
	/// knows: as a holder ends, and as another takes the role after one that ended
	/// without clearing them, as by a crash.
	fn clear_holder(&self) -> Result<(), NodeError> {
		self.database
			.connection()
			.execute_batch("DELETE FROM holder; UPDATE replicas SET present = 0;")
			.map_err(database)
	}

	/// Asks the holder to sync with one replica, or with all it finds: returns the ask,
	/// whose answer [`Records::answered`] tells.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be written.
	pub fn ask(&self, replica: Option<EntityId>, at: u64) -> Result<i64, NodeError> {
		let connection = self.database.connection();
		connection
			.execute(
				"INSERT INTO asks (replica, asked) VALUES (?1, ?2)",
				params![
					replica.map(|replica| replica.as_bytes().to_vec()),
					millis(at)
				],
			)
			.map_err(database)?;
		Ok(connection.last_insert_rowid())
	}

	/// Where the round of checks under way stands, if one began ([technical design: checking
	/// and repair]).
	///
	/// [technical design: checking and repair]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#97-checking-and-repair
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be read.
	pub fn round(&self) -> Result<Option<Round>, NodeError> {
		Ok(self.round_with_last()?.map(|(round, _)| round))
	}

	/// Where the round of checks under way stands, with when a check last ran.
	pub(crate) fn round_with_last(&self) -> Result<Option<(Round, Option<u64>)>, NodeError> {
		let part = |row: &rusqlite::Row<'_>, at: usize| -> rusqlite::Result<Part> {
			Ok(Part {
				total: unsigned(row.get(at)?).unwrap_or(0),
				read: unsigned(row.get(at + 1)?).unwrap_or(0),
				after: row.get(at + 2)?,
				done: row.get(at + 3)?,
			})
		};
		self.database
			.connection()
			.query_row(
				"SELECT began, blobs_total, blobs_read, blobs_after, blobs_done,
					plain_total, plain_read, plain_after, plain_done, last
				 FROM checking WHERE one = 1",
				[],
				|row| {
					Ok((
						Round {
							began: unsigned(row.get(0)?).unwrap_or(0),
							blobs: part(row, 1)?,
							plain: part(row, 5)?,
						},
						unsigned(row.get(9)?),
					))
				},
			)
			.optional()
			.map_err(database)
	}

	/// Saves where the round of checks stands, as a check that ran until `last` left it.
	pub(crate) fn save_round(&self, round: &Round, last: u64) -> Result<(), NodeError> {
		let size = |bytes: u64| i64::try_from(bytes).unwrap_or(i64::MAX);
		self.database
			.connection()
			.execute(
				"INSERT OR REPLACE INTO checking (one, began, blobs_total, blobs_read, blobs_after,
					blobs_done, plain_total, plain_read, plain_after, plain_done, last)
				 VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
				params![
					millis(round.began),
					size(round.blobs.total),
					size(round.blobs.read),
					round.blobs.after,
					round.blobs.done,
					size(round.plain.total),
					size(round.plain.read),
					round.plain.after,
					round.plain.done,
					millis(last),
				],
			)
			.map(drop)
			.map_err(database)
	}

	/// When the holder answered an ask, if it did: once the sync with those of the replicas
	/// asked for that it found on the network ended, whose records then say how it went.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be read.
	pub fn answered(&self, ask: i64) -> Result<Option<u64>, NodeError> {
		Ok(unsigned(
			self.database
				.connection()
				.query_row("SELECT done FROM asks WHERE n = ?1", [ask], |row| {
					row.get(0)
				})
				.optional()
				.map_err(database)?
				.flatten(),
		))
	}

	/// The asks not answered yet: each, and the replica it names, or `None` for all.
	fn open_asks(&self) -> Result<Vec<(i64, Option<EntityId>)>, NodeError> {
		let connection = self.database.connection();
		let mut statement = connection
			.prepare_cached("SELECT n, replica FROM asks WHERE done IS NULL ORDER BY n")
			.map_err(database)?;
		let rows = statement
			.query_map([], |row| {
				let replica: Option<Vec<u8>> = row.get(1)?;
				Ok((row.get(0)?, replica))
			})
			.map_err(database)?;
		let mut asks = Vec::new();
		for row in rows {
			let (ask, replica) = row.map_err(database)?;
			let replica = replica
				.and_then(|bytes| <[u8; 16]>::try_from(bytes).ok())
				.map(EntityId::from_bytes);
			asks.push((ask, replica));
		}
		Ok(asks)
	}

	fn answer(&self, ask: i64, at: u64) -> Result<(), NodeError> {
		self.database
			.connection()
			.execute(
				"UPDATE asks SET done = ?2 WHERE n = ?1",
				params![ask, millis(at)],
			)
			.map(drop)
			.map_err(database)
	}

	/// What the holder recorded of each other replica. Only a holder that runs knows which
	/// are on the network: once its lock is free, none is, whatever it left recorded.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be read, or the lock's file opened.
	pub fn replicas(&self) -> Result<BTreeMap<EntityId, ReplicaRecord>, NodeError> {
		let held = Role::held_at(&self.directory)?;
		let connection = self.database.connection();
		let mut statement = connection
			.prepare_cached(
				"SELECT replica, present, seen, synced, received, sent, error FROM replicas",
			)
			.map_err(database)?;
		let rows = statement
			.query_map([], |row| {
				let replica: Vec<u8> = row.get(0)?;
				let present: i64 = row.get(1)?;
				let received: i64 = row.get(4)?;
				let sent: i64 = row.get(5)?;
				Ok((
					replica,
					ReplicaRecord {
						present: held && present != 0,
						seen: unsigned(row.get(2)?),
						synced: unsigned(row.get(3)?),
						received: usize::try_from(received).unwrap_or(0),
						sent: usize::try_from(sent).unwrap_or(0),
						error: row.get(6)?,
					},
				))
			})
			.map_err(database)?;
		let mut records = BTreeMap::new();
		for row in rows {
			let (replica, record) = row.map_err(database)?;
			if let Ok(replica) = <[u8; 16]>::try_from(replica) {
				records.insert(EntityId::from_bytes(replica), record);
			}
		}
		Ok(records)
	}

	/// What the holder recorded of each replica that it synced with at `asked` or later, by
	/// the wall clock, as in answer to an ask made then: a sync recorded before was not the
	/// one asked for.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be read.
	pub fn synced_since(&self, asked: u64) -> Result<BTreeMap<EntityId, ReplicaRecord>, NodeError> {
		let mut records = self.replicas()?;
		records.retain(|_, record| record.synced.is_some_and(|at| at >= asked));
		Ok(records)
	}

	fn record_presence(&self, replica: EntityId, present: bool, at: u64) -> Result<(), NodeError> {
		self.database
			.connection()
			.execute(
				"INSERT INTO replicas (replica, present, seen) VALUES (?1, ?2, ?3)
				 ON CONFLICT (replica) DO UPDATE SET present = ?2,
				 seen = CASE WHEN ?2 THEN ?3 ELSE seen END",
				params![replica.as_bytes().to_vec(), present, millis(at)],
			)
			.map(drop)
			.map_err(database)
	}

	fn record_sync(
		&self,
		replica: EntityId,
		at: u64,
		result: Result<(usize, usize), String>,
	) -> Result<(), NodeError> {
		let (received, sent, error) = match result {
			Ok((received, sent)) => (received, sent, None),
			Err(error) => (0, 0, Some(error)),
		};
		self.database
			.connection()
			.execute(
				"INSERT INTO replicas (replica, present, seen, synced, received, sent, error)
				 VALUES (?1, 1, ?2, ?2, ?3, ?4, ?5)
				 ON CONFLICT (replica) DO UPDATE SET present = 1, seen = ?2, synced = ?2,
				 received = ?3, sent = ?4, error = ?5",
				params![
					replica.as_bytes().to_vec(),
					millis(at),
					i64::try_from(received).unwrap_or(i64::MAX),
					i64::try_from(sent).unwrap_or(i64::MAX),
					error
				],
			)
			.map(drop)
			.map_err(database)
	}

	/// Holds these sealed blobs for another replica that is about to remove its copies, as
	/// this one proves them at `at`: it removes none of them for [`HOLD_FOR`]. Returns those
	/// held, which are all but those it is removing itself, which it proves to nobody.
	pub(crate) fn hold(&self, sealed: &[Hash], at: u64) -> Result<BTreeSet<Hash>, NodeError> {
		self.marking(sealed, at, ("holds", "removing"))
	}

	/// Marks these sealed blobs as being removed at `at`, so that none of them is proved to
	/// another replica meanwhile. Returns those marked, which are all but those it holds for
	/// another replica, which it does not remove.
	pub(crate) fn begin_removing(
		&self,
		sealed: &[Hash],
		at: u64,
	) -> Result<BTreeSet<Hash>, NodeError> {
		self.marking(sealed, at, ("removing", "holds"))
	}

	/// Clears the marks of blobs that it was removing, once they are gone or stay after all.
	pub(crate) fn end_removing(&self, sealed: &[Hash]) -> Result<(), NodeError> {
		let connection = self.database.connection();
		let transaction = rusqlite::Transaction::new_unchecked(
			connection,
			rusqlite::TransactionBehavior::Immediate,
		)
		.map_err(database)?;
		{
			let mut delete = transaction
				.prepare_cached("DELETE FROM removing WHERE sealed = ?1")
				.map_err(database)?;
			for each in sealed {
				delete.execute([each.to_multihash()]).map_err(database)?;
			}
		}
		transaction.commit().map_err(database)
	}

	/// Since when this replica no longer keeps each of these sealed blobs that it holds, as
	/// its passes of removals first found it so, `at` for those found now: a device that waits
	/// before purging removes none before its wait has passed since then
	/// ([technical design: copies that wait]).
	///
	/// [technical design: copies that wait]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#911-copies-that-wait
	pub(crate) fn unkept_since(
		&self,
		sealed: &[Hash],
		at: u64,
	) -> Result<BTreeMap<Hash, u64>, NodeError> {
		let connection = self.database.connection();
		let transaction = rusqlite::Transaction::new_unchecked(
			connection,
			rusqlite::TransactionBehavior::Immediate,
		)
		.map_err(database)?;
		let mut since = BTreeMap::new();
		{
			let mut insert = transaction
				.prepare_cached("INSERT OR IGNORE INTO unkept (sealed, since) VALUES (?1, ?2)")
				.map_err(database)?;
			let mut select = transaction
				.prepare_cached("SELECT since FROM unkept WHERE sealed = ?1")
				.map_err(database)?;
			for each in sealed {
				insert
					.execute(rusqlite::params![each.to_multihash(), millis(at)])
					.map_err(database)?;
				let found: i64 = select
					.query_row([each.to_multihash()], |row| row.get(0))
					.map_err(database)?;
				since.insert(*each, u64::try_from(found).unwrap_or(0));
			}
		}
		transaction.commit().map_err(database)?;
		Ok(since)
	}

	/// Forgets since when blobs were no longer kept, but for those in `still`: a blob kept
	/// again, or gone, starts anew if it is no longer kept later.
	pub(crate) fn forget_unkept_but(&self, still: &BTreeSet<Hash>) -> Result<(), NodeError> {
		let connection = self.database.connection();
		let mut statement = connection
			.prepare_cached("SELECT sealed FROM unkept")
			.map_err(database)?;
		let rows = statement
			.query_map([], |row| row.get::<_, Vec<u8>>(0))
			.map_err(database)?;
		let mut gone = Vec::new();
		for row in rows {
			let bytes = row.map_err(database)?;
			if Hash::from_multihash(&bytes).map_or(true, |sealed| !still.contains(&sealed)) {
				gone.push(bytes);
			}
		}
		for bytes in gone {
			connection
				.execute("DELETE FROM unkept WHERE sealed = ?1", [bytes])
				.map_err(database)?;
		}
		Ok(())
	}

	/// Brings up to date, at `at`, since when each disk of the spaces in `marked` has been
	/// marked, as `marked` says the latest accounts of the replicas on it mark it now: a mark
	/// found for the first time starts at `at`, and a mark that the disk no longer has is
	/// forgotten, as are the disks and the spaces that `marked` does not name. Returns since
	/// when each disk that is marked has been, by its space and ID
	/// ([storage policies: removing copies]).
	///
	/// [storage policies: removing copies]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/policies.md#7-removing-copies
	pub(crate) fn mark_disks(
		&self,
		marked: &BTreeMap<SpaceId, BTreeMap<Hash, DiskMarks>>,
		at: u64,
	) -> Result<BTreeMap<(SpaceId, Hash), MarkedSince>, NodeError> {
		let connection = self.database.connection();
		let transaction = rusqlite::Transaction::new_unchecked(
			connection,
			rusqlite::TransactionBehavior::Immediate,
		)
		.map_err(database)?;
		let mut kept: BTreeMap<(Vec<u8>, Vec<u8>), MarkRow> = BTreeMap::new();
		let mut since = BTreeMap::new();
		{
			let mut select = transaction
				.prepare_cached("SELECT space, disk, archive, away FROM marks")
				.map_err(database)?;
			let rows = select
				.query_map([], |row| {
					Ok((
						(row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?),
						(row.get::<_, Option<i64>>(2)?, row.get::<_, Option<i64>>(3)?),
					))
				})
				.map_err(database)?;
			for row in rows {
				let (key, marks) = row.map_err(database)?;
				kept.insert(key, marks);
			}
			let mut write = transaction
				.prepare_cached(
					"INSERT INTO marks (space, disk, archive, away) VALUES (?1, ?2, ?3, ?4)
					 ON CONFLICT (space, disk) DO UPDATE
					 SET archive = excluded.archive, away = excluded.away",
				)
				.map_err(database)?;
			let now = millis(at);
			let mut found = BTreeSet::new();
			for (space, disks) in marked {
				for (disk, marks) in disks {
					if !marks.archive && !marks.away {
						continue;
					}
					let key = (space.as_bytes().to_vec(), disk.digest().to_vec());
					let was = kept.get(&key).copied().unwrap_or_default();
					let (archive, away) = (
						marks.archive.then(|| was.0.unwrap_or(now)),
						marks.away.then(|| was.1.unwrap_or(now)),
					);
					if (archive, away) != was {
						write
							.execute(params![key.0, key.1, archive, away])
							.map_err(database)?;
					}
					since.insert(
						(*space, *disk),
						MarkedSince {
							archive: unsigned(archive),
							away: unsigned(away),
						},
					);
					found.insert(key);
				}
			}
			let mut delete = transaction
				.prepare_cached("DELETE FROM marks WHERE space = ?1 AND disk = ?2")
				.map_err(database)?;
			for key in kept.keys().filter(|key| !found.contains(*key)) {
				delete.execute(params![key.0, key.1]).map_err(database)?;
			}
		}
		transaction.commit().map_err(database)?;
		Ok(since)
	}

	/// Brings up to date, at `at`, what is asked of each of `found` in a space: `None` where no
	/// more is asked than `usual`, which stands for what was asked of one that was not known, or
	/// of which no more was asked. What `found` names no more is forgotten. Returns the strictest
	/// that was asked before of each whose needs changed in the last `window` milliseconds, as
	/// this replica found it, whatever date the change bears ([storage policies: removing
	/// copies]).
	///
	/// [storage policies: removing copies]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/policies.md#7-removing-copies
	pub(crate) fn note_needs(
		&self,
		(space, kind): (SpaceId, AskedOf),
		found: &BTreeMap<Vec<u8>, Option<Needs>>,
		usual: Option<Needs>,
		(at, window): (u64, u64),
	) -> Result<BTreeMap<Vec<u8>, Needs>, NodeError> {
		let connection = self.database.connection();
		let transaction = rusqlite::Transaction::new_unchecked(
			connection,
			rusqlite::TransactionBehavior::Immediate,
		)
		.map_err(database)?;
		let of = (space.as_bytes().as_slice(), kind as i64);
		let mut kept: BTreeMap<Vec<u8>, NeedsRow> = BTreeMap::new();
		let mut before = BTreeMap::new();
		{
			let mut select = transaction
				.prepare_cached(
					"SELECT what, needs, before, until FROM needs WHERE space = ?1 AND kind = ?2",
				)
				.map_err(database)?;
			let rows = select
				.query_map(of, |row| {
					let needs =
						|bytes: Option<Vec<u8>>| bytes.and_then(|it| Needs::from_bytes(&it));
					let asked = needs(row.get(2)?).zip(unsigned(row.get(3)?));
					let row = (
						row.get(0)?,
						NeedsRow {
							needs: needs(row.get(1)?),
							before: asked,
						},
					);
					Ok(row)
				})
				.map_err(database)?;
			for row in rows {
				let (what, row) = row.map_err(database)?;
				kept.insert(what, row);
			}
			let mut write = transaction
				.prepare_cached(
					"INSERT OR REPLACE INTO needs (space, kind, what, needs, before, until)
					 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
				)
				.map_err(database)?;
			let mut delete = transaction
				.prepare_cached("DELETE FROM needs WHERE space = ?1 AND kind = ?2 AND what = ?3")
				.map_err(database)?;
			for (what, &needs) in found {
				let was = kept.remove(what).unwrap_or_default();
				let now = was.after(needs, usual, (at, window));
				if let Some((asked, _)) = now.before {
					before.insert(what.clone(), asked);
				}
				if now == was {
					continue;
				}
				if now == NeedsRow::default() {
					(delete.execute(params![of.0, of.1, what])).map_err(database)?;
					continue;
				}
				let (asked, until) = now.before.unzip();
				write
					.execute(params![
						of.0,
						of.1,
						what,
						now.needs.map(Needs::to_bytes),
						asked.map(Needs::to_bytes),
						until.map(millis),
					])
					.map_err(database)?;
			}
			for what in kept.keys() {
				(delete.execute(params![of.0, of.1, what])).map_err(database)?;
			}
		}
		transaction.commit().map_err(database)?;
		Ok(before)
	}

	/// Forgets what was asked in the spaces that are not among `spaces`.
	pub(crate) fn forget_needs_but(&self, spaces: &BTreeSet<SpaceId>) -> Result<(), NodeError> {
		let connection = self.database.connection();
		let mut statement = connection
			.prepare_cached("SELECT DISTINCT space FROM needs")
			.map_err(database)?;
		let known = statement
			.query_map([], |row| row.get::<_, Vec<u8>>(0))
			.and_then(Iterator::collect::<Result<Vec<_>, _>>)
			.map_err(database)?;
		for space in known {
			if !spaces
				.iter()
				.any(|kept| kept.as_bytes().as_slice() == space)
			{
				connection
					.execute("DELETE FROM needs WHERE space = ?1", [space])
					.map_err(database)?;
			}
		}
		Ok(())
	}

	/// What was found of the old versions of files, by the file, where no pack of them was due.
	pub(crate) fn packing_looks(&self) -> Result<BTreeMap<EntityId, PackingLook>, NodeError> {
		let connection = self.database.connection();
		let mut select = connection
			.prepare_cached(
				"SELECT file, versions, packs, until FROM packing WHERE until IS NOT NULL",
			)
			.map_err(database)?;
		let rows = select
			.query_map([], |row| {
				Ok((
					row.get::<_, [u8; 16]>(0)?,
					[row.get::<_, i64>(1)?, row.get(2)?, row.get(3)?],
				))
			})
			.map_err(database)?;
		let mut looks = BTreeMap::new();
		for row in rows {
			let (file, counts) = row.map_err(database)?;
			let [versions, packs, until] = counts.map(|count| usize::try_from(count).unwrap_or(0));
			let look = PackingLook {
				counts: Counts { versions, packs },
				until,
			};
			looks.insert(EntityId::from_bytes(file), look);
		}
		Ok(looks)
	}

	/// Notes what was found of a file's old versions, where no pack of them is due.
	pub(crate) fn note_packing_look(
		&self,
		file: EntityId,
		look: PackingLook,
	) -> Result<(), NodeError> {
		let [versions, packs, until] = [look.counts.versions, look.counts.packs, look.until]
			.map(|count| i64::try_from(count).unwrap_or(i64::MAX));
		(self.database.connection())
			.prepare_cached(
				"INSERT OR REPLACE INTO packing (file, versions, packs, until)
					VALUES (?1, ?2, ?3, ?4)",
			)
			.and_then(|mut insert| {
				insert.execute(rusqlite::params![file.as_bytes(), versions, packs, until])
			})
			.map_err(database)?;
		Ok(())
	}

	/// Notes, before a pack of a file is made, what stands if this program does not live to say
	/// what came of it: so nothing that ends the program does so again at each of its starts.
	pub(crate) fn note_packing_begun(
		&self,
		file: EntityId,
		look: PackingLook,
	) -> Result<(), NodeError> {
		self.set_packing_look(file, Some(look))
	}

	/// Takes back [`Records::note_packing_begun`], as the pack is to be tried again.
	pub(crate) fn forget_packing_begun(&self, file: EntityId) -> Result<(), NodeError> {
		self.set_packing_look(file, None)
	}

	/// Notes what was found of a file's old versions, or nothing, and leaves since when a pack
	/// of it is due.
	fn set_packing_look(&self, file: EntityId, look: Option<PackingLook>) -> Result<(), NodeError> {
		let [versions, packs, until] = [
			look.map(|look| look.counts.versions),
			look.map(|look| look.counts.packs),
			look.map(|look| look.until),
		]
		.map(|count| count.map(|count| i64::try_from(count).unwrap_or(i64::MAX)));
		(self.database.connection())
			.prepare_cached(
				"UPDATE packing SET versions = ?2, packs = ?3, until = ?4 WHERE file = ?1",
			)
			.and_then(|mut update| {
				update.execute(rusqlite::params![file.as_bytes(), versions, packs, until])
			})
			.map_err(database)?;
		Ok(())
	}

	/// Forgets what is known of packing a file, as a pack of it was made.
	pub(crate) fn forget_packing(&self, file: EntityId) -> Result<(), NodeError> {
		(self.database.connection())
			.execute("DELETE FROM packing WHERE file = ?1", [file.as_bytes()])
			.map_err(database)?;
		Ok(())
	}

	/// Since when a pack of a file is due, which it is at `at`.
	pub(crate) fn pack_due_since(&self, file: EntityId, at: u64) -> Result<u64, NodeError> {
		let since: i64 = (self.database.connection())
			.prepare_cached(
				"INSERT INTO packing (file, since) VALUES (?1, ?2)
					ON CONFLICT (file) DO UPDATE SET since = ifnull(since, excluded.since)
					RETURNING since",
			)
			.and_then(|mut insert| {
				insert.query_row(rusqlite::params![file.as_bytes(), millis(at)], |row| {
					row.get(0)
				})
			})
			.map_err(database)?;
		Ok(u64::try_from(since).unwrap_or(0))
	}

	/// The sealed blobs that this replica holds for others at `at`, as it proved them.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be read.
	pub fn holds(&self, at: u64) -> Result<BTreeSet<Hash>, NodeError> {
		let connection = self.database.connection();
		let mut statement = connection
			.prepare_cached("SELECT sealed FROM holds WHERE until > ?1")
			.map_err(database)?;
		let rows = statement
			.query_map([millis(at)], |row| row.get::<_, Vec<u8>>(0))
			.map_err(database)?;
		let mut held = BTreeSet::new();
		for row in rows {
			if let Ok(sealed) = Hash::from_multihash(&row.map_err(database)?) {
				held.insert(sealed);
			}
		}
		Ok(held)
	}

	/// Marks these sealed blobs in the table `(marked, against)`'s first, until [`HOLD_FOR`]
	/// after `at`, but those that its second marks now, in one transaction that no other
	/// program's marks come between; marks that ended go. Returns those marked.
	fn marking(
		&self,
		sealed: &[Hash],
		at: u64,
		(marked, against): (&str, &str),
	) -> Result<BTreeSet<Hash>, NodeError> {
		let connection = self.database.connection();
		let transaction = rusqlite::Transaction::new_unchecked(
			connection,
			rusqlite::TransactionBehavior::Immediate,
		)
		.map_err(database)?;
		let now = millis(at);
		let until = millis(at.saturating_add(HOLD_FOR));
		let mut done = BTreeSet::new();
		{
			transaction
				.execute(&format!("DELETE FROM {marked} WHERE until <= ?1"), [now])
				.map_err(database)?;
			transaction
				.execute(&format!("DELETE FROM {against} WHERE until <= ?1"), [now])
				.map_err(database)?;
			let mut barred = transaction
				.prepare_cached(&format!("SELECT 1 FROM {against} WHERE sealed = ?1"))
				.map_err(database)?;
			let mut mark = transaction
				.prepare_cached(&format!(
					"INSERT INTO {marked} (sealed, until) VALUES (?1, ?2)
					 ON CONFLICT (sealed) DO UPDATE SET until = max(until, ?2)"
				))
				.map_err(database)?;
			for each in sealed {
				let bytes = each.to_multihash();
				if barred.exists([&bytes]).map_err(database)? {
					continue;
				}
				mark.execute(params![bytes, until]).map_err(database)?;
				done.insert(*each);
			}
		}
		transaction.commit().map_err(database)?;
		Ok(done)
	}

	/// The person's backups that the holder found on this computer: where it last found
	/// each, and when it last updated it here, or tried to.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be read.
	pub fn backup_folders(&self) -> Result<BTreeMap<EntityId, FoundBackup>, NodeError> {
		let connection = self.database.connection();
		let mut statement = connection
			.prepare_cached("SELECT backup, folder, updated, kept FROM backups")
			.map_err(database)?;
		let rows = statement
			.query_map([], |row| {
				Ok((
					row.get::<_, Vec<u8>>(0)?,
					row.get::<_, String>(1)?,
					row.get::<_, Option<i64>>(2)?,
					row.get::<_, Option<i64>>(3)?,
				))
			})
			.map_err(database)?;
		let mut found = BTreeMap::new();
		for row in rows {
			let (backup, folder, updated, kept) = row.map_err(database)?;
			if let Ok(bytes) = <[u8; 16]>::try_from(backup.as_slice()) {
				found.insert(
					EntityId::from_bytes(bytes),
					FoundBackup {
						folder: PathBuf::from(folder),
						updated: unsigned(updated),
						kept: unsigned(kept),
					},
				);
			}
		}
		Ok(found)
	}

	/// Records where the holder found a backup, and, if it updated it now or tried to,
	/// when, and how many changes the replica kept then.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be written.
	pub fn record_backup(
		&self,
		backup: EntityId,
		folder: &Path,
		updated: Option<(u64, usize)>,
	) -> Result<(), NodeError> {
		self.database
			.connection()
			.execute(
				"INSERT INTO backups (backup, folder, updated, kept) VALUES (?1, ?2, ?3, ?4)
				 ON CONFLICT (backup) DO UPDATE
				 SET folder = excluded.folder,
					updated = coalesce(excluded.updated, updated),
					kept = coalesce(excluded.kept, kept)",
				params![
					backup.as_bytes().as_slice(),
					folder.to_string_lossy(),
					updated.map(|(at, _)| millis(at)),
					updated.map(|(_, kept)| i64::try_from(kept).unwrap_or(i64::MAX))
				],
			)
			.map_err(database)?;
		Ok(())
	}

	/// What the replica recorded of its last sync with each mailbox, or try.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be read.
	pub fn mailboxes(&self) -> Result<BTreeMap<MailboxId, MailboxSyncRecord>, NodeError> {
		let connection = self.database.connection();
		let mut statement = connection
			.prepare_cached(
				"SELECT mailbox, synced, kept, received, sent, error, recovery, notices
				 FROM mailboxes",
			)
			.map_err(database)?;
		let rows = statement
			.query_map([], |row| {
				let mailbox: Vec<u8> = row.get(0)?;
				let recovery: Option<Vec<u8>> = row.get(6)?;
				let count = |n: usize| -> rusqlite::Result<usize> {
					let value: i64 = row.get(n)?;
					Ok(usize::try_from(value).unwrap_or(0))
				};
				Ok((
					mailbox,
					MailboxSyncRecord {
						synced: unsigned(row.get(1)?).unwrap_or(0),
						kept: count(2)?,
						received: count(3)?,
						sent: count(4)?,
						error: row.get(5)?,
						recovery: recovery.map(|keys| {
							let (keys, _) = keys.as_chunks::<32>();
							keys.iter().copied().map(KeyId::from_bytes).collect()
						}),
						notices: row
							.get::<_, Option<String>>(7)?
							.map_or_default(|text| MailboxNotices::from_record(&text)),
					},
				))
			})
			.map_err(database)?;
		let mut records = BTreeMap::new();
		for row in rows {
			let (mailbox, record) = row.map_err(database)?;
			if let Ok(mailbox) = <[u8; 16]>::try_from(mailbox) {
				records.insert(MailboxId::from_bytes(mailbox), record);
			}
		}
		Ok(records)
	}

	/// What the holder recorded of each mailbox that it synced with at `asked` or later, as
	/// [`Records::synced_since`] does of replicas.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be read.
	pub fn mailboxes_synced_since(
		&self,
		asked: u64,
	) -> Result<BTreeMap<MailboxId, MailboxSyncRecord>, NodeError> {
		let mut records = self.mailboxes()?;
		records.retain(|_, record| record.synced >= asked);
		Ok(records)
	}

	/// Records a sync with a mailbox, or a try, that began at `at`, as the replica kept
	/// `kept` changes: the changes that it brought and sent, or why it failed; and the
	/// recovery keys whose codes open the mailbox, which stay as they were where it did not
	/// say; and what it told the person.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be written.
	pub(crate) fn record_mailbox_sync(
		&self,
		mailbox: MailboxId,
		(at, kept): (u64, usize),
		result: Result<(usize, usize), String>,
		(recovery, notices): (Option<&[KeyId]>, &MailboxNotices),
	) -> Result<(), NodeError> {
		let recovery: Option<Vec<u8>> =
			recovery.map(|keys| keys.iter().flat_map(KeyId::as_bytes).copied().collect());
		let (received, sent, error) = match result {
			Ok((received, sent)) => (received, sent, None),
			Err(error) => (0, 0, Some(error)),
		};
		let count = |n: usize| i64::try_from(n).unwrap_or(i64::MAX);
		self.database
			.connection()
			.execute(
				"INSERT INTO mailboxes
				 (mailbox, synced, kept, received, sent, error, recovery, notices)
				 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
				 ON CONFLICT (mailbox) DO UPDATE SET synced = ?2, kept = ?3, received = ?4,
				 sent = ?5, error = ?6, recovery = ifnull(?7, recovery), notices = ?8",
				params![
					mailbox.as_bytes().as_slice(),
					millis(at),
					count(kept),
					count(received),
					count(sent),
					error,
					recovery,
					notices.to_record()
				],
			)
			.map(drop)
			.map_err(database)
	}

	/// Forgets the mailboxes that the replica no longer uses, but those in `used`, with all that
	/// it recorded of them.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be written.
	pub(crate) fn forget_mailboxes_but(&self, used: &BTreeSet<MailboxId>) -> Result<(), NodeError> {
		for mailbox in self.mailboxes()?.into_keys() {
			if used.contains(&mailbox) {
				continue;
			}
			let connection = self.database.connection();
			for table in [
				"mailboxes",
				"ordered",
				"offers",
				"packs_there",
				"released",
				"judged",
			] {
				connection
					.execute(
						&format!("DELETE FROM {table} WHERE mailbox = ?1"),
						params![mailbox.as_bytes().as_slice()],
					)
					.map_err(database)?;
			}
		}
		Ok(())
	}

	/// The purges that the replica, as an owner device, ordered a mailbox to carry out, by
	/// their logs.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be read.
	pub(crate) fn ordered(
		&self,
		mailbox: MailboxId,
	) -> Result<BTreeSet<(SpaceId, ChangeId)>, NodeError> {
		let connection = self.database.connection();
		let mut statement = connection
			.prepare_cached("SELECT log, change FROM ordered WHERE mailbox = ?1")
			.map_err(database)?;
		let rows = statement
			.query_map(params![mailbox.as_bytes().as_slice()], |row| {
				Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?))
			})
			.map_err(database)?;
		let mut ordered = BTreeSet::new();
		for row in rows {
			let (log, change) = row.map_err(database)?;
			if let (Ok(log), Ok(change)) =
				(<[u8; 16]>::try_from(log), Hash::from_multihash(&change))
			{
				ordered.insert((SpaceId::from_bytes(log), ChangeId::from_hash(change)));
			}
		}
		Ok(ordered)
	}

	/// Records that the replica ordered a mailbox to carry out the purge `change` of `log`,
	/// and a row for the mailbox if it has none yet, which the purge's row goes with.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be written.
	pub(crate) fn record_ordered(
		&self,
		mailbox: MailboxId,
		log: SpaceId,
		change: ChangeId,
		at: u64,
	) -> Result<(), NodeError> {
		let connection = self.database.connection();
		connection
			.execute(
				"INSERT INTO mailboxes (mailbox, synced) VALUES (?1, ?2)
				 ON CONFLICT (mailbox) DO NOTHING",
				params![mailbox.as_bytes().as_slice(), millis(at)],
			)
			.map_err(database)?;
		connection
			.execute(
				"INSERT INTO ordered (mailbox, log, change) VALUES (?1, ?2, ?3)
				 ON CONFLICT DO NOTHING",
				params![
					mailbox.as_bytes().as_slice(),
					log.as_bytes().as_slice(),
					change.hash().to_multihash()
				],
			)
			.map(drop)
			.map_err(database)
	}

	/// Records that the replica is to offer a mailbox these sealed blobs of `log`, and a row for
	/// the mailbox if it has none yet, which theirs go with.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be written.
	pub(crate) fn record_offers(
		&self,
		mailbox: MailboxId,
		log: SpaceId,
		blobs: &BTreeSet<Hash>,
		at: u64,
	) -> Result<(), NodeError> {
		let transaction = rusqlite::Transaction::new_unchecked(
			self.database.connection(),
			rusqlite::TransactionBehavior::Immediate,
		)
		.map_err(database)?;
		transaction
			.execute(
				"INSERT INTO mailboxes (mailbox, synced) VALUES (?1, ?2)
				 ON CONFLICT (mailbox) DO NOTHING",
				params![mailbox.as_bytes().as_slice(), millis(at)],
			)
			.map_err(database)?;
		{
			let mut insert = transaction
				.prepare_cached(
					"INSERT INTO offers (mailbox, log, sealed) VALUES (?1, ?2, ?3)
					 ON CONFLICT DO NOTHING",
				)
				.map_err(database)?;
			for sealed in blobs {
				insert
					.execute(params![
						mailbox.as_bytes().as_slice(),
						log.as_bytes().as_slice(),
						sealed.to_multihash()
					])
					.map_err(database)?;
			}
		}
		transaction.commit().map_err(database)
	}

	/// The sealed blobs of `log` that the replica is still to offer a mailbox.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be read.
	pub(crate) fn offers(&self, mailbox: MailboxId, log: SpaceId) -> Result<Vec<Hash>, NodeError> {
		let connection = self.database.connection();
		let mut statement = connection
			.prepare_cached("SELECT sealed FROM offers WHERE mailbox = ?1 AND log = ?2")
			.map_err(database)?;
		let rows = statement
			.query_map(
				params![mailbox.as_bytes().as_slice(), log.as_bytes().as_slice()],
				|row| row.get::<_, Vec<u8>>(0),
			)
			.map_err(database)?;
		let mut offers = Vec::new();
		for sealed in rows {
			offers.extend(Hash::from_multihash(&sealed.map_err(database)?).ok());
		}
		Ok(offers)
	}

	/// Forgets sealed blobs of `log` that the replica was to offer a mailbox, once that holds
	/// them.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be written.
	pub(crate) fn forget_offers(
		&self,
		mailbox: MailboxId,
		log: SpaceId,
		blobs: &[Hash],
	) -> Result<(), NodeError> {
		let transaction = rusqlite::Transaction::new_unchecked(
			self.database.connection(),
			rusqlite::TransactionBehavior::Immediate,
		)
		.map_err(database)?;
		{
			let mut delete = transaction
				.prepare_cached(
					"DELETE FROM offers WHERE mailbox = ?1 AND log = ?2 AND sealed = ?3",
				)
				.map_err(database)?;
			for sealed in blobs {
				delete
					.execute(params![
						mailbox.as_bytes().as_slice(),
						log.as_bytes().as_slice(),
						sealed.to_multihash()
					])
					.map_err(database)?;
			}
		}
		transaction.commit().map_err(database)
	}

	/// Holds back purges of a space until its blobs came, as sealed as they came.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be written.
	pub(crate) fn hold_back(&self, space: SpaceId, purges: &[Parcel]) -> Result<(), NodeError> {
		let transaction = rusqlite::Transaction::new_unchecked(
			self.database.connection(),
			rusqlite::TransactionBehavior::Immediate,
		)
		.map_err(database)?;
		{
			let mut insert = transaction
				.prepare_cached(
					"INSERT INTO held_back (space, change, item) VALUES (?1, ?2, ?3)
					 ON CONFLICT DO NOTHING",
				)
				.map_err(database)?;
			for purge in purges {
				let item = PackItem::Change(Box::new(purge.clone()));
				insert
					.execute(params![
						space.as_bytes().as_slice(),
						purge.id().hash().to_multihash(),
						pack_item(space, &item)
					])
					.map_err(database)?;
			}
		}
		transaction.commit().map_err(database)
	}

	/// The purges of a space that wait for its blobs, or that no sync took in since. One that
	/// does not read is left out: it comes again.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be read.
	pub(crate) fn held_back(&self, space: SpaceId) -> Result<Vec<Parcel>, NodeError> {
		let connection = self.database.connection();
		let mut statement = connection
			.prepare_cached("SELECT item FROM held_back WHERE space = ?1")
			.map_err(database)?;
		let rows = statement
			.query_map(params![space.as_bytes().as_slice()], |row| {
				row.get::<_, Vec<u8>>(0)
			})
			.map_err(database)?;
		let mut purges = Vec::new();
		for item in rows {
			if let Ok(PackItem::Change(purge)) =
				PackReader::item_at(space, &item.map_err(database)?)
			{
				purges.push(*purge);
			}
		}
		Ok(purges)
	}

	/// Holds these purges of a space back no more, as the replica took them in, or could not.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be written.
	pub(crate) fn hold_back_no_more(
		&self,
		space: SpaceId,
		purges: &[ChangeId],
	) -> Result<(), NodeError> {
		for purge in purges {
			self.database
				.connection()
				.execute(
					"DELETE FROM held_back WHERE space = ?1 AND change = ?2",
					params![space.as_bytes().as_slice(), purge.hash().to_multihash()],
				)
				.map_err(database)?;
		}
		Ok(())
	}

	/// SQLite's count of what other connections committed, which moves when a program asks.
	fn version(&self) -> Result<i64, NodeError> {
		self.database
			.connection()
			.query_row("PRAGMA data_version", [], |row| row.get(0))
			.map_err(database)
	}
}

/// The network, borrowed from the holder of the sync role to pair, until this goes: the
/// lock on `sync.lent`, and the role itself if no program held it.
#[derive(Debug)]
pub struct Borrowed {
	_lent: LockFile,
	_role: Option<Role>,
}

/// Borrows the network of a library's replica, to pair: locks `sync.lent`, which tells the
/// holder of the sync role to stop its endpoint, and waits until it records that it runs
/// none, or `stop` is set; or, if no program holds the role, takes it, so that none starts
/// an endpoint meanwhile. The endpoint starts again once the borrowed network goes.
///
/// # Errors
///
/// Returns [`NodeError::NetworkBusy`] if another program borrows it already, or the holder
/// keeps its endpoint; [`NodeError::PairingExpired`] once `stop` is set, as pairing does;
/// and an error if the files cannot be read or written.
pub fn borrow_network(
	library: &Library,
	stop: &AtomicBool,
	rng: impl CryptoRng + Send + 'static,
) -> Result<Borrowed, NodeError> {
	let path = library.directory().join(LENT);
	let lent = open_lock(&path)?;
	// The holder looks at the lock now and then, for a moment.
	let tried = Instant::now();
	while !try_alone(&lent, &path)? {
		if tried.elapsed() > LENT_TRY {
			return Err(NodeError::NetworkBusy);
		}
		std::thread::sleep(Duration::from_millis(20));
	}
	if let Some(role) = library.take_role()? {
		return Ok(Borrowed {
			_lent: lent,
			_role: Some(role),
		});
	}
	let records = library.sync_records(rng)?;
	let waited = Instant::now();
	loop {
		match records.holder()? {
			Some(holder) if holder.port.is_some() => {}
			// It stopped its endpoint, or ended without a record, as by a crash.
			_ => {
				return Ok(Borrowed {
					_lent: lent,
					_role: None,
				});
			}
		}
		if let Some(role) = library.take_role()? {
			return Ok(Borrowed {
				_lent: lent,
				_role: Some(role),
			});
		}
		if waited.elapsed() > LEND_WAIT {
			return Err(NodeError::NetworkBusy);
		}
		if stop.load(Ordering::SeqCst) {
			return Err(NodeError::PairingExpired);
		}
		std::thread::sleep(STEP);
	}
}

/// Whether a program borrows the network of the replica in `closed`.
fn lent(closed: &Closed) -> Result<bool, NodeError> {
	let path = closed.directory().join(LENT);
	let file = open_lock(&path)?;
	match file.try_lock_shared() {
		Ok(()) => {
			let _ = file.unlock();
			Ok(false)
		}
		Err(TryLockError::WouldBlock) => Ok(true),
		Err(TryLockError::Error(error)) => Err(NodeError::file(&path)(error)),
	}
}

/// How the holder of the sync role runs.
pub struct Holding<'a> {
	/// The program that holds the role, as the records name it, such as `nib sync --serve`.
	pub program: &'a str,
	/// How its endpoint starts: it takes connections on the first free port from
	/// [`Options::port`], within ten, then on any.
	pub network: Options,
	/// Where other replicas are, found other than on the network, as in tests.
	pub known: Vec<([u8; 32], Vec<SocketAddr>)>,
	/// How long it waits after new changes before it syncs them, so that the changes of a
	/// burst travel together.
	pub quiet: Duration,
	/// How long it waits at most after another replica appears before it connects, unless
	/// that one connects meanwhile: a random wait up to this, so that two holders that see
	/// each other at once seldom connect to each other at once.
	pub appear_wait: Duration,
	/// How it paces its checks of the replica's copies.
	pub check: Pace,
	/// What reads the Git repositories in live places, if it has that: without it, what the
	/// spaces record of them stays as it is.
	pub git: Option<GitReader>,
	/// What makes the thumbnails of the pictures that commits and live places recorded, if it
	/// has that: without it, they wait for a program that has.
	pub thumbnailer: Option<Arc<dyn Thumbnailer>>,
	/// Set, it lets go of the role, once the syncs under way end.
	pub stop: &'a AtomicBool,
	/// The wall clock.
	pub now: &'a (dyn Fn() -> u64 + Sync),
}

impl Holding<'_> {
	/// How long the holder waits after new changes, by default: a few seconds.
	pub const QUIET: Duration = Duration::from_secs(3);

	/// How long it waits at most after another replica appears, by default.
	pub const APPEAR_WAIT: Duration = Duration::from_secs(5);
}

/// When a holder of the sync role lets go of it by itself, as a phone's app that syncs in
/// the background does ([`hold_until`]).
#[derive(Clone, Copy, Debug)]
pub struct Until {
	/// When it lets go at the latest: then it starts no sync, and those under way end at
	/// their next message, as its endpoint closes their connections. Stopped before, it
	/// lets go so too.
	pub end: Instant,
	/// How long it waits for another replica, if it finds none and reaches no mailbox: it
	/// lets go then, once it tried each mailbox, and each replica that states addresses.
	pub alone: Duration,
	/// How long it waits, once it synced with each replica it found, and tried those that
	/// state addresses and its mailboxes, for another to appear or a change to come: it
	/// lets go then.
	pub settle: Duration,
}

impl Until {
	/// How long it waits for another replica, by default.
	pub const ALONE: Duration = Duration::from_secs(15);

	/// How long it waits once it synced with each, by default.
	pub const SETTLE: Duration = Duration::from_secs(5);

	/// At `end` at the latest, with the waits of [`Until::ALONE`] and [`Until::SETTLE`].
	#[must_use]
	pub const fn at(end: Instant) -> Self {
		Self {
			end,
			alone: Self::ALONE,
			settle: Self::SETTLE,
		}
	}
}

/// Why a holder that [`hold_until`] runs let go of the sync role.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeldUntil {
	/// It synced with each replica it found and each mailbox it reached, and nothing came
	/// for a while.
	Settled,
	/// It found no other replica, and reached no mailbox, in time.
	Alone,
	/// Its time ended.
	Ended,
	/// It was stopped.
	Stopped,
}

/// What the holder of the sync role did, for the program to show.
#[derive(Debug)]
pub enum Held {
	/// Its endpoint started, on this port, or another than the one asked for, with why.
	Started {
		/// The port it takes connections on.
		port: Option<u16>,
		/// The port asked for, and why it was not had, if it took another.
		refused: Option<(u16, String)>,
	},
	/// It stopped its endpoint, as another program borrows the network.
	Lent,
	/// Its endpoint reached the relay that the replica states, through which other replicas
	/// reach it, or the relay refuses to forward for it, or it has been away from the relay
	/// for a while: told as that changes.
	Relay {
		/// The relay, as the replica states it.
		relay: String,
		/// Whether it reached it; if not, why, as far as it knows.
		reached: Result<(), RelayAway>,
	},
	/// It answered a sync that another replica started.
	Answered(Answered),
	/// It synced with another replica, which it connected to.
	Synced(SyncedWith),
	/// It synced with a mailbox that the replica uses, or tried to: one whose relay was not
	/// reached is a sync that failed, of that mailbox alone.
	Mailbox(MailboxSyncedWith),
	/// It checked a share of the replica's copies.
	Checked(CheckRun),
	/// It ran a pass of removals of the copies that the replica no longer keeps, or why it
	/// could not.
	Removed(Result<RemovalPass, NodeError>),
	/// It updated one of the person's backups that it found, or tried to.
	BackedUp(BackedUp),
	/// It made packs of files' old versions, or let go of what packs make spare, or why it could
	/// not ([`Library::tend_packs`]).
	Packed(Result<PacksTended, NodeError>),
	/// It made thumbnails of pictures that commits and live places recorded, or why it could not
	/// ([`Library::make_waiting_thumbnails`]).
	MadeThumbnails(Result<ThumbnailsMade, NodeError>),
	/// It made a pass of a live place that changed something there or in the space, or that
	/// failed: one that fails for the same reason again is not told.
	KeptInStep(LivePass),
	/// It repaired a space's log file or state file that a check or a read found damaged,
	/// or tried to ([`Library::repair_space`]): one that another program has open waits
	/// until none does, which is told once.
	Repaired {
		/// The space.
		space: SpaceId,
		/// What the repair made good, or why it failed.
		repaired: Result<Repair, NodeError>,
	},
	/// It repaired the database of small blobs, or tried to
	/// ([`Library::repair_small_blobs`]): while another program has it open it waits, which is
	/// told once.
	RepairedSmallBlobs(Result<RepairedBlobs, NodeError>),
	/// Something failed that passes, as when the process had no more files to open: the
	/// holder refuses what it cannot do meanwhile, and goes on. The same failure is told
	/// once, until the holder does all it does again. A pass that could sync with none of
	/// its mailboxes, as their records could not be read, tells why at each pass.
	Failed(NodeError),
}

/// An update of a backup that the holder of the sync role found.
#[derive(Debug)]
pub struct BackedUp {
	/// The backup.
	pub backup: Backup,
	/// Where it found it.
	pub folder: PathBuf,
	/// What the update did, or why it failed.
	pub updated: Result<BackupUpdate, NodeError>,
}

/// How often the holder looks for the person's backups: every 30 seconds.
const BACKUPS_LOOK: Duration = Duration::from_secs(30);

/// How long after its last update here the holder updates a backup that stays found, once
/// new changes came: an hour.
const BACKUP_AGAIN: u64 = 3_600_000;

/// How long after its last update here the holder updates a backup that stays found, if no
/// new change came, so that its checks go on: a day.
const BACKUP_IDLE: u64 = 86_400_000;

/// The most bytes of old versions that the holder packs for one file while the computer runs on
/// its battery: 64 MiB, a few seconds of work.
const PACK_ON_BATTERY: u64 = 64 << 20;

/// How long after the holder told the user's other replicas of drafts it tells them of others:
/// 5 minutes, as programs save again and again.
const TELL_AGAIN: Duration = Duration::from_mins(5);

/// How many times as long as it waits for changes to end the holder tends packs all the same,
/// once they came: with a check's wait of 5 minutes, an hour.
const PACKS_WAIT_TIMES: u32 = 12;

/// Where the holder of the sync role found one of the person's backups on this computer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FoundBackup {
	/// The folder where it last found it.
	pub folder: PathBuf,
	/// When it last updated it here, or tried to.
	pub updated: Option<u64>,
	/// How many changes the replica kept then.
	pub kept: Option<u64>,
}

/// What a look for backups found, and the updates it ran.
struct BackupLook {
	/// The backups found.
	present: BTreeSet<EntityId>,
	/// The updates run.
	updates: Vec<BackedUp>,
}

/// The replicas to connect to, the mailboxes to sync with after them, and the asks that
/// connecting answers.
type Due = (Vec<[u8; 32]>, BTreeSet<MailboxId>, Vec<i64>);

/// A sync that ended, on the thread that ran it, with how many changes the replica kept
/// as it began.
/// The syncs of a pass: with the replicas it connected to, and with the mailboxes, or why
/// none of those could start.
type PassSynced = (Vec<SyncedWith>, Result<Vec<MailboxSyncedWith>, NodeError>);

enum Finished {
	/// What was answered, or `None` if answering panicked; how many changes the replica kept
	/// as the sync began, or `None` for an exchange of blobs, which counts as no sync; and who
	/// called.
	Answered(Option<Box<Answered>>, Option<usize>, Caller),
	/// The syncs with the replicas it connected to, then with the mailboxes, or why none
	/// could start, and the asks they answer.
	Synced(Result<PassSynced, NodeError>, usize, Vec<i64>),
	/// A run of the checks of the replica's copies, or why it could not run.
	Checked(Result<CheckRun, NodeError>),
	/// A pass of removals, or why it could not run, with how many changes the replica kept
	/// as it began.
	Removed(Result<RemovalPass, NodeError>, usize),
	/// A look for the person's backups, with the updates it ran, or why it could not run.
	BackedUp(Result<BackupLook, NodeError>),
	/// A run of the work on packs.
	Packed(Result<PacksTended, NodeError>),
	/// A run over the pictures that waited for their thumbnails.
	MadeThumbnails(Result<ThumbnailsMade, NodeError>),
	/// The live places, after a run of the passes due, with those to tell of, or why none could
	/// run.
	KeptInStep(WatchedPlaces, Result<Vec<LivePass>, NodeError>),
}

/// Holds the sync role of a closed library's replica, and syncs it, as the technical design's section on the sync role
/// says, until `holding.stop` is set: runs its endpoint, on which it answers every replica
/// that connects, each sync on a thread of its own, with a library of its own; and connects
/// to the others, one at a time, as it takes the role, when one appears on the network,
/// a while after new changes came, made here or received, and when another program asks.
/// Each change sets off at most one sync with each other replica: one it synced with since
/// the change came is not synced with again. It runs no endpoint while another program
/// borrows the network. Beside the syncs, on a thread of its own, it checks a share of the
/// replica's copies whenever one is due, as `holding.check` paces it, and after a check that
/// found damage syncs with every replica it finds ([`Library::check_copies`]). A space whose
/// log file or state file a check or a read found damaged, in it or in another program that
/// shares the replica, it repairs between syncs, starting
/// nothing new until none runs, and then syncs with every replica it finds; one that another
/// program has open waits as long as checks do between looks ([`Library::repair_space`]).
/// `rng` makes randomness for each thread. `told` hears what it does.
///
/// # Errors
///
/// Returns an error if the library cannot be opened, the records cannot be written, or the
/// network cannot start; a sync that fails is in what `told` hears.
pub fn hold<R: CryptoRng + Send + 'static>(
	closed: &Closed,
	role: Role,
	holding: &Holding<'_>,
	rng: &(dyn Fn() -> R + Sync),
	told: &mut dyn FnMut(Held),
) -> Result<(), NodeError> {
	held(&closed.leaving_repairs(), role, holding, None, rng, told).map(|_| ())
}

/// Holds the sync role as [`hold`] does, but for a while, as `until` says, as a phone's app
/// does in the background, where it has little time: it only syncs, and never checks,
/// removes or backs up the replica's copies, nor repairs a space, which take long and are
/// left to the programs that hold the role for long. It lets go of the role by itself once
/// it synced with each replica it found, tried those that state addresses and its
/// mailboxes, and nothing came for [`Until::settle`]; once it found none and reached no
/// mailbox for [`Until::alone`]; or at [`Until::end`], or once `holding.stop` is set,
/// when the syncs under way end at their next message, as its endpoint closes their
/// connections. What those syncs received stays, as each change is kept as it comes.
/// Returns why it let go.
///
/// # Errors
///
/// As [`hold`].
pub fn hold_until<R: CryptoRng + Send + 'static>(
	closed: &Closed,
	role: Role,
	holding: &Holding<'_>,
	until: &Until,
	rng: &(dyn Fn() -> R + Sync),
	told: &mut dyn FnMut(Held),
) -> Result<HeldUntil, NodeError> {
	held(
		&closed.leaving_repairs(),
		role,
		holding,
		Some(until),
		rng,
		told,
	)
}

/// Holds the sync role, as [`hold`] does, or [`hold_until`] with `until`. `closed` leaves
/// repairs to it ([`Closed::leaving_repairs`]).
fn held<R: CryptoRng + Send + 'static>(
	closed: &Closed,
	role: Role,
	holding: &Holding<'_>,
	until: Option<&Until>,
	rng: &(dyn Fn() -> R + Sync),
	told: &mut dyn FnMut(Held),
) -> Result<HeldUntil, NodeError> {
	// Holding for a while, it only syncs.
	let upkeep = until.is_none();
	let mut state = holding.begin(closed, rng)?;
	// Set as the holder ends, even by an error, so that a check under way ends too.
	let ending_flag = AtomicBool::new(false);
	let ending = &ending_flag;
	let held = std::thread::scope(|scope| {
		let held = (|| -> Result<HeldUntil, NodeError> {
			let (finished, done) = mpsc::channel::<Finished>();
			// The failure that passes told last, until a step succeeds.
			let mut failing: Option<String> = None;
			loop {
				let why = state.letting_go(holding, until);
				let stopping = why.is_some();
				if let Some(why) = why
					&& state.idle()
				{
					return Ok(why);
				}
				// What the holder starts, then the syncs that others start. A failure that
				// passes in the first leaves the endpoint as it was, which goes on answering
				// and refusing.
				let started = start_work(
					&mut state,
					(scope, &finished),
					(closed, holding, rng, ending),
					(stopping, upkeep),
					told,
				);
				let whole = started.is_ok();
				let (starting, lend) = match started {
					Ok(started) => started,
					Err(error) => {
						passing(error, &mut failing, told)?;
						(!stopping, false)
					}
				};
				let answered = (|| -> Result<(), NodeError> {
					// A sync that another replica starts, if the holder answers it.
					match state.network.clone().filter(|_| !lend && starting) {
						Some(network) => answer_next(
							&mut state,
							&network,
							(scope, &finished),
							(closed, holding, rng),
							told,
						)?,
						None => std::thread::sleep(STEP),
					}
					while let Ok(ended) = done.try_recv() {
						state.ended(ended, holding, told)?;
					}
					Ok(())
				})();
				match answered {
					Ok(()) if whole => failing = None,
					Ok(()) => {}
					Err(error) => {
						passing(error, &mut failing, told)?;
						std::thread::sleep(STEP);
					}
				}
			}
		})();
		ending.store(true, Ordering::SeqCst);
		held
	});
	let cleared = state.records.clear_holder();
	drop(role);
	let why = held?;
	cleared.map(|()| why)
}

/// Starts what the holder starts, between the syncs that others start: repairs, a look for
/// backups, work on packs, a share of checks, the endpoint, a sync with a replica due one, and
/// a pass of removals, each but repairs on a thread of the scope, which tells `finished` once
/// it ends. Whether it starts new work, and whether the network is lent. Without `upkeep`, as a
/// holder for a while, it only syncs.
fn start_work<'scope, 'env, R: CryptoRng + Send + 'static>(
	state: &mut State,
	(scope, finished): (
		&'scope std::thread::Scope<'scope, 'env>,
		&mpsc::Sender<Finished>,
	),
	(closed, holding, rng, ending): (
		&'env Closed,
		&'env Holding<'env>,
		&'env (dyn Fn() -> R + Sync),
		&'env AtomicBool,
	),
	(stopping, upkeep): (bool, bool),
	told: &mut dyn FnMut(Held),
) -> Result<(bool, bool), NodeError> {
	let starting = !stopping && (!upkeep || !state.repairing(holding, told));
	if upkeep {
		state.keep_up(scope, (closed, holding, ending, rng), starting, finished);
	}
	let lend = state.tend_network(closed, holding, stopping, told)?;
	state.look(holding)?;
	state.watch_relay(told);
	// A sync to start, one at a time, while the network is not lent.
	if let Some(network) = state
		.network
		.clone()
		.filter(|_| !lend && starting && !state.connecting)
		&& let Some((due, mailboxes, asked)) = state.due()
	{
		state.connecting = true;
		state.running += 1;
		let (finished, kept) = (finished.clone(), state.holder.kept);
		// Those on the network it connects to there, the others at their addresses.
		let peers: Vec<crate::Replica> = state
			.holder
			.peers
			.iter()
			.filter(|peer| {
				peer.endpoint
					.is_some_and(|endpoint| due.contains(&endpoint))
			})
			.cloned()
			.collect();
		let found: BTreeSet<[u8; 32]> = due
			.iter()
			.filter(|endpoint| state.holder.present.contains_key(*endpoint))
			.copied()
			.collect();
		scope.spawn(move || {
			let synced = run_syncs(
				closed,
				&network,
				(peers, &found, &mailboxes),
				holding.now,
				rng,
			);
			let _ = finished.send(Finished::Synced(synced, kept, asked));
		});
	}
	// A pass of removals, when one is due and no sync to start is, as a sync of
	// its own: the replicas asked to prove their copies are connected to.
	if upkeep
		&& let Some(network) = state
			.network
			.clone()
			.filter(|_| !lend && starting && !state.connecting)
		&& Instant::now() >= state.remove_at
	{
		state.connecting = true;
		state.running += 1;
		let found: BTreeSet<[u8; 32]> = state.holder.present.keys().copied().collect();
		let unreached = state.holder.unreached.clone();
		let (finished, kept) = (finished.clone(), state.holder.kept);
		scope.spawn(move || {
			let reach = (&found, &unreached);
			let pass = run_removals(closed, &network, reach, (holding, ending), rng);
			let _ = finished.send(Finished::Removed(pass, kept));
		});
	}
	Ok((starting, lend))
}

/// Answers the next sync that another replica starts, if one comes within a step and the
/// holder admits it, on a thread of the scope, which tells `finished` once it ends; or
/// refuses it at once, and tells why.
fn answer_next<'scope, 'env, R: CryptoRng + Send + 'static>(
	state: &mut State,
	network: &Network,
	(scope, finished): (
		&'scope std::thread::Scope<'scope, 'env>,
		&mpsc::Sender<Finished>,
	),
	(closed, holding, rng): (
		&'env Closed,
		&'env Holding<'env>,
		&'env (dyn Fn() -> R + Sync),
	),
	told: &mut dyn FnMut(Held),
) -> Result<(), NodeError> {
	let Some(connection) = network.accept(Some(STEP))? else {
		return Ok(());
	};
	let endpoint = connection.peer();
	match state.admit(&connection) {
		Ok((caller, files)) => {
			state.running += 1;
			let finished = finished.clone();
			// The blobs that a sync left apart move after it, while changes may come here: the
			// sync alone tells what the other side has seen.
			let kept = (connection.protocol() == Protocol::Sync).then_some(state.holder.kept);
			scope.spawn(move || {
				let answered = catch_unwind(AssertUnwindSafe(|| {
					answer_connection(Some(closed), connection, holding.now, &mut rng())
				}))
				.ok()
				.map(Box::new);
				drop(files);
				let _ = finished.send(Finished::Answered(answered, kept, caller));
			});
		}
		Err((reason, error)) => {
			connection.end_with(&nibkeep_sync::end_message(reason));
			told(Held::Answered(Answered {
				endpoint,
				replica: None,
				synced: Err(error),
				refused: 0,
				deleted: Vec::new(),
			}));
		}
	}
	Ok(())
}

/// Tells of a failure that passes, such as the process's having no more files to open, once
/// until the holder does all it does again, after the last told, `failing`; returns any
/// other.
fn passing(
	error: NodeError,
	failing: &mut Option<String>,
	told: &mut dyn FnMut(Held),
) -> Result<(), NodeError> {
	if !error.may_pass() {
		return Err(error);
	}
	let text = error.to_string();
	if failing.as_ref() != Some(&text) {
		*failing = Some(text);
		told(Held::Failed(error));
	}
	Ok(())
}

/// Syncs with each of `peers` that was `found` on the network, one after the other, on a
/// library of its own ([`sync_with_found`]), and then with each of `mailboxes` that the
/// replica still uses ([`crate::sync_with_mailbox`]), which it records.
fn run_syncs<R: CryptoRng + Send + 'static>(
	closed: &Closed,
	network: &Network,
	(peers, found, mailboxes): (
		Vec<crate::Replica>,
		&BTreeSet<[u8; 32]>,
		&BTreeSet<MailboxId>,
	),
	now: &(dyn Fn() -> u64 + Sync),
	rng: &(dyn Fn() -> R + Sync),
) -> Result<PassSynced, NodeError> {
	catch_unwind(AssertUnwindSafe(|| {
		let mut library = retry_in_use(OPEN_WAIT, || closed.open())?;
		let synced = sync_with_found(&mut library, network, peers, found, now, &mut rng());
		// What the mailboxes fail at keeps back none of the syncs with replicas.
		let through = if mailboxes.is_empty() {
			Ok(Vec::new())
		} else {
			library.sync_records(rng()).and_then(|records| {
				sync_mailboxes_in(
					&mut library,
					network,
					Some(&records),
					Some(mailboxes),
					now,
					&mut rng(),
				)
			})
		};
		Ok((synced, through))
	}))
	.unwrap_or(Err(NodeError::Panicked))
}

/// Runs a share of the checks of the replica's copies, on a library of its own, until the
/// holder stops or `ending` is set ([`Library::check_copies`]).
fn run_checks<R: CryptoRng + Send + 'static>(
	closed: &Closed,
	holding: &Holding<'_>,
	ending: &AtomicBool,
	rng: &(dyn Fn() -> R + Sync),
) -> Result<CheckRun, NodeError> {
	catch_unwind(AssertUnwindSafe(|| {
		let mut library = retry_in_use(OPEN_WAIT, || closed.open())?;
		let records = library.sync_records(rng())?;
		let stop = || holding.stop.load(Ordering::SeqCst) || ending.load(Ordering::SeqCst);
		library.check_copies(&records, holding.now, holding.check, &stop)
	}))
	.unwrap_or(Err(NodeError::Panicked))
}

/// Looks for the person's backups on this computer, on a library of its own, and updates
/// each found that the last look, whose finds are `present`, did not find, or that was last
/// updated here an hour ago or more, until the holder stops or `ending` is set
/// ([`Library::update_backup`]).
fn run_backups<R: CryptoRng + Send + 'static>(
	closed: &Closed,
	holding: &Holding<'_>,
	ending: &AtomicBool,
	present: &BTreeSet<EntityId>,
	rng: &(dyn Fn() -> R + Sync),
) -> Result<BackupLook, NodeError> {
	catch_unwind(AssertUnwindSafe(|| {
		let mut library = retry_in_use(OPEN_WAIT, || closed.open())?;
		let records = library.sync_records(rng())?;
		let known = records.backup_folders()?;
		let remembered = known
			.iter()
			.map(|(backup, found)| (*backup, found.folder.clone()))
			.collect();
		let stop = || holding.stop.load(Ordering::SeqCst) || ending.load(Ordering::SeqCst);
		let mut look = BackupLook {
			present: BTreeSet::new(),
			updates: Vec::new(),
		};
		for (backup, folder) in library.find_backups_to_update(&remembered)? {
			look.present.insert(backup.id);
			let now = (holding.now)();
			let kept = library.changes_kept()?;
			let last = known.get(&backup.id);
			// Found anew, as when plugged in; an hour after its last update here once new
			// changes came, or a day after if none did. One that failed waits as long.
			let due = !present.contains(&backup.id)
				|| last.is_none_or(|last| {
					last.updated.is_none_or(|at| {
						let since = now.saturating_sub(at);
						since >= BACKUP_IDLE
							|| (since >= BACKUP_AGAIN && last.kept != u64::try_from(kept).ok())
					})
				});
			if !due || stop() {
				records.record_backup(backup.id, &folder, None)?;
				continue;
			}
			let updated = library.update_backup(&backup, &folder, holding.now, &stop);
			if !matches!(updated, Ok(None)) {
				records.record_backup(backup.id, &folder, Some(((holding.now)(), kept)))?;
			}
			match updated {
				// Another program updates it: the next look tries again.
				Ok(None) => {
					look.present.remove(&backup.id);
				}
				Ok(Some(update)) => look.updates.push(BackedUp {
					backup,
					folder,
					updated: Ok(update),
				}),
				Err(error) => look.updates.push(BackedUp {
					backup,
					folder,
					updated: Err(error),
				}),
			}
		}
		Ok(look)
	}))
	.unwrap_or(Err(NodeError::Panicked))
}

/// Runs a pass of removals of the copies that the replica no longer keeps, on a library of
/// its own, with the replicas `found` on the network and those at their addresses but the
/// `unreached`, reading no copy any further once the holder stops or `ending` is set
/// ([`remove_unkept`]).
fn run_removals<R: CryptoRng + Send + 'static>(
	closed: &Closed,
	network: &Network,
	reach: (&BTreeSet<[u8; 32]>, &BTreeSet<[u8; 32]>),
	(holding, ending): (&Holding<'_>, &AtomicBool),
	rng: &(dyn Fn() -> R + Sync),
) -> Result<RemovalPass, NodeError> {
	catch_unwind(AssertUnwindSafe(|| {
		let mut library = retry_in_use(OPEN_WAIT, || closed.open())?;
		let records = library.sync_records(rng())?;
		let stop = || holding.stop.load(Ordering::SeqCst) || ending.load(Ordering::SeqCst);
		remove_unkept(
			&mut library,
			network,
			&records,
			reach,
			(holding.now, &stop),
			&mut rng(),
		)
	}))
	.unwrap_or(Err(NodeError::Panicked))
}

/// Runs the passes of the places that are due, on a library of its own.
fn run_passes<R: CryptoRng + Send + 'static>(
	closed: &Closed,
	live: &mut WatchedPlaces,
	holding: &Holding<'_>,
	ending: &AtomicBool,
	rng: &(dyn Fn() -> R + Sync),
) -> Result<Vec<LivePass>, NodeError> {
	catch_unwind(AssertUnwindSafe(|| {
		let stop = || holding.stop.load(Ordering::SeqCst) || ending.load(Ordering::SeqCst);
		let began = Instant::now();
		let mut library = retry_in_use(OPEN_WAIT, || closed.open())?;
		let opened_in = began.elapsed();
		let running = (
			holding.now as &dyn Fn() -> u64,
			&stop as _,
			holding.git.as_ref(),
		);
		Ok(live.pass((&mut library, opened_in), running, &mut rng()))
	}))
	.unwrap_or(Err(NodeError::Panicked))
}

/// Makes the thumbnails that wait for it, on a library of its own
/// ([`Library::make_waiting_thumbnails`]), until the holder stops.
fn run_thumbnails<R: CryptoRng + Send + 'static>(
	closed: &Closed,
	thumbnailer: &Arc<dyn Thumbnailer>,
	(holding, ending): (&Holding<'_>, &AtomicBool),
	rng: &(dyn Fn() -> R + Sync),
) -> Result<ThumbnailsMade, NodeError> {
	catch_unwind(AssertUnwindSafe(|| {
		let stop = || holding.stop.load(Ordering::SeqCst) || ending.load(Ordering::SeqCst);
		let mut library = retry_in_use(OPEN_WAIT, || closed.open())?;
		library.make_thumbnails_with(Arc::clone(thumbnailer));
		library.make_waiting_thumbnails((holding.now, &stop), &mut rng())
	}))
	.unwrap_or(Err(NodeError::Panicked))
}

/// Tends the packs of the replica's files, on a library of its own ([`Library::tend_packs`]),
/// until the holder stops: a phone makes none, and a computer on its battery no large ones.
fn run_packs<R: CryptoRng + Send + 'static>(
	closed: &Closed,
	holding: &Holding<'_>,
	ending: &AtomicBool,
	rng: &(dyn Fn() -> R + Sync),
) -> Result<PacksTended, NodeError> {
	catch_unwind(AssertUnwindSafe(|| {
		let stop = || holding.stop.load(Ordering::SeqCst) || ending.load(Ordering::SeqCst);
		let mut library = retry_in_use(OPEN_WAIT, || closed.open())?;
		let records = library.sync_records(rng())?;
		let making = if crate::place::whereabouts(&records.directory).phone {
			None
		} else if crate::power::on_battery() {
			Some(PACK_ON_BATTERY)
		} else {
			Some(u64::MAX)
		};
		library.tend_packs(&records, making, (holding.now, &stop), &mut rng())
	}))
	.unwrap_or(Err(NodeError::Panicked))
}

/// What the holder's threads work with: the library, how the role is held, whether the holder
/// ends, and what makes their random numbers.
type Working<'a, R> = (
	&'a Closed,
	&'a Holding<'a>,
	&'a AtomicBool,
	&'a (dyn Fn() -> R + Sync),
);

/// The holder of the sync role as it runs.
struct State {
	/// A library of the replica's own, which tells when changes come into it.
	watch: Library,
	records: Records,
	holder: Holder,
	/// Its endpoint, while it runs one.
	network: Option<Arc<Network>>,
	/// Since when it holds the role.
	since: u64,
	/// How many syncs run, on threads of their own.
	running: usize,
	/// Whether it connects to replicas now: one sync at a time does.
	connecting: bool,
	/// The records' count of what other connections committed, as last read.
	version: i64,
	/// The asks to answer, and those that a sync under way answers.
	asks: Vec<(i64, Option<EntityId>)>,
	answering: BTreeSet<i64>,
	/// Whether a check of the replica's copies runs, on a thread of its own.
	checking: bool,
	/// When to look next whether checks are due.
	check_at: Instant,
	/// When to run the next pass of removals.
	remove_at: Instant,
	/// Whether a look for the person's backups runs, on a thread of its own.
	backing_up: bool,
	/// When packs are to be tended.
	packs: PacksDue,
	/// When passes of the places are to be made.
	live: PassesDue,
	/// When thumbnails are to be made of the pictures that wait for them.
	pictures: PicturesDue,
	/// When the user's other replicas are to be told of drafts.
	drafts: DraftsDue,
	/// When to look for backups next.
	backups_at: Instant,
	/// The backups that the last look found.
	backups_present: BTreeSet<EntityId>,
	/// When to try again to repair the spaces found damaged that another program had open.
	repair_at: Instant,
	/// The spaces whose repair waits for another program, which the program was told of, and
	/// `None` for the database of small blobs.
	repair_waits: BTreeSet<Option<SpaceId>>,
	/// Who may call the endpoint to sync, as the library last said.
	callers: Callers,
	/// The syncs that other replicas started which it answers.
	answers: Answers,
	/// How its endpoint stands with the relay that the replica states.
	relay: RelayWatch,
	/// When it took the role.
	began: Instant,
	/// The replicas, by endpoint, that a sync with ended since it took the role, whatever
	/// it did, but for those not reached at the addresses that they state.
	tried: BTreeSet<[u8; 32]>,
	/// When it last reached a replica or a mailbox, if it did since it took the role.
	reached: Option<Instant>,
	/// When the last sync ended, or the role was taken.
	last: Instant,
	/// When it closed its endpoint's connections, as a holder for a while does as it lets
	/// go.
	cut: Option<Instant>,
}

/// How the holder's endpoint stands with the relay that the replica states, and what the
/// holder told of it.
#[derive(Default)]
struct RelayWatch {
	/// The relay.
	relay: Option<String>,
	/// Since when the endpoint has been away from it, with no answer.
	away_since: Option<Instant>,
	/// What the holder told last of it.
	told: Option<ToldOfRelay>,
}

/// What a holder told of its relay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ToldOfRelay {
	/// That it reached it.
	Reached,
	/// That the relay does not forward for it.
	Refused,
	/// That it has been away from it for a while.
	Away,
}

impl RelayWatch {
	/// Takes in how the endpoint stands at `now` with `relay`, which the replica states:
	/// what to tell of it, if that changed. A relay that refuses is told at once, as it
	/// answered, and one that does not answer once it has not for [`RELAY_PATIENCE`].
	fn see(&mut self, relay: String, state: RelayState, now: Instant) -> Option<Held> {
		if self.relay.as_ref() != Some(&relay) {
			*self = Self {
				relay: Some(relay.clone()),
				away_since: None,
				told: None,
			};
		}
		let (tells, reached) = match state {
			RelayState::Connected => (ToldOfRelay::Reached, Ok(())),
			RelayState::Refused(reason) => (ToldOfRelay::Refused, Err(RelayAway::Refused(reason))),
			RelayState::Connecting | RelayState::Failed(_) => {
				let away_since = *self.away_since.get_or_insert(now);
				if now.duration_since(away_since) < RELAY_PATIENCE {
					return None;
				}
				let why = match state {
					RelayState::Failed(why) => why,
					_ => "no answer that this device trusts".to_owned(),
				};
				(ToldOfRelay::Away, Err(RelayAway::NotReached(why)))
			}
		};
		if tells != ToldOfRelay::Away {
			self.away_since = None;
		}
		if self.told == Some(tells) {
			return None;
		}
		self.told = Some(tells);
		Some(Held::Relay { relay, reached })
	}
}

/// When the holder makes the thumbnails that wait: once what came is quiet, as the pictures of
/// a commit or a pass are noted after its changes.
struct PicturesDue {
	/// Whether they are made now, on a thread of its own.
	running: bool,
	/// When to look whether pictures wait, if something came or a run failed.
	look_at: Option<Instant>,
}

impl PicturesDue {
	/// As the holder begins, which looks once for what waits from before.
	fn new() -> Self {
		Self {
			running: false,
			look_at: Some(Instant::now()),
		}
	}

	/// Notes that changes came, after which it waits for `quiet`.
	fn came(&mut self, quiet: Duration) {
		self.look_at.get_or_insert(Instant::now() + quiet);
	}

	/// Whether a run begins now, as pictures wait in `library`.
	fn begins(&mut self, library: &Library) -> bool {
		if self.running || self.look_at.is_none_or(|at| Instant::now() < at) {
			return false;
		}
		self.look_at = None;
		self.running = library.pictures_wait().unwrap_or(false);
		self.running
	}

	/// Notes that a run ended. One that failed is made again after `wait`.
	fn ended(&mut self, made: &Result<ThumbnailsMade, NodeError>, wait: Duration) {
		self.running = false;
		if made.is_err() {
			self.look_at = Some(Instant::now() + wait);
		}
	}
}

/// When the holder tells the user's other replicas of what programs saved in places by commits
/// ([technical design: drafts on the person's other devices]): once that is quiet, and not too
/// often. A commit is told of as any change is.
///
/// [technical design: drafts on the person's other devices]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#1511-drafts-on-the-persons-other-devices
struct DraftsDue {
	/// Since when something may have been saved that they were not told of.
	since: Option<Instant>,
	/// When they are told of it at the earliest.
	at: Instant,
}

impl DraftsDue {
	fn new() -> Self {
		Self {
			since: None,
			at: Instant::now(),
		}
	}

	/// Notes that something may have been saved.
	fn came(&mut self) {
		self.since.get_or_insert(Instant::now());
	}

	/// Whether they are to be told now, as `library` has drafts that they were not told of,
	/// `quiet` after the first came.
	fn begins(&mut self, library: &Library, quiet: Duration) -> bool {
		let now = Instant::now();
		if now < self.at || self.since.is_none_or(|since| now < since + quiet) {
			return false;
		}
		match library.has_drafts_to_tell() {
			// Another program works in the places.
			Ok(None) => {
				self.since = Some(now);
				false
			}
			Ok(Some(true)) => {
				self.since = None;
				self.at = now + TELL_AGAIN;
				true
			}
			Ok(Some(false)) | Err(_) => {
				self.since = None;
				false
			}
		}
	}
}

/// When the holder tends packs: once what came is quiet.
struct PacksDue {
	/// Whether they are tended now, on a thread of its own.
	running: bool,
	/// Since when what came waits for that, if anything did, and when it came last.
	since: Option<Instant>,
	last: Instant,
	/// When to tend them though nothing comes, as the last run left something for later.
	again: Option<Instant>,
}

impl PacksDue {
	/// As the holder begins, which looks once for what came before.
	fn new() -> Self {
		let now = Instant::now();
		Self {
			running: false,
			since: Some(now),
			last: now,
			again: None,
		}
	}

	/// Notes that something came that packs may be made of, or that one may be.
	fn came(&mut self) {
		self.last = Instant::now();
		self.since.get_or_insert(self.last);
	}

	/// Whether they are to be tended now: once nothing came for `wait`, or for some times that
	/// long after the first of what did. If they are, it begins.
	fn begins(&mut self, wait: Duration) -> bool {
		if self.running {
			return false;
		}
		let now = Instant::now();
		let due = self.again.is_some_and(|at| now >= at)
			|| self.since.is_some_and(|since| {
				now >= self.last + wait || now >= since + wait * PACKS_WAIT_TIMES
			});
		if due {
			self.running = true;
			self.since = None;
			self.again = None;
		}
		due
	}

	/// Notes that a run ended. One that failed, as another program had the library, is tried
	/// again after `wait`.
	fn ended(&mut self, tended: &Result<PacksTended, NodeError>, wait: Duration) {
		self.running = false;
		let again = (tended.as_ref()).map_or(Some(wait), |tended| tended.again);
		self.again = again.map(|again| Instant::now() + again);
	}
}

impl Holding<'_> {
	/// The holder as it begins, once it recorded its endpoint, and itself as the holder.
	fn begin<R: CryptoRng + Send + 'static>(
		&self,
		closed: &Closed,
		rng: &(dyn Fn() -> R + Sync),
	) -> Result<State, NodeError> {
		// Closed at once, so that what it records commits now: the library kept open only
		// reads, and never holds a burst of changes, which would hold up the other programs'
		// changes.
		retry_in_use(OPEN_WAIT, || closed.open())?.record_own_endpoint((self.now)(), &mut rng())?;
		let watch = retry_in_use(OPEN_WAIT, || closed.open())?;
		let records = watch.sync_records(rng())?;
		let since = (self.now)();
		let state = Self::state(watch, records, self, since)?;
		state.records.clear_holder()?;
		state.records.set_holder(self.program, None, since)?;
		Ok(state)
	}

	fn state(
		watch: Library,
		records: Records,
		holding: &Self,
		since: u64,
	) -> Result<State, NodeError> {
		Ok(State {
			holder: Holder::new(&watch, holding)?,
			callers: watch.callers(),
			version: records.version()?,
			asks: records.open_asks()?,
			watch,
			records,
			network: None,
			since,
			running: 0,
			connecting: false,
			answering: BTreeSet::new(),
			checking: false,
			check_at: Instant::now() + holding.check.wait,
			remove_at: Instant::now() + holding.check.wait,
			backing_up: false,
			packs: PacksDue::new(),
			live: PassesDue::new(),
			pictures: PicturesDue::new(),
			drafts: DraftsDue::new(),
			backups_at: Instant::now(),
			backups_present: BTreeSet::new(),
			repair_at: Instant::now(),
			repair_waits: BTreeSet::new(),
			answers: Answers::default(),
			relay: RelayWatch::default(),
			began: Instant::now(),
			tried: BTreeSet::new(),
			reached: None,
			last: Instant::now(),
			cut: None,
		})
	}
}

impl State {
	/// Whether no sync, check, look for backups, work on packs or thumbnails, or pass of live
	/// places runs.
	const fn idle(&self) -> bool {
		self.running == 0
			&& !self.checking
			&& !self.backing_up
			&& !self.packs.running
			&& !self.pictures.running
			&& !self.live.is_running()
	}

	/// Starts what the holder does besides syncing and is due, each on a thread of its own,
	/// which says through `finished` what it did: nothing unless it is `starting` things.
	fn keep_up<'scope, R: CryptoRng + Send + 'static>(
		&mut self,
		scope: &'scope std::thread::Scope<'scope, '_>,
		(closed, holding, ending, rng): Working<'scope, R>,
		starting: bool,
		finished: &mpsc::Sender<Finished>,
	) {
		// A look for the person's backups, which updates those found.
		if let Some(present) = self.backups_due(!starting) {
			let finished = finished.clone();
			scope.spawn(move || {
				let look = run_backups(closed, holding, ending, &present, rng);
				let _ = finished.send(Finished::BackedUp(look));
			});
		}
		// Packs to read back and to make, once what came is quiet.
		if starting && self.packs.begins(holding.check.wait) {
			let finished = finished.clone();
			scope.spawn(move || {
				let tended = run_packs(closed, holding, ending, rng);
				let _ = finished.send(Finished::Packed(tended));
			});
		}
		// Pictures that commits and live places recorded, which wait for their thumbnails.
		if starting
			&& let Some(thumbnailer) = &holding.thumbnailer
			&& self.pictures.begins(&self.watch)
		{
			let finished = finished.clone();
			scope.spawn(move || {
				let made = run_thumbnails(closed, thumbnailer, (holding, ending), rng);
				let _ = finished.send(Finished::MadeThumbnails(made));
			});
		}
		// Places in which something changed, or live ones for which something came.
		if starting && let Some(mut live) = self.live.begins(&self.watch) {
			let finished = finished.clone();
			scope.spawn(move || {
				let passes = run_passes(closed, &mut live, holding, ending, rng);
				let _ = finished.send(Finished::KeptInStep(live, passes));
			});
		}
		// A share of the replica's copies to check, when one is due.
		if starting && !self.checking && Instant::now() >= self.check_at {
			self.checking = true;
			let finished = finished.clone();
			scope.spawn(move || {
				let checked = run_checks(closed, holding, ending, rng);
				let _ = finished.send(Finished::Checked(checked));
			});
		}
	}

	/// Why the holder lets go of the role now, if it does: once stopped, or for a holder for
	/// a while, as `until` says. Holding for a while, the syncs under way end at once then.
	fn letting_go(&mut self, holding: &Holding<'_>, until: Option<&Until>) -> Option<HeldUntil> {
		let why = if holding.stop.load(Ordering::SeqCst) {
			Some(HeldUntil::Stopped)
		} else {
			until.and_then(|until| self.until(until, Instant::now()))
		};
		if why.is_some() && until.is_some() {
			self.cut();
		}
		why
	}

	/// Why a holder for a while, as `until` says, lets go now, if it does: at its end; or,
	/// with no sync under way, asked for or still to start by itself, once it found no other
	/// replica and reached no mailbox in time, or synced with each it found and nothing came
	/// for a while.
	fn until(&self, until: &Until, now: Instant) -> Option<HeldUntil> {
		if now >= until.end {
			return Some(HeldUntil::Ended);
		}
		if !self.idle() || self.connecting || !self.asks.is_empty() || self.holder.awaits() {
			return None;
		}
		if self.holder.present.is_empty() && self.reached.is_none() {
			return (now >= self.began + until.alone).then_some(HeldUntil::Alone);
		}
		// One that appeared is connected to after its wait, and a change that came is
		// passed on once the changes are quiet.
		let synced = self
			.holder
			.present
			.keys()
			.all(|endpoint| self.tried.contains(endpoint));
		(synced && self.holder.grew.is_none() && now >= self.last + until.settle)
			.then_some(HeldUntil::Settled)
	}

	/// Closes the connections of its endpoint, once, so that the syncs under way end at
	/// their next message.
	fn cut(&mut self) {
		if self.cut.is_none()
			&& let Some(network) = &self.network
		{
			network.close_connections();
			self.cut = Some(Instant::now());
		}
	}

	/// Whether a repair is due: a check or a read, in this program or another, found a space or
	/// the database of small blobs damaged, and the last try to repair it, if any, waited out its
	/// time. One that is due runs once the holder is idle, and nothing new starts meanwhile.
	fn repairing(&mut self, holding: &Holding<'_>, told: &mut dyn FnMut(Held)) -> bool {
		let due = Instant::now() >= self.repair_at
			&& (self.watch.small_blobs_damaged() || !self.watch.damage_found().is_empty());
		if due && self.idle() {
			self.repair(holding, told);
		}
		due
	}

	/// Repairs the spaces found damaged, and the database of small blobs, and tells what each
	/// repair did. A repair asks for a sync with every replica found, which brings back what it
	/// lost, as another program's does. What another program has open, or a repair that failed,
	/// is tried again after a wait.
	fn repair(&mut self, holding: &Holding<'_>, told: &mut dyn FnMut(Held)) {
		let blobs = (self.watch.small_blobs_damaged()).then(|| self.watch.repair_small_blobs());
		let repairs = self.watch.repair_found();
		self.repair_at = Instant::now() + holding.check.wait;
		// A repair that waits for another program is told once, not at each try.
		let mut is_new = |of: Option<SpaceId>, waits: bool| {
			if waits {
				self.repair_waits.insert(of)
			} else {
				self.repair_waits.remove(&of);
				true
			}
		};
		if let Some(repaired) = blobs
			&& is_new(None, repaired.as_ref().is_err_and(NodeError::in_use))
		{
			told(Held::RepairedSmallBlobs(repaired));
		}
		for (space, repaired) in repairs {
			if is_new(Some(space), repaired.as_ref().is_err_and(NodeError::in_use)) {
				told(Held::Repaired { space, repaired });
			}
		}
	}

	/// Whether a look for the person's backups is due, not while the holder stops: if it
	/// is, the backups that the last look found, as it begins.
	fn backups_due(&mut self, stopping: bool) -> Option<BTreeSet<EntityId>> {
		if stopping || self.backing_up || Instant::now() < self.backups_at {
			return None;
		}
		self.backing_up = true;
		Some(self.backups_present.clone())
	}

	/// Stops the endpoint while another program borrows the network, or the role is let
	/// go, once the syncs under way end, and starts it again after. Returns whether the
	/// network is lent.
	fn tend_network(
		&mut self,
		closed: &Closed,
		holding: &Holding<'_>,
		stopping: bool,
		told: &mut dyn FnMut(Held),
	) -> Result<bool, NodeError> {
		let lend = lent(closed)?;
		if (lend || stopping) && self.network.is_some() && self.running == 0 {
			self.network = None;
			self.records.set_holder(holding.program, None, self.since)?;
			if lend {
				told(Held::Lent);
			}
		}
		if !lend && !stopping && self.network.is_none() {
			let started = Arc::new(self.watch.network(holding.network)?);
			for (peer, addresses) in &holding.known {
				started.remember(*peer, addresses, None);
			}
			started.know(self.callers.endpoints().clone());
			self.records
				.set_holder(holding.program, started.port(), self.since)?;
			// A program that borrowed the network meanwhile may have read the record of
			// none, from before: the endpoint goes again before it takes a connection.
			if lent(closed)? {
				drop(started);
				self.records.set_holder(holding.program, None, self.since)?;
				return Ok(true);
			}
			told(Held::Started {
				port: started.port(),
				refused: started
					.port_refused()
					.map(|(port, why)| (port, why.to_owned())),
			});
			self.network = Some(started);
			self.holder.taken(Instant::now());
		}
		Ok(lend)
	}

	/// Looks at what other programs ask, what came into the replica, and who is on the
	/// network.
	fn look(&mut self, holding: &Holding<'_>) -> Result<(), NodeError> {
		let moved = self.records.version()?;
		if moved != self.version {
			self.version = moved;
			self.asks = self.records.open_asks()?;
			let answering = &self.answering;
			self.asks.retain(|(ask, _)| !answering.contains(ask));
		}
		if self.watch.catch_up()? {
			self.took_in()?;
			self.holder
				.counted(self.watch.changes_kept()?, Instant::now());
			self.packs.came();
			self.pictures.came(holding.quiet);
			self.live.came();
		}
		if self.drafts.begins(&self.watch, holding.quiet) {
			self.holder.tell();
		}
		if let Some(network) = &self.network {
			let now = (holding.now)();
			for (replica, present) in self.holder.look(network, Instant::now()) {
				self.records.record_presence(replica, present, now)?;
			}
		}
		Ok(())
	}

	/// Follows what changes that came into the replica may change: its peers and their
	/// addresses, who may call, and the relay that the replica states. Wherever the holder
	/// takes changes in, so that none is passed over.
	fn took_in(&mut self) -> Result<(), NodeError> {
		self.holder.peers = self.watch.peers()?;
		self.holder.mailboxes = in_use(&self.watch);
		self.refresh_callers();
		if let Some(network) = &self.network {
			self.watch.follow_relay(network)?;
		}
		Ok(())
	}

	/// Tells when the endpoint reaches the relay that the replica states, when the relay
	/// refuses it, and when it has been away from it for [`RELAY_PATIENCE`], as it took it or
	/// lost it.
	fn watch_relay(&mut self, told: &mut dyn FnMut(Held)) {
		let Some((relay, state)) = self
			.network
			.as_ref()
			.and_then(|network| network.relay_state())
		else {
			self.relay = RelayWatch::default();
			return;
		};
		if let Some(held) = self.relay.see(relay, state, Instant::now()) {
			told(held);
		}
	}

	/// The replicas to connect to now, the mailboxes to sync with after them, and the asks
	/// that connecting answers, if there are any: those asked for, or else those that
	/// [`Holder::due`] and [`Holder::mailboxes_due`] say.
	fn due(&mut self) -> Option<Due> {
		let asked: Option<BTreeSet<EntityId>> = if self.asks.is_empty() {
			None
		} else if self.asks.iter().any(|(_, replica)| replica.is_none()) {
			Some(self.holder.peers.iter().map(|peer| peer.id).collect())
		} else {
			Some(
				self.asks
					.iter()
					.filter_map(|(_, replica)| *replica)
					.collect(),
			)
		};
		let all = self.asks.iter().any(|(_, replica)| replica.is_none());
		let now = Instant::now();
		let mailboxes = self.holder.mailboxes_due(all, now);
		let due = self.holder.due(asked.as_ref(), now);
		if due.is_empty() && mailboxes.is_empty() && self.asks.is_empty() {
			return None;
		}
		let asked: Vec<i64> = self.asks.drain(..).map(|(ask, _)| ask).collect();
		self.answering.extend(asked.iter().copied());
		Some((due, mailboxes, asked))
	}

	/// Reads again who may call the endpoint, as changes came, and tells the endpoint.
	fn refresh_callers(&mut self) {
		self.callers = self.watch.callers();
		if let Some(network) = &self.network {
			network.know(self.callers.endpoints().clone());
		}
	}

	/// Whether to answer a connection that another endpoint opened, before the library is
	/// opened for it: one to sync from a replica that a space held here lists, as its
	/// endpoint or the key that its hello proves says, or from a new device that a recovery
	/// code introduces; while there is a place for it among the [`Answers`], and the process
	/// has files to spare. If it does, whom it counts the sync for and the files that the sync
	/// takes, until it ends; if not, what to tell the other side, and why.
	fn admit(
		&mut self,
		connection: &Connection,
	) -> Result<(Caller, FilesTaken), (Reason, NodeError)> {
		// A sync, or the blobs that a sync left apart, which counts as one.
		if !matches!(connection.protocol(), Protocol::Sync | Protocol::Blob) {
			return Err((Reason::Busy, NodeError::Sync(SyncError::NotAReplica)));
		}
		let caller = if let Some(caller) = self.callers.at_endpoint(&connection.peer()) {
			caller
		} else {
			let refused = |error| (Reason::Refused, NodeError::Sync(error));
			let first = connection.first_message();
			let first = first.ok_or_else(|| refused(SyncError::NotAReplica))?;
			let (key, listings) = nibkeep_sync::hello_of(first, connection).map_err(refused)?;
			(self.callers.admits(&key, &listings)).ok_or_else(|| refused(SyncError::NotAReplica))?
		};
		let files = (self.answers.has_place(&caller))
			.then(|| FilesTaken::take(answer_files(self.callers.spaces())))
			.flatten()
			.ok_or((Reason::Busy, NodeError::TooManySyncs))?;
		self.answers.begin(caller);
		Ok((caller, files))
	}

	/// Notes what a sync that ended no longer holds, before what may fail: an answer's
	/// place, or the connecting and the asks it answers.
	fn no_longer_waits(&mut self, ended: &Finished) {
		match ended {
			Finished::Answered(_, _, caller) => self.answers.end(caller),
			Finished::Synced(_, _, asked) => {
				self.connecting = false;
				for ask in asked {
					self.answering.remove(ask);
				}
			}
			_ => {}
		}
	}

	/// Takes in the end of a pass of removals: records the syncs that it ran, and when the
	/// next is due.
	fn pass_ended(
		&mut self,
		(pass, kept): (Result<RemovalPass, NodeError>, usize),
		holding: &Holding<'_>,
		told: &mut dyn FnMut(Held),
	) -> Result<(), NodeError> {
		let now = (holding.now)();
		self.connecting = false;
		// A pass that had room for no more is followed by another soon.
		let soon = matches!(&pass, Ok(pass) if pass.removed.more && pass.removed.copies + pass.removed.packed > 0);
		self.remove_at = Instant::now()
			+ if soon {
				REMOVE_SOON
			} else {
				holding.check.wait
			};
		if let Ok(pass) = &pass {
			for with in pass.synced.iter().filter(|with| tried(with)) {
				let Some(endpoint) = with.replica.endpoint else {
					continue;
				};
				// One not reached at its addresses is away, as for a sync.
				if matches!(with.synced, Err(NodeError::NotReached { .. })) {
					self.holder.unreached.insert(endpoint);
					continue;
				}
				let counted = counts(&with.synced);
				self.holder.synced(endpoint, &counted, kept);
				self.records.record_sync(with.replica.id, now, counted)?;
			}
		}
		told(Held::Removed(pass));
		Ok(())
	}

	/// Notes a look for the person's backups that ended, and tells of those it updated.
	fn looked_for_backups(
		&mut self,
		look: Result<BackupLook, NodeError>,
		told: &mut dyn FnMut(Held),
	) {
		self.backing_up = false;
		self.backups_at = Instant::now() + BACKUPS_LOOK;
		if let Ok(look) = look {
			self.backups_present = look.present;
			for update in look.updates {
				told(Held::BackedUp(update));
			}
		}
	}

	/// Notes how syncs with other replicas ended, records those that were tried, and tells of
	/// them. `kept` is how many changes the replica kept before them.
	fn replicas_synced(
		&mut self,
		synced: Vec<SyncedWith>,
		kept: usize,
		now: u64,
		told: &mut dyn FnMut(Held),
	) -> Result<(), NodeError> {
		for with in synced {
			if let Some(endpoint) = with.replica.endpoint
				&& !matches!(with.synced, Err(NodeError::NotReached { .. }))
			{
				self.tried.insert(endpoint);
			}
			if !tried(&with) {
				continue;
			}
			// One not reached at its addresses is away: told, as why may be the
			// address, but not recorded as a sync that failed.
			if matches!(with.synced, Err(NodeError::NotReached { .. })) {
				if let Some(endpoint) = with.replica.endpoint {
					self.holder.unreached.insert(endpoint);
				}
				told(Held::Synced(with));
				continue;
			}
			self.reached = Some(self.last);
			if let Some(endpoint) = with.replica.endpoint {
				let counted = counts(&with.synced);
				self.holder.synced(endpoint, &counted, kept);
				self.records.record_sync(with.replica.id, now, counted)?;
			}
			told(Held::Synced(with));
		}
		Ok(())
	}

	/// Notes a sync that ended: records it, tells the program, and answers the asks it
	/// answers.
	fn ended(
		&mut self,
		ended: Finished,
		holding: &Holding<'_>,
		told: &mut dyn FnMut(Held),
	) -> Result<(), NodeError> {
		if let Finished::BackedUp(look) = ended {
			self.looked_for_backups(look, told);
			return Ok(());
		}
		if let Finished::Packed(tended) = ended {
			self.packs.ended(&tended, holding.check.wait);
			told(Held::Packed(tended));
			return Ok(());
		}
		if let Finished::MadeThumbnails(made) = ended {
			self.pictures.ended(&made, holding.check.wait);
			told(Held::MadeThumbnails(made));
			return Ok(());
		}
		if let Finished::KeptInStep(live, passes) = ended {
			if (self.live).ended(live, passes.is_ok(), holding.check.wait) {
				self.drafts.came();
			}
			(passes.into_iter().flatten()).for_each(|pass| told(Held::KeptInStep(pass)));
			return Ok(());
		}
		if let Finished::Checked(checked) = ended {
			self.checking = false;
			// After a run that ended at its time, the next waits out the rest it owes.
			let wait = match &checked {
				Ok(run) if run.more => run.rest,
				_ => holding.check.wait,
			};
			self.check_at = Instant::now() + wait;
			if let Ok(run) = checked {
				told(Held::Checked(run));
			}
			return Ok(());
		}
		self.running -= 1;
		let now = (holding.now)();
		if let Finished::Removed(pass, kept) = ended {
			return self.pass_ended((pass, kept), holding, told);
		}
		self.no_longer_waits(&ended);
		self.last = Instant::now();
		// Blobs came too, maybe, which tell nothing to the watch.
		self.packs.came();
		self.live.synced();
		// What the sync brought counts as having come before its end, and what another
		// program changed meanwhile, such as the relay that the replica states, is followed.
		if self.watch.catch_up()? {
			self.took_in()?;
		}
		self.holder
			.counted(self.watch.changes_kept()?, Instant::now());
		match ended {
			Finished::Answered(None, ..)
			| Finished::Checked(_)
			| Finished::Removed(..)
			| Finished::Packed(_)
			| Finished::MadeThumbnails(_)
			| Finished::KeptInStep(..)
			| Finished::BackedUp(_) => {}
			Finished::Answered(Some(answered), kept, _) => {
				self.tried.insert(answered.endpoint);
				self.reached = Some(self.last);
				if let (Some(replica), Some(kept)) = (&answered.replica, kept) {
					let synced = counts(&answered.synced);
					self.holder.synced(answered.endpoint, &synced, kept);
					self.records.record_sync(replica.id, now, synced)?;
				}
				told(Held::Answered(*answered));
			}
			Finished::Synced(Err(_), ..) => {
				// None could start, as the library could not be opened: the asks wait for
				// the next sync, as they are read again.
				self.version = self.version.wrapping_sub(1);
			}
			Finished::Synced(Ok((synced, through)), kept, asked) => {
				self.replicas_synced(synced, kept, now, told)?;
				// The mailboxes that failed all at once are synced at the next pass.
				match through {
					Ok(through) => {
						for with in through {
							self.holder.mailbox_synced(&with, kept);
							if !matches!(with.synced, Err(NodeError::NotReached { .. })) {
								self.reached = Some(self.last);
							}
							told(Held::Mailbox(with));
						}
					}
					Err(error) => told(Held::Failed(error)),
				}
				for ask in asked {
					self.records.answer(ask, now)?;
				}
			}
		}
		Ok(())
	}
}

/// Whether a sync with another replica was tried: those not found are not told of; nor those
/// that refused, as a program there only connects, as one that syncs once connects to this
/// one itself: no sync failed.
#[must_use]
pub fn tried(with: &SyncedWith) -> bool {
	!matches!(
		with.synced,
		Err(NodeError::NotFound | NodeError::Network(NetError::Refused))
	)
}

/// What a sync brought and sent, or why it failed.
fn counts(synced: &Result<nibkeep_sync::Synced, NodeError>) -> Result<(usize, usize), String> {
	match synced {
		Ok(synced) => Ok(synced
			.spaces
			.iter()
			.fold((0, 0), |(received, sent), space| {
				(received + space.received.changes, sent + space.sent.changes)
			})),
		Err(error) => Err(error.to_string()),
	}
}

/// What the holder keeps track of, to tell when to connect to whom.
struct Holder {
	/// The user's other replicas.
	peers: Vec<crate::Replica>,
	/// How many changes the replica keeps, as last counted.
	kept: usize,
	/// When the count last grew, if it did since the replicas behind were synced with.
	grew: Option<Instant>,
	/// How many changes the replica kept after its last sync with each other replica, by
	/// endpoint: a replica behind the count now has not seen every change.
	synced: BTreeMap<[u8; 32], usize>,
	/// The replicas on the network, by endpoint, and when each appeared, until the holder
	/// synced with it, or it connected.
	present: BTreeMap<[u8; 32], Option<Instant>>,
	/// The user's own replicas, by endpoint, that are to be told of drafts.
	telling: BTreeSet<[u8; 32]>,
	/// When the holder took the role, until it synced with all it found then.
	taken: Option<Instant>,
	/// When it last synced with each other replica, by endpoint, or tried to at its
	/// addresses.
	tried: BTreeMap<[u8; 32], Instant>,
	/// The replicas that state addresses and that the last try did not reach there, by
	/// endpoint: new changes alone do not send the holder to them again.
	unreached: BTreeSet<[u8; 32]>,
	quiet: Duration,
	appear_wait: Duration,
	/// A source of jitter for the wait after a replica appears.
	jitter: u64,
	/// The mailboxes that the replica uses, by ID.
	mailboxes: BTreeSet<MailboxId>,
	/// When it last began a sync with each mailbox, by ID.
	began: BTreeMap<MailboxId, Instant>,
	/// How many changes the replica kept after its last sync with each mailbox, by ID, as
	/// for the other replicas.
	seen: BTreeMap<MailboxId, usize>,
	/// When the count of changes last grew.
	changed: Option<Instant>,
}

/// The mailboxes that a library's replica uses, by ID; none if the personal space cannot be
/// read, as the next change taken in reads them again.
fn in_use(library: &Library) -> BTreeSet<MailboxId> {
	library
		.mailboxes_in_use()
		.unwrap_or_default()
		.into_iter()
		.map(|used| used.mailbox)
		.collect()
}

impl Holder {
	fn new(library: &Library, holding: &Holding<'_>) -> Result<Self, NodeError> {
		Ok(Self {
			peers: library.peers()?,
			kept: library.changes_kept()?,
			grew: None,
			synced: BTreeMap::new(),
			present: BTreeMap::new(),
			telling: BTreeSet::new(),
			taken: None,
			tried: BTreeMap::new(),
			unreached: BTreeSet::new(),
			quiet: holding.quiet,
			appear_wait: holding.appear_wait,
			jitter: u64::from_le_bytes(library.endpoint()[..8].try_into().unwrap_or_default()),
			mailboxes: in_use(library),
			began: BTreeMap::new(),
			seen: BTreeMap::new(),
			changed: None,
		})
	}

	/// The mailboxes to sync with now, which it notes as begun: on the occasions on which it
	/// connects to a replica at the addresses that it states (sync specification, section
	/// 5): once the while after the role is taken is over, if it has not synced with one
	/// since; five minutes after it last began to; once the changes have been quiet a while,
	/// if new ones came since it last began to, other than those that its last sync brought;
	/// and, `all`, when another program asks it to sync with all.
	fn mailboxes_due(&mut self, all: bool, now: Instant) -> BTreeSet<MailboxId> {
		let from = self.taken.map(|taken| taken + self.appear_wait);
		let changed = self.changed.filter(|changed| now >= *changed + self.quiet);
		let mut due = BTreeSet::new();
		for mailbox in &self.mailboxes {
			let began = self.began.get(mailbox).copied();
			let behind = self.seen.get(mailbox).is_none_or(|seen| *seen < self.kept);
			let is_due = all
				|| from.is_some_and(|from| {
					now >= from
						&& began.is_none_or(|began| {
							began < from
								|| now >= began + ADDRESS_EVERY
								|| (behind && changed.is_some_and(|changed| began < changed))
						})
				});
			if is_due {
				due.insert(*mailbox);
			}
		}
		for mailbox in &due {
			self.began.insert(*mailbox, now);
		}
		self.began
			.retain(|mailbox, _| self.mailboxes.contains(mailbox));
		self.seen
			.retain(|mailbox, _| self.mailboxes.contains(mailbox));
		due
	}

	/// Whether a sync that it starts by itself is still to come: with a mailbox, or with a
	/// replica at the addresses that it states, that it did not begin since the while after
	/// the role is taken; or with a mailbox that has not seen a change that came since.
	fn awaits(&self) -> bool {
		let Some(from) = self.taken.map(|taken| taken + self.appear_wait) else {
			return false;
		};
		let mailbox = self.mailboxes.iter().any(|mailbox| {
			let behind = self.seen.get(mailbox).is_none_or(|seen| *seen < self.kept);
			self.began.get(mailbox).is_none_or(|began| {
				*began < from || (behind && self.changed.is_some_and(|changed| *began < changed))
			})
		});
		mailbox
			|| self.peers.iter().any(|peer| {
				!peer.addresses.is_empty()
					&& peer.endpoint.is_some_and(|endpoint| {
						!self.present.contains_key(&endpoint)
							&& self.tried.get(&endpoint).is_none_or(|tried| *tried < from)
					})
			})
	}

	/// Notes a sync with a mailbox, which began when the replica kept `kept` changes: once
	/// it is done, the mailbox has seen those, and what it brought.
	fn mailbox_synced(&mut self, with: &MailboxSyncedWith, kept: usize) {
		if let Ok((received, _)) = with.counts() {
			let seen = self.seen.entry(with.mailbox.mailbox).or_default();
			*seen = (*seen).max(kept + received);
		}
	}

	/// Notes that the holder took the role, and started its endpoint: the replicas it finds
	/// in the next while, as discovery finds them, it connects to at once.
	fn taken(&mut self, now: Instant) {
		self.taken = Some(now);
	}

	/// Notes that the user's other replicas on the network are to be told of drafts; the others
	/// hear of them as they appear.
	fn tell(&mut self) {
		self.telling = (self.peers.iter())
			.filter(|peer| peer.shared.is_none() && !peer.ai_agent)
			.filter_map(|peer| peer.endpoint)
			.filter(|endpoint| self.present.contains_key(endpoint))
			.collect();
	}

	/// Notes how many changes the replica keeps now. Fewer than before, as when changes
	/// that waited are rejected, no other replica has seen more.
	fn counted(&mut self, kept: usize, now: Instant) {
		if kept > self.kept {
			self.grew = Some(now);
			self.changed = Some(now);
		}
		if kept < self.kept {
			for seen in self.synced.values_mut().chain(self.seen.values_mut()) {
				*seen = (*seen).min(kept);
			}
		}
		self.kept = kept;
	}

	/// Notes a sync with the replica at `endpoint`, which began when the replica kept `kept`
	/// changes: once it is done, the other has seen those, and what it sent. A change made
	/// here meanwhile is not among them; nor one that another sync of the same batch
	/// brought, which costs the other replica one more sync, that finds nothing new. The
	/// replica is on the network, and is not connected to as one that appears.
	fn synced(&mut self, endpoint: [u8; 32], synced: &Result<(usize, usize), String>, kept: usize) {
		if let Ok((received, _)) = synced {
			let seen = self.synced.entry(endpoint).or_default();
			*seen = (*seen).max(kept + received);
			self.unreached.remove(&endpoint);
		}
		self.tried.insert(endpoint, Instant::now());
		self.present.insert(endpoint, None);
	}

	/// Looks who is on the network: returns the replicas that appeared, and those that
	/// went, since it last looked.
	fn look(&mut self, network: &Network, now: Instant) -> Vec<(EntityId, bool)> {
		let endpoints: BTreeSet<[u8; 32]> =
			self.peers.iter().filter_map(|peer| peer.endpoint).collect();
		let found = network.find(&endpoints, Duration::ZERO);
		let mut changed = Vec::new();
		for peer in &self.peers {
			let Some(endpoint) = peer.endpoint else {
				continue;
			};
			let here = found.contains(&endpoint);
			match (here, self.present.contains_key(&endpoint)) {
				(true, false) => {
					self.jitter = self.jitter.rotate_left(13) ^ 0x9e37_79b9_7f4a_7c15;
					// At once in the while after the role is taken.
					let just_taken = self
						.taken
						.is_some_and(|taken| now < taken + self.appear_wait);
					let wait = if just_taken {
						Duration::ZERO
					} else {
						self.appear_wait.mul_f64(
							f64::from(u32::try_from(self.jitter % 1_000).unwrap_or(0)) / 1_000.0,
						)
					};
					self.present.insert(endpoint, Some(now + wait));
					changed.push((peer.id, true));
				}
				(false, true) => {
					self.present.remove(&endpoint);
					changed.push((peer.id, false));
				}
				_ => {}
			}
		}
		changed
	}

	/// The endpoints to sync with now, among those on the network: those asked for; one
	/// that appeared, once its wait is over, which is none in the while after the role is
	/// taken; once the changes have been quiet a while, those that have not seen every
	/// change; and those that are to be told of drafts. And among those not on the network
	/// that state addresses ([`Self::at_addresses`]).
	fn due(&mut self, asked: Option<&BTreeSet<EntityId>>, now: Instant) -> Vec<[u8; 32]> {
		let mut due = BTreeSet::new();
		let quiet = self.grew.is_some_and(|grew| now >= grew + self.quiet);
		// At most one that is not asked for at its addresses in a batch, so that a batch
		// ends soon, as a program that borrows the network waits for it.
		let mut dialing = 0;
		let mut left_out = false;
		for peer in &self.peers {
			let Some(endpoint) = peer.endpoint else {
				continue;
			};
			let Some(appeared) = self.present.get(&endpoint).copied() else {
				let is_asked = asked.is_some_and(|asked| asked.contains(&peer.id));
				if self.at_addresses(peer, endpoint, asked, quiet, now) {
					if is_asked || dialing == 0 {
						dialing += usize::from(!is_asked);
						self.tried.insert(endpoint, now);
						due.insert(endpoint);
					} else {
						left_out = true;
					}
				}
				continue;
			};
			let behind = self
				.synced
				.get(&endpoint)
				.is_none_or(|kept| *kept < self.kept);
			if asked.is_some_and(|asked| asked.contains(&peer.id))
				|| appeared.is_some_and(|at| now >= at)
				|| (quiet && behind)
				|| self.telling.contains(&endpoint)
			{
				due.insert(endpoint);
			}
		}
		// One left out of this batch at its addresses keeps the changes due for the next.
		if quiet && !left_out {
			self.grew = None;
		}
		self.telling.clear();
		for endpoint in &due {
			if let Some(appeared) = self.present.get_mut(endpoint) {
				*appeared = None;
			}
		}
		due.into_iter().collect()
	}

	/// Whether to connect now to `peer`, at `endpoint`, which is not on the network, at the
	/// addresses that it states: when asked to; once the while after the role is taken is
	/// over, if not tried since; five minutes after the last sync with it or try; and, once
	/// the changes have been quiet a while, if it has not seen every change and the last
	/// try did not fail.
	fn at_addresses(
		&self,
		peer: &crate::Replica,
		endpoint: [u8; 32],
		asked: Option<&BTreeSet<EntityId>>,
		quiet: bool,
		now: Instant,
	) -> bool {
		if peer.addresses.is_empty() {
			return false;
		}
		if asked.is_some_and(|asked| asked.contains(&peer.id)) {
			return true;
		}
		let Some(from) = self.taken.map(|taken| taken + self.appear_wait) else {
			return false;
		};
		if now < from {
			return false;
		}
		let tried = self.tried.get(&endpoint).copied();
		let behind = self
			.synced
			.get(&endpoint)
			.is_none_or(|kept| *kept < self.kept);
		tried.is_none_or(|tried| tried < from || now >= tried + ADDRESS_EVERY)
			|| (quiet && behind && !self.unreached.contains(&endpoint))
	}
}

#[cfg(test)]
mod tests {
	use nibkeep_crypto::PassphraseParams;
	use nibkeep_testkit::{TestRng, millis_at};

	use super::*;
	use crate::{NewLibrary, NewProtection};

	/// Every history of five looks at what is asked of a file, a moment or about 30 days apart,
	/// where any of them may find another number of copies, fewer in one way and more in another
	/// too.
	#[test]
	fn no_copy_goes_by_fewer_needs_before_they_stood_for_30_days() {
		const WINDOW: u64 = 30;
		const LOOKS: u32 = 5;
		let usual = Needs::FALLBACK;
		let asked = [
			None,
			Some(Needs::CRITICAL),
			Some(Needs {
				copies: 2,
				away: 2,
				..usual
			}),
			Some(Needs {
				copies: 1,
				away: 0,
				..usual
			}),
		];
		let gaps = [1, WINDOW - 1, WINDOW, WINDOW + 1];
		let ways = asked.len() * gaps.len();
		for history in 0..ways.pow(LOOKS) {
			let mut row = NeedsRow::default();
			let mut at = 1_000;
			// What each look found, and until when it is known to have been asked: what was
			// usual before the first.
			let mut found = vec![(usual, u64::MAX)];
			let mut of_look = history;
			for _ in 0..LOOKS {
				let way = of_look % ways;
				of_look /= ways;
				at += gaps[way % gaps.len()];
				let now = asked[way / gaps.len()];
				row = row.after(now, Some(usual), (at, WINDOW));
				let now = now.unwrap_or(usual);
				let holds = (row.before).map_or(now, |(before, _)| now.strictest(before));
				if let Some((_, until)) = found.last_mut() {
					*until = at;
				}
				let of_late = (found.iter())
					.filter(|(needs, until)| *needs != now && until + WINDOW > at)
					.fold(now, |all, (needs, _)| all.strictest(*needs));
				assert_eq!(
					holds.strictest(of_late),
					holds,
					"{history}: too few at {at}"
				);
				// Nor does it ask for more than was ever asked, or once all has long been so.
				let ever = (found.iter()).fold(now, |all, (needs, _)| all.strictest(*needs));
				assert_eq!(holds.strictest(ever), ever, "{history}: too many at {at}");
				let stood = (found.iter().rev()).take_while(|(needs, _)| *needs == now);
				let changed = found.iter().rev().nth(stood.count());
				if changed.is_none_or(|(_, until)| until + WINDOW <= at) {
					assert_eq!(holds, now, "{history}: more than is asked at {at}");
				}
				found.push((now, u64::MAX));
			}
		}
	}

	/// A directory that goes when the test ends, also when it fails.
	struct Removed(PathBuf);

	impl Drop for Removed {
		fn drop(&mut self) {
			let _ = std::fs::remove_dir_all(&self.0);
		}
	}

	/// A library in a directory of its own, protected by a quick passphrase.
	fn library(name: &str) -> (Removed, Library) {
		let directory = nibkeep_testkit::empty_directory(
			std::env::temp_dir(),
			&format!("nibkeep-node-role-{name}-{}", std::process::id()),
		);
		let library = Library::create(
			&directory,
			&NewLibrary::new("Ada", "laptop", "nib"),
			&NewProtection::Passphrase(
				"correct horse",
				PassphraseParams::new(64, 1, 1).expect("valid"),
			),
			millis_at("2026-11-01", 10, 0),
			&mut TestRng::new(name),
		)
		.expect("creates");
		(Removed(directory), library)
	}

	/// A pass whose mailboxes could not be synced at all still records and tells its syncs
	/// with the replicas it connected to, then tells why the mailboxes failed.
	#[test]
	fn a_failure_of_the_mailboxes_keeps_the_syncs_with_replicas() {
		let (_removed, library) = library("mailboxes-failed");
		let closed = library.close();
		let watch = closed.open().expect("opens");
		let records = watch
			.sync_records(TestRng::new("records"))
			.expect("records");
		let stop = AtomicBool::new(false);
		let now = || millis_at("2026-11-01", 10, 5);
		let holding = Holding {
			program: "test",
			network: Options {
				discovery: false,
				port: None,
				accept: false,
				direct: false,
			},
			known: Vec::new(),
			quiet: Duration::from_millis(200),
			appear_wait: Duration::from_millis(200),
			check: Pace::DEFAULT,
			git: None,
			thumbnailer: None,
			stop: &stop,
			now: &now,
		};
		let mut state = Holding::state(watch, records, &holding, now()).expect("starts");
		let mut replica = state.watch.replicas().expect("lists").remove(0);
		replica.endpoint = Some([9; 32]);
		state.running = 1;
		let with = SyncedWith {
			replica,
			synced: Err(NodeError::Panicked),
			refused: 0,
			deleted: Vec::new(),
		};
		let mut held = Vec::new();
		state
			.ended(
				Finished::Synced(Ok((vec![with], Err(NodeError::Panicked))), 0, Vec::new()),
				&holding,
				&mut |told| held.push(told),
			)
			.expect("ends");
		assert!(
			matches!(
				held.as_slice(),
				[Held::Synced(_), Held::Failed(NodeError::Panicked)]
			),
			"{held:?}"
		);
	}

	/// What a holder tells of its relay, as its endpoint comes to stand with it in turn.
	#[test]
	fn a_relay_that_refuses_is_told_at_once_and_one_away_after_a_while() {
		let start = Instant::now();
		let at = |seconds| start + Duration::from_secs(seconds);
		let mut watch = RelayWatch::default();
		let mut see = |relay: &str, state: RelayState, seconds| {
			watch
				.see(relay.to_owned(), state, at(seconds))
				.map(|held| match held {
					Held::Relay { relay, reached } => (relay, reached),
					other => panic!("{other:?}"),
				})
		};
		let told = |reached| Some(("one".to_owned(), reached));
		let refused = || RelayState::Refused("not listed".to_owned());
		let failed = || RelayState::Failed("refused the connection".to_owned());
		// As it starts, it waits for an answer, and tells a refusal as it comes, once.
		assert_eq!(see("one", RelayState::Connecting, 0), None);
		assert_eq!(
			see("one", refused(), 1),
			told(Err(RelayAway::Refused("not listed".to_owned())))
		);
		// The endpoint tries again, between tries that the relay refuses.
		assert_eq!(see("one", RelayState::Connecting, 40), None);
		assert_eq!(see("one", refused(), 41), None);
		assert_eq!(see("one", RelayState::Connecting, 80), None);
		assert_eq!(see("one", refused(), 81), None);
		// Its operator lists it, and later takes it off.
		assert_eq!(see("one", RelayState::Connected, 90), told(Ok(())));
		assert_eq!(see("one", RelayState::Connected, 91), None);
		assert_eq!(
			see("one", refused(), 92),
			told(Err(RelayAway::Refused("not listed".to_owned())))
		);
		// The relay goes away: told after a while, with why, once.
		assert_eq!(see("one", failed(), 100), None);
		assert_eq!(see("one", failed(), 129), None);
		assert_eq!(
			see("one", failed(), 130),
			told(Err(RelayAway::NotReached(
				"refused the connection".to_owned()
			)))
		);
		assert_eq!(see("one", failed(), 200), None);
		// Another relay is told of anew.
		assert_eq!(see("two", RelayState::Connecting, 201), None);
		assert_eq!(
			see("two", RelayState::Connected, 202),
			Some(("two".to_owned(), Ok(())))
		);
	}

	/// A relay that another program states while a sync runs is taken in as the sync ends,
	/// and the holder follows it there: a look after finds nothing new to follow it by.
	#[test]
	fn a_relay_stated_as_a_sync_ends_is_followed() {
		let (_removed, library) = library("relay-at-end");
		let closed = library.close();
		let watch = closed.open().expect("opens");
		let records = watch
			.sync_records(TestRng::new("records"))
			.expect("records");
		let stop = AtomicBool::new(false);
		let now = || millis_at("2026-11-01", 10, 5);
		let holding = Holding {
			program: "test",
			network: Options {
				discovery: false,
				port: None,
				accept: false,
				direct: false,
			},
			known: Vec::new(),
			quiet: Duration::from_millis(200),
			appear_wait: Duration::from_millis(200),
			check: Pace::DEFAULT,
			git: None,
			thumbnailer: None,
			stop: &stop,
			now: &now,
		};
		let mut state = Holding::state(watch, records, &holding, now()).expect("starts");
		let network = Arc::new(state.watch.network(holding.network).expect("starts"));
		assert_eq!(network.relay(), None);
		state.network = Some(network.clone());
		// A sync runs; meanwhile another program states a relay.
		state.running = 1;
		let relay: crate::Relay = "https://localhost:1".parse().expect("a relay");
		closed
			.open()
			.expect("opens")
			.state_addresses(
				&crate::Addresses {
					direct: Vec::new(),
					relay: Some(relay),
				},
				now(),
				&mut TestRng::new("states"),
			)
			.expect("states");
		state
			.ended(
				Finished::Synced(Ok((Vec::new(), Ok(Vec::new()))), 0, Vec::new()),
				&holding,
				&mut |_| {},
			)
			.expect("ends");
		assert_eq!(network.relay().as_deref(), Some("https://localhost:1"));
	}

	#[test]
	fn a_holder_that_ended_without_clearing_its_records_holds_nothing() {
		let (_removed, library) = library("left-behind");
		let records = library
			.sync_records(TestRng::new("records"))
			.expect("records");
		// As an app that quit, or crashed, leaves it.
		records
			.set_holder("Passwords", Some(53300), millis_at("2026-11-01", 10, 1))
			.expect("records");
		let phone = EntityId::from_bytes([7; 16]);
		records
			.record_presence(phone, true, millis_at("2026-11-01", 10, 2))
			.expect("records");
		assert_eq!(records.holder().expect("reads"), None);
		let left = &records.replicas().expect("reads")[&phone];
		assert!(!left.present, "nobody knows who is on the network");
		assert_eq!(left.seen, Some(millis_at("2026-11-01", 10, 2)));
		let _role = library.take_role().expect("takes").expect("free");
		assert_eq!(
			records
				.holder()
				.expect("reads")
				.map(|holder| holder.program),
			Some("Passwords".to_owned()),
			"held, the record says who holds it"
		);
		assert!(records.replicas().expect("reads")[&phone].present);
	}

	#[test]
	fn a_blob_held_for_another_is_not_removed_and_one_being_removed_is_not_proved() {
		let (_removed, library) = library("holds");
		let records = library
			.sync_records(TestRng::new("records"))
			.expect("records");
		// And two programs at once, each with its own connection.
		let other = library
			.sync_records(TestRng::new("other records"))
			.expect("records");
		let (held, removing, free) = (Hash::of(b"held"), Hash::of(b"removing"), Hash::of(b"free"));
		let at = millis_at("2026-11-01", 10, 0);
		assert_eq!(records.hold(&[held], at).expect("holds"), [held].into());
		assert_eq!(
			other.begin_removing(&[removing], at).expect("marks"),
			[removing].into()
		);
		// Neither is had the other way while the other stands.
		assert_eq!(
			other.begin_removing(&[held, free], at + 1).expect("marks"),
			[free].into()
		);
		assert!(records.hold(&[removing], at + 1).expect("holds").is_empty());
		assert_eq!(records.holds(at + 1).expect("reads"), [held].into());
		// A removal that ends lets its blob be proved again.
		other.end_removing(&[removing, free]).expect("ends");
		assert_eq!(
			records.hold(&[removing], at + 2).expect("holds"),
			[removing].into()
		);
		// A hold ends after 10 minutes.
		let later = at + 2 + HOLD_FOR;
		assert!(records.holds(later).expect("reads").is_empty());
		assert_eq!(
			other
				.begin_removing(&[held, removing], later)
				.expect("marks"),
			[held, removing].into()
		);
	}

	#[test]
	fn borrowing_the_network_stops_waiting_for_the_holder_once_told() {
		let (_removed, library) = library("borrow-stops");
		let _role = library.take_role().expect("takes").expect("free");
		let records = library
			.sync_records(TestRng::new("records"))
			.expect("records");
		// A holder that keeps its endpoint, as one busy syncing.
		records
			.set_holder(
				"nib sync --serve",
				Some(53300),
				millis_at("2026-11-01", 10, 1),
			)
			.expect("records");
		let started = Instant::now();
		let borrowed = borrow_network(&library, &AtomicBool::new(true), TestRng::new("borrows"));
		assert!(matches!(borrowed, Err(NodeError::PairingExpired)));
		assert!(started.elapsed() < LEND_WAIT / 2, "stopped at once");
	}
}
