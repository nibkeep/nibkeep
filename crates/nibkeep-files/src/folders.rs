//! The homes of files and folders: which folder each is in, as the moves recorded so far give
//! it, whatever order they arrived in (`docs/spec/files.md`, section 2).

use std::collections::{BTreeMap, BTreeSet};

use nibkeep_base::{EntityId, SpaceId, StatementId};
use nibkeep_model::storage::{Recorded, Statements};
use nibkeep_model::{FieldName, State, TypeName, Value, fields};
use nibkeep_std::{
	ATTACHED_TO, FILE, FOLDER, GIT_REPOSITORY, PARENT_FOLDER, SECRET_FILE, SYMBOLIC_LINK,
};
use nibkeep_time::Timestamp;

use crate::{Changes, DEEPEST, top};

/// What an entity is, of what folders hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
	/// A folder.
	Folder,
	/// A file whose content only the space's secrets open.
	SecretFile,
	/// A symbolic link.
	Link,
	/// A file.
	File,
	/// A Git repository, as a reference.
	Repository,
}

impl Kind {
	/// The types of these kinds but folders.
	pub(crate) const IN_FOLDERS: [TypeName; 4] = [FILE, SECRET_FILE, SYMBOLIC_LINK, GIT_REPOSITORY];

	/// Whether it is what only folders of files hold: a file, a link or a repository, but not a
	/// secret file, which a person may keep among passwords.
	pub(crate) const fn is_ordinary(self) -> bool {
		matches!(self, Self::Link | Self::File | Self::Repository)
	}
}

/// The folders of a space, each with its home, as the statements of a state give them.
///
/// Reading them takes one look at each folder of the space, and none at its files.
pub struct Folders<'a, S, C> {
	pub(crate) state: &'a State<S>,
	pub(crate) changes: &'a C,
	pub(crate) space: SpaceId,
	top: EntityId,
	/// The home of each folder.
	homes: BTreeMap<EntityId, EntityId>,
	/// The folders whose home each folder, or the top, is.
	inside: BTreeMap<EntityId, Vec<EntityId>>,
	/// What the space no longer shows, as it is in another ([`Folders::without`]).
	pub(crate) elsewhere: BTreeSet<EntityId>,
}

/// A statement that moves an entity to a folder.
struct Move {
	at: Timestamp,
	statement: StatementId,
	entity: EntityId,
	to: EntityId,
}

impl<'a, S: Statements, C: Changes> Folders<'a, S, C>
where
	C::Error: From<S::Error>,
{
	/// The folders of `space` that `state` holds, deleted ones too.
	///
	/// # Errors
	///
	/// Returns an error if the state cannot be read.
	pub fn read(state: &'a State<S>, space: SpaceId, changes: &'a C) -> Result<Self, C::Error> {
		let mut folders = Self::unread(state, space, changes);
		// Whatever once was a folder is one, so that nothing in it is left without a home.
		let mut made = BTreeSet::new();
		for recorded in state.storage().typed(&FOLDER)? {
			let entity = recorded.statement.entity;
			if made.insert(entity) {
				let folder = folders.canonical(entity)?;
				if folder != folders.top {
					folders.homes.insert(folder, folders.top);
				}
			}
		}
		// Their moves are read at once, but those of what was merged into one and was none.
		let mut moves = Vec::new();
		for recorded in state.storage().said_of_typed(&FOLDER, &PARENT_FOLDER)? {
			let folder = folders.canonical(recorded.statement.entity)?;
			if folder != folders.top {
				moves.extend(folders.to_move(folder, &recorded)?);
			}
		}
		for &folder in folders.homes.keys() {
			for member in folders.members(folder)? {
				if !made.contains(&member) {
					moves.extend(folders.moves_of_member(folder, member)?);
				}
			}
		}
		let mut held = Held::default();
		for moved in folders.in_order(moves)? {
			let to = folders.folder_or_top(moved.to);
			let below = held.below(moved.entity);
			if !folders.may_move(moved.entity, to, below) {
				continue;
			}
			if let Some(from) = folders.homes.insert(moved.entity, to) {
				held.change(&folders.homes, from, (Some(below), None));
			}
			held.change(&folders.homes, to, (None, Some(below)));
		}
		for (&folder, &home) in &folders.homes {
			folders.inside.entry(home).or_default().push(folder);
		}
		Ok(folders)
	}

	/// The space without its folders read, for what the statements of one thing tell of it.
	pub(crate) fn unread(state: &'a State<S>, space: SpaceId, changes: &'a C) -> Self {
		Self {
			state,
			changes,
			space,
			top: top(space),
			homes: BTreeMap::new(),
			inside: BTreeMap::new(),
			elsewhere: BTreeSet::new(),
		}
	}

	/// These folders without what moved to another space, `elsewhere`, and all that is in it:
	/// no folder holds it any more.
	#[must_use]
	pub fn without(mut self, elsewhere: BTreeSet<EntityId>) -> Self {
		if !elsewhere.is_empty() {
			for inside in self.inside.values_mut() {
				inside.retain(|folder| !elsewhere.contains(folder));
			}
		}
		self.elsewhere = elsewhere;
		self
	}

	/// The state that holds the space.
	#[must_use]
	pub const fn state(&self) -> &'a State<S> {
		self.state
	}

	/// The top of the space.
	#[must_use]
	pub const fn top(&self) -> EntityId {
		self.top
	}

	/// Whether an entity is a folder, or the top of the space.
	#[must_use]
	pub fn is_folder(&self, entity: EntityId) -> bool {
		entity == self.top || self.homes.contains_key(&entity)
	}

	/// The folders whose home `folder` is, ordered by ID.
	pub(crate) fn folders_in(&self, folder: EntityId) -> &[EntityId] {
		self.inside.get(&folder).map_or(&[], Vec::as_slice)
	}

	/// The folder that a file, link or repository, or a folder, is in: the top of the space
	/// for what no statement puts elsewhere.
	///
	/// # Errors
	///
	/// Returns an error if the state cannot be read.
	pub fn home(&self, entity: EntityId) -> Result<EntityId, C::Error> {
		let entity = self.canonical(entity)?;
		if let Some(home) = self.homes.get(&entity) {
			return Ok(*home);
		}
		let moves = self.moves_of(entity)?;
		let last = self.in_order(moves)?.pop();
		Ok(last.map_or(self.top, |last| self.folder_or_top(last.to)))
	}

	/// The folders that something in `folder` is in, from the topmost down to `folder`, and
	/// none for the top of the space.
	#[must_use]
	pub fn way_to(&self, folder: EntityId) -> Vec<EntityId> {
		let mut way = Vec::new();
		let mut at = folder;
		while let Some(&home) = self.homes.get(&at) {
			way.push(at);
			at = home;
		}
		way.reverse();
		way
	}

	/// What an entity is, if folders hold such: whatever once was a folder or a secret file
	/// stays one. What is attached to a record and was never put in a folder is in none.
	///
	/// # Errors
	///
	/// Returns an error if the state cannot be read.
	pub fn kind(&self, entity: EntityId) -> Result<Option<Kind>, C::Error> {
		if self.homes.contains_key(&entity) {
			return Ok(Some(Kind::Folder));
		}
		let mut secret = false;
		for member in self.members(entity)? {
			for id in self.state.storage().of_field(member, &fields::TYPE)? {
				let recorded = self.state.storage().get(id)?;
				let name =
					(recorded.as_ref()).and_then(|recorded| recorded.statement.value.as_text());
				if name == Some(FOLDER.as_str()) && entity != self.top {
					return Ok(Some(Kind::Folder));
				}
				secret |= name == Some(SECRET_FILE.as_str());
			}
		}
		let types = self.state.types(entity)?;
		let kind = if secret {
			Kind::SecretFile
		} else if types.contains(&SYMBOLIC_LINK) {
			Kind::Link
		} else if types.contains(&FILE) {
			Kind::File
		} else if types.contains(&GIT_REPOSITORY) {
			Kind::Repository
		} else {
			return Ok(None);
		};
		let attached =
			self.names(entity, &ATTACHED_TO)? && self.said(entity, &PARENT_FOLDER)?.is_empty();
		Ok((!attached).then_some(kind))
	}

	/// Whether a current value of a field of an entity names another.
	fn names(&self, entity: EntityId, field: &FieldName) -> Result<bool, C::Error> {
		let current = self.state.current(entity, field)?;
		Ok((current.iter()).any(|statement| statement.value.as_reference().is_some()))
	}

	/// The entity that references to `entity` lead to: the one it was merged into. The top is
	/// merged into nothing, and nothing into it.
	pub(crate) fn canonical(&self, entity: EntityId) -> Result<EntityId, C::Error> {
		if entity == self.top {
			return Ok(entity);
		}
		let canonical = self.state.canonical(entity)?;
		Ok(if canonical == self.top {
			entity
		} else {
			canonical
		})
	}

	/// The entities that are one with `entity`, which is canonical.
	pub(crate) fn members(&self, entity: EntityId) -> Result<BTreeSet<EntityId>, C::Error> {
		if entity == self.top || self.state.canonical(entity)? != entity {
			return Ok(BTreeSet::from([entity]));
		}
		Ok(self.state.merged(entity)?)
	}

	/// The statements of one field of an entity, current or replaced.
	pub(crate) fn said(
		&self,
		entity: EntityId,
		field: &FieldName,
	) -> Result<Vec<StatementId>, C::Error> {
		let mut said = Vec::new();
		for member in self.members(entity)? {
			said.extend(self.state.storage().of_field(member, field)?);
		}
		Ok(said)
	}

	/// Where a statement that names `entity` moves something: there, or to the top if it is
	/// no folder.
	fn folder_or_top(&self, entity: EntityId) -> EntityId {
		if self.homes.contains_key(&entity) {
			entity
		} else {
			self.top
		}
	}

	/// The moves of an entity, in no order.
	fn moves_of(&self, entity: EntityId) -> Result<Vec<Move>, C::Error> {
		let mut moves = Vec::new();
		for member in self.members(entity)? {
			moves.extend(self.moves_of_member(entity, member)?);
		}
		Ok(moves)
	}

	/// The moves of `entity` that one of the entities that are one with it states.
	fn moves_of_member(&self, entity: EntityId, member: EntityId) -> Result<Vec<Move>, C::Error> {
		let storage = self.state.storage();
		let mut moves = Vec::new();
		for id in storage.of_field(member, &PARENT_FOLDER)? {
			if let Some(recorded) = storage.get(id)? {
				moves.extend(self.to_move(entity, &recorded)?);
			}
		}
		Ok(moves)
	}

	/// The move of `entity` that a statement of its folder is, if it names one.
	fn to_move(&self, entity: EntityId, recorded: &Recorded<'_>) -> Result<Option<Move>, C::Error> {
		let Value::Reference(to) = recorded.statement.value else {
			return Ok(None);
		};
		Ok(Some(Move {
			at: recorded.at,
			statement: recorded.statement.id,
			entity,
			to: self.canonical(to)?,
		}))
	}

	/// Moves in the order they were recorded: of those recorded at one time, the one with the
	/// smallest ID first, but none before a statement that it replaced.
	fn in_order(&self, mut moves: Vec<Move>) -> Result<Vec<Move>, C::Error> {
		moves.sort_by_key(|moved| (moved.at, moved.statement));
		let mut ordered = Vec::with_capacity(moves.len());
		let mut moves = moves.into_iter().peekable();
		while let Some(first) = moves.next() {
			let at = first.at;
			let mut at_once = BTreeMap::from([(first.statement, first)]);
			while let Some(next) = moves.next_if(|next| next.at == at) {
				at_once.insert(next.statement, next);
			}
			if at_once.len() > 1 {
				self.after_replaced(at_once, &mut ordered)?;
			} else {
				ordered.extend(at_once.into_values());
			}
		}
		Ok(ordered)
	}

	/// Adds moves recorded at one time to `ordered`, each after those that it replaced.
	fn after_replaced(
		&self,
		mut at_once: BTreeMap<StatementId, Move>,
		ordered: &mut Vec<Move>,
	) -> Result<(), C::Error> {
		// How many of the others each still waits for, and which wait for it.
		let mut waits: BTreeMap<StatementId, usize> = BTreeMap::new();
		let mut waited_for: BTreeMap<StatementId, Vec<StatementId>> = BTreeMap::new();
		for &id in at_once.keys() {
			let mut waiting = 0;
			for replaced in self.state.storage().replaced(id)? {
				if replaced != id && at_once.contains_key(&replaced) {
					waited_for.entry(replaced).or_default().push(id);
					waiting += 1;
				}
			}
			waits.insert(id, waiting);
		}
		let mut ready: BTreeSet<StatementId> = waits
			.iter()
			.filter(|(_, waiting)| **waiting == 0)
			.map(|(id, _)| *id)
			.collect();
		// Of statements that say they replaced each other, which only a faulty replica makes,
		// the one with the smallest ID goes first.
		while let Some(next) = ready.pop_first().or_else(|| at_once.keys().next().copied()) {
			ordered.extend(at_once.remove(&next));
			for waiting in waited_for.remove(&next).unwrap_or_default() {
				if let Some(count) = waits.get_mut(&waiting) {
					*count = count.saturating_sub(1);
					if *count == 0 && at_once.contains_key(&waiting) {
						ready.insert(waiting);
					}
				}
			}
		}
		Ok(())
	}

	/// Whether a folder, which holds folders to `below` levels, may move to the folder `to`:
	/// not into itself or into one inside it, nor to where it, or a folder inside it, would be
	/// in one that is too deep.
	fn may_move(&self, folder: EntityId, to: EntityId, below: usize) -> bool {
		if to == folder {
			return false;
		}
		let mut at = to;
		let mut deep = below;
		while let Some(&home) = self.homes.get(&at) {
			if home != self.top {
				deep += 1;
			}
			if (below > 0 && home == folder) || deep > DEEPEST {
				return false;
			}
			at = home;
		}
		true
	}
}

/// What each folder holds as the moves are taken in turn, so that how deep the folders in one
/// go is known without a walk through them: to how many levels the folders in it hold folders,
/// none for one that holds none, with how many of them do. The top has no entry.
#[derive(Default)]
struct Held(BTreeMap<EntityId, BTreeMap<usize, usize>>);

impl Held {
	/// To how many levels a folder holds folders.
	fn below(&self, folder: EntityId) -> usize {
		let deepest = self.0.get(&folder).and_then(BTreeMap::last_key_value);
		deepest.map_or(0, |(below, _)| below + 1)
	}

	/// Notes that a folder in `home` that held folders to so many levels now does to so many
	/// others, or came or went, where there is no number; and so on in the folders that `home`
	/// is in, as `homes` gives them, up to one that holds folders to as many levels as before.
	fn change(
		&mut self,
		homes: &BTreeMap<EntityId, EntityId>,
		home: EntityId,
		(mut was, mut now): (Option<usize>, Option<usize>),
	) {
		let mut at = home;
		// The top has no home.
		while let Some(&above) = homes.get(&at) {
			if was == now {
				return;
			}
			let before = self.below(at);
			let levels = self.0.entry(at).or_default();
			if let Some(now) = now {
				*levels.entry(now).or_default() += 1;
			}
			if let Some(was) = was
				&& let Some(count) = levels.get_mut(&was)
			{
				*count = count.saturating_sub(1);
				if *count == 0 {
					levels.remove(&was);
				}
			}
			(was, now) = (Some(before), Some(self.below(at)));
			at = above;
		}
	}
}
