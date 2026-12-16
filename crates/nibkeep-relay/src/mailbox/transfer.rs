//! Backups of the mailboxes, and moves of one mailbox between relays.

/// What a backup copied.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Backup;

/// What an export copied.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Exported;

/// What an import took.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Imported;
