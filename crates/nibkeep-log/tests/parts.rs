//! A change taken apart for a storage, and put together again; and its key, which every replica
//! wraps alike.

use std::collections::{BTreeMap, BTreeSet};

use crate::common::Device;
use nibkeep_base::cbor::{self, ToCbor, Value as Cbor};
use nibkeep_base::{Hash, SpaceId};
use nibkeep_crypto::{Envelope, Key};
use nibkeep_log::{
	Change, ChangeId, ChangeParts, Draft, Kind, Parcel, Payload, Purges, Received, SealedPayload,
	SpaceKeys, WrappedChangeKey,
};
use nibkeep_model::storage::Infallibly;
use nibkeep_testkit::{TestRng, millis_at};
use nibkeep_time::Timestamp;

fn start() -> u64 {
	millis_at("2026-12-24", 9, 0)
}

/// A change of every form: without parents and with two, ordinary and governing, one that seals
/// a statement, one that purges, and one that restores.
fn changes(rng: &mut TestRng, space: SpaceId, keys: &SpaceKeys) -> Vec<Parcel> {
	let author = rng.signing_key();
	let parents: Vec<ChangeId> = [b"one", b"two"]
		.iter()
		.map(|parent| ChangeId::from_hash(Hash::of(*parent)))
		.collect();
	let destroyed = Purges {
		changes: BTreeSet::from([parents[0]]),
		statements: BTreeSet::from([rng.statement_id()]),
		blobs: BTreeSet::from([Hash::of(b"a blob")]),
	};
	let plain = Draft::new([], Timestamp::new(start(), 0), Payload::default());
	let two_parents = Draft::new(parents, Timestamp::new(start(), 7), Payload::default());
	let governing = Draft {
		kind: Kind::Governing,
		..two_parents.clone()
	};
	let sealing = Draft {
		record_keys: BTreeMap::from([(rng.statement_id(), Hash::of(b"a record key"))]),
		..plain.clone()
	};
	let purging = Draft {
		purges: destroyed.clone(),
		..plain.clone()
	};
	let restoring = Draft {
		restores: destroyed,
		..plain.clone()
	};
	[plain, two_parents, governing, sealing, purging, restoring]
		.iter()
		.map(|draft| Change::create(space, keys, &author, draft, rng))
		.collect()
}

#[test]
fn a_change_put_together_from_its_parts_is_the_same_to_the_byte() {
	let mut rng = TestRng::new("parts");
	let space = rng.space_id();
	let keys = SpaceKeys::new(0, rng.key());
	for Parcel {
		change, payload, ..
	} in changes(&mut rng, space, &keys)
	{
		let parts = change.to_parts();
		let nothing_more = change.sealed().is_empty() && !change.purges_or_restores();
		assert_eq!(parts.rest.is_none(), nothing_more);
		if let Some(rest) = &parts.rest {
			assert_eq!(ChangeParts::purges_in(rest).as_ref(), Ok(change.purges()));
		}
		let again = Change::from_parts(space, parts).expect("goes together");
		assert_eq!(again.id(), change.id());
		assert_eq!(cbor::to_vec(&again), cbor::to_vec(&change));
		assert_eq!(again.verify(), Ok(()));

		let payload = payload.expect("a payload");
		let bytes = payload.to_bytes();
		assert_eq!(bytes.len(), payload.byte_len());
		assert_eq!(SealedPayload::from_bytes(&bytes), Some(payload));
	}
}

#[test]
fn parts_that_do_not_belong_together_make_no_change_or_another() {
	let mut rng = TestRng::new("other parts");
	let space = rng.space_id();
	let keys = SpaceKeys::new(0, rng.key());
	let [plain, _, governing, ..] = &changes(&mut rng, space, &keys)[..] else {
		panic!("the changes");
	};
	let parts = plain.change.to_parts();
	let full = governing.change.to_parts();
	for wrong in [
		ChangeParts {
			author: full.author.clone(),
			..parts.clone()
		},
		ChangeParts {
			signature: full.signature.clone(),
			..parts.clone()
		},
		ChangeParts {
			kind: Kind::Governing,
			..parts.clone()
		},
		ChangeParts {
			rest: Some(vec![0x80]),
			..parts.clone()
		},
	] {
		assert!(Change::from_parts(space, wrong).is_err());
	}
	let other = Change::from_parts(rng.space_id(), parts.clone()).expect("goes together");
	assert_ne!(other.id(), plain.change.id());
	assert!(other.verify().is_err());
}

/// The key of a change wrapped under a random nonce, as every replica did before.
fn wrapped_at_random(
	space: SpaceId,
	parcel: &Parcel,
	space_key: &Key,
	rng: &mut TestRng,
) -> WrappedChangeKey {
	let wrapping = space_key.derive("nibkeep 2026-10 change keys");
	let owner = cbor::encode(&Cbor::Array(vec![space.to_cbor(), parcel.id().to_cbor()]));
	let envelope: Envelope = cbor::from_slice(&cbor::to_vec(&parcel.keys[0])).expect("an envelope");
	let key = envelope.open_key(&wrapping, &owner).expect("opens");
	let again = Envelope::seal_key(&wrapping, &key, &owner, rng);
	cbor::from_slice(&cbor::to_vec(&again)).expect("a wrapped key")
}

#[test]
fn every_replica_keeps_a_changes_key_wrapped_alike() {
	let mut rng = TestRng::new("wrapped alike");
	let space = rng.space_id();
	let space_key = rng.key();
	let keys = SpaceKeys::new(0, space_key.clone());
	let mut phone = Device::new(&mut rng, space);
	let change = phone.commit(&keys, vec![], start(), &mut rng);
	let own = &change.keys[0];
	let stored = own.to_stored(change.id()).expect("its nonce is the ID's");
	assert_eq!(stored.len(), 48, "a key and a tag");
	assert_eq!(
		WrappedChangeKey::from_stored(change.id(), stored).as_ref(),
		Some(own)
	);

	let other = wrapped_at_random(space, &change, &space_key, &mut rng);
	assert_ne!(&other, own);
	assert_eq!(other.to_stored(change.id()), None);
	assert_eq!(other.rewrapped(&change.change, &keys).as_ref(), Some(own));
	let strangers = SpaceKeys::new(1, rng.key());
	assert_eq!(other.rewrapped(&change.change, &strangers), None);

	// Whether it comes with the change, or after it.
	let with_it = Parcel {
		keys: vec![other.clone()],
		..change.clone()
	};
	let mut laptop = Device::new(&mut rng, space);
	assert_eq!(
		laptop.log.receive(with_it.clone(), &keys, start()),
		Ok(Received::Accepted(vec![change.id()]))
	);
	assert_eq!(
		laptop.log.parcel(change.id()).infallible(),
		Some(change.clone())
	);
	let mut desk = Device::new(&mut rng, space);
	let alone = Parcel {
		keys: vec![],
		..change.clone()
	};
	desk.log.receive(alone, &keys, start()).expect("receives");
	assert_eq!(
		desk.log.receive_change_key(change.id(), other, &keys),
		Ok(true)
	);
	assert_eq!(
		desk.log.parcel(change.id()).infallible(),
		Some(change.clone())
	);

	// One that lacks the space key keeps it as it came, until it has the key.
	let mut newcomer = Device::new(&mut rng, space);
	newcomer
		.log
		.receive(with_it.clone(), &strangers, start())
		.expect("receives");
	assert_eq!(
		newcomer.log.change_keys_of(change.id()).infallible(),
		with_it.keys
	);
	newcomer.log.open_changes(&keys).expect("opens");
	assert_eq!(newcomer.log.parcel(change.id()).infallible(), Some(change));
}
