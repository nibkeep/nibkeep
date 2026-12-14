//! The crate's integration tests, one binary of them: each file is a module.

mod connections;
mod first_message;

// The replicas' key exchange, for a client that sends what a replica never would.
#[path = "../src/kx.rs"]
mod kx;
