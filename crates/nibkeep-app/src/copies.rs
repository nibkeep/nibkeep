//! The copies of a space's files: how they meet the space's storage policies, the disks that
//! hold them, the files as a table ordered by any column, the copies of one file, and the
//! files pinned to each of the person's devices, which it keeps whatever their size
//! ([technical design](https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#96-where-the-copies-are)).
//!
//! The table's pages and orders are of one check of the space, kept until the next, or until
//! the library goes, locked or replaced by another ([`forget`]).

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use getrandom::SysRng;
use getrandom::rand_core::UnwrapErr;
use nibkeep_base::{EntityId, SpaceId};
use nibkeep_node::{
	CheckedFile, CopyHeld, Dating, Disk, FileCopy, Lacks, Library, Needs, NodeError, PolicyCheck,
};
use serde_json::{Value as Json, json};

use crate::devices::{device_arg, devices_of};
use crate::{Failure, locked, offset_minutes, spaces, wall_millis};

/// How many files a page of the table lists, unless the request says.
const FILES_SHOWN: usize = 100;

/// A file of the table: how its copies meet its policy, with its name, its place in the
/// order of names, the policy's name, and how many disks the policy asks for.
struct FileRow {
	checked: CheckedFile,
	name: Option<String>,
	by_name: usize,
	policy: Option<String>,
	needs: u32,
}

/// The files of a space as its last check found them, kept so that the table's pages and
/// orders are of the same check, without checking the space again for each.
static FILES: Mutex<Option<(SpaceId, Arc<Vec<FileRow>>)>> = Mutex::new(None);

/// Forgets the check kept for the table, as the library goes, locked or replaced by
/// another.
pub fn forget() {
	*locked(&FILES) = None;
}

/// What a policy asks of a file's copies: how many `copies`, how many of them `away` from
/// home and `archived` on an archive node, and how the copies are `kept`.
fn needs_json(needs: &Needs) -> Json {
	json!({
		"copies": needs.copies,
		"away": needs.away,
		"archived": needs.archived,
		"kept": needs.kept.as_str(),
	})
}

/// What a file's copies lack, as words: `copies`, `away`, `archived`.
fn lacks_json(lacks: Lacks) -> Json {
	let mut words = Vec::new();
	if lacks.copies {
		words.push("copies");
	}
	if lacks.away {
		words.push("away");
	}
	if lacks.archived {
		words.push("archived");
	}
	json!(words)
}

/// A disk that holds copies: its `id`, whether this device is on it, as `here`; the
/// `devices` whose replicas are on it, each once, another member's as "Device (Member)";
/// the IDs of those replicas that this one knows, as `replicas`, which tell the person's
/// devices on it; the `backups` on it, by name; the `mailboxes` on it, each by its relay's
/// `host` and, of another person's, that `member`; whether it is an `archive` node's and kept
/// `away` from home; when the latest account of a replica on it was `issued`, in
/// milliseconds since 1970; and how many copies its checks found `damaged` in the last 4
/// weeks, and how many of those are damaged still, as `unrepaired`.
fn disk_json(disk: &Disk) -> Json {
	let mut devices: Vec<String> = Vec::new();
	for replica in &disk.replicas {
		let device = replica
			.device
			.clone()
			.unwrap_or_else(|| "A device".to_owned());
		let device = match &replica.member {
			Some(member) => format!("{device} ({member})"),
			None => device,
		};
		if !devices.contains(&device) {
			devices.push(device);
		}
	}
	let backups: Vec<String> = disk
		.backups
		.iter()
		.map(|backup| backup.name.clone().unwrap_or_else(|| "A backup".to_owned()))
		.collect();
	let replicas: Vec<String> = disk
		.replicas
		.iter()
		.filter_map(|replica| replica.replica.map(|id| id.to_string()))
		.collect();
	json!({
		"id": disk.id.to_string(),
		"here": disk.here,
		"devices": devices,
		"replicas": replicas,
		"backups": backups,
		"mailboxes": disk.mailboxes.iter().map(|mailbox| json!({
			"host": mailbox.host,
			"member": mailbox.member,
		})).collect::<Vec<_>>(),
		"archive": disk.archive,
		"away": disk.away,
		"issued": disk.issued,
		"damaged": disk.damaged,
		"unrepaired": disk.unrepaired,
	})
}

/// A copy of a file: its disk, as [`disk_json`] says, how the disk holds it, `sealed` in a
/// store or `in_place` as a plain copy, as `held`, when it was last `checked`, in
/// milliseconds since 1970, and whether it `counts`.
fn copy_json(copy: &FileCopy) -> Json {
	let (held, checked) = match copy.held {
		CopyHeld::Sealed { checked } => ("sealed", checked),
		CopyHeld::InPlace { checked } => ("in_place", checked),
	};
	let mut shown = disk_json(&copy.disk);
	shown["held"] = json!(held);
	shown["checked"] = json!(checked);
	shown["counts"] = json!(copy.counts);
	shown
}

/// How the files of the space that the request names in `space`, by its ID, or of the
/// personal space, are held, as of now. For each policy, as `policies`: its `name`, what it
/// asks, as `needs`, how many `files` it has, how many of them are `short` of copies, and
/// of those how many have `few_copies`, `few_away` and `few_archived`, how many have copies
/// that do not count as they were not checked, as `unchecked`, and how many this device
/// holds no copy of, as `none_here`. The `disks` that hold copies, this device's first. And
/// how the space's `changes` are held: what they ask, as `needs`, how many `disks` hold
/// every change that this device holds, how many of those are `away` and `archived`, how
/// many changes this device's disk alone holds, as `here_alone`, and whether there may be
/// more of those than counted, as `here_alone_more`.
///
/// The files are kept for [`copied_files`] to list.
///
/// # Errors
///
/// Where the request names a space that this device does not hold, or the space does not
/// read.
pub fn space_copies(library: &Library, request: &Json) -> Result<Json, Failure> {
	let space = spaces::named(library, request)?;
	let check = library.check_policies(space, wall_millis())?;
	let policies: Vec<Json> = check
		.policies
		.iter()
		.map(|count| {
			json!({
				"name": count.name,
				"needs": needs_json(&count.needs),
				"files": count.files,
				"short": count.short,
				"few_copies": count.few_copies,
				"few_away": count.few_away,
				"few_archived": count.few_archived,
				"unchecked": count.unchecked,
				"none_here": count.none_here.len(),
			})
		})
		.collect();
	let rows = file_rows(library, space, &check)?;
	*locked(&FILES) = Some((space, Arc::new(rows)));
	let changes = &check.changes;
	Ok(json!({
		"policies": policies,
		"disks": check.disks.iter().map(disk_json).collect::<Vec<_>>(),
		"changes": {
			"needs": needs_json(&changes.needs),
			"disks": changes.disks,
			"away": changes.away,
			"archived": changes.archived,
			"here_alone": changes.here_alone,
			"here_alone_more": changes.here_alone_more,
		},
	}))
}

/// The files of the check, each with its name and its policy's name.
fn file_rows(
	library: &Library,
	space: SpaceId,
	check: &PolicyCheck,
) -> Result<Vec<FileRow>, Failure> {
	let policies: BTreeMap<Option<EntityId>, (&Option<String>, u32)> = check
		.policies
		.iter()
		.map(|count| (count.policy, (&count.name, count.needs.copies)))
		.collect();
	// The files in the order of their names, which also names them.
	let named: HashMap<EntityId, (usize, Option<String>)> = library
		.entities(space, Some(&nibkeep_std::FILE))?
		.into_iter()
		.enumerate()
		.map(|(at, listed)| (listed.id, (at, listed.name)))
		.collect();
	Ok(check
		.files
		.iter()
		.map(|checked| {
			let (by_name, name) = named
				.get(&checked.file)
				.cloned()
				.unwrap_or((usize::MAX, None));
			let (policy, needs) = policies
				.get(&checked.policy)
				.map_or((None, Needs::FALLBACK.copies), |(name, needs)| {
					((*name).clone(), *needs)
				});
			FileRow {
				checked: checked.clone(),
				name,
				by_name,
				policy,
				needs,
			}
		})
		.collect())
}

/// What a file's copies lack, in the order of how much: by how many of the policy's
/// demands they fail, then whether a copy does not count as it was not checked.
fn lacking(row: &FileRow) -> (usize, bool) {
	let lacks = row.checked.lacks;
	(
		usize::from(lacks.copies) + usize::from(lacks.away) + usize::from(lacks.archived),
		row.checked.unchecked,
	)
}

/// A count in a request, or `default`.
fn as_count(value: &Json, default: usize) -> usize {
	value
		.as_u64()
		.and_then(|count| usize::try_from(count).ok())
		.unwrap_or(default)
}

/// The start of an entity's ID, which finds it, for an entity without a name.
fn short(id: EntityId) -> String {
	id.to_string().chars().take(8).collect()
}

/// The files of the space that the request names in `space`, by its ID, or of the personal
/// space, as a table: ordered by the request's `sort`, `name`, `size`, `policy`, `copies` or
/// `lacks`, by name otherwise, `descending` if it says, and those alike by name, with the
/// files without a size or a policy last when ordered by it; a page of them, from `offset`,
/// `limit` of them, 100 unless it says, as `files`; and how many there are, as `total`.
/// Each has its `id`, `name`, `size`, `policy`, how many disks hold copies of it that
/// count, as `copies`, and how many its policy asks for, as `needs`, what they lack, as
/// `lacks`, and whether a copy does not count as it was not checked, as `unchecked`.
///
/// They are of the last check of [`space_copies`], or of one made now where none of the
/// space is kept.
///
/// # Errors
///
/// Where the request names a space that this device does not hold, or the space does not
/// read.
pub fn copied_files(library: &Library, request: &Json) -> Result<Json, Failure> {
	let space = spaces::named(library, request)?;
	let kept = locked(&FILES)
		.as_ref()
		.filter(|(checked, _)| *checked == space)
		.map(|(_, rows)| Arc::clone(rows));
	let rows = if let Some(rows) = kept {
		rows
	} else {
		let check = library.check_policies(space, wall_millis())?;
		let rows = Arc::new(file_rows(library, space, &check)?);
		*locked(&FILES) = Some((space, Arc::clone(&rows)));
		rows
	};
	let descending = request["descending"].as_bool() == Some(true);
	let sort = request["sort"].as_str();
	let compare: fn(&FileRow, &FileRow) -> Ordering = match sort {
		Some("size") => |a, b| a.checked.size.cmp(&b.checked.size),
		Some("policy") => |a, b| {
			let key = |row: &FileRow| row.policy.as_ref().map(|name| name.to_lowercase());
			key(a).cmp(&key(b))
		},
		Some("copies") => |a, b| a.checked.disks.cmp(&b.checked.disks),
		Some("lacks") => |a, b| lacking(a).cmp(&lacking(b)),
		_ => |a, b| a.by_name.cmp(&b.by_name),
	};
	// Files without a size or a policy come last when ordered by it, whichever way.
	let missing = |row: &FileRow| match sort {
		Some("size") => row.checked.size.is_none(),
		Some("policy") => row.policy.is_none(),
		_ => false,
	};
	let mut order: Vec<&FileRow> = rows.iter().collect();
	order.sort_by(|a, b| {
		let first = compare(a, b);
		missing(a)
			.cmp(&missing(b))
			.then(if descending { first.reverse() } else { first })
			.then_with(|| a.by_name.cmp(&b.by_name))
	});
	let offset = as_count(&request["offset"], 0).min(order.len());
	let limit = as_count(&request["limit"], FILES_SHOWN);
	let page: Vec<Json> = order
		.iter()
		.skip(offset)
		.take(limit)
		.map(|row| {
			let id = row.checked.file;
			json!({
				"id": id.to_string(),
				"name": row.name.clone().unwrap_or_else(|| short(id)),
				"size": row.checked.size,
				"policy": row.policy,
				"copies": row.checked.disks,
				"needs": row.needs,
				"lacks": lacks_json(row.checked.lacks),
				"unchecked": row.checked.unchecked,
			})
		})
		.collect();
	Ok(json!({"total": order.len(), "files": page}))
}

/// Today, as the person sees it, with the device's offset from UTC, or UTC's if the offset
/// is out of range.
///
/// # Panics
///
/// Never after 1970.
fn today() -> Dating {
	Dating::today(wall_millis(), offset_minutes())
		.or_else(|| Dating::today(wall_millis(), 0))
		.expect("a day after 1970")
}

/// The copies of the file `id` of the space that the request names in `space`, by its ID,
/// or of the personal space, as `file`, which is null for what is no file. Else whether
/// this device holds a copy, as `here`; the `copies`, each its disk, as [`space_copies`]
/// says, with how the disk holds it, `sealed` in a store or `in_place` as a plain copy, as
/// `held`, when it was last `checked`, in milliseconds since 1970, and whether it
/// `counts`; the name of the `policy` chosen for it, what that asks, as `needs`, and what
/// the copies lack of it, as `lacks`; and whether it is pinned to each of the person's
/// devices, as `pins`, each `{device, name, this, pinned}`.
///
/// # Errors
///
/// Where the request names a space that this device does not hold, or no entity of it, or
/// the space does not read.
pub fn file_copies(library: &Library, request: &Json) -> Result<Json, Failure> {
	let space = spaces::named(library, request)?;
	let file = library.find_entity(space, request["id"].as_str().unwrap_or_default())?;
	if !library
		.entity(space, file, today().day)?
		.is_some_and(|view| view.types.contains(&nibkeep_std::FILE))
	{
		return Ok(json!({"file": null}));
	}
	let copies = library.copies_of(space, file, wall_millis())?;
	let choice = library.policy_of(space, file)?;
	let policy = match choice.policy {
		Some(policy) => library.name(space, policy)?,
		None => None,
	};
	Ok(json!({"file": {
		"here": copies.iter().any(|copy| copy.disk.here),
		"copies": copies.iter().map(copy_json).collect::<Vec<_>>(),
		"policy": policy,
		"needs": needs_json(&choice.needs),
		"lacks": lacks_json(choice.needs.lacks_of(&copies)),
		"pins": pins_json(library, file)?,
	}}))
}

/// Whether a file is pinned to each of the person's devices.
fn pins_json(library: &Library, file: EntityId) -> Result<Json, Failure> {
	let mut pins = Vec::new();
	for device in devices_of(library)? {
		pins.push(json!({
			"device": device.id.to_string(),
			"name": device.name,
			"this": device.this,
			"pinned": library.pinned_files(device.id)?.contains(&file),
		}));
	}
	Ok(Json::Array(pins))
}

/// Pins the files that the request names, in `ids`, a list, or the one in `id`, of the
/// space that it names in `space`, by its ID, or of the personal space, to the device that
/// it names in `device`, by its ID, or this device: the device keeps a pinned file whatever
/// its size, from its next sync. Unpins them where `pinned` is false.
///
/// # Errors
///
/// Where the request names no file, a space that this device does not hold, or no device
/// of the person's; where a file is none, or the device does not hold the space, as
/// [`Library::pin_file`] says, which pins none of them; or the change does not save.
pub fn pin_file(library: &mut Library, request: &Json) -> Result<Json, Failure> {
	let space = spaces::named(library, request)?;
	let named: Vec<&str> = match request.get("ids") {
		Some(Json::Array(ids)) => ids
			.iter()
			.map(Json::as_str)
			.collect::<Option<_>>()
			.ok_or_else(|| Failure::Request("ids is a list of files' IDs".to_owned()))?,
		Some(_) => return Err(Failure::Request("ids is a list of files' IDs".to_owned())),
		None => request["id"].as_str().into_iter().collect(),
	};
	if named.is_empty() {
		return Err(Failure::Request("no file to pin".to_owned()));
	}
	let files = named
		.iter()
		.map(|id| library.find_entity(space, id))
		.collect::<Result<Vec<_>, _>>()?;
	let device = match request.get("device") {
		None | Some(Json::Null) => library.user_and_device()?.1.id,
		Some(_) => device_arg(request, "device")?,
	};
	let pinned = request["pinned"].as_bool().unwrap_or(true);
	// Every one a file, before any is pinned.
	let day = today().day;
	for file in &files {
		if pinned
			&& !library
				.entity(space, *file, day)?
				.is_some_and(|view| view.types.contains(&nibkeep_std::FILE) && !view.deleted)
		{
			return Err(NodeError::NotAFile(file.to_string()).into());
		}
	}
	for file in files {
		library.pin_file(
			(space, file),
			device,
			pinned,
			wall_millis(),
			&mut UnwrapErr(SysRng),
		)?;
	}
	Ok(json!({}))
}
