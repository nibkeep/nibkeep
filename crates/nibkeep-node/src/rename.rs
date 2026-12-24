//! Renaming a file, a link or a folder to a place that must be free, in one step of the
//! system's, so that what another program puts there after NibKeep looked is never replaced
//! ([technical design: places by commits]).
//!
//! [technical design: places by commits]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#155-places-by-commits

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

/// Renames what is at `from` to `to`, on the same file system, if nothing is at `to`, not
/// even a link to nowhere or an empty folder. A link is renamed, not its target. On a file
/// system that cannot refuse to replace, or on Android, it looks whether the place is free
/// first, then renames.
///
/// # Errors
///
/// [`io::ErrorKind::AlreadyExists`] if something is at `to`, and what the system says if it
/// cannot rename.
pub(crate) fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
	arrive(to);
	match in_one_step(from, to) {
		Err(error) if error.kind() == io::ErrorKind::Unsupported => {}
		done => return done,
	}
	if fs::symlink_metadata(to).is_ok() {
		return Err(io::ErrorKind::AlreadyExists.into());
	}
	fs::rename(from, to)
}

/// Renames a folder just written, as [`rename_new`] does: where Windows refuses because a
/// program holds a file in it, as a virus scanner does with new files, it tries again for
/// ten seconds.
///
/// # Errors
///
/// As [`rename_new`].
pub(crate) fn rename_new_folder(from: &Path, to: &Path) -> io::Result<()> {
	rename_new_within(from, to, Duration::from_secs(10))
}

/// Renames a file, a link or a folder of a place, as [`rename_new`] does, and tries again as
/// [`rename_new_folder`] does, for two seconds: a person who works in the folder waits for it.
///
/// # Errors
///
/// As [`rename_new`].
pub(crate) fn rename_new_soon(from: &Path, to: &Path) -> io::Result<()> {
	rename_new_within(from, to, Duration::from_secs(2))
}

/// Renames as [`rename_new`] does, and where Windows refuses because a program holds a file
/// in a folder, tries again for as long as `within` says.
fn rename_new_within(from: &Path, to: &Path, within: Duration) -> io::Result<()> {
	#[cfg(windows)]
	{
		use std::time::Instant;
		// ERROR_ACCESS_DENIED, for a file held in the folder, and ERROR_SHARING_VIOLATION.
		const HELD: [Option<i32>; 2] = [Some(5), Some(32)];
		let until = Instant::now() + within;
		loop {
			match rename_new(from, to) {
				Err(error) if HELD.contains(&error.raw_os_error()) && Instant::now() < until => {
					std::thread::sleep(Duration::from_millis(50));
				}
				done => return done,
			}
		}
	}
	#[cfg(not(windows))]
	{
		let _ = within;
		rename_new(from, to)
	}
}

/// The system's own rename that replaces nothing; [`io::ErrorKind::Unsupported`] where the
/// system or the file system has none.
#[cfg(windows)]
fn in_one_step(from: &Path, to: &Path) -> io::Result<()> {
	nibkeep_drives::rename_new(from, to)
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
fn in_one_step(from: &Path, to: &Path) -> io::Result<()> {
	use rustix::fs::{CWD, RenameFlags, renameat_with};
	use rustix::io::Errno;
	match renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE) {
		// Linux says EINVAL for a file system that does not know the flag.
		Err(error)
			if [Errno::INVAL, Errno::NOSYS, Errno::NOTSUP, Errno::OPNOTSUPP].contains(&error) =>
		{
			Err(io::ErrorKind::Unsupported.into())
		}
		done => Ok(done?),
	}
}

/// Android before version 11 ends an app that makes a system call it does not know, as
/// `renameat2` is there.
#[cfg(not(any(windows, target_os = "linux", target_vendor = "apple")))]
fn in_one_step(_: &Path, _: &Path) -> io::Result<()> {
	Err(io::ErrorKind::Unsupported.into())
}

/// What runs right before something is put at a place, by the place.
type Arrival = (PathBuf, Box<dyn FnOnce() + Send>);

/// What [`before_placing_at`] was given and has not run yet.
static ARRIVALS: Mutex<Vec<Arrival>> = Mutex::new(Vec::new());

/// Runs `arrives` once, right before something is next renamed to `place`, or written there,
/// after NibKeep found the place free: for tests, in which another program puts something
/// there, or in place of a folder on the way.
#[doc(hidden)]
pub fn before_placing_at(place: &Path, arrives: impl FnOnce() + Send + 'static) {
	ARRIVALS
		.lock()
		.unwrap_or_else(PoisonError::into_inner)
		.push((place.to_owned(), Box::new(arrives)));
}

/// Runs what [`before_placing_at`] was given for `place`.
pub(crate) fn arrive(place: &Path) {
	let arrives = {
		let mut all = ARRIVALS.lock().unwrap_or_else(PoisonError::into_inner);
		all.iter()
			.position(|(awaited, _)| awaited == place)
			.map(|at| all.remove(at).1)
	};
	if let Some(arrives) = arrives {
		arrives();
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn folder(name: &str) -> PathBuf {
		let name = format!("nibkeep-node-rename-{name}-{}", std::process::id());
		nibkeep_testkit::empty_directory(std::env::temp_dir(), &name)
	}

	#[test]
	fn nothing_is_replaced_whatever_is_renamed_and_whatever_is_there() {
		let root = folder("onto");
		fs::write(root.join("file"), "file").expect("writes");
		fs::create_dir(root.join("folder")).expect("makes a folder");
		fs::write(root.join("folder/in it"), "in it").expect("writes");
		fs::write(root.join("a file"), "there").expect("writes");
		fs::create_dir(root.join("an empty folder")).expect("makes a folder");
		#[cfg(unix)]
		std::os::unix::fs::symlink("nowhere", root.join("a link")).expect("links");
		let taken: &[&str] = if cfg!(unix) {
			&["a file", "an empty folder", "a link"]
		} else {
			&["a file", "an empty folder"]
		};
		for from in ["file", "folder"] {
			for onto in taken {
				let refused = rename_new(&root.join(from), &root.join(onto)).expect_err("taken");
				assert_eq!(
					refused.kind(),
					io::ErrorKind::AlreadyExists,
					"{from} onto {onto}"
				);
			}
		}
		assert_eq!(
			fs::read_to_string(root.join("a file")).expect("reads"),
			"there"
		);
		rename_new(&root.join("file"), &root.join("new file")).expect("renames a file");
		rename_new_folder(&root.join("folder"), &root.join("new folder")).expect("renames");
		assert_eq!(
			fs::read_to_string(root.join("new file")).expect("reads"),
			"file"
		);
		assert!(root.join("new folder/in it").exists());
		let _ = fs::remove_dir_all(&root);
	}

	#[cfg(windows)]
	#[test]
	fn a_folder_waits_for_the_program_that_holds_a_file_in_it() {
		let root = folder("held");
		fs::create_dir(root.join("folder")).expect("makes a folder");
		fs::write(root.join("folder/new"), "new").expect("writes");
		let held = fs::File::open(root.join("folder/new")).expect("opens");
		let refused = rename_new(&root.join("folder"), &root.join("place")).expect_err("held");
		assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied);
		let scanner = std::thread::spawn(move || {
			std::thread::sleep(std::time::Duration::from_millis(300));
			drop(held);
		});
		rename_new_folder(&root.join("folder"), &root.join("place")).expect("renames in the end");
		scanner.join().expect("ends");
		assert!(root.join("place/new").exists());
		let _ = fs::remove_dir_all(&root);
	}
}
