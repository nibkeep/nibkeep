//! Where a replica's peers reach it over the Internet: the addresses that it states on its own
//! record in each space it holds, and the relay through which they reach it, which count only
//! where its own key states them
//! ([sync specification](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/sync.md#1-connections)).

use std::collections::BTreeMap;
use std::fmt;
use std::net::{IpAddr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::str::FromStr;

use nibkeep_base::{SpaceId, StatementId};
use nibkeep_crypto::rand_core::CryptoRng;
use nibkeep_crypto::{KeyId, VerifyingKey};
use nibkeep_model::{Operation, Statement, Value, fields};
use nibkeep_time::Timestamp;

use super::Library;
use crate::NodeError;

/// The most addresses that a replica states, and that its peers read, beside one relay.
pub const MOST_ADDRESSES: usize = 4;

/// What a relay is written with: it is reached by HTTPS.
const RELAY_SCHEME: &str = "https://";

/// The port of HTTPS, which a relay's entry leaves out.
const HTTPS_PORT: u16 = 443;

/// The longest host name, as DNS allows it.
const LONGEST_NAME: usize = 253;

/// The longest label of a host name, as DNS allows it.
const LONGEST_LABEL: usize = 63;

/// Where a replica's peers reach it over the Internet: a host, by its DNS name or its IP
/// address, and a UDP port.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Address {
	host: Host,
	port: u16,
}

/// The host of an address.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Host {
	/// An IP address, version 4 or 6.
	Ip(IpAddr),
	/// A DNS name, as written.
	Name(String),
}

/// Why an entry is not an address, nor a relay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotAnAddress(String);

impl fmt::Display for NotAnAddress {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(
			f,
			"{:?} is not an address: give a host and a port, such as nas.example.org:53300, \
			 203.0.113.7:53300 or [2001:db8::7]:53300, or a relay, https:// and a host, such as \
			 https://relay.example.org or https://relay.example.org:8443",
			self.0
		)
	}
}

impl std::error::Error for NotAnAddress {}

impl Address {
	/// The UDP port.
	#[must_use]
	pub const fn port(&self) -> u16 {
		self.port
	}

	/// The host, as written: a DNS name, or an IP address without brackets.
	#[must_use]
	pub fn host(&self) -> String {
		match &self.host {
			Host::Ip(ip) => ip.to_string(),
			Host::Name(name) => name.clone(),
		}
	}

	/// The host's IP address, where it is written as one.
	pub(crate) const fn ip(&self) -> Option<IpAddr> {
		match &self.host {
			Host::Ip(ip) => Some(*ip),
			Host::Name(_) => None,
		}
	}

	/// The socket addresses that the host stands for: an IP address itself, or what the
	/// system's resolver gives for a name.
	///
	/// # Errors
	///
	/// Returns an error if the resolver cannot look the name up.
	pub fn resolve(&self) -> std::io::Result<Vec<SocketAddr>> {
		match &self.host {
			Host::Ip(ip) => Ok(vec![SocketAddr::new(*ip, self.port)]),
			Host::Name(name) => Ok((name.as_str(), self.port).to_socket_addrs()?.collect()),
		}
	}
}

impl fmt::Display for Host {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Ip(IpAddr::V6(ip)) => write!(f, "[{ip}]"),
			Self::Ip(IpAddr::V4(ip)) => write!(f, "{ip}"),
			Self::Name(name) => f.write_str(name),
		}
	}
}

impl fmt::Display for Address {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "{}:{}", self.host, self.port)
	}
}

impl FromStr for Address {
	type Err = NotAnAddress;

	/// Reads an entry, `host:port`: a DNS name or an IPv4 address, or an IPv6 address in
	/// brackets, and a port from 1 to 65535.
	fn from_str(entry: &str) -> Result<Self, Self::Err> {
		let wrong = || NotAnAddress(entry.to_owned());
		let (host, port) = host_and_port(entry).ok_or_else(wrong)?;
		Ok(Self {
			host,
			port: port.ok_or_else(wrong)?,
		})
	}
}

/// Reads a host and, after a colon, a port from 1 to 65535, if there is one: a DNS name or
/// an IPv4 address, or an IPv6 address in brackets. `None` if it does not read.
fn host_and_port(text: &str) -> Option<(Host, Option<u16>)> {
	let (host, port) = if let Some(rest) = text.strip_prefix('[') {
		let (ip, after) = rest.split_once(']')?;
		let ip: Ipv6Addr = ip.parse().ok()?;
		let port = if after.is_empty() {
			None
		} else {
			Some(after.strip_prefix(':')?)
		};
		(Host::Ip(IpAddr::V6(ip)), port)
	} else {
		let (host, port) = match text.rsplit_once(':') {
			Some((host, port)) => (host, Some(port)),
			None => (text, None),
		};
		let host = if let Ok(ip) = host.parse::<std::net::Ipv4Addr>() {
			Host::Ip(IpAddr::V4(ip))
		} else if is_host_name(host) {
			Host::Name(host.to_owned())
		} else {
			return None;
		};
		(host, port)
	};
	let port = match port {
		None => None,
		Some(port) => {
			if port.is_empty() || !port.bytes().all(|byte| byte.is_ascii_digit()) {
				return None;
			}
			Some(port.parse::<u16>().ok().filter(|port| *port != 0)?)
		}
	};
	Some((host, port))
}

/// A relay through which a replica's peers reach it, when they cannot reach it at an address:
/// a host, by its DNS name or its IP address, and the TCP port of its HTTPS, where it is not
/// 443. It runs iroh's relay protocol, and forwards what QUIC sends, sealed.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Relay {
	host: Host,
	/// The port, where it is not 443.
	port: Option<u16>,
}

impl Relay {
	/// The host, as written: a DNS name, or an IP address without brackets.
	#[must_use]
	pub fn host(&self) -> String {
		match &self.host {
			Host::Ip(ip) => ip.to_string(),
			Host::Name(name) => name.clone(),
		}
	}

	/// The TCP port of its HTTPS.
	#[must_use]
	pub fn port(&self) -> u16 {
		self.port.unwrap_or(HTTPS_PORT)
	}
}

impl fmt::Display for Relay {
	/// `https://` and the host, with the port after a colon where it is not 443.
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "{RELAY_SCHEME}{}", self.host)?;
		if let Some(port) = self.port {
			write!(f, ":{port}")?;
		}
		Ok(())
	}
}

impl FromStr for Relay {
	type Err = NotAnAddress;

	/// Reads an entry, `https://host` or `https://host:port`, with no path: a DNS name or an
	/// IPv4 address, or an IPv6 address in brackets, and a port from 1 to 65535. The relay
	/// must also read as iroh reads it, so that no relay is stated that a network refuses.
	fn from_str(entry: &str) -> Result<Self, Self::Err> {
		let wrong = || NotAnAddress(entry.to_owned());
		let rest = entry.strip_prefix(RELAY_SCHEME).ok_or_else(wrong)?;
		let (host, port) = host_and_port(rest).ok_or_else(wrong)?;
		let relay = Self {
			host,
			port: port.filter(|port| *port != HTTPS_PORT),
		};
		if !nibkeep_net::reads_as_relay(&relay.to_string()) {
			return Err(wrong());
		}
		Ok(relay)
	}
}

/// An entry of a statement of where a replica's peers reach it: an address, or a relay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Entry {
	/// A host and a UDP port, where the replica takes connections itself.
	Address(Address),
	/// A relay, through which its peers reach it.
	Relay(Relay),
}

impl FromStr for Entry {
	type Err = NotAnAddress;

	/// Reads an address, `host:port`, or a relay, `https://host` or `https://host:port`.
	fn from_str(entry: &str) -> Result<Self, Self::Err> {
		if entry.starts_with(RELAY_SCHEME) {
			entry.parse().map(Self::Relay)
		} else {
			entry.parse().map(Self::Address)
		}
	}
}

impl fmt::Display for Entry {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Address(address) => address.fmt(f),
			Self::Relay(relay) => relay.fmt(f),
		}
	}
}

/// Where a replica's peers reach it over the Internet, as it states it: up to
/// [`MOST_ADDRESSES`] addresses, where it takes connections itself, and at most one relay.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Addresses {
	/// The addresses where it takes connections itself.
	pub direct: Vec<Address>,
	/// The relay through which its peers reach it.
	pub relay: Option<Relay>,
}

impl Addresses {
	/// Whether it states no address, nor a relay.
	#[must_use]
	pub fn is_empty(&self) -> bool {
		self.direct.is_empty() && self.relay.is_none()
	}

	/// Its entries: the addresses, then the relay.
	#[must_use]
	pub fn entries(&self) -> Vec<Entry> {
		self.direct
			.iter()
			.cloned()
			.map(Entry::Address)
			.chain(self.relay.clone().map(Entry::Relay))
			.collect()
	}

	/// The addresses and the relay that `entries` give.
	///
	/// # Errors
	///
	/// Returns the entries again if they give more than [`MOST_ADDRESSES`] addresses, or more
	/// than one relay.
	pub fn from_entries(entries: Vec<Entry>) -> Result<Self, Vec<Entry>> {
		let mut addresses = Self::default();
		let mut relays = 0;
		for entry in &entries {
			match entry {
				Entry::Address(address) => addresses.direct.push(address.clone()),
				Entry::Relay(relay) => {
					relays += 1;
					addresses.relay = Some(relay.clone());
				}
			}
		}
		if addresses.direct.len() > MOST_ADDRESSES || relays > 1 {
			return Err(entries);
		}
		Ok(addresses)
	}
}

impl fmt::Display for Addresses {
	/// The text that states them: their entries, separated by single spaces.
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		let entries: Vec<String> = self.entries().iter().map(ToString::to_string).collect();
		f.write_str(&entries.join(" "))
	}
}

/// Whether a text is a DNS name: labels of letters, digits and hyphens, none starting or
/// ending with a hyphen, and not all digits, so that no IPv4 address that does not read is
/// taken for a name.
fn is_host_name(host: &str) -> bool {
	let host = host.strip_suffix('.').unwrap_or(host);
	!host.is_empty()
		&& host.len() <= LONGEST_NAME
		&& host.split('.').all(|label| {
			!label.is_empty()
				&& label.len() <= LONGEST_LABEL
				&& label
					.bytes()
					.all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
				&& !label.starts_with('-')
				&& !label.ends_with('-')
		})
		&& !host
			.split('.')
			.all(|label| label.bytes().all(|byte| byte.is_ascii_digit()))
}

/// The addresses in a statement's text: its entries that read, up to [`MOST_ADDRESSES`]
/// addresses and the first relay. An entry of another form is skipped, so that a later
/// version can add other kinds.
#[must_use]
pub fn addresses_in(text: &str) -> Addresses {
	first_entries(text.split(' ').filter_map(|entry| entry.parse().ok()))
}

/// The first [`MOST_ADDRESSES`] addresses of `entries`, and the first relay; the rest are
/// skipped, as readers of a statement or a link skip them.
pub(crate) fn first_entries(entries: impl IntoIterator<Item = Entry>) -> Addresses {
	let mut addresses = Addresses::default();
	for entry in entries {
		match entry {
			Entry::Address(address) if addresses.direct.len() < MOST_ADDRESSES => {
				addresses.direct.push(address);
			}
			Entry::Relay(relay) if addresses.relay.is_none() => addresses.relay = Some(relay),
			_ => {}
		}
	}
	addresses
}

/// What a replica's own keys state of its addresses in one space, the latest of it: when,
/// and the statement's text as it stands, entries of other kinds included.
type Stated = (Timestamp, String);

impl Library {
	/// The addresses that this replica states, and its relay: of the statements that its own
	/// key made in the spaces that it holds, the latest. Where its peers reach it over the
	/// Internet.
	///
	/// # Errors
	///
	/// Returns an error if the personal space cannot be read.
	pub fn own_addresses(&self) -> Result<Addresses, NodeError> {
		Ok(self
			.own_statement()?
			.map_or_default(|(_, text)| addresses_in(&text)))
	}

	/// States where this replica's peers reach it over the Internet, its addresses and its
	/// relay, on its own record in every space it holds and is listed in; with none, an empty
	/// text, which takes them away, as the latest statement stands. Only the first
	/// [`MOST_ADDRESSES`] addresses are stated, as peers read no more. An AI agent's replica
	/// states none. Returns in how many spaces it changed what the record says.
	///
	/// # Errors
	///
	/// Returns an error if a space cannot be read, or a change cannot be saved; the spaces
	/// after it are stated all the same.
	pub fn state_addresses(
		&mut self,
		addresses: &Addresses,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<usize, NodeError> {
		if self.is_ai_agent()? {
			return Ok(0);
		}
		let stated = Addresses {
			direct: addresses.direct[..addresses.direct.len().min(MOST_ADDRESSES)].to_vec(),
			relay: addresses.relay.clone(),
		};
		self.state_everywhere(&stated.to_string(), wall_millis, rng)
	}

	/// Keeps the statement of this replica's addresses alike in every space it holds and is
	/// listed in: the latest that its own key made in any of them. So a space that it took
	/// later states them too, and one where another replica wrote over its statement states
	/// them again. A replica that never stated any writes nothing.
	pub(crate) fn keep_addresses_in_step(
		&mut self,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<(), NodeError> {
		if self.is_ai_agent()? {
			return Ok(());
		}
		if let Some((_, text)) = self.own_statement()? {
			self.state_everywhere(&text, wall_millis, rng)?;
		}
		Ok(())
	}

	/// The addresses that the replica with this key states, and its relay, in the spaces
	/// that this replica holds: of the statements that its own keys made, the latest by time.
	#[must_use]
	pub fn addresses_of(&self, key: &VerifyingKey) -> Addresses {
		self.addresses_by_key(&[key.id()])
			.remove(&key.id())
			.unwrap_or_default()
	}

	/// The addresses that the replicas with these keys state, as [`Library::addresses_of`]
	/// says, reading each space once. A space that cannot be read, or where the key is
	/// revoked, is passed over.
	pub(crate) fn addresses_by_key(&self, keys: &[KeyId]) -> BTreeMap<KeyId, Addresses> {
		let mut latest: BTreeMap<KeyId, Stated> = BTreeMap::new();
		for space in self.spaces() {
			let Ok(stated) = self.stated_by(space, keys, true) else {
				continue;
			};
			for (key, (at, text)) in stated {
				if latest.get(&key).is_none_or(|(before, _)| at > *before) {
					latest.insert(key, (at, text));
				}
			}
		}
		latest
			.into_iter()
			.map(|(key, (_, text))| (key, addresses_in(&text)))
			.collect()
	}

	/// The relay that the newest statement of the user's other replicas in the personal
	/// space names, among those that name one, as a link names it. AI agents' replicas are
	/// not the user's other replicas here, as in the specification's spaces, so that an
	/// agent's replica puts no relay of its own into a person's links.
	///
	/// # Errors
	///
	/// Returns an error if the personal space cannot be read.
	pub(crate) fn relay_of_others(&self) -> Result<Option<Relay>, NodeError> {
		let own = self.replica.signing.id();
		let keys: Vec<KeyId> = self
			.replicas()?
			.iter()
			.filter(|replica| !replica.this && !replica.revoked && !replica.ai_agent)
			.filter_map(|replica| replica.signing.as_ref().map(VerifyingKey::id))
			.filter(|key| *key != own)
			.collect();
		let mut newest: Option<(Timestamp, Relay)> = None;
		for (at, text) in self
			.stated_by(self.info.personal, &keys, true)?
			.into_values()
		{
			let Some(relay) = addresses_in(&text).relay else {
				continue;
			};
			if newest.as_ref().is_none_or(|(before, _)| at > *before) {
				newest = Some((at, relay));
			}
		}
		Ok(newest.map(|(_, relay)| relay))
	}

	/// The latest statement of this replica's addresses that its own key made, in the
	/// spaces that it holds and is not revoked in.
	fn own_statement(&self) -> Result<Option<Stated>, NodeError> {
		let key = self.replica.signing.id();
		let mut latest: Option<Stated> = None;
		for space in self.held_spaces() {
			// The personal space must be read; another that cannot be, is passed over.
			let stated = match self.stated_by(space, &[key], false) {
				Ok(stated) => stated,
				Err(error) if space == self.info.personal => return Err(error),
				Err(_) => continue,
			};
			if let Some((at, text)) = stated.into_values().next()
				&& latest.as_ref().is_none_or(|(before, _)| at > *before)
			{
				latest = Some((at, text));
			}
		}
		Ok(latest)
	}

	/// States `text` on this replica's record in every space it holds, where its own key
	/// does not state it already. Returns in how many it changed the record; a space that
	/// fails stops none after it, and its error is returned once all were tried.
	fn state_everywhere(
		&mut self,
		text: &str,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<usize, NodeError> {
		let mut changed = 0;
		let mut failed = None;
		for space in self.held_spaces() {
			match self.state_in(space, text, wall_millis, rng) {
				Ok(true) => changed += 1,
				Ok(false) => {}
				Err(error) => {
					failed.get_or_insert(error);
				}
			}
		}
		failed.map_or(Ok(changed), Err)
	}

	/// The spaces that this replica holds and is not revoked in.
	pub(crate) fn held_spaces(&self) -> Vec<SpaceId> {
		self.spaces()
			.into_iter()
			.filter(|space| self.check_not_revoked(*space).is_ok())
			.collect()
	}

	/// What a space's records of the replicas with these keys state of their addresses, by
	/// each replica's own keys: the latest statement of each, with the time of its change.
	/// A key that the space does not list, or whose own keys stated none there, is not in
	/// it; nor, if `unrevoked`, one that the space revoked.
	fn stated_by(
		&self,
		space: SpaceId,
		keys: &[KeyId],
		unrevoked: bool,
	) -> Result<BTreeMap<KeyId, Stated>, NodeError> {
		let open = self.space(space)?;
		let log = open.stored.log();
		let roster = log.roster(&open.keys)?;
		let mut stated = BTreeMap::new();
		for key in keys {
			let Some(record) = roster.replica_of(*key) else {
				continue;
			};
			if unrevoked && log.is_revoked(*key, &open.keys)? {
				continue;
			}
			let own: Vec<KeyId> = roster
				.keys_of(record)
				.iter()
				.map(VerifyingKey::id)
				.collect();
			let mut latest: Option<Stated> = None;
			for statement in log.state().current(record, &fields::ADDRESS)? {
				let Some((author, at)) = log.asserted(statement.id)? else {
					continue;
				};
				let Some(text) = statement.value.as_text() else {
					continue;
				};
				if own.contains(&author) && latest.as_ref().is_none_or(|(before, _)| at > *before) {
					latest = Some((at, text.to_owned()));
				}
			}
			if let Some(latest) = latest {
				stated.insert(*key, latest);
			}
		}
		Ok(stated)
	}

	/// States `text` on this replica's record in one space, in place of what the record
	/// states there, unless its own key states exactly that already, or the text is empty
	/// and nothing is stated. Returns whether it changed what the record says. A space that
	/// does not list this replica is passed over.
	fn state_in(
		&mut self,
		space: SpaceId,
		text: &str,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<bool, NodeError> {
		let key = self.replica.signing.id();
		let (record, current, already) = {
			let open = self.space(space)?;
			let log = open.stored.log();
			let roster = log.roster(&open.keys)?;
			let Some(record) = roster.replica_of(key) else {
				return Ok(false);
			};
			let stated = log.state().current(record, &fields::ADDRESS)?;
			let current: Vec<StatementId> = stated.iter().map(|statement| statement.id).collect();
			let already = match &stated[..] {
				[] => text.is_empty(),
				[one] => {
					one.value.as_text() == Some(text)
						&& log.author_of(one.id)?.is_some_and(|author| author == key)
				}
				_ => false,
			};
			(record, current, already)
		};
		if already {
			return Ok(false);
		}
		let operation = Operation::replace(
			Statement::new(
				StatementId::random(rng),
				record,
				fields::ADDRESS,
				Value::Text(text.to_owned()),
			),
			current,
		);
		self.commit(space, vec![operation], wall_millis, rng)?;
		Ok(true)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn entries_read_as_the_specification_says() {
		for (entry, shown) in [
			("nas.example.org:53300", "nas.example.org:53300"),
			("203.0.113.7:53300", "203.0.113.7:53300"),
			("[2001:db8::7]:53300", "[2001:db8::7]:53300"),
			("nas:1", "nas:1"),
			("home.example.org.:65535", "home.example.org.:65535"),
		] {
			let address: Address = entry.parse().expect(entry);
			assert_eq!(address.to_string(), shown);
		}
		for wrong in [
			"",
			"nas.example.org",
			"nas.example.org:",
			"nas.example.org:0",
			"nas.example.org:65536",
			"nas.example.org:+80",
			"2001:db8::7:53300",
			"[2001:db8::7]53300",
			"[nas]:53300",
			"-nas:53300",
			"nas-:53300",
			"na_s:53300",
			"300.1.1.1:53300",
			"relay:https://relay.example.org",
			"nas..example.org:53300",
		] {
			assert!(wrong.parse::<Address>().is_err(), "{wrong:?}");
		}
	}

	#[test]
	fn a_statement_gives_at_most_four_and_skips_what_does_not_read() {
		let addresses = addresses_in(
			"a.example:1 relay:https://relay.example.org b.example:2 c.example:3 d.example:4 \
			 e.example:5",
		);
		let shown: Vec<String> = addresses.direct.iter().map(ToString::to_string).collect();
		assert_eq!(
			shown,
			["a.example:1", "b.example:2", "c.example:3", "d.example:4"]
		);
		assert_eq!(addresses.relay, None);
		assert_eq!(
			addresses.to_string(),
			"a.example:1 b.example:2 c.example:3 d.example:4"
		);
		assert_eq!(addresses_in(""), Addresses::default());
		assert!(addresses_in("").is_empty());
	}

	#[test]
	fn relays_read_as_the_specification_says() {
		for (entry, shown, port) in [
			(
				"https://relay.example.org",
				"https://relay.example.org",
				443,
			),
			(
				"https://relay.example.org:8443",
				"https://relay.example.org:8443",
				8443,
			),
			(
				"https://relay.example.org:443",
				"https://relay.example.org",
				443,
			),
			("https://203.0.113.9", "https://203.0.113.9", 443),
			(
				"https://[2001:db8::9]:8443",
				"https://[2001:db8::9]:8443",
				8443,
			),
			("https://localhost:1", "https://localhost:1", 1),
		] {
			let relay: Relay = entry.parse().expect(entry);
			assert_eq!(relay.to_string(), shown);
			assert_eq!(relay.port(), port);
			assert_eq!(entry.parse::<Entry>(), Ok(Entry::Relay(relay)));
		}
		for wrong in [
			"",
			"https://",
			"http://relay.example.org",
			"relay.example.org",
			"https://relay.example.org/",
			"https://relay.example.org/relay",
			"https://relay.example.org?x=1",
			"https://user@relay.example.org",
			"https://relay.example.org:0",
			"https://relay.example.org:65536",
			"https://relay.example.org:",
			"https://[relay]:443",
			"https://[2001:db8::9]443",
			"HTTPS://relay.example.org",
			// Hosts that URLs refuse, or read as an IP address, as iroh would.
			"https://relay.123",
			"https://nas.example.0x1",
			"https://0x7f.1",
			"https://xn--a.example.org",
		] {
			assert!(wrong.parse::<Relay>().is_err(), "{wrong:?}");
			assert_eq!(addresses_in(wrong), Addresses::default(), "{wrong:?}");
		}
		assert!("https://relay.example.org".parse::<Address>().is_err());
	}

	#[test]
	fn a_statement_gives_the_first_relay_beside_its_addresses() {
		let addresses = addresses_in(
			"https://one.example.org a.example:1 https://two.example.org:8443 b.example:2",
		);
		assert_eq!(
			addresses.to_string(),
			"a.example:1 b.example:2 https://one.example.org"
		);
		let relay = addresses_in("https://two.example.org:8443");
		assert_eq!(relay.direct, Vec::new());
		assert!(!relay.is_empty());
		assert_eq!(
			relay.relay.map(|relay| relay.to_string()).as_deref(),
			Some("https://two.example.org:8443")
		);
	}

	#[test]
	fn entries_give_at_most_four_addresses_and_one_relay() {
		let entries = |text: &str| -> Vec<Entry> {
			text.split(' ')
				.map(|entry| entry.parse().expect(entry))
				.collect()
		};
		let given = Addresses::from_entries(entries(
			"https://relay.example.org a.example:1 b.example:2 c.example:3 d.example:4",
		))
		.expect("reads");
		assert_eq!(given.direct.len(), 4);
		assert_eq!(
			given.to_string(),
			"a.example:1 b.example:2 c.example:3 d.example:4 https://relay.example.org"
		);
		assert!(
			Addresses::from_entries(entries(
				"a.example:1 b.example:2 c.example:3 d.example:4 e.example:5"
			))
			.is_err()
		);
		assert!(
			Addresses::from_entries(entries("https://one.example.org https://two.example.org"))
				.is_err()
		);
	}

	#[test]
	fn an_ip_address_resolves_to_itself() {
		let address: Address = "203.0.113.7:53300".parse().expect("an address");
		assert_eq!(
			address.resolve().expect("no lookup"),
			["203.0.113.7:53300"
				.parse::<SocketAddr>()
				.expect("a socket address")]
		);
	}
}
