//! Folders of a place that have places of their own on this device. Such a folder is on the
//! disk once, in its own place, and the place that it is in has a link to that one in its stead
//! ([technical design: places]): what is in it is recorded from its own place, and written
//! there. The link itself is no file of the space. It is a seat of the folder, as its copy would
//! be, so moving or renaming the link moves or renames the folder.
//!
//! [technical design: places]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#151-places

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use nibkeep_base::{EntityId, SpaceId};
use unicode_normalization::UnicodeNormalization as _;

use super::compare::Compared;
use super::index::{Entry, HeldFolder, Index, Taking, Version};
use super::layout::{Layout, is_at_or_within, is_within};
use super::locate::{Listings, Located, located, located_in};
use super::state::{FolderState, joined};
use super::update::Updated;
use super::walk::{Found, FoundKind, look};
use super::write::{Place, copy_version, make_at, same_version, still_the_copy};
use crate::NodeError;
use crate::library::Library;
use crate::library::checkouts::{sync_folder_of, temporary_for};
use crate::library::files::plain;

/// The folders of a space that have places of their own on this device, as another place of the
/// space has to know them.
#[derive(Clone, Debug, Default)]
pub(super) struct OwnPlaces {
	/// The other place.
	root: PathBuf,
	/// Where NibKeep never writes.
	apart: Vec<PathBuf>,
	places: BTreeMap<EntityId, OwnPlace>,
}

#[derive(Clone, Debug)]
struct OwnPlace {
	root: PathBuf,
	/// Whether the other place holds a copy of the folder still, from before this one was made.
	is_copied: bool,
	/// Whether the other place holds the folder at all, as a copy or as a link.
	is_held: bool,
}

/// They are the same to a place that has the same folders as copies, and links to the same
/// places for the others, whether made yet or not.
impl PartialEq for OwnPlaces {
	fn eq(&self, other: &Self) -> bool {
		self.places.len() == other.places.len()
			&& (self.places.iter().zip(&other.places)).all(|((a, one), (b, other))| {
				a == b && one.root == other.root && one.is_copied == other.is_copied
			})
	}
}

impl Eq for OwnPlaces {}

impl OwnPlaces {
	/// Of the folders `there`, which the space shows as one at `path` in the place, the first
	/// with a place of its own: where that is, and whether the place has a link to it there, or
	/// is to have one, rather than a copy.
	pub(super) fn at(&self, path: &str, there: &[EntityId]) -> Option<(&Path, bool)> {
		let own = there.iter().find_map(|folder| self.places.get(folder))?;
		let is_copied = own.is_copied || !own.is_held && is_folder(&self.root, path, &self.apart);
		Some((&own.root, !is_copied))
	}
}

/// Whether there is a folder at a path of a place, and no link to one.
fn is_folder(root: &Path, path: &str, apart: &[PathBuf]) -> bool {
	matches!(located(root, path, apart), Located::Here(at)
		if fs::symlink_metadata(&at).is_ok_and(|metadata| metadata.is_dir()))
}

/// The links of a place to folders of it that have places of their own, by path on the disk,
/// each with where it leads.
pub(super) type Links = BTreeMap<String, PathBuf>;

/// Takes the links that a place at `root` has to folders of it with places of their own out of
/// what a walk `found`: they are the seats of those folders, and join `folders`. One that the
/// walk left out, as a `.nibignore` names it, is looked for where the place holds it.
pub(super) fn take_links(
	(root, listings): (&Path, &Listings),
	(state, held): (&FolderState, &BTreeMap<String, HeldFolder>),
	(found, folders): (&mut BTreeMap<String, Found>, &mut BTreeMap<String, PathBuf>),
) -> Links {
	let mut links = Links::new();
	let known = || {
		held.iter()
			.filter_map(|(path, at)| Some((path, at.leads_to.as_ref()?)))
	};
	let targets: BTreeSet<&Path> = (state.linked.values().chain(state.leaving.values()))
		.chain(known().map(|(_, to)| to))
		.map(PathBuf::as_path)
		.collect();
	if targets.is_empty() {
		return links;
	}
	found.retain(|path, at| {
		if !matches!(at.kind, FoundKind::Link(_)) {
			return true;
		}
		match leads_to(&at.on_disk).filter(|to| targets.contains(to.as_path())) {
			Some(to) => {
				folders.insert(path.clone(), at.on_disk.clone());
				links.insert(path.clone(), to);
				false
			}
			None => true,
		}
	});
	for (path, to) in known() {
		if !links.contains_key(path)
			&& let Located::Here(on_disk) = located_in(listings, root, path)
			&& leads_to(&on_disk).is_some_and(|there| there == *to)
		{
			folders.insert(path.clone(), on_disk);
			links.insert(path.clone(), to.clone());
		}
	}
	links
}

/// Leaves out of what a walk found what no commit takes, as it is where only a link to a
/// folder's own place would be: a second link to one, and a folder where the link goes.
pub(super) fn leave_out_beside_links(
	(state, links): (&FolderState, &Links),
	places: &BTreeMap<String, String>,
	found: &mut BTreeMap<String, Found>,
	compared: &mut Compared,
) {
	for (at, to) in links {
		compared.folders.remove(at);
		if compared.layout.folder_at(at).is_none() {
			compared.layout.new.remove(at);
			let why = format!(
				"a link to {}, the place of a folder in this one",
				to.display()
			);
			compared.skipped.push((at.clone(), why));
		}
	}
	for (path, to) in &state.linked {
		let Some(at) = places.get(path) else {
			continue;
		};
		if links.contains_key(at) || !compared.folders.contains_key(at) {
			continue;
		}
		found.retain(|path, _| !is_at_or_within(path, at));
		(compared.folders).retain(|path, _| !is_at_or_within(path, at));
		(compared.layout.new).retain(|path| !is_at_or_within(path, at));
		(compared.repositories).retain(|path| !is_at_or_within(path, at));
		let why = format!("its folder has a place of its own, {}", to.display());
		compared.skipped.push((format!("{at}/"), why));
	}
}

/// Where a link leads; `None` for what is no link.
pub(super) fn leads_to(on_disk: &Path) -> Option<PathBuf> {
	fs::read_link(on_disk).ok().map(plain)
}

/// Whether there is a link to the folder `to` at `path` of a place.
pub(super) fn is_link_to(place: Place<'_>, path: &str, to: &Path) -> bool {
	matches!(located(place.root, path, place.apart), Located::Here(at)
		if leads_to(&at).is_some_and(|there| there == to))
}

/// Makes a link at `path` of a place, where nothing is, to the folder `to`.
pub(super) fn link_to(place: Place<'_>, path: &str, to: &Path) -> Result<(), String> {
	make_at(place, path, |target| link_folder(target, to))
}

/// Makes a link to a folder: on Windows a junction, which needs no right that a user lacks.
fn link_folder(at: &Path, to: &Path) -> io::Result<()> {
	#[cfg(unix)]
	{
		std::os::unix::fs::symlink(to, at)
	}
	#[cfg(windows)]
	{
		nibkeep_drives::link_to_folder(at, to)
	}
	#[cfg(not(any(unix, windows)))]
	{
		let _ = (at, to);
		Err(io::ErrorKind::Unsupported.into())
	}
}

/// Whether a link to the folder `to` can be made beside `at`: makes one and removes it.
fn try_link(at: &Path, to: &Path) -> io::Result<()> {
	let tried = temporary_for(at, "tree");
	link_folder(&tried, to)?;
	remove_link(&tried)
}

/// Removes a link to a folder, and never what is behind it.
fn remove_link(at: &Path) -> io::Result<()> {
	// A link is no empty folder, but Windows removes the one that a junction is as one.
	if cfg!(windows) {
		fs::remove_dir(at).or_else(|_| fs::remove_file(at))
	} else {
		fs::remove_file(at)
	}
}

/// Removes the link to a folder at `path` of a place, if it still leads to `to`, and never what
/// is behind it: whether nothing is there now.
pub(super) fn unlink(place: Place<'_>, path: &str, to: &Path) -> Result<bool, String> {
	let on_disk = match located(place.root, path, place.apart) {
		Located::Here(on_disk) => on_disk,
		Located::Absent => return Ok(true),
		Located::Unknown(why) => return Err(why),
	};
	if leads_to(&on_disk).is_none_or(|there| there != to) {
		return Ok(false);
	}
	remove_link(&on_disk).map_err(|error| error.to_string())?;
	sync_folder_of(&on_disk);
	Ok(true)
}

impl Library {
	/// The folders of a space that have places of their own on this device, as the place of
	/// `folder` has to know them, at `root` if it is not recorded yet.
	pub(super) fn own_places(
		&self,
		space: SpaceId,
		(folder, root): (EntityId, Option<&Path>),
		index: Option<&Index>,
	) -> Result<OwnPlaces, NodeError> {
		let mut others = self.roots_here(space)?;
		let recorded = others.remove(&folder);
		let Some(root) = root.map(Path::to_path_buf).or(recorded) else {
			return Ok(OwnPlaces::default());
		};
		if others.is_empty() {
			return Ok(OwnPlaces::default());
		}
		let apart = self.apart();
		let held = match index {
			Some(index) => index.folders(folder)?,
			None => BTreeMap::new(),
		};
		let places = (others.into_iter())
			.map(|(other, own)| {
				let held = held.iter().find(|(_, held)| held.entities.contains(&other));
				let is_copied = held.is_some_and(|(path, held)| {
					held.leads_to.is_none() || is_folder(&root, path, &apart)
				});
				let own = OwnPlace {
					root: own,
					is_copied,
					is_held: held.is_some(),
				};
				(other, own)
			})
			.collect();
		Ok(OwnPlaces {
			root,
			apart,
			places,
		})
	}

	/// Has a place hold links to the folders in it that have places of their own now, once it
	/// holds nothing of them that is not recorded, and no links to those that have none any
	/// more, or another. What stays as it is joins `kept`, with why. Returns whether the place
	/// is to be read again, as it holds something else than it did for `state`.
	pub(super) fn turn_links(
		&self,
		space: SpaceId,
		(folder, root, index): (EntityId, &Path, &Index),
		(state, layout): (&FolderState, &Layout),
		updated: &mut Updated,
	) -> Result<bool, NodeError> {
		let apart = self.apart();
		let place = Place {
			root,
			apart: &apart,
		};
		let places = layout.of_space(state);
		let mut turned = false;
		for (path, to) in &state.leaving {
			let at = places.get(path).unwrap_or(path);
			if !is_folder(root, at, &apart) {
				continue;
			}
			let copy = Copied {
				at,
				held: layout.held_path(at).unwrap_or_else(|| at.clone()),
				to,
			};
			match self.turn_into_link(space, (folder, place, index), layout, &copy)? {
				Ok(()) => {
					updated.linked.push((at.clone(), to.clone()));
					turned = true;
				}
				Err(why) => {
					let why = format!(
						"its folder has a place of its own now, {}, and a link comes here once \
						 nothing is left in this copy that is not recorded: {why}",
						to.display()
					);
					updated.kept.push((format!("{at}/"), why));
				}
			}
		}
		for (held, link) in &layout.held {
			let Some(to) = &link.leads_to else {
				continue;
			};
			let now = (link.entities.iter()).find_map(|entity| state.folder_at.get(entity));
			// One whose folder went elsewhere goes with what went.
			if now.is_none_or(|now| state.linked.get(now) == Some(to)) {
				continue;
			}
			match unlink(place, &layout.disk(held), to) {
				Ok(_) => {
					index.forget_folder(folder, held)?;
					turned = true;
				}
				Err(why) => updated
					.skipped
					.push((format!("{}/", layout.disk(held)), why)),
			}
		}
		let own_places = self.own_places(space, (folder, Some(root)), Some(index))?;
		Ok(turned || own_places != state.own_places)
	}

	/// Puts a link in the stead of a folder's copy, if that holds only what is recorded and can
	/// be read without it, or says why not.
	fn turn_into_link(
		&self,
		space: SpaceId,
		(folder, place, index): (EntityId, Place<'_>, &Index),
		layout: &Layout,
		copy: &Copied<'_>,
	) -> Result<Result<(), String>, NodeError> {
		let Located::Here(on_disk) = located(place.root, copy.at, place.apart) else {
			return Ok(Err("it cannot be found on the disk".to_owned()));
		};
		let entries = index.entries(folder)?;
		let within = |path: &String| is_within(path, &copy.held);
		if let Some(path) = index.conflicts(folder)?.into_keys().find(within) {
			return Ok(Err(format!("{path} has a conflict to settle")));
		}
		let mut all = Whole {
			layout,
			entries: &entries,
			files: Vec::new(),
			folders: Vec::new(),
		};
		if let Err(why) = all.take(&on_disk, copy.at) {
			return Ok(Err(why));
		}
		let open = self.space(space)?;
		// What looks edited is read first.
		let looks_as_held = |(path, found): &(String, Found)| {
			let entry = &entries[path];
			found.modified == entry.modified && found.size == entry.size
		};
		all.files.sort_by_key(looks_as_held);
		for (path, found) in &all.files {
			let entry = &entries[path];
			let is_recorded = copy_version(found)
				.is_some_and(|holds| same_version(found, &holds, &entry.version));
			if !is_recorded {
				return Ok(Err(format!("{path} has edits that are not recorded")));
			}
			if let Version::File { content, .. } = &entry.version
				&& entry.parts.is_empty()
				&& !open.holds(content)?
			{
				return Ok(Err(format!("the content of {path} is nowhere else here")));
			}
		}
		// Before anything goes: not every file system, nor every share, has such links.
		if let Err(error) = try_link(&on_disk, copy.to) {
			return Ok(Err(format!("no link can be made there: {error}")));
		}
		let mut removed: Vec<String> = Vec::new();
		let mut emptied = Ok(());
		for (path, found) in &all.files {
			// Deleted only if it is still the file read, as a save made meanwhile replaces it.
			emptied = if still_the_copy(found) {
				fs::remove_file(&found.on_disk).map_err(|error| error.to_string())
			} else {
				Err("it changed meanwhile".to_owned())
			};
			if let Err(why) = &emptied {
				emptied = Err(format!("{path}: {why}"));
				break;
			}
			removed.push(path.clone());
		}
		index.change(folder, &removed, &[])?;
		if emptied.is_err() {
			return Ok(emptied);
		}
		// The innermost first.
		for folder in all.folders.iter().rev().chain([&on_disk]) {
			if let Err(error) = fs::remove_dir(folder) {
				return Ok(Err(format!("{}: {error}", folder.display())));
			}
		}
		sync_folder_of(&on_disk);
		// What it held and is gone already, as the person deleted it here, goes with the rest.
		let gone: Vec<String> = entries.into_keys().filter(|path| within(path)).collect();
		let gone_repositories: Vec<String> = (index.repositories(folder)?.into_keys())
			.filter(|path| within(path))
			.collect();
		index.forget_repositories(folder, &gone_repositories)?;
		let mut folders = layout.held.clone();
		folders.retain(|path, _| !is_at_or_within(path, &copy.held));
		index.take(
			folder,
			&Taking {
				removed: &gone,
				folders: Some(&folders),
				..Taking::default()
			},
		)?;
		Ok(link_to(place, copy.at, copy.to))
	}
}

/// A place's copy of a folder that has a place of its own.
struct Copied<'a> {
	/// Where it is on the disk.
	at: &'a String,
	/// The path that the place holds it by.
	held: String,
	/// The folder's own place.
	to: &'a Path,
}

/// All that is in a folder on the disk, as long as the place holds it so.
struct Whole<'a> {
	layout: &'a Layout,
	entries: &'a BTreeMap<String, Entry>,
	/// The files and links, by held path.
	files: Vec<(String, Found)>,
	/// The folders in it, each after the one it is in.
	folders: Vec<PathBuf>,
}

impl Whole<'_> {
	/// Takes in what is in the folder `on_disk`, at the path `at` of the place, or says what
	/// of it is not recorded.
	fn take(&mut self, on_disk: &Path, at: &str) -> Result<(), String> {
		let unreadable = |error: io::Error| format!("{at}: {error}");
		for entry in fs::read_dir(on_disk).map_err(unreadable)? {
			let on_disk = entry.map_err(unreadable)?.path();
			let name = on_disk.file_name().and_then(|name| name.to_str());
			let Some(name) = name else {
				return Err(format!("{at} holds something without a name in Unicode"));
			};
			let path = joined(at, &name.nfc().collect::<String>());
			let metadata = fs::symlink_metadata(&on_disk).map_err(unreadable)?;
			if metadata.is_dir() {
				if self.layout.folder_at(&path).is_none() {
					return Err(format!("{path}/ is not recorded"));
				}
				self.folders.push(on_disk.clone());
				self.take(&on_disk, &path)?;
				continue;
			}
			let held = self.layout.held_path(&path);
			let Some(held) = held.filter(|held| self.entries.contains_key(held)) else {
				return Err(format!("{path} is not recorded"));
			};
			let found = look(&on_disk).map_err(|why| format!("{path}: {why}"))?;
			self.files.push((held, found));
		}
		Ok(())
	}
}
