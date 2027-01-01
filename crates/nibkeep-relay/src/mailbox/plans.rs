//! Plans: what a token or the operator lets a mailbox use, the issuers whose tokens the
//! relay takes, the end of a plan, and the use of each mailbox by day
//! ([Mailboxes, section 3](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/mailbox.md#3-tokens-and-links)).

use std::collections::{BTreeSet, HashMap};
use std::sync::PoisonError;

use nibkeep_base::MailboxId;
use nibkeep_crypto::KeyId;
use nibkeep_sync::mailbox::{Plan, Token};
use rusqlite::{Connection, OptionalExtension as _, params};

use super::{DAY, MailboxError, MailboxStore, Shared, Work, keys, mailbox_id, orders};
use nibkeep_sync::mailbox::OwnerDevices;

/// How long the relay keeps a mailbox's use of each day: 92 days, a quarter of a year.
pub const USAGE_DAYS: u64 = 92;

/// What a mailbox took and gave on a day, as the operator reads it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Usage {
	/// The mailbox.
	pub mailbox: MailboxId,
	/// The day, counted from 1970 in UTC.
	pub day: u64,
	/// The bytes that replicas uploaded to it, as their upload limits count them.
	pub taken: u64,
	/// The bytes that it sent replicas: changes, pages and blobs.
	pub given: u64,
	/// The connections that it answered.
	pub connections: u64,
}

/// What a token that the operator gives the relay did, as [`MailboxStore::renew`] says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Renewal {
	/// The plan took the token's storage limit, forwarding and end.
	Renewed,
	/// The plan has the token's serial or a higher one already: nothing changed.
	Current,
	/// The relay keeps no such mailbox: none opened it yet, or it is closed or destroyed.
	NoMailbox,
	/// The token does not work: its issuer is neither the relay's endpoint key nor one that
	/// the operator lists, its signature does not check, its time passed, or its plan ended.
	NotWorking,
	/// The token is for another relay.
	OtherRelay,
	/// Another issuer signs the mailbox's plan.
	OtherIssuer,
}

/// A mailbox's plan, whether the operator set its end by hand, and the issuer and serial of
/// its latest token.
pub(super) struct PlanRow {
	pub(super) plan: Plan,
	pub(super) set_end: bool,
	pub(super) issuer: Vec<u8>,
	pub(super) serial: u64,
}

/// A mailbox's plan, if the relay keeps the mailbox.
pub(super) fn plan(db: &Connection, mailbox: &[u8]) -> rusqlite::Result<Option<PlanRow>> {
	db.prepare_cached(
		"SELECT storage, forwards, ends, set_end, issuer, serial FROM mailboxes
		WHERE mailbox = ?1",
	)?
	.query_row([mailbox], |row| {
		Ok(PlanRow {
			plan: Plan {
				storage: row.get(0)?,
				forwards: row.get(1)?,
				ends: row.get(2)?,
			},
			set_end: row.get(3)?,
			issuer: row.get(4)?,
			serial: row.get(5)?,
		})
	})
	.optional()
}

/// Whether a mailbox takes anything at `now`: the relay keeps it, and its plan keeps what
/// comes and has not ended.
pub(super) fn takes(db: &Connection, mailbox: &[u8], now: u64) -> rusqlite::Result<bool> {
	Ok(plan(db, mailbox)?.is_some_and(|row| row.plan.takes(now)))
}

/// When the relay destroys a mailbox whose plan ended at `since`, or what one holds whose plan
/// keeps nothing since then: once its own wait time, `wait` days, has passed.
pub(super) const fn destroys(since: u64, wait: u32) -> u64 {
	since.saturating_add(wait as u64 * DAY)
}

/// Sets a mailbox's plan at `now`, whether the operator set its end by hand, and the serial
/// of its latest token; and notes since when the plan keeps nothing, where the one before it
/// kept what came.
fn set(
	db: &Connection,
	mailbox: &[u8],
	plan: &Plan,
	(set_end, serial): (bool, u64),
	now: u64,
) -> rusqlite::Result<()> {
	db.prepare_cached(
		"UPDATE mailboxes SET storage = ?2, forwards = ?3, ends = ?4, serial = ?5, set_end = ?7,
			stopped = CASE WHEN ?2 IS NOT NULL THEN NULL WHEN storage IS NOT NULL THEN ?6
				ELSE stopped END
		WHERE mailbox = ?1",
	)?
	.execute(params![
		mailbox,
		plan.storage,
		plan.forwards,
		plan.ends,
		serial,
		now,
		set_end
	])?;
	Ok(())
}

/// When the relay destroys what a mailbox holds, as its plan keeps nothing: `None` for one
/// whose plan keeps what comes, or that holds nothing. A recovery file counts, and so does what
/// an order hides until its time comes, though neither counts as used.
pub(super) fn empties(db: &Connection, mailbox: &[u8], wait: u32) -> rusqlite::Result<Option<u64>> {
	let stopped: Option<u64> = db
		.prepare_cached("SELECT stopped FROM mailboxes WHERE mailbox = ?1")?
		.query_row([mailbox], |row| row.get(0))
		.optional()?
		.flatten();
	Ok(match stopped {
		Some(stopped) if super::recovery::keeps(db, mailbox)? || orders::holds(db, mailbox)? => {
			Some(destroys(stopped, wait))
		}
		_ => None,
	})
}

/// Destroys what a mailbox holds whose plan keeps nothing since at least the relay's wait
/// time, `wait` days, before `now`, and leaves its logs and their access lists; `false` if a
/// later plan keeps it.
pub(super) fn empty(
	store: &MailboxStore,
	db: &Connection,
	work: &mut Work,
	mailbox: &[u8],
	(wait, now): (u32, u64),
) -> Result<bool, MailboxError> {
	let stopped: Option<u64> = db
		.prepare_cached("SELECT stopped FROM mailboxes WHERE mailbox = ?1")?
		.query_row([mailbox], |row| row.get(0))
		.optional()?
		.flatten();
	if stopped.is_none_or(|stopped| destroys(stopped, wait) > now) {
		return Ok(false);
	}
	orders::empty_logs(store, db, work, mailbox)?;
	super::recovery::set(db, mailbox, KeyId::from_bytes([0; 32]), None)?;
	db.prepare_cached("UPDATE mailboxes SET stopped = NULL WHERE mailbox = ?1")?
		.execute([mailbox])?;
	super::recount(db, mailbox)?;
	Ok(true)
}

/// Opens a mailbox with `token` for the replica of `key`, or renews its plan, as
/// [`Mailboxes::open`](nibkeep_sync::mailbox::Mailboxes::open) says.
pub(super) fn open(db: &Connection, token: &Token, key: KeyId, now: u64) -> rusqlite::Result<bool> {
	let mailbox = token.mailbox.as_bytes();
	let closed: bool = db
		.prepare_cached("SELECT EXISTS (SELECT 1 FROM closed WHERE mailbox = ?1)")?
		.query_row([mailbox], |row| row.get(0))?;
	if closed {
		return Ok(false);
	}
	if let Some(row) = plan(db, mailbox)? {
		// For an owner device, a token of the plan's issuer: a later one renews it, unless the
		// operator set the plan's end, as it may have been signed before.
		if row.issuer != token.issuer || !keys::owners(db, mailbox)?.stands(&key) {
			return Ok(false);
		}
		if token.serial > row.serial && !row.set_end {
			set(db, mailbox, &token.plan, (false, token.serial), now)?;
		}
		return Ok(true);
	}
	db.prepare_cached(
		"INSERT INTO mailboxes (mailbox, storage, forwards, ends, issuer, serial, opener, opened)
		VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
	)?
	.execute(params![
		mailbox,
		token.plan.storage,
		token.plan.forwards,
		token.plan.ends,
		token.issuer.as_slice(),
		token.serial,
		key.as_bytes(),
		now
	])?;
	keys::keep_owners(db, mailbox, &OwnerDevices::opened_by(key))?;
	Ok(true)
}

/// Whether the operator lists `issuer`.
pub(super) fn trusts(db: &Connection, issuer: &[u8; 32]) -> rusqlite::Result<bool> {
	db.prepare_cached("SELECT EXISTS (SELECT 1 FROM issuers WHERE key = ?1)")?
		.query_row([issuer.as_slice()], |row| row.get(0))
}

/// Counts what a mailbox took or gave back on the day of `now`.
pub(super) fn count_taken(
	db: &Connection,
	mailbox: &[u8],
	bytes: i64,
	now: u64,
) -> rusqlite::Result<()> {
	if bytes != 0 {
		db.prepare_cached(
			"INSERT INTO usage (mailbox, day, taken) VALUES (?1, ?2, MAX(0, ?3))
			ON CONFLICT DO UPDATE SET taken = MAX(0, taken + ?3)",
		)?
		.execute(params![mailbox, now / DAY, bytes])?;
	}
	Ok(())
}

/// How many bytes a mailbox took on the day of `now`.
pub(super) fn taken(db: &Connection, mailbox: &[u8], now: u64) -> rusqlite::Result<u64> {
	let taken = db
		.prepare_cached("SELECT taken FROM usage WHERE mailbox = ?1 AND day = ?2")?
		.query_row(params![mailbox, now / DAY], |row| row.get(0))
		.optional()?;
	Ok(taken.unwrap_or_default())
}

/// Counts a connection that a mailbox answered on the day of `now`.
pub(super) fn count_connection(db: &Connection, mailbox: &[u8], now: u64) -> rusqlite::Result<()> {
	db.prepare_cached(
		"INSERT INTO usage (mailbox, day, connections) VALUES (?1, ?2, 1)
		ON CONFLICT DO UPDATE SET connections = connections + 1",
	)?
	.execute(params![mailbox, now / DAY])?;
	Ok(())
}

/// Destroys a mailbox whose plan ended at least the relay's wait time, `wait` days, before
/// `now`, as an order to close it does; `false` if a token renewed it meanwhile.
pub(super) fn destroy_ended(
	store: &MailboxStore,
	db: &Connection,
	work: &mut Work,
	mailbox: &[u8],
	(wait, now): (u32, u64),
) -> Result<bool, MailboxError> {
	let due = plan(db, mailbox)?
		.and_then(|row| row.plan.ends)
		.is_some_and(|ends| destroys(ends, wait) <= now);
	if due {
		orders::close(store, db, work, mailbox, now)?;
	}
	Ok(due)
}

impl MailboxStore {
	/// Lists `issuer` as a key whose tokens the relay takes, besides its endpoint key: that of
	/// a service that sells plans. `false` if it was listed.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be written.
	pub fn trust(&self, issuer: &[u8; 32]) -> Result<bool, MailboxError> {
		let now = self.time();
		self.write(|db, _| {
			Ok(db.execute(
				"INSERT OR IGNORE INTO issuers (key, added) VALUES (?1, ?2)",
				params![issuer.as_slice(), now],
			)? > 0)
		})
	}

	/// Takes `issuer` off the list of keys whose tokens the relay takes: its tokens open no
	/// mailbox, and renew none, from now on. Plans that its tokens set stay as they are.
	/// `false` if it was not listed.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be written.
	pub fn distrust(&self, issuer: &[u8; 32]) -> Result<bool, MailboxError> {
		self.write(|db, _| {
			Ok(db.execute("DELETE FROM issuers WHERE key = ?1", [issuer.as_slice()])? > 0)
		})
	}

	/// The keys whose tokens the relay takes, besides its endpoint key, as the operator lists
	/// them.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be read.
	pub fn issuers(&self) -> Result<BTreeSet<[u8; 32]>, MailboxError> {
		self.read(|db| {
			let mut query = db.prepare("SELECT key FROM issuers")?;
			let keys = query.query_map([], |row| row.get::<_, Vec<u8>>(0))?;
			let mut issuers = BTreeSet::new();
			for key in keys {
				if let Ok(key) = <[u8; 32]>::try_from(key?) {
					issuers.insert(key);
				}
			}
			Ok(issuers)
		})
	}

	/// Renews a mailbox's plan with a token that the operator gives the relay, as a service
	/// that sells plans sends them, by the rule that holds for a token that an owner device
	/// presents, but also where the operator set the plan's end: `relay` is the relay's
	/// endpoint key.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be read or written.
	pub fn renew(&self, token: &Token, relay: &[u8; 32]) -> Result<Renewal, MailboxError> {
		let now = self.time();
		self.write(|db, _| {
			let trusted = token.issuer == *relay || trusts(db, &token.issuer)?;
			if !(trusted && token.verify() && token.works_at(now)) {
				return Ok(Renewal::NotWorking);
			}
			if token.relay != *relay {
				return Ok(Renewal::OtherRelay);
			}
			let mailbox = token.mailbox.as_bytes();
			let Some(row) = plan(db, mailbox)? else {
				return Ok(Renewal::NoMailbox);
			};
			if row.issuer != token.issuer {
				return Ok(Renewal::OtherIssuer);
			}
			if token.serial <= row.serial {
				return Ok(Renewal::Current);
			}
			set(db, mailbox, &token.plan, (false, token.serial), now)?;
			Ok(Renewal::Renewed)
		})
	}

	/// Sets a mailbox's plan directly, as the operator may. If it has an end, that end stands:
	/// a token that an owner device presents renews the plan no more, whenever it was signed,
	/// until the operator gives the relay a later token ([`MailboxStore::renew`]) or sets a
	/// plan without an end. Its serial stays, so that later tokens of its issuer renew it then.
	/// `false` if the relay keeps no such mailbox, or the plan gives nothing.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be written.
	pub fn set_plan(&self, mailbox: MailboxId, plan: &Plan) -> Result<bool, MailboxError> {
		if !plan.gives_something() {
			return Ok(false);
		}
		let now = self.time();
		self.write(|db, _| {
			let Some(row) = self::plan(db, mailbox.as_bytes())? else {
				return Ok(false);
			};
			let set_end = plan.ends.is_some();
			set(db, mailbox.as_bytes(), plan, (set_end, row.serial), now)?;
			Ok(true)
		})
	}

	/// Sets the storage limit of a mailbox's plan and whether it forwards, as
	/// [`MailboxStore::set_plan`] does, and leaves its end as a token or the operator set it.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be written.
	pub fn set_terms(
		&self,
		mailbox: MailboxId,
		storage: Option<u64>,
		forwards: bool,
	) -> Result<bool, MailboxError> {
		let now = self.time();
		self.write(|db, _| {
			let Some(row) = self::plan(db, mailbox.as_bytes())? else {
				return Ok(false);
			};
			let plan = Plan {
				storage,
				forwards,
				..row.plan
			};
			if !plan.gives_something() {
				return Ok(false);
			}
			let end = (row.set_end, row.serial);
			set(db, mailbox.as_bytes(), &plan, end, now)?;
			Ok(true)
		})
	}

	/// The plan of a mailbox, if the relay keeps it.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be read.
	pub fn plan(&self, mailbox: MailboxId) -> Result<Option<Plan>, MailboxError> {
		self.read(|db| Ok(plan(db, mailbox.as_bytes())?.map(|row| row.plan)))
	}

	/// The key that signed the tokens of `mailbox`'s plan, whose later tokens alone renew it,
	/// if the relay keeps the mailbox; and whether the relay takes that key's tokens, as its
	/// own key, `relay`, or one that the operator lists. A mailbox that another relay's
	/// export brought has the issuer it had there.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be read.
	pub fn plan_issuer(
		&self,
		mailbox: MailboxId,
		relay: &[u8; 32],
	) -> Result<Option<([u8; 32], bool)>, MailboxError> {
		self.read(|db| {
			let Some(row) = plan(db, mailbox.as_bytes())? else {
				return Ok(None);
			};
			let Ok(issuer) = <[u8; 32]>::try_from(row.issuer.as_slice()) else {
				return Ok(None);
			};
			let taken = issuer == *relay || trusts(db, &issuer)?;
			Ok(Some((issuer, taken)))
		})
	}

	/// What mailboxes took and gave on each day from `from`, counted from 1970 in UTC, sorted
	/// by mailbox and day: of `mailbox` alone, if one is given. What they sent in the last
	/// minute may not be counted yet.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be read or written.
	pub fn usage(&self, mailbox: Option<MailboxId>, from: u64) -> Result<Vec<Usage>, MailboxError> {
		self.flush_given()?;
		self.read(|db| {
			let mut query = db.prepare(
				"SELECT mailbox, day, taken, given, connections FROM usage
				WHERE (?1 IS NULL OR mailbox = ?1) AND day >= ?2 ORDER BY mailbox, day",
			)?;
			let rows = query.query_map(
				params![mailbox.as_ref().map(MailboxId::as_bytes), from],
				|row| {
					Ok(Usage {
						mailbox: mailbox_id(&row.get::<_, Vec<u8>>(0)?)?,
						day: row.get(1)?,
						taken: row.get(2)?,
						given: row.get(3)?,
						connections: row.get(4)?,
					})
				},
			)?;
			Ok(rows.collect::<Result<Vec<_>, _>>()?)
		})
	}

	/// Notes that a mailbox sent `bytes` to a replica, which [`MailboxStore::tick`] counts.
	pub(super) fn note_given(&self, mailbox: &[u8], bytes: u64) {
		self.shared.note_given(mailbox, bytes);
	}

	/// Counts in the database what mailboxes sent since it last did.
	pub(super) fn flush_given(&self) -> Result<(), MailboxError> {
		let given = std::mem::take(
			&mut *self
				.shared
				.given
				.lock()
				.unwrap_or_else(PoisonError::into_inner),
		);
		if given.is_empty() {
			return Ok(());
		}
		self.write(|db, _| Ok(count_given(db, given)?))
	}
}

/// Counts in the database what mailboxes sent, by their IDs and days.
fn count_given(db: &Connection, given: HashMap<(Vec<u8>, u64), u64>) -> rusqlite::Result<()> {
	let mut count = db.prepare_cached(
		"INSERT INTO usage (mailbox, day, given) VALUES (?1, ?2, ?3)
		ON CONFLICT DO UPDATE SET given = given + ?3",
	)?;
	for ((mailbox, day), bytes) in given {
		count.execute(params![mailbox, day, bytes])?;
	}
	Ok(())
}

impl Shared {
	/// Notes that a mailbox sent `bytes` to a replica, which [`MailboxStore::tick`] counts.
	pub(super) fn note_given(&self, mailbox: &[u8], bytes: u64) {
		if bytes == 0 {
			return;
		}
		let day = (self.clock)() / DAY;
		let mut given = self.given.lock().unwrap_or_else(PoisonError::into_inner);
		let count = given.entry((mailbox.to_vec(), day)).or_default();
		*count = count.saturating_add(bytes);
	}
}

/// The bytes of a blob that a mailbox sends, which it counts as given once they are read.
pub(super) struct Giving<'a> {
	pub(super) bytes: nibkeep_sync::BlobBytes<'a>,
	pub(super) shared: std::sync::Arc<Shared>,
	pub(super) mailbox: Vec<u8>,
	pub(super) read: u64,
}

impl std::io::Read for Giving<'_> {
	fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
		let read = self.bytes.read(buffer)?;
		self.read += read as u64;
		Ok(read)
	}
}

impl Drop for Giving<'_> {
	fn drop(&mut self) {
		self.shared.note_given(&self.mailbox, self.read);
	}
}

impl Drop for Shared {
	/// Counts what mailboxes sent since the last tick, as the relay stops.
	fn drop(&mut self) {
		let given = std::mem::take(self.given.get_mut().unwrap_or_else(PoisonError::into_inner));
		if !given.is_empty() {
			let db = self.db.get_mut().unwrap_or_else(PoisonError::into_inner);
			// What cannot be counted now is lost: the use is for the operator alone.
			let _ = count_given(db, given);
		}
	}
}
