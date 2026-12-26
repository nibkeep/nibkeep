//! Taking a folder of a space off a device: the copies go from its disk, and nothing goes from
//! the space ([technical design: places]).
//!
//! [technical design: places]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#151-places

use std::fs;

use nibkeep_node::{Library, MemberRole, NodeError, PlaceMode, TakenAway, pointer};
use nibkeep_testkit::{TestRng, assert_empty};

use crate::common::copies::{DESK, Devices, LAPTOP, new_folder, scratch, write_at};
use crate::common::{self, now};

const FILES: [(&str, &[u8]); 3] = [
	("a.txt", b"a\n"),
	("docs/b.txt", b"b\n"),
	("docs/deep/c.txt", b"c\n"),
];

impl Devices {
	fn try_take_away(&mut self, device: usize) -> Result<TakenAway, NodeError> {
		let at = self.tick();
		let library = &mut self.libraries[device];
		let personal = library.personal_space();
		library.take_away_place(personal, self.folder, at, &mut self.rng)
	}

	fn assert_has_no_place(&self, device: usize) {
		let library = &self.libraries[device];
		let status = library.place_status(library.personal_space(), self.folder);
		assert!(
			matches!(status, Err(NodeError::NoPlaceHere(_))),
			"{status:?}"
		);
	}

	/// Checks that every device still has all the files, by what the space holds.
	fn assert_space_holds_all(&mut self) {
		self.sync_all();
		for device in 0..self.libraries.len() {
			assert_eq!(self.tree_paths(device), FILES.map(|(path, _)| path));
		}
	}
}

#[test]
fn the_copies_go_from_the_disk_and_not_from_the_space() {
	for mode in [PlaceMode::Commits, PlaceMode::Live] {
		let mut devices = Devices::new(&format!("taken away, {mode:?}"), 2, &FILES);
		let at = devices.tick();
		let library = &mut devices.libraries[DESK];
		let personal = library.personal_space();
		(library.set_place_mode(personal, devices.folder, mode, at, &mut devices.rng))
			.expect("sets the mode");
		let taken = devices.try_take_away(DESK).expect("takes it away");
		let expected = TakenAway {
			directory: devices.roots[DESK].clone(),
			removed: FILES.len(),
			left: Vec::new(),
		};
		assert_eq!(taken, expected);
		assert_empty!(devices.files(DESK));
		devices.assert_has_no_place(DESK);
		devices.assert_space_holds_all();
		devices.update(LAPTOP);
		assert!(devices.is_file(LAPTOP, "docs/deep/c.txt"));
	}
}

#[test]
fn what_the_space_does_not_hold_stays() {
	let mut devices = Devices::new("taken away, others", 2, &FILES);
	devices.edit(LAPTOP, "docs/.nibignore", b"*.tmp\n");
	devices.sync_all();
	devices.update(DESK);
	devices.write(DESK, "docs/deep/left.tmp", b"the person's own\n");
	devices.make(DESK, "site/.git");
	devices.write(DESK, "site/index.html", b"<h1>\n");
	// Of a repository, the space holds a reference once it is committed.
	devices.commit(DESK);
	let taken = devices.try_take_away(DESK).expect("takes it away");
	assert_empty!(taken.left);
	assert!(!devices.holds(DESK, "a.txt"));
	assert!(!devices.holds(DESK, "docs/b.txt"));
	assert!(!devices.holds(DESK, "docs/deep/c.txt"));
	assert_eq!(
		devices.read(DESK, "docs/deep/left.tmp"),
		"the person's own\n"
	);
	assert_eq!(devices.read(DESK, "site/index.html"), "<h1>\n");
}

#[test]
fn it_is_refused_while_something_is_not_recorded() {
	let mut devices = Devices::new("taken away, refused", 2, &FILES);
	devices.write(DESK, "a.txt", b"edited\n");
	devices.delete(DESK, "docs/b.txt");
	devices.write(DESK, "new.txt", b"new\n");
	devices.make(DESK, "empty");
	let refused = devices.try_take_away(DESK).expect_err("it is refused");
	let NodeError::PlaceNotRecorded(paths) = refused else {
		panic!("{refused}");
	};
	assert_eq!(paths, ["a.txt", "docs/b.txt", "empty/", "new.txt"]);
	assert_eq!(devices.read(DESK, "a.txt"), "edited\n");
	assert_eq!(devices.read(DESK, "docs/deep/c.txt"), "c\n");
	devices.commit(DESK);
	// What came from elsewhere meanwhile keeps nothing here.
	devices.sync_all();
	devices.update(LAPTOP);
	devices.edit(LAPTOP, "a.txt", b"edited again\n");
	devices.sync_all();
	devices.try_take_away(DESK).expect("takes it away");
	assert_empty!(devices.files(DESK));
	devices.assert_has_no_place(DESK);
	devices.update(LAPTOP);
	assert_eq!(devices.read(LAPTOP, "a.txt"), "edited again\n");
	assert!(!devices.holds(LAPTOP, "docs/b.txt"));
}

#[test]
fn the_folder_can_have_a_place_again() {
	let mut devices = Devices::new("taken away, again", 2, &FILES);
	devices.try_take_away(DESK).expect("takes it away");
	let at = devices.tick();
	let root = devices.roots[DESK].clone();
	let library = &mut devices.libraries[DESK];
	let personal = library.personal_space();
	let now = nibkeep_node::FolderPoint::Now;
	let written = library
		.write_folder(personal, devices.folder, &root, now, at, &mut devices.rng)
		.expect("writes it again");
	assert_empty!(written.skipped);
	assert_eq!(devices.read(DESK, "docs/deep/c.txt"), "c\n");
	devices.assert_clean(DESK);
}

#[test]
fn the_file_that_names_the_library_goes_too() {
	let name = "taken away, pointer";
	let mut rng = TestRng::new(name);
	let home = scratch(name);
	let mut library = common::library_at(&home.join(".nib"), &mut rng);
	let root = scratch("taken away, pointer, place");
	write_at(&root, "a.txt", b"a\n");
	let personal = library.personal_space();
	let folder = library
		.start_place(personal, &root, None, now(), &mut rng)
		.expect("starts")
		.folder;
	let home = pointer::resolved_as_far_as_it_exists(home);
	pointer::settle(&root, &home, None).expect("writes the file");
	assert!(root.join(".nib").is_file());
	(library.take_away_place(personal, folder, now() + 1_000, &mut rng)).expect("takes it away");
	assert_eq!(fs::read_dir(&root).expect("lists").count(), 0);
	fs::remove_dir(&root).expect("nothing is left in it");
}

#[test]
fn a_viewer_takes_their_folder_away_and_nothing_of_the_space_goes() {
	let mut rng = TestRng::new("taken away, viewer");
	let mut olga = common::user_library("Olga", "laptop", &mut rng);
	let mut vera = common::user_library("Vera", "phone", &mut rng);
	let space = olga
		.create_space("Family", now() + 1_000, &mut rng)
		.expect("makes a space");
	common::invite_member(
		&mut olga,
		(space, MemberRole::Viewer),
		&mut vera,
		now() + 10_000,
	);
	let root = scratch("taken away, viewer, on Olga's");
	write_at(&root, "list.txt", b"list\n");
	let folder = olga
		.start_place(space, &root, Some("Start"), now() + 20_000, &mut rng)
		.expect("starts")
		.folder;
	let at = common::sync_rounds(&mut olga, &mut vera, now() + 21_000, 2) + 1_000;
	let copy = new_folder("taken away, viewer, on Vera's");
	let point = nibkeep_node::FolderPoint::Now;
	vera.write_folder(space, folder, &copy, point, at, &mut rng)
		.expect("clones");
	(vera.take_away_place(space, folder, at + 1_000, &mut rng)).expect("takes it away");
	assert_eq!(fs::read_dir(&copy).expect("lists").count(), 0);
	let has_place = |library: &Library| library.place_status(space, folder).is_ok();
	assert!(!has_place(&vera));
	common::sync_rounds(&mut olga, &mut vera, at + 2_000, 2);
	assert!(has_place(&olga));
	for library in [&olga, &vera] {
		let entries = library.folder_entries(space, folder).expect("lists");
		assert_eq!(entries.len(), 1);
	}
}
