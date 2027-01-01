//! Devices with copies of one folder, each with a library of its own, which edit, commit, sync
//! and pull.

use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use nibkeep_base::EntityId;
use nibkeep_crypto::PassphraseParams;
use nibkeep_node::{
	Commit, Committed, FolderPoint, Joining, Library, NewProtection, NodeError, PairingCode,
	PlaceClash, PlaceStages, PlaceStatus, Resolution, Unlocker, Updated, resolved_path,
};
use nibkeep_testkit::{TestRng, assert_empty};

use super::in_process::PASSPHRASE;
use super::{library, now, pair_joining, sync_in_memory, this_day};

pub(crate) const LAPTOP: usize = 0;
pub(crate) const DESK: usize = 1;
pub(crate) const THIRD: usize = 2;

pub(crate) fn scratch(name: &str) -> PathBuf {
	let made = nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), name);
	resolved_path(&made).expect("resolves")
}

pub(crate) fn new_folder(name: &str) -> PathBuf {
	let made = scratch(name);
	fs::remove_dir(&made).expect("removes");
	made
}

/// Devices with copies of one folder: the laptop, which started it, and those that joined the
/// library and cloned it.
pub(crate) struct Devices {
	pub(crate) name: String,
	secrets: bool,
	pub(crate) libraries: Vec<Library>,
	pub(crate) directories: Vec<PathBuf>,
	pub(crate) roots: Vec<PathBuf>,
	pub(crate) folder: EntityId,
	pub(crate) at: u64,
	pub(crate) rng: TestRng,
}

impl Devices {
	pub(crate) fn new(name: &str, count: usize, files: &[(&str, &[u8])]) -> Self {
		Self::start(name, false, count, files)
	}

	/// As [`Devices::new`], with the library's secrets set up, and unlocked on every device.
	pub(crate) fn with_secrets(name: &str, count: usize, files: &[(&str, &[u8])]) -> Self {
		Self::start(name, true, count, files)
	}

	fn start(name: &str, secrets: bool, count: usize, files: &[(&str, &[u8])]) -> Self {
		let name = format!("copies, {name}");
		let mut rng = TestRng::new(&name);
		let (directory, mut laptop) = library(&format!("{name}, laptop"), &mut rng);
		if secrets {
			laptop
				.set_up_secrets(&secrets_protection(), now() + 500, &mut rng)
				.expect("sets up the secrets");
		}
		let root = scratch(&format!("{name}, on laptop"));
		for (path, content) in files {
			write_at(&root, path, content);
		}
		let personal = laptop.personal_space();
		let folder = laptop
			.start_place(personal, &root, Some("Start"), now() + 1_000, &mut rng)
			.expect("starts")
			.folder;
		let mut devices = Self {
			name,
			secrets,
			libraries: vec![laptop],
			directories: vec![directory],
			roots: vec![root],
			folder,
			at: now() + 80_000,
			rng,
		};
		for number in 1..count {
			devices.join(["laptop", "desk", "third", "fourth"][number]);
		}
		devices
	}

	/// A device that joins the library and clones the folder.
	pub(crate) fn join(&mut self, device: &str) -> usize {
		let root = new_folder(&format!("{}, on {device}", self.name));
		let joined = self.join_without_copy(device, root.clone());
		let at = self.tick();
		let library = &mut self.libraries[joined];
		let personal = library.personal_space();
		library
			.write_folder(
				personal,
				self.folder,
				&root,
				FolderPoint::Now,
				at,
				&mut self.rng,
			)
			.expect("clones");
		joined
	}

	/// A device that joins the library, whose copy of the folder is to be at `root`.
	pub(crate) fn join_without_copy(&mut self, device: &str, root: PathBuf) -> usize {
		let directory = new_folder(&format!("{}, {device}", self.name));
		let code = PairingCode::generate(&mut self.rng);
		let mut joining = Joining::new(device, "nib", &mut self.rng).expect("names");
		if self.secrets {
			joining = joining.asking_for_secrets(secrets_protection(), &mut self.rng);
		}
		let (paired, joined) = pair_joining(
			&mut self.libraries[LAPTOP],
			&directory,
			(joining, self.secrets),
			(&code, &code),
			&mut self.rng,
		);
		paired.expect("the laptop paired");
		self.libraries
			.push(joined.expect("the device joined").library);
		self.directories.push(directory);
		self.roots.push(root);
		self.libraries.len() - 1
	}

	pub(crate) fn tick(&mut self) -> u64 {
		self.at += 1_000;
		self.at
	}

	pub(crate) fn write(&self, device: usize, path: &str, content: &[u8]) {
		write_at(&self.roots[device], path, content);
	}

	pub(crate) fn read(&self, device: usize, path: &str) -> String {
		fs::read_to_string(self.roots[device].join(path)).expect("reads")
	}

	pub(crate) fn holds(&self, device: usize, path: &str) -> bool {
		self.roots[device].join(path).exists()
	}

	pub(crate) fn is_file(&self, device: usize, path: &str) -> bool {
		self.roots[device].join(path).is_file()
	}

	/// Makes an empty folder.
	pub(crate) fn make(&self, device: usize, path: &str) {
		fs::create_dir_all(self.roots[device].join(path)).expect("makes folders");
	}

	/// Deletes a folder with all that is in it.
	pub(crate) fn remove(&self, device: usize, path: &str) {
		fs::remove_dir_all(self.roots[device].join(path)).expect("deletes");
	}

	/// Closes a device's library and opens it again, as after a crash.
	pub(crate) fn reopen(&mut self, device: usize) {
		drop(self.libraries.remove(device));
		let library = self.open(device);
		self.libraries.insert(device, library);
	}

	/// Closes a device's library, deletes the index of its places, as a damaged disk or a
	/// person may, and opens it again.
	pub(crate) fn lose_index(&mut self, device: usize) {
		let index = self.libraries[device].directory().join("places.sqlite");
		self.while_closed(device, || {
			for end in ["", "-wal", "-shm"] {
				let file = PathBuf::from(format!("{}{end}", index.display()));
				let _ = fs::remove_file(&file);
				assert!(!file.exists(), "it is open somewhere");
			}
		});
	}

	/// Does something while a device's library is closed, and opens it again.
	pub(crate) fn while_closed(&mut self, device: usize, does: impl FnOnce()) {
		drop(self.libraries.remove(device));
		does();
		let library = self.open(device);
		self.libraries.insert(device, library);
	}

	fn open(&self, device: usize) -> Library {
		let passphrase = if device == LAPTOP {
			"correct horse"
		} else {
			PASSPHRASE
		};
		let unlocker = Unlocker::Passphrase(passphrase);
		Library::open(&self.directories[device], &unlocker).expect("opens")
	}

	/// Does something as another program on a device, which opens the library too, while the
	/// first has it open.
	pub(crate) fn with_another_program(&mut self, device: usize, does: impl FnOnce(&mut Self)) {
		let other = self.open(device);
		let first = std::mem::replace(&mut self.libraries[device], other);
		does(self);
		self.libraries[device] = first;
	}

	/// The folder's first commit.
	pub(crate) fn first_commit(&self) -> EntityId {
		let library = &self.libraries[LAPTOP];
		let log = library.folder_log(library.personal_space(), self.folder, None);
		let log = log.expect("reads");
		log.last()
			.and_then(|entry| entry.revision)
			.expect("a revision")
	}

	/// Writes what was at a path at a point of the folder's history into a device's copy.
	pub(crate) fn restore(&self, device: usize, path: &str, at: FolderPoint) {
		let library = &self.libraries[device];
		library
			.restore_in_folder(library.personal_space(), self.folder, path, at)
			.expect("restores");
	}

	pub(crate) fn delete(&self, device: usize, path: &str) {
		fs::remove_file(self.roots[device].join(path)).expect("deletes");
	}

	pub(crate) fn rename(&self, device: usize, from: &str, to: &str) {
		let to = self.roots[device].join(to);
		fs::create_dir_all(to.parent().expect("a folder")).expect("makes folders");
		fs::rename(self.roots[device].join(from), to).expect("moves");
	}

	/// Forgets the numbers of the files and folders of a device's copy, as on a file system
	/// that gives none.
	pub(crate) fn forget_numbers(&self, device: usize) {
		let library = &self.libraries[device];
		library
			.forget_file_numbers(library.personal_space(), self.folder)
			.expect("forgets");
	}

	/// The names of the files in a device's folder.
	pub(crate) fn files(&self, device: usize) -> Vec<String> {
		let mut names: Vec<String> = fs::read_dir(&self.roots[device])
			.expect("lists")
			.map(|entry| {
				entry
					.expect("an entry")
					.file_name()
					.to_string_lossy()
					.into_owned()
			})
			.collect();
		names.sort();
		names
	}

	pub(crate) fn try_commit(
		&mut self,
		device: usize,
		commit: &Commit<'_>,
	) -> Result<Committed, NodeError> {
		let at = self.tick();
		let library = &mut self.libraries[device];
		let personal = library.personal_space();
		library.commit_place(personal, self.folder, commit, at, &mut self.rng)
	}

	/// Commits what a device's copy holds, while a program of its own, as `nibsync`, takes in
	/// what the device `from` has, through a handle of its own on the replica.
	pub(crate) fn commit_while_syncing(
		&mut self,
		device: usize,
		from: usize,
	) -> Result<Committed, NodeError> {
		assert!(device < from);
		let unlocker = Unlocker::Passphrase("correct horse");
		let syncing = RefCell::new(
			Library::open(&self.directories[device], &unlocker).expect("opens the replica again"),
		);
		let other = RefCell::new(self.libraries.remove(from));
		let at = self.tick();
		let meanwhile = || {
			let between = (device + 1, from + 1);
			let (a, b) = sync_in_memory(
				&mut syncing.borrow_mut(),
				&mut other.borrow_mut(),
				at,
				between,
			);
			a.expect("the device that commits synced");
			b.expect("the other synced");
		};
		let committed = self.try_commit(device, &Commit::new(None).meanwhile(&meanwhile));
		drop(syncing);
		self.libraries.insert(from, other.into_inner());
		committed
	}

	/// The file at a path of the folder, as a device has it.
	pub(crate) fn entity(&self, device: usize, path: &str) -> EntityId {
		let library = &self.libraries[device];
		let entries = library.folder_entries(library.personal_space(), self.folder);
		(entries.expect("lists").into_iter())
			.find(|entry| entry.path == path)
			.expect("it is in the space")
			.entity
	}

	pub(crate) fn commit(&mut self, device: usize) -> Committed {
		self.try_commit(device, &Commit::new(None))
			.expect("commits")
	}

	/// Writes a file and commits it.
	pub(crate) fn edit(&mut self, device: usize, path: &str, content: &[u8]) {
		self.write(device, path, content);
		self.commit(device);
	}

	pub(crate) fn sync(&mut self, one: usize, other: usize) {
		let at = self.tick();
		let (first, last) = (one.min(other), one.max(other));
		let (head, tail) = self.libraries.split_at_mut(last);
		let (a, b) = sync_in_memory(&mut head[first], &mut tail[0], at, (first + 1, last + 1));
		a.expect("the first synced");
		b.expect("the second synced");
	}

	/// Syncs every device with every other, until each has what all have.
	pub(crate) fn sync_all(&mut self) {
		for _ in 0..2 {
			for one in 0..self.libraries.len() {
				for other in one + 1..self.libraries.len() {
					self.sync(one, other);
				}
			}
		}
	}

	pub(crate) fn update(&self, device: usize) -> Updated {
		let library = &self.libraries[device];
		library
			.update_place(library.personal_space(), self.folder)
			.expect("updates")
	}

	pub(crate) fn status(&self, device: usize) -> PlaceStatus {
		let library = &self.libraries[device];
		library
			.place_status(library.personal_space(), self.folder)
			.expect("status")
	}

	/// Asserts that a device's copy has nothing to commit, to pull or to settle.
	pub(crate) fn assert_clean(&self, device: usize) {
		let status = self.status(device);
		assert_empty!(status.changes);
		assert_empty!(status.behind);
		assert_empty!(status.conflicts);
	}

	/// The paths of a device's conflicts, each with what clashes, and whether it is settled.
	/// The conflicts of the library as a whole, as a device lists them: each folder's file's
	/// name, with the field that clashes.
	pub(crate) fn listed(&self, device: usize) -> Vec<(String, String)> {
		let library = &self.libraries[device];
		let personal = library.personal_space();
		library
			.conflicts(personal, this_day())
			.expect("lists")
			.into_iter()
			.map(|conflict| {
				assert!(conflict.clash);
				let name = library
					.name(personal, conflict.entity)
					.expect("reads")
					.unwrap_or_default();
				(name, conflict.field.to_string())
			})
			.collect()
	}

	pub(crate) fn conflicts(&self, device: usize) -> Vec<(String, Vec<PlaceClash>, bool)> {
		self.status(device)
			.conflicts
			.into_iter()
			.map(|conflict| (conflict.path, conflict.clashes, conflict.settled))
			.collect()
	}

	pub(crate) fn resolve(
		&self,
		device: usize,
		path: &str,
		how: Resolution<'_>,
	) -> Result<Vec<String>, NodeError> {
		let library = &self.libraries[device];
		library
			.resolve_in_folder(library.personal_space(), self.folder, path, how)
			.map(|resolved| resolved.settled)
	}

	pub(crate) fn stages(&self, device: usize, path: &str) -> PlaceStages {
		let library = &self.libraries[device];
		library
			.place_stages(library.personal_space(), self.folder, path)
			.expect("reads")
			.expect("a conflict")
	}

	/// The paths of the folder, as a device has it.
	pub(crate) fn tree_paths(&self, device: usize) -> Vec<String> {
		let library = &self.libraries[device];
		library
			.folder_entries(library.personal_space(), self.folder)
			.expect("lists")
			.into_iter()
			.map(|entry| entry.path)
			.collect()
	}
}

fn secrets_protection() -> NewProtection<'static> {
	let params = PassphraseParams::new(64, 1, 1).expect("valid");
	NewProtection::Passphrase("tr0ub4dor", params)
}

/// Writes a file and makes it look written an hour ago.
pub(crate) fn write_at(root: &Path, path: &str, content: &[u8]) {
	let path = root.join(path);
	fs::create_dir_all(path.parent().expect("a folder")).expect("makes folders");
	fs::write(&path, content).expect("writes");
	fs::File::options()
		.write(true)
		.open(&path)
		.and_then(|file| file.set_modified(SystemTime::now() - Duration::from_secs(3_600)))
		.expect("ages");
}

/// Writes content of the same length over a copy, and gives it back the time that it had: an
/// edit that only the hash of the copy tells.
pub(crate) fn edit_unseen(path: &Path, content: &[u8]) {
	let before = fs::metadata(path).expect("reads");
	assert_eq!(before.len(), content.len() as u64);
	fs::write(path, content).expect("edits");
	fs::File::options()
		.write(true)
		.open(path)
		.and_then(|file| file.set_modified(before.modified()?))
		.expect("keeps its time");
}
