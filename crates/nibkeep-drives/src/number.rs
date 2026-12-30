//! What a file system knows of a file or a folder, by `GetFileInformationByHandleEx`, and
//! Rust's standard library gives only in its unstable parts: its number and the volume it is
//! on, and when it last changed.

use std::fs::{File, OpenOptions};
use std::io;
use std::mem::size_of;
use std::os::windows::fs::OpenOptionsExt as _;
use std::os::windows::io::AsRawHandle as _;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Storage::FileSystem::{
	FILE_BASIC_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO,
	FILE_INFO_BY_HANDLE_CLASS, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FileBasicInfo,
	FileIdInfo, GetFileInformationByHandleEx,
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
	Ok(file_identity(&open(path)?)?.1)
}

/// When the file, link or folder at `path` last changed in anything, its content, its name or
/// its attributes, as NTFS notes by itself. A program that gives a file it wrote its old
/// modification time back does not set this back. It needs no right to read the file, waits
/// for no program that holds it, and fetches nothing from a cloud.
///
/// # Errors
///
/// What Windows says if nothing is there, and an error if the volume does not say it, as FAT
/// does not.
pub fn changed_at(path: &Path) -> io::Result<SystemTime> {
	/// From 1601, where Windows counts from, to 1970, in units of 100 nanoseconds.
	const TO_1970: i64 = 116_444_736_000_000_000;
	let info = FILE_BASIC_INFO::default();
	let told = ask(&open(path)?, FileBasicInfo, info)?.ChangeTime;
	(told.checked_sub(TO_1970))
		.and_then(|units| u64::try_from(units).ok())
		.and_then(|units| units.checked_mul(100))
		.and_then(|nanos| UNIX_EPOCH.checked_add(Duration::from_nanos(nanos)))
		.ok_or_else(|| io::Error::other("the volume does not say when the file changed"))
}

/// Opens what is at `path` itself, only to ask of it.
fn open(path: &Path) -> io::Result<File> {
	OpenOptions::new()
		.access_mode(0)
		.share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
		.custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
		.open(path)
}

/// Which file, link or folder is open: the serial number of its volume, and its number there,
/// as [`file_number`] gives it. It is that of what was opened, whatever is at its path since.
///
/// # Errors
///
/// What Windows says if the volume gives its files no lasting number, as FAT and exFAT do not.
pub fn file_identity(file: &File) -> io::Result<(u64, u128)> {
	let info = ask(file, FileIdInfo, FILE_ID_INFO::default())?;
	let number = u128::from_le_bytes(info.FileId.Identifier);
	Ok((info.VolumeSerialNumber, number))
}

/// What Windows answers of an open file, written over `info`.
fn ask<T: Asked>(file: &File, class: FILE_INFO_BY_HANDLE_CLASS, mut info: T) -> io::Result<T> {
	let length = u32::try_from(size_of::<T>()).map_err(io::Error::other)?;
	// SAFETY: the handle is `file`'s, open while it lives; `info` holds `length` bytes, of which
	// the call writes no more, and is of numbers alone, so whatever it writes is one; the call
	// keeps no pointer.
	let done = unsafe {
		GetFileInformationByHandleEx(file.as_raw_handle(), class, (&raw mut info).cast(), length)
	};
	if done == 0 {
		return Err(io::Error::last_os_error());
	}
	Ok(info)
}

/// What [`ask`] may have written over: structures of numbers alone.
trait Asked {}

impl Asked for FILE_BASIC_INFO {}

impl Asked for FILE_ID_INFO {}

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
	fn an_edit_that_keeps_a_file_s_time_shows_in_when_it_changed() {
		let folder =
			std::env::temp_dir().join(format!("nibkeep-drives-changed-{}", std::process::id()));
		let _ = fs::remove_dir_all(&folder);
		fs::create_dir_all(&folder).expect("makes a folder");
		let path = folder.join("one.txt");
		let before = SystemTime::now() - Duration::from_secs(2);
		fs::write(&path, "one").expect("writes");
		let written = changed_at(&path).expect("says when");
		assert!(written > before && written < before + Duration::from_secs(600));
		let modified = |path: &Path| fs::metadata(path).and_then(|file| file.modified());
		let was = modified(&path).expect("a time");
		std::thread::sleep(Duration::from_millis(50));
		fs::write(&path, "two").expect("writes");
		(File::options().write(true).open(&path))
			.and_then(|file| file.set_modified(was))
			.expect("sets its time back");
		assert_eq!(modified(&path).expect("a time"), was);
		assert!(changed_at(&path).expect("says when") > written);
		assert!(changed_at(&folder.join("none.txt")).is_err());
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
