//! A content reads from whatever gives it, beside sealed blobs that a key falsely says to hold
//! it: any device of a space can write such a key, or seal garbage under one
//! (`docs/spec/log.md`, section 6).

use std::cell::Cell;
use std::io::{Cursor, Read as _};

use nibkeep_base::Hash;
use nibkeep_store::StoredLog;
use nibkeep_testkit::{TestRng, noise};
use nibkeep_versions::Packing;
use rusqlite::Connection;

use crate::blobs::{Device, forged_key, forged_secret_key, start};
use crate::packs::{KEEPS, ON, hand_over, packs};
use crate::purges::{all_but, edited, read};
use crate::versions::{File, page};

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

/// A laptop that packed a file's versions and lets go of what the pack made spare, and a phone
/// that holds all of it but the pack.
struct Packed {
	laptop: Device,
	stored: StoredLog,
	phone: Device,
	received: StoredLog,
	versions: Vec<String>,
	/// The pack, by its hash, and whole.
	made: Hash,
	pack: Vec<u8>,
}

impl Packed {
	/// The file's versions are these, which the laptop saves in turn, and the phone gets what the
	/// laptop keeps of them once they are packed.
	fn new(name: &str, versions: Vec<String>) -> Self {
		Self::with(name, versions, false)
	}

	/// The same, and the phone gets all that gave the versions before they were packed, if
	/// `has_all`.
	fn with(name: &str, versions: Vec<String>, has_all: bool) -> Self {
		let mut laptop = Device::new(name);
		let mut stored = laptop.open();
		let mut file = laptop.file();
		for version in &versions {
			laptop.save(&mut stored, &mut file, version.as_bytes());
		}
		let phone = laptop.another(&format!("{name}, the other"));
		let mut received = phone.open();
		if has_all {
			hand_over(&stored, (&phone, &mut received), |_| true);
		}
		laptop.pack(&mut stored, &file).expect("makes one");
		laptop.take_in(&mut stored);
		laptop.spare(&mut stored);
		let made = packs(&stored).pop_first().expect("has one");
		let mut pack = Vec::new();
		let mut reader = stored.open_blob(&made).expect("opens");
		reader.read_to_end(&mut pack).expect("reads");
		hand_over(&stored, (&phone, &mut received), |content| *content != made);
		Self {
			laptop,
			stored,
			phone,
			received,
			versions,
			made,
			pack,
		}
	}

	/// Has the phone hold these bytes, sealed under a key that says that they are the pack.
	fn call_the_pack(&mut self, bytes: &[u8]) -> Hash {
		let rng = &mut self.laptop.rng;
		let (key, mut sealed) = (rng.key(), Vec::new());
		let blocks = nibkeep_crypto::BlobBlocks::Packs;
		let made = nibkeep_crypto::seal_compressed_blob(&key, blocks, bytes, &mut sealed, rng);
		let hash = made.expect("seals").sealed;
		let forged = forged_key(&self.phone, (hash, self.made), key, rng);
		let keys = &self.phone.keys;
		(self.received.receive_blob_key(hash, forged, keys)).expect("keeps the key");
		let length = sealed.len() as u64;
		let kept = self
			.received
			.receive_sealed_blob(keys, hash, length, &sealed[..]);
		assert!(kept.expect("keeps the blob"));
		hash
	}

	/// How often the phone asks whether it is to stop, as it does before each part that it
	/// reads, while it takes the packs in, but for those that take more than `most` bytes.
	fn parts_read(&mut self, most: u64) -> usize {
		let asked = Cell::new(0);
		let stop = || {
			asked.set(asked.get() + 1);
			false
		};
		let by = (self.phone.author.verifying_key().id(), &self.phone.keys);
		let took = (self.received).take_in_packs(by, KEEPS, (most, &stop));
		took.expect("reads");
		asked.get()
	}

	/// The pack comes, and every version reads on the phone.
	fn comes(mut self) {
		hand_over(&self.stored, (&self.phone, &mut self.received), |_| true);
		self.phone.take_in(&mut self.received);
		self.phone.spare(&mut self.received);
		for received in self.phone.now_and_later(self.received) {
			let reads = read(&self.phone, &received, &self.versions);
			assert_eq!(reads, all_but(self.versions.len(), &[]));
		}
	}
}

/// Versions whose pack is longer than a block of it sealed, so that its last bytes, which show
/// whether it is the one its key says, are not read with its first.
fn long_versions() -> Vec<String> {
	let version = |n| {
		let bytes = noise(&format!("version {n}"), 500_000);
		let letters = bytes.iter().map(|byte| char::from(b'a' + byte % 26));
		letters.collect()
	};
	(0..4).map(version).collect()
}

/// What a key falsely calls a pack is read whole once at most: not at all where its length is
/// not the pack's, or where it takes more room than what is read for now.
#[test]
fn what_a_key_falsely_calls_a_pack_is_read_once_at_most() {
	let versions = (0..60).map(|edit| page(300).replace(&format!("Line {edit} of"), "Row of"));
	let mut packed = Packed::new("false copies read once", versions.collect());
	let nothing = packed.parts_read(u64::MAX);
	for more in [1, 2] {
		packed.call_the_pack(&vec![0; packed.pack.len() + more * 1_000_000]);
	}
	assert_eq!(packed.parts_read(u64::MAX), nothing);
	let wrong = [1, 2].map(|n| {
		let garbage = noise(&format!("garbage {n}"), packed.pack.len());
		packed.call_the_pack(&garbage)
	});
	assert_eq!(packed.parts_read(1_000), nothing);
	assert!(packed.parts_read(u64::MAX) > nothing);
	assert_eq!(packed.parts_read(u64::MAX), nothing);
	let held = packed.received.held_copies(&packed.made, false);
	let held: Vec<Hash> = (held.expect("reads").into_iter())
		.map(|(sealed, _)| sealed)
		.collect();
	assert!(!wrong.iter().any(|sealed| held.contains(sealed)));
	packed.comes();
}

/// A pack of these contents, whole.
fn pack_of(contents: &[Vec<u8>]) -> Vec<u8> {
	let mut packing = Packing::default();
	for content in contents {
		let added = packing.add(Hash::of(content), Cursor::new(content.clone()), None);
		added.expect("adds");
	}
	let made = packing.finish();
	let sources = contents.iter().cloned().map(Cursor::new).collect();
	let (mut whole, mut reader) = (Vec::new(), made.reader(sources).expect("reads"));
	reader.read_to_end(&mut whole).expect("reads");
	whole
}

/// What a key falsely calls a pack may give every version, and be as long as the pack is. Nothing
/// goes for it: once somebody read all of it, its key would go, and every version with it.
#[test]
fn nothing_goes_for_a_false_pack_that_gives_every_version() {
	let mut packed = Packed::with("false copies with all versions", long_versions(), true);
	let mut old: Vec<Vec<u8>> = (packed.versions[..3].iter())
		.map(|version| version.as_bytes().to_vec())
		.collect();
	let false_pack = loop {
		let made = pack_of(&old);
		if made != packed.pack {
			break made;
		}
		old.rotate_left(1);
	};
	assert_eq!(false_pack.len(), packed.pack.len());
	let sealed = packed.call_the_pack(&false_pack);
	packed.phone.take_in(&mut packed.received);
	packed.phone.spare(&mut packed.received);
	let checked = (packed.received).check_opened_blob((&sealed, false), &packed.phone.keys, ON);
	checked.expect("reads");
	let reads = read(&packed.phone, &packed.received, &packed.versions);
	assert_eq!(reads, all_but(packed.versions.len(), &[]));
	packed.comes();
}

/// NibKeep 0.5.0 took what a key falsely called a pack for it, and found no version there. An
/// update reads each pack anew, so it finds the one that came beside.
#[test]
fn a_false_pack_that_an_earlier_version_believed_is_forgotten() {
	let mut packed = Packed::new("false copies from before", long_versions());
	hand_over(
		&packed.stored,
		(&packed.phone, &mut packed.received),
		|_| true,
	);
	packed.phone.take_in(&mut packed.received);
	let garbage = noise("garbage from before", packed.pack.len());
	let sealed = packed.call_the_pack(&garbage);
	drop(packed.received);
	let file = Connection::open(&packed.phone.path).expect("opens");
	let believed = "UPDATE packs SET sealed = ?1, rest = versions, versions = x''";
	let rows = file.execute(believed, [sealed.to_multihash()]);
	assert_eq!(rows.expect("writes"), 1);
	file.execute("UPDATE rules SET version = 6", [])
		.expect("writes");
	drop(file);
	packed.received = packed.phone.open();
	assert_eq!(
		read(&packed.phone, &packed.received, &packed.versions),
		[packed.versions.len() - 1]
	);
	assert!(packed.received.is_outdated().expect("reads"));
	(packed.received)
		.forget_packs(&packed.phone.keys)
		.expect("decides");
	packed.comes();
}

/// What a key falsely calls a pack may be one, as long as the pack is, that gives one of its
/// versions: the pack is read back all the same once it comes.
#[test]
fn a_false_pack_that_gives_one_version_keeps_no_pack_from_being_read_back() {
	let mut packed = Packed::new("false copies with a version", long_versions());
	let version = packed.versions[0].as_bytes().to_vec();
	let of = |padding: usize| pack_of(&[version.clone(), noise("padding", padding)]);
	let length = packed.pack.len();
	let mut padding = length - of(1).len();
	while of(padding).len() != length {
		padding = padding + length - of(padding).len();
	}
	packed.call_the_pack(&of(padding));
	packed.phone.take_in(&mut packed.received);
	packed.comes();
}
