//! The values of a field, found by the history of its statements: current statements that
//! share history are edits of one value, which merge, and a value edited apart from its
//! removal is in conflict with it ([data model: current values]).
//!
//! [data model: current values]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/model.md#6-current-values

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, btree_map};

use nibkeep_base::{EntityId, Hash, StatementId, cbor};

use crate::history::{Graph, History};
use crate::storage::Statements;
use crate::{FieldDef, FieldName, Multiplicity, Qualifiers, State, Statement, Value, fields};

/// How many edits of one value merge at most: more than people make apart, and a bound on
/// the work a faulty replica can make every view of the value do. More clash whole.
const MOST_EDITS: usize = 16;

/// A value of a field: one current statement, or the merge of several that edited it apart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldValue<'a> {
	/// The statement that shows the value: the only one behind it, or else the merge of those
	/// behind it, under the smallest of their IDs, of the entity and field they are of.
	pub statement: Cow<'a, Statement>,
	/// The current statements behind the value, ordered by ID, the first the statement's own.
	/// An edit of the value names them all, as what it replaces.
	pub heads: Vec<StatementId>,
	/// Where the edits behind the value clash, if they do: the statement then shows the value
	/// as the edit with the smallest ID has it where they clash.
	pub clash: Option<Clash>,
}

/// Edits of one value that clash: both changed it apart, or the same part of a text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Clash {
	/// What they changed: the value and qualifiers where their histories split, or the merge
	/// of those where they split at several statements.
	pub base: Option<(Value, Qualifiers)>,
	/// Of a text, the merge in pieces, with the clashes in place and each side's text in
	/// them; `None` where the values merge whole.
	pub text: Option<nibkeep_merge::Merged>,
}

/// A value and its qualifiers, which merge as one.
type Content = (Value, Qualifiers);

/// What merging two edits of a value gives.
enum Merge {
	/// Their merge.
	Clean(Content),
	/// A clash, and what shows meanwhile: the first edit's side where they clash.
	Clash {
		shown: Content,
		text: Option<nibkeep_merge::Merged>,
	},
}

impl<'a> FieldValue<'a> {
	/// A value of one statement.
	#[must_use]
	pub fn single(statement: Cow<'a, Statement>) -> Self {
		Self {
			heads: vec![statement.id],
			statement,
			clash: None,
		}
	}

	/// Whether several statements are behind the value.
	#[must_use]
	pub fn is_merged(&self) -> bool {
		self.heads.len() > 1
	}
}

impl<S: Statements> State<S> {
	/// The values of an entity's field, and of the entities merged into it, ordered by the IDs
	/// of their statements: its current statements, those that share history merged into
	/// one, in the order of their IDs, each from where it splits from those before it
	/// (`docs/spec/model.md`, section 6). A value and its qualifiers merge as one: where one
	/// edit left them as they were, the other's counts; where both made the same change, it
	/// counts once. Text merges by lines and words, as `nibkeep-merge` does, where both
	/// edits' qualifiers agree, unless `definition` marks the field's values as codes;
	/// other values, and NibKeep's own fields, merge whole. The statements of a field whose
	/// last writer wins never merge. More than 16 edits of one value clash whole, the first
	/// shown.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	pub fn values(
		&self,
		entity: EntityId,
		field: &FieldName,
		definition: Option<&FieldDef>,
	) -> Result<Vec<FieldValue<'_>>, S::Error> {
		let current = self.current(entity, field)?;
		let last_writer_wins =
			definition.map(FieldDef::multiplicity) == Some(Multiplicity::LastWriterWins);
		if current.len() < 2 || last_writer_wins {
			return Ok(current.into_iter().map(FieldValue::single).collect());
		}
		let text = definition.is_none_or(|definition| !definition.is_code())
			&& !fields::is_reserved(field);
		// Each entity merged into another keeps a history of its own.
		let mut of_entity: BTreeMap<EntityId, Vec<Cow<'_, Statement>>> = BTreeMap::new();
		for statement in current {
			of_entity
				.entry(statement.entity)
				.or_default()
				.push(statement);
		}
		let fields = [field.clone()];
		let mut values = Vec::new();
		for (member, statements) in of_entity {
			if statements.len() < 2 {
				values.extend(statements.into_iter().map(FieldValue::single));
				continue;
			}
			let history = self.history(member, &fields);
			let mut graph = history.graph(statements.iter().map(|statement| statement.id))?;
			let heads: Vec<StatementId> = statements.iter().map(|statement| statement.id).collect();
			for group in sharing(&heads, |id| graph.get(&id).map_or(&[], Vec::as_slice)) {
				let heads: Vec<Cow<'_, Statement>> = group
					.into_iter()
					.map(|index| statements[index].clone())
					.collect();
				values.push(if heads.len() == 1 {
					FieldValue::single(heads[0].clone())
				} else {
					self.merge_heads(&history, &mut graph, &heads, text)?
				});
			}
		}
		values.sort_by_key(|value| value.statement.id);
		Ok(values)
	}

	/// The merge of statements that share history, ordered by ID.
	fn merge_heads<'a>(
		&'a self,
		history: &History<'_, S>,
		graph: &mut Graph,
		heads: &[Cow<'a, Statement>],
		text: bool,
	) -> Result<FieldValue<'a>, S::Error> {
		let ids: Vec<StatementId> = heads.iter().map(|head| head.id).collect();
		let first = &heads[0];
		let (entity, field) = (first.entity, first.field.clone());
		let mut shown: Content = (first.value.clone(), first.qualifiers.clone());
		if heads.len() > MOST_EDITS {
			return Ok(FieldValue {
				statement: heads[0].clone(),
				heads: ids,
				clash: Some(Clash {
					base: None,
					text: None,
				}),
			});
		}
		let mut clash = None;
		let mut read = |id: StatementId| -> Result<Option<Content>, S::Error> {
			Ok(self
				.statement(id)?
				.map(|statement| (statement.value.clone(), statement.qualifiers.clone())))
		};
		// Bases merged into one take the base's side of what clashes, what both sides
		// changed from.
		let mut merge_bases = |base: Option<&Option<Content>>,
		                       ours: Option<Content>,
		                       theirs: Option<Content>|
		 -> Result<Option<Content>, S::Error> {
			let base = base.and_then(Option::as_ref);
			Ok(match (ours, theirs) {
				(Some(ours), Some(theirs)) => Some(match merge(base, ours, theirs, text) {
					Merge::Clean(merged) => merged,
					Merge::Clash {
						shown,
						text: Some(merged),
					} => (
						Value::Text(utf8(merged.taking(nibkeep_merge::Side::Base))),
						shown.1,
					),
					Merge::Clash { shown, text: None } => base.cloned().unwrap_or(shown),
				}),
				(ours, theirs) => ours.or(theirs),
			})
		};
		for (at, head) in heads.iter().enumerate().skip(1) {
			let base = history
				.merge_base_of(
					&[&ids[..at], &[head.id]],
					graph,
					(&mut read, &mut merge_bases),
				)?
				.flatten();
			let theirs = (head.value.clone(), head.qualifiers.clone());
			shown = match merge(base.as_ref(), shown, theirs, text) {
				Merge::Clean(merged) => merged,
				Merge::Clash { shown, text } => {
					clash.get_or_insert(Clash { base, text });
					shown
				}
			};
		}
		let statement = Statement::new(ids[0], entity, field, shown.0).with_qualifiers(shown.1);
		Ok(FieldValue {
			statement: Cow::Owned(statement),
			heads: ids,
			clash,
		})
	}

	/// The statements of a value's history that a retraction took away while an edit behind
	/// the value did not know of it, ordered by ID: an edit in a change that does not build on
	/// the retraction's, as `builds_on(change, earlier)` tells of two changes, or, where
	/// either came in no change, one that is not the retraction's. A value edited apart from
	/// its removal is in conflict with it, until an edit that knows of the removal replaces
	/// the value, or the value is removed. A retraction that could not supersede the
	/// statement, as one that names another entity, is passed over, and so is one whose change
	/// replaced the statement with another of the value's entity and field: that is an edit,
	/// as a secret edit retracts what it replaces beside it. Of more than 16 edits, which clash
	/// whole, it looks at the first 16.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read, or what `builds_on` returns.
	pub fn unseen_removals<E: From<S::Error>>(
		&self,
		value: &FieldValue<'_>,
		builds_on: &mut (impl FnMut(Hash, Hash) -> Result<bool, E> + ?Sized),
	) -> Result<Vec<StatementId>, E> {
		let (entity, field) = (value.statement.entity, &value.statement.field);
		// Told first, as the value's history may be long, and most fields have no such
		// removal.
		if !self.storage().may_have_removed_edited(entity, field)? {
			return Ok(Vec::new());
		}
		let fields = [field.clone()];
		let history = self.history(entity, &fields);
		let graph = history.graph(value.heads.iter().copied())?;
		// The changes that took away each statement behind the edits, of the few that any did:
		// asked once of each, however many edits build on it.
		let mut removals: BTreeMap<StatementId, Vec<Option<Hash>>> = BTreeMap::new();
		// Read once there is a retraction that counts.
		let mut edits = None;
		for &behind in graph.keys() {
			let Some(statement) = self.storage().get(behind)? else {
				continue;
			};
			let secret = self.storage().is_secret(behind)?;
			for removal in self.storage().removals(behind)? {
				if !removal
					.scope
					.covers(Some(statement.statement.entity), secret)
				{
					continue;
				}
				// Whether it was an edit is asked before whether a change builds on it: each
				// edit of a secret value makes a retraction, and the other may take a walk
				// through all the changes between them.
				if edits.is_none() {
					edits = Some(self.edits(entity, field)?);
				}
				let edited = removal.change.is_some_and(|change| {
					edits
						.as_ref()
						.and_then(|edits| edits.get(&behind))
						.is_some_and(|changes| changes.contains(&change))
				});
				if !edited {
					removals.entry(behind).or_default().push(removal.change);
				}
			}
		}
		let mut removed = BTreeSet::new();
		for &head in value.heads.iter().take(MOST_EDITS) {
			if removals.is_empty() {
				break;
			}
			let Some(edit) = self.storage().get(head)? else {
				continue;
			};
			let edit = edit.change;
			for ancestor in ancestors(&graph, head) {
				let mut unseen = false;
				for &removal in removals.get(&ancestor).into_iter().flatten() {
					let knew = match (edit, removal) {
						(Some(edit), Some(removal)) => edit == removal || builds_on(edit, removal)?,
						(edit, removal) => edit == removal,
					};
					if !knew {
						unseen = true;
						break;
					}
				}
				if unseen {
					removals.remove(&ancestor);
					removed.insert(ancestor);
				}
			}
		}
		Ok(removed.into_iter().collect())
	}

	/// Of `ids`, the statements of an entity's field that a removal took away, ordered by ID:
	/// a retraction that could supersede them, in a change that replaced them with no
	/// statement of their field, as an edit does. An app that names one as what it replaces
	/// showed the value before it was removed.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	pub fn removed(
		&self,
		entity: EntityId,
		field: &FieldName,
		ids: &[StatementId],
	) -> Result<Vec<StatementId>, S::Error> {
		let mut removed = BTreeSet::new();
		let mut edits = None;
		for &id in ids {
			let Some(statement) = self.storage().get(id)? else {
				continue;
			};
			if statement.statement.field != *field
				|| self.canonical(statement.statement.entity)? != entity
			{
				continue;
			}
			let secret = self.storage().is_secret(id)?;
			for removal in self.storage().removals(id)? {
				if !removal
					.scope
					.covers(Some(statement.statement.entity), secret)
				{
					continue;
				}
				if edits.is_none() {
					edits = Some(self.edits(statement.statement.entity, field)?);
				}
				let edited = removal.change.is_some_and(|change| {
					edits
						.as_ref()
						.and_then(|edits| edits.get(&id))
						.is_some_and(|changes| changes.contains(&change))
				});
				if !edited {
					removed.insert(id);
					break;
				}
			}
		}
		Ok(removed.into_iter().collect())
	}

	/// The statements that those of an entity's field replaced, each with the changes that
	/// asserted a statement of the field that replaced it.
	fn edits(
		&self,
		entity: EntityId,
		field: &FieldName,
	) -> Result<BTreeMap<StatementId, BTreeSet<Hash>>, S::Error> {
		let mut edits: BTreeMap<StatementId, BTreeSet<Hash>> = BTreeMap::new();
		for id in self.storage().of_field(entity, field)? {
			let replaced = self.storage().replaced(id)?;
			if replaced.is_empty() {
				continue;
			}
			let mut changes: BTreeSet<Hash> =
				self.storage().asserted_again(id)?.into_iter().collect();
			changes.extend(self.storage().get(id)?.and_then(|recorded| recorded.change));
			for statement in replaced {
				edits
					.entry(statement)
					.or_default()
					.extend(changes.iter().copied());
			}
		}
		Ok(edits)
	}
}

/// The statements that `head` builds on in `graph`, which holds them all, itself left out.
fn ancestors(graph: &Graph, head: StatementId) -> BTreeSet<StatementId> {
	let mut found = BTreeSet::new();
	let mut waiting: Vec<StatementId> = graph.get(&head).cloned().unwrap_or_default();
	while let Some(id) = waiting.pop() {
		if found.insert(id) {
			waiting.extend(graph.get(&id).into_iter().flatten().copied());
		}
	}
	found
}

/// The statements `heads`, by their places there, in groups that share history: two that
/// build on a statement in common are in one group. Groups and their members are ordered
/// as `heads` are. It takes one walk through the history, however many build on it: what a
/// statement `replaced` is asked once of each.
fn sharing<'a>(
	heads: &[StatementId],
	mut replaced: impl FnMut(StatementId) -> &'a [StatementId],
) -> Vec<Vec<usize>> {
	let mut group: Vec<usize> = (0..heads.len()).collect();
	let find = |group: &mut Vec<usize>, mut at: usize| {
		while group[at] != at {
			group[at] = group[group[at]];
			at = group[at];
		}
		at
	};
	// Each statement of the history, with the first head that builds on it. What that one
	// builds on in turn was reached with it, by a head of its group: so a walk ends there.
	let mut first: BTreeMap<StatementId, usize> = BTreeMap::new();
	let mut waiting: Vec<StatementId> = Vec::new();
	for (index, &head) in heads.iter().enumerate() {
		waiting.extend(replaced(head));
		while let Some(ancestor) = waiting.pop() {
			match first.entry(ancestor) {
				btree_map::Entry::Occupied(other) => {
					let (one, two) = (find(&mut group, index), find(&mut group, *other.get()));
					group[one.max(two)] = one.min(two);
				}
				btree_map::Entry::Vacant(reached) => {
					reached.insert(index);
					waiting.extend(replaced(ancestor));
				}
			}
		}
	}
	let mut groups: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
	for index in 0..heads.len() {
		let root = find(&mut group, index);
		groups.entry(root).or_default().push(index);
	}
	groups.into_values().collect()
}

/// What two edits of a value merge to, from their base, if they have one: `text` says
/// whether text merges by lines and words, or whole.
fn merge(base: Option<&Content>, ours: Content, theirs: Content, text: bool) -> Merge {
	let (kept, mine, other) = (base.map(key), key(&ours), key(&theirs));
	if kept.as_ref() == Some(&mine) {
		return Merge::Clean(theirs);
	}
	if kept.as_ref() == Some(&other) || mine == other {
		return Merge::Clean(ours);
	}
	if text
		&& mine.1 == other.1
		&& let (Some((Value::Text(was), _)), Value::Text(one), Value::Text(two)) =
			(base, &ours.0, &theirs.0)
	{
		let merged = nibkeep_merge::merge(was.as_bytes(), one.as_bytes(), two.as_bytes());
		return match merged.text() {
			Some(text) => Merge::Clean((Value::Text(utf8(text)), ours.1)),
			None => Merge::Clash {
				shown: (
					Value::Text(utf8(merged.taking(nibkeep_merge::Side::Ours))),
					ours.1,
				),
				text: Some(merged),
			},
		};
	}
	Merge::Clash {
		shown: ours,
		text: None,
	}
}

/// What tells two contents apart: the value, as [`Value::to_compare`] gives it, and the
/// qualifiers, without the notes about it, in canonical CBOR.
fn key((value, qualifiers): &Content) -> (Vec<u8>, Vec<u8>) {
	(
		value.to_compare(),
		cbor::to_vec(&qualifiers.without_notes()),
	)
}

/// Text that a merge of texts made, which is UTF-8 as they are.
fn utf8(bytes: Vec<u8>) -> String {
	String::from_utf8(bytes)
		.unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned())
}

#[cfg(test)]
mod tests {
	use std::collections::BTreeMap;

	use nibkeep_base::StatementId;

	use super::sharing;

	/// A value edited in turn many times, and then apart by as many: each statement of its
	/// history is looked at once, not once for each edit that builds on it.
	#[test]
	fn one_walk_tells_which_edits_share_a_history() {
		let id = |n: u32| {
			let mut bytes = [0; 16];
			bytes[..4].copy_from_slice(&n.to_be_bytes());
			StatementId::from_bytes(bytes)
		};
		let mut graph: BTreeMap<StatementId, Vec<StatementId>> = BTreeMap::new();
		for n in 1..1_000 {
			graph.insert(id(n), vec![id(n - 1)]);
		}
		let heads: Vec<StatementId> = (1_000..2_000).map(id).collect();
		for &head in &heads {
			graph.insert(head, vec![id(999)]);
		}
		let mut asked = 0;
		let groups = sharing(&heads, |id| {
			asked += 1;
			graph.get(&id).map_or(&[], Vec::as_slice)
		});
		assert_eq!(groups, [(0..1_000).collect::<Vec<_>>()]);
		assert_eq!(asked, 2_000);
	}
}
