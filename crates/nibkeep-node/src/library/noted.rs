//! The plain files of this device that this replica noted itself: where it found files, their
//! origins, and which copies it wrote, their checkouts ([specification: storage]).
//!
//! A space's records of both name a device, and any replica that may write in the space may
//! write one that names this one. So this replica reads, offers and deletes a plain file for a
//! record only where its own list has what the record says. The list is in the index of the
//! replica's places, which is never synced: a digest of each thing that the replica recorded,
//! written before the record is. A space whose files it does not list yet, as one from before the
//! list or after the index was lost, is listed once, from the records that the replica stated
//! itself ([`Library::is_own_word`]).
//!
//! [specification: storage]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/storage.md#15-places

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use nibkeep_base::{EntityId, Hash, SpaceId, StatementId};
use nibkeep_model::storage::Statements as _;
use nibkeep_model::{FieldName, Value};
use nibkeep_std::{CHECKED_OUT_ON, CONTENT, FOUND_ON, MODIFIED, PATH, SIZE};

use super::places::index::{Index, Listed};
use super::{Library, policies};
use crate::NodeError;

/// The context of the digests of the list.
const NOTED_CONTEXT: &str = "nibkeep 2026-12 plain files noted";

/// The digest of one thing that this replica noted.
pub(super) type Noted = [u8; 16];

/// What a record says of a plain file on this device.
#[derive(Clone, Copy, Debug)]
pub(super) struct PlainFile<'a> {
	pub(super) path: &'a str,
	pub(super) content: Option<Hash>,
	pub(super) size: Option<u64>,
	pub(super) modified: Option<&'a Value>,
}

/// The path of a plain file on some device, as a record says it. Whoever may write in the space
/// may have written the record, whatever device it names, so such a path opens nothing: it is
/// compared and shown. A path to open is a [`PathBuf`], which [`Library::has_found`],
/// [`Library::has_found_at`], [`Library::found_here`] and [`Library::has_written`] give for a
/// file that this replica noted itself.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct SaidPath(String);

impl SaidPath {
	pub(crate) fn new(path: &str) -> Self {
		Self(path.to_owned())
	}

	/// The path as it is written, to compare or show.
	pub(crate) fn as_text(&self) -> &str {
		&self.0
	}

	/// Whether it is in `folder`, by the names in both.
	pub(crate) fn is_in(&self, folder: &str) -> bool {
		Path::new(&self.0).starts_with(folder)
	}
}

/// What this replica did with a plain file: apart, as it may delete a copy that it wrote, and
/// never a file that it only found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Did {
	Found,
	Wrote,
}

impl Did {
	/// What the index lists of a space when it has all such files, and the field of their
	/// records that says on which device they are.
	fn listed(self) -> (Listed, FieldName) {
		match self {
			Self::Found => (Listed::Found, FOUND_ON),
			Self::Wrote => (Listed::Written, CHECKED_OUT_ON),
		}
	}
}

impl PlainFile<'_> {
	fn noted(self, did: Did) -> Noted {
		let mut hasher = blake3::Hasher::new_derive_key(NOTED_CONTEXT);
		hasher.update(&[did as u8]);
		// Each value after whether it is there and how long it is, so that no two files are
		// told alike.
		let mut say = |value: Option<&[u8]>| {
			let length = value.map(|value| u64::try_from(value.len()).unwrap_or(u64::MAX));
			hasher.update(&[u8::from(value.is_some())]);
			hasher.update(&length.unwrap_or_default().to_le_bytes());
			hasher.update(value.unwrap_or_default());
		};
		say(Some(self.path.as_bytes()));
		say(self
			.content
			.map(|content| content.to_string())
			.as_ref()
			.map(String::as_bytes));
		say(self
			.size
			.map(u64::to_le_bytes)
			.as_ref()
			.map(<[u8; 8]>::as_slice));
		let modified = self.modified.map(|modified| match modified {
			Value::Date(at) => at.to_string(),
			// No replica records another kind of value here, so none is noted.
			_ => String::new(),
		});
		say(modified.as_ref().map(String::as_bytes));
		let mut noted = Noted::default();
		noted.copy_from_slice(&hasher.finalize().as_bytes()[..16]);
		noted
	}

	/// What of a file found is noted: all of it, and it without its content and size, which a
	/// purge takes from its origin.
	fn as_found(self) -> [Noted; 2] {
		let emptied = PlainFile {
			content: None,
			size: None,
			..self
		};
		[self.noted(Did::Found), emptied.noted(Did::Found)]
	}

	/// What of a copy written is noted: all of it; it without its content, which a purge takes
	/// from its checkout; and each without the size and time, which tell only whether the copy
	/// is unchanged, and which a checkout of an edited copy loses.
	fn as_written(self) -> [Noted; 4] {
		let untimed = PlainFile {
			size: None,
			modified: None,
			..self
		};
		let emptied = |file: Self| PlainFile {
			content: None,
			..file
		};
		[self, emptied(self), untimed, emptied(untimed)].map(|file| file.noted(Did::Wrote))
	}
}

/// What a checkout's record says of its copy that this replica noted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Written {
	/// That it wrote it, with the size and time recorded, which tell whether it is unchanged.
	Whole,
	/// That it wrote it, but not with that size and time: only its hash tells.
	Untimed,
}

/// The index of the replica's places, in which files are noted and looked up. It stays open
/// from its first use until the library closes, as opening it takes longer than most of what
/// asks it.
#[derive(Default)]
pub(crate) struct Noting {
	index: Option<Index>,
	/// What it was found to list all of, by space.
	listed: Vec<(SpaceId, Listed)>,
	/// How many batches of changes are open, and what was noted in them, which is saved in one
	/// go before the first of them is.
	batches: usize,
	pending: BTreeSet<Noted>,
}

impl Library {
	/// Whether this replica stated something in a space itself: it signed the change that says
	/// it, and not by a purge that stated it again. A purge signs whatever else the change that
	/// it empties said, and whoever wrote that.
	pub(super) fn is_own_word(
		&self,
		space: SpaceId,
		statement: StatementId,
	) -> Result<bool, NodeError> {
		let author = self.space(space)?.stored.log().author_of(statement)?;
		Ok(author == Some(self.replica.signing.id()) && !self.is_restated(space, statement)?)
	}

	/// Whether a statement of a space came by a purge that stated it again, so that who signed
	/// it does not tell who wrote it.
	pub(super) fn is_restated(
		&self,
		space: SpaceId,
		statement: StatementId,
	) -> Result<bool, NodeError> {
		let state = self.space(space)?.stored.log().state();
		let recorded = state.storage().get(statement)?;
		Ok(recorded.is_some_and(|recorded| recorded.restated.is_some()))
	}

	/// Begins to hold what is noted, for a batch of changes.
	pub(super) fn begin_noting(&mut self) {
		self.noting.get_mut().batches += 1;
	}

	/// Saves what was noted while a batch ran, before the batch is saved, so that no record is
	/// saved whose file this replica did not note.
	pub(super) fn save_noted(&mut self) -> Result<(), NodeError> {
		let pending = std::mem::take(&mut self.noting.get_mut().pending);
		if pending.is_empty() {
			return Ok(());
		}
		let files: Vec<Noted> = pending.into_iter().collect();
		self.make_noted(|index| index.note(&files))
	}

	/// Ends what [`Library::begin_noting`] began.
	pub(super) fn end_noting(&mut self) {
		let noting = self.noting.get_mut();
		noting.batches = noting.batches.saturating_sub(1);
		if noting.batches == 0 {
			noting.pending.clear();
		}
	}

	/// Notes plain files, at once, or with the batch that is open.
	fn note(&self, files: &[Noted]) -> Result<(), NodeError> {
		{
			let mut noting = self.noting.borrow_mut();
			if noting.batches > 0 {
				noting.pending.extend(files);
				return Ok(());
			}
		}
		self.make_noted(|index| index.note(files))
	}

	/// Whether this replica noted a plain file.
	fn is_noted(&self, file: Noted) -> Result<bool, NodeError> {
		if self.noting.borrow().pending.contains(&file) {
			return Ok(true);
		}
		self.with_noted(|index| index.map_or(Ok(false), |index| index.is_noted(file)))
	}

	/// Lists what of a space this replica keeps, found and wrote on this device, if it did not
	/// yet: before changes that it signs for others, as a purge and an import do, and as it
	/// syncs, before others purge its records.
	pub(super) fn list_own(&self, space: SpaceId) -> Result<(), NodeError> {
		self.places_here(space)?;
		self.list_plain_files(space, Did::Found)?;
		self.list_plain_files(space, Did::Wrote)
	}

	/// Whether a record of a space says of a plain copy on this device what this replica noted:
	/// an origin, or a checkout.
	pub(super) fn is_noted_copy(
		&self,
		space: SpaceId,
		record: EntityId,
	) -> Result<bool, NodeError> {
		if self.record_of(space, record)?.is_some() {
			return Ok(true);
		}
		let state = self.space(space)?.stored.log().state();
		let paths = state.current(record, &PATH)?;
		for path in &paths {
			let Some(path) = path.value.as_text() else {
				return Ok(false);
			};
			if self.has_found_at(space, record, path)?.is_none() {
				return Ok(false);
			}
		}
		Ok(!paths.is_empty())
	}

	/// Notes that this device found a file, before its origin is recorded.
	pub(super) fn note_found(&self, file: PlainFile<'_>) -> Result<(), NodeError> {
		self.note(&file.as_found())
	}

	/// Notes that this device wrote a copy, before its checkout is recorded.
	pub(super) fn note_written(&self, file: PlainFile<'_>) -> Result<(), NodeError> {
		self.note(&file.as_written())
	}

	/// The path of a file that an origin of a space says was found on this device, if this
	/// replica found it there as the origin says.
	pub(super) fn has_found(
		&self,
		space: SpaceId,
		file: PlainFile<'_>,
	) -> Result<Option<PathBuf>, NodeError> {
		self.list_plain_files(space, Did::Found)?;
		let is_noted = self.is_noted(file.noted(Did::Found))?;
		Ok(is_noted.then(|| PathBuf::from(file.path)))
	}

	/// The path of a copy that a checkout of a space says this device wrote, and how much of what
	/// the checkout says this replica noted; `None` if it wrote none such.
	pub(super) fn has_written(
		&self,
		space: SpaceId,
		file: PlainFile<'_>,
	) -> Result<Option<(PathBuf, Written)>, NodeError> {
		self.list_plain_files(space, Did::Wrote)?;
		let untimed = PlainFile {
			size: None,
			modified: None,
			..file
		};
		if !self.is_noted(untimed.noted(Did::Wrote))? {
			return Ok(None);
		}
		let is_whole = self.is_noted(file.noted(Did::Wrote))?;
		let written = if is_whole {
			Written::Whole
		} else {
			Written::Untimed
		};
		Ok(Some((PathBuf::from(file.path), written)))
	}

	/// The path `path`, if this device found a file there, as the origin `origin` of a space
	/// says.
	pub(super) fn has_found_at(
		&self,
		space: SpaceId,
		origin: EntityId,
		path: &str,
	) -> Result<Option<PathBuf>, NodeError> {
		let said = self.said_of(space, origin)?;
		self.has_found(
			space,
			PlainFile {
				path,
				content: said.content,
				size: said.size,
				modified: said.modified.as_ref(),
			},
		)
	}

	/// The paths on this device where it found a file of a space, as the file's origins say and
	/// this replica noted: the only ones to read for it.
	pub(super) fn found_here(
		&self,
		space: SpaceId,
		file: EntityId,
	) -> Result<Vec<PathBuf>, NodeError> {
		let state = self.space(space)?.stored.log().state();
		let mut places = Vec::new();
		for (origin, device, path) in policies::origins_of(state, file)? {
			if device == self.info.device {
				places.extend(self.has_found_at(space, origin, path.as_text())?);
			}
		}
		Ok(places)
	}

	/// What a record of a space says of its plain file, besides where it is: of competing
	/// values, the one in the statement with the smallest ID.
	pub(super) fn said_of(&self, space: SpaceId, record: EntityId) -> Result<Said, NodeError> {
		let state = self.space(space)?.stored.log().state();
		let first = |field: &FieldName| -> Result<Option<Value>, NodeError> {
			Ok((state.current(record, field)?.iter())
				.min_by_key(|statement| statement.id)
				.map(|statement| statement.value.clone()))
		};
		Ok(Said {
			content: match first(&CONTENT)? {
				Some(Value::Blob { hash, .. }) => Some(hash),
				_ => None,
			},
			size: policies::size_of(state, record)?,
			modified: first(&MODIFIED)?,
		})
	}

	/// Lists the plain files of a space that this replica found or wrote on this device, by the
	/// records that it stated itself, if it did not list them yet: from then on, only what it
	/// notes counts.
	fn list_plain_files(&self, space: SpaceId, did: Did) -> Result<(), NodeError> {
		let (what, on_device) = did.listed();
		if self.noting.borrow().listed.contains(&(space, what)) {
			return Ok(());
		}
		let is_listed =
			self.with_noted(|index| index.map_or(Ok(false), |index| index.lists(space, what)))?;
		if !is_listed {
			let open = self.space(space)?;
			let state = open.stored.log().state();
			let here = Value::Reference(self.info.device);
			let mut noted = Vec::new();
			for record in open.stored.find(&on_device, &here)? {
				if !self.is_all_own_word(space, record, &on_device)? {
					continue;
				}
				let said = self.said_of(space, record)?;
				for path in state.current(record, &PATH)? {
					let Some(path) = path.value.as_text() else {
						continue;
					};
					let file = PlainFile {
						path,
						content: said.content,
						size: said.size,
						modified: said.modified.as_ref(),
					};
					match did {
						Did::Found => noted.extend(file.as_found()),
						Did::Wrote => noted.extend(file.as_written()),
					}
				}
			}
			// A replica with no index, and nothing to list, gets none for that.
			if noted.is_empty() && self.index_if_any()?.is_none() {
				return Ok(());
			}
			self.make_noted(|index| index.list_plain_files((space, what), &noted))?;
		}
		let mut noting = self.noting.borrow_mut();
		if noting.index.is_some() {
			noting.listed.push((space, what));
		}
		Ok(())
	}

	/// Whether this replica stated itself all that a record says of a plain file, `device` being
	/// the field that says on which device it is.
	fn is_all_own_word(
		&self,
		space: SpaceId,
		record: EntityId,
		device: &FieldName,
	) -> Result<bool, NodeError> {
		let state = self.space(space)?.stored.log().state();
		for field in [device, &PATH, &CONTENT, &SIZE, &MODIFIED] {
			for statement in state.current(record, field)? {
				if !self.is_own_word(space, statement.id)? {
					return Ok(false);
				}
			}
		}
		Ok(true)
	}

	/// Runs `run` with the index, if the replica has one.
	pub(super) fn with_noted<T>(
		&self,
		run: impl FnOnce(Option<&Index>) -> Result<T, NodeError>,
	) -> Result<T, NodeError> {
		let mut noting = self.noting.borrow_mut();
		if noting.index.is_none() {
			noting.index = self.index_if_any()?;
		}
		let ran = run(noting.index.as_ref());
		self.after_noted(noting, ran)
	}

	/// Runs `run` with the index, made if the replica has none.
	fn make_noted<T>(
		&self,
		run: impl FnOnce(&Index) -> Result<T, NodeError>,
	) -> Result<T, NodeError> {
		let mut noting = self.noting.borrow_mut();
		let index = match &mut noting.index {
			Some(index) => index,
			None => noting.index.insert(self.index()?),
		};
		let ran = run(index);
		self.after_noted(noting, ran)
	}

	/// What using the index came to. One that turned out to be damaged goes, so that the next
	/// that needs it makes it again.
	fn after_noted<T>(
		&self,
		noting: std::cell::RefMut<'_, Noting>,
		ran: Result<T, NodeError>,
	) -> Result<T, NodeError> {
		drop(noting);
		if (ran.as_ref()).is_err_and(Index::is_damage) {
			self.close_noted();
			// One that another program has open may not go; it does as that program meets this.
			let _ = Index::delete(self.directory());
		}
		ran
	}

	/// Closes the index, and forgets what it was found to list. Nothing changes while it is in
	/// use, as it is being opened.
	pub(super) fn close_noted(&self) {
		if let Ok(mut noting) = self.noting.try_borrow_mut() {
			noting.index = None;
			noting.listed.clear();
		}
	}
}

/// What a record says of its plain file, besides where it is.
#[derive(Clone, Debug)]
pub(super) struct Said {
	pub(super) content: Option<Hash>,
	pub(super) size: Option<u64>,
	pub(super) modified: Option<Value>,
}
