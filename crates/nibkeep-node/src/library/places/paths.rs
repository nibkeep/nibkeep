//! The paths in a place: relative to it, with `/` between folders, in Unicode's composed form
//! (NFC); never leaving it, and never naming the library's own folder or Git's, by any
//! spelling that Windows or macOS read as one of them ([technical design: places by commits]).
//! Git's own checks came to the same after folder names were used against it.
//!
//! [technical design: places by commits]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#155-places-by-commits

use std::path::{Component, Path};

use nibkeep_files::LONGEST_PATH;
use unicode_normalization::{UnicodeNormalization, is_nfc};

/// Whether a path is one that a place may hold, and so one that writing it may write:
/// relative, with `/` between its folders, in composed form, at most 4,096 bytes, with no
/// empty name, no `.` or `..`, no backslash, which Windows reads as a separator, no zero byte,
/// no name that any system reads as `.git` or `.nib`, the folders of Git and of the library,
/// and none that NibKeep gives what it writes for a while beside a file, a clone or a library,
/// which it may move or delete later by its name.
#[must_use]
pub fn is_safe_path(path: &str) -> bool {
	!path.is_empty()
		&& path.len() <= LONGEST_PATH
		&& is_nfc(path)
		&& path.split('/').all(is_safe_name)
}

/// Whether a name of a file or a folder may be in such a path, as [`is_safe_path`] says.
pub(crate) fn is_safe_name(name: &str) -> bool {
	is_one_name(name) && !is_reserved(name)
}

/// The name, beside a library's folder `.nib`, that an app gives that folder while it joins
/// another library in its place. No path of a place holds it ([`is_safe_path`]).
pub const REPLACED_LIBRARY: &str = ".nib.replaced";

/// Whether a name is one that some system reads as `.git`, as `.nib`, or as a name that
/// NibKeep gives what it writes for a while, as [`is_temporary`] says: compared without regard
/// to case, as Windows' and macOS's file systems compare names, with what Windows drops from
/// a name's end, dots and spaces, dropped, with what macOS ignores in names dropped, with
/// what follows a colon dropped, which on Windows names a stream of the file, and with
/// Windows' short names of them, as `GIT~1`.
pub(crate) fn is_reserved(name: &str) -> bool {
	let seen = as_systems_read(name);
	if seen == ".GIT" || seen == ".NIB" || seen == REPLACED_LIBRARY.to_uppercase() {
		return true;
	}
	// A short name, as Windows makes for names that do not fit 8.3: GIT~1, NIB~2, NIB~1.REP.
	let short = seen.strip_suffix(".REP").unwrap_or(&seen);
	["GIT~", "NIB~"].iter().any(|start| {
		short
			.strip_prefix(start)
			.is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_digit()))
	}) || is_temporary_as_read(&seen)
}

/// Whether a name is that of what NibKeep writes beside a copy or a clone before it puts it
/// in place, however spelled: `.nib-`, what it is, such as `tree`, `checkout` or `clone`, `-`
/// and sixteen hexadecimal digits. A crash may leave one behind, and NibKeep then moves it back
/// or deletes it by its name: so no name of a space's may be one.
pub(crate) fn is_temporary(name: &str) -> bool {
	is_temporary_as_read(&as_systems_read(name))
}

/// Whether a name, as [`as_systems_read`] gives it, is one that [`is_temporary`] says.
fn is_temporary_as_read(seen: &str) -> bool {
	seen.strip_prefix(".NIB-")
		.and_then(|rest| rest.split_once('-'))
		.is_some_and(|(what, digest)| {
			!what.is_empty()
				&& what.bytes().all(|byte| byte.is_ascii_uppercase())
				&& digest.len() == 16
				&& digest.bytes().all(|byte| byte.is_ascii_hexdigit())
		})
}

/// A name as the systems that read most names alike read it, in capitals: what of it tells
/// it from another there.
fn as_systems_read(name: &str) -> String {
	let before_stream = name.split(':').next().unwrap_or_default();
	let seen: String = before_stream
		.chars()
		.filter(|character| !is_ignored_by_macos(*character))
		.collect();
	seen.trim_end_matches(['.', ' ']).to_uppercase()
}

/// Whether macOS's file systems ignore a character in names, as HFS+ did: the joiners and
/// the marks of direction, which Git ignores too when it looks for `.git`.
fn is_ignored_by_macos(character: char) -> bool {
	matches!(
		character,
		'\u{200c}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{206a}'..='\u{206f}' | '\u{feff}'
	)
}

/// Whether `name`, as a space or another program states it, may be one name in a path on this
/// system: the only judge of that. Every path that is made of a stated name asks it first,
/// as joining one to a folder may lead out of the folder: on Windows, `C:notes` takes the place
/// of the whole path before it, and `notes.txt:hidden` is a part of the file `notes.txt`. On
/// Windows, it is one that [`fits_windows`]; elsewhere, any that is one name.
pub(crate) fn fits_this_system(name: &str) -> bool {
	is_one_name(name) && (!cfg!(windows) || fits_windows(name))
}

/// Whether a name is one in a path at all: not empty, not `.` or `..`, and with no separator
/// of any system's in it, nor a zero byte.
fn is_one_name(name: &str) -> bool {
	!name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\', '\0'])
}

/// Whether Windows takes a name for a file of that name, which it has written: without the
/// characters it forbids, such as a colon, by which it reads a drive or a part of a file,
/// without a dot or a space at its end, which it drops, and not a device's name, such as `CON`
/// or `NUL.txt`.
pub(crate) fn fits_windows(name: &str) -> bool {
	let device = name
		.split('.')
		.next()
		.unwrap_or_default()
		.trim_end()
		.to_ascii_uppercase();
	let numbered = |start: &str| {
		device.strip_prefix(start).is_some_and(|rest| {
			matches!(
				rest,
				"1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
			)
		})
	};
	is_one_name(name)
		&& !name.contains(['<', '>', ':', '"', '|', '?', '*'])
		&& !name.chars().any(char::is_control)
		&& !name.ends_with(['.', ' '])
		&& !matches!(
			device.as_str(),
			"CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
		)
		&& !numbered("COM")
		&& !numbered("LPT")
}

/// What the name starts with that a move gives a copy while it is aside, before sixteen
/// hexadecimal digits.
pub(crate) const ASIDE: &str = ".nib-tree-";

/// Whether a path in a place is one where a move puts a copy aside for a while: a reserved
/// name, which no space gives a file, in a folder that a place may hold.
pub(crate) fn is_aside(path: &str) -> bool {
	let (folder, name) = path.rsplit_once('/').unwrap_or(("", path));
	(folder.is_empty() || is_safe_path(folder)) && name.starts_with(ASIDE) && is_temporary(name)
}

/// The path in a place of a copy that a move put aside, at `relative` in it, if it is one.
pub(crate) fn relative_aside(relative: &Path) -> Option<String> {
	let name = relative.file_name()?.to_str()?;
	let path = match relative.parent() {
		Some(folder) if !folder.as_os_str().is_empty() => {
			format!("{}/{name}", relative_path(folder).ok()?)
		}
		_ => name.to_owned(),
	};
	is_aside(&path).then_some(path)
}

/// The path in a place of what is at `relative` in it, if its names are Unicode: in composed
/// form, with `/` between folders. `Err` says why it cannot be.
pub(crate) fn relative_path(relative: &Path) -> Result<String, &'static str> {
	let mut names = Vec::new();
	for component in relative.components() {
		let Component::Normal(name) = component else {
			return Err("it is not in the folder");
		};
		let name = name.to_str().ok_or("its name is not Unicode")?;
		names.push(name.nfc().collect::<String>());
	}
	let path = names.join("/");
	if path.is_empty() {
		return Err("it is the folder itself");
	}
	if path.split('/').any(|name| name.contains('\\')) {
		return Err("its name holds a backslash, which Windows reads as between folders");
	}
	if !is_safe_path(&path) {
		return Err("its path cannot be in a space");
	}
	Ok(path)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn names_of_git_and_the_library_are_reserved_however_spelled() {
		for reserved in [
			".git",
			".GIT",
			".gIt",
			".git.",
			".git...",
			".git ",
			".git. .",
			".git:stream",
			".git::$INDEX_ALLOCATION",
			"\u{200c}.git",
			".g\u{200d}it",
			".git\u{feff}",
			"git~1",
			"GIT~12",
			".g\u{131}t",
			".nib",
			".NIB",
			"nib~1",
			".nib.replaced",
			".Nib.Replaced.",
			"NIB~1.REP",
			".nib-tree-0123456789abcdef",
			".nib-checkout-0123456789abcdef",
			".nib-clone-0123456789abcdef",
			".NIB-Clone-0123456789ABCDEF",
			".nib-clone-0123456789abcdef. ",
			".ni\u{200d}b-clone-0123456789abcdef",
			".nib-clone-0123456789abcdef:stream",
		] {
			assert!(is_reserved(reserved), "{reserved:?}");
		}
		for allowed in [
			".gitignore",
			".github",
			".gitmodules",
			"git",
			".git-crypt",
			"git~",
			"git~a",
			".nibignore",
			".nibsecret",
			"nib",
			"a.git",
			".nib-settings.json",
			".nib-clone-",
			".nib-clone-0123456789abcde",
			".nib-clone-0123456789abcdefg",
			".nib--0123456789abcdef",
			".nib.toml",
			"nib-clone-0123456789abcdef",
		] {
			assert!(!is_reserved(allowed), "{allowed:?}");
		}
	}

	#[test]
	fn a_path_on_disk_becomes_a_tree_path_in_composed_form() {
		assert_eq!(
			relative_path(Path::new("docs/cafe\u{301}.md")),
			Ok("docs/caf\u{e9}.md".to_owned())
		);
		assert!(relative_path(Path::new("../a")).is_err());
		assert!(relative_path(Path::new("")).is_err());
		assert!(relative_path(Path::new("x/.git/config")).is_err());
		// What a move puts aside has a path of its own.
		let aside = "docs/.nib-tree-0123456789abcdef";
		assert!(relative_path(Path::new(aside)).is_err());
		assert_eq!(relative_aside(Path::new(aside)).as_deref(), Some(aside));
		for not_aside in ["docs/a.md", "docs/.nib-clone-0123456789abcdef", ".nib/x"] {
			assert_eq!(relative_aside(Path::new(not_aside)), None);
		}
		assert_eq!(
			relative_aside(Path::new(".git/.nib-tree-0123456789abcdef")),
			None
		);
		#[cfg(unix)]
		{
			use std::os::unix::ffi::OsStrExt;
			let not_unicode = std::ffi::OsStr::from_bytes(b"a\xff.txt");
			assert_eq!(
				relative_path(Path::new(not_unicode)),
				Err("its name is not Unicode")
			);
			assert!(relative_path(Path::new("a\\b.txt")).is_err());
		}
	}

	#[test]
	fn windows_takes_only_names_it_can_write() {
		let names = [
			"CON",
			"nul.txt",
			"NUL .txt",
			"aux.tar.gz",
			"com1",
			"COM\u{b9}",
			"LPT9.log",
			"conin$",
			"C:",
			"C:notes",
			"C:notes.txt",
			"a:b",
			"notes.txt:hidden",
			"notes.txt::$DATA",
			":notes",
			"a?",
			"a*",
			"a|b",
			"a<b",
			"a\"b",
			"a\tb",
			"end.",
			"end ",
			"...",
		];
		for name in names {
			assert!(!fits_windows(name), "{name}");
			assert_eq!(fits_this_system(name), !cfg!(windows), "{name}");
		}
		for name in ["", ".", "..", "a/b", r"a\b", r"\\host\share", "a\0"] {
			assert!(!fits_windows(name), "{name}");
			assert!(!fits_this_system(name), "{name}");
		}
		for name in [
			"CONSOLE", "com0", "com10", "notes.md", "lpt", ".hidden", " a", "nul2.txt",
		] {
			assert!(fits_windows(name), "{name}");
			assert!(fits_this_system(name), "{name}");
		}
	}
}
