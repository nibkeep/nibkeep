//! What a [`State`](crate::State) is kept in: its statements, which are superseded, and the
//! indexes that find them. The state's logic works on these lookups alone, so that the same
//! logic answers from memory and from a file on disk ([technical design: the state file]).
//!
//! [technical design: the state file]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#75-the-state-file

mod kept;

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;

use nibkeep_base::small::{SmallMap, SmallSet};
use nibkeep_base::{EntityId, Hash, StatementId};
use nibkeep_time::Timestamp;

pub use self::kept::Kept;
use crate::{FieldName, Statement, TypeName, Value, fields};

/// When a statement was first recorded, and by which change.
///
/// Origins order by when they count from, then by when a purge stated them again, if one
/// did, and then by the change's hash: of several origins of one statement, the first
/// counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Origin {
	/// When it counts from, in deciding which value was written last: the time of the
	/// change that asserted it, also when a purge stated it again.
	pub at: Timestamp,
	/// When a purge stated it again, if it came that way: it shows from then on, and its
	/// change is the purge's.
	pub restated: Option<Timestamp>,
	/// The hash of the change that asserted it, if it came in a change.
	pub change: Option<Hash>,
}

impl Origin {
	/// A statement recorded at `at` by the change whose hash is `change`.
	#[must_use]
	pub const fn new(at: Timestamp, change: Option<Hash>) -> Self {
		Self {
			at,
			restated: None,
			change,
		}
	}

	/// A statement that a purge, the change whose hash is `change`, made at `purge`, stated
	/// again from a change made at `at`: it counts from `at`, and shows from `purge` on.
	#[must_use]
	pub const fn restated(at: Timestamp, purge: Timestamp, change: Option<Hash>) -> Self {
		Self {
			at,
			restated: Some(purge),
			change,
		}
	}

	/// When the statement shows from: when it was restated, if it was, or else when it was
	/// recorded.
	#[must_use]
	pub fn shown(&self) -> Timestamp {
		self.restated.unwrap_or(self.at)
	}
}

/// A retraction that took a statement away: when it shows from, what it could supersede, and
/// the change it came in. A value edited apart from its removal is in conflict with it
/// ([data model: current values]).
///
/// [data model: current values]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/model.md#6-current-values
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Removal {
	/// When it shows from.
	pub at: Timestamp,
	/// Which of the statements whose IDs it named it supersedes.
	pub scope: Scope,
	/// The hash of the change it came in, if it came in a change.
	pub change: Option<Hash>,
}

/// A statement, with the system time it was first recorded at, and the change that first
/// asserted it: borrowed from storage in memory, or read from storage on disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recorded<'a> {
	/// The statement.
	pub statement: Cow<'a, Statement>,
	/// When it was first recorded.
	pub at: Timestamp,
	/// When a purge stated it again, if it came that way: see [`Origin::restated`].
	pub restated: Option<Timestamp>,
	/// The hash of the change that first asserted it, if it came in a change.
	pub change: Option<Hash>,
}

impl Recorded<'_> {
	/// When and by which change it was recorded.
	#[must_use]
	pub const fn origin(&self) -> Origin {
		Origin {
			at: self.at,
			restated: self.restated,
			change: self.change,
		}
	}

	const fn from_origin(statement: Cow<'_, Statement>, origin: Origin) -> Recorded<'_> {
		Recorded {
			statement,
			at: origin.at,
			restated: origin.restated,
			change: origin.change,
		}
	}
}

/// What a statement is about and where it came from, without what it says: what a storage
/// tells of a statement that was replaced without reading its content, which it may keep
/// elsewhere.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct About {
	/// The entity that the statement describes.
	pub entity: EntityId,
	/// The field that it gives a value of.
	pub field: FieldName,
	/// The entity that its value refers to, if it refers to one.
	pub reference: Option<EntityId>,
	/// When and by which change it was recorded.
	pub origin: Origin,
}

impl From<&Recorded<'_>> for About {
	fn from(recorded: &Recorded<'_>) -> Self {
		let statement = &recorded.statement;
		Self {
			entity: statement.entity,
			field: statement.field.clone(),
			reference: statement.value.as_reference(),
			origin: recorded.origin(),
		}
	}
}

/// A statement that a storage holds, with all that tells whether it counts, as
/// [`Statements::whole`] reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Held<'a> {
	/// Its ID.
	pub id: StatementId,
	/// What it is about, with when and by which change it was recorded.
	pub about: About,
	/// The statement itself, unless something superseded it, be it later than the day that is
	/// looked at, and its content is kept elsewhere: then [`Statements::get`] reads it.
	pub statement: Option<Cow<'a, Statement>>,
	/// When it was first superseded, as [`Statements::superseded_at`] tells it.
	pub superseded: Option<Timestamp>,
	/// The other changes that asserted it, as [`Statements::asserted_again`] tells them.
	pub asserted_again: Vec<Hash>,
	/// Whether it is a secret one, as [`Statements::is_secret`] tells it.
	pub is_secret: bool,
}

/// The ID that a statement of `entity` goes by where statements of other entities have its ID
/// too: of both, so that every replica that holds the same statements gives it the same. Its
/// version is one that no program gives an ID ([`is_told_apart`]).
#[must_use]
pub fn told_apart(id: StatementId, entity: EntityId) -> StatementId {
	let mut both = b"NibKeep statement of an entity".to_vec();
	both.extend_from_slice(id.as_bytes());
	both.extend_from_slice(entity.as_bytes());
	let mut own = [0; 16];
	own.copy_from_slice(&Hash::of(&both).digest()[..16]);
	own[6] |= 0xF0;
	own[8] = own[8] & 0x3F | 0x80;
	StatementId::from_bytes(own)
}

/// Whether an ID has the form of those that [`told_apart`] makes. An operation that asserts a
/// statement under one, as only a faulty replica does, does nothing, and one that names such an
/// ID names none ([`State::apply`](crate::State::apply)).
#[must_use]
pub fn is_told_apart(id: StatementId) -> bool {
	id.as_bytes()[6] >> 4 == 0xF
}

/// The storage of a state's statements. Operations name statements by their IDs, and what they
/// name counts for the entity that they name: [`Statements::supersede`],
/// [`Statements::note_removed`] and what [`Statements::note_replaced`] notes take those IDs.
/// Every other method takes and gives the IDs that the statements go by here, which are the
/// same but where statements of several entities share one ([`Statements::tell_apart`]).
///
/// Reading and writing may fail where the storage is
/// on disk: [`Statements::Error`] says why, and is [`Infallible`] in memory.
pub trait Statements {
	/// Why reading or writing failed.
	type Error: std::fmt::Debug;

	/// The statement with this ID, current or superseded.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn get(&self, id: StatementId) -> Result<Option<Recorded<'_>>, Self::Error>;

	/// Whether there is a statement with this ID, current or superseded.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn contains(&self, id: StatementId) -> Result<bool, Self::Error> {
		Ok(self.get(id)?.is_some())
	}

	/// What the statement with this ID is about and where it came from, current or superseded.
	/// A storage that can tell it without reading the statement's value says so.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn about(&self, id: StatementId) -> Result<Option<About>, Self::Error> {
		Ok(self.get(id)?.as_ref().map(About::from))
	}

	/// The statement with this ID that [`Statements::put`] wrote, which a statement asserted
	/// again is compared with. Storage in layers answers from the layer it writes to.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn written(&self, id: StatementId) -> Result<Option<Recorded<'_>>, Self::Error> {
		self.get(id)
	}

	/// The ID that the statement of `entity` with the ID `id` goes by here, asked before it is
	/// put: `id` itself, or, where statements of several entities have that one ID, which only
	/// a faulty replica makes, one of its own for each ([`told_apart`]). A statement held under
	/// that ID that is of another entity goes by its own from then on. So no statement hides
	/// one of another entity, whoever wrote them, and whichever came first.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read or written.
	fn tell_apart(&mut self, id: StatementId, entity: EntityId)
	-> Result<StatementId, Self::Error>;

	/// The IDs that the statements go by here that operations name by `id`: that one, or, where
	/// [`Statements::tell_apart`] told several apart, those of their own.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn going_by(&self, id: StatementId) -> Result<Vec<StatementId>, Self::Error>;

	/// The ID that operations name the statement by which goes by `id` here: another only where
	/// [`Statements::tell_apart`] told several apart.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn named_by(&self, id: StatementId) -> Result<StatementId, Self::Error>;

	/// The ID that the statement of `entity` goes by here that operations name by `id`, if it
	/// is held; `id` where it is not.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn goes_by(&self, id: StatementId, entity: EntityId) -> Result<StatementId, Self::Error> {
		let going = self.going_by(id)?;
		if going == [id] {
			return Ok(id);
		}
		let own = told_apart(id, entity);
		Ok(if going.contains(&own) { own } else { id })
	}

	/// Every statement, current or superseded, ordered by ID.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn all(&self) -> Result<Vec<Recorded<'_>>, Self::Error>;

	/// The hashes of the changes that asserted a statement with this ID besides the one that
	/// the statement held is recorded by, ordered by hash: those that
	/// [`Statements::assert_again`] noted.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn asserted_again(&self, id: StatementId) -> Result<Vec<Hash>, Self::Error>;

	/// Whether an operation superseded the statement with this ID, which may not have
	/// arrived.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn is_superseded(&self, id: StatementId) -> Result<bool, Self::Error> {
		Ok(self.superseded_at(id)?.is_some())
	}

	/// When an operation first superseded the statement with this ID, if one did: of a
	/// statement that the storage holds, an operation about its entity, a retraction of the
	/// earlier form, which names none, and, of a secret one, a retraction of secret
	/// statements; of one it does not hold, any operation.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn superseded_at(&self, id: StatementId) -> Result<Option<Timestamp>, Self::Error>;

	/// When an operation first superseded the statement with this ID as a statement of
	/// `entity`, secret or not, if one did: an operation about that entity, a retraction of
	/// the earlier form, which names none, and, if `secret`, a retraction of secret
	/// statements. For a statement held apart from the storage, such as a secret statement
	/// opened beside it, or one written over it.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn superseded_at_of(
		&self,
		id: StatementId,
		entity: EntityId,
		secret: bool,
	) -> Result<Option<Timestamp>, Self::Error>;

	/// Whether the statement with this ID that the storage shows is a secret one, opened
	/// apart from the ordinary statements, which a retraction of secret statements
	/// supersedes.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn is_secret(&self, id: StatementId) -> Result<bool, Self::Error> {
		let _ = id;
		Ok(false)
	}

	/// The statements of an entity's field, current or superseded, ordered by ID.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn of_field(
		&self,
		entity: EntityId,
		field: &FieldName,
	) -> Result<Vec<StatementId>, Self::Error>;

	/// How many statements of an entity's field are current. A storage that can count them
	/// at once says so.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn count_current(&self, entity: EntityId, field: &FieldName) -> Result<usize, Self::Error> {
		count_current_one_by_one(self, entity, field)
	}

	/// Whether a current statement of an entity's field replaced others, as
	/// [`Statements::replaced`] tells: whether a value of the field has a history, without
	/// which values neither merge nor clash. A storage that can tell it at once says so.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn has_history(&self, entity: EntityId, field: &FieldName) -> Result<bool, Self::Error> {
		has_history_one_by_one(self, entity, field)
	}

	/// The fields of an entity that have statements, current or superseded, each with them,
	/// ordered by field and by ID.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn of_entity(
		&self,
		entity: EntityId,
	) -> Result<Vec<(FieldName, Vec<StatementId>)>, Self::Error>;

	/// Every statement of an entity, current or superseded, ordered by ID, with all that tells
	/// whether it counts, but not always what a superseded one says ([`Held::statement`]). A
	/// storage that can read them at once says so.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn whole(&self, entity: EntityId) -> Result<Vec<Held<'_>>, Self::Error> {
		let mut whole = Vec::new();
		for (_, ids) in self.of_entity(entity)? {
			for id in ids {
				let Some(about) = self.about(id)? else {
					continue;
				};
				let superseded = self.superseded_at(id)?;
				let statement = match superseded {
					None => self.get(id)?.map(|recorded| recorded.statement),
					Some(_) => None,
				};
				whole.push(Held {
					id,
					about,
					statement,
					superseded,
					asserted_again: self.asserted_again(id)?,
					is_secret: self.is_secret(id)?,
				});
			}
		}
		whole.sort_by_key(|held| held.id);
		Ok(whole)
	}

	/// The fields of an entity that have current statements, ordered by name. A storage that
	/// can read them at once says so.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn current_fields(&self, entity: EntityId) -> Result<Vec<FieldName>, Self::Error> {
		let mut fields = Vec::new();
		for (field, ids) in self.of_entity(entity)? {
			for id in ids {
				if !self.is_superseded(id)? {
					fields.push(field);
					break;
				}
			}
		}
		Ok(fields)
	}

	/// The statements whose values refer to an entity, current or superseded, ordered by
	/// ID.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn referring_to(&self, entity: EntityId) -> Result<Vec<StatementId>, Self::Error>;

	/// The statements of a field whose values refer to an entity, current or superseded,
	/// ordered by ID. A storage that can find them without looking at those of other fields
	/// says so.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn referring_in(
		&self,
		entity: EntityId,
		field: &FieldName,
	) -> Result<Vec<Recorded<'_>>, Self::Error> {
		let mut referring = Vec::new();
		for id in self.referring_to(entity)? {
			let recorded = self.get(id)?;
			referring.extend(recorded.filter(|recorded| recorded.statement.field == *field));
		}
		Ok(referring)
	}

	/// Whether [`Statements::referring_in`] finds any. A storage that can tell without finding
	/// them all says so.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn is_referred_to_in(&self, entity: EntityId, field: &FieldName) -> Result<bool, Self::Error> {
		Ok(!self.referring_in(entity, field)?.is_empty())
	}

	/// The current statements of an entity's field, ordered by ID: those of
	/// [`Statements::of_field`] that are not superseded. A storage that can read them at once
	/// says so.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn current_of_field(
		&self,
		entity: EntityId,
		field: &FieldName,
	) -> Result<Vec<Recorded<'_>>, Self::Error> {
		let ids = self.of_field(entity, field)?;
		self.current_of(ids, |_| true)
	}

	/// The current statements of an entity, of every field, ordered by ID. A storage that can
	/// read them at once says so.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn current_of_entity(&self, entity: EntityId) -> Result<Vec<Recorded<'_>>, Self::Error> {
		let mut current = Vec::new();
		for (field, _) in self.of_entity(entity)? {
			current.extend(self.current_of_field(entity, &field)?);
		}
		current.sort_by_key(|recorded| recorded.statement.id);
		Ok(current)
	}

	/// The current statements of a field whose values refer to an entity, ordered by ID:
	/// those of [`Statements::referring_to`] of the field that are not superseded. A storage
	/// that can read them at once says so.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn current_referring_to(
		&self,
		entity: EntityId,
		field: &FieldName,
	) -> Result<Vec<Recorded<'_>>, Self::Error> {
		let ids = self.referring_to(entity)?;
		self.current_of(ids, |statement| statement.field == *field)
	}

	/// Of these statements, those that are not superseded and that `wanted` keeps, read.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn current_of(
		&self,
		ids: Vec<StatementId>,
		wanted: impl Fn(&Statement) -> bool,
	) -> Result<Vec<Recorded<'_>>, Self::Error> {
		let mut current = Vec::new();
		for id in ids {
			if self.is_superseded(id)? {
				continue;
			}
			if let Some(recorded) = self.get(id)?
				&& wanted(&recorded.statement)
			{
				current.push(recorded);
			}
		}
		Ok(current)
	}

	/// The current statements, ordered by ID. A storage that can read them at once says so.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn current_statements(&self) -> Result<Vec<Recorded<'_>>, Self::Error> {
		let mut current = Vec::new();
		for recorded in self.all()? {
			if !self.is_superseded(recorded.statement.id)? {
				current.push(recorded);
			}
		}
		Ok(current)
	}

	/// The current statements of a field, of every entity, ordered by ID. A storage that can
	/// read them at once says so.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn current_in_field(&self, field: &FieldName) -> Result<Vec<Recorded<'_>>, Self::Error> {
		let mut current = Vec::new();
		for recorded in self.all()? {
			if recorded.statement.field == *field && !self.is_superseded(recorded.statement.id)? {
				current.push(recorded);
			}
		}
		Ok(current)
	}

	/// The statements of a field, of every entity, current or superseded, ordered by ID. A
	/// storage that can read them at once says so.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn in_field(&self, field: &FieldName) -> Result<Vec<Recorded<'_>>, Self::Error> {
		let mut all = self.all()?;
		all.retain(|recorded| recorded.statement.field == *field);
		Ok(all)
	}

	/// The statements of a field whose values refer to an entity, of every entity, current or
	/// superseded, ordered by ID. A storage that can find them without looking at the other
	/// statements says so.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn references_in(&self, field: &FieldName) -> Result<Vec<Recorded<'_>>, Self::Error> {
		let mut references = self.in_field(field)?;
		references.retain(|recorded| recorded.statement.value.as_reference().is_some());
		Ok(references)
	}

	/// The statements whose value is this content, whatever length they give it, of every entity
	/// and field, current or superseded, ordered by ID. A storage that can find them without
	/// reading the others says so.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn holding(&self, content: &Hash) -> Result<Vec<Recorded<'_>>, Self::Error> {
		let mut holding = self.all()?;
		holding.retain(|recorded| is_content(&recorded.statement, content));
		Ok(holding)
	}

	/// The statements that give an entity this type, current or superseded, ordered by ID. A
	/// storage that can find them without reading those of other types says so.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn typed(&self, name: &TypeName) -> Result<Vec<Recorded<'_>>, Self::Error> {
		let mut typed = self.in_field(&fields::TYPE)?;
		typed.retain(|recorded| is_typed(&recorded.statement, name));
		Ok(typed)
	}

	/// The statements of a field, current or superseded, of every entity that a statement,
	/// current or superseded, gives this type, ordered by ID. A storage that can read them at
	/// once says so.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn said_of_typed(
		&self,
		name: &TypeName,
		field: &FieldName,
	) -> Result<Vec<Recorded<'_>>, Self::Error> {
		said_of_typed_one_by_one(self, name, field)
	}

	/// The current statements of these fields of the entities from `first` to `last`, both
	/// included, ordered by ID: what a part of a space says of them, read at once, so that a
	/// space is read part by part, each small enough to sit in memory. A storage that can read
	/// them at once says so.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn current_in_range(
		&self,
		first: EntityId,
		last: EntityId,
		fields: &[FieldName],
	) -> Result<Vec<Recorded<'_>>, Self::Error> {
		let mut current = Vec::new();
		for recorded in self.all()? {
			let statement = &recorded.statement;
			if (first..=last).contains(&statement.entity)
				&& fields.contains(&statement.field)
				&& !self.is_superseded(statement.id)?
			{
				current.push(recorded);
			}
		}
		Ok(current)
	}

	/// The entities that current statements describe, ordered by ID.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn entities(&self) -> Result<Vec<EntityId>, Self::Error>;

	/// The entities that any statement describes, current or superseded, ordered by ID:
	/// every entity whose history the storage holds. A storage that can read them at once
	/// says so.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn described(&self) -> Result<Vec<EntityId>, Self::Error> {
		let entities: BTreeSet<EntityId> = self
			.all()?
			.iter()
			.map(|recorded| recorded.statement.entity)
			.collect();
		Ok(entities.into_iter().collect())
	}

	/// The names of the fields that any statement has, current or superseded, ordered. A
	/// storage that can read them at once says so: it may then name others too, such as one that
	/// a statement had before another with its ID took its place, which only a faulty replica
	/// makes.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn field_names(&self) -> Result<Vec<FieldName>, Self::Error> {
		let fields: BTreeSet<FieldName> = self
			.all()?
			.iter()
			.map(|recorded| recorded.statement.field.clone())
			.collect();
		Ok(fields.into_iter().collect())
	}

	/// Keeps a statement, recorded as `origin` says, in place of any with its ID, and
	/// indexes it.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be written.
	fn put(&mut self, statement: &Statement, origin: Origin) -> Result<(), Self::Error>;

	/// Notes that the change whose hash is `change` asserted a statement with this ID too,
	/// besides the one that the statement held is recorded by: the same statement, as two
	/// devices that run one migration at once both do ([technical design: migrations]), or
	/// another, which only a faulty replica writes. A purge of the ID takes every such
	/// change.
	///
	/// [technical design: migrations]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#57-migrations
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be written.
	fn assert_again(&mut self, id: StatementId, change: Hash) -> Result<(), Self::Error>;

	/// An empty storage of the same kind, if making one costs next to nothing, as in memory;
	/// `None` otherwise, such as for a file, which its owner makes anew. A log builds its
	/// state again in it after a purge.
	#[must_use]
	fn empty_like(&self) -> Option<Self>
	where
		Self: Sized,
	{
		None
	}

	/// Notes that an operation superseded statements, whether or not they have arrived: those
	/// that `scope` covers are superseded from when the operation shows, as its origin `by`
	/// says ([`Origin::shown`]), unless an operation superseded them earlier.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be written.
	fn supersede(
		&mut self,
		scope: Scope,
		ids: impl IntoIterator<Item = StatementId>,
		by: Origin,
	) -> Result<(), Self::Error>;

	/// The statements that the statement with this ID replaced, of any entity, whether or not
	/// they have arrived, ordered by ID: those that [`Statements::note_replaced`] noted, the
	/// edges of the statements' history ([`History`](crate::History)).
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn replaced(&self, id: StatementId) -> Result<Vec<StatementId>, Self::Error>;

	/// The statements that replaced the statement with this ID, whether or not they have
	/// arrived, ordered by ID: those whose [`Statements::replaced`] name it.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn replaced_by(&self, id: StatementId) -> Result<Vec<StatementId>, Self::Error>;

	/// Notes that the statement with this ID replaced the statements `replaced`, whether or
	/// not either has arrived: those its assertion superseded, or, of a secret statement,
	/// those that its seal names. Notes add up, whatever order they come in.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be written.
	fn note_replaced(
		&mut self,
		id: StatementId,
		replaced: impl IntoIterator<Item = StatementId>,
	) -> Result<(), Self::Error>;

	/// The retractions that named the statement with this ID, whether or not it has arrived,
	/// in order: those that [`Statements::note_removed`] noted.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn removals(&self, id: StatementId) -> Result<Vec<Removal>, Self::Error>;

	/// Notes that a retraction named the statements `ids`, whether or not they have arrived.
	/// Notes add up, whatever order they come in.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be written.
	fn note_removed(
		&mut self,
		ids: impl IntoIterator<Item = StatementId>,
		removal: Removal,
	) -> Result<(), Self::Error>;

	/// The statements of an entity's field that a retraction took away, whether another
	/// replaced them too or not, ordered by ID: those of which one of the
	/// [`Statements::removals`] can supersede them. A storage that can find them at once says
	/// so.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn removed_of_field(
		&self,
		entity: EntityId,
		field: &FieldName,
	) -> Result<Vec<StatementId>, Self::Error> {
		let mut removed = Vec::new();
		for id in self.of_field(entity, field)? {
			let secret = self.is_secret(id)?;
			let mut removals = self.removals(id)?.into_iter();
			if removals.any(|removal| removal.scope.covers(Some(entity), secret)) {
				removed.push(id);
			}
		}
		Ok(removed)
	}

	/// Whether a retraction may have taken away a statement of an entity's field that another
	/// statement replaced: `false` only if none did, and then no value of the field was edited
	/// apart from its removal, which is told without reading the field's history. A storage
	/// that can tell it at once says so.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	fn may_have_removed_edited(
		&self,
		entity: EntityId,
		field: &FieldName,
	) -> Result<bool, Self::Error> {
		Ok(!self.removed_of_field(entity, field)?.is_empty())
	}
}

/// Whether a statement gives its entity a type.
fn is_typed(statement: &Statement, name: &TypeName) -> bool {
	statement.field == fields::TYPE && statement.value.as_text() == Some(name.as_str())
}

/// [`Statements::said_of_typed`], by looking at each entity of the type in turn.
fn said_of_typed_one_by_one<'a, S: Statements + ?Sized>(
	storage: &'a S,
	name: &TypeName,
	field: &FieldName,
) -> Result<Vec<Recorded<'a>>, S::Error> {
	let typed = storage.typed(name)?;
	let entities: BTreeSet<EntityId> = typed.iter().map(|of| of.statement.entity).collect();
	let mut said = Vec::new();
	for entity in entities {
		for id in storage.of_field(entity, field)? {
			said.extend(storage.get(id)?);
		}
	}
	said.sort_by_key(|recorded| recorded.statement.id);
	Ok(said)
}

/// Whether the value of a statement is this content, whatever length it gives it.
fn is_content(statement: &Statement, content: &Hash) -> bool {
	matches!(&statement.value, Value::Blob { hash, .. } if hash == content)
}

/// [`Statements::count_current`], by looking at each statement of the field in turn.
fn count_current_one_by_one<S: Statements + ?Sized>(
	storage: &S,
	entity: EntityId,
	field: &FieldName,
) -> Result<usize, S::Error> {
	let mut current = 0;
	for id in storage.of_field(entity, field)? {
		if !storage.is_superseded(id)? {
			current += 1;
		}
	}
	Ok(current)
}

/// [`Statements::has_history`], by looking at each statement of the field in turn: first
/// at what it replaced, which most statements tell quickly, being nothing.
fn has_history_one_by_one<S: Statements + ?Sized>(
	storage: &S,
	entity: EntityId,
	field: &FieldName,
) -> Result<bool, S::Error> {
	for id in storage.of_field(entity, field)? {
		if !storage.replaced(id)?.is_empty() && !storage.is_superseded(id)? {
			return Ok(true);
		}
	}
	Ok(false)
}

/// Which of the statements whose IDs an operation names it supersedes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Scope {
	/// Those of one entity, as an operation that names its entity supersedes.
	Entity(EntityId),
	/// Those of any entity, as an operation of the earlier form supersedes.
	Any,
	/// Secret statements alone, of any entity, as a retraction of secret statements
	/// supersedes: an ordinary statement with one of their IDs stays.
	Secret,
}

impl Scope {
	/// What an operation that names `entity` supersedes, or, with `None`, one of the earlier
	/// form, which names none.
	#[must_use]
	pub fn named(entity: Option<EntityId>) -> Self {
		entity.map_or(Self::Any, Self::Entity)
	}

	/// Whether it supersedes a statement of `entity`, secret or not, or, with `None`, a
	/// statement whose entity is not known, which an operation of any scope may supersede.
	#[must_use]
	pub fn covers(self, entity: Option<EntityId>, secret: bool) -> bool {
		match (self, entity) {
			(_, None) | (Self::Any, _) => true,
			(Self::Entity(named), Some(entity)) => named == entity,
			(Self::Secret, Some(_)) => secret,
		}
	}
}

/// The operations that superseded a statement: the earliest time of each scope.
pub type Supersessions = SmallMap<Scope, Timestamp>;

/// The earliest of `supersessions` that supersede a statement of `entity`, secret or not,
/// or, with `None`, a statement whose entity is not known, which any may.
#[must_use]
pub fn earliest(
	supersessions: &Supersessions,
	entity: Option<EntityId>,
	secret: bool,
) -> Option<Timestamp> {
	supersessions
		.iter()
		.filter(|(scope, _)| scope.covers(entity, secret))
		.map(|(_, at)| *at)
		.min()
}

/// A state's storage in memory.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Memory {
	/// Every statement asserted so far, with when and by which change it was first
	/// recorded.
	statements: BTreeMap<StatementId, (Statement, Origin)>,
	/// The operations that supersede statements, including some that may not have arrived
	/// yet: for each, the earliest time of each scope. Whether a statement is superseded
	/// follows from them and from its entity, whatever arrived first. Those it holds are
	/// ordinary statements, which a retraction of secret statements does not supersede.
	superseded: BTreeMap<StatementId, Supersessions>,
	/// The statements of each field of each entity. Entities have few fields, and fields
	/// few statements, so these are small sets.
	by_entity: BTreeMap<EntityId, SmallMap<FieldName, SmallSet<StatementId>>>,
	/// The statements whose values refer to each entity.
	by_reference: BTreeMap<EntityId, SmallSet<StatementId>>,
	/// The changes that asserted each statement besides the one it is recorded by.
	again: BTreeMap<StatementId, BTreeSet<Hash>>,
	/// The statements that each statement replaced, of those that replaced any.
	replaced: BTreeMap<StatementId, BTreeSet<StatementId>>,
	/// The statements that replaced each statement, of those that any replaced: the same
	/// notes, from the other end.
	replaced_by: BTreeMap<StatementId, BTreeSet<StatementId>>,
	/// The retractions that named each statement, of those that any named.
	removals: BTreeMap<StatementId, BTreeSet<Removal>>,
	/// The IDs that statements of several entities have, with those entities.
	shared: BTreeMap<StatementId, BTreeSet<EntityId>>,
	/// The ID that operations name each statement by that goes by one of its own.
	named: BTreeMap<StatementId, StatementId>,
}

impl Memory {
	/// When an operation first superseded a statement, as [`Statements::superseded_at`]
	/// says. `None` for an ID that several share, which no statement goes by.
	fn superseded_time(&self, id: StatementId) -> Option<Timestamp> {
		if self.shared.contains_key(&id) {
			return None;
		}
		let supersessions = self.superseded.get(&self.named(id))?;
		earliest(
			supersessions,
			self.statements
				.get(&id)
				.map(|(statement, _)| statement.entity),
			false,
		)
	}

	fn index(&mut self, statement: &Statement) {
		self.by_entity
			.entry(statement.entity)
			.or_default()
			.get_or_insert_with(statement.field.clone(), SmallSet::new)
			.insert(statement.id);
		if let Some(target) = statement.value.as_reference() {
			self.by_reference
				.entry(target)
				.or_default()
				.insert(statement.id);
		}
	}

	/// Removes a statement from the indexes, together with entries left empty, so that the
	/// storage does not depend on what arrived first.
	fn unindex(&mut self, statement: &Statement) {
		if let Some(entity_fields) = self.by_entity.get_mut(&statement.entity) {
			if let Some(ids) = entity_fields.get_mut(&statement.field) {
				ids.remove(&statement.id);
				if ids.is_empty() {
					entity_fields.remove(&statement.field);
				}
			}
			if entity_fields.is_empty() {
				self.by_entity.remove(&statement.entity);
			}
		}
		if let Some(target) = statement.value.as_reference()
			&& let Some(ids) = self.by_reference.get_mut(&target)
		{
			ids.remove(&statement.id);
			if ids.is_empty() {
				self.by_reference.remove(&target);
			}
		}
	}

	/// The ID that operations name the statement by that goes by `id`.
	fn named(&self, id: StatementId) -> StatementId {
		self.named.get(&id).copied().unwrap_or(id)
	}

	/// The ID that a statement with the ID `id` goes by which a statement of `entity` names.
	fn of_entity_named(&self, id: StatementId, entity: EntityId) -> StatementId {
		let is_shared = (self.shared.get(&id)).is_some_and(|entities| entities.contains(&entity));
		if is_shared {
			told_apart(id, entity)
		} else {
			id
		}
	}

	/// Has the statement of `entity` with the ID `id` go by one of its own, whether it is held
	/// or to come.
	fn go_apart(&mut self, id: StatementId, entity: EntityId) -> StatementId {
		let own = told_apart(id, entity);
		self.shared.entry(id).or_default().insert(entity);
		self.named.insert(own, id);
		if (self.statements.get(&id)).is_none_or(|(held, _)| held.entity != entity) {
			return own;
		}
		if let Some((mut held, origin)) = self.statements.remove(&id) {
			self.unindex(&held);
			held.id = own;
			self.index(&held);
			self.statements.insert(own, (held, origin));
		}
		if let Some(again) = self.again.remove(&id) {
			self.again.insert(own, again);
		}
		if let Some(replaced) = self.replaced.remove(&id) {
			for before in &replaced {
				let later = self.replaced_by.entry(*before).or_default();
				later.remove(&id);
				later.insert(own);
			}
			self.replaced.insert(own, replaced);
		}
		own
	}

	/// Forgets every statement, keeping nothing.
	pub fn clear(&mut self) {
		*self = Self::default();
	}

	/// Keeps a statement, as [`Statements::put`] does, without copying it.
	pub fn insert(&mut self, statement: Statement, origin: Origin) {
		if let Some((old, _)) = self.statements.remove(&statement.id) {
			self.unindex(&old);
		}
		self.index(&statement);
		self.statements.insert(statement.id, (statement, origin));
	}
}

impl Statements for Memory {
	type Error = Infallible;

	fn empty_like(&self) -> Option<Self> {
		Some(Self::default())
	}

	fn get(&self, id: StatementId) -> Result<Option<Recorded<'_>>, Infallible> {
		Ok(self
			.statements
			.get(&id)
			.map(|(statement, origin)| Recorded::from_origin(Cow::Borrowed(statement), *origin)))
	}

	fn all(&self) -> Result<Vec<Recorded<'_>>, Infallible> {
		Ok(self
			.statements
			.values()
			.map(|(statement, origin)| Recorded::from_origin(Cow::Borrowed(statement), *origin))
			.collect())
	}

	fn contains(&self, id: StatementId) -> Result<bool, Infallible> {
		Ok(self.statements.contains_key(&id))
	}

	fn asserted_again(&self, id: StatementId) -> Result<Vec<Hash>, Infallible> {
		Ok(self
			.again
			.get(&id)
			.map_or_else(Vec::new, |changes| changes.iter().copied().collect()))
	}

	fn superseded_at(&self, id: StatementId) -> Result<Option<Timestamp>, Infallible> {
		Ok(self.superseded_time(id))
	}

	fn tell_apart(&mut self, id: StatementId, entity: EntityId) -> Result<StatementId, Infallible> {
		let other = (self.statements.get(&id))
			.map(|(held, _)| held.entity)
			.filter(|held| *held != entity);
		if let Some(other) = other {
			self.go_apart(id, other);
		}
		Ok(if self.shared.contains_key(&id) {
			self.go_apart(id, entity)
		} else {
			id
		})
	}

	fn going_by(&self, id: StatementId) -> Result<Vec<StatementId>, Infallible> {
		Ok(match self.shared.get(&id) {
			Some(entities) => (entities.iter())
				.map(|entity| told_apart(id, *entity))
				.collect(),
			None => vec![id],
		})
	}

	fn named_by(&self, id: StatementId) -> Result<StatementId, Infallible> {
		Ok(self.named(id))
	}

	fn superseded_at_of(
		&self,
		id: StatementId,
		entity: EntityId,
		secret: bool,
	) -> Result<Option<Timestamp>, Infallible> {
		Ok(self
			.superseded
			.get(&self.named(id))
			.and_then(|supersessions| earliest(supersessions, Some(entity), secret)))
	}

	fn of_field(
		&self,
		entity: EntityId,
		field: &FieldName,
	) -> Result<Vec<StatementId>, Infallible> {
		Ok(self
			.by_entity
			.get(&entity)
			.and_then(|fields| fields.get(field))
			.into_iter()
			.flatten()
			.copied()
			.collect())
	}

	fn of_entity(
		&self,
		entity: EntityId,
	) -> Result<Vec<(FieldName, Vec<StatementId>)>, Infallible> {
		Ok(self
			.by_entity
			.get(&entity)
			.into_iter()
			.flatten()
			.map(|(field, ids)| (field.clone(), ids.iter().copied().collect()))
			.collect())
	}

	fn current_in_range(
		&self,
		first: EntityId,
		last: EntityId,
		fields: &[FieldName],
	) -> Result<Vec<Recorded<'_>>, Infallible> {
		let mut current = Vec::new();
		// A range that ends before it begins holds nothing.
		if first > last {
			return Ok(current);
		}
		for (_, of_entity) in self.by_entity.range(first..=last) {
			for (field, ids) in of_entity {
				if !fields.contains(field) {
					continue;
				}
				for id in ids {
					if self.superseded_time(*id).is_none()
						&& let Some((statement, origin)) = self.statements.get(id)
					{
						current.push(Recorded::from_origin(Cow::Borrowed(statement), *origin));
					}
				}
			}
		}
		current.sort_by_key(|recorded| recorded.statement.id);
		Ok(current)
	}

	fn referring_to(&self, entity: EntityId) -> Result<Vec<StatementId>, Infallible> {
		Ok(self
			.by_reference
			.get(&entity)
			.into_iter()
			.flatten()
			.copied()
			.collect())
	}

	fn entities(&self) -> Result<Vec<EntityId>, Infallible> {
		Ok(self
			.by_entity
			.iter()
			.filter(|(_, fields)| {
				fields
					.iter()
					.flat_map(|(_, ids)| ids.iter())
					.any(|id| self.superseded_time(*id).is_none())
			})
			.map(|(&entity, _)| entity)
			.collect())
	}

	fn described(&self) -> Result<Vec<EntityId>, Infallible> {
		Ok(self.by_entity.keys().copied().collect())
	}

	fn put(&mut self, statement: &Statement, origin: Origin) -> Result<(), Infallible> {
		self.insert(statement.clone(), origin);
		Ok(())
	}

	fn assert_again(&mut self, id: StatementId, change: Hash) -> Result<(), Infallible> {
		self.again.entry(id).or_default().insert(change);
		Ok(())
	}

	fn supersede(
		&mut self,
		scope: Scope,
		ids: impl IntoIterator<Item = StatementId>,
		by: Origin,
	) -> Result<(), Infallible> {
		let at = by.shown();
		for id in ids {
			let supersessions = self.superseded.entry(id).or_default();
			match supersessions.get_mut(&scope) {
				Some(first) => *first = (*first).min(at),
				None => {
					supersessions.insert(scope, at);
				}
			}
		}
		Ok(())
	}

	fn replaced(&self, id: StatementId) -> Result<Vec<StatementId>, Infallible> {
		let Some(replaced) = self.replaced.get(&id) else {
			return Ok(Vec::new());
		};
		if self.shared.is_empty() {
			return Ok(replaced.iter().copied().collect());
		}
		let entity = self.statements.get(&id).map(|(held, _)| held.entity);
		let goes_by = |before: &StatementId| {
			entity.map_or(*before, |entity| self.of_entity_named(*before, entity))
		};
		let replaced: BTreeSet<StatementId> = replaced.iter().map(goes_by).collect();
		Ok(replaced.into_iter().collect())
	}

	fn replaced_by(&self, id: StatementId) -> Result<Vec<StatementId>, Infallible> {
		let named = self.named(id);
		let Some(later) = self.replaced_by.get(&named) else {
			return Ok(Vec::new());
		};
		if named == id {
			return Ok(later.iter().copied().collect());
		}
		// One that names an ID that several share means that of its own entity.
		let entity = |id: &StatementId| self.statements.get(id).map(|(held, _)| held.entity);
		let own = entity(&id);
		Ok((later.iter().copied())
			.filter(|later| entity(later) == own)
			.collect())
	}

	fn note_replaced(
		&mut self,
		id: StatementId,
		replaced: impl IntoIterator<Item = StatementId>,
	) -> Result<(), Infallible> {
		// Nothing is kept for a note of none, so that the storage does not depend on it.
		for before in replaced {
			self.replaced.entry(id).or_default().insert(before);
			self.replaced_by.entry(before).or_default().insert(id);
		}
		Ok(())
	}

	fn removals(&self, id: StatementId) -> Result<Vec<Removal>, Infallible> {
		Ok(self
			.removals
			.get(&self.named(id))
			.map_or_else(Vec::new, |removals| removals.iter().copied().collect()))
	}

	fn note_removed(
		&mut self,
		ids: impl IntoIterator<Item = StatementId>,
		removal: Removal,
	) -> Result<(), Infallible> {
		for id in ids {
			self.removals.entry(id).or_default().insert(removal);
		}
		Ok(())
	}
}

/// A state's ordinary statements, in any storage, with the secret statements this replica has
/// opened, in memory. Opened secrets never reach the storage of the ordinary ones, and
/// forgetting them is dropping them from their layer.
///
/// Secret statements are only asserted and never supersede: what supersedes one is an
/// ordinary operation, such as a retraction of secret statements, which supersedes no
/// ordinary statement. Opening secrets only adds statements: an opened secret with the ID
/// and the entity of an ordinary statement, which only a faulty replica makes, does not count.
/// Of an ordinary statement of another entity, both do ([`Statements::goes_by`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Layers<S> {
	ordinary: S,
	opened: Memory,
}

impl<S> Layers<S> {
	/// Ordinary statements in `ordinary`, with no secret statements opened.
	pub fn new(ordinary: S) -> Self {
		Self {
			ordinary,
			opened: Memory::default(),
		}
	}

	/// The storage of the ordinary statements.
	pub const fn ordinary(&self) -> &S {
		&self.ordinary
	}

	/// The storage of the ordinary statements, to write.
	pub const fn ordinary_mut(&mut self) -> &mut S {
		&mut self.ordinary
	}

	/// The IDs that the opened secret statements go by which operations name by `id`: none
	/// where none is opened, and several where the statements of several entities have that ID.
	/// Those that do not count too, as an ordinary statement of their entity has that ID.
	#[must_use]
	pub fn opened_as(&self, id: StatementId) -> Vec<StatementId> {
		if self.opened.statements.contains_key(&id) && self.opened.named(id) == id {
			return vec![id];
		}
		let entities = self.opened.shared.get(&id).into_iter().flatten();
		entities.map(|entity| told_apart(id, *entity)).collect()
	}

	/// Forgets the opened secret statements with this ID, of any entity, and what they
	/// replaced.
	pub fn forget(&mut self, id: StatementId) {
		for own in self.opened_as(id) {
			self.forget_one(own);
		}
		self.opened.shared.remove(&id);
	}

	/// Forgets the opened secret statement that goes by `own`, and what it replaced.
	fn forget_one(&mut self, own: StatementId) {
		if let Some((statement, _)) = self.opened.statements.remove(&own) {
			self.opened.unindex(&statement);
		}
		for before in self.opened.replaced.remove(&own).into_iter().flatten() {
			if let Some(later) = self.opened.replaced_by.get_mut(&before) {
				later.remove(&own);
				if later.is_empty() {
					self.opened.replaced_by.remove(&before);
				}
			}
		}
		self.opened.named.remove(&own);
	}

	/// Forgets every opened secret statement.
	pub fn forget_all(&mut self) {
		self.opened.clear();
	}

	/// Whether a secret statement of `entity` with this ID is opened, whether it counts or an
	/// ordinary one of that entity hides it.
	#[must_use]
	pub fn is_open_of(&self, id: StatementId, entity: EntityId) -> bool {
		(self.opened_as(id).iter())
			.filter_map(|own| self.opened.statements.get(own))
			.any(|(statement, _)| statement.entity == entity)
	}

	/// Whether a secret statement is opened.
	#[must_use]
	pub fn is_open(&self, id: StatementId) -> bool {
		!self.opened_as(id).is_empty()
	}

	/// The opened secret statements, ordered by ID.
	pub fn opened(&self) -> impl Iterator<Item = &Statement> {
		self.opened
			.statements
			.values()
			.map(|(statement, _)| statement)
	}
}

impl<S: Statements> Layers<S> {
	/// Adds a secret statement that this replica opened, recorded as `origin` says, with what
	/// it replaced, which only those who open it learn, as it is sealed with it: kept with the
	/// opened statements, and forgotten with it.
	///
	/// # Errors
	///
	/// Returns an error if the storage of the ordinary statements cannot be read.
	pub fn open(
		&mut self,
		statement: &Statement,
		origin: Origin,
		replaced: impl IntoIterator<Item = StatementId>,
	) -> Result<(), S::Error> {
		if is_told_apart(statement.id) {
			return Ok(());
		}
		let mut statement = statement.clone();
		let (id, entity) = (statement.id, statement.entity);
		// Beside another opened one, of another entity, each goes by an ID of its own.
		let Ok(own) = self.opened.tell_apart(id, entity);
		statement.id = own;
		let is_of_others = match self.ordinary.about(id)? {
			Some(about) => about.entity != entity,
			None => self.ordinary.going_by(id)? != [id],
		};
		if is_of_others {
			statement.id = self.opened.go_apart(id, entity);
		}
		let own = statement.id;
		self.opened.insert(statement, origin);
		let replaced = replaced.into_iter().filter(|id| !is_told_apart(*id));
		let Ok(()) = self.opened.note_replaced(own, replaced);
		Ok(())
	}

	/// Whether an ordinary statement of its entity has the ID of the opened secret statement
	/// that goes by `own`, which does not count then.
	fn is_shadowed(&self, own: StatementId) -> Result<bool, S::Error> {
		if self.ordinary.contains(own)? {
			return Ok(true);
		}
		let named = self.opened.named(own);
		if named == own {
			return Ok(false);
		}
		let of = (self.opened.statements.get(&own)).map(|(held, _)| held.entity);
		let ordinary = self.ordinary.about(named)?;
		Ok(ordinary.is_some_and(|about| Some(about.entity) == of))
	}

	/// Current statements of the ordinary ones, with those opened that are current and that
	/// `wanted` keeps, ordered by ID.
	fn with_opened<'a>(
		&'a self,
		mut current: Vec<Recorded<'a>>,
		opened: Vec<StatementId>,
		wanted: impl Fn(&Statement) -> bool,
	) -> Result<Vec<Recorded<'a>>, S::Error> {
		if opened.is_empty() {
			return Ok(current);
		}
		for id in opened {
			if self.is_superseded(id)? {
				continue;
			}
			let Ok(recorded) = self.opened.get(id);
			if let Some(recorded) = recorded
				&& wanted(&recorded.statement)
			{
				current.push(recorded);
			}
		}
		current.sort_by_key(|recorded| recorded.statement.id);
		Ok(current)
	}

	/// Ordinary statements, current or superseded, with those opened that `wanted` keeps and
	/// that no ordinary statement with their ID shadows, ordered by ID.
	fn with_all_opened<'a>(
		&'a self,
		mut all: Vec<Recorded<'a>>,
		wanted: impl Fn(&Statement) -> bool,
	) -> Result<Vec<Recorded<'a>>, S::Error> {
		let ordinary = all.len();
		for (statement, origin) in self.opened.statements.values() {
			if wanted(statement) && !self.is_shadowed(statement.id)? {
				all.push(Recorded::from_origin(Cow::Borrowed(statement), *origin));
			}
		}
		if all.len() > ordinary {
			all.sort_by_key(|recorded| recorded.statement.id);
		}
		Ok(all)
	}

	/// Opened secret statements, without those that an ordinary statement with their ID
	/// shadows.
	fn unshadowed(&self, ids: Vec<StatementId>) -> Result<Vec<StatementId>, S::Error> {
		let mut kept = Vec::with_capacity(ids.len());
		for id in ids {
			if !self.is_shadowed(id)? {
				kept.push(id);
			}
		}
		Ok(kept)
	}
}

/// Merges two lists that are each ordered, keeping the order, without repeats.
fn merged<T: Ord>(one: Vec<T>, other: Vec<T>) -> Vec<T> {
	if other.is_empty() {
		return one;
	}
	let mut all: Vec<T> = one.into_iter().chain(other).collect();
	all.sort();
	all.dedup();
	all
}

impl<S: Statements> Statements for Layers<S> {
	type Error = S::Error;

	fn get(&self, id: StatementId) -> Result<Option<Recorded<'_>>, S::Error> {
		if let Some(recorded) = self.ordinary.get(id)? {
			return Ok(Some(recorded));
		}
		if !self.is_secret(id)? {
			return Ok(None);
		}
		let Ok(opened) = self.opened.get(id);
		Ok(opened)
	}

	fn contains(&self, id: StatementId) -> Result<bool, S::Error> {
		Ok(self.ordinary.contains(id)? || self.is_secret(id)?)
	}

	fn about(&self, id: StatementId) -> Result<Option<About>, S::Error> {
		if let Some(about) = self.ordinary.about(id)? {
			return Ok(Some(about));
		}
		if !self.is_secret(id)? {
			return Ok(None);
		}
		let Ok(opened) = self.opened.about(id);
		Ok(opened)
	}

	fn written(&self, id: StatementId) -> Result<Option<Recorded<'_>>, S::Error> {
		self.ordinary.written(id)
	}

	fn asserted_again(&self, id: StatementId) -> Result<Vec<Hash>, S::Error> {
		self.ordinary.asserted_again(id)
	}

	fn all(&self) -> Result<Vec<Recorded<'_>>, S::Error> {
		let ordinary = self.ordinary.all()?;
		let mut opened = Vec::new();
		for (statement, origin) in self.opened.statements.values() {
			if !self.is_shadowed(statement.id)? {
				opened.push(Recorded::from_origin(Cow::Borrowed(statement), *origin));
			}
		}
		if opened.is_empty() {
			return Ok(ordinary);
		}
		// Both are ordered by ID, and no ID is in both.
		let mut all = Vec::with_capacity(ordinary.len() + opened.len());
		let mut opened = opened.into_iter().peekable();
		for recorded in ordinary {
			while let Some(secret) =
				opened.next_if(|secret| secret.statement.id < recorded.statement.id)
			{
				all.push(secret);
			}
			all.push(recorded);
		}
		all.extend(opened);
		Ok(all)
	}

	fn tell_apart(&mut self, id: StatementId, entity: EntityId) -> Result<StatementId, S::Error> {
		let own = self.ordinary.tell_apart(id, entity)?;
		// An opened secret that has the ID of an ordinary statement of another entity goes by
		// one of its own, also where that one came later.
		let opened = (self.opened.statements.get(&id)).map(|(held, _)| held.entity);
		if let Some(of) = opened
			&& (own != id || of != entity)
		{
			self.opened.go_apart(id, of);
		}
		Ok(own)
	}

	fn going_by(&self, id: StatementId) -> Result<Vec<StatementId>, S::Error> {
		let mut going = self.ordinary.going_by(id)?;
		for opened in self.opened_as(id) {
			if !going.contains(&opened) && !self.is_shadowed(opened)? {
				going.push(opened);
			}
		}
		Ok(going)
	}

	fn named_by(&self, id: StatementId) -> Result<StatementId, S::Error> {
		match self.opened.named.get(&id) {
			Some(named) if !self.is_shadowed(id)? => Ok(*named),
			_ => self.ordinary.named_by(id),
		}
	}

	fn superseded_at(&self, id: StatementId) -> Result<Option<Timestamp>, S::Error> {
		if self.is_secret(id)?
			&& let Some((statement, _)) = self.opened.statements.get(&id)
		{
			let named = self.opened.named(id);
			return (self.ordinary).superseded_at_of(named, statement.entity, true);
		}
		self.ordinary.superseded_at(id)
	}

	fn superseded_at_of(
		&self,
		id: StatementId,
		entity: EntityId,
		secret: bool,
	) -> Result<Option<Timestamp>, S::Error> {
		(self.ordinary).superseded_at_of(self.opened.named(id), entity, secret)
	}

	fn is_secret(&self, id: StatementId) -> Result<bool, S::Error> {
		Ok(self.opened.statements.contains_key(&id) && !self.is_shadowed(id)?)
	}

	fn of_field(&self, entity: EntityId, field: &FieldName) -> Result<Vec<StatementId>, S::Error> {
		let Ok(opened) = self.opened.of_field(entity, field);
		let opened = self.unshadowed(opened)?;
		Ok(merged(self.ordinary.of_field(entity, field)?, opened))
	}

	/// Counts them in the ordinary storage, which holds all of them when no secret statement
	/// of the field is opened.
	fn count_current(&self, entity: EntityId, field: &FieldName) -> Result<usize, S::Error> {
		let Ok(opened) = self.opened.of_field(entity, field);
		if opened.is_empty() {
			self.ordinary.count_current(entity, field)
		} else {
			count_current_one_by_one(self, entity, field)
		}
	}

	/// Asks the ordinary storage, which holds all of them when no secret statement of the
	/// field is opened.
	fn has_history(&self, entity: EntityId, field: &FieldName) -> Result<bool, S::Error> {
		let Ok(opened) = self.opened.of_field(entity, field);
		if opened.is_empty() {
			self.ordinary.has_history(entity, field)
		} else {
			has_history_one_by_one(self, entity, field)
		}
	}

	fn of_entity(&self, entity: EntityId) -> Result<Vec<(FieldName, Vec<StatementId>)>, S::Error> {
		let mut fields = self.ordinary.of_entity(entity)?;
		let Ok(opened) = self.opened.of_entity(entity);
		for (field, ids) in opened {
			let ids = self.unshadowed(ids)?;
			if ids.is_empty() {
				continue;
			}
			match fields.binary_search_by(|(other, _)| other.cmp(&field)) {
				Ok(at) => {
					let existing = std::mem::take(&mut fields[at].1);
					fields[at].1 = merged(existing, ids);
				}
				Err(at) => fields.insert(at, (field, ids)),
			}
		}
		Ok(fields)
	}

	fn whole(&self, entity: EntityId) -> Result<Vec<Held<'_>>, S::Error> {
		let mut whole = self.ordinary.whole(entity)?;
		let ordinary = whole.len();
		let Ok(opened) = self.opened.whole(entity);
		for held in opened {
			let id = held.id;
			if !self.is_shadowed(id)? {
				whole.push(Held {
					superseded: self.superseded_at(id)?,
					asserted_again: self.ordinary.asserted_again(id)?,
					is_secret: true,
					..held
				});
			}
		}
		if whole.len() > ordinary {
			whole.sort_by_key(|held| held.id);
		}
		Ok(whole)
	}

	fn referring_to(&self, entity: EntityId) -> Result<Vec<StatementId>, S::Error> {
		let Ok(opened) = self.opened.referring_to(entity);
		let opened = self.unshadowed(opened)?;
		Ok(merged(self.ordinary.referring_to(entity)?, opened))
	}

	fn referring_in(
		&self,
		entity: EntityId,
		field: &FieldName,
	) -> Result<Vec<Recorded<'_>>, S::Error> {
		let ordinary = self.ordinary.referring_in(entity, field)?;
		self.with_all_opened(ordinary, |statement| {
			statement.field == *field && statement.value.as_reference() == Some(entity)
		})
	}

	fn is_referred_to_in(&self, entity: EntityId, field: &FieldName) -> Result<bool, S::Error> {
		if self.ordinary.is_referred_to_in(entity, field)? {
			return Ok(true);
		}
		let Ok(opened) = self.opened.is_referred_to_in(entity, field);
		Ok(opened && !self.referring_in(entity, field)?.is_empty())
	}

	fn current_fields(&self, entity: EntityId) -> Result<Vec<FieldName>, S::Error> {
		let mut fields = self.ordinary.current_fields(entity)?;
		let Ok(opened) = self.opened.of_entity(entity);
		for (field, ids) in opened {
			if fields.contains(&field) {
				continue;
			}
			for id in self.unshadowed(ids)? {
				if !self.is_superseded(id)? {
					fields.push(field);
					break;
				}
			}
		}
		fields.sort();
		Ok(fields)
	}

	fn current_of_field(
		&self,
		entity: EntityId,
		field: &FieldName,
	) -> Result<Vec<Recorded<'_>>, S::Error> {
		let Ok(opened) = self.opened.of_field(entity, field);
		let opened = self.unshadowed(opened)?;
		let ordinary = self.ordinary.current_of_field(entity, field)?;
		self.with_opened(ordinary, opened, |_| true)
	}

	fn current_of_entity(&self, entity: EntityId) -> Result<Vec<Recorded<'_>>, S::Error> {
		let Ok(opened) = self.opened.of_entity(entity);
		let opened = self.unshadowed(opened.into_iter().flat_map(|(_, ids)| ids).collect())?;
		let ordinary = self.ordinary.current_of_entity(entity)?;
		self.with_opened(ordinary, opened, |_| true)
	}

	fn current_referring_to(
		&self,
		entity: EntityId,
		field: &FieldName,
	) -> Result<Vec<Recorded<'_>>, S::Error> {
		let Ok(opened) = self.opened.referring_to(entity);
		let opened = self.unshadowed(opened)?;
		let ordinary = self.ordinary.current_referring_to(entity, field)?;
		self.with_opened(ordinary, opened, |statement| statement.field == *field)
	}

	fn current_statements(&self) -> Result<Vec<Recorded<'_>>, S::Error> {
		let opened: Vec<StatementId> = self.opened.statements.keys().copied().collect();
		let opened = self.unshadowed(opened)?;
		let ordinary = self.ordinary.current_statements()?;
		self.with_opened(ordinary, opened, |_| true)
	}

	fn current_in_field(&self, field: &FieldName) -> Result<Vec<Recorded<'_>>, S::Error> {
		let opened: Vec<StatementId> = self
			.opened
			.statements
			.values()
			.filter(|(statement, _)| statement.field == *field)
			.map(|(statement, _)| statement.id)
			.collect();
		let opened = self.unshadowed(opened)?;
		let ordinary = self.ordinary.current_in_field(field)?;
		self.with_opened(ordinary, opened, |_| true)
	}

	fn in_field(&self, field: &FieldName) -> Result<Vec<Recorded<'_>>, S::Error> {
		let ordinary = self.ordinary.in_field(field)?;
		self.with_all_opened(ordinary, |statement| statement.field == *field)
	}

	fn references_in(&self, field: &FieldName) -> Result<Vec<Recorded<'_>>, S::Error> {
		let ordinary = self.ordinary.references_in(field)?;
		self.with_all_opened(ordinary, |statement| {
			statement.field == *field && statement.value.as_reference().is_some()
		})
	}

	fn holding(&self, content: &Hash) -> Result<Vec<Recorded<'_>>, S::Error> {
		let ordinary = self.ordinary.holding(content)?;
		self.with_all_opened(ordinary, |statement| is_content(statement, content))
	}

	fn typed(&self, name: &TypeName) -> Result<Vec<Recorded<'_>>, S::Error> {
		let ordinary = self.ordinary.typed(name)?;
		self.with_all_opened(ordinary, |statement| is_typed(statement, name))
	}

	fn said_of_typed(
		&self,
		name: &TypeName,
		field: &FieldName,
	) -> Result<Vec<Recorded<'_>>, S::Error> {
		let mut opened = self.opened.statements.values();
		if opened.any(|(statement, _)| statement.field == *field || is_typed(statement, name)) {
			return said_of_typed_one_by_one(self, name, field);
		}
		self.ordinary.said_of_typed(name, field)
	}

	fn current_in_range(
		&self,
		first: EntityId,
		last: EntityId,
		fields: &[FieldName],
	) -> Result<Vec<Recorded<'_>>, S::Error> {
		let wanted = |statement: &Statement| {
			(first..=last).contains(&statement.entity) && fields.contains(&statement.field)
		};
		let opened: Vec<StatementId> = self
			.opened
			.statements
			.values()
			.filter(|(statement, _)| wanted(statement))
			.map(|(statement, _)| statement.id)
			.collect();
		let opened = self.unshadowed(opened)?;
		let ordinary = self.ordinary.current_in_range(first, last, fields)?;
		self.with_opened(ordinary, opened, |_| true)
	}

	fn entities(&self) -> Result<Vec<EntityId>, S::Error> {
		let mut opened = Vec::new();
		for (statement, _) in self.opened.statements.values() {
			if !self.is_shadowed(statement.id)? && !self.is_superseded(statement.id)? {
				opened.push(statement.entity);
			}
		}
		opened.sort();
		opened.dedup();
		Ok(merged(self.ordinary.entities()?, opened))
	}

	fn field_names(&self) -> Result<Vec<FieldName>, S::Error> {
		let mut fields: BTreeSet<FieldName> = self.ordinary.field_names()?.into_iter().collect();
		for (statement, _) in self.opened.statements.values() {
			if !self.is_shadowed(statement.id)? {
				fields.insert(statement.field.clone());
			}
		}
		Ok(fields.into_iter().collect())
	}

	fn described(&self) -> Result<Vec<EntityId>, S::Error> {
		let mut opened = Vec::new();
		for (statement, _) in self.opened.statements.values() {
			if !self.is_shadowed(statement.id)? {
				opened.push(statement.entity);
			}
		}
		opened.sort();
		opened.dedup();
		Ok(merged(self.ordinary.described()?, opened))
	}

	fn put(&mut self, statement: &Statement, origin: Origin) -> Result<(), S::Error> {
		self.ordinary.put(statement, origin)
	}

	fn assert_again(&mut self, id: StatementId, change: Hash) -> Result<(), S::Error> {
		self.ordinary.assert_again(id, change)
	}

	fn supersede(
		&mut self,
		scope: Scope,
		ids: impl IntoIterator<Item = StatementId>,
		by: Origin,
	) -> Result<(), S::Error> {
		self.ordinary.supersede(scope, ids, by)
	}

	/// What the ordinary statements' notes say, with what an opened secret statement's seal
	/// says it replaced ([`Layers::open`]), unless an ordinary statement of its entity has its
	/// ID: such a secret does not count.
	fn replaced(&self, id: StatementId) -> Result<Vec<StatementId>, S::Error> {
		let mut replaced: BTreeSet<StatementId> = self.ordinary.replaced(id)?.into_iter().collect();
		let Ok(opened) = self.opened.replaced(id);
		let is_secret = !opened.is_empty() && !self.is_shadowed(id)?;
		if is_secret {
			replaced.extend(opened);
		}
		if (is_secret || !self.opened.shared.is_empty())
			&& let Some(about) = self.about(id)?
		{
			let mut own = BTreeSet::new();
			for before in replaced {
				own.insert(self.goes_by(self.named_by(before)?, about.entity)?);
			}
			replaced = own;
		}
		Ok(replaced.into_iter().collect())
	}

	/// What the ordinary statements' notes say, with the opened secret statements whose seals
	/// say that they replaced it, but for those whose ID an ordinary statement of their entity
	/// has.
	fn replaced_by(&self, id: StatementId) -> Result<Vec<StatementId>, S::Error> {
		let named = self.named_by(id)?;
		let is_opened = self.opened.named.contains_key(&id);
		let ordinary = self
			.ordinary
			.replaced_by(if is_opened { named } else { id })?;
		let Ok(opened) = self.opened.replaced_by(named);
		let mut counting = Vec::with_capacity(opened.len());
		for later in opened {
			if !self.is_shadowed(later)? {
				counting.push(later);
			}
		}
		of_its_entity(self, id, merged(ordinary, counting))
	}

	fn note_replaced(
		&mut self,
		id: StatementId,
		replaced: impl IntoIterator<Item = StatementId>,
	) -> Result<(), S::Error> {
		self.ordinary.note_replaced(id, replaced)
	}

	fn removals(&self, id: StatementId) -> Result<Vec<Removal>, S::Error> {
		self.ordinary.removals(self.named_by(id)?)
	}

	/// Notes it with the ordinary statements, as [`Statements::note_replaced`] does.
	fn note_removed(
		&mut self,
		ids: impl IntoIterator<Item = StatementId>,
		removal: Removal,
	) -> Result<(), S::Error> {
		self.ordinary.note_removed(ids, removal)
	}

	/// Asks the ordinary storage of those that it holds, and looks at each opened one.
	fn removed_of_field(
		&self,
		entity: EntityId,
		field: &FieldName,
	) -> Result<Vec<StatementId>, S::Error> {
		let Ok(opened) = self.opened.of_field(entity, field);
		let mut removed = Vec::new();
		for id in opened {
			if self.is_shadowed(id)? {
				continue;
			}
			let mut removals = self.removals(id)?.into_iter();
			if removals.any(|removal| removal.scope.covers(Some(entity), true)) {
				removed.push(id);
			}
		}
		Ok(merged(
			self.ordinary.removed_of_field(entity, field)?,
			removed,
		))
	}

	/// Asks the ordinary storage, which holds all of them when no secret statement of the
	/// field is opened: what an opened one replaced only its seal says.
	fn may_have_removed_edited(
		&self,
		entity: EntityId,
		field: &FieldName,
	) -> Result<bool, S::Error> {
		let Ok(opened) = self.opened.of_field(entity, field);
		if opened.is_empty() {
			self.ordinary.may_have_removed_edited(entity, field)
		} else {
			Ok(!self.removed_of_field(entity, field)?.is_empty())
		}
	}
}

/// Of the statements that say they replaced one with the ID that operations name the statement
/// `id` by, those that mean it: of its own entity, where statements of several have that ID.
fn of_its_entity<S: Statements>(
	storage: &S,
	id: StatementId,
	mut later: Vec<StatementId>,
) -> Result<Vec<StatementId>, S::Error> {
	if storage.named_by(id)? != id
		&& let Some(about) = storage.about(id)?
	{
		let mut own = Vec::with_capacity(later.len());
		for each in later {
			if (storage.about(each)?).is_some_and(|each| each.entity == about.entity) {
				own.push(each);
			}
		}
		later = own;
	}
	Ok(later)
}

/// A storage that reads through to another, `base`, and keeps what is written to it in
/// memory, leaving `base` as it is: to try operations on a state, such as the edits of a
/// change before it is made, without copying the state. Operations made from what the state
/// shows go through [`State::try_out`](crate::State::try_out), as they name statements by the
/// IDs that they go by in `base`. A statement of another entity than the one that `base`
/// holds under its ID goes by one of its own, and the one in `base` stays as it is.
#[derive(Debug)]
pub struct Overlay<'a, S> {
	base: &'a S,
	top: Memory,
}

impl<'a, S> Overlay<'a, S> {
	/// An overlay of `base`, with nothing written to it yet.
	pub fn new(base: &'a S) -> Self {
		Self {
			base,
			top: Memory::default(),
		}
	}
}

impl<S: Statements> Overlay<'_, S> {
	/// IDs from the base, without those of statements written to the overlay, which may be
	/// of another entity or field now.
	fn unwritten(&self, ids: Vec<StatementId>) -> Vec<StatementId> {
		ids.into_iter()
			.filter(|id| !self.top.statements.contains_key(id))
			.collect()
	}

	/// Current statements of the base, without those that the overlay superseded or wrote
	/// over, with those of `written`, statements written to it, that are current and that
	/// `wanted` keeps, ordered by ID. What was superseded in the base stays so, and is not
	/// looked at.
	fn with_written<'a>(
		&'a self,
		base: Vec<Recorded<'a>>,
		written: Vec<StatementId>,
		wanted: impl Fn(&Statement) -> bool,
	) -> Result<Vec<Recorded<'a>>, S::Error> {
		let mut current = Vec::with_capacity(base.len());
		for recorded in base {
			let id = recorded.statement.id;
			if self.top.statements.contains_key(&id)
				|| (self.top.superseded.contains_key(&self.named_by(id)?)
					&& self.is_superseded(id)?)
			{
				continue;
			}
			current.push(recorded);
		}
		if !written.is_empty() {
			current.extend(self.current_of(written, wanted)?);
			current.sort_by_key(|recorded| recorded.statement.id);
		}
		Ok(current)
	}

	/// The IDs that operations name these statements by.
	fn named(
		&self,
		ids: impl IntoIterator<Item = StatementId>,
	) -> Result<Vec<StatementId>, S::Error> {
		ids.into_iter().map(|id| self.named_by(id)).collect()
	}

	/// Whether an entity has a current statement, as the overlay shows it.
	fn has_current(&self, entity: EntityId) -> Result<bool, S::Error> {
		for (_, ids) in self.of_entity(entity)? {
			for id in ids {
				if !self.is_superseded(id)? {
					return Ok(true);
				}
			}
		}
		Ok(false)
	}
}

impl<S: Statements> Statements for Overlay<'_, S> {
	type Error = S::Error;

	fn get(&self, id: StatementId) -> Result<Option<Recorded<'_>>, S::Error> {
		let Ok(top) = self.top.get(id);
		match top {
			Some(recorded) => Ok(Some(recorded)),
			None => self.base.get(id),
		}
	}

	fn tell_apart(&mut self, id: StatementId, entity: EntityId) -> Result<StatementId, S::Error> {
		let own = self.base.goes_by(id, entity)?;
		if own != id {
			return Ok(own);
		}
		let is_of_others = match self.base.about(id)? {
			Some(about) => about.entity != entity,
			None => self.base.going_by(id)? != [id],
		};
		if is_of_others {
			return Ok(self.top.go_apart(id, entity));
		}
		let Ok(own) = self.top.tell_apart(id, entity);
		Ok(own)
	}

	fn named_by(&self, id: StatementId) -> Result<StatementId, S::Error> {
		match self.top.named.get(&id) {
			Some(named) => Ok(*named),
			None => self.base.named_by(id),
		}
	}

	fn going_by(&self, id: StatementId) -> Result<Vec<StatementId>, S::Error> {
		if !self.top.shared.contains_key(&id) {
			return self.base.going_by(id);
		}
		let Ok(mut going) = self.top.going_by(id);
		if self.base.contains(id)? {
			going.push(id);
		}
		going.extend((self.base.going_by(id)?.into_iter()).filter(|own| *own != id));
		going.sort_unstable();
		going.dedup();
		Ok(going)
	}

	fn contains(&self, id: StatementId) -> Result<bool, S::Error> {
		Ok(self.top.statements.contains_key(&id) || self.base.contains(id)?)
	}

	fn asserted_again(&self, id: StatementId) -> Result<Vec<Hash>, S::Error> {
		let Ok(top) = self.top.asserted_again(id);
		Ok(merged(self.base.asserted_again(id)?, top))
	}

	fn all(&self) -> Result<Vec<Recorded<'_>>, S::Error> {
		let mut all: Vec<Recorded<'_>> = self
			.base
			.all()?
			.into_iter()
			.filter(|recorded| !self.top.statements.contains_key(&recorded.statement.id))
			.collect();
		let Ok(top) = self.top.all();
		if !top.is_empty() {
			all.extend(top);
			all.sort_by_key(|recorded| recorded.statement.id);
		}
		Ok(all)
	}

	fn superseded_at(&self, id: StatementId) -> Result<Option<Timestamp>, S::Error> {
		// The statement as the overlay shows it: written to it, which makes it an ordinary
		// one, or in the base, which says how its operations supersede it.
		let named = self.named_by(id)?;
		let (entity, secret, base) = match self.top.statements.get(&id) {
			Some((statement, _)) => (
				Some(statement.entity),
				false,
				(self.base).superseded_at_of(named, statement.entity, false)?,
			),
			None => (
				self.base.get(id)?.map(|recorded| recorded.statement.entity),
				self.base.is_secret(id)?,
				self.base.superseded_at(id)?,
			),
		};
		let top = self
			.top
			.superseded
			.get(&named)
			.and_then(|supersessions| earliest(supersessions, entity, secret));
		Ok(top.into_iter().chain(base).min())
	}

	fn superseded_at_of(
		&self,
		id: StatementId,
		entity: EntityId,
		secret: bool,
	) -> Result<Option<Timestamp>, S::Error> {
		let named = self.named_by(id)?;
		let Ok(top) = self.top.superseded_at_of(named, entity, secret);
		Ok(top
			.into_iter()
			.chain(self.base.superseded_at_of(named, entity, secret)?)
			.min())
	}

	fn is_secret(&self, id: StatementId) -> Result<bool, S::Error> {
		Ok(!self.top.statements.contains_key(&id) && self.base.is_secret(id)?)
	}

	fn of_field(&self, entity: EntityId, field: &FieldName) -> Result<Vec<StatementId>, S::Error> {
		let base = self.unwritten(self.base.of_field(entity, field)?);
		let Ok(top) = self.top.of_field(entity, field);
		Ok(merged(base, top))
	}

	fn of_entity(&self, entity: EntityId) -> Result<Vec<(FieldName, Vec<StatementId>)>, S::Error> {
		let mut fields: Vec<(FieldName, Vec<StatementId>)> = Vec::new();
		for (field, ids) in self.base.of_entity(entity)? {
			let ids = self.unwritten(ids);
			if !ids.is_empty() {
				fields.push((field, ids));
			}
		}
		let Ok(top) = self.top.of_entity(entity);
		for (field, ids) in top {
			match fields.binary_search_by(|(other, _)| other.cmp(&field)) {
				Ok(at) => {
					let existing = std::mem::take(&mut fields[at].1);
					fields[at].1 = merged(existing, ids);
				}
				Err(at) => fields.insert(at, (field, ids)),
			}
		}
		Ok(fields)
	}

	fn referring_to(&self, entity: EntityId) -> Result<Vec<StatementId>, S::Error> {
		let base = self.unwritten(self.base.referring_to(entity)?);
		let Ok(top) = self.top.referring_to(entity);
		Ok(merged(base, top))
	}

	fn current_of_field(
		&self,
		entity: EntityId,
		field: &FieldName,
	) -> Result<Vec<Recorded<'_>>, S::Error> {
		let Ok(top) = self.top.of_field(entity, field);
		self.with_written(self.base.current_of_field(entity, field)?, top, |_| true)
	}

	fn current_referring_to(
		&self,
		entity: EntityId,
		field: &FieldName,
	) -> Result<Vec<Recorded<'_>>, S::Error> {
		let Ok(top) = self.top.referring_to(entity);
		let base = self.base.current_referring_to(entity, field)?;
		self.with_written(base, top, |statement| statement.field == *field)
	}

	fn holding(&self, content: &Hash) -> Result<Vec<Recorded<'_>>, S::Error> {
		let mut holding = self.base.holding(content)?;
		holding.retain(|recorded| !self.top.statements.contains_key(&recorded.statement.id));
		let Ok(top) = self.top.holding(content);
		holding.extend(top);
		holding.sort_by_key(|recorded| recorded.statement.id);
		Ok(holding)
	}

	fn current_fields(&self, entity: EntityId) -> Result<Vec<FieldName>, S::Error> {
		let base = self.base.current_fields(entity)?;
		if self.top.statements.is_empty() && self.top.superseded.is_empty() {
			return Ok(base);
		}
		let Ok(top) = self.top.of_entity(entity);
		let fields: BTreeSet<FieldName> = base
			.into_iter()
			.chain(top.into_iter().map(|(field, _)| field))
			.collect();
		let mut current = Vec::new();
		for field in fields {
			if !self.current_of_field(entity, &field)?.is_empty() {
				current.push(field);
			}
		}
		Ok(current)
	}

	fn entities(&self) -> Result<Vec<EntityId>, S::Error> {
		// What the overlay wrote or superseded may change whether an entity has a current
		// statement: those entities are looked at again, and the rest are as in the base.
		let mut touched = BTreeSet::new();
		for (statement, _) in self.top.statements.values() {
			touched.insert(statement.entity);
		}
		for &id in self.top.statements.keys().chain(self.top.superseded.keys()) {
			for id in self.base.going_by(id)? {
				if let Some(about) = self.base.about(id)? {
					touched.insert(about.entity);
				}
			}
		}
		let mut entities: BTreeSet<EntityId> = self
			.base
			.entities()?
			.into_iter()
			.filter(|entity| !touched.contains(entity))
			.collect();
		for entity in touched {
			if self.has_current(entity)? {
				entities.insert(entity);
			}
		}
		Ok(entities.into_iter().collect())
	}

	fn put(&mut self, statement: &Statement, origin: Origin) -> Result<(), S::Error> {
		let Ok(()) = self.top.put(statement, origin);
		Ok(())
	}

	fn assert_again(&mut self, id: StatementId, change: Hash) -> Result<(), S::Error> {
		let Ok(()) = self.top.assert_again(id, change);
		Ok(())
	}

	fn supersede(
		&mut self,
		scope: Scope,
		ids: impl IntoIterator<Item = StatementId>,
		by: Origin,
	) -> Result<(), S::Error> {
		let ids = self.named(ids)?;
		let Ok(()) = self.top.supersede(scope, ids, by);
		Ok(())
	}

	fn replaced(&self, id: StatementId) -> Result<Vec<StatementId>, S::Error> {
		let Ok(top) = self.top.replaced(id);
		let mut replaced = self.base.replaced(id)?;
		if (!top.is_empty() || !self.top.shared.is_empty())
			&& let Some(about) = self.about(id)?
		{
			let of_entity: Result<BTreeSet<StatementId>, S::Error> = (replaced.into_iter())
				.chain(top)
				.map(|before| self.goes_by(before, about.entity))
				.collect();
			replaced = of_entity?.into_iter().collect();
		}
		Ok(replaced)
	}

	fn replaced_by(&self, id: StatementId) -> Result<Vec<StatementId>, S::Error> {
		let named = self.named_by(id)?;
		let is_new = self.top.named.contains_key(&id);
		let base = self.base.replaced_by(if is_new { named } else { id })?;
		let Ok(top) = self.top.replaced_by(named);
		of_its_entity(self, id, merged(base, top))
	}

	fn note_replaced(
		&mut self,
		id: StatementId,
		replaced: impl IntoIterator<Item = StatementId>,
	) -> Result<(), S::Error> {
		let replaced = self.named(replaced)?;
		let Ok(()) = self.top.note_replaced(id, replaced);
		Ok(())
	}

	fn removals(&self, id: StatementId) -> Result<Vec<Removal>, S::Error> {
		let named = self.named_by(id)?;
		let is_new = self.top.named.contains_key(&id);
		let base = self.base.removals(if is_new { named } else { id })?;
		let Ok(top) = self.top.removals(named);
		Ok(merged(base, top))
	}

	fn note_removed(
		&mut self,
		ids: impl IntoIterator<Item = StatementId>,
		removal: Removal,
	) -> Result<(), S::Error> {
		let ids = self.named(ids)?;
		let Ok(()) = self.top.note_removed(ids, removal);
		Ok(())
	}
}

/// A storage as it stood at the end of a millisecond in the past: the statements recorded
/// by then, or restated by then if a purge stated them again, superseded only by operations
/// recorded by then. It is the state that the
/// operations recorded by then build, and takes no writes, which it leaves out.
///
/// Of two different statements with one ID, which only a faulty replica makes, it knows only
/// the one that counts now, from when that one was recorded; and an ordinary statement that
/// hides an opened secret with its ID hides it at every time.
#[derive(Debug)]
pub struct AsOf<'a, S> {
	base: &'a S,
	millis: u64,
}

impl<'a, S> AsOf<'a, S> {
	/// `base` as it stood at the end of the millisecond `millis`.
	pub const fn new(base: &'a S, millis: u64) -> Self {
		Self { base, millis }
	}
}

impl<S: Statements> AsOf<'_, S> {
	/// Whether something recorded at `at` was recorded by then.
	const fn by_then(&self, at: Timestamp) -> bool {
		at.millis() <= self.millis
	}

	/// The IDs of statements recorded by then.
	fn recorded(&self, ids: Vec<StatementId>) -> Result<Vec<StatementId>, S::Error> {
		let mut kept = Vec::with_capacity(ids.len());
		for id in ids {
			if self.contains(id)? {
				kept.push(id);
			}
		}
		Ok(kept)
	}
}

impl<S: Statements> Statements for AsOf<'_, S> {
	type Error = S::Error;

	fn get(&self, id: StatementId) -> Result<Option<Recorded<'_>>, S::Error> {
		Ok(self
			.base
			.get(id)?
			.filter(|recorded| self.by_then(recorded.origin().shown())))
	}

	fn all(&self) -> Result<Vec<Recorded<'_>>, S::Error> {
		Ok(self
			.base
			.all()?
			.into_iter()
			.filter(|recorded| self.by_then(recorded.origin().shown()))
			.collect())
	}

	fn asserted_again(&self, _: StatementId) -> Result<Vec<Hash>, S::Error> {
		// When each change was made is not kept with it, and the past is not purged.
		Ok(Vec::new())
	}

	fn superseded_at(&self, id: StatementId) -> Result<Option<Timestamp>, S::Error> {
		Ok(self.base.superseded_at(id)?.filter(|&at| self.by_then(at)))
	}

	fn superseded_at_of(
		&self,
		id: StatementId,
		entity: EntityId,
		secret: bool,
	) -> Result<Option<Timestamp>, S::Error> {
		Ok(self
			.base
			.superseded_at_of(id, entity, secret)?
			.filter(|&at| self.by_then(at)))
	}

	fn is_secret(&self, id: StatementId) -> Result<bool, S::Error> {
		Ok(self.get(id)?.is_some() && self.base.is_secret(id)?)
	}

	fn of_field(&self, entity: EntityId, field: &FieldName) -> Result<Vec<StatementId>, S::Error> {
		self.recorded(self.base.of_field(entity, field)?)
	}

	fn of_entity(&self, entity: EntityId) -> Result<Vec<(FieldName, Vec<StatementId>)>, S::Error> {
		let mut fields = Vec::new();
		for (field, ids) in self.base.of_entity(entity)? {
			let ids = self.recorded(ids)?;
			if !ids.is_empty() {
				fields.push((field, ids));
			}
		}
		Ok(fields)
	}

	fn whole(&self, entity: EntityId) -> Result<Vec<Held<'_>>, S::Error> {
		let mut whole = self.base.whole(entity)?;
		whole.retain(|held| self.by_then(held.about.origin.shown()));
		for held in &mut whole {
			held.superseded = held.superseded.filter(|&at| self.by_then(at));
			// As `asserted_again` answers, too.
			held.asserted_again.clear();
		}
		Ok(whole)
	}

	fn referring_to(&self, entity: EntityId) -> Result<Vec<StatementId>, S::Error> {
		self.recorded(self.base.referring_to(entity)?)
	}

	fn entities(&self) -> Result<Vec<EntityId>, S::Error> {
		let mut entities = BTreeSet::new();
		for recorded in self.all()? {
			if !self.is_superseded(recorded.statement.id)? {
				entities.insert(recorded.statement.entity);
			}
		}
		Ok(entities.into_iter().collect())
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
		// The past is not written.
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

	/// What a statement replaced, as noted now: what replaced which does not change with
	/// time, though a statement asserted again later may have noted more.
	fn replaced(&self, id: StatementId) -> Result<Vec<StatementId>, S::Error> {
		self.base.replaced(id)
	}

	/// The statements recorded by then that replaced it, as noted now.
	fn replaced_by(&self, id: StatementId) -> Result<Vec<StatementId>, S::Error> {
		self.recorded(self.base.replaced_by(id)?)
	}

	fn note_replaced(
		&mut self,
		_: StatementId,
		_: impl IntoIterator<Item = StatementId>,
	) -> Result<(), S::Error> {
		Ok(())
	}

	/// The retractions that had named the statement by then.
	fn removals(&self, id: StatementId) -> Result<Vec<Removal>, S::Error> {
		let mut removals = self.base.removals(id)?;
		removals.retain(|removal| self.by_then(removal.at));
		Ok(removals)
	}

	fn note_removed(
		&mut self,
		_: impl IntoIterator<Item = StatementId>,
		_: Removal,
	) -> Result<(), S::Error> {
		Ok(())
	}
}

/// The value of a result that cannot fail, such as a query of a state in memory.
pub trait Infallibly<T> {
	/// The value.
	fn infallible(self) -> T;
}

impl<T> Infallibly<T> for Result<T, Infallible> {
	fn infallible(self) -> T {
		match self {
			Ok(value) => value,
			Err(never) => match never {},
		}
	}
}
