//! The sealed blobs of a replica, which its spaces share, so that a replica keeps one sealed
//! copy of each content
//! ([technical design](https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#79-blobs)): the
//! large ones each in a file of its own, in one directory, and the small ones as rows of a
//! database ([`crate::small`]). A small one in a file, as earlier versions kept each, is read
//! there. Each space writes large blobs through a temporary directory of its own, so that
//! opening a space finishes or deletes only what it was writing. A blob goes only once no space
//! of the replica keeps a key for it: deleting one, and a space's taking up a copy that another
//! space holds, take the replica's blob lock, so that neither misses the other. A copy that a check found
//! damaged is moved aside, out of the blob directory, until an intact one takes its place
//! ([technical design](https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#97-checking-and-repair)).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Cursor, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use nibkeep_base::{Hash, SpaceId};

use crate::error::StoreError;
use crate::file::{blob_keys_in, kept_blobs_in};
use crate::lock_file::LockFile;
use crate::small::{self, RepairedBlobs, SmallBlob, SmallBlobs};

/// The name of the directory of a replica's sealed blobs.
const BLOBS: &str = "blobs";

/// The directory of the files that a space is writing, inside its own directory.
const TEMPORARY: &str = "tmp";

/// The replica's blob lock, beside its blob directory.
const LOCK: &str = "blobs.lock";

/// The folder of a replica's spaces, each in a folder of its own, in the replica's folder.
pub(crate) const SPACES: &str = "spaces";

/// The directory, beside the blob directory, of the copies that checks found damaged.
const DAMAGED: &str = "damaged";

/// The directory, beside the blob directory, of the sealed blobs whose keys a purge destroyed,
/// which a replica that waits keeps apart until its wait ends
/// ([technical design](https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#911-copies-that-wait)).
const KEPT: &str = "kept";

/// How many files of a blob directory are listed at most for each sealed blob looked for in
/// it: past them, as where another space keeps many more, asking about each is quicker.
const LISTED_FOR_EACH: usize = 16;

/// How many bytes of a file a check reads at a time.
const CHECK_CHUNK: usize = 1024 * 1024;

/// Counts temporary files, so that every one is new.
static TEMPORARY_FILES: AtomicU64 = AtomicU64::new(0);

/// A sealed blob as the replica holds it, open for reading: a file, or the bytes of a small one.
#[derive(Debug)]
pub struct HeldBlob(Holding);

#[derive(Debug)]
enum Holding {
	Small(Cursor<Vec<u8>>),
	File(File),
}

impl HeldBlob {
	/// One that is a file.
	pub(crate) const fn file(file: File) -> Self {
		Self(Holding::File(file))
	}

	/// One of these bytes.
	pub(crate) const fn small(bytes: Vec<u8>) -> Self {
		Self(Holding::Small(Cursor::new(bytes)))
	}

	/// Its size, in bytes.
	///
	/// # Errors
	///
	/// Returns an error if the file system does not tell.
	pub fn size(&self) -> io::Result<u64> {
		match &self.0 {
			Holding::Small(bytes) => Ok(bytes.get_ref().len() as u64),
			Holding::File(file) => Ok(file.metadata()?.len()),
		}
	}
}

impl Read for HeldBlob {
	fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
		match &mut self.0 {
			Holding::Small(bytes) => bytes.read(buffer),
			Holding::File(file) => file.read(buffer),
		}
	}
}

impl Seek for HeldBlob {
	fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
		match &mut self.0 {
			Holding::Small(bytes) => bytes.seek(position),
			Holding::File(file) => file.seek(position),
		}
	}
}

/// A sealed blob that the space is writing: in memory while it is small, and then in a file of
/// the space's, which goes if it is not put in place.
pub(crate) struct Writing {
	/// The space's directory of files being written.
	temporary: PathBuf,
	small: Vec<u8>,
	/// Closed before it is deleted, as it comes first.
	file: Option<(BufWriter<File>, TemporaryFile)>,
}

/// A sealed blob, written.
pub(crate) enum Written {
	/// A small one, to save as a row.
	Small(Vec<u8>),
	/// A large one, in a file that reached the disk, to stage and put in place.
	File(TemporaryFile),
}

impl Written {
	/// Opens it to read what was written.
	pub(crate) fn open(&self) -> io::Result<HeldBlob> {
		Ok(match self {
			Self::Small(bytes) => HeldBlob::small(bytes.clone()),
			Self::File(file) => HeldBlob::file(file.open()?),
		})
	}

	/// How many bytes it has.
	pub(crate) fn size(&self) -> io::Result<u64> {
		match self {
			Self::Small(bytes) => Ok(bytes.len() as u64),
			Self::File(file) => Ok(fs::metadata(&file.0)?.len()),
		}
	}
}

/// A file being written, deleted as this goes unless it was renamed.
pub(crate) struct TemporaryFile(PathBuf);

impl TemporaryFile {
	/// Where it is.
	pub(crate) fn path(&self) -> &Path {
		&self.0
	}

	/// Opens it to read what was written.
	pub(crate) fn open(&self) -> io::Result<File> {
		File::open(&self.0)
	}
}

impl Drop for TemporaryFile {
	fn drop(&mut self) {
		let _ = fs::remove_file(&self.0);
	}
}

impl Write for Writing {
	fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
		if let Some((file, _)) = &mut self.file {
			return file.write(bytes);
		}
		if self.small.len() + bytes.len() <= small::LARGEST {
			self.small.extend_from_slice(bytes);
			return Ok(bytes.len());
		}
		let (path, file) = new_temporary(&self.temporary)?;
		let mut file = BufWriter::new(file);
		file.write_all(&self.small)?;
		self.small = Vec::new();
		let written = file.write(bytes)?;
		self.file = Some((file, path));
		Ok(written)
	}

	fn flush(&mut self) -> io::Result<()> {
		self.file.as_mut().map_or(Ok(()), |(file, _)| file.flush())
	}
}

impl Writing {
	/// Ends the writing. A file reaches the disk before this returns.
	pub(crate) fn end(self) -> io::Result<Written> {
		let Some((file, path)) = self.file else {
			return Ok(Written::Small(self.small));
		};
		file.into_inner()
			.map_err(io::IntoInnerError::into_error)?
			.sync_all()?;
		Ok(Written::File(path))
	}
}

/// The sealed blobs of a replica, as one of its spaces sees them.
pub(crate) struct Blobs {
	/// The small ones, as rows.
	small: SmallBlobs,
	/// Small ones that are not saved yet, to be saved together ([`Blobs::gather`]).
	gathered: BTreeMap<Hash, SmallBlob>,
	/// How many bytes they have.
	gathered_bytes: usize,
	/// The replica's blob directory: `blobs` in its folder.
	directory: PathBuf,
	/// The space's directory of files being written: `tmp` in its folder.
	temporary: PathBuf,
	/// The directory that holds the replica's spaces, each in a directory named by its ID.
	spaces: PathBuf,
	/// The space.
	space: SpaceId,
}

/// The replica's blob lock, held until it goes.
pub(crate) struct BlobLock(#[expect(dead_code, reason = "held")] LockFile);

impl Blobs {
	/// The blobs of the space whose log file is `log`, at `spaces/<space>/log.sqlite`
	/// in the replica's folder.
	pub(crate) fn of_log(log: &Path, space: SpaceId) -> Self {
		let own = log.parent().unwrap_or(log);
		let spaces = own.parent().unwrap_or(own);
		let replica = replica_of_log(log);
		Self {
			small: SmallBlobs::of(replica),
			gathered: BTreeMap::new(),
			gathered_bytes: 0,
			directory: blob_directory(replica),
			temporary: own.join(TEMPORARY),
			spaces: spaces.to_owned(),
			space,
		}
	}

	/// Where the sealed blob with this sealed hash is kept if it is a file:
	/// `<algorithm>/<xx>/<digest>`.
	pub(crate) fn path(&self, sealed: &Hash) -> PathBuf {
		place_in(&self.directory, sealed)
	}

	/// Whether the replica holds the sealed blob, or is about to, as it is gathered.
	pub(crate) fn has(&self, sealed: &Hash) -> bool {
		self.gathered.contains_key(sealed) || self.holds(sealed)
	}

	/// Whether the replica holds the sealed blob, saved.
	pub(crate) fn holds(&self, sealed: &Hash) -> bool {
		// A database that cannot be read holds nothing that the replica could give.
		self.small.holds(sealed).unwrap_or(false) || self.path(sealed).is_file()
	}

	/// Of these sealed blobs, those that the replica holds, in the same order, as
	/// [`Blobs::holds`] says of each. The files of one directory, which come together if they
	/// are ordered, are looked for in a list of its files: asking the file system about one
	/// file takes about as long as listing a directory of dozens.
	pub(crate) fn held_of(&self, sealed: &[Hash]) -> Vec<Hash> {
		let mut held = self.small.held_of(sealed).unwrap_or_default();
		let place = |sealed: &Hash| (sealed.algorithm(), sealed.digest()[0]);
		let files: Vec<Hash> = (sealed.iter().copied())
			.filter(|sealed| !held.contains(sealed))
			.collect();
		for together in files.chunk_by(|one, next| place(one) == place(next)) {
			let listed = match together {
				[first, _, ..] => self
					.path(first)
					.parent()
					.and_then(|directory| files_up_to(directory, together.len() * LISTED_FOR_EACH)),
				_ => None,
			};
			held.extend(together.iter().filter(|sealed| {
				listed.as_ref().map_or_else(
					|| self.path(sealed).is_file(),
					|names| names.contains(&hex(sealed)),
				)
			}));
		}
		(sealed.iter().copied())
			.filter(|sealed| held.contains(sealed))
			.collect()
	}

	/// Opens a sealed blob, gathered ones too.
	pub(crate) fn open(&self, sealed: &Hash) -> io::Result<HeldBlob> {
		let small = match self.gathered.get(sealed) {
			Some(gathered) => Some(gathered.bytes.clone()),
			None => self.small.get(sealed)?,
		};
		Ok(match small {
			Some(bytes) => HeldBlob::small(bytes),
			None => HeldBlob::file(File::open(self.path(sealed))?),
		})
	}

	/// Opens a sealed blob that the replica holds, saved.
	pub(crate) fn open_saved(&self, sealed: &Hash) -> io::Result<HeldBlob> {
		if self.gathered.contains_key(sealed) && !self.holds(sealed) {
			return Err(io::ErrorKind::NotFound.into());
		}
		self.open(sealed)
	}

	/// Holds a small sealed blob in memory, to be saved with others by [`Blobs::save_gathered`]:
	/// each save waits for the disk, however much it saves.
	pub(crate) fn gather(&mut self, blob: SmallBlob) {
		self.gathered_bytes += blob.bytes.len();
		self.gathered.insert(blob.sealed, blob);
	}

	/// Whether any blob is gathered.
	pub(crate) fn gathers_any(&self) -> bool {
		!self.gathered.is_empty()
	}

	/// How many bytes the gathered blobs have.
	pub(crate) const fn gathered_bytes(&self) -> usize {
		self.gathered_bytes
	}

	/// Saves the gathered blobs together. If that fails, they are forgotten.
	pub(crate) fn save_gathered(&mut self, lock: &BlobLock) -> io::Result<()> {
		self.gathered_bytes = 0;
		let gathered = std::mem::take(&mut self.gathered);
		if gathered.is_empty() {
			return Ok(());
		}
		let sealed: Vec<Hash> = gathered.keys().copied().collect();
		self.small.put(lock, gathered.into_values())?;
		for sealed in sealed {
			let _ = fs::remove_file(self.aside(&sealed));
		}
		Ok(())
	}

	/// Closes the database of small blobs, until it is needed again.
	pub(crate) fn close_small(&self) {
		self.small.close();
	}

	/// Notes that the keys of these blobs, which this space wrote, are saved now.
	pub(crate) fn note_named(&self, sealed: impl IntoIterator<Item = Hash>) {
		self.small.note_named(sealed);
	}

	/// Moves a sealed blob that the replica holds to a file at `to`, out of place, under the
	/// blob lock. Returns whether it was there.
	fn take_out(&self, lock: &BlobLock, sealed: &Hash, to: &Path) -> io::Result<bool> {
		let directory = to.parent().unwrap_or(&self.directory);
		if let Some(bytes) = self.small.get(sealed)? {
			make_directory(directory)?;
			let (temporary, mut file) = new_temporary(&self.temporary)?;
			file.write_all(&bytes)?;
			file.sync_all()?;
			fs::rename(&temporary.0, to)?;
			sync_directory(directory);
			self.small.remove(lock, &[*sealed])?;
			// A file that an earlier version kept of it.
			ignore_missing(fs::remove_file(self.path(sealed)))?;
			return Ok(true);
		}
		let path = self.path(sealed);
		if !path.is_file() {
			return Ok(false);
		}
		make_directory(directory)?;
		fs::rename(&path, to)?;
		sync_directory(directory);
		if let Some(from) = path.parent() {
			sync_directory(from);
		}
		Ok(true)
	}

	/// Puts the file at `from` in place as a sealed blob, under the blob lock: as a row if it is
	/// small.
	fn put_in(&self, lock: &BlobLock, from: &Path, sealed: &Hash) -> io::Result<()> {
		if fs::metadata(from)?.len() <= small::LARGEST as u64 {
			let bytes = fs::read(from)?;
			self.small.put(
				lock,
				[SmallBlob {
					sealed: *sealed,
					bytes,
					unnamed: None,
				}],
			)?;
			return ignore_missing(fs::remove_file(from));
		}
		let path = self.path(sealed);
		let directory = path.parent().unwrap_or(&self.directory);
		make_directory(directory)?;
		fs::rename(from, &path)?;
		sync_directory(directory);
		Ok(())
	}

	/// Where a damaged copy of the sealed blob is kept aside: `damaged/<algorithm>/<digest>`
	/// in the replica's folder.
	fn aside(&self, sealed: &Hash) -> PathBuf {
		let replica = self.directory.parent().unwrap_or(&self.directory);
		replica
			.join(DAMAGED)
			.join(sealed.algorithm().name())
			.join(hex(sealed))
	}

	/// Whether a damaged copy of the sealed blob is kept aside.
	pub(crate) fn is_aside(&self, sealed: &Hash) -> bool {
		self.aside(sealed).is_file()
	}

	/// Where a sealed blob whose key a purge destroyed is kept apart while the replica waits:
	/// `kept/<algorithm>/<digest>` in the replica's folder.
	fn kept_path(&self, sealed: &Hash) -> PathBuf {
		let replica = self.directory.parent().unwrap_or(&self.directory);
		replica
			.join(KEPT)
			.join(sealed.algorithm().name())
			.join(hex(sealed))
	}

	/// Whether the replica keeps a sealed blob apart, as a purge destroyed its key.
	pub(crate) fn is_kept(&self, sealed: &Hash) -> bool {
		self.kept_path(sealed).is_file()
	}

	/// Moves the files of sealed blobs whose keys a purge destroyed out of the blob
	/// directory, to be kept apart while the replica waits, under the blob lock: those that
	/// no other space of the replica keeps a key for, which stay where they are. A damaged
	/// copy kept aside goes. A file that cannot be moved now stays, for the purge to delete as
	/// it would have.
	pub(crate) fn keep_apart(&self, sealed: &[Hash]) -> io::Result<()> {
		let held: Vec<Hash> = sealed
			.iter()
			.copied()
			.filter(|sealed| self.holds(sealed) || self.is_aside(sealed))
			.collect();
		if held.is_empty() {
			return Ok(());
		}
		let lock = self.lock()?;
		let elsewhere = self.kept_elsewhere(&held);
		let mut first = None;
		for sealed in held.iter().filter(|sealed| !elsewhere.contains(sealed)) {
			let moved = self
				.take_out(&lock, sealed, &self.kept_path(sealed))
				.and_then(|_| ignore_missing(fs::remove_file(self.aside(sealed))));
			if let Err(error) = moved {
				first.get_or_insert(error);
			}
		}
		first.map_or(Ok(()), Err)
	}

	/// Puts a sealed blob kept apart back in place, under the blob lock, as a change restored
	/// its key; a copy the replica holds again takes its place. Returns whether one is in
	/// place now.
	pub(crate) fn take_back(&self, sealed: &Hash) -> io::Result<bool> {
		let lock = self.lock()?;
		let kept = self.kept_path(sealed);
		if !kept.is_file() {
			return Ok(self.holds(sealed));
		}
		if self.holds(sealed) {
			fs::remove_file(&kept)?;
			return Ok(true);
		}
		self.put_in(&lock, &kept, sealed)?;
		Ok(true)
	}

	/// Deletes the files of these sealed blobs kept apart, as the wait for the purges that
	/// destroyed their keys ended, under the blob lock: but those that another space of the
	/// replica keeps apart too, as its log file says, and all of them if one cannot be read.
	/// Returns those whose files went.
	pub(crate) fn destroy_kept(&self, sealed: &[Hash]) -> io::Result<Vec<Hash>> {
		let held: Vec<Hash> = sealed
			.iter()
			.copied()
			.filter(|sealed| self.is_kept(sealed))
			.collect();
		if held.is_empty() {
			return Ok(Vec::new());
		}
		let _lock = self.lock()?;
		let elsewhere = self.kept_apart_elsewhere(&held);
		let mut destroyed = Vec::new();
		let mut first = None;
		for sealed in held.iter().filter(|sealed| !elsewhere.contains(sealed)) {
			match ignore_missing(fs::remove_file(self.kept_path(sealed))) {
				Ok(()) => destroyed.push(*sealed),
				Err(error) => {
					first.get_or_insert(error);
				}
			}
		}
		match first {
			Some(error) if destroyed.is_empty() => Err(error),
			_ => Ok(destroyed),
		}
	}

	/// The sealed blobs kept apart in the replica's folder, as purges destroyed their keys.
	pub(crate) fn kept_files(&self) -> Vec<Hash> {
		let replica = self.directory.parent().unwrap_or(&self.directory);
		let mut found = Vec::new();
		for algorithm in entries(&replica.join(KEPT)).unwrap_or_default() {
			let Some(name) = algorithm.file_name().and_then(|name| name.to_str()) else {
				continue;
			};
			let name = name.to_owned();
			for path in entries(&algorithm).unwrap_or_default() {
				if let Some(sealed) = path
					.file_name()
					.and_then(|digest| digest.to_str())
					.and_then(|digest| format!("{name}:{digest}").parse::<Hash>().ok())
					.filter(|sealed| self.kept_path(sealed) == path && path.is_file())
				{
					found.push(sealed);
				}
			}
		}
		found.sort_unstable();
		found
	}

	/// The size of a sealed blob's file kept apart, if it is.
	pub(crate) fn kept_size(&self, sealed: &Hash) -> Option<u64> {
		fs::metadata(self.kept_path(sealed))
			.ok()
			.map(|metadata| metadata.len())
	}

	/// Of these sealed blobs, those that another space of the replica keeps apart, as its log
	/// file says now; all of them if one cannot be read.
	fn kept_apart_elsewhere(&self, sealed: &[Hash]) -> BTreeSet<Hash> {
		let mut kept = BTreeSet::new();
		let own = self.space.to_string();
		let Ok(entries) = fs::read_dir(&self.spaces) else {
			return sealed.iter().copied().collect();
		};
		for entry in entries {
			let Ok(entry) = entry else {
				return sealed.iter().copied().collect();
			};
			if entry.file_name().to_str() == Some(own.as_str()) {
				continue;
			}
			let log = entry.path().join("log.sqlite");
			if !log.is_file() {
				continue;
			}
			match kept_blobs_in(&log, sealed) {
				Ok(found) => kept.extend(found),
				Err(_) => return sealed.iter().copied().collect(),
			}
		}
		kept
	}

	/// Moves the replica's copy of a sealed blob aside, as a check found it damaged, under the
	/// blob lock, replacing a damaged copy kept aside before. Returns whether it did: not if
	/// the replica no longer holds it, as when a purge deleted it meanwhile.
	pub(crate) fn set_aside(&self, sealed: &Hash) -> io::Result<bool> {
		let lock = self.lock()?;
		self.take_out(&lock, sealed, &self.aside(sealed))
	}

	/// Reads a sealed blob in full, `stop` asked between chunks: its BLAKE3 hash and size, or
	/// `None` if `stop` said to stop first.
	pub(crate) fn hash_held(
		&self,
		sealed: &Hash,
		stop: &dyn Fn() -> bool,
	) -> io::Result<Option<(Hash, u64)>> {
		hash_all(&mut self.open_saved(sealed)?, stop)
	}

	/// The sealed blobs of which a damaged copy is kept aside.
	pub(crate) fn aside_files(&self) -> Vec<Hash> {
		let replica = self.directory.parent().unwrap_or(&self.directory);
		let mut found = Vec::new();
		for algorithm in entries(&replica.join(DAMAGED)).unwrap_or_default() {
			let Some(name) = algorithm.file_name().and_then(|name| name.to_str()) else {
				continue;
			};
			let name = name.to_owned();
			for path in entries(&algorithm).unwrap_or_default() {
				if let Some(sealed) = path
					.file_name()
					.and_then(|digest| digest.to_str())
					.and_then(|digest| format!("{name}:{digest}").parse::<Hash>().ok())
					.filter(|sealed| self.aside(sealed) == path && path.is_file())
				{
					found.push(sealed);
				}
			}
		}
		found.sort_unstable();
		found
	}

	/// Reads the damaged copy of a sealed blob kept aside in full, `stop` asked between
	/// chunks: its BLAKE3 hash and size, or `None` if `stop` said to stop first.
	pub(crate) fn hash_aside(
		&self,
		sealed: &Hash,
		stop: &dyn Fn() -> bool,
	) -> io::Result<Option<(Hash, u64)>> {
		hash_file(&self.aside(sealed), stop)
	}

	/// Puts a copy kept aside back in place, under the blob lock, as a check found it intact
	/// after all, unless the replica holds the blob again. Returns whether it did.
	pub(crate) fn restore(&self, sealed: &Hash) -> io::Result<bool> {
		let lock = self.lock()?;
		let aside = self.aside(sealed);
		if self.holds(sealed) || !aside.is_file() {
			return Ok(false);
		}
		self.put_in(&lock, &aside, sealed)?;
		Ok(true)
	}

	/// Begins to write a new sealed blob.
	pub(crate) fn writing(&self) -> Writing {
		Writing {
			temporary: self.temporary.clone(),
			small: Vec::new(),
			file: None,
		}
	}

	/// Renames a written and synced file, among the files the space is writing or a part of
	/// a blob, after the sealed hash of the blob it holds, among the files the space is
	/// writing, so that opening the space can put it in place if a crash comes first.
	/// Prepares the directory it goes to. Returns its new path.
	pub(crate) fn stage(&self, written: &Path, sealed: &Hash) -> io::Result<PathBuf> {
		// A part comes from outside the directory, which may not be there yet.
		make_directory(&self.temporary)?;
		let staged = self.temporary.join(staged_name(sealed));
		fs::rename(written, &staged)?;
		// The staged name must outlast a power cut, since the key is saved next.
		sync_directory(&self.temporary);
		if let Some(directory) = self.path(sealed).parent() {
			make_directory(directory)?;
		}
		Ok(staged)
	}

	/// Puts a staged file in place as the sealed blob with this hash, as a row if it is small,
	/// as the rest of a part may make one, and deletes a damaged copy of it kept aside, which
	/// it replaces.
	pub(crate) fn place(&self, staged: &Path, sealed: &Hash) -> io::Result<()> {
		if fs::metadata(staged)?.len() <= small::LARGEST as u64 {
			self.put_in(&self.lock()?, staged, sealed)?;
			let _ = fs::remove_file(self.aside(sealed));
			return Ok(());
		}
		let path = self.path(sealed);
		let directory = path.parent().unwrap_or(&self.directory);
		make_directory(directory)?;
		fs::rename(staged, &path)?;
		sync_directory(directory);
		let _ = fs::remove_file(self.aside(sealed));
		Ok(())
	}

	/// The files the space was writing when it was last open, each with the sealed hash it
	/// was staged under, if it was.
	pub(crate) fn temporary_files(&self) -> io::Result<Vec<(PathBuf, Option<Hash>)>> {
		staged_files(&self.temporary)
	}

	/// Every sealed blob that the replica holds, by its sealed hash, and every other file in
	/// its blob directory, by its path.
	pub(crate) fn all(&self) -> io::Result<Vec<Result<Hash, PathBuf>>> {
		let small: BTreeSet<Hash> = self.small.all()?.into_iter().collect();
		let mut all = files_in(&self.directory)?;
		// One in a file and a row is one.
		all.retain(|file| file.as_ref().map_or(true, |sealed| !small.contains(sealed)));
		all.extend(small.into_iter().map(Ok));
		Ok(all)
	}

	/// The small blobs that their writers have not said they saved the keys of: one without a
	/// key was being written as a crash came, and nothing names it.
	pub(crate) fn unnamed(&self) -> io::Result<BTreeSet<Hash>> {
		let unnamed = self.small.unnamed()?;
		Ok(unnamed.into_iter().map(|(sealed, _)| sealed).collect())
	}

	/// Takes the replica's blob lock, waiting for another stored log, in this program or
	/// another, that holds it.
	pub(crate) fn lock(&self) -> io::Result<BlobLock> {
		lock_in(self.replica())
	}

	/// The replica's folder, which holds its blob directory.
	pub(crate) fn replica(&self) -> &Path {
		self.directory.parent().unwrap_or(&self.directory)
	}

	/// Moves a small sealed blob that is in a file, as earlier versions kept each, into a row,
	/// if it is intact.
	pub(crate) fn move_to_row(&self, sealed: &Hash) -> io::Result<()> {
		let path = self.path(sealed);
		let small = |path: &Path| {
			fs::metadata(path)
				.is_ok_and(|file| file.is_file() && file.len() <= small::LARGEST as u64)
		};
		if !small(&path) {
			return Ok(());
		}
		let lock = self.lock()?;
		// It may have gone meanwhile.
		if small(&path) && Hash::of(&fs::read(&path)?) == *sealed {
			self.put_in(&lock, &path, sealed)?;
		}
		Ok(())
	}

	/// Deletes the files of sealed blobs that this space no longer keeps, once no other
	/// space of the replica keeps a key for them, under the blob lock. A file that another
	/// space may still need, as when its log file cannot be read, stays.
	pub(crate) fn release(&self, sealed: &[Hash]) -> io::Result<()> {
		let held: Vec<Hash> = sealed
			.iter()
			.copied()
			.filter(|sealed| self.holds(sealed) || self.is_aside(sealed))
			.collect();
		match self.delete(&held, true)?.1 {
			Some(error) => Err(error),
			None => Ok(()),
		}
	}

	/// Removes the replica's copies of these sealed blobs, which the space no longer keeps
	/// though it keeps their keys, as the planner removes a copy that other disks hold, under
	/// the blob lock. One that another space of the replica keeps a key for stays, as that
	/// space may keep it; so does a damaged copy kept aside, and one whose file cannot be
	/// removed now, as while another program has it open on Windows. Returns those removed.
	pub(crate) fn remove(&self, sealed: &[Hash]) -> io::Result<Vec<Hash>> {
		let held: Vec<Hash> = sealed
			.iter()
			.copied()
			.filter(|sealed| self.holds(sealed))
			.collect();
		Ok(self.delete(&held, false)?.0)
	}

	/// Deletes the files of these sealed blobs, and the damaged copies kept aside of them too
	/// if `aside` says so, under the blob lock, but those that another space of the replica
	/// keeps a key for. Returns those whose files went, and the first error, after which it
	/// goes on with the others.
	fn delete(&self, held: &[Hash], aside: bool) -> io::Result<(Vec<Hash>, Option<io::Error>)> {
		if held.is_empty() {
			return Ok((Vec::new(), None));
		}
		let lock = self.lock()?;
		let kept = self.kept_elsewhere(held);
		let (mut deleted, mut failed) = (Vec::new(), None);
		let mut directories = BTreeSet::new();
		let going: Vec<Hash> = (held.iter().copied())
			.filter(|sealed| !kept.contains(sealed))
			.collect();
		// Together, as each write waits for the disk.
		self.small.remove(&lock, &going)?;
		for sealed in &going {
			let path = self.path(sealed);
			let mut result = ignore_missing(fs::remove_file(&path));
			if aside && result.is_ok() {
				result = ignore_missing(fs::remove_file(self.aside(sealed)));
			}
			match result {
				Ok(()) => {
					if let Some(parent) = path.parent() {
						directories.insert(parent.to_owned());
					}
					deleted.push(*sealed);
				}
				Err(error) => {
					failed.get_or_insert(error);
				}
			}
		}
		for directory in directories {
			sync_directory(&directory);
		}
		Ok((deleted, failed))
	}

	/// Of these sealed blobs, those that another space of the replica keeps a key for, as
	/// its log file says now; all of those whose space's log file cannot be read.
	pub(crate) fn kept_elsewhere(&self, sealed: &[Hash]) -> BTreeSet<Hash> {
		keyed_in(&self.spaces, Some(&self.space.to_string()), sealed)
			.unwrap_or_else(|| sealed.iter().copied().collect())
	}
}

/// Where a sealed blob is kept in a blob directory: `<algorithm>/<xx>/<digest>`.
#[must_use]
pub fn place_in(directory: &Path, sealed: &Hash) -> PathBuf {
	let digest = hex(sealed);
	directory
		.join(sealed.algorithm().name())
		.join(&digest[..2])
		.join(digest)
}

/// The directory of a replica's sealed blobs, in the replica's folder `replica`.
#[must_use]
pub fn blob_directory(replica: &Path) -> PathBuf {
	replica.join(BLOBS)
}

/// Reads a file in full, `stop` asked between chunks of a mebibyte: its BLAKE3 hash and size,
/// or `None` if `stop` said to stop first.
///
/// # Errors
///
/// Returns an error if the file cannot be read.
pub fn hash_file(path: &Path, stop: &dyn Fn() -> bool) -> io::Result<Option<(Hash, u64)>> {
	hash_all(&mut File::open(path)?, stop)
}

/// Reads all that `reader` gives, as [`hash_file`] reads a file.
fn hash_all(reader: &mut impl Read, stop: &dyn Fn() -> bool) -> io::Result<Option<(Hash, u64)>> {
	let mut hasher = nibkeep_base::Hasher::new();
	let mut buffer = vec![0; CHECK_CHUNK];
	let mut size = 0_u64;
	loop {
		if stop() {
			return Ok(None);
		}
		let count = reader.read(&mut buffer)?;
		if count == 0 {
			return Ok(Some((hasher.finalize(), size)));
		}
		hasher.update(&buffer[..count]);
		size += count as u64;
	}
}

/// How long a small blob whose key was never saved stays: a day, longer than any program takes
/// between saving the two.
const UNNAMED_FOR_MILLIS: u64 = 24 * 60 * 60 * 1000;

/// The sealed blobs of a replica as a whole, whatever space keeps keys for them, as a round of
/// checks goes through them.
pub struct ReplicaBlobs {
	/// The replica's folder.
	replica: PathBuf,
	small: SmallBlobs,
}

impl ReplicaBlobs {
	/// Those of the replica whose folder is `replica`.
	#[must_use]
	pub fn of(replica: &Path) -> Self {
		Self {
			replica: replica.to_owned(),
			small: SmallBlobs::of(replica),
		}
	}

	/// The blobs of the algorithm of `like` whose digests start with `byte`: sorted, each with
	/// its size in bytes.
	///
	/// # Errors
	///
	/// Returns an error if the blob directory or the database of small blobs cannot be read.
	pub fn starting_with(&self, like: &Hash, byte: u8) -> io::Result<Vec<(Hash, u64)>> {
		let algorithm = like.algorithm().name();
		let directory = blob_directory(&self.replica);
		let mut found = Vec::new();
		for path in entries(&directory.join(algorithm).join(format!("{byte:02x}")))? {
			let Some(sealed) = path
				.file_name()
				.and_then(|digest| digest.to_str())
				.and_then(|digest| format!("{algorithm}:{digest}").parse::<Hash>().ok())
				.filter(|sealed| place_in(&directory, sealed) == path)
			else {
				continue;
			};
			match fs::metadata(&path) {
				Ok(metadata) if metadata.is_file() => found.push((sealed, metadata.len())),
				Ok(_) => {}
				Err(error) if error.kind() == io::ErrorKind::NotFound => {}
				Err(error) => return Err(error),
			}
		}
		found.extend(self.small.starting_with(like, byte)?);
		found.sort_unstable();
		// One in a file and a row is one.
		found.dedup_by_key(|(sealed, _)| *sealed);
		Ok(found)
	}

	/// Whether this program or another found the database of small blobs damaged, by checks or
	/// reads, and none repaired it yet.
	#[must_use]
	pub fn found_damaged(&self) -> bool {
		small::found_damaged(&self.replica)
	}

	/// What SQLite finds wrong in the database of small blobs, which it reads in full; anything
	/// is noted for a repair.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be read, but for its damage.
	pub fn check_database(&self) -> io::Result<Vec<String>> {
		small::check(&self.replica)
	}

	/// Writes the database of small blobs anew, with those that still read and have their
	/// sealed hashes, and puts it in the damaged one's place.
	///
	/// # Errors
	///
	/// Returns [`StoreError::InUse`] if a program has the database open, this one too
	/// ([`crate::StoredLog::close_small_blobs`]), and an error if the new one cannot be written,
	/// which leaves the old one as it was.
	pub fn repair(&self) -> Result<RepairedBlobs, StoreError> {
		self.small.close();
		let lock = lock_in(&self.replica)?;
		small::repair(&self.replica, &lock)?.ok_or(StoreError::InUse)
	}

	/// Settles the small blobs whose writers have not said that they saved their keys, as after
	/// a crash, at `wall_millis`: one that a space keeps a key for is like any other, and one
	/// without a key goes once it is a day old. Does nothing while a space's log file cannot be
	/// read.
	///
	/// # Errors
	///
	/// Returns an error if the database of small blobs cannot be read or written.
	pub fn settle_unnamed(&self, wall_millis: u64) -> io::Result<()> {
		if self.small.unnamed()?.is_empty() {
			return Ok(());
		}
		let lock = lock_in(&self.replica)?;
		let unnamed = self.small.unnamed()?;
		let all: Vec<Hash> = unnamed.iter().map(|(sealed, _)| *sealed).collect();
		let Some(keyed) = keyed_in(&self.replica.join(SPACES), None, &all) else {
			return Ok(());
		};
		let named: Vec<Hash> = keyed.iter().copied().collect();
		self.small.name(&lock, &named)?;
		let lost: Vec<Hash> = unnamed
			.iter()
			.filter(|(sealed, saved)| {
				!keyed.contains(sealed) && saved.saturating_add(UNNAMED_FOR_MILLIS) <= wall_millis
			})
			.map(|(sealed, _)| *sealed)
			.collect();
		self.small.remove(&lock, &lost)?;
		Ok(())
	}
}

/// Takes the blob lock of the replica whose folder is `replica`, waiting for another that
/// holds it, in this program or another.
pub(crate) fn lock_in(replica: &Path) -> io::Result<BlobLock> {
	make_directory(replica)?;
	let file = OpenOptions::new()
		.read(true)
		.write(true)
		.create(true)
		.truncate(false)
		.open(replica.join(LOCK))?;
	file.lock()?;
	Ok(BlobLock(LockFile::new(file)))
}

/// Of these sealed blobs, those that a space of `spaces`, but the one whose folder is named
/// `but`, keeps a key for, as its log file says now; `None` if a log file cannot be read.
fn keyed_in(spaces: &Path, but: Option<&str>, sealed: &[Hash]) -> Option<BTreeSet<Hash>> {
	let mut keyed = BTreeSet::new();
	for entry in fs::read_dir(spaces).ok()? {
		let entry = entry.ok()?;
		if but.is_some() && entry.file_name().to_str() == but {
			continue;
		}
		let log = entry.path().join("log.sqlite");
		if log.is_file() {
			keyed.extend(blob_keys_in(&log, sealed).ok()?);
		}
	}
	Some(keyed)
}

/// Creates a new file in the directory `temporary` of the files that a space is writing.
fn new_temporary(temporary: &Path) -> io::Result<(TemporaryFile, File)> {
	make_directory(temporary)?;
	let path = temporary.join(format!(
		"{}-{}.tmp",
		std::process::id(),
		TEMPORARY_FILES.fetch_add(1, Ordering::Relaxed)
	));
	let file = OpenOptions::new()
		.write(true)
		.create_new(true)
		.open(&path)?;
	Ok((TemporaryFile(path), file))
}

/// The replica's folder that holds a space's log file, at `spaces/<space>/log.sqlite` in it.
pub(crate) fn replica_of_log(log: &Path) -> &Path {
	let own = log.parent().unwrap_or(log);
	let spaces = own.parent().unwrap_or(own);
	spaces.parent().unwrap_or(spaces)
}

/// Makes a directory and those above it that are missing, and syncs each that it made into
/// the one above, so that what is renamed into it outlasts a power cut, as a file moved there
/// from where it was would not otherwise, where the file system allows it.
pub(crate) fn make_directory(directory: &Path) -> io::Result<()> {
	if directory.is_dir() {
		return Ok(());
	}
	let mut missing = vec![directory];
	while let Some(parent) = missing.last().and_then(|last| last.parent()) {
		if parent.as_os_str().is_empty() || parent.is_dir() {
			break;
		}
		missing.push(parent);
	}
	fs::create_dir_all(directory)?;
	for made in missing.into_iter().rev() {
		if let Some(parent) = made.parent() {
			sync_directory(parent);
		}
	}
	Ok(())
}

/// The name of a staged file: `<algorithm>-<digest>`.
pub(crate) fn staged_name(sealed: &Hash) -> String {
	format!("{}-{}", sealed.algorithm().name(), hex(sealed))
}

/// The files in a directory of files being written, each with the sealed hash it was staged
/// under, if it was.
fn staged_files(directory: &Path) -> io::Result<Vec<(PathBuf, Option<Hash>)>> {
	let entries = match fs::read_dir(directory) {
		Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
		entries => entries?,
	};
	let mut files = Vec::new();
	for entry in entries {
		let path = entry?.path();
		let staged = path
			.file_name()
			.and_then(|name| name.to_str())
			.and_then(|name| name.replacen('-', ":", 1).parse().ok());
		files.push((path, staged));
	}
	Ok(files)
}

/// Every file in a blob directory: as the sealed hash its path names, or as its path if it
/// names none.
fn files_in(directory: &Path) -> io::Result<Vec<Result<Hash, PathBuf>>> {
	let mut files = Vec::new();
	for algorithm in entries(directory)? {
		let Some(name) = algorithm.file_name().and_then(|name| name.to_str()) else {
			files.push(Err(algorithm));
			continue;
		};
		if !algorithm.is_dir() {
			files.push(Err(algorithm));
			continue;
		}
		let name = name.to_owned();
		for prefix in entries(&algorithm)? {
			if !prefix.is_dir() {
				files.push(Err(prefix));
				continue;
			}
			for path in entries(&prefix)? {
				let sealed = path
					.file_name()
					.and_then(|digest| digest.to_str())
					.and_then(|digest| format!("{name}:{digest}").parse::<Hash>().ok())
					.filter(|sealed| path.is_file() && place_in(directory, sealed) == path);
				files.push(sealed.ok_or(path));
			}
		}
	}
	Ok(files)
}

/// The digest of a hash in lowercase hexadecimal.
fn hex(hash: &Hash) -> String {
	hash.digest().iter().fold(String::new(), |mut hex, byte| {
		let _ = write!(hex, "{byte:02x}");
		hex
	})
}

/// The paths in a directory, or none if it does not exist.
fn entries(directory: &Path) -> io::Result<Vec<PathBuf>> {
	let entries = match fs::read_dir(directory) {
		Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
		entries => entries?,
	};
	entries.map(|entry| Ok(entry?.path())).collect()
}

/// The names of the files in a directory, none if it does not exist; `None` if it has more
/// than `most` entries, or one that is no plain file, such as a link, or cannot be read.
fn files_up_to(directory: &Path, most: usize) -> Option<BTreeSet<String>> {
	let entries = match fs::read_dir(directory) {
		Err(error) if error.kind() == io::ErrorKind::NotFound => return Some(BTreeSet::new()),
		entries => entries.ok()?,
	};
	let mut names = BTreeSet::new();
	for (n, entry) in entries.enumerate() {
		let entry = entry.ok()?;
		if n >= most || !entry.file_type().ok()?.is_file() {
			return None;
		}
		// A name that is not Unicode is no blob's.
		names.extend(entry.file_name().into_string().ok());
	}
	Some(names)
}

pub(crate) fn ignore_missing(result: io::Result<()>) -> io::Result<()> {
	match result {
		Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
		other => other,
	}
}

/// Syncs a directory, so that a file renamed into it survives a power cut, where the file
/// system allows it. The rename is in place either way.
pub(crate) fn sync_directory(directory: &Path) {
	#[cfg(unix)]
	{
		let _ = File::open(directory).and_then(|directory| directory.sync_all());
	}
	#[cfg(not(unix))]
	let _ = directory;
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Looking for many sealed blobs at once finds those that looking for each does, whatever
	/// else their directories hold.
	#[test]
	fn many_blobs_are_found_as_each_is() {
		let root = nibkeep_testkit::empty_directory(
			std::env::temp_dir(),
			&format!("nibkeep-blobs-found-{}", std::process::id()),
		);
		let space = nibkeep_testkit::TestRng::new("found").space_id();
		let spaces = root.join("spaces").join(space.to_string());
		let blobs = Blobs::of_log(&spaces.join("log.sqlite"), space);
		let all: Vec<Hash> = (0..4_000_u32)
			.map(|n| Hash::of(&n.to_le_bytes()))
			.collect::<BTreeSet<Hash>>()
			.into_iter()
			.collect();
		let of = |byte: u8| -> Vec<Hash> {
			let own = all.iter().filter(|sealed| sealed.digest()[0] == byte);
			own.copied().collect()
		};
		let keep = |sealed: &Hash| {
			let path = blobs.path(sealed);
			fs::create_dir_all(path.parent().expect("a directory")).expect("creates");
			fs::write(path, b"sealed").expect("writes");
		};
		// Directory 0 is missing, 1 holds every other blob, 2 a directory in the place of one,
		// and 3 many files beside them, as where another space keeps more.
		of(1).iter().step_by(2).for_each(keep);
		of(2).iter().skip(1).for_each(keep);
		fs::create_dir(blobs.path(&of(2)[0])).expect("creates");
		of(3).iter().skip(1).for_each(keep);
		let beside = blobs.path(&of(3)[0]).with_file_name("beside");
		for n in 0..of(3).len() * LISTED_FOR_EACH {
			fs::write(beside.with_extension(n.to_string()), b"").expect("writes");
		}
		let looked_for: Vec<Hash> = all
			.iter()
			.copied()
			.filter(|sealed| sealed.digest()[0] < 5)
			.collect();
		let one_by_one = |sealed: &[Hash]| -> Vec<Hash> {
			let held = sealed.iter().filter(|sealed| blobs.holds(sealed));
			held.copied().collect()
		};
		let held = blobs.held_of(&looked_for);
		assert_eq!(held, one_by_one(&looked_for));
		assert!(held.len() > 20, "{} blobs found", held.len());
		// Also one alone in its directory, and in no order.
		for few in [&looked_for[..0], &of(1)[..1], &of(1)[1..2]] {
			assert_eq!(blobs.held_of(few), one_by_one(few));
		}
		let backwards: Vec<Hash> = looked_for.iter().rev().copied().collect();
		assert_eq!(blobs.held_of(&backwards), one_by_one(&backwards));
		let _ = fs::remove_dir_all(&root);
	}
}
