//! Where the folders that a place holds are on the disk, whatever the person did to them
//! there: which stayed, which were moved or renamed, which are gone, and which are new
//! ([technical design: places]). A folder that moved is told by the number that its file
//! system knows it by, or by its files, which turn up elsewhere under the same names. So a
//! renamed folder is one change, however much is in it.
//!
//! Three paths are told apart. The *held* path of something is the one that the space had for
//! it when the place last took something in, by which the index keeps it. Its path *on the
//! disk* differs once the person moved it, or a folder it is in. Its path *in the space*
//! differs once another device moved it.
//!
//! [technical design: places]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#151-places

use std::cell::{OnceCell, RefCell};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use nibkeep_base::{EntityId, Hash};
use nibkeep_store::{Save, Saved};

use super::Change;
use super::compare::PendingFolder;
use super::index::{Entry, HeldFolder, Version};
use super::own::Links;
use super::pace::Turn;
use super::state::{FolderState, joined, split};
use super::walk::{Found, FoundKind, Number, hash_found, hash_saved};

/// The hashes of files that were read, each once.
#[derive(Default)]
pub(super) struct Hashes<'a> {
	read: RefCell<BTreeMap<String, Result<Hash, String>>>,
	/// Whose turn they are read in, as [`walk::SavedFile`](super::walk::SavedFile) does, where
	/// programs save them meanwhile.
	saved: Option<Turn<'a>>,
	/// The last saves of files that were kept, by path, which tell the hash of what is still as
	/// it was then.
	kept: Option<&'a BTreeMap<String, Save>>,
}

impl<'a> Hashes<'a> {
	/// With none read yet: in the turn `saved`, of files that programs save meanwhile, whose
	/// last saves are `kept`.
	pub(super) fn new(saved: Option<Turn<'a>>, kept: &'a BTreeMap<String, Save>) -> Self {
		Self {
			read: RefCell::default(),
			saved,
			kept: Some(kept),
		}
	}

	/// The hash of the file found at a path, or why it cannot be read.
	pub(super) fn of(&self, path: &str, at: &Found) -> Result<Hash, String> {
		if let Some(known) = self.read.borrow().get(path) {
			return known.clone();
		}
		if let Some(save) = self.kept.and_then(|kept| kept.get(path))
			&& let Saved::File { content, .. } = save.saved
			&& super::saves::is_as_kept(save, at)
		{
			return Ok(content);
		}
		let hash = match self.saved {
			Some(turn) => hash_saved(at, turn),
			None => hash_found(at),
		};
		let hash = hash.map_err(|error| error.to_string());
		self.read.borrow_mut().insert(path.to_owned(), hash.clone());
		hash
	}

	/// The last save of the file at a path, if one was kept since a version was recorded there.
	pub(super) fn last_save(&self, path: &str) -> Option<&'a Save> {
		self.kept?.get(path)
	}

	/// How many files were read.
	pub(super) fn read(&self) -> usize {
		self.read.borrow().len()
	}
}

/// What a walk of a place found on the disk.
#[derive(Clone, Copy)]
pub(super) struct OnDisk<'a> {
	/// The folders it went into, by path, each with its full path.
	pub(super) folders: &'a BTreeMap<String, PathBuf>,
	pub(super) found: &'a BTreeMap<String, Found>,
	/// The links to folders with places of their own, which are among the folders.
	pub(super) links: &'a Links,
	/// Whether there is a folder at a path that the walk did not go into, as `.nibignore`
	/// names it or it cannot be read.
	pub(super) is_there: &'a dyn Fn(&str) -> bool,
	pub(super) hashes: &'a Hashes<'a>,
}

/// Files on the disk of one name, each with its path, by size, and the links of that name.
type Alike<'a> = BTreeMap<Option<u64>, Vec<(&'a str, &'a Found)>>;

/// What a held folder that is gone from its place is looked for by, if its number does not
/// tell: the files that it held.
struct ByFiles<'a> {
	entries: &'a BTreeMap<String, Entry>,
	there: OnDisk<'a>,
	/// The folders on the disk that the number of a held one tells.
	of_others: &'a BTreeSet<&'a str>,
	/// The files and links on the disk, each with its path, by name, then by a file's size;
	/// listed once a folder is looked for.
	alike: OnceCell<BTreeMap<&'a str, Alike<'a>>>,
}

impl<'a> ByFiles<'a> {
	/// The folder of `new` that the held one at `path` is now: one that has every file that it
	/// held, by the same names and with the same content. Where its file system gave it no
	/// number, half of them do, if they are half of what is there too: some files are often
	/// edited, added or deleted before the move is recorded. The one that has most of them
	/// goes first, then one of the same name.
	fn find(&self, (path, folder): (&str, &HeldFolder), new: &BTreeSet<String>) -> Option<String> {
		let within = format!("{path}/");
		let files: Vec<(&str, &Entry)> = (self.entries)
			.range(within.clone()..)
			.map_while(|(file, entry)| Some((file.strip_prefix(&within)?, entry)))
			.collect();
		if files.is_empty() {
			return None;
		}
		// How many of the files each new folder has.
		let mut kept: BTreeMap<&str, usize> = BTreeMap::new();
		for (file, entry) in &files {
			let size = matches!(entry.version, Version::File { .. }).then_some(entry.size);
			for &(there, found) in self.alike(split(file).1, size) {
				let folder = (there.strip_suffix(file)).and_then(|at| at.strip_suffix('/'));
				if let Some(at) = folder
					&& new.contains(at)
					&& !self.of_others.contains(at)
					&& holds_version(there, found, entry, self.there.hashes)
				{
					*kept.entry(at).or_default() += 1;
				}
			}
		}
		let name = split(path).1;
		kept.into_iter()
			.filter(|&(at, kept)| {
				let half = || kept * 2 >= files.len() && kept * 2 >= self.files_in(at);
				kept == files.len() || folder.number.is_none() && half()
			})
			.max_by_key(|&(at, kept)| (kept, split(at).1 == name, Reverse(at)))
			.map(|(at, _)| at.to_owned())
	}

	/// The files on the disk with a name and a size, or the links with a name.
	fn alike(&self, name: &str, size: Option<u64>) -> &[(&'a str, &'a Found)] {
		let alike = self.alike.get_or_init(|| {
			let mut alike: BTreeMap<&str, Alike<'_>> = BTreeMap::new();
			for (path, found) in self.there.found {
				let size = matches!(found.kind, FoundKind::File).then_some(found.size);
				let named = alike.entry(split(path).1).or_default();
				named.entry(size).or_default().push((path, found));
			}
			alike
		});
		(alike.get(name).and_then(|named| named.get(&size))).map_or(&[], Vec::as_slice)
	}

	/// How many files are in the folder at `at` on the disk, at any depth.
	fn files_in(&self, at: &str) -> usize {
		let within = format!("{at}/");
		(self.there.found.range(within.clone()..))
			.take_while(|(path, _)| path.starts_with(&within))
			.count()
	}
}

/// Where the folders that a place holds are on the disk.
#[derive(Clone, Debug, Default)]
pub(super) struct Layout {
	/// The folders that the place holds, by their held paths; the place's own at the empty one.
	pub(super) held: BTreeMap<String, HeldFolder>,
	/// Where each of them is on the disk, but those that are gone, by its held path.
	on_disk: BTreeMap<String, String>,
	/// The held path of each folder on the disk that the place holds.
	held_at: BTreeMap<String, String>,
	/// The folders on the disk that the place does not hold.
	pub(super) new: BTreeSet<String>,
}

impl Layout {
	/// Finds the folders `held` on the disk, as `there` tells what is there.
	pub(super) fn find(
		mut held: BTreeMap<String, HeldFolder>,
		entries: &BTreeMap<String, Entry>,
		there: OnDisk<'_>,
	) -> Self {
		let mut layout = Self {
			new: there.folders.keys().cloned().collect(),
			on_disk: BTreeMap::from([(String::new(), String::new())]),
			held_at: BTreeMap::from([(String::new(), String::new())]),
			held: BTreeMap::new(),
		};
		let is_there = |at: &String| there.folders.contains_key(at) || (there.is_there)(at);
		// The numbers of the folders on the disk are read only once one is missing from its
		// place: they tell too where a folder is that another one took the place of.
		let all_there = (held.keys()).all(|path| path.is_empty() || is_there(path));
		let mut by_number: BTreeMap<Number, &String> = BTreeMap::new();
		if !all_there {
			let numbers = there.folders.iter();
			by_number.extend(numbers.filter_map(|(path, at)| Some((Number::of(at)?, path))));
		}
		let numbered: BTreeMap<&String, &String> = (held.iter())
			.filter(|(path, _)| !path.is_empty())
			.filter_map(|(path, folder)| {
				let at = by_number.get(&folder.number?)?;
				Some((path, *at))
			})
			.collect();
		let of_others: BTreeSet<&str> = numbered.values().map(|at| at.as_str()).collect();
		let by_files = ByFiles {
			entries,
			there,
			of_others: &of_others,
			alike: OnceCell::new(),
		};
		// Each folder comes after the one it is in, and so is looked for where that one is.
		for (path, folder) in held.iter().filter(|(path, _)| !path.is_empty()) {
			let free = |at: &String| !layout.held_at.contains_key(at);
			let (parent, name) = split(path);
			let expected = layout.on_disk.get(parent).map(|at| joined(at, name));
			let at = (numbered.get(path).map(|at| (*at).clone()))
				.filter(free)
				.or_else(|| {
					expected
						.filter(|at| free(at) && !of_others.contains(at.as_str()) && is_there(at))
				})
				.or_else(|| by_files.find((path, folder), &layout.new));
			if let Some(at) = at {
				layout.new.remove(&at);
				layout.held_at.insert(at.clone(), path.clone());
				layout.on_disk.insert(path.clone(), at);
			}
		}
		for (path, at) in &layout.on_disk {
			if let Some(folder) = held.get_mut(path) {
				folder.leads_to = there.links.get(at).cloned();
			}
		}
		layout.held = held;
		layout
	}

	/// Takes the new folders where the space has one too as held, as another device made it
	/// there, or as the index was lost; and the folders that the space shows as one with a
	/// held one now. A folder where only a link to its own place would be is none of these.
	pub(super) fn adopt(
		&mut self,
		state: &FolderState,
		(folders, links): (&BTreeMap<String, PathBuf>, &Links),
	) {
		self.held
			.entry(String::new())
			.or_insert_with(|| HeldFolder {
				entities: Vec::new(),
				number: None,
				leads_to: None,
			});
		for (path, folder) in &mut self.held {
			let entities = state.folders.get(path);
			if let Some(entities) = entities
				&& (path.is_empty()
					|| entities
						.iter()
						.any(|entity| folder.entities.contains(entity)))
			{
				folder.entities.clone_from(entities);
			}
		}
		for at in std::mem::take(&mut self.new) {
			let in_space = self.space_path(state, &at);
			let leads_to = links.get(&at).cloned();
			let known = (state.folders.get(&in_space))
				.filter(|_| leads_to.is_some() || !state.linked.contains_key(&in_space));
			if let (Some(entities), Some(path)) = (known, self.held_path(&at)) {
				let folder = HeldFolder {
					entities: entities.clone(),
					number: folders.get(&at).and_then(|on_disk| Number::of(on_disk)),
					leads_to,
				};
				self.held.insert(path.clone(), folder);
				self.on_disk.insert(path.clone(), at.clone());
				self.held_at.insert(at, path);
			} else {
				self.new.insert(at);
			}
		}
	}

	/// The folders that are on the disk where the space has them now, and which the place holds
	/// at another path, each with that path and the space's: moves that this replica made
	/// before something cut it short, or that the person made here as another did elsewhere.
	pub(super) fn in_line(&self, state: &FolderState) -> Vec<(String, String)> {
		let mut found: Vec<(String, String)> = Vec::new();
		for (path, at) in &self.on_disk {
			let now = (self.held.get(path))
				.and_then(|folder| {
					folder
						.entities
						.iter()
						.find_map(|entity| state.folder_at.get(entity))
				})
				.filter(|now| *now != path && *now == at && !self.held.contains_key(*now));
			let inside = |(from, _): &(String, String)| is_within(path, from);
			if let Some(now) = now
				&& !found.iter().any(inside)
			{
				found.push((path.clone(), now.clone()));
			}
		}
		found
	}

	/// Where what is held at `path` is on the disk, a file or a folder, or would be if it were
	/// there: where the folder it is in went.
	pub(super) fn disk(&self, path: &str) -> String {
		if let Some(at) = self.on_disk.get(path) {
			return at.clone();
		}
		let (parent, name) = split(path);
		joined(&self.disk(parent), name)
	}

	/// The held path of what is at `at` on the disk, or would be there; `None` if it is in a
	/// folder that the place does not hold.
	pub(super) fn held_path(&self, at: &str) -> Option<String> {
		if let Some(path) = self.held_at.get(at) {
			return Some(path.clone());
		}
		let (parent, name) = split(at);
		self.held_at.get(parent).map(|path| joined(path, name))
	}

	/// The path that what is at `at` on the disk, a file or a folder, has in the space, or
	/// would have once the folders it is in are recorded.
	pub(super) fn space_path(&self, state: &FolderState, at: &str) -> String {
		if at.is_empty() {
			return String::new();
		}
		let (parent, name) = split(at);
		joined(&self.folder_in_space(state, parent), name)
	}

	/// The path in the space of what is at `at` on the disk, as [`Self::space_path`] tells it,
	/// but of a folder that the person moved, the one that the space has it at still.
	pub(super) fn folder_in_space(&self, state: &FolderState, at: &str) -> String {
		let there = self.held_at.get(at).and_then(|path| {
			let entities = &self.held.get(path)?.entities;
			entities
				.iter()
				.find_map(|entity| state.folder_at.get(entity))
		});
		match there {
			Some(path) => path.clone(),
			None => self.space_path(state, at),
		}
	}

	/// Where each folder of the space is on the disk, or would be, by its path in the space.
	pub(super) fn of_space(&self, state: &FolderState) -> BTreeMap<String, String> {
		let at_of: BTreeMap<EntityId, &String> = (self.on_disk.iter())
			.filter_map(|(held, at)| Some((self.held.get(held)?, at)))
			.flat_map(|(folder, at)| folder.entities.iter().map(move |entity| (*entity, at)))
			.collect();
		let mut places: BTreeMap<String, String> = BTreeMap::new();
		// Each folder comes after the one it is in.
		for (path, entities) in &state.folders {
			let held = entities.iter().find_map(|entity| at_of.get(entity));
			let at = match held {
				_ if path.is_empty() => String::new(),
				Some(at) => (*at).clone(),
				None => {
					let (parent, name) = split(path);
					joined(places.get(parent).map_or("", String::as_str), name)
				}
			};
			places.insert(path.clone(), at);
		}
		places
	}

	/// The held path of the folder at `at` on the disk, if the place holds it.
	pub(super) fn folder_at(&self, at: &str) -> Option<&String> {
		self.held_at.get(at)
	}

	/// The layout once what is at `from` on the disk, a file or a folder, went to `to`, in the
	/// place at `root`, and the folders on its way that are new to the space, for a commit to
	/// record.
	pub(super) fn once_moved(
		&self,
		state: &FolderState,
		root: &Path,
		(from, to): (&str, &str),
	) -> (Self, Vec<PendingFolder>) {
		let moved = [(from.to_owned(), to.to_owned())];
		let went = |at: &String| renamed(at, &moved);
		let mut layout = Self {
			held: self.held.clone(),
			on_disk: (self.on_disk.iter())
				.map(|(path, at)| (path.clone(), went(at)))
				.collect(),
			held_at: (self.held_at.iter())
				.map(|(at, path)| (went(at), path.clone()))
				.collect(),
			new: self.new.iter().map(went).collect(),
		};
		let mut folders = BTreeMap::new();
		let mut at = split(to).0;
		while !at.is_empty() {
			if !layout.held_at.contains_key(at) {
				folders.insert(at.to_owned(), root.join(at));
				layout.new.insert(at.to_owned());
			}
			at = split(at).0;
		}
		layout.adopt(state, (&folders, &Links::new()));
		let made = (folders.into_iter())
			.filter(|(at, _)| layout.new.contains(at))
			.map(|(path, on_disk)| PendingFolder {
				path,
				held: None,
				change: Change::New,
				stale: false,
				on_disk: Some(on_disk),
			})
			.collect();
		(layout, made)
	}

	/// Whether the folder held at `path` is on the disk.
	pub(super) fn is_there(&self, path: &str) -> bool {
		self.on_disk.contains_key(path)
	}

	/// The folders that the person moved or renamed, by their held paths, each with where it is
	/// on the disk; not those that went along in one.
	pub(super) fn moved(&self) -> Vec<(&str, &str)> {
		(self.on_disk.iter())
			.filter(|(path, at)| {
				let (parent, name) = split(path);
				!path.is_empty() && joined(&self.disk(parent), name) != **at
			})
			.map(|(path, at)| (path.as_str(), at.as_str()))
			.collect()
	}

	/// The first folder that the person moved from a path at or in the one at `path`, and none
	/// of the held paths `tried`: its held path, and where it is on the disk and was.
	pub(super) fn moved_from(
		&self,
		path: &str,
		tried: &BTreeSet<String>,
	) -> Option<(String, String, String)> {
		(self.moved().into_iter()).find_map(|(held, at)| {
			let (parent, name) = split(held);
			let was = joined(&self.disk(parent), name);
			let asked = path.is_empty() || is_at_or_within(&was, path);
			(asked && !tried.contains(held)).then(|| (held.to_owned(), at.to_owned(), was))
		})
	}

	/// The held paths of the folders that are gone from the disk.
	pub(super) fn gone(&self) -> impl Iterator<Item = &str> {
		(self.held.keys())
			.filter(|path| !path.is_empty() && !self.on_disk.contains_key(*path))
			.map(String::as_str)
	}

	/// The entity of the folder at `at` on the disk where new things go, if the place holds it.
	pub(super) fn entity_at(&self, at: &str) -> Option<EntityId> {
		let path = self.held_at.get(at)?;
		self.held.get(path)?.entities.first().copied()
	}

	/// The layout once the moves of the folders held at the paths `moved` were recorded, and
	/// the new folders `made`, by path on the disk, each with its entity: what the place holds
	/// then, with the held paths that changed, each with what it became, those that went along
	/// in another left out.
	pub(super) fn recorded(
		&self,
		moved: &BTreeSet<String>,
		made: &BTreeMap<String, HeldFolder>,
	) -> (Self, Vec<(String, String)>) {
		let after = Recorded {
			before: self,
			moved,
		};
		let mut layout = Self {
			new: (self.new.iter())
				.filter(|at| !made.contains_key(*at))
				.cloned()
				.collect(),
			..Self::default()
		};
		for (path, folder) in &self.held {
			let now = after.held(path);
			layout.held.insert(now.clone(), folder.clone());
			if let Some(at) = self.on_disk.get(path) {
				layout.on_disk.insert(now.clone(), at.clone());
				layout.held_at.insert(at.clone(), now);
			}
		}
		for (at, folder) in made {
			let now = after.on_disk(at);
			layout.held.insert(now.clone(), folder.clone());
			layout.on_disk.insert(now.clone(), at.clone());
			layout.held_at.insert(at.clone(), now);
		}
		let renamed = (moved.iter())
			.map(|path| (path.clone(), after.held(path)))
			.filter(|(path, now)| path != now)
			.collect();
		(layout, renamed)
	}

	/// Forgets the held folder at `path`, which is gone, and those that were in it.
	pub(super) fn forget(&mut self, path: &str) {
		self.held.retain(|held, _| !is_at_or_within(held, path));
		self.held_at.retain(|_, held| !is_at_or_within(held, path));
		self.on_disk.retain(|held, _| !is_at_or_within(held, path));
	}
}

/// The held paths of folders once some of their moves were recorded.
struct Recorded<'a> {
	before: &'a Layout,
	moved: &'a BTreeSet<String>,
}

impl Recorded<'_> {
	/// What the held path of a folder became.
	fn held(&self, path: &str) -> String {
		if path.is_empty() {
			return String::new();
		}
		if self.moved.contains(path)
			&& let Some(at) = self.before.on_disk.get(path)
		{
			let (parent, name) = split(at);
			return joined(&self.on_disk(parent), name);
		}
		let (parent, name) = split(path);
		joined(&self.held(parent), name)
	}

	/// The held path that a folder on the disk has then.
	fn on_disk(&self, at: &str) -> String {
		if let Some(path) = self.before.held_at.get(at) {
			return self.held(path);
		}
		let (parent, name) = split(at);
		joined(&self.on_disk(parent), name)
	}
}

/// Whether the file found at a path holds the version of an entry, reading it only if it has
/// the same size.
fn holds_version(path: &str, found: &Found, entry: &Entry, hashes: &Hashes<'_>) -> bool {
	match (&entry.version, &found.kind) {
		(Version::Link { target }, FoundKind::Link(there)) => target == there,
		(Version::File { content, .. }, FoundKind::File) => {
			found.size == entry.size && hashes.of(path, found).is_ok_and(|hash| hash == *content)
		}
		_ => false,
	}
}

/// Where what has the path `path` in the space is on the disk, or would be, a file or a
/// folder, as `folders` tells of the folders that the space has ([`Layout::of_space`]).
pub(super) fn on_disk(folders: &BTreeMap<String, String>, path: &str) -> String {
	if path.is_empty() {
		return String::new();
	}
	if let Some(at) = folders.get(path) {
		return at.clone();
	}
	let (folder, name) = split(path);
	joined(&on_disk(folders, folder), name)
}

/// Whether `path` is in the folder at `folder`, at any depth.
pub(super) fn is_within(path: &str, folder: &str) -> bool {
	folder.is_empty() && !path.is_empty()
		|| path
			.strip_prefix(folder)
			.is_some_and(|rest| rest.starts_with('/'))
}

/// Whether `path` is that of the folder at `folder`, or in it.
pub(super) fn is_at_or_within(path: &str, folder: &str) -> bool {
	path == folder || is_within(path, folder)
}

/// A path once the folders at the first path of each of `renamed` have the second: that of the
/// deepest of them that it is in.
pub(super) fn renamed(path: &str, renamed: &[(String, String)]) -> String {
	(renamed.iter())
		.filter(|(from, _)| is_at_or_within(path, from))
		.max_by_key(|(from, _)| from.len())
		.map_or_else(
			|| path.to_owned(),
			|(from, to)| format!("{to}{}", &path[from.len()..]),
		)
}
