//! The paths of what a folder holds: names, folders of one name, and several at one path.

use std::collections::BTreeMap;

use nibkeep_files::{Kind, LONGEST_PATH, NoPath};
use nibkeep_model::{Name, Operation, Value, fields};
use nibkeep_std::{FILE, FOLDER};

use crate::common::{Device, World, listed, sync};

#[test]
fn the_name_given_last_counts() {
	let mut world = World::new("last name");
	let (mut laptop, mut desktop) = (Device::default(), Device::default());
	let top = world.top();
	let file = world.file(&mut laptop, "draft", top);
	sync(&mut laptop, &mut desktop);
	world.rename(&mut laptop, file, "first");
	world.record_at(&mut desktop, 5000, vec![]);
	world.rename(&mut desktop, file, "second");
	sync(&mut laptop, &mut desktop);
	assert_eq!(world.current(&laptop, file, &fields::NAME).len(), 2);
	assert_eq!(world.paths(&laptop), ["second"]);
}

#[test]
fn folders_of_one_name_made_apart_are_shown_as_one() {
	let mut world = World::new("one name");
	let (mut laptop, mut desktop) = (Device::default(), Device::default());
	let top = world.top();
	let one = world.folder(&mut laptop, "Photos", top);
	let one_year = world.folder(&mut laptop, "2026", one);
	world.file(&mut laptop, "one", one_year);
	world.record_at(&mut desktop, 5000, vec![]);
	let other = world.folder(&mut desktop, "Photos", top);
	let other_year = world.folder(&mut desktop, "2026", other);
	world.file(&mut desktop, "other", other_year);
	sync(&mut laptop, &mut desktop);
	assert_eq!(
		world.paths(&laptop),
		[
			"Photos/",
			"Photos/2026/",
			"Photos/2026/one",
			"Photos/2026/other"
		]
	);
	// Either stands for both, wherever a place names one, and the first takes what is new.
	for (folders, holds) in [
		([one, other], ["2026/", "2026/one", "2026/other"].as_slice()),
		([one_year, other_year], &["one", "other"]),
	] {
		for folder in folders {
			let contents = world.contents(&desktop, folder);
			assert_eq!(contents.folders, folders);
			assert_eq!(listed(&contents), holds);
		}
	}
	// Renamed, one is a folder of its own again.
	world.rename(&mut laptop, other, "Pictures");
	assert_eq!(world.contents(&laptop, one).folders, [one]);
	assert_eq!(listed(&world.contents(&laptop, one)), ["2026/", "2026/one"]);
}

#[test]
fn a_path_leads_to_the_folder_that_is_there() {
	let mut world = World::new("folder at");
	let (mut laptop, mut desktop) = (Device::default(), Device::default());
	let top = world.top();
	let work = world.folder(&mut laptop, "Work", top);
	let site = world.folder(&mut laptop, "Se\u{301}rie", work);
	world.file(&mut laptop, "notes", work);
	let old = world.folder(&mut laptop, "Old", work);
	world.record_at(&mut desktop, 5000, vec![]);
	let other = world.folder(&mut desktop, "Work", top);
	let only_there = world.folder(&mut desktop, "Desktop", other);
	sync(&mut laptop, &mut desktop);
	world.delete(&mut laptop, old);
	for (path, folder) in [
		("Work", Some(work)),
		("Work/S\u{e9}rie", Some(site)),
		("Work/Se\u{301}rie", Some(site)),
		// Two folders of one name are one, with what both hold.
		("Work/Desktop", Some(only_there)),
		("Work/Old", None),
		("Work/notes", None),
		("work", None),
		("S\u{e9}rie", None),
		("Work//Desktop", None),
		("Work/../Work", None),
		("", None),
	] {
		assert_eq!(world.folder_at(&laptop, path), folder, "{path}");
	}
}

#[test]
fn every_folder_that_is_there_has_its_path() {
	let mut world = World::new("folder paths");
	let (mut laptop, mut desktop) = (Device::default(), Device::default());
	let top = world.top();
	let work = world.folder(&mut laptop, "Work", top);
	let source = world.folder(&mut laptop, "src", work);
	let home = world.folder(&mut laptop, "Home", top);
	let other_source = world.folder(&mut laptop, "src", home);
	let nameless = world.folder(&mut laptop, "..", home);
	let inside = world.folder(&mut laptop, "inside", nameless);
	world.file(&mut laptop, "notes", work);
	let old = world.folder(&mut laptop, "Old", top);
	let in_old = world.folder(&mut laptop, "2025", old);
	let kept = world.folder(&mut laptop, "Kept", top);
	let in_kept = world.folder(&mut laptop, "2026", kept);
	sync(&mut laptop, &mut desktop);
	// A folder of the same name and place, made apart, is shown as one with the first.
	world.record_at(&mut desktop, 5000, vec![]);
	let twin = world.folder(&mut desktop, "Work", top);
	// Deleted folders go with those in them, but one in which something new came apart.
	world.delete(&mut laptop, old);
	world.delete(&mut laptop, kept);
	world.file(&mut desktop, "new", in_kept);
	sync(&mut laptop, &mut desktop);
	let path = |path: &str| Some(path.to_owned());
	let paths = BTreeMap::from([
		(work, path("Work")),
		(twin, path("Work")),
		(source, path("Work/src")),
		(home, path("Home")),
		(other_source, path("Home/src")),
		(nameless, None),
		(inside, None),
		(kept, path("Kept")),
		(in_kept, path("Kept/2026")),
	]);
	assert_eq!(world.folder_paths(&laptop), paths);
	assert_eq!(world.folder_paths(&desktop), paths);
	assert!(!paths.contains_key(&old) && !paths.contains_key(&in_old));
}

#[test]
fn a_deleted_folder_is_shown_with_no_other_of_its_name() {
	let mut world = World::new("a deleted one");
	let mut laptop = Device::default();
	let top = world.top();
	let old = world.folder(&mut laptop, "Photos", top);
	world.file(&mut laptop, "old", old);
	world.delete(&mut laptop, old);
	let new = world.folder(&mut laptop, "Photos", top);
	world.file(&mut laptop, "new", new);
	assert_eq!(world.paths(&laptop), ["Photos/", "Photos/new"]);
	let contents = world.contents(&laptop, new);
	assert_eq!((contents.folders, contents.deleted), (vec![new], false));
	let contents = world.contents(&laptop, old);
	assert_eq!((contents.folders, contents.deleted), (vec![old], true));
	assert!(contents.paths.is_empty());
	assert_eq!(contents.taken.keys().collect::<Vec<_>>(), ["old"]);
}

#[test]
fn names_are_compared_in_composed_form() {
	let mut world = World::new("composed");
	let mut laptop = Device::default();
	let top = world.top();
	let composed = world.folder(&mut laptop, "\u{e9}t\u{e9}", top);
	let decomposed = world.folder(&mut laptop, "e\u{301}te\u{301}", top);
	let contents = world.contents(&laptop, top);
	assert_eq!(listed(&contents), ["\u{e9}t\u{e9}/"]);
	assert_eq!(
		contents.paths["\u{e9}t\u{e9}"].folders,
		[composed, decomposed]
	);
}

#[test]
fn what_is_at_one_path_is_ordered_by_who_came_first() {
	let mut world = World::new("one path");
	let mut laptop = Device::default();
	let top = world.top();
	let first = world.file(&mut laptop, "same", top);
	let second = world.file(&mut laptop, "same", top);
	let folder = world.folder(&mut laptop, "same", top);
	world.edit(&mut laptop, first, "edited later");
	let contents = world.contents(&laptop, top);
	let at = &contents.paths["same"];
	assert_eq!(at.folders, [folder]);
	assert_eq!(at.files, [(first, Kind::File), (second, Kind::File)]);
}

#[test]
fn what_no_path_can_hold_is_listed_apart() {
	let mut world = World::new("no path");
	let mut laptop = Device::default();
	let top = world.top();
	let mut apart = Vec::new();
	for name in [".", "..", "a/b", "a\0b"] {
		apart.push((world.file(&mut laptop, name, top), NoPath::Name));
	}
	let empty = world.file(&mut laptop, "empty", top);
	world.put(&mut laptop, empty, fields::NAME, Value::Text(String::new()));
	apart.push((empty, NoPath::Name));
	let unnamed = world.entity();
	let kind = world.statement(unnamed, fields::TYPE, Value::Text(FILE.to_string()));
	world.record(&mut laptop, vec![Operation::assert(kind)]);
	apart.push((unnamed, NoPath::Name));
	// A folder without a path is listed, not what is in it, which is found in the folder.
	let folder = world.folder(&mut laptop, "..", top);
	apart.push((folder, NoPath::Name));
	let inside = world.folder(&mut laptop, "inside", folder);
	world.file(&mut laptop, "file", inside);
	let contents = world.contents(&laptop, top);
	assert_eq!(contents.apart, apart);
	assert!(contents.paths.is_empty());
	assert_eq!(
		listed(&world.contents(&laptop, folder)),
		["inside/", "inside/file"]
	);
	// Deleted, it is there while something in it is.
	let mut desktop = laptop.clone();
	world.delete(&mut laptop, folder);
	assert_eq!(world.contents(&laptop, top).apart, apart[..6]);
	world.file(&mut desktop, "new", inside);
	sync(&mut laptop, &mut desktop);
	assert_eq!(world.contents(&laptop, top).apart, apart);
}

#[test]
fn what_would_have_too_long_a_path_is_listed_apart() {
	let mut world = World::new("long paths");
	let mut laptop = Device::default();
	let top = world.top();
	let name = "n".repeat(LONGEST_PATH - 5);
	let folder = world.folder(&mut laptop, &name, top);
	world.file(&mut laptop, "four", folder);
	let five = world.file(&mut laptop, "fiver", folder);
	let below = world.folder(&mut laptop, "sub", folder);
	let deeper = world.file(&mut laptop, "f", below);
	// Its bytes count in composed form, in which it is a path.
	let whole = world.file(&mut laptop, &"e\u{301}".repeat(LONGEST_PATH / 2), top);
	let longer = world.file(&mut laptop, &"x".repeat(LONGEST_PATH + 1), top);
	let contents = world.contents(&laptop, top);
	let apart = [five, deeper, longer].map(|entity| (entity, NoPath::Length));
	assert_eq!(contents.apart, apart);
	assert_eq!(contents.paths.len(), 4);
	assert_eq!(
		contents.paths[&"é".repeat(LONGEST_PATH / 2)].files[0].0,
		whole
	);
	// From the folder itself, their paths are short.
	assert_eq!(
		listed(&world.contents(&laptop, folder)),
		["fiver", "four", "sub/", "sub/f"]
	);
	// The folders in one with too long a name have no path from the top either.
	let huge = world.folder(&mut laptop, &"h".repeat(1_000_000), top);
	let inside = world.folder(&mut laptop, "inside", huge);
	for n in 0..300 {
		world.file(&mut laptop, &format!("{n}"), inside);
	}
	let contents = world.contents(&laptop, top);
	assert_eq!(contents.apart.last(), Some(&(huge, NoPath::Length)));
	assert_eq!(contents.paths.len(), 4);
	let paths = world.folder_paths(&laptop);
	assert_eq!((&paths[&huge], &paths[&inside]), (&None, &None));
}

#[test]
fn a_name_given_as_text_is_a_name() {
	let mut world = World::new("text");
	let mut laptop = Device::default();
	let top = world.top();
	let folder = world.make(&mut laptop, &FOLDER, "folder", top);
	world.put(
		&mut laptop,
		folder,
		fields::NAME,
		Value::Text("as text".to_owned()),
	);
	assert_eq!(world.paths(&laptop), ["as text/"]);
	let name = Name::new("full").with_part("std.given", "part");
	world.put(&mut laptop, folder, fields::NAME, Value::Name(name));
	assert_eq!(world.paths(&laptop), ["full/"]);
}
