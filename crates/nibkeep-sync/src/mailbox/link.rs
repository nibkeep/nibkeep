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

/// What a mailbox may use, as a token sets it: its storage limit, whether the relay forwards
/// for its replicas, and when it ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plan {
	/// The mailbox's storage limit, in bytes; `None` for a mailbox that keeps nothing, and
	/// only has the relay forward for its replicas.
	pub storage: Option<u64>,
	/// Whether the relay forwards for the mailbox's replicas where it forwards only for those
	/// listed.
	pub forwards: bool,
	/// The milliseconds since 1970 at which the plan ends; `None` for a plan without end.
	pub ends: Option<u64>,
}

impl Plan {
	/// A plan of `storage` bytes that forwards and has no end, as a relay's operator gives
	/// one.
	#[must_use]
	pub const fn lasting(storage: u64) -> Self {
		Self {
			storage: Some(storage),
			forwards: true,
			ends: None,
		}
	}

	/// A plan that only forwards, with a mailbox that keeps nothing, and has no end.
	#[must_use]
	pub const fn forwarding() -> Self {
		Self {
			storage: None,
			forwards: true,
			ends: None,
		}
	}

	/// Whether the plan gives anything: storage, forwarding, or both.
	#[must_use]
	pub const fn gives_something(&self) -> bool {
		self.storage.is_some() || self.forwards
	}

	/// Whether the mailbox takes anything at `now`, in milliseconds since 1970: the plan keeps
	/// what comes, and has not ended.
	#[must_use]
	pub fn takes(&self, now: u64) -> bool {
		self.storage.is_some() && !self.ended(now)
	}

	/// Whether the plan has ended at `now`, in milliseconds since 1970.
	#[must_use]
	pub fn ended(&self, now: u64) -> bool {
		self.ends.is_some_and(|ends| now >= ends)
	}
}

/// Signed data that opens a mailbox, or renews its plan: the canonical encoding of
/// `[3, issuer, relay, mailbox, serial, storage, forwards, until, ends, signature]`, which an
/// issuer signs and gives, as a [`MailboxLink`], to the person who is to own the mailbox
/// ([Mailboxes, section 3](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/mailbox.md#3-tokens-and-links)).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Token {
	/// The public key that signs the token: the relay's endpoint key, or one that its
	/// operator lists as an issuer.
	pub issuer: [u8; 32],
	/// The endpoint ID of the relay that the token is for, the only one that takes it: an
	/// issuer's key may be listed at several.
	pub relay: [u8; 32],
	/// The mailbox, which the issuer drew for a new one.
	pub mailbox: MailboxId,
	/// The number that orders the issuer's tokens for the mailbox: a later one has a higher
	/// one.
	pub serial: u64,
	/// The mailbox's plan.
	pub plan: Plan,
	/// The milliseconds since 1970 after which the token works no more.
	pub until: u64,
	/// The issuer's signature of the rest.
	pub signature: Ed25519Signature,
}

impl Token {
	/// A token of the first serial, 1, for a plan of `storage` bytes that forwards and has no
	/// end ([`Plan::lasting`]), which works until `until`, signed by the endpoint key of
	/// `relay`, the relay that it is for: a link that a relay's operator makes.
	#[must_use]
	pub fn sign(relay: &Ed25519SigningKey, mailbox: MailboxId, storage: u64, until: u64) -> Self {
		let endpoint = relay.verifying_key();
		Self::sign_plan(
			relay,
			endpoint.as_bytes(),
			mailbox,
			1,
			Plan::lasting(storage),
			until,
		)
	}

	/// A token for `mailbox` of `plan` at the relay whose endpoint ID is `relay`, with
	/// `serial`, which works until `until`, signed by `issuer`.
	#[must_use]
	pub fn sign_plan(
		issuer: &Ed25519SigningKey,
		relay: &[u8; 32],
		mailbox: MailboxId,
		serial: u64,
		plan: Plan,
		until: u64,
	) -> Self {
		let key = *issuer.verifying_key().as_bytes();
		Self {
			issuer: key,
			relay: *relay,
			mailbox,
			serial,
			plan,
			until,
			signature: issuer.sign(
				TOKEN_CONTEXT,
				&signed(&key, relay, mailbox, serial, &plan, until),
			),
		}
	}

	/// Whether the token's signature is its issuer's. Whom the relay trusts, whether the token
	/// is for that relay, and its time are not checked here.
	#[must_use]
	pub fn verify(&self) -> bool {
		Ed25519Key::from_bytes(&self.issuer).is_some_and(|key| {
			key.verify(
				TOKEN_CONTEXT,
				&signed(
					&self.issuer,
					&self.relay,
					self.mailbox,
					self.serial,
					&self.plan,
					self.until,
				),
				&self.signature,
			)
			.is_ok()
		})
	}

	/// Whether the token works at `now`, in milliseconds since 1970, by its time: its `until`
	/// has not passed, nor has its plan ended.
	#[must_use]
	pub fn works_at(&self, now: u64) -> bool {
		now <= self.until && !self.plan.ended(now)
	}

	/// The token as text, as a link carries it: its canonical encoding in base64url without
	/// padding. The token is a secret until it is used.
	#[must_use]
	pub fn to_text(&self) -> String {
		Base64UrlUnpadded::encode_string(&self.to_bytes())
	}

	/// The token that `text` holds, as [`Token::to_text`] writes it, or `None`.
	#[must_use]
	pub fn from_text(text: &str) -> Option<Self> {
		Self::from_bytes(&Base64UrlUnpadded::decode_vec(text.trim()).ok()?)
	}

	/// The token's canonical encoding.
	#[must_use]
	pub fn to_bytes(&self) -> Vec<u8> {
		let mut items = items(
			&self.issuer,
			&self.relay,
			self.mailbox,
			self.serial,
			&self.plan,
			self.until,
		);
		items.push(self.signature.to_cbor());
		cbor::encode(&Value::Array(items))
	}

	/// The token that `bytes` encode canonically, or `None` if they encode none, as one of
	/// another version, or one whose plan gives nothing. Its signature is not checked here.
	#[must_use]
	pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
		let Value::Array(items) = cbor::decode(bytes).ok()? else {
			return None;
		};
		let [
			version,
			issuer,
			relay,
			mailbox,
			serial,
			storage,
			forwards,
			until,
			ends,
			signature,
		] = items.as_slice()
		else {
			return None;
		};
		if u8::from_cbor(version).ok()? != 3 {
			return None;
		}
		let (Value::Bytes(issuer), Value::Bytes(relay)) = (issuer, relay) else {
			return None;
		};
		let Value::Bool(forwards) = forwards else {
			return None;
		};
		let ends = match ends {
			Value::Null => None,
			ends => Some(u64::from_cbor(ends).ok()?),
		};
		let storage = match storage {
			Value::Null => None,
			storage => Some(u64::from_cbor(storage).ok()?),
		};
		// A plan that neither keeps nor forwards gives nothing.
		if storage.is_none() && !*forwards {
			return None;
		}
		Some(Self {
			issuer: issuer.as_slice().try_into().ok()?,
			relay: relay.as_slice().try_into().ok()?,
			mailbox: MailboxId::from_cbor(mailbox).ok()?,
			serial: u64::from_cbor(serial).ok()?,
			plan: Plan {
				storage,
				forwards: *forwards,
				ends,
			},
			until: u64::from_cbor(until).ok()?,
			signature: Ed25519Signature::from_cbor(signature).ok()?,
		})
	}
}

impl fmt::Debug for Token {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		// A token is a secret until it is used: whoever presents it first owns the mailbox.
		f.debug_struct("Token")
			.field("issuer", &z_base_32(&self.issuer))
			.field("relay", &z_base_32(&self.relay))
			.field("mailbox", &self.mailbox)
			.field("serial", &self.serial)
			.field("plan", &self.plan)
			.field("until", &self.until)
			.finish_non_exhaustive()
	}
}

/// The items of a token but its signature: `[3, issuer, relay, mailbox, serial, storage,
/// forwards, until, ends]`.
fn items(
	issuer: &[u8; 32],
	relay: &[u8; 32],
	mailbox: MailboxId,
	serial: u64,
	plan: &Plan,
	until: u64,
) -> Vec<Value> {
	vec![
		3_u8.to_cbor(),
		Value::Bytes(issuer.to_vec()),
		Value::Bytes(relay.to_vec()),
		mailbox.to_cbor(),
		serial.to_cbor(),
		plan.storage
			.map_or(Value::Null, |storage| storage.to_cbor()),
		Value::Bool(plan.forwards),
		until.to_cbor(),
		plan.ends.map_or(Value::Null, |ends| ends.to_cbor()),
	]
}

/// What the issuer signs in a token: the canonical encoding of its items but the signature.
fn signed(
	issuer: &[u8; 32],
	relay: &[u8; 32],
	mailbox: MailboxId,
	serial: u64,
	plan: &Plan,
	until: u64,
) -> Vec<u8> {
	cbor::encode(&Value::Array(items(
		issuer, relay, mailbox, serial, plan, until,
	)))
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
			self.token.to_text(),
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
				token = token.or(Some(Token::from_text(value).ok_or(NotALink)?));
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

/// A link to the relay that keeps a person's mailbox, for a new device that recovers their
/// library with a recovery code: `nibkeep:recover/ENDPOINT?at=ENTRY`, with the relay's endpoint
/// ID and the host and port of its mailbox endpoint as in a [`MailboxLink`]. It holds no secret
/// and names no mailbox ([Mailboxes, section 8](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/mailbox.md#8-recovery-through-a-mailbox)).
/// A reader skips other parameters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecoveryLink {
	/// The relay's endpoint ID.
	pub relay: [u8; 32],
	/// The host and port of the relay's mailbox endpoint, an address as a replica states one;
	/// whoever reads the link checks it as one.
	pub at: String,
}

impl fmt::Display for RecoveryLink {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(
			f,
			"{SCHEME}recover/{}?at={}",
			z_base_32(&self.relay),
			percent_encoded(&self.at),
		)
	}
}

impl FromStr for RecoveryLink {
	type Err = NotALink;

	fn from_str(text: &str) -> Result<Self, Self::Err> {
		let rest = text
			.strip_prefix(SCHEME)
			.and_then(|rest| rest.strip_prefix("recover/"))
			.ok_or(NotALink)?;
		let (endpoint, query) = rest.split_once('?').ok_or(NotALink)?;
		let at = query
			.split('&')
			.find_map(|parameter| parameter.strip_prefix("at="))
			.ok_or(NotALink)?;
		Ok(Self {
			relay: from_z_base_32(endpoint).ok_or(NotALink)?,
			at: percent_decoded(at)
				.filter(|at| !at.is_empty())
				.ok_or(NotALink)?,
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
