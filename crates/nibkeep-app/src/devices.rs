//! The person's devices that hold the library: how each is marked, as an everyday device or
//! an archive node, kept at home or away, and how many bytes of files it keeps
//! ([technical design](https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#96-where-the-copies-are));
//! the programs on it that hold the library; and what this device's records of syncing say
//! of it.

use std::collections::BTreeMap;

use getrandom::SysRng;
use getrandom::rand_core::UnwrapErr;
use nibkeep_base::EntityId;
use nibkeep_node::{DeviceMarks, DeviceRole, Library, ReplicaRecord};
use serde_json::{Value as Json, json};

use crate::{Failure, wall_millis};

/// One of the person's devices that hold the library.
pub struct Device {
	/// Its ID.
	pub id: EntityId,
	/// Its name, if it has one.
	pub name: Option<String>,
	/// Whether it is this device.
	pub this: bool,
	/// How the person marked it.
	pub marks: DeviceMarks,
	/// The programs on it that hold the library, by name, each once.
	pub apps: Vec<String>,
	/// Their replicas.
	pub replicas: Vec<EntityId>,
}

/// The person's devices that hold the library, this one first, then by name, unnamed ones
/// last: those of their replicas that are neither revoked, deleted nor an AI agent's.
///
/// # Errors
///
/// Where the personal space does not read.
pub fn devices_of(library: &Library) -> Result<Vec<Device>, Failure> {
	let mut devices: Vec<Device> = Vec::new();
	for replica in library.replicas()? {
		let Some(id) = replica.device else {
			continue;
		};
		if replica.revoked || replica.deleted || replica.ai_agent {
			continue;
		}
		let app = replica.name.clone().unwrap_or_else(|| "nib".to_owned());
		if let Some(known) = devices.iter_mut().find(|device| device.id == id) {
			known.this |= replica.this;
			known.replicas.push(replica.id);
			if !known.apps.contains(&app) {
				known.apps.push(app);
			}
		} else {
			devices.push(Device {
				id,
				name: replica.device_name.clone(),
				this: replica.this,
				marks: replica.marks,
				apps: vec![app],
				replicas: vec![replica.id],
			});
		}
	}
	devices.sort_by(|a, b| {
		let key = |device: &Device| {
			(
				!device.this,
				device.name.is_none(),
				device.name.clone(),
				device.id,
			)
		};
		key(a).cmp(&key(b))
	});
	Ok(devices)
}

/// The person's devices that hold the library, as `devices`, this one first, then by name.
/// Each has its `id`, `name` and whether it is `this` device; its `role`, `everyday` or
/// `archive`, and whether it is kept `away` from home; how many bytes of files it `keeps`
/// as an everyday device, if the person set it, and `keeps_now`: for this device, what it
/// keeps now, which without a size set is the default, and for another, what was set, if
/// anything; the programs on it that hold the library, as `apps`, and their `replicas`,
/// which the disks that hold copies name.
///
/// For another device, what this device's records of syncing say of any of its replicas:
/// when it last synced with one, or tried to, as `synced`, in milliseconds since 1970, and
/// why that try failed, as `error`; when one was last seen on the network, as `seen`; and
/// whether one is on it now, as `present`. Where the records do not read, `unreadable` is
/// true and the rest says nothing: when a device synced is something to show, never a
/// reason to fail. For this device, they say nothing.
///
/// # Errors
///
/// Where the personal space does not read.
pub fn devices(library: &Library) -> Result<Json, Failure> {
	let records: Option<BTreeMap<EntityId, ReplicaRecord>> = library
		.sync_records(UnwrapErr(SysRng))
		.and_then(|records| records.replicas())
		.ok();
	let mut rows = Vec::new();
	for device in devices_of(library)? {
		let keeps_now = if device.this {
			Some(library.keeps_up_to()?)
		} else {
			device.marks.keeps
		};
		let held: Vec<&ReplicaRecord> = if device.this {
			Vec::new()
		} else {
			records
				.iter()
				.flat_map(|records| device.replicas.iter().filter_map(|id| records.get(id)))
				.collect()
		};
		let latest = held
			.iter()
			.filter(|record| record.synced.is_some())
			.max_by_key(|record| record.synced);
		rows.push(json!({
			"id": device.id.to_string(),
			"name": device.name,
			"this": device.this,
			"role": device.marks.role.as_str(),
			"away": device.marks.away,
			"keeps": device.marks.keeps,
			"keeps_now": keeps_now,
			"apps": device.apps,
			"replicas": device.replicas.iter().map(ToString::to_string).collect::<Vec<_>>(),
			"synced": latest.and_then(|record| record.synced),
			"error": latest.and_then(|record| record.error.clone()),
			"seen": held.iter().filter_map(|record| record.seen).max(),
			"present": held.iter().any(|record| record.present),
			"unreadable": !device.this && records.is_none(),
		}));
	}
	Ok(json!({"devices": rows}))
}

/// The device that the request names by its ID in `name`.
///
/// # Errors
///
/// A [`Failure::Request`] where it names none.
pub fn device_arg(request: &Json, name: &str) -> Result<EntityId, Failure> {
	let id = request[name].as_str().unwrap_or_default();
	id.parse()
		.map_err(|_| Failure::Request(format!("{id} is not a device's ID")))
}

/// Marks the one of the person's devices that the request's `id` names with what the
/// request gives of `role`, `everyday` or `archive`, `away`, true or false, and `keeps`, a
/// number of bytes, or null for the default: what it leaves out stays.
///
/// # Errors
///
/// Where the request names no device or gives a mark that is none, the device is none of
/// the person's, or the change does not save.
pub fn mark_device(library: &mut Library, request: &Json) -> Result<Json, Failure> {
	let device = device_arg(request, "id")?;
	let mut marks = library.device_marks(device)?;
	if let Some(role) = request.get("role") {
		marks.role = role
			.as_str()
			.and_then(DeviceRole::from_name)
			.ok_or_else(|| Failure::Request(format!("{role} is no role of a device")))?;
	}
	if let Some(away) = request.get("away") {
		marks.away = away
			.as_bool()
			.ok_or_else(|| Failure::Request("away is true or false".to_owned()))?;
	}
	match request.get("keeps") {
		None => {}
		Some(Json::Null) => marks.keeps = None,
		Some(keeps) => {
			marks.keeps = Some(
				keeps
					.as_u64()
					.ok_or_else(|| Failure::Request(format!("{keeps} is no size in bytes")))?,
			);
		}
	}
	library.set_device_marks(device, marks, wall_millis(), &mut UnwrapErr(SysRng))?;
	Ok(json!({}))
}
