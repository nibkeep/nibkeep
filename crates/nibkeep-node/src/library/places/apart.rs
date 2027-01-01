//! Versions of a file that clash, settled apart: each becomes a file of its own, as in a live
//! place, where nobody is asked ([specification: files and folders]).
//!
//! [specification: files and folders]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/files.md#4-versions

use std::collections::BTreeSet;

use nibkeep_base::{EntityId, SpaceId, StatementId};
use nibkeep_crypto::rand_core::CryptoRng;
use nibkeep_files::{Folders, SETTLED_APART};
use nibkeep_model::storage::Statements;
use nibkeep_model::{Operation, State, fields, migration};
use nibkeep_std::{CONTENT, SIZE};

use super::PLACE_TYPES;
use super::commit::clearing;
use super::compare::is_executable;
use super::state::{FolderState, joined, split};
use crate::NodeError;
use crate::library::Library;
use crate::library::migrating::numbered;

/// A file whose versions clashed, which were settled apart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettledClash {
	/// The file, which keeps the first version.
	pub file: EntityId,
	/// Its path in the folder.
	pub path: String,
	/// The files that the other versions became, each with its path.
	pub beside: Vec<(EntityId, String)>,
}

/// How many times over a version that settling stated again is followed back.
const STATED_AGAIN: usize = 64;

/// What settling one file's versions apart commits, a change for each, in their order.
struct Planned {
	settled: SettledClash,
	changes: Vec<Vec<Operation>>,
}

impl Library {
	/// Settles the versions of files of a folder that clash apart, with nobody asked: the first
	/// of a file's versions stays the file's, and each other becomes a file beside it, named
	/// after the device that made it. Devices that settle at once write the same. Returns what
	/// it settled.
	///
	/// A clash waits while this device lacks a content that tells whether the versions clash,
	/// and on a replica that may not write it: a viewer's, or an AI agent's, which may write no
	/// note.
	///
	/// # Errors
	///
	/// Returns [`NodeError::NotAFolder`] if there is no such folder, and an error if the space
	/// cannot be read or the changes cannot be saved.
	pub fn settle_apart(
		&mut self,
		space: SpaceId,
		folder: EntityId,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<Vec<SettledClash>, NodeError> {
		self.check_not_revoked(space)?;
		let folder = self.check_folder(space, folder)?;
		let state = self.folder_state(space, folder)?;
		self.settle_clashes(space, &state, (wall_millis, rng))
	}

	/// Settles apart the clashes of a folder, as `state` has it.
	pub(super) fn settle_clashes(
		&mut self,
		space: SpaceId,
		state: &FolderState,
		(wall_millis, rng): (u64, &mut impl CryptoRng),
	) -> Result<Vec<SettledClash>, NodeError> {
		let mut clashing = (state.branched.iter())
			.filter(|(_, branched)| branched.clash && !branched.missing)
			.map(|(&file, _)| file)
			.peekable();
		if clashing.peek().is_none() || !self.may_write_notes(space)? {
			return Ok(Vec::new());
		}
		let clashing: Vec<EntityId> = clashing.collect();
		self.install_standard(space, &PLACE_TYPES, wall_millis, rng)?;
		let planned = self.plan_apart(space, state, &clashing, rng)?;
		// What another device wrote in a type's old shape waits, as during a migration.
		let was = std::mem::replace(&mut self.migrating, true);
		let saved = self.batch_whole(space, |library| {
			let mut settled = Vec::new();
			for file in planned {
				for operations in file.changes {
					library.commit(space, operations, wall_millis, rng)?;
				}
				settled.push(file.settled);
			}
			Ok(settled)
		});
		self.migrating = was;
		saved
	}

	fn plan_apart(
		&self,
		space: SpaceId,
		shown: &FolderState,
		clashing: &[EntityId],
		rng: &mut impl CryptoRng,
	) -> Result<Vec<Planned>, NodeError> {
		let log = self.space(space)?.stored.log();
		let state = log.state();
		let reading = self.reading_folders(space)?;
		let folders = Folders::read(state, space, &reading.changes)?;
		let mut planned = Vec::new();
		for &file in clashing {
			let (Some(heads), Some(path)) = (shown.heads.get(&file), shown.by_entity.get(&file))
			else {
				continue;
			};
			let mut versions = Vec::new();
			for &version in &heads.content {
				let made = made_first(state, version)?;
				let device = self.device_name_in(space, space, made);
				versions.push((version, device.unwrap_or_default()));
			}
			let own = shown.own.get(&file).and_then(Option::as_ref);
			let executable = is_executable(own);
			let Some(apart) = folders.settled_apart(file, &versions, executable)? else {
				continue;
			};
			let mut changes = Vec::new();
			let mut beside = Vec::new();
			for made in &apart.beside {
				let mut operations = Vec::new();
				for (n, write) in numbered(&made.writes) {
					// A sync cut short may have brought it without the file's own change.
					let from = write.replaces.iter().copied();
					let id = migration::statement_id(space, &SETTLED_APART, from, n);
					if state.statement(id)?.is_some_and(|there| {
						there.entity == made.entity
							&& there.field == write.field
							&& there.value.to_compare() == write.value.to_compare()
					}) {
						continue;
					}
					let write = (made.entity, write, n);
					let statement = self.migrated(space, &SETTLED_APART, write, rng)?;
					operations.push(Operation::assert(statement));
				}
				if !operations.is_empty() {
					changes.push(operations);
				}
				beside.push((made.entity, joined(split(path).0, &made.name)));
			}
			let mut own = Vec::new();
			for (n, write) in numbered(&apart.own) {
				let replaced: BTreeSet<StatementId> = if write.field == SIZE {
					let current = state.current(file, &SIZE)?;
					current.iter().map(|statement| statement.id).collect()
				} else {
					write.replaces.clone()
				};
				let statement = self.migrated(space, &SETTLED_APART, (file, write, n), rng)?;
				own.push(Operation::replace(statement, replaced));
			}
			// The content says its length itself, which a file from before has apart.
			if apart.own.iter().any(|write| write.field == CONTENT) {
				own.extend(clearing(state, file, &SIZE)?);
			}
			changes.push(own);
			planned.push(Planned {
				settled: SettledClash {
					file,
					path: path.clone(),
					beside,
				},
				changes,
			});
		}
		Ok(planned)
	}
}

/// The statement that made a version first, where settling versions apart stated it again: its
/// note names that one first.
fn made_first<S: Statements>(
	state: &State<S>,
	version: StatementId,
) -> Result<StatementId, NodeError>
where
	NodeError: From<S::Error>,
{
	let mut made = version;
	for _ in 0..STATED_AGAIN {
		let from = state.statement(made)?.and_then(|statement| {
			let note = statement.qualifiers.get(&fields::MIGRATED_FROM)?;
			let (name, from) = migration::read_note(note)?;
			let first = (name == SETTLED_APART).then(|| from.first().copied())?;
			Some((first?, statement.entity))
		});
		match from {
			Some((from, entity)) => made = state.storage().goes_by(from, entity)?,
			None => break,
		}
	}
	Ok(made)
}
