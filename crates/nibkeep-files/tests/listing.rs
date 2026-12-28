//! What a folder shows to whoever opens it. That it lists what its contents say is checked
//! wherever a test reads those ([`World::contents`]).

use std::collections::BTreeMap;

use nibkeep_base::EntityId;
use nibkeep_files::{Folders, Kind, Listing};
use nibkeep_model::storage::Infallibly as _;
use nibkeep_model::{Value, fields};
use nibkeep_std::{ALSO_IN, BOOK, IN_FOLDER, SECRET_FILE, SYMBOLIC_LINK};
use nibkeep_testkit::assert_empty;

use crate::common::{Device, World, sync};

/// What a folder lists on a device.
fn listing(world: &World, device: &Device, folder: EntityId) -> Listing {
	let state = world.state(device);
	let here = world.here(device);
	let folders = Folders::read(&state, world.space, &here).infallible();
	folders.listing(folder).infallible()
}

#[test]
fn a_folder_lists_what_is_in_it_and_how_much_is_in_its_folders() {
	let mut world = World::new("listing");
	let (mut laptop, mut desktop) = (Device::default(), Device::default());
	let top = world.top();
	let photos = world.folder(&mut laptop, "Photos", top);
	let year = world.folder(&mut laptop, "2026", photos);
	world.file(&mut laptop, "deep", year);
	let one = world.file(&mut laptop, "one", photos);
	let link = world.make(&mut laptop, &SYMBOLIC_LINK, "link", photos);
	let gone = world.file(&mut laptop, "gone", photos);
	let empty = world.folder(&mut laptop, "Empty", top);
	let nameless = world.file(&mut laptop, "..", top);
	world.record_at(&mut desktop, 5000, vec![]);
	let twin = world.folder(&mut desktop, "Photos", top);
	world.file(&mut desktop, "other", twin);
	sync(&mut laptop, &mut desktop);
	world.delete(&mut laptop, gone);

	let of_top = listing(&world, &laptop, top);
	assert_eq!(of_top.names.keys().collect::<Vec<_>>(), ["Empty", "Photos"]);
	assert_eq!(of_top.names["Photos"].folders, [photos, twin]);
	assert_eq!(of_top.apart, [(nameless, Kind::File)]);
	let inside = BTreeMap::from([
		(
			photos,
			BTreeMap::from([(Kind::Folder, 1), (Kind::Link, 1), (Kind::File, 1)]),
		),
		(twin, BTreeMap::from([(Kind::File, 1)])),
		(empty, BTreeMap::new()),
	]);
	assert_eq!(of_top.inside, inside);

	// Either of the two lists what is in both.
	for folder in [photos, twin] {
		let shown = listing(&world, &laptop, folder);
		assert_eq!(shown.folders, [photos, twin]);
		assert_eq!(
			shown.names.keys().collect::<Vec<_>>(),
			["2026", "link", "one", "other"]
		);
		assert_eq!(shown.names["one"].files, [(one, Kind::File)]);
		assert_eq!(shown.names["link"].files, [(link, Kind::Link)]);
	}
}

#[test]
fn the_top_lists_what_came_back_to_it_and_what_no_folder_holds() {
	let mut world = World::new("the top, listed");
	let mut laptop = Device::default();
	let top = world.top();
	let a = world.folder(&mut laptop, "a", top);
	let b = world.folder(&mut laptop, "b", top);
	let _in_a = world.file(&mut laptop, "in a", a);
	let moved = world.file(&mut laptop, "from a to b", a);
	world.move_to(&mut laptop, moved, b);
	let back = world.file(&mut laptop, "back", a);
	world.move_to(&mut laptop, back, top);
	// Put into what is no folder, which a faulty replica may say.
	let book = world.make(&mut laptop, &BOOK, "no folder", top);
	let nowhere = world.file(&mut laptop, "nowhere", book);
	// Two files made one: the one that is left is in a folder until the other, at the top, is
	// merged into it.
	let twin = world.file(&mut laptop, "twin", a);
	let other = world.file(&mut laptop, "other", top);
	assert_eq!(world.home(&laptop, twin), a);
	world.put(
		&mut laptop,
		other,
		fields::MERGED_INTO,
		Value::Reference(twin),
	);
	assert_eq!(world.home(&laptop, twin), top);
	let mut files: Vec<_> = (listing(&world, &laptop, top).names.into_values())
		.flat_map(|at| at.files)
		.collect();
	files.sort();
	let mut expected = [back, nowhere, twin].map(|file| (file, Kind::File));
	expected.sort();
	assert_eq!(files, expected);
}

/// What a program for records, such as logins, asks of a folder: the names of the folders in
/// it, whether it holds files itself, and whether it is one of files.
fn of_records(world: &World, device: &Device, folder: EntityId) -> (Vec<String>, bool, bool) {
	let state = world.state(device);
	let here = world.here(device);
	let folders = Folders::read(&state, world.space, &here).infallible();
	let there = folders.folders_there(folder).infallible().into_iter();
	(
		there.map(|(_, name)| name.unwrap_or_default()).collect(),
		folders.holds_files(folder).infallible(),
		folders.is_of_files(folder).infallible(),
	)
}

#[test]
fn folders_of_files_are_told_from_those_of_records() {
	let mut world = World::new("of files");
	let mut laptop = Device::default();
	let top = world.top();
	let bank = world.folder(&mut laptop, "Bank", top);
	world.login(&mut laptop, bank);
	let statement = world.make(&mut laptop, &SECRET_FILE, "statement.pdf", bank);
	let project = world.folder(&mut laptop, "project", top);
	let read_me = world.file(&mut laptop, "README.md", project);
	let deploy = world.folder(&mut laptop, "deploy", project);
	world.make(&mut laptop, &SECRET_FILE, "server.key", deploy);
	let photos = world.folder(&mut laptop, "Photos", top);
	let year = world.folder(&mut laptop, "2026", photos);
	let one = world.file(&mut laptop, "one.jpg", year);
	let empty = world.folder(&mut laptop, "Empty", top);
	let nameless = world.folder(&mut laptop, "..", empty);
	let asked = |world: &World, laptop: &Device, folder| of_records(world, laptop, folder);
	let names = |names: &[&str]| names.iter().map(ToString::to_string).collect::<Vec<_>>();

	let of_top = asked(&world, &laptop, top).0;
	assert_eq!(of_top, names(&["Bank", "project", "Photos", "Empty"]));
	assert_eq!(asked(&world, &laptop, bank), (names(&[]), false, false));
	assert_eq!(
		asked(&world, &laptop, project),
		(names(&["deploy"]), true, true)
	);
	assert_eq!(asked(&world, &laptop, deploy), (names(&[]), false, true));
	assert_eq!(
		asked(&world, &laptop, photos),
		(names(&["2026"]), false, true)
	);
	assert_eq!(asked(&world, &laptop, year), (names(&[]), true, true));
	assert_eq!(asked(&world, &laptop, empty), (names(&[""]), false, false));

	// One with a login in it is one of records, whatever else is there.
	world.login(&mut laptop, year);
	assert_eq!(asked(&world, &laptop, year), (names(&[]), true, false));
	// What is deleted is not there, but was: by itself, or with a folder that it was in.
	world.delete(&mut laptop, one);
	assert_eq!(
		asked(&world, &laptop, photos),
		(names(&["2026"]), false, true)
	);
	assert!(!asked(&world, &laptop, year).1);
	world.delete(&mut laptop, nameless);
	assert_eq!(asked(&world, &laptop, empty), (names(&[]), false, false));
	world.delete(&mut laptop, project);
	assert_eq!(asked(&world, &laptop, project), (names(&[]), false, true));
	assert_eq!(asked(&world, &laptop, deploy), (names(&[]), false, true));
	// A file edited apart from the deletion brings its folder back.
	world.edit(&mut laptop, read_me, "edited");
	assert_eq!(asked(&world, &laptop, project), (names(&[]), true, true));
	world.delete(&mut laptop, statement);
	assert_eq!(asked(&world, &laptop, bank), (names(&[]), false, false));
}

#[test]
fn an_album_lists_the_files_it_shows_until_they_are_deleted() {
	let mut world = World::new("album");
	let mut laptop = Device::default();
	let top = world.top();
	let photos = world.folder(&mut laptop, "Photos", top);
	let album = world.folder(&mut laptop, "Album", top);
	let old = world.folder(&mut laptop, "Old", top);
	let [kept, taken_out, deleted, in_old] = [
		("kept", photos),
		("taken out", photos),
		("deleted", photos),
		("in old", old),
	]
	.map(|(name, home)| world.file(&mut laptop, name, home));
	for file in [kept, taken_out, deleted, in_old] {
		world.put(&mut laptop, file, ALSO_IN, Value::Reference(album));
	}
	let in_album = |world: &World, laptop: &Device| listing(world, laptop, album).also;
	let mut all = [kept, taken_out, deleted, in_old].map(|file| (file, Kind::File));
	all.sort();
	let mut shown = in_album(&world, &laptop);
	shown.sort();
	assert_eq!(shown, all);

	world.put(&mut laptop, taken_out, ALSO_IN, Value::Reference(top));
	world.delete(&mut laptop, deleted);
	world.delete(&mut laptop, old);
	assert_eq!(in_album(&world, &laptop), [(kept, Kind::File)]);
	// What is in the folder itself is listed there alone.
	world.move_to(&mut laptop, kept, album);
	let of_album = listing(&world, &laptop, album);
	assert_empty!(of_album.also);
	assert_eq!(of_album.names["kept"].files, [(kept, Kind::File)]);
}

#[test]
fn a_folder_of_other_records_alone_is_told_from_an_empty_one() {
	let mut world = World::new("records");
	let (mut laptop, mut desktop) = (Device::default(), Device::default());
	let top = world.top();
	let bank = world.folder(&mut laptop, "Bank", top);
	let cards = world.folder(&mut laptop, "Cards", bank);
	world.login(&mut laptop, bank);
	let in_cards = world.login(&mut laptop, cards);
	let with_file = world.folder(&mut laptop, "With a file", top);
	world.login(&mut laptop, with_file);
	let scan = world.file(&mut laptop, "scan", with_file);
	let with_empty = world.folder(&mut laptop, "With an empty folder", top);
	world.login(&mut laptop, with_empty);
	world.folder(&mut laptop, "Empty", with_empty);
	let of_records = |world: &World, device: &Device| -> Vec<String> {
		(world.contents(device, top).of_records.into_iter()).collect()
	};
	assert_eq!(of_records(&world, &laptop), ["Bank", "Bank/Cards"]);

	// A folder of the name made apart, such as on a disk, is shown as one with it, and empty.
	world.record_at(&mut desktop, 5000, vec![]);
	let made = world.folder(&mut desktop, "Bank", top);
	sync(&mut laptop, &mut desktop);
	assert_eq!(of_records(&world, &laptop), ["Bank/Cards"]);
	world.delete(&mut laptop, made);
	assert_eq!(of_records(&world, &laptop), ["Bank", "Bank/Cards"]);

	// The last file gone, only the login is left; and with the last login gone, nothing.
	world.delete(&mut laptop, scan);
	assert_eq!(
		of_records(&world, &laptop),
		["Bank", "Bank/Cards", "With a file"]
	);
	world.put(&mut laptop, in_cards, IN_FOLDER, Value::Reference(bank));
	assert_eq!(of_records(&world, &laptop), ["With a file"]);
	// One that holds only such folders is one too.
	let all = world.folder(&mut laptop, "Passwords", top);
	assert_eq!(of_records(&world, &laptop), ["With a file"]);
	world.move_to(&mut laptop, with_file, all);
	assert_eq!(
		of_records(&world, &laptop),
		["Passwords", "Passwords/With a file"]
	);
}
