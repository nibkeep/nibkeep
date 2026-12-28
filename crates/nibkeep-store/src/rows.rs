//! A change in its row of the log file: taken apart, without what the rest of the row, or
//! another row, tells already, and put together again, the same to the byte ([storage]). A
//! space keeps every change for good, so what is left out is left out for good too.
//!
//! [storage]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/storage.md#2-the-log-file

use nibkeep_base::cbor::{self, FromCbor as _};
use nibkeep_base::small::SmallSet;
use nibkeep_base::{Hash, SpaceId};
use nibkeep_crypto::{KeyId, ShortKey, VerifyingKey};
use nibkeep_log::{
	Change, ChangeId, ChangeParts, Kind, RecipeName, SealedPayload, SealedRecipe, WrappedChangeKey,
};
use nibkeep_time::Timestamp;
use rusqlite::{Connection, OptionalExtension as _, Row};

use crate::StoreError;

/// The columns that [`ChangeRow::read`] reads, in its order, of [`JOINED`].
pub(crate) const COLUMNS: &str = "c.n, c.id, c.tag, c.parents, c.millis, c.counter, c.depth,
	c.status, c.kind, c.signature, c.rest, c.payload_hash, c.key_hash, c.key, c.payload,
	a.key, e.epoch, c.recipe_hash, r.sealed";

/// The changes with what their rows refer to. A row that refers to nothing is found all the
/// same, and does not go together, rather than taken for a change that is not there.
pub(crate) const JOINED: &str = "changes c LEFT JOIN lines l ON l.line = c.line
	LEFT JOIN authors a ON a.a = l.author LEFT JOIN epochs e ON e.e = c.epoch
	LEFT JOIN recipes r ON r.n = c.n";

/// The condition that a row of `changes`, as `c`, is that of the change whose ID has the digest
/// `?1`: found by the first 8 bytes, which are indexed, and then told by all of them.
pub(crate) const BY_ID: &str = "substr(c.id, 1, 8) = substr(?1, 1, 8) AND c.id = ?1";

/// The row of an accepted change.
pub(crate) struct ChangeRow {
	/// The change's number.
	pub(crate) n: i64,
	/// The digest of its ID.
	pub(crate) id: Vec<u8>,
	/// The replica's tag of it.
	pub(crate) tag: Vec<u8>,
	/// How deep it is in the history.
	pub(crate) depth: i64,
	/// What became of its payload.
	pub(crate) status: i64,
	parents: Option<Vec<u8>>,
	millis: i64,
	counter: u32,
	kind: i64,
	signature: Vec<u8>,
	rest: Option<Vec<u8>>,
	/// The hash of its sealed payload, while that is not there.
	payload_hash: Option<Vec<u8>>,
	key_hash: Vec<u8>,
	/// Its wrapped key, without the nonce that its ID gives.
	key: Option<Vec<u8>>,
	/// Its sealed payload.
	payload: Option<Vec<u8>>,
	author: Option<Vec<u8>>,
	epoch: Option<Vec<u8>>,
	/// What names its recipe, if it has one that is not there.
	recipe_hash: Option<Vec<u8>>,
	/// Its sealed recipe; empty if the replica deleted it for good.
	recipe: Option<Vec<u8>>,
}

/// A change, put together from its row, with what the replica has of what is sealed beside it.
pub(crate) struct RowChange {
	pub(crate) change: Change,
	pub(crate) payload: Option<SealedPayload>,
	pub(crate) recipe: Option<SealedRecipe>,
}

/// The error for a row that is not as a replica writes it.
fn damaged(what: &str) -> StoreError {
	StoreError::Damaged(format!("a stored change: {what}"))
}

impl ChangeRow {
	/// Reads the row that a query of [`COLUMNS`] found.
	pub(crate) fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
		Ok(Self {
			n: row.get(0)?,
			id: row.get(1)?,
			tag: row.get(2)?,
			parents: row.get(3)?,
			millis: row.get(4)?,
			counter: row.get(5)?,
			depth: row.get(6)?,
			status: row.get(7)?,
			kind: row.get(8)?,
			signature: row.get(9)?,
			rest: row.get(10)?,
			payload_hash: row.get(11)?,
			key_hash: row.get(12)?,
			key: row.get(13)?,
			payload: row.get(14)?,
			author: row.get(15)?,
			epoch: row.get(16)?,
			recipe_hash: row.get(17)?,
			recipe: row.get(18)?,
		})
	}

	/// The numbers of the change's parents, in ascending order. They are smaller than its own.
	pub(crate) fn parents(&self) -> Result<Vec<i64>, StoreError> {
		let Some(parents) = &self.parents else {
			return Ok(vec![self.n - 1]);
		};
		let parents: Vec<u64> =
			cbor::from_slice(parents).map_err(|_| damaged("the numbers of its parents"))?;
		let parents: Vec<i64> = parents
			.into_iter()
			.filter_map(|parent| i64::try_from(parent).ok())
			.filter(|&parent| parent < self.n)
			.collect();
		Ok(parents)
	}

	/// Its sealed payload, if it is there.
	pub(crate) fn payload(&self) -> Result<Option<SealedPayload>, StoreError> {
		self.payload
			.as_deref()
			.map(|payload| SealedPayload::from_bytes(payload).ok_or_else(|| damaged("its payload")))
			.transpose()
	}

	/// The hash of its sealed payload: of `payload`, the one in the row, or else as the row
	/// says.
	pub(crate) fn payload_hash(&self, payload: Option<&SealedPayload>) -> Result<Hash, StoreError> {
		match (payload, &self.payload_hash) {
			(Some(payload), None) => Ok(payload.hash()),
			(None, Some(hash)) => digest(hash),
			_ => Err(damaged("its payload and the hash of it")),
		}
	}

	/// Its sealed recipe, if it is there.
	pub(crate) fn recipe(&self) -> Result<Option<SealedRecipe>, StoreError> {
		self.recipe
			.as_deref()
			.filter(|recipe| !recipe.is_empty())
			.map(|recipe| SealedRecipe::from_bytes(recipe).ok_or_else(|| damaged("its recipe")))
			.transpose()
	}

	/// What names its recipe, if it has one: `recipe`, the one that is there, or else as the
	/// row says.
	pub(crate) fn recipe_name(
		&self,
		recipe: Option<&SealedRecipe>,
	) -> Result<Option<RecipeName>, StoreError> {
		let wrong = || damaged("its recipe and what names it");
		match (recipe, &self.recipe_hash) {
			(Some(recipe), None) => Ok(Some(recipe.name())),
			(None, Some(name)) => RecipeName::from_bytes(name).map(Some).ok_or_else(wrong),
			(None, None) if self.recipe.is_none() => Ok(None),
			_ => Err(wrong()),
		}
	}

	/// Its wrapped key, if the row holds it.
	pub(crate) fn key(&self, id: ChangeId) -> Result<Option<WrappedChangeKey>, StoreError> {
		self.key
			.as_deref()
			.map(|key| WrappedChangeKey::from_stored(id, key).ok_or_else(|| damaged("its key")))
			.transpose()
	}

	/// Puts the change together, with its sealed payload and recipe if they are there, in its
	/// `space`. The IDs of its parents come from their rows, through `connection`. Whether it
	/// is the change that was stored, its tag and its ID tell.
	pub(crate) fn change(
		&self,
		connection: &Connection,
		space: SpaceId,
	) -> Result<RowChange, StoreError> {
		let mut parents = Vec::new();
		for parent in self.parents()? {
			let id = id_of(connection, parent).map_err(crate::file::database)?;
			parents.push(id.ok_or_else(|| damaged("a parent of it is missing"))??);
		}
		let payload = self.payload()?;
		let payload_hash = self.payload_hash(payload.as_ref())?;
		let recipe = self.recipe()?;
		let (Some(author), Some(epoch)) = (&self.author, &self.epoch) else {
			return Err(damaged("its author or its epoch is missing"));
		};
		let parts = ChangeParts {
			epoch: cbor::from_slice(epoch).map_err(|_| damaged("its epoch"))?,
			author: author.clone(),
			parents: parents.into_iter().collect::<SmallSet<_>>(),
			timestamp: Timestamp::new(self.millis.cast_unsigned(), self.counter),
			kind: match self.kind {
				0 => Kind::Ordinary,
				1 => Kind::Governing,
				_ => return Err(damaged("its kind")),
			},
			payload_hash,
			key_hash: digest(&self.key_hash)?,
			rest: self.rest.clone(),
			recipe: self.recipe_name(recipe.as_ref())?,
			signature: self.signature.clone(),
		};
		let change = Change::from_parts(space, parts)
			.map_err(|error| StoreError::Damaged(format!("a stored change: {error}")))?;
		Ok(RowChange {
			change,
			payload,
			recipe,
		})
	}
}

/// The row of the change with this ID, if it is accepted.
pub(crate) fn find(connection: &Connection, id: ChangeId) -> rusqlite::Result<Option<ChangeRow>> {
	connection
		.prepare_cached(&format!("SELECT {COLUMNS} FROM {JOINED} WHERE {BY_ID}"))?
		.query_row([id.hash().digest()], ChangeRow::read)
		.optional()
}

/// The row of the change with this number.
pub(crate) fn at(connection: &Connection, n: i64) -> rusqlite::Result<Option<ChangeRow>> {
	connection
		.prepare_cached(&format!("SELECT {COLUMNS} FROM {JOINED} WHERE c.n = ?1"))?
		.query_row([n], ChangeRow::read)
		.optional()
}

/// The number of the change with this ID, if it is accepted.
pub(crate) fn number_of(connection: &Connection, id: ChangeId) -> rusqlite::Result<Option<i64>> {
	connection
		.prepare_cached(&format!("SELECT c.n FROM changes c WHERE {BY_ID}"))?
		.query_row([id.hash().digest()], |row| row.get(0))
		.optional()
}

/// The ID of the change with this number, if there is one and its ID reads.
#[allow(clippy::type_complexity)]
fn id_of(
	connection: &Connection,
	n: i64,
) -> rusqlite::Result<Option<Result<ChangeId, StoreError>>> {
	let id: Option<Vec<u8>> = connection
		.prepare_cached("SELECT id FROM changes WHERE n = ?1")?
		.query_row([n], |row| row.get(0))
		.optional()?;
	Ok(id.map(|id| change_id(&id)))
}

/// A hash from its digest, as the log file keeps it.
pub(crate) fn digest(digest: &[u8]) -> Result<Hash, StoreError> {
	digest
		.try_into()
		.map(Hash::from_blake3_digest)
		.map_err(|_| StoreError::Damaged("a stored hash has the wrong length".to_owned()))
}

/// The ID of a change from its digest, as the log file keeps it.
pub(crate) fn change_id(bytes: &[u8]) -> Result<ChangeId, StoreError> {
	digest(bytes).map(ChangeId::from_hash)
}

/// The numbers of a change's parents as its row holds them: `None` if its only parent is the
/// change before it, as most changes' is. `parents` are in ascending order.
pub(crate) fn parents_column(n: i64, parents: &[i64]) -> Option<Vec<u8>> {
	(parents != [n - 1]).then(|| {
		let parents: Vec<u64> = parents
			.iter()
			.map(|parent| parent.cast_unsigned())
			.collect();
		cbor::to_vec(&parents)
	})
}

/// The ID of an author's key, as a row of `authors` holds the key.
pub(crate) fn author_id(key: &[u8]) -> Option<KeyId> {
	let key = cbor::decode(key).ok()?;
	ShortKey::from_cbor(&key)
		.map(|key| key.id())
		.or_else(|_| VerifyingKey::from_cbor(&key).map(|key| key.id()))
		.ok()
}
