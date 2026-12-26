//! Photos and videos in places: what they say of themselves is recorded with them, and their
//! thumbnails are made afterwards ([technical design: thumbnails]).
//!
//! [technical design: thumbnails]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#98-thumbnails

use std::fs;

use image::ImageFormat;
use nibkeep_base::EntityId;
use nibkeep_model::{FieldName, Value};
use nibkeep_node::{
	AddedFile, Commit, Dating, Edit, Keeping, KeptInStep, PlaceMode, Thumbnail, Thumbnailer,
	ThumbnailsMade,
};
use nibkeep_std::{
	CAMERA_MODEL, FILE, HEIGHT, LATITUDE, LONGITUDE, PHOTO, SECRET_FILE, TAKEN, VIDEO, WIDTH,
};
use nibkeep_testkit::assert_empty;
use nibkeep_testkit::media::{Photo, Video};

use crate::common::copies::{DESK, Devices, LAPTOP, scratch, write_at};
use crate::common::this_day;
use crate::thumbnails::{decoders, picture};

fn midsummer() -> Photo<'static> {
	Photo {
		make: "Apple",
		model: "iPhone 12 Pro",
		taken: "2020:06:19 21:04:00",
		offset: Some("+02:00"),
		size: (4032, 3024),
		orientation: None,
		place: Some(([60, 57, 0], [14, 57, 0])),
	}
}

fn first_steps() -> Vec<u8> {
	Video {
		created: Some(1_577_208_600),
		duration_millis: 12_345,
		size: (1920, 1080),
	}
	.mp4()
}

/// The current values of a field of the file at a path of the folder.
fn values(devices: &Devices, device: usize, path: &str, field: &FieldName) -> Vec<Value> {
	values_of(devices, device, devices.entity(device, path), field)
}

fn values_of(devices: &Devices, device: usize, file: EntityId, field: &FieldName) -> Vec<Value> {
	let library = &devices.libraries[device];
	(library.entity(library.personal_space(), file, this_day()))
		.expect("reads")
		.expect("the entity")
		.fields
		.into_iter()
		.filter(|shown| shown.field == *field)
		.flat_map(|shown| shown.values.into_iter().map(|value| value.value))
		.collect()
}

fn types(devices: &Devices, path: &str) -> Vec<nibkeep_model::TypeName> {
	let library = &devices.libraries[LAPTOP];
	let file = devices.entity(LAPTOP, path);
	let view = library.entity(library.personal_space(), file, this_day());
	view.expect("reads").expect("the entity").types
}

fn taken(devices: &Devices, path: &str) -> String {
	match &*values(devices, LAPTOP, path, &TAKEN) {
		[Value::Date(taken)] => taken.to_string(),
		other => panic!("{other:?}"),
	}
}

fn set_live(devices: &mut Devices, device: usize) {
	let at = devices.tick();
	let library = &mut devices.libraries[device];
	let personal = library.personal_space();
	library
		.set_place_mode(
			personal,
			devices.folder,
			PlaceMode::Live,
			at,
			&mut devices.rng,
		)
		.expect("sets it live");
}

fn pass(devices: &mut Devices, device: usize) -> KeptInStep {
	let at = devices.tick();
	let library = &mut devices.libraries[device];
	let personal = library.personal_space();
	library
		.keep_in_step(
			personal,
			devices.folder,
			Keeping::new(),
			at,
			&mut devices.rng,
		)
		.expect("keeps in step")
}

fn edit(devices: &mut Devices, path: &str, edits: Vec<Edit>) {
	let file = devices.entity(LAPTOP, path);
	let at = devices.tick();
	let library = &mut devices.libraries[LAPTOP];
	let personal = library.personal_space();
	library
		.edit_entity(
			personal,
			file,
			edits,
			&Dating::on(this_day()),
			at,
			&mut devices.rng,
		)
		.expect("edits");
}

fn make_waiting(devices: &mut Devices, device: usize) -> ThumbnailsMade {
	let at = devices.tick();
	devices.libraries[device]
		.make_waiting_thumbnails((&|| at, &|| false), &mut devices.rng)
		.expect("makes them")
}

fn wait(devices: &Devices, device: usize) -> bool {
	devices.libraries[device].pictures_wait().expect("reads")
}

#[test]
fn a_photo_says_when_and_where_it_was_taken_however_the_folder_keeps_in_step() {
	for live in [false, true] {
		let mut devices = Devices::new(&format!("facts, {live}"), 1, &[("a.txt", b"a\n")]);
		if live {
			set_live(&mut devices, LAPTOP);
		}
		devices.write(LAPTOP, "in/lake.jpg", &midsummer().jpeg());
		devices.write(LAPTOP, "steps.mp4", &first_steps());
		devices.write(LAPTOP, "b.txt", b"b\n");
		// One that ends in the middle of what it says.
		devices.write(LAPTOP, "cut.jpg", &midsummer().jpeg()[..24]);
		if live {
			pass(&mut devices, LAPTOP);
		} else {
			devices.commit(LAPTOP);
		}
		devices.assert_clean(LAPTOP);
		assert_eq!(types(&devices, "in/lake.jpg"), [FILE, PHOTO]);
		assert_eq!(taken(&devices, "in/lake.jpg"), "2020-06-19T21:04:00+02");
		for (field, value) in [
			(CAMERA_MODEL, Value::Text("iPhone 12 Pro".to_owned())),
			(WIDTH, Value::Integer(4032)),
			(HEIGHT, Value::Integer(3024)),
			(
				LATITUDE,
				Value::Decimal("60.950000".parse().expect("a decimal")),
			),
		] {
			assert_eq!(values(&devices, LAPTOP, "in/lake.jpg", &field), [value]);
		}
		assert_eq!(types(&devices, "steps.mp4"), [FILE, VIDEO]);
		assert_eq!(
			values(&devices, LAPTOP, "steps.mp4", &WIDTH),
			[Value::Integer(1920)]
		);
		for path in ["b.txt", "cut.jpg"] {
			assert_eq!(types(&devices, path), [FILE], "{path}");
			assert_empty!(values(&devices, LAPTOP, path, &TAKEN));
		}
	}
}

#[test]
fn a_new_version_of_a_photo_brings_what_is_new_and_no_value_that_the_person_replaced() {
	let mut devices = Devices::new("facts again", 1, &[("lake.jpg", &midsummer().jpeg())]);
	set_live(&mut devices, LAPTOP);
	let corrected = Value::Date("2019-06-21".parse().expect("a date"));
	edit(
		&mut devices,
		"lake.jpg",
		vec![
			Edit::Set(TAKEN, vec![corrected]),
			Edit::Set(LATITUDE, Vec::new()),
			Edit::Set(LONGITUDE, Vec::new()),
		],
	);
	// Cut to a square, by a program that keeps what the photo says of itself.
	let square = Photo {
		size: (3024, 3024),
		..midsummer()
	};
	devices.write(LAPTOP, "lake.jpg", &square.jpeg());
	pass(&mut devices, LAPTOP);
	assert_eq!(
		values(&devices, LAPTOP, "lake.jpg", &WIDTH),
		[Value::Integer(3024)]
	);
	assert_eq!(taken(&devices, "lake.jpg"), "2019-06-21");
	assert_empty!(values(&devices, LAPTOP, "lake.jpg", &LATITUDE));
	// Back to its size, which it had before.
	devices.write(LAPTOP, "lake.jpg", &midsummer().jpeg());
	pass(&mut devices, LAPTOP);
	assert_eq!(
		values(&devices, LAPTOP, "lake.jpg", &WIDTH),
		[Value::Integer(4032)]
	);
	// The camera's clock was wrong, which a program put right in the photo.
	let right = Photo {
		taken: "2020:06:19 22:04:00",
		..midsummer()
	};
	devices.write(LAPTOP, "lake.jpg", &right.jpeg());
	pass(&mut devices, LAPTOP);
	assert_eq!(taken(&devices, "lake.jpg"), "2020-06-19T22:04:00+02");
	// What a version does not say stays.
	devices.write(
		LAPTOP,
		"lake.jpg",
		&picture(64, 48, [9, 9, 220], ImageFormat::Jpeg),
	);
	pass(&mut devices, LAPTOP);
	assert_eq!(taken(&devices, "lake.jpg"), "2020-06-19T22:04:00+02");
	assert_eq!(types(&devices, "lake.jpg"), [FILE, PHOTO]);
}

#[test]
fn a_photo_made_secret_says_nothing_of_itself_in_the_open() {
	let photo = midsummer().jpeg();
	let mut devices = Devices::with_secrets("facts secret", 1, &[("passport.jpg", &photo)]);
	let open = devices.entity(LAPTOP, "passport.jpg");
	devices.write(LAPTOP, "visa.jpg", &photo);
	let secret = vec!["passport.jpg".to_owned(), "visa.jpg".to_owned()];
	let committed = devices.try_commit(LAPTOP, &Commit::new(None).with_secret(secret));
	assert_eq!(committed.expect("commits").made_secret, [open]);
	for path in ["passport.jpg", "visa.jpg"] {
		assert_eq!(types(&devices, path), [SECRET_FILE]);
		for field in [TAKEN, LATITUDE, WIDTH] {
			assert_empty!(values(&devices, LAPTOP, path, &field));
		}
	}
	// The ordinary file that it was goes with what it said, once the person agrees.
	let at = devices.tick();
	let library = &mut devices.libraries[LAPTOP];
	let personal = library.personal_space();
	library
		.purge_made_secret(personal, open, at, &mut devices.rng)
		.expect("purges");
	let history = (library.history(personal, open, None)).expect("reads");
	let told = format!("{history:?}");
	assert!(!told.contains("iPhone"), "{told}");
	assert!(!told.contains("60.95"), "{told}");
}

#[test]
fn pictures_that_a_folder_records_get_their_thumbnails_afterwards() {
	let sea = picture(2000, 1500, [220, 30, 30], ImageFormat::Png);
	let mut devices = Devices::new("thumbnails", 2, &[("sea.png", &sea), ("a.txt", b"a\n")]);
	// They wait for a program that reads pictures, on the device that recorded them alone.
	assert_eq!(
		make_waiting(&mut devices, LAPTOP),
		ThumbnailsMade::default()
	);
	assert!(wait(&devices, LAPTOP));
	assert!(!wait(&devices, DESK));
	for device in [LAPTOP, DESK] {
		devices.libraries[device].make_thumbnails_with(decoders());
	}
	let made = |made: usize, unreadable: usize| ThumbnailsMade {
		made,
		unreadable,
		..ThumbnailsMade::default()
	};
	assert_eq!(make_waiting(&mut devices, LAPTOP), made(1, 0));
	assert!(!wait(&devices, LAPTOP));
	set_live(&mut devices, LAPTOP);
	devices.write(
		LAPTOP,
		"in/beach.jpg",
		&picture(900, 600, [30, 220, 30], ImageFormat::Jpeg),
	);
	// One that is none is tried once.
	devices.write(LAPTOP, "broken.png", b"\x89PNG\r\n\x1a\nand no more");
	pass(&mut devices, LAPTOP);
	assert_eq!(make_waiting(&mut devices, LAPTOP), made(1, 1));
	assert_eq!(
		make_waiting(&mut devices, LAPTOP),
		ThumbnailsMade::default()
	);
	// The other device shows them, and makes none.
	devices.sync_all();
	devices.update(DESK);
	assert!(!wait(&devices, DESK));
	for path in ["sea.png", "in/beach.jpg"] {
		let library = &devices.libraries[DESK];
		let shown = library.thumbnail(library.personal_space(), devices.entity(DESK, path));
		assert!(shown.expect("reads").is_some_and(|shown| shown.held));
	}
}

/// A thumbnailer that ends the program, as a decoder may that a picture leads to take all
/// memory.
struct Ends;

impl Thumbnailer for Ends {
	fn made_with(&self) -> &'static str {
		"ends 1"
	}

	fn reads(&self, _: &str) -> bool {
		panic!("the program ended");
	}

	fn make(&self, _: &[u8]) -> Option<Thumbnail> {
		None
	}
}

#[test]
fn a_picture_that_ends_the_program_is_not_tried_again() {
	let sea = picture(200, 150, [220, 30, 30], ImageFormat::Png);
	let mut devices = Devices::new("thumbnails, ends", 1, &[("sea.png", &sea)]);
	devices.libraries[LAPTOP].make_thumbnails_with(std::sync::Arc::new(Ends));
	let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
		make_waiting(&mut devices, LAPTOP)
	}));
	assert!(ended.is_err());
	devices.reopen(LAPTOP);
	assert!(!wait(&devices, LAPTOP));
	// The person can still ask for it.
	let library = &mut devices.libraries[LAPTOP];
	library.make_thumbnails_with(decoders());
	let missing = library.missing_thumbnails(library.personal_space());
	assert_eq!(missing.expect("lists").len(), 1);
}

#[test]
fn a_file_added_that_a_live_folder_holds_is_that_file_and_one_that_commits_keep_is_not() {
	for live in [false, true] {
		let photo = midsummer().jpeg();
		let name = format!("added, {live}");
		let mut devices = Devices::new(&name, 1, &[("lake.jpg", &photo)]);
		if live {
			set_live(&mut devices, LAPTOP);
		}
		let camera = scratch(&format!("{name}, camera"));
		write_at(&camera, "IMG_1.JPG", &photo);
		let at = devices.tick();
		let library = &mut devices.libraries[LAPTOP];
		let personal = library.personal_space();
		let added: AddedFile = library
			.add_file(personal, &camera.join("IMG_1.JPG"), at, &mut devices.rng)
			.expect("adds");
		assert_eq!(added.known, live);
		assert_eq!(added.file == devices.entity(LAPTOP, "lake.jpg"), live);
		fs::remove_dir_all(&camera).expect("removes");
	}
}
