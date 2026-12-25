//! What the rules ask of the log, and the sets of changes that they speak of.

use std::collections::BTreeSet;

use nibkeep_base::{ChangeId, StatementId};
use nibkeep_model::State;
use nibkeep_model::storage::{Origin, Statements};

use crate::Start;

/// What the log knows of the changes that made the statements of a state.
pub trait Changes {
	/// Why reading failed.
	type Error;

	/// Whether the change `later` is `earlier`, or builds on it.
	///
	/// # Errors
	///
	/// Returns an error if the log cannot be read.
	fn builds_on(&self, later: ChangeId, earlier: ChangeId) -> Result<bool, Self::Error>;

	/// The change that a statement came from, which the change `purge` took away and stated
	/// again, if the log can tell.
	///
	/// # Errors
	///
	/// Returns an error if the log cannot be read.
	fn restated_from(
		&self,
		purge: ChangeId,
		statement: StatementId,
	) -> Result<Option<ChangeId>, Self::Error>;

	/// The change that a retraction of a statement came from, which the change `purge` took
	/// away and stated again, if the log can tell; none if `purge` is no purge.
	///
	/// # Errors
	///
	/// Returns an error if the log cannot be read.
	fn removal_restated_from(
		&self,
		purge: ChangeId,
		statement: StatementId,
	) -> Result<Option<ChangeId>, Self::Error>;

	/// The changes that the author of `change` made next, in the order of their times: at most
	/// `at_most`, and as many as are here, whether each counts or not.
	///
	/// # Errors
	///
	/// Returns an error if the log cannot be read.
	fn next_of_author(
		&self,
		change: ChangeId,
		at_most: usize,
	) -> Result<Vec<ChangeId>, Self::Error>;

	/// The changes whose IDs start with these bytes, as [`start_of`](crate::start_of) gives
	/// them.
	///
	/// # Errors
	///
	/// Returns an error if the log cannot be read.
	fn starting(&self, start: Start) -> Result<Vec<ChangeId>, Self::Error>;

	/// Whether what a change says is not known yet, as its payload or the key of that has not
	/// arrived. Not so if it never counts, or a purge took it away.
	///
	/// # Errors
	///
	/// Returns an error if the log cannot be read.
	fn is_awaited(&self, change: ChangeId) -> Result<bool, Self::Error>;
}

/// A set of changes, such as the state that a commit names, or what a place has taken in:
/// some changes with all that they build on, less some of these, and with others.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChangeSet {
	/// The changes that are in it with all that they build on.
	pub up_to: BTreeSet<ChangeId>,
	/// Those of these that are not in it: parts of commits that are not whole.
	pub without: BTreeSet<ChangeId>,
	/// Changes that are in it besides.
	pub with: BTreeSet<ChangeId>,
}

impl ChangeSet {
	/// Whether a change is in the set.
	///
	/// # Errors
	///
	/// Returns an error if the log cannot be read.
	pub fn contains<C: Changes>(&self, change: ChangeId, changes: &C) -> Result<bool, C::Error> {
		if self.with.contains(&change) {
			return Ok(true);
		}
		if self.without.contains(&change) {
			return Ok(false);
		}
		is_or_is_built_on(&self.up_to, change, changes)
	}

	/// Adds the changes of another set.
	///
	/// # Errors
	///
	/// Returns an error if the log cannot be read, and leaves the set as it was.
	pub fn join<C: Changes>(&mut self, other: Self, changes: &C) -> Result<(), C::Error> {
		// What one of them leaves out is in both together if the other holds it.
		let mut without = BTreeSet::new();
		for &change in self.without.union(&other.without) {
			if !self.contains(change, changes)? && !other.contains(change, changes)? {
				without.insert(change);
			}
		}
		self.without = without;
		self.up_to.extend(other.up_to);
		self.with.extend(other.with);
		Ok(())
	}
}

/// Whether a change is one of `up_to`, or one of these builds on it.
pub(crate) fn is_or_is_built_on<C: Changes>(
	up_to: &BTreeSet<ChangeId>,
	change: ChangeId,
	changes: &C,
) -> Result<bool, C::Error> {
	for &later in up_to {
		if changes.builds_on(later, change)? {
			return Ok(true);
		}
	}
	Ok(false)
}

/// The changes that made a statement: none if it came in no change. What a purge states again
/// counts as the change it came from.
///
/// # Errors
///
/// Returns an error if the state or the log cannot be read.
pub fn stated_by<S: Statements, C: Changes>(
	state: &State<S>,
	changes: &C,
	statement: StatementId,
) -> Result<Vec<ChangeId>, C::Error>
where
	C::Error: From<S::Error>,
{
	match state.storage().about(statement)? {
		Some(about) => recorded_by(state, changes, (statement, about.origin)),
		None => Ok(Vec::new()),
	}
}

/// The changes that made a statement whose origin was read already, as [`stated_by`] finds
/// them.
pub(crate) fn recorded_by<S: Statements, C: Changes>(
	state: &State<S>,
	changes: &C,
	(statement, origin): (StatementId, Origin),
) -> Result<Vec<ChangeId>, C::Error>
where
	C::Error: From<S::Error>,
{
	let Some(change) = origin.change.map(ChangeId::from_hash) else {
		return Ok(Vec::new());
	};
	let first = if origin.restated.is_some() {
		changes.restated_from(change, statement)?.unwrap_or(change)
	} else {
		change
	};
	let again = state.storage().asserted_again(statement)?;
	Ok(std::iter::once(first)
		.chain(again.into_iter().map(ChangeId::from_hash))
		.collect())
}
