//! What a state file reads of the log file beside it: the numbers of changes, by which it names
//! them, and the statements that changes made, whose contents it leaves to the log file once
//! another statement replaced them ([technical design: the state file]).
//!
//! [technical design: the state file]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#75-the-state-file

use std::collections::hash_map::Entry;
use std::collections::{HashMap, VecDeque};
use std::num::NonZeroI64;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use nibkeep_base::cbor;
use nibkeep_base::{EntityId, Hash, SpaceId, StatementId};
use nibkeep_crypto::Key;
use nibkeep_log::{ChangeId, LogError, SpaceKeys, WrappedChangeKey};
use nibkeep_model::{FieldName, Operation, Statement};
use nibkeep_time::Timestamp;
use parking_lot::{Mutex, ReentrantMutex, ReentrantMutexGuard};
use rusqlite::{Connection, OptionalExtension as _};

use crate::damage::{self, Damage};
use crate::rows::{self, ChangeRow, RowChange};
use crate::{StoreError, file};

/// How many changes' IDs and times are kept in memory once they were read: some 4 MB. Every
/// statement read from a state file needs those of its change.
const CHANGES_KEPT: usize = 1 << 16;

/// How many bytes of sealed payloads are kept in memory, opened, for the contents of replaced
/// statements: a file's versions are read one after another, and many of them, such as those of
/// files committed together, came in one change. One larger than that is kept alone.
const PAYLOADS_KEPT: usize = 4 << 20;

/// The changes that a state file names, by their numbers in the log file it goes with.
pub trait Changes: std::fmt::Debug + Send + Sync {
	/// The number of the change whose hash is `change`, if there is one.
	///
	/// # Errors
	///
	/// Returns an error if the changes cannot be read.
	fn number(&self, change: &Hash) -> Result<Option<i64>, StoreError>;

	/// The hash and the time of the change with this number, if there is one.
	///
	/// # Errors
	///
	/// Returns an error if the changes cannot be read.
	fn change(&self, number: i64) -> Result<Option<(Hash, Timestamp)>, StoreError>;

	/// A statement that a change made; `None` if a purge took what the change held. Of several
	/// that `of` fits, which only a faulty replica makes, the one that a state keeps: that with
	/// the smallest encoding.
	///
	/// # Errors
	///
	/// Returns [`StoreError::State`] if the change made none, and an error if the changes
	/// cannot be read.
	fn statement(&self, number: i64, of: Of<'_>) -> Result<Option<Statement>, StoreError>;
}

/// What a state file knows of a statement whose content it asks a change for. A faulty replica
/// may give one ID to several statements of a change, which the rest tells apart.
#[derive(Clone, Copy, Debug)]
pub struct Of<'a> {
	/// Its ID.
	pub id: StatementId,
	/// The entity it describes.
	pub entity: EntityId,
	/// The field it gives a value of.
	pub field: &'a FieldName,
	/// The time of the change it came from, if the change is a purge that stated it again.
	pub from: Option<Timestamp>,
}

impl Of<'_> {
	fn fits(&self, (from, statement): &(Option<Timestamp>, Statement)) -> bool {
		statement.id == self.id
			&& statement.entity == self.entity
			&& statement.field == *self.field
			&& *from == self.from
	}
}

/// The statements that a change made, each with the time of the change it came from, if a purge
/// stated it again.
#[derive(Debug, Default)]
struct Made {
	/// One of each ID.
	by_id: HashMap<StatementId, (Option<Timestamp>, Statement)>,
	/// The others of an ID that the change gave to several, which only a faulty replica does.
	others: Vec<(Option<Timestamp>, Statement)>,
}

impl Made {
	/// Adds what `operations` assert: the change's own, or those that it stated again from a
	/// change made at `from`.
	fn add<'a>(
		&mut self,
		from: Option<Timestamp>,
		operations: impl IntoIterator<Item = &'a Operation>,
	) {
		for operation in operations {
			let Operation::Assert { statement, .. } = operation else {
				continue;
			};
			let made = (from, statement.clone());
			match self.by_id.entry(statement.id) {
				Entry::Vacant(first) => drop(first.insert(made)),
				Entry::Occupied(_) => self.others.push(made),
			}
		}
	}

	/// The one that the state file says the change made, as a state keeps it.
	fn statement(&self, of: Of<'_>) -> Result<Statement, StoreError> {
		let first = self.by_id.get(&of.id).into_iter();
		(first.chain(&self.others))
			.filter(|made| of.fits(made))
			.map(|(_, statement)| statement)
			.min_by(|one, other| cbor::to_vec(*one).cmp(&cbor::to_vec(*other)))
			.cloned()
			.ok_or_else(|| {
				let what = "it names a change that did not make a statement of it";
				StoreError::State(what.to_owned())
			})
	}
}

/// Changes kept in memory, for a state file apart from a log file. Each has the number of its
/// place among them.
#[derive(Debug, Default)]
pub struct MemoryChanges(Mutex<Vec<(Hash, Timestamp, Made)>>);

impl MemoryChanges {
	/// Adds the change whose hash is `change`, made at `at`, unless it was added before, with
	/// its own operations.
	pub fn add<'a>(
		&self,
		change: Hash,
		at: Timestamp,
		operations: impl IntoIterator<Item = &'a Operation>,
	) {
		let mut changes = self.0.lock();
		if changes.iter().all(|(known, ..)| *known != change) {
			let mut made = Made::default();
			made.add(None, operations);
			changes.push((change, at, made));
		}
	}

	/// Adds, to a change that was added, a purge, the operations that it states again from a
	/// change made at `from`.
	pub fn state_again<'a>(
		&self,
		change: Hash,
		from: Timestamp,
		operations: impl IntoIterator<Item = &'a Operation>,
	) {
		let mut changes = self.0.lock();
		if let Some((.., made)) = changes.iter_mut().find(|(known, ..)| *known == change) {
			made.add(Some(from), operations);
		}
	}
}

impl Changes for MemoryChanges {
	fn number(&self, change: &Hash) -> Result<Option<i64>, StoreError> {
		let changes = self.0.lock();
		let place = changes.iter().position(|(known, ..)| known == change);
		Ok(place.and_then(|place| i64::try_from(place + 1).ok()))
	}

	fn change(&self, number: i64) -> Result<Option<(Hash, Timestamp)>, StoreError> {
		let place = usize::try_from(number - 1).ok();
		let changes = self.0.lock();
		let found = place.and_then(|place| changes.get(place));
		Ok(found.map(|(change, at, _)| (*change, *at)))
	}

	fn statement(&self, number: i64, of: Of<'_>) -> Result<Option<Statement>, StoreError> {
		let place = usize::try_from(number - 1).ok();
		let changes = self.0.lock();
		let found = place.and_then(|place| changes.get(place));
		found.map(|(_, _, made)| made.statement(of)).transpose()
	}
}

/// The IDs and times of changes read lately, which do not change once they are committed. Each
/// has a place that its number gives, and takes it from the change that was there: numbers
/// follow one another, so few that are read together share one. Hash maps took five times the
/// memory, and grew by copying themselves whole.
#[derive(Debug, Default)]
struct Read {
	/// As many places as the numbers read so far need, up to [`CHANGES_KEPT`].
	places: Vec<Option<ReadChange>>,
	/// For the first two bytes of an ID, the place of the change read last whose ID begins so,
	/// from 1 on, or 0: none before a change is read, and then one for each two bytes.
	by_id: Vec<u32>,
}

/// A change in its place, with the digest of its ID.
#[derive(Clone, Copy, Debug)]
struct ReadChange {
	number: NonZeroI64,
	id: [u8; 32],
	at: Timestamp,
}

impl Read {
	fn place(number: i64) -> usize {
		usize::try_from(number).unwrap_or(0) % CHANGES_KEPT
	}

	fn first_bytes(id: &[u8; 32]) -> usize {
		usize::from(u16::from_le_bytes([id[0], id[1]]))
	}

	/// The hash and the time of the change with this number, if they are kept.
	fn change(&self, number: i64) -> Option<(Hash, Timestamp)> {
		let read = (*self.places.get(Self::place(number))?)?;
		(read.number.get() == number).then(|| (Hash::from_blake3_digest(&read.id), read.at))
	}

	/// The number of a change, if it is kept.
	fn number(&self, change: &Hash) -> Option<i64> {
		let id = change.digest().try_into().ok()?;
		let place = *self.by_id.get(Self::first_bytes(id))?;
		let read = (*self
			.places
			.get(usize::try_from(place).ok()?.checked_sub(1)?)?)?;
		(Hash::from_blake3_digest(&read.id) == *change).then(|| read.number.get())
	}

	fn keep(&mut self, number: i64, change: &Hash, at: Timestamp) {
		let (Some(number), Ok(id)) = (NonZeroI64::new(number), change.digest().try_into()) else {
			return;
		};
		let place = Self::place(number.get());
		if place >= self.places.len() {
			(self.places).resize((place + 1).next_power_of_two(), None);
		}
		self.places[place] = Some(ReadChange { number, id, at });
		if self.by_id.is_empty() {
			self.by_id = vec![0; 1 << 16];
		}
		self.by_id[Self::first_bytes(&id)] = u32::try_from(place + 1).unwrap_or(0);
	}
}

/// What was read of changes lately, and is kept: their numbers, IDs and times, and the
/// statements that they made.
#[derive(Debug, Default)]
struct Known {
	read: Read,
	/// The changes whose payloads were opened, each with how many bytes its payload has, the
	/// one asked for last at the end.
	made: VecDeque<(i64, usize, Arc<Made>)>,
}

impl Known {
	fn made_by(&mut self, number: i64) -> Option<Arc<Made>> {
		let place = self.made.iter().position(|(known, ..)| *known == number)?;
		let found = self.made.remove(place)?;
		let made = Arc::clone(&found.2);
		self.made.push_back(found);
		Some(made)
	}

	fn keep_made(&mut self, number: i64, bytes: usize, made: Arc<Made>) {
		self.made.push_back((number, bytes, made));
		let mut kept: usize = self.made.iter().map(|(_, bytes, _)| bytes).sum();
		while kept > PAYLOADS_KEPT && self.made.len() > 1 {
			kept -= self.made.pop_front().map_or(0, |(_, bytes, _)| bytes);
		}
	}
}

/// The rows of a log file, as the log and the state file beside it both read them: through one
/// connection, so that the state file sees what a transaction of the log file wrote before it
/// commits. A thread that holds the connection may take it again.
pub(crate) struct LogRows {
	connection: ReentrantMutex<Connection>,
	/// Where the file is, beside which what a program found damaged in it is marked.
	path: PathBuf,
	/// The space, which each change names and no row does.
	space: SpaceId,
	/// The key that tags the changes this replica stores, so that it knows on reading them
	/// that it wrote them, and need not check their signatures again.
	pub(crate) tags: Key,
	/// How many changes were read, and checked, since the file was opened.
	read: AtomicUsize,
	/// The space keys that open the changes' payloads, as far as the log was given them,
	/// without any key of secrets.
	keys: Mutex<Option<Arc<SpaceKeys>>>,
	known: Mutex<Known>,
}

impl std::fmt::Debug for LogRows {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("LogRows").finish_non_exhaustive()
	}
}

impl LogRows {
	pub(crate) fn new(connection: Connection, path: &Path, space: SpaceId, tags: Key) -> Self {
		Self {
			connection: ReentrantMutex::new(connection),
			path: path.to_owned(),
			space,
			tags,
			read: AtomicUsize::new(0),
			keys: Mutex::new(None),
			known: Mutex::default(),
		}
	}

	/// The connection to the file.
	pub(crate) fn connection(&self) -> ReentrantMutexGuard<'_, Connection> {
		self.connection.lock()
	}

	/// Where the file is.
	pub(crate) fn path(&self) -> &Path {
		&self.path
	}

	/// How many changes were read, and checked against their tags, since the file was opened.
	pub(crate) fn changes_read(&self) -> usize {
		self.read.load(Ordering::Relaxed)
	}

	/// Counts a change that was read.
	pub(crate) fn count_read(&self) {
		self.read.fetch_add(1, Ordering::Relaxed);
	}

	/// Takes the space keys that a call to the log gave, by which the contents of replaced
	/// statements are read, and returns whether they are others than before.
	pub(crate) fn learn(&self, keys: &SpaceKeys) -> bool {
		let mut known = self.keys.lock();
		if (known.as_ref()).is_some_and(|known| known.has_same_space_keys(keys)) {
			return false;
		}
		let mut keys = keys.clone();
		keys.forget_secrets();
		*known = Some(Arc::new(keys));
		true
	}

	/// The space keys that [`LogRows::learn`] took.
	pub(crate) fn known_keys(&self) -> Option<Arc<SpaceKeys>> {
		self.keys.lock().clone()
	}

	/// Forgets what was read and kept of changes: once a part of a transaction is left out,
	/// whose numbers other changes then get, or another program may have purged one.
	pub(crate) fn forget(&self) {
		*self.known.lock() = Known::default();
	}

	/// Turns a database error into a store error, as [`file::database`] does, and notes damage
	/// that it tells of, for a repair ([`crate::damage`]).
	pub(crate) fn failed(&self, error: rusqlite::Error) -> StoreError {
		let error = file::database(error);
		if error.is_log_damage() {
			damage::note(&self.path, Damage::Log);
		}
		error
	}

	/// The error for damage that a read found in the file, noted for a repair.
	pub(crate) fn damaged(&self, what: impl Into<String>) -> StoreError {
		damage::note(&self.path, Damage::Log);
		StoreError::Damaged(what.into())
	}

	/// What a read gave, with damage that it found noted for a repair.
	pub(crate) fn noted<T>(&self, read: Result<T, StoreError>) -> Result<T, StoreError> {
		if let Err(error) = &read
			&& error.is_log_damage()
		{
			damage::note(&self.path, Damage::Log);
		}
		read
	}

	/// Puts a change together from its row, checked against its tag and its ID, with its sealed
	/// payload and recipe if the replica has them.
	pub(crate) fn change_in(&self, row: &ChangeRow) -> Result<RowChange, StoreError> {
		self.count_read();
		self.noted(row.change(&self.connection(), self.space).and_then(|read| {
			file::check_change(&self.tags, &cbor::to_vec(&read.change), &row.tag)?;
			if read.change.id().hash().digest() != row.id {
				return Err(StoreError::Damaged(
					"a stored change does not have its ID".to_owned(),
				));
			}
			Ok(read)
		}))
	}

	/// The number of an accepted change.
	pub(crate) fn number_of(&self, id: ChangeId) -> Result<Option<i64>, StoreError> {
		rows::number_of(&self.connection(), id).map_err(|error| self.failed(error))
	}

	/// The wrapped keys of an accepted change: the one in its row, or else those stored beside
	/// it.
	pub(crate) fn keys_in(
		&self,
		id: ChangeId,
		row: &ChangeRow,
	) -> Result<Vec<WrappedChangeKey>, StoreError> {
		match self.noted(row.key(id))? {
			Some(key) => Ok(vec![key]),
			None => self.keys_of(&id.hash().to_multihash()),
		}
	}

	/// The wrapped keys stored beside a change, known by the bytes of its ID: those of a change
	/// that waits, and of an accepted one whose row does not hold its one key.
	pub(crate) fn keys_of(&self, change: &[u8]) -> Result<Vec<WrappedChangeKey>, StoreError> {
		let connection = self.connection();
		let mut query = connection
			.prepare_cached("SELECT wrapped_key FROM change_keys WHERE change = ?1")
			.map_err(|error| self.failed(error))?;
		let rows = query
			.query_map([change], |row| row.get::<_, Vec<u8>>(0))
			.map_err(|error| self.failed(error))?;
		let mut keys = Vec::new();
		for row in rows {
			let encoded = row.map_err(|error| self.failed(error))?;
			keys.push(
				self.noted(cbor::from_slice(&encoded).map_err(|error| {
					StoreError::Damaged(format!("a stored change key: {error}"))
				}))?,
			);
		}
		Ok(keys)
	}

	/// The statements that the change with this number made, from its payload; `None` if a purge
	/// took that.
	fn made_by(&self, number: i64) -> Result<Option<Arc<Made>>, StoreError> {
		if let Some(made) = self.known.lock().made_by(number) {
			return Ok(Some(made));
		}
		let row = rows::at(&self.connection(), number).map_err(|error| self.failed(error))?;
		let Some(row) = row else {
			return Err(StoreError::State(
				"it names a change that the log file does not hold".to_owned(),
			));
		};
		let RowChange {
			change, payload, ..
		} = self.change_in(&row)?;
		let Some(payload) = payload else {
			return Ok(None);
		};
		let candidates = self.keys_in(change.id(), &row)?;
		let opened = {
			let keys = self.keys.lock();
			let Some(keys) = keys.as_ref() else {
				return Err(LogError::UnknownEpoch(change.epoch()).into());
			};
			change.open_with_any(&payload, &candidates, keys)?
		};
		let Some(opened) = opened else {
			return Err(self.damaged("the key of an applied change is missing"));
		};
		let mut made = Made::default();
		made.add(None, &opened.operations);
		for (source, restated) in &opened.restated {
			// One whose source is not known is not applied either.
			let source = self.number_of(*source)?.map(|source| self.change(source));
			if let Some((_, from)) = source.transpose()?.flatten() {
				made.add(Some(from), &restated.operations);
			}
		}
		let made = Arc::new(made);
		(self.known.lock()).keep_made(number, payload.byte_len(), Arc::clone(&made));
		Ok(Some(made))
	}
}

impl Changes for LogRows {
	fn number(&self, change: &Hash) -> Result<Option<i64>, StoreError> {
		if let Some(number) = self.known.lock().read.number(change) {
			return Ok(Some(number));
		}
		let Some(number) = self.number_of(ChangeId::from_hash(*change))? else {
			return Ok(None);
		};
		// Its time comes with it, for what is read next.
		self.change(number)?;
		Ok(Some(number))
	}

	fn change(&self, number: i64) -> Result<Option<(Hash, Timestamp)>, StoreError> {
		if let Some(known) = self.known.lock().read.change(number) {
			return Ok(Some(known));
		}
		let found: Option<(Vec<u8>, i64, u32)> = self
			.connection()
			.prepare_cached("SELECT id, millis, counter FROM changes WHERE n = ?1")
			.and_then(|mut query| {
				query
					.query_row([number], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
					.optional()
			})
			.map_err(|error| self.failed(error))?;
		let Some((id, millis, counter)) = found else {
			return Ok(None);
		};
		let change = self.noted(rows::digest(&id))?;
		let at = Timestamp::new(millis.cast_unsigned(), counter);
		self.known.lock().read.keep(number, &change, at);
		Ok(Some((change, at)))
	}

	fn statement(&self, number: i64, of: Of<'_>) -> Result<Option<Statement>, StoreError> {
		self.made_by(number)?
			.map(|made| made.statement(of))
			.transpose()
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn changes_read_are_kept_until_others_take_their_places() {
		let id = |number: i64| Hash::of(&number.to_be_bytes());
		let at = |number: i64| Timestamp::new(number.unsigned_abs(), 7);
		let mut read = Read::default();
		assert_eq!((read.change(1), read.number(&id(1))), (None, None));
		let kept = i64::try_from(CHANGES_KEPT).expect("a small number");
		for number in [1, 2, 3, 1_000, kept - 1] {
			read.keep(number, &id(number), at(number));
		}
		for number in [1, 2, 3, 1_000, kept - 1] {
			assert_eq!(read.change(number), Some((id(number), at(number))));
			assert_eq!(read.number(&id(number)), Some(number));
		}
		assert_eq!((read.change(4), read.number(&id(4))), (None, None));
		// The place of the second goes to another, by its number and by its ID.
		read.keep(kept + 2, &id(kept + 2), at(kept + 2));
		assert_eq!((read.change(2), read.number(&id(2))), (None, None));
		assert_eq!(read.number(&id(kept + 2)), Some(kept + 2));
		assert_eq!(read.places.len(), CHANGES_KEPT);
		assert!(size_of::<Option<ReadChange>>() <= 56);
	}

	#[test]
	fn two_changes_whose_ids_begin_alike_are_told_apart() {
		let id = |last: u8| {
			let mut digest = [5; 32];
			digest[31] = last;
			Hash::from_blake3_digest(&digest)
		};
		let mut read = Read::default();
		read.keep(1, &id(1), Timestamp::new(1, 0));
		read.keep(2, &id(2), Timestamp::new(2, 0));
		assert_eq!(read.number(&id(2)), Some(2));
		assert_eq!(read.number(&id(1)), None, "it is looked up again");
		assert_eq!(read.change(1), Some((id(1), Timestamp::new(1, 0))));
	}
}
