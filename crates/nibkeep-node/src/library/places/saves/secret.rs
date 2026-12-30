//! The saves of secret files. Each is sealed whole to this replica's own key for its secrets, so
//! that it can be kept while the secrets are locked, and read only while they are unlocked
//! ([specification]).
//!
//! [specification]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/storage.md#18-saves

use std::io::Read;

use getrandom::SysRng;
use getrandom::rand_core::UnwrapErr;
use nibkeep_base::cbor::{self, FromCbor as _, ToCbor as _, Value};
use nibkeep_base::{EntityId, Hash, SpaceId};
use nibkeep_crypto::{EncryptionKey, SealedMessage, Zeroizing};
use nibkeep_store::{Keeping, Kept, Save, Saved, StoreError, ToKeep};

use super::KeptSaves;
use crate::NodeError;
use crate::library::Library;

/// The context with which they are sealed.
const CONTEXT: &str = "nibkeep 2026-12 secret saves";

/// The largest secret file that is kept as a save, as it is sealed in memory.
pub(super) const LARGEST: u64 = 16 << 20;

/// What a sealed save is bound to: `[space, folder]`.
fn bound_to(space: SpaceId, folder: EntityId) -> Vec<u8> {
	cbor::encode(&Value::Array(vec![space.to_cbor(), folder.to_cbor()]))
}

/// Keeps a save of a secret file, whose content `content` reads, sealed to `recipient`, unless it
/// takes more than `most` bytes.
pub(super) fn keep(
	keeping: &mut Keeping<'_>,
	save: &ToKeep<'_>,
	(content, recipient): (impl Read, &EncryptionKey),
	most: u64,
) -> Result<Kept, StoreError> {
	// Of the length it had, so that no part of it is left in memory as it grows.
	let length = usize::try_from(save.looks.size.min(LARGEST)).unwrap_or(0);
	let mut plain = Zeroizing::new(Vec::with_capacity(length + 1));
	content.take(LARGEST + 1).read_to_end(&mut plain)?;
	let data = bound_to(save.space, save.folder);
	let sealed =
		SealedMessage::seal(recipient, &plain, CONTEXT, &data, &mut UnwrapErr(SysRng)).to_cbor();
	keeping.keep_sealed(save, &cbor::encode(&sealed), most)
}

impl Library {
	/// The key that the saves of secret files are sealed to on this replica, which only its
	/// secrets open; `None` on one that holds none.
	pub(super) fn secret_saves_key(&self) -> Result<Option<EncryptionKey>, NodeError> {
		if self.secrets_protection()?.is_none() {
			return Ok(None);
		}
		let roster = self.roster(self.info.personal)?;
		Ok(roster.secrets_encryption_of(self.info.replica).cloned())
	}

	/// What a save of a secret file holds, as [`KeptSaves::open_secret`] tells it to a caller
	/// that holds the lock of the places.
	pub(super) fn secret_in(&self, save: &Save) -> Result<Zeroizing<Vec<u8>>, NodeError> {
		let Saved::Secret { sealed } = &save.saved else {
			return Err(NodeError::NoSave(save.id));
		};
		if !self.spaces.contains_key(&save.space) {
			return Err(NodeError::NoSave(save.id));
		}
		let compartment = self.open_compartment()?;
		let key = (self.key_file_on_disk()?.secrets(&compartment)?).decryption;
		let message = self
			.sealed_save(sealed)?
			.ok_or(NodeError::NoSave(save.id))?;
		(cbor::decode(&message).ok())
			.and_then(|message| SealedMessage::from_cbor(&message).ok())
			.and_then(|message| {
				let data = bound_to(save.space, save.folder);
				message.open(&key, CONTEXT, &data).ok()
			})
			.ok_or(NodeError::SealedBefore(save.id))
	}

	/// The message with the hash `sealed`, if a save holds it.
	fn sealed_save(&self, sealed: &Hash) -> Result<Option<Vec<u8>>, NodeError> {
		Ok(self.with_saves(|saves| {
			(saves.open_content(sealed)?)
				.map(|mut reader| {
					let mut message = Vec::new();
					reader.read_to_end(&mut message)?;
					Ok(message)
				})
				.transpose()
		})?)
	}
}

impl KeptSaves<'_> {
	/// What a save of a secret file holds, with the secrets unlocked.
	///
	/// # Errors
	///
	/// Returns [`NodeError::NoSave`] if it is of no secret file, or is not kept any more;
	/// [`NodeError::SecretsLocked`] if the secrets are locked; [`NodeError::SealedBefore`] if
	/// they were set up anew since it was kept; and an error if it cannot be read.
	pub fn open_secret(&self, save: &Save) -> Result<Zeroizing<Vec<u8>>, NodeError> {
		let _locked = self.library.lock_places()?;
		self.library.secret_in(save)
	}
}
