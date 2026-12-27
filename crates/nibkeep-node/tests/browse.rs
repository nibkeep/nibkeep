//! What an app shows of a space's folders ([`Library::open_folder`]), which is what a place of
//! them holds, and where that is on the disk; and folders of other records alone, such as
//! logins, which no place writes (`docs/spec/files.md`, section 9).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;

use nibkeep_base::EntityId;
use nibkeep_model::{Name, Value, fields};
use nibkeep_node::{Edit, InOpenFolder, Keeping, KeptInStep, Library, NodeError, PlaceMode};
use nibkeep_std::{ALSO_IN, IN_FOLDER, LOGIN};
use nibkeep_testkit::assert_empty;

use crate::common::copies::{DESK, Devices, LAPTOP};
use crate::common::{make_folder, today};

fn edit(devices: &mut Devices, device: usize, entity: EntityId, edits: Vec<Edit>) {
	let at = devices.tick();
	let library = &mut devices.libraries[device];
	let personal = library.personal_space();
	library
		.edit_entity(personal, entity, edits, &today(), at, &mut devices.rng)
		.expect("edits");
}

fn folder(devices: &mut Devices, device: usize, home: EntityId, name: &str) -> EntityId {
	let at = devices.tick();
	let library = &mut devices.libraries[device];
	make_folder(library, (home, name), at, &mut devices.rng)
}

fn login(devices: &mut Devices, device: usize, folder: EntityId) -> EntityId {
	let at = devices.tick();
	let library = &mut devices.libraries[device];
	let values = vec![
		(fields::NAME, Value::Name(Name::new("a login"))),
		(IN_FOLDER, Value::Reference(folder)),
	];
	library
		.create_entity(
			library.personal_space(),
			&[LOGIN],
			values,
			at,
			&mut devices.rng,
		)
		.expect("creates a login")
}

/// The names that a folder shows, those of folders with a `/` after.
fn shown(library: &Library, folder: EntityId) -> BTreeSet<String> {
	let open = library
		.open_folder(library.personal_space(), folder)
		.expect("opens the folder");
	(open.things.iter().filter(|thing| !thing.of_records))
		.map(|thing| {
			let mark = if thing.kind == nibkeep_node::Kind::Folder {
				"/"
			} else {
				""
			};
			format!("{}{mark}", thing.name)
		})
		.collect()
}

/// What is in the folder of a device on its disk, as [`shown`] says it.
fn on_disk(devices: &Devices, device: usize) -> BTreeSet<String> {
	let there = fs::read_dir(&devices.roots[device]).expect("reads the folder");
	(there.map(|entry| entry.expect("reads the folder")))
		.map(|entry| {
			let name = entry.file_name().to_string_lossy().into_owned();
			let mark = if entry.path().is_dir() { "/" } else { "" };
			format!("{name}{mark}")
		})
		.filter(|name| name != ".nib" && name != ".nib/")
		.collect()
}

fn live(devices: &mut Devices, device: usize) {
	let at = devices.tick();
	let folder = devices.folder;
	let library = &mut devices.libraries[device];
	let personal = library.personal_space();
	library
		.set_place_mode(personal, folder, PlaceMode::Live, at, &mut devices.rng)
		.expect("sets it live");
}

fn pass(devices: &mut Devices, device: usize) -> KeptInStep {
	let at = devices.tick();
	let folder = devices.folder;
	let library = &mut devices.libraries[device];
	let personal = library.personal_space();
	let kept = library
		.keep_in_step(personal, folder, Keeping::new(), at, &mut devices.rng)
		.expect("keeps in step");
	assert_empty!(kept.waiting);
	kept
}

#[test]
fn a_folder_opens_with_what_its_place_holds() {
	let devices = Devices::new(
		"open folder",
		1,
		&[
			("a.txt", b"a"),
			("photos/one.jpg", b"one"),
			("photos/2026/two.jpg", b"two"),
			("photos/2026/three.jpg", b"three"),
		],
	);
	let root = devices.folder;
	let a = devices.entity(LAPTOP, "a.txt");
	let library = &devices.libraries[LAPTOP];
	let personal = library.personal_space();
	assert_eq!(shown(library, root), on_disk(&devices, LAPTOP));

	let open = library.open_folder(personal, root).expect("opens");
	assert_eq!(open.folders, [root]);
	assert!(!open.deleted);
	let root_name = library.folder_name(personal, root).expect("reads");
	let root_name = root_name.expect("a name");
	assert_eq!(open.way, [(root, root_name.clone())]);
	let [file, photos] = open.things.as_slice() else {
		panic!("shows {:?}", open.things);
	};
	let a_file = InOpenFolder {
		entity: a,
		others: Vec::new(),
		kind: nibkeep_node::Kind::File,
		name: "a.txt".to_owned(),
		inside: BTreeMap::new(),
		of_records: false,
		elsewhere: false,
	};
	assert_eq!(*file, a_file);
	assert_eq!(photos.name, "photos");
	assert_eq!(
		photos.inside,
		BTreeMap::from([
			(nibkeep_node::Kind::Folder, 1),
			(nibkeep_node::Kind::File, 1)
		])
	);

	let photos = photos.entity;
	let open = library.open_folder(personal, photos).expect("opens");
	let photos_way = vec![(root, root_name), (photos, "photos".to_owned())];
	assert_eq!(open.way, photos_way);
	let year = (open.things.iter()).find(|thing| thing.name == "2026");
	let year = year.expect("the folder in it").entity;

	// The way to a thing, and where it is on the disk.
	let above = |entity| library.folders_above(personal, entity).expect("reads");
	assert_eq!(above(year), Some(photos_way));
	assert_eq!(above(root), Some(Vec::new()));
	assert_eq!(above(devices.first_commit()), None);
	let at = |entity| library.on_disk(personal, entity).expect("reads");
	let here = &devices.roots[LAPTOP];
	let is = |path: &str| Some(here.join(path)).map(|path| fs::canonicalize(path).expect("there"));
	let resolved = |entity| at(entity).map(|path| fs::canonicalize(path).expect("there"));
	assert_eq!(resolved(root), is(""));
	assert_eq!(resolved(year), is("photos/2026"));
	assert_eq!(resolved(a), is("a.txt"));
	devices.delete(LAPTOP, "a.txt");
	assert_eq!(at(a), None);

	let refused = library.open_folder(personal, a);
	assert!(
		matches!(refused, Err(NodeError::NotAFolder(_))),
		"{refused:?}"
	);

	// Read once for several looks, the folders show the same, and a look that fails says so.
	let looked = library.browse_folders(personal, |folders| {
		Ok((
			folders.open(photos)?,
			folders.open(year)?,
			folders.above(a)?,
		))
	});
	let (opened, in_year, above_a) = looked.expect("reads");
	// Its folders alone, and whether files are in it, for an app that shows no files.
	let looked = library.browse_folders(personal, |folders| {
		Ok((
			folders.folders_in(photos)?,
			folders.holds_files(photos)?,
			folders.is_of_files(photos)?,
		))
	});
	assert_eq!(
		looked.expect("reads"),
		(vec![(year, "2026".to_owned())], true, true)
	);
	assert_eq!(opened, open);
	assert_eq!(
		in_year,
		library.open_folder(personal, year).expect("opens the year")
	);
	assert_eq!(above_a, above(a));
	let refused = library.browse_folders(personal, |folders| folders.open(a));
	assert!(matches!(refused, Err(NodeError::NotAFolder(_))));
}

#[test]
fn a_deleted_folder_opens_with_what_comes_back_with_it() {
	let files: [(&str, &[u8]); 4] = [
		("trip/map.png", b"map"),
		("trip/notes.md", b"notes"),
		("trip/day 1/one.jpg", b"one"),
		("trip/day 1/two.jpg", b"two"),
	];
	let mut devices = Devices::new("deleted, opened", 1, &files);
	let notes = devices.entity(LAPTOP, "trip/notes.md");
	let two = devices.entity(LAPTOP, "trip/day 1/two.jpg");
	let library = &devices.libraries[LAPTOP];
	let above = library.folders_above(library.personal_space(), notes);
	let above = above.expect("reads").expect("a file");
	let trip = above.last().expect("its folder").0;
	for entity in [notes, two, trip] {
		edit(&mut devices, LAPTOP, entity, vec![Edit::Delete]);
	}
	let open = |devices: &Devices| {
		let library = &devices.libraries[LAPTOP];
		let open = library.open_folder(library.personal_space(), trip);
		let open = open.expect("opens");
		let things: Vec<_> = (open.things.iter())
			.map(|thing| (thing.name.clone(), thing.inside.values().sum::<usize>()))
			.collect();
		(open.deleted, things)
	};
	let went = vec![("day 1".to_owned(), 1), ("map.png".to_owned(), 0)];
	assert_eq!(open(&devices), (true, went.clone()));
	edit(&mut devices, LAPTOP, trip, vec![Edit::Restore]);
	assert_eq!(open(&devices), (false, went));
}

#[test]
fn an_album_shows_files_that_a_place_has_in_their_home_alone() {
	let mut devices = Devices::new("album", 1, &[("photos/one.jpg", b"one"), ("album/x", b"x")]);
	let one = devices.entity(LAPTOP, "photos/one.jpg");
	let library = &devices.libraries[LAPTOP];
	let open = library
		.open_folder(library.personal_space(), devices.folder)
		.expect("opens");
	let album = (open.things.iter()).find(|thing| thing.name == "album");
	let album = album.expect("the album").entity;
	let show = vec![Edit::Add(ALSO_IN, Value::Reference(album))];
	edit(&mut devices, LAPTOP, one, show);
	let library = &devices.libraries[LAPTOP];
	let open = library
		.open_folder(library.personal_space(), album)
		.expect("opens");
	let things: Vec<_> = (open.things.iter())
		.map(|thing| (thing.name.as_str(), thing.elsewhere))
		.collect();
	assert_eq!(things, [("x", false), ("one.jpg", true)]);
	devices.update(LAPTOP);
	assert!(devices.holds(LAPTOP, "photos/one.jpg"));
	assert!(
		!devices.holds(LAPTOP, "album/one.jpg"),
		"a place has a file in its home alone"
	);
}

#[test]
fn a_folder_of_logins_alone_is_in_no_place() {
	let mut devices = Devices::new("logins", 2, &[("a.txt", b"a")]);
	live(&mut devices, DESK);
	let root = devices.folder;
	let passwords = folder(&mut devices, LAPTOP, root, "Passwords");
	let bank = folder(&mut devices, LAPTOP, passwords, "Bank");
	folder(&mut devices, LAPTOP, root, "Empty");
	login(&mut devices, LAPTOP, bank);
	devices.sync_all();
	devices.update(LAPTOP);
	pass(&mut devices, DESK);
	for device in [LAPTOP, DESK] {
		let there: BTreeSet<String> = ["a.txt", "Empty/"].map(str::to_owned).into();
		assert_eq!(on_disk(&devices, device), there);
		assert_eq!(shown(&devices.libraries[device], root), there);
		devices.assert_clean(device);
	}

	// A folder that the person makes there is one of theirs, and stays, empty or not.
	fs::create_dir(devices.roots[DESK].join("Passwords")).expect("makes a folder");
	pass(&mut devices, DESK);
	assert_eq!(pass(&mut devices, DESK), KeptInStep::default());
	assert!(devices.holds(DESK, "Passwords"));
	devices.write(DESK, "Passwords/codes.txt", b"codes");
	pass(&mut devices, DESK);
	devices.sync_all();
	devices.update(LAPTOP);
	assert_eq!(devices.read(LAPTOP, "Passwords/codes.txt"), "codes");
	assert!(!devices.holds(LAPTOP, "Passwords/Bank"));
	devices.assert_clean(LAPTOP);
}

#[test]
fn a_folder_that_gets_only_logins_leaves_the_places_but_nothing_saved_in_it_is_lost() {
	let mut devices = Devices::new("gets logins", 2, &[("a.txt", b"a")]);
	live(&mut devices, DESK);
	let root = devices.folder;
	let bank = folder(&mut devices, LAPTOP, root, "Bank");
	let shop = folder(&mut devices, LAPTOP, root, "Shop");
	devices.sync_all();
	pass(&mut devices, DESK);
	assert!(devices.holds(DESK, "Bank") && devices.holds(DESK, "Shop"));
	login(&mut devices, LAPTOP, bank);
	login(&mut devices, LAPTOP, shop);
	devices.write(DESK, "Bank/letter.txt", b"letter");
	devices.sync_all();
	pass(&mut devices, DESK);
	assert_eq!(devices.read(DESK, "Bank/letter.txt"), "letter");
	assert!(!devices.holds(DESK, "Shop"));
	assert_eq!(pass(&mut devices, DESK), KeptInStep::default());
	devices.sync_all();
	devices.update(LAPTOP);
	assert_eq!(devices.files(LAPTOP), ["Bank", "a.txt"]);
	assert_eq!(devices.read(LAPTOP, "Bank/letter.txt"), "letter");
}
