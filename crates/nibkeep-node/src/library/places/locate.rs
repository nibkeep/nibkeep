//! Finding paths of a place on the disk: name by name, as each folder lists its names, with
//! neither links nor files on the way followed. A path in a place is in composed form, while a
//! name on the disk may be decomposed, as a Mac writes it, and a file system may compare names
//! without regard to case, so each name is matched as its folder lists it, exactly in composed
//! form ([technical design: places by commits]).
//!
//! [technical design: places by commits]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#155-places-by-commits

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use unicode_normalization::UnicodeNormalization;

use super::paths::{fits_this_system, is_aside, is_safe_path};
use super::state::{joined, split};

/// Where a path of a folder is on the disk, as far as the disk tells.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Located {
	/// There, at this path on the disk.
	Here(PathBuf),
	/// Not there: a name on the way is not in its folder, or is a file or a link where a
	/// folder would be, which is never gone through.
	Absent,
	/// The disk does not tell, such as when a folder on the way cannot be read: the path
	/// is not taken as gone.
	Unknown(String),
}

/// The names that folders hold, each folder listed once, by its names in composed form:
/// for looking up many paths at once.
#[derive(Debug, Default)]
pub(crate) struct Listings {
	folders: RefCell<BTreeMap<PathBuf, Result<Rc<Names>, String>>>,
	/// Folders that no path of a place reaches, such as the library's own, whatever its name,
	/// as full paths.
	apart: Vec<PathBuf>,
}

/// The names in a folder, by their composed form; a name that two hold is `None`.
type Names = BTreeMap<String, Option<OsString>>;

impl Listings {
	/// Listings that keep paths out of the folders `apart`.
	pub(crate) fn apart(apart: &[PathBuf]) -> Self {
		Self {
			folders: RefCell::default(),
			apart: apart.to_vec(),
		}
	}

	/// The names in `folder`, listed now or before.
	fn of(&self, folder: &Path) -> Result<Rc<Names>, String> {
		if let Some(listed) = self.folders.borrow().get(folder) {
			return listed.clone();
		}
		let listed = list(folder).map(Rc::new);
		self.folders
			.borrow_mut()
			.insert(folder.to_path_buf(), listed.clone());
		listed
	}
}

/// The names in a folder, by their composed form.
fn list(folder: &Path) -> Result<Names, String> {
	let mut names = Names::new();
	for entry in fs::read_dir(folder).map_err(|error| error.to_string())? {
		let on_disk = entry.map_err(|error| error.to_string())?.file_name();
		let Some(text) = on_disk.to_str() else {
			continue;
		};
		names
			.entry(text.nfc().collect())
			.and_modify(|twice| *twice = None)
			.or_insert(Some(on_disk));
	}
	Ok(names)
}

/// The name in `folder` that is `name` in composed form, exactly; `Err` if the folder cannot
/// be read, or holds two such names.
fn listed(listings: &Listings, folder: &Path, name: &str) -> Result<Option<OsString>, String> {
	match listings.of(folder)?.get(name) {
		None => Ok(None),
		Some(Some(on_disk)) => Ok(Some(on_disk.clone())),
		Some(None) => Err("two names of it are the same in composed form".to_owned()),
	}
}

/// Where the path `path` of the place `root` is on the disk, kept out of the folders `apart`.
pub(crate) fn located(root: &Path, path: &str, apart: &[PathBuf]) -> Located {
	located_in(&Listings::apart(apart), root, path)
}

/// Where the path `path` of the place `root` is on the disk, with the folders listed in
/// `listings`, as the disk was when they were first listed.
pub(crate) fn located_in(listings: &Listings, root: &Path, path: &str) -> Located {
	if !is_safe_path(path) && !is_aside(path) {
		return Located::Absent;
	}
	// The inside of a Git repository is Git's: a folder neither writes nor deletes there.
	if holds_git(listings, root) {
		return Located::Unknown("the folder itself holds a Git repository".to_owned());
	}
	let names: Vec<&str> = path.split('/').collect();
	let mut at = root.to_path_buf();
	for (position, name) in names.iter().enumerate() {
		let on_disk = match listed(listings, &at, name) {
			Ok(Some(on_disk)) => on_disk,
			Ok(None) => return Located::Absent,
			Err(why) => return Located::Unknown(why),
		};
		at.push(on_disk);
		if listings.apart.iter().any(|apart| at.starts_with(apart)) {
			return Located::Unknown("it is in the library's own folder".to_owned());
		}
		if position + 1 < names.len() {
			match fs::symlink_metadata(&at) {
				Ok(metadata) if metadata.is_dir() => {}
				Ok(_) => return Located::Absent,
				Err(error) if error.kind() == io::ErrorKind::NotFound => return Located::Absent,
				Err(error) => return Located::Unknown(error.to_string()),
			}
			if holds_git(listings, &at) {
				return Located::Unknown("it is inside a Git repository".to_owned());
			}
		}
	}
	Located::Here(at)
}

/// Whether a folder holds a Git repository, as its listing tells: a `.git`, or what a bare
/// repository holds, `HEAD`, `objects` and `refs`.
pub(crate) fn holds_git(listings: &Listings, folder: &Path) -> bool {
	let has = |name: &str| listed(listings, folder, name).is_ok_and(|found| found.is_some());
	has(".git") || (has("HEAD") && has("objects") && has("refs"))
}

/// Why a new file or folder cannot go at a path of a place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Blocked {
	/// Something is there, or a file is where a folder on the way would be.
	Taken,
	/// The way goes through a link, a folder on it cannot be read, or the path is no path a
	/// place may hold.
	Unsafe,
	/// A name in the path is none that this system can write, as it would read another path in
	/// it ([`fits_this_system`]).
	Unwritable,
}

/// Why nothing was written or moved where something else is.
pub(crate) const IN_ITS_PLACE: &str = "something is in its place";

impl Blocked {
	/// Why, in words for the person, of a path that is skipped.
	pub(crate) const fn why(self) -> &'static str {
		match self {
			Self::Taken => IN_ITS_PLACE,
			Self::Unsafe => "its way goes through a link, or into the library",
			Self::Unwritable => "this system cannot write its name",
		}
	}
}

/// Where a new file or folder at the path `path` of the place `root` goes on the disk: the
/// folders on the way that are there, by their names on the disk, each a folder and no link,
/// and the rest as the path names them, if this system can write them; never in the folders
/// `apart`.
pub(crate) fn place_for_new(
	root: &Path,
	path: &str,
	apart: &[PathBuf],
) -> Result<PathBuf, Blocked> {
	let (folder, name) = split(path);
	let (_, mut places) = places_for_new(root, (folder, &[name]), apart)?;
	places.pop().unwrap_or(Err(Blocked::Unsafe))
}

/// Where new files with these names in the folder at the path `folder` of a place go, each as
/// [`place_for_new`] says, with the folder: its way is checked, and its names are read, once.
pub(crate) fn places_for_new(
	root: &Path,
	(folder, names): (&str, &[&str]),
	apart: &[PathBuf],
) -> Result<(PathBuf, Vec<Result<PathBuf, Blocked>>), Blocked> {
	let listings = Listings::apart(apart);
	if holds_git(&listings, root) {
		return Err(Blocked::Unsafe);
	}
	let mut at = root.to_path_buf();
	let mut made = false;
	for name in folder.split('/').filter(|name| !name.is_empty()) {
		if !is_safe_path(name) {
			return Err(Blocked::Unsafe);
		}
		if !fits_this_system(name) {
			return Err(Blocked::Unwritable);
		}
		if made {
			at.push(name);
			continue;
		}
		if let Some(on_disk) = listed(&listings, &at, name).map_err(|_| Blocked::Unsafe)? {
			at.push(on_disk);
			let metadata = fs::symlink_metadata(&at).map_err(|_| Blocked::Unsafe)?;
			if metadata.file_type().is_symlink() {
				return Err(Blocked::Unsafe);
			}
			if !metadata.is_dir() {
				return Err(Blocked::Taken);
			}
			// The inside of a Git repository is Git's: a folder records it as a reference,
			// and writes nothing there.
			if holds_git(&listings, &at) {
				return Err(Blocked::Unsafe);
			}
		} else {
			at.push(name);
			// What a file system that ignores case finds by another spelling is in the way.
			if fs::symlink_metadata(&at).is_ok() {
				return Err(Blocked::Taken);
			}
			made = true;
		}
	}
	let place = |name: &&str| {
		if !is_safe_path(&joined(folder, name)) {
			return Err(Blocked::Unsafe);
		}
		if !fits_this_system(name) {
			return Err(Blocked::Unwritable);
		}
		if !made
			&& listed(&listings, &at, name)
				.map_err(|_| Blocked::Unsafe)?
				.is_some()
		{
			return Err(Blocked::Taken);
		}
		let at = at.join(name);
		if apart.iter().any(|apart| at.starts_with(apart)) {
			return Err(Blocked::Unsafe);
		}
		if fs::symlink_metadata(&at).is_ok() {
			return Err(Blocked::Taken);
		}
		Ok(at)
	};
	let places = names.iter().map(place).collect();
	Ok((at, places))
}

/// Whether the way from `root` to `at`, in it, still goes through folders alone, and no link
/// came in place of one since it was checked.
pub(crate) fn goes_through_folders(root: &Path, at: &Path) -> bool {
	at.starts_with(root)
		&& at
			.ancestors()
			.skip(1)
			.take_while(|folder| *folder != root)
			.all(|folder| fs::symlink_metadata(folder).is_ok_and(|metadata| metadata.is_dir()))
}

/// Where the path `to` of the folder at `root` is, if it only spells the last name of the path
/// `from` in other case, and the file system, which ignores case, finds the copy at `from`
/// by it: no other copy can be there, so a rename to it replaces nothing.
pub(crate) fn respelled(
	root: &Path,
	(from, to): (&str, &str),
	apart: &[PathBuf],
) -> Option<PathBuf> {
	let split = |path| str::rsplit_once(path, '/').unwrap_or(("", path));
	let ((from_folder, was), (to_folder, becomes)) = (split(from), split(to));
	let lowered = becomes.to_lowercase();
	if from_folder != to_folder || was == becomes || was.to_lowercase() != lowered {
		return None;
	}
	let Located::Here(source) = located(root, from, apart) else {
		return None;
	};
	let folder = source.parent()?;
	let names = list(folder).ok()?;
	let mut alike = names.keys().filter(|name| name.to_lowercase() == lowered);
	let alone = alike.next().is_some_and(|name| name == was) && alike.next().is_none();
	let target = folder.join(becomes);
	(alone && fs::symlink_metadata(&target).is_ok()).then_some(target)
}

#[cfg(test)]
mod tests {
	use super::*;

	fn folder(name: &str) -> PathBuf {
		let name = format!("nibkeep-node-{name}-{}", std::process::id());
		nibkeep_testkit::empty_directory(std::env::temp_dir(), &name)
	}

	#[test]
	fn a_decomposed_name_on_the_disk_is_found_by_its_composed_path() {
		let root = folder("locate decomposed");
		fs::create_dir(root.join("cafe\u{301}")).expect("makes a folder");
		fs::write(root.join("cafe\u{301}/menu.txt"), "").expect("writes");
		assert_eq!(
			located(&root, "caf\u{e9}/menu.txt", &[]),
			Located::Here(root.join("cafe\u{301}/menu.txt"))
		);
		assert_eq!(located(&root, "caf\u{e9}/other.txt", &[]), Located::Absent);
		assert_eq!(
			place_for_new(&root, "caf\u{e9}/new/x.txt", &[]),
			Ok(root.join("cafe\u{301}/new/x.txt"))
		);
	}

	#[test]
	fn what_is_outside_a_place_is_not_reached_through_its_folders() {
		let root = folder("locate outside");
		fs::create_dir(root.join("in")).expect("makes a folder");
		assert!(goes_through_folders(&root, &root.join("a.txt")));
		assert!(goes_through_folders(&root, &root.join("in/a.txt")));
		assert!(!goes_through_folders(&root, &root.join("not there/a.txt")));
		assert!(!goes_through_folders(&root.join("in"), &root.join("a.txt")));
		assert!(!goes_through_folders(&root, Path::new("C:a.txt")));
		assert!(!goes_through_folders(&root, &std::env::temp_dir()));
	}

	#[test]
	fn a_name_that_this_system_reads_as_another_path_is_never_joined() {
		let root = folder("locate other systems");
		fs::write(root.join("notes.txt"), "").expect("writes");
		fs::create_dir(root.join("in")).expect("makes a folder");
		for path in [
			"C:new.txt",
			"C:new/a.txt",
			"in/C:new.txt",
			"new/C:new/a.txt",
			"notes.txt:hidden",
			"NUL.txt",
			"end.",
		] {
			let place = place_for_new(&root, path, &[]);
			if cfg!(windows) {
				assert_eq!(place, Err(Blocked::Unwritable), "{path}");
			} else {
				assert_eq!(place, Ok(root.join(path)), "{path}");
			}
		}
	}

	#[test]
	fn names_match_exactly_and_nothing_is_gone_through() {
		let root = folder("locate exactly");
		fs::create_dir(root.join("Docs")).expect("makes a folder");
		fs::write(root.join("Docs/a.txt"), "").expect("writes");
		fs::write(root.join("file"), "").expect("writes");
		assert_eq!(located(&root, "docs/a.txt", &[]), Located::Absent);
		assert_eq!(located(&root, "file/a.txt", &[]), Located::Absent);
		assert_eq!(place_for_new(&root, "file/a.txt", &[]), Err(Blocked::Taken));
		assert_eq!(place_for_new(&root, "Docs/a.txt", &[]), Err(Blocked::Taken));
		#[cfg(unix)]
		{
			let outside = folder("locate exactly, outside");
			std::os::unix::fs::symlink(&outside, root.join("link")).expect("links");
			assert_eq!(located(&root, "link/a.txt", &[]), Located::Absent);
			assert_eq!(
				place_for_new(&root, "link/a.txt", &[]),
				Err(Blocked::Unsafe)
			);
			assert_eq!(
				located(&root, "link", &[]),
				Located::Here(root.join("link"))
			);
		}
	}
}
