//! Committing in a place: what changed in its copy, sealed into the store and recorded by one
//! commit, saved all at once: the change that names the state of the folder, with the message,
//! and then its parts, each about one entity: folders, files and links, Git repositories, and
//! last the deletions ([places] and [one entity per change] in the technical design).
//!
//! [places]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#151-places
//! [one entity per change]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#62-one-entity-per-change

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use nibkeep_base::{EntityId, Hash, SpaceId, StatementId};
use nibkeep_crypto::rand_core::CryptoRng;
use nibkeep_files::name_of_change;
use nibkeep_log::ChangeId;
use nibkeep_model::storage::Statements;
use nibkeep_model::{FieldName, Name, Operation, State, Statement, TypeName, Value, fields};
use nibkeep_std::{
	BUILDS_ON, CONTENT, EXECUTABLE, FILE, FOLDER, LINK_TARGET, MEDIA_TYPE, MESSAGE, MODIFIED,
	PARENT_FOLDER, PARTS, PHOTO, REVISION, REVISION_OF, SECRET_CONTENT, SECRET_FILE, SIZE,
	SYMBOLIC_LINK, UP_TO, VIDEO,
};
use nibkeep_store::{Before, StoreError};
use nibkeep_time::Edtf;

use super::compare::{Pending, PendingFolder, folder_changes, is_executable};
use super::index::{Arrivals, Entry, HeldFolder, Index, Kept, Taken, Taking, Version};
use super::layout::{Layout, is_at_or_within, is_within, renamed};
use super::locate::{Located, located};
use super::pace::Turn;
use super::repositories::{GitRepository, Plan, Scope};
use super::saves::Became;
use super::state::{FolderState, split};
use super::walk::{Found, FoundKind, Number, SavedFile, look, nanos, open_found};
use super::{Change, Commit, Committed, PlaceChange, Purged, on_demand, saves};
use crate::NodeError;
use crate::library::Library;
use crate::library::entities::NewValue;
use crate::library::files::{HEAD, Sniffing, moment};
use crate::library::media::{self, MediaFacts};
use crate::library::policies;
use crate::library::thumbnails::is_picture;

/// What a commit records first where it makes a place, once the lock is held and the types are
/// installed.
pub(super) struct Founding {
	/// What makes the folder, the commit's first part.
	pub(super) folder: Vec<Operation>,
	/// What records its place on this device, which is no part of the commit, and which no
	/// other replica counts.
	pub(super) place: Vec<Operation>,
	/// The place, as the index keeps it.
	pub(super) kept: Kept,
}

/// How long before a version is recorded its file may have been modified for the version's own
/// time to say when, in nanoseconds.
const LATELY_NANOS: i64 = 60_000_000_000;

/// A change to a file or a link, with what sealing its copy found, if it was sealed.
pub(super) type ToRecord = (Pending, Option<Sealed>);

/// What records a change to a file or a link: the entity it leaves at its path, if it leaves
/// one, and the operations.
type Records = (Option<EntityId>, Vec<Operation>);

/// What a commit takes of what changed in a place.
pub(super) struct Takes {
	pub(super) files: Vec<ToRecord>,
	pub(super) folders: Vec<PendingFolder>,
	pub(super) repositories: Plan,
}

impl Takes {
	/// Moves alone.
	pub(super) fn moving(files: Vec<Pending>, folders: Vec<PendingFolder>) -> Self {
		Self {
			files: files.into_iter().map(|pending| (pending, None)).collect(),
			folders,
			repositories: Plan::default(),
		}
	}
}

/// What a commit wrote into the space, for the index to take.
pub(super) struct Written {
	recording: Recording,
	folders: Vec<PendingFolder>,
	repositories: Plan,
	/// The commit, unless nothing was left to record, or it was of a live place.
	saved: Option<Saved>,
	/// Of a live place, the last changes of the space once it was saved, if nothing came
	/// into the space since the copy was compared.
	pub(super) up_to: Option<BTreeSet<ChangeId>>,
}

impl Written {
	/// Whether it was cut short once it was saved, as [`Commit::cut_after`] asks.
	fn is_cut_short(&self) -> bool {
		self.saved.as_ref().is_some_and(|saved| saved.cut_short)
	}
}

/// A change to a file or a link as a commit records it, with the entity it leaves at its path,
/// and its operations.
struct Recorded {
	pending: Pending,
	sealed: Option<Sealed>,
	entity: Option<EntityId>,
	operations: Vec<Operation>,
	/// The ordinary file that it made a secret one at its path, if it did.
	made_secret: Option<EntityId>,
}

/// What a commit records, and what that makes of the place.
#[derive(Default)]
struct Recording {
	/// What each part says, of the entity it is about.
	parts: Vec<(EntityId, Vec<Operation>)>,
	files: Vec<Recorded>,
	/// The held paths of the folders whose moves it records.
	moved: BTreeSet<String>,
	/// The new folders, by path on the disk.
	made: BTreeMap<String, HeldFolder>,
	/// The held paths of the folders it deletes, each with all that was in it.
	deleted: Vec<String>,
}

/// A commit that was saved.
pub(super) struct Saved {
	/// Its entity.
	pub(super) revision: EntityId,
	/// The change that made it.
	pub(super) change: ChangeId,
	/// How many parts it has.
	pub(super) parts: usize,
	/// Whether it stops there, as [`Commit::cut_after`] asks.
	cut_short: bool,
}

/// The entities of the folders that things go into, by path on the disk.
struct Homes<'a> {
	layout: &'a Layout,
	state: &'a FolderState,
	made: &'a BTreeMap<String, HeldFolder>,
}

impl Homes<'_> {
	/// The folder at `at` on the disk where new things go; `None` if the space holds none
	/// there, nor the commit makes one.
	fn of(&self, at: &str) -> Option<EntityId> {
		if let Some(made) = self.made.get(at) {
			return made.entities.first().copied();
		}
		self.layout.entity_at(at).or_else(|| {
			let path = self.layout.space_path(self.state, at);
			self.state.folders.get(&path)?.first().copied()
		})
	}

	/// The home that something at `at` on the disk gets, which is held at `held`: `None` if it
	/// is in the folder that it was in, or one shown as it.
	fn new_home(&self, held: &str, at: &str) -> Option<EntityId> {
		let home = self.of(split(at).0)?;
		let was = self.state.folders.get(split(held).0);
		(!was.is_some_and(|was| was.contains(&home))).then_some(home)
	}
}

impl Library {
	/// Commits what changed in a place's copy at `root`, as [`Library::commit_place`] does,
	/// making the place first if `founding` says.
	pub(super) fn commit_in(
		&mut self,
		space: SpaceId,
		(folder, root): (EntityId, &Path),
		commit: &Commit<'_>,
		founding: Option<Founding>,
		(wall_millis, rng): (u64, &mut impl CryptoRng),
	) -> Result<Committed, NodeError> {
		let index = self.index()?;
		let purged = self.learn_purges(space, &index)?;
		let state = if founding.is_some() {
			FolderState::of_new_folder(folder)
		} else {
			self.state_in_line(space, (folder, root), &index, &purged)?
		};
		// Where content was purged, new files are read too, so that none holding it is
		// sealed again.
		let read_new = !purged.is_empty();
		let mut compared =
			self.compare(space, (folder, root), &state, &index, (&purged, read_new))?;
		if founding.is_none() {
			self.take_compared(space, folder, &index, (&state, &compared))?;
		}
		let found = &compared.repositories;
		let repositories = self.repositories_to_commit(
			space,
			(folder, root, &index),
			(found, commit.described(found), commit),
			(&state, &compared.layout),
			rng,
		)?;
		let whole = compared.known && commit.takes_all();
		if emptied(&compared, &repositories) && !commit.force {
			return Err(NodeError::PlaceEmptied(root.to_path_buf()));
		}
		// Whether the space holds what the copy lacks, which the commit then says.
		let behind = compared.is_behind();
		let mut edits = saves::edits_in(&compared);
		let mut pending = std::mem::take(&mut compared.pending);
		let folders = std::mem::take(&mut compared.folders_pending);
		self.add_made_secret(root, (&state, &compared.layout, commit), &mut pending);
		let (chosen, folders) = chosen(
			(pending, folders),
			(commit, &repositories),
			&compared.layout.new,
		)?;
		let unlocked =
			self.secrets_for_commit(space, &chosen, (&state, commit), (wall_millis, rng))?;
		let (chosen, left) = with_secrets(chosen, (&state, commit), unlocked)?;
		// The index holds the whole copy once nothing of it was left unknown: a commit of
		// some paths leaves the rest as it found them.
		let whole = whole || (commit.takes_all() && commit.force && compared.skipped.is_empty());
		// What each change records, sealed into the store first.
		let files = self.sealing_together(space, |library| {
			library.seal_copies(space, chosen, (&purged, None), (wall_millis, rng))
		})?;
		let taking = Takes {
			files,
			folders,
			repositories,
		};
		if let Some(meanwhile) = commit.meanwhile {
			(meanwhile.0)();
		}
		let place = Committing {
			folder,
			commit,
			state: &state,
			layout: &compared.layout,
			purged: &purged,
			read_at: compared.read_at,
			behind,
			live: false,
		};
		let written = self.save_taken(
			space,
			&place,
			(taking, founding),
			&index,
			(wall_millis, rng),
		)?;
		if written.is_cut_short() {
			return Ok(Committed::default());
		}
		let mut committed = self.take_written(space, &place, written, &index)?;
		if whole {
			index.know(folder)?;
		}
		// What it leaves is still the person's to commit.
		edits.retain(|edit| {
			!committed
				.changes
				.iter()
				.any(|change| change.path == edit.path)
		});
		if commit.takes_all() {
			let left = edits.iter().map(|edit| edit.path.as_str()).collect();
			self.all_recorded_but(folder, &left);
		}
		self.keep_edits((space, folder, &index), edits, &compared);
		committed.left = left;
		Ok(committed)
	}

	/// Saves the commit of what `taking` holds, all of it or nothing, for
	/// [`Library::take_written`] to take into the index.
	///
	/// What came into the space since the copy was compared, as by a sync, is looked at again
	/// in the transaction that saves the commit: if some of it is to what the commit takes, it
	/// is refused with [`NodeError::PlaceStale`], and nothing is saved.
	pub(super) fn save_taken(
		&mut self,
		space: SpaceId,
		place: &Committing<'_>,
		(taking, founding): (Takes, Option<Founding>),
		index: &Index,
		(wall_millis, rng): (u64, &mut impl CryptoRng),
	) -> Result<Written, NodeError> {
		let folder = place.folder;
		let Takes {
			files,
			folders,
			repositories,
		} = taking;
		let seen = if founding.is_some() {
			Taken::default()
		} else {
			self.taken_in(space, folder, index)?
		};
		let (founded, records, kept) = match founding {
			Some(founding) => (Some(founding.folder), founding.place, Some(founding.kept)),
			None => (None, Vec::new(), None),
		};
		let is_new = kept.is_some();
		let (recording, saved, up_to) = self.batch_whole(space, |library| {
			let now = if is_new {
				None
			} else {
				library.state_now(space, folder, place.state, index)?
			};
			let state = now.as_ref().unwrap_or(place.state);
			if let Some(now) = &now {
				let behind = came_to((&files, &folders), (place.state, now), place.layout);
				if !behind.is_empty() {
					return Err(NodeError::PlaceStale(behind));
				}
			}
			let kinds: BTreeSet<TypeName> = (files.iter())
				.filter_map(|(_, sealed)| sealed.as_ref()?.media.kind.clone())
				.collect();
			if !kinds.is_empty() {
				let kinds: Vec<TypeName> = kinds.into_iter().collect();
				library.install_standard(space, &kinds, wall_millis, rng)?;
			}
			let mut recording = library.record_parts(
				space,
				(files, &folders, &repositories),
				(state, place.layout),
				rng,
			)?;
			let mut parts = std::mem::take(&mut recording.parts);
			if let Some(founded) = founded {
				parts.insert(0, (folder, founded));
			}
			if !records.is_empty() {
				library.commit(space, records, wall_millis, rng)?;
			}
			if place.live {
				// Every save is a change by itself, and no commit names them.
				for (_, operations) in parts {
					library.commit(space, operations, wall_millis, rng)?;
				}
				let heads = library.space(space)?.stored.log().heads()?;
				return Ok((recording, None, now.is_none().then_some(heads)));
			}
			if parts.is_empty() {
				return Ok((recording, None, None));
			}
			if !is_new {
				index.about_to_record(folder)?;
			}
			// Named only where the space holds what the committed folder did not show.
			let names = (place.behind || now.is_some()).then_some(&seen);
			let saved = library.save_commit(
				space,
				(folder, place.commit.message, names),
				(parts, place.commit.cut_after),
				(wall_millis, rng),
			)?;
			Ok((recording, Some(saved), None))
		})?;
		if let Some(kept) = kept {
			index.keep_place(space, folder, &kept)?;
		}
		self.settle_commits(space);
		self.migrate_quietly(space, wall_millis, rng);
		Ok(Written {
			recording,
			folders,
			repositories,
			saved,
			up_to,
		})
	}

	/// Takes into the index what a commit recorded, and returns what that was.
	pub(super) fn take_written(
		&self,
		space: SpaceId,
		place: &Committing<'_>,
		written: Written,
		index: &Index,
	) -> Result<Committed, NodeError> {
		let (folder, state) = (place.folder, place.state);
		let Written {
			recording,
			folders,
			repositories,
			saved,
			up_to: _,
		} = written;
		let mut committed = Committed {
			unprotected: unprotected(&recording.files, state, place.purged),
			made_secret: (recording.files.iter())
				.filter_map(|recorded| recorded.made_secret)
				.collect(),
			..Committed::default()
		};
		let (mut after, moved) = place.layout.recorded(&recording.moved, &recording.made);
		let held_now = |held: &str| renamed(held, &moved);
		let (mut removed, mut set, mut settled) = (Vec::new(), BTreeMap::new(), Vec::new());
		let mut secrets = Vec::new();
		let entries = if recording.files.iter().any(|one| one.pending.alone) {
			index.entries(folder)?
		} else {
			BTreeMap::new()
		};
		for one in &recording.files {
			let pending = &one.pending;
			let was = pending.held.as_deref().map(held_now);
			let now = after.held_path(&pending.path);
			if pending.settles.is_some() {
				settled.extend(was.clone());
				settled.extend(now.clone());
			}
			// Of a copy that was moved and edited, the place is recorded by itself. It still
			// holds the version it was edited from, unless the commit records its edit too.
			if pending.alone {
				let entry = pending.held.as_ref().and_then(|held| entries.get(held));
				if let (Some(entry), Some(now)) = (entry, &now) {
					set.entry(now.clone()).or_insert_with(|| entry.clone());
				}
				removed.extend(was.filter(|was| Some(was) != now.as_ref()));
				committed.changes.push(one.change());
				continue;
			}
			match (index_entry(one, state, place.read_at), now) {
				(Some(entry), Some(now)) => {
					removed.extend(was.filter(|was| *was != now));
					if pending.secret
						&& let Version::File { content, .. } = entry.version
					{
						secrets.push((entry.entity, content));
						committed.secret.push(pending.path.clone());
					}
					set.insert(now, entry);
				}
				_ => removed.extend(was),
			}
			committed.changes.push(one.change());
		}
		for deleted in &recording.deleted {
			after.forget(&held_now(deleted));
		}
		let recorded = recorded_folders(&folders, &recording);
		let listed = folder_changes(&recorded, &committed.changes);
		committed.changes.extend(listed);
		committed.changes.sort_by(|a, b| a.path.cmp(&b.path));
		committed.changes.dedup();
		committed.secret.sort();
		committed.secret.dedup();
		let taken = saved.as_ref().map(|saved| Taken {
			up_to: BTreeSet::new(),
			commits: BTreeSet::from([saved.change]),
		});
		let set: Vec<(String, Entry)> = set.into_iter().collect();
		// The commit builds on all that the place had taken in, so it stands for that too.
		index.take(
			folder,
			&Taking {
				renamed: &moved,
				named: &[],
				removed: &removed,
				set: &set,
				folders: Some(&after.held),
				taken: taken.as_ref(),
			},
		)?;
		index.note_pictures(space, &pictures(&recording.files))?;
		index.forget_conflicts(folder, &settled)?;
		self.note_secret_versions(space, (folder, index), secrets)?;
		self.note_became(folder, &became(&recording.files));
		hold(index, folder, &repositories, (&after, &moved))?;
		committed.repositories = (repositories.changes.iter())
			.map(|changed| changed.change.clone())
			.collect();
		if let Some(saved) = saved {
			committed.revision = Some(saved.revision);
			committed.parts = saved.parts;
		}
		Ok(committed)
	}

	/// Whether the space's secrets are unlocked for a commit. A shared space whose secrets
	/// this replica does not hold gets them for the commit's first secret file, as for the
	/// first secret value written there, once the secrets compartment is open. While it is
	/// locked or not set up, the commit asks for it. Where this replica may not set them up,
	/// as for a member who is no admin, the commit fails as setting them up does, unless it
	/// leaves its secret files.
	pub(super) fn secrets_for_commit(
		&mut self,
		space: SpaceId,
		chosen: &[Pending],
		(state, commit): (&FolderState, &Commit<'_>),
		(wall_millis, rng): (u64, &mut impl CryptoRng),
	) -> Result<bool, NodeError> {
		if self.secrets_unlocked(space)
			|| space == self.info.personal
			|| self.secrets_compartment.is_none()
			|| !chosen
				.iter()
				.any(|pending| chosen_secrecy(pending, state, commit))
		{
			return Ok(self.secrets_unlocked(space));
		}
		match self.set_up_space_secrets(space, wall_millis, rng) {
			Ok(()) => Ok(self.secrets_unlocked(space)),
			Err(
				NodeError::AdminsOnly(_)
				| NodeError::SpaceSecretsElsewhere
				| NodeError::SecretsElsewhere,
			) if commit.leave_secrets => Ok(false),
			Err(error) => Err(error),
		}
	}

	/// What a folder holds now, if the space changed since `state` was read of it.
	fn state_now(
		&self,
		space: SpaceId,
		folder: EntityId,
		state: &FolderState,
		index: &Index,
	) -> Result<Option<FolderState>, NodeError> {
		if self.space(space)?.stored.log().heads()? == state.read_up_to {
			return Ok(None);
		}
		self.folder_state_known(space, folder, index).map(Some)
	}

	/// Saves a commit of `folder`: the change that names its state, with `message` and, if the
	/// space holds what the copy did not show, what it had `seen`; and then its `parts`, in
	/// their order. It runs in a batch of the caller's, so nothing of this replica's comes
	/// between them, and all of it is saved or nothing. With `cut_after`, only as many parts
	/// are made.
	pub(super) fn save_commit(
		&mut self,
		space: SpaceId,
		(folder, message, seen): (EntityId, Option<&str>, Option<&Taken>),
		(parts, cut_after): (Vec<(EntityId, Vec<Operation>)>, Option<usize>),
		(wall_millis, rng): (u64, &mut impl CryptoRng),
	) -> Result<Saved, NodeError> {
		// What another device wrote in a type's old shape is no part of the commit: it moves
		// to the newer one once this is saved.
		let was = std::mem::replace(&mut self.migrating, true);
		let saved = self.save_parts(
			space,
			(folder, message, seen),
			(parts, cut_after),
			(wall_millis, rng),
		);
		self.migrating = was;
		saved
	}

	fn save_parts(
		&mut self,
		space: SpaceId,
		(folder, message, seen): (EntityId, Option<&str>, Option<&Taken>),
		(parts, cut_after): (Vec<(EntityId, Vec<Operation>)>, Option<usize>),
		(wall_millis, rng): (u64, &mut impl CryptoRng),
	) -> Result<Saved, NodeError> {
		let count = parts.len();
		let mut values = vec![NewValue::new(REVISION_OF, Value::Reference(folder))];
		if let Some(message) = message.filter(|message| !message.is_empty()) {
			values.push(NewValue::new(MESSAGE, Value::Text(message.to_owned())));
		}
		values.push(NewValue::new(PARTS, Value::Integer(integer(count))));
		for (field, changes) in seen
			.into_iter()
			.flat_map(|seen| [(UP_TO, &seen.up_to), (BUILDS_ON, &seen.commits)])
		{
			for &change in changes {
				values.push(NewValue::new(field.clone(), name_of_change(change)));
			}
		}
		let (revision, operations) = self.new_entity(space, &[REVISION], values, rng)?;
		self.commit(space, operations, wall_millis, rng)?;
		// The change just made, which builds on all others.
		let heads = self.space(space)?.stored.log().heads()?;
		let change = heads.first().copied().ok_or(NodeError::NoSpace(space))?;
		let made = cut_after.map_or(count, |after| count.min(after));
		for (_, operations) in parts.into_iter().take(made) {
			self.commit(space, operations, wall_millis, rng)?;
		}
		debug_assert_eq!(
			self.space(space)?
				.stored
				.log()
				.next_of_author(change, count + 1)
				.map(|next| next.len())
				.ok(),
			Some(made),
			"a commit's parts are the changes made after it"
		);
		Ok(Saved {
			revision,
			change,
			parts: count,
			cut_short: cut_after.is_some(),
		})
	}

	/// What a commit records of what it takes, where the space holds `state` of the folder: the
	/// new and moved folders, each after the one it is in; the files, links and repositories;
	/// and then the deletions, a folder with all that was in it by one change where the commit
	/// deletes all that the space holds in it, so that no deletion takes what nobody saw.
	fn record_parts(
		&self,
		space: SpaceId,
		(files, folders, repositories): (Vec<ToRecord>, &[PendingFolder], &Plan),
		(state, layout): (&FolderState, &Layout),
		rng: &mut impl CryptoRng,
	) -> Result<Recording, NodeError> {
		let space_state = self.space(space)?.stored.log().state();
		let mut recording = Recording::default();
		let deleted = whole_deletions((&files, folders, repositories), state);
		self.record_folders(space, folders, (state, layout), &mut recording, rng)?;
		let homes = Homes {
			layout,
			state,
			made: &recording.made,
		};
		let mut deletions = Vec::new();
		for (pending, sealed) in files {
			let Some((entity, operations)) =
				self.recording(space, &pending, sealed.as_ref(), (state, &homes), rng)?
			else {
				continue;
			};
			// An ordinary file made secret is sealed anew, also where its copy is unchanged.
			let made_secret = pending.entity.filter(|entity| {
				pending.secret
					&& pending.change != Change::Deleted
					&& state.by_entity.contains_key(entity)
					&& !state.is_secret(*entity)
			});
			let goes_with_folder = pending.change == Change::Deleted
				&& (pending.held.as_ref())
					.is_some_and(|held| deleted.iter().any(|folder| is_within(held, folder)));
			if !goes_with_folder {
				let parts = by_entity(&operations, pending.entity.or(entity));
				if pending.change == Change::Deleted {
					deletions.extend(parts);
				} else {
					recording.parts.extend(parts);
				}
			}
			recording.files.push(Recorded {
				pending,
				sealed,
				entity,
				operations,
				made_secret,
			});
		}
		for part in &repositories.parts {
			let mut operations = part.operations.clone();
			if let Some((held, at)) = &part.placed {
				let home = match held {
					Some(held) => homes.new_home(held, at),
					None => homes.of(split(at).0),
				};
				operations.extend(placing(space_state, part.entity, (home, split(at).1), rng)?);
			}
			let goes_with_folder = part
				.deleted
				.as_ref()
				.is_some_and(|held| deleted.iter().any(|folder| is_within(held, folder)));
			if operations.is_empty() || goes_with_folder {
				continue;
			}
			if part.deleted.is_some() {
				deletions.push((part.entity, operations));
			} else {
				recording.parts.push((part.entity, operations));
			}
		}
		for held in deleted {
			for &entity in state.folders.get(&held).into_iter().flatten() {
				deletions.push((entity, vec![deleting(entity, rng)]));
			}
			recording.deleted.push(held);
		}
		recording.parts.extend(deletions);
		Ok(recording)
	}

	/// Seals the copies of the changes chosen into the store; a copy that changed or went since
	/// it was looked at, or holds purged content, is left for the next commit. In a live
	/// place, each is read as [`SavedFile`] does, and once the `turn` is over, the rest is left
	/// too, but for the first.
	pub(super) fn seal_copies(
		&mut self,
		space: SpaceId,
		chosen: Vec<Pending>,
		(purged, turn): (&Purged, Option<Turn<'_>>),
		(wall_millis, rng): (u64, &mut impl CryptoRng),
	) -> Result<Vec<ToRecord>, NodeError> {
		let mut files = Vec::with_capacity(chosen.len());
		for pending in chosen {
			if !files.is_empty() && turn.is_some_and(|turn| turn.is_over()) {
				break;
			}
			let seals = match &pending.change {
				Change::New | Change::Edited | Change::Unknown => true,
				// A move of a copy whose content settles a clash records that content too.
				Change::Moved { .. } => pending.settles.is_some(),
				Change::Deleted | Change::Executable(_) => false,
			};
			let sealed = match &pending.found {
				Some(at) if seals && at.kind == FoundKind::File => {
					let secret = pending.secret;
					let before = match (pending.entity, &pending.base) {
						(Some(entity), Some(Version::File { content, .. })) if !secret => {
							Some(Before {
								entity,
								field: &CONTENT,
								content: *content,
							})
						}
						_ => None,
					};
					match self.seal_copy(space, at, (secret, before, turn), (wall_millis, rng)) {
						Ok(sealed) if !purged.contains(&sealed.hash, secret) => Some(sealed),
						// A copy that changed or went since it was looked at, as an editor's
						// files do, is left for the next commit, and so is purged content.
						Ok(_) | Err(NodeError::File { .. }) => continue,
						Err(error) => return Err(error),
					}
				}
				_ => None,
			};
			files.push((pending, sealed));
		}
		Ok(files)
	}

	/// Adds, for each path that the commit makes secret where the space holds an ordinary file
	/// whose copy is unchanged, the change that makes it a secret file; a changed copy has its
	/// change already.
	pub(super) fn add_made_secret(
		&self,
		root: &Path,
		(state, layout, commit): (&FolderState, &Layout, &Commit<'_>),
		pending: &mut Vec<Pending>,
	) {
		let apart = self.apart();
		for path in &commit.secret {
			let in_space = layout.space_path(state, path);
			let Some(current) = state.by_path.get(&in_space) else {
				continue;
			};
			if state.is_secret(current.entity)
				|| !matches!(current.version, Some(Version::File { .. }))
				|| pending.iter().any(|pending| pending.path == *path)
			{
				continue;
			}
			let Located::Here(on_disk) = located(root, path, &apart) else {
				continue;
			};
			let Ok(at) = look(&on_disk) else {
				continue;
			};
			if at.kind != FoundKind::File {
				continue;
			}
			pending.push(Pending {
				held: layout.held_path(path),
				in_space,
				entity: Some(current.entity),
				found: Some(at),
				base: current.version.clone(),
				heads: state.all_heads(current.entity),
				secret: true,
				..Pending::new(path.clone(), Change::Edited)
			});
		}
		pending.sort_by(|a, b| a.path.cmp(&b.path));
	}

	/// What a commit records of the Git repositories `found` in a place's copy, of those it
	/// chose, if Git was read, which `described` them; nothing otherwise.
	pub(super) fn repositories_to_commit(
		&self,
		space: SpaceId,
		(folder, root, index): (EntityId, &Path, &Index),
		(found, described, commit): (&[String], Option<Vec<GitRepository>>, &Commit<'_>),
		(state, layout): (&FolderState, &Layout),
		rng: &mut impl CryptoRng,
	) -> Result<Plan, NodeError> {
		let Some(described) = described else {
			return Ok(Plan::default());
		};
		let apart = self.apart();
		let scope = Scope {
			root,
			apart: &apart,
			commit,
			state,
			layout,
		};
		self.plan_repositories(space, (folder, index, &scope), (found, &described), rng)
	}

	/// Seals the copy that `at` found into the store, opened as it was found, never through
	/// a link, and returns what it held: its hash, size, time and media type, as read. A later
	/// version of a file, which comes after `before`, may be kept as a recipe. Its time, and
	/// when it was read, are taken before it is read, so that a change made while it is read
	/// shows in the next status.
	fn seal_copy(
		&mut self,
		space: SpaceId,
		at: &Found,
		(secret, before, turn): (bool, Option<Before<'_>>, Option<Turn<'_>>),
		(wall_millis, rng): (u64, &mut impl CryptoRng),
	) -> Result<Sealed, NodeError> {
		if at.away
			&& !secret
			&& let Some(sealed) = self.sealed_elsewhere(space, at)?
		{
			return Ok(sealed);
		}
		let read_at = nanos(SystemTime::now()).unwrap_or(0);
		let file = open_found(at).map_err(NodeError::file(&at.on_disk))?;
		let metadata = file.metadata().map_err(NodeError::file(&at.on_disk))?;
		let file = match turn {
			Some(turn) => SavedFile::new(at, file, turn).map_err(NodeError::file(&at.on_disk))?,
			None => SavedFile::as_it_is(file),
		};
		let mut reading = Headed {
			inner: file,
			head: Vec::new(),
			position: 0,
		};
		let sealed = if let Some(before) = before {
			self.keep_version(space, (&mut reading, before), wall_millis, rng)
		} else {
			self.seal_blob(space, (&mut reading, secret), wall_millis, rng)
				.map(|hash| (hash, reading.position))
		};
		let (hash, size) = sealed.map_err(|error| match error {
			// Its content could not be brought now, as where no app gives it.
			NodeError::Store(StoreError::Io(error)) if at.away => {
				NodeError::file(&at.on_disk)(error)
			}
			error => error,
		})?;
		let media_type = infer::get(&reading.head).map(|kind| kind.mime_type().to_owned());
		let media = if !secret && media_type.as_deref().is_some_and(is_picture) {
			media_of(&mut reading.inner).map_err(NodeError::file(&at.on_disk))?
		} else {
			MediaFacts::default()
		};
		Ok(Sealed {
			hash,
			size,
			modified: metadata.modified().ok().and_then(nanos),
			read_at,
			media_type,
			media,
			executable_here: at.executable,
		})
	}

	/// What the file on demand that `at` found stands for, as if it were read, if the space
	/// knows that content: one that an app put there, as an older version that the person
	/// restored, or that the person took out of the place and back.
	fn sealed_elsewhere(&self, space: SpaceId, at: &Found) -> Result<Option<Sealed>, NodeError> {
		let Some(hash) = on_demand::content_away(at) else {
			return Ok(None);
		};
		let open = self.space(space)?;
		if !open.stored.is_known(&hash, &open.keys)? {
			return Ok(None);
		}
		// What kind of file it is tells its bytes, or else the file that it was put there for,
		// which says what a picture says of itself as long as it still has that content.
		let mut sealed = Sealed {
			hash,
			size: at.size,
			modified: at.modified,
			read_at: nanos(SystemTime::now()).unwrap_or(0),
			media_type: None,
			media: MediaFacts::default(),
			executable_here: at.executable,
		};
		let Some((name, _)) = on_demand::name_at(&at.on_disk) else {
			return Ok(Some(sealed));
		};
		let state = open.stored.log().state();
		let first = |field: &FieldName| -> Result<Option<Value>, NodeError> {
			let values = state.current(name.entity, field)?;
			Ok(values
				.into_iter()
				.next()
				.map(|statement| statement.value.clone()))
		};
		if let Some(Value::Text(media_type)) = first(&MEDIA_TYPE)? {
			sealed.media_type = Some(media_type);
		}
		if matches!(first(&CONTENT)?, Some(Value::Blob { hash: held, .. }) if held == hash) {
			let types = state.types(name.entity)?;
			sealed.media.kind = [PHOTO, VIDEO].into_iter().find(|kind| types.contains(kind));
			for field in media::ABOUT_TAKING.into_iter().chain(media::ABOUT_CONTENT) {
				sealed
					.media
					.values
					.extend(first(&field)?.map(|value| (field, value)));
			}
		}
		Ok(Some(sealed))
	}

	/// Adds to what a commit records its new and moved folders, each after the one it is in.
	fn record_folders(
		&self,
		space: SpaceId,
		folders: &[PendingFolder],
		(state, layout): (&FolderState, &Layout),
		recording: &mut Recording,
		rng: &mut impl CryptoRng,
	) -> Result<(), NodeError> {
		let space_state = self.space(space)?.stored.log().state();
		let mut placed: Vec<&PendingFolder> = (folders.iter())
			.filter(|folder| folder.change != Change::Deleted)
			.collect();
		placed.sort_by_key(|folder| (folder.path.matches('/').count(), &folder.path));
		for folder in placed {
			let homes = Homes {
				layout,
				state,
				made: &recording.made,
			};
			let name = split(&folder.path).1;
			if let Some(held) = &folder.held {
				let home = homes.new_home(held, &folder.path);
				// Every folder shown as this one moves with it.
				let entities = layout.held.get(held).map(|folder| folder.entities.clone());
				for entity in entities.unwrap_or_default() {
					let operations = placing(space_state, entity, (home, name), rng)?;
					if !operations.is_empty() {
						recording.parts.push((entity, operations));
					}
				}
				recording.moved.insert(held.clone());
				continue;
			}
			let Some(home) = homes.of(split(&folder.path).0) else {
				continue;
			};
			let values = vec![
				NewValue::new(fields::NAME, Value::Name(Name::new(name))),
				NewValue::new(PARENT_FOLDER, Value::Reference(home)),
			];
			let (entity, operations) = self.new_entity(space, &[FOLDER], values, rng)?;
			recording.parts.push((entity, operations));
			let made = HeldFolder {
				entities: vec![entity],
				number: folder.on_disk.as_deref().and_then(Number::of),
				leads_to: None,
			};
			recording.made.insert(folder.path.clone(), made);
		}
		Ok(())
	}

	/// The entity that a change of a place's copy leaves at its path, and the operations that
	/// record it, its content sealed already; `None` if its folder is not there to take it.
	fn recording(
		&self,
		space: SpaceId,
		pending: &Pending,
		sealed: Option<&Sealed>,
		(state, homes): (&FolderState, &Homes<'_>),
		rng: &mut impl CryptoRng,
	) -> Result<Option<Records>, NodeError> {
		let space_state = self.space(space)?.stored.log().state();
		// The entity it changes, if it is still in the folder.
		let existing = pending
			.entity
			.filter(|entity| pending.gone || state.by_entity.contains_key(entity));
		let is_link = |entity: EntityId| -> Result<bool, NodeError> {
			Ok(space_state.types(entity)?.contains(&SYMBOLIC_LINK))
		};
		let found_is_link = pending
			.found
			.as_ref()
			.is_some_and(|at| matches!(at.kind, FoundKind::Link(_)));
		let same_kind = existing.map(is_link).transpose()? == Some(found_is_link);
		let secret = pending.secret;
		let heads = &pending.heads;
		let was = is_executable(
			pending
				.base
				.as_ref()
				.or_else(|| existing.and_then(|entity| state.own.get(&entity)?.as_ref())),
		);
		let name = split(&pending.path).1;
		// A file deleted before at the path, of the kind that is there now: it is that file
		// again, with its history; but no other at the path of one that is there.
		let mut again = None;
		if let Some(deleted) = state.deleted.get(&pending.in_space)
			&& !pending.stale
			&& state.is_secret(deleted.entity) == secret
			&& is_link(deleted.entity)? == found_is_link
		{
			again = Some(deleted);
		}
		let mut operations = Vec::new();
		let mut left = existing;
		match (&pending.change, &pending.found, existing) {
			(Change::Deleted, _, Some(entity)) => {
				operations.push(deleting(entity, rng));
				left = None;
			}
			(Change::Moved { .. }, Some(at), Some(entity)) => {
				let held = pending.held.as_deref().unwrap_or(&pending.in_space);
				let home = homes.new_home(held, &pending.path);
				operations.extend(placing(space_state, entity, (home, name), rng)?);
				if sealed.is_some() {
					let version = (at, sealed, pending);
					operations.extend(new_version(space_state, entity, version, was, rng)?);
				} else if let Some(executable) = at.executable
					&& executable != was
					&& !pending.alone
				{
					let bit = set_executable(space_state, entity, executable, heads, rng)?;
					operations.push(bit);
				}
			}
			(Change::Executable(executable), _, Some(entity)) => {
				let bit = set_executable(space_state, entity, *executable, heads, rng)?;
				operations.push(bit);
			}
			(Change::Deleted | Change::Moved { .. } | Change::Executable(_), _, _)
			| (_, None, _) => return Ok(None),
			(_, Some(at), Some(entity))
				if same_kind && (pending.gone || state.is_secret(entity) == secret) =>
			{
				let version = (at, sealed, pending);
				operations.extend(new_version(space_state, entity, version, was, rng)?);
			}
			(_, Some(at), existing) => {
				let Some(home) = homes.of(split(&pending.path).0) else {
					return Ok(None);
				};
				// A file that became a link, or the other way round, is another entity; so is
				// one whose entity is gone from the folder.
				if let Some(entity) = existing {
					operations.push(deleting(entity, rng));
				}
				if let Some(deleted) = again {
					let entity = deleted.entity;
					let was = is_executable(deleted.version.as_ref());
					operations.extend(clearing(space_state, entity, &fields::DELETED)?);
					operations.extend(placing(space_state, entity, (Some(home), name), rng)?);
					let version = (at, sealed, pending);
					operations.extend(new_version(space_state, entity, version, was, rng)?);
					left = Some(entity);
				} else {
					let kind = match at.kind {
						FoundKind::Link(_) => SYMBOLIC_LINK,
						FoundKind::File if secret => SECRET_FILE,
						FoundKind::File => FILE,
					};
					let mut types = vec![kind];
					types.extend(sealed.and_then(|sealed| sealed.media.kind.clone()));
					let values = new_values(home, pending, (at, sealed), state);
					let (made, new) = self.new_entity(space, &types, values, rng)?;
					operations.extend(new);
					left = Some(made);
				}
			}
		}
		say_modified(sealed, &mut operations);
		operations.extend(settling(state, pending, (existing, left), rng));
		Ok(Some((left, operations)))
	}
}

/// What a commit is made of, and how the place it is made in stood when it was compared.
pub(super) struct Committing<'a> {
	pub(super) folder: EntityId,
	pub(super) commit: &'a Commit<'a>,
	pub(super) state: &'a FolderState,
	pub(super) layout: &'a Layout,
	pub(super) purged: &'a Purged,
	pub(super) read_at: i64,
	/// Whether the space holds what the place has not taken in.
	pub(super) behind: bool,
	/// Whether it is no commit, but saves of a live place, each a change by itself.
	pub(super) live: bool,
}

impl Recorded {
	/// What it changed, by path.
	fn change(&self) -> PlaceChange {
		PlaceChange {
			path: self.pending.path.clone(),
			change: self.pending.change.clone(),
		}
	}
}

/// Operations by the entities they are about, in their order; one that names none is of
/// `fallback`.
fn by_entity(
	operations: &[Operation],
	fallback: Option<EntityId>,
) -> Vec<(EntityId, Vec<Operation>)> {
	let mut parts: Vec<(EntityId, Vec<Operation>)> = Vec::new();
	for operation in operations {
		let Some(entity) = operation.entity().or(fallback) else {
			continue;
		};
		match parts.iter_mut().find(|(of, _)| *of == entity) {
			Some((_, part)) => part.push(operation.clone()),
			None => parts.push((entity, vec![operation.clone()])),
		}
	}
	parts
}

/// Of the changes to folders, those that a commit recorded.
fn recorded_folders(folders: &[PendingFolder], recording: &Recording) -> Vec<PendingFolder> {
	(folders.iter())
		.filter(|folder| match (&folder.held, &folder.change) {
			(Some(held), Change::Moved { .. }) => recording.moved.contains(held),
			(Some(held), _) => {
				let gone = |deleted: &String| held == deleted || is_within(held, deleted);
				recording.deleted.iter().any(gone)
			}
			(None, _) => recording.made.contains_key(&folder.path),
		})
		.cloned()
		.collect()
}

/// The held paths of the deleted folders that a commit deletes by one change each, with all
/// that is in them: those in which the space holds nothing but what the commit deletes or
/// moves elsewhere. Of a folder in another, only the outer one.
fn whole_deletions(
	(files, folders, repositories): (&[ToRecord], &[PendingFolder], &Plan),
	state: &FolderState,
) -> Vec<String> {
	let mut gone: Vec<&String> = (folders.iter())
		.filter(|folder| folder.change == Change::Deleted)
		.filter_map(|folder| folder.held.as_ref())
		.collect();
	if gone.is_empty() {
		return Vec::new();
	}
	gone.sort();
	let deleted: BTreeSet<&str> = gone.iter().map(|path| path.as_str()).collect();
	let moved: BTreeSet<&str> = (folders.iter())
		.filter(|folder| matches!(folder.change, Change::Moved { .. }))
		.filter_map(|folder| folder.held.as_deref())
		.collect();
	let going: BTreeSet<EntityId> = (files.iter())
		.filter(|(pending, _)| matches!(pending.change, Change::Deleted | Change::Moved { .. }))
		.filter_map(|(pending, _)| pending.entity)
		.chain(
			(repositories.parts.iter())
				.filter(|part| part.deleted.is_some() || part.placed.is_some())
				.map(|part| part.entity),
		)
		.collect();
	// What stays in the space, or what this replica does not show.
	let mut staying: BTreeSet<&str> = BTreeSet::new();
	for (entity, path) in &state.by_entity {
		let goes = going.contains(entity)
			|| (state.beside(*entity).iter())
				.any(|other| going.contains(other) && state.alike(*entity, *other));
		// Of a file whose content a purge took away, nothing was left to show.
		if !goes && state.own.get(entity).is_none_or(Option::is_some) {
			staying.insert(path);
		}
	}
	staying.extend(state.sealed.keys().map(String::as_str));
	staying.extend(
		(state.folders.keys())
			.map(String::as_str)
			.filter(|path| !deleted.contains(path) && !moved.contains(path)),
	);
	staying.extend(
		(state.repositories.iter())
			.filter(|(entity, _)| !going.contains(entity))
			.map(|(_, recorded)| recorded.path.as_str()),
	);
	staying.extend(state.unshown.iter().map(|(path, _)| path.as_str()));
	staying.extend(state.awaited.values().map(String::as_str));
	let mut whole: Vec<String> = Vec::new();
	for folder in gone {
		if whole.iter().any(|outer| is_within(folder, outer)) {
			continue;
		}
		let within = format!("{folder}/");
		let stays = (staying.range(within.as_str()..))
			.take_while(|path| path.starts_with(&within))
			.any(|path| {
				// What is in a folder that moved out goes along.
				let mut at = split(path).0;
				while is_within(at, folder) {
					if moved.contains(at) {
						return false;
					}
					at = split(at).0;
				}
				true
			});
		if !stays {
			whole.push(folder.clone());
		}
	}
	whole
}

/// The paths of what a commit takes to which something came since the copy was compared, where
/// the space held `before` of the folder then, and holds `now`.
fn came_to(
	(files, folders): (&[ToRecord], &[PendingFolder]),
	(before, now): (&FolderState, &FolderState),
	layout: &Layout,
) -> Vec<String> {
	let there = |state: &FolderState, path: &str| {
		let file = state.by_path.get(path).map(|current| current.entity);
		(file, state.folders.contains_key(path))
	};
	let mut behind = Vec::new();
	for (pending, _) in files {
		let of_file = pending.entity.is_some_and(|entity| {
			before.all_heads(entity) != now.all_heads(entity)
				|| before.by_entity.get(&entity) != now.by_entity.get(&entity)
				|| (pending.change == Change::Deleted && now.awaited.contains_key(&entity))
		});
		if of_file || there(before, &pending.in_space) != there(now, &pending.in_space) {
			behind.push(pending.path.clone());
		}
	}
	for folder in folders {
		let moved = (folder.held.as_ref())
			.and_then(|held| layout.held.get(held))
			.is_some_and(|held| {
				let at = |state: &FolderState| {
					(held.entities.iter()).find_map(|entity| state.folder_at.get(entity).cloned())
				};
				at(before) != at(now)
			});
		let path = layout.space_path(before, &folder.path);
		if moved || there(before, &path) != there(now, &path) {
			behind.push(format!("{}/", folder.path));
		}
	}
	behind.sort();
	behind.dedup();
	behind
}

/// Whether a copy with none of the folder's files or repositories left is to delete some: more
/// likely a drive that is not there, or a place emptied by mistake, than all deleted on
/// purpose.
pub(super) fn emptied(compared: &super::compare::Compared, repositories: &Plan) -> bool {
	compared.present == 0
		&& compared.repositories.is_empty()
		&& (compared
			.pending
			.iter()
			.any(|pending| pending.change == Change::Deleted)
			|| repositories
				.changes
				.iter()
				.any(|changed| changed.change.change == Change::Deleted))
}

/// The commit's changes with what is secret settled, as the space's rules and the commit's
/// choices say, and the paths of those of secret files left, as the secrets are locked or
/// not on this device: refused unless the commit leaves them.
pub(super) fn with_secrets(
	chosen: Vec<Pending>,
	(state, commit): (&FolderState, &Commit<'_>),
	unlocked: bool,
) -> Result<(Vec<Pending>, Vec<String>), NodeError> {
	let mut kept = Vec::with_capacity(chosen.len());
	let mut needing = Vec::new();
	for mut pending in chosen {
		pending.secret = chosen_secrecy(&pending, state, commit);
		if pending.secret && !unlocked {
			needing.push(pending.path.clone());
		} else {
			kept.push(pending);
		}
	}
	if !needing.is_empty() && !commit.leave_secrets {
		return Err(NodeError::SecretsNeeded(needing));
	}
	Ok((kept, needing))
}

/// Whether a change is of a secret file, or takes in one, with what the commit chooses: a
/// new file at a path it names as ordinary is ordinary, and one at a path it names as
/// secret is secret, as is an ordinary file there, which it makes a secret one.
fn chosen_secrecy(pending: &Pending, state: &FolderState, commit: &Commit<'_>) -> bool {
	let is_link = pending
		.found
		.as_ref()
		.is_some_and(|found| matches!(found.kind, FoundKind::Link(_)));
	if is_link || pending.change == Change::Deleted {
		return pending.secret && !is_link;
	}
	let named = |paths: &[String]| paths.contains(&pending.path);
	match pending
		.entity
		.filter(|entity| state.by_entity.contains_key(entity))
	{
		Some(entity) => state.is_secret(entity) || named(&commit.secret),
		None if named(&commit.ordinary) => false,
		None => pending.secret || named(&commit.secret),
	}
}

/// The paths of the new ordinary files that a commit sealed whose content a secret file of
/// the space holds, as this replica knows it, not empty: copies the secrets do not protect.
fn unprotected(recorded: &[Recorded], state: &FolderState, purged: &Purged) -> Vec<String> {
	let mut secret: BTreeSet<Hash> = purged
		.secret_versions
		.keys()
		.map(|(_, content)| *content)
		.collect();
	for (entity, version) in &state.own {
		if state.is_secret(*entity)
			&& let Some(Version::File { content, .. }) = version
		{
			secret.insert(*content);
		}
	}
	for one in recorded {
		if one.pending.secret
			&& let Some(sealed) = &one.sealed
		{
			secret.insert(sealed.hash);
		}
	}
	let empty = Hash::of(b"");
	let mut paths: Vec<String> = recorded
		.iter()
		.filter(|one| !one.pending.secret && one.pending.change == Change::New)
		.filter(|one| {
			one.sealed
				.as_ref()
				.is_some_and(|sealed| sealed.hash != empty && secret.contains(&sealed.hash))
		})
		.map(|one| one.pending.path.clone())
		.collect();
	paths.sort();
	paths
}

/// Records in the index which repositories this copy holds, as a commit's plan says, once the
/// folders of the place are as `after` says, and those of `moved` have other held paths.
fn hold(
	index: &Index,
	folder: EntityId,
	plan: &Plan,
	(after, moved): (&Layout, &[(String, String)]),
) -> Result<(), NodeError> {
	let forget: Vec<String> = plan
		.forget
		.iter()
		.map(|held| renamed(held, moved))
		.collect();
	index.forget_repositories(folder, &forget)?;
	for (path, entity, record) in &plan.hold {
		if let Some(held) = after.held_path(path) {
			index.hold_repository(folder, &held, (*entity, record))?;
		}
	}
	Ok(())
}

/// What a change of a copy deletes beside its own operations, where `existing` is the file it
/// changes and `left` the one it leaves at its path: the other files at the path that the
/// settlement of a conflict decided against, and those alike, which were one file to the
/// person.
fn settling(
	state: &FolderState,
	pending: &Pending,
	(existing, left): (Option<EntityId>, Option<EntityId>),
	rng: &mut impl CryptoRng,
) -> Vec<Operation> {
	let others = pending.settles.iter().flat_map(|settles| &settles.others);
	let alike = existing.into_iter().flat_map(|entity| {
		state
			.beside(entity)
			.into_iter()
			.filter(move |other| *other != entity && state.alike(entity, *other))
	});
	let mut gone: Vec<EntityId> = others.copied().chain(alike).collect();
	gone.sort();
	gone.dedup();
	gone.into_iter()
		.filter(|other| Some(*other) != left && state.by_entity.contains_key(other))
		.map(|other| deleting(other, rng))
		.collect()
}

/// What a commit takes of what changed: everything, or what is at or under the paths it gives,
/// a move counting if either of its ends is; the folders it takes alone; the `new` folders that
/// hold what it takes; and the deleted folders that its deletions empty, for
/// [`whole_deletions`] to choose from. It refuses paths with a conflict that waits for the
/// person, and those to which a pull would bring something; and unless it is forced, copies
/// edited from a version this replica does not know.
fn chosen(
	(pending, folders): (Vec<Pending>, Vec<PendingFolder>),
	(commit, repositories): (&Commit<'_>, &Plan),
	new: &BTreeSet<String>,
) -> Result<(Vec<Pending>, Vec<PendingFolder>), NodeError> {
	let takes = |path: &str, change: &Change| {
		commit.takes(path)
			|| matches!(change, Change::Moved { from } if commit.takes(from.trim_end_matches('/')))
	};
	let takes_folder = |folder: &PendingFolder| {
		takes(&folder.path, &folder.change) || commit.takes_alone(&folder.path)
	};
	let chosen: Vec<Pending> = pending
		.into_iter()
		.filter(|pending| takes(&pending.path, &pending.change))
		.collect();
	// The new folders on the way to what goes into them.
	let mut on_the_way: BTreeSet<&str> = BTreeSet::new();
	let going_in = (chosen.iter())
		.filter(|pending| pending.found.is_some())
		.map(|pending| pending.path.as_str())
		.chain(
			(repositories.parts.iter())
				.filter_map(|part| part.placed.as_ref())
				.map(|(_, at)| at.as_str()),
		)
		.chain(
			(folders.iter())
				.filter(|folder| folder.change != Change::Deleted)
				.filter(|folder| takes_folder(folder))
				.map(|folder| folder.path.as_str()),
		);
	for path in going_in {
		let mut at = split(path).0;
		while !at.is_empty() && on_the_way.insert(at) {
			at = split(at).0;
		}
	}
	let needed = |path: &str| new.contains(path) && on_the_way.contains(path);
	// The deleted folders that lose something to the commit, or that it takes alone, with those
	// in them; one that waits for a pull waits by itself.
	let going: Vec<&str> = (chosen.iter())
		.filter(|pending| pending.change == Change::Deleted)
		.map(|pending| pending.path.as_str())
		.collect();
	let emptied: Vec<&str> = (folders.iter())
		.filter(|folder| folder.change == Change::Deleted)
		.map(|folder| folder.path.as_str())
		.filter(|folder| {
			commit.takes_alone(folder) || going.iter().any(|path| is_within(path, folder))
		})
		.collect();
	let goes = |folder: &PendingFolder| {
		folder.change == Change::Deleted
			&& !folder.stale
			&& (emptied.iter()).any(|outer| is_at_or_within(&folder.path, outer))
	};
	let folders: Vec<PendingFolder> = (folders.iter())
		.filter(|folder| takes_folder(folder) || needed(&folder.path) || goes(folder))
		.cloned()
		.collect();
	let paths_where = |refused: fn(&Pending) -> bool| -> Vec<String> {
		chosen
			.iter()
			.filter(|pending| refused(pending))
			.map(|pending| pending.path.clone())
			.collect()
	};
	let unsettled = paths_where(|pending| pending.unsettled);
	if !unsettled.is_empty() {
		return Err(NodeError::PlaceUnsettled(unsettled));
	}
	let mut behind = paths_where(|pending| pending.stale);
	behind.extend(
		(folders.iter())
			.filter(|folder| folder.stale)
			.map(|folder| format!("{}/", folder.path)),
	);
	if !behind.is_empty() {
		behind.sort();
		behind.dedup();
		return Err(NodeError::PlaceStale(behind));
	}
	if !commit.force {
		let unknown = paths_where(|pending| pending.change == Change::Unknown);
		if !unknown.is_empty() {
			return Err(NodeError::UnknownVersion(unknown));
		}
	}
	Ok((chosen, folders))
}

/// The contents of the pictures that a commit recorded, but of secret files.
fn pictures(files: &[Recorded]) -> Vec<Hash> {
	(files.iter())
		.filter(|one| !one.pending.secret)
		.filter_map(|one| one.sealed.as_ref())
		.filter(|sealed| sealed.media_type.as_deref().is_some_and(is_picture))
		.map(|sealed| sealed.hash)
		.collect()
}

/// What the files that a commit recorded became, by which the saves of them until then are past.
fn became(files: &[Recorded]) -> Vec<Became> {
	(files.iter())
		.filter(|one| !one.pending.alone)
		.map(|one| {
			let sealed = one.sealed.as_ref().map(|sealed| sealed.hash);
			Became {
				path: one.pending.path.clone(),
				entity: one.entity.or(one.pending.entity),
				content: sealed.or(one.pending.hash),
				secret: one.pending.secret,
				was: one.made_secret,
			}
		})
		.collect()
}

/// What the index holds of a path once its change is recorded, or `None` if the path holds
/// nothing of the folder's any more.
fn index_entry(recorded: &Recorded, state: &FolderState, read_at: i64) -> Option<Entry> {
	let pending = &recorded.pending;
	let (Some(at), Some(entity)) = (&pending.found, recorded.entity) else {
		return None;
	};
	let version = match (&at.kind, &recorded.sealed) {
		(FoundKind::Link(target), _) => Version::Link {
			target: target.clone(),
		},
		(FoundKind::File, Some(sealed)) => Version::File {
			content: sealed.hash,
			executable: sealed.executable(at, state, pending),
		},
		(FoundKind::File, None) => match (&pending.hash, &pending.base) {
			(Some(content), _) | (None, Some(Version::File { content, .. })) => Version::File {
				content: *content,
				executable: at
					.executable
					.unwrap_or(is_executable(pending.base.as_ref())),
			},
			_ => return None,
		},
	};
	let (size, modified, read_at) = recorded
		.sealed
		.as_ref()
		.map_or((at.size, at.modified, read_at), |sealed| {
			(sealed.size, sealed.modified, sealed.read_at)
		});
	// What the copy builds on now: what it did, with what the change recorded in place of
	// what it replaced.
	let mut heads = pending.heads.clone();
	for operation in &recorded.operations {
		match operation {
			Operation::Assert { supersedes, .. } => {
				heads.retain(|head| !supersedes.contains(head));
			}
			Operation::Retract { statements, .. } | Operation::RetractSecret { statements } => {
				heads.retain(|head| !statements.contains(head));
			}
			Operation::Unknown(_) => {}
		}
	}
	heads.extend(asserted(&recorded.operations));
	let parts = if recorded.sealed.is_some() {
		Vec::new()
	} else {
		state.parts_of(entity)
	};
	// A save recorded is the last thing that an editor held; a move is none.
	let arrivals = if recorded.sealed.is_some() {
		Arrivals {
			replaced: Vec::new(),
			doubted: pending.doubted,
		}
	} else {
		pending.arrivals.clone()
	};
	Some(Entry {
		entity,
		version,
		size,
		modified,
		read_at,
		number: Number::of(&at.on_disk),
		heads,
		parts,
		arrivals,
	})
}

/// The statements among `operations` that a copy builds on: of a file's content or a link's
/// target, and its executable bit.
pub(super) fn asserted(operations: &[Operation]) -> impl Iterator<Item = StatementId> {
	operations.iter().filter_map(|operation| match operation {
		Operation::Assert { statement, .. } => [CONTENT, SECRET_CONTENT, LINK_TARGET, EXECUTABLE]
			.contains(&statement.field)
			.then_some(statement.id),
		_ => None,
	})
}

/// The statements of a field of an entity that a change of a copy replaces: those among
/// `heads`, which the copy builds on, replaced since or not, so that what arrived unseen
/// stays and merges; or where what it builds on is not known, the current ones.
fn seen<S: Statements>(
	state: &State<S>,
	entity: EntityId,
	field: &FieldName,
	heads: &BTreeSet<StatementId>,
) -> Result<Vec<StatementId>, NodeError>
where
	NodeError: From<S::Error>,
{
	if heads.is_empty() {
		return Ok(state
			.current(entity, field)?
			.iter()
			.map(|statement| statement.id)
			.collect());
	}
	let mut seen = Vec::new();
	for &head in heads {
		if state
			.statement(head)?
			.is_some_and(|statement| statement.entity == entity && statement.field == *field)
		{
			seen.push(head);
		}
	}
	Ok(seen)
}

/// The operation that sets a field of an entity to `value`, in place of what the copy builds
/// on of it, as [`seen`] tells.
fn replacing_seen<S: Statements>(
	state: &State<S>,
	entity: EntityId,
	(field, value): (FieldName, Value),
	heads: &BTreeSet<StatementId>,
	rng: &mut impl CryptoRng,
) -> Result<Operation, NodeError>
where
	NodeError: From<S::Error>,
{
	let replaced = seen(state, entity, &field, heads)?;
	let statement = Statement::new(StatementId::random(rng), entity, field, value);
	Ok(Operation::replace(statement, replaced))
}

/// The values of a new file or link in the folder `home`.
fn new_values(
	home: EntityId,
	pending: &Pending,
	(at, sealed): (&Found, Option<&Sealed>),
	state: &FolderState,
) -> Vec<NewValue> {
	let name = split(&pending.path).1;
	let mut values = vec![
		NewValue::new(fields::NAME, Value::Name(Name::new(name))),
		NewValue::new(PARENT_FOLDER, Value::Reference(home)),
	];
	let content = if pending.secret {
		SECRET_CONTENT
	} else {
		CONTENT
	};
	match (&at.kind, sealed) {
		(FoundKind::Link(target), _) => {
			values.push(NewValue::new(LINK_TARGET, Value::Text(target.clone())));
		}
		(FoundKind::File, Some(sealed)) => {
			values.push(NewValue::new(
				content,
				Value::content_of(sealed.hash, sealed.size),
			));
			// An ordinary content says its length itself.
			if pending.secret {
				values.push(NewValue::new(SIZE, Value::Integer(integer(sealed.size))));
			}
			if let Some(media_type) = &sealed.media_type {
				values.push(NewValue::new(MEDIA_TYPE, Value::Text(media_type.clone())));
			}
			let said = sealed.media.values.iter().cloned();
			values.extend(said.map(|(field, value)| NewValue::new(field, value)));
			if sealed.executable(at, state, pending) {
				values.push(NewValue::new(EXECUTABLE, Value::Boolean(true)));
			}
		}
		(FoundKind::File, None) => {}
	}
	values
}

/// The operations that record a new version of what is at a path, on top of what the copy
/// builds on, whose executable bit was `was`.
fn new_version<S: Statements>(
	state: &State<S>,
	entity: EntityId,
	(at, sealed, pending): (&Found, Option<&Sealed>, &Pending),
	was: bool,
	rng: &mut impl CryptoRng,
) -> Result<Vec<Operation>, NodeError>
where
	NodeError: From<S::Error>,
{
	let heads = &pending.heads;
	let mut operations = Vec::new();
	match (&at.kind, sealed) {
		(FoundKind::Link(target), _) => {
			let target = (LINK_TARGET, Value::Text(target.clone()));
			operations.push(replacing_seen(state, entity, target, heads, rng)?);
		}
		(FoundKind::File, Some(sealed)) => {
			let content = Value::content_of(sealed.hash, sealed.size);
			if pending.secret {
				let content = (SECRET_CONTENT, content);
				operations.push(replacing_seen(state, entity, content, heads, rng)?);
				// Nothing ordinary stands for a secret file's content, whatever a change said.
				operations.extend(clearing(state, entity, &CONTENT)?);
				let size = Value::Integer(integer(sealed.size));
				operations.push(replacing(state, entity, SIZE, size, rng)?);
			} else {
				operations.push(replacing_seen(
					state,
					entity,
					(CONTENT, content),
					heads,
					rng,
				)?);
				// The content says its length itself, which a file from before has apart.
				operations.extend(clearing(state, entity, &SIZE)?);
				operations.extend(saying(state, entity, &sealed.media, rng)?);
			}
			let media_type = sealed.media_type.clone().map(Value::Text);
			let known = state.current(entity, &MEDIA_TYPE)?;
			let is_known = (known.iter().map(|known| Some(&known.value))).eq([media_type.as_ref()]);
			match media_type {
				Some(_) if is_known => {}
				Some(media_type) => {
					operations.push(replacing(state, entity, MEDIA_TYPE, media_type, rng)?);
				}
				None => operations.extend(clearing(state, entity, &MEDIA_TYPE)?),
			}
			// The bit only where this copy changed it, so that one set elsewhere stays.
			if let Some(executable) = sealed.executable_here.or(at.executable)
				&& executable != was
			{
				operations.push(set_executable(state, entity, executable, heads, rng)?);
			}
		}
		(FoundKind::File, None) => {}
	}
	Ok(operations)
}

/// The operations that record what a new version of a photo or a video says of itself, where
/// that is new: what it no longer says stays, and so does what a person put in place of what
/// an earlier version said, which a program that edits the picture goes on saying.
fn saying<S: Statements>(
	state: &State<S>,
	entity: EntityId,
	media: &MediaFacts,
	rng: &mut impl CryptoRng,
) -> Result<Vec<Operation>, NodeError>
where
	NodeError: From<S::Error>,
{
	let mut operations = Vec::new();
	if let Some(kind) = &media.kind
		&& !state.types(entity)?.contains(kind)
	{
		let kind = Value::Text(kind.to_string());
		operations.push(policies::assert(entity, fields::TYPE, kind, rng));
	}
	for (field, value) in &media.values {
		let current = state.current(entity, field)?;
		if current.iter().map(|known| &known.value).eq([value]) {
			continue;
		}
		if !media::ABOUT_CONTENT.contains(field) && has_said(state, entity, (field, value))? {
			continue;
		}
		operations.push(replacing(state, entity, field.clone(), value.clone(), rng)?);
	}
	Ok(operations)
}

/// Whether a field of an entity has or had a value.
fn has_said<S: Statements>(
	state: &State<S>,
	entity: EntityId,
	(field, value): (&FieldName, &Value),
) -> Result<bool, NodeError>
where
	NodeError: From<S::Error>,
{
	for id in state.storage().of_field(entity, field)? {
		if (state.statement(id)?).is_some_and(|statement| statement.value == *value) {
			return Ok(true);
		}
	}
	Ok(false)
}

/// What the photo or video in `file`, read before, says of itself, or why it cannot be read
/// again, as when another program wants to write it.
fn media_of(file: &mut (impl Read + Seek)) -> io::Result<MediaFacts> {
	file.rewind()?;
	let mut reading = Sniffing {
		inner: file,
		size: 0,
		failed: None,
	};
	let media = media::read_media_from(&mut reading);
	match reading.failed {
		Some(why) => Err(io::Error::other(why)),
		None => Ok(media),
	}
}

/// What sealing a copy into the store found.
#[derive(Clone, Debug)]
pub(super) struct Sealed {
	pub(super) hash: Hash,
	size: u64,
	modified: Option<i64>,
	/// When it was read, before it was.
	read_at: i64,
	media_type: Option<String>,
	/// What a photo or a video says of itself.
	media: MediaFacts,
	/// Whether the copy is executable, where the system says.
	executable_here: Option<bool>,
}

impl Sealed {
	/// When the copy was last modified, if that was more than a minute before it was read:
	/// else the version's own time says it well enough.
	fn modified_before(&self) -> Option<Edtf> {
		let modified = self.modified?;
		if self.read_at.saturating_sub(modified) <= LATELY_NANOS {
			return None;
		}
		let since = Duration::from_nanos(u64::try_from(modified).ok()?);
		moment(UNIX_EPOCH.checked_add(since)?)
	}

	/// Whether the version is executable: as the copy is, or where the system keeps no
	/// executable bit, as the space has it.
	fn executable(&self, at: &Found, state: &FolderState, pending: &Pending) -> bool {
		self.executable_here.or(at.executable).unwrap_or_else(|| {
			is_executable(
				pending
					.entity
					.and_then(|entity| state.own.get(&entity))
					.and_then(Option::as_ref),
			)
		})
	}
}

/// Says in the version that some operations record when its file was last modified, if that
/// was a while before.
fn say_modified(sealed: Option<&Sealed>, operations: &mut [Operation]) {
	let Some(modified) = sealed.and_then(Sealed::modified_before) else {
		return;
	};
	for operation in operations {
		if let Operation::Assert { statement, .. } = operation
			&& [CONTENT, SECRET_CONTENT].contains(&statement.field)
		{
			let modified = Value::Date(modified.clone());
			statement.qualifiers.insert(MODIFIED, modified);
		}
	}
}

/// A reader that keeps the first bytes it reads, which tell a media type, and counts them.
struct Headed<R> {
	inner: R,
	head: Vec<u8>,
	/// Where it reads next.
	position: u64,
}

impl<R: Read> Read for Headed<R> {
	fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
		let read = self.inner.read(buffer)?;
		if self.position == self.head.len() as u64 {
			let room = HEAD.saturating_sub(self.head.len());
			self.head.extend_from_slice(&buffer[..read.min(room)]);
		}
		self.position += read as u64;
		Ok(read)
	}
}

impl<R: Seek> Seek for Headed<R> {
	fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
		self.position = self.inner.seek(position)?;
		Ok(self.position)
	}
}

/// The operation that deletes an entity, which can be restored.
pub(super) fn deleting(entity: EntityId, rng: &mut impl CryptoRng) -> Operation {
	policies::assert(entity, fields::DELETED, Value::Boolean(true), rng)
}

/// The operations that give an entity the home `home`, if there is a new one, and the name
/// `name`: only what differs from what the space says.
pub(super) fn placing<S: Statements>(
	state: &State<S>,
	entity: EntityId,
	(home, name): (Option<EntityId>, &str),
	rng: &mut impl CryptoRng,
) -> Result<Vec<Operation>, NodeError>
where
	NodeError: From<S::Error>,
{
	let mut operations = Vec::new();
	if let Some(home) = home {
		let now = state.last_written(entity, &PARENT_FOLDER)?;
		let now = now.and_then(|now| now.value.as_reference());
		if now.map(|now| state.canonical(now)).transpose()? != Some(home) {
			let home = Value::Reference(home);
			operations.push(replacing(state, entity, PARENT_FOLDER, home, rng)?);
		}
	}
	let name = Name::new(name);
	let now = state.last_written(entity, &fields::NAME)?;
	let same = now
		.as_ref()
		.and_then(|now| now.value.as_name_text())
		.is_some_and(|now| Name::new(now) == name);
	if !same {
		operations.push(replacing(
			state,
			entity,
			fields::NAME,
			Value::Name(name),
			rng,
		)?);
	}
	Ok(operations)
}

/// The operation that makes a file executable, or not, in place of what the copy builds on
/// of its bit. A new file states its bit only if it is executable; a bit taken away is stated
/// false, rather than retracted, so that the log shows it.
fn set_executable<S: Statements>(
	state: &State<S>,
	entity: EntityId,
	executable: bool,
	heads: &BTreeSet<StatementId>,
	rng: &mut impl CryptoRng,
) -> Result<Operation, NodeError>
where
	NodeError: From<S::Error>,
{
	let bit = (EXECUTABLE, Value::Boolean(executable));
	replacing_seen(state, entity, bit, heads, rng)
}

/// The operation that sets a field of an entity to `value`, superseding its current values.
pub(super) fn replacing<S: Statements>(
	state: &State<S>,
	entity: EntityId,
	field: FieldName,
	value: Value,
	rng: &mut impl CryptoRng,
) -> Result<Operation, NodeError>
where
	NodeError: From<S::Error>,
{
	let current: Vec<StatementId> = state
		.current(entity, &field)?
		.iter()
		.map(|statement| statement.id)
		.collect();
	let statement = Statement::new(StatementId::random(rng), entity, field, value);
	Ok(Operation::replace(statement, current))
}

/// The operations that clear a field of an entity.
pub(super) fn clearing<S: Statements>(
	state: &State<S>,
	entity: EntityId,
	field: &FieldName,
) -> Result<Vec<Operation>, NodeError>
where
	NodeError: From<S::Error>,
{
	let current: Vec<StatementId> = state
		.current(entity, field)?
		.iter()
		.map(|statement| statement.id)
		.collect();
	Ok(if current.is_empty() {
		Vec::new()
	} else {
		vec![Operation::retract(entity, current)]
	})
}

/// A count or a size as a value.
fn integer(value: impl TryInto<i64>) -> i64 {
	value.try_into().unwrap_or(i64::MAX)
}
