//! The kinds of what a device can write and send, as the engine has them, so that the
//! simulation of an infected device notes which of them it writes, and `infected_kinds.rs`
//! says which are left out and why.
//!
//! Where the engine has a list or a type that a test can use, the kinds come from it: a new
//! one breaks the build, or the test of the kinds, by itself. The messages of a sync, of a
//! mailbox, of blobs, of a pairing and of an invitation have types of the sync crate's own, which
//! no other crate can use, so their kinds are read from its source.

use std::collections::BTreeSet;

use nibkeep_log::{Draft, KeyOf, Kind, Payload, Purges, Restated, Restores};
use nibkeep_model::{Operation, fields};
use nibkeep_sync::Holding;

/// Kinds, each by its name.
pub(crate) type Kinds = BTreeSet<String>;

/// Of what the kinds of what a device sends are: types of messages name some alike.
pub(crate) const HOLDING: &str = "holdings";
pub(crate) const BLOB_KEY: &str = "keys of blobs";
pub(crate) const MESSAGE: &str = "messages of a sync";
pub(crate) const ITEM: &str = "items of a sync";
pub(crate) const TO_MAILBOX: &str = "messages to a mailbox";
pub(crate) const OF_BLOBS: &str = "messages of blobs";
pub(crate) const OF_PAIRING: &str = "messages of a pairing";
pub(crate) const OF_INVITATION: &str = "messages of an invitation";

/// A kind of what a device sends, named with what it is a kind of, as one of those above.
pub(crate) fn sent_as(what: &str, kind: &str) -> String {
	format!("{what}: {kind}")
}

/// The kinds named so.
pub(crate) fn kinds<'a>(names: impl IntoIterator<Item = &'a str>) -> Kinds {
	names.into_iter().map(str::to_owned).collect()
}

/// The fields that this version states in governing changes.
pub(crate) fn governing_fields() -> Kinds {
	(fields::GOVERNING.iter())
		.chain(&fields::GOVERNING_ADDED_LATER)
		.map(ToString::to_string)
		.collect()
}

/// The kinds of operations: a new one breaks [`of_operation`], which is to name it here too.
pub(crate) const OPERATIONS: [&str; 6] = [
	"an assertion",
	"an assertion of the earlier form",
	"a retraction",
	"a retraction of the earlier form",
	"a retraction of secret statements",
	"an operation of an unknown kind",
];

/// The kind of an operation.
pub(crate) fn of_operation(operation: &Operation) -> &'static str {
	match operation {
		Operation::Assert {
			statement: _,
			supersedes: _,
			any_entity: false,
		} => OPERATIONS[0],
		Operation::Assert {
			any_entity: true, ..
		} => OPERATIONS[1],
		Operation::Retract {
			entity: Some(_),
			statements: _,
		} => OPERATIONS[2],
		Operation::Retract { entity: None, .. } => OPERATIONS[3],
		Operation::RetractSecret { statements: _ } => OPERATIONS[4],
		Operation::Unknown(_) => OPERATIONS[5],
	}
}

/// The parts of a change, of its header and its payload, that a device fills as it likes: a
/// new one breaks [`of_draft`], which is to name it here too.
pub(crate) const PARTS: [&str; 16] = [
	"no parents",
	"parents",
	"an ordinary change",
	"a governing change",
	"purged changes",
	"purged statements",
	"purged blobs",
	"restored changes",
	"restored statements",
	"restored blobs",
	"hashes of record keys",
	"operations",
	"sealed statements",
	"operations stated again",
	"sealed statements stated again",
	"a recipe",
];

/// The parts that a draft of a change fills. Its time is always there.
pub(crate) fn of_draft(draft: &Draft) -> Kinds {
	let Draft {
		parents,
		timestamp: _,
		kind,
		purges,
		restores,
		record_keys,
		payload,
		recipe,
	} = draft;
	let Purges {
		changes: purged_changes,
		statements: purged_statements,
		blobs: purged_blobs,
	} = purges;
	let Restores {
		changes: restored_changes,
		statements: restored_statements,
		blobs: restored_blobs,
	} = restores;
	let Payload {
		operations,
		sealed,
		restated,
	} = payload;
	let (mut again, mut sealed_again) = (false, false);
	for Restated { operations, sealed } in restated.values() {
		again |= !operations.is_empty();
		sealed_again |= !sealed.is_empty();
	}
	let governs = match kind {
		Kind::Ordinary => false,
		Kind::Governing => true,
	};
	let filled = [
		parents.is_empty(),
		!parents.is_empty(),
		!governs,
		governs,
		!purged_changes.is_empty(),
		!purged_statements.is_empty(),
		!purged_blobs.is_empty(),
		!restored_changes.is_empty(),
		!restored_statements.is_empty(),
		!restored_blobs.is_empty(),
		!record_keys.is_empty(),
		!operations.is_empty(),
		!sealed.is_empty(),
		again,
		sealed_again,
		recipe.is_some(),
	];
	let parts = PARTS.into_iter().zip(filled);
	kinds(parts.filter(|(_, filled)| *filled).map(|(part, _)| part))
}

/// What a wrapped key of a sealed blob says to be of: a new kind breaks [`of_blob_key`], which
/// is to name it here too.
pub(crate) const BLOB_KEYS: [&str; 3] = [
	"a key of a content",
	"a key of a version's new text",
	"a key of a secret content",
];

/// The kind of a key of a sealed blob.
pub(crate) fn of_blob_key(key: KeyOf) -> &'static str {
	match key {
		KeyOf::Content => BLOB_KEYS[0],
		KeyOf::Text(_) => BLOB_KEYS[1],
		KeyOf::Secret => BLOB_KEYS[2],
	}
}

/// What a device tells another that it holds, beside blobs, which it tells of once it was asked
/// for them: a new kind breaks [`of_holding`], which is to name it here too.
pub(crate) const HOLDINGS: [&str; 5] = [
	"a change",
	"the key of a secret statement",
	"the key of a sealed blob",
	"a page of an account",
	"a record of drafts",
];

/// The kind of what a device says it holds.
pub(crate) fn of_holding(holding: &Holding) -> &'static str {
	match holding {
		Holding::Change {
			id: _,
			millis: _,
			depth: _,
			complete: _,
		} => HOLDINGS[0],
		Holding::RecordKey {
			statement: _,
			key: _,
		} => HOLDINGS[1],
		Holding::BlobKey { sealed: _, key: _ } => HOLDINGS[2],
		Holding::Account { id: _, issued: _ } => HOLDINGS[3],
		Holding::Drafts { id: _, issued: _ } => HOLDINGS[4],
	}
}

/// The source of the messages of a sync, of those of a mailbox, and of those of blobs.
const SYNC: &str = include_str!("../../../nibkeep-sync/src/message.rs");
const MAILBOX: &str = include_str!("../../../nibkeep-sync/src/mailbox/message.rs");
const BLOBS: &str = include_str!("../../../nibkeep-sync/src/blob.rs");

/// The messages of a sync between two devices.
pub(crate) fn sync_messages() -> Kinds {
	variants(SYNC, "SyncMessage")
}

/// The items that a message of a sync brings.
pub(crate) fn sync_items() -> Kinds {
	variants(SYNC, "Item")
}

/// The ways to say hello to a mailbox, what a device asks of one, and the orders that it gives.
pub(crate) fn mailbox_messages() -> Kinds {
	["Hello", "Request", "Order"]
		.into_iter()
		.flat_map(|name| {
			(variants(MAILBOX, name).into_iter()).map(move |variant| format!("{name}::{variant}"))
		})
		.collect()
}

/// The messages of an exchange of blobs, with a device or a mailbox.
pub(crate) fn blob_messages() -> Kinds {
	variants(BLOBS, "BlobMessage")
}

/// The messages of a pairing.
pub(crate) fn pair_messages() -> Kinds {
	variants(SYNC, "PairMessage")
}

/// The messages of an invitation to a space.
pub(crate) fn invite_messages() -> Kinds {
	variants(SYNC, "InviteMessage")
}

/// The names of the variants of an enum, as its source has them: the words at one tab, up to
/// the brace that closes it.
fn variants(source: &str, name: &str) -> Kinds {
	let start = (source.lines())
		.position(|line| line.ends_with(&format!("enum {name} {{")))
		.unwrap_or_else(|| panic!("the source has no enum {name}"));
	let found: Kinds = (source.lines().skip(start + 1))
		.take_while(|line| *line != "}")
		.filter_map(|line| line.strip_prefix('\t'))
		.filter(|line| line.starts_with(|first: char| first.is_ascii_uppercase()))
		.map(|line| {
			line.split(|next: char| !next.is_ascii_alphanumeric())
				.next()
				.expect("a word")
				.to_owned()
		})
		.collect();
	assert!(!found.is_empty(), "the enum {name} has variants");
	found
}
