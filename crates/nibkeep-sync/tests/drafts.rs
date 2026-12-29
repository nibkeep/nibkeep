//! Records of drafts go both ways in a sync, and the side that takes one asks for its parts
//! ([Sync](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/sync.md#3-syncing)).

use std::collections::BTreeSet;

use crate::common::{Replica, move_blobs, sync, sync_apart};
use nibkeep_log::SpaceKeys;
use nibkeep_testkit::TestRng;

#[test]
fn the_later_record_comes_with_its_parts_whoever_connects() {
	let mut rng = TestRng::new("drafts");
	let space = rng.space_id();
	let keys = SpaceKeys::new(0, rng.key());
	let mut a = Replica::new(&mut rng, space, &keys);
	let mut b = Replica::new(&mut rng, space, &keys);
	a.peers.insert(*b.key.id().as_bytes());
	b.peers.insert(*a.key.id().as_bytes());

	let part = a.tell_drafts(10, 1);
	let (initiated, responded) = sync(&mut a, &mut b, rng.bytes(), None);
	assert_eq!(initiated.expect("synced").spaces.len(), 1);
	assert!(responded.is_ok());
	assert_eq!(b.drafts, a.drafts);
	assert!(b.blobs.contains_key(&part));
	assert_eq!(a.agreed, [BTreeSet::from([space])]);
	assert_eq!(b.agreed, a.agreed);

	// The other way, a later one; the one before is not sent back in its place for good.
	let later = b.tell_drafts(11, 2);
	for _ in 0..2 {
		let (initiated, responded) = sync(&mut a, &mut b, rng.bytes(), None);
		assert!(initiated.is_ok() && responded.is_ok());
		assert_eq!(a.drafts, b.drafts);
		assert_eq!(a.drafts.as_ref().map(|(issued, ..)| *issued), Some(11));
	}
	assert!(a.blobs.contains_key(&later));
	assert_eq!(a.asks.last(), Some(&0));
	assert_eq!(b.asks.last(), Some(&0));
}

/// Syncs two replicas over two connections, as over the network; returns whether the second
/// one followed.
fn sync_in_two(a: &mut Replica, b: &mut Replica, rng: &mut TestRng) -> bool {
	let (initiated, responded) = sync_apart(a, b, rng.bytes(), None);
	let synced = initiated.expect("synced");
	assert!(responded.is_ok());
	if synced.blobs_follow {
		let (initiated, responded) = move_blobs(a, b, rng.bytes(), None, &synced);
		assert!(initiated.is_ok() && responded.is_ok());
	}
	synced.blobs_follow
}

#[test]
fn the_parts_of_a_record_move_apart_as_blobs_do() {
	let mut rng = TestRng::new("drafts apart");
	let space = rng.space_id();
	let keys = SpaceKeys::new(0, rng.key());
	let mut a = Replica::new(&mut rng, space, &keys);
	let mut b = Replica::new(&mut rng, space, &keys);
	a.peers.insert(*b.key.id().as_bytes());
	b.peers.insert(*a.key.id().as_bytes());

	// The side that connects offers the part, then reads one.
	let part = a.tell_drafts(10, 1);
	assert!(sync_in_two(&mut a, &mut b, &mut rng));
	assert_eq!(b.drafts, a.drafts);
	assert!(b.blobs.contains_key(&part));
	let later = b.tell_drafts(11, 2);
	assert!(sync_in_two(&mut a, &mut b, &mut rng));
	assert_eq!(a.drafts, b.drafts);
	assert!(a.blobs.contains_key(&later));
	// Each connection says which spaces it is of, and none follows once nothing is lacked.
	assert_eq!(a.agreed, vec![BTreeSet::from([space]); 4]);
	assert_eq!(b.agreed, a.agreed);
	assert!(!sync_in_two(&mut a, &mut b, &mut rng));
}
