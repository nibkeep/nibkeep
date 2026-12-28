//! Versions of files that clash, settled apart on several devices: each becomes a file, and
//! nothing is asked ([specification: files and folders]).
//!
//! [specification: files and folders]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/files.md#4-versions

use std::collections::BTreeMap;
use std::fs;

use nibkeep_base::Hash;
use nibkeep_model::{Operation, Value, fields};
use nibkeep_node::{Library, MemberRole, PairingCode, SettledClash, Unlocker};
use nibkeep_std::CONTENT;
use nibkeep_testkit::{TestRng, assert_empty};

use crate::common::copies::{DESK, Devices, LAPTOP, THIRD, new_folder, scratch, write_at};
use crate::common::{self, now};

const NAMES: [&str; 3] = ["laptop", "desk", "third"];

fn settle(devices: &mut Devices, device: usize) -> Vec<SettledClash> {
	let at = devices.tick();
	let library = &mut devices.libraries[device];
	let personal = library.personal_space();
	library
		.settle_apart(personal, devices.folder, at, &mut devices.rng)
		.expect("settles")
}

/// Two devices, or more, that each wrote one file apart, and know of it.
fn clashing(name: &str, count: usize, path: &str) -> Devices {
	let mut devices = Devices::new(name, count, &[(path, b"as it was\n")]);
	for device in 0..count {
		devices.edit(device, path, said_by(device).as_bytes());
	}
	devices.sync_all();
	devices
}

fn said_by(device: usize) -> String {
	format!("as the {} has it\n", NAMES[device])
}

/// The files of a device's copy, with what they hold.
fn held(devices: &Devices, device: usize) -> BTreeMap<String, String> {
	(devices.files(device).into_iter())
		.map(|name| {
			let text = devices.read(device, &name);
			(name, text)
		})
		.collect()
}

#[test]
fn two_devices_that_settle_at_once_make_one_file_of_each_version() {
	let mut devices = clashing("settled at once", 2, "notes.md");
	let settled = settle(&mut devices, LAPTOP);
	assert_eq!(settle(&mut devices, DESK), settled);
	let [clash] = settled.as_slice() else {
		panic!("one clash, not {settled:?}");
	};
	assert_eq!(clash.path, "notes.md");
	assert_eq!(clash.beside.len(), 1);
	devices.sync_all();
	for device in [LAPTOP, DESK] {
		assert_empty!(settle(&mut devices, device));
		assert_empty!(devices.update(device).conflicts);
		devices.assert_clean(device);
		assert_empty!(devices.listed(device));
	}
	let files = held(&devices, LAPTOP);
	assert_eq!(files, held(&devices, DESK));
	assert_eq!(files.len(), 2);
	// The file beside is named after the device whose version it holds, and the first version
	// stayed the file's.
	let beside = &clash.beside[0].1;
	let other = NAMES.iter().position(|name| {
		let named = format!("notes (edited on {name}).md");
		*beside == named
	});
	let other = other.expect("a device's name");
	assert_eq!(files[beside], said_by(other));
	assert_eq!(files["notes.md"], said_by(1 - other));
	// Both have one of each: what the two wrote is the same.
	let library = &devices.libraries[LAPTOP];
	let made = clash.beside[0].0;
	assert_eq!(devices.entity(DESK, beside), made);
	for field in [&fields::NAME, &CONTENT] {
		assert_eq!(common::values(library, made, field).len(), 1);
	}
}

#[test]
fn a_file_from_before_has_no_size_apart_once_it_is_settled() {
	let mut devices = clashing("settled from before", 2, "notes.md");
	let file = devices.entity(LAPTOP, "notes.md");
	let at = devices.tick();
	let laptop = &mut devices.libraries[LAPTOP];
	let personal = laptop.personal_space();
	let size = nibkeep_node::Edit::Set(nibkeep_std::SIZE, vec![Value::Integer(99)]);
	laptop
		.edit_entity(
			personal,
			file,
			vec![size],
			&common::today(),
			at,
			&mut devices.rng,
		)
		.expect("says a size");
	let settled = settle(&mut devices, LAPTOP);
	let laptop = &devices.libraries[LAPTOP];
	for file in [file, settled[0].beside[0].0] {
		assert_empty!(common::values(laptop, file, &nibkeep_std::SIZE));
	}
}

#[test]
fn versions_that_merge_are_not_settled_apart() {
	let mut devices = Devices::new("settled merging", 2, &[("notes.md", b"one\n\ntwo\n")]);
	devices.edit(LAPTOP, "notes.md", b"one, here\n\ntwo\n");
	devices.edit(DESK, "notes.md", b"one\n\ntwo, there\n");
	devices.sync_all();
	assert_empty!(settle(&mut devices, LAPTOP));
	devices.update(LAPTOP);
	assert_eq!(
		devices.read(LAPTOP, "notes.md"),
		"one, here\n\ntwo, there\n"
	);
}

#[test]
fn every_version_of_three_becomes_a_file_in_the_folder_of_the_first() {
	let mut devices = clashing("settled of three", 3, "letters/plan.txt");
	let settled = settle(&mut devices, THIRD);
	assert_eq!(settled.len(), 1);
	assert_eq!(settled[0].beside.len(), 2);
	devices.sync_all();
	for device in [LAPTOP, DESK, THIRD] {
		assert_empty!(devices.update(device).conflicts);
		devices.assert_clean(device);
		let letters = devices.roots[device].join("letters");
		let mut said: Vec<String> = (common::files(&letters).into_values())
			.map(|bytes| String::from_utf8(bytes).expect("text"))
			.collect();
		said.sort();
		assert_eq!(said, [said_by(DESK), said_by(LAPTOP), said_by(THIRD)]);
	}
}

#[test]
fn an_edit_made_while_another_device_settles_is_lost_nowhere() {
	let mut devices = clashing("settled meanwhile", 2, "notes.md");
	settle(&mut devices, LAPTOP);
	// The desk, which had not heard of it, goes on with its own version.
	devices
		.resolve(DESK, "notes.md", nibkeep_node::Resolution::Mine)
		.ok();
	devices.update(DESK);
	devices.write(DESK, "notes.md", b"the desk went on\n");
	devices
		.resolve(
			DESK,
			"notes.md",
			nibkeep_node::Resolution::Copy { force: false },
		)
		.expect("settles");
	devices.commit(DESK);
	devices.sync_all();
	assert_eq!(
		settle(&mut devices, LAPTOP),
		settle(&mut devices, DESK),
		"what the desk went on with clashes with what the laptop kept"
	);
	devices.sync_all();
	let went_on = "the desk went on\n".to_owned();
	for device in [LAPTOP, DESK] {
		assert_empty!(settle(&mut devices, device));
		let library = &devices.libraries[device];
		let personal = library.personal_space();
		let entries = library.folder_entries(personal, devices.folder);
		let mut held = BTreeMap::new();
		for entry in entries.expect("lists") {
			let contents = common::values(library, entry.entity, &CONTENT);
			held.insert(contents[0].as_content(), entry.path);
			assert_eq!(contents.len(), 1);
		}
		for (said, by) in [
			(&went_on, DESK),
			(&said_by(LAPTOP), LAPTOP),
			(&said_by(DESK), DESK),
		] {
			let path = held.get(&Some(Hash::of(said.as_bytes())));
			let path = path.unwrap_or_else(|| panic!("{said:?} is in no file: {held:?}"));
			// A version that was stated again is still of the device that made it.
			let beside = format!("notes (edited on {}).md", NAMES[by]);
			assert!(*path == "notes.md" || *path == beside, "{said:?} at {path}");
		}
	}
}

/// The operations that state again what the closed library in a device's directory holds of
/// an entity, statement by statement.
fn stated(devices: &Devices, device: usize, entity: nibkeep_base::EntityId) -> Vec<Operation> {
	let personal = devices.libraries[device].personal_space();
	let unlocker = Unlocker::Passphrase("correct horse");
	let directory = &devices.directories[device];
	let (replica, keys) = common::replica_keys(directory, &unlocker, personal);
	let log = nibkeep_store::log_path(&common::replica_folder(directory), personal);
	let stored =
		nibkeep_store::StoredLog::open(&log, personal, &keys, &replica.storage, 600_000, [])
			.expect("opens the log");
	let state = stored.log().state();
	let mut operations = Vec::new();
	for field in [
		fields::TYPE,
		fields::NAME,
		nibkeep_std::PARENT_FOLDER,
		nibkeep_std::MEDIA_TYPE,
		CONTENT,
	] {
		for statement in state.current(entity, &field).expect("reads") {
			operations.push(Operation::assert(statement.into_owned()));
		}
	}
	operations
}

#[test]
fn a_file_beside_that_came_without_the_file_s_own_change_is_not_written_twice() {
	let mut devices = clashing("settled, cut short", 2, "notes.md");
	let settled = settle(&mut devices, LAPTOP);
	let (made, path) = settled[0].beside[0].clone();
	let operations = stated(&devices, LAPTOP, made);
	// Its type, name, home and content.
	assert_eq!(operations.len(), 4, "{operations:?}");
	// The desk has the other file, as after a sync cut short before the file's own change.
	let personal = devices.libraries[DESK].personal_space();
	let desk = devices.libraries.remove(DESK);
	drop(desk);
	let unlocker = Unlocker::Passphrase(common::in_process::PASSPHRASE);
	let at = devices.tick();
	common::forge(
		&devices.directories[DESK],
		&unlocker,
		(personal, operations.clone()),
		(None, at),
		&mut devices.rng,
	);
	let desk = Library::open(&devices.directories[DESK], &unlocker).expect("opens");
	devices.libraries.push(desk);
	assert_eq!(devices.entity(DESK, &path), made);
	assert_eq!(settle(&mut devices, DESK), settled);
	devices.sync_all();
	assert_eq!(stated(&devices, LAPTOP, made).len(), operations.len());
	for device in [LAPTOP, DESK] {
		assert_empty!(devices.update(device).conflicts);
		devices.assert_clean(device);
		assert_eq!(devices.files(device).len(), 2);
	}
}

#[test]
fn a_secret_file_is_settled_only_while_the_secrets_are_open() {
	let name = "settled secret";
	let mut devices = Devices::with_secrets(name, 2, &[(".nibsecret", b"*.env\n")]);
	devices.edit(LAPTOP, "a.env", b"as it was");
	devices.sync_all();
	devices.update(DESK);
	devices.edit(LAPTOP, "a.env", said_by(LAPTOP).as_bytes());
	devices.edit(DESK, "a.env", said_by(DESK).as_bytes());
	devices.sync_all();
	devices.reopen(LAPTOP);
	assert_empty!(settle(&mut devices, LAPTOP));
	let settled = settle(&mut devices, DESK);
	assert_eq!(settled.len(), 1);
	let (made, _) = settled[0].beside[0];
	let desk = &devices.libraries[DESK];
	let types = common::values(desk, made, &nibkeep_std::SECRET_CONTENT);
	assert_eq!(types.len(), 1);
	assert_empty!(common::values(desk, made, &CONTENT));
	// Its size is said apart, for a device whose secrets are locked.
	for (file, path) in [
		(settled[0].file, "a.env"),
		(made, settled[0].beside[0].1.as_str()),
	] {
		devices.update(DESK);
		let length = i64::try_from(devices.read(DESK, path).len()).expect("small");
		let desk = &devices.libraries[DESK];
		let size = common::values(desk, file, &nibkeep_std::SIZE);
		assert_eq!(size, [Value::Integer(length)]);
	}
	devices.assert_clean(DESK);
}

#[test]
fn an_ai_agent_s_replica_settles_nothing() {
	let mut devices = clashing("settled by an agent", 2, "notes.md");
	let directory = new_folder("settled by an agent, agent");
	let code = PairingCode::generate(&mut devices.rng);
	let (paired, joined) = common::pair_ai_agent_named(
		&mut devices.libraries[LAPTOP],
		&directory,
		("laptop", "Helper"),
		&code,
		&mut devices.rng,
	);
	paired.expect("the laptop paired");
	devices
		.libraries
		.push(joined.expect("the agent joined").library);
	let agent = devices.libraries.len() - 1;
	devices.sync(LAPTOP, agent);
	assert_eq!(devices.listed(agent).len(), 1, "it knows of the clash");
	assert_empty!(settle(&mut devices, agent));
}

#[test]
fn in_a_shared_space_a_file_is_named_as_the_space_names_the_device_and_a_viewer_settles_nothing() {
	let mut rng = TestRng::new("settled shared");
	let mut olga = common::user_library("Olga", "Olga's laptop", &mut rng);
	let mut ivan = common::user_library("Ivan", "Ivan's desk", &mut rng);
	let mut vera = common::user_library("Vera", "Vera's phone", &mut rng);
	let space = olga
		.create_space("Family", now() + 1_000, &mut rng)
		.expect("makes a space");
	let mut at = now() + 10_000;
	for (role, member) in [
		(MemberRole::Editor, &mut ivan),
		(MemberRole::Viewer, &mut vera),
	] {
		common::invite_member(&mut olga, (space, role), member, at);
		at = common::sync_rounds(&mut olga, member, at + 1_000, 2) + 1_000;
	}
	let root = scratch("settled shared, on Olga's");
	write_at(&root, "plan.txt", b"as it was\n");
	let folder = olga
		.start_place(space, &root, Some("Start"), at, &mut rng)
		.expect("starts")
		.folder;
	at = common::sync_rounds(&mut olga, &mut ivan, at + 1_000, 2) + 1_000;
	let ivan_root = new_folder("settled shared, on Ivan's");
	ivan.write_folder(
		space,
		folder,
		&ivan_root,
		nibkeep_node::FolderPoint::Now,
		at,
		&mut rng,
	)
	.expect("clones");
	for (library, root, text) in [
		(&mut olga, &root, "Olga's\n"),
		(&mut ivan, &ivan_root, "Ivan's\n"),
	] {
		fs::write(root.join("plan.txt"), text).expect("writes");
		at += 1_000;
		library
			.commit_place(
				space,
				folder,
				&nibkeep_node::Commit::new(None),
				at,
				&mut rng,
			)
			.expect("commits");
	}
	at = common::sync_rounds(&mut olga, &mut ivan, at + 1_000, 2) + 1_000;
	at = common::sync_rounds(&mut olga, &mut vera, at + 1_000, 2) + 1_000;
	let nothing = vera.settle_apart(space, folder, at, &mut rng);
	assert_empty!(nothing.expect("a viewer's replica leaves it"));
	let settled = ivan.settle_apart(space, folder, at, &mut rng);
	let settled = settled.expect("settles");
	let beside = settled[0].beside[0].1.as_str();
	assert!(
		[
			"plan (edited on Olga's laptop).txt",
			"plan (edited on Ivan's desk).txt"
		]
		.contains(&beside),
		"{beside}"
	);
}
