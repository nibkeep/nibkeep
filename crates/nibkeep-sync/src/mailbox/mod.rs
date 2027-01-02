//! `nibkeep/mailbox/2`: how a replica uses a mailbox on a relay, a store that holds no keys,
//! where replicas leave the sealed changes and blobs of their spaces for each other
//! ([Mailboxes](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/mailbox.md)).
//!
//! A connection has four phases: the hello, requests, a sync of logs, and blobs. The relay
//! answers with [`respond_mailbox`], over its store, which implements [`Mailboxes`]; the
//! replica connects with [`MailboxSession`], presents a guest pass with [`present_guest`], or
//! looks for the mailboxes that a recovery code opens with [`find_mailboxes`]. The sync of logs is a sync's, and the blobs move as through
//! `nibkeep/blob/1`, by the code that replicas share.

use std::time::Duration;

mod initiate;
mod link;
#[cfg(any(test, feature = "testing"))]
mod memory;
pub(crate) mod message;
mod owners;
mod recovery;
mod respond;

pub use initiate::{MailboxSession, MailboxSynced, find_mailboxes, present_guest};
pub use link::{
	GuestLink, MailboxLink, NotALink, Plan, RecoveryLink, TOKEN_CONTEXT, Token, from_z_base_32,
	z_base_32,
};
#[cfg(any(test, feature = "testing"))]
pub use memory::MemoryMailboxes;
pub use message::{
	AddedKey, FoundMailbox, GuestPass, Inventory, Leaving, LeavingOwner, LogState, MailboxState,
	Order, OrderState, RecoveryCopy, RecoveryJoin, RecoveryState, Welcome,
};
pub use owners::{OwnerDevice, OwnerDevices, Removal};
pub use recovery::{RecoverySigner, SignedRecovery};
pub use respond::{
	Access, Caller, Decided, MailboxOffer, Mailboxes, Refusal, Served, respond_mailbox,
};

/// The UDP port of a relay's mailbox endpoint, unless its operator sets another.
pub const MAILBOX_PORT: u16 = 53340;

/// How many logs a mailbox holds at most.
pub const MOST_LOGS: usize = 256;

/// How many keys a log's access list names at most. With [`MOST_LOGS`], [`MOST_ORDERS`] and
/// [`MOST_OBJECTIONS`], it keeps a mailbox's state within a message
/// ([`MAX_MESSAGE_LEN`](crate::MAX_MESSAGE_LEN)).
pub const MOST_LISTED: usize = 256;

/// How many owner devices a mailbox has at most; it has at least one. It keeps as many that
/// were removed besides, and [`MOST_LISTED`] removed from a log's list.
pub const MOST_OWNERS: usize = 64;

/// How many keys that listed replicas added a log has at most: one for each owner device and
/// each listed replica.
pub const MOST_ADDED: usize = MOST_LISTED + MOST_OWNERS;

/// How many items or blobs one order names at most; it names at least one.
pub const MOST_IN_ORDER: usize = 1024;

/// How many orders a mailbox has open or stopped at once at most: it takes no more until
/// one is cancelled or done.
pub const MOST_ORDERS: usize = 64;

/// How many objections to an order the mailbox names at most: a later one stops the order
/// all the same, but the state does not name it.
pub const MOST_OBJECTIONS: usize = 256;

/// How many guest passes that have not expired a mailbox has at once at most.
pub const MOST_PASSES: usize = 16;

/// How many recovery keys a mailbox's recovery file is for at most.
pub const MOST_RECOVERY_KEYS: usize = 16;

/// How large a mailbox's recovery file is at most, in bytes: 16 codes' entries take some 80 KB.
pub const MOST_RECOVERY_FILE: usize = 128 << 10;

/// How many of the replicas that became owner devices by a recovery key a mailbox notes at
/// most.
pub const MOST_JOINS: usize = 16;

/// How long it notes one: 30 days, in milliseconds.
pub const JOIN_LIFETIME: u64 = 30 * 86_400_000;

/// How many mailboxes the relay answers at most to one that looks for those of a recovery
/// key.
pub const MOST_FOUND: usize = 16;

/// The longest wait time, in days.
pub const MOST_WAIT_DAYS: u32 = 365;

/// How long a guest pass works, and how long the relay forwards for the endpoint that
/// presented it: an hour, in milliseconds.
pub const PASS_LIFETIME: u64 = 3_600_000;

/// How many connections the relay answers at once at most.
pub const MOST_CONNECTIONS: usize = 64;

/// How many of those come at most from endpoints that no replica of a mailbox proved
/// ([`Mailboxes::known_endpoints`]), so that others always find a place.
pub const MOST_STRANGERS: usize = 32;

/// How many connections from one endpoint the relay answers at once at most.
pub const MOST_FROM_ONE: usize = 2;

/// How many connections of one replica's key the relay answers at once at most, once their
/// hellos proved it, whatever their endpoints.
pub const MOST_OF_ONE_KEY: usize = 4;

/// How many connections to one mailbox the relay answers at once at most, once it let them
/// in, so that one mailbox's replicas do not take every place.
pub const MOST_OF_ONE_MAILBOX: usize = 16;

/// How many requests a replica makes in one connection at most, before its sync or its end:
/// several for each log of a full mailbox, and as many orders as one asks for in a connection
/// ([`MOST_ASKED`]).
pub const MOST_REQUESTS: usize = 4096;

/// How many orders a replica asks for in one connection at most; the rest wait for its next.
pub const MOST_ASKED: usize = 1024;

/// How many files one answer about a mailbox's inventory lists at most.
pub const MOST_IN_INVENTORY: usize = 16_384;

/// How many parts of inventories a replica asks for in one connection at most; the rest wait
/// for its next: one for each log of a full mailbox, and as many more.
pub const MOST_INVENTORIES: usize = 2 * MOST_LOGS;

/// How many challenges one request for proofs carries at most: a relay that reads each from a
/// bucket, range by range, answers them within a minute.
pub const MOST_PROOFS_AT_ONCE: usize = 64;

/// How many proofs a replica asks for in one connection at most.
pub const MOST_PROOFS: usize = 1024;

/// The version of `nibkeep/mailbox` that this program speaks, which a relay and a replica use
/// if both know it.
pub const VERSION: u8 = 2;

/// The version of `nibkeep/mailbox` since which a relay answers what its mailbox holds, and
/// proves it.
pub const COUNTS_SINCE: u8 = 2;

/// How long the relay waits for a replica's next request, which takes the replica no more than
/// to read its own records.
pub const REQUEST_WAIT: Duration = Duration::from_mins(2);

/// How long a connection's requests take at most, all together, before its sync or its end.
pub const REQUESTS_TIME: Duration = Duration::from_mins(15);

/// How long the relay answers one connection at most. A replica with more to move connects
/// again, and goes on where it was.
pub const LONGEST_CONNECTION: Duration = Duration::from_hours(6);
