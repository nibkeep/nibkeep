//! Starting other programs, each by its full path. A bare name, and an empty or relative entry
//! of the variable `PATH`, mean whatever lies in the folder that this program runs in, which may
//! be one that another device or another person filled. So the engine, `nib` and the apps start
//! programs through here, and Clippy refuses other ways.

use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Where a program is looked for that is not installed, so that starting it fails as starting
/// one that is not there does: a folder that only an administrator writes in.
#[cfg(windows)]
const NOWHERE: &str = r"C:\Windows\System32";
#[cfg(not(windows))]
const NOWHERE: &str = "/";

/// A command of the program at `path`, to give arguments to.
///
/// # Errors
///
/// Returns an error if `path` is not a full one.
#[expect(
	clippy::disallowed_methods,
	reason = "the one place that starts programs: by their full path"
)]
pub fn command(path: &Path) -> io::Result<Command> {
	if path.is_absolute() {
		return Ok(Command::new(path));
	}
	Err(io::Error::new(
		io::ErrorKind::InvalidInput,
		format!("{} is no full path of a program", path.display()),
	))
}

/// A command of the program named `name` that is installed here ([`find`]). One that is not
/// installed fails as it is started, with [`io::ErrorKind::NotFound`].
#[must_use]
#[expect(
	clippy::disallowed_methods,
	reason = "the one place that starts programs: by their full path"
)]
pub fn installed(name: &str) -> Command {
	let named = file_name(name);
	Command::new(find(name).unwrap_or_else(|| Path::new(NOWHERE).join(named)))
}

/// The program named `name` in the folders of the variable `PATH`, by its full path: in the
/// first folder that is named in full and holds it. Without the variable, in Unix's own.
#[must_use]
pub fn find(name: &str) -> Option<PathBuf> {
	let path = match std::env::var_os("PATH") {
		Some(path) => path,
		// Where the system looks if nothing says where to.
		None if cfg!(unix) => "/usr/bin:/bin".into(),
		None => return None,
	};
	find_in(&path, name)
}

/// The program named `name` in the folders of `path`, as the variable `PATH` lists them. An
/// empty or relative entry is passed over.
fn find_in(path: &OsStr, name: &str) -> Option<PathBuf> {
	let name = file_name(name);
	std::env::split_paths(path)
		.filter(|folder| folder.is_absolute())
		.map(|folder| folder.join(&name))
		.find(|path| is_program(path))
}

/// The name of the file of the program named `name`.
fn file_name(name: &str) -> String {
	format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

/// Whether a file can be started, as far as its mode tells.
fn is_program(path: &Path) -> bool {
	let Ok(metadata) = path.metadata() else {
		return false;
	};
	#[cfg(unix)]
	{
		use std::os::unix::fs::PermissionsExt as _;
		if metadata.permissions().mode() & 0o111 == 0 {
			return false;
		}
	}
	metadata.is_file()
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A folder of the test's own with a program named `name` in it.
	fn folder_with(test: &str, name: &str) -> PathBuf {
		let folder = std::env::temp_dir().join(format!("nibkeep-{test}-{}", std::process::id()));
		let program = folder.join(file_name(name));
		std::fs::create_dir_all(&folder).expect("makes a folder");
		std::fs::write(&program, "").expect("writes");
		#[cfg(unix)]
		{
			use std::os::unix::fs::PermissionsExt as _;
			let mode = std::fs::Permissions::from_mode(0o755);
			std::fs::set_permissions(&program, mode).expect("lets it start");
		}
		folder
	}

	#[test]
	fn a_program_is_never_found_in_the_folder_that_this_one_runs_in() {
		let folder = folder_with("programs", "claude");
		let path = |entries: &[PathBuf]| std::env::join_paths(entries).expect("a path");
		let found = find_in(&path(&[PathBuf::new(), folder.clone()]), "claude");
		assert_eq!(found, Some(folder.join(file_name("claude"))));

		// Even where it is there: this program, by a relative path to its folder, unless it is
		// on another drive.
		let here = std::env::current_dir().expect("a folder");
		let own = std::env::current_exe().expect("this program");
		let name = own.file_stem().and_then(OsStr::to_str).expect("a name");
		let top = here
			.ancestors()
			.last()
			.expect("the folder itself, at least");
		let own_folder = own.parent().expect("its folder");
		if let Ok(within) = own_folder.strip_prefix(top) {
			let up: PathBuf = here.ancestors().skip(1).map(|_| "..").collect();
			let relative = up.join(within);
			assert!(is_program(&relative.join(file_name(name))), "{relative:?}");
			assert_eq!(find_in(&path(&[relative]), name), None);
		}
		let _ = std::fs::remove_dir_all(&folder);
	}

	#[test]
	fn a_program_starts_by_its_full_path_alone() {
		for relative in ["nibsync", "./nibsync", "folder/nibsync", ""] {
			let refused = command(Path::new(relative)).expect_err("no full path");
			assert_eq!(refused.kind(), io::ErrorKind::InvalidInput, "{relative}");
		}
		let own = std::env::current_exe().expect("this program");
		assert_eq!(command(&own).expect("a full path").get_program(), &own);
	}

	#[test]
	fn a_program_that_is_not_installed_is_not_found() {
		let mut missing = installed("nibkeep-no-such-program");
		assert!(Path::new(missing.get_program()).is_absolute());
		let failed = missing.status().expect_err("nothing starts");
		assert_eq!(failed.kind(), io::ErrorKind::NotFound);
	}

	#[cfg(unix)]
	#[test]
	fn a_file_that_cannot_be_started_is_passed_over() {
		use std::os::unix::fs::PermissionsExt as _;
		let (first, second) = (folder_with("no-mode", "tool"), folder_with("mode", "tool"));
		let mode = std::fs::Permissions::from_mode(0o644);
		std::fs::set_permissions(first.join("tool"), mode).expect("sets its mode");
		let path = std::env::join_paths([&first, &second]).expect("a path");
		assert_eq!(find_in(&path, "tool"), Some(second.join("tool")));
		for folder in [first, second] {
			let _ = std::fs::remove_dir_all(folder);
		}
	}
}
