//! Sealed blobs moved apart from a sync, through `nibkeep/blob/1`: the initiator offers what
//! the responder asked for and reads what it lacks, and a transfer that stops goes on from
//! where it stopped ([Blobs](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/blob.md)).

use nibkeep_base::Hash;
use nibkeep_base::cbor::{self, ToCbor, Value};
use nibkeep_log::SpaceKeys;
use nibkeep_sync::{Reason, SyncError, Synced, Transport};
use nibkeep_testkit::TestRng;

use crate::common::{Replica, move_blobs, pipes, sync_apart};

/// A mebibyte: what one message of a blob's bytes carries at most.
const MIB: usize = 1 << 20;

/// Two replicas of one space that sync with each other.
fn two(name: &str) -> (TestRng, Replica, Replica) {
	let mut rng = TestRng::new(name);
	let space = rng.space_id();
	let keys = SpaceKeys::new(0, rng.key());
	let mut a = Replica::new(&mut rng, space, &keys);
	let mut b = Replica::new(&mut rng, space, &keys);
	a.peers.insert(*b.key.id().as_bytes());
	b.peers.insert(*a.key.id().as_bytes());
	(rng, a, b)
}

/// Syncs `a` with `b` apart, `a` connecting, and returns what `a`'s sync did.
fn synced_apart(rng: &mut TestRng, a: &mut Replica, b: &mut Replica) -> Synced {
	let (initiated, responded) = sync_apart(a, b, rng.bytes(), None);
	responded.expect("the responder synced");
	initiated.expect("the initiator synced")
}

/// Moves what `synced` left, `a` connecting to `b`, and returns what each side did.
fn moved(rng: &mut TestRng, a: &mut Replica, b: &mut Replica, synced: &Synced) -> (Synced, Synced) {
	let (initiated, responded) = move_blobs(a, b, rng.bytes(), None, synced);
	let responded = responded.expect("the responder moved blobs");
	(initiated.expect("the initiator moved blobs"), responded)
}

/// What one side's sync or exchange received of blobs, in all: how many, and their bytes.
fn received(synced: &Synced) -> (usize, u64) {
	synced.spaces.iter().fold((0, 0), |(blobs, bytes), space| {
		(
			blobs + space.received.blobs,
			bytes + space.received.blob_bytes,
		)
	})
}

/// The same, of what it sent.
fn sent(synced: &Synced) -> (usize, u64) {
	synced.spaces.iter().fold((0, 0), |(blobs, bytes), space| {
		(blobs + space.sent.blobs, bytes + space.sent.blob_bytes)
	})
}

#[test]
fn a_sync_apart_moves_no_blobs_and_notes_what_the_responder_asked_for() {
	let (mut rng, mut a, mut b) = two("apart");
	let from_a = a.add_blob(&mut rng, 1_500_000);
	let from_b = b.add_blob(&mut rng, 3_000);
	let (size_a, size_b) = (sealed_len(&a, &from_a), sealed_len(&b, &from_b));
	let (initiated, responded) = sync_apart(&mut a, &mut b, rng.bytes(), None);
	let (initiated, responded) = (initiated.expect("synced"), responded.expect("synced"));
	assert_eq!(received(&initiated), (0, 0));
	assert_eq!(received(&responded), (0, 0));
	// The initiator asked for nothing; the responder asked for what it lacks.
	assert!(a.asks.is_empty(), "{:?}", a.asks);
	assert_eq!(initiated.left, [(a.space, vec![from_a])]);
	assert!(!b.blobs.contains_key(&from_a) && !a.blobs.contains_key(&from_b));
	// The initiator said that blobs follow, which the responder knows.
	assert!(initiated.blobs_follow && responded.blobs_follow);
	// Then each side gets what it lacks, through blob/1.
	let (initiated, responded) = moved(&mut rng, &mut a, &mut b, &initiated);
	assert_eq!(sent(&initiated), (1, size_a));
	assert_eq!(received(&initiated), (1, size_b));
	assert_eq!(received(&responded), sent(&initiated));
	assert_eq!(sent(&responded), received(&initiated));
	for replica in [&a, &b] {
		assert_eq!(Hash::of(&replica.blobs[&from_a]), from_a);
		assert_eq!(Hash::of(&replica.blobs[&from_b]), from_b);
	}
	// Nothing is left to move after.
	let (initiated, responded) = sync_apart(&mut a, &mut b, rng.bytes(), None);
	let (initiated, responded) = (initiated.expect("synced"), responded.expect("synced"));
	assert_eq!(initiated.left, []);
	assert!(!initiated.blobs_follow && !responded.blobs_follow);
}

/// The size of a sealed blob that `replica` holds.
fn sealed_len(replica: &Replica, sealed: &Hash) -> u64 {
	replica.blobs[sealed].len() as u64
}

#[test]
fn a_read_that_stops_goes_on_from_where_it_stopped() {
	let (mut rng, mut a, mut b) = two("read stops");
	let sealed = b.add_blob(&mut rng, 3 * MIB + 500);
	let size = sealed_len(&b, &sealed);
	let synced = synced_apart(&mut rng, &mut a, &mut b);
	assert!(synced.blobs_follow);
	// The responder's end is cut after its hello, the blob's head and a mebibyte of it.
	let (b_end, a_end) = pipes(b.endpoint, a.endpoint, rng.bytes(), Some(3));
	let (initiated, _) = std::thread::scope(|scope| {
		let responder = scope.spawn(|| {
			let mut b_end = b_end;
			nibkeep_sync::respond_blobs(&mut b_end, &mut b)
		});
		let mut a_end = a_end;
		let initiated = nibkeep_sync::initiate_blobs(&mut a_end, &mut a, &synced);
		drop(a_end);
		(initiated, responder.join().expect("the responder ran"))
	});
	assert!(initiated.is_err());
	assert!(!a.blobs.contains_key(&sealed));
	assert_eq!(a.parts[&sealed].len(), MIB, "what came stays as a part");
	// The next read goes on from the part's end.
	let (initiated, responded) = moved(&mut rng, &mut a, &mut b, &synced);
	assert_eq!(received(&initiated), (1, size - MIB as u64));
	assert_eq!(sent(&responded), (1, size - MIB as u64));
	assert_eq!(Hash::of(&a.blobs[&sealed]), sealed);
	assert!(a.parts.is_empty());
}

#[test]
fn an_offer_that_stops_goes_on_from_where_it_stopped() {
	let (mut rng, mut a, mut b) = two("offer stops");
	let sealed = a.add_blob(&mut rng, 2 * MIB + 7);
	let size = sealed_len(&a, &sealed);
	let synced = synced_apart(&mut rng, &mut a, &mut b);
	assert_eq!(synced.left, [(a.space, vec![sealed])]);
	// The initiator's end is cut after its hello, the offer, the blob's head and a mebibyte
	// of it.
	let (initiated, responded) = move_blobs(&mut a, &mut b, rng.bytes(), Some(4), &synced);
	assert!(initiated.is_err() && responded.is_err());
	assert_eq!(b.parts[&sealed].len(), MIB);
	let (initiated, responded) = moved(&mut rng, &mut a, &mut b, &synced);
	assert_eq!(sent(&initiated), (1, size - MIB as u64));
	assert_eq!(received(&responded), (1, size - MIB as u64));
	assert_eq!(Hash::of(&b.blobs[&sealed]), sealed);
	assert!(b.parts.is_empty());
}

#[test]
fn a_blob_whose_bytes_turn_out_wrong_is_dropped_and_comes_again_from_its_start() {
	let (mut rng, mut a, mut b) = two("wrong part");
	let sealed = b.add_blob(&mut rng, 10_000);
	let size = sealed_len(&b, &sealed);
	// A part of wrong bytes, as a peer that sent them, or a disk that damaged them, left.
	a.parts.insert(sealed, vec![0xee; 4_000]);
	let synced = synced_apart(&mut rng, &mut a, &mut b);
	let (initiated, _) = moved(&mut rng, &mut a, &mut b, &synced);
	assert_eq!(received(&initiated), (0, 0));
	assert!(!a.blobs.contains_key(&sealed));
	assert!(a.parts.is_empty(), "the wrong part is dropped");
	let (initiated, _) = moved(&mut rng, &mut a, &mut b, &synced);
	assert_eq!(received(&initiated), (1, size));
	assert_eq!(Hash::of(&a.blobs[&sealed]), sealed);
}

#[test]
fn a_replica_reads_nothing_from_one_that_sends_it_no_blobs_but_still_offers() {
	let (mut rng, mut a, mut b) = two("no blobs to");
	let from_b = b.add_blob(&mut rng, 1_000);
	let from_a = a.add_blob(&mut rng, 2_000);
	b.no_blobs_to.insert(*a.key.id().as_bytes());
	let synced = synced_apart(&mut rng, &mut a, &mut b);
	let (initiated, responded) = moved(&mut rng, &mut a, &mut b, &synced);
	assert_eq!(received(&initiated), (0, 0));
	assert_eq!(received(&responded).0, 1);
	assert!(!a.blobs.contains_key(&from_b));
	assert!(b.blobs.contains_key(&from_a));
}

#[test]
fn a_responder_takes_only_what_it_would_ask_for() {
	let (mut rng, mut a, mut b) = two("takes only");
	let declined = a.add_blob(&mut rng, 1_000);
	b.declines.insert(declined);
	let mut synced = synced_apart(&mut rng, &mut a, &mut b);
	assert_eq!(synced.left, []);
	// An initiator offers it all the same.
	synced.left = vec![(a.space, vec![declined])];
	let (initiated, responded) = moved(&mut rng, &mut a, &mut b, &synced);
	assert_eq!(sent(&initiated), (0, 0));
	assert_eq!(received(&responded), (0, 0));
	assert!(!b.blobs.contains_key(&declined) && b.parts.is_empty());
}

#[test]
fn a_peer_that_is_no_replica_is_refused() {
	let (mut rng, mut a, mut b) = two("no replica");
	a.add_blob(&mut rng, 1_000);
	let synced = synced_apart(&mut rng, &mut a, &mut b);
	b.peers.clear();
	let (initiated, responded) = move_blobs(&mut a, &mut b, rng.bytes(), None, &synced);
	assert!(
		matches!(responded, Err(SyncError::NotAReplica)),
		"{responded:?}"
	);
	assert!(
		matches!(initiated, Err(SyncError::Ended(Reason::Refused))),
		"{initiated:?}"
	);
}

/// Has `ask`, in place of `a`, connect to `b` and say hello as `a` does, then send what it
/// likes; and returns how `b`'s side went.
fn asked_by_hand(
	rng: &mut TestRng,
	a: &Replica,
	b: &mut Replica,
	ask: impl FnOnce(&mut crate::common::Pipe),
) -> Result<Synced, SyncError> {
	let b_endpoint = b.endpoint;
	let binding: [u8; 32] = rng.bytes();
	let (mut a_end, b_end) = pipes(a.endpoint, b.endpoint, binding, None);
	std::thread::scope(|scope| {
		let responder = scope.spawn(|| {
			let mut b_end = b_end;
			nibkeep_sync::respond_blobs(&mut b_end, b)
		});
		// A hello as a sync's, without listings.
		let signed = cbor::encode(&Value::Array(vec![
			Value::Bytes(binding.to_vec()),
			Value::Bytes(a.endpoint.to_vec()),
			Value::Bytes(b_endpoint.to_vec()),
		]));
		let hello = Value::Array(vec![
			1_u8.to_cbor(),
			a.key.short_key().to_cbor(),
			a.key.sign_ed25519("nibkeep sync hello", &signed).to_cbor(),
		]);
		a_end.send(&cbor::encode(&hello)).expect("sends");
		assert_eq!(
			answer(&mut a_end)[0],
			1_u8.to_cbor(),
			"the responder's hello"
		);
		ask(&mut a_end);
		drop(a_end);
		responder.join().expect("the responder ran")
	})
}

/// The items of the next message that came to `end`.
fn answer(end: &mut crate::common::Pipe) -> Vec<Value> {
	let Value::Array(items) = cbor::decode(&end.receive().expect("receives")).expect("CBOR") else {
		panic!("an array");
	};
	items
}

fn send(end: &mut crate::common::Pipe, items: Vec<Value>) {
	end.send(&cbor::encode(&Value::Array(items)))
		.expect("sends");
}

#[test]
fn a_read_with_a_length_gets_those_bytes_and_one_past_the_end_none() {
	let (mut rng, a, mut b) = two("lengths");
	let sealed = b.add_blob(&mut rng, 5_000);
	let size = sealed_len(&b, &sealed);
	let blob = b.blobs[&sealed].clone();
	let space = a.space;
	let responded = asked_by_hand(&mut rng, &a, &mut b, |a_end| {
		let read =
			|offset: u64, len: Value| Value::Array(vec![sealed.to_cbor(), offset.to_cbor(), len]);
		let reads = vec![
			read(100, 7_u64.to_cbor()),
			read(size, Value::Null),
			read(size - 3, Value::Null),
		];
		send(
			a_end,
			vec![2_u8.to_cbor(), space.to_cbor(), Value::Array(reads)],
		);
		let follows = [3_u8.to_cbor(), sealed.to_cbor(), size.to_cbor()];
		// Seven bytes from 100.
		assert_eq!(answer(a_end), follows);
		assert_eq!(
			answer(a_end),
			[7_u8.to_cbor(), Value::Bytes(blob[100..107].to_vec())]
		);
		// None from the end.
		assert_eq!(answer(a_end), follows);
		// The last three.
		assert_eq!(answer(a_end), follows);
		assert_eq!(
			answer(a_end),
			[
				7_u8.to_cbor(),
				Value::Bytes(blob[blob.len() - 3..].to_vec())
			]
		);
		assert_eq!(answer(a_end), [4_u8.to_cbor(), space.to_cbor()]);
		send(a_end, vec![9_u8.to_cbor()]);
		assert_eq!(answer(a_end), [9_u8.to_cbor()]);
	});
	responded.expect("it answered");
}

#[test]
fn a_responder_counts_only_the_spaces_that_it_syncs() {
	let (mut rng, a, mut b) = two("other spaces");
	let held = b.add_blob(&mut rng, 1_000);
	let others: Vec<_> = (0..20).map(|_| rng.space_id()).collect();
	let shared = a.space;
	let responded = asked_by_hand(&mut rng, &a, &mut b, |a_end| {
		// Of a space that it does not share, it gives and takes nothing, and goes on.
		for space in &others {
			let read = Value::Array(vec![held.to_cbor(), 0_u8.to_cbor(), Value::Null]);
			send(
				a_end,
				vec![2_u8.to_cbor(), space.to_cbor(), Value::Array(vec![read])],
			);
			assert_eq!(answer(a_end), [3_u8.to_cbor(), held.to_cbor(), Value::Null]);
			assert_eq!(answer(a_end), [4_u8.to_cbor(), space.to_cbor()]);
			let offer = Value::Array(vec![Hash::of(b"offered").to_cbor(), 7_u8.to_cbor()]);
			send(
				a_end,
				vec![5_u8.to_cbor(), space.to_cbor(), Value::Array(vec![offer])],
			);
			assert_eq!(
				answer(a_end),
				[
					6_u8.to_cbor(),
					space.to_cbor(),
					Value::Array(vec![Value::Null])
				]
			);
			send(a_end, vec![4_u8.to_cbor(), space.to_cbor()]);
			assert_eq!(
				answer(a_end),
				[8_u8.to_cbor(), space.to_cbor(), 0_u8.to_cbor()]
			);
		}
		let read = Value::Array(vec![held.to_cbor(), 0_u8.to_cbor(), 1_u8.to_cbor()]);
		send(
			a_end,
			vec![2_u8.to_cbor(), shared.to_cbor(), Value::Array(vec![read])],
		);
		for kind in [3_u8, 7, 4] {
			assert_eq!(answer(a_end)[0], kind.to_cbor());
		}
		send(a_end, vec![9_u8.to_cbor()]);
		assert_eq!(answer(a_end), [9_u8.to_cbor()]);
	});
	// What it keeps of the exchange grows with the spaces it shares, not with those named.
	let counted: Vec<_> = (responded.expect("it answered").spaces.iter())
		.map(|synced| synced.space)
		.collect();
	assert_eq!(counted, [shared]);
}

#[test]
fn blobs_follow_only_where_any_are_to_move() {
	let (mut rng, mut a, mut b) = two("follow");
	// One that the responder asks for, which the initiator neither holds nor keeps, moves
	// nowhere.
	let gone = a.add_blob(&mut rng, 1_000);
	a.blobs.remove(&gone);
	a.declines.insert(gone);
	let (initiated, responded) = sync_apart(&mut a, &mut b, rng.bytes(), None);
	let (initiated, responded) = (initiated.expect("synced"), responded.expect("synced"));
	assert_eq!(initiated.left, [(a.space, vec![gone])]);
	assert!(!initiated.blobs_follow && !responded.blobs_follow);
	// One that the initiator lacks and the responder holds moves.
	let from_b = b.add_blob(&mut rng, 1_000);
	let (initiated, responded) = sync_apart(&mut a, &mut b, rng.bytes(), None);
	let (initiated, responded) = (initiated.expect("synced"), responded.expect("synced"));
	assert!(initiated.blobs_follow && responded.blobs_follow);
	moved(&mut rng, &mut a, &mut b, &initiated);
	assert!(a.blobs.contains_key(&from_b));
	// A sync that carries its blobs says nothing of the kind.
	let (initiated, responded) = crate::common::sync(&mut a, &mut b, rng.bytes(), None);
	assert!(!initiated.expect("synced").blobs_follow && !responded.expect("synced").blobs_follow);
}
