//! Taking the lock on a file that others may hold for a moment.

use std::fs::{File, TryLockError};
use std::io;
use std::time::{Duration, Instant};

/// How long to try for a lock that another may hold only for a moment: a program that looks
/// whether anyone holds it, or a process that this program starts, which on Unix has the
/// program's open files, and so their locks, until it runs a program of its own.
const MOMENT: Duration = Duration::from_millis(50);

/// How long to wait between two tries.
const BETWEEN: Duration = Duration::from_millis(5);

/// Takes the lock on a file alone, unless another holds it for more than a moment: whether it
/// did.
pub(crate) fn take_alone(file: &File) -> io::Result<bool> {
	take_alone_within(file, MOMENT)
}

fn take_alone_within(file: &File, patience: Duration) -> io::Result<bool> {
	let tried = Instant::now();
	loop {
		match file.try_lock() {
			Ok(()) => return Ok(true),
			Err(TryLockError::WouldBlock) if tried.elapsed() >= patience => return Ok(false),
			Err(TryLockError::WouldBlock) => std::thread::sleep(BETWEEN),
			Err(TryLockError::Error(error)) => return Err(error),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_lock_held_for_a_moment_is_taken_and_one_held_on_is_not() {
		let folder = nibkeep_testkit::empty_directory(std::env::temp_dir(), "a lock");
		let open = || {
			File::options()
				.create(true)
				.truncate(false)
				.write(true)
				.open(folder.join("lock"))
				.expect("opens")
		};
		let (held, other) = (open(), open());
		assert!(take_alone(&held).expect("locks"));
		assert!(!take_alone(&other).expect("tries"), "held on");
		std::thread::scope(|scope| {
			scope.spawn(|| {
				std::thread::sleep(Duration::from_millis(20));
				held.unlock().expect("lets go");
			});
			assert!(take_alone_within(&other, Duration::from_secs(30)).expect("locks"));
		});
	}
}
