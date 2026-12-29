//! Bringing a library back with a recovery code, in an app that reads no secrets: kept,
//! unlocked, unless the library was locked as it came back.

use nibkeep_app::held::with_open;
use nibkeep_base::MailboxId;
use nibkeep_net::testing::TestMailbox;
use nibkeep_node::{DEFAULT_KEPT, NetworkOptions, open_mailbox, sync_with_mailboxes};
use nibkeep_testkit::TestRng;
use serde_json::{Value as Json, json};

use crate::{ask, folder, lock_as_it_lets_go, made, turn};

/// A library in a folder of its own, with a recovery code that it names, locked: the
/// folder and the code.
fn written_down(name: &str) -> (String, String) {
	let folder = made(name);
	let code = ask(&json!({"op": "new_recovery_code"}))["code"]
		.as_str()
		.expect("a code")
		.to_owned();
	let confirmed = ask(&json!({"op": "confirm_recovery_code", "code": code, "shown": true}));
	assert_eq!(confirmed["already"], false, "{confirmed}");
	assert_eq!(ask(&json!({"op": "lock"})), json!({}));
	(folder, code)
}

/// Starts bringing back the library in `source` with `code`, into a folder of its own, as
/// the device "new laptop": the folder.
fn started(source: &str, code: &str, name: &str) -> String {
	let folder = folder(name).to_str().expect("UTF-8").to_owned();
	let asking = ask(&json!({
		"op": "start_recovery", "code": code, "folder": folder, "source": source,
		"device": "new laptop", "passphrase": "battery staple",
	}));
	assert!(asking["others"].is_array(), "{asking}");
	folder
}

/// Unlocks the library in `folder` with the passphrase given as it came back.
fn unlocked(folder: &str) -> Json {
	ask(&json!({"op": "unlock", "folder": folder, "passphrase": "battery staple"}))
}

#[test]
fn recovery_brings_a_library_back_unlocked() {
	let _turn = turn();
	let (source, code) = written_down("recovery");
	let folder = started(&source, &code, "recovery, here");
	let done = ask(&json!({"op": "finish_recovery", "keep": []}));
	assert!(done["spaces"].is_array(), "{done}");
	assert!(ask(&json!({"op": "spaces_here"}))["spaces"].is_array());
	assert_eq!(ask(&json!({"op": "lock"})), json!({}));
	assert!(unlocked(&folder)["seconds"].is_number());
}

#[test]
fn recovery_leaves_the_library_locked_if_locked_as_it_comes_back() {
	let _turn = turn();
	let (source, code) = written_down("recovery locked");
	let folder = started(&source, &code, "recovery locked, here");
	// Locked once the library is back, as it lets go of the one held before to keep it.
	lock_as_it_lets_go();
	let answer = ask(&json!({"op": "finish_recovery", "keep": []}));
	assert_eq!(answer["kind"], "locked", "{answer}");
	assert_eq!(ask(&json!({"op": "spaces_here"}))["kind"], "locked");
	let unlocked = unlocked(&folder);
	assert!(
		unlocked["seconds"].is_number(),
		"the library brought back stays, locked: {unlocked}"
	);
}

/// Syncs the library held with its mailboxes, after opening the one that `open` gives.
pub(crate) fn synced_with_mailboxes(relay: &TestMailbox, open: Option<MailboxId>) {
	with_open(|library| {
		let network = library.network(NetworkOptions {
			discovery: false,
			port: None,
			accept: false,
			direct: true,
		})?;
		let mut rng = TestRng::new("the app's mailboxes");
		let now = || nibkeep_app::wall_millis();
		if let Some(mailbox) = open {
			let link = relay.link(relay.token(mailbox, 1 << 30));
			open_mailbox(library, &network, &link, DEFAULT_KEPT, &now, &mut rng)?;
		}
		let records = library.sync_records(TestRng::new("the app's records"))?;
		let synced = sync_with_mailboxes(library, &network, Some(&records), &now, &mut rng)?;
		assert!(synced[0].synced.is_ok(), "{synced:?}");
		Ok(())
	})
	.expect("syncs");
}

#[test]
fn recovery_brings_a_library_back_from_a_mailbox_and_joins_it() {
	let _turn = turn();
	let relay = TestMailbox::start(&[51; 32]);
	let mailbox = MailboxId::from_bytes([51; 16]);
	made("recovery, mailbox");
	synced_with_mailboxes(&relay, Some(mailbox));
	let new = ask(&json!({"op": "new_recovery_code"}));
	let (code, name) = (new["code"].clone(), new["name"].clone());
	ask(&json!({"op": "confirm_recovery_code", "code": code, "shown": true}));
	let listed = ask(&json!({"op": "recovery_codes"}));
	assert_eq!(listed["mailboxes"][0]["codes"], json!([]), "{listed}");
	synced_with_mailboxes(&relay, None);
	let listed = ask(&json!({"op": "recovery_codes"}));
	let carries = &listed["mailboxes"][0];
	assert_eq!(carries["codes"], json!([name]), "{listed}");
	assert_eq!(carries["at"], relay.at().as_str());
	let link = carries["link"].as_str().expect("a link").to_owned();
	assert_eq!(ask(&json!({"op": "lock"})), json!({}));

	let refused = ask(&json!({
		"op": "start_recovery", "code": code, "source": "nibkeep:pair/abc",
		"folder": folder("recovery, mailbox, refused").to_str().expect("UTF-8"),
		"device": "new laptop", "passphrase": "battery staple",
	}));
	assert!(
		refused["error"]
			.as_str()
			.is_some_and(|error| error.contains("nibkeep:recover/")),
		"{refused}"
	);
	let code = code.as_str().expect("a code");
	started(&link, code, "recovery, mailbox, here");
	let done = ask(&json!({"op": "finish_recovery", "keep": []}));
	assert_eq!(
		done["from"],
		json!({"mailboxes": [mailbox.to_string()], "at": relay.at()}),
		"{done}"
	);
	let joined = json!([{"mailbox": mailbox.to_string(), "at": relay.at(), "error": null}]);
	assert_eq!(done["mailboxes"], joined, "{done}");
	let again = ask(&json!({"op": "join_mailboxes", "code": code}));
	assert_eq!(again["mailboxes"], joined, "{again}");
	assert_eq!(ask(&json!({"op": "lock"})), json!({}));
}
