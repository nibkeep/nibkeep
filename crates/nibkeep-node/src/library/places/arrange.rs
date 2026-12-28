//! Bringing the folders of a place to where the space has them now, before a pull writes any
//! file: folders that another device moved or renamed move here with all that is in them, also
//! what the space does not hold, and new ones are made ([technical design: places]).
//!
//! What the person did here and has not committed stays: a folder that they moved stays where
//! they put it, and only the path that the place holds it by changes. A folder that cannot go
//! where the space has it stays too, and the rest goes on without it.
//!
//! [technical design: places]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#151-places

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use super::MovedCopy;
use super::index::{Entry, HeldFolder};
use super::layout::{Layout, is_at_or_within, is_within, renamed};
use super::locate::{
	Blocked, Listings, Located, holds_git, located, located_in, place_for_new, respelled,
};
use super::own::{is_link_to, link_to};
use super::paths::fits_this_system;
use super::state::{FolderState, joined, split};
use super::walk::Number;
use super::write::{Place, aside_for, make_folder};
use crate::library::checkouts::sync_folder_of;
use crate::rename::rename_new;

/// What a place holds as a pull begins.
pub(super) struct Holding<'a> {
	pub(super) place: Place<'a>,
	/// What the space holds.
	pub(super) state: &'a FolderState,
	/// Where the folders that the place holds are on the disk.
	pub(super) layout: &'a Layout,
	/// The files and links that the place holds, by held path.
	pub(super) entries: &'a BTreeMap<String, Entry>,
	/// The files and links that the person moved, not committed, by held path, each with where
	/// it is on the disk.
	pub(super) moved_here: &'a BTreeMap<String, String>,
	/// The copies that NibKeep keeps there for other reasons, by path on the disk: what they
	/// are recorded by, so that no folder moves with one in it.
	pub(super) others: &'a BTreeSet<String>,
}

/// Where a folder of the space is in a place from now on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Seat {
	/// The path that the place holds it by.
	pub(super) held: String,
	/// Its path on the disk, or where it would be, of one that the person deleted.
	pub(super) disk: String,
}

/// The folders of a place, brought to where the space has them.
#[derive(Debug, Default)]
pub(super) struct Arranged {
	/// Where each folder of the space is, by its path there; none of those that cannot be in
	/// the place now, for a reason that `skipped` gives.
	pub(super) seats: BTreeMap<String, Seat>,
	/// The folders whose held paths changed, each with the new one, those that went along in
	/// another left out.
	pub(super) renamed: Vec<(String, String)>,
	/// The folders that moved on the disk, from where to where.
	pub(super) moved: Vec<(String, String)>,
	/// The folders made, by path on the disk.
	pub(super) made: Vec<String>,
	/// The links made to folders with places of their own, by path on the disk, each with where
	/// it leads.
	pub(super) linked: Vec<(String, PathBuf)>,
	/// The folders that stay as they are, or are not made, with why.
	pub(super) skipped: Vec<(String, String)>,
	/// The held folders that the space shows no more, or shows as one with another, by held
	/// path before, each with where it is on the disk: what a pull empties.
	pub(super) left: BTreeMap<String, String>,
	/// Where the held folders are on the disk now, by held path before.
	at: BTreeMap<String, String>,
	/// Where the files and links that the person moved are on the disk now, by held path
	/// before.
	files_at: BTreeMap<String, String>,
}

impl Arranged {
	/// The held path that a file or a folder has now, by the one it had before.
	pub(super) fn held(&self, before: &str) -> String {
		renamed(before, &self.renamed)
	}

	/// Where the copy of a file or a link is on the disk now, or would be, by its held path
	/// before.
	pub(super) fn disk(&self, before: &str) -> String {
		if let Some(at) = self.files_at.get(before) {
			return at.clone();
		}
		let (folder, name) = split(before);
		joined(&self.folder_disk(folder), name)
	}

	/// Where a held folder is on the disk now, or would be, by its held path before.
	fn folder_disk(&self, before: &str) -> String {
		if before.is_empty() {
			return String::new();
		}
		if let Some(at) = self.at.get(before) {
			return at.clone();
		}
		let (folder, name) = split(before);
		joined(&self.folder_disk(folder), name)
	}

	/// The folders that the place holds from now on, by held path: those of the space, and of
	/// those that it shows no more, the ones with a held file or link still in them, as
	/// `entries` tells by held path now.
	pub(super) fn folders(
		&self,
		(state, layout): (&FolderState, &Layout),
		(root, apart): (&Path, &[PathBuf]),
		entries: &BTreeSet<String>,
	) -> BTreeMap<String, HeldFolder> {
		let listings = Listings::apart(apart);
		let number = |at: &str| match located_in(&listings, root, at) {
			Located::Here(there) => Number::of(&there),
			Located::Absent | Located::Unknown(_) => None,
		};
		let mut folders = BTreeMap::new();
		let known: BTreeMap<&String, Option<Number>> = (layout.held.iter())
			.filter_map(|(held, folder)| Some((self.at.get(held)?, folder.number)))
			.collect();
		for (path, seat) in &self.seats {
			let Some(entities) = state.folders.get(path) else {
				continue;
			};
			let folder = HeldFolder {
				entities: entities.clone(),
				number: known
					.get(&seat.disk)
					.copied()
					.flatten()
					.or_else(|| number(&seat.disk)),
				leads_to: state.linked.get(path).cloned(),
			};
			folders.insert(seat.held.clone(), folder);
		}
		for before in self.left.keys() {
			let now = self.held(before);
			let within = format!("{now}/");
			let holds = (entries.range(within.clone()..).next())
				.is_some_and(|entry| entry.starts_with(&within));
			if holds
				&& !folders.contains_key(&now)
				&& let Some(folder) = layout.held.get(before)
			{
				// Of what another folder shows now, nothing is this one's any more.
				let shown = |entity: &nibkeep_base::EntityId| state.folder_at.contains_key(entity);
				let folder = HeldFolder {
					entities: (folder.entities.iter())
						.filter(|entity| !shown(entity))
						.copied()
						.collect(),
					number: folder.number,
					leads_to: None,
				};
				folders.insert(now, folder);
			}
		}
		folders
	}
}

/// What becomes of a folder of the space in the place.
enum Decided {
	/// It is here on the disk, or would be, of one that the person deleted; or nowhere.
	At(Option<String>),
	/// Another folder is where it goes, which this one waits for.
	Waits,
}

/// What is where a folder goes.
enum There {
	/// Nothing.
	Nothing,
	/// A folder that nothing keeps there, which it can be.
	Folder,
	/// A held folder that goes elsewhere, once where it goes is decided.
	Leaving,
	/// Something that stays, with why it cannot be there.
	Taken(String),
}

/// Bringing folders to where the space has them, step by step.
struct Arranging<'a> {
	holding: &'a Holding<'a>,
	arranged: Arranged,
	/// The held folder that each folder of the space is, by its path there.
	holder: BTreeMap<String, String>,
	/// The other way round.
	path_of: BTreeMap<String, String>,
	/// The held folders that the person moved.
	moved_here: BTreeSet<String>,
	/// The held folders that stay where they are, though the space has them elsewhere.
	stay: BTreeSet<String>,
	/// Where each folder of the space is on the disk, once that is decided.
	at: BTreeMap<String, Option<String>>,
}

/// The held folders that each folder of the space is in the place, by its path in the space:
/// of several that the space shows as one now, the one held there already, or else the one
/// where new things go, or else any.
fn holders(state: &FolderState, layout: &Layout) -> BTreeMap<String, String> {
	let mut by_entity = BTreeMap::new();
	for (held, folder) in &layout.held {
		for &entity in &folder.entities {
			by_entity.entry(entity).or_insert(held);
		}
	}
	let mut holders = BTreeMap::new();
	for (path, entities) in &state.folders {
		if path.is_empty() {
			continue;
		}
		let all = || {
			(entities.iter())
				.filter_map(|entity| by_entity.get(entity).copied())
				.filter(|held| !held.is_empty())
		};
		let there = |held: &&String| layout.is_there(held);
		let held = all()
			.find(|held| *held == path)
			.or_else(|| all().find(there))
			.or_else(|| all().next());
		if let Some(held) = held {
			holders.insert(path.clone(), held.clone());
		}
	}
	holders
}

/// The held folders that another device moved or renamed, each with its path in the space
/// now, which `holds` says hold something that must not move, such as a secret file, by the
/// held path of the folder, with a `/` at its end.
pub(super) fn guarded_moves(
	holding: &Holding<'_>,
	holds: &dyn Fn(&str) -> bool,
) -> Vec<(String, String)> {
	let (state, layout) = (holding.state, holding.layout);
	let holders = holders(state, layout);
	let moved_here: BTreeSet<&str> = layout.moved().into_iter().map(|(held, _)| held).collect();
	let mut moves = Vec::new();
	for (path, held) in &holders {
		let ((above, name), (was_in, was)) = (split(path), split(held));
		let same_folder = holders.get(above).map_or("", String::as_str) == was_in
			&& (above.is_empty() == was_in.is_empty());
		if (same_folder && name == was)
			|| moved_here.contains(held.as_str())
			|| !layout.is_there(held)
		{
			continue;
		}
		if holds(&format!("{held}/")) {
			moves.push((held.clone(), path.clone()));
		}
	}
	moves
}

/// Brings the folders of a place to where the space has them, but those held at the paths
/// `stay`, which stay where they are.
pub(super) fn arrange(holding: &Holding<'_>, stay: BTreeSet<String>) -> Arranged {
	let (state, layout) = (holding.state, holding.layout);
	let holder = holders(state, layout);
	let mut arranging = Arranging {
		holding,
		arranged: Arranged {
			at: (layout.held.keys())
				.filter(|held| layout.is_there(held))
				.map(|held| (held.clone(), layout.disk(held)))
				.collect(),
			files_at: holding.moved_here.clone(),
			..Arranged::default()
		},
		path_of: (holder.iter())
			.map(|(path, held)| (held.clone(), path.clone()))
			.collect(),
		holder,
		moved_here: (layout.moved().into_iter())
			.map(|(held, _)| held.to_owned())
			.collect(),
		stay,
		at: BTreeMap::from([(String::new(), Some(String::new()))]),
	};
	// Each folder comes after the one it is in.
	let mut waiting: Vec<&String> = (state.folders.keys())
		.filter(|path| !path.is_empty())
		.collect();
	while !waiting.is_empty() {
		let before = waiting.len();
		waiting.retain(|path| match arranging.decide(path) {
			Decided::At(at) => {
				arranging.at.insert((*path).clone(), at);
				false
			}
			Decided::Waits => true,
		});
		// Folders that go to each other's places: the first takes the folder that is there on
		// the disk, and their files go one by one.
		if waiting.len() == before {
			arranging.untangle(&waiting);
		}
	}
	arranging.finish()
}

impl Arranging<'_> {
	/// Decides where the folder of the space at `path` is on the disk, moving or making it.
	fn decide(&mut self, path: &str) -> Decided {
		let (above, name) = split(path);
		let above = match self.at.get(above) {
			None => return Decided::Waits,
			// What is in a folder that is nowhere is nowhere.
			Some(None) => return Decided::At(None),
			Some(Some(above)) => above.clone(),
		};
		let goes = joined(&above, name);
		let Some(held) = self.holder.get(path).cloned() else {
			return self.decide_new(path, goes);
		};
		// One that the person deleted: only the path it is held by may change.
		let Some(at) = self.arranged.at.get(&held).cloned() else {
			return Decided::At(Some(goes));
		};
		if at == goes || self.moved_here.contains(&held) || self.stay.contains(&held) {
			return Decided::At(Some(at));
		}
		match self.there(&goes, Some(&at)) {
			There::Nothing => match self.go(&at, &goes) {
				Ok(()) => return Decided::At(Some(goes)),
				Err(why) => self.arranged.skipped.push((format!("{at}/"), why)),
			},
			There::Folder if self.holding.state.linked.contains_key(path) => {
				let why = "a folder is in its place".to_owned();
				self.arranged.skipped.push((format!("{at}/"), why));
			}
			There::Folder => {
				// Its files go there one by one.
				self.let_go(path);
				return Decided::At(Some(goes));
			}
			There::Leaving => return Decided::Waits,
			There::Taken(why) => self.arranged.skipped.push((format!("{at}/"), why)),
		}
		self.stay.insert(held);
		Decided::At(Some(at))
	}

	/// Decides where the folder of the space at `path`, which the place does not hold, is: it
	/// goes to `goes`, as a link if it has a place of its own.
	fn decide_new(&mut self, path: &str, goes: String) -> Decided {
		let place = self.holding.place;
		let own = self.holding.state.linked.get(path);
		let why = match self.there(&goes, None) {
			There::Taken(_) if own.is_some_and(|own| is_link_to(place, &goes, own)) => {
				return Decided::At(Some(goes));
			}
			There::Folder if own.is_some() => "a folder is in its place".to_owned(),
			There::Folder => return Decided::At(Some(goes)),
			There::Leaving => return Decided::Waits,
			There::Taken(why) => why,
			There::Nothing if let Some(own) = own => match link_to(place, &goes, own) {
				Ok(()) => {
					self.arranged.linked.push((goes.clone(), own.clone()));
					return Decided::At(Some(goes));
				}
				Err(why) => why,
			},
			There::Nothing => match make_folder(self.holding.place, &goes) {
				Ok(()) => {
					self.arranged.made.push(goes.clone());
					return Decided::At(Some(goes));
				}
				Err(why) => why,
			},
		};
		self.arranged.skipped.push((format!("{goes}/"), why));
		Decided::At(None)
	}

	/// What is at `goes` on the disk, where a folder goes, which is at `from` if it is there.
	fn there(&self, goes: &str, from: Option<&str>) -> There {
		let place = self.holding.place;
		let taken = |why: &str| There::Taken(why.to_owned());
		if !fits_this_system(split(goes).1) {
			return taken("this system cannot write its name");
		}
		if from.is_some_and(|from| is_within(goes, from)) {
			return taken("the folder that it goes into is in it here");
		}
		let on_disk = match located(place.root, goes, place.apart) {
			Located::Here(on_disk) => on_disk,
			Located::Unknown(why) => return There::Taken(why),
			Located::Absent => {
				let only_spelled = from
					.is_some_and(|from| respelled(place.root, (from, goes), place.apart).is_some());
				return match place_for_new(place.root, goes, place.apart) {
					_ if only_spelled => There::Nothing,
					Ok(_) => There::Nothing,
					Err(Blocked::Taken) => taken(IN_ITS_PLACE),
					Err(Blocked::Unsafe) => taken("its way goes through a link"),
				};
			}
		};
		if !fs::symlink_metadata(&on_disk).is_ok_and(|metadata| metadata.is_dir()) {
			return self.file_there(goes, &on_disk);
		}
		if holds_git(&Listings::apart(place.apart), &on_disk) {
			return taken("a Git repository is in its place");
		}
		let there = (self.arranged.at.iter()).find(|(_, at)| *at == goes);
		// One that the space has no more, or that nobody holds, it can be.
		let Some((there, path)) = there.and_then(|(held, _)| Some((held, self.path_of.get(held)?)))
		else {
			return There::Folder;
		};
		if self.at.contains_key(path)
			|| self.moved_here.contains(there)
			|| self.stay.contains(there)
		{
			return taken("another folder is in its place");
		}
		There::Leaving
	}

	/// Clears the way for a folder from the file at `goes`: a copy whose file the space has
	/// elsewhere now, which goes there later, and is put aside until then.
	fn file_there(&self, goes: &str, on_disk: &Path) -> There {
		let holding = self.holding;
		let entry = (holding.entries.iter()).find(|(held, _)| self.arranged.disk(held) == goes);
		let leaves = entry.is_some_and(|(held, entry)| {
			holding.state.by_entity.contains_key(&entry.entity)
				&& !holding.state.is_secret(entry.entity)
				&& !super::secrecy::is_nibsecret(held)
				&& !holding.moved_here.contains_key(held)
		});
		let aside = aside_for(&on_disk.with_file_name(split(goes).1));
		if leaves && rename_new(on_disk, &aside).is_ok() {
			sync_folder_of(on_disk);
			return There::Nothing;
		}
		There::Taken("a file is in its place".to_owned())
	}

	/// Moves the folder at `from` on the disk to `to`, with all that is in it.
	fn go(&mut self, from: &str, to: &str) -> Result<(), String> {
		let place = self.holding.place;
		if self
			.holding
			.others
			.iter()
			.any(|other| is_at_or_within(other, from))
		{
			return Err("it holds other copies that NibKeep keeps there".to_owned());
		}
		let Located::Here(source) = located(place.root, from, place.apart) else {
			return Err("it cannot be found on the disk".to_owned());
		};
		MovedCopy::moved(place.root, source, (from, to), place.apart)
			.map_err(|error| error.to_string())?;
		let went = [(from.to_owned(), to.to_owned())];
		let all = (self.arranged.at.values_mut())
			.chain(self.arranged.files_at.values_mut())
			.chain(self.at.values_mut().flatten());
		for at in all {
			*at = renamed(at, &went);
		}
		self.arranged.moved.push((from.to_owned(), to.to_owned()));
		Ok(())
	}

	/// Holds the folder of the space at `path` apart from the held one that it was: what is in
	/// that one goes to it one by one.
	fn let_go(&mut self, path: &str) {
		if let Some(held) = self.holder.remove(path) {
			self.path_of.remove(&held);
		}
	}

	/// Lets go of the first of the folders `waiting` for each other, and of the one in its
	/// place.
	fn untangle(&mut self, waiting: &[&String]) {
		let first = waiting.iter().find_map(|path| {
			let (above, name) = split(path);
			let above = self.at.get(above)?.as_ref()?;
			Some((*path, joined(above, name)))
		});
		let Some((path, goes)) = first else {
			// None can be: each folder comes after the one it is in.
			for path in waiting {
				self.at.insert((*path).clone(), None);
			}
			return;
		};
		let there = (self.arranged.at.iter())
			.find(|(held, at)| **at == goes && self.path_of.contains_key(*held))
			.and_then(|(held, _)| self.path_of.get(held).cloned());
		self.let_go(path);
		if let Some(there) = there {
			self.let_go(&there);
		}
	}

	/// The folders as they are now, with the paths that the place holds them by.
	fn finish(self) -> Arranged {
		let Self {
			holding,
			mut arranged,
			holder,
			path_of,
			stay,
			at,
			..
		} = self;
		let held = held_paths(holding.layout, (&holder, &stay), &at);
		for (before, now) in &held.folders {
			let (above, name) = split(before);
			let along = joined(held.folders.get(above).map_or("", String::as_str), name);
			if *now != along {
				arranged.renamed.push((before.clone(), now.clone()));
			}
		}
		for (path, at) in at {
			let Some(disk) = at else {
				continue;
			};
			if let Some(held) = held.seats.get(&path).cloned() {
				arranged.seats.insert(path, Seat { held, disk });
			} else {
				let why = "a folder that stays where it is has its path".to_owned();
				arranged.skipped.push((format!("{path}/"), why));
			}
		}
		arranged.left = (arranged.at.iter())
			.filter(|(held, _)| !held.is_empty() && !path_of.contains_key(*held))
			.map(|(held, at)| (held.clone(), at.clone()))
			.collect();
		arranged
	}
}

/// Why something cannot go where something else is.
const IN_ITS_PLACE: &str = "something is in its place";

/// A folder that a place holds from now on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Node<'a> {
	/// The place's own.
	Top,
	/// One that it held before, by its held path then.
	Held(&'a str),
	/// One of the space that it did not hold, by its path there.
	New(&'a str),
}

/// The folder that each folder is in, and its name.
type Places<'a> = BTreeMap<Node<'a>, (Node<'a>, &'a str)>;

/// Which folder one of the space, at `path` there, is.
fn node_of<'a>(holder: &'a BTreeMap<String, String>, path: &'a str) -> Node<'a> {
	match holder.get(path) {
		_ if path.is_empty() => Node::Top,
		Some(held) => Node::Held(held),
		None => Node::New(path),
	}
}

/// The folder that one held at `held` was in, and its name.
fn had(held: &str) -> (Node<'_>, &str) {
	let (above, name) = split(held);
	let above = if above.is_empty() {
		Node::Top
	} else {
		Node::Held(above)
	};
	(above, name)
}

/// The path of a folder; `None` for one that is in itself, as where a folder that stays is in
/// one that went into it, or that has no place.
fn path_of(places: &Places<'_>, node: Node<'_>) -> Option<String> {
	let mut names = Vec::new();
	let mut next = node;
	while next != Node::Top {
		let &(above, name) = places.get(&next)?;
		names.push(name);
		if names.len() > places.len() {
			return None;
		}
		next = above;
	}
	names.reverse();
	Some(names.join("/"))
}

/// The paths that a place holds its folders by from now on.
struct HeldPaths {
	/// Of the folders it held before, by their held paths then.
	folders: BTreeMap<String, String>,
	/// Of the folders of the space, by their paths there.
	seats: BTreeMap<String, String>,
}

/// The paths that a place holds its folders by from now on: each has the name and the folder
/// that the space gives it, but those that `stay`, and any that would then share its path with
/// one of these, which keep what they had. `holder` tells which held folder one of the space
/// is, and `at` which of the space are in the place.
fn held_paths(
	layout: &Layout,
	(holder, stay): (&BTreeMap<String, String>, &BTreeSet<String>),
	at: &BTreeMap<String, Option<String>>,
) -> HeldPaths {
	let mut places: Places<'_> = (layout.held.keys())
		.filter(|held| !held.is_empty())
		.map(|held| (Node::Held(held), had(held)))
		.collect();
	// Those of the space, whose paths nothing else may have; the others are on their way out.
	let mut shown: BTreeSet<Node<'_>> = BTreeSet::new();
	for (path, at) in at {
		if path.is_empty() || at.is_none() {
			continue;
		}
		let this = node_of(holder, path);
		shown.insert(this);
		if let Node::Held(held) = this
			&& stay.contains(held)
		{
			continue;
		}
		let (above, name) = split(path);
		places.insert(this, (node_of(holder, above), name));
	}
	let changed = |places: &Places<'_>, node: Node<'_>| match node {
		Node::Held(held) => places.get(&node).is_some_and(|place| *place != had(held)),
		Node::New(_) => true,
		Node::Top => false,
	};
	loop {
		let mut taken: BTreeMap<String, Node<'_>> = BTreeMap::new();
		let mut clash = None;
		let mut paths: Vec<(Option<String>, Node<'_>)> = (shown.iter())
			.filter(|node| places.contains_key(*node))
			.map(|&node| (path_of(&places, node), node))
			.collect();
		// The shallowest first, so that what clashes is itself what went there.
		paths.sort_by_key(|(path, _)| path.as_ref().map(|path| path.matches('/').count()));
		for (path, node) in paths {
			let Some(path) = path else {
				if changed(&places, node) {
					clash = Some(node);
					break;
				}
				continue;
			};
			if let Some(&other) = taken.get(&path) {
				clash = Some(if changed(&places, node) { node } else { other });
				break;
			}
			taken.insert(path, node);
		}
		match clash {
			// It keeps the path it had.
			Some(node @ Node::Held(held)) if changed(&places, node) => {
				places.insert(node, had(held));
			}
			Some(node) => {
				places.remove(&node);
			}
			None => break,
		}
	}
	let folders = (layout.held.keys())
		.filter(|held| !held.is_empty())
		.map(|held| {
			let now = path_of(&places, Node::Held(held));
			(held.clone(), now.unwrap_or_else(|| held.clone()))
		})
		.collect();
	let seats = (at.keys())
		.filter_map(|path| {
			if path.is_empty() {
				return Some((String::new(), String::new()));
			}
			let node = node_of(holder, path);
			let held = path_of(&places, node).filter(|_| shown.contains(&node))?;
			Some((path.clone(), held))
		})
		.collect();
	HeldPaths { folders, seats }
}
