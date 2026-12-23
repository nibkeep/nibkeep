//! Which change builds on which, told at once however long the history is. The log file keeps
//! each accepted change's place in a line of its author's changes, each of which builds on the
//! one before it, and how far the line had seen each other one by then: a change builds on
//! another if its line had seen the other's up to there ([storage]).
//!
//! An author has one line, unless a copy of the device made changes beside it, as each then goes
//! on with a line of its own. What a change had seen of the other lines is written only where
//! that is more than what the change before it in its line had seen.
//!
//! [storage]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/storage.md#2-the-log-file

use std::collections::BTreeMap;

use nibkeep_log::{Change, ChangeId};
use rusqlite::{Connection, OptionalExtension as _, params};

/// The tables of the lines. A file made before them gets them as it is opened, with the places
/// of the changes it holds.
pub(crate) const TABLES: &str = "
	CREATE TABLE IF NOT EXISTS lines (
		line INTEGER PRIMARY KEY,
		author BLOB NOT NULL
	);
	CREATE INDEX IF NOT EXISTS lines_by_author ON lines (author);
	CREATE TABLE IF NOT EXISTS lineage (
		change BLOB PRIMARY KEY NOT NULL,
		line INTEGER NOT NULL,
		place INTEGER NOT NULL
	) WITHOUT ROWID;
	CREATE UNIQUE INDEX IF NOT EXISTS lineage_by_place ON lineage (line, place);
	CREATE TABLE IF NOT EXISTS seen (
		line INTEGER NOT NULL,
		other INTEGER NOT NULL,
		place INTEGER NOT NULL,
		up_to INTEGER NOT NULL,
		PRIMARY KEY (line, other, place)
	) WITHOUT ROWID;
";

/// Where a change is among the lines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Placed {
	line: i64,
	/// Its place in the line, from 1.
	place: i64,
}

/// Where an accepted change is, by the bytes of its ID.
fn placed(connection: &Connection, change: &[u8]) -> rusqlite::Result<Option<Placed>> {
	connection
		.prepare_cached("SELECT line, place FROM lineage WHERE change = ?1")?
		.query_row([change], |row| {
			Ok(Placed {
				line: row.get(0)?,
				place: row.get(1)?,
			})
		})
		.optional()
}

/// How far the change at a place had seen another line: the place of the last change there
/// that it builds on, or 0 if it builds on none.
fn seen_by(connection: &Connection, at: Placed, other: i64) -> rusqlite::Result<i64> {
	let up_to = connection
		.prepare_cached(
			"SELECT up_to FROM seen WHERE line = ?1 AND other = ?2 AND place <= ?3
				ORDER BY place DESC LIMIT 1",
		)?
		.query_row([at.line, other, at.place], |row| row.get(0))
		.optional()?;
	Ok(up_to.unwrap_or(0))
}

/// The lines of an author, in the order they began.
fn lines_of(connection: &Connection, author: &[u8]) -> rusqlite::Result<Vec<i64>> {
	connection
		.prepare_cached("SELECT line FROM lines WHERE author = ?1 ORDER BY line")?
		.query_map([author], |row| row.get(0))?
		.collect()
}

/// The place of the last change of a line, or 0 if it has none.
fn end_of(connection: &Connection, line: i64) -> rusqlite::Result<i64> {
	let last: Option<i64> = connection
		.prepare_cached("SELECT max(place) FROM lineage WHERE line = ?1")?
		.query_row([line], |row| row.get(0))?;
	Ok(last.unwrap_or(0))
}

/// Gives an accepted change its place, in the transaction that keeps it. Returns whether it
/// did: not if a parent has none, as one kept before there were lines.
pub(crate) fn add(connection: &Connection, change: &Change) -> rusqlite::Result<bool> {
	let mut parents = Vec::new();
	for parent in change.parents() {
		let Some(parent) = placed(connection, &parent.hash().to_multihash())? else {
			return Ok(false);
		};
		parents.push(parent);
	}
	let own = lines_of(connection, change.author().as_bytes())?;
	// What it has seen of each line.
	let mut seen: BTreeMap<i64, i64> = BTreeMap::new();
	if let [parent] = parents[..]
		&& own.contains(&parent.line)
		&& parent.place == end_of(connection, parent.line)?
	{
		// As most changes do, it follows its author's last and has seen nothing more.
		seen.insert(parent.line, parent.place);
	} else {
		let lines: Vec<i64> = connection
			.prepare_cached("SELECT line FROM lines")?
			.query_map([], |row| row.get(0))?
			.collect::<rusqlite::Result<_>>()?;
		for parent in parents {
			for &line in &lines {
				let up_to = if line == parent.line {
					parent.place
				} else {
					seen_by(connection, parent, line)?
				};
				let known = seen.entry(line).or_default();
				*known = (*known).max(up_to);
			}
		}
	}
	// It goes on with a line of its author's whose last change it builds on.
	let mut before = None;
	for line in own {
		let end = end_of(connection, line)?;
		if seen.get(&line) == Some(&end) {
			before = Some(Placed { line, place: end });
			break;
		}
	}
	let at = if let Some(before) = before {
		Placed {
			place: before.place + 1,
			..before
		}
	} else {
		connection
			.prepare_cached("INSERT INTO lines (author) VALUES (?1)")?
			.execute([change.author().as_bytes()])?;
		Placed {
			line: connection.last_insert_rowid(),
			place: 1,
		}
	};
	for (other, up_to) in seen {
		if other != at.line && up_to > seen_by(connection, at, other)? {
			connection
				.prepare_cached(
					"INSERT INTO seen (line, other, place, up_to) VALUES (?1, ?2, ?3, ?4)",
				)?
				.execute([at.line, other, at.place, up_to])?;
		}
	}
	connection
		.prepare_cached("INSERT INTO lineage (change, line, place) VALUES (?1, ?2, ?3)")?
		.execute(params![
			change.id().hash().to_multihash(),
			at.line,
			at.place
		])?;
	Ok(true)
}

/// Whether the accepted change `later` is `earlier` or builds on it; `None` if either has no
/// place.
pub(crate) fn builds_on(
	connection: &Connection,
	later: ChangeId,
	earlier: ChangeId,
) -> rusqlite::Result<Option<bool>> {
	let Some(earlier) = placed(connection, &earlier.hash().to_multihash())? else {
		return Ok(None);
	};
	let Some(later) = placed(connection, &later.hash().to_multihash())? else {
		return Ok(None);
	};
	let up_to = if later.line == earlier.line {
		later.place
	} else {
		seen_by(connection, later, earlier.line)?
	};
	Ok(Some(earlier.place <= up_to))
}

/// When a change was made, with its ID, by which changes of one time are ordered.
type Made = (i64, u32, Vec<u8>);

/// The change at a place of a line, if there is one, with when it was made.
fn made_at(connection: &Connection, line: i64, place: i64) -> rusqlite::Result<Option<Made>> {
	connection
		.prepare_cached(
			"SELECT c.millis, c.counter, c.id FROM lineage l JOIN changes c ON c.id = l.change
				WHERE l.line = ?1 AND l.place = ?2",
		)?
		.query_row([line, place], |row| {
			Ok((row.get(0)?, row.get(1)?, row.get(2)?))
		})
		.optional()
}

/// The first place of a line whose change was made after `made`, or the one past its end: the
/// times go up along a line.
fn first_after(connection: &Connection, line: i64, made: &Made) -> rusqlite::Result<i64> {
	let (mut from, mut to) = (1, end_of(connection, line)? + 1);
	while from < to {
		let middle = i64::midpoint(from, to);
		if made_at(connection, line, middle)?.is_some_and(|at| at > *made) {
			to = middle;
		} else {
			from = middle + 1;
		}
	}
	Ok(from)
}

/// The IDs of the accepted changes that the author of `change` made next, in the order of
/// their times and then of their IDs, at most `at_most`, as bytes; `None` if `change` has no
/// place.
pub(crate) fn next_of_author(
	connection: &Connection,
	change: ChangeId,
	at_most: usize,
) -> rusqlite::Result<Option<Vec<Vec<u8>>>> {
	let Some(at) = placed(connection, &change.hash().to_multihash())? else {
		return Ok(None);
	};
	let limit = i64::try_from(at_most).unwrap_or(i64::MAX);
	let author: Vec<u8> = connection
		.prepare_cached("SELECT author FROM lines WHERE line = ?1")?
		.query_row([at.line], |row| row.get(0))?;
	let lines = lines_of(connection, &author)?;
	let next = |line: i64, from: i64| -> rusqlite::Result<Vec<Made>> {
		connection
			.prepare_cached(
				"SELECT c.millis, c.counter, c.id FROM lineage l JOIN changes c ON c.id = l.change
					WHERE l.line = ?1 AND l.place >= ?2 ORDER BY l.place LIMIT ?3",
			)?
			.query_map([line, from, limit], |row| {
				Ok((row.get(0)?, row.get(1)?, row.get(2)?))
			})?
			.collect()
	};
	let mut found = next(at.line, at.place + 1)?;
	if lines.len() > 1
		&& let Some(made) = made_at(connection, at.line, at.place)?
	{
		for line in lines.into_iter().filter(|line| *line != at.line) {
			found.extend(next(line, first_after(connection, line, &made)?)?);
		}
		found.sort_unstable();
		found.truncate(at_most);
	}
	Ok(Some(found.into_iter().map(|(_, _, id)| id).collect()))
}

/// The accepted changes without a place, each after those it builds on: their IDs, as bytes.
pub(crate) fn without(connection: &Connection) -> rusqlite::Result<Vec<Vec<u8>>> {
	connection
		.prepare(
			"SELECT id FROM changes WHERE status IS NOT NULL
				AND id NOT IN (SELECT change FROM lineage) ORDER BY depth, id",
		)?
		.query_map([], |row| row.get(0))?
		.collect()
}

/// Whether the change kept last has a place, or there is none.
pub(crate) fn has_last(connection: &Connection) -> rusqlite::Result<bool> {
	let last: Option<Vec<u8>> = connection
		.query_row(
			"SELECT id FROM changes WHERE status IS NOT NULL ORDER BY sequence DESC LIMIT 1",
			[],
			|row| row.get(0),
		)
		.optional()?;
	match last {
		Some(last) => Ok(placed(connection, &last)?.is_some()),
		None => Ok(true),
	}
}
