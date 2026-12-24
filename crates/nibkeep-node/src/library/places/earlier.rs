//! The index that a replica kept of its copies of trees, the earlier shape of folders: read to
//! take over what it knows of the copies, such as which edits are not committed, into the index
//! of places once a tree is a folder, and then deleted. It was `trees.sqlite` in the replica's
//! folder, encrypted under a key derived from its storage key.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use getrandom::SysRng;
use getrandom::rand_core::UnwrapErr;
use nibkeep_base::{EntityId, SpaceId, StatementId};
use nibkeep_store::EncryptedDatabase;
use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, Transaction, params, params_from_iter};

use super::index::{database_error, entity_of, ids_into, ids_of};
use crate::NodeError;

/// The file of the index, in the replica's folder.
const INDEX: &str = "trees.sqlite";

/// The context of the key that it is encrypted under.
pub(crate) const INDEX_CONTEXT: &str = "nibkeep 2026-11 tree index";

/// What the index of trees holds of a tree and the index of places holds of a folder alike: by
/// table, its columns after the tree.
const ALIKE: [(&str, &str); 6] = [
	("stages", "path, stage, content, target, executable, text"),
	("repositories", "path, entity, record"),
	("marked", "path, why"),
	("secret_versions", "entity, content, sealed"),
	("writing", "path, entity, content, target, executable"),
	(
		"entries",
		"path, entity, content, target, executable, size, modified, read_at, heads, parts",
	),
];

/// The columns of a conflict, after the tree.
const CONFLICT: &str = "path, entity, clashes, settled, edited, in_tree, secret, emptied, heads, \
                        before, others, sources, left_content, left_target, left_executable";

/// The index of trees, open.
pub(crate) struct EarlierIndex {
	database: EncryptedDatabase,
}

impl EarlierIndex {
	/// Opens the index in the replica's folder, under `key`, if it is there.
	pub(crate) fn open_if_any(
		folder: &Path,
		key: &nibkeep_crypto::Key,
	) -> Result<Option<Self>, NodeError> {
		if fs::symlink_metadata(folder.join(INDEX)).is_err() {
			return Ok(None);
		}
		let database = EncryptedDatabase::open(&folder.join(INDEX), key, UnwrapErr(SysRng))?;
		Ok(Some(Self { database }))
	}

	/// Deletes the index from the replica's folder, once nothing of it is needed.
	pub(crate) fn delete(folder: &Path) -> Result<(), NodeError> {
		for end in ["-journal", "-wal", "-shm", ""] {
			let path = folder.join(format!("{INDEX}{end}"));
			match fs::remove_file(&path) {
				Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
					return Err(NodeError::file(&path)(error));
				}
				_ => {}
			}
		}
		// The lock that commits to trees took: one that a program still has open stays.
		let _ = fs::remove_file(folder.join("trees.lock"));
		Ok(())
	}

	/// The folders on this device that this replica recorded as trees' roots, by the entities
	/// that record them.
	pub(crate) fn roots(&self) -> Result<BTreeMap<EntityId, PathBuf>, NodeError> {
		let connection = self.database.connection();
		if !has_table(connection, "roots")? {
			return Ok(BTreeMap::new());
		}
		let mut statement = connection
			.prepare("SELECT root, path FROM roots")
			.map_err(database_error)?;
		let rows = statement
			.query_map([], |row| {
				Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, String>(1)?))
			})
			.map_err(database_error)?;
		let mut roots = BTreeMap::new();
		for row in rows {
			let (root, path) = row.map_err(database_error)?;
			if let Some(root) = entity_of(&root) {
				roots.insert(root, PathBuf::from(path));
			}
		}
		Ok(roots)
	}

	/// Copies what the index knows of the copy of a tree, whose space is `space`, into the index
	/// of places, in `into`. Of the statements that a copy builds on, only those that `is_version`
	/// tells are of a version count now.
	pub(super) fn copy_into(
		&self,
		into: &Transaction<'_>,
		(space, tree): (SpaceId, EntityId),
		is_version: &dyn Fn(StatementId) -> Result<bool, NodeError>,
	) -> Result<(), NodeError> {
		let connection = self.database.connection();
		let versions = |ids: Value| -> Result<Value, NodeError> {
			let Value::Blob(ids) = ids else {
				return Ok(Value::Blob(Vec::new()));
			};
			let mut kept = std::collections::BTreeSet::new();
			for id in ids_of(&ids) {
				if is_version(id)? {
					kept.insert(id);
				}
			}
			Ok(Value::Blob(ids_into(&kept)))
		};
		for (table, columns) in ALIKE {
			for mut row in rows(connection, (table, columns), Some(tree))? {
				if table == "entries" {
					let parts = row.pop().filter(|parts| *parts != Value::Null);
					let heads = row.pop().unwrap_or(Value::Null);
					row.push(versions(heads)?);
					row.push(parts.unwrap_or(Value::Blob(Vec::new())));
				}
				insert(into, (table, columns), Some(tree), row)?;
			}
		}
		for mut row in rows(connection, ("unsettled", CONFLICT), Some(tree))? {
			let clashes = match row[2] {
				Value::Integer(bits) => clashing_still(bits),
				_ => 0,
			};
			if clashes == 0 {
				// Only a deletion or a path clashed, which settles itself now: the file stays,
				// at the path given last.
				into.execute(
					"DELETE FROM stages WHERE folder = ?1 AND path = ?2",
					params![tree.as_bytes().as_slice(), row[0]],
				)
				.map_err(database_error)?;
				continue;
			}
			row[2] = Value::Integer(clashes);
			for ids in [8, 9] {
				row[ids] = versions(std::mem::replace(&mut row[ids], Value::Null))?;
			}
			insert(into, ("unsettled", CONFLICT), Some(tree), row)?;
		}
		// What purges took away, which no commit seals again: of every space, as they are told
		// apart by nothing.
		for table in ["purged", "purged_secrets"] {
			for row in rows(connection, (table, "content"), None)? {
				insert(into, (table, "content"), None, row)?;
			}
		}
		let purges: Option<i64> = if has_table(connection, "settled")? {
			connection
				.query_row(
					"SELECT purges FROM settled WHERE space = ?1",
					params![space.as_bytes().as_slice()],
					|row| row.get(0),
				)
				.optional()
				.map_err(database_error)?
		} else {
			None
		};
		if let Some(purges) = purges {
			into.execute(
				"INSERT OR IGNORE INTO settled (space, purges) VALUES (?1, ?2)",
				params![space.as_bytes().as_slice(), purges],
			)
			.map_err(database_error)?;
		}
		Ok(())
	}

	/// Whether the index holds every file of a tree's copy, so that no file there is unknown.
	pub(crate) fn knows(&self, tree: EntityId) -> Result<bool, NodeError> {
		let connection = self.database.connection();
		if !has_table(connection, "whole")? {
			return Ok(false);
		}
		connection
			.query_row(
				"SELECT EXISTS (SELECT 1 FROM whole WHERE tree = ?1)",
				params![tree.as_bytes().as_slice()],
				|row| row.get(0),
			)
			.map_err(database_error)
	}
}

/// What clashes still in a conflict that the index of trees held, in the bits of the index of
/// places: the content, files at one path, and what a revert undoes. That a deletion or a path
/// clashed counts no longer.
const fn clashing_still(bits: i64) -> i64 {
	(bits & 1) | (bits >> 3 & 1) << 1 | (bits >> 4 & 1) << 2
}

fn has_table(connection: &Connection, table: &str) -> Result<bool, NodeError> {
	connection
		.query_row(
			"SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = ?1)",
			[table],
			|row| row.get(0),
		)
		.map_err(database_error)
}

/// The rows of a table that are about a tree, or all of them: these columns.
fn rows(
	connection: &Connection,
	(table, columns): (&str, &str),
	tree: Option<EntityId>,
) -> Result<Vec<Vec<Value>>, NodeError> {
	if !has_table(connection, table)? {
		return Ok(Vec::new());
	}
	let only = if tree.is_some() {
		" WHERE tree = ?1"
	} else {
		""
	};
	let mut statement = connection
		.prepare(&format!("SELECT {columns} FROM {table}{only}"))
		.map_err(database_error)?;
	let count = statement.column_count();
	let tree = tree.map(|tree| tree.as_bytes().to_vec());
	let rows = statement
		.query_map(params_from_iter(tree), |row| {
			(0..count).map(|column| row.get(column)).collect()
		})
		.map_err(database_error)?;
	rows.collect::<Result<_, _>>().map_err(database_error)
}

/// Writes a row of a table, of these columns, about a tree if one is given, into the index of
/// places, which names two of the columns otherwise.
fn insert(
	into: &Transaction<'_>,
	(table, columns): (&str, &str),
	tree: Option<EntityId>,
	mut row: Vec<Value>,
) -> Result<(), NodeError> {
	let mut names = columns.replace("in_tree", "in_space");
	if let Some(tree) = tree {
		names = format!("folder, {names}");
		row.insert(0, Value::Blob(tree.as_bytes().to_vec()));
	}
	let places: Vec<String> = (1..=row.len()).map(|n| format!("?{n}")).collect();
	let sql = format!(
		"INSERT OR REPLACE INTO {table} ({names}) VALUES ({})",
		places.join(", ")
	);
	into.prepare_cached(&sql)
		.and_then(|mut statement| statement.execute(params_from_iter(row)))
		.map(drop)
		.map_err(database_error)
}
