//! The IDs that a migration derives for what it writes, and its note on each value it
//! writes ([technical design: migrations]).
//!
//! A migration moves statements to the shape that a newer version of a type gives them: to
//! new fields, or to new entities. Devices that run one at once must write the same
//! statements, which then count once, and the same new entities. So a migration derives the
//! IDs of what it writes from what it replaces, rather than drawing random ones: a
//! statement's from the statements it replaces, and an entity's from the entity it comes
//! from. Never from what the statements say: a secret statement's ID is in its change's
//! header, which anyone who passes the change on reads.
//!
//! The rules are in `docs/spec/model.md`, section 12.
//!
//! [technical design: migrations]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#57-migrations

use std::collections::BTreeSet;
use std::fmt;

use nibkeep_base::cbor::{self, ToCbor, Value as Cbor};
use nibkeep_base::{EntityId, SpaceId, StatementId};

use crate::{FieldName, MigrationName, Qualifiers, Statement, TypeName, Value};

/// A migration: what moves the values of an old shape of a type to its newer shape. It is
/// named as a type is, and never changes once released: one that does something else takes
/// another name.
///
/// It runs on every entity of one of [`Migration::of_types`] that has current statements of the
/// fields of the old shape, [`Migration::replaces`], wherever they are current, as when a
/// device with an older program wrote them; it replaces every one of them, writing what
/// [`Migration::run`] says and removing the rest.
#[derive(Clone)]
pub struct Migration {
	/// Its name.
	pub name: MigrationName,
	/// The types whose entities it migrates, which share the shape it replaces.
	pub of_types: Vec<TypeName>,
	/// The fields of the old shape, every current statement of which it replaces. It never
	/// writes to them on an entity of a type it migrates, so that what it wrote is never
	/// migrated again.
	pub replaces: Vec<FieldName>,
	/// The fields it writes that say how it writes the rest, as a home that a file has
	/// already makes another folder one that only shows it: see [`Migrating::kept`].
	pub reads: Vec<FieldName>,
	/// What it waits for a person to do, or `None` if every device runs it by itself.
	pub waits_for: Option<Turned>,
	/// What it writes for an entity, from what [`Migrating`] gives it: what that depends on
	/// alone, in an order of its own, so that devices that run it at once write the same.
	pub run: fn(&Migrating<'_>) -> Vec<Write>,
}

/// What a migration waits for: that a person turned what an entity names, such as the tree
/// that a file is in, from one type into another. From then on every device runs it by itself
/// on what still names that.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Turned {
	/// The field by which an entity names what is turned, one of those that the migration
	/// replaces: its last value counts, current or not. An entity that has only this field left
	/// of the older shape is not migrated.
	pub named_by: FieldName,
	/// The type that is turned.
	pub from: TypeName,
	/// The type that it is turned into.
	pub into: TypeName,
}

impl fmt::Debug for Migration {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("Migration")
			.field("name", &self.name)
			.field("of_types", &self.of_types)
			.field("replaces", &self.replaces)
			.field("reads", &self.reads)
			.field("waits_for", &self.waits_for)
			.finish_non_exhaustive()
	}
}

/// What a migration is given for one entity: the entity's current statements of the fields
/// it replaces, in the order they were recorded, what it keeps of the fields it reads, and
/// the IDs of the entities it may make for it.
#[derive(Clone, Debug)]
pub struct Migrating<'a> {
	space: SpaceId,
	migration: &'a MigrationName,
	entity: EntityId,
	statements: &'a [Statement],
	kept: &'a [Statement],
	turned: Option<EntityId>,
}

impl<'a> Migrating<'a> {
	/// What `migration` is given for `entity` of `space`: its current `statements` of the
	/// fields it replaces, in the order they were recorded, then by ID; and `kept`, those of
	/// the fields it reads that it writes nothing over, in that order too. Of a field whose
	/// last writer wins, only the one it shows.
	#[must_use]
	pub const fn new(
		space: SpaceId,
		migration: &'a MigrationName,
		entity: EntityId,
		(statements, kept): (&'a [Statement], &'a [Statement]),
	) -> Self {
		Self {
			space,
			migration,
			entity,
			statements,
			kept,
			turned: None,
		}
	}

	/// The same, of an entity that names `turned`, what a person turned as the migration
	/// waited for ([`Migration::waits_for`]).
	#[must_use]
	pub const fn naming(mut self, turned: EntityId) -> Self {
		self.turned = Some(turned);
		self
	}

	/// What a person turned as the migration waited for, by which the entity names it.
	#[must_use]
	pub const fn turned(&self) -> Option<EntityId> {
		self.turned
	}

	/// The space it migrates in.
	#[must_use]
	pub const fn space(&self) -> SpaceId {
		self.space
	}

	/// The entity it migrates.
	#[must_use]
	pub const fn entity(&self) -> EntityId {
		self.entity
	}

	/// The entity's current statements of the fields it replaces, in the order they were
	/// recorded, then by ID.
	#[must_use]
	pub const fn statements(&self) -> &'a [Statement] {
		self.statements
	}

	/// The current statements of `field`, one it replaces, in the order they were recorded,
	/// then by ID.
	pub fn of_field<'b>(
		&'b self,
		field: &'b FieldName,
	) -> impl Iterator<Item = &'a Statement> + 'b {
		self.statements
			.iter()
			.filter(move |statement| statement.field == *field)
	}

	/// The current statements of `field`, one it reads, that stay beside what the migration
	/// writes now, in the order they were recorded, then by ID: not those that it wrote before
	/// and writes over, as after a correction made meanwhile.
	pub fn kept<'b>(&'b self, field: &'b FieldName) -> impl Iterator<Item = &'a Statement> + 'b {
		self.kept
			.iter()
			.filter(move |statement| statement.field == *field)
	}

	/// The ID of the entity that the migration makes for this one under `label`, such as an
	/// edition for a book, by which values it writes may refer to it ([`entity_id`]).
	#[must_use]
	pub fn made(&self, label: &str) -> EntityId {
		entity_id(self.space, self.migration, self.entity, label)
	}
}

/// A statement that a migration writes, from statements it replaces.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Write {
	/// Where it goes: `None` for the entity migrated, or an entity that the migration makes.
	pub made: Option<Made>,
	/// The field.
	pub field: FieldName,
	/// The value.
	pub value: Value,
	/// Its qualifiers, to which the migration's note is added.
	pub qualifiers: Qualifiers,
	/// The statements it comes from, of those the migration was given: at least one, but none
	/// for what the label of an entity that the migration makes says by itself
	/// ([`Write::of_label`]).
	pub replaces: BTreeSet<StatementId>,
}

/// An entity that a migration makes, whose ID it derives ([`entity_id`]).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Made {
	/// The entity it is made for: `None` for the one migrated, or one that this refers to.
	pub of: Option<EntityId>,
	/// What tells it apart from others made for the same entity.
	pub label: String,
}

impl Write {
	/// A statement of the entity migrated, that its `field` has `value`, from the statements
	/// `replaces`.
	#[must_use]
	pub fn new(
		field: FieldName,
		value: Value,
		replaces: impl IntoIterator<Item = StatementId>,
	) -> Self {
		Self {
			made: None,
			field,
			value,
			qualifiers: Qualifiers::new(),
			replaces: replaces.into_iter().collect(),
		}
	}

	/// The statement, of the entity that the migration makes under `label` instead.
	#[must_use]
	pub fn of_made(mut self, label: &str) -> Self {
		self.made = Some(Made {
			of: None,
			label: label.to_owned(),
		});
		self
	}

	/// A statement that `field` has `value`, of the entity that the migration makes for `of`
	/// under `label`, such as a folder for a path in a tree: one that the label says by
	/// itself, and which comes from no statement. It is written only where that entity has no
	/// value of the field yet.
	#[must_use]
	pub fn of_label(of: EntityId, label: &str, field: FieldName, value: Value) -> Self {
		Self {
			made: Some(Made {
				of: Some(of),
				label: label.to_owned(),
			}),
			field,
			value,
			qualifiers: Qualifiers::new(),
			replaces: BTreeSet::new(),
		}
	}

	/// The statement, with these qualifiers.
	#[must_use]
	pub fn with_qualifiers(mut self, qualifiers: Qualifiers) -> Self {
		self.qualifiers = qualifiers;
		self
	}
}

/// The context of the key that a migrated statement's ID is derived from.
const STATEMENTS: &str = "nibkeep 2026-11 migrated statements";

/// The context of the key that a migrated entity's ID is derived from.
const ENTITIES: &str = "nibkeep 2026-11 migrated entities";

/// The ID of the statement that a migration writes in `space` from the statements it
/// replaces, `replaced`, as the `n`th it writes from them, counting from 0: the first 16
/// bytes of the BLAKE3 key derived with the context `nibkeep 2026-11 migrated statements`
/// from the canonical encoding of `[space, migration, replaced, n]`, `replaced` sorted by
/// their bytes without duplicates, as a version 4 UUID.
///
/// What a migration writes from a set of statements depends on them alone, in an order of
/// its own, so that devices that run it at once write the same statement under each ID.
#[must_use]
pub fn statement_id(
	space: SpaceId,
	migration: &MigrationName,
	replaced: impl IntoIterator<Item = StatementId>,
	n: u64,
) -> StatementId {
	let replaced: BTreeSet<StatementId> = replaced.into_iter().collect();
	let material = Cbor::Array(vec![
		space.to_cbor(),
		migration.to_cbor(),
		Cbor::Array(replaced.iter().map(ToCbor::to_cbor).collect()),
		n.to_cbor(),
	]);
	StatementId::derived(STATEMENTS, &cbor::to_vec(&material))
}

/// The ID of a statement of `made`, an entity that a migration makes, which its label says by
/// itself ([`Write::of_label`]), as the `n`th such statement of it, counting from 0: derived as
/// [`statement_id`] derives one, with the ID of the entity in place of the statements replaced.
/// So devices that make the entity at once write the same, whatever each made it for.
#[must_use]
pub fn labelled_statement_id(
	space: SpaceId,
	migration: &MigrationName,
	made: EntityId,
	n: u64,
) -> StatementId {
	let material = Cbor::Array(vec![
		space.to_cbor(),
		migration.to_cbor(),
		made.to_cbor(),
		n.to_cbor(),
	]);
	StatementId::derived(STATEMENTS, &cbor::to_vec(&material))
}

/// The ID of an entity that a migration makes in `space` for the entity `from`, such as an
/// edition for a book: the first 16 bytes of the BLAKE3 key derived with the context
/// `nibkeep 2026-11 migrated entities` from the canonical encoding of `[space, migration,
/// from, label]`, as a version 4 UUID. The label tells apart the entities that it makes for
/// one entity.
#[must_use]
pub fn entity_id(
	space: SpaceId,
	migration: &MigrationName,
	from: EntityId,
	label: &str,
) -> EntityId {
	let material = Cbor::Array(vec![
		space.to_cbor(),
		migration.to_cbor(),
		from.to_cbor(),
		label.to_cbor(),
	]);
	EntityId::derived(ENTITIES, &cbor::to_vec(&material))
}

/// The note that a migration puts on each value it writes, as the qualifier
/// [`crate::fields::MIGRATED_FROM`]: the migration's name, then the IDs of the statements it
/// replaced, sorted by their bytes without duplicates, each after a space; `None` if it
/// replaced none, as a value that a migration writes always comes from some. A note is the
/// migrating device's account of where the value came from, never proof, and values that
/// are compared leave it out.
#[must_use]
pub fn note(
	migration: &MigrationName,
	replaced: impl IntoIterator<Item = StatementId>,
) -> Option<Value> {
	let replaced: BTreeSet<StatementId> = replaced.into_iter().collect();
	if replaced.is_empty() {
		return None;
	}
	let mut text = migration.as_str().to_owned();
	for id in replaced {
		text.push(' ');
		text.push_str(&id.to_string());
	}
	Some(Value::Text(text))
}

/// The note on a statement that the label of an entity which a migration makes says by itself
/// ([`Write::of_label`]): the migration's name alone, as it comes from no statement.
#[must_use]
pub fn note_of_label(migration: &MigrationName) -> Value {
	Value::Text(migration.as_str().to_owned())
}

/// The migration and the statements it replaced that a note names, if the value is a note
/// in the form that [`note`] or [`note_of_label`] writes; `None` otherwise.
#[must_use]
pub fn read_note(value: &Value) -> Option<(MigrationName, Vec<StatementId>)> {
	let mut parts = value.as_text()?.split(' ');
	let migration: MigrationName = parts.next()?.parse().ok()?;
	let replaced = parts
		.map(|part| part.parse().ok())
		.collect::<Option<Vec<StatementId>>>()?;
	let in_order = replaced.windows(2).all(|pair| pair[0] < pair[1]);
	in_order.then_some((migration, replaced))
}
