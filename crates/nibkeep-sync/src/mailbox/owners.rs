//! The owner devices of a mailbox, by their age there, and those that another removed
//! ([Mailboxes, section 5](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/mailbox.md#5-what-a-mailbox-takes-and-keeps)):
//! the one place where the rules on who stays are, for every store of mailboxes.

use nibkeep_crypto::KeyId;

use super::MOST_OWNERS;

/// A key that an owner device removed: it may only read and object until the relay forgets
/// it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Removal {
	/// When the relay forgets it, in milliseconds since 1970.
	pub until: u64,
	/// The key of the owner device that removed it.
	pub by: KeyId,
	/// Whether it was older than that one, so that it may set the owner devices.
	pub older: bool,
}

/// An owner device of a mailbox.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OwnerDevice {
	/// Its key.
	pub key: KeyId,
	/// Its removal, if another owner device removed it, or it itself.
	pub removed: Option<Removal>,
}

/// The owner devices of a mailbox, the oldest first, with those removed at their places.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OwnerDevices(Vec<OwnerDevice>);

impl OwnerDevices {
	/// The owner devices of a new mailbox: the replica that opened it.
	#[must_use]
	pub fn opened_by(key: KeyId) -> Self {
		Self(vec![OwnerDevice { key, removed: None }])
	}

	/// The owner devices that a store kept, the oldest first, as [`OwnerDevices::devices`]
	/// gave them.
	#[must_use]
	pub const fn from_devices(devices: Vec<OwnerDevice>) -> Self {
		Self(devices)
	}

	/// All of them, those removed included, the oldest first.
	#[must_use]
	pub fn devices(&self) -> &[OwnerDevice] {
		&self.0
	}

	/// The keys of those that stand, the oldest first.
	pub fn standing(&self) -> impl Iterator<Item = KeyId> {
		self.0
			.iter()
			.filter(|device| device.removed.is_none())
			.map(|device| device.key)
	}

	/// Whether a key is an owner device that stands.
	#[must_use]
	pub fn stands(&self, key: &KeyId) -> bool {
		self.0
			.iter()
			.any(|device| device.key == *key && device.removed.is_none())
	}

	/// The removal of a key; `None` for one that stands or that is no owner device.
	#[must_use]
	pub fn removal(&self, key: &KeyId) -> Option<&Removal> {
		self.0
			.iter()
			.find(|device| device.key == *key)
			.and_then(|device| device.removed.as_ref())
	}

	/// Whether `key` may set the owner devices: one that stands, or one that a younger one
	/// removed.
	#[must_use]
	pub fn may_set(&self, key: &KeyId) -> bool {
		self.stands(key) || self.removal(key).is_some_and(|removal| removal.older)
	}

	/// Sets the owner devices to `named`, as `by` asks, which may
	/// ([`OwnerDevices::may_set`]).
	///
	/// Those named that were there stand at their age, those removed too. Keys new to the set
	/// follow, in the order in which `named` has them, and so does `by` itself, if it is
	/// named after a new key or one younger than it: it gives up its own age, and no other's.
	/// Those not named are removed until `until`, unless they were already; one older than
	/// `by` was before may set the owner devices itself. One that was removed by a younger
	/// one, and that `by` is older than and does not name either, may no more: it is `by`
	/// that removed it from then on, until the time that the first removal set. Beyond
	/// [`MOST_OWNERS`] removed, the youngest are forgotten.
	pub fn set(&mut self, by: KeyId, named: &[KeyId], until: u64) {
		let before: Vec<KeyId> = self.0.iter().map(|device| device.key).collect();
		let age = |key: &KeyId| before.iter().position(|known| known == key);
		let own = age(&by);
		let gives_up = named
			.iter()
			.take_while(|key| **key != by)
			.any(|key| age(key).is_none_or(|age| own.is_some_and(|own| age > own)));
		let joins: Vec<KeyId> = named
			.iter()
			.filter(|key| age(key).is_none() || (gives_up && **key == by))
			.copied()
			.collect();
		self.0.retain(|device| !joins.contains(&device.key));
		for device in &mut self.0 {
			if named.contains(&device.key) {
				device.removed = None;
				continue;
			}
			let older = age(&device.key) < own;
			match &mut device.removed {
				None => device.removed = Some(Removal { until, by, older }),
				// Not its own removal, which is final as it is.
				Some(removal) if removal.older && !older && device.key != by => {
					removal.by = by;
					removal.older = false;
				}
				Some(_) => {}
			}
		}
		self.0.extend(
			joins
				.into_iter()
				.map(|key| OwnerDevice { key, removed: None }),
		);
		let mut removed = self
			.0
			.iter()
			.filter(|device| device.removed.is_some())
			.count();
		while removed > MOST_OWNERS {
			let Some(youngest) = self.0.iter().rposition(|device| device.removed.is_some()) else {
				break;
			};
			self.0.remove(youngest);
			removed -= 1;
		}
	}

	/// Makes `key` an owner device by a recovery key: the youngest, unless it stands already,
	/// and so does one that was removed. `false` if [`MOST_OWNERS`] stand already.
	pub fn recover(&mut self, key: KeyId) -> bool {
		if self.stands(&key) {
			return true;
		}
		if self.standing().count() >= MOST_OWNERS {
			return false;
		}
		self.0.retain(|device| device.key != key);
		self.0.push(OwnerDevice { key, removed: None });
		true
	}

	/// Forgets the removed ones whose time came by `now`; whether there were any.
	pub fn forget(&mut self, now: u64) -> bool {
		let before = self.0.len();
		self.0
			.retain(|device| device.removed.is_none_or(|removal| removal.until > now));
		self.0.len() != before
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	const UNTIL: u64 = 1_000;

	fn key(n: u8) -> KeyId {
		KeyId::from_bytes([n; 32])
	}

	fn keys(named: &[u8]) -> Vec<KeyId> {
		named.iter().copied().map(key).collect()
	}

	/// Owner devices 1, 2 and 3, of that age.
	fn three() -> OwnerDevices {
		let mut owners = OwnerDevices::opened_by(key(1));
		owners.set(key(1), &keys(&[1, 2, 3]), UNTIL);
		owners
	}

	fn standing(owners: &OwnerDevices) -> Vec<u8> {
		owners.standing().map(|key| key.as_bytes()[0]).collect()
	}

	#[test]
	fn new_owner_devices_follow_in_the_order_named() {
		let mut owners = OwnerDevices::opened_by(key(5));
		owners.set(key(5), &keys(&[5, 9, 2]), UNTIL);
		assert_eq!(standing(&owners), [5, 9, 2]);
		// Named in another order by another, they keep their ages.
		owners.set(key(2), &keys(&[9, 5, 2, 1]), UNTIL);
		assert_eq!(standing(&owners), [5, 9, 2, 1]);
	}

	#[test]
	fn a_device_gives_up_its_own_age_alone() {
		// A phone, 5, opened the mailbox, and puts an older computer, 1, before itself.
		let mut owners = OwnerDevices::opened_by(key(5));
		owners.set(key(5), &keys(&[1, 5]), UNTIL);
		assert_eq!(standing(&owners), [1, 5]);
		// 5 names itself after 7, which is younger, with one new between.
		owners.set(key(1), &keys(&[1, 5, 7]), UNTIL);
		owners.set(key(5), &keys(&[1, 7, 8, 5, 9]), UNTIL);
		assert_eq!(standing(&owners), [1, 7, 8, 5, 9]);
		// 9 puts nobody behind itself, whatever the order it names.
		owners.set(key(9), &keys(&[9, 8, 7, 5, 1]), UNTIL);
		assert_eq!(standing(&owners), [1, 7, 8, 5, 9]);
	}

	#[test]
	fn the_older_of_two_that_remove_each_other_stays() {
		// 3 removes 2, then 2 removes 3, which comes back no more.
		let mut owners = three();
		owners.set(key(3), &keys(&[1, 3]), UNTIL);
		assert_eq!(standing(&owners), [1, 3]);
		assert!(
			owners.may_set(&key(2)),
			"older than the one that removed it"
		);
		owners.set(key(2), &keys(&[1, 2]), UNTIL);
		assert_eq!(standing(&owners), [1, 2]);
		assert!(!owners.may_set(&key(3)), "younger");
		// The other way round, 3 does not come back at all.
		let mut owners = three();
		owners.set(key(2), &keys(&[1, 2]), UNTIL);
		assert!(!owners.may_set(&key(3)));
		// Another names it again, and it stands at its age.
		owners.set(key(1), &keys(&[1, 3, 2]), UNTIL);
		assert_eq!(standing(&owners), [1, 2, 3]);
	}

	#[test]
	fn giving_up_its_age_leaves_a_removal_final() {
		// 1 opened the mailbox; it removes 2, and in the same set puts a new one, 7, before
		// itself: it was older than 2 when it removed it.
		let mut owners = three();
		owners.set(key(1), &keys(&[7, 1, 3]), UNTIL);
		assert_eq!(standing(&owners), [3, 7, 1]);
		assert!(!owners.may_set(&key(2)));
	}

	#[test]
	fn a_device_that_removes_itself_does_not_come_back() {
		let mut owners = three();
		owners.set(key(1), &keys(&[2, 3]), UNTIL);
		assert_eq!(standing(&owners), [2, 3]);
		assert_eq!(
			owners.removal(&key(1)),
			Some(&Removal {
				until: UNTIL,
				by: key(1),
				older: false
			})
		);
		assert!(!owners.may_set(&key(1)));
	}

	#[test]
	fn a_removal_stays_the_first_ones_until_an_older_device_makes_it_final() {
		let mut owners = three();
		owners.set(key(1), &keys(&[1, 2, 3, 4]), UNTIL);
		let removal = |owners: &OwnerDevices| owners.removal(&key(2)).copied();
		owners.set(key(3), &keys(&[1, 3, 4]), UNTIL);
		let first = Removal {
			until: UNTIL,
			by: key(3),
			older: true,
		};
		assert_eq!(removal(&owners), Some(first));
		// Another that is younger changes nothing of it.
		owners.set(key(4), &keys(&[1, 3, 4]), UNTIL + 5);
		assert_eq!(removal(&owners), Some(first));
		assert!(owners.may_set(&key(2)));
		// The oldest does not name it either: it comes back no more by itself, and goes when
		// it would have.
		owners.set(key(1), &keys(&[1, 3, 4]), UNTIL + 5);
		let last = Removal {
			until: UNTIL,
			by: key(1),
			older: false,
		};
		assert_eq!(removal(&owners), Some(last));
		assert!(!owners.may_set(&key(2)));
		owners.set(key(3), &keys(&[1, 3]), UNTIL + 9);
		assert_eq!(removal(&owners), Some(last));
		// Named again, it stands at its age.
		owners.set(key(1), &keys(&[1, 2, 3]), UNTIL);
		assert_eq!(standing(&owners), [1, 2, 3]);
	}

	#[test]
	fn removed_ones_go_in_time_and_the_youngest_beyond_the_limit() {
		let mut owners = three();
		owners.set(key(1), &keys(&[1, 3]), UNTIL);
		assert!(!owners.forget(UNTIL - 1));
		assert!(owners.forget(UNTIL));
		assert_eq!(owners.devices().len(), 2);
		// An owner device that fills the place for removed ones pushes out its own, not one
		// that was there before.
		let many = |from: u8| -> Vec<KeyId> {
			std::iter::once(key(3))
				.chain((from..from + 63).map(key))
				.collect()
		};
		owners.set(key(3), &many(10), UNTIL);
		owners.set(key(3), &many(100), UNTIL);
		owners.set(key(3), &keys(&[3]), UNTIL);
		let removed = |owners: &OwnerDevices| {
			owners
				.devices()
				.iter()
				.filter(|device| device.removed.is_some())
				.count()
		};
		assert_eq!(removed(&owners), MOST_OWNERS);
		assert!(owners.may_set(&key(1)), "the oldest is still there");
	}

	#[test]
	fn a_recovery_key_makes_the_youngest_owner_device() {
		let mut owners = three();
		assert!(owners.recover(key(9)));
		assert_eq!(standing(&owners), [1, 2, 3, 9]);
		// Again, it changes nothing; removed, it comes back, as the youngest.
		assert!(owners.recover(key(2)));
		assert_eq!(standing(&owners), [1, 2, 3, 9]);
		owners.set(key(1), &keys(&[1, 3, 9]), UNTIL);
		assert!(owners.recover(key(2)));
		assert_eq!(standing(&owners), [1, 3, 9, 2]);
		assert!(owners.removal(&key(2)).is_none());
		// 64 at most.
		let full: Vec<KeyId> = std::iter::once(key(1)).chain((100..163).map(key)).collect();
		owners.set(key(1), &full, UNTIL);
		assert!(!owners.recover(key(50)));
		assert!(owners.recover(key(1)), "one that stands already");
	}
}
