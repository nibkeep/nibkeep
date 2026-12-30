//! Taking a folder of a space off this device's disk again: its place ends, and the copies that
//! the space holds go, once nothing in the place is left to record.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use nibkeep_base::{EntityId, SpaceId};
use nibkeep_crypto::rand_core::CryptoRng;

use super::commit::deleting;
use super::index::Entry;
use super::locate::{Listings, Located, located_in};
use super::own;
use super::walk::look;
use super::write::{Place, copy_version, same_version, still_the_copy};
use crate::library::Library;
use crate::library::checkouts::sync_folder_of;
use crate::{NodeError, pointer};

/// What taking a folder off this device did ([`Library::take_away_place`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TakenAway {
	/// Where it was. The folder there stays, for the caller to remove if it holds nothing now.
	pub directory: PathBuf,
	/// How many copies of files and links went from the disk.
	pub removed: usize,
	/// The copies that stay, by path, as they changed meanwhile or cannot be deleted. The
	/// space holds what each held before.
	pub left: Vec<String>,
}

impl Library {
	/// Takes the folder of a space off this device: ends its place, as [`Library::end_place`]
	/// does, and deletes the copies that hold what the space does, and the folders that then
	/// hold nothing. The rest stays as the person's own: what `.nibignore` files leave out,
	/// what no commit can take, and Git repositories. So does a `.nib` file that led commands
	/// there to this library go. Nothing is deleted in the space.
	///
	/// It refuses while something in the place is not recorded, or may not be, as a file that
	/// another program keeps from being read.
	///
	/// # Errors
	///
	/// Returns [`NodeError::PlaceNotRecorded`] with what is not recorded;
	/// [`NodeError::NoPlaceHere`] if the folder has no place on this device,
	/// [`NodeError::PlaceGone`] if its place is gone, where [`Library::end_place`] is what is
	/// left to do; and an error if the space or the index cannot be read or written.
	pub fn take_away_place(
		&mut self,
		space: SpaceId,
		folder: EntityId,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<TakenAway, NodeError> {
		self.check_not_revoked(space)?;
		let _locked = self.lock_places()?;
		let folder = self.space(space)?.stored.log().state().canonical(folder)?;
		let kept = self.kept_at(space, folder)?;
		let root = kept.directory;
		let index = self.index()?;
		let purged = self.learn_purges(space, &index)?;
		let at = (folder, root.as_path());
		let state = self.state_in_line(space, at, &index, &purged)?;
		let compared = self.compare(space, at, &state, &index, (&purged, false))?;
		self.take_compared(space, folder, &index, (&state, &compared))?;
		let copies: Vec<(String, Entry)> = (index.entries(folder)?.into_iter())
			.map(|(path, entry)| (compared.layout.disk(&path), entry))
			.collect();
		let held: BTreeSet<&String> = copies.iter().map(|(at, _)| at).collect();
		let unread = (compared.skipped.iter())
			.map(|(at, _)| at)
			.filter(|at| held.contains(at));
		let mut unrecorded: BTreeSet<String> = (compared.pending.iter())
			.map(|pending| pending.path.clone())
			.chain((compared.folders_pending.iter()).map(|folder| format!("{}/", folder.path)))
			.collect();
		unrecorded.extend(unread.cloned());
		if !unrecorded.is_empty() {
			return Err(NodeError::PlaceNotRecorded(
				unrecorded.into_iter().collect(),
			));
		}
		let links: Vec<(String, PathBuf)> = (index.folders(folder)?.into_iter())
			.filter_map(|(path, held)| Some((compared.layout.disk(&path), held.leads_to?)))
			.collect();
		// The place ends first, so that what goes from the disk then is no deletion, also if
		// this is cut short.
		self.commit(space, vec![deleting(kept.place, rng)], wall_millis, rng)?;
		index.forget_place(folder)?;
		let apart = self.apart();
		let place = Place {
			root: &root,
			apart: &apart,
		};
		let mut taken = TakenAway::default();
		let listings = Listings::apart(&apart);
		for (at, entry) in copies {
			match located_in(&listings, &root, &at) {
				Located::Absent => {}
				Located::Here(on_disk) if remove_copy(&on_disk, &entry) => taken.removed += 1,
				Located::Here(_) | Located::Unknown(_) => taken.left.push(at),
			}
		}
		for (at, to) in links {
			// One that stays keeps its folder, and leads where it did.
			let _ = own::unlink(place, &at, &to);
		}
		// The innermost first. One that holds something else stays.
		let mut folders: Vec<&PathBuf> = (compared.folders.values())
			.filter(|folder| **folder != root)
			.collect();
		folders.sort_by_key(|folder| std::cmp::Reverse(folder.components().count()));
		for folder in folders {
			if fs::remove_dir(folder).is_ok() {
				sync_folder_of(folder);
			}
		}
		if let Some(library) = self.library_directory().and_then(Path::parent) {
			pointer::take_away(&root, library);
		}
		taken.directory = root;
		Ok(taken)
	}
}

/// Deletes a copy if it holds what `entry` says it did when it was last recorded or written.
/// It is read for that, as some programs give a file that they changed its old time back, and
/// nothing keeps the edit once it is deleted; but not a file on demand whose content is not
/// here, which holds no edit.
fn remove_copy(on_disk: &Path, entry: &Entry) -> bool {
	let Ok(found) = look(on_disk) else {
		return false;
	};
	let unchanged = if found.away {
		entry.untouched(found.size, found.modified)
	} else {
		copy_version(&found).is_some_and(|holds| same_version(&found, &holds, &entry.version))
	};
	unchanged && still_the_copy(&found) && fs::remove_file(on_disk).is_ok()
}
