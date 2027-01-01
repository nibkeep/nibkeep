//! The end-to-end tests of `nib` ([technical design: end-to-end tests]), one module for each story, in one
//! executable, so that `nib` is built once and the stories run side by side.
//!
//! [technical design: end-to-end tests]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#18-end-to-end-tests

#![allow(clippy::disallowed_methods, clippy::disallowed_macros)]
// Tests may.

// SNAPSHOTS=overwrite writes every snapshot as a raw string with hashes, which one that holds
// a quote needs.
#![allow(clippy::needless_raw_string_hashes)]

mod ai_agent;
mod common;
// Only on Windows is a clipboard of the test's own at hand.
#[cfg(windows)]
mod copied;
mod first_steps;
mod folders;
mod interrupted;
mod killed;
mod links;
mod live_folders;
mod lost_phone;
mod mailbox;
// SIGTERM ends the service there, which Windows lacks.
#[cfg(unix)]
mod nas;
mod planner;
mod recovered;
mod restored;
mod shared_space;
mod two_devices;
