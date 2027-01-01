//! The keystore that the app's hook gives: looked for again while the hook gives none, as
//! on a phone before the app's code gave it what it needs, kept once found, and kept away
//! for good where tests set `NIBKEEP_NO_KEYSTORE`. A program of its own, as it sets the
//! process's default keystore, whose tests each run in a child of their own.

#![allow(clippy::disallowed_methods, clippy::disallowed_macros)] // Tests may.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use keyring_core::CredentialStore;
use nibkeep_app::{App, keystore, setup};
use nibkeep_node::{Library, NewProtection, REPLACED_LIBRARY, Unlocker};

/// Set in the child that runs a test, each in a process of its own.
const CHILD: &str = "NIBKEEP_APP_KEYSTORE_CHILD";

/// Whether the app's hook gives a keystore yet.
static READY: AtomicBool = AtomicBool::new(false);

/// How many times the app's hook was asked.
static ASKED: AtomicUsize = AtomicUsize::new(0);

/// The app's hook: a keystore in memory, once it is ready.
fn hook() -> Option<Arc<CredentialStore>> {
	ASKED.fetch_add(1, Ordering::SeqCst);
	READY
		.load(Ordering::SeqCst)
		.then(|| -> Arc<CredentialStore> {
			keyring_core::mock::Store::new().expect("a mock store")
		})
}

/// The app of the tests: it reads no secrets.
static APP: App = App {
	name: "Example",
	keystore: hook,
	secrets: None,
	thumbnailer: None,
	let_go: || {},
};

/// Runs this test again in a child, with `NIBKEEP_NO_KEYSTORE` set if `kept_away`, or
/// without it whatever the tests run with, unless this is that child: whether it is.
fn in_child(kept_away: bool) -> bool {
	if std::env::var_os(CHILD).is_some() {
		return true;
	}
	let mut child = Command::new(std::env::current_exe().expect("this test"));
	child
		.args(["--exact", &nibkeep_testkit::this_test(), "--nocapture"])
		.env(CHILD, "1");
	if kept_away {
		child.env("NIBKEEP_NO_KEYSTORE", "1");
	} else {
		child.env_remove("NIBKEEP_NO_KEYSTORE");
	}
	let ran = child.output().expect("runs the child");
	let said = format!(
		"{}{}",
		String::from_utf8_lossy(&ran.stdout),
		String::from_utf8_lossy(&ran.stderr)
	);
	assert!(ran.status.success(), "{said}");
	assert!(said.contains("1 passed"), "the child ran the test: {said}");
	false
}

#[test]
#[cfg_attr(target_os = "ios", ignore = "an iOS app may not start a process")]
fn keystore_is_looked_for_until_the_app_gives_one_and_kept_then() {
	if !in_child(false) {
		return;
	}
	assert!(!keystore::keystore(), "none before the app names itself");
	assert_eq!(ASKED.load(Ordering::SeqCst), 0);
	nibkeep_app::start(&APP);
	assert!(!keystore::keystore(), "none yet");
	assert!(!keystore::keystore(), "still none");
	assert_eq!(ASKED.load(Ordering::SeqCst), 2, "asked each time");
	READY.store(true, Ordering::SeqCst);
	assert!(keystore::keystore(), "the one given");
	READY.store(false, Ordering::SeqCst);
	assert!(keystore::keystore(), "kept");
	assert_eq!(ASKED.load(Ordering::SeqCst), 3, "not asked again");
}

#[test]
#[cfg_attr(target_os = "ios", ignore = "an iOS app may not start a process")]
fn keystore_is_kept_away_where_tests_say_so() {
	if !in_child(true) {
		return;
	}
	READY.store(true, Ordering::SeqCst);
	nibkeep_app::start(&APP);
	assert!(!keystore::keystore(), "none, though the app gives one");
	assert!(!keystore::keystore(), "for good");
	assert_eq!(ASKED.load(Ordering::SeqCst), 0, "the app is never asked");
}

/// A folder of the test's own, with a library whose key the keystore in memory keeps: the
/// folder, and its text.
fn with_library(name: &str) -> (PathBuf, String) {
	READY.store(true, Ordering::SeqCst);
	nibkeep_app::start(&APP);
	assert!(keystore::keystore(), "the one in memory");
	let folder = nibkeep_testkit::empty_directory(std::env::temp_dir().join("nibkeep-app"), name);
	let text = folder.to_str().expect("UTF-8").to_owned();
	setup::create_library(&text, ("Alex", "phone"), &BY_KEYSTORE)
		.map_err(|failure| failure.answer())
		.expect("makes the library");
	(folder, text)
}

const BY_KEYSTORE: setup::Protect<'_> = setup::Protect {
	passphrase: "",
	keystore: true,
};

/// Whether the library in `folder` opens with the key that the keystore keeps.
fn opens(folder: &Path) -> bool {
	Library::open(&folder.join(".nib"), &Unlocker::Keystore).is_ok()
}

/// The app's look at a folder, as it starts.
fn look(folder: &str) {
	setup::library_at(folder)
		.map_err(|failure| failure.answer())
		.expect("looks at the folder");
}

/// Copies the key file of the replica of `folder`'s library into a library's directory at `to`.
fn copy_keys(folder: &Path, to: &Path) {
	let replica = Library::replica_folder(&folder.join(".nib")).expect("a replica");
	let planted = to.join("replicas").join("planted");
	std::fs::create_dir_all(&planted).expect("makes folders");
	std::fs::copy(replica.join("keys.cbor"), planted.join("keys.cbor")).expect("copies");
}

#[test]
#[cfg_attr(target_os = "ios", ignore = "an iOS app may not start a process")]
fn a_folder_with_the_name_of_a_replaced_library_takes_no_key_and_stays() {
	if !in_child(false) {
		return;
	}
	let (folder, text) = with_library("named as replaced");
	// As an archive unpacked there may hold it.
	let planted = folder.join(REPLACED_LIBRARY);
	copy_keys(&folder, &planted);
	look(&text);
	assert!(opens(&folder), "its key is there still");
	assert!(planted.join("replicas/planted/keys.cbor").exists(), "stays");
	// Nor does joining another library in its place take the folder for its own.
	let failed = setup::join_library(&text, ("1", None, "phone"), &BY_KEYSTORE, None, true);
	assert!(failed.is_err(), "no such code");
	let refused = setup::join_library(&text, ("11111111", None, "phone"), &BY_KEYSTORE, None, true);
	let said = refused.err().expect("refused").answer().to_string();
	assert!(said.contains(REPLACED_LIBRARY), "{said}");
	assert!(opens(&folder), "the library is where it was");
	assert!(planted.join("replicas/planted/keys.cbor").exists(), "stays");
}

#[test]
#[cfg_attr(target_os = "ios", ignore = "an iOS app may not start a process")]
fn a_link_with_the_name_of_a_replaced_library_takes_no_key() {
	if !in_child(false) {
		return;
	}
	let (folder, text) = with_library("linked as replaced");
	let data = folder.join(".nib");
	std::fs::write(data.join("replaces"), "joined").expect("writes");
	#[cfg(unix)]
	std::os::unix::fs::symlink(".nib", folder.join(REPLACED_LIBRARY)).expect("links");
	#[cfg(windows)]
	{
		let made = Command::new("cmd")
			.args(["/d", "/c", "mklink", "/J"])
			.args([&folder.join(REPLACED_LIBRARY), &data])
			.output()
			.expect("runs cmd");
		assert!(made.status.success(), "{made:?}");
	}
	look(&text);
	assert!(opens(&folder), "its key is there still");
}

#[test]
#[cfg_attr(target_os = "ios", ignore = "an iOS app may not start a process")]
fn a_library_set_aside_comes_back_unless_the_one_in_its_place_was_joined() {
	if !in_child(false) {
		return;
	}
	let (folder, text) = with_library("set aside");
	let (data, aside) = (folder.join(".nib"), folder.join(REPLACED_LIBRARY));
	// Cut short before the new library's directory was made, and before its note was.
	std::fs::rename(&data, &aside).expect("sets aside");
	look(&text);
	assert!(opens(&folder), "back");
	std::fs::rename(&data, &aside).expect("sets aside");
	std::fs::create_dir(&data).expect("makes a folder");
	look(&text);
	assert!(opens(&folder), "back");
	// Cut short while joining: a library is there that opens, and holds nothing yet.
	std::fs::rename(&data, &aside).expect("sets aside");
	setup::create_library(&text, ("Alex", "phone"), &BY_KEYSTORE)
		.map_err(|failure| failure.answer())
		.expect("makes the library");
	let new = Library::replica_folder(&data).expect("a replica");
	std::fs::write(data.join("replaces"), "").expect("writes");
	look(&text);
	assert!(opens(&folder), "back");
	assert!(!new.exists() && !aside.exists(), "the unfinished one went");
	// Joined, but what it replaced did not go yet.
	std::fs::rename(&data, &aside).expect("sets aside");
	setup::create_library(&text, ("Alex", "phone"), &BY_KEYSTORE)
		.map_err(|failure| failure.answer())
		.expect("makes the library");
	std::fs::write(data.join("replaces"), "joined").expect("writes");
	look(&text);
	assert!(opens(&folder), "the new one");
	assert!(!aside.exists(), "the old one went");
	assert!(!data.join("replaces").exists(), "and the note with it");
}

#[test]
#[cfg_attr(target_os = "ios", ignore = "an iOS app may not start a process")]
fn joining_that_fails_brings_back_the_library_it_was_to_replace() {
	if !in_child(false) {
		return;
	}
	let _alone = nibkeep_testkit::pairing_alone();
	let (folder, text) = with_library("joining fails");
	let failed = setup::join_library(&text, ("11111111", None, "phone"), &BY_KEYSTORE, None, true);
	assert!(failed.is_err(), "no device shows the code");
	assert!(opens(&folder), "back, with its key");
	assert!(!folder.join(REPLACED_LIBRARY).exists());
	assert!(!folder.join(".nib/replaces").exists());
}

#[test]
#[cfg_attr(target_os = "ios", ignore = "an iOS app may not start a process")]
fn discarding_a_library_takes_no_key_of_another_program() {
	if !in_child(false) {
		return;
	}
	READY.store(true, Ordering::SeqCst);
	nibkeep_app::start(&APP);
	assert!(keystore::keystore(), "the one in memory");
	let folder = nibkeep_testkit::empty_directory(
		std::env::temp_dir().join("nibkeep-app"),
		"discards no other's",
	);
	let of_another = NewProtection::Keystore {
		service: "org.example.mail",
	};
	let mut rng = nibkeep_testkit::TestRng::new("discards no other's");
	let new = nibkeep_node::NewLibrary::new("Alex", "phone", "Example");
	let data = folder.join(".nib");
	drop(Library::create(&data, &new, &of_another, 1_000, &mut rng).expect("makes a library"));
	let protection = Library::protection(&data);
	let Ok(nibkeep_node::Protection::Keystore { service, account }) = protection else {
		panic!("{protection:?}");
	};
	Library::discard(&data).expect("discards");
	assert!(!data.exists());
	let entry = keyring_core::Entry::new(&service, &account).expect("an entry");
	assert!(entry.get_secret().is_ok(), "the other program's key stays");
}
