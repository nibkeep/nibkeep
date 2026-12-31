//! What is gone from a space, as its indexes mark it: what was deleted, and what the deletion
//! of a folder took with it (`docs/spec/files.md`, section 3), kept up in the transaction that
//! takes the changes in.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::marker::PhantomData;

use nibkeep_base::{EntityId, StatementId};
use nibkeep_files::{Changes, Notes, Start, Touched};
use nibkeep_log::{ChangeId, History as _, Log, LogError, Payload, SpaceKeys, Status};
use nibkeep_model::Operation;
use nibkeep_model::storage::Statements as _;

use crate::StoreError;
use crate::file::LogFile;
use crate::index::Postings as _;
use crate::state_file::StateFile;

/// What a space's log knows of its changes, for the rules of `nibkeep-files`. What it tells
/// is kept, as many statements came in one change. `E` is the error of who asks.
pub struct LogChanges<'a, E = StoreError> {
	log: &'a Log<StateFile, LogFile>,
	error: PhantomData<fn() -> E>,
	built_on: RefCell<BTreeMap<(ChangeId, ChangeId), bool>>,
	purges: RefCell<BTreeMap<ChangeId, Again>>,
}

/// What a purge states again, by the change that each came from: nothing for a change that is
/// no purge, or whose payload this replica lacks.
#[derive(Default)]
struct Again {
	statements: BTreeMap<StatementId, ChangeId>,
	retractions: BTreeMap<StatementId, ChangeId>,
}

/// What a change says: nothing where the replica lacks its payload or cannot read it, as no
/// key here opens it, what came as its key is none of it, or what opens has not the form of a
/// payload. Whoever wrote or passed on the change can make it so, or it came before its key, and
/// that is to stop nothing.
pub(crate) fn said_by(
	log: &Log<StateFile, LogFile>,
	change: ChangeId,
	keys: &SpaceKeys,
) -> Result<Option<Payload>, StoreError> {
	match log.payload(change, keys) {
		Err(
			LogError::UnknownEpoch(_)
			| LogError::OtherKey
			| LogError::Decryption
			| LogError::Operations(_),
		) => Ok(None),
		said => Ok(said?),
	}
}

impl<E> std::fmt::Debug for LogChanges<'_, E> {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("LogChanges").finish_non_exhaustive()
	}
}

impl<'a, E: From<StoreError>> LogChanges<'a, E> {
	/// What a log tells of its changes.
	pub(crate) const fn of(log: &'a Log<StateFile, LogFile>) -> Self {
		Self {
			log,
			error: PhantomData,
			built_on: RefCell::new(BTreeMap::new()),
			purges: RefCell::new(BTreeMap::new()),
		}
	}

	/// The log.
	#[must_use]
	pub const fn log(&self) -> &'a Log<StateFile, LogFile> {
		self.log
	}

	/// What `of` finds in what a change states again.
	fn again(
		&self,
		purge: ChangeId,
		of: impl Fn(&Again) -> Option<ChangeId>,
	) -> Result<Option<ChangeId>, StoreError> {
		if let Some(again) = self.purges.borrow().get(&purge) {
			return Ok(of(again));
		}
		let mut again = Again::default();
		let is_purge = (self.log.change(purge)?).is_some_and(|change| !change.purges().is_empty());
		if is_purge
			&& let Some(keys) = self.log.history().known_keys()
			&& let Some(payload) = said_by(self.log, purge, &keys)?
		{
			// By the IDs that the statements go by in the state.
			let storage = self.log.state().storage();
			for (from, restated) in payload.restated {
				for &id in restated.sealed.keys() {
					let opened = storage.opened_as(id);
					let going = if opened.is_empty() { vec![id] } else { opened };
					(again.statements).extend(going.into_iter().map(|id| (id, from)));
				}
				for operation in &restated.operations {
					match operation {
						Operation::Assert { statement, .. } => {
							let id = storage.goes_by(statement.id, statement.entity)?;
							again.statements.insert(id, from);
						}
						Operation::Retract { statements, .. }
						| Operation::RetractSecret { statements } => {
							for &id in statements {
								let going = storage.going_by(id)?;
								(again.retractions).extend(going.into_iter().map(|id| (id, from)));
							}
						}
						Operation::Unknown(_) => {}
					}
				}
			}
		}
		let found = of(&again);
		self.purges.borrow_mut().insert(purge, again);
		Ok(found)
	}
}

impl<E: From<StoreError>> Changes for LogChanges<'_, E> {
	type Error = E;

	fn builds_on(&self, later: ChangeId, earlier: ChangeId) -> Result<bool, E> {
		if later == earlier {
			return Ok(true);
		}
		if let Some(&known) = self.built_on.borrow().get(&(later, earlier)) {
			return Ok(known);
		}
		let builds_on = self.log.is_ancestor_of(earlier, later);
		let builds_on = builds_on.map_err(StoreError::from)?;
		self.built_on
			.borrow_mut()
			.insert((later, earlier), builds_on);
		Ok(builds_on)
	}

	fn restated_from(
		&self,
		purge: ChangeId,
		statement: StatementId,
	) -> Result<Option<ChangeId>, E> {
		Ok(self.again(purge, |again| again.statements.get(&statement).copied())?)
	}

	fn removal_restated_from(
		&self,
		purge: ChangeId,
		statement: StatementId,
	) -> Result<Option<ChangeId>, E> {
		Ok(self.again(purge, |again| again.retractions.get(&statement).copied())?)
	}

	fn next_of_author(&self, change: ChangeId, at_most: usize) -> Result<Vec<ChangeId>, E> {
		let next = self.log.next_of_author(change, at_most);
		Ok(next.map_err(StoreError::from)?)
	}

	fn starting(&self, start: Start) -> Result<Vec<ChangeId>, E> {
		Ok(self.log.history().starting(start)?)
	}

	fn is_awaited(&self, change: ChangeId) -> Result<bool, E> {
		Ok(self.log.history().status(change)? == Some(Status::Pending))
	}
}

/// What is noted beside the indexes, so that a change that touches nothing deleted reads no
/// folder of the space.
impl Notes for StateFile {
	type Error = StoreError;

	fn noted(&self, entity: EntityId) -> Result<Option<bool>, StoreError> {
		self.under_deletion(entity)
	}

	fn any(&self) -> Result<bool, StoreError> {
		self.has_under_deletions()
	}

	fn all(&self) -> Result<Vec<EntityId>, StoreError> {
		self.under_deletions()
	}
}

/// Marks in the indexes what is gone once changes that touched `touched` are in the state and
/// the indexes, or all that is, if the indexes were built anew.
pub(crate) fn mark(
	log: &Log<StateFile, LogFile>,
	touched: Option<&Touched>,
) -> Result<(), StoreError> {
	if touched.is_some_and(Touched::is_empty) {
		return Ok(());
	}
	let file = log.state().storage().ordinary();
	let changes: LogChanges<'_> = LogChanges::of(log);
	let standing = nibkeep_files::reconsider((log.state(), log.space()), &changes, file, touched)?;
	for (entity, gone) in standing.gone {
		file.set_deleted(entity, gone)?;
	}
	for (entity, note) in standing.notes {
		file.note_under_deletion(entity, note)?;
	}
	Ok(())
}
