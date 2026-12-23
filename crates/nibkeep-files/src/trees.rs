//! Trees, the earlier shape of folders, whose files held their paths: what still names one is
//! read as if it had been turned into folders already (`docs/spec/files.md`, section 10).

use std::collections::BTreeMap;

use nibkeep_base::{EntityId, SpaceId, StatementId};
use nibkeep_model::Value;
use nibkeep_model::storage::Statements;
use nibkeep_std::{IN_TREE, TREE_PATH, folder_of_tree_path, split_tree_path};
use nibkeep_time::Timestamp;

use crate::{Changes, Folders};

/// What a space holds of the earlier shape.
#[derive(Default)]
pub(crate) struct Trees {
	/// The folders that paths in trees name, each with the folder it is in and its name: what
	/// turning the trees into folders will say of them, if nothing else is said yet.
	pub(crate) folders: BTreeMap<EntityId, Placed>,
	/// What still has a path in a tree, by its entity, with where that is.
	pub(crate) files: BTreeMap<EntityId, Placed>,
	/// The same, by the folder that it is in.
	pub(crate) files_in: BTreeMap<EntityId, Vec<EntityId>>,
}

/// Where a path in a tree puts something.
pub(crate) struct Placed {
	pub(crate) home: EntityId,
	pub(crate) name: String,
}

/// The path of something in a tree, with when it was recorded: the last one counts.
type LastPath = ((Timestamp, StatementId), String);

impl<S: Statements, C: Changes> Folders<'_, S, C>
where
	C::Error: From<S::Error>,
{
	/// What has a path in a tree, and the folders that these paths name.
	pub(crate) fn read_trees(&self, space: SpaceId) -> Result<Trees, C::Error> {
		let mut paths: BTreeMap<EntityId, LastPath> = BTreeMap::new();
		for recorded in self.state.storage().current_in_field(&TREE_PATH)? {
			let Value::Text(path) = &recorded.statement.value else {
				continue;
			};
			let entity = self.canonical(recorded.statement.entity)?;
			let when = (recorded.at, recorded.statement.id);
			if !self.is_folder(entity) && paths.get(&entity).is_none_or(|(last, _)| when > *last) {
				paths.insert(entity, (when, path.clone()));
			}
		}
		let mut trees = Trees::default();
		// Many files are in one folder, whose ID is derived once.
		let mut known: BTreeMap<(EntityId, String), EntityId> = BTreeMap::new();
		for (entity, (_, path)) in paths {
			let Some(tree) = self.tree_of(entity)? else {
				continue;
			};
			let (folders, name) = split_tree_path(&path);
			let mut home = tree;
			for path in folders {
				let key = (tree, path.to_owned());
				let folder = if let Some(&folder) = known.get(&key) {
					folder
				} else {
					let folder = self.canonical(folder_of_tree_path(space, tree, path))?;
					known.insert(key, folder);
					folder
				};
				trees.folders.entry(folder).or_insert_with(|| Placed {
					home,
					name: path.rsplit_once('/').map_or(path, |(_, name)| name).into(),
				});
				home = folder;
			}
			let name = name.to_owned();
			trees.files.insert(entity, Placed { home, name });
			trees.files_in.entry(home).or_default().push(entity);
		}
		Ok(trees)
	}

	/// The tree that something is in, which its last statement of one names, current or not:
	/// one device may have put it in folders while another moved it in the tree.
	fn tree_of(&self, entity: EntityId) -> Result<Option<EntityId>, C::Error> {
		let mut last: Option<((Timestamp, StatementId), EntityId)> = None;
		for id in self.said(entity, &IN_TREE)? {
			if let Some(recorded) = self.state.storage().get(id)?
				&& let Value::Reference(tree) = recorded.statement.value
				&& last.is_none_or(|(last, _)| (recorded.at, id) > last)
			{
				last = Some(((recorded.at, id), tree));
			}
		}
		let Some((_, tree)) = last else {
			return Ok(None);
		};
		let tree = self.canonical(tree)?;
		Ok((tree != self.top() && self.is_folder(tree)).then_some(tree))
	}
}
