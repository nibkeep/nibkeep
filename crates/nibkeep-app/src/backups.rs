//! The person's backups: folders on drives and shares that hold the spaces' sealed changes
//! and blobs, and no keys
//! ([technical design](https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#910-backups)).
//! A computer finds them under the folders that its drives and shares are mounted at, and
//! where it found them last. Backups are made and updated in folders by their paths, as on
//! a computer; folders that a phone's system picker gives are the app's own to reach.
//!
//! An update takes as long as the library is large, so it works on a library of its own,
//! and the app's other calls are answered meanwhile. Locking the library stops it checking
//! the backup's copies.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use getrandom::SysRng;
use getrandom::rand_core::UnwrapErr;
use nibkeep_base::EntityId;
use nibkeep_node::{Backup, BackupEdit, BackupUpdate, Library, NewBackup, NodeError};
use serde_json::{Value as Json, json};

use crate::fetching::not_here;
use crate::held::{Mark, hold, waiting, with_open};
use crate::{Failure, holding, wall_millis};

/// Where this device last found each backup, as the program that syncs it recorded, and
/// when it last updated it here.
fn remembered(library: &Library) -> Result<BTreeMap<EntityId, (PathBuf, Option<u64>)>, Failure> {
	Ok(library
		.sync_records(UnwrapErr(SysRng))?
		.backup_folders()?
		.into_iter()
		.map(|(backup, found)| (backup, (found.folder, found.updated)))
		.collect())
}

/// The backups that this device finds now, each with its folder: under its drives' folders
/// and where it found them last, by a path. Folders that it found otherwise, as a phone's
/// picker gives them, are left to the app.
fn found(
	library: &Library,
	remembered: &BTreeMap<EntityId, (PathBuf, Option<u64>)>,
) -> Result<BTreeMap<EntityId, PathBuf>, Failure> {
	Ok(library
		.find_backups(&by_path(remembered))?
		.into_iter()
		.map(|(backup, folder)| (backup.id, folder))
		.collect())
}

/// The folders where this device found backups last by a path.
fn by_path(remembered: &BTreeMap<EntityId, (PathBuf, Option<u64>)>) -> BTreeMap<EntityId, PathBuf> {
	remembered
		.iter()
		.filter(|(_, (folder, _))| folder.is_absolute())
		.map(|(backup, (folder, _))| (*backup, folder.clone()))
		.collect()
}

/// The backup that the request names by its ID in `id`.
fn backup_of(library: &Library, request: &Json) -> Result<Backup, Failure> {
	let id = request["id"].as_str().unwrap_or_default();
	let id: EntityId = id
		.parse()
		.map_err(|_| Failure::Request(format!("{id} is not a backup's ID")))?;
	library
		.backups()?
		.into_iter()
		.find(|backup| backup.id == id)
		.ok_or_else(|| NodeError::WhichBackup(format!("{id} is no backup of yours")).into())
}

/// What an update did, as [`update_backup`] answers it.
fn update_json(update: &BackupUpdate) -> Json {
	json!({
		"update": update.update,
		"unclean": update.unclean,
		"written": {"changes": update.written.changes, "blobs": update.written.blobs, "bytes": update.written.bytes},
		"taken": {"changes": update.taken.changes, "blobs": update.taken.blobs, "bytes": update.taken.bytes},
		"purged": update.purged,
		"waiting": update.waiting,
		"unfit": update.unfit,
		"unfit_bytes": update.unfit_bytes,
		"damaged": update.damaged,
		"repaired": update.repaired,
		"held": update.held,
		"held_bytes": update.held_bytes,
		"elsewhere": holding::out_of_reach_json(&update.elsewhere),
	})
}

/// The person's backups, as `backups`, by name: each with its `id`, `name`, the `spaces` it
/// holds, by their names, whether it is kept `away` from home, and the `folder` where this
/// device finds it now, or null; where it does, the number of its last `update`, how many
/// sealed blobs it `held` then, how many bytes are due `to_check` and how many copies were
/// found `damaged`, each null where it does not; and when this device last `updated` it, in
/// milliseconds since 1970, or null.
///
/// # Errors
///
/// Where the personal space or the records of syncing do not read.
pub fn backups(library: &Library) -> Result<Json, Failure> {
	let remembered = remembered(library)?;
	let found = found(library, &remembered)?;
	let now = wall_millis();
	let mut rows = Vec::new();
	for backup in library.backups()? {
		let folder = found.get(&backup.id);
		let state = folder.and_then(|folder| library.backup_state(&backup, folder, now).ok());
		let spaces: Vec<String> = backup
			.spaces
			.iter()
			.map(|space| {
				library
					.space_name(*space)
					.ok()
					.flatten()
					.unwrap_or_else(|| space.to_string())
			})
			.collect();
		rows.push(json!({
			"id": backup.id.to_string(),
			"name": backup.name,
			"spaces": spaces,
			"away": backup.away,
			"folder": folder,
			"update": state.as_ref().map(|state| state.update),
			"held": state.as_ref().map(|state| state.held),
			"to_check": state.as_ref().map(|state| state.to_check),
			"damaged": state.as_ref().map(|state| state.damaged),
			"updated": remembered.get(&backup.id).and_then(|(_, updated)| *updated),
		}));
	}
	Ok(json!({"backups": rows}))
}

/// Updates a backup in a folder with a library of its own, without the secrets, which a
/// backup never holds, so that the app answers other calls meanwhile; and records where it
/// is, and when it was updated. Locking the library stops it checking the backup's copies.
fn update_in(backup: &Backup, folder: &Path) -> Result<Json, Failure> {
	let mark = Mark::now();
	let closed = {
		let held = hold();
		let Some(closed) = held.as_ref() else {
			return Err(Failure::Locked);
		};
		closed.without_secrets()
	};
	let mut library = waiting(|| closed.open())?;
	let Some(update) =
		library.update_backup(backup, folder, &wall_millis, &|| mark.library_locked())?
	else {
		return Err(Failure::Busy);
	};
	let kept = library.changes_kept()?;
	library.sync_records(UnwrapErr(SysRng))?.record_backup(
		backup.id,
		folder,
		Some((wall_millis(), kept)),
	)?;
	Ok(update_json(&update))
}

/// Makes a backup of every space of the library in the request's `folder`, a path, which
/// must be new or empty, named as the request's `name` says, or else after the folder, kept
/// `away` from home if it says so; records where it is; and updates it, which takes as long
/// as the library is large. Answers what the update did, as [`update_backup`] does, with
/// the backup's `id`, and whether the folder is `on_share`, a network share, which counts
/// as a disk of its own.
///
/// # Errors
///
/// Where the request names no folder; where the folder holds something, lies in a library
/// or in a cloud drive's folder, as [`Library::add_backup`] says; where the library is
/// locked, or the update fails. A backup whose update failed stays, to update again.
pub fn add_backup(request: &Json) -> Result<Json, Failure> {
	let Some(folder) = request["folder"]
		.as_str()
		.filter(|folder| !folder.is_empty())
	else {
		return Err(Failure::Request("no folder for the backup".to_owned()));
	};
	let folder = std::path::absolute(folder).unwrap_or_else(|_| PathBuf::from(folder));
	let name = match request["name"].as_str().map(str::trim) {
		Some(name) if !name.is_empty() => name.to_owned(),
		_ => folder.file_name().map_or_else(
			|| "Backup".to_owned(),
			|name| name.to_string_lossy().into_owned(),
		),
	};
	let new = NewBackup {
		name,
		away: request["away"].as_bool().unwrap_or(false),
		..NewBackup::default()
	};
	let added = with_open(|library| {
		let added = library.add_backup(&folder, &new, wall_millis(), &mut UnwrapErr(SysRng))?;
		// Where it is, so that it is found also if the update fails.
		library
			.sync_records(UnwrapErr(SysRng))?
			.record_backup(added.backup.id, &folder, None)?;
		Ok(added)
	})?;
	let mut answer = update_in(&added.backup, &folder)?;
	answer["id"] = json!(added.backup.id.to_string());
	answer["on_share"] = json!(added.on_share);
	Ok(answer)
}

/// Updates the backup that the request's `id` names, where this device finds it: takes in
/// what the library lacks, writes what the backup lacks, and checks its copies. Answers
/// what the update did: its number, as `update`, and whether the one before it was cut
/// short, as `unclean`; the `changes`, `blobs` and `bytes` `written` to the backup and
/// `taken` in from it; how many items and files of purged content left it, as `purged`,
/// and how many purges are `waiting` there; how many sealed blobs did not fit, as `unfit`,
/// and their bytes, as `unfit_bytes`; how many copies it found `damaged` and how many of
/// those it `repaired`; how many sealed blobs the backup `held` then, and their bytes, as
/// `held_bytes`; and the spaces of the backup that this device does not hold, which it
/// neither took in nor wrote, each with the person's devices that hold it, as `elsewhere`
/// ([`holding::out_of_reach_json`]).
///
/// # Errors
///
/// A failure of the kind `not_here` where this device does not find the backup; and where
/// the request names none of the person's backups, the library is locked, or the update
/// fails.
pub fn update_backup(request: &Json) -> Result<Json, Failure> {
	let (backup, folder) = with_open(|library| {
		let backup = backup_of(library, request)?;
		let folder = library
			.find_backups_to_update(&by_path(&remembered(library)?))?
			.into_iter()
			.find(|(found, _)| found.id == backup.id)
			.map(|(_, folder)| folder);
		Ok((backup, folder))
	})?;
	let Some(folder) = folder else {
		return Err(not_here(format!(
			"This device does not find the backup {}: plug in its drive, or connect its share.",
			backup.name
		)));
	};
	update_in(&backup, &folder)
}

/// Changes the backup that the request's `id` names: its `name`, or whether it is kept
/// `away` from home; what the request leaves out stays.
///
/// # Errors
///
/// Where the request names none of the person's backups, gives an empty name, or the
/// change does not save.
pub fn edit_backup(library: &mut Library, request: &Json) -> Result<Json, Failure> {
	let backup = backup_of(library, request)?;
	let edit = BackupEdit {
		name: request["name"].as_str().map(str::to_owned),
		away: request["away"].as_bool(),
		..BackupEdit::default()
	};
	library.edit_backup(backup.id, &edit, wall_millis(), &mut UnwrapErr(SysRng))?;
	Ok(json!({}))
}

/// Removes the record of the backup that the request's `id` names: its folder stays as it
/// is, and counts as a copy no longer.
///
/// # Errors
///
/// Where the request names none of the person's backups, or the change does not save.
pub fn remove_backup(library: &mut Library, request: &Json) -> Result<Json, Failure> {
	let backup = backup_of(library, request)?;
	library.remove_backup(backup.id, wall_millis(), &mut UnwrapErr(SysRng))?;
	Ok(json!({}))
}
