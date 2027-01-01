//! Where the content of a file's version comes from: a blob of its own, or a recipe over the
//! blobs of the versions before it (`docs/spec/files.md`, section 5). Which of the two a new
//! version gets is decided here ([technical design: versions]).
//!
//! [technical design: versions]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#152-versions

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::Arc;

use nibkeep_base::{EntityId, Hash, StatementId, cbor};
use nibkeep_crypto::rand_core::CryptoRng;
use nibkeep_crypto::{BlobBlocks, BlobReader, Key, compress, seal_compressed_blob};
use nibkeep_log::{BlobKey, ChangeId, History as _, KeyOf, Payload, SpaceKeys};
use nibkeep_model::storage::{Recorded, Statements as _};
use nibkeep_model::{FieldName, Operation, Value};
use nibkeep_versions::{Base, Compared, Recipe, RecipeReader, compare};

use super::packs::proves;
use super::{Going, StoredLog, opens};
use crate::StoreError;
use crate::blobs::{HeldBlob, Written};
use crate::file::StatedAside;
use crate::gone::said_by;
use crate::small::SmallBlob;

/// How much new text a recipe holds itself: more goes into a blob of its own, so that the log
/// stays small.
const MOST_NEW_TEXT: u64 = 4096;

/// What a blob takes beside its content: its key, and its entry in the devices' accounts.
const BLOB_TAKES: u64 = 190;

/// What a recipe takes beside its encoding: its name in the change's header, its nonce and its
/// tag.
const RECIPE_TAKES: u64 = 60;

/// The most contents that a new version is compared with.
const MOST_BASES: usize = 16;

/// A content longer than this is sealed whole as soon as half of it is found to be new, so that
/// one with nothing in common with the version before is not read twice to its end.
const LARGE: u64 = 16 << 20;

/// How many bytes of contents are read at most to find which of several recipes and packs gives
/// one, each read whole: some seconds, as a small pack may hold what expands to terabytes.
pub(super) const MOST_PROVEN: u64 = 4 << 30;

/// Whether a new version of `length` bytes is compared with a content of `base` bytes. A recipe
/// takes at least half of what it names, so one more than twice as long gives nothing. Nor is it
/// read: a little that is sealed may be a content of terabytes.
const fn may_give_enough(base: u64, length: u64) -> bool {
	base / 2 <= length
}

/// The version that a new one of a file comes after.
#[derive(Clone, Copy, Debug)]
pub struct Before<'a> {
	/// The file.
	pub entity: EntityId,
	/// The field that holds the file's content.
	pub field: &'a FieldName,
	/// The content of the version before.
	pub content: Hash,
}

/// Reads a content from where the replica holds it: a blob of its own, a recipe, or a pack. It
/// can start anywhere, and checks the content's hash when it reads all of it in order. Whatever
/// is read otherwise is not checked: only the word of a device of the space, which may be
/// infected, says that it is of this content.
#[derive(Debug)]
pub enum ContentReader {
	/// From a blob of its own.
	Blob(Box<BlobReader<HeldBlob>>),
	/// By a recipe, from the contents that it names.
	Recipe(Box<RecipeReader<Source>>),
	/// From a pack.
	Pack(Box<RecipeReader<BlobReader<HeldBlob>>>),
}

/// Reads a content that a recipe names: from its blob, or from a pack.
#[derive(Debug)]
pub enum Source {
	/// From its blob.
	Blob(Box<BlobReader<HeldBlob>>),
	/// From a pack.
	Pack(Box<RecipeReader<BlobReader<HeldBlob>>>),
}

impl Read for Source {
	fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
		match self {
			Self::Blob(reader) => reader.read(buffer),
			Self::Pack(reader) => reader.read(buffer),
		}
	}
}

impl Seek for Source {
	fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
		match self {
			Self::Blob(reader) => reader.seek(position),
			Self::Pack(reader) => reader.seek(position),
		}
	}
}

impl ContentReader {
	/// How long the content is.
	#[must_use]
	pub fn len(&self) -> u64 {
		match self {
			Self::Blob(reader) => reader.len(),
			Self::Recipe(reader) => reader.len(),
			Self::Pack(reader) => reader.len(),
		}
	}

	/// Whether the content is empty.
	#[must_use]
	pub fn is_empty(&self) -> bool {
		self.len() == 0
	}
}

impl Read for ContentReader {
	fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
		match self {
			Self::Blob(reader) => reader.read(buffer),
			Self::Recipe(reader) => reader.read(buffer),
			Self::Pack(reader) => reader.read(buffer),
		}
	}
}

impl Seek for ContentReader {
	fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
		match self {
			Self::Blob(reader) => reader.seek(position),
			Self::Recipe(reader) => reader.seek(position),
			Self::Pack(reader) => reader.seek(position),
		}
	}
}

/// A version of a file: the file, and the hash of the version's content.
pub(super) type Version = (EntityId, Hash);

/// What a change is committed with, beside its operations, if it states a version of a file.
pub(super) struct With<'a> {
	/// The encoding of the version's recipe.
	pub(super) recipe: Option<Vec<u8>>,
	/// The new text that was sealed for it, or the pack that the change states, whose key is
	/// saved with the change.
	pub(super) text: Option<&'a Text>,
	/// What the replica must still know as it commits the change: the versions, with their
	/// contents, that the pack holds.
	pub(super) needs: Vec<(StatementId, Hash)>,
}

/// How the content of a new version is put together, until the change that states it is
/// committed.
#[derive(Debug)]
pub(super) struct Prepared {
	recipe: Recipe,
	/// The version's new text, if that is a blob of its own.
	text: Option<Text>,
}

/// New text of a version, sealed as a blob of its own, or a pack: its key is saved with the
/// change of the version, or the one that states the pack.
#[derive(Clone, Debug)]
pub(super) struct Text {
	/// The hash of the text.
	content: Hash,
	/// The hash of the version it is new text of; none if it is a pack.
	version: Option<Hash>,
	sealed: Hash,
	key: Key,
	/// The file that it was written to, if it is large. A small one is a row already, noted as
	/// one whose key is not saved.
	staged: Option<PathBuf>,
	/// When it was sealed.
	sealed_at: u64,
}

/// A sealed copy of a content, open for reading.
pub(super) struct Copied {
	pub(super) reader: BlobReader<HeldBlob>,
	/// The size of the sealed copy.
	pub(super) size: u64,
	/// Whether it was read whole and gives the content, or nothing else may give it. Otherwise
	/// only the word of its key says so, as it is too long to be read first.
	pub(super) is_proven: bool,
}

/// A content that a new version is compared with.
struct Compare {
	content: Hash,
	reader: BlobReader<HeldBlob>,
	/// How many bytes its sealed blob has.
	sealed: u64,
	/// Whether it is new text of an earlier version, sealed apart.
	is_text: bool,
}

/// Counts the bytes that it reads.
struct Counted<R> {
	inner: R,
	length: u64,
}

impl<R: Read> Read for Counted<R> {
	fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
		let read = self.inner.read(buffer)?;
		self.length += read as u64;
		Ok(read)
	}
}

/// How long a value says the content is that it states, if it says so.
pub(super) fn stated_length(value: &Value) -> Option<u64> {
	match value {
		Value::Blob { length, .. } => *length,
		_ => None,
	}
}

/// `amount` of what goes by `of`, where that is `part`.
fn scaled(amount: u64, part: u64, of: u64) -> u64 {
	let scaled = u128::from(amount) * u128::from(part) / u128::from(of.max(1));
	u64::try_from(scaled).unwrap_or(u64::MAX)
}

impl StoredLog {
	/// Whether the replica can read the content with the hash `content` now, as every replica
	/// of the space can that holds as much: from a sealed copy with an ordinary key, by a recipe
	/// whose contents it holds in blobs or packs, or from a pack. That is what the keys, recipes
	/// and packs say: whoever lets go of something else that gives the content reads it whole
	/// first.
	///
	/// # Errors
	///
	/// Returns an error if the files cannot be read.
	pub fn holds_content(&self, content: &Hash, keys: &SpaceKeys) -> Result<bool, StoreError> {
		let mut left = MOST_PROVEN;
		if self.holds_apart(content, keys)? || self.is_in_packs(content, &mut left)? {
			return Ok(true);
		}
		'recipes: for (_, recipe) in self.stated_recipes(content, None, keys)? {
			for named in recipe.contents() {
				if self.sources(named)?.is_empty() && !self.is_in_packs(named, &mut left)? {
					continue 'recipes;
				}
			}
			return Ok(true);
		}
		Ok(false)
	}

	/// Whether the replica can read a content without a pack: only the contents of old versions
	/// are to be read from packs alone.
	///
	/// # Errors
	///
	/// Returns an error if the files cannot be read.
	pub fn holds_apart(&self, content: &Hash, keys: &SpaceKeys) -> Result<bool, StoreError> {
		if self.holds_ordinary_blob(content)? {
			return Ok(true);
		}
		for (_, recipe) in self.stated_recipes(content, None, keys)? {
			if self.can_follow(&recipe)? {
				return Ok(true);
			}
		}
		Ok(false)
	}

	/// The contents with sealed blobs that a content is read from: itself, if the replica has
	/// an ordinary key for it; or else those that its recipes name, as a content that several
	/// files hold may have several; or else a pack. None if it knows none of these.
	///
	/// # Errors
	///
	/// Returns an error if the files cannot be read.
	pub fn sources_of(
		&self,
		content: &Hash,
		keys: &SpaceKeys,
	) -> Result<BTreeSet<Hash>, StoreError> {
		if !self.ordinary_keys(content)?.is_empty() {
			return Ok(BTreeSet::from([*content]));
		}
		self.other_sources_of(content, keys)
	}

	/// The sealed copies, held or not, that every replica of the space reads a content from: for
	/// each content that [`StoredLog::sources_of`] gives, the sealed hashes of the blobs that
	/// hold it, as far as this replica has their ordinary keys. A replica that holds one of each
	/// can read the content.
	///
	/// # Errors
	///
	/// Returns an error if the files cannot be read.
	pub fn sealed_sources_of(
		&self,
		content: &Hash,
		keys: &SpaceKeys,
	) -> Result<Vec<Vec<Hash>>, StoreError> {
		let with_texts = |content: &Hash, mut said: Vec<(Hash, BlobKey)>| {
			said.extend(self.text_keys(content)?);
			let mut copies = Vec::with_capacity(said.len());
			for (sealed, _) in said {
				// Not where the key that counts names another content.
				let counts = self.log.blob_key_as(&sealed, false, keys)?;
				if !copies.contains(&sealed) && counts.is_some_and(|key| key.content == *content) {
					copies.push(sealed);
				}
			}
			Ok(copies)
		};
		let own = self.ordinary_keys(content)?;
		if !own.is_empty() {
			return Ok(vec![with_texts(content, own)?]);
		}
		(self.other_sources_of(content, keys)?.iter())
			.map(|source| with_texts(source, self.ordinary_keys(source)?))
			.collect()
	}

	/// The contents that a content without an ordinary key is read from.
	fn other_sources_of(
		&self,
		content: &Hash,
		keys: &SpaceKeys,
	) -> Result<BTreeSet<Hash>, StoreError> {
		let recipes = self.stated_recipes(content, None, keys)?;
		if recipes.is_empty() {
			return Ok(self.packs_with(content)?.into_iter().take(1).collect());
		}
		Ok(recipes
			.iter()
			.flat_map(|(_, recipe)| recipe.contents().iter().copied())
			.collect())
	}

	/// Checks what a change needs that is being committed: that the replica still knows the
	/// versions `needs` of a pack, and still holds each content that the change states of those
	/// that it held already when they were to be imported.
	pub(super) fn check_needs(
		&mut self,
		operations: &[Operation],
		needs: &[(StatementId, Hash)],
		keys: &SpaceKeys,
	) -> Result<(), StoreError> {
		for (version, content) in needs {
			let stated = self.postings().get(*version)?;
			if stated.and_then(|stated| stated.statement.value.as_content()) != Some(*content) {
				return Err(StoreError::MissingBlob);
			}
		}
		if self.relied.is_empty() {
			return Ok(());
		}
		for operation in operations {
			if let Operation::Assert { statement, .. } = operation
				&& let Some(content) = statement.value.as_content()
				&& self.relied.remove(&content)
				&& !self.holds_apart(&content, keys)?
			{
				return Err(StoreError::MissingBlob);
			}
		}
		Ok(())
	}

	/// The contents that the recipes of a file's versions name, `field` being the one that
	/// holds its content: those that must keep a sealed blob while the versions are kept.
	///
	/// # Errors
	///
	/// Returns an error if the files cannot be read.
	pub fn named_by_versions(
		&self,
		(entity, field): (EntityId, &FieldName),
		keys: &SpaceKeys,
	) -> Result<BTreeSet<Hash>, StoreError> {
		let mut named = BTreeSet::new();
		let storage = self.postings();
		for id in storage.of_field(entity, field)? {
			let Some(change) = storage.get(id)?.and_then(|stated| stated.change) else {
				continue;
			};
			if let Some(recipe) = self.recipe_with(change, keys)? {
				named.extend(recipe.contents().iter().copied());
			}
		}
		Ok(named)
	}

	/// The sealed blobs that the replica holds of the contents that the recipes of these changes
	/// name, of the changes whose version is current: what a replica that has such a change
	/// needs beside it to read the version. A change without a recipe gives none, nor does one
	/// whose payload does not read, which states no version.
	///
	/// # Errors
	///
	/// Returns an error if the files cannot be read.
	pub fn sources_of_current(
		&self,
		changes: &[ChangeId],
		keys: &SpaceKeys,
	) -> Result<BTreeSet<Hash>, StoreError> {
		let mut sealed = BTreeSet::new();
		for &change in changes {
			let Some(recipe) = self.recipe_with(*change.hash(), keys)? else {
				continue;
			};
			let Some(payload) = said_by(&self.log, change, keys)? else {
				continue;
			};
			let mut current = false;
			for operation in &payload.operations {
				if let Operation::Assert { statement, .. } = operation
					&& matches!(statement.value, Value::Blob { .. })
				{
					let state = self.log.state();
					let id = (state.storage()).goes_by(statement.id, statement.entity)?;
					current |= state.is_current(id)?;
				}
			}
			if current {
				for content in recipe.contents() {
					sealed.extend((self.sources(content)?.into_iter()).map(|(copy, _)| copy));
				}
			}
		}
		Ok(sealed)
	}

	/// Whether a replica of the space can read a content that this one may lack: an ordinary
	/// blob key names it, or a recipe or a pack gives it. So a file with that content can be
	/// recorded without its bytes.
	///
	/// # Errors
	///
	/// Returns an error if the files cannot be read.
	pub fn is_known(&self, content: &Hash, keys: &SpaceKeys) -> Result<bool, StoreError> {
		Ok(!self.ordinary_keys(content)?.is_empty()
			|| !self.stated_recipes(content, None, keys)?.is_empty()
			|| !self.packs_with(content)?.is_empty())
	}

	/// Opens the content with the hash `content` for reading, as every replica of the space can
	/// that holds as much: from a sealed copy with an ordinary key, by a recipe, or from a pack.
	/// The reader can start anywhere, and checks the content hash when it reads all of the
	/// content in order.
	///
	/// Any device that may edit the space can state this content beside a recipe, or a pack,
	/// that gives something else, and any device of it can say that a sealed blob holds it. So
	/// where several of these may give it, each is read whole first, until one does, as far as
	/// `MOST_PROVEN` goes.
	///
	/// # Errors
	///
	/// Returns [`StoreError::MissingBlob`] if the replica holds none of these, and an error if
	/// what it holds is damaged.
	pub fn open_content(
		&self,
		content: &Hash,
		keys: &SpaceKeys,
	) -> Result<ContentReader, StoreError> {
		self.open_reading(content, keys, &mut { MOST_PROVEN })
	}

	/// As [`StoredLog::open_content`] says, reading `left` bytes at most to find what gives it,
	/// all told, which it lowers.
	fn open_reading(
		&self,
		content: &Hash,
		keys: &SpaceKeys,
		left: &mut u64,
	) -> Result<ContentReader, StoreError> {
		let own = self.held_as(content, false)?;
		let holds = !own.is_empty();
		let mut recipes = self.stated_recipes(content, None, keys)?;
		let others = !recipes.is_empty() || (own.len() == 1 && self.is_in_packs(content, left)?);
		// One that only its key calls the content, too long to read first, comes after all that
		// reading shows to give it.
		let mut by_word = None;
		if let Some(copy) = self.open_copy(content, own, (others, left))? {
			if copy.is_proven {
				return Ok(ContentReader::Blob(Box::new(copy.reader)));
			}
			by_word = Some(copy.reader);
		}
		if let Some(reader) = self.open_from_packs(content, None, left)? {
			return Ok(ContentReader::Pack(Box::new(reader)));
		}
		// One that says that the content is longer than it is costs nothing before the others.
		recipes.sort_by_key(|(_, recipe)| recipe.length());
		let unread = self.packs_unread(content)?;
		let is_only = recipes.len() == 1 && unread.is_empty() && by_word.is_none();
		let mut unproven = None;
		for (_, recipe) in recipes {
			let of = (*content, recipe.length());
			let Some(mut reader) = self.put_together(recipe, of, None, (None, left))? else {
				continue;
			};
			let gives = if is_only {
				Some(true)
			} else {
				proves(&mut reader, of.1, left)
			};
			match gives {
				Some(true) => return Ok(ContentReader::Recipe(Box::new(reader))),
				Some(false) => {}
				None => unproven = unproven.or(Some(reader)),
			}
		}
		if let Some(reader) = self.open_unread(content, unread, left)? {
			return Ok(ContentReader::Pack(Box::new(reader)));
		}
		if let Some(reader) = by_word {
			return Ok(ContentReader::Blob(Box::new(reader)));
		}
		if let Some(reader) = unproven {
			return Ok(ContentReader::Recipe(Box::new(reader)));
		}
		Err(if holds {
			StoreError::DamagedBlob
		} else {
			StoreError::MissingBlob
		})
	}

	/// The recipe that a change has, if the replica can open it and it has the form of one: one
	/// without it holds nothing.
	pub(super) fn recipe_with(
		&self,
		change: Hash,
		keys: &SpaceKeys,
	) -> Result<Option<Recipe>, StoreError> {
		let encoded = self.log.recipe(ChangeId::from_hash(change), keys)?;
		Ok(encoded.and_then(|encoded| cbor::from_slice(&encoded).ok()))
	}

	/// The recipes that the changes that state a content have, or those of them about the
	/// entity `of`, each with its change: only those that give the length that the change
	/// states, and name contents of the same file's versions alone.
	pub(super) fn stated_recipes(
		&self,
		content: &Hash,
		of: Option<EntityId>,
		keys: &SpaceKeys,
	) -> Result<Vec<(Hash, Recipe)>, StoreError> {
		let mut recipes = Vec::new();
		let mut changes = BTreeSet::new();
		for stated in self.postings().holding(content)? {
			let Some(change) = stated.change else {
				continue;
			};
			if of.is_some_and(|of| stated.statement.entity != of) || changes.contains(&change) {
				continue;
			}
			let Some(recipe) = self.recipe_with(change, keys)? else {
				continue;
			};
			let length = stated_length(&stated.statement.value);
			let file = (stated.statement.entity, &stated.statement.field);
			if length.is_none_or(|length| length == recipe.length())
				&& self.names_only_versions(&recipe, file, None)?
			{
				changes.insert(change);
				recipes.push((change, recipe));
			}
		}
		Ok(recipes)
	}

	/// Whether a recipe names only contents of a file's versions, and new text that was sealed
	/// for one of them, as far as the replica knows what the contents are of: a blob is kept
	/// for the versions of its own file alone. Of a content that `going` takes from the file, if
	/// that is given, the recipe names something else's once it went.
	///
	/// A version that a change which is set aside made is one of the file's here too: whoever
	/// made the later one on it may not have known that yet, as where a phone's owner revoked it
	/// on another device than the one that has its last versions.
	pub(super) fn names_only_versions(
		&self,
		recipe: &Recipe,
		(entity, field): (EntityId, &FieldName),
		going: Option<&Going>,
	) -> Result<bool, StoreError> {
		for named in recipe.contents() {
			let mut contents = vec![*named];
			contents.extend((self.text_keys(named)?.iter()).filter_map(|(_, text)| text.version()));
			let mut stated = Vec::new();
			for content in &contents {
				stated.extend(self.postings().holding(content)?);
			}
			let is_of_file = |stated: &Recorded<'_>| {
				stated.statement.entity == entity
					&& stated.statement.field == *field
					&& !going.is_some_and(|going| going.takes_statement(stated.statement.id))
			};
			if stated.is_empty() || stated.iter().any(is_of_file) {
				continue;
			}
			let aside = self.stated_aside()?;
			let mut files = contents
				.iter()
				.filter_map(|content| aside.get(content))
				.flatten();
			if !files.any(|(change, of, by)| {
				*of == entity
					&& by == field
					&& !going.is_some_and(|going| going.takes_change(*change))
			}) {
				return Ok(false);
			}
		}
		Ok(true)
	}

	/// The contents that the changes which are set aside state, each with these changes, the
	/// entities that they state it of, and the fields.
	pub(super) fn stated_aside(&self) -> Result<Arc<StatedAside>, StoreError> {
		if let Some(aside) = self.file().stated_aside() {
			return Ok(aside);
		}
		let (mut aside, keys) = (StatedAside::new(), self.known_keys()?);
		for change in self.log.history().set_aside()? {
			for (content, entity, field) in self.contents_said_by(change, &keys)? {
				(aside.entry(content).or_default()).push((change, entity, field));
			}
		}
		let aside = Arc::new(aside);
		self.file().keep_stated_aside(&aside);
		Ok(aside)
	}

	/// The contents that a change states, counting or not, each with the entity and the field
	/// that it states it of: none if the replica cannot read what it says.
	pub(super) fn contents_said_by(
		&self,
		change: ChangeId,
		keys: &SpaceKeys,
	) -> Result<Vec<(Hash, EntityId, FieldName)>, StoreError> {
		let payload = said_by(&self.log, change, keys)?;
		let operations = payload.iter().flat_map(Payload::all_operations);
		let stated = operations.filter_map(|operation| match operation {
			Operation::Assert { statement, .. } => {
				let content = statement.value.as_content()?;
				Some((content, statement.entity, statement.field.clone()))
			}
			_ => None,
		});
		Ok(stated.collect())
	}

	/// Whether the replica holds every content that a recipe names.
	fn can_follow(&self, recipe: &Recipe) -> Result<bool, StoreError> {
		for content in recipe.contents() {
			if self.sources(content)?.is_empty() {
				return Ok(false);
			}
		}
		Ok(true)
	}

	/// The sealed copies that a recipe that names a content may read it from, with their keys:
	/// those with an ordinary key, and new text sealed apart.
	pub(super) fn sources(&self, content: &Hash) -> Result<Vec<(Hash, BlobKey)>, StoreError> {
		let mut sources = self.ordinary_keys(content)?;
		sources.extend(self.text_keys(content)?);
		sources.retain(|(sealed, _)| self.blobs.has(sealed));
		Ok(sources)
	}

	/// Opens one of these sealed copies of a content: as
	/// [`StoredLog::open_first`] says, the one found intact last before the rest. `None` if none
	/// gives it.
	pub(super) fn open_copy(
		&self,
		content: &Hash,
		mut copies: Vec<(Hash, BlobKey)>,
		others: (bool, &mut u64),
	) -> Result<Option<Copied>, StoreError> {
		if copies.len() > 1 {
			let mut checked = BTreeMap::new();
			for (sealed, _) in &copies {
				checked.insert(*sealed, self.file().verified(sealed)?);
			}
			copies.sort_by_key(|(sealed, _)| std::cmp::Reverse(checked.get(sealed).copied()));
		}
		let copies: Vec<(Hash, &Key)> = (copies.iter())
			.map(|(sealed, key)| (*sealed, &key.key))
			.collect();
		Ok(self.open_first(content, &copies, others).ok())
	}

	/// Opens the first of these sealed copies that gives a content.
	/// Only the word of its key says that one is of this content, so with several, or where
	/// `others` may give it too, each is read whole first, which may take no more than `left`
	/// bytes and lowers that: the shortest first, as a key may say so of any length. If none
	/// gives the content, one that is too long for that is taken if its key opens its start: the
	/// first as long as a statement says that the content is, or else the first.
	///
	/// # Errors
	///
	/// Returns why the first that failed did, if there is any and none gives the content.
	pub(super) fn open_first(
		&self,
		content: &Hash,
		copies: &[(Hash, &Key)],
		(others, left): (bool, &mut u64),
	) -> Result<Copied, Option<io::Error>> {
		let open = |(sealed, key): &(Hash, &Key), is_proven: bool| {
			let blob = self.blobs.open(sealed)?;
			let size = blob.size()?;
			let reader = BlobReader::new(key, *content, blob)?;
			Ok(Copied {
				reader,
				size,
				is_proven,
			})
		};
		if let [only] = copies
			&& !others
		{
			return open(only, true).map_err(Some);
		}
		// Any number of keys may say so: one copy is open at a time.
		let (mut lengths, mut failed) = (Vec::new(), None);
		for copy in copies {
			let opened = open(copy, false).and_then(|mut found| {
				opens(&mut found.reader)?;
				Ok(found.reader.len())
			});
			match opened {
				Ok(length) => lengths.push((length, copy)),
				Err(error) => failed = failed.or(Some(error)),
			}
		}
		lengths.sort_by_key(|(length, _)| *length);
		let mut lengths = lengths.into_iter().peekable();
		while let Some((length, copy)) = lengths.next_if(|(length, _)| length <= left) {
			match open(copy, true) {
				Ok(mut found) => {
					if proves(&mut found.reader, length, left) == Some(true) {
						return Ok(found);
					}
					failed = failed.or(Some(io::ErrorKind::InvalidData.into()));
				}
				Err(error) => failed = failed.or(Some(error)),
			}
		}
		let unproven: Vec<(u64, &(Hash, &Key))> = lengths.collect();
		let is_stated = |length: u64| {
			self.postings().holding(content).is_ok_and(|stated| {
				(stated.iter()).any(|stated| stated_length(&stated.statement.value) == Some(length))
			})
		};
		let first = (unproven.iter())
			.find(|(length, _)| unproven.len() > 1 && is_stated(*length))
			.or(unproven.first());
		match first {
			Some((_, copy)) => open(copy, false).map_err(Some),
			None => Err(failed),
		}
	}

	/// Whether a recipe gives a content once a purge took what it takes, as reading it whole
	/// from the rest shows, which may take no more than `left` bytes and lowers that.
	pub(super) fn gives_without(
		&self,
		recipe: Recipe,
		content: Hash,
		(going, left): (&Going, &mut u64),
	) -> Result<bool, StoreError> {
		let length = recipe.length();
		let reader = self.put_together(recipe, (content, length), None, (Some(going), left))?;
		Ok(reader.is_some_and(|mut reader| proves(&mut reader, length, left) == Some(true)))
	}

	/// Whether a recipe that a change to the file `entity` has gives a content of `length` bytes,
	/// so that a new version needs none of its own: read whole, which may take no more than
	/// `left` bytes for all of them and lowers that. One that a pack stands for is gone
	/// elsewhere, or goes, and one may name what only a key's word calls a content of the file:
	/// neither counts.
	fn is_given_by_recipe(
		&self,
		(content, length): (Hash, u64),
		entity: EntityId,
		keys: &SpaceKeys,
		left: &mut u64,
	) -> Result<bool, StoreError> {
		for (change, recipe) in self.stated_recipes(&content, Some(entity), keys)? {
			if self.can_follow(&recipe)?
				&& !self.is_packed(entity, change)?
				&& (self.put_together(recipe, (content, length), None, (None, &mut *left))?)
					.is_some_and(|mut reader| proves(&mut reader, length, left) == Some(true))
			{
				return Ok(true);
			}
		}
		Ok(false)
	}

	/// A reader of a content by its recipe, from the sealed copies and the packs that the
	/// replica holds, but for those that `going` takes, and from `text`, new text that is not in
	/// place yet. `None` if it lacks one, or the recipe takes from it what it does not hold. It
	/// reads packs whole that were not read back yet, `left` bytes at most, and lowers that.
	fn put_together(
		&self,
		recipe: Recipe,
		(content, length): (Hash, u64),
		text: Option<(&Text, HeldBlob)>,
		(going, left): (Option<&Going>, &mut u64),
	) -> Result<Option<RecipeReader<Source>>, StoreError> {
		let mut sources = Vec::with_capacity(recipe.contents().len());
		let mut text = text;
		for named in recipe.contents() {
			let new = text.take_if(|(text, _)| text.content == *named);
			let mut by_word = None;
			let source = if let Some((text, blob)) = new {
				BlobReader::new(&text.key, text.content, blob).ok()
			} else {
				let mut copies = self.sources(named)?;
				copies.retain(|(sealed, _)| going.is_none_or(|going| !going.takes(sealed)));
				let others = copies.len() == 1 && self.is_in_packs(named, &mut *left)?;
				let copy = self.open_copy(named, copies, (others, &mut *left))?;
				match copy {
					Some(copy) if copy.is_proven => Some(copy.reader),
					copy => {
						by_word = copy.map(|copy| copy.reader);
						None
					}
				}
			};
			sources.push(if let Some(blob) = source {
				Source::Blob(Box::new(blob))
			} else if let Some(packed) = self.open_from_packs(named, going, &mut *left)? {
				Source::Pack(Box::new(packed))
			} else if going.is_none()
				&& let Some(packed) = self.open_unread(named, self.packs_unread(named)?, left)?
			{
				Source::Pack(Box::new(packed))
			} else if let Some(blob) = by_word {
				Source::Blob(Box::new(blob))
			} else {
				return Ok(None);
			});
		}
		Ok(RecipeReader::new(recipe, sources, content, length).ok())
	}

	/// Keeps the content of a new version of a file, which comes after `before`, and returns
	/// its content hash and its length. What it has in common with that version is stored once: it is kept as
	/// a recipe, which the change that states the version saves with it, unless a blob of its
	/// own would take less ([technical design: versions]). It is then sealed whole, as
	/// [`StoredLog::import_blob_sharing`] seals a content.
	///
	/// Until that change is committed here, the replica cannot read a content kept as a recipe,
	/// and a program that ends before then leaves nothing of it.
	///
	/// [technical design: versions]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#152-versions
	///
	/// # Errors
	///
	/// As [`StoredLog::import_blob`].
	pub fn import_version(
		&mut self,
		keys: &SpaceKeys,
		(content, before): (&mut (impl Read + Seek), Before<'_>),
		elsewhere: &dyn Fn(&Hash) -> Vec<(Hash, Key)>,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<(Hash, u64), StoreError> {
		self.check_usable()?;
		self.check_not_in_batch()?;
		self.check_writing_key(keys)?;
		if let Some(kept) = self.prepare(keys, content, before, wall_millis, rng)? {
			return Ok(kept);
		}
		content.rewind()?;
		let mut counted = Counted {
			inner: content,
			length: 0,
		};
		let whole = (&mut counted, false);
		let kept = self.import_from(keys, whole, elsewhere, (wall_millis, rng))?;
		Ok((kept, counted.length))
	}

	/// Finds how a new version is put together from the one before it, and prepares its recipe.
	/// `None` if it is to be sealed whole: a blob takes less, or what the recipe would need
	/// cannot be read.
	fn prepare(
		&mut self,
		keys: &SpaceKeys,
		content: &mut (impl Read + Seek),
		before: Before<'_>,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<Option<(Hash, u64)>, StoreError> {
		let Some(bases) = self.bases(&before, keys)? else {
			return Ok(None);
		};
		let length = content.seek(SeekFrom::End(0))?;
		content.rewind()?;
		// Sealed whole, it would shrink as those before it did.
		let plain = (bases.iter()).fold(0, |sum: u64, base| sum.saturating_add(base.reader.len()));
		let sealed: u64 = bases.iter().map(|base| base.sealed).sum();
		let (sealed, plain) = (sealed.clamp(1, plain.max(1)), plain.max(1));
		let most = scaled(length, sealed, plain).saturating_add(BLOB_TAKES);
		let spent = self.spent(&before, &bases, most)?;
		if spent.saturating_add(RECIPE_TAKES) >= most {
			return Ok(None);
		}
		// What is new takes as much either way, so what is not is to make up for the rest.
		let made_up = (spent + RECIPE_TAKES).saturating_sub(BLOB_TAKES);
		let mut most_new = length.saturating_sub(scaled(made_up, plain, sealed));
		if length > LARGE {
			most_new = most_new.min(length / 2);
		}
		let mut bases = bases;
		bases.retain(|base| may_give_enough(base.reader.len(), length));
		if bases.is_empty() {
			return Ok(None);
		}
		let lengths: Vec<(Hash, u64)> = (bases.iter())
			.map(|base| (base.content, base.reader.len()))
			.collect();
		let bases = (bases.into_iter())
			.map(|base| Base {
				content: base.content,
				reader: base.reader,
			})
			.collect();
		// Whatever cannot be read now is read again as the content is sealed whole.
		let Ok(Some(found)) = compare(&mut *content, bases, most_new) else {
			return Ok(None);
		};
		if self.holds_opened(keys, &found.content, false)? {
			self.relied.insert(found.content);
			return Ok(Some((found.content, found.length)));
		}
		let of = (found.content, found.length);
		// Enough to read one of them whole, however long the content is.
		let mut left = MOST_PROVEN.max(found.length);
		if self.is_given_by_recipe(of, before.entity, keys, &mut left)? {
			self.relied.insert(found.content);
			return Ok(Some(of));
		}
		let Some((prepared, blob)) = self.recipe_of(&found, content, wall_millis, rng)? else {
			return Ok(None);
		};
		let named: u64 = (lengths.iter())
			.filter(|(content, _)| prepared.recipe.contents().contains(content))
			.map(|(_, length)| length)
			.sum();
		let taken: u64 = prepared.recipe.taken().iter().sum();
		let encoded = cbor::to_vec(&prepared.recipe);
		let recipe_takes = compress(&encoded).map_or(encoded.len(), |shorter| shorter.len()) as u64;
		// Beside new text sealed apart, which is as long in a blob of the whole.
		let (rest, blobs_take) = match &blob {
			Some(_) => (found.length - found.new_text_len(), BLOB_TAKES),
			None => (found.length, 0),
		};
		let whole = scaled(rest, sealed, plain).saturating_add(BLOB_TAKES);
		let by_recipe = (spent.saturating_add(recipe_takes)).saturating_add(RECIPE_TAKES);
		if by_recipe.saturating_add(blobs_take) >= whole || taken.saturating_mul(2) < named {
			return Ok(None);
		}
		let text = match (prepared.text, blob) {
			(Some(text), Some(blob)) => Some(self.keep_text(text, blob, keys)?),
			_ => None,
		};
		let recipe = prepared.recipe;
		self.forget_prepared((before.entity, found.content));
		(self.prepared).insert((before.entity, found.content), Prepared { recipe, text });
		Ok(Some((found.content, found.length)))
	}

	/// The contents that a new version is compared with, those that the version before it is
	/// read from, opened. `None` if the replica cannot read them, or they are many.
	fn bases(
		&self,
		before: &Before<'_>,
		keys: &SpaceKeys,
	) -> Result<Option<Vec<Compare>>, StoreError> {
		// Only a version of this very file, whose purge looks at this file's other versions.
		let stated = self.postings().holding(&before.content)?;
		let is_of = |stated: &Recorded<'_>| {
			stated.statement.entity == before.entity && stated.statement.field == *before.field
		};
		if !stated.iter().any(is_of) {
			return Ok(None);
		}
		let contents = if self.holds_ordinary_blob(&before.content)? {
			vec![before.content]
		} else {
			let recipes = self.stated_recipes(&before.content, Some(before.entity), keys)?;
			let mut named = None;
			for (_, recipe) in recipes {
				if recipe.contents().len() <= MOST_BASES && self.can_follow(&recipe)? {
					named = Some(recipe.contents().to_vec());
					break;
				}
			}
			let Some(named) = named else {
				return Ok(None);
			};
			named
		};
		let mut bases = Vec::with_capacity(contents.len());
		for content in contents {
			let (copies, mut left) = (self.sources(&content)?, MOST_PROVEN);
			let Some(copy) = self.open_copy(&content, copies, (false, &mut left))? else {
				return Ok(None);
			};
			bases.push(Compare {
				content,
				reader: copy.reader,
				sealed: copy.size,
				is_text: !self.holds_ordinary_blob(&content)?,
			});
		}
		Ok(Some(bases))
	}

	/// How many bytes the recipes take that were made since a version of the file was sealed
	/// whole last, with the new text that is still used, as far as it matters: no more than
	/// `most` is counted.
	fn spent(&self, before: &Before<'_>, bases: &[Compare], most: u64) -> Result<u64, StoreError> {
		let mut spent: u64 = (bases.iter())
			.filter(|base| base.is_text)
			.map(|base| base.sealed + BLOB_TAKES)
			.sum();
		(self.postings()).changes_back((before.entity, before.field), &mut |change| {
			let Some(recipe) = self.file().recipe_len(change)? else {
				return Ok(false);
			};
			spent = spent.saturating_add(recipe);
			Ok(spent < most)
		})?;
		Ok(spent)
	}

	/// The recipe of what was found of a new version, once the content was read back by it, with
	/// the new text sealed as a blob if that is much. `None` if it does not give the content, as
	/// when a file changed meanwhile, or breaks a bound that recipes have.
	fn recipe_of(
		&self,
		found: &Compared,
		content: &mut (impl Read + Seek),
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<Option<(Prepared, Option<Written>)>, StoreError> {
		let (recipe, text) = if found.new_text_len() <= MOST_NEW_TEXT {
			(found.recipe(&mut *content).unwrap_or(None), None)
		} else {
			let key = Key::generate(rng);
			let mut output = self.blobs.writing();
			let new = found.new_text(&mut *content);
			let Ok(sealed) =
				seal_compressed_blob(&key, BlobBlocks::Contents, new, &mut output, rng)
			else {
				return Ok(None);
			};
			let text = Text {
				content: sealed.content,
				version: Some(found.content),
				sealed: sealed.sealed,
				key,
				staged: None,
				sealed_at: wall_millis,
			};
			(
				found.recipe_with(sealed.content),
				Some((text, output.end()?)),
			)
		};
		let Some(recipe) = recipe else {
			return Ok(None);
		};
		let written = match &text {
			Some((text, written)) => Some((text, written.open()?)),
			None => None,
		};
		let (of, mut left) = ((found.content, found.length), MOST_PROVEN);
		let reader = self.put_together(recipe.clone(), of, written, (None, &mut left))?;
		let read_back = reader.is_some_and(
			|mut reader| matches!(io::copy(&mut reader, &mut io::sink()), Ok(read) if read == found.length),
		);
		if !read_back {
			return Ok(None);
		}
		let (text, blob) = text.unzip();
		Ok(Some((Prepared { recipe, text }, blob)))
	}

	/// Keeps the sealed blob of new text, whose key is saved with its version's change: a small
	/// one as a row that is noted as without a key, and a large one as a file among those being
	/// written, so that nothing is left of either if the change is never committed.
	pub(super) fn keep_text(
		&mut self,
		mut text: Text,
		blob: Written,
		keys: &SpaceKeys,
	) -> Result<Text, StoreError> {
		match blob {
			Written::File(file) => text.staged = Some(self.blobs.stage(file.path(), &text.sealed)?),
			Written::Small(bytes) => {
				self.blobs.gather(SmallBlob {
					sealed: text.sealed,
					bytes,
					unnamed: Some(text.sealed_at),
				});
				self.save_if_due(keys)?;
			}
		}
		Ok(text)
	}

	/// The prepared recipe of the version that a change states, if it states one, taken out.
	///
	/// # Errors
	///
	/// Returns [`StoreError::MissingBlob`] if the replica no longer holds what the recipe takes
	/// from, as when another program purged it, or if the change states a content prepared as
	/// a version of another file: nobody could read the version.
	pub(super) fn take_prepared(
		&mut self,
		operations: &[Operation],
	) -> Result<Option<(Version, Prepared)>, StoreError> {
		if self.prepared.is_empty() {
			return Ok(None);
		}
		let found = operations.iter().find_map(|operation| match operation {
			Operation::Assert { statement, .. } => {
				let of = (statement.entity, statement.value.as_content()?);
				let length = stated_length(&statement.value);
				self.prepared.contains_key(&of).then_some((of, length))
			}
			_ => None,
		});
		let Some((of, length)) = found else {
			for operation in operations {
				let Operation::Assert { statement, .. } = operation else {
					continue;
				};
				// Prepared for another file.
				if let Some(content) = statement.value.as_content()
					&& (self.prepared.keys()).any(|(_, prepared)| *prepared == content)
					&& !self.holds_ordinary_blob(&content)?
				{
					return Err(StoreError::MissingBlob);
				}
			}
			return Ok(None);
		};
		let Some(prepared) = self.prepared.get(&of) else {
			return Ok(None);
		};
		let text = prepared.text.as_ref();
		let has_text = text.is_none_or(|text| match &text.staged {
			Some(staged) => staged.exists(),
			None => self.blobs.has(&text.sealed),
		});
		let mut lacks = false;
		for content in prepared.recipe.contents() {
			lacks |= text.is_none_or(|text| text.content != *content)
				&& self.sources(content)?.is_empty();
		}
		// Nobody takes a recipe for a version of another length.
		let differs = length.is_some_and(|length| length != prepared.recipe.length());
		let Some(prepared) = self.prepared.remove(&of) else {
			return Ok(None);
		};
		if lacks || !has_text || differs {
			prepared.forget();
			return Err(StoreError::MissingBlob);
		}
		Ok(Some((of, prepared)))
	}

	/// Keeps a prepared recipe again, as the change that was to state its version was refused.
	pub(super) fn keep_prepared(&mut self, of: Version, prepared: Prepared) {
		self.forget_prepared(of);
		self.prepared.insert(of, prepared);
	}

	/// Drops the prepared recipe of a version, if there is one.
	fn forget_prepared(&mut self, of: Version) {
		if let Some(prepared) = self.prepared.remove(&of) {
			prepared.forget();
		}
	}

	/// Drops every prepared recipe, whose changes never came.
	pub(super) fn forget_all_prepared(&mut self) {
		for prepared in std::mem::take(&mut self.prepared).into_values() {
			prepared.forget();
		}
	}

	/// Adds the key of new text to the log, for the change being made to save.
	pub(super) fn add_text(
		&mut self,
		text: &Text,
		keys: &SpaceKeys,
		rng: &mut impl CryptoRng,
	) -> Result<(), StoreError> {
		let own = BlobKey {
			content: text.content,
			key: text.key.clone(),
			of: text.version.map_or(KeyOf::Content, KeyOf::Text),
		};
		self.add_blob_key(text.sealed, own, keys, rng)
	}

	/// Puts new text in place if its key was saved, with its version's change; if that fails,
	/// opening the space does it. Deletes the file of one whose change was not.
	pub(super) fn settle_text(&self, text: &Text) {
		let Ok(saved) = self.saved_text(text) else {
			// Opening the space puts the file in place, or deletes it.
			return;
		};
		match &text.staged {
			Some(staged) if saved => {
				let _ = self.blobs.place(staged, &text.sealed);
			}
			Some(staged) => {
				let _ = fs::remove_file(staged);
			}
			None if saved => self.blobs.note_named([text.sealed]),
			None => {}
		}
	}

	/// Whether the log has the key of new text, as it does once its version's change is saved.
	pub(super) fn saved_text(&self, text: &Text) -> Result<bool, StoreError> {
		self.log.has_blob_key(&text.sealed)
	}
}

impl Prepared {
	/// The encoding of the recipe.
	pub(super) fn encoded(&self) -> Vec<u8> {
		cbor::to_vec(&self.recipe)
	}

	/// The new text that was sealed for it.
	pub(super) const fn text(&self) -> Option<&Text> {
		self.text.as_ref()
	}

	/// The new text that was sealed for it.
	pub(super) fn into_text(self) -> Option<Text> {
		self.text
	}

	/// Deletes the file of its new text. A row goes a day later, as one whose key a crash lost.
	fn forget(self) {
		if let Some(staged) = self.text.and_then(|text| text.staged) {
			let _ = fs::remove_file(staged);
		}
	}
}

impl Text {
	/// A pack that was sealed with `key`: its content and its sealed blob.
	pub(super) const fn of_pack((content, sealed): (Hash, Hash), key: Key, sealed_at: u64) -> Self {
		Self {
			content,
			version: None,
			sealed,
			key,
			staged: None,
			sealed_at,
		}
	}

	/// The hash of its content.
	pub(super) const fn content(&self) -> Hash {
		self.content
	}

	/// The hash of its sealed blob.
	pub(super) const fn sealed(&self) -> Hash {
		self.sealed
	}

	/// When it was sealed.
	pub(super) const fn sealed_at(&self) -> u64 {
		self.sealed_at
	}
}

#[cfg(test)]
mod tests {
	use std::io::Read as _;

	use nibkeep_base::Hash;
	use nibkeep_crypto::{BlobBlocks, Key, seal_compressed_blob};
	use nibkeep_log::{Log, SpaceKeys};
	use nibkeep_model::{Operation, Statement, Value};
	use nibkeep_std::CONTENT;
	use nibkeep_testkit::{TestRng, millis_at, noise};
	use nibkeep_time::Clock;
	use nibkeep_versions::{Piece, Recipe};

	use super::may_give_enough;
	use crate::StoredLog;

	/// What a key falsely calls a content takes no more reading than one opening may, all told,
	/// and hides neither the true copy, where that is shorter, nor one as long as is stated.
	#[test]
	fn of_what_keys_call_a_content_the_shortest_and_the_length_stated_come_first() {
		let mut rng = TestRng::new("the shortest first");
		let path = nibkeep_testkit::empty_directory(
			std::env::temp_dir(),
			&format!("nibkeep-store-shortest-{}", std::process::id()),
		);
		let (space, keys) = (rng.space_id(), SpaceKeys::new(0, rng.key()));
		let storage = nibkeep_testkit::storage_key();
		let log = crate::log_path(&path, space);
		let mut stored =
			StoredLog::open(&log, space, &keys, &storage, 3_600_000, []).expect("opens");
		let now = millis_at("2026-12-31", 9, 0);
		let note = noise("the note", 1_000);
		let hash = Hash::of(&note);
		let mut infected = Log::new(space, Clock::new(3_600_000));
		let mut copies: Vec<(Hash, Key)> = Vec::new();
		// The true copy comes last, after a long one and a short one that are called it.
		for bytes in [&vec![0; 300_000], &noise("short", 500), &note] {
			let (key, mut sealed) = (rng.key(), Vec::new());
			let blocks = BlobBlocks::Contents;
			let made = seal_compressed_blob(&key, blocks, &bytes[..], &mut sealed, &mut rng);
			let blob = made.expect("seals").sealed;
			infected
				.add_blob_key(hash, blob, key.clone(), &keys, &mut rng)
				.expect("adds the key");
			let wrapped = infected
				.wrapped_blob_keys_of(&blob)
				.expect("reads")
				.remove(0);
			(stored.receive_blob_key(blob, wrapped, &keys)).expect("keeps the key");
			let length = sealed.len() as u64;
			let kept = stored.receive_sealed_blob(&keys, blob, length, &sealed[..]);
			assert!(kept.expect("keeps the blob"));
			copies.push((blob, key));
		}
		let copies: Vec<(Hash, &Key)> = (copies.iter()).map(|(blob, key)| (*blob, key)).collect();
		let gives = |stored: &StoredLog, mut left: u64| {
			let opened = stored.open_first(&hash, &copies, (false, &mut left));
			let mut read = Vec::new();
			let whole = opened.expect("opens").reader.read_to_end(&mut read);
			(whole.is_ok() && read == note, left)
		};
		assert_eq!(gives(&stored, 300_000), (true, 300_000 - 1_500));
		assert_eq!(gives(&stored, 1_500), (true, 0));

		// As packs, they are read no further than what is left of that either, and lower it.
		let mut left = 1_500;
		for _ in 0..2 {
			let packed = stored.open_packed((&hash, None), (&hash, None), &mut left);
			assert!(packed.expect("reads").is_none(), "it is no pack");
			assert_eq!(left, 0);
		}

		// Nothing is left to read them by: only a statement tells them apart.
		let value = Value::content_of(hash, note.len() as u64);
		let statement = Statement::new(rng.statement_id(), rng.entity_id(), CONTENT, value);
		let (author, made) = (rng.signing_key(), vec![Operation::assert(statement)]);
		(stored.commit(&author, &keys, made, now, &mut rng)).expect("commits");
		assert_eq!(gives(&stored, 0), (true, 0));
		drop(stored);
		let _ = std::fs::remove_dir_all(&path);
	}

	/// A key calls garbage a content, which is too long to be read first: the recipe that gives
	/// the content comes before it, and the garbage only where nothing else gives it.
	#[test]
	fn what_only_a_key_calls_a_content_comes_after_what_gives_it() {
		let mut rng = TestRng::new("by a key's word alone");
		let path = nibkeep_testkit::empty_directory(
			std::env::temp_dir(),
			&format!("nibkeep-store-by-word-{}", std::process::id()),
		);
		let (space, keys) = (rng.space_id(), SpaceKeys::new(0, rng.key()));
		let storage = nibkeep_testkit::storage_key();
		let log = crate::log_path(&path, space);
		let mut stored =
			StoredLog::open(&log, space, &keys, &storage, 3_600_000, []).expect("opens");
		let note = noise("the note", 1_000);
		let hash = Hash::of(&note);
		let (key, mut sealed) = (rng.key(), Vec::new());
		let garbage = vec![0; 300_000];
		let blocks = BlobBlocks::Contents;
		let made = seal_compressed_blob(&key, blocks, &garbage[..], &mut sealed, &mut rng);
		let blob = made.expect("seals").sealed;
		let mut infected = Log::new(space, Clock::new(3_600_000));
		(infected.add_blob_key(hash, blob, key, &keys, &mut rng)).expect("adds the key");
		let mut wrapped = infected.wrapped_blob_keys_of(&blob).expect("reads");
		(stored.receive_blob_key(blob, wrapped.remove(0), &keys)).expect("keeps the key");
		let length = sealed.len() as u64;
		let kept = stored.receive_sealed_blob(&keys, blob, length, &sealed[..]);
		assert!(kept.expect("keeps the blob"));
		let gives = |stored: &StoredLog| {
			let opened = stored.open_reading(&hash, &keys, &mut 2_500);
			let mut read = Vec::new();
			let whole = opened.expect("opens").read_to_end(&mut read);
			whole.is_ok() && read == note
		};
		assert!(!gives(&stored), "the garbage alone is there");

		let recipe = Recipe::new(&[], [Piece::New(note.clone())]).expect("is one");
		let value = Value::content_of(hash, note.len() as u64);
		let version = Statement::new(rng.statement_id(), rng.entity_id(), CONTENT, value);
		let encoded = Some(nibkeep_base::cbor::to_vec(&recipe));
		let with = (vec![Operation::assert(version)], encoded);
		let (author, now) = (rng.signing_key(), millis_at("2027-01-01", 9, 0));
		(stored.commit_with_recipe(&author, &keys, with, now, &mut rng)).expect("commits");
		assert!(gives(&stored));
		drop(stored);
		let _ = std::fs::remove_dir_all(&path);
	}

	/// Any device that may edit the space can state a content as often as it likes, each time
	/// beside a recipe that gives something else as long. All of them together take no more
	/// reading than one opening may.
	#[test]
	fn however_many_recipes_give_something_else_they_are_read_up_to_one_limit() {
		let mut rng = TestRng::new("false recipes");
		let path = nibkeep_testkit::empty_directory(
			std::env::temp_dir(),
			&format!("nibkeep-store-false-recipes-{}", std::process::id()),
		);
		let (space, keys) = (rng.space_id(), SpaceKeys::new(0, rng.key()));
		let storage = nibkeep_testkit::storage_key();
		let log = crate::log_path(&path, space);
		let mut stored =
			StoredLog::open(&log, space, &keys, &storage, 3_600_000, []).expect("opens");
		let now = millis_at("2026-12-31", 9, 0);
		let (author, file) = (rng.signing_key(), rng.entity_id());
		let note = noise("the note", 1_000);
		let of = (Hash::of(&note), note.len() as u64);
		let mut state = |stored: &mut StoredLog, gives: Vec<u8>| {
			let recipe = Recipe::new(&[], [Piece::New(gives)]).expect("is one");
			let value = Value::content_of(of.0, of.1);
			let version = Statement::new(rng.statement_id(), file, CONTENT, value);
			let encoded = Some(nibkeep_base::cbor::to_vec(&recipe));
			let with = (vec![Operation::assert(version)], encoded);
			(stored.commit_with_recipe(&author, &keys, with, now, &mut rng)).expect("commits");
		};
		for n in 0..20 {
			state(&mut stored, noise(&format!("garbage {n}"), 1_000));
		}
		let mut left = 3_500;
		let opened = stored.open_reading(&of.0, &keys, &mut left);
		let read = opened.and_then(|mut reader| Ok(reader.read_to_end(&mut Vec::new())?));
		assert!(read.is_err(), "none gives it");
		assert_eq!(left, 500);
		let mut left = 3_500;
		assert!(!(stored.is_given_by_recipe(of, file, &keys, &mut left)).expect("reads"));
		assert_eq!(left, 500);
		// Where the limit lets each be read, the one that gives it is found among them.
		state(&mut stored, note.clone());
		let mut left = 21_000;
		let mut read = Vec::new();
		(stored.open_reading(&of.0, &keys, &mut left).expect("opens"))
			.read_to_end(&mut read)
			.expect("reads");
		assert_eq!(read, note);
		let mut left = 21_000;
		assert!((stored.is_given_by_recipe(of, file, &keys, &mut left)).expect("reads"));
		drop(stored);
		let _ = std::fs::remove_dir_all(&path);
	}

	#[test]
	fn a_content_much_longer_than_the_new_version_is_not_read_for_it() {
		assert!(may_give_enough(0, 0));
		assert!(may_give_enough(2_000, 1_000));
		assert!(!may_give_enough(2_002, 1_000));
		assert!(!may_give_enough(u64::MAX, 1 << 40));
	}
}
