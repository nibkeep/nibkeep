//! Syncing with the person's other devices
//! ([technical design](https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#105-the-sync-role)):
//! while the library is unlocked, and on other devices, a thread of the app holds its
//! replica's sync role, or waits for the program that holds it, such as `nib sync --serve`
//! or another app, to let go; whichever holds it syncs for all of them, as changes come and
//! devices appear, and records what it did. Syncing now asks the holder, and reads what it
//! recorded.

use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use getrandom::SysRng;
use getrandom::rand_core::UnwrapErr;
use nibkeep_base::EntityId;
use nibkeep_node::{Background, BackgroundOptions, DEFAULT_PORT, NetworkOptions, NodeError};
use serde_json::{Value as Json, json};

use crate::firewall::Check;
use crate::held::{hold, waiting, with_open};
use crate::{Failure, app, clock, locked};

/// How long syncing now waits for the program that syncs this device: a sync takes a while.
const ASK_WAIT: Duration = Duration::from_mins(2);

/// The thread that holds the sync role, while it runs.
static BACKGROUND: Mutex<Option<Background>> = Mutex::new(None);

/// Starts holding the sync role of the library unlocked, or waiting for it, unless it does
/// already, or has nothing to do, as the library is on no other device and none of its folders
/// has a place on this one: whether it does, and in `peers` how many other replicas the library
/// has, as the role is held for the places alone where there is none.
///
/// # Errors
///
/// [`Failure::Locked`] if the library is locked, and where it does not open.
pub fn serve() -> Result<Json, Failure> {
	// The library first, then the thread, as everywhere.
	let held = hold();
	let Some(closed) = held.as_ref() else {
		return Err(Failure::Locked);
	};
	let mut running = locked(&BACKGROUND);
	let library = waiting(|| closed.open())?;
	let peers = library.peers()?.len();
	if running
		.as_ref()
		.is_some_and(|running| running.directory() == closed.directory() && !running.ended())
	{
		return Ok(json!({"serving": true, "peers": peers}));
	}
	if peers == 0 && !library.has_places()? {
		*running = None;
		return Ok(json!({"serving": false, "peers": 0}));
	}
	drop(library);
	let mut options = BackgroundOptions::new(
		app().name,
		NetworkOptions {
			discovery: true,
			port: Some(DEFAULT_PORT),
			accept: true,
			direct: true,
		},
	);
	// A phone has no Git.
	#[cfg(not(any(target_os = "android", target_os = "ios")))]
	{
		options.git = Some(nibkeep_git::Git::person().into_reader());
	}
	options.thumbnailer = app().thumbnailer.map(|thumbnailer| thumbnailer());
	// Without the secrets, which syncing never needs.
	*running = Some(Background::start(
		closed.without_secrets(),
		options,
		clock(),
		|| UnwrapErr(SysRng),
	));
	// A run in the background lets go of the role, which the thread takes then; after the
	// thread is here, so that a run that starts meanwhile sees it.
	crate::background::stop();
	Ok(json!({"serving": true, "peers": peers}))
}

/// Whether the app holds the sync role here, or waits for it, as while it is on a phone's
/// screen.
#[must_use]
pub fn serving_here() -> bool {
	locked(&BACKGROUND)
		.as_ref()
		.is_some_and(|running| !running.ended())
}

/// Stops holding the sync role, as the library is locked, or the app leaves a phone's
/// screen: the thread lets go once the syncs under way end.
pub fn stop_serving() {
	*locked(&BACKGROUND) = None;
}

/// Lets go of the library whose directory is `directory`, or is in it: it is held unlocked
/// no more, and the thread that syncs it stops, and is waited for, once the syncs under way
/// end, so that nothing of the app's writes into it after.
pub fn let_go_of(directory: &Path) {
	// The library first, then the thread, as everywhere.
	let mut held = hold();
	if held
		.as_ref()
		.is_some_and(|closed| closed.directory().starts_with(directory))
	{
		*held = None;
	}
	let mut running = locked(&BACKGROUND);
	let syncing = if running
		.as_ref()
		.is_some_and(|running| running.directory().starts_with(directory))
	{
		running.take()
	} else {
		None
	};
	drop(running);
	drop(held);
	if let Some(syncing) = syncing {
		syncing.wait();
	}
}

/// Whether the app holds the sync role or waits for it, and why it failed if it did; which
/// program holds it; how many other replicas the library has, as the app syncs only then;
/// and how many changes the library keeps, which grows as changes come, for the app to show
/// it anew.
///
/// # Errors
///
/// [`Failure::Locked`] if the library is locked, and where its records do not read.
pub fn serving() -> Result<Json, Failure> {
	let state = locked(&BACKGROUND)
		.as_ref()
		.map(|running| (!running.ended(), running.state()));
	let (holder, peers, changes) = with_open(|library| {
		let holder = library.sync_records(UnwrapErr(SysRng))?.holder()?;
		Ok((holder, library.peers()?.len(), library.changes_kept()?))
	})?;
	Ok(json!({
		"serving": state.as_ref().is_some_and(|(running, _)| *running),
		"holding": state.as_ref().is_some_and(|(_, state)| state.holding),
		"failed": state.and_then(|(_, state)| state.failed),
		"holder": holder.map(|holder| holder.program),
		"peers": peers,
		"changes": changes,
	}))
}

/// Asks the program that syncs this device to sync now, with the device whose replica the
/// request's `id` names, or with all it finds, and says what each sync did, as it recorded
/// it; and in `firewall`, if it found none of them, what of the firewall may keep them out
/// ([`crate::firewall`]).
///
/// # Errors
///
/// [`Failure::NotAnswered`] if the program did not sync in time; where the library is on no
/// other device, is locked, or its records do not read.
pub fn sync(request: &Json) -> Result<Json, Failure> {
	let replica = match request["id"].as_str() {
		Some(id) => Some(
			id.parse::<EntityId>()
				.map_err(|_| Failure::Request(format!("{id} is not a device's ID")))?,
		),
		None => None,
	};
	let (records, peers) = with_open(|library| {
		let peers = library.peers()?;
		if peers.is_empty() {
			return Err(NodeError::NoOtherReplicas.into());
		}
		Ok((library.sync_records(UnwrapErr(SysRng))?, peers))
	})?;
	// Asked only if the sync finds none of the devices.
	let firewall = Check::start();
	// The app holds the role, or waits for it, from now on, as when a device was added
	// elsewhere since the library was unlocked.
	serve()?;
	let now = clock();
	let Some(asked) = nibkeep_node::ask_to_sync(&records, replica, &now, ASK_WAIT)? else {
		return Err(Failure::NotAnswered);
	};
	let fresh = records.synced_since(asked)?;
	let holder = records.holder()?.map(|holder| holder.program);
	let rows: Vec<Json> = peers
		.iter()
		.filter(|peer| replica.is_none_or(|replica| replica == peer.id))
		.map(|peer| {
			let fresh = fresh.get(&peer.id);
			json!({
				"id": peer.id.to_string(),
				"device": peer.device_name,
				"app": peer.name,
				"found": fresh.is_some(),
				"error": fresh.and_then(|record| record.error.clone()),
				"received": fresh.map_or(0, |record| record.received),
				"sent": fresh.map_or(0, |record| record.sent),
			})
		})
		.collect();
	let firewall = if found_none(&rows) {
		firewall.answer()
	} else {
		json!([])
	};
	Ok(json!({"synced": rows, "holder": holder, "firewall": firewall}))
}

/// Whether a sync whose `rows` [`sync`] answers found none of the devices it looked for,
/// who may be away, or kept out.
fn found_none(rows: &[Json]) -> bool {
	!rows.is_empty() && rows.iter().all(|row| row["found"] == false)
}

#[cfg(test)]
mod tests {
	use serde_json::json;

	use super::found_none;

	#[test]
	fn syncing_found_none_only_when_every_device_was_not_found() {
		let away = json!({"found": false, "error": null});
		let synced = json!({"found": true, "error": null});
		let failed = json!({"found": true, "error": "the sync failed"});
		assert!(found_none(std::slice::from_ref(&away)));
		assert!(found_none(&[away.clone(), away.clone()]));
		assert!(!found_none(&[away.clone(), synced]));
		assert!(!found_none(&[away, failed]));
		assert!(!found_none(&[]));
	}
}
