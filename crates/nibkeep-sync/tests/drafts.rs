//! Records of drafts go both ways in a sync, and the side that takes one asks for its parts
//! ([Sync](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/sync.md#3-syncing)).

use std::collections::BTreeSet;

use crate::common::{Replica, sync};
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
