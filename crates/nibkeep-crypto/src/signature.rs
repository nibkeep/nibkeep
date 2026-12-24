//! Signatures over a context and a message: the hybrid of Ed25519 and ML-DSA-65, which counts
//! only if both halves verify, and the Ed25519 half alone, for what a forgery would not hand
//! over ([technical design](https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#41-hybrid-signatures)).
//!
//! A [`SigningKey`] is one 32-byte secret, from which both halves are derived. Its
//! [`VerifyingKey`] holds both public keys, and its [`KeyId`] names it by both. Its
//! [`ShortKey`] holds the Ed25519 key and the hash of the ML-DSA key: enough to check a
//! signature of the Ed25519 half alone, and to name the key by its ID.

use std::cell::RefCell;
use std::fmt;
use std::sync::{Arc, OnceLock};

use ed25519_dalek::Signer as _;
use ml_dsa::MlDsa65;
use ml_dsa::signature::Keypair as _;
use nibkeep_base::cbor::{self, FromCbor, ToCbor, Value};
use rand_core::CryptoRng;
use zeroize::Zeroizing;

use crate::CryptoError;
use crate::format::{self, Hex};

/// The context from which the Ed25519 half of a signing key is derived.
const ED25519_CONTEXT: &str = "nibkeep 2026-12 ed25519 signing key";

/// The context from which the seed of the ML-DSA half of a signing key is derived.
const ML_DSA_CONTEXT: &str = "nibkeep 2026-12 ml-dsa signing seed";

/// The context from which a key's ID is derived.
const KEY_IDS_CONTEXT: &str = "nibkeep 2026-12 key ids";

/// The suite of Ed25519 alone.
const ED25519: u8 = 1;

/// The suite of the hybrid of Ed25519 and ML-DSA-65.
const HYBRID: u8 = 2;

/// The length of an ML-DSA-65 verifying key.
pub const ML_DSA_KEY_LEN: usize = 1952;

/// The length of an ML-DSA-65 signature.
pub const ML_DSA_SIGNATURE_LEN: usize = 3309;

/// A key that signs, kept secret by the device that made it: 32 bytes, from which an Ed25519
/// key and the seed of an ML-DSA-65 key pair are derived. It is wiped from memory when it is
/// dropped, and never printed.
#[derive(Clone)]
pub struct SigningKey {
	secret: Zeroizing<[u8; 32]>,
	ed25519: ed25519_dalek::SigningKey,
	/// The ML-DSA half, made from its seed when it is first needed: it takes a fraction of a
	/// millisecond, which most uses of a key never need.
	ml_dsa: OnceLock<Arc<ml_dsa::SigningKey<MlDsa65>>>,
	verifying: OnceLock<VerifyingKey>,
}

impl SigningKey {
	/// Returns a new random signing key.
	#[must_use]
	pub fn generate(rng: &mut (impl CryptoRng + ?Sized)) -> Self {
		let mut bytes = Zeroizing::new([0; 32]);
		rng.fill_bytes(&mut bytes[..]);
		Self::from_bytes(&bytes)
	}

	/// Returns the signing key with these 32 bytes.
	#[must_use]
	pub fn from_bytes(bytes: &[u8; 32]) -> Self {
		let ed25519 = Zeroizing::new(blake3::derive_key(ED25519_CONTEXT, bytes));
		Self {
			secret: Zeroizing::new(*bytes),
			ed25519: ed25519_dalek::SigningKey::from_bytes(&ed25519),
			ml_dsa: OnceLock::new(),
			verifying: OnceLock::new(),
		}
	}

	/// The key's bytes, for example to store it. Handle them with care.
	#[must_use]
	pub fn expose_bytes(&self) -> &[u8; 32] {
		&self.secret
	}

	/// The key that checks this key's signatures, with both halves.
	#[must_use]
	pub fn verifying_key(&self) -> VerifyingKey {
		self.verifying
			.get_or_init(|| {
				let encoded = self.ml_dsa().verifying_key().encode();
				let mut ml_dsa = [0; ML_DSA_KEY_LEN];
				ml_dsa.copy_from_slice(&encoded);
				VerifyingKey::new(Ed25519Key(self.ed25519.verifying_key()), &ml_dsa)
			})
			.clone()
	}

	/// The key in short form, which checks the signatures of its Ed25519 half alone.
	#[must_use]
	pub fn short_key(&self) -> ShortKey {
		self.verifying_key().short()
	}

	/// The key's ID.
	#[must_use]
	pub fn id(&self) -> KeyId {
		self.verifying_key().id()
	}

	/// Signs `message` for the purpose named by `context`, a fixed string such as
	/// `nibkeep listing`, with both halves: each signs the canonical CBOR encoding of the
	/// array `[2, context, message]`, so the signature cannot be passed off as one made for
	/// another purpose, and neither half as a signature of Ed25519 alone.
	///
	/// # Panics
	///
	/// Never in practice: ML-DSA's search for a signature ends with overwhelming
	/// probability long before its bound.
	#[must_use]
	pub fn sign(&self, context: &'static str, message: &[u8]) -> Signature {
		let signed = signed_bytes(HYBRID, context, message);
		let ed25519 = self.ed25519.sign(&signed).to_bytes();
		let ml_dsa = self
			.ml_dsa()
			.try_sign(&signed)
			.expect("ML-DSA finds a signature within its bound");
		let mut bytes = Box::new([0; ML_DSA_SIGNATURE_LEN]);
		bytes.copy_from_slice(&ml_dsa.encode());
		Signature {
			ed25519,
			ml_dsa: bytes,
		}
	}

	/// Signs `message` for the purpose named by `context` with the Ed25519 half alone, which
	/// covers the canonical CBOR encoding of the array `[context, message]`. Only what a
	/// forgery would not hand over is signed so, such as an ordinary change.
	#[must_use]
	pub fn sign_ed25519(&self, context: &'static str, message: &[u8]) -> Ed25519Signature {
		Ed25519Signature(
			self.ed25519
				.sign(&ed25519_bytes(context, message))
				.to_bytes(),
		)
	}

	/// The ML-DSA half, made from its seed the first time.
	fn ml_dsa(&self) -> &ml_dsa::SigningKey<MlDsa65> {
		self.ml_dsa.get_or_init(|| {
			let seed = Zeroizing::new(blake3::derive_key(ML_DSA_CONTEXT, &self.secret[..]));
			Arc::new(ml_dsa::SigningKey::from_seed(&ml_dsa::B32::from(*seed)))
		})
	}
}

impl fmt::Debug for SigningKey {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("SigningKey")
			.field("ed25519", &Ed25519Key(self.ed25519.verifying_key()))
			.finish_non_exhaustive()
	}
}

/// The ID of a [`VerifyingKey`]: the BLAKE3 key derived with the context
/// `nibkeep 2026-12 key ids` from its Ed25519 key followed by the BLAKE3 hash of its ML-DSA
/// key. Two keys that share an Ed25519 half have different IDs, so a key is named by both
/// halves wherever it is named.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct KeyId([u8; 32]);

impl KeyId {
	/// The ID of the key whose Ed25519 key is `ed25519` and whose ML-DSA key has the hash
	/// `ml_dsa_hash`.
	fn of(ed25519: &[u8; 32], ml_dsa_hash: &[u8; 32]) -> Self {
		let mut material = [0; 64];
		material[..32].copy_from_slice(ed25519);
		material[32..].copy_from_slice(ml_dsa_hash);
		Self(blake3::derive_key(KEY_IDS_CONTEXT, &material))
	}

	/// The ID with these bytes.
	#[must_use]
	pub const fn from_bytes(bytes: [u8; 32]) -> Self {
		Self(bytes)
	}

	/// The ID's 32 bytes.
	#[must_use]
	pub const fn as_bytes(&self) -> &[u8; 32] {
		&self.0
	}

	/// The ID's text form: its 32 bytes in base64url without padding, 43 characters.
	#[must_use]
	pub fn to_text(&self) -> String {
		<base64ct::Base64UrlUnpadded as base64ct::Encoding>::encode_string(&self.0)
	}

	/// The ID whose text form this is, or `None` if the text is not one.
	#[must_use]
	pub fn from_text(text: &str) -> Option<Self> {
		if text.len() != 43 {
			return None;
		}
		let bytes = <base64ct::Base64UrlUnpadded as base64ct::Encoding>::decode_vec(text).ok()?;
		Some(Self(bytes.try_into().ok()?))
	}
}

impl fmt::Debug for KeyId {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "KeyId({})", Hex(&self.0))
	}
}

/// In CBOR, a key ID is its 32 bytes as a byte string.
impl ToCbor for KeyId {
	fn to_cbor(&self) -> Value {
		Value::Bytes(self.0.to_vec())
	}
}

impl FromCbor for KeyId {
	fn from_cbor(value: &Value) -> Result<Self, cbor::Error> {
		const EXPECTED: &str = "a key ID: 32 bytes";
		let Value::Bytes(bytes) = value else {
			return Err(cbor::Error::Expected(EXPECTED));
		};
		bytes
			.as_slice()
			.try_into()
			.map(Self)
			.map_err(|_| cbor::Error::Expected(EXPECTED))
	}
}

impl From<&VerifyingKey> for KeyId {
	fn from(key: &VerifyingKey) -> Self {
		key.id()
	}
}

impl From<VerifyingKey> for KeyId {
	fn from(key: VerifyingKey) -> Self {
		key.id()
	}
}

impl From<&ShortKey> for KeyId {
	fn from(key: &ShortKey) -> Self {
		key.id()
	}
}

impl From<ShortKey> for KeyId {
	fn from(key: ShortKey) -> Self {
		key.id()
	}
}

impl From<&KeyId> for KeyId {
	fn from(id: &KeyId) -> Self {
		*id
	}
}

/// A key that checks the signatures of a [`SigningKey`], and can be shared with anyone: its
/// Ed25519 key and its ML-DSA-65 key.
///
/// In CBOR, a verifying key is the array `[2, Ed25519 key, ML-DSA key]`, of 32 and 1,952
/// bytes. Two keys are equal when their IDs are.
#[derive(Clone)]
pub struct VerifyingKey {
	short: ShortKey,
	ml_dsa: Arc<MlDsaKey>,
}

/// An ML-DSA-65 verifying key, decoded when it first checks a signature.
struct MlDsaKey {
	bytes: [u8; ML_DSA_KEY_LEN],
	decoded: OnceLock<ml_dsa::VerifyingKey<MlDsa65>>,
}

impl VerifyingKey {
	fn new(ed25519: Ed25519Key, ml_dsa: &[u8; ML_DSA_KEY_LEN]) -> Self {
		let ml_dsa_hash = *blake3::hash(ml_dsa).as_bytes();
		Self {
			short: ShortKey {
				id: KeyId::of(ed25519.as_bytes(), &ml_dsa_hash),
				ed25519,
				ml_dsa_hash,
			},
			ml_dsa: Arc::new(MlDsaKey {
				bytes: *ml_dsa,
				decoded: OnceLock::new(),
			}),
		}
	}

	/// The key with this Ed25519 key and these bytes of an ML-DSA-65 key, or `None` if the
	/// Ed25519 key is not one that NibKeep accepts or the ML-DSA key is not 1,952 bytes.
	#[must_use]
	pub fn from_parts(ed25519: &[u8; 32], ml_dsa: &[u8]) -> Option<Self> {
		let ed25519 = Ed25519Key::from_bytes(ed25519)?;
		Some(Self::new(ed25519, ml_dsa.try_into().ok()?))
	}

	/// The key's ID.
	#[must_use]
	pub const fn id(&self) -> KeyId {
		self.short.id
	}

	/// The key in short form.
	#[must_use]
	pub const fn short(&self) -> ShortKey {
		self.short
	}

	/// The Ed25519 half.
	#[must_use]
	pub const fn ed25519(&self) -> &Ed25519Key {
		&self.short.ed25519
	}

	/// The 1,952 bytes of the ML-DSA-65 half.
	#[must_use]
	pub fn ml_dsa_bytes(&self) -> &[u8; ML_DSA_KEY_LEN] {
		&self.ml_dsa.bytes
	}

	/// The key's text form, as the records of replicas hold it: its Ed25519 key's 32 bytes
	/// followed by its ML-DSA key's 1,952, in base64url without padding.
	#[must_use]
	pub fn to_text(&self) -> String {
		let mut bytes = Vec::with_capacity(32 + ML_DSA_KEY_LEN);
		bytes.extend_from_slice(self.ed25519().as_bytes());
		bytes.extend_from_slice(&self.ml_dsa.bytes);
		<base64ct::Base64UrlUnpadded as base64ct::Encoding>::encode_string(&bytes)
	}

	/// The key whose text form this is, or `None` if the text is not one.
	#[must_use]
	pub fn from_text(text: &str) -> Option<Self> {
		if text.len() != ((32 + ML_DSA_KEY_LEN) * 4).div_ceil(3) {
			return None;
		}
		let bytes = <base64ct::Base64UrlUnpadded as base64ct::Encoding>::decode_vec(text).ok()?;
		let (ed25519, ml_dsa) = bytes.split_first_chunk::<32>()?;
		Self::from_parts(ed25519, ml_dsa)
	}

	/// Checks that `signature` signs `message` for the purpose named by `context`: both its
	/// halves must verify, each over the canonical CBOR encoding of `[2, context, message]`.
	/// The Ed25519 half is verified strictly, as [`Ed25519Key::verify`] does.
	///
	/// # Errors
	///
	/// Returns [`CryptoError::InvalidSignature`] if either half is not valid.
	pub fn verify(
		&self,
		context: &'static str,
		message: &[u8],
		signature: &Signature,
	) -> Result<(), CryptoError> {
		let signed = signed_bytes(HYBRID, context, message);
		self.ed25519()
			.verify_bytes(&signed, &signature.ed25519)
			.map_err(|()| CryptoError::InvalidSignature)?;
		let encoded = ml_dsa::EncodedSignature::<MlDsa65>::try_from(&signature.ml_dsa[..])
			.map_err(|_| CryptoError::InvalidSignature)?;
		let decoded =
			ml_dsa::Signature::<MlDsa65>::decode(&encoded).ok_or(CryptoError::InvalidSignature)?;
		let key = self.ml_dsa.decoded.get_or_init(|| {
			ml_dsa::VerifyingKey::decode(&ml_dsa::EncodedVerifyingKey::<MlDsa65>::from(
				self.ml_dsa.bytes,
			))
		});
		if key.verify_with_context(&signed, &[], &decoded) {
			Ok(())
		} else {
			Err(CryptoError::InvalidSignature)
		}
	}
}

impl PartialEq for VerifyingKey {
	fn eq(&self, other: &Self) -> bool {
		self.id() == other.id()
	}
}

impl Eq for VerifyingKey {}

impl std::hash::Hash for VerifyingKey {
	fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
		self.id().hash(state);
	}
}

impl PartialOrd for VerifyingKey {
	fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
		Some(self.cmp(other))
	}
}

impl Ord for VerifyingKey {
	fn cmp(&self, other: &Self) -> std::cmp::Ordering {
		self.id().cmp(&other.id())
	}
}

impl fmt::Debug for VerifyingKey {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "VerifyingKey({})", Hex(self.id().as_bytes()))
	}
}

impl ToCbor for VerifyingKey {
	fn to_cbor(&self) -> Value {
		Value::Array(vec![
			HYBRID.to_cbor(),
			Value::Bytes(self.ed25519().as_bytes().to_vec()),
			Value::Bytes(self.ml_dsa.bytes.to_vec()),
		])
	}
}

impl FromCbor for VerifyingKey {
	fn from_cbor(value: &Value) -> Result<Self, cbor::Error> {
		const EXPECTED: &str = "a verifying key: [2, Ed25519 key, ML-DSA-65 key]";
		let [ed25519, ml_dsa] = read_hybrid(value, EXPECTED)?;
		let ed25519: &[u8; 32] = ed25519
			.try_into()
			.map_err(|_| cbor::Error::Expected(EXPECTED))?;
		Self::from_parts(ed25519, ml_dsa).ok_or(cbor::Error::Expected(EXPECTED))
	}
}

/// A [`VerifyingKey`] in short form: its Ed25519 key and the BLAKE3 hash of its ML-DSA key,
/// which checks the signatures of the Ed25519 half alone, and names the key by its ID.
///
/// In CBOR, a short key is the array `[2, Ed25519 key, ML-DSA key hash]`, of 32 bytes each.
/// Two short keys are equal when their IDs are.
#[derive(Clone, Copy)]
pub struct ShortKey {
	ed25519: Ed25519Key,
	ml_dsa_hash: [u8; 32],
	id: KeyId,
}

impl ShortKey {
	/// The short key with this Ed25519 key and this hash of an ML-DSA key, or `None` if the
	/// Ed25519 key is not one that NibKeep accepts.
	#[must_use]
	pub fn from_parts(ed25519: &[u8; 32], ml_dsa_hash: [u8; 32]) -> Option<Self> {
		Some(Self {
			ed25519: Ed25519Key::from_bytes(ed25519)?,
			ml_dsa_hash,
			id: KeyId::of(ed25519, &ml_dsa_hash),
		})
	}

	/// The key's ID.
	#[must_use]
	pub const fn id(&self) -> KeyId {
		self.id
	}

	/// The Ed25519 half.
	#[must_use]
	pub const fn ed25519(&self) -> &Ed25519Key {
		&self.ed25519
	}

	/// The BLAKE3 hash of the ML-DSA key.
	#[must_use]
	pub const fn ml_dsa_hash(&self) -> &[u8; 32] {
		&self.ml_dsa_hash
	}

	/// Checks that `signature`, of the Ed25519 half alone, signs `message` for the purpose
	/// named by `context`, as [`Ed25519Key::verify`] does.
	///
	/// # Errors
	///
	/// Returns [`CryptoError::InvalidSignature`] if the signature is not valid.
	pub fn verify(
		&self,
		context: &'static str,
		message: &[u8],
		signature: &Ed25519Signature,
	) -> Result<(), CryptoError> {
		self.ed25519.verify(context, message, signature)
	}
}

impl PartialEq for ShortKey {
	fn eq(&self, other: &Self) -> bool {
		self.id == other.id
	}
}

impl Eq for ShortKey {}

impl std::hash::Hash for ShortKey {
	fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
		self.id.hash(state);
	}
}

impl PartialOrd for ShortKey {
	fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
		Some(self.cmp(other))
	}
}

impl Ord for ShortKey {
	fn cmp(&self, other: &Self) -> std::cmp::Ordering {
		self.id.cmp(&other.id)
	}
}

impl fmt::Debug for ShortKey {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "ShortKey({})", Hex(self.id.as_bytes()))
	}
}

impl ToCbor for ShortKey {
	fn to_cbor(&self) -> Value {
		Value::Array(vec![
			HYBRID.to_cbor(),
			Value::Bytes(self.ed25519.as_bytes().to_vec()),
			Value::Bytes(self.ml_dsa_hash.to_vec()),
		])
	}
}

impl FromCbor for ShortKey {
	fn from_cbor(value: &Value) -> Result<Self, cbor::Error> {
		const EXPECTED: &str = "a short key: [2, Ed25519 key, ML-DSA-65 key hash]";
		let error = || cbor::Error::Expected(EXPECTED);
		let [ed25519, hash] = read_hybrid(value, EXPECTED)?;
		let ed25519: &[u8; 32] = ed25519.try_into().map_err(|_| error())?;
		let hash: [u8; 32] = hash.try_into().map_err(|_| error())?;
		Self::from_parts(ed25519, hash).ok_or_else(error)
	}
}

/// A signature of a [`SigningKey`]'s two halves, which counts only if both verify.
///
/// In CBOR, a signature is the array `[2, Ed25519 signature, ML-DSA signature]`, of 64 and
/// 3,309 bytes.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Signature {
	ed25519: [u8; 64],
	ml_dsa: Box<[u8; ML_DSA_SIGNATURE_LEN]>,
}

impl Signature {
	/// The 64-byte Ed25519 half.
	#[must_use]
	pub const fn ed25519_bytes(&self) -> &[u8; 64] {
		&self.ed25519
	}

	/// The signature with these bytes: the Ed25519 half's, then the ML-DSA half's; `None` if
	/// they are not as many as a signature has.
	#[must_use]
	pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
		let (ed25519, ml_dsa) = bytes.split_first_chunk()?;
		Some(Self {
			ed25519: *ed25519,
			ml_dsa: Box::new(ml_dsa.try_into().ok()?),
		})
	}

	/// The 3,309-byte ML-DSA-65 half.
	#[must_use]
	pub fn ml_dsa_bytes(&self) -> &[u8; ML_DSA_SIGNATURE_LEN] {
		&self.ml_dsa
	}
}

impl fmt::Debug for Signature {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "Signature({}..)", Hex(&self.ed25519))
	}
}

impl ToCbor for Signature {
	fn to_cbor(&self) -> Value {
		Value::Array(vec![
			HYBRID.to_cbor(),
			Value::Bytes(self.ed25519.to_vec()),
			Value::Bytes(self.ml_dsa.to_vec()),
		])
	}
}

impl FromCbor for Signature {
	fn from_cbor(value: &Value) -> Result<Self, cbor::Error> {
		const EXPECTED: &str = "a signature: [2, Ed25519 signature, ML-DSA-65 signature]";
		let error = || cbor::Error::Expected(EXPECTED);
		let [ed25519, ml_dsa] = read_hybrid(value, EXPECTED)?;
		Ok(Self {
			ed25519: ed25519.try_into().map_err(|_| error())?,
			ml_dsa: Box::new(ml_dsa.try_into().map_err(|_| error())?),
		})
	}
}

/// Reads the CBOR array `[2, first, second]` of two byte strings, or fails with `expected`.
fn read_hybrid<'a>(value: &'a Value, expected: &'static str) -> Result<[&'a [u8]; 2], cbor::Error> {
	let error = || cbor::Error::Expected(expected);
	let Value::Array(items) = value else {
		return Err(error());
	};
	let [suite, Value::Bytes(first), Value::Bytes(second)] = items.as_slice() else {
		return Err(error());
	};
	if u8::from_cbor(suite) != Ok(HYBRID) {
		return Err(error());
	}
	Ok([first, second])
}

/// An Ed25519 key that checks signatures of the Ed25519 half alone: the public key of a
/// [`SigningKey`]'s Ed25519 half.
///
/// In CBOR, an Ed25519 key is the array `[1, key]`, with the 32-byte public key of RFC 8032.
/// Keys of small order are rejected.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Ed25519Key(ed25519_dalek::VerifyingKey);

impl Ed25519Key {
	/// The 32-byte public key of RFC 8032.
	#[must_use]
	pub fn as_bytes(&self) -> &[u8; 32] {
		self.0.as_bytes()
	}

	/// The key with these 32 bytes, or `None` if they are not a key that NibKeep accepts:
	/// points of small order and encodings that are not canonical are refused.
	#[must_use]
	pub fn from_bytes(bytes: &[u8; 32]) -> Option<Self> {
		Self::decode(bytes)
	}

	/// Checks that `signature` signs `message` for the purpose named by `context`: that it
	/// is a signature of the canonical CBOR encoding of `[context, message]`.
	///
	/// Verification is strict, so that every implementation accepts the same signatures:
	/// it rejects signatures whose scalar is not reduced or whose point is of small order,
	/// and checks the equation without the cofactor.
	///
	/// # Errors
	///
	/// Returns [`CryptoError::InvalidSignature`] if the signature is not valid.
	pub fn verify(
		&self,
		context: &'static str,
		message: &[u8],
		signature: &Ed25519Signature,
	) -> Result<(), CryptoError> {
		self.verify_bytes(&ed25519_bytes(context, message), &signature.0)
			.map_err(|()| CryptoError::InvalidSignature)
	}

	fn verify_bytes(&self, signed: &[u8], signature: &[u8; 64]) -> Result<(), ()> {
		let signature = ed25519_dalek::Signature::from_bytes(signature);
		self.0.verify_strict(signed, &signature).map_err(|_| ())
	}
}

impl fmt::Debug for Ed25519Key {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "Ed25519Key({})", Hex(self.as_bytes()))
	}
}

impl ToCbor for Ed25519Key {
	fn to_cbor(&self) -> Value {
		format::write_bytes(&[self.as_bytes()])
	}
}

impl FromCbor for Ed25519Key {
	fn from_cbor(value: &Value) -> Result<Self, cbor::Error> {
		const EXPECTED: &str = "an Ed25519 key: [1, Ed25519 public key]";
		let error = || cbor::Error::Expected(EXPECTED);
		let [bytes] = format::read_bytes(value, EXPECTED)?;
		let bytes: &[u8; 32] = bytes.try_into().map_err(|_| error())?;
		Self::decode(bytes).ok_or_else(error)
	}
}

/// How many Ed25519 keys each thread remembers having decoded.
const DECODED_KEYS: usize = 16;

thread_local! {
	/// Keys decoded lately, the one used last at the end. A log holds the keys of a few
	/// devices again and again, and decoding one takes two inversions on the curve, which
	/// would take a large share of the time to open a space.
	static DECODED: RefCell<Vec<([u8; 32], Ed25519Key)>> =
		const { RefCell::new(Vec::new()) };
}

impl Ed25519Key {
	/// Decodes a public key, or `None` if it is not one that NibKeep accepts. Like strict
	/// implementations such as libsodium, it rejects points of small order and encodings
	/// that are not canonical, so that every implementation accepts the same keys and every
	/// key has one encoding. Only keys that are accepted are remembered.
	fn decode(bytes: &[u8; 32]) -> Option<Self> {
		// While the thread ends, what it remembered may be gone already: then the key is
		// decoded in full.
		let remembered = DECODED
			.try_with(|decoded| {
				let mut decoded = decoded.borrow_mut();
				let position = decoded.iter().position(|(known, _)| known == bytes)?;
				let entry = decoded.remove(position);
				decoded.push(entry);
				Some(entry.1)
			})
			.ok()
			.flatten();
		if remembered.is_some() {
			return remembered;
		}
		let key = Self::decode_in_full(bytes)?;
		// Nothing is lost when the thread can no longer remember.
		let _ = DECODED.try_with(|decoded| {
			let mut decoded = decoded.borrow_mut();
			if decoded.len() == DECODED_KEYS {
				decoded.remove(0);
			}
			decoded.push((*bytes, key));
		});
		Some(key)
	}

	fn decode_in_full(bytes: &[u8; 32]) -> Option<Self> {
		let key = ed25519_dalek::VerifyingKey::from_bytes(bytes).ok()?;
		if key.is_weak() || key.to_edwards().compress().as_bytes() != bytes {
			return None;
		}
		Some(Self(key))
	}
}

/// An Ed25519 key that signs alone, whose 32 bytes are the secret key of RFC 8032 as they are
/// given, not derived from a signing key: an endpoint's key, with which a relay signs the
/// tokens of its mailboxes. Its signatures cover what those of [`SigningKey::sign_ed25519`]
/// cover, and [`Ed25519Key::verify`] checks them. It is wiped from memory when it is dropped,
/// and never printed.
#[derive(Clone)]
pub struct Ed25519SigningKey(ed25519_dalek::SigningKey);

impl Ed25519SigningKey {
	/// The key whose secret key of RFC 8032 is these 32 bytes.
	#[must_use]
	pub fn from_bytes(secret: &[u8; 32]) -> Self {
		Self(ed25519_dalek::SigningKey::from_bytes(secret))
	}

	/// A new random key.
	#[must_use]
	pub fn generate(rng: &mut (impl CryptoRng + ?Sized)) -> Self {
		let mut secret = Zeroizing::new([0; 32]);
		rng.fill_bytes(&mut secret[..]);
		Self::from_bytes(&secret)
	}

	/// The key that checks its signatures: for an endpoint's key, the endpoint's ID.
	#[must_use]
	pub fn verifying_key(&self) -> Ed25519Key {
		Ed25519Key(self.0.verifying_key())
	}

	/// Signs `message` for the purpose named by `context`: the canonical CBOR encoding of
	/// `[context, message]`, as [`SigningKey::sign_ed25519`] does.
	#[must_use]
	pub fn sign(&self, context: &'static str, message: &[u8]) -> Ed25519Signature {
		Ed25519Signature(self.0.sign(&ed25519_bytes(context, message)).to_bytes())
	}
}

impl fmt::Debug for Ed25519SigningKey {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_tuple("Ed25519SigningKey")
			.field(&self.verifying_key())
			.finish()
	}
}

/// A signature of a [`SigningKey`]'s Ed25519 half alone.
///
/// In CBOR, it is the array `[1, signature]`, with the 64-byte Ed25519 signature.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Ed25519Signature([u8; 64]);

impl Ed25519Signature {
	/// The signature with these 64 bytes.
	#[must_use]
	pub const fn from_bytes(bytes: [u8; 64]) -> Self {
		Self(bytes)
	}

	/// The 64-byte Ed25519 signature.
	#[must_use]
	pub const fn as_bytes(&self) -> &[u8; 64] {
		&self.0
	}
}

impl fmt::Debug for Ed25519Signature {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "Ed25519Signature({})", Hex(&self.0))
	}
}

impl ToCbor for Ed25519Signature {
	fn to_cbor(&self) -> Value {
		format::write_bytes(&[&self.0])
	}
}

impl FromCbor for Ed25519Signature {
	fn from_cbor(value: &Value) -> Result<Self, cbor::Error> {
		const EXPECTED: &str = "an Ed25519 signature: [1, Ed25519 signature]";
		let [bytes] = format::read_bytes(value, EXPECTED)?;
		bytes
			.try_into()
			.map(Self)
			.map_err(|_| cbor::Error::Expected(EXPECTED))
	}
}

/// The bytes that the Ed25519 half alone signs: the canonical CBOR encoding of
/// `[context, message]`.
fn ed25519_bytes(context: &str, message: &[u8]) -> Vec<u8> {
	cbor::encode(&Value::Array(vec![
		Value::Text(context.to_owned()),
		Value::Bytes(message.to_vec()),
	]))
}

/// The bytes that both halves of a hybrid signature sign: the canonical CBOR encoding of
/// `[suite, context, message]`.
fn signed_bytes(suite: u8, context: &str, message: &[u8]) -> Vec<u8> {
	cbor::encode(&Value::Array(vec![
		suite.to_cbor(),
		Value::Text(context.to_owned()),
		Value::Bytes(message.to_vec()),
	]))
}

/// The suite of Ed25519 alone, which [`Ed25519Key`] and [`Ed25519Signature`] name.
const _: () = assert!(ED25519 == format::SUITE);
