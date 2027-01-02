//! `nib mailbox`: mailboxes on a relay, through which devices that are never online at the
//! same time sync (`docs/spec/sync.md`, section 8). `TestMailbox` serves an in-memory relay's
//! mailboxes on this computer, and `nib` connects to it over localhost.

use clap::Parser;
use nibkeep_base::{MailboxId, SpaceId};
use nibkeep_cli::{Cli, CliError};
use nibkeep_net::testing::TestMailbox;
use nibkeep_node::{KEYSTORE_SERVICE, Library, NewProtection, NodeError, Unlocker};
use nibkeep_testkit::TestRng;

use crate::common::{self, Test, library};

/// The mailbox `n` of a relay, and the link that opens it, of 1 GiB.
fn mailbox_link(relay: &TestMailbox, n: u8) -> (MailboxId, String) {
	let mailbox = MailboxId::from_bytes([n; 16]);
	(
		mailbox,
		relay.link(relay.token(mailbox, 1 << 30)).to_string(),
	)
}

fn later() -> u64 {
	nibkeep_testkit::millis_at("2026-10-12", 11, 0)
}

/// Opens the mailbox of `link` in `test`'s library, puts a new space, Household, in it, and
/// checks what `nib` says; returns the space's ID.
fn opened_with_a_space(
	test: &mut Test,
	relay: &TestMailbox,
	(mailbox, link): (MailboxId, &str),
) -> SpaceId {
	assert!(
		test.nib(&["mailbox", "list"])
			.expect("lists")
			.contains("You use no mailbox")
	);
	let cancelled = test.nib(&["mailbox", "cancel", "1"]);
	assert!(
		matches!(cancelled, Err(CliError::Node(NodeError::WhichMailbox(_)))),
		"{cancelled:?}"
	);
	// A link of another kind is refused as it is read.
	let refused = Cli::try_parse_from(["nib", "mailbox", "open", "nibkeep:pair/abc"])
		.expect_err("refuses")
		.to_string();
	assert!(refused.contains("is not a mailbox's link"), "{refused}");

	// It opens, and takes the personal space at once.
	let opened = test.nib(&["mailbox", "open", link]).expect("opens");
	assert!(
		opened.contains(&format!(
			"Opened the mailbox {mailbox} at {}, and put your personal space in it: it keeps files of up to 1 MiB",
			relay.at()
		)),
		"{opened}"
	);
	assert!(opened.contains("Synced through your mailbox"), "{opened}");
	let listed = test.json(&["mailbox", "list"]);
	let personal: SpaceId = listed[0]["logs"][0]
		.as_str()
		.expect("a log")
		.parse()
		.expect("a space");
	assert_ne!(relay.mailboxes().changes(mailbox, personal), []);

	// A shared space, with files of up to 2 MiB kept.
	test.nib(&["space", "new", "Household"]).expect("makes");
	let added = test
		.nib(&["mailbox", "add", "Household", "--keep", "2MiB"])
		.expect("adds");
	assert!(
		added.contains(&format!(
			"Put Household in your mailbox {mailbox} at {}, which keeps its files of up to 2 MiB",
			relay.at()
		)),
		"{added}"
	);
	// With no other device, nib sync syncs with the mailbox.
	let synced = test.nib(&["sync", "--wait", "0"]).expect("syncs");
	assert!(
		synced.contains(&format!("Synced through your mailbox {mailbox}")),
		"{synced}"
	);
	let household: SpaceId = test.json(&["space", "list"])["spaces"]
		.as_array()
		.expect("spaces")
		.iter()
		.find(|space| space["name"] == "Household")
		.and_then(|space| space["id"].as_str())
		.expect("the space")
		.parse()
		.expect("a space");
	assert_ne!(relay.mailboxes().changes(mailbox, household), []);
	// The personal space, which says that the mailbox is the person's, goes out last.
	let refused = test.nib(&["mailbox", "remove", &personal.to_string()]);
	assert!(
		matches!(
			&refused,
			Err(CliError::Node(NodeError::PersonalSpaceLast(name))) if name == "Household"
		),
		"{refused:?}"
	);
	household
}

#[test]
fn a_mailbox_is_opened_given_a_space_listed_and_closed() {
	let relay = TestMailbox::start(&[31; 32]);
	let (mailbox, link) = mailbox_link(&relay, 1);
	let mut test = library("mailbox commands");
	let household = opened_with_a_space(&mut test, &relay, (mailbox, &link));

	let listed = test.json(&["mailbox", "list"]);
	let entry = &listed[0];
	assert_eq!(entry["mailbox"], mailbox.to_string());
	assert_eq!(entry["own"], true);
	assert_eq!(entry["owner_device"], true);
	assert_eq!(entry["storage"], 1_u64 << 30);
	assert_eq!(entry["wait_days"], 30);
	let spaces = entry["spaces"].as_array().expect("spaces");
	assert_eq!(spaces.len(), 2, "{entry}");
	let shared = spaces
		.iter()
		.find(|space| space["name"] == "Household")
		.expect("the space");
	assert_eq!(shared["kept"], 2_u64 << 20);
	assert_eq!(shared["chosen_by_another"], false);
	assert!(entry["sync"]["synced"].is_string(), "{entry}");
	assert_eq!(entry["orders"], serde_json::json!([]));
	let shown = test.nib(&["mailbox", "list"]).expect("lists");
	assert!(
		shown.contains("  Household: files of up to 2 MiB kept\n"),
		"{shown}"
	);
	assert!(shown.contains("  Synced 2026-10-12 10:00\n"), "{shown}");
	assert!(shown.contains(" of 1 GiB; waits 30 days"), "{shown}");

	// Taken out, the space's log is ordered destroyed, which waits.
	let removed = test
		.nib(&["mailbox", "remove", "Household"])
		.expect("removes");
	assert!(
		removed.contains(&format!("Took Household out of the mailbox {mailbox}.")),
		"{removed}"
	);
	assert!(
		removed.contains(
			"Ordered the mailbox to destroy what it holds of it, which it does after its wait (order 1)."
		),
		"{removed}"
	);
	let listed = test.json(&["mailbox", "list"]);
	let order = &listed[0]["orders"][0];
	assert_eq!(order["number"], 1);
	assert_eq!(order["order"]["kind"], "remove_log");
	assert_eq!(order["order"]["log"], household.to_string());
	assert!(order["due"].is_string(), "{order}");
	let shown = test.nib(&["mailbox", "list"]).expect("lists");
	assert!(
		shown.contains(&format!(
			"  Order 1: to destroy what it holds of {household}, due "
		)),
		"{shown}"
	);
	let cancelled = test.nib(&["mailbox", "cancel", "1"]).expect("cancels");
	assert!(
		cancelled.starts_with("Cancelled the order 1 of your mailbox"),
		"{cancelled}"
	);
	assert_eq!(
		test.json(&["mailbox", "list"])[0]["orders"],
		serde_json::json!([])
	);

	let waits = test.nib(&["mailbox", "wait", "40"]).expect("sets");
	assert!(
		waits.contains("waits 40 days before it carries out an order"),
		"{waits}"
	);
	assert_eq!(test.json(&["mailbox", "list"])[0]["wait_days"], 40);

	// Closed, it is no longer used, and the relay closes it after its wait.
	let prefix = &mailbox.to_string()[..6];
	let closed = test.nib(&["mailbox", "close", prefix]).expect("closes");
	assert!(
		closed.contains(&format!(
			"Ordered your mailbox {mailbox} at {} to close",
			relay.at()
		)),
		"{closed}"
	);
	assert!(
		test.nib(&["mailbox", "list"])
			.expect("lists")
			.contains("You use no mailbox")
	);
	let synced = test.nib(&["sync", "--wait", "0"]);
	assert!(
		matches!(synced, Err(CliError::Node(NodeError::NoOtherReplicas))),
		"{synced:?}"
	);
}

#[test]
fn nib_sync_brings_a_change_through_a_mailbox_from_a_device_that_is_away() {
	let relay = TestMailbox::start(&[32; 32]);
	let (mailbox, link) = mailbox_link(&relay, 2);
	let mut laptop = library("mailbox laptop");
	let desk = Test::with_keystore("mailbox desk");
	{
		let mut sponsor =
			Library::open(&laptop.here.join(".nib"), &Unlocker::Keystore).expect("opens");
		common::pair_on_localhost(
			&mut sponsor,
			&desk.here.join(".nib"),
			("desk", None),
			&NewProtection::Keystore {
				service: KEYSTORE_SERVICE,
			},
			later(),
			&mut TestRng::new("pairing the desk"),
		);
	}
	let mut desk = desk;
	laptop.nib(&["mailbox", "open", &link]).expect("opens");
	// The desk learns of the mailbox as the two meet once.
	common::sync_on_localhost(&laptop, &desk, later);
	assert_eq!(
		desk.json(&["mailbox", "list"])[0]["mailbox"],
		mailbox.to_string()
	);

	// Then they are never online together: the laptop leaves a change in the mailbox, and
	// the desk takes it from there, their clocks after the sync.
	laptop.now = later() + 60_000;
	desk.now = later() + 120_000;
	laptop
		.nib(&["new", "person", "name=Grace Hopper"])
		.expect("adds");
	let synced = laptop.nib(&["sync", "--wait", "0"]).expect("syncs");
	assert!(
		synced.contains("desk: not found on the network"),
		"{synced}"
	);
	assert!(
		synced.contains(&format!("Synced through your mailbox {mailbox}")),
		"{synced}"
	);
	let synced = desk.json(&["sync", "--wait", "0"]);
	let through = synced
		.as_array()
		.expect("syncs")
		.iter()
		.find(|with| with["mailbox"].is_object())
		.expect("a mailbox's sync");
	assert_eq!(through["owner_device"], true);
	assert!(
		through["spaces"]
			.as_array()
			.expect("spaces")
			.iter()
			.any(|space| space["received"]["changes"].as_u64() > Some(0)),
		"{through}"
	);
	assert!(
		desk.nib(&["show", "Grace Hopper"])
			.expect("shows")
			.contains("Grace Hopper")
	);
}

#[test]
fn a_mailbox_that_keeps_nothing_is_opened_and_said_to_forward_alone() {
	use nibkeep_node::mailbox::Plan;
	let relay = TestMailbox::start(&[33; 32]);
	let (mailbox, _) = mailbox_link(&relay, 3);
	let mut test = library("mailbox forwards alone");
	let alone = |serial| {
		relay
			.link(relay.plan_token(mailbox, serial, Plan::forwarding()))
			.to_string()
	};
	let opened = test.nib(&["mailbox", "open", &alone(1)]).expect("opens");
	assert!(
		opened.contains("which keeps nothing: its relay forwards between your devices"),
		"{opened}"
	);
	let said = format!(
		"Your mailbox {mailbox} at {} keeps nothing: its relay only forwards.",
		relay.at()
	);
	assert!(opened.contains(&said), "{opened}");
	let shown = test.nib(&["mailbox", "list"]).expect("lists");
	assert!(
		shown.contains("  Keeps nothing: its relay only forwards; waits "),
		"{shown}"
	);

	// A plan that keeps is renewed as one that only forwards: the mailbox says until when it
	// holds what it took.
	let keeps = relay.link(relay.plan_token(mailbox, 2, Plan::lasting(1 << 30)));
	test.nib(&["mailbox", "renew", &keeps.to_string()])
		.expect("renews");
	let synced = test.nib(&["sync", "--wait", "0"]).expect("syncs");
	assert!(synced.contains("Synced through your mailbox"), "{synced}");
	let renewed = test.nib(&["mailbox", "renew", &alone(3)]).expect("renews");
	assert!(
		renewed.contains("has no storage, forwarding, and no end."),
		"{renewed}"
	);
	let entry = &test.json(&["mailbox", "list"])[0];
	assert_eq!(entry["storage"], serde_json::Value::Null);
	assert_eq!(entry["forwards_alone"], true);
	assert_eq!(entry["empties"], entry["plan"]["empties"]);
	let synced = test.nib(&["sync", "--wait", "0"]).expect("syncs");
	assert!(
		synced.contains(
			"Its plan keeps nothing any more: it takes nothing, and its relay destroys what it holds "
		),
		"{synced}"
	);
}

#[test]
fn a_device_taken_off_its_mailbox_is_told_who_did_it() {
	use nibkeep_node::mailbox::{Caller, Mailboxes as _};
	let relay = TestMailbox::start(&[34; 32]);
	let (mailbox, link) = mailbox_link(&relay, 5);
	let mut laptop = library("mailbox taker");
	let mut desk = Test::with_keystore("mailbox taken");
	{
		let mut sponsor =
			Library::open(&laptop.here.join(".nib"), &Unlocker::Keystore).expect("opens");
		common::pair_on_localhost(
			&mut sponsor,
			&desk.here.join(".nib"),
			("desk", None),
			&NewProtection::Keystore {
				service: KEYSTORE_SERVICE,
			},
			later(),
			&mut TestRng::new("pairing the desk that is taken off"),
		);
	}
	laptop.nib(&["mailbox", "open", &link]).expect("opens");
	common::sync_on_localhost(&laptop, &desk, later);
	desk.now = later() + 60_000;
	let synced = desk.nib(&["sync", "--wait", "0"]).expect("syncs");
	assert!(!synced.contains("took this device off"), "{synced}");

	// The laptop turns on the desk, which was there after it: the desk waits for another
	// device to add it again. The desk turns on the laptop: that one comes back by itself.
	let keys: Vec<_> = [&laptop, &desk]
		.map(|test| {
			let library =
				Library::open(&test.here.join(".nib"), &Unlocker::Keystore).expect("opens");
			let replicas = library.replicas().expect("lists");
			let own = replicas.iter().find(|replica| replica.this);
			own.and_then(|replica| replica.signing.as_ref())
				.expect("its key")
				.short()
		})
		.into();
	let mut memory = relay.mailboxes().clone();
	let mut take = |by: usize| {
		let caller = Caller {
			mailbox,
			key: keys[by],
			endpoint: [0; 32],
		};
		let access = memory.access(&caller).expect("reads").expect("an owner");
		let own = memory.state(&caller, &access).expect("reads").owners[by];
		memory
			.set_owners(&caller, &[own])
			.expect("sets")
			.expect("may");
		keys[by]
	};
	take(0);
	let synced = desk.nib(&["sync", "--wait", "0"]).expect("syncs");
	assert!(
		synced.contains("took this device off your mailbox: it takes nothing from this device, and gives it what it holds until "),
		"{synced}"
	);
	let entry = &desk.json(&["mailbox", "list"])[0];
	assert_eq!(entry["taken_off"]["returned"], false);
	laptop.now = later() + 120_000;
	laptop.nib(&["sync", "--wait", "0"]).expect("syncs");
	let synced = desk.nib(&["sync", "--wait", "0"]).expect("syncs");
	assert!(!synced.contains("took this device off"), "{synced}");
	take(1);
	let synced = laptop.nib(&["sync", "--wait", "0"]).expect("syncs");
	assert!(
		synced.contains(
			"Your device desk took this device off your mailbox, and this device took its place back"
		),
		"{synced}"
	);
	let synced = laptop.nib(&["sync", "--wait", "0"]).expect("syncs");
	assert!(!synced.contains("took this device off"), "{synced}");
}

#[test]
fn a_mailboxs_plan_is_renewed_by_a_link_and_the_mailbox_moved_to_its_new_relay() {
	use nibkeep_node::mailbox::{Mailboxes as _, Plan};
	let relay = TestMailbox::start(&[41; 32]);
	let (mailbox, link) = mailbox_link(&relay, 4);
	let mut test = library("mailbox plans");
	test.nib(&["mailbox", "open", &link]).expect("opens");
	let shown = test.nib(&["mailbox", "list"]).expect("lists");
	assert!(!shown.contains("Its plan"), "{shown}");

	// A link renews the plan: a day of the relay's clock to come.
	let memory = relay.mailboxes();
	let ends = memory.now() + 86_400_000;
	let plan = Plan {
		storage: Some(2 << 30),
		forwards: false,
		ends: Some(ends),
	};
	let renewal = relay.link(relay.plan_token(mailbox, 2, plan)).to_string();
	let renewed = test.nib(&["mailbox", "renew", &renewal]).expect("renews");
	assert_eq!(
		renewed,
		format!(
			"The plan of your mailbox {mailbox} has 2 GiB of storage, no forwarding, and ends 2027-01-16 08:00 UTC.\n"
		)
	);
	let entry = &test.json(&["mailbox", "list"])[0];
	assert_eq!(entry["plan"]["storage"], 2_u64 << 30);
	assert_eq!(entry["plan"]["forwards"], false);
	assert_eq!(entry["plan"]["ends"], "2027-01-16T08:00:00Z");
	assert_eq!(entry["plan"]["destroys"], serde_json::Value::Null);
	let shown = test.nib(&["mailbox", "list"]).expect("lists");
	assert!(shown.contains("  Its plan ends 2027-01-16"), "{shown}");
	assert!(
		shown.contains("  Its relay forwards for its devices only"),
		"{shown}"
	);

	// Once it ended, a sync only takes, and says when the mailbox goes.
	memory.set_now(ends);
	let synced = test.nib(&["sync", "--wait", "0"]).expect("syncs");
	assert!(
		synced.contains(
			"Its plan ended 2027-01-16 08:00 UTC: it takes nothing more, and its relay destroys it 2027-02-15 08:00 UTC unless the plan is renewed with nib mailbox renew."
		),
		"{synced}"
	);
	let shown = test.nib(&["mailbox", "list"]).expect("lists");
	assert!(
		shown.contains("  Its plan ended 2027-01-16 08:00 UTC: it takes nothing"),
		"{shown}"
	);

	// Its operator moves it to another relay, which keeps the same mailboxes.
	let other = TestMailbox::serve(&[42; 32], memory.clone());
	let to = format!(
		"{}@{}",
		nibkeep_node::endpoint_text(&other.endpoint()),
		other.at()
	);
	let refused = Cli::try_parse_from(["nib", "mailbox", "move", "x", "--to", "nowhere"])
		.expect_err("refuses")
		.to_string();
	assert!(refused.contains("is not a relay's place"), "{refused}");
	let prefix = &mailbox.to_string()[..6];
	let moved = test
		.nib(&["mailbox", "move", prefix, "--to", &to])
		.expect("moves");
	assert!(
		moved.starts_with(&format!(
			"Your mailbox {mailbox} answers at {}: its records name it there now in ",
			other.at()
		)),
		"{moved}"
	);
	assert!(
		moved.contains("Left the new records at the old relay too"),
		"{moved}"
	);
	let entry = &test.json(&["mailbox", "list"])[0];
	assert_eq!(entry["at"], other.at());
	assert_eq!(
		entry["relay"],
		nibkeep_node::endpoint_text(&other.endpoint())
	);
}

#[test]
fn a_mailbox_marked_as_kept_away_from_home_counts_as_a_copy() {
	let relay = TestMailbox::start(&[37; 32]);
	let (mailbox, link) = mailbox_link(&relay, 7);
	let mut test = library("mailbox marked");
	test.nib(&["mailbox", "open", &link]).expect("opens");
	let file = test.here.join("deed.txt");
	std::fs::write(&file, "the deed of the house").expect("writes");
	test.nib(&["file", "add", file.to_str().expect("text")])
		.expect("adds");
	let synced = |test: &mut Test| {
		let _ = test.nib(&["sync", "--wait", "0"]);
	};
	synced(&mut test);
	let shown = test.nib(&["mailbox", "list"]).expect("lists");
	assert!(
		shown.contains(
			"  Counts as no copy: if its relay is away from home, nib mailbox mark --away says so\n"
		),
		"{shown}"
	);
	assert_eq!(test.json(&["mailbox", "list"])[0]["away"], false);
	let disks = |test: &mut Test| {
		let check = test.json(&["policy", "check"]);
		check["disks"].as_array().expect("disks").len()
	};
	assert_eq!(disks(&mut test), 1);

	// Where it is kept must be said, one way.
	for wrong in [
		&["nib", "mailbox", "mark"][..],
		&["nib", "mailbox", "mark", "--away", "--home"],
	] {
		Cli::try_parse_from(wrong).expect_err("refuses");
	}
	let marked = test.nib(&["mailbox", "mark", "--away"]).expect("marks");
	assert!(
		marked.starts_with(&format!(
			"Your mailbox {mailbox} at {} is kept away from home: the files that it keeps for good count as copies there",
			relay.at()
		)),
		"{marked}"
	);
	synced(&mut test);
	let shown = test.nib(&["mailbox", "list"]).expect("lists");
	assert!(
		shown.contains("  Kept away from home: the files that it keeps for good count as copies\n"),
		"{shown}"
	);
	assert!(!shown.contains("Counts as no copy"), "{shown}");
	assert_eq!(test.json(&["mailbox", "list"])[0]["away"], true);
	let check = test.nib(&["policy", "check"]).expect("checks");
	assert!(
		check.contains("  the mailbox at 127.0.0.1; away from home, as told "),
		"{check}"
	);
	let copies = test.json(&["file", "where", "deed.txt"]);
	let copies = copies["copies"].as_array().expect("copies");
	let there = copies
		.iter()
		.find(|copy| copy["disk"]["mailboxes"] != serde_json::json!([]))
		.expect("in the mailbox");
	assert_eq!(there["counts"], true);
	assert_eq!(
		there["disk"]["mailboxes"],
		serde_json::json!([{
			"mailbox": mailbox.to_string(),
			"host": "127.0.0.1",
			"member": null,
		}])
	);

	let prefix = &mailbox.to_string()[..6];
	let marked = test
		.nib(&["mailbox", "mark", prefix, "--home"])
		.expect("marks");
	assert!(marked.ends_with("counts as no copy.\n"), "{marked}");
	assert_eq!(disks(&mut test), 1);
}

#[test]
fn a_mailbox_that_counts_as_no_copy_wherever_it_is_says_why() {
	use nibkeep_node::mailbox::{Mailboxes as _, Plan};
	let relay = TestMailbox::start(&[38; 32]);
	let memory = relay.mailboxes().clone();
	memory.set_relay_wait(0);
	let (mailbox, link) = mailbox_link(&relay, 8);
	let mut test = library("mailbox without a wait");
	test.nib(&["mailbox", "open", &link]).expect("opens");
	let shows = |test: &mut Test, line: &str| {
		let shown = test.nib(&["mailbox", "list"]).expect("lists");
		assert!(shown.contains(&format!("  {line}\n")), "{line}: {shown}");
		// It says one thing only of whether it counts.
		let says = |what: &str| shown.matches(what).count();
		assert_eq!(says("as no copy") + says("count as copies"), 1, "{shown}");
	};
	let at_once = "it carries out an order at once, until nib mailbox wait sets a wait";
	shows(&mut test, &format!("Counts as no copy: {at_once}"));
	test.nib(&["mailbox", "mark", "--away"]).expect("marks");
	shows(
		&mut test,
		&format!("Kept away from home, but counts as no copy: {at_once}"),
	);
	test.nib(&["mailbox", "wait", "30"]).expect("waits");
	// Or the relay would destroy the mailbox as its plan ends.
	memory.set_relay_wait(30);
	shows(
		&mut test,
		"Kept away from home: the files that it keeps for good count as copies",
	);
	let plan = memory.plan(mailbox).expect("a plan");
	memory.set_plan(
		mailbox,
		Plan {
			storage: None,
			..plan
		},
	);
	shows(
		&mut test,
		"Kept away from home, but counts as no copy: it keeps nothing",
	);
	memory.set_plan(
		mailbox,
		Plan {
			ends: Some(memory.now()),
			..plan
		},
	);
	shows(
		&mut test,
		"Kept away from home, but counts as no copy: its plan ended",
	);
}
