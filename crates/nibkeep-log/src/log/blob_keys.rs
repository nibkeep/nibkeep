//! The keys of sealed blobs. Their wrapped keys are kept in the history, which finds a blob by
//! what they say, and are opened when they are asked for. In memory are only the secret blob
//! keys, while the secrets are unlocked ([log: blob keys]).
//!
//! [log: blob keys]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/log.md#6-blob-keys

use std::collections::{BTreeMap, BTreeSet};

use nibkeep_base::{ChangeId, Hash};
use nibkeep_crypto::Key;
use nibkeep_crypto::rand_core::CryptoRng;
use nibkeep_model::storage::Statements;

use super::{Kept, Log, WRAPPED_KEYS_PER_BLOB};
use crate::history::History;
use crate::keys::Opened;
use crate::{BlobKey, Claim, KeyOf, LogError, Says, SpaceKeys, WrappedBlobKey};

/// The secret blob keys that the replica opened, which it forgets when it locks its secrets.
#[derive(Debug, Default)]
pub(super) struct SecretBlobs {
	/// By sealed hash.
	keys: BTreeMap<Hash, BlobKey>,
	/// The sealed hashes of the blobs that they say to hold each content.
	contents: BTreeMap<Hash, BTreeSet<Hash>>,
}

impl SecretBlobs {
	/// Keeps the key that a sealed blob has now, if it is a secret one, and else none.
	fn set(&mut self, sealed: Hash, key: Option<&BlobKey>) {
		if let Some(before) = self.keys.remove(&sealed)
			&& let Some(blobs) = self.contents.get_mut(&before.content)
		{
			blobs.remove(&sealed);
			if blobs.is_empty() {
				self.contents.remove(&before.content);
			}
		}
		if let Some(key) = key.filter(|key| key.is_secret()) {
			(self.contents.entry(key.content).or_default()).insert(sealed);
			self.keys.insert(sealed, key.clone());
		}
	}

	/// The sealed blobs that hold a content, as their keys say, ordered by hash.
	fn holding(&self, content: &Hash) -> impl Iterator<Item = (&Hash, &BlobKey)> {
		(self.contents.get(content).into_iter().flatten())
			.filter_map(|sealed| self.keys.get_key_value(sealed))
	}

	/// Forgets them all.
	pub(super) fn clear(&mut self) {
		*self = Self::default();
	}
}

/// A wrapped key of a sealed blob, with what it gave.
struct Candidate {
	wrapped: WrappedBlobKey,
	opened: Opened,
}

impl Candidate {
	/// The key it gave, if it gave one.
	const fn key(&self) -> Option<&BlobKey> {
		match &self.opened {
			Opened::Key(key) => Some(key),
			Opened::Secret | Opened::Unchecked | Opened::Bad => None,
		}
	}

	/// Whether it is a secret blob key, opened or not. `None` if the replica cannot tell.
	fn is_secret(&self) -> Option<bool> {
		match &self.opened {
			Opened::Key(key) => Some(key.is_secret()),
			Opened::Secret => Some(true),
			Opened::Unchecked | Opened::Bad => None,
		}
	}
}

/// Drops those that do not open. Those that cannot be opened yet go last, so that none of them
/// takes the place of one that opened before it.
fn settle(candidates: &mut Vec<Candidate>) {
	candidates.retain(|candidate| !matches!(candidate.opened, Opened::Bad));
	candidates.sort_by_key(|candidate| matches!(candidate.opened, Opened::Unchecked));
}

/// Whether there is room for the last of these, which came last, once those make room for it
/// that the replica cannot check: [`WRAPPED_KEYS_PER_BLOB`] ordinary keys have places of their
/// own, and so do as many secret ones, so that whoever forges keys of one kind keeps out none
/// of the other. Keys that it cannot check have the places that both leave of the first few.
fn make_room(candidates: &mut Vec<Candidate>) -> bool {
	let Some(kind) = candidates.last().map(Candidate::is_secret) else {
		return true;
	};
	let of_its_kind = (candidates.iter())
		.filter(|candidate| candidate.is_secret() == kind)
		.count();
	if of_its_kind > WRAPPED_KEYS_PER_BLOB {
		return false;
	}
	while candidates.len() > WRAPPED_KEYS_PER_BLOB {
		let unchecked =
			(candidates.iter()).position(|known| matches!(known.opened, Opened::Unchecked));
		match unchecked {
			Some(_) if kind.is_none() => return false,
			Some(unchecked) => {
				candidates.remove(unchecked);
			}
			None => break,
		}
	}
	true
}

/// The key of a blob that counts, of those of one kind that its wrapped keys gave: the first of
/// those that rank highest ([`KeyOf::rank`]).
fn counting<'a>(keys: impl IntoIterator<Item = &'a BlobKey>) -> Option<&'a BlobKey> {
	let mut counting: Option<&BlobKey> = None;
	for key in keys {
		if counting.is_none_or(|first| key.of.rank() > first.of.rank()) {
			counting = Some(key);
		}
	}
	counting
}

/// The key that counts of the secret ones that these wrapped keys gave, or of the ordinary
/// ones.
fn counting_as(candidates: &[Candidate], secret: bool) -> Option<&BlobKey> {
	counting(
		(candidates.iter())
			.filter_map(Candidate::key)
			.filter(|key| key.is_secret() == secret),
	)
}

/// What the wrapped keys of a sealed blob say of it together ([`Log::said_of_blob`]).
#[derive(Clone, Debug)]
pub enum SaidOfBlob {
	/// All say the same, as this one does.
	One(BlobKey),
	/// They name several contents or blob keys, none of them as a secret, and reading the blob
	/// tells which is right ([`Log::prove_blob_key`]). This one counts until then.
	Several(BlobKey),
	/// The replica cannot tell, nor would reading the blob: it lacks what opens one of them, or
	/// has as many as it keeps of a kind, so that it may have left out the blob's own; or they
	/// differ in what the content is of; or there is none.
	Untold,
}

/// What these wrapped keys of a blob say together.
fn said_together(candidates: &[Candidate]) -> SaidOfBlob {
	let keys: Vec<&BlobKey> = candidates.iter().filter_map(Candidate::key).collect();
	let secret = keys.iter().filter(|key| key.is_secret()).count();
	let most = secret.max(keys.len() - secret);
	let Some(first) = counting(keys.iter().copied()) else {
		return SaidOfBlob::Untold;
	};
	if keys.len() < candidates.len() || most >= WRAPPED_KEYS_PER_BLOB {
		return SaidOfBlob::Untold;
	}
	let agree = |key: &&BlobKey| key.is(&first.content, &first.key);
	if !keys.iter().all(agree) && secret == 0 {
		SaidOfBlob::Several(first.clone())
	} else if (keys.iter()).all(|key| agree(key) && key.of == first.of) {
		SaidOfBlob::One(first.clone())
	} else {
		SaidOfBlob::Untold
	}
}

/// What the history is told of a blob's wrapped keys.
fn stored(candidates: &[Candidate]) -> Vec<(WrappedBlobKey, Says)> {
	(candidates.iter())
		.map(|candidate| (candidate.wrapped.clone(), candidate.opened.says()))
		.collect()
}

impl<S: Statements, H: History<Error = S::Error>> Log<S, H> {
	/// Adds the key of a blob that this replica sealed, wrapped with the newest space key, so
	/// that the replica can read the blob and pass the key on. The key of a purged sealed
	/// blob is ignored.
	///
	/// # Errors
	///
	/// Returns [`LogError::Storage`] if the history cannot be read or written.
	pub fn add_blob_key(
		&mut self,
		content: Hash,
		sealed: Hash,
		key: Key,
		keys: &SpaceKeys,
		rng: &mut impl CryptoRng,
	) -> Result<(), LogError> {
		let of = KeyOf::Content;
		self.add_own_key(sealed, BlobKey { content, key, of }, keys, rng)
	}

	/// Adds the key of new text that this replica sealed apart for the recipe of a version, as
	/// [`Log::add_blob_key`] adds that of a content: the wrapped key names `version`, the
	/// version's content hash, so that every replica knows whose text it is said to be.
	///
	/// # Errors
	///
	/// As [`Log::add_blob_key`].
	pub fn add_text_key(
		&mut self,
		(text, version): (Hash, Hash),
		sealed: Hash,
		key: Key,
		keys: &SpaceKeys,
		rng: &mut impl CryptoRng,
	) -> Result<(), LogError> {
		let own = BlobKey {
			content: text,
			key,
			of: KeyOf::Text(version),
		};
		self.add_own_key(sealed, own, keys, rng)
	}

	/// Adds the key of a blob of a secret field that this replica sealed, wrapped with the
	/// newest secrets key inside the newest space key, so that only a replica that holds the
	/// secrets can read the blob, and every replica can pass the key on. The key of a purged
	/// sealed blob is ignored.
	///
	/// # Errors
	///
	/// Returns [`LogError::SecretsLocked`] if `keys` hold no secrets key, and
	/// [`LogError::Storage`] if the history cannot be read or written.
	pub fn add_secret_blob_key(
		&mut self,
		content: Hash,
		sealed: Hash,
		key: Key,
		keys: &SpaceKeys,
		rng: &mut impl CryptoRng,
	) -> Result<(), LogError> {
		if keys.newest_secrets().is_none() {
			return Err(LogError::SecretsLocked);
		}
		let of = KeyOf::Secret;
		self.add_own_key(sealed, BlobKey { content, key, of }, keys, rng)
	}

	/// Wraps a blob key that this replica made, and keeps it, first among the wrapped keys of
	/// its blob, unless one of its kind opens.
	fn add_own_key(
		&mut self,
		sealed: Hash,
		own: BlobKey,
		keys: &SpaceKeys,
		rng: &mut impl CryptoRng,
	) -> Result<(), LogError> {
		if self.read(self.history.is_blob_purged(&sealed))? {
			return Ok(());
		}
		let mut candidates = self.read(self.candidates(&sealed, keys))?;
		if counting_as(&candidates, own.is_secret()).is_some() {
			return Ok(());
		}
		let (content, key) = (&own.content, &own.key);
		let wrapped = if own.is_secret() {
			WrappedBlobKey::wrap_secret(self.space, &sealed, content, key, keys, rng)
				.ok_or(LogError::SecretsLocked)?
		} else {
			let version = own.version();
			let own = (content, key, version.as_ref());
			WrappedBlobKey::wrap(self.space, &sealed, own, keys, rng)
		};
		let opened = Opened::Key(own);
		candidates.push(Candidate { wrapped, opened });
		// Kept in any case, as none of its kind opens, and nobody else may have it yet.
		make_room(&mut candidates);
		candidates.rotate_right(1);
		self.keep_candidates(sealed, candidates)
	}

	/// The wrapped keys that the history has for a sealed blob, opened as far as `keys` do, in
	/// order.
	fn candidates(&self, sealed: &Hash, keys: &SpaceKeys) -> Result<Vec<Candidate>, S::Error> {
		Ok(self.opened(sealed, self.history.blob_keys(sealed)?, keys))
	}

	/// These wrapped keys of a sealed blob, opened as far as `keys` do.
	fn opened(
		&self,
		sealed: &Hash,
		wrapped: Vec<WrappedBlobKey>,
		keys: &SpaceKeys,
	) -> Vec<Candidate> {
		(wrapped.into_iter())
			.map(|wrapped| {
				let opened = wrapped.open(self.space, sealed, keys);
				Candidate { wrapped, opened }
			})
			.collect()
	}

	/// Keeps the wrapped keys of a sealed blob that are to stay of these, in place of those
	/// before.
	fn keep_candidates(
		&mut self,
		sealed: Hash,
		mut candidates: Vec<Candidate>,
	) -> Result<(), LogError> {
		settle(&mut candidates);
		let kept = self.history.set_blob_keys(sealed, &stored(&candidates));
		self.read(kept)?;
		(self.secret_blobs).set(sealed, counting_as(&candidates, true));
		Ok(())
	}

	/// Opens a sealed blob's wrapped keys as far as `keys` do, and keeps a secret one in memory.
	/// Those that do not open with the keys they name are dropped, as [`settle`] says, and the
	/// history is told what the others say, if it had it otherwise.
	fn open_blob_key(&mut self, sealed: Hash, keys: &SpaceKeys) -> Result<(), LogError> {
		let mut candidates = self.read(self.candidates(&sealed, keys))?;
		settle(&mut candidates);
		let stored = stored(&candidates);
		if !self.read(self.history.blob_keys_are(&sealed, &stored))? {
			let kept = self.history.set_blob_keys(sealed, &stored);
			self.read(kept)?;
		}
		(self.secret_blobs).set(sealed, counting_as(&candidates, true));
		Ok(())
	}

	/// Opens the wrapped blob keys that `keys` allow and that the replica could not open before,
	/// for example after it received an older space key.
	///
	/// # Errors
	///
	/// Returns [`LogError::Storage`] if the history cannot be read or written.
	pub fn open_blob_keys(&mut self, keys: &SpaceKeys) -> Result<(), LogError> {
		for sealed in self.read(self.history.blobs_claimed(Claim::Unopened))? {
			self.open_blob_key(sealed, keys)?;
		}
		Ok(())
	}

	/// Opens the secret blob keys that `keys` allow, and keeps them in memory until the secrets
	/// are locked ([`Log::lock_secrets`]).
	///
	/// # Errors
	///
	/// Returns [`LogError::Storage`] if the history cannot be read or written.
	pub fn open_secret_blob_keys(&mut self, keys: &SpaceKeys) -> Result<(), LogError> {
		for sealed in self.read(self.history.blobs_claimed(Claim::Secret))? {
			self.open_blob_key(sealed, keys)?;
		}
		Ok(())
	}

	/// Opens every wrapped blob key, as a check, and returns the sealed blobs with one that
	/// does not open with the keys it names, or that the history does not find by what it says,
	/// ordered by hash. [`Log::mend_blob_keys`] sets them right.
	///
	/// # Errors
	///
	/// Returns an error if the history cannot be read.
	pub fn check_blob_keys(&self, keys: &SpaceKeys) -> Result<Vec<Hash>, S::Error> {
		let mut found = Vec::new();
		for sealed in self.history.keyed_blobs()? {
			let mut candidates = self.candidates(&sealed, keys)?;
			settle(&mut candidates);
			if !self.history.blob_keys_are(&sealed, &stored(&candidates))? {
				found.push(sealed);
			}
		}
		Ok(found)
	}

	/// Opens the wrapped keys of these sealed blobs, drops those that do not open with the keys
	/// they name, and has the history find the others by what they say.
	///
	/// # Errors
	///
	/// Returns [`LogError::Storage`] if the history cannot be read or written.
	pub fn mend_blob_keys(&mut self, sealed: &[Hash], keys: &SpaceKeys) -> Result<(), LogError> {
		for sealed in sealed {
			self.open_blob_key(*sealed, keys)?;
		}
		Ok(())
	}

	/// Whether this replica opened a secret blob key for a sealed blob: one of a blob of a
	/// secret field, which only a replica that holds the secrets opens, while they are
	/// unlocked.
	#[must_use]
	pub fn is_secret_blob(&self, sealed: &Hash) -> bool {
		self.secret_blobs.keys.contains_key(sealed)
	}

	/// Receives a wrapped blob key from another replica, and opens it if `keys` hold the
	/// space key it needs, and for a secret blob key the secrets key too. A wrapped key that
	/// does not open with the keys it names is dropped, and a key of a purged sealed blob is
	/// ignored. One whose space key the replica holds is kept even when the replica keeps the
	/// most it does for one blob, in place of one whose space key it lacks, so that wrapped
	/// keys it cannot check never crowd out a good one; a secret blob key that waits for the
	/// secrets is never replaced, as it may be the good one. Ordinary and secret keys of one
	/// blob are kept beside each other, as either may be forged, until the replica has read
	/// the whole blob with one of them ([`Log::prove_blob_key`]).
	///
	/// # Errors
	///
	/// Returns [`LogError::Storage`] if the history cannot be read or written.
	pub fn receive_blob_key(
		&mut self,
		sealed: Hash,
		wrapped: WrappedBlobKey,
		keys: &SpaceKeys,
	) -> Result<(), LogError> {
		if self.read(self.history.is_blob_purged(&sealed))? {
			return Ok(());
		}
		let mut candidates = self.read(self.candidates(&sealed, keys))?;
		if (candidates.iter()).any(|known| known.wrapped == wrapped) {
			return Ok(());
		}
		let opened = wrapped.open(self.space, &sealed, keys);
		// Which may make room.
		settle(&mut candidates);
		candidates.push(Candidate { wrapped, opened });
		let bad = matches!(
			candidates.last(),
			Some(Candidate {
				opened: Opened::Bad,
				..
			})
		);
		if bad || !make_room(&mut candidates) {
			return Ok(());
		}
		self.keep_candidates(sealed, candidates)
	}

	/// The wrapped keys this replica has for a sealed blob.
	///
	/// # Errors
	///
	/// Returns an error if the history cannot be read.
	pub fn wrapped_blob_keys_of(&self, sealed: &Hash) -> Result<Vec<WrappedBlobKey>, S::Error> {
		self.history.blob_keys(sealed)
	}

	/// Whether this replica has a wrapped key for a sealed blob, so that the blob is one of the
	/// space's.
	///
	/// # Errors
	///
	/// Returns an error if the history cannot be read.
	pub fn has_blob_key(&self, sealed: &Hash) -> Result<bool, S::Error> {
		self.history.has_blob_key(sealed)
	}

	/// The sealed blobs that this replica has wrapped keys for, ordered by hash.
	///
	/// # Errors
	///
	/// Returns an error if the history cannot be read.
	pub fn keyed_blobs(&self) -> Result<Vec<Hash>, S::Error> {
		self.history.keyed_blobs()
	}

	/// The wrapped blob keys this replica has, by sealed hash, for other replicas.
	///
	/// # Errors
	///
	/// Returns an error if the history cannot be read.
	pub fn wrapped_blob_keys(&self) -> Result<Vec<(Hash, WrappedBlobKey)>, S::Error> {
		self.history.all_blob_keys()
	}

	/// The key of a sealed blob of the kind given: the secret one that this replica opened with
	/// the secrets, while they are unlocked, or the ordinary one that `keys` open. It is what
	/// whoever wrapped it claims, until the whole blob was read with it.
	///
	/// # Errors
	///
	/// Returns an error if the history cannot be read.
	pub fn blob_key_as(
		&self,
		sealed: &Hash,
		secret: bool,
		keys: &SpaceKeys,
	) -> Result<Option<BlobKey>, S::Error> {
		if secret {
			return Ok(self.secret_blobs.keys.get(sealed).cloned());
		}
		Ok(counting_as(&self.candidates(sealed, keys)?, false).cloned())
	}

	/// The key of a sealed blob, as [`Log::blob_key_as`] opens it: the secret one, if the
	/// replica opened one, and else the ordinary one, unless a secret one waits for the secrets.
	/// A blob may have both, one of which is forged, until one is proven
	/// ([`Log::prove_blob_key`]), and is taken for a secret one until then. So this is for what
	/// must take no secret for ordinary content; what looks for a content asks for the keys of
	/// that ([`Log::blob_keys`]).
	///
	/// # Errors
	///
	/// Returns an error if the history cannot be read.
	pub fn opened_blob_key(
		&self,
		sealed: &Hash,
		keys: &SpaceKeys,
	) -> Result<Option<BlobKey>, S::Error> {
		if let Some(secret) = self.blob_key_as(sealed, true, keys)? {
			return Ok(Some(secret));
		}
		let candidates = self.candidates(sealed, keys)?;
		if (candidates.iter()).any(|known| known.is_secret() == Some(true)) {
			return Ok(None);
		}
		Ok(counting_as(&candidates, false).cloned())
	}

	/// What the wrapped keys of a sealed blob say of it together. As any device of the space can
	/// make a key that says anything, a replica that lets a blob go without reading it, or has
	/// something else let it go, does so only where all say the same.
	///
	/// # Errors
	///
	/// Returns an error if the history cannot be read.
	pub fn said_of_blob(&self, sealed: &Hash, keys: &SpaceKeys) -> Result<SaidOfBlob, S::Error> {
		Ok(said_together(&self.candidates(sealed, keys)?))
	}

	/// The content that the key of a sealed blob says it seals, as [`Log::opened_blob_key`]
	/// opens it.
	///
	/// # Errors
	///
	/// Returns an error if the history cannot be read.
	pub fn content_of_sealed(
		&self,
		sealed: &Hash,
		keys: &SpaceKeys,
	) -> Result<Option<Hash>, S::Error> {
		Ok((self.opened_blob_key(sealed, keys)?).map(|key| key.content))
	}

	/// The ordinary key of every sealed blob that has one which `keys` open, as
	/// [`Log::blob_key_as`] opens it, by sealed hash: for what looks at all of them, as it reads
	/// them in one go.
	///
	/// # Errors
	///
	/// Returns an error if the history cannot be read.
	pub fn all_ordinary_blob_keys(
		&self,
		keys: &SpaceKeys,
	) -> Result<BTreeMap<Hash, BlobKey>, S::Error> {
		let mut opened: BTreeMap<Hash, BlobKey> = BTreeMap::new();
		for (sealed, wrapped) in self.history.all_blob_keys()? {
			// The keys of one blob come in order, so the first that ranks highest stays.
			if let Opened::Key(key) = wrapped.open(self.space, &sealed, keys)
				&& !key.is_secret()
				&& (opened.get(&sealed)).is_none_or(|first| key.of.rank() > first.of.rank())
			{
				opened.insert(sealed, key);
			}
		}
		Ok(opened)
	}

	/// The secret blob keys that this replica opened, by sealed hash: none while the secrets
	/// are locked.
	#[must_use]
	pub const fn all_secret_blob_keys(&self) -> &BTreeMap<Hash, BlobKey> {
		&self.secret_blobs.keys
	}

	/// The sealed blobs whose ordinary key is one that `is_it` looks for, of those that the
	/// history names for `claim`, ordered by hash.
	fn claimed(
		&self,
		claim: Claim,
		keys: &SpaceKeys,
		is_it: impl Fn(&BlobKey) -> bool,
	) -> Result<Vec<(Hash, BlobKey)>, S::Error> {
		let mut found = Vec::new();
		for (sealed, wrapped) in self.history.keys_claimed(claim)? {
			let candidates = self.opened(&sealed, wrapped, keys);
			if let Some(key) = counting_as(&candidates, false)
				&& is_it(key)
			{
				found.push((sealed, key.clone()));
			}
		}
		Ok(found)
	}

	/// The sealed blobs with a key that `is_it` looks for, whether or not another counts, of
	/// those that the history names for `claim`, ordered by hash.
	fn said(
		&self,
		claim: Claim,
		keys: &SpaceKeys,
		is_it: impl Fn(&BlobKey) -> bool,
	) -> Result<Vec<(Hash, BlobKey)>, S::Error> {
		let mut found = Vec::new();
		for (sealed, wrapped) in self.history.keys_claimed(claim)? {
			let candidates = self.opened(&sealed, wrapped, keys);
			let said = candidates.iter().filter_map(Candidate::key);
			found.extend(
				said.filter(|key| is_it(key))
					.map(|key| (sealed, key.clone())),
			);
		}
		Ok(found)
	}

	/// The ordinary keys that `keys` open for the content with the hash `content`, by the
	/// sealed hash of the blob each key seals. There are several when replicas sealed the
	/// same content before they learned of each other's keys. A blob is among them also where
	/// another key of it says something else, so that no key hides a content.
	///
	/// The content hash is what the wrapped keys claim, which only reading the whole sealed
	/// blob checks. These keys are therefore for reading, never for sealing other content.
	///
	/// # Errors
	///
	/// Returns an error if the history cannot be read.
	pub fn ordinary_blob_keys(
		&self,
		content: &Hash,
		keys: &SpaceKeys,
	) -> Result<Vec<(Hash, BlobKey)>, S::Error> {
		self.said(Claim::Content(*content), keys, |key| {
			key.of == KeyOf::Content && key.content == *content
		})
	}

	/// The contents that `keys` open the ordinary keys of two sealed blobs or more for, each
	/// with the sealed hashes of those blobs, in ascending order: none that has a secret blob
	/// key too, opened or not, nor one that a key calls new text with that content.
	///
	/// # Errors
	///
	/// Returns an error if the history cannot be read.
	pub fn contents_sealed_twice(
		&self,
		keys: &SpaceKeys,
	) -> Result<BTreeMap<Hash, Vec<Hash>>, S::Error> {
		let mut contents: BTreeMap<Hash, Vec<Hash>> = BTreeMap::new();
		for sealed in self.history.blobs_claimed_alike()? {
			let candidates = self.candidates(&sealed, keys)?;
			if let Some(key) = counting_as(&candidates, false)
				&& key.of == KeyOf::Content
				&& !(candidates.iter()).any(|known| {
					known.is_secret() == Some(true)
						|| (known.key()).is_some_and(|it| {
							it.version().is_some() && it.is(&key.content, &key.key)
						})
				}) {
				contents.entry(key.content).or_default().push(sealed);
			}
		}
		contents.retain(|_, blobs| blobs.len() > 1);
		Ok(contents)
	}

	/// The secret blob keys that this replica has opened for the content with the hash
	/// `content`, as [`Log::ordinary_blob_keys`] gives the ordinary ones: none while the
	/// secrets are locked.
	pub fn secret_blob_keys(&self, content: &Hash) -> impl Iterator<Item = (&Hash, &BlobKey)> {
		self.secret_blobs.holding(content)
	}

	/// The keys, ordinary and secret, for the content with the hash `content`, ordered by the
	/// sealed hashes of their blobs.
	///
	/// # Errors
	///
	/// Returns an error if the history cannot be read.
	pub fn blob_keys(
		&self,
		content: &Hash,
		keys: &SpaceKeys,
	) -> Result<Vec<(Hash, BlobKey)>, S::Error> {
		let mut found = self.ordinary_blob_keys(content, keys)?;
		let ordinary = found.len();
		found.extend((self.secret_blob_keys(content)).map(|(sealed, key)| (*sealed, key.clone())));
		if found.len() > ordinary {
			found.sort_unstable_by_key(|(sealed, _)| *sealed);
		}
		Ok(found)
	}

	/// The keys that `keys` open for new text with the content hash `text`, sealed apart for
	/// the recipe of a version, by the sealed hash of the blob each key seals: also where
	/// another key says that the blob holds a content of its own, so that none hides new text.
	///
	/// # Errors
	///
	/// Returns an error if the history cannot be read.
	pub fn text_keys(
		&self,
		text: &Hash,
		keys: &SpaceKeys,
	) -> Result<Vec<(Hash, BlobKey)>, S::Error> {
		self.said(Claim::Text(*text), keys, |key| {
			key.version().is_some() && key.content == *text
		})
	}

	/// The keys that `keys` open for new text made for the version with the content hash
	/// `version`, by the sealed hash of its blob, as [`Log::text_keys`] gives them. As with a
	/// content hash, that is only a claim.
	///
	/// # Errors
	///
	/// Returns an error if the history cannot be read.
	pub fn texts_of(
		&self,
		version: &Hash,
		keys: &SpaceKeys,
	) -> Result<Vec<(Hash, BlobKey)>, S::Error> {
		self.said(Claim::TextOf(*version), keys, |key| {
			key.version() == Some(*version)
		})
	}

	/// The keys that `keys` open for new text, whichever, by the sealed hash of its blob: each
	/// with the version that it says the text was made for ([`BlobKey::version`]).
	///
	/// # Errors
	///
	/// Returns an error if the history cannot be read.
	pub fn texts(&self, keys: &SpaceKeys) -> Result<Vec<(Hash, BlobKey)>, S::Error> {
		self.claimed(Claim::AnyText, keys, |key| key.version().is_some())
	}

	/// Drops the wrapped keys of a sealed blob that open to `key` and say that it seals
	/// `content`, as reading the blob showed that it does not, so that another of its wrapped
	/// keys counts in their place, if one opens. Returns those dropped.
	///
	/// # Errors
	///
	/// Returns [`LogError::Storage`] if the history cannot be read or written.
	pub fn drop_blob_key(
		&mut self,
		sealed: &Hash,
		(content, key): (&Hash, &Key),
		keys: &SpaceKeys,
	) -> Result<Vec<WrappedBlobKey>, LogError> {
		let candidates = self.read(self.candidates(sealed, keys))?;
		let (wrong, others): (Vec<Candidate>, Vec<Candidate>) = (candidates.into_iter())
			.partition(|known| known.key().is_some_and(|known| known.is(content, key)));
		if !wrong.is_empty() {
			self.keep_candidates(*sealed, others)?;
		}
		Ok(wrong.into_iter().map(|known| known.wrapped).collect())
	}

	/// Drops the wrapped keys of a sealed blob that open to another key than `key`, or say that
	/// it seals another content than `content`, as reading the whole blob with `key` showed what
	/// it holds. Returns those dropped.
	///
	/// # Errors
	///
	/// Returns [`LogError::Storage`] if the history cannot be read or written.
	pub fn prove_blob_key(
		&mut self,
		sealed: &Hash,
		(content, key): (&Hash, &Key),
		keys: &SpaceKeys,
	) -> Result<Vec<WrappedBlobKey>, LogError> {
		let candidates = self.read(self.candidates(sealed, keys))?;
		let (wrong, others): (Vec<Candidate>, Vec<Candidate>) = (candidates.into_iter())
			.partition(|known| known.key().is_some_and(|known| !known.is(content, key)));
		if !wrong.is_empty() {
			self.keep_candidates(*sealed, others)?;
		}
		Ok(wrong.into_iter().map(|known| known.wrapped).collect())
	}

	/// The sealed blobs that go with a purge of these contents: those whose keys this replica
	/// has opened for one of them, secret or ordinary as `of_secrets` says, and beside
	/// ordinary ones, those that any of their keys calls new text made for a version with one
	/// of the contents. But which version a text was made for is only what whoever wrapped its
	/// key claims, and reading it does not tell. So one whose content a statement states too,
	/// as a document's, stays.
	///
	/// # Errors
	///
	/// Returns an error if the state or the history cannot be read.
	pub fn sealed_of<'a>(
		&self,
		contents: impl IntoIterator<Item = &'a Hash>,
		of_secrets: bool,
		keys: &SpaceKeys,
	) -> Result<BTreeSet<Hash>, LogError> {
		let contents: BTreeSet<&Hash> = contents.into_iter().collect();
		let mut sealed = BTreeSet::new();
		if of_secrets {
			let secret = (contents.iter()).flat_map(|content| self.secret_blob_keys(content));
			sealed.extend(secret.map(|(blob, _)| *blob));
			return Ok(sealed);
		}
		for content in &contents {
			let ordinary = self.claimed(Claim::Content(**content), keys, |key| {
				key.of == KeyOf::Content && key.content == **content
			});
			sealed.extend(self.read(ordinary)?.into_iter().map(|(blob, _)| blob));
			let texts = self.read(self.history.blobs_claimed(Claim::TextOf(**content)))?;
			for blob in texts {
				let candidates = self.read(self.candidates(&blob, keys))?;
				let Some(held) = counting_as(&candidates, false).map(|key| key.content) else {
					continue;
				};
				let is_text = (candidates.iter())
					.filter_map(Candidate::key)
					.any(|key| key.version() == Some(**content) && key.content == held);
				if is_text
					&& (contents.contains(&held)
						|| self.read(self.state.storage().holding(&held))?.is_empty())
				{
					sealed.insert(blob);
				}
			}
		}
		Ok(sealed)
	}

	/// The sealed blobs that a key here says to seal one of `contents`, a secret blob key if
	/// `secret` says so and an ordinary one otherwise, or new text made for a version with one
	/// of them, whether or not that is the key that counts for the blob; each with whether its
	/// keys disagree on what it seals, or on whether that is a secret, so that only reading the
	/// blob tells. The keys of a blob disagree too while a secret blob key of it waits for the
	/// secrets, as that key may say something else than its ordinary ones.
	///
	/// # Errors
	///
	/// Returns an error if the history cannot be read.
	pub fn claimed_blobs(
		&self,
		contents: &[Hash],
		secret: bool,
		keys: &SpaceKeys,
	) -> Result<BTreeMap<Hash, bool>, S::Error> {
		let mut claimed = BTreeMap::new();
		let mut blobs = BTreeSet::new();
		if secret {
			let opened = (contents.iter()).flat_map(|content| self.secret_blob_keys(content));
			claimed.extend(opened.map(|(sealed, _)| (*sealed, false)));
			blobs.extend(self.history.blobs_claimed(Claim::Secret)?);
		} else {
			for content in contents {
				blobs.extend(self.history.blobs_claimed(Claim::Content(*content))?);
				blobs.extend(self.history.blobs_claimed(Claim::TextOf(*content))?);
			}
		}
		for sealed in blobs {
			let candidates = self.candidates(&sealed, keys)?;
			let said: BTreeSet<(Hash, bool)> = (candidates.iter())
				.filter_map(Candidate::key)
				.map(|key| (key.content, key.is_secret()))
				.collect();
			let says_so = |key: &BlobKey| match key.of {
				KeyOf::Text(version) => !secret && contents.contains(&version),
				KeyOf::Content => !secret && contents.contains(&key.content),
				KeyOf::Secret => secret && contents.contains(&key.content),
			};
			if candidates.iter().filter_map(Candidate::key).any(says_so) {
				let waits = !secret
					&& (candidates.iter()).any(|known| matches!(known.opened, Opened::Secret));
				claimed.insert(sealed, said.len() > 1 || waits);
			}
		}
		Ok(claimed)
	}

	/// Destroys the key of a sealed blob, and remembers it, so that it is ignored if it
	/// arrives again; what it was is kept, if the log keeps what purges destroy.
	pub(super) fn destroy_blob_key(&mut self, sealed: Hash, by: ChangeId) -> Result<(), LogError> {
		let purged = self.history.purge_blob(sealed);
		self.read(purged)?;
		let wrapped = self.read(self.history.blob_keys(&sealed))?;
		if !wrapped.is_empty() {
			let gone = self.history.set_blob_keys(sealed, &[]);
			self.read(gone)?;
			if self.keeping {
				(self.destroyed.kept).push((by, Kept::BlobKeys(sealed, wrapped)));
			}
		}
		self.secret_blobs.set(sealed, None);
		self.destroyed.blobs.push(sealed);
		Ok(())
	}
}
