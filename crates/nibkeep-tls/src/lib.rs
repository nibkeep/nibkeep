//! TLS's key exchange: X25519MLKEM768 alone, the hybrid of ML-KEM-768 and X25519 of
//! [RFC 10024](https://www.rfc-editor.org/rfc/rfc10024), so that a recorded connection stays
//! confidential against a future quantum computer, as long as either half holds. Everything
//! else in TLS is ring's, which has no ML-KEM: the ML-KEM half is the `ml-kem` crate's, as
//! in the X-Wing keys of `nibkeep-crypto`, and the X25519 half is ring's own group.
//!
//! Replicas use [`provider`], and so does a relay where they reach it. A relay's HTTPS port
//! also takes [`provider_with_x25519`], so that a certificate authority reaches it
//! (`docs/Technical-design.md`, 10.7). This crate holds no key of NibKeep's own, so a relay
//! takes it without the engine.

use std::sync::Arc;

use ml_kem::array::Array;
use ml_kem::ml_kem_768::{Ciphertext, DecapsulationKey, EncapsulationKey};
use ml_kem::{B32, Decapsulate, KeyExport, KeyInit, Seed};
use rustls::crypto::ring::{default_provider, kx_group::X25519};
use rustls::crypto::{
	ActiveKeyExchange, CompletedKeyExchange, CryptoProvider, SharedSecret, SupportedKxGroup,
};
use rustls::ffdhe_groups::FfdheGroup;
use rustls::{Error, NamedGroup, PeerMisbehaved, ProtocolVersion};
use zeroize::Zeroizing;

/// The length of ML-KEM-768's encapsulation key, the first part of the client's share.
const ENCAPSULATION_KEY_LEN: usize = 1184;

/// The length of ML-KEM-768's ciphertext, the first part of the server's share.
const CIPHERTEXT_LEN: usize = 1088;

/// The length of an X25519 share, the second part of either side's share.
const X25519_LEN: usize = 32;

/// What a share of the wrong form, or an encapsulation key that fails its check, gives.
const INVALID: Error = Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare);

/// ring's crypto provider with X25519MLKEM768 as its only key exchange, so that neither side
/// offers or accepts a classical one.
#[must_use]
pub fn provider() -> Arc<CryptoProvider> {
	Arc::new(CryptoProvider {
		kx_groups: vec![X25519MLKEM768],
		..default_provider()
	})
}

/// ring's crypto provider with X25519MLKEM768 first and X25519 after it, for a relay's HTTPS
/// port alone: a certificate authority's ACME API, and its check of the relay's name, may
/// offer only X25519. A replica offers X25519MLKEM768 alone, so a server with this provider
/// still agrees on it with every replica.
#[must_use]
pub fn provider_with_x25519() -> Arc<CryptoProvider> {
	Arc::new(CryptoProvider {
		kx_groups: vec![X25519MLKEM768, X25519],
		..default_provider()
	})
}

/// The key exchange X25519MLKEM768.
pub static X25519MLKEM768: &dyn SupportedKxGroup = &Hybrid;

#[derive(Debug)]
struct Hybrid;

/// Fills `bytes` from the system's random number generator, as ring's X25519 does.
fn fill(bytes: &mut [u8]) -> Result<(), Error> {
	getrandom::fill(bytes).map_err(|_| Error::FailedToGetRandomBytes)
}

/// The shared secret: ML-KEM's, then X25519's, 64 bytes in all.
fn secret(post_quantum: &[u8], classical: &[u8]) -> SharedSecret {
	let mut bytes = Vec::with_capacity(post_quantum.len() + classical.len());
	bytes.extend_from_slice(post_quantum);
	bytes.extend_from_slice(classical);
	SharedSecret::from(bytes)
}

impl SupportedKxGroup for Hybrid {
	/// The client's side: its share is a new encapsulation key, then a new X25519 share.
	fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, Error> {
		let mut seed = Zeroizing::new(Seed::default());
		fill(&mut seed)?;
		let decapsulation = DecapsulationKey::new(&seed);
		let classical = X25519.start()?;
		let mut share = Vec::with_capacity(ENCAPSULATION_KEY_LEN + X25519_LEN);
		share.extend_from_slice(&decapsulation.encapsulation_key().to_bytes());
		share.extend_from_slice(classical.pub_key());
		Ok(Box::new(Active {
			decapsulation,
			classical,
			share,
		}))
	}

	/// The server's side: its share is the ciphertext of a key encapsulated to the client's
	/// encapsulation key, then a new X25519 share.
	fn start_and_complete(&self, client_share: &[u8]) -> Result<CompletedKeyExchange, Error> {
		if client_share.len() != ENCAPSULATION_KEY_LEN + X25519_LEN {
			return Err(INVALID);
		}
		let (encapsulation, classical) = client_share.split_at(ENCAPSULATION_KEY_LEN);
		// Making the key checks it as FIPS 203 says, which RFC 10024 requires.
		let encapsulation = Array::try_from(encapsulation).map_err(|_| INVALID)?;
		let encapsulation = EncapsulationKey::new(&encapsulation).map_err(|_| INVALID)?;
		let mut randomness = Zeroizing::new(B32::default());
		fill(&mut randomness)?;
		let (ciphertext, post_quantum) = encapsulation.encapsulate_deterministic(&randomness);
		let post_quantum = Zeroizing::new(post_quantum);
		let classical = X25519.start_and_complete(classical)?;
		let mut share = Vec::with_capacity(CIPHERTEXT_LEN + X25519_LEN);
		share.extend_from_slice(&ciphertext);
		share.extend_from_slice(&classical.pub_key);
		Ok(CompletedKeyExchange {
			group: NamedGroup::X25519MLKEM768,
			pub_key: share,
			secret: secret(&post_quantum, classical.secret.secret_bytes()),
		})
	}

	fn ffdhe_group(&self) -> Option<FfdheGroup<'static>> {
		None
	}

	fn name(&self) -> NamedGroup {
		NamedGroup::X25519MLKEM768
	}

	fn usable_for_version(&self, version: ProtocolVersion) -> bool {
		version == ProtocolVersion::TLSv1_3
	}
}

/// The client's side of an exchange it started.
struct Active {
	decapsulation: DecapsulationKey,
	classical: Box<dyn ActiveKeyExchange>,
	share: Vec<u8>,
}

impl ActiveKeyExchange for Active {
	fn complete(self: Box<Self>, server_share: &[u8]) -> Result<SharedSecret, Error> {
		if server_share.len() != CIPHERTEXT_LEN + X25519_LEN {
			return Err(INVALID);
		}
		let Self {
			decapsulation,
			classical,
			..
		} = *self;
		let (ciphertext, classical_share) = server_share.split_at(CIPHERTEXT_LEN);
		let ciphertext = Ciphertext::try_from(ciphertext).map_err(|_| INVALID)?;
		let post_quantum = Zeroizing::new(decapsulation.decapsulate(&ciphertext));
		let classical = classical.complete(classical_share)?;
		Ok(secret(&post_quantum, classical.secret_bytes()))
	}

	fn pub_key(&self) -> &[u8] {
		&self.share
	}

	fn ffdhe_group(&self) -> Option<FfdheGroup<'static>> {
		None
	}

	fn group(&self) -> NamedGroup {
		NamedGroup::X25519MLKEM768
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use x25519_dalek::{PublicKey, StaticSecret};

	/// The error of a result that must be one.
	fn refusal<T>(result: Result<T, Error>) -> Error {
		match result {
			Ok(_) => panic!("accepted"),
			Err(error) => error,
		}
	}

	fn x25519(secret: &StaticSecret, public: &[u8]) -> [u8; 32] {
		let public: [u8; 32] = public.try_into().expect("32 bytes");
		*secret.diffie_hellman(&PublicKey::from(public)).as_bytes()
	}

	#[test]
	fn both_sides_agree_on_a_secret_of_64_bytes() {
		let client = X25519MLKEM768.start().expect("starts");
		assert_eq!(client.pub_key().len(), 1216);
		assert_eq!(client.group(), NamedGroup::X25519MLKEM768);
		let server = X25519MLKEM768
			.start_and_complete(client.pub_key())
			.expect("completes");
		assert_eq!(server.group, NamedGroup::X25519MLKEM768);
		assert_eq!(server.pub_key.len(), 1120);
		let secret = client.complete(&server.pub_key).expect("completes");
		assert_eq!(secret.secret_bytes().len(), 64);
		assert_eq!(secret.secret_bytes(), server.secret.secret_bytes());
	}

	#[test]
	fn each_exchange_has_new_shares() {
		let first = X25519MLKEM768.start().expect("starts");
		let second = X25519MLKEM768.start().expect("starts");
		assert_ne!(first.pub_key(), second.pub_key());
		let first = X25519MLKEM768
			.start_and_complete(first.pub_key())
			.expect("completes");
		let again = X25519MLKEM768
			.start_and_complete(second.pub_key())
			.expect("completes");
		assert_ne!(first.pub_key, again.pub_key);
	}

	/// The server's share and secret, checked by a client made of ML-KEM and X25519 apart:
	/// the ciphertext then the X25519 share, and ML-KEM's secret then X25519's (RFC 10024).
	#[test]
	fn the_server_follows_rfc_10024() {
		let decapsulation = DecapsulationKey::from_seed(Array::from([7; 64]));
		let classical = StaticSecret::from([9; 32]);
		let mut share = decapsulation.encapsulation_key().to_bytes().to_vec();
		share.extend_from_slice(PublicKey::from(&classical).as_bytes());
		let server = X25519MLKEM768
			.start_and_complete(&share)
			.expect("completes");
		let (ciphertext, server_classical) = server.pub_key.split_at(1088);
		let ciphertext = Ciphertext::try_from(ciphertext).expect("a ciphertext");
		let mut expected = decapsulation.decapsulate(&ciphertext).to_vec();
		expected.extend_from_slice(&x25519(&classical, server_classical));
		assert_eq!(server.secret.secret_bytes(), expected);
	}

	/// The client's share and secret, checked by a server made of ML-KEM and X25519 apart.
	#[test]
	fn the_client_follows_rfc_10024() {
		let client = X25519MLKEM768.start().expect("starts");
		let (encapsulation, client_classical) = client.pub_key().split_at(1184);
		let encapsulation = EncapsulationKey::new(
			&Array::try_from(encapsulation).expect("an encapsulation key's length"),
		)
		.expect("an encapsulation key");
		let (ciphertext, post_quantum) =
			encapsulation.encapsulate_deterministic(&Array::from([5; 32]));
		let classical = StaticSecret::from([6; 32]);
		let mut expected = post_quantum.to_vec();
		expected.extend_from_slice(&x25519(&classical, client_classical));
		let mut reply = ciphertext.to_vec();
		reply.extend_from_slice(PublicKey::from(&classical).as_bytes());
		let secret = client.complete(&reply).expect("completes");
		assert_eq!(secret.secret_bytes(), expected);
	}

	#[test]
	fn shares_of_another_length_are_refused() {
		let client = X25519MLKEM768.start().expect("starts");
		let share = client.pub_key().to_vec();
		for wrong in [&share[..1215], &[share.as_slice(), &[0]].concat()[..], &[]] {
			assert!(matches!(
				refusal(X25519MLKEM768.start_and_complete(wrong)),
				Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare)
			));
		}
		let server = X25519MLKEM768
			.start_and_complete(&share)
			.expect("completes");
		let short = &server.pub_key[..1119];
		assert!(matches!(
			refusal(client.complete(short)),
			Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare)
		));
	}

	/// An encapsulation key whose coefficients are not below ML-KEM's modulus fails the
	/// check that RFC 10024 requires.
	#[test]
	fn an_encapsulation_key_that_fails_its_check_is_refused() {
		let client = X25519MLKEM768.start().expect("starts");
		let mut share = client.pub_key().to_vec();
		share[..1184].fill(0xff);
		assert!(matches!(
			refusal(X25519MLKEM768.start_and_complete(&share)),
			Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare)
		));
	}

	/// An X25519 share of small order would give a secret of zeros on that half.
	#[test]
	fn an_x25519_share_of_small_order_is_refused() {
		let client = X25519MLKEM768.start().expect("starts");
		let mut share = client.pub_key().to_vec();
		share[1184..].fill(0);
		assert!(X25519MLKEM768.start_and_complete(&share).is_err());
		let server = X25519MLKEM768
			.start_and_complete(client.pub_key())
			.expect("completes");
		let mut reply = server.pub_key.clone();
		reply[1088..].fill(0);
		assert!(client.complete(&reply).is_err());
	}

	#[test]
	fn the_provider_offers_the_hybrid_alone() {
		let names: Vec<_> = provider()
			.kx_groups
			.iter()
			.map(|group| group.name())
			.collect();
		assert_eq!(names, [NamedGroup::X25519MLKEM768]);
		assert!(X25519MLKEM768.usable_for_version(ProtocolVersion::TLSv1_3));
		assert!(!X25519MLKEM768.usable_for_version(ProtocolVersion::TLSv1_2));
	}

	#[test]
	fn a_relay_offers_the_hybrid_first_and_x25519_after_it() {
		let names: Vec<_> = provider_with_x25519()
			.kx_groups
			.iter()
			.map(|group| group.name())
			.collect();
		assert_eq!(names, [NamedGroup::X25519MLKEM768, NamedGroup::X25519]);
	}
}
