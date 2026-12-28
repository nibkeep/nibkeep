//! Which change builds on which, told at once however long the history is. The log file keeps
//! each accepted change in a line of its author's changes, each of which builds on the one
//! before it, and how far the line had seen each other one by then: a change builds on another
//! if its line had seen the other's up to there ([storage]).
//!
//! An author has one line, unless a copy of the device made changes beside it, as each then goes
//! on with a line of its own. A device has two authors' keys: its short one, which its ordinary
//! changes name, and its full one, which those that govern the space name. What a change had
//! seen of the other lines is written only where that is more than what the change before it in
//! its line had seen.
//!
//! [storage]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/storage.md#2-the-log-file

use std::collections::BTreeMap;

use nibkeep_log::ChangeId;
use rusqlite::{Connection, OptionalExtension as _, params};

use crate::rows::BY_ID;

/// Where an accepted change is among the lines: a change has a larger number than those before
/// it in its line, and than all those that it builds on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Placed {
	/// Its number.
	pub(crate) n: i64,
	line: i64,
}

/// Where the change with this ID is, if it is accepted.
pub(crate) fn placed(
	connection: &Connection,
	change: ChangeId,
) -> rusqlite::Result<Option<Placed>> {
	connection
		.prepare_cached(&format!("SELECT c.n, c.line FROM changes c WHERE {BY_ID}"))?
		.query_row([change.hash().digest()], |row| {
			Ok(Placed {
				n: row.get(0)?,
				line: row.get(1)?,
			})
		})
		.optional()
}

/// How far the change at a place had seen another line: the number of the last change there
/// that it builds on, or 0 if it builds on none.
fn seen_by(connection: &Connection, at: Placed, other: i64) -> rusqlite::Result<i64> {
	let up_to = connection
		.prepare_cached(
			"SELECT up_to FROM seen WHERE line = ?1 AND other = ?2 AND n <= ?3
				ORDER BY n DESC LIMIT 1",
		)?
		.query_row([at.line, other, at.n], |row| row.get(0))
		.optional()?;
	Ok(up_to.unwrap_or(0))
}

/// The number of the last change of a line, or 0 if it has none.
fn end_of(connection: &Connection, line: i64) -> rusqlite::Result<i64> {
	let last = connection
		.prepare_cached("SELECT n FROM changes WHERE line = ?1 ORDER BY n DESC LIMIT 1")?
		.query_row([line], |row| row.get(0))
		.optional()?;
	Ok(last.unwrap_or(0))
}

/// The line that a new change goes on with, and what it had seen of the others.
#[derive(Debug)]
pub(crate) struct Joined {
	/// The line.
	pub(crate) line: i64,
	/// The other lines of which it had seen more than the change before it in its line, each
	/// with how far.
	seen: Vec<(i64, i64)>,
}

/// Finds the line of a new change of the author with the number `author` in `authors`, which
/// builds on `parents`, or begins one. [`note_seen`] comes next, once the change has its number.
pub(crate) fn join(
	connection: &Connection,
	author: i64,
	parents: &[Placed],
) -> rusqlite::Result<Joined> {
	let own: Vec<i64> = connection
		.prepare_cached("SELECT line FROM lines WHERE author = ?1 ORDER BY line")?
		.query_map([author], |row| row.get(0))?
		.collect::<rusqlite::Result<_>>()?;
	if let [parent] = parents
		&& own.contains(&parent.line)
		&& parent.n == end_of(connection, parent.line)?
	{
		// As most changes do, it follows its author's last and has seen nothing more.
		return Ok(Joined {
			line: parent.line,
			seen: Vec::new(),
		});
	}
	// What it has seen of each line.
	let mut seen: BTreeMap<i64, i64> = BTreeMap::new();
	let lines: Vec<i64> = connection
		.prepare_cached("SELECT line FROM lines")?
		.query_map([], |row| row.get(0))?
		.collect::<rusqlite::Result<_>>()?;
	for &parent in parents {
		for &line in &lines {
			let up_to = if line == parent.line {
				parent.n
			} else {
				seen_by(connection, parent, line)?
			};
			let known = seen.entry(line).or_default();
			*known = (*known).max(up_to);
		}
	}
	// It goes on with a line of its author's whose last change it builds on.
	let mut before = None;
	for line in own {
		let end = end_of(connection, line)?;
		if seen.get(&line) == Some(&end) {
			before = Some(Placed { n: end, line });
			break;
		}
	}
	let line = if let Some(before) = before {
		before.line
	} else {
		connection
			.prepare_cached("INSERT INTO lines (author) VALUES (?1)")?
			.execute([author])?;
		connection.last_insert_rowid()
	};
	let mut more = Vec::new();
	for (other, up_to) in seen {
		let known = match before {
			Some(before) if other != line => seen_by(connection, before, other)?,
			_ => 0,
		};
		if other != line && up_to > known {
			more.push((other, up_to));
		}
	}
	Ok(Joined { line, seen: more })
}

/// Writes what the change with the number `n`, which joined a line, had seen of the others.
pub(crate) fn note_seen(connection: &Connection, n: i64, joined: &Joined) -> rusqlite::Result<()> {
	for (other, up_to) in &joined.seen {
		connection
			.prepare_cached("INSERT INTO seen (line, other, n, up_to) VALUES (?1, ?2, ?3, ?4)")?
			.execute([joined.line, *other, n, *up_to])?;
	}
	Ok(())
}

/// Whether the change at `later` is the one at `earlier` or builds on it.
pub(crate) fn follows(
	connection: &Connection,
	later: Placed,
	earlier: Placed,
) -> rusqlite::Result<bool> {
	let up_to = if later.line == earlier.line {
		later.n
	} else {
		seen_by(connection, later, earlier.line)?
	};
	Ok(earlier.n <= up_to)
}

/// When a change was made, with its ID, by which changes of one time are ordered.
type Made = (i64, u32, Vec<u8>);

/// The first change of a line from the number `n` on, if there is one, with when it was made.
fn made_from(connection: &Connection, line: i64, n: i64) -> rusqlite::Result<Option<(i64, Made)>> {
	connection
		.prepare_cached(
			"SELECT n, millis, counter, id FROM changes WHERE line = ?1 AND n >= ?2
				ORDER BY n LIMIT 1",
		)?
		.query_row([line, n], |row| {
			Ok((row.get(0)?, (row.get(1)?, row.get(2)?, row.get(3)?)))
		})
		.optional()
}

/// The number from which on a line's changes were made after `made`: the times go up along a
/// line, as the numbers do.
fn first_after(connection: &Connection, line: i64, made: &Made) -> rusqlite::Result<i64> {
	let (mut from, mut to) = (1, end_of(connection, line)? + 1);
	while from < to {
		let middle = i64::midpoint(from, to);
		match made_from(connection, line, middle)? {
			Some((n, at)) if at <= *made => from = n + 1,
			_ => to = middle,
		}
	}
	Ok(from)
}

/// The IDs of the accepted changes that the device of `change` made next, in the order of their
/// times and then of their IDs, at most `at_most`, as the digests that the file holds; none if
/// `change` is not accepted.
pub(crate) fn next_of_author(
	connection: &Connection,
	change: ChangeId,
	at_most: usize,
) -> rusqlite::Result<Vec<Vec<u8>>> {
	let Some(at) = placed(connection, change)? else {
		return Ok(Vec::new());
	};
	let limit = i64::try_from(at_most).unwrap_or(i64::MAX);
	let lines: Vec<i64> = connection
		.prepare_cached(
			"SELECT line FROM lines WHERE author IN (
				SELECT same.a FROM lines l JOIN authors own ON own.a = l.author
					JOIN authors same ON same.id = own.id WHERE l.line = ?1)",
		)?
		.query_map([at.line], |row| row.get(0))?
		.collect::<rusqlite::Result<_>>()?;
	let next = |line: i64, from: i64| -> rusqlite::Result<Vec<Made>> {
		connection
			.prepare_cached(
				"SELECT millis, counter, id FROM changes WHERE line = ?1 AND n >= ?2
					ORDER BY n LIMIT ?3",
			)?
			.query_map(params![line, from, limit], |row| {
				Ok((row.get(0)?, row.get(1)?, row.get(2)?))
			})?
			.collect()
	};
	let mut found = next(at.line, at.n + 1)?;
	if lines.len() > 1
		&& let Some((_, made)) = made_from(connection, at.line, at.n)?
	{
		for line in lines.into_iter().filter(|line| *line != at.line) {
			found.extend(next(line, first_after(connection, line, &made)?)?);
		}
		found.sort_unstable();
		found.truncate(at_most);
	}
	Ok(found.into_iter().map(|(_, _, id)| id).collect())
}
