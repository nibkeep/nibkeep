//! The history of a value: the statements that each statement replaced form a graph, as a
//! file's commits do in Git, which tells where competing values split, and the base they
//! merge from ([data model: histories]).
//!
//! [data model: histories]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/model.md#5-operations

use std::collections::{BTreeMap, BTreeSet, btree_map};

use nibkeep_base::{EntityId, StatementId};

use crate::storage::Statements;
use crate::{FieldName, State};

/// How many merges a merge of bases makes at most, bases of bases included, before it leaves
/// the rest out: more than any history that people make needs, and a bound on one that a
/// faulty replica makes, whose bases may split again and again.
const MOST_MERGES: usize = 64;

/// A graph of statements, each with the statements of the value it replaced.
pub type Graph = BTreeMap<StatementId, Vec<StatementId>>;

/// The history of one value: the statements of some fields of an entity, such as the
/// versions of a file, as a graph of what each replaced. A statement that this replica does
/// not hold, such as a secret one it has not opened or a purged one, is walked through,
/// never taken for one of the value's; one of another entity or field is left out with what
/// it replaced.
#[derive(Clone, Copy, Debug)]
pub struct History<'a, S> {
	state: &'a State<S>,
	entity: EntityId,
	fields: &'a [FieldName],
}

/// What a statement named as replaced is to a history.
enum Node {
	/// One of the value's.
	Kept,
	/// One that this replica does not hold.
	Unknown,
	/// One of another entity or field.
	Foreign,
}

impl<S: Statements> State<S> {
	/// The history of the value that an entity's `fields` hold.
	pub const fn history<'a>(
		&'a self,
		entity: EntityId,
		fields: &'a [FieldName],
	) -> History<'a, S> {
		History {
			state: self,
			entity,
			fields,
		}
	}
}

impl<S: Statements> History<'_, S> {
	fn node(&self, id: StatementId) -> Result<Node, S::Error> {
		Ok(match self.state.storage().get(id)? {
			None => Node::Unknown,
			Some(recorded)
				if recorded.statement.entity == self.entity
					&& self.fields.contains(&recorded.statement.field) =>
			{
				Node::Kept
			}
			Some(_) => Node::Foreign,
		})
	}

	/// The statements of the value that the statement with this ID replaced, ordered by ID:
	/// directly, or through statements that this replica does not hold.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	pub fn parents(&self, id: StatementId) -> Result<Vec<StatementId>, S::Error> {
		let mut parents = BTreeSet::new();
		let mut seen = BTreeSet::from([id]);
		let mut waiting = vec![id];
		while let Some(next) = waiting.pop() {
			for replaced in self.state.storage().replaced(next)? {
				if !seen.insert(replaced) {
					continue;
				}
				match self.node(replaced)? {
					Node::Kept => {
						parents.insert(replaced);
					}
					Node::Unknown => waiting.push(replaced),
					Node::Foreign => {}
				}
			}
		}
		Ok(parents.into_iter().collect())
	}

	/// The statements of the value that `heads` build on, themselves among them, each with
	/// its parents.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	pub fn graph(&self, heads: impl IntoIterator<Item = StatementId>) -> Result<Graph, S::Error> {
		let mut graph = Graph::new();
		self.reach(heads, &mut graph)?;
		Ok(graph)
	}

	/// Where `heads` split: the statements of the value that every one of them builds on, or
	/// is, that no other such statement builds on, ordered by ID; none if they share no
	/// history.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read.
	pub fn bases(&self, heads: &[StatementId]) -> Result<Vec<StatementId>, S::Error> {
		let sides: Vec<BTreeSet<StatementId>> =
			heads.iter().map(|&head| BTreeSet::from([head])).collect();
		self.bases_of(&sides, &mut Graph::new())
	}

	/// The base that `heads` merge from, as `read` gives each statement's value: the value
	/// where they split; or, where they split at several statements, as when two devices
	/// each merged the same pair, those merged by `merge` first, in the order of their IDs,
	/// each from where it splits from those before it, as Git's recursive merge does. `merge`
	/// takes two values with their base, if they have one, and gives their merge, which may
	/// mark what clashed. `None` if the heads share no history.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read, or what `read` or `merge` return.
	pub fn merge_base<T, E: From<S::Error>>(
		&self,
		heads: &[StatementId],
		read: &mut impl FnMut(StatementId) -> Result<T, E>,
		merge: &mut impl FnMut(Option<&T>, T, T) -> Result<T, E>,
	) -> Result<Option<T>, E> {
		let sides: Vec<BTreeSet<StatementId>> =
			heads.iter().map(|&head| BTreeSet::from([head])).collect();
		let mut budget = MOST_MERGES;
		self.merged_base(&sides, (read, merge), &mut Graph::new(), &mut budget)
	}

	/// The base that `sides` merge from, each side the statements behind it, as
	/// [`History::merge_base`] says of single statements: so a merge of several statements
	/// takes the next from where it splits from those before it. `graph` keeps the parents
	/// that were looked up, for the next call.
	///
	/// # Errors
	///
	/// Returns an error if the storage cannot be read, or what `read` or `merge` return.
	pub fn merge_base_of<T, E: From<S::Error>>(
		&self,
		sides: &[&[StatementId]],
		graph: &mut Graph,
		(read, merge): (
			&mut impl FnMut(StatementId) -> Result<T, E>,
			&mut impl FnMut(Option<&T>, T, T) -> Result<T, E>,
		),
	) -> Result<Option<T>, E> {
		let sides: Vec<BTreeSet<StatementId>> = sides
			.iter()
			.map(|side| side.iter().copied().collect())
			.collect();
		let mut budget = MOST_MERGES;
		self.merged_base(&sides, (read, merge), graph, &mut budget)
	}

	/// The statements that `heads` build on, themselves among them, with each one's parents
	/// added to `graph`, where those already there are not looked up again.
	fn reach(
		&self,
		heads: impl IntoIterator<Item = StatementId>,
		graph: &mut Graph,
	) -> Result<BTreeSet<StatementId>, S::Error> {
		let mut reached = BTreeSet::new();
		let mut waiting: Vec<StatementId> = heads.into_iter().collect();
		while let Some(id) = waiting.pop() {
			if !reached.insert(id) {
				continue;
			}
			let parents = match graph.entry(id) {
				btree_map::Entry::Occupied(known) => known.into_mut(),
				btree_map::Entry::Vacant(unknown) => unknown.insert(self.parents(id)?),
			};
			waiting.extend(parents.iter().copied());
		}
		Ok(reached)
	}

	/// Where `sides` split, each side a set of statements that it builds on, as
	/// [`History::bases`] says. What every side builds on also holds what each of those
	/// statements builds on, so the statements that none of the others builds on are those
	/// that none names as a parent; statements that build on each other, as only a faulty
	/// replica writes, are left out.
	fn bases_of(
		&self,
		sides: &[BTreeSet<StatementId>],
		graph: &mut Graph,
	) -> Result<Vec<StatementId>, S::Error> {
		let mut common: Option<BTreeSet<StatementId>> = None;
		for side in sides {
			let reached = self.reach(side.iter().copied(), graph)?;
			common = Some(match common {
				Some(common) => common.intersection(&reached).copied().collect(),
				None => reached,
			});
		}
		let common = common.unwrap_or_default();
		let built_on: BTreeSet<StatementId> = common
			.iter()
			.flat_map(|id| graph.get(id).into_iter().flatten().copied())
			.collect();
		Ok(common.difference(&built_on).copied().collect())
	}

	/// The base that `sides` merge from, as [`History::merge_base`] says, making at most
	/// `budget` more merges.
	fn merged_base<T, E: From<S::Error>>(
		&self,
		sides: &[BTreeSet<StatementId>],
		(read, merge): (
			&mut impl FnMut(StatementId) -> Result<T, E>,
			&mut impl FnMut(Option<&T>, T, T) -> Result<T, E>,
		),
		graph: &mut Graph,
		budget: &mut usize,
	) -> Result<Option<T>, E> {
		let mut bases = self.bases_of(sides, graph)?.into_iter();
		let Some(first) = bases.next() else {
			return Ok(None);
		};
		let mut merged = read(first)?;
		let mut side = BTreeSet::from([first]);
		for next in bases {
			if *budget == 0 {
				break;
			}
			*budget -= 1;
			let base = self.merged_base(
				&[side.clone(), BTreeSet::from([next])],
				(&mut *read, &mut *merge),
				graph,
				budget,
			)?;
			let theirs = read(next)?;
			merged = merge(base.as_ref(), merged, theirs)?;
			side.insert(next);
		}
		Ok(Some(merged))
	}
}
