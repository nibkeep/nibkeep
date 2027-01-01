//! Changes: the operations that one replica made at one time, signed by the replica, with
//! their payload sealed under a key of the change's own.

use std::collections::{BTreeMap, BTreeSet};

pub use nibkeep_base::ChangeId;
use nibkeep_base::cbor::{self, FromCbor, ToCbor, Value as Cbor};
use nibkeep_base::small::SmallSet;
use nibkeep_base::{Hash, SpaceId, StatementId};
use nibkeep_crypto::rand_core::CryptoRng;
use nibkeep_crypto::{
	Ed25519Signature, Envelope, Key, KeyId, NONCE_LEN, ShortKey, Signature, SigningKey,
	VerifyingKey, key_hash,
};
use nibkeep_time::Timestamp;

use crate::keys::{LONGEST_WRAPPED, associated_data, change_keys_key};
use crate::{LogError, MAX_RECIPE_LEN, Payload, RecipeName, SealedRecipe, SpaceKeys};

/// The suite of the change format in version 3 of the specification, whose changes name their
/// authors by hybrid keys.
const SUITE: u8 = 2;

/// The context of the signatures of changes.
const SIGNATURE_CONTEXT: &str = "nibkeep change";

/// What a change is for, which its header says, so that every replica can tell from
/// headers alone which changes may be purged.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
	/// Any change that does not govern the space.
	#[default]
	Ordinary,
	/// A change that sets who may write to the space: the keys of replicas, and later
	/// members and roles. It holds nothing else, and is never purged.
	Governing,
}

impl ToCbor for Kind {
	fn to_cbor(&self) -> Cbor {
		match self {
			Self::Ordinary => 0u8.to_cbor(),
			Self::Governing => 1u8.to_cbor(),
		}
	}
}

impl FromCbor for Kind {
	fn from_cbor(value: &Cbor) -> Result<Self, cbor::Error> {
		match u8::from_cbor(value) {
			Ok(0) => Ok(Self::Ordinary),
			Ok(1) => Ok(Self::Governing),
			_ => Err(cbor::Error::Expected("a kind of change: 0 or 1")),
		}
	}
}

/// What a change purges: changes, whose keys and payloads every replica destroys; secret
/// statements, whose record keys it destroys; and blobs, by the sealed hashes of the blobs
/// whose keys it destroys.
///
/// In CBOR, purges are the array `[changes, statements, blobs]`, each sorted by its bytes
/// without duplicates.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Purges {
	/// The changes whose keys and payloads the change destroys.
	pub changes: BTreeSet<ChangeId>,
	/// The secret statements whose record keys the change destroys.
	pub statements: BTreeSet<StatementId>,
	/// The sealed hashes of the blobs whose keys the change destroys.
	pub blobs: BTreeSet<Hash>,
}

impl Purges {
	/// Whether the change purges nothing.
	#[must_use]
	pub fn is_empty(&self) -> bool {
		self.changes.is_empty() && self.statements.is_empty() && self.blobs.is_empty()
	}
}

impl ToCbor for Purges {
	fn to_cbor(&self) -> Cbor {
		// Hashes of one algorithm, and so change IDs, sort by their digests, as their
		// bytes do.
		Cbor::Array(vec![
			Cbor::Array(self.changes.iter().map(ToCbor::to_cbor).collect()),
			Cbor::Array(self.statements.iter().map(ToCbor::to_cbor).collect()),
			Cbor::Array(self.blobs.iter().map(ToCbor::to_cbor).collect()),
		])
	}
}

impl FromCbor for Purges {
	fn from_cbor(value: &Cbor) -> Result<Self, cbor::Error> {
		const EXPECTED: &str =
			"purges: [changes, statements, blobs], each in ascending order without duplicates";
		let Cbor::Array(items) = value else {
			return Err(cbor::Error::Expected(EXPECTED));
		};
		let [changes, statements, blobs] = items.as_slice() else {
			return Err(cbor::Error::Expected(EXPECTED));
		};
		Ok(Self {
			changes: ascending(changes, EXPECTED)?,
			statements: ascending(statements, EXPECTED)?,
			blobs: ascending(blobs, EXPECTED)?,
		})
	}
}

/// What a change restores, after purges destroyed it: the same three lists as [`Purges`],
/// of changes whose payloads and keys come back, secret statements whose record keys come
/// back, and blobs whose keys come back, from replicas that kept them
/// ([technical design](https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#911-copies-that-wait)).
pub type Restores = Purges;

/// Reads an array whose items are in ascending order, without duplicates.
pub(crate) fn ascending<T: FromCbor + Ord>(
	value: &Cbor,
	expected: &'static str,
) -> Result<BTreeSet<T>, cbor::Error> {
	let items: Vec<T> = Vec::from_cbor(value)?;
	if items.windows(2).any(|pair| pair[0] >= pair[1]) {
		return Err(cbor::Error::Expected(expected));
	}
	Ok(items.into_iter().collect())
}

/// A change's payload, sealed with the change's key: what [`Payload`] holds, encrypted.
/// The change's header holds its hash, so a sealed payload that does not belong to a
/// change is known at once. It is stored and travels beside its change, so that purging
/// can delete it while the change stays.
///
/// In CBOR, a sealed payload is an envelope.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SealedPayload(Envelope);

impl SealedPayload {
	/// The hash of its encoding, which the header of its change holds.
	#[must_use]
	pub fn hash(&self) -> Hash {
		Hash::of(&cbor::to_vec(self))
	}

	/// How many bytes it holds, about what it takes on disk.
	#[must_use]
	pub fn byte_len(&self) -> usize {
		self.0.byte_len()
	}

	/// Its bytes, for a storage that keeps it in a column of its own: its envelope's nonce, then
	/// its ciphertext.
	#[must_use]
	pub fn to_bytes(&self) -> Vec<u8> {
		[self.0.nonce(), self.0.ciphertext()].concat()
	}

	/// The sealed payload with these bytes, as [`SealedPayload::to_bytes`] gives them; `None` if
	/// they are too few.
	#[must_use]
	pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
		let (nonce, ciphertext) = bytes.split_first_chunk()?;
		Envelope::from_parts(*nonce, ciphertext.to_vec()).map(Self)
	}
}

impl ToCbor for SealedPayload {
	fn to_cbor(&self) -> Cbor {
		self.0.to_cbor()
	}
}

impl FromCbor for SealedPayload {
	fn from_cbor(value: &Cbor) -> Result<Self, cbor::Error> {
		Envelope::from_cbor(value).map(Self)
	}
}

/// A change's key, wrapped with a key derived from the space key of the change's epoch,
/// and tied to the change's ID. It is stored and travels beside its change, so that
/// purging can delete it while the change stays.
///
/// Every replica wraps a change's key alike, under a nonce that the change's ID gives, so that
/// one that stores it can leave the nonce out. The change's header holds the hash of the key,
/// and the ID covers the header, so no nonce is ever used for two keys. A key that was wrapped
/// under another nonce, as every one was before, opens all the same, and a replica that can
/// open it keeps it wrapped as the others do.
///
/// In CBOR, a wrapped change key is an envelope.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WrappedChangeKey(Envelope);

/// The nonce under which every replica wraps the key of a change.
fn change_key_nonce(change: ChangeId) -> [u8; NONCE_LEN] {
	let mut nonce = [0; NONCE_LEN];
	nonce.copy_from_slice(&change.hash().digest()[..NONCE_LEN]);
	nonce
}

impl WrappedChangeKey {
	/// Wraps the key of a change with the space key of its epoch.
	fn wrap(space: SpaceId, change: ChangeId, change_key: &Key, space_key: &Key) -> Self {
		Self(Envelope::seal_key_at(
			&change_keys_key(space_key),
			change_key,
			&associated_data(space, &change),
			change_key_nonce(change),
		))
	}

	/// The key as every replica wraps it, if it is the key of `change`, and `keys` hold the
	/// space key of its epoch.
	#[must_use]
	pub fn rewrapped(&self, change: &Change, keys: &SpaceKeys) -> Option<Self> {
		let key = self.unwrap(change, keys)?;
		if self.to_stored(change.id()).is_some() {
			return Some(self.clone());
		}
		let space_key = keys.get(change.epoch())?;
		Some(Self::wrap(change.space(), change.id(), &key, space_key))
	}

	/// Its bytes without its nonce, for a storage that keeps them beside the change whose ID
	/// gives the nonce; `None` if it was wrapped under another.
	#[must_use]
	pub fn to_stored(&self, change: ChangeId) -> Option<&[u8]> {
		(*self.0.nonce() == change_key_nonce(change)).then(|| self.0.ciphertext())
	}

	/// The wrapped key of a change with these bytes, as [`WrappedChangeKey::to_stored`] gives
	/// them; `None` if they are too few.
	#[must_use]
	pub fn from_stored(change: ChangeId, stored: &[u8]) -> Option<Self> {
		Envelope::from_parts(change_key_nonce(change), stored.to_vec()).map(Self)
	}

	/// Unwraps the key of `change`, if `keys` hold the space key of its epoch and the key
	/// is the one whose hash the change's header holds.
	pub(crate) fn unwrap(&self, change: &Change, keys: &SpaceKeys) -> Option<Key> {
		let space_key = keys.get(change.epoch())?;
		let key = self
			.0
			.open_key(
				&change_keys_key(space_key),
				&associated_data(change.space(), &change.id()),
			)
			.ok()?;
		(key_hash(&key) == change.header.key_hash).then_some(key)
	}
}

impl ToCbor for WrappedChangeKey {
	fn to_cbor(&self) -> Cbor {
		self.0.to_cbor()
	}
}

impl FromCbor for WrappedChangeKey {
	fn from_cbor(value: &Cbor) -> Result<Self, cbor::Error> {
		let envelope = Envelope::from_cbor(value)?;
		if envelope.byte_len() > LONGEST_WRAPPED {
			return Err(cbor::Error::Expected(
				"the wrapped key of a change: an envelope, no longer than one of a key",
			));
		}
		Ok(Self(envelope))
	}
}

/// A change with its sealed payload, its recipe and its wrapped key, as far as a replica has
/// them: they travel together, but may arrive apart, and all but the change are deleted when
/// the change is purged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Parcel {
	/// The change.
	pub change: Change,
	/// Its sealed payload.
	pub payload: Option<SealedPayload>,
	/// Its sealed recipe, if it made a version of a file that has one.
	pub recipe: Option<SealedRecipe>,
	/// Its wrapped key: one, or a few on a replica that cannot tell yet which is good.
	pub keys: Vec<WrappedChangeKey>,
}

impl Parcel {
	/// The change's ID.
	#[must_use]
	pub const fn id(&self) -> ChangeId {
		self.change.id()
	}
}

/// What a new change is to hold, besides who makes it and with which key.
#[derive(Clone, Debug)]
pub struct Draft {
	/// The heads of the author's log.
	pub parents: BTreeSet<ChangeId>,
	/// The change's system time.
	pub timestamp: Timestamp,
	/// What the change is for.
	pub kind: Kind,
	/// What the change purges.
	pub purges: Purges,
	/// What the change restores, of what purges destroyed.
	pub restores: Restores,
	/// The hashes of the record keys of the statements sealed in the payload, by ID.
	pub record_keys: BTreeMap<StatementId, Hash>,
	/// The payload.
	pub payload: Payload,
	/// The encoding of the recipe of the version of a file that it makes, if that has one: only
	/// for an ordinary change that restores nothing, at most [`crate::MAX_RECIPE_LEN`] bytes.
	pub recipe: Option<Vec<u8>>,
}

impl Draft {
	/// An ordinary change that holds `payload` and purges nothing.
	#[must_use]
	pub fn new(
		parents: impl IntoIterator<Item = ChangeId>,
		timestamp: Timestamp,
		payload: Payload,
	) -> Self {
		Self {
			parents: parents.into_iter().collect(),
			timestamp,
			kind: Kind::Ordinary,
			purges: Purges::default(),
			restores: Restores::default(),
			record_keys: BTreeMap::new(),
			payload,
			recipe: None,
		}
	}
}

/// The operations that one replica made at one time, signed by the replica. The payload
/// that holds them is sealed with a key of the change's own, and kept beside the change,
/// whose header holds the hashes of both.
///
/// In CBOR, a change is the array `[2, header, signature]`. `docs/spec/log.md` describes
/// the format.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
	header: Header,
	signature: ChangeSignature,
	id: ChangeId,
}

/// The author of a change, as its header names it: an ordinary change by its key's short
/// form, whose Ed25519 half alone signs it; a governing change by its full key, whose two
/// halves both sign it.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Author {
	Short(ShortKey),
	Full(VerifyingKey),
}

impl Author {
	fn short(&self) -> ShortKey {
		match self {
			Self::Short(key) => *key,
			Self::Full(key) => key.short(),
		}
	}
}

impl ToCbor for Author {
	fn to_cbor(&self) -> Cbor {
		match self {
			Self::Short(key) => key.to_cbor(),
			Self::Full(key) => key.to_cbor(),
		}
	}
}

/// A change's signature: of the Ed25519 half alone for an ordinary change, of both halves
/// for a governing change.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ChangeSignature {
	Ed25519(Ed25519Signature),
	Hybrid(Signature),
}

impl ToCbor for ChangeSignature {
	fn to_cbor(&self) -> Cbor {
		match self {
			Self::Ed25519(signature) => signature.to_cbor(),
			Self::Hybrid(signature) => signature.to_cbor(),
		}
	}
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Header {
	space: SpaceId,
	epoch: u64,
	author: Author,
	/// Nearly always one or two: a small set.
	parents: SmallSet<ChangeId>,
	timestamp: Timestamp,
	kind: Kind,
	payload_hash: Hash,
	key_hash: Hash,
	/// The hashes of the record keys of the statements sealed in the payload, by ID.
	sealed: BTreeMap<StatementId, Hash>,
	purges: Purges,
	/// What it restores: in CBOR, an item after `purges` only if it restores anything.
	restores: Restores,
	/// What names its recipe, in an ordinary change that restores nothing: in CBOR, an item
	/// after `purges` only if it has one.
	recipe: Option<RecipeName>,
}

impl Change {
	/// Makes a change: seals the draft's payload with a new change key, and its recipe with
	/// a key from that one, wraps the change key with the space's newest key, and signs the
	/// change as `author`: with both halves of its key if it governs the space, and with the
	/// Ed25519 half alone if not.
	#[must_use]
	pub fn create(
		space: SpaceId,
		keys: &SpaceKeys,
		author: &SigningKey,
		draft: &Draft,
		rng: &mut impl CryptoRng,
	) -> Parcel {
		let (epoch, space_key) = keys.newest();
		let change_key = Key::generate(rng);
		let key_hash = key_hash(&change_key);
		let payload = SealedPayload(Envelope::seal(
			&change_key,
			&cbor::to_vec(&draft.payload),
			&associated_data(space, &key_hash),
			rng,
		));
		// Only a change of this form may name one, and a longer one is none.
		let recipe = (draft.recipe.as_ref())
			.filter(|recipe| {
				draft.kind == Kind::Ordinary
					&& draft.restores.is_empty()
					&& recipe.len() <= MAX_RECIPE_LEN
			})
			.map(|recipe| SealedRecipe::seal(space, (&change_key, &key_hash), recipe, rng));
		let header = Header {
			space,
			epoch,
			author: match draft.kind {
				Kind::Ordinary => Author::Short(author.short_key()),
				Kind::Governing => Author::Full(author.verifying_key()),
			},
			parents: draft.parents.iter().copied().collect(),
			timestamp: draft.timestamp,
			kind: draft.kind,
			payload_hash: payload.hash(),
			key_hash,
			sealed: draft.record_keys.clone(),
			purges: draft.purges.clone(),
			restores: draft.restores.clone(),
			recipe: recipe.as_ref().map(SealedRecipe::name),
		};
		let signed = cbor::to_vec(&header);
		let signature = match draft.kind {
			Kind::Ordinary => {
				ChangeSignature::Ed25519(author.sign_ed25519(SIGNATURE_CONTEXT, &signed))
			}
			Kind::Governing => ChangeSignature::Hybrid(author.sign(SIGNATURE_CONTEXT, &signed)),
		};
		let change = Self::signed(header, signature);
		let key = WrappedChangeKey::wrap(space, change.id(), &change_key, space_key);
		Parcel {
			change,
			payload: Some(payload),
			recipe,
			keys: vec![key],
		}
	}

	/// Puts a change together, with its ID: the hash of its encoding.
	fn signed(header: Header, signature: ChangeSignature) -> Self {
		let mut change = Self {
			header,
			signature,
			id: ChangeId::from_hash(Hash::of(&[])),
		};
		change.id = ChangeId::from_hash(Hash::of(&cbor::to_vec(&change)));
		change
	}

	/// The change's ID.
	#[must_use]
	pub const fn id(&self) -> ChangeId {
		self.id
	}

	/// The space the change belongs to.
	#[must_use]
	pub const fn space(&self) -> SpaceId {
		self.header.space
	}

	/// The number of the space key that wraps the change's key.
	#[must_use]
	pub const fn epoch(&self) -> u64 {
		self.header.epoch
	}

	/// The ID of the key of the replica that made the change.
	#[must_use]
	pub fn author(&self) -> KeyId {
		match &self.header.author {
			Author::Short(key) => key.id(),
			Author::Full(key) => key.id(),
		}
	}

	/// The key of the replica that made the change, in short form.
	#[must_use]
	pub fn author_key(&self) -> ShortKey {
		self.header.author.short()
	}

	/// The full key of the replica that made the change, which a governing change names.
	#[must_use]
	pub const fn governing_author(&self) -> Option<&VerifyingKey> {
		match &self.header.author {
			Author::Full(key) => Some(key),
			Author::Short(_) => None,
		}
	}

	/// The changes that the author's log ended with when the author made this one.
	#[must_use]
	pub const fn parents(&self) -> &SmallSet<ChangeId> {
		&self.header.parents
	}

	/// The change's system time.
	#[must_use]
	pub const fn timestamp(&self) -> Timestamp {
		self.header.timestamp
	}

	/// What the change is for.
	#[must_use]
	pub const fn kind(&self) -> Kind {
		self.header.kind
	}

	/// The hash of the change's sealed payload.
	#[must_use]
	pub const fn payload_hash(&self) -> &Hash {
		&self.header.payload_hash
	}

	/// The secret statements sealed in the change's payload, with the hashes of their record
	/// keys, by ID.
	#[must_use]
	pub const fn sealed(&self) -> &BTreeMap<StatementId, Hash> {
		&self.header.sealed
	}

	/// What the change purges.
	#[must_use]
	pub const fn purges(&self) -> &Purges {
		&self.header.purges
	}

	/// What the change restores, of what purges destroyed.
	#[must_use]
	pub const fn restores(&self) -> &Restores {
		&self.header.restores
	}

	/// Whether the change purges or restores anything, which the same roles may do.
	#[must_use]
	pub fn purges_or_restores(&self) -> bool {
		!self.header.purges.is_empty() || !self.header.restores.is_empty()
	}

	/// Checks the change's signature.
	///
	/// # Errors
	///
	/// Returns [`LogError::InvalidSignature`] if the signature is not valid for the author.
	pub fn verify(&self) -> Result<(), LogError> {
		let signed = cbor::to_vec(&self.header);
		match (&self.header.author, &self.signature) {
			(Author::Short(key), ChangeSignature::Ed25519(signature)) => {
				key.verify(SIGNATURE_CONTEXT, &signed, signature)
			}
			(Author::Full(key), ChangeSignature::Hybrid(signature)) => {
				key.verify(SIGNATURE_CONTEXT, &signed, signature)
			}
			// Reading a change refuses any other pair.
			_ => return Err(LogError::InvalidSignature),
		}
		.map_err(|_| LogError::InvalidSignature)
	}

	/// Decrypts the change's payload with the change's key, which `key` holds wrapped. Sealed
	/// statements stay sealed.
	///
	/// # Errors
	///
	/// Returns an error if the payload is not this change's, if `keys` lack the space key of
	/// the change's epoch, if the wrapped key is not this change's, or if the payload does
	/// not have the form of a payload, or seals other statements than the header says.
	pub fn open(
		&self,
		payload: &SealedPayload,
		key: &WrappedChangeKey,
		keys: &SpaceKeys,
	) -> Result<Payload, LogError> {
		if payload.hash() != self.header.payload_hash {
			return Err(LogError::OtherPayload);
		}
		self.open_checked(payload, key, keys)
	}

	/// Decrypts the change's payload, already known to be the change's, with the first of its
	/// wrapped keys that opens it; `None` without any key.
	///
	/// # Errors
	///
	/// Returns the error of the last key if none opens the payload, as [`Change::open`] says.
	pub fn open_with_any(
		&self,
		payload: &SealedPayload,
		candidates: &[WrappedChangeKey],
		keys: &SpaceKeys,
	) -> Result<Option<Payload>, LogError> {
		let mut last = None;
		for key in candidates {
			match self.open_checked(payload, key, keys) {
				Ok(opened) => return Ok(Some(opened)),
				Err(error) => last = Some(error),
			}
		}
		last.map_or(Ok(None), Err)
	}

	/// What the change's header names its recipe by, if it has one.
	#[must_use]
	pub const fn recipe(&self) -> Option<RecipeName> {
		self.header.recipe
	}

	/// Decrypts the change's recipe with the first of the wrapped keys that is the change's, and
	/// returns its encoding; `None` if `recipe` is not the one that the header names, if none
	/// is, or if it does not open.
	#[must_use]
	pub fn open_recipe(
		&self,
		recipe: &SealedRecipe,
		candidates: &[WrappedChangeKey],
		keys: &SpaceKeys,
	) -> Option<Vec<u8>> {
		if !recipe.is_named(self.header.recipe) {
			return None;
		}
		let change_key = candidates.iter().find_map(|key| key.unwrap(self, keys))?;
		recipe.open(self.header.space, &change_key, &self.header.key_hash)
	}

	/// Decrypts the change's payload, as [`Change::open`] does, for a payload already known
	/// to be the change's.
	pub(crate) fn open_checked(
		&self,
		payload: &SealedPayload,
		key: &WrappedChangeKey,
		keys: &SpaceKeys,
	) -> Result<Payload, LogError> {
		if keys.get(self.header.epoch).is_none() {
			return Err(LogError::UnknownEpoch(self.header.epoch));
		}
		let change_key = key.unwrap(self, keys).ok_or(LogError::OtherKey)?;
		let plaintext = payload
			.0
			.open(
				&change_key,
				&associated_data(self.header.space, &self.header.key_hash),
			)
			.map_err(|_| LogError::Decryption)?;
		let opened: Payload = cbor::from_slice(&plaintext).map_err(LogError::Operations)?;
		// A purge may state one again from several changes: the one that opens with the record key
		// that the header names counts.
		let sealed: BTreeSet<StatementId> = opened.all_sealed().map(|(&id, _)| id).collect();
		if !sealed.iter().eq(self.header.sealed.keys()) {
			return Err(LogError::Operations(cbor::Error::Expected(
				"the statements that the change's header says are sealed",
			)));
		}
		Ok(opened)
	}
}

/// The parents in their CBOR form: sorted by their bytes.
fn parents_cbor(parents: &SmallSet<ChangeId>) -> Cbor {
	let mut parents: Vec<Vec<u8>> = parents
		.iter()
		.map(|parent| parent.hash().to_multihash())
		.collect();
	parents.sort();
	Cbor::Array(parents.into_iter().map(Cbor::Bytes).collect())
}

impl ToCbor for Header {
	fn to_cbor(&self) -> Cbor {
		let mut items = vec![
			self.space.to_cbor(),
			self.epoch.to_cbor(),
			self.author.to_cbor(),
			parents_cbor(&self.parents),
			self.timestamp.to_cbor(),
			self.kind.to_cbor(),
			self.payload_hash.to_cbor(),
			self.key_hash.to_cbor(),
			write_by_statement(&self.sealed),
			self.purges.to_cbor(),
		];
		if !self.restores.is_empty() {
			items.push(self.restores.to_cbor());
		} else if let Some(recipe) = &self.recipe {
			items.push(recipe.to_cbor());
		}
		Cbor::Array(items)
	}
}

impl FromCbor for Header {
	fn from_cbor(value: &Cbor) -> Result<Self, cbor::Error> {
		const EXPECTED: &str = "a change header: [space, epoch, author, parents, timestamp, kind, payload hash, key hash, sealed, purges], and restores if it restores anything, or recipe if an ordinary change has one, with a short author key in an ordinary change and a full one in a governing change";
		let Cbor::Array(items) = value else {
			return Err(cbor::Error::Expected(EXPECTED));
		};
		// What it restores comes last, or its recipe's name, and only if there is one of them,
		// so that a change without them has the form changes had before.
		let (items, restores, recipe) = match items.as_slice() {
			[header @ .., recipe @ Cbor::Bytes(_)] if header.len() == 10 => {
				let recipe = RecipeName::from_cbor(recipe)?;
				(header, Restores::default(), Some(recipe))
			}
			[header @ .., restores] if header.len() == 10 => {
				let restores = Restores::from_cbor(restores)?;
				if restores.is_empty() {
					return Err(cbor::Error::Expected(EXPECTED));
				}
				(header, restores, None)
			}
			items => (items, Restores::default(), None),
		};
		let [
			space,
			epoch,
			author,
			parents,
			timestamp,
			kind,
			payload_hash,
			key_hash,
			sealed,
			purges,
		] = items
		else {
			return Err(cbor::Error::Expected(EXPECTED));
		};
		let kind = Kind::from_cbor(kind)?;
		if recipe.is_some() && kind != Kind::Ordinary {
			return Err(cbor::Error::Expected(EXPECTED));
		}
		let author = match kind {
			Kind::Ordinary => Author::Short(ShortKey::from_cbor(author)?),
			Kind::Governing => Author::Full(VerifyingKey::from_cbor(author)?),
		};
		Ok(Self {
			space: SpaceId::from_cbor(space)?,
			epoch: u64::from_cbor(epoch)?,
			author,
			parents: read_parents(parents)?,
			timestamp: Timestamp::from_cbor(timestamp)?,
			kind,
			payload_hash: Hash::from_cbor(payload_hash)?,
			key_hash: Hash::from_cbor(key_hash)?,
			sealed: read_by_statement(
				sealed,
				"sealed statements: [id, record key hash] in ascending order of their IDs",
			)?,
			purges: Purges::from_cbor(purges)?,
			restores,
			recipe,
		})
	}
}

/// Reads `[id, value]` pairs of statements, in ascending order of their IDs, without
/// duplicates: the sealed statements of a header or of a payload.
pub(crate) fn read_by_statement<T: FromCbor>(
	value: &Cbor,
	expected: &'static str,
) -> Result<BTreeMap<StatementId, T>, cbor::Error> {
	let Cbor::Array(items) = value else {
		return Err(cbor::Error::Expected(expected));
	};
	let mut read = BTreeMap::new();
	for item in items {
		let Cbor::Array(pair) = item else {
			return Err(cbor::Error::Expected(expected));
		};
		let [statement, value] = pair.as_slice() else {
			return Err(cbor::Error::Expected(expected));
		};
		let statement = StatementId::from_cbor(statement)?;
		if read
			.last_key_value()
			.is_some_and(|(&last, _)| last >= statement)
		{
			return Err(cbor::Error::Expected(expected));
		}
		read.insert(statement, T::from_cbor(value)?);
	}
	Ok(read)
}

/// Writes `[id, value]` pairs of statements, in ascending order of their IDs.
pub(crate) fn write_by_statement<T: ToCbor>(pairs: &BTreeMap<StatementId, T>) -> Cbor {
	Cbor::Array(
		pairs
			.iter()
			.map(|(statement, value)| Cbor::Array(vec![statement.to_cbor(), value.to_cbor()]))
			.collect(),
	)
}

/// Reads parents, which must be sorted by their bytes, without duplicates.
fn read_parents(value: &Cbor) -> Result<SmallSet<ChangeId>, cbor::Error> {
	const EXPECTED: &str = "parents: change IDs sorted by their bytes, without duplicates";
	let Cbor::Array(items) = value else {
		return Err(cbor::Error::Expected(EXPECTED));
	};
	let mut previous: Option<&[u8]> = None;
	let mut parents = SmallSet::new();
	for item in items {
		let Cbor::Bytes(bytes) = item else {
			return Err(cbor::Error::Expected(EXPECTED));
		};
		if previous.is_some_and(|previous| previous >= bytes.as_slice()) {
			return Err(cbor::Error::Expected(EXPECTED));
		}
		previous = Some(bytes);
		parents.insert(ChangeId::from_cbor(item)?);
	}
	Ok(parents)
}

impl ToCbor for Change {
	fn to_cbor(&self) -> Cbor {
		Cbor::Array(vec![
			SUITE.to_cbor(),
			self.header.to_cbor(),
			self.signature.to_cbor(),
		])
	}
}

impl FromCbor for Change {
	fn from_cbor(value: &Cbor) -> Result<Self, cbor::Error> {
		const EXPECTED: &str = "a change: [2, header, signature], signed by both halves of its author's key if it governs the space and by the Ed25519 half alone if not";
		let Cbor::Array(items) = value else {
			return Err(cbor::Error::Expected(EXPECTED));
		};
		let [suite, header, signature] = items.as_slice() else {
			return Err(cbor::Error::Expected(EXPECTED));
		};
		if u8::from_cbor(suite) != Ok(SUITE) {
			return Err(cbor::Error::Expected(EXPECTED));
		}
		let header = Header::from_cbor(header)?;
		let signature = match header.kind {
			Kind::Ordinary => ChangeSignature::Ed25519(Ed25519Signature::from_cbor(signature)?),
			Kind::Governing => ChangeSignature::Hybrid(Signature::from_cbor(signature)?),
		};
		Ok(Self::signed(header, signature))
	}
}

/// A change taken apart, for a storage that keeps the parts in columns of their own, and leaves
/// out those that the rest of what it holds tells. Put together again, they are the same
/// change, to the byte.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangeParts {
	/// The number of the space key that wraps the change's key.
	pub epoch: u64,
	/// The author's key as the header holds it, in canonical CBOR: the short key of an ordinary
	/// change, the full key of a governing one.
	pub author: Vec<u8>,
	/// The changes that it builds on.
	pub parents: SmallSet<ChangeId>,
	/// The change's system time.
	pub timestamp: Timestamp,
	/// What the change is for.
	pub kind: Kind,
	/// The hash of its sealed payload.
	pub payload_hash: Hash,
	/// The hash of its key.
	pub key_hash: Hash,
	/// What it seals, purges and restores, in canonical CBOR: the header's items `[sealed,
	/// purges]`, followed by `restores` if it restores anything; `None` if it does none of these,
	/// as most changes.
	pub rest: Option<Vec<u8>>,
	/// What names its recipe, if it has one.
	pub recipe: Option<RecipeName>,
	/// The signature: the 64 bytes of an ordinary change's, or those of the two halves of a
	/// governing change's, one after the other.
	pub signature: Vec<u8>,
}

impl ChangeParts {
	/// What the change with these parts purges.
	///
	/// # Errors
	///
	/// Returns an error if [`ChangeParts::rest`] does not have its form.
	pub fn purges_in(rest: &[u8]) -> Result<Purges, cbor::Error> {
		read_rest(Some(rest)).map(|(_, purges, _)| purges)
	}

	/// The statements that the change with these parts seals.
	///
	/// # Errors
	///
	/// Returns an error if [`ChangeParts::rest`] does not have its form.
	pub fn sealed_in(rest: &[u8]) -> Result<Vec<StatementId>, cbor::Error> {
		read_rest(Some(rest)).map(|(sealed, ..)| sealed.into_keys().collect())
	}
}

/// What a header holds besides what every change has: the statements it seals, what it purges,
/// and what it restores.
type Rest = (BTreeMap<StatementId, Hash>, Purges, Restores);

/// Reads [`ChangeParts::rest`].
fn read_rest(rest: Option<&[u8]>) -> Result<Rest, cbor::Error> {
	const EXPECTED: &str = "the rest of a header: [sealed, purges], and restores if any";
	let Some(rest) = rest else {
		return Ok(Rest::default());
	};
	let Cbor::Array(items) = cbor::decode(rest)? else {
		return Err(cbor::Error::Expected(EXPECTED));
	};
	let (sealed, purges, restores) = match items.as_slice() {
		[sealed, purges] => (sealed, purges, Restores::default()),
		[sealed, purges, restores] => (sealed, purges, Restores::from_cbor(restores)?),
		_ => return Err(cbor::Error::Expected(EXPECTED)),
	};
	Ok((
		read_by_statement(sealed, EXPECTED)?,
		Purges::from_cbor(purges)?,
		restores,
	))
}

impl Change {
	/// Takes the change apart, for a storage that keeps its parts.
	#[must_use]
	pub fn to_parts(&self) -> ChangeParts {
		let header = &self.header;
		let mut rest = vec![write_by_statement(&header.sealed), header.purges.to_cbor()];
		if !header.restores.is_empty() {
			rest.push(header.restores.to_cbor());
		}
		let any =
			!(header.sealed.is_empty() && header.purges.is_empty() && header.restores.is_empty());
		ChangeParts {
			epoch: header.epoch,
			author: cbor::to_vec(&header.author),
			parents: header.parents.clone(),
			timestamp: header.timestamp,
			kind: header.kind,
			payload_hash: header.payload_hash,
			key_hash: header.key_hash,
			rest: any.then(|| cbor::encode(&Cbor::Array(rest))),
			recipe: header.recipe,
			signature: match &self.signature {
				ChangeSignature::Ed25519(signature) => signature.as_bytes().to_vec(),
				ChangeSignature::Hybrid(signature) => {
					[&signature.ed25519_bytes()[..], signature.ml_dsa_bytes()].concat()
				}
			},
		}
	}

	/// Puts together again a change of `space` that [`Change::to_parts`] took apart. Its
	/// signature is not checked: a storage tells its own changes by other means.
	///
	/// # Errors
	///
	/// Returns an error if a part does not have its form.
	pub fn from_parts(space: SpaceId, parts: ChangeParts) -> Result<Self, cbor::Error> {
		const SIGNATURE: cbor::Error = cbor::Error::Expected("a signature of the change's kind");
		let author = cbor::decode(&parts.author)?;
		let (author, signature) = match parts.kind {
			Kind::Ordinary => (
				Author::Short(ShortKey::from_cbor(&author)?),
				ChangeSignature::Ed25519(Ed25519Signature::from_bytes(
					parts
						.signature
						.as_slice()
						.try_into()
						.map_err(|_| SIGNATURE)?,
				)),
			),
			Kind::Governing => (
				Author::Full(VerifyingKey::from_cbor(&author)?),
				ChangeSignature::Hybrid(Signature::from_bytes(&parts.signature).ok_or(SIGNATURE)?),
			),
		};
		let (sealed, purges, restores) = read_rest(parts.rest.as_deref())?;
		if parts.recipe.is_some() && (parts.kind != Kind::Ordinary || !restores.is_empty()) {
			return Err(cbor::Error::Expected("no recipe in a change of this kind"));
		}
		Ok(Self::signed(
			Header {
				space,
				epoch: parts.epoch,
				author,
				parents: parts.parents,
				timestamp: parts.timestamp,
				kind: parts.kind,
				payload_hash: parts.payload_hash,
				key_hash: parts.key_hash,
				sealed,
				purges,
				restores,
				recipe: parts.recipe,
			},
			signature,
		))
	}
}
