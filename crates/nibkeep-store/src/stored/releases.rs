//! What a mailbox may let go of, as packs of files' versions replaced it (`docs/spec/sync.md`,
//! section 8): which packs it is to have for that, and whether an order names only what nothing
//! needs.

use std::collections::BTreeSet;

use nibkeep_base::{ChangeId, EntityId, Hash, StatementId};
use nibkeep_log::{SaidOfBlob, SpaceKeys};
use nibkeep_model::Operation;
use nibkeep_model::storage::Statements as _;
use nibkeep_std::{CONTENT, PACK};

use super::StoredLog;
use super::packs::Packs;
use super::versions::stated_length;
use crate::StoreError;
use crate::gone::said_by;

/// A pack that this replica read back ([`StoredLog::packs_read_back`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PackReadBack {
	/// The statement that refers to it.
	pub statement: StatementId,
	/// The file that it holds versions of.
	pub file: EntityId,
	/// The sealed copy that was read back.
	pub sealed: Hash,
	/// Whether the replica held that when it looked last.
	pub is_held: bool,
	/// How many versions the file has.
	pub versions: u64,
}

impl Packs<'_> {
	/// Whether nothing needs the recipe of a change, as far as this replica can tell: a pack
	/// gives the versions that the change made, or a purge took them, or the recipe is of no use
	/// as it names what a purge took.
	///
	/// # Errors
	///
	/// Returns an error if the files cannot be read.
	pub fn lets_recipe_go(&self, change: ChangeId) -> Result<bool, StoreError> {
		let stored = self.stored;
		let Some(number) = stored.file().number_of(change)? else {
			return Ok(true);
		};
		Ok(!stored.file().is_recipe_elsewhere(number)?
			|| stored.log.is_change_purged(change)?
			|| self.is_recipe_spare(*change.hash())?)
	}

	/// Whether nothing needs a sealed blob, as far as this replica can tell: a pack gives the
	/// versions that it was there for, or a purge took them. Not so where its keys disagree on
	/// what it holds.
	///
	/// # Errors
	///
	/// Returns an error if the files cannot be read.
	pub fn lets_blob_go(&self, sealed: &Hash) -> Result<bool, StoreError> {
		let log = &self.stored.log;
		if !log.has_blob_key(sealed)? {
			return Ok(true);
		}
		match log.said_of_blob(sealed, self.keys)? {
			SaidOfBlob::One(key) if !key.is_secret() => self.is_spare(&key.content),
			_ => Ok(false),
		}
	}
}

impl StoredLog {
	/// The packs that this replica read back, whether or not it holds them still, but those that
	/// no version came back from.
	///
	/// # Errors
	///
	/// Returns an error if the files cannot be read.
	pub fn packs_read_back(&self) -> Result<Vec<PackReadBack>, StoreError> {
		let mut packs = Vec::new();
		for (statement, sealed, is_held) in self.file().packs_read_back()? {
			let Some(stated) = self.postings().get(statement)? else {
				continue;
			};
			let file = stated.statement.entity;
			packs.push(PackReadBack {
				statement,
				file,
				sealed,
				is_held: is_held && self.blobs.has(&sealed),
				versions: self.postings().count_held(file, &CONTENT)? as u64,
			});
		}
		Ok(packs)
	}

	/// Whether each version that a pack covers is at most `most` bytes long, as they state.
	///
	/// # Errors
	///
	/// Returns an error if the files cannot be read.
	pub fn is_of_short_versions(&self, pack: StatementId, most: u64) -> Result<bool, StoreError> {
		let Some(row) = self.file().pack_row(pack)? else {
			return Ok(false);
		};
		for version in row.versions.iter().chain(&row.rest) {
			let stated = self.postings().get(*version)?;
			let length = stated.and_then(|stated| stated_length(&stated.statement.value));
			if length.is_none_or(|length| length > most) {
				return Ok(false);
			}
		}
		Ok(true)
	}

	/// The packs that the changes right before a purge state, those of its author: the ones that
	/// were made to give the versions that stay another source.
	///
	/// # Errors
	///
	/// Returns an error if the files cannot be read.
	pub fn packs_before(
		&self,
		purge: ChangeId,
		keys: &SpaceKeys,
	) -> Result<BTreeSet<Hash>, StoreError> {
		let mut packs = BTreeSet::new();
		let Some(purge) = self.log.change(purge)? else {
			return Ok(packs);
		};
		let mut next: Vec<ChangeId> = purge.parents().iter().copied().collect();
		let mut seen = BTreeSet::new();
		while let Some(id) = next.pop() {
			if !seen.insert(id) {
				continue;
			}
			let Some(change) = (self.log.change(id)?).filter(|it| it.author() == purge.author())
			else {
				continue;
			};
			let payload = said_by(&self.log, id, keys)?;
			let stated: Vec<Hash> = (payload.into_iter())
				.flat_map(|payload| payload.operations)
				.filter_map(|operation| match operation {
					Operation::Assert { statement, .. } if statement.field == PACK => {
						statement.value.as_content()
					}
					_ => None,
				})
				.collect();
			if !stated.is_empty() {
				packs.extend(stated);
				next.extend(change.parents().iter().copied());
			}
		}
		Ok(packs)
	}

	/// The changes whose recipes went for good, as each named what a purge took.
	///
	/// # Errors
	///
	/// Returns an error if the file cannot be read.
	pub fn recipes_of_no_use(&self) -> Result<Vec<ChangeId>, StoreError> {
		self.file().gone_recipes()
	}

	/// How far the log came: a number that is larger once it accepted another change.
	///
	/// # Errors
	///
	/// Returns an error if the file cannot be read.
	pub fn progress(&self) -> Result<u64, StoreError> {
		Ok(self.file().last_change()?.unsigned_abs())
	}
}
