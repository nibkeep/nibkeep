//! Wrapped blob keys that an infected device makes: a key says which content its sealed blob
//! holds, and nobody signs it, so nothing is copied, sealed, deleted or purged on its word
//! alone where that could lose the content, or another
//! ([log](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/log.md#6-blob-keys)).

use crate::common;

use std::fs;
use std::path::PathBuf;

use crate::common::devices::{ACCOUNTS_AGAIN, Devices, MARKS_STAND, bytes};
use crate::packs::edit;
use crate::versions::File;
use nibkeep_base::{EntityId, Hash, SpaceId};
use nibkeep_node::{
	Behind, Commit, DeviceRole, ExportKind, FolderPoint, MoveHistory, MoveSecrets, NodeError,
	Problem,
};
use nibkeep_std::CONTENT;

/// For how long a device that proved a copy holds it for the one that asked, and a little.
const HELD: u64 = 660_000;

/// A folder of a test's own.
fn folder(name: &str) -> PathBuf {
	nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), name)
}

/// Has the closed library of `device` hold garbage, sealed, with a key of an infected
/// device's making that calls it `claimed` in `space`, as a sync with that one brings it: with
/// a sealed hash smaller than `than`, if it is given. Returns the garbage's sealed hash.
fn plant_garbage(
	devices: &mut Devices,
	device: usize,
	(space, claimed): (SpaceId, Hash),
	than: Option<Hash>,
) -> Hash {
	let (key, sealed, garbage) = loop {
		let (key, mut garbage) = (devices.rng.key(), Vec::new());
		let sealed =
			nibkeep_crypto::seal_blob(&key, &b"garbage"[..], &mut garbage, &mut devices.rng)
				.expect("seals")
				.sealed;
		if than.is_none_or(|than| sealed < than) {
			break (key, sealed, garbage);
		}
	};
	devices.while_closed(device, |folder, unlocker, rng| {
		common::plant_blob_key(
			folder,
			unlocker,
			space,
			(sealed, Some(&garbage)),
			(claimed, key),
			rng,
		);
	});
	sealed
}

/// Adds a file on `device`, and deletes its original, so that the store alone holds it;
/// returns it, its content and its sealed hash.
fn add_stored(devices: &mut Devices, device: usize, name: &str, data: &[u8]) -> Added {
	let before = devices.sealed(device);
	let (file, content) = devices.add(device, name, data);
	fs::remove_file(devices.original(device, name)).expect("deletes the original");
	let sealed = *devices
		.sealed(device)
		.difference(&before)
		.next()
		.expect("one more");
	Added {
		file,
		content,
		sealed,
	}
}

/// A file added, as [`add_stored`] adds it.
struct Added {
	file: EntityId,
	content: Hash,
	sealed: Hash,
}

/// Whether the store of `device` gives `content` in `space`.
fn reads(devices: &Devices, device: usize, (space, content): (SpaceId, Hash)) -> bool {
	devices.libraries[device]
		.file_content(space, &content, u64::MAX)
		.expect("reads")
		.is_some()
}

/// A NAS and a laptop, which hold a photo in the personal space, and another space of the
/// user's, into which the photo is to move.
fn photo_to_move(name: &str) -> (Devices, usize, SpaceId, Added) {
	let mut devices = Devices::new(name, false);
	let laptop = devices.pair("laptop", None);
	devices.record_endpoints();
	let at = devices.tick();
	let archive = devices.libraries[laptop]
		.create_space("Archive", at, &mut devices.rng)
		.expect("makes the space");
	let photo = add_stored(&mut devices, laptop, "photo.jpg", &bytes(7, 3_000));
	for _ in 0..2 {
		devices.sync(laptop, 0);
	}
	(devices, laptop, archive, photo)
}

/// Moves `file` on `device` into `to`, asking that what stays behind be purged.
fn move_away(devices: &mut Devices, device: usize, file: EntityId, to: SpaceId) -> EntityId {
	let (personal, at) = (devices.personal(), devices.tick());
	devices.libraries[device]
		.move_entity(
			personal,
			file,
			to,
			MoveHistory::Bring,
			Behind::Purge,
			MoveSecrets::Leave,
			at,
			&mut devices.rng,
		)
		.expect("moves")
}

/// Syncs `device` with the NAS until each has the other's latest account.
fn settle(devices: &mut Devices, device: usize) {
	devices.sync(device, 0);
	devices.advance(ACCOUNTS_AGAIN);
	devices.sync(device, 0);
	devices.sync(device, 0);
}

#[test]
fn a_move_copies_a_photo_that_a_key_there_calls_garbage() {
	let (mut devices, laptop, archive, photo) = photo_to_move("forged keys, move");
	plant_garbage(&mut devices, laptop, (archive, photo.content), None);
	move_away(&mut devices, laptop, photo.file, archive);
	assert!(reads(&devices, laptop, (archive, photo.content)));
	settle(&mut devices, laptop);
	let removed = devices.remove(laptop);
	assert_eq!(removed.moves, 1, "{removed:?}");
	devices.sync(laptop, 0);
	for device in [0, laptop] {
		assert!(
			reads(&devices, device, (archive, photo.content)),
			"device {device} lost the photo"
		);
	}
}

#[test]
fn garbage_proven_where_a_photo_went_purges_nothing_that_the_move_left() {
	let (mut devices, laptop, archive, photo) = photo_to_move("forged keys, move proven");
	move_away(&mut devices, laptop, photo.file, archive);
	// Of the copies there, the one with the smallest sealed hash is to be proven.
	let garbage = plant_garbage(
		&mut devices,
		laptop,
		(archive, photo.content),
		Some(photo.sealed),
	);
	settle(&mut devices, laptop);
	assert!(devices.sealed(0).contains(&garbage), "the NAS proves it");
	let personal = devices.personal();
	let removed = devices.remove(laptop);
	assert_eq!(removed.moves, 0, "{removed:?}");
	assert!(reads(&devices, laptop, (personal, photo.content)));
	// Its key is gone, so the photo's own copy is proven next, and what stayed goes.
	settle(&mut devices, laptop);
	assert_eq!(devices.remove(laptop).moves, 1);
	devices.sync(laptop, 0);
	// The NAS, which has both copies there still, opens them in a pass of its own, once it no
	// longer holds the one it proved for the laptop.
	devices.advance(HELD);
	devices.remove(0);
	for device in [0, laptop] {
		assert!(
			reads(&devices, device, (archive, photo.content)),
			"device {device} lost the photo"
		);
		assert!(!reads(&devices, device, (personal, photo.content)));
	}
}

#[test]
fn what_a_move_left_stays_while_its_content_has_no_key_where_it_went() {
	let (mut devices, laptop, archive, photo) = photo_to_move("forged keys, move keyless");
	devices.sync(laptop, 0);
	move_away(&mut devices, laptop, photo.file, archive);
	// The NAS turns against its person: it purges the photo's sealed copy in the new space,
	// and leaves the file that names it.
	let at = devices.tick();
	devices.sync(laptop, 0);
	devices.while_closed(0, |folder, unlocker, rng| {
		common::purge_content(folder, unlocker, (archive, photo.content), at, rng);
	});
	for _ in 0..2 {
		// Each sync also purges what a move left that holds no content that moved.
		devices.sync(laptop, 0);
		devices.advance(ACCOUNTS_AGAIN);
	}
	assert_eq!(devices.remove(laptop).moves, 0);
	let personal = devices.personal();
	assert!(!reads(&devices, laptop, (archive, photo.content)));
	assert!(
		reads(&devices, laptop, (personal, photo.content)),
		"the last copy went"
	);
}

#[test]
fn a_file_added_is_sealed_though_a_key_calls_garbage_its_content() {
	let mut devices = Devices::new("forged keys, add", false);
	let personal = devices.personal();
	let photo = bytes(7, 3_000);
	plant_garbage(&mut devices, 0, (personal, Hash::of(&photo)), None);
	let (_, content) = devices.add(0, "photo.jpg", &photo);
	fs::remove_file(devices.original(0, "photo.jpg")).expect("deletes the original");
	assert_eq!(devices.sealed(0).len(), 2);
	assert!(reads(&devices, 0, (personal, content)));
}

#[test]
fn an_import_of_an_export_seals_what_a_key_calls_garbage() {
	let mut devices = Devices::new("forged keys, import", false);
	let laptop = devices.pair("laptop", None);
	let personal = devices.personal();
	let (_, photo) = devices.add(laptop, "photo.jpg", &bytes(7, 3_000));
	let export = folder("forged keys, import, exported").join("export");
	devices.libraries[laptop]
		.export(personal, &export, ExportKind::Full)
		.expect("exports");
	plant_garbage(&mut devices, 0, (personal, photo), None);
	let at = devices.tick();
	let imported = devices.libraries[0]
		.import(personal, &export, at, &mut devices.rng)
		.expect("imports");
	assert_eq!(imported.files, 1);
	assert!(reads(&devices, 0, (personal, photo)));
}

#[test]
fn a_checkout_that_ends_seals_what_a_key_calls_garbage() {
	let mut devices = Devices::new("forged keys, checkout", false);
	let personal = devices.personal();
	let photo = add_stored(&mut devices, 0, "photo.jpg", &bytes(7, 3_000));
	let out = folder("forged keys, checkout, out");
	let at = devices.tick();
	let checked_out = devices.libraries[0]
		.checkout(personal, photo.file, &out, at, &mut devices.rng)
		.expect("checks out");
	// The store lost the photo's own copy, as a disk may, and got garbage called the photo.
	devices.lose(0, &photo.sealed);
	plant_garbage(&mut devices, 0, (personal, photo.content), None);
	let at = devices.tick();
	let ended = devices.libraries[0]
		.end_checkout(personal, checked_out.checkout, at, &mut devices.rng)
		.expect("ends");
	assert!(ended.deleted);
	assert!(ended.sealed);
	assert!(reads(&devices, 0, (personal, photo.content)));
}

#[test]
fn a_copy_of_an_older_version_that_a_key_calls_garbage_is_no_older_version() {
	let mut devices = Devices::new("forged keys, folder", false);
	let laptop = devices.pair("laptop", None);
	let personal = devices.personal();
	let root = folder("forged keys, folder, on laptop");
	fs::write(root.join("notes.md"), "first\n").expect("writes");
	let at = devices.tick();
	let notes = devices.libraries[laptop]
		.start_place(personal, &root, Some("Start"), at, &mut devices.rng)
		.expect("starts")
		.folder;
	let first = *devices.sealed(laptop).first().expect("the first version");
	fs::write(root.join("notes.md"), "second\n").expect("writes");
	let at = devices.tick();
	devices.libraries[laptop]
		.commit_place(
			personal,
			notes,
			&Commit::new(Some("Second")),
			at,
			&mut devices.rng,
		)
		.expect("commits");
	devices.sync(laptop, 0);
	devices.sync(laptop, 0);
	// The NAS's copy of the first version is garbage, by a key that calls it that version.
	devices.lose(0, &first);
	plant_garbage(&mut devices, 0, (personal, Hash::of(b"first\n")), None);
	let here = folder("forged keys, folder, on nas");
	fs::write(here.join("notes.md"), "first\n").expect("writes");
	let at = devices.tick();
	let written = devices.libraries[0]
		.write_folder(
			personal,
			notes,
			&here,
			FolderPoint::Now,
			at,
			&mut devices.rng,
		)
		.expect("writes over what is there");
	nibkeep_testkit::assert_empty!(written.older);
	assert_eq!(written.differing, ["notes.md"]);
	devices.libraries[0]
		.update_place(personal, notes)
		.expect("updates");
	assert_eq!(
		fs::read_to_string(here.join("notes.md")).expect("reads"),
		"first\n",
		"an update wrote over the only copy of it"
	);
}

/// Has the closed library of `to` hold the sealed blob `sealed` of `from`, a good one, with a
/// key of an infected device's making that calls it something else, `claimed`.
fn plant_good(devices: &mut Devices, (from, to): (usize, usize), sealed: Hash, claimed: Hash) {
	let blob = devices.sealed_bytes(from, &sealed);
	let (personal, key) = (devices.personal(), devices.rng.key());
	devices.while_closed(to, |folder, unlocker, rng| {
		common::plant_blob_key(
			folder,
			unlocker,
			personal,
			(sealed, Some(&blob)),
			(claimed, key),
			rng,
		);
	});
}

/// A NAS and a laptop that hold a photo and a document, whose sealed copy a forged key, which
/// the NAS had before the document's own, calls the photo.
fn document_called_a_photo(name: &str) -> (Devices, usize, Added, Added) {
	let mut devices = Devices::new(name, false);
	let laptop = devices.pair("laptop", None);
	devices.record_endpoints();
	let photo = add_stored(&mut devices, laptop, "photo.jpg", &bytes(7, 3_000));
	devices.sync(laptop, 0);
	let document = add_stored(&mut devices, laptop, "will.pdf", &bytes(9, 4_000));
	plant_good(&mut devices, (laptop, 0), document.sealed, photo.content);
	devices.sync(laptop, 0);
	devices.sync(laptop, 0);
	(devices, laptop, photo, document)
}

/// Purges the content of `file` on `device`.
fn purge(devices: &mut Devices, device: usize, file: EntityId) -> Result<usize, NodeError> {
	let (personal, at) = (devices.personal(), devices.tick());
	devices.libraries[device]
		.purge(personal, file, &CONTENT, None, at, &mut devices.rng)
		.map(|purge| purge.blobs)
}

#[test]
fn a_purge_of_a_photo_leaves_a_document_that_a_key_calls_the_photo() {
	let (mut devices, laptop, photo, document) = document_called_a_photo("forged keys, purge");
	assert_eq!(purge(&mut devices, 0, photo.file).expect("purges"), 1);
	devices.sync(laptop, 0);
	let personal = devices.personal();
	for device in [0, laptop] {
		// The laptop has the forged key too, and tells it from the document's own by a check.
		let at = devices.tick();
		devices.libraries[device].verify(at).expect("verifies");
		assert!(!reads(&devices, device, (personal, photo.content)));
		assert!(
			reads(&devices, device, (personal, document.content)),
			"device {device} lost the document"
		);
	}
}

#[test]
fn a_purge_takes_a_photo_that_a_key_calls_something_else() {
	let mut devices = Devices::new("forged keys, purge hidden", false);
	let laptop = devices.pair("laptop", None);
	let personal = devices.personal();
	let photo = add_stored(&mut devices, laptop, "photo.jpg", &bytes(7, 3_000));
	plant_good(
		&mut devices,
		(laptop, 0),
		photo.sealed,
		Hash::of(b"something else"),
	);
	devices.sync(laptop, 0);
	devices.sync(laptop, 0);
	assert_eq!(purge(&mut devices, 0, photo.file).expect("purges"), 1);
	devices.sync(laptop, 0);
	for device in [0, laptop] {
		assert!(!reads(&devices, device, (personal, photo.content)));
		nibkeep_testkit::assert_empty!(devices.sealed(device));
	}
}

#[test]
fn a_device_that_cannot_tell_a_photo_from_a_document_purges_neither() {
	let (mut devices, laptop, photo, document) =
		document_called_a_photo("forged keys, purge unheld");
	// The NAS lost its copies, as a disk may, so that it has nothing to read.
	for added in [&photo, &document] {
		devices.lose(0, &added.sealed);
	}
	let personal = devices.personal();
	let previewed = devices.libraries[0].purgeable(personal, photo.file, &CONTENT, None);
	assert!(matches!(previewed, Err(NodeError::BlobKeysDisagree(_))));
	assert!(matches!(
		purge(&mut devices, 0, photo.file),
		Err(NodeError::BlobKeysDisagree(_))
	));
	// The laptop has both, and tells them apart.
	assert_eq!(purge(&mut devices, laptop, photo.file).expect("purges"), 1);
	devices.sync(laptop, 0);
	let at = devices.tick();
	devices.libraries[laptop].verify(at).expect("verifies");
	assert!(!reads(&devices, laptop, (personal, photo.content)));
	assert!(reads(&devices, laptop, (personal, document.content)));
}

#[test]
fn keys_of_a_blob_that_no_device_has_hold_up_no_purge() {
	let mut devices = Devices::new("forged keys, purge of nothing", false);
	let laptop = devices.pair("laptop", None);
	devices.record_endpoints();
	let personal = devices.personal();
	let photo = add_stored(&mut devices, laptop, "photo.jpg", &bytes(7, 3_000));
	settle(&mut devices, laptop);
	// Two keys of a sealed blob that never was: one calls it the photo, the other not.
	let nothing = Hash::of(b"no sealed blob");
	for claimed in [photo.content, Hash::of(b"something else")] {
		let key = devices.rng.key();
		devices.while_closed(0, |folder, unlocker, rng| {
			common::plant_blob_key(
				folder,
				unlocker,
				personal,
				(nothing, None),
				(claimed, key),
				rng,
			);
		});
	}
	purge(&mut devices, 0, photo.file).expect("purges");
	devices.sync(laptop, 0);
	for device in [0, laptop] {
		assert!(!reads(&devices, device, (personal, photo.content)));
		assert!(!devices.sealed(device).contains(&photo.sealed));
	}
}

#[test]
fn an_original_stands_for_no_sealed_copy_that_a_key_alone_calls_its_content() {
	let mut devices = Devices::new("forged keys, in place", true);
	let laptop = devices.pair("laptop", None);
	devices.record_endpoints();
	let personal = devices.personal();
	let (film, content) = devices.add(laptop, "film.mkv", &bytes(9, 40_000));
	let films = *devices.sealed(laptop).first().expect("the film");
	let replaceable = devices.libraries[laptop]
		.policies(personal)
		.expect("lists")
		.into_iter()
		.find(|policy| policy.name.as_deref() == Some("Replaceable"))
		.expect("a Replaceable policy")
		.id;
	let at = devices.tick();
	devices.libraries[laptop]
		.set_policy(personal, film, Some(replaceable), at, &mut devices.rng)
		.expect("sets");
	// Which counts for removals once the laptop has known it for 30 days.
	assert_eq!(devices.remove(laptop).copies, 0);
	devices.advance(MARKS_STAND);
	// The laptop has a document of the NAS's, whose only key there calls it the film.
	let document = add_stored(&mut devices, 0, "will.pdf", &bytes(11, 4_000));
	plant_good(&mut devices, (0, laptop), document.sealed, content);
	for _ in 0..2 {
		devices.remove(laptop);
	}
	let left = devices.sealed(laptop);
	assert!(!left.contains(&films), "the original stands for the film");
	assert!(left.contains(&document.sealed), "the document went");
}

#[test]
fn a_photo_that_a_key_calls_a_secret_reads_until_a_check_shows_the_key_wrong() {
	const SECRETS: &str = "the secrets' own";
	let mut devices = Devices::new("photo called a secret", false);
	let personal = devices.personal();
	let photo = add_stored(&mut devices, 0, "photo.jpg", &bytes(7, 3_000));
	let protection = nibkeep_node::NewProtection::Passphrase(
		SECRETS,
		nibkeep_crypto::PassphraseParams::new(64, 1, 1).expect("valid"),
	);
	let at = devices.tick();
	devices.libraries[0]
		.set_up_secrets(&protection, at, &mut devices.rng)
		.expect("sets the secrets up");
	// An infected device that holds the secrets makes a key of nothing for the photo, as the
	// sync with it brings it.
	let forged = devices.rng.key();
	devices.while_closed(0, |folder, unlocker, rng| {
		let (replica, mut keys) = common::replica_keys(folder, unlocker, personal);
		let key_file =
			nibkeep_keys::KeyFile::read(&common::replica_folder(folder).join("keys.cbor"))
				.expect("reads");
		let key = (key_file.unlock_secrets(&nibkeep_node::Unlocker::Passphrase(SECRETS)))
			.expect("unlocks");
		for (&epoch, secrets) in &key_file.secrets(&key).expect("opens").spaces[&personal] {
			keys.insert_secrets(epoch, secrets.clone());
		}
		let mut infected = nibkeep_log::Log::new(personal, nibkeep_time::Clock::new(600_000));
		infected
			.add_secret_blob_key(photo.content, photo.sealed, forged, &keys, rng)
			.expect("wraps the key");
		let wrapped = (infected.wrapped_blob_keys_of(&photo.sealed)).expect("reads")[0].clone();
		nibkeep_store::StoredLog::open(
			&nibkeep_store::log_path(&common::replica_folder(folder), personal),
			personal,
			&keys,
			&replica.storage,
			600_000,
			[],
		)
		.expect("opens the log")
		.receive_blob_key(photo.sealed, wrapped, &keys)
		.expect("keeps the key");
	});
	let unlocker = nibkeep_node::Unlocker::Passphrase(SECRETS);
	(devices.libraries[0].unlock_secrets(&unlocker)).expect("unlocks");
	assert!(reads(&devices, 0, (personal, photo.content)));

	let mut found = Vec::new();
	for _ in 0..2 {
		let at = devices.tick();
		let report = devices.libraries[0].verify(at).expect("verifies");
		found.push(report.spaces[0].problems.clone());
		assert!(reads(&devices, 0, (personal, photo.content)));
	}
	assert_eq!(found, [vec![Problem::WrongBlobKey(photo.content)], vec![]]);
	assert_eq!(purge(&mut devices, 0, photo.file).expect("purges"), 1);
}

/// A device that holds a photo is brought garbage that a key calls the photo: the photo reads
/// there all the same. One that comes later asks for one of the two alone, by their sealed
/// hashes, and where that is the garbage, a check there brings it the photo.
#[test]
fn a_photo_reads_on_a_device_that_garbage_comes_to_under_its_name() {
	for smaller in [true, false] {
		let mut devices = Devices::new(&format!("photo beside garbage {smaller}"), false);
		let laptop = devices.pair("laptop", None);
		let infected = devices.pair("infected", None);
		let personal = devices.personal();
		let photo = add_stored(&mut devices, 0, "photo.jpg", &bytes(7, 3_000));
		for device in [laptop, infected] {
			settle(&mut devices, device);
		}
		let than = smaller.then_some(photo.sealed);
		plant_garbage(&mut devices, infected, (personal, photo.content), than);
		for _ in 0..2 {
			devices.advance(ACCOUNTS_AGAIN);
			devices.sync(infected, laptop);
			settle(&mut devices, laptop);
			for device in [0, laptop] {
				assert!(
					reads(&devices, device, (personal, photo.content)),
					"{device}"
				);
			}
		}
		let phone = devices.pair("phone", None);
		devices.sync(infected, 0);
		devices.sync(infected, phone);
		settle(&mut devices, phone);
		assert_eq!(reads(&devices, phone, (personal, photo.content)), !smaller);
		let at = devices.tick();
		devices.libraries[phone].verify(at).expect("verifies");
		settle(&mut devices, phone);
		assert!(reads(&devices, phone, (personal, photo.content)));
	}
}

/// A key that an infected device makes for a sealed blob of others', and which calls it an old
/// version of a file, hides none on the devices that read that version from a pack.
#[test]
fn every_version_reads_on_devices_that_a_wrong_key_comes_to() {
	const VERSIONS: usize = 100;
	let mut devices = Devices::new("versions beside a wrong key", true);
	let laptop = devices.pair("laptop", None);
	devices.mark(laptop, DeviceRole::Archive, None);
	let infected = devices.pair("infected", None);
	let personal = devices.personal();
	let mut file = File::new(&mut devices, 0, "versions.bin", bytes(1, 4_500));
	edit(&mut devices, &mut file, VERSIONS);
	assert_eq!(devices.tend(0).made.len(), 1);
	for device in [laptop, infected] {
		settle(&mut devices, device);
	}
	devices.tend(laptop);
	let all: Vec<usize> = (0..VERSIONS).collect();
	assert_eq!(file.held_on(&devices, laptop), all);

	let known = devices.sealed(laptop);
	let held = *(known.intersection(&devices.sealed(0)).next()).expect("both hold one");
	for version in [2, 8, 20, 50] {
		let claimed = Hash::of(&file.versions[version]);
		let key = devices.rng.key();
		devices.while_closed(infected, |folder, unlocker, rng| {
			let claim = (claimed, key);
			common::plant_blob_key(folder, unlocker, personal, (held, None), claim, rng);
		});
	}
	devices.sync(infected, laptop);
	settle(&mut devices, laptop);
	for device in [0, laptop] {
		assert_eq!(file.held_on(&devices, device), all, "{device}");
	}
}
