//! The branches of a tree's file: versions, paths and executable bits that devices recorded
//! apart, which merge three ways from where their histories split, as Git merges commits, and
//! are shown merged, never written ([technical design: trees]).
//!
//! [technical design: trees]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#15-trees

use std::collections::{BTreeMap, BTreeSet};

use nibkeep_base::{EntityId, Hash, SpaceId, StatementId};
use nibkeep_log::SpaceState;
use nibkeep_merge::Side;
use nibkeep_model::storage::Statements;
use nibkeep_model::{FieldName, Graph, State, Value};
use nibkeep_std::{CONTENT, EXECUTABLE, LINK_TARGET, SECRET_CONTENT, TREE_PATH};
use nibkeep_store::StateFile;

use super::diff::{MARKERS, is_text};
use super::index::Version;
use crate::NodeError;
use crate::library::Library;

/// How many branches of one file merge at most: more than people make apart, and a bound on
/// the work that a faulty replica can make every reading of the tree do. More clash whole.
const MOST_BRANCHES: usize = 16;

/// The fields that hold a version of a file or a link.
pub(super) const VERSIONS: [FieldName; 3] = [CONTENT, SECRET_CONTENT, LINK_TARGET];

/// What a version holds, as a merge takes it: its content or target, its executable bit
/// aside, with its text if it is text that a merge reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Piece {
	pub(super) version: Version,
	pub(super) text: Option<Vec<u8>>,
}

impl Piece {
	/// What bytes hold: text, if they are text.
	pub(super) fn of_bytes(bytes: Vec<u8>) -> Self {
		Self {
			version: Version::File {
				content: Hash::of(&bytes),
				executable: false,
			},
			text: is_text(&bytes).then_some(bytes),
		}
	}

	/// What a version holds that no merge reads: a link, or content that is no text or too
	/// large.
	pub(super) fn whole(version: &Version) -> Self {
		Self {
			version: version.with_bit(false),
			text: None,
		}
	}

	fn same(&self, other: &Self) -> bool {
		self.version == other.version
	}
}

/// Two sides that clash, with what merged cleanly in all three stages.
#[derive(Clone, Debug)]
pub(super) struct Clashed {
	pub(super) base: Option<Piece>,
	pub(super) ours: Piece,
	pub(super) theirs: Piece,
	/// Of text, the merge with Git's conflict markers, the base shown.
	pub(super) marked: Option<Vec<u8>>,
}

/// What two sides merge to.
pub(super) enum Merge {
	Clean(Piece),
	Clash(Box<Clashed>),
}

/// Merges two sides three ways: the side that changed counts, a change made alike counts
/// once, text merges by lines and words, and anything else clashes.
pub(super) fn merge(base: Option<&Piece>, ours: &Piece, theirs: &Piece) -> Merge {
	if ours.same(theirs) || base.is_some_and(|base| base.same(theirs)) {
		return Merge::Clean(ours.clone());
	}
	if base.is_some_and(|base| base.same(ours)) {
		return Merge::Clean(theirs.clone());
	}
	let from = match base {
		Some(base) => base.text.as_deref(),
		None => Some(&[][..]),
	};
	let (Some(from), Some(mine), Some(other)) = (from, &ours.text, &theirs.text) else {
		return Merge::Clash(Box::new(Clashed {
			base: base.cloned(),
			ours: ours.clone(),
			theirs: theirs.clone(),
			marked: None,
		}));
	};
	let merged = nibkeep_merge::merge(from, mine, other);
	match merged.text() {
		Some(text) => Merge::Clean(Piece::of_bytes(text)),
		None => Merge::Clash(Box::new(Clashed {
			base: base.map(|_| Piece::of_bytes(merged.taking(Side::Base))),
			ours: Piece::of_bytes(merged.taking(Side::Ours)),
			theirs: Piece::of_bytes(merged.taking(Side::Theirs)),
			marked: Some(merged.marked(&MARKERS)),
		})),
	}
}

/// What a value that merges whole becomes: the side that changed it, or a change made alike;
/// `None` if both changed it apart.
pub(super) fn whole<T: PartialEq + Clone>(base: Option<&T>, ours: &T, theirs: &T) -> Option<T> {
	if ours == theirs || base == Some(theirs) {
		Some(ours.clone())
	} else if base == Some(ours) {
		Some(theirs.clone())
	} else {
		None
	}
}

/// The merge of a file's branches, as every device shows it.
pub(super) struct Shown {
	/// The merge; where branches clash, the side asked for.
	pub(super) piece: Piece,
	/// Whether branches clash.
	pub(super) clash: bool,
}

/// What bringing branches onto a copy's content gives.
pub(super) enum Folded {
	/// Their merge, every branch in it.
	Clean(Piece),
	/// The first clash, with the branches taken in, the one that clashes last: those after it
	/// wait until it is settled.
	Clash(Box<Clashed>, Vec<StatementId>),
	/// This device holds no copy of the content of a version that the merge needs.
	Missing,
}

/// Where branches split, as a merge takes it.
enum Base {
	/// They share no history.
	Unrelated,
	/// This device cannot read it.
	Missing,
	/// What it held.
	At(Piece),
}

impl Base {
	fn piece(self) -> Option<Piece> {
		match self {
			Self::At(piece) => Some(piece),
			Self::Unrelated | Self::Missing => None,
		}
	}
}

/// The branches of one file's content or of a link's target, read as a merge needs them.
pub(super) struct Branches<'a> {
	library: &'a Library,
	space: SpaceId,
	state: &'a SpaceState<StateFile>,
	entity: EntityId,
	secret: bool,
	graph: Graph,
	pieces: BTreeMap<StatementId, Option<Piece>>,
}

impl Library {
	/// What a version holds, as a merge takes it; `None` if this device holds no copy of its
	/// content, or cannot read it now.
	pub(super) fn piece_of(
		&self,
		space: SpaceId,
		version: &Version,
		secret: bool,
	) -> Result<Option<Piece>, NodeError> {
		let Version::File { content, .. } = version else {
			return Ok(Some(Piece::whole(version)));
		};
		let stored = &self.space(space)?.stored;
		let held = if secret {
			self.secrets_unlocked(space)
				&& stored.has_secret_blob_key(content)
				&& stored.holds_blob(content)
		} else {
			stored.holds_ordinary_blob(content)
		};
		if !held {
			return Ok(None);
		}
		Ok(Some(match self.version_bytes(space, content, secret)? {
			Some(bytes) if is_text(&bytes) => Piece {
				version: version.with_bit(false),
				text: Some(bytes),
			},
			_ => Piece::whole(version),
		}))
	}

	/// The branches of the file or link `entity`, secret or not, with their histories as the
	/// space has them now: what a past or partial state of the tree holds is among them.
	pub(super) fn branches<'a>(
		&'a self,
		space: SpaceId,
		state: &'a SpaceState<StateFile>,
		(entity, secret): (EntityId, bool),
	) -> Branches<'a> {
		Branches {
			library: self,
			space,
			state,
			entity,
			secret,
			graph: Graph::new(),
			pieces: BTreeMap::new(),
		}
	}
}

impl Branches<'_> {
	/// What the version that a statement recorded holds; `None` if this device cannot read it.
	pub(super) fn piece(&mut self, id: StatementId) -> Result<Option<Piece>, NodeError> {
		if let Some(known) = self.pieces.get(&id) {
			return Ok(known.clone());
		}
		let version = self
			.state
			.statement(id)?
			.and_then(|statement| match &statement.value {
				Value::Blob { hash: content, .. } => Some(Version::File {
					content: *content,
					executable: false,
				}),
				Value::Text(target) => Some(Version::Link {
					target: target.clone(),
				}),
				_ => None,
			});
		let piece = match version {
			Some(version) => self.library.piece_of(self.space, &version, self.secret)?,
			None => None,
		};
		self.pieces.insert(id, piece.clone());
		Ok(piece)
	}

	/// What `sides` merge from: where their histories split, merged first where they split at
	/// several versions, a clash there taking the base's side.
	fn base(&mut self, sides: &[&[StatementId]]) -> Result<Base, NodeError> {
		let mut graph = std::mem::take(&mut self.graph);
		let state = self.state;
		let mut merge_bases = |base: Option<&Option<Piece>>,
		                       ours: Option<Piece>,
		                       theirs: Option<Piece>|
		 -> Result<Option<Piece>, NodeError> {
			let (Some(ours), Some(theirs)) = (ours, theirs) else {
				return Ok(None);
			};
			Ok(Some(
				match merge(base.and_then(Option::as_ref), &ours, &theirs) {
					Merge::Clean(merged) => merged,
					Merge::Clash(found) => found.base.unwrap_or(found.ours),
				},
			))
		};
		let entity = self.entity;
		let mut read = |id: StatementId| self.piece(id);
		let base = state.history(entity, &VERSIONS).merge_base_of(
			sides,
			&mut graph,
			(&mut read, &mut merge_bases),
		);
		self.graph = graph;
		Ok(match base? {
			None => Base::Unrelated,
			Some(None) => Base::Missing,
			Some(Some(piece)) => Base::At(piece),
		})
	}

	/// The merge of the branches whose newest versions `heads` recorded, in the order of their
	/// IDs, each from where it splits from those before it, so that every device shows the
	/// same; where branches clash, `side`, of the one merged so far. `None` if this device
	/// cannot read what the merge needs. More than sixteen branches clash whole.
	pub(super) fn shown(
		&mut self,
		heads: &[StatementId],
		side: Side,
	) -> Result<Option<Shown>, NodeError> {
		let mut heads = heads.to_vec();
		heads.sort();
		heads.dedup();
		let Some(&first) = heads.first() else {
			return Ok(None);
		};
		let Some(mut piece) = self.piece(first)? else {
			return Ok(None);
		};
		if heads.len() > MOST_BRANCHES {
			return Ok(Some(Shown { piece, clash: true }));
		}
		let mut clash = false;
		for at in 1..heads.len() {
			let base = self.base(&[&heads[..at], &heads[at..=at]])?;
			let (Some(theirs), false) = (self.piece(heads[at])?, matches!(base, Base::Missing))
			else {
				return Ok(None);
			};
			piece = match merge(base.piece().as_ref(), &piece, &theirs) {
				Merge::Clean(merged) => merged,
				Merge::Clash(found) => {
					clash = true;
					match (side, found.base) {
						(Side::Base, Some(base)) => base,
						_ => found.ours,
					}
				}
			};
		}
		Ok(Some(Shown { piece, clash }))
	}

	/// Brings onto `mine`, which builds on the versions that `before` recorded, or on
	/// `mine_from` where those are not known, each of the branches `heads` that it does not
	/// build on, in their order, each from where it splits from what is there, until one
	/// clashes.
	pub(super) fn onto(
		&mut self,
		(mine, mine_from): (Piece, Option<&Piece>),
		before: &[StatementId],
		heads: &[StatementId],
	) -> Result<Folded, NodeError> {
		let built_on: BTreeSet<StatementId> = self
			.state
			.history(self.entity, &VERSIONS)
			.graph(before.iter().copied())?
			.into_keys()
			.collect();
		let mut side = before.to_vec();
		let mut piece = mine;
		let mut taken = Vec::new();
		for &head in heads.iter().filter(|head| !built_on.contains(head)) {
			let base = if side.is_empty() {
				mine_from.cloned()
			} else {
				match self.base(&[&side, &[head]])? {
					Base::Missing => return Ok(Folded::Missing),
					base => base.piece(),
				}
			};
			let Some(theirs) = self.piece(head)? else {
				return Ok(Folded::Missing);
			};
			taken.push(head);
			side.push(head);
			match merge(base.as_ref(), &piece, &theirs) {
				Merge::Clean(merged) => piece = merged,
				Merge::Clash(found) => return Ok(Folded::Clash(found, taken)),
			}
		}
		Ok(Folded::Clean(piece))
	}
}

/// What the branches of a field that merges whole become, in the order of their IDs: their
/// merge, or where two changed it apart, the first; and whether any did. `missing` stands
/// where branches share no history, if it is given.
fn whole_branches<S: Statements, T: PartialEq + Clone>(
	state: &State<S>,
	(entity, field): (EntityId, &FieldName),
	heads: &[(StatementId, T)],
	(value_of, missing): (impl Fn(&Value) -> Option<T>, Option<T>),
) -> Result<Option<(T, bool, Option<T>)>, NodeError>
where
	NodeError: From<S::Error>,
{
	let Some((_, first)) = heads.first() else {
		return Ok(None);
	};
	let mut shown = first.clone();
	let mut clash = false;
	let mut split = None;
	if heads.iter().all(|(_, value)| value == first) {
		return Ok(Some((shown, false, None)));
	}
	let fields = [field.clone()];
	let history = state.history(entity, &fields);
	let mut graph = Graph::new();
	let ids: Vec<StatementId> = heads.iter().map(|(id, _)| *id).collect();
	let mut read = |id: StatementId| -> Result<Option<T>, S::Error> {
		Ok(state
			.statement(id)?
			.and_then(|statement| value_of(&statement.value)))
	};
	let mut merge_bases = |base: Option<&Option<T>>,
	                       ours: Option<T>,
	                       theirs: Option<T>|
	 -> Result<Option<T>, S::Error> {
		let (Some(ours), Some(theirs)) = (ours, theirs) else {
			return Ok(None);
		};
		let base = base.and_then(Option::as_ref);
		Ok(whole(base, &ours, &theirs).or_else(|| base.cloned()))
	};
	for (at, (id, theirs)) in heads.iter().enumerate().skip(1).take(MOST_BRANCHES) {
		let base = history
			.merge_base_of(
				&[&ids[..at], &[*id]],
				&mut graph,
				(&mut read, &mut merge_bases),
			)?
			.flatten()
			.or_else(|| missing.clone());
		if let Some(merged) = whole(base.as_ref(), &shown, theirs) {
			shown = merged;
		} else {
			clash = true;
			split = split.or(base);
		}
	}
	Ok(Some((shown, clash, split)))
}

/// The executable bit that a file's branches of it merge to: a bit that nobody set is not
/// set, so two that differ never clash, as one of them is what both started from.
pub(super) fn merged_bit(
	state: &SpaceState<StateFile>,
	entity: EntityId,
	heads: &[(StatementId, bool)],
) -> Result<bool, NodeError> {
	let value_of = |value: &Value| match value {
		Value::Boolean(set) => Some(*set),
		_ => None,
	};
	let merged = whole_branches(state, (entity, &EXECUTABLE), heads, (value_of, Some(false)))?;
	Ok(merged.is_some_and(|(set, _, _)| set))
}

/// The path that a file's branches of it merge to, whether two moved it apart, and if so,
/// from where, if that is known.
pub(super) fn merged_path(
	state: &SpaceState<StateFile>,
	entity: EntityId,
	heads: &[(StatementId, String)],
) -> Result<Option<(String, bool, Option<String>)>, NodeError> {
	let value_of = |value: &Value| match value {
		Value::Text(path) => Some(path.clone()),
		_ => None,
	};
	whole_branches(state, (entity, &TREE_PATH), heads, (value_of, None))
}
