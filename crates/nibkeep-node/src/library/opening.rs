//! Reading sealed blobs in full with their keys, to tell what they hold: the content hash in
//! a blob's key is only a claim of whoever wrapped it, which an infected device can make of
//! anything, until this replica has opened the blob and hashed its content ([log: blob keys]).
//!
//! [log: blob keys]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/log.md#6-blob-keys

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use nibkeep_base::{Hash, SpaceId, cbor};
use nibkeep_log::WrappedBlobKey;
use nibkeep_store::{OpenedCheck, StoreError};

use super::Library;
use crate::NodeError;

/// What this program found as it read sealed blobs with their keys, for each library, by its
/// folder. It is kept in memory alone, as each pass of removals and each sync opens a library
/// of its own, and no file has a place for it: another program reads the blobs again.
static READ: Mutex<BTreeMap<PathBuf, Readings>> = Mutex::new(BTreeMap::new());

/// What this program found as it read a library's sealed blobs.
#[derive(Default)]
struct Readings {
	/// The content of each blob read that a pass has yet to act on, or none where the file
	/// could not be read, so that no pass reads it again.
	held: BTreeMap<(SpaceId, Hash), Option<Hash>>,
	/// The wrapped keys found wrong, by the hashes of their encodings, so that none is taken
	/// again from a device that still has it. Each is bound to its space and its blob.
	wrong: BTreeSet<Hash>,
}

fn readings() -> MutexGuard<'static, BTreeMap<PathBuf, Readings>> {
	READ.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What names a wrapped key among those found wrong.
fn name_of(key: &WrappedBlobKey) -> Hash {
	Hash::of(&cbor::to_vec(key))
}

/// Remembers wrapped blob keys that reading their blobs showed to be wrong, and that the
/// library in `directory` dropped.
pub(crate) fn remember_wrong(directory: &Path, dropped: &[WrappedBlobKey]) {
	readings()
		.entry(directory.to_path_buf())
		.or_default()
		.wrong
		.extend(dropped.iter().map(name_of));
}

/// Whether a sealed blob holds the content that its key claims.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Holds {
	/// This replica opened it and found that content.
	Yes,
	/// It does not: its key was wrong, and is dropped.
	No,
	/// It could not be told now: the blob was not read whole, or is damaged and moved aside.
	Untold,
}

impl Library {
	/// Whether the replica's copy of a sealed blob of a space holds `content`, as its key
	/// claims, and how many bytes were read for it at least: none if this program read it
	/// before. A key found wrong is dropped, as [`nibkeep_store::StoredLog::check_opened_blob`]
	/// says, and a damaged copy moved aside, noted at `now`, so that a sync brings it again.
	///
	/// # Errors
	///
	/// Returns an error if the library lacks the space, or what was found cannot be saved.
	pub(crate) fn blob_holds(
		&mut self,
		space: SpaceId,
		(sealed, content): (&Hash, &Hash),
		now: u64,
		stop: &dyn Fn() -> bool,
	) -> Result<(Holds, u64), NodeError> {
		let known = readings()
			.get(&self.directory)
			.and_then(|readings| readings.held.get(&(space, *sealed)).copied());
		match known {
			Some(Some(held)) if held == *content => return Ok((Holds::Yes, 0)),
			Some(None) => return Ok((Holds::Untold, 0)),
			_ => {}
		}
		let open = self
			.spaces
			.get_mut(&space)
			.ok_or(NodeError::NoSpace(space))?;
		// Only how much there is to read: a file that cannot be opened shows below.
		let size = match open.stored.open_sealed_blob(sealed) {
			Ok(Some((size, _))) => size,
			Ok(None) | Err(_) => 0,
		};
		let holds = match open.stored.check_opened_blob(sealed, &open.keys, stop) {
			Ok(OpenedCheck::Holds(held)) => {
				self.remember_read(space, *sealed, Some(held));
				// Another key of the blob opened since the pass was planned.
				if held == *content {
					Holds::Yes
				} else {
					Holds::Untold
				}
			}
			Ok(OpenedCheck::WrongKey(dropped)) => {
				remember_wrong(&self.directory, &dropped);
				Holds::No
			}
			Ok(OpenedCheck::Damaged) => {
				// One that cannot be moved now is found again by the regular check.
				if !matches!(open.stored.set_aside_blob(sealed), Ok(true)) {
					self.remember_read(space, *sealed, None);
				}
				self.note_aside(now);
				Holds::Untold
			}
			Ok(OpenedCheck::Unread) => Holds::Untold,
			Err(StoreError::Io(_)) => {
				self.remember_read(space, *sealed, None);
				Holds::Untold
			}
			Err(error) => return Err(error.into()),
		};
		Ok((holds, size))
	}

	/// Remembers the content found in a sealed blob, or that it could not be read.
	fn remember_read(&self, space: SpaceId, sealed: Hash, held: Option<Hash>) {
		readings()
			.entry(self.directory.clone())
			.or_default()
			.held
			.insert((space, sealed), held);
	}

	/// Forgets what this program found in sealed blobs of a space, as nothing waits on it any
	/// more.
	pub(crate) fn forget_read(&self, space: SpaceId, sealed: &[Hash]) {
		if let Some(readings) = readings().get_mut(&self.directory) {
			for sealed in sealed {
				readings.held.remove(&(space, *sealed));
			}
		}
	}

	/// Whether this program found a wrapped blob key to be wrong, so that it takes it from
	/// nobody again.
	pub(crate) fn found_wrong(&self, key: &WrappedBlobKey) -> bool {
		readings().get(&self.directory).is_some_and(|readings| {
			!readings.wrong.is_empty() && readings.wrong.contains(&name_of(key))
		})
	}
}
