//! Reading sealed blobs in full with their keys, to tell what they hold: the content hash in
//! a blob's key is only a claim of whoever wrapped it, which an infected device can make of
//! anything, until this replica has opened the blob and hashed its content ([log: blob keys]).
//!
//! [log: blob keys]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/log.md#6-blob-keys

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use nibkeep_base::{Hash, Hasher, SpaceId, cbor};
use nibkeep_crypto::Key;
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
	/// The claims read that something has yet to act on, by the sealed hash and the name of
	/// the key and the content it claims, so that nothing reads them again: whether the claim
	/// was true, or the file could not be read. A claim is as true in one space of the
	/// library as in another, whose blobs share their files.
	read: BTreeMap<(Hash, Hash), bool>,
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

/// What names a claim that a key opens a sealed blob to some content among those read.
fn claim_of(content: &Hash, key: &Key) -> Hash {
	let mut hasher = Hasher::new();
	hasher.update(content.to_string().as_bytes());
	hasher.update(key.expose_bytes());
	hasher.finalize()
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
	/// Whether the replica's copy of a sealed blob of a space holds `content`, as its key of the
	/// kind given, secret or ordinary, claims, and how many bytes were read for it at least:
	/// none if this program read it before. Keys found wrong are dropped, as
	/// [`nibkeep_store::StoredLog::check_opened_blob`] says, and a damaged copy moved aside,
	/// noted at `now`, so that a sync brings it again.
	///
	/// # Errors
	///
	/// Returns an error if the library lacks the space, or what was found cannot be saved.
	pub(crate) fn blob_holds(
		&mut self,
		space: SpaceId,
		(sealed, content, secret): (&Hash, &Hash, bool),
		now: u64,
		stop: &dyn Fn() -> bool,
	) -> Result<(Holds, u64), NodeError> {
		let open = self
			.spaces
			.get_mut(&space)
			.ok_or(NodeError::NoSpace(space))?;
		// Another key of the blob may have been opened since the caller looked.
		let key = match (open.stored.log()).blob_key_as(sealed, secret, &open.keys)? {
			Some(known) if known.content == *content => known.key,
			_ => return Ok((Holds::Untold, 0)),
		};
		let claim = (*sealed, claim_of(content, &key));
		let known = readings()
			.get(&self.directory)
			.and_then(|readings| readings.read.get(&claim).copied());
		match known {
			Some(true) => {
				// A key that says something else may have come since.
				let dropped = open
					.stored
					.prove_blob_key(sealed, (content, &key), &open.keys)?;
				remember_wrong(&self.directory, &dropped);
				return Ok((Holds::Yes, 0));
			}
			Some(false) => return Ok((Holds::Untold, 0)),
			None => {}
		}
		// Only how much there is to read: a file that cannot be opened shows below.
		let size = match open.stored.open_sealed_blob(sealed) {
			Ok(Some((size, _))) => size,
			Ok(None) | Err(_) => 0,
		};
		let checked = (open.stored).check_opened_blob((sealed, secret), &open.keys, stop);
		let holds = match checked {
			Ok(OpenedCheck::Holds { dropped, .. }) => {
				remember_wrong(&self.directory, &dropped);
				self.remember_read(claim, true);
				Holds::Yes
			}
			Ok(OpenedCheck::WrongKey(dropped)) => {
				remember_wrong(&self.directory, &dropped);
				Holds::No
			}
			Ok(OpenedCheck::Damaged) => {
				// One that cannot be moved now is found again by the regular check.
				if !matches!(open.stored.set_aside_blob(sealed), Ok(true)) {
					self.remember_read(claim, false);
				}
				self.note_aside(now);
				Holds::Untold
			}
			Ok(OpenedCheck::Unread) => Holds::Untold,
			Err(StoreError::Io(_)) => {
				self.remember_read(claim, false);
				Holds::Untold
			}
			Err(error) => return Err(error.into()),
		};
		Ok((holds, size))
	}

	/// Whether a sealed copy of `content` that the replica holds in a space, with a key of the
	/// kind given, secret or ordinary, holds it, as reading each of them shows. Wrong keys are
	/// dropped, and damaged copies moved aside, as [`Library::blob_holds`] says, so that the
	/// copies left all hold it, but for those that could not be read. An ordinary content of
	/// which no copy does counts too if it reads whole by a recipe or from a pack.
	///
	/// # Errors
	///
	/// As [`Library::blob_holds`].
	pub(crate) fn holds_opened(
		&mut self,
		space: SpaceId,
		(content, secret): (&Hash, bool),
		now: u64,
	) -> Result<bool, NodeError> {
		let copies: Vec<Hash> = self
			.space(space)?
			.stored
			.held_copies(content, secret)?
			.into_iter()
			.map(|(sealed, _)| sealed)
			.collect();
		let mut held = false;
		for sealed in &copies {
			held |= self.blob_opens(space, (sealed, content, secret), now)?;
		}
		self.forget_read(&copies);
		if !held && !secret {
			let reads = |mut reader| io::copy(&mut reader, &mut io::sink()).is_ok();
			held = self.space(space)?.open_ordinary(content).is_ok_and(reads);
		}
		Ok(held)
	}

	/// Whether the replica's copy of a sealed blob holds `content`, as [`Library::blob_holds`]
	/// tells of each of its keys of the kind given that claims so, until one is right.
	///
	/// # Errors
	///
	/// As [`Library::blob_holds`].
	pub(crate) fn blob_opens(
		&mut self,
		space: SpaceId,
		claim: (&Hash, &Hash, bool),
		now: u64,
	) -> Result<bool, NodeError> {
		loop {
			match self.blob_holds(space, claim, now, &|| false)? {
				// Its wrong key is dropped, and another counts in its place.
				(Holds::No, _) => {}
				(holds, _) => return Ok(holds == Holds::Yes),
			}
		}
	}

	/// Opens the sealed blobs of a space that keys here say to hold one of `contents`, of the
	/// kind given, before a purge destroys their keys everywhere: wrong keys are dropped, so
	/// that the purge leaves a blob that holds something else, and takes one that a wrong key
	/// hid. One that is not here to read goes by its key's word, as a purge on any device
	/// destroys what it can, unless its keys disagree.
	///
	/// # Errors
	///
	/// Returns the errors of [`Library::check_claims_agree`] and [`Library::blob_holds`].
	pub(crate) fn open_claimed(
		&mut self,
		space: SpaceId,
		(contents, secret): (&[Hash], bool),
		now: u64,
	) -> Result<(), NodeError> {
		if contents.is_empty() {
			return Ok(());
		}
		let open = self.space(space)?;
		let claimed = open
			.stored
			.log()
			.claimed_blobs(contents, secret, &open.keys)?;
		let mut opened = BTreeSet::new();
		for sealed in claimed.into_keys() {
			// Each wrong key dropped opens the next one of the blob.
			while let Some((content, secret)) = self.claimed_of(space, &sealed)? {
				match self.blob_holds(space, (&sealed, &content, secret), now, &|| false)? {
					(Holds::No, _) => {}
					(Holds::Yes, _) => {
						opened.insert(sealed);
						break;
					}
					(Holds::Untold, _) => break,
				}
			}
		}
		self.forget_read(&opened.iter().copied().collect::<Vec<Hash>>());
		self.check_claims_agree(space, (contents, secret), |sealed| opened.contains(sealed))
	}

	/// What the key of a sealed blob says it holds, and whether it is a secret one: the secret
	/// key, if this replica opened one, and else the ordinary one.
	///
	/// # Errors
	///
	/// Returns an error if the library lacks the space, or it cannot be read.
	pub(crate) fn claimed_of(
		&self,
		space: SpaceId,
		sealed: &Hash,
	) -> Result<Option<(Hash, bool)>, NodeError> {
		let open = self.space(space)?;
		let log = open.stored.log();
		let key = match log.blob_key_as(sealed, true, &open.keys)? {
			None => log.blob_key_as(sealed, false, &open.keys)?,
			secret => secret,
		};
		Ok(key.map(|key| (key.content, key.is_secret())))
	}

	/// Refuses a purge of `contents` of a space where the keys of a sealed blob disagree on
	/// whether it holds one of them, but for those that `told` says were or can be read. Keys
	/// of a blob that nobody is known to hold refuse nothing, as no device could then tell,
	/// and the purge would wait for good.
	///
	/// # Errors
	///
	/// Returns [`NodeError::BlobKeysDisagree`] if it refuses, and another error if the space
	/// cannot be read.
	pub(crate) fn check_claims_agree(
		&self,
		space: SpaceId,
		(contents, secret): (&[Hash], bool),
		told: impl Fn(&Hash) -> bool,
	) -> Result<(), NodeError> {
		let open = self.space(space)?;
		let log = open.stored.log();
		let untold: BTreeSet<Hash> = log
			.claimed_blobs(contents, secret, &open.keys)?
			.into_iter()
			.filter(|(sealed, disagree)| *disagree && !told(sealed))
			.map(|(sealed, _)| sealed)
			.collect();
		if untold.is_empty()
			|| (!untold.iter().any(|sealed| open.stored.holds_sealed(sealed))
				&& untold.is_disjoint(&self.listed_anywhere(space)?))
		{
			return Ok(());
		}
		let contents: Vec<String> = contents.iter().map(Hash::to_string).collect();
		Err(NodeError::BlobKeysDisagree(contents.join(", ")))
	}

	/// Remembers whether a claim read was true, or the blob could not be read.
	fn remember_read(&self, claim: (Hash, Hash), held: bool) {
		readings()
			.entry(self.directory.clone())
			.or_default()
			.read
			.insert(claim, held);
	}

	/// Forgets what this program found in sealed blobs, as nothing waits on it any more.
	pub(crate) fn forget_read(&self, sealed: &[Hash]) {
		if let Some(readings) = readings().get_mut(&self.directory) {
			readings.read.retain(|(read, _), _| !sealed.contains(read));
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
