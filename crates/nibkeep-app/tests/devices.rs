//! Adding a device and joining one, in an app that reads no secrets, as far as they go
//! without another device.

use std::time::Duration;

use serde_json::{Value as Json, json};

use crate::{ask, folder, kept_out, made, turn};

/// How adding a device goes, once the wait ended, or after fifteen seconds.
fn ended() -> Json {
	let mut pairing = ask(&json!({"op": "pairing"}));
	// Starting the network takes a while, which a stop does not cut short.
	for _ in 0..150 {
		if pairing["pairing"] == false {
			break;
		}
		std::thread::sleep(Duration::from_millis(100));
		pairing = ask(&json!({"op": "pairing"}));
	}
	pairing
}

#[test]
fn devices_are_added_one_at_a_time_with_a_code_until_stopped_or_locked() {
	let _turn = turn();
	assert_eq!(ask(&json!({"op": "stop_adding"})), json!({}));
	assert_eq!(ask(&json!({"op": "lock"})), json!({}));
	assert_eq!(ask(&json!({"op": "add_device"}))["kind"], "locked");
	made("adds devices");
	let nowhere = ask(&json!({"op": "add_device", "spaces": ["nowhere"]}));
	assert_eq!(nowhere["kind"], "request", "{nowhere}");
	// The secrets are never given here, so it needs none unlocked.
	let added = ask(&json!({"op": "add_device", "seconds": 60, "give_secrets": true}));
	assert_eq!(added["seconds"], 60, "{added}");
	let code = added["code"].as_str().expect("a code").to_owned();
	assert_eq!(code.chars().filter(char::is_ascii_digit).count(), 8);
	let pairing = ask(&json!({"op": "pairing"}));
	assert_eq!(pairing["pairing"], true, "{pairing}");
	assert_eq!(pairing["code"], code.as_str());
	let again = ask(&json!({"op": "add_device"}));
	assert_eq!(again["kind"], "request", "one at a time: {again}");
	assert_eq!(ask(&json!({"op": "stop_adding"})), json!({}));
	let stopped = ended();
	assert_eq!(stopped["pairing"], false, "{stopped}");
	assert!(stopped.get("failed").is_some(), "{stopped}");
	// Another wait starts once this one is over, and locking stops it.
	assert!(ask(&json!({"op": "add_device", "seconds": 60}))["code"].is_string());
	assert_eq!(ask(&json!({"op": "lock"})), json!({}));
	let locked = ended();
	assert_eq!(locked["pairing"], false, "{locked}");
}

#[test]
fn devices_that_never_come_say_what_of_the_firewall_keeps_them_out() {
	let _turn = turn();
	made("adds a device kept out");
	let firewall = kept_out();
	let added = ask(&json!({"op": "add_device", "seconds": 1}));
	assert!(added["code"].is_string(), "{added}");
	let expired = ended();
	assert_eq!(expired["pairing"], false, "{expired}");
	assert_eq!(
		expired["failed"]["error"], "no device paired before the code expired",
		"{expired}"
	);
	assert_eq!(expired["failed"]["firewall"], firewall, "{expired}");
	// A wait that the person stops is none of the firewall's doing.
	assert!(ask(&json!({"op": "add_device", "seconds": 60}))["code"].is_string());
	assert_eq!(ask(&json!({"op": "stop_adding"})), json!({}));
	let stopped = ended();
	assert!(stopped["failed"]["error"].is_string(), "{stopped}");
	assert_eq!(stopped["failed"].get("firewall"), None, "{stopped}");
}

#[test]
#[cfg_attr(
	not(feature = "testing"),
	ignore = "looks for the device that shows the code for a minute, and five seconds with the feature testing"
)]
fn devices_joining_that_finds_none_says_what_of_the_firewall_keeps_it_out() {
	let _turn = turn();
	let firewall = kept_out();
	let failed = ask(&json!({
		"op": "join", "folder": folder("joins kept out"), "code": "12-345-678",
		"device": "phone", "passphrase": "correct horse",
	}));
	assert_eq!(failed["kind"], "engine", "{failed}");
	assert!(
		failed["error"]
			.as_str()
			.is_some_and(|error| error.starts_with("no device on the network shows this code")),
		"{failed}"
	);
	assert_eq!(failed["firewall"], firewall, "{failed}");
}

#[test]
fn devices_joining_is_refused_before_the_network_starts() {
	let _turn = turn();
	let new = folder("joins");
	let join = |code: &str, device: &str| {
		ask(&json!({
			"op": "join", "folder": new, "code": code, "device": device,
			"passphrase": "correct horse", "secrets": {"passphrase": "battery staple"},
		}))
	};
	assert_eq!(join("12-34", "phone")["kind"], "request");
	assert_eq!(join("12-345-678", " ")["kind"], "request");
	// A library here is opened, not joined.
	let here = made("joins where one is");
	let refused = ask(&json!({
		"op": "join", "folder": here, "code": "12-345-678", "device": "phone",
		"passphrase": "correct horse",
	}));
	assert_eq!(refused["kind"], "exists", "{refused}");
	let no_copy = ask(&json!({
		"op": "from_copy", "folder": folder("no copy"), "device": "phone",
		"copy_passphrase": "old", "passphrase": "new",
	}));
	assert_eq!(no_copy["kind"], "request", "{no_copy}");
}
