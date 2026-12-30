//! Keeps the spaces of a NibKeep replica on disk: the log of each space in an SQLite
//! database, and the sealed blobs in files of their own, which the replica's spaces share.
//! Indexes and search are built from the log in memory. Databases encrypted at rest, for
//! what is derived from the log, go through a VFS of the store's own.
//!
//! The format is specified in `docs/spec/storage.md`.

#![cfg_attr(test, allow(clippy::disallowed_methods, clippy::disallowed_macros))]

mod blob_keys;
mod blobs;
mod changes;
mod copy;
mod damage;
mod drafts;
mod encrypted;
mod error;
mod file;
mod gone;
mod index;
mod lines;
mod lock;
mod lock_file;
mod marks;
mod parts;
mod rows;
mod salvage;
mod saves;
mod small;
mod state_file;
mod stored;
mod version1;

pub use blobs::{HeldBlob, ReplicaBlobs, blob_directory, hash_file, place_in};
pub use changes::{Changes, MemoryChanges, Of};
pub use copy::{CopiedBlobs, CopiedItem, take_copied_log};
pub use damage::{Damage, found_damaged};
pub use drafts::{KeptDrafts, KeptRecord, KnownVersions, NewPart, PartBytes};
pub use encrypted::EncryptedDatabase;
pub use error::StoreError;
pub use file::{KeptRow, LogFile, PlaceCheck, StoredPage, StoredPageId};
pub use gone::LogChanges;
pub use index::{Found, holds_words};
pub use lock_file::LockFile;
pub use parts::{drop_part, part_in_use, part_len, parts};
pub use saves::{Keeping, Kept, Looks, PackWhen, Save, SaveId, Saved, SavedContent, Saves, ToKeep};
pub use small::RepairedBlobs;
pub use state_file::{Mark, SpecialFields, StateFile};
pub use stored::{
	Before, BlobInventory, By, ContentReader, Counts, Going, Left, Loose, Made, OpenedCheck,
	PackReadBack, Packed, Packs, Repaired, SealedCheck, Spare, StalePack, StoredLog, Ticks,
	log_path,
};
