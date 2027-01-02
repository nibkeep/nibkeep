//! Destroy orders: what they hide at once, and what they destroy once their wait time has
//! passed (section 6 of the specification).

use std::collections::{BTreeSet, HashMap};

use nibkeep_base::SpaceId;
use nibkeep_crypto::KeyId;
use nibkeep_log::Change;
use nibkeep_sync::mailbox::{Caller, MOST_OBJECTIONS, MOST_ORDERS, Order, OrderState};
use rusqlite::{Connection, OptionalExtension as _, params};

use super::headers::{bytes, decoded};
use super::keys;
use super::store::{change_item, decode_order, drop_beside, encode_order, wait_days};
use super::{
	DAY, Hide, LogRow, MailboxError, MailboxStore, Work, add_used, key_id, log_row, recount,
	space_id,
};

/// Records `what` as hidden by order `number`, or destroyed for good by 0.
fn hide(
	db: &Connection,
	mailbox: &[u8],
	log: &[u8],
	kind: Hide,
	what: &[u8],
	number: u64,
) -> rusqlite::Result<()> {
	db.prepare_cached(
		"INSERT OR IGNORE INTO hidden (mailbox, log, kind, id, number) VALUES (?1, ?2, ?3, ?4, ?5)",
	)?
	.execute(params![mailbox, log, kind as u8, what, number])?;
	Ok(())
}

/// The changes of a log, accepted or waiting, as the database keeps their IDs, with the item
/// IDs of each, complete or not.
fn change_items(db: &Connection, log: i64) -> rusqlite::Result<HashMap<[u8; 32], Vec<u8>>> {
	let mut query = db.prepare_cached(
		"SELECT id FROM accepted WHERE log = ?1 UNION ALL SELECT id FROM waiting WHERE log = ?1",
	)?;
	let ids = query.query_map([log], |row| row.get::<_, Vec<u8>>(0))?;
	let mut items = HashMap::new();
	for id in ids {
		let id = id?;
		let change = decoded(&id)?;
		items.insert(change_item(change, true), id.clone());
		items.insert(change_item(change, false), id);
	}
	Ok(items)
}

/// The item IDs of the keys and pages of a log.
fn other_items(db: &Connection, log: i64) -> rusqlite::Result<BTreeSet<Vec<u8>>> {
	let mut query = db.prepare_cached(
		"SELECT item FROM record_keys WHERE log = ?1
		UNION ALL SELECT item FROM blob_keys WHERE log = ?1
		UNION ALL SELECT item FROM pages WHERE log = ?1",
	)?;
	let items = query.query_map([log], |row| row.get(0))?;
	items.collect()
}

/// The changes of a log that build on `roots`, with them: by their parents if accepted, by
/// what they wait for if waiting.
fn with_descendants(
	db: &Connection,
	log: i64,
	roots: BTreeSet<Vec<u8>>,
) -> rusqlite::Result<BTreeSet<Vec<u8>>> {
	let mut children: HashMap<Vec<u8>, Vec<Vec<u8>>> = HashMap::new();
	let mut query = db.prepare_cached(
		"SELECT parent, child FROM parents WHERE log = ?1
		UNION ALL SELECT parent, child FROM waiting_on WHERE log = ?1",
	)?;
	let pairs = query.query_map([log], |row| {
		Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?))
	})?;
	for pair in pairs {
		let (parent, child) = pair?;
		children.entry(parent).or_default().push(child);
	}
	let mut all = BTreeSet::new();
	let mut next: Vec<Vec<u8>> = roots.into_iter().collect();
	while let Some(id) = next.pop() {
		if let Some(below) = children.get(&id) {
			next.extend(below.iter().filter(|child| !all.contains(*child)).cloned());
		}
		all.insert(id);
	}
	Ok(all)
}

/// The log that an order names, if any.
const fn log_of(order: &Order) -> Option<SpaceId> {
	match order {
		Order::Purge { log, .. }
		| Order::BadItems { log, .. }
		| Order::Release { log, .. }
		| Order::ReleaseRecipes { log, .. }
		| Order::RemoveLog { log } => Some(*log),
		Order::Close => None,
	}
}

/// Takes a destroy order of an owner device, as [`Mailboxes::order`] does, and hides what it
/// names at once.
///
/// [`Mailboxes::order`]: nibkeep_sync::mailbox::Mailboxes::order
pub(super) fn take(
	db: &Connection,
	caller: &Caller,
	order: &Order,
	now: u64,
	relay_wait: u32,
) -> rusqlite::Result<Option<u64>> {
	let mailbox = caller.mailbox.as_bytes();
	let encoded = encode_order(order);
	let same: Option<u64> = db
		.prepare_cached("SELECT number FROM orders WHERE mailbox = ?1 AND encoded = ?2")?
		.query_row(params![mailbox, encoded], |row| row.get(0))
		.optional()?;
	if same.is_some() {
		return Ok(same);
	}
	let count: usize = db
		.prepare_cached("SELECT COUNT(*) FROM orders WHERE mailbox = ?1")?
		.query_row([mailbox], |row| row.get(0))?;
	if count >= MOST_ORDERS {
		return Ok(None);
	}
	let row = match log_of(order) {
		Some(log) => match log_row(db, mailbox, log)? {
			Some(row) => Some((log, row)),
			None => return Ok(None),
		},
		None => None,
	};
	let number: u64 = db
		.prepare_cached("SELECT next_order FROM mailboxes WHERE mailbox = ?1")?
		.query_row([mailbox], |row| row.get(0))?;
	if !hide_named(db, mailbox, row, order, number)? {
		return Ok(None);
	}
	db.prepare_cached("UPDATE mailboxes SET next_order = ?2 WHERE mailbox = ?1")?
		.execute(params![mailbox, number + 1])?;
	let due = now + u64::from(wait_days(db, mailbox, relay_wait)?) * DAY;
	db.prepare_cached(
		"INSERT INTO orders (mailbox, number, encoded, by, made, due)
		VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
	)?
	.execute(params![
		mailbox,
		number,
		encoded,
		caller.key.id().as_bytes(),
		now,
		due
	])?;
	recount(db, mailbox)?;
	Ok(Some(number))
}

/// Hides what an order names, under its number; `false` if the mailbox holds none of it.
fn hide_named(
	db: &Connection,
	mailbox: &[u8],
	row: Option<(SpaceId, LogRow)>,
	order: &Order,
	number: u64,
) -> rusqlite::Result<bool> {
	let Some((log, row)) = row else {
		// Only an order to close the mailbox names no log.
		hide(db, mailbox, b"", Hide::Mailbox, b"", number)?;
		return Ok(true);
	};
	let space = log.as_bytes().as_slice();
	match order {
		Order::Purge { change, .. } => {
			let id = bytes(change);
			let accepted: Option<Vec<u8>> = db
				.prepare_cached("SELECT header FROM accepted WHERE log = ?1 AND id = ?2")?
				.query_row(params![row.id, id], |row| row.get(0))
				.optional()?;
			let Some(purge) = accepted
				.map(|header| decoded::<Change>(&header))
				.transpose()?
			else {
				return Ok(false);
			};
			let purges = purge.purges();
			if purges.is_empty() {
				return Ok(false);
			}
			for change in &purges.changes {
				hide(db, mailbox, space, Hide::Content, &bytes(change), number)?;
			}
			for statement in &purges.statements {
				hide(
					db,
					mailbox,
					space,
					Hide::Statement,
					statement.as_bytes(),
					number,
				)?;
			}
			for sealed in &purges.blobs {
				hide(db, mailbox, space, Hide::Blob, &bytes(sealed), number)?;
			}
		}
		Order::BadItems { items, .. } => {
			let changes = change_items(db, row.id)?;
			let others = other_items(db, row.id)?;
			let mut bad = BTreeSet::new();
			let mut holds = false;
			for item in items {
				if let Some(change) = changes.get(item) {
					bad.insert(change.clone());
					holds = true;
				} else if others.contains(item.as_slice()) {
					holds = true;
				}
			}
			if !holds {
				return Ok(false);
			}
			for item in items {
				hide(db, mailbox, space, Hide::Item, item, number)?;
			}
			for change in with_descendants(db, row.id, bad)? {
				hide(db, mailbox, space, Hide::Change, &change, number)?;
			}
		}
		Order::Release { blobs, .. } => {
			// It hides nothing: the files become temporary once the wait time has passed.
			let mut query = db.prepare_cached(
				"SELECT EXISTS (SELECT 1 FROM blobs WHERE log = ?1 AND sealed = ?2)",
			)?;
			let mut holds = false;
			for sealed in blobs {
				holds |=
					query.query_row(params![row.id, bytes(sealed)], |row| row.get::<_, bool>(0))?;
			}
			return Ok(holds);
		}
		Order::ReleaseRecipes { changes, .. } => {
			// Nor does it hide these: they are sent until the wait time has passed.
			let mut query = db.prepare_cached(
				"SELECT EXISTS (SELECT 1 FROM recipes WHERE log = ?1 AND id = ?2 AND recipe != x'')",
			)?;
			let mut holds = false;
			for change in changes {
				holds |=
					query.query_row(params![row.id, bytes(change)], |row| row.get::<_, bool>(0))?;
			}
			return Ok(holds);
		}
		Order::RemoveLog { .. } => hide(db, mailbox, space, Hide::Log, b"", number)?,
		Order::Close => hide(db, mailbox, b"", Hide::Mailbox, b"", number)?,
	}
	Ok(true)
}

/// Cancels an order: what it hid is listed and sent again.
pub(super) fn cancel(db: &Connection, mailbox: &[u8], number: u64) -> rusqlite::Result<()> {
	let removed = forget(db, mailbox, number)?;
	if removed {
		recount(db, mailbox)?;
	}
	Ok(())
}

/// Forgets an order, its objections and what it hides; whether there was one.
fn forget(db: &Connection, mailbox: &[u8], number: u64) -> rusqlite::Result<bool> {
	let removed = db
		.prepare_cached("DELETE FROM orders WHERE mailbox = ?1 AND number = ?2")?
		.execute(params![mailbox, number])?;
	db.prepare_cached("DELETE FROM objections WHERE mailbox = ?1 AND number = ?2")?
		.execute(params![mailbox, number])?;
	db.prepare_cached("DELETE FROM hidden WHERE mailbox = ?1 AND number = ?2")?
		.execute(params![mailbox, number])?;
	Ok(removed > 0)
}

/// An open or stopped order of a mailbox.
pub(super) fn order(
	db: &Connection,
	mailbox: &[u8],
	number: u64,
) -> rusqlite::Result<Option<Order>> {
	db.prepare_cached("SELECT encoded FROM orders WHERE mailbox = ?1 AND number = ?2")?
		.query_row(params![mailbox, number], |row| row.get::<_, Vec<u8>>(0))
		.optional()?
		.map(|encoded| decode_order(&encoded))
		.transpose()
}

/// Records an objection, which stops the order. An order names at most
/// [`MOST_OBJECTIONS`] keys; later objections stop it all the same.
pub(super) fn object(
	db: &Connection,
	mailbox: &[u8],
	number: u64,
	key: KeyId,
) -> rusqlite::Result<()> {
	let stopped = db
		.prepare_cached("UPDATE orders SET due = NULL WHERE mailbox = ?1 AND number = ?2")?
		.execute(params![mailbox, number])?;
	if stopped == 0 {
		return Ok(());
	}
	let count: usize = db
		.prepare_cached("SELECT COUNT(*) FROM objections WHERE mailbox = ?1 AND number = ?2")?
		.query_row(params![mailbox, number], |row| row.get(0))?;
	if count < MOST_OBJECTIONS {
		db.prepare_cached(
			"INSERT OR IGNORE INTO objections (mailbox, number, key) VALUES (?1, ?2, ?3)",
		)?
		.execute(params![mailbox, number, key.as_bytes()])?;
	}
	Ok(())
}

/// Lifts the objections to a stopped order, which waits its wait time again from `now`. An
/// open order it leaves as it is.
pub(super) fn lift(
	db: &Connection,
	mailbox: &[u8],
	number: u64,
	now: u64,
	relay_wait: u32,
) -> rusqlite::Result<()> {
	let due = now + u64::from(wait_days(db, mailbox, relay_wait)?) * DAY;
	let lifted = db
		.prepare_cached(
			"UPDATE orders SET due = ?3 WHERE mailbox = ?1 AND number = ?2 AND due IS NULL",
		)?
		.execute(params![mailbox, number, due])?;
	if lifted > 0 {
		db.prepare_cached("DELETE FROM objections WHERE mailbox = ?1 AND number = ?2")?
			.execute(params![mailbox, number])?;
	}
	Ok(())
}

/// The orders of a mailbox, open or stopped, by number.
pub(super) fn states(db: &Connection, mailbox: &[u8]) -> rusqlite::Result<Vec<OrderState>> {
	let mut query = db.prepare_cached(
		"SELECT number, encoded, by, made, due FROM orders WHERE mailbox = ?1 ORDER BY number",
	)?;
	let rows = query.query_map([mailbox], |row| {
		Ok((
			row.get::<_, u64>(0)?,
			row.get::<_, Vec<u8>>(1)?,
			row.get::<_, Vec<u8>>(2)?,
			row.get::<_, u64>(3)?,
			row.get::<_, Option<u64>>(4)?,
		))
	})?;
	let mut objections = db.prepare_cached(
		"SELECT key FROM objections WHERE mailbox = ?1 AND number = ?2 ORDER BY key",
	)?;
	let mut states = Vec::new();
	for row in rows {
		let (number, encoded, by, made, due) = row?;
		let keys =
			objections.query_map(params![mailbox, number], |row| row.get::<_, Vec<u8>>(0))?;
		states.push(OrderState {
			number,
			order: decode_order(&encoded)?,
			by: key_id(&by)?,
			made,
			due,
			objections: keys
				.map(|key| key_id(&key?))
				.collect::<rusqlite::Result<_>>()?,
		});
	}
	Ok(states)
}

/// Carries out an order whose wait time has passed; `false` if it is no longer due, as it
/// was cancelled or stopped meanwhile.
pub(super) fn carry_out(
	store: &MailboxStore,
	db: &Connection,
	work: &mut Work,
	mailbox: &[u8],
	number: u64,
	now: u64,
) -> Result<bool, MailboxError> {
	let order: Option<(Vec<u8>, Option<u64>)> = db
		.prepare_cached("SELECT encoded, due FROM orders WHERE mailbox = ?1 AND number = ?2")?
		.query_row(params![mailbox, number], |row| {
			Ok((row.get(0)?, row.get(1)?))
		})
		.optional()?;
	let Some((encoded, Some(due))) = order else {
		return Ok(false);
	};
	if due > now {
		return Ok(false);
	}
	let order = decode_order(&encoded)?;
	let row = match log_of(&order) {
		Some(log) => log_row(db, mailbox, log)?.map(|row| (log, row)),
		None => None,
	};
	match (&order, row) {
		(Order::Close, _) => {
			close(store, db, work, mailbox, now)?;
			return Ok(true);
		}
		(Order::RemoveLog { .. }, Some((log, row))) => {
			remove_log(store, db, work, mailbox, log, row.id)?;
		}
		(Order::Purge { .. } | Order::BadItems { .. }, Some((log, row))) => {
			destroy_hidden(store, db, work, mailbox, log, row.id, number)?;
		}
		(Order::Release { blobs, .. }, Some((_, row))) => {
			let mut temporary =
				db.prepare_cached("UPDATE blobs SET kept = 0 WHERE log = ?1 AND sealed = ?2")?;
			for sealed in blobs {
				temporary.execute(params![row.id, bytes(sealed)])?;
			}
		}
		(Order::ReleaseRecipes { changes, .. }, Some((_, row))) => {
			// Of those that the mailbox holds: it is asked for none that it never had.
			let mut release =
				db.prepare_cached("UPDATE recipes SET recipe = x'' WHERE log = ?1 AND id = ?2")?;
			for change in changes {
				release.execute(params![row.id, bytes(change)])?;
			}
		}
		// The log is gone already.
		_ => {}
	}
	forget(db, mailbox, number)?;
	recount(db, mailbox)?;
	Ok(true)
}

/// Destroys what a purge or an order of bad items hides, and keeps what it destroyed out for
/// good.
fn destroy_hidden(
	store: &MailboxStore,
	db: &Connection,
	work: &mut Work,
	mailbox: &[u8],
	log: SpaceId,
	row: i64,
	number: u64,
) -> Result<(), MailboxError> {
	let space = log.as_bytes().as_slice();
	let hid: Vec<(u8, Vec<u8>)> = {
		let mut query = db.prepare_cached(
			"SELECT kind, id FROM hidden WHERE mailbox = ?1 AND log = ?2 AND number = ?3",
		)?;
		let rows = query.query_map(params![mailbox, space, number], |row| {
			Ok((row.get(0)?, row.get(1)?))
		})?;
		rows.collect::<Result<_, _>>()?
	};
	let mut freed: i64 = 0;
	let mut blobs = BTreeSet::new();
	let mut changes = BTreeSet::new();
	for (kind, id) in hid {
		match kind {
			2 => {
				freed += drop_payload(db, row, &id)?;
				freed += drop_beside(db, row, decoded(&id)?)?;
				hide(db, mailbox, space, Hide::Content, &id, 0)?;
			}
			3 => {
				freed += delete(db, "record_keys", "statement", row, &id)?;
				hide(db, mailbox, space, Hide::Statement, &id, 0)?;
			}
			4 => {
				freed += delete(db, "blob_keys", "sealed", row, &id)?;
				blobs.insert(id.clone());
				hide(db, mailbox, space, Hide::Blob, &id, 0)?;
			}
			5 => {
				changes.insert(id);
			}
			_ => {
				let sealed: Option<Vec<u8>> = db
					.prepare_cached("SELECT sealed FROM blob_keys WHERE log = ?1 AND item = ?2")?
					.query_row(params![row, id], |row| row.get(0))
					.optional()?;
				blobs.extend(sealed);
				freed += delete(db, "record_keys", "item", row, &id)?;
				freed += delete(db, "blob_keys", "item", row, &id)?;
				freed += delete(db, "pages", "item", row, &id)?;
				hide(db, mailbox, space, Hide::Item, &id, 0)?;
			}
		}
	}
	// What builds on a bad change goes with it, the changes that came since included.
	for id in with_descendants(db, row, changes)? {
		freed += drop_change(db, row, &id)?;
		hide(db, mailbox, space, Hide::Change, &id, 0)?;
	}
	// A blob goes with its last key.
	let mut keyed = db
		.prepare_cached("SELECT EXISTS (SELECT 1 FROM blob_keys WHERE log = ?1 AND sealed = ?2)")?;
	for sealed in blobs {
		if !keyed.query_row(params![row, sealed], |row| row.get::<_, bool>(0))? {
			freed += super::blobs::delete(store, db, work, mailbox, space, row, &sealed)?;
		}
	}
	add_used(db, mailbox, -freed)?;
	Ok(())
}

/// Deletes the rows of a log whose `column` is `id`; the bytes of their keys, pages or
/// payloads.
fn delete(
	db: &Connection,
	table: &str,
	column: &str,
	log: i64,
	id: &[u8],
) -> rusqlite::Result<i64> {
	let held = match table {
		"pages" => "page",
		"payloads" => "payload",
		_ => "key",
	};
	let size: i64 = db
		.prepare_cached(&format!(
			"SELECT IFNULL(SUM(LENGTH({held})), 0) FROM {table} WHERE log = ?1 AND {column} = ?2"
		))?
		.query_row(params![log, id], |row| row.get(0))?;
	db.prepare_cached(&format!(
		"DELETE FROM {table} WHERE log = ?1 AND {column} = ?2"
	))?
	.execute(params![log, id])?;
	Ok(size)
}

/// Deletes a change's sealed payload; the bytes it took.
fn drop_payload(db: &Connection, log: i64, id: &[u8]) -> rusqlite::Result<i64> {
	delete(db, "payloads", "id", log, id)
}

/// Deletes a change whole: its header, payload, recipe and keys, accepted or waiting; the
/// bytes they took.
fn drop_change(db: &Connection, log: i64, id: &[u8]) -> rusqlite::Result<i64> {
	let mut freed = drop_payload(db, log, id)?;
	freed += drop_beside(db, log, decoded(id)?)?;
	for table in ["accepted", "waiting"] {
		freed += db
			.prepare_cached(&format!(
				"SELECT IFNULL(SUM(LENGTH(header)), 0) FROM {table} WHERE log = ?1 AND id = ?2"
			))?
			.query_row(params![log, id], |row| row.get::<_, i64>(0))?;
		db.prepare_cached(&format!("DELETE FROM {table} WHERE log = ?1 AND id = ?2"))?
			.execute(params![log, id])?;
	}
	db.prepare_cached("DELETE FROM parents WHERE log = ?1 AND child = ?2")?
		.execute(params![log, id])?;
	db.prepare_cached("DELETE FROM waiting_on WHERE log = ?1 AND child = ?2")?
		.execute(params![log, id])?;
	Ok(freed)
}

/// The tables of what a log holds, by its row number.
const CONTENT_TABLES: [&str; 13] = [
	"accepted",
	"parents",
	"waiting",
	"waiting_on",
	"payloads",
	"recipes",
	"does_without",
	"change_keys",
	"record_keys",
	"blob_keys",
	"pages",
	"blobs",
	"damaged",
];

/// The other tables that name a log by its row number: who may use it, and what it takes no
/// more.
const LOG_TABLES: [&str; 4] = ["listed", "added", "rejected", "gone"];

/// Whether the logs of a mailbox hold anything that [`empty_logs`] destroys, also while an order
/// hides it.
pub(super) fn holds(db: &Connection, mailbox: &[u8]) -> rusqlite::Result<bool> {
	for table in CONTENT_TABLES {
		let holds = db
			.prepare_cached(&format!(
				"SELECT EXISTS (SELECT 1 FROM logs AS l JOIN {table} AS t ON t.log = l.id
				WHERE l.mailbox = ?1)"
			))?
			.query_row([mailbox], |row| row.get(0))?;
		if holds {
			return Ok(true);
		}
	}
	Ok(false)
}

/// Destroys what the logs of a mailbox hold, and leaves the logs, their access lists, the
/// orders on them, and what they take no more.
pub(super) fn empty_logs(
	store: &MailboxStore,
	db: &Connection,
	work: &mut Work,
	mailbox: &[u8],
) -> Result<(), MailboxError> {
	let files: Vec<(Vec<u8>, Vec<u8>)> = {
		let mut query = db.prepare_cached(
			"SELECT l.log, b.sealed FROM blobs AS b JOIN logs AS l ON l.id = b.log
			WHERE l.mailbox = ?1",
		)?;
		let rows = query.query_map([mailbox], |row| Ok((row.get(0)?, row.get(1)?)))?;
		rows.collect::<Result<_, _>>()?
	};
	for (space, sealed) in files {
		work.files.push(store.blob_path(mailbox, &space, &sealed));
	}
	for table in CONTENT_TABLES {
		db.prepare_cached(&format!(
			"DELETE FROM {table} WHERE log IN (SELECT id FROM logs WHERE mailbox = ?1)"
		))?
		.execute([mailbox])?;
	}
	Ok(())
}

/// Removes a log and all it holds, what was destroyed in it included, and the orders on it.
fn remove_log(
	store: &MailboxStore,
	db: &Connection,
	work: &mut Work,
	mailbox: &[u8],
	log: SpaceId,
	row: i64,
) -> Result<(), MailboxError> {
	for table in CONTENT_TABLES.into_iter().chain(LOG_TABLES) {
		db.prepare_cached(&format!("DELETE FROM {table} WHERE log = ?1"))?
			.execute([row])?;
	}
	db.prepare_cached("DELETE FROM logs WHERE id = ?1")?
		.execute([row])?;
	db.prepare_cached("DELETE FROM hidden WHERE mailbox = ?1 AND log = ?2")?
		.execute(params![mailbox, log.as_bytes()])?;
	for state in states(db, mailbox)? {
		if log_of(&state.order) == Some(log) {
			forget(db, mailbox, state.number)?;
		}
	}
	// The guest passes of the keys that stood in this log alone.
	keys::drop_dependent(db, mailbox)?;
	work.folders.push(store.log_folder(mailbox, log.as_bytes()));
	Ok(())
}

/// Closes a mailbox: destroys all it holds, and the mailbox, whose token opens it no more.
pub(super) fn close(
	store: &MailboxStore,
	db: &Connection,
	work: &mut Work,
	mailbox: &[u8],
	now: u64,
) -> Result<(), MailboxError> {
	let logs: Vec<(i64, Vec<u8>)> = {
		let mut query = db.prepare_cached("SELECT id, log FROM logs WHERE mailbox = ?1")?;
		let rows = query.query_map([mailbox], |row| Ok((row.get(0)?, row.get(1)?)))?;
		rows.collect::<Result<_, _>>()?
	};
	for (row, log) in logs {
		remove_log(store, db, work, mailbox, space_id(&log)?, row)?;
	}
	for table in [
		"mailboxes",
		"owners",
		"orders",
		"objections",
		"hidden",
		"passes",
		"uploads",
		"recovery",
		"recovery_keys",
		"recovery_joins",
	] {
		db.prepare_cached(&format!("DELETE FROM {table} WHERE mailbox = ?1"))?
			.execute([mailbox])?;
	}
	db.prepare_cached("INSERT OR REPLACE INTO closed (mailbox, at) VALUES (?1, ?2)")?
		.execute(params![mailbox, now])?;
	work.folders.push(store.mailbox_folder(mailbox));
	Ok(())
}
