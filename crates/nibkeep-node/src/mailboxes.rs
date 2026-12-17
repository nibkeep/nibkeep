//! Syncing with mailboxes, stores on relays that hold no keys, where the replicas of a space
//! leave its sealed changes and blobs for each other
//! ([sync specification](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/sync.md#8-mailboxes),
//! [Mailboxes](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/mailbox.md)): a sync with
//! each mailbox that the replica uses, in which an owner device keeps the mailbox in step and
//! other replicas object to the orders that they do not agree with, and which only takes from a
//! mailbox whose plan ended; opening a mailbox with a link, and renewing its plan with
//! another; moving its records to another relay; what its person asks of it; and the guest
//! passes that links carry.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use nibkeep_base::{Hash, MailboxId, SpaceId};
use nibkeep_crypto::rand_core::CryptoRng;
use nibkeep_log::ChangeId;
use nibkeep_net::{Connection, NetError, Network};
use nibkeep_sync::Transport;
use nibkeep_sync::mailbox::{
	GuestLink, MailboxLink, MailboxSession, MailboxState, MailboxSynced, Order, OrderState, Welcome,
};

use crate::library::addresses::Address;
use crate::library::mailboxes::{MailboxRecord, UsedMailbox};
use crate::library::sync::Syncing;
use crate::network::{ADDRESS_TIMEOUT, look_up};
use crate::role::Records;
use crate::{Library, NodeError, Relay};

/// What a sync with a mailbox did besides the sync: as an owner device, how it kept the
/// mailbox in step; as another replica, the orders that it objected to.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MailboxUpkeep {
	/// Whether this replica kept the mailbox in step, as an owner device: of a mailbox of its
	/// user's own, which answered it as one.
	pub owner: bool,
	/// Whether it set the owner devices.
	pub owners: bool,
	/// The logs that it added to the mailbox, or whose access lists it set.
	pub logs: Vec<SpaceId>,
	/// The orders that it made, with their numbers.
	pub ordered: Vec<(u64, Order)>,
	/// The orders that it cancelled, by their numbers.
	pub cancelled: Vec<u64>,
	/// The orders that it objected to, by their numbers.
	pub objected: Vec<u64>,
}

/// A sync with a mailbox.
#[derive(Debug)]
pub struct MailboxSyncedWith {
	/// The mailbox.
	pub mailbox: UsedMailbox,
	/// What the sync did, by log, or why it failed: [`NodeError::NotReached`] if the relay
	/// was not reached.
	pub synced: Result<MailboxSynced, NodeError>,
	/// What it did besides.
	pub upkeep: MailboxUpkeep,
	/// How many blobs and changes it refused, as the disk would have had less than 1 GiB
	/// free.
	pub refused: usize,
	/// The copies of checkouts on this device that it deleted, as it brought purges of their
	/// content.
	pub deleted: Vec<PathBuf>,
	/// The mailbox's plan, if it ended, as its state said before the sync: the sync then only
	/// took from it.
	pub ended: Option<PlanEnded>,
}

/// A mailbox's plan that ended: the mailbox takes nothing, and its relay destroys it unless
/// a token renews the plan before
/// ([Mailboxes, section 3](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/mailbox.md#3-tokens-and-links)).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlanEnded {
	/// When the plan ended, in milliseconds since 1970.
	pub ended: u64,
	/// When the relay destroys the mailbox.
	pub destroys: u64,
}

impl PlanEnded {
	/// The end of the plan that `state` tells, if it ended.
	#[must_use]
	pub fn of(state: &MailboxState) -> Option<Self> {
		Some(Self {
			ended: state.ends?,
			destroys: state.destroys?,
		})
	}
}

impl MailboxSyncedWith {
	/// What the sync brought and sent, in changes.
	///
	/// # Errors
	///
	/// Returns why the sync failed, if it did.
	pub fn counts(&self) -> Result<(usize, usize), String> {
		match &self.synced {
			Ok(synced) => Ok(synced.logs.iter().fold((0, 0), |(received, sent), log| {
				(received + log.received.changes, sent + log.sent.changes)
			})),
			Err(error) => Err(error.to_string()),
		}
	}
}

/// How a replica reaches the mailbox endpoints of relays: [`Network`] connects over the
/// network, through no relay; a test may connect over a transport of its own, such as one to
/// mailboxes in its own process.
pub trait MailboxConnector {
	/// A connection to a mailbox endpoint.
	type Connection: Transport;

	/// Connects to the mailbox endpoint `relay` at `at`.
	///
	/// # Errors
	///
	/// Returns [`NodeError::NotReached`] if it does not connect, with why, and
	/// [`NodeError::Network`] with [`NetError::Refused`] if the relay refused.
	fn reach_mailbox(&self, relay: [u8; 32], at: &Address) -> Result<Self::Connection, NodeError>;

	/// Ends a connection, once the other side has read what this side sent.
	fn end_mailbox(&self, connection: Self::Connection) {
		drop(connection);
	}
}

impl MailboxConnector for Network {
	type Connection = Connection;

	fn reach_mailbox(&self, relay: [u8; 32], at: &Address) -> Result<Connection, NodeError> {
		connect_mailbox(self, relay, at)
	}

	fn end_mailbox(&self, connection: Connection) {
		connection.close();
	}
}

/// Connects to the mailbox endpoint `relay` at `at`: looks up its host, for up to
/// [`ADDRESS_TIMEOUT`], then connects there, through no relay, for up to as long again.
///
/// # Errors
///
/// Returns [`NodeError::NotReached`] if it does not connect, with why, and
/// [`NodeError::Network`] with [`NetError::Refused`] if the relay refused.
pub(crate) fn connect_mailbox(
	network: &Network,
	relay: [u8; 32],
	at: &Address,
) -> Result<Connection, NodeError> {
	let not_reached = |why: String| NodeError::NotReached {
		addresses: at.to_string(),
		why,
	};
	let (sockets, why) = look_up(std::slice::from_ref(at));
	if sockets.is_empty() {
		return Err(not_reached(why));
	}
	match network.connect_mailbox(relay, &sockets, ADDRESS_TIMEOUT) {
		Ok(connection) => Ok(connection),
		Err(NetError::Refused) => Err(NetError::Refused.into()),
		Err(NetError::Timeout) => Err(not_reached("no answer in time".to_owned())),
		Err(error) => Err(not_reached(error.to_string())),
	}
}

/// Says hello as this replica to the mailbox at the other end of `connection`.
fn hello<'t, T: Transport>(
	library: &mut Library,
	connection: &'t mut T,
	mailbox: MailboxId,
	now: &dyn Fn() -> u64,
) -> Result<MailboxSession<'t, T>, NodeError> {
	let syncing = Syncing::new(library, now);
	Ok(MailboxSession::hello(connection, &syncing, mailbox)?)
}

/// Connects to `mailbox`, says hello, and runs `act` on the session, which ends it.
fn with_session<C: MailboxConnector, T>(
	library: &mut Library,
	network: &C,
	mailbox: &UsedMailbox,
	now: &dyn Fn() -> u64,
	act: impl FnOnce(&mut Library, MailboxSession<'_, C::Connection>) -> Result<T, NodeError>,
) -> Result<T, NodeError> {
	let mut connection = network.reach_mailbox(mailbox.relay, &mailbox.at)?;
	let acted = hello(library, &mut connection, mailbox.mailbox, now)
		.and_then(|session| act(library, session));
	network.end_mailbox(connection);
	acted
}

/// Syncs once with each mailbox that the replica uses ([`Library::mailboxes_in_use`]), one
/// after the other, as [`sync_with_mailbox`] does; records each sync, or try, in `records`,
/// and forgets there the mailboxes that it no longer uses. A mailbox that is not reached is
/// in the result as a sync that failed.
///
/// # Errors
///
/// Returns an error if the mailboxes that the library uses cannot be read, or the records
/// forget the others; a sync that cannot be recorded is in the result as one that failed.
pub fn sync_with_mailboxes(
	library: &mut Library,
	network: &impl MailboxConnector,
	records: Option<&Records>,
	now: &dyn Fn() -> u64,
	rng: &mut impl CryptoRng,
) -> Result<Vec<MailboxSyncedWith>, NodeError> {
	sync_mailboxes_in(library, network, records, None, now, rng)
}

/// Syncs as [`sync_with_mailboxes`] does, with those of the mailboxes that the replica uses
/// that are in `only`, if it is given.
pub(crate) fn sync_mailboxes_in(
	library: &mut Library,
	network: &impl MailboxConnector,
	records: Option<&Records>,
	only: Option<&BTreeSet<MailboxId>>,
	now: &dyn Fn() -> u64,
	rng: &mut impl CryptoRng,
) -> Result<Vec<MailboxSyncedWith>, NodeError> {
	let used = library.mailboxes_in_use()?;
	if let Some(records) = records {
		records.forget_mailboxes_but(&used.iter().map(|used| used.mailbox).collect())?;
	}
	let mut synced = Vec::new();
	for mailbox in used {
		if only.is_some_and(|only| !only.contains(&mailbox.mailbox)) {
			continue;
		}
		let (began, kept) = (now(), library.changes_kept());
		let mut with = sync_with_mailbox(library, network, mailbox, records, now, rng);
		// A sync that cannot be recorded is told as failed, of that mailbox alone: the next
		// syncs with it again.
		if let Some(records) = records
			&& let Err(error) = kept.and_then(|kept| {
				records.record_mailbox_sync(with.mailbox.mailbox, (began, kept), with.counts())
			})
			&& with.synced.is_ok()
		{
			with.synced = Err(error);
		}
		synced.push(with);
	}
	Ok(synced)
}

/// Syncs once with `mailbox`, as the sync specification's section 8 says: says hello and
/// reads the state; as an owner device, keeps the mailbox in step, with the state that it read
/// before the sync, and with `records` of the purges that it ordered; as another replica,
/// objects to the open orders that it does not agree with; and syncs the logs, labelling each
/// blob kept or temporary as the space's record says. What it receives is taken as from a
/// replica. After the sync, an owner device orders the mailbox to remove the logs that it
/// holds and that no space it holds names any more, now that the sync brought what the
/// mailbox held of them, over a connection of its own.
pub fn sync_with_mailbox(
	library: &mut Library,
	network: &impl MailboxConnector,
	mailbox: UsedMailbox,
	records: Option<&Records>,
	now: &dyn Fn() -> u64,
	rng: &mut impl CryptoRng,
) -> MailboxSyncedWith {
	let mut with = MailboxSyncedWith {
		mailbox,
		synced: Err(NodeError::NotFound),
		upkeep: MailboxUpkeep::default(),
		refused: 0,
		deleted: Vec::new(),
		ended: None,
	};
	with.synced = sync_mailbox(library, network, &mut with, records, (now, rng));
	with
}

/// The sync of [`sync_with_mailbox`], which notes in `with` what it did besides.
fn sync_mailbox(
	library: &mut Library,
	network: &impl MailboxConnector,
	with: &mut MailboxSyncedWith,
	records: Option<&Records>,
	(now, rng): (&dyn Fn() -> u64, &mut impl CryptoRng),
) -> Result<MailboxSynced, NodeError> {
	let used = with.mailbox.clone();
	let mut connection = network.reach_mailbox(used.relay, &used.at)?;
	// What the checkouts held before, to tell whether purges that arrive leave their copies
	// unchanged.
	let known = library.checkout_contents().unwrap_or_default();
	let result = sync_connected(library, &mut connection, &used, with, records, now);
	network.end_mailbox(connection);
	let (synced, state) = result?;
	library.settle_keys(now(), rng)?;
	// What a restore that came brought back, and a wait that the marks changed.
	let _ = library.settle_waiting(now());
	with.deleted = library
		.settle_checkouts(&known, now(), rng)
		.unwrap_or_default();
	if with.upkeep.owner {
		let unnamed = unnamed_logs(library, &used, &state, &synced)?;
		// One that fails is ordered at the next sync.
		if !unnamed.is_empty() {
			let _ = order_removals(library, network, &used, &unnamed, now, &mut with.upkeep);
		}
	}
	Ok(synced)
}

/// Says hello on `connection`, reads the state, keeps the mailbox in step or objects, and
/// syncs; returns what the sync did, and the state that it read before.
fn sync_connected<T: Transport>(
	library: &mut Library,
	connection: &mut T,
	used: &UsedMailbox,
	with: &mut MailboxSyncedWith,
	records: Option<&Records>,
	now: &dyn Fn() -> u64,
) -> Result<(MailboxSynced, MailboxState), NodeError> {
	let mut session = hello(library, connection, used.mailbox, now)?;
	let welcome = session.welcome().clone();
	let state = session.state()?;
	with.ended = PlanEnded::of(&state);
	// Only a mailbox of the user's own, which the personal space names, is kept in step: a
	// relay may answer as to an owner device for any, as one that another admin named.
	with.upkeep.owner = welcome.owner && used.own;
	// The spaces that it holds, as a peer sync offers them: those that list it, and those
	// that it waits to be listed in, whose listing it can only learn so; not one that
	// revoked it or that its member left.
	let held: BTreeSet<SpaceId> = library
		.spaces()
		.into_iter()
		.filter(|&space| {
			matches!(
				library.check_not_revoked(space),
				Ok(()) | Err(NodeError::NotListed)
			)
		})
		.collect();
	// The logs of the spaces that name it, and of their groups; and any other that it holds
	// and that the mailbox lets it use, so that it learns there of a space's record that
	// names the mailbox, or of its own listing, before another device tells it.
	let mut logs: BTreeSet<SpaceId> = used.logs.iter().copied().collect();
	logs.extend(welcome.logs.iter().filter(|log| held.contains(log)));
	if with.upkeep.owner {
		keep_in_step(
			library,
			&mut session,
			(used, &state, &logs),
			records,
			now(),
			&mut with.upkeep,
		)?;
	} else {
		object(
			library,
			&mut session,
			(used, &state, &logs),
			&mut with.upkeep,
		)?;
		logs.retain(|log| welcome.logs.contains(log));
	}
	let kept: BTreeMap<SpaceId, u64> = logs.iter().map(|log| (*log, used.kept_of(*log))).collect();
	let mut keeps =
		|log: SpaceId, _: &Hash, size: u64| kept.get(&log).is_some_and(|most| size <= *most);
	let mut syncing = Syncing::new(library, now);
	// A mailbox whose plan ended takes nothing: the replica only takes what it holds.
	let synced = if state.ended() {
		session.take(&mut syncing, logs.into_iter().collect(), &mut keeps)
	} else {
		session.sync(&mut syncing, logs.into_iter().collect(), &mut keeps)
	};
	with.refused = syncing.refused();
	// Saves what a sync that failed received.
	drop(syncing);
	Ok((synced?, state))
}

/// Keeps a mailbox in step, as an owner device, with the state that it read before the sync:
/// sets the owner devices and the logs' access lists where the state names others, orders
/// each purge that counts and that it has not ordered yet, as `records` say, and cancels the
/// orders that it does not agree with.
fn keep_in_step<T: Transport>(
	library: &Library,
	session: &mut MailboxSession<'_, T>,
	(used, state, logs): (&UsedMailbox, &MailboxState, &BTreeSet<SpaceId>),
	records: Option<&Records>,
	at: u64,
	upkeep: &mut MailboxUpkeep,
) -> Result<(), NodeError> {
	let owners = library.owner_devices()?;
	let mut stated = state.owners.clone();
	stated.sort_unstable();
	if !owners.is_empty() && owners != stated {
		session.set_owners(owners.clone())?;
		upkeep.owners = true;
	}
	for &log in logs {
		// A log that the replica holds empty, as a space that it learned of through this
		// mailbox, or cannot read, it sets once it holds the log's first change: the sync
		// brings it.
		let Ok(Some(first)) = library.first_change(log) else {
			continue;
		};
		let list = library.access_list(log, &owners)?;
		if let Some(held) = state.logs.iter().find(|held| held.log == log) {
			let mut stated = held.list.clone();
			stated.sort_unstable();
			// One whose first change is another is no log of this space's: the sync checks
			// what it brings.
			if held.first != first {
				continue;
			}
			// A key added to the list stays until the list is set: so it is set again once
			// the key, or the replica that added it, may no longer use the log.
			let ended = if held.added.is_empty() {
				false
			} else {
				let ended = library.ended_keys(log)?;
				held.added
					.iter()
					.any(|added| ended.contains(&added.key) || ended.contains(&added.by))
			};
			if stated == list && !ended {
				continue;
			}
		}
		session.set_log(log, first, list)?;
		upkeep.logs.push(log);
	}
	let ordered = match records {
		Some(records) => records.ordered(used.mailbox)?,
		None => BTreeSet::new(),
	};
	let mut read = Read::default();
	for &log in logs {
		for change in read.purges(library, log)?.clone() {
			if ordered.contains(&(log, change)) {
				continue;
			}
			let order = Order::Purge { log, change };
			let number = if let Some(open) = state.orders.iter().find(|open| open.order == order) {
				Some(open.number)
			} else {
				// None while the mailbox does not hold the purge, as before the sync that
				// brings it: it is ordered at the next.
				let number = session.order(order.clone())?;
				if let Some(number) = number {
					upkeep.ordered.push((number, order));
				}
				number
			};
			if let (Some(_), Some(records)) = (number, records) {
				records.record_ordered(used.mailbox, log, change, at)?;
			}
		}
	}
	for open in &state.orders {
		let cancels = match &open.order {
			Order::RemoveLog { log } => used.logs.contains(log),
			// The replica syncs with it as a space that it holds names it.
			Order::Close => true,
			_ => disagrees(library, used, &open.order, &mut read)?,
		};
		if cancels {
			session.cancel(open.number)?;
			upkeep.cancelled.push(open.number);
		}
	}
	Ok(())
}

/// Objects, as a replica that is not an owner device, to each open order on a log that it
/// syncs with the mailbox that it does not agree with, and has not objected to yet.
fn object<T: Transport>(
	library: &Library,
	session: &mut MailboxSession<'_, T>,
	(used, state, logs): (&UsedMailbox, &MailboxState, &BTreeSet<SpaceId>),
	upkeep: &mut MailboxUpkeep,
) -> Result<(), NodeError> {
	let own = library.own_key_id();
	let mut read = Read::default();
	for open in &state.orders {
		let OrderState {
			number,
			order,
			due,
			objections,
			..
		} = open;
		if due.is_none()
			|| objections.contains(&own)
			|| !order.log().is_some_and(|log| logs.contains(&log))
		{
			continue;
		}
		if disagrees(library, used, order, &mut read)? {
			session.object(*number)?;
			upkeep.objected.push(*number);
		}
	}
	Ok(())
}

/// What a replica read of its logs to decide on a mailbox's orders, each once.
#[derive(Default)]
struct Read {
	/// The purges that count in each log, as [`Library::counting_purges`] says.
	purges: BTreeMap<SpaceId, BTreeSet<ChangeId>>,
}

impl Read {
	/// The purges that count in `log`: each that keeps something purged.
	fn purges(
		&mut self,
		library: &Library,
		log: SpaceId,
	) -> Result<&BTreeSet<ChangeId>, NodeError> {
		Ok(match self.purges.entry(log) {
			Entry::Occupied(read) => read.into_mut(),
			Entry::Vacant(unread) => unread.insert(library.counting_purges(log)?),
		})
	}
}

/// Whether the replica disagrees with an order: of a purge that it holds and that keeps
/// nothing purged, as one set aside or rejected, or one that a counting change restored, so
/// that the mailbox would destroy for good what counts again; of bad items; or of a release
/// of files that it keeps in the mailbox for good, as `used` says. A relay takes a purge
/// whatever it names, so the order of one that names what the purge does not build on comes
/// to the replica, which rejected it. NibKeep orders neither bad items nor releases, and an
/// order of bad items that names a change that no replica holds yet hides it, and what builds
/// on it, until it is destroyed, and is refused for good then, though a replica may get it
/// otherwise.
fn disagrees(
	library: &Library,
	used: &UsedMailbox,
	order: &Order,
	read: &mut Read,
) -> Result<bool, NodeError> {
	match order {
		Order::Purge { log, change } if library.holds_space(*log) => {
			Ok(library.held_change(*log, *change)?.is_some()
				&& !read.purges(library, *log)?.contains(change))
		}
		Order::BadItems { log, .. } => Ok(library.holds_space(*log)),
		Order::Release { log, blobs } if library.holds_space(*log) => {
			library.keeps_in_mailbox(*log, blobs, used.kept_of(*log))
		}
		_ => Ok(false),
	}
}

/// The logs that the mailbox holds and the replica holds, that no space that it holds names
/// any more, as it now knows, and that no order removes yet, as the state read before the
/// sync says. Only of the logs that `synced` synced, so that the replica knows what the
/// mailbox held of them, and that it holds a first change of: a space that it learned of in
/// that sync, as through the personal space's log, it holds empty, and its records, which
/// may name the mailbox, come at the next.
fn unnamed_logs(
	library: &Library,
	used: &UsedMailbox,
	state: &MailboxState,
	synced: &MailboxSynced,
) -> Result<Vec<SpaceId>, NodeError> {
	let named: BTreeSet<SpaceId> = library
		.mailboxes_in_use()?
		.into_iter()
		.filter(|now| now.relay == used.relay && now.mailbox == used.mailbox)
		.flat_map(|now| now.logs)
		.collect();
	let removing: BTreeSet<SpaceId> = state
		.orders
		.iter()
		.filter_map(|open| match open.order {
			Order::RemoveLog { log } => Some(log),
			_ => None,
		})
		.collect();
	let held: BTreeSet<SpaceId> = library.held_spaces().into_iter().collect();
	let synced: BTreeSet<SpaceId> = synced.logs.iter().map(|log| log.space).collect();
	Ok(state
		.logs
		.iter()
		.map(|held| held.log)
		.filter(|log| {
			held.contains(log)
				&& synced.contains(log)
				&& !named.contains(log)
				&& !removing.contains(log)
				&& matches!(library.first_change(*log), Ok(Some(_)))
		})
		.collect())
}

/// Orders the mailbox, over a connection of its own, to remove `logs`.
fn order_removals(
	library: &mut Library,
	network: &impl MailboxConnector,
	used: &UsedMailbox,
	logs: &[SpaceId],
	now: &dyn Fn() -> u64,
	upkeep: &mut MailboxUpkeep,
) -> Result<(), NodeError> {
	with_session(library, network, used, now, |_, mut session| {
		for &log in logs {
			let order = Order::RemoveLog { log };
			if let Some(number) = session.order(order.clone())? {
				upkeep.ordered.push((number, order));
			}
		}
		Ok(session.end()?)
	})
}

/// Reads a mailbox's state, as its relay answers this replica: the welcome, which says
/// whether this replica is an owner device and which logs it may use, and the state, as much
/// as the replica may see of it.
///
/// # Errors
///
/// Returns [`NodeError::NotReached`] if the relay was not reached, and an error if the
/// mailbox refuses the replica or breaks the protocol.
pub fn mailbox_state(
	library: &mut Library,
	network: &impl MailboxConnector,
	mailbox: &UsedMailbox,
	now: &dyn Fn() -> u64,
) -> Result<(Welcome, MailboxState), NodeError> {
	with_session(library, network, mailbox, now, |_, mut session| {
		let welcome = session.welcome().clone();
		let state = session.state()?;
		session.end()?;
		Ok((welcome, state))
	})
}

/// What a person asks of a mailbox of their own, from one of their devices.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MailboxAsk {
	/// Cancel an order, by its number.
	Cancel(u64),
	/// Lift the objections to an order, by its number, so that it waits its time again.
	Lift(u64),
	/// Wait this many days before the mailbox carries out an order.
	Wait(u32),
	/// Close the mailbox, after the wait.
	Close,
	/// Remove the logs of these spaces and groups, after the wait.
	RemoveLogs(Vec<SpaceId>),
}

/// Asks a mailbox of the person's for `ask`, as an owner device. Returns the numbers of the
/// orders made, for [`MailboxAsk::Close`] and [`MailboxAsk::RemoveLogs`]: those that the
/// mailbox did not take, as it holds no such log, are left out.
///
/// # Errors
///
/// Returns [`NodeError::OwnersOnly`] if the mailbox is not the person's own, as the personal
/// space names it, or does not answer this replica as an owner device,
/// [`NodeError::NotReached`] if the relay was not reached, and an error if the
/// mailbox refuses or breaks the protocol.
pub fn ask_mailbox(
	library: &mut Library,
	network: &impl MailboxConnector,
	mailbox: &UsedMailbox,
	ask: &MailboxAsk,
	now: &dyn Fn() -> u64,
) -> Result<Vec<u64>, NodeError> {
	if !mailbox.own {
		return Err(NodeError::OwnersOnly("tell the mailbox what to do"));
	}
	with_session(library, network, mailbox, now, |_, mut session| {
		if !session.welcome().owner {
			return Err(NodeError::OwnersOnly("tell the mailbox what to do"));
		}
		let mut made = Vec::new();
		match ask {
			MailboxAsk::Cancel(number) => session.cancel(*number)?,
			MailboxAsk::Lift(number) => session.lift(*number)?,
			MailboxAsk::Wait(days) => session.set_wait(*days)?,
			MailboxAsk::Close => made.extend(session.order(Order::Close)?),
			MailboxAsk::RemoveLogs(logs) => {
				for &log in logs {
					made.extend(session.order(Order::RemoveLog { log })?);
				}
			}
		}
		session.end()?;
		Ok(made)
	})
}

/// Opens the mailbox that `link` names, with its token, which makes this replica its first
/// owner device, and names it in the personal space, keeping files of up to `kept` bytes for
/// good; the next sync with it adds the personal space's log. Opening it again, as after a
/// try that failed, is answered as an owner device too.
///
/// # Errors
///
/// Returns [`NodeError::NotAMailboxLink`] if the link names no address of the form that a
/// record takes, [`NodeError::TwoMailboxes`] if the personal space names two others,
/// [`NodeError::AiAgentMayNot`] for an AI agent's replica, [`NodeError::NotReached`] if the
/// relay was not reached, and an error if the relay refuses the token, as one that expired, or
/// the record cannot be saved.
pub fn open_mailbox(
	library: &mut Library,
	network: &impl MailboxConnector,
	link: &MailboxLink,
	kept: u64,
	now: &dyn Fn() -> u64,
	rng: &mut impl CryptoRng,
) -> Result<MailboxRecord, NodeError> {
	let at: Address = link
		.at
		.parse()
		.map_err(|_| NodeError::NotAMailboxLink(link.to_string()))?;
	let record = MailboxRecord {
		relay: link.relay,
		at,
		mailbox: link.token.mailbox,
		owner: library.user_id(),
		kept,
	};
	let personal = library.personal_space();
	library.check_naming(personal, &record)?;
	let mut connection = network.reach_mailbox(record.relay, &record.at)?;
	let opened = (|| -> Result<(), NodeError> {
		let owners = library.owner_devices()?;
		let syncing = Syncing::new(library, now);
		let mut session = MailboxSession::open(&mut connection, &syncing, &link.token)?;
		drop(syncing);
		if !session.welcome().owner {
			return Err(NodeError::OwnersOnly("open the mailbox"));
		}
		session.set_owners(owners)?;
		session.end()?;
		Ok(())
	})();
	network.end_mailbox(connection);
	opened?;
	library.name_mailbox(personal, &record, now(), rng)?;
	Ok(record)
}

/// Renews the plan of a mailbox of the person's own with the token that `link` carries, as
/// the relay's operator or a service that sells plans gives it: presents it to the mailbox
/// as an owner device, where this device uses it, whichever relay the link names, and reads
/// the mailbox's state then. The relay renews the plan if the
/// plan's issuer signed the token and its serial is higher; a token that it already took
/// changes nothing.
///
/// # Errors
///
/// Returns [`NodeError::WhichMailbox`] if this device uses no mailbox of the person's own
/// that the link names, [`NodeError::OwnersOnly`] if the mailbox does not answer this
/// replica as an owner device, [`NodeError::NotReached`] if the relay was not reached, and an
/// error if the relay refuses the token, as one that expired or of another issuer.
pub fn renew_mailbox(
	library: &mut Library,
	network: &impl MailboxConnector,
	link: &MailboxLink,
	now: &dyn Fn() -> u64,
) -> Result<MailboxState, NodeError> {
	// By its ID alone: the link may name the relay where the mailbox was before a move.
	let Some(used) = library
		.mailboxes_in_use()?
		.into_iter()
		.find(|used| used.own && used.mailbox == link.token.mailbox)
	else {
		return Err(NodeError::WhichMailbox(format!(
			"you use no mailbox {} of your own: the link renews no other",
			link.token.mailbox
		)));
	};
	let mut connection = network.reach_mailbox(used.relay, &used.at)?;
	let renewed = (|| -> Result<MailboxState, NodeError> {
		let syncing = Syncing::new(library, now);
		let mut session = MailboxSession::open(&mut connection, &syncing, &link.token)?;
		drop(syncing);
		if !session.welcome().owner {
			return Err(NodeError::OwnersOnly("renew the mailbox's plan"));
		}
		let state = session.state()?;
		session.end()?;
		Ok(state)
	})();
	network.end_mailbox(connection);
	renewed
}

/// What [`move_mailbox`] did: the spaces whose records it moved, those whose records another
/// admin wrote, which name the old relay until that admin moves them, and the sync with the
/// mailbox at its old relay.
#[derive(Debug)]
pub struct MailboxMoved {
	/// The spaces whose records now name the mailbox at its new relay.
	pub moved: Vec<SpaceId>,
	/// The spaces that name the mailbox where this device may not change the record.
	pub left: Vec<SpaceId>,
	/// The sync with the mailbox at its old relay, which left the new records there for the
	/// replicas that sync only with the mailbox; it fails if the old relay keeps it no more.
	pub old: MailboxSyncedWith,
}

/// Moves the records of `mailbox` to the relay `relay` at `at`, where its operator moved the
/// mailbox, with all it holds and the same ID
/// ([Sync, section 8](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/sync.md#8-mailboxes)):
/// first checks that the mailbox answers there, then replaces, in each space that names it
/// and where this device may name a mailbox, its record with one that names the new relay,
/// in a governing change, and syncs once with the mailbox at its old relay, as
/// [`sync_with_mailbox`] does with `records`, so that the replicas that sync only with the
/// mailbox learn of the move there. The next sync is with the mailbox at the new relay.
///
/// # Errors
///
/// Returns [`NodeError::WhichMailbox`] if the mailbox is not the person's own,
/// [`NodeError::NotReached`] if the new relay was not reached, an error if it does not keep
/// the mailbox, or answers this replica as none that may use it, and an error if a space
/// cannot be read or a change saved.
pub fn move_mailbox(
	library: &mut Library,
	network: &impl MailboxConnector,
	(mailbox, records): (&UsedMailbox, Option<&Records>),
	(relay, at): ([u8; 32], &Address),
	now: &dyn Fn() -> u64,
	rng: &mut impl CryptoRng,
) -> Result<MailboxMoved, NodeError> {
	if !mailbox.own {
		return Err(NodeError::WhichMailbox(format!(
			"the mailbox {} is another person's: only its owner moves it",
			mailbox.mailbox
		)));
	}
	let moved = UsedMailbox {
		relay,
		at: at.clone(),
		..mailbox.clone()
	};
	with_session(library, network, &moved, now, |_, session| {
		Ok(session.end()?)
	})?;
	let (mut moved, mut left) = (Vec::new(), Vec::new());
	for space in library.held_spaces() {
		let names = library.named_mailboxes(space).is_ok_and(|named| {
			named
				.iter()
				.any(|named| named.record.mailbox == mailbox.mailbox)
		});
		if !names {
			continue;
		}
		if library.check_may_name_mailbox(space).is_err() {
			left.push(space);
			continue;
		}
		if library.move_mailbox(space, mailbox.mailbox, (relay, at), now(), rng)? {
			moved.push(space);
		}
	}
	let old = sync_with_mailbox(library, network, mailbox.clone(), records, now, rng);
	Ok(MailboxMoved { moved, left, old })
}

/// A guest pass for the relay of a link that this replica makes, if the relay is on the host
/// of a mailbox that it uses: asked of that mailbox, the one of its own user first.
///
/// # Errors
///
/// Returns an error if the library cannot be read, or every mailbox on that host failed to
/// give one.
pub fn guest_pass_for(
	library: &mut Library,
	network: &impl MailboxConnector,
	relay: &Relay,
	now: &dyn Fn() -> u64,
) -> Result<Option<GuestLink>, NodeError> {
	let mut on_host: Vec<UsedMailbox> = library
		.mailboxes_in_use()?
		.into_iter()
		.filter(|used| used.on_host_of(relay))
		.collect();
	on_host.sort_by_key(|used| !used.own);
	let mut failed = None;
	for used in on_host {
		let asked = with_session(library, network, &used, now, |_, mut session| {
			let pass = session.guest_pass()?;
			session.end()?;
			Ok(pass)
		});
		match asked {
			Ok(pass) => {
				return Ok(Some(GuestLink {
					relay: used.relay,
					at: used.at.to_string(),
					pass: pass.pass,
				}));
			}
			Err(error) => failed = Some(error),
		}
	}
	failed.map_or(Ok(None), Err)
}

/// Presents a link's guest pass to the relay's mailbox endpoint, from `network`'s endpoint,
/// which the relay then forwards for until the time that it returns.
///
/// # Errors
///
/// Returns [`NodeError::NotAMailboxLink`] if the pass names no address of the form that a
/// record takes, [`NodeError::NotReached`] if the relay was not reached, and an error if it
/// refuses the pass, as one that was presented or expired.
pub fn present_guest_pass(network: &Network, guest: &GuestLink) -> Result<u64, NodeError> {
	let at: Address = guest
		.at
		.parse()
		.map_err(|_| NodeError::NotAMailboxLink(guest.to_string()))?;
	let mut connection = connect_mailbox(network, guest.relay, &at)?;
	let presented = nibkeep_sync::mailbox::present_guest(&mut connection, &guest.pass);
	connection.close();
	Ok(presented?)
}
