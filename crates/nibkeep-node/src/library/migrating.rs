//! Running migrations ([technical design: migrations]): a device moves the values of a
//! type's old shape to its newer one by itself, after each write and each sync, wherever
//! values of the old shape are current, as when a device with an older program wrote them.
//!
//! A migration's statements take IDs derived from what they replace, so that devices that
//! migrate at once write one statement; a random one where the derived ID is taken already.
//! Each holds the migration's note. A value corrected while another device migrated it is
//! migrated in place of what that device wrote from it. A migration that moves or writes a
//! secret field waits for the secrets to be open, and an AI agent's replica, which may not
//! write the notes, and a viewer's migrate nothing.
//!
//! [technical design: migrations]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#57-migrations

use std::collections::{BTreeMap, BTreeSet};

use nibkeep_base::{EntityId, SpaceId, StatementId};
use nibkeep_crypto::rand_core::CryptoRng;
use nibkeep_model::migration::{self, Migrating, Migration, Write};
use nibkeep_model::storage::Statements;
use nibkeep_model::{
	FieldName, MigrationName, Multiplicity, Operation, Statement, TypeName, Value, fields,
};
use nibkeep_time::Timestamp;

use super::Library;
use crate::{MemberRole, NodeError};

/// How many entities one change migrates at most, so that a large space migrates in changes
/// that other devices take in at a steady pace.
const ENTITIES_PER_CHANGE: usize = 200;

/// How far back a value's history is followed to find what a migration wrote from it.
const HISTORY_STEPS: usize = 64;

/// What a migration has to move in a space, or moved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Migrated {
	/// The migration.
	pub migration: MigrationName,
	/// How many entities hold values of the old shape.
	pub entities: usize,
	/// How many current statements of the old shape they hold.
	pub statements: usize,
}

/// An entity with values of a migration's old shape.
struct Old {
	entity: EntityId,
	/// What the migration is given: the current statements of the old shape, but of a field
	/// whose last writer wins only the one it shows, in the order they were recorded, then
	/// by ID.
	given: Vec<Statement>,
	/// Every current statement of the old shape, which the migration replaces.
	replaced: BTreeSet<StatementId>,
	/// What it names that a person turned, if the migration waited for that.
	turned: Option<EntityId>,
}

/// What a run of a migration wrote already of the entities that it makes, by their labels:
/// each field once, however many of the entities it migrates need it.
type Labelled = BTreeSet<(EntityId, FieldName)>;

impl Library {
	/// Sets the migrations that this library runs, in the order they run: those of the
	/// standard types ([`nibkeep_std::migrations`]) unless set otherwise, as for types of a
	/// program's own, or in tests.
	pub fn set_migrations(&mut self, migrations: Vec<Migration>) {
		self.migrations = migrations;
	}

	/// What the migrations would move in `space`: for each with values of its old shape
	/// there, how many entities and statements hold them. A migration that moves a secret
	/// field is left out while the secrets are not open.
	///
	/// # Errors
	///
	/// Returns [`NodeError::NoSpace`] if the library holds no such space, and an error if it
	/// cannot be read.
	pub fn pending_migrations(&self, space: SpaceId) -> Result<Vec<Migrated>, NodeError> {
		let mut pending = Vec::new();
		for migration in &self.migrations {
			let old = self.old_shapes(space, migration)?;
			if !old.is_empty() {
				pending.push(Migrated {
					migration: migration.name.clone(),
					entities: old.len(),
					statements: old.iter().map(|old| old.replaced.len()).sum(),
				});
			}
		}
		Ok(pending)
	}

	/// Moves the values of old shapes in `space` to the newer ones now, as every write and
	/// sync does by itself, and returns what it moved. Nothing is written for a migration
	/// that turns out faulty.
	///
	/// # Errors
	///
	/// Returns [`NodeError::AiAgentMayNot`] on an AI agent's replica, which may not write a
	/// migration's notes, [`NodeError::MayNotMigrate`] where this replica may not edit,
	/// [`NodeError::FaultyMigration`] for a migration that writes what it may not, and an
	/// error if the space cannot be read or the changes cannot be saved.
	pub fn migrate(
		&mut self,
		space: SpaceId,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<Vec<Migrated>, NodeError> {
		if self.is_ai_agent()? {
			return Err(NodeError::AiAgentMayNot(
				"move values to their type's newer shape, which writes a migration's notes",
			));
		}
		if !matches!(
			self.own_role(space)?,
			MemberRole::Admin | MemberRole::Editor
		) {
			return Err(NodeError::MayNotMigrate);
		}
		// The changes it commits do not migrate again.
		let was = std::mem::replace(&mut self.migrating, true);
		let migrated = self.migrate_all(space, wall_millis, rng);
		self.migrating = was;
		migrated
	}

	/// Migrates `space` after a write or a sync, where this replica may. A migration that
	/// fails is tried again at the next write or sync, and `nib migrate` says why.
	pub(crate) fn migrate_quietly(
		&mut self,
		space: SpaceId,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) {
		if self.migrations.is_empty() || self.migrating {
			return;
		}
		let may = matches!(self.is_ai_agent(), Ok(false))
			&& matches!(
				self.own_role(space),
				Ok(MemberRole::Admin | MemberRole::Editor)
			);
		if may {
			let _ = self.migrate(space, wall_millis, rng);
		}
	}

	fn migrate_all(
		&mut self,
		space: SpaceId,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<Vec<Migrated>, NodeError> {
		let migrations = self.migrations.clone();
		let mut migrated = Vec::new();
		for migration in &migrations {
			if self.old_shapes(space, migration)?.is_empty() {
				continue;
			}
			// What it writes is read as the newer versions of the types say, such as a field
			// whose last writer wins, so the space learns of them first.
			self.install_standard(space, &migration.of_types, wall_millis, rng)?;
			let old = self.old_shapes(space, migration)?;
			// Every entity is planned before any is written, so that a faulty migration
			// writes nothing.
			let mut planned = Vec::new();
			let mut labelled = Labelled::new();
			for old in &old {
				let plan = self.plan_migration(space, migration, (old, &mut labelled), rng)?;
				if let Some(operations) = plan {
					planned.push((operations, old.replaced.len()));
				}
			}
			if planned.is_empty() {
				continue;
			}
			migrated.push(Migrated {
				migration: migration.name.clone(),
				entities: planned.len(),
				statements: planned.iter().map(|(_, statements)| statements).sum(),
			});
			for chunk in planned.chunks(ENTITIES_PER_CHANGE) {
				let operations = chunk
					.iter()
					.flat_map(|(operations, _)| operations.iter().cloned())
					.collect();
				self.commit(space, operations, wall_millis, rng)?;
			}
		}
		Ok(migrated)
	}

	/// The entities of `space` with current values of `migration`'s old shape, in the order
	/// of their IDs; none while the secrets are not open, if it moves a secret field. Of a
	/// migration that waits for a person, those that name what a person turned.
	fn old_shapes(&self, space: SpaceId, migration: &Migration) -> Result<Vec<Old>, NodeError> {
		let open = self.space(space)?;
		let secret = open.stored.secret_fields();
		if migration
			.replaces
			.iter()
			.any(|field| secret.contains(field))
			&& !self.secrets_unlocked(space)
		{
			return Ok(Vec::new());
		}
		let state = open.stored.log().state();
		let all_turned = match &migration.waits_for {
			Some(turned) => {
				let into = self.turned(space, (&turned.from, &turned.into))?;
				if into.is_empty() {
					return Ok(Vec::new());
				}
				Some((&turned.named_by, into))
			}
			None => None,
		};
		let mut entities = BTreeSet::new();
		for field in &migration.replaces {
			if (all_turned.as_ref()).is_some_and(|(named_by, _)| *named_by == field) {
				continue;
			}
			for recorded in state.storage().current_in_field(field)? {
				entities.insert(recorded.statement.entity);
			}
		}
		let mut old = Vec::new();
		for entity in entities {
			let types = state.types(entity)?;
			if !migration.of_types.iter().any(|name| types.contains(name)) {
				continue;
			}
			let mut turned = None;
			if let Some((named_by, into)) = &all_turned {
				turned = self.last_named(space, entity, named_by)?;
				if turned.is_none_or(|turned| !into.contains(&turned)) {
					continue;
				}
			}
			let mut given = Vec::new();
			let mut replaced = BTreeSet::new();
			for field in &migration.replaces {
				let current = state.current(entity, field)?;
				replaced.extend(current.iter().map(|statement| statement.id));
				given.extend(self.shown_but(space, (entity, field), &BTreeSet::new())?);
			}
			if !replaced.is_empty() {
				let given = in_order(given);
				old.push(Old {
					entity,
					given,
					replaced,
					turned,
				});
			}
		}
		Ok(old)
	}

	/// The entities of a space that were of the type `from`, and are of the type `into` now.
	pub(super) fn turned(
		&self,
		space: SpaceId,
		(from, into): (&TypeName, &TypeName),
	) -> Result<BTreeSet<EntityId>, NodeError> {
		let state = self.space(space)?.stored.log().state();
		let mut turned = BTreeSet::new();
		for recorded in state.storage().typed(from)? {
			let entity = state.canonical(recorded.statement.entity)?;
			if state.types(entity)?.contains(into) {
				turned.insert(entity);
			}
		}
		Ok(turned)
	}

	/// The entity that an entity's last value of a field names, current or not.
	fn last_named(
		&self,
		space: SpaceId,
		entity: EntityId,
		field: &FieldName,
	) -> Result<Option<EntityId>, NodeError> {
		let state = self.space(space)?.stored.log().state();
		let mut last = None;
		for id in state.storage().of_field(entity, field)? {
			if let Some(recorded) = state.storage().get(id)?
				&& let Value::Reference(named) = recorded.statement.value
			{
				last = last.max(Some(((recorded.at, id), named)));
			}
		}
		Ok(last.map(|(_, named)| state.canonical(named)).transpose()?)
	}

	/// The current statements of an entity's field but these, with when each was recorded;
	/// of a field whose last writer wins, only the one it shows without them.
	fn shown_but(
		&self,
		space: SpaceId,
		(entity, field): (EntityId, &FieldName),
		but: &BTreeSet<StatementId>,
	) -> Result<Vec<(Timestamp, Statement)>, NodeError> {
		let open = self.space(space)?;
		let mut current: Vec<(Timestamp, Statement)> = open
			.stored
			.log()
			.state()
			.current_recorded(entity, field)?
			.into_iter()
			.filter(|recorded| !but.contains(&recorded.statement.id))
			.map(|recorded| (recorded.at, recorded.statement.into_owned()))
			.collect();
		let last_writer_wins = open
			.types
			.field(field)
			.is_some_and(|definition| definition.multiplicity() == Multiplicity::LastWriterWins);
		if last_writer_wins {
			current.sort_by_key(|(at, statement)| (*at, statement.id));
			current.drain(..current.len().saturating_sub(1));
		}
		Ok(current)
	}

	/// What `migration` keeps on the entity of `old` of the fields it reads: their current
	/// statements but those that it wrote before and writes over now.
	fn kept(
		&self,
		space: SpaceId,
		migration: &Migration,
		old: &Old,
	) -> Result<Vec<Statement>, NodeError> {
		if migration.reads.is_empty() {
			return Ok(Vec::new());
		}
		let written_over: BTreeSet<StatementId> = self
			.written_before(space, migration, old, &BTreeSet::from([old.entity]))?
			.into_values()
			.flatten()
			.map(|(_, statement)| statement)
			.collect();
		let mut kept = Vec::new();
		for field in &migration.reads {
			kept.extend(self.shown_but(space, (old.entity, field), &written_over)?);
		}
		Ok(in_order(kept))
	}

	/// The operations that migrate one entity, or `None` while a field it writes is secret
	/// and the secrets are not open.
	fn plan_migration(
		&self,
		space: SpaceId,
		migration: &Migration,
		(old, labelled): (&Old, &mut Labelled),
		rng: &mut impl CryptoRng,
	) -> Result<Option<Vec<Operation>>, NodeError> {
		let kept = self.kept(space, migration, old)?;
		let given = (old.given.as_slice(), kept.as_slice());
		let mut migrating = Migrating::new(space, &migration.name, old.entity, given);
		if let Some(turned) = old.turned {
			migrating = migrating.naming(turned);
		}
		let writes = (migration.run)(&migrating);
		if !self.writes_now(space, migration, old, &writes)? {
			return Ok(None);
		}
		let target = |write: &Write| {
			write.made.as_ref().map_or(old.entity, |made| {
				let of = made.of.unwrap_or(old.entity);
				migration::entity_id(space, &migration.name, of, &made.label)
			})
		};
		// What a label says by itself comes from no statement, so none of it follows one.
		let targets: BTreeSet<EntityId> = std::iter::once(old.entity)
			.chain((writes.iter().filter(|write| !write.replaces.is_empty())).map(target))
			.collect();
		let follows = self.written_before(space, migration, old, &targets)?;
		let open = self.space(space)?;
		let storage = open.stored.log().state().storage();

		let mut operations = Vec::new();
		let mut counts: BTreeMap<(Option<EntityId>, &BTreeSet<StatementId>), u64> = BTreeMap::new();
		let mut written_over = BTreeSet::new();
		let mut followed = BTreeSet::new();
		for write in &writes {
			let entity = target(write);
			let of_label = write.replaces.is_empty();
			let n = counts
				.entry((of_label.then_some(entity), &write.replaces))
				.or_insert(0);
			let mut id = if of_label {
				migration::labelled_statement_id(space, &migration.name, entity, *n)
			} else {
				migration::statement_id(space, &migration.name, write.replaces.iter().copied(), *n)
			};
			*n += 1;
			// Nothing that was said of the entity made is said over, as its name since.
			if of_label
				&& (!labelled.insert((entity, write.field.clone()))
					|| !storage.of_field(entity, &write.field)?.is_empty())
			{
				continue;
			}
			// Planted under the ID it would take, as a replica that may write can.
			if storage.contains(id)?
				|| storage.superseded_at(id)?.is_some()
				|| !storage.removals(id)?.is_empty()
			{
				id = StatementId::random(rng);
			}
			let mut qualifiers = write.qualifiers.clone();
			let note = migration::note(&migration.name, write.replaces.iter().copied())
				.unwrap_or_else(|| migration::note_of_label(&migration.name));
			qualifiers.insert(fields::MIGRATED_FROM, note);
			let mut supersedes = BTreeSet::new();
			if entity == old.entity {
				supersedes.extend(write.replaces.iter().copied());
				written_over.extend(write.replaces.iter().copied());
			}
			for from in &write.replaces {
				for &(written, statement) in follows.get(from).into_iter().flatten() {
					if written == entity {
						supersedes.insert(statement);
						followed.insert(statement);
					}
				}
			}
			let statement = Statement::new(id, entity, write.field.clone(), write.value.clone())
				.with_qualifiers(qualifiers);
			operations.push(Operation::replace(statement, supersedes));
		}
		// What it replaced and wrote nothing over on the entity, and what it wrote before from
		// a corrected value that nothing it writes now takes the place of.
		let mut removed: BTreeMap<EntityId, BTreeSet<StatementId>> = BTreeMap::new();
		let left: BTreeSet<StatementId> = old.replaced.difference(&written_over).copied().collect();
		if !left.is_empty() {
			removed.insert(old.entity, left);
		}
		for &(entity, statement) in follows.values().flatten() {
			if !followed.contains(&statement) {
				removed.entry(entity).or_default().insert(statement);
			}
		}
		for (entity, statements) in removed {
			operations.push(Operation::retract(entity, statements));
		}
		// A secret statement is taken away beside what replaces it.
		let mut secret_replaced = BTreeSet::new();
		for &id in &old.replaced {
			if storage.is_secret(id)? {
				secret_replaced.insert(id);
			}
		}
		if !secret_replaced.is_empty() {
			operations.push(Operation::retract_secret(secret_replaced));
		}
		Ok(Some(operations))
	}

	/// Whether `migration` writes `writes` for `old` now: not while a field it writes is
	/// secret and the secrets are not open.
	///
	/// # Errors
	///
	/// Returns [`NodeError::FaultyMigration`] if it writes what it may not: a value from
	/// statements it was not given, or from none but of an entity that it makes for what a
	/// person turned, one from a secret statement to a field that the space does not hold
	/// secret, or to a field it replaces on an entity of its type.
	fn writes_now(
		&self,
		space: SpaceId,
		migration: &Migration,
		old: &Old,
		writes: &[Write],
	) -> Result<bool, NodeError> {
		let faulty = |reason| NodeError::FaultyMigration {
			migration: migration.name.clone(),
			reason,
		};
		let given: BTreeSet<StatementId> = old.given.iter().map(|statement| statement.id).collect();
		let open = self.space(space)?;
		let secret = open.stored.secret_fields();
		let storage = open.stored.log().state().storage();
		let mut from_secrets = BTreeSet::new();
		for statement in &old.given {
			if secret.contains(&statement.field) || storage.is_secret(statement.id)? {
				from_secrets.insert(statement.id);
			}
		}
		let mut now = true;
		for write in writes {
			let of_label = write.replaces.is_empty()
				&& old.turned.is_some()
				&& (write.made.as_ref()).is_some_and(|made| made.of == old.turned);
			if !of_label && (write.replaces.is_empty() || !write.replaces.is_subset(&given)) {
				return Err(faulty(
					"a value it writes comes from statements it was not given",
				));
			}
			// A secret value goes nowhere it would be written in plain, as to a field of the
			// newer shape that the space does not yet define as secret.
			if !secret.contains(&write.field) && !write.replaces.is_disjoint(&from_secrets) {
				return Err(faulty(
					"it writes a secret value to a field that this space does not hold secret",
				));
			}
			// What it wrote would be migrated again.
			let migrated_again = write.made.as_ref().is_none_or(|made| {
				writes.iter().any(|other| {
					other.made.as_ref() == Some(made)
						&& other.field == fields::TYPE
						&& migration
							.of_types
							.iter()
							.any(|name| other.value.as_text() == Some(name.as_str()))
				})
			});
			if migration.replaces.contains(&write.field) && migrated_again {
				return Err(faulty(
					"it writes to a field it replaces, on an entity of a type it migrates",
				));
			}
			if secret.contains(&write.field) && !self.secrets_unlocked(space) {
				now = false;
			}
		}
		Ok(now)
	}

	/// What `migration` wrote before on `targets`, the entities it writes to now, from a
	/// statement in the history of one it is given, as a correction made meanwhile replaced
	/// it: by the statement given, the statements it wrote, with their entities.
	fn written_before(
		&self,
		space: SpaceId,
		migration: &Migration,
		old: &Old,
		targets: &BTreeSet<EntityId>,
	) -> Result<BTreeMap<StatementId, BTreeSet<(EntityId, StatementId)>>, NodeError> {
		let state = self.space(space)?.stored.log().state();
		let storage = state.storage();
		// The statements it wrote, by the statements they came from.
		let mut wrote_from: BTreeMap<StatementId, Vec<(EntityId, StatementId)>> = BTreeMap::new();
		for &entity in targets {
			for field in state.fields(entity)? {
				for statement in state.current(entity, &field)? {
					let noted = statement
						.qualifiers
						.get(&fields::MIGRATED_FROM)
						.and_then(migration::read_note);
					if let Some((name, from)) = noted
						&& name == migration.name
					{
						for id in from {
							wrote_from
								.entry(id)
								.or_default()
								.push((entity, statement.id));
						}
					}
				}
			}
		}
		let mut follows: BTreeMap<StatementId, BTreeSet<(EntityId, StatementId)>> = BTreeMap::new();
		if wrote_from.is_empty() {
			return Ok(follows);
		}
		for statement in &old.given {
			let mut seen = BTreeSet::new();
			let mut next = storage.replaced(statement.id)?;
			while let Some(id) = next.pop() {
				if seen.len() >= HISTORY_STEPS || !seen.insert(id) {
					continue;
				}
				if let Some(written) = wrote_from.get(&id) {
					follows
						.entry(statement.id)
						.or_default()
						.extend(written.iter().copied());
				}
				next.extend(storage.replaced(id)?);
			}
		}
		Ok(follows)
	}
}

/// Statements in the order they were recorded, then by ID.
fn in_order(mut statements: Vec<(Timestamp, Statement)>) -> Vec<Statement> {
	statements.sort_by_key(|(at, statement)| (*at, statement.id));
	statements
		.into_iter()
		.map(|(_, statement)| statement)
		.collect()
}
