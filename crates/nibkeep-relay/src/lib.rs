//! `nibrelay`'s server, which devices reach when they cannot reach each other directly
//! ([technical design](https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#107-relays)).
//! It [`forward`]s connections, on iroh's relay protocol: QUIC's TLS between two replicas
//! goes through it sealed. Where its operator turns them on, it also keeps [`mailbox`]es,
//! where replicas leave their spaces' sealed changes and blobs for each other.
//!
//! A relay holds no key of a space. So this crate depends on no crate of NibKeep's that
//! holds or opens one: only on `nibkeep-tls`, `nibkeep-sync`, `nibkeep-log` and the crates
//! under them, which a check of the repository's scripts holds it to.

pub mod bucket;
pub mod forward;
pub mod mailbox;
#[cfg(feature = "testing")]
pub mod testing;
