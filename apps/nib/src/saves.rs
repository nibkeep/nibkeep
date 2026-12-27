//! What programs saved in places between versions, which this device keeps by itself
//! ([technical design: kept saves]). A save is named as `save:12` wherever a command takes a
//! revision of a folder.
//!
//! [technical design: kept saves]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#1510-kept-saves

use std::io::Write;

use nibkeep_base::{EntityId, SpaceId};
use nibkeep_node::{Library, NodeError, Save, SaveId, Saved};
use serde_json::json;

use crate::escapes::Printer;
use crate::folders::{at_or_under, bytes, diff_json, diff_text, moment_json};
use crate::output::{count, moment_text, print_json, shown};
use crate::{CliError, Environment, Timings, unlock_secrets};

/// The save that a reference names, as `save:12`, if it is such a name.
pub(crate) fn named(reference: &str) -> Option<SaveId> {
	reference.strip_prefix("save:")?.parse().ok()
}

/// The name of a save.
pub(crate) fn name(id: SaveId) -> String {
	format!("save:{id}")
}

/// What a save holds, in a word or two after its path.
fn what(save: &Save) -> String {
	match &save.saved {
		Saved::File { length, .. } => bytes(*length),
		Saved::Link { target } => format!("a link to {}", shown(target)),
		Saved::Secret { .. } => "a secret file".to_owned(),
	}
}

fn save_json(save: &Save) -> serde_json::Value {
	let (content, length, target) = match &save.saved {
		Saved::File { content, length } => (Some(content.to_string()), Some(*length), None),
		Saved::Link { target } => (None, None, Some(target)),
		Saved::Secret { .. } => (None, None, None),
	};
	json!({
		"save": name(save.id),
		"at": moment_json(save.kept_at),
		"path": save.path,
		"entity": save.entity.map(|entity| entity.to_string()),
		"content": content,
		"length": length,
		"target": target,
		"executable": save.executable,
		"secret": matches!(save.saved, Saved::Secret { .. }),
		"past": save.is_past,
	})
}

/// Runs `nib log --saves`: lists the saves of a folder that this device keeps, or those of the
/// file at `path` or of what is in the folder there, the newest first.
pub(crate) fn list(
	library: &Library,
	(space, folder, path): (SpaceId, EntityId, Option<&str>),
	json: bool,
	zone: &jiff::tz::TimeZone,
	output: &mut dyn Write,
) -> Result<(), CliError> {
	let mut saves = library.saves_in_folder(space, folder)?;
	if let Some(path) = path {
		// Those of a file that had another path when it was saved too.
		let entries = library.folder_entries(space, folder)?;
		let of_file = (entries.iter())
			.find(|entry| entry.path == path)
			.map(|entry| entry.entity);
		saves.retain(|save| {
			at_or_under(&save.path, path) || (save.entity.is_some() && save.entity == of_file)
		});
	}
	if json {
		let listed: Vec<serde_json::Value> = saves.iter().map(save_json).collect();
		return print_json(&json!(listed), output);
	}
	if saves.is_empty() {
		writeln!(output, "No saves are kept")?;
	}
	for save in &saves {
		writeln!(
			output,
			"{}  {}  {}, {}{}",
			name(save.id),
			moment_text(save.kept_at, zone),
			shown(&save.path),
			what(save),
			if save.is_past { ", recorded since" } else { "" },
		)?;
	}
	Ok(())
}

/// Runs `nib show` for a save: what it is, and what it changed.
pub(crate) fn show<E: Environment>(
	library: &Library,
	id: SaveId,
	(context, colors, json): (usize, bool, bool),
	environment: &E,
	output: &mut Printer<'_>,
) -> Result<(), CliError> {
	let save = library.save(id)?;
	let changed = library.save_change(&save, (false, context))?;
	if json {
		let mut value = save_json(&save);
		value["diff"] = diff_json(&changed);
		return print_json(&value, output);
	}
	writeln!(
		output,
		"{}  {}  {}, {}",
		name(id),
		moment_text(save.kept_at, &environment.time_zone()),
		shown(&save.path),
		what(&save),
	)?;
	writeln!(output)?;
	diff_text(&changed, colors, output)
}

/// Unlocks the secrets, asking for their passphrase, if one of `saves` is of a secret file and
/// they are locked; where nobody can type it, fails as they are.
pub(crate) fn unlock_for<E: Environment>(
	library: &mut Library,
	saves: &[&Save],
	(environment, timings): (&mut E, &mut Timings),
) -> Result<(), CliError> {
	let secret = (saves.iter()).any(|save| matches!(save.saved, Saved::Secret { .. }));
	if !secret || library.secrets_unlocked(library.personal_space()) {
		return Ok(());
	}
	match unlock_secrets(library, false, environment, timings) {
		Err(CliError::Io(_)) => Err(NodeError::SecretsLocked.into()),
		done => done,
	}
}

/// Runs `nib diff` for one save, against the copy of its file as it is now, or for two.
pub(crate) fn diff<E: Environment>(
	library: &mut Library,
	asking: (&mut E, &mut Timings),
	(from, given): (SaveId, &[String]),
	(secrets, context): (bool, usize),
	(colors, json): (bool, bool),
	output: &mut Printer<'_>,
) -> Result<(), CliError> {
	let to = match given {
		[] => None,
		[to] => Some(named(to).ok_or(CliError::DiffOfSaves)?),
		_ => return Err(CliError::DiffOfSaves),
	};
	let from = library.save(from)?;
	let to = to.map(|to| library.save(to)).transpose()?;
	if secrets {
		let saves: Vec<&Save> = std::iter::once(&from).chain(&to).collect();
		unlock_for(library, &saves, asking)?;
	}
	let diffs = library.save_diff((&from, to.as_ref()), (secrets, context))?;
	if json {
		return print_json(&diff_json(&diffs), output);
	}
	diff_text(&diffs, colors, output)
}

/// Runs `nib purge` for saves: deletes them from this device, which alone has them, once
/// `confirmed`, and otherwise says what it would do.
pub(crate) fn purge(
	library: &Library,
	(first, others, confirmed): (SaveId, &[String], bool),
	json: bool,
	zone: &jiff::tz::TimeZone,
	output: &mut dyn Write,
) -> Result<(), CliError> {
	let mut ids = vec![first];
	for other in others {
		ids.push(named(other).ok_or(CliError::PurgeOfSaves)?);
	}
	let saves: Vec<Save> = (ids.iter())
		.map(|&id| library.save(id))
		.collect::<Result<_, NodeError>>()?;
	if confirmed {
		library.delete_saves(&ids)?;
	}
	if json {
		let listed: Vec<serde_json::Value> = saves.iter().map(save_json).collect();
		print_json(&json!({ "saves": listed, "purged": confirmed }), output)?;
	} else if confirmed {
		writeln!(output, "Purged {}", count(ids.len(), "save", "saves"))?;
	} else {
		for save in &saves {
			writeln!(
				output,
				"Would purge {}, of {} from {}",
				name(save.id),
				shown(&save.path),
				moment_text(save.kept_at, zone)
			)?;
		}
	}
	if confirmed {
		Ok(())
	} else {
		Err(CliError::Unconfirmed)
	}
}
