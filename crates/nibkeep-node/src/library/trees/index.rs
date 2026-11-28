//! Each replica's index of its copies of trees ([technical design: trees]): for each path, the
//! version that this replica wrote or committed last, and the copy's size and modification
//! time then, which tell what to read, never what to replace. It is the replica's own, never
//! synced, in `trees.sqlite` in its folder, a database encrypted under a key derived from
//! its storage key. It is derived: a replica that loses it reads every file.
//!
//! [technical design: trees]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#15-trees

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use getrandom::SysRng;
use getrandom::rand_core::UnwrapErr;
use nibkeep_base::{EntityId, Hash, SpaceId, StatementId};
use nibkeep_store::EncryptedDatabase;
use rusqlite::{OptionalExtension, Transaction, params};

use crate::NodeError;

/// The file of the index, in the replica's folder.
pub(crate) const INDEX: &str = "trees.sqlite";

/// The context of the key that the index is encrypted under.
pub(crate) const INDEX_CONTEXT: &str = "nibkeep 2026-11 tree index";

/// The tables of the index.
const TABLES: &str = "
	CREATE TABLE IF NOT EXISTS entries (
		tree BLOB NOT NULL,
		path TEXT NOT NULL,
		entity BLOB NOT NULL,
		content BLOB,
		target TEXT,
		executable INTEGER NOT NULL,
		size INTEGER NOT NULL,
		modified INTEGER,
		read_at INTEGER NOT NULL,
		heads BLOB,
		parts BLOB,
		PRIMARY KEY (tree, path)
	) WITHOUT ROWID;
	CREATE TABLE IF NOT EXISTS roots (
		tree BLOB NOT NULL PRIMARY KEY,
		root BLOB NOT NULL,
		path TEXT NOT NULL
	) WITHOUT ROWID;
	CREATE TABLE IF NOT EXISTS purged (
		content BLOB NOT NULL PRIMARY KEY
	) WITHOUT ROWID;
	CREATE TABLE IF NOT EXISTS settled (
		space BLOB NOT NULL PRIMARY KEY,
		purges INTEGER NOT NULL
	) WITHOUT ROWID;
	CREATE TABLE IF NOT EXISTS whole (
		tree BLOB NOT NULL PRIMARY KEY
	) WITHOUT ROWID;
	CREATE TABLE IF NOT EXISTS unsettled (
		tree BLOB NOT NULL,
		path TEXT NOT NULL,
		entity BLOB NOT NULL,
		clashes INTEGER NOT NULL,
		settled INTEGER NOT NULL,
		edited INTEGER NOT NULL,
		in_tree INTEGER NOT NULL,
		secret INTEGER NOT NULL,
		emptied INTEGER NOT NULL,
		heads BLOB NOT NULL,
		before BLOB NOT NULL,
		others BLOB NOT NULL,
		sources BLOB NOT NULL,
		left_content BLOB,
		left_target TEXT,
		left_executable INTEGER NOT NULL,
		PRIMARY KEY (tree, path)
	) WITHOUT ROWID;
	CREATE TABLE IF NOT EXISTS stages (
		tree BLOB NOT NULL,
		path TEXT NOT NULL,
		stage INTEGER NOT NULL,
		at TEXT NOT NULL,
		content BLOB,
		target TEXT,
		executable INTEGER NOT NULL,
		text BLOB,
		PRIMARY KEY (tree, path, stage)
	) WITHOUT ROWID;
	CREATE TABLE IF NOT EXISTS repositories (
		tree BLOB NOT NULL,
		path TEXT NOT NULL,
		entity BLOB NOT NULL,
		record TEXT NOT NULL,
		PRIMARY KEY (tree, path)
	) WITHOUT ROWID;
	CREATE TABLE IF NOT EXISTS taken_parts (
		tree BLOB NOT NULL,
		revision BLOB NOT NULL,
		PRIMARY KEY (tree, revision)
	) WITHOUT ROWID;
	CREATE TABLE IF NOT EXISTS marked (
		tree BLOB NOT NULL,
		path TEXT NOT NULL,
		why TEXT NOT NULL,
		PRIMARY KEY (tree, path)
	) WITHOUT ROWID;
	CREATE TABLE IF NOT EXISTS secret_versions (
		tree BLOB NOT NULL,
		entity BLOB NOT NULL,
		content BLOB NOT NULL,
		sealed TEXT NOT NULL,
		PRIMARY KEY (tree, entity, content)
	) WITHOUT ROWID;
	CREATE TABLE IF NOT EXISTS purged_secrets (
		content BLOB NOT NULL PRIMARY KEY
	) WITHOUT ROWID;
	CREATE TABLE IF NOT EXISTS writing (
		tree BLOB NOT NULL,
		path TEXT NOT NULL,
		entity BLOB NOT NULL,
		content BLOB,
		target TEXT,
		executable INTEGER NOT NULL,
		PRIMARY KEY (tree, path)
	) WITHOUT ROWID;
";

/// What an index made before conflicts had stages held, which goes: the copies it recorded as
/// written beside paths stay marked.
const FORMER: &str = "
	DROP TABLE IF EXISTS conflicts;
	DROP TABLE IF EXISTS written_out;
	";

/// What clashes in a conflict.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[expect(
	clippy::struct_excessive_bools,
	reason = "each clash is apart from the others"
)]
pub(crate) struct Clashes {
	/// Versions of the content, or of a link's target.
	pub(crate) content: bool,
	/// A deletion and a change made apart from it.
	pub(crate) deletion: bool,
	/// Paths that the file was moved to apart.
	pub(crate) path: bool,
	/// Files added or moved to one path apart.
	pub(crate) files: bool,
	/// What a revert undoes and what later revisions changed.
	pub(crate) revert: bool,
}

impl Clashes {
	const fn bits(self) -> i64 {
		self.content as i64
			| (self.deletion as i64) << 1
			| (self.path as i64) << 2
			| (self.files as i64) << 3
			| (self.revert as i64) << 4
	}

	const fn of_bits(bits: i64) -> Self {
		Self {
			content: bits & 1 != 0,
			deletion: bits & 2 != 0,
			path: bits & 4 != 0,
			files: bits & 8 != 0,
			revert: bits & 16 != 0,
		}
	}

	/// Whether anything clashes.
	pub(crate) fn any(self) -> bool {
		self != Self::default()
	}
}

/// One stage of a conflict: what the base, this copy or the other side holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Stage {
	/// Its path in the tree.
	pub(crate) path: String,
	/// Its version.
	pub(crate) version: Version,
	/// Its text, where no version of the tree holds it, as of edits not committed or of a
	/// merge; of a secret file, sealed under a key derived from the space's secrets.
	pub(crate) text: Option<Vec<u8>>,
}

/// A conflict at a path of a tree's copy, kept until the person settles it, and once settled,
/// until a commit records it if the tree's own values clash.
#[derive(Clone, Debug, PartialEq, Eq)]
#[expect(
	clippy::struct_excessive_bools,
	reason = "each says one thing of the conflict"
)]
pub(crate) struct Unsettled {
	/// The file or link it is about.
	pub(crate) entity: EntityId,
	pub(crate) clashes: Clashes,
	/// Whether the person settled it, so that a commit records what the copy holds.
	pub(crate) settled: bool,
	/// Whether this copy's side holds changes not committed.
	pub(crate) edited: bool,
	/// Whether values of the tree clash with each other, which a commit settles, rather than
	/// changes not committed with the tree.
	pub(crate) in_tree: bool,
	/// Whether it is of a secret file.
	pub(crate) secret: bool,
	/// Whether a purge took what its stages held.
	pub(crate) emptied: bool,
	/// The statements it takes in, which a commit of the settlement replaces.
	pub(crate) heads: BTreeSet<StatementId>,
	/// The statements that this copy's side builds on.
	pub(crate) before: BTreeSet<StatementId>,
	/// The other files at the path that it takes in, which a commit of the settlement deletes.
	pub(crate) others: Vec<EntityId>,
	/// The contents that its stages were made of, which a purge of any of them empties.
	pub(crate) sources: Vec<Hash>,
	/// What the copy held when the conflict was written, if it was there.
	pub(crate) left: Option<Version>,
	pub(crate) base: Option<Stage>,
	pub(crate) ours: Option<Stage>,
	pub(crate) theirs: Option<Stage>,
}

/// A version of a file or a link of a tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Version {
	/// A file's content, and whether it is executable.
	File {
		/// The hash of its content.
		content: Hash,
		/// Whether it is executable.
		executable: bool,
	},
	/// A link's target.
	Link {
		/// What it points to.
		target: String,
	},
}

impl Version {
	/// The version with its executable bit as given; a link has none.
	pub(crate) fn with_bit(&self, executable: bool) -> Self {
		match self {
			Version::File { content, .. } => Version::File {
				content: *content,
				executable,
			},
			Version::Link { .. } => self.clone(),
		}
	}
}

/// The versions of the secret files of a tree that a replica wrote or committed, by file and
/// content, each with the sealed hashes of its secret blob keys.
pub(crate) type SecretVersions = BTreeMap<(EntityId, Hash), BTreeSet<Hash>>;

/// What the index holds of a path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
	/// The file or link at the path.
	pub(crate) entity: EntityId,
	/// Its version that the copy held when it was written or committed last.
	pub(crate) version: Version,
	/// The copy's size then.
	pub(crate) size: u64,
	/// The copy's modification time then, in nanoseconds since 1970, if the system says.
	pub(crate) modified: Option<i64>,
	/// When the copy was read, in nanoseconds since 1970, by the system's clock: a copy
	/// changed within two seconds before is read again, as its time may not tell.
	pub(crate) read_at: i64,
	/// The statements that the copy builds on, of its content, path, executable bit and
	/// deletions, which a commit replaces: those of the other files at its path that it
	/// takes in too. Empty if they are not known, as of an entry that an index made before
	/// this held.
	pub(crate) heads: BTreeSet<StatementId>,
	/// The contents that its version merges, if it is the merge of branches, which no blob
	/// holds.
	pub(crate) parts: Vec<Hash>,
}

/// How long before a copy was read a change may leave its time as it was: two seconds,
/// which covers the coarsest file systems, FAT's.
const RACY_NANOS: i64 = 2_000_000_000;

impl Entry {
	/// Whether the copy, as the file system says it is now, is as the entry says, without
	/// reading it: of the same size and time, which were not changed shortly before it was
	/// read.
	pub(crate) fn untouched(&self, size: u64, modified: Option<i64>) -> bool {
		self.size == size
			&& modified.is_some()
			&& self.modified == modified
			&& self
				.modified
				.is_some_and(|modified| modified.saturating_add(RACY_NANOS) < self.read_at)
	}
}

/// The index of a replica's copies of trees, open.
pub(crate) struct Index {
	database: EncryptedDatabase,
}

impl Index {
	/// Opens the index in the replica's folder, under `key`, making it if it is not there.
	pub(crate) fn open(folder: &Path, key: &nibkeep_crypto::Key) -> Result<Self, NodeError> {
		let database = EncryptedDatabase::open(&folder.join(INDEX), key, UnwrapErr(SysRng))?;
		let connection = database.connection();
		connection.execute_batch(TABLES).map_err(database_error)?;
		connection.execute_batch(FORMER).map_err(database_error)?;
		// The entries of an index made before they named what their copies build on.
		for column in ["heads", "parts"] {
			let there: bool = connection
				.query_row(
					"SELECT EXISTS (SELECT 1 FROM pragma_table_info('entries') WHERE name = ?1)",
					params![column],
					|row| row.get(0),
				)
				.map_err(database_error)?;
			if !there {
				connection
					.execute_batch(&format!("ALTER TABLE entries ADD COLUMN {column} BLOB"))
					.map_err(database_error)?;
			}
		}
		Ok(Self { database })
	}

	/// What the index holds of a tree, by path.
	pub(crate) fn entries(&self, tree: EntityId) -> Result<BTreeMap<String, Entry>, NodeError> {
		let connection = self.database.connection();
		let mut statement = connection
			.prepare(
				"SELECT path, entity, content, target, executable, size, modified, read_at, heads,
				 parts FROM entries WHERE tree = ?1",
			)
			.map_err(database_error)?;
		let rows = statement
			.query_map(params![tree.as_bytes().as_slice()], |row| {
				Ok((
					row.get::<_, String>(0)?,
					row.get::<_, Vec<u8>>(1)?,
					row.get::<_, Option<Vec<u8>>>(2)?,
					row.get::<_, Option<String>>(3)?,
					row.get::<_, bool>(4)?,
					row.get::<_, i64>(5)?,
					row.get::<_, Option<i64>>(6)?,
					row.get::<_, i64>(7)?,
					row.get::<_, Option<Vec<u8>>>(8)?,
					row.get::<_, Option<Vec<u8>>>(9)?,
				))
			})
			.map_err(database_error)?;
		let mut entries = BTreeMap::new();
		for row in rows {
			let (path, entity, content, target, executable, size, modified, read_at, heads, parts) =
				row.map_err(database_error)?;
			let (Some(entity), Some(version)) = (
				entity_of(&entity),
				version_from(content, target, executable),
			) else {
				continue;
			};
			entries.insert(
				path,
				Entry {
					entity,
					version,
					size: u64::try_from(size).unwrap_or(0),
					modified,
					read_at,
					heads: ids_of(&heads.unwrap_or_default()),
					parts: contents_of(&parts.unwrap_or_default()),
				},
			);
		}
		Ok(entries)
	}

	/// The paths of a tree that NibKeep wrote into its folder for other reasons, such as the
	/// version from before a reverted revision, which commits leave out, each with why.
	pub(crate) fn marked(&self, tree: EntityId) -> Result<BTreeMap<String, String>, NodeError> {
		let connection = self.database.connection();
		let mut statement = connection
			.prepare("SELECT path, why FROM marked WHERE tree = ?1")
			.map_err(database_error)?;
		let rows = statement
			.query_map(params![tree.as_bytes().as_slice()], |row| {
				Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
			})
			.map_err(database_error)?;
		rows.collect::<Result<_, _>>().map_err(database_error)
	}

	/// Forgets marked paths, whose copies are gone.
	pub(crate) fn unmark(&self, tree: EntityId, paths: &[String]) -> Result<(), NodeError> {
		let connection = self.database.connection();
		for path in paths {
			connection
				.execute(
					"DELETE FROM marked WHERE tree = ?1 AND path = ?2",
					params![tree.as_bytes().as_slice(), path],
				)
				.map_err(database_error)?;
		}
		Ok(())
	}

	/// Keeps a conflict at a path of a tree's copy, in place of any there, with its stages.
	pub(crate) fn keep_conflict(
		&self,
		tree: EntityId,
		path: &str,
		conflict: &Unsettled,
	) -> Result<(), NodeError> {
		let tree = tree.as_bytes().as_slice();
		let transaction = self
			.database
			.connection()
			.unchecked_transaction()
			.map_err(database_error)?;
		let (content, target, executable) = version_into(conflict.left.as_ref());
		transaction
			.execute(
				"INSERT OR REPLACE INTO unsettled (tree, path, entity, clashes, settled, edited,
				 in_tree, secret, emptied, heads, before, others, sources, left_content,
				 left_target, left_executable)
				 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
				params![
					tree,
					path,
					conflict.entity.as_bytes().as_slice(),
					conflict.clashes.bits(),
					conflict.settled,
					conflict.edited,
					conflict.in_tree,
					conflict.secret,
					conflict.emptied,
					ids_into(&conflict.heads),
					ids_into(&conflict.before),
					conflict
						.others
						.iter()
						.flat_map(|other| *other.as_bytes())
						.collect::<Vec<u8>>(),
					contents_into(&conflict.sources),
					content,
					target,
					executable,
				],
			)
			.map_err(database_error)?;
		transaction
			.execute(
				"DELETE FROM stages WHERE tree = ?1 AND path = ?2",
				params![tree, path],
			)
			.map_err(database_error)?;
		let stages = [&conflict.base, &conflict.ours, &conflict.theirs];
		for (number, stage) in (1_i64..).zip(stages) {
			let Some(stage) = stage else {
				continue;
			};
			let (content, target, executable) = version_into(Some(&stage.version));
			transaction
				.execute(
					"INSERT INTO stages (tree, path, stage, at, content, target, executable, text)
					 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
					params![
						tree, path, number, stage.path, content, target, executable, stage.text
					],
				)
				.map_err(database_error)?;
		}
		transaction.commit().map_err(database_error)
	}

	/// Forgets the conflicts at these paths of a tree's copy.
	pub(crate) fn forget_conflicts(
		&self,
		tree: EntityId,
		paths: &[String],
	) -> Result<(), NodeError> {
		let connection = self.database.connection();
		for path in paths {
			for table in ["unsettled", "stages"] {
				connection
					.execute(
						&format!("DELETE FROM {table} WHERE tree = ?1 AND path = ?2"),
						params![tree.as_bytes().as_slice(), path],
					)
					.map_err(database_error)?;
			}
		}
		Ok(())
	}

	/// The conflicts of a tree's copy, by path, with their stages.
	pub(crate) fn conflicts(
		&self,
		tree: EntityId,
	) -> Result<BTreeMap<String, Unsettled>, NodeError> {
		let connection = self.database.connection();
		let mut statement = connection
			.prepare(
				"SELECT path, entity, clashes, settled, edited, in_tree, secret, emptied, heads,
				 before, others, sources, left_content, left_target, left_executable
				 FROM unsettled WHERE tree = ?1",
			)
			.map_err(database_error)?;
		let rows = statement
			.query_map(params![tree.as_bytes().as_slice()], |row| {
				let entity = entity_of(&row.get::<_, Vec<u8>>(1)?);
				let clashes = Clashes::of_bits(row.get(2)?);
				let (settled, edited, in_tree) = (row.get(3)?, row.get(4)?, row.get(5)?);
				let (secret, emptied) = (row.get(6)?, row.get(7)?);
				let heads = ids_of(&row.get::<_, Vec<u8>>(8)?);
				let before = ids_of(&row.get::<_, Vec<u8>>(9)?);
				let others = row.get::<_, Vec<u8>>(10)?;
				let sources = contents_of(&row.get::<_, Vec<u8>>(11)?);
				let left = version_from(row.get(12)?, row.get(13)?, row.get(14)?);
				let conflict = entity.map(|entity| Unsettled {
					entity,
					clashes,
					settled,
					edited,
					in_tree,
					secret,
					emptied,
					heads,
					before,
					others: others
						.as_chunks::<16>()
						.0
						.iter()
						.map(|entity| EntityId::from_bytes(*entity))
						.collect(),
					sources,
					left,
					base: None,
					ours: None,
					theirs: None,
				});
				Ok((row.get::<_, String>(0)?, conflict))
			})
			.map_err(database_error)?;
		let mut conflicts = BTreeMap::new();
		for row in rows {
			if let (path, Some(conflict)) = row.map_err(database_error)? {
				conflicts.insert(path, conflict);
			}
		}
		if conflicts.is_empty() {
			return Ok(conflicts);
		}
		let mut statement = connection
			.prepare(
				"SELECT path, stage, at, content, target, executable, text FROM stages
				 WHERE tree = ?1",
			)
			.map_err(database_error)?;
		let rows = statement
			.query_map(params![tree.as_bytes().as_slice()], |row| {
				let version = version_from(row.get(3)?, row.get(4)?, row.get(5)?);
				let (at, text): (String, Option<Vec<u8>>) = (row.get(2)?, row.get(6)?);
				let stage = version.map(|version| Stage {
					path: at,
					version,
					text,
				});
				Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?, stage))
			})
			.map_err(database_error)?;
		for row in rows {
			let (path, number, stage) = row.map_err(database_error)?;
			let Some(conflict) = conflicts.get_mut(&path) else {
				continue;
			};
			match number {
				1 => conflict.base = stage,
				2 => conflict.ours = stage,
				_ => conflict.theirs = stage,
			}
		}
		Ok(conflicts)
	}

	/// Notes the versions of secret files that an update of a tree is about to write, by
	/// path, in place of those noted before: with the secrets locked, a copy that holds one
	/// after a crash is told from an edit by this alone ([technical design: trees]).
	///
	/// [technical design: trees]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#15-trees
	pub(crate) fn about_to_write(
		&self,
		tree: EntityId,
		versions: &[(String, EntityId, Version)],
	) -> Result<(), NodeError> {
		let tree = tree.as_bytes().as_slice();
		let transaction = self
			.database
			.connection()
			.unchecked_transaction()
			.map_err(database_error)?;
		transaction
			.execute("DELETE FROM writing WHERE tree = ?1", params![tree])
			.map_err(database_error)?;
		{
			let mut noting = transaction
				.prepare(
					"INSERT OR REPLACE INTO writing (tree, path, entity, content, target, executable)
					 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
				)
				.map_err(database_error)?;
			for (path, entity, version) in versions {
				let (content, target, executable) = match version {
					Version::File {
						content,
						executable,
					} => (Some(content.to_multihash()), None, *executable),
					Version::Link { target } => (None, Some(target.as_str()), false),
				};
				noting
					.execute(params![
						tree,
						path,
						entity.as_bytes().as_slice(),
						content,
						target,
						executable
					])
					.map_err(database_error)?;
			}
		}
		transaction.commit().map_err(database_error)
	}

	/// Forgets the versions that an update of a tree noted it was about to write.
	pub(crate) fn forget_writing(&self, tree: EntityId) -> Result<(), NodeError> {
		self.database
			.connection()
			.execute(
				"DELETE FROM writing WHERE tree = ?1",
				params![tree.as_bytes().as_slice()],
			)
			.map(drop)
			.map_err(database_error)
	}

	/// The versions that an update of a tree noted it was about to write, by path, if it was
	/// cut short before it forgot them.
	pub(crate) fn writing(
		&self,
		tree: EntityId,
	) -> Result<Vec<(String, EntityId, Version)>, NodeError> {
		let connection = self.database.connection();
		let mut statement = connection
			.prepare(
				"SELECT path, entity, content, target, executable FROM writing WHERE tree = ?1",
			)
			.map_err(database_error)?;
		let rows = statement
			.query_map(params![tree.as_bytes().as_slice()], |row| {
				Ok((
					row.get::<_, String>(0)?,
					row.get::<_, Vec<u8>>(1)?,
					row.get::<_, Option<Vec<u8>>>(2)?,
					row.get::<_, Option<String>>(3)?,
					row.get::<_, bool>(4)?,
				))
			})
			.map_err(database_error)?;
		let mut writing = Vec::new();
		for row in rows {
			let (path, entity, content, target, executable) = row.map_err(database_error)?;
			let Some(entity) = entity_of(&entity) else {
				continue;
			};
			let version = match (content, target) {
				(Some(content), None) => match Hash::from_multihash(&content) {
					Ok(content) => Version::File {
						content,
						executable,
					},
					Err(_) => continue,
				},
				(None, Some(target)) => Version::Link { target },
				_ => continue,
			};
			writing.push((path, entity, version));
		}
		Ok(writing)
	}

	/// Records that this copy holds the Git repository `entity` at `path`, as a commit or a
	/// clone left it, with what Git said of it then, `record`: what a later commit tells
	/// what changed here from.
	pub(crate) fn hold_repository(
		&self,
		tree: EntityId,
		path: &str,
		(entity, record): (EntityId, &str),
	) -> Result<(), NodeError> {
		self.database
			.connection()
			.execute(
				"INSERT OR REPLACE INTO repositories (tree, path, entity, record)
				 VALUES (?1, ?2, ?3, ?4)",
				params![
					tree.as_bytes().as_slice(),
					path,
					entity.as_bytes().as_slice(),
					record
				],
			)
			.map(drop)
			.map_err(database_error)
	}

	/// Forgets the Git repositories that this copy held at these paths.
	pub(crate) fn forget_repositories(
		&self,
		tree: EntityId,
		paths: &[String],
	) -> Result<(), NodeError> {
		let connection = self.database.connection();
		for path in paths {
			connection
				.execute(
					"DELETE FROM repositories WHERE tree = ?1 AND path = ?2",
					params![tree.as_bytes().as_slice(), path],
				)
				.map_err(database_error)?;
		}
		Ok(())
	}

	/// The Git repositories that this copy holds, by path, each with what Git said of it
	/// when this copy last recorded or cloned it.
	pub(crate) fn repositories(
		&self,
		tree: EntityId,
	) -> Result<BTreeMap<String, (EntityId, String)>, NodeError> {
		let connection = self.database.connection();
		let mut statement = connection
			.prepare("SELECT path, entity, record FROM repositories WHERE tree = ?1")
			.map_err(database_error)?;
		let rows = statement
			.query_map(params![tree.as_bytes().as_slice()], |row| {
				Ok((
					row.get::<_, String>(0)?,
					row.get::<_, Vec<u8>>(1)?,
					row.get::<_, String>(2)?,
				))
			})
			.map_err(database_error)?;
		let mut held = BTreeMap::new();
		for row in rows {
			let (path, entity, record) = row.map_err(database_error)?;
			if let Some(entity) = entity_of(&entity) {
				held.insert(path, (entity, record));
			}
		}
		Ok(held)
	}

	/// Records that this copy took the parts that arrived of commits not yet whole.
	pub(crate) fn take_parts(
		&self,
		tree: EntityId,
		revisions: &[EntityId],
	) -> Result<(), NodeError> {
		let connection = self.database.connection();
		for revision in revisions {
			connection
				.execute(
					"INSERT OR IGNORE INTO taken_parts (tree, revision) VALUES (?1, ?2)",
					params![tree.as_bytes().as_slice(), revision.as_bytes().as_slice()],
				)
				.map_err(database_error)?;
		}
		Ok(())
	}

	/// The commits not yet whole whose parts this copy took, by their revisions.
	pub(crate) fn taken_parts(&self, tree: EntityId) -> Result<BTreeSet<EntityId>, NodeError> {
		let connection = self.database.connection();
		let mut statement = connection
			.prepare("SELECT revision FROM taken_parts WHERE tree = ?1")
			.map_err(database_error)?;
		let rows = statement
			.query_map(params![tree.as_bytes().as_slice()], |row| {
				row.get::<_, Vec<u8>>(0)
			})
			.map_err(database_error)?;
		let mut taken = BTreeSet::new();
		for row in rows {
			if let Some(revision) = entity_of(&row.map_err(database_error)?) {
				taken.insert(revision);
			}
		}
		Ok(taken)
	}

	/// Whether the index holds the whole copy of a tree, so that a path it lacks was never
	/// written or committed here: not after the index was lost, until a status or a commit
	/// finds every copy that the tree holds to be a version it knows.
	pub(crate) fn knows(&self, tree: EntityId) -> Result<bool, NodeError> {
		self.database
			.connection()
			.query_row(
				"SELECT EXISTS (SELECT 1 FROM whole WHERE tree = ?1)",
				params![tree.as_bytes().as_slice()],
				|row| row.get(0),
			)
			.map_err(database_error)
	}

	/// Records that the index holds the whole copy of a tree.
	pub(crate) fn know(&self, tree: EntityId) -> Result<(), NodeError> {
		self.database
			.connection()
			.execute(
				"INSERT OR IGNORE INTO whole (tree) VALUES (?1)",
				params![tree.as_bytes().as_slice()],
			)
			.map(drop)
			.map_err(database_error)
	}

	/// The roots that this replica recorded for its copies of trees, by tree, with their
	/// folders: which folders are its trees' copies, which no other replica can say for it.
	pub(crate) fn roots(&self) -> Result<BTreeMap<EntityId, (EntityId, PathBuf)>, NodeError> {
		let connection = self.database.connection();
		let mut statement = connection
			.prepare("SELECT tree, root, path FROM roots")
			.map_err(database_error)?;
		let rows = statement
			.query_map([], |row| {
				Ok((
					row.get::<_, Vec<u8>>(0)?,
					row.get::<_, Vec<u8>>(1)?,
					row.get::<_, String>(2)?,
				))
			})
			.map_err(database_error)?;
		let mut roots = BTreeMap::new();
		for row in rows {
			let (tree, root, path) = row.map_err(database_error)?;
			if let (Some(tree), Some(root)) = (entity_of(&tree), entity_of(&root)) {
				roots.insert(tree, (root, PathBuf::from(path)));
			}
		}
		Ok(roots)
	}

	/// Records that this replica keeps a copy of a tree in `folder`, at a root it recorded.
	pub(crate) fn set_root(
		&self,
		tree: EntityId,
		root: EntityId,
		folder: &Path,
	) -> Result<(), NodeError> {
		self.database
			.connection()
			.execute(
				"INSERT OR REPLACE INTO roots (tree, root, path) VALUES (?1, ?2, ?3)",
				params![
					tree.as_bytes().as_slice(),
					root.as_bytes().as_slice(),
					folder.to_string_lossy()
				],
			)
			.map(drop)
			.map_err(database_error)
	}

	/// Marks a path that NibKeep wrote into a tree's folder for another reason, such as the
	/// version from before a reverted revision, which commits leave out.
	pub(crate) fn mark(&self, tree: EntityId, path: &str, why: &str) -> Result<(), NodeError> {
		self.database
			.connection()
			.execute(
				"INSERT OR REPLACE INTO marked (tree, path, why) VALUES (?1, ?2, ?3)",
				params![tree.as_bytes().as_slice(), path, why],
			)
			.map(drop)
			.map_err(database_error)
	}

	/// The contents that this replica learned were purged: no commit seals them again,
	/// whether or not a copy still has its entry.
	pub(crate) fn purged(&self) -> Result<BTreeSet<Hash>, NodeError> {
		let connection = self.database.connection();
		let mut statement = connection
			.prepare("SELECT content FROM purged")
			.map_err(database_error)?;
		let rows = statement
			.query_map([], |row| row.get::<_, Vec<u8>>(0))
			.map_err(database_error)?;
		let mut purged = BTreeSet::new();
		for row in rows {
			if let Ok(content) = Hash::from_multihash(&row.map_err(database_error)?) {
				purged.insert(content);
			}
		}
		Ok(purged)
	}

	/// Records contents that were purged.
	pub(crate) fn add_purged(&self, contents: &BTreeSet<Hash>) -> Result<(), NodeError> {
		self.add_contents("purged", contents)
	}

	/// The contents of secret fields that this replica learned were purged: no commit seals
	/// them again as a secret file's. The same content in an ordinary file is purged apart.
	pub(crate) fn purged_secrets(&self) -> Result<BTreeSet<Hash>, NodeError> {
		let connection = self.database.connection();
		let mut statement = connection
			.prepare("SELECT content FROM purged_secrets")
			.map_err(database_error)?;
		let rows = statement
			.query_map([], |row| row.get::<_, Vec<u8>>(0))
			.map_err(database_error)?;
		let mut purged = BTreeSet::new();
		for row in rows {
			if let Ok(content) = Hash::from_multihash(&row.map_err(database_error)?) {
				purged.insert(content);
			}
		}
		Ok(purged)
	}

	/// Records contents of secret fields that were purged.
	pub(crate) fn add_purged_secrets(&self, contents: &BTreeSet<Hash>) -> Result<(), NodeError> {
		self.add_contents("purged_secrets", contents)
	}

	/// Adds contents to a table of contents.
	fn add_contents(&self, table: &str, contents: &BTreeSet<Hash>) -> Result<(), NodeError> {
		let connection = self.database.connection();
		let mut statement = connection
			.prepare(&format!(
				"INSERT OR IGNORE INTO {table} (content) VALUES (?1)"
			))
			.map_err(database_error)?;
		for content in contents {
			statement
				.execute(params![content.to_multihash()])
				.map_err(database_error)?;
		}
		Ok(())
	}

	/// Records the sealed hashes of the secret blob keys of a version of a secret file of a
	/// tree that this replica wrote or committed, read while its secrets were unlocked, so
	/// that a purge of that content, which names sealed hashes, is known while they are
	/// locked too. Hashes recorded before stay.
	pub(crate) fn note_secret(
		&self,
		tree: EntityId,
		(entity, content): (EntityId, Hash),
		sealed: &BTreeSet<Hash>,
	) -> Result<(), NodeError> {
		let connection = self.database.connection();
		let key = params![
			tree.as_bytes().as_slice(),
			entity.as_bytes().as_slice(),
			content.to_multihash()
		];
		let known: Option<String> = connection
			.query_row(
				"SELECT sealed FROM secret_versions WHERE tree = ?1 AND entity = ?2 AND content = ?3",
				key,
				|row| row.get(0),
			)
			.optional()
			.map_err(database_error)?;
		let mut all = known.as_deref().map_or_default(hashes_of);
		let before = all.len();
		all.extend(sealed.iter().copied());
		if known.is_some() && all.len() == before {
			return Ok(());
		}
		let joined = all.iter().map(Hash::to_string).collect::<Vec<_>>().join(
			"
",
		);
		connection
			.execute(
				"INSERT OR REPLACE INTO secret_versions (tree, entity, content, sealed)
				 VALUES (?1, ?2, ?3, ?4)",
				params![
					tree.as_bytes().as_slice(),
					entity.as_bytes().as_slice(),
					content.to_multihash(),
					joined
				],
			)
			.map(drop)
			.map_err(database_error)
	}

	/// The versions of the secret files of a tree that this replica wrote or committed, by
	/// file and content, each with the sealed hashes of its secret blob keys.
	pub(crate) fn secret_versions(&self, tree: EntityId) -> Result<SecretVersions, NodeError> {
		let connection = self.database.connection();
		let mut statement = connection
			.prepare("SELECT entity, content, sealed FROM secret_versions WHERE tree = ?1")
			.map_err(database_error)?;
		let rows = statement
			.query_map(params![tree.as_bytes().as_slice()], |row| {
				Ok((
					row.get::<_, Vec<u8>>(0)?,
					row.get::<_, Vec<u8>>(1)?,
					row.get::<_, String>(2)?,
				))
			})
			.map_err(database_error)?;
		let mut versions = BTreeMap::new();
		for row in rows {
			let (entity, content, sealed) = row.map_err(database_error)?;
			if let (Some(entity), Ok(content)) =
				(entity_of(&entity), Hash::from_multihash(&content))
			{
				versions.insert((entity, content), hashes_of(&sealed));
			}
		}
		Ok(versions)
	}

	/// How many purged blobs a space had when its trees' copies were last settled, if they
	/// ever were.
	pub(crate) fn settled(&self, space: SpaceId) -> Result<Option<usize>, NodeError> {
		self.database
			.connection()
			.query_row(
				"SELECT purges FROM settled WHERE space = ?1",
				params![space.as_bytes().as_slice()],
				|row| row.get::<_, i64>(0),
			)
			.optional()
			.map(|purges| purges.and_then(|purges| usize::try_from(purges).ok()))
			.map_err(database_error)
	}

	/// Records how many purged blobs a space had when its trees' copies were settled.
	pub(crate) fn set_settled(&self, space: SpaceId, purges: usize) -> Result<(), NodeError> {
		self.database
			.connection()
			.execute(
				"INSERT OR REPLACE INTO settled (space, purges) VALUES (?1, ?2)",
				params![
					space.as_bytes().as_slice(),
					i64::try_from(purges).unwrap_or(i64::MAX)
				],
			)
			.map(drop)
			.map_err(database_error)
	}

	/// Changes what the index holds of a tree, at once: removes the entries of `removed`,
	/// then sets those of `set`.
	pub(crate) fn change(
		&mut self,
		tree: EntityId,
		removed: &[String],
		set: &[(String, Entry)],
	) -> Result<(), NodeError> {
		if removed.is_empty() && set.is_empty() {
			return Ok(());
		}
		let transaction = self
			.database
			.connection_mut()
			.transaction()
			.map_err(database_error)?;
		change_in(&transaction, tree, removed, set)?;
		transaction.commit().map_err(database_error)
	}
}

/// Changes the entries of a tree in a transaction, as [`Index::change`] does.
fn change_in(
	transaction: &Transaction<'_>,
	tree: EntityId,
	removed: &[String],
	set: &[(String, Entry)],
) -> Result<(), NodeError> {
	let tree = tree.as_bytes().as_slice();
	{
		let mut removing = transaction
			.prepare("DELETE FROM entries WHERE tree = ?1 AND path = ?2")
			.map_err(database_error)?;
		for path in removed {
			removing
				.execute(params![tree, path])
				.map_err(database_error)?;
		}
	}
	let mut setting = transaction
		.prepare(
			"INSERT OR REPLACE INTO entries
			 (tree, path, entity, content, target, executable, size, modified, read_at, heads, parts)
			 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
		)
		.map_err(database_error)?;
	for (path, entry) in set {
		let (content, target, executable) = version_into(Some(&entry.version));
		setting
			.execute(params![
				tree,
				path,
				entry.entity.as_bytes().as_slice(),
				content,
				target,
				executable,
				i64::try_from(entry.size).unwrap_or(i64::MAX),
				entry.modified,
				entry.read_at,
				ids_into(&entry.heads),
				contents_into(&entry.parts),
			])
			.map_err(database_error)?;
	}
	Ok(())
}

/// A version as the index keeps it: a content hash or a link's target, and an executable bit.
fn version_into(version: Option<&Version>) -> (Option<Vec<u8>>, Option<&str>, bool) {
	match version {
		Some(Version::File {
			content,
			executable,
		}) => (Some(content.to_multihash()), None, *executable),
		Some(Version::Link { target }) => (None, Some(target.as_str()), false),
		None => (None, None, false),
	}
}

/// The version that the index keeps, if it keeps one.
fn version_from(
	content: Option<Vec<u8>>,
	target: Option<String>,
	executable: bool,
) -> Option<Version> {
	match (content, target) {
		(Some(content), None) => Some(Version::File {
			content: Hash::from_multihash(&content).ok()?,
			executable,
		}),
		(None, Some(target)) => Some(Version::Link { target }),
		_ => None,
	}
}

/// Statements' IDs one after another.
fn ids_into(ids: &BTreeSet<StatementId>) -> Vec<u8> {
	ids.iter().flat_map(|id| *id.as_bytes()).collect()
}

/// The statements' IDs written one after another.
fn ids_of(bytes: &[u8]) -> BTreeSet<StatementId> {
	bytes
		.as_chunks::<16>()
		.0
		.iter()
		.map(|id| StatementId::from_bytes(*id))
		.collect()
}

/// Content hashes one on each line.
fn contents_into(contents: &[Hash]) -> Vec<u8> {
	let lines: Vec<String> = contents.iter().map(Hash::to_string).collect();
	lines.join("\n").into_bytes()
}

/// The content hashes written one on each line.
fn contents_of(bytes: &[u8]) -> Vec<Hash> {
	String::from_utf8_lossy(bytes)
		.lines()
		.filter_map(|line| line.parse().ok())
		.collect()
}

/// The hashes written one on each line.
fn hashes_of(text: &str) -> BTreeSet<Hash> {
	text.lines().filter_map(|line| line.parse().ok()).collect()
}

/// An entity's ID from its bytes, if they are one.
fn entity_of(bytes: &[u8]) -> Option<EntityId> {
	<[u8; 16]>::try_from(bytes).ok().map(EntityId::from_bytes)
}

/// The error of a database that fails.
fn database_error(error: rusqlite::Error) -> NodeError {
	NodeError::Store(nibkeep_store::StoreError::Database(error))
}
