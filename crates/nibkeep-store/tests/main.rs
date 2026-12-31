//! The crate's integration tests, one binary of them: each file is a module.

#![allow(clippy::disallowed_methods, clippy::disallowed_macros)] // Tests may.

mod batch;
mod blob_keys;
mod blobs;
mod common;
mod crash;
mod drafts;
mod encrypted;
mod false_copies;
mod gone;
mod lines;
mod packs;
mod pending;
mod power_loss;
mod purges;
mod recipes;
mod repair;
mod saves;
mod search;
mod several;
mod small_blobs;
mod state;
mod state_file;
mod store;
mod version1;
mod versions;
