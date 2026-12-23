//! Commits: which changes are the parts of one, whether it is whole, and the state that it
//! names (`docs/spec/files.md`, section 8).

use std::collections::{BTreeMap, BTreeSet};

use nibkeep_base::{ChangeId, EntityId, Hash};
use nibkeep_model::storage::Statements;
use nibkeep_model::{FieldName, State, Value, fields};
use nibkeep_std::{BUILDS_ON, PARTS, REVISION, REVISION_OF, UP_TO};
use nibkeep_time::Timestamp;

use crate::ChangeSet;
use crate::changes::{Changes, is_or_is_built_on, stated_by};

/// A commit: a change that names the state of a folder. The changes that its author made
/// next, as many as it says, are its parts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Commit {
	/// The change that made it, whose ID names the commit.
	pub change: ChangeId,
	/// When it was made.
	pub at: Timestamp,
	/// Its entity, which has the message.
	pub entity: EntityId,
	/// The folder whose state it names, or the top of the space.
	pub of: EntityId,
	/// How many parts it has.
	pub parts: usize,
	/// The commits whose states it builds on.
	builds_on: BTreeSet<ChangeId>,
	/// The changes that it builds on.
	up_to: BTreeSet<ChangeId>,
	/// How many of its parts a person took for enough, each with the change that says so.
	taken: Vec<(ChangeId, usize)>,
}

/// The commits of a space.
pub struct Commits<'a, C> {
	changes: &'a C,
	/// In the order in which they were made, then of their changes' IDs.
	made: Vec<Commit>,
	/// Where each is among them.
	places: BTreeMap<ChangeId, usize>,
}

impl<'a, C: Changes> Commits<'a, C> {
	/// The commits that `state` holds.
	///
	/// # Errors
	///
	/// Returns an error if the state or the log cannot be read.
	pub fn read<S: Statements>(state: &State<S>, changes: &'a C) -> Result<Self, C::Error>
	where
		C::Error: From<S::Error>,
	{
		let mut made: BTreeMap<ChangeId, Commit> = BTreeMap::new();
		for recorded in state.storage().in_field(&REVISION_OF)? {
			let Value::Reference(of) = recorded.statement.value else {
				continue;
			};
			let entity = recorded.statement.entity;
			for change in stated_by(state, changes, recorded.statement.id)? {
				if made.contains_key(&change) {
					continue;
				}
				let of = (of, recorded.at);
				if let Some(commit) = read_commit(state, changes, (change, entity), of)? {
					made.insert(change, commit);
				}
			}
		}
		let mut all: Vec<Commit> = made.into_values().collect();
		all.sort_by_key(|commit| (commit.at, commit.change));
		let places = all
			.iter()
			.enumerate()
			.map(|(place, commit)| (commit.change, place))
			.collect();
		Ok(Self {
			changes,
			made: all,
			places,
		})
	}

	/// The commits, in the order in which they were made.
	#[must_use]
	pub fn all(&self) -> &[Commit] {
		&self.made
	}

	/// The commit that a change made, if it made one.
	#[must_use]
	pub fn get(&self, change: ChangeId) -> Option<&Commit> {
		self.places.get(&change).map(|&place| &self.made[place])
	}

	/// The parts of a commit that are here, in order.
	///
	/// # Errors
	///
	/// Returns an error if the log cannot be read.
	pub fn parts(&self, commit: &Commit) -> Result<Vec<ChangeId>, C::Error> {
		if commit.parts == 0 {
			return Ok(Vec::new());
		}
		self.changes.next_of_author(commit.change, commit.parts)
	}

	/// The parts here of commits that are not whole here: what the space does not show yet.
	///
	/// # Errors
	///
	/// Returns an error if the log cannot be read.
	pub fn not_shown(&self) -> Result<BTreeSet<ChangeId>, C::Error> {
		self.not_shown_in(|_| Ok(true))
	}

	/// The commits that are not whole here, each with how many of its parts are, in the order in
	/// which they were made.
	///
	/// # Errors
	///
	/// Returns an error if the log cannot be read.
	pub fn not_whole(&self) -> Result<Vec<(&Commit, usize)>, C::Error> {
		let mut found = Vec::new();
		for commit in &self.made {
			let here = self.parts_in(commit, &|_| Ok(true))?;
			if !Self::is_enough(commit, here.len(), &|_| Ok(true))? {
				found.push((commit, here.len()));
			}
		}
		Ok(found)
	}

	/// What some changes, with all that they build on, show: these changes, but for the parts
	/// of commits that are not whole in them.
	///
	/// # Errors
	///
	/// Returns an error if the log cannot be read.
	pub fn shown(&self, up_to: BTreeSet<ChangeId>) -> Result<ChangeSet, C::Error> {
		let without =
			self.not_shown_in(|change| is_or_is_built_on(&up_to, change, self.changes))?;
		Ok(ChangeSet {
			up_to,
			without,
			with: BTreeSet::new(),
		})
	}

	/// The state that a commit names, which holds its own change and parts: nothing for a
	/// change that made no commit.
	///
	/// # Errors
	///
	/// Returns an error if the log cannot be read.
	pub fn state_of(&self, commit: ChangeId) -> Result<ChangeSet, C::Error> {
		let mut set = ChangeSet::default();
		let mut read = BTreeSet::new();
		let mut unread = vec![commit];
		while let Some(change) = unread.pop() {
			let Some(commit) = self.get(change) else {
				continue;
			};
			if !read.insert(change) {
				continue;
			}
			set.with.insert(change);
			set.with.extend(self.parts(commit)?);
			let mut up_to = BTreeSet::new();
			if commit.up_to.is_empty() && commit.builds_on.is_empty() {
				up_to.insert(change);
			}
			for &earlier in &commit.up_to {
				if self.is_before(earlier, change)? {
					up_to.insert(earlier);
				}
			}
			for &earlier in &commit.builds_on {
				if self.is_before(earlier, change)? {
					unread.push(earlier);
				}
			}
			if !up_to.is_empty() {
				set.join(self.shown(up_to)?, self.changes)?;
			}
		}
		Ok(set)
	}

	/// Whether a change builds on an earlier one.
	fn is_before(&self, earlier: ChangeId, change: ChangeId) -> Result<bool, C::Error> {
		Ok(earlier != change && self.changes.builds_on(change, earlier)?)
	}

	/// The parts, in a set of changes, of the commits in it that are not whole there: what the
	/// set does not show.
	///
	/// # Errors
	///
	/// Returns an error if the log cannot be read.
	pub fn not_shown_in(
		&self,
		holds: impl Fn(ChangeId) -> Result<bool, C::Error>,
	) -> Result<BTreeSet<ChangeId>, C::Error> {
		let mut without = BTreeSet::new();
		for commit in &self.made {
			if commit.parts == 0 || !holds(commit.change)? {
				continue;
			}
			let here = self.parts_in(commit, &holds)?;
			if !Self::is_enough(commit, here.len(), &holds)? {
				without.extend(here);
			}
		}
		Ok(without)
	}

	/// The parts of a commit that a set of changes holds, with their payloads.
	fn parts_in(
		&self,
		commit: &Commit,
		holds: &impl Fn(ChangeId) -> Result<bool, C::Error>,
	) -> Result<Vec<ChangeId>, C::Error> {
		let mut here = Vec::new();
		for part in self.parts(commit)? {
			if holds(part)? && !self.changes.is_awaited(part)? {
				here.push(part);
			}
		}
		Ok(here)
	}

	/// Whether as many parts of a commit as a set of changes holds are all of them, or as many
	/// as a person took for enough, as that set says.
	fn is_enough(
		commit: &Commit,
		here: usize,
		holds: &impl Fn(ChangeId) -> Result<bool, C::Error>,
	) -> Result<bool, C::Error> {
		if here == commit.parts {
			return Ok(true);
		}
		for &(by, parts) in &commit.taken {
			if parts <= here && holds(by)? {
				return Ok(true);
			}
		}
		Ok(false)
	}
}

/// The commit of a folder that a change made at some time as an entity, if it did, as its own
/// statements say, and those that take it in part.
fn read_commit<S: Statements, C: Changes>(
	state: &State<S>,
	changes: &C,
	(change, entity): (ChangeId, EntityId),
	(of, at): (EntityId, Timestamp),
) -> Result<Option<Commit>, C::Error>
where
	C::Error: From<S::Error>,
{
	// The values of a field, each with the changes that stated it, ordered by statement.
	let said = |field: &FieldName| {
		let mut said = Vec::new();
		for id in state.storage().of_field(entity, field)? {
			if let Some(recorded) = state.storage().get(id)? {
				let value = recorded.statement.value.clone();
				said.push((value, stated_by(state, changes, id)?));
			}
		}
		Ok::<_, C::Error>(said)
	};
	let own = |field: &FieldName| {
		let said = said(field)?.into_iter();
		let own = said.filter(|(_, by)| by.contains(&change));
		Ok::<Vec<Value>, C::Error>(own.map(|(value, _)| value).collect())
	};
	let is_commit = own(&fields::TYPE)?
		.iter()
		.any(|value| value.as_text() == Some(REVISION.as_str()));
	if !is_commit {
		return Ok(None);
	}
	let ids = |field| {
		let named = own(field)?.into_iter();
		Ok::<_, C::Error>(named.filter_map(|value| named_change(&value)).collect())
	};
	let parts = own(&PARTS)?.first().map_or(0, count);
	let mut taken = Vec::new();
	for (value, by) in said(&PARTS)? {
		let enough = count(&value);
		if enough < parts {
			taken.extend(
				by.into_iter()
					.filter(|&by| by != change)
					.map(|by| (by, enough)),
			);
		}
	}
	Ok(Some(Commit {
		change,
		at,
		entity,
		of,
		parts,
		builds_on: ids(&BUILDS_ON)?,
		up_to: ids(&UP_TO)?,
		taken,
	}))
}

/// How many parts a value says there are: none if it is no such number.
fn count(value: &Value) -> usize {
	match value {
		// More than there is room for is more than there are.
		Value::Integer(parts) => {
			u64::try_from(*parts).map_or(0, |parts| usize::try_from(parts).unwrap_or(usize::MAX))
		}
		_ => 0,
	}
}

/// The value that names a change.
#[must_use]
pub fn name_of_change(change: ChangeId) -> Value {
	Value::Bytes(change.hash().to_multihash())
}

/// The change that a value names, if it names one.
#[must_use]
pub fn named_change(value: &Value) -> Option<ChangeId> {
	let hash = Hash::from_multihash(value.as_bytes()?).ok()?;
	Some(ChangeId::from_hash(hash))
}
