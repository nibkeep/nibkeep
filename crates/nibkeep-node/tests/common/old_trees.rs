//! Trees, the earlier shape of folders with commits, recorded as NibKeep 0.4.0 recorded them:
//! each file held its path, and named the tree and the commit that last recorded it; and what
//! that version's index knew of a tree's copy on a device.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use nibkeep_base::{EntityId, SpaceId, StatementId};
use nibkeep_model::{FieldName, Name, Value, fields};
use nibkeep_node::{Edit, Library};
use nibkeep_std::{
	COMMITTED_IN, CONTENT, FILE, IN_TREE, LINK_TARGET, MESSAGE, ON_DEVICE, PARTS, PATH, REVISION,
	ROOT_OF, SECRET_CONTENT, SECRET_FILE, SYMBOLIC_LINK, TREE, TREE_PATH, TREE_ROOT,
};
use nibkeep_testkit::TestRng;
use rusqlite::params;

use super::today;

/// What a commit to a tree did at a path.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Did<'a> {
	/// Made a file with this text, or wrote its next version.
	Wrote(&'a str),
	/// Made a secret file with this text.
	WroteSecret(&'a str),
	/// Made a link to this target.
	Linked(&'a str),
	/// Moved it to another path.
	Moved(&'a str),
	Deleted,
}

/// A tree of the personal space of a library, with what is in it by path.
pub(crate) struct OldTree {
	pub(crate) tree: EntityId,
	pub(crate) files: BTreeMap<String, EntityId>,
	/// Its commits, in order.
	pub(crate) revisions: Vec<EntityId>,
	/// When the last change was made.
	at: u64,
}

fn name_of(path: &str) -> Value {
	let name = path.rsplit('/').next().expect("a name");
	Value::Name(Name::new(name))
}

impl OldTree {
	/// Records a tree with a name.
	pub(crate) fn new(library: &mut Library, name: &str, at: u64, rng: &mut TestRng) -> Self {
		let personal = library.personal_space();
		let values = vec![(fields::NAME, Value::Name(Name::new(name)))];
		let tree = library
			.create_entity(personal, &[TREE], values, at, rng)
			.expect("records a tree");
		Self {
			tree,
			files: BTreeMap::new(),
			revisions: Vec::new(),
			at,
		}
	}

	/// The time of the next change.
	pub(crate) fn tick(&mut self) -> u64 {
		self.at += 1_000;
		self.at
	}

	/// Records a commit, in as many parts as what it did, and one more for the commit itself.
	pub(crate) fn commit(
		&mut self,
		library: &mut Library,
		message: &str,
		did: &[(&str, Did<'_>)],
		rng: &mut TestRng,
	) -> EntityId {
		let personal = library.personal_space();
		let at = self.tick();
		let parts = i64::try_from(did.len() + 1).expect("few");
		let values = vec![
			(IN_TREE, Value::Reference(self.tree)),
			(MESSAGE, Value::Text(message.to_owned())),
			(PARTS, Value::Integer(parts)),
		];
		let revision = library
			.create_entity(personal, &[REVISION], values, at, rng)
			.expect("records a commit");
		for &(path, did) in did {
			self.part(library, revision, (path, did), rng);
		}
		self.revisions.push(revision);
		revision
	}

	/// Records one part of a commit.
	pub(crate) fn part(
		&mut self,
		library: &mut Library,
		revision: EntityId,
		(path, did): (&str, Did<'_>),
		rng: &mut TestRng,
	) {
		let personal = library.personal_space();
		let at = self.at;
		let (kind, field, value) = match did {
			Did::Wrote(text) => (FILE, CONTENT, content(library, text, at, rng)),
			Did::WroteSecret(text) => (
				SECRET_FILE,
				SECRET_CONTENT,
				secret_content(library, (path, text), at, rng),
			),
			Did::Linked(target) => (SYMBOLIC_LINK, LINK_TARGET, Value::Text(target.to_owned())),
			Did::Moved(to) => {
				let file = self.files.remove(path).expect("in the tree");
				let edits = vec![
					Edit::Set(TREE_PATH, vec![Value::Text(to.to_owned())]),
					Edit::Set(fields::NAME, vec![name_of(to)]),
				];
				self.edit(library, (file, revision), edits, rng);
				self.files.insert(to.to_owned(), file);
				return;
			}
			Did::Deleted => {
				let file = self.files.remove(path).expect("in the tree");
				self.edit(library, (file, revision), vec![Edit::Delete], rng);
				return;
			}
		};
		if let Some(&file) = self.files.get(path) {
			let edits = vec![Edit::Set(field, vec![value])];
			self.edit(library, (file, revision), edits, rng);
			return;
		}
		let values = vec![
			(fields::NAME, name_of(path)),
			(IN_TREE, Value::Reference(self.tree)),
			(TREE_PATH, Value::Text(path.to_owned())),
			(field, value),
			(COMMITTED_IN, Value::Reference(revision)),
		];
		let file = library
			.create_entity(personal, &[kind], values, at, rng)
			.expect("records a file");
		self.files.insert(path.to_owned(), file);
	}

	fn edit(
		&self,
		library: &mut Library,
		(file, revision): (EntityId, EntityId),
		mut edits: Vec<Edit>,
		rng: &mut TestRng,
	) {
		let personal = library.personal_space();
		edits.push(Edit::Set(COMMITTED_IN, vec![Value::Reference(revision)]));
		library
			.edit_entity(personal, file, edits, &today(), self.at, rng)
			.expect("records a part");
	}

	/// Records that the tree's folder on this library's device is `root`. Returns the record.
	pub(crate) fn root(
		&mut self,
		library: &mut Library,
		root: &Path,
		rng: &mut TestRng,
	) -> EntityId {
		let personal = library.personal_space();
		let device = library.user_and_device().expect("reads").1.id;
		let values = vec![
			(ROOT_OF, Value::Reference(self.tree)),
			(ON_DEVICE, Value::Reference(device)),
			(PATH, Value::Text(root.to_string_lossy().into_owned())),
		];
		let at = self.tick();
		library
			.create_entity(personal, &[TREE_ROOT], values, at, rng)
			.expect("records a root")
	}
}

/// Seals a text as a file's content.
fn content(library: &mut Library, text: &str, at: u64, rng: &mut TestRng) -> Value {
	let personal = library.personal_space();
	let hash = library
		.import_blob(personal, text.as_bytes(), at, rng)
		.expect("seals");
	// Without its length, as that version recorded it.
	Value::content(hash)
}

/// Seals a text as a secret file's content, by a secret file of its own that goes again.
fn secret_content(
	library: &mut Library,
	(path, text): (&str, &str),
	at: u64,
	rng: &mut TestRng,
) -> Value {
	let personal = library.personal_space();
	let made = library
		.add_secret_file(personal, path, text.as_bytes(), &[], at, rng)
		.expect("seals")
		.file;
	let value = values(library, made, &SECRET_CONTENT).remove(0);
	library
		.edit_entity(personal, made, vec![Edit::Delete], &today(), at, rng)
		.expect("deletes");
	value
}

/// The values of an entity's field, as the library shows them today.
fn values(library: &Library, entity: EntityId, field: &FieldName) -> Vec<Value> {
	library
		.entity(library.personal_space(), entity, super::this_day())
		.expect("reads")
		.expect("the entity")
		.values(field)
		.iter()
		.map(|shown| shown.value.clone())
		.collect()
}

/// What the index of NibKeep 0.4.0 held of a path of a tree's copy.
pub(crate) struct OldEntry<'a> {
	pub(crate) path: &'a str,
	pub(crate) entity: EntityId,
	/// The text that the copy held when it was written or committed last.
	pub(crate) text: &'a str,
	/// The statements that it builds on.
	pub(crate) heads: Vec<StatementId>,
}

/// Writes the index that NibKeep 0.4.0 kept of the copy of a tree at `root`, which holds the
/// whole tree, into the closed library in `directory`, with entries whose copies are read
/// again. `more` gives it what else it is to hold.
pub(crate) fn old_index(
	directory: &Path,
	unlocker: &nibkeep_node::Unlocker<'_>,
	(space, tree, record, root): (SpaceId, EntityId, EntityId, &Path),
	entries: &[OldEntry<'_>],
	more: impl FnOnce(&rusqlite::Connection),
) {
	let (replica, _) = super::replica_keys(directory, unlocker, space);
	let key = replica.storage.derive("nibkeep 2026-11 tree index");
	let path = super::replica_folder(directory).join("trees.sqlite");
	let rng = getrandom::rand_core::UnwrapErr(getrandom::SysRng);
	let database = nibkeep_store::EncryptedDatabase::open(&path, &key, rng).expect("opens");
	let connection = database.connection();
	connection.execute_batch(TABLES).expect("makes the tables");
	let tree = tree.as_bytes().as_slice();
	connection
		.execute(
			"INSERT INTO roots (tree, root, path) VALUES (?1, ?2, ?3)",
			params![tree, record.as_bytes().as_slice(), root.to_string_lossy()],
		)
		.expect("notes the root");
	connection
		.execute("INSERT INTO whole (tree) VALUES (?1)", params![tree])
		.expect("notes that it is whole");
	for entry in entries {
		let heads: Vec<u8> = (entry.heads.iter())
			.flat_map(|head| *head.as_bytes())
			.collect();
		let content = nibkeep_base::Hash::of(entry.text.as_bytes()).to_multihash();
		connection
			.execute(
				"INSERT INTO entries (tree, path, entity, content, target, executable, size,
				 modified, read_at, heads, parts)
				 VALUES (?1, ?2, ?3, ?4, NULL, 0, ?5, NULL, 0, ?6, NULL)",
				params![
					tree,
					entry.path,
					entry.entity.as_bytes().as_slice(),
					content,
					i64::try_from(entry.text.len()).expect("short"),
					heads
				],
			)
			.expect("notes an entry");
	}
	more(connection);
}

/// Whether the index of NibKeep 0.4.0 is there.
pub(crate) fn has_old_index(directory: &Path) -> bool {
	fs::symlink_metadata(super::replica_folder(directory).join("trees.sqlite")).is_ok()
}

/// The tables of the index, as NibKeep 0.4.0 made them.
const TABLES: &str = "
	CREATE TABLE entries (
		tree BLOB NOT NULL, path TEXT NOT NULL, entity BLOB NOT NULL, content BLOB, target TEXT,
		executable INTEGER NOT NULL, size INTEGER NOT NULL, modified INTEGER,
		read_at INTEGER NOT NULL, heads BLOB, parts BLOB, PRIMARY KEY (tree, path)
	) WITHOUT ROWID;
	CREATE TABLE roots (
		tree BLOB NOT NULL PRIMARY KEY, root BLOB NOT NULL, path TEXT NOT NULL
	) WITHOUT ROWID;
	CREATE TABLE purged (content BLOB NOT NULL PRIMARY KEY) WITHOUT ROWID;
	CREATE TABLE settled (space BLOB NOT NULL PRIMARY KEY, purges INTEGER NOT NULL) WITHOUT ROWID;
	CREATE TABLE whole (tree BLOB NOT NULL PRIMARY KEY) WITHOUT ROWID;
	CREATE TABLE unsettled (
		tree BLOB NOT NULL, path TEXT NOT NULL, entity BLOB NOT NULL, clashes INTEGER NOT NULL,
		settled INTEGER NOT NULL, edited INTEGER NOT NULL, in_tree INTEGER NOT NULL,
		secret INTEGER NOT NULL, emptied INTEGER NOT NULL, heads BLOB NOT NULL,
		before BLOB NOT NULL, others BLOB NOT NULL, sources BLOB NOT NULL, left_content BLOB,
		left_target TEXT, left_executable INTEGER NOT NULL, PRIMARY KEY (tree, path)
	) WITHOUT ROWID;
	CREATE TABLE stages (
		tree BLOB NOT NULL, path TEXT NOT NULL, stage INTEGER NOT NULL, at TEXT NOT NULL,
		content BLOB, target TEXT, executable INTEGER NOT NULL, text BLOB,
		PRIMARY KEY (tree, path, stage)
	) WITHOUT ROWID;
	CREATE TABLE repositories (
		tree BLOB NOT NULL, path TEXT NOT NULL, entity BLOB NOT NULL, record TEXT NOT NULL,
		PRIMARY KEY (tree, path)
	) WITHOUT ROWID;
	CREATE TABLE taken_parts (
		tree BLOB NOT NULL, revision BLOB NOT NULL, PRIMARY KEY (tree, revision)
	) WITHOUT ROWID;
	CREATE TABLE marked (
		tree BLOB NOT NULL, path TEXT NOT NULL, why TEXT NOT NULL, PRIMARY KEY (tree, path)
	) WITHOUT ROWID;
	CREATE TABLE secret_versions (
		tree BLOB NOT NULL, entity BLOB NOT NULL, content BLOB NOT NULL, sealed TEXT NOT NULL,
		PRIMARY KEY (tree, entity, content)
	) WITHOUT ROWID;
	CREATE TABLE purged_secrets (content BLOB NOT NULL PRIMARY KEY) WITHOUT ROWID;
	CREATE TABLE writing (
		tree BLOB NOT NULL, path TEXT NOT NULL, entity BLOB NOT NULL, content BLOB, target TEXT,
		executable INTEGER NOT NULL, PRIMARY KEY (tree, path)
	) WITHOUT ROWID;
";
