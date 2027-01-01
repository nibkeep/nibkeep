//! Saves of secret files: kept while the secrets are locked, read only while they are unlocked
//! ([technical design: kept saves]).
//!
//! [technical design: kept saves]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#1510-kept-saves

use std::fs;

use nibkeep_crypto::PassphraseParams;
use nibkeep_node::{Commit, FolderPoint, Library, NewProtection, NodeError, Save, Saved, Unlocker};
use nibkeep_std::SECRET_CONTENT;
use nibkeep_testkit::assert_empty;

use crate::common::copies::{DESK, Devices, scratch};
use crate::common::now;
use crate::place_saves::{Place, list};

pub(crate) const SECRETS: Unlocker<'static> = Unlocker::Passphrase("tr0ub4dor");

/// A place whose library has secrets, unlocked, and that holds a secret file as committed.
pub(crate) fn with_secret(name: &str, content: &str) -> Place {
	let mut place = Place::new(name);
	let protection =
		NewProtection::Passphrase("tr0ub4dor", PassphraseParams::new(64, 1, 1).expect("valid"));
	(place.library)
		.set_up_secrets(&protection, now(), &mut place.rng)
		.expect("sets up the secrets");
	commit(&mut place, content);
	place
}

/// Writes the secret file and commits it.
fn commit(place: &mut Place, content: &str) {
	place.write(".env", content);
	place.commit(&Commit::new(Some("The token")));
}

/// Writes the secret file and looks at the place, which keeps it.
fn save(place: &mut Place, content: &str) {
	place.write(".env", content);
	assert_empty!(place.status().not_kept);
}

fn held(library: &Library, save: &Save) -> String {
	let held = library
		.saves()
		.expect("the person's")
		.open_secret(save)
		.expect("opens");
	String::from_utf8(held.to_vec()).expect("text")
}

/// What each save of the place holds, the newest first.
pub(crate) fn all_held(place: &Place) -> Vec<String> {
	(list(&place.library, place.folder).iter())
		.map(|save| held(&place.library, save))
		.collect()
}

#[test]
fn a_secret_file_is_kept_while_the_secrets_are_locked_and_read_once_they_are_not() {
	let mut place = with_secret("saves of a secret", "TOKEN=one\n");
	assert_empty!(list(&place.library, place.folder));
	place.library.lock_secrets();
	save(&mut place, "TOKEN=two\n");
	save(&mut place, "TOKEN=three\n");
	// Known by its looks, it is not kept again.
	assert_eq!(place.status().read, 1);
	let saves = list(&place.library, place.folder);
	assert_eq!(saves.len(), 2);
	assert!((saves.iter()).all(|save| matches!(save.saved, Saved::Secret { .. })));
	assert!(saves[0].entity.is_some());
	assert_eq!(saves[0].from.len(), 1);
	for refused in [
		place
			.library
			.saves()
			.expect("the person's")
			.open_secret(&saves[1])
			.map(drop),
		place
			.library
			.saves()
			.expect("the person's")
			.restore(&saves[1])
			.map(drop),
	] {
		assert!(
			matches!(refused, Err(NodeError::SecretsLocked)),
			"{refused:?}"
		);
	}
	assert!(
		place
			.library
			.saves()
			.expect("the person's")
			.open(&saves[1])
			.is_err()
	);
	// Nothing shows what it holds but by saying that it changed.
	let shown = (place.library)
		.saves()
		.expect("the person's")
		.diff((&saves[1], Some(&saves[0])), (true, 3))
		.expect("compares");
	assert!(shown[0].secret && shown[0].patch.is_none());
	place.library.unlock_secrets(&SECRETS).expect("unlocks");
	assert_eq!(all_held(&place), ["TOKEN=three\n", "TOKEN=two\n"]);
	let shown = (place.library)
		.saves()
		.expect("the person's")
		.diff((&saves[1], Some(&saves[0])), (true, 0))
		.expect("compares");
	let patch = shown[0].patch.as_deref().expect("a patch");
	assert!(patch.ends_with("\n-TOKEN=two\n+TOKEN=three\n"), "{patch}");
	// It goes back, and what it writes over is kept.
	place.write(".env", "TOKEN=four\n");
	let written = place
		.library
		.saves()
		.expect("the person's")
		.restore(&saves[1])
		.expect("restores");
	assert_eq!(written.written, [".env"]);
	assert_eq!(written.kept.len(), 1);
	assert_eq!(place.read(".env"), "TOKEN=two\n");
	assert_eq!(all_held(&place)[0], "TOKEN=four\n");
	assert!(nibkeep_testkit::is_private(&place.root.join(".env")));
	let again = place
		.library
		.saves()
		.expect("the person's")
		.restore(&saves[1])
		.expect("restores");
	assert_empty!(again.written);
	// A commit makes them past, as of any file, and has the one it records.
	place.commit(&Commit::new(Some("Two")));
	assert!((list(&place.library, place.folder).iter()).all(|save| save.is_past));
	assert_eq!(all_held(&place), ["TOKEN=four\n", "TOKEN=three\n"]);
}

#[test]
fn a_new_secret_file_is_kept_sealed_also_when_it_is_written_over() {
	let mut place = with_secret("saves of new secrets", "TOKEN=one\n");
	fs::create_dir(place.root.join("keys")).expect("makes a folder");
	place.write("keys/.nibsecret", "*.txt\n");
	place.write("keys/own.txt", "the first key\n");
	place.status();
	let is_secret = |save: &&Save| matches!(save.saved, Saved::Secret { .. });
	let saves = list(&place.library, place.folder);
	let secret: Vec<Save> = saves.iter().filter(is_secret).cloned().collect();
	assert_eq!(secret.len(), 1);
	assert_eq!(secret[0].path, "keys/own.txt");
	// The copy that a save is written over is not looked at by a status first.
	place.write("keys/own.txt", "the second key\n");
	place
		.library
		.saves()
		.expect("the person's")
		.restore(&secret[0])
		.expect("restores");
	assert_eq!(place.read("keys/own.txt"), "the first key\n");
	let saves = list(&place.library, place.folder);
	assert!(is_secret(&&saves[0]), "{:?}", saves[0]);
	assert_eq!(held(&place.library, &saves[0]), "the second key\n");
}

#[test]
fn a_secret_file_is_not_kept_where_there_are_no_secrets_and_the_status_says_so() {
	let mut place = Place::new("saves of a secret, none set up");
	place.write(".env", "TOKEN=one\n");
	place.write("a.md", "a, edited\n");
	let status = place.status();
	assert_eq!(status.not_kept.len(), 1);
	assert_eq!(status.not_kept[0].0, ".env");
	let saves = list(&place.library, place.folder);
	assert_eq!(saves.len(), 1);
	assert_eq!(saves[0].path, "a.md");
}

#[test]
fn a_file_made_secret_leaves_no_save_from_before() {
	let mut place = with_secret("saves of a file made secret", "TOKEN=one\n");
	place.write("token.txt", "the first\n");
	place.status();
	place.write("token.txt", "the second\n");
	place.write("a.md", "a, edited\n");
	place.status();
	assert_eq!(list(&place.library, place.folder).len(), 3);
	place.write("b.md", "b, with a token\n");
	place.status();
	// One that is new, and one that the space has as an ordinary file.
	let secret = ["token.txt", "b.md"].map(str::to_owned).to_vec();
	place.commit(&Commit::new(Some("A token")).with_secret(secret));
	assert_empty!(list(&place.library, place.folder));
	place.write("token.txt", "the third\n");
	place.status();
	assert_eq!(all_held(&place), ["the third\n"]);
}

#[test]
fn a_purge_reaches_the_saves_of_a_secret_file() {
	let mut place = with_secret("saves of a purged secret", "TOKEN=one\n");
	save(&mut place, "TOKEN=draft\n");
	commit(&mut place, "TOKEN=two\n");
	save(&mut place, "TOKEN=one\n");
	save(&mut place, "TOKEN=three\n");
	assert_eq!(
		all_held(&place),
		["TOKEN=three\n", "TOKEN=one\n", "TOKEN=draft\n"]
	);
	// The one that holds what was purged goes, and the one that was edited from it.
	place.purge_version_of((".env", &SECRET_CONTENT), b"TOKEN=one\n");
	assert_empty!(place.status().not_kept);
	assert_eq!(all_held(&place), ["TOKEN=three\n"]);
}

#[test]
fn a_purge_taken_in_with_the_secrets_locked_takes_all_that_may_hold_it() {
	let mut place = with_secret("saves of a secret purged, locked", "TOKEN=one\n");
	save(&mut place, "TOKEN=draft\n");
	commit(&mut place, "TOKEN=two\n");
	save(&mut place, "TOKEN=one\n");
	place.write("a.md", "a, edited\n");
	place.purge_version_of((".env", &SECRET_CONTENT), b"TOKEN=one\n");
	place.library.lock_secrets();
	place.write(".env", "TOKEN=three\n");
	place.status();
	place.library.unlock_secrets(&SECRETS).expect("unlocks");
	let saves = list(&place.library, place.folder);
	let secret: Vec<String> = (saves.iter())
		.filter(|save| save.path == ".env")
		.map(|save| held(&place.library, save))
		.collect();
	assert_eq!(secret, ["TOKEN=three\n"]);
	assert_eq!(saves.len(), 2);
}

/// A program may have unlocked them for the person before it serves a client.
#[test]
fn an_ai_client_never_has_the_secrets_of_the_library_that_it_works_on() {
	let mut place = with_secret("secrets of an AI client", "TOKEN=one\n");
	let personal = place.library.personal_space();
	assert!(place.library.secrets_unlocked(personal));
	let key = Library::secrets_key(place.library.directory(), &SECRETS).expect("opens");
	(place.library.enable_ai_agents(&mut place.rng)).expect("allows");
	(place.library)
		.act_as_ai_agent("a client", now() + 9_000, &mut place.rng)
		.expect("acts");
	assert!(!place.library.secrets_unlocked(personal));
	assert!(matches!(
		place.library.unlock_secrets_with(&key),
		Err(NodeError::AiAgentMayNot(_))
	));
	assert!(!place.library.unlock_kept_secrets().expect("reads"));
	assert!(!place.library.secrets_unlocked(personal));
}

/// Two devices whose folders held the same secret file before the desk took its own for the
/// library's folder, with its secrets locked: so the desk could not tell, and kept a save.
fn with_a_copy_taken_in_locked(name: &str) -> Devices {
	let token = b"TOKEN=one\n";
	let mut devices = Devices::with_secrets(name, 1, &[(".env", token)]);
	let root = scratch(&format!("{name}, the desk's own"));
	devices.join_without_copy("desk", root.clone());
	devices.write(DESK, ".env", token);
	let (folder, at) = (devices.folder, devices.tick());
	let desk = &mut devices.libraries[DESK];
	desk.lock_secrets();
	let personal = desk.personal_space();
	desk.write_folder(
		personal,
		folder,
		&root,
		FolderPoint::Now,
		at,
		&mut devices.rng,
	)
	.expect("takes the folder");
	devices.status(DESK);
	let saves = list(&devices.libraries[DESK], folder);
	assert_eq!(saves.len(), 1);
	assert!(matches!(saves[0].saved, Saved::Secret { .. }));
	assert!(!saves[0].is_past);
	devices
}

#[test]
fn a_save_of_a_secret_file_goes_once_the_secrets_tell_that_a_version_holds_it() {
	let mut devices = with_a_copy_taken_in_locked("saves of a secret taken in");
	let desk = &mut devices.libraries[DESK];
	desk.unlock_secrets(&SECRETS).expect("unlocks");
	assert_empty!(devices.status(DESK).changes);
	assert_empty!(list(&devices.libraries[DESK], devices.folder));
}

#[test]
fn a_save_of_a_secret_file_left_open_is_past_once_its_copy_is_known_also_when_locked() {
	let mut devices = with_a_copy_taken_in_locked("saves of a secret left open");
	// The saves from before the desk could tell, as a version that did not note it left them.
	let kept = (devices.libraries[DESK].directory()).join("saves.sqlite");
	let before = kept.with_file_name("saves before");
	devices.while_closed(DESK, || {
		fs::copy(&kept, &before).expect("copies");
	});
	let desk = &mut devices.libraries[DESK];
	desk.unlock_secrets(&SECRETS).expect("unlocks");
	assert_empty!(devices.status(DESK).changes);
	devices.while_closed(DESK, || {
		fs::rename(&before, &kept).expect("puts back");
	});
	devices.libraries[DESK].lock_secrets();
	assert_empty!(devices.status(DESK).changes);
	let saves = list(&devices.libraries[DESK], devices.folder);
	assert_eq!(saves.len(), 1);
	assert!(saves[0].is_past && saves[0].entity.is_some());
}
