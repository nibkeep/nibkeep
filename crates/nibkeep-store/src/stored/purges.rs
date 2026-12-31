//! What a purge takes of what versions of files are read from (`docs/spec/files.md`,
//! section 7): which versions that stay would lose their source, so that a replica gives them
//! another first, whether it makes the purge or takes it in.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};

use nibkeep_base::{ChangeId, EntityId, Hash, StatementId};
use nibkeep_crypto::rand_core::CryptoRng;
use nibkeep_files::{Changes as _, PackOf, Start, packs_of, start_of};
use nibkeep_log::{History as _, KeyOf, Parcel, Payload, SaidOfBlob, SpaceKeys};
use nibkeep_model::storage::Statements as _;
use nibkeep_model::{FieldName, Operation};
use nibkeep_std::{CONTENT, PACK};
use nibkeep_versions::{Pack, Recipe};

use super::StoredLog;
use super::packs::{By, Which, proves};
use super::versions::MOST_PROVEN;
use crate::StoreError;
use crate::file::Writes;
use crate::gone::{LogChanges, said_by};
use crate::state_file::Listed;

/// What goes with purges, of what versions of files are read from ([`StoredLog::going`],
/// [`StoredLog::going_with`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Going {
	/// The statements that go.
	statements: BTreeSet<StatementId>,
	/// The changes that lose their payloads, and their recipes with them.
	changes: BTreeSet<ChangeId>,
	/// The contents that are purged: no ordinary copy of one stays.
	contents: BTreeSet<Hash>,
	/// The sealed blobs that go, new texts and packs among them.
	sealed: BTreeSet<Hash>,
}

impl Going {
	/// What this and another take together.
	#[must_use]
	pub fn and(mut self, other: Self) -> Self {
		self.statements.extend(other.statements);
		self.changes.extend(other.changes);
		self.contents.extend(other.contents);
		self.sealed.extend(other.sealed);
		self
	}

	/// Whether it takes a sealed blob.
	pub(super) fn takes(&self, sealed: &Hash) -> bool {
		self.sealed.contains(sealed)
	}

	/// Whether it takes the payload of a change.
	pub(super) fn takes_change(&self, change: ChangeId) -> bool {
		self.changes.contains(&change)
	}

	/// Whether it takes a statement.
	pub(super) fn takes_statement(&self, statement: StatementId) -> bool {
		self.statements.contains(&statement)
	}
}

/// The contents of versions that stay when a purge takes something that they are read from
/// ([`StoredLog::left_by`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Left {
	/// Those that nothing would give any more.
	pub without: BTreeSet<Hash>,
	/// Those that only a sealed copy of their own would give, which the replica holds: that it
	/// holds the content, only the word of its key says.
	pub by_key: BTreeSet<Hash>,
	/// Those that only something would give which the replica does not hold, or, of a pack, did
	/// not read back.
	pub to_come: BTreeSet<Hash>,
}

impl Left {
	/// Whether no version loses anything that matters.
	#[must_use]
	pub fn is_empty(&self) -> bool {
		self.without.is_empty() && self.by_key.is_empty() && self.to_come.is_empty()
	}
}

/// A pack that holds what a purge took ([`StoredLog::stale_packs`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StalePack {
	/// A file that refers to it.
	pub file: EntityId,
	/// The hash of its content.
	pub content: Hash,
	/// The sealed copy that the replica holds, the smallest hash of them.
	pub sealed: Option<Hash>,
	/// The statements that refer to it as a pack.
	pub statements: Vec<StatementId>,
	/// Whether no other statement holds its content.
	pub only_packs: bool,
}

/// Changes, each with the contents that its recipe names of those that a purge takes.
pub(super) type Naming = BTreeMap<ChangeId, Vec<Hash>>;

/// What is left of what a content is read from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Source {
	/// The replica holds it.
	Here,
	/// The replica holds a sealed copy that a key says to be of this content.
	ByKey,
	/// It is not here, or was not read back yet.
	ToCome,
	/// There is none.
	None,
}

impl StoredLog {
	/// What a purge of these statements and, of the ordinary kind, of `contents` takes away, as
	/// this replica would make it.
	///
	/// # Errors
	///
	/// Returns the errors of [`Log::changes_to_purge`].
	///
	/// [`Log::changes_to_purge`]: nibkeep_log::Log::changes_to_purge
	pub fn going(
		&self,
		statements: &[StatementId],
		contents: &BTreeSet<Hash>,
		keys: &SpaceKeys,
	) -> Result<Going, StoreError> {
		let log = self.log();
		Ok(Going {
			statements: statements.iter().copied().collect(),
			changes: log.changes_to_purge(statements.iter().copied(), keys)?,
			contents: contents.clone(),
			sealed: log.sealed_of(contents, false, keys)?,
		})
	}

	/// What the purges take away that count once the log takes this change in: `None` if there
	/// are none, as mostly.
	///
	/// # Errors
	///
	/// Returns an error if the files cannot be read.
	pub fn going_with(
		&self,
		parcel: &Parcel,
		keys: &SpaceKeys,
	) -> Result<Option<Going>, StoreError> {
		let purges = self.log().purges_with(parcel, keys)?;
		if purges.is_empty() {
			return Ok(None);
		}
		self.going_by(&purges, keys).map(Some)
	}

	/// What these purges take away, once they count.
	///
	/// # Errors
	///
	/// Returns an error if the files cannot be read.
	pub fn going_by(&self, purges: &[Parcel], keys: &SpaceKeys) -> Result<Going, StoreError> {
		let log = self.log();
		let (changes, statements) = log.purged_by_these(purges, keys)?;
		let sealed: BTreeSet<Hash> = (purges.iter())
			.flat_map(|purge| purge.change.purges().blobs.iter().copied())
			.collect();
		let mut going = Going {
			statements,
			changes,
			contents: BTreeSet::new(),
			sealed,
		};
		for sealed in &going.sealed {
			// A key that another contradicts tells nothing: a content that it alone names would
			// lose what it is read from.
			let key = match log.said_of_blob(sealed, keys)? {
				SaidOfBlob::One(key) if key.of == KeyOf::Content => key,
				_ => continue,
			};
			let copies = self.ordinary_copies(&key.content)?;
			if copies.iter().all(|copy| going.sealed.contains(copy)) {
				going.contents.insert(key.content);
			}
		}
		Ok(going)
	}

	/// The sealed copies of a content with ordinary keys, held or not.
	fn ordinary_copies(&self, content: &Hash) -> Result<Vec<Hash>, StoreError> {
		Ok((self.ordinary_keys(content)?.into_iter())
			.map(|(sealed, _)| sealed)
			.collect())
	}

	/// The sealed copies that a recipe may read a content from, held or not: those with
	/// ordinary keys, and new text sealed apart.
	pub(super) fn copies_for_recipes(&self, content: &Hash) -> Result<Vec<Hash>, StoreError> {
		let mut copies = self.ordinary_copies(content)?;
		copies.extend((self.text_keys(content)?.into_iter()).map(|(sealed, _)| sealed));
		Ok(copies)
	}

	/// What stays of the versions of files whose sources a purge takes: those stated beside
	/// something that is purged, whose recipe goes with their change; those whose recipe names
	/// a purged content, or new text made for one; and those of a pack that is purged.
	///
	/// # Errors
	///
	/// Returns an error if the files cannot be read.
	pub fn left_by(&self, going: &Going, keys: &SpaceKeys) -> Result<Left, StoreError> {
		let files = self.files_touched_by(going)?;
		let mut candidates = BTreeSet::new();
		for change in &going.changes {
			if self.recipe_with(*change.hash(), keys)?.is_some() {
				let payload = said_by(&self.log, *change, keys)?;
				let operations = payload.iter().flat_map(Payload::all_operations);
				candidates.extend(operations.filter_map(|operation| match operation {
					Operation::Assert { statement, .. } => statement.value.as_content(),
					_ => None,
				}));
			}
		}
		// The blob of one that a purged pack holds, and its recipe, are gone from other replicas,
		// or go, so a blob that this replica holds none of may be gone from all.
		let mut packed = BTreeSet::new();
		for (file, field) in &files {
			for id in self.postings().of_field(*file, field)? {
				let stated = self.postings().get(id)?;
				candidates.extend(stated.and_then(|stated| stated.statement.value.as_content()));
			}
			let packs = self.packs_gone_of(*file, going)?;
			if !packs.is_empty() {
				packed.extend(self.versions_packed_in(*file, &packs)?);
			}
		}
		candidates.extend(packed.iter().copied());
		let waiting: BTreeSet<Hash> = self.log.contents_waiting(&PACK, keys);
		let mut left = Left::default();
		// What it may still read, to find what gives a content.
		let mut reads = MOST_PROVEN;
		for content in candidates {
			// One of which a sealed copy of its own goes is purged itself: what else states it
			// has the copies that the purge does not name.
			let mut is_purged = going.contents.contains(&content);
			for sealed in self.ordinary_copies(&content)? {
				is_purged |= going.sealed.contains(&sealed)
					&& self.is_said_to_hold(&sealed, &content, keys)?;
			}
			if is_purged || !self.is_stated_beyond(&content, going)? {
				continue;
			}
			let is_packed = packed.contains(&content);
			let source = match self.source_left(&content, (going, is_packed), keys, &mut reads)? {
				Some(Source::ToCome | Source::None)
					if self.is_in_waiting(&content, &waiting, going, &mut reads)? =>
				{
					None
				}
				source => source,
			};
			match source {
				None | Some(Source::Here) => {}
				Some(Source::ByKey) => {
					left.by_key.insert(content);
				}
				Some(Source::ToCome) => {
					left.to_come.insert(content);
				}
				Some(Source::None) => {
					left.without.insert(content);
				}
			}
		}
		Ok(left)
	}

	/// Whether the recipe of a change that states a content names only versions of the same file
	/// once a purge took what it takes ([`StoredLog::names_only_versions`]).
	fn names_only_versions_after(
		&self,
		(change, content): (Hash, &Hash),
		recipe: &Recipe,
		going: &Going,
	) -> Result<bool, StoreError> {
		for stated in self.postings().holding(content)? {
			let file = (stated.statement.entity, &stated.statement.field);
			if stated.change == Some(change)
				&& self.names_only_versions(recipe, file, Some(going))?
			{
				return Ok(true);
			}
		}
		Ok(false)
	}

	/// The files, each with the field that holds its content, some of whose versions, new
	/// texts or packs a purge takes.
	fn files_touched_by(
		&self,
		going: &Going,
	) -> Result<BTreeSet<(EntityId, FieldName)>, StoreError> {
		let mut contents = going.contents.clone();
		for sealed in &going.sealed {
			let key = (self.log).blob_key_as(sealed, false, &*self.known_keys()?)?;
			contents.extend(key.and_then(|key| key.version()));
		}
		let mut files = BTreeSet::new();
		let mut touch = |entity: EntityId, field: &FieldName| -> Result<(), StoreError> {
			if !nibkeep_std::names_content_only(field) && !self.is_of_a_copy(entity)? {
				// A pack holds what the file states in another field.
				let field = if *field == PACK {
					CONTENT
				} else {
					field.clone()
				};
				files.insert((entity, field));
			}
			Ok(())
		};
		if !contents.is_empty() {
			let aside = self.stated_aside()?;
			for content in &contents {
				for stated in self.postings().holding(content)? {
					touch(stated.statement.entity, &stated.statement.field)?;
				}
				for (_, entity, field) in aside.get(content).into_iter().flatten() {
					touch(*entity, field)?;
				}
			}
		}
		// Those too that lose a version whose content stays, as something else states it.
		for statement in &going.statements {
			if let Some(stated) = self.postings().get(*statement)?
				&& stated.statement.value.as_content().is_some()
			{
				touch(stated.statement.entity, &stated.statement.field)?;
			}
		}
		for change in &going.changes {
			if self.log.is_set_aside(*change)? {
				for (_, entity, field) in self.contents_said_by(*change, &*self.known_keys()?)? {
					touch(entity, &field)?;
				}
			}
		}
		Ok(files)
	}

	/// The contents of the packs of a file that a purge takes, or only their statements.
	fn packs_gone_of(&self, file: EntityId, going: &Going) -> Result<BTreeSet<Hash>, StoreError> {
		let mut gone = BTreeSet::new();
		for id in self.postings().of_field(file, &PACK)? {
			let stated = self.postings().get(id)?;
			if let Some(pack) = stated.and_then(|stated| stated.statement.value.as_content())
				&& (going.contents.contains(&pack) || !self.is_pack_left(id, &pack, going)?)
			{
				gone.insert(pack);
			}
		}
		Ok(gone)
	}

	/// Whether a statement holds a content, other than those that go, and than those that only
	/// name it.
	fn is_stated_beyond(&self, content: &Hash, going: &Going) -> Result<bool, StoreError> {
		for stated in self.postings().holding(content)? {
			let statement = &stated.statement;
			if !going.statements.contains(&statement.id)
				&& !nibkeep_std::names_content_only(&statement.field)
				&& !self.is_of_a_copy(statement.entity)?
			{
				return Ok(true);
			}
		}
		Ok(false)
	}

	/// What a content that stays is read from once a purge took what it takes: `None` if it
	/// takes nothing of that. A recipe counts only once it was read whole, as any device of the
	/// space may state the content beside one that gives something else: one that would take
	/// more than `reads` bytes, which this lowers, does not count.
	fn source_left(
		&self,
		content: &Hash,
		(going, is_packed): (&Going, bool),
		keys: &SpaceKeys,
		reads: &mut u64,
	) -> Result<Option<Source>, StoreError> {
		let (mut loses, mut here, mut known) = (false, false, false);
		let mut to_read = Vec::new();
		let mut is_own_here = false;
		for sealed in self.ordinary_copies(content)? {
			is_own_here |= self.blobs.has(&sealed);
			known |= !is_packed;
		}
		// Nor does a recipe count, for the same reason, so that all of a purged pack goes into
		// one again.
		let recipes = if is_packed {
			Vec::new()
		} else {
			self.stated_recipes(content, None, keys)?
		};
		for (change, recipe) in recipes {
			// What it names must stay, and be here for this replica to read it.
			let mut source = Source::Here;
			if going.changes.contains(&ChangeId::from_hash(change))
				|| !self.names_only_versions_after((change, content), &recipe, going)?
			{
				source = Source::None;
			}
			for named in recipe.contents() {
				let mut copies = self.copies_for_recipes(named)?;
				copies.retain(|sealed| !going.sealed.contains(sealed));
				if copies.iter().any(|sealed| self.blobs.has(sealed)) {
					continue;
				}
				let (mut has_pack, mut gives) = (false, false);
				for pack in self.packs_about(named)? {
					if self.is_pack_left(pack.statement, &pack.content, going)? {
						(has_pack, gives) = (true, gives || pack.gives);
					}
				}
				if copies.is_empty() && !has_pack {
					source = Source::None;
				} else if source == Source::Here && !gives {
					source = Source::ToCome;
				}
			}
			match source {
				Source::Here => to_read.push(recipe),
				Source::ByKey | Source::ToCome => known = true,
				Source::None => loses = true,
			}
		}
		for pack in self.packs_about(content)? {
			if !self.is_pack_left(pack.statement, &pack.content, going)? {
				loses = true;
			} else if pack.gives {
				here = true;
			} else {
				known = true;
			}
		}
		if !loses {
			return Ok(None);
		}
		for recipe in to_read {
			here = here || self.gives_without(recipe, *content, (going, &mut *reads))?;
		}
		Ok(Some(if here {
			Source::Here
		} else if is_own_here {
			Source::ByKey
		} else if known {
			Source::ToCome
		} else {
			Source::None
		}))
	}

	/// Whether a purge leaves a pack: the statement that refers to it, and a sealed copy, unless
	/// the replica knows of none yet.
	pub(super) fn is_pack_left(
		&self,
		statement: StatementId,
		pack: &Hash,
		going: &Going,
	) -> Result<bool, StoreError> {
		if going.statements.contains(&statement) {
			return Ok(false);
		}
		let copies = self.ordinary_copies(pack)?;
		Ok(copies.is_empty() || !copies.iter().all(|sealed| going.sealed.contains(sealed)))
	}

	/// Whether a content comes back from one of the packs `waiting` that the replica holds: those
	/// that changes state which wait for the purge. It reads no more than `reads` bytes, which it
	/// lowers.
	fn is_in_waiting(
		&self,
		content: &Hash,
		waiting: &BTreeSet<Hash>,
		going: &Going,
		reads: &mut u64,
	) -> Result<bool, StoreError> {
		for pack in waiting {
			let is_here = |sealed: &Hash| !going.sealed.contains(sealed) && self.blobs.has(sealed);
			if self.ordinary_copies(pack)?.iter().any(is_here)
				&& let Some(mut reader) = self.open_packed((pack, None), (content, None), reads)?
			{
				let length = reader.len();
				if proves(&mut reader, length, reads) == Some(true) {
					return Ok(true);
				}
			}
		}
		Ok(false)
	}

	/// Of the contents that lose their source by a purge, those that only old versions of files
	/// have, by the file: they may go into a pack of it together. The others are current, or
	/// something else states them.
	///
	/// # Errors
	///
	/// Returns an error if the files cannot be read.
	pub fn old_versions(
		&self,
		contents: &BTreeSet<Hash>,
		going: &Going,
	) -> Result<BTreeMap<EntityId, BTreeMap<StatementId, Hash>>, StoreError> {
		let mut old: BTreeMap<EntityId, BTreeMap<StatementId, Hash>> = BTreeMap::new();
		let mut current: BTreeMap<EntityId, BTreeSet<StatementId>> = BTreeMap::new();
		'contents: for content in contents {
			let mut first = None;
			for stated in self.postings().holding(content)? {
				let statement = &stated.statement;
				if going.statements.contains(&statement.id)
					|| nibkeep_std::names_content_only(&statement.field)
					|| self.is_of_a_copy(statement.entity)?
				{
					continue;
				}
				let of_file = match current.entry(statement.entity) {
					Entry::Occupied(known) => known.into_mut(),
					Entry::Vacant(unknown) => {
						let postings = self.postings();
						let now = postings.current_of_field(statement.entity, &CONTENT)?;
						unknown.insert(now.iter().map(|recorded| recorded.statement.id).collect())
					}
				};
				if statement.field != CONTENT || of_file.contains(&statement.id) {
					continue 'contents;
				}
				first = first.or(Some((statement.entity, statement.id)));
			}
			if let Some((file, statement)) = first {
				old.entry(file).or_default().insert(statement, *content);
			}
		}
		Ok(old)
	}

	/// Seals a pack of these old versions of a file, whatever it takes, and states it: as
	/// [`StoredLog::pack_versions`] does, but of those that other packs cover too. It takes
	/// nothing in that only other versions hold. If it would be a pack that the purge takes, as
	/// where only that goes, it leaves a version out, as a purge takes a content for good.
	/// Returns the contents that the pack gives: none if none was made, and not all if they are
	/// too many for one.
	///
	/// # Errors
	///
	/// As [`StoredLog::pack_versions`].
	pub fn pack_these(
		&mut self,
		by: By<'_>,
		(file, versions, going): (EntityId, &BTreeSet<StatementId>, &Going),
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<BTreeSet<Hash>, StoreError> {
		let but_one = versions.iter().skip(1).copied().collect();
		for these in [versions, &but_one] {
			let which = Which {
				file,
				shrinks_by: 0,
				these: Some(these),
				not: Some(&going.contents),
			};
			let packed = self.pack(by, which, (wall_millis, &|| false), rng)?;
			if let Ok((_, pack)) = packed {
				return self.versions_packed_in(file, &BTreeSet::from([pack]));
			}
		}
		Ok(BTreeSet::new())
	}

	/// The changes that stay whose recipes name what a purge takes, a content or new text, with
	/// what they name of that: they give nothing any more, and their word of its hash could
	/// confirm a guess of it.
	pub(super) fn recipes_naming(
		&self,
		going: &Going,
		keys: &SpaceKeys,
	) -> Result<Naming, StoreError> {
		let mut naming = Naming::new();
		for (file, field) in self.files_touched_by(going)? {
			for id in self.postings().of_field(file, &field)? {
				let Some(change) = (self.postings().get(id)?).and_then(|stated| stated.change)
				else {
					continue;
				};
				let id = ChangeId::from_hash(change);
				if going.changes.contains(&id) || naming.contains_key(&id) {
					continue;
				}
				let Some(recipe) = self.recipe_with(change, keys)? else {
					continue;
				};
				let mut gone = Vec::new();
				for named in recipe.contents() {
					let copies = self.copies_for_recipes(named)?;
					if going.contents.contains(named)
						|| (!copies.is_empty()
							&& copies.iter().all(|sealed| going.sealed.contains(sealed)))
					{
						gone.push(*named);
					}
				}
				if !gone.is_empty() {
					naming.insert(id, gone);
				}
			}
		}
		Ok(naming)
	}

	/// Of these changes, those whose recipes name what has no key any more, now that the log took
	/// in the purges that were to come.
	pub(super) fn naming_gone(&self, naming: Naming) -> Result<Vec<ChangeId>, StoreError> {
		let mut changes = Vec::new();
		for (change, named) in naming {
			for named in &named {
				if self.copies_for_recipes(named)?.is_empty() {
					changes.push(change);
					break;
				}
			}
		}
		Ok(changes)
	}

	/// The changes whose recipes went for good by a purge, and which are of use again once a
	/// purge counts no more, as when its author was revoked: those that state a content without
	/// a sealed copy of its own, which its pack may no longer give either.
	pub(super) fn recipes_wanted_again(
		&self,
		keys: &SpaceKeys,
	) -> Result<Vec<ChangeId>, StoreError> {
		let mut wanted = Vec::new();
		for change in self.file().gone_recipes()? {
			let stated = self.contents_stated_by(*change.hash(), keys)?;
			for (_, content) in &stated {
				if self.ordinary_copies(content)?.is_empty() {
					wanted.push(change);
					break;
				}
			}
		}
		Ok(wanted)
	}

	/// Lets go for good of the recipes of these changes, and of those that state these contents,
	/// that nothing can come of: each names what a purge took, while the versions have sealed
	/// copies of their own. A recipe that did not come, as another replica let it go so, is
	/// asked of nobody any more. Returns how many changes that settled.
	///
	/// # Errors
	///
	/// Returns an error if the files cannot be read or written.
	pub fn let_go_of_recipes(
		&mut self,
		(changes, contents): (&BTreeSet<ChangeId>, &BTreeSet<Hash>),
		keys: &SpaceKeys,
	) -> Result<usize, StoreError> {
		self.check_usable()?;
		self.check_not_in_batch()?;
		// Only a purge takes what a recipe names.
		if self.log.history().purging()?.is_empty() {
			return Ok(0);
		}
		let mut changes = changes.clone();
		for content in contents {
			for stated in self.postings().holding(content)? {
				changes.extend(stated.change.map(ChangeId::from_hash));
			}
		}
		let mut purged_recipes = Vec::new();
		for change in changes {
			if self.has_dead_recipe(change, keys)? {
				purged_recipes.push(change);
			}
		}
		let settled = purged_recipes.len();
		if settled > 0 {
			self.commit_pending();
			self.save_records(&Writes {
				purged_recipes,
				..Writes::default()
			})?;
		}
		Ok(settled)
	}

	/// Whether nothing can come of a change's recipe, as [`StoredLog::let_go_of_recipes`] says,
	/// and that is not noted yet.
	fn has_dead_recipe(&self, change: ChangeId, keys: &SpaceKeys) -> Result<bool, StoreError> {
		let named = (self.log.change(change)?).and_then(|change| change.recipe());
		let Some(number) = self.file().number_of(change)?.filter(|_| named.is_some()) else {
			return Ok(false);
		};
		if self.file().is_recipe_gone(number)? {
			return Ok(false);
		}
		let stated = self.contents_stated_by(*change.hash(), keys)?;
		if stated.is_empty() {
			return Ok(false);
		}
		for (_, content) in &stated {
			if self.ordinary_copies(content)?.is_empty() {
				return Ok(false);
			}
		}
		let Some(recipe) = self.recipe_with(*change.hash(), keys)? else {
			// One that is here and does not read is not one that did not come.
			return Ok(self.file().recipe_len(number)?.is_none());
		};
		for named in recipe.contents() {
			if self.copies_for_recipes(named)?.is_empty() && self.packs_about(named)?.is_empty() {
				return Ok(true);
			}
		}
		Ok(false)
	}

	/// The packs that hold what a purge took, as whoever made them did not know of it, nor
	/// whoever purged of them: each names a purged change, is stated apart from the purge, and
	/// holds a content that is neither one of a version that it covers nor new text made for one.
	/// Each with its file, the statements that refer to it, and whether only they do. A replica
	/// tells it of the packs that it holds.
	///
	/// # Errors
	///
	/// Returns an error if the files cannot be read.
	pub fn stale_packs(&self) -> Result<Vec<StalePack>, StoreError> {
		let mut purged_by: BTreeMap<Start, Vec<ChangeId>> = BTreeMap::new();
		for purge in self.log.history().purging()? {
			for purged in self
				.log
				.change(purge)?
				.iter()
				.flat_map(|it| it.purges().changes.iter())
			{
				purged_by.entry(start_of(*purged)).or_default().push(purge);
			}
		}
		let mut stale: BTreeMap<Hash, StalePack> = BTreeMap::new();
		if purged_by.is_empty() {
			return Ok(Vec::new());
		}
		let changes: LogChanges<'_> = LogChanges::of(&self.log);
		for (file, _) in self.postings().with_more_than(0, Listed::Packs)? {
			for pack in packs_of(self.log.state(), &changes, file)? {
				let mut is_apart = false;
				for purge in pack
					.holds
					.iter()
					.filter_map(|at| purged_by.get(at))
					.flatten()
				{
					let mut knew = false;
					for stated in &pack.stated_by {
						knew = knew
							|| changes.builds_on(*stated, *purge)?
							|| changes.builds_on(*purge, *stated)?;
					}
					is_apart |= !knew;
				}
				if !is_apart || stale.contains_key(&pack.content) || !self.holds_more(&pack)? {
					continue;
				}
				let (mut statements, mut only_packs) = (Vec::new(), true);
				for stated in self.postings().holding(&pack.content)? {
					if stated.statement.field == PACK {
						statements.push(stated.statement.id);
					} else {
						only_packs = false;
					}
				}
				// The one that comes first in order.
				let sealed =
					(self.held_as(&pack.content, false)?.first()).map(|(sealed, _)| *sealed);
				stale.insert(
					pack.content,
					StalePack {
						file,
						content: pack.content,
						sealed,
						statements,
						only_packs,
					},
				);
			}
		}
		Ok(stale.into_values().collect())
	}

	/// Whether a pack that the replica holds holds a content that is neither one of a version
	/// that it covers nor new text made for one.
	fn holds_more(&self, pack: &PackOf) -> Result<bool, StoreError> {
		let (copies, mut left) = (self.copies_of_pack(&pack.content, None)?, MOST_PROVEN);
		let Some((mut reader, _)) = self.open_copy(&pack.content, copies, (false, &mut left))?
		else {
			return Ok(false);
		};
		let Ok(Some(held)) = Pack::read(&mut reader) else {
			return Ok(false);
		};
		let (covered, _) = self.covered(pack)?;
		let covered: BTreeSet<Hash> = covered.iter().map(|version| version.content).collect();
		for (content, _) in held.contents() {
			let is_known = covered.contains(content)
				|| (self.text_keys(content)?.iter())
					.filter_map(|(_, text)| text.version())
					.any(|version| covered.contains(&version));
			if !is_known {
				return Ok(true);
			}
		}
		Ok(false)
	}
}
