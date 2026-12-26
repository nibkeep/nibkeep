//! Hearing that something changed in a folder, by `FindFirstChangeNotificationW`: Windows tells
//! that something did, and not what, so nothing is lost however much changes at once.

use std::io;
use std::os::windows::ffi::OsStrExt as _;
use std::path::Path;
use std::time::Duration;

use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::Storage::FileSystem::{
	FILE_NOTIFY_CHANGE, FILE_NOTIFY_CHANGE_ATTRIBUTES, FILE_NOTIFY_CHANGE_DIR_NAME,
	FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE,
	FindCloseChangeNotification, FindFirstChangeNotificationW, FindNextChangeNotification,
};
use windows_sys::Win32::System::Threading::WaitForSingleObject;

/// Hears that something changed in a folder, at any depth: a file or a folder made, renamed or
/// deleted, or a file written.
///
/// The folder may still be renamed or deleted meanwhile, but not the ones it is in, as Windows
/// renames none with something open in it.
#[derive(Debug)]
pub struct FolderWatch {
	/// What Windows signals once something changed since it was asked last.
	handle: HANDLE,
}

// SAFETY: the handle is a number that any thread of the process may use, and only this value has
// it, until it closes it once.
unsafe impl Send for FolderWatch {}

impl FolderWatch {
	/// Begins to listen to the folder at `path`.
	///
	/// # Errors
	///
	/// What Windows says if no folder is there, or if its file system tells nothing.
	pub fn new(path: &Path) -> io::Result<Self> {
		Self::hearing(
			path,
			FILE_NOTIFY_CHANGE_FILE_NAME
				| FILE_NOTIFY_CHANGE_DIR_NAME
				| FILE_NOTIFY_CHANGE_SIZE
				| FILE_NOTIFY_CHANGE_LAST_WRITE,
		)
	}

	/// Begins to listen to the folder at `path` for what [`FolderWatch::new`] hears, and for
	/// marks on files, such as that the person keeps one always on this device.
	///
	/// # Errors
	///
	/// As [`FolderWatch::new`].
	pub fn with_marks(path: &Path) -> io::Result<Self> {
		Self::hearing(
			path,
			FILE_NOTIFY_CHANGE_FILE_NAME
				| FILE_NOTIFY_CHANGE_DIR_NAME
				| FILE_NOTIFY_CHANGE_SIZE
				| FILE_NOTIFY_CHANGE_LAST_WRITE
				| FILE_NOTIFY_CHANGE_ATTRIBUTES,
		)
	}

	fn hearing(path: &Path, changes: FILE_NOTIFY_CHANGE) -> io::Result<Self> {
		let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
		// SAFETY: `path` ends in a zero and lives through the call, which keeps no pointer.
		let handle = unsafe { FindFirstChangeNotificationW(path.as_ptr(), 1, changes) };
		if handle == INVALID_HANDLE_VALUE || handle.is_null() {
			return Err(io::Error::last_os_error());
		}
		Ok(Self { handle })
	}

	/// Whether something changed since this was last asked, or since the beginning, waiting for
	/// it for at most `wait`.
	///
	/// # Errors
	///
	/// What Windows says if it tells no more, as when the drive is gone.
	pub fn changed(&self, wait: Duration) -> io::Result<bool> {
		let millis = u32::try_from(wait.as_millis()).unwrap_or(u32::MAX - 1);
		// SAFETY: the handle is open while `self` lives.
		match unsafe { WaitForSingleObject(self.handle, millis) } {
			WAIT_TIMEOUT => Ok(false),
			WAIT_OBJECT_0 => {
				// What changes between the two calls is told by the next signal.
				// SAFETY: as above.
				if unsafe { FindNextChangeNotification(self.handle) } == 0 {
					return Err(io::Error::last_os_error());
				}
				Ok(true)
			}
			_ => Err(io::Error::last_os_error()),
		}
	}
}

impl Drop for FolderWatch {
	fn drop(&mut self) {
		// SAFETY: opened by `new`, and closed nowhere else.
		unsafe { FindCloseChangeNotification(self.handle) };
	}
}

#[cfg(test)]
mod tests {
	use std::fs;

	use super::*;

	const SOON: Duration = Duration::from_secs(5);

	#[test]
	fn a_mark_on_a_file_is_heard_only_if_asked_for() {
		let folder =
			std::env::temp_dir().join(format!("nibkeep-drives-marks-{}", std::process::id()));
		let _ = fs::remove_dir_all(&folder);
		fs::create_dir_all(folder.join("in")).expect("makes the folders");
		let file = folder.join("in/a.txt");
		fs::write(&file, "a").expect("writes");
		let (plain, marks) = (
			FolderWatch::new(&folder).expect("listens"),
			FolderWatch::with_marks(&folder).expect("listens"),
		);
		for watch in [&plain, &marks] {
			while watch.changed(Duration::from_millis(300)).expect("asks") {}
		}
		let mut permissions = fs::metadata(&file).expect("a file").permissions();
		permissions.set_readonly(true);
		fs::set_permissions(&file, permissions.clone()).expect("marks it");
		assert!(marks.changed(SOON).expect("asks"));
		assert!(!plain.changed(Duration::from_millis(300)).expect("asks"));
		drop((plain, marks));
		#[expect(
			clippy::permissions_set_readonly_false,
			reason = "this is Windows, where it lets the file be deleted"
		)]
		permissions.set_readonly(false);
		fs::set_permissions(&file, permissions).expect("unmarks it");
		fs::remove_dir_all(&folder).expect("cleans up");
	}

	#[test]
	fn a_change_at_any_depth_is_heard_and_reading_is_none() {
		let folder =
			std::env::temp_dir().join(format!("nibkeep-drives-watch-{}", std::process::id()));
		let _ = fs::remove_dir_all(&folder);
		fs::create_dir_all(folder.join("in/deep")).expect("makes the folders");
		fs::write(folder.join("in/deep/a.txt"), "a").expect("writes");
		let watch = FolderWatch::new(&folder).expect("listens");
		// What Windows still had to tell of the folders just made.
		while watch.changed(Duration::from_millis(300)).expect("asks") {}
		fs::read(folder.join("in/deep/a.txt")).expect("reads");
		assert!(!watch.changed(Duration::from_millis(300)).expect("asks"));
		for change in 0..4 {
			let file = folder.join("in/deep/a.txt");
			let to = folder.join("in/b.txt");
			match change {
				0 => fs::write(file, "longer").expect("writes"),
				1 => fs::rename(file, to).expect("renames"),
				2 => fs::create_dir(folder.join("in/new")).expect("makes a folder"),
				_ => fs::remove_file(to).expect("deletes"),
			}
			assert!(watch.changed(SOON).expect("asks"), "change {change}");
			while watch.changed(Duration::from_millis(300)).expect("asks") {}
		}
		// It keeps nobody from renaming the folder.
		let renamed = folder.with_extension("renamed");
		fs::rename(&folder, &renamed).expect("renames the folder");
		drop(watch);
		fs::remove_dir_all(&renamed).expect("cleans up");
		assert!(FolderWatch::new(&folder).is_err(), "no folder is there");
	}
}
