//! Packs of a file's versions (`docs/spec/files.md`, section 6): making one, reading back which
//! versions come back from it, and what that makes spare.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read, Seek, SeekFrom};
use std::rc::Rc;

use nibkeep_base::{ChangeId, EntityId, Hash, StatementId};
use nibkeep_crypto::rand_core::CryptoRng;
use nibkeep_crypto::{BlobBlocks, BlobReader, Key, KeyId, SigningKey, seal_compressed_blob};
use nibkeep_files::{PackOf, holding, packs_of, stated_by};
use nibkeep_log::{BlobKey, SaidOfBlob, SpaceKeys, WrappedBlobKey};
use nibkeep_model::storage::Statements as _;
use nibkeep_model::{Operation, Qualifiers, Statement, Value, fields};
use nibkeep_std::{CHECKOUT, CONTENT, HOLDS, ORIGIN, PACK};
use nibkeep_versions::{Added, Base, Pack, Packing, Recipe, RecipeReader};

use super::purges::Going;
use super::versions::{ContentReader, MOST_PROVEN, Text, With, stated_length};
use super::{OpenedCheck, StoredLog};
use crate::StoreError;
use crate::blobs::{HeldBlob, Written};
use crate::file::{PackRow, Settled, Writes};
use crate::gone::{LogChanges, said_by};
use crate::state_file::Listed;

/// The most that is hashed to read one pack back, and to make one, which holds no more than
/// that of whole versions. Comparing the pack with recipes takes at most as much work again, and
/// so does finding which sealed copy is the pack.
const MOST_HASHED: u64 = 64 << 30;

/// How a pack being made takes a version that is sealed whole.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Room {
	/// Compared with the version before it, which is read whole for that.
	WithBefore,
	/// Compared with none, as the version before it is too long.
	Alone,
	/// Not, but the next pack has room for it.
	InTheNext,
	/// In no pack.
	Never,
}

/// How a version of `length` bytes is added to a pack that may read `left` more, which what is
/// read is taken from: the version, and the one of `before` bytes that it is compared with.
/// A recipe may state any length, so that one counts as well.
fn room_for(left: &mut u64, length: u64, before: Option<u64>) -> Room {
	let both = length.saturating_add(before.unwrap_or(0));
	let (reads, room) = if length > MOST_HASHED {
		return Room::Never;
	} else if both <= MOST_HASHED {
		(both, Room::WithBefore)
	} else {
		(length, Room::Alone)
	};
	match left.checked_sub(reads) {
		Some(rest) => {
			*left = rest;
			room
		}
		None => Room::InTheNext,
	}
}

/// How much is read at a time.
const READ_LEN: usize = 256 * 1024;

/// A version of a file, as a statement about it says.
#[derive(Clone, Copy, Debug)]
pub(super) struct Version {
	statement: StatementId,
	file: EntityId,
	/// The change that the statement is recorded by, and its number.
	change: Hash,
	number: i64,
	pub(super) content: Hash,
	length: Option<u64>,
	is_current: bool,
}

/// A pack that the replica made ([`StoredLog::pack_versions`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Made {
	/// The change that states it.
	pub change: ChangeId,
	/// How many versions it holds.
	pub versions: usize,
	/// How long the pack is, before it is compressed and sealed.
	pub length: u64,
	/// How many bytes it takes, sealed.
	pub sealed: u64,
	/// How many bytes what it replaces takes: the sealed blobs of whole versions and of new
	/// text, and the recipes.
	pub replaces: u64,
}

/// What came of packing the old versions of a file ([`StoredLog::pack_versions`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Packed {
	/// A pack was made.
	Made(Made),
	/// There are fewer than two versions to pack, or it was stopped.
	Not,
	/// The pack would not be so much smaller than what it replaces as it was to be.
	TooLittle,
}

/// Who makes a pack: the signing key, and the space's keys.
pub type By<'a> = (&'a SigningKey, &'a SpaceKeys);

/// Which versions of a file go into a pack.
#[derive(Clone, Copy)]
pub(super) struct Which<'a> {
	pub(super) file: EntityId,
	/// How many times less than what it replaces it is to take, or 0 for any room.
	pub(super) shrinks_by: u64,
	/// These alone, whatever else gives them, or else the file's old ones that no pack covers
	/// and its current ones are not read from.
	pub(super) these: Option<&'a BTreeSet<StatementId>>,
	/// What the pack is not to be, as a purge takes a content everywhere.
	pub(super) not: Option<&'a BTreeSet<Hash>>,
}

/// A pack that a statement about a file says to give a content.
#[derive(Clone, Copy, Debug)]
pub(super) struct About {
	pub(super) statement: StatementId,
	pub(super) content: Hash,
	/// Whether the replica holds it, and the content came back from it.
	pub(super) gives: bool,
}

/// How much the log knows of a file ([`StoredLog::with_versions`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Counts {
	/// How many versions, current ones and packed ones among them.
	pub versions: usize,
	/// How many packs, held or not.
	pub packs: usize,
}

/// The old versions of a file that no pack covers, by what they take
/// ([`StoredLog::loose_versions`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Loose {
	/// The file.
	pub file: EntityId,
	/// The last of the sealed blobs that hold one of them whole, which its current versions are
	/// not read from.
	pub last: Option<Hash>,
	/// How many they are.
	pub versions: usize,
	/// How many of them the replica holds sealed whole.
	pub blobs: usize,
	/// How many bytes those sealed blobs take.
	pub sealed: u64,
	/// How many bytes their contents have.
	pub length: u64,
	/// How many bytes the sealed blobs take that its current version is read from, or if there
	/// is none, the last of the others.
	pub newest: u64,
	/// Whether the replica holds each, sealed whole or as a recipe: some may be to come.
	pub is_all: bool,
}

/// What a replica can do without of a file's versions, as it reads them from packs that it
/// holds ([`Packs::spare_in`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Spare {
	/// The changes whose recipes nothing needs any more, of those that the replica has.
	pub recipes: BTreeSet<ChangeId>,
	/// The sealed blobs that nothing needs any more, of those that are there, with their
	/// contents, as all keys of each say.
	pub blobs: BTreeMap<Hash, Hash>,
}

/// Tells of sealed blobs whether something else holds them.
type IsThere<'a> = &'a dyn Fn(&Hash) -> bool;

/// Which packs are taken to be there, and which other sealed blobs.
#[derive(Clone, Copy)]
enum View<'a> {
	/// Those that the replica holds.
	Here,
	/// Those of these packs that the replica read back, and these blobs.
	Elsewhere {
		packs: IsThere<'a>,
		blobs: IsThere<'a>,
	},
	/// The blobs that the replica holds, with the packs that it did not read back: each that it
	/// holds, or may be without, as this says by the pack's length, is taken to give what it
	/// covers.
	Supposing(&'a dyn Fn(Option<u64>) -> bool),
}

/// The contents that recipes name.
#[derive(Default)]
struct Named {
	contents: BTreeSet<Hash>,
	/// Whether there are recipes that this replica cannot read, which may name any other.
	and_more: bool,
}

impl Named {
	fn may_name(&self, content: &Hash) -> bool {
		self.and_more || self.contents.contains(content)
	}
}

/// The packs of a space's files, and what this replica knows of them. It keeps what it looked
/// up, so each is for one thing to be done.
pub struct Packs<'a> {
	pub(super) stored: &'a StoredLog,
	pub(super) keys: &'a SpaceKeys,
	view: View<'a>,
	of_files: RefCell<BTreeMap<EntityId, Rc<[Known]>>>,
	named: RefCell<BTreeMap<EntityId, Rc<Named>>>,
	/// Whether each entity only records where a copy of a file is.
	of_copies: RefCell<BTreeMap<EntityId, bool>>,
	/// What a purge is about to take, packs among it, if one is.
	going: Option<&'a Going>,
}

/// A pack of a file, with what the replica knows of it.
#[derive(Clone, Debug)]
struct Known {
	statement: StatementId,
	content: Hash,
	found: Option<PackRow>,
	/// The sealed copy that was read back, if the replica still holds it.
	held: Option<Hash>,
	/// The versions that it is taken to give, if it is only taken to be there.
	supposed: Option<BTreeSet<StatementId>>,
}

impl Known {
	/// Whether the replica reads this version from the pack.
	fn gives(&self, version: StatementId) -> bool {
		if let Some(supposed) = &self.supposed {
			return supposed.contains(&version);
		}
		self.held.is_some()
			&& (self.found.as_ref()).is_some_and(|found| found.versions.contains(&version))
	}

	/// Its place among the packs of its file: the one that covers most versions goes first.
	fn place(&self) -> (std::cmp::Reverse<usize>, Hash) {
		let covers = match (&self.found, &self.supposed) {
			(Some(row), _) => row.versions.len() + row.rest.len(),
			(None, Some(supposed)) => supposed.len(),
			(None, None) => 0,
		};
		(std::cmp::Reverse(covers), self.content)
	}
}

impl std::fmt::Debug for Packs<'_> {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Packs").finish_non_exhaustive()
	}
}

impl<'a> Packs<'a> {
	/// The same, as they are once a purge took what it takes: none that it takes is there.
	#[must_use]
	pub fn once_purged(self, going: Option<&'a Going>) -> Self {
		Self {
			of_files: RefCell::default(),
			named: RefCell::default(),
			going,
			..self
		}
	}
}

impl Packs<'_> {
	/// The packs of a file.
	fn of(&self, file: EntityId) -> Result<Rc<[Known]>, StoreError> {
		if let Some(known) = self.of_files.borrow().get(&file) {
			return Ok(Rc::clone(known));
		}
		let mut known = self.stored.packs_known(file)?;
		if let Some(going) = self.going {
			let mut left = Vec::with_capacity(known.len());
			for pack in known {
				if (self.stored).is_pack_left(pack.statement, &pack.content, going)? {
					left.push(pack);
				}
			}
			known = left;
		}
		match self.view {
			View::Here => {}
			View::Elsewhere { packs, .. } => {
				for pack in &mut known {
					let read_back = (pack.found.as_ref()).and_then(|found| found.sealed);
					pack.held = read_back.filter(packs);
				}
			}
			View::Supposing(may_lack) => self.suppose((file, &mut known), may_lack)?,
		}
		let known: Rc<[Known]> = known.into();
		self.of_files.borrow_mut().insert(file, Rc::clone(&known));
		Ok(known)
	}

	/// Takes the packs of a file that the replica did not read back to be there, those that it
	/// holds and those that it may lack: each gives what came back from it once, or what it
	/// covers.
	fn suppose(
		&self,
		(file, known): (EntityId, &mut [Known]),
		may_lack: &dyn Fn(Option<u64>) -> bool,
	) -> Result<(), StoreError> {
		if known.iter().all(|pack| pack.held.is_some()) {
			return Ok(());
		}
		let changes: LogChanges<'_> = LogChanges::of(&self.stored.log);
		for of in packs_of(self.stored.log.state(), &changes, file)? {
			let Some(pack) = (known.iter_mut())
				.find(|pack| pack.statement == of.statement && pack.held.is_none())
			else {
				continue;
			};
			let copies = self.stored.copies_of_pack(&of.content, None)?;
			if !may_lack(of.length) && copies.is_empty() {
				continue;
			}
			let read_back = (pack.found.as_ref()).filter(|found| found.sealed.is_some());
			pack.supposed = Some(if let Some(found) = read_back {
				found.versions.clone()
			} else {
				let (covered, _) = self.stored.covered(&of)?;
				covered.iter().map(|version| version.statement).collect()
			});
		}
		Ok(())
	}

	/// The sealed copies of a content that are there, of its own or of new text, none of them
	/// secret.
	fn copies(&self, content: &Hash) -> Result<Vec<Hash>, StoreError> {
		let mut copies = self.stored.copies_for_recipes(content)?;
		copies.retain(|sealed| match self.view {
			View::Elsewhere { blobs, .. } => blobs(sealed),
			View::Here | View::Supposing(_) => self.stored.blobs.has(sealed),
		});
		Ok(copies)
	}

	/// The new texts that were sealed apart for a version with this content.
	fn texts_of(&self, version: &Hash) -> Result<BTreeSet<Hash>, StoreError> {
		let texts = self.stored.log.texts_of(version, self.keys)?;
		Ok(texts.into_iter().map(|(_, text)| text.content).collect())
	}

	/// Whether the replica reads a version of a file from a pack.
	fn is_given(&self, file: EntityId, version: StatementId) -> Result<bool, StoreError> {
		Ok(self.of(file)?.iter().any(|known| known.gives(version)))
	}

	/// Whether every statement that holds a content is about a version of a file that the
	/// replica reads from a pack: not so if none holds it.
	fn is_given_wherever_stated(&self, content: &Hash) -> Result<bool, StoreError> {
		let mut is_one = false;
		for stated in &self.stored.postings().holding(content)? {
			let statement = &stated.statement;
			if statement.field == CONTENT && self.is_given(statement.entity, statement.id)? {
				is_one = true;
			} else if !self.only_names(statement)? {
				return Ok(false);
			}
		}
		Ok(is_one)
	}

	/// Whether nothing needs the recipe of a change: each content that the change states is read
	/// from a pack, wherever it is stated.
	///
	/// # Errors
	///
	/// Returns an error if the files cannot be read.
	pub fn needs_no_recipe(&self, change: ChangeId) -> Result<bool, StoreError> {
		self.is_recipe_spare(*change.hash())
	}

	/// As [`Packs::needs_no_recipe`] says.
	pub(super) fn is_recipe_spare(&self, change: Hash) -> Result<bool, StoreError> {
		let stated = self.stored.contents_stated_by(change, self.keys)?;
		for (_, content) in &stated {
			if !self.is_given_wherever_stated(content)? {
				return Ok(false);
			}
		}
		Ok(!stated.is_empty())
	}

	/// Whether the recipe of a version may be there: something else may hold one that this
	/// replica let go of, or that did not come here yet.
	fn may_have_recipe(&self, version: &Version) -> Result<bool, StoreError> {
		let is_here = self.stored.file().recipe_len(version.number)?.is_some();
		let elsewhere = matches!(self.view, View::Elsewhere { .. });
		Ok(is_here || (elsewhere && self.stored.file().is_recipe_elsewhere(version.number)?))
	}

	/// The contents that the recipes of a file's versions name, those that something needs.
	fn named(&self, file: EntityId) -> Result<Rc<Named>, StoreError> {
		if let Some(named) = self.named.borrow().get(&file) {
			return Ok(Rc::clone(named));
		}
		let mut named = Named::default();
		for version in self.stored.versions_of(file)? {
			if !self.may_have_recipe(&version)? || self.is_recipe_spare(version.change)? {
				continue;
			}
			if let Some(recipe) = self.stored.recipe_with(version.change, self.keys)? {
				(named.contents).extend(recipe.contents().iter().copied());
			} else if self.stored.file().recipe_len(version.number)?.is_none() {
				named.and_more = true;
			}
		}
		let named = Rc::new(named);
		self.named.borrow_mut().insert(file, Rc::clone(&named));
		Ok(named)
	}

	/// Whether this replica needs no blob of a content, whether or not it holds one: nothing
	/// needed it but versions of files that the replica reads from packs.
	///
	/// # Errors
	///
	/// Returns an error if the files cannot be read.
	pub fn is_spare(&self, content: &Hash) -> Result<bool, StoreError> {
		let mut files = BTreeSet::new();
		let mut packs = Vec::new();
		// The content itself, and the versions that it is new text of.
		let mut held_for = vec![*content];
		let texts = self.stored.log.text_keys(content, self.keys)?;
		held_for.extend((texts.iter()).filter_map(|(_, text)| text.version()));
		for held in &held_for {
			let stated = self.stored.postings().holding(held)?;
			// New text of a version that nothing states any more goes with its purge.
			if stated.is_empty() && held != content {
				return Ok(false);
			}
			for stated in &stated {
				let statement = &stated.statement;
				if held == content && statement.field == PACK {
					packs.push((statement.entity, statement.id));
				} else if statement.field == CONTENT
					&& self.is_given(statement.entity, statement.id)?
				{
					files.insert(statement.entity);
				} else if !self.only_names(statement)? {
					return Ok(false);
				}
			}
		}
		if files.is_empty() && packs.is_empty() {
			return Ok(false);
		}
		for file in files {
			if self.named(file)?.may_name(content) {
				return Ok(false);
			}
		}
		for (file, pack) in packs {
			if !self.is_pack_spare(file, pack)? {
				return Ok(false);
			}
		}
		Ok(true)
	}

	/// Whether a statement of a content only names it: what a thumbnail was made of, or what a
	/// plain copy of a file held, which is recorded where the copy is.
	fn only_names(&self, statement: &Statement) -> Result<bool, StoreError> {
		if nibkeep_std::names_content_only(&statement.field) {
			return Ok(true);
		}
		if statement.field != CONTENT {
			return Ok(false);
		}
		if let Some(is_so) = self.of_copies.borrow().get(&statement.entity) {
			return Ok(*is_so);
		}
		let is_so = self.stored.is_of_a_copy(statement.entity)?;
		(self.of_copies.borrow_mut()).insert(statement.entity, is_so);
		Ok(is_so)
	}

	/// Whether each version that came back from a pack is also read from one that goes before
	/// it: not so for a pack that gave none.
	fn is_pack_spare(&self, file: EntityId, statement: StatementId) -> Result<bool, StoreError> {
		let packs = self.of(file)?;
		let Some(this) = packs.iter().find(|known| known.statement == statement) else {
			return Ok(false);
		};
		let found = (this.found.as_ref()).map(|found| &found.versions);
		let came_back = this.supposed.as_ref().or(found);
		let place = this.place();
		Ok(came_back.is_some_and(|versions| {
			!versions.is_empty()
				&& versions.iter().all(|version| {
					(packs.iter()).any(|known| known.place() < place && known.gives(*version))
				})
		}))
	}

	/// The packs longer than `most`, by their statements, or of a length that these do not say:
	/// each content with whether the pack could make a sealed blob spare that the replica holds,
	/// if it came.
	///
	/// # Errors
	///
	/// Returns an error if the files cannot be read.
	pub fn longer_than(&self, most: u64) -> Result<BTreeMap<Hash, bool>, StoreError> {
		let (mut long, mut short) = (BTreeMap::new(), BTreeSet::new());
		let storage = self.stored.postings();
		for (file, _) in storage.with_more_than(0, Listed::Packs)? {
			for id in storage.of_field(file, &PACK)? {
				let value = storage
					.get(id)?
					.map(|stated| stated.statement.value.clone());
				let Some((content, length)) =
					value.and_then(|value| Some((value.as_content()?, stated_length(&value))))
				else {
					continue;
				};
				if length.is_some_and(|length| length <= most) {
					short.insert(content);
					continue;
				}
				let could = long.entry(content).or_insert(false);
				*could = *could || self.could_make_spare(file, id)?;
			}
		}
		long.retain(|content, _| !short.contains(content));
		Ok(long)
	}

	/// Whether a sealed blob that is there, of a version that this pack gives, or of its new
	/// text, is spare.
	fn could_make_spare(&self, file: EntityId, pack: StatementId) -> Result<bool, StoreError> {
		let packs = self.of(file)?;
		let Some(pack) = packs.iter().find(|known| known.statement == pack) else {
			return Ok(false);
		};
		for version in self.stored.versions_of(file)? {
			if !pack.gives(version.statement) {
				continue;
			}
			let mut contents = self.texts_of(&version.content)?;
			contents.insert(version.content);
			for content in &contents {
				if !self.copies(content)?.is_empty() && self.is_spare(content)? {
					return Ok(true);
				}
			}
		}
		Ok(false)
	}

	/// What the packs of a file make spare.
	///
	/// # Errors
	///
	/// Returns an error if the files cannot be read.
	pub fn spare_in(&self, file: EntityId) -> Result<Spare, StoreError> {
		let mut spare = Spare::default();
		let packs = self.of(file)?;
		if (packs.iter()).all(|known| known.held.is_none() && known.supposed.is_none()) {
			return Ok(spare);
		}
		let mut candidates: BTreeSet<Hash> = packs.iter().map(|known| known.content).collect();
		for version in self.stored.versions_of(file)? {
			if !self.is_given(file, version.statement)? {
				continue;
			}
			if self.may_have_recipe(&version)? && self.is_recipe_spare(version.change)? {
				spare.recipes.insert(ChangeId::from_hash(version.change));
			}
			candidates.insert(version.content);
			candidates.extend(self.texts_of(&version.content)?);
		}
		for content in candidates {
			let there = self.copies(&content)?;
			if there.is_empty() || !self.is_spare(&content)? {
				continue;
			}
			for sealed in there {
				if (self.stored).is_said_to_hold(&sealed, &content, self.keys)? {
					spare.blobs.insert(sealed, content);
				}
			}
		}
		Ok(spare)
	}

	/// What the packs of the space's files make spare, together. Of those that the replica
	/// holds, it leaves out the files that nothing was spare of when it looked last and that got
	/// no pack since, nor lost anything to a purge, as looking at one reads all of its versions.
	///
	/// # Errors
	///
	/// Returns an error if the files cannot be read.
	pub fn spare(&self) -> Result<Spare, StoreError> {
		let mut spare = Spare::default();
		for file in self.unsettled(Settled::Whole)?.into_keys() {
			let of_file = self.spare_in(file)?;
			spare.recipes.extend(of_file.recipes);
			spare.blobs.extend(of_file.blobs);
		}
		Ok(spare)
	}

	/// The files with packs that are there, with the statements of those packs. Of those that
	/// the replica holds, it leaves out the files that are known to be settled so far.
	fn unsettled(
		&self,
		so_far: Settled,
	) -> Result<BTreeMap<EntityId, Vec<StatementId>>, StoreError> {
		let mut files: BTreeMap<EntityId, (Vec<StatementId>, bool)> = BTreeMap::new();
		let rows = if matches!(self.view, View::Here) {
			self.stored.file().settled_packs()?
		} else {
			(self.stored.file().pack_rows()?.into_iter())
				.filter(|row| row.sealed.is_some())
				.map(|row| (row.statement, None))
				.collect()
		};
		for (statement, settled) in rows {
			if let Some(stated) = self.stored.postings().get(statement)? {
				let (packs, is_one) = files.entry(stated.statement.entity).or_default();
				packs.push(statement);
				*is_one |= settled < Some(so_far);
			}
		}
		Ok((files.into_iter())
			.filter(|(_, (_, is_one))| *is_one)
			.map(|(file, (packs, _))| (file, packs))
			.collect())
	}
}

/// A reader that fails once it is to stop.
struct Until<'a, R> {
	reader: R,
	stop: &'a dyn Fn() -> bool,
}

impl<R: Read> Read for Until<'_, R> {
	fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
		if (self.stop)() {
			return Err(io::Error::other("stopped"));
		}
		self.reader.read(buffer)
	}
}

impl<R: Seek> Seek for Until<'_, R> {
	fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
		self.reader.seek(position)
	}
}

/// A content that a pack is made from: one of them is open at a time.
struct Opened<'a> {
	stored: &'a StoredLog,
	keys: &'a SpaceKeys,
	content: Hash,
	length: u64,
	position: u64,
	open: Rc<RefCell<Option<(Hash, ContentReader)>>>,
}

impl Read for Opened<'_> {
	fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
		let mut open = self.open.borrow_mut();
		let is_open = |open: &(Hash, ContentReader)| open.0 == self.content;
		if !open.as_ref().is_some_and(is_open) {
			let reader = (self.stored.open_source(&self.content, self.keys))
				.map_err(io::Error::other)?
				.ok_or(io::ErrorKind::NotFound)?;
			*open = Some((self.content, reader));
		}
		let Some((_, reader)) = open.as_mut() else {
			return Ok(0);
		};
		reader.seek(SeekFrom::Start(self.position))?;
		let read = reader.read(buffer)?;
		self.position += read as u64;
		Ok(read)
	}
}

impl Seek for Opened<'_> {
	fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
		let position = match position {
			SeekFrom::Start(position) => Some(position),
			SeekFrom::End(by) => self.length.checked_add_signed(by),
			SeekFrom::Current(by) => self.position.checked_add_signed(by),
		};
		self.position = position.ok_or(io::ErrorKind::InvalidInput)?;
		Ok(self.position)
	}
}

/// Whether a reader gives all that it is to, unless it is to stop.
pub(super) fn reads_whole(mut reader: impl Read, stop: &dyn Fn() -> bool) -> Option<bool> {
	let mut buffer = vec![0; READ_LEN];
	loop {
		if stop() {
			return None;
		}
		match reader.read(&mut buffer) {
			Ok(0) => return Some(true),
			Ok(_) => {}
			Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
			Err(_) => return Some(false),
		}
	}
}

/// Whether a reader gives all of its content, which is `length` bytes long, read whole and then
/// back at its start: `None` if that is more than `left`, which this lowers.
pub(super) fn proves(reader: &mut (impl Read + Seek), length: u64, left: &mut u64) -> Option<bool> {
	*left = left.checked_sub(length)?;
	Some(reads_whole(&mut *reader, &|| false) == Some(true) && reader.rewind().is_ok())
}

impl StoredLog {
	/// The packs of the space's files that this replica holds.
	#[must_use]
	pub fn packs<'a>(&'a self, keys: &'a SpaceKeys) -> Packs<'a> {
		self.packs_as(View::Here, keys)
	}

	/// The packs of the space's files, as if the replica held each that it could fetch, and as
	/// if all that a pack covers came back from it.
	#[must_use]
	pub fn packs_if_fetched<'a>(&'a self, keys: &'a SpaceKeys) -> Packs<'a> {
		self.packs_as(View::Supposing(&|_| true), keys)
	}

	/// The packs of the space's files, with those that this replica did not read back: each that
	/// it holds, or may be without, as `may_lack` says by a pack's length, if the statement gives
	/// it, is taken to give all that it covers.
	#[must_use]
	pub fn packs_supposing<'a>(
		&'a self,
		may_lack: &'a dyn Fn(Option<u64>) -> bool,
		keys: &'a SpaceKeys,
	) -> Packs<'a> {
		self.packs_as(View::Supposing(may_lack), keys)
	}

	/// The packs of the space's files that something else holds, such as a backup, whose sealed
	/// blobs `is_there` tells: only those that this replica read back count.
	#[must_use]
	pub fn packs_elsewhere<'a>(
		&'a self,
		is_there: &'a dyn Fn(&Hash) -> bool,
		keys: &'a SpaceKeys,
	) -> Packs<'a> {
		let (packs, blobs) = (is_there, is_there);
		self.packs_as(View::Elsewhere { packs, blobs }, keys)
	}

	/// The packs of the space's files that a mailbox holds, whose sealed blobs `is_there` tells:
	/// only those that this replica read back count. It may hold any other blob, and any recipe.
	#[must_use]
	pub fn packs_in_mailbox<'a>(
		&'a self,
		is_there: &'a dyn Fn(&Hash) -> bool,
		keys: &'a SpaceKeys,
	) -> Packs<'a> {
		let (packs, blobs): (_, IsThere<'_>) = (is_there, &|_| true);
		self.packs_as(View::Elsewhere { packs, blobs }, keys)
	}

	fn packs_as<'a>(&'a self, view: View<'a>, keys: &'a SpaceKeys) -> Packs<'a> {
		Packs {
			stored: self,
			keys,
			view,
			of_files: RefCell::default(),
			named: RefCell::default(),
			of_copies: RefCell::default(),
			going: None,
		}
	}

	/// The packs that statements about a file refer to, with what the replica found of each.
	fn packs_known(&self, file: EntityId) -> Result<Vec<Known>, StoreError> {
		let mut packs = Vec::new();
		let storage = self.postings();
		for statement in storage.of_field(file, &PACK)? {
			let stated = storage.get(statement)?;
			let Some(content) = stated.and_then(|stated| stated.statement.value.as_content())
			else {
				continue;
			};
			let found = self.file().pack_row(statement)?;
			let held = (found.as_ref())
				.filter(|found| found.held)
				.and_then(|found| found.sealed)
				.filter(|sealed| self.blobs.has(sealed));
			packs.push(Known {
				statement,
				content,
				found,
				held,
				supposed: None,
			});
		}
		Ok(packs)
	}

	/// The versions of a file, in the order in which this replica took their changes in. Those
	/// that one change states, as a move's does, are in the order in which the space that they
	/// came from recorded them, so that each follows the one it was made from.
	fn versions_of(&self, file: EntityId) -> Result<Vec<Version>, StoreError> {
		let mut versions = Vec::new();
		for (recorded, is_current) in self.postings().all_of_field(file, &CONTENT)? {
			let (Some(change), Some(content)) =
				(recorded.change, recorded.statement.value.as_content())
			else {
				continue;
			};
			let Some(number) = self.file().number_of(ChangeId::from_hash(change))? else {
				continue;
			};
			let qualifiers = &recorded.statement.qualifiers;
			let carried_at = match qualifiers.get(&fields::CARRIED_AT) {
				Some(Value::Integer(at)) => Some(*at),
				_ => None,
			};
			let order = (number, carried_at, recorded.statement.id);
			let version = Version {
				statement: recorded.statement.id,
				file,
				change,
				number,
				content,
				length: stated_length(&recorded.statement.value),
				is_current,
			};
			versions.push((order, version));
		}
		versions.sort_unstable_by_key(|(order, _)| *order);
		Ok(versions.into_iter().map(|(_, version)| version).collect())
	}

	/// The recipe that the change of a version has, if it could give the version, as far as
	/// can be told without following it: it gives the length that the version states, and names
	/// contents of the same file's versions alone, as for every reader.
	fn recipe_for(
		&self,
		version: &Version,
		keys: &SpaceKeys,
	) -> Result<Option<Recipe>, StoreError> {
		let Some(recipe) = self.recipe_with(version.change, keys)? else {
			return Ok(None);
		};
		let could = (version.length).is_none_or(|length| length == recipe.length())
			&& self.names_only_versions(&recipe, (version.file, &CONTENT))?;
		Ok(could.then_some(recipe))
	}

	/// The contents that a change states, each with the statement, in fields of any kind: none
	/// if the replica cannot read what it says.
	pub(super) fn contents_stated_by(
		&self,
		change: Hash,
		keys: &SpaceKeys,
	) -> Result<Vec<(StatementId, Hash)>, StoreError> {
		let payload = said_by(&self.log, ChangeId::from_hash(change), keys)?;
		let mut stated = Vec::new();
		for operation in payload.into_iter().flat_map(|payload| payload.operations) {
			if let Operation::Assert { statement, .. } = operation
				&& let Some(content) = statement.value.as_content()
			{
				let storage = self.log.state().storage();
				stated.push((storage.goes_by(statement.id, statement.entity)?, content));
			}
		}
		Ok(stated)
	}

	/// The versions that a pack covers, and whether each change that it names made one of them.
	pub(super) fn covered(&self, pack: &PackOf) -> Result<(Vec<Version>, bool), StoreError> {
		let changes: LogChanges<'_> = LogChanges::of(&self.log);
		let (mut covered, mut named) = (Vec::new(), BTreeSet::new());
		for version in self.versions_of(pack.file)? {
			let made_by = pack.covers(version.statement, self.log.state(), &changes)?;
			if let Some(change) = made_by {
				named.insert(change);
				covered.push(version);
			}
		}
		Ok((covered, named.len() >= pack.holds.len()))
	}

	/// The changes of these whose contents are all among those of the versions that `is_given`
	/// says a pack gives, by their numbers. A change may state one content more than once, as
	/// that of a file and of its checkout.
	fn without_recipes(
		&self,
		covered: &[Version],
		keys: &SpaceKeys,
		is_given: impl Fn(StatementId) -> bool,
	) -> Result<BTreeSet<i64>, StoreError> {
		let mut changes = BTreeSet::new();
		let given: BTreeSet<Hash> = (covered.iter())
			.filter(|version| is_given(version.statement))
			.map(|version| version.content)
			.collect();
		let made: BTreeMap<i64, Hash> = (covered.iter())
			.map(|version| (version.number, version.change))
			.collect();
		for (number, change) in made {
			let stated = self.contents_stated_by(change, keys)?;
			if !stated.is_empty() && stated.iter().all(|(_, content)| given.contains(content)) {
				changes.insert(number);
			}
		}
		Ok(changes)
	}

	/// Whether a pack of a file gives, or is to give, the version that a change made, so that
	/// its recipe may be gone from any replica.
	pub(super) fn is_packed(&self, file: EntityId, change: Hash) -> Result<bool, StoreError> {
		let Some(number) = self.file().number_of(ChangeId::from_hash(change))? else {
			return Ok(false);
		};
		Ok((self.packs_known(file)?.iter())
			.filter_map(|known| known.found.as_ref())
			.any(|found| found.changes.contains(&number)))
	}

	/// Opens a content that a pack is made from: from a blob, of its own or of new text, or as
	/// any content is.
	fn open_source(
		&self,
		content: &Hash,
		keys: &SpaceKeys,
	) -> Result<Option<ContentReader>, StoreError> {
		let (copies, mut left) = (self.sources(content)?, MOST_PROVEN);
		let others = copies.len() == 1
			&& (self.is_in_packs(content, &mut left)?
				|| !self.stated_recipes(content, None, keys)?.is_empty());
		if let Some((reader, _)) = self.open_copy(content, copies, (others, &mut left))? {
			return Ok(Some(ContentReader::Blob(Box::new(reader))));
		}
		match self.open_content(content, keys) {
			Ok(reader) => Ok(Some(reader)),
			Err(StoreError::MissingBlob | StoreError::DamagedBlob) => Ok(None),
			Err(error) => Err(error),
		}
	}

	/// The sealed copies of a pack that the replica holds, with their keys: the one that was
	/// read back alone, if the replica holds that.
	pub(super) fn copies_of_pack(
		&self,
		pack: &Hash,
		read_back: Option<Hash>,
	) -> Result<Vec<(Hash, BlobKey)>, StoreError> {
		let mut copies = self.held_as(pack, false)?;
		copies.retain(|(sealed, _)| read_back.is_none_or(|read| read == *sealed));
		Ok(copies)
	}

	/// Opens a content of this length, if the statement gives one, from a pack: `None` if the
	/// pack does not read, or says that it holds none such. Finding the pack among several sealed
	/// copies takes no more than `left` bytes, and lowers that.
	pub(super) fn open_packed(
		&self,
		(pack, read_back): (&Hash, Option<Hash>),
		(content, length): (&Hash, Option<u64>),
		left: &mut u64,
	) -> Result<Option<RecipeReader<BlobReader<HeldBlob>>>, StoreError> {
		let copies = self.copies_of_pack(pack, read_back)?;
		let Some((mut reader, _)) = self.open_copy(pack, copies, (false, left))? else {
			return Ok(None);
		};
		let Ok(Some(read)) = Pack::read(&mut reader) else {
			return Ok(None);
		};
		if length.is_some_and(|length| read.length_of(content) != Some(length)) {
			return Ok(None);
		}
		Ok(read.reader(content, reader).ok().flatten())
	}

	/// Opens a content from a pack that the replica read back, and that `going` leaves, with
	/// `left` as [`StoredLog::open_packed`] says.
	pub(super) fn open_from_packs(
		&self,
		content: &Hash,
		going: Option<&Going>,
		left: &mut u64,
	) -> Result<Option<RecipeReader<BlobReader<HeldBlob>>>, StoreError> {
		for stated in self.postings().holding(content)? {
			let statement = &stated.statement;
			if statement.field != CONTENT {
				continue;
			}
			let of = (content, stated_length(&statement.value));
			for known in self.packs_known(statement.entity)? {
				if !known.gives(statement.id) {
					continue;
				}
				if let Some(going) = going
					&& (known.held.is_some_and(|sealed| going.takes(&sealed))
						|| !self.is_pack_left(known.statement, &known.content, going)?)
				{
					continue;
				}
				if let Some(reader) = self.open_packed((&known.content, known.held), of, left)? {
					return Ok(Some(reader));
				}
			}
		}
		Ok(None)
	}

	/// The packs of files with a content that the replica holds and did not read back yet, each
	/// with the length that a statement gives the content.
	pub(super) fn packs_unread(
		&self,
		content: &Hash,
	) -> Result<BTreeSet<(Hash, Option<u64>)>, StoreError> {
		let mut unread = BTreeSet::new();
		for stated in self.postings().holding(content)? {
			let statement = &stated.statement;
			if statement.field != CONTENT {
				continue;
			}
			for known in self.packs_known(statement.entity)? {
				if known.held.is_none() && self.holds_ordinary_blob(&known.content)? {
					unread.insert((known.content, stated_length(&statement.value)));
				}
			}
		}
		Ok(unread)
	}

	/// Opens a content from one of these packs, which were not read back yet: from the first
	/// that gives it, as reading it whole shows, which may take no more than `left` bytes and
	/// lowers that.
	pub(super) fn open_unread(
		&self,
		content: &Hash,
		unread: BTreeSet<(Hash, Option<u64>)>,
		left: &mut u64,
	) -> Result<Option<RecipeReader<BlobReader<HeldBlob>>>, StoreError> {
		for (pack, length) in unread {
			if let Some(mut reader) = self.open_packed((&pack, None), (content, length), left)? {
				let length = reader.len();
				if proves(&mut reader, length, left) == Some(true) {
					return Ok(Some(reader));
				}
			}
		}
		Ok(None)
	}

	/// Whether a pack that the replica holds gives a content, or says so, if it was not read
	/// back yet, with `left` as [`StoredLog::open_packed`] says.
	pub(super) fn is_in_packs(&self, content: &Hash, left: &mut u64) -> Result<bool, StoreError> {
		if self.open_from_packs(content, None, left)?.is_some() {
			return Ok(true);
		}
		for (pack, length) in self.packs_unread(content)? {
			if self
				.open_packed((&pack, None), (content, length), left)?
				.is_some()
			{
				return Ok(true);
			}
		}
		Ok(false)
	}

	/// The packs that give a content, by the hashes of their contents: those that the replica
	/// reads it from, and those that say they hold it and that the replica holds no copy of.
	pub(super) fn packs_with(&self, content: &Hash) -> Result<Vec<Hash>, StoreError> {
		let about = self.packs_about(content)?;
		Ok(about.into_iter().map(|pack| pack.content).collect())
	}

	/// As [`StoredLog::packs_with`] says, each with the statement that refers to it.
	pub(super) fn packs_about(&self, content: &Hash) -> Result<Vec<About>, StoreError> {
		let (mut reads, mut said) = (Vec::new(), Vec::new());
		for stated in self.postings().holding(content)? {
			let statement = &stated.statement;
			if statement.field != CONTENT {
				continue;
			}
			let changes: LogChanges<'_> = LogChanges::of(&self.log);
			let known = self.packs_known(statement.entity)?;
			if known.is_empty() {
				continue;
			}
			for pack in packs_of(self.log.state(), &changes, statement.entity)? {
				let known = (known.iter()).find(|known| known.statement == pack.statement);
				let about = |gives| About {
					statement: pack.statement,
					content: pack.content,
					gives,
				};
				if known.is_some_and(|known| known.gives(statement.id)) {
					reads.push(about(true));
				} else if known.is_none_or(|known| known.held.is_none())
					&& (pack.covers(statement.id, self.log.state(), &changes)?).is_some()
				{
					said.push(about(false));
				}
			}
		}
		reads.extend(said);
		Ok(reads)
	}

	/// The packs that this replica reads an ordinary content from, each by the sealed copy that
	/// it read back and still holds, with the hash of the pack's content.
	///
	/// # Errors
	///
	/// Returns an error if the files cannot be read.
	pub fn packs_giving(&self, content: &Hash) -> Result<Vec<(Hash, Hash)>, StoreError> {
		let mut giving = Vec::new();
		for stated in self.postings().holding(content)? {
			let statement = &stated.statement;
			if statement.field != CONTENT {
				continue;
			}
			for known in self.packs_known(statement.entity)? {
				if let Some(sealed) = known.held
					&& known.gives(statement.id)
					&& self.holds_sealed(&sealed)
					&& !giving.contains(&(sealed, known.content))
				{
					giving.push((sealed, known.content));
				}
			}
		}
		Ok(giving)
	}

	/// Takes in the packs that came, and those that went: finds which versions come back from
	/// each that the replica holds, and which versions those cover that it keeps none of, as
	/// `keeps` tells by a pack's length, if the statement gives it. Returns the files of the
	/// packs that it read back. It leaves those that take more than `most` bytes sealed, and what
	/// `stop` makes it leave, for another time. `own` is the replica's key: a recipe that it made
	/// itself is known to give its version. Blob keys that falsely say to be of a pack are dropped,
	/// as [`StoredLog::check_opened_blob`] says, and returned too.
	///
	/// # Errors
	///
	/// Returns an error if the files cannot be read or written.
	pub fn take_in_packs(
		&mut self,
		(own, keys): (KeyId, &SpaceKeys),
		keeps: &dyn Fn(Option<u64>) -> bool,
		(most, stop): (u64, &dyn Fn() -> bool),
	) -> Result<(BTreeSet<EntityId>, Vec<WrappedBlobKey>), StoreError> {
		self.check_usable()?;
		self.check_not_in_batch()?;
		let mut rows: BTreeMap<StatementId, PackRow> = (self.file().pack_rows()?.into_iter())
			.map(|row| (row.statement, row))
			.collect();
		let (mut writes, mut read) = (Writes::default(), BTreeSet::new());
		let mut dropped = Vec::new();
		'files: for (file, _) in self.postings().with_more_than(0, Listed::Packs)? {
			let changes: LogChanges<'_> = LogChanges::of(&self.log);
			let packs = packs_of(self.log.state(), &changes, file)?;
			for pack in packs {
				let before = rows.remove(&pack.statement);
				let reading = (most, stop);
				let mut proves = false;
				let row = loop {
					let which = (before.as_ref(), proves);
					let copy =
						match self.copy_to_read_back(&pack, which, keys, reading, &mut dropped)? {
							PackCopy::Is(sealed) => Some(sealed),
							PackCopy::None => None,
							PackCopy::Later => break TakenIn::AsBefore,
							PackCopy::Stopped => break 'files,
						};
					let (by, before_it) = ((own, keys), (before.as_ref(), copy));
					let Some(row) = self.taken_in(&pack, before_it, by, keeps, reading)? else {
						break 'files;
					};
					// A copy that gives every version needs no other proof. Of one that does not,
					// only its key says that it is the pack.
					if !proves
						&& matches!(&row, TakenIn::Found(row) if row.held && !row.rest.is_empty())
					{
						proves = true;
						continue;
					}
					break row;
				};
				match row {
					TakenIn::AsBefore => {}
					TakenIn::Unknown => {
						writes.unknown_packs.extend(before.map(|row| row.statement));
					}
					TakenIn::Found(row) => {
						if row.held {
							read.insert(file);
						}
						writes.packs.push(row);
					}
				}
			}
		}
		// Those that a purge took away, unless some were left.
		if !stop() {
			writes.unknown_packs.extend(rows.into_keys());
		}
		if !writes.is_empty() {
			self.commit_pending();
			self.save_records(&writes)?;
		}
		Ok((read, dropped))
	}

	/// The sealed copy of a pack that the replica is to read versions from: the one that it read
	/// back before, or the only one, unless `proves`; or else the first that is the pack, the
	/// shortest tried first. Only their keys say so, so each is read whole, and the keys found
	/// wrong are dropped, and added to `dropped`: none is read again. One of another length than
	/// the statement gives is not read, nor one of more than [`MOST_HASHED`], as no replica makes
	/// such a pack. What takes more than `most` bytes sealed, or more reading than that with those
	/// before it, is left for another time.
	fn copy_to_read_back(
		&mut self,
		pack: &PackOf,
		(before, proves): (Option<&PackRow>, bool),
		keys: &SpaceKeys,
		(most, stop): (u64, &dyn Fn() -> bool),
		dropped: &mut Vec<WrappedBlobKey>,
	) -> Result<PackCopy, StoreError> {
		let copies = self.copies_of_pack(&pack.content, None)?;
		// One that did not give every version then was found to be the pack.
		let read_back = before.and_then(|row| row.sealed);
		if let Some(sealed) = read_back.filter(|read| copies.iter().any(|(it, _)| it == read))
			&& !(proves && before.is_some_and(|row| row.rest.is_empty()))
		{
			return Ok(PackCopy::Is(sealed));
		}
		let (mut to_read, mut none_else) = (Vec::new(), PackCopy::None);
		for (sealed, BlobKey { key, .. }) in copies {
			let Ok(blob) = self.blobs.open(&sealed) else {
				none_else = PackCopy::Later;
				continue;
			};
			let size = blob.size()?;
			// What a key does not even open shows so at once.
			let length = BlobReader::new(&key, pack.content, blob).map_or(0, |reader| reader.len());
			let is_other = |stated: u64| length != 0 && length != stated;
			if length > MOST_HASHED || pack.length.is_some_and(is_other) {
				continue;
			}
			if size > most {
				none_else = PackCopy::Later;
				continue;
			}
			to_read.push((length, sealed, key));
		}
		if let [(length, sealed, _)] = &to_read[..]
			&& !proves
			&& *length != 0
			&& matches!(none_else, PackCopy::None)
		{
			return Ok(PackCopy::Is(*sealed));
		}
		to_read.sort_by_key(|(length, sealed, _)| (*length, *sealed));
		let mut left = MOST_HASHED;
		for (length, sealed, key) in to_read {
			let Some(rest) = left.checked_sub(length) else {
				return Ok(PackCopy::Later);
			};
			left = rest;
			match self.check_blob_key(&sealed, (pack.content, &key), keys, stop) {
				Ok(OpenedCheck::Holds { dropped: wrong, .. }) => {
					dropped.extend(wrong);
					return Ok(PackCopy::Is(sealed));
				}
				Ok(OpenedCheck::WrongKey(wrong)) => {
					dropped.extend(wrong);
					// It was read again before its key was taken for wrong.
					left = left.saturating_sub(length);
				}
				Ok(OpenedCheck::Unread) if stop() => return Ok(PackCopy::Stopped),
				Ok(OpenedCheck::Unread | OpenedCheck::Damaged) | Err(StoreError::Io(_)) => {
					none_else = PackCopy::Later;
				}
				Err(error) => return Err(error),
			}
		}
		Ok(none_else)
	}

	/// What the replica finds of a pack now, by the sealed copy that it reads the pack from, if
	/// it has one, `before` being what it found last. `None` if it was stopped.
	fn taken_in(
		&self,
		pack: &PackOf,
		(before, copy): (Option<&PackRow>, Option<Hash>),
		(own, keys): (KeyId, &SpaceKeys),
		keeps: &dyn Fn(Option<u64>) -> bool,
		(most, stop): (u64, &dyn Fn() -> bool),
	) -> Result<Option<TakenIn>, StoreError> {
		// What was found of the same copy, or of its absence, stands unless the pack covers a
		// version now that it did not then.
		let is_same = |row: &&PackRow| row.sealed == copy && row.held == copy.is_some();
		let same = before.filter(is_same);
		if same.is_some_and(|row| row.whole && (row.held || !keeps(pack.length))) {
			return Ok(Some(TakenIn::AsBefore));
		}
		if copy.is_none() && keeps(pack.length) {
			// It comes with a sync, unless other packs give what this one gave.
			return Ok(Some(match before {
				Some(row) if row.held => TakenIn::Found(PackRow {
					held: false,
					settled: None,
					changes: BTreeSet::new(),
					..row.clone()
				}),
				Some(row) if row.sealed.is_none() => TakenIn::Unknown,
				_ => TakenIn::AsBefore,
			}));
		}
		let (covered, whole) = self.covered(pack)?;
		if let Some(row) = same
			&& !whole
			&& (covered.iter().map(|version| version.statement))
				.all(|version| row.versions.contains(&version) || row.rest.contains(&version))
		{
			return Ok(Some(TakenIn::AsBefore));
		}
		let versions = match copy {
			Some(sealed) => {
				let read = || {
					let copies = self.copies_of_pack(&pack.content, Some(sealed))?;
					self.open_copy(&pack.content, copies, (false, &mut 0))
				};
				let (Some((one, size)), Some((other, _))) = (read()?, read()?) else {
					return Ok(Some(TakenIn::AsBefore));
				};
				if size > most {
					return Ok(Some(TakenIn::AsBefore));
				}
				match self.come_back(&covered, [one, other], (own, keys), stop)? {
					Some(versions) => versions,
					None => return Ok(None),
				}
			}
			None => BTreeSet::new(),
		};
		let changes = self.without_recipes(&covered, keys, |version| match copy {
			Some(_) => versions.contains(&version),
			None => covered.iter().any(|covered| covered.statement == version),
		})?;
		let rest = (covered.iter().map(|version| version.statement))
			.filter(|version| !versions.contains(version))
			.collect();
		Ok(Some(TakenIn::Found(PackRow {
			statement: pack.statement,
			sealed: copy,
			held: copy.is_some(),
			whole,
			settled: None,
			versions,
			rest,
			changes,
		})))
	}

	/// The versions, of these, that come back from a pack that both readers read: `None` if it
	/// was stopped.
	fn come_back(
		&self,
		covered: &[Version],
		[mut reader, compared]: [BlobReader<HeldBlob>; 2],
		(own, keys): (KeyId, &SpaceKeys),
		stop: &dyn Fn() -> bool,
	) -> Result<Option<BTreeSet<StatementId>>, StoreError> {
		let mut came_back = BTreeSet::new();
		let Ok(Some(pack)) = Pack::read(&mut reader) else {
			return Ok(Some(came_back));
		};
		let mut comparing = pack.comparing(compared, (MOST_HASHED, stop));
		// Which contents the pack gives, as they were hashed.
		let mut hashed: BTreeMap<Hash, bool> = BTreeMap::new();
		let mut left = MOST_HASHED;
		for version in covered {
			let there = pack.length_of(&version.content);
			let is_right = |there: u64| version.length.is_none_or(|length| length == there);
			if !there.is_some_and(is_right) {
				continue;
			}
			let mut hash = |content: &Hash| -> Option<bool> {
				if let Some(&is_given) = hashed.get(content) {
					return Some(is_given);
				}
				let length = pack.length_of(content).unwrap_or(u64::MAX);
				if length > left {
					return Some(false);
				}
				left -= length;
				let is_given = match pack.reader(content, &mut reader) {
					Ok(Some(whole)) => reads_whole(whole, stop)?,
					_ => false,
				};
				hashed.insert(*content, is_given);
				Some(is_given)
			};
			// One that this replica made a recipe of is compared with that, piece by piece, as it
			// read the version back by it then. Another device's recipe may give anything.
			let recipe = if self.holds_ordinary_blob(&version.content)?
				|| self.log.author_of(version.statement)? != Some(own)
			{
				None
			} else {
				self.recipe_for(version, keys)?
			};
			if let Some(recipe) = recipe {
				let mut named = true;
				for content in recipe.contents() {
					match hash(content) {
						Some(is_given) => named &= is_given,
						None => return Ok(None),
					}
				}
				if named && matches!(comparing.gives(&version.content, &recipe), Ok(Some(true))) {
					came_back.insert(version.statement);
					continue;
				}
				if stop() {
					return Ok(None);
				}
			}
			match hash(&version.content) {
				Some(true) => {
					came_back.insert(version.statement);
				}
				Some(false) => {}
				None => return Ok(None),
			}
		}
		Ok(Some(came_back))
	}

	/// Deletes the recipes that packs which the replica holds make spare, but those that
	/// something needs by now. Returns how many went. It also notes the files that none was spare
	/// of, so that it leaves them out from then on, and [`Packs::spare`] too once no blob is.
	///
	/// # Errors
	///
	/// Returns an error if the files cannot be read or written.
	pub fn drop_spare_recipes(&mut self, keys: &SpaceKeys) -> Result<usize, StoreError> {
		let (mut recipes, mut settled_packs) = (BTreeSet::new(), Vec::new());
		let reloads = self.reloads;
		let packs = self.packs(keys);
		for (file, of_file) in packs.unsettled(Settled::Recipes)? {
			let spare = packs.spare_in(file)?;
			if spare.recipes.is_empty() {
				let settled = if spare.blobs.is_empty() {
					Settled::Whole
				} else {
					Settled::Recipes
				};
				settled_packs.extend(of_file.into_iter().map(|pack| (pack, settled)));
			}
			recipes.extend(spare.recipes);
		}
		drop(packs);
		if recipes.is_empty() && settled_packs.is_empty() {
			return Ok(0);
		}
		self.commit_pending();
		self.apart(keys, |stored| {
			let packs = stored.packs(keys);
			let mut spare_recipes = Vec::new();
			for change in &recipes {
				if packs.is_recipe_spare(*change.hash())? {
					spare_recipes.push(*change);
				}
			}
			let dropped = spare_recipes.len();
			// What another program wrote since, such as a purge, may have made more spare.
			if stored.reloads != reloads {
				settled_packs.clear();
			}
			let writes = Writes {
				spare_recipes,
				settled_packs,
				..Writes::default()
			};
			stored.save(&writes, false, keys)?;
			Ok(dropped)
		})
	}

	/// Deletes the replica's copies of these sealed blobs, but those that something needs by
	/// now, those whose keys disagree on what they hold, and those that another space of the
	/// replica keeps a key for: as the replica reads what they held from packs. The caller found
	/// each to hold what its key says ([`StoredLog::check_opened_blob`]). Returns those that went.
	///
	/// # Errors
	///
	/// Returns an error if the files cannot be read or written.
	pub fn remove_spare_blobs(
		&mut self,
		keys: &SpaceKeys,
		sealed: &[Hash],
	) -> Result<Vec<Hash>, StoreError> {
		if sealed.is_empty() {
			return Ok(Vec::new());
		}
		self.commit_pending();
		// Under the log's write lock, so that no change states one of them meanwhile.
		self.apart(keys, |stored| {
			let mut going = Vec::new();
			let packs = stored.packs(keys);
			for sealed in sealed {
				if let SaidOfBlob::One(key) = stored.log.said_of_blob(sealed, keys)?
					&& !key.is_secret()
					&& packs.is_spare(&key.content)?
				{
					going.push(*sealed);
				}
			}
			let gone = stored.blobs.remove(&going)?;
			// What came back from a pack is known still, so that nobody asks for it again.
			let mut rows = stored.file().pack_rows()?;
			rows.retain(|row| row.held && row.sealed.is_some_and(|sealed| gone.contains(&sealed)));
			for row in &mut rows {
				(row.held, row.settled) = (false, None);
				row.changes.clear();
			}
			let writes = Writes {
				packs: rows,
				unheld: gone.clone(),
				..Writes::default()
			};
			stored.save(&writes, false, keys)?;
			Ok(gone)
		})
	}

	/// The entities with more than `least` versions, with how many they have: files, and what
	/// records where plain copies of them are.
	///
	/// # Errors
	///
	/// Returns an error if the state file cannot be read.
	pub fn with_versions(&self, least: usize) -> Result<Vec<(EntityId, Counts)>, StoreError> {
		let packs: BTreeMap<EntityId, usize> = (self
			.postings()
			.with_more_than(0, Listed::Packs)?
			.into_iter())
		.collect();
		let files = self.postings().with_more_than(least, Listed::Versions)?;
		Ok((files.into_iter())
			.map(|(file, versions)| {
				let packs = packs.get(&file).copied().unwrap_or(0);
				(file, Counts { versions, packs })
			})
			.collect())
	}

	/// What the old versions of a file take that no pack covers. It reads all of its versions.
	/// `None` for an entity that only records where a plain copy of a file is, or was found.
	///
	/// # Errors
	///
	/// Returns an error if the files cannot be read.
	pub fn loose_versions(
		&self,
		file: EntityId,
		keys: &SpaceKeys,
	) -> Result<Option<Loose>, StoreError> {
		if self.is_of_a_copy(file)? {
			return Ok(None);
		}
		let versions = self.versions_of(file)?;
		let kept = self.kept_for_current(&versions, keys)?;
		let covered = self.covered_by_any(file)?;
		let mut loose = Loose {
			file,
			last: None,
			versions: 0,
			blobs: 0,
			sealed: 0,
			length: 0,
			newest: 0,
			is_all: true,
		};
		let mut last_size = 0;
		let mut seen = BTreeSet::new();
		for version in &versions {
			if version.is_current
				|| kept.contains(&version.content)
				|| covered.contains(&version.statement)
				|| !seen.insert(version.content)
			{
				continue;
			}
			loose.versions += 1;
			if let Some((sealed, size)) = self.sealed_size(&version.content)? {
				(loose.last, last_size) = (Some(sealed), size);
				loose.blobs += 1;
				loose.sealed += size;
				loose.length += version.length.unwrap_or(size);
			} else if self.file().recipe_len(version.number)?.is_none() {
				loose.is_all = false;
			}
		}
		for content in &kept {
			loose.newest += (self.sealed_size(content)?).map_or(0, |(_, size)| size);
		}
		if loose.newest == 0 {
			loose.newest = last_size;
		}
		Ok(Some(loose))
	}

	/// Whether an entity only records where a plain copy of a file is, or was found.
	pub(super) fn is_of_a_copy(&self, entity: EntityId) -> Result<bool, StoreError> {
		let types = self.log.state().types(entity)?;
		Ok(types.contains(&CHECKOUT) || types.contains(&ORIGIN))
	}

	/// The replica's sealed copy of a content, with how many bytes it takes: `None` if it holds
	/// none.
	fn sealed_size(&self, content: &Hash) -> Result<Option<(Hash, u64)>, StoreError> {
		let Some((sealed, _)) = self.sources(content)?.into_iter().next() else {
			return Ok(None);
		};
		match self.blobs.open(&sealed).and_then(|blob| blob.size()) {
			Ok(size) => Ok(Some((sealed, size))),
			Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
			Err(error) => Err(error.into()),
		}
	}

	/// The contents of the current versions of these, and those that they are read from.
	fn kept_for_current(
		&self,
		versions: &[Version],
		keys: &SpaceKeys,
	) -> Result<BTreeSet<Hash>, StoreError> {
		let mut kept = BTreeSet::new();
		for version in versions.iter().filter(|version| version.is_current) {
			kept.insert(version.content);
			if !self.holds_ordinary_blob(&version.content)?
				&& let Some(recipe) = self.recipe_with(version.change, keys)?
			{
				kept.extend(recipe.contents().iter().copied());
			}
		}
		Ok(kept)
	}

	/// Seals a pack of old versions of a file, and states it: those that this replica can read
	/// and no other pack covers, but for the current versions, and what they are read from with
	/// all that is built on that. Sealed, the pack is to take at most one `shrinks_by`th of what
	/// it replaces takes, the sealed blobs and the recipes of the others, or may take any room
	/// if that is 0. None is made if there are fewer than two versions, if `stop`
	/// stopped it, or if not all of them come back from the pack, which would be an error of this
	/// program.
	///
	/// # Errors
	///
	/// Returns an error if a blob cannot be read, or the pack cannot be written.
	pub fn pack_versions(
		&mut self,
		by: By<'_>,
		(file, shrinks_by): (EntityId, u64),
		clock: (u64, &dyn Fn() -> bool),
		rng: &mut impl CryptoRng,
	) -> Result<Packed, StoreError> {
		let which = Which {
			file,
			shrinks_by,
			these: None,
			not: None,
		};
		Ok(match self.pack(by, which, clock, rng)? {
			Ok((made, _)) => Packed::Made(made),
			Err(why) => why,
		})
	}

	/// Seals a pack of these versions of a file, and states it: what was made, with the hash of
	/// the pack's content, or why none was.
	pub(super) fn pack(
		&mut self,
		(author, keys): By<'_>,
		which: Which<'_>,
		(wall_millis, stop): (u64, &dyn Fn() -> bool),
		rng: &mut impl CryptoRng,
	) -> Result<Result<(Made, Hash), Packed>, StoreError> {
		self.check_usable()?;
		self.check_not_in_batch()?;
		let file = which.file;
		let by = (author.id(), keys);
		let sealed = match self.seal_pack(which, by, (wall_millis, stop), rng) {
			Ok(Ok(sealed)) => sealed,
			Ok(Err(why)) => return Ok(Err(why)),
			Err(_) if stop() => return Ok(Err(Packed::Not)),
			Err(error) => return Err(error),
		};
		let SealedPack {
			text,
			written,
			length,
			size,
			replaces,
			versions,
		} = sealed;
		let changes: LogChanges<'_> = LogChanges::of(&self.log);
		let mut names = BTreeSet::new();
		for version in &versions {
			let made_by = stated_by(self.log.state(), &changes, version.statement)?;
			names.extend(made_by.first().copied());
		}
		let pack = text.content();
		let value = Value::content_of(pack, length);
		let statement = Statement::new(StatementId::random(rng), file, PACK, value)
			.with_qualifiers(Qualifiers::new().with(HOLDS, holding(names)));
		let blob = self.keep_text(text, written, keys)?;
		let with = With {
			recipe: None,
			text: Some(&blob),
			needs: (versions.iter())
				.map(|version| (version.statement, version.content))
				.collect(),
		};
		let operations = vec![Operation::assert(statement)];
		let committed = self.commit_version(author, keys, (operations, with), wall_millis, rng);
		self.settle_text(&blob);
		let made = Made {
			change: committed?.id(),
			versions: versions.len(),
			length,
			sealed: size,
			replaces,
		};
		Ok(Ok((made, pack)))
	}

	/// Seals a pack of old versions of a file, once all come back from it, or says why not.
	fn seal_pack(
		&self,
		which: Which<'_>,
		(own, keys): (KeyId, &SpaceKeys),
		(wall_millis, stop): (u64, &dyn Fn() -> bool),
		rng: &mut impl CryptoRng,
	) -> Result<Result<SealedPack, Packed>, StoreError> {
		let PutTogether {
			packing,
			versions,
			replaces,
		} = self.packing(which, keys, stop)?;
		if versions.len() < 2 {
			return Ok(Err(Packed::Not));
		}
		let packed = packing.finish();
		let length = packed.len();
		let open = Rc::default();
		let mut sources = Vec::with_capacity(packed.sources().len());
		for content in packed.sources() {
			let Some(reader) = self.open_source(content, keys)? else {
				return Err(StoreError::MissingBlob);
			};
			sources.push(Opened {
				stored: self,
				keys,
				content: *content,
				length: reader.len(),
				position: 0,
				open: Rc::clone(&open),
			});
		}
		let key = Key::generate(rng);
		let mut output = self.blobs.writing();
		let reader = Until {
			reader: packed.reader(sources)?,
			stop,
		};
		let sealed = seal_compressed_blob(&key, BlobBlocks::Packs, reader, &mut output, rng)?;
		let written = output.end()?;
		// Only as it is sealed: the lists of pieces are much longer than the text in a pack of
		// many versions, and shrink to little, as each is nearly the one before.
		let size = written.size()?;
		if size.saturating_mul(which.shrinks_by) > replaces {
			return Ok(Err(Packed::TooLittle));
		}
		if which.not.is_some_and(|not| not.contains(&sealed.content)) {
			return Ok(Err(Packed::Not));
		}
		let read = || -> io::Result<BlobReader<HeldBlob>> {
			BlobReader::new(&key, sealed.content, written.open()?)
		};
		let come_back = self.come_back(&versions, [read()?, read()?], (own, keys), stop)?;
		if come_back.is_none_or(|back| back.len() != versions.len()) {
			return Ok(Err(Packed::Not));
		}
		let text = Text::of_pack((sealed.content, sealed.sealed), key, wall_millis);
		Ok(Ok(SealedPack {
			text,
			written,
			length,
			size,
			replaces,
			versions,
		}))
	}

	/// Puts together a pack of a file's old versions. It gives up once it looked at four contents
	/// that are sealed whole, if what they have in common is far too little.
	fn packing(
		&self,
		which: Which<'_>,
		keys: &SpaceKeys,
		stop: &dyn Fn() -> bool,
	) -> Result<PutTogether, StoreError> {
		let Which {
			file,
			shrinks_by,
			these,
			..
		} = which;
		let versions = self.versions_of(file)?;
		let (mut kept, mut covered) = (BTreeSet::new(), BTreeSet::new());
		if these.is_none() {
			kept = self.kept_for_current(&versions, keys)?;
			covered = self.covered_by_any(file)?;
		}
		let mut packing = Packing::default();
		let mut held = Vec::new();
		// What it replaces, sealed; and of that, the whole versions and new texts as they are.
		let (mut replaces, mut whole, mut length_before) = (0_u64, 0, 0_u64);
		// The content that was added last, with which one that is sealed whole is compared.
		let mut last: Option<Hash> = None;
		// A recipe may give a content of any length from a little, and so may a compressed blob.
		// Whoever reads the pack back hashes each version, however it got in.
		let mut left = MOST_HASHED;
		for version in versions {
			if version.is_current
				|| kept.contains(&version.content)
				|| covered.contains(&version.statement)
				|| these.is_some_and(|these| !these.contains(&version.statement))
			{
				continue;
			}
			// A recipe may name the new text of a version that is left out.
			let recipe = if these.is_some() || self.holds_ordinary_blob(&version.content)? {
				None
			} else {
				self.recipe_for(&version, keys)?
			};
			let mut added = Added::Not;
			if let Some(recipe) = &recipe {
				if recipe.contents().iter().any(|named| kept.contains(named)) {
					continue;
				}
				match room_for(&mut left, recipe.length(), None) {
					Room::WithBefore | Room::Alone => {}
					Room::InTheNext => break,
					Room::Never => continue,
				}
				let (length, sealed) =
					self.add_new_texts(&mut packing, recipe, keys, (&mut left, stop))?;
				length_before = length_before.saturating_add(length);
				replaces += sealed;
				added = packing.add_by_recipe(version.content, recipe);
				if added == Added::Held {
					let recipe = self.file().recipe_len(version.number)?;
					replaces = replaces.saturating_add(recipe.unwrap_or(0));
				}
			}
			if added == Added::Not {
				let Some(reader) = self.open_source(&version.content, keys)? else {
					continue;
				};
				let length = reader.len();
				let before = match last {
					Some(content) => {
						(self.open_source(&content, keys)?).map(|reader| (content, reader))
					}
					None => None,
				};
				let before_length = before.as_ref().map(|(_, reader)| reader.len());
				let before = match room_for(&mut left, length, before_length) {
					Room::WithBefore => before,
					Room::Alone => None,
					Room::InTheNext => break,
					Room::Never => continue,
				};
				let before = before.map(|(content, reader)| Base {
					content,
					reader: Until { reader, stop },
				});
				added = packing.add(version.content, Until { reader, stop }, before)?;
				if added == Added::Held {
					length_before = length_before.saturating_add(length);
					replaces += self
						.sealed_size(&version.content)?
						.map_or(0, |(_, size)| size);
					whole += 1;
				}
				let tells_little = packing.text_length() > length_before / 4 * 3;
				if shrinks_by > 1 && whole >= 4 && tells_little {
					break;
				}
			}
			match added {
				Added::Held => {
					last = Some(version.content);
					held.push(version);
				}
				Added::Not => {}
				Added::Full => break,
			}
		}
		Ok(PutTogether {
			packing,
			versions: held,
			replaces,
		})
	}

	/// Adds the new texts that a recipe names, each sealed apart, to a pack as contents of their
	/// own: those that it does not hold yet, and that take no more than `left` bytes together,
	/// which they are taken from. Returns how long they are, and how much they take sealed.
	fn add_new_texts(
		&self,
		packing: &mut Packing,
		recipe: &Recipe,
		keys: &SpaceKeys,
		(left, stop): (&mut u64, &dyn Fn() -> bool),
	) -> Result<(u64, u64), StoreError> {
		let (mut length, mut sealed) = (0_u64, 0);
		for named in recipe.contents() {
			if !packing.holds(named)
				&& !self.text_keys(named)?.is_empty()
				&& let Some(reader) = self.open_source(named, keys)?
				&& let Some(rest) = left.checked_sub(reader.len())
			{
				*left = rest;
				length = length.saturating_add(reader.len());
				sealed += self.sealed_size(named)?.map_or(0, |(_, size)| size);
				packing.add(*named, Until { reader, stop }, None)?;
			}
		}
		Ok((length, sealed))
	}

	/// The contents of the versions of a file that these packs of it cover, by the packs'
	/// contents.
	pub(super) fn versions_packed_in(
		&self,
		file: EntityId,
		packs: &BTreeSet<Hash>,
	) -> Result<BTreeSet<Hash>, StoreError> {
		let changes: LogChanges<'_> = LogChanges::of(&self.log);
		let mut packed = BTreeSet::new();
		for pack in packs_of(self.log.state(), &changes, file)? {
			if packs.contains(&pack.content) {
				let (versions, _) = self.covered(&pack)?;
				packed.extend(versions.iter().map(|version| version.content));
			}
		}
		Ok(packed)
	}

	/// The packs that a purge of these versions of files is to take too, as each covers one of
	/// them: their statements, with the packs' contents.
	///
	/// # Errors
	///
	/// Returns an error if the files cannot be read.
	pub fn packs_covering(
		&self,
		versions: &[StatementId],
	) -> Result<Vec<(StatementId, Hash)>, StoreError> {
		let changes: LogChanges<'_> = LogChanges::of(&self.log);
		let mut files: BTreeMap<EntityId, Vec<StatementId>> = BTreeMap::new();
		for version in versions {
			if let Some(stated) = self.postings().get(*version)?
				&& stated.statement.field == CONTENT
			{
				let of_file = files.entry(stated.statement.entity).or_default();
				of_file.push(*version);
			}
		}
		let mut covering = Vec::new();
		for (file, versions) in files {
			for pack in packs_of(self.log.state(), &changes, file)? {
				for version in &versions {
					if (pack.covers(*version, self.log.state(), &changes)?).is_some() {
						covering.push((pack.statement, pack.content));
						break;
					}
				}
			}
		}
		Ok(covering)
	}

	/// The versions of a file that its packs cover.
	fn covered_by_any(&self, file: EntityId) -> Result<BTreeSet<StatementId>, StoreError> {
		let changes: LogChanges<'_> = LogChanges::of(&self.log);
		let mut covered = BTreeSet::new();
		for pack in packs_of(self.log.state(), &changes, file)? {
			let found = self.file().pack_row(pack.statement)?;
			if let Some(row) = found.filter(|row| row.whole) {
				covered.extend(row.versions.into_iter().chain(row.rest));
			} else {
				let (versions, _) = self.covered(&pack)?;
				covered.extend(versions.iter().map(|version| version.statement));
			}
		}
		Ok(covered)
	}
}

/// A pack that is put together, and not sealed yet.
struct PutTogether {
	packing: Packing,
	/// What it holds.
	versions: Vec<Version>,
	/// How many bytes the sealed blobs of whole versions and of new text take that it replaces,
	/// and the recipes.
	replaces: u64,
}

/// A pack that was sealed, and that no change states yet.
struct SealedPack {
	/// Its key.
	text: Text,
	/// Where it is.
	written: Written,
	/// How long its content is.
	length: u64,
	/// How many bytes it takes, sealed.
	size: u64,
	/// How many bytes what it replaces takes.
	replaces: u64,
	/// What it holds.
	versions: Vec<Version>,
}

/// Which sealed copy of a pack the replica reads versions from.
enum PackCopy {
	/// This one, which is the pack.
	Is(Hash),
	/// None that it holds is the pack.
	None,
	/// It is not told yet: some are left for another time.
	Later,
	/// It was stopped.
	Stopped,
}

/// What became of what the replica knows of a pack.
enum TakenIn {
	/// It knows no more than before.
	AsBefore,
	/// It knows nothing of it, until it holds it.
	Unknown,
	/// It found this.
	Found(PackRow),
}

#[cfg(test)]
mod tests {
	use std::io::{self, Cursor, Read, Seek, SeekFrom};

	use super::{MOST_HASHED, Room, proves, room_for};

	/// A content that nobody is to read.
	struct Unread;

	impl Read for Unread {
		fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
			panic!("it was read");
		}
	}

	impl Seek for Unread {
		fn seek(&mut self, _: SeekFrom) -> io::Result<u64> {
			Ok(0)
		}
	}

	#[test]
	fn a_content_longer_than_what_is_left_is_not_read() {
		let mut left = 10;
		assert_eq!(proves(&mut Unread, 11, &mut left), None);
		assert_eq!(proves(&mut Unread, u64::MAX, &mut left), None);
		let mut content = Cursor::new(vec![7; 6]);
		assert_eq!(proves(&mut content, 6, &mut left), Some(true));
		assert_eq!((content.position(), left), (0, 4));
		assert_eq!(proves(&mut content, 6, &mut left), None);
	}

	#[test]
	fn a_pack_reads_only_so_much_with_the_versions_that_it_compares_with() {
		let mut left = MOST_HASHED;
		assert_eq!(room_for(&mut left, 10, None), Room::WithBefore);
		assert_eq!(room_for(&mut left, 20, Some(10)), Room::WithBefore);
		assert_eq!(left, MOST_HASHED - 40);
		// A recipe may state a version of any length.
		for before in [MOST_HASHED, u64::MAX] {
			assert_eq!(room_for(&mut left, 5, Some(before)), Room::Alone);
		}
		assert_eq!(left, MOST_HASHED - 50);
		assert_eq!(
			room_for(&mut left, 5, Some(MOST_HASHED - 50)),
			Room::InTheNext
		);
		assert_eq!(room_for(&mut left, MOST_HASHED, None), Room::InTheNext);
		assert_eq!(room_for(&mut left, MOST_HASHED + 1, None), Room::Never);
		assert_eq!(left, MOST_HASHED - 50);
	}
}
