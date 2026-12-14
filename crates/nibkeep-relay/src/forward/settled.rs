//! What the relay takes of a file that a person or a tool writes while it looks: only what
//! it found twice in a row.

/// What the relay takes of a file, or of a pair of files: only what it found twice in a
/// row, so that a file caught while it is written, as empty or cut short, is not taken.
#[derive(Debug)]
pub(super) struct Settled<T> {
	/// What it took last.
	taken: T,
	/// What it found last, if that differs from what it took.
	found: Option<T>,
}

impl<T: PartialEq> Settled<T> {
	/// What it took when it started.
	pub(super) fn new(taken: T) -> Self {
		Self { taken, found: None }
	}

	/// Whether to take what it found now: the same as the time before, and not what it
	/// took last.
	pub(super) fn take(&mut self, now: T) -> bool {
		if now == self.taken {
			self.found = None;
			return false;
		}
		if self.found.as_ref() == Some(&now) {
			self.found = None;
			self.taken = now;
			return true;
		}
		self.found = Some(now);
		false
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_file_is_taken_once_it_reads_the_same_twice() {
		let mut settled = Settled::new(Ok("a"));
		assert!(!settled.take(Ok("a")));
		// Caught while it is written: empty, then cut short, then whole.
		assert!(!settled.take(Ok("")));
		assert!(!settled.take(Ok("a\nb")));
		assert!(!settled.take(Ok("a\nb\nc")));
		assert!(settled.take(Ok("a\nb\nc")));
		assert!(!settled.take(Ok("a\nb\nc")));
		// Gone for a moment and back as it was: nothing to take.
		assert!(!settled.take(Err("gone")));
		assert!(!settled.take(Ok("a\nb\nc")));
		assert!(!settled.take(Ok("a\nb\nc")));
		// Gone for good.
		assert!(!settled.take(Err("gone")));
		assert!(settled.take(Err("gone")));
	}
}
