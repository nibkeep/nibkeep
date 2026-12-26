//! The wrapped keys of sealed blobs in the log file, found by what each says: so that a space
//! opens without reading them, and each is opened when its blob is needed ([storage: blob
//! keys]).
//!
//! [storage: blob keys]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/storage.md#2-the-log-file

use std::collections::BTreeMap;

use nibkeep_base::Hash;
use nibkeep_base::cbor;
use nibkeep_log::{Claim, Says, WrappedBlobKey};
use rusqlite::params;

use crate::StoreError;
use crate::file::{LogFile, hash};

/// What the key is derived for that the numbers in `blob_keys` are made with, from the
/// replica's storage key.
pub(crate) const CLAIMS_CONTEXT: &str = "nibkeep 2026-12 claims of blob keys";

/// The table and its indexes, whose rows stay in the order in which the log gave the keys of
/// one blob.
///
/// What a key says is in `says` ([`code`]), and what it names is in numbers that nobody without
/// the replica's storage key foretells ([`LogFile::number`]): the content or the new text in
/// `content`, and the version that a new text was made for in `version`. A number only leads to
/// a blob, whose keys the log then opens.
pub(crate) const TABLE: &str = "
	CREATE TABLE blob_keys (
		k INTEGER PRIMARY KEY,
		sealed BLOB NOT NULL,
		wrapped_key BLOB NOT NULL,
		says INTEGER NOT NULL,
		content INTEGER,
		version INTEGER
	);
	CREATE INDEX blob_keys_by_blob ON blob_keys (substr(sealed, 3, 8));
	CREATE INDEX blob_keys_by_content ON blob_keys (content) WHERE content IS NOT NULL;
	CREATE INDEX blob_keys_by_version ON blob_keys (version) WHERE version IS NOT NULL;
	CREATE INDEX blob_keys_by_kind ON blob_keys (says) WHERE says <> 1;
";

/// The condition that a row is of the sealed blob `?1`: found by the first 8 bytes of the
/// digest, which are indexed, and then told by all of the hash.
pub(crate) const OF_BLOB: &str = "substr(sealed, 3, 8) = substr(?1, 3, 8) AND sealed = ?1";

/// The number in `says` for what a key says: 0 for nothing yet, 1 for a content, 2 for new text,
/// and 3 for a content of a secret field.
const fn code(says: &Says) -> i64 {
	match says {
		Says::Nothing => 0,
		Says::Content(_) => 1,
		Says::Text { .. } => 2,
		Says::Secret => 3,
	}
}

/// What the numbers in the row of a wrapped key are.
type Numbers = (i64, Option<i64>, Option<i64>);

impl LogFile {
	/// The number that stands for a hash a key names, by what it is named as, so that the
	/// numbers of a content and of the version with that content differ.
	fn number(&self, named_as: u8, hash: &Hash) -> i64 {
		let mut named = vec![named_as];
		named.extend(hash.to_multihash());
		let mut first = [0; 8];
		first.copy_from_slice(&self.claims().tag(&named)[..8]);
		i64::from_be_bytes(first)
	}

	fn number_of_content(&self, content: &Hash) -> i64 {
		self.number(1, content)
	}

	fn number_of_text(&self, text: &Hash) -> i64 {
		self.number(2, text)
	}

	fn number_of_version(&self, version: &Hash) -> i64 {
		self.number(3, version)
	}

	/// What the row of a key that says this holds of it.
	fn numbers(&self, says: &Says) -> Numbers {
		let (content, version) = match says {
			Says::Content(content) => (Some(self.number_of_content(content)), None),
			Says::Text { text, version } => (
				Some(self.number_of_text(text)),
				Some(self.number_of_version(version)),
			),
			Says::Nothing | Says::Secret => (None, None),
		};
		(code(says), content, version)
	}

	/// A wrapped key from its row.
	fn wrapped_blob_key(&self, encoded: &[u8]) -> Result<WrappedBlobKey, StoreError> {
		self.count_blob_key();
		cbor::from_slice(encoded)
			.map_err(|error| self.damaged(format!("a stored blob key: {error}")))
	}

	/// The hashes in a column of the rows that a query finds, in ascending order, each once.
	fn blobs_in(
		&self,
		sql: &str,
		parameters: impl rusqlite::Params,
	) -> Result<Vec<Hash>, StoreError> {
		let found: Vec<Vec<u8>> = (self.connection().prepare_cached(sql))
			.and_then(|mut query| query.query_map(parameters, |row| row.get(0))?.collect())
			.map_err(|error| self.failed(error))?;
		let mut found = (found.iter())
			.map(|sealed| self.noted(hash(sealed)))
			.collect::<Result<Vec<Hash>, StoreError>>()?;
		found.sort_unstable();
		found.dedup();
		Ok(found)
	}

	/// The wrapped keys of a sealed blob, as [`nibkeep_log::History::blob_keys`] says.
	pub(crate) fn keys_of_blob(&self, sealed: &Hash) -> Result<Vec<WrappedBlobKey>, StoreError> {
		let gathered = self.gathered().of(sealed);
		if !gathered.is_empty() {
			return Ok(gathered.iter().map(|(key, _)| key.clone()).collect());
		}
		let found: Vec<Vec<u8>> = (self.connection())
			.prepare_cached(&format!(
				"SELECT wrapped_key FROM blob_keys WHERE {OF_BLOB} ORDER BY k"
			))
			.and_then(|mut query| {
				(query.query_map([sealed.to_multihash()], |row| row.get(0))?).collect()
			})
			.map_err(|error| self.failed(error))?;
		(found.iter())
			.map(|encoded| self.wrapped_blob_key(encoded))
			.collect()
	}

	/// Whether the file holds a wrapped key of a sealed blob.
	pub(crate) fn has_key_of_blob(&self, sealed: &Hash) -> Result<bool, StoreError> {
		Ok(!self.gathered().of(sealed).is_empty()
			|| self.exists(
				&format!("SELECT 1 FROM blob_keys WHERE {OF_BLOB}"),
				sealed.to_multihash(),
			)?)
	}

	/// Whether a sealed blob has these wrapped keys, in this order, found by what each says.
	pub(crate) fn keys_of_blob_are(
		&self,
		sealed: &Hash,
		keys: &[(WrappedBlobKey, Says)],
	) -> Result<bool, StoreError> {
		let gathered = self.gathered().of(sealed);
		if !gathered.is_empty() {
			return Ok(gathered == keys);
		}
		let found: Vec<(Vec<u8>, Numbers)> = (self.connection())
			.prepare_cached(&format!(
				"SELECT wrapped_key, says, content, version FROM blob_keys
					WHERE {OF_BLOB} ORDER BY k"
			))
			.and_then(|mut query| {
				query
					.query_map([sealed.to_multihash()], |row| {
						Ok((row.get(0)?, (row.get(1)?, row.get(2)?, row.get(3)?)))
					})?
					.collect()
			})
			.map_err(|error| self.failed(error))?;
		Ok(found.len() == keys.len()
			&& (found.iter().zip(keys)).all(|((encoded, numbers), (wrapped, says))| {
				*encoded == cbor::to_vec(wrapped) && *numbers == self.numbers(says)
			}))
	}

	/// The condition that a row is of a key that says `claim`, and the number that its `?1`
	/// stands for.
	fn saying(&self, claim: Claim) -> (&'static str, i64) {
		let by_kind = "says = ?1 AND says <> 1";
		match claim {
			Claim::Content(content) => ("content = ?1", self.number_of_content(&content)),
			Claim::Text(text) => ("content = ?1", self.number_of_text(&text)),
			Claim::TextOf(version) => ("version = ?1", self.number_of_version(&version)),
			Claim::AnyText => (by_kind, 2),
			Claim::Secret => (by_kind, 3),
			Claim::Unopened => (by_kind, 0),
		}
	}

	/// The sealed blobs with a key that says `claim`, and maybe others, as
	/// [`nibkeep_log::History::blobs_claimed`] says.
	pub(crate) fn blobs_with_claim(&self, claim: Claim) -> Result<Vec<Hash>, StoreError> {
		let (says_it, number) = self.saying(claim);
		let mut found = self.blobs_in(
			&format!("SELECT sealed FROM blob_keys WHERE {says_it}"),
			[number],
		)?;
		let gathered = self.gathered();
		if !gathered.is_empty() {
			found.extend(gathered.claimed(claim));
			found.sort_unstable();
			found.dedup();
		}
		Ok(found)
	}

	/// The wrapped keys of the blobs that [`LogFile::blobs_with_claim`] gives, as
	/// [`nibkeep_log::History::keys_claimed`] says: in one query, as finding a content is what
	/// reading it begins with.
	pub(crate) fn keys_with_claim(
		&self,
		claim: Claim,
	) -> Result<Vec<(Hash, Vec<WrappedBlobKey>)>, StoreError> {
		let (says_it, number) = self.saying(claim);
		// The second condition is `OF_BLOB`, with the blob that was found.
		let rows: Vec<(Vec<u8>, Vec<u8>)> = (self.connection())
			.prepare_cached(&format!(
				"SELECT of_blob.sealed, of_blob.wrapped_key
					FROM (SELECT DISTINCT sealed AS found FROM blob_keys WHERE {says_it})
						CROSS JOIN blob_keys AS of_blob
					WHERE substr(of_blob.sealed, 3, 8) = substr(found, 3, 8)
						AND of_blob.sealed = found
					ORDER BY found, k"
			))
			.and_then(|mut query| {
				(query.query_map([number], |row| Ok((row.get(0)?, row.get(1)?)))?).collect()
			})
			.map_err(|error| self.failed(error))?;
		let mut found: BTreeMap<Hash, Vec<WrappedBlobKey>> = BTreeMap::new();
		for (sealed, encoded) in rows {
			let wrapped = self.wrapped_blob_key(&encoded)?;
			(found.entry(self.noted(hash(&sealed))?).or_default()).push(wrapped);
		}
		let gathered = self.gathered();
		if !gathered.is_empty() {
			for sealed in gathered.claimed(claim) {
				let keys = gathered.of(&sealed).iter().map(|(key, _)| key.clone());
				found.insert(sealed, keys.collect());
			}
		}
		Ok(found.into_iter().collect())
	}

	/// The sealed blobs with a key that says that they hold a content which a key of another
	/// blob says too, and maybe others, as [`nibkeep_log::History::blobs_claimed_alike`] says.
	pub(crate) fn blobs_with_a_claim_shared(&self) -> Result<Vec<Hash>, StoreError> {
		let mut found = self.blobs_in(
			"SELECT sealed FROM blob_keys WHERE says = 1 AND content IN (
				SELECT content FROM blob_keys WHERE content IS NOT NULL
					GROUP BY content HAVING count(*) > 1
			)",
			[],
		)?;
		for sealed in self.gathered().sealed() {
			for (_, says) in self.gathered().of(&sealed) {
				if let Says::Content(content) = says {
					found.extend(self.blobs_with_claim(Claim::Content(*content))?);
				}
			}
		}
		found.sort_unstable();
		found.dedup();
		Ok(found)
	}

	/// The sealed blobs that the file holds wrapped keys for, in ascending order.
	pub(crate) fn blobs_with_keys(&self) -> Result<Vec<Hash>, StoreError> {
		let mut found = self.blobs_in("SELECT sealed FROM blob_keys", [])?;
		let gathered = self.gathered();
		if !gathered.is_empty() {
			found.extend(gathered.sealed());
			found.sort_unstable();
			found.dedup();
		}
		Ok(found)
	}

	/// Every wrapped key of a sealed blob, as [`nibkeep_log::History::all_blob_keys`] says.
	pub(crate) fn keys_of_blobs(&self) -> Result<Vec<(Hash, WrappedBlobKey)>, StoreError> {
		let connection = self.connection();
		let mut query = connection
			.prepare_cached("SELECT sealed, wrapped_key FROM blob_keys ORDER BY k")
			.map_err(|error| self.failed(error))?;
		let mut rows = query.query([]).map_err(|error| self.failed(error))?;
		let mut keys = Vec::new();
		while let Some(row) = rows.next().map_err(|error| self.failed(error))? {
			let read =
				(|| -> rusqlite::Result<(Vec<u8>, Vec<u8>)> { Ok((row.get(0)?, row.get(1)?)) })();
			let (sealed, encoded) = read.map_err(|error| self.failed(error))?;
			keys.push((self.noted(hash(&sealed))?, self.wrapped_blob_key(&encoded)?));
		}
		let gathered = self.gathered().all();
		keys.extend(gathered.map(|(sealed, key)| (sealed, key.clone())));
		// Those of one blob stay in their order.
		keys.sort_by_key(|(sealed, _)| *sealed);
		Ok(keys)
	}

	/// Keeps these wrapped keys for a sealed blob in place of those before, in the transaction
	/// that has begun; or in memory, if they are gathered.
	pub(crate) fn set_keys_of_blob(
		&mut self,
		sealed: Hash,
		keys: &[(WrappedBlobKey, Says)],
	) -> Result<(), StoreError> {
		if self.gathers(&sealed) {
			self.gather(sealed, keys);
			return Ok(());
		}
		self.write_keys_of_blob(&sealed, keys)
	}

	fn write_keys_of_blob(
		&self,
		sealed: &Hash,
		keys: &[(WrappedBlobKey, Says)],
	) -> Result<(), StoreError> {
		let sealed = sealed.to_multihash();
		self.write(
			&format!("DELETE FROM blob_keys WHERE {OF_BLOB}"),
			params![sealed],
		)?;
		for (wrapped, says) in keys {
			let (says, content, version) = self.numbers(says);
			self.write(
				"INSERT INTO blob_keys (sealed, wrapped_key, says, content, version)
					VALUES (?1, ?2, ?3, ?4, ?5)",
				params![sealed, cbor::to_vec(wrapped), says, content, version],
			)?;
		}
		Ok(())
	}

	/// Writes the keys that were gathered, in the transaction that has begun. They are in memory
	/// no more, whatever becomes of it.
	pub(crate) fn save_gathered_keys(&mut self) -> Result<(), StoreError> {
		let gathered = self.take_gathered();
		for sealed in gathered.sealed() {
			self.write_keys_of_blob(&sealed, gathered.of(&sealed))?;
		}
		Ok(())
	}
}
