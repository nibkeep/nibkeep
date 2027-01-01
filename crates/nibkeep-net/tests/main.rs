//! The crate's integration tests, one binary of them: each file is a module.

#![allow(clippy::disallowed_methods, clippy::disallowed_macros)] // Tests may.

mod connections;
mod first_message;
mod mailboxes;
mod relays;
