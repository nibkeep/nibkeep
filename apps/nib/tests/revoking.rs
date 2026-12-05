//! `nib device revoke` among several devices: which revocation is final and where one would
//! be, and the new key that the secrets get at once.

use std::collections::VecDeque;

use crate::common::{self, Test, library};
use nibkeep_cli::CliError;
use nibkeep_node::{KEYSTORE_SERVICE, Library, NewProtection, Unlocker};
use nibkeep_testkit::TestRng;

/// The passphrase of the laptop's secrets.
const SECRETS: &str = "tr0ub4dor";

/// A time after the tests' changes, for pairings and syncs.
fn later() -> u64 {
	nibkeep_testkit::millis_at("2026-10-12", 11, 0)
}

/// A test's library, opened as nib opens it, with the mock keystore.
fn open(test: &Test) -> Library {
	Library::open(&test.here.join(".nib"), &Unlocker::Keystore).expect("opens")
}

/// Pairs a new library, on a device named `device`, with `sponsor`'s, over connections on
/// localhost, its keys in the mock keystore.
fn pair(sponsor: &Test, seed: &str, device: &str) -> Test {
	let joiner = Test::with_keystore(&format!("{seed} {device}"));
	common::pair_on_localhost(
		&mut open(sponsor),
		&joiner.here.join(".nib"),
		(device, None),
		&NewProtection::Keystore {
			service: KEYSTORE_SERVICE,
		},
		later(),
		&mut TestRng::new(&format!("pairing {seed} {device}")),
	);
	joiner
}

/// Syncs two tests' libraries over connections on localhost: `first` connects.
fn sync(first: &Test, second: &Test) {
	common::sync_on_localhost(first, second, later);
}

/// The ID of the replica on the device named `device`, as `test` lists it.
fn id_of(test: &mut Test, device: &str) -> String {
	test.json(&["device", "list"])
		.as_array()
		.expect("a list")
		.iter()
		.find(|replica| replica["device_name"] == device)
		.expect("listed")["id"]
		.as_str()
		.expect("an ID")
		.to_owned()
}

#[test]
fn a_revocation_says_whether_it_is_final_and_where_it_would_be() {
	let mut laptop = library("revoking order laptop");
	let mut desk = pair(&laptop, "revoking order", "desk");
	let phone = pair(&laptop, "revoking order", "phone");
	let mut tablet = pair(&laptop, "revoking order", "tablet");
	for _ in 0..2 {
		for device in [&desk, &phone, &tablet] {
			sync(device, &laptop);
		}
	}
	let phone_id = id_of(&mut laptop, "phone");

	// From the tablet, added after the phone, the phone could revoke the tablet back: said
	// before, with where revoking it is final.
	let (would, told) = tablet.nib_printing(&["device", "revoke", "phone"]);
	assert!(matches!(told, Err(CliError::UnconfirmedRevoke)), "{told:?}");
	assert!(would.starts_with("Would revoke:\n"), "{would}");
	assert!(
		would.contains(
			"nib on phone was added before this device: revoked from here, it could revoke \
			 this device back, and stay. Revoked from nib on desk or nib on laptop, added \
			 before it, it is revoked for good.\n"
		),
		"{would}"
	);
	let (printed, _) = tablet.nib_printing(&["--json", "device", "revoke", "phone"]);
	let json: serde_json::Value = serde_json::from_str(&printed).expect("JSON");
	assert_eq!(json["final"], false);
	assert_eq!(
		json["could_revoke_back"],
		serde_json::json!([phone_id.as_str()])
	);
	let mut from: Vec<&str> = json["final_from"]
		.as_array()
		.expect("a list")
		.iter()
		.filter_map(|replica| replica["device_name"].as_str())
		.collect();
	from.sort_unstable();
	assert_eq!(from, ["desk", "laptop"]);
	assert_eq!(json["new_secrets_key"], serde_json::Value::Null);

	// And after: it is revoked, not for good.
	let revoked = tablet
		.nib(&["device", "revoke", "phone", "--yes"])
		.expect("revokes");
	assert!(revoked.starts_with("Revoked:\n"), "{revoked}");
	assert!(
		revoked.contains(
			"nib on phone was added before this device, so it can still revoke this device \
			 back, and stay. Revoke it from nib on desk or nib on laptop too, added before \
			 it: that is final.\n"
		),
		"{revoked}"
	);
	let listed = tablet.nib(&["device", "list"]).expect("lists");
	assert!(
		listed.contains("nib on phone (revoked, could revoke back: see nib device revoke)\n"),
		"{listed}"
	);
	assert_eq!(
		tablet
			.nib(&["device", "revoke", "phone"])
			.expect("has nothing left to revoke"),
		"That is revoked already.\nnib on phone can still revoke back the devices that revoked \
		 it, which were added after it, and stay. Revoke it from nib on desk or nib on laptop \
		 too, added before it: that is final.\n"
	);

	// The desk hears of it. Added before the phone, it revokes the phone again, for good.
	sync(&tablet, &laptop);
	sync(&desk, &laptop);
	let (would, told) = desk.nib_printing(&["device", "revoke", "phone"]);
	assert!(matches!(told, Err(CliError::UnconfirmedRevoke)), "{told:?}");
	assert!(would.starts_with("Would revoke, for good:\n"), "{would}");
	assert!(
		would.contains(
			"nib on phone was revoked from a device added after it, which it could still \
			 revoke back. This device was added before it: revoked from here, it is revoked \
			 for good.\n"
		),
		"{would}"
	);
	let revoked = desk
		.nib(&["device", "revoke", "phone", "--yes"])
		.expect("revokes");
	assert!(revoked.starts_with("Revoked, for good:\n"), "{revoked}");
	assert!(!revoked.contains("revoke this device back"), "{revoked}");
	let listed = desk.nib(&["device", "list"]).expect("lists");
	assert!(listed.contains("nib on phone (revoked)\n"), "{listed}");
	assert_eq!(
		desk.nib(&["device", "revoke", "phone"])
			.expect("has nothing left to revoke"),
		"That is revoked already.\n"
	);
	let json = desk.json(&["device", "revoke", "phone"]);
	assert_eq!(json["final"], true);
	assert_eq!(json["could_revoke_back"], serde_json::json!([]));

	// No device was added before the laptop, which started the library.
	let (would, _) = tablet.nib_printing(&["device", "revoke", "laptop"]);
	assert!(
		would.contains(
			"nib on laptop was added before this device: revoked from here, it could revoke \
			 this device back, and stay. None of your devices was added before it, so none \
			 revokes it for good.\n"
		),
		"{would}"
	);
}

/// A laptop whose secrets hold a password, under a passphrase, and the devices named, each
/// paired with it and given the secrets, which it keeps under a passphrase of its own.
fn with_secrets_on(seed: &str, devices: &[&str]) -> (Test, Vec<Test>) {
	let mut laptop = library(&format!("{seed} laptop"));
	laptop
		.nib(&["new", "std.login", "name=Bank"])
		.expect("adds the login");
	laptop.answer(&[SECRETS, SECRETS, "hunter2", "hunter2"]);
	laptop
		.nib(&["secret", "set", "Bank", "password"])
		.expect("sets");
	let laptop_id = id_of(&mut laptop, "laptop");
	let mut others = Vec::new();
	for device in devices {
		let mut other = pair(&laptop, seed, device);
		other.answer(&["secrets there", "secrets there"]);
		other
			.nib(&["secret", "ask", &laptop_id[..8]])
			.expect("asks");
		sync(&other, &laptop);
		laptop.answer(&[SECRETS]);
		laptop.nib(&["secret", "give", device]).expect("gives");
		sync(&other, &laptop);
		others.push(other);
	}
	(laptop, others)
}

/// How many secrets keys the laptop holds.
fn secrets_keys(laptop: &Test) -> usize {
	let mut library = open(laptop);
	library
		.unlock_secrets(&Unlocker::Passphrase(SECRETS))
		.expect("unlocks");
	let personal = library.personal_space();
	library
		.secrets_key_numbers(personal)
		.expect("reads")
		.0
		.len()
}

#[test]
fn where_nobody_can_type_the_secrets_get_their_new_key_as_they_are_next_unlocked() {
	let (mut laptop, _) = with_secrets_on("revoking unasked", &["desk"]);
	let asked = laptop.asked;
	// No terminal: nobody is asked for the passphrase, and the command says where the new
	// key is made.
	let revoked = laptop
		.nib(&["device", "revoke", "desk", "--yes"])
		.expect("revokes");
	assert!(revoked.starts_with("Revoked, for good:\n"), "{revoked}");
	assert!(
		revoked.ends_with(
			"Change the passwords that matter.\nThe secrets get their new key the next time \
			 they are unlocked here.\n"
		),
		"{revoked}"
	);
	assert_eq!(laptop.asked, asked);
	assert_eq!(secrets_keys(&laptop), 1);
	// The next command that unlocks them makes the key, before it seals anything.
	laptop.answer(&[SECRETS, "correct horse", "correct horse"]);
	laptop
		.nib(&["secret", "set", "Bank", "password"])
		.expect("sets");
	assert_eq!(secrets_keys(&laptop), 2);
}

#[test]
fn at_a_terminal_a_revocation_asks_for_the_secrets_and_gives_them_a_new_key() {
	let (mut laptop, _) = with_secrets_on("revoking asked", &["desk", "phone", "tablet"]);
	laptop.answers = Some(VecDeque::new());
	// With --json a program asked: nobody is asked for a passphrase.
	let asked = laptop.asked;
	let (printed, told) = laptop.nib_printing(&["--json", "device", "revoke", "desk", "--yes"]);
	told.expect("revokes");
	let json: serde_json::Value = serde_json::from_str(&printed).expect("JSON");
	assert_eq!(json["final"], true);
	assert_eq!(json["new_secrets_key"], "waits_here");
	assert_eq!(laptop.asked, asked);
	assert_eq!(secrets_keys(&laptop), 1);

	// Enter leaves it for later.
	laptop.answer(&[""]);
	let revoked = laptop
		.nib(&["device", "revoke", "phone", "--yes"])
		.expect("revokes");
	assert!(
		revoked.ends_with("The secrets get their new key the next time they are unlocked here.\n"),
		"{revoked}"
	);
	assert_eq!(laptop.asked, asked + 1);
	assert_eq!(secrets_keys(&laptop), 1);

	// A mistyped passphrase is asked for again; the right one makes the key at once, one
	// that none of the revoked devices gets.
	laptop.answer(&["mistyped", SECRETS]);
	let revoked = laptop
		.nib(&["device", "revoke", "tablet", "--yes"])
		.expect("revokes");
	assert!(
		revoked.ends_with("The secrets have a new key too, which it does not get.\n"),
		"{revoked}"
	);
	assert_eq!(laptop.asked, asked + 3);
	assert_eq!(laptop.notes, ["that is not the passphrase of the secrets"]);
	assert_eq!(secrets_keys(&laptop), 2);
}

#[test]
fn secrets_in_the_keystore_get_their_new_key_without_a_word() {
	let (mut laptop, _) = with_secrets_on("revoking keystore", &["desk"]);
	laptop.answer(&[SECRETS]);
	laptop
		.nib(&["protect", "--secrets"])
		.expect("moves them to the keystore");
	let asked = laptop.asked;
	let revoked = laptop
		.nib(&["device", "revoke", "desk", "--yes"])
		.expect("revokes");
	assert!(
		revoked.ends_with("The secrets have a new key too, which it does not get.\n"),
		"{revoked}"
	);
	assert_eq!(laptop.asked, asked);
	let mut library = open(&laptop);
	library
		.unlock_secrets(&Unlocker::Keystore)
		.expect("unlocks");
	let personal = library.personal_space();
	let (keys, _) = library.secrets_key_numbers(personal).expect("reads");
	assert_eq!(keys.len(), 2);
}

#[test]
fn a_device_without_the_secrets_says_that_another_makes_their_new_key() {
	let (laptop, others) = with_secrets_on("revoking elsewhere", &["desk"]);
	// A tablet that never asked for the secrets revokes the desk, which held them.
	let mut tablet = pair(&laptop, "revoking elsewhere", "tablet");
	for _ in 0..2 {
		sync(&others[0], &laptop);
		sync(&tablet, &laptop);
	}
	let asked = tablet.asked;
	let revoked = tablet
		.nib(&["device", "revoke", "desk", "--yes"])
		.expect("revokes");
	assert!(
		revoked.ends_with(
			"The secrets get their new key the next time they are unlocked on a device that \
			 holds them, once it has synced with this one.\n"
		),
		"{revoked}"
	);
	assert_eq!(tablet.asked, asked);
}
