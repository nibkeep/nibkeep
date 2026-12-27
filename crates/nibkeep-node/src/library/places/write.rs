//! Writing copies: a folder of the space into a folder on the disk, as it is, at a revision or
//! as of a moment; an older version or a deleted file into the copy; and what undoes a
//! revision, merged three ways with what came later. Writing never follows a link, never
//! writes outside the place or into `.nib`, a `.git` or the library's own folder, and never
//! loses a copy's edits that are not committed: a restore keeps them beside the copy, and
//! nothing else writes over them ([technical design: places by commits]).
//!
//! [technical design: places by commits]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#155-places-by-commits

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use nibkeep_base::{EntityId, SpaceId, StatementId};
use nibkeep_crypto::rand_core::CryptoRng;

use super::Change;
use super::branches::{Clashed, Merge, Piece, merge};
use super::history::{FolderPoint, READ_LIMIT};
use super::index::{
	Arrivals, Entry, HeldFolder, Index, Taken as TakenIn, Taking, Unsettled, Version,
};
use super::layout::{Layout, is_at_or_within, is_within, on_disk, renamed};
use super::locate::{
	Blocked, Located, goes_through_folders, located, place_for_new, places_for_new,
};
use super::own::{is_link_to, link_to};
use super::paths::{fits_this_system, is_reserved};
use super::repositories::repositories_between;
use super::secrecy::Rules;
use super::state::{Current, folders_between, joined, split, stayed};
use super::walk::{
	Found, FoundKind, Number, hash_found, is_temporary, look, nanos, open_found, walk,
};
use super::{FolderState, MovedCopy, PLACE_TYPES, PlaceMode, on_demand};
use crate::NodeError;
use crate::library::Library;
use crate::library::checkouts::{
	copy_checked, put_in_place, remove_leftover, sync_folder_of, temporary_for,
};
use crate::rename::{arrive, rename_new};
use nibkeep_store::{Save, SaveId};

/// What writing a folder, or part of one, wrote.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Written {
	/// The paths written, in order, and the folders made in which nothing is written, each with
	/// a `/` after its path.
	pub written: Vec<String>,
	/// The paths not written, with why: a name that this system cannot write, something in
	/// the way, content that a purge took away, or a secret file that came into the folder from
	/// outside, which a pull writes once the person agrees.
	pub skipped: Vec<(String, String)>,
	/// The secret files not written, as this replica cannot read them: its secrets are
	/// locked, or not on this device
	/// ([technical design: secrets in folders](https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#157-secrets-in-folders)).
	pub sealed: Vec<String>,
	/// The copies with edits not committed that a restore moved beside their paths before it
	/// wrote there, as no save could keep them, each path with where its edits are now, as Mercurial's revert keeps them:
	/// `NAME.orig`, or the first free of `NAME.orig-2` and on.
	pub aside: Vec<(String, String)>,
	/// The copies with edits not committed that a restore wrote over, each path with the save
	/// that holds its edits ([`Library::saves_in_folder`]).
	pub kept: Vec<(String, SaveId)>,
	/// The folders that the person moved or renamed here and a restore moved back, each with
	/// where it was and where it is now, with a `/` after each.
	pub moved: Vec<(String, String)>,
	/// Of a folder written as it is into a folder that held files: the paths where a copy held
	/// the space's version already, which counts as written.
	pub found: Vec<String>,
	/// The paths where a copy held an older version of the folder's file, which counts as
	/// behind: an update writes the space's version.
	pub older: Vec<String>,
	/// The paths where a copy held something else, which stays, as an edit of the space's
	/// version: a commit records it, and a restore writes the space's version.
	pub differing: Vec<String>,
	/// What the folder holds that the space does not, left out what `.nibignore` files name:
	/// it stays, and the next commit takes it in.
	pub others: Vec<String>,
	/// The folders with places of their own on this device, by path, each with its own place,
	/// to which there is a link in its stead.
	pub linked: Vec<(String, PathBuf)>,
	/// Whether the time to write in was over before everything was written, so that the next
	/// passes write the rest.
	pub unfinished: bool,
}

/// What removing files from a folder's copy did, as Git's rm does: the copies deleted, for the
/// next commit to record as deleted.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CopiesRemoved {
	/// The paths whose copies it deleted, or that were gone already, in order, and the folders
	/// deleted that held nothing, each with a `/` after its path.
	pub removed: Vec<String>,
	/// The paths whose copies stay, with why: one that changed meanwhile, that cannot be
	/// reached, that was never written here, or a new file that no save could be kept of.
	pub skipped: Vec<(String, String)>,
	/// The saves that the edits and the new files it deleted are kept as, by path
	/// ([`Library::restore_save`] brings one back).
	pub kept: Vec<(String, SaveId)>,
}

/// What undoing a revision wrote into the copy.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Reverted {
	/// The paths written: versions from before the revision, or merged with later ones.
	pub written: Vec<String>,
	/// The paths deleted: files and links that the revision added.
	pub deleted: Vec<String>,
	/// The moves undone, from where to where; of a folder, each with a `/` after its path.
	pub moved: Vec<(String, String)>,
	/// The paths where what came later clashes with undoing the revision: text with Git's
	/// conflict markers, or another file with the version from before written beside it.
	pub conflicts: Vec<String>,
	/// The paths left as they are, with why, whose part of the revision is not undone.
	pub skipped: Vec<(String, String)>,
}

/// What is written at a path: a version, or bytes made here, such as a merge; of a secret
/// file, read with the secrets alone, and written for its owner alone.
pub(super) enum Content<'a> {
	Version(&'a Version),
	Bytes(&'a [u8], bool),
	Secret(&'a Version),
	SecretBytes(&'a [u8], bool),
	/// What a program saved, which this device kept.
	Save(&'a Save),
}

impl<'a> Content<'a> {
	/// A version of a file, secret or not.
	pub(super) fn of(version: &'a Version, secret: bool) -> Self {
		if secret {
			Self::Secret(version)
		} else {
			Self::Version(version)
		}
	}

	/// Bytes made here of a file, secret or not, executable or not.
	pub(super) fn bytes(bytes: &'a [u8], executable: bool, secret: bool) -> Self {
		if secret {
			Self::SecretBytes(bytes, executable)
		} else {
			Self::Bytes(bytes, executable)
		}
	}
}

/// Where writing goes: the place, and the folders that no path of it reaches.
#[derive(Clone, Copy)]
pub(super) struct Place<'a> {
	pub(super) root: &'a Path,
	pub(super) apart: &'a [PathBuf],
}

/// How a file that was at the place before the folder was written there is taken in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kept {
	/// It holds the space's version.
	Same,
	/// It holds an older version of the folder's file.
	Older,
	/// It holds something else.
	Differing,
}

/// What writing a folder where files were already does at one of its paths.
enum Taken {
	/// Nothing is there that a copy could be, and the space's file is written if it can be.
	Nothing,
	/// A copy is taken in as it is, with its entry in the index.
	Copy(Kept, Box<Entry>),
	/// What is there stays, left out of commits, with why, until the person renames or
	/// deletes it: one that cannot be read, and so cannot be told from the space's file, or one
	/// that would be secret by the folder's rules where the folder's file is not.
	Marked(String),
}

impl Library {
	/// Writes a folder of the space at `into`, at a point of its history: as it is, which
	/// becomes this device's copy of it, with its place recorded; or at a revision, or as of a
	/// moment, into an empty or new folder, which is a picture of the past and no copy, never
	/// over one.
	///
	/// A folder in it that has a place of its own on this device is written as a link to that.
	///
	/// A copy goes into a folder that holds files too, and never over one of them: a file at
	/// a path of the folder that holds the space's version counts as written; one that holds an
	/// older version of its file, whose content the store holds, as behind, which an update
	/// brings up to date; and one that holds anything else stays, as an edit of the space's
	/// version. What the space does not have stays too, for the next commit to take in
	/// ([`Written`]).
	///
	/// # Errors
	///
	/// Returns [`NodeError::NotAFolder`] if `folder` is none, [`NodeError::FolderNotEmpty`] if
	/// a picture of the past is asked for where anything is, [`NodeError::PlaceHereAlready`]
	/// if the folder as it is is asked for and this device has a copy of it already,
	/// [`NodeError::PlaceInPlace`] or [`NodeError::NoPlaceAllowed`] if `into` is in another
	/// place, the library's folder or Git's, [`NodeError::OtherLibraryHere`] if it holds
	/// another library, [`NodeError::HoldsOtherCopies`] if a checkout of this device has its
	/// copy at a path of the folder there, and an error if writing or saving fails.
	pub fn write_folder(
		&mut self,
		space: SpaceId,
		folder: EntityId,
		into: &Path,
		at: FolderPoint,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<Written, NodeError> {
		let how = (folder, PlaceMode::Commits, None);
		self.write_folder_as(space, how, into, at, (wall_millis, rng))
	}

	/// Makes a place on demand of a folder of the space at `into`: a live one, whose files take
	/// no space on the disk until a program opens them. An app registered the folder at `into`
	/// for that with the system, and gives the contents.
	///
	/// It goes into a folder that holds files too, as [`Library::write_folder`] says, and
	/// brings nothing to tell what they are where an earlier place left them without their
	/// content.
	///
	/// With a `share`, it writes for no longer than that, and leaves the rest to the passes
	/// that keep the place in step ([`Written::unfinished`]), so that a large folder does not
	/// keep others from the library meanwhile. What is there already is taken in first, whole.
	///
	/// # Errors
	///
	/// Returns [`NodeError::NotOnDemand`] if no app registered the folder at `into`, and the
	/// errors of [`Library::write_folder`].
	pub fn write_folder_on_demand(
		&mut self,
		space: SpaceId,
		folder: EntityId,
		(into, share): (&Path, Option<Duration>),
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<Written, NodeError> {
		if !on_demand::is_possible_in(into) {
			return Err(NodeError::NotOnDemand(into.to_path_buf()));
		}
		let how = (folder, PlaceMode::OnDemand, share);
		self.write_folder_as(space, how, into, FolderPoint::Now, (wall_millis, rng))
	}

	/// Writes a folder as [`Library::write_folder`] says, with a place of the mode `mode` if it
	/// becomes this device's copy, which gets what is written within `share`, if it is given.
	fn write_folder_as(
		&mut self,
		space: SpaceId,
		(folder, mode, share): (EntityId, PlaceMode, Option<Duration>),
		into: &Path,
		at: FolderPoint,
		(wall_millis, rng): (u64, &mut impl CryptoRng),
	) -> Result<Written, NodeError> {
		let folder = self.check_folder(space, folder)?;
		// Taken before the copy is looked for, so that two writes of the folder as it is never
		// both make one.
		let locked = if at == FolderPoint::Now {
			self.check_not_revoked(space)?;
			let locked = self.lock_places()?;
			if let Some(root) = self.roots_here(space)?.remove(&folder) {
				return Err(NodeError::PlaceHereAlready(root));
			}
			Some(locked)
		} else {
			None
		};
		// The place is checked before anything is made there.
		self.check_new_place(into)?;
		let held = holds_anything(into)?;
		// A picture of the past goes only where nothing is, as it is no copy that could take
		// in what was there.
		if held && locked.is_none() {
			return Err(NodeError::FolderNotEmpty(into.to_path_buf()));
		}
		if held {
			self.check_no_other_library(into)?;
		}
		let root = self.checked_new_root(into)?;
		let state = if locked.is_some() {
			self.place_state(space, (folder, &root), None)?
		} else {
			self.folder_state_at(space, folder, at)?
		};
		// Of an empty folder too, as a checkout whose copy was deleted is still recorded.
		self.check_no_checkout_at(&root, &state)?;
		let apart = self.apart();
		let place = Place {
			root: &root,
			apart: &apart,
		};
		let is_copy = locked.is_some();
		let on_demand = mode == PlaceMode::OnDemand;
		let ends = share.map(|share| Instant::now() + share);
		let how = (held, is_copy, on_demand);
		let (mut written, taken) = self.write_files(space, place, &state, (how, ends))?;
		if is_copy {
			self.install_standard(space, &PLACE_TYPES, wall_millis, rng)?;
			let (kept, operations) = self.new_place(space, (folder, mode), &root, rng)?;
			self.commit(space, operations, wall_millis, rng)?;
			let index = self.index()?;
			index.forget_place(folder)?;
			index.take(
				folder,
				&Taking {
					set: &taken.entries,
					named: &taken.named,
					folders: Some(&taken.folders),
					taken: (!written.unfinished).then_some(&TakenIn {
						up_to: state.read_up_to.clone(),
						commits: BTreeSet::new(),
					}),
					..Taking::default()
				},
			)?;
			for (path, why) in &taken.marked {
				index.mark(folder, path, why)?;
			}
			self.note_secrets(space, (folder, &index), &state, &taken.entries)?;
			index.keep_place(space, folder, &kept)?;
			index.know(folder)?;
			if held {
				written.others = self.others_in(space, folder, &root, &state)?;
			}
		}
		Ok(written)
	}

	/// Writes the folders and files of `state` at the place, as [`Library::write_folder`]
	/// says, taking in what was there, if it `held` anything: what was written, and what the
	/// index takes in of it. Into a copy, no secret file is written that came into the folder
	/// from outside; with `on_demand`, a file is put there without its content; and once it
	/// `ends`, nothing more is written.
	fn write_files(
		&self,
		space: SpaceId,
		place: Place<'_>,
		state: &FolderState,
		((held, is_copy, on_demand), ends): ((bool, bool, bool), Option<Instant>),
	) -> Result<(Written, TakenFromSpace), NodeError> {
		let read_at = nanos(SystemTime::now()).unwrap_or(0);
		let mut written = Written {
			sealed: state.sealed.keys().cloned().collect(),
			..Written::default()
		};
		let mut entries = Vec::new();
		let mut new = Vec::new();
		let mut marked = Vec::new();
		let folders = make_folders_of(place, state, &mut written);
		// What makes a file secret in the folder as it was: the built-in names, and its own
		// `.nibsecret` files.
		let rules = if held {
			Rules::of_copy(&walk(place.root, &BTreeSet::new(), place.apart).found)
		} else {
			Rules::built_in()
		};
		for (path, current) in &state.by_path {
			// What is in a folder that could not be made is told by the folder.
			if !folders.contains_key(split(path).0) {
				continue;
			}
			// Of what clashes, the first, which an update then brings the rest to.
			let (heads, version) = if state.clashes(current.entity) {
				state.first_of(current.entity)
			} else {
				(state.all_heads(current.entity), current.version.clone())
			};
			let Some(version) = &version else {
				let why = "its content was purged".to_owned();
				written.skipped.push((path.clone(), why));
				continue;
			};
			let parts = if Some(version) == current.version.as_ref() {
				state.parts_of(current.entity)
			} else {
				Vec::new()
			};
			let taken = if held {
				let secret = state.is_secret(current.entity);
				let taking = (path.as_str(), current.entity, version);
				self.take_found(space, place, taking, (read_at, &heads))?
					.unless_secret(!secret && rules.is_secret(path))
			} else {
				Taken::Nothing
			};
			match taken {
				Taken::Nothing if is_copy && state.brought.contains(&current.entity) => {
					let why = "a secret file that came into the folder from outside it, which a \
					           pull writes once you agree";
					written.skipped.push((path.clone(), why.to_owned()));
					continue;
				}
				Taken::Nothing => {}
				Taken::Copy(kept, entry) => {
					match kept {
						Kept::Same => written.found.push(path.clone()),
						Kept::Older => written.older.push(path.clone()),
						Kept::Differing => written.differing.push(path.clone()),
					}
					entries.push((path.clone(), *entry));
					continue;
				}
				Taken::Marked(why) => {
					written.skipped.push((path.clone(), why.clone()));
					marked.push((path.clone(), why));
					continue;
				}
			}
			new.push(NewFile {
				path,
				entity: current.entity,
				version: version.clone(),
				heads,
				parts,
			});
		}
		let mut taken = TakenFromSpace {
			entries,
			named: Vec::new(),
			folders,
			marked,
		};
		let ends = (on_demand, ends);
		self.write_new_files(
			space,
			(place, state),
			(new, read_at),
			ends,
			(&mut written, &mut taken),
		);
		Ok((written, taken))
	}

	/// Writes files of `state` where nothing is, each at its path; and with `on_demand`, without
	/// their contents, until the time that `ends` says, if it says one.
	fn write_new_files(
		&self,
		space: SpaceId,
		(place, state): (Place<'_>, &FolderState),
		(new, read_at): (Vec<NewFile<'_>>, i64),
		(on_demand, ends): (bool, Option<Instant>),
		(written, taken): (&mut Written, &mut TakenFromSpace),
	) {
		let mut take = |file: NewFile<'_>, made: Result<Found, String>| {
			let path = file.path.to_owned();
			match made {
				Ok(found) => {
					written.written.push(path.clone());
					if found.away {
						taken.named.push(path.clone());
					}
					taken.entries.push((path, file.entry(&found, read_at)));
				}
				Err(why) => written.skipped.push((path, why)),
			}
		};
		let write = |file: &NewFile<'_>| {
			let content = state.content(&file.version, state.is_secret(file.entity));
			self.write_new(space, place, file.path, &content)
		};
		if on_demand {
			let what =
				|file: &NewFile<'_>| (file.path.to_owned(), file.entity, file.version.clone());
			let is_over = |_| ends.is_some_and(|ends| Instant::now() >= ends);
			let all =
				self.show_together(space, (place, state), (new, what), is_over, |file, made| {
					let made = made.unwrap_or_else(|| write(&file));
					take(file, made);
				});
			written.unfinished = !all;
			written.written.sort();
		} else {
			for file in new {
				let made = write(&file);
				take(file, made);
			}
		}
	}

	/// What a folder that held files before a folder was written into it holds at the folder's
	/// `path`, which the copy takes in as it is, with its entry in the index: the space's
	/// version, as written; an older version of its file, as behind; or anything else, as an
	/// edit of the space's version, whose entry never says the copy is unchanged, so that it
	/// is always read. A file that cannot be read is marked, and stays out of commits.
	/// [`Taken::Nothing`] where nothing is there, or nothing that a write would take for a
	/// copy, such as a folder, which writing then names as in the way.
	fn take_found(
		&self,
		space: SpaceId,
		place: Place<'_>,
		(path, entity, version): (&str, EntityId, &Version),
		(read_at, heads): (i64, &BTreeSet<StatementId>),
	) -> Result<Taken, NodeError> {
		let Located::Here(on_disk) = located(place.root, path, place.apart) else {
			return Ok(Taken::Nothing);
		};
		let Ok(found) = look(&on_disk) else {
			return Ok(Taken::Nothing);
		};
		let copy = match &found.kind {
			FoundKind::File => {
				let Ok(content) = hash_found(&found) else {
					return Ok(Taken::Marked(UNREADABLE.to_owned()));
				};
				let executable = found.executable.unwrap_or(matches!(
					version,
					Version::File {
						executable: true,
						..
					}
				));
				Version::File {
					content,
					executable,
				}
			}
			FoundKind::Link(target) => Version::Link {
				target: target.clone(),
			},
		};
		let entry = |version: Version, modified: Option<i64>, heads: BTreeSet<StatementId>| Entry {
			entity,
			version,
			size: found.size,
			modified,
			read_at,
			number: Number::of(&found.on_disk),
			heads,
			parts: Vec::new(),
			arrivals: Arrivals::default(),
		};
		if &copy == version {
			let same = entry(copy, found.modified, heads.clone());
			return Ok(Taken::Copy(Kept::Same, Box::new(same)));
		}
		if !same_content(&copy, version)
			&& let Some(past) = self.past_version(space, entity, (&copy, found.away))?
		{
			let heads = self.heads_holding(space, entity, &past)?;
			let older = entry(past, found.modified, heads);
			return Ok(Taken::Copy(Kept::Older, Box::new(older)));
		}
		// A file on demand that an earlier place left tells what it was edited from.
		if let Some(content) = on_demand::version_named(&found.on_disk, entity)
			&& let from = (Version::File {
				content,
				executable: super::compare::is_executable(Some(version)),
			})
			&& !same_content(&from, version)
			&& let Some(from) = self.past_version(space, entity, (&from, true))?
		{
			let heads = self.heads_holding(space, entity, &from)?;
			let edited = entry(from, None, heads);
			return Ok(Taken::Copy(Kept::Differing, Box::new(edited)));
		}
		let edited = entry(version.clone(), None, heads.clone());
		Ok(Taken::Copy(Kept::Differing, Box::new(edited)))
	}

	/// Refuses a place where a checkout of this device, of any space, has its copy at a path
	/// of the folder's `state`: the checkout and the place would both keep that file, and an
	/// update or a sync write over what the other wrote.
	fn check_no_checkout_at(&self, root: &Path, state: &FolderState) -> Result<(), NodeError> {
		for &space in self.spaces.keys() {
			for checkout in self.checkouts(space)? {
				let at_a_path = checkout
					.path
					.strip_prefix(root)
					.ok()
					.and_then(|relative| super::paths::relative_path(relative).ok())
					.is_some_and(|path| {
						state.by_path.contains_key(&path) || state.sealed.contains_key(&path)
					});
				if at_a_path {
					return Err(NodeError::HoldsOtherCopies(root.display().to_string()));
				}
			}
		}
		Ok(())
	}

	/// Refuses a place that holds a library other than this one, whose `.nib` folder would
	/// take over the commands there.
	fn check_no_other_library(&self, folder: &Path) -> Result<(), NodeError> {
		let data = folder.join(crate::pointer::LIBRARY_DATA);
		if !fs::symlink_metadata(&data).is_ok_and(|metadata| metadata.is_dir()) {
			return Ok(());
		}
		let own = fs::canonicalize(&data)
			.map(crate::library::files::plain)
			.is_ok_and(|data| self.apart().contains(&data));
		if own {
			return Ok(());
		}
		Err(NodeError::OtherLibraryHere(folder.to_path_buf()))
	}

	/// What a place holds that the space does not, as a commit would find it: the
	/// files and links of no path of the folder, and the Git repositories it does not record.
	fn others_in(
		&self,
		space: SpaceId,
		folder: EntityId,
		root: &Path,
		state: &FolderState,
	) -> Result<Vec<String>, NodeError> {
		let index = self.index()?;
		let left_out = self.left_out(space, folder, root, &index)?;
		let walked = walk(root, &left_out, &self.apart());
		let recorded: BTreeSet<String> = self
			.recorded_repositories(space, folder)?
			.into_iter()
			.map(|repository| repository.path)
			.collect();
		let mut others: Vec<String> = walked
			.found
			.into_keys()
			.filter(|path| !state.by_path.contains_key(path) && !state.sealed.contains_key(path))
			.chain(
				walked
					.repositories
					.into_iter()
					.filter(|path| !recorded.contains(path)),
			)
			.collect();
		others.sort();
		Ok(others)
	}

	/// Moves the folders that the person moved from `path` of a folder's copy, or from within it,
	/// back to where the space has them, and returns where the copy's folders are then.
	fn move_back(
		&self,
		(space, folder, path): (SpaceId, EntityId, &str),
		place: Place<'_>,
		(now, index): (&FolderState, &Index),
		(mut layout, written): (Layout, &mut Written),
	) -> Result<Layout, NodeError> {
		let mut tried = BTreeSet::new();
		while let Some((held, from, to)) = layout.moved_from(path, &tried) {
			tried.insert(held);
			match move_folder(place, (&from, &to)) {
				Ok(true) => {
					written.moved.push((format!("{from}/"), format!("{to}/")));
					layout = self.layout_here(space, (folder, place.root), now, index)?;
				}
				Ok(false) => {}
				Err(why) => written.skipped.push((format!("{from}/"), why)),
			}
		}
		Ok(layout)
	}

	/// Writes into the copy of a folder on this device the file or link at `path`, or what is
	/// in the folder at `path`, as it was at a point of the folder's history; as it is, a file
	/// deleted from the space comes back too. It records nothing: committing it does, after
	/// the person checked it. A copy with edits that are not committed, its executable bit
	/// too, is kept as a save first ([`Written::kept`]), or, where it cannot be, moved beside its
	/// path, and marked, so that no commit takes it in ([`Written::aside`]). As the folder is, one that the person moved from `path` or from
	/// within it goes back first, with what is in it ([`Written::moved`]); one asked for by its
	/// path here stays there.
	///
	/// # Errors
	///
	/// Returns [`NodeError::NotInFolder`] if the space held nothing there then,
	/// [`NodeError::EditedCopy`] if a copy to write over cannot be read, and an error if
	/// the index cannot be read or written.
	pub fn restore_in_folder(
		&self,
		space: SpaceId,
		folder: EntityId,
		path: &str,
		at: FolderPoint,
	) -> Result<Written, NodeError> {
		let _locked = self.lock_places()?;
		let root = self.root_here(space, folder)?;
		let index = self.index()?;
		let entries = index.entries(folder)?;
		let now = self.place_state(space, (folder, &root), Some(&index))?;
		let then = if at == FolderPoint::Now {
			self.place_state(space, (folder, &root), Some(&index))?
		} else {
			self.folder_state_at(space, folder, at)?.without_own(&now)
		};
		let mut layout = self.layout_here(space, (folder, &root), &now, &index)?;
		let apart = self.apart();
		let place = Place {
			root: &root,
			apart: &apart,
		};
		let mut written = Written::default();
		if at == FolderPoint::Now {
			let asked = (space, folder, path);
			layout = self.move_back(asked, place, (&now, &index), (layout, &mut written))?;
		}
		let folders = layout.of_space(&now);
		// What is asked for by its path here is looked for by the one it has in the space.
		let asked = layout.folder_in_space(&now, path);
		let under = |candidate: &str| path.is_empty() || is_at_or_within(candidate, &asked);
		let chosen = held_under(&then, &folders, under, at == FolderPoint::Now);
		let sealed: Vec<String> = then
			.sealed
			.keys()
			.filter(|candidate| under(candidate))
			.map(|candidate| on_disk(&folders, candidate))
			.collect();
		let made: Vec<String> = (then.folders.keys())
			.filter(|folder| !folder.is_empty() && under(folder))
			.map(|folder| on_disk(&folders, folder))
			.collect();
		if chosen.is_empty() && sealed.is_empty() && made.is_empty() {
			return Err(NodeError::NotInFolder(path.to_owned()));
		}
		// Every copy is looked at before anything is written.
		let mut plan = Vec::new();
		written.sealed = sealed;
		for (candidate, version, secret) in chosen {
			let Some(version) = version else {
				let why = "its content was purged".to_owned();
				written.skipped.push((candidate, why));
				continue;
			};
			if secret && !self.secrets_unlocked(space) {
				written.sealed.push(candidate);
				continue;
			}
			match located(&root, &candidate, &apart) {
				Located::Absent => plan.push((candidate, version, secret, None)),
				Located::Unknown(why) => written.skipped.push((candidate, why)),
				Located::Here(on_disk) => {
					let found =
						look(&on_disk).map_err(|_| NodeError::EditedCopy(candidate.clone()))?;
					let holds = copy_version(&found);
					if holds.as_ref() == Some(&version) {
						continue;
					}
					let recorded = recorded_version((&entries, &now, &layout), &candidate);
					let unedited = holds
						.as_ref()
						.zip(recorded)
						.is_some_and(|(holds, recorded)| same_version(&found, holds, recorded));
					plan.push((candidate, version, secret, Some((found, !unedited))));
				}
			}
		}
		let kept = self.keep_copies((space, folder, &index), (&now, &layout), copies_in(&plan));
		written.sealed.sort();
		let to_write = (plan.iter()).filter_map(|(candidate, ..)| layout.held_path(candidate));
		index.forget_arrivals(folder, to_write)?;
		for (candidate, version, secret, there) in plan {
			let content = then.content(&version, secret);
			let done = match &there {
				None => self.write_new(space, place, &candidate, &content).map(drop),
				Some((found, false)) => self.write_over(space, found, &content),
				Some((found, true)) => {
					// Never beside it at a path of the folder's, then or now.
					let held = |name: &str| {
						let in_space = layout.space_path(&now, name);
						now.by_path.contains_key(&in_space)
							|| then.by_path.contains_key(&in_space)
							|| written_at(&entries, &layout, name)
					};
					let edited = (candidate.as_str(), found);
					let at = (&index, folder, place, &layout);
					let content = (&content, kept.get(&candidate).copied());
					self.write_over_edits(space, at, (edited, &held), content, &mut written)?
				}
			};
			match done {
				Ok(()) => written.written.push(candidate),
				Err(why) => written.skipped.push((candidate, why)),
			}
		}
		make_missing(place, &made, (&mut written.written, &mut written.skipped));
		Ok(written)
	}

	/// Writes `content` at `path`, whose copy `found` has edits not committed: over it if a save
	/// has them, `kept`, or else once the copy is moved beside it ([`set_aside`]); where writing
	/// fails, the copy goes back. Notes where the edits are, or returns why nothing was written.
	pub(super) fn write_over_edits(
		&self,
		space: SpaceId,
		(index, folder, place, layout): (&Index, EntityId, Place<'_>, &Layout),
		((path, found), held): ((&str, &Found), Held<'_>),
		(content, kept): (&Content<'_>, Option<SaveId>),
		written: &mut Written,
	) -> Result<Result<(), String>, NodeError> {
		if let Some(save) = kept {
			let done = self.write_over(space, found, content);
			if done.is_ok() {
				written.kept.push((path.to_owned(), save));
			}
			return Ok(done);
		}
		let beside = match set_aside((index, layout), (folder, place), (path, held), found)? {
			Ok(beside) => beside,
			Err(why) => return Ok(Err(why)),
		};
		if let Err(why) = self.write_new(space, place, path, content) {
			bring_back((index, layout), (folder, place), (path, &beside), found)?;
			return Ok(Err(why));
		}
		written.aside.push((path.to_owned(), beside));
		Ok(Ok(()))
	}

	/// Deletes from the copy of a folder on this device the file or link at each of `paths`,
	/// or the folder's files and links in the folder there, the whole copy for an empty path,
	/// and the folders they leave empty, as Git's rm does: what the next commit records as
	/// deleted. It records nothing. A copy with edits that are not committed stays, unless
	/// `force`, and so does what the space does not hold, unless `force` and one of `paths`
	/// names it itself; it leaves the folders that the space holds. What `force` deletes is
	/// kept as a save first, and a file that the space does not hold stays where none can be
	/// kept, as nothing else has it. Every copy is looked at before any is deleted.
	///
	/// # Errors
	///
	/// Returns [`NodeError::UnsafePath`] if a path leaves the folder, [`NodeError::NotInFolder`]
	/// if the space holds nothing at one, [`NodeError::EditedCopy`] if a copy has edits not
	/// committed, or cannot be read, and an error if the index cannot be read.
	pub fn remove_in_folder(
		&self,
		space: SpaceId,
		folder: EntityId,
		paths: &[String],
		force: bool,
	) -> Result<CopiesRemoved, NodeError> {
		if let Some(path) = paths
			.iter()
			.find(|path| !path.is_empty() && !super::is_safe_path(path))
		{
			return Err(NodeError::UnsafePath(path.clone()));
		}
		let _locked = self.lock_places()?;
		let root = self.root_here(space, folder)?;
		let index = self.index()?;
		let entries = index.entries(folder)?;
		let now = self.place_state(space, (folder, &root), Some(&index))?;
		let layout = self.layout_here(space, (folder, &root), &now, &index)?;
		let in_space = layout.of_space(&now);
		for (path, own) in &now.linked {
			let at = on_disk(&in_space, path);
			if paths.iter().any(|asked| is_at_or_within(&at, asked)) {
				let own = own.clone();
				return Err(NodeError::OwnPlace { path: at, own });
			}
		}
		let apart = self.apart();
		let under =
			|path: &str, candidate: &str| path.is_empty() || is_at_or_within(candidate, path);
		let files: BTreeSet<String> = (now.by_path.keys())
			.map(|path| on_disk(&in_space, path))
			.collect();
		let folders: BTreeSet<&String> = (in_space.values())
			.filter(|folder| !folder.is_empty())
			.collect();
		let is_held = |path: &str| {
			files.iter().any(|candidate| under(path, candidate))
				|| folders.iter().any(|candidate| under(path, candidate))
		};
		let mut new = Vec::new();
		for path in paths.iter().filter(|path| !is_held(path)) {
			let found = match located(&root, path, &apart) {
				Located::Here(on_disk) if force => look(&on_disk).ok(),
				_ => None,
			};
			let found = found.ok_or_else(|| NodeError::NotInFolder(path.clone()))?;
			new.push((path.clone(), found, true));
		}
		let chosen: Vec<&String> = (files.iter())
			.filter(|candidate| paths.iter().any(|path| under(path, candidate)))
			.collect();
		let emptied: Vec<&String> = (folders.into_iter())
			.filter(|candidate| paths.iter().any(|path| under(path, candidate)))
			.collect();
		let mut removed = CopiesRemoved::default();
		let mut plan = Vec::new();
		for candidate in chosen {
			match located(&root, candidate, &apart) {
				Located::Absent if written_at(&entries, &layout, candidate) => {
					removed.removed.push(candidate.clone());
				}
				Located::Absent => {
					let why = "its copy was never written here".to_owned();
					removed.skipped.push((candidate.clone(), why));
				}
				Located::Unknown(why) => removed.skipped.push((candidate.clone(), why)),
				Located::Here(on_disk) => {
					let found =
						look(&on_disk).map_err(|_| NodeError::EditedCopy(candidate.clone()))?;
					let unedited = copy_version(&found)
						.zip(recorded_version((&entries, &now, &layout), candidate))
						.is_some_and(|(holds, recorded)| same_version(&found, &holds, recorded));
					if !unedited && !force {
						return Err(NodeError::EditedCopy(candidate.clone()));
					}
					plan.push((candidate.clone(), found, !unedited));
				}
			}
		}
		let at = (space, folder, &index);
		self.delete_kept(at, (&now, &layout), &root, (plan, new), &mut removed);
		let place = Place {
			root: &root,
			apart: &apart,
		};
		let cleared = delete_emptied(place, emptied);
		let told: Vec<String> = (cleared.iter())
			.filter(|folder| !cleared.iter().any(|other| is_within(folder, other)))
			.filter(|folder| !(removed.removed.iter()).any(|path| is_within(path, folder)))
			.map(|folder| format!("{folder}/"))
			.collect();
		removed.removed.extend(told);
		removed.removed.sort();
		removed.kept.sort();
		Ok(removed)
	}

	/// Deletes the copies of a `plan` from the place `root`, those that were edited once a save
	/// of each is kept if one can be, and then files that are `new`, which the space does not
	/// hold: only those kept, as nothing else has them. It says in `removed` what came of each.
	fn delete_kept(
		&self,
		at: (SpaceId, EntityId, &Index),
		(state, layout): (&FolderState, &Layout),
		root: &Path,
		(plan, new): (ToDelete, ToDelete),
		removed: &mut CopiesRemoved,
	) {
		let copies = (plan.iter())
			.chain(&new)
			.map(|(at, found, edited)| (at.as_str(), found, *edited));
		let kept = self.keep_copies(at, (state, layout), copies);
		delete_copies(root, plan, (&kept, &BTreeSet::new()), removed);
		let (due, stay): (Vec<_>, Vec<_>) =
			(new.into_iter()).partition(|(path, ..)| kept.contains_key(path));
		removed.skipped.extend(stay.into_iter().map(|(path, ..)| {
			let why = "it is new, and no save of it can be kept".to_owned();
			(path, why)
		}));
		// What the space does not hold leaves the folders that it holds where they are.
		let held = (layout.of_space(state).values())
			.map(|folder| root.join(folder))
			.collect();
		delete_copies(root, due, (&kept, &held), removed);
	}

	/// Writes into the copy of a folder on this device what undoes a revision, and only that,
	/// as `git revert --no-commit` does: each file it changed goes back to its version
	/// before it, merged three ways with what later revisions changed; files it moved go
	/// back, files it deleted come back, and files it added go. It records nothing. What it
	/// cannot undo, it lists with why.
	///
	/// # Errors
	///
	/// Returns [`NodeError::NoRevision`] if the revision is not the folder's,
	/// [`NodeError::EditedCopy`] if a copy it would change has edits not committed,
	/// [`NodeError::PlaceStale`] if a copy it would change is behind the space, which an update
	/// brings first, and an error if the space cannot be read or writing fails.
	pub fn revert_in_folder(
		&self,
		space: SpaceId,
		folder: EntityId,
		revision: EntityId,
	) -> Result<Reverted, NodeError> {
		let _locked = self.lock_places()?;
		let root = self.root_here(space, folder)?;
		let index = self.index()?;
		let entries = index.entries(folder)?;
		let (after, before) = self.states_of_commit(space, folder, revision)?;
		let now = self.place_state(space, (folder, &root), Some(&index))?;
		let (after, before) = (after.without_own(&now), before.without_own(&now));
		let apart = self.apart();
		let place = Place {
			root: &root,
			apart: &apart,
		};
		let mut reverted = Reverted::default();
		let layout = self.layout_here(space, (folder, &root), &now, &index)?;
		let mut folders = layout.of_space(&now);
		let entries: BTreeMap<EntityId, (String, Entry)> = (entries.into_iter())
			.map(|(held, entry)| (entry.entity, (held, entry)))
			.collect();
		let plan = undoing(&before, &after, &now, &mut reverted);
		// Every copy it changes holds what the space holds now, edits committed, executable
		// bits too: it never writes over edits, as `git revert` refuses to, nor undoes a
		// revision on a copy that is behind, which would leave later revisions out.
		let mut behind = Vec::new();
		for (entity, path) in plan.touched() {
			let at = on_disk(&folders, path);
			let Located::Here(on_disk) = located(&root, &at, &apart) else {
				continue;
			};
			let Ok(found) = look(&on_disk) else {
				return Err(NodeError::EditedCopy(at));
			};
			let holds = copy_version(&found);
			let is = |version: Option<&Version>| {
				(holds.as_ref().zip(version))
					.is_some_and(|(holds, version)| same_version(&found, holds, version))
			};
			let committed = is(entries.get(&entity).map(|(_, entry)| &entry.version));
			let current = now.by_path.get(path);
			let up_to_date = is(current.and_then(|current| current.version.as_ref()));
			if !up_to_date && committed {
				behind.push(at);
			} else if !up_to_date {
				return Err(NodeError::EditedCopy(at));
			}
		}
		if !behind.is_empty() {
			return Err(NodeError::PlaceStale(behind));
		}
		let held = (plan.touched()).filter_map(|(entity, _)| Some(entries.get(&entity)?.0.clone()));
		index.forget_arrivals(folder, held)?;
		// First what is in the way goes, then the folders that moved go back, then the files,
		// then what was deleted comes back, then edits are undone: the order in which no step
		// meets another's.
		let here = (place, &index, folder);
		for (entity, path, added) in &plan.additions {
			let at = on_disk(&folders, path);
			let copy = (at.as_str(), *entity, entries.get(entity));
			let secret = now.is_secret(*entity);
			self.undo_addition(space, here, (copy, added.as_ref(), secret), &mut reverted)?;
		}
		undo_folders(place, (&before, &after, &now), &mut folders, &mut reverted);
		let moves: Vec<(String, String)> = (plan.moves.iter())
			.map(|(from, to)| {
				(
					on_disk(&folders, from),
					home_before(&folders, &before, &now, to),
				)
			})
			.collect();
		let went = undo_moves(place, &moves, &mut reverted);
		for (path, version, secret) in &plan.deletions {
			let at = home_before(&folders, &before, &now, path);
			let Some(version) = version else {
				let why = "its content was purged".to_owned();
				reverted.skipped.push((at, why));
				continue;
			};
			let content = before.content(version, *secret);
			match self.write_new(space, place, &at, &content) {
				Ok(_) => reverted.written.push(at),
				Err(why) => reverted.skipped.push((at, why)),
			}
		}
		for (entity, path, versions) in &plan.edits {
			let at = on_disk(&folders, path);
			let at = went.get(&at).unwrap_or(&at);
			let copy = (at.as_str(), *entity, entries.get(entity));
			let secret = after.is_secret(*entity);
			self.undo_edit(space, here, (copy, secret), versions, &mut reverted)?;
		}
		let made: Vec<String> = (folders_between(&before, &after).into_iter())
			.filter(|folder| folder.change == Change::Deleted)
			.map(|folder| home_before(&folders, &before, &now, &folder.path))
			.collect();
		make_missing(place, &made, (&mut reverted.written, &mut reverted.skipped));
		reverted.conflicts.sort();
		Ok(reverted)
	}

	/// Undoes a revision's addition of the file `entity`, whose copy is at `at` on the disk:
	/// deletes the copy, if it is as the revision left it, `added`; one that later revisions
	/// changed stays, as a conflict, whose other side is no file.
	fn undo_addition(
		&self,
		space: SpaceId,
		(place, index, folder): (Place<'_>, &Index, EntityId),
		((at, entity, entry), added, secret): (Copied<'_>, Option<&Version>, bool),
		reverted: &mut Reverted,
	) -> Result<(), NodeError> {
		let on_disk = match located(place.root, at, place.apart) {
			Located::Here(on_disk) => on_disk,
			Located::Absent => return Ok(()),
			Located::Unknown(why) => {
				reverted.skipped.push((at.to_owned(), why));
				return Ok(());
			}
		};
		let found = look(&on_disk).ok();
		let holds = found.as_ref().and_then(copy_version);
		let unchanged = (found.as_ref().zip(holds.as_ref()).zip(added))
			.is_some_and(|((found, holds), added)| same_version(found, holds, added));
		if unchanged {
			match fs::remove_file(&on_disk) {
				Ok(()) => {
					sync_folder_of(&on_disk);
					reverted.deleted.push(at.to_owned());
				}
				Err(error) => reverted.skipped.push((at.to_owned(), error.to_string())),
			}
			return Ok(());
		}
		reverted.conflicts.push(at.to_owned());
		if let (Some(holds), Some((held, entry))) = (holds, entry) {
			let piece = Piece::whole(&holds);
			let clashed = Clashed {
				base: added.map(Piece::whole),
				ours: piece.clone(),
				theirs: piece,
				marked: None,
			};
			let undoing = (entity, secret, entry.heads.clone());
			let mut conflict = self.revert_conflict(space, undoing, &clashed, &holds)?;
			conflict.theirs = None;
			index.keep_conflict(folder, held, &conflict)?;
		}
		Ok(())
	}

	/// Refuses a place for a copy, before anything is made there: in a folder that some system
	/// reads as `.git` or `.nib`, in the library's own, or in or around a place on this
	/// device, of any space.
	fn check_new_place(&self, folder: &Path) -> Result<(), NodeError> {
		// Where it is, as the file system resolves the part of it that is there.
		let mut existing = folder;
		let mut rest = Vec::new();
		let resolved = loop {
			if let Ok(resolved) = fs::canonicalize(existing) {
				break crate::library::files::plain(resolved);
			}
			let (Some(name), Some(parent)) = (existing.file_name(), existing.parent()) else {
				return Err(NodeError::NoPlaceAllowed(folder.to_path_buf()));
			};
			rest.push(name);
			existing = parent;
		};
		let mut full = resolved;
		full.extend(rest.iter().rev());
		let reserved = full.components().any(|component| match component {
			std::path::Component::Normal(name) => is_reserved(&name.to_string_lossy()),
			_ => false,
		});
		if reserved || self.apart().iter().any(|apart| full.starts_with(apart)) {
			return Err(NodeError::NoPlaceAllowed(full));
		}
		for &space in self.spaces.keys() {
			for other in self.roots_here(space)?.values() {
				if full.starts_with(other) || other.starts_with(&full) {
					return Err(NodeError::PlaceInPlace(full));
				}
			}
		}
		Ok(())
	}
}

/// A copy that undoing a revision changes: where it is on the disk, what it is of, and its
/// entry in the index by its held path, if there is one.
type Copied<'a> = (&'a str, EntityId, Option<&'a (String, Entry)>);

/// What undoing a revision does to files and links, decided before anything is written, by
/// their paths in the space: what it added, to delete, with the versions it added; what moved,
/// to move back; what it deleted, to write back, each with whether it is secret; and the edits
/// to undo, each with the version before and after the revision.
#[derive(Debug, Default)]
struct Undoing {
	additions: Vec<(EntityId, String, Option<Version>)>,
	moves: Vec<(String, String)>,
	deletions: Vec<(String, Option<Version>, bool)>,
	edits: Vec<(EntityId, String, (Version, Version))>,
	/// The files moved back, by path.
	moving: Vec<(EntityId, String)>,
}

impl Undoing {
	/// The files and links whose copies it changes, each with its path as it is now.
	fn touched(&self) -> impl Iterator<Item = (EntityId, &String)> {
		(self.additions.iter())
			.map(|(entity, path, _)| (*entity, path))
			.chain(self.moving.iter().map(|(entity, path)| (*entity, path)))
			.chain(self.edits.iter().map(|(entity, path, _)| (*entity, path)))
	}
}

/// What undoing a revision does, from the space before it, after it, and now; a file whose
/// path another holds now too, as when two devices added one path, is listed in `reverted`
/// as skipped, as which copy is its own is not known.
fn undoing(
	before: &FolderState,
	after: &FolderState,
	now: &FolderState,
	reverted: &mut Reverted,
) -> Undoing {
	let mut plan = Undoing::default();
	let entities: BTreeSet<EntityId> = before
		.by_entity
		.keys()
		.chain(after.by_entity.keys())
		.copied()
		.collect();
	for entity in entities {
		let is = now.version_of(entity);
		let own = |path: &String| {
			let current = now.by_path.get(path);
			current.is_none_or(|current| current.entity == entity)
		};
		if let Some((path, _)) = is.as_ref().filter(|(path, _)| !own(path)) {
			let why = "another file competes for its path; update the copy first".to_owned();
			reverted.skipped.push((path.clone(), why));
			continue;
		}
		match (before.version_of(entity), after.version_of(entity)) {
			(None, Some((_, added))) => {
				if let Some((path, _)) = is {
					plan.additions.push((entity, path, added));
				}
			}
			(Some((path, version)), None) => {
				if is.is_none() {
					let secret = before.is_secret(entity);
					plan.deletions.push((path, version, secret));
				}
			}
			(Some((was_path, was)), Some((became_path, became))) => {
				// One that went along in a folder goes back with the folder.
				let moved = !stayed((before, &was_path), (after, &became_path));
				if !moved && was == became {
					// The revision did not change it.
					continue;
				}
				let Some((path, _)) = is else {
					let why = "it was deleted since".to_owned();
					reverted.skipped.push((became_path, why));
					continue;
				};
				if moved && stayed((after, &became_path), (now, &path)) {
					plan.moves.push((path.clone(), was_path));
					plan.moving.push((entity, path.clone()));
				}
				if let (Some(was), Some(became)) = (was, became)
					&& was != became
				{
					plan.edits.push((entity, path, (was, became)));
				}
			}
			(None, None) => {}
		}
	}
	for changed in repositories_between(before, after) {
		let why = "it is a Git repository, which a revert leaves to Git".to_owned();
		reverted.skipped.push((changed.change.path, why));
	}
	plan
}

/// Where what had the path `path` before a revision goes on the disk: into the folder that
/// held it then, wherever that is now, as `folders` tells of those of the space now, and of
/// one that is deleted, where it was in the one above.
fn home_before(
	folders: &BTreeMap<String, String>,
	before: &FolderState,
	now: &FolderState,
	path: &str,
) -> String {
	let (folder, name) = split(path);
	if folder.is_empty() {
		return name.to_owned();
	}
	let there = (before.folders.get(folder).into_iter().flatten())
		.find_map(|entity| now.folder_at.get(entity));
	let at = match there {
		Some(there) => on_disk(folders, there),
		None => home_before(folders, before, now, folder),
	};
	joined(&at, name)
}

/// Moves the folders that a revision moved back, where nothing moved them since, each with
/// all that is in it, and deletes those that it made, once they are empty; `folders` tells
/// where those of the space are on the disk, and is kept true.
fn undo_folders(
	place: Place<'_>,
	(before, after, now): (&FolderState, &FolderState, &FolderState),
	folders: &mut BTreeMap<String, String>,
	reverted: &mut Reverted,
) {
	// The path now of the folder at `path` after the revision, if it is where it left it.
	let there = |path: &str| {
		let now_at = (after.folders.get(path)?.iter()).find_map(|one| now.folder_at.get(one))?;
		stayed((after, path), (now, now_at)).then_some(now_at)
	};
	let mut made = Vec::new();
	let mut back = Vec::new();
	for folder in folders_between(before, after) {
		let Some(is) = there(&folder.path) else {
			continue;
		};
		match folder.change {
			Change::New => made.push(is),
			Change::Moved { from } => back.push((from.trim_end_matches('/').to_owned(), is)),
			_ => {}
		}
	}
	// Each after the one that it was in.
	back.sort();
	for (was, is) in back {
		let (from, to) = (
			on_disk(folders, is),
			home_before(folders, before, now, &was),
		);
		match move_folder(place, (&from, &to)) {
			Ok(false) => {}
			Ok(true) => {
				let went = [(from.clone(), to.clone())];
				for at in folders.values_mut() {
					*at = renamed(at, &went);
				}
				reverted.moved.push((format!("{from}/"), format!("{to}/")));
			}
			Err(why) => reverted.skipped.push((format!("{from}/"), why)),
		}
	}
	made.sort_by_key(|path| std::cmp::Reverse(path.matches('/').count()));
	for path in made {
		let at = on_disk(folders, path);
		if let Located::Here(on_disk) = located(place.root, &at, place.apart)
			&& fs::remove_dir(&on_disk).is_ok()
		{
			sync_folder_of(&on_disk);
			if !(reverted.deleted.iter()).any(|deleted| is_within(deleted, &at)) {
				reverted.deleted.push(format!("{at}/"));
			}
		}
	}
}

/// Moves the folder at the path `from` of the place to `to`, where nothing is: whether it was
/// there to move, or why it stays.
fn move_folder(place: Place<'_>, (from, to): (&str, &str)) -> Result<bool, String> {
	let source = match located(place.root, from, place.apart) {
		Located::Here(source) => source,
		Located::Absent => return Ok(false),
		Located::Unknown(why) => return Err(why),
	};
	if from == to {
		return Ok(false);
	}
	if is_at_or_within(to, from) {
		return Err("the folder that it goes into is in it now".to_owned());
	}
	MovedCopy::moved(place.root, source, (from, to), place.apart)
		.map(|_| true)
		.map_err(|error| error.to_string())
}

/// Makes the folders at `paths` on the disk that are not there, and lists those in which
/// nothing is listed as written.
fn make_missing(
	place: Place<'_>,
	paths: &[String],
	(written, skipped): (&mut Vec<String>, &mut Vec<(String, String)>),
) {
	let mut made = Vec::new();
	for path in paths {
		if located(place.root, path, place.apart) != Located::Absent {
			continue;
		}
		match make_folder(place, path) {
			Ok(()) => made.push(path),
			Err(why) => skipped.push((format!("{path}/"), why)),
		}
	}
	let told: Vec<String> = (made.iter())
		.filter(|path| !made.iter().any(|other| is_within(other, path)))
		.map(|path| format!("{path}/"))
		.collect();
	written.extend(told);
}

/// Makes a folder at `path` of the place, where nothing is, with those above it.
pub(super) fn make_folder(place: Place<'_>, path: &str) -> Result<(), String> {
	make_at(place, path, |target| fs::create_dir(target))
}

/// Makes what `make` does at `path` of the place, where nothing is, with the folders above it.
pub(super) fn make_at(
	place: Place<'_>,
	path: &str,
	make: impl FnOnce(&Path) -> io::Result<()>,
) -> Result<(), String> {
	if !path.split('/').all(fits_this_system) {
		return Err("this system cannot write its name".to_owned());
	}
	let target = place_for_new(place.root, path, place.apart).map_err(|why| match why {
		Blocked::Taken => IN_ITS_PLACE.to_owned(),
		Blocked::Unsafe => "its way goes through a link, or into the library".to_owned(),
	})?;
	if let Some(above) = target.parent() {
		make_folders(above).map_err(|error| error.to_string())?;
	}
	make(&target).map_err(|error| not_placed(&error))?;
	if !goes_through_folders(place.root, &target) {
		return Err("its way goes through a link".to_owned());
	}
	sync_folder_of(&target);
	Ok(())
}

/// What writing a folder at its place makes the index take in: the copies, the folders, and
/// the paths to mark, with why.
#[derive(Default)]
struct TakenFromSpace {
	entries: Vec<(String, Entry)>,
	/// The paths of those that are placeholders, which carry the names of what they hold.
	named: Vec<String>,
	folders: BTreeMap<String, HeldFolder>,
	marked: Vec<(String, String)>,
}

/// A file of a folder to write where nothing is.
struct NewFile<'a> {
	path: &'a str,
	entity: EntityId,
	version: Version,
	/// The statements behind the version, and the contents that it merges.
	heads: BTreeSet<StatementId>,
	parts: Vec<nibkeep_base::Hash>,
}

impl NewFile<'_> {
	/// The index's entry of the copy written, which is as it was `found` then.
	fn entry(self, found: &Found, read_at: i64) -> Entry {
		Entry {
			entity: self.entity,
			version: self.version,
			size: found.size,
			modified: found.modified,
			read_at,
			number: Number::of(&found.on_disk),
			heads: self.heads,
			parts: self.parts,
			arrivals: Arrivals::default(),
		}
	}
}

/// Makes the folders of `state` at the place, but those that are there, and returns them by
/// path, those left out that could not be made, which `written` tells with why.
fn make_folders_of(
	place: Place<'_>,
	state: &FolderState,
	written: &mut Written,
) -> BTreeMap<String, HeldFolder> {
	let mut folders = BTreeMap::new();
	for (path, entities) in &state.folders {
		let (above, _) = split(path);
		if !path.is_empty() && !folders.contains_key(above) {
			continue;
		}
		if let Some(own) = state.linked.get(path) {
			let made = if is_link_to(place, path, own) {
				Ok(())
			} else {
				link_to(place, path, own)
			};
			match made {
				Ok(()) => {
					written.linked.push((path.clone(), own.clone()));
					let folder = HeldFolder {
						entities: entities.clone(),
						number: Number::of(&place.root.join(path)),
						leads_to: Some(own.clone()),
					};
					folders.insert(path.clone(), folder);
				}
				Err(why) => written.skipped.push((format!("{path}/"), why)),
			}
			continue;
		}
		let there = match located(place.root, path, place.apart) {
			_ if path.is_empty() => Ok(place.root.to_path_buf()),
			Located::Here(there) if there.is_dir() => Ok(there),
			Located::Here(_) => Err(IN_ITS_PLACE.to_owned()),
			Located::Unknown(why) => Err(why),
			Located::Absent => make_folder(place, path).map(|()| place.root.join(path)),
		};
		match there {
			Ok(there) => {
				let within = format!("{path}/");
				let holds = |candidates: &mut dyn Iterator<Item = &String>| {
					(candidates.next()).is_some_and(|next| next.starts_with(&within))
				};
				let empty = !holds(&mut state.by_path.range(within.clone()..).map(|(at, _)| at))
					&& !holds(&mut state.folders.range(within.clone()..).map(|(at, _)| at))
					&& !holds(&mut state.sealed.range(within.clone()..).map(|(at, _)| at));
				if empty && !path.is_empty() {
					written.written.push(within);
				}
				let folder = HeldFolder {
					entities: entities.clone(),
					number: Number::of(&there),
					leads_to: None,
				};
				folders.insert(path.clone(), folder);
			}
			Err(why) => written.skipped.push((format!("{path}/"), why)),
		}
	}
	folders
}

/// Undoes moves, all at once, as [`undo_moves_at`] does them.
fn undo_moves(
	place: Place<'_>,
	moves: &[(String, String)],
	reverted: &mut Reverted,
) -> BTreeMap<String, String> {
	let at = undo_moves_at(place, moves, &mut reverted.skipped);
	reverted
		.moved
		.extend(at.iter().map(|(from, to)| (from.clone(), to.clone())));
	at
}

/// Where a move puts a copy aside while the others are moved: a temporary name of its own,
/// never one that writing a file at its path uses and clears.
pub(super) fn aside_for(source: &Path) -> PathBuf {
	let name = source.file_name().map(std::ffi::OsStr::as_encoded_bytes);
	let mut hasher = blake3::Hasher::new();
	hasher.update(b"moved aside\0");
	hasher.update(name.unwrap_or_default());
	let digest = hasher.finalize().to_hex();
	source.with_file_name(format!(".nib-tree-{}", &digest[..16]))
}

/// Where, in a place's folder, the copy at the path `at` is while it is aside.
pub(super) fn aside_path(at: &str) -> String {
	let (folder, name) = split(at);
	let aside = aside_for(Path::new(name));
	joined(folder, &aside.to_string_lossy())
}

/// Removes the folders above `deleted`, below the place `root`, that its deletion left empty,
/// from the innermost, up to one of those that `stay`, each saved into the folder that held it.
fn remove_emptied(root: &Path, deleted: &Path, stay: &BTreeSet<PathBuf>) {
	for folder in deleted.ancestors().skip(1) {
		let is_above = folder != root && folder.starts_with(root);
		if !is_above || stay.contains(folder) || fs::remove_dir(folder).is_err() {
			break;
		}
		sync_folder_of(folder);
	}
}

/// Whether the space holds a path, then or now, which no copy set aside may take.
pub(super) type Held<'a> = &'a dyn Fn(&str) -> bool;

/// Copies to delete, each at its path, with whether it holds what no version does.
type ToDelete = Vec<(String, Found, bool)>;

/// Deletes the copies of a `plan`, each at a path, and the folders they leave empty but those
/// that `stay`, and says of each what came of it, with the save it is `kept` as.
fn delete_copies(
	root: &Path,
	plan: ToDelete,
	(kept, stay): (&BTreeMap<String, SaveId>, &BTreeSet<PathBuf>),
	removed: &mut CopiesRemoved,
) {
	for (path, found, _) in plan {
		// Deleted only if it is still the copy read, as a save made meanwhile replaces it.
		if !still_the_copy(&found) {
			(removed.skipped).push((path, "it changed meanwhile".to_owned()));
			continue;
		}
		match fs::remove_file(&found.on_disk) {
			Ok(()) => {
				sync_folder_of(&found.on_disk);
				remove_emptied(root, &found.on_disk, stay);
				(removed.kept).extend(kept.get(&path).map(|save| (path.clone(), *save)));
				removed.removed.push(path);
			}
			Err(error) => removed.skipped.push((path, error.to_string())),
		}
	}
}

/// Whether the copy that `found` is is still as it was read: the same file, of the same size
/// and time, as a save made meanwhile replaces it.
pub(super) fn still_the_copy(found: &Found) -> bool {
	look(&found.on_disk).is_ok_and(|now| {
		now.identity == found.identity && now.size == found.size && now.modified == found.modified
	})
}

/// Moves the copy that `found` is, with edits not committed, beside its path `path`, before
/// a restore writes there: as `NAME.orig`, or the first free of `NAME.orig-2` to
/// `NAME.orig-99` that is no path `held` by the folder, marked first, so that no commit takes
/// it in, whatever stops the restore; and only if it is still the copy read. Returns where it
/// is now, or why it stays.
fn set_aside(
	(index, layout): (&Index, &Layout),
	(folder, place): (EntityId, Place<'_>),
	(path, held): (&str, Held<'_>),
	found: &Found,
) -> Result<Result<String, String>, NodeError> {
	let Some(beside) = (1..=99)
		.map(|number| match number {
			1 => format!("{path}.orig"),
			_ => format!("{path}.orig-{number}"),
		})
		.find(|name| !held(name) && located(place.root, name, place.apart) == Located::Absent)
	else {
		return Ok(Err(format!(
			"{path}.orig and the names after it are taken, so its edits stay"
		)));
	};
	let mark = marked_at(layout, &beside);
	index.mark(
		folder,
		&mark,
		"NibKeep wrote it, the edits a restore took from the copy",
	)?;
	let moved = if still_the_copy(found) {
		move_into_place(place, &found.on_disk, &beside)
	} else {
		Err("it changed meanwhile".to_owned())
	};
	if let Err(why) = moved {
		index.unmark(folder, &[mark])?;
		return Ok(Err(why));
	}
	Ok(Ok(beside))
}

/// The path by which the index marks what is at `at` on the disk: the held one, so that the
/// mark goes along with a folder that the person moves.
fn marked_at(layout: &Layout, at: &str) -> String {
	layout.held_path(at).unwrap_or_else(|| at.to_owned())
}

/// What a restore writes at a path: the version, whether it is of a secret file, and the copy
/// that is there, with whether that has edits not committed.
type ToRestore = (String, Version, bool, Option<(Found, bool)>);

/// The copies that a restore writes over, each with whether it has edits.
fn copies_in(plan: &[ToRestore]) -> impl Iterator<Item = (&str, &Found, bool)> {
	(plan.iter()).filter_map(|(at, _, _, there)| {
		let (found, edited) = there.as_ref()?;
		Some((at.as_str(), found, *edited))
	})
}

/// Deletes those of these folders that are left empty, the innermost first, and returns them.
fn delete_emptied<'a>(place: Place<'_>, mut emptied: Vec<&'a String>) -> Vec<&'a String> {
	emptied.sort_by_key(|folder| std::cmp::Reverse(folder.matches('/').count()));
	let mut cleared = Vec::new();
	for folder in emptied {
		if let Located::Here(on_disk) = located(place.root, folder, place.apart)
			&& fs::remove_dir(&on_disk).is_ok()
		{
			sync_folder_of(&on_disk);
			cleared.push(folder);
		}
	}
	cleared
}

/// Puts back at `path` the edits that [`set_aside`] moved to `beside`, where nothing came
/// meanwhile, once writing the version there failed, and takes the mark away.
fn bring_back(
	(index, layout): (&Index, &Layout),
	(folder, place): (EntityId, Place<'_>),
	(path, beside): (&str, &str),
	found: &Found,
) -> Result<(), NodeError> {
	if located(place.root, path, place.apart) == Located::Absent
		&& rename_new(&place.root.join(beside), &found.on_disk).is_ok()
	{
		sync_folder_of(&found.on_disk);
		index.unmark(folder, &[marked_at(layout, beside)])?;
	}
	Ok(())
}

/// Moves copies, all at once: each goes to a name of its own beside it first, then to where
/// it goes, so that swaps, chains and changes of case alone never meet each other. Returns
/// where each copy went, by where it was; what could not move is in `skipped`, with why.
pub(super) fn undo_moves_at(
	place: Place<'_>,
	moves: &[(String, String)],
	skipped: &mut Vec<(String, String)>,
) -> BTreeMap<String, String> {
	let mut aside = Vec::new();
	for (from, to) in moves {
		let source = match located(place.root, from, place.apart) {
			Located::Here(source) => source,
			Located::Absent => {
				skipped.push((from.clone(), "its copy is not here".to_owned()));
				continue;
			}
			Located::Unknown(why) => {
				skipped.push((from.clone(), why));
				continue;
			}
		};
		// One that is aside already waits there.
		let is_aside = is_temporary(split(from).1);
		let temporary = if is_aside {
			source.clone()
		} else {
			aside_for(&source)
		};
		if !is_aside && rename_new(&source, &temporary).is_err() {
			skipped.push((from.clone(), "it could not be moved".to_owned()));
			continue;
		}
		aside.push((from, to, source, temporary));
	}
	let mut at = BTreeMap::new();
	for (from, to, source, temporary) in aside {
		match move_into_place(place, &temporary, to) {
			Ok(()) => {
				// Saved before the index records the move, which a power cut must not keep
				// without it.
				sync_folder_of(&source);
				at.insert(from.clone(), to.clone());
			}
			Err(why) => {
				// Back where it was, unless something took that place too: then it waits, and
				// goes back once the place is free, as after a crash.
				let why = match rename_new(&temporary, &source) {
					Ok(()) => why,
					Err(_) => format!(
						"{why}, and it could not go back, so it waits as {}",
						temporary.display()
					),
				};
				skipped.push((from.clone(), why));
			}
		}
	}
	at
}

impl Library {
	/// Undoes a revision's edit of the file `entity` whose copy is at `path`: writes its
	/// version from before, or that version merged three ways with what later revisions
	/// changed; where they clash, keeps the conflict in the index, which the person settles
	/// as any other, with text marked in the copy, and anything else left as it is.
	fn undo_edit(
		&self,
		space: SpaceId,
		(place, index, folder): (Place<'_>, &Index, EntityId),
		((path, entity, entry), secret): (Copied<'_>, bool),
		(before, after): &(Version, Version),
		reverted: &mut Reverted,
	) -> Result<(), NodeError> {
		if secret && !self.secrets_unlocked(space) {
			let why = "a secret file, which is written only with the secrets unlocked".to_owned();
			reverted.skipped.push((path.to_owned(), why));
			return Ok(());
		}
		let on_disk = match located(place.root, path, place.apart) {
			Located::Here(on_disk) => on_disk,
			Located::Absent => {
				let why = "its copy is not here".to_owned();
				reverted.skipped.push((path.to_owned(), why));
				return Ok(());
			}
			Located::Unknown(why) => {
				reverted.skipped.push((path.to_owned(), why));
				return Ok(());
			}
		};
		let found = match look(&on_disk) {
			Ok(found) => found,
			Err(why) => {
				reverted.skipped.push((path.to_owned(), why));
				return Ok(());
			}
		};
		match self.merge_back(space, &found, (before, after), secret) {
			Ok(Merged::Unchanged) => {}
			Ok(Merged::Clean(content)) => {
				match self.write_over(space, &found, &content.as_content(secret)) {
					Ok(()) => reverted.written.push(path.to_owned()),
					Err(why) => reverted.skipped.push((path.to_owned(), why)),
				}
			}
			Ok(Merged::Clashed(clashed, executable)) => {
				let left = match &clashed.marked {
					Some(marked) => Version::File {
						content: nibkeep_base::Hash::of(marked),
						executable,
					},
					None => clashed.ours.version.with_bit(executable),
				};
				let (held, heads) = match entry {
					Some((held, entry)) => (held.clone(), entry.heads.clone()),
					None => (path.to_owned(), BTreeSet::new()),
				};
				let undoing = (entity, secret, heads);
				let conflict = self.revert_conflict(space, undoing, &clashed, &left)?;
				// Kept first, so that no commit takes in its markers, whatever stops the revert.
				index.keep_conflict(folder, &held, &conflict)?;
				let written = match &clashed.marked {
					Some(marked) => {
						let content = Content::bytes(marked, executable, secret);
						self.write_over(space, &found, &content)
					}
					None => Ok(()),
				};
				match written {
					Ok(()) => reverted.conflicts.push(path.to_owned()),
					Err(why) => {
						index.forget_conflicts(folder, &[held])?;
						reverted.skipped.push((path.to_owned(), why));
					}
				}
			}
			Err(why) => reverted.skipped.push((path.to_owned(), why)),
		}
		Ok(())
	}

	/// The conflict of undoing a revision of a file: the version it made as the base, the copy
	/// as this side, and the version from before as the other.
	fn revert_conflict(
		&self,
		space: SpaceId,
		(entity, secret, heads): (EntityId, bool, BTreeSet<StatementId>),
		clashed: &Clashed,
		left: &Version,
	) -> Result<Unsettled, NodeError> {
		let bit = super::compare::is_executable(Some(left));
		let stage = |piece: &Piece| self.stage_of(space, (piece.clone(), bit), secret);
		let content = |piece: &Piece| match piece.version {
			Version::File { content, .. } => Some(content),
			Version::Link { .. } => None,
		};
		let sources = [
			clashed.base.as_ref(),
			Some(&clashed.ours),
			Some(&clashed.theirs),
		]
		.into_iter()
		.flatten()
		.filter_map(content)
		.collect();
		Ok(Unsettled {
			entity,
			clashes: super::index::Clashes {
				revert: true,
				..super::index::Clashes::default()
			},
			settled: false,
			edited: true,
			in_space: false,
			secret,
			emptied: false,
			heads: heads.clone(),
			before: heads,
			others: Vec::new(),
			sources,
			left: Some(left.clone()),
			base: clashed.base.as_ref().map(stage).transpose()?,
			ours: Some(stage(&clashed.ours)?),
			theirs: Some(stage(&clashed.theirs)?),
		})
	}

	/// What undoing an edit makes of a copy: the version from before, if the copy holds what
	/// the revision made; or else that version merged three ways with what the copy holds,
	/// by lines, and by words where the text is UTF-8, so that text in any encoding stays as
	/// it is. The executable bit merges three ways too: what later revisions set stays.
	fn merge_back(
		&self,
		space: SpaceId,
		found: &Found,
		(before, after): (&Version, &Version),
		secret: bool,
	) -> Result<Merged, String> {
		let holds = copy_version(found).ok_or("it cannot be read")?;
		let whole = |executable: bool| {
			let found = Clashed {
				base: Some(Piece::whole(after)),
				ours: Piece::whole(&holds),
				theirs: Piece::whole(before),
				marked: None,
			};
			Merged::Clashed(Box::new(found), executable)
		};
		let (
			Version::File {
				content: was,
				executable: was_executable,
			},
			Version::File {
				content: became,
				executable: became_executable,
			},
		) = (before, after)
		else {
			// Links: the target from before, if the copy holds the revision's.
			return Ok(if holds == *before {
				Merged::Unchanged
			} else if same_content(&holds, after) {
				Merged::Clean(Owned::Version(before.clone()))
			} else {
				whole(false)
			});
		};
		let holds_executable = found.executable.unwrap_or(*became_executable);
		let executable = if holds_executable == *became_executable {
			*was_executable
		} else {
			holds_executable
		};
		let wanted = Version::File {
			content: *was,
			executable,
		};
		if holds == wanted {
			return Ok(Merged::Unchanged);
		}
		if same_content(&holds, after) {
			return Ok(Merged::Clean(Owned::Version(wanted)));
		}
		if found.kind != FoundKind::File {
			return Ok(whole(executable));
		}
		let was_bytes = self.version_bytes(space, was, secret).ok().flatten();
		let became_bytes = self.version_bytes(space, became, secret).ok().flatten();
		let mut ours = Vec::new();
		let read = open_found(found)
			.and_then(|file| {
				io::Read::read_to_end(&mut io::Read::take(file, READ_LIMIT + 1), &mut ours)
			})
			.map_err(|error| error.to_string())?;
		let (Some(was_bytes), Some(became_bytes), true) =
			(was_bytes, became_bytes, read as u64 <= READ_LIMIT)
		else {
			// Too large to merge, or a version this device does not hold.
			return Ok(whole(executable));
		};
		let (base, mine, theirs) = (
			Piece::of_bytes(became_bytes),
			Piece::of_bytes(ours),
			Piece::of_bytes(was_bytes),
		);
		Ok(match merge(Some(&base), &mine, &theirs) {
			Merge::Clean(Piece {
				text: Some(text), ..
			}) => Merged::Clean(Owned::Bytes(text, executable)),
			Merge::Clean(piece) => {
				Merged::Clean(Owned::Version(piece.version.with_bit(executable)))
			}
			Merge::Clash(found) => Merged::Clashed(found, executable),
		})
	}

	/// Writes `content` at the path `path` of the place, where nothing is, as
	/// [`Library::place_new`] does.
	pub(super) fn write_new(
		&self,
		space: SpaceId,
		place: Place<'_>,
		path: &str,
		content: &Content<'_>,
	) -> Result<Found, String> {
		Self::place_new(place, path, |target| {
			let temporary = temporary_for(target, "tree");
			remove_leftover(&temporary);
			let made = self
				.write_temporary(space, content, &temporary)
				.and_then(|()| {
					// The copy beside its place is in the place's folder, then, and so is its
					// place: a link that comes later leads to no such copy.
					if !goes_through_folders(place.root, target) {
						return Err(THROUGH_A_LINK.to_owned());
					}
					put_in_place(&temporary, target).map_err(|error| not_placed(&error))
				});
			if made.is_err() {
				remove_leftover(&temporary);
			}
			made
		})
	}

	/// Has `make` make a file or a link at the path `path` of the place, where nothing is, as
	/// it is given on the disk: never through a link, outside the place, or into `.nib`, a
	/// `.git` or the library's own folder. Returns what is there then, or why nothing is.
	pub(super) fn place_new(
		place: Place<'_>,
		path: &str,
		make: impl FnOnce(&Path) -> Result<(), String>,
	) -> Result<Found, String> {
		let (folder, name) = split(path);
		let (_, mut targets) = Self::places_for(place, (folder, &[name]))?;
		let target = targets
			.pop()
			.unwrap_or_else(|| Err(IN_ITS_PLACE.to_owned()))?;
		arrive(&target);
		make(&target)?;
		look(&target)
	}

	/// Where new files with these names go in the folder at the path `folder` of the place, as
	/// [`Library::place_new`] says, with the folder, which is made if it is not there.
	pub(super) fn places_for(
		place: Place<'_>,
		(folder, names): (&str, &[&str]),
	) -> Result<(PathBuf, Vec<Result<PathBuf, String>>), String> {
		const NO_NAME_HERE: &str = "this system cannot write its name";
		let blocked = |why| match why {
			Blocked::Taken => IN_ITS_PLACE.to_owned(),
			Blocked::Unsafe => "its way goes through a link, or into the library".to_owned(),
		};
		if !(folder.is_empty() || folder.split('/').all(fits_this_system)) {
			return Err(NO_NAME_HERE.to_owned());
		}
		let find = || places_for_new(place.root, (folder, names), place.apart).map_err(blocked);
		let (at, targets) = find()?;
		if fs::symlink_metadata(&at).is_err() {
			make_folders(&at).map_err(|error| error.to_string())?;
			// What made the folders may have raced a link into them.
			if find()? != (at.clone(), targets.clone()) {
				return Err(THROUGH_A_LINK.to_owned());
			}
		}
		let targets = (names.iter().zip(targets))
			.map(|(name, target)| {
				if fits_this_system(name) {
					target.map_err(blocked)
				} else {
					Err(NO_NAME_HERE.to_owned())
				}
			})
			.collect();
		Ok((at, targets))
	}

	/// Writes `content` over the copy that `found` is, if it is still that copy, as it was
	/// read: written beside it first, then put in its place at once, so that the copy stays
	/// as it is if writing fails.
	pub(super) fn write_over(
		&self,
		space: SpaceId,
		found: &Found,
		content: &Content<'_>,
	) -> Result<(), String> {
		let target = &found.on_disk;
		let temporary = temporary_for(target, "tree");
		remove_leftover(&temporary);
		let placed = self
			.write_temporary(space, content, &temporary)
			.and_then(|()| {
				if !still_the_copy(found) {
					return Err("it changed meanwhile".to_owned());
				}
				fs::rename(&temporary, target).map_err(|error| error.to_string())
			});
		if placed.is_err() {
			remove_leftover(&temporary);
		} else {
			sync_folder_of(target);
		}
		placed
	}

	/// Writes `content` at `temporary`, which nothing is at: a link, or a file saved to the
	/// disk, executable as it says.
	fn write_temporary(
		&self,
		space: SpaceId,
		content: &Content<'_>,
		temporary: &Path,
	) -> Result<(), String> {
		match content {
			Content::Version(Version::Link { target })
			| Content::Secret(Version::Link { target }) => make_link(target, temporary),
			Content::Version(Version::File {
				content,
				executable,
			}) => self
				.blob_into(space, content, temporary)
				.and_then(|()| set_executable(temporary, *executable)),
			Content::Secret(Version::File {
				content,
				executable,
			}) => self
				.secret_blob_into(space, content, temporary)
				.and_then(|()| set_executable(temporary, *executable)),
			Content::Bytes(bytes, executable) => bytes_into(bytes, temporary, false)
				.and_then(|()| set_executable(temporary, *executable)),
			Content::SecretBytes(bytes, executable) => bytes_into(bytes, temporary, true)
				.and_then(|()| set_executable(temporary, *executable)),
			Content::Save(save) => self.save_into(save, temporary),
		}
	}

	/// Writes the content of a secret file with the hash `content`, from the store, into the
	/// new file `temporary`, which only its owner may read on Unix, checked against its hash,
	/// and saves it to the disk: only with the secrets unlocked, and only content sealed for
	/// the secrets.
	fn secret_blob_into(
		&self,
		space: SpaceId,
		content: &nibkeep_base::Hash,
		temporary: &Path,
	) -> Result<(), String> {
		if !self.secrets_unlocked(space) {
			return Err(
				"a secret file, which is written only with the secrets unlocked".to_owned(),
			);
		}
		let open = self.space(space).map_err(|error| error.to_string())?;
		let gone = || "this device holds no copy of its content".to_owned();
		let is_held = open.stored.has_secret_blob_key(content)
			&& (open.stored.holds_blob(content)).map_err(|error| error.to_string())?;
		if !is_held {
			return Err(gone());
		}
		let mut reader = open.stored.open_blob(content).map_err(|_| gone())?;
		let mut file = new_file(temporary, true).map_err(|error| error.to_string())?;
		let matches =
			copy_checked(&mut reader, &mut file, content).map_err(|error| error.to_string())?;
		if !matches {
			return Err("its content does not match its hash".to_owned());
		}
		file.sync_all().map_err(|error| error.to_string())
	}

	/// The content with the hash `content` of a version, as this device holds it, if no larger
	/// than a merge reads: of a secret file only with the secrets unlocked, and only content
	/// sealed for the secrets; of another, only content sealed for every replica.
	pub(super) fn version_bytes(
		&self,
		space: SpaceId,
		content: &nibkeep_base::Hash,
		secret: bool,
	) -> Result<Option<Vec<u8>>, NodeError> {
		if !secret {
			return self.content_bytes(space, content);
		}
		if !self.secrets_unlocked(space) {
			return Ok(None);
		}
		let open = self.space(space)?;
		if !open.stored.has_secret_blob_key(content) || !open.stored.holds_blob(content)? {
			return Ok(None);
		}
		let reader = open.stored.open_blob(content)?;
		let mut bytes = Vec::new();
		let read = io::Read::read_to_end(&mut io::Read::take(reader, READ_LIMIT + 1), &mut bytes)
			.map_err(|_| NodeError::Store(nibkeep_store::StoreError::DamagedBlob))?;
		if read as u64 > READ_LIMIT || nibkeep_base::Hash::of(&bytes) != *content {
			return Ok(None);
		}
		Ok(Some(bytes))
	}

	/// Writes the content with the hash `content`, from the store, into the new file
	/// `temporary`, checked against its hash, and saves it to the disk.
	fn blob_into(
		&self,
		space: SpaceId,
		content: &nibkeep_base::Hash,
		temporary: &Path,
	) -> Result<(), String> {
		let open = self.space(space).map_err(|error| error.to_string())?;
		// Only content sealed for every replica: a secret file's copy of the same content is
		// sealed for the secrets, and never written in plain.
		let mut reader = open
			.open_ordinary(content)
			.map_err(|_| "this device holds no copy of its content".to_owned())?;
		let mut file = File::create_new(temporary).map_err(|error| error.to_string())?;
		let matches =
			copy_checked(&mut reader, &mut file, content).map_err(|error| error.to_string())?;
		if !matches {
			return Err("its content does not match its hash".to_owned());
		}
		file.sync_all().map_err(|error| error.to_string())
	}
}

/// Makes `folder` and the folders above it that are missing, each saved into the folder that
/// holds it, so that a power cut never keeps a copy recorded in a folder that it loses.
pub(super) fn make_folders(folder: &Path) -> io::Result<()> {
	let missing: Vec<&Path> = folder
		.ancestors()
		.take_while(|at| fs::symlink_metadata(at).is_err())
		.collect();
	fs::create_dir_all(folder)?;
	for made in missing.iter().rev() {
		sync_folder_of(made);
	}
	Ok(())
}

/// Why a copy was not written where a link is on its way.
const THROUGH_A_LINK: &str = "its way goes through a link";

/// Why a copy was not written or moved where something else is.
const IN_ITS_PLACE: &str = "something is in its place";

/// Why a copy could not be put in its place, which must be free.
pub(super) fn not_placed(error: &io::Error) -> String {
	match error.kind() {
		io::ErrorKind::AlreadyExists => IN_ITS_PLACE.to_owned(),
		_ => error.to_string(),
	}
}

/// Moves what is at `temporary`, beside a copy, to the path `to` of the folder, which must be
/// free: never through a link, into the library, nor onto something.
fn move_into_place(place: Place<'_>, temporary: &Path, to: &str) -> Result<(), String> {
	let blocked = |_| IN_ITS_PLACE.to_owned();
	let target = place_for_new(place.root, to, place.apart).map_err(blocked)?;
	if let Some(parent) = target.parent() {
		make_folders(parent).map_err(|error| error.to_string())?;
	}
	// What made the folders may have raced a link into them, or something into its place.
	if place_for_new(place.root, to, place.apart).as_ref() != Ok(&target) {
		return Err(IN_ITS_PLACE.to_owned());
	}
	rename_new(temporary, &target).map_err(|error| not_placed(&error))?;
	// A link that came in place of a folder on its way took it elsewhere.
	if !goes_through_folders(place.root, &target) {
		let _ = rename_new(&target, temporary);
		return Err(IN_ITS_PLACE.to_owned());
	}
	sync_folder_of(&target);
	Ok(())
}

/// What undoing an edit makes of a copy.
enum Merged {
	/// The copy holds the version from before already.
	Unchanged,
	/// What to write, cleanly.
	Clean(Owned),
	/// A clash, with the executable bit that merged: text gets Git's conflict markers, and
	/// anything else stays as the copy has it.
	Clashed(Box<Clashed>, bool),
}

/// Content to write that this module owns.
enum Owned {
	Version(Version),
	Bytes(Vec<u8>, bool),
}

impl Owned {
	fn as_content(&self, secret: bool) -> Content<'_> {
		match self {
			Self::Version(version) => Content::of(version, secret),
			Self::Bytes(bytes, executable) => Content::bytes(bytes, *executable, secret),
		}
	}
}

/// The version that the copy at `path` on the disk last held as the index says, or else, as
/// the space holds it.
pub(super) fn recorded_version<'a>(
	(entries, now, layout): (&'a BTreeMap<String, Entry>, &'a FolderState, &Layout),
	path: &str,
) -> Option<&'a Version> {
	let entry = (layout.held_path(path)).and_then(|held| entries.get(&held));
	entry.map(|entry| &entry.version).or_else(|| {
		let current = now.by_path.get(&layout.space_path(now, path));
		current.and_then(|current| current.version.as_ref())
	})
}

/// Whether the index has an entry of a copy at `path` on the disk.
pub(super) fn written_at(entries: &BTreeMap<String, Entry>, layout: &Layout, path: &str) -> bool {
	(layout.held_path(path)).is_some_and(|held| entries.contains_key(&held))
}

/// The version that a copy holds, as reading it tells; `None` if it cannot be read.
pub(super) fn copy_version(found: &Found) -> Option<Version> {
	match &found.kind {
		FoundKind::Link(target) => Some(Version::Link {
			target: target.clone(),
		}),
		FoundKind::File => hash_found(found).ok().map(|content| Version::File {
			content,
			executable: found.executable.unwrap_or(false),
		}),
	}
}

/// Whether a copy holds `recorded`: the same content or target, and where the system keeps
/// executable bits, the same bit.
pub(super) fn same_version(found: &Found, holds: &Version, recorded: &Version) -> bool {
	if found.executable.is_some() {
		holds == recorded
	} else {
		same_content(holds, recorded)
	}
}

/// The files and links that a folder's state holds at the paths that `under` tells, or, if it
/// holds none and `deleted` says so, those deleted there: each at its path on the disk, with
/// its version, if its content was not purged, and whether it is secret.
fn held_under(
	state: &FolderState,
	folders: &BTreeMap<String, String>,
	under: impl Fn(&str) -> bool,
	deleted: bool,
) -> Vec<(String, Option<Version>, bool)> {
	let held = |at: &BTreeMap<String, Current>| -> Vec<(String, Option<Version>, bool)> {
		(at.iter())
			.filter(|(path, _)| under(path))
			.map(|(path, current)| {
				let secret = state.is_secret(current.entity);
				(on_disk(folders, path), current.version.clone(), secret)
			})
			.collect()
	};
	let there = held(&state.by_path);
	if there.is_empty() && deleted {
		return held(&state.deleted);
	}
	there
}

/// Why a file that was at a path of the folder already stays out of commits: it cannot be
/// read.
const UNREADABLE: &str =
	"it was there and could not be read; it stays out of commits until you rename or delete it";

/// Why a file that was at a path of the folder already stays out of commits: the folder's
/// rules would make it secret, where the space's file is not.
const WOULD_BE_SECRET: &str = "it was there, and would be a secret file where the space's is not; it stays out of commits until you rename or delete it";

impl Taken {
	/// What is taken, but a copy that holds neither the space's version nor an older one,
	/// where the folder's rules would make it secret, `would_be_secret`: it is marked instead,
	/// so that no commit records it as a version of the folder's ordinary file.
	fn unless_secret(self, would_be_secret: bool) -> Self {
		match self {
			Taken::Copy(Kept::Differing, _) if would_be_secret => {
				Taken::Marked(WOULD_BE_SECRET.to_owned())
			}
			taken => taken,
		}
	}
}

/// Whether a folder on the disk to write into holds anything; one that is not there is made.
fn holds_anything(folder: &Path) -> Result<bool, NodeError> {
	match fs::read_dir(folder) {
		Ok(mut entries) => Ok(entries.next().is_some()),
		Err(error) if error.kind() == io::ErrorKind::NotFound => {
			fs::create_dir_all(folder).map_err(NodeError::file(folder))?;
			Ok(false)
		}
		Err(error) => Err(NodeError::file(folder)(error)),
	}
}

/// Whether two versions hold the same content or target, whatever their executable bits.
fn same_content(a: &Version, b: &Version) -> bool {
	super::compare::same_content(a, b)
}

/// Writes bytes into the new file `temporary`, which only its owner may read on Unix if
/// `private` says so, and saves it to the disk.
pub(super) fn bytes_into(bytes: &[u8], temporary: &Path, private: bool) -> Result<(), String> {
	let mut file = new_file(temporary, private).map_err(|error| error.to_string())?;
	file.write_all(bytes)
		.and_then(|()| file.sync_all())
		.map_err(|error| error.to_string())
}

/// Makes the new file `temporary`, which only its owner may read on Unix if `private` says
/// so.
fn new_file(temporary: &Path, private: bool) -> io::Result<File> {
	let mut options = File::options();
	options.write(true).create_new(true);
	#[cfg(unix)]
	if private {
		std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
	}
	#[cfg(not(unix))]
	let _ = private;
	options.open(temporary)
}

/// Makes a file executable, or not, where the system keeps the bit.
#[cfg_attr(
	not(unix),
	expect(clippy::unnecessary_wraps, reason = "it can fail only on Unix")
)]
pub(super) fn set_executable(path: &Path, executable: bool) -> Result<(), String> {
	#[cfg(unix)]
	{
		use std::os::unix::fs::PermissionsExt;
		let mode = fs::metadata(path)
			.map_err(|error| error.to_string())?
			.permissions()
			.mode();
		let mode = if executable {
			mode | ((mode & 0o444) >> 2)
		} else {
			mode & !0o111
		};
		fs::set_permissions(path, fs::Permissions::from_mode(mode))
			.map_err(|error| error.to_string())
	}
	#[cfg(not(unix))]
	{
		let _ = (path, executable);
		Ok(())
	}
}

/// Makes a symbolic link at `at` to `target`, as it was written; where the system cannot,
/// as Windows without leave, says so.
pub(super) fn make_link(target: &str, at: &Path) -> Result<(), String> {
	#[cfg(unix)]
	{
		std::os::unix::fs::symlink(target, at).map_err(|error| error.to_string())
	}
	#[cfg(windows)]
	{
		std::os::windows::fs::symlink_file(target.replace('/', "\\"), at)
			.map_err(|error| format!("this system made no link: {error}"))
	}
	#[cfg(not(any(unix, windows)))]
	{
		let _ = (target, at);
		Err("this system makes no links".to_owned())
	}
}
