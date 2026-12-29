//! The number by which a file system knows a file or a folder, and the volume it is on, by
//! `GetFileInformationByHandleEx` with `FileIdInfo`: Rust's standard library gives it only
//! in its unstable parts.

use std::fs::{File, OpenOptions};
use std::io;
use std::mem::size_of;
use std::os::windows::fs::OpenOptionsExt as _;
use std::os::windows::io::AsRawHandle as _;
use std::path::Path;

use windows_sys::Win32::Storage::FileSystem::{
	FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO, FILE_SHARE_DELETE,
	FILE_SHARE_READ, FILE_SHARE_WRITE, FileIdInfo, GetFileInformationByHandleEx,
};

/// The number of the file, link or folder at `path` on its volume, which it keeps when it is
/// renamed, moved on the volume or written to, and which NTFS gives to no other for as long as
/// the volume lives. A link's is its own, not that of what it points to. It needs no right to
/// read the file, waits for no program that holds it, and fetches nothing from a cloud.
///
/// # Errors
///
/// What Windows says if nothing is there, or if the volume gives its files no lasting number,
/// as FAT and exFAT do not.
pub fn file_number(path: &Path) -> io::Result<u128> {
	let file = OpenOptions::new()
		.access_mode(0)
		.share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
		.custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
		.open(path)?;
	Ok(file_identity(&file)?.1)
}

/// Which file, link or folder is open: the serial number of its volume, and its number there,
/// as [`file_number`] gives it. It is that of what was opened, whatever is at its path since.
///
/// # Errors
///
/// What Windows says if the volume gives its files no lasting number, as FAT and exFAT do not.
pub fn file_identity(file: &File) -> io::Result<(u64, u128)> {
	let mut info = FILE_ID_INFO::default();
	let length = u32::try_from(size_of::<FILE_ID_INFO>()).map_err(io::Error::other)?;
	// SAFETY: the handle is `file`'s, open while it lives; `info` is a `FILE_ID_INFO`, which is
	// what the class asked for writes, and holds `length` bytes; the call keeps no pointer.
	let done = unsafe {
		GetFileInformationByHandleEx(
			file.as_raw_handle(),
			FileIdInfo,
			(&raw mut info).cast(),
			length,
		)
	};
	if done == 0 {
		return Err(io::Error::last_os_error());
	}
	let number = u128::from_le_bytes(info.FileId.Identifier);
	Ok((info.VolumeSerialNumber, number))
}

#[cfg(test)]
mod tests {
	use std::fs;

	use super::*;

	#[test]
	fn an_open_file_is_told_from_the_one_that_took_its_place() {
		let folder =
			std::env::temp_dir().join(format!("nibkeep-drives-identity-{}", std::process::id()));
		let _ = fs::remove_dir_all(&folder);
		fs::create_dir_all(&folder).expect("makes a folder");
		let (one, other) = (folder.join("one.txt"), folder.join("other.txt"));
		fs::write(&one, "one").expect("writes");
		fs::write(&other, "one").expect("writes");
		let open = |path: &Path| File::open(path).expect("opens");
		let identity = |file: &File| file_identity(file).expect("an identity");
		let was = open(&one);
		let of_one = identity(&was);
		assert_eq!(identity(&open(&one)), of_one);
		assert_eq!(file_number(&one).expect("a number"), of_one.1);
		fs::rename(&one, folder.join("moved.txt")).expect("moves");
		fs::rename(&other, &one).expect("moves");
		assert_eq!(identity(&was), of_one);
		assert_ne!(identity(&open(&one)), of_one);
		assert_eq!(identity(&open(&one)).0, of_one.0);
		drop(was);
		let _ = fs::remove_dir_all(&folder);
	}

	#[test]
	fn a_number_stays_with_its_file_and_folder_through_renames() {
		let folder =
			std::env::temp_dir().join(format!("nibkeep-drives-number-{}", std::process::id()));
		let _ = fs::remove_dir_all(&folder);
		fs::create_dir_all(folder.join("a")).expect("makes a folder");
		fs::write(folder.join("a/one.txt"), "one").expect("writes");
		fs::write(folder.join("a/other.txt"), "one").expect("writes");
		let number = |path: &str| file_number(&folder.join(path)).expect("a number");
		let (of_folder, of_file) = (number("a"), number("a/one.txt"));
		assert_ne!(of_file, number("a/other.txt"));
		assert_ne!(of_file, of_folder);
		// While another program holds it, too.
		let held = fs::File::open(folder.join("a/one.txt")).expect("opens");
		assert_eq!(number("a/one.txt"), of_file);
		drop(held);
		fs::rename(folder.join("a"), folder.join("b")).expect("renames");
		fs::rename(folder.join("b/one.txt"), folder.join("two.txt")).expect("moves");
		fs::write(folder.join("two.txt"), "edited").expect("writes");
		assert_eq!(number("b"), of_folder);
		assert_eq!(number("two.txt"), of_file);
		assert!(file_number(&folder.join("a")).is_err());
		let _ = fs::remove_dir_all(&folder);
	}
}
