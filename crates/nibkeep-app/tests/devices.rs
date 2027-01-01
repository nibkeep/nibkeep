//! Adding a device and joining one, in an app that reads no secrets, as far as they go
//! without another device.

use std::time::Duration;

use nibkeep_testkit::pairing_alone;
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
	let _alone = pairing_alone();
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
	let _alone = pairing_alone();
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
	let _alone = pairing_alone();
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

#[test]
fn devices_are_added_with_a_link_that_names_the_relay_given() {
	let _turn = turn();
	let _alone = pairing_alone();
	made("adds a device with a link");
	// Without the link asked for, none is shown.
	let plain = ask(&json!({"op": "add_device", "seconds": 60}));
	assert_eq!(plain["link"], Json::Null, "{plain}");
	assert_eq!(ask(&json!({"op": "stop_adding"})), json!({}));
	assert_eq!(ended()["pairing"], false);
	// A device that states nothing, and whose other devices state nothing, has no link to show.
	let none = ask(&json!({"op": "add_device", "link": true}));
	assert_eq!(none["kind"], "engine", "{none}");
	assert_eq!(
		none["error"],
		nibkeep_node::NodeError::NoLink.to_string(),
		"{none}"
	);
	let wrong = ask(&json!({"op": "add_device", "link": true, "relay": "relay.example.org"}));
	assert_eq!(wrong["kind"], "request", "{wrong}");
	let added = ask(&json!({
		"op": "add_device", "seconds": 60, "link": true, "relay": "https://relay.example.org",
	}));
	let link = added["link"].as_str().expect("a link").to_owned();
	assert!(
		link.starts_with("nibkeep:pair/") && link.ends_with("?at=https://relay.example.org"),
		"{added}"
	);
	assert_eq!(ask(&json!({"op": "stop_adding"})), json!({}));
	assert_eq!(ended()["pairing"], false);
	// A link to pair joins no space, and one to invite joins no library.
	let other = |link| nibkeep_node::NodeError::OtherLink { link }.to_string();
	let space = ask(&json!({"op": "join_space", "code": "12-345-678", "link": link}));
	assert_eq!(
		space["error"],
		other(nibkeep_node::LinkKind::Pair),
		"{space}"
	);
	let not_a_link = ask(&json!({
		"op": "join_space", "code": "12-345-678", "link": "https://relay.example.org",
	}));
	assert_eq!(not_a_link["kind"], "request", "{not_a_link}");
	let invite = link.replacen("nibkeep:pair/", "nibkeep:invite/", 1);
	let library = ask(&json!({
		"op": "join", "folder": folder("joins at a link"), "code": "12-345-678",
		"device": "phone", "passphrase": "correct horse", "link": invite,
	}));
	assert_eq!(
		library["error"],
		other(nibkeep_node::LinkKind::Invite),
		"{library}"
	);
}

#[test]
fn devices_are_listed_with_how_they_are_marked_which_changes_as_asked() {
	let _turn = turn();
	assert_eq!(ask(&json!({"op": "lock"})), json!({}));
	assert_eq!(ask(&json!({"op": "devices"}))["kind"], "locked");
	made("lists devices");
	let devices = ask(&json!({"op": "devices"}));
	let listed = devices["devices"].as_array().expect("devices");
	assert_eq!(listed.len(), 1, "{devices}");
	let laptop = &listed[0];
	assert_eq!(
		(
			&laptop["name"],
			&laptop["this"],
			&laptop["role"],
			&laptop["away"]
		),
		(
			&json!("laptop"),
			&json!(true),
			&json!("everyday"),
			&json!(false)
		),
		"{devices}"
	);
	// No size set: a computer keeps a tenth of its disk.
	assert!(laptop["keeps"].is_null(), "{devices}");
	assert!(
		laptop["keeps_now"].as_u64().is_some_and(|keeps| keeps > 0),
		"{devices}"
	);
	assert_eq!(laptop["apps"], json!(["Example"]), "{devices}");
	assert_eq!(laptop["replicas"].as_array().map(Vec::len), Some(1));
	// Of syncing with itself, nothing.
	assert_eq!(
		(
			&laptop["synced"],
			&laptop["error"],
			&laptop["seen"],
			&laptop["present"],
			&laptop["unreadable"]
		),
		(
			&Json::Null,
			&Json::Null,
			&Json::Null,
			&json!(false),
			&json!(false)
		),
		"{devices}"
	);
	let id = laptop["id"].as_str().expect("an ID").to_owned();
	assert_eq!(
		ask(&json!({
			"op": "mark_device", "id": id, "role": "archive", "away": true,
			"keeps": 5_000_000_000_u64,
		})),
		json!({})
	);
	let marked = &ask(&json!({"op": "devices"}))["devices"][0];
	assert_eq!(
		(
			&marked["role"],
			&marked["away"],
			&marked["keeps"],
			&marked["keeps_now"]
		),
		(
			&json!("archive"),
			&json!(true),
			&json!(5_000_000_000_u64),
			&json!(5_000_000_000_u64)
		),
		"{marked}"
	);
	// Only what is given changes; a size of null is the default again.
	assert_eq!(
		ask(&json!({"op": "mark_device", "id": id, "keeps": null})),
		json!({})
	);
	let marked = &ask(&json!({"op": "devices"}))["devices"][0];
	assert_eq!(
		(&marked["role"], &marked["away"]),
		(&json!("archive"), &json!(true))
	);
	assert!(marked["keeps"].is_null(), "{marked}");
	// Marks that are none, and devices that are none, are refused.
	for refused in [
		json!({"op": "mark_device", "id": id, "role": "vault"}),
		json!({"op": "mark_device", "id": id, "away": "yes"}),
		json!({"op": "mark_device", "id": id, "keeps": -1}),
		json!({"op": "mark_device", "id": "the attic", "away": true}),
	] {
		assert_eq!(ask(&refused)["kind"], "request", "{refused}");
	}
	assert_eq!(ask(&json!({"op": "lock"})), json!({}));
}
