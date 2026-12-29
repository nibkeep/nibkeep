//! `nib device` and `nib sync` in one library, without another device to reach.

use crate::common;

use crate::common::library;
use clap::Parser;
use nibkeep_cli::{Cli, CliError};
use nibkeep_node::NodeError;
use nibkeep_node::at_login::FirewallBlock;

#[test]
fn a_new_library_lists_this_device_alone() {
	let mut test = library("devices listed");
	let listed = test.nib(&["device", "list"]).expect("lists");
	let lines: Vec<&str> = listed.lines().collect();
	assert_eq!(lines.len(), 2, "{listed}");
	assert!(lines[0].ends_with("  nib on laptop (this one)"), "{listed}");
	assert!(
		lines[1].starts_with("This device's endpoint ID, which a relay's list names: "),
		"{listed}"
	);
	let json = test.json(&["device", "list"]);
	assert_eq!(json[0]["name"], "nib");
	assert_eq!(json[0]["device_name"], "laptop");
	assert_eq!(json[0]["this"], true);
}

#[test]
fn a_device_is_marked_as_an_archive_node_and_away_from_home() {
	let mut test = library("devices marked");
	assert_eq!(
		test.nib(&["device", "mark", "laptop"]).expect("says"),
		"laptop: an everyday device, at home\n"
	);
	assert_eq!(
		test.nib(&["device", "mark", "laptop", "--archive", "--away"])
			.expect("marks"),
		"laptop: an archive node, away from home, waits 30 days before purging\n"
	);
	let listed = test.nib(&["device", "list"]).expect("lists");
	assert!(
		listed.contains("  nib on laptop (this one; an archive node; away from home)\n"),
		"{listed}"
	);
	let json = test.json(&["device", "list"]);
	assert_eq!(
		(&json[0]["role"], &json[0]["away"]),
		(&"archive".into(), &true.into())
	);
	// Marks stay until changed, one at a time.
	assert_eq!(
		test.nib(&["device", "mark", "laptop", "--home"])
			.expect("marks"),
		"laptop: an archive node, at home, waits 30 days before purging\n"
	);
	let json = test.json(&["device", "mark", "laptop", "--everyday"]);
	assert_eq!(
		(&json["role"], &json["away"]),
		(&"everyday".into(), &false.into())
	);
	assert!(
		Cli::try_parse_from(["nib", "device", "mark", "laptop", "--archive", "--everyday"])
			.is_err()
	);
	assert!(matches!(
		test.nib(&["device", "mark", "toaster", "--archive"]),
		Err(CliError::Node(NodeError::WhichDevice(_)))
	));
}

#[test]
fn a_device_keeps_up_to_the_size_it_is_given() {
	let mut test = library("devices keep");
	assert_eq!(
		test.nib(&["device", "mark", "laptop", "--keeps", "20GB"])
			.expect("marks"),
		"laptop: an everyday device, at home, keeps up to 20.0 GB of files\n"
	);
	let json = test.json(&["device", "mark", "laptop"]);
	assert_eq!(json["keeps"], 20_000_000_000_u64);
	// An archive node keeps every file, whatever its size.
	assert_eq!(
		test.nib(&["device", "mark", "laptop", "--archive"])
			.expect("marks"),
		"laptop: an archive node, at home, waits 30 days before purging\n"
	);
	assert_eq!(
		test.nib(&[
			"device",
			"mark",
			"laptop",
			"--everyday",
			"--keeps",
			"default"
		])
		.expect("marks"),
		"laptop: an everyday device, at home\n"
	);
	assert_eq!(
		test.json(&["device", "mark", "laptop"])["keeps"],
		serde_json::Value::Null
	);
	assert!(Cli::try_parse_from(["nib", "device", "mark", "laptop", "--keeps", "lots"]).is_err());
}

#[test]
fn sync_without_another_device_says_so() {
	let mut test = library("sync alone");
	let synced = test.nib(&["sync", "--wait", "0"]);
	assert!(
		matches!(synced, Err(CliError::Node(NodeError::NoOtherReplicas))),
		"{synced:?}"
	);
	assert_eq!(
		synced.err().map(|error| error.to_string()).as_deref(),
		Some("this library has no other device to sync with")
	);
}

#[test]
fn a_pairing_code_is_eight_digits() {
	for code in ["12-345-678", "12345678", "12 345 678"] {
		assert!(
			Cli::try_parse_from(["nib", "init", "--join", code]).is_ok(),
			"{code}"
		);
	}
	for code in ["1234567", "02-345-678", "12-345-67a"] {
		let refused = Cli::try_parse_from(["nib", "init", "--join", code]);
		assert!(refused.is_err(), "{code}");
	}
	// Joining makes a copy of a library, which has its user already.
	assert!(Cli::try_parse_from(["nib", "init", "--join", "12345678", "--name", "Ada"]).is_err());
	// Without a name or a code, init makes a folder in a library, as the tests of folders show.
	assert!(Cli::try_parse_from(["nib", "init"]).is_ok());
}

#[test]
fn joining_where_a_library_is_refuses_before_looking() {
	let mut test = library("join existing");
	let joined = test.nib(&["init", "--join", "12-345-678"]);
	assert!(
		matches!(joined, Err(CliError::Node(NodeError::Exists))),
		"{joined:?}"
	);
}

#[test]
fn this_device_cannot_be_revoked_from_itself() {
	let mut test = library("revoke itself");
	let revoked = test.nib(&["device", "revoke", "laptop", "--yes"]);
	assert_eq!(
		revoked.err().map(|error| error.to_string()).as_deref(),
		Some("this device cannot revoke itself; revoke it from another of yours")
	);
	let unknown = test.nib(&["device", "revoke", "phone"]);
	assert_eq!(
		unknown.err().map(|error| error.to_string()).as_deref(),
		Some("no device or replica of yours is phone")
	);
	// Nothing changed: the device is listed as before.
	let listed = test.nib(&["device", "list"]).expect("lists");
	assert!(
		listed.starts_with(&format!(
			"{}  nib on laptop (this one)\nThis device's endpoint ID",
			&listed[..8]
		)),
		"{listed}"
	);
	assert_eq!(test.json(&["device", "list"])[0]["revoked"], false);
}

#[test]
fn a_device_states_its_addresses_and_a_relay() {
	let mut test = library("addresses stated");
	assert_eq!(
		test.nib(&["device", "address"]).expect("says"),
		"This device states no address: other devices reach it on their network alone.\n"
	);
	assert_eq!(
		test.nib(&[
			"device",
			"address",
			"nas.example.org:53300",
			"https://relay.example.org:8443"
		])
		.expect("states"),
		"Devices that do not find this device on their network reach it at \
		 nas.example.org:53300, and through the relay https://relay.example.org:8443.\n"
	);
	let json = test.json(&["device", "address"]);
	assert_eq!(
		json,
		serde_json::json!({
			"addresses": ["nas.example.org:53300"],
			"relay": "https://relay.example.org:8443",
		})
	);
	let listed = test.nib(&["device", "list"]).expect("lists");
	assert!(
		listed.lines().next().is_some_and(|line| line.ends_with(
			"  nib on laptop (this one; reached at nas.example.org:53300 and through \
			 https://relay.example.org:8443)"
		)),
		"{listed}"
	);
	let json = test.json(&["device", "list"]);
	assert_eq!(
		(&json[0]["addresses"], &json[0]["relay"]),
		(
			&serde_json::json!(["nas.example.org:53300"]),
			&"https://relay.example.org:8443".into()
		)
	);
	// Its endpoint ID, which a relay's list names, as a link does.
	let endpoint = json[0]["endpoint"].as_str().expect("an endpoint ID");
	assert_eq!(endpoint.len(), 52, "{endpoint}");
	assert!(
		listed.ends_with(&format!(
			"\nThis device's endpoint ID, which a relay's list names: {endpoint}.\n"
		)),
		"{listed}"
	);
	// A relay alone, at HTTPS's own port, which goes unsaid.
	assert_eq!(
		test.nib(&["device", "address", "https://relay.example.org:443"])
			.expect("states"),
		"Devices that do not find this device on their network reach it through the relay \
		 https://relay.example.org.\n"
	);
	let listed = test.nib(&["device", "list"]).expect("lists");
	assert!(
		listed.lines().next().is_some_and(|line| line
			.ends_with("  nib on laptop (this one; reached through https://relay.example.org)")),
		"{listed}"
	);
	// One relay at most, and only https:// with a host.
	let two = test.nib(&[
		"device",
		"address",
		"https://relay.example.org",
		"https://other.example.org",
	]);
	assert_eq!(
		two.err().map(|error| error.to_string()).as_deref(),
		Some("a device states at most 4 addresses and one relay")
	);
	for wrong in ["http://relay.example.org", "https://relay.example.org/path"] {
		let refused = test.nib(&["device", "address", wrong]);
		assert!(
			matches!(refused, Err(CliError::NotAnAddress(_))),
			"{wrong}: {refused:?}"
		);
	}
	assert_eq!(
		test.json(&["device", "address"])["relay"],
		"https://relay.example.org"
	);
	assert_eq!(
		test.json(&["device", "address", "--clear"]),
		serde_json::json!({ "addresses": [], "relay": null })
	);
}

#[test]
fn nothing_is_set_aside_in_a_new_library() {
	let mut test = library("nothing set aside");
	assert_eq!(
		test.nib(&["device", "review"]).expect("reviews"),
		"No changes are set aside.\n"
	);
	assert_eq!(test.json(&["device", "review"]), serde_json::json!([]));
	assert_eq!(
		test.nib(&["device", "accept", "laptop", "--yes"])
			.expect("accepts"),
		"None of its changes are set aside.\n"
	);
}

#[test]
fn the_secrets_go_with_a_device_paired_only_as_asked() {
	let parses = |arguments: &[&str]| {
		nibkeep_cli::Cli::try_parse_from(std::iter::once("nib").chain(arguments.iter().copied()))
			.is_ok()
	};
	assert!(parses(&["device", "pair", "--give-secrets"]));
	assert!(parses(&["init", "--join", "37-482-177", "--secrets"]));
	// An AI agent never gets them, and asking needs a device to ask.
	assert!(!parses(&[
		"device",
		"pair",
		"--give-secrets",
		"--ai-agent",
		"Claude"
	]));
	assert!(!parses(&["init", "--name", "Ada", "--secrets"]));
}

#[test]
fn a_link_is_asked_for_beside_a_code_and_taken_with_one() {
	let parses = |arguments: &[&str]| {
		nibkeep_cli::Cli::try_parse_from(std::iter::once("nib").chain(arguments.iter().copied()))
			.is_ok()
	};
	let relay = "https://relay.example.org";
	// The endpoint is Ed25519's base point.
	let link = "nibkeep:pair/mbugc3ugc3ugc3ugc3ugc3ugc3ugc3ugc3ugc3ugc3ugc3ugc3uy?at=https://relay.example.org";
	assert!(parses(&["device", "pair", "--link"]));
	assert!(parses(&["device", "pair", "--link", "--relay", relay]));
	assert!(parses(&[
		"space",
		"invite",
		"Household",
		"--link",
		"--relay",
		relay
	]));
	// A relay names nothing without a link, and is https:// and a host.
	assert!(!parses(&["device", "pair", "--relay", relay]));
	assert!(!parses(&["space", "invite", "Household", "--relay", relay]));
	assert!(!parses(&[
		"device",
		"pair",
		"--link",
		"--relay",
		"relay.example.org"
	]));
	// A link goes with a code.
	assert!(parses(&["init", "--join", "37-482-177", "--link", link]));
	assert!(parses(&["space", "join", "37-482-177", "--link", link]));
	assert!(!parses(&["init", "--link", link]));
	assert!(!parses(&["init", "--join", "37-482-177", "--link", relay]));
	assert!(!parses(&["space", "join", "37-482-177", "--link", relay]));
}

/// Holds the sync role of the library in `directory`, whose keys the mock keystore holds,
/// on `port`, with the other replica at `other`, or nowhere it finds, until `stop` is set.
fn hold(
	directory: &std::path::Path,
	port: u16,
	other: Option<([u8; 32], u16)>,
	stop: &std::sync::atomic::AtomicBool,
	now: u64,
) {
	use std::net::{Ipv4Addr, SocketAddr};
	let closed = nibkeep_node::Library::open(directory, &nibkeep_node::Unlocker::Keystore)
		.expect("opens")
		.close();
	let role = nibkeep_node::Role::take(&closed)
		.expect("takes")
		.expect("free");
	let clock = move || now + 60_000;
	let holding = nibkeep_node::Holding {
		program: "a test",
		network: nibkeep_node::NetworkOptions {
			discovery: false,
			port: Some(port),
			accept: true,
			direct: true,
		},
		known: other
			.map(|(endpoint, port)| {
				(
					endpoint,
					vec![SocketAddr::from((Ipv4Addr::LOCALHOST, port))],
				)
			})
			.into_iter()
			.collect(),
		quiet: std::time::Duration::from_millis(200),
		appear_wait: std::time::Duration::from_millis(200),
		check: nibkeep_node::Pace::DEFAULT,
		git: None,
		thumbnailer: None,
		stop,
		now: &clock,
	};
	nibkeep_node::hold(
		&closed,
		role,
		&holding,
		&|| nibkeep_testkit::TestRng::new("a holder"),
		&mut |_| {},
	)
	.expect("holds");
}

/// A UDP port that is free now.
fn free_port() -> u16 {
	std::net::UdpSocket::bind((std::net::Ipv4Addr::LOCALHOST, 0))
		.and_then(|socket| socket.local_addr())
		.expect("binds")
		.port()
}

/// Pairs a library on a device named desk, in a folder of its own named after `name`, with
/// the test's: the two libraries' folders, the test's first, and their endpoints.
fn paired_with_desk(
	test: &mut common::Test,
	name: &str,
) -> ([std::path::PathBuf; 2], [[u8; 32]; 2]) {
	let laptop = test.here.join(".nib");
	let desk = nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), name);
	std::fs::remove_dir(&desk).expect("removes");
	let mut sponsor =
		nibkeep_node::Library::open(&laptop, &nibkeep_node::Unlocker::Keystore).expect("opens");
	common::pair_on_localhost(
		&mut sponsor,
		&desk,
		("desk", None),
		&nibkeep_node::NewProtection::Keystore {
			service: nibkeep_node::KEYSTORE_SERVICE,
		},
		test.now,
		&mut test.rng,
	);
	let endpoints = [
		sponsor.endpoint(),
		nibkeep_node::Library::open(&desk, &nibkeep_node::Unlocker::Keystore)
			.expect("opens")
			.endpoint(),
	];
	([laptop, desk], endpoints)
}

/// What Windows' firewall keeps out in the tests that ask it, and what `nib` notes of each.
fn firewall_blocks() -> (Vec<FirewallBlock>, [&'static str; 3]) {
	(
		vec![
			FirewallBlock::PublicNetwork("Home".to_owned()),
			FirewallBlock::DomainNetwork("Office".to_owned()),
			FirewallBlock::Program(r"C:\Tools\nibsync.exe".into()),
		],
		[
			"Windows counts the network Home as public, where its firewall keeps your other devices out: if it is your home's, make it private in Windows' settings, under Network & internet",
			"Windows counts the network Office as an organization's, where NibKeep's rule in its firewall does not apply, so your other devices may not reach this computer",
			r"Windows' firewall blocks C:\Tools\nibsync.exe, as its question about it was refused once: allow it in Windows Security, under Firewall & network protection, Allow an app through firewall",
		],
	)
}

#[test]
fn a_sync_that_finds_no_device_says_what_of_the_firewall_keeps_them_out() {
	let mut test = library("sync blocked");
	paired_with_desk(&mut test, "blocked desk");
	let (blocks, notes) = firewall_blocks();
	test.firewall_blocks = blocks;
	// The desk is away, which fails nothing, but may be kept out.
	let synced = test.nib(&["sync", "--wait", "1"]).expect("syncs");
	assert!(
		synced.contains("desk: not found on the network"),
		"{synced}"
	);
	assert_eq!(test.notes, notes);
	// What scripts read stays as it is, and the notes go beside it.
	test.notes.clear();
	let json = test.json(&["sync", "--wait", "1"]);
	assert_eq!(json[0]["error"], "not found on the network", "{json}");
	assert_eq!(test.notes, notes);
	assert_eq!(test.firewall_asked, 2);
}

#[test]
fn the_firewall_is_asked_about_when_the_program_that_syncs_finds_no_device() {
	use std::sync::atomic::{AtomicBool, Ordering};
	let mut test = library("holder blocked");
	let ([laptop, _], _) = paired_with_desk(&mut test, "holder blocked desk");
	let (blocks, notes) = firewall_blocks();
	test.firewall_blocks = blocks;
	let port = free_port();
	let stop = AtomicBool::new(false);
	let now = test.now;
	std::thread::scope(|scope| {
		// The desk is away: the holder finds it nowhere.
		scope.spawn(|| hold(&laptop, port, None, &stop, now));
		let records = nibkeep_node::Library::open(&laptop, &nibkeep_node::Unlocker::Keystore)
			.expect("opens")
			.sync_records(nibkeep_testkit::TestRng::new("a reader"))
			.expect("records");
		let waited = std::time::Instant::now();
		while records.holder().expect("reads").is_none() {
			assert!(
				waited.elapsed() < std::time::Duration::from_secs(30),
				"held"
			);
			std::thread::sleep(std::time::Duration::from_millis(50));
		}
		let synced = test.nib(&["sync", "--wait", "1"]);
		stop.store(true, Ordering::SeqCst);
		let synced = synced.expect("syncs");
		assert!(
			synced.contains("desk: not found on the network"),
			"{synced}"
		);
	});
	assert_eq!(test.notes, notes);
	assert_eq!(test.firewall_asked, 1);
}

#[test]
fn nib_sync_asks_the_program_that_syncs_this_device() {
	use std::sync::atomic::{AtomicBool, Ordering};
	let mut test = library("asks the holder");
	let ([laptop, desk], endpoints) = paired_with_desk(&mut test, "asked desk");
	// A device found tells that nothing keeps them all out.
	test.firewall_blocks = firewall_blocks().0;
	let ports = [free_port(), free_port()];
	let stop = AtomicBool::new(false);
	let now = test.now;
	let (at_desk, at_laptop) = (
		Some((endpoints[1], ports[1])),
		Some((endpoints[0], ports[0])),
	);
	std::thread::scope(|scope| {
		scope.spawn(|| hold(&laptop, ports[0], at_desk, &stop, now));
		scope.spawn(|| hold(&desk, ports[1], at_laptop, &stop, now));
		// Asked only once the holder holds the role: before, nib sync would sync itself.
		let records = nibkeep_node::Library::open(&laptop, &nibkeep_node::Unlocker::Keystore)
			.expect("opens")
			.sync_records(nibkeep_testkit::TestRng::new("a reader"))
			.expect("records");
		let waited = std::time::Instant::now();
		while records.holder().expect("reads").is_none() {
			assert!(
				waited.elapsed() < std::time::Duration::from_secs(30),
				"held"
			);
			std::thread::sleep(std::time::Duration::from_millis(50));
		}
		let synced = test.nib(&["sync", "--wait", "5"]);
		let listed = test.nib(&["device", "list"]);
		stop.store(true, Ordering::SeqCst);
		let synced = synced.expect("syncs");
		assert!(synced.contains("nib on desk: synced"), "{synced}");
		let listed = listed.expect("lists");
		assert!(
			listed.contains("on the network; synced 2026-10-12"),
			"{listed}"
		);
	});
	// A device found: Windows' firewall is not asked, so no PowerShell starts to outlive nib.
	assert_eq!(test.firewall_asked, 0);
	assert!(
		!test.notes.iter().any(|note| note.contains("firewall")),
		"{:?}",
		test.notes
	);
}

/// What a mailbox tells the person reaches them too where another program syncs this device.
#[test]
fn nib_sync_tells_what_the_mailboxes_said_to_the_program_that_syncs() {
	use std::sync::atomic::{AtomicBool, Ordering};

	use nibkeep_node::mailbox::{Caller, Mailboxes as _};
	let relay = nibkeep_net::testing::TestMailbox::start(&[35; 32]);
	let mailbox = nibkeep_base::MailboxId::from_bytes([8; 16]);
	let link = relay.link(relay.token(mailbox, 1 << 30)).to_string();
	let mut test = library("asks the holder of a mailbox");
	test.nib(&["mailbox", "open", &link]).expect("opens");
	let laptop = test.here.join(".nib");
	let open =
		|| nibkeep_node::Library::open(&laptop, &nibkeep_node::Unlocker::Keystore).expect("opens");
	// Another device of the person's, which this one does not know, took it off the mailbox.
	let mut memory = relay.mailboxes().clone();
	let caller = |key| Caller {
		mailbox,
		key,
		endpoint: [0; 32],
	};
	let own = open()
		.replicas()
		.expect("lists")
		.into_iter()
		.find(|replica| replica.this)
		.and_then(|replica| replica.signing)
		.expect("its key")
		.short();
	let thief = nibkeep_testkit::TestRng::new("a thief at a mailbox")
		.signing_key()
		.short_key();
	for (by, owners) in [(own, vec![thief.id(), own.id()]), (thief, vec![thief.id()])] {
		memory
			.set_owners(&caller(by), &owners)
			.expect("sets")
			.expect("may");
	}
	let stop = AtomicBool::new(false);
	let (port, now) = (free_port(), test.now);
	std::thread::scope(|scope| {
		scope.spawn(|| hold(&laptop, port, None, &stop, now));
		let records = open()
			.sync_records(nibkeep_testkit::TestRng::new("a reader"))
			.expect("records");
		let waited = std::time::Instant::now();
		while records.holder().expect("reads").is_none() {
			assert!(
				waited.elapsed() < std::time::Duration::from_secs(30),
				"held"
			);
			std::thread::sleep(std::time::Duration::from_millis(50));
		}
		let synced = test.nib(&["sync", "--wait", "0"]);
		let json = test.nib(&["--json", "sync", "--wait", "0"]);
		let closing = memory.order(&caller(thief), &nibkeep_node::mailbox::Order::Close);
		stop.store(true, Ordering::SeqCst);
		closing.expect("orders").expect("may");
		let synced = synced.expect("syncs");
		assert!(synced.contains("Asking a test to sync"), "{synced}");
		assert!(
			synced.contains(&format!("Your mailbox {mailbox} at {}: synced", relay.at())),
			"{synced}"
		);
		assert!(
			synced.contains(
				"A device that this library does not list took this device off your mailbox: it takes nothing from this device"
			),
			"{synced}"
		);
		let json: serde_json::Value = serde_json::from_str(&json.expect("syncs")).expect("JSON");
		assert_eq!(json[0]["mailbox"]["mailbox"], mailbox.to_string(), "{json}");
		assert_eq!(json[0]["error"], serde_json::Value::Null, "{json}");
		assert_eq!(json[0]["taken_off"]["by"], thief.id().to_text(), "{json}");
	});
	// A mailbox that is not reached fails the sync there as it does where nib syncs itself.
	drop(relay);
	let stop = AtomicBool::new(false);
	std::thread::scope(|scope| {
		scope.spawn(|| hold(&laptop, port, None, &stop, now + 60_000));
		let records = open()
			.sync_records(nibkeep_testkit::TestRng::new("a later reader"))
			.expect("records");
		let waited = std::time::Instant::now();
		while records.holder().expect("reads").is_none() {
			assert!(
				waited.elapsed() < std::time::Duration::from_secs(30),
				"held"
			);
			std::thread::sleep(std::time::Duration::from_millis(50));
		}
		test.now = now + 60_000;
		let synced = test.nib(&["sync", "--wait", "0"]);
		stop.store(true, Ordering::SeqCst);
		assert!(
			matches!(synced, Err(nibkeep_cli::CliError::SyncsFailed(1))),
			"{synced:?}"
		);
	});
}

#[test]
fn an_archive_node_waits_the_days_it_is_given_before_purging() {
	let mut test = library("devices wait");
	assert_eq!(
		test.nib(&["device", "mark", "laptop", "--archive", "--waits", "45"])
			.expect("marks"),
		"laptop: an archive node, at home, waits 45 days before purging\n"
	);
	let json = test.json(&["device", "mark", "laptop", "--waits", "none"]);
	assert_eq!(
		(&json["waits"], &json["waits_days"]),
		(&0.into(), &0.into())
	);
	assert_eq!(
		test.nib(&["device", "mark", "laptop", "--waits", "default"])
			.expect("marks"),
		"laptop: an archive node, at home, waits 30 days before purging\n"
	);
	// An everyday device never waits, whatever it was given.
	let json = test.json(&["device", "mark", "laptop", "--everyday", "--waits", "10d"]);
	assert_eq!(
		(&json["waits"], &json["waits_days"]),
		(&10.into(), &0.into())
	);
	for wrong in ["366", "soon", "-1"] {
		assert!(
			Cli::try_parse_from(["nib", "device", "mark", "laptop", "--waits", wrong]).is_err(),
			"{wrong}"
		);
	}
}
