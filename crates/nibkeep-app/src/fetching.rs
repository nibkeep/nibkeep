//! Fetching a file that other devices hold, as it opens. An app opens a file in the device's
//! own program by writing a plain, read-only copy of its content into a folder of the
//! app's own, its views, which it hands to the system ([`Library::view_copy`]). Where this
//! device does not hold the content, the app fetches it: it asks the program that syncs
//! this device, the app itself unless another does, to sync with the devices that hold it,
//! and writes the copy then. It removes the copies it wrote as it starts.

use std::path::PathBuf;
use std::time::Duration;

use getrandom::SysRng;
use getrandom::rand_core::UnwrapErr;
use nibkeep_base::{EntityId, SpaceId};
use nibkeep_node::{Library, NodeError, Records, Replica};
use serde_json::{Value as Json, json};

use crate::held::with_open;
use crate::{Failure, spaces, syncing, wall_millis};

/// How long fetching a file waits for the program that syncs this device to bring it: a
/// film takes a while; tests wait less. Once it gives up the file still comes, as the
/// device wants it for a while after it was opened.
const FETCH_WAIT: Duration = if cfg!(any(test, feature = "testing")) {
	Duration::from_mins(1)
} else {
	Duration::from_mins(10)
};

/// The kind of a failure to give a file that neither this device holds nor a device that it
/// reached gave.
pub const NOT_HERE: &str = "not_here";

/// A file that neither this device holds nor a device that it reached gave: a failure of
/// the kind [`NOT_HERE`].
pub fn not_here(why: impl std::fmt::Display) -> Failure {
	Failure::app(NOT_HERE, why)
}

/// The app's folder that the request names in `views`, where copies to open are written.
///
/// # Errors
///
/// A [`Failure::Request`] where it names none.
pub fn views_of(request: &Json) -> Result<PathBuf, Failure> {
	match request["views"].as_str() {
		Some(views) if !views.is_empty() => Ok(PathBuf::from(views)),
		_ => Err(Failure::Request("no folder for the copy".to_owned())),
	}
}

/// How a device that holds a file is named to the person: by its name, else its program's.
fn holder_name(replica: &Replica) -> String {
	replica
		.device_name
		.clone()
		.or_else(|| replica.name.clone())
		.unwrap_or_else(|| replica.id.to_string())
}

/// The names of some devices, each once, in order.
#[must_use]
pub fn names_of<'a>(replicas: impl Iterator<Item = &'a Replica>) -> Vec<String> {
	let mut names = Vec::new();
	for name in replicas.map(holder_name) {
		if !names.contains(&name) {
			names.push(name);
		}
	}
	names
}

/// Where a file to open is: here, written as a copy at its path, or on other devices.
enum Found {
	/// Written, at the path.
	Here(PathBuf),
	/// Not here: the devices that this one knows hold it, and the records of syncing.
	Elsewhere(Vec<Replica>, Records),
}

/// Fetches the file `id` of the request's `space`, by its ID, or of the personal space,
/// from the devices that hold it, through the program that syncs this device, the app
/// itself unless another does; then writes a read-only copy of it into the request's
/// `views`, the app's folder, as [`Library::view_copy`] does, and answers where, as
/// `{"path": path}`. A file that this device holds is written at once. The file is opened
/// from the start, so the device keeps it for a while, and a later sync brings it, also
/// once this gave up.
///
/// # Errors
///
/// [`NOT_HERE`] where no device that this one knows of holds the file, where those that do
/// were not found on the network, and where those found did not give it;
/// [`Failure::NotAnswered`] where the program that syncs this device did not answer in
/// time; and where the request names no file, space or folder, or the engine fails.
pub fn fetch_file(request: &Json) -> Result<Json, Failure> {
	let views = views_of(request)?;
	let found = with_open(|library| {
		let (space, file) = file_of(library, request)?;
		// Not written, it is recorded as opened, so that the syncs asked for want it.
		match library.view_copy(space, file, &views, wall_millis()) {
			Ok(path) => Ok(Found::Here(path)),
			Err(NodeError::NoCopyHere(_)) => Ok(Found::Elsewhere(
				library.holders_of(space, file)?,
				library.sync_records(UnwrapErr(SysRng))?,
			)),
			Err(error) => Err(error.into()),
		}
	})?;
	let (holders, records) = match found {
		Found::Here(path) => return Ok(json!({"path": path})),
		Found::Elsewhere(holders, _) if holders.is_empty() => {
			return Err(not_here(
				"No device that this device knows of holds the file.",
			));
		}
		Found::Elsewhere(holders, records) => (holders, records),
	};
	syncing::serve()?;
	let asks: Vec<Option<EntityId>> = holders.iter().map(|holder| Some(holder.id)).collect();
	let asked = nibkeep_node::ask_to_sync_each(&records, &asks, &wall_millis, FETCH_WAIT)?;
	with_open(|library| {
		let (space, file) = file_of(library, request)?;
		match library.view_copy(space, file, &views, wall_millis()) {
			Ok(path) => Ok(json!({"path": path})),
			Err(NodeError::NoCopyHere(name)) => {
				let Some(asked) = asked else {
					return Err(Failure::NotAnswered);
				};
				// A sync that failed, as with a device not found, reached none.
				let synced = records.synced_since(asked)?;
				let reached = names_of(holders.iter().filter(|holder| {
					synced
						.get(&holder.id)
						.is_some_and(|record| record.error.is_none())
				}));
				let all = names_of(holders.iter()).join(", ");
				Err(not_here(if reached.is_empty() {
					format!("{name} is on {all}, which this device did not find on the network.")
				} else {
					format!(
						"{} did not give {name}; it may hold it no longer.",
						reached.join(", ")
					)
				}))
			}
			Err(error) => Err(error.into()),
		}
	})
}

/// The space and the file that the request names: in `space`, by its ID, or else the
/// personal space, and in `id`.
fn file_of(library: &Library, request: &Json) -> Result<(SpaceId, EntityId), Failure> {
	let space = spaces::named(library, request)?;
	let file = library.find_entity(space, request["id"].as_str().unwrap_or_default())?;
	Ok((space, file))
}

/// Removes the copies that the app wrote to open, in the request's `views`, as it starts:
/// how many, as `{"removed": count}`.
///
/// # Errors
///
/// A [`Failure::Request`] where the request names no folder.
pub fn clear_opened(request: &Json) -> Result<Json, Failure> {
	Ok(json!({"removed": nibkeep_node::remove_view_copies(&views_of(request)?)}))
}
