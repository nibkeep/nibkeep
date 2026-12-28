//! What still reads of a damaged database, read through a connection of its own, for a repair:
//! the rows of a table one by one, past those that do not read, and with them the changes of a
//! damaged log file ([`crate::StoredLog::repair`]).

use std::path::Path;

use nibkeep_base::cbor::{self, FromCbor};
use nibkeep_base::{Hash, SpaceId, StatementId};
use nibkeep_log::{Change, Parcel, WrappedBlobKey, WrappedChangeKey, WrappedKey};
use rusqlite::types::Value;
use rusqlite::{Connection, OpenFlags, OptionalExtension as _, Row};

use crate::StoreError;
use crate::file::{
	BUSY_TIMEOUT, DEVICE_TABLES, VERSION_1, database, hash, payload_from, recipe_from, statement_id,
};
use crate::{rows, version1};

/// How many numbers in a row, at which nothing reads, are passed over one by one, before the
/// search for the next row that reads goes twice as far each time.
const PASSED_OVER: u32 = 10_000;

/// The rows that read of a table that numbers them, in the order of their numbers, which `next`
/// finds: the first row from a number on, with its number. So damage in one part of the table
/// leaves the others readable, and no damaged number, however large, keeps the search going.
pub(crate) fn past_damage<T>(
	mut next: impl FnMut(i64) -> rusqlite::Result<Option<(i64, T)>>,
) -> impl Iterator<Item = (i64, T)> {
	let (mut from, mut misses, mut ended) = (1_i64, 0_u32, false);
	std::iter::from_fn(move || {
		while !ended {
			// The search starts at the next number: one for what comes after the last row would
			// read that row again, which may be on a damaged page.
			match next(from) {
				// A row that is not past the last ends it, as it would loop.
				Ok(Some((n, row))) if n >= from => {
					misses = 0;
					match n.checked_add(1) {
						Some(further) => from = further,
						None => ended = true,
					}
					return Some((n, row));
				}
				Ok(_) => ended = true,
				Err(_) => {
					let step = 1_i64 << misses.saturating_sub(PASSED_OVER).min(62);
					misses += 1;
					match from.checked_add(step) {
						Some(further) => from = further,
						None => ended = true,
					}
				}
			}
		}
		None
	})
}

/// How a log file keeps its changes, by its version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Layout {
	/// Version 1: each change whole.
	Whole,
	/// Version 2: each accepted change taken apart, and those that wait beside them.
	Apart,
}

impl Layout {
	/// That of the log file behind `connection`.
	pub(crate) fn of(connection: &Connection) -> rusqlite::Result<Self> {
		let version: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
		Ok(if version == VERSION_1 {
			Self::Whole
		} else {
			Self::Apart
		})
	}
}

/// Where a change is in a log file.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Place {
	/// An accepted change, by when it was made, and by its number.
	Accepted(i64, i64, i64),
	/// In a file of version 1, one that waits for its parents, by its number.
	Waiting(i64),
	/// One that waits for its parents, by its ID.
	Beside(Vec<u8>),
}

/// The change at a place of a log file behind `connection`, of the space `space`, with its
/// sealed payload and wrapped keys as far as they read, if it goes together. Neither its tag nor
/// its ID need check out: whoever asks checks all of it, as what comes from another replica.
pub(crate) fn change_at(
	connection: &Connection,
	layout: Layout,
	space: SpaceId,
	place: &Place,
) -> Option<Parcel> {
	let (change, payload, recipe) = match (layout, place) {
		(Layout::Whole, Place::Accepted(.., n) | Place::Waiting(n)) => {
			let (change, payload) = version1::change(connection, *n)?;
			(change, payload, None)
		}
		(Layout::Apart, Place::Accepted(.., n)) => {
			let row = rows::at(connection, *n).ok()??;
			let rows::RowChange {
				change,
				payload,
				recipe,
			} = row.change(connection, space).ok()?;
			if let Ok(Some(key)) = row.key(change.id()) {
				return Some(Parcel {
					change,
					payload,
					recipe,
					keys: vec![key],
				});
			}
			(change, payload, recipe)
		}
		(Layout::Apart, Place::Beside(id)) => {
			let (encoded, payload, recipe): (Vec<u8>, _, _) = connection
				.prepare_cached("SELECT change, payload, recipe FROM waiting WHERE id = ?1")
				.and_then(|mut query| {
					query.query_row([id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
				})
				.ok()?;
			let change: Change = cbor::from_slice(&encoded).ok()?;
			let payload = payload_from(payload).ok().flatten();
			(change, payload, recipe_from(recipe).ok().flatten())
		}
		_ => return None,
	};
	// A payload that is not its change's comes again from another replica, and so does a
	// recipe.
	let payload = payload.filter(|payload| payload.hash() == *change.payload_hash());
	let recipe = recipe.filter(|recipe| Some(recipe.name()) == change.recipe());
	let keys = decoded::<WrappedChangeKey>(
		connection,
		"SELECT wrapped_key FROM change_keys WHERE change = ?1",
		&change.id().hash().to_multihash(),
	);
	Some(Parcel {
		change,
		payload,
		recipe,
		keys: keys.into_iter().map(|(_, key)| key).collect(),
	})
}

/// The values of the first column that a query gives that decode as a `T`, with its second
/// column, if it has one: with `parameter` for its parameter, unless that is empty. It reads in
/// order up to the first row that fails.
fn decoded<T: FromCbor>(
	connection: &Connection,
	sql: &str,
	parameter: &[u8],
) -> Vec<(Option<Vec<u8>>, T)> {
	let Ok(mut query) = connection.prepare_cached(sql) else {
		return Vec::new();
	};
	let columns = query.column_count();
	let read = |row: &Row<'_>| -> rusqlite::Result<(Vec<u8>, Option<Vec<u8>>)> {
		Ok((
			row.get(0)?,
			if columns > 1 { Some(row.get(1)?) } else { None },
		))
	};
	let rows = if parameter.is_empty() {
		query.query_map([], read)
	} else {
		query.query_map([parameter], read)
	};
	let Ok(rows) = rows else {
		return Vec::new();
	};
	rows.map_while(Result::ok)
		.filter_map(|(encoded, other)| Some((other, cbor::from_slice(&encoded).ok()?)))
		.collect()
}

/// What still reads of a damaged log file, through a connection of its own.
pub(crate) struct Salvage {
	connection: Connection,
	layout: Layout,
	space: SpaceId,
}

impl Salvage {
	/// Opens the log file of `space` at `path` without checking that it is a log file. Opening
	/// may move what its write-ahead log holds into it, as [`Salvage::empty_wal`] does before it
	/// is replaced.
	pub(crate) fn open(path: &Path, space: SpaceId) -> Result<Self, StoreError> {
		let connection = Connection::open_with_flags(
			path,
			OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
		)
		.map_err(database)?;
		connection.busy_timeout(BUSY_TIMEOUT).map_err(database)?;
		// Of a file whose version does not read, nothing does.
		let layout = Layout::of(&connection).unwrap_or(Layout::Apart);
		Ok(Self {
			connection,
			layout,
			space,
		})
	}

	/// The connection, for what reads a file that is not damaged.
	pub(crate) const fn connection(&self) -> &Connection {
		&self.connection
	}

	/// Where the changes are that the file holds, in the order that it says they were made in,
	/// those that wait for their parents last, so that parents come before their children, unless
	/// the file is wrong there too. The rows that do not read come again from other replicas.
	pub(crate) fn places(&self) -> Vec<Place> {
		let sql = match self.layout {
			Layout::Whole => {
				"SELECT sequence, millis, counter FROM changes WHERE sequence >= ?1
					ORDER BY sequence LIMIT 1"
			}
			Layout::Apart => {
				"SELECT n, millis, counter FROM changes WHERE n >= ?1 ORDER BY n LIMIT 1"
			}
		};
		let mut places: Vec<Place> = Vec::new();
		if let Ok(mut query) = self.connection.prepare(sql) {
			places.extend(
				past_damage(|from| {
					query
						.query_row([from], |row| {
							Ok((
								row.get(0)?,
								(row.get::<_, Option<i64>>(1)?, row.get::<_, Option<i64>>(2)?),
							))
						})
						.optional()
				})
				.map(|(n, made)| match made {
					// Only a change that waits, in a file of version 1, has no time.
					(None, _) => Place::Waiting(n),
					(Some(millis), counter) => Place::Accepted(millis, counter.unwrap_or(0), n),
				}),
			);
		}
		if self.layout == Layout::Apart
			&& let Ok(mut query) = self.connection.prepare("SELECT id FROM waiting")
			&& let Ok(waiting) = query.query_map([], |row| row.get(0))
		{
			places.extend(waiting.map_while(Result::ok).map(Place::Beside));
		}
		places.sort_unstable();
		places
	}

	/// The change at a place, as [`change_at`] reads it.
	pub(crate) fn change(&self, place: &Place) -> Option<Parcel> {
		change_at(&self.connection, self.layout, self.space, place)
	}

	/// The wrapped keys of secret statements that read.
	pub(crate) fn wrapped_keys(&self) -> Vec<(StatementId, WrappedKey)> {
		decoded::<WrappedKey>(
			&self.connection,
			"SELECT wrapped_key, statement FROM wrapped_keys",
			&[],
		)
		.into_iter()
		.filter_map(|(statement, key)| Some((statement_id(&statement?).ok()?, key)))
		.collect()
	}

	/// The wrapped keys of sealed blobs that read.
	pub(crate) fn blob_keys(&self) -> Vec<(Hash, WrappedBlobKey)> {
		decoded::<WrappedBlobKey>(
			&self.connection,
			"SELECT wrapped_key, sealed FROM blob_keys",
			&[],
		)
		.into_iter()
		.filter_map(|(sealed, key)| Some((hash(&sealed?).ok()?, key)))
		.collect()
	}

	/// The rows of what this device alone knows that read, table by table, each read in
	/// order up to the first that fails.
	pub(crate) fn device_rows(&self) -> Vec<(&'static str, Vec<Vec<Value>>)> {
		DEVICE_TABLES
			.iter()
			.map(|&table| {
				let mut rows = rows_of(&self.connection, table).0;
				if self.layout == Layout::Whole && table == "kept" {
					rows.retain_mut(|row| version1::kept_row(row).is_some());
				}
				(table, rows)
			})
			.collect()
	}

	/// Moves what the write-ahead log holds into the database file, and empties it, before
	/// the file is replaced: whether it did.
	pub(crate) fn empty_wal(&self) -> bool {
		self.connection
			.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
				row.get::<_, i64>(0)
			})
			.is_ok_and(|busy| busy == 0)
	}
}

/// The rows of a table, in order up to the first that does not read, with why it does not.
pub(crate) fn rows_of(
	connection: &Connection,
	table: &str,
) -> (Vec<Vec<Value>>, Option<rusqlite::Error>) {
	let mut read = Vec::new();
	let all = (|| -> rusqlite::Result<()> {
		let mut query = connection.prepare(&format!("SELECT * FROM {table}"))?;
		let columns = query.column_count();
		let mut rows = query.query([])?;
		while let Some(row) = rows.next()? {
			read.push(
				(0..columns)
					.map(|column| row.get::<_, Value>(column))
					.collect::<rusqlite::Result<Vec<_>>>()?,
			);
		}
		Ok(())
	})();
	(read, all.err())
}
