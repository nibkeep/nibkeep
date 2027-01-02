//! A relay's mailboxes for the tests: the relay's own store in a folder, on a clock that the
//! test sets, which libraries reach in this process over pipes ([`InProcess`]), or over
//! localhost; and a relay that lies ([`Lying`]), in every way a relay can, around it.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;

use nibkeep_base::{ChangeId, Hash, MailboxId, SpaceId, StatementId};
use nibkeep_crypto::{Ed25519SigningKey, KeyId};
use nibkeep_log::{Change, Draft, Parcel, Payload, SpaceKeys, WrappedBlobKey, WrappedKey};
use nibkeep_node::mailbox::{
	Access, Caller, Decided, FoundMailbox, GuestPass, Inventory, MailboxLink, MailboxOffer,
	MailboxState, Mailboxes, Order, OrderState, Plan, RecoveryCopy, Refusal, Served, Token,
	respond_mailbox,
};
use nibkeep_node::{Address, MailboxConnector, NodeError, SyncError};
use nibkeep_relay::mailbox::{MailboxError, MailboxStore, Settings};
use nibkeep_relay::testing::{TestClock, mailboxes};
use nibkeep_sync::{BlobBytes, Challenge, Holding};
use nibkeep_testkit::TestRng;
use nibkeep_time::Timestamp;

use super::in_process::{Pipe, pipes};

/// A day, in milliseconds.
pub(crate) const DAY: u64 = 86_400_000;

/// Where the relays of these tests say that their mailbox endpoint is.
pub(crate) const AT: &str = "127.0.0.1:53340";

/// A relay's mailboxes in `folder`, on a clock at `now`, with the relay's key from `secret`.
pub(crate) struct Relay {
	pub(crate) store: MailboxStore,
	pub(crate) clock: TestClock,
	key: Ed25519SigningKey,
}

impl Relay {
	/// The relay's mailboxes in `folder`, as its operator sets them, on a clock at `now`.
	pub(crate) fn open(folder: &Path, settings: Settings, now: u64, secret: [u8; 32]) -> Self {
		let clock = TestClock::at(now);
		let store = mailboxes(folder, settings, &clock).expect("the mailboxes open");
		Self {
			store,
			clock,
			key: Ed25519SigningKey::from_bytes(&secret),
		}
	}

	/// The relay's mailbox endpoint, which names it in links and records.
	pub(crate) fn endpoint(&self) -> [u8; 32] {
		*self.key.verifying_key().as_bytes()
	}

	/// A token for `mailbox`, of `storage` bytes, that expires a day after the relay's clock.
	pub(crate) fn token(&self, mailbox: MailboxId, storage: u64) -> Token {
		Token::sign(&self.key, mailbox, storage, self.clock.now() + DAY)
	}

	/// A token for `mailbox` of `plan`, with `serial`, that expires a day after the relay's
	/// clock.
	pub(crate) fn plan_token(&self, mailbox: MailboxId, serial: u64, plan: Plan) -> Token {
		Token::sign_plan(
			&self.key,
			&self.endpoint(),
			mailbox,
			serial,
			plan,
			self.clock.now() + DAY,
		)
	}

	/// The link that gives `token`, at [`AT`].
	pub(crate) fn link(&self, token: Token) -> MailboxLink {
		MailboxLink {
			relay: self.endpoint(),
			at: AT.to_owned(),
			token,
		}
	}

	/// Sets the relay's clock, and does what time brings.
	pub(crate) fn tick(&self, now: u64) -> nibkeep_relay::mailbox::Ticked {
		self.clock.set(now);
		self.store.tick(now).expect("ticks")
	}
}

/// Mailboxes in this process, which a library reaches over pipes from its endpoint `own`:
/// each connection is answered on a thread of its own, with a clone of the mailboxes, as
/// `MailboxServer` answers one. Only the relay `relay` answers; another is not reached.
pub(crate) struct InProcess<M> {
	relay: [u8; 32],
	mailboxes: M,
	own: [u8; 32],
	answered: Mutex<Vec<JoinHandle<Result<Served, SyncError>>>>,
}

impl<M: Mailboxes + Clone + Send + 'static> InProcess<M> {
	pub(crate) fn new(relay: [u8; 32], mailboxes: &M, own: [u8; 32]) -> Self {
		Self {
			relay,
			mailboxes: mailboxes.clone(),
			own,
			answered: Mutex::default(),
		}
	}

	/// What the relay's side of each connection came to, in order.
	pub(crate) fn answered(self) -> Vec<Result<Served, SyncError>> {
		self.answered
			.into_inner()
			.unwrap_or_else(PoisonError::into_inner)
			.into_iter()
			.map(|answer| answer.join().expect("the relay's side ran"))
			.collect()
	}
}

impl<M: Mailboxes + Clone + Send + 'static> MailboxConnector for InProcess<M> {
	type Connection = Pipe;

	fn reach_mailbox(&self, relay: [u8; 32], at: &Address) -> Result<Pipe, NodeError> {
		if relay != self.relay {
			return Err(NodeError::NotReached {
				addresses: at.to_string(),
				why: "no relay of the test's".to_owned(),
			});
		}
		let (own, mut relays) = pipes(self.own, self.relay);
		let mut mailboxes = self.mailboxes.clone();
		let answer = std::thread::spawn(move || {
			let served = respond_mailbox(&mut relays, &mut mailboxes);
			drop(relays);
			served
		});
		self.answered
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.push(answer);
		Ok(own)
	}
}

/// The ways in which a relay lies ([Mailboxes, section 9](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/mailbox.md#9-what-a-relay-can-do)).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Lie {
	/// It lists and sends no change.
	DropChanges,
	/// It sends changes without their wrapped keys, and lists no record or blob key.
	DropKeys,
	/// It sends no blob, and asks for none.
	DropBlobs,
	/// It lists nothing of any log, and takes nothing.
	DropLogs,
	/// It answers for a log with the changes of another that it holds.
	OtherLog,
	/// It lists, beside what it holds, a change that it made with a key of its own, on one
	/// that it holds.
	ForgedChange,
	/// It sends each change with the sealed payload of another.
	TamperedPayload,
	/// A recipe that a change's header does not name.
	TamperedRecipe,
	/// It lists the key of each sealed blob as another's, and sends each change with the
	/// wrapped key of another.
	SwappedKeys,
	/// It sends each blob with one byte changed.
	WrongBlob,
	/// It lists and sends what it held when the lie began, and takes nothing.
	OldState,
	/// It welcomes each replica as it welcomed it first.
	OldWelcome,
	/// It reads out orders that nobody made: to purge, to destroy bad items, to release, to
	/// remove the log, and to close.
	MadeUpOrders,
	/// It refuses every connection, as one that it keeps busy.
	Refuses,
	/// It ends every connection as the sync begins, as if it failed.
	Ends,
	/// It reads out a storage use that is not so.
	FalseUse,
	/// It lists a log that nobody put in the mailbox, takes whatever comes in it, asks for its
	/// blobs, and reads out orders on it.
	ClaimedLog,
	/// It lists, as what it keeps for good, every blob of the log whose key it holds and one that
	/// nobody made, read in full far in the future, and answers challenges by guess.
	FalseCopies,
	/// It knows nothing of this log, as once an order removed it.
	LostLog(SpaceId),
	/// It ends the connection when asked what it keeps of this log for good.
	EndsAtInventory(SpaceId),
}

/// Lists the key of each sealed blob as the key of the next.
fn swap_blob_keys(held: &mut [Holding]) {
	let mut named: Vec<&mut Hash> = (held.iter_mut())
		.filter_map(|holding| match holding {
			Holding::BlobKey { sealed, .. } => Some(sealed),
			_ => None,
		})
		.collect();
	for at in 1..named.len() {
		let (before, after) = named.split_at_mut(at);
		std::mem::swap(before[at - 1], after[0]);
	}
}

/// What a lying relay remembers to lie with.
/// What a log held, each holding with its change, as [`Lie::OldState`] began.
type Snapshot = Vec<(Holding, Option<Parcel>)>;

#[derive(Default)]
struct Lies {
	now: BTreeSet<Lie>,
	/// How many welcomes it answers before it lies as these say.
	later: Option<(usize, BTreeSet<Lie>)>,
	/// The first welcome of each replica.
	welcomes: BTreeMap<KeyId, Access>,
	/// What it held of each log as [`Lie::OldState`] began.
	snapshot: BTreeMap<(MailboxId, SpaceId), Snapshot>,
	/// Another log, with a caller that may use it, for [`Lie::OtherLog`].
	other: Option<(Caller, SpaceId)>,
	/// The changes of its own making that it listed, for [`Lie::ForgedChange`].
	made: BTreeMap<ChangeId, Parcel>,
	/// The log that [`Lie::ClaimedLog`] lists.
	claimed: Option<Claimed>,
	rng: Option<TestRng>,
}

/// A log that a relay lists though nobody put it in the mailbox, for [`Lie::ClaimedLog`].
struct Claimed {
	log: SpaceId,
	/// A parcel of the log that the relay lists, as one that another member gave it.
	parcel: Parcel,
	/// The blobs that it asks for.
	asks: Vec<Hash>,
	/// The orders on it that it reads out.
	orders: Vec<Order>,
	/// What came to it of the log, or named it.
	came: Vec<String>,
}

/// A relay's mailboxes that lie as the test says, around the relay's real store. Clones share
/// what they lie with.
#[derive(Clone)]
pub(crate) struct Lying {
	store: MailboxStore,
	lies: Arc<Mutex<Lies>>,
}

impl Lying {
	pub(crate) fn new(store: &MailboxStore) -> Self {
		let lies = Lies {
			rng: Some(TestRng::new("a lying relay")),
			..Lies::default()
		};
		Self {
			store: store.clone(),
			lies: Arc::new(Mutex::new(lies)),
		}
	}

	fn lies(&self) -> std::sync::MutexGuard<'_, Lies> {
		self.lies.lock().unwrap_or_else(PoisonError::into_inner)
	}

	fn lying(&self, lie: Lie) -> bool {
		self.lies().now.contains(&lie)
	}

	/// Lies so from now on, and only so; or not at all.
	pub(crate) fn tell(&self, lies: &[Lie]) {
		let mut told = self.lies();
		told.now = lies.iter().copied().collect();
		if !told.now.contains(&Lie::OldState) {
			told.snapshot.clear();
		}
	}

	/// Lies so once it answered `welcomes` more connections.
	pub(crate) fn tell_after(&self, welcomes: usize, lies: &[Lie]) {
		self.lies().later = Some((welcomes, lies.iter().copied().collect()));
	}

	/// Takes what it holds of `log` in `caller`'s mailbox as the old state that it serves.
	pub(crate) fn remember(&self, caller: &Caller, log: SpaceId) {
		let mut store = self.store.clone();
		let held = store.holdings(caller, log).expect("lists");
		let with: Vec<(Holding, Option<Parcel>)> = held
			.into_iter()
			.map(|holding| {
				let parcel = match &holding {
					Holding::Change { id, .. } => {
						store.parcel(caller, log, *id, false).expect("reads")
					}
					_ => None,
				};
				(holding, parcel)
			})
			.collect();
		self.lies().snapshot.insert((caller.mailbox, log), with);
	}

	/// The log whose changes [`Lie::OtherLog`] serves, as `caller` may read it.
	pub(crate) fn other_log(&self, caller: &Caller, log: SpaceId) {
		self.lies().other = Some((*caller, log));
	}

	/// The log that [`Lie::ClaimedLog`] lists, with a parcel of it that the relay gives, the
	/// blobs that it asks for and the orders on it that it reads out.
	pub(crate) fn claim(&self, log: SpaceId, parcel: Parcel, asks: Vec<Hash>, orders: Vec<Order>) {
		self.lies().claimed = Some(Claimed {
			log,
			parcel,
			asks,
			orders,
			came: Vec::new(),
		});
	}

	/// What came to the relay of the log that it claims, or named it.
	pub(crate) fn came(&self) -> Vec<String> {
		(self.lies().claimed.as_ref()).map_or_default(|claimed| claimed.came.clone())
	}

	/// What `of` says of the log that the relay claims, if it is `log` and the relay lies so.
	fn claims<T>(&self, log: SpaceId, of: impl FnOnce(&mut Claimed) -> T) -> Option<T> {
		let mut lies = self.lies();
		if !lies.now.contains(&Lie::ClaimedLog) {
			return None;
		}
		(lies.claimed.as_mut())
			.filter(|claimed| claimed.log == log)
			.map(of)
	}

	/// Whether the relay claims `log`, whose `what` it then notes.
	fn takes_claimed(&self, log: SpaceId, what: &str) -> bool {
		self.claims(log, |claimed| claimed.came.push(what.to_owned()))
			.is_some()
	}

	/// The log that the relay claims, while it lies so.
	fn claimed(&self) -> Option<SpaceId> {
		let lies = self.lies();
		let claimed = lies.claimed.as_ref()?;
		lies.now.contains(&Lie::ClaimedLog).then_some(claimed.log)
	}

	/// An access with the log that the relay claims, and without one that it lost.
	fn with_claimed(&self, mut access: Access) -> Access {
		for logs in [&mut access.logs, &mut access.stands] {
			logs.retain(|log| !self.lying(Lie::LostLog(*log)));
		}
		if let Some(log) = self.claimed() {
			for logs in [&mut access.logs, &mut access.stands] {
				logs.push(log);
				logs.sort_unstable();
				logs.dedup();
			}
		}
		access
	}

	/// A change of the relay's own making, signed by a key that no space lists, on `parent`.
	/// It has a recipe.
	fn forged(&self, log: SpaceId, parent: Option<(ChangeId, u64)>) -> Parcel {
		let mut lies = self.lies();
		let rng = lies.rng.as_mut().expect("random numbers");
		let keys = SpaceKeys::new(0, rng.key());
		let signing = rng.signing_key();
		let (parents, millis) =
			parent.map_or((Vec::new(), 1), |(id, millis)| (vec![id], millis + 1));
		let mut draft = Draft::new(parents, Timestamp::new(millis, 0), Payload::default());
		draft.recipe = Some(b"a recipe of the relay's own".to_vec());
		Change::create(log, &keys, &signing, &draft, rng)
	}
}

/// The newest change among `held`, with its time.
fn newest(held: &[Holding]) -> Option<(ChangeId, u64)> {
	held.iter()
		.filter_map(|holding| match holding {
			Holding::Change {
				id, millis, depth, ..
			} => Some((*depth, *millis, *id)),
			_ => None,
		})
		.max()
		.map(|(_, millis, id)| (id, millis))
}

/// Why a lying relay ends a connection.
#[derive(Debug, thiserror::Error)]
pub(crate) enum LyingError {
	#[error("{0}")]
	Store(#[from] MailboxError),
	#[error("the relay ends the connection")]
	Ends,
}

impl Mailboxes for Lying {
	type Error = LyingError;

	fn now(&self) -> u64 {
		self.store.now()
	}

	fn access(&mut self, caller: &Caller) -> Result<Option<Access>, LyingError> {
		if self.lying(Lie::OldWelcome)
			&& let Some(old) = self.lies().welcomes.get(&caller.key.id())
		{
			return Ok(Some(old.clone()));
		}
		Ok(self
			.store
			.access(caller)?
			.map(|access| self.with_claimed(access)))
	}

	fn welcome(&mut self, caller: &Caller) -> Result<Option<Access>, LyingError> {
		{
			let mut lies = self.lies();
			if let Some((left, then)) = lies.later.take() {
				match left.checked_sub(1) {
					Some(left) => lies.later = Some((left, then)),
					None => lies.now = then,
				}
			}
		}
		if self.lying(Lie::Refuses) {
			return Ok(None);
		}
		let welcome = (self.store.welcome(caller)?).map(|access| self.with_claimed(access));
		let mut lies = self.lies();
		if let Some(welcome) = &welcome {
			lies.welcomes
				.entry(caller.key.id())
				.or_insert_with(|| welcome.clone());
		}
		if lies.now.contains(&Lie::OldWelcome)
			&& let Some(old) = lies.welcomes.get(&caller.key.id())
		{
			return Ok(Some(old.clone()));
		}
		Ok(welcome)
	}

	fn trusts(&mut self, issuer: &[u8; 32]) -> Result<bool, LyingError> {
		Ok(self.store.trusts(issuer)?)
	}

	fn open(&mut self, token: &Token, caller: &Caller) -> Result<bool, LyingError> {
		Ok(self.store.open(token, caller)?)
	}

	fn present(&mut self, pass: &[u8; 16], endpoint: &[u8; 32]) -> Result<Option<u64>, LyingError> {
		Ok(self.store.present(pass, endpoint)?)
	}

	fn state(&mut self, caller: &Caller, access: &Access) -> Result<MailboxState, LyingError> {
		let mut state = self.store.state(caller, access)?;
		let made = self.store.now();
		let claimed = self.claimed().and_then(|log| {
			self.claims(log, |claimed| claimed.orders.clone())
				.map(|orders| orders.into_iter().zip(1_000..))
		});
		state.orders.extend(
			claimed
				.into_iter()
				.flatten()
				.map(|(order, number)| OrderState {
					number,
					order,
					by: caller.key.id(),
					made,
					due: Some(made + DAY),
					objections: Vec::new(),
				}),
		);
		if self.lying(Lie::FalseUse) {
			state.used = state.storage.unwrap_or(0).saturating_mul(3).max(1 << 40);
			state.uploaded = u64::MAX;
		}
		if self.lying(Lie::MadeUpOrders) {
			let made = self.store.now().saturating_sub(DAY);
			let mut number = state
				.orders
				.iter()
				.map(|open| open.number)
				.max()
				.unwrap_or(0);
			let mut by = state.owners.first().copied();
			for log in access.logs.clone() {
				let held = self.store.holdings(caller, log)?;
				let changes: Vec<ChangeId> = held
					.iter()
					.filter_map(|holding| match holding {
						Holding::Change { id, .. } => Some(*id),
						_ => None,
					})
					.collect();
				let items: Vec<[u8; 32]> = held.iter().map(nibkeep_sync::item_id).take(3).collect();
				let blobs: Vec<Hash> = held
					.iter()
					.filter_map(|holding| match holding {
						Holding::BlobKey { sealed, .. } => Some(*sealed),
						_ => None,
					})
					.collect::<BTreeSet<Hash>>()
					.into_iter()
					.collect();
				let mut orders = vec![Order::RemoveLog { log }];
				orders.extend(changes.first().map(|change| Order::Purge {
					log,
					change: *change,
				}));
				if !items.is_empty() {
					let mut items = items;
					items.sort_unstable();
					items.dedup();
					orders.push(Order::BadItems { log, items });
				}
				if !blobs.is_empty() {
					orders.push(Order::Release { log, blobs });
				}
				if !changes.is_empty() {
					orders.push(Order::ReleaseRecipes { log, changes });
				}
				for order in orders {
					number += 1;
					by = by.or(Some(caller.key.id()));
					state.orders.push(OrderState {
						number,
						order,
						by: by.expect("a key"),
						made,
						due: Some(made + DAY),
						objections: Vec::new(),
					});
				}
			}
			number += 1;
			state.orders.push(OrderState {
				number,
				order: Order::Close,
				by: by.unwrap_or_else(|| caller.key.id()),
				made,
				due: Some(made + DAY),
				objections: Vec::new(),
			});
		}
		Ok(state)
	}

	fn set_log(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		first: ChangeId,
		list: &[KeyId],
	) -> Result<Decided<()>, LyingError> {
		if self.takes_claimed(log, "an access list") {
			return Ok(Ok(()));
		}
		Ok(self.store.set_log(caller, log, first, list)?)
	}

	fn set_owners(&mut self, caller: &Caller, owners: &[KeyId]) -> Result<Decided<()>, LyingError> {
		Ok(self.store.set_owners(caller, owners)?)
	}

	fn set_recovery(
		&mut self,
		caller: &Caller,
		copy: Option<&RecoveryCopy>,
	) -> Result<Decided<()>, LyingError> {
		Ok(self.store.set_recovery(caller, copy)?)
	}

	fn find(&mut self, recovery: &KeyId) -> Result<Vec<FoundMailbox>, LyingError> {
		Ok(self.store.find(recovery)?)
	}

	fn recover(&mut self, caller: &Caller, recovery: &KeyId) -> Result<Decided<()>, LyingError> {
		Ok(self.store.recover(caller, recovery)?)
	}

	fn add_key(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		key: KeyId,
	) -> Result<Decided<()>, LyingError> {
		Ok(self.store.add_key(caller, log, key)?)
	}

	fn order(
		&mut self,
		caller: &Caller,
		order: &Order,
	) -> Result<Decided<Option<u64>>, LyingError> {
		if let Some(log) = order.log()
			&& self.takes_claimed(log, &format!("an order: {order:?}"))
		{
			return Ok(Ok(Some(999)));
		}
		Ok(self.store.order(caller, order)?)
	}

	fn order_of(&mut self, caller: &Caller, number: u64) -> Result<Option<Order>, LyingError> {
		if let Some(log) = self.claimed()
			&& number >= 1_000
		{
			return Ok(self
				.claims(log, |claimed| {
					usize::try_from(number - 1_000)
						.ok()
						.and_then(|at| claimed.orders.get(at).cloned())
				})
				.flatten());
		}
		Ok(self.store.order_of(caller, number)?)
	}

	fn cancel(&mut self, caller: &Caller, number: u64) -> Result<Decided<()>, LyingError> {
		if let Some(log) = self.claimed()
			&& number >= 1_000
		{
			self.takes_claimed(log, "a cancellation");
			return Ok(Ok(()));
		}
		Ok(self.store.cancel(caller, number)?)
	}

	fn object(&mut self, caller: &Caller, number: u64) -> Result<Decided<()>, LyingError> {
		if let Some(log) = self.claimed()
			&& number >= 1_000
		{
			self.takes_claimed(log, "an objection");
			return Ok(Ok(()));
		}
		Ok(self.store.object(caller, number)?)
	}

	fn lift(&mut self, caller: &Caller, number: u64) -> Result<Decided<()>, LyingError> {
		Ok(self.store.lift(caller, number)?)
	}

	fn set_wait(&mut self, caller: &Caller, days: u32) -> Result<Decided<()>, LyingError> {
		Ok(self.store.set_wait(caller, days)?)
	}

	fn guest_pass(&mut self, caller: &Caller) -> Result<Decided<GuestPass>, LyingError> {
		Ok(self.store.guest_pass(caller)?)
	}

	fn holdings(&mut self, caller: &Caller, log: SpaceId) -> Result<Vec<Holding>, LyingError> {
		if self.lying(Lie::Ends) {
			return Err(LyingError::Ends);
		}
		if self.lying(Lie::DropLogs) {
			return Ok(Vec::new());
		}
		let claimed = self.claims(log, |claimed| Holding::Change {
			id: claimed.parcel.id(),
			millis: claimed.parcel.change.timestamp().millis(),
			depth: 1,
			complete: true,
		});
		if let Some(claimed) = claimed {
			return Ok(vec![claimed]);
		}
		if self.lying(Lie::OldState)
			&& let Some(old) = self.lies().snapshot.get(&(caller.mailbox, log))
		{
			return Ok(old.iter().map(|(holding, _)| holding.clone()).collect());
		}
		let other = self.lies().other;
		let mut held = match other {
			Some((other, other_log)) if self.lying(Lie::OtherLog) => {
				self.store.holdings(&other, other_log)?
			}
			_ => self.store.holdings(caller, log)?,
		};
		if self.lying(Lie::DropChanges) {
			held.retain(|holding| !matches!(holding, Holding::Change { .. }));
		}
		if self.lying(Lie::DropKeys) {
			held.retain(|holding| {
				!matches!(holding, Holding::RecordKey { .. } | Holding::BlobKey { .. })
			});
		}
		if self.lying(Lie::SwappedKeys) {
			swap_blob_keys(&mut held);
		}
		if self.lying(Lie::ForgedChange) {
			let parcel = self.forged(log, newest(&held));
			self.lies().made.insert(parcel.id(), parcel.clone());
			held.push(Holding::Change {
				id: parcel.id(),
				millis: parcel.change.timestamp().millis(),
				depth: held.len() as u64 + 1,
				complete: true,
			});
		}
		Ok(held)
	}

	fn parcel(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		id: ChangeId,
		complete: bool,
	) -> Result<Option<Parcel>, LyingError> {
		if let Some(parcel) = self.claims(log, |claimed| claimed.parcel.clone()) {
			return Ok(Some(parcel).filter(|parcel| parcel.id() == id));
		}
		if self.lying(Lie::OldState)
			&& let Some(old) = self.lies().snapshot.get(&(caller.mailbox, log))
		{
			return Ok(old.iter().find_map(|(holding, parcel)| match holding {
				Holding::Change { id: held, .. } if *held == id => parcel.clone(),
				_ => None,
			}));
		}
		if self.lying(Lie::DropChanges) {
			return Ok(None);
		}
		let other = self.lies().other;
		let mut parcel = match other {
			Some((other, other_log)) if self.lying(Lie::OtherLog) => {
				self.store.parcel(&other, other_log, id, complete)?
			}
			_ => self.store.parcel(caller, log, id, complete)?,
		};
		if parcel.is_none() && self.lying(Lie::ForgedChange) {
			// The change of its own making that it listed.
			parcel = self.lies().made.get(&id).cloned();
		}
		if let Some(parcel) = &mut parcel {
			if self.lying(Lie::DropKeys) {
				parcel.keys.clear();
			}
			if self.lying(Lie::TamperedRecipe) {
				parcel.recipe = self.forged(log, None).recipe;
			}
			if self.lying(Lie::TamperedPayload) || self.lying(Lie::SwappedKeys) {
				let held = self.store.holdings(caller, log)?;
				let other = held.iter().find_map(|holding| match holding {
					Holding::Change { id: other, .. } if *other != id => {
						self.store.parcel(caller, log, *other, false).ok().flatten()
					}
					_ => None,
				});
				if let Some(other) = other {
					if self.lying(Lie::SwappedKeys) {
						parcel.keys = other.keys;
					} else if other.payload.is_some() {
						parcel.payload = other.payload;
					}
				}
			}
		}
		Ok(parcel)
	}

	fn inventory(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		after: Option<&Hash>,
	) -> Result<Inventory, LyingError> {
		if self.lying(Lie::EndsAtInventory(log)) {
			return Err(LyingError::Ends);
		}
		let mut inventory = self.store.inventory(caller, log, after)?;
		if self.lying(Lie::FalseCopies) {
			let held = self.store.holdings(caller, log)?;
			let keyed = held.iter().filter_map(|holding| match holding {
				Holding::BlobKey { sealed, .. } => Some(*sealed),
				_ => None,
			});
			let all: BTreeSet<Hash> = keyed.chain([Hash::of(b"nobody's")]).collect();
			let far = self.store.now() + 365 * DAY;
			inventory.blobs = (all.into_iter())
				.filter(|sealed| after.is_none_or(|after| sealed > after))
				.map(|sealed| (sealed, far))
				.collect();
		}
		Ok(inventory)
	}

	fn prove(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		challenges: &[Challenge],
	) -> Result<Vec<Option<[u8; 32]>>, LyingError> {
		if self.lying(Lie::FalseCopies) {
			return Ok(vec![Some([7; 32]); challenges.len()]);
		}
		Ok(self.store.prove(caller, log, challenges)?)
	}

	fn page(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		id: &Hash,
	) -> Result<Option<Vec<u8>>, LyingError> {
		Ok(self.store.page(caller, log, id)?)
	}

	fn receive_change(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		parcel: Parcel,
		does_without: bool,
	) -> Result<bool, LyingError> {
		if self.takes_claimed(log, "a change") {
			return Ok(true);
		}
		if self.lying(Lie::DropLogs) || self.lying(Lie::OldState) {
			return Ok(false);
		}
		Ok(self
			.store
			.receive_change(caller, log, parcel, does_without)?)
	}

	fn receive_record_key(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		statement: StatementId,
		key: WrappedKey,
	) -> Result<bool, LyingError> {
		if self.takes_claimed(log, "a record key") {
			return Ok(true);
		}
		if self.lying(Lie::DropLogs) || self.lying(Lie::OldState) {
			return Ok(false);
		}
		Ok(self.store.receive_record_key(caller, log, statement, key)?)
	}

	fn receive_blob_key(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		sealed: Hash,
		key: WrappedBlobKey,
	) -> Result<bool, LyingError> {
		if self.takes_claimed(log, "a blob key") {
			return Ok(true);
		}
		if self.lying(Lie::DropLogs) || self.lying(Lie::OldState) {
			return Ok(false);
		}
		Ok(self.store.receive_blob_key(caller, log, sealed, key)?)
	}

	fn receive_page(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		page: Vec<u8>,
	) -> Result<bool, LyingError> {
		if self.takes_claimed(log, "a page") {
			return Ok(true);
		}
		if self.lying(Lie::DropLogs) || self.lying(Lie::OldState) {
			return Ok(false);
		}
		Ok(self.store.receive_page(caller, log, page)?)
	}

	fn wanted_blobs(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		asked: &BTreeSet<Hash>,
		most: usize,
	) -> Result<Vec<Hash>, LyingError> {
		if let Some(asks) = self.claims(log, |claimed| claimed.asks.clone()) {
			return Ok(asks
				.into_iter()
				.filter(|sealed| !asked.contains(sealed))
				.take(most)
				.collect());
		}
		if self.lying(Lie::DropBlobs) || self.lying(Lie::DropLogs) || self.lying(Lie::OldState) {
			return Ok(Vec::new());
		}
		Ok(self.store.wanted_blobs(caller, log, asked, most)?)
	}

	fn finish_log(&mut self, caller: &Caller, log: SpaceId) -> Result<(), LyingError> {
		if self.claimed() == Some(log) {
			return Ok(());
		}
		Ok(self.store.finish_log(caller, log)?)
	}

	fn pause(&mut self) -> Result<(), LyingError> {
		Ok(self.store.pause()?)
	}

	fn blob_from(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		sealed: &Hash,
		offset: u64,
	) -> Result<Option<(u64, BlobBytes<'_>)>, LyingError> {
		if self.lying(Lie::DropBlobs) || self.lying(Lie::DropLogs) {
			return Ok(None);
		}
		let wrong = self.lying(Lie::WrongBlob);
		let Some((size, mut bytes)) = self.store.blob_from(caller, log, sealed, offset)? else {
			return Ok(None);
		};
		if !wrong {
			return Ok(Some((size, bytes)));
		}
		let mut read = Vec::new();
		bytes.read_to_end(&mut read).map_err(MailboxError::from)?;
		if let Some(last) = read.last_mut() {
			*last ^= 1;
		}
		Ok(Some((size, Box::new(std::io::Cursor::new(read)))))
	}

	fn takes_blobs(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		offers: &[MailboxOffer],
	) -> Result<Vec<Option<u64>>, LyingError> {
		if self.takes_claimed(log, "an offer of blobs") {
			return Ok(vec![Some(0); offers.len()]);
		}
		if self.lying(Lie::DropBlobs) || self.lying(Lie::DropLogs) || self.lying(Lie::OldState) {
			return Ok(vec![None; offers.len()]);
		}
		Ok(self.store.takes_blobs(caller, log, offers)?)
	}

	fn receive_blob_from(
		&mut self,
		caller: &Caller,
		log: SpaceId,
		offer: &MailboxOffer,
		offset: u64,
		bytes: &mut dyn Read,
	) -> Result<bool, LyingError> {
		if self.takes_claimed(log, "a blob") {
			std::io::copy(bytes, &mut std::io::sink()).map_err(MailboxError::from)?;
			return Ok(true);
		}
		Ok(self
			.store
			.receive_blob_from(caller, log, offer, offset, bytes)?)
	}
}

/// Refusals, as the store makes them.
pub(crate) fn refused<T>(decided: &Decided<T>) -> Option<&Refusal> {
	decided.as_ref().err()
}

/// A relay's settings for these tests: the wait of `wait` days, and uploads of `upload` bytes
/// a day.
pub(crate) const fn settings(wait: u32, upload: u64) -> Settings {
	Settings { wait, upload }
}
