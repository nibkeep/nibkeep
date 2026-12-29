//! Syncing in the background: a run opens the library by the keystore alone, and only while
//! the person leaves the switch on; it records how it went beside the library's folder.

use std::path::Path;

use nibkeep_base::MailboxId;
use nibkeep_net::testing::TestMailbox;
use serde_json::json;

use crate::recovery::synced_with_mailboxes;
use crate::{ask, folder, made, turn};

/// A run for the library in `folder`, for a few seconds.
fn run(folder: &str) -> serde_json::Value {
	ask(&json!({"op": "background_sync", "folder": folder, "seconds": 5, "why": "test"}))
}

#[test]
fn background_sync_runs_only_by_the_keystore_while_the_switch_is_on() {
	let _turn = turn();
	// The files beside the library's folder go with the folder made empty around it.
	let folder = folder_text("background runs") + "/library";
	let made = ask(&json!({
		"op": "create_library", "folder": folder, "user": "Alex", "device": "laptop",
		"passphrase": "correct horse",
	}));
	assert_eq!(made, json!({}), "made");
	let state = ask(&json!({"op": "background_sync_state", "folder": folder}));
	assert_eq!(
		state,
		json!({"on": true, "keystore": false, "last": null}),
		"on by default, behind a passphrase, never run"
	);
	// Behind a passphrase, nobody is there to type it.
	let ran = run(&folder);
	assert_eq!(ran["outcome"], "keystore", "{ran}");
	assert_eq!(ran["why"], "test");
	let state = ask(&json!({"op": "background_sync_state", "folder": folder}));
	assert_eq!(state["last"], ran, "recorded");
	assert!(
		Path::new(&folder)
			.with_file_name("library.background-run.json")
			.exists(),
		"beside the library's folder"
	);
	// Its key goes in the keystore once the passphrase is typed again.
	let wrong = ask(&json!({
		"op": "keep_key_in_keystore", "folder": folder, "passphrase": "wrong horse",
	}));
	assert_eq!(wrong["kind"], "passphrase", "{wrong}");
	let kept = ask(&json!({
		"op": "keep_key_in_keystore", "folder": folder, "passphrase": "correct horse",
	}));
	assert_eq!(kept, json!({}));
	let state = ask(&json!({"op": "background_sync_state", "folder": folder}));
	assert_eq!(state["keystore"], true);
	// It opens now, and finds the library on no other device.
	assert_eq!(run(&folder)["outcome"], "no_devices");
	// Turned off, it does nothing, and the last run stays recorded.
	let off = ask(&json!({"op": "background_sync_off", "folder": folder}));
	assert_eq!(off["on"], false);
	assert_eq!(run(&folder)["outcome"], "off");
	let state = ask(&json!({"op": "background_sync_state", "folder": folder}));
	assert_eq!(state["last"]["outcome"], "no_devices");
	let on = ask(&json!({"op": "background_sync_on", "folder": folder}));
	assert_eq!(on["on"], true);
	// A folder with no library.
	let empty = folder_text("background none");
	assert_eq!(run(&empty)["outcome"], "no_library");
	// Stopping with no run under way does nothing.
	assert_eq!(ask(&json!({"op": "stop_background_sync"})), json!({}));
}

#[test]
fn the_passphrase_of_another_library_puts_no_key_in_the_keystore() {
	let _turn = turn();
	let make = |name: &str, passphrase: &str| {
		let folder = folder_text(name);
		let made = ask(&json!({
			"op": "create_library", "folder": folder, "user": "Alex", "device": "laptop",
			"passphrase": passphrase,
		}));
		assert_eq!(made, json!({}), "made");
		folder
	};
	let keep = |folder: &str, passphrase: &str| {
		ask(&json!({
			"op": "keep_key_in_keystore", "folder": folder, "passphrase": passphrase,
		}))
	};
	let in_keystore = |folder: &str| {
		ask(&json!({"op": "background_sync_state", "folder": folder}))["keystore"] == true
	};
	let other = make("background, another", "another horse");
	// The one unlocked from here on.
	let unlocked = make("background, unlocked", "correct horse");
	let refused = keep(&other, "another horse");
	assert_eq!(refused["kind"], "locked", "{refused}");
	assert!(!in_keystore(&unlocked) && !in_keystore(&other));
	// The same folder, written another way, is the same library.
	let same = Path::new(&unlocked)
		.join("..")
		.join(Path::new(&unlocked).file_name().expect("a name of its own"));
	let kept = keep(same.to_str().expect("UTF-8"), "correct horse");
	assert_eq!(kept, json!({}));
	assert!(in_keystore(&unlocked) && !in_keystore(&other));
}

#[test]
fn a_library_on_no_other_device_syncs_in_the_background_with_its_mailbox() {
	let _turn = turn();
	let relay = TestMailbox::start(&[52; 32]);
	let folder = made("background, mailbox");
	synced_with_mailboxes(&relay, Some(MailboxId::from_bytes([52; 16])));
	let kept = ask(&json!({
		"op": "keep_key_in_keystore", "folder": folder, "passphrase": "correct horse",
	}));
	assert_eq!(kept, json!({}));
	assert_eq!(ask(&json!({"op": "lock"})), json!({}));
	let ran = ask(&json!({"op": "background_sync", "folder": folder, "seconds": 30}));
	assert_eq!(ran["outcome"], "synced", "{ran}");
}

fn folder_text(name: &str) -> String {
	folder(name).to_str().expect("UTF-8").to_owned()
}
