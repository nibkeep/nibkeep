//! Tokens that open a mailbox, the links that carry them, and guest passes in links
//! ([Mailboxes, sections 3 and 7](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/mailbox.md#3-tokens-and-links)).

use std::fmt;
use std::str::FromStr;

use base64ct::{Base64UrlUnpadded, Encoding};
use nibkeep_base::MailboxId;
use nibkeep_base::cbor::{self, FromCbor, ToCbor, Value};
use nibkeep_crypto::{Ed25519Key, Ed25519Signature, Ed25519SigningKey};

/// The context of a token's signature.
pub const TOKEN_CONTEXT: &str = "nibkeep 2026-12 mailbox token";

/// What every link starts with.
const SCHEME: &str = "nibkeep:";

/// Signed data that opens a mailbox once: the canonical encoding of
/// `[1, mailbox, storage, expires, signature]`, which the relay's operator makes and gives,
/// as a [`MailboxLink`], to the person who is to own the mailbox.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Token {
	/// The mailbox, which the relay drew as it made the token.
	pub mailbox: MailboxId,
	/// The mailbox's storage limit, in bytes.
	pub storage: u64,
	/// The milliseconds since 1970 after which the token opens nothing.
	pub expires: u64,
	/// The relay's signature, by its endpoint key, of the rest.
	pub signature: Ed25519Signature,
}

impl Token {
	/// A token signed by `relay`, the relay's endpoint key.
	#[must_use]
	pub fn sign(relay: &Ed25519SigningKey, mailbox: MailboxId, storage: u64, expires: u64) -> Self {
		Self {
			mailbox,
			storage,
			expires,
			signature: relay.sign(TOKEN_CONTEXT, &signed(mailbox, storage, expires)),
		}
	}

	/// Whether the token's signature is that of the relay whose endpoint ID is `relay`. Its
	/// time is not checked here.
	#[must_use]
	pub fn verify(&self, relay: &[u8; 32]) -> bool {
		Ed25519Key::from_bytes(relay).is_some_and(|key| {
			key.verify(
				TOKEN_CONTEXT,
				&signed(self.mailbox, self.storage, self.expires),
				&self.signature,
			)
			.is_ok()
		})
	}

	/// The token's canonical encoding.
	#[must_use]
	pub fn to_bytes(&self) -> Vec<u8> {
		cbor::encode(&Value::Array(vec![
			1_u8.to_cbor(),
			self.mailbox.to_cbor(),
			self.storage.to_cbor(),
			self.expires.to_cbor(),
			self.signature.to_cbor(),
		]))
	}

	/// The token that `bytes` encode canonically, or `None` if they encode none. Its signature
	/// is not checked here.
	#[must_use]
	pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
		let Value::Array(items) = cbor::decode(bytes).ok()? else {
			return None;
		};
		let [version, mailbox, storage, expires, signature] = items.as_slice() else {
			return None;
		};
		if u8::from_cbor(version).ok()? != 1 {
			return None;
		}
		Some(Self {
			mailbox: MailboxId::from_cbor(mailbox).ok()?,
			storage: u64::from_cbor(storage).ok()?,
			expires: u64::from_cbor(expires).ok()?,
			signature: Ed25519Signature::from_cbor(signature).ok()?,
		})
	}
}

impl fmt::Debug for Token {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		// A token is a secret until it is used: whoever presents it first owns the mailbox.
		f.debug_struct("Token")
			.field("mailbox", &self.mailbox)
			.field("storage", &self.storage)
			.field("expires", &self.expires)
			.finish_non_exhaustive()
	}
}

/// What the relay signs in a token: the canonical encoding of
/// `[1, mailbox, storage, expires]`.
fn signed(mailbox: MailboxId, storage: u64, expires: u64) -> Vec<u8> {
	cbor::encode(&Value::Array(vec![
		1_u8.to_cbor(),
		mailbox.to_cbor(),
		storage.to_cbor(),
		expires.to_cbor(),
	]))
}

/// A link that opens a mailbox: `nibkeep:mailbox/ENDPOINT?at=ENTRY&token=TOKEN`, with the
/// relay's endpoint ID in z-base-32, the host and port of its mailbox endpoint, and the token
/// in base64url without padding. A reader skips other parameters.
#[derive(Clone, PartialEq, Eq)]
pub struct MailboxLink {
	/// The relay's endpoint ID.
	pub relay: [u8; 32],
	/// The host and port of the relay's mailbox endpoint, an address as a replica states one;
	/// whoever reads the link checks it as one.
	pub at: String,
	/// The token.
	pub token: Token,
}

impl fmt::Display for MailboxLink {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(
			f,
			"{SCHEME}mailbox/{}?at={}&token={}",
			z_base_32(&self.relay),
			percent_encoded(&self.at),
			Base64UrlUnpadded::encode_string(&self.token.to_bytes()),
		)
	}
}

impl fmt::Debug for MailboxLink {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("MailboxLink")
			.field("relay", &z_base_32(&self.relay))
			.field("at", &self.at)
			.field("token", &self.token)
			.finish()
	}
}

/// Text that is no link of the kind read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("not a link of NibKeep's of this kind")]
pub struct NotALink;

impl FromStr for MailboxLink {
	type Err = NotALink;

	fn from_str(text: &str) -> Result<Self, Self::Err> {
		let rest = text
			.strip_prefix(SCHEME)
			.and_then(|rest| rest.strip_prefix("mailbox/"))
			.ok_or(NotALink)?;
		let (endpoint, query) = rest.split_once('?').ok_or(NotALink)?;
		let relay = from_z_base_32(endpoint).ok_or(NotALink)?;
		let (mut at, mut token) = (None, None);
		for parameter in query.split('&') {
			if let Some(value) = parameter.strip_prefix("at=") {
				at = at.or(Some(percent_decoded(value).ok_or(NotALink)?));
			} else if let Some(value) = parameter.strip_prefix("token=") {
				let bytes = Base64UrlUnpadded::decode_vec(value).map_err(|_| NotALink)?;
				token = token.or(Some(Token::from_bytes(&bytes).ok_or(NotALink)?));
			}
		}
		let at = at.filter(|at| !at.is_empty()).ok_or(NotALink)?;
		Ok(Self {
			relay,
			at,
			token: token.ok_or(NotALink)?,
		})
	}
}

/// A guest pass as a link to pair or invite carries it, the value of its parameter `guest`:
/// `ENDPOINT@HOST:PORT/PASS`, the relay's endpoint ID in z-base-32, the host and port of its
/// mailbox endpoint, and the pass in base64url without padding. A link percent-encodes the
/// value where a URI's query needs it.
#[derive(Clone, PartialEq, Eq)]
pub struct GuestLink {
	/// The relay's endpoint ID.
	pub relay: [u8; 32],
	/// The host and port of the relay's mailbox endpoint, an address as a replica states one;
	/// whoever reads the link checks it as one.
	pub at: String,
	/// The pass.
	pub pass: [u8; 16],
}

impl fmt::Display for GuestLink {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(
			f,
			"{}@{}/{}",
			z_base_32(&self.relay),
			self.at,
			Base64UrlUnpadded::encode_string(&self.pass),
		)
	}
}

impl fmt::Debug for GuestLink {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("GuestLink")
			.field("relay", &z_base_32(&self.relay))
			.field("at", &self.at)
			.finish_non_exhaustive()
	}
}

impl FromStr for GuestLink {
	type Err = NotALink;

	fn from_str(text: &str) -> Result<Self, Self::Err> {
		let (endpoint, rest) = text.split_once('@').ok_or(NotALink)?;
		let (at, pass) = rest.rsplit_once('/').ok_or(NotALink)?;
		if at.is_empty() {
			return Err(NotALink);
		}
		let pass = Base64UrlUnpadded::decode_vec(pass).map_err(|_| NotALink)?;
		Ok(Self {
			relay: from_z_base_32(endpoint).ok_or(NotALink)?,
			at: at.to_owned(),
			pass: pass.try_into().map_err(|_| NotALink)?,
		})
	}
}

/// The alphabet of z-base-32, as endpoint IDs are written.
const Z_BASE_32: &[u8; 32] = b"ybndrfg8ejkmcpqxot1uwisza345h769";

/// An endpoint ID in z-base-32, in lowercase: its bits from the first byte's highest, five to
/// a letter, the last letter's lowest bits zero, 52 letters in all.
#[must_use]
pub fn z_base_32(endpoint: &[u8; 32]) -> String {
	let mut text = String::with_capacity(52);
	let (mut buffer, mut bits) = (0_u16, 0_u32);
	for &byte in endpoint {
		buffer = (buffer << 8) | u16::from(byte);
		bits += 8;
		while bits >= 5 {
			bits -= 5;
			text.push(char::from(Z_BASE_32[usize::from((buffer >> bits) & 31)]));
		}
	}
	if bits > 0 {
		text.push(char::from(
			Z_BASE_32[usize::from((buffer << (5 - bits)) & 31)],
		));
	}
	text
}

/// The endpoint ID that `text` writes in z-base-32, capitals read as lowercase; `None` if it
/// writes none, or not as [`z_base_32`] does.
#[must_use]
pub fn from_z_base_32(text: &str) -> Option<[u8; 32]> {
	if text.len() != 52 {
		return None;
	}
	let mut endpoint = [0_u8; 32];
	let (mut buffer, mut bits, mut at) = (0_u16, 0_u32, 0);
	for letter in text.bytes() {
		let value = Z_BASE_32
			.iter()
			.position(|&known| known == letter.to_ascii_lowercase())?;
		buffer = (buffer << 5) | u16::try_from(value).ok()?;
		bits += 5;
		if bits >= 8 {
			bits -= 8;
			*endpoint.get_mut(at)? = u8::try_from((buffer >> bits) & 0xff).ok()?;
			at += 1;
		}
	}
	// The 4 bits left over are zero.
	(at == 32 && buffer & ((1 << bits) - 1) == 0).then_some(endpoint)
}

/// Whether a byte stays as it is in a parameter of a link: one that a URI's query allows and
/// that does not end a parameter.
const fn plain(byte: u8) -> bool {
	byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b':' | b'/')
}

/// Text percent-encoded for a parameter of a link ([RFC 3986](https://www.rfc-editor.org/rfc/rfc3986.html#section-2.1)).
fn percent_encoded(text: &str) -> String {
	const HEX: &[u8; 16] = b"0123456789ABCDEF";
	let mut encoded = String::with_capacity(text.len());
	for byte in text.bytes() {
		if plain(byte) {
			encoded.push(char::from(byte));
		} else {
			encoded.push('%');
			encoded.push(char::from(HEX[usize::from(byte >> 4)]));
			encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
		}
	}
	encoded
}

/// A percent-encoded parameter, decoded; `None` if it does not decode to UTF-8.
fn percent_decoded(encoded: &str) -> Option<String> {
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
