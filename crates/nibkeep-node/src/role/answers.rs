//! How many syncs that other replicas start the holder answers at once: each opens a library
//! of its own, which holds files open and takes memory. A caller makes endpoints as it likes,
//! and a member lists as many replicas of theirs as they like, so neither gets it more places.

use std::collections::BTreeMap;

use crate::library::callers::Caller;

/// How many it answers at once, at most.
const MOST: usize = 16;

/// How many of those of one caller, at most: a sync, and the next, which it may start before
/// this side sees the first end.
const MOST_EACH: usize = 2;

/// How many of those of callers that are not the person's own replicas, at most, so that the
/// person's own always have places.
const MOST_OF_OTHERS: usize = MOST / 2;

/// The syncs that other replicas started which the holder answers now, by caller.
#[derive(Debug, Default)]
pub(super) struct Answers(BTreeMap<Caller, usize>);

impl Answers {
	/// Whether there is a place for one more sync of `caller`.
	pub(super) fn has_place(&self, caller: &Caller) -> bool {
		let of = |counts: &dyn Fn(&Caller) -> bool| -> usize {
			(self.0.iter())
				.filter(|(caller, _)| counts(caller))
				.map(|(_, count)| count)
				.sum()
		};
		of(&|_| true) < MOST
			&& of(&|other| other == caller) < MOST_EACH
			&& (caller.is_own || of(&|other| !other.is_own) < MOST_OF_OTHERS)
	}

	/// Counts one more sync of `caller`.
	pub(super) fn begin(&mut self, caller: Caller) {
		*self.0.entry(caller).or_default() += 1;
	}

	/// Counts one less.
	pub(super) fn end(&mut self, caller: &Caller) {
		if let Some(count) = self.0.get_mut(caller) {
			*count -= 1;
			if *count == 0 {
				self.0.remove(caller);
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use nibkeep_base::EntityId;
	use nibkeep_crypto::KeyId;

	use super::{Answers, MOST, MOST_EACH, MOST_OF_OTHERS};
	use crate::library::callers::{Caller, Known};

	const fn device(number: u8, is_own: bool) -> Caller {
		Caller {
			known: Known::Endpoint([number; 32]),
			is_own,
		}
	}

	/// Begins as many syncs of `caller` as there are places for, up to all of them.
	fn fill(answers: &mut Answers, caller: Caller) -> usize {
		let begins = (0..MOST).take_while(|_| {
			let has_place = answers.has_place(&caller);
			if has_place {
				answers.begin(caller);
			}
			has_place
		});
		begins.count()
	}

	#[test]
	fn others_leave_half_of_the_places_to_the_persons_own_replicas() {
		let mut answers = Answers::default();
		let others = (0..100).flat_map(|number| {
			let key = Known::Key(KeyId::from_bytes([number; 32]));
			let code = Known::Code(EntityId::from_bytes([number; 16]));
			[key, code].map(|known| Caller {
				known,
				is_own: false,
			})
		});
		let taken: usize = others.map(|caller| fill(&mut answers, caller)).sum();
		assert_eq!(taken, MOST_OF_OTHERS);
		let own: usize = (0..100)
			.map(|number| fill(&mut answers, device(number, true)))
			.sum();
		assert_eq!(own, MOST - MOST_OF_OTHERS);
	}

	#[test]
	fn a_place_is_free_again_once_its_sync_ends() {
		let mut answers = Answers::default();
		let caller = device(1, true);
		assert_eq!(fill(&mut answers, caller), MOST_EACH);
		answers.end(&caller);
		assert_eq!(fill(&mut answers, caller), 1);
		for number in 2..100 {
			fill(&mut answers, device(number, true));
		}
		assert!(!answers.has_place(&device(100, true)));
		answers.end(&caller);
		answers.end(&caller);
		assert_eq!(fill(&mut answers, device(100, true)), MOST_EACH);
	}
}
