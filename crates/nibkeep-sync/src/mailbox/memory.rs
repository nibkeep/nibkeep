//! A relay's mailboxes in memory, for tests: [`MemoryMailboxes`].

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use nibkeep_base::{ChangeId, Hash, MailboxId, SpaceId, StatementId};
use nibkeep_crypto::KeyId;
use nibkeep_log::{
	AccountPage, Change, Parcel, SealedPayload, SealedRecipe, WrappedBlobKey, WrappedChangeKey,
	WrappedKey,
};

use super::{
	Access, AddedKey, Caller, Decided, FoundMailbox, GuestPass, Inventory, JOIN_LIFETIME, Leaving,
	LeavingOwner, LogState, MOST_IN_INVENTORY, MOST_JOINS, MOST_LOGS, MOST_OBJECTIONS, MOST_ORDERS,
	MOST_PASSES, MailboxOffer, MailboxState, Mailboxes, Order, OrderState, OwnerDevices,
	PASS_LIFETIME, Plan, RecoveryCopy, RecoveryJoin, RecoveryState, Refusal, Token,
};
use crate::{BlobBytes, Challenge, Holding, item_id};

/// A day, in milliseconds.
const DAY: u64 = 86_400_000;

/// A relay's mailboxes in memory, for tests: they take what section 5 of the specification
/// says, with the labels of blobs, the first wrapped key of each uploader, and the storage
/// and upload limits, but check no change's header, destroy nothing once the wait time ends,
/// and reset no upload count at midnight. An order hides what it names but for a purge's,
/// and a log that an order removes, or all, for one that closes the mailbox. A shorter wait
/// time holds at once, and any number of keys removed from a list may read.
/// Clones share the mailboxes, so that a test reads what a connection did.
#[derive(Clone, Default)]
pub struct MemoryMailboxes {
	inner: Arc<Mutex<Inner>>,
}

impl std::fmt::Debug for MemoryMailboxes {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("MemoryMailboxes").finish_non_exhaustive()
	}
}

/// Why a mailbox in memory failed: only on purpose, as a test asks.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct MemoryError(String);

#[derive(Default)]
struct Inner {
	now: u64,
	/// The relay's wait time, in days.
	wait: u32,
	/// How many bytes each replica may upload in a day.
	upload: u64,
	mailboxes: BTreeMap<MailboxId, Mailbox>,
	/// The replica that opened each mailbox with its token.
	opened: BTreeMap<MailboxId, KeyId>,
	/// The guest passes until they expire.
	passes: BTreeMap<[u8; 16], Pass>,
	forwarded: BTreeMap<[u8; 32], u64>,
	endpoints: BTreeMap<KeyId, [u8; 32]>,
	drawn: u64,
	/// After how many bytes of a blob, either way, the store fails.
	stop_after: Option<u64>,
	/// The keys besides the relay's whose tokens it takes.
	issuers: BTreeSet<[u8; 32]>,
}

struct Pass {
	mailbox: MailboxId,
	/// The replica that asked for it.
	by: KeyId,
	until: u64,
	presented: bool,
}

struct Mailbox {
	plan: Plan,
	/// Since when the plan keeps nothing, where one before it did.
	stopped: Option<u64>,
	/// The issuer and serial of the token that set the plan.
	issuer: [u8; 32],
	serial: u64,
	owners: OwnerDevices,
	opened: u64,
	recovery: Option<(RecoveryCopy, KeyId)>,
	/// The owner device that gave each of the recovery keys first.
	recovery_first: BTreeMap<KeyId, KeyId>,
	/// The replicas that a recovery key made owner devices, the newest first.
	joins: Vec<RecoveryJoin>,
	wait: u32,
	logs: BTreeMap<SpaceId, Log>,
	orders: BTreeMap<u64, Ordered>,
	next_order: u64,
	uploaded: BTreeMap<KeyId, u64>,
}

struct Ordered {
	order: Order,
	by: KeyId,
	made: u64,
	due: Option<u64>,
	objections: BTreeSet<KeyId>,
}

struct Log {
	first: ChangeId,
	list: BTreeSet<KeyId>,
	/// The keys removed from the list, until when they may read, and by which.
	removed: BTreeMap<KeyId, (u64, KeyId)>,
	/// The key that each listed replica added, by that replica.
	added: BTreeMap<KeyId, KeyId>,
	changes: BTreeMap<ChangeId, Stored>,
	record_keys: BTreeMap<[u8; 32], (StatementId, WrappedKey)>,
	blob_keys: BTreeMap<[u8; 32], (Hash, WrappedBlobKey)>,
	pages: BTreeMap<Hash, (u64, Vec<u8>)>,
	blobs: BTreeMap<Hash, Blob>,
	parts: BTreeMap<Hash, Blob>,
	/// The blobs that were lost, as a check of the relay's finds.
	lost: BTreeSet<Hash>,
}

struct Stored {
	change: Change,
	payload: Option<SealedPayload>,
	/// The recipe that its header names.
	recipe: Option<SealedRecipe>,
	/// The replicas that said that they do without its recipe, while it is not held.
	without: BTreeSet<KeyId>,
	/// The first wrapped key that each replica gave.
	keys: BTreeMap<KeyId, WrappedChangeKey>,
	depth: u64,
}

struct Blob {
	bytes: Vec<u8>,
	kept: bool,
	came: u64,
	/// When the relay last read it and found it intact.
	checked: u64,
}

impl Inner {
	fn mailbox(&mut self, id: MailboxId) -> Result<&mut Mailbox, MemoryError> {
		self.mailboxes
			.get_mut(&id)
			.ok_or_else(|| MemoryError("no such mailbox".to_owned()))
	}

	/// Takes away the passes that nobody presented of keys that stand in `mailbox` no more.
	fn drop_passes(&mut self, mailbox: MailboxId) {
		let Some(held) = self.mailboxes.get(&mailbox) else {
			return;
		};
		self.passes.retain(|_, pass| {
			pass.mailbox != mailbox
				|| pass.presented
				|| held.owners.stands(&pass.by)
				|| held.logs.values().any(|log| log.lists(&pass.by))
		});
	}

	/// Does what time brings: destroys the mailboxes whose plans ended, and what those hold
	/// whose plans keep nothing, once the relay's wait time has passed since; and forgets the
	/// keys removed whose time came, and the joins.
	fn pass_time(&mut self) {
		let now = self.now;
		let gone = now.saturating_sub(u64::from(self.wait) * DAY);
		self.mailboxes
			.retain(|_, mailbox| mailbox.plan.ends.is_none_or(|ends| ends > gone));
		for mailbox in self.mailboxes.values_mut() {
			if mailbox.stopped.is_some_and(|stopped| stopped <= gone) {
				mailbox.stopped = None;
				mailbox.recovery = None;
				for log in mailbox.logs.values_mut() {
					log.empty();
				}
			}
			if mailbox.owners.forget(now) {
				mailbox.keep_recovery();
			}
			for log in mailbox.logs.values_mut() {
				log.removed.retain(|_, (until, _)| *until > now);
			}
			mailbox.drop_added();
			mailbox.joins.retain(|join| join.at + JOIN_LIFETIME > now);
		}
	}

	fn log(&mut self, caller: &Caller, log: SpaceId) -> Result<&mut Log, MemoryError> {
		self.mailbox(caller.mailbox)?
			.logs
			.get_mut(&log)
			.ok_or_else(|| MemoryError("no such log".to_owned()))
	}
}

impl Log {
	/// A log that holds nothing yet.
	const fn new(first: ChangeId, list: BTreeSet<KeyId>) -> Self {
		Self {
			first,
			list,
			removed: BTreeMap::new(),
			added: BTreeMap::new(),
			changes: BTreeMap::new(),
			record_keys: BTreeMap::new(),
			blob_keys: BTreeMap::new(),
			pages: BTreeMap::new(),
			blobs: BTreeMap::new(),
			parts: BTreeMap::new(),
			lost: BTreeSet::new(),
		}
	}

	/// Whether it holds anything that [`empty`](Self::empty) destroys, also while an order hides
	/// it.
	fn holds(&self) -> bool {
		!(self.changes.is_empty()
			&& self.record_keys.is_empty()
			&& self.blob_keys.is_empty()
			&& self.pages.is_empty()
			&& self.blobs.is_empty()
			&& self.parts.is_empty())
	}

	/// Destroys what it holds, and leaves who may use it.
	fn empty(&mut self) {
		self.changes.clear();
		self.record_keys.clear();
		self.blob_keys.clear();
		self.pages.clear();
		self.blobs.clear();
		self.parts.clear();
	}

	/// Whether it holds a wrapped key for a sealed blob.
	fn keyed(&self, sealed: &Hash) -> bool {
		self.blob_keys.values().any(|(of, _)| of == sealed)
	}

	/// Whether a key stands on its list, or was added to it.
	fn lists(&self, key: &KeyId) -> bool {
		self.list.contains(key) || self.added.values().any(|added| added == key)
	}
}

impl Mailbox {
	/// The wait time from `now` on, until when a key removed now may read.
	fn until(&self, now: u64) -> u64 {
		now + u64::from(self.wait) * DAY
	}

	/// Takes away the keys that keys which stand no longer added, but in logs whose lists
	/// name those.
	fn drop_added(&mut self) {
		for log in self.logs.values_mut() {
			let Log { list, added, .. } = log;
			added.retain(|by, _| self.owners.stands(by) || list.contains(by));
		}
	}

	/// Takes away the recovery keys where neither the device that gave the key first nor the
	/// one that set the file may set the owner devices, and with the last one the file.
	fn keep_recovery(&mut self) {
		let Some((copy, by)) = &mut self.recovery else {
			return;
		};
		let (owners, first) = (&self.owners, &mut self.recovery_first);
		copy.keys.retain(|key| {
			if first.get(key).is_some_and(|first| owners.may_set(first)) {
				return true;
			}
			if owners.may_set(by) {
				first.insert(*key, *by);
				return true;
			}
			first.remove(key);
			false
		});
		if copy.keys.is_empty() {
			self.recovery = None;
		}
	}

	/// Takes a plan, and notes since when it keeps nothing.
	fn set_plan(&mut self, plan: Plan, now: u64) {
		if plan.storage.is_some() {
			self.stopped = None;
		} else if self.plan.storage.is_some() {
			self.stopped = Some(now);
		}
		self.plan = plan;
	}

	/// Whether an order hides all that `log` holds: one that removes it, or closes the
	/// mailbox.
	fn hides(&self, log: SpaceId) -> bool {
		self.orders.values().any(|ordered| match ordered.order {
			Order::RemoveLog { log: of } => of == log,
			Order::Close => true,
			_ => false,
		})
	}

	/// Whether a blob is a kept file at `now`: as the replica that offered it first labelled
	/// it, until the wait time of an order that releases it has passed.
	fn kept(&self, log: SpaceId, sealed: &Hash, blob: &Blob, now: u64) -> bool {
		blob.kept
			&& !self.orders.values().any(|ordered| match &ordered.order {
				Order::Release { log: of, blobs } => {
					*of == log
						&& blobs.contains(sealed)
						&& ordered.due.is_some_and(|due| due <= now)
				}
				_ => false,
			})
	}

	/// Whether a blob of `held`, which is the log `log`, is a copy that the mailbox counts: a
	/// kept file with a key that no order hides, which no order releases.
	fn counts(&self, log: SpaceId, held: &Log, sealed: &Hash, bad: &BTreeSet<[u8; 32]>) -> bool {
		held.blobs.get(sealed).is_some_and(|blob| blob.kept)
			&& (held.blob_keys.iter()).any(|(item, (of, _))| of == sealed && !bad.contains(item))
			&& !self.orders.values().any(|ordered| match &ordered.order {
				Order::Release { log: of, blobs } => *of == log && blobs.contains(sealed),
				_ => false,
			})
	}

	/// Whether an order that releases a change's recipe has waited its time at `now`: the
	/// mailbox then holds it no more, and takes it from no replica again.
	fn released(&self, log: SpaceId, change: &ChangeId, now: u64) -> bool {
		self.orders.values().any(|ordered| match &ordered.order {
			Order::ReleaseRecipes { log: of, changes } => {
				*of == log && changes.contains(change) && ordered.due.is_some_and(|due| due <= now)
			}
			_ => false,
		})
	}

	/// The item IDs that orders of bad items hide in `log`.
	fn bad(&self, log: SpaceId) -> BTreeSet<[u8; 32]> {
		self.orders
			.values()
			.filter_map(|ordered| match &ordered.order {
				Order::BadItems { log: of, items } if *of == log => Some(items.iter().copied()),
				_ => None,
			})
			.flatten()
			.collect()
	}

	fn used(&self, now: u64) -> u64 {
		self.logs
			.iter()
			.map(|(id, log)| {
				let payloads: u64 = log
					.changes
					.iter()
					.map(|(change, stored)| {
						let payload = stored.payload.as_ref().map_or(0, SealedPayload::byte_len);
						let recipe = (stored.recipe.as_ref())
							.filter(|_| !self.released(*id, change, now))
							.map_or(0, SealedRecipe::byte_len);
						(payload + recipe) as u64
					})
					.sum();
				let blobs: u64 = log
					.blobs
					.values()
					.chain(log.parts.values())
					.map(|blob| blob.bytes.len() as u64)
					.sum();
				let pages: u64 = log.pages.values().map(|(_, page)| page.len() as u64).sum();
				payloads + blobs + pages
			})
			.sum()
	}

	/// Makes room for `bytes`, deleting temporary files, the oldest first; whether they fit.
	fn room_for(&mut self, bytes: u64, now: u64) -> bool {
		loop {
			if self.used(now).saturating_add(bytes) <= self.plan.storage.unwrap_or(0) {
				return true;
			}
			let oldest = self
				.logs
				.iter()
				.flat_map(|(log, held)| {
					held.blobs
						.iter()
						.filter(|(sealed, blob)| !self.kept(*log, sealed, blob, now))
						.map(move |(sealed, blob)| (blob.came, *log, *sealed))
				})
				.min();
			let Some((_, log, sealed)) = oldest else {
				return false;
			};
			if let Some(held) = self.logs.get_mut(&log) {
				held.blobs.remove(&sealed);
			}
		}
	}

	/// Counts `bytes` that `caller` uploads, if its limit allows them.
	fn uploads(&mut self, caller: &Caller, bytes: u64, limit: u64) -> bool {
		let uploaded = self.uploaded.entry(caller.key.id()).or_default();
		if uploaded.saturating_add(bytes) > limit {
			return false;
		}
		*uploaded += bytes;
		true
	}
}

/// Whether the mailbox holds a change's sealed payload, a wrapped key that its author or an
/// owner device that stands gave, and the recipe that its header names, if it names one, or
/// `caller` does without that.
fn complete(stored: &Stored, owners: &OwnerDevices, caller: &KeyId) -> bool {
	stored.payload.is_some()
		&& (stored.change.recipe().is_none()
			|| stored.recipe.is_some()
			|| stored.without.contains(caller))
		&& stored
			.keys
			.keys()
			.any(|by| *by == stored.change.author() || owners.stands(by))
}

impl MemoryMailboxes {
	/// No mailboxes yet, with the clock at 2027-01-15, a wait time of 30 days, and no upload
	/// limit.
	#[must_use]
	pub fn new() -> Self {
		let mailboxes = Self::default();
		{
			let mut inner = mailboxes.lock();
			inner.now = 1_800_000_000_000;
			inner.wait = 30;
			inner.upload = u64::MAX;
		}
		mailboxes
	}

	fn lock(&self) -> MutexGuard<'_, Inner> {
		self.inner.lock().unwrap_or_else(PoisonError::into_inner)
	}

	/// Whether an order hides all that a log holds, which the mailbox then neither lists,
	/// sends nor takes.
	fn hidden(&self, caller: &Caller, log: SpaceId) -> bool {
		self.lock()
			.mailboxes
			.get(&caller.mailbox)
			.is_none_or(|mailbox| mailbox.hides(log))
	}

	/// Whether the mailbox takes nothing that the caller sends in a log: its plan ended or
	/// keeps nothing, an order hides the log, or the caller's key does not stand there.
	fn refuses(&self, caller: &Caller, log: SpaceId) -> bool {
		let inner = self.lock();
		let key = caller.key.id();
		inner.mailboxes.get(&caller.mailbox).is_none_or(|mailbox| {
			!mailbox.plan.takes(inner.now)
				|| mailbox.hides(log)
				|| !(mailbox.owners.stands(&key)
					|| mailbox.logs.get(&log).is_some_and(|held| held.lists(&key)))
		})
	}

	/// Sets a mailbox's plan, as the relay's operator does.
	pub fn set_plan(&self, mailbox: MailboxId, plan: Plan) {
		let mut inner = self.lock();
		let now = inner.now;
		if let Some(held) = inner.mailboxes.get_mut(&mailbox) {
			held.set_plan(plan, now);
		}
	}

	/// The owner devices of a mailbox that stand, the oldest first.
	#[must_use]
	pub fn owners(&self, mailbox: MailboxId) -> Vec<KeyId> {
		self.lock()
			.mailboxes
			.get(&mailbox)
			.map_or_default(|held| held.owners.standing().collect())
	}

	/// Lists `issuer` as a key whose tokens the relay takes, besides its own.
	pub fn trust(&self, issuer: [u8; 32]) {
		self.lock().issuers.insert(issuer);
	}

	/// The plan of a mailbox, as its latest token set it.
	#[must_use]
	pub fn plan(&self, mailbox: MailboxId) -> Option<Plan> {
		self.lock().mailboxes.get(&mailbox).map(|held| held.plan)
	}

	/// Sets the relay's clock, in milliseconds since 1970.
	pub fn set_now(&self, now: u64) {
		self.lock().now = now;
	}

	/// Loses a blob that a log holds whole, as a disk of the relay's that fails: the mailbox
	/// asks for it again, and its inventory says so.
	pub fn lose(&self, mailbox: MailboxId, log: SpaceId, sealed: &Hash) {
		if let Some(held) =
			(self.lock().mailboxes.get_mut(&mailbox)).and_then(|mailbox| mailbox.logs.get_mut(&log))
			&& held.blobs.remove(sealed).is_some()
		{
			held.lost.insert(*sealed);
		}
	}

	/// Checks every blob that the mailboxes hold whole, as a relay does each month.
	pub fn check_blobs(&self) {
		let mut inner = self.lock();
		let now = inner.now;
		for log in (inner.mailboxes.values_mut()).flat_map(|mailbox| mailbox.logs.values_mut()) {
			for blob in log.blobs.values_mut() {
				blob.checked = now;
			}
		}
	}

	/// Sets the relay's wait time, in days, 0 for none, as its operator does: that of the
	/// mailboxes opened from now on, until an owner device sets a longer one.
	pub fn set_relay_wait(&self, days: u32) {
		self.lock().wait = days;
	}

	/// Sets how many bytes each replica may upload in a day.
	pub fn set_upload(&self, bytes: u64) {
		self.lock().upload = bytes;
	}

	/// Makes the store fail once it has moved `bytes` bytes of a blob, either way, until it is
	/// told otherwise with `None`: as a relay that stops in the middle of a blob.
	pub fn stop_blobs_after(&self, bytes: Option<u64>) {
		self.lock().stop_after = bytes;
	}

	/// Until when the relay forwards for `endpoint`, which presented a guest pass.
	#[must_use]
	pub fn forwards(&self, endpoint: &[u8; 32]) -> Option<u64> {
		self.lock().forwarded.get(endpoint).copied()
	}

	/// The endpoint that the replica of `key` used when it last proved its key by a hello.
	#[must_use]
	pub fn endpoint_of(&self, key: &KeyId) -> Option<[u8; 32]> {
		self.lock().endpoints.get(key).copied()
	}

	/// The changes that a log holds.
	#[must_use]
	pub fn changes(&self, mailbox: MailboxId, log: SpaceId) -> Vec<ChangeId> {
		self.lock()
			.mailboxes
			.get(&mailbox)
			.and_then(|held| held.logs.get(&log))
			.map_or_default(|log| log.changes.keys().copied().collect())
	}

	/// The key IDs of the replicas whose wrapped keys of a change a log holds.
	#[must_use]
	pub fn keys_of(&self, mailbox: MailboxId, log: SpaceId, change: ChangeId) -> Vec<KeyId> {
		self.lock()
			.mailboxes
			.get(&mailbox)
			.and_then(|held| held.logs.get(&log))
			.and_then(|log| log.changes.get(&change))
			.map_or_default(|stored| stored.keys.keys().copied().collect())
	}

	/// A blob that a log holds whole: its bytes, and whether it is a kept file.
	#[must_use]
	pub fn blob(&self, mailbox: MailboxId, log: SpaceId, sealed: &Hash) -> Option<(Vec<u8>, bool)> {
		let inner = self.lock();
		let held = inner.mailboxes.get(&mailbox)?;
		let blob = held.logs.get(&log)?.blobs.get(sealed)?;
		Some((blob.bytes.clone(), held.kept(log, sealed, blob, inner.now)))
	}

	/// How many bytes of a blob a log holds as a part.
	#[must_use]
	pub fn part(&self, mailbox: MailboxId, log: SpaceId, sealed: &Hash) -> Option<u64> {
		self.lock()
			.mailboxes
			.get(&mailbox)
			.and_then(|held| held.logs.get(&log))
			.and_then(|log| log.parts.get(sealed))
			.map(|part| part.bytes.len() as u64)
	}
}

/// Reads at most `left` bytes of `bytes`, then fails: as a connection that stops.
struct Stopping<R> {
	bytes: R,
	left: Option<u64>,
}

impl<R: Read> Read for Stopping<R> {
	fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
		let want = match self.left {
			Some(0) => return Err(io::Error::other("the relay stopped")),
			Some(left) => out.len().min(usize::try_from(left).unwrap_or(usize::MAX)),
			None => out.len(),
		};
		let count = self.bytes.read(&mut out[..want])?;
		if let Some(left) = &mut self.left {
			*left -= count as u64;
		}
		Ok(count)
	}
}

impl Mailboxes for MemoryMailboxes {
	type Error = MemoryError;

	fn now(&self) -> u64 {
		self.lock().now
	}

	fn access(&mut self, caller: &Caller) -> Result<Option<Access>, MemoryError> {
		self.lock().pass_time();
		let inner = self.lock();
		let Some(mailbox) = inner.mailboxes.get(&caller.mailbox) else {
			return Ok(None);
		};
		let key = caller.key.id();
		let owner = mailbox.owners.stands(&key);
		let removed = mailbox.owners.removal(&key).is_some();
		// A log that an order hides may still be used, to read the state and object.
		let logs_where = |may: &dyn Fn(&Log) -> bool| -> Vec<SpaceId> {
			mailbox
				.logs
				.iter()
				.filter(|(_, held)| may(held))
				.map(|(log, _)| *log)
				.collect()
		};
		let stands = logs_where(&|held| owner || held.lists(&key));
		let logs = logs_where(&|held| {
			owner || removed || held.lists(&key) || held.removed.contains_key(&key)
		});
		if !owner && !removed && logs.is_empty() {
			return Ok(None);
		}
		Ok(Some(Access {
			owner,
			may_return: !owner && mailbox.owners.may_set(&key),
			logs,
			stands,
			takes: mailbox.plan.takes(inner.now),
		}))
	}

	fn welcome(&mut self, caller: &Caller) -> Result<Option<Access>, MemoryError> {
		let access = self.access(caller)?;
		if access.is_some() {
			self.lock()
				.endpoints
				.insert(caller.key.id(), caller.endpoint);
		}
		Ok(access)
	}

	fn trusts(&mut self, issuer: &[u8; 32]) -> Result<bool, MemoryError> {
		Ok(self.lock().issuers.contains(issuer))
	}

	fn open(&mut self, token: &Token, caller: &Caller) -> Result<bool, MemoryError> {
		let mut inner = self.lock();
		inner.pass_time();
		let now = inner.now;
		let key = caller.key.id();
		if let Some(mailbox) = inner.mailboxes.get_mut(&token.mailbox) {
			if !mailbox.owners.stands(&key) || mailbox.issuer != token.issuer {
				return Ok(false);
			}
			if token.serial > mailbox.serial {
				mailbox.set_plan(token.plan, now);
				mailbox.serial = token.serial;
			}
			return Ok(true);
		}
		// One that was opened before is closed, or destroyed.
		if inner.opened.contains_key(&token.mailbox) {
			return Ok(false);
		}
		inner.opened.insert(token.mailbox, key);
		let wait = inner.wait;
		inner.mailboxes.insert(
			token.mailbox,
			Mailbox {
				plan: token.plan,
				stopped: None,
				issuer: token.issuer,
				serial: token.serial,
				owners: OwnerDevices::opened_by(key),
				opened: now,
				recovery: None,
				recovery_first: BTreeMap::new(),
				joins: Vec::new(),
				wait,
				logs: BTreeMap::new(),
				orders: BTreeMap::new(),
				next_order: 1,
				uploaded: BTreeMap::new(),
			},
		);
		Ok(true)
	}

	fn present(
		&mut self,
		pass: &[u8; 16],
		endpoint: &[u8; 32],
	) -> Result<Option<u64>, MemoryError> {
		let mut inner = self.lock();
		let now = inner.now;
		match inner.passes.get_mut(pass) {
			Some(held) if now <= held.until && !held.presented => {
				held.presented = true;
				let until = now + PASS_LIFETIME;
				inner.forwarded.insert(*endpoint, until);
				Ok(Some(until))
			}
			_ => Ok(None),
		}
	}

	fn state(&mut self, caller: &Caller, access: &Access) -> Result<MailboxState, MemoryError> {
		let mut inner = self.lock();
		let (upload, now, relay_wait) = (inner.upload, inner.now, inner.wait);
		let mailbox = inner.mailbox(caller.mailbox)?;
		let logs = access
			.logs
			.iter()
			.filter_map(|log| mailbox.logs.get(log).map(|held| (log, held)))
			.map(|(log, held)| {
				let mut added: Vec<AddedKey> = held
					.added
					.iter()
					.map(|(by, key)| AddedKey { key: *key, by: *by })
					.collect();
				added.sort();
				LogState {
					log: *log,
					first: held.first,
					list: held.list.iter().copied().collect(),
					added,
					leaving: held
						.removed
						.iter()
						.map(|(key, (until, by))| Leaving {
							key: *key,
							until: *until,
							by: *by,
						})
						.collect(),
				}
			})
			.collect();
		let orders = mailbox
			.orders
			.iter()
			.map(|(number, ordered)| OrderState {
				number: *number,
				order: ordered.order.clone(),
				by: ordered.by,
				made: ordered.made,
				due: ordered.due,
				objections: ordered.objections.iter().copied().collect(),
			})
			.collect();
		let after_wait = |from: u64| from + u64::from(relay_wait) * DAY;
		let mut leaving: Vec<LeavingOwner> = mailbox
			.owners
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
			storage: mailbox.plan.storage,
			used: mailbox.used(now),
			wait: mailbox.wait,
			upload,
			uploaded: mailbox
				.uploaded
				.get(&caller.key.id())
				.copied()
				.unwrap_or_default(),
			owners: mailbox.owners.standing().collect(),
			logs,
			orders,
			leaving,
			forwards: mailbox.plan.forwards,
			ends: mailbox.plan.ends,
			destroys: mailbox
				.plan
				.ends
				.filter(|_| mailbox.plan.ended(now))
				.map(after_wait),
			empties: mailbox
				.stopped
				.filter(|_| mailbox.recovery.is_some() || mailbox.logs.values().any(Log::holds))
				.map(after_wait),
			recovery: Some(RecoveryState {
				keys: mailbox
					.recovery
					.as_ref()
					.map_or_default(|(copy, _)| copy.keys.clone()),
				by: mailbox.recovery.as_ref().map(|(_, by)| *by),
				joins: mailbox.joins.clone(),
			}),
		})
	}

	fn set_log(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		first: ChangeId,
		list: &[KeyId],
	) -> Result<Decided<()>, MemoryError> {
		let mut inner = self.lock();
		let now = inner.now;
		let mailbox = inner.mailbox(caller.mailbox)?;
		let until = mailbox.until(now);
		if let Some(held) = mailbox.logs.get_mut(&log) {
			if held.first != first {
				return Ok(Err(Refusal::Broken(
					"another first change of a log".to_owned(),
				)));
			}
			let before = std::mem::replace(&mut held.list, list.iter().copied().collect());
			held.removed.retain(|key, _| !held.list.contains(key));
			for key in before.difference(&held.list) {
				held.removed.insert(*key, (until, caller.key.id()));
			}
			held.added.clear();
			inner.drop_passes(caller.mailbox);
			return Ok(Ok(()));
		}
		if mailbox.logs.len() >= MOST_LOGS {
			return Ok(Err(Refusal::Broken("a log too many".to_owned())));
		}
		mailbox
			.logs
			.insert(log, Log::new(first, list.iter().copied().collect()));
		Ok(Ok(()))
	}

	fn set_owners(
		&mut self,
		caller: &Caller,
		owners: &[KeyId],
	) -> Result<Decided<()>, MemoryError> {
		let mut inner = self.lock();
		let now = inner.now;
		let id = caller.mailbox;
		let mailbox = inner.mailbox(id)?;
		let until = mailbox.until(now);
		mailbox.owners.set(caller.key.id(), owners, until);
		mailbox.drop_added();
		mailbox.keep_recovery();
		inner.drop_passes(id);
		Ok(Ok(()))
	}

	fn set_recovery(
		&mut self,
		caller: &Caller,
		copy: Option<&RecoveryCopy>,
	) -> Result<Decided<()>, MemoryError> {
		let mut inner = self.lock();
		let now = inner.now;
		let mailbox = inner.mailbox(caller.mailbox)?;
		if copy.is_some() && !mailbox.plan.takes(now) {
			return Ok(Err(Refusal::NotAllowed));
		}
		let by = caller.key.id();
		let before = std::mem::take(&mut mailbox.recovery_first);
		for key in copy.iter().flat_map(|copy| &copy.keys) {
			let first = before.get(key).copied();
			let first = first.filter(|first| mailbox.owners.may_set(first));
			mailbox.recovery_first.insert(*key, first.unwrap_or(by));
		}
		mailbox.recovery = copy.map(|copy| (copy.clone(), by));
		Ok(Ok(()))
	}

	fn find(&mut self, recovery: &KeyId) -> Result<Vec<FoundMailbox>, MemoryError> {
		let mut inner = self.lock();
		inner.pass_time();
		let mut found: Vec<(u64, FoundMailbox)> = inner
			.mailboxes
			.iter()
			.filter_map(|(id, mailbox)| {
				let (copy, _) = mailbox.recovery.as_ref()?;
				copy.keys.contains(recovery).then(|| {
					(
						mailbox.opened,
						FoundMailbox {
							mailbox: *id,
							file: copy.file.clone(),
						},
					)
				})
			})
			.collect();
		found.sort_by_key(|(opened, _)| std::cmp::Reverse(*opened));
		Ok(found.into_iter().map(|(_, found)| found).collect())
	}

	fn recover(&mut self, caller: &Caller, recovery: &KeyId) -> Result<Decided<()>, MemoryError> {
		let mut inner = self.lock();
		inner.pass_time();
		let now = inner.now;
		let Some(mailbox) = inner.mailboxes.get_mut(&caller.mailbox) else {
			return Ok(Err(Refusal::NotAllowed));
		};
		if !mailbox
			.recovery
			.as_ref()
			.is_some_and(|(copy, _)| copy.keys.contains(recovery))
		{
			return Ok(Err(Refusal::NotAllowed));
		}
		let key = caller.key.id();
		if !mailbox.owners.recover(key) {
			return Ok(Err(Refusal::Busy));
		}
		mailbox.joins.retain(|join| join.key != key);
		mailbox.joins.insert(
			0,
			RecoveryJoin {
				key,
				recovery: *recovery,
				at: now,
			},
		);
		// The newest first, and those of one time by their keys, as a relay lists them.
		mailbox
			.joins
			.sort_by_key(|join| (std::cmp::Reverse(join.at), join.key));
		mailbox.joins.truncate(MOST_JOINS);
		Ok(Ok(()))
	}

	fn inventory(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		after: Option<&Hash>,
	) -> Result<Inventory, MemoryError> {
		if self.refuses(caller, log) {
			return Ok(Inventory::default());
		}
		let mut inner = self.lock();
		let mailbox = inner.mailbox(caller.mailbox)?;
		if mailbox.wait == 0 {
			return Ok(Inventory::default());
		}
		let bad = mailbox.bad(log);
		let held = mailbox
			.logs
			.get(&log)
			.ok_or_else(|| MemoryError("no such log".to_owned()))?;
		let again = held
			.lost
			.iter()
			.filter(|lost| held.blobs.contains_key(lost));
		Ok(Inventory {
			damaged: held.lost.len() as u64,
			unrepaired: (held.lost.len() - again.count()) as u64,
			blobs: (held.blobs.iter())
				.filter(|(sealed, _)| after.is_none_or(|after| *sealed > after))
				.filter(|(sealed, _)| mailbox.counts(log, held, sealed, &bad))
				.map(|(sealed, blob)| (*sealed, blob.checked))
				.take(MOST_IN_INVENTORY)
				.collect(),
		})
	}

	fn prove(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		challenges: &[Challenge],
	) -> Result<Vec<Option<[u8; 32]>>, MemoryError> {
		let unproven = vec![None; challenges.len()];
		if self.refuses(caller, log) {
			return Ok(unproven);
		}
		let mut inner = self.lock();
		let mailbox = inner.mailbox(caller.mailbox)?;
		if mailbox.wait == 0 {
			return Ok(unproven);
		}
		let bad = mailbox.bad(log);
		let held = mailbox
			.logs
			.get(&log)
			.ok_or_else(|| MemoryError("no such log".to_owned()))?;
		Ok((challenges.iter())
			.map(|challenge| {
				let sealed = &challenge.sealed;
				let blob = held.blobs.get(sealed)?;
				(!challenge.plain && mailbox.counts(log, held, sealed, &bad))
					.then(|| challenge.answer_from(&blob.bytes))
					.flatten()
			})
			.collect())
	}

	fn add_key(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		key: KeyId,
	) -> Result<Decided<()>, MemoryError> {
		let mut inner = self.lock();
		let by = caller.key.id();
		let owner = inner.mailbox(caller.mailbox)?.owners.stands(&by);
		let held = inner.log(caller, log)?;
		// A key that another added adds none: so a log has one added key for each owner device
		// and each key on its list at most.
		if !owner && !held.list.contains(&by) {
			return Ok(Err(Refusal::NotAllowed));
		}
		held.added.insert(by, key);
		inner.drop_passes(caller.mailbox);
		Ok(Ok(()))
	}

	fn order(
		&mut self,
		caller: &Caller,
		order: &Order,
	) -> Result<Decided<Option<u64>>, MemoryError> {
		let mut inner = self.lock();
		let now = inner.now;
		let mailbox = inner.mailbox(caller.mailbox)?;
		if let Some((number, _)) = mailbox
			.orders
			.iter()
			.find(|(_, ordered)| ordered.order == *order)
		{
			return Ok(Ok(Some(*number)));
		}
		let holds = match order {
			Order::Purge { log, change } => mailbox
				.logs
				.get(log)
				.and_then(|held| held.changes.get(change))
				.is_some_and(|stored| !stored.change.purges().is_empty()),
			Order::BadItems { log, items } => mailbox.logs.get(log).is_some_and(|held| {
				let ids = holding_ids(held, &mailbox.owners, &caller.key.id());
				items.iter().any(|item| ids.contains(item))
			}),
			Order::Release { log, blobs } => mailbox
				.logs
				.get(log)
				.is_some_and(|held| blobs.iter().any(|sealed| held.blobs.contains_key(sealed))),
			Order::ReleaseRecipes { log, changes } => mailbox.logs.get(log).is_some_and(|held| {
				changes.iter().any(|change| {
					let stored = held.changes.get(change);
					stored.is_some_and(|stored| stored.recipe.is_some())
						&& !mailbox.released(*log, change, now)
				})
			}),
			Order::RemoveLog { log } => mailbox.logs.contains_key(log),
			Order::Close => true,
		};
		if !holds || mailbox.orders.len() >= MOST_ORDERS {
			return Ok(Ok(None));
		}
		let number = mailbox.next_order;
		mailbox.next_order += 1;
		mailbox.orders.insert(
			number,
			Ordered {
				order: order.clone(),
				by: caller.key.id(),
				made: now,
				due: Some(now + u64::from(mailbox.wait) * DAY),
				objections: BTreeSet::new(),
			},
		);
		Ok(Ok(Some(number)))
	}

	fn order_of(&mut self, caller: &Caller, number: u64) -> Result<Option<Order>, MemoryError> {
		Ok(self
			.lock()
			.mailbox(caller.mailbox)?
			.orders
			.get(&number)
			.map(|ordered| ordered.order.clone()))
	}

	fn cancel(&mut self, caller: &Caller, number: u64) -> Result<Decided<()>, MemoryError> {
		self.lock().mailbox(caller.mailbox)?.orders.remove(&number);
		Ok(Ok(()))
	}

	fn object(&mut self, caller: &Caller, number: u64) -> Result<Decided<()>, MemoryError> {
		let access = self.access(caller)?.unwrap_or_default();
		if let Some(order) = self.order_of(caller, number)?
			&& !access.may_object(&order)
		{
			return Ok(Err(Refusal::NotAllowed));
		}
		if let Some(ordered) = self.lock().mailbox(caller.mailbox)?.orders.get_mut(&number) {
			if ordered.objections.len() < MOST_OBJECTIONS {
				ordered.objections.insert(caller.key.id());
			}
			ordered.due = None;
		}
		Ok(Ok(()))
	}

	fn lift(&mut self, caller: &Caller, number: u64) -> Result<Decided<()>, MemoryError> {
		let mut inner = self.lock();
		let now = inner.now;
		let mailbox = inner.mailbox(caller.mailbox)?;
		let wait = mailbox.wait;
		// Only a stopped order opens again.
		if let Some(ordered) = mailbox.orders.get_mut(&number)
			&& ordered.due.is_none()
		{
			ordered.objections.clear();
			ordered.due = Some(now + u64::from(wait) * DAY);
		}
		Ok(Ok(()))
	}

	fn set_wait(&mut self, caller: &Caller, days: u32) -> Result<Decided<()>, MemoryError> {
		let mut inner = self.lock();
		if days < inner.wait {
			return Ok(Err(Refusal::Broken(
				"a wait time under the relay's".to_owned(),
			)));
		}
		inner.mailbox(caller.mailbox)?.wait = days;
		Ok(Ok(()))
	}

	fn guest_pass(&mut self, caller: &Caller) -> Result<Decided<GuestPass>, MemoryError> {
		if !self.access(caller)?.unwrap_or_default().stands() {
			return Ok(Err(Refusal::NotAllowed));
		}
		let mut inner = self.lock();
		let now = inner.now;
		// A mailbox ordered closed gives none, nor one whose plan does not forward or ended.
		let mailbox = inner.mailbox(caller.mailbox)?;
		let closing = mailbox
			.orders
			.values()
			.any(|ordered| matches!(ordered.order, Order::Close));
		if closing || !mailbox.plan.forwards || mailbox.plan.ended(now) {
			return Ok(Err(Refusal::NotAllowed));
		}
		// Presented or not, until they expire.
		let working = inner
			.passes
			.values()
			.filter(|pass| pass.mailbox == caller.mailbox && now <= pass.until)
			.count();
		if working >= MOST_PASSES {
			return Ok(Err(Refusal::Busy));
		}
		inner.drawn += 1;
		let drawn = Hash::of(&inner.drawn.to_be_bytes());
		let mut pass = [0; 16];
		pass.copy_from_slice(&drawn.digest()[..16]);
		let until = now + PASS_LIFETIME;
		inner.passes.insert(
			pass,
			Pass {
				mailbox: caller.mailbox,
				by: caller.key.id(),
				until,
				presented: false,
			},
		);
		Ok(Ok(GuestPass { pass, until }))
	}

	fn holdings(&mut self, caller: &Caller, log: SpaceId) -> Result<Vec<Holding>, MemoryError> {
		if self.hidden(caller, log) {
			return Ok(Vec::new());
		}
		let mut inner = self.lock();
		let mailbox = inner.mailbox(caller.mailbox)?;
		let bad = mailbox.bad(log);
		let owners = mailbox.owners.clone();
		let held = mailbox
			.logs
			.get(&log)
			.ok_or_else(|| MemoryError("no such log".to_owned()))?;
		Ok(holdings(held, &owners, &caller.key.id())
			.into_iter()
			.filter(|holding| !hidden(holding, &bad))
			.collect())
	}

	fn parcel(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		id: ChangeId,
		complete: bool,
	) -> Result<Option<Parcel>, MemoryError> {
		if self.hidden(caller, log) {
			return Ok(None);
		}
		let mut inner = self.lock();
		let now = inner.now;
		let released = (inner.mailbox(caller.mailbox)?).released(log, &id, now);
		Ok((inner.log(caller, log)?.changes)
			.get_mut(&id)
			.map(|stored| {
				if complete {
					stored.without.remove(&caller.key.id());
				}
				let mut keys: Vec<WrappedChangeKey> = Vec::new();
				for key in stored.keys.values() {
					if !keys.contains(key) {
						keys.push(key.clone());
					}
				}
				Parcel {
					change: stored.change.clone(),
					payload: stored.payload.clone(),
					recipe: stored.recipe.clone().filter(|_| !released),
					keys,
				}
			}))
	}

	fn page(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		id: &Hash,
	) -> Result<Option<Vec<u8>>, MemoryError> {
		if self.hidden(caller, log) {
			return Ok(None);
		}
		Ok(self
			.lock()
			.log(caller, log)?
			.pages
			.get(id)
			.map(|(_, page)| page.clone()))
	}

	fn receive_change(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		parcel: Parcel,
		does_without: bool,
	) -> Result<bool, MemoryError> {
		if self.refuses(caller, log) {
			return Ok(false);
		}
		let mut inner = self.lock();
		let (limit, now) = (inner.upload, inner.now);
		let mailbox = inner.mailbox(caller.mailbox)?;
		let by = caller.key.id();
		let id = parcel.id();
		// A payload that is not the header's is dropped; one that does not fit, or that the
		// upload limit does not allow, is not taken.
		let mut payload = parcel
			.payload
			.filter(|payload| payload.hash() == *parcel.change.payload_hash());
		let mut recipe = parcel
			.recipe
			.filter(|recipe| recipe.is_named(parcel.change.recipe()));
		if let Some(held) = mailbox
			.logs
			.get(&log)
			.and_then(|held| held.changes.get(&id))
		{
			payload = payload.filter(|_| held.payload.is_none());
			recipe = recipe.filter(|_| held.recipe.is_none());
		}
		if let Some(sealed) = &payload {
			let bytes = sealed.byte_len() as u64;
			if !mailbox.room_for(bytes, now) || !mailbox.uploads(caller, bytes, limit) {
				payload = None;
			}
		}
		if let Some(sealed) = &recipe {
			let bytes = sealed.byte_len() as u64;
			let with_payload = bytes + payload.as_ref().map_or(0, |held| held.byte_len() as u64);
			if !mailbox.room_for(with_payload, now) || !mailbox.uploads(caller, bytes, limit) {
				recipe = None;
			}
		}
		let held = mailbox
			.logs
			.get_mut(&log)
			.ok_or_else(|| MemoryError("no such log".to_owned()))?;
		let depth = parcel
			.change
			.parents()
			.iter()
			.filter_map(|parent| held.changes.get(parent))
			.map(|parent| parent.depth + 1)
			.max()
			.unwrap_or(0);
		let mut new = false;
		let stored = held.changes.entry(id).or_insert_with(|| {
			new = true;
			Stored {
				change: parcel.change,
				payload: None,
				recipe: None,
				without: BTreeSet::new(),
				keys: BTreeMap::new(),
				depth,
			}
		});
		if let Some(payload) = payload {
			stored.payload = Some(payload);
			new = true;
		}
		if let Some(recipe) = recipe {
			stored.recipe = Some(recipe);
			stored.without.clear();
			new = true;
		}
		if does_without && stored.recipe.is_none() && stored.change.recipe().is_some() {
			stored.without.insert(by);
		}
		// The first key that each replica gives is kept, and none of its later ones.
		if let Some(key) = parcel.keys.into_iter().next()
			&& !stored.keys.contains_key(&by)
		{
			stored.keys.insert(by, key);
			new = true;
		}
		Ok(new)
	}

	fn receive_record_key(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		statement: StatementId,
		key: WrappedKey,
	) -> Result<bool, MemoryError> {
		if self.refuses(caller, log) {
			return Ok(false);
		}
		let id = item_id(&Holding::RecordKey {
			statement,
			key: key.clone(),
		});
		Ok(self
			.lock()
			.log(caller, log)?
			.record_keys
			.insert(id, (statement, key))
			.is_none())
	}

	fn receive_blob_key(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		sealed: Hash,
		key: WrappedBlobKey,
	) -> Result<bool, MemoryError> {
		if self.refuses(caller, log) {
			return Ok(false);
		}
		let id = item_id(&Holding::BlobKey {
			sealed,
			key: key.clone(),
		});
		Ok(self
			.lock()
			.log(caller, log)?
			.blob_keys
			.insert(id, (sealed, key))
			.is_none())
	}

	fn receive_page(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		page: Vec<u8>,
	) -> Result<bool, MemoryError> {
		if self.refuses(caller, log) {
			return Ok(false);
		}
		let Ok(read) = AccountPage::from_bytes(&page) else {
			return Ok(false);
		};
		let mut inner = self.lock();
		let (limit, now) = (inner.upload, inner.now);
		let mailbox = inner.mailbox(caller.mailbox)?;
		if mailbox
			.logs
			.get(&log)
			.is_some_and(|held| held.pages.contains_key(&read.id()))
		{
			return Ok(false);
		}
		let bytes = page.len() as u64;
		if !mailbox.room_for(bytes, now) || !mailbox.uploads(caller, bytes, limit) {
			return Ok(false);
		}
		let held = mailbox
			.logs
			.get_mut(&log)
			.ok_or_else(|| MemoryError("no such log".to_owned()))?;
		held.pages.insert(read.id(), (read.issued(), page));
		Ok(true)
	}

	fn wanted_blobs(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		asked: &BTreeSet<Hash>,
		most: usize,
	) -> Result<Vec<Hash>, MemoryError> {
		if self.refuses(caller, log) {
			return Ok(Vec::new());
		}
		let mut inner = self.lock();
		let held = inner.log(caller, log)?;
		let keyed: BTreeSet<Hash> = held.blob_keys.values().map(|(sealed, _)| *sealed).collect();
		Ok(keyed
			.into_iter()
			.filter(|sealed| !held.blobs.contains_key(sealed) && !asked.contains(sealed))
			.take(most)
			.collect())
	}

	fn blob_from(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		sealed: &Hash,
		offset: u64,
	) -> Result<Option<(u64, BlobBytes<'_>)>, MemoryError> {
		if self.hidden(caller, log) {
			return Ok(None);
		}
		let mut inner = self.lock();
		let stop_after = inner.stop_after;
		let mailbox = inner.mailbox(caller.mailbox)?;
		let bad = mailbox.bad(log);
		let Some(held) = mailbox.logs.get(&log) else {
			return Ok(None);
		};
		let Some(blob) = held.blobs.get(sealed) else {
			return Ok(None);
		};
		let keyed = held
			.blob_keys
			.iter()
			.any(|(id, (of, _))| of == sealed && !bad.contains(id));
		if !keyed {
			return Ok(None);
		}
		let size = blob.bytes.len() as u64;
		let start = usize::try_from(offset.min(size)).unwrap_or(usize::MAX);
		let bytes = io::Cursor::new(blob.bytes[start..].to_vec());
		let reader: BlobBytes<'static> = Box::new(Stopping {
			bytes,
			left: stop_after,
		});
		Ok(Some((size, reader)))
	}

	fn takes_blobs(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		offers: &[MailboxOffer],
	) -> Result<Vec<Option<u64>>, MemoryError> {
		if self.refuses(caller, log) {
			return Ok(vec![None; offers.len()]);
		}
		let mut inner = self.lock();
		let (limit, now) = (inner.upload, inner.now);
		let mailbox = inner.mailbox(caller.mailbox)?;
		let mut taken = Vec::with_capacity(offers.len());
		for offer in offers {
			let held = mailbox
				.logs
				.get(&log)
				.ok_or_else(|| MemoryError("no such log".to_owned()))?;
			let whole = offer.size.get();
			if !held.keyed(&offer.sealed) {
				taken.push(None);
				continue;
			}
			if let Some(blob) = held.blobs.get(&offer.sealed) {
				let size = blob.bytes.len() as u64;
				let counts = if offer.kept && !blob.kept { size } else { 0 };
				let used = mailbox.uploaded.get(&caller.key.id()).copied().unwrap_or(0);
				let fits = size == whole && used.saturating_add(counts) <= limit;
				taken.push(fits.then_some(size));
				continue;
			}
			let part = held
				.parts
				.get(&offer.sealed)
				.map_or(0, |part| part.bytes.len() as u64);
			let rest = whole.saturating_sub(part);
			let used = mailbox.uploaded.get(&caller.key.id()).copied().unwrap_or(0);
			if used.saturating_add(rest) > limit || !mailbox.room_for(rest, now) {
				taken.push(None);
				continue;
			}
			taken.push(Some(part));
		}
		Ok(taken)
	}

	fn receive_blob_from(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		offer: &MailboxOffer,
		offset: u64,
		bytes: &mut dyn Read,
	) -> Result<bool, MemoryError> {
		if self.refuses(caller, log) {
			return Ok(false);
		}
		let mut inner = self.lock();
		let (now, stop_after, limit) = (inner.now, inner.stop_after, inner.upload);
		let mailbox = inner.mailbox(caller.mailbox)?;
		// A temporary file that becomes a kept one counts as an upload of it.
		let becomes_kept = (mailbox.logs.get(&log))
			.and_then(|held| held.blobs.get(&offer.sealed))
			.filter(|blob| offer.kept && !blob.kept)
			.map(|blob| blob.bytes.len() as u64);
		if becomes_kept.is_some_and(|size| !mailbox.uploads(caller, size, limit)) {
			return Ok(false);
		}
		let held = mailbox
			.logs
			.get_mut(&log)
			.ok_or_else(|| MemoryError("no such log".to_owned()))?;
		if let Some(blob) = held.blobs.get_mut(&offer.sealed) {
			if offer.kept {
				blob.kept = true;
			} else if !blob.kept {
				blob.came = now;
			}
			return Ok(true);
		}
		if !held.keyed(&offer.sealed) {
			return Ok(false);
		}
		// The label is the first offer's.
		let part = held.parts.entry(offer.sealed).or_insert(Blob {
			bytes: Vec::new(),
			kept: offer.kept,
			came: now,
			checked: now,
		});
		part.bytes
			.truncate(usize::try_from(offset).unwrap_or(usize::MAX));
		let before = part.bytes.len();
		let mut reading = Stopping {
			bytes,
			left: stop_after,
		};
		let mut buffer = [0; 4096];
		let mut failed = None;
		loop {
			match reading.read(&mut buffer) {
				Ok(0) => break,
				Ok(count) => part.bytes.extend_from_slice(&buffer[..count]),
				Err(error) => {
					failed = Some(error);
					break;
				}
			}
		}
		let came = (part.bytes.len() - before) as u64;
		let uploaded = mailbox.uploaded.entry(caller.key.id()).or_default();
		*uploaded = uploaded.saturating_add(came);
		let held = mailbox
			.logs
			.get_mut(&log)
			.ok_or_else(|| MemoryError("no such log".to_owned()))?;
		if let Some(error) = failed {
			// What came stays as a part; a stop of the store's own is a failure.
			if stop_after.is_some() {
				return Err(MemoryError(error.to_string()));
			}
			return Ok(false);
		}
		let Some(part) = held.parts.get(&offer.sealed) else {
			return Ok(false);
		};
		if (part.bytes.len() as u64) < offer.size.get() {
			return Ok(false);
		}
		let whole = held
			.parts
			.remove(&offer.sealed)
			.unwrap_or_else(|| unreachable!("read above"));
		if whole.bytes.len() as u64 == offer.size.get() && Hash::of(&whole.bytes) == offer.sealed {
			let whole = Blob {
				came: now,
				checked: now,
				..whole
			};
			held.blobs.insert(offer.sealed, whole);
			return Ok(true);
		}
		Ok(false)
	}
}

/// What a log holds, for reconciling with `caller`.
fn holdings(held: &Log, owners: &OwnerDevices, caller: &KeyId) -> Vec<Holding> {
	let mut holdings: Vec<Holding> = held
		.changes
		.iter()
		.map(|(id, stored)| Holding::Change {
			id: *id,
			millis: stored.change.timestamp().millis(),
			depth: stored.depth,
			complete: complete(stored, owners, caller),
		})
		.collect();
	holdings.extend(
		held.record_keys
			.values()
			.map(|(statement, key)| Holding::RecordKey {
				statement: *statement,
				key: key.clone(),
			}),
	);
	holdings.extend(
		held.blob_keys
			.values()
			.map(|(sealed, key)| Holding::BlobKey {
				sealed: *sealed,
				key: key.clone(),
			}),
	);
	holdings.extend(held.pages.iter().map(|(id, (issued, _))| Holding::Account {
		id: *id,
		issued: *issued,
	}));
	holdings
}

/// The item IDs of what a log holds, a change's both complete and not.
fn holding_ids(held: &Log, owners: &OwnerDevices, caller: &KeyId) -> BTreeSet<[u8; 32]> {
	let mut ids = BTreeSet::new();
	for holding in holdings(held, owners, caller) {
		if let Holding::Change {
			id,
			millis,
			depth,
			complete,
		} = holding
		{
			ids.insert(item_id(&Holding::Change {
				id,
				millis,
				depth,
				complete: !complete,
			}));
		}
		ids.insert(item_id(&holding));
	}
	ids
}

/// Whether an order of bad items hides an item: a change, whether complete or not.
fn hidden(holding: &Holding, bad: &BTreeSet<[u8; 32]>) -> bool {
	if let Holding::Change {
		id,
		millis,
		depth,
		complete,
	} = holding
	{
		let other = Holding::Change {
			id: *id,
			millis: *millis,
			depth: *depth,
			complete: !*complete,
		};
		if bad.contains(&item_id(&other)) {
			return true;
		}
	}
	bad.contains(&item_id(holding))
}
