//! How many syncs that other replicas start the holder answers at once: each opens a library
//! of its own, which holds files open and takes memory. A caller makes endpoints as it likes,
//! and a member lists as many replicas of theirs as they like, so neither gets it more places.

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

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

/// How many files the syncs answered hold open, by estimate.
#[derive(Debug)]
struct Files {
	/// Those of the person's own replicas.
	own: usize,
	/// Those of other callers.
	of_others: usize,
}

/// The files of the syncs that the holders in the process answer.
static FILES: Mutex<Files> = Mutex::new(Files {
	own: 0,
	of_others: 0,
});

impl Files {
	/// Whether a sync that takes `files` more may be answered, where all of them hold `most`:
	/// others than the person's own replicas hold half of them, as they do of the places. But
	/// one sync is always answered, and one of the person's own whatever others hold.
	const fn has_room(&self, files: usize, is_own: bool, most: usize) -> bool {
		let all = self.own + self.of_others;
		if is_own {
			self.own == 0 || all + files <= most
		} else {
			all == 0 || (self.of_others + files <= most / 2 && all + files <= most)
		}
	}

	/// Those that a sync of the person's own counts among, or one of another's.
	const fn of(&mut self, is_own: bool) -> &mut usize {
		if is_own {
			&mut self.own
		} else {
			&mut self.of_others
		}
	}
}

/// How many files a library opened to answer a sync holds open, about, with `spaces` spaces:
/// each space's log and state databases, their journals, its lock and its gate; and the
/// library's own.
const fn answer_files(spaces: usize) -> usize {
	6 * spaces + 8
}

/// How many files the syncs answered in the process may hold open at once: half of what
/// the process may open, as the system says, which leaves the rest to the holder's own
/// work and the program's; no limit where the system says none.
fn files_for_answers() -> Option<usize> {
	#[cfg(unix)]
	return rustix::process::getrlimit(rustix::process::Resource::Nofile)
		.current
		.and_then(|most| usize::try_from(most).ok())
		.map(|most| most / 2);
	#[cfg(not(unix))]
	return None;
}

/// The files that a sync answered holds open, by estimate, counted until it ends.
pub(super) struct FilesTaken {
	files: usize,
	is_own: bool,
}

impl FilesTaken {
	/// Takes the files of a library with `spaces` spaces for a sync to answer, of one of the
	/// person's own replicas or not, if the process has as many to spare ([`Files::has_room`]).
	pub(super) fn take(spaces: usize, is_own: bool) -> Option<Self> {
		let files = answer_files(spaces);
		let mut taken = FILES.lock().unwrap_or_else(PoisonError::into_inner);
		if files_for_answers().is_some_and(|most| !taken.has_room(files, is_own, most)) {
			return None;
		}
		*taken.of(is_own) += files;
		Some(Self { files, is_own })
	}
}

impl Drop for FilesTaken {
	fn drop(&mut self) {
		let mut taken = FILES.lock().unwrap_or_else(PoisonError::into_inner);
		*taken.of(self.is_own) -= self.files;
	}
}

#[cfg(test)]
mod tests {
	use nibkeep_base::EntityId;
	use nibkeep_crypto::KeyId;

	use super::{Answers, Files, MOST, MOST_EACH, MOST_OF_OTHERS};
	use crate::library::callers::{Caller, Known};

	fn device(number: u8, is_own: bool) -> Caller {
		Caller {
			known: Known::Record(EntityId::from_bytes([number; 16])),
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

	/// Takes 10 files at a time for syncs, of the person's own or not, while there is room for
	/// them among `most`.
	fn take_files(files: &mut Files, is_own: bool, most: usize) -> usize {
		let mut syncs = 0;
		while files.has_room(10, is_own, most) {
			*files.of(is_own) += 10;
			syncs += 1;
		}
		syncs
	}

	#[test]
	fn others_leave_half_of_the_files_to_the_persons_own_replicas() {
		// How many the process has to spare, and how many syncs others get first, then the
		// person's own.
		for (most, others, own) in [(100, 5, 5), (45, 2, 2), (15, 1, 1), (5, 1, 1)] {
			let mut files = Files {
				own: 0,
				of_others: 0,
			};
			assert_eq!(take_files(&mut files, false, most), others, "{most}");
			assert_eq!(take_files(&mut files, true, most), own, "{most}");
			assert!(!files.has_room(10, false, most), "{most}");
		}
		let mut files = Files {
			own: 0,
			of_others: 0,
		};
		assert_eq!(take_files(&mut files, true, 100), 10);
		assert!(!files.has_room(10, false, 100));
	}
}
