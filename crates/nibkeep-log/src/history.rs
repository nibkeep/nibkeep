//! What a log's history is kept in: the changes it accepted, with their payloads and keys
//! as far as it has them, and what they say for good, such as which change holds each sealed
//! statement and what was purged; and the wrapped keys of sealed blobs, found by what they
//! say. The log works on these lookups alone, so that the same logic reads its history from
//! memory and from the log file on disk ([technical design: the state file]).
//!
//! [technical design: the state file]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#75-the-state-file

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::fmt::Debug;
use std::marker::PhantomData;

use nibkeep_base::{Hash, StatementId};

use crate::keys::{Claim, Says};
use crate::{
	Change, ChangeId, SealedPayload, SealedRecipe, WrappedBlobKey, WrappedChangeKey, WrappedKey,
};

/// What became of an accepted change's payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Status {
	/// Its payload, or a key that opens it, is not there yet: its operations wait.
	Pending,
	/// Its operations are applied.
	Applied,
	/// It adds nothing: for good, as its payload does not open with its key, or does not
	/// have the form it must, or the change was purged; or while its payload writes plainly
	/// what its author knew to be secret. What its header says is acted on.
	Ignored,
	/// It does not count, for now: its author is not listed, or was revoked, and not every
	/// replica that revoked it had the change. Its operations are not applied, and what its
	/// header says is not acted on, until it counts.
	SetAside,
}

/// An accepted change, with what the log has of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Accepted {
	/// The change.
	pub change: Change,
	/// How deep it is in the history: one more than its deepest parent, and 1 for a change
	/// without parents. A change is deeper than all its ancestors, so an ancestry check
	/// looks only at changes deeper than the ancestor it looks for.
	pub depth: u64,
	/// Its sealed payload, if the log has it.
	pub payload: Option<SealedPayload>,
	/// Its sealed recipe, if its header names one and the log has it: only beside its payload.
	pub recipe: Option<SealedRecipe>,
	/// Its wrapped key: one that the log knows to be good, or a few that it cannot check yet.
	pub keys: Vec<WrappedChangeKey>,
	/// What became of its payload.
	pub status: Status,
}

impl Accepted {
	/// Whether it lacks its recipe: its payload was opened, its header names a recipe, and the
	/// log has none.
	#[must_use]
	pub fn lacks_recipe(&self) -> bool {
		matches!(self.status, Status::Applied | Status::Ignored)
			&& self.payload.is_some()
			&& self.recipe.is_none()
			&& self.change.recipe().is_some()
	}

	/// Whether the log holds its sealed payload and a wrapped key, and lacks no recipe of it,
	/// as [`Summary::complete`] says.
	#[must_use]
	pub fn is_complete(&self) -> bool {
		self.payload.is_some() && !self.keys.is_empty() && !self.lacks_recipe()
	}
}

/// What another replica needs to know of an accepted change to tell whether it holds the
/// same: its ID, its timestamp's milliseconds, its depth, and whether the log holds its
/// payload and a key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Summary {
	/// The change.
	pub id: ChangeId,
	/// The milliseconds of its timestamp.
	pub millis: u64,
	/// Its depth, as [`Accepted::depth`] says.
	pub depth: u64,
	/// Whether the log holds its sealed payload and a wrapped key, and lacks no recipe of it:
	/// it lacks one that the header names, once it opened the payload, unless it deleted it.
	pub complete: bool,
}

/// The storage of a log's history. Reading and writing may fail where the storage is on
/// disk: [`History::Error`] says why.
pub trait History {
	/// Why reading or writing failed.
	type Error: Debug;

	/// An accepted change, with what the log has of it.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn get(&self, id: ChangeId) -> Result<Option<Cow<'_, Accepted>>, Self::Error>;

	/// An accepted change's header alone.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn change(&self, id: ChangeId) -> Result<Option<Cow<'_, Change>>, Self::Error> {
		Ok(self.get(id)?.map(|accepted| match accepted {
			Cow::Borrowed(accepted) => Cow::Borrowed(&accepted.change),
			Cow::Owned(accepted) => Cow::Owned(accepted.change),
		}))
	}

	/// What became of an accepted change's payload.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn status(&self, id: ChangeId) -> Result<Option<Status>, Self::Error> {
		Ok(self.get(id)?.map(|accepted| accepted.status))
	}

	/// How deep an accepted change is in the history.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn depth(&self, id: ChangeId) -> Result<Option<u64>, Self::Error> {
		Ok(self.get(id)?.map(|accepted| accepted.depth))
	}

	/// Whether a change is accepted.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn contains(&self, id: ChangeId) -> Result<bool, Self::Error> {
		Ok(self.depth(id)?.is_some())
	}

	/// The accepted changes, ordered by ID.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn ids(&self) -> Result<Vec<ChangeId>, Self::Error>;

	/// Every accepted change in short, as [`Summary`] says, ordered by ID.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn summaries(&self) -> Result<Vec<Summary>, Self::Error> {
		let mut summaries = Vec::new();
		for id in self.ids()? {
			if let Some(accepted) = self.get(id)? {
				summaries.push(Summary {
					id,
					millis: accepted.change.timestamp().millis(),
					depth: accepted.depth,
					complete: accepted.is_complete(),
				});
			}
		}
		Ok(summaries)
	}

	/// Whether the accepted change `later` is `earlier` or builds on it, if the storage can tell
	/// at once; otherwise `None`, and the log goes from parent to parent.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn builds_on(&self, later: ChangeId, earlier: ChangeId) -> Result<Option<bool>, Self::Error> {
		let _ = (later, earlier);
		Ok(None)
	}

	/// The accepted changes that the author of an accepted change made next, in the order of
	/// their times and then of their IDs: at most `at_most`. A storage that can find them at
	/// once says so.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn next_of_author(
		&self,
		change: ChangeId,
		at_most: usize,
	) -> Result<Vec<ChangeId>, Self::Error> {
		next_of_author_one_by_one(self, change, at_most)
	}

	/// How many changes are accepted.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn count(&self) -> Result<usize, Self::Error>;

	/// The accepted changes that no other names as a parent.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn heads(&self) -> Result<BTreeSet<ChangeId>, Self::Error>;

	/// The accepted changes whose operations wait for their payloads or keys, ordered by ID.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn pending(&self) -> Result<Vec<ChangeId>, Self::Error>;

	/// The accepted changes that govern the space, ordered by ID.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn governing(&self) -> Result<Vec<ChangeId>, Self::Error> {
		let mut governing = Vec::new();
		for id in self.ids()? {
			if self
				.change(id)?
				.is_some_and(|change| change.kind() == crate::Kind::Governing)
			{
				governing.push(id);
			}
		}
		Ok(governing)
	}

	/// The accepted changes that are set aside, ordered by ID.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn set_aside(&self) -> Result<Vec<ChangeId>, Self::Error> {
		let mut set_aside = Vec::new();
		for id in self.ids()? {
			if self
				.get(id)?
				.is_some_and(|accepted| accepted.status == Status::SetAside)
			{
				set_aside.push(id);
			}
		}
		Ok(set_aside)
	}

	/// The accepted changes that purge changes and add their operations, which may state
	/// statements again, ordered by ID.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn purging(&self) -> Result<Vec<ChangeId>, Self::Error>;

	/// The accepted change that holds a sealed statement.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn holder(&self, statement: StatementId) -> Result<Option<ChangeId>, Self::Error>;

	/// The sealed statements, ordered by ID.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn sealed(&self) -> Result<Vec<StatementId>, Self::Error>;

	/// The changes whose keys and payloads were destroyed, ordered by ID.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn purged_changes(&self) -> Result<Vec<ChangeId>, Self::Error>;

	/// Whether a change's key and payload were destroyed.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn is_change_purged(&self, id: ChangeId) -> Result<bool, Self::Error>;

	/// Whether a secret statement's record key was destroyed.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn is_statement_purged(&self, statement: StatementId) -> Result<bool, Self::Error>;

	/// The secret statements whose record keys were destroyed, ordered by ID.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn purged_statements(&self) -> Result<Vec<StatementId>, Self::Error>;

	/// The sealed hashes of the blobs whose keys were destroyed, ordered by hash.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn purged_blobs(&self) -> Result<Vec<Hash>, Self::Error>;

	/// The wrapped keys kept for a sealed blob, in the order they were given in.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn blob_keys(&self, sealed: &Hash) -> Result<Vec<WrappedBlobKey>, Self::Error>;

	/// Whether a wrapped key is kept for a sealed blob.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn has_blob_key(&self, sealed: &Hash) -> Result<bool, Self::Error> {
		Ok(!self.blob_keys(sealed)?.is_empty())
	}

	/// Whether these are the wrapped keys kept for a sealed blob, kept with what each says
	/// here.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn blob_keys_are(
		&self,
		sealed: &Hash,
		keys: &[(WrappedBlobKey, Says)],
	) -> Result<bool, Self::Error>;

	/// The wrapped record keys kept for a secret statement.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn record_keys(&self, statement: StatementId) -> Result<Vec<WrappedKey>, Self::Error>;

	/// Every wrapped record key, ordered by the ID of its statement.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn all_record_keys(&self) -> Result<Vec<(StatementId, WrappedKey)>, Self::Error>;

	/// Keeps these wrapped record keys for a secret statement, in place of those before.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be written.
	fn set_record_keys(
		&mut self,
		statement: StatementId,
		keys: &[WrappedKey],
	) -> Result<(), Self::Error>;

	/// The sealed blobs with a wrapped key that says `claim`, ordered by hash. A storage may
	/// name others beside them, so whoever asks opens the keys of each.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn blobs_claimed(&self, claim: Claim) -> Result<Vec<Hash>, Self::Error>;

	/// The wrapped keys of the blobs that [`History::blobs_claimed`] gives, by blob, those of
	/// one blob in their order.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn keys_claimed(&self, claim: Claim) -> Result<Vec<(Hash, Vec<WrappedBlobKey>)>, Self::Error> {
		(self.blobs_claimed(claim)?.into_iter())
			.map(|sealed| Ok((sealed, self.blob_keys(&sealed)?)))
			.collect()
	}

	/// The sealed blobs with a wrapped key that says that they hold a content which a key of
	/// another blob says too, ordered by hash. As [`History::blobs_claimed`], it may name others
	/// beside them.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn blobs_claimed_alike(&self) -> Result<Vec<Hash>, Self::Error>;

	/// The sealed blobs that wrapped keys are kept for, ordered by hash.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn keyed_blobs(&self) -> Result<Vec<Hash>, Self::Error>;

	/// Every wrapped key of a sealed blob, ordered by the blob's hash, and those of one blob
	/// in the order they were given in.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn all_blob_keys(&self) -> Result<Vec<(Hash, WrappedBlobKey)>, Self::Error>;

	/// Whether a sealed blob's key was destroyed.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn is_blob_purged(&self, sealed: &Hash) -> Result<bool, Self::Error> {
		Ok(self.purged_blobs()?.binary_search(sealed).is_ok())
	}

	/// Keeps an accepted change, which becomes a head in place of its parents.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be written.
	fn add(&mut self, accepted: &Accepted) -> Result<(), Self::Error>;

	/// Keeps what the log now has of an accepted change: its payload and keys, and what
	/// became of its payload.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be written.
	fn update(
		&mut self,
		id: ChangeId,
		payload: Option<&SealedPayload>,
		keys: &[WrappedChangeKey],
		status: Status,
	) -> Result<(), Self::Error>;

	/// Keeps the sealed recipe of an accepted change whose payload is there: the one that its
	/// header names.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be written.
	fn keep_recipe(&mut self, id: ChangeId, recipe: &SealedRecipe) -> Result<(), Self::Error>;

	/// Records the change that holds a sealed statement.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be written.
	fn set_holder(&mut self, statement: StatementId, change: ChangeId) -> Result<(), Self::Error>;

	/// Records that a change's key and payload were destroyed, and drops them, with its recipe.
	/// The change then adds nothing, unless it is set aside, which it stays.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be written.
	fn purge_change(&mut self, id: ChangeId) -> Result<(), Self::Error>;

	/// Records that a secret statement's record key was destroyed.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be written.
	fn purge_statement(&mut self, statement: StatementId) -> Result<(), Self::Error>;

	/// Keeps these wrapped keys for a sealed blob, each with what it says, in place of those
	/// kept before; none if there are none.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be written.
	fn set_blob_keys(
		&mut self,
		sealed: Hash,
		keys: &[(WrappedBlobKey, Says)],
	) -> Result<(), Self::Error>;

	/// Records that a sealed blob's key was destroyed.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be written.
	fn purge_blob(&mut self, sealed: Hash) -> Result<(), Self::Error>;

	/// Forgets that a change's key and payload were destroyed, after the change that
	/// destroyed them was set aside: it is pending again, without them, until another
	/// replica sends them.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be written.
	fn unpurge_change(&mut self, id: ChangeId) -> Result<(), Self::Error>;

	/// Forgets that a secret statement's record key was destroyed.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be written.
	fn unpurge_statement(&mut self, statement: StatementId) -> Result<(), Self::Error>;

	/// Forgets that a sealed blob's key was destroyed.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be written.
	fn unpurge_blob(&mut self, sealed: Hash) -> Result<(), Self::Error>;

	/// Forgets everything, to take the changes back again.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be written.
	fn clear(&mut self) -> Result<(), Self::Error>;
}

/// What [`History::next_of_author`] answers, by a look at every accepted change.
///
/// # Errors
///
/// Returns an error if the storage cannot be read.
pub fn next_of_author_one_by_one<H: History + ?Sized>(
	history: &H,
	change: ChangeId,
	at_most: usize,
) -> Result<Vec<ChangeId>, H::Error> {
	let Some(change) = history.change(change)?.map(Cow::into_owned) else {
		return Ok(Vec::new());
	};
	let after = (change.timestamp(), change.id());
	let mut next = Vec::new();
	for id in history.ids()? {
		if let Some(other) = history.change(id)?
			&& other.author() == change.author()
			&& (other.timestamp(), id) > after
		{
			next.push((other.timestamp(), id));
		}
	}
	next.sort_unstable();
	next.truncate(at_most);
	Ok(next.into_iter().map(|(_, id)| id).collect())
}

/// The wrapped keys of sealed blobs, in memory, found by what they say.
#[derive(Clone, Debug, Default)]
pub struct BlobKeys {
	keys: BTreeMap<Hash, Vec<(WrappedBlobKey, Says)>>,
	claims: BTreeMap<Claim, BTreeSet<Hash>>,
}

impl BlobKeys {
	/// The wrapped keys of a sealed blob, each with what it says.
	#[must_use]
	pub fn of(&self, sealed: &Hash) -> &[(WrappedBlobKey, Says)] {
		self.keys.get(sealed).map_or(&[], Vec::as_slice)
	}

	/// Keeps these wrapped keys for a sealed blob, in place of those before.
	pub fn set(&mut self, sealed: Hash, keys: &[(WrappedBlobKey, Says)]) {
		for (_, says) in self.keys.remove(&sealed).unwrap_or_default() {
			for claim in says.claims() {
				if let Some(claimed) = self.claims.get_mut(&claim) {
					claimed.remove(&sealed);
					if claimed.is_empty() {
						self.claims.remove(&claim);
					}
				}
			}
		}
		if keys.is_empty() {
			return;
		}
		for claim in keys.iter().flat_map(|(_, says)| says.claims()) {
			self.claims.entry(claim).or_default().insert(sealed);
		}
		self.keys.insert(sealed, keys.to_vec());
	}

	/// The sealed blobs with a key that says `claim`, ordered by hash.
	pub fn claimed(&self, claim: Claim) -> impl Iterator<Item = Hash> {
		self.claims.get(&claim).into_iter().flatten().copied()
	}

	/// The sealed blobs with a key that says that they hold a content which a key of another
	/// blob says too, ordered by hash.
	#[must_use]
	pub fn claimed_alike(&self) -> BTreeSet<Hash> {
		(self.claims.iter())
			.filter(|(claim, blobs)| matches!(claim, Claim::Content(_)) && blobs.len() > 1)
			.flat_map(|(_, blobs)| blobs.iter().copied())
			.collect()
	}

	/// The sealed blobs that there are keys for, ordered by hash.
	pub fn sealed(&self) -> impl Iterator<Item = Hash> {
		self.keys.keys().copied()
	}

	/// Every wrapped key, ordered by the sealed hash of its blob.
	pub fn all(&self) -> impl Iterator<Item = (Hash, &WrappedBlobKey)> {
		(self.keys.iter()).flat_map(|(sealed, keys)| keys.iter().map(|(key, _)| (*sealed, key)))
	}

	/// Whether there are none.
	#[must_use]
	pub fn is_empty(&self) -> bool {
		self.keys.is_empty()
	}
}

/// A log's history in memory. It never fails, so it takes the error type of the storage of
/// the log's state, `E`.
#[derive(Debug)]
pub struct MemoryHistory<E = Infallible> {
	accepted: BTreeMap<ChangeId, Accepted>,
	governing: BTreeSet<ChangeId>,
	heads: BTreeSet<ChangeId>,
	holders: BTreeMap<StatementId, ChangeId>,
	purged_changes: BTreeSet<ChangeId>,
	purged_statements: BTreeSet<StatementId>,
	purged_blobs: BTreeSet<Hash>,
	record_keys: BTreeMap<StatementId, Vec<WrappedKey>>,
	blob_keys: BlobKeys,
	error: PhantomData<fn() -> E>,
}

impl<E> Default for MemoryHistory<E> {
	fn default() -> Self {
		Self {
			accepted: BTreeMap::new(),
			governing: BTreeSet::new(),
			heads: BTreeSet::new(),
			holders: BTreeMap::new(),
			purged_changes: BTreeSet::new(),
			purged_statements: BTreeSet::new(),
			purged_blobs: BTreeSet::new(),
			record_keys: BTreeMap::new(),
			blob_keys: BlobKeys::default(),
			error: PhantomData,
		}
	}
}

impl<E: Debug> History for MemoryHistory<E> {
	type Error = E;

	fn get(&self, id: ChangeId) -> Result<Option<Cow<'_, Accepted>>, E> {
		Ok(self.accepted.get(&id).map(Cow::Borrowed))
	}

	fn contains(&self, id: ChangeId) -> Result<bool, E> {
		Ok(self.accepted.contains_key(&id))
	}

	fn ids(&self) -> Result<Vec<ChangeId>, E> {
		Ok(self.accepted.keys().copied().collect())
	}

	fn count(&self) -> Result<usize, E> {
		Ok(self.accepted.len())
	}

	fn heads(&self) -> Result<BTreeSet<ChangeId>, E> {
		Ok(self.heads.clone())
	}

	fn pending(&self) -> Result<Vec<ChangeId>, E> {
		Ok(self
			.accepted
			.iter()
			.filter(|(_, accepted)| accepted.status == Status::Pending)
			.map(|(&id, _)| id)
			.collect())
	}

	fn governing(&self) -> Result<Vec<ChangeId>, E> {
		Ok(self.governing.iter().copied().collect())
	}

	fn purging(&self) -> Result<Vec<ChangeId>, E> {
		Ok(self
			.accepted
			.iter()
			.filter(|(_, accepted)| {
				accepted.status == Status::Applied && !accepted.change.purges().changes.is_empty()
			})
			.map(|(&id, _)| id)
			.collect())
	}

	fn holder(&self, statement: StatementId) -> Result<Option<ChangeId>, E> {
		Ok(self.holders.get(&statement).copied())
	}

	fn sealed(&self) -> Result<Vec<StatementId>, E> {
		Ok(self.holders.keys().copied().collect())
	}

	fn purged_changes(&self) -> Result<Vec<ChangeId>, E> {
		Ok(self.purged_changes.iter().copied().collect())
	}

	fn is_change_purged(&self, id: ChangeId) -> Result<bool, E> {
		Ok(self.purged_changes.contains(&id))
	}

	fn is_statement_purged(&self, statement: StatementId) -> Result<bool, E> {
		Ok(self.purged_statements.contains(&statement))
	}

	fn purged_statements(&self) -> Result<Vec<StatementId>, E> {
		Ok(self.purged_statements.iter().copied().collect())
	}

	fn purged_blobs(&self) -> Result<Vec<Hash>, E> {
		Ok(self.purged_blobs.iter().copied().collect())
	}

	fn blob_keys(&self, sealed: &Hash) -> Result<Vec<WrappedBlobKey>, E> {
		Ok((self.blob_keys.of(sealed).iter())
			.map(|(key, _)| key.clone())
			.collect())
	}

	fn blob_keys_are(&self, sealed: &Hash, keys: &[(WrappedBlobKey, Says)]) -> Result<bool, E> {
		Ok(self.blob_keys.of(sealed) == keys)
	}

	fn record_keys(&self, statement: StatementId) -> Result<Vec<WrappedKey>, E> {
		Ok(self
			.record_keys
			.get(&statement)
			.cloned()
			.unwrap_or_default())
	}

	fn all_record_keys(&self) -> Result<Vec<(StatementId, WrappedKey)>, E> {
		Ok((self.record_keys.iter())
			.flat_map(|(&statement, keys)| keys.iter().map(move |key| (statement, key.clone())))
			.collect())
	}

	fn set_record_keys(&mut self, statement: StatementId, keys: &[WrappedKey]) -> Result<(), E> {
		if keys.is_empty() {
			self.record_keys.remove(&statement);
		} else {
			self.record_keys.insert(statement, keys.to_vec());
		}
		Ok(())
	}

	fn blobs_claimed(&self, claim: Claim) -> Result<Vec<Hash>, E> {
		Ok(self.blob_keys.claimed(claim).collect())
	}

	fn blobs_claimed_alike(&self) -> Result<Vec<Hash>, E> {
		Ok(self.blob_keys.claimed_alike().into_iter().collect())
	}

	fn keyed_blobs(&self) -> Result<Vec<Hash>, E> {
		Ok(self.blob_keys.sealed().collect())
	}

	fn all_blob_keys(&self) -> Result<Vec<(Hash, WrappedBlobKey)>, E> {
		Ok((self.blob_keys.all())
			.map(|(sealed, key)| (sealed, key.clone()))
			.collect())
	}

	fn is_blob_purged(&self, sealed: &Hash) -> Result<bool, E> {
		Ok(self.purged_blobs.contains(sealed))
	}

	fn add(&mut self, accepted: &Accepted) -> Result<(), E> {
		let id = accepted.change.id();
		for parent in accepted.change.parents() {
			self.heads.remove(parent);
		}
		self.heads.insert(id);
		if accepted.change.kind() == crate::Kind::Governing {
			self.governing.insert(id);
		}
		self.accepted.insert(id, accepted.clone());
		Ok(())
	}

	fn update(
		&mut self,
		id: ChangeId,
		payload: Option<&SealedPayload>,
		keys: &[WrappedChangeKey],
		status: Status,
	) -> Result<(), E> {
		if let Some(accepted) = self.accepted.get_mut(&id) {
			accepted.payload = payload.cloned();
			accepted.keys = keys.to_vec();
			accepted.status = status;
		}
		Ok(())
	}

	fn keep_recipe(&mut self, id: ChangeId, recipe: &SealedRecipe) -> Result<(), E> {
		if let Some(accepted) = self.accepted.get_mut(&id) {
			accepted.recipe = Some(recipe.clone());
		}
		Ok(())
	}

	fn set_holder(&mut self, statement: StatementId, change: ChangeId) -> Result<(), E> {
		self.holders.insert(statement, change);
		Ok(())
	}

	fn purge_change(&mut self, id: ChangeId) -> Result<(), E> {
		self.purged_changes.insert(id);
		if let Some(accepted) = self.accepted.get_mut(&id) {
			accepted.payload = None;
			accepted.recipe = None;
			accepted.keys.clear();
			// A change set aside stays so, to be decided on again.
			if accepted.status != Status::SetAside {
				accepted.status = Status::Ignored;
			}
		}
		Ok(())
	}

	fn purge_statement(&mut self, statement: StatementId) -> Result<(), E> {
		self.purged_statements.insert(statement);
		Ok(())
	}

	fn set_blob_keys(&mut self, sealed: Hash, keys: &[(WrappedBlobKey, Says)]) -> Result<(), E> {
		self.blob_keys.set(sealed, keys);
		Ok(())
	}

	fn purge_blob(&mut self, sealed: Hash) -> Result<(), E> {
		self.purged_blobs.insert(sealed);
		Ok(())
	}

	fn unpurge_change(&mut self, id: ChangeId) -> Result<(), E> {
		self.purged_changes.remove(&id);
		if let Some(accepted) = self.accepted.get_mut(&id)
			&& accepted.status == Status::Ignored
		{
			accepted.status = Status::Pending;
		}
		Ok(())
	}

	fn unpurge_statement(&mut self, statement: StatementId) -> Result<(), E> {
		self.purged_statements.remove(&statement);
		Ok(())
	}

	fn unpurge_blob(&mut self, sealed: Hash) -> Result<(), E> {
		self.purged_blobs.remove(&sealed);
		Ok(())
	}

	fn clear(&mut self) -> Result<(), E> {
		*self = Self::default();
		Ok(())
	}
}
