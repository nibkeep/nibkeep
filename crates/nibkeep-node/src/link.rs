//! Links to pair a device and to invite a user away from the home network
//! ([sync, sections 2 and 7](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/sync.md#2-pairing)):
//! `nibkeep:pair/ENDPOINT?at=ENTRY&at=ENTRY` and `nibkeep:invite/…`, which name the
//! endpoint of the device that shows a code, and where it is reached, and may carry a guest
//! pass for its relay ([Mailboxes](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/mailbox.md#7-guest-passes)).
//! A link never holds the code.

use std::fmt;
use std::str::FromStr;

use nibkeep_net::Network;
use nibkeep_sync::mailbox::GuestLink;

use crate::library::addresses::first_entries;
use crate::{Addresses, Entry, Library, NodeError, Relay};

/// What every link starts with.
const SCHEME: &str = "nibkeep:";

/// What a link is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkKind {
	/// Pairing a new device of the person's, as `nib init --join` does.
	Pair,
	/// Joining a space by an invitation, as `nib space join` does.
	Invite,
}

impl LinkKind {
	/// Its name in a link.
	const fn name(self) -> &'static str {
		match self {
			Self::Pair => "pair",
			Self::Invite => "invite",
		}
	}
}

/// A link: the endpoint of the device that shows a code, and where it is reached, its
/// addresses and a relay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
	/// What it is for.
	pub kind: LinkKind,
	/// The endpoint ID of the device that shows the code.
	pub endpoint: [u8; 32],
	/// Where it is reached: at least one entry.
	pub addresses: Addresses,
	/// A guest pass for its relay, which the joiner presents to the relay's mailbox endpoint
	/// before it connects through the relay, so that a relay that forwards only for those
	/// that it knows forwards for it.
	pub guest: Option<GuestLink>,
}

/// What was given as a link is none.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotALink(String);

impl fmt::Display for NotALink {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(
			f,
			"{:?} is not a link of NibKeep: give the link that the device that shows the code \
			 shows beside it, which starts with nibkeep:pair/ or nibkeep:invite/",
			self.0
		)
	}
}

impl std::error::Error for NotALink {}

impl fmt::Display for Link {
	/// The link: its endpoint in z-base-32, then each entry as `at`, and its guest pass as
	/// `guest`, percent-encoded.
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(
			f,
			"{SCHEME}{}/{}",
			self.kind.name(),
			nibkeep_net::endpoint_text(&self.endpoint)
		)?;
		for (n, entry) in self.addresses.entries().iter().enumerate() {
			let before = if n == 0 { '?' } else { '&' };
			write!(f, "{before}at={}", encode(&entry.to_string()))?;
		}
		if let Some(guest) = &self.guest {
			write!(f, "&guest={}", encode(&guest.to_string()))?;
		}
		Ok(())
	}
}

impl FromStr for Link {
	type Err = NotALink;

	/// Reads a link. Other parameters are skipped, and so are entries of another form, the
	/// addresses after the fourth and the relays after the first, and guest passes of another
	/// form and after the first; a link with no entry left is none.
	fn from_str(text: &str) -> Result<Self, Self::Err> {
		let wrong = || NotALink(text.to_owned());
		let rest = text.strip_prefix(SCHEME).ok_or_else(wrong)?;
		let (kind, rest) = if let Some(rest) = rest.strip_prefix("pair/") {
			(LinkKind::Pair, rest)
		} else if let Some(rest) = rest.strip_prefix("invite/") {
			(LinkKind::Invite, rest)
		} else {
			return Err(wrong());
		};
		let (endpoint, query) = rest.split_once('?').unwrap_or((rest, ""));
		let endpoint = nibkeep_net::endpoint_from_text(endpoint).ok_or_else(wrong)?;
		let entries = query
			.split('&')
			.filter_map(|parameter| parameter.strip_prefix("at="))
			.filter_map(decode)
			.filter_map(|entry| entry.parse::<Entry>().ok());
		let addresses = first_entries(entries);
		if addresses.is_empty() {
			return Err(wrong());
		}
		let guest = query
			.split('&')
			.filter_map(|parameter| parameter.strip_prefix("guest="))
			.filter_map(decode)
			.find_map(|guest| guest.parse::<GuestLink>().ok());
		Ok(Self {
			kind,
			endpoint,
			addresses,
			guest,
		})
	}
}

/// Whether a byte stays as it is in an entry of a link: one that a URI's query allows and
/// that does not end a parameter.
const fn plain(byte: u8) -> bool {
	byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b':' | b'/')
}

/// An entry percent-encoded for a link ([RFC 3986](https://www.rfc-editor.org/rfc/rfc3986.html#section-2.1)).
fn encode(entry: &str) -> String {
	let mut encoded = String::with_capacity(entry.len());
	for byte in entry.bytes() {
		if plain(byte) {
			encoded.push(char::from(byte));
		} else {
			const HEX: &[u8; 16] = b"0123456789ABCDEF";
			encoded.push('%');
			encoded.push(char::from(HEX[usize::from(byte >> 4)]));
			encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
		}
	}
	encoded
}

/// A percent-encoded entry of a link, decoded; `None` if it does not decode to UTF-8.
fn decode(encoded: &str) -> Option<String> {
	let bytes = encoded.as_bytes();
	let mut decoded = Vec::with_capacity(bytes.len());
	let mut n = 0;
	while n < bytes.len() {
		if bytes[n] == b'%' {
			let hex = encoded.get(n + 1..n + 3)?;
			decoded.push(u8::from_str_radix(hex, 16).ok()?);
			n += 3;
		} else {
			decoded.push(bytes[n]);
			n += 1;
		}
	}
	String::from_utf8(decoded).ok()
}

impl Library {
	/// The link that this replica shows beside a code of `kind`: its endpoint, the addresses
	/// that it states, and a relay: `relay` if one is given, or else its own, or else the
	/// one that the newest statement of the user's other replicas in the personal space
	/// names, among those that name one.
	///
	/// # Errors
	///
	/// Returns [`NodeError::NoLink`] if that gives no address and no relay, and an error if
	/// the personal space cannot be read.
	pub fn link_for(&self, kind: LinkKind, relay: Option<Relay>) -> Result<Link, NodeError> {
		let mut addresses = self.own_addresses()?;
		if relay.is_some() {
			addresses.relay = relay;
		} else if addresses.relay.is_none() {
			addresses.relay = self.relay_of_others()?;
		}
		if addresses.is_empty() {
			return Err(NodeError::NoLink);
		}
		Ok(Link {
			kind,
			endpoint: self.endpoint(),
			addresses,
			guest: None,
		})
	}
}

/// The link that this replica shows beside a code of `kind`, as [`Library::link_for`] makes
/// it, with a guest pass for its relay if the relay is on the host of a mailbox that it uses,
/// asked of that mailbox over `network` ([`crate::guest_pass_for`]). A pass that cannot be had
/// leaves the link without one, as a relay that forwards for all needs none.
///
/// # Errors
///
/// The errors of [`Library::link_for`].
pub fn link_with_guest(
	library: &mut Library,
	network: &Network,
	(kind, relay): (LinkKind, Option<Relay>),
	now: &dyn Fn() -> u64,
) -> Result<Link, NodeError> {
	let mut link = library.link_for(kind, relay)?;
	give_guest_pass(library, network, &mut link, now);
	Ok(link)
}

/// Puts in `link` a guest pass for its relay, as [`link_with_guest`] does, if the relay is on
/// the host of a mailbox that this replica uses ([`Library::has_mailbox_on`]); a pass that
/// cannot be had leaves the link as it is.
pub fn give_guest_pass(
	library: &mut Library,
	network: &Network,
	link: &mut Link,
	now: &dyn Fn() -> u64,
) {
	if let Some(relay) = link.addresses.relay.clone()
		&& let Ok(Some(guest)) = crate::guest_pass_for(library, network, &relay, now)
	{
		link.guest = Some(guest);
	}
}

/// Has `network`, the endpoint of the device that shows a code, keep a connection to the
/// link's relay as its home relay while it waits, so that the joiner reaches it there.
///
/// # Errors
///
/// Returns an error if the relay does not read as one.
pub fn keep_link_relay(network: &Network, link: &Link) -> Result<(), NodeError> {
	if let Some(relay) = &link.addresses.relay {
		network.set_relay(Some(&relay.to_string()))?;
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;

	/// An endpoint ID that is a point of Ed25519: the public key of a secret of sevens.
	fn endpoint() -> [u8; 32] {
		nibkeep_net::endpoint_of(&[7; 32])
	}

	#[test]
	fn links_read_as_the_specification_says() {
		let endpoint = endpoint();
		let z32 = nibkeep_net::endpoint_text(&endpoint);
		assert_eq!(z32.len(), 52);
		let link = Link {
			kind: LinkKind::Pair,
			endpoint,
			addresses: crate::addresses_in(
				"[2001:db8::7]:53300 nas.example.org:53300 https://relay.example.org:8443",
			),
			guest: None,
		};
		let shown = link.to_string();
		assert_eq!(
			shown,
			format!(
				"nibkeep:pair/{z32}?at=%5B2001:db8::7%5D:53300&at=nas.example.org:53300\
				 &at=https://relay.example.org:8443"
			)
		);
		assert_eq!(shown.parse::<Link>(), Ok(link.clone()));
		// Capitals, other parameters, entries of other forms, and the relays after the
		// first are skipped; so are addresses after the fourth.
		let read: Link = format!(
			"nibkeep:invite/{}?v=2&at=https://one.example.org&at=ftp://x&at=https://two.example.org\
			 &at=a.example:1&at=b.example:2&at=c.example:3&at=d.example:4&at=e.example:5&at=%ZZ",
			z32.to_uppercase()
		)
		.parse()
		.expect("reads");
		assert_eq!(read.kind, LinkKind::Invite);
		assert_eq!(read.endpoint, endpoint);
		assert_eq!(
			read.addresses.to_string(),
			"a.example:1 b.example:2 c.example:3 d.example:4 https://one.example.org"
		);
		for wrong in [
			String::new(),
			format!("nibkeep:pair/{z32}"),
			format!("nibkeep:pair/{z32}?at=ftp://x"),
			format!("nibkeep:other/{z32}?at=a.example:1"),
			format!("https://pair/{z32}?at=a.example:1"),
			"nibkeep:pair/nothing?at=a.example:1".to_owned(),
		] {
			assert!(wrong.parse::<Link>().is_err(), "{wrong}");
		}
	}

	#[test]
	fn a_link_carries_a_guest_pass() {
		let endpoint = endpoint();
		let z32 = nibkeep_net::endpoint_text(&endpoint);
		let guest = GuestLink {
			relay: nibkeep_net::endpoint_of(&[8; 32]),
			at: "[2001:db8::8]:53340".to_owned(),
			pass: [5; 16],
		};
		let link = Link {
			kind: LinkKind::Invite,
			endpoint,
			addresses: crate::addresses_in("https://relay.example.org"),
			guest: Some(guest.clone()),
		};
		let shown = link.to_string();
		let relay = nibkeep_net::endpoint_text(&guest.relay);
		assert_eq!(
			shown,
			format!(
				"nibkeep:invite/{z32}?at=https://relay.example.org\
				 &guest={relay}%40%5B2001:db8::8%5D:53340/BQUFBQUFBQUFBQUFBQUFBQ"
			)
		);
		assert_eq!(shown.parse::<Link>(), Ok(link.clone()));
		// A pass of another form is skipped, and so is one after the first.
		let read: Link =
			format!("{shown}&guest=nothing&guest={relay}%40b.example:1/AAAAAAAAAAAAAAAAAAAAAA")
				.parse()
				.expect("reads");
		assert_eq!(read, link);
		let read: Link = format!("nibkeep:invite/{z32}?at=https://relay.example.org&guest=nothing")
			.parse()
			.expect("reads");
		assert_eq!(read.guest, None);
	}
}
