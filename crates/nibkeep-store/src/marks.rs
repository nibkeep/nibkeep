//! Marks: small files beside a space's or a replica's, by which programs tell each other that
//! something waits.

use std::fs::{self, File};
use std::io::{self, Write as _};
use std::path::Path;

/// Puts a mark that says only that it is there, unless it is already.
pub(crate) fn put(path: &Path) -> io::Result<()> {
	match File::create_new(path) {
		Err(error) if error.kind() != io::ErrorKind::AlreadyExists => Err(error),
		_ => Ok(()),
	}
}

/// Puts a mark that says `says` in the place of any other, whole: written beside it, and
/// renamed there.
pub(crate) fn replace(path: &Path, says: &[u8]) -> io::Result<()> {
	let mut name = path.file_name().unwrap_or_default().to_owned();
	name.push(format!(".{}.tmp", std::process::id()));
	let written = path.with_file_name(name);
	// What a write cut short left.
	let _ = fs::remove_file(&written);
	let put = File::create_new(&written)
		.and_then(|mut file| file.write_all(says))
		.and_then(|()| fs::rename(&written, path));
	if put.is_err() {
		let _ = fs::remove_file(&written);
	}
	put
}
