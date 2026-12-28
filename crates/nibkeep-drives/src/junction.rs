//! A link to a folder that takes no right that a user lacks: a *junction*, which
//! `FSCTL_SET_REPARSE_POINT` makes of an empty folder. A symbolic link takes a right that only
//! administrators have, unless the computer is set up for developers.

use std::fs::{self, OpenOptions};
use std::io;
use std::os::windows::ffi::OsStrExt as _;
use std::os::windows::fs::OpenOptionsExt as _;
use std::os::windows::io::AsRawHandle as _;
use std::path::{Component, Path, Prefix};
use std::ptr;

use windows_sys::Win32::Foundation::GENERIC_WRITE;
use windows_sys::Win32::Storage::FileSystem::{
	FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::FSCTL_SET_REPARSE_POINT;

/// The tag of a junction, `IO_REPARSE_TAG_MOUNT_POINT`.
const MOUNT_POINT: u32 = 0xa000_0003;

/// Makes a junction at `at`, where nothing is, that leads to the folder `to`, by its full path
/// on a local drive.
///
/// # Errors
///
/// `Unsupported` if `to` is no full path on a drive with a letter, and what Windows says if
/// something is at `at`, or its drive holds no junctions, as with FAT and exFAT.
pub fn link_to_folder(at: &Path, to: &Path) -> io::Result<()> {
	let answer = junction_to(to)?;
	fs::create_dir(at)?;
	let made = set(at, &answer);
	if made.is_err() {
		let _ = fs::remove_dir(at);
	}
	made
}

/// What makes an empty folder a junction to `to`: a `REPARSE_DATA_BUFFER`, with the path for
/// Windows and the one to show.
fn junction_to(to: &Path) -> io::Result<Vec<u8>> {
	let mut components = to.components();
	let on_a_drive = matches!(components.next(), Some(Component::Prefix(prefix))
		if matches!(prefix.kind(), Prefix::Disk(_)))
		&& components.next() == Some(Component::RootDir);
	if !on_a_drive {
		return Err(io::Error::new(
			io::ErrorKind::Unsupported,
			"a junction leads to a local drive only",
		));
	}
	let shown: Vec<u16> = to.as_os_str().encode_wide().collect();
	let named: Vec<u16> = r"\??\"
		.encode_utf16()
		.chain(shown.iter().copied())
		.collect();
	let length = |units: usize| {
		u16::try_from(units * 2).map_err(|_| io::Error::from(io::ErrorKind::InvalidFilename))
	};
	// Both paths, each with a zero after it, behind the four lengths and offsets.
	let data = length(4 + named.len() + 1 + shown.len() + 1)?;
	let header = [
		data,
		0,
		0,
		length(named.len())?,
		length(named.len() + 1)?,
		length(shown.len())?,
	];
	let units = (header.into_iter())
		.chain(named)
		.chain([0])
		.chain(shown)
		.chain([0]);
	Ok((MOUNT_POINT.to_le_bytes().into_iter())
		.chain(units.flat_map(u16::to_le_bytes))
		.collect())
}

fn set(at: &Path, junction: &[u8]) -> io::Result<()> {
	let folder = OpenOptions::new()
		.access_mode(GENERIC_WRITE)
		.custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
		.open(at)?;
	let length = u32::try_from(junction.len()).map_err(io::Error::other)?;
	let mut answered = 0;
	// SAFETY: the handle is `folder`'s, open while it lives; `junction` holds `length` bytes, and
	// `answered` lives through the call, which is not overlapped and keeps no pointer.
	let done = unsafe {
		DeviceIoControl(
			folder.as_raw_handle(),
			FSCTL_SET_REPARSE_POINT,
			junction.as_ptr().cast(),
			length,
			ptr::null_mut(),
			0,
			&raw mut answered,
			ptr::null_mut(),
		)
	};
	if done == 0 {
		return Err(io::Error::last_os_error());
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_junction_leads_to_its_folder_and_goes_without_it() {
		let folder =
			std::env::temp_dir().join(format!("nibkeep-drives-junction-{}", std::process::id()));
		let _ = fs::remove_dir_all(&folder);
		let to = folder.join("där är den");
		fs::create_dir_all(&to).expect("makes a folder");
		fs::write(to.join("a.txt"), "a").expect("writes");
		let at = folder.join("link");
		link_to_folder(&at, &to).expect("links");
		assert_eq!(fs::read(at.join("a.txt")).expect("reads"), b"a");
		assert_eq!(fs::read_link(&at).expect("reads the link"), to);
		let metadata = fs::symlink_metadata(&at).expect("is there");
		assert!(metadata.is_symlink() && !metadata.is_dir());
		// Nothing is replaced, and nothing is left where none can be made.
		assert!(link_to_folder(&at, &to).is_err());
		let other = folder.join("other");
		for nowhere in [r"..\there", r"\\server\share\there", r"\there"] {
			assert!(
				link_to_folder(&other, Path::new(nowhere)).is_err(),
				"{nowhere}"
			);
			assert!(!other.exists());
		}
		fs::remove_dir(&at).expect("removes the link");
		assert_eq!(fs::read(to.join("a.txt")).expect("reads"), b"a");
		fs::remove_dir_all(&folder).expect("removes");
	}
}
