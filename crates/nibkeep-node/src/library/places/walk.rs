//! Reading a place: what its commits take, with what `.nibignore` files name left
//! out, and always the library's folder, every `.git`, the inside of a folder that holds a
//! Git repository, and the copies that NibKeep wrote there for other reasons
//! ([technical design: places by commits]). Links are never followed.
//!
//! [technical design: places by commits]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#155-places-by-commits

use std::collections::{BTreeMap, BTreeSet, btree_map};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use ignore::WalkBuilder;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use nibkeep_base::{Hash, Hasher};

use super::on_demand::{content_away, is_away};
use super::pace::Turn;
use super::paths::{is_reserved, is_temporary, relative_aside, relative_path};
use super::patterns;

/// The name of the files that say what commits leave out.
pub(crate) const NIBIGNORE: &str = ".nibignore";

/// What is at a path of a place.
#[derive(Clone, Debug)]
pub(crate) struct Found {
	/// Where it is on the disk.
	pub(crate) on_disk: PathBuf,
	/// A file, or a link and its target.
	pub(crate) kind: FoundKind,
	/// Its size in bytes; of a link, 0.
	pub(crate) size: u64,
	/// When it was last changed, as the file system says, in nanoseconds since 1970.
	pub(crate) modified: Option<i64>,
	/// Whether it is executable, where the system says.
	pub(crate) executable: Option<bool>,
	/// Which file it is, where the system says, by which what is at its path later is checked
	/// to be it, and not what a link put in its place. On Windows, the lists of a folder do not
	/// say it ([`glance`]).
	pub(crate) identity: Option<Identity>,
	/// Whether its content is not all on the disk, as of a file on demand
	/// ([`on_demand`](super::on_demand)).
	pub(crate) away: bool,
}

#[cfg(test)]
impl Found {
	/// An empty file at no path, for tests of what is told without reading it.
	pub(crate) fn nowhere() -> Self {
		Self {
			on_disk: PathBuf::new(),
			kind: FoundKind::File,
			size: 0,
			modified: None,
			executable: None,
			identity: None,
			away: false,
		}
	}
}

/// Which file a file is: its device and its inode on Unix, and on Windows the serial number of
/// its volume and the file's number there.
pub(crate) type Identity = (u64, u128);

/// A file or a link.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FoundKind {
	/// A file.
	File,
	/// A symbolic link, with its target.
	Link(String),
}

/// What a place holds that its commits may take.
#[derive(Debug, Default)]
pub(crate) struct Walked {
	/// What it holds, by path in the place.
	pub(crate) found: BTreeMap<String, Found>,
	/// What it holds that a commit cannot take, with why.
	pub(crate) skipped: Vec<(String, String)>,
	/// The folders that hold Git repositories, by path in the place.
	pub(crate) repositories: Vec<String>,
	/// The folders it went into, by path in the place, each with its full path, which
	/// [`ignored`] does not list.
	pub(crate) folders: BTreeMap<String, PathBuf>,
	/// The hidden folders that clones are made in, on the disk: of one that runs, or that was
	/// stopped.
	pub(crate) clones: Vec<PathBuf>,
	/// The copies that NibKeep wrote or put beside their places, by path in the folder, which
	/// only something that was cut short leaves.
	pub(crate) aside: BTreeSet<String>,
}

/// What a walk meets and leaves out, on the disk.
#[derive(Debug, Default)]
struct Met {
	repositories: Vec<PathBuf>,
	clones: Vec<PathBuf>,
	aside: Vec<PathBuf>,
}

/// What a walk of a place leaves out whatever `.nibignore` files say: the paths that
/// NibKeep wrote there for other reasons, by path in the folder, and the folders apart, full
/// paths.
#[derive(Clone)]
struct Apart {
	root: PathBuf,
	left_out: Arc<BTreeSet<String>>,
	folders: Vec<PathBuf>,
}

impl Apart {
	fn new(root: &Path, left_out: &BTreeSet<String>, folders: &[PathBuf]) -> Self {
		Self {
			root: root.to_path_buf(),
			left_out: Arc::new(left_out.clone()),
			folders: folders.to_vec(),
		}
	}

	/// Whether a walk leaves out what is at `entry`, in the place, whatever `.nibignore` files
	/// say: what NibKeep writes, the folders apart and the paths left out, every `.git`, a
	/// bare repository, and a folder that holds a Git repository, which goes into `met`, as a
	/// folder that a clone is made in does.
	fn leaves_out(&self, entry: &ignore::DirEntry, met: Option<&std::sync::Mutex<Met>>) -> bool {
		let name = entry.file_name().to_string_lossy();
		let is_folder = entry.file_type().is_some_and(|kind| kind.is_dir());
		if is_reserved(&name) {
			if let Some(Ok(mut met)) = met.map(std::sync::Mutex::lock) {
				let path = entry.path().to_path_buf();
				if is_folder && name.starts_with(".nib-clone-") {
					met.clones.push(path);
				} else if !is_folder && is_temporary(&name) {
					met.aside.push(path);
				}
			}
			return true;
		}
		if self.folders.iter().any(|apart| entry.path() == apart) {
			return true;
		}
		let left_out = entry
			.path()
			.strip_prefix(&self.root)
			.ok()
			.and_then(|relative| relative_path(relative).ok())
			.is_some_and(|path| self.left_out.contains(&path));
		if left_out {
			return true;
		}
		// A folder that holds a Git repository, in a `.git` folder or file, is recorded as a
		// reference, not file by file.
		if is_folder && fs::symlink_metadata(entry.path().join(".git")).is_ok() {
			if let Some(Ok(mut met)) = met.map(std::sync::Mutex::lock) {
				met.repositories.push(entry.path().to_path_buf());
			}
			return true;
		}
		// A bare repository is Git's own folder: neither its files nor a reference.
		is_folder && is_bare(entry.path())
	}
}

/// What the `.nibignore` files say of the folders that a walk is in, from the place itself
/// down.
struct Ignoring(Vec<Gitignore>);

impl Ignoring {
	/// What a walk of the place `root` begins with.
	fn new(root: &Path) -> Self {
		Self(vec![nibignore_of(root)])
	}

	/// Whether they leave out what is at `entry`, to which the walk comes next: whether the
	/// last line that names it, of the nearest file with one, does.
	fn leaves_out(&mut self, entry: &ignore::DirEntry) -> bool {
		// The place is no folder deep, and holds what is one deep.
		self.0.truncate(entry.depth());
		let is_folder = entry.file_type().is_some_and(|kind| kind.is_dir());
		(self.0.iter().rev())
			.map(|names| names.matched(entry.path(), is_folder))
			.find(|said| !said.is_none())
			.is_some_and(|said| said.is_ignore())
	}

	/// Takes in what the file in the folder at `entry` says, which the walk goes into.
	fn enter(&mut self, entry: &ignore::DirEntry) {
		if entry.file_type().is_some_and(|kind| kind.is_dir()) {
			self.0.push(nibignore_of(entry.path()));
		}
	}
}

/// What the `.nibignore` file in a folder names: nothing where it has none that reads.
fn nibignore_of(folder: &Path) -> Gitignore {
	let path = folder.join(NIBIGNORE);
	// Not what waits for another program to write it, such as a pipe.
	if !fs::metadata(&path).is_ok_and(|metadata| metadata.is_file()) {
		return Gitignore::empty();
	}
	let bytes = fs::read(&path).unwrap_or_default();
	let mut names = GitignoreBuilder::new(folder);
	// As Git compares names where it makes a repository on these systems.
	let _ = names.case_insensitive(cfg!(any(windows, target_os = "macos")));
	for line in patterns::lines(&String::from_utf8_lossy(&bytes)) {
		patterns::add(&mut names, line);
	}
	names.build().unwrap_or_else(|_| Gitignore::empty())
}

/// A walk of the place `root` that never follows a link, and reads no ignore files: none of
/// Git's, nor the crate's own `.ignore`, nor those of folders above the place.
fn walker(root: &Path) -> WalkBuilder {
	let mut walker = WalkBuilder::new(root);
	walker
		.standard_filters(false)
		.hidden(false)
		.parents(false)
		.ignore(false)
		.git_ignore(false)
		.git_global(false)
		.git_exclude(false)
		.require_git(false)
		.follow_links(false);
	walker
}

/// Reads the place at `root`: what its commits may take, left out what the
/// `.nibignore` files name and what is always left out, the paths `left_out`, which NibKeep
/// wrote there for other reasons, and the folders `apart`, full paths, such as the library's
/// own, whatever its name.
pub(crate) fn walk(root: &Path, left_out: &BTreeSet<String>, apart: &[PathBuf]) -> Walked {
	walk_looking(root, (left_out, apart), |entry| look(entry.path()))
}

/// Walks the place at `root` as [`walk`] does, but takes what its folders list of each file
/// where they list its size and time, as on Windows, rather than open every file. A listing may
/// lag behind a file that a program keeps open, or that has several names.
pub(crate) fn glance(root: &Path, left_out: &BTreeSet<String>, apart: &[PathBuf]) -> Walked {
	walk_looking(root, (left_out, apart), |entry| {
		let is_listed = cfg!(windows) && entry.file_type().is_some_and(|kind| kind.is_file());
		match is_listed.then(|| entry.metadata()) {
			Some(Ok(metadata)) => Ok(found_file(entry.path(), &metadata)),
			_ => look(entry.path()),
		}
	})
}

fn walk_looking(
	root: &Path,
	(left_out, apart): (&BTreeSet<String>, &[PathBuf]),
	look: impl Fn(&ignore::DirEntry) -> Result<Found, String>,
) -> Walked {
	let filter = Apart::new(root, left_out, apart);
	let met = Arc::new(std::sync::Mutex::new(Met::default()));
	let filter_met = Arc::clone(&met);
	let ignoring = std::sync::Mutex::new(Ignoring::new(root));
	let entries = walker(root)
		.filter_entry(move |entry| {
			if entry.depth() == 0 {
				return true;
			}
			let mut ignoring = ignoring.lock().unwrap_or_else(PoisonError::into_inner);
			let stays = !ignoring.leaves_out(entry) && !filter.leaves_out(entry, Some(&filter_met));
			if stays {
				ignoring.enter(entry);
			}
			stays
		})
		.build();
	let mut walked = Walked::default();
	for entry in entries {
		let entry = match entry {
			Ok(entry) => entry,
			Err(error) => {
				let path = error_path(&error)
					.and_then(|path| path.strip_prefix(root).ok())
					.map_or_else(String::new, |path| path.to_string_lossy().into_owned());
				walked.skipped.push((path, error.to_string()));
				continue;
			}
		};
		if entry.depth() == 0 {
			continue;
		}
		let Some(kind) = entry.file_type() else {
			continue;
		};
		let relative = entry.path().strip_prefix(root).unwrap_or(entry.path());
		if kind.is_dir() {
			if let Ok(path) = relative_path(relative) {
				walked.folders.insert(path, entry.path().to_path_buf());
			}
			continue;
		}
		let path = match relative_path(relative) {
			Ok(path) => path,
			Err(why) => {
				let shown = relative.to_string_lossy().into_owned();
				walked.skipped.push((shown, why.to_owned()));
				continue;
			}
		};
		match (look(&entry), walked.found.entry(path)) {
			(Ok(found), btree_map::Entry::Vacant(vacant)) => {
				vacant.insert(found);
			}
			(Ok(_), btree_map::Entry::Occupied(occupied)) => {
				let why = "another name of it is the same in composed form".to_owned();
				walked.skipped.push((occupied.key().clone(), why));
			}
			(Err(why), entry) => walked.skipped.push((entry.key().clone(), why)),
		}
	}
	let met = met
		.lock()
		.map_or_default(|mut met| std::mem::take(&mut *met));
	walked.clones = met.clones;
	let in_folder = |met: &PathBuf| relative_path(met.strip_prefix(root).ok()?).ok();
	walked.repositories = met.repositories.iter().filter_map(in_folder).collect();
	walked.repositories.sort();
	walked.aside = (met.aside.iter())
		.filter_map(|met| relative_aside(met.strip_prefix(root).ok()?))
		.collect();
	walked
}

/// What the `.nibignore` files leave out of the place `root`, by path in it, sorted: a folder
/// left out whole as one path ending in `/`, without what it holds, and a file as its path.
/// `folders` are the folders that [`walk`] went into, with the same `left_out` and `apart`;
/// `taken` says whether a file is no such path, as one that the walk found or the space holds.
pub(crate) fn ignored(
	root: &Path,
	(left_out, apart): (&BTreeSet<String>, &[PathBuf]),
	folders: &BTreeMap<String, PathBuf>,
	taken: &dyn Fn(&str) -> bool,
) -> Vec<String> {
	let filter = Apart::new(root, left_out, apart);
	let entered = Arc::new(folders.clone());
	let ignored = Arc::new(std::sync::Mutex::new(Vec::new()));
	let filter_ignored = Arc::clone(&ignored);
	let entries = walker(root)
		.filter_entry(move |entry| {
			if entry.depth() == 0 {
				return true;
			}
			if filter.leaves_out(entry, None) {
				return false;
			}
			if !entry.file_type().is_some_and(|kind| kind.is_dir()) {
				return true;
			}
			let Some(path) = entry
				.path()
				.strip_prefix(&filter.root)
				.ok()
				.and_then(|relative| relative_path(relative).ok())
			else {
				return false;
			};
			if entered.contains_key(&path) {
				return true;
			}
			if let Ok(mut ignored) = filter_ignored.lock() {
				ignored.push(format!("{path}/"));
			}
			false
		})
		.build();
	let mut files = Vec::new();
	for entry in entries.flatten() {
		if entry.depth() == 0 || entry.file_type().is_none_or(|kind| kind.is_dir()) {
			continue;
		}
		let relative = entry.path().strip_prefix(root).unwrap_or(entry.path());
		if let Ok(path) = relative_path(relative)
			&& !taken(&path)
		{
			files.push(path);
		}
	}
	let mut ignored = ignored
		.lock()
		.map_or_default(|mut found| std::mem::take(&mut *found));
	ignored.extend(files);
	ignored.sort();
	ignored
}

/// Whether a folder is a bare Git repository: it holds `HEAD`, `objects` and `refs`.
pub(crate) fn is_bare(folder: &Path) -> bool {
	fs::symlink_metadata(folder.join("HEAD")).is_ok_and(|metadata| metadata.is_file())
		&& fs::symlink_metadata(folder.join("objects")).is_ok_and(|metadata| metadata.is_dir())
		&& fs::symlink_metadata(folder.join("refs")).is_ok_and(|metadata| metadata.is_dir())
}

/// Whether a file's name says that a program keeps it only for a while, or for itself: an
/// editor's lock or swap file, a download that is not finished, a program's temporary file, and
/// what Windows and macOS write into folders. A live place records none of these, as nobody
/// there says what to record ([specification: places]).
///
/// [specification: places]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/files.md#9-places
pub(super) fn is_passing(name: &str) -> bool {
	let name = name.to_lowercase();
	["~$", ".~lock.", ".#"]
		.iter()
		.any(|start| name.starts_with(start))
		|| [".tmp", ".crdownload", ".part", ".partial"]
			.iter()
			.any(|end| name.ends_with(end))
		|| (name.starts_with('.') && [".swp", ".swo"].iter().any(|end| name.ends_with(end)))
		|| ["desktop.ini", "thumbs.db", ".ds_store"].contains(&name.as_str())
}

/// What is at `on_disk`, without following a link: a file or a link, with its size, time
/// and executable bit, or why it is neither.
pub(crate) fn look(on_disk: &Path) -> Result<Found, String> {
	let (metadata, identity) = told_of(on_disk).map_err(|error| error.to_string())?;
	let kind = if metadata.file_type().is_symlink() {
		let target = fs::read_link(on_disk).map_err(|error| error.to_string())?;
		let target = target
			.to_str()
			.ok_or_else(|| "its target is not Unicode".to_owned())?;
		// Windows writes targets with backslashes.
		let target = if cfg!(windows) {
			target.replace('\\', "/")
		} else {
			target.to_owned()
		};
		FoundKind::Link(target)
	} else if metadata.is_file() {
		FoundKind::File
	} else {
		return Err("it is not a file, a folder or a link".to_owned());
	};
	Ok(Found {
		on_disk: on_disk.to_path_buf(),
		size: if kind == FoundKind::File {
			metadata.len()
		} else {
			0
		},
		kind,
		modified: metadata.modified().ok().and_then(nanos),
		executable: executable(&metadata),
		identity,
		away: is_away(&metadata),
	})
}

/// What the file system tells of what is at `on_disk`, without following a link, and which file
/// it is, where the system says, both of one file.
fn told_of(on_disk: &Path) -> io::Result<(fs::Metadata, Option<Identity>)> {
	#[cfg(windows)]
	{
		use std::os::windows::fs::OpenOptionsExt;
		// As `fs::symlink_metadata` opens it: with no right to its content, and with
		// FILE_FLAG_BACKUP_SEMANTICS and FILE_FLAG_OPEN_REPARSE_POINT, for a folder, and for a
		// link itself.
		let opened = File::options()
			.access_mode(0)
			.custom_flags(0x0200_0000 | 0x0020_0000)
			.open(on_disk);
		if let Ok(file) = opened {
			let metadata = file.metadata()?;
			let identity = identity_of(&file, &metadata);
			return Ok((metadata, identity));
		}
		// One that a program lets no other open is told of by its folder's list.
	}
	let metadata = fs::symlink_metadata(on_disk)?;
	let identity = identity(&metadata);
	Ok((metadata, identity))
}

/// The file at `on_disk`, as `metadata` tells of it.
fn found_file(on_disk: &Path, metadata: &fs::Metadata) -> Found {
	Found {
		on_disk: on_disk.to_path_buf(),
		size: metadata.len(),
		kind: FoundKind::File,
		modified: metadata.modified().ok().and_then(nanos),
		executable: executable(metadata),
		identity: identity(metadata),
		away: is_away(metadata),
	}
}

/// Opens the file that `found` says is there, as it was found: never through a link, and
/// only if it is still the file that was found, so that a link put in its place, or in the
/// place of a folder on its way, is not read through.
pub(crate) fn open_found(found: &Found) -> io::Result<File> {
	let mut options = File::options();
	options.read(true);
	#[cfg(unix)]
	{
		use std::os::unix::fs::OpenOptionsExt;
		// A link is refused rather than followed, and a pipe put in the file's place is
		// opened without waiting for a writer, then refused below.
		options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
	}
	#[cfg(windows)]
	{
		use std::os::windows::fs::OpenOptionsExt;
		// FILE_FLAG_OPEN_REPARSE_POINT: a link is opened as itself, not followed.
		options.custom_flags(0x0020_0000);
	}
	let file = options.open(&found.on_disk)?;
	let metadata = file.metadata()?;
	if !metadata.is_file() || metadata.file_type().is_symlink() {
		return Err(io::Error::other("it is no longer a file"));
	}
	if let Some(was) = found.identity
		&& identity_of(&file, &metadata) != Some(was)
	{
		return Err(io::Error::other("another file took its place"));
	}
	Ok(file)
}

/// The hash of the content of the file that `found` says is there, read as
/// [`open_found`] opens it; of a file on demand whose content is not on the disk, the one that
/// it stands for, so that nothing is brought to tell.
pub(crate) fn hash_found(found: &Found) -> io::Result<Hash> {
	match content_away(found) {
		Some(content) => Ok(content),
		None => hash_of(open_found(found)?),
	}
}

/// The hash of the content of the file that `found` says is there, as [`hash_found`] tells
/// it, read as [`SavedFile`] does, unless `turn` is stopped.
pub(crate) fn hash_saved(found: &Found, turn: Turn<'_>) -> io::Result<Hash> {
	match content_away(found) {
		Some(content) => Ok(content),
		None => hash_of(SavedFile::new(found, open_found(found)?, turn)?),
	}
}

fn hash_of(mut content: impl Read) -> io::Result<Hash> {
	let mut hasher = Hasher::new();
	io::copy(&mut content, &mut hasher)?;
	Ok(hasher.finalize())
}

/// A file that programs save, read whole as one of them left it, or not at all: where the
/// system can, programs that need it go first, and reading it then fails; elsewhere it fails
/// at the end if the file changed meanwhile. One that a program keeps open for writing is read
/// as it is. Reading fails too once the program that keeps the place in step ends.
pub(crate) struct SavedFile<'a> {
	reading: Reading,
	turn: Turn<'a>,
}

/// How a [`SavedFile`] is read.
enum Reading {
	/// Read out of the way of other programs.
	#[cfg(windows)]
	Yielding(nibkeep_drives::YieldingFile),
	/// Read as it is, with its size and time as reading it began, if they must stay.
	Plain(File, Option<(u64, Option<SystemTime>)>),
}

impl<'a> SavedFile<'a> {
	/// Reads `file`, which [`open_found`] opened as `found` says, unless `turn` is stopped.
	pub(crate) fn new(found: &Found, file: File, turn: Turn<'a>) -> io::Result<Self> {
		#[cfg(windows)]
		let reading = {
			let again = file.try_clone()?;
			let yielding = nibkeep_drives::YieldingFile::new(file, &found.on_disk)?;
			yielding.map_or(Reading::Plain(again, None), Reading::Yielding)
		};
		#[cfg(not(windows))]
		let reading = {
			let _ = found;
			let was = size_and_time(&file)?;
			Reading::Plain(file, Some(was))
		};
		Ok(Self { reading, turn })
	}
}

impl SavedFile<'static> {
	/// Reads `file` as it is, whatever programs do with it.
	pub(crate) fn as_it_is(file: File) -> Self {
		Self {
			reading: Reading::Plain(file, None),
			turn: Turn::default(),
		}
	}
}

impl Read for SavedFile<'_> {
	fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
		if self.turn.is_stopped() {
			return Err(io::Error::other("the program that reads it ends"));
		}
		match &mut self.reading {
			#[cfg(windows)]
			Reading::Yielding(file) => file.read(buffer),
			Reading::Plain(file, was) => {
				let read = file.read(buffer)?;
				if read == 0
					&& !buffer.is_empty()
					&& let Some(was) = was
					&& size_and_time(file)? != *was
				{
					let why = "it changed while it was read";
					return Err(io::Error::new(io::ErrorKind::ResourceBusy, why));
				}
				Ok(read)
			}
		}
	}
}

impl Seek for SavedFile<'_> {
	fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
		match &mut self.reading {
			#[cfg(windows)]
			Reading::Yielding(file) => file.seek(to),
			Reading::Plain(file, _) => file.seek(to),
		}
	}
}

/// A file's size and when it was modified.
fn size_and_time(file: &File) -> io::Result<(u64, Option<SystemTime>)> {
	let metadata = file.metadata()?;
	Ok((metadata.len(), metadata.modified().ok()))
}

/// Which file the open `file` is, of which `metadata` tells, where the system says.
fn identity_of(file: &File, metadata: &fs::Metadata) -> Option<Identity> {
	#[cfg(windows)]
	{
		let _ = metadata;
		nibkeep_drives::file_identity(file).ok()
	}
	#[cfg(not(windows))]
	{
		let _ = file;
		identity(metadata)
	}
}

/// Which file a file is, where what `metadata` tells of it says so.
#[cfg_attr(
	unix,
	expect(clippy::unnecessary_wraps, reason = "Windows says nothing")
)]
fn identity(metadata: &fs::Metadata) -> Option<Identity> {
	#[cfg(unix)]
	{
		use std::os::unix::fs::MetadataExt;
		Some((metadata.dev(), u128::from(metadata.ino())))
	}
	#[cfg(not(unix))]
	{
		let _ = metadata;
		None
	}
}

/// The number that a file system knows a file, a link or a folder by, which stays with it
/// through renames, with a time of it, as some file systems give the number of one that is
/// gone to a new one. It tells a file that moved from another.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Number {
	number: u128,
	time: TimeOf,
}

/// The time that tells whose a file's number is, in nanoseconds since 1970.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum TimeOf {
	/// When it was made, which stays.
	Made(i64),
	/// When it was last changed, where the file system does not say when it was made. A rename
	/// leaves it, and an edit does not.
	Changed(i64),
}

/// What follows a number and its time in the index if that is when the file was last changed.
const BY_CHANGE: u8 = 1;

impl Number {
	/// The number of what is at `on_disk`, if its file system gives a lasting one and says
	/// when it was made, or, but for a folder, whose time changes with what is in it, when it
	/// was changed. Which disk it is on is no part of it, as disks' own numbers change.
	pub(crate) fn of(on_disk: &Path) -> Option<Self> {
		let metadata = fs::symlink_metadata(on_disk).ok()?;
		let changed = || {
			let modified = metadata.modified().ok().and_then(nanos);
			modified.filter(|_| !metadata.is_dir()).map(TimeOf::Changed)
		};
		let time = (made(on_disk, &metadata).map(TimeOf::Made)).or_else(changed)?;
		#[cfg(unix)]
		let number = u128::from(std::os::unix::fs::MetadataExt::ino(&metadata));
		#[cfg(windows)]
		let number = nibkeep_drives::file_number(on_disk).ok()?;
		Some(Self { number, time })
	}

	/// The number of the same file as it was after an edit, `changed` then, if that is what it
	/// goes by.
	pub(crate) const fn changed(self, changed: i64) -> Option<Self> {
		match self.time {
			TimeOf::Made(_) => None,
			TimeOf::Changed(_) => Some(Self {
				time: TimeOf::Changed(changed),
				..self
			}),
		}
	}

	/// Whether it tells for certain which file it is of, as it says when that was made.
	pub(crate) const fn is_certain(self) -> bool {
		matches!(self.time, TimeOf::Made(_))
	}

	/// The number as the index keeps it.
	pub(crate) fn to_bytes(self) -> Vec<u8> {
		let mut bytes = self.number.to_be_bytes().to_vec();
		match self.time {
			TimeOf::Made(made) => bytes.extend(made.to_be_bytes()),
			TimeOf::Changed(changed) => {
				bytes.extend(changed.to_be_bytes());
				bytes.push(BY_CHANGE);
			}
		}
		bytes
	}

	/// The number that the index keeps, if it is one.
	pub(crate) fn from_bytes(bytes: &[u8]) -> Option<Self> {
		let (number, rest) = bytes.split_first_chunk::<16>()?;
		let (time, kind) = rest.split_first_chunk::<8>()?;
		let time = i64::from_be_bytes(*time);
		let time = match kind {
			[] => TimeOf::Made(time),
			[BY_CHANGE] => TimeOf::Changed(time),
			_ => return None,
		};
		Some(Self {
			number: u128::from_be_bytes(*number),
			time,
		})
	}
}

/// When the file system says that a file was made, in nanoseconds since 1970. Linux is asked
/// itself, as Rust's library asks it only where it goes with the GNU C library.
#[cfg(target_os = "linux")]
fn made(on_disk: &Path, _: &fs::Metadata) -> Option<i64> {
	use rustix::fs::{AtFlags, CWD, StatxFlags, statx};

	let found = statx(CWD, on_disk, AtFlags::SYMLINK_NOFOLLOW, StatxFlags::BTIME).ok()?;
	if found.stx_mask & StatxFlags::BTIME.bits() == 0 {
		return None;
	}
	(found.stx_btime.tv_sec.checked_mul(1_000_000_000))?
		.checked_add(i64::from(found.stx_btime.tv_nsec))
}

/// When the file system says that a file was made, in nanoseconds since 1970.
#[cfg(not(target_os = "linux"))]
fn made(_: &Path, metadata: &fs::Metadata) -> Option<i64> {
	metadata.created().ok().and_then(nanos)
}

/// Whether a file is executable, where the system says: by its owner, as Git reads it.
/// Windows has no executable bit.
#[cfg_attr(
	unix,
	expect(clippy::unnecessary_wraps, reason = "Windows says nothing")
)]
fn executable(metadata: &fs::Metadata) -> Option<bool> {
	#[cfg(unix)]
	{
		use std::os::unix::fs::PermissionsExt;
		Some(metadata.is_file() && metadata.permissions().mode() & 0o100 != 0)
	}
	#[cfg(not(unix))]
	{
		let _ = metadata;
		None
	}
}

/// A moment as nanoseconds since 1970, if it fits.
pub(crate) fn nanos(at: SystemTime) -> Option<i64> {
	let since = at.duration_since(UNIX_EPOCH).ok()?;
	i64::try_from(since.as_nanos()).ok()
}

/// The path an error of the walk is about, if it says.
fn error_path(error: &ignore::Error) -> Option<&Path> {
	match error {
		ignore::Error::WithPath { path, .. } => Some(path),
		ignore::Error::WithDepth { err, .. } | ignore::Error::WithLineNumber { err, .. } => {
			error_path(err)
		}
		ignore::Error::Partial(errors) => errors.iter().find_map(error_path),
		_ => None,
	}
}

#[cfg(test)]
mod number_tests {
	use super::*;

	#[test]
	fn a_number_is_kept_with_its_time_and_goes_by_a_change_only_where_nothing_else_tells() {
		let made = Number {
			number: 7,
			time: TimeOf::Made(-12),
		};
		let changed = Number {
			time: TimeOf::Changed(-12),
			..made
		};
		for number in [made, changed] {
			assert_eq!(Number::from_bytes(&number.to_bytes()), Some(number));
		}
		assert_ne!(made, changed);
		assert_eq!(made.to_bytes().len(), 24, "as indexes hold it already");
		assert_eq!(Number::from_bytes(&made.to_bytes()[..20]), None);
		assert_eq!(made.changed(5), None);
		let after = changed.changed(5).expect("goes by the change");
		assert_eq!(after.time, TimeOf::Changed(5));
		assert!(made.is_certain() && !after.is_certain());
	}

	#[test]
	fn a_file_keeps_its_number_through_a_rename() {
		let name = format!("nibkeep-node-walk-number-{}", std::process::id());
		let folder = nibkeep_testkit::empty_directory(std::env::temp_dir(), &name);
		let (from, to) = (folder.join("a.txt"), folder.join("b.txt"));
		fs::write(&from, "a").expect("writes");
		let number = Number::of(&from).expect("has a number");
		fs::rename(&from, &to).expect("renames");
		assert_eq!(Number::of(&to), Some(number));
		fs::write(&from, "another").expect("writes");
		assert_ne!(Number::of(&from), Some(number));
	}
}

#[cfg(all(test, any(unix, windows)))]
mod swapped {
	use super::super::write::still_the_copy;
	use super::*;

	/// A folder with `in/notes.txt` and `other/notes.txt`, which only their content and their
	/// numbers tell apart: of one size, and changed at one moment.
	fn two_alike(name: &str) -> PathBuf {
		let name = format!("nibkeep-node-walk-{name}-{}", std::process::id());
		let folder = nibkeep_testkit::empty_directory(std::env::temp_dir(), &name);
		let at = UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
		for (within, content) in [("in", "mine"), ("other", "them")] {
			fs::create_dir(folder.join(within)).expect("makes a folder");
			let file = folder.join(within).join("notes.txt");
			fs::write(&file, content).expect("writes");
			let file = File::options().write(true).open(file).expect("opens");
			file.set_modified(at).expect("sets the time");
		}
		folder
	}

	#[test]
	fn a_file_put_in_another_s_place_is_neither_read_nor_taken_for_it() {
		let folder = two_alike("another file");
		let file = folder.join("in").join("notes.txt");
		let found = look(&file).expect("a file");
		assert!(still_the_copy(&found));
		assert!(hash_found(&found).is_ok());
		fs::rename(folder.join("other").join("notes.txt"), &file).expect("replaces it");
		assert!(!still_the_copy(&found));
		assert!(open_found(&found).is_err());
	}

	#[test]
	fn a_link_put_in_the_place_of_a_folder_on_the_way_leads_to_no_file_found() {
		let folder = two_alike("linked folder");
		let found = look(&folder.join("in").join("notes.txt")).expect("a file");
		fs::rename(folder.join("in"), folder.join("was in")).expect("moves the folder");
		let (at, to) = (folder.join("in"), folder.join("other"));
		#[cfg(unix)]
		std::os::unix::fs::symlink(to, at).expect("links");
		#[cfg(windows)]
		nibkeep_drives::link_to_folder(&at, &to).expect("links");
		assert!(!still_the_copy(&found));
		assert!(open_found(&found).is_err());
		assert!(hash_found(&found).is_err());
	}
}

#[cfg(all(test, unix))]
mod tests {
	use super::*;

	#[test]
	fn a_link_put_in_a_file_s_place_after_it_was_found_is_never_read_through() {
		let name = format!("nibkeep-node-walk-swapped-{}", std::process::id());
		let folder = nibkeep_testkit::empty_directory(std::env::temp_dir(), &name);
		let file = folder.join("notes.txt");
		fs::write(&file, "notes").expect("writes");
		fs::write(folder.join("secret"), "secret").expect("writes");
		let found = look(&file).expect("a file");
		assert!(hash_found(&found).is_ok());
		fs::remove_file(&file).expect("deletes");
		std::os::unix::fs::symlink(folder.join("secret"), &file).expect("links");
		assert!(open_found(&found).is_err());
		assert!(hash_found(&found).is_err());
	}

	#[test]
	#[cfg_attr(target_os = "ios", ignore = "an iOS app may not start a process")]
	#[cfg_attr(
		target_os = "android",
		ignore = "Android refuses named pipes to the shell that runs the tests"
	)]
	fn a_pipe_put_in_a_file_s_place_is_refused_without_waiting() {
		let name = format!("nibkeep-node-walk-pipe-{}", std::process::id());
		let folder = nibkeep_testkit::empty_directory(std::env::temp_dir(), &name);
		let file = folder.join("notes.txt");
		fs::write(&file, "notes").expect("writes");
		let found = look(&file).expect("a file");
		fs::remove_file(&file).expect("deletes");
		let made = std::process::Command::new("mkfifo")
			.arg(&file)
			.status()
			.expect("runs mkfifo");
		assert!(made.success(), "makes a pipe");
		// Opening it does not wait for a writer, and it is refused.
		assert!(open_found(&found).is_err());
	}
}
