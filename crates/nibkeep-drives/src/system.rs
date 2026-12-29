//! Windows' own folder of programs, by `GetSystemDirectoryW`.

use std::ffi::OsString;
use std::io;
use std::os::windows::ffi::OsStringExt as _;
use std::path::PathBuf;

use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;

/// The most characters that a path takes, with its NUL.
const LONGEST: usize = 32_768;

/// The folder that holds Windows' own programs, such as `C:\Windows\System32`, as Windows
/// itself says it, whatever the environment does. What NibKeep runs of Windows, it names in full
/// by it: a bare name may find another program of that name, such as in the current folder.
///
/// # Errors
///
/// What Windows says if it cannot tell.
pub fn system_folder() -> io::Result<PathBuf> {
	let mut path = vec![0_u16; LONGEST];
	let room = u32::try_from(path.len()).map_err(io::Error::other)?;
	// SAFETY: `path` holds `room` characters, of which the call writes at most that many, and it
	// keeps no pointer to them.
	let length = unsafe { GetSystemDirectoryW(path.as_mut_ptr(), room) };
	if length == 0 {
		return Err(io::Error::last_os_error());
	}
	// Without its NUL, or the room that it would need, if that is more than there is.
	let length = usize::try_from(length).map_err(io::Error::other)?;
	let written = path.get(..length).ok_or(io::ErrorKind::InvalidData)?;
	Ok(PathBuf::from(OsString::from_wide(written)))
}

#[cfg(test)]
mod tests {
	use super::system_folder;

	#[test]
	fn windows_own_programs_are_in_its_folder() {
		let folder = system_folder().expect("Windows says it");
		assert!(folder.is_absolute(), "{}", folder.display());
		for program in ["cmd.exe", "netsh.exe"] {
			assert!(folder.join(program).is_file(), "{program}");
		}
	}
}
