//! Pairing and syncing with the user's other replicas over the home network
//! ([Sync](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/sync.md)): a [`Network`] runs this replica's endpoint, and
//! the functions here run one exchange each over it.

use std::collections::BTreeSet;
use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use nibkeep_base::{EntityId, SpaceId};
use nibkeep_crypto::rand_core::CryptoRng;
use nibkeep_governance::PairingCode;
use nibkeep_keys::NewProtection;
use nibkeep_net::{Connection, NetError, Network, Options, Protocol, is_of_another_device};
use nibkeep_sync::{Counts, Reason, SyncError, Synced};

use crate::library::members::{Acceptor, Invitee, Inviter};
use crate::library::removal::{Removals, Removed};
use crate::library::sync::{AskedFor, Joining, Replica, Sponsor, Syncing};
use crate::library::taking::NewDevice;
use crate::link::{Link, LinkKind};
use crate::role::Records;
use crate::{AskedMailbox, Closed, Library, MemberRole, NodeError};

/// An AI agent that pairing adds a replica of: its name, and the spaces besides the personal
/// one chosen for it.
type AiAgent<'a> = (&'a str, &'a [SpaceId]);

/// How long connecting to a replica found on the network may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

/// How long a replica gives each address that a peer states, when it connects to it there
/// ([sync, section 1](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/sync.md#1-connections)).
pub const ADDRESS_TIMEOUT: Duration = Duration::from_secs(10);

/// How often a lookup of a host looks whether the endpoint was closed meanwhile.
const CLOSED_CHECK: Duration = Duration::from_millis(100);

/// How many hosts' names this program looks up at once. Each takes a thread for as long as the
/// system's resolver does, also after the connection that asked gave up on it, and anyone may
/// state names whose servers never answer.
const MOST_LOOKUPS: usize = 32;

/// How long a sponsor waits for the new replica's first sync, after pairing.
const FIRST_SYNC_TIMEOUT: Duration = Duration::from_mins(2);

/// How long a sponsor waits for the second sync of a new replica that asked for the secrets,
/// which follows the first at once.
const ASKING_SYNC_TIMEOUT: Duration = Duration::from_secs(30);

/// How long pairing with a closed library waits for another program to close it, once a
/// new replica connects: the code may be spent, so it is worth a wait.
const OPEN_WAIT: Duration = Duration::from_secs(10);

/// How many tries a code takes ([Sync](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/sync.md#2-pairing)): the one in
/// which it matches spends it, and so does the last of those that fail before it matches,
/// whatever made them fail. Two pairings at once whose codes share their first two digits
/// may each reach the other's device first, and a person may mistype a code.
pub const CODE_TRIES: usize = 3;

/// How long a new replica that tried every device that announces the first two digits of its
/// code, and failed with each, waits for another before it gives up: one that announces them
/// too may not have been heard yet.
const ANOTHER_SPONSOR: Duration = Duration::from_secs(2);

/// What a device that shows a code is told of each try that failed before the code matched,
/// but the last, which ends the pairing or the invitation with its error instead: why it
/// failed, and how many tries the code has left.
pub type WrongTry<'a> = &'a dyn Fn(&NodeError, usize);

/// How a code that this device shows waits for the device that types it: for up to `timeout`
/// from when it is shown, telling `wrong_try` of each try that fails before it matches.
#[derive(Clone, Copy)]
pub struct Showing<'a> {
	/// How long the code works.
	pub timeout: Duration,
	/// What is told of each try that failed before the code matched, but the last.
	pub wrong_try: WrongTry<'a>,
}

impl Showing<'static> {
	/// A code that works for `timeout`, whose wrong tries nobody is told of.
	#[must_use]
	pub fn new(timeout: Duration) -> Self {
		Self {
			timeout,
			wrong_try: &tell_nobody,
		}
	}
}

impl fmt::Debug for Showing<'_> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Showing")
			.field("timeout", &self.timeout)
			.finish_non_exhaustive()
	}
}

/// Tells nobody of a wrong try.
const fn tell_nobody(_: &NodeError, _: usize) {}

/// How pairing with a closed library waits: as `showing` says, until `stop` is set; whether
/// it gives the secrets to a new replica that asks for them, and what the new device is, a
/// computer or a phone, and which spaces it gets, as the person chose.
#[derive(Clone, Copy, Debug)]
pub struct Waiting<'a> {
	/// How long the code works, and what is told of its wrong tries.
	pub showing: Showing<'a>,
	/// Set, it stops waiting.
	pub stop: &'a AtomicBool,
	/// Whether it gives the secrets, which the closed library keeps.
	pub give_secrets: bool,
	/// What the new device is, and which spaces it gets.
	pub device: &'a NewDevice,
}

/// Why a try at a code failed.
enum TryFailed {
	/// Before the code matched: the code takes another try, unless this was its last.
	Unmatched(NodeError),
	/// Once it matched, or for a reason that ends the wait, such as the code's expiry: it is
	/// spent.
	Spent(NodeError),
}

impl From<NodeError> for TryFailed {
	fn from(error: NodeError) -> Self {
		Self::Spent(error)
	}
}

/// Takes the tries at a code that this device shows, as `showing` says: each calls `attempt`
/// with the time left, until one succeeds, the code is spent, or [`CODE_TRIES`] failed before
/// it matched.
fn take_tries<T>(
	showing: Showing<'_>,
	mut attempt: impl FnMut(Duration) -> Result<T, TryFailed>,
) -> Result<T, NodeError> {
	let deadline = Instant::now() + showing.timeout;
	let mut left = CODE_TRIES;
	loop {
		match attempt(deadline.saturating_duration_since(Instant::now())) {
			Ok(done) => return Ok(done),
			Err(TryFailed::Unmatched(error)) if left > 1 => {
				left -= 1;
				(showing.wrong_try)(&error, left);
			}
			Err(TryFailed::Unmatched(error) | TryFailed::Spent(error)) => return Err(error),
		}
	}
}

/// How long a device that announces a code's first two digits may take to prove that it has
/// the code, which it does by itself. What a person decides comes after. It may have to open its
/// library first, and to wait for another device that tries the code and says nothing.
const PROOF_TIMEOUT: Duration = Duration::from_secs(25);

/// How long a device that types a code may take to say who it is, once the device that shows
/// the code proved that it has it: it does so by itself.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

const _: () = assert!(PROOF_TIMEOUT.as_secs() > OPEN_WAIT.as_secs() + REQUEST_TIMEOUT.as_secs());

/// Calls `attempt` with the devices that announce `announcement` on the network, one after
/// the other and in an order drawn by chance, as the device that typed a code, until one
/// succeeds or its code is spent: two pairings at once whose codes share their first two
/// digits announce the same. It waits up to `timeout` for the first, and
/// [`ANOTHER_SPONSOR`] for each after one failed. A device that answered that it is busy has
/// matched another's code, which it spent, so it is not tried again.
///
/// Anyone on the network can announce the digits from any number of endpoints, and each that
/// is tried guesses the code once. So it gives up after [`CODE_TRIES`] whose code was
/// another, as the device that shows a code does; and once `timeout` is over it begins no
/// further try, so that those that only stall end too.
///
/// # Errors
///
/// Returns [`NodeError::NoSponsor`] if none was found, the error of the attempt that spent
/// the code, and otherwise the error of the attempts that failed: that the code did not
/// match, if one said so, as it is the one a person can act on.
fn try_each<T, R: CryptoRng>(
	network: &Network,
	announcement: &str,
	timeout: Duration,
	rng: &mut R,
	mut attempt: impl FnMut([u8; 32], &mut R) -> Result<T, TryFailed>,
) -> Result<T, NodeError> {
	let deadline = Instant::now() + timeout;
	let mut tried = BTreeSet::new();
	let mut wrong_codes = 0;
	let mut failed: Option<NodeError> = None;
	loop {
		let left = deadline.saturating_duration_since(Instant::now());
		let wait = match failed {
			Some(error) if left.is_zero() => return Err(error),
			Some(_) => left.min(ANOTHER_SPONSOR),
			None => left,
		};
		let Ok(devices) = network.find_announcing(announcement, &tried, wait) else {
			return Err(failed.unwrap_or(NodeError::NoSponsor));
		};
		let device = by_chance(&devices, rng);
		match attempt(device, rng) {
			Ok(done) => return Ok(done),
			Err(TryFailed::Spent(error)) => return Err(error),
			Err(TryFailed::Unmatched(error)) => {
				tried.insert(device);
				if error.is_wrong_code() {
					wrong_codes += 1;
					if wrong_codes == CODE_TRIES {
						return Err(error);
					}
				}
				failed = Some(match failed {
					Some(wrong) if wrong.is_wrong_code() => wrong,
					_ => error,
				});
			}
		}
	}
}

/// One of `devices`, which are not empty, drawn by chance: they choose their endpoints' IDs,
/// so the order of those would let one come first.
fn by_chance(devices: &[[u8; 32]], rng: &mut impl CryptoRng) -> [u8; 32] {
	if let [only] = devices {
		return *only;
	}
	let count = u64::try_from(devices.len()).unwrap_or(u64::MAX);
	let index = usize::try_from(rng.next_u64() % count).unwrap_or_default();
	devices[index]
}

/// Where a device that types a code finds the device that shows it.
#[derive(Clone, Copy)]
enum Finding<'a> {
	/// On the network, by the announcement of the code's first two digits, waiting up to
	/// this long for the first.
	Announced(Duration),
	/// At a link's endpoint, at its entries, and no other.
	Link(&'a Link),
}

/// Calls `attempt` with the device that shows a code, as [`try_each`] does: with each that
/// announces `announcement`, or with the link's endpoint alone.
fn try_found<T, R: CryptoRng>(
	network: &Network,
	announcement: &str,
	finding: Finding<'_>,
	rng: &mut R,
	mut attempt: impl FnMut([u8; 32], &mut R) -> Result<T, TryFailed>,
) -> Result<T, NodeError> {
	match finding {
		Finding::Announced(timeout) => try_each(network, announcement, timeout, rng, attempt),
		Finding::Link(link) => attempt(link.endpoint, rng)
			.map_err(|(TryFailed::Unmatched(error) | TryFailed::Spent(error))| error),
	}
}

/// Connects with `protocol` to `device`, which shows a code: where it was found on the
/// network, or at a link's entries.
fn connect_found(
	network: &Network,
	device: [u8; 32],
	finding: Finding<'_>,
	protocol: Protocol,
) -> Result<Connection, NodeError> {
	match finding {
		Finding::Announced(_) => Ok(network.connect(device, protocol, CONNECT_TIMEOUT)?),
		Finding::Link(link) => {
			connect_by(network, device, &link.addresses, protocol).map_err(|error| match error {
				NodeError::NotReached { addresses, why } => link_not_reached(network, link)
					.unwrap_or(NodeError::LinkNotReached { addresses, why }),
				error => error,
			})
		}
	}
}

/// How long a device that did not reach a link's endpoint asks the link's relay whether it
/// refuses the device.
const ASK_RELAY: Duration = Duration::from_secs(5);

/// Why the endpoint of `link` was not reached, if that is as its relay does not forward for
/// this device: a connection through such a relay ends as if the other device were away.
fn link_not_reached(network: &Network, link: &Link) -> Option<NodeError> {
	let relay = link.addresses.relay.as_ref()?.to_string();
	let reason = network.relay_refusal(&relay, ASK_RELAY)?;
	Some(NodeError::RelayRefused { relay, reason })
}

/// Checks that a link given to join is of the kind `wanted`.
fn check_link(link: &Link, wanted: LinkKind) -> Result<(), NodeError> {
	if link.kind == wanted {
		Ok(())
	} else {
		Err(NodeError::OtherLink { link: link.kind })
	}
}

/// How often pairing with a closed library checks whether to stop waiting.
const STOP_CHECK: Duration = Duration::from_millis(250);

impl Library {
	/// Starts this replica's endpoint, as `options` say, with the relay that the replica
	/// states as its home relay, if it states one.
	///
	/// # Errors
	///
	/// Returns an error if networking cannot start.
	pub fn network(&self, options: Options) -> Result<Network, NodeError> {
		let network = start_network(&self.endpoint_secret(), options)?;
		self.follow_relay(&network)?;
		Ok(network)
	}

	/// Has `network` keep a connection to the relay that this replica states, as its home
	/// relay, or to none if it states none: as it starts, and once a change of its statement
	/// comes in. A relay that the network does not take is passed over, as an entry of
	/// another form is, and the replica is reached at its addresses alone. Returns whether
	/// the relay changed.
	///
	/// # Errors
	///
	/// Returns an error if the personal space cannot be read.
	pub fn follow_relay(&self, network: &Network) -> Result<bool, NodeError> {
		let relay = self.own_addresses()?.relay.map(|relay| relay.to_string());
		let before = network.relay();
		if before == relay {
			return Ok(false);
		}
		if network.set_relay(relay.as_deref()).is_err() {
			network.set_relay(None)?;
		}
		Ok(network.relay() != before)
	}
}

/// Starts the endpoint whose key has this secret.
pub(crate) fn start_network(
	secret: &nibkeep_crypto::Key,
	options: Options,
) -> Result<Network, NodeError> {
	Ok(Network::start(secret.expose_bytes(), options)?)
}

/// A replica that pairing added.
#[derive(Debug)]
pub struct Paired {
	/// The new replica.
	pub replica: EntityId,
	/// The name of its device.
	pub device: String,
	/// The name of its app, or of the AI agent whose replica it is.
	pub app: String,
	/// Whether it is an AI agent's replica.
	pub ai_agent: bool,
	/// What it asked for besides the library: the secrets, and whether it was given them.
	pub asked_for: AskedFor,
	/// Its first sync, which it starts right after pairing.
	pub synced: Synced,
}

/// Pairs a new replica, as the sponsor: announces the code's first two digits on the
/// network, waits as `showing` says for a replica to pair with the code, records it once it
/// says it made its library, and answers its first sync. `network` must take connections.
/// The code takes [`CODE_TRIES`] tries: the one in which it matches spends it, and so does
/// the last of those that fail before it matches; `showing` is told of the others. If the
/// first sync fails, the new replica's records are deleted again, as the new replica
/// removes its library: the pairing failed. Changes are made at the time `now` gives when
/// they are made.
///
/// # Errors
///
/// Returns [`NodeError::PairingExpired`] if no replica paired in time, the error of the
/// last try if each failed before the code matched, such as [`NodeError::Sync`] with
/// [`SyncError::WrongCode`] if one typed another code, [`NodeError::PairingFailed`] if the
/// first sync failed, and other errors if the network or the library fails.
pub fn pair(
	library: &mut Library,
	network: &Network,
	code: &PairingCode,
	showing: Showing<'_>,
	now: &dyn Fn() -> u64,
	rng: &mut impl CryptoRng,
) -> Result<Paired, NodeError> {
	pair_device(
		library,
		network,
		code,
		(&NewDevice::computer(), false),
		showing,
		now,
		rng,
	)
}

/// Pairs a new device of the person's, as [`pair`] does, as they chose: a computer, which
/// gets every space of this device's, or the spaces chosen, and takes those given to it
/// later; or a phone, which gets the personal space alone, or the spaces chosen, and asks
/// before it takes a space given to it later
/// ([technical design](https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#1310-devices-that-choose-their-spaces)).
/// With `give_secrets`, it gives the new device the secrets, as [`pair_giving_secrets`]
/// does.
///
/// # Errors
///
/// Returns the errors of [`pair`]; and, before the code is shown,
/// [`NodeError::SecretsLocked`] if the secrets are to be given and are not unlocked, and
/// [`NodeError::NoSpace`] or [`NodeError::NotListed`] for a space chosen that this device
/// does not hold, or is not listed in.
pub fn pair_device(
	library: &mut Library,
	network: &Network,
	code: &PairingCode,
	(device, give_secrets): (&NewDevice, bool),
	showing: Showing<'_>,
	now: &dyn Fn() -> u64,
	rng: &mut impl CryptoRng,
) -> Result<Paired, NodeError> {
	if give_secrets && !library.secrets_unlocked(library.personal_space()) {
		return Err(NodeError::SecretsLocked);
	}
	library.check_new_device(device)?;
	pair_as(
		library,
		network,
		(code, Pairing::Device(device), give_secrets),
		showing,
		now,
		rng,
	)
}

/// Pairs a new replica of an AI agent named `name`, as [`pair`] pairs one of the user's:
/// the change that lists its key marks it as an AI agent's, for good, and it is named after
/// the AI agent ([technical design](https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#14-ai-agents)).
///
/// # Errors
///
/// Returns the errors of [`pair`], and [`NodeError::AiAgentMayNot`] if this replica is an
/// AI agent's itself.
pub fn pair_ai_agent(
	library: &mut Library,
	network: &Network,
	code: &PairingCode,
	name: &str,
	showing: Showing<'_>,
	now: &dyn Fn() -> u64,
	rng: &mut impl CryptoRng,
) -> Result<Paired, NodeError> {
	pair_ai_agent_in(library, network, code, (name, &[]), showing, now, rng)
}

/// Pairs a new replica of an AI agent as [`pair_ai_agent`] does, and lists it in `spaces`
/// too, besides the personal one, as the person chose ([technical design: sharing]): its key
/// signs its listing in each as it joins, and it takes each from the personal space, which
/// gives it their first keys. A shared space must allow AI agents, which an admin's replica
/// says, if it does not yet, once the AI agent's replica has joined. The AI agent's replica gets no other space; it is paired anew
/// to change them.
///
/// [technical design: sharing]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#13-sharing
///
/// # Errors
///
/// Returns the errors of [`pair_ai_agent`]; and, before the code is shown,
/// [`NodeError::NeverShared`] for a space without members, [`NodeError::NotListed`] for one
/// this replica is not listed in, and [`NodeError::AiAgentsNotAllowed`] for one that allows
/// no AI agents, where this replica's member is no admin.
pub fn pair_ai_agent_in(
	library: &mut Library,
	network: &Network,
	code: &PairingCode,
	(name, spaces): (&str, &[SpaceId]),
	showing: Showing<'_>,
	now: &dyn Fn() -> u64,
	rng: &mut impl CryptoRng,
) -> Result<Paired, NodeError> {
	pair_as(
		library,
		network,
		(code, Pairing::AiAgent((name, spaces)), false),
		showing,
		now,
		rng,
	)
}

/// Pairs a new replica as [`pair`] does, and gives it the secrets, if it asks for them: the
/// person chose to, and they are unlocked.
///
/// # Errors
///
/// Returns the errors of [`pair`], and [`NodeError::SecretsLocked`] if the secrets are not
/// unlocked, before the code is shown.
pub fn pair_giving_secrets(
	library: &mut Library,
	network: &Network,
	code: &PairingCode,
	showing: Showing<'_>,
	now: &dyn Fn() -> u64,
	rng: &mut impl CryptoRng,
) -> Result<Paired, NodeError> {
	pair_device(
		library,
		network,
		code,
		(&NewDevice::computer(), true),
		showing,
		now,
		rng,
	)
}

/// Whom pairing adds: a device of the person's, as they chose, or an AI agent's replica,
/// with its name and the spaces chosen for it.
#[derive(Clone, Copy)]
enum Pairing<'a> {
	Device(&'a NewDevice),
	AiAgent(AiAgent<'a>),
}

fn pair_as(
	library: &mut Library,
	network: &Network,
	(code, pairing, give_secrets): (&PairingCode, Pairing<'_>, bool),
	showing: Showing<'_>,
	now: &dyn Fn() -> u64,
	rng: &mut impl CryptoRng,
) -> Result<Paired, NodeError> {
	library.check_not_ai_agent("add devices")?;
	if let Pairing::AiAgent((name, spaces)) = pairing {
		if name.trim().is_empty() {
			return Err(NodeError::EmptyName);
		}
		// Before the code is shown: each space chosen can list the AI agent.
		library.check_ai_spaces(spaces)?;
	}
	network.announce(Some(&code.announcement()))?;
	let paired = take_tries(showing, |left| {
		let connection = accept_pairing(network, left, None)?;
		let pairing = (code, pairing, give_secrets);
		sponsor_connected(library, network, connection, pairing, now, rng)
	});
	network.announce(None)?;
	paired
}

/// Pairs a new replica as [`pair`] does, with the library closed while it waits for one, so
/// that other programs, and the app itself, can use the library in between: it is opened
/// once a new replica connects to pair, waiting a little for another program to close it,
/// and closed again after a try that failed before the code matched. It stops waiting, as
/// if the time were up, once `stop` is set, and gives the secrets as [`pair_giving_secrets`]
/// does if `waiting` says so. The caller checks first that this replica may add devices,
/// with [`Library::check_not_ai_agent`], before it shows the code.
///
/// # Errors
///
/// Returns the errors of [`pair`]; [`NodeError::SecretsLocked`] if the secrets are to be
/// given, and `closed` kept none, before the code is shown; and [`NodeError::Store`] with
/// [`StoreError::InUse`] if another program kept the library open after a new replica
/// connected.
///
/// [`StoreError::InUse`]: nibkeep_store::StoreError::InUse
pub fn pair_closed(
	closed: &Closed,
	network: &Network,
	code: &PairingCode,
	waiting: &Waiting<'_>,
	now: &dyn Fn() -> u64,
	rng: &mut impl CryptoRng,
) -> Result<Paired, NodeError> {
	if waiting.give_secrets && !closed.secrets_kept() {
		return Err(NodeError::SecretsLocked);
	}
	network.announce(Some(&code.announcement()))?;
	let paired = take_tries(waiting.showing, |left| {
		let connection = accept_pairing(network, left, Some(waiting.stop))?;
		let mut library = retry_in_use(OPEN_WAIT, || closed.open())?;
		library.check_new_device(waiting.device)?;
		let pairing = (code, Pairing::Device(waiting.device), waiting.give_secrets);
		sponsor_connected(&mut library, network, connection, pairing, now, rng)
	});
	network.announce(None)?;
	paired
}

/// Calls `open`, which opens a library, again while another program has the library open,
/// for up to `wait`: [`NodeError::in_use`] says so.
///
/// # Errors
///
/// Returns the error of the last call.
pub fn retry_in_use<T>(
	wait: Duration,
	mut open: impl FnMut() -> Result<T, NodeError>,
) -> Result<T, NodeError> {
	let deadline = Instant::now() + wait;
	loop {
		match open() {
			Err(error) if error.in_use() && Instant::now() < deadline => {
				std::thread::sleep(Duration::from_millis(50));
			}
			opened => return opened,
		}
	}
}

/// Waits up to `timeout` for a new replica to connect to pair, or until `stop` is set;
/// other connections are refused meanwhile.
fn accept_pairing(
	network: &Network,
	timeout: Duration,
	stop: Option<&AtomicBool>,
) -> Result<Connection, NodeError> {
	accept_first(network, Protocol::Pair, timeout, stop)?.ok_or(NodeError::PairingExpired)
}

/// Waits up to `timeout` for a connection of `protocol`, or until `stop` is set; other
/// connections are refused meanwhile. `None` if none came.
fn accept_first(
	network: &Network,
	protocol: Protocol,
	timeout: Duration,
	stop: Option<&AtomicBool>,
) -> Result<Option<Connection>, NodeError> {
	let deadline = Instant::now() + timeout;
	loop {
		let until = match stop {
			Some(_) => deadline.min(Instant::now() + STOP_CHECK),
			None => deadline,
		};
		let wanted = accept_until(network, until, |connection| {
			connection.protocol() == protocol
		})?;
		if let Some(connection) = wanted {
			return Ok(Some(connection));
		}
		if Instant::now() >= deadline || stop.is_some_and(|stop| stop.load(Ordering::Relaxed)) {
			return Ok(None);
		}
	}
}

/// Pairs the new replica that connected, and answers its first sync.
fn sponsor_connected(
	library: &mut Library,
	network: &Network,
	mut connection: Connection,
	(code, pairing, give_secrets): (&PairingCode, Pairing<'_>, bool),
	now: &dyn Fn() -> u64,
	rng: &mut impl CryptoRng,
) -> Result<Paired, TryFailed> {
	let joiner = connection.peer();
	// Its first message came with it.
	connection.answer_within(REQUEST_TIMEOUT);
	let ai_agent = match pairing {
		Pairing::AiAgent(chosen) => Some(chosen),
		Pairing::Device(_) => None,
	};
	let mut sponsor = match pairing {
		Pairing::AiAgent(chosen) => Sponsor::ai_agent_in(library, chosen, now),
		Pairing::Device(device) if give_secrets => Sponsor::new(library, now)
			.giving_secrets()
			.for_device(device.clone()),
		Pairing::Device(device) => Sponsor::new(library, now).for_device(device.clone()),
	};
	let sponsored = nibkeep_sync::sponsor(&mut connection, &mut sponsor, code, rng);
	let (asked_for, matched) = (sponsor.asked_for(), sponsor.matched());
	connection.close();
	let sponsored = sponsored.map_err(|error| {
		if matched {
			TryFailed::Spent(error.into())
		} else {
			TryFailed::Unmatched(error.into())
		}
	})?;
	// The new replica syncs next, from the endpoint it paired from.
	let deadline = Instant::now() + FIRST_SYNC_TIMEOUT;
	let synced = match accept_until(network, deadline, |connection| {
		connection.protocol() == Protocol::Sync && connection.peer() == joiner
	}) {
		Ok(Some(mut connection)) => {
			let synced = nibkeep_sync::respond(&mut connection, &mut Syncing::new(library, now));
			connection.close();
			synced.map_err(NodeError::from)
		}
		Ok(None) => Err(NodeError::Network(NetError::Timeout)),
		Err(error) => Err(error),
	};
	match synced {
		Ok(synced) => {
			// The pairing is done. If settling the keys fails, the next sync tries again.
			let _ = library.settle_keys(now(), rng);
			// A new replica that asks for the secrets says so itself after its first sync, and
			// syncs once more; if it does not, the next sync tells.
			if sponsored.request.secrets.is_some() {
				let deadline = Instant::now() + ASKING_SYNC_TIMEOUT;
				if let Ok(Some(mut connection)) = accept_until(network, deadline, |connection| {
					connection.protocol() == Protocol::Sync && connection.peer() == joiner
				}) {
					let _ = nibkeep_sync::respond(&mut connection, &mut Syncing::new(library, now));
					connection.close();
					let _ = library.settle_keys(now(), rng);
				}
			}
			Ok(Paired {
				replica: sponsored.grant.replica,
				device: sponsored.request.device,
				app: ai_agent.map_or(sponsored.request.app, |(name, _)| name.to_owned()),
				ai_agent: ai_agent.is_some(),
				asked_for,
				synced,
			})
		}
		Err(error) => {
			library.forget_replica(&sponsored.grant, &sponsored.request.signing, now(), rng)?;
			Err(NodeError::PairingFailed(Box::new(error)).into())
		}
	}
}

/// Takes connections until one that `wanted` wants arrives, or `deadline` passes. The
/// others are refused.
fn accept_until(
	network: &Network,
	deadline: Instant,
	wanted: impl Fn(&Connection) -> bool,
) -> Result<Option<Connection>, NodeError> {
	loop {
		let left = deadline.saturating_duration_since(Instant::now());
		if left.is_zero() {
			return Ok(None);
		}
		let Some(connection) = network.accept(Some(left))? else {
			return Ok(None);
		};
		if wanted(&connection) {
			return Ok(Some(connection));
		}
		// Without waiting for the other side, so that many keep none from the one wanted.
		connection.end_with(&nibkeep_sync::end_message(Reason::Busy));
	}
}

/// A library made by pairing with a sponsor, and its first sync.
pub struct Joined {
	/// The new library.
	pub library: Library,
	/// Its first sync.
	pub synced: Synced,
	/// How many blobs and changes its first sync refused, as the disk would have had less than 1 GiB
	/// free.
	pub refused: usize,
}

/// Makes a library in a directory that holds none by pairing a new replica with the
/// replica that shows `code` on the network, and syncs with it: it tries each that announces
/// the code's first two digits in turn, waiting up to `timeout` to find the first.
/// `network` is the new replica's, started with [`Joining::network`]. The keys are protected
/// as `protection` says. If the first sync fails, the library is removed again, as the
/// sponsor deletes the new replica's records: the pairing failed.
///
/// # Errors
///
/// Returns [`NodeError::NoSponsor`] if no replica announces the code in time,
/// [`NodeError::Sync`] with [`SyncError::WrongCode`] if the code matched with none,
/// [`NodeError::PairingFailed`] if the first sync failed, and other errors if the network
/// or the files fail.
#[expect(
	clippy::too_many_arguments,
	reason = "one exchange, with what it needs"
)]
pub fn join(
	directory: &Path,
	joining: Joining,
	network: &Network,
	code: &PairingCode,
	protection: &NewProtection<'_>,
	timeout: Duration,
	now: &dyn Fn() -> u64,
	rng: &mut impl CryptoRng,
) -> Result<Joined, NodeError> {
	join_found(
		directory,
		joining,
		(network, Finding::Announced(timeout)),
		code,
		protection,
		now,
		rng,
	)
}

/// Makes a library by pairing as [`join`] does, with the replica that shows `code` and
/// `link` beside it, away from its network
/// ([sync, section 2](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/sync.md#2-pairing)):
/// it connects to the link's endpoint at the link's entries, as to a peer's addresses, and
/// to no other endpoint; and its first sync connects there too.
///
/// # Errors
///
/// Returns [`NodeError::OtherLink`] for a link to invite to a space,
/// [`NodeError::LinkNotReached`] if the link's endpoint was not reached at its entries,
/// [`NodeError::RelayRefused`] if that is as the link's relay refuses this device, and
/// the other errors of [`join`].
pub fn join_by_link(
	directory: &Path,
	joining: Joining,
	network: &Network,
	(code, link): (&PairingCode, &Link),
	protection: &NewProtection<'_>,
	now: &dyn Fn() -> u64,
	rng: &mut impl CryptoRng,
) -> Result<Joined, NodeError> {
	check_link(link, LinkKind::Pair)?;
	present_guest(network, link);
	join_found(
		directory,
		joining,
		(network, Finding::Link(link)),
		code,
		protection,
		now,
		rng,
	)
}

/// Makes a library by pairing with the replica that shows `code`, found as `finding` says.
fn join_found(
	directory: &Path,
	joining: Joining,
	(network, finding): (&Network, Finding<'_>),
	code: &PairingCode,
	protection: &NewProtection<'_>,
	now: &dyn Fn() -> u64,
	rng: &mut impl CryptoRng,
) -> Result<Joined, NodeError> {
	// Before the code is spent. Copies of replicas made elsewhere stay, and the new one
	// goes beside them.
	match Library::replica_folder(directory) {
		Err(NodeError::NoLibrary | NodeError::Copied) => {}
		_ => return Err(NodeError::Exists),
	}
	joining.check_secrets_protection(protection)?;
	let mut joining = joining;
	joining.seal_secrets(rng)?;
	let asks_for_secrets = joining.asks_for_secrets();
	let request = joining.request();
	let announcement = code.announcement();
	let (sponsor, mut connection, grant) =
		try_found(network, &announcement, finding, rng, |sponsor, rng| {
			let mut connection = connect_found(network, sponsor, finding, Protocol::Pair)
				.map_err(TryFailed::Unmatched)?;
			connection.answer_within(PROOF_TIMEOUT);
			match nibkeep_sync::join(&mut connection, &request, code, rng) {
				Ok(grant) => Ok((sponsor, connection, grant)),
				Err(error) => {
					// So that what this side said reaches the other.
					connection.close();
					Err(TryFailed::Unmatched(error.into()))
				}
			}
		})?;
	let mut library = match joining.make(directory, &grant, protection, rng) {
		Ok(library) => library,
		Err(error) => {
			let _ = nibkeep_sync::refuse(&mut connection, Reason::Failed);
			connection.close();
			return Err(error);
		}
	};
	// Its key signs its listing in the personal space, and an AI agent's in the spaces
	// chosen for it.
	let listings = library.pairing_listings(&grant);
	let synced = nibkeep_sync::joined(&mut connection, grant.clone(), listings)
		.map_err(NodeError::from)
		.and_then(|_| {
			connection.close();
			let mut connection = connect_found(network, sponsor, finding, Protocol::Sync)?;
			let mut syncing = Syncing::new(&mut library, now).trusting(&grant.sponsor);
			let synced = nibkeep_sync::initiate(&mut connection, &mut syncing);
			let refused = syncing.refused();
			// Saves what a sync that failed received.
			drop(syncing);
			connection.close();
			Ok((synced?, refused))
		});
	match synced {
		Ok((synced, refused)) => {
			// The pairing is done. Only its own key says that it asks for the secrets, and
			// with which key: it says so first, takes what was given, and syncs once more,
			// so that the sponsor knows. If it cannot say so, its compartment, which holds
			// nothing, is removed the next time its secrets are unlocked, and it asks anew.
			if asks_for_secrets {
				let _ = library.ask_as_joined(&grant.sponsor, now(), rng);
			}
			// If settling the keys fails, the next sync tries again. It takes the spaces
			// given to it as it paired, then says, as the person chose there, whether it
			// takes those given to it later; if it cannot say so, it takes them.
			let _ = library.settle_keys(now(), rng);
			let _ = library.take_paired_spaces(now(), rng);
			if grant.asks_first {
				let _ = library.set_takes_new_spaces(false, now(), rng);
			}
			if asks_for_secrets
				&& let Ok(mut connection) = connect_found(network, sponsor, finding, Protocol::Sync)
			{
				let _ =
					nibkeep_sync::initiate(&mut connection, &mut Syncing::new(&mut library, now));
				connection.close();
				let _ = library.settle_keys(now(), rng);
			}
			Ok(Joined {
				library,
				synced,
				refused,
			})
		}
		Err(error) => {
			library.remove_unsynced();
			Err(NodeError::PairingFailed(Box::new(error)))
		}
	}
}

/// What says whether to add the one who asks to join a space.
type Confirm<'a> = &'a mut dyn FnMut(&Invitee) -> bool;

/// What an invitation is to: a shared space, the role it gives, and the person in the space
/// whom it names the new user, which the user agrees to after joining
/// ([`Library::link_member`]).
#[derive(Clone, Copy, Debug)]
pub struct Invitation {
	/// The space.
	pub space: SpaceId,
	/// The role it gives: viewer, editor or admin.
	pub role: MemberRole,
	/// The person in the space whom it names the new user, if any.
	pub person: Option<EntityId>,
}

/// A member that an invitation added.
#[derive(Debug)]
pub struct Invited {
	/// The member's new record in the space.
	pub member: EntityId,
	/// The user's name, as their library has it.
	pub user_name: String,
	/// The name of the device that joined.
	pub device: String,
	/// Its first sync of the space, which it starts right after the invitation.
	pub synced: Synced,
}

/// A space that this library joined by an invitation, and its first sync.
#[derive(Debug)]
pub struct JoinedSpace {
	/// The space.
	pub space: SpaceId,
	/// Its name, as the admin's device has it.
	pub name: String,
	/// The user's member record there.
	pub member: EntityId,
	/// The role it gave.
	pub role: MemberRole,
	/// The person in the space whom the admin names the user, by ID and name, if any: the
	/// link holds once the user agrees, with [`Library::link_member`].
	pub person: Option<(EntityId, String)>,
	/// The first sync of the space, with the admin's replica.
	pub synced: Synced,
	/// How many blobs and changes its first sync refused, as the disk would have had less
	/// than 1 GiB free.
	pub refused: usize,
}

/// Invites a user to a shared space, as a replica of an admin of it: announces the code's
/// first two digits on the network, waits as `showing` says for a replica to join with the
/// code, shows `confirm` who asks, and, once it says yes, adds them as a member with the
/// role given, lists the replica that joined, and answers its first sync of the space.
/// `network` must take connections. The code takes tries as in [`pair`]. If the first sync
/// fails, the joiner removes the space while the member stays, and a new invitation of the
/// same device makes it that member again; a device listed already comes back so too.
/// Changes are made at the time `now` gives when they are made.
///
/// # Errors
///
/// Returns [`NodeError::NeverShared`] for the personal space, [`NodeError::AdminsOnly`]
/// if this replica's member is no admin, [`NodeError::NoRole`] for the role none,
/// before the code is shown; [`NodeError::InvitationExpired`] if nobody joined in time, the
/// error of the last try if each failed before the code matched, such as
/// [`NodeError::Sync`] with [`SyncError::WrongCode`] if one typed another code,
/// [`NodeError::Declined`] if `confirm` said no, [`NodeError::Sync`] with
/// [`SyncError::Ended`] and [`Reason::HoldsSpace`] if the joiner holds the space already,
/// [`NodeError::InvitationFailed`] if the first sync failed, and other errors if the
/// network or the library fails.
///
/// [`Reason::HoldsSpace`]: nibkeep_sync::Reason::HoldsSpace
#[expect(
	clippy::too_many_arguments,
	reason = "one exchange, with what it needs"
)]
pub fn invite(
	library: &mut Library,
	network: &Network,
	invitation: &Invitation,
	code: &PairingCode,
	confirm: Confirm<'_>,
	showing: Showing<'_>,
	now: &dyn Fn() -> u64,
	rng: &mut impl CryptoRng,
) -> Result<Invited, NodeError> {
	if invitation.role == MemberRole::None {
		return Err(NodeError::NoRole);
	}
	library.check_admin(invitation.space, "invite")?;
	if let Some(person) = invitation.person {
		library.check_person(invitation.space, person)?;
	}
	network.announce(Some(&code.invitation_announcement()))?;
	let invited = take_tries(showing, |left| {
		let connection = accept_first(network, Protocol::Invite, left, None)?
			.ok_or(NodeError::InvitationExpired)?;
		invite_connected(
			library,
			network,
			connection,
			(invitation, code, &mut *confirm),
			now,
			rng,
		)
	});
	network.announce(None)?;
	invited
}

/// Invites a user to a shared space, as [`invite`] does, as a replica of an admin of it whose
/// library is closed: it checks the role before the code is shown, waits as `showing` says,
/// until `stop` is set, without the library open, so that other programs use it meanwhile,
/// and opens it once a replica connects, closing it again after a try that failed before the
/// code matched.
///
/// # Errors
///
/// Returns the errors of [`invite`], [`NodeError::InvitationExpired`] also once `stop` is
/// set, and [`NodeError::Store`] with [`StoreError::InUse`] if another program kept
/// the library to itself after a replica connected.
///
/// [`StoreError::InUse`]: nibkeep_store::StoreError::InUse
#[expect(
	clippy::too_many_arguments,
	reason = "one exchange, with what it needs"
)]
pub fn invite_closed(
	closed: &Closed,
	network: &Network,
	invitation: &Invitation,
	code: &PairingCode,
	confirm: Confirm<'_>,
	(showing, stop): (Showing<'_>, &AtomicBool),
	now: &dyn Fn() -> u64,
	rng: &mut impl CryptoRng,
) -> Result<Invited, NodeError> {
	if invitation.role == MemberRole::None {
		return Err(NodeError::NoRole);
	}
	{
		let library = retry_in_use(OPEN_WAIT, || closed.open())?;
		library.check_admin(invitation.space, "invite")?;
		if let Some(person) = invitation.person {
			library.check_person(invitation.space, person)?;
		}
	}
	network.announce(Some(&code.invitation_announcement()))?;
	let invited = take_tries(showing, |left| {
		let connection = accept_first(network, Protocol::Invite, left, Some(stop))?
			.ok_or(NodeError::InvitationExpired)?;
		let mut library = retry_in_use(OPEN_WAIT, || closed.open())?;
		invite_connected(
			&mut library,
			network,
			connection,
			(invitation, code, &mut *confirm),
			now,
			rng,
		)
	});
	network.announce(None)?;
	invited
}

/// Invites the joiner that connected, and answers its first sync.
fn invite_connected(
	library: &mut Library,
	network: &Network,
	mut connection: Connection,
	(invitation, code, confirm): (&Invitation, &PairingCode, Confirm<'_>),
	now: &dyn Fn() -> u64,
	rng: &mut impl CryptoRng,
) -> Result<Invited, TryFailed> {
	let joiner = connection.peer();
	// Its first message came with it.
	connection.answer_within(REQUEST_TIMEOUT);
	let mut admin = Inviter::new(library, invitation, confirm, now);
	let invited = nibkeep_sync::invite(&mut connection, &mut admin, code, rng);
	let matched = admin.matched();
	connection.close();
	let invited = invited.map_err(|error| match error {
		SyncError::Declined => TryFailed::Spent(NodeError::Declined),
		error if matched => TryFailed::Spent(error.into()),
		error => TryFailed::Unmatched(error.into()),
	})?;
	// The joiner syncs the space next, from the endpoint it joined from.
	let started = now();
	let deadline = Instant::now() + FIRST_SYNC_TIMEOUT;
	let synced = match accept_until(network, deadline, |connection| {
		connection.protocol() == Protocol::Sync && connection.peer() == joiner
	}) {
		Ok(Some(mut connection)) => {
			let synced = nibkeep_sync::respond(&mut connection, &mut Syncing::new(library, now));
			connection.close();
			synced.map_err(NodeError::from)
		}
		Ok(None) => Err(NodeError::Network(NetError::Timeout)),
		Err(error) => Err(error),
	};
	match synced {
		Ok(synced) => {
			// The invitation is done. If settling the keys fails, the next sync tries again.
			let _ = library.settle_keys(now(), rng);
			let _ = library.settle_moves(&synced, started, now(), rng);
			Ok(Invited {
				member: invited.offer.member,
				user_name: invited.request.user_name,
				device: invited.request.device,
				synced,
			})
		}
		// The member stays, so that both sides agree whichever saw the sync fail: a joiner
		// that removed the space comes back as that member when invited again.
		Err(error) => Err(NodeError::InvitationFailed(Box::new(error)).into()),
	}
}

/// Joins a shared space by the invitation of the replica that shows `code` on the network,
/// and syncs the space with it: it tries each that announces the code's first two digits in
/// turn, waiting up to `timeout` to find the first. `network` is this replica's. If the
/// first sync fails, the space is removed again, and a new invitation makes this replica the
/// same member. The user's other replicas get the space through the personal space, after
/// their next syncs with this one.
///
/// # Errors
///
/// Returns [`NodeError::NoSponsor`] if no replica announces the code in time,
/// [`NodeError::Sync`] with [`SyncError::WrongCode`] if the code matched with none,
/// [`NodeError::HoldsSpace`] if this library holds the space already, [`NodeError::Sync`]
/// with [`SyncError::Ended`] and [`Reason::Declined`] if the person who invites declined,
/// [`NodeError::InvitationFailed`] if the first sync failed, and other errors if the
/// network or the files fail.
///
/// [`Reason::Declined`]: nibkeep_sync::Reason::Declined
pub fn join_space(
	library: &mut Library,
	network: &Network,
	code: &PairingCode,
	timeout: Duration,
	now: &dyn Fn() -> u64,
	rng: &mut impl CryptoRng,
) -> Result<JoinedSpace, NodeError> {
	join_space_found(
		library,
		(network, Finding::Announced(timeout)),
		code,
		now,
		rng,
	)
}

/// Joins a shared space as [`join_space`] does, invited by the replica that shows `code` and
/// `link` beside it, away from its network
/// ([sync, section 7](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/sync.md#7-invitations)):
/// it connects to the link's endpoint at the link's entries, and to no other endpoint; and
/// its first sync of the space connects there too.
///
/// # Errors
///
/// Returns [`NodeError::OtherLink`] for a link to pair a device,
/// [`NodeError::LinkNotReached`] if the link's endpoint was not reached at its entries,
/// [`NodeError::RelayRefused`] if that is as the link's relay refuses this device, and
/// the other errors of [`join_space`].
pub fn join_space_by_link(
	library: &mut Library,
	network: &Network,
	(code, link): (&PairingCode, &Link),
	now: &dyn Fn() -> u64,
	rng: &mut impl CryptoRng,
) -> Result<JoinedSpace, NodeError> {
	check_link(link, LinkKind::Invite)?;
	present_guest(network, link);
	join_space_found(library, (network, Finding::Link(link)), code, now, rng)
}

/// Presents the link's guest pass, if it carries one, to the relay's mailbox endpoint, so
/// that the relay forwards for this endpoint: one that it refuses, or that does not reach
/// it, leaves the connection to try the relay all the same, as one that forwards for all
/// needs no pass.
fn present_guest(network: &Network, link: &Link) {
	if let Some(guest) = &link.guest {
		let _ = crate::present_guest_pass(network, guest);
	}
}

/// Joins a shared space, invited by the replica that shows `code`, found as `finding` says.
fn join_space_found(
	library: &mut Library,
	(network, finding): (&Network, Finding<'_>),
	code: &PairingCode,
	now: &dyn Fn() -> u64,
	rng: &mut impl CryptoRng,
) -> Result<JoinedSpace, NodeError> {
	library.check_not_ai_agent("join spaces")?;
	library.check_not_revoked(library.personal_space())?;
	let request = library.invitation_request()?;
	let announcement = code.invitation_announcement();
	let (admin, invitation, back) =
		try_found(network, &announcement, finding, rng, |admin, rng| {
			let mut connection = connect_found(network, admin, finding, Protocol::Invite)
				.map_err(TryFailed::Unmatched)?;
			connection.answer_within(PROOF_TIMEOUT);
			let mut acceptor = Acceptor::new(library);
			let accepted =
				nibkeep_sync::accept(&mut connection, &request, &mut acceptor, code, rng);
			let (held, taken, back) = (acceptor.held, acceptor.taken, acceptor.back);
			let matched = acceptor.matched;
			// So that what this side said reaches the other.
			connection.close();
			match accepted {
				Ok(invitation) => Ok((admin, invitation, back)),
				Err(SyncError::HoldsSpace) => Err(TryFailed::Spent(held.map_or(
					NodeError::Sync(SyncError::HoldsSpace),
					NodeError::HoldsSpace,
				))),
				// The admin's device took the code, and the person declined.
				Err(error @ SyncError::Ended(Reason::Declined)) => {
					Err(TryFailed::Spent(error.into()))
				}
				Err(error) => {
					if let Some(space) = taken {
						library.remove_space(space, rng);
					}
					// What this side refused, it says itself.
					let error = match error {
						SyncError::Holder(inner) => match inner.downcast::<NodeError>() {
							Ok(refused) => *refused,
							Err(inner) => NodeError::Sync(SyncError::Holder(inner)),
						},
						error => error.into(),
					};
					Err(if matched {
						TryFailed::Spent(error)
					} else {
						TryFailed::Unmatched(error)
					})
				}
			}
		})?;
	let space = invitation.offer.space;
	let started = now();
	let synced =
		connect_found(network, admin, finding, Protocol::Sync).and_then(|mut connection| {
			let mut syncing = Syncing::new(library, now).trusting(&invitation.grant.admin);
			let synced = nibkeep_sync::initiate(&mut connection, &mut syncing);
			let refused = syncing.refused();
			// Saves what a sync that failed received.
			drop(syncing);
			connection.close();
			Ok((synced?, refused))
		});
	match synced {
		Ok((synced, refused)) => {
			// The invitation is done. The user's devices that take new spaces get it, and
			// the others ask for it; if settling the keys fails, the next sync tries again.
			let _ = library.settle_keys(now(), rng);
			let _ = library.give_new_space(space, &[], now(), rng);
			let _ = library.settle_space_names(now(), rng);
			library.end_bursts();
			let _ = library.settle_moves(&synced, started, now(), rng);
			Ok(JoinedSpace {
				space,
				name: invitation.offer.space_name,
				member: invitation.offer.member,
				role: MemberRole::from_text(&invitation.offer.role).unwrap_or(MemberRole::Viewer),
				person: invitation.offer.person,
				synced,
				refused,
			})
		}
		Err(error) => {
			// A replica that came back keeps the space it held, as it was.
			if back.is_none() {
				library.remove_space(space, rng);
			}
			Err(NodeError::InvitationFailed(Box::new(error)))
		}
	}
}

/// A sync with one of the user's other replicas.
#[derive(Debug)]
pub struct SyncedWith {
	/// The replica.
	pub replica: Replica,
	/// What the sync did, or why it failed; [`NodeError::NotFound`] if the replica was not
	/// found on the network.
	pub synced: Result<Synced, NodeError>,
	/// How many blobs and changes it refused, as the disk would have had less than 1 GiB free.
	pub refused: usize,
	/// The copies of checkouts on this device that it deleted, as it brought purges of
	/// their content.
	pub deleted: Vec<PathBuf>,
}

/// Syncs once with each of the user's other replicas that it finds on the network within
/// `timeout`, one after the other. `network` need not take connections. What is received
/// is checked against the time `now` gives when it arrives.
///
/// # Errors
///
/// Returns [`NodeError::NoOtherReplicas`] if the library has no other replica to sync
/// with, and an error if the library cannot be read or written; a sync that fails is in
/// its result.
pub fn sync_with_others(
	library: &mut Library,
	network: &Network,
	timeout: Duration,
	now: &dyn Fn() -> u64,
	rng: &mut impl CryptoRng,
) -> Result<Vec<SyncedWith>, NodeError> {
	library.record_own_endpoint(now(), rng)?;
	let peers = library.peers()?;
	if peers.is_empty() {
		return Err(NodeError::NoOtherReplicas);
	}
	let endpoints = peers.iter().filter_map(|peer| peer.endpoint).collect();
	let found = network.find(&endpoints, timeout);
	Ok(sync_with_found(library, network, peers, &found, now, rng))
}

/// Syncs once with each of `peers` whose endpoint is among those `found` on the network,
/// one after the other, as [`sync_with_others`] does once it found them: so that a program
/// can look for the others with the library closed, with [`Library::peers`] and
/// [`Network::find`]. A peer that was not found it connects to at the addresses that it
/// states, if any ([`connect_at_addresses`]). A peer that was not found and states none is
/// in the result as [`NodeError::NotFound`]; one that was not reached there either, as
/// [`NodeError::NotReached`].
pub fn sync_with_found(
	library: &mut Library,
	network: &Network,
	peers: Vec<Replica>,
	found: &BTreeSet<[u8; 32]>,
	now: &dyn Fn() -> u64,
	rng: &mut impl CryptoRng,
) -> Vec<SyncedWith> {
	peers
		.into_iter()
		.map(|replica| sync_one(library, network, replica, found, (now, rng), None))
		.collect()
}

/// Connects to the endpoint `peer` for a sync at the addresses it states, and through its
/// relay: looks up the addresses' hosts at once, for up to [`ADDRESS_TIMEOUT`], then connects
/// to it at all the addresses it got and through the relay at once, for up to
/// [`ADDRESS_TIMEOUT`] more. TLS proves the endpoint, so an address or a relay where another
/// answers does not reach it.
///
/// # Errors
///
/// Returns [`NodeError::NotReached`] if it does not connect, with why, and
/// [`NodeError::Network`] with [`NetError::Refused`] if the peer refused.
pub fn connect_at_addresses(
	network: &Network,
	peer: [u8; 32],
	addresses: &crate::Addresses,
) -> Result<Connection, NodeError> {
	connect_by(network, peer, addresses, Protocol::Sync)
}

/// Connects to the endpoint `peer` with `protocol` at `addresses` and through their relay,
/// as [`connect_at_addresses`] does.
pub(crate) fn connect_by(
	network: &Network,
	peer: [u8; 32],
	addresses: &crate::Addresses,
	protocol: Protocol,
) -> Result<Connection, NodeError> {
	let not_reached = |why: String| NodeError::NotReached {
		addresses: addresses
			.entries()
			.iter()
			.map(ToString::to_string)
			.collect::<Vec<_>>()
			.join(", "),
		why,
	};
	let (sockets, why) = look_up(network, &addresses.direct, At::Peer);
	let relay = addresses.relay.as_ref().map(ToString::to_string);
	if sockets.is_empty() && relay.is_none() {
		return Err(not_reached(why));
	}
	match network.connect_through(peer, &sockets, relay.as_deref(), protocol, ADDRESS_TIMEOUT) {
		Ok(connection) => Ok(connection),
		Err(NetError::Refused) => Err(NetError::Refused.into()),
		Err(error @ (NetError::Older | NetError::Newer | NetError::Unsupported)) => {
			Err(error.into())
		}
		Err(NetError::Timeout) => Err(not_reached("no answer in time".to_owned())),
		Err(error) => Err(not_reached(error.to_string())),
	}
}

/// Whose addresses are looked up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum At {
	/// A peer's, as it or a link states them.
	Peer,
	/// A relay's, for its mailboxes.
	Relay,
}

impl At {
	/// Whether this device connects to `ip`, which `address` gave: to one that may be another
	/// device's, on a home network, a VPN or the Internet, as whoever states an address may
	/// state any. A relay's server that runs a replica too may find its own name at this very
	/// computer, as the system's list of hosts has it there. A build with debug assertions
	/// connects to this computer too, as tests do.
	fn connects(self, address: &crate::Address, ip: IpAddr) -> bool {
		is_of_another_device(ip)
			|| (ip.to_canonical().is_loopback()
				&& (LOOPBACK || (self == Self::Relay && address.ip().is_none())))
	}
}

/// Whether devices state addresses of this computer for one another, as they do in tests.
const LOOPBACK: bool = cfg!(debug_assertions) && !cfg!(test);

/// How many lookups are under way, of at most [`MOST_LOOKUPS`].
struct Lookups(AtomicUsize);

/// The lookups of this program.
static LOOKUPS: Lookups = Lookups(AtomicUsize::new(0));

/// A lookup under way.
struct Lookup(&'static Lookups);

impl Lookups {
	/// Begins one, if there is a place.
	fn begin(&'static self) -> Option<Lookup> {
		self.0
			.try_update(Ordering::SeqCst, Ordering::SeqCst, |count| {
				(count < MOST_LOOKUPS).then_some(count + 1)
			})
			.ok()
			.map(|_| Lookup(self))
	}
}

impl Drop for Lookup {
	fn drop(&mut self) {
		self.0.0.fetch_sub(1, Ordering::SeqCst);
	}
}

/// The addresses that the entries' hosts give, but those that lead to no other device
/// ([`At::connects`]), each name looked up on a thread of its own, as the system's resolver
/// may take long, for up to [`ADDRESS_TIMEOUT`] in all; and why the last entry that gave none
/// failed. It gives none, at once, when `network` is closed, as a holder of the sync role does
/// that lets go.
pub(crate) fn look_up(
	network: &Network,
	addresses: &[crate::Address],
	at: At,
) -> (Vec<SocketAddr>, String) {
	look_up_until(
		(addresses, at),
		(&LOOKUPS, crate::Address::resolve),
		&|| network.is_closed(),
	)
}

/// How the socket addresses of an address's host are found, as [`crate::Address::resolve`]
/// finds them.
type Resolve = fn(&crate::Address) -> std::io::Result<Vec<SocketAddr>>;

/// Looks the addresses up with `resolve`, as [`look_up`] does, where `lookups` have a place for
/// each name, until `closed` says so.
fn look_up_until(
	(addresses, at): (&[crate::Address], At),
	(lookups, resolve): (&'static Lookups, Resolve),
	closed: &dyn Fn() -> bool,
) -> (Vec<SocketAddr>, String) {
	let ended = || (Vec::new(), "this device ended the sync".to_owned());
	if closed() {
		return ended();
	}
	let (send, receive) = mpsc::channel();
	let mut resolved: Vec<Option<std::io::Result<Vec<SocketAddr>>>> =
		addresses.iter().map(|_| None).collect();
	for (n, address) in addresses.iter().enumerate() {
		if address.ip().is_some() {
			resolved[n] = Some(resolve(address));
			continue;
		}
		let Some(lookup) = lookups.begin() else {
			resolved[n] = Some(Err(std::io::Error::other(
				"too many names are being looked up",
			)));
			continue;
		};
		let (send, address) = (send.clone(), address.clone());
		std::thread::spawn(move || {
			let result = resolve(&address);
			drop(lookup);
			let _ = send.send((n, result));
		});
	}
	drop(send);
	let until = Instant::now() + ADDRESS_TIMEOUT;
	while let Some(left) = until.checked_duration_since(Instant::now()) {
		match receive.recv_timeout(left.min(CLOSED_CHECK)) {
			Ok((n, result)) => resolved[n] = Some(result),
			Err(mpsc::RecvTimeoutError::Timeout) if closed() => return ended(),
			Err(mpsc::RecvTimeoutError::Timeout) => {}
			Err(mpsc::RecvTimeoutError::Disconnected) => break,
		}
	}
	let mut sockets: Vec<SocketAddr> = Vec::new();
	let mut why = "no address".to_owned();
	for (address, result) in addresses.iter().zip(resolved) {
		match result {
			Some(Ok(found)) if found.is_empty() => why = format!("{address} has no address"),
			Some(Ok(found)) => {
				for socket in found {
					if !at.connects(address, socket.ip()) {
						why = format!("{address} leads to no other device");
					} else if !sockets.contains(&socket) {
						sockets.push(socket);
					}
				}
			}
			Some(Err(error)) => why = format!("{address}: {error}"),
			None => why = format!("{address}: its name was not looked up in time"),
		}
	}
	(sockets, why)
}

/// Syncs once with `replica`, if its endpoint is among those `found`, or else at the
/// addresses that it states, putting to it the challenges that `removals` has for it, if a
/// pass is given.
fn sync_one(
	library: &mut Library,
	network: &Network,
	replica: Replica,
	found: &BTreeSet<[u8; 32]>,
	(now, rng): (&dyn Fn() -> u64, &mut impl CryptoRng),
	removals: Option<&mut Removals>,
) -> SyncedWith {
	let Some(endpoint) = replica.endpoint else {
		return SyncedWith {
			replica,
			synced: Err(NodeError::NotFound),
			refused: 0,
			deleted: Vec::new(),
		};
	};
	let started = now();
	let connected = connect_replica(network, (&replica, endpoint), found, Protocol::Sync);
	let mut refused = 0;
	let mut deleted = Vec::new();
	let result = connected.and_then(|mut connection| {
		// What the checkouts held before, to tell whether purges that arrive leave
		// their copies unchanged.
		let known = library.checkout_contents().unwrap_or_default();
		let mut syncing = Syncing::new(library, now);
		if let Some(removals) = removals {
			syncing = syncing.proving(removals);
		}
		// The blobs move apart, through blob/1, which goes on from where a transfer stopped.
		let synced = nibkeep_sync::initiate_apart(&mut connection, &mut syncing);
		refused = syncing.refused();
		// Saves what a sync that failed received.
		drop(syncing);
		connection.close();
		// A sync that broke off may have ended a replica too.
		let settled = library.settle_keys(now(), rng);
		let mut synced = synced?;
		settled?;
		// The files that the sync left apart move now, so that what follows finds them; if
		// that fails, what came is settled all the same.
		let moved = if synced.blobs_follow {
			move_blobs(
				library,
				network,
				(&replica, endpoint, found),
				&mut synced,
				now,
			)
		} else {
			Ok(0)
		};
		// What a restore that came brought back, and a wait that the marks changed.
		let _ = library.settle_waiting(now());
		// The sync is done; a later one settles what this one could not.
		deleted = library
			.settle_checkouts(&known, now(), rng)
			.unwrap_or_default();
		// What moves left behind, now that another device holds what moved.
		deleted.extend(
			library
				.settle_moves(&synced, started, now(), rng)
				.unwrap_or_default(),
		);
		refused += moved?;
		Ok(synced)
	});
	SyncedWith {
		replica,
		synced: result,
		refused,
		deleted,
	}
}

/// Connects to `replica`, whose endpoint is `endpoint`, with `protocol`: on the network if
/// its endpoint is among those `found` there, or else at the addresses that it states.
fn connect_replica(
	network: &Network,
	(replica, endpoint): (&Replica, [u8; 32]),
	found: &BTreeSet<[u8; 32]>,
	protocol: Protocol,
) -> Result<Connection, NodeError> {
	if found.contains(&endpoint) {
		network
			.connect(endpoint, protocol, CONNECT_TIMEOUT)
			.map_err(NodeError::from)
	} else if replica.addresses.is_empty() {
		Err(NodeError::NotFound)
	} else {
		connect_by(network, endpoint, &replica.addresses, protocol)
	}
}

/// Moves the sealed blobs that `synced`, a sync with `replica` that left them apart, left,
/// through `nibkeep/blob/1`, and adds what moved to `synced` ([Sync: blobs apart]). First, it
/// deletes the parts of blobs that are of no more use. Returns how many blobs it refused, as
/// the disk would have had less than 1 GiB free.
///
/// [Sync: blobs apart]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/sync.md#3-syncing
///
/// # Errors
///
/// Returns an error if the connection fails or the other side breaks the protocol, or the
/// library cannot be read or written. What came is kept, the parts of blobs included.
fn move_blobs(
	library: &mut Library,
	network: &Network,
	(replica, endpoint, found): (&Replica, [u8; 32], &BTreeSet<[u8; 32]>),
	synced: &mut Synced,
	now: &dyn Fn() -> u64,
) -> Result<usize, NodeError> {
	let _ = library.drop_stale_parts(now());
	let mut connection = connect_replica(network, (replica, endpoint), found, Protocol::Blob)?;
	let mut syncing = Syncing::new(library, now);
	let moved = nibkeep_sync::initiate_blobs(&mut connection, &mut syncing, synced);
	connection.close();
	let refused = syncing.refused();
	// Saves what came, also of an exchange that failed.
	drop(syncing);
	add_moved(synced, moved?);
	Ok(refused)
}

/// Adds to `synced`, a sync that left the blobs apart, what moved after it.
fn add_moved(synced: &mut Synced, moved: Synced) {
	for space in moved.spaces {
		match synced
			.spaces
			.iter_mut()
			.find(|synced| synced.space == space.space)
		{
			Some(synced) => {
				add_counts(&mut synced.sent, &space.sent);
				add_counts(&mut synced.received, &space.received);
			}
			None => synced.spaces.push(space),
		}
	}
	synced.left.clear();
	synced.blobs_follow = false;
}

/// Adds what `more` counts to `counts`.
fn add_counts(counts: &mut Counts, more: &Counts) {
	counts.changes += more.changes;
	counts.keys += more.keys;
	counts.blobs += more.blobs;
	counts.blob_bytes += more.blob_bytes;
}

/// A pass of removals, and the syncs that it ran for proofs.
#[derive(Debug)]
pub struct RemovalPass {
	/// What it removed, and what waits.
	pub removed: Removed,
	/// The syncs with the replicas asked to prove their copies.
	pub synced: Vec<SyncedWith>,
	/// The mailboxes asked to prove their copies, as they were to stand for some, each with
	/// why it could not be asked, if so.
	pub mailboxes: Vec<AskedMailbox>,
	/// How many thumbnails made twice it purged, those this replica made of contents that
	/// show another ([`Library::purge_thumbnails_made_twice`]).
	pub thumbnails: usize,
	/// How many parts of what purges destroyed went for good, as their wait ended
	/// ([`Library::destroy_due`]).
	pub destroyed: usize,
}

/// Removes, a little at a time, the copies that this replica no longer keeps, once other
/// disks have proven theirs ([technical design: the planner]): plans a pass
/// ([`Library::plan_removals`]) among the replicas whose endpoints were `found` on the
/// network and those that state addresses, syncs with each that is to prove its copies, one
/// after the other, on the network or at its addresses, putting the challenges to it, and
/// removes the copies whose proofs came in time ([`Library::remove_proven`]), marked in
/// `records` while they go, and of two copies of one content that it holds the larger, which it
/// reads until `stop` says to stop. A mailbox of the person's is asked for proofs last, of the
/// copies that the replicas asked leave it to stand for. Then it purges the thumbnails that it
/// made twice ([`Library::purge_thumbnails_made_twice`]). A replica not found whose endpoint is
/// among those `unreached` at their addresses at the last try is not connected to, and proves
/// nothing in this pass. First, it destroys what purges destroyed whose wait has ended
/// ([`Library::destroy_due`]).
///
/// [technical design: the planner]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#99-the-planner
///
/// # Errors
///
/// Returns an error if the library cannot be read, the records cannot be written, or a copy
/// cannot be removed; a sync that fails is in the result, and the copies it was to prove
/// stay.
pub fn remove_unkept(
	library: &mut Library,
	network: &Network,
	records: &Records,
	(found, unreached): (&BTreeSet<[u8; 32]>, &BTreeSet<[u8; 32]>),
	(now, stop): (&dyn Fn() -> u64, &dyn Fn() -> bool),
	rng: &mut impl CryptoRng,
) -> Result<RemovalPass, NodeError> {
	// What purges destroyed goes for good once the wait for it ends, network or not.
	let destroyed = library.destroy_due(now());
	let mut removals = library.plan_removals(records, found, now(), rng)?;
	let mut synced = Vec::new();
	// One not found that was not reached at its addresses at the last try is left to the
	// holder's syncs, which try there again, so that a device away and off does not hold
	// every pass up.
	let left = |replica: &Replica| {
		replica
			.endpoint
			.is_some_and(|endpoint| !found.contains(&endpoint) && unreached.contains(&endpoint))
	};
	for replica in removals.provers().to_vec() {
		if left(&replica) {
			continue;
		}
		synced.push(sync_one(
			library,
			network,
			replica,
			found,
			(now, rng),
			Some(&mut removals),
		));
	}
	let (mut removed, mailboxes) =
		crate::remove_with_mailboxes(library, network, (removals, records), (now, stop), rng)?;
	// A purge that fails waits for the next pass, and what the pass did stands.
	let thumbnails = library
		.purge_thumbnails_made_twice(now(), rng)
		.unwrap_or_else(|error| {
			removed.failed.push(error.to_string());
			0
		});
	let destroyed = destroyed.unwrap_or_else(|error| {
		removed.failed.push(error.to_string());
		0
	});
	Ok(RemovalPass {
		removed,
		synced,
		mailboxes,
		thumbnails,
		destroyed,
	})
}

/// A sync that another replica started.
#[derive(Debug)]
pub struct Answered {
	/// The other replica's endpoint ID.
	pub endpoint: [u8; 32],
	/// The other replica, as the library lists it after the sync, if it does.
	pub replica: Option<Replica>,
	/// What the sync did, or why it failed.
	pub synced: Result<Synced, NodeError>,
	/// How many blobs and changes it refused, as the disk would have had less than 1 GiB free.
	pub refused: usize,
	/// The copies of checkouts on this device that it deleted, as it brought purges of
	/// their content.
	pub deleted: Vec<PathBuf>,
}

/// Waits up to `timeout`, or for as long as it takes, for another replica to sync, and
/// answers it, on a `network` that takes connections: the library is opened for the sync
/// and closed after it, so that other programs can use it in between. A replica that
/// connects while another program has the library open is told to try again later. After a
/// sync, the keys of the spaces are settled, as [`Library::settle_keys`] says, and then the
/// checkouts, as [`Library::settle_checkouts`] says. A sync that left its blobs to
/// `nibkeep/blob/1` is followed by their exchange, which is answered too, and adds to what
/// the sync did. `None` if none came in time.
///
/// # Errors
///
/// Returns an error if the network fails; a sync that fails is in its result.
pub fn answer(
	closed: &Closed,
	network: &Network,
	timeout: Option<Duration>,
	now: &dyn Fn() -> u64,
	rng: &mut impl CryptoRng,
) -> Result<Option<Answered>, NodeError> {
	let Some(connection) = network.accept(timeout)? else {
		return Ok(None);
	};
	let mut answered = answer_connection(Some(closed), connection, now, rng);
	if answered
		.synced
		.as_ref()
		.is_ok_and(|synced| synced.blobs_follow)
	{
		answer_blobs_after(closed, network, &mut answered, now, rng);
	}
	Ok(Some(answered))
}

/// How long a replica that answers one sync waits for the exchange of blobs that the sync
/// said follows it.
const BLOBS_FOLLOW_WAIT: Duration = Duration::from_secs(30);

/// Answers the exchange of blobs through `nibkeep/blob/1` that follows `answered`, a sync
/// that left them apart, from the same replica, if it comes within [`BLOBS_FOLLOW_WAIT`], and
/// adds what moved to it. Another connection meanwhile is told to try again later. If none
/// can be taken, the sync stands as it was.
fn answer_blobs_after(
	closed: &Closed,
	network: &Network,
	answered: &mut Answered,
	now: &dyn Fn() -> u64,
	rng: &mut impl CryptoRng,
) {
	let until = Instant::now() + BLOBS_FOLLOW_WAIT;
	while let Some(left) = until.checked_duration_since(Instant::now()) {
		let Ok(Some(connection)) = network.accept(Some(left)) else {
			return;
		};
		if connection.peer() != answered.endpoint {
			connection.end_with(&nibkeep_sync::end_message(Reason::Busy));
			continue;
		}
		let blobs = answer_connection(Some(closed), connection, now, rng);
		answered.refused += blobs.refused;
		answered.deleted.extend(blobs.deleted);
		match (blobs.synced, &mut answered.synced) {
			(Ok(moved), Ok(synced)) => add_moved(synced, moved),
			(Err(error), synced) => *synced = Err(error),
			(Ok(_), Err(_)) => {}
		}
		return;
	}
}

/// Answers a connection that another replica opened, as [`answer`] does once it accepted
/// one: so that a program can wait for connections without holding its library, and answer
/// each with the library it holds then. Without a library, as when it is locked, the other
/// replica is told to try again later.
pub fn answer_connection(
	closed: Option<&Closed>,
	mut connection: Connection,
	now: &dyn Fn() -> u64,
	rng: &mut impl CryptoRng,
) -> Answered {
	let endpoint = connection.peer();
	let Some(closed) = closed else {
		let _ = nibkeep_sync::refuse(&mut connection, Reason::Busy);
		connection.close();
		return Answered {
			endpoint,
			replica: None,
			synced: Err(NodeError::Locked),
			refused: 0,
			deleted: Vec::new(),
		};
	};
	if !matches!(connection.protocol(), Protocol::Sync | Protocol::Blob) {
		let _ = nibkeep_sync::refuse(&mut connection, Reason::Busy);
		connection.close();
		return Answered {
			endpoint,
			replica: None,
			synced: Err(NodeError::Sync(SyncError::NotAReplica)),
			refused: 0,
			deleted: Vec::new(),
		};
	}
	let mut library = match closed.open() {
		Ok(library) => library,
		Err(error) => {
			let reason = if error.in_use() {
				Reason::Busy
			} else {
				Reason::Failed
			};
			let _ = nibkeep_sync::refuse(&mut connection, reason);
			connection.close();
			return Answered {
				endpoint,
				replica: None,
				synced: Err(error),
				refused: 0,
				deleted: Vec::new(),
			};
		}
	};
	if connection.protocol() == Protocol::Blob {
		return answer_blobs(&mut library, connection, now, rng);
	}
	// What the checkouts held before, to tell whether purges that arrive leave their copies
	// unchanged.
	let known = library.checkout_contents().unwrap_or_default();
	let started = now();
	let mut syncing = Syncing::new(&mut library, now);
	let synced = nibkeep_sync::respond(&mut connection, &mut syncing);
	let refused = syncing.refused();
	// Saves what a sync that failed received.
	drop(syncing);
	connection.close();
	let mut deleted = Vec::new();
	// A sync that broke off may have ended a replica too.
	let settled = library.settle_keys(now(), rng);
	let synced = synced.map_err(NodeError::from).and_then(|synced| {
		settled?;
		// What a restore that came brought back, and a wait that the marks changed.
		let _ = library.settle_waiting(now());
		// The sync is done; a later one settles what this one could not.
		deleted = library
			.settle_checkouts(&known, now(), rng)
			.unwrap_or_default();
		// What moves left behind, now that another device holds what moved.
		deleted.extend(
			library
				.settle_moves(&synced, started, now(), rng)
				.unwrap_or_default(),
		);
		Ok(synced)
	});
	let replica = replica_of(&library, endpoint);
	drop(library);
	Answered {
		endpoint,
		replica,
		synced,
		refused,
		deleted,
	}
}

/// The replica whose endpoint is `endpoint`: the user's own, or another member's, as a
/// shared space lists it.
fn replica_of(library: &Library, endpoint: [u8; 32]) -> Option<Replica> {
	library
		.replicas()
		.unwrap_or_default()
		.into_iter()
		.chain(library.other_members_replicas())
		.find(|replica| replica.endpoint == Some(endpoint))
}

/// Answers a connection of `nibkeep/blob/1` that another replica opened, after a sync of its
/// that left the blobs apart, as [`answer_connection`] does a sync; first, deletes the parts
/// of blobs that are of no more use. Then settles what waited for the files that came, and
/// the checkouts, as after a sync.
fn answer_blobs(
	library: &mut Library,
	mut connection: Connection,
	now: &dyn Fn() -> u64,
	rng: &mut impl CryptoRng,
) -> Answered {
	let endpoint = connection.peer();
	let _ = library.drop_stale_parts(now());
	let known = library.checkout_contents().unwrap_or_default();
	let mut syncing = Syncing::new(library, now);
	let synced = nibkeep_sync::respond_blobs(&mut connection, &mut syncing);
	let refused = syncing.refused();
	// Saves what came, also of an exchange that failed.
	drop(syncing);
	connection.close();
	let _ = library.settle_waiting(now());
	let deleted = library
		.settle_checkouts(&known, now(), rng)
		.unwrap_or_default();
	Answered {
		endpoint,
		replica: replica_of(library, endpoint),
		synced: synced.map_err(NodeError::from),
		refused,
		deleted,
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A resolver that takes longer than a test waits.
	fn slow(_: &crate::Address) -> std::io::Result<Vec<SocketAddr>> {
		std::thread::sleep(ADDRESS_TIMEOUT);
		Err(std::io::ErrorKind::TimedOut.into())
	}

	#[test]
	fn a_lookup_ends_once_the_endpoint_is_closed() {
		let addresses = ["nas.example.org:53300".parse().expect("an address")];
		let started = Instant::now();
		// Closed already, then while the lookup is under way.
		let (sockets, _) = look_up_until((&addresses, At::Peer), (&LOOKUPS, slow), &|| true);
		assert_eq!(sockets, []);
		let looks = AtomicUsize::new(0);
		let closed = || looks.fetch_add(1, Ordering::SeqCst) > 1;
		let (sockets, why) = look_up_until((&addresses, At::Peer), (&LOOKUPS, slow), &closed);
		assert_eq!(sockets, []);
		assert_eq!(why, "this device ended the sync");
		assert!(started.elapsed() < ADDRESS_TIMEOUT / 2);
	}

	#[test]
	fn a_device_connects_only_to_addresses_that_may_be_another_devices() {
		/// A resolver that finds each name at this computer, its link, and a home's network.
		fn many(address: &crate::Address) -> std::io::Result<Vec<SocketAddr>> {
			if address.ip().is_some() {
				return address.resolve();
			}
			Ok(["127.0.1.1", "169.254.169.254", "::1", "192.168.1.10"]
				.map(|ip| SocketAddr::new(ip.parse().expect("an address"), address.port()))
				.to_vec())
		}
		let look = |entry: &str, at| {
			let address = [entry.parse().expect("an address")];
			let (sockets, why) = look_up_until((&address, at), (&LOOKUPS, many), &|| false);
			let ips: Vec<String> = (sockets.iter())
				.map(|socket| socket.ip().to_string())
				.collect();
			(ips, why)
		};
		let none = |entry: &str| (Vec::new(), format!("{entry} leads to no other device"));
		for entry in [
			"127.0.0.1:53300",
			"169.254.169.254:80",
			"0.0.0.0:53300",
			"[::1]:53300",
			"[fe80::1]:53300",
			"[::ffff:127.0.0.1]:53300",
			"224.0.0.251:5353",
			"255.255.255.255:9",
		] {
			let shown = entry.parse::<crate::Address>().expect("reads").to_string();
			assert_eq!(look(entry, At::Peer), none(&shown));
			assert_eq!(look(entry, At::Relay), none(&shown));
		}
		assert_eq!(look("192.168.1.7:53300", At::Peer).0, ["192.168.1.7"]);
		assert_eq!(look("[fd12::7]:53300", At::Peer).0, ["fd12::7"]);
		assert_eq!(look("nas.example.org:53300", At::Peer).0, ["192.168.1.10"]);
		// A relay's own server finds its name at itself.
		assert_eq!(
			look("relay.example.org:53340", At::Relay).0,
			["127.0.1.1", "::1", "192.168.1.10"]
		);
	}

	#[test]
	fn names_that_nobody_answers_for_take_so_many_threads() {
		static OF_THIS_TEST: Lookups = Lookups(AtomicUsize::new(0));
		let names: Vec<crate::Address> = (0..MOST_LOOKUPS + 8)
			.map(|n| format!("nas{n}.example.org:53300").parse().expect("reads"))
			.collect();
		let looks = AtomicUsize::new(0);
		let closed = || looks.fetch_add(1, Ordering::SeqCst) > 1;
		let _ = look_up_until((&names, At::Peer), (&OF_THIS_TEST, slow), &closed);
		assert_eq!(OF_THIS_TEST.0.load(Ordering::SeqCst), MOST_LOOKUPS);
		let more = ["other.example.org:53300".parse().expect("reads")];
		let (sockets, why) = look_up_until((&more, At::Peer), (&OF_THIS_TEST, slow), &|| false);
		assert_eq!(sockets, []);
		assert_eq!(
			why,
			"other.example.org:53300: too many names are being looked up"
		);
	}
}
