//! `nibrelay`'s server, which devices reach when they cannot reach each other directly
//! ([technical design](https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#107-relays)).
//! Its one function so far is to [`forward`] connections, on iroh's relay protocol: QUIC's
//! TLS between two replicas goes through it sealed.
//!
//! A relay holds no key of NibKeep's and reads no log. So this crate depends on no crate of
//! NibKeep's but `nibkeep-tls`, the key exchange of TLS, which a check of the repository's
//! scripts holds it to.

pub mod forward;
#[cfg(feature = "testing")]
pub mod testing;
