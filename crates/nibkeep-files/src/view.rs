//! A state as some of its changes leave it: what a commit names, or what a space shows while
//! parts of a commit are still to come (`docs/spec/files.md`, section 8).

use std::collections::BTreeSet;

use nibkeep_base::{ChangeId, EntityId, Hash, StatementId};
use nibkeep_model::storage::{About, Origin, Recorded, Removal, Scope, Statements};
use nibkeep_model::{FieldName, State, Statement, TypeName};
use nibkeep_time::Timestamp;

use crate::Changes;
use crate::changes::recorded_by;

/// The statements of a state as some of its changes leave them: those that these changes
/// made, superseded only by what these changes say. It is read from the state itself, so
/// what it costs follows from what is read, not from how many changes there are. It takes no
/// writes, which it leaves out.
///
/// What a purge states again counts with the change it came from, and a statement that came in
/// no change always counts. That one operation superseded a statement of another entity, as
/// only programs from before operations named their entity wrote, does not show.
pub struct View<'a, S, C, H> {
	state: &'a State<S>,
	changes: &'a C,
	/// Whether a change is one of them.
	holds: H,
}

impl<'a, S, C, H> View<'a, S, C, H>
where
	S: Statements,
	C: Changes,
	C::Error: From<S::Error> + std::fmt::Debug,
	H: Fn(ChangeId) -> Result<bool, C::Error>,
{
	/// `state` as the changes that `holds` tells leave it.
	pub const fn new(state: &'a State<S>, changes: &'a C, holds: H) -> Self {
		Self {
			state,
			changes,
			holds,
		}
	}

	/// Whether one of the changes made a statement that the state holds.
	fn made(&self, statement: StatementId) -> Result<bool, C::Error> {
		match self.state.storage().about(statement)? {
			Some(about) => self.made_at(statement, about.origin),
			None => Ok(true),
		}
	}

	/// Whether one of the changes made a statement that the state holds, by its origin.
	fn made_at(&self, statement: StatementId, origin: Origin) -> Result<bool, C::Error> {
		let made_by = recorded_by(self.state, self.changes, (statement, origin))?;
		if made_by.is_empty() {
			return Ok(true);
		}
		for change in made_by {
			if (self.holds)(change)? {
				return Ok(true);
			}
		}
		Ok(false)
	}

	/// Of these statements, those that one of the changes made.
	fn made_of(&self, ids: Vec<StatementId>) -> Result<Vec<StatementId>, C::Error> {
		let mut made = Vec::with_capacity(ids.len());
		for id in ids {
			if self.contains(id)? {
				made.push(id);
			}
		}
		Ok(made)
	}

	/// Of these statements, those that one of the changes made.
	fn recorded<'r>(&self, all: Vec<Recorded<'r>>) -> Result<Vec<Recorded<'r>>, C::Error> {
		let mut made = Vec::with_capacity(all.len());
		for recorded in all {
			if self.made_at(recorded.statement.id, recorded.origin())? {
				made.push(recorded);
			}
		}
		Ok(made)
	}

	/// Of these statements, which the state holds, those that one of the changes made and none
	/// superseded.
	fn current_of_recorded<'r>(
		&self,
		all: impl IntoIterator<Item = Recorded<'r>>,
	) -> Result<Vec<Recorded<'r>>, C::Error> {
		let mut current = Vec::new();
		for recorded in all {
			let (id, entity) = (recorded.statement.id, recorded.statement.entity);
			if self.made_at(id, recorded.origin())?
				&& self.held_superseded_at(id, entity)?.is_none()
			{
				current.push(recorded);
			}
		}
		Ok(current)
	}

	/// When one of the changes first superseded a statement that the state holds, if one did.
	fn held_superseded_at(
		&self,
		id: StatementId,
		entity: EntityId,
	) -> Result<Option<Timestamp>, C::Error> {
		let storage = self.state.storage();
		// The storage knows it at once of the most, which nothing superseded.
		if storage.superseded_at(id)?.is_none() {
			return Ok(None);
		}
		self.earliest_superseded(id, entity, storage.is_secret(id)?)
	}

	/// When one of the changes first superseded a statement, by what the state notes of what
	/// replaced it and what took it away.
	fn earliest_superseded(
		&self,
		id: StatementId,
		entity: EntityId,
		secret: bool,
	) -> Result<Option<Timestamp>, C::Error> {
		let storage = self.state.storage();
		let mut earliest: Option<Timestamp> = None;
		let mut superseded = |at: Timestamp| {
			earliest = Some(earliest.map_or(at, |earliest| earliest.min(at)));
		};
		for later in storage.replaced_by(id)? {
			if let Some(about) = storage.about(later)?
				&& about.entity == entity
				&& self.made_at(later, about.origin)?
			{
				superseded(about.origin.shown());
			}
		}
		for removal in storage.removals(id)? {
			if removal.scope.covers(Some(entity), secret) && self.removed(id, &removal)? {
				superseded(removal.at);
			}
		}
		Ok(earliest)
	}

	/// Whether one of the changes made a retraction of a statement.
	fn removed(&self, id: StatementId, removal: &Removal) -> Result<bool, C::Error> {
		let Some(change) = removal.change.map(ChangeId::from_hash) else {
			return Ok(true);
		};
		let first = self.changes.removal_restated_from(change, id)?;
		(self.holds)(first.unwrap_or(change))
	}
}

impl<S, C, H> Statements for View<'_, S, C, H>
where
	S: Statements,
	C: Changes,
	C::Error: From<S::Error> + std::fmt::Debug,
	H: Fn(ChangeId) -> Result<bool, C::Error>,
{
	type Error = C::Error;

	fn get(&self, id: StatementId) -> Result<Option<Recorded<'_>>, C::Error> {
		// First whether it counts, as what a replaced one says may take longer to read.
		if self.made(id)? {
			Ok(self.state.storage().get(id)?)
		} else {
			Ok(None)
		}
	}

	fn tell_apart(&mut self, id: StatementId, _: EntityId) -> Result<StatementId, C::Error> {
		Ok(id)
	}

	fn going_by(&self, id: StatementId) -> Result<Vec<StatementId>, C::Error> {
		Ok(self.state.storage().going_by(id)?)
	}

	fn named_by(&self, id: StatementId) -> Result<StatementId, C::Error> {
		Ok(self.state.storage().named_by(id)?)
	}

	fn contains(&self, id: StatementId) -> Result<bool, C::Error> {
		Ok(self.state.storage().contains(id)? && self.made(id)?)
	}

	fn about(&self, id: StatementId) -> Result<Option<About>, C::Error> {
		let Some(about) = self.state.storage().about(id)? else {
			return Ok(None);
		};
		Ok(self.made_at(id, about.origin)?.then_some(about))
	}

	fn all(&self) -> Result<Vec<Recorded<'_>>, C::Error> {
		self.recorded(self.state.storage().all()?)
	}

	fn asserted_again(&self, id: StatementId) -> Result<Vec<Hash>, C::Error> {
		let mut again = Vec::new();
		for change in self.state.storage().asserted_again(id)? {
			if (self.holds)(ChangeId::from_hash(change))? {
				again.push(change);
			}
		}
		Ok(again)
	}

	fn superseded_at(&self, id: StatementId) -> Result<Option<Timestamp>, C::Error> {
		let storage = self.state.storage();
		match storage.about(id)? {
			Some(about) => self.held_superseded_at(id, about.entity),
			// It has not arrived, so nothing of it counts.
			None => Ok(storage.superseded_at(id)?),
		}
	}

	fn superseded_at_of(
		&self,
		id: StatementId,
		entity: EntityId,
		secret: bool,
	) -> Result<Option<Timestamp>, C::Error> {
		let storage = self.state.storage();
		// The storage tells of a statement that it holds in the one, and of others in the other.
		if storage.superseded_at(id)?.is_none()
			&& storage.superseded_at_of(id, entity, secret)?.is_none()
		{
			return Ok(None);
		}
		self.earliest_superseded(id, entity, secret)
	}

	fn is_secret(&self, id: StatementId) -> Result<bool, C::Error> {
		Ok(self.state.storage().is_secret(id)? && self.contains(id)?)
	}

	fn of_field(&self, entity: EntityId, field: &FieldName) -> Result<Vec<StatementId>, C::Error> {
		self.made_of(self.state.storage().of_field(entity, field)?)
	}

	fn of_entity(&self, entity: EntityId) -> Result<Vec<(FieldName, Vec<StatementId>)>, C::Error> {
		let mut fields = Vec::new();
		for (field, ids) in self.state.storage().of_entity(entity)? {
			let ids = self.made_of(ids)?;
			if !ids.is_empty() {
				fields.push((field, ids));
			}
		}
		Ok(fields)
	}

	fn current_of_field(
		&self,
		entity: EntityId,
		field: &FieldName,
	) -> Result<Vec<Recorded<'_>>, C::Error> {
		let storage = self.state.storage();
		let mut current = Vec::new();
		for id in storage.of_field(entity, field)? {
			if self.made(id)? && self.held_superseded_at(id, entity)?.is_none() {
				current.extend(storage.get(id)?);
			}
		}
		Ok(current)
	}

	fn current_referring_to(
		&self,
		entity: EntityId,
		field: &FieldName,
	) -> Result<Vec<Recorded<'_>>, C::Error> {
		self.current_of_recorded(self.state.storage().referring_in(entity, field)?)
	}

	fn referring_to(&self, entity: EntityId) -> Result<Vec<StatementId>, C::Error> {
		self.made_of(self.state.storage().referring_to(entity)?)
	}

	fn referring_in(
		&self,
		entity: EntityId,
		field: &FieldName,
	) -> Result<Vec<Recorded<'_>>, C::Error> {
		self.recorded(self.state.storage().referring_in(entity, field)?)
	}

	fn in_field(&self, field: &FieldName) -> Result<Vec<Recorded<'_>>, C::Error> {
		self.recorded(self.state.storage().in_field(field)?)
	}

	fn current_in_field(&self, field: &FieldName) -> Result<Vec<Recorded<'_>>, C::Error> {
		self.current_of_recorded(self.state.storage().in_field(field)?)
	}

	fn references_in(&self, field: &FieldName) -> Result<Vec<Recorded<'_>>, C::Error> {
		self.recorded(self.state.storage().references_in(field)?)
	}

	fn holding(&self, content: &Hash) -> Result<Vec<Recorded<'_>>, C::Error> {
		self.recorded(self.state.storage().holding(content)?)
	}

	fn typed(&self, name: &TypeName) -> Result<Vec<Recorded<'_>>, C::Error> {
		self.recorded(self.state.storage().typed(name)?)
	}

	fn said_of_typed(
		&self,
		name: &TypeName,
		field: &FieldName,
	) -> Result<Vec<Recorded<'_>>, C::Error> {
		let typed = self.typed(name)?;
		let entities: BTreeSet<EntityId> = typed.iter().map(|of| of.statement.entity).collect();
		let mut said = self.state.storage().said_of_typed(name, field)?;
		said.retain(|recorded| entities.contains(&recorded.statement.entity));
		self.recorded(said)
	}

	fn entities(&self) -> Result<Vec<EntityId>, C::Error> {
		let mut entities = BTreeSet::new();
		for recorded in self.current_statements()? {
			entities.insert(recorded.statement.entity);
		}
		Ok(entities.into_iter().collect())
	}

	fn put(&mut self, _: &Statement, _: Origin) -> Result<(), C::Error> {
		Ok(())
	}

	fn assert_again(&mut self, _: StatementId, _: Hash) -> Result<(), C::Error> {
		Ok(())
	}

	fn supersede(
		&mut self,
		_: Scope,
		_: impl IntoIterator<Item = StatementId>,
		_: Origin,
	) -> Result<(), C::Error> {
		Ok(())
	}

	/// What a statement replaced, as the state notes it, if one of the changes made it.
	fn replaced(&self, id: StatementId) -> Result<Vec<StatementId>, C::Error> {
		if self.contains(id)? {
			Ok(self.state.storage().replaced(id)?)
		} else {
			Ok(Vec::new())
		}
	}

	fn replaced_by(&self, id: StatementId) -> Result<Vec<StatementId>, C::Error> {
		self.made_of(self.state.storage().replaced_by(id)?)
	}

	fn note_replaced(
		&mut self,
		_: StatementId,
		_: impl IntoIterator<Item = StatementId>,
	) -> Result<(), C::Error> {
		Ok(())
	}

	fn removals(&self, id: StatementId) -> Result<Vec<Removal>, C::Error> {
		let mut removals = Vec::new();
		for removal in self.state.storage().removals(id)? {
			if self.removed(id, &removal)? {
				removals.push(removal);
			}
		}
		Ok(removals)
	}

	fn note_removed(
		&mut self,
		_: impl IntoIterator<Item = StatementId>,
		_: Removal,
	) -> Result<(), C::Error> {
		Ok(())
	}
}
