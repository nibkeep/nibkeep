//! What a [`HeaderLog`](crate::HeaderLog) is kept in: its accepted headers, the changes it
//! rejected, the changes that wait for their parents, and the sealed payloads it holds. A
//! relay keeps them on disk; [`MemoryHeaderStore`] keeps them in memory.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::fmt::Debug;

use nibkeep_base::StatementId;
use nibkeep_crypto::KeyId;

use crate::{Change, ChangeId, LogError, SealedPayload};

/// Who sent a change to a header log: an ID that the log does not read, such as the ID of
/// the key of the replica that uploaded it. The log counts the changes that wait for their
/// parents by it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Uploader(pub [u8; 32]);

impl From<KeyId> for Uploader {
	fn from(key: KeyId) -> Self {
		Self(*key.as_bytes())
	}
}

/// Why a header log rejected a change for good. Each reason depends only on the change's
/// header and on those of the changes it builds on, so every replica decides the same.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Rejection {
	/// A change that governs the space is wrapped with another key than the space's first.
	GoverningEpoch,
	/// One of the change's parents, or one of their ancestors, was rejected.
	RejectedParent,
	/// A change without parents that does not govern the space.
	UngovernedRoot,
	/// A change without parents that governs the space, after its first change.
	SecondRoot,
	/// The change is not later than one of its parents.
	NotAfterParents,
	/// The change purges or restores what it does not build on, or what governs the space,
	/// or it restores and does something else too.
	InvalidPurge,
}

impl Rejection {
	/// The reason as a number, for a store on disk: 1 to 6, in the order of the variants.
	#[must_use]
	pub const fn code(self) -> u8 {
		match self {
			Self::GoverningEpoch => 1,
			Self::RejectedParent => 2,
			Self::UngovernedRoot => 3,
			Self::SecondRoot => 4,
			Self::NotAfterParents => 5,
			Self::InvalidPurge => 6,
		}
	}

	/// The reason whose number [`Rejection::code`] gives, or `None` for another number.
	#[must_use]
	pub const fn from_code(code: u8) -> Option<Self> {
		Some(match code {
			1 => Self::GoverningEpoch,
			2 => Self::RejectedParent,
			3 => Self::UngovernedRoot,
			4 => Self::SecondRoot,
			5 => Self::NotAfterParents,
			6 => Self::InvalidPurge,
			_ => return None,
		})
	}
}

impl From<Rejection> for LogError {
	fn from(rejection: Rejection) -> Self {
		match rejection {
			Rejection::GoverningEpoch => Self::GoverningEpoch,
			Rejection::RejectedParent => Self::RejectedParent,
			Rejection::UngovernedRoot => Self::UngovernedRoot,
			Rejection::SecondRoot => Self::SecondRoot,
			Rejection::NotAfterParents => Self::NotAfterParents,
			Rejection::InvalidPurge => Self::InvalidPurge,
		}
	}
}

/// A change that waits for some of its parents, with who sent it and when.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaitingChange {
	/// The change.
	pub change: Change,
	/// Who sent it. A change that two send waits as the first one's.
	pub uploader: Uploader,
	/// The wall clock time, in milliseconds since 1970, at which it came.
	pub since: u64,
}

/// The storage of a [`HeaderLog`](crate::HeaderLog). Reading and writing may fail where the
/// storage is on disk: [`HeaderStore::Error`] says why.
///
/// A call of the log may write several times. A store on disk runs each call of the log in
/// one transaction, so that a failure leaves nothing of it behind.
pub trait HeaderStore {
	/// Why reading or writing failed.
	type Error: Debug;

	/// The header of an accepted change.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn accepted(&self, id: ChangeId) -> Result<Option<Cow<'_, Change>>, Self::Error>;

	/// How deep an accepted change is in the history: one more than its deepest parent, and
	/// 1 for the first change. A change is deeper than all its ancestors.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn depth(&self, id: ChangeId) -> Result<Option<u64>, Self::Error>;

	/// The parents of an accepted change. A store on disk may read them without the rest of
	/// the header.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn parents(&self, id: ChangeId) -> Result<Option<Vec<ChangeId>>, Self::Error> {
		Ok(self
			.accepted(id)?
			.map(|change| change.parents().iter().copied().collect()))
	}

	/// The accepted changes whose headers seal a statement: one, but for a faulty replica's
	/// changes.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn sealing(&self, statement: StatementId) -> Result<Vec<ChangeId>, Self::Error>;

	/// Of the accepted changes `among`, those that are one of `from` or an ancestor of one.
	/// Only changes deeper than the shallowest of `among` can descend from it, so the walk
	/// from `from` stops at the others. A store on disk may answer in one query.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn ancestors_among(
		&self,
		from: &[ChangeId],
		among: &BTreeSet<ChangeId>,
	) -> Result<BTreeSet<ChangeId>, Self::Error> {
		let mut floor = u64::MAX;
		for &id in among {
			if let Some(depth) = self.depth(id)? {
				floor = floor.min(depth);
			}
		}
		let mut found = BTreeSet::new();
		if floor == u64::MAX {
			return Ok(found);
		}
		let mut to_visit = from.to_vec();
		let mut visited = BTreeSet::new();
		while let Some(id) = to_visit.pop() {
			if !visited.insert(id) {
				continue;
			}
			if among.contains(&id) {
				found.insert(id);
				if found.len() == among.len() {
					break;
				}
			}
			if self.depth(id)?.is_some_and(|depth| depth > floor)
				&& let Some(parents) = self.parents(id)?
			{
				to_visit.extend(parents);
			}
		}
		Ok(found)
	}

	/// Keeps an accepted change at its depth, with the statements its header seals.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be written.
	fn accept(&mut self, change: &Change, depth: u64) -> Result<(), Self::Error>;

	/// Why a change was rejected for good, if it was.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn rejection(&self, id: ChangeId) -> Result<Option<Rejection>, Self::Error>;

	/// Remembers that a change is rejected for good, and why.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be written.
	fn reject(&mut self, id: ChangeId, why: Rejection) -> Result<(), Self::Error>;

	/// A change that waits for its parents.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn waiting(&self, id: ChangeId) -> Result<Option<Cow<'_, WaitingChange>>, Self::Error>;

	/// Keeps a change that waits for its parents, so that [`HeaderStore::waiting_on`] finds
	/// it by each of them.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be written.
	fn wait(&mut self, waiting: &WaitingChange) -> Result<(), Self::Error>;

	/// Forgets a waiting change, and returns it, if it waits.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be written.
	fn unwait(&mut self, id: ChangeId) -> Result<Option<WaitingChange>, Self::Error>;

	/// The waiting changes that name a change as a parent, ordered by ID.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn waiting_on(&self, parent: ChangeId) -> Result<Vec<ChangeId>, Self::Error>;

	/// How many changes that an uploader sent wait.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn waiting_from(&self, uploader: Uploader) -> Result<usize, Self::Error>;

	/// The waiting changes that came at `until` or before, the earliest first.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn waiting_until(&self, until: u64) -> Result<Vec<ChangeId>, Self::Error>;

	/// The sealed payload of a change that the log holds, accepted or waiting.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn payload(&self, id: ChangeId) -> Result<Option<Cow<'_, SealedPayload>>, Self::Error>;

	/// Whether the log holds a change's sealed payload.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn has_payload(&self, id: ChangeId) -> Result<bool, Self::Error> {
		Ok(self.payload(id)?.is_some())
	}

	/// Keeps the sealed payload of a change that the log holds.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be written.
	fn keep_payload(&mut self, id: ChangeId, payload: &SealedPayload) -> Result<(), Self::Error>;

	/// Deletes a change's sealed payload, if the log holds it.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be written.
	fn drop_payload(&mut self, id: ChangeId) -> Result<(), Self::Error>;
}

/// A header log's storage in memory, which never fails.
#[derive(Debug, Default)]
pub struct MemoryHeaderStore {
	/// The accepted changes, with their depths.
	accepted: BTreeMap<ChangeId, (Change, u64)>,
	/// For each sealed statement, the accepted changes that seal it.
	sealing: BTreeMap<StatementId, BTreeSet<ChangeId>>,
	rejected: BTreeMap<ChangeId, Rejection>,
	waiting: BTreeMap<ChangeId, WaitingChange>,
	/// For each parent of a waiting change, the waiting changes that name it.
	waiting_on: BTreeMap<ChangeId, BTreeSet<ChangeId>>,
	/// How many waiting changes each uploader sent.
	waiting_from: BTreeMap<Uploader, usize>,
	/// The waiting changes by when they came.
	waiting_since: BTreeSet<(u64, ChangeId)>,
	payloads: BTreeMap<ChangeId, SealedPayload>,
}

impl MemoryHeaderStore {
	/// How many changes are accepted.
	#[must_use]
	pub fn accepted_count(&self) -> usize {
		self.accepted.len()
	}

	/// How many changes wait for their parents.
	#[must_use]
	pub fn waiting_count(&self) -> usize {
		self.waiting.len()
	}

	/// The changes rejected for good, with why.
	#[must_use]
	pub const fn rejected(&self) -> &BTreeMap<ChangeId, Rejection> {
		&self.rejected
	}
}

impl HeaderStore for MemoryHeaderStore {
	type Error = Infallible;

	fn accepted(&self, id: ChangeId) -> Result<Option<Cow<'_, Change>>, Infallible> {
		Ok(self
			.accepted
			.get(&id)
			.map(|(change, _)| Cow::Borrowed(change)))
	}

	fn depth(&self, id: ChangeId) -> Result<Option<u64>, Infallible> {
		Ok(self.accepted.get(&id).map(|&(_, depth)| depth))
	}

	fn sealing(&self, statement: StatementId) -> Result<Vec<ChangeId>, Infallible> {
		Ok(self
			.sealing
			.get(&statement)
			.map_or_else(Vec::new, |changes| changes.iter().copied().collect()))
	}

	fn accept(&mut self, change: &Change, depth: u64) -> Result<(), Infallible> {
		let id = change.id();
		for &statement in change.sealed().keys() {
			self.sealing.entry(statement).or_default().insert(id);
		}
		self.accepted.insert(id, (change.clone(), depth));
		Ok(())
	}

	fn rejection(&self, id: ChangeId) -> Result<Option<Rejection>, Infallible> {
		Ok(self.rejected.get(&id).copied())
	}

	fn reject(&mut self, id: ChangeId, why: Rejection) -> Result<(), Infallible> {
		self.rejected.insert(id, why);
		Ok(())
	}

	fn waiting(&self, id: ChangeId) -> Result<Option<Cow<'_, WaitingChange>>, Infallible> {
		Ok(self.waiting.get(&id).map(Cow::Borrowed))
	}

	fn wait(&mut self, waiting: &WaitingChange) -> Result<(), Infallible> {
		let id = waiting.change.id();
		if self.waiting.contains_key(&id) {
			return Ok(());
		}
		for &parent in waiting.change.parents() {
			self.waiting_on.entry(parent).or_default().insert(id);
		}
		*self.waiting_from.entry(waiting.uploader).or_default() += 1;
		self.waiting_since.insert((waiting.since, id));
		self.waiting.insert(id, waiting.clone());
		Ok(())
	}

	fn unwait(&mut self, id: ChangeId) -> Result<Option<WaitingChange>, Infallible> {
		let Some(waiting) = self.waiting.remove(&id) else {
			return Ok(None);
		};
		for parent in waiting.change.parents() {
			if let Some(children) = self.waiting_on.get_mut(parent) {
				children.remove(&id);
				if children.is_empty() {
					self.waiting_on.remove(parent);
				}
			}
		}
		if let Some(count) = self.waiting_from.get_mut(&waiting.uploader) {
			*count -= 1;
			if *count == 0 {
				self.waiting_from.remove(&waiting.uploader);
			}
		}
		self.waiting_since.remove(&(waiting.since, id));
		Ok(Some(waiting))
	}

	fn waiting_on(&self, parent: ChangeId) -> Result<Vec<ChangeId>, Infallible> {
		Ok(self
			.waiting_on
			.get(&parent)
			.map_or_else(Vec::new, |children| children.iter().copied().collect()))
	}

	fn waiting_from(&self, uploader: Uploader) -> Result<usize, Infallible> {
		Ok(self.waiting_from.get(&uploader).copied().unwrap_or(0))
	}

	fn waiting_until(&self, until: u64) -> Result<Vec<ChangeId>, Infallible> {
		Ok(self
			.waiting_since
			.iter()
			.take_while(|&&(since, _)| since <= until)
			.map(|&(_, id)| id)
			.collect())
	}

	fn payload(&self, id: ChangeId) -> Result<Option<Cow<'_, SealedPayload>>, Infallible> {
		Ok(self.payloads.get(&id).map(Cow::Borrowed))
	}

	fn keep_payload(&mut self, id: ChangeId, payload: &SealedPayload) -> Result<(), Infallible> {
		self.payloads.insert(id, payload.clone());
		Ok(())
	}

	fn drop_payload(&mut self, id: ChangeId) -> Result<(), Infallible> {
		self.payloads.remove(&id);
		Ok(())
	}
}
