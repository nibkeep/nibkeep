//! What programs saved in the folders of places, kept on the device alone: each save comes
//! back as it was, those of one file share their text, and what goes leaves nothing.

use std::collections::BTreeSet;
use std::fs;
use std::io::{Cursor, Read};
use std::path::PathBuf;

use nibkeep_base::{EntityId, Hash, SpaceId};
use nibkeep_crypto::rand_core::Rng;
use nibkeep_store::{Kept, Looks, PackWhen, Save, SaveId, Saved, Saves, StoreError, ToKeep};
use nibkeep_testkit::TestRng;

const NO_LIMIT: u64 = u64::MAX;

const DUE: PackWhen = PackWhen::OnceDue { most: NO_LIMIT };

/// A device with a place whose files are saved.
struct Device {
	root: PathBuf,
	saves: Saves,
	rng: TestRng,
	space: SpaceId,
	folder: EntityId,
	/// When the last save was made, which also numbers its looks.
	now: u64,
}

impl Device {
	fn new(name: &str) -> Self {
		let root =
			nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), &format!("saves-{name}"));
		let mut rng = TestRng::new(name);
		let saves = Saves::open(&root, &TestRng::new("saves key").key()).expect("opens");
		Self {
			root,
			saves,
			space: SpaceId::random(&mut rng),
			folder: EntityId::random(&mut rng),
			rng,
			now: 1_000,
		}
	}

	fn next<'a>(&mut self, path: &'a str) -> ToKeep<'a> {
		self.now += 1;
		ToKeep {
			space: self.space,
			folder: self.folder,
			path,
			entity: None,
			executable: false,
			looks: Looks {
				size: self.now,
				modified: Some(1),
				read_at: 2,
			},
			from: &[],
			kept_at: self.now,
		}
	}

	fn try_keep(&mut self, path: &str, content: &[u8], most: u64) -> Result<Kept, StoreError> {
		let to_keep = self.next(path);
		let rng = &mut self.rng;
		self.saves
			.change(|keeping| keeping.keep(&to_keep, &mut Cursor::new(content), most, rng))
	}

	fn keep(&mut self, path: &str, content: &[u8]) -> SaveId {
		match self.try_keep(path, content, NO_LIMIT).expect("keeps") {
			Kept::New(id) | Kept::Same(id) => id,
			Kept::NoRoom => panic!("there is no limit"),
		}
	}

	fn pack(&mut self, path: &str, when: PackWhen) -> bool {
		let (folder, rng) = (self.folder, &mut self.rng);
		(self.saves)
			.change(|keeping| keeping.pack((folder, path), when, rng))
			.expect("packs")
	}

	fn list(&self) -> Vec<Save> {
		self.saves.of_folder(self.folder).expect("lists")
	}

	fn read(&self, save: &Save) -> Vec<u8> {
		let Saved::File { content, length } = &save.saved else {
			panic!("a file");
		};
		let mut reader = (self.saves.open_content(content))
			.expect("opens")
			.expect("is there");
		let mut bytes = Vec::new();
		reader.read_to_end(&mut bytes).expect("reads");
		assert_eq!(bytes.len() as u64, *length);
		bytes
	}

	fn taken(&self) -> u64 {
		self.saves.taken().expect("counts")
	}

	/// The files that hold large contents.
	fn files(&self) -> usize {
		fs::read_dir(self.root.join("saves")).map_or(0, Iterator::count)
	}
}

/// Text of some lines that differ, with none that repeats.
fn lines(rng: &mut TestRng, count: usize) -> Vec<String> {
	(0..count)
		.map(|n| {
			format!(
				"line {n} says {:016x} and {:016x}\n",
				rng.next_u64(),
				rng.next_u64()
			)
		})
		.collect()
}

fn noise(rng: &mut TestRng, length: usize) -> Vec<u8> {
	let mut bytes = vec![0; length];
	rng.fill_bytes(&mut bytes);
	bytes
}

#[test]
fn a_save_comes_back_as_it_was() {
	let mut device = Device::new("comes back");
	let first = device.keep("notes/plan.md", b"one\n");
	let second = device.keep("notes/plan.md", b"one\ntwo\n");
	let empty = device.keep("empty", b"");
	let list = device.list();
	let ids: Vec<SaveId> = list.iter().map(|save| save.id).collect();
	assert_eq!(ids, [empty, second, first], "the newest first");
	assert_eq!(device.read(&list[2]), b"one\n");
	assert_eq!(device.read(&list[1]), b"one\ntwo\n");
	assert_eq!(device.read(&list[0]), b"");
	assert_eq!(list[1].path, "notes/plan.md");
	assert_eq!(list[1].kept_at, 1_002);
	assert!(!list[1].is_past);
	assert_eq!(
		device.saves.get(second).expect("reads"),
		Some(list[1].clone())
	);
	assert_eq!(second.to_string().parse(), Ok(second));
}

#[test]
fn the_same_content_again_is_the_same_save_with_new_looks() {
	let mut device = Device::new("same again");
	let first = device.keep("a", b"text");
	assert!(matches!(
		device.try_keep("a", b"text", NO_LIMIT),
		Ok(Kept::Same(id)) if id == first
	));
	let list = device.list();
	assert_eq!(list.len(), 1);
	assert_eq!(list[0].looks.size, 1_002);
	assert_eq!(
		list[0].kept_at, 1_001,
		"it was saved when it was first seen"
	);
	// One that comes back later is a save of its own.
	device.keep("a", b"other");
	device.keep("a", b"text");
	assert_eq!(device.list().len(), 3);
	// And so is the same content at another path.
	device.keep("b", b"text");
	assert_eq!(device.list().len(), 4);
}

#[test]
fn nothing_of_a_save_is_on_the_disk_in_plain() {
	let mut device = Device::new("in plain");
	let marker = b"a marker that must not be on the disk";
	device.keep("small", marker);
	let mut large = noise(&mut device.rng, 3 << 20);
	large.extend(marker);
	device.keep("large", &large);
	assert_eq!(device.files(), 1, "a large content is a file");
	let mut paths = vec![device.root.clone()];
	while let Some(path) = paths.pop() {
		if path.is_dir() {
			paths.extend(
				fs::read_dir(&path)
					.expect("lists")
					.map(|at| at.expect("reads").path()),
			);
		} else {
			let bytes = fs::read(&path).expect("reads");
			let found = (bytes.windows(marker.len())).any(|window| window == marker);
			assert!(!found, "{}", path.display());
		}
	}
}

#[test]
fn saves_of_one_file_share_their_text() {
	let mut device = Device::new("share");
	let mut text = lines(&mut device.rng, 1_000);
	device.keep("code.rs", text.concat().as_bytes());
	let whole = device.taken();
	let mut kept = vec![text.concat()];
	for n in 0..100 {
		let at = usize::try_from(device.rng.next_u32()).expect("fits") % text.len();
		text[at] = format!("edited {n}\n");
		device.keep("code.rs", text.concat().as_bytes());
		kept.push(text.concat());
	}
	let list = device.list();
	assert_eq!(list.len(), kept.len());
	for (save, text) in list.iter().rev().zip(&kept) {
		assert_eq!(device.read(save), text.as_bytes());
	}
	let taken = device.taken();
	assert!(
		taken < 8 * whole,
		"{taken} bytes, where the first took {whole}"
	);
}

#[test]
fn a_file_that_moved_shares_the_text_of_its_saves() {
	let mut device = Device::new("moved");
	let mut text = lines(&mut device.rng, 1_000);
	let entity = EntityId::random(&mut device.rng);
	let mut keep = |path: &str, text: &[String]| {
		let to_keep = ToKeep {
			entity: Some(entity),
			..device.next(path)
		};
		let rng = &mut device.rng;
		let content = text.concat().into_bytes();
		(device.saves)
			.change(|keeping| keeping.keep(&to_keep, &mut Cursor::new(content), NO_LIMIT, rng))
			.expect("keeps");
		device.taken()
	};
	let whole = keep("old name", &text);
	let same = keep("new name", &text);
	text[500] = "edited\n".to_owned();
	let edited = keep("newer name", &text);
	assert_eq!(device.list().len(), 3);
	assert!(
		same < whole + 500 && edited < whole + 1_500,
		"{whole}, {same}, {edited}"
	);
}

#[test]
fn a_large_file_is_kept_apart_and_shares_too() {
	let mut device = Device::new("large");
	let mut content = noise(&mut device.rng, 5 << 20);
	device.keep("video", &content);
	assert_eq!(device.files(), 1);
	// More new text than a recipe holds, in the middle.
	let more = noise(&mut device.rng, 200_000);
	content.splice(2_000_000..2_000_000, more);
	device.keep("video", &content);
	let list = device.list();
	assert_eq!(device.read(&list[0]), content);
	assert!(device.taken() < 6 << 20, "{}", device.taken());
	// A file left by a crash goes with the next save that writes one, and those in use stay.
	fs::write(device.root.join("saves/left"), b"left").expect("writes");
	let other = noise(&mut device.rng, 2 << 20);
	device.keep("another", &other);
	assert_eq!(device.files(), 2);
	assert_eq!(device.read(&device.list()[0]), other);
	assert_eq!(device.read(&device.list()[1]), content);
	// With its last save, a content goes.
	device
		.saves
		.change(|keeping| keeping.forget_space(device.space))
		.expect("forgets");
	assert_eq!((device.files(), device.taken()), (0, 0));
}

#[test]
fn what_a_version_holds_is_past_and_goes_from_the_saves() {
	let mut device = Device::new("past");
	device.keep("a", b"one");
	let from = [Hash::of(b"before"), Hash::of(b"other")];
	let to_keep = ToKeep {
		from: &from,
		..device.next("a")
	};
	let rng = &mut device.rng;
	(device.saves)
		.change(|keeping| keeping.keep(&to_keep, &mut Cursor::new(b"two"), NO_LIMIT, rng))
		.expect("keeps");
	let recorded = device.keep("a", b"three");
	device.keep("b", b"other");
	let mut rng = TestRng::new("past version");
	let entity = EntityId::random(&mut rng);
	let Saved::File { content, .. } = device
		.saves
		.get(recorded)
		.expect("reads")
		.expect("there")
		.saved
	else {
		panic!("a file");
	};
	let folder = device.folder;
	device
		.saves
		.change(|keeping| keeping.became(folder, "a", Some(entity), Some(&content)))
		.expect("notes");
	let list = device.list();
	let left: Vec<(String, bool)> = (list.iter())
		.map(|save| (save.path.clone(), save.is_past))
		.collect();
	let expected = [("b", false), ("a", true), ("a", true)];
	assert_eq!(left, expected.map(|(path, past)| (path.to_owned(), past)));
	assert_eq!(list[1].entity, Some(entity));
	assert_eq!(
		(list[1].from.clone(), list[1].became),
		(from.to_vec(), Some(content))
	);
	assert_eq!(device.read(&list[1]), b"two");
	// The next save of the file is one of its own, though a past one holds the same.
	device.keep("a", b"two");
	assert_eq!(device.list().len(), 4);
	// A commit of everything but some paths.
	device.keep("c", b"left out");
	let except = BTreeSet::from(["c"]);
	(device.saves)
		.change(|keeping| keeping.all_past(folder, &except))
		.expect("notes");
	let open: Vec<String> = (device.saves.last_open(folder).expect("lists"))
		.into_keys()
		.collect();
	assert_eq!(open, ["c"]);
}

/// The saves of a file with a password in some, which a purge takes.
fn with_password(name: &str) -> (Device, Vec<String>, Vec<SaveId>) {
	let mut device = Device::new(name);
	let mut text = lines(&mut device.rng, 400);
	let (mut stay, mut go) = (Vec::new(), Vec::new());
	for n in 0..200 {
		text[n * 2] = format!("edit {n}\n");
		let has_password = (80..90).contains(&n);
		if has_password {
			text.insert(100, format!("password {n} hunter2\n"));
		}
		let id = device.keep("notes.md", text.concat().as_bytes());
		if has_password {
			text.remove(100);
			go.push(id);
		} else {
			stay.push(text.concat());
		}
	}
	(device, stay, go)
}

fn purge(device: &mut Device, go: &[SaveId]) {
	let rng = &mut device.rng;
	(device.saves)
		.change(|keeping| keeping.purge(go, rng))
		.expect("purges");
}

#[test]
fn a_purge_leaves_the_other_saves_and_nothing_of_those_it_takes() {
	for packed in [false, true] {
		let (mut device, stay, go) = with_password(&format!("purge packed {packed}"));
		if packed {
			assert!(device.pack("notes.md", PackWhen::Now));
		}
		assert!(device.saves.mentions(b"hunter2").expect("reads"));
		purge(&mut device, &go);
		let list = device.list();
		assert_eq!(list.len(), stay.len());
		for (save, text) in list.iter().rev().zip(&stay) {
			assert_eq!(device.read(save), text.as_bytes());
		}
		assert!(
			!device.saves.mentions(b"hunter2").expect("reads"),
			"packed: {packed}"
		);
	}
}

#[test]
fn many_old_saves_go_together_into_a_pack() {
	let mut device = Device::new("pack");
	let mut text = lines(&mut device.rng, 200);
	let mut kept = Vec::new();
	for n in 0..400 {
		let at = usize::try_from(device.rng.next_u32()).expect("fits") % text.len();
		text[at] = format!("edited {n} {:x}\n", device.rng.next_u64());
		device.keep("code.rs", text.concat().as_bytes());
		kept.push(text.concat());
	}
	let before = device.taken();
	assert!(!device.pack("code.rs", PackWhen::OnceDue { most: 1_000 }));
	assert!(device.pack("code.rs", DUE));
	let after = device.taken();
	assert!(after * 2 < before, "{before} bytes became {after}");
	let list = device.list();
	assert_eq!(list.len(), kept.len());
	for (save, text) in list.iter().rev().zip(&kept) {
		assert_eq!(device.read(save), text.as_bytes());
	}
	// Nothing is left to do, and the next save goes on as before.
	assert!(!device.pack("code.rs", DUE));
	text[0] = "the last\n".to_owned();
	device.keep("code.rs", text.concat().as_bytes());
	assert!(
		device.taken() - after < 1_000,
		"{} more",
		device.taken() - after
	);
	assert_eq!(device.read(&device.list()[0]), text.concat().as_bytes());
}

/// What programs save is kept for good, so what each save, commit and look at a place reads must
/// not grow with the saves before it.
#[test]
fn what_is_done_with_every_save_reads_none_of_those_before() {
	const FILES: usize = 3;
	let mut device = Device::new("many-before");
	let mut texts: Vec<Vec<String>> = (0..FILES).map(|_| lines(&mut device.rng, 30)).collect();
	let folder = device.folder;
	let mut read = Vec::new();
	for round in 0..200_usize {
		let mut took = [0; 5];
		let mut steps = device.saves.steps();
		let mut since = |saves: &Saves| {
			let before = std::mem::replace(&mut steps, saves.steps());
			steps - before
		};
		for (number, text) in texts.iter_mut().enumerate() {
			text[round % 30] = format!("line {round} of {number}\n");
			device.keep(&format!("src/{number}.rs"), text.concat().as_bytes());
		}
		took[0] = since(&device.saves);
		device.saves.last_open(folder).expect("lists");
		took[1] = since(&device.saves);
		device.saves.taken().expect("counts");
		took[2] = since(&device.saves);
		(device.saves)
			.change(|keeping| {
				for number in 0..FILES {
					keeping.became(folder, &format!("src/{number}.rs"), None, None)?;
				}
				Ok(())
			})
			.expect("notes");
		took[3] = since(&device.saves);
		(device.saves)
			.change(|keeping| keeping.all_past(folder, &BTreeSet::new()))
			.expect("notes");
		took[4] = since(&device.saves);
		// Which reads those that are in no pack yet, whose number has a limit.
		for number in 0..FILES {
			device.pack(&format!("src/{number}.rs"), DUE);
		}
		read.push(took);
	}
	let most = |of: &[[u64; 5]]| [0, 1, 2, 3, 4].map(|what| of.iter().map(|took| took[what]).max());
	assert!(read[50].iter().all(|&steps| steps > 0));
	assert_eq!(most(&read[150..]), most(&read[40..90]));
}

#[test]
fn the_oldest_go_where_room_is_short_and_the_last_of_each_file_never_does() {
	let mut device = Device::new("room");
	let folder = device.folder;
	for n in 0..10 {
		let content = noise(&mut device.rng, 10_000);
		device.keep("past", &content);
		if n == 9 {
			(device.saves)
				.change(|keeping| keeping.became(folder, "past", None, None))
				.expect("notes");
		}
	}
	for _ in 0..10 {
		let content = noise(&mut device.rng, 10_000);
		device.keep("open", &content);
	}
	let make_room = |device: &mut Device, most: u64| {
		let rng = &mut device.rng;
		(device.saves)
			.change(|keeping| keeping.make_room(most, rng))
			.expect("makes room");
	};
	let paths = |device: &Device| -> Vec<String> {
		(device.list().into_iter()).map(|save| save.path).collect()
	};
	make_room(&mut device, NO_LIMIT);
	assert_eq!(paths(&device).len(), 20);
	make_room(&mut device, 160_000);
	let left = paths(&device);
	assert!((14..=15).contains(&left.len()), "{}", left.len());
	assert_eq!(left.iter().filter(|path| *path == "open").count(), 10);
	assert!(device.taken() <= 160_000);
	make_room(&mut device, 55_000);
	assert_eq!(
		paths(&device),
		["open"; 5],
		"drafts of what is not committed go last"
	);
	let newest = device.list()[0].id;
	make_room(&mut device, 0);
	let list = device.list();
	assert_eq!(list.len(), 1);
	assert_eq!(list[0].id, newest);
	// One that is larger than what is left is not kept.
	let content = noise(&mut device.rng, 10_000);
	assert!(matches!(
		device.try_keep("open", &content, 9_999),
		Ok(Kept::NoRoom)
	));
	assert_eq!(device.list().len(), 1);
}

#[test]
fn links_and_sealed_secrets_are_kept_as_they_are() {
	let mut device = Device::new("others");
	let link = device.next("link");
	let secret = device.next(".env");
	let again = device.next(".env");
	device
		.saves
		.change(|keeping| {
			keeping.keep_link(&link, "../elsewhere")?;
			keeping.keep_sealed(&secret, b"sealed once", NO_LIMIT)?;
			keeping.keep_sealed(&again, b"sealed twice", NO_LIMIT)
		})
		.expect("keeps");
	let list = device.list();
	assert_eq!(list.len(), 3);
	assert_eq!(
		list[2].saved,
		Saved::Link {
			target: "../elsewhere".to_owned()
		}
	);
	let Saved::Secret { sealed } = &list[0].saved else {
		panic!("a secret");
	};
	let mut bytes = Vec::new();
	(device
		.saves
		.open_content(sealed)
		.expect("opens")
		.expect("there"))
	.read_to_end(&mut bytes)
	.expect("reads");
	assert_eq!(bytes, b"sealed twice");
}

#[test]
fn a_change_that_fails_leaves_everything_as_it_was() {
	let mut device = Device::new("fails");
	device.keep("a", b"one");
	let large = noise(&mut device.rng, 3 << 20);
	let to_keep = device.next("a");
	let rng = &mut device.rng;
	let failed = device.saves.change(|keeping| {
		keeping.keep(&to_keep, &mut Cursor::new(&large), NO_LIMIT, rng)?;
		Err::<(), _>(StoreError::Broken)
	});
	assert!(matches!(failed, Err(StoreError::Broken)));
	assert_eq!((device.list().len(), device.files()), (1, 0));
}

#[test]
fn damaged_saves_are_moved_aside() {
	let mut device = Device::new("damaged");
	let large = noise(&mut device.rng, 3 << 20);
	device.keep("a", &large);
	let (root, key) = (device.root.clone(), TestRng::new("saves key").key());
	drop(device);
	// Past its first page, which still opens.
	let mut bytes = fs::read(root.join("saves.sqlite")).expect("reads");
	bytes[4096..].fill(7);
	fs::write(root.join("saves.sqlite"), bytes).expect("damages");
	let read = Saves::open(&root, &key).and_then(|saves| saves.taken());
	let error = read.expect_err("is damaged");
	assert!(Saves::is_damage(&error), "{error}");
	fs::write(root.join("saves.sqlite"), vec![7; 20_000]).expect("damages");
	let error = Saves::open(&root, &key).expect_err("is damaged");
	assert!(Saves::is_damage(&error), "{error}");
	Saves::set_aside(&root).expect("moves");
	assert_eq!(
		fs::read_dir(root.join("saves.damaged/saves"))
			.expect("lists")
			.count(),
		1
	);
	let saves = Saves::open(&root, &key).expect("opens");
	assert_eq!(saves.taken().expect("counts"), 0);
	drop(saves);
	Saves::set_aside(&root).expect("moves");
	assert!(root.join("saves.damaged-2").exists() && !Saves::are_in(&root));
	Saves::delete_set_aside(&root).expect("deletes");
	assert_eq!(fs::read_dir(&root).expect("lists").count(), 0);
}

/// A file that fails to be read, once it was read some way.
struct Failing(Cursor<Vec<u8>>, u64);

impl Read for Failing {
	fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
		if self.0.position() >= self.1 {
			return Err(std::io::ErrorKind::ResourceBusy.into());
		}
		self.0.read(buffer)
	}
}

impl std::io::Seek for Failing {
	fn seek(&mut self, position: std::io::SeekFrom) -> std::io::Result<u64> {
		self.0.seek(position)
	}
}

#[test]
fn a_file_that_cannot_be_read_leaves_the_others_kept() {
	let mut device = Device::new("one fails");
	let large = noise(&mut device.rng, 3 << 20);
	let saves = ["a", "b", "c"].map(|path| device.next(path));
	let rng = &mut device.rng;
	(device.saves)
		.change(|keeping| {
			keeping.keep(&saves[0], &mut Cursor::new(b"one"), NO_LIMIT, rng)?;
			let mut failing = Failing(Cursor::new(large), 2 << 20);
			let failed = keeping.keep(&saves[1], &mut failing, NO_LIMIT, rng);
			assert!(matches!(failed, Err(StoreError::Io(_))));
			keeping.keep(&saves[2], &mut Cursor::new(b"three"), NO_LIMIT, rng)
		})
		.expect("keeps");
	let paths: Vec<String> = device.list().into_iter().map(|save| save.path).collect();
	assert_eq!(
		(paths, device.files()),
		(vec!["c".to_owned(), "a".to_owned()], 0)
	);
}

/// Keeps, packs and purges saves of three files at random, and finds what is left as it was.
fn at_random(rounds: std::ops::Range<u32>) {
	for round in rounds {
		let mut device = Device::new(&format!("random {round}"));
		let mut files: Vec<Vec<String>> = (0..3).map(|_| lines(&mut device.rng, 60)).collect();
		let mut kept: Vec<(SaveId, Vec<u8>)> = Vec::new();
		for _ in 0..120 {
			let which = usize::try_from(device.rng.next_u32() % 3).expect("fits");
			match device.rng.next_u32() % 20 {
				0 => {
					for which in 0..3 {
						device.pack(&format!("file {which}"), PackWhen::Now);
					}
				}
				1 | 2 if !kept.is_empty() => {
					let mut go = Vec::new();
					for _ in 0..3.min(kept.len()) {
						let at = device.rng.next_u64() % kept.len() as u64;
						go.push(kept.remove(usize::try_from(at).expect("fits")).0);
					}
					purge(&mut device, &go);
				}
				_ => {
					let at = device.rng.next_u64() % files[which].len() as u64;
					let at = usize::try_from(at).expect("fits");
					let new = lines(&mut device.rng, 1).remove(0);
					match device.rng.next_u32() % 3 {
						0 => files[which][at] = new,
						1 => files[which].insert(at, new),
						_ if files[which].len() > 5 => drop(files[which].remove(at)),
						_ => files[which].push(new),
					}
					let content = files[which].concat().into_bytes();
					let id = device.keep(&format!("file {which}"), &content);
					if kept.iter().all(|(kept, _)| *kept != id) {
						kept.push((id, content));
					}
				}
			}
		}
		let list = device.list();
		assert_eq!(list.len(), kept.len(), "round {round}");
		for (id, content) in &kept {
			let save = device.saves.get(*id).expect("reads").expect("is there");
			assert_eq!(&device.read(&save), content, "round {round}, save {id}");
		}
		assert_eq!(device.saves.check().expect("checks"), []);
		// What each took was counted as it came and went.
		let space = device.space;
		assert_ne!(device.saves.taken().expect("counts"), 0);
		(device.saves)
			.change(|keeping| keeping.forget_space(space))
			.expect("forgets");
		assert_eq!(device.saves.taken().expect("counts"), 0);
	}
}

/// In parts that run side by side.
mod whatever_is_kept_packed_and_purged_the_rest_comes_back {
	use super::at_random;

	#[test]
	fn first() {
		at_random(0..5);
	}

	#[test]
	fn second() {
		at_random(5..10);
	}

	#[test]
	fn third() {
		at_random(10..15);
	}

	#[test]
	fn fourth() {
		at_random(15..20);
	}
}

#[test]
fn a_damaged_save_stops_neither_the_next_one_nor_a_purge() {
	let mut device = Device::new("damage of one");
	let mut content = noise(&mut device.rng, 3 << 20);
	device.keep("video", &content);
	content.splice(1_000_000..1_000_000, noise(&mut device.rng, 1_000));
	let second = device.keep("video", &content);
	let notes = device.keep("notes.md", b"some notes\n");
	// The first is a file of its own, from which the second is read.
	let file = (fs::read_dir(device.root.join("saves")).expect("lists"))
		.next()
		.expect("a file")
		.expect("lists")
		.path();
	let mut sealed = fs::read(&file).expect("reads");
	sealed[1_500_000] ^= 1;
	fs::write(&file, sealed).expect("damages");
	let damaged = device.saves.check().expect("checks");
	assert_eq!(damaged.len(), 2);
	content.splice(2_000_000..2_000_000, noise(&mut device.rng, 1_000));
	let third = device.keep("video", &content);
	assert_eq!(device.saves.check().expect("checks").len(), 2);
	assert_eq!(device.read(&device.list()[0]), content);
	// What cannot be kept anew goes with it.
	purge(&mut device, &[second]);
	let left: Vec<SaveId> = device.list().iter().map(|save| save.id).collect();
	assert_eq!(left, [third, notes]);
	assert_eq!(device.saves.check().expect("checks"), []);
	assert_eq!(device.read(&device.list()[0]), content);
}
