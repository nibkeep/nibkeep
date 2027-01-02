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
use nibkeep_crypto::KeyId;
use nibkeep_crypto::rand_core::CryptoRng;
use nibkeep_log::ChangeId;
use nibkeep_net::{Connection, NetError, Network};
use nibkeep_sync::mailbox::{
	GuestLink, MailboxLink, MailboxSession, MailboxState, MailboxSynced, Order, OrderState, Welcome,
};
use nibkeep_sync::{Counts, Reason, SpaceSynced, SyncError, Transport};
use serde_json::{Value as Json, json};

use crate::library::addresses::Address;
use crate::library::mailboxes::{MailboxRecord, UsedMailbox};
use crate::library::sync::Syncing;
use crate::network::{ADDRESS_TIMEOUT, At, look_up};
use crate::role::Records;
use crate::{Library, NodeError, Relay};

mod counted;
pub(crate) mod recovering;
mod releases;
mod step;

pub use counted::{AskedMailbox, remove_with_mailboxes};
use releases::{Offered, Releases, disagreed};
use step::After;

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
	/// Whether it set the mailbox's recovery file, or took it away.
	pub recovery: bool,
	/// Why it could not do after the sync what was left to bring the mailbox in step, which
	/// the next sync does.
	pub failed: Option<String>,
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
	/// What the person is to know of the mailbox.
	pub notices: MailboxNotices,
	/// The IDs of the recovery keys whose codes open the mailbox's recovery file, as the sync
	/// left it; `None` where the mailbox does not say, as it tells its owner devices alone.
	pub recovery: Option<Vec<KeyId>>,
}

/// What a mailbox's state tells a person about it that they may have to act on.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MailboxNotices {
	/// The mailbox's plan, if it ended: the mailbox takes nothing then.
	pub ended: Option<PlanEnded>,
	/// What becomes of the mailbox where its plan keeps nothing, so that its relay only
	/// forwards for the devices of the person who owns it.
	pub forwards_alone: Option<ForwardsAlone>,
	/// Who took this device off a mailbox of its person's, if an owner device did.
	pub taken_off: Option<TakenOff>,
	/// The standing recovery codes of the person's that devices used with a mailbox of
	/// theirs which the personal space does not list: someone else may have found the code.
	pub codes_used: Vec<CodeUsed>,
}

impl MailboxNotices {
	/// What `state`, as the mailbox `used` answered it to this replica, tells the person of
	/// `library`.
	///
	/// # Errors
	///
	/// Returns an error if the personal space cannot be read.
	pub fn of(
		library: &Library,
		used: &UsedMailbox,
		state: &MailboxState,
	) -> Result<Self, NodeError> {
		let mut notices = Self {
			ended: PlanEnded::of(state),
			forwards_alone: state.storage.is_none().then_some(ForwardsAlone {
				empties: state.empties,
			}),
			..Self::default()
		};
		if used.own {
			notices.taken_off = taken_off(library, state)?;
			notices.codes_used = codes_used(library, state)?;
		}
		Ok(notices)
	}
}

/// Notices as the records of syncs hold them: JSON, which only this program reads.
impl MailboxNotices {
	pub(crate) fn to_record(&self) -> Option<String> {
		if *self == Self::default() {
			return None;
		}
		let value = json!({
			"ended": self.ended.map(|ended| [ended.ended, ended.destroys]),
			"forwards_alone": self.forwards_alone.map(|alone| [alone.empties]),
			"taken_off": self.taken_off.as_ref().map(|off| json!({
				"by": off.by.to_text(),
				"device": off.device,
				"until": off.until,
				"older": off.older,
				"returned": off.returned,
			})),
			"codes_used": self.codes_used.iter().map(|used| json!({
				"code": used.code,
				"key": used.key.to_text(),
				"at": used.at,
			})).collect::<Vec<_>>(),
		});
		Some(value.to_string())
	}

	/// What [`MailboxNotices::to_record`] wrote, without what does not read.
	pub(crate) fn from_record(text: &str) -> Self {
		let value: Json = serde_json::from_str(text).unwrap_or_default();
		let key = |value: &Json| value.as_str().and_then(KeyId::from_text);
		let text = |value: &Json| value.as_str().map(str::to_owned);
		let taken_off = |off: &Json| {
			Some(TakenOff {
				by: key(&off["by"])?,
				device: text(&off["device"]),
				until: off["until"].as_u64()?,
				older: off["older"].as_bool()?,
				returned: off["returned"].as_bool()?,
			})
		};
		let code_used = |used: &Json| {
			Some(CodeUsed {
				code: text(&used["code"])?,
				key: key(&used["key"])?,
				at: used["at"].as_u64()?,
			})
		};
		let ended = &value["ended"];
		Self {
			ended: ended[0]
				.as_u64()
				.zip(ended[1].as_u64())
				.map(|(ended, destroys)| PlanEnded { ended, destroys }),
			forwards_alone: value["forwards_alone"]
				.as_array()
				.map(|alone| ForwardsAlone {
					empties: alone.first().and_then(Json::as_u64),
				}),
			taken_off: taken_off(&value["taken_off"]),
			codes_used: value["codes_used"]
				.as_array()
				.into_iter()
				.flatten()
				.filter_map(code_used)
				.collect(),
		}
	}
}

/// A mailbox whose plan keeps nothing
/// ([Mailboxes, section 3](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/mailbox.md#3-tokens-and-links)).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ForwardsAlone {
	/// Where the mailbox still holds what came under a plan before, when the relay destroys
	/// it.
	pub empties: Option<u64>,
}

/// An owner device that took this one off a mailbox of its person's: the mailbox takes
/// nothing from it, and gives it what it holds for a while
/// ([Mailboxes, section 5](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/mailbox.md#5-what-a-mailbox-takes-and-keeps)).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TakenOff {
	/// The key of the device that did.
	pub by: KeyId,
	/// The name of that device, if the personal space lists it and it has one.
	pub device: Option<String>,
	/// When the mailbox forgets this device, which can then take nothing from it.
	pub until: u64,
	/// Whether this device was an owner device before that one, so that it may take its place
	/// back.
	pub older: bool,
	/// Whether it did, as the personal space lists it.
	pub returned: bool,
}

/// A recovery code that a device used with a mailbox which the personal space does not list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodeUsed {
	/// The code's short name.
	pub code: String,
	/// The key of the device that used it.
	pub key: KeyId,
	/// When, in milliseconds since 1970.
	pub at: u64,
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
	/// A sync with `mailbox` that failed, as `error` says, before it did anything.
	const fn failed(mailbox: UsedMailbox, error: NodeError) -> Self {
		Self {
			mailbox,
			synced: Err(error),
			upkeep: MailboxUpkeep {
				owner: false,
				owners: false,
				logs: Vec::new(),
				ordered: Vec::new(),
				cancelled: Vec::new(),
				objected: Vec::new(),
				recovery: false,
				failed: None,
			},
			refused: 0,
			deleted: Vec::new(),
			notices: MailboxNotices {
				ended: None,
				forwards_alone: None,
				taken_off: None,
				codes_used: Vec::new(),
			},
			recovery: None,
		}
	}

	/// Records the sync, which `began` then, as the replica kept `kept` changes. One that
	/// cannot be recorded is told as failed, of this mailbox alone: the next syncs with it
	/// again.
	fn record(&mut self, records: &Records, (began, kept): (u64, Result<usize, NodeError>)) {
		if let Err(error) = kept.and_then(|kept| {
			records.record_mailbox_sync(
				self.mailbox.mailbox,
				(began, kept),
				self.counts(),
				(self.recovery.as_deref(), &self.notices),
			)
		}) && self.synced.is_ok()
		{
			self.synced = Err(error);
		}
	}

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

/// Why a mailbox that does not answer may not: a network that blocks UDP may still let the
/// device reach the others through a relay, over HTTPS, so that only its mailboxes fail.
const NO_ANSWER: &str =
	"no answer in time; a mailbox is reached over UDP alone, which this network may block";

/// What a mailbox at `at` answered, in its own words: a relay refuses a device or what it asks
/// with the reason of a peer that does not know it, which says nothing true of a mailbox.
fn of_the_mailbox(at: &Address, error: NodeError) -> NodeError {
	match error {
		NodeError::Sync(SyncError::Ended(Reason::Refused)) => {
			NodeError::MailboxRefused(at.to_string())
		}
		error => error,
	}
}

/// Says hello with the token of `link` to the mailbox at `at`, which opens it or renews its
/// plan.
fn present_link<'t, T: Transport>(
	library: &mut Library,
	connection: &'t mut T,
	(link, at): (&MailboxLink, &Address),
	now: &dyn Fn() -> u64,
) -> Result<MailboxSession<'t, T>, NodeError> {
	let syncing = Syncing::new(library, now);
	MailboxSession::open(connection, &syncing, &link.token).map_err(|error| match error {
		SyncError::Ended(Reason::Refused) => NodeError::MailboxLinkRefused(at.to_string()),
		error => error.into(),
	})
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
	let (sockets, why) = look_up(network, std::slice::from_ref(at), At::Relay);
	if sockets.is_empty() {
		return Err(not_reached(why));
	}
	match network.connect_mailbox(relay, &sockets, ADDRESS_TIMEOUT) {
		Ok(connection) => Ok(connection),
		Err(NetError::Refused) => Err(NetError::Refused.into()),
		Err(NetError::Timeout) => Err(not_reached(NO_ANSWER.to_owned())),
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
	acted.map_err(|error| of_the_mailbox(&mailbox.at, error))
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
	let mut used = library.mailboxes_in_use()?;
	// The person's own last, as what each did is recorded by the mailbox's ID alone: a space of
	// another admin may name one at the relay that it moved from.
	used.sort_by_key(|used| used.own);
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
		if let Some(records) = records {
			with.record(records, (began, kept));
		}
		synced.push(with);
	}
	Ok(synced)
}

/// Syncs once with `mailbox`, as the sync specification's section 8 says: says hello and
/// reads the state; as an owner device, brings the mailbox in step with what the replica is
/// sure of, with `records` of the purges that it ordered; as another replica, objects to the
/// open orders that it does not agree with; and syncs the logs, labelling each blob kept or
/// temporary as the space's record says, or only takes, where the mailbox takes nothing. What
/// it receives is taken as from a replica. After the sync, an owner device brings the rest of
/// the mailbox in step with what the sync brought, over a connection of its own, if there is
/// anything to do; and one that a younger owner device took off, and that the personal space
/// lists still, takes its place back and syncs again.
pub fn sync_with_mailbox(
	library: &mut Library,
	network: &impl MailboxConnector,
	mailbox: UsedMailbox,
	records: Option<&Records>,
	now: &dyn Fn() -> u64,
	rng: &mut impl CryptoRng,
) -> MailboxSyncedWith {
	let mut with = MailboxSyncedWith::failed(mailbox, NodeError::NotFound);
	with.synced = sync_mailbox(library, network, &mut with, records, (now, rng));
	let returned =
		|with: &MailboxSyncedWith| with.notices.taken_off.clone().filter(|off| off.returned);
	if with.synced.is_ok()
		&& let Some(off) = returned(&with)
	{
		// As an owner device again: what the mailbox did not take before, it takes now.
		let again = sync_mailbox(library, network, &mut with, records, (now, rng));
		with.synced = match (
			std::mem::replace(&mut with.synced, Err(NodeError::NotFound)),
			again,
		) {
			(Ok(first), Ok(again)) => Ok(first.with(again)),
			(_, failed) => failed,
		};
		with.notices.taken_off = Some(off);
	}
	with
}

/// A sync of [`sync_with_mailbox`], which notes in `with` what it did besides.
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
	// A sync that broke off may have ended a replica too.
	let settled = library.settle_keys(now(), rng);
	let (synced, state, offered) = result.map_err(|error| of_the_mailbox(&used.at, error))?;
	with.recovery = recovery_keys(&state);
	settled?;
	// What a restore that came brought back, and a wait that the marks changed.
	let _ = library.settle_waiting(now());
	with.deleted.extend(
		library
			.settle_checkouts(&known, now(), rng)
			.unwrap_or_default(),
	);
	// Not once a sync just now brought word that this device was revoked.
	if library.check_not_revoked(library.personal_space()).is_ok() {
		// What fails here, the next sync does.
		let left = (&state, &synced, &offered);
		let mut left = settle_mailbox(library, network, with, left, records, now);
		if with.upkeep.owner {
			let accounted = logs_synced(library, &used, &synced).and_then(|logs| {
				let of = (&*with, &synced, &offered);
				counted::account(library, network, of, &logs, records, (now, rng))
			});
			left = left.and(accounted);
		}
		with.upkeep.failed = left.err().map(|error| error.to_string());
	}
	Ok(synced)
}

/// What a sync with a mailbox leaves to do, once it is done: as an owner device, brings the
/// mailbox in step with what the sync brought, cancels the releases that it does not agree with
/// and orders its own, and finds who used a recovery code; as another replica, objects to such
/// releases; as one that a younger owner device took off, takes the place back.
fn settle_mailbox(
	library: &mut Library,
	network: &impl MailboxConnector,
	with: &mut MailboxSyncedWith,
	(state, synced, offered): (&MailboxState, &MailboxSynced, &Offered),
	records: Option<&Records>,
	now: &dyn Fn() -> u64,
) -> Result<(), NodeError> {
	let used = with.mailbox.clone();
	let logs = logs_synced(library, &used, synced)?;
	let judging = (&used, state, &logs);
	let against = disagreed(library, judging, offered.lacks_some, (records, now()))?;
	if with.upkeep.owner {
		let mut left = None;
		let releases = match records {
			Some(records) => Releases::of(library, judging, (against, offered), (records, now()))?,
			None => Releases::against(against),
		};
		if !After::of(library, &used, state, synced)?.is_empty() || !releases.is_empty(state) {
			let upkeep = &mut with.upkeep;
			with_session(library, network, &used, now, |library, mut session| {
				if session.welcome().owner {
					// As it is now: another device may have changed it since.
					let mut state = session.state()?;
					After::of(library, &used, &state, synced)?.run(
						library,
						(&mut session, &mut state),
						upkeep,
					)?;
					releases.run((&mut session, &state), (&used, records), now(), upkeep)?;
					left = Some(state);
				}
				Ok(session.end()?)
			})?;
		}
		// The personal space now lists a device that recovered the library meanwhile.
		with.notices.codes_used = codes_used(library, left.as_ref().unwrap_or(state))?;
		if let Some(left) = &left {
			with.recovery = recovery_keys(left);
		}
		return Ok(());
	}
	let own = library.own_key_id();
	let against: Vec<u64> = (state.orders.iter())
		.filter(|open| against.iter().any(|(number, _)| *number == open.number))
		.filter(|open| open.due.is_some() && !open.objections.contains(&own))
		.map(|open| open.number)
		.collect();
	if !against.is_empty() {
		let objected = &mut with.upkeep.objected;
		with_session(library, network, &used, now, |_, mut session| {
			for number in against {
				session.object(number)?;
				objected.push(number);
			}
			Ok(session.end()?)
		})?;
	}
	if used.own
		&& let Some(off) = &mut with.notices.taken_off
		&& off.older
	{
		let owners = library.owner_devices()?;
		with_session(library, network, &used, now, |_, mut session| {
			if !session.welcome().owner {
				session.set_owners(owners)?;
			}
			Ok(session.end()?)
		})?;
		with.upkeep.owners = true;
		off.returned = true;
	}
	Ok(())
}

/// The logs that a sync with the mailbox `used` synced and that the records put there still.
fn logs_synced(
	library: &Library,
	used: &UsedMailbox,
	synced: &MailboxSynced,
) -> Result<BTreeSet<SpaceId>, NodeError> {
	let named = logs_there(library, used)?;
	Ok((synced.logs.iter().map(|log| log.space))
		.filter(|log| named.contains(log))
		.collect())
}

/// The logs that the records which the library holds now put in the mailbox `used`: a sync may
/// have brought some, or taken some away.
fn logs_there(library: &Library, used: &UsedMailbox) -> Result<BTreeSet<SpaceId>, NodeError> {
	Ok(library
		.mailboxes_in_use()?
		.into_iter()
		.filter(|now| now.relay == used.relay && now.mailbox == used.mailbox)
		.flat_map(|now| now.logs)
		.collect())
}

/// The IDs of the recovery keys whose codes open the recovery file of a mailbox whose state
/// is `state`: none where its plan keeps nothing. `None` where it does not tell, as to one
/// that is no owner device.
fn recovery_keys(state: &MailboxState) -> Option<Vec<KeyId>> {
	let recovery = state.recovery.as_ref()?;
	Some(if state.storage.is_some() {
		recovery.keys.clone()
	} else {
		Vec::new()
	})
}

/// The codes that devices which the personal space does not list used to become owner devices
/// of a mailbox, as `state` tells, of those that stand.
fn codes_used(library: &Library, state: &MailboxState) -> Result<Vec<CodeUsed>, NodeError> {
	let mut used = Vec::new();
	for join in state.recovery.iter().flat_map(|recovery| &recovery.joins) {
		if let Some(code) = library.standing_code(join.recovery)?
			&& !library.knows_replica(join.key)?
		{
			used.push(CodeUsed {
				code,
				key: join.key,
				at: join.at,
			});
		}
	}
	Ok(used)
}

/// Says hello on `connection`, reads the state, brings the mailbox in step or objects, and
/// syncs; returns what the sync did, the state as this left it before the sync, and what the
/// mailbox holds of the packs that it offered.
fn sync_connected<T: Transport>(
	library: &mut Library,
	connection: &mut T,
	used: &UsedMailbox,
	with: &mut MailboxSyncedWith,
	records: Option<&Records>,
	now: &dyn Fn() -> u64,
) -> Result<(MailboxSynced, MailboxState, Offered), NodeError> {
	let mut session = hello(library, connection, used.mailbox, now)?;
	let owner = session.welcome().owner;
	let mut state = session.state()?;
	with.notices = MailboxNotices::of(library, used, &state)?;
	// Only a mailbox of the user's own, which the personal space names, is kept in step: a
	// relay may answer as to an owner device for any, as one that another admin named. Nor by
	// a device that knows that it was revoked.
	let listed = library.check_not_revoked(library.personal_space()).is_ok();
	with.upkeep.owner = owner && used.own && listed;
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
	// The logs of the spaces that name it, and of their groups: only of these does the relay
	// get anything, or hear what the replica thinks of an order.
	let mut logs: BTreeSet<SpaceId> = used.logs.iter().copied().collect();
	// Any other that it holds and that the mailbox lets it use it only takes, so that it learns
	// there of a space's record that names the mailbox, or of its own listing, before another
	// device tells it: a relay may list a space that nobody put there.
	let taken: Vec<SpaceId> = (session.welcome().logs.iter().copied())
		.filter(|log| held.contains(log) && !logs.contains(log))
		.collect();
	let mut offered = Offered::default();
	offered.counts = session.counts();
	offered.no_wait = state.wait == 0;
	if with.upkeep.owner {
		offered.purges = step::before(
			library,
			&mut session,
			(used, &mut state, &logs),
			(records, now()),
			&mut with.upkeep,
		)?;
	} else {
		object(
			library,
			&mut session,
			(used, &state, &logs),
			with.notices.taken_off.is_some(),
			&mut with.upkeep,
		)?;
		logs.retain(|log| session.welcome().logs.contains(log));
	}
	// With the logs that this put there just now.
	offered.takes.extend(&session.welcome().takes);
	// A mailbox that holds nothing and takes nothing, as one whose plan only forwards: the
	// hello told the relay whom to forward for.
	if state.used == 0 && session.welcome().takes.is_empty() {
		session.end()?;
		let nothing = logs.into_iter().chain(taken).map(|space| SpaceSynced {
			space,
			sent: Counts::default(),
			received: Counts::default(),
		});
		let synced = MailboxSynced {
			mailbox: used.mailbox,
			logs: nothing.collect(),
		};
		return Ok((synced, state, offered));
	}
	let mut kept: BTreeMap<SpaceId, (u64, BTreeSet<Hash>)> = BTreeMap::new();
	for &log in logs.iter().filter(|log| library.holds_space(**log)) {
		let most = used.kept_of(log);
		kept.insert(log, (most, library.packs_of_short_versions(log, most)?));
	}
	if with.upkeep.owner
		&& let Some(records) = records
	{
		offered.packs(library, (used, &kept), records)?;
	}
	// Before the sync, as the replica may write changes while it goes on, or another program on
	// the library; and of no log that it only takes, as the mailbox hears nothing of those.
	if with.upkeep.owner && offered.counts {
		let given = kept.keys().filter(|log| offered.takes.contains(log));
		for &log in given {
			let heads = library.heads_of(log)?;
			offered.heads.insert(log, heads.into_iter().collect());
		}
	}
	let mut keeps = |log: SpaceId, sealed: &Hash, size: u64| {
		(kept.get(&log)).is_some_and(|(most, short)| size <= *most || short.contains(sealed))
	};
	let mut syncing = Syncing::new(library, now);
	syncing.offer_packs(offered.sealed());
	let synced = session.sync(&mut syncing, logs.into_iter().collect(), taken, &mut keeps);
	with.refused += syncing.refused();
	offered.lacks_some = syncing.refused() > 0;
	offered.there = syncing.packs_there();
	// Saves what a sync that failed received.
	drop(syncing);
	let synced = synced?;
	for log in &synced.logs {
		if log.sent.changes > 0 || log.received.changes > 0 {
			offered.heads.remove(&log.space);
		}
	}
	Ok((synced, state, offered))
}

/// The owner device that took this replica off a mailbox of its person's, if `state` says
/// that one did.
fn taken_off(library: &Library, state: &MailboxState) -> Result<Option<TakenOff>, NodeError> {
	let own = library.own_key_id();
	let Some(leaving) = state.leaving.iter().find(|leaving| leaving.key == own) else {
		return Ok(None);
	};
	Ok(Some(TakenOff {
		by: leaving.by,
		device: library.device_with(leaving.by)?,
		until: leaving.until,
		older: leaving.older,
		returned: false,
	}))
}

/// Objects, as a replica that is not an owner device, to each open order on a log that it
/// syncs with the mailbox that it does not agree with, and has not objected to yet; and as
/// one `taken_off` the owner devices, also to those that would destroy a log still in use, or
/// the mailbox, which it would have cancelled.
fn object<T: Transport>(
	library: &Library,
	session: &mut MailboxSession<'_, T>,
	(used, state, logs): (&UsedMailbox, &MailboxState, &BTreeSet<SpaceId>),
	taken_off: bool,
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
		if due.is_none() || objections.contains(&own) {
			continue;
		}
		let objects = match order {
			Order::Close => taken_off,
			Order::RemoveLog { log } => taken_off && used.logs.contains(log),
			_ => {
				order.log().is_some_and(|log| logs.contains(&log))
					&& disagrees(library, order, &mut read)?
			}
		};
		if objects {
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
/// that the mailbox would destroy for good what counts again; or of bad items. A relay takes a
/// purge whatever it names, so the order of one that names what the purge does not build on
/// comes to the replica, which rejected it. NibKeep orders no bad items, and an order of bad
/// items that names a change that no replica holds yet hides it, and what builds on it, until
/// it is destroyed, and is refused for good then, though a replica may get it otherwise. An
/// order of a release is judged after the sync ([`releases::disagreed`]).
fn disagrees(library: &Library, order: &Order, read: &mut Read) -> Result<bool, NodeError> {
	match order {
		Order::Purge { log, change } if library.holds_space(*log) => {
			Ok(library.held_change(*log, *change)?.is_some()
				&& !read.purges(library, *log)?.contains(change))
		}
		Order::BadItems { log, .. } => Ok(library.holds_space(*log)),
		_ => Ok(false),
	}
}

/// How a mailbox stands, as its relay answers a replica.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MailboxStanding {
	/// Whether the replica is an owner device, and which logs it may use.
	pub welcome: Welcome,
	/// The state, as much as the replica may see of it.
	pub state: MailboxState,
	/// Whether the relay tells what the mailbox keeps, so that it may count as a copy: an older
	/// one does not.
	pub counts: bool,
}

/// Reads how a mailbox stands, as its relay answers this replica.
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
) -> Result<MailboxStanding, NodeError> {
	with_session(library, network, mailbox, now, |_, mut session| {
		let standing = MailboxStanding {
			welcome: session.welcome().clone(),
			state: session.state()?,
			counts: session.counts(),
		};
		session.end()?;
		Ok(standing)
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
/// relay was not reached, [`NodeError::MailboxLinkRefused`] if the relay refuses the token, as
/// one that expired, and an error if the record cannot be saved.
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
		let mut session = present_link(library, &mut connection, (link, &record.at), now)?;
		if !session.welcome().owner {
			return Err(NodeError::OwnersOnly("open the mailbox"));
		}
		session.set_owners(owners)?;
		session.end()?;
		Ok(())
	})();
	network.end_mailbox(connection);
	opened.map_err(|error| of_the_mailbox(&record.at, error))?;
	library.name_mailbox(personal, &record, now(), rng)?;
	Ok(record)
}

/// Renews the plan of a mailbox of the person's own with the token that `link` carries, as
/// the relay's operator or a service that sells plans gives it: presents it to the mailbox
/// as an owner device, and reads the mailbox's state then. The relay renews the plan if the
/// plan's issuer signed the token and its serial is higher; a token that it already took
/// changes nothing.
///
/// # Errors
///
/// Returns [`NodeError::WhichMailbox`] if this device uses no mailbox of the person's own
/// that the link names, or uses it at another relay than the one that the token is for, as
/// after a move, [`NodeError::OwnersOnly`] if the mailbox does not answer this
/// replica as an owner device, [`NodeError::NotReached`] if the relay was not reached, and
/// [`NodeError::MailboxLinkRefused`] if the relay refuses the token, as one that expired or of
/// another issuer.
pub fn renew_mailbox(
	library: &mut Library,
	network: &impl MailboxConnector,
	link: &MailboxLink,
	now: &dyn Fn() -> u64,
) -> Result<MailboxState, NodeError> {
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
	if link.token.relay != used.relay {
		return Err(NodeError::WhichMailbox(format!(
			"the link renews your mailbox {} at another relay than {}, where you use it: if the \
			 mailbox moved, ask whoever gave you the link for one for the new relay",
			used.mailbox, used.at
		)));
	}
	let mut connection = network.reach_mailbox(used.relay, &used.at)?;
	let renewed = (|| -> Result<MailboxState, NodeError> {
		let mut session = present_link(library, &mut connection, (link, &used.at), now)?;
		if !session.welcome().owner {
			return Err(NodeError::OwnersOnly("renew the mailbox's plan"));
		}
		let state = session.state()?;
		session.end()?;
		Ok(state)
	})();
	network.end_mailbox(connection);
	renewed.map_err(|error| of_the_mailbox(&used.at, error))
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
	// That sync may have accounted for it there once more; and a space whose record this device
	// may not change names it there still.
	if relay != mailbox.relay {
		library.withdraw_accounts(mailbox, now(), rng)?;
	}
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

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn notices_read_as_they_were_recorded() {
		let key = |n| KeyId::from_bytes([n; 32]);
		assert_eq!(MailboxNotices::default().to_record(), None);
		let ended = MailboxNotices {
			ended: Some(PlanEnded {
				ended: 5,
				destroys: 9,
			}),
			forwards_alone: Some(ForwardsAlone { empties: None }),
			..MailboxNotices::default()
		};
		let told = MailboxNotices {
			forwards_alone: Some(ForwardsAlone { empties: Some(7) }),
			taken_off: Some(TakenOff {
				by: key(1),
				device: Some("my \"desk\"".to_owned()),
				until: 11,
				older: true,
				returned: false,
			}),
			codes_used: vec![CodeUsed {
				code: "B7Q2".to_owned(),
				key: key(2),
				at: 3,
			}],
			..MailboxNotices::default()
		};
		let unnamed = MailboxNotices {
			taken_off: Some(TakenOff {
				by: key(3),
				device: None,
				until: 12,
				older: false,
				returned: true,
			}),
			..MailboxNotices::default()
		};
		for notices in [ended, told, unnamed] {
			let record = notices.to_record().expect("a record");
			assert_eq!(MailboxNotices::from_record(&record), notices);
		}
		for text in ["", "[]", "{\"taken_off\": {\"by\": 5}}"] {
			assert_eq!(MailboxNotices::from_record(text), MailboxNotices::default());
		}
	}
}
