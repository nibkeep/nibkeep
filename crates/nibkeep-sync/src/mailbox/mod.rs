//! `nibkeep/mailbox/1`: how a replica uses a mailbox on a relay, a store that holds no keys,
//! where replicas leave the sealed changes and blobs of their spaces for each other
//! ([Mailboxes](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/mailbox.md)).
//!
//! A connection has four phases: the hello, requests, a sync of logs, and blobs. The relay
//! answers with [`respond_mailbox`], over its store, which implements [`Mailboxes`]; the
//! replica connects with [`MailboxSession`], or presents a guest pass with
//! [`present_guest`]. The sync of logs is a sync's, and the blobs move as through
//! `nibkeep/blob/1`, by the code that replicas share.

mod initiate;
mod link;
#[cfg(any(test, feature = "testing"))]
mod memory;
pub(crate) mod message;
mod respond;

pub use initiate::{MailboxSession, MailboxSynced, present_guest};
pub use link::{
	GuestLink, MailboxLink, NotALink, Plan, TOKEN_CONTEXT, Token, from_z_base_32, z_base_32,
};
#[cfg(any(test, feature = "testing"))]
pub use memory::MemoryMailboxes;
pub use message::{
	AddedKey, GuestPass, Leaving, LogState, MailboxState, Order, OrderState, Welcome,
};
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

/// How many owner devices a mailbox has at most; it has at least one. As many may be
/// leaving besides, and as many as [`MOST_LISTED`] a log's list.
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

/// The longest wait time, in days.
pub const MOST_WAIT_DAYS: u32 = 365;

/// How long a guest pass works, and how long the relay forwards for the endpoint that
/// presented it: an hour, in milliseconds.
pub const PASS_LIFETIME: u64 = 3_600_000;

/// How many connections the relay answers at once at most.
pub const MOST_CONNECTIONS: usize = 64;

/// How many connections from one endpoint the relay answers at once at most.
pub const MOST_FROM_ONE: usize = 2;

/// How many connections of one replica's key the relay answers at once at most, once their
/// hellos proved it, whatever their endpoints.
pub const MOST_OF_ONE_KEY: usize = 4;
