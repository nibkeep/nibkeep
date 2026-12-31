//! What a purge takes away, told before the log takes it in: so that a replica can first give
//! the versions of files that it reads from what goes another source ([files: purges]).
//!
//! [files: purges]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/files.md#7-purging-versions

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use nibkeep_base::{ChangeId, Hash, StatementId};
use nibkeep_governance::rules::View;
use nibkeep_model::storage::Statements;
use nibkeep_model::{FieldName, Operation};

use super::{Held, Log, read_payload};
use crate::history::{History, Status};
use crate::{Change, Kind, LogError, Parcel, Payload, SpaceKeys};

/// A change that the log is about to take in.
enum Coming<'a> {
	/// The one that arrived.
	This(&'a Parcel),
	/// One that waited for it.
	Waiting(&'a Held),
}

impl Coming<'_> {
	fn change(&self) -> &Change {
		match self {
			Self::This(parcel) => &parcel.change,
			Self::Waiting(held) => &held.change,
		}
	}

	fn parcel(&self) -> Cow<'_, Parcel> {
		match self {
			Self::This(parcel) => Cow::Borrowed(parcel),
			Self::Waiting(held) => Cow::Owned(held.parcel()),
		}
	}
}

impl<S: Statements, H: History<Error = S::Error>> Log<S, H> {
	/// The purges that may come to count as the log takes a change in, as what it holds now
	/// tells, each with what is there of it: the change itself, those that wait and that it
	/// completes, and with one that governs the space, those that were set aside. None if the
	/// log holds the change already, refuses it, or keeps it waiting.
	///
	/// # Errors
	///
	/// Returns [`LogError::Storage`] if the history cannot be read.
	pub fn purges_with(&self, parcel: &Parcel, keys: &SpaceKeys) -> Result<Vec<Parcel>, LogError> {
		let id = parcel.id();
		let governs = parcel.change.kind() == Kind::Governing;
		if parcel.change.purges().is_empty() && !governs && !self.is_awaited(id) {
			return Ok(Vec::new());
		}
		if self.read(self.history.contains(id))? || !self.parents_accepted(&parcel.change)? {
			return Ok(Vec::new());
		}
		// One that the log refuses takes nothing away.
		if parcel.change.space() != self.space || parcel.change.verify().is_err() {
			return Ok(Vec::new());
		}
		// The change, and those that it completes, each after what it builds on.
		let mut coming = vec![Coming::This(parcel)];
		let mut completed = BTreeSet::from([id]);
		let mut at = 0;
		while let Some(parent) = coming.get(at).map(|coming| coming.change().id()) {
			at += 1;
			for child in self.waiting_on.get(&parent).into_iter().flatten() {
				let Some(held) = self.waiting.get(child) else {
					continue;
				};
				let mut is_ready = !completed.contains(child);
				for needed in held.change.parents() {
					is_ready = is_ready
						&& (completed.contains(needed)
							|| self.read(self.history.contains(*needed))?);
				}
				if is_ready {
					completed.insert(*child);
					coming.push(Coming::Waiting(held));
				}
			}
		}
		let mut purges = Vec::new();
		if (coming.iter()).any(|coming| coming.change().kind() == Kind::Governing) {
			purges = self.purges_set_aside()?;
		}
		if (coming.iter()).all(|coming| coming.change().purges().is_empty()) {
			return Ok(purges);
		}
		let governance = self.governance(keys)?;
		let view = governance.view().filter(|_| governance.governed());
		let mut told: BTreeMap<ChangeId, BTreeSet<ChangeId>> = BTreeMap::new();
		for coming in &coming {
			let change = coming.change();
			let counts = if let Some(view) = view {
				let known = self.known_through(change, view, &told)?;
				let counts = change.purges().is_empty()
					|| self.counts_knowing(change, None, (&governance, view), &known, |_| false)?;
				told.insert(change.id(), known);
				counts
			} else {
				governance.counts(change, |_| false)
			};
			if counts && !change.purges().is_empty() {
				purges.push(coming.parcel().into_owned());
			}
		}
		Ok(purges)
	}

	/// The purges that are set aside, which a change that governs the space may bring back.
	///
	/// # Errors
	///
	/// Returns [`LogError::Storage`] if the history cannot be read.
	pub fn purges_set_aside(&self) -> Result<Vec<Parcel>, LogError> {
		self.purges_among(&self.read(self.history.set_aside())?)
	}

	/// Those of these changes that purge and are set aside.
	///
	/// # Errors
	///
	/// Returns [`LogError::Storage`] if the history cannot be read.
	pub fn purges_among(&self, changes: &[ChangeId]) -> Result<Vec<Parcel>, LogError> {
		let mut purges = Vec::new();
		for &id in changes {
			if self.read(self.history.status(id))? == Some(Status::SetAside)
				&& let Some(parcel) = self.read(self.parcel(id))?
				&& !parcel.change.purges().is_empty()
			{
				purges.push(parcel);
			}
		}
		Ok(purges)
	}

	/// The governing changes that a change builds on, whose parents are accepted, or are among
	/// those that `told` tells this of.
	fn known_through(
		&self,
		change: &Change,
		view: &View,
		told: &BTreeMap<ChangeId, BTreeSet<ChangeId>>,
	) -> Result<BTreeSet<ChangeId>, LogError> {
		let mut known = BTreeSet::new();
		for parent in change.parents() {
			match told.get(parent) {
				Some(theirs) => known.extend(theirs.iter().copied()),
				None => known.extend(self.known_by_parent(*parent, view)?),
			}
		}
		Ok(known)
	}

	/// The contents that waiting changes state in this field, as far as this replica can read
	/// them.
	#[must_use]
	pub fn contents_waiting(&self, field: &FieldName, keys: &SpaceKeys) -> BTreeSet<Hash> {
		let mut contents = BTreeSet::new();
		for held in self.waiting.values() {
			let payload = (held.payload.as_ref())
				.and_then(|payload| held.change.open_with_any(payload, &held.keys, keys).ok())
				.flatten();
			for operation in payload.iter().flat_map(Payload::all_operations) {
				if let Operation::Assert { statement, .. } = operation
					&& statement.field == *field
				{
					contents.extend(statement.value.as_content());
				}
			}
		}
		contents
	}

	/// The changes whose payloads go with these purges, of those that are still here, and the
	/// ordinary statements that go with them: those that no other change states, and no purge
	/// states again. Where a purge's payload cannot be read, as before its key came, every
	/// statement of the changes that it purges counts as one that goes.
	///
	/// # Errors
	///
	/// Returns [`LogError::Storage`] if the state or the history cannot be read.
	pub fn purged_by_these(
		&self,
		purges: &[Parcel],
		keys: &SpaceKeys,
	) -> Result<(BTreeSet<ChangeId>, BTreeSet<StatementId>), LogError> {
		let (mut changes, mut going) = (BTreeSet::new(), BTreeSet::new());
		for purge in purges {
			for &purged in &purge.change.purges().changes {
				let Some(accepted) = self.read(self.history.get(purged))? else {
					continue;
				};
				if accepted.payload.is_none() || !changes.insert(purged) {
					continue;
				}
				if let Some(payload) = read_payload(&accepted, keys).ok().flatten() {
					going.extend(self.stated(payload.all_operations())?);
				}
			}
		}
		// What one of the purges states again stays, unless another of them purges that one.
		for purge in purges {
			let is_purged = |other: &Parcel| other.change.purges().changes.contains(&purge.id());
			if purges.iter().any(is_purged) {
				continue;
			}
			let payload = (purge.payload.as_ref())
				.filter(|payload| payload.hash() == *purge.change.payload_hash())
				.and_then(|payload| {
					(purge.change)
						.open_with_any(payload, &purge.keys, keys)
						.ok()
				})
				.flatten();
			let operations = payload.iter().flat_map(Payload::all_operations);
			for statement in self.stated(operations)? {
				going.remove(&statement);
			}
		}
		let going = self.stated_only_by(going, &changes, keys)?;
		Ok((changes, going))
	}

	/// The ordinary statements that operations state, by the IDs that they go by in the state.
	fn stated<'a>(
		&self,
		operations: impl IntoIterator<Item = &'a Operation>,
	) -> Result<BTreeSet<StatementId>, LogError> {
		let storage = self.state.storage();
		let mut stated = BTreeSet::new();
		for operation in operations {
			if let Operation::Assert { statement, .. } = operation {
				stated.insert(self.read(storage.goes_by(statement.id, statement.entity))?);
			}
		}
		Ok(stated)
	}

	/// Of these ordinary statements, those that no change states whose payload stays once those
	/// of `changes` are gone.
	fn stated_only_by(
		&self,
		mut statements: BTreeSet<StatementId>,
		changes: &BTreeSet<ChangeId>,
		keys: &SpaceKeys,
	) -> Result<BTreeSet<StatementId>, LogError> {
		let stays = |id: ChangeId| -> Result<bool, LogError> {
			Ok(!changes.contains(&id) && !self.read(self.history.is_change_purged(id))?)
		};
		let mut elsewhere = BTreeSet::new();
		for &statement in &statements {
			let storage = self.state.storage();
			let mut stating = self.read(storage.asserted_again(statement))?;
			stating.extend(
				self.read(storage.get(statement))?
					.and_then(|recorded| recorded.change),
			);
			for change in stating {
				if stays(ChangeId::from_hash(change))? {
					elsewhere.insert(statement);
				}
			}
		}
		if !statements.is_empty() {
			for id in self.read(self.history.purging())? {
				if stays(id)?
					&& let Some(accepted) = self.read(self.history.get(id))?
					&& let Ok(Some(payload)) = read_payload(&accepted, keys)
				{
					let restated = payload.restated.values();
					elsewhere.extend(self.stated(restated.flat_map(|part| &part.operations))?);
				}
			}
		}
		statements.retain(|statement| !elsewhere.contains(statement));
		Ok(statements)
	}
}
