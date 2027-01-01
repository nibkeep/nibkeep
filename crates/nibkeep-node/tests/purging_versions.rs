//! A purge of some versions of a file loses no other: not one that another device recorded
//! meanwhile, nor where the device that purged is gone before what the others are read from came
//! from it ([files: purging versions]).
//!
//! [files: purging versions]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/files.md#7-purging-versions

use std::collections::{BTreeMap, BTreeSet};
use std::fs;

use nibkeep_base::Hash;
use nibkeep_log::{Change, ChangeId};
use nibkeep_model::Value;
use nibkeep_node::{DAY, Library, NodeError, Syncing};
use nibkeep_std::CONTENT;

use crate::common::devices::{Devices, bytes};
use crate::common::in_process::{pipes, sync_in_memory};
use crate::common::{changes_of, keys_since, own_key};
use crate::packs::edit;
use crate::receiving::Cut;
use crate::versions::File;

/// A NAS and a laptop with a file of this many versions, each read from the first.
fn with_versions(name: &str, versions: usize) -> (Devices, usize, File) {
	let mut devices = Devices::new(name, true);
	let laptop = devices.pair("laptop", None);
	let name = format!("{name}.bin");
	let mut file = File::new(&mut devices, 0, &name, bytes(1, 100_000));
	for version in 1..versions {
		file.insert(&mut devices, format!("line {version}\n").as_bytes());
	}
	devices.sync(0, laptop);
	(devices, laptop, file)
}

/// Which of the connections of a sync with blobs apart come about.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Comes {
	/// That of the changes, then that of the blobs, if any are to move.
	Both,
	/// That of the changes alone.
	Changes,
}

/// Syncs two devices as over the network: the first connects, and the blobs move apart, over
/// another connection, for which each side starts anew. Returns whether blobs were to follow.
fn sync_apart(devices: &mut Devices, a: usize, b: usize, comes: Comes) -> bool {
	let at = devices.tick();
	sync_two_apart(devices.two(a, b), at, comes)
}

/// As [`sync_apart`], of any two libraries.
pub(crate) fn sync_two_apart((a, b): (&mut Library, &mut Library), at: u64, comes: Comes) -> bool {
	let now = move || at;
	let (mut a_end, mut b_end) = pipes(a.endpoint(), b.endpoint());
	let synced = std::thread::scope(|scope| {
		let b = scope.spawn(|| nibkeep_sync::respond(&mut b_end, &mut Syncing::new(b, &now)));
		let synced = nibkeep_sync::initiate_apart(&mut a_end, &mut Syncing::new(a, &now));
		(b.join().expect("it ran")).expect("answers");
		synced.expect("syncs")
	});
	if synced.blobs_follow && comes == Comes::Both {
		let (mut a_end, mut b_end) = pipes(a.endpoint(), b.endpoint());
		std::thread::scope(|scope| {
			let b =
				scope.spawn(|| nibkeep_sync::respond_blobs(&mut b_end, &mut Syncing::new(b, &now)));
			nibkeep_sync::initiate_blobs(&mut a_end, &mut Syncing::new(a, &now), &synced)
				.expect("moves the blobs");
			(b.join().expect("it ran")).expect("answers");
		});
	}
	synced.blobs_follow
}

fn all_but(versions: usize, purged: &[usize]) -> Vec<usize> {
	(0..versions).filter(|at| !purged.contains(at)).collect()
}

/// How many versions the files have that are packed.
const VERSIONS: usize = 40;

/// A NAS and a laptop with a file of [`VERSIONS`], of which many are stored twice.
fn with_edits(name: &str) -> (Devices, usize, File) {
	let mut devices = Devices::new(name, true);
	let laptop = devices.pair("laptop", None);
	let mut file = File::new(&mut devices, 0, &format!("{name}.bin"), bytes(1, 4_500));
	edit(&mut devices, &mut file, VERSIONS);
	devices.sync(0, laptop);
	(devices, laptop, file)
}

/// Loses the sealed blobs that a device got since it held only those of `before`.
fn lose_new(devices: &Devices, device: usize, before: &BTreeSet<Hash>) -> usize {
	let new: Vec<Hash> = devices.sealed(device).difference(before).copied().collect();
	for sealed in &new {
		devices.lose(device, sealed);
	}
	new.len()
}

#[test]
fn the_others_read_on_from_what_the_device_that_purged_made() {
	let (mut devices, laptop, file) = with_versions("purging, made once", 5);
	assert_eq!(file.blobs(&devices, laptop), [1, 0, 0, 0, 0]);
	file.purge(&mut devices, laptop, 0).expect("purges");
	devices.sync(0, laptop);
	for device in [0, laptop] {
		assert_eq!(file.held_on(&devices, device), all_but(5, &[0]));
		assert_eq!(devices.packs_of(device, &file), 1);
		assert_eq!(devices.blobs(device), 2, "a pack, and the newest version");
	}
	assert_eq!(devices.sealed(0), devices.sealed(laptop));
}

#[test]
fn a_device_makes_what_the_others_are_read_from_if_none_comes() {
	let (mut devices, laptop, file) = with_versions("purging, made again", 5);
	let before = devices.sealed(laptop);
	file.purge(&mut devices, laptop, 0).expect("purges");
	// The laptop lost what it made before anyone got it.
	assert_eq!(lose_new(&devices, laptop, &before), 2);
	nibkeep_testkit::assert_empty!(file.held_on(&devices, laptop));
	devices.sync(0, laptop);
	assert_eq!(file.held_on(&devices, 0), all_but(5, &[0]));
	assert_eq!(devices.blobs(0), 2, "a pack, and the newest version");
	devices.sync(0, laptop);
	assert_eq!(file.held_on(&devices, laptop), all_but(5, &[0]));
}

/// Revokes a device's replica on another device.
fn revoke(devices: &mut Devices, on: usize, lost: usize) {
	let lost = own_key(&devices.libraries[lost]).id();
	let lost = (devices.libraries[on].replicas().expect("lists").into_iter())
		.find(|replica| (replica.signing.as_ref()).is_some_and(|key| key.id() == lost))
		.expect("lists it")
		.id;
	let at = devices.tick();
	(devices.libraries[on].revoke(&[lost], at, &mut devices.rng)).expect("revokes");
}

/// How many changes the NAS wrote knowing of a governing change that came since it held
/// `before`, each of them under the key that it writes with now.
fn wrote_with_the_newest_key(devices: &mut Devices, before: &BTreeMap<ChangeId, Change>) -> usize {
	let personal = devices.personal();
	let at = devices.tick();
	let own = own_key(&devices.libraries[0]).id();
	let held = changes_of(&mut devices.libraries[0], personal, at);
	devices.add(0, "one more", b"one more");
	let holds = changes_of(&mut devices.libraries[0], personal, at);
	let newest = (holds.iter().find(|(id, _)| !held.contains_key(*id)))
		.expect("it wrote it")
		.1
		.epoch();
	let wrote = keys_since(before, &held, own);
	assert!(
		wrote.iter().all(|key| *key == newest),
		"{wrote:?}, not {newest}"
	);
	wrote.len()
}

/// What a device writes in place of what a purge takes, it writes as the sync ends, which may
/// have brought the end of another device, too.
#[test]
fn what_a_device_makes_as_a_sync_ends_is_closed_to_whom_that_sync_ended() {
	let (mut devices, laptop, file) = with_versions("purging, and an end", 5);
	let phone = devices.pair("phone", None);
	devices.sync(0, laptop);
	revoke(&mut devices, laptop, phone);
	let before = devices.sealed(laptop);
	file.purge(&mut devices, laptop, 0).expect("purges");
	assert_eq!(lose_new(&devices, laptop, &before), 2);
	let (personal, at) = (devices.personal(), devices.tick());
	let before = changes_of(&mut devices.libraries[0], personal, at);
	devices.sync(0, laptop);
	assert_eq!(
		file.held_on(&devices, 0),
		all_but(5, &[0]),
		"it made a pack"
	);
	assert_ne!(wrote_with_the_newest_key(&mut devices, &before), 0);
}

/// Neither key is safe after two revocations at once, so a device makes one more: in a change
/// that governs the space, before which it gives versions other sources, but none under a key
/// that one of the ended devices holds.
#[test]
fn nothing_is_made_for_a_purge_that_is_set_aside_while_no_key_is_safe() {
	let (mut devices, laptop, file) = with_versions("purging, two ends", 5);
	let [phone, tablet, desktop] = ["phone", "tablet", "desktop"].map(|it| devices.pair(it, None));
	for device in [laptop, phone, tablet, desktop] {
		devices.sync(0, device);
	}
	revoke(&mut devices, laptop, phone);
	file.purge(&mut devices, phone, 0).expect("purges");
	devices.sync(phone, tablet);
	devices.sync(tablet, laptop);
	revoke(&mut devices, 0, desktop);
	let (personal, at) = (devices.personal(), devices.tick());
	let before = changes_of(&mut devices.libraries[0], personal, at);
	// The NAS learns of the purge and of the phone's end at once.
	devices.sync(0, laptop);
	assert_eq!(
		devices.libraries[0].set_aside().expect("lists").len(),
		2,
		"the pack too"
	);
	wrote_with_the_newest_key(&mut devices, &before);
	assert_eq!(file.held_on(&devices, 0), all_but(5, &[]));
}

#[test]
fn a_version_recorded_meanwhile_stays() {
	let (mut devices, laptop, mut file) = with_versions("purging, meanwhile", 3);
	file.purge(&mut devices, laptop, 0).expect("purges");
	file.insert(&mut devices, b"written meanwhile\n");
	assert_eq!(file.blobs(&devices, 0), [1, 0, 0, 0]);
	devices.sync(0, laptop);
	assert_eq!(file.held_on(&devices, 0), all_but(4, &[0]));
	devices.sync(0, laptop);
	for device in [0, laptop] {
		assert_eq!(file.held_on(&devices, device), all_but(4, &[0]));
	}
	assert_eq!(devices.sealed(0), devices.sealed(laptop));
	// Nothing is left to send.
	let at = devices.tick();
	let (nas, other) = devices.two(0, laptop);
	let (synced, _) = sync_in_memory(nas, other, at, (0, laptop));
	for space in synced.expect("syncs").spaces {
		assert_eq!((space.sent.changes, space.received.changes), (0, 0));
	}
}

#[test]
fn versions_purged_together_leave_one_pack() {
	let (mut devices, laptop, file) = with_versions("purging, together", 6);
	let contents: Vec<Value> = [0, 2, 3]
		.map(|version: usize| Value::content(Hash::of(&file.versions[version])))
		.into();
	let (space, at) = (devices.personal(), devices.tick());
	let named = (file.entity, &CONTENT);
	let unknown = [contents[0].clone(), Value::content(Hash::of(b"unknown"))];
	for lacking in [&unknown[..], &[]] {
		let refused =
			devices.libraries[laptop].purge_values(space, named, lacking, at, &mut devices.rng);
		assert!(matches!(refused, Err(NodeError::NoValue(_))));
	}
	let purged = devices.libraries[laptop]
		.purge_values(space, named, &contents, at, &mut devices.rng)
		.expect("purges");
	assert_eq!(purged.contents.len(), 3);
	devices.sync(0, laptop);
	for device in [0, laptop] {
		assert_eq!(file.held_on(&devices, device), all_but(6, &[0, 2, 3]));
		assert_eq!(devices.packs_of(device, &file), 1);
		assert_eq!(devices.blobs(device), 2);
	}
}

#[test]
fn a_purge_that_was_set_aside_takes_no_other_version_once_accepted() {
	let (mut devices, laptop, file) = with_versions("purging, set aside", 5);
	let phone = devices.pair("phone", None);
	devices.sync(0, laptop);
	let replica = (devices.libraries[0].replicas().expect("lists").into_iter())
		.find(|replica| replica.device_name.as_deref() == Some("laptop"))
		.expect("the laptop")
		.id;
	let at = devices.tick();
	devices.libraries[0]
		.revoke(&[replica], at, &mut devices.rng)
		.expect("revokes");
	// Neither the laptop nor the phone, which passes the purge on, knows yet.
	file.purge(&mut devices, laptop, 0).expect("purges");
	devices.sync(laptop, phone);
	devices.sync(phone, 0);
	assert_eq!(file.held_on(&devices, 0), all_but(5, &[]));
	let space = devices.personal();
	let set_aside = devices.libraries[0].set_aside_in(space).expect("lists");
	assert_eq!(set_aside.len(), 2, "the pack too: {set_aside:?}");
	let purge = (set_aside.iter().max_by_key(|aside| aside.operations))
		.expect("the purge states most again")
		.change;
	// The phone took the purge before it learned of the revocation. It gets back what that took,
	// the recipes of the others too, as the pack in their place does not count.
	devices.sync(0, phone);
	assert_eq!(file.held_on(&devices, phone), all_but(5, &[]));
	// The pack that the laptop made stays set aside, so it gives nothing.
	let at = devices.tick();
	let accepted = devices.libraries[0]
		.accept_set_aside_in(space, &[purge], at, &mut devices.rng)
		.expect("accepts");
	assert_eq!(accepted, 1);
	assert_eq!(file.held_on(&devices, 0), all_but(5, &[0]));
	// The phone learns that the purge counts by a change that waits for nothing.
	devices.sync(0, phone);
	assert_eq!(file.held_on(&devices, phone), all_but(5, &[0]));
}

#[test]
fn a_sync_cut_short_takes_no_version() {
	let (mut devices, laptop, file) = with_versions("purging, cut", 5);
	file.purge(&mut devices, laptop, 0).expect("purges");
	let at = devices.tick();
	let (mut held_back, mut budget) = (0, 1);
	loop {
		let (nas, other) = devices.two(0, laptop);
		let (mut nas_end, other_end) = pipes(nas.endpoint(), other.endpoint());
		let mut other_end = Cut {
			pipe: other_end,
			budget,
		};
		let now = move || at;
		let done = std::thread::scope(|scope| {
			let responded = scope.spawn(move || {
				let _ = nibkeep_sync::respond(&mut other_end, &mut Syncing::new(other, &now));
			});
			let done = nibkeep_sync::initiate(&mut nas_end, &mut Syncing::new(nas, &now)).is_ok();
			drop(nas_end);
			responded.join().expect("the laptop ran");
			done
		});
		let held = file.held_on(&devices, 0);
		if held == all_but(5, &[]) {
			held_back += 1;
		} else {
			assert_eq!(held, all_but(5, &[0]), "after {budget} messages");
		}
		if done {
			break;
		}
		budget += 1;
	}
	assert!(held_back > 3, "it was cut before the purge: {held_back}");
	assert_eq!(file.held_on(&devices, 0), all_but(5, &[0]));
	assert_eq!(devices.packs_of(0, &file), 1);
	assert_eq!(devices.blobs(0), 2);
}

#[test]
fn a_pack_made_while_another_device_purged_gives_way_to_one_without_it() {
	let (mut devices, laptop, file) = with_edits("purging, a pack apart");
	let before = devices.sealed(0);
	assert_eq!(devices.pack(0).expect("packs").made.len(), 1);
	let packed = devices.sealed(0);
	let pack = packed.difference(&before).next().expect("it is new");
	file.purge(&mut devices, laptop, 3).expect("purges");
	devices.sync(0, laptop);
	devices.sync(0, laptop);
	assert!(devices.sealed(0).contains(pack));
	let left = all_but(VERSIONS, &[3]);
	assert_eq!(file.held_on(&devices, 0), left);
	// It holds what was purged, so it goes, and the versions into one without that: whichever
	// device's turn it is, the other after a day.
	for _ in 0..2 {
		for device in [0, laptop] {
			devices.tend(device);
			assert_eq!(file.held_on(&devices, device), left);
			devices.sync(0, laptop);
		}
		devices.advance(DAY);
	}
	for device in [0, laptop] {
		devices.remove(device);
		assert_eq!(file.held_on(&devices, device), left);
		assert!(!devices.sealed(device).contains(pack));
	}
	assert_eq!(devices.sealed(0), devices.sealed(laptop));
	let after = devices.sealed(0);
	devices.tend(0);
	assert_eq!(devices.sealed(0), after, "it holds nothing purged");
}

#[test]
fn a_version_that_only_an_unchanged_original_gives_is_sealed_whole() {
	let (mut devices, laptop, file) = with_edits("purging, an original");
	assert_eq!(devices.pack(0).expect("packs").made.len(), 1);
	devices.sync(0, laptop);
	devices.remove(0);
	let before = devices.sealed(laptop);
	file.purge(&mut devices, laptop, 3).expect("purges");
	assert!(lose_new(&devices, laptop, &before) > 0);
	for sealed in devices.sealed(0) {
		devices.lose(0, &sealed);
	}
	let original = devices.original(0, "purging, an original.bin");
	assert_eq!(fs::read(&original).expect("reads"), file.versions[0]);
	devices.sync(0, laptop);
	assert!(file.held_on(&devices, 0).contains(&0));
}

#[test]
fn an_archive_node_that_waits_reads_the_others_and_can_stop_the_purge() {
	let mut devices = Devices::new("purging, waits", true);
	let laptop = devices.pair("laptop", None);
	let mut file = File::new(&mut devices, 0, "waits.bin", bytes(1, 100_000));
	for version in 1..4 {
		file.insert(&mut devices, format!("line {version}\n").as_bytes());
	}
	devices.sync(0, laptop);
	file.purge(&mut devices, laptop, 0).expect("purges");
	devices.sync(0, laptop);
	assert_eq!(file.held_on(&devices, 0), all_but(4, &[0]));
	let waiting = devices.libraries[0].waiting_purges().expect("lists");
	assert_eq!(waiting.len(), 1, "{waiting:?}");
	let at = devices.tick();
	devices.libraries[0]
		.stop_purge(&waiting, at, &mut devices.rng)
		.expect("stops it");
	devices.sync(0, laptop);
	for device in [0, laptop] {
		assert_eq!(file.held_on(&devices, device), all_but(4, &[]));
	}
}

#[test]
fn a_purge_waits_for_the_blobs_that_come_over_another_connection() {
	for connects in ["NAS", "laptop"] {
		let name = format!("purging, blobs apart, {connects}");
		let (mut devices, laptop, file) = with_versions(&name, 5);
		file.purge(&mut devices, laptop, 0).expect("purges");
		let (a, b) = if connects == "NAS" {
			(0, laptop)
		} else {
			(laptop, 0)
		};
		assert!(sync_apart(&mut devices, a, b, Comes::Both));
		for device in [0, laptop] {
			assert_eq!(file.held_on(&devices, device), all_but(5, &[0]));
			assert_eq!(devices.packs_of(device, &file), 1, "{connects} connects");
			assert_eq!(devices.blobs(device), 2, "a pack, and the newest version");
		}
		assert_eq!(devices.sealed(0), devices.sealed(laptop));
		// Nothing is left to move.
		assert!(!sync_apart(&mut devices, a, b, Comes::Both));
	}
}

#[test]
fn a_purge_waits_once_for_blobs_that_never_come() {
	for connects in ["NAS", "laptop"] {
		let name = format!("purging, blobs that never come, {connects}");
		let (mut devices, laptop, file) = with_versions(&name, 5);
		let before = devices.sealed(laptop);
		file.purge(&mut devices, laptop, 0).expect("purges");
		let (a, b) = if connects == "NAS" {
			(0, laptop)
		} else {
			(laptop, 0)
		};
		assert!(sync_apart(&mut devices, a, b, Comes::Changes));
		assert_eq!(file.held_on(&devices, 0), all_but(5, &[]), "it waits");
		// The laptop lost what it made, and more comes from it.
		lose_new(&devices, laptop, &before);
		File::new(
			&mut devices,
			laptop,
			&format!("{name}.txt"),
			bytes(2, 3_000),
		);
		assert!(sync_apart(&mut devices, a, b, Comes::Changes));
		assert_eq!(file.held_on(&devices, 0), all_but(5, &[0]));
		assert_eq!(devices.blobs(0), 2, "a pack, and the newest version");
		sync_apart(&mut devices, a, b, Comes::Both);
		assert_eq!(file.held_on(&devices, laptop), all_but(5, &[0]));
	}
}
