//! The recovery file that an owner device gives a mailbox, signed for each recovery key that opens
//! it ([Mailboxes, section 8](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/mailbox.md#8-recovery-through-a-mailbox)).

use nibkeep_base::cbor::{self, FromCbor, ToCbor, Value};
use nibkeep_base::{Hash, MailboxId};
use nibkeep_crypto::{Ed25519Key, Ed25519Signature, Ed25519SigningKey, KeyId, ShortKey};
use nibkeep_governance::RecoveryFileKey;

use super::message::sorted_by;
use super::{MOST_RECOVERY_FILE, MOST_RECOVERY_KEYS, RecoveryCopy};
use crate::SyncError;
use crate::message::protocol;

/// The context of a file key's signature of a recovery file for a mailbox.
const FILES: &str = "nibkeep 2026-12 recovery file";

/// What a device signs a recovery file with for one recovery key.
#[derive(Debug)]
pub struct RecoverySigner {
	/// The recovery key.
	pub recovery: ShortKey,
	/// The code's file key, as the code signed it.
	pub file_key: RecoveryFileKey,
	/// The file key, to sign with.
	pub signing: Ed25519SigningKey,
}

impl RecoverySigner {
	/// The signer of a code whose recovery key is `recovery`, which signs `signing` as its file
	/// key here, as the code does once when it is named: for tests and the fuzz targets' seeds.
	#[must_use]
	pub fn of(recovery: &nibkeep_crypto::SigningKey, signing: Ed25519SigningKey) -> Self {
		Self {
			recovery: recovery.short_key(),
			file_key: RecoveryFileKey::sign(recovery, signing.verifying_key()),
			signing,
		}
	}
}

/// A recovery file for one mailbox of one relay to keep, signed with the file key of each
/// recovery key that opens it, so that nobody has a relay keep a file for a code that is not
/// theirs.
#[derive(Clone, PartialEq, Eq)]
pub struct SignedRecovery {
	/// One for each recovery key, sorted by its ID.
	keys: Vec<SignedKey>,
	file: Vec<u8>,
}

/// A recovery key, the file key that it signed, and the file key's signature of the file.
#[derive(Clone, Copy, PartialEq, Eq)]
struct SignedKey {
	recovery: ShortKey,
	file_key: RecoveryFileKey,
	signature: Ed25519Signature,
}

impl std::fmt::Debug for SignedRecovery {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("SignedRecovery")
			.field("keys", &self.keys())
			.field("bytes", &self.file.len())
			.finish()
	}
}

impl SignedRecovery {
	/// Signs `file` for the mailbox `mailbox` of the relay whose mailbox endpoint is `relay`,
	/// with each of `signers`.
	#[must_use]
	pub fn sign(
		(relay, mailbox): (&[u8; 32], MailboxId),
		signers: &[RecoverySigner],
		file: Vec<u8>,
	) -> Self {
		let signed = signed((relay, mailbox), &file);
		let mut keys: Vec<SignedKey> = signers
			.iter()
			.map(|signer| SignedKey {
				recovery: signer.recovery,
				file_key: signer.file_key,
				signature: signer.signing.sign(FILES, &signed),
			})
			.collect();
		keys.sort_unstable_by_key(|key| key.recovery.id());
		keys.dedup_by_key(|key| key.recovery.id());
		Self { keys, file }
	}

	/// The IDs of the recovery keys, sorted.
	#[must_use]
	pub fn keys(&self) -> Vec<KeyId> {
		self.keys.iter().map(|key| key.recovery.id()).collect()
	}

	/// Whether a message may carry it.
	pub(super) fn is_in_bounds(&self) -> bool {
		(1..=MOST_RECOVERY_KEYS).contains(&self.keys.len()) && self.file.len() <= MOST_RECOVERY_FILE
	}

	/// The file and the IDs of its recovery keys, if every one signed its file key, and that
	/// the file for this mailbox of this relay.
	pub(super) fn verified(self, at: (&[u8; 32], MailboxId)) -> Option<RecoveryCopy> {
		let signed = signed(at, &self.file);
		let verified = self.keys.iter().all(|key| {
			key.file_key.verifies(&key.recovery)
				&& (key.file_key.key)
					.verify(FILES, &signed, &key.signature)
					.is_ok()
		});
		verified.then(|| RecoveryCopy {
			keys: self.keys(),
			file: self.file,
		})
	}

	/// The two items of `[30]` that hold it.
	pub(super) fn to_items(&self) -> Vec<Value> {
		let keys = self.keys.iter().map(|key| {
			Value::Array(vec![
				key.recovery.to_cbor(),
				key.file_key.key.to_cbor(),
				key.file_key.signature.to_cbor(),
				key.signature.to_cbor(),
			])
		});
		vec![
			Value::Array(keys.collect()),
			Value::Bytes(self.file.clone()),
		]
	}

	/// Reads the two items of `[30]`: the keys, and the bytes of the file.
	pub(super) fn from_items(keys: &Value, file: &[u8]) -> Result<Self, SyncError> {
		if file.len() > MOST_RECOVERY_FILE {
			return Err(SyncError::protocol("a recovery file that is too large"));
		}
		let keys = sorted_by(
			keys,
			MOST_RECOVERY_KEYS,
			"recovery keys",
			signed_key,
			|key| key.recovery.id(),
		)?;
		if keys.is_empty() {
			return Err(SyncError::protocol("a recovery file with no recovery key"));
		}
		Ok(Self {
			keys,
			file: file.to_vec(),
		})
	}
}

/// What the file keys sign: the canonical encoding of `[relay, mailbox, hash]`, the endpoint ID
/// of the relay's mailbox endpoint, the mailbox, and the BLAKE3 hash of the file.
fn signed((relay, mailbox): (&[u8; 32], MailboxId), file: &[u8]) -> Vec<u8> {
	cbor::to_vec(&Value::Array(vec![
		Value::Bytes(relay.to_vec()),
		mailbox.to_cbor(),
		Hash::of(file).to_cbor(),
	]))
}

/// Reads `[recovery key, file key, the recovery key's signature, the file key's signature]`.
fn signed_key(value: &Value) -> Result<SignedKey, SyncError> {
	let Value::Array(items) = value else {
		return Err(SyncError::protocol("a recovery key that is not an array"));
	};
	let [recovery, file_key, signature, of_file] = items.as_slice() else {
		return Err(SyncError::protocol("a recovery key of another form"));
	};
	Ok(SignedKey {
		recovery: ShortKey::from_cbor(recovery).map_err(protocol)?,
		file_key: RecoveryFileKey {
			key: Ed25519Key::from_cbor(file_key).map_err(protocol)?,
			signature: Ed25519Signature::from_cbor(signature).map_err(protocol)?,
		},
		signature: Ed25519Signature::from_cbor(of_file).map_err(protocol)?,
	})
}

#[cfg(test)]
mod tests {
	use nibkeep_crypto::SigningKey;

	use super::*;

	#[test]
	fn a_file_is_kept_only_as_its_recovery_keys_signed_it_for_the_mailbox() {
		let key = |n| Ed25519SigningKey::from_bytes(&[n; 32]);
		let codes = [1, 2].map(|n| SigningKey::from_bytes(&[n; 32]));
		let signers = [
			RecoverySigner::of(&codes[0], key(3)),
			RecoverySigner::of(&codes[1], key(4)),
		];
		let (relay, mailbox) = ([5; 32], MailboxId::from_bytes([6; 16]));
		let signed = SignedRecovery::sign((&relay, mailbox), &signers, b"file".to_vec());
		let mut keys = codes.each_ref().map(|code| code.short_key().id());
		keys.sort_unstable();
		let copy = signed.clone().verified((&relay, mailbox)).expect("signed");
		assert_eq!((&copy.keys[..], &copy.file[..]), (&keys[..], &b"file"[..]));
		// For no other mailbox, nor the same one of another relay.
		let other = MailboxId::from_bytes([7; 16]);
		assert_eq!(signed.clone().verified((&relay, other)), None);
		assert_eq!(signed.clone().verified((&[8; 32], mailbox)), None);
		// No other file.
		let mut changed = signed.clone();
		changed.file = b"another".to_vec();
		assert_eq!(changed.verified((&relay, mailbox)), None);
		// And for no recovery key that did not sign the file key: one key that is another's
		// takes the whole file along.
		let mut borrowed = signed;
		borrowed.keys[1].recovery = SigningKey::from_bytes(&[9; 32]).short_key();
		assert_eq!(borrowed.verified((&relay, mailbox)), None);
		let mut stolen = RecoverySigner::of(&codes[0], key(3));
		stolen.signing = key(4);
		let stolen = SignedRecovery::sign((&relay, mailbox), &[stolen], b"file".to_vec());
		assert_eq!(stolen.verified((&relay, mailbox)), None);
	}
}
