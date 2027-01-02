//! Mailboxes: stores where replicas leave the sealed changes and blobs of their spaces for
//! each other, which the relay keeps with no key of a space
//! ([Mailboxes](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/mailbox.md),
//! [technical design](https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#109-mailboxes)).
//!
//! [`MailboxStore`] keeps every mailbox of a relay in one folder: a SQLite database, a file
//! for each sealed blob, and the key of the relay's mailbox endpoint
//! ([`endpoint_secret`]). It implements [`Mailboxes`](nibkeep_sync::mailbox::Mailboxes),
//! which `nibkeep-net`'s `MailboxServer` answers connections over, and its clones share it.
//! What time brings, it does in [`MailboxStore::tick`], which the relay calls every minute.

mod blobs;
mod copies;
mod headers;
mod keys;
mod objects;
mod orders;
mod plans;
mod recovery;
mod schema;
mod store;
mod transfer;

#[cfg(feature = "testing")]
use std::collections::BTreeMap;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub use copies::Checked;
#[cfg(feature = "testing")]
pub use objects::Names;
pub use objects::{Deleted, Moved, Objects};
pub use transfer::{Backup, EXPORT, Exported, Imported, TransferError};

use nibkeep_base::{MailboxId, SpaceId};
use nibkeep_crypto::KeyId;
use nibkeep_sync::mailbox::Plan;
use rusqlite::{Connection, OptionalExtension as _, Transaction, TransactionBehavior, params};

pub use plans::{Renewal, USAGE_DAYS, Usage};

/// The database's file in a mailboxes' folder.
pub const DATABASE: &str = "mailboxes.sqlite";

/// The folder of sealed blobs in a mailboxes' folder.
pub const BLOBS: &str = "blobs";

/// An empty file in the folder [`BLOBS`], which says that the folder is the one that holds the
/// mailboxes' files: without it, as where the folder's volume is not mounted, none of them
/// counts as lost.
pub const PRESENT: &str = "present";

/// The file of the mailbox endpoint's secret key in a mailboxes' folder.
pub const ENDPOINT_KEY: &str = "endpoint.key";

/// The wait time of a relay unless its operator sets another, in days.
pub const WAIT_DAYS: u32 = 30;

/// What each replica may upload to a mailbox in a day unless the operator sets otherwise:
/// 1 GiB, a day of a phone's photos and short videos. An infected replica so needs weeks
/// to fill a mailbox of tens of GiB, while its owner devices see the use grow; a library's
/// first upload of many GiB takes as many days.
pub const UPLOAD: u64 = 1 << 30;

/// How many times what one replica may upload in a day a mailbox takes in a day from all of
/// them: enough for a family's phones and computers on a busy day, whatever keys an owner
/// device lists after each other.
pub const MOST_LIMITS: u64 = 8;

/// How far ahead of the relay's clock a change's time may be: 10 minutes, as on a replica.
pub const MAX_DRIFT: u64 = 600_000;

/// A day, in milliseconds.
pub(crate) const DAY: u64 = 86_400_000;

/// How long a temporary file stays after it came.
const TEMPORARY: u64 = 30 * DAY;

/// How long a part stays after it was last written, as on a replica.
const PART_LIFETIME: u64 = 7 * DAY;

/// How long a call waits for another program that writes the database, such as `nibrelay
/// mailbox list` while the relay runs.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// The relay's clock: the milliseconds since 1970.
pub type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

/// The system's clock.
#[must_use]
pub fn system_clock() -> Clock {
	Arc::new(|| {
		SystemTime::now()
			.duration_since(UNIX_EPOCH)
			.map_or(0, |since| {
				u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
			})
	})
}

/// What the relay's operator sets for every mailbox.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settings {
	/// The wait time, in days, from 0 on: no owner device sets a mailbox's shorter.
	pub wait: u32,
	/// How many bytes each replica may upload to a mailbox in a day, counted from midnight in
	/// UTC.
	pub upload: u64,
}

impl Default for Settings {
	fn default() -> Self {
		Self {
			wait: WAIT_DAYS,
			upload: UPLOAD,
		}
	}
}

/// Why the mailboxes cannot be read or written.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum MailboxError {
	/// The database failed.
	#[error("the mailboxes' database failed: {0}")]
	Database(#[from] rusqlite::Error),
	/// A file failed: a blob's, or the folder's.
	#[error("a file of the mailboxes failed: {0}")]
	File(#[from] io::Error),
	/// The database was made by another version of the relay.
	#[error("the mailboxes' database is of version {0}, which this relay does not read")]
	Version(i64),
	/// The bucket failed, or the relay was not given the bucket where its blobs are.
	#[error("the mailboxes' bucket failed: {0}")]
	Bucket(#[from] crate::bucket::BucketError),
}

/// A relay's mailboxes, in a folder of their own. Clones share them; a clone that answers a
/// connection holds that connection's place among those of its key
/// ([`Mailboxes::connect`](nibkeep_sync::mailbox::Mailboxes::connect)) until it is dropped.
pub struct MailboxStore {
	shared: Arc<Shared>,
	place: Option<Place>,
	/// Its place among the connections to its mailbox, once it entered.
	entered: Option<Place>,
}

impl Clone for MailboxStore {
	/// Another handle on the same mailboxes, which holds no connection's place.
	fn clone(&self) -> Self {
		Self {
			shared: self.shared.clone(),
			place: None,
			entered: None,
		}
	}
}

/// Whose connections are counted together.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Of {
	/// Those of one key.
	Key(KeyId),
	/// Those to one mailbox.
	Mailbox(MailboxId),
}

/// A connection's place among those of its key or to its mailbox, which it holds until it
/// ends.
struct Place {
	shared: Arc<Shared>,
	of: Of,
}

impl Place {
	/// A place among at most `most` connections `of` one, if there is one.
	fn take(shared: &Arc<Shared>, of: Of, most: usize) -> Option<Self> {
		let mut connected = shared
			.connected
			.lock()
			.unwrap_or_else(PoisonError::into_inner);
		let count = connected.get(&of).copied().unwrap_or_default();
		if count >= most {
			return None;
		}
		connected.insert(of, count + 1);
		Some(Self {
			shared: shared.clone(),
			of,
		})
	}
}

impl Drop for Place {
	fn drop(&mut self) {
		let mut connected = self
			.shared
			.connected
			.lock()
			.unwrap_or_else(PoisonError::into_inner);
		if let Some(count) = connected.get_mut(&self.of) {
			*count -= 1;
			if *count == 0 {
				connected.remove(&self.of);
			}
		}
	}
}

impl std::fmt::Debug for MailboxStore {
	fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		formatter
			.debug_struct("MailboxStore")
			.field("folder", &self.shared.folder)
			.finish_non_exhaustive()
	}
}

struct Shared {
	db: Mutex<Connection>,
	/// A connection of its own for what the relay's ports ask of each device that calls
	/// ([`MailboxStore::forwards`]), which reads alone, so that neither those calls nor the
	/// mailboxes' syncs wait for each other: in SQLite's WAL, a reader waits for no writer.
	reading: Mutex<Connection>,
	folder: PathBuf,
	settings: Settings,
	clock: Clock,
	/// The blobs whose bytes a connection is writing now, by their log's row and sealed hash,
	/// which no other connection writes meanwhile.
	writing: Mutex<HashSet<(i64, Vec<u8>)>>,
	/// How many connections of each key, and to each mailbox, are answered now.
	connected: Mutex<HashMap<Of, usize>>,
	/// The bytes that each mailbox sent on each day, by its ID and the day, which
	/// [`MailboxStore::tick`] counts in the database.
	given: Mutex<HashMap<(Vec<u8>, u64), u64>>,
	/// The bucket where whole blobs go, if the relay keeps them in one.
	objects: objects::State,
	/// The blobs that the last checks could not read.
	unread: Mutex<copies::Unreadable>,
}

/// A mailbox, as the operator lists them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MailboxSummary {
	/// Its ID.
	pub mailbox: MailboxId,
	/// When a token opened it, in milliseconds since 1970.
	pub opened: u64,
	/// Its plan: the storage limit, forwarding, and its end.
	pub plan: Plan,
	/// When the relay destroys it, once its plan ended, unless a token renews the plan
	/// before.
	pub destroys: Option<u64>,
	/// When the relay destroys what it holds, as its plan keeps nothing, unless a later one
	/// does before.
	pub empties: Option<u64>,
	/// The bytes it holds, but those in the wait time.
	pub used: u64,
	/// How many logs it holds.
	pub logs: usize,
	/// How many owner devices it has, but those removed.
	pub owners: usize,
	/// How many orders are open or stopped.
	pub orders: usize,
	/// Whether an order closes it.
	pub closing: bool,
}

/// What a [`MailboxStore::tick`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Ticked {
	/// The orders whose wait time ended, which it carried out.
	pub orders: usize,
	/// The temporary files and parts that it deleted.
	pub files: usize,
	/// The changes that waited for their parents for 30 days, which it dropped.
	pub changes: usize,
	/// The mailboxes whose plans ended the relay's wait time ago, which it destroyed.
	pub ended: usize,
	/// The mailboxes whose plans keep nothing since the relay's wait time, whose contents it
	/// destroyed.
	pub emptied: usize,
}

/// What a call does once its transaction is committed: delete files.
#[derive(Default)]
struct Work {
	files: Vec<PathBuf>,
	folders: Vec<PathBuf>,
}

impl MailboxStore {
	/// Opens the mailboxes in `folder`, which it makes if it does not exist, with the
	/// system's clock.
	///
	/// # Errors
	///
	/// Returns an error if the folder or its database cannot be made, read or written.
	pub fn open(folder: &Path, settings: Settings) -> Result<Self, MailboxError> {
		Self::open_with_clock(folder, settings, system_clock())
	}

	/// Opens the mailboxes in `folder`, as [`MailboxStore::open`] does, with `clock` as the
	/// relay's clock.
	///
	/// # Errors
	///
	/// Returns an error if the folder or its database cannot be made, read or written.
	pub fn open_with_clock(
		folder: &Path,
		settings: Settings,
		clock: Clock,
	) -> Result<Self, MailboxError> {
		private_folder(folder)?;
		private_folder(&folder.join(BLOBS))?;
		// Readable by its owner alone. SQLite gives its journal the database's permissions on
		// Unix; on Windows the journal takes the folder's, which is private if this made it.
		let path = folder.join(DATABASE);
		private_file(&path)?;
		let mut db = Connection::open(&path)?;
		db.busy_timeout(BUSY_TIMEOUT)?;
		rusqlite::vtab::array::load_module(&db)?;
		let _: String = db.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
		db.pragma_update(None, "synchronous", "NORMAL")?;
		schema::prepare(&mut db)?.map_err(MailboxError::Version)?;
		let reading = Connection::open(path)?;
		reading.busy_timeout(BUSY_TIMEOUT)?;
		reading.pragma_update(None, "query_only", true)?;
		let store = Self {
			shared: Arc::new(Shared {
				db: Mutex::new(db),
				reading: Mutex::new(reading),
				folder: folder.to_owned(),
				settings,
				clock,
				writing: Mutex::default(),
				connected: Mutex::default(),
				given: Mutex::default(),
				objects: objects::State::default(),
				unread: Mutex::default(),
			}),
			place: None,
			entered: None,
		};
		// Marks the folder of a new relay, or of one from before the mark. The check tells of
		// one that is not there, or cannot be looked at, which stops nothing else.
		match store.files_are_there() {
			Ok(_) | Err(MailboxError::File(_)) => {}
			Err(error) => return Err(error),
		}
		Ok(store)
	}

	/// The folder of the mailboxes.
	#[must_use]
	pub fn folder(&self) -> &Path {
		&self.shared.folder
	}

	/// What the operator set.
	#[must_use]
	pub fn settings(&self) -> Settings {
		self.shared.settings
	}

	/// The relay's clock now, in milliseconds since 1970.
	#[must_use]
	pub fn time(&self) -> u64 {
		(self.shared.clock)()
	}

	fn lock(&self) -> MutexGuard<'_, Connection> {
		self.shared
			.db
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
	}

	/// Runs `call` in one transaction, which it commits if `call` succeeds; then deletes the
	/// files that `call` let go.
	fn write<T>(
		&self,
		call: impl FnOnce(&Transaction<'_>, &mut Work) -> Result<T, MailboxError>,
	) -> Result<T, MailboxError> {
		let mut work = Work::default();
		let result = {
			let mut db = self.lock();
			let transaction = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
			let result = call(&transaction, &mut work)?;
			transaction.commit()?;
			result
		};
		// A file that cannot be deleted is left behind: the database no longer names it.
		for file in work.files {
			let _ = fs::remove_file(file);
		}
		for folder in work.folders {
			let _ = fs::remove_dir_all(folder);
		}
		Ok(result)
	}

	/// Runs `call` over a snapshot of the database.
	fn read<T>(
		&self,
		call: impl FnOnce(&Transaction<'_>) -> Result<T, MailboxError>,
	) -> Result<T, MailboxError> {
		let mut db = self.lock();
		let transaction = db.transaction()?;
		call(&transaction)
	}

	/// Whether the relay forwards for `endpoint`, beside those its list names: one that a
	/// replica whose key stands among the owner devices or on an access list of a mailbox last
	/// proved by a hello, while that mailbox's plan forwards and has not ended; or one that
	/// presented a guest pass in the last hour.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be read.
	pub fn forwards(&self, endpoint: &[u8; 32]) -> Result<bool, MailboxError> {
		let now = self.time();
		let db = self
			.shared
			.reading
			.lock()
			.unwrap_or_else(PoisonError::into_inner);
		Ok(db
			.prepare_cached(
				"SELECT EXISTS (SELECT 1 FROM guests WHERE endpoint = ?1 AND until >= ?2)
				OR EXISTS (SELECT 1 FROM endpoints AS e WHERE e.endpoint = ?1 AND (
					EXISTS (SELECT 1 FROM owners AS o JOIN mailboxes AS m USING (mailbox)
						WHERE o.key = e.key AND o.until IS NULL AND m.forwards 
							AND (m.ends IS NULL OR m.ends > ?2))
					OR EXISTS (SELECT 1 FROM listed AS d JOIN logs AS l ON l.id = d.log
						JOIN mailboxes AS m ON m.mailbox = l.mailbox
						WHERE d.key = e.key AND d.until IS NULL AND m.forwards 
							AND (m.ends IS NULL OR m.ends > ?2))
					OR EXISTS (SELECT 1 FROM added AS a JOIN logs AS l ON l.id = a.log
						JOIN mailboxes AS m ON m.mailbox = l.mailbox
						WHERE a.key = e.key AND m.forwards AND (m.ends IS NULL OR m.ends > ?2))))",
			)?
			.query_row(params![endpoint.as_slice(), now], |row| row.get(0))?)
	}

	/// The endpoints that the replicas which may use a mailbox now last proved by a hello.
	fn standing_endpoints(&self) -> Result<BTreeSet<[u8; 32]>, MailboxError> {
		self.read(|db| {
			let mut query = db.prepare_cached(
				"SELECT endpoint FROM endpoints WHERE key IN (
					SELECT key FROM owners WHERE until IS NULL
					UNION SELECT key FROM listed WHERE until IS NULL
					UNION SELECT key FROM added)",
			)?;
			let endpoints = query.query_map([], |row| row.get::<_, [u8; 32]>(0))?;
			Ok(endpoints.collect::<Result<_, _>>()?)
		})
	}

	/// Every mailbox, with its use, as the operator lists them.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be read.
	pub fn mailboxes(&self) -> Result<Vec<MailboxSummary>, MailboxError> {
		let wait = self.settings().wait;
		self.read(|db| {
			let mut query = db.prepare(
				"SELECT m.mailbox, m.opened, m.storage, m.forwards, m.ends, m.used,
					(SELECT COUNT(*) FROM logs WHERE mailbox = m.mailbox),
					(SELECT COUNT(*) FROM owners WHERE mailbox = m.mailbox AND until IS NULL),
					(SELECT COUNT(*) FROM orders WHERE mailbox = m.mailbox),
					EXISTS (SELECT 1 FROM hidden WHERE mailbox = m.mailbox AND kind = 0
						AND number > 0)
				FROM mailboxes AS m ORDER BY m.opened, m.mailbox",
			)?;
			let now = self.time();
			let rows = query.query_map([], |row| {
				let plan = Plan {
					storage: row.get(2)?,
					forwards: row.get(3)?,
					ends: row.get(4)?,
				};
				Ok(MailboxSummary {
					mailbox: mailbox_id(&row.get::<_, Vec<u8>>(0)?)?,
					opened: row.get(1)?,
					plan,
					destroys: plan
						.ends
						.filter(|_| plan.ended(now))
						.map(|ends| plans::destroys(ends, wait)),
					empties: None,
					used: row.get(5)?,
					logs: row.get(6)?,
					owners: row.get(7)?,
					orders: row.get(8)?,
					closing: row.get(9)?,
				})
			})?;
			let mut mailboxes = rows.collect::<Result<Vec<_>, _>>()?;
			for summary in &mut mailboxes {
				summary.empties = plans::empties(db, summary.mailbox.as_bytes(), wait)?;
			}
			Ok(mailboxes)
		})
	}

	/// Does what time brings, at `now` by the relay's clock: carries out the orders whose
	/// wait time ended, destroys the mailboxes whose plans ended the relay's wait time ago and
	/// what those hold whose plans keep nothing since then, forgets the keys removed whose time
	/// came, deletes the temporary files that came 30 days ago and the parts not written for a
	/// week, drops the changes that waited 30 days for their parents, forgets the guest
	/// passes, uploads, endpoints and damage whose time is over, and counts what mailboxes sent. The
	/// relay calls it every minute.
	///
	/// # Errors
	///
	/// Returns an error if the database or a file cannot be read or written. What was done
	/// before stays done.
	pub fn tick(&self, now: u64) -> Result<Ticked, MailboxError> {
		let mut ticked = Ticked::default();
		let due: Vec<(Vec<u8>, u64)> = self.read(|db| {
			let mut query = db.prepare(
				"SELECT mailbox, number FROM orders WHERE due IS NOT NULL AND due <= ?1
				ORDER BY due, mailbox, number",
			)?;
			let rows = query.query_map([now], |row| Ok((row.get(0)?, row.get(1)?)))?;
			Ok(rows.collect::<Result<Vec<_>, _>>()?)
		})?;
		for (mailbox, number) in due {
			if self.write(|db, work| orders::carry_out(self, db, work, &mailbox, number, now))? {
				ticked.orders += 1;
			}
		}
		let wait = self.settings().wait;
		let ended: Vec<Vec<u8>> = self.read(|db| {
			let mut query = db.prepare(
				"SELECT mailbox FROM mailboxes WHERE ends IS NOT NULL AND ends <= ?1
				ORDER BY ends, mailbox",
			)?;
			let gone = now.saturating_sub(u64::from(wait) * DAY);
			let rows = query.query_map([gone], |row| row.get(0))?;
			Ok(rows.collect::<Result<Vec<_>, _>>()?)
		})?;
		for mailbox in ended {
			if self.write(|db, work| plans::destroy_ended(self, db, work, &mailbox, (wait, now)))? {
				ticked.ended += 1;
			}
		}
		let stopped: Vec<Vec<u8>> = self.read(|db| {
			let mut query = db.prepare(
				"SELECT mailbox FROM mailboxes WHERE stopped IS NOT NULL AND stopped <= ?1
				ORDER BY stopped, mailbox",
			)?;
			let gone = now.saturating_sub(u64::from(wait) * DAY);
			let rows = query.query_map([gone], |row| row.get(0))?;
			Ok(rows.collect::<Result<Vec<_>, _>>()?)
		})?;
		for mailbox in stopped {
			if self.write(|db, work| plans::empty(self, db, work, &mailbox, (wait, now)))? {
				ticked.emptied += 1;
			}
		}
		self.flush_given()?;
		ticked.files += self.write(|db, work| blobs::expire(self, db, work, now))?;
		ticked.changes += self.write(|db, _| store::drop_expired(db, now))?;
		self.write(|db, _| {
			keys::forget(db, now)?;
			copies::forget(db, now)?;
			Ok(recovery::forget(db, now)?)
		})?;
		self.write(|db, _| {
			db.execute("DELETE FROM passes WHERE until < ?1", [now])?;
			db.execute("DELETE FROM guests WHERE until < ?1", [now])?;
			db.execute("DELETE FROM uploads WHERE day < ?1", [now / DAY])?;
			db.execute(
				"DELETE FROM usage WHERE day < ?1",
				[(now / DAY).saturating_sub(USAGE_DAYS)],
			)?;
			Ok(keys::forget_unused(db)?)
		})?;
		Ok(ticked)
	}

	/// The path of a sealed blob's file.
	fn blob_path(&self, mailbox: &[u8], log: &[u8], sealed: &[u8]) -> PathBuf {
		self.log_folder(mailbox, log).join(hex(sealed))
	}

	fn log_folder(&self, mailbox: &[u8], log: &[u8]) -> PathBuf {
		self.mailbox_folder(mailbox).join(hex(log))
	}

	fn mailbox_folder(&self, mailbox: &[u8]) -> PathBuf {
		self.shared.folder.join(BLOBS).join(hex(mailbox))
	}
}

/// The secret key of a relay's mailbox endpoint, from the file [`ENDPOINT_KEY`] in `folder`,
/// which it makes at random, readable by its owner alone, if there is none. The endpoint's
/// key names the relay in links and tokens, and signs the tokens.
///
/// # Errors
///
/// Returns an error if the file cannot be read or made, does not hold 32 bytes, or others may
/// read it.
pub fn endpoint_secret(folder: &Path) -> io::Result<[u8; 32]> {
	private_folder(folder)?;
	let path = folder.join(ENDPOINT_KEY);
	match nibkeep_drives::make_private_file(&path) {
		Ok(mut file) => {
			let mut secret = [0; 32];
			// A drive that keeps no rights lets others read it, which the next start would refuse.
			let written = only_ours(&file, &path)
				.and_then(|()| getrandom::fill(&mut secret).map_err(io::Error::other))
				.and_then(|()| file.write_all(&secret))
				.and_then(|()| file.sync_all());
			if let Err(error) = written {
				// Else the next start would find a file that holds no key.
				drop(file);
				let _ = fs::remove_file(&path);
				return Err(error);
			}
			Ok(secret)
		}
		Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
			let mut bytes = Vec::new();
			let mut file = fs::File::open(&path)?;
			only_ours(&file, &path)?;
			file.read_to_end(&mut bytes)?;
			bytes.try_into().map_err(|_| {
				io::Error::new(
					io::ErrorKind::InvalidData,
					format!("{} does not hold a key of 32 bytes", path.display()),
				)
			})
		}
		Err(error) => Err(error),
	}
}

/// Refuses an open file that others may read, saying what to do about it.
fn only_ours(file: &fs::File, path: &Path) -> io::Result<()> {
	if !nibkeep_drives::others_may_open(file)? {
		return Ok(());
	}
	Err(io::Error::new(
		io::ErrorKind::PermissionDenied,
		format!(
			"others can read {}; {}",
			path.display(),
			nibkeep_drives::how_to_make_private(path)
		),
	))
}

/// Makes a folder, with those above it that are missing, each readable by its owner alone
/// where it is new.
fn private_folder(folder: &Path) -> io::Result<()> {
	if folder.is_dir() {
		return Ok(());
	}
	if let Some(above) = folder
		.parent()
		.filter(|above| !above.as_os_str().is_empty())
	{
		private_folder(above)?;
	}
	match nibkeep_drives::make_private_folder(folder) {
		// Another program made it meanwhile.
		Err(_) if folder.is_dir() => Ok(()),
		made => made,
	}
}

/// Makes an empty file, readable by its owner alone, unless a file is there.
fn private_file(path: &Path) -> io::Result<()> {
	match nibkeep_drives::make_private_file(path) {
		Err(error) if error.kind() != io::ErrorKind::AlreadyExists => Err(error),
		_ => Ok(()),
	}
}

/// Bytes as lowercase hexadecimal, for file names.
fn hex(bytes: &[u8]) -> String {
	use std::fmt::Write as _;
	bytes.iter().fold(String::new(), |mut text, byte| {
		let _ = write!(text, "{byte:02x}");
		text
	})
}

fn mailbox_id(bytes: &[u8]) -> rusqlite::Result<MailboxId> {
	bytes
		.try_into()
		.map(MailboxId::from_bytes)
		.map_err(|_| conversion("a mailbox ID that is not 16 bytes"))
}

fn space_id(bytes: &[u8]) -> rusqlite::Result<SpaceId> {
	bytes
		.try_into()
		.map(SpaceId::from_bytes)
		.map_err(|_| conversion("a space ID that is not 16 bytes"))
}

fn key_id(bytes: &[u8]) -> rusqlite::Result<KeyId> {
	bytes
		.try_into()
		.map(KeyId::from_bytes)
		.map_err(|_| conversion("a key ID that is not 32 bytes"))
}

fn conversion(what: &'static str) -> rusqlite::Error {
	rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Blob, what.into())
}

/// A log of a mailbox, as the database keeps it.
#[derive(Clone, Copy, Debug)]
struct LogRow {
	/// Its row.
	id: i64,
	/// The ID of its first change.
	first: nibkeep_base::ChangeId,
}

fn log_row(db: &Connection, mailbox: &[u8], log: SpaceId) -> rusqlite::Result<Option<LogRow>> {
	let row: Option<(i64, Vec<u8>)> = db
		.prepare_cached("SELECT id, first FROM logs WHERE mailbox = ?1 AND log = ?2")?
		.query_row(params![mailbox, log.as_bytes()], |row| {
			Ok((row.get(0)?, row.get(1)?))
		})
		.optional()?;
	row.map(|(id, first)| {
		Ok(LogRow {
			id,
			first: headers::decoded(&first)?,
		})
	})
	.transpose()
}

/// Adds `delta` bytes to a mailbox's use.
fn add_used(db: &Connection, mailbox: &[u8], delta: i64) -> rusqlite::Result<()> {
	if delta != 0 {
		db.prepare_cached("UPDATE mailboxes SET used = MAX(0, used + ?2) WHERE mailbox = ?1")?
			.execute(params![mailbox, delta])?;
	}
	Ok(())
}

/// What orders hide in a log, or destroyed there, read at once.
#[derive(Debug, Default)]
struct Hides {
	/// Everything: the mailbox is ordered closed, or the log removed.
	all: bool,
	content: HashSet<Vec<u8>>,
	statements: HashSet<Vec<u8>>,
	blobs: HashSet<Vec<u8>>,
	changes: HashSet<Vec<u8>>,
	items: HashSet<Vec<u8>>,
}

/// The kinds of what orders hide, as the table `hidden` numbers them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum Hide {
	Mailbox = 0,
	Log = 1,
	Content = 2,
	Statement = 3,
	Blob = 4,
	Change = 5,
	Item = 6,
}

impl Hides {
	fn of(db: &Connection, mailbox: &[u8], log: SpaceId) -> rusqlite::Result<Self> {
		let mut hides = Self {
			all: hidden_all(db, mailbox, log)?,
			..Self::default()
		};
		let mut query = db.prepare_cached(
			"SELECT kind, id FROM hidden WHERE mailbox = ?1 AND log = ?2 AND kind >= 2",
		)?;
		let rows = query.query_map(params![mailbox, log.as_bytes()], |row| {
			Ok((row.get::<_, u8>(0)?, row.get::<_, Vec<u8>>(1)?))
		})?;
		for row in rows {
			let (kind, id) = row?;
			let set = match kind {
				2 => &mut hides.content,
				3 => &mut hides.statements,
				4 => &mut hides.blobs,
				5 => &mut hides.changes,
				_ => &mut hides.items,
			};
			set.insert(id);
		}
		Ok(hides)
	}
}

/// Whether an order hides all that a log holds: one that closes the mailbox, or removes the
/// log.
fn hidden_all(db: &Connection, mailbox: &[u8], log: SpaceId) -> rusqlite::Result<bool> {
	db.prepare_cached(
		"SELECT EXISTS (SELECT 1 FROM hidden WHERE mailbox = ?1 AND number > 0
			AND ((kind = 0 AND log = x'') OR (kind = 1 AND log = ?2)))",
	)?
	.query_row(params![mailbox, log.as_bytes()], |row| row.get(0))
}

/// Whether an order hides, or destroyed, one thing of a log.
fn hidden(
	db: &Connection,
	mailbox: &[u8],
	log: SpaceId,
	kind: Hide,
	id: &[u8],
) -> rusqlite::Result<bool> {
	db.prepare_cached(
		"SELECT EXISTS (SELECT 1 FROM hidden WHERE mailbox = ?1 AND log = ?2 AND kind = ?3
			AND id = ?4)",
	)?
	.query_row(params![mailbox, log.as_bytes(), kind as u8, id], |row| {
		row.get(0)
	})
}

/// Rows by two IDs, and the size of what they hold.
type Sizes = Vec<(Vec<u8>, Vec<u8>, i64)>;

/// Recounts what a mailbox holds, but what is in the wait time, as orders change it.
fn recount(db: &Connection, mailbox: &[u8]) -> rusqlite::Result<()> {
	let logs: Vec<(i64, Vec<u8>)> = {
		let mut query = db.prepare_cached("SELECT id, log FROM logs WHERE mailbox = ?1")?;
		let rows = query.query_map([mailbox], |row| Ok((row.get(0)?, row.get(1)?)))?;
		rows.collect::<Result<_, _>>()?
	};
	let mut used: i64 = 0;
	for (row, log) in logs {
		let hides = Hides::of(db, mailbox, space_id(&log)?)?;
		if hides.all {
			continue;
		}
		let sizes = |sql: &str| -> rusqlite::Result<Sizes> {
			let mut query = db.prepare_cached(sql)?;
			let rows = query.query_map([row], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
			rows.collect()
		};
		// Headers: hidden whole by orders of bad items.
		for (id, _, size) in sizes(
			"SELECT id, x'', LENGTH(header) FROM accepted WHERE log = ?1
			UNION ALL SELECT id, x'', LENGTH(header) FROM waiting WHERE log = ?1",
		)? {
			if !hides.changes.contains(&id) {
				used += size;
			}
		}
		for (id, _, size) in sizes(
			"SELECT id, x'', LENGTH(payload) FROM payloads WHERE log = ?1
			UNION ALL SELECT id, x'', LENGTH(recipe) FROM recipes WHERE log = ?1",
		)? {
			if !hides.changes.contains(&id) && !hides.content.contains(&id) {
				used += size;
			}
		}
		for (id, _, size) in
			sizes("SELECT change, x'', LENGTH(key) FROM change_keys WHERE log = ?1")?
		{
			if !hides.changes.contains(&id) && !hides.content.contains(&id) {
				used += size;
			}
		}
		for (item, statement, size) in
			sizes("SELECT item, statement, LENGTH(key) FROM record_keys WHERE log = ?1")?
		{
			if !hides.items.contains(&item) && !hides.statements.contains(&statement) {
				used += size;
			}
		}
		for (item, sealed, size) in
			sizes("SELECT item, sealed, LENGTH(key) FROM blob_keys WHERE log = ?1")?
		{
			if !hides.items.contains(&item) && !hides.blobs.contains(&sealed) {
				used += size;
			}
		}
		for (item, _, size) in sizes("SELECT item, x'', LENGTH(page) FROM pages WHERE log = ?1")? {
			if !hides.items.contains(&item) {
				used += size;
			}
		}
		for (sealed, _, size) in sizes("SELECT sealed, x'', written FROM blobs WHERE log = ?1")? {
			if !hides.blobs.contains(&sealed) {
				used += size;
			}
		}
	}
	db.prepare_cached("UPDATE mailboxes SET used = ?2 WHERE mailbox = ?1")?
		.execute(params![mailbox, used])?;
	Ok(())
}

/// What the mailboxes hold, as tests look at it beside what replicas are answered: the running
/// count of each against a count anew, every order, and the bytes of each blob.
#[cfg(feature = "testing")]
impl MailboxStore {
	/// Every order of `mailbox` that is open or stopped, as an owner device reads them.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be read.
	pub fn orders_of(
		&self,
		mailbox: MailboxId,
	) -> Result<Vec<nibkeep_sync::mailbox::OrderState>, MailboxError> {
		self.read(|db| Ok(orders::states(db, mailbox.as_bytes())?))
	}

	/// A blob that a log of `mailbox` holds whole, by its sealed hash, hidden or not: its bytes,
	/// and whether it is a kept file.
	///
	/// # Errors
	///
	/// Returns an error if the database or the blob's file cannot be read.
	pub fn blob(
		&self,
		mailbox: MailboxId,
		log: SpaceId,
		sealed: &nibkeep_base::Hash,
	) -> Result<Option<(Vec<u8>, bool)>, MailboxError> {
		let key = headers::bytes(sealed);
		let kept = self.read(|db| {
			let Some(row) = log_row(db, mailbox.as_bytes(), log)? else {
				return Ok(None);
			};
			Ok(db
				.prepare_cached(
					"SELECT kept FROM blobs WHERE log = ?1 AND sealed = ?2 AND whole = 1",
				)?
				.query_row(params![row.id, key], |row| row.get::<_, bool>(0))
				.optional()?)
		})?;
		let Some(kept) = kept else {
			return Ok(None);
		};
		let bytes = objects::bytes(self, mailbox, log, &key)?;
		Ok(Some((bytes, kept)))
	}

	/// What each mailbox holds as it counted it as it went, and as a count anew gives:
	/// the two are the same.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be read or written.
	pub fn counted_and_recounted(&self) -> Result<BTreeMap<MailboxId, (u64, u64)>, MailboxError> {
		self.write(|db, _| {
			let counted: Vec<(Vec<u8>, u64)> = {
				let mut query = db.prepare("SELECT mailbox, used FROM mailboxes")?;
				let rows = query.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
				rows.collect::<Result<_, _>>()?
			};
			let mut both = BTreeMap::new();
			for (mailbox, used) in counted {
				recount(db, &mailbox)?;
				let recounted: u64 = db.query_row(
					"SELECT used FROM mailboxes WHERE mailbox = ?1",
					[&mailbox],
					|row| row.get(0),
				)?;
				// Put back what it counted, so that a test sees any later drift too.
				db.execute(
					"UPDATE mailboxes SET used = ?2 WHERE mailbox = ?1",
					params![mailbox, used],
				)?;
				both.insert(mailbox_id(&mailbox)?, (used, recounted));
			}
			Ok(both)
		})
	}
}
