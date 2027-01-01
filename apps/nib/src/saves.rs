//! What programs saved in places between versions, which this device keeps by itself
//! ([technical design: kept saves]), and what the person's other devices told it that they
//! have not committed ([technical design: drafts]). A save is named as `save:12` wherever a
//! command takes a revision of a folder, and one of another device as `save:12@laptop`.
//!
//! [technical design: kept saves]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#1510-kept-saves
//! [technical design: drafts]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#1511-drafts-on-the-persons-other-devices

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::Write;

use nibkeep_base::{EntityId, SpaceId};
use nibkeep_node::{KeyId, Library, NodeError, Save, SaveId, Saved};
use serde_json::json;

use crate::escapes::Printer;
use crate::folders::{at_or_under, bytes, diff_json, diff_text, moment_json};
use crate::output::{count, moment_text, print_json, shown};
use crate::{CliError, Environment, Timings, unlock_secrets};

/// A save as a reference names it: by its number, and one of another device by that too.
#[derive(Clone, Debug)]
pub(crate) struct Named {
	id: SaveId,
	device: Option<String>,
}

/// The save that a reference names, as `save:12` or `save:12@laptop`, if it is such a name.
pub(crate) fn named(reference: &str) -> Option<Named> {
	let named = reference.strip_prefix("save:")?;
	let (id, device) =
		(named.split_once('@')).map_or((named, None), |(id, device)| (id, Some(device.to_owned())));
	let id = id.parse().ok()?;
	Some(Named { id, device })
}

/// The name of a save that this device kept.
pub(crate) fn name(id: SaveId) -> String {
	format!("save:{id}")
}

/// How the names of saves call the person's other devices that told this one of theirs.
pub(crate) struct Devices(BTreeMap<KeyId, Device>);

struct Device {
	/// Its name in the names of its saves.
	handle: String,
	/// Its own name, if it is known.
	name: Option<String>,
}

impl Devices {
	/// Those that told this device of saves.
	pub(crate) fn of(library: &Library) -> Result<Self, NodeError> {
		let telling = library.saves()?.devices()?;
		if telling.is_empty() {
			return Ok(Self(BTreeMap::new()));
		}
		let mut names: BTreeMap<KeyId, String> = (library.replicas()?.into_iter())
			.filter_map(|replica| Some((replica.signing?.id(), replica.device_name?)))
			.collect();
		let handles: Vec<String> = (telling.iter())
			.map(|key| (names.get(key)).map_or_default(|name| handle(name)))
			.collect();
		let is_plain = |handle: &String| {
			let same = |other: &&String| other.to_lowercase() == handle.to_lowercase();
			!handle.is_empty() && handles.iter().filter(same).count() == 1
		};
		let devices = (telling.iter().zip(&handles))
			.map(|(&key, handle)| {
				let handle = if is_plain(handle) {
					handle.clone()
				} else {
					let by_key = key.as_bytes()[..4]
						.iter()
						.fold(String::new(), |mut hex, byte| {
							let _ = write!(hex, "{byte:02x}");
							hex
						});
					let dash = if handle.is_empty() { "" } else { "-" };
					format!("{handle}{dash}{by_key}")
				};
				let name = names.remove(&key);
				(key, Device { handle, name })
			})
			.collect();
		Ok(Self(devices))
	}

	/// The name of a save, of this device or another.
	pub(crate) fn name(&self, save: &Save) -> String {
		let own = name(save.id);
		let Some(key) = save.device else {
			return own;
		};
		match self.0.get(&key) {
			Some(device) => format!("{own}@{}", device.handle),
			None => format!("{own}@{}", key.to_text()),
		}
	}

	/// The save that a command was given, of this device or another.
	pub(crate) fn find(&self, library: &Library, named: &Named) -> Result<Save, CliError> {
		let Some(given) = &named.device else {
			return Ok(library.saves()?.get(named.id)?);
		};
		let is_given = |device: &Device| {
			device.handle.to_lowercase() == given.to_lowercase()
				|| device.name.as_ref() == Some(given)
		};
		let mut found = (self.0.iter()).filter(|(_, device)| is_given(device));
		match (found.next(), found.next()) {
			(Some((&key, _)), None) => Ok(library.saves()?.of_device(key, named.id)?),
			_ => Err(CliError::NoDeviceOfSaves(given.clone())),
		}
	}

	fn json(&self, save: &Save) -> serde_json::Value {
		let (content, length, target) = match &save.saved {
			Saved::File { content, length } => (Some(content.to_string()), Some(*length), None),
			Saved::Link { target } => (None, None, Some(target)),
			Saved::Secret { .. } => (None, None, None),
		};
		let device = (save.device)
			.and_then(|key| self.0.get(&key))
			.map(|device| device.name.as_ref().unwrap_or(&device.handle));
		json!({
			"save": self.name(save),
			"device": device,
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
}

/// A device's name as the names of its saves have it, so that no shell reads it otherwise: a dash
/// for whatever stands between its letters and digits, but for dots and underscores.
fn handle(name: &str) -> String {
	name.split(|letter: char| !(letter.is_alphanumeric() || matches!(letter, '.' | '_')))
		.filter(|word| !word.is_empty())
		.collect::<Vec<_>>()
		.join("-")
}

/// The save that a command was given.
pub(crate) fn find(library: &Library, named: &Named) -> Result<Save, CliError> {
	Devices::of(library)?.find(library, named)
}

/// What a save holds, in a word or two after its path.
fn what(save: &Save) -> String {
	match &save.saved {
		Saved::File { length, .. } => bytes(*length),
		Saved::Link { target } => format!("a link to {}", shown(target)),
		Saved::Secret { .. } => "a secret file".to_owned(),
	}
}

/// Runs `nib log --saves`: lists the saves of a folder that this device keeps, and those that the
/// person's other devices told it of, or those of the file at `path` or of what is in the folder
/// there, the newest first.
pub(crate) fn list(
	library: &Library,
	(space, folder, path): (SpaceId, EntityId, Option<&str>),
	json: bool,
	zone: &jiff::tz::TimeZone,
	output: &mut dyn Write,
) -> Result<(), CliError> {
	let kept = library.saves()?;
	let mut saves = kept.in_folder(space, folder)?;
	let others = kept.on_other_devices(space, folder)?;
	if !others.is_empty() {
		saves.extend(others);
		saves.sort_by_key(|save| std::cmp::Reverse(save.kept_at));
	}
	let devices = Devices::of(library)?;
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
		let listed: Vec<serde_json::Value> = saves.iter().map(|save| devices.json(save)).collect();
		return print_json(&json!(listed), output);
	}
	if saves.is_empty() {
		writeln!(output, "No saves are kept")?;
	}
	for save in &saves {
		writeln!(
			output,
			"{}  {}  {}, {}{}",
			devices.name(save),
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
	named: &Named,
	(context, colors, json): (usize, bool, bool),
	environment: &E,
	output: &mut Printer<'_>,
) -> Result<(), CliError> {
	let devices = Devices::of(library)?;
	let save = devices.find(library, named)?;
	let changed = library.saves()?.change(&save, (false, context))?;
	if json {
		let mut value = devices.json(&save);
		value["diff"] = diff_json(&changed);
		return print_json(&value, output);
	}
	writeln!(
		output,
		"{}  {}  {}, {}",
		devices.name(&save),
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
	(from, given): (&Named, &[String]),
	(secrets, context): (bool, usize),
	(colors, json): (bool, bool),
	output: &mut Printer<'_>,
) -> Result<(), CliError> {
	let to = match given {
		[] => None,
		[to] => Some(named(to).ok_or(CliError::DiffOfSaves)?),
		_ => return Err(CliError::DiffOfSaves),
	};
	let devices = Devices::of(library)?;
	let from = devices.find(library, from)?;
	let to = to.map(|to| devices.find(library, &to)).transpose()?;
	if secrets {
		let saves: Vec<&Save> = std::iter::once(&from).chain(&to).collect();
		unlock_for(library, &saves, asking)?;
	}
	let diffs = (library.saves()?).diff((&from, to.as_ref()), (secrets, context))?;
	if json {
		return print_json(&diff_json(&diffs), output);
	}
	diff_text(&diffs, colors, output)
}

/// Runs `nib purge` for saves: deletes them from this device, and those of other devices from
/// what each of the person's devices holds of them, once `confirmed`, and otherwise says what it
/// would do.
pub(crate) fn purge<E: Environment>(
	library: &Library,
	(first, others, confirmed): (&Named, &[String], bool),
	json: bool,
	environment: &mut E,
	output: &mut dyn Write,
) -> Result<(), CliError> {
	let zone = environment.time_zone();
	let devices = Devices::of(library)?;
	let mut saves = vec![devices.find(library, first)?];
	for other in others {
		let named = named(other).ok_or(CliError::PurgeOfSaves)?;
		saves.push(devices.find(library, &named)?);
	}
	let of_others: Vec<(KeyId, SaveId)> = (saves.iter())
		.filter_map(|save| Some((save.device?, save.id)))
		.collect();
	if confirmed {
		let own: Vec<SaveId> = (saves.iter())
			.filter(|save| save.device.is_none())
			.map(|save| save.id)
			.collect();
		let kept = library.saves()?;
		kept.delete(&own)?;
		kept.delete_on_other_devices(&of_others, environment.rng())?;
	}
	if json {
		let listed: Vec<serde_json::Value> = saves.iter().map(|save| devices.json(save)).collect();
		print_json(&json!({ "saves": listed, "purged": confirmed }), output)?;
	} else if confirmed {
		writeln!(output, "Purged {}", count(saves.len(), "save", "saves"))?;
		if !of_others.is_empty() {
			writeln!(
				output,
				"A device whose own copy still differs from the space tells of it again."
			)?;
		}
	} else {
		for save in &saves {
			writeln!(
				output,
				"Would purge {}, of {} from {}",
				devices.name(save),
				shown(&save.path),
				moment_text(save.kept_at, &zone)
			)?;
		}
	}
	if confirmed {
		Ok(())
	} else {
		Err(CliError::Unconfirmed)
	}
}
