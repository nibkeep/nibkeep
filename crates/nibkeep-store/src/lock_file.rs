//! A file that is opened to be locked, and that lets go of its lock when it goes.

use std::fs::File;
use std::ops::Deref;

/// A file that a program opened to lock it, whichever way: its lock goes when this does.
///
/// Closing a file does not always let go of its lock at once. On Linux, a process that another
/// thread starts at that moment holds a copy of every open file until it runs its own program,
/// and the lock belongs to the open file, not to one of its copies. For some milliseconds the
/// file then seems to be locked by another program. Letting go of the lock counts for every
/// copy.
#[derive(Debug)]
pub struct LockFile(File);

impl LockFile {
	/// Of an open file, locked or not.
	#[must_use]
	pub const fn new(file: File) -> Self {
		Self(file)
	}
}

impl Deref for LockFile {
	type Target = File;

	fn deref(&self) -> &File {
		&self.0
	}
}

impl Drop for LockFile {
	fn drop(&mut self) {
		let _ = self.0.unlock();
	}
}

#[cfg(test)]
mod tests {
	use std::fs::OpenOptions;
	use std::path::Path;

	use super::*;

	fn open(path: &Path) -> LockFile {
		let file = OpenOptions::new()
			.write(true)
			.create(true)
			.truncate(false)
			.open(path)
			.expect("opens");
		LockFile::new(file)
	}

	#[test]
	fn a_lock_goes_with_its_file_though_a_copy_of_that_stays_open() {
		let folder = nibkeep_testkit::empty_directory(
			std::env::temp_dir(),
			&format!("nibkeep-lock-file-{}", std::process::id()),
		);
		let path = folder.join("lock");
		let held = open(&path);
		held.lock().expect("locks");
		// What a process that another thread starts has, until it runs its own program.
		let copy = held.try_clone().expect("copies");
		assert!(open(&path).try_lock().is_err());
		drop(held);
		open(&path).try_lock().expect("nobody holds it");
		// Neither is one let go of that only failed to be locked.
		let held = open(&path);
		held.lock_shared().expect("locks");
		assert!(open(&path).try_lock().is_err());
		assert!(open(&path).try_lock().is_err());
		drop(copy);
	}
}
