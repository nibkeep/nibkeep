//! Turning trees, the earlier shape of folders that have commits, into folders
//! ([specification: trees]): in the space, once a person asks for it, by the migration
//! `std.trees-to-folders`; and on each device that has a tree's folder on its disk, where a
//! place takes the root's stead, with all that the replica knew of the copy, so that edits not
//! committed stay what they are.
//!
//! [specification: trees]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/files.md#10-trees-the-earlier-shape

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use nibkeep_base::{EntityId, SpaceId, StatementId};
use nibkeep_crypto::rand_core::CryptoRng;
use nibkeep_files::Folders;
use nibkeep_model::storage::{self, Statements as _};
use nibkeep_model::{Operation, Qualifiers, State, Statement, Value, fields, migration};
use nibkeep_std::{
	COMMITTED_IN, FILE, FOLDER, GIT_REPOSITORY, IN_TREE, ON_DEVICE, PATH, ROOT_OF, SECRET_FILE,
	SYMBOLIC_LINK, TREE, TREE_PATH, TREE_ROOT, TREES_TO_FOLDERS, folder_of_tree_path,
	split_tree_path,
};

use super::earlier::{self, EarlierIndex};
use super::index::{Index, Kept, Taken, Taking};
use super::state::{FolderState, leave_out_moved};
use super::{PLACE_TYPES, resolved};
use crate::library::Library;
use crate::library::policies::assert;
use crate::{MemberRole, NodeError};

/// A tree of a space: the shape that folders with commits had before, which a person turns
/// into a folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EarlierTree {
	/// Its ID, which the folder keeps.
	pub id: EntityId,
	/// Its name, if it has one.
	pub name: Option<String>,
	/// How many files, links and Git repositories it holds that are not deleted.
	pub files: usize,
	/// Its folder on this device, if it has one that this replica recorded.
	pub folder: Option<PathBuf>,
	/// Whether it is deleted.
	pub deleted: bool,
}

/// Where a tree's folder is on this device, as this replica recorded it.
struct Root {
	/// The entity that records it.
	record: EntityId,
	tree: EntityId,
	folder: PathBuf,
}

impl Library {
	/// The trees of a space, deleted ones too, ordered by name: what
	/// [`Library::turn_trees_into_folders`] would turn into folders.
	///
	/// # Errors
	///
	/// Returns an error if the library has no such space, or the space cannot be read.
	pub fn earlier_trees(&self, space: SpaceId) -> Result<Vec<EarlierTree>, NodeError> {
		let open = self.space(space)?;
		let state = open.stored.log().state();
		let mut ids = BTreeSet::new();
		for recorded in state.storage().typed(&TREE)? {
			let tree = state.canonical(recorded.statement.entity)?;
			if is_earlier(&state.types(tree)?) {
				ids.insert(tree);
			}
		}
		if ids.is_empty() {
			return Ok(Vec::new());
		}
		let roots = self.earlier_roots(space)?;
		let mut trees = Vec::new();
		for tree in ids {
			let mut files = 0;
			for file in open.stored.find(&IN_TREE, &Value::Reference(tree))? {
				let file = state.canonical(file)?;
				let types = state.types(file)?;
				let is_kept = [FILE, SECRET_FILE, SYMBOLIC_LINK, GIT_REPOSITORY]
					.iter()
					.any(|kind| types.contains(kind));
				if is_kept && !state.is_deleted(file)? {
					files += 1;
				}
			}
			trees.push(EarlierTree {
				id: tree,
				name: self.name(space, tree)?,
				files,
				folder: (roots.iter())
					.find(|root| root.tree == tree)
					.map(|root| root.folder.clone()),
				deleted: state.is_deleted(tree)?,
			});
		}
		trees.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
		Ok(trees)
	}

	/// The space of the tree whose folder on this device holds `folder`, or is it, and that
	/// folder, while no person turned the tree into a folder, or this device has not made a
	/// place of it since.
	///
	/// # Errors
	///
	/// Returns an error if a space cannot be read.
	pub fn earlier_root_at(&self, folder: &Path) -> Result<Option<(SpaceId, PathBuf)>, NodeError> {
		let Some(folder) = resolved(folder) else {
			return Ok(None);
		};
		for &space in self.spaces.keys() {
			for root in self.earlier_roots(space)? {
				if folder.starts_with(&root.folder) {
					return Ok(Some((space, root.folder)));
				}
			}
		}
		Ok(None)
	}

	/// Turns the trees of a space into folders, as a person asked for, and returns them: each
	/// tree becomes a folder that keeps its ID, each folder that its files' paths name an entity
	/// of its own, and each file gets a home and a name. Nothing is written again of the files'
	/// contents, versions and commits, and nothing changes on the disk. The folders that these
	/// trees have on this device are places from then on, with their edits as they are.
	///
	/// Every device that holds the space must run a version that reads folders by then, which
	/// the caller asks the person. A device that recorded something in a tree later has it put
	/// in the folders by itself.
	///
	/// # Errors
	///
	/// Returns [`NodeError::AiAgentMayNot`] on an AI agent's replica and
	/// [`NodeError::MayNotMigrate`] where this replica may not edit; and an error, with nothing
	/// changed, if the space cannot be read or the changes cannot be saved.
	pub fn turn_trees_into_folders(
		&mut self,
		space: SpaceId,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<Vec<EarlierTree>, NodeError> {
		if self.is_ai_agent()? {
			return Err(NodeError::AiAgentMayNot(
				"turn trees into folders, which writes a migration's notes",
			));
		}
		if !matches!(
			self.own_role(space)?,
			MemberRole::Admin | MemberRole::Editor
		) {
			return Err(NodeError::MayNotMigrate);
		}
		self.check_not_revoked(space)?;
		let _locked = self.lock_places()?;
		let trees = self.earlier_trees(space)?;
		self.install_standard(space, &PLACE_TYPES, wall_millis, rng)?;
		// The changes it saves migrate nothing by themselves.
		let was = std::mem::replace(&mut self.migrating, true);
		let turned = self.batch_whole(space, |library| {
			let mut operations = Vec::new();
			for tree in &trees {
				operations.extend(library.turned_into_folder(space, tree.id, rng)?);
			}
			if !operations.is_empty() {
				library.commit(space, operations, wall_millis, rng)?;
			}
			library.migrate(space, wall_millis, rng)?;
			let empty = library.empty_folders(space, &trees, rng)?;
			if !empty.is_empty() {
				library.commit(space, empty, wall_millis, rng)?;
			}
			Ok(())
		});
		self.migrating = was;
		turned?;
		self.take_over_roots(space, wall_millis, rng)?;
		Ok(trees)
	}

	/// The operations that delete the folders of trees, folders themselves now, in which
	/// everything is deleted: a tree held files alone, so that such a folder was no longer there.
	/// A folder that a person made, shown as one with a tree or a folder of it, stays.
	fn empty_folders(
		&self,
		space: SpaceId,
		trees: &[EarlierTree],
		rng: &mut impl CryptoRng,
	) -> Result<Vec<Operation>, NodeError> {
		let reading = self.reading_folders(space)?;
		let state = State::in_storage(storage::Kept::of_all(
			self.space(space)?.stored.log().state().storage(),
		));
		let folders = Folders::read(&state, space, &reading.changes)?;
		let note = migration::note_of_label(&TREES_TO_FOLDERS);
		let mut operations = Vec::new();
		for tree in trees.iter().filter(|tree| !tree.deleted) {
			let mut contents = folders.contents(tree.id)?;
			leave_out_moved(&state, &reading, &mut contents)?;
			for folder in contents.empty_folders() {
				let types = state.current(folder, &fields::TYPE)?;
				if !(types.iter())
					.all(|said| said.qualifiers.get(&fields::MIGRATED_FROM) == Some(&note))
				{
					continue;
				}
				// After the three that the migration writes of a folder: its type, name and home.
				let id = migration::labelled_statement_id(space, &TREES_TO_FOLDERS, folder, 3);
				let id = self.unless_taken(space, id, rng)?;
				let gone = Statement::new(id, folder, fields::DELETED, Value::Boolean(true))
					.with_qualifiers(Qualifiers::new().with(fields::MIGRATED_FROM, note.clone()));
				operations.push(Operation::assert(gone));
			}
		}
		Ok(operations)
	}

	/// The operations by which a tree becomes a folder, as the first statement that the
	/// migration writes from those of its type.
	fn turned_into_folder(
		&self,
		space: SpaceId,
		tree: EntityId,
		rng: &mut impl CryptoRng,
	) -> Result<Vec<Operation>, NodeError> {
		let state = self.space(space)?.stored.log().state();
		let types: BTreeSet<StatementId> = (state.current(tree, &fields::TYPE)?.iter())
			.filter(|statement| statement.value.as_text() == Some(TREE.as_str()))
			.map(|statement| statement.id)
			.collect();
		let from = || types.iter().copied();
		let Some(note) = migration::note(&TREES_TO_FOLDERS, from()) else {
			return Ok(Vec::new());
		};
		let id = migration::statement_id(space, &TREES_TO_FOLDERS, from(), 0);
		let id = self.unless_taken(space, id, rng)?;
		let value = Value::Text(FOLDER.as_str().to_owned());
		let folder = Statement::new(id, tree, fields::TYPE, value)
			.with_qualifiers(Qualifiers::new().with(fields::MIGRATED_FROM, note));
		let mut operations = vec![Operation::replace(folder, types)];
		let committed_in: BTreeSet<StatementId> = (state.current(tree, &COMMITTED_IN)?.iter())
			.map(|statement| statement.id)
			.collect();
		if !committed_in.is_empty() {
			operations.push(Operation::retract(tree, committed_in));
		}
		Ok(operations)
	}

	/// Checks that nothing of a folder is of the earlier shape, in which nothing is recorded any
	/// more: [`NodeError::EarlierTree`] if it is a tree that no person turned into a folder, or
	/// the top of a space that holds one.
	pub(super) fn check_turned(&self, space: SpaceId, folder: EntityId) -> Result<(), NodeError> {
		let state = self.space(space)?.stored.log().state();
		let mut earlier = None;
		if folder == nibkeep_files::top(space) {
			for recorded in state.storage().typed(&TREE)? {
				let tree = state.canonical(recorded.statement.entity)?;
				if is_earlier(&state.types(tree)?) && !state.is_deleted(tree)? {
					earlier = Some(tree);
					break;
				}
			}
		} else if is_earlier(&state.types(folder)?) {
			earlier = Some(folder);
		}
		let Some(tree) = earlier else {
			return Ok(());
		};
		let name = self.name(space, tree)?;
		Err(NodeError::EarlierTree(
			name.unwrap_or_else(|| tree.to_string()),
		))
	}

	/// The name of the tree whose folder on this device `folder` is in, if it has not become a
	/// place yet.
	pub(super) fn earlier_tree_at(
		&self,
		space: SpaceId,
		folder: &Path,
	) -> Result<Option<String>, NodeError> {
		self.earlier_tree_where(space, |root| folder.starts_with(root))
	}

	/// The name of a tree whose folder on this device is so, if it has not become a place yet.
	pub(super) fn earlier_tree_where(
		&self,
		space: SpaceId,
		is_so: impl Fn(&Path) -> bool,
	) -> Result<Option<String>, NodeError> {
		let roots = self.earlier_roots(space)?;
		let Some(root) = roots.iter().find(|root| is_so(&root.folder)) else {
			return Ok(None);
		};
		let name = self.name(space, root.tree)?;
		Ok(Some(name.unwrap_or_else(|| root.tree.to_string())))
	}

	/// The folders on this device that this replica recorded as trees' roots, and has not taken
	/// over as places: as its index of trees lists them, or, if that is lost, by the records for
	/// this device whose values this replica wrote, all of them.
	fn earlier_roots(&self, space: SpaceId) -> Result<Vec<Root>, NodeError> {
		let open = self.space(space)?;
		let state = open.stored.log().state();
		let mut records = BTreeSet::new();
		for recorded in state.storage().typed(&TREE_ROOT)? {
			records.insert(state.canonical(recorded.statement.entity)?);
		}
		let mut roots = Vec::new();
		let mut listed: Option<BTreeMap<EntityId, PathBuf>> = None;
		for root in records {
			if state.is_deleted(root)? || !state.types(root)?.contains(&TREE_ROOT) {
				continue;
			}
			let Some((tree, device, path, own)) = self.recorded_root(space, root)? else {
				continue;
			};
			if device != self.info.device || state.is_deleted(tree)? {
				continue;
			}
			let listed = match &mut listed {
				Some(listed) => listed,
				None => listed.insert(match self.earlier_index()? {
					Some(index) => index.roots()?,
					None => BTreeMap::new(),
				}),
			};
			let folder = match listed.get(&root) {
				Some(folder) => folder.clone(),
				None if own => path,
				None => continue,
			};
			roots.push(Root {
				record: root,
				tree,
				folder,
			});
		}
		Ok(roots)
	}

	/// What a record says of a tree's root: its tree, device and path, and whether this replica
	/// wrote all of that.
	fn recorded_root(
		&self,
		space: SpaceId,
		root: EntityId,
	) -> Result<Option<(EntityId, EntityId, PathBuf, bool)>, NodeError> {
		let open = self.space(space)?;
		let log = open.stored.log();
		let state = log.state();
		let me = self.replica.signing.id();
		let mut own = true;
		let mut first = |field| -> Result<Option<Value>, NodeError> {
			let mut current = state.current(root, field)?;
			current.sort_by_key(|statement| statement.id);
			for statement in &current {
				own &= log.author_of(statement.id)? == Some(me);
			}
			Ok(current.first().map(|statement| statement.value.clone()))
		};
		let said = (first(&ROOT_OF)?, first(&ON_DEVICE)?, first(&PATH)?);
		let (Some(Value::Reference(tree)), Some(Value::Reference(device)), Some(Value::Text(path))) =
			said
		else {
			return Ok(None);
		};
		let tree = state.canonical(tree)?;
		Ok(Some((tree, device, PathBuf::from(path), own)))
	}

	fn earlier_index(&self) -> Result<Option<EarlierIndex>, NodeError> {
		let key = self.derived_key(earlier::INDEX_CONTEXT);
		EarlierIndex::open_if_any(self.directory(), &key)
	}

	/// Makes places of the roots of trees that are folders now, unless another program works on
	/// this replica's places: what fails is tried again at the next write or sync.
	pub(crate) fn take_over_roots_quietly(
		&mut self,
		space: SpaceId,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) {
		let any = self
			.turned(space, (&TREE, &FOLDER))
			.is_ok_and(|turned| !turned.is_empty())
			&& self
				.earlier_roots(space)
				.is_ok_and(|roots| !roots.is_empty());
		if any && let Ok(Some(_locked)) = self.try_lock_places() {
			let _ = self.take_over_roots(space, wall_millis, rng);
		}
	}

	/// Makes a place of each folder on this device that this replica recorded as the root of a
	/// tree which is a folder now, with what it knew of the copy there. The caller holds the lock
	/// of the places.
	fn take_over_roots(
		&mut self,
		space: SpaceId,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<(), NodeError> {
		let turned = self.turned(space, (&TREE, &FOLDER))?;
		let mut roots = self.earlier_roots(space)?;
		roots.retain(|root| turned.contains(&root.tree));
		if roots.is_empty() {
			return Ok(());
		}
		self.install_standard(space, &PLACE_TYPES, wall_millis, rng)?;
		let index = self.index()?;
		let earlier = self.earlier_index()?;
		let mut places = self.places_here(space)?;
		for Root {
			record: root,
			tree,
			folder,
		} in roots
		{
			let mut operations = vec![assert(root, fields::DELETED, Value::Boolean(true), rng)];
			let mut kept = None;
			if !places.contains_key(&tree) {
				let (place, made) = self.new_place(space, tree, &folder, rng)?;
				operations.extend(made);
				if let Some(earlier) = &earlier {
					self.copy_earlier(space, tree, (earlier, &index))?;
				}
				kept = Some(place);
			}
			// The copy's edits are known before the root goes, so that a crash loses nothing.
			self.commit(space, operations, wall_millis, rng)?;
			if let Some(kept) = kept {
				self.keep_taken_over(space, (tree, &kept), (&index, earlier.as_ref()))?;
				places.insert(tree, kept);
			}
		}
		drop(earlier);
		let mut left = false;
		for &space in self.spaces.keys() {
			left |= !self.earlier_roots(space)?.is_empty();
		}
		if !left {
			EarlierIndex::delete(self.directory())?;
		}
		Ok(())
	}

	fn copy_earlier(
		&self,
		space: SpaceId,
		tree: EntityId,
		(earlier, index): (&EarlierIndex, &Index),
	) -> Result<(), NodeError> {
		let state = self.space(space)?.stored.log().state();
		// A statement not known here may be a sealed version of a secret file.
		let is_version = |id: StatementId| -> Result<bool, NodeError> {
			let statement = state.statement(id)?;
			Ok(statement.is_none_or(|statement| statement.field != TREE_PATH))
		};
		index.in_transaction(|into| earlier.copy_into(into, (space, tree), &is_version))
	}

	/// Keeps a place taken over from a root, with what its copy has taken in, if that is all
	/// that the space holds: the index of trees did not say.
	fn keep_taken_over(
		&self,
		space: SpaceId,
		(tree, kept): (EntityId, &Kept),
		(index, earlier): (&Index, Option<&EarlierIndex>),
	) -> Result<(), NodeError> {
		index.keep_place(tree, kept)?;
		if let Some(earlier) = earlier
			&& earlier.knows(tree)?
		{
			index.know(tree)?;
			let state = self.folder_state_known(space, tree, index)?;
			if holds_all(&state, index, tree)? {
				let taken = Taken {
					up_to: self.space(space)?.stored.log().heads()?,
					commits: BTreeSet::new(),
				};
				index.take(
					tree,
					&Taking {
						taken: Some(&taken),
						..Taking::default()
					},
				)?;
			}
		}
		Ok(())
	}

	/// `id`, or a random one where a statement or a retraction has it already, as a replica that
	/// may write can plant one under an ID that a migration derives.
	fn unless_taken(
		&self,
		space: SpaceId,
		id: StatementId,
		rng: &mut impl CryptoRng,
	) -> Result<StatementId, NodeError> {
		let storage = self.space(space)?.stored.log().state().storage();
		let taken = storage.contains(id)?
			|| storage.superseded_at(id)?.is_some()
			|| !storage.removals(id)?.is_empty();
		Ok(if taken { StatementId::random(rng) } else { id })
	}
}

/// The folders that a path in a tree goes through, as the migration makes them, the innermost
/// first and the tree last.
pub(super) fn way_in_tree(space: SpaceId, tree: EntityId, path: &str) -> Vec<EntityId> {
	let (folders, _) = split_tree_path(path);
	(folders.iter().rev())
		.map(|folder| folder_of_tree_path(space, tree, folder))
		.chain([tree])
		.collect()
}

/// Whether something of these types is a tree that no person turned into a folder yet.
fn is_earlier(types: &BTreeSet<nibkeep_model::TypeName>) -> bool {
	types.contains(&TREE) && !types.contains(&FOLDER)
}

/// Whether a place's copy, as its index says, holds just what the space does: each file at its
/// path, built on all its versions, and nothing else.
fn holds_all(state: &FolderState, index: &Index, tree: EntityId) -> Result<bool, NodeError> {
	let entries = index.entries(tree)?;
	if entries.len() != state.by_path.len() || !state.sealed.is_empty() {
		return Ok(false);
	}
	Ok(state.by_path.iter().all(|(path, current)| {
		entries.get(path).is_some_and(|entry| {
			entry.entity == current.entity
				&& state.all_heads(current.entity).is_subset(&entry.heads)
		})
	}))
}
