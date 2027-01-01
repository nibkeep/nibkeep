//! A file with many versions, in a folder kept by commits on two devices: what people do every
//! day takes as long after 20,000 versions of a file as after 100
//! ([technical design](https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#152-versions)).

#![allow(clippy::disallowed_methods, clippy::disallowed_macros)] // Tests may.

use std::fs;
use std::path::{Path, PathBuf};

use nibkeep_base::EntityId;
use nibkeep_node::{
	Commit, FolderPoint, Joining, Library, NewProtection, Unlocker, Updated, resolved_path,
};
use nibkeep_testkit::TestRng;

use crate::{PASSPHRASE, at, create_library, passphrase_params};

/// How many lines the file has.
const LINES: u64 = 1_000;

/// How many seconds pass between two actions.
const SECONDS: u64 = 10;

/// The file's name in the folder.
const FILE: &str = "notes.md";

/// Two devices that hold a folder with one file of 1,000 lines and many versions, of which
/// each changed one line: the laptop, which made them, and the desk, which cloned the folder.
pub struct ManyVersions {
	laptop: Library,
	desk: Library,
	/// Where each device's library is, then where its folder is.
	at_laptop: (PathBuf, PathBuf),
	at_desk: (PathBuf, PathBuf),
	folder: EntityId,
	lines: Vec<String>,
	versions: u64,
	/// The wall clock, in milliseconds.
	now: u64,
	rng: TestRng,
}

impl ManyVersions {
	/// Makes both devices in `directory`, with this many versions of the file.
	///
	/// # Panics
	///
	/// Panics if they cannot be made, such as when the directory holds them already.
	#[must_use]
	pub fn make(directory: &Path, versions: u64) -> Self {
		let mut rng = TestRng::new("a file with many versions");
		let place = |name: &str| directory.join(name);
		let (at_laptop, at_desk) = (
			(place("laptop"), place("laptop's folder")),
			(place("desk"), place("desk's folder")),
		);
		let mut laptop = create_library(&at_laptop.0, &mut rng);
		let lines: Vec<String> = (0..LINES).map(|line| text_of(line, 0)).collect();
		fs::create_dir_all(&at_laptop.1).expect("makes the folder");
		fs::write(at_laptop.1.join(FILE), lines.concat()).expect("writes the file");
		let (personal, mut now) = (laptop.personal_space(), at(0, 1));
		let folder = laptop
			.start_place(
				personal,
				&resolved_path(&at_laptop.1).expect("resolves"),
				None,
				now,
				&mut rng,
			)
			.expect("keeps the folder")
			.folder;
		now += SECONDS * 1_000;
		let joining = Joining::new("desk", "nib", &mut rng).expect("names");
		let protection = NewProtection::Passphrase(PASSPHRASE, passphrase_params());
		let mut desk = laptop
			.pair_in_process(&at_desk.0, joining, &protection, &|| now, &mut rng)
			.expect("pairs");
		fs::create_dir_all(&at_desk.1).expect("makes the folder");
		let into = resolved_path(&at_desk.1).expect("resolves");
		desk.write_folder(personal, folder, &into, FolderPoint::Now, now, &mut rng)
			.expect("clones the folder");
		let mut made = Self {
			laptop,
			desk,
			at_laptop,
			at_desk,
			folder,
			lines,
			versions: 1,
			now,
			rng,
		};
		while made.versions < versions {
			made.save();
			made.commit();
		}
		made
	}

	/// How many versions the file has.
	#[must_use]
	pub fn versions(&self) -> u64 {
		self.versions
	}

	/// The next moment.
	fn tick(&mut self) -> u64 {
		self.now += SECONDS * 1_000;
		self.now
	}

	/// Changes one line of the file on the laptop, as an editor saves it.
	///
	/// # Panics
	///
	/// Panics if the file cannot be written.
	pub fn save(&mut self) {
		// Another line each time, far from the one before.
		let line = self.versions * 379 % LINES;
		let at = usize::try_from(line).expect("a small number");
		self.lines[at] = text_of(line, self.versions);
		let file = self.at_laptop.1.join(FILE);
		fs::write(file, self.lines.concat()).expect("writes the file");
	}

	/// Commits what the laptop's folder holds.
	///
	/// # Panics
	///
	/// Panics if it cannot be committed.
	pub fn commit(&mut self) {
		let (personal, now) = (self.laptop.personal_space(), self.tick());
		self.laptop
			.commit_place(
				personal,
				self.folder,
				&Commit::new(None),
				now,
				&mut self.rng,
			)
			.expect("commits");
		self.versions += 1;
	}

	/// Closes both libraries and opens them again, so that what is measured from then on is not
	/// what a program does that made all the versions itself.
	///
	/// # Panics
	///
	/// Panics if they do not open.
	#[must_use]
	pub fn reopened(mut self) -> Self {
		let open = |at: &Path| {
			Library::open(at, &Unlocker::Passphrase(PASSPHRASE)).expect("opens the library")
		};
		drop(self.laptop);
		drop(self.desk);
		self.laptop = open(&self.at_laptop.0);
		self.desk = open(&self.at_desk.0);
		self
	}

	/// Opens the laptop's library, as each command of `nib` does.
	///
	/// # Panics
	///
	/// Panics if it does not open.
	pub fn open(&self) {
		let unlocker = Unlocker::Passphrase(PASSPHRASE);
		drop(Library::open(&self.at_laptop.0, &unlocker).expect("opens"));
	}

	/// Tells what changed in the laptop's folder.
	///
	/// # Panics
	///
	/// Panics if the folder cannot be read.
	pub fn status(&self) {
		(self.laptop)
			.place_status(self.laptop.personal_space(), self.folder)
			.expect("tells what changed");
	}

	/// Tells what the newest edit of the file on the laptop changes, which reads the version
	/// before it.
	///
	/// # Panics
	///
	/// Panics if the folder cannot be read.
	pub fn diff(&self) {
		let personal = self.laptop.personal_space();
		(self.laptop)
			.place_diff(personal, self.folder, (false, 3), &|_| Vec::new())
			.expect("compares");
	}

	/// Syncs the desk with the laptop.
	///
	/// # Panics
	///
	/// Panics if the sync fails.
	pub fn sync(&mut self) {
		let now = self.tick();
		self.desk
			.sync_in_process(&mut self.laptop, &|| now, &mut self.rng)
			.expect("syncs");
	}

	/// Writes what came into the desk's folder, and says whether it now holds what the
	/// laptop's does.
	///
	/// # Panics
	///
	/// Panics if the folder cannot be written, or what came was not.
	#[must_use]
	pub fn pull(&self) -> bool {
		let updated = (self.desk)
			.update_place(self.desk.personal_space(), self.folder)
			.expect("pulls");
		let read = |at: &Path| fs::read(at.join(FILE)).expect("reads the file");
		let is_same = read(&self.at_desk.1) == read(&self.at_laptop.1);
		assert!(
			is_same || updated == Updated::default(),
			"something came, but not the newest version: {updated:?}"
		);
		is_same
	}

	/// Does the work on packs that is due on the laptop, as the holder of the sync role does
	/// after what came, and returns how many packs it made.
	///
	/// # Panics
	///
	/// Panics if the work fails.
	pub fn tend_packs(&mut self) -> usize {
		let now = self.tick();
		let records = (self.laptop)
			.sync_records(TestRng::new(&format!("packs at {now}")))
			.expect("opens the records");
		let tended = self
			.laptop
			.tend_packs(
				&records,
				Some(u64::MAX),
				(&|| now, &|| false),
				&mut self.rng,
			)
			.expect("tends packs");
		tended.made.len()
	}
}

/// The text of a line, as this version of the file has it.
fn text_of(line: u64, version: u64) -> String {
	let words = nibkeep_base::Hash::of(format!("{line} {version}").as_bytes());
	let text = words.to_string();
	format!("- Line {line} says {}.\n", &text[text.len() - 24..])
}
