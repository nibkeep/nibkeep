//! That every kind of thing which a device can write or send is written by a simulation of an
//! infected device, or left out here by name with a reason. A new kind of statement, operation,
//! key, part of a change or message breaks a test here until someone decides which.
//!
//! There are two: of a person's own device in their personal space (`infected_simulation.rs`),
//! and of a member's device in a space with members and in a group
//! (`infected_member_simulation.rs`).
//!
//! - **By the engine's own lists and types:** the governing fields, the operations, the parts
//!   of a change, the keys of blobs, and what a device says it holds. Each simulation
//!   notes what its changes hold, and its ordinary runs fail if they miss one of its list.
//! - **By the engine's source:** the names of the messages of a sync, of a mailbox, of blobs, of
//!   a pairing and of an invitation, whose types are the sync crate's own. Each simulation notes
//!   which of them it sends of its own making, and what it says it holds, and its ordinary runs
//!   fail if that is not what is named here ([`sent`], [`sent_in_spaces`]).

use nibkeep_base::Hash;
use nibkeep_log::KeyOf;
use nibkeep_sync::Holding;

use crate::common::kinds::{
	BLOB_KEY, BLOB_KEYS, HOLDING, HOLDINGS, ITEM, Kinds, MESSAGE, OF_BLOBS, OF_INVITATION,
	OF_PAIRING, OPERATIONS, PARTS, TO_MAILBOX, blob_messages, governing_fields, invite_messages,
	kinds, mailbox_messages, of_blob_key, of_holding, pair_messages, sent_as, sync_items,
	sync_messages,
};
use crate::infected_member_simulation;
use crate::infected_simulation::WRITTEN;

/// Which simulation writes a kind, or why none does.
enum Runs {
	/// The one of a person's own device, or both.
	Write,
	/// The one of a member's device alone.
	InSpaces,
	LeaveOut(&'static str),
}

use Runs::{InSpaces, LeaveOut, Write};

const MEMBERS: &str = "the runs invite nobody: their spaces have their members from the start";
const CODES: &str = "no code of the runs is kept at a mailbox";
const DRAFTS: &str = "the runs have no drafts";
const PROOFS: &str = "only a pass of removals asks for proofs, and the runs have none";
const TURNS: &str = "it says only whose turn it is, or that something is over";
const HONEST: &str = "the infected device sends the one that its library makes, never a false one";
const PAIRED: &str = "the infected device pairs before it turns, and with nobody after";

/// What the simulations leave out of what the engine's lists name, and why.
const LEFT_OUT: [(&str, &str); 0] = [];

/// The keys of sealed blobs.
const KEYS: [(&str, Runs); 3] = [
	("a key of a content", InSpaces),
	("a key of a version's new text", InSpaces),
	("a key of a secret content", InSpaces),
];

/// What a device says it holds.
const HELD: [(&str, Runs); 5] = [
	("a change", Write),
	("the key of a secret statement", InSpaces),
	("the key of a sealed blob", InSpaces),
	("a page of an account", InSpaces),
	("a record of drafts", InSpaces),
];

/// The messages of a sync.
const SYNC: [(&str, Runs); 13] = [
	("End", LeaveOut(TURNS)),
	("Hello", LeaveOut(HONEST)),
	("Spaces", LeaveOut(HONEST)),
	("Reconcile", LeaveOut(HONEST)),
	("Item", Write),
	("Wanted", LeaveOut(HONEST)),
	("Sent", LeaveOut(TURNS)),
	("Bytes", LeaveOut(HONEST)),
	("Done", LeaveOut(TURNS)),
	("Asked", LeaveOut(HONEST)),
	("YourAsks", LeaveOut(TURNS)),
	("Prove", LeaveOut(PROOFS)),
	("Proofs", LeaveOut(PROOFS)),
];

/// What a message of a sync brings.
const ITEMS: [(&str, Runs); 6] = [
	("Change", Write),
	("RecordKey", InSpaces),
	("BlobKey", InSpaces),
	("Blob", InSpaces),
	("Account", InSpaces),
	("Drafts", LeaveOut(DRAFTS)),
];

/// The messages to a mailbox.
const MAILBOX: [(&str, Runs); 26] = [
	("Hello::Mailbox", Write),
	("Hello::Open", Write),
	(
		"Hello::Guest",
		LeaveOut("only a device that pairs through a mailbox comes as a guest"),
	),
	("Hello::Find", LeaveOut(CODES)),
	("Hello::Recover", LeaveOut(CODES)),
	("Request::State", Write),
	("Request::SetLog", Write),
	("Request::SetOwners", Write),
	("Request::AddKey", Write),
	("Request::Order", Write),
	("Request::Cancel", Write),
	("Request::Object", Write),
	("Request::Lift", Write),
	("Request::SetWait", Write),
	("Request::GuestPass", Write),
	("Request::SetRecovery", Write),
	("Request::Inventory", Write),
	("Request::Prove", Write),
	("Request::Sync", Write),
	("Request::End", LeaveOut(TURNS)),
	("Order::Purge", Write),
	("Order::BadItems", Write),
	("Order::Release", Write),
	("Order::RemoveLog", Write),
	("Order::Close", Write),
	("Order::ReleaseRecipes", Write),
];

/// The messages of an exchange of blobs.
const BLOBS_SENT: [(&str, Runs); 10] = [
	("End", LeaveOut(TURNS)),
	(
		"Hello",
		LeaveOut("only a connection for blobs alone begins so, and the runs have none"),
	),
	("Read", LeaveOut(HONEST)),
	("Follows", LeaveOut(HONEST)),
	("Ended", LeaveOut(TURNS)),
	("Offer", LeaveOut(HONEST)),
	("Offsets", LeaveOut(HONEST)),
	("Bytes", LeaveOut(HONEST)),
	("Kept", LeaveOut(HONEST)),
	("Done", LeaveOut(TURNS)),
];

/// The messages of a pairing.
const PAIRING: [(&str, Runs); 5] = [
	("End", LeaveOut(TURNS)),
	("Pake", LeaveOut(PAIRED)),
	("Request", LeaveOut(PAIRED)),
	("Grant", LeaveOut(PAIRED)),
	("Joined", LeaveOut(PAIRED)),
];

/// The messages of an invitation to a space.
const INVITATION: [(&str, Runs); 7] = [
	("End", LeaveOut(TURNS)),
	("Pake", LeaveOut(MEMBERS)),
	("Request", LeaveOut(MEMBERS)),
	("Offer", LeaveOut(MEMBERS)),
	("Listing", LeaveOut(MEMBERS)),
	("Grant", LeaveOut(MEMBERS)),
	("Joined", LeaveOut(MEMBERS)),
];

/// The kinds of messages, and of what they bring and say, that the simulation of a person's own
/// device sends of its own making, each named as [`sent_as`] names it.
pub(crate) fn sent() -> Kinds {
	named(|runs| matches!(runs, Write))
}

/// The same of the simulation of a member's device, which goes to no mailbox.
pub(crate) fn sent_in_spaces() -> Kinds {
	(named(|runs| matches!(runs, Write | InSpaces)).into_iter())
		.filter(|kind| !kind.starts_with(TO_MAILBOX))
		.collect()
}

/// The kinds of the tables here of which `which` says so.
fn named(which: impl Fn(&Runs) -> bool) -> Kinds {
	let tables: [(&str, &[(&str, Runs)]); 8] = [
		(BLOB_KEY, &KEYS),
		(HOLDING, &HELD),
		(MESSAGE, &SYNC),
		(ITEM, &ITEMS),
		(TO_MAILBOX, &MAILBOX),
		(OF_BLOBS, &BLOBS_SENT),
		(OF_PAIRING, &PAIRING),
		(OF_INVITATION, &INVITATION),
	];
	(tables.into_iter())
		.flat_map(|(what, table)| {
			(table.iter())
				.filter(|(_, runs)| which(runs))
				.map(move |(kind, _)| sent_as(what, kind))
		})
		.collect()
}

/// Checks that `engine`'s kinds are those of `table`, each there once.
fn check(what: &str, engine: &Kinds, table: &[(&str, Runs)]) {
	let named = kinds(table.iter().map(|(name, _)| *name));
	assert_eq!(named.len(), table.len(), "{what}: one is named twice");
	assert_eq!(
		*engine, named,
		"{what}: the engine's on the left, those named here on the right"
	);
	for (name, runs) in table {
		assert!(
			!matches!(runs, LeaveOut(why) if why.is_empty()),
			"{what}: {name} is left out for no reason"
		);
	}
}

#[test]
fn an_infected_device_writes_every_kind_of_statement_and_operation_or_leaves_it_out_by_name() {
	let engine: Kinds = (governing_fields().into_iter())
		.chain(kinds(OPERATIONS))
		.chain(kinds(PARTS))
		.collect();
	let in_spaces = kinds(infected_member_simulation::WRITTEN);
	let written: Kinds = kinds(WRITTEN).union(&in_spaces).cloned().collect();
	let left_out = kinds(LEFT_OUT.iter().map(|(name, _)| *name));
	let both: Vec<&String> = written.intersection(&left_out).collect();
	assert!(both.is_empty(), "written, and left out: {both:?}");
	let named: Kinds = written.union(&left_out).cloned().collect();
	assert_eq!(
		engine, named,
		"the engine's kinds on the left, those written or left out by name on the right"
	);
	assert!(LEFT_OUT.iter().all(|(_, why)| !why.is_empty()));
}

/// A new kind of key or holding breaks the functions that name them, and their lists here.
#[test]
fn every_kind_of_key_and_holding_is_sent_or_left_out_by_name() {
	let text = KeyOf::Text(Hash::of(b"a version"));
	let named = [KeyOf::Content, text, KeyOf::Secret].map(of_blob_key);
	assert_eq!(named, BLOB_KEYS);
	check(BLOB_KEY, &kinds(BLOB_KEYS), &KEYS);
	let page = Holding::Account {
		id: Hash::of(b"a page"),
		issued: 0,
	};
	assert_eq!(of_holding(&page), HOLDINGS[3]);
	check(HOLDING, &kinds(HOLDINGS), &HELD);
}

#[test]
fn every_message_between_devices_and_to_a_mailbox_is_sent_or_left_out_by_name() {
	check(MESSAGE, &sync_messages(), &SYNC);
	check(ITEM, &sync_items(), &ITEMS);
	check(TO_MAILBOX, &mailbox_messages(), &MAILBOX);
	check(OF_BLOBS, &blob_messages(), &BLOBS_SENT);
	check(OF_PAIRING, &pair_messages(), &PAIRING);
	check(OF_INVITATION, &invite_messages(), &INVITATION);
}
