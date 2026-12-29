//! What a space holds, as items of negentropy's set, each with a timestamp and an ID of 32
//! bytes ([Sync](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/sync.md#3-syncing)).

use std::collections::BTreeMap;

use negentropy::{Id, Negentropy, NegentropyStorageVector};
use nibkeep_base::cbor::{self, ToCbor, Value};
use nibkeep_base::{Hash, StatementId};
use nibkeep_log::{ChangeId, WrappedBlobKey, WrappedKey};

use crate::SyncError;

/// How long a message of negentropy may be: messages that would be longer are split, at the
/// cost of more round trips.
const FRAME_LIMIT: u64 = 4 * 1024 * 1024;

/// A thing that a space holds, as a replica tells it to reconciliation. Sealed blobs are not
/// among them: each side asks for those it keeps ([`crate::Holder::wanted_blobs`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Holding {
	/// An accepted change.
	Change {
		/// The change.
		id: ChangeId,
		/// The milliseconds of its timestamp.
		millis: u64,
		/// Its depth: deeper than its parents, so changes sent in the order of their depths
		/// come after their parents.
		depth: u64,
		/// Whether the replica holds its sealed payload and a wrapped key.
		complete: bool,
	},
	/// A wrapped record key of a secret statement.
	RecordKey {
		/// The statement.
		statement: StatementId,
		/// The wrapped key.
		key: WrappedKey,
	},
	/// A wrapped blob key.
	BlobKey {
		/// The sealed hash of its blob.
		sealed: Hash,
		/// The wrapped key.
		key: WrappedBlobKey,
	},
	/// A page of a replica's account of what it holds in the space, the latest that the
	/// replica keeps of that page.
	Account {
		/// The hash of its encoding.
		id: Hash,
		/// When it was issued, in milliseconds since 1970.
		issued: u64,
	},
	/// In the personal space, a record of the drafts of one of the user's replicas, the latest
	/// that the replica keeps of it.
	Drafts {
		/// The hash of its encoding.
		id: Hash,
		/// When it was issued, in milliseconds since 1970.
		issued: u64,
	},
}

/// Where wrapped record keys come in the order in which items are sent.
const RECORD_KEYS: (u8, u64) = (1, 0);

/// Where wrapped blob keys come in it.
const BLOB_KEYS: (u8, u64) = (2, 0);

impl Holding {
	/// The item's timestamp: a change's milliseconds, a page's or record's time of issue, and 0
	/// for the rest.
	const fn timestamp(&self) -> u64 {
		match self {
			Self::Change { millis, .. } => *millis,
			Self::Account { issued, .. } | Self::Drafts { issued, .. } => *issued,
			_ => 0,
		}
	}

	/// In which order items are sent: changes by depth, then wrapped record keys, wrapped
	/// blob keys, pages of accounts, and records of drafts.
	fn order(&self) -> (u8, u64) {
		match self {
			Self::Change { depth, .. } => (0, *depth),
			Self::RecordKey { .. } => RECORD_KEYS,
			Self::BlobKey { .. } => BLOB_KEYS,
			Self::Account { .. } => (4, 0),
			Self::Drafts { .. } => (5, 0),
		}
	}
}

/// The ID of an item: the BLAKE3 hash of the canonical encoding of what it is.
#[must_use]
pub fn item_id(holding: &Holding) -> [u8; 32] {
	let described = match holding {
		Holding::Change { id, complete, .. } => {
			Value::Array(vec![0_u8.to_cbor(), id.to_cbor(), Value::Bool(*complete)])
		}
		Holding::RecordKey { statement, key } => {
			Value::Array(vec![1_u8.to_cbor(), statement.to_cbor(), key.to_cbor()])
		}
		Holding::BlobKey { sealed, key } => {
			Value::Array(vec![2_u8.to_cbor(), sealed.to_cbor(), key.to_cbor()])
		}
		Holding::Account { id, .. } => Value::Array(vec![4_u8.to_cbor(), id.to_cbor()]),
		Holding::Drafts { id, .. } => Value::Array(vec![5_u8.to_cbor(), id.to_cbor()]),
	};
	let digest = Hash::of(&cbor::encode(&described));
	digest
		.digest()
		.try_into()
		.unwrap_or_else(|_| unreachable!("BLAKE3 digests are 32 bytes"))
}

/// What one side of a sync holds of a space, as it lists it: each thing whole, or, of the
/// wrapped keys that a mailbox holds, whose log may hold very many, only the item's ID
/// ([`item_id`]), by which it reads the key once the other side lacks it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Listed {
	/// The things listed whole.
	pub whole: Vec<Holding>,
	/// The item IDs of wrapped record keys.
	pub record_keys: Vec<[u8; 32]>,
	/// The item IDs of wrapped blob keys.
	pub blob_keys: Vec<[u8; 32]>,
}

impl From<Vec<Holding>> for Listed {
	fn from(whole: Vec<Holding>) -> Self {
		Self {
			whole,
			..Self::default()
		}
	}
}

/// A thing that a side listed and the other lacks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Lacked {
	/// One listed whole.
	Whole(Holding),
	/// A wrapped key listed by its item's ID.
	Key([u8; 32]),
}

/// What a space holds, by item ID, and negentropy over it.
pub(crate) struct Reconciling {
	negentropy: Negentropy<'static, NegentropyStorageVector>,
	held: BTreeMap<[u8; 32], Holding>,
	/// The wrapped keys listed by their items' IDs, each sorted: record keys and blob keys.
	keys: [Vec<[u8; 32]>; 2],
}

impl Reconciling {
	/// Puts everything a space holds into negentropy's set.
	pub(crate) fn new(listed: Listed) -> Result<Self, SyncError> {
		let mut held = BTreeMap::new();
		for holding in listed.whole {
			held.entry(item_id(&holding)).or_insert(holding);
		}
		let keys = [listed.record_keys, listed.blob_keys].map(|mut keys| {
			keys.sort_unstable();
			keys.dedup();
			keys
		});
		let count = held.len() + keys.iter().map(Vec::len).sum::<usize>();
		let mut storage = NegentropyStorageVector::with_capacity(count);
		for (id, holding) in &held {
			storage
				.insert(holding.timestamp(), Id::from_byte_array(*id))
				.map_err(negentropy_error)?;
		}
		for id in keys.iter().flatten() {
			storage
				.insert(0, Id::from_byte_array(*id))
				.map_err(negentropy_error)?;
		}
		storage.seal().map_err(negentropy_error)?;
		let negentropy = Negentropy::owned(storage, FRAME_LIMIT).map_err(negentropy_error)?;
		Ok(Self {
			negentropy,
			held,
			keys,
		})
	}

	/// The initiator's first message.
	pub(crate) fn initiate(&mut self) -> Result<Vec<u8>, SyncError> {
		self.negentropy.initiate().map_err(negentropy_error)
	}

	/// The initiator's answer to a message, adding the IDs that only this side holds to
	/// `have` and those only the other side holds to `need`; `None` once nothing differs
	/// any more.
	pub(crate) fn answer(
		&mut self,
		message: &[u8],
		have: &mut Vec<[u8; 32]>,
		need: &mut Vec<[u8; 32]>,
	) -> Result<Option<Vec<u8>>, SyncError> {
		let (mut haves, mut needs) = (Vec::new(), Vec::new());
		let answer = self
			.negentropy
			.reconcile_with_ids(message, &mut haves, &mut needs)
			.map_err(negentropy_error)?;
		have.extend(haves.iter().map(|id| **id));
		need.extend(needs.iter().map(|id| **id));
		Ok(answer)
	}

	/// The responder's answer to a message.
	pub(crate) fn respond(&mut self, message: &[u8]) -> Result<Vec<u8>, SyncError> {
		self.negentropy.reconcile(message).map_err(negentropy_error)
	}

	/// What this side holds of these IDs, in the order they are to be sent; IDs it does not
	/// hold are left out.
	pub(crate) fn in_order(&self, ids: &[[u8; 32]]) -> Vec<Lacked> {
		let [record_keys, blob_keys] = &self.keys;
		let mut lacked: Vec<_> = ids
			.iter()
			.filter_map(|id| {
				let (order, lacked) = if let Some(holding) = self.held.get(id) {
					(holding.order(), Lacked::Whole(holding.clone()))
				} else if record_keys.binary_search(id).is_ok() {
					(RECORD_KEYS, Lacked::Key(*id))
				} else if blob_keys.binary_search(id).is_ok() {
					(BLOB_KEYS, Lacked::Key(*id))
				} else {
					return None;
				};
				Some((order, id, lacked))
			})
			.collect();
		lacked.sort_by_key(|(order, id, _)| (*order, *id));
		lacked.dedup_by_key(|(_, id, _)| *id);
		lacked.into_iter().map(|(_, _, lacked)| lacked).collect()
	}
}

#[expect(clippy::needless_pass_by_value, reason = "for map_err")]
fn negentropy_error(error: negentropy::Error) -> SyncError {
	SyncError::protocol(format!("negentropy: {error}"))
}
