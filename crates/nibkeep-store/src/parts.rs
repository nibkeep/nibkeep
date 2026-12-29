//! The parts of sealed blobs that a replica receives through `nibkeep/blob/1`, in
//! `partial/<algorithm>-<digest>` in its folder, written as the bytes come, so that a
//! transfer that stops goes on later from where it stopped ([Storage: parts]).
//!
//! A part is opened, and moved or deleted, only under the replica's blob lock, and written
//! only under a lock of its own, which a writer takes without waiting: so two connections
//! never write one part, and none writes to a file that was moved away meanwhile.
//!
//! [Storage: parts]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/storage.md#3-blobs

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use nibkeep_base::Hash;

use crate::blobs::{Blobs, lock_in, make_directory, staged_name};
use crate::lock_file::LockFile;

/// The directory of the parts, in a replica's folder.
const PARTIAL: &str = "partial";

/// How many bytes of a part are read or written at a time.
const CHUNK: usize = 1024 * 1024;

/// Where the part of a sealed blob is, in the folder `replica`.
fn path_of(replica: &Path, sealed: &Hash) -> PathBuf {
	replica.join(PARTIAL).join(staged_name(sealed))
}

/// How many bytes of a sealed blob the replica whose folder is `replica` holds as a part:
/// 0 if it holds none.
#[must_use]
pub fn part_len(replica: &Path, sealed: &Hash) -> u64 {
	fs::metadata(path_of(replica, sealed)).map_or(0, |metadata| metadata.len())
}

/// Whether a program writes the part of a sealed blob now.
///
/// # Errors
///
/// Returns an error if the blob lock or the part cannot be opened.
pub fn part_in_use(replica: &Path, sealed: &Hash) -> io::Result<bool> {
	let _lock = lock_in(replica)?;
	let file = match File::open(path_of(replica, sealed)) {
		Ok(file) => LockFile::new(file),
		Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
		Err(error) => return Err(error),
	};
	Ok(file.try_lock().is_err())
}

/// The parts that the replica whose folder is `replica` holds, each with when it was last
/// written; a file of another name is passed over.
///
/// # Errors
///
/// Returns an error if the directory cannot be read.
pub fn parts(replica: &Path) -> io::Result<Vec<(Hash, SystemTime)>> {
	let entries = match fs::read_dir(replica.join(PARTIAL)) {
		Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
		entries => entries?,
	};
	let mut found = Vec::new();
	for entry in entries {
		let entry = entry?;
		let Some(sealed) = entry
			.file_name()
			.to_str()
			.and_then(|name| name.replacen('-', ":", 1).parse::<Hash>().ok())
			.filter(|sealed| path_of(replica, sealed) == entry.path())
		else {
			continue;
		};
		if let Ok(written) = entry.metadata().and_then(|metadata| metadata.modified()) {
			found.push((sealed, written));
		}
	}
	found.sort_unstable();
	Ok(found)
}

/// Deletes the part of a sealed blob, unless a program writes it now. Returns whether it
/// did: also when there was none.
///
/// # Errors
///
/// Returns an error if the blob lock cannot be taken, or the part cannot be deleted.
pub fn drop_part(replica: &Path, sealed: &Hash) -> io::Result<bool> {
	let _lock = lock_in(replica)?;
	let path = path_of(replica, sealed);
	let file = match File::open(&path) {
		Ok(file) => LockFile::new(file),
		Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
		Err(error) => return Err(error),
	};
	if file.try_lock().is_err() {
		return Ok(false);
	}
	drop(file);
	match fs::remove_file(&path) {
		Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
		_ => Ok(true),
	}
}

/// A part that this program writes, under its lock.
pub(crate) struct Part {
	replica: PathBuf,
	sealed: Hash,
	file: LockFile,
}

/// What became of a blob that came after a part.
pub(crate) enum Came {
	/// It is whole, has its sealed hash, and is synced: the part is to go in place.
	Whole(Part),
	/// It stopped before it was whole; the part stays.
	Short,
	/// It was written nowhere: another program writes its part, or it does not go on from
	/// the part's end.
	NotWritten,
	/// It turned out not to have its sealed hash, or to be longer than its size; the part
	/// was deleted.
	Wrong,
}

impl Part {
	/// Opens the part of a sealed blob to write it, making it if there is none; `None` if
	/// another program writes it.
	pub(crate) fn open(replica: &Path, sealed: &Hash) -> io::Result<Option<Self>> {
		let _lock = lock_in(replica)?;
		make_directory(&replica.join(PARTIAL))?;
		let file = OpenOptions::new()
			.read(true)
			.write(true)
			.create(true)
			.truncate(false)
			.open(path_of(replica, sealed))
			.map(LockFile::new)?;
		if file.try_lock().is_err() {
			return Ok(None);
		}
		Ok(Some(Self {
			replica: replica.to_owned(),
			sealed: *sealed,
			file,
		}))
	}

	/// Writes the bytes of a blob of `size` bytes from `offset` on, which `bytes` reads, after
	/// the part, as they come; from the start if `offset` is 0. Once the blob is whole, checks
	/// it against its sealed hash: the part held before, read again, and the bytes that came.
	///
	/// # Errors
	///
	/// Returns an error if reading `bytes` or the part fails, or writing the part does. A part
	/// keeps what came if reading `bytes` fails, as when the transfer stops; one whose write
	/// fails, as on a full disk, is deleted, so that it holds no room meanwhile.
	pub(crate) fn receive(self, (size, offset): (u64, u64), bytes: impl Read) -> io::Result<Came> {
		let mut file: &File = &self.file;
		let mut length = file.metadata()?.len();
		if offset != length {
			if offset != 0 {
				return Ok(Came::NotWritten);
			}
			file.set_len(0)?;
			length = 0;
		}
		if length > size {
			self.delete()?;
			return Ok(Came::Wrong);
		}
		// The part held already is read again, as the sealed hash is of the whole blob.
		let mut hasher = nibkeep_base::Hasher::new();
		let mut buffer = vec![0; CHUNK];
		file.seek(SeekFrom::Start(0))?;
		let mut held = file.take(length);
		loop {
			let count = held.read(&mut buffer)?;
			if count == 0 {
				break;
			}
			hasher.update(&buffer[..count]);
		}
		file.seek(SeekFrom::Start(length))?;
		// Written as it comes, unbuffered, so that what came stays if the transfer stops.
		let mut bytes = bytes.take(size - length);
		loop {
			let count = bytes.read(&mut buffer)?;
			if count == 0 {
				break;
			}
			if let Err(error) = file.write_all(&buffer[..count]) {
				return Err(self.dropped(error));
			}
			hasher.update(&buffer[..count]);
			length += count as u64;
		}
		if length < size {
			return Ok(Came::Short);
		}
		if hasher.finalize() != self.sealed {
			self.delete()?;
			return Ok(Came::Wrong);
		}
		if let Err(error) = file.sync_all() {
			return Err(self.dropped(error));
		}
		Ok(Came::Whole(self))
	}

	/// Deletes the part after `error`, a write to it that failed, and returns the error.
	fn dropped(self, error: io::Error) -> io::Error {
		let _ = self.delete();
		error
	}

	/// Moves the part, whole and checked, among the files that the space of `blobs` writes,
	/// under the blob lock, staged to go in place ([`Blobs::stage`]). Returns its path.
	pub(crate) fn stage(self, blobs: &Blobs) -> io::Result<PathBuf> {
		let _lock = lock_in(&self.replica)?;
		let from = path_of(&self.replica, &self.sealed);
		drop(self.file);
		blobs.stage(&from, &self.sealed)
	}

	/// Deletes the part, under the blob lock.
	fn delete(self) -> io::Result<()> {
		let _lock = lock_in(&self.replica)?;
		let path = path_of(&self.replica, &self.sealed);
		drop(self.file);
		match fs::remove_file(path) {
			Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
			_ => Ok(()),
		}
	}
}
