//! The contents of kept saves: how each is stored, and read back.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, BufWriter, Cursor, Read, Seek, SeekFrom, Write as _};
use std::path::{Path, PathBuf};

use nibkeep_base::{Hash, cbor};
use nibkeep_crypto::rand_core::CryptoRng;
use nibkeep_crypto::{BlobBlocks, BlobReader, Key, compress, decompress, seal_compressed_blob};
use nibkeep_versions::{
	Added, Base, Compared, MAX_RECIPE_LEN, Pack, Packing, Recipe, RecipeReader, compare,
};
use rusqlite::{Connection, Row, Statement, StatementStatus, params};

use super::{PackWhen, as_kept};
use crate::StoreError;
use crate::blobs::sync_directory;

/// `contents` has each content once, but while a purge has the ones that it leaves kept anew,
/// when those from before are `old`. `made_of` says what each is read from: a recipe from the
/// contents that it names, and one in a pack from that. `tried` says how much the old contents
/// of a file took when a pack of them saved too little.
///
/// `loose` has the contents of which something let go within a change, or that are new in it: only
/// those are looked at for what nothing names, not all that are kept. `taken` counts what all
/// contents and saves take, for the same reason.
pub(super) const TABLES: &str = "
	CREATE TABLE IF NOT EXISTS contents (
		id INTEGER PRIMARY KEY,
		hash BLOB NOT NULL,
		old INTEGER NOT NULL DEFAULT 0,
		length INTEGER NOT NULL,
		takes INTEGER NOT NULL,
		form INTEGER NOT NULL,
		bytes BLOB,
		key BLOB,
		file TEXT,
		UNIQUE (hash, old)
	);
	CREATE TABLE IF NOT EXISTS made_of (
		content INTEGER NOT NULL,
		source INTEGER NOT NULL,
		PRIMARY KEY (content, source)
	) WITHOUT ROWID;
	CREATE INDEX IF NOT EXISTS made_of_source ON made_of (source);
	CREATE TABLE IF NOT EXISTS tried (
		folder BLOB NOT NULL,
		path TEXT NOT NULL,
		takes INTEGER NOT NULL,
		PRIMARY KEY (folder, path)
	) WITHOUT ROWID;
	CREATE INDEX IF NOT EXISTS contents_in_files ON contents (file) WHERE file IS NOT NULL;
	CREATE TABLE IF NOT EXISTS loose (content INTEGER PRIMARY KEY);
	CREATE TABLE IF NOT EXISTS taken (one INTEGER PRIMARY KEY, bytes INTEGER NOT NULL);
	INSERT OR IGNORE INTO taken (one, bytes) VALUES (1, 0);
	CREATE TRIGGER IF NOT EXISTS content_came AFTER INSERT ON contents BEGIN
		INSERT OR IGNORE INTO loose (content) VALUES (NEW.id);
		UPDATE taken SET bytes = bytes + NEW.takes;
	END;
	CREATE TRIGGER IF NOT EXISTS content_changed AFTER UPDATE OF takes ON contents BEGIN
		UPDATE taken SET bytes = bytes + NEW.takes - OLD.takes;
	END;
	CREATE TRIGGER IF NOT EXISTS content_went AFTER DELETE ON contents BEGIN
		UPDATE taken SET bytes = bytes - OLD.takes;
	END;
	CREATE TRIGGER IF NOT EXISTS source_let_go AFTER DELETE ON made_of BEGIN
		INSERT OR IGNORE INTO loose (content) VALUES (OLD.source);
	END;
";

/// A content whole, in its row.
const FORM_ROW: i64 = 0;
/// A content whole, in a sealed file.
const FORM_FILE: i64 = 1;
/// A recipe over other contents.
const FORM_RECIPE: i64 = 2;
/// One of those in a pack.
pub(super) const FORM_PACKED: i64 = 3;

/// The longest content that is a row of the database, rather than a file of its own.
const LARGEST_ROW: u64 = 1 << 20;

/// The most new text that a recipe holds itself.
const MOST_INLINE: u64 = 64 << 10;

/// The most contents that a recipe is made from.
const MOST_BASES: usize = 8;

/// Of a content longer than this, a recipe is given up once half of it turns out to be new.
const LARGE: u64 = 16 << 20;

/// About how many bytes a row takes besides its content.
const ROW_TAKES: u64 = 80;

/// A pack of a file's old contents is due once they take this many times as much as its last
/// one, or fewer times where that is longer than [`PACKED_SOONER`], and at least
/// [`LEAST_PACKED`] bytes.
const TIMES: u64 = 16;
const TIMES_SOONER: u64 = 4;
const PACKED_SOONER: u64 = 10 << 20;
const LEAST_PACKED: u64 = 64 << 10;

/// Where contents are, open for reading, and for one change.
pub(super) struct Contents<'a> {
	connection: &'a Connection,
	files: &'a Path,
	/// The files that this change made.
	written: Vec<String>,
	/// The files that nothing names once this change is saved.
	gone: Vec<String>,
	/// How many steps the statements took ([`Saves::steps`](super::Saves::steps)).
	steps: &'a Cell<u64>,
}

/// A content as it is stored.
struct Stored {
	id: i64,
	hash: Hash,
	length: u64,
	takes: u64,
	form: i64,
	bytes: Option<Vec<u8>>,
	key: Option<[u8; 32]>,
	file: Option<String>,
}

/// A content to store.
struct New {
	hash: Hash,
	length: u64,
	takes: u64,
	form: i64,
	bytes: Option<Vec<u8>>,
	key: Option<Key>,
	file: Option<String>,
}

/// What came of telling a content by others.
enum ByRecipe {
	/// It is kept.
	Kept(Hash),
	/// It takes more room than there is.
	NoRoom,
	/// It is to be kept whole.
	Not,
}

/// Reads a content that a save holds, from any position, and checks it once it was read to its
/// end in order.
#[derive(Debug)]
pub struct SavedContent(Opened);

enum Opened {
	Source(Source),
	Recipe(Box<RecipeReader<Source>>),
}

/// What recipes take pieces from.
enum Source {
	Whole(Whole),
	Packed(Box<RecipeReader<Whole>>),
}

enum Whole {
	Row(Cursor<Vec<u8>>),
	File(Box<BlobReader<File>>),
}

macro_rules! reads {
	($type:ty, $($variant:path),+) => {
		impl Read for $type {
			fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
				match self {
					$($variant(reader) => reader.read(buffer),)+
				}
			}
		}

		impl Seek for $type {
			fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
				match self {
					$($variant(reader) => reader.seek(position),)+
				}
			}
		}

		impl std::fmt::Debug for $type {
			fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
				formatter.write_str(stringify!($type))
			}
		}
	};
}

reads!(Opened, Self::Source, Self::Recipe);
reads!(Source, Self::Whole, Self::Packed);
reads!(Whole, Self::Row, Self::File);

impl Read for SavedContent {
	fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
		self.0.read(buffer)
	}
}

impl Seek for SavedContent {
	fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
		self.0.seek(position)
	}
}

/// The content opened last of many that are read one after another, so that few are open at
/// once.
struct Slot<'a> {
	contents: &'a Contents<'a>,
	open: RefCell<Option<(i64, SavedContent)>>,
}

/// One of the contents of a [`Slot`], where its reader stands.
struct InSlot<'a> {
	slot: &'a Slot<'a>,
	id: i64,
	length: u64,
	at: u64,
}

impl Read for InSlot<'_> {
	fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
		let mut open = self.slot.open.borrow_mut();
		let reader = match &mut *open {
			Some((id, reader)) if *id == self.id => reader,
			other => {
				let opened = (self.slot.contents.open_id(self.id)).map_err(io::Error::other)?;
				&mut other.insert((self.id, opened)).1
			}
		};
		reader.seek(SeekFrom::Start(self.at))?;
		let read = reader.read(buffer)?;
		self.at += read as u64;
		Ok(read)
	}
}

impl Seek for InSlot<'_> {
	fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
		let at = match position {
			SeekFrom::Start(at) => Some(at),
			SeekFrom::End(by) => self.length.checked_add_signed(by),
			SeekFrom::Current(by) => self.at.checked_add_signed(by),
		};
		self.at = at.ok_or(io::ErrorKind::InvalidInput)?;
		Ok(self.at)
	}
}

fn damaged(what: &str) -> StoreError {
	StoreError::Damaged(what.to_owned())
}

fn changed() -> StoreError {
	let why = "it changed while it was read";
	StoreError::Io(io::Error::new(io::ErrorKind::ResourceBusy, why))
}

/// Bytes as a row holds them: compressed if that is shorter, which the first byte says.
fn squeezed(bytes: &[u8]) -> Vec<u8> {
	let (first, rest) = match compress(bytes) {
		Some(shorter) => (1, shorter),
		None => (0, bytes.to_vec()),
	};
	let mut row = Vec::with_capacity(rest.len() + 1);
	row.push(first);
	row.extend(rest);
	row
}

/// What [`squeezed`] made, if it is at most `most` bytes long.
fn unsqueezed(row: &[u8], most: usize) -> Option<Vec<u8>> {
	match row.split_first()? {
		(0, bytes) if bytes.len() <= most => Some(bytes.to_vec()),
		(1, bytes) => decompress(bytes, most),
		_ => None,
	}
}

/// How much of `whole` a part of it is, as `part` is of `all`.
fn scaled(whole: u64, part: u64, all: u64) -> u64 {
	let scaled = u128::from(whole) * u128::from(part) / u128::from(all.max(1));
	u64::try_from(scaled).unwrap_or(u64::MAX)
}

impl<'a> Contents<'a> {
	pub(super) fn new(connection: &'a Connection, files: &'a Path, steps: &'a Cell<u64>) -> Self {
		Self {
			connection,
			files,
			written: Vec::new(),
			gone: Vec::new(),
			steps,
		}
	}

	/// The files that a change made, and those that go with it.
	pub(super) fn into_files(self) -> (Vec<String>, Vec<String>) {
		(self.written, self.gone)
	}

	/// Counts the steps that a statement took, and has it count anew.
	fn count_steps(&self, statement: &Statement<'_>) {
		let steps = statement.reset_status(StatementStatus::VmStep);
		self.steps
			.set(self.steps.get() + u64::try_from(steps).unwrap_or(0));
	}

	pub(super) fn execute(
		&self,
		sql: &str,
		values: impl rusqlite::Params,
	) -> Result<usize, StoreError> {
		let run = || {
			let mut statement = self.connection.prepare_cached(sql)?;
			let changed = statement.execute(values)?;
			self.count_steps(&statement);
			Ok(changed)
		};
		run().map_err(StoreError::Database)
	}

	/// What a statement returns, each row as `read` reads it.
	pub(super) fn rows<T>(
		&self,
		sql: &str,
		values: impl rusqlite::Params,
		read: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
	) -> Result<Vec<T>, StoreError> {
		let run = || {
			let mut statement = self.connection.prepare_cached(sql)?;
			let rows = statement
				.query_map(values, read)?
				.collect::<Result<_, _>>()?;
			self.count_steps(&statement);
			Ok(rows)
		};
		run().map_err(StoreError::Database)
	}

	pub(super) fn ids(
		&self,
		sql: &str,
		values: impl rusqlite::Params,
	) -> Result<Vec<i64>, StoreError> {
		self.rows(sql, values, |row| row.get(0))
	}

	/// The number that a query returns, 0 if it returns none.
	pub(super) fn number(
		&self,
		sql: &str,
		values: impl rusqlite::Params,
	) -> Result<u64, StoreError> {
		let numbers = self.ids(sql, values)?;
		Ok(numbers.first().map_or(0, |number| number.unsigned_abs()))
	}

	/// About how many bytes of the disk the saves take.
	pub(super) fn taken(&self) -> Result<u64, StoreError> {
		self.number("SELECT bytes FROM taken", [])
	}

	/// The files that contents name.
	pub(super) fn file_names(&self) -> Result<BTreeSet<String>, StoreError> {
		let names = self.rows(
			"SELECT file FROM contents WHERE file IS NOT NULL",
			[],
			|row| row.get(0),
		)?;
		Ok(names.into_iter().collect())
	}

	/// The row of a content.
	pub(super) fn id_of(&self, hash: &Hash) -> Result<Option<i64>, StoreError> {
		let ids = self.ids(
			"SELECT id FROM contents WHERE hash = ?1 AND old = 0",
			[hash.to_multihash()],
		)?;
		Ok(ids.first().copied())
	}

	fn stored(&self, id: i64) -> Result<Stored, StoreError> {
		let read = |row: &Row<'_>| {
			Ok((
				row.get::<_, Vec<u8>>(0)?,
				Stored {
					id,
					hash: Hash::of(b""),
					length: row.get::<_, i64>(1)?.unsigned_abs(),
					takes: row.get::<_, i64>(2)?.unsigned_abs(),
					form: row.get(3)?,
					bytes: row.get(4)?,
					key: row.get(5)?,
					file: row.get(6)?,
				},
			))
		};
		let found = self.rows(
			"SELECT hash, length, takes, form, bytes, key, file FROM contents WHERE id = ?1",
			[id],
			read,
		)?;
		let (hash, stored) = (found.into_iter().next())
			.ok_or_else(|| damaged("a content of the kept saves is missing"))?;
		let hash =
			Hash::from_multihash(&hash).map_err(|_| damaged("a kept content has no hash"))?;
		Ok(Stored { hash, ..stored })
	}

	/// The contents that a content is read from.
	fn sources(&self, id: i64) -> Result<Vec<i64>, StoreError> {
		self.ids("SELECT source FROM made_of WHERE content = ?1", [id])
	}

	/// A reader of a content, if it is there.
	pub(super) fn open(&self, hash: &Hash) -> Result<Option<SavedContent>, StoreError> {
		self.id_of(hash)?.map(|id| self.open_id(id)).transpose()
	}

	fn open_id(&self, id: i64) -> Result<SavedContent, StoreError> {
		let stored = self.stored(id)?;
		if stored.form != FORM_RECIPE {
			return Ok(SavedContent(Opened::Source(self.open_source(stored)?)));
		}
		let recipe = recipe_in(&stored)?;
		let sources = self.sources_of(id, &recipe)?;
		let mut readers = Vec::with_capacity(sources.len());
		for source in sources {
			readers.push(self.open_source(source)?);
		}
		let reader = RecipeReader::new(recipe, readers, stored.hash, stored.length)?;
		Ok(SavedContent(Opened::Recipe(Box::new(reader))))
	}

	/// The contents that a recipe names, in its order.
	fn sources_of(&self, id: i64, recipe: &Recipe) -> Result<Vec<Stored>, StoreError> {
		let mut stored = BTreeMap::new();
		for source in self.sources(id)? {
			let source = self.stored(source)?;
			stored.insert(source.hash, source);
		}
		(recipe.contents().iter())
			.map(|hash| {
				(stored.remove(hash)).ok_or_else(|| damaged("a kept save lacks what it is made of"))
			})
			.collect()
	}

	/// A reader of a content that is no recipe.
	fn open_source(&self, stored: Stored) -> Result<Source, StoreError> {
		if stored.form != FORM_PACKED {
			return self.open_whole(stored).map(Source::Whole);
		}
		let [pack] = self.sources(stored.id)?[..] else {
			return Err(damaged("a kept save is in no pack"));
		};
		let mut whole = self.open_whole(self.stored(pack)?)?;
		let reader = match Pack::read(&mut whole)? {
			Some(pack) => pack.reader(&stored.hash, whole)?,
			None => None,
		};
		let reader = reader.ok_or_else(|| damaged("a pack of kept saves lacks one"))?;
		Ok(Source::Packed(Box::new(reader)))
	}

	/// The file that holds a content whole, with its key, if one does.
	pub(super) fn sealed_file(&self, hash: &Hash) -> Result<Option<(PathBuf, Key)>, StoreError> {
		let Some(id) = self.id_of(hash)? else {
			return Ok(None);
		};
		let stored = self.stored(id)?;
		Ok(match (stored.form, stored.file, stored.key) {
			(FORM_FILE, Some(file), Some(key)) => {
				Some((self.files.join(file), Key::from_bytes(key)))
			}
			_ => None,
		})
	}

	/// A reader of a content that is stored whole.
	fn open_whole(&self, stored: Stored) -> Result<Whole, StoreError> {
		let most = usize::try_from(stored.length).unwrap_or(usize::MAX);
		match stored {
			Stored {
				form: FORM_ROW,
				bytes: Some(bytes),
				..
			} => (unsqueezed(&bytes, most))
				.map(|bytes| Whole::Row(Cursor::new(bytes)))
				.ok_or_else(|| damaged("a kept save does not decompress")),
			Stored {
				form: FORM_FILE,
				key: Some(key),
				file: Some(file),
				hash,
				..
			} => {
				let sealed = File::open(self.files.join(file))?;
				let reader = BlobReader::new(&Key::from_bytes(key), hash, sealed)?;
				Ok(Whole::File(Box::new(reader)))
			}
			_ => Err(damaged("a kept save is stored in no form known")),
		}
	}

	/// Keeps a content, told from `before`, the content of the save before it: `None` if it
	/// takes more than `most` bytes.
	pub(super) fn keep(
		&mut self,
		content: &mut (impl Read + Seek),
		before: Option<Hash>,
		most: u64,
		rng: &mut impl CryptoRng,
	) -> Result<Option<Hash>, StoreError> {
		let length = content.seek(SeekFrom::End(0))?;
		if let Some(before) = before
			&& let Some(id) = self.id_of(&before)?
			&& let Some(bases) = self.bases(id)?
		{
			content.rewind()?;
			let by_recipe = self.apart(|contents| {
				(contents.keep_by_recipe(content, (length, most), &bases, rng)).map(Some)
			});
			// Where the save before it does not come back any more, it is kept whole.
			match by_recipe {
				Ok(Some(ByRecipe::Kept(hash))) => return Ok(Some(hash)),
				Ok(Some(ByRecipe::NoRoom)) => return Ok(None),
				Ok(Some(ByRecipe::Not) | None) | Err(_) => {}
			}
		}
		if length > most {
			return Ok(None);
		}
		content.rewind()?;
		let new = self.whole((&mut *content, length), BlobBlocks::Contents, rng)?;
		let hash = new.hash;
		self.insert(new)?;
		Ok(Some(hash))
	}

	/// Keeps what the caller sealed, as it is, in its row.
	pub(super) fn keep_sealed(&mut self, sealed: &[u8]) -> Result<Hash, StoreError> {
		let hash = Hash::of(sealed);
		let bytes: Vec<u8> = std::iter::once(0).chain(sealed.iter().copied()).collect();
		self.insert(New {
			hash,
			length: sealed.len() as u64,
			takes: bytes.len() as u64 + ROW_TAKES,
			form: FORM_ROW,
			bytes: Some(bytes),
			key: None,
			file: None,
		})?;
		Ok(hash)
	}

	/// What the save after a content is compared with: that content, or what its recipe takes
	/// its pieces from. `None` if a new one is to be kept whole.
	fn bases(&self, id: i64) -> Result<Option<Vec<Stored>>, StoreError> {
		let stored = self.stored(id)?;
		let bases = if stored.form == FORM_RECIPE {
			self.sources_of(id, &recipe_in(&stored)?)?
		} else {
			vec![stored]
		};
		let is_whole = |base: &Stored| matches!(base.form, FORM_ROW | FORM_FILE);
		let some = (1..=MOST_BASES).contains(&bases.len());
		Ok((some && bases.iter().all(is_whole)).then_some(bases))
	}

	/// Keeps a content as a recipe over `bases`, unless it takes no less whole. The recipe is
	/// read back before it counts.
	fn keep_by_recipe(
		&mut self,
		content: &mut (impl Read + Seek),
		(length, most): (u64, u64),
		bases: &[Stored],
		rng: &mut impl CryptoRng,
	) -> Result<ByRecipe, StoreError> {
		let plain: u64 = bases.iter().map(|base| base.length).sum();
		let takes: u64 = bases.iter().map(|base| base.takes).sum();
		// Kept whole, it would shrink as they did.
		let whole = scaled(length, takes, plain).saturating_add(ROW_TAKES);
		let spent = self.spent(bases)?;
		if spent >= whole {
			return Ok(ByRecipe::Not);
		}
		let most_new = if length > LARGE { length / 2 } else { length };
		let mut readers = Vec::with_capacity(bases.len());
		for base in bases {
			readers.push(Base {
				content: base.hash,
				reader: self.open_id(base.id)?,
			});
		}
		let Some(found) = compare(&mut *content, readers, most_new)? else {
			return Ok(ByRecipe::Not);
		};
		if self.id_of(&found.content)?.is_some() {
			return Ok(ByRecipe::Kept(found.content));
		}
		let new = found.new_text_len();
		if spent.saturating_add(scaled(new, takes, plain)) >= whole {
			return Ok(ByRecipe::Not);
		}
		if new > most {
			return Ok(ByRecipe::NoRoom);
		}
		let Some(recipe) = self.recipe_of(&found, content, rng)? else {
			return Ok(ByRecipe::Not);
		};
		let bytes = squeezed(&cbor::to_vec(&recipe));
		let takes = bytes.len() as u64 + ROW_TAKES;
		if spent.saturating_add(takes) >= whole {
			return Ok(ByRecipe::Not);
		}
		let id = self.insert(New {
			hash: found.content,
			length: found.length,
			takes,
			form: FORM_RECIPE,
			bytes: Some(bytes),
			key: None,
			file: None,
		})?;
		for named in recipe.contents() {
			let source = (self.id_of(named)?).ok_or_else(|| damaged("a base is missing"))?;
			self.make_of(id, source)?;
		}
		if !self.reads_back(id)? {
			return Err(changed());
		}
		Ok(ByRecipe::Kept(found.content))
	}

	/// The recipe of what was found, with much new text as a content of its own.
	fn recipe_of(
		&mut self,
		found: &Compared,
		content: &mut (impl Read + Seek),
		rng: &mut impl CryptoRng,
	) -> Result<Option<Recipe>, StoreError> {
		let new = found.new_text_len();
		if new <= MOST_INLINE {
			return Ok(found.recipe(content)?);
		}
		let text = found.new_text(content);
		let text = self.whole((text, new), BlobBlocks::Contents, rng)?;
		let hash = text.hash;
		self.insert(text)?;
		Ok(found.recipe_with(hash))
	}

	/// How much was kept over these contents since they were kept whole: the recipes that take
	/// from them, and the new texts among them.
	fn spent(&self, bases: &[Stored]) -> Result<u64, StoreError> {
		let first = bases.iter().max_by_key(|base| base.length);
		let Some(first) = first else {
			return Ok(0);
		};
		let texts: u64 = (bases.iter().filter(|base| base.id != first.id))
			.map(|base| base.takes)
			.sum();
		let recipes = self.number(
			"SELECT COALESCE(SUM(takes), 0) FROM made_of JOIN contents ON id = content
				WHERE source = ?1 AND form = ?2",
			params![first.id, FORM_RECIPE],
		)?;
		Ok(texts + recipes)
	}

	/// Whether a content comes back whole.
	fn reads_back(&self, id: i64) -> Result<bool, StoreError> {
		let length = self.stored(id)?.length;
		let mut reader = self.open_id(id)?;
		Ok(io::copy(&mut reader, &mut io::sink()).is_ok_and(|read| read == length))
	}

	/// A content of `length` bytes made ready to be stored whole: as a row, or as a file that is
	/// on the disk before anything names it.
	fn whole(
		&mut self,
		(content, length): (impl Read, u64),
		blocks: BlobBlocks,
		rng: &mut impl CryptoRng,
	) -> Result<New, StoreError> {
		if length <= LARGEST_ROW {
			let mut bytes = Vec::new();
			content.take(length + 1).read_to_end(&mut bytes)?;
			if bytes.len() as u64 != length {
				return Err(changed());
			}
			let row = squeezed(&bytes);
			return Ok(New {
				hash: Hash::of(&bytes),
				length,
				takes: row.len() as u64 + ROW_TAKES,
				form: FORM_ROW,
				bytes: Some(row),
				key: None,
				file: None,
			});
		}
		fs::create_dir_all(self.files)?;
		let mut name = [0; 16];
		rng.fill_bytes(&mut name);
		let name = format!("{:032x}", u128::from_be_bytes(name));
		let path = self.files.join(&name);
		let mut file = BufWriter::new(File::create_new(&path)?);
		self.written.push(name.clone());
		let key = Key::generate(rng);
		let sealed = seal_compressed_blob(&key, blocks, content, &mut file, rng);
		let written = sealed.and_then(|sealed| {
			file.flush()?;
			file.get_ref().sync_all()?;
			let takes = file.get_ref().metadata()?.len();
			Ok((sealed, takes))
		});
		let (sealed, takes) = match written {
			Ok((sealed, takes)) if sealed.len == length => (sealed, takes),
			other => {
				self.gone.push(name);
				return Err(other.err().map_or_else(changed, StoreError::Io));
			}
		};
		sync_directory(self.files);
		Ok(New {
			hash: sealed.content,
			length,
			takes: takes + ROW_TAKES,
			form: FORM_FILE,
			bytes: None,
			key: Some(key),
			file: Some(name),
		})
	}

	/// Stores a content, unless it is there already, and returns its row.
	fn insert(&mut self, new: New) -> Result<i64, StoreError> {
		if let Some(id) = self.id_of(&new.hash)? {
			self.gone.extend(new.file);
			return Ok(id);
		}
		self.execute(
			"INSERT INTO contents (hash, length, takes, form, bytes, key, file)
				VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
			params![
				new.hash.to_multihash(),
				as_kept(new.length),
				as_kept(new.takes),
				new.form,
				new.bytes,
				new.key.as_ref().map(Key::expose_bytes),
				new.file,
			],
		)?;
		Ok(self.last_row())
	}

	/// The row that was put into a table last.
	pub(super) fn last_row(&self) -> i64 {
		self.connection.last_insert_rowid()
	}

	fn make_of(&self, content: i64, source: i64) -> Result<(), StoreError> {
		self.execute(
			"INSERT OR IGNORE INTO made_of (content, source) VALUES (?1, ?2)",
			[content, source],
		)?;
		Ok(())
	}

	/// Deletes contents, whatever names them.
	fn delete(&mut self, ids: impl IntoIterator<Item = i64>) -> Result<(), StoreError> {
		for id in ids {
			self.gone.extend(self.stored(id)?.file);
			self.execute("DELETE FROM made_of WHERE content = ?1", [id])?;
			self.execute("DELETE FROM contents WHERE id = ?1", [id])?;
		}
		Ok(())
	}

	/// Deletes the contents that no save holds any more, and that nothing is read from, and
	/// returns the packs that some of them were in.
	pub(super) fn tidy(&mut self) -> Result<BTreeSet<i64>, StoreError> {
		let mut packs = BTreeSet::new();
		loop {
			let loose = self.ids(
				"SELECT id FROM loose CROSS JOIN contents ON contents.id = loose.content
					WHERE NOT EXISTS (SELECT 1 FROM saves WHERE content = contents.id)
						AND NOT EXISTS (SELECT 1 FROM made_of WHERE source = contents.id)",
				[],
			)?;
			// What goes may leave others loose.
			self.execute("DELETE FROM loose", [])?;
			if loose.is_empty() {
				break;
			}
			for id in &loose {
				packs.remove(id);
				packs.extend(self.ids(
					"SELECT source FROM made_of JOIN contents ON id = content
						WHERE content = ?1 AND form = ?2",
					[*id, FORM_PACKED],
				)?);
			}
			self.delete(loose)?;
		}
		Ok(packs)
	}

	/// Makes those of `packs` anew without what they hold for nothing, where that is more than
	/// half.
	pub(super) fn shrink(
		&mut self,
		packs: &BTreeSet<i64>,
		rng: &mut impl CryptoRng,
	) -> Result<(), StoreError> {
		for &pack in packs {
			let used = self.ids(
				"SELECT content FROM made_of WHERE source = ?1 ORDER BY content",
				[pack],
			)?;
			let mut whole = self.open_whole(self.stored(pack)?)?;
			let held = Pack::read(&mut whole)?.map_or(0, |pack| pack.contents().count());
			if !used.is_empty() && used.len() * 2 <= held {
				self.pack(&used, rng)?;
				self.tidy()?;
			}
		}
		Ok(())
	}

	/// Puts contents together into a pack, from which they are read from then on.
	fn pack(&mut self, ids: &[i64], rng: &mut impl CryptoRng) -> Result<(), StoreError> {
		let mut packing = Packing::default();
		let mut held: Vec<Stored> = Vec::new();
		for &id in ids {
			let stored = self.stored(id)?;
			let before = match held.last() {
				Some(before) => Some(Base {
					content: before.hash,
					reader: self.open_id(before.id)?,
				}),
				None => None,
			};
			match packing.add(stored.hash, self.open_id(id)?, before)? {
				Added::Held => held.push(stored),
				// One that does not read stays as it is.
				Added::Not => {}
				Added::Full => break,
			}
		}
		if held.is_empty() {
			return Ok(());
		}
		let packed = packing.finish();
		let numbers: BTreeMap<Hash, (i64, u64)> = (held.iter())
			.map(|stored| (stored.hash, (stored.id, stored.length)))
			.collect();
		let new = {
			let reading = Contents::new(self.connection, self.files, self.steps);
			let slot = Slot {
				contents: &reading,
				open: RefCell::new(None),
			};
			let sources = (packed.sources().iter())
				.filter_map(|hash| {
					let &(id, length) = numbers.get(hash)?;
					Some(InSlot {
						slot: &slot,
						id,
						length,
						at: 0,
					})
				})
				.collect();
			let length = packed.len();
			self.whole((packed.reader(sources)?, length), BlobBlocks::Packs, rng)?
		};
		let pack = self.insert(new)?;
		self.check_pack(pack, &held)?;
		for stored in held {
			self.gone.extend(stored.file);
			self.execute("DELETE FROM made_of WHERE content = ?1", [stored.id])?;
			self.execute(
				"UPDATE contents SET form = ?2, takes = ?3, bytes = NULL, key = NULL, file = NULL
					WHERE id = ?1",
				params![stored.id, FORM_PACKED, as_kept(ROW_TAKES)],
			)?;
			self.make_of(stored.id, pack)?;
		}
		Ok(())
	}

	/// Fails unless each of these contents comes back from a pack.
	fn check_pack(&self, pack: i64, held: &[Stored]) -> Result<(), StoreError> {
		let not = || damaged("a pack of kept saves does not give them back");
		let stored = self.stored(pack)?;
		let length = stored.length;
		let form = Pack::read(self.open_whole(stored)?)?.ok_or_else(not)?;
		let slot = Slot {
			contents: self,
			open: RefCell::new(None),
		};
		for stored in held {
			let whole = InSlot {
				slot: &slot,
				id: pack,
				length,
				at: 0,
			};
			let mut reader = form.reader(&stored.hash, whole)?.ok_or_else(not)?;
			if io::copy(&mut reader, &mut io::sink())? != stored.length {
				return Err(not());
			}
		}
		Ok(())
	}

	/// Puts the old contents of a file together into a pack, `when` that is due and saves half,
	/// and returns whether it did.
	pub(super) fn pack_file(
		&mut self,
		(folder, path): (&[u8], &str),
		when: PackWhen,
		rng: &mut impl CryptoRng,
	) -> Result<bool, StoreError> {
		self.tidy()?;
		let last = self.ids(
			"SELECT content FROM saves WHERE folder = ?1 AND path = ?2 AND kind = ?3
				ORDER BY id DESC LIMIT 1",
			params![folder, path, super::KIND_FILE],
		)?;
		let [last] = last[..] else {
			return Ok(false);
		};
		// What the next save is compared with stays, and what the last one is read from.
		let newest = self.stored(last)?;
		let mut stays: BTreeSet<i64> = self.sources(last)?.into_iter().collect();
		let mut newest_takes = if newest.form == FORM_RECIPE {
			0
		} else {
			newest.takes
		};
		for id in &stays {
			newest_takes += self.stored(*id)?.takes;
		}
		stays.insert(last);
		let mut old: Vec<(i64, u64)> = self.rows(
			"SELECT content, takes FROM saves CROSS JOIN contents ON contents.id = content
				WHERE folder = ?1 AND path = ?2 AND to_pack = 1
				GROUP BY content ORDER BY MIN(saves.id)",
			params![folder, path],
			|row| Ok((row.get(0)?, row.get::<_, i64>(1)?.unsigned_abs())),
		)?;
		old.retain(|(id, _)| !stays.contains(id));
		if old.len() < 2 {
			return Ok(false);
		}
		let old_takes: u64 = old.iter().map(|(_, takes)| takes).sum();
		let old: Vec<i64> = old.into_iter().map(|(id, _)| id).collect();
		let tried = self.number(
			"SELECT COALESCE(MAX(takes), 0) FROM tried WHERE folder = ?1 AND path = ?2",
			params![folder, path],
		)?;
		let times = if newest.length > PACKED_SOONER {
			TIMES_SOONER
		} else {
			TIMES
		};
		let is_due = match when {
			PackWhen::Now => true,
			PackWhen::OnceDue { most } => {
				old_takes >= LEAST_PACKED.max(times.saturating_mul(newest_takes))
					&& old_takes >= tried.saturating_mul(2)
					&& old_takes <= most
			}
		};
		if !is_due {
			return Ok(false);
		}
		let before = self.taken()?;
		let saves_half = self.apart(|contents| {
			contents.pack(&old, rng)?;
			contents.tidy()?;
			let after = contents.taken()?;
			Ok((before.saturating_sub(after) >= old_takes / 2).then_some(()))
		})?;
		if saves_half.is_some() {
			self.execute(
				"DELETE FROM tried WHERE folder = ?1 AND path = ?2",
				params![folder, path],
			)?;
			return Ok(true);
		}
		self.execute(
			"INSERT OR REPLACE INTO tried (folder, path, takes) VALUES (?1, ?2, ?3)",
			params![folder, path, as_kept(old_takes)],
		)?;
		Ok(false)
	}

	/// Changes the contents by `change`, or leaves them as they are if it fails or returns
	/// `None`.
	pub(super) fn apart<T>(
		&mut self,
		change: impl FnOnce(&mut Self) -> Result<Option<T>, StoreError>,
	) -> Result<Option<T>, StoreError> {
		let (written, gone) = (self.written.len(), self.gone.len());
		self.execute("SAVEPOINT apart", [])?;
		let changed = change(self);
		if !matches!(changed, Ok(Some(_))) {
			self.execute("ROLLBACK TO apart", [])?;
			self.gone.truncate(gone);
			self.gone.extend_from_slice(&self.written[written..]);
		}
		self.execute("RELEASE apart", [])?;
		changed
	}

	/// Keeps anew, each for itself, what saves hold of all that has text in common with
	/// `purged`, and deletes all that was there of it, with the saves that do not come back.
	pub(super) fn without(
		&mut self,
		purged: &BTreeSet<i64>,
		rng: &mut impl CryptoRng,
	) -> Result<(), StoreError> {
		// All that is read from something in common.
		let mut all: BTreeSet<i64> = BTreeSet::new();
		let mut next: Vec<i64> = purged.iter().copied().collect();
		while let Some(id) = next.pop() {
			if all.insert(id) {
				next.extend(self.sources(id)?);
				next.extend(self.ids("SELECT content FROM made_of WHERE source = ?1", [id])?);
			}
		}
		let mut held = Vec::new();
		for &id in &all {
			let first = self.number(
				"SELECT COALESCE(MIN(id), 0) FROM saves WHERE content = ?1",
				[id],
			)?;
			if first > 0 {
				held.push((first, id));
			}
			self.execute("UPDATE contents SET old = 1 WHERE id = ?1", [id])?;
		}
		held.sort_unstable();
		let (mut before, mut packed) = (None, Vec::new());
		for (_, id) in held {
			let was = self.stored(id)?;
			let anew = (self.open_id(id))
				.and_then(|mut reader| self.keep(&mut reader, before, u64::MAX, rng));
			let kept = match anew {
				Ok(kept) => kept.filter(|hash| *hash == was.hash),
				Err(error) if is_lost(&error) => None,
				Err(error) => return Err(error),
			};
			let Some(hash) = kept else {
				self.execute("DELETE FROM saves WHERE content = ?1", [id])?;
				continue;
			};
			let now = (self.id_of(&hash)?).ok_or_else(|| damaged("a kept save is missing"))?;
			self.execute(
				"UPDATE saves SET content = ?2, to_pack = kind = ?3 WHERE content = ?1",
				[id, now, super::KIND_FILE],
			)?;
			if was.form == FORM_PACKED {
				packed.push(now);
			}
			before = Some(hash);
		}
		self.delete(all)?;
		if packed.len() > 1 {
			self.pack(&packed, rng)?;
		}
		Ok(())
	}

	/// The contents of saves that do not come back.
	pub(super) fn damaged(&self) -> Result<BTreeSet<Hash>, StoreError> {
		let mut damaged = BTreeSet::new();
		for id in self.ids(
			"SELECT DISTINCT content FROM saves WHERE content IS NOT NULL",
			[],
		)? {
			if !self.reads_back(id).unwrap_or(false) {
				damaged.insert(self.stored(id)?.hash);
			}
		}
		Ok(damaged)
	}

	/// Whether a content holds these bytes, a save's or not.
	pub(super) fn mention(&self, bytes: &[u8]) -> Result<bool, StoreError> {
		for id in self.ids("SELECT id FROM contents", [])? {
			let mut content = Vec::new();
			self.open_id(id)?.read_to_end(&mut content)?;
			if (content.windows(bytes.len().max(1))).any(|window| window == bytes) {
				return Ok(true);
			}
		}
		Ok(false)
	}
}

/// Whether an error says that a content is not there any more as it was, and not that it could
/// not be read now.
fn is_lost(error: &StoreError) -> bool {
	match error {
		StoreError::Io(error) => matches!(
			error.kind(),
			io::ErrorKind::NotFound
				| io::ErrorKind::InvalidData
				| io::ErrorKind::UnexpectedEof
				| io::ErrorKind::ResourceBusy
		),
		StoreError::Database(_) => false,
		_ => true,
	}
}

/// The recipe in a row.
fn recipe_in(stored: &Stored) -> Result<Recipe, StoreError> {
	(stored.bytes.as_ref())
		.and_then(|bytes| unsqueezed(bytes, MAX_RECIPE_LEN))
		.and_then(|bytes| cbor::from_slice(&bytes).ok())
		.ok_or_else(|| damaged("a kept save has no recipe that reads"))
}
