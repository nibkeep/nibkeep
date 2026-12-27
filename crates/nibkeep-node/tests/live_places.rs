//! Live places while a program holds the sync role ([technical design: live places]): it keeps
//! them in step by itself, with nobody asking.
//!
//! [technical design: live places]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#154-live-places

use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use image::ImageFormat;
use nibkeep_base::EntityId;
use nibkeep_node::{Closed, FolderPoint, Held, LivePass, NodeError, Pace, PlaceMode};
use nibkeep_testkit::TestRng;

use crate::common::copies::{new_folder, scratch, write_at};
use crate::common::{self, library, now};
use crate::place_saves::{expected, texts};
use crate::role::{
	Stops, clock, endpoint, free_port, laptop_and_desk, run_holder_telling, wait_until,
};
use crate::thumbnails::picture;

/// Sets how the place of `folder` keeps in step.
fn set_mode(closed: &Closed, folder: EntityId, mode: PlaceMode, rng: &mut TestRng) {
	let mut library = closed.open().expect("opens");
	let personal = library.personal_space();
	library
		.set_place_mode(personal, folder, mode, clock(), rng)
		.expect("sets the mode");
}

/// Saves a file as a program does.
fn save(root: &Path, path: &str, content: &[u8]) {
	let path = root.join(path);
	fs::create_dir_all(path.parent().expect("a folder")).expect("makes folders");
	fs::write(path, content).expect("saves");
}

/// Whether the file at `path` of `root` holds `content`.
fn holds(root: &Path, path: &str, content: &[u8]) -> bool {
	fs::read(root.join(path)).is_ok_and(|bytes| bytes == content)
}

#[test]
fn live_folders_of_two_devices_follow_each_other_while_their_holders_run() {
	let mut rng = TestRng::new("live holders");
	let (laptop, desk) = laptop_and_desk("live holders");
	let here = scratch("live holders, on the laptop");
	write_at(&here, "plan.md", b"the plan\n");
	let there = new_folder("live holders, on the desk");
	let folder = {
		let mut laptops = laptop.open().expect("opens");
		let mut desks = desk.open().expect("opens");
		let personal = laptops.personal_space();
		let folder = laptops
			.start_place(personal, &here, Some("Start"), now() + 60_000, &mut rng)
			.expect("starts")
			.folder;
		let (first, second) =
			common::sync_in_memory(&mut desks, &mut laptops, now() + 70_000, (1, 0));
		first.expect("syncs");
		second.expect("syncs");
		let at = now() + 80_000;
		desks
			.write_folder(personal, folder, &there, FolderPoint::Now, at, &mut rng)
			.expect("clones");
		folder
	};
	set_mode(&laptop, folder, PlaceMode::Live, &mut rng);
	set_mode(&desk, folder, PlaceMode::Live, &mut rng);
	let ports = [free_port(), free_port()];
	let ends = [endpoint(&laptop), endpoint(&desk)];
	let stop = AtomicBool::new(false);
	let tells_writers = cfg!(any(windows, target_os = "linux"));
	let told = Mutex::new(Vec::new());
	std::thread::scope(|scope| {
		let _stops = Stops(&stop);
		scope.spawn(|| {
			let other = Some((ends[1], ports[1]));
			run_holder_telling(
				&laptop,
				(ports[0], other),
				Pace::DEFAULT,
				&stop,
				&mut |held| {
					if let Held::KeptInStep(pass) = held {
						told.lock().expect("locks").push(pass);
					}
				},
			);
		});
		scope.spawn(|| {
			let other = Some((ends[0], ports[0]));
			run_holder_telling(&desk, (ports[1], other), Pace::DEFAULT, &stop, &mut |_| {});
		});
		// A file saved in one is soon in the other, and an edit of it there comes back.
		save(&here, "in/notes.md", b"one\n");
		wait_until("the new file on the desk", || {
			holds(&there, "in/notes.md", b"one\n")
		});
		save(&there, "in/notes.md", b"one\ntwo\n");
		wait_until("the edit on the laptop", || {
			holds(&here, "in/notes.md", b"one\ntwo\n")
		});
		// One that a program keeps open for writing waits until it is closed, while others go.
		let mut film = fs::File::create(here.join("film.mp4")).expect("creates");
		film.write_all(b"the first part, ").expect("writes");
		fs::remove_file(here.join("plan.md")).expect("deletes");
		wait_until("the deletion on the desk", || {
			!there.join("plan.md").exists()
		});
		if tells_writers {
			std::thread::sleep(Duration::from_secs(3));
			assert!(!there.join("film.mp4").exists());
		}
		film.write_all(b"and the last").expect("writes");
		drop(film);
		wait_until("the film on the desk", || {
			holds(&there, "film.mp4", b"the first part, and the last")
		});
	});
	// The program was told of each file once, but of the film for each part where the system does
	// not tell that it was still written.
	let told = told.into_inner().expect("locks");
	let mut recorded: Vec<String> = Vec::new();
	for pass in told {
		assert_eq!(pass.folder, folder);
		let kept = pass.passed.expect("passes");
		let paths = kept.recorded.into_iter().map(|change| change.path);
		recorded.extend(paths.filter(|path| !path.ends_with('/')));
	}
	recorded.sort();
	if !tells_writers {
		recorded.dedup();
	}
	assert_eq!(recorded, ["film.mp4", "in/notes.md", "plan.md"]);
}

#[test]
fn a_holder_with_no_other_device_keeps_a_folder_in_step_from_when_it_is_made_live() {
	let mut rng = TestRng::new("live alone");
	let (_, mut alone) = library("live alone", &mut rng);
	let root = scratch("live alone, folder");
	write_at(&root, "a.md", b"a\n");
	let personal = alone.personal_space();
	let folder = alone
		.start_place(personal, &root, Some("Start"), now() + 60_000, &mut rng)
		.expect("starts")
		.folder;
	let alone = alone.close();
	let is_recorded = || {
		let library = alone.open().expect("opens");
		let status = library.place_status(personal, folder).expect("reads");
		status.changes.is_empty()
	};
	let saves = || {
		let library = alone.open().expect("opens");
		texts(&library, folder)
	};
	assert!(alone.open().expect("opens").has_places().expect("reads"));
	let stop = AtomicBool::new(false);
	let failed = Mutex::new(Vec::new());
	std::thread::scope(|scope| {
		let _stops = Stops(&stop);
		scope.spawn(|| {
			let port = (free_port(), None);
			run_holder_telling(&alone, port, Pace::DEFAULT, &stop, &mut |held| {
				if let Held::KeptInStep(LivePass {
					passed: Err(error), ..
				}) = held
				{
					failed.lock().expect("locks").push(error);
				}
			});
		});
		// By commits, nothing is recorded unasked, but each save is kept on the device.
		save(&root, "a.md", b"a, edited\n");
		let kept = expected(&[("a.md", "a, edited\n", false)]);
		wait_until("the save of the edit", || saves() == kept);
		save(&root, "a.md", b"a, edited again\n");
		wait_until("the next save", || saves().len() == 2);
		assert!(!is_recorded());
		set_mode(&alone, folder, PlaceMode::Live, &mut rng);
		wait_until("the edit from before", is_recorded);
		// A version holds the last, and the one before it stays.
		let past = expected(&[("a.md", "a, edited\n", true)]);
		wait_until("the save that is past", || saves() == past);
		save(&root, "b.md", b"b\n");
		let photo = picture(800, 600, [220, 30, 30], ImageFormat::Jpeg);
		save(&root, "in/beach.jpg", &photo);
		wait_until("a new file", is_recorded);
		// The picture gets its thumbnail, made by the holder.
		wait_until("the thumbnail", || {
			let library = alone.open().expect("opens");
			let counts = library.thumbnail_counts(personal).expect("counts");
			(counts.pictures, counts.with) == (1, 1)
		});
		// While its folder is away, as one on a drive, nothing counts as deleted, and that is
		// told once.
		let away = root.with_extension("away");
		fs::rename(&root, &away).expect("takes it away");
		wait_until("the folder that is away", || {
			!failed.lock().expect("locks").is_empty()
		});
		std::thread::sleep(Duration::from_secs(3));
		fs::rename(&away, &root).expect("puts it back");
		assert!(is_recorded());
		set_mode(&alone, folder, PlaceMode::Commits, &mut rng);
		// A pass begun before may still end.
		std::thread::sleep(Duration::from_secs(1));
		save(&root, "c.md", b"c\n");
		std::thread::sleep(Duration::from_secs(4));
		assert!(!is_recorded());
	});
	let failed = failed.into_inner().expect("locks");
	assert!(matches!(&*failed, [NodeError::PlaceGone(_)]), "{failed:?}");
}
