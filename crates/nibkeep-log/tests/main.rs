//! The crate's integration tests, one binary of them: each file is a module.

#![allow(clippy::disallowed_methods, clippy::disallowed_macros)] // Tests may.

mod blobs;
mod choices;
mod claims;
mod common;
mod governance;
mod groups;
mod header_log;
mod list;
mod log;
mod nested_groups;
mod parts;
mod purge;
mod recipes;
mod recovery;
mod recovery_with_members;
mod restore;
mod roles;
mod scenarios;
mod secrets;
mod shared_groups;
mod small_cases;
mod storage;
