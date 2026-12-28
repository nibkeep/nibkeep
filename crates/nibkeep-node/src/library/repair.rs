//! Repairing a space's log file or state file that a check, or a read, found damaged: a
//! damaged log file is taken in again from what still reads of it, and a sync brings back
//! what was lost; a damaged state file is made anew from the log file. The database of small
//! blobs that the spaces share is written anew with those that still read
//! ([technical design: checking and repair]).
//!
//! [technical design: checking and repair]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#97-checking-and-repair

use getrandom::SysRng;
use getrandom::rand_core::UnwrapErr;
use nibkeep_base::SpaceId;
use nibkeep_log::SpaceKeys;
use nibkeep_store::{
	Damage, Repaired, RepairedBlobs, ReplicaBlobs, StoredLog, found_damaged, log_path,
};

use super::{Library, Space, repair_log};
use crate::NodeError;

/// What a repair of a space made good.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Repair {
	/// Its state file, deleted, and made anew from the log file as the space opened again.
	State,
	/// Its log file, taken in again from what still read of it, as this says.
	Log(Repaired),
}

impl Library {
	/// What this program or another found damaged in the library's spaces, by checks or
	/// reads, and none repaired yet, as their marks say ([`nibkeep_store::found_damaged`]),
	/// in the order of the spaces' IDs.
	#[must_use]
	pub fn damage_found(&self) -> Vec<(SpaceId, Damage)> {
		self.spaces
			.keys()
			.filter_map(|&space| {
				found_damaged(&log_path(&self.directory, space)).map(|damage| (space, damage))
			})
			.collect()
	}

	/// Repairs what a check or a read found damaged in a space, alone: a log file is taken in
	/// again from what still reads of it ([`StoredLog::repair`]), and a state file is deleted
	/// and made anew from the log file. The space is closed for it, and opened again after,
	/// with the keys it had, its secrets' too. What a repair of a log file lost, other
	/// replicas give again: it asks the holder of the sync role to sync with every replica it
	/// finds.
	///
	/// # Errors
	///
	/// Returns [`nibkeep_store::StoreError::InUse`] if another program has the space open,
	/// and an error if the library has no such space, the repair fails, which leaves the
	/// files as they were, or the space cannot be opened again; the library then lacks it
	/// until it catches up with what other programs wrote.
	pub fn repair_space(&mut self, space: SpaceId, damage: Damage) -> Result<Repair, NodeError> {
		let open = self
			.spaces
			.remove(&space)
			.ok_or(NodeError::NoSpace(space))?;
		let keeping = open.stored.keeps_destroyed();
		let keys = open.keys.clone();
		drop(open);
		let log = log_path(&self.directory, space);
		let repaired = match damage {
			Damage::Log => repair_log(&log, space, &keys, &self.replica.storage, &self.code_types)
				.map(Repair::Log),
			Damage::State => StoredLog::remove_damaged_state(&log).map(|()| Repair::State),
		};
		self.reopen(space, keys, keeping)?;
		if matches!(repaired, Ok(Repair::Log(_))) {
			self.ask_for_lost();
		}
		Ok(repaired?)
	}

	/// Repairs each space that this program or another found damaged, as [`Library::repair_space`]
	/// says, with what each repair did, or why it failed.
	pub fn repair_found(&mut self) -> Vec<(SpaceId, Result<Repair, NodeError>)> {
		self.damage_found()
			.into_iter()
			.map(|(space, damage)| (space, self.repair_space(space, damage)))
			.collect()
	}

	/// Whether this program or another found the database of the replica's small blobs
	/// damaged, by checks or reads, and none repaired it yet.
	#[must_use]
	pub fn small_blobs_damaged(&self) -> bool {
		ReplicaBlobs::of(&self.directory).found_damaged()
	}

	/// Writes the database of the replica's small blobs anew, with those that still read
	/// ([`ReplicaBlobs::repair`]). What it lost, other replicas give again: it asks the holder
	/// of the sync role to sync with every replica it finds.
	///
	/// # Errors
	///
	/// Returns [`nibkeep_store::StoreError::InUse`] if another program has the database open,
	/// and an error if the new one cannot be written, which leaves the old one as it was.
	pub fn repair_small_blobs(&self) -> Result<RepairedBlobs, NodeError> {
		for open in self.spaces.values() {
			open.stored.close_small_blobs();
		}
		let repaired = ReplicaBlobs::of(&self.directory).repair()?;
		self.ask_for_lost();
		Ok(repaired)
	}

	/// Asks the holder of the sync role, in whatever program, to sync with every replica it
	/// finds, which brings back what a repair lost. If no program holds the role, the next to
	/// take it does so; if the ask cannot be written, the next sync brings it.
	pub(super) fn ask_for_lost(&self) {
		if let Ok(records) = self.sync_records(UnwrapErr(SysRng)) {
			let _ = records.ask(None, self.wall.get());
		}
	}

	/// Opens a space again that a repair closed, with the keys it had, and keeping what
	/// purges destroy as it did.
	fn reopen(&mut self, space: SpaceId, keys: SpaceKeys, keeping: bool) -> Result<(), NodeError> {
		let log = log_path(&self.directory, space);
		let secrets = keys.newest_secrets().is_some();
		let mut open =
			Space::open_with_keys(&log, space, keys, &self.replica.storage, &self.code_types)?;
		open.stored.keep_destroyed(keeping);
		if secrets {
			open.stored.unlock_secrets(&open.keys)?;
		}
		self.spaces.insert(space, open);
		self.expect_space_roots()?;
		self.expect_roots_from_groups()?;
		self.choose_writing_keys()?;
		if secrets {
			let roster = self.roster(space)?;
			self.choose_secrets_key_with(space, &roster)?;
		}
		Ok(())
	}
}
