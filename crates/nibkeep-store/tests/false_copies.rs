//! A content reads from whatever gives it, beside sealed blobs that a key falsely says to hold
//! it: any device of a space can write such a key, or seal garbage under one
//! (`docs/spec/log.md`, section 6).

use nibkeep_base::Hash;
use nibkeep_store::StoredLog;
use nibkeep_testkit::{TestRng, noise};

use crate::blobs::{Device, forged_key, forged_secret_key, start};
use crate::packs::{hand_over, packs};
use crate::purges::{all_but, edited, read};
use crate::versions::File;

/// What an infected device sends to have a content read from what is not it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Sent {
	/// A key that opens nothing, for a sealed blob that the other device holds already.
	WrongKey,
	/// Garbage as long as the content, which its key opens.
	Garbage,
}

/// Has the space hold what an infected device says is `content`, checked at `at`, with a sealed
/// hash on the side of `than` that `before` says. Returns its sealed hash.
fn plant(
	device: &Device,
	stored: &mut StoredLog,
	(content, secret): (&[u8], bool),
	(than, before): (Hash, bool),
	at: u64,
	rng: &mut TestRng,
) -> Hash {
	let garbage = noise(&format!("garbage {at}"), content.len());
	let (key, sealed, bytes) = loop {
		let (key, mut bytes) = (rng.key(), Vec::new());
		let made = nibkeep_crypto::seal_blob(&key, &garbage[..], &mut bytes, rng).expect("seals");
		if (made.sealed < than) == before {
			break (key, made.sealed, bytes);
		}
	};
	let claim = (sealed, Hash::of(content));
	let (forged, keys) = if secret {
		(forged_secret_key(device, claim, key, rng), device.secrets())
	} else {
		(forged_key(device, claim, key, rng), device.keys.clone())
	};
	(stored.receive_blob_key(sealed, forged, &keys)).expect("keeps the key");
	let kept = stored.receive_sealed_blob(&keys, sealed, bytes.len() as u64, &bytes[..]);
	assert!(kept.expect("keeps the blob"));
	(stored.record_checks(vec![(sealed, at)], Vec::new(), Vec::new())).expect("records it");
	sealed
}

#[test]
fn a_photo_reads_beside_garbage_that_a_key_calls_it() {
	for secret in [false, true] {
		let mut device = Device::new(&format!("false copies of a photo {secret}"));
		let secrets = device.secrets();
		let mut stored = device.open();
		stored.unlock_secrets(&secrets).expect("unlocks");
		let photo = noise("a photo", 200_000);
		let hash = if secret {
			device.import_secret(&mut stored, &photo)
		} else {
			device.import(&mut stored, &photo)
		};
		let good = stored.held_copies(&hash, secret).expect("reads")[0].0;
		let mut rng = TestRng::new("false copies of a photo");
		// Whichever of them was checked last, or comes first by its hash.
		for (at, before) in [
			(1, true),
			(1, false),
			(2 * start(), true),
			(2 * start(), false),
		] {
			let claim = (&photo[..], secret);
			plant(&device, &mut stored, claim, (good, before), at, &mut rng);
			let mut whole = Vec::new();
			let mut reader = stored.open_blob(&hash).expect("opens");
			std::io::Read::read_to_end(&mut reader, &mut whole).expect("reads");
			assert!(whole == photo);
			if !secret {
				device.read(&stored, &photo).expect("reads");
			}
		}
	}
}

/// A file's versions, of which most come back from a pack and the newest by recipes, read
/// whatever one device says that some blob holds: one of them, what recipes read them from, or
/// the pack.
#[test]
fn every_version_reads_whatever_a_key_calls_one() {
	for sent in [Sent::WrongKey, Sent::Garbage] {
		let mut device = Device::new(&format!("false copies of versions {sent:?}"));
		let mut stored = device.open();
		let (file, versions, _) = edited(&mut device, &mut stored, 60);
		device.pack(&mut stored, &file).expect("makes one");
		device.take_in(&mut stored);
		device.spare(&mut stored);
		let mut pack = Vec::new();
		let made = packs(&stored).pop_first().expect("has one");
		let mut reader = stored.open_blob(&made).expect("opens");
		std::io::Read::read_to_end(&mut reader, &mut pack).expect("reads");
		let sealed = stored.held_copies(&made, false).expect("reads")[0].0;
		assert_eq!(read(&device, &stored, &versions), all_but(60, &[]));

		let mut rng = TestRng::new("false copies of versions");
		let contents = [2, 8, 20, 57, 58, 59].map(|version: usize| versions[version].as_bytes());
		for (turn, content) in contents.into_iter().chain([&pack[..]]).enumerate() {
			if sent == Sent::WrongKey {
				let forged = forged_key(&device, (sealed, Hash::of(content)), rng.key(), &mut rng);
				(stored.receive_blob_key(sealed, forged, &device.keys)).expect("keeps the key");
			} else {
				let (at, than) = (2 * start(), (sealed, turn % 2 == 0));
				plant(&device, &mut stored, (content, false), than, at, &mut rng);
			}
			let what = format!("{sent:?} {turn}");
			assert_eq!(
				read(&device, &stored, &versions),
				all_but(60, &[]),
				"{what}"
			);
		}
		device.take_in(&mut stored);
		for stored in device.now_and_later(stored) {
			assert_eq!(read(&device, &stored, &versions), all_but(60, &[]));
		}
	}
}

/// Of two sealed blobs that keys call a pack, a device reads back the one that is it, whichever
/// came first, and lets go of nothing for the other's sake.
#[test]
fn a_pack_is_read_back_beside_garbage_that_a_key_calls_it() {
	for (first, before) in [(true, true), (true, false), (false, true), (false, false)] {
		let name = format!("false copies of a pack {first} {before}");
		let mut laptop = Device::new(&name);
		let mut stored = laptop.open();
		let (file, versions, _) = edited(&mut laptop, &mut stored, 60);
		laptop.pack(&mut stored, &file).expect("makes one");
		laptop.take_in(&mut stored);
		laptop.spare(&mut stored);
		let made = packs(&stored).pop_first().expect("has one");
		let good = stored.held_copies(&made, false).expect("reads")[0].0;
		let phone = laptop.another(&format!("{name}, the other"));
		let mut received = phone.open();
		let mut rng = TestRng::new(&name);
		let mut garbage = |received: &mut StoredLog| {
			let mut pack = Vec::new();
			let mut reader = stored.open_blob(&made).expect("opens");
			std::io::Read::read_to_end(&mut reader, &mut pack).expect("reads");
			let claim = (&pack[..], false);
			plant(
				&phone,
				received,
				claim,
				(good, before),
				2 * start(),
				&mut rng,
			);
		};
		if first {
			// All but the pack comes, and then garbage in its place.
			hand_over(&stored, (&phone, &mut received), |content| *content != made);
			garbage(&mut received);
			phone.take_in(&mut received);
			phone.spare(&mut received);
			hand_over(&stored, (&phone, &mut received), |_| true);
		} else {
			hand_over(&stored, (&phone, &mut received), |_| true);
			garbage(&mut received);
		}
		phone.take_in(&mut received);
		phone.spare(&mut received);
		for received in phone.now_and_later(received) {
			assert_eq!(
				read(&phone, &received, &versions),
				all_but(60, &[]),
				"{name}"
			);
		}
	}
}

/// A version that another device made offline reads by a recipe from what is in a pack alone
/// here, whatever a key calls that.
#[test]
fn a_version_reads_from_what_a_pack_replaced_whatever_a_key_calls_it() {
	for sent in [Sent::WrongKey, Sent::Garbage] {
		let mut phone = Device::new(&format!("false copies of a source {sent:?}"));
		let mut stored = phone.open();
		let (mut file, mut versions, _) = edited(&mut phone, &mut stored, 3);
		let mut laptop = phone.another(&format!("false copies of a source {sent:?}, offline"));
		let mut offline = laptop.open();
		hand_over(&stored, (&laptop, &mut offline), |_| true);
		let mut there = File { ..file };
		// Nothing alike, so it is sealed whole, and the first ones are needed by no later one.
		let mut newest = versions[2].to_uppercase();
		for edit in 10..70 {
			newest = newest.replace(&format!("LINE {edit} OF"), &format!("ROW {edit} OF"));
			phone.save(&mut stored, &mut file, newest.as_bytes());
			versions.push(newest.clone());
		}
		phone.pack(&mut stored, &file).expect("makes one");
		phone.take_in(&mut stored);
		phone.spare(&mut stored);
		versions.push(versions[2].replace("Line 200 of", "Row 200 of"));
		let made = versions[63].as_bytes();
		laptop.save(&mut offline, &mut there, made);
		hand_over(&offline, (&phone, &mut stored), |_| false);
		let named = phone.sources(&stored, made).pop_first().expect("names one");
		let source = (versions.iter())
			.find(|version| Hash::of(version.as_bytes()) == named)
			.expect("a version");
		let own = stored.held_copies(&named, false).expect("reads");
		assert!(own.is_empty(), "the pack alone gives it");
		assert_eq!(read(&phone, &stored, &versions), all_but(64, &[]));

		let mut rng = TestRng::new("false copies of a source");
		let sealed = stored.sealed_blobs().expect("lists")[0];
		if sent == Sent::WrongKey {
			let forged = forged_key(&phone, (sealed, named), rng.key(), &mut rng);
			(stored.receive_blob_key(sealed, forged, &phone.keys)).expect("keeps the key");
		} else {
			let claim = (source.as_bytes(), false);
			plant(
				&phone,
				&mut stored,
				claim,
				(sealed, true),
				2 * start(),
				&mut rng,
			);
		}
		assert_eq!(read(&phone, &stored, &versions), all_but(64, &[]));
	}
}
