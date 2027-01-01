//! A rename that replaces nothing, by `MoveFileExW` without `MOVEFILE_REPLACE_EXISTING`:
//! Rust's own rename always asks Windows to replace, a file by a folder too.

use std::io;
use std::os::windows::ffi::OsStrExt as _;
use std::path::{Component, Path, Prefix, absolute};

use windows_sys::Win32::Storage::FileSystem::MoveFileExW;

/// Renames the file, link or folder at `from` to `to`, in one step, if nothing is at `to`,
/// not even a link to nowhere or an empty folder. A new spelling of its own name in other
/// case is free. Like Rust's rename, it takes paths longer than 260 characters, renames a
/// link rather than its target, and never moves to another volume.
///
/// # Errors
///
/// [`io::ErrorKind::AlreadyExists`] if something is at `to`, and what Windows says if it
/// cannot rename, such as while another program holds the file, or a file in the folder.
pub fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
	let (from, to) = (verbatim(from)?, verbatim(to)?);
	// SAFETY: both end in a NUL, the only one in them, up to which the call reads them, and
	// both outlive the call, which writes to neither.
	let done = unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) };
	if done == 0 {
		return Err(io::Error::last_os_error());
	}
	Ok(())
}

/// A path in full as `\\?\` spells it, which Windows takes however long, with a NUL at its
/// end.
pub(crate) fn verbatim(path: &Path) -> io::Result<Vec<u16>> {
	let full = absolute(path)?;
	let mut name: Vec<u16> = full.as_os_str().encode_wide().collect();
	if name.contains(&0) {
		return Err(io::ErrorKind::InvalidInput.into());
	}
	if let Some(Component::Prefix(prefix)) = full.components().next() {
		match prefix.kind() {
			Prefix::Disk(_) => {
				name.splice(..0, r"\\?\".encode_utf16());
			}
			// \\server\share is \\?\UNC\server\share.
			Prefix::UNC(..) => {
				name.splice(..1, r"\\?\UNC".encode_utf16());
			}
			_ => {}
		}
	}
	name.push(0);
	Ok(name)
}

#[cfg(test)]
mod tests {
	use std::fs;
	use std::path::PathBuf;

	use super::*;

	/// A new folder of the test `name`.
	fn folder(name: &str) -> PathBuf {
		let folder = std::env::temp_dir().join(format!(
			"nibkeep-drives-rename-{name}-{}",
			std::process::id()
		));
		let _ = fs::remove_dir_all(&folder);
		fs::create_dir_all(&folder).expect("makes a folder");
		folder
	}

	fn spelled(path: &str) -> String {
		let mut name = verbatim(Path::new(path)).expect("a full path");
		assert_eq!(name.pop(), Some(0));
		String::from_utf16(&name).expect("Unicode")
	}

	#[test]
	fn a_path_is_spelled_in_full_however_it_was_given() {
		assert_eq!(spelled(r"C:\a/b\..\c.txt"), r"\\?\C:\a\c.txt");
		assert_eq!(spelled(r"\\server\share\a"), r"\\?\UNC\server\share\a");
		assert_eq!(spelled(r"\\?\C:\a"), r"\\?\C:\a");
		assert!(verbatim(Path::new("a\0b")).is_err());
	}

	#[test]
	fn a_long_path_and_other_case_are_renamed_and_nothing_is_replaced() {
		let folder = folder("long");
		let mut deep = folder.clone();
		for _ in 0..6 {
			deep.push("a folder with a name of fifty characters or about so");
		}
		fs::create_dir_all(&deep).expect("makes folders");
		let (one, other) = (deep.join("one.txt"), deep.join("other.txt"));
		fs::write(&one, "one").expect("writes");
		fs::write(&other, "other").expect("writes");
		let refused = rename_new(&one, &other).expect_err("taken");
		assert_eq!(refused.kind(), io::ErrorKind::AlreadyExists);
		assert_eq!(fs::read_to_string(&one).expect("reads"), "one");
		assert_eq!(fs::read_to_string(&other).expect("reads"), "other");
		fs::remove_file(&other).expect("deletes");
		rename_new(&one, &other).expect("renames");
		rename_new(&other, &deep.join("OTHER.txt")).expect("renames to other case");
		let names: Vec<_> = fs::read_dir(&deep)
			.expect("lists")
			.map(|entry| entry.expect("an entry").file_name())
			.collect();
		assert_eq!(names, ["OTHER.txt"]);
		let _ = fs::remove_dir_all(&folder);
	}
}
