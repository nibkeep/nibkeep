//! Recipes as they are sealed: how the content of a file's version is put together, kept
//! beside the change that made the version (`docs/spec/log.md`, section 5). What a recipe
//! says is not this crate's: to it, one is some bytes.

use nibkeep_base::cbor::{self, FromCbor, ToCbor, Value as Cbor};
use nibkeep_base::{Hash, SpaceId};
use nibkeep_crypto::rand_core::CryptoRng;
use nibkeep_crypto::{Envelope, Key, compress, decompress};

use crate::keys::associated_data;

/// The context of the keys that recipes are sealed with, each derived from its change's key.
const RECIPES_CONTEXT: &str = "nibkeep 2026-12 recipes";

/// The most bytes that the encoding of a recipe takes.
pub const MAX_RECIPE_LEN: usize = 1 << 20;

/// The most bytes that a sealed recipe takes: a longer one is none.
const MAX_SEALED_LEN: usize = MAX_RECIPE_LEN + 64;

/// What the header of a change names its recipe by: the first 16 bytes of the digest of the
/// sealed recipe's encoding.
///
/// In CBOR, it is a byte string.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecipeName([u8; 16]);

impl RecipeName {
	/// Its bytes.
	#[must_use]
	pub const fn as_bytes(&self) -> &[u8; 16] {
		&self.0
	}

	/// The name with these bytes; `None` unless there are 16.
	#[must_use]
	pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
		bytes.try_into().ok().map(Self)
	}
}

impl ToCbor for RecipeName {
	fn to_cbor(&self) -> Cbor {
		Cbor::Bytes(self.0.to_vec())
	}
}

impl FromCbor for RecipeName {
	fn from_cbor(value: &Cbor) -> Result<Self, cbor::Error> {
		const EXPECTED: cbor::Error = cbor::Error::Expected("the name of a recipe: 16 bytes");
		match value {
			Cbor::Bytes(bytes) => Self::from_bytes(bytes).ok_or(EXPECTED),
			_ => Err(EXPECTED),
		}
	}
}

/// A recipe, sealed with a key that comes from its change's key. It is stored and travels
/// beside its change, whose header names it, so that it can be deleted while the change stays,
/// and goes with the change's key as a purge destroys that.
///
/// In CBOR, a sealed recipe is an envelope.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SealedRecipe(Envelope);

impl SealedRecipe {
	/// Seals the encoding of a recipe for the change with this key and its hash.
	pub(crate) fn seal(
		space: SpaceId,
		(change_key, key_hash): (&Key, &Hash),
		recipe: &[u8],
		rng: &mut impl CryptoRng,
	) -> Self {
		let sealed = match compress(recipe) {
			Some(frame) => [&[1], frame.as_slice()].concat(),
			None => [&[0], recipe].concat(),
		};
		Self(Envelope::seal(
			&change_key.derive(RECIPES_CONTEXT),
			&sealed,
			&associated_data(space, key_hash),
			rng,
		))
	}

	/// Opens it with the key of its change; `None` if it does not open, or holds no recipe.
	pub(crate) fn open(
		&self,
		space: SpaceId,
		change_key: &Key,
		key_hash: &Hash,
	) -> Option<Vec<u8>> {
		let opened = self
			.0
			.open(
				&change_key.derive(RECIPES_CONTEXT),
				&associated_data(space, key_hash),
			)
			.ok()?;
		match opened.split_first()? {
			(0, recipe) if recipe.len() <= MAX_RECIPE_LEN => Some(recipe.to_vec()),
			(1, frame) => decompress(frame, MAX_RECIPE_LEN),
			_ => None,
		}
	}

	/// What the header of its change names it by.
	#[must_use]
	pub fn name(&self) -> RecipeName {
		let mut name = [0; 16];
		name.copy_from_slice(&Hash::of(&cbor::to_vec(self)).digest()[..16]);
		RecipeName(name)
	}

	/// Whether it is the recipe that a change names so, and no longer than one may be.
	#[must_use]
	pub fn is_named(&self, name: Option<RecipeName>) -> bool {
		self.byte_len() <= MAX_SEALED_LEN && Some(self.name()) == name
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

	/// The sealed recipe with these bytes, as [`SealedRecipe::to_bytes`] gives them; `None` if
	/// they are too few.
	#[must_use]
	pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
		let (nonce, ciphertext) = bytes.split_first_chunk()?;
		Envelope::from_parts(*nonce, ciphertext.to_vec()).map(Self)
	}
}

impl ToCbor for SealedRecipe {
	fn to_cbor(&self) -> Cbor {
		self.0.to_cbor()
	}
}

impl FromCbor for SealedRecipe {
	fn from_cbor(value: &Cbor) -> Result<Self, cbor::Error> {
		Envelope::from_cbor(value).map(Self)
	}
}
