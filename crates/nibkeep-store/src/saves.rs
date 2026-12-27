//! What programs saved in the folders of a replica's places, kept on this device alone: every
//! save at once, whether a version of the space records it or not
//! ([technical design: kept saves]).
//!
//! The saves are rows of one encrypted database, with their contents: whole and compressed, or
//! put together from others by a recipe, or many in a pack, as a space keeps versions. Only a
//! large content is a sealed file beside it. Nothing here needs what a space holds, and nothing
//! there needs this, so neither a purge nor a pack of a space takes a save along unasked.
//!
//! Whoever writes holds the lock of the replica's places.
//!
//! [technical design: kept saves]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#1510-kept-saves

mod contents;

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::io::{Read, Seek};
use std::num::ParseIntError;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use getrandom::SysRng;
use getrandom::rand_core::UnwrapErr;
use nibkeep_base::{EntityId, Hash, SpaceId};
use nibkeep_crypto::rand_core::CryptoRng;
use nibkeep_crypto::{Key, KeyId};
use rusqlite::{ErrorCode, Row, params};

pub use self::contents::SavedContent;
use self::contents::{Contents, FORM_PACKED};
use crate::blobs::ignore_missing;
use crate::{EncryptedDatabase, StoreError};

/// The database of the saves, in the replica's folder.
const DATABASE: &str = "saves.sqlite";

/// The folder of the large contents, in the replica's folder.
const FILES: &str = "saves";

/// The version of the database's tables, its `user_version`.
const VERSION: i64 = 1;

/// How long a content hash is as a multihash.
const MULTIHASH: usize = 34;

/// The folders that damaged saves are moved to, or with a number after it.
const ASIDE: &str = "saves.damaged";

/// The least that a save takes besides its content, by which many of nothing are counted.
const SAVE_TAKES: u64 = 200;

const TABLES: &str = "
	CREATE TABLE IF NOT EXISTS saves (
		id INTEGER PRIMARY KEY AUTOINCREMENT,
		space BLOB NOT NULL,
		folder BLOB NOT NULL,
		path TEXT NOT NULL,
		entity BLOB,
		kept_at INTEGER NOT NULL,
		kind INTEGER NOT NULL,
		content INTEGER,
		target TEXT,
		executable INTEGER NOT NULL,
		size INTEGER NOT NULL,
		modified INTEGER,
		read_at INTEGER NOT NULL,
		builds_on BLOB NOT NULL,
		became BLOB,
		past INTEGER NOT NULL,
		to_pack INTEGER NOT NULL
	);
	CREATE INDEX IF NOT EXISTS saves_at ON saves (folder, path, id);
	CREATE INDEX IF NOT EXISTS saves_by_entity ON saves (entity, id);
	CREATE INDEX IF NOT EXISTS saves_of ON saves (content);
	CREATE INDEX IF NOT EXISTS saves_past ON saves (past, id);
	CREATE INDEX IF NOT EXISTS saves_open_at ON saves (folder, path, id) WHERE past = 0;
	CREATE INDEX IF NOT EXISTS saves_open_of ON saves (folder, entity) WHERE past = 0;
	CREATE INDEX IF NOT EXISTS saves_to_pack ON saves (folder, path, id, content)
		WHERE to_pack = 1;
";

/// What keeps `saves` in step with the contents: which ones a save lets go of, what all take, and
/// `to_pack`, 1 for a save of a file whose content is in no pack yet.
fn triggers() -> String {
	format!(
		"CREATE TRIGGER IF NOT EXISTS save_came AFTER INSERT ON saves BEGIN
			UPDATE taken SET bytes = bytes + {SAVE_TAKES};
		END;
		CREATE TRIGGER IF NOT EXISTS save_went AFTER DELETE ON saves BEGIN
			INSERT OR IGNORE INTO loose (content)
				SELECT OLD.content WHERE OLD.content IS NOT NULL;
			UPDATE taken SET bytes = bytes - {SAVE_TAKES};
		END;
		CREATE TRIGGER IF NOT EXISTS save_let_go AFTER UPDATE OF content ON saves BEGIN
			INSERT OR IGNORE INTO loose (content)
				SELECT OLD.content WHERE OLD.content IS NOT NULL;
		END;
		CREATE TRIGGER IF NOT EXISTS content_packed AFTER UPDATE OF form ON contents BEGIN
			UPDATE saves SET to_pack = 0
				WHERE content = NEW.id AND NEW.form = {FORM_PACKED};
		END;"
	)
}

/// Which save it is, on this device: a number that no other save gets, however many went.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SaveId(i64);

impl SaveId {
	/// The save with a number, as another device tells of it.
	#[must_use]
	pub fn from_number(number: u64) -> Self {
		Self(i64::try_from(number).unwrap_or(i64::MAX))
	}

	/// Its number.
	#[must_use]
	pub const fn number(self) -> u64 {
		self.0.unsigned_abs()
	}
}

impl fmt::Display for SaveId {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		self.0.fmt(formatter)
	}
}

impl FromStr for SaveId {
	type Err = ParseIntError;

	fn from_str(text: &str) -> Result<Self, ParseIntError> {
		text.parse().map(Self)
	}
}

/// How the file system showed a file when a save of it was read, by which it is told from the
/// next one without reading it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Looks {
	/// Its size.
	pub size: u64,
	/// When it was last modified, in nanoseconds since 1970, if the system says.
	pub modified: Option<i64>,
	/// When it was read, in nanoseconds since 1970, by the system's clock.
	pub read_at: i64,
}

/// A save to keep: where it was made, and how the file looked.
#[derive(Clone, Copy, Debug)]
pub struct ToKeep<'a> {
	/// The space of its place.
	pub space: SpaceId,
	/// The place's folder.
	pub folder: EntityId,
	/// Its path in the place.
	pub path: &'a str,
	/// The file that the space has for it, if it has one.
	pub entity: Option<EntityId>,
	/// Whether it is executable.
	pub executable: bool,
	/// How the file system showed it.
	pub looks: Looks,
	/// The contents of the versions that it was edited from: none of a new file, and several
	/// where they were merged into the copy.
	pub from: &'a [Hash],
	/// When it was found, in milliseconds since 1970.
	pub kept_at: u64,
}

/// What was saved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Saved {
	/// A file's content.
	File {
		/// Its hash.
		content: Hash,
		/// How long it is.
		length: u64,
	},
	/// A link's target.
	Link {
		/// What it points to.
		target: String,
	},
	/// A secret file's content, as whoever kept it sealed it.
	Secret {
		/// The hash of what was sealed.
		sealed: Hash,
	},
}

/// A save that is kept.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Save {
	/// Which one it is.
	pub id: SaveId,
	/// The key of the replica that keeps it, if it is another of the user's than this one,
	/// which told of it.
	pub device: Option<KeyId>,
	/// The space of its place.
	pub space: SpaceId,
	/// The place's folder.
	pub folder: EntityId,
	/// Its path in the place when it was saved.
	pub path: String,
	/// The file that the space has for it, once it has one.
	pub entity: Option<EntityId>,
	/// When it was found, in milliseconds since 1970.
	pub kept_at: u64,
	/// What was saved.
	pub saved: Saved,
	/// Whether it was executable.
	pub executable: bool,
	/// How the file system showed it when it was last read as it is here.
	pub looks: Looks,
	/// The contents of the versions that it was edited from.
	pub from: Vec<Hash>,
	/// The content of the version of the file recorded after it, if one was.
	pub became: Option<Hash>,
	/// Whether a commit, or a version of a live place, came after it.
	pub is_past: bool,
}

/// When the old saves of a file are put together into a pack ([`Keeping::pack`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PackWhen {
	/// Once they take many times as much as the last one, but no more than `most` bytes.
	OnceDue {
		/// How much is read and compressed anew at most.
		most: u64,
	},
	/// Now.
	Now,
}

/// What came of keeping a save.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kept {
	/// It is a new one.
	New(SaveId),
	/// The last one of the file holds the same.
	Same(SaveId),
	/// It takes more than the room that it was given.
	NoRoom,
}

/// The saves of a replica, open.
#[derive(Debug)]
pub struct Saves {
	database: EncryptedDatabase,
	files: PathBuf,
	/// How many steps the statements took ([`Saves::steps`]).
	steps: Cell<u64>,
}

impl Saves {
	/// Opens the saves in the replica's folder, under `key`, making their database if it is not
	/// there.
	///
	/// # Errors
	///
	/// Returns [`StoreError::Newer`] if a later version of NibKeep wrote them, and as
	/// [`EncryptedDatabase::open`].
	pub fn open(replica: &Path, key: &Key) -> Result<Self, StoreError> {
		let database = EncryptedDatabase::open(&replica.join(DATABASE), key, UnwrapErr(SysRng))?;
		let connection = database.connection();
		let version: i64 = connection
			.query_row("PRAGMA user_version", [], |row| row.get(0))
			.map_err(StoreError::Database)?;
		if version > VERSION {
			return Err(StoreError::Newer);
		}
		// What goes is overwritten, as it may be what a purge takes.
		connection
			.pragma_update(None, "secure_delete", true)
			.map_err(StoreError::Database)?;
		if version < VERSION {
			connection
				.execute_batch(&format!(
					"BEGIN IMMEDIATE; {TABLES} {} {} PRAGMA user_version = {VERSION}; COMMIT;",
					contents::TABLES,
					triggers()
				))
				.map_err(StoreError::Database)?;
		}
		Ok(Self {
			database,
			files: replica.join(FILES),
			steps: Cell::new(0),
		})
	}

	/// How many steps of SQLite's virtual machine the statements took since this was opened,
	/// but for changes to the tables. They follow what is read and nothing else, so a test can
	/// tell by them, on any computer, whether something reads more as saves add up.
	#[must_use]
	pub const fn steps(&self) -> u64 {
		self.steps.get()
	}

	/// Whether a replica has kept any save, whose folder is given.
	#[must_use]
	pub fn are_in(replica: &Path) -> bool {
		fs::symlink_metadata(replica.join(DATABASE)).is_ok()
	}

	/// Whether an error says that the saves are damaged.
	#[must_use]
	pub fn is_damage(error: &StoreError) -> bool {
		match error {
			StoreError::Damaged(_) => true,
			StoreError::Database(error) => matches!(
				error.sqlite_error_code(),
				Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
			),
			_ => false,
		}
	}

	/// Moves damaged saves aside, in the replica's folder, so that new ones can be kept.
	///
	/// # Errors
	///
	/// Returns an error if they cannot be moved, as while another program has them open.
	pub fn set_aside(replica: &Path) -> Result<(), StoreError> {
		let aside = (1..=u16::MAX)
			.map(|number| match number {
				1 => replica.join(ASIDE),
				_ => replica.join(format!("{ASIDE}-{number}")),
			})
			.find(|aside| fs::symlink_metadata(aside).is_err())
			.ok_or(StoreError::Broken)?;
		fs::create_dir(&aside)?;
		// The database last: without it, nothing was kept.
		for name in [FILES, "saves.sqlite-wal", "saves.sqlite-shm", DATABASE] {
			ignore_missing(fs::rename(replica.join(name), aside.join(name)))?;
		}
		Ok(())
	}

	/// Deletes the saves that were moved aside, as a purge may be of something in them, and
	/// nothing tells.
	///
	/// # Errors
	///
	/// Returns an error if they cannot be deleted.
	pub fn delete_set_aside(replica: &Path) -> Result<(), StoreError> {
		for entry in fs::read_dir(replica)? {
			let entry = entry?;
			if (entry.file_name().to_str()).is_some_and(|name| name.starts_with(ASIDE)) {
				ignore_missing(fs::remove_dir_all(entry.path()))?;
			}
		}
		Ok(())
	}

	fn contents(&self) -> Contents<'_> {
		Contents::new(self.database.connection(), &self.files, &self.steps)
	}

	/// Changes the saves by `change`, all of it or nothing.
	///
	/// # Errors
	///
	/// Returns the error of `change`, and an error if the database fails.
	pub fn change<T>(
		&mut self,
		change: impl FnOnce(&mut Keeping<'_>) -> Result<T, StoreError>,
	) -> Result<T, StoreError> {
		let transaction =
			(self.database.connection_mut().transaction()).map_err(StoreError::Database)?;
		let mut keeping = Keeping {
			contents: Contents::new(&transaction, &self.files, &self.steps),
			purged: false,
		};
		let changed = change(&mut keeping).and_then(|changed| {
			keeping.contents.tidy()?;
			Ok(changed)
		});
		let purged = keeping.purged;
		let (written, gone) = keeping.contents.into_files();
		let is_written = !written.is_empty();
		let saved = changed.and_then(|changed| {
			transaction.commit().map_err(StoreError::Database)?;
			Ok(changed)
		});
		// Of a failure, the files written go; of a change, those that nothing names any more.
		// What stays all the same goes after the next change that writes one.
		let go = if saved.is_ok() { gone } else { written };
		for name in go {
			let _ = fs::remove_file(self.files.join(name));
		}
		if is_written && saved.is_ok() {
			let _ = self.sweep();
		}
		if purged && saved.is_ok() {
			(self.database.connection())
				.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
				.map_err(StoreError::Database)?;
		}
		saved
	}

	/// Deletes the files that no content names, as a crash leaves them.
	fn sweep(&self) -> Result<(), StoreError> {
		let entries = match fs::read_dir(&self.files) {
			Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
			entries => entries?,
		};
		let named = self.contents().file_names()?;
		for entry in entries {
			let entry = entry?;
			if !entry
				.file_name()
				.to_str()
				.is_some_and(|name| named.contains(name))
			{
				ignore_missing(fs::remove_file(entry.path()))?;
			}
		}
		Ok(())
	}

	/// A save, if it is kept.
	///
	/// # Errors
	///
	/// Returns an error if the database fails.
	pub fn get(&self, id: SaveId) -> Result<Option<Save>, StoreError> {
		one(&self.contents(), "WHERE saves.id = ?1", params![id.0])
	}

	/// All that is kept of a place, the newest first.
	///
	/// # Errors
	///
	/// Returns an error if the database fails.
	pub fn of_folder(&self, folder: EntityId) -> Result<Vec<Save>, StoreError> {
		many(
			&self.contents(),
			"WHERE folder = ?1 ORDER BY saves.id DESC",
			params![folder.as_bytes()],
		)
	}

	/// All that is kept of a space's places, the newest first.
	///
	/// # Errors
	///
	/// Returns an error if the database fails.
	pub fn of_space(&self, space: SpaceId) -> Result<Vec<Save>, StoreError> {
		many(
			&self.contents(),
			"WHERE space = ?1 ORDER BY saves.id DESC",
			params![space.as_bytes()],
		)
	}

	/// The saves of one file of a place, the newest first: those at its path, and those of its
	/// entity wherever it was in the place.
	///
	/// # Errors
	///
	/// Returns an error if the database fails.
	pub fn of_file(
		&self,
		folder: EntityId,
		path: &str,
		entity: Option<EntityId>,
	) -> Result<Vec<Save>, StoreError> {
		// The sign has the entity looked up, and not all of the place's.
		many(
			&self.contents(),
			"WHERE saves.id IN (
				SELECT id FROM saves WHERE folder = ?1 AND path = ?2
				UNION SELECT id FROM saves WHERE entity = ?3 AND +folder = ?1
			) ORDER BY saves.id DESC",
			params![
				folder.as_bytes(),
				path,
				entity.map(|entity| *entity.as_bytes())
			],
		)
	}

	/// The last save of each path of a place that no commit came after.
	///
	/// # Errors
	///
	/// Returns an error if the database fails.
	pub fn last_open(&self, folder: EntityId) -> Result<BTreeMap<String, Save>, StoreError> {
		let saves = many(
			&self.contents(),
			"WHERE saves.id IN (
				SELECT MAX(id) FROM saves WHERE folder = ?1 AND past = 0 GROUP BY path
			) AND NOT EXISTS (
				SELECT 1 FROM saves AS later WHERE later.folder = saves.folder
					AND later.path = saves.path AND later.id > saves.id
			)",
			params![folder.as_bytes()],
		)?;
		Ok((saves.into_iter())
			.map(|save| (save.path.clone(), save))
			.collect())
	}

	/// A reader of a content, or of a sealed one, that a save holds; `None` if none does. It
	/// checks the content as it reaches its end.
	///
	/// # Errors
	///
	/// Returns an error if the database fails, or the content cannot be read.
	pub fn open_content(&self, content: &Hash) -> Result<Option<SavedContent>, StoreError> {
		self.contents().open(content)
	}

	/// The file that holds a content of the saves as a sealed blob, for good, with the key that
	/// opens it, if one does.
	///
	/// # Errors
	///
	/// Returns an error if the database fails.
	pub fn sealed_file(&self, content: &Hash) -> Result<Option<(PathBuf, Key)>, StoreError> {
		self.contents().sealed_file(content)
	}

	/// How many saves are kept.
	///
	/// # Errors
	///
	/// Returns an error if the database fails.
	pub fn count(&self) -> Result<usize, StoreError> {
		let count = self.contents().number("SELECT COUNT(*) FROM saves", [])?;
		Ok(usize::try_from(count).unwrap_or(usize::MAX))
	}

	/// About how many bytes of the disk the saves take.
	///
	/// # Errors
	///
	/// Returns an error if the database fails.
	pub fn taken(&self) -> Result<u64, StoreError> {
		self.contents().taken()
	}

	/// Reads every content, and returns the saves whose content does not come back.
	///
	/// # Errors
	///
	/// Returns an error if the database fails.
	pub fn check(&self) -> Result<Vec<Save>, StoreError> {
		let damaged = self.contents().damaged()?;
		let saves = many(&self.contents(), "ORDER BY saves.id", params![])?;
		Ok((saves.into_iter())
			.filter(|save| match &save.saved {
				Saved::File { content, .. } | Saved::Secret { sealed: content } => {
					damaged.contains(content)
				}
				Saved::Link { .. } => false,
			})
			.collect())
	}

	/// Whether anything that is kept holds these bytes, also what no save names any more and
	/// others are read from: for trying what a purge leaves.
	///
	/// # Errors
	///
	/// Returns an error if the database fails, or a content cannot be read.
	pub fn mentions(&self, bytes: &[u8]) -> Result<bool, StoreError> {
		self.contents().mention(bytes)
	}
}

/// Changes to the saves, saved together ([`Saves::change`]).
pub struct Keeping<'a> {
	contents: Contents<'a>,
	/// Whether it purged something, of which nothing may be left in the write-ahead log.
	purged: bool,
}

impl fmt::Debug for Keeping<'_> {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter.debug_struct("Keeping").finish_non_exhaustive()
	}
}

impl Keeping<'_> {
	/// Keeps a save of a file, whose content `content` reads, unless it takes more than `most`
	/// bytes. What the save before it holds too is not kept twice. If the last save of the path
	/// holds the same, only how the file looks now is noted. If it fails, the other saves kept
	/// by the same change stay.
	///
	/// # Errors
	///
	/// Returns an error if the content cannot be read, or changed while it was, and if the
	/// database or the disk fails.
	pub fn keep(
		&mut self,
		save: &ToKeep<'_>,
		content: &mut (impl Read + Seek),
		most: u64,
		rng: &mut impl CryptoRng,
	) -> Result<Kept, StoreError> {
		let last = self.last_of(save)?;
		let before = last.as_ref().and_then(|(_, content)| *content);
		let kept = (self.contents).apart(|contents| contents.keep(content, before, most, rng))?;
		let Some(content) = kept else {
			return Ok(Kept::NoRoom);
		};
		if let Some((last, Some(held))) = last
			&& held == content
			&& last.path == save.path
			&& !last.is_past
			&& last.executable == save.executable
		{
			self.note_looks(last.id, save.looks)?;
			return Ok(Kept::Same(last.id));
		}
		self.insert(save, (KIND_FILE, Some(content), None))
			.map(Kept::New)
	}

	/// Keeps a save of a link.
	///
	/// # Errors
	///
	/// Returns an error if the database fails.
	pub fn keep_link(&mut self, save: &ToKeep<'_>, target: &str) -> Result<Kept, StoreError> {
		if let Some((last, _)) = self.last_of(save)?
			&& last.path == save.path
			&& !last.is_past
			&& matches!(&last.saved, Saved::Link { target: held } if held == target)
		{
			self.note_looks(last.id, save.looks)?;
			return Ok(Kept::Same(last.id));
		}
		self.insert(save, (KIND_LINK, None, Some(target)))
			.map(Kept::New)
	}

	/// Keeps a save of a secret file, whose content the caller sealed, unless it takes more
	/// than `most` bytes. It is told from the last one by how the file looks alone, as nothing
	/// here says what is in it.
	///
	/// # Errors
	///
	/// Returns an error if the database or the disk fails.
	pub fn keep_sealed(
		&mut self,
		save: &ToKeep<'_>,
		sealed: &[u8],
		most: u64,
	) -> Result<Kept, StoreError> {
		if sealed.len() as u64 > most {
			return Ok(Kept::NoRoom);
		}
		let content = self.contents.keep_sealed(sealed)?;
		self.insert(save, (KIND_SECRET, Some(content), None))
			.map(Kept::New)
	}

	/// Notes how a file looks whose last save holds what it holds now.
	///
	/// # Errors
	///
	/// Returns an error if the database fails.
	pub fn note_looks(&mut self, id: SaveId, looks: Looks) -> Result<(), StoreError> {
		self.contents.execute(
			"UPDATE saves SET size = ?2, modified = ?3, read_at = ?4 WHERE id = ?1",
			params![id.0, as_kept(looks.size), looks.modified, looks.read_at],
		)?;
		Ok(())
	}

	/// Notes that what is at a path of a place was recorded, as a version of `entity` that
	/// holds `content`, if it became one: the saves of that file until then are past, and those
	/// that hold the same go, as the version does.
	///
	/// # Errors
	///
	/// Returns an error if the database fails.
	pub fn became(
		&mut self,
		folder: EntityId,
		path: &str,
		entity: Option<EntityId>,
		content: Option<&Hash>,
	) -> Result<(), StoreError> {
		let entity = entity.map(|entity| *entity.as_bytes());
		let open = self.contents.ids(
			"SELECT id FROM saves WHERE folder = ?1 AND path = ?2 AND past = 0
				UNION SELECT id FROM saves WHERE folder = ?1 AND entity = ?3 AND past = 0",
			params![folder.as_bytes(), path, entity],
		)?;
		let held = (content.map(|content| self.contents.id_of(content)))
			.transpose()?
			.flatten();
		let content = content.map(Hash::to_multihash);
		for id in open {
			let gone = self.contents.execute(
				"DELETE FROM saves WHERE id = ?1 AND kind = ?2 AND content = ?3",
				params![id, KIND_FILE, held],
			)?;
			if gone == 0 {
				self.contents.execute(
					"UPDATE saves SET past = 1, became = ?2, entity = COALESCE(entity, ?3)
						WHERE id = ?1",
					params![id, content, entity],
				)?;
			}
		}
		Ok(())
	}

	/// Notes that everything in a place was recorded but what is at `except`: every other save
	/// until then is past.
	///
	/// # Errors
	///
	/// Returns an error if the database fails.
	pub fn all_past(
		&mut self,
		folder: EntityId,
		except: &BTreeSet<&str>,
	) -> Result<(), StoreError> {
		let open: Vec<(i64, String)> = self.contents.rows(
			"SELECT id, path FROM saves WHERE folder = ?1 AND past = 0",
			[folder.as_bytes()],
			|row| Ok((row.get(0)?, row.get(1)?)),
		)?;
		for (id, path) in open {
			if !except.contains(path.as_str()) {
				(self.contents).execute("UPDATE saves SET past = 1 WHERE id = ?1", [id])?;
			}
		}
		Ok(())
	}

	/// Deletes the saves of a space, as the replica drops it.
	///
	/// # Errors
	///
	/// Returns an error if the database fails.
	pub fn forget_space(&mut self, space: SpaceId) -> Result<(), StoreError> {
		self.purged = true;
		self.contents.execute(
			"DELETE FROM saves WHERE space = ?1",
			params![space.as_bytes()],
		)?;
		Ok(())
	}

	/// Deletes saves that a purge takes, so that nothing of them is left that only they held:
	/// the other saves of the same files are first kept anew without them. Of those, damaged ones
	/// that do not come back go too, as nothing could be kept of them.
	///
	/// # Errors
	///
	/// Returns an error if a save that stays cannot be read now, or the database or the disk
	/// fails.
	pub fn purge(&mut self, saves: &[SaveId], rng: &mut impl CryptoRng) -> Result<(), StoreError> {
		self.purged = true;
		let mut held = BTreeSet::new();
		for id in saves {
			let content: Vec<Option<i64>> = self.contents.rows(
				"DELETE FROM saves WHERE id = ?1 RETURNING content",
				[id.0],
				|row| row.get(0),
			)?;
			held.extend(content.into_iter().flatten());
		}
		self.contents.without(&held, rng)
	}

	/// Puts the old contents of the saves of the file at `path` together into a pack, `when` that
	/// is due and where it saves half; returns whether it did. If it fails, they stay as they
	/// are.
	///
	/// # Errors
	///
	/// Returns an error if a content cannot be read, or the database or the disk fails.
	pub fn pack(
		&mut self,
		(folder, path): (EntityId, &str),
		when: PackWhen,
		rng: &mut impl CryptoRng,
	) -> Result<bool, StoreError> {
		(self.contents).pack_file((folder.as_bytes(), path), when, rng)
	}

	/// Deletes saves until the rest take at most `most` bytes: the oldest that a commit came
	/// after, then the oldest of the others. The last save of a file stays that no commit came
	/// after, whatever it takes.
	///
	/// # Errors
	///
	/// Returns an error if the database or the disk fails.
	pub fn make_room(&mut self, most: u64, rng: &mut impl CryptoRng) -> Result<(), StoreError> {
		const PAST: &str = "this.past = 1";
		const OPEN: &str = "this.past = 0 AND EXISTS (SELECT 1 FROM saves AS later
			WHERE later.folder = this.folder AND later.path = this.path AND later.id > this.id)";
		for which in [PAST, OPEN] {
			loop {
				let taken = self.contents.taken()?;
				if taken <= most {
					return Ok(());
				}
				// The first, and those after it that all go too, by what they take themselves:
				// others may be read from that, so it is counted anew after each time.
				let sql = format!(
					"DELETE FROM saves WHERE id IN (
						SELECT id FROM (
							SELECT this.id, SUM(COALESCE(takes, 0) + {SAVE_TAKES})
								OVER (ORDER BY this.id) - COALESCE(takes, 0) AS before
							FROM saves AS this LEFT JOIN contents ON contents.id = this.content
							WHERE {which} ORDER BY this.id LIMIT 1000
						) WHERE before < ?1
					)"
				);
				if (self.contents).execute(&sql, params![as_kept(taken - most)])? == 0 {
					break;
				}
				let packs = self.contents.tidy()?;
				self.contents.shrink(&packs, rng)?;
			}
		}
		Ok(())
	}

	/// The last save at the path of `save`, or else of its file wherever that was, with its
	/// content.
	fn last_of(&self, save: &ToKeep<'_>) -> Result<Option<(Save, Option<Hash>)>, StoreError> {
		let mut last = one(
			&self.contents,
			"WHERE folder = ?1 AND path = ?2 ORDER BY saves.id DESC LIMIT 1",
			params![save.folder.as_bytes(), save.path],
		)?;
		if last.is_none()
			&& let Some(entity) = save.entity
		{
			last = one(
				&self.contents,
				"WHERE entity = ?1 ORDER BY saves.id DESC LIMIT 1",
				params![entity.as_bytes()],
			)?;
		}
		Ok(last.map(|last| {
			let content = match &last.saved {
				Saved::File { content, .. } => Some(*content),
				_ => None,
			};
			(last, content)
		}))
	}

	fn insert(
		&mut self,
		save: &ToKeep<'_>,
		(kind, content, target): (i64, Option<Hash>, Option<&str>),
	) -> Result<SaveId, StoreError> {
		let content = match content {
			Some(content) => self.contents.id_of(&content)?,
			None => None,
		};
		self.contents.execute(
			"INSERT INTO saves (space, folder, path, entity, kept_at, kind, content, target,
				executable, size, modified, read_at, builds_on, past, to_pack)
				VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, 0, ?6 = ?14
					AND EXISTS (SELECT 1 FROM contents WHERE id = ?7 AND form <> ?15))",
			params![
				save.space.as_bytes(),
				save.folder.as_bytes(),
				save.path,
				save.entity.map(|entity| *entity.as_bytes()),
				as_kept(save.kept_at),
				kind,
				content,
				target,
				save.executable,
				as_kept(save.looks.size),
				save.looks.modified,
				save.looks.read_at,
				(save.from.iter())
					.flat_map(Hash::to_multihash)
					.collect::<Vec<u8>>(),
				KIND_FILE,
				FORM_PACKED,
			],
		)?;
		Ok(SaveId(self.contents.last_row()))
	}
}

const KIND_FILE: i64 = 0;
const KIND_LINK: i64 = 1;
const KIND_SECRET: i64 = 2;

/// A number as the database keeps it.
fn as_kept(number: u64) -> i64 {
	i64::try_from(number).unwrap_or(i64::MAX)
}

const SELECT: &str = "SELECT saves.id, space, folder, path, entity, kept_at, kind, target,
	executable, size, modified, read_at, builds_on, became, past, contents.hash, contents.length
	FROM saves LEFT JOIN contents ON contents.id = saves.content ";

fn many(
	contents: &Contents<'_>,
	which: &str,
	values: impl rusqlite::Params,
) -> Result<Vec<Save>, StoreError> {
	let read = |row: &Row<'_>| Ok(save_of(row));
	(contents
		.rows(&format!("{SELECT}{which}"), values, read)?
		.into_iter())
	.collect()
}

fn one(
	contents: &Contents<'_>,
	which: &str,
	values: impl rusqlite::Params,
) -> Result<Option<Save>, StoreError> {
	Ok(many(contents, which, values)?.into_iter().next())
}

fn save_of(row: &Row<'_>) -> Result<Save, StoreError> {
	let read = || -> rusqlite::Result<Option<Save>> {
		let content: Option<Vec<u8>> = row.get(15)?;
		let content = content.and_then(|hash| Hash::from_multihash(&hash).ok());
		let length: Option<i64> = row.get(16)?;
		let saved = match (
			row.get(6)?,
			content,
			length,
			row.get::<_, Option<String>>(7)?,
		) {
			(KIND_FILE, Some(content), Some(length), _) => Saved::File {
				content,
				length: length.unsigned_abs(),
			},
			(KIND_LINK, _, _, Some(target)) => Saved::Link { target },
			(KIND_SECRET, Some(sealed), _, _) => Saved::Secret { sealed },
			_ => return Ok(None),
		};
		let hash = |column: usize| -> rusqlite::Result<Option<Hash>> {
			let hash: Option<Vec<u8>> = row.get(column)?;
			Ok(hash.and_then(|hash| Hash::from_multihash(&hash).ok()))
		};
		Ok(Some(Save {
			id: SaveId(row.get(0)?),
			device: None,
			space: SpaceId::from_bytes(row.get(1)?),
			folder: EntityId::from_bytes(row.get(2)?),
			path: row.get(3)?,
			entity: row.get::<_, Option<[u8; 16]>>(4)?.map(EntityId::from_bytes),
			kept_at: row.get::<_, i64>(5)?.unsigned_abs(),
			saved,
			executable: row.get(8)?,
			looks: Looks {
				size: row.get::<_, i64>(9)?.unsigned_abs(),
				modified: row.get(10)?,
				read_at: row.get(11)?,
			},
			from: (row.get::<_, Vec<u8>>(12)?)
				.chunks(MULTIHASH)
				.filter_map(|hash| Hash::from_multihash(hash).ok())
				.collect(),
			became: hash(13)?,
			is_past: row.get(14)?,
		}))
	};
	read()
		.map_err(StoreError::Database)?
		.ok_or_else(|| StoreError::Damaged("a kept save says nothing of what was saved".to_owned()))
}
