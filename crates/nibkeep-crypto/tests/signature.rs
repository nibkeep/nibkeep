//! Signatures over a context and a message: the hybrid of Ed25519 and ML-DSA-65, and the
//! Ed25519 half alone.

use crate::common::{hex, rng};
use ed25519_dalek::Signer as _;
use ml_dsa::MlDsa65;
use ml_dsa::signature::Keypair as _;
use nibkeep_base::cbor::{self, ToCbor, Value};
use nibkeep_crypto::{
	CryptoError, Ed25519Key, Ed25519Signature, Ed25519SigningKey, KeyId, ML_DSA_KEY_LEN, ShortKey,
	Signature, SigningKey, VerifyingKey,
};

/// Secret and public keys from RFC 8032, section 7.1, tests 1 to 3.
const RFC_8032: [(&str, &str); 3] = [
	(
		"9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60",
		"d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
	),
	(
		"4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb",
		"3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c",
	),
	(
		"c5aa8df43f9f837bedb7442f31dcb7b166d38535076f094b85ce3a2e0b4458f7",
		"fc51cd8e6218a1a38da47ed00230f0580816ed13ba3303ac5deb911548908025",
	),
];

/// The bytes 0, 1, …, 31.
const COUNTING: [u8; 32] = [
	0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25,
	26, 27, 28, 29, 30, 31,
];

fn bytes32(text: &str) -> [u8; 32] {
	hex(text).try_into().expect("32 bytes")
}

/// Builds the CBOR array `[suite, bytes...]`.
fn versioned(suite: u8, items: &[&[u8]]) -> Vec<u8> {
	cbor::encode(&Value::Array(
		std::iter::once(suite.to_cbor())
			.chain(items.iter().map(|item| Value::Bytes(item.to_vec())))
			.collect(),
	))
}

/// The canonical encoding of `[suite, context, message]`, or of `[context, message]`
/// without a suite.
fn encoded(suite: Option<u8>, context: &str, message: &[u8]) -> Vec<u8> {
	cbor::encode(&Value::Array(
		suite
			.map(|suite| suite.to_cbor())
			.into_iter()
			.chain([Value::Text(context.into()), Value::Bytes(message.to_vec())])
			.collect(),
	))
}

/// The ML-DSA-65 key made from the seed 0, 1, …, 31, as the IETF LAMPS working group's
/// examples have it.
fn lamps_example() -> Vec<u8> {
	let text: String = include_str!("vectors/ml-dsa-65.txt")
		.lines()
		.filter(|line| !line.starts_with('#'))
		.collect();
	hex(&text)
}

#[test]
fn ml_dsa_makes_the_published_key_from_a_seed() {
	let key = ml_dsa::SigningKey::<MlDsa65>::from_seed(&ml_dsa::B32::from(COUNTING));
	assert_eq!(key.verifying_key().encode().as_slice(), lamps_example());
}

#[test]
fn both_halves_are_derived_from_the_one_secret() {
	let key = SigningKey::from_bytes(&COUNTING);
	let ed25519 = ed25519_dalek::SigningKey::from_bytes(&blake3::derive_key(
		"nibkeep 2026-12 ed25519 signing key",
		&COUNTING,
	));
	let ml_dsa = ml_dsa::SigningKey::<MlDsa65>::from_seed(&ml_dsa::B32::from(blake3::derive_key(
		"nibkeep 2026-12 ml-dsa signing seed",
		&COUNTING,
	)));
	let verifying = key.verifying_key();
	assert_eq!(
		verifying.ed25519().as_bytes(),
		ed25519.verifying_key().as_bytes()
	);
	assert_eq!(
		verifying.ml_dsa_bytes().as_slice(),
		ml_dsa.verifying_key().encode().as_slice()
	);
	assert_eq!(
		cbor::to_vec(&verifying),
		versioned(
			2,
			&[
				ed25519.verifying_key().as_bytes(),
				&ml_dsa.verifying_key().encode()
			]
		)
	);
}

#[test]
fn a_keys_id_names_both_halves() {
	let key = SigningKey::from_bytes(&COUNTING).verifying_key();
	let ml_dsa_hash = blake3::hash(key.ml_dsa_bytes());
	let mut material = key.ed25519().as_bytes().to_vec();
	material.extend_from_slice(ml_dsa_hash.as_bytes());
	assert_eq!(
		key.id(),
		KeyId::from_bytes(blake3::derive_key("nibkeep 2026-12 key ids", &material))
	);
	let short = key.short();
	assert_eq!(short.id(), key.id());
	assert_eq!(short.ml_dsa_hash(), ml_dsa_hash.as_bytes());
	assert_eq!(
		cbor::to_vec(&short),
		versioned(2, &[key.ed25519().as_bytes(), ml_dsa_hash.as_bytes()])
	);
	// Another ML-DSA half under the same Ed25519 half is another key.
	let other = SigningKey::generate(&mut rng("other half")).verifying_key();
	let paired =
		VerifyingKey::from_parts(key.ed25519().as_bytes(), other.ml_dsa_bytes()).expect("a key");
	assert_ne!(paired.id(), key.id());
	assert_ne!(paired, key);
}

#[test]
fn a_hybrid_signature_is_both_halves_over_the_suite_the_context_and_the_message() {
	let key = SigningKey::from_bytes(&COUNTING);
	let signature = key.sign("nibkeep test", b"hello");
	let signed = encoded(Some(2), "nibkeep test", b"hello");
	let verifying = key.verifying_key();
	let ed25519 =
		ed25519_dalek::VerifyingKey::from_bytes(verifying.ed25519().as_bytes()).expect("a key");
	ed25519
		.verify_strict(
			&signed,
			&ed25519_dalek::Signature::from_bytes(signature.ed25519_bytes()),
		)
		.expect("a valid Ed25519 half");
	let ml_dsa = ml_dsa::VerifyingKey::<MlDsa65>::decode(
		&ml_dsa::EncodedVerifyingKey::<MlDsa65>::try_from(&verifying.ml_dsa_bytes()[..])
			.expect("1,952 bytes"),
	);
	let half = ml_dsa::Signature::<MlDsa65>::decode(
		&ml_dsa::EncodedSignature::<MlDsa65>::try_from(&signature.ml_dsa_bytes()[..])
			.expect("3,309 bytes"),
	)
	.expect("a signature");
	assert!(ml_dsa.verify_with_context(&signed, &[], &half));
	assert_eq!(
		cbor::to_vec(&signature),
		versioned(2, &[signature.ed25519_bytes(), signature.ml_dsa_bytes()])
	);
	// The ML-DSA half is deterministic.
	assert_eq!(key.sign("nibkeep test", b"hello"), signature);
}

#[test]
fn a_hybrid_signature_counts_only_if_both_halves_verify() {
	let key = SigningKey::generate(&mut rng("both halves"));
	let verifying = key.verifying_key();
	let signature = key.sign("nibkeep test", b"hello");
	assert_eq!(
		verifying.verify("nibkeep test", b"hello", &signature),
		Ok(())
	);
	let ed25519 = *signature.ed25519_bytes();
	let ml_dsa = signature.ml_dsa_bytes().to_vec();
	let other = key.sign("nibkeep test", b"other");
	for (ed25519, ml_dsa) in [
		(*other.ed25519_bytes(), ml_dsa.clone()),
		(ed25519, other.ml_dsa_bytes().to_vec()),
		(ed25519, vec![0; ml_dsa.len()]),
		([0; 64], ml_dsa.clone()),
	] {
		let mixed: Signature =
			cbor::from_slice(&versioned(2, &[&ed25519, &ml_dsa])).expect("decodes");
		assert_eq!(
			verifying.verify("nibkeep test", b"hello", &mixed),
			Err(CryptoError::InvalidSignature)
		);
	}
	// A key whose ML-DSA half is another's takes none of this key's signatures.
	let other_half = SigningKey::generate(&mut rng("other half")).verifying_key();
	let paired =
		VerifyingKey::from_parts(verifying.ed25519().as_bytes(), other_half.ml_dsa_bytes())
			.expect("a key");
	assert_eq!(
		paired.verify("nibkeep test", b"hello", &signature),
		Err(CryptoError::InvalidSignature)
	);
}

#[test]
fn signatures_verify_only_for_the_same_key_context_and_message() {
	let key = SigningKey::generate(&mut rng("signing"));
	let verifying_key = key.verifying_key();
	let signature = key.sign("nibkeep test", b"hello");
	assert_eq!(
		verifying_key.verify("nibkeep test", b"hello!", &signature),
		Err(CryptoError::InvalidSignature)
	);
	assert_eq!(
		verifying_key.verify("nibkeep other test", b"hello", &signature),
		Err(CryptoError::InvalidSignature)
	);
	let other = SigningKey::generate(&mut rng("other")).verifying_key();
	assert_eq!(
		other.verify("nibkeep test", b"hello", &signature),
		Err(CryptoError::InvalidSignature)
	);
	let short = key.short_key();
	let alone = key.sign_ed25519("nibkeep test", b"hello");
	assert_eq!(short.verify("nibkeep test", b"hello", &alone), Ok(()));
	assert_eq!(
		short.verify("nibkeep test", b"hello!", &alone),
		Err(CryptoError::InvalidSignature)
	);
	assert_eq!(
		short.verify("nibkeep other test", b"hello", &alone),
		Err(CryptoError::InvalidSignature)
	);
}

#[test]
fn the_ed25519_half_alone_signs_the_context_and_the_message() {
	let key = SigningKey::from_bytes(&COUNTING);
	let signature = key.sign_ed25519("nibkeep test", b"hello");
	let ed25519 = ed25519_dalek::VerifyingKey::from_bytes(key.short_key().ed25519().as_bytes())
		.expect("a key");
	ed25519
		.verify_strict(
			&encoded(None, "nibkeep test", b"hello"),
			&ed25519_dalek::Signature::from_bytes(signature.as_bytes()),
		)
		.expect("a valid Ed25519 signature");
	assert_eq!(
		cbor::to_vec(&signature),
		versioned(1, &[signature.as_bytes()])
	);
}

#[test]
fn neither_half_of_a_hybrid_signature_passes_for_one_of_ed25519_alone() {
	let key = SigningKey::generate(&mut rng("stripped"));
	let signature = key.sign("nibkeep test", b"hello");
	let stripped: Ed25519Signature =
		cbor::from_slice(&versioned(1, &[signature.ed25519_bytes()])).expect("decodes");
	assert_eq!(
		key.short_key().verify("nibkeep test", b"hello", &stripped),
		Err(CryptoError::InvalidSignature)
	);
}

#[test]
fn ed25519_keys_verify_rfc_8032_signatures_strictly() {
	for (secret, public) in RFC_8032 {
		let signing = ed25519_dalek::SigningKey::from_bytes(&bytes32(secret));
		let key = Ed25519Key::from_bytes(&bytes32(public)).expect("a key");
		assert_eq!(cbor::to_vec(&key), versioned(1, &[&hex(public)]));
		let signature: Ed25519Signature = cbor::from_slice(&versioned(
			1,
			&[&signing
				.sign(&encoded(None, "nibkeep test", b"hello"))
				.to_bytes()],
		))
		.expect("decodes");
		assert_eq!(key.verify("nibkeep test", b"hello", &signature), Ok(()));
	}
}

#[test]
fn signatures_with_a_non_canonical_scalar_are_rejected() {
	let key = SigningKey::generate(&mut rng("malleability"));
	// Adding the group order L to S gives another encoding of the same signature, which
	// lax verification accepts. L = 2^252 + 27742317777372353535851937790883648493.
	let order = hex("edd3f55c1a631258d69cf7a2def9de1400000000000000000000000000000010");
	let add_order = |signature: &[u8; 64]| {
		let mut bytes = signature.to_vec();
		let mut carry = 0;
		for (byte, order_byte) in bytes[32..].iter_mut().zip(&order) {
			let sum = u16::from(*byte) + u16::from(*order_byte) + carry;
			*byte = sum.to_le_bytes()[0];
			carry = sum >> 8;
		}
		assert_eq!(carry, 0, "S + L fits in 32 bytes");
		bytes
	};
	let alone = key.sign_ed25519("nibkeep test", b"hello");
	let changed: Ed25519Signature =
		cbor::from_slice(&versioned(1, &[&add_order(alone.as_bytes())])).expect("decodes");
	assert_eq!(
		key.short_key().verify("nibkeep test", b"hello", &changed),
		Err(CryptoError::InvalidSignature)
	);
	let hybrid = key.sign("nibkeep test", b"hello");
	let changed: Signature = cbor::from_slice(&versioned(
		2,
		&[&add_order(hybrid.ed25519_bytes()), hybrid.ml_dsa_bytes()],
	))
	.expect("decodes");
	assert_eq!(
		key.verifying_key()
			.verify("nibkeep test", b"hello", &changed),
		Err(CryptoError::InvalidSignature)
	);
}

#[test]
fn small_order_ed25519_keys_are_rejected() {
	// The neutral element, and a point of order 4.
	let mut neutral = [0; 32];
	neutral[0] = 1;
	let ml_dsa = [0; ML_DSA_KEY_LEN];
	for key in [neutral, [0; 32]] {
		assert!(cbor::from_slice::<Ed25519Key>(&versioned(1, &[&key])).is_err());
		assert!(cbor::from_slice::<VerifyingKey>(&versioned(2, &[&key, &ml_dsa])).is_err());
		assert!(cbor::from_slice::<ShortKey>(&versioned(2, &[&key, &[0; 32]])).is_err());
	}
}

#[test]
fn non_canonical_ed25519_keys_are_rejected() {
	// A y-coordinate y + p, where p = 2^255 - 19, names the same point as y, and lax
	// decoders accept it. Only y below 19 has such a second encoding below 2^255.
	let mut found = false;
	for y in 2..19_u8 {
		let mut canonical = [0; 32];
		canonical[0] = y;
		match ed25519_dalek::VerifyingKey::from_bytes(&canonical) {
			Ok(point) if !point.is_weak() => {}
			_ => continue,
		}
		found = true;
		let mut non_canonical = [0xff; 32];
		non_canonical[0] = 0xed + y;
		non_canonical[31] = 0x7f;
		assert!(
			ed25519_dalek::VerifyingKey::from_bytes(&non_canonical).is_ok(),
			"the lax decoder accepts y + p"
		);
		// The canonical encoding is remembered once decoded; the other one still fails,
		// also when decoded again.
		for _ in 0..2 {
			assert!(cbor::from_slice::<Ed25519Key>(&versioned(1, &[&canonical])).is_ok());
			assert!(cbor::from_slice::<Ed25519Key>(&versioned(1, &[&non_canonical])).is_err());
		}
	}
	assert!(found, "some y below 19 is on the curve");
}

#[test]
fn keys_decode_the_same_however_often_and_however_many() {
	// More keys than a thread remembers, decoded three times over, and checked each time.
	let keys: Vec<ShortKey> = (0..40)
		.map(|n| SigningKey::generate(&mut rng(&format!("key {n}"))).short_key())
		.collect();
	for _ in 0..3 {
		for key in &keys {
			let read = cbor::from_slice::<ShortKey>(&cbor::to_vec(key)).expect("decodes");
			assert_eq!(read, *key);
			assert_eq!(read.ed25519(), key.ed25519());
		}
	}
	let mut neutral = [0; 32];
	neutral[0] = 1;
	for _ in 0..2 {
		assert!(cbor::from_slice::<Ed25519Key>(&versioned(1, &[&neutral])).is_err());
	}
}

#[test]
fn keys_and_signatures_round_trip_through_cbor_and_text() {
	let key = SigningKey::generate(&mut rng("cbor"));
	let verifying_key = key.verifying_key();
	let signature = key.sign("nibkeep test", b"hello");
	let alone = key.sign_ed25519("nibkeep test", b"hello");
	assert_eq!(
		cbor::from_slice::<VerifyingKey>(&cbor::to_vec(&verifying_key)),
		Ok(verifying_key.clone())
	);
	assert_eq!(
		VerifyingKey::from_text(&verifying_key.to_text()),
		Some(verifying_key.clone())
	);
	assert_eq!(verifying_key.to_text().len(), 2646);
	assert_eq!(
		cbor::from_slice::<ShortKey>(&cbor::to_vec(&key.short_key())),
		Ok(key.short_key())
	);
	assert_eq!(
		cbor::from_slice::<KeyId>(&cbor::to_vec(&key.id())),
		Ok(key.id())
	);
	assert_eq!(
		cbor::from_slice::<Signature>(&cbor::to_vec(&signature)),
		Ok(signature)
	);
	assert_eq!(
		cbor::from_slice::<Ed25519Signature>(&cbor::to_vec(&alone)),
		Ok(alone)
	);
	let copy = SigningKey::from_bytes(key.expose_bytes());
	assert_eq!(copy.verifying_key(), verifying_key);
	assert_eq!(copy.id(), verifying_key.id());
}

#[test]
fn malformed_keys_and_signatures_are_rejected() {
	let key = SigningKey::generate(&mut rng("malformed")).verifying_key();
	let ed25519 = key.ed25519().as_bytes();
	let ml_dsa = key.ml_dsa_bytes();
	assert!(cbor::from_slice::<VerifyingKey>(&versioned(1, &[ed25519, ml_dsa])).is_err());
	assert!(cbor::from_slice::<VerifyingKey>(&versioned(2, &[ed25519, &ml_dsa[1..]])).is_err());
	assert!(cbor::from_slice::<VerifyingKey>(&versioned(2, &[&ed25519[1..], ml_dsa])).is_err());
	assert!(cbor::from_slice::<ShortKey>(&versioned(2, &[ed25519, &[0; 31]])).is_err());
	assert!(cbor::from_slice::<ShortKey>(&versioned(1, &[ed25519, &[0; 32]])).is_err());
	assert!(cbor::from_slice::<Signature>(&versioned(2, &[&[0; 64], &[0; 3308]])).is_err());
	assert!(cbor::from_slice::<Signature>(&versioned(1, &[&[0; 64], &[0; 3309]])).is_err());
	assert!(cbor::from_slice::<Ed25519Signature>(&versioned(2, &[&[0; 64]])).is_err());
	assert!(cbor::from_slice::<Ed25519Signature>(&versioned(1, &[&[0; 63]])).is_err());
	assert!(cbor::from_slice::<KeyId>(&cbor::encode(&Value::Bytes(vec![0; 31]))).is_err());
	let text = key.to_text();
	assert_eq!(VerifyingKey::from_text(&text[1..]), None);
	assert_eq!(VerifyingKey::from_text(&format!("{text}A")), None);
}

#[test]
fn signing_keys_are_never_printed() {
	let key = SigningKey::from_bytes(&bytes32(RFC_8032[0].0));
	let printed = format!("{key:?}");
	assert!(!printed.contains("9d61"), "{printed}");
	let public = key.short_key().ed25519().as_bytes()[..4]
		.iter()
		.fold(String::new(), |text, byte| text + &format!("{byte:02x}"));
	assert!(printed.contains(&public), "{printed}");
}

/// An endpoint's key signs with the secret key of RFC 8032 as it is given, so that the
/// endpoint's ID checks what it signs.
#[test]
fn an_ed25519_key_given_signs_as_rfc_8032_and_the_ed25519_half_do() {
	for (secret, public) in RFC_8032 {
		let secret: [u8; 32] = hex(secret).try_into().expect("32 bytes");
		let key = Ed25519SigningKey::from_bytes(&secret);
		assert_eq!(key.verifying_key().as_bytes().to_vec(), hex(public));
		let signature = key.sign("nibkeep test", b"hello");
		assert_eq!(
			key.verifying_key()
				.verify("nibkeep test", b"hello", &signature),
			Ok(())
		);
		assert_eq!(
			key.verifying_key()
				.verify("nibkeep other test", b"hello", &signature),
			Err(CryptoError::InvalidSignature)
		);
		let dalek = ed25519_dalek::SigningKey::from_bytes(&secret);
		assert_eq!(
			signature.as_bytes(),
			&dalek
				.sign(&encoded(None, "nibkeep test", b"hello"))
				.to_bytes()
		);
	}
	assert!(!format!("{:?}", Ed25519SigningKey::from_bytes(&[7; 32])).contains("0707"));
}
