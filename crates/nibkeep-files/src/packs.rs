//! Which versions of a file a pack covers (`docs/spec/files.md`, section 6).

use std::collections::BTreeSet;

use nibkeep_base::{ChangeId, EntityId, Hash, StatementId};
use nibkeep_model::storage::Statements;
use nibkeep_model::{State, Value};
use nibkeep_std::{HOLDS, PACK};

use crate::changes::{recorded_by, stated_by};
use crate::{Changes, View};

/// How a pack names a change whose version it holds: the first bytes of the digest of its ID.
pub type Start = [u8; 8];

/// How a pack names a change ([`Start`]).
#[must_use]
pub fn start_of(change: ChangeId) -> Start {
	let digest = change.hash().digest();
	std::array::from_fn(|at| digest[at])
}

/// The value of [`HOLDS`] for a pack of the versions that these changes made.
#[must_use]
pub fn holding(changes: impl IntoIterator<Item = ChangeId>) -> Value {
	let starts: BTreeSet<Start> = changes.into_iter().map(start_of).collect();
	Value::Bytes(starts.into_iter().flatten().collect())
}

/// A pack of a file's versions, as a statement about the file says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackOf {
	/// The statement.
	pub statement: StatementId,
	/// The file.
	pub file: EntityId,
	/// The hash of the pack's content.
	pub content: Hash,
	/// How long the pack is, if the statement says it.
	pub length: Option<u64>,
	/// The changes that made the statement.
	pub stated_by: Vec<ChangeId>,
	/// The starts of the IDs of the changes whose versions it says that it holds.
	pub holds: BTreeSet<Start>,
}

/// The packs that statements about a file give, current or replaced, ordered by the statements'
/// IDs.
///
/// # Errors
///
/// Returns an error if the state or the log cannot be read.
pub fn packs_of<S: Statements, C: Changes>(
	state: &State<S>,
	changes: &C,
	file: EntityId,
) -> Result<Vec<PackOf>, C::Error>
where
	C::Error: From<S::Error>,
{
	let mut packs = Vec::new();
	for id in state.storage().of_field(file, &PACK)? {
		let Some(recorded) = state.storage().get(id)? else {
			continue;
		};
		let Value::Blob { hash, length, .. } = recorded.statement.value else {
			continue;
		};
		packs.push(PackOf {
			statement: id,
			file,
			content: hash,
			length,
			stated_by: recorded_by(state, changes, (id, recorded.origin()))?,
			holds: starts_in(recorded.statement.qualifiers.get(&HOLDS)),
		});
	}
	Ok(packs)
}

/// What a value of [`HOLDS`] names: nothing if it has not the form of one.
fn starts_in(value: Option<&Value>) -> BTreeSet<Start> {
	let Some(Value::Bytes(bytes)) = value else {
		return BTreeSet::new();
	};
	let (starts, rest) = bytes.as_chunks();
	if !rest.is_empty() || !starts.is_sorted_by(|one, next| one < next) {
		return BTreeSet::new();
	}
	starts.iter().copied().collect()
}

impl PackOf {
	/// Whether the pack covers a version of the file, a statement about it: the change that
	/// made the version, by which the pack names it, if it does.
	///
	/// # Errors
	///
	/// Returns an error if the state or the log cannot be read.
	pub fn covers<S: Statements, C: Changes>(
		&self,
		version: StatementId,
		state: &State<S>,
		changes: &C,
	) -> Result<Option<ChangeId>, C::Error>
	where
		C::Error: From<S::Error> + std::fmt::Debug,
	{
		for made_by in stated_by(state, changes, version)? {
			let start = start_of(made_by);
			if !self.holds.contains(&start) {
				continue;
			}
			for &pack in &self.stated_by {
				if !changes.builds_on(pack, made_by)? {
					continue;
				}
				// Two that start alike, it cannot tell apart.
				let mut alike = 0;
				for other in changes.starting(start)? {
					alike += usize::from(changes.builds_on(pack, other)?);
				}
				let there = View::new(state, changes, |change| changes.builds_on(pack, change));
				if alike == 1 && there.superseded_at(version)?.is_some() {
					return Ok(Some(made_by));
				}
			}
		}
		Ok(None)
	}
}
