//! Checking a library: its log files, state files and blobs, and the files kept where they
//! are; and repairing a damaged log file, state file or database of small blobs.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use nibkeep_base::{EntityId, Hash, SpaceId};
use nibkeep_log::{ChangeId, SpaceKeys};
use nibkeep_model::{Value, fields};
use nibkeep_std::{CONTENT, FILE};
use nibkeep_store::{
	Damage, OpenedCheck, RepairedBlobs, ReplicaBlobs, Save, SealedCheck, StoreError, StoredLog,
	found_damaged, log_path,
};

use super::export::blake3_of;
use super::opening::remember_wrong;
use super::repair::Repair;
use super::{Library, Space};
use crate::NodeError;

/// What checking a library found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
	/// Each space, the personal space first.
	pub spaces: Vec<SpaceReport>,
	/// What is wrong with the database of small blobs, which the spaces share, if anything.
	pub small_blobs: Vec<Problem>,
	/// What a repair of that database, found damaged, made good, if one ran and succeeded.
	pub repaired_blobs: Option<RepairedBlobs>,
	/// What was found of the saves that this device keeps of its places.
	pub saves: SavesReport,
}

/// What checking the kept saves found ([`KeptSaves::in_folder`](crate::KeptSaves::in_folder)).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SavesReport {
	/// How many were read in full, those of secret files as they are sealed.
	pub checked: usize,
	/// Those that do not come back as they were. No other device has them. They stay until they
	/// are deleted ([`KeptSaves::delete`](crate::KeptSaves::delete)).
	pub damaged: Vec<Save>,
	/// How many contents were read of what the user's devices told each other that they have not
	/// committed ([`KeptSaves::on_other_devices`](crate::KeptSaves::on_other_devices)).
	pub of_drafts: usize,
	/// How many of those were damaged. They went, and come again as this device syncs.
	pub drafts_damaged: usize,
	/// Why they could not be read, if they could not. If their database is damaged, it was
	/// moved aside, and the next saves go into a new one.
	pub failed: Option<String>,
}

/// What checking a space found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpaceReport {
	/// The space.
	pub id: SpaceId,
	/// Its name, if it has one.
	pub name: Option<String>,
	/// How many changes were checked, accepted or waiting: their signatures now, the rest
	/// when the library was opened.
	pub changes: usize,
	/// How many blobs were read in full.
	pub blobs: usize,
	/// How many sealed files have keys that the replica cannot open yet, such as keys of a
	/// space key it has not received, or of secret files while the secrets are locked. They
	/// wait for their keys, and are not read.
	pub waiting: usize,
	/// How many files that this device keeps where they were found, and not in the store,
	/// were read there in full and still hold their content.
	pub in_place: usize,
	/// The places where this device found a file it keeps only there, which no longer hold
	/// its content, or cannot be read: changed, gone or locked away, so that they no longer
	/// count as copies. Nothing is wrong with the library for them.
	pub changed: Vec<PathBuf>,
	/// What is wrong, if anything.
	pub problems: Vec<Problem>,
	/// What a repair of its log file or state file, found damaged, made good, if one ran and
	/// succeeded.
	pub repaired: Option<Repair>,
}

/// Something wrong with a space.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Problem {
	/// The check of the log file found it damaged, or could not run: SQLite's own check, or
	/// the check of a change against its tag, ID and sealed payload, and of the columns that
	/// its header tells, or of a stored key that does not decode.
	Database(String),
	/// A stored change's signature is not valid: the log file was damaged or tampered
	/// with. Opening the library trusts the signatures checked when changes arrived.
	ForgedChange(ChangeId),
	/// A stored change cannot be read, as the error says, such as one that this replica did
	/// not store: the log file was damaged or tampered with.
	DamagedChange(ChangeId, String),
	/// The replica's copy of a blob is damaged: it is moved aside, and a sync brings it again
	/// from a replica that holds it intact.
	DamagedBlob(Hash),
	/// The replica's copy of a blob is intact, but its key does not open it to its content:
	/// the key was wrong, and is dropped, so that a sync brings the right one, or another copy.
	WrongBlobKey(Hash),
	/// The replica's copy of a blob cannot be read, as the error says.
	UnreadableBlob(Hash, String),
	/// Some stored keys of a sealed blob were bad, and opening the library removed them.
	BadBlobKeys(Hash),
	/// No key of any space of the replica opens a sealed blob, and neither a purge explains
	/// why nor a crash as it was written: unless another replica sends one, its content is
	/// lost. The replica's spaces share their blob directory, so the personal space's report
	/// names these.
	KeylessBlob(Hash),
	/// A file in the replica's blob directory is not a sealed blob, which the personal
	/// space's report names.
	UnknownFile(PathBuf),
	/// A check could not be finished, as the error says.
	Unchecked(String),
	/// SQLite's check of the state file, which authenticates every page, found it damaged,
	/// or could not run. The state file holds only what is derived from the log file.
	StateFile(String),
	/// SQLite found the database of small blobs, which the spaces share, damaged.
	SmallBlobs(String),
	/// The log file, the state file or the database of small blobs is damaged, but another
	/// program has it open, and only one that has it alone repairs it.
	RepairWaits,
	/// The log file, the state file or the database of small blobs is damaged, and repairing
	/// it failed, as the error says.
	NotRepaired(String),
}

impl Report {
	/// How many problems checking found.
	#[must_use]
	pub fn problems(&self) -> usize {
		let spaces: usize = self.spaces.iter().map(|space| space.problems.len()).sum();
		let saves = self.saves.damaged.len()
			+ self.saves.drafts_damaged
			+ usize::from(self.saves.failed.is_some());
		spaces + self.small_blobs.len() + saves
	}

	/// Whether nothing is wrong.
	#[must_use]
	pub fn is_sound(&self) -> bool {
		self.problems() == 0
	}
}

impl Library {
	/// Checks the library: every log file in full, as
	/// [`StoredLog::check_log_file`] says, the signature of every change, every state file,
	/// as [`StoredLog::check_state_file`] says, and every blob that the replica can read,
	/// read in full against its content hash. The rest of every change was checked again,
	/// and bad stored keys removed, when the library was opened; the report names the keys
	/// removed. A damaged log file or state file is repaired, if this program has the space
	/// alone ([`Library::repair_space`]); what a repair of a log file lost, the next sync
	/// brings again from other replicas. The database of small blobs is read in full first,
	/// and repaired so too ([`Library::repair_small_blobs`]). Blobs found intact are
	/// recorded as checked at `wall_millis`; a damaged copy is moved aside, so that a sync
	/// brings it again, as the regular check does ([technical design: checking and repair]).
	/// Files that this device keeps where they were found are read there and checked against
	/// their hashes too, and those whose size and modification time are unchanged recorded as
	/// checked. The saves that this device keeps of its places are read last, but for an AI
	/// client, which is told nothing of them. What one check cannot finish is a problem in the
	/// report, and the other checks go on.
	///
	/// [technical design: checking and repair]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#97-checking-and-repair
	///
	/// # Errors
	///
	/// Returns an error if a batch of changes is open, whose changes are not saved yet, or
	/// if the library has a space it did not open, which it never should.
	pub fn verify(&mut self, wall_millis: u64) -> Result<Report, NodeError> {
		if self.spaces.values().any(|open| open.stored.in_batch()) {
			return Err(StoreError::InBatch.into());
		}
		let mut ids: Vec<SpaceId> = self.spaces.keys().copied().collect();
		ids.sort_by_key(|&id| (id != self.info.personal, id));
		// What each space explains of the blob directory that they share.
		let mut known = BTreeMap::new();
		for (&id, open) in &self.spaces {
			known.insert(id, open.stored.known_blobs());
		}
		let (small_blobs, repaired_blobs) = self.check_small_blobs();
		let mut spaces = Vec::new();
		for id in ids {
			let (name, unnamed) = match self.space(id)?.name(&self.languages) {
				Ok(name) => (name, None),
				Err(error) => (None, Some(Problem::Unchecked(error.to_string()))),
			};
			let open = self.spaces.get_mut(&id).ok_or(NodeError::NoSpace(id))?;
			let mut report = SpaceReport {
				id,
				name,
				changes: open.stored.log().kept()?,
				blobs: 0,
				waiting: 0,
				in_place: 0,
				changed: Vec::new(),
				problems: unnamed.into_iter().collect(),
				repaired: None,
			};
			// Without what another space explains, the files that no space explains are not
			// told apart; the space's own checks go on.
			let mut elsewhere = BTreeSet::new();
			let mut strays = id == self.info.personal;
			for (_, other) in known.iter().filter(|(other, _)| **other != id) {
				match other {
					Ok(other) => elsewhere.extend(other),
					Err(error) => {
						if strays {
							report.problems.push(Problem::Unchecked(error.to_string()));
						}
						strays = false;
					}
				}
			}
			check_space(
				(&mut open.stored, &open.keys, &self.directory),
				(&elsewhere, strays),
				wall_millis,
				&mut report,
			);
			self.repair_reported(id, &mut report);
			// A space that could not be opened again after its repair is checked no further.
			let Some(open) = self.spaces.get(&id) else {
				spaces.push(report);
				continue;
			};
			let read = self.check_in_place(id, open, &mut report);
			// Every unchanged plain copy is recorded as checked, held or not, those read
			// above without reading them again.
			if let Err(error) = self.check_plain_now(id, &read, wall_millis) {
				report.problems.push(Problem::Unchecked(error.to_string()));
			}
			spaces.push(report);
		}
		// What was moved aside is recorded in every space that keeps a key for it.
		self.note_aside(wall_millis);
		Ok(Report {
			spaces,
			small_blobs,
			repaired_blobs,
			saves: self.check_saves(),
		})
	}

	/// Reads the database of small blobs in full, and repairs it if it is damaged. Returns what
	/// is wrong with it, and what the repair made good.
	fn check_small_blobs(&self) -> (Vec<Problem>, Option<RepairedBlobs>) {
		let mut problems = match ReplicaBlobs::of(self.directory()).check_database() {
			Ok(found) => found.into_iter().map(Problem::SmallBlobs).collect(),
			Err(error) => vec![Problem::Unchecked(error.to_string())],
		};
		if !self.small_blobs_damaged() {
			return (problems, None);
		}
		match self.repair_small_blobs() {
			Ok(repaired) => return (problems, Some(repaired)),
			Err(error) if error.in_use() => problems.push(Problem::RepairWaits),
			Err(error) => problems.push(Problem::NotRepaired(error.to_string())),
		}
		(problems, None)
	}

	/// Repairs a space whose log file or state file the checks found damaged, as its report
	/// says, or a read in this program did, and notes the repair in the report.
	fn repair_reported(&mut self, id: SpaceId, report: &mut SpaceReport) {
		let reported = report
			.problems
			.iter()
			.filter_map(|problem| match problem {
				Problem::Database(_) | Problem::ForgedChange(_) | Problem::DamagedChange(..) => {
					Some(Damage::Log)
				}
				Problem::StateFile(_) => Some(Damage::State),
				_ => None,
			})
			.max();
		let Some(damage) = reported.max(found_damaged(&log_path(&self.directory, id))) else {
			return;
		};
		match self.repair_space(id, damage) {
			Ok(repaired) => report.repaired = Some(repaired),
			Err(error) if error.in_use() => report.problems.push(Problem::RepairWaits),
			Err(error) => report
				.problems
				.push(Problem::NotRepaired(error.to_string())),
		}
		// The signatures that the repair would have checked are checked here.
		if report.repaired.is_none()
			&& damaged_log(report)
			&& let Some(open) = self.spaces.get(&id)
		{
			forged_reported(&open.stored, report);
		}
	}
}

/// Whether a report holds damage that SQLite or the check of the log file found in it.
fn damaged_log(report: &SpaceReport) -> bool {
	report
		.problems
		.iter()
		.any(|problem| matches!(problem, Problem::Database(_)))
}

/// Adds to a report the changes of a space whose signatures do not check out, or that do
/// not read.
fn forged_reported(stored: &StoredLog, report: &mut SpaceReport) {
	match stored.log().forged() {
		Ok(forged) => {
			report
				.problems
				.extend(forged.into_iter().map(|(id, unreadable)| match unreadable {
					None => Problem::ForgedChange(id),
					Some(error) => Problem::DamagedChange(id, error.to_string()),
				}));
		}
		Err(error) => report.problems.push(Problem::Unchecked(error.to_string())),
	}
}

/// Checks a space's log file and blobs. The sealed hashes that the replica's other spaces
/// explain are `elsewhere`; the files that no space explains, and those that are no sealed
/// blobs, are named only where `strays` says, as all spaces share the blob directory. `keys`
/// are the space's, of the library in `directory`.
fn check_space(
	(stored, keys, directory): (&mut StoredLog, &SpaceKeys, &Path),
	(elsewhere, strays): (&BTreeSet<Hash>, bool),
	wall_millis: u64,
	report: &mut SpaceReport,
) {
	report.problems.extend(
		stored
			.check_log_file(&|| false)
			.unwrap_or_default()
			.into_iter()
			.map(Problem::Database),
	);
	// A log file found damaged is repaired, which checks every signature again as it takes
	// the changes in again; if it is not, they are checked after ([`forged_reported`]).
	if !damaged_log(report) {
		forged_reported(stored, report);
	}
	match stored.check_state_file() {
		Ok(found) => report
			.problems
			.extend(found.into_iter().map(Problem::StateFile)),
		Err(error) => report.problems.push(Problem::StateFile(error.to_string())),
	}
	match stored.check_blob_keys(keys) {
		Ok(found) => (report.problems).extend(found.into_iter().map(Problem::BadBlobKeys)),
		Err(error) => report.problems.push(Problem::Unchecked(error.to_string())),
	}
	let inventory = match stored.blob_inventory(elsewhere) {
		Ok(inventory) => inventory,
		Err(error) => {
			report.problems.push(Problem::Unchecked(error.to_string()));
			return;
		}
	};
	report.waiting = inventory.waiting;
	if strays {
		report
			.problems
			.extend(inventory.keyless.into_iter().map(Problem::KeylessBlob));
		report
			.problems
			.extend(inventory.unknown.into_iter().map(Problem::UnknownFile));
	}
	let mut damaged = BTreeSet::new();
	for content in inventory.held {
		report.blobs += 1;
		match stored.verify_blob(&content, wall_millis) {
			Ok(()) => {}
			Err(StoreError::DamagedBlob) => {
				damaged.insert(content);
				report.problems.push(damaged_or_wrong_key(
					(&mut *stored, keys, directory),
					&content,
				));
			}
			Err(error @ (StoreError::Io(_) | StoreError::MissingBlob)) => report
				.problems
				.push(Problem::UnreadableBlob(content, error.to_string())),
			Err(error) => {
				report.problems.push(Problem::Unchecked(error.to_string()));
				return;
			}
		}
	}
	// The copies kept aside, moved by an earlier check or by this one in another space,
	// that still read damaged: each one put back, as intact after all, is no problem.
	let aside = match stored.aside_blobs() {
		Ok(aside) => aside,
		Err(error) => {
			report.problems.push(Problem::Unchecked(error.to_string()));
			return;
		}
	};
	for sealed in aside {
		let known = stored.content_of_sealed(&sealed).ok().flatten();
		let content = known.unwrap_or(sealed);
		if damaged.contains(&content) {
			continue;
		}
		match stored.recheck_aside_blob(&sealed, &|| false) {
			Ok(SealedCheck::Intact(_) | SealedCheck::Gone) => {}
			Ok(_) => {
				damaged.insert(content);
				report.problems.push(Problem::DamagedBlob(content));
			}
			Err(error) => report
				.problems
				.push(Problem::UnreadableBlob(content, error.to_string())),
		}
	}
}

/// What a copy of `content` that did not open to its content is: damaged, where a copy's
/// bytes differ from its sealed hash, which it then moves aside; held under a wrong key, which
/// it then drops, where every copy's bytes are intact; or else unreadable, as when a copy could
/// not be read again or moved, or read well the second time.
fn damaged_or_wrong_key(
	(stored, keys, directory): (&mut StoredLog, &SpaceKeys, &Path),
	content: &Hash,
) -> Problem {
	let log = stored.log();
	let keyed = (log.blob_keys(content, keys))
		.and_then(|own| Ok(own.into_iter().chain(log.text_keys(content, keys)?)));
	let claims: Vec<(Hash, bool)> = match keyed {
		Ok(keyed) => (keyed.map(|(sealed, key)| (sealed, key.is_secret())))
			.filter(|(sealed, _)| stored.holds_sealed(sealed))
			.collect(),
		Err(error) => return Problem::UnreadableBlob(*content, error.to_string()),
	};
	let (mut moved, mut wrong) = (false, false);
	let mut failed = None;
	for (sealed, secret) in claims {
		match stored.check_opened_blob((&sealed, secret), keys, &|| false) {
			Ok(OpenedCheck::Damaged) => match stored.set_aside_blob(&sealed) {
				Ok(true) => moved = true,
				Ok(false) => {}
				Err(error) => {
					failed = Some(format!("damaged, but it could not be moved aside: {error}"));
				}
			},
			Ok(OpenedCheck::WrongKey(dropped) | OpenedCheck::Holds { dropped, .. }) => {
				wrong |= !dropped.is_empty();
				remember_wrong(directory, &dropped);
			}
			Ok(OpenedCheck::Unread) => {}
			Err(error) => failed = Some(error.to_string()),
		}
	}
	match (moved, failed) {
		(true, _) => Problem::DamagedBlob(*content),
		(false, Some(failed)) => Problem::UnreadableBlob(*content, failed),
		(false, None) if wrong => Problem::WrongBlobKey(*content),
		(false, None) => Problem::UnreadableBlob(
			*content,
			"it read wrong once, and not when read again".to_owned(),
		),
	}
}

impl Library {
	/// Checks the files of a space that this device keeps only where it found them: reads each
	/// place where it found one, and tells whether it still holds the content. Returns the hash
	/// of each place it read.
	fn check_in_place(
		&self,
		space: SpaceId,
		open: &Space,
		report: &mut SpaceReport,
	) -> BTreeMap<String, Hash> {
		let mut read = BTreeMap::new();
		let files = match (open.stored).find(&fields::TYPE, &Value::Text(FILE.to_string())) {
			Ok(files) => files,
			Err(error) => {
				report.problems.push(Problem::Unchecked(error.to_string()));
				return read;
			}
		};
		let mut checked = BTreeSet::new();
		for file in files {
			match self.kept_in_place(space, open, file, &mut checked) {
				Ok(Some((content, places))) => {
					let mut held = false;
					for place in places {
						let found = blake3_of(&place);
						if found.as_ref().is_ok_and(|found| *found == content) {
							held = true;
						} else {
							report.changed.push(place.clone());
						}
						if let Ok(found) = found {
							read.insert(place.to_string_lossy().into_owned(), found);
						}
					}
					report.in_place += usize::from(held);
				}
				Ok(None) => {}
				Err(error) => {
					report.problems.push(Problem::Unchecked(error.to_string()));
					return read;
				}
			}
		}
		read
	}

	/// The content of a file that this device keeps only where it found it, and the places
	/// there, unless the file is deleted, its content is in the store, or it was checked
	/// already, as `checked` notes.
	fn kept_in_place(
		&self,
		space: SpaceId,
		open: &Space,
		file: EntityId,
		checked: &mut BTreeSet<EntityId>,
	) -> Result<Option<(Hash, Vec<PathBuf>)>, NodeError> {
		let state = open.stored.log().state();
		let file = state.canonical(file)?;
		if !checked.insert(file) || open.stored.is_gone(file)? {
			return Ok(None);
		}
		let content =
			state
				.current(file, &CONTENT)?
				.iter()
				.find_map(|statement| match statement.value {
					Value::Blob { hash, .. } => Some(hash),
					_ => None,
				});
		let Some(content) = content else {
			return Ok(None);
		};
		if open.holds_ordinary(&content)? {
			return Ok(None);
		}
		Ok(Some((content, self.found_here(space, file)?)))
	}
}
