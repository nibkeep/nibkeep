//! Where a replica's peers reach it over the Internet: the addresses that it states on its own
//! record in each space it holds, which count only where its own key states them
//! ([sync specification](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/sync.md#1-connections)).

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

/// The most addresses that a replica states, and that its peers read.
pub const MOST_ADDRESSES: usize = 4;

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

/// Why an entry is not an address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotAnAddress(String);

impl fmt::Display for NotAnAddress {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(
			f,
			"{:?} is not an address: give a host and a port, such as nas.example.org:53300, \
			 203.0.113.7:53300 or [2001:db8::7]:53300",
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

impl fmt::Display for Address {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match &self.host {
			Host::Ip(IpAddr::V6(ip)) => write!(f, "[{ip}]:{}", self.port),
			Host::Ip(IpAddr::V4(ip)) => write!(f, "{ip}:{}", self.port),
			Host::Name(name) => write!(f, "{name}:{}", self.port),
		}
	}
}

impl FromStr for Address {
	type Err = NotAnAddress;

	/// Reads an entry, `host:port`: a DNS name or an IPv4 address, or an IPv6 address in
	/// brackets, and a port from 1 to 65535.
	fn from_str(entry: &str) -> Result<Self, Self::Err> {
		let wrong = || NotAnAddress(entry.to_owned());
		let (host, port) = if let Some(rest) = entry.strip_prefix('[') {
			let (ip, port) = rest.split_once("]:").ok_or_else(wrong)?;
			let ip: Ipv6Addr = ip.parse().map_err(|_| wrong())?;
			(Host::Ip(IpAddr::V6(ip)), port)
		} else {
			let (host, port) = entry.rsplit_once(':').ok_or_else(wrong)?;
			let host = if let Ok(ip) = host.parse::<std::net::Ipv4Addr>() {
				Host::Ip(IpAddr::V4(ip))
			} else if is_host_name(host) {
				Host::Name(host.to_owned())
			} else {
				return Err(wrong());
			};
			(host, port)
		};
		if port.is_empty() || !port.bytes().all(|byte| byte.is_ascii_digit()) {
			return Err(wrong());
		}
		let port: u16 = port.parse().map_err(|_| wrong())?;
		if port == 0 {
			return Err(wrong());
		}
		Ok(Self { host, port })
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

/// The addresses in a statement's text: its entries that read, up to [`MOST_ADDRESSES`]. An
/// entry of another form is skipped, so that a later version can add other kinds.
#[must_use]
pub fn addresses_in(text: &str) -> Vec<Address> {
	text.split(' ')
		.filter_map(|entry| entry.parse().ok())
		.take(MOST_ADDRESSES)
		.collect()
}

/// The text that states addresses: their entries, separated by single spaces.
fn text_of(addresses: &[Address]) -> String {
	addresses
		.iter()
		.map(ToString::to_string)
		.collect::<Vec<_>>()
		.join(" ")
}

impl Library {
	/// The addresses that this replica states, as its record in the personal space holds
	/// them: where its peers reach it over the Internet.
	///
	/// # Errors
	///
	/// Returns an error if the personal space cannot be read.
	pub fn own_addresses(&self) -> Result<Vec<Address>, NodeError> {
		let key = self.replica.signing.id();
		Ok(self
			.stated_in(self.info.personal, key)?
			.map_or_default(|(_, addresses)| addresses))
	}

	/// States where this replica's peers reach it over the Internet, on its own record in
	/// every space it holds and is listed in; with none, it takes them away. Only the first
	/// [`MOST_ADDRESSES`] are stated, as peers read no more. An AI agent's replica states
	/// none. Returns in how many spaces it changed what the record says.
	///
	/// # Errors
	///
	/// Returns an error if a space cannot be read, or a change cannot be saved.
	pub fn state_addresses(
		&mut self,
		addresses: &[Address],
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<usize, NodeError> {
		let addresses = &addresses[..addresses.len().min(MOST_ADDRESSES)];
		if self.is_ai_agent()? {
			return Ok(0);
		}
		let mut changed = 0;
		for space in self.held_spaces() {
			if self.state_in(space, addresses, wall_millis, rng)? {
				changed += 1;
			}
		}
		Ok(changed)
	}

	/// Keeps what this replica states in the personal space in every other space it holds
	/// and is listed in, as one that it joined later lacks them.
	pub(crate) fn keep_addresses_in_step(
		&mut self,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<(), NodeError> {
		let key = self.replica.signing.id();
		let Some((_, own)) = self.stated_in(self.info.personal, key)? else {
			// Never stated, or taken away: other spaces may still hold what it stated there.
			for space in self.held_spaces() {
				if space != self.info.personal {
					self.state_in(space, &[], wall_millis, rng)?;
				}
			}
			return Ok(());
		};
		for space in self.held_spaces() {
			if space != self.info.personal {
				self.state_in(space, &own, wall_millis, rng)?;
			}
		}
		Ok(())
	}

	/// The addresses that the replica with this key states, in the spaces that this replica
	/// holds: of the statements that its own keys made, the latest by time. A space that
	/// cannot be read is passed over.
	#[must_use]
	pub fn addresses_of(&self, key: &VerifyingKey) -> Vec<Address> {
		let mut latest: Option<(Timestamp, Vec<Address>)> = None;
		for space in self.spaces() {
			if let Ok(Some((at, addresses))) = self.stated_in(space, key.id())
				&& latest.as_ref().is_none_or(|(before, _)| at > *before)
			{
				latest = Some((at, addresses));
			}
		}
		latest.map_or_default(|(_, addresses)| addresses)
	}

	/// The spaces that this replica holds and is not revoked in.
	fn held_spaces(&self) -> Vec<SpaceId> {
		self.spaces()
			.into_iter()
			.filter(|space| self.check_not_revoked(*space).is_ok())
			.collect()
	}

	/// The addresses that a space's record of the replica with this key states, by the
	/// replica's own keys, the latest of them with the time of its change; `None` if the
	/// space lists no such replica, or its own keys stated none there.
	fn stated_in(
		&self,
		space: SpaceId,
		key: KeyId,
	) -> Result<Option<(Timestamp, Vec<Address>)>, NodeError> {
		let open = self.space(space)?;
		let log = open.stored.log();
		let roster = log.roster(&open.keys)?;
		let Some(record) = roster.replica_of(key) else {
			return Ok(None);
		};
		let own: Vec<KeyId> = roster
			.keys_of(record)
			.iter()
			.map(VerifyingKey::id)
			.collect();
		let mut latest: Option<(Timestamp, Vec<Address>)> = None;
		for statement in log.state().current(record, &fields::ADDRESS)? {
			let Some((author, at)) = log.asserted(statement.id)? else {
				continue;
			};
			if !own.contains(&author) {
				continue;
			}
			let Some(text) = statement.value.as_text() else {
				continue;
			};
			if latest.as_ref().is_none_or(|(before, _)| at > *before) {
				latest = Some((at, addresses_in(text)));
			}
		}
		Ok(latest)
	}

	/// States addresses on this replica's record in one space, unless its own key states
	/// them there already; with none, it takes away every statement of them. Returns whether
	/// it changed what the record says. A space that does not list this replica is passed
	/// over.
	fn state_in(
		&mut self,
		space: SpaceId,
		addresses: &[Address],
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<bool, NodeError> {
		let key = self.replica.signing.id();
		let text = text_of(addresses);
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
				[] => addresses.is_empty(),
				[one] => {
					!addresses.is_empty()
						&& one.value.as_text() == Some(text.as_str())
						&& log.author_of(one.id)?.is_some_and(|author| author == key)
				}
				_ => false,
			};
			(record, current, already)
		};
		if already {
			return Ok(false);
		}
		let operation = if addresses.is_empty() {
			Operation::retract(record, current)
		} else {
			Operation::replace(
				Statement::new(
					StatementId::random(rng),
					record,
					fields::ADDRESS,
					Value::Text(text),
				),
				current,
			)
		};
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
		let shown: Vec<String> = addresses.iter().map(ToString::to_string).collect();
		assert_eq!(
			shown,
			["a.example:1", "b.example:2", "c.example:3", "d.example:4"]
		);
		assert_eq!(
			text_of(&addresses),
			"a.example:1 b.example:2 c.example:3 d.example:4"
		);
		assert_eq!(addresses_in(""), []);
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
