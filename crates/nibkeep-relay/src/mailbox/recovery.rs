//! What a mailbox keeps for a new device whose person has a recovery code: the recovery file,
//! the recovery keys that open it, and which devices used one (section 8 of the
//! specification).

use std::collections::BTreeMap;

use nibkeep_crypto::KeyId;
use nibkeep_sync::mailbox::{
	Caller, Decided, FoundMailbox, JOIN_LIFETIME, MOST_FOUND, MOST_JOINS, RecoveryCopy,
	RecoveryJoin, RecoveryState, Refusal,
};
use rusqlite::{Connection, OptionalExtension as _, params};

use super::{key_id, keys, mailbox_id};

/// Keeps `copy` for a mailbox as `by` gave it, in place of the one before, or takes that
/// away. A key that the one before had stays that of the owner device that gave it first,
/// while that one may set the owner devices.
pub(super) fn set(
	db: &Connection,
	mailbox: &[u8],
	by: KeyId,
	copy: Option<&RecoveryCopy>,
) -> rusqlite::Result<()> {
	let owners = keys::owners(db, mailbox)?;
	let before = first_by(db, mailbox)?;
	for table in ["recovery", "recovery_keys"] {
		db.prepare_cached(&format!("DELETE FROM {table} WHERE mailbox = ?1"))?
			.execute([mailbox])?;
	}
	let Some(copy) = copy else {
		return Ok(());
	};
	db.prepare_cached("INSERT INTO recovery (mailbox, file, by) VALUES (?1, ?2, ?3)")?
		.execute(params![mailbox, copy.file, by.as_bytes()])?;
	let mut insert = db.prepare_cached(
		"INSERT OR IGNORE INTO recovery_keys (mailbox, key, by) VALUES (?1, ?2, ?3)",
	)?;
	for key in &copy.keys {
		let first = before
			.get(key)
			.filter(|first| owners.may_set(first))
			.unwrap_or(&by);
		insert.execute(params![mailbox, key.as_bytes(), first.as_bytes()])?;
	}
	Ok(())
}

/// The recovery keys of a mailbox, each with the owner device that gave it first.
fn first_by(db: &Connection, mailbox: &[u8]) -> rusqlite::Result<BTreeMap<KeyId, KeyId>> {
	db.prepare_cached("SELECT key, by FROM recovery_keys WHERE mailbox = ?1")?
		.query_map([mailbox], |row| {
			Ok((
				key_id(&row.get::<_, Vec<u8>>(0)?)?,
				key_id(&row.get::<_, Vec<u8>>(1)?)?,
			))
		})?
		.collect()
}

/// Takes away the recovery keys of a mailbox that only devices vouch for which can be its
/// owner devices no more, as such a device could hold them: those where neither the device
/// that gave the key first nor the one that set the file may set the owner devices. Where
/// only the latter may, the key is its own from then on. With the last key, the file goes.
pub(super) fn keep_standing(db: &Connection, mailbox: &[u8]) -> rusqlite::Result<()> {
	let by: Option<Vec<u8>> = db
		.prepare_cached("SELECT by FROM recovery WHERE mailbox = ?1")?
		.query_row([mailbox], |row| row.get(0))
		.optional()?;
	let Some(by) = by else {
		return Ok(());
	};
	let by = key_id(&by)?;
	let owners = keys::owners(db, mailbox)?;
	for (key, first) in first_by(db, mailbox)? {
		if owners.may_set(&first) {
			continue;
		}
		if owners.may_set(&by) {
			db.prepare_cached("UPDATE recovery_keys SET by = ?3 WHERE mailbox = ?1 AND key = ?2")?
				.execute(params![mailbox, key.as_bytes(), by.as_bytes()])?;
		} else {
			db.prepare_cached("DELETE FROM recovery_keys WHERE mailbox = ?1 AND key = ?2")?
				.execute(params![mailbox, key.as_bytes()])?;
		}
	}
	db.prepare_cached(
		"DELETE FROM recovery WHERE mailbox = ?1
		AND NOT EXISTS (SELECT 1 FROM recovery_keys WHERE mailbox = ?1)",
	)?
	.execute([mailbox])?;
	Ok(())
}

/// Whether a mailbox keeps a recovery file.
pub(super) fn keeps(db: &Connection, mailbox: &[u8]) -> rusqlite::Result<bool> {
	db.prepare_cached("SELECT EXISTS (SELECT 1 FROM recovery WHERE mailbox = ?1)")?
		.query_row([mailbox], |row| row.get(0))
}

/// The mailboxes that `recovery` opens, the one opened last first.
pub(super) fn find(db: &Connection, recovery: KeyId) -> rusqlite::Result<Vec<FoundMailbox>> {
	let mut query = db.prepare_cached(
		"SELECT m.mailbox, r.file FROM recovery_keys AS k JOIN recovery AS r USING (mailbox)
		JOIN mailboxes AS m USING (mailbox) WHERE k.key = ?1
		ORDER BY m.opened DESC, m.mailbox LIMIT ?2",
	)?;
	let rows = query.query_map(
		params![
			recovery.as_bytes(),
			i64::try_from(MOST_FOUND).unwrap_or(i64::MAX)
		],
		|row| {
			Ok(FoundMailbox {
				mailbox: mailbox_id(&row.get::<_, Vec<u8>>(0)?)?,
				file: row.get(1)?,
			})
		},
	)?;
	rows.collect()
}

/// Makes `caller` an owner device by `recovery`, as
/// [`Mailboxes::recover`](nibkeep_sync::mailbox::Mailboxes::recover) says.
pub(super) fn recover(
	db: &Connection,
	caller: &Caller,
	recovery: KeyId,
	now: u64,
) -> rusqlite::Result<Decided<()>> {
	let mailbox = caller.mailbox.as_bytes();
	let opens: bool = db
		.prepare_cached(
			"SELECT EXISTS (SELECT 1 FROM recovery_keys WHERE mailbox = ?1 AND key = ?2)",
		)?
		.query_row(params![mailbox, recovery.as_bytes()], |row| row.get(0))?;
	if !opens {
		return Ok(Err(Refusal::NotAllowed));
	}
	let key = caller.key.id();
	let mut owners = keys::owners(db, mailbox)?;
	if !owners.recover(key) {
		return Ok(Err(Refusal::Busy));
	}
	keys::keep_owners(db, mailbox, &owners)?;
	db.prepare_cached(
		"INSERT OR REPLACE INTO recovery_joins (mailbox, key, recovery, at)
		VALUES (?1, ?2, ?3, ?4)",
	)?
	.execute(params![mailbox, key.as_bytes(), recovery.as_bytes(), now])?;
	db.prepare_cached(
		"DELETE FROM recovery_joins WHERE mailbox = ?1 AND key NOT IN (
			SELECT key FROM recovery_joins WHERE mailbox = ?1 ORDER BY at DESC, key LIMIT ?2)",
	)?
	.execute(params![
		mailbox,
		i64::try_from(MOST_JOINS).unwrap_or(i64::MAX)
	])?;
	Ok(Ok(()))
}

/// What the state says of it, for an owner device.
pub(super) fn state(db: &Connection, mailbox: &[u8]) -> rusqlite::Result<RecoveryState> {
	let by: Option<Vec<u8>> = db
		.prepare_cached("SELECT by FROM recovery WHERE mailbox = ?1")?
		.query_row([mailbox], |row| row.get(0))
		.optional()?;
	let mut query =
		db.prepare_cached("SELECT key FROM recovery_keys WHERE mailbox = ?1 ORDER BY key")?;
	let keys = query.query_map([mailbox], |row| key_id(&row.get::<_, Vec<u8>>(0)?))?;
	let keys = keys.collect::<rusqlite::Result<_>>()?;
	let mut query = db.prepare_cached(
		"SELECT key, recovery, at FROM recovery_joins WHERE mailbox = ?1 ORDER BY at DESC, key",
	)?;
	let joins = query.query_map([mailbox], |row| {
		Ok(RecoveryJoin {
			key: key_id(&row.get::<_, Vec<u8>>(0)?)?,
			recovery: key_id(&row.get::<_, Vec<u8>>(1)?)?,
			at: row.get(2)?,
		})
	})?;
	Ok(RecoveryState {
		keys,
		by: by.map(|by| key_id(&by)).transpose()?,
		joins: joins.collect::<rusqlite::Result<_>>()?,
	})
}

/// Forgets who used a code so long ago that the state says it no more.
pub(super) fn forget(db: &Connection, now: u64) -> rusqlite::Result<()> {
	if let Some(before) = now.checked_sub(JOIN_LIFETIME) {
		db.prepare_cached("DELETE FROM recovery_joins WHERE at <= ?1")?
			.execute([before])?;
	}
	Ok(())
}
