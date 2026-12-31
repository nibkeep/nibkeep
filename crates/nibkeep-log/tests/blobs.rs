//! Blob keys: wrapped with the space key, and those of content in secret fields with the
//! secrets key inside it; opened on other devices, and purged.

use crate::common;
use nibkeep_testkit::Only as _;

use nibkeep_model::storage::Infallibly;

use std::collections::{BTreeMap, BTreeSet};

use crate::common::Device;
use nibkeep_base::cbor::{self, FromCbor, ToCbor, Value as Cbor};
use nibkeep_base::{Hash, SpaceId};
use nibkeep_crypto::Key;
use nibkeep_log::{
	LogError, Purges, SaidOfBlob, SpaceKeys, WrappedBlobKey, WrappedChangeKey, WrappedKey,
};
use nibkeep_model::{FieldName, Operation, Statement, Value};
use nibkeep_testkit::{TestRng, millis_at};

fn start() -> u64 {
	millis_at("2026-10-12", 10, 0)
}

/// A space with a phone, a laptop, and a new member's device that has only the space's
/// second key so far.
struct Space {
	rng: TestRng,
	id: SpaceId,
	keys: SpaceKeys,
	newest_keys: SpaceKeys,
	phone: Device,
	laptop: Device,
	newcomer: Device,
}

fn space(seed: &str) -> Space {
	let mut rng = TestRng::new(seed);
	let space = rng.space_id();
	let (first, second) = (rng.key(), rng.key());
	let mut keys = SpaceKeys::new(0, first);
	keys.insert(1, second.clone());
	let newest_keys = SpaceKeys::new(1, second);
	let [phone, laptop, newcomer] = [(); 3].map(|()| Device::new(&mut rng, space));
	Space {
		rng,
		id: space,
		keys,
		newest_keys,
		phone,
		laptop,
		newcomer,
	}
}

/// What a device knows after sealing a blob: its content hash, its sealed hash and its key.
struct Blob {
	content: Hash,
	sealed: Hash,
	key: Key,
}

/// Adds the key of a blob to a device, as the device would after sealing the content. The
/// sealed hash stands in for the hash of a sealed blob.
fn add_blob(device: &mut Device, keys: &SpaceKeys, rng: &mut TestRng, content: &[u8]) -> Blob {
	let blob = Blob {
		content: Hash::of(content),
		sealed: Hash::of(&rng.bytes::<32>()),
		key: rng.key(),
	};
	device
		.log
		.add_blob_key(blob.content, blob.sealed, blob.key.clone(), keys, rng)
		.expect("adds the key");
	blob
}

/// The keys of a space with a secrets key of number 0, as a device that holds the secrets
/// has them while they are unlocked.
fn with_secrets(keys: &SpaceKeys, secrets: &Key) -> SpaceKeys {
	let mut keys = keys.clone();
	keys.insert_secrets(0, secrets.clone());
	keys
}

/// Adds the key of a blob of a secret field to a device, as the device would after sealing
/// the content for the secrets.
fn add_secret_blob(
	device: &mut Device,
	keys: &SpaceKeys,
	rng: &mut TestRng,
	content: &[u8],
	sealed: Option<Hash>,
) -> Blob {
	let blob = Blob {
		content: Hash::of(content),
		sealed: sealed.unwrap_or_else(|| Hash::of(&rng.bytes::<32>())),
		key: rng.key(),
	};
	device
		.log
		.add_secret_blob_key(blob.content, blob.sealed, blob.key.clone(), keys, rng)
		.expect("adds the key");
	blob
}

/// The sealed hashes and key bytes that a device opens for some content.
fn opened(device: &Device, content: &Hash, keys: &SpaceKeys) -> Vec<(Hash, [u8; 32])> {
	(device.log.blob_keys(content, keys).infallible().into_iter())
		.map(|(sealed, opened)| (sealed, *opened.key.expose_bytes()))
		.collect()
}

/// Receives every wrapped blob key of `other`.
fn receive_blob_keys(device: &mut Device, other: &Device, keys: &SpaceKeys) {
	for (sealed, wrapped) in other.log.wrapped_blob_keys().infallible() {
		device
			.log
			.receive_blob_key(sealed, wrapped, keys)
			.expect("takes the key");
	}
}

#[test]
fn a_wrapped_key_longer_than_a_real_one_does_not_read() {
	fn envelope(ciphertext: usize) -> Cbor {
		Cbor::Array(vec![
			1_u8.to_cbor(),
			Cbor::Bytes(vec![7; 24]),
			Cbor::Bytes(vec![7; ciphertext]),
		])
	}
	fn reads<T: FromCbor>(value: &Cbor) -> bool {
		cbor::from_slice::<T>(&cbor::encode(value)).is_ok()
	}
	let wrapped = |ciphertext| Cbor::Array(vec![3_u8.to_cbor(), envelope(ciphertext)]);
	// A key with its tag; and for a blob, with its hashes, or wrapped twice.
	assert!(reads::<WrappedKey>(&wrapped(48)));
	assert!(!reads::<WrappedKey>(&wrapped(49)));
	assert!(reads::<WrappedChangeKey>(&envelope(48)));
	assert!(!reads::<WrappedChangeKey>(&envelope(49)));
	assert!(reads::<WrappedBlobKey>(&wrapped(256 - 24)));
	assert!(!reads::<WrappedBlobKey>(&wrapped(256 - 23)));
	// The real ones read back, a secret one too, which is wrapped twice.
	let Space {
		mut rng,
		keys,
		mut phone,
		..
	} = space("wrapped keys of real lengths");
	let secrets = with_secrets(&keys, &rng.key());
	add_blob(&mut phone, &secrets, &mut rng, b"a photo");
	add_secret_blob(&mut phone, &secrets, &mut rng, b"a scan", None);
	for (_, key) in phone.log.wrapped_blob_keys().infallible() {
		let read: WrappedBlobKey = cbor::from_slice(&cbor::to_vec(&key)).expect("reads");
		assert_eq!(read, key);
	}
}

#[test]
fn blob_keys_travel_wrapped_and_open_with_the_space_key() {
	let Space {
		mut rng,
		keys,
		newest_keys,
		mut phone,
		mut laptop,
		mut newcomer,
		..
	} = space("travel");
	let blob = add_blob(&mut phone, &keys, &mut rng, b"a photo");
	let expected = vec![(blob.sealed, *blob.key.expose_bytes())];
	assert_eq!(opened(&phone, &blob.content, &keys), expected);

	let wrapped = phone.log.wrapped_blob_keys_of(&blob.sealed).infallible();
	assert_eq!(wrapped.len(), 1);
	assert_eq!(wrapped[0].epoch(), 1, "wrapped with the newest space key");
	let encoded = cbor::to_vec(&wrapped[0]);
	let decoded: WrappedBlobKey = cbor::from_slice(&encoded).expect("decodes");
	assert_eq!(decoded, wrapped[0]);
	let content = blob.content.to_multihash();
	assert!(
		!encoded
			.windows(content.len())
			.any(|window| window == content),
		"the content hash is encrypted"
	);

	receive_blob_keys(&mut laptop, &phone, &keys);
	assert_eq!(opened(&laptop, &blob.content, &keys), expected);

	// A wrapped key moved to another sealed hash does not open, and is dropped.
	let elsewhere = Hash::of(b"another sealed blob");
	laptop
		.log
		.receive_blob_key(elsewhere, wrapped[0].clone(), &keys)
		.expect("takes the key");
	assert_eq!(laptop.log.wrapped_blob_keys_of(&elsewhere).infallible(), []);

	// A device that does not have the space key yet keeps the wrapped key, and opens it
	// once it has the key.
	let old_blob = {
		let first_key_only = SpaceKeys::new(0, keys.get(0).expect("the first key").clone());
		add_blob(&mut phone, &first_key_only, &mut rng, b"an old photo")
	};
	receive_blob_keys(&mut newcomer, &phone, &newest_keys);
	assert_eq!(opened(&newcomer, &blob.content, &keys).len(), 1);
	assert_eq!(opened(&newcomer, &old_blob.content, &keys).len(), 0);
	assert_eq!(
		newcomer
			.log
			.wrapped_blob_keys_of(&old_blob.sealed)
			.infallible()
			.len(),
		1
	);
	newcomer.log.open_blob_keys(&keys).expect("opens");
	assert_eq!(
		opened(&newcomer, &old_blob.content, &keys),
		vec![(old_blob.sealed, *old_blob.key.expose_bytes())]
	);
}

#[test]
fn wrapped_keys_that_cannot_be_checked_never_crowd_out_a_good_one() {
	let Space {
		mut rng,
		id,
		keys,
		newest_keys,
		mut phone,
		mut newcomer,
		..
	} = space("crowding");
	let blob = add_blob(&mut phone, &keys, &mut rng, b"a photo");
	// Wrapped keys for the same sealed hash under the space's first key, which the
	// newcomer does not have, so it cannot tell that they are junk.
	let first_key_only = SpaceKeys::new(0, keys.get(0).expect("the first key").clone());
	for content in [b"one", b"two", b"six", b"ten"] {
		let mut other = Device::new(&mut rng, id);
		let key = rng.key();
		other
			.log
			.add_blob_key(
				Hash::of(content),
				blob.sealed,
				key,
				&first_key_only,
				&mut rng,
			)
			.expect("adds the key");
		let junk = other.log.wrapped_blob_keys_of(&blob.sealed).infallible()[0].clone();
		assert_eq!(junk.epoch(), 0);
		newcomer
			.log
			.receive_blob_key(blob.sealed, junk, &newest_keys)
			.expect("takes the key");
	}
	assert_eq!(
		newcomer
			.log
			.wrapped_blob_keys_of(&blob.sealed)
			.infallible()
			.len(),
		4
	);
	assert_eq!(opened(&newcomer, &blob.content, &keys).len(), 0);

	receive_blob_keys(&mut newcomer, &phone, &newest_keys);
	assert_eq!(
		opened(&newcomer, &blob.content, &keys),
		vec![(blob.sealed, *blob.key.expose_bytes())]
	);
	let kept = newcomer.log.wrapped_blob_keys_of(&blob.sealed).infallible();
	assert_eq!(kept.len(), 4);
	assert!(kept.contains(&phone.log.wrapped_blob_keys_of(&blob.sealed).infallible()[0]));

	// Nor do they take its place once it can open them, though they came first.
	newcomer.log.open_blob_keys(&keys).expect("opens");
	assert_eq!(
		opened(&newcomer, &blob.content, &keys),
		vec![(blob.sealed, *blob.key.expose_bytes())]
	);
	assert_eq!(opened(&newcomer, &Hash::of(b"one"), &keys), []);
}

#[test]
fn several_keys_for_one_content_are_kept() {
	let Space {
		mut rng,
		keys,
		mut phone,
		mut laptop,
		..
	} = space("several");
	// The same photo, imported on two devices before they synced.
	let on_phone = add_blob(&mut phone, &keys, &mut rng, b"a photo");
	let on_laptop = add_blob(&mut laptop, &keys, &mut rng, b"a photo");
	receive_blob_keys(&mut laptop, &phone, &keys);
	let sealed: BTreeSet<Hash> = laptop
		.log
		.blob_keys(&on_phone.content, &keys)
		.infallible()
		.into_iter()
		.map(|(sealed, _)| sealed)
		.collect();
	assert_eq!(sealed, BTreeSet::from([on_phone.sealed, on_laptop.sealed]));
}

#[test]
fn purging_a_blob_destroys_its_keys_everywhere() {
	let Space {
		mut rng,
		keys,
		mut phone,
		mut laptop,
		mut newcomer,
		..
	} = space("purge");
	let photo = add_blob(&mut phone, &keys, &mut rng, b"a photo");
	let copy = add_blob(&mut laptop, &keys, &mut rng, b"a photo");
	let other = add_blob(&mut phone, &keys, &mut rng, b"another photo");
	receive_blob_keys(&mut phone, &laptop, &keys);
	receive_blob_keys(&mut laptop, &phone, &keys);
	let photo_wrapped = phone.log.wrapped_blob_keys_of(&photo.sealed).infallible();

	assert!(matches!(
		phone
			.log
			.purge_blob(&phone.key, &keys, &Hash::of(b"unknown"), start(), &mut rng),
		Err(LogError::UnknownBlob)
	));
	let purge = phone
		.log
		.purge_blob(&phone.key, &keys, &photo.content, start(), &mut rng)
		.expect("purges");
	assert_eq!(
		purge.change.purges().blobs,
		BTreeSet::from([photo.sealed, copy.sealed]),
		"every key of the content"
	);
	let payload = phone
		.log
		.payload(purge.id(), &keys)
		.expect("opens")
		.expect("accepted");
	nibkeep_testkit::assert_empty!(payload.operations);

	laptop
		.log
		.receive(purge.clone(), &keys, start())
		.expect("accepts the purge");
	for device in [&phone, &laptop] {
		assert_eq!(opened(device, &photo.content, &keys).len(), 0);
		for sealed in [photo.sealed, copy.sealed] {
			assert!(device.log.is_blob_purged(&sealed).infallible());
			assert_eq!(device.log.wrapped_blob_keys_of(&sealed).infallible(), []);
		}
		assert_eq!(opened(device, &other.content, &keys).len(), 1);
		assert!(!device.log.is_blob_purged(&other.sealed).infallible());
	}

	// A device that gets the purge before the key ignores the key.
	newcomer
		.log
		.receive(purge, &keys, start())
		.expect("accepts the purge");
	for wrapped in photo_wrapped {
		newcomer
			.log
			.receive_blob_key(photo.sealed, wrapped, &keys)
			.expect("takes the key");
	}
	receive_blob_keys(&mut newcomer, &laptop, &keys);
	assert_eq!(opened(&newcomer, &photo.content, &keys).len(), 0);
	assert_eq!(
		newcomer
			.log
			.wrapped_blob_keys_of(&photo.sealed)
			.infallible(),
		[]
	);
	assert_eq!(opened(&newcomer, &other.content, &keys).len(), 1);

	// Content that was purged can be added again, with a new key.
	let again = add_blob(&mut phone, &keys, &mut rng, b"a photo");
	assert_eq!(
		opened(&phone, &photo.content, &keys),
		vec![(again.sealed, *again.key.expose_bytes())]
	);
}

#[test]
fn a_value_and_its_content_are_purged_by_one_change() {
	let Space {
		mut rng,
		keys,
		mut phone,
		mut laptop,
		..
	} = space("purge with a value");
	let photo = add_blob(&mut phone, &keys, &mut rng, b"a photo");
	let file = rng.entity_id();
	let content = common::add(
		&mut rng,
		file,
		"std.content",
		nibkeep_model::Value::content(photo.content),
	);
	let statement = match &content {
		nibkeep_model::Operation::Assert { statement, .. } => statement.id,
		_ => unreachable!("an assertion"),
	};
	let added = phone.commit(&keys, vec![content], start(), &mut rng);
	receive_blob_keys(&mut laptop, &phone, &keys);
	laptop.receive_from(&phone, &keys, start());

	let purge = phone
		.log
		.purge_with_blobs(
			&phone.key,
			&keys,
			[statement],
			(&[photo.content, Hash::of(b"never sealed here")], false),
			start() + 1_000,
			&mut rng,
		)
		.expect("purges")
		.only();
	assert_eq!(purge.change.purges().changes, BTreeSet::from([added.id()]));
	assert_eq!(purge.change.purges().blobs, BTreeSet::from([photo.sealed]));
	laptop
		.log
		.receive(purge, &keys, start() + 1_000)
		.expect("accepts the purge");
	for device in [&phone, &laptop] {
		assert_eq!(device.log.state().statement(statement).infallible(), None);
		assert_eq!(opened(device, &photo.content, &keys).len(), 0);
		assert!(device.log.is_blob_purged(&photo.sealed).infallible());
	}
}

#[test]
fn purges_list_blobs_in_order() {
	let (first, second) = {
		let (a, b) = (Hash::of(b"one"), Hash::of(b"two"));
		(a.min(b), a.max(b))
	};
	let purges = Purges {
		blobs: BTreeSet::from([first, second]),
		..Purges::default()
	};
	let decoded: Purges = cbor::from_slice(&cbor::to_vec(&purges)).expect("decodes");
	assert_eq!(decoded, purges);

	let empty = Cbor::Array(Vec::new());
	let unordered = Cbor::Array(vec![
		empty.clone(),
		empty.clone(),
		Cbor::Array(vec![second.to_cbor(), first.to_cbor()]),
	]);
	assert!(cbor::from_slice::<Purges>(&cbor::encode(&unordered)).is_err());
	let two_items = Cbor::Array(vec![empty.clone(), empty]);
	assert!(cbor::from_slice::<Purges>(&cbor::encode(&two_items)).is_err());
}

#[test]
fn secret_blob_keys_open_only_with_the_secrets_key() {
	let Space {
		mut rng,
		keys,
		newest_keys,
		mut phone,
		mut laptop,
		mut newcomer,
		..
	} = space("secret");
	let secrets_key = rng.key();
	let secrets = with_secrets(&keys, &secrets_key);
	let scan = add_secret_blob(&mut phone, &secrets, &mut rng, b"a scan", None);
	let expected = vec![(scan.sealed, *scan.key.expose_bytes())];
	assert_eq!(opened(&phone, &scan.content, &keys), expected);
	assert!(phone.log.is_secret_blob(&scan.sealed));

	let wrapped = phone.log.wrapped_blob_keys_of(&scan.sealed).infallible();
	assert_eq!(wrapped.len(), 1);
	assert_eq!(
		wrapped[0].epoch(),
		1,
		"wrapped outside with the newest space key"
	);
	let encoded = cbor::to_vec(&wrapped[0]);
	let decoded: WrappedBlobKey = cbor::from_slice(&encoded).expect("decodes");
	assert_eq!(decoded, wrapped[0]);
	let content = scan.content.to_multihash();
	assert!(
		!encoded
			.windows(content.len())
			.any(|window| window == content),
		"the content hash is encrypted"
	);

	// The space key alone opens nothing: the laptop keeps the key, unchecked, and passes it
	// on.
	receive_blob_keys(&mut laptop, &phone, &keys);
	laptop.log.open_blob_keys(&keys).expect("opens");
	assert_eq!(opened(&laptop, &scan.content, &keys).len(), 0);
	assert_eq!(
		laptop.log.wrapped_blob_keys_of(&scan.sealed).infallible(),
		wrapped.as_slice()
	);
	receive_blob_keys(
		&mut newcomer,
		&laptop,
		&with_secrets(&newest_keys, &secrets_key),
	);
	assert_eq!(opened(&newcomer, &scan.content, &keys), expected);
	assert!(newcomer.log.is_secret_blob(&scan.sealed));

	// Unlocking the secrets opens it.
	laptop.log.unlock_secrets(&secrets).expect("unlocks");
	assert_eq!(opened(&laptop, &scan.content, &keys), expected);

	// The secrets key alone opens nothing either.
	let mut secrets_only = SpaceKeys::new(7, rng.key());
	secrets_only.insert_secrets(0, secrets_key);
	let mut stranger = Device::new(&mut rng, newcomer.log.space());
	receive_blob_keys(&mut stranger, &phone, &secrets_only);
	assert_eq!(opened(&stranger, &scan.content, &keys).len(), 0);
}

#[test]
fn a_secret_blob_key_needs_the_secrets() {
	let Space {
		mut rng,
		keys,
		mut phone,
		..
	} = space("locked");
	let sealed = Hash::of(b"a sealed scan");
	let added =
		phone
			.log
			.add_secret_blob_key(Hash::of(b"a scan"), sealed, rng.key(), &keys, &mut rng);
	assert!(matches!(added, Err(LogError::SecretsLocked)), "{added:?}");
	assert_eq!(phone.log.wrapped_blob_keys_of(&sealed).infallible(), []);
	assert!(!phone.log.is_secret_blob(&sealed));
}

#[test]
fn locking_the_secrets_forgets_the_secret_blob_keys_alone() {
	let Space {
		mut rng,
		keys,
		mut phone,
		..
	} = space("locking");
	let secrets = with_secrets(&keys, &rng.key());
	let scan = add_secret_blob(&mut phone, &secrets, &mut rng, b"a scan", None);
	let photo = add_blob(&mut phone, &secrets, &mut rng, b"a photo");
	assert!(!phone.log.is_secret_blob(&photo.sealed));
	// The same content in an ordinary field too has an ordinary key of its own.
	let plain_scan = add_blob(&mut phone, &secrets, &mut rng, b"a scan");
	assert_eq!(opened(&phone, &scan.content, &keys).len(), 2);

	phone.log.lock_secrets();
	assert_eq!(
		opened(&phone, &scan.content, &keys),
		vec![(plain_scan.sealed, *plain_scan.key.expose_bytes())]
	);
	assert!(!phone.log.is_secret_blob(&scan.sealed));
	assert_eq!(opened(&phone, &photo.content, &keys).len(), 1);
	assert_eq!(
		phone
			.log
			.wrapped_blob_keys_of(&scan.sealed)
			.infallible()
			.len(),
		1
	);

	phone.log.unlock_secrets(&secrets).expect("unlocks");
	assert_eq!(opened(&phone, &scan.content, &keys).len(), 2);
	assert!(phone.log.is_secret_blob(&scan.sealed));
}

#[test]
fn a_secret_blob_key_wrapped_with_another_secrets_key_is_dropped_once_it_can_be_checked() {
	let Space {
		mut rng,
		id,
		keys,
		mut phone,
		mut laptop,
		..
	} = space("forged");
	let secrets = with_secrets(&keys, &rng.key());
	let scan = add_secret_blob(&mut phone, &secrets, &mut rng, b"a scan", None);
	// An infected replica, which holds the space keys but not the secrets, wraps a key of its
	// own for the same sealed blob with a secrets key it made up, of the same number.
	let mut infected = Device::new(&mut rng, id);
	let made_up = with_secrets(&keys, &rng.key());
	add_secret_blob(
		&mut infected,
		&made_up,
		&mut rng,
		b"something else",
		Some(scan.sealed),
	);
	let forged = infected.log.wrapped_blob_keys_of(&scan.sealed).infallible()[0].clone();

	// Without the secrets, the laptop cannot tell them apart, and keeps both.
	receive_blob_keys(&mut laptop, &infected, &keys);
	receive_blob_keys(&mut laptop, &phone, &keys);
	assert_eq!(
		laptop
			.log
			.wrapped_blob_keys_of(&scan.sealed)
			.infallible()
			.len(),
		2
	);
	// With them, it opens the good one, and drops the other.
	laptop.log.unlock_secrets(&secrets).expect("unlocks");
	assert_eq!(
		opened(&laptop, &scan.content, &keys),
		vec![(scan.sealed, *scan.key.expose_bytes())]
	);
	assert_eq!(
		laptop.log.wrapped_blob_keys_of(&scan.sealed).infallible(),
		phone.log.wrapped_blob_keys_of(&scan.sealed).infallible()
	);
	assert_eq!(
		opened(&laptop, &Hash::of(b"something else"), &keys).len(),
		0
	);

	// A device whose secrets are unlocked drops it as it arrives.
	phone
		.log
		.receive_blob_key(scan.sealed, forged, &secrets)
		.expect("takes the key");
	assert_eq!(
		phone
			.log
			.wrapped_blob_keys_of(&scan.sealed)
			.infallible()
			.len(),
		1
	);
}

#[test]
fn forged_secret_blob_keys_never_crowd_out_a_good_one_where_the_secrets_are_unlocked() {
	let Space {
		mut rng,
		id,
		keys,
		mut phone,
		mut laptop,
		..
	} = space("secret crowding");
	let secrets = with_secrets(&keys, &rng.key());
	let scan = add_secret_blob(&mut phone, &secrets, &mut rng, b"a scan", None);
	for content in [b"one", b"two", b"six", b"ten"] {
		let mut infected = Device::new(&mut rng, id);
		let made_up = with_secrets(&keys, &rng.key());
		add_secret_blob(
			&mut infected,
			&made_up,
			&mut rng,
			content,
			Some(scan.sealed),
		);
		receive_blob_keys(&mut laptop, &infected, &secrets);
	}
	assert_eq!(
		laptop.log.wrapped_blob_keys_of(&scan.sealed).infallible(),
		[]
	);
	receive_blob_keys(&mut laptop, &phone, &secrets);
	assert_eq!(
		opened(&laptop, &scan.content, &keys),
		vec![(scan.sealed, *scan.key.expose_bytes())]
	);
}

#[test]
fn purging_secret_content_destroys_its_keys_where_the_secrets_are_locked() {
	let Space {
		mut rng,
		keys,
		mut phone,
		mut laptop,
		..
	} = space("secret purge");
	let secrets = with_secrets(&keys, &rng.key());
	let scan = add_secret_blob(&mut phone, &secrets, &mut rng, b"a scan", None);
	receive_blob_keys(&mut laptop, &phone, &keys);
	assert_eq!(
		laptop
			.log
			.wrapped_blob_keys_of(&scan.sealed)
			.infallible()
			.len(),
		1
	);

	let purge = phone
		.log
		.purge_blob(&phone.key, &secrets, &scan.content, start(), &mut rng)
		.expect("purges");
	assert_eq!(purge.change.purges().blobs, BTreeSet::from([scan.sealed]));
	laptop
		.log
		.receive(purge, &keys, start())
		.expect("accepts the purge");
	for device in [&phone, &laptop] {
		assert!(device.log.is_blob_purged(&scan.sealed).infallible());
		assert_eq!(
			device.log.wrapped_blob_keys_of(&scan.sealed).infallible(),
			[]
		);
		assert_eq!(opened(device, &scan.content, &keys).len(), 0);
	}
	laptop.log.unlock_secrets(&secrets).expect("unlocks");
	assert_eq!(opened(&laptop, &scan.content, &keys).len(), 0);
}

#[test]
fn forged_ordinary_keys_never_replace_a_secret_blob_key_where_the_secrets_are_locked() {
	let Space {
		mut rng,
		id,
		keys,
		mut phone,
		mut laptop,
		..
	} = space("forged ordinary keys");
	let secrets = with_secrets(&keys, &rng.key());
	let scan = add_secret_blob(&mut phone, &secrets, &mut rng, b"a scan", None);
	// The laptop, its secrets locked, holds the good key, which waits for them.
	receive_blob_keys(&mut laptop, &phone, &keys);
	let good = phone.log.wrapped_blob_keys_of(&scan.sealed).infallible()[0].clone();
	// An infected replica wraps keys of its own for the same sealed blob as ordinary blob
	// keys, which open with the space key alone.
	for content in [b"one", b"two", b"six", b"ten"] {
		let mut infected = Device::new(&mut rng, id);
		let key = rng.key();
		infected
			.log
			.add_blob_key(Hash::of(content), scan.sealed, key, &keys, &mut rng)
			.expect("adds the key");
		receive_blob_keys(&mut laptop, &infected, &keys);
	}
	assert!(
		laptop
			.log
			.wrapped_blob_keys_of(&scan.sealed)
			.infallible()
			.contains(&good),
		"the good key stays"
	);
	laptop.log.unlock_secrets(&secrets).expect("unlocks");
	assert_eq!(
		opened(&laptop, &scan.content, &keys),
		vec![(scan.sealed, *scan.key.expose_bytes())]
	);
	assert!(laptop.log.is_secret_blob(&scan.sealed));
}

#[test]
fn a_secret_blob_key_opens_beside_a_forged_ordinary_one_until_the_blob_was_read() {
	let Space {
		mut rng,
		id,
		keys,
		mut phone,
		mut laptop,
		..
	} = space("forged ordinary key first");
	let secrets = with_secrets(&keys, &rng.key());
	let scan = add_secret_blob(&mut phone, &secrets, &mut rng, b"a scan", None);
	// A forged ordinary key arrives first, while the laptop's secrets are locked, and opens.
	let mut infected = Device::new(&mut rng, id);
	let forged = rng.key();
	infected
		.log
		.add_blob_key(Hash::of(b"other"), scan.sealed, forged, &keys, &mut rng)
		.expect("adds the key");
	receive_blob_keys(&mut laptop, &infected, &keys);
	receive_blob_keys(&mut laptop, &phone, &keys);
	assert_eq!(opened(&laptop, &Hash::of(b"other"), &keys).len(), 1);
	assert_eq!(opened(&laptop, &scan.content, &keys).len(), 0);

	// Unlocked, the secret blob key opens beside it, and makes the blob a secret one. So it does
	// where the secrets are unlocked as the forged key arrives.
	laptop.log.unlock_secrets(&secrets).expect("unlocks");
	let mut desk = Device::new(&mut rng, id);
	receive_blob_keys(&mut desk, &phone, &secrets);
	receive_blob_keys(&mut desk, &infected, &secrets);
	for device in [&mut laptop, &mut desk] {
		assert_eq!(
			opened(device, &scan.content, &keys),
			vec![(scan.sealed, *scan.key.expose_bytes())]
		);
		assert!(device.log.is_secret_blob(&scan.sealed));
		assert_eq!(opened(device, &Hash::of(b"other"), &keys).len(), 1);

		// Once the blob was read whole with it, the forged key goes.
		let dropped = (device.log)
			.prove_blob_key(&scan.sealed, (&scan.content, &scan.key), &secrets)
			.expect("drops the forged key");
		assert_eq!(
			dropped,
			infected.log.wrapped_blob_keys_of(&scan.sealed).infallible()
		);
		assert_eq!(opened(device, &Hash::of(b"other"), &keys).len(), 0);
		assert_eq!(
			device.log.wrapped_blob_keys_of(&scan.sealed).infallible(),
			phone.log.wrapped_blob_keys_of(&scan.sealed).infallible()
		);
	}
}

#[test]
fn purging_content_purges_the_copies_of_its_own_kind() {
	let Space {
		mut rng,
		keys,
		mut phone,
		..
	} = space("purge by kind");
	let secrets = with_secrets(&keys, &rng.key());
	let scan = add_secret_blob(&mut phone, &secrets, &mut rng, b"a scan", None);
	let plain = add_blob(&mut phone, &secrets, &mut rng, b"a scan");
	// Purging the ordinary copy, with the secrets unlocked or not, leaves the secret one.
	let ordinary = phone
		.log
		.purge_with_blobs(
			&phone.key,
			&secrets,
			[],
			(&[plain.content], false),
			start(),
			&mut rng,
		)
		.expect("purges")
		.only();
	assert_eq!(
		ordinary.change.purges().blobs,
		BTreeSet::from([plain.sealed])
	);
	assert_eq!(
		opened(&phone, &scan.content, &keys),
		vec![(scan.sealed, *scan.key.expose_bytes())]
	);
	let secret = phone
		.log
		.purge_with_blobs(
			&phone.key,
			&secrets,
			[],
			(&[scan.content], true),
			start() + 1_000,
			&mut rng,
		)
		.expect("purges")
		.only();
	assert_eq!(secret.change.purges().blobs, BTreeSet::from([scan.sealed]));
	assert_eq!(opened(&phone, &scan.content, &keys).len(), 0);
}

#[test]
fn claimed_blobs_are_those_that_any_key_calls_the_content() {
	let Space {
		mut rng,
		keys,
		mut phone,
		mut laptop,
		mut newcomer,
		..
	} = space("claimed blobs");
	let photo = add_blob(&mut phone, &keys, &mut rng, b"a photo");
	let document = add_blob(&mut phone, &keys, &mut rng, b"a document");
	let other = add_blob(&mut phone, &keys, &mut rng, b"another");
	// An infected device calls the document the photo.
	newcomer
		.log
		.add_blob_key(photo.content, document.sealed, rng.key(), &keys, &mut rng)
		.expect("adds the key");
	// Whichever key came first, and so is the one opened, the document is claimed to be both.
	receive_blob_keys(&mut phone, &newcomer, &keys);
	receive_blob_keys(&mut laptop, &newcomer, &keys);
	let own = phone
		.log
		.wrapped_blob_keys_of(&document.sealed)
		.infallible();
	for wrapped in own {
		laptop
			.log
			.receive_blob_key(document.sealed, wrapped, &keys)
			.expect("takes the key");
	}
	let of_photo = |device: &Device| {
		device
			.log
			.claimed_blobs(&[photo.content], false, &keys)
			.infallible()
	};
	assert_eq!(
		of_photo(&phone),
		BTreeMap::from([(photo.sealed, false), (document.sealed, true)])
	);
	assert_eq!(of_photo(&laptop), BTreeMap::from([(document.sealed, true)]));
	assert_eq!(
		laptop
			.log
			.claimed_blobs(&[document.content], false, &keys)
			.infallible(),
		BTreeMap::from([(document.sealed, true)])
	);
	assert_eq!(
		phone
			.log
			.claimed_blobs(&[other.content], false, &keys)
			.infallible(),
		BTreeMap::from([(other.sealed, false)])
	);

	// Only keys of the kind asked for count, and a secret one that waits for the secrets may
	// say anything.
	nibkeep_testkit::assert_empty!(
		phone
			.log
			.claimed_blobs(&[photo.content], true, &keys)
			.infallible()
	);
	let secrets = with_secrets(&keys, &rng.key());
	add_secret_blob(
		&mut newcomer,
		&secrets,
		&mut rng,
		b"a scan",
		Some(other.sealed),
	);
	receive_blob_keys(&mut phone, &newcomer, &keys);
	assert_eq!(
		phone
			.log
			.claimed_blobs(&[other.content], false, &keys)
			.infallible(),
		BTreeMap::from([(other.sealed, true)])
	);
}

#[test]
fn ordinary_keys_forged_for_a_blob_do_not_keep_out_its_secret_one() {
	let Space {
		mut rng,
		id,
		keys,
		mut phone,
		mut laptop,
		..
	} = space("forged keys first");
	let secrets = with_secrets(&keys, &rng.key());
	let scan = add_secret_blob(&mut phone, &secrets, &mut rng, b"a scan", None);
	let forge = |rng: &mut TestRng, content: &[u8]| {
		let mut infected = Device::new(rng, id);
		let key = rng.key();
		infected
			.log
			.add_blob_key(Hash::of(content), scan.sealed, key, &keys, rng)
			.expect("adds the key");
		infected
	};
	// Ordinary keys forged for the blob fill the places for them, the laptop's secrets locked:
	// the good key, which arrives then, has a place of its own.
	for content in [&b"one"[..], b"two", b"six", b"ten", b"nine"] {
		let infected = forge(&mut rng, content);
		receive_blob_keys(&mut laptop, &infected, &keys);
	}
	receive_blob_keys(&mut laptop, &phone, &keys);
	let kept = laptop.log.wrapped_blob_keys_of(&scan.sealed).infallible();
	assert_eq!(kept.len(), 5);
	laptop.log.unlock_secrets(&secrets).expect("unlocks");
	assert_eq!(
		opened(&laptop, &scan.content, &keys),
		vec![(scan.sealed, *scan.key.expose_bytes())]
	);
}

#[test]
fn a_secret_blob_key_of_a_space_key_received_later_opens_beside_a_forged_one() {
	let Space {
		mut rng,
		id,
		keys,
		newest_keys,
		mut phone,
		mut newcomer,
		..
	} = space("secret key of an older space key");
	let secrets_key = rng.key();
	// The good key is wrapped with the space's first key, which the newcomer lacks.
	let first_key_only = SpaceKeys::new(0, keys.get(0).expect("the first key").clone());
	let scan = add_secret_blob(
		&mut phone,
		&with_secrets(&first_key_only, &secrets_key),
		&mut rng,
		b"a scan",
		None,
	);
	let mut infected = Device::new(&mut rng, id);
	let forged = rng.key();
	infected
		.log
		.add_blob_key(
			Hash::of(b"other"),
			scan.sealed,
			forged,
			&newest_keys,
			&mut rng,
		)
		.expect("adds the key");
	let newest = with_secrets(&newest_keys, &secrets_key);
	receive_blob_keys(&mut newcomer, &infected, &newest);
	receive_blob_keys(&mut newcomer, &phone, &newest);
	assert_eq!(opened(&newcomer, &Hash::of(b"other"), &keys).len(), 1);
	// Once the older space key arrives, the good key opens.
	newcomer
		.log
		.open_blob_keys(&with_secrets(&keys, &secrets_key))
		.expect("opens");
	assert_eq!(
		opened(&newcomer, &scan.content, &keys),
		vec![(scan.sealed, *scan.key.expose_bytes())]
	);
	assert!(newcomer.log.is_secret_blob(&scan.sealed));
}

#[test]
fn a_key_of_new_text_names_its_version_and_is_never_taken_for_a_contents() {
	let Space {
		mut rng,
		id,
		keys,
		newest_keys,
		mut phone,
		mut laptop,
		mut newcomer,
	} = space("texts");
	let first_key_only = SpaceKeys::new(0, keys.get(0).expect("the first key").clone());
	let (text, version) = (Hash::of(b"a new page"), Hash::of(b"a file with a new page"));
	let (sealed, key) = (Hash::of(b"the sealed text"), rng.key());
	phone
		.log
		.add_text_key(
			(text, version),
			sealed,
			key.clone(),
			&first_key_only,
			&mut rng,
		)
		.expect("adds the key");
	// The envelope holds the text's hash, the key, and the version's hash.
	let wrapped = phone.log.wrapped_blob_keys_of(&sealed).infallible()[0].clone();
	let Cbor::Array(items) = wrapped.to_cbor() else {
		panic!("an array");
	};
	let envelope = nibkeep_crypto::Envelope::from_cbor(&items[1]).expect("an envelope");
	let space_key = first_key_only.get(0).expect("the first key");
	let held = envelope
		.open(
			&space_key.derive("nibkeep 2026-10 blob keys"),
			&cbor::encode(&Cbor::Array(vec![id.to_cbor(), sealed.to_cbor()])),
		)
		.expect("opens");
	let expected = Cbor::Array(vec![
		text.to_cbor(),
		Cbor::Bytes(key.expose_bytes().to_vec()),
		version.to_cbor(),
	]);
	assert_eq!(*held, cbor::encode(&expected));

	receive_blob_keys(&mut laptop, &phone, &keys);
	// One that lacks the space key keeps the key, and opens it later.
	receive_blob_keys(&mut newcomer, &phone, &newest_keys);
	assert_eq!(newcomer.log.texts(&newest_keys).infallible().len(), 0);
	newcomer.log.open_blob_keys(&keys).expect("opens");
	for device in [&phone, &laptop, &newcomer] {
		let log = &device.log;
		let known = log.opened_blob_key(&sealed, &keys).infallible();
		assert_eq!(known.expect("opens").version(), Some(version));
		for found in [log.texts(&keys), log.text_keys(&text, &keys)] {
			let held: Vec<_> = (found.infallible().into_iter())
				.map(|(sealed, text)| (sealed, text.version(), *text.key.expose_bytes()))
				.collect();
			assert_eq!(held, [(sealed, Some(version), *key.expose_bytes())]);
		}
		assert_eq!(
			opened(device, &text, &keys).len(),
			0,
			"it is no content's key"
		);
	}

	// The same bytes sealed as a content of their own are another blob, with a key apart.
	let blob = add_blob(&mut laptop, &keys, &mut rng, b"a new page");
	assert_eq!(blob.content, text);
	assert_eq!(
		opened(&laptop, &text, &keys),
		[(blob.sealed, *blob.key.expose_bytes())]
	);
	assert_eq!(laptop.log.text_keys(&text, &keys).infallible().len(), 1);
	let known = laptop.log.opened_blob_key(&blob.sealed, &keys);
	assert_eq!(known.infallible().expect("opens").version(), None);
	laptop
		.log
		.purge_blob(&laptop.key, &keys, &text, start(), &mut rng)
		.expect("purges the content");
	assert_eq!(opened(&laptop, &text, &keys), []);
	assert_eq!(
		laptop.log.text_keys(&text, &keys).infallible().len(),
		1,
		"the text stays"
	);
}

/// The wrapped key that an infected device makes of a sealed blob, whose key it can open as
/// any device of the space can: as `of` says, of a content, or of new text made for a version.
fn made_by_infected(
	(id, keys): (SpaceId, &SpaceKeys),
	(content, version): (Hash, Option<Hash>),
	(sealed, key): (Hash, &Key),
	rng: &mut TestRng,
) -> WrappedBlobKey {
	let mut infected = Device::new(rng, id);
	match version {
		Some(version) => {
			(infected.log).add_text_key((content, version), sealed, key.clone(), keys, rng)
		}
		None => (infected.log).add_blob_key(content, sealed, key.clone(), keys, rng),
	}
	.expect("wraps the key");
	infected.log.wrapped_blob_keys_of(&sealed).infallible()[0].clone()
}

#[test]
fn a_purge_leaves_a_document_that_a_key_calls_new_text_of_what_it_purges() {
	// Whichever of the document's two keys came first, both give its true content and key, so
	// that reading the blob shows nothing wrong.
	for forged_first in [true, false] {
		let Space {
			mut rng,
			id,
			keys,
			mut phone,
			mut laptop,
			..
		} = space(&format!("a document called text {forged_first}"));
		let note = add_blob(&mut phone, &keys, &mut rng, b"a note with a password");
		let will = add_blob(&mut laptop, &keys, &mut rng, b"a will");
		let states = |content: Hash, rng: &mut TestRng| {
			let content = Value::content_of(content, 10);
			let file = FieldName::from_static("std.content");
			Statement::new(rng.statement_id(), rng.entity_id(), file, content)
		};
		let (noted, willed) = (
			states(note.content, &mut rng),
			states(will.content, &mut rng),
		);
		for statement in [&noted, &willed] {
			let operations = vec![Operation::assert(statement.clone())];
			phone
				.log
				.commit(&phone.key, &keys, operations, start(), &mut rng)
				.expect("commits");
		}
		let forged = made_by_infected(
			(id, &keys),
			(will.content, Some(note.content)),
			(will.sealed, &will.key),
			&mut rng,
		);
		let own = laptop.log.wrapped_blob_keys_of(&will.sealed).infallible()[0].clone();
		let mut both = [forged, own];
		if !forged_first {
			both.reverse();
		}
		for wrapped in both {
			phone
				.log
				.receive_blob_key(will.sealed, wrapped, &keys)
				.expect("takes the key");
		}
		let read = opened(&phone, &will.content, &keys);
		assert_eq!(read, [(will.sealed, *will.key.expose_bytes())], "it reads");
		let purge = phone
			.log
			.purge_with_blobs(
				&phone.key,
				&keys,
				[noted.id],
				(&[note.content], false),
				start(),
				&mut rng,
			)
			.expect("purges the note")
			.only();
		assert_eq!(purge.change.purges().blobs, [note.sealed].into());
		assert_eq!(opened(&phone, &will.content, &keys), read);
	}
}

#[test]
fn a_purge_takes_new_text_that_a_key_calls_a_content() {
	for forged_first in [true, false] {
		let Space {
			mut rng,
			id,
			keys,
			mut phone,
			mut laptop,
			..
		} = space(&format!("text called a content {forged_first}"));
		let note = add_blob(&mut phone, &keys, &mut rng, b"a note with a password");
		let (text, sealed, key) = (
			Hash::of(b"a password"),
			Hash::of(b"the sealed text"),
			rng.key(),
		);
		laptop
			.log
			.add_text_key((text, note.content), sealed, key.clone(), &keys, &mut rng)
			.expect("adds the key");
		let forged = made_by_infected((id, &keys), (text, None), (sealed, &key), &mut rng);
		let own = laptop.log.wrapped_blob_keys_of(&sealed).infallible()[0].clone();
		let mut both = [forged, own];
		if !forged_first {
			both.reverse();
		}
		for wrapped in both {
			phone
				.log
				.receive_blob_key(sealed, wrapped, &keys)
				.expect("takes the key");
		}
		let purge = phone
			.log
			.purge_blob(&phone.key, &keys, &note.content, start(), &mut rng)
			.expect("purges the note");
		assert_eq!(purge.change.purges().blobs, [note.sealed, sealed].into());
		assert_eq!(phone.log.wrapped_blob_keys_of(&sealed).infallible(), []);
	}
}

#[test]
fn a_check_opens_every_blob_key_and_drops_what_does_not_open() {
	let Space {
		mut phone,
		mut newcomer,
		keys,
		newest_keys,
		mut rng,
		..
	} = space("check of blob keys");
	let older = SpaceKeys::new(0, keys.get(0).expect("the first key").clone());
	let blobs = [&b"one"[..], b"two", b"three"]
		.map(|content| add_blob(&mut phone, &older, &mut rng, content));
	let wrapped =
		|blob: &Blob| phone.log.wrapped_blob_keys_of(&blob.sealed).infallible()[0].clone();
	// Keys of the older space key, which the newcomer lacks, wait: of the last two blobs, each
	// has the key of the first, and one has its own too.
	let kept = [
		(&blobs[1], &blobs[0]),
		(&blobs[1], &blobs[1]),
		(&blobs[2], &blobs[0]),
	];
	for (blob, of) in kept {
		newcomer
			.log
			.receive_blob_key(blob.sealed, wrapped(of), &newest_keys)
			.expect("keeps it for later");
	}
	let check = |device: &Device, keys: &SpaceKeys| device.log.check_blob_keys(keys).infallible();
	assert_eq!(check(&newcomer, &newest_keys), []);
	let mut wrong = [blobs[1].sealed, blobs[2].sealed];
	wrong.sort();
	assert_eq!(check(&newcomer, &keys), wrong);
	(newcomer.log.mend_blob_keys(&wrong, &keys)).expect("mends");
	assert_eq!(check(&newcomer, &keys), []);
	assert_eq!(newcomer.log.keyed_blobs().infallible(), [blobs[1].sealed]);
	assert_eq!(opened(&newcomer, &blobs[1].content, &keys).len(), 1);
}

/// Receives keys that an infected replica, which holds the secrets, forges as secret ones for
/// a sealed blob: one for each of these contents.
fn receive_forged_secret_keys(
	device: &mut Device,
	(id, secrets): (SpaceId, &SpaceKeys),
	sealed: Hash,
	contents: &[&[u8]],
	rng: &mut TestRng,
) {
	for content in contents {
		let mut infected = Device::new(rng, id);
		add_secret_blob(&mut infected, secrets, rng, content, Some(sealed));
		receive_blob_keys(device, &infected, secrets);
	}
}

#[test]
fn a_key_forged_as_a_secret_one_does_not_take_the_place_of_a_blobs_own() {
	let Space {
		mut rng,
		id,
		keys,
		mut phone,
		mut laptop,
		..
	} = space("forged secret key");
	let secrets = with_secrets(&keys, &rng.key());
	let photo = add_blob(&mut laptop, &keys, &mut rng, b"a photo");
	let own = vec![(photo.sealed, *photo.key.expose_bytes())];
	let forged: [&[u8]; 6] = [b"a photo", b"one", b"two", b"six", b"ten", b"nine"];
	receive_forged_secret_keys(&mut laptop, (id, &secrets), photo.sealed, &forged, &mut rng);
	assert!(opened(&laptop, &photo.content, &keys).contains(&own[0]));
	let ordinary = |device: &Device| {
		(device.log.ordinary_blob_keys(&photo.content, &keys))
			.infallible()
			.into_iter()
			.map(|(sealed, key)| (sealed, *key.key.expose_bytes()))
			.collect::<Vec<_>>()
	};
	assert_eq!(ordinary(&laptop), own);

	// Nor do they keep it out where they come first, also while the secrets are locked.
	receive_forged_secret_keys(&mut phone, (id, &secrets), photo.sealed, &forged, &mut rng);
	receive_blob_keys(&mut phone, &laptop, &secrets);
	assert_eq!(ordinary(&phone), own);
	phone.log.lock_secrets();
	assert_eq!(ordinary(&phone), own);
	phone.log.unlock_secrets(&secrets).expect("unlocks");
	assert_eq!(ordinary(&phone), own);
}

#[test]
fn what_a_blob_holds_is_told_only_where_all_its_keys_say_the_same() {
	let Space {
		mut rng,
		id,
		keys,
		newest_keys,
		mut phone,
		mut laptop,
		mut newcomer,
	} = space("keys that agree");
	let secrets = with_secrets(&keys, &rng.key());
	let [note, other, version] = [
		add_blob(&mut phone, &keys, &mut rng, b"a note"),
		add_blob(&mut laptop, &keys, &mut rng, b"a packed page"),
		add_blob(&mut laptop, &keys, &mut rng, b"a version"),
	];
	let said = |device: &Device, blob: &Blob, keys: &SpaceKeys| {
		device.log.said_of_blob(&blob.sealed, keys).infallible()
	};
	let is_of = |said: &SaidOfBlob, blob: &Blob| matches!(said, SaidOfBlob::One(key) if key.is(&blob.content, &blob.key));
	assert!(is_of(&said(&phone, &note, &keys), &note));
	assert!(matches!(said(&phone, &other, &keys), SaidOfBlob::Untold));

	// One that names another content, or another key: reading the blob tells.
	let forge = |of: (Hash, Option<Hash>), key: &Key, rng: &mut TestRng| {
		made_by_infected((id, &keys), of, (note.sealed, key), rng)
	};
	for (content, key) in [
		(other.content, &note.key),
		(note.content, &other.key),
		(other.content, &other.key),
	] {
		let forged = forge((content, None), key, &mut rng);
		let own = phone.log.wrapped_blob_keys_of(&note.sealed).infallible();
		(phone.log.receive_blob_key(note.sealed, forged, &keys)).expect("takes the key");
		assert!(matches!(said(&phone, &note, &keys), SaidOfBlob::Several(_)));
		let right = (&note.content, &note.key);
		let dropped = phone.log.prove_blob_key(&note.sealed, right, &keys);
		assert_eq!(dropped.expect("drops it").len(), 1);
		let left = phone.log.wrapped_blob_keys_of(&note.sealed).infallible();
		assert_eq!(left, own);
		assert!(is_of(&said(&phone, &note, &keys), &note));
	}

	// One that calls it new text of a version, which reading does not tell.
	let as_text = forge((note.content, Some(version.content)), &note.key, &mut rng);
	receive_blob_keys(&mut laptop, &phone, &keys);
	(laptop.log.receive_blob_key(note.sealed, as_text, &keys)).expect("takes the key");
	assert!(matches!(said(&laptop, &note, &keys), SaidOfBlob::Untold));

	// One that this replica cannot open: a secret one that waits for the secrets, or one with
	// a space key that it lacks.
	let mut infected = Device::new(&mut rng, id);
	add_secret_blob(
		&mut infected,
		&secrets,
		&mut rng,
		b"a packed page",
		Some(note.sealed),
	);
	let secret = infected.log.wrapped_blob_keys_of(&note.sealed).infallible();
	let mut other_phone = Device::new(&mut rng, id);
	receive_blob_keys(&mut other_phone, &phone, &keys);
	(other_phone
		.log
		.receive_blob_key(note.sealed, secret[0].clone(), &keys))
	.expect("takes it");
	assert!(matches!(
		said(&other_phone, &note, &keys),
		SaidOfBlob::Untold
	));
	let recent = add_blob(&mut newcomer, &newest_keys, &mut rng, b"a recent note");
	assert!(is_of(&said(&newcomer, &recent, &newest_keys), &recent));
	let first_key_only = SpaceKeys::new(0, keys.get(0).expect("the first key").clone());
	let old = made_by_infected(
		(id, &first_key_only),
		(other.content, None),
		(recent.sealed, &recent.key),
		&mut rng,
	);
	(newcomer
		.log
		.receive_blob_key(recent.sealed, old, &newest_keys))
	.expect("keeps it");
	assert!(matches!(
		said(&newcomer, &recent, &newest_keys),
		SaidOfBlob::Untold
	));

	// As many as it keeps, which may have left the blob's own no room.
	for added in 1..=4 {
		assert_eq!(is_of(&said(&phone, &note, &keys), &note), added < 4);
		let again = forge((note.content, None), &note.key, &mut rng);
		(phone.log.receive_blob_key(note.sealed, again, &keys)).expect("takes the key");
	}
	assert!(matches!(said(&phone, &note, &keys), SaidOfBlob::Untold));
}

#[test]
fn a_blob_with_a_secret_key_that_waits_is_taken_for_no_ordinary_content() {
	let Space {
		mut rng,
		id,
		keys,
		mut phone,
		mut laptop,
		..
	} = space("a secret key that waits");
	let secrets = with_secrets(&keys, &rng.key());
	let page = add_blob(&mut laptop, &keys, &mut rng, b"a packed page");
	let deed = add_secret_blob(&mut phone, &secrets, &mut rng, b"a deed", None);
	let forged = made_by_infected(
		(id, &keys),
		(page.content, None),
		(deed.sealed, &rng.key()),
		&mut rng,
	);
	receive_blob_keys(&mut phone, &laptop, &secrets);
	(phone.log.receive_blob_key(deed.sealed, forged, &secrets)).expect("takes the key");
	let of = |device: &Device, keys: &SpaceKeys| {
		let known = device.log.opened_blob_key(&deed.sealed, keys).infallible();
		known.map(|key| (key.content, key.is_secret()))
	};
	assert_eq!(of(&phone, &secrets), Some((deed.content, true)));
	phone.log.lock_secrets();
	for keys in [&keys, &secrets] {
		assert_eq!(of(&phone, keys), None);
		assert_eq!(phone.log.content_of_sealed(&deed.sealed, keys), Ok(None));
		// Nor is it a second copy of that content.
		let twice = phone.log.contents_sealed_twice(keys).infallible();
		assert_eq!(twice, BTreeMap::new());
	}
}

#[test]
fn no_key_hides_new_text_by_calling_its_blob_a_content() {
	let Space {
		mut rng,
		id,
		keys,
		mut phone,
		mut laptop,
		..
	} = space("hidden text");
	let page = add_blob(&mut laptop, &keys, &mut rng, b"a packed page");
	let (text, version) = (Hash::of(b"a new line"), Hash::of(b"a page with a new line"));
	let (sealed, key) = (Hash::of(b"the sealed line"), rng.key());
	(phone.log)
		.add_text_key((text, version), sealed, key.clone(), &keys, &mut rng)
		.expect("adds the key");
	let forged = made_by_infected((id, &keys), (page.content, None), (sealed, &key), &mut rng);
	(phone.log.receive_blob_key(sealed, forged, &keys)).expect("takes the key");
	for found in [
		phone.log.text_keys(&text, &keys),
		phone.log.texts_of(&version, &keys),
	] {
		let found: Vec<_> = (found.infallible().into_iter())
			.map(|(sealed, key)| (sealed, key.content, key.version()))
			.collect();
		assert_eq!(found, [(sealed, text, Some(version))]);
	}
}

#[test]
fn new_text_that_a_key_calls_a_content_too_is_no_second_copy_of_it() {
	let Space {
		mut rng,
		id,
		keys,
		mut phone,
		mut laptop,
		..
	} = space("text called a content");
	let line = add_blob(&mut laptop, &keys, &mut rng, b"a new line");
	let version = Hash::of(b"a page with a new line");
	let (sealed, key) = (Hash::of(b"the sealed line"), rng.key());
	let of = (line.content, version);
	(phone
		.log
		.add_text_key(of, sealed, key.clone(), &keys, &mut rng))
	.expect("adds the key");
	receive_blob_keys(&mut phone, &laptop, &keys);
	let forged = made_by_infected((id, &keys), (line.content, None), (sealed, &key), &mut rng);
	(phone.log.receive_blob_key(sealed, forged, &keys)).expect("takes the key");
	let twice = phone.log.contents_sealed_twice(&keys).infallible();
	assert_eq!(twice, BTreeMap::new());
}
