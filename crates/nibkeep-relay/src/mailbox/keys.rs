//! Owner devices and access lists: the keys that may use a mailbox, and those that leave once
//! the wait time has passed (section 5 of the specification).

use std::rc::Rc;

use nibkeep_crypto::KeyId;
use rusqlite::types::Value;
use rusqlite::{Connection, params};

/// A set of keys: a mailbox's owner devices, by the mailbox, or a log's access list, by the
/// log's row.
#[derive(Clone, Copy)]
pub(super) enum Keys<'a> {
	Owners(&'a [u8]),
	List(i64),
}

impl Keys<'_> {
	/// `sql` with the set's table for `{table}` and the column that names the set for
	/// `{set}`, which `?1` gives.
	fn sql(self, sql: &str) -> String {
		let (table, set) = match self {
			Self::Owners(_) => ("owners", "mailbox"),
			Self::List(_) => ("listed", "log"),
		};
		sql.replace("{table}", table).replace("{set}", set)
	}

	fn set(self) -> Value {
		match self {
			Self::Owners(mailbox) => Value::Blob(mailbox.to_vec()),
			Self::List(log) => Value::Integer(log),
		}
	}
}

/// Sets the keys of `keys` to `named` at `now`. A key that it named before and no longer names
/// leaves at `leaves`, and keeps its access until then; one leaving that it names again stays.
/// Beyond `most` keys leaving, those that joined last leave at once. The keys that a key
/// added go once it left, but in a log whose list still names it.
pub(super) fn set(
	db: &Connection,
	mailbox: &[u8],
	keys: Keys<'_>,
	named: &[KeyId],
	(now, leaves): (u64, u64),
	most: usize,
) -> rusqlite::Result<()> {
	let set = keys.set();
	let listed: Rc<Vec<Value>> = Rc::new(
		named
			.iter()
			.map(|key| Value::Blob(key.as_bytes().to_vec()))
			.collect(),
	);
	db.prepare_cached(
		&keys.sql("UPDATE {table} SET leaves = NULL WHERE {set} = ?1 AND key IN rarray(?2)"),
	)?
	.execute(params![set, listed])?;
	let mut insert = db.prepare_cached(
		&keys.sql("INSERT OR IGNORE INTO {table} ({set}, key, since) VALUES (?1, ?2, ?3)"),
	)?;
	for key in named {
		insert.execute(params![set, key.as_bytes(), now])?;
	}
	db.prepare_cached(&keys.sql(
		"UPDATE {table} SET leaves = ?3 WHERE {set} = ?1 AND leaves IS NULL
		AND key NOT IN rarray(?2)",
	))?
	.execute(params![set, listed, leaves])?;
	db.prepare_cached(&keys.sql(
		"DELETE FROM {table} WHERE {set} = ?1 AND leaves IS NOT NULL AND key NOT IN (
			SELECT key FROM {table} WHERE {set} = ?1 AND leaves IS NOT NULL
			ORDER BY since, key LIMIT ?2)",
	))?
	.execute(params![set, i64::try_from(most).unwrap_or(i64::MAX)])?;
	drop_added(db, mailbox)
}

/// Takes off every key whose time to leave came by `now`, with the keys that it added; and
/// sets the shorter wait times whose time came.
pub(super) fn leave(db: &Connection, now: u64) -> rusqlite::Result<()> {
	let mailboxes: Vec<Vec<u8>> = {
		let mut query = db.prepare_cached(
			"SELECT mailbox FROM owners WHERE leaves <= ?1
			UNION SELECT l.mailbox FROM listed AS d JOIN logs AS l ON l.id = d.log
			WHERE d.leaves <= ?1",
		)?;
		let rows = query.query_map([now], |row| row.get(0))?;
		rows.collect::<rusqlite::Result<_>>()?
	};
	db.prepare_cached("DELETE FROM owners WHERE leaves <= ?1")?
		.execute([now])?;
	db.prepare_cached("DELETE FROM listed WHERE leaves <= ?1")?
		.execute([now])?;
	for mailbox in mailboxes {
		drop_added(db, &mailbox)?;
	}
	db.prepare_cached(
		"UPDATE mailboxes SET wait = wait_next, wait_next = NULL, wait_from = NULL
		WHERE wait_from <= ?1",
	)?
	.execute([now])?;
	Ok(())
}

/// Drops the keys that keys no longer among a mailbox's owner devices or a log's list added
/// there.
fn drop_added(db: &Connection, mailbox: &[u8]) -> rusqlite::Result<()> {
	db.prepare_cached(
		"DELETE FROM added WHERE log IN (SELECT id FROM logs WHERE mailbox = ?1)
		AND by NOT IN (SELECT key FROM owners WHERE mailbox = ?1)
		AND NOT EXISTS (SELECT 1 FROM listed WHERE log = added.log AND key = added.by)",
	)?
	.execute([mailbox])?;
	Ok(())
}

/// Keys as the database keeps them, and those leaving, with when each leaves.
type Read = (Vec<Vec<u8>>, Vec<(Vec<u8>, u64)>);

/// The keys of `keys` that a set named last, sorted, and those leaving, with when, sorted.
pub(super) fn read(db: &Connection, keys: Keys<'_>) -> rusqlite::Result<Read> {
	let mut staying = Vec::new();
	let mut leaving = Vec::new();
	let mut query = db.prepare_cached(
		&keys.sql("SELECT key, leaves FROM {table} WHERE {set} = ?1 ORDER BY key"),
	)?;
	let rows = query.query_map([keys.set()], |row| {
		Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Option<u64>>(1)?))
	})?;
	for row in rows {
		match row? {
			(key, None) => staying.push(key),
			(key, Some(until)) => leaving.push((key, until)),
		}
	}
	Ok((staying, leaving))
}
