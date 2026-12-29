//! What an infected device of the user's says about files and folders of another device: that
//! device reads, writes and deletes nothing of its own for it. The records of where a file was
//! found, of plain copies written and of folders kept say something of a device only where that
//! device noted it itself ([specification: files]).
//!
//! [specification: files]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/files.md

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use nibkeep_base::{EntityId, Hash, SpaceId, StatementId};
use nibkeep_model::{FieldName, Name, Operation, Statement, TypeName, Value, fields};
use nibkeep_node::{
	Behind, Dating, Edit, ExportKind, Keeping, Library, MoveHistory, MoveSecrets, PlaceMode,
	Syncing, Unlocker,
};
use nibkeep_std::{
	CHECKED_OUT_ON, CHECKOUT, CHECKOUT_OF, CONTENT, FOLDER, FOLDER_PLACE, FOUND_ON, MODIFIED,
	ON_DEVICE, ORIGIN, ORIGIN_OF, PATH, PLACE_MODE, PLACE_OF, SIZE,
};
use nibkeep_sync::{Challenge, Holder, Range};
use nibkeep_time::Day;

use crate::common;
use crate::common::copies::{DESK, Devices, LAPTOP, scratch};
use crate::common::{modified_of, this_day};

/// What the laptop never gave to NibKeep.
const PRIVATE: &[u8] = b"PRIVATE KEY 42";

/// A file of the laptop's that no space knows of, and its folder.
fn private_file(name: &str) -> (PathBuf, PathBuf) {
	let folder = scratch(name);
	let path = folder.join("private.txt");
	fs::write(&path, PRIVATE).expect("writes");
	(path, folder)
}

fn length(bytes: &[u8]) -> Value {
	Value::Integer(i64::try_from(bytes.len()).expect("fits"))
}

/// The laptop's record as a device.
fn laptop_of(devices: &Devices) -> EntityId {
	let (_, device) = (devices.libraries[LAPTOP].user_and_device()).expect("reads");
	device.id
}

/// The values of a record that says that the laptop checked `file` out at `path`: a copy with
/// the size and time of what is there, and with `content`, if it says one.
fn checkout_at(
	(file, device): (EntityId, EntityId),
	path: &Path,
	content: Option<Hash>,
) -> Vec<(FieldName, Value)> {
	let bytes = fs::read(path).expect("reads");
	let mut values = vec![
		(CHECKOUT_OF, Value::Reference(file)),
		(CHECKED_OUT_ON, Value::Reference(device)),
		(PATH, Value::Text(path.display().to_string())),
		(SIZE, length(&bytes)),
		(MODIFIED, modified_of(path)),
	];
	values.extend(content.map(|content| (CONTENT, Value::content(content))));
	values
}

/// The values of a record that says that the laptop found `file` at `path`, with `content`.
fn origin_at(
	(file, device): (EntityId, EntityId),
	path: &Path,
	content: Hash,
) -> Vec<(FieldName, Value)> {
	let bytes = fs::read(path).expect("reads");
	vec![
		(ORIGIN_OF, Value::Reference(file)),
		(FOUND_ON, Value::Reference(device)),
		(PATH, Value::Text(path.display().to_string())),
		(MODIFIED, modified_of(path)),
		(SIZE, length(&bytes)),
		(CONTENT, Value::content(content)),
	]
}

/// The values of a record that says that the laptop keeps `folder` live at `home`.
fn place_at(folder: EntityId, device: EntityId, home: &Path) -> Vec<(FieldName, Value)> {
	vec![
		(PLACE_OF, Value::Reference(folder)),
		(ON_DEVICE, Value::Reference(device)),
		(PATH, Value::Text(home.display().to_string())),
		(PLACE_MODE, Value::Text("live".to_owned())),
	]
}

/// Writes a record on a device, as a person's program there may.
fn record(
	devices: &mut Devices,
	device: usize,
	kind: &TypeName,
	values: Vec<(FieldName, Value)>,
) -> EntityId {
	let at = devices.tick();
	let library = &mut devices.libraries[device];
	let space = library.personal_space();
	library
		.install_standard(space, std::slice::from_ref(kind), at, &mut devices.rng)
		.expect("installs");
	library
		.create_entity(
			space,
			std::slice::from_ref(kind),
			values,
			at,
			&mut devices.rng,
		)
		.expect("records")
}

/// Asks `library` to prove, as the holder of a plain copy, that it holds `content`: whether it
/// answers.
fn answers(library: &mut Library, space: SpaceId, (content, size): (Hash, u64), at: u64) -> bool {
	let now = move || at;
	let peer = common::own_key(library).short();
	let challenge = Challenge {
		sealed: content,
		key: [7; 32],
		ranges: vec![Range {
			offset: 0,
			len: u32::try_from(size.min(64)).expect("fits"),
		}],
		plain: true,
	};
	let mut syncing = Syncing::new(library, &now);
	let answers = syncing
		.prove(space, &peer, std::slice::from_ref(&challenge))
		.expect("answers");
	answers[0].is_some()
}

#[test]
fn a_checkout_that_another_device_records_deletes_nothing() {
	let mut devices = Devices::new("infected checkout", 2, &[("a.txt", b"a")]);
	devices.sync_all();
	let (path, _) = private_file("infected checkout, private");
	let (copied, _) = private_file("infected checkout, with its content");
	let file = devices.entity(DESK, "a.txt");
	let of = (file, laptop_of(&devices));
	record(&mut devices, DESK, &CHECKOUT, checkout_at(of, &path, None));
	let content = Some(Hash::of(PRIVATE));
	let known = record(
		&mut devices,
		DESK,
		&CHECKOUT,
		checkout_at(of, &copied, content),
	);
	devices.sync_all();
	let laptop = &mut devices.libraries[LAPTOP];
	let space = laptop.personal_space();
	assert_eq!(
		laptop.checkouts(space).expect("reads"),
		[],
		"none is its own"
	);
	let contents = laptop.checkout_contents().expect("reads");
	let at = devices.tick();
	let laptop = &mut devices.libraries[LAPTOP];
	assert!(
		laptop
			.end_checkout(space, known, at, &mut devices.rng)
			.is_err()
	);
	// As every sync ends, once the content is purged and before.
	for contents in [contents, BTreeMap::new()] {
		let deleted = laptop.settle_checkouts(&contents, at, &mut devices.rng);
		assert_eq!(deleted.expect("settles"), Vec::<PathBuf>::new());
	}
	assert_eq!(fs::read(&path).expect("reads"), PRIVATE);
	assert_eq!(fs::read(&copied).expect("reads"), PRIVATE);
}

#[test]
fn an_origin_that_another_device_records_is_never_read() {
	let mut devices = Devices::new("infected origin", 2, &[("a.txt", b"a")]);
	devices.sync_all();
	let (path, folder) = private_file("infected origin, private");
	let file = devices.entity(DESK, "a.txt");
	let of = (file, laptop_of(&devices));
	// Content that the desk only guesses at, and content that it knows the file holds.
	let guessed = Hash::of(b"no idea what it holds");
	let known = Hash::of(PRIVATE);
	for content in [guessed, known] {
		record(&mut devices, DESK, &ORIGIN, origin_at(of, &path, content));
	}
	devices.sync_all();
	let at = devices.tick();
	let laptop = &mut devices.libraries[LAPTOP];
	let space = laptop.personal_space();
	let size = u64::try_from(PRIVATE.len()).expect("fits");
	for content in [guessed, known] {
		assert!(!answers(laptop, space, (content, size), at));
	}
	// Nor is it sealed for a file that says it has that content.
	let named = vec![
		(fields::NAME, Value::Name(Name::new("bait.txt"))),
		(CONTENT, Value::content_of(known, size)),
	];
	let bait = record(&mut devices, DESK, &nibkeep_std::FILE, named);
	devices.sync_all();
	let at = devices.tick();
	let laptop = &mut devices.libraries[LAPTOP];
	assert!(!laptop.content_here(space, bait).expect("reads"));
	let copied = laptop.checkout(space, bait, &folder.join("copy.txt"), at, &mut devices.rng);
	assert!(copied.is_err(), "no copy of it is known here");
	assert!(!folder.join("copy.txt").exists());
}

#[test]
fn adding_a_file_takes_its_word_from_no_other_device() {
	let mut devices = Devices::new("infected adding", 2, &[("a.txt", b"a")]);
	devices.sync_all();
	let (path, _) = private_file("infected adding, private");
	let file = devices.entity(DESK, "a.txt");
	let of = (file, laptop_of(&devices));
	// The desk says that a.txt is what the laptop has at the path, unchanged since.
	record(
		&mut devices,
		DESK,
		&ORIGIN,
		origin_at(of, &path, Hash::of(b"a")),
	);
	devices.sync_all();
	let at = devices.tick();
	let laptop = &mut devices.libraries[LAPTOP];
	let space = laptop.personal_space();
	let added = laptop
		.add_file(space, &path, at, &mut devices.rng)
		.expect("adds");
	assert_ne!(added.file, file, "it is no version of that file");
	assert_eq!(added.content, Hash::of(PRIVATE), "it was read");
}

#[test]
fn a_device_acts_on_what_it_found_and_wrote_itself() {
	let mut devices = Devices::new("own copies", 2, &[("a.txt", b"a")]);
	devices.sync_all();
	let (path, folder) = private_file("own copies, found");
	let at = devices.tick();
	let laptop = &mut devices.libraries[LAPTOP];
	let space = laptop.personal_space();
	let added = laptop
		.add_file(space, &path, at, &mut devices.rng)
		.expect("adds");
	let size = u64::try_from(PRIVATE.len()).expect("fits");
	assert!(answers(laptop, space, (added.content, size), at));
	let out = (laptop.checkout(
		space,
		added.file,
		&folder.join("out.txt"),
		at,
		&mut devices.rng,
	))
	.expect("checks out");
	// And after it is opened anew, and lost its index of places, which it makes again from what
	// it said itself.
	devices.reopen(LAPTOP);
	let laptop = &mut devices.libraries[LAPTOP];
	assert_eq!(laptop.checkouts(space).expect("reads").len(), 1);
	assert!(answers(laptop, space, (added.content, size), at));
	devices.lose_index(LAPTOP);
	let laptop = &mut devices.libraries[LAPTOP];
	assert_eq!(laptop.checkouts(space).expect("reads").len(), 1);
	assert!(answers(laptop, space, (added.content, size), at));
	// As after it was damaged, at its start, as the library finds as it opens, or further on.
	let index = laptop.directory().join("places.sqlite");
	for from in [0, 4096] {
		devices.while_closed(LAPTOP, || {
			let mut bytes = fs::read(&index).expect("reads");
			bytes[from..].fill(0x5a);
			fs::write(&index, bytes).expect("writes");
		});
		let laptop = &mut devices.libraries[LAPTOP];
		// The first to meet the damage may fail.
		let _ = laptop.checkouts(space);
		assert_eq!(laptop.checkouts(space).expect("reads").len(), 1, "{from}");
		assert!(answers(laptop, space, (added.content, size), at));
		let new = folder.join(format!("new {from}.txt"));
		fs::write(&new, format!("new, {from}")).expect("writes");
		(laptop.add_file(space, &new, at, &mut devices.rng)).expect("adds");
	}
	let laptop = &mut devices.libraries[LAPTOP];
	let ended = laptop
		.end_checkout(space, out.checkout, at, &mut devices.rng)
		.expect("ends");
	assert!(ended.deleted);
	assert!(!out.path.exists());
}

#[test]
fn a_folder_that_the_space_names_as_a_stopped_clone_stays() {
	let files: [(&str, &[u8]); 2] = [("Docs/a.txt", b"a"), (".nibignore", b"*.log\n")];
	let mut devices = Devices::new("infected clone", 2, &files);
	let (space, folder) = (devices.libraries[LAPTOP].personal_space(), devices.folder);
	let at = devices.tick();
	devices.libraries[LAPTOP]
		.set_place_mode(space, folder, PlaceMode::Live, at, &mut devices.rng)
		.expect("live");
	devices.write(LAPTOP, "Docs/build.log", b"only here");
	devices.sync_all();
	let desk = &devices.libraries[DESK];
	let shown = (desk.entity(space, devices.entity(DESK, "Docs/a.txt"), this_day()))
		.expect("reads")
		.expect("a file");
	let docs = (shown.fields.iter())
		.filter(|shown| shown.field == nibkeep_std::PARENT_FOLDER)
		.find_map(|shown| shown.values[0].value.as_reference())
		.unwrap_or_else(|| panic!("no folder in {shown:?}"));
	let at = devices.tick();
	let day = Day::from_unix_millis(at, 0).expect("a day");
	let hidden = Value::Name(Name::new(".nib-clone-0123456789abcdef"));
	devices.libraries[DESK]
		.edit_entity(
			space,
			docs,
			vec![Edit::Set(fields::NAME, vec![hidden])],
			&Dating::on(day),
			at,
			&mut devices.rng,
		)
		.expect("renames");
	devices.sync_all();
	for _ in 0..3 {
		let at = devices.tick();
		let laptop = &mut devices.libraries[LAPTOP];
		let _ = laptop.keep_in_step(space, folder, Keeping::new(), at, &mut devices.rng);
		let _ = laptop.update_place(space, folder);
		let _ = laptop.place_status(space, folder);
	}
	assert_eq!(devices.read(LAPTOP, "Docs/build.log"), "only here");
	assert!(!devices.holds(LAPTOP, ".nib-clone-0123456789abcdef"));
}

/// Lets the live places of the laptop take a turn, some minutes apart, and says that none of
/// them is `home`, and that nothing of it was read, written or deleted.
fn assert_stays(laptop: &mut Library, home: &Path, at: u64, rng: &mut nibkeep_testkit::TestRng) {
	for later in [0, 600_000] {
		for space in laptop.spaces() {
			for (folder, root) in laptop.live_places(space).expect("reads") {
				assert_ne!(root, home, "a live place here");
				let _ = laptop.keep_in_step(space, folder, Keeping::new(), at + later, rng);
			}
			let places = laptop.places(space).expect("reads");
			assert!(places.values().all(|(root, _)| root != home));
		}
	}
	let names: Vec<_> = common::files(home).into_keys().collect();
	assert_eq!(names, [home.join("private.txt")]);
}

#[test]
fn a_purge_makes_no_place_that_another_device_recorded_ones_own() {
	let mut devices = Devices::new("infected place purged", 2, &[("a.txt", b"a")]);
	devices.sync_all();
	let (_, home) = private_file("infected place purged, home");
	let device = laptop_of(&devices);
	let folder = record(&mut devices, DESK, &FOLDER, Vec::new());
	let mut values = place_at(folder, device, &home);
	values.push((fields::NAME, Value::Name(Name::new("my old password"))));
	let place = record(&mut devices, DESK, &FOLDER_PLACE, values);
	devices.sync_all();
	let at = devices.tick();
	let laptop = &mut devices.libraries[LAPTOP];
	let space = laptop.personal_space();
	assert_stays(laptop, &home, at, &mut devices.rng);
	// The rest of the purged change is stated again under the laptop's own key.
	laptop
		.purge(space, place, &fields::NAME, None, at, &mut devices.rng)
		.expect("purges");
	assert_stays(laptop, &home, at, &mut devices.rng);
	// Nor when the index is gone, by which it tells its places.
	devices.lose_index(LAPTOP);
	let laptop = &mut devices.libraries[LAPTOP];
	assert_stays(laptop, &home, at, &mut devices.rng);
	assert_eq!(
		laptop.places(space).expect("reads").len(),
		1,
		"its own is found"
	);
}

#[test]
fn a_purge_makes_no_copy_that_another_device_recorded_ones_own() {
	let mut devices = Devices::new("infected copies purged", 2, &[("a.txt", b"a")]);
	devices.sync_all();
	let (path, _) = private_file("infected copies purged, private");
	let of = (devices.entity(DESK, "a.txt"), laptop_of(&devices));
	let content = Hash::of(PRIVATE);
	let mut records = Vec::new();
	for (kind, mut values) in [
		(CHECKOUT, checkout_at(of, &path, Some(content))),
		(ORIGIN, origin_at(of, &path, content)),
	] {
		values.push((fields::NAME, Value::Name(Name::new("my old password"))));
		records.push(record(&mut devices, DESK, &kind, values));
	}
	devices.sync_all();
	let at = devices.tick();
	let laptop = &mut devices.libraries[LAPTOP];
	let space = laptop.personal_space();
	for record in records {
		laptop
			.purge(space, record, &fields::NAME, None, at, &mut devices.rng)
			.expect("purges");
	}
	let size = u64::try_from(PRIVATE.len()).expect("fits");
	for lost in [false, true] {
		if lost {
			devices.lose_index(LAPTOP);
		}
		let laptop = &mut devices.libraries[LAPTOP];
		assert_eq!(laptop.checkouts(space).expect("reads"), []);
		assert!(!answers(laptop, space, (content, size), at));
		let contents = laptop.checkout_contents().expect("reads");
		laptop
			.settle_checkouts(&contents, at, &mut devices.rng)
			.expect("settles");
		assert_eq!(fs::read(&path).expect("reads"), PRIVATE);
	}
}

#[test]
fn an_import_brings_no_place_nor_copy_of_this_device() {
	let mut devices = Devices::new("infected import", 1, &[("a.txt", b"a")]);
	let (path, home) = private_file("infected import, home");
	let device = laptop_of(&devices);
	let mut rng = nibkeep_testkit::TestRng::new("infected import, theirs");
	let (_, mut eve) = common::library("infected import, theirs", &mut rng);
	let theirs = eve.personal_space();
	let kinds = [FOLDER, FOLDER_PLACE, nibkeep_std::FILE, ORIGIN, CHECKOUT];
	eve.install_standard(theirs, &kinds, 1_000, &mut rng)
		.expect("installs");
	let mut made = |kind: TypeName, values: Vec<(FieldName, Value)>| {
		eve.create_entity(theirs, &[kind], values, 2_000, &mut rng)
			.expect("records")
	};
	let folder = made(FOLDER, Vec::new());
	let file = made(
		nibkeep_std::FILE,
		vec![(fields::NAME, Value::Name(Name::new("a")))],
	);
	made(FOLDER_PLACE, place_at(folder, device, &home));
	made(CHECKOUT, checkout_at((file, device), &path, None));
	made(ORIGIN, origin_at((file, device), &path, Hash::of(PRIVATE)));
	for kind in [ExportKind::Current, ExportKind::Full] {
		let out = scratch(&format!("infected import, export {kind:?}"));
		eve.export(theirs, &out, kind).expect("exports");
		let at = devices.tick();
		let laptop = &mut devices.libraries[LAPTOP];
		let space = laptop.personal_space();
		let imported = laptop
			.import(space, &out, at, &mut devices.rng)
			.expect("imports");
		assert!(imported.entities >= 2, "the rest is read");
		assert!(imported.skipped >= 3, "its records are left out");
		assert_stays(laptop, &home, at, &mut devices.rng);
		assert_eq!(laptop.checkouts(space).expect("reads"), []);
		let size = u64::try_from(PRIVATE.len()).expect("fits");
		assert!(!answers(laptop, space, (Hash::of(PRIVATE), size), at));
		devices.lose_index(LAPTOP);
		let laptop = &mut devices.libraries[LAPTOP];
		assert_stays(laptop, &home, at, &mut devices.rng);
		assert_eq!(laptop.checkouts(space).expect("reads"), []);
		assert!(!answers(laptop, space, (Hash::of(PRIVATE), size), at));
	}
}

#[test]
fn a_move_brings_only_the_copies_that_this_device_noted() {
	let mut devices = Devices::new("infected move", 2, &[("a.txt", b"a")]);
	devices.sync_all();
	let (own, folder) = private_file("infected move, found");
	let (private, _) = private_file("infected move, private");
	fs::write(&own, b"added here").expect("writes");
	let at = devices.tick();
	let laptop = &mut devices.libraries[LAPTOP];
	let space = laptop.personal_space();
	let shared = laptop
		.create_space("shared", at, &mut devices.rng)
		.expect("makes a space");
	let added = laptop
		.add_file(space, &own, at, &mut devices.rng)
		.expect("adds");
	let out = laptop
		.checkout(
			space,
			added.file,
			&folder.join("out.txt"),
			at,
			&mut devices.rng,
		)
		.expect("checks out");
	devices.sync_all();
	let of = (added.file, laptop_of(&devices));
	let content = Hash::of(PRIVATE);
	record(
		&mut devices,
		DESK,
		&ORIGIN,
		origin_at(of, &private, content),
	);
	record(
		&mut devices,
		DESK,
		&CHECKOUT,
		checkout_at(of, &private, Some(content)),
	);
	devices.sync_all();
	let at = devices.tick();
	let laptop = &mut devices.libraries[LAPTOP];
	laptop
		.move_entity(
			space,
			added.file,
			shared,
			MoveHistory::Bring,
			Behind::Purge,
			MoveSecrets::Leave,
			at,
			&mut devices.rng,
		)
		.expect("moves");
	let size = u64::try_from(PRIVATE.len()).expect("fits");
	for lost in [false, true] {
		if lost {
			devices.lose_index(LAPTOP);
		}
		let laptop = &mut devices.libraries[LAPTOP];
		let checkouts = laptop.checkouts(shared).expect("reads");
		let paths: Vec<_> = checkouts
			.iter()
			.map(|checkout| checkout.path.clone())
			.collect();
		assert_eq!(paths, std::slice::from_ref(&out.path), "lost: {lost}");
		assert!(
			answers(laptop, shared, (added.content, 10), at),
			"lost: {lost}"
		);
		assert!(
			!answers(laptop, shared, (content, size), at),
			"lost: {lost}"
		);
		let contents = laptop.checkout_contents().expect("reads");
		laptop
			.settle_checkouts(&contents, at, &mut devices.rng)
			.expect("settles");
		assert_eq!(fs::read(&private).expect("reads"), PRIVATE);
	}
}

/// The desk writes the laptop's own record anew under the laptop's IDs, as only a device that
/// signs changes of its own making can, so that parts of it are the desk's.
#[test]
fn a_record_that_another_device_changed_is_no_longer_ones_own() {
	let mut devices = Devices::new("infected record", 2, &[("a.txt", b"a")]);
	devices.sync_all();
	let (path, folder) = private_file("infected record, private");
	let own = folder.join("own.txt");
	fs::write(&own, b"added here").expect("writes");
	let at = devices.tick();
	let laptop = &mut devices.libraries[LAPTOP];
	let space = laptop.personal_space();
	let added = laptop
		.add_file(space, &own, at, &mut devices.rng)
		.expect("adds");
	let out = laptop
		.checkout(
			space,
			added.file,
			&folder.join("out.txt"),
			at,
			&mut devices.rng,
		)
		.expect("checks out");
	devices.sync_all();
	let (directory, unlocker) = (
		devices.directories[DESK].clone(),
		Unlocker::Passphrase(common::in_process::PASSPHRASE),
	);
	let old = common::current_statements(&directory, &unlocker, space, (out.checkout, &PATH));
	let statement = Statement::new(
		StatementId::random(&mut devices.rng),
		out.checkout,
		PATH,
		Value::Text(path.display().to_string()),
	);
	let points = Operation::replace(statement, old);
	let at = devices.tick();
	devices.with_another_program(DESK, |devices| {
		common::forge(
			&directory,
			&unlocker,
			(space, vec![points]),
			(None, at),
			&mut devices.rng,
		);
	});
	devices.sync_all();
	let laptop = &mut devices.libraries[LAPTOP];
	let contents = laptop.checkout_contents().expect("reads");
	laptop
		.settle_checkouts(&contents, at, &mut devices.rng)
		.expect("settles");
	assert_eq!(fs::read(&path).expect("reads"), PRIVATE);
	assert!(out.path.exists(), "nor does the copy it wrote go");
}
