//! Owner devices and access lists: the keys that may use a mailbox, and those removed, which
//! may read and object until the wait time has passed (section 5 of the specification).

use std::collections::BTreeSet;
use std::rc::Rc;

use nibkeep_crypto::KeyId;
use nibkeep_sync::mailbox::{Leaving, MOST_LISTED, OwnerDevice, OwnerDevices, Removal};
use rusqlite::types::Value;
use rusqlite::{Connection, params};

use super::{key_id, plans, recovery};

/// The owner devices of a mailbox, the oldest first, with those removed.
pub(super) fn owners(db: &Connection, mailbox: &[u8]) -> rusqlite::Result<OwnerDevices> {
	let mut query = db.prepare_cached(
		"SELECT key, until, by, older FROM owners WHERE mailbox = ?1 ORDER BY rank",
	)?;
	let rows = query.query_map([mailbox], |row| {
		let until: Option<u64> = row.get(1)?;
		let removed = until
			.map(|until| {
				Ok::<_, rusqlite::Error>(Removal {
					until,
					by: key_id(&row.get::<_, Vec<u8>>(2)?)?,
					older: row.get(3)?,
				})
			})
			.transpose()?;
		Ok(OwnerDevice {
			key: key_id(&row.get::<_, Vec<u8>>(0)?)?,
			removed,
		})
	})?;
	Ok(OwnerDevices::from_devices(
		rows.collect::<rusqlite::Result<_>>()?,
	))
}

/// Keeps a mailbox's owner devices, in place of those before.
pub(super) fn keep_owners(
	db: &Connection,
	mailbox: &[u8],
	owners: &OwnerDevices,
) -> rusqlite::Result<()> {
	db.prepare_cached("DELETE FROM owners WHERE mailbox = ?1")?
		.execute([mailbox])?;
	let mut insert = db.prepare_cached(
		"INSERT INTO owners (mailbox, key, rank, until, by, older) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
	)?;
	for (rank, device) in owners.devices().iter().enumerate() {
		let removed = device.removed.as_ref();
		insert.execute(params![
			mailbox,
			device.key.as_bytes(),
			rank,
			removed.map(|removal| removal.until),
			removed.map(|removal| removal.by.as_bytes()),
			removed.map(|removal| removal.older),
		])?;
	}
	Ok(())
}

/// Sets the access list of the log of row `log` to `named`, as `by` asks at `now`. A key that
/// it named before and no longer names is removed until `until`; one removed that it names
/// again stands. Beyond [`MOST_LISTED`] removed, those that joined the list last are
/// forgotten.
pub(super) fn set_list(
	db: &Connection,
	log: i64,
	named: &[KeyId],
	by: KeyId,
	(now, until): (u64, u64),
) -> rusqlite::Result<()> {
	let blobs: Rc<Vec<Value>> = Rc::new(
		named
			.iter()
			.map(|key| Value::Blob(key.as_bytes().to_vec()))
			.collect(),
	);
	db.prepare_cached(
		"UPDATE listed SET until = NULL, by = NULL WHERE log = ?1 AND key IN rarray(?2)",
	)?
	.execute(params![log, blobs])?;
	let mut insert =
		db.prepare_cached("INSERT OR IGNORE INTO listed (log, key, since) VALUES (?1, ?2, ?3)")?;
	for key in named {
		insert.execute(params![log, key.as_bytes(), now])?;
	}
	db.prepare_cached(
		"UPDATE listed SET until = ?3, by = ?4 WHERE log = ?1 AND until IS NULL
		AND key NOT IN rarray(?2)",
	)?
	.execute(params![log, blobs, until, by.as_bytes()])?;
	db.prepare_cached(
		"DELETE FROM listed WHERE log = ?1 AND until IS NOT NULL AND key NOT IN (
			SELECT key FROM listed WHERE log = ?1 AND until IS NOT NULL
			ORDER BY since, key LIMIT ?2)",
	)?
	.execute(params![log, i64::try_from(MOST_LISTED).unwrap_or(i64::MAX)])?;
	Ok(())
}

/// The keys that a log's access list names, sorted, and those removed from it, sorted.
pub(super) fn list(db: &Connection, log: i64) -> rusqlite::Result<(Vec<KeyId>, Vec<Leaving>)> {
	let mut named = Vec::new();
	let mut leaving = Vec::new();
	let mut query =
		db.prepare_cached("SELECT key, until, by FROM listed WHERE log = ?1 ORDER BY key")?;
	let mut rows = query.query([log])?;
	while let Some(row) = rows.next()? {
		let key = key_id(&row.get::<_, Vec<u8>>(0)?)?;
		match row.get::<_, Option<u64>>(1)? {
			None => named.push(key),
			Some(until) => leaving.push(Leaving {
				key,
				until,
				by: key_id(&row.get::<_, Vec<u8>>(2)?)?,
			}),
		}
	}
	Ok((named, leaving))
}

/// Takes away what hung on keys of a mailbox that no longer stand there: the keys that they
/// added, but in a log whose list names the adder, then the guest passes that nobody
/// presented, and the recovery keys by which one could make itself an owner device again.
pub(super) fn drop_dependent(db: &Connection, mailbox: &[u8]) -> rusqlite::Result<()> {
	db.prepare_cached(
		"DELETE FROM added WHERE log IN (SELECT id FROM logs WHERE mailbox = ?1)
		AND by NOT IN (SELECT key FROM owners WHERE mailbox = ?1 AND until IS NULL)
		AND NOT EXISTS (SELECT 1 FROM listed
			WHERE log = added.log AND key = added.by AND until IS NULL)",
	)?
	.execute([mailbox])?;
	db.prepare_cached(
		"DELETE FROM passes WHERE mailbox = ?1 AND presented = 0
		AND by NOT IN (SELECT key FROM owners WHERE mailbox = ?1 AND until IS NULL)
		AND by NOT IN (SELECT d.key FROM listed AS d JOIN logs AS l ON l.id = d.log
			WHERE l.mailbox = ?1 AND d.until IS NULL)
		AND by NOT IN (SELECT a.key FROM added AS a JOIN logs AS l ON l.id = a.log
			WHERE l.mailbox = ?1)",
	)?
	.execute([mailbox])?;
	recovery::keep_standing(db, mailbox)
}

/// Whether `key` stands in the log of row `log`: it is an owner device of the mailbox, or the
/// log's list names it, or a key that stands there added it.
pub(super) fn stands(
	db: &Connection,
	mailbox: &[u8],
	log: i64,
	key: KeyId,
) -> rusqlite::Result<bool> {
	db.prepare_cached(
		"SELECT EXISTS (SELECT 1 FROM owners WHERE mailbox = ?1 AND key = ?3 AND until IS NULL)
		OR EXISTS (SELECT 1 FROM listed WHERE log = ?2 AND key = ?3 AND until IS NULL)
		OR EXISTS (SELECT 1 FROM added WHERE log = ?2 AND key = ?3)",
	)?
	.query_row(params![mailbox, log, key.as_bytes()], |row| row.get(0))
}

/// Whether a mailbox takes at `now` what `key` sends in the log of row `log`: its plan keeps
/// what comes and has not ended, and the key stands there.
pub(super) fn takes_from(
	db: &Connection,
	mailbox: &[u8],
	log: i64,
	key: KeyId,
	now: u64,
) -> rusqlite::Result<bool> {
	Ok(plans::takes(db, mailbox, now)? && stands(db, mailbox, log, key)?)
}

/// Forgets the endpoints that keys proved which no mailbox names any more, and the recipes that
/// their replicas did without.
pub(super) fn forget_unused(db: &Connection) -> rusqlite::Result<()> {
	let gone: Vec<Value> = {
		let mut delete = db.prepare_cached(
			"DELETE FROM endpoints WHERE key NOT IN (SELECT key FROM owners)
			AND key NOT IN (SELECT key FROM listed) AND key NOT IN (SELECT key FROM added)
			RETURNING key",
		)?;
		let keys = delete.query_map([], |row| Ok(Value::Blob(row.get(0)?)))?;
		keys.collect::<rusqlite::Result<_>>()?
	};
	if !gone.is_empty() {
		db.prepare_cached("DELETE FROM does_without WHERE key IN rarray(?1)")?
			.execute([Rc::new(gone)])?;
	}
	Ok(())
}

/// Forgets every removed key whose time came by `now`, and sets the shorter wait times whose
/// time came.
pub(super) fn forget(db: &Connection, now: u64) -> rusqlite::Result<()> {
	let forgot: BTreeSet<Vec<u8>> = db
		.prepare_cached("DELETE FROM owners WHERE until <= ?1 RETURNING mailbox")?
		.query_map([now], |row| row.get(0))?
		.collect::<rusqlite::Result<_>>()?;
	for mailbox in forgot {
		recovery::keep_standing(db, &mailbox)?;
	}
	db.prepare_cached("DELETE FROM listed WHERE until <= ?1")?
		.execute([now])?;
	db.prepare_cached(
		"UPDATE mailboxes SET wait = wait_next, wait_next = NULL, wait_from = NULL
		WHERE wait_from <= ?1",
	)?
	.execute([now])?;
	Ok(())
}
