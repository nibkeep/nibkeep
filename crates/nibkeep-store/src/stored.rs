//! A space's log and sealed blobs, kept on disk.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use getrandom::SysRng;
use nibkeep_base::{EntityId, Hash, SpaceId, StatementId};
use nibkeep_crypto::rand_core::{CryptoRng, UnwrapErr};
use nibkeep_crypto::{BlobBlocks, BlobReader, Key, SigningKey, seal_blob, seal_compressed_blob};
use nibkeep_files::Touched;
use nibkeep_log::{
	BlobKey, ChangeId, Claim, History, Kept, KeyOf, Kind, Log, LogError, Parcel, Payload, RULES,
	Received, SaidOfBlob, SealedPayload, SpaceKeys, WrappedBlobKey, WrappedChangeKey, WrappedKey,
};
use nibkeep_model::storage::Statements as _;
use nibkeep_model::{FieldName, Operation, TypeName, Value, fields};
use nibkeep_time::Clock;

use crate::blobs::{Blobs, HeldBlob, SPACES, Written, sync_directory};
use crate::changes::Changes;
use crate::damage::{self, Damage};
use crate::file::{KeptRow, LogFile, PlaceCheck, StoredPage, StoredPageId, Writes};
use crate::gone::{self, LogChanges};
use crate::index::{self, Fields, Postings};
use crate::lock::SpaceLock;
use crate::marks;
use crate::salvage::Salvage;
use crate::small::SmallBlob;
use crate::state_file::{Savepoint, SpecialFields};
use crate::{Found, StateFile, StoreError, version1};

pub use packs::{By, Counts, Loose, Made, Packed, Packs, Spare};
use purges::Naming;
pub use purges::{Going, Left, StalePack};
pub use releases::PackReadBack;
pub use versions::{Before, ContentReader};
use versions::{MOST_PROVEN, Prepared, Text, Version, With};

mod packs;
mod purges;
mod releases;
mod versions;

/// The context of the key that seals the state file's own key, derived from the replica's
/// storage key.
const STATE_CONTEXT: &str = "nibkeep 2026-10 state file";

/// A change that begins within this time of the last change saved belongs to a burst, such
/// as an import that saves them one at a time: the state file takes in the changes of a
/// burst in one transaction, which commits when a change comes later than that, when it
/// holds [`PENDING_CHANGES`], when the space is used again more than [`PENDING_FOR`] after
/// the first of them, before a batch begins, and when the space closes ([technical design:
/// the state file]). A change made on its own commits the state file at once, as before, and so does
/// each change while another program has the space open, which would wait meanwhile.
///
/// [technical design: the state file]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#75-the-state-file
const BURST_GAP: Duration = Duration::from_millis(100);
const PENDING_CHANGES: usize = 1_000;
const PENDING_FOR: Duration = Duration::from_secs(1);

/// How many bytes of small blobs are held in memory before they are saved.
const MOST_GATHERED: usize = 8 << 20;

/// The file in a space's folder that says that a program waits to make the state file anew
/// alone, after a purge, until the other programs that have the space open close it
/// ([technical design: several programs on one replica]): they see it at their next change, and close the space, which
/// opens again once the state file is made anew.
///
/// [technical design: several programs on one replica]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#78-several-programs-on-one-replica
const REMAKE: &str = "remake";

/// The folder in a space's folder of files being written, in which a repair builds the log
/// file anew, in a folder of its own ([`repair_folder`]).
const TEMPORARY: &str = "tmp";

/// The folder in a space's folder of files being written in which a repair builds the log
/// file anew ([`StoredLog::repair`]).
const REPAIRING: &str = "repair";

/// How many changes a repair takes in again in one batch.
const REPAIR_BATCH: usize = 1_000;

/// How long a purge waits for the other programs that have the space open to close it.
const PURGE_WAIT: Duration = Duration::from_secs(10);

/// How often a purge looks whether the others closed the space.
const PURGE_LOOK: Duration = Duration::from_millis(50);

/// How many times a change catches up with what others wrote before it gives up, as when
/// another program writes all the while.
const CATCH_UP_TRIES: usize = 10;

/// Where a stored log reads the time that tells the changes of a burst from changes made one
/// by one: the system's monotonic clock, unless a test sets another, so that the same
/// changes form the same bursts on every machine, however fast.
#[derive(Clone)]
pub struct Ticks(Arc<dyn Fn() -> Instant + Send + Sync>);

impl Ticks {
	/// The system's monotonic clock.
	#[must_use]
	pub fn system() -> Self {
		Self(Arc::new(Instant::now))
	}

	/// A clock that `now` reads.
	#[must_use]
	pub fn from_fn(now: impl Fn() -> Instant + Send + Sync + 'static) -> Self {
		Self(Arc::new(now))
	}

	/// The time now.
	fn now(&self) -> Instant {
		(self.0)()
	}
}

impl std::fmt::Debug for Ticks {
	fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		formatter.write_str("Ticks")
	}
}

/// Randomness for the state file: its key, and the nonces of what is written to it.
fn state_rng() -> UnwrapErr<SysRng> {
	UnwrapErr(SysRng)
}

/// The path of a space's log file in a replica's data directory.
#[must_use]
pub fn log_path(root: &Path, space: SpaceId) -> PathBuf {
	root.join(SPACES).join(space.to_string()).join("log.sqlite")
}

/// A space's log, kept on disk: what changes the log is saved before the call returns,
/// and opening the file builds the log again. The space's sealed blobs are kept in the
/// replica's directory `blobs`, which its spaces share, and written through the directory
/// `tmp` beside the log file.
pub struct StoredLog {
	blobs: Blobs,
	/// The log, whose history is the log file, and whose state is kept in the state file
	/// beside it.
	log: Log<StateFile, LogFile>,
	/// The key that seals the state file's own key, to make the file again.
	state_key: Key,
	/// The fields the indexes in the state file were built with, as they were last read or
	/// written, if they were built.
	index_built_with: Option<SpecialFields>,
	max_drift_millis: u64,
	/// The fields the space treats specially: secret ones, those whose last writer wins, of
	/// which search finds only the value written last, codes and those with one value.
	special: SpecialFields,
	/// Whether the person locked the secrets, so that building the log again must not open
	/// them.
	locked: bool,
	/// Whether a purge still waits for the write-ahead log to be truncated.
	unshredded: bool,
	/// Whether the log can be used, or is behind or broken.
	standing: Standing,
	/// How many times the log was built again from the files since the space was opened.
	reloads: u64,
	/// The batch of changes that is open, if one is.
	batch: Option<Batch>,
	/// The changes of a burst that the state file's transaction holds, saved to the log file
	/// and not committed to the state file yet, if any. Reading the log commits them once
	/// they have waited long enough, so they are kept where reading can change them.
	pending: Cell<Option<Pending>>,
	/// Whether a read is in progress, in which no burst commits: the read sees one state.
	reading: Cell<bool>,
	/// When a change was last saved, which tells a burst from changes made one by one.
	last_saved: Option<Instant>,
	/// When the change being made began, if one is: within [`BURST_GAP`] of the last change
	/// saved, it belongs to a burst.
	change_began: Option<Instant>,
	/// Where the times of bursts are read.
	ticks: Ticks,
	/// The file that says that a program waits to make the state file anew.
	remake: PathBuf,
	/// The two files' counts of what other connections committed, as this stored log last
	/// caught up with them: when either moves, another program, or another stored log of
	/// the space, wrote to it.
	seen: (i64, i64),
	/// What the replica keeps apart of what purges destroy, if it waits before purging.
	waiting: Waiting,
	/// The small blobs sealed or received here that are not saved yet.
	gathering: Gathering,
	/// How the contents of new versions are put together, each until the change that states it
	/// is committed.
	prepared: BTreeMap<Version, Prepared>,
	/// The contents that were to be imported and that the replica held already, until a change
	/// states them: another program may find one that a pack gives, and delete it.
	relied: BTreeSet<Hash>,
	/// The lock on the space, held shared while the space is open here, and alone while
	/// this stored log must run alone. It is the last field, so that it is released after
	/// everything else is dropped, such as a damaged state file that is deleted then.
	lock: SpaceLock,
}

/// How a stored log keeps apart what purges destroy, on a replica that waits before purging
/// ([technical design: copies that wait]).
///
/// [technical design: copies that wait]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#911-copies-that-wait
#[derive(Clone, Copy, Debug, Default)]
struct Waiting {
	/// Whether the replica waits, so keeps it apart.
	keeping: bool,
	/// The wall clock time that the call under way gave, if it took one, in milliseconds
	/// since 1970: when a purge that it takes in is received. Saving what it destroyed
	/// takes it.
	last_wall: Option<u64>,
	/// Whether a change that restores came to count since what this replica keeps apart was
	/// last given back, so that [`StoredLog::take_back_kept`] has something to do.
	restored: bool,
}

/// The small blobs that a stored log holds in memory, to save them together
/// ([`StoredLog::gather_blobs`]).
#[derive(Debug, Default)]
struct Gathering {
	/// Whether it goes on gathering, or saves each at once.
	on: bool,
	/// Those sealed here, each with when: their keys wait in the log file's memory
	/// ([`LogFile::gather_keys`]), and are saved with them.
	sealed: Vec<(Hash, u64)>,
}

/// Whether a stored log can be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Standing {
	/// It can.
	Usable,
	/// The log could not be built again, as the state file must be made anew, which only a
	/// program that has the space alone may do: the log is empty, and the space is to be
	/// closed, and opened again once the others close it too. The next change tries again.
	Behind,
	/// Saving failed and building the log again from the file failed too: the log is empty
	/// until the space is opened again.
	Broken,
}

/// Changes of a burst that the state file holds and has not committed yet.
#[derive(Clone, Copy)]
struct Pending {
	/// How many changes.
	changes: usize,
	/// When the first was saved.
	since: Instant,
	/// Whether the change being made has a savepoint in the transaction.
	savepoint: bool,
	/// Whether the transaction that held the changes ended already, in an error of the
	/// state file that was not damage: the log file holds the changes, and the state file
	/// takes them in when the log is built again from the files, before the next change.
	lost: bool,
}

impl Drop for StoredLog {
	fn drop(&mut self) {
		self.forget_all_prepared();
		self.commit_pending();
		// A damaged state file is deleted as it goes, but only by a program that has the
		// space alone; otherwise it is marked, for the first that has it alone.
		if self.postings().is_damaged() {
			if self.lock.alone() {
				damage::forget(self.file().path(), Damage::State);
			} else {
				self.postings().keep();
				damage::note(self.file().path(), Damage::State);
			}
		}
	}
}

/// What a repair of a log file did ([`StoredLog::repair`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Repaired {
	/// How many changes it took in again, of those that still read.
	pub kept: usize,
	/// How many rows of changes it lost: those that did not read, or held a change that did
	/// not decode, or that the log refuses now, as one whose signature is not valid. Other
	/// replicas give them again when the replica syncs.
	pub lost: usize,
}

/// A batch of changes that is open ([technical design: saving in batches]): one transaction of each file
/// spans it, and each change in it has a savepoint of its own.
///
/// [technical design: saving in batches]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#77-saving-in-batches
struct Batch {
	/// The keys to build the log again with, if the files fail.
	keys: SpaceKeys,
	/// Whether the files failed, which left out every change of the batch.
	lost: bool,
	/// Whether a change received in the batch purged: once the batch is saved, the
	/// write-ahead log is truncated, and the state file written anew if the purge took away
	/// what it holds.
	purged: bool,
	/// The sealed hashes of the blobs whose files are to go once the batch is saved, as its
	/// purges destroyed their keys.
	released: Vec<Hash>,
	/// New texts of versions whose changes are in the batch, to put in place once it is saved.
	texts: Vec<Text>,
}

/// What reading a sealed blob's file in full against its sealed hash found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SealedCheck {
	/// It holds its sealed hash; its size in bytes.
	Intact(u64),
	/// It holds other bytes, read twice.
	Damaged,
	/// The replica does not hold it, as when a purge deleted it meanwhile.
	Gone,
	/// The check stopped before the end, as asked.
	Stopped,
}

/// What reading a sealed blob in full with its key found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpenedCheck {
	/// It holds the content that its key claims.
	Holds {
		/// The content.
		content: Hash,
		/// The other wrapped keys of the blob, which say something else and so are wrong: they
		/// were dropped.
		dropped: Vec<WrappedBlobKey>,
	},
	/// Its bytes are intact, and hold another content than its key claims, or none: these
	/// wrapped keys, which say so, were dropped.
	WrongKey(Vec<WrappedBlobKey>),
	/// It holds other bytes than its sealed hash says, read twice.
	Damaged,
	/// It was not read whole: the replica does not hold it, or opened no key for it, or the
	/// check stopped before the end, as asked.
	Unread,
}

/// The files in a replica's blob directory, by what a space's log knows of them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BlobInventory {
	/// The content hashes of the space's blobs that the replica holds a copy of and can
	/// read, new text of versions that was sealed apart included.
	pub held: Vec<Hash>,
	/// How many of the space's sealed files have keys that the replica cannot open yet,
	/// such as keys of a space key it has not received.
	pub waiting: usize,
	/// The sealed hashes of the files that no key of the space or of the replica's other
	/// spaces opens, and that neither a purge explains nor a crash that cut their writing
	/// short: unless a key arrives, their content is lost.
	pub keyless: Vec<Hash>,
	/// Files that are not sealed blobs at all.
	pub unknown: Vec<PathBuf>,
}

impl StoredLog {
	/// Opens a space's log file, creating it and its directory if needed, as the log's
	/// history, which the log reads as it needs it, checking each change it reads against
	/// the tag that `storage`, the replica's storage key, makes. The state is in the state
	/// file beside the log file, which takes in the changes it does not cover yet, and is
	/// made again if it cannot be used, as the storage specification says in section 5. The
	/// fields that the state file's indexes were built with, secret and whose last writer
	/// wins, are the space's special fields until [`StoredLog::set_fields`] says otherwise,
	/// unless `secret_fields` holds a field that they do not: the space's types made them
	/// special when it was last open. Holds a shared lock on the space until the stored log
	/// is dropped, so that several programs, and several stored logs in one, have it open at
	/// once, each catching up with what the others write before it writes
	/// ([technical design: several programs on one replica]). Unless another has the space open, finishes what a crash
	/// interrupted: puts blobs whose keys were saved in place, and deletes the other files
	/// that were being written; and deletes the files of purged blobs that no other space of
	/// the replica keeps a key for ([technical design: blobs]).
	///
	/// [technical design: several programs on one replica]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#78-several-programs-on-one-replica
	/// [technical design: blobs]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#79-blobs
	///
	/// # Errors
	///
	/// Returns [`StoreError::InUse`] if another program has the space to itself for a moment,
	/// or waits to, or the state file must be made anew while another has the space open;
	/// and an error if the file cannot be opened, is not a log file of this version, or is
	/// damaged.
	pub fn open(
		path: &Path,
		space: SpaceId,
		keys: &SpaceKeys,
		storage: &Key,
		max_drift_millis: u64,
		secret_fields: impl IntoIterator<Item = FieldName>,
	) -> Result<Self, StoreError> {
		if let Some(directory) = path.parent() {
			fs::create_dir_all(directory)?;
		}
		let lock = SpaceLock::shared(&path.with_file_name("lock"))?;
		// Alone, a stored log puts the space in order after a crash, and may make the state
		// file anew; while others have the space open, it takes the space as they keep it.
		let alone = lock.alone();
		let remake = path.with_file_name(REMAKE);
		if !alone && remake.exists() {
			return Err(StoreError::InUse);
		}
		if alone {
			// What a repair cut short left, and a state file that a program found damaged
			// while others had the space open.
			let _ = fs::remove_dir_all(repair_folder(path));
			if damage::found_damaged(path) == Some(Damage::State) {
				crate::state_file::remove_files(&path.with_file_name("state.sqlite"))?;
				damage::forget(path, Damage::State);
			}
		}
		if version1::is_one(path) {
			if !alone {
				return Err(StoreError::InUse);
			}
			write_log_anew(path, space, keys, storage)?;
		}
		let mut file = LogFile::open(path, space, storage)?;
		let blobs = Blobs::of_log(path, space);
		let secret_fields: BTreeSet<FieldName> = secret_fields.into_iter().collect();
		let state_key = storage.derive(STATE_CONTEXT);
		let state = open_state(
			&path.with_file_name("state.sqlite"),
			&state_key,
			file.rows(),
			alone,
		)?;
		if alone && let Ok(Some(mark)) = state.mark() {
			file.forget_later(&mark)?;
		}
		// Before the special fields are read, so that what others write meanwhile is caught up
		// with later, unless building tells that it was read.
		let seen = (file.data_version()?, state.data_version()?);
		// The fields the indexes were built with, which the space's types made special last
		// time, count until the space says otherwise, unless more fields are secret now.
		let special = match state.indexed_fields() {
			Ok(Some(built)) if secret_fields.is_subset(&built.secret) => built,
			_ => SpecialFields {
				secret: secret_fields,
				..SpecialFields::default()
			},
		};
		let mut log = Log::with_history(space, Clock::new(max_drift_millis), state, file);
		log.set_secret_fields(special.secret.iter().cloned());
		let seen = build(
			(&mut log, seen),
			keys,
			max_drift_millis,
			&state_key,
			&special,
			&|| alone,
		)?;
		let mut stored = Self {
			remake,
			seen,
			lock,
			blobs,
			log,
			state_key,
			index_built_with: None,
			max_drift_millis,
			special,
			locked: false,
			unshredded: false,
			standing: Standing::Usable,
			reloads: 0,
			batch: None,
			pending: Cell::new(None),
			reading: Cell::new(false),
			last_saved: None,
			change_began: None,
			ticks: Ticks::system(),
			waiting: Waiting::default(),
			gathering: Gathering::default(),
			prepared: BTreeMap::new(),
			relied: BTreeSet::new(),
		};
		stored.note_index();
		stored.recover_blobs()?;
		if stored.lock.is_alone() {
			// Alone, nothing was missed, and the state file may have been made anew, with a
			// count of its own.
			stored.seen = stored.versions()?;
			let _ = fs::remove_file(&stored.remake);
		}
		stored.lock.share();
		Ok(stored)
	}

	/// Catches up with what other programs, or other stored logs of the space in this one,
	/// wrote to the space since this one last read it, if they did: builds the log again
	/// from the files, which takes in what they wrote. Returns whether it did. A change
	/// catches up by itself before it writes; a caller that keeps what it read of the space,
	/// such as its types, catches up first to read them again.
	///
	/// # Errors
	///
	/// Returns [`StoreError::InUse`] if the state file must be made anew while another
	/// program has the space open, and an error if the files cannot be read.
	pub fn catch_up(&mut self, keys: &SpaceKeys) -> Result<bool, StoreError> {
		// A batch holds both files' write locks: nobody else wrote.
		if self.batch.is_some() {
			return Ok(false);
		}
		if self.standing != Standing::Behind {
			self.check_usable()?;
			if self.versions()? == self.seen {
				return Ok(false);
			}
		}
		self.commit_pending();
		self.reload(keys);
		self.check_usable()?;
		Ok(true)
	}

	/// How many times the log was built again from the files since the space was opened,
	/// as after another program wrote to it, or saving failed.
	#[must_use]
	pub const fn reloads(&self) -> u64 {
		self.reloads
	}

	/// The two files' counts of what other connections committed.
	fn versions(&self) -> Result<(i64, i64), StoreError> {
		Ok((self.file().data_version()?, self.postings().data_version()?))
	}

	/// Has the space's first change govern it, as [`Log::expect_governed`] says: a change
	/// without parents that does not is rejected.
	pub fn expect_governed(&mut self) {
		self.log.expect_governed();
	}

	/// Takes as the space's first change only one of `roots`, as [`Log::expect_roots`] says.
	pub fn expect_roots(&mut self, roots: impl IntoIterator<Item = ChangeId>) {
		self.log.expect_roots(roots);
	}

	/// Takes as the space's first change one of `roots` too, as [`Log::expect_roots_too`]
	/// says.
	pub fn expect_roots_too(&mut self, roots: impl IntoIterator<Item = ChangeId>) {
		self.log.expect_roots_too(roots);
	}

	/// Reads the times of bursts of changes from `ticks` from now on, instead of the
	/// system's monotonic clock: tests give a clock of their own, so that the same changes
	/// form the same bursts on every machine. Times read from the clock before are not
	/// compared with those of the new one: the next change begins anew, and commits a burst
	/// pending from before, whose second is counted again from now.
	pub fn set_ticks(&mut self, ticks: Ticks) {
		self.last_saved = None;
		if let Some(mut pending) = self.pending.get() {
			pending.since = ticks.now();
			self.pending.set(Some(pending));
		}
		self.ticks = ticks;
	}

	/// How many changes saved to the log file the state file holds in a transaction that
	/// has not committed yet: those of a burst, which commit together.
	#[must_use]
	pub fn pending_changes(&self) -> usize {
		self.pending.get().map_or(0, |pending| pending.changes)
	}

	/// Commits the changes of a burst that the state file holds, if any, as closing the
	/// space does: for a program that made a few changes at once and stays open, so that
	/// another program can open the space at once. Nothing is committed during a batch, a
	/// change or a read, which sees one state. A failure leaves the state file behind the log
	/// file, which the next change, or opening the space again, takes in.
	pub fn end_burst(&mut self) {
		if self.change_began.is_none() && !self.reading.get() {
			self.commit_pending();
		}
	}

	/// Commits the changes of a burst that the state file holds, if any, when the space
	/// closes. A change half made, which the log file never got, such as one a panic cut
	/// short, is left out first. A failure leaves the state file behind the log file, which
	/// opening the space again takes in.
	fn commit_pending(&mut self) {
		let Some(pending) = self.pending.take() else {
			return;
		};
		if self.batch.is_some() || pending.lost || !self.postings().in_transaction() {
			return;
		}
		if pending.savepoint {
			let _ = self
				.log
				.storage_mut()
				.rollback_to_savepoint(Savepoint::Change);
		}
		let _ = self.log.storage_mut().commit();
	}

	/// The log. After a failure that left the log file unreadable, it is empty. On the way,
	/// the changes of a burst that have waited a second commit to the state file, so that a
	/// burst that stopped does not hold them long once the space is used again.
	#[must_use]
	pub fn log(&self) -> &Log<StateFile, LogFile> {
		self.settle();
		&self.log
	}

	/// Commits the changes of a burst that have waited [`PENDING_FOR`], unless a change is
	/// being made. If that fails, the log file holds them, and the next change has the log
	/// built again from the files, which takes them in.
	fn settle(&self) {
		if let Some(mut pending) = self.pending.get()
			&& !pending.savepoint
			&& !pending.lost
			&& !self.reading.get()
			&& self.change_began.is_none()
			&& self.batch.is_none()
			&& self.ticks.now().duration_since(pending.since) >= PENDING_FOR
			&& self.postings().in_transaction()
		{
			if self.postings().commit().is_ok() {
				self.pending.set(None);
			} else {
				pending.lost = true;
				self.pending.set(Some(pending));
			}
		}
	}

	/// Commits a change, as [`Log::commit`] does, and saves it. If it states a version of a
	/// file that [`StoredLog::import_version`] kept as a recipe, the recipe goes with it.
	///
	/// # Errors
	///
	/// Returns the errors of [`Log::commit`], or an error if saving fails, in which case
	/// the change is not committed.
	pub fn commit(
		&mut self,
		author: &SigningKey,
		keys: &SpaceKeys,
		operations: Vec<Operation>,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<Parcel, StoreError> {
		let Some((of, prepared)) = self.take_prepared(&operations)? else {
			return self.commit_with_recipe(author, keys, (operations, None), wall_millis, rng);
		};
		let with = With {
			recipe: Some(prepared.encoded()),
			text: prepared.text(),
			needs: Vec::new(),
		};
		let committed = self.commit_version(author, keys, (operations, with), wall_millis, rng);
		match prepared.text() {
			Some(text) if committed.is_err() && self.saved_text(text).unwrap_or(false) => {
				self.settle_text(text);
			}
			_ if committed.is_err() => self.keep_prepared(of, prepared),
			_ => match (prepared.into_text(), &mut self.batch) {
				(Some(text), Some(batch)) => batch.texts.push(text),
				(Some(text), None) => self.settle_text(&text),
				(None, _) => {}
			},
		}
		committed
	}

	/// Commits a change, as [`Log::commit_with_recipe`] does, and saves it with its recipe.
	///
	/// # Errors
	///
	/// As [`StoredLog::commit`].
	pub fn commit_with_recipe(
		&mut self,
		author: &SigningKey,
		keys: &SpaceKeys,
		(operations, recipe): (Vec<Operation>, Option<Vec<u8>>),
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<Parcel, StoreError> {
		let with = With {
			recipe,
			text: None,
			needs: Vec::new(),
		};
		self.commit_version(author, keys, (operations, with), wall_millis, rng)
	}

	/// Commits a change with what comes with the version of a file that it states.
	fn commit_version(
		&mut self,
		author: &SigningKey,
		keys: &SpaceKeys,
		(operations, with): (Vec<Operation>, With<'_>),
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<Parcel, StoreError> {
		// A change that governs may set aside or bring back purges, which delete files at
		// once, so it is made outside a batch.
		if self.batch.is_some() {
			for operation in &operations {
				if self.log.governs(operation)? {
					return Err(StoreError::InBatch);
				}
			}
		}
		let With {
			recipe,
			text,
			needs,
		} = with;
		// A copy for a second try, if the first finds the state file damaged.
		let again = operations.clone();
		let mut first = Some(operations);
		self.changing(keys, |stored| {
			let operations = first.take().unwrap_or_else(|| again.clone());
			stored.check_needs(&operations, &needs, keys)?;
			stored.waiting.last_wall = Some(wall_millis);
			let parcel = stored.log.commit_with_recipe(
				author,
				keys,
				(operations, recipe.clone()),
				wall_millis,
				rng,
			)?;
			let applied = stored.log.take_applied();
			if let Some(text) = text {
				stored.add_text(text, keys, rng)?;
			}
			let mut writes = Writes {
				verified: Vec::from_iter(text.map(|text| (text.sealed(), text.sealed_at()))),
				changes: vec![parcel.clone()],
				..Writes::default()
			};
			// A change that governs may have set aside purges, or brought one back.
			let purged_blobs = stored.save_destroyed(&mut writes, &applied, keys)?;
			stored.remove_blob_files(&purged_blobs);
			Ok(parcel)
		})
	}

	/// Begins a batch of changes, which [`StoredLog::end_batch`] saves together
	/// ([technical design: saving in batches]): until then, the changes that [`StoredLog::commit`] makes are
	/// read here, but not saved, and so are the changes and record keys that
	/// [`StoredLog::receive`] and [`StoredLog::receive_wrapped_key`] receive. A change that
	/// is refused leaves the others of the batch. If the files fail, the log is built again
	/// from them with `keys`, and every change of the batch is left out. Nothing else that
	/// writes, such as a purge, a change that governs, or receiving a blob or its key, is
	/// done while a batch is open.
	///
	/// [technical design: saving in batches]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#77-saving-in-batches
	///
	/// # Errors
	///
	/// Returns [`StoreError::InBatch`] if a batch is open already, or an error if the files
	/// fail.
	pub fn begin_batch(&mut self, keys: &SpaceKeys) -> Result<(), StoreError> {
		self.check_not_in_batch()?;
		if self.standing == Standing::Behind || self.postings().is_damaged() || self.pending_lost()
		{
			self.reload(keys);
		}
		self.check_usable()?;
		self.build_index()?;
		// The changes of a burst commit before the batch, which commits as a whole.
		if self.pending.get().is_some() {
			self.commit_state(keys)?;
		}
		self.begin_writing(keys)?;
		if let Err(error) = self.log.storage_mut().begin() {
			let _ = self.file_mut().rollback();
			return Err(error);
		}
		self.batch = Some(Batch {
			keys: keys.clone(),
			lost: false,
			purged: false,
			released: Vec::new(),
			texts: Vec::new(),
		});
		Ok(())
	}

	/// Whether a batch of changes is open.
	#[must_use]
	pub const fn in_batch(&self) -> bool {
		self.batch.is_some()
	}

	/// Whether a change received in the open batch purged. What it destroyed leaves the
	/// disk once the batch ends, so a caller ends the batch soon.
	#[must_use]
	pub fn batch_purged(&self) -> bool {
		self.batch.as_ref().is_some_and(|batch| batch.purged)
	}

	/// Whether another stored log, here or in another program, has the space open now: it
	/// would wait for the write locks while a batch holds them.
	#[must_use]
	pub fn shared_with_others(&self) -> bool {
		self.lock.shared_with_others()
	}

	/// Ends the batch of changes, and saves them: commits the log file, which is then
	/// synchronized, then the state file. If only the state file fails, the changes are
	/// saved, and the state file takes them in from the log file. Once saved, what the
	/// batch's purges destroyed leaves the disk: the files of their blobs go, the
	/// write-ahead log is truncated, and the state file is written anew if they took away
	/// what it holds, as after a single change that purges.
	///
	/// # Errors
	///
	/// Returns [`StoreError::NoBatch`] if no batch is open, [`StoreError::BatchLost`] if the
	/// files failed while it was, or an error if saving fails, in which case none of its
	/// changes is saved.
	pub fn end_batch(&mut self) -> Result<(), StoreError> {
		let batch = self.batch.take().ok_or(StoreError::NoBatch)?;
		let ended = self.save_batch(&batch);
		for text in &batch.texts {
			self.settle_text(text);
		}
		ended
	}

	/// Saves the changes of a batch, as [`StoredLog::end_batch`] says.
	fn save_batch(&mut self, batch: &Batch) -> Result<(), StoreError> {
		if batch.lost {
			return Err(StoreError::BatchLost);
		}
		if !self.both_in_transaction() {
			// A read found a file failing, which ended its transaction.
			self.reload(&batch.keys);
			return Err(StoreError::BatchLost);
		}
		if let Err(error) = self.file_mut().commit() {
			self.reload(&batch.keys);
			return Err(error);
		}
		// The log file holds the batch from here on: a state file that fails is built again
		// from it, as after a single change.
		self.pending.set(None);
		self.release_blob_files(&batch.released);
		let saved = if self.log.take_stale() {
			self.remake_state(&batch.keys);
			if self.standing == Standing::Broken {
				Err(StoreError::Broken)
			} else {
				Ok(())
			}
		} else if self.mark_state().is_err() || self.log.storage_mut().commit().is_err() {
			self.reload(&batch.keys);
			self.check_usable()
		} else {
			Ok(())
		};
		if batch.purged || self.unshredded {
			self.unshredded = !self.file().truncate_wal().unwrap_or(false);
		}
		saved
	}

	/// Leaves out every change of the batch that is open, if one is, and builds the log
	/// again from the files: for a batch that cannot end, such as when the program that
	/// made it panicked.
	pub fn abandon_batch(&mut self) {
		if let Some(batch) = self.batch.take()
			&& !batch.lost
		{
			self.reload(&batch.keys);
			for text in &batch.texts {
				self.settle_text(text);
			}
		}
	}

	/// Receives a change with what came of its payload and key, as [`Log::receive`] does,
	/// and saves what the log keeps. Waiting changes that are rejected for good on the way
	/// leave the file. In a batch, it is saved with the batch, and what a purge destroys
	/// leaves the disk once the batch is saved, as [`StoredLog::end_batch`] says; a change
	/// that governs is received outside a batch, as [`StoredLog::commit`] makes one, and so
	/// is a change that waiting changes wait for, which may govern.
	///
	/// # Errors
	///
	/// Returns [`StoreError::InBatch`] for a change that governs, or that waiting changes
	/// wait for, while a batch is open; the errors of [`Log::receive`]; or an error if saving
	/// fails, in which case the change is not kept.
	pub fn receive(
		&mut self,
		parcel: &Parcel,
		keys: &SpaceKeys,
		wall_millis: u64,
	) -> Result<Received, StoreError> {
		if self.batch.is_some()
			&& (parcel.change.kind() == Kind::Governing || self.log.is_awaited(parcel.id()))
		{
			return Err(StoreError::InBatch);
		}
		let received = self.changing(keys, |stored| {
			stored.receive_saving(parcel, keys, wall_millis)
		})?;
		Ok(received?)
	}

	/// Receives the sealed payload of a change, as [`Log::receive_payload`] does, and saves
	/// it if the log keeps it.
	///
	/// # Errors
	///
	/// Returns the errors of [`Log::receive_payload`], or an error if saving fails, in
	/// which case the payload is not kept.
	pub fn receive_payload(
		&mut self,
		id: ChangeId,
		payload: &SealedPayload,
		keys: &SpaceKeys,
	) -> Result<(), StoreError> {
		self.check_not_in_batch()?;
		self.changing(keys, |stored| {
			let kept = stored.log.receive_payload(id, payload.clone(), keys);
			stored.save_part(id, kept, keys)
		})
	}

	/// Receives a wrapped key of a change, as [`Log::receive_change_key`] does, and saves it
	/// if the log keeps it.
	///
	/// # Errors
	///
	/// Returns the errors of [`Log::receive_change_key`], or an error if saving fails, in
	/// which case the key is not kept.
	pub fn receive_change_key(
		&mut self,
		id: ChangeId,
		key: &WrappedChangeKey,
		keys: &SpaceKeys,
	) -> Result<(), StoreError> {
		self.check_not_in_batch()?;
		self.changing(keys, |stored| {
			let kept = stored.log.receive_change_key(id, key.clone(), keys);
			stored.save_part(id, kept, keys)
		})
	}

	/// Applies the changes that `keys` let the log read now, as [`Log::open_changes`] does,
	/// for example after the replica received an older space key, and saves what they
	/// changed. Returns those changes.
	///
	/// # Errors
	///
	/// Returns an error if the state file cannot be written.
	pub fn open_changes(&mut self, keys: &SpaceKeys) -> Result<BTreeSet<ChangeId>, StoreError> {
		self.check_not_in_batch()?;
		self.changing(keys, |stored| {
			let opened = stored.log.open_changes(keys);
			let applied = stored.log.take_applied();
			opened?;
			// The log file records them applied, and the state file takes them in, with
			// what the governing changes read now set aside or brought back.
			let purged_blobs = stored.save_destroyed(&mut Writes::default(), &applied, keys)?;
			stored.remove_blob_files(&purged_blobs);
			Ok(applied.iter().map(|(change, _)| *change).collect())
		})
	}

	/// Follows the groups in this space, as the replica's copies of their logs say, as
	/// [`Log::follow`] does, and saves what deciding again changed. A program follows them
	/// each time it opens the space, before it takes or makes changes there.
	///
	/// # Errors
	///
	/// Returns the errors of [`Log::follow`], or an error if saving fails.
	pub fn follow(
		&mut self,
		groups: &[nibkeep_governance::Followed],
		keys: &SpaceKeys,
	) -> Result<(), StoreError> {
		self.check_not_in_batch()?;
		self.changing(keys, |stored| {
			let followed = stored.log.follow(groups.to_vec(), keys);
			let applied = stored.log.take_applied();
			followed?;
			let purged_blobs = stored.save_destroyed(&mut Writes::default(), &applied, keys)?;
			stored.remove_blob_files(&purged_blobs);
			Ok(())
		})
	}

	/// Whether the rules of an earlier version decided which of the space's changes count, so
	/// that they are to be decided again ([`StoredLog::decide_again`]).
	///
	/// # Errors
	///
	/// Returns an error if the log file cannot be read.
	pub fn is_outdated(&self) -> Result<bool, StoreError> {
		Ok(self.file().rules()? != RULES)
	}

	/// Forgets what was found of the space's packs, so that it is found again
	/// ([`StoredLog::take_in_packs`]): before anything goes by it after an update from a version
	/// that went by a pack before it read all of it.
	///
	/// # Errors
	///
	/// Returns an error if the log file cannot be read or written.
	pub fn forget_packs(&mut self) -> Result<(), StoreError> {
		self.check_usable()?;
		self.check_not_in_batch()?;
		let rows = self.file().pack_rows()?;
		let writes = Writes {
			unknown_packs: rows.into_iter().map(|row| row.statement).collect(),
			..Writes::default()
		};
		if !writes.is_empty() {
			self.commit_pending();
			self.save_records(&writes)?;
		}
		Ok(())
	}

	/// Decides again which of all the changes count, by the rules of today, and saves it, with
	/// what it changed: once after an update that changed the rules, when the space follows its
	/// groups.
	///
	/// # Errors
	///
	/// Returns the errors of [`Log::decide_again`], or an error if saving fails.
	pub fn decide_again(&mut self, keys: &SpaceKeys) -> Result<(), StoreError> {
		self.check_not_in_batch()?;
		self.changing(keys, |stored| {
			stored.file().write_holders_anew()?;
			let decided = stored.log.decide_again(keys);
			let applied = stored.log.take_applied();
			decided?;
			stored.file().set_rules(RULES)?;
			let purged_blobs = stored.save_destroyed(&mut Writes::default(), &applied, keys)?;
			stored.remove_blob_files(&purged_blobs);
			Ok(())
		})
	}

	/// Saves a change whose payload or key the log kept, and what applying it changed, in a
	/// transaction of the state file.
	fn save_part(
		&mut self,
		id: ChangeId,
		kept: Result<bool, LogError>,
		keys: &SpaceKeys,
	) -> Result<(), StoreError> {
		let applied = self.log.take_applied();
		if !kept? {
			return Ok(());
		}
		let mut writes = Writes {
			completed: self.waiting_parcel(id)?.into_iter().collect(),
			..Writes::default()
		};
		let purged_blobs = self.save_destroyed(&mut writes, &applied, keys)?;
		self.remove_blob_files(&purged_blobs);
		Ok(())
	}

	/// Receives a change and saves what changed, in a transaction of the state file. The
	/// log's refusal is returned once what it changed is saved, such as waiting changes that
	/// it rejected for good on the way.
	fn receive_saving(
		&mut self,
		parcel: &Parcel,
		keys: &SpaceKeys,
		wall_millis: u64,
	) -> Result<Result<Received, LogError>, StoreError> {
		let rejected_before: BTreeSet<ChangeId> = self.log.rejected().keys().copied().collect();
		let id = parcel.id();
		self.waiting.last_wall = Some(wall_millis);
		let naming = match self.going_with(parcel, keys)? {
			Some(going) => self.recipes_naming(&going, keys)?,
			None => Naming::new(),
		};
		let received = self.log.receive(parcel.clone(), keys, wall_millis);
		let applied = self.log.take_applied();
		if received == Err(LogError::Storage) {
			// Nothing is saved: the log no longer matches the state file.
			return Err(LogError::Storage.into());
		}
		let rejected: Vec<ChangeId> = self
			.log
			.rejected()
			.keys()
			.filter(|id| !rejected_before.contains(id))
			.copied()
			.collect();
		let mut writes = Writes {
			rejected,
			purged_recipes: self.naming_gone(naming)?,
			..Writes::default()
		};
		match &received {
			Err(_) | Ok(Received::Duplicate) => {}
			Ok(Received::Completed) => writes.completed.extend(self.waiting_parcel(id)?),
			Ok(Received::Waiting | Received::Accepted(_)) => {
				writes.changes.extend(self.log.parcel(id)?);
			}
		}
		let purged_blobs = self.save_destroyed(&mut writes, &applied, keys)?;
		self.remove_blob_files(&purged_blobs);
		Ok(received)
	}

	/// Saves `writes`, what applying changes did, and the deletion of what purges destroyed
	/// in the last call to the log: only purges of changes that count, which the log says,
	/// and not those it set aside. Returns the sealed hashes of the blobs whose files are to
	/// go, once saved.
	fn save_destroyed(
		&mut self,
		writes: &mut Writes,
		applied: &[(ChangeId, Payload)],
		keys: &SpaceKeys,
	) -> Result<Vec<Hash>, StoreError> {
		let destroyed = self.log.take_destroyed();
		let purges = !destroyed.is_empty();
		// What a replica that waits keeps apart is saved with the purge that destroyed it, and
		// when it came: the time that the call which brought it gave, or else now.
		let received = self.waiting.last_wall.take().unwrap_or_else(wall_now);
		for (purge, part) in destroyed.kept {
			writes.kept.push(KeptRow {
				purge,
				part,
				received,
			});
		}
		self.waiting.restored |= !destroyed.restored.is_empty();
		if !destroyed.restored.blobs.is_empty() {
			writes.wanted_recipes = self.recipes_wanted_again(keys)?;
		}
		for sealed in &destroyed.blobs {
			writes.unheld.push(*sealed);
		}
		self.take_in(applied, keys)?;
		self.save(writes, purges, keys)?;
		Ok(destroyed.blobs)
	}

	/// What SQLite's own check of the log file finds wrong: nothing if it is sound.
	///
	/// # Errors
	///
	/// Returns an error if the database fails.
	pub fn integrity_problems(&self) -> Result<Vec<String>, StoreError> {
		self.file().integrity_problems()
	}

	/// Reads the whole log file and tells what it finds wrong, nothing if it is sound: SQLite's
	/// own check, each change against its tag, ID and sealed payload and the columns that its
	/// header tells, and every stored key; `None` if `stop` said to stop first. Damage that it
	/// finds is noted, for a repair ([`StoredLog::repair`]).
	///
	/// What fails to read is among what it finds wrong.
	#[must_use]
	pub fn check_log_file(&self, stop: &dyn Fn() -> bool) -> Option<Vec<String>> {
		self.file().check(stop)
	}

	/// Reads the whole state file and tells what SQLite's own check finds wrong, through the
	/// VFS, which authenticates every page: nothing if it is sound. A damaged state file is
	/// made anew, alone: at once if this program has the space alone, or else as the first
	/// that has it alone opens it, which the space's mark tells the holder of the sync role
	/// ([`crate::found_damaged`]).
	///
	/// # Errors
	///
	/// Returns an error if the file cannot be read at all, as when it is damaged.
	pub fn check_state_file(&self) -> Result<Vec<String>, StoreError> {
		let checked = self.postings().integrity_problems();
		if self.postings().is_damaged() {
			damage::note(self.file().path(), Damage::State);
		}
		checked
	}

	/// Repairs the log file of a space, at `path`, alone: takes in again, into a new file,
	/// every change that still reads, with its sealed payload and wrapped keys as far as they
	/// read, as a sync takes in changes from another replica, checking all of each, parents
	/// first, and the wrapped keys of statements and blobs that read, and takes over the
	/// rows of what this device alone knows that read; then puts the new file, and the state
	/// file built with it, in place of the old ones. What did not read, and what builds on it,
	/// the replica gets again from its other replicas when it syncs: the changes that build
	/// on what was lost wait for it meanwhile. The log decides again what it decided as it
	/// took each change in, so damage to what the file derives from the changes heals too.
	/// `keys`, `storage`, `max_drift_millis` and `secret_fields` are those that open the
	/// space; `governed` has the new log expect the space's first change to govern it, as
	/// [`StoredLog::expect_governed`] says. A crash on the way leaves the old file in place,
	/// or the new one, never neither ([technical design: checking and repair]).
	///
	/// [technical design: checking and repair]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#97-checking-and-repair
	///
	/// # Errors
	///
	/// Returns [`StoreError::InUse`] if another program, or another stored log here, has the
	/// space open, and an error if the new file cannot be made, or put in place, which then
	/// leaves the old one.
	pub fn repair(
		path: &Path,
		space: SpaceId,
		keys: &SpaceKeys,
		storage: &Key,
		max_drift_millis: u64,
		secret_fields: impl IntoIterator<Item = FieldName>,
		governed: bool,
	) -> Result<Repaired, StoreError> {
		let lock = SpaceLock::shared(&path.with_file_name("lock"))?;
		if !lock.alone() {
			return Err(StoreError::InUse);
		}
		let scratch = repair_folder(path);
		match fs::remove_dir_all(&scratch) {
			Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
			_ => {}
		}
		let new_log = log_path(&scratch, space);
		let repaired = (|| {
			let salvage = Salvage::open(path, space)?;
			let repaired = Self::take_in_again(
				&salvage,
				&new_log,
				(space, keys, storage),
				(max_drift_millis, secret_fields, governed),
			)?;
			replace(salvage, &new_log, path)?;
			Ok(repaired)
		})();
		let _ = fs::remove_dir_all(&scratch);
		if repaired.is_ok() {
			damage::forget(path, Damage::Log);
		}
		drop(lock);
		repaired
	}

	/// Deletes the state file of the space whose log file is at `path`, which was found
	/// damaged, alone, so that it is made anew from the log file as the space opens next.
	///
	/// # Errors
	///
	/// Returns [`StoreError::InUse`] if another program, or another stored log here, has the
	/// space open, and an error if the file cannot be deleted.
	pub fn remove_damaged_state(path: &Path) -> Result<(), StoreError> {
		let lock = SpaceLock::shared(&path.with_file_name("lock"))?;
		if !lock.alone() {
			return Err(StoreError::InUse);
		}
		crate::state_file::remove_files(&path.with_file_name("state.sqlite"))?;
		damage::forget(path, Damage::State);
		drop(lock);
		Ok(())
	}

	/// Takes in again what still reads of a damaged log file, as [`StoredLog::repair`] says,
	/// into a new log file at `new_log`, with the state file beside it.
	fn take_in_again(
		salvage: &Salvage,
		new_log: &Path,
		(space, keys, storage): (SpaceId, &SpaceKeys, &Key),
		(max_drift_millis, secret_fields, governed): (
			u64,
			impl IntoIterator<Item = FieldName>,
			bool,
		),
	) -> Result<Repaired, StoreError> {
		let mut repaired = Repaired::default();
		let mut new = Self::open(
			new_log,
			space,
			keys,
			storage,
			max_drift_millis,
			secret_fields,
		)?;
		if governed {
			new.expect_governed();
		}
		let wall = wall_now();
		new.begin_batch(keys)?;
		let mut in_batch = 0;
		for place in salvage.places() {
			let Some(parcel) = salvage.change(&place) else {
				repaired.lost += 1;
				continue;
			};
			// The log took it in once: one made while the clock was ahead is not refused now
			// as too far ahead, which would lose it if this replica alone holds it.
			let now = wall.max(parcel.change.timestamp().millis());
			let mut received = new.receive(&parcel, keys, now);
			if matches!(received, Err(StoreError::InBatch)) {
				// A change that governs, or that waiting changes wait for, comes alone.
				new.end_batch()?;
				received = new.receive(&parcel, keys, now);
				new.begin_batch(keys)?;
				in_batch = 0;
			}
			match received {
				Ok(_) => repaired.kept += 1,
				Err(StoreError::Log(_)) => repaired.lost += 1,
				Err(error) => {
					new.abandon_batch();
					return Err(error);
				}
			}
			in_batch += 1;
			if in_batch == REPAIR_BATCH {
				new.end_batch()?;
				new.begin_batch(keys)?;
				in_batch = 0;
			}
		}
		new.end_batch()?;
		for (statement, wrapped) in salvage.wrapped_keys() {
			match new.receive_wrapped_key(statement, wrapped, keys) {
				Ok(()) | Err(StoreError::Log(_)) => {}
				Err(error) => return Err(error),
			}
		}
		for (sealed, wrapped) in salvage.blob_keys() {
			match new.receive_blob_key(sealed, wrapped, keys) {
				Ok(()) | Err(StoreError::Log(_)) => {}
				Err(error) => return Err(error),
			}
		}
		new.commit_pending();
		new.file_mut().take_device_rows(&salvage.device_rows())?;
		Ok(repaired)
	}

	/// Opens every wrapped key of the space's sealed blobs with `keys`, as a check, and has the
	/// log file find each by what it says, as [`Log::check_blob_keys`] and
	/// [`Log::mend_blob_keys`] do: a key that does not open with the keys it names leaves the
	/// disk, and another replica may still hold a good one. Returns the sealed blobs whose keys
	/// were not so. Other programs are held up only where there are any.
	///
	/// # Errors
	///
	/// Returns an error if a batch is open, or the log file cannot be read or written.
	pub fn check_blob_keys(&mut self, keys: &SpaceKeys) -> Result<Vec<Hash>, StoreError> {
		let found = self.log.check_blob_keys(keys)?;
		if !found.is_empty() {
			self.apart(keys, |stored| {
				let mended = stored.log.mend_blob_keys(&found, keys);
				logged(&mut stored.log, mended)?;
				stored.save(&Writes::default(), false, keys)
			})?;
		}
		Ok(found)
	}

	/// The files in the replica's blob directory, by what the space's log knows of them, and
	/// `elsewhere`, the sealed hashes that the replica's other spaces keep keys for or
	/// purged, as [`StoredLog::known_blobs`] gives them: a file that neither explains is
	/// keyless.
	///
	/// # Errors
	///
	/// Returns an error if the directory cannot be read.
	pub fn blob_inventory(&self, elsewhere: &BTreeSet<Hash>) -> Result<BlobInventory, StoreError> {
		let mut readable: BTreeMap<Hash, Vec<Hash>> = BTreeMap::new();
		for (sealed, key) in self.opened_blob_keys()? {
			readable.entry(sealed).or_default().push(key.content);
		}
		let wrapped: BTreeSet<Hash> = self.log.keyed_blobs()?.into_iter().collect();
		let purged: BTreeSet<Hash> = self.log.purged_blobs()?.into_iter().collect();
		let mut inventory = BlobInventory::default();
		let mut held = BTreeSet::new();
		let all = self.blobs.all()?;
		// Read after the blobs, as a program that writes one notes it first.
		let unnamed = self.blobs.unnamed()?;
		for file in all {
			match file {
				Ok(sealed) => match readable.get(&sealed) {
					Some(contents) => held.extend(contents),
					None if wrapped.contains(&sealed) => inventory.waiting += 1,
					None if purged.contains(&sealed)
						|| elsewhere.contains(&sealed)
						|| unnamed.contains(&sealed) => {}
					None => inventory.keyless.push(sealed),
				},
				Err(path) => inventory.unknown.push(path),
			}
		}
		inventory.held = held.into_iter().collect();
		Ok(inventory)
	}

	/// The sealed hashes that the space keeps wrapped keys for, or purged: those of the files
	/// in the replica's blob directory that the space explains.
	///
	/// # Errors
	///
	/// Returns an error if the log file cannot be read.
	pub fn known_blobs(&self) -> Result<BTreeSet<Hash>, StoreError> {
		let mut known: BTreeSet<Hash> = self.log.keyed_blobs()?.into_iter().collect();
		known.extend(self.log.purged_blobs()?);
		Ok(known)
	}

	/// Finds the entities whose current values hold every word of `query`, compared without
	/// regard to case or accents. The last word also matches the start of a longer word, so
	/// that results appear while typing. Entities with more matching values come first.
	/// Secret fields are never searched.
	///
	/// # Errors
	///
	/// Returns an error if the state file cannot be read.
	pub fn search(&self, query: &str) -> Result<Vec<Found>, StoreError> {
		if self.standing == Standing::Broken {
			return Ok(Vec::new());
		}
		self.check_index()?;
		index::search(self.postings(), query)
	}

	/// The entities, deleted ones included, that a current statement of a field that can
	/// name them names `name`, compared lowercased; of entities merged together, the one
	/// they were merged into. Which of its names an entity shows is for the caller to check.
	/// `None` if the indexes cannot tell: if a field that can name entities is secret on
	/// this replica, or the state file or its indexes cannot be used.
	///
	/// # Errors
	///
	/// Returns an error if the state file or the log file cannot be read.
	pub fn named(&self, name: &str) -> Result<Option<Vec<EntityId>>, StoreError> {
		if self.standing == Standing::Broken
			|| self.special.secret.iter().any(fields::can_name)
			|| self.check_index().is_err()
		{
			return Ok(None);
		}
		let lowered = name.to_lowercase();
		let mut named: BTreeSet<EntityId> =
			self.postings().with_name(&lowered)?.into_iter().collect();
		// Sealed statements are not indexed: of them, those that this replica opened, kept in
		// memory, can name an entity.
		let state = self.log.state();
		for statement in state.storage().opened() {
			if fields::name_key(&statement.field, &statement.value).as_deref() == Some(&lowered)
				&& state.is_current(statement.id)?
			{
				named.insert(state.canonical(statement.entity)?);
			}
		}
		Ok(Some(named.into_iter().collect()))
	}

	/// Runs `read`, which reads the space, with each of its files read in one transaction:
	/// many small reads, such as those of listing entities or finding contents, then cost
	/// less, and all see the space as it was when the first began.
	///
	/// # Errors
	///
	/// Returns the error of `read`, or an error if a file fails.
	pub fn reading<T, E: From<StoreError>>(
		&self,
		read: impl FnOnce(&Self) -> Result<T, E>,
	) -> Result<T, E> {
		if self.standing == Standing::Broken {
			return read(self);
		}
		// A burst that stopped commits before the read, not in it; one whose transaction an
		// error ended is noted as lost, so that nothing takes the read's transaction for it.
		self.settle();
		if let Some(mut pending) = self.pending.get()
			&& !self.postings().in_transaction()
		{
			pending.lost = true;
			self.pending.set(Some(pending));
		}
		// A read within a read leaves the outer one reading, as does one within a change.
		let was_reading = self.reading.replace(true);
		let begins = !self.file().in_transaction();
		let begun = if begins {
			self.file().begin_reading()
		} else {
			Ok(())
		};
		let result = match begun {
			Ok(()) => self.postings().reading(|| read(self)),
			Err(error) => Err(error.into()),
		};
		if begins {
			self.file().end_reading();
		}
		self.reading.set(was_reading);
		result
	}

	/// The entities whose field `field` has the current value `value`, a content whatever its
	/// length, ordered by ID. Secret fields are never searched.
	///
	/// # Errors
	///
	/// Returns an error if the state file cannot be read.
	pub fn find(&self, field: &FieldName, value: &Value) -> Result<Vec<EntityId>, StoreError> {
		if self.standing == Standing::Broken {
			return Ok(Vec::new());
		}
		self.check_index()?;
		index::find(self.postings(), field, value)
	}

	/// Whether an entity is gone from the space: deleted, itself or with a folder it is in,
	/// and nothing newer of it came since (`docs/spec/files.md`, section 3). Of entities merged
	/// together, whether the one they were merged into is.
	///
	/// # Errors
	///
	/// Returns an error if the state file cannot be read.
	pub fn is_gone(&self, entity: EntityId) -> Result<bool, StoreError> {
		let state = self.log.state();
		let entity = state.canonical(entity)?;
		let marked = if self.standing == Standing::Broken {
			None
		} else {
			self.check_index()?;
			self.postings().marked(entity)?
		};
		match marked {
			Some(gone) => Ok(gone),
			None => state.is_deleted(entity),
		}
	}

	/// Every entity that is gone from the space, as [`StoredLog::is_gone`] tells.
	///
	/// # Errors
	///
	/// Returns an error if the state file cannot be read.
	pub fn gone(&self) -> Result<BTreeSet<EntityId>, StoreError> {
		if self.standing == Standing::Broken {
			return Ok(BTreeSet::new());
		}
		self.check_index()?;
		let mut gone = self.postings().gone()?;
		// What the indexes hold nothing of has its own deletion alone.
		let state = self.log.state();
		for recorded in state.storage().current_in_field(&fields::DELETED)? {
			let entity = state.canonical(recorded.statement.entity)?;
			if !gone.contains(&entity) && self.is_gone(entity)? {
				gone.insert(entity);
			}
		}
		Ok(gone)
	}

	/// What the log knows of the space's changes, for the rules of `nibkeep-files`.
	#[must_use]
	pub fn changes<E: From<StoreError>>(&self) -> LogChanges<'_, E> {
		LogChanges::of(self.log())
	}

	/// The contents that this replica opened an ordinary blob key for and that an entity of a
	/// type holds, or held, in a field, deleted or not. However many versions there are, none
	/// is read, so it takes a microsecond or two for each.
	///
	/// # Errors
	///
	/// Returns an error if the state file cannot be read.
	pub fn contents_held_in(
		&self,
		of_type: &TypeName,
		field: &FieldName,
	) -> Result<BTreeSet<Hash>, StoreError> {
		let contents = (self.log.all_ordinary_blob_keys(&*self.known_keys()?)?)
			.into_values()
			.map(|key| key.content)
			.collect();
		self.postings().held_in(contents, (of_type, field))
	}

	/// Receives a wrapped record key, as [`Log::receive_wrapped_key`] does, and saves the
	/// statement's keys if they changed; in a batch, with the batch.
	///
	/// # Errors
	///
	/// Returns an error if saving fails, in which case the key is not kept.
	pub fn receive_wrapped_key(
		&mut self,
		statement: StatementId,
		wrapped: WrappedKey,
		keys: &SpaceKeys,
	) -> Result<(), StoreError> {
		let receive = |stored: &mut Self| {
			let received = stored.log.receive_wrapped_key(statement, wrapped, keys);
			if stored.batch.is_some() {
				// A failure of the storage loses the batch.
				received?;
			} else {
				logged(&mut stored.log, received)?;
			}
			stored.save(&Writes::default(), false, keys)
		};
		if self.batch.is_some() {
			return self.change_in_batch(receive);
		}
		self.apart(keys, receive)
	}

	/// Purges values, as [`Log::purge`] does: deletes from the disk the wrapped keys of the
	/// secret ones, and the sealed payloads and wrapped keys of the changes that asserted
	/// the others, and writes the state file anew under a new key, without what was purged.
	/// [`StoredLog::is_shredded`] tells whether no copy of the keys and payloads is left in
	/// the log file.
	///
	/// # Errors
	///
	/// Returns the errors of [`Log::purge`], or an error if saving fails, in which case
	/// nothing is purged.
	pub fn purge(
		&mut self,
		author: &SigningKey,
		keys: &SpaceKeys,
		statements: &[StatementId],
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<Vec<Parcel>, StoreError> {
		self.purge_with_blobs(author, keys, statements, (&[], false), wall_millis, rng)
	}

	/// Purges values as [`StoredLog::purge`] does, and with them the blobs with
	/// the content hashes `contents`, as [`Log::purge_with_blobs`] does: deletes their
	/// wrapped keys from the disk, then the files of their sealed copies, which the caller
	/// opened first ([`StoredLog::check_opened_blob`]).
	///
	/// # Errors
	///
	/// As [`StoredLog::purge`].
	pub fn purge_with_blobs(
		&mut self,
		author: &SigningKey,
		keys: &SpaceKeys,
		statements: &[StatementId],
		contents: (&[Hash], bool),
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<Vec<Parcel>, StoreError> {
		self.check_not_in_batch()?;
		self.changing(keys, |stored| {
			stored.waiting.last_wall = Some(wall_millis);
			let (named, of_secrets) = contents;
			let ordinary = named.iter().copied().filter(|_| !of_secrets).collect();
			let going = stored.going(statements, &ordinary, keys)?;
			let naming = stored.recipes_naming(&going, keys)?;
			let parcels = stored.log.purge_with_blobs(
				author,
				keys,
				statements.iter().copied(),
				contents,
				wall_millis,
				rng,
			)?;
			let applied = stored.log.take_applied();
			let mut writes = Writes {
				changes: parcels.clone(),
				purged_recipes: stored.naming_gone(naming)?,
				..Writes::default()
			};
			let purged_blobs = stored.save_destroyed(&mut writes, &applied, keys)?;
			stored.remove_blob_files(&purged_blobs);
			Ok(parcels)
		})
	}

	/// Whether every purged key is gone from the database files. If another program held
	/// the database while purging, copies may remain until the next save or
	/// [`StoredLog::finish_shredding`].
	#[must_use]
	pub const fn is_shredded(&self) -> bool {
		!self.unshredded
	}

	/// Tries again to remove the copies of purged keys from the database files. Returns
	/// whether none is left.
	///
	/// # Errors
	///
	/// Returns an error if the database fails.
	pub fn finish_shredding(&mut self) -> Result<bool, StoreError> {
		self.check_not_in_batch()?;
		if self.unshredded {
			self.unshredded = !self.file().truncate_wal()?;
		}
		Ok(!self.unshredded)
	}

	/// Keeps apart what purges destroy, as a replica that waits before purging does, or no
	/// longer: the sealed payloads and wrapped keys of the changes they purge, the wrapped
	/// keys of their statements and blobs, in the log file, with when the purge was taken in,
	/// and the files of sealed blobs that no other space keeps a key for, in `kept/` in the
	/// replica's folder ([technical design: copies that wait]). What is kept apart is purged
	/// as far as everything else goes: never sent, proved, nor counted as a copy.
	///
	/// [technical design: copies that wait]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#911-copies-that-wait
	pub fn keep_destroyed(&mut self, keeping: bool) {
		self.waiting.keeping = keeping;
		self.log.keep_destroyed(keeping);
	}

	/// Whether this stored log keeps apart what purges destroy, as
	/// [`StoredLog::keep_destroyed`] set it.
	#[must_use]
	pub const fn keeps_destroyed(&self) -> bool {
		self.waiting.keeping
	}

	/// What this replica keeps apart of what purges destroyed, by the purge that destroyed
	/// each part, with when it took the purge in.
	///
	/// # Errors
	///
	/// Returns an error if the log file cannot be read.
	pub fn kept(&self) -> Result<Vec<KeptRow>, StoreError> {
		self.file().kept()
	}

	/// Whether this replica keeps anything apart of what purges destroyed.
	///
	/// # Errors
	///
	/// Returns an error if the log file cannot be read.
	pub fn keeps_any(&self) -> Result<bool, StoreError> {
		self.file().keeps_any()
	}

	/// The size of the file of a sealed blob kept apart, if it is.
	#[must_use]
	pub fn kept_blob_size(&self, sealed: &Hash) -> Option<u64> {
		self.blobs.kept_size(sealed)
	}

	/// Stops a purge whose destruction this replica keeps apart, or another copy that waits,
	/// such as a backup, holds: makes a change, signed by `author`, that restores what it
	/// keeps of what the purge destroyed, and `also`, as [`Log::restore_purged`] does, and
	/// gives back what it kept, as [`StoredLog::take_back_kept`] does; what `also` names comes
	/// from that copy. Returns the change, or `None` if nothing of the purge is kept.
	///
	/// # Errors
	///
	/// Returns the errors of [`Log::restore_purged`], or an error if saving fails.
	pub fn restore_kept(
		&mut self,
		author: &SigningKey,
		keys: &SpaceKeys,
		(purge, also): (ChangeId, &nibkeep_log::Restores),
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<Option<Parcel>, StoreError> {
		self.check_not_in_batch()?;
		let mut restores = also.clone();
		for row in self.kept()? {
			if row.purge != purge {
				continue;
			}
			match row.part {
				Kept::Change(parcel) => {
					restores.changes.insert(parcel.id());
				}
				Kept::RecordKeys(statement, _) => {
					restores.statements.insert(statement);
				}
				Kept::BlobKeys(sealed, _) => {
					restores.blobs.insert(sealed);
				}
			}
		}
		if restores.is_empty() {
			return Ok(None);
		}
		let parcel = self.changing(keys, |stored| {
			stored.waiting.last_wall = Some(wall_millis);
			let parcel =
				stored
					.log
					.restore_purged(author, keys, restores.clone(), wall_millis, rng)?;
			let applied = stored.log.take_applied();
			let mut writes = Writes {
				changes: vec![parcel.clone()],
				..Writes::default()
			};
			let purged = stored.save_destroyed(&mut writes, &applied, keys)?;
			stored.remove_blob_files(&purged);
			Ok(parcel)
		})?;
		self.take_back_kept(keys, wall_millis)?;
		Ok(Some(parcel))
	}

	/// Gives back what this replica keeps apart of what purges destroyed, where a change that
	/// restores it came to count, so that it is no longer purged: a change's sealed payload
	/// and wrapped keys, which apply its operations again, a statement's or a blob's wrapped
	/// keys, and a sealed blob's file, back in place. What is given back is no longer kept
	/// apart. Returns how many parts were given back.
	///
	/// # Errors
	///
	/// Returns an error if the files cannot be read or written.
	pub fn take_back_kept(
		&mut self,
		keys: &SpaceKeys,
		wall_millis: u64,
	) -> Result<usize, StoreError> {
		if !self.keeps_any()? {
			self.waiting.restored = false;
			return Ok(0);
		}
		let mut given = Vec::new();
		for row in self.kept()? {
			let log = &self.log;
			let purged = match &row.part {
				Kept::Change(parcel) => log.is_change_purged(parcel.id())?,
				Kept::RecordKeys(statement, _) => log.history().is_statement_purged(*statement)?,
				Kept::BlobKeys(sealed, _) => log.is_blob_purged(sealed)?,
			};
			if purged {
				continue;
			}
			match &row.part {
				Kept::Change(parcel) => {
					match self.receive(parcel, keys, wall_millis) {
						Ok(_) | Err(StoreError::Log(_)) => {}
						Err(error) => return Err(error),
					}
					// Kept still, unless the log holds its payload again.
					if self.log.sealed_payload(parcel.id())?.is_none() {
						continue;
					}
				}
				Kept::RecordKeys(statement, wrapped) => {
					for wrapped in wrapped {
						self.receive_wrapped_key(*statement, wrapped.clone(), keys)?;
					}
				}
				Kept::BlobKeys(sealed, wrapped) => {
					for wrapped in wrapped {
						self.receive_blob_key(*sealed, wrapped.clone(), keys)?;
					}
					self.blobs.take_back(sealed)?;
				}
			}
			given.push(row.part);
		}
		let count = given.len();
		if count > 0 {
			self.apart(keys, |stored| {
				let writes = Writes {
					unkept: given,
					..Writes::default()
				};
				stored.save(&writes, false, keys)
			})?;
		}
		// Only once all went well: else the next sync tries again.
		self.waiting.restored = false;
		Ok(count)
	}

	/// How long this device waits before purging, from each time on, in milliseconds, in the
	/// order of those times, as the personal space's log file keeps it: the device's own, which
	/// never syncs.
	///
	/// # Errors
	///
	/// Returns an error if the log file cannot be read.
	pub fn waits(&self) -> Result<Vec<(u64, u64)>, StoreError> {
		self.file().waits()
	}

	/// Replaces how long this device waits before purging, from each time on.
	///
	/// # Errors
	///
	/// Returns an error if the log file cannot be written.
	pub fn save_waits(
		&mut self,
		waits: Vec<(u64, u64)>,
		keys: &SpaceKeys,
	) -> Result<(), StoreError> {
		self.apart(keys, |stored| {
			let writes = Writes {
				waits: Some(waits),
				..Writes::default()
			};
			stored.save(&writes, false, keys)
		})
	}

	/// Whether a change that restores came to count since what this replica keeps apart was
	/// last given back.
	#[must_use]
	pub const fn restored_since(&self) -> bool {
		self.waiting.restored
	}

	/// Destroys what this replica keeps apart of what these purges destroyed, as their wait
	/// ended or its owner ended it: deletes it from the log file, which then holds no copy
	/// of it, and the files of their sealed blobs kept apart, but those that another space
	/// keeps apart too; and the files kept apart that no purge of this space or another
	/// keeps. Returns how many parts went.
	///
	/// # Errors
	///
	/// Returns an error if the files cannot be read or written.
	pub fn destroy_kept(
		&mut self,
		purges: &BTreeSet<ChangeId>,
		keys: &SpaceKeys,
	) -> Result<usize, StoreError> {
		self.check_not_in_batch()?;
		let rows = self.kept()?;
		let mut ending = Vec::new();
		let mut staying = BTreeSet::new();
		for row in rows {
			let blob = match &row.part {
				Kept::BlobKeys(sealed, _) => Some(*sealed),
				_ => None,
			};
			if purges.contains(&row.purge) {
				ending.push(row.part);
			} else if let Some(sealed) = blob {
				staying.insert(sealed);
			}
		}
		let count = ending.len();
		if !ending.is_empty() {
			self.apart(keys, |stored| {
				let writes = Writes {
					unkept: ending,
					..Writes::default()
				};
				stored.save(&writes, true, keys)
			})?;
		}
		let gone: Vec<Hash> = self
			.blobs
			.kept_files()
			.into_iter()
			.filter(|sealed| !staying.contains(sealed))
			.collect();
		self.blobs.destroy_kept(&gone)?;
		Ok(count)
	}

	/// Opens the secret values that `keys` allow, as [`Log::unlock_secrets`] does, and
	/// removes from the disk the wrapped keys that turned out to be bad.
	///
	/// # Errors
	///
	/// Returns an error if saving fails.
	pub fn unlock_secrets(&mut self, keys: &SpaceKeys) -> Result<(), StoreError> {
		self.apart(keys, |stored| {
			let unlocked = stored.log.unlock_secrets(keys);
			logged(&mut stored.log, unlocked)?;
			stored.locked = false;
			stored.save(&Writes::default(), false, keys)
		})
	}

	/// The fields whose values are secret.
	#[must_use]
	pub const fn secret_fields(&self) -> &BTreeSet<FieldName> {
		&self.special.secret
	}

	/// Changes which fields are secret, for example after a type of the space marked
	/// another field secret: values of them committed from now on are sealed, and search
	/// leaves them out.
	///
	/// # Errors
	///
	/// Returns an error if the state file cannot be read to build the indexes again.
	pub fn set_secret_fields(
		&mut self,
		secret_fields: impl IntoIterator<Item = FieldName>,
	) -> Result<(), StoreError> {
		self.special.secret = secret_fields.into_iter().collect();
		self.log
			.set_secret_fields(self.special.secret.iter().cloned());
		self.build_index()
	}

	/// The fields the space treats specially, as last set.
	#[must_use]
	pub const fn special_fields(&self) -> &SpecialFields {
		&self.special
	}

	/// The fields whose last writer wins, of which search finds only the value written last.
	#[must_use]
	pub const fn last_writer_wins_fields(&self) -> &BTreeSet<FieldName> {
		&self.special.last_writer_wins
	}

	/// Changes which fields the space treats specially, as [`StoredLog::set_secret_fields`]
	/// does for secret ones: those that show only the value written last, of which search
	/// finds only that value, those that hold codes, whose edits made apart merge whole, and
	/// those that take one value, whose values made apart compete; for example after a type
	/// of the space defined such fields. Builds the indexes again once.
	///
	/// # Errors
	///
	/// Returns an error if the state file cannot be read to build the indexes again.
	pub fn set_fields(&mut self, special: SpecialFields) -> Result<(), StoreError> {
		self.special = special;
		self.log
			.set_secret_fields(self.special.secret.iter().cloned());
		self.build_index()
	}

	/// The fields of entities, by the entities their statements show under, whose values
	/// may be in conflict, as noted when changes were taken in: edits that clash, an edit
	/// made apart from a removal, or values of a field with one value that may compete.
	/// Secret fields are not among them.
	///
	/// # Errors
	///
	/// Returns an error if the state file cannot be read, or its indexes cannot be used.
	pub fn noted_conflicts(&self) -> Result<Vec<(EntityId, FieldName)>, StoreError> {
		self.check_index()?;
		self.postings().noted_conflicts()
	}

	/// Takes commits off the list of those not known to be whole yet, once all their parts are
	/// here, which never changes again: what [`StateFile::unsettled`] lists.
	///
	/// # Errors
	///
	/// Returns an error if the state file cannot be written.
	pub fn settle_commits(&mut self, commits: &[EntityId]) -> Result<(), StoreError> {
		if commits.is_empty() {
			return Ok(());
		}
		// A burst's transaction, or a batch's, takes it along.
		if self.postings().in_transaction() {
			return self.postings().settle(commits);
		}
		self.log.storage_mut().begin_derived()?;
		let settled = self.postings().settle(commits);
		if settled.is_ok() {
			return self.log.storage_mut().commit();
		}
		if self.postings().in_transaction() {
			let _ = self.log.storage_mut().rollback();
		}
		settled
	}

	/// Brings the indexes up to date, if the fields that are secret or show the value written
	/// last are not those they were built with: the fields that changed are indexed again,
	/// or everything, if the indexes were never built. If that fails, they are not searched
	/// until they are brought up to date, before the next change, as they may hold values of
	/// fields that became secret.
	fn build_index(&mut self) -> Result<(), StoreError> {
		if self.index_matches() {
			return Ok(());
		}
		let special = self.special.clone();
		let in_transaction = self.postings().in_transaction();
		let was = self.index_built_with.clone();
		let built = ensure_index(&mut self.log, was.as_ref(), &special, in_transaction);
		self.note_index();
		built
	}

	/// Notes the fields the indexes in the state file were built with.
	fn note_index(&mut self) {
		self.index_built_with = self.postings().indexed_fields().ok().flatten();
	}

	/// Whether the indexes were built with the fields that are special now.
	fn index_matches(&self) -> bool {
		matches!(
			&self.index_built_with,
			Some(built) if *built == self.special
		)
	}

	/// Returns an error if the indexes must not be searched, as they were built with other
	/// fields than those that are special now.
	fn check_index(&self) -> Result<(), StoreError> {
		if self.index_matches() {
			Ok(())
		} else {
			Err(StoreError::State(
				"the search index could not be built again".to_owned(),
			))
		}
	}

	/// The postings of the indexes, in the state file.
	fn postings(&self) -> &StateFile {
		self.log.state().storage().ordinary()
	}

	/// Which fields the space treats specially.
	fn fields(&self) -> Fields<'_> {
		self.special.fields()
	}

	/// Forgets the opened secret values, as [`Log::lock_secrets`] does.
	pub fn lock_secrets(&mut self) {
		self.log.lock_secrets();
		self.locked = true;
	}

	/// Seals content as a blob of the space, unless the replica holds it already with an
	/// ordinary key, as reading the copy it holds shows, and returns its content hash. Reads
	/// `content` to its end and seals it with a new blob key into a new file. Saves the key,
	/// wrapped with the newest space key, before the file takes its place, so that every blob
	/// in place has its key. Records `wall_millis` as the time the blob was last checked.
	///
	/// # Errors
	///
	/// Returns an error if reading the content or writing fails, in which case no blob is
	/// added.
	pub fn import_blob(
		&mut self,
		keys: &SpaceKeys,
		content: impl Read,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<Hash, StoreError> {
		self.import(keys, (content, false), &|_| Vec::new(), wall_millis, rng)
	}

	/// Seals content as a blob of the space, as [`StoredLog::import_blob`] does, with a
	/// secret key if `secret` says so, as [`StoredLog::import_secret_blob`] does, unless the
	/// replica holds it already for another of its spaces: `elsewhere` gives the sealed
	/// copies of a content that the replica's other spaces hold, with their keys, smallest
	/// sealed hash first, as [`StoredLog::held_copies`] gives them. The first that
	/// [`StoredLog::share_blob`] takes up is the space's copy too, and the content is not
	/// sealed anew ([technical design: blobs]).
	///
	/// [technical design: blobs]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#79-blobs
	///
	/// # Errors
	///
	/// As [`StoredLog::import_blob`] and [`StoredLog::import_secret_blob`].
	pub fn import_blob_sharing(
		&mut self,
		keys: &SpaceKeys,
		(content, secret): (impl Read, bool),
		elsewhere: &dyn Fn(&Hash) -> Vec<(Hash, Key)>,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<Hash, StoreError> {
		if secret && keys.newest_secrets().is_none() {
			return Err(StoreError::Log(LogError::SecretsLocked));
		}
		self.import(keys, (content, secret), elsewhere, wall_millis, rng)
	}

	/// The sealed copies of a content that the replica holds and can read in the space,
	/// with keys of the kind given, secret or ordinary, smallest sealed hash first, for its
	/// other spaces to take up.
	///
	/// # Errors
	///
	/// Returns an error if the log file cannot be read.
	pub fn held_copies(
		&self,
		content: &Hash,
		secret: bool,
	) -> Result<Vec<(Hash, Key)>, StoreError> {
		Ok((self.held_as(content, secret)?.into_iter())
			.map(|(sealed, key)| (sealed, key.key))
			.collect())
	}

	/// Takes up, for the space, a sealed copy of `content` that the replica holds for
	/// another of its spaces, `copy`, with its key: reads it whole first, as the content
	/// hash a key claims is only a claim, then wraps its key for the space, secret if
	/// `secret` says so, and records `wall_millis` as the time the copy was last checked.
	/// Returns whether the space holds the content now with a key of that kind, which it
	/// may have already. A copy whose sealed hash the space purged is never taken up, nor
	/// one that does not hold the content: the content is then to be sealed anew
	/// ([technical design: blobs]).
	///
	/// [technical design: blobs]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#79-blobs
	///
	/// # Errors
	///
	/// Returns [`StoreError::Log`] with [`LogError::SecretsLocked`] if `secret` and `keys`
	/// hold no secrets key, and another error if the blob lock cannot be taken, or saving
	/// fails.
	pub fn share_blob(
		&mut self,
		keys: &SpaceKeys,
		content: &Hash,
		(sealed, key): (Hash, &Key),
		secret: bool,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<bool, StoreError> {
		self.check_usable()?;
		self.check_not_in_batch()?;
		if secret && keys.newest_secrets().is_none() {
			return Err(StoreError::Log(LogError::SecretsLocked));
		}
		if self.holds_opened(keys, content, secret)? {
			return Ok(true);
		}
		self.take_up(keys, content, (sealed, key), secret, wall_millis, rng)
	}

	/// Takes up a sealed copy that the replica holds for another of its spaces, as
	/// [`StoredLog::share_blob`] does, once the space was found to hold none of its own.
	fn take_up(
		&mut self,
		keys: &SpaceKeys,
		content: &Hash,
		(sealed, key): (Hash, &Key),
		secret: bool,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<bool, StoreError> {
		if self.log.is_blob_purged(&sealed)? {
			return Ok(false);
		}
		// Which takes the blob lock too.
		self.save_gathered(keys)?;
		// A copy that cannot be read whole, or does not hold the content, is not taken up.
		let checked = self.blobs.open(&sealed).and_then(|file| {
			BlobReader::new(key, *content, file)
				.and_then(|mut reader| io::copy(&mut reader, &mut io::sink()))
		});
		if checked.is_err() {
			return Ok(false);
		}
		// Under the blob lock, so that no other space deletes the file in between, as it
		// would if it saw no key of this space for it; and once the log has caught up, so
		// that the keys saved replace none that another program saved meanwhile.
		let _lock = self.blobs.lock()?;
		if !self.blobs.holds(&sealed) {
			return Ok(false);
		}
		self.apart(keys, |stored| {
			let added = if secret {
				stored
					.log
					.add_secret_blob_key(*content, sealed, key.clone(), keys, rng)
			} else {
				stored
					.log
					.add_blob_key(*content, sealed, key.clone(), keys, rng)
			};
			logged(&mut stored.log, added)?;
			// Not if another key was opened for the blob before, which claims something else.
			let taken = stored
				.log
				.blob_key_as(&sealed, secret, keys)?
				.is_some_and(|opened| opened.is(content, key));
			if !taken {
				return Ok(false);
			}
			let writes = Writes {
				verified: vec![(sealed, wall_millis)],
				..Writes::default()
			};
			stored.save(&writes, false, keys)?;
			Ok(true)
		})
	}

	/// Seals the content of a secret field as a blob of the space, as
	/// [`StoredLog::import_blob`] seals other content, unless the replica holds it already
	/// with a secret key: its key is wrapped with the newest secrets key inside the newest
	/// space key, so that only a replica that holds the secrets reads it. Content that the
	/// replica holds with an ordinary key only is sealed anew.
	///
	/// # Errors
	///
	/// Returns [`StoreError::Log`] with [`LogError::SecretsLocked`] if `keys` hold no
	/// secrets key, and another error if reading the content or writing fails, in which case
	/// no blob is added.
	pub fn import_secret_blob(
		&mut self,
		keys: &SpaceKeys,
		content: impl Read,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<Hash, StoreError> {
		if keys.newest_secrets().is_none() {
			return Err(StoreError::Log(LogError::SecretsLocked));
		}
		self.import(keys, (content, true), &|_| Vec::new(), wall_millis, rng)
	}

	/// Seals content as a blob of the space, with a secret key or an ordinary one, unless it
	/// takes up a copy that `elsewhere` gives.
	fn import(
		&mut self,
		keys: &SpaceKeys,
		content: (impl Read, bool),
		elsewhere: &dyn Fn(&Hash) -> Vec<(Hash, Key)>,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<Hash, StoreError> {
		self.check_usable()?;
		self.check_not_in_batch()?;
		self.check_writing_key(keys)?;
		self.import_from(keys, content, elsewhere, (wall_millis, rng))
	}

	/// Refuses to seal with a space key that was chosen before the log learned of an end
	/// ([`Log::check_writing_key`]). A content is asked about before it is sealed, which may
	/// take long, and not again after it; the change that states it is, as every change is.
	pub(crate) fn check_writing_key(&mut self, keys: &SpaceKeys) -> Result<(), StoreError> {
		let checked = self.log.check_writing_key(keys);
		logged(&mut self.log, checked)
	}

	/// Whether the replica holds a sealed copy of the content with the hash `content` that it
	/// can read now: with an ordinary key, or with a secret one while the secrets are
	/// unlocked. Whether the content is stored for every replica,
	/// [`StoredLog::holds_ordinary_blob`] tells.
	///
	/// # Errors
	///
	/// Returns an error if the log file cannot be read.
	pub fn holds_blob(&self, content: &Hash) -> Result<bool, StoreError> {
		Ok(self.holds_secret_copy(content) || self.holds_ordinary_blob(content)?)
	}

	/// Whether the replica holds a sealed copy of the content with the hash `content` with
	/// an ordinary key, which every replica of the space can read.
	///
	/// # Errors
	///
	/// Returns an error if the log file cannot be read.
	pub fn holds_ordinary_blob(&self, content: &Hash) -> Result<bool, StoreError> {
		Ok(!self.held_as(content, false)?.is_empty())
	}

	/// Whether the replica holds a sealed copy of a content with a secret key that it opened.
	fn holds_secret_copy(&self, content: &Hash) -> bool {
		(self.log.secret_blob_keys(content)).any(|(sealed, _)| self.blobs.has(sealed))
	}

	/// Whether the replica has opened a secret blob key for the content with the hash
	/// `content`, whether or not it holds the sealed copy yet: whether the content is sealed
	/// for the secrets, as far as this replica knows while its secrets are unlocked.
	#[must_use]
	pub fn has_secret_blob_key(&self, content: &Hash) -> bool {
		self.log.secret_blob_keys(content).next().is_some()
	}

	/// The space keys that open the ordinary keys of blobs: those that the log was given last.
	/// The secret ones that it opened are in its memory.
	fn known_keys(&self) -> Result<Arc<SpaceKeys>, StoreError> {
		self.file().known_keys().ok_or(StoreError::Broken)
	}

	/// The keys of every sealed blob of the space that the replica can read now, each with the
	/// sealed hash: for what looks at all of them, as it reads them in one go, some microseconds
	/// for each. A blob may have an ordinary one and a secret one, until one of them is proven
	/// ([`StoredLog::check_opened_blob`]). What a key says to hold is only a claim
	/// ([`Log::blob_key_as`]).
	///
	/// # Errors
	///
	/// Returns an error if the log file cannot be read.
	pub fn opened_blob_keys(&self) -> Result<Vec<(Hash, BlobKey)>, StoreError> {
		let ordinary = self.log.all_ordinary_blob_keys(&*self.known_keys()?)?;
		let secret =
			(self.log.all_secret_blob_keys().iter()).map(|(sealed, key)| (*sealed, key.clone()));
		Ok(ordinary.into_iter().chain(secret).collect())
	}

	/// The content that the key of a sealed blob says it seals, if the replica can read it now.
	///
	/// # Errors
	///
	/// Returns an error if the log file cannot be read.
	pub fn content_of_sealed(&self, sealed: &Hash) -> Result<Option<Hash>, StoreError> {
		self.log.content_of_sealed(sealed, &*self.known_keys()?)
	}

	/// Whether all keys of a sealed blob say that it holds this content, and none that it is a
	/// secret.
	fn is_said_to_hold(
		&self,
		sealed: &Hash,
		content: &Hash,
		keys: &SpaceKeys,
	) -> Result<bool, StoreError> {
		let said = self.log.said_of_blob(sealed, keys)?;
		Ok(matches!(said, SaidOfBlob::One(key) if !key.is_secret() && key.content == *content))
	}

	/// The ordinary keys of a content, by the sealed hash of the blob of each, held or not.
	fn ordinary_keys(&self, content: &Hash) -> Result<Vec<(Hash, BlobKey)>, StoreError> {
		self.log.ordinary_blob_keys(content, &*self.known_keys()?)
	}

	/// The keys of new text with this content that was sealed apart, by sealed hash, held or
	/// not.
	fn text_keys(&self, text: &Hash) -> Result<Vec<(Hash, BlobKey)>, StoreError> {
		self.log.text_keys(text, &*self.known_keys()?)
	}

	/// The sealed copies of some content that the replica holds with a key of the kind given,
	/// each with its key, ordered by sealed hash.
	fn held_as(&self, content: &Hash, secret: bool) -> Result<Vec<(Hash, BlobKey)>, StoreError> {
		let mut keys = if secret {
			(self.log.secret_blob_keys(content))
				.map(|(sealed, key)| (*sealed, key.clone()))
				.collect()
		} else {
			self.ordinary_keys(content)?
		};
		keys.retain(|(sealed, _)| self.blobs.has(sealed));
		Ok(keys)
	}

	/// Whether a sealed copy that the replica holds, with a key of the kind given, holds the
	/// content, as reading it whole shows: its key only claims so. A key found wrong is
	/// dropped, as [`StoredLog::check_opened_blob`] says; a copy that cannot be read whole is
	/// no copy to count on.
	fn holds_opened(
		&mut self,
		keys: &SpaceKeys,
		content: &Hash,
		secret: bool,
	) -> Result<bool, StoreError> {
		for (sealed, _) in self.held_as(content, secret)? {
			match self.check_opened_blob((&sealed, secret), keys, &|| false) {
				Ok(OpenedCheck::Holds { content: held, .. }) if held == *content => {
					return Ok(true);
				}
				Ok(_) | Err(StoreError::Io(_)) => {}
				Err(error) => return Err(error),
			}
		}
		Ok(false)
	}

	/// Opens the content with the hash `content` for reading, from a sealed copy that the
	/// replica holds: with several, or several keys that say to be of it, the first that gives
	/// it, as reading each whole shows, as far as [`StoredLog::open_content`] reads them so.
	/// The reader can start anywhere, and checks the content hash when it reads all of the
	/// content in order.
	///
	/// # Errors
	///
	/// Returns an error if the replica holds no copy, or the copy is damaged.
	pub fn open_blob(&self, content: &Hash) -> Result<BlobReader<HeldBlob>, StoreError> {
		let copies = self.checked_last(content)?;
		let copies: Vec<(Hash, &Key)> = (copies.iter())
			.map(|copy| (copy.sealed, &copy.key))
			.collect();
		let opened = self.open_first(content, &copies, (false, &mut { MOST_PROVEN }));
		let opened = opened.map(|(reader, _)| reader);
		opened.map_err(|failed| failed.map_or(StoreError::MissingBlob, blob_error))
	}

	/// Reads every sealed copy of the content that the replica holds in full, also if it is
	/// new text of a version, checking the content hash, and records `wall_millis` as the time each intact copy was last
	/// checked. A replica normally holds one copy of a content, and more only when replicas
	/// sealed it before they learned of each other's keys.
	///
	/// # Errors
	///
	/// Returns an error if the replica holds no copy, a copy is damaged, which is reported
	/// after the intact ones are recorded, or saving fails.
	pub fn verify_blob(&mut self, content: &Hash, wall_millis: u64) -> Result<(), StoreError> {
		self.check_usable()?;
		self.check_not_in_batch()?;
		let mut held = false;
		let mut damaged = false;
		let mut verified = Vec::new();
		let mut copies = self.held(content)?;
		copies.extend(self.text_keys(content)?);
		copies.retain(|(sealed, _)| self.blobs.has(sealed));
		for (sealed, key) in &copies {
			held = true;
			let checked = BlobReader::new(&key.key, *content, self.blobs.open(sealed)?)
				.and_then(|mut reader| io::copy(&mut reader, &mut io::sink()));
			match checked {
				Ok(_) => verified.push((*sealed, wall_millis)),
				Err(error) if error.kind() == io::ErrorKind::InvalidData => damaged = true,
				Err(error) => return Err(error.into()),
			}
		}
		if !held {
			return Err(StoreError::MissingBlob);
		}
		self.save_records(&Writes {
			verified,
			..Writes::default()
		})?;
		if damaged {
			return Err(StoreError::DamagedBlob);
		}
		Ok(())
	}

	/// When the replica last found a copy of the content intact, in milliseconds since 1970,
	/// or `None` if it holds no copy.
	///
	/// # Errors
	///
	/// Returns an error if the database fails.
	pub fn blob_verified(&self, content: &Hash) -> Result<Option<u64>, StoreError> {
		let copies = self.checked_last(content)?;
		Ok(copies.first().and_then(|copy| copy.verified))
	}

	/// When the replica last read each sealed blob of the space in full and found it intact,
	/// by sealed hash, in milliseconds since 1970.
	///
	/// # Errors
	///
	/// Returns an error if the database fails.
	pub fn checks(&self) -> Result<BTreeMap<Hash, u64>, StoreError> {
		self.file().checks()
	}

	/// The pages of the replicas' accounts of what they hold in the space that the log file
	/// keeps: the latest of each page of each replica ([technical design: where the copies
	/// are]).
	///
	/// [technical design: where the copies are]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#96-where-the-copies-are
	///
	/// # Errors
	///
	/// Returns an error if the database fails, or a page's row is damaged.
	pub fn account_pages(&self) -> Result<Vec<StoredPage>, StoreError> {
		self.file().account_pages()
	}

	/// The pages of the replicas' accounts that the log file keeps, as
	/// [`StoredLog::account_pages`] lists them, without their encodings.
	///
	/// # Errors
	///
	/// Returns an error if the database fails, or a page's row is damaged.
	pub fn account_page_ids(&self) -> Result<Vec<StoredPageId>, StoreError> {
		self.file().account_page_ids()
	}

	/// The pages of the accounts of backups that the log file keeps: the latest of each page
	/// of each backup that each replica issued
	/// ([technical design](https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#910-backups)).
	///
	/// # Errors
	///
	/// Returns an error if the database fails, or a page's row is damaged.
	pub fn backup_account_pages(&self) -> Result<Vec<StoredPage>, StoreError> {
		self.file().backup_account_pages()
	}

	/// The same, without their encodings.
	///
	/// # Errors
	///
	/// Returns an error if the database fails, or a page's row is damaged.
	pub fn backup_account_page_ids(&self) -> Result<Vec<StoredPageId>, StoreError> {
		self.file().backup_account_page_ids()
	}

	/// The encoding of the page of an account whose hash is `id`, if the log file keeps it.
	///
	/// # Errors
	///
	/// Returns an error if the database fails.
	pub fn account_page(&self, id: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
		self.file().account_page(id)
	}

	/// Keeps each of these pages of accounts that is later than the one of its replica and
	/// number that the log file keeps, if it keeps one: issued later, or at the same time
	/// with a larger hash. Checking the pages is the caller's. Returns how many it kept.
	///
	/// # Errors
	///
	/// Returns an error if a batch is open, or the database fails, in which case none is
	/// kept.
	pub fn save_account_pages(&mut self, pages: &[StoredPage]) -> Result<usize, StoreError> {
		self.check_usable()?;
		self.check_not_in_batch()?;
		if pages.is_empty() {
			return Ok(0);
		}
		// A burst that holds the state file's write lock commits first, so that this program
		// never holds it while it waits for the log file's, which another program may hold
		// while it waits for the state file's.
		self.commit_pending();
		self.file_mut().save_account_pages(pages)
	}

	/// Deletes the replica's ordinary sealed copies of the content, and keeps the keys: for
	/// when the replica no longer needs a copy. A secret file's copy, which no storage policy
	/// chooses for, stays, and so does a copy that another space of the replica keeps a key
	/// for.
	///
	/// # Errors
	///
	/// Returns an error if a file or the record of its checks cannot be deleted.
	pub fn remove_blob(&mut self, content: &Hash) -> Result<(), StoreError> {
		self.check_usable()?;
		self.check_not_in_batch()?;
		let held: Vec<Hash> = (self.held_as(content, false)?.into_iter())
			.map(|(sealed, _)| sealed)
			.collect();
		self.blobs.release(&held)?;
		self.save_records(&Writes {
			unheld: held,
			..Writes::default()
		})
	}

	/// The sealed hashes of the sealed blobs of the space that the replica holds, whether or
	/// not it can read them yet, for other replicas: those it keeps a wrapped key for in the
	/// space, as the replica's other spaces keep theirs in the same directory.
	///
	/// # Errors
	///
	/// Returns an error if the log file cannot be read; each file in a blob directory that
	/// cannot be listed is looked up.
	pub fn sealed_blobs(&self) -> Result<Vec<Hash>, StoreError> {
		Ok(self.blobs.held_of(&self.log.keyed_blobs()?))
	}

	/// Opens a sealed blob of the space that the replica holds as it is stored, for another
	/// replica, with its size in bytes; `None` if it holds none with that sealed hash, or
	/// keeps no key for it in the space.
	///
	/// # Errors
	///
	/// Returns an error if the file or the database of small blobs cannot be opened.
	pub fn open_sealed_blob(&self, sealed: &Hash) -> Result<Option<(u64, HeldBlob)>, StoreError> {
		if !self.log.has_blob_key(sealed)? {
			return Ok(None);
		}
		let held = match self.blobs.open_saved(sealed) {
			Ok(held) => held,
			Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
			Err(error) => return Err(error.into()),
		};
		Ok(Some((held.size()?, held)))
	}

	/// Receives a sealed blob of `size` bytes from another replica, and keeps it if its
	/// bytes have the sealed hash, and the replica neither holds it nor purged it. Its key
	/// comes on its own, before or after: the sealed hash is checked without it, and until
	/// it comes, the space does not pass the blob on. A blob kept replaces a damaged copy of
	/// it kept aside. Returns whether the blob was kept: it was read whole then, which counts
	/// as a check that the caller records ([`StoredLog::record_checks`]).
	///
	/// # Errors
	///
	/// Returns an error if reading `bytes` or writing the file fails, in which case no blob
	/// is added.
	pub fn receive_sealed_blob(
		&mut self,
		keys: &SpaceKeys,
		sealed: Hash,
		size: u64,
		bytes: impl Read,
	) -> Result<bool, StoreError> {
		self.check_usable()?;
		self.check_not_in_batch()?;
		if self.blobs.has(&sealed) || self.log.is_blob_purged(&sealed)? {
			return Ok(false);
		}
		self.receive_into(keys, &sealed, size, bytes)
	}

	/// How many bytes of a sealed blob the replica holds as a part, which a transfer through
	/// `nibkeep/blob/1` left as it stopped: 0 if it holds none.
	#[must_use]
	pub fn sealed_part_len(&self, sealed: &Hash) -> u64 {
		crate::parts::part_len(self.blobs.replica(), sealed)
	}

	/// Whether a program writes the part of a sealed blob now, as it receives the blob.
	///
	/// # Errors
	///
	/// Returns an error if the blob lock or the part cannot be opened.
	pub fn sealed_part_in_use(&self, sealed: &Hash) -> Result<bool, StoreError> {
		Ok(crate::parts::part_in_use(self.blobs.replica(), sealed)?)
	}

	/// Receives the bytes of a sealed blob of `size` bytes from byte `offset` to its end,
	/// from another replica through `nibkeep/blob/1`, and writes them after the part of it
	/// that the replica holds, as they come, or from the start if `offset` is 0
	/// ([storage: parts]). Once the blob is whole, keeps it as
	/// [`StoredLog::receive_sealed_blob`] does, if its bytes have the sealed hash, and drops
	/// the part either way. A small one that comes from its start is held in memory in place
	/// of a part, and saved with others ([`StoredLog::gather_blobs`]). Writes nothing if the
	/// replica holds or purged the blob, if another program writes its part, or if `offset` is
	/// neither 0 nor the part's length. Returns whether the blob was kept.
	///
	/// [storage: parts]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/storage.md#3-blobs
	///
	/// # Errors
	///
	/// Returns an error if reading `bytes` fails, or reading or writing the part does; the
	/// part keeps what was written.
	pub fn receive_sealed_blob_from(
		&mut self,
		keys: &SpaceKeys,
		sealed: Hash,
		(size, offset): (u64, u64),
		bytes: impl Read,
	) -> Result<bool, StoreError> {
		self.check_usable()?;
		self.check_not_in_batch()?;
		let replica = self.blobs.replica().to_owned();
		if self.blobs.has(&sealed) || self.log.is_blob_purged(&sealed)? {
			crate::parts::drop_part(&replica, &sealed)?;
			return Ok(false);
		}
		if offset == 0 && size <= crate::small::LARGEST as u64 {
			crate::parts::drop_part(&replica, &sealed)?;
			return self.receive_into(keys, &sealed, size, bytes);
		}
		let Some(part) = crate::parts::Part::open(&replica, &sealed)? else {
			return Ok(false);
		};
		match part.receive((size, offset), bytes)? {
			crate::parts::Came::Whole(part) => {
				let staged = part.stage(&self.blobs)?;
				self.blobs.place(&staged, &sealed)?;
				Ok(true)
			}
			crate::parts::Came::Short
			| crate::parts::Came::NotWritten
			| crate::parts::Came::Wrong => Ok(false),
		}
	}

	/// Reads the replica's copy of a sealed blob in full against its sealed hash, as a
	/// regular check does, without a key: again if its bytes differ, so that one bad read is
	/// not taken for damage. `stop` is asked between chunks.
	///
	/// # Errors
	///
	/// Returns an error if the file cannot be read, which is no sign of damage.
	pub fn check_sealed_blob(
		&self,
		sealed: &Hash,
		stop: &dyn Fn() -> bool,
	) -> Result<SealedCheck, StoreError> {
		for _ in 0..2 {
			match self.blobs.hash_held(sealed, stop) {
				Ok(None) => return Ok(SealedCheck::Stopped),
				Ok(Some((found, size))) if found == *sealed => {
					return Ok(SealedCheck::Intact(size));
				}
				Ok(Some(_)) => {}
				Err(error) if error.kind() == io::ErrorKind::NotFound => {
					return Ok(SealedCheck::Gone);
				}
				Err(error) => return Err(error.into()),
			}
		}
		Ok(SealedCheck::Damaged)
	}

	/// Moves a small sealed blob that is in a file of its own, as earlier versions kept each,
	/// into the database of small blobs, if it is intact.
	///
	/// # Errors
	///
	/// Returns an error if the file cannot be read, or the database cannot be written.
	pub fn move_blob_to_row(&self, sealed: &Hash) -> Result<(), StoreError> {
		Ok(self.blobs.move_to_row(sealed)?)
	}

	/// Reads the replica's copy of a sealed blob in full with the key of the kind given,
	/// secret or ordinary, that it opened for it, and tells whether it holds the content that
	/// the key claims, as nothing else shows it ([log: blob keys]). If it does, the other keys
	/// of the blob that say something else are wrong, and are dropped, so that none stays beside
	/// the one that is right. A key found wrong is dropped, and another of the blob's keys opened
	/// in its place, if one opens. Without another, the blob is none of the space's any more,
	/// but its file stays: the key may have come from an infected device, and the blob be a
	/// good one, whose own key is still to come. The blob is read again before its key is
	/// taken for wrong, and against its sealed hash in between, so that neither one bad read
	/// nor damage is. `stop` is asked between chunks.
	///
	/// [log: blob keys]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/log.md#6-blob-keys
	///
	/// # Errors
	///
	/// Returns an error if a batch is open, if the file cannot be read, which tells nothing of
	/// the key, or if saving fails.
	pub fn check_opened_blob(
		&mut self,
		(sealed, secret): (&Hash, bool),
		keys: &SpaceKeys,
		stop: &dyn Fn() -> bool,
	) -> Result<OpenedCheck, StoreError> {
		self.check_usable()?;
		self.check_not_in_batch()?;
		match self.log.blob_key_as(sealed, secret, keys)? {
			Some(BlobKey { content, key, .. }) => {
				self.check_blob_key(sealed, (content, &key), keys, stop)
			}
			None => Ok(OpenedCheck::Unread),
		}
	}

	/// As [`StoredLog::check_opened_blob`], for a key that says to open the blob to `content`,
	/// whichever of the blob's keys counts.
	fn check_blob_key(
		&mut self,
		sealed: &Hash,
		(content, key): (Hash, &Key),
		keys: &SpaceKeys,
		stop: &dyn Fn() -> bool,
	) -> Result<OpenedCheck, StoreError> {
		for last in [false, true] {
			match self.read_opened(sealed, (content, key), stop) {
				Ok(true) => {
					let dropped = self.prove_blob_key(sealed, (&content, key), keys)?;
					return Ok(OpenedCheck::Holds { content, dropped });
				}
				Ok(false) => return Ok(OpenedCheck::Unread),
				Err(error) if error.kind() == io::ErrorKind::NotFound => {
					return Ok(OpenedCheck::Unread);
				}
				Err(error) if error.kind() == io::ErrorKind::InvalidData => {}
				Err(error) => return Err(error.into()),
			}
			if !last {
				match self.check_sealed_blob(sealed, stop)? {
					SealedCheck::Intact(_) => {}
					SealedCheck::Damaged => return Ok(OpenedCheck::Damaged),
					SealedCheck::Gone | SealedCheck::Stopped => return Ok(OpenedCheck::Unread),
				}
			}
		}
		let dropped = self.apart(keys, |stored| {
			let dropped = stored.log.drop_blob_key(sealed, (&content, key), keys);
			let dropped = logged(&mut stored.log, dropped)?;
			let writes = Writes {
				unheld: if stored.log.has_blob_key(sealed)? {
					Vec::new()
				} else {
					vec![*sealed]
				},
				..Writes::default()
			};
			stored.save(&writes, false, keys)?;
			Ok(dropped)
		})?;
		Ok(OpenedCheck::WrongKey(dropped))
	}

	/// Drops the wrapped keys of a sealed blob that say something else than that `key` opens it
	/// to `content`, as reading it whole showed ([`Log::prove_blob_key`]). Returns them.
	///
	/// # Errors
	///
	/// Returns an error if a batch is open, or if saving fails.
	pub fn prove_blob_key(
		&mut self,
		sealed: &Hash,
		(content, key): (&Hash, &Key),
		keys: &SpaceKeys,
	) -> Result<Vec<WrappedBlobKey>, StoreError> {
		// Mostly the only one.
		if self.log.wrapped_blob_keys_of(sealed)?.len() < 2 {
			return Ok(Vec::new());
		}
		self.check_usable()?;
		self.check_not_in_batch()?;
		self.apart(keys, |stored| {
			let dropped = stored.log.prove_blob_key(sealed, (content, key), keys);
			let dropped = logged(&mut stored.log, dropped)?;
			if !dropped.is_empty() {
				stored.save(&Writes::default(), false, keys)?;
			}
			Ok(dropped)
		})
	}

	/// Reads a sealed blob to its end with a key, which checks that it holds `content`:
	/// whether it did, rather than stop first, as `stop` said.
	fn read_opened(
		&self,
		sealed: &Hash,
		(content, key): (Hash, &Key),
		stop: &dyn Fn() -> bool,
	) -> io::Result<bool> {
		let mut reader = BlobReader::new(key, content, self.blobs.open(sealed)?)?;
		let mut buffer = vec![0; 64 * 1024];
		while !stop() {
			if reader.read(&mut buffer)? == 0 {
				return Ok(true);
			}
		}
		Ok(false)
	}

	/// Moves the replica's damaged copy of a sealed blob aside, out of the blob directory, so
	/// that the replica no longer holds it and a sync brings it again, which then replaces
	/// it ([technical design: checking and repair]). Returns whether it did: not if the
	/// replica no longer holds it.
	///
	/// [technical design: checking and repair]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#97-checking-and-repair
	///
	/// # Errors
	///
	/// Returns an error if the file cannot be moved.
	pub fn set_aside_blob(&self, sealed: &Hash) -> Result<bool, StoreError> {
		Ok(self.blobs.set_aside(sealed)?)
	}

	/// Removes the replica's copies of sealed blobs of the space that it no longer keeps,
	/// though the space keeps their keys, as the planner does once other disks proved their
	/// copies ([technical design: the planner]). A blob that another space of the replica
	/// keeps a key for stays. Returns those removed.
	///
	/// [technical design: the planner]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#99-the-planner
	///
	/// # Errors
	///
	/// Returns an error if the log file cannot be read or a file cannot be removed; those
	/// removed before it are gone.
	pub fn remove_sealed_blobs(&self, sealed: &[Hash]) -> Result<Vec<Hash>, StoreError> {
		let mut keyed = Vec::new();
		for sealed in sealed {
			if self.log.has_blob_key(sealed)? {
				keyed.push(*sealed);
			}
		}
		Ok(self.blobs.remove(&keyed)?)
	}

	/// Deletes the files of every sealed blob that the space keeps a key for, and their
	/// damaged copies kept aside, but those that another space of the replica keeps a key
	/// for, under the blob lock: as the space leaves the replica, when its device drops it
	/// ([technical design: devices that choose their spaces]).
	///
	/// [technical design: devices that choose their spaces]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#1310-devices-that-choose-their-spaces
	///
	/// # Errors
	///
	/// Returns an error if the log file cannot be read, or if a file cannot be deleted; the
	/// others are deleted all the same.
	pub fn release_all_blobs(&self) -> Result<(), StoreError> {
		Ok(self.blobs.release(&self.log.keyed_blobs()?)?)
	}

	/// Holds the space's lock alone, if no other stored log, here or in another program,
	/// has the space open: whether it does. It is held alone until this stored log goes, as
	/// when the space leaves the replica.
	#[must_use]
	pub fn hold_alone(&self) -> bool {
		self.lock.alone()
	}

	/// Shares the space's lock again, held alone before, so that other programs open the
	/// space again.
	pub fn share_again(&self) {
		self.lock.share();
	}

	/// Of these sealed blobs, those that another space of the replica keeps a key for, as
	/// its log file says now: all of them if one cannot be read.
	#[must_use]
	pub fn keyed_elsewhere(&self, sealed: &[Hash]) -> BTreeSet<Hash> {
		self.blobs.kept_elsewhere(sealed)
	}

	/// Whether the replica holds a sealed blob, in its blob directory.
	#[must_use]
	pub fn holds_sealed(&self, sealed: &Hash) -> bool {
		self.blobs.holds(sealed)
	}

	/// Whether a damaged copy of a sealed blob is kept aside, waiting for an intact one.
	#[must_use]
	pub fn is_blob_aside(&self, sealed: &Hash) -> bool {
		self.blobs.is_aside(sealed)
	}

	/// The sealed blobs of the space, whose keys it keeps, that the replica no longer holds
	/// as a damaged copy of each is kept aside.
	///
	/// # Errors
	///
	/// Returns an error if the log file cannot be read.
	pub fn aside_blobs(&self) -> Result<Vec<Hash>, StoreError> {
		let mut aside = Vec::new();
		for sealed in self.blobs.aside_files() {
			if !self.blobs.holds(&sealed) && self.log.has_blob_key(&sealed)? {
				aside.push(sealed);
			}
		}
		Ok(aside)
	}

	/// Reads the copy of a sealed blob kept aside in full against its sealed hash, as
	/// [`StoredLog::check_sealed_blob`] reads one in place, and puts it back in place if it
	/// is intact after all, as when the damage was a bad read, unless the replica holds the
	/// blob again. Returns what the read found: [`SealedCheck::Intact`] once it is back.
	///
	/// # Errors
	///
	/// Returns an error if the file cannot be read or moved.
	pub fn recheck_aside_blob(
		&self,
		sealed: &Hash,
		stop: &dyn Fn() -> bool,
	) -> Result<SealedCheck, StoreError> {
		match self.blobs.hash_aside(sealed, stop) {
			Ok(None) => Ok(SealedCheck::Stopped),
			Ok(Some((found, size))) if found == *sealed => {
				if self.blobs.restore(sealed)? {
					Ok(SealedCheck::Intact(size))
				} else {
					Ok(SealedCheck::Gone)
				}
			}
			Ok(Some(_)) => Ok(SealedCheck::Damaged),
			Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(SealedCheck::Gone),
			Err(error) => Err(error.into()),
		}
	}

	/// Records what checks found: sealed blobs found intact and found damaged, each with
	/// when, and checks of plain copies on this device.
	///
	/// # Errors
	///
	/// Returns an error if a batch is open, or saving fails.
	pub fn record_checks(
		&mut self,
		intact: Vec<(Hash, u64)>,
		damaged: Vec<(Hash, u64)>,
		places: Vec<PlaceCheck>,
	) -> Result<(), StoreError> {
		self.check_usable()?;
		self.check_not_in_batch()?;
		if intact.is_empty() && damaged.is_empty() && places.is_empty() {
			return Ok(());
		}
		// A burst that holds the state file's write lock commits first, as for pages of
		// accounts.
		self.commit_pending();
		self.save_records(&Writes {
			verified: intact,
			damaged,
			places,
			..Writes::default()
		})
	}

	/// The sealed blobs of the space that checks found damaged, with when each was last found
	/// so, in milliseconds since 1970; those that came again since are held once more.
	///
	/// # Errors
	///
	/// Returns an error if the database fails.
	pub fn damaged_blobs(&self) -> Result<BTreeMap<Hash, u64>, StoreError> {
		self.file().damaged_blobs()
	}

	/// The latest check of each plain copy on this device.
	///
	/// # Errors
	///
	/// Returns an error if the database fails.
	pub fn place_checks(&self) -> Result<Vec<PlaceCheck>, StoreError> {
		self.file().place_checks()
	}

	/// Records that a file was opened on this device at `at`, in milliseconds since 1970,
	/// outside the history: it decides which files an everyday device keeps, and is never
	/// synced.
	///
	/// # Errors
	///
	/// Returns an error if a batch is open, or saving fails.
	pub fn record_opened(&mut self, file: EntityId, at: u64) -> Result<(), StoreError> {
		self.check_usable()?;
		self.check_not_in_batch()?;
		self.commit_pending();
		self.save_records(&Writes {
			opened: vec![(file, at)],
			..Writes::default()
		})
	}

	/// When each file was last opened on this device, by its ID, in milliseconds since 1970.
	///
	/// # Errors
	///
	/// Returns an error if the database fails.
	pub fn opened(&self) -> Result<BTreeMap<EntityId, u64>, StoreError> {
		self.file().opened()
	}

	/// Writes a received sealed blob, and puts it in place if it has its sealed hash.
	fn receive_into(
		&mut self,
		keys: &SpaceKeys,
		sealed: &Hash,
		size: u64,
		bytes: impl Read,
	) -> Result<bool, StoreError> {
		let mut hasher = nibkeep_base::Hasher::new();
		let mut output = self.blobs.writing();
		let mut buffer = vec![0; 64 * 1024];
		let mut bytes = bytes.take(size);
		let mut written = 0_u64;
		loop {
			let count = bytes.read(&mut buffer)?;
			if count == 0 {
				break;
			}
			hasher.update(&buffer[..count]);
			io::Write::write_all(&mut output, &buffer[..count])?;
			written += count as u64;
		}
		if written != size || hasher.finalize() != *sealed {
			return Ok(false);
		}
		match output.end()? {
			Written::File(file) => {
				let staged = self.blobs.stage(file.path(), sealed)?;
				self.blobs.place(&staged, sealed)?;
			}
			Written::Small(bytes) => {
				self.blobs.gather(SmallBlob {
					sealed: *sealed,
					bytes,
					unnamed: None,
				});
				self.save_if_due(keys)?;
			}
		}
		Ok(true)
	}

	/// Opens the wrapped blob keys that `keys` allow, as [`Log::open_blob_keys`] does, for
	/// example after the replica received an older space key, and removes from the disk
	/// those that turned out to be bad. Returns the contents that those it opened say.
	///
	/// # Errors
	///
	/// Returns an error if the files cannot be read or saving fails.
	pub fn open_blob_keys(&mut self, keys: &SpaceKeys) -> Result<BTreeSet<Hash>, StoreError> {
		self.apart(keys, |stored| {
			let unopened = stored.log.history().blobs_claimed(Claim::Unopened)?;
			let opened = stored.log.open_blob_keys(keys);
			logged(&mut stored.log, opened)?;
			stored.save(&Writes::default(), false, keys)?;
			let mut contents = BTreeSet::new();
			for sealed in unopened {
				let key = stored.log.blob_key_as(&sealed, false, keys)?;
				contents.extend(key.map(|key| key.content));
			}
			Ok(contents)
		})
	}

	/// Receives a wrapped blob key, as [`Log::receive_blob_key`] does, and saves the blob's
	/// keys if they changed.
	///
	/// # Errors
	///
	/// Returns an error if the replica's blob lock cannot be taken, or saving fails, in which
	/// case the key is not kept.
	pub fn receive_blob_key(
		&mut self,
		sealed: Hash,
		wrapped: WrappedBlobKey,
		keys: &SpaceKeys,
	) -> Result<(), StoreError> {
		// Under the blob lock, so that another space that purges the blob either sees this
		// key, or deletes the file before it, which the sealed blob that comes after the key
		// then brings back. What is gathered is saved first, which takes that lock too.
		self.save_gathered(keys)?;
		let _lock = self.blobs.lock()?;
		self.apart(keys, |stored| {
			let received = stored.log.receive_blob_key(sealed, wrapped, keys);
			logged(&mut stored.log, received)?;
			// Which writes nothing if the log told the file nothing new.
			stored.save(&Writes::default(), false, keys)
		})
	}

	/// Purges a blob, as [`Log::purge_blob`] does: deletes its wrapped keys from the disk,
	/// then the files of its sealed copies, which the caller opened first
	/// ([`StoredLog::check_opened_blob`]). [`StoredLog::is_shredded`] tells whether no copy of
	/// the keys is left. Without its keys a sealed copy is unreadable, so a file that cannot
	/// be deleted now is deleted when the space is opened again.
	///
	/// # Errors
	///
	/// Returns the errors of [`Log::purge_blob`], or an error if saving fails, in which
	/// case nothing is purged.
	pub fn purge_blob(
		&mut self,
		author: &SigningKey,
		keys: &SpaceKeys,
		content: &Hash,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<Parcel, StoreError> {
		self.check_not_in_batch()?;
		self.changing(keys, |stored| {
			stored.waiting.last_wall = Some(wall_millis);
			let parcel = stored
				.log
				.purge_blob(author, keys, content, wall_millis, rng)?;
			let applied = stored.log.take_applied();
			let mut writes = Writes {
				changes: vec![parcel.clone()],
				..Writes::default()
			};
			let purged = stored.save_destroyed(&mut writes, &applied, keys)?;
			stored.remove_blob_files(&purged);
			Ok(parcel)
		})
	}

	/// Seals content, and puts it in place unless the space holds the content already, or takes
	/// up a copy that another of the replica's spaces holds.
	fn import_from(
		&mut self,
		keys: &SpaceKeys,
		(content, secret): (impl Read, bool),
		elsewhere: &dyn Fn(&Hash) -> Vec<(Hash, Key)>,
		(wall_millis, rng): (u64, &mut impl CryptoRng),
	) -> Result<Hash, StoreError> {
		// A new key for every sealing: a key that another replica sent may not belong to the
		// content it claims.
		let key = Key::generate(rng);
		let mut output = self.blobs.writing();
		// How well a secret content shrinks would tell something of it.
		let sealed = if secret {
			seal_blob(&key, content, &mut output, rng)?
		} else {
			seal_compressed_blob(&key, BlobBlocks::Contents, content, &mut output, rng)?
		};
		if self.holds_opened(keys, &sealed.content, secret)? {
			if !secret {
				self.relied.insert(sealed.content);
			}
			return Ok(sealed.content);
		}
		for (copy, copy_key) in elsewhere(&sealed.content) {
			let shared = self.take_up(
				keys,
				&sealed.content,
				(copy, &copy_key),
				secret,
				wall_millis,
				rng,
			)?;
			if shared {
				return Ok(sealed.content);
			}
		}
		let written = output.end()?;
		let own = BlobKey {
			content: sealed.content,
			key,
			of: if secret {
				KeyOf::Secret
			} else {
				KeyOf::Content
			},
		};
		match written {
			Written::Small(bytes) => {
				self.file_mut().gather_keys(true);
				let added = self.add_blob_key(sealed.sealed, own, keys, rng);
				self.file_mut().gather_keys(false);
				added?;
				(self.gathering.sealed).push((sealed.sealed, wall_millis));
				self.blobs.gather(SmallBlob {
					sealed: sealed.sealed,
					bytes,
					unnamed: Some(wall_millis),
				});
				self.save_if_due(keys)?;
			}
			// Named after its sealed hash, the file is put in place when the space is opened
			// again if a crash comes after its key is saved.
			Written::File(file) => {
				let staged = self.blobs.stage(file.path(), &sealed.sealed)?;
				if let Err(error) = self.save_blob_key(sealed.sealed, own, keys, (wall_millis, rng))
				{
					let _ = fs::remove_file(&staged);
					return Err(error);
				}
				self.blobs.place(&staged, &sealed.sealed)?;
			}
		}
		Ok(sealed.content)
	}

	/// Gives the log the key of a blob that was sealed here.
	fn add_blob_key(
		&mut self,
		sealed: Hash,
		own: BlobKey,
		keys: &SpaceKeys,
		rng: &mut impl CryptoRng,
	) -> Result<(), StoreError> {
		let BlobKey { content, key, of } = own;
		let added = match of {
			KeyOf::Text(version) => {
				(self.log).add_text_key((content, version), sealed, key, keys, rng)
			}
			KeyOf::Content => self.log.add_blob_key(content, sealed, key, keys, rng),
			KeyOf::Secret => (self.log).add_secret_blob_key(content, sealed, key, keys, rng),
		};
		logged(&mut self.log, added)
	}

	/// Gives the log the key of a blob that was sealed here, and saves it, with when the blob
	/// was sealed, in a transaction of its own.
	fn save_blob_key(
		&mut self,
		sealed: Hash,
		own: BlobKey,
		keys: &SpaceKeys,
		(wall_millis, rng): (u64, &mut impl CryptoRng),
	) -> Result<(), StoreError> {
		self.file_mut().begin()?;
		if let Err(error) = self.add_blob_key(sealed, own, keys, rng) {
			// The log may hold it already, as one of a secret blob.
			self.reload(keys);
			return Err(error);
		}
		let writes = Writes {
			verified: vec![(sealed, wall_millis)],
			..Writes::default()
		};
		self.save(&writes, false, keys)
	}

	/// Closes the database of small blobs that the replica's spaces share, until this space
	/// needs it again, so that a repair can replace it ([`crate::ReplicaBlobs::repair`]).
	pub fn close_small_blobs(&self) {
		self.blobs.close_small();
	}

	/// Holds in memory the small blobs that are sealed and received from now on, a few
	/// mebibytes at most, to save them together, as each save waits for the disk: until
	/// [`StoredLog::save_blobs`], or the next change, which may name them. What the space holds
	/// in memory alone it gives to no other replica, and loses if the program ends.
	pub const fn gather_blobs(&mut self) {
		self.gathering.on = true;
	}

	/// Saves the small blobs that are held in memory, and holds no more
	/// ([`StoredLog::gather_blobs`]).
	///
	/// # Errors
	///
	/// Returns an error if saving fails, in which case none of them is added.
	pub fn save_blobs(&mut self, keys: &SpaceKeys) -> Result<(), StoreError> {
		self.gathering.on = false;
		self.save_gathered(keys)
	}

	/// Saves the blobs that are held in memory, unless more are to be saved with them.
	fn save_if_due(&mut self, keys: &SpaceKeys) -> Result<(), StoreError> {
		if self.gathering.on && self.blobs.gathered_bytes() < MOST_GATHERED {
			return Ok(());
		}
		self.save_gathered(keys)
	}

	/// Saves the blobs that are held in memory, and then the keys of those sealed here, under
	/// the blob lock, so that a crash between the two leaves blobs noted as without a key.
	fn save_gathered(&mut self, keys: &SpaceKeys) -> Result<(), StoreError> {
		if !self.blobs.gathers_any() {
			return Ok(());
		}
		let lock = self.blobs.lock()?;
		// Taken first: if saving fails, the log is built again without them.
		let own = std::mem::take(&mut self.gathering.sealed);
		let saved = match self.blobs.save_gathered(&lock) {
			Ok(()) if own.is_empty() => return Ok(()),
			Ok(()) => self.apart(keys, |stored| {
				stored.file_mut().save_gathered_keys()?;
				let writes = Writes {
					verified: own.clone(),
					..Writes::default()
				};
				stored.save(&writes, false, keys)
			}),
			Err(error) => Err(error.into()),
		};
		if saved.is_err() {
			if !own.is_empty() {
				self.file_mut().take_gathered();
				self.reload(keys);
			}
			return saved;
		}
		(self.blobs).note_named(own.into_iter().map(|(sealed, _)| sealed));
		Ok(())
	}

	/// The sealed copies of some content that the replica holds, those that it found intact
	/// most recently first, and else in the order of [`StoredLog::held`].
	fn checked_last(&self, content: &Hash) -> Result<Vec<HeldCopy>, StoreError> {
		let mut copies = Vec::new();
		for (sealed, key) in self.held(content)? {
			copies.push(HeldCopy {
				sealed,
				key: key.key,
				verified: self.file().verified(&sealed)?,
			});
		}
		copies.sort_by_key(|copy| std::cmp::Reverse(copy.verified));
		Ok(copies)
	}

	/// The sealed copies of some content that the replica holds, secret or not, with their
	/// keys, ordered by sealed hash, and of one blob the ordinary key first.
	fn held(&self, content: &Hash) -> Result<Vec<(Hash, BlobKey)>, StoreError> {
		let mut held = self.held_as(content, false)?;
		let secret = self.held_as(content, true)?;
		if !secret.is_empty() {
			held.extend(secret);
			held.sort_by_key(|(sealed, _)| *sealed);
		}
		Ok(held)
	}

	/// Deletes the files of purged blobs that no other space of the replica keeps a key for,
	/// or in a batch, once the batch is saved. Without their keys they are unreadable, so one
	/// that cannot be deleted now is deleted when the space is opened again.
	fn remove_blob_files(&mut self, purged: &[Hash]) {
		match &mut self.batch {
			Some(batch) => batch.released.extend_from_slice(purged),
			None => self.release_blob_files(purged),
		}
	}

	/// Deletes the files of sealed blobs whose keys purges destroyed, as far as no other space
	/// keeps a key for them; or, if the replica waits, keeps them apart.
	fn release_blob_files(&self, purged: &[Hash]) {
		if self.waiting.keeping {
			// A file that cannot be moved goes, as it would have.
			if self.blobs.keep_apart(purged).is_err() {
				let _ = self.blobs.release(purged);
			}
		} else {
			let _ = self.blobs.release(purged);
		}
	}

	/// Finishes what a crash interrupted, with the space alone. A blob being written whose
	/// key was saved goes in place, and the other files being written go, but while another
	/// program has the space open, as it may be writing them. The files of purged blobs, which are unreadable without their keys, go as far as no other space
	/// keeps a key for them and they can be deleted now.
	fn recover_blobs(&mut self) -> Result<(), StoreError> {
		let temporary = if self.lock.is_alone() {
			self.blobs.temporary_files()?
		} else {
			Vec::new()
		};
		for (path, staged) in temporary {
			match staged {
				Some(sealed) if self.log.has_blob_key(&sealed)? => {
					let _ = self.blobs.place(&path, &sealed);
				}
				_ => {
					let _ = fs::remove_file(&path);
				}
			}
		}
		// Files of purged blobs whose keys a device that waits keeps apart are kept apart too,
		// as a crash between the two left them.
		let kept = self.file().kept_blobs()?;
		let (apart, purged): (Vec<Hash>, Vec<Hash>) = self
			.log
			.purged_blobs()?
			.into_iter()
			.partition(|sealed| kept.contains(sealed));
		let _ = self.blobs.keep_apart(&apart);
		let _ = self.blobs.release(&purged);
		Ok(())
	}

	/// Saves records that do not change the log, such as checks of blobs, and retries an unfinished truncation of the write-ahead log.
	fn save_records(&mut self, writes: &Writes) -> Result<(), StoreError> {
		self.file_mut().save(writes)?;
		if self.unshredded {
			self.unshredded = !self.file().truncate_wal().unwrap_or(false);
		}
		Ok(())
	}

	/// Takes the operations of applied changes into the indexes, and notes that the state
	/// file holds them, in the transaction that takes them into the state. If that fails,
	/// the log, which accepted them already, is built again from the files, which do not
	/// hold them.
	fn take_in(
		&mut self,
		applied: &[(ChangeId, Payload)],
		keys: &SpaceKeys,
	) -> Result<(), StoreError> {
		// A state that a purge left stale is built again from the files, indexes and all.
		if self.log.is_stale() {
			return Ok(());
		}
		if let Err(error) = into_indexes(&self.log, self.fields(), applied, true) {
			self.reload(keys);
			return Err(error);
		}
		Ok(())
	}

	/// Runs `change`, which changes the log and saves it, in a transaction of the state
	/// file, which saving commits together with how far into the log file it now goes, or
	/// leaves open for the next change of a burst, as [`StoredLog::end_state_change`] says.
	/// If `change` fails before saving, what it wrote to the state file is left out; if the
	/// state file failed, the log is built again from the files. A change that finds the
	/// state file damaged is made once more, after the state file is made again. In a batch,
	/// `change` runs in the batch's transactions instead, as [`StoredLog::change_in_batch`]
	/// says.
	fn changing<T>(
		&mut self,
		keys: &SpaceKeys,
		mut change: impl FnMut(&mut Self) -> Result<T, StoreError>,
	) -> Result<T, StoreError> {
		self.file().learn(keys);
		if self.batch.is_some() {
			return self.change_in_batch(change);
		}
		let mut tries = 0;
		loop {
			tries += 1;
			match self.change_once(keys, &mut change) {
				Err(StoreError::State(_)) if tries == 1 => {
					if self.log.state().storage().ordinary().is_damaged() {
						self.reload(keys);
					}
				}
				result => return result,
			}
		}
	}

	/// Runs `change` once, as [`StoredLog::changing`] says.
	fn change_once<T>(
		&mut self,
		keys: &SpaceKeys,
		change: &mut impl FnMut(&mut Self) -> Result<T, StoreError>,
	) -> Result<T, StoreError> {
		if self.standing == Standing::Behind
			|| self.log.state().storage().ordinary().is_damaged()
			|| self.pending_lost()
		{
			self.reload(keys);
		}
		self.check_usable()?;
		self.build_index()?;
		self.begin_writing(keys)?;
		if let Err(error) = self.begin_state_change() {
			let _ = self.file_mut().rollback();
			return Err(error);
		}
		let rows_before = self.file().rows_written();
		let result = change(self);
		// The log's own account of a storage failure, taken before anything builds the log
		// again, which forgets it.
		let storage_failed = matches!(result, Err(StoreError::Log(LogError::Storage)));
		let result = result.map_err(|error| match error {
			StoreError::Log(LogError::Storage) => {
				self.log.storage_error().unwrap_or(StoreError::Broken)
			}
			error => error,
		});
		if storage_failed {
			self.reload(keys);
		} else if result.is_err() || self.file().in_transaction() {
			debug_assert!(
				result.is_err() || self.file().rows_written() == rows_before,
				"a change wrote to the log file and did not save it"
			);
			// A change that saved left no transaction of the log file open; what else is open
			// is left out, and the state file's transaction of the burst, if any, stays.
			self.roll_back_change(keys);
		}
		self.change_began = None;
		result
	}

	/// Begins the log file's transaction, for a change or a batch, once the log has caught up
	/// with what others wrote, under that transaction's write lock, so that it never writes
	/// on a state it has not seen ([technical design: several programs on one replica]). The log file's write lock is taken
	/// before the state file's: the changes of a burst, which hold the state file's, commit
	/// first if another program holds the log file's, so that the two never wait for each
	/// other. A program that waits to make the state file anew, after a purge, is told so:
	/// the space is to be closed.
	///
	/// [technical design: several programs on one replica]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#78-several-programs-on-one-replica
	fn begin_writing(&mut self, keys: &SpaceKeys) -> Result<(), StoreError> {
		self.file().learn(keys);
		// What is written may name them.
		self.save_gathered(keys)?;
		for _ in 0..CATCH_UP_TRIES {
			let began = self.postings().in_transaction() && self.file_mut().begin_now()?;
			if !began {
				self.commit_pending();
				self.file_mut().begin()?;
			}
			if self.remake.exists() {
				// Built again at the next change, which makes the state file anew, or lets go
				// of the mark, once no other program has the space open.
				let _ = self.file_mut().rollback();
				self.standing = Standing::Behind;
				return Err(StoreError::InUse);
			}
			let versions = self.versions();
			if versions
				.as_ref()
				.is_ok_and(|versions| *versions == self.seen)
			{
				return Ok(());
			}
			let _ = self.file_mut().rollback();
			versions?;
			self.commit_pending();
			self.reload(keys);
			self.check_usable()?;
			self.build_index()?;
		}
		Err(StoreError::InUse)
	}

	/// Changes the log in memory, and saves what changes apart from a change, such as a key
	/// received, once the log has caught up with what others wrote, under the log file's
	/// write lock, as [`StoredLog::begin_writing`] says: what it saves of a statement or a
	/// blob replaces what the files hold of it.
	fn apart<T>(
		&mut self,
		keys: &SpaceKeys,
		change: impl FnOnce(&mut Self) -> Result<T, StoreError>,
	) -> Result<T, StoreError> {
		self.check_not_in_batch()?;
		if self.standing == Standing::Behind {
			self.reload(keys);
		}
		self.check_usable()?;
		self.begin_writing(keys)?;
		let result = change(self);
		// Nothing was saved, or saving failed, which builds the log again.
		if self.file().in_transaction() {
			let _ = self.file_mut().rollback();
		}
		result
	}

	/// Begins the state file's part of a change: its transaction, or, while the transaction
	/// of a burst holds changes saved before, a savepoint in it, so that this change alone
	/// can be left out.
	fn begin_state_change(&mut self) -> Result<(), StoreError> {
		self.change_began = Some(self.ticks.now());
		if self.postings().in_transaction()
			&& let Some(mut pending) = self.pending.get()
		{
			self.log.storage_mut().savepoint(Savepoint::Change)?;
			pending.savepoint = true;
			self.pending.set(Some(pending));
			return Ok(());
		}
		self.pending.set(None);
		self.log.storage_mut().begin()
	}

	/// Whether an error ended the state file's transaction with the changes of a burst in
	/// it: the log file holds them, and the state file lacks them until the log is built
	/// again from the files, which takes them in.
	fn pending_lost(&self) -> bool {
		self.pending
			.get()
			.is_some_and(|pending| pending.lost || !self.postings().in_transaction())
	}

	/// Ends the state file's part of a change saved to the log file: keeps what it wrote,
	/// notes how far into the log file the state file goes now, and commits the transaction,
	/// unless the change began within [`BURST_GAP`] of the last change saved: the changes of
	/// a burst commit together, when a change comes later than that, when they are
	/// [`PENDING_CHANGES`], when a change comes more than [`PENDING_FOR`] after the first of
	/// them, and when the space closes. What is saved apart from a change while a burst is
	/// pending, such as a blob or a key, waits with the burst, and does not count as a
	/// change. If the state file fails, the log file holds what it lacks, which building
	/// the log again takes in.
	fn end_state_change(&mut self, keys: &SpaceKeys) -> Result<(), StoreError> {
		if self.change_began.is_none()
			&& let Some(pending) = self.pending.get()
		{
			if self.mark_state().is_err() {
				self.reload(keys);
				return self.check_usable();
			}
			// Saving is using the space, which commits a burst that has waited long enough.
			if self.ticks.now().duration_since(pending.since) >= PENDING_FOR {
				self.commit_state(keys)?;
			}
			return Ok(());
		}
		let burst = match (self.last_saved, self.change_began.take()) {
			(Some(last), Some(began)) => began.duration_since(last) < BURST_GAP,
			_ => false,
		};
		let kept = match self.pending.get() {
			Some(pending) if pending.savepoint => {
				self.pending.set(Some(Pending {
					savepoint: false,
					..pending
				}));
				self.log.storage_mut().release(Savepoint::Change)
			}
			_ => Ok(()),
		};
		if kept.and_then(|()| self.mark_state()).is_err() {
			self.reload(keys);
			return self.check_usable();
		}
		let now = self.ticks.now();
		let mut pending = self.pending.get().unwrap_or(Pending {
			changes: 0,
			since: now,
			savepoint: false,
			lost: false,
		});
		pending.changes += 1;
		self.pending.set(Some(pending));
		// Another program that has the space open would wait for the state file's write lock
		// while a burst holds it: changes commit one by one then.
		let due = !burst
			|| pending.changes >= PENDING_CHANGES
			|| now.duration_since(pending.since) >= PENDING_FOR
			|| (pending.changes == 1 && self.lock.shared_with_others());
		if due {
			self.commit_state(keys)?;
		}
		self.last_saved = Some(self.ticks.now());
		Ok(())
	}

	/// Leaves out what the change being made wrote to both files: the log file's
	/// transaction, and in the state file the change's savepoint, or its transaction where
	/// no change of a burst is pending in it. If an error ended the state file's transaction
	/// already, with the changes of a burst in it, the log is built again from the files,
	/// which takes them in.
	fn roll_back_change(&mut self, keys: &SpaceKeys) {
		self.change_began = None;
		if self.postings().in_transaction() {
			match self.pending.get() {
				Some(pending) if pending.savepoint => {
					self.pending.set(Some(Pending {
						savepoint: false,
						..pending
					}));
					let _ = self
						.log
						.storage_mut()
						.rollback_to_savepoint(Savepoint::Change);
				}
				Some(_) => {}
				None => {
					let _ = self.log.storage_mut().rollback();
				}
			}
		} else if self.pending.take().is_some() {
			self.reload(keys);
			return;
		}
		if self.file().in_transaction() {
			let _ = self.file_mut().rollback();
		}
	}

	/// Runs `change` in the open batch, after a savepoint of each file. A change that is
	/// refused goes back to its savepoints, and the batch goes on. If the files fail, the
	/// whole batch is left out, and the log is built again from the files; the batch's
	/// later changes are then refused. A change that finds the state file damaged is not
	/// made again, which would leave out the changes before it.
	fn change_in_batch<T>(
		&mut self,
		change: impl FnOnce(&mut Self) -> Result<T, StoreError>,
	) -> Result<T, StoreError> {
		if self.batch.as_ref().is_some_and(|batch| batch.lost) {
			return Err(StoreError::BatchLost);
		}
		if !self.both_in_transaction() {
			// A read found a file failing, which ended its transaction.
			self.lose_batch(false);
			return Err(StoreError::BatchLost);
		}
		let reloads = self.reloads;
		// What the batch's purges destroyed so far, kept if this change goes back to its
		// savepoints.
		let destroyed = self
			.batch
			.as_ref()
			.map(|batch| (batch.purged, batch.released.len()));
		let began = self.build_index().and_then(|()| {
			self.file_mut().savepoint()?;
			self.log.storage_mut().savepoint(Savepoint::Change)
		});
		if let Err(error) = began {
			self.lose_batch(self.reloads > reloads);
			return Err(error);
		}
		let result = change(self);
		let failed = match &result {
			Ok(_) => !self.both_in_transaction(),
			Err(error) => {
				matches!(error, StoreError::Log(LogError::Storage)) || !self.both_in_transaction()
			}
		};
		if failed {
			let error = match result {
				Err(StoreError::Log(LogError::Storage)) => {
					self.log.storage_error().unwrap_or(StoreError::Broken)
				}
				Err(error) => error,
				Ok(_) => StoreError::BatchLost,
			};
			self.lose_batch(self.reloads > reloads);
			return Err(error);
		}
		let ended = if result.is_ok() {
			self.file_mut()
				.release()
				.and_then(|()| self.log.storage_mut().release(Savepoint::Change))
		} else {
			if let (Some(batch), Some((purged, released))) = (&mut self.batch, destroyed) {
				batch.purged = purged;
				batch.released.truncate(released);
			}
			self.file_mut().rollback_to_savepoint().and_then(|()| {
				self.log
					.storage_mut()
					.rollback_to_savepoint(Savepoint::Change)
			})
		};
		if let Err(error) = ended {
			self.lose_batch(false);
			return Err(error);
		}
		result
	}

	/// Leaves out every change of the open batch, after the files failed, and builds the
	/// log again from them, unless the failure did already. The batch stays open, lost,
	/// until it ends.
	fn lose_batch(&mut self, rebuilt: bool) {
		if let Some(mut batch) = self.batch.take() {
			if !batch.lost {
				if !rebuilt {
					self.reload(&batch.keys);
				}
				batch.lost = true;
			}
			self.batch = Some(batch);
		}
	}

	/// Whether both files have a transaction open, as a batch has.
	fn both_in_transaction(&self) -> bool {
		self.file().in_transaction() && self.postings().in_transaction()
	}

	/// Returns [`StoreError::InBatch`] if a batch of changes is open.
	const fn check_not_in_batch(&self) -> Result<(), StoreError> {
		if self.batch.is_some() {
			return Err(StoreError::InBatch);
		}
		Ok(())
	}

	/// Leaves out what was written to both files since their transactions began, if they
	/// have not ended, the changes of a burst that the state file holds included: the log
	/// file holds them, and building the log again takes them in.
	fn roll_back(&mut self) {
		self.pending.set(None);
		self.change_began = None;
		if self.log.storage_mut().in_transaction() {
			let _ = self.log.storage_mut().rollback();
		}
		if self.file().in_transaction() {
			let _ = self.file_mut().rollback();
		}
	}

	/// A waiting change with its parts, which the log file holds apart from the history:
	/// what the log has of an accepted change, it saves itself.
	fn waiting_parcel(&self, id: ChangeId) -> Result<Option<Parcel>, StoreError> {
		if self.file().contains(id)? {
			return Ok(None);
		}
		self.log.parcel(id)
	}

	/// The log file.
	const fn file(&self) -> &LogFile {
		self.log.history()
	}

	/// The log file, to write.
	fn file_mut(&mut self) -> &mut LogFile {
		self.log.history_mut()
	}

	fn check_usable(&self) -> Result<(), StoreError> {
		if self.standing == Standing::Broken {
			return Err(StoreError::Broken);
		}
		if self.standing == Standing::Behind {
			return Err(StoreError::InUse);
		}
		Ok(())
	}

	/// Saves to the log file, with what the log wrote to it as its history, and then ends
	/// the state file's part of the change, if its transaction has begun, as
	/// [`StoredLog::end_state_change`] says; truncates the write-ahead log after purges. If
	/// saving fails, builds the log again from the files, so that the log never holds what
	/// the file does not; if that fails too, the stored log is unusable and its log empty.
	/// If only the state file fails, the change is saved, and the state file takes it in
	/// from the log file. In a batch, both transactions stay open, for the batch's end to
	/// commit, and to act on purges, which only changes received in it make.
	fn save(&mut self, writes: &Writes, purges: bool, keys: &SpaceKeys) -> Result<(), StoreError> {
		let batch = self.batch.is_some();
		if purges && let Some(batch) = &mut self.batch {
			batch.purged = true;
		}
		if writes.is_empty() && !self.file().wrote() && !self.log.is_stale() {
			// Nothing changed, such as for a change received twice: neither file is written.
			if !batch {
				self.roll_back_change(keys);
			}
			return Ok(());
		}
		let saved = self.file_mut().save(writes).and_then(|()| {
			if !batch && self.file().in_transaction() {
				self.file_mut().commit()
			} else {
				Ok(())
			}
		});
		if let Err(error) = saved {
			self.reload(keys);
			return Err(error);
		}
		if batch {
			return Ok(());
		}
		if self.log.take_stale() {
			// A purge took away what the state file holds: it is written anew, under a new
			// key, from the log file, which no longer holds what was purged. The change is
			// saved, even if that waits for others to close the space.
			self.remake_state(keys);
			if self.standing == Standing::Broken {
				return Err(StoreError::Broken);
			}
		} else if self.log.storage_mut().in_transaction() {
			self.end_state_change(keys)?;
		}
		if purges || self.unshredded {
			// The purge is saved; if another program holds the database, the old copies are
			// removed on a later save.
			self.unshredded = !self.file().truncate_wal().unwrap_or(false);
		}
		Ok(())
	}

	/// Notes in the state file's transaction how far into the log file it goes now: to its
	/// last row, after the log file committed.
	fn mark_state(&mut self) -> Result<(), StoreError> {
		mark_state(&mut self.log, Vec::new())
	}

	/// Commits the transaction of the state file, with the changes it holds and how far
	/// into the log file it goes. If that fails, the log file holds what the state file
	/// lacks, which building the log again takes in.
	fn commit_state(&mut self, keys: &SpaceKeys) -> Result<(), StoreError> {
		self.pending.set(None);
		if self.log.storage_mut().commit().is_err() {
			self.reload(keys);
			self.check_usable()?;
		}
		Ok(())
	}

	/// Makes the state file anew, under a new key, and builds the log and the indexes again
	/// from the files, alone: other programs that have the space open are waited for, for a
	/// while, as [`StoredLog::wait_alone`] says. If they keep it, the stored log is behind,
	/// and the state file is made anew by the first that opens the space alone. If making it
	/// fails, the stored log is unusable and its log empty.
	fn remake_state(&mut self, keys: &SpaceKeys) {
		self.roll_back();
		if !self.wait_alone() {
			self.log.reset(Clock::new(self.max_drift_millis));
			self.standing = Standing::Behind;
			return;
		}
		if self
			.log
			.storage_mut()
			.remake(&self.state_key, state_rng())
			.is_ok()
		{
			self.reload(keys);
		} else {
			self.log.reset(Clock::new(self.max_drift_millis));
			self.standing = Standing::Broken;
		}
		let _ = fs::remove_file(&self.remake);
		self.lock.share();
	}

	/// Takes the space's lock alone, waiting up to [`PURGE_WAIT`] for the other programs that
	/// have the space open to close it: the mark that says so tells them to at their next
	/// change. Returns whether it has the lock alone. The mark stays if it does not, until a
	/// program opens the space alone, which makes the state file anew.
	fn wait_alone(&self) -> bool {
		if self.lock.alone() {
			return true;
		}
		let _ = marks::put(&self.remake);
		let waited = Instant::now();
		while waited.elapsed() < PURGE_WAIT {
			std::thread::sleep(PURGE_LOOK);
			if self.lock.alone() {
				return true;
			}
		}
		false
	}

	/// Builds the log and the indexes again from the files: after another program wrote to
	/// the space, or after a failure left the log out of step with them. A state file that
	/// must be made anew is made so only alone: while others have the space open, the stored
	/// log is behind. If building fails otherwise, the stored log is unusable and its log
	/// empty.
	fn reload(&mut self, keys: &SpaceKeys) {
		self.reloads += 1;
		let mut keys = keys.clone();
		if self.locked {
			keys.forget_secrets();
		}
		self.roll_back();
		self.file().forget_read();
		self.log.reset(Clock::new(self.max_drift_millis));
		self.adopt_indexed_fields();
		let was_alone = self.lock.is_alone();
		let lock = &self.lock;
		// Damage found since opening may be where building again does not read.
		let remade = if !self.log.state().storage().ordinary().is_damaged() {
			Ok(())
		} else if lock.alone() {
			self.log.storage_mut().remake(&self.state_key, state_rng())
		} else {
			Err(StoreError::InUse)
		};
		// Before the log is built, so that what others write meanwhile is caught up with
		// later, unless building tells that it was read.
		let seen = remade.and_then(|()| {
			Ok((
				self.log.history().data_version()?,
				self.log.state().storage().ordinary().data_version()?,
			))
		});
		let special = &self.special;
		let built = seen.and_then(|seen| {
			build(
				(&mut self.log, seen),
				&keys,
				self.max_drift_millis,
				&self.state_key,
				special,
				&|| lock.alone(),
			)
		});
		match built {
			Ok(seen) => {
				if self.standing == Standing::Behind {
					self.standing = Standing::Usable;
				}
				// The state file is in step with the log file now: a mark that waits for it to
				// be made anew goes, once no other program has the space open.
				if self.remake.exists() && self.lock.alone() {
					let _ = fs::remove_file(&self.remake);
				}
				self.seen = seen;
				// Alone, nothing was missed, and the state file may have been made anew.
				if self.lock.is_alone()
					&& let Ok(versions) = self.versions()
				{
					self.seen = versions;
				}
			}
			// Another program has the space alone, or holds a write lock longer than SQLite
			// waits: building again is tried at the next change.
			Err(error) if matches!(error, StoreError::InUse) || error.busy() => {
				self.log.reset(Clock::new(self.max_drift_millis));
				self.standing = Standing::Behind;
			}
			Err(_) => {
				// The state goes too, so that it shows nothing, as the log does.
				self.log.reset(Clock::new(self.max_drift_millis));
				if self.lock.alone() {
					let _ = self.log.storage_mut().remake(&self.state_key, state_rng());
				}
				self.standing = Standing::Broken;
			}
		}
		if !was_alone {
			self.lock.share();
		}
		self.note_index();
	}

	/// Takes the fields that the state file's indexes were built with as the special ones,
	/// unless fewer of them are secret than here, as opening does: another program that has
	/// the space open may have made more fields secret, whose values are sealed from then on
	/// here too.
	fn adopt_indexed_fields(&mut self) {
		if let Ok(Some(built)) = self.postings().indexed_fields()
			&& self.special.secret.is_subset(&built.secret)
		{
			self.log.set_secret_fields(built.secret.iter().cloned());
			self.special = built;
		}
	}
}

/// A sealed copy of some content that the replica holds.
struct HeldCopy {
	sealed: Hash,
	key: Key,
	/// When the replica last found it intact.
	verified: Option<u64>,
}

/// The folder in which a repair builds anew the log file at `log`: `tmp/repair` in the
/// space's folder. It holds a replica's layout of its own, so that the new log file's blobs
/// would be in it, and what the repair does there touches no blob of the replica. What is
/// left of a repair cut short is deleted by the next program that opens the space alone.
fn repair_folder(log: &Path) -> PathBuf {
	log.with_file_name(TEMPORARY).join(REPAIRING)
}

/// Writes the log file of `space` at `path`, which is of version 1, anew in the layout of today,
/// for a program that has the space alone, and puts the new file in its place, without a state
/// file, which is made anew as the space opens ([`version1`]). If a row does not read, the space
/// is marked for a repair, which writes the file anew too.
fn write_log_anew(
	path: &Path,
	space: SpaceId,
	keys: &SpaceKeys,
	storage: &Key,
) -> Result<(), StoreError> {
	let scratch = repair_folder(path);
	let new_log = log_path(&scratch, space);
	if let Some(folder) = new_log.parent() {
		fs::create_dir_all(folder)?;
	}
	let written = (|| {
		let old = Salvage::open(path, space)?;
		let mut new = LogFile::open(&new_log, space, storage)?;
		version1::write_anew(&old, &mut new, space, keys, storage)?;
		drop(new);
		replace(old, &new_log, path)
	})();
	let _ = fs::remove_dir_all(&scratch);
	if let Err(error) = &written
		&& error.is_log_damage()
	{
		damage::note(path, Damage::Log);
	}
	written
}

/// Puts the log file at `new_log` in place of the one at `log`, which `old` reads, as
/// [`put_in_place`] does, once the old one holds nothing in its write-ahead log, which would
/// otherwise be read into the new one in its place.
fn replace(old: Salvage, new_log: &Path, log: &Path) -> Result<(), StoreError> {
	let emptied = old.empty_wal();
	drop(old);
	let mut wal = log.as_os_str().to_owned();
	wal.push("-wal");
	if !emptied || fs::metadata(PathBuf::from(wal)).is_ok_and(|wal| wal.len() > 0) {
		return Err(StoreError::Damaged(
			"the write-ahead log of the log file to replace could not be emptied".to_owned(),
		));
	}
	put_in_place(new_log, log)
}

/// Puts a log file that a repair made, at `new_log`, in place of the damaged one at `log`,
/// with the state file built beside it, once both are closed: the old state file is deleted,
/// the new log file renamed over the old one, and the new state file renamed into place.
/// The new log file holds everything in its database file first, without a write-ahead log,
/// as the old one's was emptied. The folder is synced after each step, so that they reach
/// the disk in order: a crash between two steps leaves a log file without a state file,
/// which is made anew as the space opens.
fn put_in_place(new_log: &Path, log: &Path) -> Result<(), StoreError> {
	let connection = rusqlite::Connection::open(new_log).map_err(crate::file::database)?;
	let mode: String = connection
		.query_row("PRAGMA journal_mode = DELETE", [], |row| row.get(0))
		.map_err(crate::file::database)?;
	drop(connection);
	if !mode.eq_ignore_ascii_case("delete") {
		return Err(StoreError::Unsupported("leaving write-ahead logging"));
	}
	// Windows syncs a file only through a handle that may write to it.
	fs::OpenOptions::new()
		.write(true)
		.open(new_log)?
		.sync_all()?;
	let folder = log.parent().unwrap_or_else(|| Path::new("."));
	let state = log.with_file_name("state.sqlite");
	let new_state = new_log.with_file_name("state.sqlite");
	crate::state_file::remove_files(&state)?;
	let mut shared = log.as_os_str().to_owned();
	shared.push("-shm");
	match fs::remove_file(PathBuf::from(shared)) {
		Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
		_ => {}
	}
	sync_directory(folder);
	fs::rename(new_log, log)?;
	sync_directory(folder);
	let mut new_wal = new_state.as_os_str().to_owned();
	new_wal.push("-wal");
	// A state file whose write-ahead log stayed is made anew instead.
	if !Path::new(&new_wal).exists() && fs::rename(&new_state, &state).is_ok() {
		sync_directory(folder);
	}
	Ok(())
}

/// Builds a space's log from its file into `log`, which keeps its history in the log file
/// and its state in the state file, as [`load`] does, and the indexes, unless they were
/// built with the fields that are special now. A state file that does not match the log
/// file, or turns out damaged on the way, is made again and takes in every change, if
/// `may_remake` says that the program has the space alone; otherwise the build fails with
/// [`StoreError::InUse`]. Returns the two files' counts of what other connections committed,
/// as far as it was read, where `seen` are those from before, as [`load`] says.
fn build(
	(log, seen): (&mut Log<StateFile, LogFile>, (i64, i64)),
	keys: &SpaceKeys,
	max_drift_millis: u64,
	state_key: &Key,
	special: &SpecialFields,
	may_remake: &dyn Fn() -> bool,
) -> Result<(i64, i64), StoreError> {
	let attempt = |log: &mut Log<StateFile, LogFile>| -> Result<(i64, i64), StoreError> {
		let seen = load((&mut *log, seen), keys, special)?;
		if !indexed_with(log, special)? {
			let was = log.state().storage().ordinary().indexed_fields()?;
			ensure_index(log, was.as_ref(), special, false)?;
		}
		Ok(seen)
	};
	match attempt(log) {
		Err(StoreError::State(_)) if may_remake() => {
			log.reset(Clock::new(max_drift_millis));
			log.storage_mut().remake(state_key, state_rng())?;
			attempt(log)
		}
		// Only a program that has the space alone may make the state file anew.
		Err(StoreError::State(_)) => Err(StoreError::InUse),
		built => built,
	}
}

/// Opens a space's state file, or makes it anew if it cannot be used, as
/// [`StateFile::open_or_make`] does, but only `alone`: while others have the space open, it
/// is made anew by the first that opens the space alone.
fn open_state(
	path: &Path,
	key: &Key,
	changes: Arc<dyn Changes>,
	alone: bool,
) -> Result<StateFile, StoreError> {
	if alone {
		return StateFile::open_or_make(path, key, &changes, state_rng);
	}
	match StateFile::open(path, key, changes, state_rng()) {
		Err(StoreError::State(_)) => Err(StoreError::InUse),
		opened => opened,
	}
}

/// Whether the indexes of a log's state were built with the fields that are special now.
fn indexed_with(
	log: &Log<StateFile, LogFile>,
	special: &SpecialFields,
) -> Result<bool, StoreError> {
	Ok(log.state().storage().ordinary().indexed_fields()?.as_ref() == Some(special))
}

/// Brings the indexes of a log's state to the fields that are special: from the fields they
/// were built with, `was`, indexing again the fields that changed, or anew, if they were not
/// built. It runs in a transaction of its own, which
/// only the indexes are written in, so that a failure leaves the state file readable, or
/// else, in a transaction that has begun, of a batch or of a burst of changes, in a
/// savepoint of it, which commits with its changes.
fn ensure_index(
	log: &mut Log<StateFile, LogFile>,
	was: Option<&SpecialFields>,
	special: &SpecialFields,
	in_transaction: bool,
) -> Result<(), StoreError> {
	let own = !in_transaction;
	if own {
		log.storage_mut().begin_derived()?;
	} else {
		log.storage_mut().savepoint(Savepoint::Indexes)?;
	}
	let fields = special.fields();
	let postings = log.state().storage().ordinary();
	let brought = match was {
		Some(was) => index::rebuild_fields(log, postings, was.fields(), fields),
		None => index::build(log, postings, fields).and_then(|()| gone::mark(log, None)),
	};
	let built = brought.and_then(|()| postings.set_indexed_fields(special));
	match built {
		Ok(()) if own => log.storage_mut().commit(),
		Ok(()) => log.storage_mut().release(Savepoint::Indexes),
		Err(error) => {
			if log.storage_mut().in_transaction() {
				let _ = if own {
					log.storage_mut().rollback()
				} else {
					log.storage_mut().rollback_to_savepoint(Savepoint::Indexes)
				};
			}
			Err(error)
		}
	}
}

/// Opens a space's log, whose history is the log file: takes the waiting changes and the
/// wrapped keys of statements into memory, resumes the clock, and has the state file catch up
/// with the log file, in one transaction of each. Of the wrapped keys of blobs, only those that
/// could not be opened before are read, and those of secret fields if `keys` open them.
///
/// Returns the two files' counts of what other connections committed. They are read under both
/// write locks, so that a program that writes without a pause leaves nothing between them and
/// what is read here, and another that catches up does so once. But where the special fields
/// are not those that the state file's indexes were built with, as when another program just
/// made a field secret, those from before, `seen`, are returned, so that it catches up again.
fn load(
	(log, seen): (&mut Log<StateFile, LogFile>, (i64, i64)),
	keys: &SpaceKeys,
	special: &SpecialFields,
) -> Result<(i64, i64), StoreError> {
	log.history().learn(keys);
	log.history_mut().begin()?;
	let caught_up = log.storage_mut().begin().and_then(|()| {
		if let Some(latest) = log.history().latest()? {
			log.resume_clock(latest);
		}
		let seen = if indexed_with(log, special)? {
			let state = log.state().storage().ordinary();
			(log.history().data_version()?, state.data_version()?)
		} else {
			seen
		};
		let wrote = catch_up(log, keys, special.fields())? | open_keys(log, keys)?;
		Ok((wrote, seen))
	});
	let committed = match caught_up {
		Ok((true, seen)) => log
			.history_mut()
			.commit()
			.and_then(|()| log.storage_mut().commit())
			.map(|()| seen),
		Ok((false, seen)) => Ok(seen),
		Err(error) => Err(error),
	};
	// Whatever happened, no transaction is left open.
	if log.storage_mut().in_transaction() {
		let _ = log.storage_mut().rollback();
	}
	if log.history().in_transaction() {
		let _ = log.history_mut().rollback();
	}
	committed
}

/// Opens the wrapped keys of blobs that `keys` allow and that could not be opened before, and
/// the secrets, if `keys` hold their keys, in the transaction that has begun. Returns whether it
/// wrote anything.
fn open_keys(log: &mut Log<StateFile, LogFile>, keys: &SpaceKeys) -> Result<bool, StoreError> {
	let mut opened = log.open_blob_keys(keys);
	if opened.is_ok() && keys.newest_secrets().is_some() {
		opened = log.unlock_secrets(keys);
	}
	logged(log, opened)?;
	Ok(log.history().wrote())
}

/// Has the state file catch up with the log file, in transactions of both that have
/// begun: takes the waiting changes back, applies those after the state file's mark that
/// the log file says are applied and the state file lacks, and those that `keys` let
/// the log read now, takes them into the indexes, and moves the mark. Returns whether it
/// wrote anything. Returns [`StoreError::State`] if the log file does not go with the mark
/// ([`LogFile::goes_with`]), or the state file holds a change that was purged,
/// set aside, or came to add nothing since: the state file is then ahead of the log file,
/// does not belong to it, or holds what the log file took away, such as when a crash kept
/// it from being written anew.
fn catch_up(
	log: &mut Log<StateFile, LogFile>,
	keys: &SpaceKeys,
	fields: Fields<'_>,
) -> Result<bool, StoreError> {
	let mark = log.state().storage().ordinary().mark()?;
	if let Some(mark) = &mark
		&& !log.history().goes_with(mark)?
	{
		return Err(StoreError::State(
			"it is ahead of the log file, or does not match it".to_owned(),
		));
	}
	// Nor may it hold a change that a purge took away or that was set aside since, or one that
	// came to add nothing, as one that writes a secret in plain does once its field is known to
	// be secret.
	let since = mark.as_ref();
	let taken_back = (log.history().ignored_since(since)?)
		.into_iter()
		.chain(log.history().set_aside_since(since)?);
	for change in taken_back {
		if log
			.state()
			.storage()
			.ordinary()
			.has_applied(change.hash())?
		{
			return Err(StoreError::State(
				"it holds a change that was purged, was set aside or adds nothing now".to_owned(),
			));
		}
	}
	// The changes the state file takes in go into the indexes too, in the same transaction,
	// unless the indexes are to be built anew, with other fields.
	let indexed = log
		.state()
		.storage()
		.ordinary()
		.indexed_fields()?
		.is_some_and(|built| {
			built.secret == *fields.secret
				&& built.last_writer_wins == *fields.last_writer_wins
				&& built.codes == *fields.codes
				&& built.one_value == *fields.one_value
		});
	// Each change goes into the indexes right after it goes into the state, as the indexes
	// follow the state change by change.
	let mut wrote = false;
	// Those that the log file says are applied come first, before the waiting ones, some of
	// which it may accept now.
	let mut unread = Vec::new();
	for id in log.history().applied_since(since)? {
		if !log.state().storage().ordinary().has_applied(id.hash())? {
			let reapplied = log.reapply(id, keys);
			logged(log, reapplied)?;
			if take_in_indexes(log, fields, indexed)? {
				wrote = true;
			} else {
				unread.extend(log.history().number_of(id)?);
			}
		}
	}
	for parcel in log.history().waiting()? {
		let restored = log.restore(parcel, keys, false);
		logged(log, restored)?;
		wrote |= take_in_indexes(log, fields, indexed)?;
	}
	// Pending changes that changed since may be readable now; the others were not when
	// the state file last caught up, and [`StoredLog::open_changes`] tries them again when
	// keys arrive.
	let pending = log.history().pending_since(since)?;
	let opened = log.open_changes_of(pending, keys);
	logged(log, opened)?;
	wrote |= take_in_indexes(log, fields, indexed)?;
	let last = log.history().last()?;
	if !wrote && last.as_ref() == since {
		return Ok(false);
	}
	// The indexes, which do not take these changes in, are to be built again.
	if !indexed {
		log.state().storage().ordinary().forget_indexed_fields()?;
	}
	mark_state(log, unread)?;
	Ok(true)
}

/// Notes in the state file's transaction how far into the log file it goes now, to its last
/// row, and which of the changes up to there it does not hold: those that are not applied,
/// and those in `unread`, by their numbers, whose payloads the replica can no longer read.
fn mark_state(log: &mut Log<StateFile, LogFile>, unread: Vec<i64>) -> Result<(), StoreError> {
	let Some(last) = log.history().last()? else {
		return Ok(());
	};
	let covered = (log.state().storage().ordinary().mark()?).map_or(0, |mark| mark.change);
	let mut unapplied = log.history().unapplied_after(covered)?;
	unapplied.extend(unread);
	log.storage_mut().set_mark(&last, unapplied)
}

/// Takes the changes whose operations the log just applied into the indexes, unless they
/// are to be built anew, and notes that the state file holds them. Returns whether there
/// were any.
fn take_in_indexes(
	log: &mut Log<StateFile, LogFile>,
	fields: Fields<'_>,
	indexed: bool,
) -> Result<bool, StoreError> {
	let applied = log.take_applied();
	into_indexes(log, fields, &applied, indexed)?;
	Ok(!applied.is_empty())
}

/// Takes the operations of changes that the log applied into the indexes, if `indexed`, and
/// notes that the state file holds them.
fn into_indexes(
	log: &Log<StateFile, LogFile>,
	fields: Fields<'_>,
	applied: &[(ChangeId, Payload)],
	indexed: bool,
) -> Result<(), StoreError> {
	let postings = log.state().storage().ordinary();
	let mut touched = Some(Touched::default());
	for (id, payload) in applied {
		if indexed {
			let of_change = index::apply(log, postings, fields, payload.all_operations())?;
			match (&mut touched, of_change) {
				(Some(touched), Some(of_change)) => touched.join(of_change),
				_ => touched = None,
			}
		}
		postings.note_applied(id.hash())?;
	}
	if indexed {
		gone::mark(log, touched.as_ref())?;
	}
	Ok(())
}

/// What the log did, with its failure to read or write the storage told as the storage's
/// error.
fn logged<T>(
	log: &mut Log<StateFile, LogFile>,
	result: Result<T, LogError>,
) -> Result<T, StoreError> {
	result.map_err(|error| match error {
		LogError::Storage => log.storage_error().unwrap_or(StoreError::Broken),
		error => StoreError::Log(error),
	})
}

/// Checks that the key of a sealed copy opens its start, which a wrong key does not, and leaves
/// the reader at the start.
fn opens(reader: &mut BlobReader<HeldBlob>) -> io::Result<()> {
	let _ = reader.read(&mut [0])?;
	io::Seek::rewind(reader)
}

/// The error for a sealed copy that does not read back.
fn blob_error(error: io::Error) -> StoreError {
	if error.kind() == io::ErrorKind::InvalidData {
		StoreError::DamagedBlob
	} else {
		StoreError::Io(error)
	}
}

/// The wall clock time now, in milliseconds since 1970.
fn wall_now() -> u64 {
	std::time::SystemTime::now()
		.duration_since(std::time::UNIX_EPOCH)
		.map_or(0, |since| {
			u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
		})
}

#[cfg(test)]
mod tests {
	use nibkeep_model::Statement;
	use nibkeep_testkit::{TestRng, millis_at};
	use rusqlite::{Connection, StatementStatus};

	use super::*;

	/// How often a connection ran the statement it keeps prepared; 0 if it keeps none.
	fn runs(connection: &Connection, sql: &str) -> i32 {
		let statement = connection.prepare_cached(sql).expect("prepares");
		statement.get_status(StatementStatus::Run)
	}

	#[test]
	fn no_statement_is_prepared_anew_for_each_change() {
		const CHANGES: usize = 20;
		let mut rng = TestRng::new("statements kept");
		let path = nibkeep_testkit::empty_directory(
			std::env::temp_dir(),
			&format!("nibkeep-store-statements-{}", std::process::id()),
		);
		let id = rng.space_id();
		let keys = SpaceKeys::new(0, rng.key());
		let author = rng.signing_key();
		let storage = nibkeep_testkit::storage_key();
		let mut stored =
			StoredLog::open(&path.join("log.sqlite"), id, &keys, &storage, 3_600_000, [])
				.expect("opens");
		let field: nibkeep_model::FieldName = "org.example.note".parse().expect("a field");
		stored.begin_batch(&keys).expect("begins");
		for number in 0..CHANGES {
			let statement = Statement::new(
				rng.statement_id(),
				rng.entity_id(),
				field.clone(),
				nibkeep_model::Value::Text(format!("note {number}")),
			);
			let wall = millis_at("2026-12-26", 9, 0);
			stored
				.commit(
					&author,
					&keys,
					vec![Operation::assert(statement)],
					wall,
					&mut rng,
				)
				.expect("commits");
		}
		stored.end_batch().expect("commits the batch");
		// The statement that ran longest ago is dropped first, so if one is kept that runs once
		// for each change, all that a change runs are.
		let least = i32::try_from(CHANGES).expect("few") - 1;
		let of_log = runs(&stored.file().connection(), "SAVEPOINT change");
		let of_state = stored.postings().connection().expect("opens");
		let of_state = runs(of_state, "SAVEPOINT change");
		assert!(of_log >= least && of_state >= least, "{of_log}, {of_state}");
		drop(stored);
		let _ = std::fs::remove_dir_all(&path);
	}
}
