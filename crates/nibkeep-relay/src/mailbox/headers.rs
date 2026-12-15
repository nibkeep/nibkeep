//! A log's header log, kept in the mailboxes' database: [`SqlHeaderStore`].

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::rc::Rc;

use nibkeep_base::cbor::{self, FromCbor, ToCbor};
use nibkeep_base::{ChangeId, StatementId};
use nibkeep_log::{Change, HeaderStore, Rejection, SealedPayload, Uploader, WaitingChange};
use rusqlite::types::{Type, Value};
use rusqlite::{Connection, OptionalExtension as _, params};

/// The walk of [`HeaderStore::ancestors_among`] in one query: from the changes `?2` down
/// their parents, no deeper than `?3`, of which those among `?4`. Each change is visited
/// once. `CROSS JOIN` keeps the order of the joins, from each change to its parents: else
/// the planner may read every parent of the log at each step.
const ANCESTORS_AMONG: &str = "
WITH RECURSIVE walk (id, depth) AS (
	SELECT id, depth FROM accepted WHERE log = ?1 AND id IN rarray(?2)
	UNION
	SELECT a.id, a.depth FROM walk AS w
	CROSS JOIN parents AS p ON p.log = ?1 AND p.child = w.id
	CROSS JOIN accepted AS a ON a.log = ?1 AND a.id = p.parent
	WHERE w.depth > ?3 AND a.depth >= ?3
)
SELECT id FROM walk WHERE id IN rarray(?4)";

/// The header log of one log of a mailbox, in the tables of a transaction that the caller
/// holds. It counts the bytes that it adds and removes, so that the mailbox's use follows.
pub(super) struct SqlHeaderStore<'c> {
	db: &'c Connection,
	log: i64,
	/// The bytes of headers and payloads added, less those removed.
	pub(super) delta: i64,
}

impl<'c> SqlHeaderStore<'c> {
	pub(super) const fn new(db: &'c Connection, log: i64) -> Self {
		Self { db, log, delta: 0 }
	}
}

/// What the database holds, decoded as what it should be.
pub(super) fn decoded<T: FromCbor>(bytes: &[u8]) -> rusqlite::Result<T> {
	cbor::from_slice(bytes)
		.map_err(|error| rusqlite::Error::FromSqlConversionFailure(0, Type::Blob, Box::new(error)))
}

/// IDs as the database keeps them, as one parameter of `rarray`.
fn array(ids: impl IntoIterator<Item = ChangeId>) -> Rc<Vec<Value>> {
	Rc::new(ids.into_iter().map(|id| Value::Blob(bytes(&id))).collect())
}

/// An ID as the database keeps it.
pub(super) fn bytes<T: ToCbor + ?Sized>(value: &T) -> Vec<u8> {
	cbor::to_vec(value)
}

fn length(bytes: &[u8]) -> i64 {
	i64::try_from(bytes.len()).unwrap_or(i64::MAX)
}

impl HeaderStore for SqlHeaderStore<'_> {
	type Error = rusqlite::Error;

	fn accepted(&self, id: ChangeId) -> rusqlite::Result<Option<Cow<'_, Change>>> {
		let header: Option<Vec<u8>> = self
			.db
			.prepare_cached("SELECT header FROM accepted WHERE log = ?1 AND id = ?2")?
			.query_row(params![self.log, bytes(&id)], |row| row.get(0))
			.optional()?;
		header
			.map(|header| decoded::<Change>(&header).map(Cow::Owned))
			.transpose()
	}

	fn depth(&self, id: ChangeId) -> rusqlite::Result<Option<u64>> {
		self.db
			.prepare_cached("SELECT depth FROM accepted WHERE log = ?1 AND id = ?2")?
			.query_row(params![self.log, bytes(&id)], |row| row.get(0))
			.optional()
	}

	fn parents(&self, id: ChangeId) -> rusqlite::Result<Option<Vec<ChangeId>>> {
		if self.depth(id)?.is_none() {
			return Ok(None);
		}
		let mut statement = self
			.db
			.prepare_cached("SELECT parent FROM parents WHERE log = ?1 AND child = ?2")?;
		let parents = statement
			.query_map(params![self.log, bytes(&id)], |row| {
				row.get::<_, Vec<u8>>(0)
			})?
			.map(|parent| decoded(&parent?))
			.collect::<rusqlite::Result<Vec<ChangeId>>>()?;
		Ok(Some(parents))
	}

	/// In one query, whose walk stops at the shallowest of `among`: a purge that names a
	/// shallow change holds the database for that one statement, not for a round of queries
	/// for each change on the way.
	fn ancestors_among(
		&self,
		from: &[ChangeId],
		among: &BTreeSet<ChangeId>,
	) -> rusqlite::Result<BTreeSet<ChangeId>> {
		let among = array(among.iter().copied());
		let floor: Option<u64> = self
			.db
			.prepare_cached("SELECT MIN(depth) FROM accepted WHERE log = ?1 AND id IN rarray(?2)")?
			.query_row(params![self.log, among], |row| row.get(0))?;
		let Some(floor) = floor else {
			return Ok(BTreeSet::new());
		};
		let mut query = self.db.prepare_cached(ANCESTORS_AMONG)?;
		query
			.query_map(
				params![self.log, array(from.iter().copied()), floor, among],
				|row| row.get::<_, Vec<u8>>(0),
			)?
			.map(|id| decoded(&id?))
			.collect()
	}

	fn sealing(&self, statement: StatementId) -> rusqlite::Result<Vec<ChangeId>> {
		let mut query = self
			.db
			.prepare_cached("SELECT change FROM sealing WHERE log = ?1 AND statement = ?2")?;
		query
			.query_map(params![self.log, statement.as_bytes()], |row| {
				row.get::<_, Vec<u8>>(0)
			})?
			.map(|change| decoded(&change?))
			.collect()
	}

	fn accept(&mut self, change: &Change, depth: u64) -> rusqlite::Result<()> {
		let id = bytes(&change.id());
		let header = cbor::to_vec(change);
		let inserted = self
			.db
			.prepare_cached(
				"INSERT OR IGNORE INTO accepted (log, id, header, depth, millis, author)
				VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
			)?
			.execute(params![
				self.log,
				id,
				header,
				depth,
				change.timestamp().millis(),
				change.author().as_bytes(),
			])?;
		if inserted == 0 {
			return Ok(());
		}
		self.delta += length(&header);
		let mut parents = self.db.prepare_cached(
			"INSERT OR IGNORE INTO parents (log, child, parent) VALUES (?1, ?2, ?3)",
		)?;
		for parent in change.parents() {
			parents.execute(params![self.log, id, bytes(parent)])?;
		}
		let mut sealing = self.db.prepare_cached(
			"INSERT OR IGNORE INTO sealing (log, statement, change) VALUES (?1, ?2, ?3)",
		)?;
		for statement in change.sealed().keys() {
			sealing.execute(params![self.log, statement.as_bytes(), id])?;
		}
		Ok(())
	}

	fn rejection(&self, id: ChangeId) -> rusqlite::Result<Option<Rejection>> {
		let code: Option<u8> = self
			.db
			.prepare_cached("SELECT why FROM rejected WHERE log = ?1 AND id = ?2")?
			.query_row(params![self.log, bytes(&id)], |row| row.get(0))
			.optional()?;
		// A reason that this version does not know still rejects.
		Ok(code.map(|code| Rejection::from_code(code).unwrap_or(Rejection::RejectedParent)))
	}

	fn reject(&mut self, id: ChangeId, why: Rejection) -> rusqlite::Result<()> {
		self.db
			.prepare_cached("INSERT OR REPLACE INTO rejected (log, id, why) VALUES (?1, ?2, ?3)")?
			.execute(params![self.log, bytes(&id), why.code()])?;
		Ok(())
	}

	fn waiting(&self, id: ChangeId) -> rusqlite::Result<Option<Cow<'_, WaitingChange>>> {
		let row: Option<(Vec<u8>, Vec<u8>, u64)> = self
			.db
			.prepare_cached(
				"SELECT header, uploader, since FROM waiting WHERE log = ?1 AND id = ?2",
			)?
			.query_row(params![self.log, bytes(&id)], |row| {
				Ok((row.get(0)?, row.get(1)?, row.get(2)?))
			})
			.optional()?;
		row.map(|(header, uploader, since)| {
			Ok(Cow::Owned(WaitingChange {
				change: decoded(&header)?,
				uploader: Uploader(uploader.as_slice().try_into().map_err(|_| {
					rusqlite::Error::FromSqlConversionFailure(
						1,
						Type::Blob,
						"an uploader that is not 32 bytes".into(),
					)
				})?),
				since,
			}))
		})
		.transpose()
	}

	fn wait(&mut self, waiting: &WaitingChange) -> rusqlite::Result<()> {
		let change = &waiting.change;
		let id = bytes(&change.id());
		let mut deepest = 0_u64;
		for parent in change.parents() {
			let depth: Option<u64> = self
				.db
				.prepare_cached(
					"SELECT depth FROM accepted WHERE log = ?1 AND id = ?2
					UNION ALL SELECT depth FROM waiting WHERE log = ?1 AND id = ?2",
				)?
				.query_row(params![self.log, bytes(parent)], |row| row.get(0))
				.optional()?;
			deepest = deepest.max(depth.unwrap_or(0));
		}
		let header = cbor::to_vec(change);
		let inserted = self
			.db
			.prepare_cached(
				"INSERT OR IGNORE INTO waiting
				(log, id, header, depth, millis, author, uploader, since)
				VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
			)?
			.execute(params![
				self.log,
				id,
				header,
				deepest + 1,
				change.timestamp().millis(),
				change.author().as_bytes(),
				waiting.uploader.0,
				waiting.since,
			])?;
		if inserted == 0 {
			return Ok(());
		}
		self.delta += length(&header);
		let mut on = self.db.prepare_cached(
			"INSERT OR IGNORE INTO waiting_on (log, parent, child) VALUES (?1, ?2, ?3)",
		)?;
		for parent in change.parents() {
			on.execute(params![self.log, bytes(parent), id])?;
		}
		Ok(())
	}

	fn unwait(&mut self, id: ChangeId) -> rusqlite::Result<Option<WaitingChange>> {
		let Some(waiting) = self.waiting(id)?.map(Cow::into_owned) else {
			return Ok(None);
		};
		let key = bytes(&id);
		self.db
			.prepare_cached("DELETE FROM waiting WHERE log = ?1 AND id = ?2")?
			.execute(params![self.log, key])?;
		self.db
			.prepare_cached("DELETE FROM waiting_on WHERE log = ?1 AND child = ?2")?
			.execute(params![self.log, key])?;
		self.delta -= length(&cbor::to_vec(&waiting.change));
		Ok(Some(waiting))
	}

	fn waiting_on(&self, parent: ChangeId) -> rusqlite::Result<Vec<ChangeId>> {
		let mut query = self
			.db
			.prepare_cached("SELECT child FROM waiting_on WHERE log = ?1 AND parent = ?2")?;
		let children = query
			.query_map(params![self.log, bytes(&parent)], |row| {
				row.get::<_, Vec<u8>>(0)
			})?
			.map(|child| decoded(&child?))
			.collect::<rusqlite::Result<BTreeSet<ChangeId>>>()?;
		Ok(children.into_iter().collect())
	}

	fn waiting_from(&self, uploader: Uploader) -> rusqlite::Result<usize> {
		self.db
			.prepare_cached("SELECT COUNT(*) FROM waiting WHERE log = ?1 AND uploader = ?2")?
			.query_row(params![self.log, uploader.0], |row| row.get(0))
	}

	fn waiting_until(&self, until: u64) -> rusqlite::Result<Vec<ChangeId>> {
		let mut query = self.db.prepare_cached(
			"SELECT id FROM waiting WHERE log = ?1 AND since <= ?2 ORDER BY since, id",
		)?;
		query
			.query_map(params![self.log, until], |row| row.get::<_, Vec<u8>>(0))?
			.map(|id| decoded(&id?))
			.collect()
	}

	fn payload(&self, id: ChangeId) -> rusqlite::Result<Option<Cow<'_, SealedPayload>>> {
		let payload: Option<Vec<u8>> = self
			.db
			.prepare_cached("SELECT payload FROM payloads WHERE log = ?1 AND id = ?2")?
			.query_row(params![self.log, bytes(&id)], |row| row.get(0))
			.optional()?;
		payload
			.map(|payload| decoded(&payload).map(Cow::Owned))
			.transpose()
	}

	fn has_payload(&self, id: ChangeId) -> rusqlite::Result<bool> {
		self.db
			.prepare_cached("SELECT EXISTS (SELECT 1 FROM payloads WHERE log = ?1 AND id = ?2)")?
			.query_row(params![self.log, bytes(&id)], |row| row.get(0))
	}

	fn keep_payload(&mut self, id: ChangeId, payload: &SealedPayload) -> rusqlite::Result<()> {
		let encoded = cbor::to_vec(payload);
		let inserted = self
			.db
			.prepare_cached(
				"INSERT OR IGNORE INTO payloads (log, id, payload) VALUES (?1, ?2, ?3)",
			)?
			.execute(params![self.log, bytes(&id), encoded])?;
		if inserted > 0 {
			self.delta += length(&encoded);
		}
		Ok(())
	}

	fn drop_payload(&mut self, id: ChangeId) -> rusqlite::Result<()> {
		let key = bytes(&id);
		let size: Option<i64> = self
			.db
			.prepare_cached("SELECT LENGTH(payload) FROM payloads WHERE log = ?1 AND id = ?2")?
			.query_row(params![self.log, key], |row| row.get(0))
			.optional()?;
		if let Some(size) = size {
			self.db
				.prepare_cached("DELETE FROM payloads WHERE log = ?1 AND id = ?2")?
				.execute(params![self.log, key])?;
			self.delta -= size;
		}
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use std::collections::BTreeMap;
	use std::time::Instant;

	use nibkeep_base::Hash;
	use nibkeep_testkit::TestRng;

	use super::*;

	/// A change's ID by its number.
	fn id(number: usize) -> ChangeId {
		ChangeId::from_hash(Hash::of(&number.to_be_bytes()))
	}

	/// A log whose changes have the parents that `parents` gives by their numbers, kept in
	/// the tables as an accepted log keeps them, with their depths; and the parents, by ID.
	fn log(parents: &[Vec<usize>]) -> (Connection, BTreeMap<ChangeId, Vec<ChangeId>>) {
		let mut db = Connection::open_in_memory().expect("opens");
		rusqlite::vtab::array::load_module(&db).expect("loads");
		super::super::schema::prepare(&mut db)
			.expect("prepares")
			.expect("a new database");
		let transaction = db.transaction().expect("begins");
		let mut depths: Vec<u64> = Vec::with_capacity(parents.len());
		let mut by_id = BTreeMap::new();
		for (number, of) in parents.iter().enumerate() {
			let depth = 1 + of.iter().map(|&parent| depths[parent]).max().unwrap_or(0);
			depths.push(depth);
			transaction
				.execute(
					"INSERT INTO accepted (log, id, header, depth, millis, author)
					VALUES (1, ?1, x'', ?2, 0, x'')",
					params![bytes(&id(number)), depth],
				)
				.expect("inserts");
			for &parent in of {
				transaction
					.execute(
						"INSERT INTO parents (log, child, parent) VALUES (1, ?1, ?2)",
						params![bytes(&id(number)), bytes(&id(parent))],
					)
					.expect("inserts");
			}
			by_id.insert(id(number), of.iter().map(|&parent| id(parent)).collect());
		}
		transaction.commit().expect("commits");
		(db, by_id)
	}

	/// What the walk must find: those of `among` that are one of `from` or an ancestor.
	fn expected(
		parents: &BTreeMap<ChangeId, Vec<ChangeId>>,
		from: &[ChangeId],
		among: &BTreeSet<ChangeId>,
	) -> BTreeSet<ChangeId> {
		let mut seen = BTreeSet::new();
		let mut next = from.to_vec();
		while let Some(change) = next.pop() {
			if seen.insert(change) {
				next.extend(parents.get(&change).into_iter().flatten().copied());
			}
		}
		seen.intersection(among).copied().collect()
	}

	/// A number below `below`, from the test's random bytes.
	fn below(rng: &mut TestRng, below: usize) -> usize {
		usize::try_from(u64::from_be_bytes(rng.bytes()) % below as u64).expect("small")
	}

	#[test]
	fn the_walk_in_one_query_finds_what_a_walk_by_parents_finds() {
		let mut rng = TestRng::new("ancestors among");
		// Branches that merge now and then, as a log's do.
		let mut parents: Vec<Vec<usize>> = vec![Vec::new()];
		for number in 1..600 {
			let mut of: BTreeSet<usize> = BTreeSet::new();
			for _ in 0..=below(&mut rng, 3) {
				of.insert(number - 1 - below(&mut rng, number.min(8)));
			}
			parents.push(of.into_iter().collect());
		}
		let (db, by_id) = log(&parents);
		let store = SqlHeaderStore::new(&db, 1);
		for _ in 0..200 {
			let from: Vec<ChangeId> = (0..=below(&mut rng, 3))
				.map(|_| id(below(&mut rng, parents.len())))
				.collect();
			let mut among: BTreeSet<ChangeId> = (0..=below(&mut rng, 6))
				.map(|_| id(below(&mut rng, parents.len())))
				.collect();
			// One the log does not hold, which is never found.
			among.insert(id(parents.len() + 1));
			assert_eq!(
				store.ancestors_among(&from, &among).expect("walks"),
				expected(&by_id, &from, &among),
				"from {from:?} among {among:?}"
			);
		}
		assert_eq!(
			store
				.ancestors_among(&[id(5)], &BTreeSet::from([id(parents.len() + 1)]))
				.expect("walks"),
			BTreeSet::new()
		);
	}

	/// The check of a purge, at the head of a log of 100,000 changes, that names a change on
	/// another branch near the first: the walk covers the log. Run with `--ignored
	/// --nocapture` to see the times, the walk in one query against one by parents, query
	/// after query, as the header log does by default.
	#[test]
	#[ignore = "a measure, which takes a while"]
	fn a_purge_check_on_a_log_of_a_hundred_thousand_changes() {
		const CHANGES: usize = 100_000;
		// A line of changes, with one beside the second.
		let mut parents: Vec<Vec<usize>> = vec![Vec::new(), vec![0], vec![0]];
		for number in 3..CHANGES {
			parents.push(vec![number - 1]);
		}
		let (db, _) = log(&parents);
		let store = SqlHeaderStore::new(&db, 1);
		let from = [id(CHANGES - 1)];
		let among = BTreeSet::from([id(1)]);
		let begun = Instant::now();
		let found = store.ancestors_among(&from, &among).expect("walks");
		let one_query = begun.elapsed();
		assert!(found.is_empty());
		// The default walk: a depth and the parents of each change, by queries.
		let begun = Instant::now();
		let floor = store.depth(id(1)).expect("reads").expect("held");
		let mut next = from.to_vec();
		let mut seen = BTreeSet::new();
		while let Some(change) = next.pop() {
			if seen.insert(change)
				&& store
					.depth(change)
					.expect("reads")
					.is_some_and(|depth| depth > floor)
			{
				next.extend(store.parents(change).expect("reads").into_iter().flatten());
			}
		}
		let by_parents = begun.elapsed();
		println!(
			"{CHANGES} changes: one query {one_query:?}, query by query {by_parents:?}, {} visited",
			seen.len()
		);
	}
}
