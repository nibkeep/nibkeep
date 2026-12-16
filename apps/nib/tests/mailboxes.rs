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
		storage: 2 << 30,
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
		shown.contains("  Its plan ended: it takes nothing"),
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
