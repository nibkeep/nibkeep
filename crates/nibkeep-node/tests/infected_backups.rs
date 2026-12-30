//! What an infected device, or whoever had a drive, does to a computer through a backup: the
//! computer writes a backup only in a folder below a drive that is none of its spaces' and no
//! library, and reads, writes and deletes nothing of its own through a link in one
//! ([technical design: backups]).
//!
//! [technical design: backups]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#910-backups

use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

use nibkeep_base::StatementId;
use nibkeep_model::{FieldName, Operation, Statement, Value};
use nibkeep_node::{Backup, NewBackup, NodeError};

use crate::common::devices::{Devices, bytes};
use crate::common::{files, forge, link_in_place_of};

/// The field of a backup's record that says where its folder is.
const BACKUP_FOLDER: FieldName = FieldName::from_static("org.nibkeep.backup-folder");

fn empty(name: &str) -> PathBuf {
	nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), name)
}

/// A backup that the NAS makes in a folder of its own, and the folder.
fn backup(devices: &mut Devices, name: &str) -> (Backup, PathBuf) {
	let folder = empty(&format!("{name}, drive")).join("Backup");
	let at = devices.tick();
	let new = NewBackup {
		name: "Blue stick".to_owned(),
		..NewBackup::default()
	};
	let added = (devices.libraries[0].add_backup(&folder, &new, at, &mut devices.rng))
		.expect("adds a backup");
	(added.backup, folder)
}

/// Says in the NAS's name that the backup's folder is `folder`, as an infected device may.
fn say_folder(devices: &mut Devices, backup: &Backup, folder: &str) {
	let (personal, at) = (devices.personal(), devices.tick());
	let says = Statement::new(
		StatementId::random(&mut devices.rng),
		backup.id,
		BACKUP_FOLDER,
		Value::Text(folder.to_owned()),
	);
	devices.while_closed(0, |folder, unlocker, rng| {
		forge(
			folder,
			unlocker,
			(personal, vec![Operation::assert(says)]),
			(None, at),
			rng,
		);
	});
}

/// The path of `folder` below the drive it is on, as a backup's record says it.
fn below_its_drive(folder: &Path) -> String {
	let names: Vec<_> = (folder.components())
		.filter_map(|component| match component {
			Component::Normal(name) => Some(name.to_str().expect("Unicode")),
			_ => None,
		})
		.collect();
	names.join("/")
}

/// A folder with files of the person's.
fn documents(name: &str) -> PathBuf {
	let folder = empty(&format!("{name}, documents"));
	fs::write(folder.join("thesis.txt"), "ten years").expect("writes");
	// As a file of a backup is named, too.
	fs::write(folder.join("record.cbor"), "a record").expect("writes");
	fs::write(folder.join("ab".repeat(32)), "a dump").expect("writes");
	folder
}

#[test]
#[cfg_attr(
	target_os = "ios",
	ignore = "iOS lists no mounts to look for a backup on: backups from a phone are on Android alone"
)]
fn a_backup_folder_that_another_device_names_is_looked_for_only_below_drives() {
	let mut devices = Devices::new("infected backup path", false);
	let laptop = devices.pair("laptop", None);
	let (backup, real) = backup(&mut devices, "infected backup path");
	devices.sync(0, laptop);
	let planted = empty("infected backup path, planted");
	fs::copy(real.join("backup.cbor"), planted.join("backup.cbor")).expect("copies");
	let find = |devices: &Devices| -> Vec<PathBuf> {
		let found = devices.libraries[laptop].find_backups(&BTreeMap::new());
		(found.expect("looks").into_iter())
			.map(|(_, folder)| folder)
			.collect()
	};
	assert_eq!(find(&devices), [real], "where the record says");
	let below = below_its_drive(&planted);
	let full = planted.to_str().expect("Unicode").to_owned();
	let through = format!(
		"{below}/../{}",
		planted.file_name().expect("a name").display()
	);
	for elsewhere in [full, format!("/{below}"), through] {
		say_folder(&mut devices, &backup, &elsewhere);
		devices.sync(0, laptop);
		assert_eq!(find(&devices), Vec::<PathBuf>::new(), "{elsewhere}");
	}
	// A folder below a drive is one that the drive may have wherever it is plugged in.
	say_folder(&mut devices, &backup, &below);
	devices.sync(0, laptop);
	assert_eq!(find(&devices), [planted]);
}

#[test]
fn no_backup_is_written_in_a_folder_that_a_space_keeps_here() {
	let mut devices = Devices::new("infected backup place", false);
	let laptop = devices.pair("laptop", None);
	let (backup, real) = backup(&mut devices, "infected backup place");
	devices.sync(0, laptop);
	let root = empty("infected backup place, kept");
	fs::write(root.join("a.txt"), "a").expect("writes");
	let (personal, at) = (devices.personal(), devices.tick());
	(devices.libraries[laptop].start_place(personal, &root, None, at, &mut devices.rng))
		.expect("starts");
	// What a commit of another device's brings: the file that names the backup.
	let planted = root.join("Photos");
	fs::create_dir(&planted).expect("makes");
	fs::copy(real.join("backup.cbor"), planted.join("backup.cbor")).expect("copies");
	say_folder(&mut devices, &backup, &below_its_drive(&planted));
	devices.sync(0, laptop);
	let library = &mut devices.libraries[laptop];
	let remembered = BTreeMap::from([(backup.id, planted.clone())]);
	assert_eq!(library.find_backups(&remembered).expect("looks"), []);
	// An update tries it all the same, so that the person hears why it is refused.
	let to_update = library.find_backups_to_update(&remembered).expect("looks");
	let to_update: Vec<PathBuf> = to_update.into_iter().map(|(_, folder)| folder).collect();
	assert_eq!(to_update, std::slice::from_ref(&planted));
	let refused = library.update_backup(&backup, &planted, &|| at, &|| false);
	assert!(
		matches!(refused, Err(NodeError::BackupFolder(_))),
		"{refused:?}"
	);
	let new = NewBackup {
		name: "Another".to_owned(),
		..NewBackup::default()
	};
	let refused = library.add_backup(&root.join("New"), &new, at, &mut devices.rng);
	assert!(
		matches!(refused, Err(NodeError::BackupFolder(_))),
		"{refused:?}"
	);
	let names: Vec<PathBuf> = files(&planted).into_keys().collect();
	assert_eq!(names, [planted.join("backup.cbor")], "nothing was written");
}

#[test]
fn a_link_in_a_backup_leads_to_no_file_of_the_computer() {
	for linked in ["tmp", "spaces", "blobs", "damaged"] {
		let name = format!("infected backup link, {linked}");
		let mut devices = Devices::new(&name, false);
		let (backup, folder) = backup(&mut devices, &name);
		devices.add(0, "photo.bin", &bytes(7, 2_000_000));
		let at = devices.tick();
		let library = &mut devices.libraries[0];
		(library.update_backup(&backup, &folder, &|| at, &|| false)).expect("updates");
		// Whoever had the drive puts a link in place of one of its folders.
		let documents = documents(&name);
		let before = files(&documents);
		let place = folder.join(linked);
		if place.exists() {
			fs::remove_dir_all(&place).expect("deletes");
		}
		fs::create_dir(&place).expect("makes");
		link_in_place_of(&place, &documents);
		let at = devices.tick();
		let library = &mut devices.libraries[0];
		let _ = library.update_backup(&backup, &folder, &|| at, &|| false);
		let _ = library.backup_state(&backup, &folder, at);
		assert_eq!(files(&documents), before, "{linked}");
	}
}

#[test]
fn an_update_deletes_no_file_that_updates_do_not_write() {
	let mut devices = Devices::new("infected backup tmp", false);
	let (backup, folder) = backup(&mut devices, "infected backup tmp");
	let staged = folder.join("tmp");
	fs::create_dir(&staged).expect("makes");
	let cut_short = staged.join(format!("{}.pack", "ab".repeat(32)));
	fs::write(&cut_short, "half").expect("writes");
	fs::write(staged.join("thesis.txt"), "ten years").expect("writes");
	let at = devices.tick();
	let updated = devices.libraries[0].update_backup(&backup, &folder, &|| at, &|| false);
	assert!(updated.expect("updates").is_some());
	assert!(!cut_short.exists());
	assert_eq!(
		fs::read(staged.join("thesis.txt")).expect("reads"),
		b"ten years"
	);
}
