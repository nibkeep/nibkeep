//! What an app shows of a space's folders: what one folder holds, the way to it from the top,
//! and where a file or a folder is on this device's disk. The window of an app and a place of
//! the folder show the same, by the same rules ([specification: where a file is]).
//!
//! [specification: where a file is]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/files.md#2-where-a-file-is

use std::collections::BTreeMap;
use std::path::PathBuf;

use nibkeep_base::{EntityId, SpaceId};
use nibkeep_files::{Changes, Folders, Kind};
use nibkeep_model::storage::Statements;
use nibkeep_model::{State, fields};
use unicode_normalization::UnicodeNormalization as _;

use super::locate::{Listings, Located, located_in};
use super::read_once;
use crate::NodeError;
use crate::library::Library;

/// A folder of a space, or the top of the space, as an app shows it once a person opens it
/// ([`Library::open_folder`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OpenFolder {
	/// The way to it from the top of the space: each folder with its name, itself last. Empty
	/// for the top.
	pub way: Vec<(EntityId, String)>,
	/// The folders shown as this one: those of its name in its folder, made apart. What is new
	/// goes into the first.
	pub folders: Vec<EntityId>,
	/// Whether it is deleted, with all it holds. What went with it is listed then, not what was
	/// deleted by itself.
	pub deleted: bool,
	/// What is in it, by name, folders first at each name.
	pub things: Vec<InOpenFolder>,
}

/// Something that a folder shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InOpenFolder {
	/// It, or of folders shown as one, the first.
	pub entity: EntityId,
	/// Of folders shown as one, the others.
	pub others: Vec<EntityId>,
	/// What it is.
	pub kind: Kind,
	/// Its name, empty if it has none.
	pub name: String,
	/// Of a folder, how many things of each kind are in it.
	pub inside: BTreeMap<Kind, usize>,
	/// Whether it is a folder of other records alone, such as logins, which no place writes.
	pub of_records: bool,
	/// Whether its home is another folder, and this one shows it too, as an album does.
	pub elsewhere: bool,
}

impl Library {
	/// What a folder of a space, or its top, shows to a person who opens it.
	///
	/// # Errors
	///
	/// Returns [`NodeError::NotAFolder`] if it is no folder, and an error if the library has no
	/// such space, or the space cannot be read.
	pub fn open_folder(&self, space: SpaceId, folder: EntityId) -> Result<OpenFolder, NodeError> {
		let reading = self.reading_folders(space)?;
		self.space(space)?.stored.reading(|stored| {
			let state = read_once(stored.log().state());
			let folders = Folders::read(&state, space, &reading.changes)?;
			let folder = state.canonical(folder)?;
			if !folders.is_folder(folder) {
				return Err(NodeError::NotAFolder(folder.to_string()));
			}
			let mut listing = folders.listing(folder)?;
			let mut open = OpenFolder {
				way: way_of(&state, &folders, folder)?,
				folders: listing.folders,
				deleted: listing.deleted,
				things: Vec::new(),
			};
			let mut add = |(entity, others, kind): (EntityId, Vec<EntityId>, Kind),
			               name: String,
			               elsewhere: bool| {
				let mut inside = BTreeMap::new();
				for folder in others.iter().chain([&entity]) {
					for (kind, count) in listing.inside.remove(folder).unwrap_or_default() {
						*inside.entry(kind).or_default() += count;
					}
				}
				open.things.push(InOpenFolder {
					of_records: kind == Kind::Folder && listing.of_records.contains(&name),
					entity,
					others,
					kind,
					name,
					inside,
					elsewhere,
				});
			};
			for (name, at) in listing.names {
				let mut shown_as = at.folders.into_iter();
				if let Some(first) = shown_as.next() {
					let one = (first, shown_as.collect(), Kind::Folder);
					add(one, name.clone(), false);
				}
				for (file, kind) in at.files {
					add((file, Vec::new(), kind), name.clone(), false);
				}
			}
			for (things, elsewhere) in [(listing.also, true), (listing.apart, false)] {
				for (entity, kind) in things {
					add(
						(entity, Vec::new(), kind),
						name_of(&state, entity)?,
						elsewhere,
					);
				}
			}
			Ok(open)
		})
	}

	/// The folders that a file, link, repository or folder of a space is in, each with its
	/// name, from the topmost down: none at the top. `None` if folders hold no such thing.
	///
	/// # Errors
	///
	/// Returns an error if the library has no such space, or the space cannot be read.
	pub fn folders_above(
		&self,
		space: SpaceId,
		entity: EntityId,
	) -> Result<Option<Vec<(EntityId, String)>>, NodeError> {
		let reading = self.reading_folders(space)?;
		self.space(space)?.stored.reading(|stored| {
			let state = read_once(stored.log().state());
			let folders = Folders::read(&state, space, &reading.changes)?;
			let entity = state.canonical(entity)?;
			if folders.kind(entity)?.is_none() {
				return Ok(None);
			}
			Ok(Some(way_of(&state, &folders, folders.home(entity)?)?))
		})
	}

	/// Where a file or a folder of a space is on this device's disk: its own place, or where a
	/// place that holds it has it, if it is there.
	///
	/// # Errors
	///
	/// Returns an error if the library has no such space, or its places cannot be read.
	pub fn on_disk(&self, space: SpaceId, entity: EntityId) -> Result<Option<PathBuf>, NodeError> {
		let entity = self.space(space)?.stored.log().state().canonical(entity)?;
		let mut places = self.places_here(space)?;
		if let Some(own) = places.remove(&entity) {
			return Ok(Some(own.directory).filter(|root| root.is_dir()));
		}
		if places.is_empty() {
			return Ok(None);
		}
		let index = self.index()?;
		let listings = Listings::apart(&self.apart());
		for (folder, kept) in places {
			if let Some(path) = index.path_of(folder, entity)?
				&& let Located::Here(at) = located_in(&listings, &kept.directory, &path)
			{
				return Ok(Some(at));
			}
		}
		Ok(None)
	}
}

/// The folders down to `folder`, itself last, each with its name; none for the top.
fn way_of<S: Statements, C: Changes>(
	state: &State<S>,
	folders: &Folders<'_, S, C>,
	folder: EntityId,
) -> Result<Vec<(EntityId, String)>, NodeError>
where
	C::Error: From<S::Error>,
	NodeError: From<S::Error> + From<C::Error>,
{
	(folders.way_to(folder).into_iter())
		.map(|folder| Ok((folder, name_of(state, folder)?)))
		.collect()
}

/// The name of something, in composed form; empty if it has none.
pub(super) fn name_of<S: Statements>(
	state: &State<S>,
	entity: EntityId,
) -> Result<String, NodeError>
where
	NodeError: From<S::Error>,
{
	let name = state.last_written(entity, &fields::NAME)?;
	let name = name.and_then(|name| name.value.as_name_text().map(str::to_owned));
	Ok(name.unwrap_or_default().nfc().collect())
}
