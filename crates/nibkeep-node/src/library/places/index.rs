//! Each replica's index of its places ([specification: places]): for each path, the version
//! that this replica wrote or recorded last, and the copy's size and modification time then,
//! which tell what to read, never what to replace; the folders there, and what each place has
//! taken in. It is the replica's own, never synced, in `places.sqlite` in its folder, a
//! database encrypted under a key derived from its storage key. It is derived: a replica that
//! loses it reads every file.
//!
//! [specification: places]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/storage.md#15-places

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use getrandom::SysRng;
use getrandom::rand_core::UnwrapErr;
use nibkeep_base::{EntityId, Hash, SpaceId, StatementId};
use nibkeep_log::ChangeId;
use nibkeep_store::EncryptedDatabase;
use rusqlite::{OptionalExtension, ToSql, Transaction, params};

use super::in_step::PlaceStanding;
use super::live::PlaceMode;
use super::walk::Number;
use crate::NodeError;
use crate::library::noted::Noted;

/// The file of the index, in the replica's folder.
pub(crate) const INDEX: &str = "places.sqlite";

/// The context of the key that the index is encrypted under.
pub(crate) const INDEX_CONTEXT: &str = "nibkeep 2026-12 places";

/// The tables of the index.
const TABLES: &str = "
	CREATE TABLE IF NOT EXISTS entries (
		folder BLOB NOT NULL,
		path TEXT NOT NULL,
		entity BLOB NOT NULL,
		content BLOB,
		target TEXT,
		executable INTEGER NOT NULL,
		size INTEGER NOT NULL,
		modified INTEGER,
		read_at INTEGER NOT NULL,
		number BLOB,
		heads BLOB NOT NULL,
		parts BLOB NOT NULL,
		arrivals BLOB NOT NULL,
		named INTEGER NOT NULL DEFAULT 0,
		PRIMARY KEY (folder, path)
	) WITHOUT ROWID;
	CREATE TABLE IF NOT EXISTS folders (
		folder BLOB NOT NULL,
		path TEXT NOT NULL,
		entities BLOB NOT NULL,
		number BLOB,
		leads_to TEXT,
		named INTEGER NOT NULL DEFAULT 0,
		PRIMARY KEY (folder, path)
	) WITHOUT ROWID;
	CREATE TABLE IF NOT EXISTS places (
		folder BLOB NOT NULL PRIMARY KEY,
		space BLOB NOT NULL,
		place BLOB NOT NULL,
		path TEXT NOT NULL,
		mode TEXT NOT NULL,
		whole INTEGER NOT NULL,
		recording INTEGER NOT NULL
	) WITHOUT ROWID;
	CREATE TABLE IF NOT EXISTS taken (
		folder BLOB NOT NULL,
		change BLOB NOT NULL,
		is_commit INTEGER NOT NULL,
		PRIMARY KEY (folder, change)
	) WITHOUT ROWID;
	CREATE TABLE IF NOT EXISTS purged (
		content BLOB NOT NULL PRIMARY KEY
	) WITHOUT ROWID;
	CREATE TABLE IF NOT EXISTS settled (
		space BLOB NOT NULL PRIMARY KEY,
		purges INTEGER NOT NULL
	) WITHOUT ROWID;
	CREATE TABLE IF NOT EXISTS unsettled (
		folder BLOB NOT NULL,
		path TEXT NOT NULL,
		entity BLOB NOT NULL,
		clashes INTEGER NOT NULL,
		settled INTEGER NOT NULL,
		edited INTEGER NOT NULL,
		in_space INTEGER NOT NULL,
		secret INTEGER NOT NULL,
		emptied INTEGER NOT NULL,
		heads BLOB NOT NULL,
		before BLOB NOT NULL,
		others BLOB NOT NULL,
		sources BLOB NOT NULL,
		left_content BLOB,
		left_target TEXT,
		left_executable INTEGER NOT NULL,
		PRIMARY KEY (folder, path)
	) WITHOUT ROWID;
	CREATE TABLE IF NOT EXISTS stages (
		folder BLOB NOT NULL,
		path TEXT NOT NULL,
		stage INTEGER NOT NULL,
		content BLOB,
		target TEXT,
		executable INTEGER NOT NULL,
		text BLOB,
		PRIMARY KEY (folder, path, stage)
	) WITHOUT ROWID;
	CREATE TABLE IF NOT EXISTS repositories (
		folder BLOB NOT NULL,
		path TEXT NOT NULL,
		entity BLOB NOT NULL,
		record TEXT NOT NULL,
		PRIMARY KEY (folder, path)
	) WITHOUT ROWID;
	CREATE TABLE IF NOT EXISTS marked (
		folder BLOB NOT NULL,
		path TEXT NOT NULL,
		why TEXT NOT NULL,
		PRIMARY KEY (folder, path)
	) WITHOUT ROWID;
	CREATE TABLE IF NOT EXISTS standing (
		folder BLOB NOT NULL PRIMARY KEY,
		failed TEXT,
		goes_on INTEGER NOT NULL,
		waiting INTEGER NOT NULL
	) WITHOUT ROWID;
	CREATE TABLE IF NOT EXISTS waits (
		folder BLOB NOT NULL,
		path TEXT NOT NULL,
		why TEXT NOT NULL,
		PRIMARY KEY (folder, path)
	) WITHOUT ROWID;
	CREATE TABLE IF NOT EXISTS pictures (
		number INTEGER PRIMARY KEY,
		space BLOB NOT NULL,
		content BLOB NOT NULL,
		UNIQUE (space, content)
	);
	CREATE TABLE IF NOT EXISTS secret_versions (
		folder BLOB NOT NULL,
		entity BLOB NOT NULL,
		content BLOB NOT NULL,
		sealed TEXT NOT NULL,
		PRIMARY KEY (folder, entity, content)
	) WITHOUT ROWID;
	CREATE TABLE IF NOT EXISTS purged_secrets (
		content BLOB NOT NULL PRIMARY KEY
	) WITHOUT ROWID;
	CREATE TABLE IF NOT EXISTS writing (
		folder BLOB NOT NULL,
		path TEXT NOT NULL,
		entity BLOB NOT NULL,
		content BLOB,
		target TEXT,
		executable INTEGER NOT NULL,
		PRIMARY KEY (folder, path)
	) WITHOUT ROWID;
	CREATE TABLE IF NOT EXISTS listed (
		space BLOB NOT NULL,
		what TEXT NOT NULL,
		PRIMARY KEY (space, what)
	) WITHOUT ROWID;
	CREATE TABLE IF NOT EXISTS placing (
		folder BLOB NOT NULL PRIMARY KEY,
		space BLOB NOT NULL,
		place BLOB NOT NULL,
		path TEXT NOT NULL,
		mode TEXT NOT NULL
	) WITHOUT ROWID;
	CREATE TABLE IF NOT EXISTS noted (
		file BLOB NOT NULL PRIMARY KEY
	) WITHOUT ROWID;
";

/// What of a space the index lists all of, as this replica noted it, so that no record of the
/// space's adds to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Listed {
	/// Its places on this device.
	Places,
	/// The plain files that this device found.
	Found,
	/// The plain copies that this device wrote.
	Written,
}

impl Listed {
	const fn code(self) -> &'static str {
		match self {
			Self::Places => "places",
			Self::Found => "found",
			Self::Written => "written",
		}
	}
}

/// What clashes in a conflict.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Clashes {
	/// Versions of the content, or of a link's target.
	pub(crate) content: bool,
	/// Files added or moved to one path apart.
	pub(crate) files: bool,
	/// What a revert undoes and what later revisions changed.
	pub(crate) revert: bool,
}

impl Clashes {
	const fn bits(self) -> i64 {
		self.content as i64 | (self.files as i64) << 1 | (self.revert as i64) << 2
	}

	const fn of_bits(bits: i64) -> Self {
		Self {
			content: bits & 1 != 0,
			files: bits & 2 != 0,
			revert: bits & 4 != 0,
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
	/// Its version.
	pub(crate) version: Version,
	/// Its text, where no version of the space holds it, as of edits not committed or of a
	/// merge; of a secret file, sealed under a key derived from the space's secrets.
	pub(crate) text: Option<Vec<u8>>,
}

/// A conflict at a path of a folder's copy, kept until the person settles it, and once settled,
/// until a commit records it if the space's own values clash.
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
	/// Whether values of the folder clash with each other, which a commit settles, rather than
	/// changes not committed with the folder.
	pub(crate) in_space: bool,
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

/// A version of a file or a link of a folder.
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
	/// The hash of its content, if it is a file's.
	pub(crate) const fn content(&self) -> Option<Hash> {
		match self {
			Self::File { content, .. } => Some(*content),
			Self::Link { .. } => None,
		}
	}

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

/// The versions of the secret files of a folder that a replica wrote or committed, by file and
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
	/// The number that the file system knew the copy by, if it gives a lasting one.
	pub(crate) number: Option<Number>,
	/// The statements that the copy builds on, of its content and executable bit, which the
	/// next version replaces, and those of the other files at its path that are one with it.
	/// Empty if they are not known.
	pub(crate) heads: BTreeSet<StatementId>,
	/// The contents that its version merges, if it is the merge of branches, which no blob
	/// holds.
	pub(crate) parts: Vec<Hash>,
	/// In a live place, what arrived over the copy since this device last recorded it.
	pub(crate) arrivals: Arrivals,
}

/// The versions of a copy that what arrived was written over since this device last recorded
/// the copy, which tell an editor that still holds one of them, and saves it
/// ([technical design: live places]).
///
/// [technical design: live places]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#154-live-places
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Arrivals {
	/// Each version by the statements that the copy built on, with when it was written over,
	/// in nanoseconds since 1970, the oldest first.
	pub(crate) replaced: Vec<(i64, BTreeSet<StatementId>)>,
	/// Whether the copy was saved from an older version, as it seemed: its merge with what had
	/// arrived is then no arrival, so that undoing that again counts as meant.
	pub(crate) doubted: bool,
}

impl Arrivals {
	/// The most versions kept for a copy: the newest.
	const MOST: usize = 16;

	/// These, once something was written at `at` over the copy that built on `heads`.
	pub(crate) fn with(&self, at: i64, heads: &BTreeSet<StatementId>) -> Self {
		if self.doubted || heads.is_empty() {
			return Self::default();
		}
		let mut replaced = self.replaced.clone();
		replaced.push((at, heads.clone()));
		let older = replaced.len().saturating_sub(Self::MOST);
		replaced.drain(..older);
		Self {
			replaced,
			doubted: false,
		}
	}

	/// One byte for whether it was doubted, and then for each version when it was written over,
	/// in 8 bytes, how many statements it built on, in 4, both big-endian, and their IDs.
	fn to_bytes(&self) -> Vec<u8> {
		let mut bytes = vec![u8::from(self.doubted)];
		for (at, heads) in &self.replaced {
			bytes.extend(at.to_be_bytes());
			bytes.extend(u32::try_from(heads.len()).unwrap_or(0).to_be_bytes());
			bytes.extend(ids_into(heads));
		}
		bytes
	}

	/// What [`Arrivals::to_bytes`] wrote; what cannot be read of it is left out.
	fn from_bytes(bytes: &[u8]) -> Self {
		let Some((&doubted, mut rest)) = bytes.split_first() else {
			return Self::default();
		};
		let mut replaced = Vec::new();
		while let Some((at, after)) = rest.split_first_chunk::<8>()
			&& let Some((count, after)) = after.split_first_chunk::<4>()
			&& let Some(length) = usize::try_from(u32::from_be_bytes(*count))
				.ok()
				.and_then(|count| count.checked_mul(16))
			&& let Some((heads, after)) = after.split_at_checked(length)
		{
			replaced.push((i64::from_be_bytes(*at), ids_of(heads)));
			rest = after;
		}
		Self {
			replaced,
			doubted: doubted != 0,
		}
	}
}

/// How long before a copy was read a change may leave its time as it was: two seconds,
/// which covers the coarsest file systems, FAT's.
pub(super) const RACY_NANOS: i64 = 2_000_000_000;

impl Entry {
	/// Whether the copy, as the file system says it is now, is as the entry says, without
	/// reading it: of the same size and time, which were not changed shortly before it was
	/// read.
	pub(crate) fn untouched(&self, size: u64, modified: Option<i64>) -> bool {
		is_untouched((self.size, self.modified, self.read_at), (size, modified))
	}
}

/// Whether a file of this size and time is as it was when it was read, without reading it: of
/// the same size and time, which were not changed shortly before it was read.
pub(crate) fn is_untouched(
	(size, modified, read_at): (u64, Option<i64>, i64),
	now: (u64, Option<i64>),
) -> bool {
	now == (size, modified)
		&& modified.is_some_and(|modified| modified.saturating_add(RACY_NANOS) < read_at)
}

/// A folder that a place holds, by its path there: the path that the space had for it when the
/// place last took something in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HeldFolder {
	/// The folders shown as one there, the one where new things go first.
	pub(crate) entities: Vec<EntityId>,
	/// The number that the file system knows it by, if it gives a lasting one.
	pub(crate) number: Option<Number>,
	/// Its own place on this device, if this one holds a link to that in its stead.
	pub(crate) leads_to: Option<PathBuf>,
}

/// What a place has taken in ([specification: places]).
///
/// [specification: places]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/files.md#9-places
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Taken {
	/// These changes and all that they build on: the last ones that its last pull saw.
	pub(crate) up_to: BTreeSet<ChangeId>,
	/// The states of these commits, made in it since.
	pub(crate) commits: BTreeSet<ChangeId>,
}

/// The place of a folder, as this replica recorded it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Kept {
	/// The record of the place.
	pub(crate) place: EntityId,
	/// Where it is on this device.
	pub(crate) directory: PathBuf,
	/// How it keeps in step.
	pub(crate) mode: PlaceMode,
}

/// What a place takes in at once: what it holds from now on.
#[derive(Debug, Default)]
pub(crate) struct Taking<'a> {
	/// The folders that it holds at another path from now on, with all that is in them, before
	/// anything else is taken in.
	pub(crate) renamed: &'a [(String, String)],
	/// Of a place on demand, the paths in `set` whose files carry the names of what they hold
	/// already, so that nothing has to open them for that.
	pub(crate) named: &'a [String],
	/// The paths whose entries go.
	pub(crate) removed: &'a [String],
	/// The entries to set.
	pub(crate) set: &'a [(String, Entry)],
	/// All its folders, in place of those it held.
	pub(crate) folders: Option<&'a BTreeMap<String, HeldFolder>>,
	/// What it has taken in, in place of what it had.
	pub(crate) taken: Option<&'a Taken>,
}

/// Files and folders of a place on demand, by path.
pub(crate) type NotNamed = (BTreeMap<String, Entry>, BTreeMap<String, HeldFolder>);

/// The index of a replica's places, open.
pub(crate) struct Index {
	database: EncryptedDatabase,
}

impl Index {
	/// Opens the index in the replica's folder, under `key`, making it if it is not there.
	pub(crate) fn open(folder: &Path, key: &nibkeep_crypto::Key) -> Result<Self, NodeError> {
		let database = EncryptedDatabase::open(&folder.join(INDEX), key, UnwrapErr(SysRng))?;
		database
			.connection()
			.execute_batch(TABLES)
			.map_err(database_error)?;
		Ok(Self { database })
	}

	/// Whether an error says that the index is damaged, not only that it cannot be used now.
	pub(crate) fn is_damage(error: &NodeError) -> bool {
		matches!(error, NodeError::Store(error) if error.is_database_damage())
	}

	/// Deletes the index in the replica's folder `folder`, a damaged one, as all that it holds
	/// is derived.
	pub(crate) fn delete(folder: &Path) -> std::io::Result<()> {
		// The database last: without it, there is no index.
		for end in ["-wal", "-shm", ""] {
			match std::fs::remove_file(folder.join(format!("{INDEX}{end}"))) {
				Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
				_ => {}
			}
		}
		Ok(())
	}

	/// What the index holds of a folder, by path.
	pub(crate) fn entries(&self, folder: EntityId) -> Result<BTreeMap<String, Entry>, NodeError> {
		self.entries_where((folder, None), "")
	}

	/// What the index holds at a path of a folder.
	pub(crate) fn entry(&self, folder: EntityId, path: &str) -> Result<Option<Entry>, NodeError> {
		let mut entry = self.entries_where((folder, Some(path)), " AND path = ?2")?;
		Ok(entry.remove(path))
	}

	/// Notes the contents of pictures that wait for their thumbnails.
	pub(crate) fn note_pictures(&self, space: SpaceId, contents: &[Hash]) -> Result<(), NodeError> {
		if contents.is_empty() {
			return Ok(());
		}
		let connection = self.database.connection();
		let transaction = (connection.unchecked_transaction()).map_err(database_error)?;
		for content in contents {
			transaction
				.execute(
					"INSERT OR IGNORE INTO pictures (space, content) VALUES (?1, ?2)",
					params![space.as_bytes().as_slice(), content.to_multihash()],
				)
				.map_err(database_error)?;
		}
		transaction.commit().map_err(database_error)
	}

	/// Whether pictures wait for their thumbnails.
	pub(crate) fn pictures_wait(&self) -> Result<bool, NodeError> {
		(self.database.connection())
			.query_row("SELECT EXISTS (SELECT 1 FROM pictures)", [], |row| {
				row.get(0)
			})
			.map_err(database_error)
	}

	/// Takes out at most `most` of the pictures that wait for their thumbnails, those noted
	/// first, by space.
	pub(crate) fn take_pictures(
		&self,
		most: usize,
	) -> Result<BTreeMap<SpaceId, Vec<Hash>>, NodeError> {
		let connection = self.database.connection();
		let transaction = (connection.unchecked_transaction()).map_err(database_error)?;
		let mut taken: BTreeMap<SpaceId, Vec<Hash>> = BTreeMap::new();
		{
			let mut statement = transaction
				.prepare(
					"DELETE FROM pictures WHERE number IN
					 (SELECT number FROM pictures ORDER BY number LIMIT ?1)
					 RETURNING space, content",
				)
				.map_err(database_error)?;
			let most = i64::try_from(most).unwrap_or(i64::MAX);
			let mut rows = statement.query([most]).map_err(database_error)?;
			while let Some(row) = rows.next().map_err(database_error)? {
				let space: [u8; 16] = row.get(0).map_err(database_error)?;
				let content: Vec<u8> = row.get(1).map_err(database_error)?;
				if let Ok(content) = Hash::from_multihash(&content) {
					(taken.entry(SpaceId::from_bytes(space)).or_default()).push(content);
				}
			}
		}
		transaction.commit().map_err(database_error)?;
		Ok(taken)
	}

	/// What the index holds of a folder, by path, where the words of SQL in `also` hold too,
	/// in which `?2` is `path`.
	fn entries_where(
		&self,
		(folder, path): (EntityId, Option<&str>),
		also: &str,
	) -> Result<BTreeMap<String, Entry>, NodeError> {
		let connection = self.database.connection();
		let mut statement = connection
			.prepare(&format!(
				"SELECT path, entity, content, target, executable, size, modified, read_at, number,
				 heads, parts, arrivals FROM entries WHERE folder = ?1{also}",
			))
			.map_err(database_error)?;
		let folder = folder.as_bytes().as_slice();
		let values: &[&dyn ToSql] = match &path {
			Some(path) => &[&folder, path],
			None => &[&folder],
		};
		let rows = statement
			.query_map(values, |row| {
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
					(
						row.get::<_, Vec<u8>>(9)?,
						row.get::<_, Vec<u8>>(10)?,
						row.get::<_, Vec<u8>>(11)?,
					),
				))
			})
			.map_err(database_error)?;
		let mut entries = BTreeMap::new();
		for row in rows {
			let (path, entity, content, target, executable, size, modified, read_at, number, on) =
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
					number: number.as_deref().and_then(Number::from_bytes),
					heads: ids_of(&on.0),
					parts: contents_of(&on.1),
					arrivals: Arrivals::from_bytes(&on.2),
				},
			);
		}
		Ok(entries)
	}

	/// The folders that a place holds, by path.
	pub(crate) fn folders(
		&self,
		folder: EntityId,
	) -> Result<BTreeMap<String, HeldFolder>, NodeError> {
		self.folders_where(folder, "")
	}

	/// The folders that a place holds, by path, where the words of SQL in `also` hold too.
	fn folders_where(
		&self,
		folder: EntityId,
		also: &str,
	) -> Result<BTreeMap<String, HeldFolder>, NodeError> {
		let connection = self.database.connection();
		let mut statement = connection
			.prepare(&format!(
				"SELECT path, entities, number, leads_to FROM folders WHERE folder = ?1{also}"
			))
			.map_err(database_error)?;
		let rows = statement
			.query_map(params![folder.as_bytes().as_slice()], |row| {
				let entities = entities_of(&row.get::<_, Vec<u8>>(1)?);
				let number = row.get::<_, Option<Vec<u8>>>(2)?;
				Ok((
					row.get::<_, String>(0)?,
					HeldFolder {
						entities,
						number: number.as_deref().and_then(Number::from_bytes),
						leads_to: row.get::<_, Option<String>>(3)?.map(PathBuf::from),
					},
				))
			})
			.map_err(database_error)?;
		rows.collect::<Result<_, _>>().map_err(database_error)
	}

	/// The path that a place holds a file, link or folder at, if it holds it.
	pub(crate) fn path_of(
		&self,
		folder: EntityId,
		entity: EntityId,
	) -> Result<Option<String>, NodeError> {
		let path = (self.database.connection())
			.query_row(
				"SELECT path FROM entries WHERE folder = ?1 AND entity = ?2 ORDER BY path LIMIT 1",
				params![folder.as_bytes().as_slice(), entity.as_bytes().as_slice()],
				|row| row.get::<_, String>(0),
			)
			.optional()
			.map_err(database_error)?;
		if path.is_some() {
			return Ok(path);
		}
		let mut folders = self.folders(folder)?.into_iter();
		Ok(folders
			.find(|(_, held)| held.entities.contains(&entity))
			.map(|(path, _)| path))
	}

	/// The files and folders of a place on demand that are not known to carry the names of what
	/// they hold, by path: those taken in since they were named, if ever.
	pub(crate) fn not_named(&self, folder: EntityId) -> Result<NotNamed, NodeError> {
		let also = " AND named = 0";
		Ok((
			self.entries_where((folder, None), also)?,
			self.folders_where(folder, also)?,
		))
	}

	/// Says that the files and the folders at these paths carry the names of what they hold.
	pub(crate) fn named(
		&self,
		folder: EntityId,
		(files, folders): &(Vec<String>, Vec<String>),
	) -> Result<(), NodeError> {
		let transaction = (self.database.connection())
			.unchecked_transaction()
			.map_err(database_error)?;
		for (table, paths) in [("entries", files), ("folders", folders)] {
			named_in(&transaction, folder, table, paths)?;
		}
		transaction.commit().map_err(database_error)
	}

	/// Forgets what arrived over the copies at `paths`, before the person has an older version
	/// written there, which is then no editor's.
	pub(crate) fn forget_arrivals(
		&self,
		folder: EntityId,
		paths: impl IntoIterator<Item = String>,
	) -> Result<(), NodeError> {
		let connection = self.database.connection();
		let none = Arrivals::default().to_bytes();
		for path in paths {
			connection
				.execute(
					"UPDATE entries SET arrivals = ?3 WHERE folder = ?1 AND path = ?2",
					params![folder.as_bytes().as_slice(), path, none],
				)
				.map_err(database_error)?;
		}
		Ok(())
	}

	/// Forgets the numbers that the file system knows the files and folders of a place by.
	pub(crate) fn forget_numbers(&self, folder: EntityId) -> Result<(), NodeError> {
		let connection = self.database.connection();
		for table in ["entries", "folders"] {
			connection
				.execute(
					&format!("UPDATE {table} SET number = NULL WHERE folder = ?1"),
					params![folder.as_bytes().as_slice()],
				)
				.map_err(database_error)?;
		}
		Ok(())
	}

	/// Holds the folders of a place at the second path of each of `renamed`, with all that is
	/// in them, which it held at the first: once they were renamed on the disk or recorded.
	pub(crate) fn rename_folders(
		&self,
		folder: EntityId,
		renamed: &[(String, String)],
	) -> Result<(), NodeError> {
		let transaction = self
			.database
			.connection()
			.unchecked_transaction()
			.map_err(database_error)?;
		renamed_in(&transaction, folder, renamed)?;
		transaction.commit().map_err(database_error)
	}

	/// What a place has taken in: nothing, if its index was lost, until its next pull.
	pub(crate) fn taken(&self, folder: EntityId) -> Result<Taken, NodeError> {
		let connection = self.database.connection();
		let mut statement = connection
			.prepare("SELECT change, is_commit FROM taken WHERE folder = ?1")
			.map_err(database_error)?;
		let rows = statement
			.query_map(params![folder.as_bytes().as_slice()], |row| {
				Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, bool>(1)?))
			})
			.map_err(database_error)?;
		let mut taken = Taken::default();
		for row in rows {
			let (change, is_commit) = row.map_err(database_error)?;
			let Ok(change) = Hash::from_multihash(&change).map(ChangeId::from_hash) else {
				continue;
			};
			if is_commit {
				taken.commits.insert(change);
			} else {
				taken.up_to.insert(change);
			}
		}
		Ok(taken)
	}

	/// Says that a commit of a place is about to be saved: until the place takes it in, a
	/// crash may have left it in the log alone.
	pub(crate) fn about_to_record(&self, folder: EntityId) -> Result<(), NodeError> {
		self.database
			.connection()
			.execute(
				"UPDATE places SET recording = 1 WHERE folder = ?1",
				params![folder.as_bytes().as_slice()],
			)
			.map(drop)
			.map_err(database_error)
	}

	/// Whether a commit of a place may have been saved that the place has not taken in, as
	/// after a crash.
	pub(crate) fn was_recording(&self, folder: EntityId) -> Result<bool, NodeError> {
		self.database
			.connection()
			.query_row(
				"SELECT EXISTS (SELECT 1 FROM places WHERE folder = ?1 AND recording = 1)",
				params![folder.as_bytes().as_slice()],
				|row| row.get(0),
			)
			.map_err(database_error)
	}

	/// How the last pass of a live place left it, if it had one.
	pub(crate) fn standing(&self, folder: EntityId) -> Result<Option<PlaceStanding>, NodeError> {
		let connection = self.database.connection();
		let mut standing = connection
			.query_row(
				"SELECT failed, goes_on, waiting FROM standing WHERE folder = ?1",
				params![folder.as_bytes().as_slice()],
				|row| {
					Ok(PlaceStanding {
						failed: row.get(0)?,
						goes_on: row.get(1)?,
						waiting: usize::try_from(row.get::<_, i64>(2)?).unwrap_or(0),
						waits: Vec::new(),
					})
				},
			)
			.optional()
			.map_err(database_error)?;
		if let Some(standing) = &mut standing {
			standing.waits = self.reasons("waits", folder)?.into_iter().collect();
		}
		Ok(standing)
	}

	/// Keeps how a pass of a live place left it, or forgets how it stands. What stays the same
	/// is not written again, as most passes change nothing.
	pub(crate) fn set_standing(
		&self,
		folder: EntityId,
		standing: Option<&PlaceStanding>,
	) -> Result<(), NodeError> {
		if self.standing(folder)?.as_ref() == standing {
			return Ok(());
		}
		let of = folder.as_bytes().as_slice();
		let transaction = (self.database.connection())
			.unchecked_transaction()
			.map_err(database_error)?;
		for table in ["standing", "waits"] {
			transaction
				.execute(
					&format!("DELETE FROM {table} WHERE folder = ?1"),
					params![of],
				)
				.map_err(database_error)?;
		}
		if let Some(standing) = standing {
			let waiting = i64::try_from(standing.waiting).unwrap_or(i64::MAX);
			transaction
				.execute(
					"INSERT INTO standing (folder, failed, goes_on, waiting)
					 VALUES (?1, ?2, ?3, ?4)",
					params![of, standing.failed, standing.goes_on, waiting],
				)
				.map_err(database_error)?;
			let mut insert = transaction
				.prepare("INSERT INTO waits (folder, path, why) VALUES (?1, ?2, ?3)")
				.map_err(database_error)?;
			for (path, why) in &standing.waits {
				insert
					.execute(params![of, path, why])
					.map_err(database_error)?;
			}
		}
		transaction.commit().map_err(database_error)
	}

	/// The paths that a table lists for a folder's copy, each with why.
	fn reasons(
		&self,
		table: &str,
		folder: EntityId,
	) -> Result<BTreeMap<String, String>, NodeError> {
		let connection = self.database.connection();
		let mut statement = connection
			.prepare(&format!("SELECT path, why FROM {table} WHERE folder = ?1"))
			.map_err(database_error)?;
		let rows = statement
			.query_map(params![folder.as_bytes().as_slice()], |row| {
				Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
			})
			.map_err(database_error)?;
		rows.collect::<Result<_, _>>().map_err(database_error)
	}

	/// The paths in a place that NibKeep wrote for other reasons, such as the version from
	/// before a reverted revision, which commits leave out, each with why.
	pub(crate) fn marked(&self, folder: EntityId) -> Result<BTreeMap<String, String>, NodeError> {
		self.reasons("marked", folder)
	}

	/// Forgets marked paths, whose copies are gone.
	pub(crate) fn unmark(&self, folder: EntityId, paths: &[String]) -> Result<(), NodeError> {
		let connection = self.database.connection();
		for path in paths {
			connection
				.execute(
					"DELETE FROM marked WHERE folder = ?1 AND path = ?2",
					params![folder.as_bytes().as_slice(), path],
				)
				.map_err(database_error)?;
		}
		Ok(())
	}

	/// Keeps a conflict at a path of a folder's copy, in place of any there, with its stages.
	pub(crate) fn keep_conflict(
		&self,
		folder: EntityId,
		path: &str,
		conflict: &Unsettled,
	) -> Result<(), NodeError> {
		let folder = folder.as_bytes().as_slice();
		let transaction = self
			.database
			.connection()
			.unchecked_transaction()
			.map_err(database_error)?;
		let (content, target, executable) = version_into(conflict.left.as_ref());
		transaction
			.execute(
				"INSERT OR REPLACE INTO unsettled (folder, path, entity, clashes, settled, edited,
				 in_space, secret, emptied, heads, before, others, sources, left_content,
				 left_target, left_executable)
				 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
				params![
					folder,
					path,
					conflict.entity.as_bytes().as_slice(),
					conflict.clashes.bits(),
					conflict.settled,
					conflict.edited,
					conflict.in_space,
					conflict.secret,
					conflict.emptied,
					ids_into(&conflict.heads),
					ids_into(&conflict.before),
					entities_into(&conflict.others),
					contents_into(&conflict.sources),
					content,
					target,
					executable,
				],
			)
			.map_err(database_error)?;
		transaction
			.execute(
				"DELETE FROM stages WHERE folder = ?1 AND path = ?2",
				params![folder, path],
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
					"INSERT INTO stages (folder, path, stage, content, target, executable, text)
					 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
					params![
						folder, path, number, content, target, executable, stage.text
					],
				)
				.map_err(database_error)?;
		}
		transaction.commit().map_err(database_error)
	}

	/// Forgets the conflicts at these paths of a folder's copy.
	pub(crate) fn forget_conflicts(
		&self,
		folder: EntityId,
		paths: &[String],
	) -> Result<(), NodeError> {
		let connection = self.database.connection();
		for path in paths {
			for table in ["unsettled", "stages"] {
				connection
					.execute(
						&format!("DELETE FROM {table} WHERE folder = ?1 AND path = ?2"),
						params![folder.as_bytes().as_slice(), path],
					)
					.map_err(database_error)?;
			}
		}
		Ok(())
	}

	/// The conflicts of a folder's copy, by path, with their stages.
	pub(crate) fn conflicts(
		&self,
		folder: EntityId,
	) -> Result<BTreeMap<String, Unsettled>, NodeError> {
		let connection = self.database.connection();
		let mut statement = connection
			.prepare(
				"SELECT path, entity, clashes, settled, edited, in_space, secret, emptied, heads,
				 before, others, sources, left_content, left_target, left_executable
				 FROM unsettled WHERE folder = ?1",
			)
			.map_err(database_error)?;
		let rows = statement
			.query_map(params![folder.as_bytes().as_slice()], |row| {
				let entity = entity_of(&row.get::<_, Vec<u8>>(1)?);
				let clashes = Clashes::of_bits(row.get(2)?);
				let (settled, edited, in_space) = (row.get(3)?, row.get(4)?, row.get(5)?);
				let (secret, emptied) = (row.get(6)?, row.get(7)?);
				let heads = ids_of(&row.get::<_, Vec<u8>>(8)?);
				let before = ids_of(&row.get::<_, Vec<u8>>(9)?);
				let others = entities_of(&row.get::<_, Vec<u8>>(10)?);
				let sources = contents_of(&row.get::<_, Vec<u8>>(11)?);
				let left = version_from(row.get(12)?, row.get(13)?, row.get(14)?);
				let conflict = entity.map(|entity| Unsettled {
					entity,
					clashes,
					settled,
					edited,
					in_space,
					secret,
					emptied,
					heads,
					before,
					others,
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
				"SELECT path, stage, content, target, executable, text FROM stages
				 WHERE folder = ?1",
			)
			.map_err(database_error)?;
		let rows = statement
			.query_map(params![folder.as_bytes().as_slice()], |row| {
				let version = version_from(row.get(2)?, row.get(3)?, row.get(4)?);
				let text: Option<Vec<u8>> = row.get(5)?;
				let stage = version.map(|version| Stage { version, text });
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

	/// Notes the versions of secret files that an update of a folder is about to write, by
	/// path, in place of those noted before: with the secrets locked, a copy that holds one
	/// after a crash is told from an edit by this alone ([technical design: places by commits]).
	///
	/// [technical design: places by commits]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#155-places-by-commits
	pub(crate) fn about_to_write(
		&self,
		folder: EntityId,
		versions: &[(String, EntityId, Version)],
	) -> Result<(), NodeError> {
		let folder = folder.as_bytes().as_slice();
		let transaction = self
			.database
			.connection()
			.unchecked_transaction()
			.map_err(database_error)?;
		transaction
			.execute("DELETE FROM writing WHERE folder = ?1", params![folder])
			.map_err(database_error)?;
		{
			let mut noting = transaction
				.prepare(
					"INSERT OR REPLACE INTO writing (folder, path, entity, content, target, executable)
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
						folder,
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

	/// Forgets the versions that an update of a folder noted it was about to write.
	pub(crate) fn forget_writing(&self, folder: EntityId) -> Result<(), NodeError> {
		self.database
			.connection()
			.execute(
				"DELETE FROM writing WHERE folder = ?1",
				params![folder.as_bytes().as_slice()],
			)
			.map(drop)
			.map_err(database_error)
	}

	/// The versions that an update of a folder noted it was about to write, by path, if it was
	/// cut short before it forgot them.
	pub(crate) fn writing(
		&self,
		folder: EntityId,
	) -> Result<Vec<(String, EntityId, Version)>, NodeError> {
		let connection = self.database.connection();
		let mut statement = connection
			.prepare(
				"SELECT path, entity, content, target, executable FROM writing WHERE folder = ?1",
			)
			.map_err(database_error)?;
		let rows = statement
			.query_map(params![folder.as_bytes().as_slice()], |row| {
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
		folder: EntityId,
		path: &str,
		(entity, record): (EntityId, &str),
	) -> Result<(), NodeError> {
		self.database
			.connection()
			.execute(
				"INSERT OR REPLACE INTO repositories (folder, path, entity, record)
				 VALUES (?1, ?2, ?3, ?4)",
				params![
					folder.as_bytes().as_slice(),
					path,
					entity.as_bytes().as_slice(),
					record
				],
			)
			.map(drop)
			.map_err(database_error)
	}

	/// Forgets the folder that a place held at a path, with nothing in it.
	pub(crate) fn forget_folder(&self, folder: EntityId, path: &str) -> Result<(), NodeError> {
		self.database
			.connection()
			.execute(
				"DELETE FROM folders WHERE folder = ?1 AND path = ?2",
				params![folder.as_bytes().as_slice(), path],
			)
			.map(drop)
			.map_err(database_error)
	}

	/// Forgets the Git repositories that this copy held at these paths.
	pub(crate) fn forget_repositories(
		&self,
		folder: EntityId,
		paths: &[String],
	) -> Result<(), NodeError> {
		let connection = self.database.connection();
		for path in paths {
			connection
				.execute(
					"DELETE FROM repositories WHERE folder = ?1 AND path = ?2",
					params![folder.as_bytes().as_slice(), path],
				)
				.map_err(database_error)?;
		}
		Ok(())
	}

	/// The Git repositories that this copy holds, by path, each with what Git said of it
	/// when this copy last recorded or cloned it.
	pub(crate) fn repositories(
		&self,
		folder: EntityId,
	) -> Result<BTreeMap<String, (EntityId, String)>, NodeError> {
		let connection = self.database.connection();
		let mut statement = connection
			.prepare("SELECT path, entity, record FROM repositories WHERE folder = ?1")
			.map_err(database_error)?;
		let rows = statement
			.query_map(params![folder.as_bytes().as_slice()], |row| {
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

	/// Whether the index holds the whole copy of a folder, so that a path it lacks was never
	/// written or committed here: not after the index was lost, until a status or a commit
	/// finds every copy that the space holds to be a version it knows.
	pub(crate) fn knows(&self, folder: EntityId) -> Result<bool, NodeError> {
		self.database
			.connection()
			.query_row(
				"SELECT EXISTS (SELECT 1 FROM places WHERE folder = ?1 AND whole = 1)",
				params![folder.as_bytes().as_slice()],
				|row| row.get(0),
			)
			.map_err(database_error)
	}

	/// Records that the index holds the whole copy of a folder.
	pub(crate) fn know(&self, folder: EntityId) -> Result<(), NodeError> {
		self.database
			.connection()
			.execute(
				"UPDATE places SET whole = 1 WHERE folder = ?1",
				params![folder.as_bytes().as_slice()],
			)
			.map(drop)
			.map_err(database_error)
	}

	/// The places that this replica recorded of a space's folders, by the folder that each
	/// keeps: which folders of this device are its places, which no other replica can say for
	/// it.
	pub(crate) fn places(&self, space: SpaceId) -> Result<BTreeMap<EntityId, Kept>, NodeError> {
		self.places_in("places", space)
	}

	/// The places of a space that this replica was about to record ([`Index::about_to_place`])
	/// and did not take in, as one that a program is recording now, or was when it stopped.
	pub(crate) fn placing(&self, space: SpaceId) -> Result<BTreeMap<EntityId, Kept>, NodeError> {
		self.places_in("placing", space)
	}

	/// The places of a space in one of the tables that hold them.
	fn places_in(
		&self,
		table: &str,
		space: SpaceId,
	) -> Result<BTreeMap<EntityId, Kept>, NodeError> {
		let connection = self.database.connection();
		let mut statement = connection
			.prepare(&format!(
				"SELECT folder, place, path, mode FROM {table} WHERE space = ?1"
			))
			.map_err(database_error)?;
		let rows = statement
			.query_map([space.as_bytes().as_slice()], |row| {
				Ok((
					row.get::<_, Vec<u8>>(0)?,
					row.get::<_, Vec<u8>>(1)?,
					row.get::<_, String>(2)?,
					row.get::<_, String>(3)?,
				))
			})
			.map_err(database_error)?;
		let mut places = BTreeMap::new();
		for row in rows {
			let (folder, place, path, mode) = row.map_err(database_error)?;
			if let (Some(folder), Some(place)) = (entity_of(&folder), entity_of(&place)) {
				let kept = Kept {
					place,
					directory: PathBuf::from(path),
					mode: PlaceMode::of_code(&mode),
				};
				places.insert(folder, kept);
			}
		}
		Ok(places)
	}

	/// Whether the index lists all of a space's `what`.
	pub(crate) fn lists(&self, space: SpaceId, what: Listed) -> Result<bool, NodeError> {
		self.database
			.connection()
			.prepare_cached("SELECT 1 FROM listed WHERE space = ?1 AND what = ?2")
			.and_then(|mut statement| {
				statement.exists(params![space.as_bytes().as_slice(), what.code()])
			})
			.map_err(database_error)
	}

	/// Lists the places of a space, `found` besides those that the index has, and that these are
	/// all: from then on, a record of the space's makes no place here.
	pub(crate) fn list_places(
		&self,
		space: SpaceId,
		found: &[(EntityId, Kept)],
	) -> Result<(), NodeError> {
		let transaction = (self.database.connection())
			.unchecked_transaction()
			.map_err(database_error)?;
		for (folder, kept) in found {
			transaction
				.execute(
					"INSERT OR IGNORE INTO places (folder, space, place, path, mode, whole, recording)
					 VALUES (?1, ?2, ?3, ?4, ?5, 0, 0)",
					params![
						folder.as_bytes().as_slice(),
						space.as_bytes().as_slice(),
						kept.place.as_bytes().as_slice(),
						kept.directory.to_string_lossy(),
						kept.mode.code()
					],
				)
				.map_err(database_error)?;
			placed_in(&transaction, *folder)?;
		}
		listed_in(&transaction, space, Listed::Places)?;
		transaction.commit().map_err(database_error)
	}

	/// Notes a place of a folder that is about to be recorded, which the index takes in once it
	/// is ([`Index::keep_place`]): should a crash come between, the note tells that the record
	/// is this replica's own.
	pub(crate) fn about_to_place(
		&self,
		space: SpaceId,
		folder: EntityId,
		kept: &Kept,
	) -> Result<(), NodeError> {
		self.database
			.connection()
			.execute(
				"INSERT OR REPLACE INTO placing (folder, space, place, path, mode)
				 VALUES (?1, ?2, ?3, ?4, ?5)",
				params![
					folder.as_bytes().as_slice(),
					space.as_bytes().as_slice(),
					kept.place.as_bytes().as_slice(),
					kept.directory.to_string_lossy(),
					kept.mode.code()
				],
			)
			.map(drop)
			.map_err(database_error)
	}

	/// Whether this replica noted a plain file.
	pub(crate) fn is_noted(&self, file: Noted) -> Result<bool, NodeError> {
		self.database
			.connection()
			.prepare_cached("SELECT 1 FROM noted WHERE file = ?1")
			.and_then(|mut statement| statement.exists([file.as_slice()]))
			.map_err(database_error)
	}

	/// Notes plain files that this replica found or wrote.
	pub(crate) fn note(&self, files: &[Noted]) -> Result<(), NodeError> {
		let transaction = (self.database.connection())
			.unchecked_transaction()
			.map_err(database_error)?;
		noted_in(&transaction, files)?;
		transaction.commit().map_err(database_error)
	}

	/// Notes the plain files that this replica found in a space, or wrote, as `what` says, and
	/// that these are all of them: from then on, a record of the space's adds none.
	pub(crate) fn list_plain_files(
		&self,
		(space, what): (SpaceId, Listed),
		files: &[Noted],
	) -> Result<(), NodeError> {
		let transaction = (self.database.connection())
			.unchecked_transaction()
			.map_err(database_error)?;
		noted_in(&transaction, files)?;
		listed_in(&transaction, space, what)?;
		transaction.commit().map_err(database_error)
	}

	/// Forgets all that a place of a folder held which this replica keeps no more, before the
	/// folder gets another.
	pub(crate) fn forget_place(&self, folder: EntityId) -> Result<(), NodeError> {
		let tables = [
			"entries",
			"folders",
			"places",
			"taken",
			"unsettled",
			"stages",
			"repositories",
			"marked",
			"standing",
			"waits",
			"secret_versions",
			"writing",
		];
		self.clear(folder, &tables)
	}

	/// Forgets the copies that a place held, which are all gone: they are written again as if
	/// they never had been there.
	pub(crate) fn forget_copies(&self, folder: EntityId) -> Result<(), NodeError> {
		self.clear(folder, &["entries", "folders", "repositories"])
	}

	/// Takes all that these tables say of a folder out of them, at once.
	fn clear(&self, folder: EntityId, tables: &[&str]) -> Result<(), NodeError> {
		let transaction = (self.database.connection())
			.unchecked_transaction()
			.map_err(database_error)?;
		for table in tables {
			transaction
				.execute(
					&format!("DELETE FROM {table} WHERE folder = ?1"),
					params![folder.as_bytes().as_slice()],
				)
				.map_err(database_error)?;
		}
		transaction.commit().map_err(database_error)
	}

	/// Records that this replica keeps `folder` of a space in the place `kept`, and how.
	pub(crate) fn keep_place(
		&self,
		space: SpaceId,
		folder: EntityId,
		kept: &Kept,
	) -> Result<(), NodeError> {
		let transaction = (self.database.connection())
			.unchecked_transaction()
			.map_err(database_error)?;
		transaction
			.execute(
				"INSERT INTO places (folder, space, place, path, mode, whole, recording)
				 VALUES (?1, ?2, ?3, ?4, ?5, 0, 0)
				 ON CONFLICT (folder) DO UPDATE
				 SET space = ?2, place = ?3, path = ?4, mode = ?5",
				params![
					folder.as_bytes().as_slice(),
					space.as_bytes().as_slice(),
					kept.place.as_bytes().as_slice(),
					kept.directory.to_string_lossy(),
					kept.mode.code()
				],
			)
			.map_err(database_error)?;
		placed_in(&transaction, folder)?;
		transaction.commit().map_err(database_error)
	}

	/// Marks a path that NibKeep wrote into a place for another reason, such as the
	/// version from before a reverted revision, which commits leave out.
	pub(crate) fn mark(&self, folder: EntityId, path: &str, why: &str) -> Result<(), NodeError> {
		self.database
			.connection()
			.execute(
				"INSERT OR REPLACE INTO marked (folder, path, why) VALUES (?1, ?2, ?3)",
				params![folder.as_bytes().as_slice(), path, why],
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
	/// folder that this replica wrote or committed, read while its secrets were unlocked, so
	/// that a purge of that content, which names sealed hashes, is known while they are
	/// locked too. Hashes recorded before stay.
	pub(crate) fn note_secret(
		&self,
		folder: EntityId,
		(entity, content): (EntityId, Hash),
		sealed: &BTreeSet<Hash>,
	) -> Result<(), NodeError> {
		let connection = self.database.connection();
		let key = params![
			folder.as_bytes().as_slice(),
			entity.as_bytes().as_slice(),
			content.to_multihash()
		];
		let known: Option<String> = connection
			.query_row(
				"SELECT sealed FROM secret_versions WHERE folder = ?1 AND entity = ?2 AND content = ?3",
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
				"INSERT OR REPLACE INTO secret_versions (folder, entity, content, sealed)
				 VALUES (?1, ?2, ?3, ?4)",
				params![
					folder.as_bytes().as_slice(),
					entity.as_bytes().as_slice(),
					content.to_multihash(),
					joined
				],
			)
			.map(drop)
			.map_err(database_error)
	}

	/// The versions of the secret files of a folder that this replica wrote or committed, by
	/// file and content, each with the sealed hashes of its secret blob keys.
	pub(crate) fn secret_versions(&self, folder: EntityId) -> Result<SecretVersions, NodeError> {
		let connection = self.database.connection();
		let mut statement = connection
			.prepare("SELECT entity, content, sealed FROM secret_versions WHERE folder = ?1")
			.map_err(database_error)?;
		let rows = statement
			.query_map(params![folder.as_bytes().as_slice()], |row| {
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

	/// How many purged blobs a space had when its folders' copies were last settled, if they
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

	/// Records how many purged blobs a space had when its folders' copies were settled.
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

	/// Changes what the index holds of a folder, at once: removes the entries of `removed`,
	/// then sets those of `set`.
	pub(crate) fn change(
		&self,
		folder: EntityId,
		removed: &[String],
		set: &[(String, Entry)],
	) -> Result<(), NodeError> {
		self.take(
			folder,
			&Taking {
				removed,
				set,
				..Taking::default()
			},
		)
	}

	/// Takes in the folders of a place that were renamed.
	pub(crate) fn take_renamed(
		&self,
		folder: EntityId,
		renamed: &[(String, String)],
	) -> Result<(), NodeError> {
		self.take(
			folder,
			&Taking {
				renamed,
				..Taking::default()
			},
		)
	}

	/// Takes in what a place holds from now on, at once.
	pub(crate) fn take(&self, folder: EntityId, taking: &Taking<'_>) -> Result<(), NodeError> {
		if taking.renamed.is_empty()
			&& taking.removed.is_empty()
			&& taking.set.is_empty()
			&& taking.folders.is_none()
			&& taking.taken.is_none()
		{
			return Ok(());
		}
		let transaction = self
			.database
			.connection()
			.unchecked_transaction()
			.map_err(database_error)?;
		renamed_in(&transaction, folder, taking.renamed)?;
		change_in(&transaction, folder, taking.removed, taking.set)?;
		named_in(&transaction, folder, "entries", taking.named)?;
		if let Some(folders) = taking.folders {
			folders_in(&transaction, folder, folders)?;
		}
		if let Some(taken) = taking.taken {
			taken_in(&transaction, folder, taken)?;
		}
		transaction.commit().map_err(database_error)
	}
}

/// Renames folders of a place in a transaction, as [`Index::rename_folders`] does: all at once,
/// so that two may take each other's paths.
fn renamed_in(
	transaction: &Transaction<'_>,
	folder: EntityId,
	renamed: &[(String, String)],
) -> Result<(), NodeError> {
	if renamed.is_empty() {
		return Ok(());
	}
	let rename = |from: &str, to: &str| -> Result<(), NodeError> {
		for table in [
			"entries",
			"folders",
			"unsettled",
			"stages",
			"repositories",
			"marked",
			"writing",
		] {
			transaction
				.execute(
					&format!(
						"UPDATE OR REPLACE {table} SET path = ?3 || substr(path, length(?2) + 1)
						 WHERE folder = ?1
						 AND (path = ?2 OR substr(path, 1, length(?2) + 1) = ?2 || '/')"
					),
					params![folder.as_bytes().as_slice(), from, to],
				)
				.map_err(database_error)?;
		}
		Ok(())
	};
	// First each aside, those inside others before them, to a path that no file can have.
	let aside = |number: usize| format!("/{number}");
	let mut order: Vec<usize> = (0..renamed.len()).collect();
	order.sort_by_key(|&number| std::cmp::Reverse(renamed[number].0.len()));
	for &number in &order {
		rename(&renamed[number].0, &aside(number))?;
	}
	for (number, (_, to)) in renamed.iter().enumerate() {
		rename(&aside(number), to)?;
	}
	Ok(())
}

/// What a row of `folders` says of the folder at its path: its entities, its number, and where
/// a link in its stead leads.
type FolderRow = (Vec<u8>, Option<Vec<u8>>, Option<String>);

/// Sets the folders of a place in a transaction, writing only those that differ.
fn folders_in(
	transaction: &Transaction<'_>,
	folder: EntityId,
	folders: &BTreeMap<String, HeldFolder>,
) -> Result<(), NodeError> {
	let folder = folder.as_bytes().as_slice();
	let mut known: BTreeMap<String, FolderRow> = {
		let mut reading = transaction
			.prepare("SELECT path, entities, number, leads_to FROM folders WHERE folder = ?1")
			.map_err(database_error)?;
		let rows = reading
			.query_map(params![folder], |row| {
				Ok((row.get(0)?, (row.get(1)?, row.get(2)?, row.get(3)?)))
			})
			.map_err(database_error)?;
		rows.collect::<Result<_, _>>().map_err(database_error)?
	};
	let mut setting = transaction
		.prepare(
			"INSERT OR REPLACE INTO folders (folder, path, entities, number, leads_to)
			 VALUES (?1, ?2, ?3, ?4, ?5)",
		)
		.map_err(database_error)?;
	for (path, held) in folders {
		let row = (
			entities_into(&held.entities),
			held.number.map(Number::to_bytes),
			(held.leads_to.as_ref()).map(|to| to.to_string_lossy().into_owned()),
		);
		if known.remove(path).as_ref() != Some(&row) {
			setting
				.execute(params![folder, path, row.0, row.1, row.2])
				.map_err(database_error)?;
		}
	}
	for path in known.keys() {
		transaction
			.execute(
				"DELETE FROM folders WHERE folder = ?1 AND path = ?2",
				params![folder, path],
			)
			.map_err(database_error)?;
	}
	Ok(())
}

/// Sets what a place has taken in, in a transaction: a commit of it that was about to be saved
/// is among this, or was not saved.
fn taken_in(
	transaction: &Transaction<'_>,
	folder: EntityId,
	taken: &Taken,
) -> Result<(), NodeError> {
	let folder = folder.as_bytes().as_slice();
	transaction
		.execute("DELETE FROM taken WHERE folder = ?1", params![folder])
		.map_err(database_error)?;
	let changes = (taken.up_to.iter().map(|change| (change, false)))
		.chain(taken.commits.iter().map(|change| (change, true)));
	for (change, is_commit) in changes {
		transaction
			.execute(
				"INSERT OR REPLACE INTO taken (folder, change, is_commit) VALUES (?1, ?2, ?3)",
				params![folder, change.hash().to_multihash(), is_commit],
			)
			.map_err(database_error)?;
	}
	transaction
		.execute(
			"UPDATE places SET recording = 0 WHERE folder = ?1",
			params![folder],
		)
		.map(drop)
		.map_err(database_error)
}

/// Says in a transaction that what `table` has at these paths carries the names of what it
/// holds.
fn named_in(
	transaction: &Transaction<'_>,
	folder: EntityId,
	table: &str,
	paths: &[String],
) -> Result<(), NodeError> {
	let mut naming = transaction
		.prepare(&format!(
			"UPDATE {table} SET named = 1 WHERE folder = ?1 AND path = ?2"
		))
		.map_err(database_error)?;
	for path in paths {
		naming
			.execute(params![folder.as_bytes().as_slice(), path])
			.map_err(database_error)?;
	}
	Ok(())
}

/// Changes the entries of a folder in a transaction, as [`Index::change`] does.
fn change_in(
	transaction: &Transaction<'_>,
	folder: EntityId,
	removed: &[String],
	set: &[(String, Entry)],
) -> Result<(), NodeError> {
	let folder = folder.as_bytes().as_slice();
	{
		let mut removing = transaction
			.prepare("DELETE FROM entries WHERE folder = ?1 AND path = ?2")
			.map_err(database_error)?;
		for path in removed {
			removing
				.execute(params![folder, path])
				.map_err(database_error)?;
		}
	}
	let mut setting = transaction
		.prepare(
			"INSERT OR REPLACE INTO entries
			 (folder, path, entity, content, target, executable, size, modified, read_at, number,
			 heads, parts, arrivals)
			 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
		)
		.map_err(database_error)?;
	for (path, entry) in set {
		let (content, target, executable) = version_into(Some(&entry.version));
		setting
			.execute(params![
				folder,
				path,
				entry.entity.as_bytes().as_slice(),
				content,
				target,
				executable,
				i64::try_from(entry.size).unwrap_or(i64::MAX),
				entry.modified,
				entry.read_at,
				entry.number.map(Number::to_bytes),
				ids_into(&entry.heads),
				contents_into(&entry.parts),
				entry.arrivals.to_bytes(),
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

/// Entities' IDs one after another.
fn entities_into(entities: &[EntityId]) -> Vec<u8> {
	entities
		.iter()
		.flat_map(|entity| *entity.as_bytes())
		.collect()
}

/// The entities' IDs written one after another.
fn entities_of(bytes: &[u8]) -> Vec<EntityId> {
	bytes
		.as_chunks::<16>()
		.0
		.iter()
		.map(|entity| EntityId::from_bytes(*entity))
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

/// Forgets that a place of a folder was about to be recorded, as the index has it now.
fn placed_in(transaction: &Transaction<'_>, folder: EntityId) -> Result<(), NodeError> {
	transaction
		.execute(
			"DELETE FROM placing WHERE folder = ?1",
			params![folder.as_bytes().as_slice()],
		)
		.map(drop)
		.map_err(database_error)
}

/// Writes that the index lists all of a space's `what`.
fn listed_in(transaction: &Transaction<'_>, space: SpaceId, what: Listed) -> Result<(), NodeError> {
	transaction
		.execute(
			"INSERT OR IGNORE INTO listed (space, what) VALUES (?1, ?2)",
			params![space.as_bytes().as_slice(), what.code()],
		)
		.map(drop)
		.map_err(database_error)
}

/// Writes plain files that this replica noted.
fn noted_in(transaction: &Transaction<'_>, files: &[Noted]) -> Result<(), NodeError> {
	let mut statement = transaction
		.prepare_cached("INSERT OR IGNORE INTO noted (file) VALUES (?1)")
		.map_err(database_error)?;
	for file in files {
		statement
			.execute([file.as_slice()])
			.map_err(database_error)?;
	}
	Ok(())
}
