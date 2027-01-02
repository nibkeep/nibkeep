//! Connections between NibKeep replicas: iroh's QUIC with TLS, whose only key exchange is the
//! post-quantum hybrid X25519MLKEM768, and nothing published to DNS. Replicas find each other
//! by mDNS on the interfaces of home networks alone, which announces an endpoint's key and
//! addresses and no names; further away, at the addresses that they state, and through the
//! relays that they state, which forward what QUIC sends sealed. The API blocks, so that the
//! engine stays synchronous: a [`Network`] runs its own Tokio runtime, and a [`Connection`]
//! carries the messages of `nibkeep-sync` as its [`Transport`].
//!
//! A relay that keeps mailboxes runs an endpoint of another kind, which speaks
//! `nibkeep/mailbox/2` and its first version alone ([`Network::start_mailboxes`]), and serves
//! its mailboxes there with a [`MailboxServer`].
//!
//! The connections are specified in `docs/spec/sync.md` and `docs/spec/mailbox.md`, and the
//! reasons for them are in `docs/Technical-design.md`, section 10.

mod discovery;
mod mailboxes;
mod reach;
mod relays;
#[cfg(feature = "testing")]
pub mod testing;

pub use discovery::home_interfaces;
pub use mailboxes::MailboxServer;
pub use reach::is_of_another_device;
pub use relays::{
	TEST_RELAY_VARIABLE, trust_test_relay, trust_test_relay_from_environment,
	trust_test_relay_given,
};

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant};

use iroh::address_lookup::MemoryLookup;
use iroh::endpoint::{
	ConnectError, ConnectOptions, ConnectingError, Connection as Quic, ConnectionError,
	IncomingAddr, QuicTransportConfig, RecvStream, SendStream, TransportErrorCode, presets,
};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMap, RelayMode, SecretKey, TransportAddr};
use nibkeep_sync::{MAX_MESSAGE_LEN, Transport, TransportError};
use tokio::runtime::Runtime;

/// The ALPN of pairing.
const PAIR: &[u8] = b"nibkeep/pair/4";

/// The ALPN of syncing.
const SYNC: &[u8] = b"nibkeep/sync/4";

/// The ALPN of invitations to a space.
const INVITE: &[u8] = b"nibkeep/invite/4";

/// The ALPN of moving sealed blobs apart from a sync.
const BLOB: &[u8] = b"nibkeep/blob/1";

/// The ALPN of a relay's mailboxes, which its mailbox endpoint speaks alone.
const MAILBOX: &[u8] = b"nibkeep/mailbox/2";

/// The name of its first version, whose requests are the same but for those that tell and
/// prove what a mailbox holds, so that a program of either version uses the other's mailboxes.
const MAILBOX_1: &[u8] = b"nibkeep/mailbox/1";

/// The TLS alert that a peer sends when it speaks none of the protocols offered,
/// `no_application_protocol`, as QUIC carries it.
const NO_APPLICATION_PROTOCOL: u8 = 120;

/// The label of the bytes exported from TLS that bind what is signed to one connection.
const BINDING: &[u8] = b"EXPORTER-nibkeep-2026-10";

/// The code that the newer of two programs closes a connection with that they agreed on an
/// earlier name for.
const NEWER: u32 = 1;

/// How long a side waits for the next message to begin: long enough for the other to save
/// what it received before it answers.
const RECEIVE_TIMEOUT: Duration = Duration::from_mins(5);

/// How long a side that was connected to waits for the other to open its stream and send its
/// first message, whole: the side that connects speaks first, at once.
const FIRST_MESSAGE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a message that has begun to come may pause: once the other side sends a message,
/// its bytes come as fast as the link carries them.
const STALL_TIMEOUT: Duration = Duration::from_secs(30);

/// How many connections from endpoints that this one does not know may wait for their first
/// message at once; others that come meanwhile are closed at once.
pub const MOST_WAITING: usize = 64;

/// How many of those places connections from one address take at most, or all those that
/// come through relays, which tell no address: so that one computer cannot hold them all.
pub const MOST_WAITING_FROM_ONE: usize = 16;

/// How many connections from one endpoint that this one knows may wait for their first
/// message beside those places; more of them wait as those of an endpoint not known do.
const MOST_WAITING_OF_KNOWN: usize = 4;

/// How many connections may be in their handshakes at once, before their endpoints are known;
/// others that come meanwhile get no answer, so that they try again, as QUIC does. Each takes
/// some memory, and a caller needs to send one packet for it.
const MOST_HANDSHAKES: usize = 512;

/// How many of those come from one address at most, or through relays from one endpoint.
const MOST_HANDSHAKES_FROM_ONE: usize = 32;

/// How many handshakes there may be before a caller must show first, by a round trip, that it
/// is at the address that its packets name: so that one computer cannot take the places of
/// many addresses.
const HANDSHAKES_UNPROVED: usize = 64;

/// How many of them come through relays at most, where a caller shows an ID that anyone can
/// make rather than an address.
const MOST_RELAYED_HANDSHAKES: usize = MOST_HANDSHAKES / 2;

/// How long a handshake may take: as long as the side that connects waits for one at most.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(20);

/// How many bytes the first messages of connections from endpoints that this one does not
/// know take at most, all together, while they come and until they are taken: room for the
/// longest, so that strangers cannot fill the memory with messages.
const FIRST_ROOM: u32 = 32 * 1024 * 1024;

const _: () = assert!(MAX_MESSAGE_LEN <= FIRST_ROOM as usize);

/// The code with which a side closes a connection that sent no first message in time, or
/// that came while too many others waited for theirs.
const NOT_TAKEN: u32 = 2;

/// How long closing waits for the other side to read what was sent.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(3);

/// How often waiting for a device to appear looks again.
const LOOK_EVERY: Duration = Duration::from_millis(100);

/// Which protocol a connection speaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
	/// Pairing a new replica.
	Pair,
	/// Syncing replicas.
	Sync,
	/// Inviting a user to a space.
	Invite,
	/// Moving sealed blobs apart from a sync.
	Blob,
	/// A replica's connection to a relay's mailboxes, which only a relay's mailbox endpoint
	/// takes ([`Network::start_mailboxes`]).
	Mailbox,
}

impl Protocol {
	const ALL: [Self; 5] = [
		Self::Pair,
		Self::Sync,
		Self::Invite,
		Self::Blob,
		Self::Mailbox,
	];

	/// The protocol's earlier names, by which programs of different versions find out which
	/// of them needs an update.
	const fn earlier_alpns(self) -> &'static [&'static [u8]] {
		match self {
			Self::Pair => &[b"nibkeep/pair/3", b"nibkeep/pair/2"],
			Self::Sync => &[b"nibkeep/sync/3", b"nibkeep/sync/2"],
			Self::Invite => &[b"nibkeep/invite/3", b"nibkeep/invite/2"],
			Self::Blob | Self::Mailbox => &[],
		}
	}

	/// The protocol's other names that this program speaks too, as it does less by them.
	const fn also_spoken(self) -> &'static [&'static [u8]] {
		match self {
			Self::Mailbox => &[MAILBOX_1],
			Self::Pair | Self::Sync | Self::Invite | Self::Blob => &[],
		}
	}

	/// Whether `alpn` names the protocol, in a version that this program speaks.
	fn speaks(self, alpn: &[u8]) -> bool {
		alpn == self.alpn() || self.also_spoken().contains(&alpn)
	}

	/// How long the first message of a connection may be, which anyone may send. Only a
	/// sync's is long, as its hello may carry listings by a recovery code; the others hold a
	/// few keys, signatures and IDs.
	const fn longest_first(self) -> usize {
		match self {
			Self::Sync => MAX_MESSAGE_LEN,
			Self::Pair | Self::Invite | Self::Blob | Self::Mailbox => 64 * 1024,
		}
	}

	const fn alpn(self) -> &'static [u8] {
		match self {
			Self::Pair => PAIR,
			Self::Sync => SYNC,
			Self::Invite => INVITE,
			Self::Blob => BLOB,
			Self::Mailbox => MAILBOX,
		}
	}
}

/// The UDP port that replicas take connections on unless told otherwise, so that a
/// firewall can let them through with one rule.
pub const DEFAULT_PORT: u16 = 53_300;

/// How many ports from the one asked for an endpoint tries, before it takes any: from
/// 53300 to 53309 by default, one for each library of a computer that waits at once.
pub const PORTS: u16 = 10;

/// How an endpoint starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Options {
	/// Whether it announces itself on the home network by mDNS and finds the others there;
	/// without, as in tests, it connects only to addresses it is given.
	pub discovery: bool,
	/// The UDP port it takes connections on, or the next free one of [`PORTS`] from it, or
	/// any free one if they are all taken; `None` for any free port.
	pub port: Option<u16>,
	/// Whether it takes connections; one that only connects refuses them at once, so that
	/// a peer that connects to it learns so, rather than waiting for an answer.
	pub accept: bool,
	/// Whether it sends and takes packets over IP itself, as replicas do; without, only
	/// through relays, so that peers never learn its IP addresses, as tests use to show that
	/// a relay carries a connection. Discovery needs it.
	pub direct: bool,
}

/// What an endpoint is: a replica's, or a relay's mailbox endpoint.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
	Replica,
	Mailboxes,
}

impl Options {
	/// On the home network, at the default port, taking connections.
	pub const HOME: Self = Self {
		discovery: true,
		port: Some(DEFAULT_PORT),
		accept: true,
		direct: true,
	};

	/// For tests: no discovery, any free port, taking connections.
	pub const LOCAL: Self = Self {
		discovery: false,
		port: None,
		accept: true,
		direct: true,
	};
}

/// A connection that another endpoint opened, with its stream, once its first message came.
type Incoming = (Quic, SendStream, RecvStream, Protocol, Vec<u8>);

/// Why networking failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum NetError {
	/// The endpoint could not start.
	#[error("cannot start networking: {0}")]
	Start(String),
	/// Connecting failed.
	#[error("cannot connect: {0}")]
	Connect(String),
	/// The other endpoint takes no connections now, as one that only connects refuses them:
	/// a program there syncs once, or does something else that needs no connection.
	#[error("the other device takes no connections now, as while it syncs by itself")]
	Refused,
	/// The program on the other device speaks an earlier version of the protocol.
	#[error("the program on the other device is older than this one, and needs an update")]
	Older,
	/// The program on the other device speaks a later version of the protocol.
	#[error("the program on the other device is newer than this one, which needs an update")]
	Newer,
	/// Nothing came in time.
	#[error("no device answered in time")]
	Timeout,
	/// The other endpoint does not speak the protocol, as a relay's mailbox endpoint speaks
	/// its own alone.
	#[error("the other device does not speak this protocol")]
	Unsupported,
}

pub(crate) fn start_error(error: impl std::fmt::Display) -> NetError {
	NetError::Start(error.to_string())
}

fn connect_error(error: impl std::fmt::Display) -> NetError {
	NetError::Connect(error.to_string())
}

/// What connecting failed with: [`NetError::Refused`] where the other endpoint refused the
/// connection, as one that only connects does.
fn connecting_error(error: ConnectError) -> NetError {
	let closed = match &error {
		ConnectError::Connecting {
			source: ConnectingError::ConnectionError { source, .. },
			..
		}
		| ConnectError::Connection { source, .. } => Some(source),
		_ => None,
	};
	if closed.is_some_and(refused) {
		NetError::Refused
	} else if closed.is_some_and(unsupported) {
		NetError::Unsupported
	} else if closed.is_some_and(newer) {
		NetError::Newer
	} else {
		connect_error(error)
	}
}

/// Whether a connection ended as the other endpoint speaks none of the protocols offered.
fn unsupported(error: &ConnectionError) -> bool {
	matches!(error, ConnectionError::ConnectionClosed(close)
		if close.error_code == TransportErrorCode::crypto(NO_APPLICATION_PROTOCOL))
}

/// Whether a connection ended as the program at its other end is newer.
fn newer(error: &ConnectionError) -> bool {
	matches!(error, ConnectionError::ApplicationClosed(close)
		if close.error_code == NEWER.into())
}

/// Whether a connection ended as the other endpoint refused it.
fn refused(error: &ConnectionError) -> bool {
	matches!(error, ConnectionError::ConnectionClosed(close)
		if close.error_code == TransportErrorCode::CONNECTION_REFUSED)
}

/// How an endpoint stands with its home relay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RelayState {
	/// It is not connected yet, and no try failed.
	Connecting,
	/// It is connected, so its peers reach it there.
	Connected,
	/// The relay answers, but does not forward for this endpoint, with the reason that the
	/// relay gives, as one that forwards only for the devices that its operator lists; the
	/// endpoint tries again, as the operator may list it meanwhile.
	Refused(String),
	/// It is not connected, as the last try failed, with why; it tries again.
	Failed(String),
}

/// Why an endpoint is not connected to its home relay.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RelayAway {
	/// The relay answers, but does not forward for this endpoint, with the reason that the
	/// relay gives.
	#[error("it does not forward for this device: {0}")]
	Refused(String),
	/// The relay was not reached, with why, as far as the endpoint knows.
	#[error("{0}")]
	NotReached(String),
}

/// What mDNS found: each endpoint seen on the network, with what it announces.
pub(crate) type Seen = Arc<Mutex<BTreeMap<[u8; 32], Option<String>>>>;

/// The endpoints that this one knows, as [`Network::know`] says.
type Known = Arc<RwLock<BTreeSet<[u8; 32]>>>;

/// This replica's endpoint on the network, which connects to others and takes their
/// connections.
pub struct Network {
	runtime: Arc<Runtime>,
	endpoint: Endpoint,
	seen: Seen,
	/// The addresses of endpoints it was told of, rather than found.
	known: MemoryLookup,
	/// The connections that others opened, each taken in once its handshake is done, so
	/// that one that stalls holds up no other; `None` for one that takes no connections.
	incoming: Option<tokio::sync::Mutex<tokio::sync::mpsc::Receiver<Incoming>>>,
	/// What announces this endpoint on the home network, and finds the others; `None`
	/// without discovery.
	discovery: Option<discovery::Discovery>,
	/// The IPv4 port it takes connections on.
	port: Option<u16>,
	/// The port asked for, and why it could not be had, if the endpoint took another.
	port_refused: Option<(u16, String)>,
	/// The endpoints that may call it, whose connections wait for their first message
	/// beside any number of others.
	callers: Known,
	/// Its home relay, as given and as iroh takes it, which it keeps a connection to.
	home: Mutex<Option<(String, iroh::RelayUrl)>>,
	/// The room for the messages of all its connections, [`MESSAGES_ROOM`].
	messages: Arc<tokio::sync::Semaphore>,
}

/// The names of the protocols that a replica's endpoint takes connections by, the earlier
/// ones last, so that two programs of this version never agree on one of those.
fn alpns() -> Vec<Vec<u8>> {
	let protocols = [
		Protocol::Pair,
		Protocol::Sync,
		Protocol::Invite,
		Protocol::Blob,
	];
	let current = protocols.iter().map(|protocol| protocol.alpn().to_vec());
	let earlier = protocols.iter().copied().flat_map(earlier_alpns);
	current.chain(earlier).collect()
}

/// The earlier names of a protocol.
fn earlier_alpns(protocol: Protocol) -> Vec<Vec<u8>> {
	let names = protocol.earlier_alpns().iter();
	names.map(|name| name.to_vec()).collect()
}

/// How many connections that others opened wait to be taken.
const WAITING_CONNECTIONS: usize = 16;

/// Whose connections share the places where they are in their handshakes, or wait for their
/// first message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Whose {
	/// An endpoint that this one knows.
	Known([u8; 32]),
	/// An IPv4 address, or the first 64 bits of an IPv6 one, as one home or computer has all
	/// that begin alike.
	Address(IpAddr),
	/// A relay, whichever: the endpoint IDs that it tells are for anyone to make.
	Relay,
	/// An endpoint that calls through a relay, which proved its ID to the relay.
	Relayed([u8; 32]),
}

impl Whose {
	fn of(address: &IncomingAddr) -> Self {
		match address {
			IncomingAddr::Ip(address) => Self::Address(match address.ip().to_canonical() {
				IpAddr::V6(ip) => IpAddr::V6(Ipv6Addr::from_bits(ip.to_bits() & (u128::MAX << 64))),
				ip @ IpAddr::V4(_) => ip,
			}),
			_ => Self::Relay,
		}
	}
}

/// The connections in their handshakes, by whose they are.
#[derive(Debug, Default)]
struct Handshakes(Mutex<BTreeMap<Whose, usize>>);

/// A connection's place among those in their handshakes, which it holds until its handshake
/// ends.
#[derive(Debug)]
struct Handshake {
	among: Arc<Handshakes>,
	of: Whose,
}

/// What becomes of a connection that asks for a place among those in their handshakes.
#[derive(Debug)]
enum Greeted {
	/// It has one.
	Place(Handshake),
	/// It may ask again once it showed that it is at its address.
	Prove,
	/// There is none for it.
	Full,
}

impl Handshakes {
	/// A place for a connection of `of`, whose address is `proved` or not.
	fn greet(self: &Arc<Self>, of: Whose, proved: bool) -> Greeted {
		let mut under_way = self.0.lock().unwrap_or_else(PoisonError::into_inner);
		let all: usize = under_way.values().sum();
		if all >= HANDSHAKES_UNPROVED && !proved {
			return Greeted::Prove;
		}
		let is_relayed = |of: &Whose| matches!(of, Whose::Relayed(_));
		let relayed = (under_way.iter())
			.filter(|(of, _)| is_relayed(of))
			.map(|(_, count)| count)
			.sum::<usize>();
		let count = under_way.get(&of).copied().unwrap_or_default();
		if all >= MOST_HANDSHAKES
			|| count >= MOST_HANDSHAKES_FROM_ONE
			|| (is_relayed(&of) && relayed >= MOST_RELAYED_HANDSHAKES)
		{
			return Greeted::Full;
		}
		under_way.insert(of, count + 1);
		Greeted::Place(Handshake {
			among: self.clone(),
			of,
		})
	}
}

impl Drop for Handshake {
	fn drop(&mut self) {
		leave(&self.among.0, &self.of);
	}
}

/// Takes one of `of` off the connections counted in `counts`.
fn leave(counts: &Mutex<BTreeMap<Whose, usize>>, of: &Whose) {
	let mut counts = counts.lock().unwrap_or_else(PoisonError::into_inner);
	if let Some(count) = counts.get_mut(of) {
		*count -= 1;
		if *count == 0 {
			counts.remove(of);
		}
	}
}

/// The connections that wait for their first message, by whose they are.
#[derive(Debug, Default)]
struct Waiting(Mutex<BTreeMap<Whose, usize>>);

/// A connection's place among those waiting, which it holds until it is taken or closed.
#[derive(Debug)]
struct WaitingPlace {
	waiting: Arc<Waiting>,
	of: Whose,
}

impl Waiting {
	/// A place for a connection of the endpoint `known`, if this one knows it, from
	/// `address`; `None` if there is none left for it.
	fn place(self: &Arc<Self>, known: Option<[u8; 32]>, address: Whose) -> Option<WaitingPlace> {
		let mut waiting = self.0.lock().unwrap_or_else(PoisonError::into_inner);
		let count = |of: &Whose| waiting.get(of).copied().unwrap_or_default();
		let known = known
			.map(Whose::Known)
			.filter(|of| count(of) < MOST_WAITING_OF_KNOWN);
		let of = if let Some(known) = known {
			known
		} else {
			let strangers: usize = waiting
				.iter()
				.filter(|(of, _)| !matches!(of, Whose::Known(_)))
				.map(|(_, count)| count)
				.sum();
			if strangers >= MOST_WAITING || count(&address) >= MOST_WAITING_FROM_ONE {
				return None;
			}
			address
		};
		*waiting.entry(of).or_default() += 1;
		Some(WaitingPlace {
			waiting: self.clone(),
			of,
		})
	}
}

impl WaitingPlace {
	/// Whether it is one of the places of endpoints known.
	const fn is_known(&self) -> bool {
		matches!(self.of, Whose::Known(_))
	}
}

impl Drop for WaitingPlace {
	fn drop(&mut self) {
		leave(&self.waiting.0, &self.of);
	}
}

/// Takes in the connections that others open, doing each handshake on its own, at most
/// [`MOST_HANDSHAKES`] at once, until the endpoint closes; or refuses them all, without
/// `queue`. A connection is taken once its
/// first message came, within [`FIRST_MESSAGE_TIMEOUT`] and no longer than its protocol's may
/// be; one from an endpoint not `known` waits only while fewer than [`MOST_WAITING`] such do,
/// and fewer than [`MOST_WAITING_FROM_ONE`] from its address.
async fn take_in(
	endpoint: Endpoint,
	queue: Option<tokio::sync::mpsc::Sender<Incoming>>,
	known: Known,
) {
	let handshakes = Arc::new(Handshakes::default());
	let waiting = Arc::new(Waiting::default());
	let room = Arc::new(tokio::sync::Semaphore::new(FIRST_ROOM as usize));
	while let Some(incoming) = endpoint.accept().await {
		let Some(queue) = queue.clone() else {
			incoming.refuse();
			continue;
		};
		let from = incoming.remote_addr();
		let address = Whose::of(&from);
		let (caller, proved) = match &from {
			IncomingAddr::Relay { endpoint_id, .. } => {
				(Whose::Relayed(*endpoint_id.as_bytes()), true)
			}
			_ => (address, incoming.remote_addr_validated()),
		};
		let handshake = match handshakes.greet(caller, proved) {
			Greeted::Place(handshake) => handshake,
			Greeted::Prove => {
				let _ = incoming.retry();
				continue;
			}
			Greeted::Full => {
				incoming.ignore();
				continue;
			}
		};
		let (known, waiting, room) = (known.clone(), waiting.clone(), room.clone());
		tokio::spawn(async move {
			let Ok(accepting) = incoming.accept() else {
				return;
			};
			let Ok(Ok(quic)) = tokio::time::timeout(HANDSHAKE_TIMEOUT, accepting).await else {
				return;
			};
			drop(handshake);
			let named = Protocol::ALL
				.into_iter()
				.find(|protocol| protocol.speaks(quic.alpn()));
			let Some(protocol) = named else {
				// An older program, which knows an earlier name alone.
				quic.close(NEWER.into(), b"a newer version");
				return;
			};
			let peer = *quic.remote_id().as_bytes();
			let is_known = known
				.read()
				.unwrap_or_else(PoisonError::into_inner)
				.contains(&peer);
			let Some(place) = waiting.place(is_known.then_some(peer), address) else {
				quic.close(NOT_TAKEN.into(), b"too many connections wait");
				return;
			};
			let first = tokio::time::timeout(FIRST_MESSAGE_TIMEOUT, async {
				let (send, mut receive) = quic.accept_bi().await.ok()?;
				let length = read_length(&mut receive, false).await.ok()??;
				if length as usize > protocol.longest_first() {
					return None;
				}
				let room = (!place.is_known()).then_some(&room);
				let (first, share) = read_whole(&mut receive, length, room).await.ok()?;
				Some((send, receive, first, share))
			})
			.await;
			match first {
				// It keeps its place, and its share of the room, while it waits to be taken.
				Ok(Some((send, receive, first, share))) => {
					let _ = queue.send((quic, send, receive, protocol, first)).await;
					drop(share);
				}
				_ => quic.close(NOT_TAKEN.into(), b"no first message in time"),
			}
			drop(place);
		});
	}
}

/// How many bytes of a message are read or written at a time.
const PART: u32 = 64 * 1024;

/// The room that a message takes among others, until it is dropped.
type Share = tokio::sync::OwnedSemaphorePermit;

/// Reads a message, `length` bytes long, off `stream` part by part, taking its share of `room`,
/// if it shares any, as the bytes come: so that what was sent takes memory, not what a length
/// announces. Fails where there is no room for the next part within [`STALL_TIMEOUT`], so that
/// messages that wait for each other's room do not wait for good.
async fn read_whole(
	stream: &mut RecvStream,
	length: u32,
	room: Option<&Arc<tokio::sync::Semaphore>>,
) -> Result<(Vec<u8>, Option<Share>), String> {
	let mut message = Vec::new();
	let mut share: Option<Share> = None;
	let mut left = length;
	while left > 0 {
		let part = left.min(PART);
		if let Some(room) = room {
			let taking = room.clone().acquire_many_owned(part);
			let taken = tokio::time::timeout(STALL_TIMEOUT, taking)
				.await
				.map_err(|_| "too many messages came at once")?
				.map_err(|error| error.to_string())?;
			match &mut share {
				Some(share) => share.merge(taken),
				None => share = Some(taken),
			}
		}
		let start = message.len();
		message.resize(start + part as usize, 0);
		read_part(stream, &mut message[start..], false).await?;
		left -= part;
	}
	Ok((message, share))
}

/// Writes `bytes` to `stream`, a part at a time, waiting for the other side to read each as
/// long as it may take between two messages, and no longer than `until`.
async fn write_whole(
	stream: &mut SendStream,
	bytes: &[u8],
	until: Option<Instant>,
) -> Result<(), String> {
	for part in bytes.chunks(PART as usize) {
		tokio::time::timeout(within(RECEIVE_TIMEOUT, until)?, stream.write_all(part))
			.await
			.map_err(|_| "the other device stopped reading")?
			.map_err(|error| error.to_string())?;
	}
	Ok(())
}

/// `wait`, or what is left of it before `until`, if there is any left.
fn within(wait: Duration, until: Option<Instant>) -> Result<Duration, String> {
	let Some(until) = until else {
		return Ok(wait);
	};
	until
		.checked_duration_since(Instant::now())
		.map(|left| left.min(wait))
		.ok_or_else(|| "the connection lasted as long as it may".to_owned())
}

/// Reads `buffer` whole off `stream`, waiting at most [`STALL_TIMEOUT`] for each part of it,
/// but for its first byte if `first_waits`. `Ok(false)` if the stream ended before that
/// byte, where it may end.
async fn read_part(
	stream: &mut RecvStream,
	buffer: &mut [u8],
	first_waits: bool,
) -> Result<bool, String> {
	let mut filled = 0;
	while filled < buffer.len() {
		let read = stream.read(&mut buffer[filled..]);
		let read = if filled == 0 && first_waits {
			read.await
		} else {
			tokio::time::timeout(STALL_TIMEOUT, read)
				.await
				.map_err(|_| "the other device stopped sending in the middle of a message")?
		};
		match read.map_err(|error| error.to_string())? {
			Some(count) => filled += count,
			None if filled == 0 && first_waits => return Ok(false),
			None => return Err("the stream ended in the middle of a message".to_owned()),
		}
	}
	Ok(true)
}

/// Reads the next message's length off `stream`: `None` where the stream ended, as it may
/// between messages. Only its first byte waits as long as the other side takes to begin it,
/// if `first_waits`.
async fn read_length(stream: &mut RecvStream, first_waits: bool) -> Result<Option<u32>, String> {
	let mut length = [0; 4];
	if !read_part(stream, &mut length, first_waits).await? {
		return Ok(None);
	}
	let length = u32::from_be_bytes(length);
	if usize::try_from(length).map_or(true, |length| length > MAX_MESSAGE_LEN) {
		return Err("a message too long".to_owned());
	}
	Ok(Some(length))
}

impl Network {
	/// Starts the endpoint with the 32-byte secret of its key, as `options` say.
	///
	/// # Errors
	///
	/// Returns an error if the runtime or the endpoint cannot start.
	pub fn start(secret: &[u8; 32], options: Options) -> Result<Self, NetError> {
		Self::launch(secret, options, Role::Replica)
	}

	/// Starts a relay's mailbox endpoint with the 32-byte secret of its key: it takes
	/// connections that speak `nibkeep/mailbox/2` or its first version, and no other, at
	/// exactly `port` on every address, or at any free port with `None`, as in tests. It finds
	/// no one, and keeps no relay; [`MailboxServer`] serves its connections.
	///
	/// # Errors
	///
	/// Returns an error if the runtime or the endpoint cannot start, as when another program
	/// has the port.
	pub fn start_mailboxes(secret: &[u8; 32], port: Option<u16>) -> Result<Self, NetError> {
		let options = Options {
			discovery: false,
			port,
			accept: true,
			direct: true,
		};
		Self::launch(secret, options, Role::Mailboxes)
	}

	fn launch(secret: &[u8; 32], options: Options, role: Role) -> Result<Self, NetError> {
		let runtime = tokio::runtime::Builder::new_multi_thread()
			.worker_threads(2)
			.thread_name("nibkeep-net")
			.enable_all()
			.build()
			.map_err(start_error)?;
		if options.discovery && !options.direct {
			return Err(NetError::Start(
				"discovery needs an endpoint that connects directly".to_owned(),
			));
		}
		let seen: Seen = Arc::default();
		let known = MemoryLookup::new();
		let endpoint = runtime.block_on(async {
			// No relay of its own until it is given one; a peer's relay it reaches all the
			// same, and its certificate chains to the public roots, or to a test relay's.
			let builder = || {
				let builder = Endpoint::builder(presets::Minimal)
					.crypto_provider(nibkeep_tls::provider())
					.secret_key(SecretKey::from_bytes(secret))
					.alpns(match role {
						Role::Replica => alpns(),
						// The newest first: an endpoint takes the first of its own that the other
						// side speaks too.
						Role::Mailboxes => vec![MAILBOX.to_vec(), MAILBOX_1.to_vec()],
					})
					.address_lookup(known.clone())
					.transport_config(one_stream())
					.relay_mode(RelayMode::Custom(RelayMap::empty()))
					.ca_tls_config(relays::roots());
				if options.direct {
					builder
				} else {
					builder.clear_ip_transports()
				}
			};
			if !options.direct {
				return Ok::<_, NetError>((builder().bind().await.map_err(start_error)?, None));
			}
			let Some(first) = options.port else {
				return Ok::<_, NetError>((builder().bind().await.map_err(start_error)?, None));
			};
			// A relay's mailbox endpoint is at the port that its links name, or nowhere.
			if role == Role::Mailboxes {
				let bound = at(builder(), first).map_err(start_error)?.bind().await;
				return Ok((bound.map_err(start_error)?, None));
			}
			// The first free of the ports from the one asked for, as other libraries of the
			// computer may have taken some, so that one firewall rule lets them all through.
			let mut refused = None;
			for port in (first..=first.saturating_add(PORTS - 1)).take(usize::from(PORTS)) {
				match at(builder(), port).map_err(start_error)?.bind().await {
					Ok(endpoint) => return Ok((endpoint, refused)),
					Err(error) => {
						refused.get_or_insert((first, error.to_string()));
					}
				}
			}
			// All are taken: any other will do.
			Ok((builder().bind().await.map_err(start_error)?, refused))
		})?;
		let (endpoint, port_refused) = endpoint;
		let port = endpoint
			.bound_sockets()
			.iter()
			.find(|address| address.is_ipv4())
			.map(SocketAddr::port);
		let (queue, incoming) = if options.accept {
			let (queue, incoming) = tokio::sync::mpsc::channel(WAITING_CONNECTIONS);
			(Some(queue), Some(tokio::sync::Mutex::new(incoming)))
		} else {
			(None, None)
		};
		let known_endpoints = Known::default();
		runtime.spawn(take_in(endpoint.clone(), queue, known_endpoints.clone()));
		let discovery = if options.discovery {
			// The port it took, which is another than the one asked for if that was taken.
			let port =
				port.ok_or_else(|| NetError::Start("no IPv4 socket to announce".to_owned()))?;
			let notes = discovery::Notes {
				seen: seen.clone(),
				known: known.clone(),
				callers: known_endpoints.clone(),
			};
			Some(discovery::start(endpoint.id(), port, notes)?)
		} else {
			None
		};
		Ok(Self {
			runtime: Arc::new(runtime),
			endpoint,
			seen,
			known,
			incoming,
			discovery,
			port,
			port_refused,
			callers: known_endpoints,
			home: Mutex::new(None),
			messages: Arc::new(tokio::sync::Semaphore::new(MESSAGES_ROOM as usize)),
		})
	}

	/// Takes `relay` as its home relay, in place of any other, or none: it keeps a connection
	/// to it, through which its peers reach it. `relay` is `https://` and a host, with a port
	/// after a colon where it is not 443.
	///
	/// # Errors
	///
	/// Returns an error if `relay` does not read as a relay.
	pub fn set_relay(&self, relay: Option<&str>) -> Result<(), NetError> {
		let relay = relay
			.map(|text| relays::parse(text).map(|url| (text.to_owned(), url)))
			.transpose()?;
		let mut home = self.home.lock().unwrap_or_else(PoisonError::into_inner);
		if home.as_ref().map(|(text, _)| text) == relay.as_ref().map(|(text, _)| text) {
			return Ok(());
		}
		self.runtime.block_on(async {
			if let Some((_, old)) = home.as_ref() {
				self.endpoint.remove_relay(old).await;
			}
			if let Some((_, url)) = &relay {
				self.endpoint
					.insert_relay(url.clone(), Arc::new(relays::config(url)))
					.await;
			}
		});
		*home = relay;
		Ok(())
	}

	/// Its home relay, as it was given, if it has one.
	#[must_use]
	pub fn relay(&self) -> Option<String> {
		self.home
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.as_ref()
			.map(|(text, _)| text.clone())
	}

	/// Its home relay, as it was given, and how the endpoint stands with it, if it has one.
	#[must_use]
	pub fn relay_state(&self) -> Option<(String, RelayState)> {
		use iroh::Watcher as _;
		let (text, url) = self
			.home
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.clone()?;
		let statuses = self.endpoint.home_relay_status().get();
		let status = statuses.iter().find(|status| *status.url() == url);
		let state = match status {
			Some(status) if status.is_connected() => RelayState::Connected,
			Some(status) => match (status.auth_denied_reason(), status.last_error()) {
				(Some(reason), _) => RelayState::Refused(relays::reason(reason)),
				(None, Some(error)) => RelayState::Failed(error.to_string()),
				(None, None) => RelayState::Connecting,
			},
			// iroh takes a relay as its home once it has measured it: one that does not
			// answer is never taken.
			None => RelayState::Connecting,
		};
		Some((text, state))
	}

	/// Waits up to `timeout` until the endpoint is connected to its home relay.
	///
	/// # Errors
	///
	/// Returns why it is not, as the last try to reach the relay failed, if it is not by
	/// then, or has no relay. A relay that refuses it is waited for as long, as it may take
	/// the endpoint meanwhile.
	pub fn wait_for_relay(&self, timeout: Duration) -> Result<(), RelayAway> {
		let started = Instant::now();
		// Of the last try that ended: another may be under way when the time is up.
		let mut why = RelayAway::NotReached("the relay did not answer in time".to_owned());
		loop {
			match self.relay_state() {
				None => return Err(RelayAway::NotReached("it has no relay".to_owned())),
				Some((_, RelayState::Connected)) => return Ok(()),
				Some((_, RelayState::Refused(reason))) => why = RelayAway::Refused(reason),
				Some((_, RelayState::Failed(error))) => why = RelayAway::NotReached(error),
				Some((_, RelayState::Connecting)) => {}
			}
			if started.elapsed() >= timeout {
				return Err(why);
			}
			std::thread::sleep(LOOK_EVERY);
		}
	}

	/// Asks `relay`, `https://` and a host, whether it refuses to forward for this endpoint, for up
	/// to `timeout`: the reason that the relay gives, or `None` if it forwards, was not reached, or
	/// is none that [`Network::connect_through`] takes. A connection through a relay that refuses
	/// only ends without an answer, and iroh tells why of the home relay alone, so this asks any
	/// other by connecting to it once more as this endpoint. Where the relay does forward, the
	/// endpoint's own connection to it waits aside for that moment: so this is for after a
	/// connection through the relay failed.
	#[must_use]
	pub fn relay_refusal(&self, relay: &str, timeout: Duration) -> Option<String> {
		let url = relays::stated(relay)?;
		let home = self
			.home
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.as_ref()
			.is_some_and(|(_, home)| *home == url);
		if home {
			// iroh keeps trying the home relay, and tells of no refusal while a try is under
			// way: so this waits for how it ends.
			let started = Instant::now();
			loop {
				match self.relay_state() {
					Some((_, RelayState::Refused(reason))) => return Some(reason),
					Some((_, RelayState::Connecting)) if started.elapsed() < timeout => {}
					_ => return None,
				}
				std::thread::sleep(LOOK_EVERY);
			}
		}
		let resolver = self.endpoint.dns_resolver().ok()?.clone();
		let secret = self.endpoint.secret_key().clone();
		self.runtime
			.block_on(relays::refusal(url, secret, resolver, timeout))
	}

	/// Tells the endpoint which others it knows, such as those of the replicas that its
	/// library syncs with: a few connections from each of them wait for their first message
	/// however many others do, while one from an endpoint not among them waits only while
	/// fewer than [`MOST_WAITING`] such do, and fewer than [`MOST_WAITING_FROM_ONE`] from its
	/// address, and is closed at once otherwise. And each is noted once it announces itself on
	/// the home network, however many others do.
	pub fn know(&self, endpoints: BTreeSet<[u8; 32]>) {
		*self.callers.write().unwrap_or_else(PoisonError::into_inner) = endpoints;
	}

	/// Whether `endpoint` is one of those that it was told of ([`Network::know`]).
	#[must_use]
	pub fn knows(&self, endpoint: &[u8; 32]) -> bool {
		self.callers
			.read()
			.unwrap_or_else(PoisonError::into_inner)
			.contains(endpoint)
	}

	/// The IPv4 port it takes connections on.
	#[must_use]
	pub const fn port(&self) -> Option<u16> {
		self.port
	}

	/// The port it asked for, and why it could not have it, if it took another: as when
	/// another program of NibKeep has it. A firewall that lets only the ports from that one
	/// through, [`PORTS`] of them, lets this endpoint's connections through only if it took
	/// one of them.
	#[must_use]
	pub fn port_refused(&self) -> Option<(u16, &str)> {
		self.port_refused
			.as_ref()
			.map(|(port, why)| (*port, why.as_str()))
	}

	/// Tells the endpoint where another is, and what it announces, as if it had found it on
	/// the network: for tests, and for networks where discovery does not work.
	pub fn remember(&self, peer: [u8; 32], addresses: &[SocketAddr], announced: Option<&str>) {
		if let Ok(id) = EndpointId::from_bytes(&peer) {
			let addresses = addresses.iter().copied().map(TransportAddr::Ip);
			self.known
				.add_endpoint_info(EndpointAddr::from_parts(id, addresses));
		}
		self.seen
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.insert(peer, announced.map(str::to_owned));
	}

	/// This endpoint's ID: the public half of its key.
	#[must_use]
	pub fn endpoint(&self) -> [u8; 32] {
		*self.endpoint.id().as_bytes()
	}

	/// The addresses this endpoint takes connections on, as this computer reaches them, for
	/// connecting without discovery.
	#[must_use]
	pub fn local_addresses(&self) -> Vec<SocketAddr> {
		self.endpoint
			.bound_sockets()
			.into_iter()
			.map(|mut address| {
				if address.ip().is_unspecified() {
					address.set_ip(match address.ip() {
						IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
						IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
					});
				}
				address
			})
			.collect()
	}

	/// Adds `text` to what the endpoint announces on the network, or stops announcing any.
	///
	/// # Errors
	///
	/// Returns an error if the text is too long to announce.
	pub fn announce(&self, text: Option<&str>) -> Result<(), NetError> {
		match &self.discovery {
			Some(discovery) => discovery.announce(text),
			// Without discovery, only those told of it find this endpoint.
			None => discovery::check_announced(text),
		}
	}

	/// Waits up to `timeout` for an endpoint that announces `text`, other than those in
	/// `except`, and returns all those found by then, at least one, sorted by their IDs. An
	/// endpoint chooses its ID, so one that tries them chooses among them by chance.
	///
	/// # Errors
	///
	/// Returns [`NetError::Timeout`] if none appears in time.
	pub fn find_announcing(
		&self,
		text: &str,
		except: &BTreeSet<[u8; 32]>,
		timeout: Duration,
	) -> Result<Vec<[u8; 32]>, NetError> {
		self.wait(timeout, |seen| {
			let found: Vec<[u8; 32]> = seen
				.iter()
				.filter(|(endpoint, announced)| {
					announced.as_deref() == Some(text) && !except.contains(*endpoint)
				})
				.map(|(endpoint, _)| *endpoint)
				.collect();
			(!found.is_empty()).then_some(found)
		})
		.ok_or(NetError::Timeout)
	}

	/// Waits up to `timeout` until every one of `endpoints` is seen on the network, and
	/// returns those seen by then.
	#[must_use]
	pub fn find(&self, endpoints: &BTreeSet<[u8; 32]>, timeout: Duration) -> BTreeSet<[u8; 32]> {
		let all = self.wait(timeout, |seen| {
			endpoints
				.iter()
				.all(|endpoint| seen.contains_key(endpoint))
				.then(|| endpoints.clone())
		});
		all.unwrap_or_else(|| {
			let seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
			endpoints
				.iter()
				.filter(|endpoint| seen.contains_key(*endpoint))
				.copied()
				.collect()
		})
	}

	/// Looks at what mDNS found until `found` finds something, for up to `timeout`.
	fn wait<T>(
		&self,
		timeout: Duration,
		found: impl Fn(&BTreeMap<[u8; 32], Option<String>>) -> Option<T>,
	) -> Option<T> {
		let started = Instant::now();
		loop {
			let seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
			if let Some(found) = found(&seen) {
				return Some(found);
			}
			drop(seen);
			if started.elapsed() >= timeout {
				return None;
			}
			std::thread::sleep(LOOK_EVERY);
		}
	}

	/// Connects to an endpoint found on the network.
	///
	/// # Errors
	///
	/// Returns an error if the endpoint cannot be reached, or refuses, within `timeout`.
	pub fn connect(
		&self,
		peer: [u8; 32],
		protocol: Protocol,
		timeout: Duration,
	) -> Result<Connection, NetError> {
		let id = EndpointId::from_bytes(&peer).map_err(connect_error)?;
		self.connect_to(EndpointAddr::new(id), protocol, timeout)
	}

	/// Connects to an endpoint at these addresses.
	///
	/// # Errors
	///
	/// As [`Network::connect`].
	pub fn connect_at(
		&self,
		peer: [u8; 32],
		addresses: &[SocketAddr],
		protocol: Protocol,
		timeout: Duration,
	) -> Result<Connection, NetError> {
		self.connect_through(peer, addresses, None, protocol, timeout)
	}

	/// Connects to an endpoint at these addresses and through its relay, `https://` and a
	/// host, all at once: the relay forwards what QUIC sends, sealed, and iroh makes the
	/// connection direct where it can. A relay that does not read as one is passed over, as
	/// an entry of another form is, and one at an address that no public authority signs a
	/// certificate for, such as one of a private network or of this computer, and the
	/// addresses are tried all the same.
	///
	/// # Errors
	///
	/// As [`Network::connect`].
	pub fn connect_through(
		&self,
		peer: [u8; 32],
		addresses: &[SocketAddr],
		relay: Option<&str>,
		protocol: Protocol,
		timeout: Duration,
	) -> Result<Connection, NetError> {
		let id = EndpointId::from_bytes(&peer).map_err(connect_error)?;
		let relay = relay.and_then(relays::stated);
		let addresses = addresses
			.iter()
			.copied()
			.map(TransportAddr::Ip)
			.chain(relay.map(TransportAddr::Relay));
		self.connect_to(EndpointAddr::from_parts(id, addresses), protocol, timeout)
	}

	fn connect_to(
		&self,
		address: EndpointAddr,
		protocol: Protocol,
		timeout: Duration,
	) -> Result<Connection, NetError> {
		let (quic, send, receive) = self.runtime.block_on(async {
			tokio::time::timeout(timeout, async {
				let mut others: Vec<Vec<u8>> = (protocol.also_spoken().iter())
					.map(|name| name.to_vec())
					.collect();
				others.extend(earlier_alpns(protocol));
				let earlier = ConnectOptions::new().with_additional_alpns(others);
				let quic = self
					.endpoint
					.connect_with_opts(address, protocol.alpn(), earlier)
					.await
					.map_err(|error| connecting_error(error.into()))?
					.await
					.map_err(|error| connecting_error(error.into()))?;
				if !protocol.speaks(quic.alpn()) {
					quic.close(NEWER.into(), b"a newer version");
					return Err(NetError::Older);
				}
				let (send, receive) = quic.open_bi().await.map_err(|error| {
					if refused(&error) {
						NetError::Refused
					} else if newer(&error) {
						NetError::Newer
					} else {
						connect_error(error)
					}
				})?;
				Ok::<_, NetError>((quic, send, receive))
			})
			.await
			.map_err(|_| NetError::Timeout)?
		})?;
		Connection::new(self, (quic, send, receive), protocol)
	}

	/// Connects to a relay's mailbox endpoint, `relay`, at these addresses, through no relay,
	/// speaking `nibkeep/mailbox/2`, or its first version with a relay that knows no later.
	///
	/// # Errors
	///
	/// As [`Network::connect`].
	pub fn connect_mailbox(
		&self,
		relay: [u8; 32],
		addresses: &[SocketAddr],
		timeout: Duration,
	) -> Result<Connection, NetError> {
		self.connect_through(relay, addresses, None, Protocol::Mailbox, timeout)
	}

	/// Closes every connection of the endpoint at once, and takes no more: a sync under
	/// way on one fails at its next message, as when the other device went. It tells the
	/// other endpoints, without waiting for them; the endpoint goes once dropped.
	pub fn close_connections(&self) {
		let endpoint = self.endpoint.clone();
		self.runtime.spawn(async move {
			let _ = tokio::time::timeout(CLOSE_TIMEOUT, endpoint.close()).await;
		});
	}

	/// Whether the endpoint was closed ([`Self::close_connections`]): it connects to none
	/// any more.
	#[must_use]
	pub fn is_closed(&self) -> bool {
		self.endpoint.is_closed()
	}

	/// Waits for another endpoint to connect, for up to `timeout`, or for as long as it
	/// takes; `None` if none did in time. Connections that fail before they speak a
	/// protocol of NibKeep are passed by.
	///
	/// # Errors
	///
	/// Returns an error if the endpoint was closed, or takes no connections.
	pub fn accept(&self, timeout: Option<Duration>) -> Result<Option<Connection>, NetError> {
		let Some(incoming) = &self.incoming else {
			return Err(NetError::Connect(
				"this endpoint takes no connections".to_owned(),
			));
		};
		let accepted = self.runtime.block_on(async {
			let mut incoming = incoming.lock().await;
			let next = match timeout {
				Some(timeout) => match tokio::time::timeout(timeout, incoming.recv()).await {
					Ok(next) => next,
					Err(_) => return Ok(None),
				},
				None => incoming.recv().await,
			};
			next.map(Some)
				.ok_or_else(|| NetError::Connect("the endpoint was closed".to_owned()))
		})?;
		accepted
			.map(|(quic, send, receive, protocol, first)| {
				let mut connection = Connection::new(self, (quic, send, receive), protocol)?;
				connection.pending = Some(first);
				Ok(connection)
			})
			.transpose()
	}
}

/// The transport's settings: the side that connects may open one bidirectional stream at a
/// time, and no other, so that a connection holds at most one stream's worth of what was
/// sent and not yet read.
fn one_stream() -> QuicTransportConfig {
	QuicTransportConfig::builder()
		.max_concurrent_bidi_streams(1_u32.into())
		.max_concurrent_uni_streams(0_u32.into())
		.build()
}

/// A builder that binds `port` on every interface, IPv6 too where there is IPv6.
fn at(
	builder: iroh::endpoint::Builder,
	port: u16,
) -> Result<iroh::endpoint::Builder, iroh::endpoint::InvalidSocketAddr> {
	builder
		.clear_ip_transports()
		.bind_addr(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port))?
		.bind_addr_with_opts(
			SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), port),
			iroh::endpoint::BindOpts::default().set_is_required(false),
		)
}

impl Drop for Network {
	fn drop(&mut self) {
		let endpoint = self.endpoint.clone();
		self.runtime.block_on(async {
			let _ = tokio::time::timeout(CLOSE_TIMEOUT, endpoint.close()).await;
		});
	}
}

/// A connection to another replica: one stream of messages each way.
pub struct Connection {
	runtime: Arc<Runtime>,
	quic: Quic,
	send: SendStream,
	/// The first message, which came before the connection was taken, until it is received.
	pending: Option<Vec<u8>>,
	/// The messages that came, read off the stream as soon as they come, so that the
	/// connection holds no data unread while this side saves what came before; each with
	/// its share of the room it takes.
	received: tokio::sync::mpsc::UnboundedReceiver<Result<Received, String>>,
	/// What reads the messages off the stream.
	reader: Reader,
	protocol: Protocol,
	binding: [u8; 32],
	own: [u8; 32],
	peer: [u8; 32],
	/// The remote addresses of the paths the connection has used, to say which when it is
	/// lost.
	paths: BTreeSet<String>,
	/// Why reading failed, once it did, for every later read.
	failure: Option<String>,
	/// How long the next message may take, if less than any ([`Connection::answer_within`]).
	answer_within: Option<Duration>,
	/// When the connection ends at the latest, if ever ([`Connection::end_by`]).
	until: Option<Instant>,
	/// The room of the message that was taken last, which this side works on until it asks for
	/// the next.
	taken: Option<Shares>,
}

/// What reads a connection's messages off its stream, which stops once this goes, so that
/// a connection dropped unclosed, as on an error, can close.
struct Reader(tokio::task::JoinHandle<()>);

impl Drop for Reader {
	fn drop(&mut self) {
		self.0.abort();
	}
}

/// How many bytes of messages one connection holds, at most, from their first byte until this
/// side asks for the message after them: room for the longest.
const RECEIVED_ROOM: u32 = 32 * 1024 * 1024;

const _: () = assert!(MAX_MESSAGE_LEN <= RECEIVED_ROOM as usize);

/// How many bytes of messages all the connections of an endpoint hold so at most: room for
/// a few that send as fast as they can, or for many that send short messages, on a small
/// server too.
const MESSAGES_ROOM: u32 = 4 * RECEIVED_ROOM;

/// The room that a message takes in its connection, and among those of all the endpoint's.
type Shares = (Share, Option<Share>);

/// A message that came, and the room it takes.
type Received = (Vec<u8>, Shares);

/// Reads messages off `stream` as they come, into `received`, while they take no more than
/// `room`, until the stream ends or fails. A message's first byte may take as long as the
/// other side takes to begin it; the rest of it comes without a pause of [`STALL_TIMEOUT`],
/// and takes its share of `all`, the room of all the endpoint's connections, as it comes.
async fn read_messages(
	mut stream: RecvStream,
	room: Arc<tokio::sync::Semaphore>,
	all: Arc<tokio::sync::Semaphore>,
	received: tokio::sync::mpsc::UnboundedSender<Result<Received, String>>,
) {
	loop {
		let length = match read_length(&mut stream, true).await {
			Ok(Some(length)) => length,
			// The end of the stream, where a message may start, is no failure.
			Ok(None) => return,
			Err(error) => {
				let _ = received.send(Err(error));
				return;
			}
		};
		// The room a message takes is its size, within the room there is, so that one as
		// large as the room still fits.
		let Ok(share) = room
			.clone()
			.acquire_many_owned(length.clamp(1, RECEIVED_ROOM))
			.await
		else {
			return;
		};
		let (message, of_all) = match read_whole(&mut stream, length, Some(&all)).await {
			Ok(whole) => whole,
			Err(error) => {
				let _ = received.send(Err(error));
				return;
			}
		};
		if received.send(Ok((message, (share, of_all)))).is_err() {
			return;
		}
	}
}

impl Connection {
	fn new(
		network: &Network,
		(quic, send, receive): (Quic, SendStream, RecvStream),
		protocol: Protocol,
	) -> Result<Self, NetError> {
		let (runtime, own) = (network.runtime.clone(), network.endpoint());
		let mut binding = [0; 32];
		quic.export_keying_material(&mut binding, BINDING, b"")
			.map_err(|_| NetError::Connect("cannot bind to the connection".to_owned()))?;
		let peer = *quic.remote_id().as_bytes();
		let (sender, received) = tokio::sync::mpsc::unbounded_channel();
		let room = Arc::new(tokio::sync::Semaphore::new(RECEIVED_ROOM as usize));
		let all = network.messages.clone();
		let reader = Reader(runtime.spawn(read_messages(receive, room, all, sender)));
		let mut connection = Self {
			runtime,
			quic,
			send,
			pending: None,
			received,
			reader,
			protocol,
			binding,
			own,
			peer,
			paths: BTreeSet::new(),
			failure: None,
			answer_within: None,
			until: None,
			taken: None,
		};
		connection.note_paths();
		Ok(connection)
	}

	/// Notes the paths the connection uses now.
	fn note_paths(&mut self) {
		for path in self.quic.paths().iter() {
			self.paths.insert(format!("{:?}", path.remote_addr()));
		}
	}

	/// What went wrong with the connection, with why it closed, if it did, and the paths it
	/// used, so that a lost connection can be told apart from a refused one.
	fn failed(&self, error: impl std::fmt::Display) -> TransportError {
		let mut text = error.to_string();
		if let Some(reason) = self.quic.close_reason() {
			if newer(&reason) {
				return TransportError(NetError::Newer.to_string());
			}
			let _ = write!(text, " ({reason})");
		}
		if !self.paths.is_empty() {
			let paths: Vec<&str> = self.paths.iter().map(String::as_str).collect();
			let _ = write!(text, "; paths used: {}", paths.join(", "));
		}
		TransportError(text)
	}

	/// The protocol it speaks.
	#[must_use]
	pub const fn protocol(&self) -> Protocol {
		self.protocol
	}

	/// Has the next message come within `wait`, or the connection fails: for an answer that
	/// the other side gives at once, where no person decides. The messages after it may take
	/// as long as any. A first message that came with the connection is not the next.
	pub const fn answer_within(&mut self, wait: Duration) {
		self.answer_within = Some(wait);
	}

	/// Has the connection last until `until` at most: a message that is received or sent then,
	/// or later, fails.
	pub const fn end_by(&mut self, until: Instant) {
		self.until = Some(until);
	}

	/// The other side's endpoint ID.
	#[must_use]
	pub const fn peer(&self) -> [u8; 32] {
		self.peer
	}

	/// The first message of a connection that another endpoint opened, which came before the
	/// connection was taken, until it is received: so that this side can tell who calls
	/// before it does anything else.
	#[must_use]
	pub fn first_message(&self) -> Option<&[u8]> {
		self.pending.as_deref()
	}

	/// Ends the connection, once the other side has read what this side sent, or after a
	/// few seconds.
	pub fn close(mut self) {
		let runtime = self.runtime.clone();
		runtime.block_on(async {
			let _ = self.send.finish();
			// What still comes is read and dropped, which frees its room, until the other
			// side ends its stream, once it has read this one, and the reader ends.
			let _ = tokio::time::timeout(CLOSE_TIMEOUT, async {
				while self.received.recv().await.is_some() {}
			})
			.await;
			self.quic.close(0_u32.into(), b"done");
		});
	}

	/// Sends `message` as the last, and ends the connection as [`Connection::close`] does,
	/// without waiting for it: for a side that refuses a connection at once, and goes on.
	pub fn end_with(self, message: &[u8]) {
		let Self {
			runtime,
			quic,
			mut send,
			mut received,
			reader,
			..
		} = self;
		let Ok(length) = u32::try_from(message.len()) else {
			return;
		};
		let mut bytes = length.to_be_bytes().to_vec();
		bytes.extend_from_slice(message);
		runtime.spawn(async move {
			let _ = tokio::time::timeout(CLOSE_TIMEOUT, async {
				let _ = send.write_all(&bytes).await;
				let _ = send.finish();
				while received.recv().await.is_some() {}
			})
			.await;
			quic.close(0_u32.into(), b"done");
			drop(reader);
		});
	}
}

impl Transport for Connection {
	fn send(&mut self, message: &[u8]) -> Result<(), TransportError> {
		let length = u32::try_from(message.len())
			.ok()
			.filter(|_| message.len() <= MAX_MESSAGE_LEN)
			.ok_or_else(|| TransportError("a message too long to send".to_owned()))?;
		let runtime = self.runtime.clone();
		let sent = runtime.block_on(async {
			write_whole(&mut self.send, &length.to_be_bytes(), self.until).await?;
			write_whole(&mut self.send, message, self.until).await
		});
		match sent {
			Ok(()) => Ok(()),
			Err(error) => Err(self.failed(error)),
		}
	}

	fn receive(&mut self) -> Result<Vec<u8>, TransportError> {
		if let Some(first) = self.pending.take() {
			return Ok(first);
		}
		if let Some(failure) = &self.failure {
			return Err(self.failed(failure));
		}
		self.taken = None;
		let runtime = self.runtime.clone();
		let wait = self.answer_within.take().unwrap_or(RECEIVE_TIMEOUT);
		let received = runtime.block_on(async {
			let wait = within(wait, self.until)?;
			match tokio::time::timeout(wait, self.received.recv()).await {
				Ok(Some(Ok((message, shares)))) => {
					self.taken = Some(shares);
					Ok(message)
				}
				Ok(Some(Err(error))) => Err(error),
				Ok(None) => Err("the other device closed the connection".to_owned()),
				Err(_) => Err(within(wait, self.until)
					.err()
					.unwrap_or_else(|| "the other device stopped answering".to_owned())),
			}
		});
		self.note_paths();
		received.map_err(|error| {
			let failed = self.failed(&error);
			self.failure = Some(error);
			failed
		})
	}

	fn next_within(&mut self, wait: Duration) {
		self.answer_within(wait);
	}

	fn has_message(&mut self) -> bool {
		// The reader passes on whole messages, or why it stopped.
		self.pending.is_some() || self.failure.is_some() || !self.received.is_empty()
	}

	fn mailbox_version(&self) -> u8 {
		if self.quic.alpn() == MAILBOX_1 {
			1
		} else {
			nibkeep_sync::mailbox::VERSION
		}
	}

	fn binding(&self) -> [u8; 32] {
		self.binding
	}

	fn own_endpoint(&self) -> [u8; 32] {
		self.own
	}

	fn peer_endpoint(&self) -> [u8; 32] {
		self.peer
	}
}

/// The ID of the endpoint whose key's secret is `secret`: the public half of its key, as
/// [`Network::endpoint`] gives it once it has started.
#[must_use]
pub fn endpoint_of(secret: &[u8; 32]) -> [u8; 32] {
	*SecretKey::from_bytes(secret).public().as_bytes()
}

/// Whether `text` reads as a relay, as iroh reads it: `https://` and a host, with a port
/// after a colon, and nothing else, where the host reads as it is written.
#[must_use]
pub fn reads_as_relay(text: &str) -> bool {
	relays::parse(text).is_ok()
}

/// An endpoint ID as text: z-base-32, in lowercase, as the announcements and links name it.
#[must_use]
pub fn endpoint_text(endpoint: &[u8; 32]) -> String {
	EndpointId::from_bytes(endpoint).map_or_else(
		// Not a point of Ed25519: no endpoint has it, so no link names it.
		|_| String::new(),
		|endpoint| endpoint.to_z32(),
	)
}

/// The endpoint ID that `text` names in z-base-32, as [`endpoint_text`] writes it; capitals
/// read as lowercase. `None` if it names none.
#[must_use]
pub fn endpoint_from_text(text: &str) -> Option<[u8; 32]> {
	EndpointId::from_z32(&text.to_ascii_lowercase())
		.ok()
		.map(|endpoint| *endpoint.as_bytes())
}

#[cfg(test)]
mod tests {
	use std::time::Duration;

	use iroh::endpoint::ConnectionError;
	use iroh::{EndpointAddr, EndpointId, SecretKey, TransportAddr};
	use nibkeep_sync::Transport as _;

	use super::{
		Connection, Greeted, HANDSHAKES_UNPROVED, Handshakes, IncomingAddr, Instant, MAILBOX,
		MAILBOX_1, MESSAGES_ROOM, MOST_HANDSHAKES, MOST_HANDSHAKES_FROM_ONE,
		MOST_RELAYED_HANDSHAKES, MOST_WAITING, MOST_WAITING_FROM_ONE, MOST_WAITING_OF_KNOWN, NEWER,
		NetError, Network, Options, PART, Protocol, Waiting, Whose, alpns, newer, presets,
	};

	const TIMEOUT: Duration = Duration::from_secs(20);

	fn network(secret: u8) -> Network {
		Network::start(&[secret; 32], Options::LOCAL).expect("starts")
	}

	/// Where to reach an endpoint on this computer.
	fn address(of: &Network) -> EndpointAddr {
		let id = EndpointId::from_bytes(&of.endpoint()).expect("an ID");
		let addresses = of.local_addresses().into_iter().map(TransportAddr::Ip);
		EndpointAddr::from_parts(id, addresses)
	}

	/// Where a connection from `address` comes from.
	fn from(address: &str) -> Whose {
		Whose::of(&IncomingAddr::Ip(address.parse().expect("an address")))
	}

	/// A connection from one endpoint to another, both on this computer: the side that
	/// connected, and the other, which took its first message.
	fn connected(client: &Network, server: &Network) -> (Connection, Connection) {
		let mut ours = client
			.connect_at(
				server.endpoint(),
				&server.local_addresses(),
				Protocol::Sync,
				TIMEOUT,
			)
			.expect("connects");
		ours.send(b"first").expect("sends");
		let mut theirs =
			(server.accept(Some(TIMEOUT)).expect("takes connections")).expect("one came");
		assert_eq!(theirs.receive().expect("the first message"), b"first");
		(ours, theirs)
	}

	/// Waits until `is_so`, for up to [`TIMEOUT`].
	fn wait_until(is_so: impl Fn() -> bool) {
		let started = Instant::now();
		while !is_so() {
			assert!(started.elapsed() < TIMEOUT, "not in time");
			std::thread::sleep(Duration::from_millis(5));
		}
	}

	#[test]
	fn a_message_takes_room_among_all_as_its_bytes_come() {
		let (client, server) = (network(50), network(51));
		let (mut ours, mut theirs) = connected(&client, &server);
		let taken = || MESSAGES_ROOM as usize - server.messages.available_permits();
		let write = |ours: &mut Connection, bytes: &[u8]| {
			let runtime = ours.runtime.clone();
			(runtime.block_on(ours.send.write_all(bytes))).expect("sends");
		};
		// The longest message announced takes the room of the part that is awaited.
		let part = PART as usize;
		let length = 4 * part + 1;
		write(
			&mut ours,
			&u32::try_from(length).expect("short").to_be_bytes(),
		);
		wait_until(|| taken() == part);
		write(&mut ours, &vec![7; 2 * part]);
		wait_until(|| taken() == 3 * part);
		write(&mut ours, &vec![7; 2 * part + 1]);
		wait_until(|| taken() == length);
		// It keeps its room while this side works on it, until it asks for the next.
		assert_eq!(theirs.receive().expect("a message"), vec![7; length]);
		assert_eq!(taken(), length);
		ours.send(b"next").expect("sends");
		assert_eq!(theirs.receive().expect("a message"), b"next");
		assert_eq!(taken(), 4);
		drop(theirs);
		wait_until(|| taken() == 0);
	}

	#[test]
	fn a_connection_lasts_no_longer_than_it_may() {
		let (client, server) = (network(52), network(53));
		let ended = "the connection lasted as long as it may";
		// While it waits for a message.
		let (_ours, mut theirs) = connected(&client, &server);
		theirs.end_by(Instant::now() + Duration::from_millis(200));
		let error = theirs.receive().expect_err("no message").to_string();
		assert!(error.contains(ended), "{error}");
		// While it sends to a side that takes no more, as that one works on what came.
		let (_ours, mut theirs) = connected(&client, &server);
		theirs.end_by(Instant::now() + Duration::from_secs(1));
		let started = Instant::now();
		let message = vec![0; 1024 * 1024];
		let error = loop {
			if let Err(error) = theirs.send(&message) {
				break error;
			}
			assert!(started.elapsed() < TIMEOUT, "it still sends");
		};
		assert!(started.elapsed() < TIMEOUT, "{error}");
	}

	#[test]
	fn handshakes_have_so_many_places_and_one_address_a_share_of_them() {
		let handshakes = std::sync::Arc::new(Handshakes::default());
		let address = |n: usize| from(&format!("192.0.2.{n}:1000"));
		let place = |of: Whose, proved: bool| match handshakes.greet(of, proved) {
			Greeted::Place(place) => Ok(place),
			greeted => Err(greeted),
		};
		let mut held = Vec::new();
		for n in 0..HANDSHAKES_UNPROVED {
			held.push(place(address(n / MOST_HANDSHAKES_FROM_ONE), false).expect("a place"));
		}
		// With many under way, a caller shows first that it is at its address.
		assert!(matches!(place(address(9), false), Err(Greeted::Prove)));
		held.push(place(address(9), true).expect("a place"));
		// One address has its share alone.
		assert!(matches!(place(address(0), true), Err(Greeted::Full)));
		// Those through relays leave room for the others.
		let relayed = |n: usize| {
			let mut endpoint = [0; 32];
			endpoint[..8].copy_from_slice(&n.to_be_bytes());
			Whose::Relayed(endpoint)
		};
		for n in 0..MOST_RELAYED_HANDSHAKES {
			held.push(place(relayed(n), true).expect("a place"));
		}
		assert!(matches!(place(relayed(1000), true), Err(Greeted::Full)));
		for n in 0..MOST_HANDSHAKES - held.len() {
			held.push(place(address(10 + n / MOST_HANDSHAKES_FROM_ONE), true).expect("a place"));
		}
		assert!(matches!(place(address(200), true), Err(Greeted::Full)));
		held.pop();
		held.push(place(address(200), true).expect("a place"));
		drop(held);
		assert!(handshakes.0.lock().expect("no panic").is_empty());
	}

	#[test]
	fn one_address_takes_a_share_of_the_places_where_strangers_wait() {
		let waiting = std::sync::Arc::new(Waiting::default());
		let mut held: Vec<_> = (0..MOST_WAITING_FROM_ONE)
			.map(|_| {
				waiting
					.place(None, from("192.0.2.1:1000"))
					.expect("a place")
			})
			.collect();
		// Another port, or the address as IPv6 writes it, is the same address.
		for same in ["192.0.2.1:1001", "[::ffff:192.0.2.1]:1000"] {
			assert!(waiting.place(None, from(same)).is_none(), "{same}");
		}
		// Another address has places, and an IPv6 network has those of one.
		let shares = MOST_WAITING / MOST_WAITING_FROM_ONE;
		for share in 1..shares {
			for place in 0..MOST_WAITING_FROM_ONE {
				let address = format!("[2001:db8:0:{share}::{place:x}]:1000");
				held.push(waiting.place(None, from(&address)).expect("a place"));
			}
			let more = format!("[2001:db8:0:{share}:ffff::]:1000");
			assert!(waiting.place(None, from(&more)).is_none(), "{more}");
		}
		// All places are taken now, but for endpoints known, each of which has a few.
		assert!(waiting.place(None, from("192.0.2.2:1000")).is_none());
		let known: Vec<_> = (0..MOST_WAITING_OF_KNOWN)
			.map(|_| {
				waiting
					.place(Some([1; 32]), from("192.0.2.1:1000"))
					.expect("a place")
			})
			.collect();
		assert!(known.iter().all(super::WaitingPlace::is_known));
		assert!(
			waiting
				.place(Some([1; 32]), from("192.0.2.1:1000"))
				.is_none()
		);
		assert!(
			waiting
				.place(Some([2; 32]), from("192.0.2.1:1000"))
				.is_some()
		);
		// A place that ends is free again, and nothing stays once all did.
		held.pop();
		assert!(waiting.place(None, from("192.0.2.2:1000")).is_some());
		drop((held, known));
		assert!(waiting.0.lock().expect("no panic").is_empty());
	}

	#[test]
	fn an_older_program_is_told_and_known_by_its_earlier_name() {
		let (this, older) = (network(40), network(41));
		for name in [b"nibkeep/sync/2", b"nibkeep/sync/3"] {
			older.endpoint.set_alpns(vec![name.to_vec()]);
			let to_older = this.connect_at(
				older.endpoint(),
				&older.local_addresses(),
				Protocol::Sync,
				TIMEOUT,
			);
			assert!(matches!(to_older, Err(NetError::Older)));
			// And the older one, which offers its own name alone, hears at once why not.
			let closed = older.runtime.block_on(async {
				let quic = older
					.endpoint
					.connect(address(&this), name)
					.await
					.expect("connects");
				tokio::time::timeout(TIMEOUT, quic.closed()).await
			});
			assert!(newer(&closed.expect("in time")));
		}
	}

	#[test]
	fn mailboxes_are_reached_by_their_newest_name_or_their_first() {
		let relay = Network::start_mailboxes(&[44; 32], None).expect("starts");
		let device = network(45);
		let addresses = relay.local_addresses();
		let agreed = || {
			let connection = device
				.connect_at(relay.endpoint(), &addresses, Protocol::Mailbox, TIMEOUT)
				.expect("connects");
			let version = connection.mailbox_version();
			(connection.quic.alpn().to_vec(), version)
		};
		assert_eq!(agreed(), (MAILBOX.to_vec(), 2));
		// A relay that knows the first version alone.
		relay.endpoint.set_alpns(vec![MAILBOX_1.to_vec()]);
		assert_eq!(agreed(), (MAILBOX_1.to_vec(), 1));
		// And a device that does, at a relay that knows both.
		relay
			.endpoint
			.set_alpns(vec![MAILBOX.to_vec(), MAILBOX_1.to_vec()]);
		let older = device.runtime.block_on(async {
			(device.endpoint.connect(address(&relay), MAILBOX_1).await).expect("connects")
		});
		assert_eq!(older.alpn(), MAILBOX_1);
		assert!(Protocol::Mailbox.speaks(older.alpn()));
	}

	#[test]
	fn a_newer_program_is_told_by_how_it_closes() {
		let this = network(42);
		let runtime = &this.runtime;
		let later = runtime
			.block_on(
				iroh::Endpoint::builder(presets::Minimal)
					.crypto_provider(nibkeep_tls::provider())
					.secret_key(SecretKey::from_bytes(&[43; 32]))
					.alpns(vec![b"nibkeep/sync/5".to_vec(), b"nibkeep/sync/4".to_vec()])
					.bind(),
			)
			.expect("binds");
		let addresses: Vec<_> = later
			.bound_sockets()
			.into_iter()
			.filter(std::net::SocketAddr::is_ipv4)
			.map(|bound| (std::net::Ipv4Addr::LOCALHOST, bound.port()).into())
			.collect();
		let peer = *later.id().as_bytes();
		let answers = runtime.spawn(async move {
			let incoming = later.accept().await.expect("a connection");
			let quic = incoming.accept().expect("accepts").await.expect("connects");
			assert_eq!(quic.alpn(), b"nibkeep/sync/4");
			quic.close(NEWER.into(), b"a newer version");
			later.close().await;
		});
		// It closes at once, or once the first message is awaited.
		let error = match this.connect_at(peer, &addresses, Protocol::Sync, TIMEOUT) {
			Err(error) => error.to_string(),
			Ok(mut connection) => connection.receive().expect_err("no message").to_string(),
		};
		assert_eq!(error, NetError::Newer.to_string());
		runtime.block_on(answers).expect("ends");
	}

	#[test]
	fn the_names_of_this_version_come_first() {
		let names = alpns();
		assert_eq!(names.len(), 10);
		let replicas = Protocol::ALL
			.into_iter()
			.filter(|protocol| *protocol != Protocol::Mailbox);
		for (name, protocol) in names.iter().zip(replicas) {
			assert_eq!(name, protocol.alpn());
		}
		assert!(!newer(&ConnectionError::LocallyClosed));
	}
}
