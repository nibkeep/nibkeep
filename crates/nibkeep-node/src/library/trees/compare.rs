//! Comparing the copy of a tree on this device with the tree and with the index: what a
//! commit would record, what changed in the tree since the copy was written, and which
//! copies are a version the tree knows ([technical design: trees]).
//!
//! [technical design: trees]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#15-trees

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;
use std::time::SystemTime;

use nibkeep_base::{EntityId, Hash, SpaceId, StatementId};
use nibkeep_model::Value;
use nibkeep_model::storage::Statements as _;
use nibkeep_std::{CONTENT, LINK_TARGET, SECRET_CONTENT, TREE_PATH};

use super::index::{Clashes, Entry, Index, Unsettled, Version};
use super::locate::{Listings, Located, located_in};
use super::repositories::remove_stopped_clone;
use super::secrecy::{Rules, is_nibsecret};
use super::walk::{Found, FoundKind, Walked, hash_found, look, nanos, walk};
use super::{Change, Current, Purged, TreeClash, TreeConflict, TreeState};
use crate::NodeError;
use crate::library::Library;

/// Looks at the paths the tree or the index holds that the walk did not reach, as where a
/// `.nibignore` came to name them, name by name as their folders list them; returns the paths
/// that cannot be told, which are neither changes nor gone.
fn look_tracked(
	tracked: BTreeSet<&String>,
	(root, listings): (&Path, &Listings),
	(entries, purged, left_out): (&BTreeMap<String, Entry>, &Purged, &BTreeSet<String>),
	(found, compared): (&mut BTreeMap<String, Found>, &mut Compared),
) -> BTreeSet<String> {
	let mut unreachable = BTreeSet::new();
	for path in tracked {
		// Copies whose content a purge took away, which could not be deleted yet, are
		// neither changes to commit nor the tree's to write.
		let held_purged = entries.get(path).is_some_and(|entry| purged.holds(entry));
		if held_purged {
			let why = "its content was purged; it is deleted once it can be".to_owned();
			compared.skipped.push((path.clone(), why));
			unreachable.insert(path.clone());
			continue;
		}
		if found.contains_key(path) || left_out.contains(path) {
			continue;
		}
		match located_in(listings, root, path) {
			Located::Here(on_disk) => match look(&on_disk) {
				Ok(at) => {
					found.insert(path.clone(), at);
				}
				Err(why) => {
					compared.skipped.push((path.clone(), why));
					unreachable.insert(path.clone());
				}
			},
			Located::Absent => {}
			// What cannot be read is not taken as gone.
			Located::Unknown(why) => {
				compared.skipped.push((path.clone(), why));
				unreachable.insert(path.clone());
			}
		}
	}
	unreachable
}

/// Shows what NibKeep wrote beside copies, until it is gone or renamed, when its mark goes.
fn show_marked(
	marked: BTreeMap<String, String>,
	(root, listings): (&Path, &Listings),
	compared: &mut Compared,
) {
	for (path, why) in marked {
		if located_in(listings, root, &path) == Located::Absent {
			compared.unmarked.push(path);
		} else {
			let why = format!("{why}; rename it to keep it in the tree");
			compared.marked.push((path, why));
		}
	}
}

/// What is at each of some paths.
type AtPaths<T> = Vec<(String, T)>;

/// A change that a commit would record, with what it needs.
#[derive(Clone, Debug)]
pub(super) struct Pending {
	pub(super) path: String,
	pub(super) change: Change,
	/// The file or link it changes, as the index or the state names it.
	pub(super) entity: Option<EntityId>,
	/// What the copy holds there, if anything.
	pub(super) found: Option<Found>,
	/// The hash of the copy's content, if it was read.
	pub(super) hash: Option<Hash>,
	/// The version that the change is from, if it is from one.
	pub(super) base: Option<Version>,
	/// Whether an update would bring something to what it changes.
	pub(super) stale: bool,
	/// Whether a conflict waits there for the person.
	pub(super) unsettled: bool,
	/// The statements that the copy builds on, which a commit replaces; empty if they are
	/// not known, or there are none.
	pub(super) heads: BTreeSet<StatementId>,
	/// What it settles, if it records the settlement of a conflict.
	pub(super) settles: Option<Settles>,
	/// Whether it is of a secret file, or would go in as one, as the tree's rules say
	/// without what a commit chooses.
	pub(super) secret: bool,
}

/// What a change settles: what clashed, and the other files at its path, which go.
#[derive(Clone, Debug)]
pub(super) struct Settles {
	pub(super) clashes: Clashes,
	pub(super) others: Vec<EntityId>,
}

/// How a copy stands to the tree.
enum Standing {
	/// It builds on all that the tree holds of its file.
	Current,
	/// It holds what the tree does, recorded again since, as by another device that made the
	/// same change: it builds on these statements.
	Same(BTreeSet<StatementId>),
	/// An update would bring something; of a move that waits for the person's agreement, as
	/// `held` says, nothing that a commit has to wait for.
	Behind { held: bool },
}

impl Standing {
	/// How the copy whose entry is `entry`, at `path`, stands to the tree.
	fn of(state: &TreeState, path: &str, entry: &Entry) -> Self {
		let entity = entry.entity;
		if !state.by_entity.contains_key(&entity) {
			// Deleted in the tree, which the copy knows once an update told it.
			let seen = state
				.heads
				.get(&entity)
				.is_some_and(|heads| heads.all().all(|head| entry.heads.contains(&head)));
			return if seen {
				Self::Current
			} else {
				Self::Behind { held: false }
			};
		}
		let now = state.all_heads(entity);
		let holds = state.has_version(entity, &entry.version);
		let clashes = state.clashes(entity);
		if !entry.heads.is_empty() && now.is_subset(&entry.heads) && (holds || clashes) {
			return Self::Current;
		}
		// A file with no version that an update could write, as one whose content was purged,
		// or one that a change made secret with none of a secret file's, brings nothing.
		let nothing = state.own.get(&entity).is_some_and(Option::is_none);
		if (holds || nothing) && !clashes && state.at(entity, path) {
			return Self::Same(now);
		}
		let held = holds && !clashes && (state.is_secret(entity) || is_nibsecret(path));
		Self::Behind { held }
	}

	const fn is_behind(&self) -> bool {
		matches!(self, Self::Behind { .. })
	}

	const fn is_stale(&self) -> bool {
		matches!(self, Self::Behind { held: false })
	}

	/// The statements that the copy whose entry is `entry` builds on.
	fn heads(self, entry: &Entry) -> BTreeSet<StatementId> {
		match self {
			Self::Same(now) => now,
			Self::Current | Self::Behind { .. } => entry.heads.clone(),
		}
	}
}

/// What comparing a tree's copy with the tree and the index found.
#[derive(Debug, Default)]
pub(super) struct Compared {
	pub(super) pending: Vec<Pending>,
	pub(super) behind: BTreeSet<String>,
	/// The conflicts of the copy, by path.
	pub(super) conflicts: Vec<TreeConflict>,
	pub(super) skipped: Vec<(String, String)>,
	pub(super) read: usize,
	/// The entries to write to the index: copies found as a version of the tree.
	pub(super) refreshed: Vec<(String, Entry)>,
	/// Whether the index holds the whole copy, so that a path it lacks was never written
	/// here.
	pub(super) known: bool,
	/// How many of the tree's paths the copy holds, or may hold where it cannot be read:
	/// none, when its drive is not there.
	pub(super) present: usize,
	/// When the comparison began, before it read anything.
	pub(super) read_at: i64,
	/// The paths whose entries the index no longer needs: copies deleted here of what the
	/// tree deleted or moved too.
	pub(super) forgotten: Vec<String>,
	/// The marked paths whose copies are gone, which the index no longer needs to mark.
	pub(super) unmarked: Vec<String>,
	/// What NibKeep wrote beside copies, which commits leave out, with why: shown as what a
	/// commit cannot take, but nothing left unknown.
	pub(super) marked: Vec<(String, String)>,
	/// The folders that hold Git repositories, by path in the tree.
	pub(super) repositories: Vec<String>,
	/// The folders that the walk went into, by path in the tree.
	pub(super) folders: BTreeSet<String>,
	/// The paths at which the copy holds a file or a link that could be read.
	pub(super) found: BTreeSet<String>,
	/// What the walk left out whatever `.nibignore` files say: the paths NibKeep wrote there
	/// for other reasons.
	pub(super) left_out: BTreeSet<String>,
	/// What makes the copy's new files secret: the built-in names, and its `.nibsecret`
	/// files.
	pub(super) rules: Rules,
}

/// What a path is compared with: the index's entries, the tree's state, and whether the
/// index holds the whole copy.
struct Against<'a> {
	entries: &'a BTreeMap<String, Entry>,
	state: &'a TreeState,
	known: bool,
	read_at: i64,
}

impl Library {
	/// Compares the copy of a tree at `root` with the tree's state and the index: what a
	/// commit would record, what changed in the tree meanwhile, and the index's entries to
	/// write for copies found as a version of the tree.
	///
	/// No copy that holds content in `purged`, of the kind it would be, is ever a change to
	/// commit. With `read_new`, every new file is read, as a commit must to tell whether it
	/// holds purged content. What stopped clones left in the copy goes; the caller holds the
	/// lock of the trees.
	pub(super) fn compare(
		&self,
		space: SpaceId,
		(tree, root): (EntityId, &Path),
		state: &TreeState,
		index: &Index,
		(purged, read_new): (&Purged, bool),
	) -> Result<Compared, NodeError> {
		// Before anything is read: a copy changed after this is read again.
		let read_at = nanos(SystemTime::now()).unwrap_or(0);
		let entries = index.entries(tree)?;
		let left_out = self.left_out(space, tree, root, index)?;
		let Walked {
			mut found,
			skipped,
			repositories,
			folders,
			clones,
		} = walk(root, &left_out, &self.apart());
		for hidden in clones {
			remove_stopped_clone(&hidden);
		}
		let mut compared = Compared {
			skipped,
			repositories,
			folders,
			known: index.knows(tree)?,
			read_at,
			rules: Rules::of_copy(&found),
			..Compared::default()
		};
		// A path the tree holds stays in it whatever `.nibignore` came to say, so it is looked
		// at where the walk did not go: name by name, as its folders list them.
		let tracked: BTreeSet<&String> = entries.keys().chain(state.by_path.keys()).collect();
		let listings = Listings::apart(&self.apart());
		let conflicts = index.conflicts(tree)?;
		show_marked(index.marked(tree)?, (root, &listings), &mut compared);
		let unreachable = look_tracked(
			tracked,
			(root, &listings),
			(&entries, purged, &left_out),
			(&mut found, &mut compared),
		);
		compared.present = state
			.by_path
			.keys()
			.filter(|path| found.contains_key(*path) || unreachable.contains(*path))
			.count();
		let paths: BTreeSet<String> = found
			.keys()
			.chain(entries.keys())
			.chain(state.by_path.keys())
			.filter(|path| !unreachable.contains(*path))
			.cloned()
			.collect();
		let against = Against {
			entries: &entries,
			state,
			known: compared.known,
			read_at,
		};
		let mut new = Vec::new();
		let mut deleted = Vec::new();
		for path in paths {
			let entry = entries.get(&path);
			let Some(at) = found.get(&path) else {
				// A file whose content a purge took away has nothing to write.
				let to_write = state
					.by_path
					.get(&path)
					.is_some_and(|current| current.version.is_some());
				if let Some(entry) = entry {
					deleted.push((path, entry.clone()));
				} else if to_write && !conflicts.contains_key(&path) {
					compared.behind.insert(path);
				}
				continue;
			};
			if entry.is_none() && !state.by_path.contains_key(&path) {
				new.push((path, at.clone()));
				continue;
			}
			self.compare_path(space, path, at, &against, &mut compared)?;
		}
		pair_moves((new, deleted), state, read_new, &mut compared);
		apply_conflicts(&conflicts, state, &found, &mut compared);
		settle_secrets_and_purges(state, purged, &mut compared);
		// Moved, not copied: what a status lists of every file is told from it.
		compared.found = found.into_keys().collect();
		compared.left_out = left_out;
		Ok(compared)
	}

	/// Compares the copy at a path that the index or the tree holds.
	fn compare_path(
		&self,
		space: SpaceId,
		path: String,
		at: &Found,
		against: &Against<'_>,
		compared: &mut Compared,
	) -> Result<(), NodeError> {
		let entry = against.entries.get(&path);
		// This copy's file, where another competes for its path, else what the tree holds.
		let own = entry
			.filter(|entry| against.state.at(entry.entity, &path))
			.map(|entry| Current {
				entity: entry.entity,
				version: against.state.own.get(&entry.entity).cloned().flatten(),
			});
		let current = own.as_ref().or_else(|| against.state.by_path.get(&path));
		// The executable bit that the copy has, or where the system keeps none, the one
		// recorded.
		let recorded = entry
			.map(|entry| &entry.version)
			.or_else(|| current.and_then(|current| current.version.as_ref()));
		let executable = at.executable.unwrap_or(is_executable(recorded));
		let untouched = entry.is_some_and(|entry| {
			same_kind(&entry.version, &at.kind) && entry.untouched(at.size, at.modified)
		});
		let known = entry
			.filter(|_| untouched)
			.and_then(|entry| match entry.version {
				Version::File { content, .. } => Some(content),
				Version::Link { .. } => None,
			});
		let Some((copy, hash)) = copy_of(&path, at, (known, executable), compared) else {
			return Ok(());
		};
		let looked = Looked {
			path,
			at,
			copy,
			hash,
			executable,
			read_at: against.read_at,
		};
		if let Some(entry) = entry {
			compare_indexed(against.state, (entry, current), looked, untouched, compared);
			return Ok(());
		}
		// The index has nothing here, and the tree has something.
		let Some(current) = current else {
			return Ok(());
		};
		self.compare_unindexed(space, current, looked, against, compared)
	}

	/// Compares the copy at a path that the index does not hold, where the tree holds
	/// `current`.
	fn compare_unindexed(
		&self,
		space: SpaceId,
		current: &Current,
		looked: Looked<'_>,
		against: &Against<'_>,
		compared: &mut Compared,
	) -> Result<(), NodeError> {
		let state = against.state;
		let from = (current.entity, current.version.as_ref());
		let seen = || (false, state.all_heads(current.entity));
		if current.version.is_none() {
			// The content it was edited from was purged: which version it was, nobody knows.
			let change = looked.pending(Change::Unknown, from, seen());
			compared.pending.push(change);
		} else if current.version.as_ref() == Some(&looked.copy) {
			let entry = looked.as_tree(state, current.entity);
			compared.refreshed.push((looked.path, entry));
		} else if against.known {
			// Never written here: added here and elsewhere, which an update tells apart.
			let unseen = (true, BTreeSet::new());
			compared
				.pending
				.push(looked.pending(Change::New, from, unseen));
		} else if let Some(past) = self.past_version(space, current.entity, &looked.copy)? {
			// The copy holds an older version: the tree changed since it was written.
			compared.behind.insert(looked.path.clone());
			let heads = self.heads_holding(space, current.entity, (&looked.path, &past))?;
			let entry = looked.entry((current.entity, past), (heads, Vec::new()));
			compared.refreshed.push((looked.path, entry));
		} else if current
			.version
			.as_ref()
			.is_some_and(|version| same_content(&looked.copy, version))
		{
			let change = Change::Executable(looked.executable);
			compared.pending.push(looked.pending(change, from, seen()));
		} else {
			let change = looked.pending(Change::Unknown, from, seen());
			compared.pending.push(change);
		}
		Ok(())
	}

	/// The version of a file of a space that a copy holds, if it is one the file had, and
	/// one whose content the store holds: its content then, with the copy's executable bit.
	/// A value with no content behind it, as any replica of the space may state, an AI
	/// agent's too, or none but by a key's word, which reading the store's copy tells, makes
	/// no copy an older version, which an update would write over beyond recall.
	pub(super) fn past_version(
		&self,
		space: SpaceId,
		entity: EntityId,
		copy: &Version,
	) -> Result<Option<Version>, NodeError> {
		let Version::File { content, .. } = copy else {
			return Ok(None);
		};
		let Some(history) = self.history(space, entity, Some(&CONTENT))? else {
			return Ok(None);
		};
		let had = history
			.fields
			.iter()
			.flat_map(|field| &field.values)
			.any(|past| past.value == Value::Blob(*content));
		let reads = |mut reader| io::copy(&mut reader, &mut io::sink()).is_ok();
		let held = had
			&& self
				.space(space)?
				.stored
				.open_blob(content)
				.is_ok_and(reads);
		Ok(held.then(|| copy.clone()))
	}

	/// The statements, current or past, that gave a file or a link the version that a copy at
	/// `path` holds, and that path: what the copy builds on, where the index does not say.
	pub(super) fn heads_holding(
		&self,
		space: SpaceId,
		entity: EntityId,
		(path, version): (&str, &Version),
	) -> Result<BTreeSet<StatementId>, NodeError> {
		let state = self.space(space)?.stored.log().state();
		let storage = state.storage();
		let (fields, value) = match version {
			Version::File { content, .. } => (vec![CONTENT, SECRET_CONTENT], Value::Blob(*content)),
			Version::Link { target } => (vec![LINK_TARGET], Value::Text(target.clone())),
		};
		let wanted = fields
			.into_iter()
			.map(|field| (field, value.clone()))
			.chain([(TREE_PATH, Value::Text(path.to_owned()))]);
		let mut heads = BTreeSet::new();
		for (field, value) in wanted {
			for id in storage.of_field(entity, &field)? {
				if storage
					.get(id)?
					.is_some_and(|recorded| recorded.statement.value == value)
				{
					heads.insert(id);
				}
			}
		}
		Ok(heads)
	}

	/// Of each file and link of the tree to whose copy here a pull would bring something, as
	/// `state` shows the tree and the index the copy, the statements that the copy builds on:
	/// none of one that it does not hold yet. A conflict's statements count as built on, as a
	/// pull brings nothing more of them; where the index does not say what a copy builds on,
	/// the statements that gave it its version do. Read from the index alone, the copies
	/// unread: a file that the index lacks counts as not held only where it holds the whole
	/// copy, as `known` says.
	pub(super) fn awaiting_pull(
		&self,
		space: SpaceId,
		state: &TreeState,
		(entries, conflicts, known): (&BTreeMap<String, Entry>, &BTreeMap<String, Unsettled>, bool),
	) -> Result<BTreeMap<EntityId, BTreeSet<StatementId>>, NodeError> {
		let mut awaiting = BTreeMap::new();
		for (path, entry) in entries {
			let mut heads = if entry.heads.is_empty() {
				self.heads_holding(space, entry.entity, (path, &entry.version))?
			} else {
				entry.heads.clone()
			};
			let behind = match conflicts.get(path) {
				Some(conflict) => {
					heads.extend(conflict.heads.iter().copied());
					!state.all_heads(conflict.entity).is_subset(&heads)
				}
				None => Standing::of(
					state,
					path,
					&Entry {
						heads: heads.clone(),
						..entry.clone()
					},
				)
				.is_behind(),
			};
			if behind {
				awaiting.insert(entry.entity, heads);
			}
		}
		// What another device added, which the copy holds nothing of yet, but in a conflict, at
		// a path the index holds nothing at, as a comparison finds it.
		if !known {
			return Ok(awaiting);
		}
		let held: BTreeSet<EntityId> = entries
			.values()
			.map(|entry| entry.entity)
			.chain(
				conflicts
					.values()
					.flat_map(|conflict| conflict.others.iter().copied().chain([conflict.entity])),
			)
			.collect();
		for (path, current) in &state.by_path {
			if current.version.is_some()
				&& !held.contains(&current.entity)
				&& !entries.contains_key(path)
				&& !conflicts.contains_key(path)
			{
				awaiting.insert(current.entity, BTreeSet::new());
			}
		}
		Ok(awaiting)
	}
}

/// A copy as a comparison found it: at its path, what it holds, with its hash if it was read,
/// and its executable bit.
struct Looked<'a> {
	path: String,
	at: &'a Found,
	copy: Version,
	hash: Option<Hash>,
	executable: bool,
	/// When the comparison began.
	read_at: i64,
}

impl Looked<'_> {
	/// The index's entry of the copy, as found, holding `version` of `entity`, built on
	/// `heads`, which merges `parts`.
	fn entry(
		&self,
		(entity, version): (EntityId, Version),
		(heads, parts): (BTreeSet<StatementId>, Vec<Hash>),
	) -> Entry {
		Entry {
			entity,
			version,
			size: self.at.size,
			modified: self.at.modified,
			read_at: self.read_at,
			heads,
			parts,
		}
	}

	/// The entry of a copy that holds the tree's version: of what clashes, the first, as a
	/// clone writes it, so that an update brings the rest.
	fn as_tree(&self, state: &TreeState, entity: EntityId) -> Entry {
		let version = self.copy.clone();
		if state.clashes(entity) {
			self.entry((entity, version), (state.first_of(entity).0, Vec::new()))
		} else {
			let built_on = (state.all_heads(entity), state.parts_of(entity));
			self.entry((entity, version), built_on)
		}
	}

	/// A change of the copy to commit, from `base`, of `entity`, refused if `refused` says,
	/// built on `heads`.
	fn pending(
		&self,
		change: Change,
		(entity, base): (EntityId, Option<&Version>),
		(refused, heads): (bool, BTreeSet<StatementId>),
	) -> Pending {
		Pending {
			path: self.path.clone(),
			change,
			entity: Some(entity),
			found: Some(self.at.clone()),
			hash: self.hash,
			base: base.cloned(),
			stale: refused,
			unsettled: false,
			heads,
			settles: None,
			secret: false,
		}
	}
}

/// Compares the copy at a path that the index holds, as `entry`, where the tree holds
/// `current`, if anything.
fn compare_indexed(
	state: &TreeState,
	(entry, current): (&Entry, Option<&Current>),
	looked: Looked<'_>,
	untouched: bool,
	compared: &mut Compared,
) {
	let standing = Standing::of(state, &looked.path, entry);
	// Of files alike at one path, the path's own.
	let entity = match standing {
		Standing::Same(_) => state.beside(entry.entity)[0],
		_ => entry.entity,
	};
	let from = (entity, Some(&entry.version));
	if standing.is_behind() && looked.copy == entry.version {
		compared.behind.insert(looked.path.clone());
	}
	let refused = standing.is_stale();
	if looked.copy == entry.version {
		if !untouched || matches!(standing, Standing::Same(_)) || entity != entry.entity {
			let built_on = (standing.heads(entry), entry.parts.clone());
			let refreshed = looked.entry((entity, looked.copy.clone()), built_on);
			compared.refreshed.push((looked.path, refreshed));
		}
	} else if let Some(current) = current
		.filter(|current| current.version.as_ref() == Some(&looked.copy))
		.filter(|current| !state.clashes(current.entity))
	{
		// The copy holds the tree's version, as a commit or a write here left it before the
		// index was told.
		let refreshed = looked.as_tree(state, current.entity);
		compared.refreshed.push((looked.path, refreshed));
	} else {
		let change = if same_content(&looked.copy, &entry.version) {
			Change::Executable(looked.executable)
		} else {
			Change::Edited
		};
		let change = looked.pending(change, from, (refused, standing.heads(entry)));
		compared.pending.push(change);
	}
}

/// The version that the copy at a path holds, and its hash if it was read: of a file whose
/// content the index knows, as it says, and of another, as reading it tells; `None` if it
/// cannot be read, which is recorded.
fn copy_of(
	path: &str,
	at: &Found,
	(known, executable): (Option<Hash>, bool),
	compared: &mut Compared,
) -> Option<(Version, Option<Hash>)> {
	match (&at.kind, known) {
		(FoundKind::Link(target), _) => Some((
			Version::Link {
				target: target.clone(),
			},
			None,
		)),
		(FoundKind::File, Some(content)) => Some((
			Version::File {
				content,
				executable,
			},
			None,
		)),
		(FoundKind::File, None) => {
			compared.read += 1;
			match hash_found(at) {
				Ok(content) => Some((
					Version::File {
						content,
						executable,
					},
					Some(content),
				)),
				Err(error) => {
					compared.skipped.push((path.to_owned(), error.to_string()));
					None
				}
			}
		}
	}
}

/// Whether two versions are of one kind: both files, or both links.
fn of_one_kind(one: Option<&Version>, other: Option<&Version>) -> bool {
	matches!(
		(one, other),
		(Some(Version::File { .. }), Some(Version::File { .. }))
			| (Some(Version::Link { .. }), Some(Version::Link { .. }))
	)
}

/// The file that stays of several at one path once their clash is settled, and those that go:
/// of one kind, secret or not, the one recorded first, so that two devices that settle it
/// apart keep the same; of different kinds, the one whose side the person chose.
fn kept_of(state: &TreeState, conflict: &Unsettled) -> (EntityId, Vec<EntityId>) {
	let all: Vec<EntityId> = std::iter::once(conflict.entity)
		.chain(conflict.others.iter().copied())
		.collect();
	let own = |entity: EntityId| state.own.get(&entity).and_then(Option::as_ref);
	let alike = all.iter().all(|&other| {
		state.is_secret(other) == state.is_secret(conflict.entity)
			&& of_one_kind(own(other), own(conflict.entity))
	});
	let kept = if alike {
		state
			.beside(conflict.entity)
			.into_iter()
			.find(|entity| all.contains(entity))
			.unwrap_or(conflict.entity)
	} else {
		conflict.entity
	};
	(
		kept,
		all.into_iter().filter(|other| *other != kept).collect(),
	)
}

/// Takes in the conflicts of the copy: a change at a path with one that waits for the person
/// is unsettled, which no commit records; a settled one is a change to commit, whatever the
/// copy holds, which records the settlement.
fn apply_conflicts(
	conflicts: &BTreeMap<String, Unsettled>,
	state: &TreeState,
	found: &BTreeMap<String, Found>,
	compared: &mut Compared,
) {
	for (path, conflict) in conflicts {
		let clashes = [
			(conflict.clashes.content, TreeClash::Content),
			(conflict.clashes.deletion, TreeClash::Deletion),
			(conflict.clashes.path, TreeClash::Path),
			(conflict.clashes.files, TreeClash::Files),
			(conflict.clashes.revert, TreeClash::Revert),
		];
		compared.conflicts.push(TreeConflict {
			path: path.clone(),
			clashes: clashes
				.into_iter()
				.filter_map(|(clashes, what)| clashes.then_some(what))
				.collect(),
			settled: conflict.settled,
		});
		// What came since the conflict was written, which an update takes in.
		let more = if state.by_entity.contains_key(&conflict.entity) {
			!state.all_heads(conflict.entity).is_subset(&conflict.heads)
		} else {
			state
				.heads
				.get(&conflict.entity)
				.is_some_and(|heads| !heads.all().all(|head| conflict.heads.contains(&head)))
		};
		if more {
			compared.behind.insert(path.clone());
		}
		let at = found.get(path);
		let position = compared.pending.iter().position(|pending| {
			pending.path == *path
				|| matches!(&pending.change, Change::Moved { from } if from == path)
		});
		let position = position.unwrap_or_else(|| {
			compared.pending.push(Pending {
				path: path.clone(),
				change: if at.is_some() {
					Change::Edited
				} else {
					Change::Deleted
				},
				entity: Some(conflict.entity),
				found: at.cloned(),
				hash: None,
				base: conflict.left.clone(),
				stale: false,
				unsettled: false,
				heads: BTreeSet::new(),
				settles: None,
				secret: false,
			});
			compared.pending.len() - 1
		});
		let pending = &mut compared.pending[position];
		pending.stale = more;
		if !conflict.settled {
			pending.unsettled = true;
			continue;
		}
		let (kept, others) = kept_of(state, conflict);
		pending.entity = Some(kept);
		pending.heads.clone_from(&conflict.heads);
		if pending.found.is_some() && !matches!(pending.change, Change::Moved { .. }) {
			pending.change = Change::Edited;
		}
		pending.settles = Some(Settles {
			clashes: conflict.clashes,
			others,
		});
	}
	// What the paths of unsettled conflicts hold is not behind beside them.
	compared.pending.sort_by(|a, b| a.path.cmp(&b.path));
}

/// Pairs what is new in a copy with what was deleted from it that held the same content,
/// or the same link, as moves; the rest stays new or deleted. Only a new file of the size of
/// a deleted one is read.
fn pair_moves(
	(new, deleted): (AtPaths<Found>, AtPaths<Entry>),
	state: &TreeState,
	read_new: bool,
	compared: &mut Compared,
) {
	// A copy deleted here of what the tree no longer holds, deleted there too, or moved
	// where this comparison found its copy, needs nothing committed.
	let found_elsewhere: BTreeSet<EntityId> = compared
		.refreshed
		.iter()
		.map(|(_, entry)| entry.entity)
		.collect();
	let (mut deleted, agreed): (AtPaths<Entry>, AtPaths<Entry>) =
		deleted.into_iter().partition(|(_, entry)| {
			state.by_entity.contains_key(&entry.entity) && !found_elsewhere.contains(&entry.entity)
		});
	compared
		.forgotten
		.extend(agreed.into_iter().map(|(path, _)| path));
	let sizes: BTreeSet<u64> = deleted.iter().map(|(_, entry)| entry.size).collect();
	for (path, at) in new {
		let mut hash = None;
		let copy = match &at.kind {
			FoundKind::Link(target) => Some(Version::Link {
				target: target.clone(),
			}),
			FoundKind::File if read_new || sizes.contains(&at.size) => {
				compared.read += 1;
				match hash_found(&at) {
					Ok(read) => {
						hash = Some(read);
						Some(Version::File {
							content: read,
							executable: at.executable.unwrap_or(false),
						})
					}
					Err(error) => {
						compared.skipped.push((path, error.to_string()));
						continue;
					}
				}
			}
			FoundKind::File => None,
		};
		let moved_from = copy.as_ref().and_then(|copy| {
			deleted
				.iter()
				.position(|(_, entry)| same_content(copy, &entry.version))
		});
		let Some(position) = moved_from else {
			compared.pending.push(Pending {
				path,
				change: Change::New,
				entity: None,
				found: Some(at),
				hash,
				base: None,
				stale: false,
				unsettled: false,
				heads: BTreeSet::new(),
				settles: None,
				secret: false,
			});
			continue;
		};
		let (from, entry) = deleted.remove(position);
		let standing = Standing::of(state, &from, &entry);
		compared.pending.push(Pending {
			path,
			change: Change::Moved { from },
			entity: Some(entry.entity),
			found: Some(at),
			hash,
			base: Some(entry.version.clone()),
			stale: standing.is_behind(),
			unsettled: false,
			heads: standing.heads(&entry),
			settles: None,
			secret: false,
		});
	}
	for (path, entry) in deleted {
		let standing = Standing::of(state, &path, &entry);
		compared.pending.push(Pending {
			path,
			change: Change::Deleted,
			entity: Some(entry.entity),
			found: None,
			hash: None,
			base: Some(entry.version.clone()),
			stale: standing.is_behind(),
			unsettled: false,
			heads: standing.heads(&entry),
			settles: None,
			secret: false,
		});
	}
}

/// Settles which changes are of secret files, leaves out those that hold purged content of
/// their kind, which is never committed again, from whichever copy, and tells whether the
/// index holds the whole copy again: an index lost, and rebuilt, does once every copy is a
/// version it knows.
fn settle_secrets_and_purges(state: &TreeState, purged: &Purged, compared: &mut Compared) {
	for pending in &mut compared.pending {
		pending.secret = secrecy(pending, state, &compared.rules);
	}
	let (kept, refused): (Vec<Pending>, Vec<Pending>) = std::mem::take(&mut compared.pending)
		.into_iter()
		.partition(|pending| {
			pending
				.hash
				.is_none_or(|hash| !purged.contains(&hash, pending.secret))
		});
	compared.pending = kept;
	for pending in refused {
		let why = "it holds content that was purged".to_owned();
		compared.skipped.push((pending.path, why));
	}
	compared.pending.sort_by(|a, b| a.path.cmp(&b.path));
	compared.known |= compared
		.pending
		.iter()
		.all(|pending| pending.change != Change::Unknown);
}

/// Whether a change is of a secret file, or would take in one, as the tree's rules say: a
/// file still in the tree is what its first commit made it; a new file is secret if a
/// built-in name or a `.nibsecret` file matches its path, or a secret file of the tree had
/// it. A link is never secret.
pub(super) fn secrecy(pending: &Pending, state: &TreeState, rules: &Rules) -> bool {
	if pending
		.found
		.as_ref()
		.is_some_and(|found| matches!(found.kind, FoundKind::Link(_)))
	{
		return false;
	}
	match pending
		.entity
		.filter(|entity| state.by_entity.contains_key(entity))
	{
		Some(entity) => state.is_secret(entity),
		None => {
			pending.change != Change::Deleted
				&& (rules.is_secret(&pending.path) || state.secret_paths.contains(&pending.path))
		}
	}
}

/// Whether a version is that of an executable file.
pub(super) fn is_executable(version: Option<&Version>) -> bool {
	matches!(
		version,
		Some(Version::File {
			executable: true,
			..
		})
	)
}

/// Whether two versions hold the same content, or the same target, whatever their
/// executable bits.
pub(super) fn same_content(a: &Version, b: &Version) -> bool {
	match (a, b) {
		(Version::File { content: a, .. }, Version::File { content: b, .. }) => a == b,
		(Version::Link { target: a }, Version::Link { target: b }) => a == b,
		_ => false,
	}
}

/// Whether a version and what is on the disk are both files or both links.
fn same_kind(version: &Version, found: &FoundKind) -> bool {
	matches!(
		(version, found),
		(Version::File { .. }, FoundKind::File) | (Version::Link { .. }, FoundKind::Link(_))
	)
}
