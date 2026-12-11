//! Conflicts in a library's spaces: values whose edits clash, values edited apart from their
//! removal, and competing values, listed and shown three ways, the base and each side
//! (`docs/spec/model.md`, section 6). [`Edit::Settle`](super::entities::Edit::Settle)
//! settles one.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use nibkeep_base::{ChangeId, EntityId, SpaceId, StatementId};
use nibkeep_model::storage::Statements;
use nibkeep_model::{FieldName, Value, fields};
use nibkeep_time::{Day, Timestamp};

use super::entities::knows;
use super::{Author, Library};
use crate::NodeError;
use nibkeep_store::StoreError;

/// A value of a space that waits for a person to settle it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Conflict {
	/// The entity, or of entities merged together, the one they were merged into.
	pub entity: EntityId,
	/// The field.
	pub field: FieldName,
	/// The statement that shows the value: its edit with the smallest ID.
	pub statement: StatementId,
	/// Whether its edits clash.
	pub clash: bool,
	/// Whether an edit of it was made apart from its removal.
	pub removal: bool,
	/// Whether it competes with other values of a field with one value, with no history in
	/// common, as two claims do.
	pub competing: bool,
}

/// A conflict seen three ways: what the value was, each side, and what shows meanwhile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConflictView {
	/// The entity, or of entities merged together, the one they were merged into.
	pub entity: EntityId,
	/// The field.
	pub field: FieldName,
	/// What shows meanwhile: the merge, with the side of the edit with the smallest ID where
	/// edits clash.
	pub shown: Value,
	/// What the edits changed: the value where their histories split, or the merge of those
	/// where they split at several statements. `None` where nothing clashes, or the base is
	/// not known.
	pub base: Option<Value>,
	/// The edits behind the value, ordered by ID: one, or several made apart.
	pub edits: Vec<Side>,
	/// Of a text whose edits clash, the merge in pieces, with each side's text where they
	/// clash; empty otherwise.
	pub pieces: Vec<Piece>,
	/// The statements of the value's history that a removal took away, which an edit was
	/// made without, with when and by whom they were removed.
	pub removed: Vec<Side>,
	/// The other values of a field with one value that compete with this one, ordered by the
	/// IDs of their statements.
	pub competing: Vec<Side>,
}

/// A side of a conflict: an edit, a removed statement or a competing value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Side {
	/// The statement.
	pub statement: StatementId,
	/// Its value, if this replica holds it.
	pub value: Option<Value>,
	/// When it was recorded, or for a removal, when it was removed.
	pub at: Option<Timestamp>,
	/// Who recorded it, or removed it, as far as the space knows.
	pub author: Option<Author>,
}

/// A piece of a merged text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Piece {
	/// Text that merged.
	Clean(String),
	/// Text that the edits changed apart: the base's, and each side's, the edit with the
	/// smaller ID first.
	Clash {
		/// What the base held.
		base: String,
		/// What the edit with the smaller ID made of it.
		ours: String,
		/// What the other edit made of it.
		theirs: String,
	},
}

impl Library {
	/// The conflicts of a space on `day`, ordered by entity, field and statement, of entities
	/// that are not deleted: values whose edits clash, values edited apart from their removal,
	/// and competing values of fields with one value, of fields that do not govern the space
	/// (`docs/spec/model.md`, section 6).
	///
	/// # Errors
	///
	/// Returns an error if the library has no such space, or the space cannot be read.
	pub fn conflicts(&self, space: SpaceId, day: Day) -> Result<Vec<Conflict>, NodeError> {
		let open = self.space(space)?;
		open.stored
			.reading(|stored| {
				let log = stored.log();
				let state = log.state();
				let storage = state.storage();
				// The fields noted as perhaps in conflict as changes came in, and of the secret
				// values, which never reach the state file, those opened: or, where the noted
				// fields cannot be read, every field with several values, or with a value that
				// has a history.
				let candidates = match stored.noted_conflicts() {
					Ok(noted) => {
						let opened = storage.opened().map(Cow::Borrowed);
						let mut candidates = candidate_fields(state, opened)?;
						candidates.extend(noted);
						candidates
					}
					Err(StoreError::State(_)) => candidate_fields(
						state,
						storage
							.current_statements()?
							.into_iter()
							.map(|recorded| recorded.statement),
					)?,
					Err(error) => return Err(error.into()),
				};
				let mut conflicts = Vec::new();
				// A tree's files merge as the tree says, text by lines and words.
				let mut tree_files = Vec::new();
				for (entity, field) in candidates {
					if is_own(&field) {
						continue;
					}
					// A tree's file deleted apart from a version of it is in conflict with it,
					// which the tree tells: each commit replaces the revision it saw recorded
					// of the file, so a deletion and a version committed apart leave edits of
					// it that clash.
					if Library::is_tree_file_value(state, entity, &field)? {
						if !tree_files.contains(&entity) {
							tree_files.push(entity);
						}
						continue;
					}
					// Any other deleted entity is hidden, its conflicts with it.
					if state.is_deleted(entity)? {
						continue;
					}
					let definition = open.types.field(&field);
					let (shown, competing) = state.resolve_values(
						entity,
						&field,
						definition.as_ref(),
						day,
						&self.languages,
					)?;
					for (value, _) in &shown {
						let removed = state.unseen_removals(value, &mut |edit, removal| {
							knows(log, edit, removal)
						})?;
						if value.clash.is_some() || !removed.is_empty() || competing {
							conflicts.push(Conflict {
								entity,
								field: field.clone(),
								statement: value.statement.id,
								clash: value.clash.is_some(),
								removal: !removed.is_empty(),
								competing,
							});
						}
					}
				}
				Ok((conflicts, tree_files))
			})
			.and_then(|(mut conflicts, tree_files)| {
				for (entity, field, statement, removal) in self.tree_clashes(space, &tree_files)? {
					conflicts.push(Conflict {
						entity,
						field,
						statement,
						clash: true,
						removal,
						competing: false,
					});
				}
				conflicts.sort_by(|a, b| {
					(a.entity, &a.field, a.statement).cmp(&(b.entity, &b.field, b.statement))
				});
				Ok(conflicts)
			})
	}

	/// The conflict of the value of an entity's field that `statement` is behind, any of its
	/// edits, seen three ways on `day`; `None` if no current statement of the field is
	/// `statement`. A value with no conflict shows its edits and nothing else.
	///
	/// # Errors
	///
	/// Returns an error if the library has no such space, or the space cannot be read.
	pub fn conflict(
		&self,
		space: SpaceId,
		entity: EntityId,
		field: &FieldName,
		statement: StatementId,
		day: Day,
	) -> Result<Option<ConflictView>, NodeError> {
		let open = self.space(space)?;
		open.stored.reading(|stored| {
			let log = stored.log();
			let state = log.state();
			let storage = state.storage();
			let entity = state.canonical(entity)?;
			let definition = open.types.field(field);
			let values = state.values(entity, field, definition.as_ref())?;
			let Some(value) = values.iter().find(|value| value.heads.contains(&statement)) else {
				return Ok(None);
			};
			let mut authors: BTreeMap<nibkeep_crypto::KeyId, Option<Author>> = BTreeMap::new();
			let mut author_of_key =
				|key: nibkeep_crypto::KeyId| -> Result<Option<Author>, NodeError> {
					if let Some(known) = authors.get(&key) {
						return Ok(known.clone());
					}
					let author = self.author_with_key(open, stored, key)?;
					authors.insert(key, author.clone());
					Ok(author)
				};
			let mut side = |id: StatementId| -> Result<Side, NodeError> {
				let recorded = storage.get(id)?;
				let author = match log.author_of(id)? {
					Some(key) => author_of_key(key)?,
					None => None,
				};
				Ok(Side {
					statement: id,
					value: recorded
						.as_ref()
						.map(|recorded| recorded.statement.value.clone()),
					at: recorded.map(|recorded| recorded.at),
					author,
				})
			};
			let mut edits = Vec::new();
			for &head in &value.heads {
				edits.push(side(head)?);
			}
			// The values that compete with it, as the field shows them on the day.
			let (shown, competing) =
				state.resolve_values(entity, field, definition.as_ref(), day, &self.languages)?;
			let mut others = Vec::new();
			if competing {
				for (other, _) in &shown {
					if other.statement.id != value.statement.id {
						others.push(side(other.statement.id)?);
					}
				}
			}
			let removed_ids =
				state.unseen_removals(value, &mut |edit, removal| knows(log, edit, removal))?;
			let mut removed = Vec::new();
			for id in removed_ids {
				removed.push(removal_side(
					self,
					(open, stored),
					value_of(state, id)?,
					id,
				)?);
			}
			let (base, pieces) = match &value.clash {
				Some(clash) => (
					clash.base.as_ref().map(|(value, _)| value.clone()),
					clash.text.as_ref().map_or_else(Vec::new, pieces_of),
				),
				None => (None, Vec::new()),
			};
			Ok(Some(ConflictView {
				entity,
				field: field.clone(),
				shown: value.statement.value.clone(),
				base,
				edits,
				pieces,
				removed,
				competing: others,
			}))
		})
	}
}

/// Of current statements, the fields that may hold a conflict, by the entities they show
/// under: those with several values, or with a value that has a history.
fn candidate_fields<'a, S: Statements>(
	state: &nibkeep_model::State<S>,
	statements: impl IntoIterator<Item = Cow<'a, nibkeep_model::Statement>>,
) -> Result<BTreeSet<(EntityId, FieldName)>, NodeError>
where
	NodeError: From<S::Error>,
{
	let mut counted: BTreeMap<(EntityId, FieldName), (usize, bool)> = BTreeMap::new();
	for statement in statements {
		if is_own(&statement.field) || !state.is_current(statement.id)? {
			continue;
		}
		let entity = state.canonical(statement.entity)?;
		let count = counted
			.entry((entity, statement.field.clone()))
			.or_default();
		count.0 += 1;
		if !count.1 {
			count.1 = !state.storage().replaced(statement.id)?.is_empty();
		}
	}
	Ok(counted
		.into_iter()
		.filter(|(_, (count, history))| *count > 1 || *history)
		.map(|(field, _)| field)
		.collect())
}

/// Whether a field shows no conflict: one of an entity's own record, its types, its deletion
/// and its merge; or one that governs the space, whose values the rules of governing read,
/// as the several secrets keys given to a replica, and no person settles.
fn is_own(field: &FieldName) -> bool {
	[fields::TYPE, fields::DELETED, fields::MERGED_INTO].contains(field)
		|| fields::is_governing(field)
}

/// The value of a statement, if this replica holds it.
fn value_of<S: Statements>(
	state: &nibkeep_model::State<S>,
	id: StatementId,
) -> Result<Option<Value>, NodeError>
where
	NodeError: From<S::Error>,
{
	Ok(state
		.statement(id)?
		.map(|statement| statement.value.clone()))
}

/// A removed statement as a side of a conflict: its value, and the earliest removal of it
/// that an edit was made without, with its time and author.
fn removal_side(
	library: &Library,
	(open, stored): (&super::Space, &nibkeep_store::StoredLog),
	value: Option<Value>,
	id: StatementId,
) -> Result<Side, NodeError> {
	let log = stored.log();
	let removal = log.state().storage().removals(id)?.into_iter().next();
	let (at, author) = match removal {
		Some(removal) => {
			let author = match removal.change {
				Some(change) => match log.change(ChangeId::from_hash(change))? {
					Some(change) => library.author_with_key(open, stored, change.author())?,
					None => None,
				},
				None => None,
			};
			(Some(removal.at), author)
		}
		None => (None, None),
	};
	Ok(Side {
		statement: id,
		value,
		at,
		author,
	})
}

/// The pieces of a merged text, as text.
fn pieces_of(merged: &nibkeep_merge::Merged) -> Vec<Piece> {
	let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
	merged
		.pieces()
		.iter()
		.map(|piece| match piece {
			nibkeep_merge::Piece::Clean(clean) => Piece::Clean(text(clean)),
			nibkeep_merge::Piece::Clash(clash) => Piece::Clash {
				base: text(&clash.base),
				ours: text(&clash.ours),
				theirs: text(&clash.theirs),
			},
		})
		.collect()
}
