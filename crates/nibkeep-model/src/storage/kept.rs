//! A storage that keeps what it read, for a reader that asks much of each of many entities.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

use nibkeep_base::{EntityId, Hash, StatementId};
use nibkeep_time::Timestamp;

use super::{About, Held, Origin, Recorded, Removal, Scope, Statements};
use crate::{FieldName, Statement, TypeName, fields};

/// How many statements and answers are kept: some 60 MB. Once there are more, all are
/// forgotten, and read again if they are asked for again.
const KEPT: usize = 1 << 17;

/// A storage that keeps what it read of another. A reader that asks much of each of many
/// entities, such as where every file of a folder is and what it is called, asks the same
/// things of an entity again and again, and this way the other storage answers each but once.
///
/// It takes no writes, which it leaves out, and what is written to the other storage meanwhile
/// it may not see.
#[derive(Debug)]
pub struct Kept<'a, S> {
	base: &'a S,
	/// Whether entities are read whole.
	whole: bool,
	read: RefCell<Read<'a>>,
}

/// Answers to questions of one kind about a field of an entity.
type Answers<T> = HashMap<(EntityId, FieldName), Rc<[T]>>;

/// What was read, and is kept.
#[derive(Debug, Default)]
struct Read<'a> {
	/// The statements of each entity read whole, ordered by ID.
	entities: HashMap<EntityId, Rc<[Held<'a>]>>,
	/// Where each of these statements is among those of its entity.
	statements: HashMap<StatementId, (Rc<[Held<'a>]>, usize)>,
	/// What [`Statements::get`] answered of superseded ones whose content is kept elsewhere.
	said: HashMap<StatementId, Option<Recorded<'a>>>,
	/// What [`Statements::of_field`] answered.
	of_field: Answers<StatementId>,
	/// The current statements of each entity, ordered by ID.
	current: HashMap<EntityId, Rc<[Recorded<'a>]>>,
	/// Where each of these statements is among those of its entity.
	now: HashMap<StatementId, (Rc<[Recorded<'a>]>, usize)>,
	/// What [`Statements::referring_in`] answered.
	referring: Answers<Recorded<'a>>,
	/// What [`Statements::current_referring_to`] answered.
	referring_now: Answers<Recorded<'a>>,
	/// The merges, once something was asked of one.
	merges: Option<Merges<'a>>,
}

/// The statements that merge entities, which every reader asks of every entity, and few
/// entities have: so they are read at once. Those that count alone, unless entities are read
/// whole.
#[derive(Debug, Default)]
struct Merges<'a> {
	/// By the entity that is merged into another.
	of: HashMap<EntityId, Vec<Recorded<'a>>>,
	/// By the entity that another is merged into.
	into: HashMap<EntityId, Vec<Recorded<'a>>>,
}

impl Read<'_> {
	/// Forgets everything if that is much.
	fn make_room(&mut self) {
		let answers = self.said.len()
			+ self.of_field.len()
			+ self.now.len()
			+ self.referring.len()
			+ self.referring_now.len();
		if self.statements.len() + answers > KEPT {
			*self = Self::default();
		}
	}
}

impl<'a, S: Statements> Kept<'a, S> {
	/// What `base` holds, for a reader of what is current: nothing that another statement
	/// replaced is read unless it is asked for, so that an entity with a long history is read
	/// as quickly as one with none.
	#[must_use]
	pub fn of_current(base: &'a S) -> Self {
		Self {
			base,
			whole: false,
			read: RefCell::default(),
		}
	}

	/// What `base` holds, for a reader of the past too: all that it holds of an entity is read
	/// at once, when something is first asked of the entity. So are the entities whose
	/// statements it lists, such as those that refer to a folder, as they are asked about next.
	#[must_use]
	pub fn of_all(base: &'a S) -> Self {
		Self {
			base,
			whole: true,
			read: RefCell::default(),
		}
	}

	/// The statements of an entity, ordered by ID, if entities are read whole.
	fn entity(&self, entity: EntityId) -> Result<Option<Rc<[Held<'a>]>>, S::Error> {
		if !self.whole {
			return Ok(None);
		}
		if let Some(whole) = self.read.borrow().entities.get(&entity) {
			return Ok(Some(Rc::clone(whole)));
		}
		let whole: Rc<[Held<'a>]> = self.base.whole(entity)?.into();
		let mut read = self.read.borrow_mut();
		read.make_room();
		for (place, held) in whole.iter().enumerate() {
			read.statements.insert(held.id, (Rc::clone(&whole), place));
		}
		read.entities.insert(entity, Rc::clone(&whole));
		Ok(Some(whole))
	}

	/// The current statements of an entity, which are read at once: few entities have many.
	fn current(&self, entity: EntityId) -> Result<Rc<[Recorded<'a>]>, S::Error> {
		if let Some(current) = self.read.borrow().current.get(&entity) {
			return Ok(Rc::clone(current));
		}
		let current: Rc<[Recorded<'a>]> = self.base.current_of_entity(entity)?.into();
		let mut read = self.read.borrow_mut();
		read.make_room();
		for (place, recorded) in current.iter().enumerate() {
			let there = (Rc::clone(&current), place);
			read.now.insert(recorded.statement.id, there);
		}
		read.current.insert(entity, Rc::clone(&current));
		Ok(current)
	}

	/// What `of` tells of a statement, if its entity was read whole.
	fn known<T>(&self, id: StatementId, of: impl FnOnce(&Held<'a>) -> T) -> Option<T> {
		let read = self.read.borrow();
		let (whole, place) = read.statements.get(&id)?;
		whole.get(*place).map(of)
	}

	/// A statement of an entity that was read whole, with what it says, which is asked for the
	/// first time that a superseded one is, if the storage keeps that elsewhere.
	fn said(&self, held: Held<'a>) -> Result<Option<Recorded<'a>>, S::Error> {
		if let Some(statement) = held.statement {
			return Ok(Some(Recorded::from_origin(statement, held.about.origin)));
		}
		if let Some(said) = self.read.borrow().said.get(&held.id) {
			return Ok(said.clone());
		}
		let said = self.base.get(held.id)?;
		self.read.borrow_mut().said.insert(held.id, said.clone());
		Ok(said)
	}

	/// The answer to a question of the kind that `kind` keeps, which `ask` finds the first time.
	fn once<T: Clone>(
		&self,
		kind: impl for<'r> Fn(&'r mut Read<'a>) -> &'r mut Answers<T>,
		(entity, field): (EntityId, &FieldName),
		ask: impl FnOnce() -> Result<Vec<T>, S::Error>,
	) -> Result<Vec<T>, S::Error> {
		let question = (entity, field.clone());
		if let Some(answer) = kind(&mut self.read.borrow_mut()).get(&question) {
			return Ok(answer.to_vec());
		}
		let answer = ask()?;
		let mut read = self.read.borrow_mut();
		read.make_room();
		kind(&mut read).insert(question, answer.clone().into());
		Ok(answer)
	}

	/// The merges that `of` finds, of an entity or into it.
	fn merges(
		&self,
		of: impl for<'r> Fn(&'r Merges<'a>) -> Option<&'r Vec<Recorded<'a>>>,
	) -> Result<Vec<Recorded<'a>>, S::Error> {
		if let Some(merges) = &self.read.borrow().merges {
			return Ok(of(merges).cloned().unwrap_or_default());
		}
		let all = if self.whole {
			self.base.references_in(&fields::MERGED_INTO)?
		} else {
			self.base.current_in_field(&fields::MERGED_INTO)?
		};
		let mut merges = Merges::default();
		for recorded in all {
			let statement = &recorded.statement;
			if let Some(into) = statement.value.as_reference() {
				let into = merges.into.entry(into).or_default();
				into.push(recorded.clone());
			}
			let of = merges.of.entry(statement.entity).or_default();
			of.push(recorded);
		}
		let found = of(&merges).cloned().unwrap_or_default();
		self.read.borrow_mut().merges = Some(merges);
		Ok(found)
	}

	/// Statements that were listed, once their entities are read, if entities are read whole.
	fn listed(&self, all: Vec<Recorded<'a>>) -> Result<Vec<Recorded<'a>>, S::Error> {
		for recorded in &all {
			self.entity(recorded.statement.entity)?;
		}
		Ok(all)
	}
}

impl<S: Statements> Statements for Kept<'_, S> {
	type Error = S::Error;

	fn get(&self, id: StatementId) -> Result<Option<Recorded<'_>>, S::Error> {
		if let Some(held) = self.known(id, Held::clone) {
			return self.said(held);
		}
		if let Some((current, place)) = self.read.borrow().now.get(&id) {
			return Ok(current.get(*place).cloned());
		}
		self.base.get(id)
	}

	fn contains(&self, id: StatementId) -> Result<bool, S::Error> {
		Ok(self.known(id, |_| ()).is_some() || self.base.contains(id)?)
	}

	fn about(&self, id: StatementId) -> Result<Option<About>, S::Error> {
		match self.known(id, |held| held.about.clone()) {
			Some(about) => Ok(Some(about)),
			None => self.base.about(id),
		}
	}

	fn written(&self, id: StatementId) -> Result<Option<Recorded<'_>>, S::Error> {
		self.base.written(id)
	}

	fn all(&self) -> Result<Vec<Recorded<'_>>, S::Error> {
		self.base.all()
	}

	fn asserted_again(&self, id: StatementId) -> Result<Vec<Hash>, S::Error> {
		match self.known(id, |held| held.asserted_again.clone()) {
			Some(again) => Ok(again),
			None => self.base.asserted_again(id),
		}
	}

	fn superseded_at(&self, id: StatementId) -> Result<Option<Timestamp>, S::Error> {
		match self.known(id, |held| held.superseded) {
			Some(superseded) => Ok(superseded),
			None => self.base.superseded_at(id),
		}
	}

	fn superseded_at_of(
		&self,
		id: StatementId,
		entity: EntityId,
		secret: bool,
	) -> Result<Option<Timestamp>, S::Error> {
		self.base.superseded_at_of(id, entity, secret)
	}

	fn is_secret(&self, id: StatementId) -> Result<bool, S::Error> {
		match self.known(id, |held| held.is_secret) {
			Some(is_secret) => Ok(is_secret),
			None => self.base.is_secret(id),
		}
	}

	fn of_field(&self, entity: EntityId, field: &FieldName) -> Result<Vec<StatementId>, S::Error> {
		let Some(whole) = self.entity(entity)? else {
			let ask = || self.base.of_field(entity, field);
			return self.once(|read| &mut read.of_field, (entity, field), ask);
		};
		let of_field = whole.iter().filter(|held| held.about.field == *field);
		Ok(of_field.map(|held| held.id).collect())
	}

	fn of_entity(&self, entity: EntityId) -> Result<Vec<(FieldName, Vec<StatementId>)>, S::Error> {
		let Some(whole) = self.entity(entity)? else {
			return self.base.of_entity(entity);
		};
		let mut fields: BTreeMap<FieldName, Vec<StatementId>> = BTreeMap::new();
		for held in whole.iter() {
			let ids = fields.entry(held.about.field.clone()).or_default();
			ids.push(held.id);
		}
		Ok(fields.into_iter().collect())
	}

	fn whole(&self, entity: EntityId) -> Result<Vec<Held<'_>>, S::Error> {
		match self.entity(entity)? {
			Some(whole) => Ok(whole.to_vec()),
			None => self.base.whole(entity),
		}
	}

	fn current_of_field(
		&self,
		entity: EntityId,
		field: &FieldName,
	) -> Result<Vec<Recorded<'_>>, S::Error> {
		let Some(whole) = self.entity(entity)? else {
			if *field == fields::MERGED_INTO {
				return self.merges(|merges| merges.of.get(&entity));
			}
			let current = self.current(entity)?;
			let of_field = (current.iter()).filter(|recorded| recorded.statement.field == *field);
			return Ok(of_field.cloned().collect());
		};
		let mut current = Vec::new();
		for held in whole.iter() {
			if held.superseded.is_none() && held.about.field == *field {
				current.extend(self.said(held.clone())?);
			}
		}
		Ok(current)
	}

	fn current_of_entity(&self, entity: EntityId) -> Result<Vec<Recorded<'_>>, S::Error> {
		if !self.whole {
			return Ok(self.current(entity)?.to_vec());
		}
		self.base.current_of_entity(entity)
	}

	fn referring_to(&self, entity: EntityId) -> Result<Vec<StatementId>, S::Error> {
		self.base.referring_to(entity)
	}

	fn referring_in(
		&self,
		entity: EntityId,
		field: &FieldName,
	) -> Result<Vec<Recorded<'_>>, S::Error> {
		if self.whole && *field == fields::MERGED_INTO {
			return self.merges(|merges| merges.into.get(&entity));
		}
		let ask = || self.listed(self.base.referring_in(entity, field)?);
		self.once(|read| &mut read.referring, (entity, field), ask)
	}

	fn current_referring_to(
		&self,
		entity: EntityId,
		field: &FieldName,
	) -> Result<Vec<Recorded<'_>>, S::Error> {
		if !self.whole {
			if *field == fields::MERGED_INTO {
				return self.merges(|merges| merges.into.get(&entity));
			}
			let ask = || self.base.current_referring_to(entity, field);
			return self.once(|read| &mut read.referring_now, (entity, field), ask);
		}
		let mut current = Vec::new();
		for recorded in self.referring_in(entity, field)? {
			if self.superseded_at(recorded.statement.id)?.is_none() {
				current.push(recorded);
			}
		}
		Ok(current)
	}

	fn current_statements(&self) -> Result<Vec<Recorded<'_>>, S::Error> {
		self.base.current_statements()
	}

	fn current_in_field(&self, field: &FieldName) -> Result<Vec<Recorded<'_>>, S::Error> {
		self.listed(self.base.current_in_field(field)?)
	}

	fn in_field(&self, field: &FieldName) -> Result<Vec<Recorded<'_>>, S::Error> {
		self.listed(self.base.in_field(field)?)
	}

	fn references_in(&self, field: &FieldName) -> Result<Vec<Recorded<'_>>, S::Error> {
		self.listed(self.base.references_in(field)?)
	}

	fn holding(&self, content: &Hash) -> Result<Vec<Recorded<'_>>, S::Error> {
		self.listed(self.base.holding(content)?)
	}

	fn typed(&self, name: &TypeName) -> Result<Vec<Recorded<'_>>, S::Error> {
		self.base.typed(name)
	}

	fn said_of_typed(
		&self,
		name: &TypeName,
		field: &FieldName,
	) -> Result<Vec<Recorded<'_>>, S::Error> {
		self.base.said_of_typed(name, field)
	}

	fn current_in_range(
		&self,
		first: EntityId,
		last: EntityId,
		fields: &[FieldName],
	) -> Result<Vec<Recorded<'_>>, S::Error> {
		self.base.current_in_range(first, last, fields)
	}

	fn entities(&self) -> Result<Vec<EntityId>, S::Error> {
		self.base.entities()
	}

	fn described(&self) -> Result<Vec<EntityId>, S::Error> {
		self.base.described()
	}

	fn field_names(&self) -> Result<Vec<FieldName>, S::Error> {
		self.base.field_names()
	}

	fn tell_apart(&mut self, id: StatementId, _: EntityId) -> Result<StatementId, S::Error> {
		Ok(id)
	}

	fn named_by(&self, id: StatementId) -> Result<StatementId, S::Error> {
		self.base.named_by(id)
	}

	fn going_by(&self, id: StatementId) -> Result<Vec<StatementId>, S::Error> {
		self.base.going_by(id)
	}

	fn put(&mut self, _: &Statement, _: Origin) -> Result<(), S::Error> {
		Ok(())
	}

	fn assert_again(&mut self, _: StatementId, _: Hash) -> Result<(), S::Error> {
		Ok(())
	}

	fn supersede(
		&mut self,
		_: Scope,
		_: impl IntoIterator<Item = StatementId>,
		_: Origin,
	) -> Result<(), S::Error> {
		Ok(())
	}

	fn replaced(&self, id: StatementId) -> Result<Vec<StatementId>, S::Error> {
		self.base.replaced(id)
	}

	fn replaced_by(&self, id: StatementId) -> Result<Vec<StatementId>, S::Error> {
		self.base.replaced_by(id)
	}

	fn note_replaced(
		&mut self,
		_: StatementId,
		_: impl IntoIterator<Item = StatementId>,
	) -> Result<(), S::Error> {
		Ok(())
	}

	fn removals(&self, id: StatementId) -> Result<Vec<Removal>, S::Error> {
		self.base.removals(id)
	}

	fn note_removed(
		&mut self,
		_: impl IntoIterator<Item = StatementId>,
		_: Removal,
	) -> Result<(), S::Error> {
		Ok(())
	}

	fn removed_of_field(
		&self,
		entity: EntityId,
		field: &FieldName,
	) -> Result<Vec<StatementId>, S::Error> {
		self.base.removed_of_field(entity, field)
	}

	fn may_have_removed_edited(
		&self,
		entity: EntityId,
		field: &FieldName,
	) -> Result<bool, S::Error> {
		self.base.may_have_removed_edited(entity, field)
	}
}
