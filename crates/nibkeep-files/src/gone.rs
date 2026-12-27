//! What is gone from a space, kept up as changes arrive: deleted itself or with a folder it
//! is in (`docs/spec/files.md`, section 3), so that a list or a search asks it of a thing as
//! cheaply as whether the thing itself was deleted.
//!
//! What a deletion takes of one file hangs on every folder it is in, so a change to a folder
//! may change it for all that the folder holds. Few folders are ever deleted, so what their
//! deletions take is noted: a change that touches nothing noted is told by itself, without
//! reading the space's folders.

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};

use nibkeep_base::{EntityId, SpaceId};
use nibkeep_model::storage::Statements;
use nibkeep_model::{FieldName, State, Value, fields};
use nibkeep_std::{ATTACHED_TO, FOLDER, PARENT_FOLDER, SIZE};

use crate::contents::{SHAPE, Taken};
use crate::{Changes, Folders, Kind};

/// What is noted of a space: every folder that a deletion takes, its own or that of a folder
/// it is in, and every file, link and repository that the deletion of a folder it is in
/// takes; each with whether it is there all the same, as a folder is while something in it
/// stays.
pub trait Notes {
	/// Why reading failed.
	type Error;

	/// What is noted of an entity, if anything.
	///
	/// # Errors
	///
	/// Returns an error if the notes cannot be read.
	fn noted(&self, entity: EntityId) -> Result<Option<bool>, Self::Error>;

	/// Whether anything is noted.
	///
	/// # Errors
	///
	/// Returns an error if the notes cannot be read.
	fn any(&self) -> Result<bool, Self::Error>;

	/// Every entity noted.
	///
	/// # Errors
	///
	/// Returns an error if the notes cannot be read.
	fn all(&self) -> Result<Vec<EntityId>, Self::Error>;
}

/// What changes touched of what is where, or deleted.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Touched {
	/// The entities one of whose fields that [`concerns`] tells changed.
	pub entities: BTreeSet<EntityId>,
	/// The entities whose merges changed, and those that the merges which came or went are into.
	pub merged: BTreeSet<EntityId>,
}

impl Touched {
	/// Adds what other changes touched.
	pub fn join(&mut self, other: Self) {
		self.entities.extend(other.entities);
		self.merged.extend(other.merged);
	}

	/// Whether nothing was touched.
	#[must_use]
	pub fn is_empty(&self) -> bool {
		self.entities.is_empty() && self.merged.is_empty()
	}
}

/// What changes make of what is gone.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Standing {
	/// Whether each entity looked at is gone.
	pub gone: BTreeMap<EntityId, bool>,
	/// What to note of entities, in place of what was, or that nothing is.
	pub notes: BTreeMap<EntityId, Option<bool>>,
}

impl Standing {
	/// Says of an entity whether it is gone, and what to note of it.
	fn is(&mut self, entity: EntityId, gone: bool, note: Option<bool>) {
		self.gone.insert(entity, gone);
		self.notes.insert(entity, note);
	}
}

/// Whether a field says what something is, where it is, or whether it is deleted, so that a
/// change to it may change what is gone.
#[must_use]
pub fn concerns(field: &FieldName) -> bool {
	[fields::TYPE, fields::DELETED, SIZE, ATTACHED_TO].contains(field) || SHAPE.contains(field)
}

/// What is gone after changes that touched `touched`, or all that is, if everything is to be
/// told anew: `state` holds the changes, and `notes` what was noted before them.
///
/// # Errors
///
/// Returns an error if the state, the log or the notes cannot be read.
pub fn reconsider<S, C, N>(
	(state, space): (&State<S>, SpaceId),
	changes: &C,
	notes: &N,
	touched: Option<&Touched>,
) -> Result<Standing, C::Error>
where
	S: Statements,
	C: Changes,
	C::Error: From<S::Error>,
	N: Notes<Error = C::Error>,
{
	let mut looking = Looking {
		alone: Folders::unread(state, space, changes),
		notes,
		standing: Standing::default(),
	};
	let Some(touched) = touched else {
		let mut deleted = BTreeSet::new();
		for recorded in state.storage().current_in_field(&fields::DELETED)? {
			deleted.insert(looking.alone.canonical(recorded.statement.entity)?);
		}
		return looking.everywhere(&deleted);
	};
	let mut merged = touched.merged.clone();
	for entity in &touched.merged {
		// Of several merges of one entity, only that into the smallest ID counts, so one that came
		// or went may have ended another, or brought it back, whose target no change touched.
		for recorded in (state.storage()).current_of_field(*entity, &fields::MERGED_INTO)? {
			merged.extend(recorded.statement.value.as_reference());
		}
	}
	let mut asked = BTreeSet::new();
	let mut everywhere = false;
	for &entity in touched.entities.iter().chain(&merged) {
		let canonical = looking.alone.canonical(entity)?;
		// What is shown as another has nothing of its own.
		if canonical != entity && notes.noted(entity)?.is_some() {
			looking.standing.notes.insert(entity, None);
		}
		if merged.contains(&entity) {
			let alone = &looking.alone;
			everywhere =
				everywhere || alone.kind(entity)?.is_some() || alone.kind(canonical)?.is_some();
		}
		asked.insert(canonical);
	}
	if everywhere || looking.reaches_folders(&asked)? {
		return looking.everywhere(&asked);
	}
	looking.one_by_one(&asked)
}

/// Tells of single things whether they are gone from a state that nothing is noted of, such as
/// one of the past, and which folder took them. It reads the folders of the space once, and
/// only if one was ever deleted.
pub struct Gone<'a, S, C> {
	alone: Folders<'a, S, C>,
	folders: OnceCell<Option<Folders<'a, S, C>>>,
}

impl<S, C> std::fmt::Debug for Gone<'_, S, C> {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Gone").finish_non_exhaustive()
	}
}

impl<'a, S, C> Gone<'a, S, C>
where
	S: Statements,
	C: Changes,
	C::Error: From<S::Error>,
{
	/// What is gone from `state`, a state of `space`.
	#[must_use]
	pub fn from(state: &'a State<S>, space: SpaceId, changes: &'a C) -> Self {
		Self {
			alone: Folders::unread(state, space, changes),
			folders: OnceCell::new(),
		}
	}

	/// Whether an entity is gone: deleted, itself or with a folder it is in, and nothing newer
	/// of it came since.
	///
	/// # Errors
	///
	/// Returns an error if the state cannot be read.
	pub fn holds(&self, entity: EntityId) -> Result<bool, C::Error> {
		let entity = self.alone.canonical(entity)?;
		let Some(kind) = self.alone.kind(entity)? else {
			return Ok(self.alone.state.is_deleted(entity)?);
		};
		let Some(folders) = self.folders()? else {
			let taken = self.alone.taken(entity, kind, &Taken::new())?;
			return Ok(!taken.is_empty());
		};
		let (taken, _) = folders.deletions_of(entity, kind)?;
		if kind == Kind::Folder {
			return Ok(!folders.is_shown(entity, &taken)?);
		}
		Ok(!taken.is_empty())
	}

	/// The folder that something is in, if the deletion of a folder takes it with that one: it
	/// is back once it is said again to be there.
	///
	/// # Errors
	///
	/// Returns an error if the state cannot be read.
	pub fn went_with(&self, entity: EntityId) -> Result<Option<EntityId>, C::Error> {
		let entity = self.alone.canonical(entity)?;
		let (Some(kind), Some(folders)) = (self.alone.kind(entity)?, self.folders()?) else {
			return Ok(None);
		};
		let (taken, with_folder) = folders.deletions_of(entity, kind)?;
		if taken.is_disjoint(&with_folder) {
			return Ok(None);
		}
		folders.home(entity).map(Some)
	}

	/// The folders of the space, if one was ever deleted.
	fn folders(&self) -> Result<Option<&Folders<'a, S, C>>, C::Error> {
		if let Some(folders) = self.folders.get() {
			return Ok(folders.as_ref());
		}
		let Folders {
			state,
			space,
			changes,
			..
		} = self.alone;
		let storage = state.storage();
		// Of folders merged together, any may hold the deletion, and one may be none by itself.
		let any = !storage.said_of_typed(&FOLDER, &fields::DELETED)?.is_empty()
			|| !storage.current_in_field(&fields::MERGED_INTO)?.is_empty();
		let read = any
			.then(|| Folders::read(state, space, changes))
			.transpose()?;
		Ok(self.folders.get_or_init(|| read).as_ref())
	}
}

/// A look at what changes made of what is gone.
struct Looking<'a, S, C, N> {
	/// The space without its folders read, for what a thing's own statements tell.
	alone: Folders<'a, S, C>,
	notes: &'a N,
	standing: Standing,
}

impl<S, C, N> Looking<'_, S, C, N>
where
	S: Statements,
	C: Changes,
	C::Error: From<S::Error>,
	N: Notes<Error = C::Error>,
{
	/// Whether what changed of these entities may change what deletions of folders take of
	/// others: whether one is a folder that a deletion takes, now or before, or that moved.
	fn reaches_folders(&self, asked: &BTreeSet<EntityId>) -> Result<bool, C::Error> {
		for &entity in asked {
			if self.alone.kind(entity)? != Some(Kind::Folder) {
				continue;
			}
			let homes = self.homes_ever(entity)?;
			if self.notes.noted(entity)?.is_some()
				|| self.is_deleted_itself(entity)?
				|| self.any_noted(&homes)?
				// A folder that moved may change, by when it did, which moves of others made
				// a loop, and so where those are.
				|| (homes.len() > 1 && self.notes.any()?)
			{
				return Ok(true);
			}
		}
		Ok(false)
	}

	/// Looks at all that the deletions of folders take, and at `asked`.
	fn everywhere(mut self, asked: &BTreeSet<EntityId>) -> Result<Standing, C::Error> {
		let taken = self.under_deletions()?;
		let before = self.notes.all()?;
		for &entity in asked.iter().chain(&before) {
			if !taken.contains_key(&entity) && !self.standing.notes.contains_key(&entity) {
				self.by_itself(entity)?;
			}
		}
		for (entity, there) in taken {
			self.standing.is(entity, !there, Some(there));
		}
		Ok(self.standing)
	}

	/// Looks at `asked`, none of which is a folder that a deletion takes, and at the folders
	/// that these are in, or were.
	fn one_by_one(mut self, asked: &BTreeSet<EntityId>) -> Result<Standing, C::Error> {
		let mut near = Vec::new();
		for &entity in asked {
			let kind = self.alone.kind(entity)?;
			if kind != Some(Kind::Folder) {
				let homes = self.homes_ever(entity)?;
				if self.any_noted(&homes)? {
					near.push((entity, kind, homes));
					continue;
				}
			}
			self.by_itself(entity)?;
		}
		if near.is_empty() {
			return Ok(self.standing);
		}
		let alone = &self.alone;
		let folders = Folders::read(alone.state, alone.space, alone.changes)?;
		// The folders that something in them kept there, as far as was noted.
		let mut kept_there = BTreeSet::new();
		for (entity, kind, homes) in near {
			if let Some(kind) = kind {
				let (taken, with_folder) = folders.deletions_of(entity, kind)?;
				let by_folder = !taken.is_disjoint(&with_folder);
				self.standing
					.is(entity, !taken.is_empty(), by_folder.then_some(false));
				if taken.is_empty() {
					let way = folders.deletions_on_way_to(folders.home(entity)?)?;
					for (folder, _) in way.into_iter().filter(|(_, taken)| !taken.is_empty()) {
						self.standing.is(folder, false, Some(true));
					}
				}
			} else {
				// One that is no file any more, as its type changed, keeps no folder there.
				self.by_itself(entity)?;
			}
			for home in homes {
				for folder in folders.way_to(home) {
					if self.notes.noted(folder)? == Some(true) {
						kept_there.insert(folder);
					}
				}
			}
		}
		for folder in kept_there {
			// One that something looked at keeps there needs no look for another.
			if self.standing.gone.contains_key(&folder) {
				continue;
			}
			let way = folders.deletions_on_way_to(folder)?;
			let Some((_, taken)) = way.last() else {
				continue;
			};
			let there = folders.is_shown(folder, taken)?;
			self.standing.is(folder, !there, Some(there));
		}
		Ok(self.standing)
	}

	/// Says of an entity what its own deletions make of it, where those of folders take it
	/// not. A folder that has none is there.
	fn by_itself(&mut self, entity: EntityId) -> Result<(), C::Error> {
		let gone = match self.alone.kind(entity)? {
			None => self.alone.state.is_deleted(entity)?,
			Some(Kind::Folder) => false,
			Some(kind) => !self.alone.taken(entity, kind, &Taken::new())?.is_empty(),
		};
		self.standing.gone.insert(entity, gone);
		if self.notes.noted(entity)?.is_some() {
			self.standing.notes.insert(entity, None);
		}
		Ok(())
	}

	/// Every folder that a deletion takes, and all that deletions of folders take, each with
	/// whether it is there all the same.
	fn under_deletions(&self) -> Result<BTreeMap<EntityId, bool>, C::Error> {
		let storage = self.alone.state.storage();
		// The folders that were ever deleted: of folders merged together, the one that shows
		// may be none by itself.
		let mut deleted = BTreeSet::new();
		for recorded in storage.said_of_typed(&FOLDER, &fields::DELETED)? {
			deleted.insert(recorded.statement.entity);
		}
		for merged in storage.current_in_field(&fields::MERGED_INTO)? {
			deleted.insert(self.alone.canonical(merged.statement.entity)?);
		}
		let mut tops = Vec::new();
		for folder in deleted {
			if self.alone.canonical(folder)? == folder
				&& self.is_deleted_itself(folder)?
				&& self.alone.kind(folder)? == Some(Kind::Folder)
			{
				tops.push(folder);
			}
		}
		let mut under = BTreeMap::new();
		if tops.is_empty() {
			return Ok(under);
		}
		let alone = &self.alone;
		let folders = Folders::read(alone.state, alone.space, alone.changes)?;
		// One in another is found with it, unless what is between changed apart.
		tops.sort_by_cached_key(|folder| folders.way_to(*folder).len());
		for folder in tops {
			if !under.contains_key(&folder) {
				folders.note_under(folder, &mut under)?;
			}
		}
		Ok(under)
	}

	/// Whether an entity has a deletion of its own.
	fn is_deleted_itself(&self, entity: EntityId) -> Result<bool, C::Error> {
		let storage = self.alone.state.storage();
		let deletions = storage.current_of_field(entity, &fields::DELETED)?;
		Ok((deletions.iter()).any(|recorded| recorded.statement.value == Value::Boolean(true)))
	}

	/// Whether something is noted of any of these.
	fn any_noted(&self, entities: &[EntityId]) -> Result<bool, C::Error> {
		for &entity in entities {
			if self.notes.noted(entity)?.is_some() {
				return Ok(true);
			}
		}
		Ok(false)
	}

	/// Where statements put something, or did: at each folder once for every statement.
	fn homes_ever(&self, entity: EntityId) -> Result<Vec<EntityId>, C::Error> {
		let storage = self.alone.state.storage();
		let mut homes = Vec::new();
		for id in self.alone.said(entity, &PARENT_FOLDER)? {
			if let Some(recorded) = storage.get(id)?
				&& let Value::Reference(home) = recorded.statement.value
			{
				homes.push(self.alone.canonical(home)?);
			}
		}
		Ok(homes)
	}
}

/// A folder or a file found below a deleted folder.
struct Below {
	entity: EntityId,
	/// Where the folder that it is in was found.
	within: Option<usize>,
	/// The deletions that take it.
	taken: Taken,
	/// Whether something is noted of it: not of a file that only its own deletion takes.
	noted: bool,
	/// Whether it is there.
	there: bool,
	is_folder: bool,
}

impl<S: Statements, C: Changes> Folders<'_, S, C>
where
	C::Error: From<S::Error>,
{
	/// The deletions that take something, and those that take the folder it is in.
	fn deletions_of(&self, entity: EntityId, kind: Kind) -> Result<(Taken, Taken), C::Error> {
		let way = self.deletions_on_way_to(self.home(entity)?)?;
		let with_folder = way.into_iter().next_back().map(|(_, taken)| taken);
		let with_folder = with_folder.unwrap_or_default();
		Ok((self.taken(entity, kind, &with_folder)?, with_folder))
	}

	/// The folders on the way to `folder`, from the topmost down to it, each with the deletions
	/// that take it.
	fn deletions_on_way_to(&self, folder: EntityId) -> Result<Vec<(EntityId, Taken)>, C::Error> {
		let mut way = Vec::new();
		let mut taken = Taken::new();
		for step in self.way_to(folder) {
			taken = self.taken(step, Kind::Folder, &taken)?;
			way.push((step, taken.clone()));
		}
		Ok(way)
	}

	/// Adds to `under` a deleted folder that is in none that a deletion takes, and what
	/// deletions of folders take in it.
	fn note_under(
		&self,
		folder: EntityId,
		under: &mut BTreeMap<EntityId, bool>,
	) -> Result<(), C::Error> {
		let taken = self.taken(folder, Kind::Folder, &Taken::new())?;
		// Something newer was said of the folder itself, so its deletion takes nothing.
		if taken.is_empty() {
			return Ok(());
		}
		let mut found = vec![Below {
			entity: folder,
			within: None,
			taken,
			noted: true,
			there: false,
			is_folder: true,
		}];
		let mut at = 0;
		while at < found.len() {
			if found[at].is_folder && !found[at].there {
				for (entity, kind) in self.held_in(found[at].entity)? {
					let taken = self.taken(entity, kind, &found[at].taken)?;
					let is_folder = kind == Kind::Folder;
					found.push(Below {
						entity,
						within: Some(at),
						noted: if is_folder {
							!taken.is_empty()
						} else {
							!taken.is_disjoint(&found[at].taken)
						},
						there: taken.is_empty(),
						taken,
						is_folder,
					});
				}
			}
			at += 1;
		}
		for at in (0..found.len()).rev() {
			if let (true, Some(within)) = (found[at].there, found[at].within) {
				found[within].there = true;
			}
		}
		let noted = found.into_iter().filter(|below| below.noted);
		under.extend(noted.map(|below| (below.entity, below.there)));
		Ok(())
	}
}
