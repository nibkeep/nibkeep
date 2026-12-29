//! An owner device's view of a mailbox's orders: a relay takes a purge whatever it names,
//! as only replicas check that what it purges is among its ancestors
//! (`docs/spec/mailbox.md`, sections 5 and 6), so an owner device cancels an order of a
//! purge that it rejected.

use std::collections::BTreeSet;
use std::time::Duration;

use nibkeep_base::{MailboxId, SpaceId};
use nibkeep_log::{Change, ChangeId, Draft, Payload, Purges};
use nibkeep_model::{FieldDef, TypeDef, TypeName, ValueKind};
use nibkeep_net::testing::TestMailbox;
use nibkeep_node::mailbox::{Caller, MailboxSession, Mailboxes as _, Order};
use nibkeep_node::{
	DEFAULT_KEPT, Library, MailboxSyncedWith, NetworkOptions, Syncing, Unlocker, open_mailbox,
	sync_with_mailboxes,
};
use nibkeep_testkit::TestRng;
use nibkeep_time::Timestamp;

use crate::common::in_process::PASSPHRASE;
use crate::common::{now, replica_keys, user_library};

/// Syncs `library` with every mailbox that it uses, at `at`; each sync must succeed.
fn through_mailboxes(library: &mut Library, at: u64) -> Vec<MailboxSyncedWith> {
	let network = library.network(NetworkOptions::LOCAL).expect("starts");
	let records = library
		.sync_records(TestRng::new(&format!("records at {at}")))
		.expect("records");
	let mut rng = TestRng::new(&format!("mailboxes at {at}"));
	let synced =
		sync_with_mailboxes(library, &network, Some(&records), &|| at, &mut rng).expect("syncs");
	for with in &synced {
		assert!(with.synced.is_ok(), "{with:?}");
	}
	synced
}

/// Orders the mailbox to carry out the purge `change` of `log`, as `library`, an owner
/// device; the order's number.
fn order_purge(
	library: &mut Library,
	relay: &TestMailbox,
	mailbox: MailboxId,
	(log, change): (SpaceId, ChangeId),
) -> u64 {
	let network = library.network(NetworkOptions::LOCAL).expect("starts");
	let mut connection = network
		.connect_mailbox(
			relay.endpoint(),
			&relay.addresses(),
			Duration::from_secs(10),
		)
		.expect("connects");
	let syncing = Syncing::new(library, &now);
	let mut session = MailboxSession::hello(&mut connection, &syncing, mailbox).expect("hello");
	let number = session
		.order(Order::Purge { log, change })
		.expect("orders")
		.expect("taken");
	session.end().expect("ends");
	drop(syncing);
	connection.close();
	number
}

#[test]
fn an_owner_device_cancels_an_order_of_a_purge_that_it_rejected() {
	let mut rng = TestRng::new("an order of a purge rejected");
	let mut laptop = user_library("Ada", "laptop", &mut rng);
	let relay = TestMailbox::start(&[5; 32]);
	let mailbox = MailboxId::from_bytes([5; 16]);
	let link = relay.link(relay.token(mailbox, 1 << 30));
	let personal = laptop.personal_space();
	{
		let network = laptop.network(NetworkOptions::LOCAL).expect("starts");
		open_mailbox(&mut laptop, &network, &link, DEFAULT_KEPT, &now, &mut rng).expect("opens");
	}
	let mut at = now() + 1_000;
	through_mailboxes(&mut laptop, at);
	let before: BTreeSet<ChangeId> = relay
		.mailboxes()
		.changes(mailbox, personal)
		.into_iter()
		.collect();
	let book = TypeDef::new(TypeName::from_static("local.book"), 1).with_field(
		"local.title".parse().expect("a field"),
		FieldDef::new(ValueKind::Text),
	);
	laptop
		.define_type(personal, &book, at + 1, &mut rng)
		.expect("defines");
	at += 1_000;
	through_mailboxes(&mut laptop, at);
	let later = relay
		.mailboxes()
		.changes(mailbox, personal)
		.into_iter()
		.find(|change| !before.contains(change))
		.expect("a new change");

	// An infected device of Ada's, with her replica's keys, purges that change from a change
	// that does not build on it: replicas reject it, and the relay takes it.
	let directory = laptop.library_directory().expect("a folder").to_owned();
	drop(laptop);
	let (replica, keys) = replica_keys(&directory, &Unlocker::Passphrase(PASSPHRASE), personal);
	let mut draft = Draft::new(
		[*before.iter().next().expect("a change")],
		Timestamp::new(at + 1, 0),
		Payload::default(),
	);
	draft.purges = Purges {
		changes: BTreeSet::from([later]),
		..Purges::default()
	};
	let purge = Change::create(personal, &keys, &replica.signing, &draft, &mut rng);
	let caller = Caller {
		mailbox,
		key: replica.signing.short_key(),
		endpoint: [0; 32],
	};
	assert!(
		relay
			.mailboxes()
			.clone()
			.receive_change(&caller, personal, purge.clone(), false)
			.expect("receives")
	);
	let mut laptop = Library::open(&directory, &Unlocker::Passphrase(PASSPHRASE)).expect("opens");
	let number = order_purge(&mut laptop, &relay, mailbox, (personal, purge.id()));

	// Ada's laptop rejects the purge as it syncs, and cancels the order at its next sync.
	let mut cancelled = Vec::new();
	for _ in 0..2 {
		at += 1_000;
		cancelled.extend(
			through_mailboxes(&mut laptop, at)[0]
				.upkeep
				.cancelled
				.clone(),
		);
	}
	assert_eq!(cancelled, vec![number]);
}
