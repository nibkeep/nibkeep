//! The mailboxes as `nibkeep/mailbox/2` reads and changes them: [`Mailboxes`] for
//! [`MailboxStore`], with the rules of section 5 of the specification.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::Read;

use nibkeep_base::cbor::{self, FromCbor, ToCbor as _, Value};
use nibkeep_base::{ChangeId, Hash, SpaceId, StatementId};
use nibkeep_crypto::KeyId;
use nibkeep_log::{
	AccountPage, Change, HeaderLog, HeaderStore as _, HeaderVerdict, Parcel, PayloadFate,
	SealedRecipe, Uploader, WrappedBlobKey, WrappedChangeKey, WrappedKey,
};
use nibkeep_sync::mailbox::{
	Access, AddedKey, Caller, Decided, FoundMailbox, GuestPass, Inventory, LeavingOwner, LogState,
	MOST_LOGS, MOST_OF_ONE_KEY, MOST_OF_ONE_MAILBOX, MOST_PASSES, MailboxOffer, MailboxState,
	Mailboxes, Order, PASS_LIFETIME, RecoveryCopy, Refusal, Token,
};
use nibkeep_sync::{BlobBytes, Challenge, Holding, Listed, item_id};
use rusqlite::{Connection, OptionalExtension as _, params};

use super::headers::{SqlHeaderStore, bytes, decoded};
use super::{
	DAY, Hide, Hides, LogRow, MAX_DRIFT, MOST_LIMITS, MailboxError, MailboxStore, Of, Place, Work,
	add_used, hidden, hidden_all, key_id, keys, log_row, orders, plans, recount, recovery,
	space_id,
};

/// The item ID of a change, complete or not.
pub(super) fn change_item(id: ChangeId, complete: bool) -> [u8; 32] {
	item_id(&Holding::Change {
		id,
		millis: 0,
		depth: 0,
		complete,
	})
}

/// The wait time of a mailbox, in days: the one an owner device set, or the relay's.
pub(super) fn wait_days(db: &Connection, mailbox: &[u8], relay: u32) -> rusqlite::Result<u32> {
	let set: Option<Option<u32>> = db
		.prepare_cached("SELECT wait FROM mailboxes WHERE mailbox = ?1")?
		.query_row([mailbox], |row| row.get(0))
		.optional()?;
	Ok(set.flatten().unwrap_or(relay))
}

/// Whose upload limit binds `caller` in a mailbox, in every log, and whose waiting changes
/// count with its own: its own, if it is an owner device or on a list; else that of the
/// listed replica that added its key. The state shows the same.
pub(super) fn payer(db: &Connection, mailbox: &[u8], caller: KeyId) -> rusqlite::Result<KeyId> {
	let key = caller.as_bytes();
	let by: Option<Vec<u8>> = db
		.prepare_cached(
			"SELECT CASE WHEN EXISTS (SELECT 1 FROM owners
					WHERE mailbox = ?1 AND key = ?2 AND until IS NULL)
				OR EXISTS (SELECT 1 FROM listed AS d JOIN logs AS l ON l.id = d.log
					WHERE l.mailbox = ?1 AND d.key = ?2 AND d.until IS NULL)
			THEN NULL ELSE (SELECT MIN(a.by) FROM added AS a JOIN logs AS l ON l.id = a.log
				WHERE l.mailbox = ?1 AND a.key = ?2) END",
		)?
		.query_row(params![mailbox, key], |row| row.get(0))?;
	by.map_or(Ok(caller), |by| key_id(&by))
}

/// What `key` uploaded to a mailbox today, by the day of `now` in UTC.
pub(super) fn uploaded(
	db: &Connection,
	mailbox: &[u8],
	key: KeyId,
	now: u64,
) -> rusqlite::Result<u64> {
	let row: Option<(u64, u64)> = db
		.prepare_cached("SELECT day, bytes FROM uploads WHERE mailbox = ?1 AND key = ?2")?
		.query_row(params![mailbox, key.as_bytes()], |row| {
			Ok((row.get(0)?, row.get(1)?))
		})
		.optional()?;
	Ok(match row {
		Some((day, bytes)) if day == now / DAY => bytes,
		_ => 0,
	})
}

/// How many bytes more `key` may upload to a mailbox today, where each replica may upload
/// `limit` in a day, and all of them together [`MOST_LIMITS`] times that, whatever keys come
/// and go.
pub(super) fn may_still_upload(
	db: &Connection,
	mailbox: &[u8],
	key: KeyId,
	(limit, now): (u64, u64),
) -> rusqlite::Result<u64> {
	let own = limit.saturating_sub(uploaded(db, mailbox, key, now)?);
	let all = limit.saturating_mul(MOST_LIMITS);
	Ok(own.min(all.saturating_sub(plans::taken(db, mailbox, now)?)))
}

/// Whether `key` may upload `bytes` more to a mailbox today.
pub(super) fn may_upload(
	db: &Connection,
	mailbox: &[u8],
	key: KeyId,
	bytes: u64,
	limit: (u64, u64),
) -> rusqlite::Result<bool> {
	Ok(bytes <= may_still_upload(db, mailbox, key, limit)?)
}

/// Counts `bytes` that `key` uploaded to a mailbox.
pub(super) fn count_upload(
	db: &Connection,
	mailbox: &[u8],
	key: KeyId,
	bytes: u64,
	now: u64,
) -> rusqlite::Result<()> {
	if bytes == 0 {
		return Ok(());
	}
	let total = uploaded(db, mailbox, key, now)?.saturating_add(bytes);
	db.prepare_cached(
		"INSERT OR REPLACE INTO uploads (mailbox, key, day, bytes) VALUES (?1, ?2, ?3, ?4)",
	)?
	.execute(params![mailbox, key.as_bytes(), now / DAY, total])?;
	plans::count_taken(db, mailbox, signed(bytes), now)
}

/// Gives back `bytes` that `key` set aside on `day` but did not upload: only on that day, as
/// a later one counts anew.
pub(super) fn give_back(
	db: &Connection,
	mailbox: &[u8],
	key: KeyId,
	bytes: u64,
	day: u64,
) -> rusqlite::Result<()> {
	if bytes > 0 {
		let given_back = db
			.prepare_cached(
				"UPDATE uploads SET bytes = MAX(0, bytes - ?3) WHERE mailbox = ?1 AND key = ?2
				AND day = ?4",
			)?
			.execute(params![mailbox, key.as_bytes(), bytes, day])?;
		if given_back > 0 {
			plans::count_taken(db, mailbox, -signed(bytes), day * DAY)?;
		}
	}
	Ok(())
}

fn size(bytes: &[u8]) -> u64 {
	bytes.len() as u64
}

fn signed(bytes: u64) -> i64 {
	i64::try_from(bytes).unwrap_or(i64::MAX)
}

/// The encoding of an order, as `[24]` carries it.
pub(super) fn encode_order(order: &Order) -> Vec<u8> {
	let value = match order {
		Order::Purge { log, change } => vec![1_u8.to_cbor(), log.to_cbor(), change.to_cbor()],
		Order::BadItems { log, items } => vec![
			2_u8.to_cbor(),
			log.to_cbor(),
			Value::Array(items.iter().map(|id| Value::Bytes(id.to_vec())).collect()),
		],
		Order::Release { log, blobs } => vec![3_u8.to_cbor(), log.to_cbor(), blobs.to_cbor()],
		Order::RemoveLog { log } => vec![4_u8.to_cbor(), log.to_cbor()],
		Order::Close => vec![5_u8.to_cbor()],
		Order::ReleaseRecipes { log, changes } => {
			vec![6_u8.to_cbor(), log.to_cbor(), changes.to_cbor()]
		}
	};
	cbor::encode(&Value::Array(value))
}

/// An order from its encoding.
pub(super) fn decode_order(bytes: &[u8]) -> rusqlite::Result<Order> {
	fn read<T: FromCbor>(value: &Value) -> rusqlite::Result<T> {
		T::from_cbor(value).map_err(|_| super::conversion("an order that does not read"))
	}
	let wrong = || super::conversion("an order that does not read");
	let Ok(Value::Array(items)) = cbor::decode(bytes) else {
		return Err(wrong());
	};
	let kind: u8 = items.first().map_or_else(|| Err(wrong()), read)?;
	Ok(match (kind, items.as_slice()) {
		(1, [_, log, change]) => Order::Purge {
			log: read(log)?,
			change: read(change)?,
		},
		(2, [_, log, Value::Array(ids)]) => Order::BadItems {
			log: read(log)?,
			items: ids
				.iter()
				.map(|id| match id {
					Value::Bytes(id) => id.as_slice().try_into().map_err(|_| wrong()),
					_ => Err(wrong()),
				})
				.collect::<rusqlite::Result<_>>()?,
		},
		(3, [_, log, blobs]) => Order::Release {
			log: read(log)?,
			blobs: read(blobs)?,
		},
		(4, [_, log]) => Order::RemoveLog { log: read(log)? },
		(5, [_]) => Order::Close,
		(6, [_, log, changes]) => Order::ReleaseRecipes {
			log: read(log)?,
			changes: read(changes)?,
		},
		_ => return Err(wrong()),
	})
}

/// Logs by their row, mailbox, space ID and first change.
type Logs = Vec<(i64, Vec<u8>, Vec<u8>, Vec<u8>)>;

/// Drops, from every log, the changes that waited 30 days for their parents, with their
/// payloads, recipes and keys; returns how many.
pub(super) fn drop_expired(db: &Connection, now: u64) -> Result<usize, MailboxError> {
	let Some(until) = now.checked_sub(nibkeep_log::MAX_WAIT_MILLIS) else {
		return Ok(0);
	};
	let logs: Logs = {
		let mut query = db.prepare(
			"SELECT DISTINCT l.id, l.mailbox, l.log, l.first FROM waiting AS w
			JOIN logs AS l ON l.id = w.log WHERE w.since <= ?1",
		)?;
		let rows = query.query_map([until], |row| {
			Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
		})?;
		rows.collect::<Result<_, _>>()?
	};
	let mut dropped = 0;
	for (row, mailbox, log, first) in logs {
		let mut header_log = HeaderLog::with_store(
			space_id(&log)?,
			decoded(&first)?,
			MAX_DRIFT,
			SqlHeaderStore::new(db, row),
		);
		let gone = header_log.drop_expired(now)?;
		let mut delta = header_log.into_store().delta;
		for id in &gone {
			delta -= drop_beside(db, row, *id)?;
		}
		dropped += gone.len();
		// What an order hides is not counted, so the mailbox is counted anew where one
		// hides any of the log.
		let hides = Hides::of(db, &mailbox, space_id(&log)?)?;
		if hides.all || !hides.changes.is_empty() || !hides.content.is_empty() {
			recount(db, &mailbox)?;
		} else {
			add_used(db, &mailbox, delta)?;
		}
	}
	Ok(dropped)
}

/// Deletes what the mailbox keeps of a change beside its header and payload: its wrapped keys
/// and its recipe, or the notes of who does without that; the bytes they took.
pub(super) fn drop_beside(db: &Connection, log: i64, id: ChangeId) -> rusqlite::Result<i64> {
	let id = bytes(&id);
	let size: i64 = db
		.prepare_cached(
			"SELECT (SELECT IFNULL(SUM(LENGTH(key)), 0) FROM change_keys
					WHERE log = ?1 AND change = ?2)
				+ (SELECT IFNULL(SUM(LENGTH(recipe)), 0) FROM recipes WHERE log = ?1 AND id = ?2)",
		)?
		.query_row(params![log, id], |row| row.get(0))?;
	db.prepare_cached("DELETE FROM change_keys WHERE log = ?1 AND change = ?2")?
		.execute(params![log, id])?;
	db.prepare_cached("DELETE FROM recipes WHERE log = ?1 AND id = ?2")?
		.execute(params![log, id])?;
	forget_does_without(db, log, &id)?;
	Ok(size)
}

/// Forgets who does without a change's recipe.
fn forget_does_without(db: &Connection, log: i64, id: &[u8]) -> rusqlite::Result<()> {
	db.prepare_cached("DELETE FROM does_without WHERE log = ?1 AND change = ?2")?
		.execute(params![log, id])?;
	Ok(())
}

/// Whether the mailbox holds a change's recipe, or an order released it.
fn has_recipe(db: &Connection, log: i64, id: &[u8]) -> rusqlite::Result<bool> {
	db.prepare_cached("SELECT EXISTS (SELECT 1 FROM recipes WHERE log = ?1 AND id = ?2)")?
		.query_row(params![log, id], |row| row.get(0))
}

/// Whether `key` said that it does without a change's recipe.
fn does_without(db: &Connection, log: i64, id: &[u8], key: KeyId) -> rusqlite::Result<bool> {
	db.prepare_cached(
		"SELECT EXISTS (SELECT 1 FROM does_without WHERE log = ?1 AND change = ?2 AND key = ?3)",
	)?
	.query_row(params![log, id, key.as_bytes()], |row| row.get(0))
}

/// The item IDs of a log's wrapped keys, as `query` gives them, each with what its key is of,
/// but those of which `hides` names either.
fn key_items(
	db: &Connection,
	query: &str,
	log: i64,
	(items, of): (&HashSet<Vec<u8>>, &HashSet<Vec<u8>>),
) -> rusqlite::Result<Vec<[u8; 32]>> {
	let mut query = db.prepare_cached(query)?;
	let mut rows = query.query([log])?;
	let mut listed = Vec::new();
	while let Some(row) = rows.next()? {
		let item = row.get_ref(0)?.as_blob()?;
		if !items.contains(item) && !of.contains(row.get_ref(1)?.as_blob()?) {
			listed.push(
				item.try_into()
					.map_err(|_| super::conversion("an item's ID"))?,
			);
		}
	}
	Ok(listed)
}

/// The changes of a log as it lists them to `caller`: those that no order hides, each complete
/// once the mailbox holds its sealed payload, a key from its author or an owner device that
/// stands, and the recipe that its header names, if it names one, or an order released that,
/// or `caller` does without it.
fn change_holdings(
	db: &Connection,
	(mailbox, caller): (&[u8], KeyId),
	log: i64,
	hides: &Hides,
) -> rusqlite::Result<Vec<Holding>> {
	let owners: BTreeSet<KeyId> = keys::owners(db, mailbox)?.standing().collect();
	let with_payload: BTreeSet<Vec<u8>> = {
		let mut query = db.prepare_cached("SELECT id FROM payloads WHERE log = ?1")?;
		let ids = query.query_map([log], |row| row.get(0))?;
		ids.collect::<rusqlite::Result<_>>()?
	};
	let recipe_settled: BTreeSet<Vec<u8>> = {
		let mut query = db.prepare_cached(
			"SELECT id FROM recipes WHERE log = ?1
			UNION ALL SELECT change FROM does_without WHERE log = ?1 AND key = ?2",
		)?;
		let ids = query.query_map(params![log, caller.as_bytes()], |row| row.get(0))?;
		ids.collect::<rusqlite::Result<_>>()?
	};
	let mut keyed: HashMap<Vec<u8>, Vec<KeyId>> = HashMap::new();
	{
		let mut query = db.prepare_cached("SELECT change, by FROM change_keys WHERE log = ?1")?;
		let rows = query.query_map([log], |row| {
			Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?))
		})?;
		for pair in rows {
			let (change, by) = pair?;
			keyed.entry(change).or_default().push(key_id(&by)?);
		}
	}
	let mut holdings = Vec::new();
	let mut query = db.prepare_cached(
		"SELECT id, millis, depth, author, names_recipe FROM accepted WHERE log = ?1
		UNION ALL SELECT id, millis, depth, author, names_recipe FROM waiting WHERE log = ?1",
	)?;
	let changes = query.query_map([log], |row| {
		Ok((
			row.get::<_, Vec<u8>>(0)?,
			row.get::<_, u64>(1)?,
			row.get::<_, u64>(2)?,
			row.get::<_, Vec<u8>>(3)?,
			row.get::<_, bool>(4)?,
		))
	})?;
	for change in changes {
		let (id, millis, depth, author, names_recipe) = change?;
		if hides.changes.contains(&id) {
			continue;
		}
		let author = key_id(&author)?;
		let complete = !hides.content.contains(&id)
			&& with_payload.contains(&id)
			&& (!names_recipe || recipe_settled.contains(&id))
			&& keyed
				.get(&id)
				.is_some_and(|keys| keys.iter().any(|by| *by == author || owners.contains(by)));
		holdings.push(Holding::Change {
			id: decoded(&id)?,
			millis,
			depth,
			complete,
		});
	}
	Ok(holdings)
}

impl MailboxStore {
	/// The log of a caller's mailbox that it may read now: `None` if the mailbox does not
	/// hold it, or an order hides all of it.
	fn open_log(
		db: &Connection,
		caller: &Caller,
		log: SpaceId,
	) -> rusqlite::Result<Option<LogRow>> {
		let mailbox = caller.mailbox.as_bytes();
		if hidden_all(db, mailbox, log)? {
			return Ok(None);
		}
		log_row(db, mailbox, log)
	}

	/// The log of a caller's mailbox that takes what it uploads now: as [`Self::open_log`],
	/// but `None` where the mailbox's plan keeps nothing or ended at `now`, or the caller's key
	/// does not stand.
	fn taking_log(
		db: &Connection,
		caller: &Caller,
		log: SpaceId,
		now: u64,
	) -> rusqlite::Result<Option<LogRow>> {
		let Some(row) = Self::open_log(db, caller, log)? else {
			return Ok(None);
		};
		let takes = keys::takes_from(db, caller.mailbox.as_bytes(), row.id, caller.key.id(), now)?;
		Ok(takes.then_some(row))
	}

	/// Runs `call` as [`MailboxStore::write`] does, if the caller is an owner device that
	/// stands: looked at anew in the same transaction, so that no other connection removes the
	/// key between what the relay allowed and what it then does.
	fn write_as_owner<T>(
		&self,
		caller: &Caller,
		call: impl FnOnce(&Connection, &mut Work) -> Result<Decided<T>, MailboxError>,
	) -> Result<Decided<T>, MailboxError> {
		self.write(|db, work| {
			if keys::owners(db, caller.mailbox.as_bytes())?.stands(&caller.key.id()) {
				call(db, work)
			} else {
				Ok(Err(Refusal::NotAllowed))
			}
		})
	}

	/// Keeps the recipe that `came` with a change that the log holds, if it holds none yet and
	/// the header names this one, and the limits of `payer` and of the mailbox allow it; else
	/// notes that `caller` does without it, if it said so. Whether it kept a recipe.
	fn keep_recipe(
		&self,
		(db, work): (&Connection, &mut Work),
		caller: &Caller,
		(log, change): (i64, &Change),
		(came, does_without): (Option<SealedRecipe>, bool),
		(payer, limit, now): (KeyId, u64, u64),
	) -> Result<bool, MailboxError> {
		let id = bytes(&change.id());
		if change.recipe().is_none() || has_recipe(db, log, &id)? {
			return Ok(false);
		}
		let mailbox = caller.mailbox.as_bytes();
		if let Some(recipe) = came.filter(|recipe| recipe.is_named(change.recipe())) {
			let encoded = cbor::to_vec(&recipe);
			let length = size(&encoded);
			if !may_upload(db, mailbox, payer, length, (limit, now))?
				|| !super::blobs::room_for(self, db, work, mailbox, length)?
			{
				return Ok(false);
			}
			db.prepare_cached("INSERT INTO recipes (log, id, recipe) VALUES (?1, ?2, ?3)")?
				.execute(params![log, id, encoded])?;
			forget_does_without(db, log, &id)?;
			add_used(db, mailbox, signed(length))?;
			count_upload(db, mailbox, payer, length, now)?;
			return Ok(true);
		}
		if does_without {
			db.prepare_cached(
				"INSERT OR IGNORE INTO does_without (log, change, key) VALUES (?1, ?2, ?3)",
			)?
			.execute(params![log, id, caller.key.id().as_bytes()])?;
		}
		Ok(false)
	}
}

impl Mailboxes for MailboxStore {
	type Error = MailboxError;

	fn now(&self) -> u64 {
		self.time()
	}

	fn connect(&mut self, caller: &Caller) -> Result<bool, MailboxError> {
		if self.place.is_none() {
			let of = Of::Key(caller.key.id());
			self.place = Place::take(&self.shared, of, MOST_OF_ONE_KEY);
		}
		Ok(self.place.is_some())
	}

	fn enter(&mut self, caller: &Caller) -> Result<bool, MailboxError> {
		if self.entered.is_none() {
			let of = Of::Mailbox(caller.mailbox);
			self.entered = Place::take(&self.shared, of, MOST_OF_ONE_MAILBOX);
		}
		Ok(self.entered.is_some())
	}

	fn known_endpoints(&mut self) -> Result<BTreeSet<[u8; 32]>, MailboxError> {
		self.standing_endpoints()
	}

	fn access(&mut self, caller: &Caller) -> Result<Option<Access>, MailboxError> {
		let now = self.time();
		self.read(|db| Ok(access(db, caller, now)?))
	}

	fn welcome(&mut self, caller: &Caller) -> Result<Option<Access>, MailboxError> {
		let now = self.time();
		self.write(|db, _| {
			let access = access(db, caller, now)?;
			if access.is_some() {
				db.prepare_cached(
					"INSERT OR REPLACE INTO endpoints (key, endpoint, seen) VALUES (?1, ?2, ?3)",
				)?
				.execute(params![
					caller.key.id().as_bytes(),
					caller.endpoint.as_slice(),
					now
				])?;
				plans::count_connection(db, caller.mailbox.as_bytes(), now)?;
			}
			Ok(access)
		})
	}

	fn trusts(&mut self, issuer: &[u8; 32]) -> Result<bool, MailboxError> {
		self.read(|db| Ok(plans::trusts(db, issuer)?))
	}

	fn open(&mut self, token: &Token, caller: &Caller) -> Result<bool, MailboxError> {
		let now = self.time();
		self.write(|db, _| Ok(plans::open(db, token, caller.key.id(), now)?))
	}

	fn present(
		&mut self,
		pass: &[u8; 16],
		endpoint: &[u8; 32],
	) -> Result<Option<u64>, MailboxError> {
		let now = self.time();
		self.write(|db, _| {
			// A pass works once, and counts among the mailbox's until it expires.
			let until: Option<u64> = db
				.prepare_cached(
					"UPDATE passes SET presented = 1 WHERE pass = ?1 AND presented = 0
					RETURNING until",
				)?
				.query_row([pass.as_slice()], |row| row.get(0))
				.optional()?;
			if until.is_none_or(|until| now > until) {
				return Ok(None);
			}
			let forwarded = now + PASS_LIFETIME;
			db.prepare_cached("INSERT OR REPLACE INTO guests (endpoint, until) VALUES (?1, ?2)")?
				.execute(params![endpoint.as_slice(), forwarded])?;
			Ok(Some(forwarded))
		})
	}

	fn state(&mut self, caller: &Caller, access: &Access) -> Result<MailboxState, MailboxError> {
		let now = self.time();
		let settings = self.settings();
		self.read(|db| {
			let mailbox = caller.mailbox.as_bytes();
			let used: u64 = db
				.prepare_cached("SELECT used FROM mailboxes WHERE mailbox = ?1")?
				.query_row([mailbox], |row| row.get(0))?;
			let plan = plans::plan(db, mailbox)?
				.ok_or(rusqlite::Error::QueryReturnedNoRows)?
				.plan;
			let mut logs = Vec::new();
			for &log in &access.logs {
				let Some(row) = log_row(db, mailbox, log)? else {
					continue;
				};
				let (list, leaving) = keys::list(db, row.id)?;
				let mut added = {
					let mut query =
						db.prepare_cached("SELECT key, by FROM added WHERE log = ?1")?;
					let pairs = query.query_map([row.id], |row| {
						Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?))
					})?;
					pairs
						.map(|pair| {
							let (key, by) = pair?;
							Ok(AddedKey {
								key: key_id(&key)?,
								by: key_id(&by)?,
							})
						})
						.collect::<rusqlite::Result<Vec<_>>>()?
				};
				added.sort();
				logs.push(LogState {
					log,
					first: row.first,
					list,
					added,
					leaving,
				});
			}
			let owners = keys::owners(db, mailbox)?;
			let mut leaving: Vec<LeavingOwner> = owners
				.devices()
				.iter()
				.filter_map(|device| {
					device.removed.map(|removal| LeavingOwner {
						key: device.key,
						until: removal.until,
						by: removal.by,
						older: removal.older,
					})
				})
				.collect();
			leaving.sort_unstable();
			Ok(MailboxState {
				storage: plan.storage,
				used,
				wait: wait_days(db, mailbox, settings.wait)?,
				upload: settings.upload,
				uploaded: settings.upload.saturating_sub(may_still_upload(
					db,
					mailbox,
					payer(db, mailbox, caller.key.id())?,
					(settings.upload, now),
				)?),
				owners: owners.standing().collect(),
				logs,
				orders: orders::states(db, mailbox)?,
				leaving,
				forwards: plan.forwards,
				ends: plan.ends,
				destroys: plan
					.ends
					.filter(|_| plan.ended(now))
					.map(|ends| plans::destroys(ends, settings.wait)),
				empties: plans::empties(db, mailbox, settings.wait)?,
				recovery: Some(recovery::state(db, mailbox)?),
			})
		})
	}

	fn set_log(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		first: ChangeId,
		list: &[KeyId],
	) -> Result<Decided<()>, MailboxError> {
		let now = self.time();
		let relay_wait = self.settings().wait;
		self.write_as_owner(caller, |db, _| {
			let mailbox = caller.mailbox.as_bytes();
			let row = match log_row(db, mailbox, log)? {
				Some(row) if row.first != first => {
					return Ok(Err(Refusal::Broken(
						"another first change of a log".to_owned(),
					)));
				}
				Some(row) => {
					// The keys that listed replicas added hold until the list is set.
					db.prepare_cached("DELETE FROM added WHERE log = ?1")?
						.execute([row.id])?;
					row.id
				}
				None => {
					let count: usize = db
						.prepare_cached("SELECT COUNT(*) FROM logs WHERE mailbox = ?1")?
						.query_row([mailbox], |row| row.get(0))?;
					if count >= MOST_LOGS {
						return Ok(Err(Refusal::Broken("a log too many".to_owned())));
					}
					db.prepare_cached(
						"INSERT INTO logs (mailbox, log, first) VALUES (?1, ?2, ?3)",
					)?
					.execute(params![
						mailbox,
						log.as_bytes(),
						bytes(&first)
					])?;
					db.last_insert_rowid()
				}
			};
			let until = now + u64::from(wait_days(db, mailbox, relay_wait)?) * DAY;
			keys::set_list(db, row, list, caller.key.id(), (now, until))?;
			keys::drop_dependent(db, mailbox)?;
			Ok(Ok(()))
		})
	}

	fn set_owners(
		&mut self,
		caller: &Caller,
		owners: &[KeyId],
	) -> Result<Decided<()>, MailboxError> {
		let now = self.time();
		let relay_wait = self.settings().wait;
		self.write(|db, _| {
			let mailbox = caller.mailbox.as_bytes();
			let by = caller.key.id();
			let mut devices = keys::owners(db, mailbox)?;
			// Also one that a younger owner device removed, which takes itself back.
			if !devices.may_set(&by) {
				return Ok(Err(Refusal::NotAllowed));
			}
			let until = now + u64::from(wait_days(db, mailbox, relay_wait)?) * DAY;
			devices.set(by, owners, until);
			keys::keep_owners(db, mailbox, &devices)?;
			keys::drop_dependent(db, mailbox)?;
			Ok(Ok(()))
		})
	}

	fn set_recovery(
		&mut self,
		caller: &Caller,
		copy: Option<&RecoveryCopy>,
	) -> Result<Decided<()>, MailboxError> {
		let now = self.time();
		self.write_as_owner(caller, |db, _| {
			let mailbox = caller.mailbox.as_bytes();
			if copy.is_some() && !plans::takes(db, mailbox, now)? {
				return Ok(Err(Refusal::NotAllowed));
			}
			recovery::set(db, mailbox, caller.key.id(), copy)?;
			Ok(Ok(()))
		})
	}

	fn find(&mut self, recovery: &KeyId) -> Result<Vec<FoundMailbox>, MailboxError> {
		self.read(|db| Ok(recovery::find(db, *recovery)?))
	}

	fn recover(&mut self, caller: &Caller, recovery: &KeyId) -> Result<Decided<()>, MailboxError> {
		let now = self.time();
		self.write(|db, _| Ok(recovery::recover(db, caller, *recovery, now)?))
	}

	fn inventory(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		after: Option<&Hash>,
	) -> Result<Inventory, MailboxError> {
		super::copies::inventory(self, caller, log, after)
	}

	fn prove(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		challenges: &[Challenge],
	) -> Result<Vec<Option<[u8; 32]>>, MailboxError> {
		super::copies::prove(self, caller, log, challenges)
	}

	fn add_key(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		key: KeyId,
	) -> Result<Decided<()>, MailboxError> {
		self.write(|db, _| {
			let mailbox = caller.mailbox.as_bytes();
			let Some(row) = log_row(db, mailbox, log)? else {
				return Ok(Err(Refusal::NotAllowed));
			};
			let by = caller.key.id();
			// A key that another added adds none: so a log has one added key for each owner
			// device and each key on its list at most, which the state may list.
			let may: bool = db
				.prepare_cached(
					"SELECT EXISTS (SELECT 1 FROM owners
						WHERE mailbox = ?1 AND key = ?3 AND until IS NULL)
					OR EXISTS (SELECT 1 FROM listed WHERE log = ?2 AND key = ?3 AND until IS NULL)",
				)?
				.query_row(params![mailbox, row.id, by.as_bytes()], |row| row.get(0))?;
			if !may {
				return Ok(Err(Refusal::NotAllowed));
			}
			db.prepare_cached("INSERT OR REPLACE INTO added (log, by, key) VALUES (?1, ?2, ?3)")?
				.execute(params![row.id, by.as_bytes(), key.as_bytes()])?;
			// Of the key that this one took the place of.
			keys::drop_dependent(db, mailbox)?;
			Ok(Ok(()))
		})
	}

	fn order(
		&mut self,
		caller: &Caller,
		order: &Order,
	) -> Result<Decided<Option<u64>>, MailboxError> {
		let now = self.time();
		let wait = self.settings().wait;
		self.write_as_owner(caller, |db, _| {
			Ok(Ok(orders::take(db, caller, order, now, wait)?))
		})
	}

	fn order_of(&mut self, caller: &Caller, number: u64) -> Result<Option<Order>, MailboxError> {
		self.read(|db| Ok(orders::order(db, caller.mailbox.as_bytes(), number)?))
	}

	fn cancel(&mut self, caller: &Caller, number: u64) -> Result<Decided<()>, MailboxError> {
		self.write_as_owner(caller, |db, _| {
			orders::cancel(db, caller.mailbox.as_bytes(), number)?;
			Ok(Ok(()))
		})
	}

	fn object(&mut self, caller: &Caller, number: u64) -> Result<Decided<()>, MailboxError> {
		let now = self.time();
		self.write(|db, _| {
			let Some(access) = access(db, caller, now)? else {
				return Ok(Err(Refusal::NotAllowed));
			};
			let Some(order) = orders::order(db, caller.mailbox.as_bytes(), number)? else {
				return Ok(Ok(()));
			};
			if !access.may_object(&order) {
				return Ok(Err(Refusal::NotAllowed));
			}
			orders::object(db, caller.mailbox.as_bytes(), number, caller.key.id())?;
			Ok(Ok(()))
		})
	}

	fn lift(&mut self, caller: &Caller, number: u64) -> Result<Decided<()>, MailboxError> {
		let now = self.time();
		let wait = self.settings().wait;
		self.write_as_owner(caller, |db, _| {
			orders::lift(db, caller.mailbox.as_bytes(), number, now, wait)?;
			Ok(Ok(()))
		})
	}

	fn set_wait(&mut self, caller: &Caller, days: u32) -> Result<Decided<()>, MailboxError> {
		if days < self.settings().wait {
			return Ok(Err(Refusal::Broken(
				"a wait time under the relay's".to_owned(),
			)));
		}
		let now = self.time();
		let relay_wait = self.settings().wait;
		self.write_as_owner(caller, |db, _| {
			let mailbox = caller.mailbox.as_bytes();
			let current = wait_days(db, mailbox, relay_wait)?;
			// A longer wait time holds at once; a shorter one once the current has passed.
			if days >= current {
				db.prepare_cached(
					"UPDATE mailboxes SET wait = ?2, wait_next = NULL, wait_from = NULL
					WHERE mailbox = ?1",
				)?
				.execute(params![mailbox, days])?;
			} else {
				db.prepare_cached(
					"UPDATE mailboxes SET wait_next = ?2, wait_from = ?3 WHERE mailbox = ?1",
				)?
				.execute(params![
					mailbox,
					days,
					now + u64::from(current) * DAY
				])?;
			}
			Ok(Ok(()))
		})
	}

	fn guest_pass(&mut self, caller: &Caller) -> Result<Decided<GuestPass>, MailboxError> {
		let now = self.time();
		self.write(|db, _| {
			let mailbox = caller.mailbox.as_bytes();
			// A key that no longer stands gets none.
			if access(db, caller, now)?.is_none_or(|access| !access.stands()) {
				return Ok(Err(Refusal::NotAllowed));
			}
			// A mailbox ordered closed gives none.
			let closing: bool = db
				.prepare_cached(
					"SELECT EXISTS (SELECT 1 FROM hidden WHERE mailbox = ?1 AND kind = 0
						AND number > 0)",
				)?
				.query_row([mailbox], |row| row.get(0))?;
			if closing {
				return Ok(Err(Refusal::NotAllowed));
			}
			// Nor one whose plan does not forward, or ended.
			if plans::plan(db, mailbox)?.is_none_or(|row| !row.plan.forwards || row.plan.ended(now))
			{
				return Ok(Err(Refusal::NotAllowed));
			}
			// Presented or not, until they expire.
			let working: usize = db
				.prepare_cached("SELECT COUNT(*) FROM passes WHERE mailbox = ?1 AND until >= ?2")?
				.query_row(params![mailbox, now], |row| row.get(0))?;
			if working >= MOST_PASSES {
				return Ok(Err(Refusal::Busy));
			}
			let mut pass = [0; 16];
			getrandom::fill(&mut pass).map_err(std::io::Error::other)?;
			let until = now + PASS_LIFETIME;
			db.prepare_cached(
				"INSERT INTO passes (pass, mailbox, by, until) VALUES (?1, ?2, ?3, ?4)",
			)?
			.execute(params![
				pass.as_slice(),
				mailbox,
				caller.key.id().as_bytes(),
				until
			])?;
			Ok(Ok(GuestPass { pass, until }))
		})
	}

	/// Every wrapped key read at once, which a sync does not do ([`Self::listed`]).
	fn holdings(&mut self, caller: &Caller, log: SpaceId) -> Result<Vec<Holding>, MailboxError> {
		let listed = self.listed(caller, log)?;
		let mut holdings = listed.whole;
		for item in listed.record_keys.iter().chain(&listed.blob_keys) {
			holdings.extend(self.key(caller, log, item)?);
		}
		Ok(holdings)
	}

	fn listed(&mut self, caller: &Caller, log: SpaceId) -> Result<Listed, MailboxError> {
		self.read(|db| {
			let mailbox = caller.mailbox.as_bytes();
			let Some(row) = Self::open_log(db, caller, log)? else {
				return Ok(Listed::default());
			};
			let hides = Hides::of(db, mailbox, log)?;
			let mut holdings = change_holdings(db, (mailbox, caller.key.id()), row.id, &hides)?;
			let record_keys = key_items(
				db,
				"SELECT item, statement FROM record_keys WHERE log = ?1",
				row.id,
				(&hides.items, &hides.statements),
			)?;
			let blob_keys = key_items(
				db,
				"SELECT item, sealed FROM blob_keys WHERE log = ?1",
				row.id,
				(&hides.items, &hides.blobs),
			)?;
			let mut query =
				db.prepare_cached("SELECT id, issued, item FROM pages WHERE log = ?1")?;
			let pages = query.query_map([row.id], |row| {
				Ok((
					row.get::<_, Vec<u8>>(0)?,
					row.get::<_, u64>(1)?,
					row.get::<_, Vec<u8>>(2)?,
				))
			})?;
			for page in pages {
				let (id, issued, item) = page?;
				if hides.items.contains(&item) {
					continue;
				}
				holdings.push(Holding::Account {
					id: decoded(&id)?,
					issued,
				});
			}
			Ok(Listed {
				whole: holdings,
				record_keys,
				blob_keys,
			})
		})
	}

	fn key(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		item: &[u8; 32],
	) -> Result<Option<Holding>, MailboxError> {
		self.read(|db| {
			let mailbox = caller.mailbox.as_bytes();
			let Some(row) = Self::open_log(db, caller, log)? else {
				return Ok(None);
			};
			if hidden(db, mailbox, log, Hide::Item, item)? {
				return Ok(None);
			}
			let read = |query: &str| -> rusqlite::Result<Option<(Vec<u8>, Vec<u8>)>> {
				db.prepare_cached(query)?
					.query_row(params![row.id, item], |row| Ok((row.get(0)?, row.get(1)?)))
					.optional()
			};
			if let Some((statement, key)) =
				read("SELECT statement, key FROM record_keys WHERE log = ?1 AND item = ?2")?
			{
				if hidden(db, mailbox, log, Hide::Statement, &statement)? {
					return Ok(None);
				}
				return Ok(Some(Holding::RecordKey {
					statement: StatementId::from_bytes(
						statement
							.as_slice()
							.try_into()
							.map_err(|_| super::conversion("a statement ID"))?,
					),
					key: decoded(&key)?,
				}));
			}
			let Some((sealed, key)) =
				read("SELECT sealed, key FROM blob_keys WHERE log = ?1 AND item = ?2")?
			else {
				return Ok(None);
			};
			if hidden(db, mailbox, log, Hide::Blob, &sealed)? {
				return Ok(None);
			}
			Ok(Some(Holding::BlobKey {
				sealed: decoded(&sealed)?,
				key: decoded(&key)?,
			}))
		})
	}

	fn parcel(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		id: ChangeId,
		complete: bool,
	) -> Result<Option<Parcel>, MailboxError> {
		let mut noted = None;
		let parcel = self.read(|db| {
			let mailbox = caller.mailbox.as_bytes();
			let Some(row) = Self::open_log(db, caller, log)? else {
				return Ok(None);
			};
			let key = bytes(&id);
			if hidden(db, mailbox, log, Hide::Change, &key)? {
				return Ok(None);
			}
			let store = SqlHeaderStore::new(db, row.id);
			let header_log = HeaderLog::with_store(log, row.first, MAX_DRIFT, store);
			let Some(change) = header_log.header(id)? else {
				return Ok(None);
			};
			if hidden(db, mailbox, log, Hide::Content, &key)? {
				return Ok(Some(Parcel {
					change,
					payload: None,
					recipe: None,
					keys: Vec::new(),
				}));
			}
			let payload = header_log.payload(id)?;
			let recipe: Option<Vec<u8>> = db
				.prepare_cached("SELECT recipe FROM recipes WHERE log = ?1 AND id = ?2")?
				.query_row(params![row.id, key], |row| row.get(0))
				.optional()?;
			let recipe: Option<SealedRecipe> = (recipe.filter(|recipe| !recipe.is_empty()))
				.map(|recipe| decoded(&recipe))
				.transpose()?;
			if complete && does_without(db, row.id, &key, caller.key.id())? {
				noted = Some(row.id);
			}
			let mut keys: Vec<WrappedChangeKey> = Vec::new();
			let mut query = db.prepare_cached(
				"SELECT key FROM change_keys WHERE log = ?1 AND change = ?2 ORDER BY by",
			)?;
			let rows = query.query_map(params![row.id, key], |row| row.get::<_, Vec<u8>>(0))?;
			for wrapped in rows {
				let wrapped: WrappedChangeKey = decoded(&wrapped?)?;
				if !keys.contains(&wrapped) {
					keys.push(wrapped);
				}
			}
			Ok(Some(Parcel {
				change,
				payload,
				recipe,
				keys,
			}))
		})?;
		// It asks for what the mailbox called complete for it, so it lacks the recipe now.
		if let Some(log) = noted {
			self.write(|db, _| {
				db.prepare_cached(
					"DELETE FROM does_without WHERE log = ?1 AND change = ?2 AND key = ?3",
				)?
				.execute(params![log, bytes(&id), caller.key.id().as_bytes()])?;
				Ok(())
			})?;
		}
		if let Some(parcel) = &parcel {
			let payload = parcel
				.payload
				.as_ref()
				.map_or(0, |sealed| size(&cbor::to_vec(sealed)));
			let recipe = (parcel.recipe.as_ref()).map_or(0, |sealed| size(&cbor::to_vec(sealed)));
			let keys: u64 = parcel.keys.iter().map(|key| size(&cbor::to_vec(key))).sum();
			let header = size(&cbor::to_vec(&parcel.change));
			self.note_given(caller.mailbox.as_bytes(), header + payload + recipe + keys);
		}
		Ok(parcel)
	}

	fn page(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		id: &Hash,
	) -> Result<Option<Vec<u8>>, MailboxError> {
		let page = self.read(|db| {
			let mailbox = caller.mailbox.as_bytes();
			let Some(row) = Self::open_log(db, caller, log)? else {
				return Ok(None);
			};
			let page: Option<(Vec<u8>, Vec<u8>)> = db
				.prepare_cached("SELECT page, item FROM pages WHERE log = ?1 AND id = ?2")?
				.query_row(params![row.id, bytes(id)], |row| {
					Ok((row.get(0)?, row.get(1)?))
				})
				.optional()?;
			let Some((page, item)) = page else {
				return Ok(None);
			};
			if hidden(db, mailbox, log, Hide::Item, &item)? {
				return Ok(None);
			}
			Ok(Some(page))
		})?;
		if let Some(page) = &page {
			self.note_given(caller.mailbox.as_bytes(), size(page));
		}
		Ok(page)
	}

	fn receive_change(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		parcel: Parcel,
		does_without: bool,
	) -> Result<bool, MailboxError> {
		let now = self.time();
		let limit = self.settings().upload;
		self.write(|db, work| {
			let mailbox = caller.mailbox.as_bytes();
			let Some(row) = Self::taking_log(db, caller, log, now)? else {
				return Ok(false);
			};
			let id = parcel.id();
			let key = bytes(&id);
			let uploader = caller.key.id();
			let payer = payer(db, mailbox, uploader)?;
			// Every header received counts against the upload limit, whether the relay
			// takes it or not: what it rejects for good, it remembers. Over its limit, a
			// replica uploads nothing more that day, headers included.
			let header = size(&cbor::to_vec(&parcel.change));
			if !may_upload(db, mailbox, payer, header, (limit, now))? {
				return Ok(false);
			}
			count_upload(db, mailbox, payer, header, now)?;
			// What an order hides or destroyed is taken from no replica, nor what builds on
			// a change that an order of bad items names.
			let mut whole_hidden = hidden(db, mailbox, log, Hide::Change, &key)?
				|| hidden(db, mailbox, log, Hide::Item, &change_item(id, true))?
				|| hidden(db, mailbox, log, Hide::Item, &change_item(id, false))?;
			for parent in parcel.change.parents() {
				whole_hidden =
					whole_hidden || hidden(db, mailbox, log, Hide::Change, &bytes(parent))?;
			}
			if whole_hidden {
				return Ok(false);
			}
			let content_hidden = hidden(db, mailbox, log, Hide::Content, &key)?;
			let mut header_log =
				HeaderLog::with_store(log, row.first, MAX_DRIFT, SqlHeaderStore::new(db, row.id));
			// A header may take the mailbox a little over its storage limit, but no further.
			if header_log.header(id)?.is_none() && !super::blobs::fits_beside(db, mailbox, header)?
			{
				return Ok(false);
			}
			let has_payload = header_log.store().has_payload(id)?;
			let mut payload = parcel.payload.filter(|payload| {
				!content_hidden && !has_payload && payload.hash() == *parcel.change.payload_hash()
			});
			let payload_bytes = payload
				.as_ref()
				.map_or(0, |sealed| size(&cbor::to_vec(sealed)));
			// Room is made only for a payload that the log keeps, once it decided.
			if payload.is_some()
				&& !(may_upload(db, mailbox, payer, payload_bytes, (limit, now))?
					&& super::blobs::fits(db, mailbox, payload_bytes)?)
			{
				payload = None;
			}
			// The waiting changes of a key that a listed replica added count against that
			// replica's, so that a new key does not bring room for more.
			let received =
				header_log.receive(parcel.change.clone(), payload, Uploader::from(payer), now)?;
			let mut delta = header_log.into_store().delta;
			let taken = matches!(
				received.verdict,
				HeaderVerdict::Accepted | HeaderVerdict::Waiting
			);
			let kept_payload = received.payload == PayloadFate::Kept;
			if kept_payload {
				// It fits, as `fits` said: nothing else took room since.
				super::blobs::room_for(self, db, work, mailbox, payload_bytes)?;
				count_upload(db, mailbox, payer, payload_bytes, now)?;
			}
			let holds = taken || received.verdict == HeaderVerdict::Held;
			let key_bytes = match parcel.keys.first() {
				Some(wrapped) if holds && !content_hidden => {
					keep_change_key(db, caller, (row.id, &key), wrapped, (payer, limit, now))?
				}
				_ => None,
			};
			let kept_key = key_bytes.is_some();
			delta += signed(key_bytes.unwrap_or_default());
			// What the log rejected with it goes, keys and recipes too.
			for (rejected, _) in &received.rejected {
				delta -= drop_beside(db, row.id, *rejected)?;
			}
			add_used(db, mailbox, delta)?;
			let recipe = if holds && !content_hidden {
				let change = (row.id, &parcel.change);
				let recipe = (parcel.recipe, does_without);
				self.keep_recipe((db, work), caller, change, recipe, (payer, limit, now))?
			} else {
				false
			};
			Ok(taken || kept_payload || kept_key || recipe)
		})
	}

	fn receive_record_key(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		statement: StatementId,
		key: WrappedKey,
	) -> Result<bool, MailboxError> {
		let item = item_id(&Holding::RecordKey {
			statement,
			key: key.clone(),
		});
		let encoded = cbor::to_vec(&key);
		self.receive_key(
			caller,
			log,
			(Hide::Statement, statement.as_bytes()),
			item,
			|db, row| {
				db.prepare_cached(
					"INSERT OR IGNORE INTO record_keys (log, item, statement, key) VALUES (?1, ?2, ?3, ?4)",
				)?
				.execute(params![row, item.as_slice(), statement.as_bytes(), encoded])
				.map(|inserted| (inserted > 0).then(|| size(&encoded)))
			},
		)
	}

	fn receive_blob_key(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		sealed: Hash,
		key: WrappedBlobKey,
	) -> Result<bool, MailboxError> {
		let item = item_id(&Holding::BlobKey {
			sealed,
			key: key.clone(),
		});
		let encoded = cbor::to_vec(&key);
		let sealed = bytes(&sealed);
		self.receive_key(caller, log, (Hide::Blob, &sealed), item, |db, row| {
			db.prepare_cached(
				"INSERT OR IGNORE INTO blob_keys (log, item, sealed, key) VALUES (?1, ?2, ?3, ?4)",
			)?
			.execute(params![row, item.as_slice(), sealed, encoded])
			.map(|inserted| (inserted > 0).then(|| size(&encoded)))
		})
	}

	fn receive_page(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		page: Vec<u8>,
	) -> Result<bool, MailboxError> {
		let Ok(read) = AccountPage::from_bytes(&page) else {
			return Ok(false);
		};
		if read.space() != log {
			return Ok(false);
		}
		let now = self.time();
		let limit = self.settings().upload;
		let id = read.id();
		let item = item_id(&Holding::Account {
			id,
			issued: read.issued(),
		});
		// A page is the latest of its author's for its number in the account: a later one
		// replaces it.
		let slot = cbor::encode(&Value::Array(vec![
			read.author().id().to_cbor(),
			read.about().map_or(Value::Null, |about| about.to_cbor()),
			read.kind().number().to_cbor(),
		]));
		self.write(|db, work| {
			let mailbox = caller.mailbox.as_bytes();
			let Some(row) = Self::taking_log(db, caller, log, now)? else {
				return Ok(false);
			};
			if hidden(db, mailbox, log, Hide::Item, &item)? {
				return Ok(false);
			}
			let before: Option<(Vec<u8>, u64, i64)> = db
				.prepare_cached(
					"SELECT id, issued, LENGTH(page) FROM pages WHERE log = ?1 AND slot = ?2",
				)?
				.query_row(params![row.id, slot], |row| {
					Ok((row.get(0)?, row.get(1)?, row.get(2)?))
				})
				.optional()?;
			// As a replica keeps them: a page later than the one it holds, issued later, or at
			// the same time with a larger hash of its encoding.
			if let Some((held, issued, _)) = &before {
				let held: Hash = decoded(held)?;
				if (*issued, held.digest()) >= (read.issued(), id.digest()) {
					return Ok(false);
				}
			}
			let length = size(&page);
			let payer = payer(db, mailbox, caller.key.id())?;
			if !may_upload(db, mailbox, payer, length, (limit, now))?
				|| !super::blobs::room_for(self, db, work, mailbox, length)?
			{
				return Ok(false);
			}
			if let Some((held, _, size)) = before {
				db.prepare_cached("DELETE FROM pages WHERE log = ?1 AND id = ?2")?
					.execute(params![row.id, held])?;
				add_used(db, mailbox, -size)?;
			}
			db.prepare_cached(
				"INSERT INTO pages (log, id, slot, issued, item, page) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
			)?
			.execute(params![
				row.id,
				bytes(&id),
				slot,
				read.issued(),
				item.as_slice(),
				page
			])?;
			add_used(db, mailbox, signed(length))?;
			count_upload(db, mailbox, payer, length, now)?;
			Ok(true)
		})
	}

	fn wanted_blobs(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		asked: &BTreeSet<Hash>,
		most: usize,
	) -> Result<Vec<Hash>, MailboxError> {
		let now = self.time();
		self.read(|db| {
			let mailbox = caller.mailbox.as_bytes();
			let Some(row) = Self::taking_log(db, caller, log, now)? else {
				return Ok(Vec::new());
			};
			let hides = Hides::of(db, mailbox, log)?;
			// Neither one it holds whole nor a temporary file that went.
			let whole: BTreeSet<Vec<u8>> = {
				let mut query = db.prepare_cached(
					"SELECT sealed FROM blobs WHERE log = ?1 AND whole = 1
					UNION SELECT sealed FROM gone WHERE log = ?1",
				)?;
				let rows = query.query_map([row.id], |row| row.get(0))?;
				rows.collect::<rusqlite::Result<_>>()?
			};
			let mut keyed = BTreeSet::new();
			let mut query =
				db.prepare_cached("SELECT item, sealed FROM blob_keys WHERE log = ?1")?;
			let rows = query.query_map([row.id], |row| {
				Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?))
			})?;
			for key in rows {
				let (item, sealed) = key?;
				if hides.items.contains(&item)
					|| hides.blobs.contains(&sealed)
					|| whole.contains(&sealed)
				{
					continue;
				}
				let sealed: Hash = decoded(&sealed)?;
				if !asked.contains(&sealed) {
					keyed.insert(sealed);
				}
			}
			Ok(keyed.into_iter().take(most).collect())
		})
	}

	fn blob_from(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		sealed: &Hash,
		offset: u64,
	) -> Result<Option<(u64, BlobBytes<'_>)>, MailboxError> {
		let shared = self.shared.clone();
		Ok(
			super::blobs::read(self, caller, log, sealed, offset)?.map(|(size, bytes)| {
				let giving: BlobBytes<'_> = Box::new(plans::Giving {
					bytes,
					shared,
					mailbox: caller.mailbox.as_bytes().to_vec(),
					read: 0,
				});
				(size, giving)
			}),
		)
	}

	fn takes_blobs(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		offers: &[MailboxOffer],
	) -> Result<Vec<Option<u64>>, MailboxError> {
		super::blobs::takes(self, caller, log, offers)
	}

	fn receive_blob_from(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		offer: &MailboxOffer,
		offset: u64,
		bytes: &mut dyn Read,
	) -> Result<bool, MailboxError> {
		super::blobs::receive(self, caller, log, offer, offset, bytes)
	}
}

impl MailboxStore {
	/// Takes a wrapped record or blob key, unless an order hides it, by what it wraps the key
	/// of or by its item, or `caller`'s upload limit does not allow it. `insert` keeps it, and
	/// says how many bytes it took if it was new. A key may take the mailbox a little over its
	/// storage limit, as a change's header may ([`super::blobs::fits_beside`]).
	fn receive_key(
		&self,
		caller: &Caller,
		log: SpaceId,
		(kind, of): (Hide, &[u8]),
		item: [u8; 32],
		insert: impl FnOnce(&Connection, i64) -> rusqlite::Result<Option<u64>>,
	) -> Result<bool, MailboxError> {
		let now = self.time();
		let limit = self.settings().upload;
		self.write(|db, _| {
			let mailbox = caller.mailbox.as_bytes();
			let Some(row) = Self::taking_log(db, caller, log, now)? else {
				return Ok(false);
			};
			if hidden(db, mailbox, log, kind, of)? || hidden(db, mailbox, log, Hide::Item, &item)? {
				return Ok(false);
			}
			let payer = payer(db, mailbox, caller.key.id())?;
			// The key's bytes, at most: checked before it is written.
			if !may_upload(db, mailbox, payer, 1, (limit, now))? {
				return Ok(false);
			}
			let Some(length) = insert(db, row.id)? else {
				return Ok(false);
			};
			if !may_upload(db, mailbox, payer, length, (limit, now))?
				|| !super::blobs::fits_beside(db, mailbox, length)?
			{
				undo_key(db, row.id, &item)?;
				return Ok(false);
			}
			add_used(db, mailbox, signed(length))?;
			count_upload(db, mailbox, payer, length, now)?;
			Ok(true)
		})
	}
}

/// Keeps the wrapped key of a change, by its log's row and its ID, that `caller` gave, where
/// there is room for it: the first that each replica gives, and none of its later ones. How
/// many bytes it took, if it was kept, which the caller counts as used.
fn keep_change_key(
	db: &Connection,
	caller: &Caller,
	(log, change): (i64, &[u8]),
	wrapped: &WrappedChangeKey,
	(payer, limit, now): (KeyId, u64, u64),
) -> rusqlite::Result<Option<u64>> {
	let mailbox = caller.mailbox.as_bytes();
	let by = caller.key.id();
	let had: bool = db
		.prepare_cached(
			"SELECT EXISTS (SELECT 1 FROM change_keys WHERE log = ?1 AND change = ?2 AND by = ?3)",
		)?
		.query_row(params![log, change, by.as_bytes()], |row| row.get(0))?;
	let encoded = cbor::to_vec(wrapped);
	let bytes = size(&encoded);
	if had
		|| !may_upload(db, mailbox, payer, bytes, (limit, now))?
		|| !super::blobs::fits_beside(db, mailbox, bytes)?
	{
		return Ok(None);
	}
	db.prepare_cached("INSERT INTO change_keys (log, change, by, key) VALUES (?1, ?2, ?3, ?4)")?
		.execute(params![log, change, by.as_bytes(), encoded])?;
	count_upload(db, mailbox, payer, bytes, now)?;
	Ok(Some(bytes))
}

/// Deletes a key just inserted, by its item, from either table.
fn undo_key(db: &Connection, log: i64, item: &[u8; 32]) -> rusqlite::Result<()> {
	db.execute(
		"DELETE FROM record_keys WHERE log = ?1 AND item = ?2",
		params![log, item.as_slice()],
	)?;
	db.execute(
		"DELETE FROM blob_keys WHERE log = ?1 AND item = ?2",
		params![log, item.as_slice()],
	)?;
	Ok(())
}

/// How `caller` may use its mailbox now, as [`Mailboxes::access`] says.
fn access(db: &Connection, caller: &Caller, now: u64) -> rusqlite::Result<Option<Access>> {
	let mailbox = caller.mailbox.as_bytes();
	let Some(row) = plans::plan(db, mailbox)? else {
		return Ok(None);
	};
	let key = caller.key.id();
	let owners = keys::owners(db, mailbox)?;
	let owner = owners.stands(&key);
	let removed = owners.removal(&key).is_some();
	let mut query = db.prepare_cached(
		"SELECT l.log, (SELECT until IS NULL FROM listed WHERE log = l.id AND key = ?2),
			EXISTS (SELECT 1 FROM added WHERE log = l.id AND key = ?2)
		FROM logs AS l WHERE l.mailbox = ?1 ORDER BY l.log",
	)?;
	let mut rows = query.query(params![mailbox, key.as_bytes()])?;
	let (mut logs, mut stands) = (Vec::new(), Vec::new());
	while let Some(row) = rows.next()? {
		let log = space_id(&row.get::<_, Vec<u8>>(0)?)?;
		// On the list, and standing or removed; or not on it.
		let listed: Option<bool> = row.get(1)?;
		let added: bool = row.get(2)?;
		let here = owner || added || listed == Some(true);
		if here {
			stands.push(log);
		}
		if here || removed || listed.is_some() {
			logs.push(log);
		}
	}
	if !owner && !removed && logs.is_empty() {
		return Ok(None);
	}
	Ok(Some(Access {
		owner,
		may_return: !owner && owners.may_set(&key),
		logs,
		stands,
		takes: row.plan.takes(now),
	}))
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::mailbox::Settings;

	#[test]
	fn what_the_ports_ask_waits_for_no_sync_of_a_mailbox() {
		let folder = std::env::temp_dir().join(format!("nibkeep-ports-ask-{}", std::process::id()));
		let store = MailboxStore::open(&folder, Settings::default()).expect("opens");
		let (answer, answered) = std::sync::mpsc::channel();
		let mut asks = None;
		store
			.write(|_, _| {
				// As a connection writes, another asks.
				let asking = store.clone();
				asks = Some(std::thread::spawn(move || {
					let _ = answer.send(asking.forwards(&[1; 32]));
				}));
				let answered = answered.recv_timeout(std::time::Duration::from_secs(20));
				assert!(!answered.expect("does not wait").expect("reads"));
				Ok(())
			})
			.expect("writes");
		// Until it ends, the other has the store open.
		asks.expect("asks").join().expect("ends");
		drop(store);
		std::fs::remove_dir_all(folder).expect("deletes");
	}

	#[test]
	fn orders_read_as_they_were_written() {
		let log = SpaceId::from_bytes([3; 16]);
		for order in [
			Order::Purge {
				log,
				change: ChangeId::from_hash(Hash::of(b"purge")),
			},
			Order::BadItems {
				log,
				items: vec![[1; 32], [2; 32]],
			},
			Order::Release {
				log,
				blobs: vec![Hash::of(b"one"), Hash::of(b"two")],
			},
			Order::RemoveLog { log },
			Order::Close,
			Order::ReleaseRecipes {
				log,
				changes: vec![ChangeId::from_hash(Hash::of(b"version"))],
			},
		] {
			assert_eq!(decode_order(&encode_order(&order)).ok(), Some(order));
		}
	}
}
