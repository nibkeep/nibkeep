//! The history of a folder, read from the library's history and storing nothing: the log of
//! its changes, newest first, with who made them and their commits' messages; blame, line by
//! line; and the folder as it is, as a commit's author had it, or as the library had recorded
//! it by a moment ([technical design: places]).
//!
//! [technical design: places]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#151-places

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};

use nibkeep_base::{EntityId, Hash, SpaceId, StatementId};
use nibkeep_files::{ChangeSet, Changes as _, Commit, Commits, View, top};
use nibkeep_log::ChangeId;
use nibkeep_model::storage::{Kept, Statements};
use nibkeep_model::{FieldName, Name, State, TypeName, Value, fields, migration};
use nibkeep_std::{
	CONTENT, EXECUTABLE, FILE, FOLDER, GIT_BRANCH, GIT_COMMIT, GIT_REMOTE, GIT_REPOSITORY,
	GIT_UPSTREAM, GIT_UPSTREAM_BRANCH, IN_TREE, LINK_TARGET, MESSAGE, PARENT_FOLDER, REVISION,
	REVISION_OF, SECRET_CONTENT, SECRET_FILE, SIZE, SYMBOLIC_LINK, TREE, TREE_PATH,
	TREES_TO_FOLDERS, split_tree_path,
};
use nibkeep_time::Timestamp;

use super::index::Taken;
use super::state::{FolderState, LogChanges, Reading, change_of, joined, read_state};
use super::turning::way_in_tree;
use super::{Change, PlaceChange, is_safe_path};
use crate::NodeError;
use crate::library::{Author, Library, Space};

/// How large a file's content may be for a diff or blame to read it whole: 64 MiB.
pub(super) const READ_LIMIT: u64 = 64 * 1024 * 1024;

/// A point of a folder's history to read it at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FolderPoint {
	/// As the library has it now.
	Now,
	/// As a revision's author had it: the state that its commit names, so that changes made
	/// meanwhile on other devices do not slip in.
	Revision(EntityId),
	/// As the library had recorded it by a moment, in milliseconds since 1970, but for commits
	/// whose parts were recorded both by it and after it, of which nothing shows.
	AsOf(u64),
}

/// A change to a folder, as its log lists it: a commit; or what one device saved outside
/// commits, one save soon after another, with nothing else between them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FolderLogEntry {
	/// The change, by its ID: of a commit, the one that made it; of several saves, the last.
	pub change: String,
	/// When it was made, in milliseconds since 1970.
	pub at: u64,
	/// Who made it, as far as the space knows.
	pub author: Option<Author>,
	/// The commit's revision, if it was a commit.
	pub revision: Option<EntityId>,
	/// The revision's message, if it has one.
	pub message: Option<String>,
	/// Of a commit whose parts have not all arrived: how many have, and how many it has.
	pub part: Option<(u64, u64)>,
	/// What it did to the folder's files, links and folders, by path; a folder's ends in `/`.
	pub changes: Vec<PlaceChange>,
	/// What it changed of what the space records of the Git repositories there, by path: never
	/// what is in them, whose history is Git's.
	pub repositories: Vec<PlaceChange>,
	/// Whether the place on this device has taken it in: `false` if a pull would bring what it
	/// did; `None` if the folder has no place here, or what that took in is not known.
	pub in_copy: Option<bool>,
}

/// A line of a file of a folder, with what last changed it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlameLine {
	/// The line, without its end.
	pub text: String,
	/// The revision that last changed it, if a commit did.
	pub revision: Option<EntityId>,
	/// Who did, as far as the space knows.
	pub author: Option<Author>,
	/// When, in milliseconds since 1970.
	pub at: u64,
}

/// What one change said of one entity.
#[derive(Clone, Debug, Default)]
struct Said {
	fields: BTreeMap<FieldName, Value>,
	/// Whether it took a value away.
	removed: bool,
}

impl Said {
	fn has(&self, field: &FieldName) -> bool {
		self.fields.contains_key(field)
	}

	/// Whether it said where the entity is, or that it is deleted.
	fn is_of_place(&self) -> bool {
		[&fields::NAME, &PARENT_FOLDER, &TREE_PATH, &fields::DELETED]
			.iter()
			.any(|field| self.has(field))
	}
}

/// Reads a state of a folder.
type ReadState<'a> = &'a dyn Fn() -> Result<FolderState, NodeError>;

/// How long after another a save outside a commit still counts to the same entry of the log.
const SOON: u64 = 60 * 60 * 1000;

impl Library {
	/// A folder as it is at a point of its history: as the library has it now, as a revision's
	/// author had it, or as the library had recorded it by a moment.
	pub(super) fn folder_state_at(
		&self,
		space: SpaceId,
		folder: EntityId,
		point: FolderPoint,
	) -> Result<FolderState, NodeError> {
		let folder = self.check_folder(space, folder)?;
		match point {
			FolderPoint::Now => self.folder_state(space, folder),
			FolderPoint::AsOf(millis) => {
				let open = self.space(space)?;
				open.stored.reading(|stored| {
					let log = stored.log();
					let reading = self.reading_folders(space)?;
					let commits = Commits::read(log.state(), &reading.changes)?;
					let without = commits.not_shown_in(|change| {
						let at = log.change(change)?.map(|change| change.timestamp());
						Ok(at.is_some_and(|at| at.millis() <= millis))
					})?;
					let then = log.state_as_of(millis);
					let then = State::in_storage(Kept::of_all(then.storage()));
					if without.is_empty() {
						return read_state(&then, folder, &reading);
					}
					let holds = |change: ChangeId| Ok(!without.contains(&change));
					let shown = State::in_storage(View::new(&then, &reading.changes, holds));
					read_state(&shown, folder, &reading)
				})
			}
			FolderPoint::Revision(revision) => self.state_of_commit(space, folder, revision),
		}
	}

	/// The state of a folder that a revision's commit names.
	fn state_of_commit(
		&self,
		space: SpaceId,
		folder: EntityId,
		revision: EntityId,
	) -> Result<FolderState, NodeError> {
		self.reading_commit(space, folder, revision, |after, _| after())
	}

	/// The state of a folder that a revision's commit names, and what it is without the
	/// commit's own parts: what its author had before.
	pub(super) fn states_of_commit(
		&self,
		space: SpaceId,
		folder: EntityId,
		revision: EntityId,
	) -> Result<(FolderState, FolderState), NodeError> {
		self.reading_commit(space, folder, revision, |after, before| {
			Ok((after()?, before()?))
		})
	}

	/// What `read` makes of the state of a folder that a revision's commit names, and of what
	/// it is without the commit's own parts, each of which it reads if it asks for it.
	fn reading_commit<T>(
		&self,
		space: SpaceId,
		folder: EntityId,
		revision: EntityId,
		read: impl FnOnce(ReadState<'_>, ReadState<'_>) -> Result<T, NodeError>,
	) -> Result<T, NodeError> {
		let open = self.space(space)?;
		open.stored.reading(|stored| {
			let state = stored.log().state();
			let reading = self.reading_folders(space)?;
			let commits = Commits::read(state, &reading.changes)?;
			let revision = state.canonical(revision)?;
			let mut found = None;
			for commit in commits.all() {
				if state.canonical(commit.entity)? == revision
					&& state.canonical(commit.of)? == folder
				{
					found = Some(commit);
					break;
				}
			}
			let commit = found.ok_or_else(|| NodeError::NoRevision(revision.to_string()))?;
			let set = commits.state_of(commit.change)?;
			let parts: BTreeSet<ChangeId> = commits.parts(commit)?.into_iter().collect();
			// Both are read from what is kept of the first.
			let state = State::in_storage(Kept::of_all(state.storage()));
			let in_set = |change: ChangeId| set.contains(change, &reading.changes);
			let but_parts =
				|change: ChangeId| Ok::<_, NodeError>(!parts.contains(&change) && in_set(change)?);
			let after = State::in_storage(View::new(&state, &reading.changes, in_set));
			let before = State::in_storage(View::new(&state, &reading.changes, but_parts));
			read(&|| read_state(&after, folder, &reading), &|| {
				read_state(&before, folder, &reading)
			})
		})
	}

	/// The folder that a revision is of, or the top of the space, if `revision` is one.
	///
	/// # Errors
	///
	/// Returns an error if the library has no such space, or the space cannot be read.
	pub fn folder_of_revision(
		&self,
		space: SpaceId,
		revision: EntityId,
	) -> Result<Option<EntityId>, NodeError> {
		let open = self.space(space)?;
		open.stored.reading(|stored| {
			let state = stored.log().state();
			let revision = state.canonical(revision)?;
			if !state.types(revision)?.contains(&REVISION) {
				return Ok(None);
			}
			// Of a tree, the earlier shape of a folder, the tree that it is in.
			let of = match state.last_written(revision, &REVISION_OF)? {
				Some(of) => Some(of),
				None => state.last_written(revision, &IN_TREE)?,
			};
			let of = of.and_then(|of| of.value.as_reference());
			Ok::<_, NodeError>(of.map(|of| state.canonical(of)).transpose()?)
		})
	}

	/// The log of a folder, newest first: each commit, and each other change that touched what
	/// is in it, or what the space records of its Git repositories, with who made it, its
	/// revision and the revision's message, and what it did, by path. With `path`, only the
	/// changes to what is there, a file, a link, a repository, or a folder with all in it, also
	/// when it was elsewhere then.
	///
	/// # Errors
	///
	/// Returns [`NodeError::NotInFolder`] if the folder holds nothing at `path`, nor ever did,
	/// and an error if the space cannot be read.
	pub fn folder_log(
		&self,
		space: SpaceId,
		folder: EntityId,
		path: Option<&str>,
	) -> Result<Vec<FolderLogEntry>, NodeError> {
		let folder = self.check_folder(space, folder)?;
		let now = self.folder_state(space, folder)?;
		// What marks the changes a pull would bring, which leaves the log unmarked rather than
		// failing it where the index cannot be read.
		let taken = self.taken_by_place(space, folder).ok().flatten();
		let open = self.space(space)?;
		open.stored.reading(|stored| {
			let state = stored.log().state();
			let reading = self.reading_folders(space)?;
			let commits = Commits::read(state, &reading.changes)?;
			let roots: BTreeSet<EntityId> =
				now.folders[""].iter().copied().chain([folder]).collect();
			let past = Past::read(state, &reading, &roots)?;
			let chosen = match path {
				Some(path) => Some(
					past.held_at(path.trim_end_matches('/'), &now)
						.ok_or_else(|| NodeError::NotInFolder(path.to_owned()))?,
				),
				None => None,
			};
			let taken = match taken {
				Some(taken) => Some(taken_in(&commits, taken, &reading.changes)?),
				None => None,
			};
			let in_copy = |change: ChangeId| match &taken {
				Some(taken) => taken.contains(change, &reading.changes).map(Some),
				None => Ok(None),
			};
			// The commit of each part.
			let mut commit_of: BTreeMap<ChangeId, ChangeId> = BTreeMap::new();
			let mut grouped: BTreeMap<ChangeId, Grouped> = BTreeMap::new();
			for commit in commits.all() {
				for part in commits.parts(commit)? {
					commit_of.insert(part, commit.change);
				}
				if chosen.is_none() && roots.contains(&state.canonical(commit.of)?) {
					let entry = Grouped::new(in_copy(commit.change)?);
					grouped.insert(commit.change, entry);
				}
			}
			for (&(change, at), about) in &past.told {
				if chosen.is_some_and(|chosen| !past.is_about(about, chosen, at)) {
					continue;
				}
				let mut told = Vec::new();
				for (&entity, said) in about {
					let did = past.what_it_did((entity, said), at);
					told.extend(did.map(|did| (past.kinds[&entity] == Kind::Repository, did)));
				}
				if told.is_empty() {
					continue;
				}
				let in_copy = in_copy(change)?;
				let made_by = commit_of.get(&change).copied().unwrap_or(change);
				let entry = grouped
					.entry(made_by)
					.or_insert_with(|| Grouped::new(in_copy));
				entry.in_copy = entry.in_copy.zip(in_copy).map(|(one, other)| one && other);
				for (repository, change) in told {
					if repository {
						entry.repositories.push(change);
					} else {
						entry.changes.push(change);
					}
				}
			}
			let not_whole: BTreeMap<ChangeId, usize> = (commits.not_whole()?.into_iter())
				.map(|(commit, here)| (commit.change, here))
				.collect();
			let mut entries: Vec<(Timestamp, FolderLogEntry)> = Vec::new();
			for (change, grouped) in grouped {
				let commit = commits
					.get(change)
					.map(|commit| (commit, not_whole.get(&change)));
				let reading = (open, stored, state);
				if let Some(entry) = self.log_entry(reading, (change, commit), grouped)? {
					entries.push(entry);
				}
			}
			// Newest first, by the changes' full times, which order changes made in one
			// millisecond too.
			entries.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.change.cmp(&a.1.change)));
			Ok(saves_together(entries.into_iter().map(|(_, entry)| entry)))
		})
	}

	/// The entry of the log for what `grouped` holds, of a change, which made a commit if
	/// `commit` says so, with how many of its parts are here if it is not whole; `None` if the
	/// change is not in the log.
	fn log_entry<S: Statements>(
		&self,
		(open, stored, state): (&Space, &nibkeep_store::StoredLog, &State<S>),
		(change, commit): (ChangeId, Option<(&Commit, Option<&usize>)>),
		grouped: Grouped,
	) -> Result<Option<(Timestamp, FolderLogEntry)>, NodeError>
	where
		NodeError: From<S::Error>,
	{
		let Some(header) = stored.log().change(change)? else {
			return Ok(None);
		};
		let (mut revision, mut message, mut part) = (None, None, None);
		if let Some((commit, here)) = commit {
			let entity = state.canonical(commit.entity)?;
			let said = state.last_written(entity, &MESSAGE)?;
			message = said.and_then(|said| said.value.as_text().map(str::to_owned));
			revision = Some(entity);
			let count = |count: usize| u64::try_from(count).unwrap_or(u64::MAX);
			part = here.map(|&here| (count(here), count(commit.parts)));
		}
		let at = header.timestamp();
		Ok(Some((
			at,
			FolderLogEntry {
				change: change.to_string(),
				at: at.millis(),
				author: self.author_with_key(open, stored, header.author())?,
				revision,
				message,
				part,
				changes: in_order(grouped.changes),
				repositories: in_order(grouped.repositories),
				in_copy: grouped.in_copy,
			},
		)))
	}

	/// What the place of a folder on this device has taken in; `None` if the folder has none
	/// here, or that is not known.
	fn taken_by_place(&self, space: SpaceId, folder: EntityId) -> Result<Option<Taken>, NodeError> {
		if !self.roots_here(space)?.contains_key(&folder) {
			return Ok(None);
		}
		let Some(index) = self.index_if_any()? else {
			return Ok(None);
		};
		let taken = self.taken_in(space, folder, &index)?;
		Ok(Some(taken).filter(|taken| *taken != Taken::default()))
	}

	/// Blame for the file at `path` of a folder: for each line of its current version, the
	/// revision and the author that last changed it, through every version it builds on,
	/// whatever its path then.
	///
	/// # Errors
	///
	/// Returns [`NodeError::NotInFolder`] if the space holds no file at `path`,
	/// [`NodeError::NotText`] if a version is no text, [`NodeError::NoCopyHere`] if this
	/// device holds no copy of one, and an error if the space cannot be read.
	pub fn folder_blame(
		&self,
		space: SpaceId,
		folder: EntityId,
		path: &str,
	) -> Result<Vec<BlameLine>, NodeError> {
		self.folder_blame_with(space, folder, path, false)
	}

	/// Blame for the file at `path` of a folder, as [`Library::folder_blame`] gives it, and of a
	/// secret file too if `secrets` says so, with the secrets unlocked.
	///
	/// # Errors
	///
	/// The errors of [`Library::folder_blame`]; [`NodeError::SecretLines`] if the file is a
	/// secret one and `secrets` does not ask for it, and [`NodeError::SecretsLocked`] if it
	/// does while the secrets are locked.
	pub fn folder_blame_with(
		&self,
		space: SpaceId,
		folder: EntityId,
		path: &str,
		secrets: bool,
	) -> Result<Vec<BlameLine>, NodeError> {
		let folder = self.check_folder(space, folder)?;
		let state = self.folder_state(space, folder)?;
		let (entity, secret) = self.blamed_file(space, &state, path, secrets)?;
		let field = if secret { SECRET_CONTENT } else { CONTENT };
		let shown = match state.own.get(&entity) {
			Some(Some(super::index::Version::File { content, .. })) => Some(*content),
			_ => None,
		};
		let open = self.space(space)?;
		let reading = self.reading_folders(space)?;
		// The version shown, and the versions it builds on, each with the versions it
		// replaced, and its content, the change that made it and when.
		let Some((shown, heads, graph, versions)) = open.stored.reading(|stored| {
			let state = stored.log().state();
			let storage = state.storage();
			let mut current = Vec::new();
			for id in storage.of_field(entity, &field)? {
				if let Some(recorded) = storage.get(id)?
					&& let Value::Blob { hash: content, .. } = &recorded.statement.value
					&& state.is_current(id)?
				{
					current.push((Some(*content) != shown, recorded.at, id));
				}
			}
			// The version the space shows, or of competing ones the last recorded; none of a
			// file whose content a purge took away.
			current.sort_by_key(|&(other, at, id)| (other, std::cmp::Reverse((at, id))));
			let Some(&(_, _, shown)) = current.first() else {
				return Ok(None);
			};
			let heads: Vec<StatementId> = current.iter().map(|&(_, _, id)| id).collect();
			let fields = [field];
			let graph = state
				.history(entity, &fields)
				.graph(heads.iter().copied())?;
			let mut versions = BTreeMap::new();
			for &id in graph.keys() {
				if let Some(recorded) = storage.get(id)?
					&& let Value::Blob { hash: content, .. } = &recorded.statement.value
				{
					let change = change_of(&reading, &recorded)?;
					versions.insert(
						id,
						(*content, change.map(|change| *change.hash()), recorded.at),
					);
				}
			}
			Ok::<_, NodeError>(Some((shown, heads, graph, versions)))
		})?
		else {
			return Ok(Vec::new());
		};
		// Of branches that merged, each line as the branch it came from has it.
		let merged = state
			.own
			.get(&entity)
			.and_then(Option::as_ref)
			.and_then(|own| state.text_of(own));
		let lines = match merged {
			None => self.blame_versions(space, path, secret, (shown, &graph, &versions))?,
			Some(merged) => {
				let merged = String::from_utf8_lossy(merged).into_owned();
				let blamed = (&heads[..], &graph, &versions);
				self.blame_merged(space, (path, secret), &merged, blamed)?
			}
		};
		// A line names the commit that recorded its version, as one of its parts.
		let revisions = open
			.stored
			.reading(|stored| revisions_by_part(stored.log().state(), &reading))?;
		let mut authors: BTreeMap<Hash, Option<Author>> = BTreeMap::new();
		let mut blamed = Vec::with_capacity(lines.len());
		for (text, (change, at)) in lines {
			let author = match change {
				None => None,
				Some(change) if authors.contains_key(&change) => authors[&change].clone(),
				Some(change) => {
					let author = open.stored.reading(|stored| {
						match stored.log().change(ChangeId::from_hash(change))? {
							Some(header) => self.author_with_key(open, stored, header.author()),
							None => Ok(None),
						}
					})?;
					authors.insert(change, author.clone());
					author
				}
			};
			blamed.push(BlameLine {
				text,
				revision: change.and_then(|change| revisions.get(&change).copied()),
				author,
				at: at.millis(),
			});
		}
		Ok(blamed)
	}

	/// The file at `path` of a folder whose lines are asked for, and whether it is a secret one:
	/// that only if `secrets` says so, with the secrets unlocked.
	fn blamed_file(
		&self,
		space: SpaceId,
		state: &FolderState,
		path: &str,
		secrets: bool,
	) -> Result<(EntityId, bool), NodeError> {
		let entity = match (state.by_path.get(path), state.sealed.get(path)) {
			(Some(current), _) => current.entity,
			(None, Some(_)) if !secrets => return Err(NodeError::SecretLines(path.to_owned())),
			(None, Some(_)) => return Err(NodeError::SecretsLocked),
			(None, None) => return Err(NodeError::NotInFolder(path.to_owned())),
		};
		let secret = state.is_secret(entity);
		if secret && !secrets {
			return Err(NodeError::SecretLines(path.to_owned()));
		}
		if secret && !self.secrets_unlocked(space) {
			return Err(NodeError::SecretsLocked);
		}
		Ok((entity, secret))
	}

	/// The lines of `text`, the merge of the branches whose versions are `heads`, each as the
	/// branch it came from has it, as [`Library::blame_versions`] tells of each; a line that no
	/// branch holds as it is, the merge made, once the last branch came.
	#[allow(clippy::type_complexity, reason = "what blame read, passed along")]
	fn blame_merged(
		&self,
		space: SpaceId,
		(path, secret): (&str, bool),
		text: &str,
		(heads, graph, versions): (
			&[StatementId],
			&nibkeep_model::Graph,
			&BTreeMap<StatementId, (Hash, Option<Hash>, Timestamp)>,
		),
	) -> Result<Vec<(String, Made)>, NodeError> {
		let mut lines: Vec<(String, Option<Made>)> = split_lines(text)
			.into_iter()
			.map(|line| (line, None))
			.collect();
		let mut newest: Option<Made> = None;
		for &head in heads {
			let Some(&(content, change, at)) = versions.get(&head) else {
				continue;
			};
			if newest.is_none_or(|newest| order(newest) < order((change, at))) {
				newest = Some((change, at));
			}
			let blamed = self.blame_versions(space, path, secret, (head, graph, versions))?;
			let before = self
				.version_bytes(space, &content, secret)?
				.ok_or_else(|| NodeError::NoCopyHere(path.to_owned()))?;
			let before = String::from_utf8_lossy(&before);
			for (line, carried) in lines.iter_mut().zip(carried(&before, text, &blamed)) {
				if let Some(carried) = carried
					&& line.1.is_none_or(|earlier| order(carried) < order(earlier))
				{
					line.1 = Some(carried);
				}
			}
		}
		// What no branch held as it is, the merge made, once the last branch came.
		Ok(lines
			.into_iter()
			.filter_map(|(line, made)| Some((line, made.or(newest)?)))
			.collect())
	}

	/// The lines of the version `shown` of a file, each with the version that last changed
	/// it, as `graph` gives the versions it builds on and `versions` their contents, the
	/// changes that made them and when: each version's lines are carried from the versions
	/// it replaced, read before it, and a line that several carry takes the earliest of
	/// what they give, so that a merge names the version each line came from.
	#[allow(clippy::type_complexity, reason = "what blame read, passed along")]
	fn blame_versions(
		&self,
		space: SpaceId,
		path: &str,
		secret: bool,
		(shown, graph, versions): (
			StatementId,
			&nibkeep_model::Graph,
			&BTreeMap<StatementId, (Hash, Option<Hash>, Timestamp)>,
		),
	) -> Result<Vec<(String, Made)>, NodeError> {
		let made = |id: &StatementId| versions.get(id).map(|&(_, change, at)| (change, at));
		let order_of = |id: StatementId| (made(&id).map(|(_, at)| at), id);
		// How many of the versions it replaced each waits for, and which wait for it.
		let mut parents_left: BTreeMap<StatementId, usize> = BTreeMap::new();
		let mut children: BTreeMap<StatementId, Vec<StatementId>> = BTreeMap::new();
		for (&id, parents) in graph {
			parents_left.insert(id, parents.len());
			for parent in parents {
				children.entry(*parent).or_default().push(id);
			}
		}
		// Each version once all it replaced are read, by when it was recorded; then, of a
		// history that goes round in a circle, as only a faulty replica writes, the rest. A
		// version's lines are let go once every version that replaced it is read.
		let mut ready: BTreeSet<(Option<Timestamp>, StatementId)> = parents_left
			.iter()
			.filter(|&(_, &left)| left == 0)
			.map(|(&id, _)| order_of(id))
			.collect();
		let mut rest: BTreeSet<(Option<Timestamp>, StatementId)> =
			graph.keys().map(|&id| order_of(id)).collect();
		let mut unread_children: BTreeMap<StatementId, usize> = children
			.iter()
			.map(|(&id, children)| (id, children.len()))
			.collect();
		let mut read: BTreeMap<StatementId, (String, Vec<(String, Made)>)> = BTreeMap::new();
		while let Some(next) = ready.pop_first().or_else(|| rest.first().copied()) {
			if !rest.remove(&next) {
				continue;
			}
			let (_, id) = next;
			let (Some(&(content, change, at)), Some(parents)) = (versions.get(&id), graph.get(&id))
			else {
				continue;
			};
			let bytes = self
				.version_bytes(space, &content, secret)?
				.ok_or_else(|| NodeError::NoCopyHere(path.to_owned()))?;
			if !super::diff::is_text(&bytes) {
				return Err(NodeError::NotText(path.to_owned()));
			}
			let text = String::from_utf8_lossy(&bytes).into_owned();
			let mut lines: Vec<(String, Option<Made>)> = split_lines(&text)
				.into_iter()
				.map(|line| (line, None))
				.collect();
			for parent in parents {
				let Some((before, blamed)) = read.get(parent) else {
					continue;
				};
				for (line, carried) in lines.iter_mut().zip(carried(before, &text, blamed)) {
					if let Some(carried) = carried
						&& line.1.is_none_or(|earlier| order(carried) < order(earlier))
					{
						line.1 = Some(carried);
					}
				}
			}
			let lines = lines
				.into_iter()
				.map(|(line, carried)| (line, carried.unwrap_or((change, at))))
				.collect();
			for parent in parents {
				if let Some(left) = unread_children.get_mut(parent) {
					*left = left.saturating_sub(1);
					if *left == 0 && *parent != shown {
						read.remove(parent);
					}
				}
			}
			for child in children.get(&id).into_iter().flatten() {
				if let Some(left) = parents_left.get_mut(child) {
					*left = left.saturating_sub(1);
					if *left == 0 {
						ready.insert(order_of(*child));
					}
				}
			}
			read.insert(id, (text, lines));
		}
		Ok(read
			.remove(&shown)
			.map_or_else(Vec::new, |(_, lines)| lines))
	}
}

/// What made a line: the change that recorded its version, if a change did, and when.
type Made = (Option<Hash>, Timestamp);

/// The order in which what made a line goes first, of several: the earliest.
const fn order((change, at): Made) -> (Timestamp, Option<Hash>) {
	(at, change)
}

/// What the log lists as one entry: a commit, or another change.
struct Grouped {
	/// What it did to the folder's files, links and folders, by path.
	changes: Vec<PlaceChange>,
	/// What it changed of what the space records of the Git repositories there, by path.
	repositories: Vec<PlaceChange>,
	/// Whether the place here has taken it in, if that is known.
	in_copy: Option<bool>,
}

impl Grouped {
	const fn new(in_copy: Option<bool>) -> Self {
		Self {
			changes: Vec::new(),
			repositories: Vec::new(),
			in_copy,
		}
	}
}

/// The changes that a place has taken in, as `taken` names them.
fn taken_in(
	commits: &Commits<'_, LogChanges<'_>>,
	taken: Taken,
	changes: &LogChanges<'_>,
) -> Result<ChangeSet, NodeError> {
	let mut set = commits.shown(taken.up_to)?;
	for commit in taken.commits {
		set.join(commits.state_of(commit)?, changes)?;
	}
	Ok(set)
}

/// What one entry of the log did, by path, each once: a new folder only where nothing in it is
/// listed, and what came to a path only as new.
fn in_order(mut changes: Vec<PlaceChange>) -> Vec<PlaceChange> {
	changes.sort_by(|a, b| a.path.cmp(&b.path));
	changes.dedup();
	let coming: BTreeSet<String> = (changes.iter())
		.filter(|change| change.change != Change::Deleted)
		.map(|change| change.path.clone())
		.collect();
	let new: BTreeSet<String> = (changes.iter())
		.filter(|change| change.change == Change::New)
		.map(|change| change.path.clone())
		.collect();
	changes.retain(|change| match change.change {
		Change::New if change.path.ends_with('/') => {
			let mut after = coming.range(change.path.clone()..).skip(1);
			!after
				.next()
				.is_some_and(|path| path.starts_with(&change.path))
		}
		Change::Edited | Change::Executable(_) => !new.contains(&change.path),
		_ => true,
	});
	changes
}

/// The entries of the log, newest first, with what one device saved outside commits, one save
/// soon after another, as one entry.
fn saves_together(entries: impl Iterator<Item = FolderLogEntry>) -> Vec<FolderLogEntry> {
	let mut together: Vec<FolderLogEntry> = Vec::new();
	// When the oldest save of the last entry was made.
	let mut oldest = 0;
	for entry in entries {
		if let Some(last) = together.last_mut()
			&& last.revision.is_none()
			&& entry.revision.is_none()
			&& last.author == entry.author
			&& last.in_copy == entry.in_copy
			&& oldest <= entry.at.saturating_add(SOON)
		{
			last.changes.extend(entry.changes);
			last.changes = in_order(std::mem::take(&mut last.changes));
			last.repositories.extend(entry.repositories);
			last.repositories = in_order(std::mem::take(&mut last.repositories));
			oldest = entry.at;
			continue;
		}
		oldest = entry.at;
		together.push(entry);
	}
	together
}

/// What something in a folder is to the log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
	Folder,
	Repository,
	/// A file or a link.
	File,
}

/// Values of one field over time, in order.
type OverTime<T> = BTreeMap<EntityId, Vec<((Timestamp, StatementId), T)>>;

/// What changes told of all that is in a folder, or ever was.
struct Past {
	/// The folder, and those shown as one with it.
	roots: BTreeSet<EntityId>,
	/// The top of the space, where something without a home is.
	top: EntityId,
	kinds: BTreeMap<EntityId, Kind>,
	names: OverTime<String>,
	homes: OverTime<EntityId>,
	/// What was in a tree, the earlier shape of a folder, whose path there said its name, with
	/// when it first had a home, from when on its name counts.
	in_trees: BTreeMap<EntityId, Option<Timestamp>>,
	/// What each change said of each of them, by the change, or the one it came from if a purge
	/// stated it again, and when it was recorded.
	told: BTreeMap<(ChangeId, Timestamp), BTreeMap<EntityId, Said>>,
}

impl Past {
	/// Reads what changes told of all that is, or ever was, in the folders `roots`.
	fn read<S: Statements>(
		state: &State<S>,
		reading: &Reading<'_>,
		roots: &BTreeSet<EntityId>,
	) -> Result<Self, NodeError>
	where
		NodeError: From<S::Error>,
	{
		let storage = state.storage();
		let mut past = Self {
			roots: roots.clone(),
			top: top(reading.space),
			kinds: BTreeMap::new(),
			names: BTreeMap::new(),
			homes: BTreeMap::new(),
			in_trees: BTreeMap::new(),
			told: BTreeMap::new(),
		};
		// Everything that has ever had a home, by its homes.
		let mut inside: BTreeMap<EntityId, BTreeSet<EntityId>> = BTreeMap::new();
		for recorded in storage.in_field(&PARENT_FOLDER)? {
			if let Value::Reference(home) = recorded.statement.value {
				let entity = state.canonical(recorded.statement.entity)?;
				let home = state.canonical(home)?;
				inside.entry(home).or_default().insert(entity);
				let at = (recorded.at, recorded.statement.id);
				past.homes.entry(entity).or_default().push((at, home));
			}
		}
		past.read_trees(state, reading.space, &mut inside)?;
		if roots.contains(&past.top) {
			for kind in KEPT.iter().chain([&TREE]) {
				for recorded in storage.typed(kind)? {
					let entity = state.canonical(recorded.statement.entity)?;
					if !past.homes.contains_key(&entity)
						&& storage.of_field(entity, &IN_TREE)?.is_empty()
					{
						inside.entry(past.top).or_default().insert(entity);
					}
				}
			}
		}
		let mut found = BTreeSet::new();
		let mut waiting: Vec<EntityId> = roots.iter().copied().collect();
		while let Some(folder) = waiting.pop() {
			for &entity in inside.get(&folder).into_iter().flatten() {
				if !roots.contains(&entity) && found.insert(entity) {
					waiting.push(entity);
				}
			}
		}
		for entity in found {
			past.read_one(state, reading, entity)?;
		}
		for homes in past.homes.values_mut() {
			homes.sort();
		}
		for names in past.names.values_mut() {
			names.sort();
		}
		Ok(past)
	}

	/// Reads where things were while they were in trees, the earlier shape of folders: their
	/// paths told it, and the folders on them are those that the trees' folders have now, as if
	/// they had always been there.
	fn read_trees<S: Statements>(
		&mut self,
		state: &State<S>,
		space: SpaceId,
		inside: &mut BTreeMap<EntityId, BTreeSet<EntityId>>,
	) -> Result<(), NodeError>
	where
		NodeError: From<S::Error>,
	{
		let storage = state.storage();
		let mut trees: OverTime<EntityId> = BTreeMap::new();
		// The way to each folder that a path named, which many files share.
		let mut ways: BTreeMap<(EntityId, String), Vec<EntityId>> = BTreeMap::new();
		for recorded in storage.in_field(&TREE_PATH)? {
			let Some(path) = recorded.statement.value.as_text() else {
				continue;
			};
			let entity = state.canonical(recorded.statement.entity)?;
			if let Entry::Vacant(vacant) = trees.entry(entity) {
				let homes = self.homes.get(&entity).into_iter().flatten();
				let first = homes.map(|((at, _), _)| *at).min();
				self.in_trees.insert(entity, first);
				let mut list = Vec::new();
				for id in storage.of_field(entity, &IN_TREE)? {
					if let Some(named) = storage.get(id)?
						&& let Value::Reference(tree) = named.statement.value
					{
						list.push(((named.at, id), state.canonical(tree)?));
					}
				}
				list.sort();
				vacant.insert(list);
			}
			let at = (recorded.at, recorded.statement.id);
			let Some(&tree) = last_by(&trees, entity, at.0, false)
				.or_else(|| trees[&entity].first().map(|(_, tree)| tree))
			else {
				continue;
			};
			let (folder, name) = path.rsplit_once('/').unwrap_or(("", path));
			let key = (tree, folder.to_owned());
			if !ways.contains_key(&key) {
				let mut way = Vec::new();
				for folder in way_in_tree(space, tree, path) {
					way.push(state.canonical(folder)?);
				}
				let (folders, _) = split_tree_path(path);
				for ((&folder, &home), path) in
					(way.iter().zip(&way[1..])).zip(folders.iter().rev())
				{
					let name = path.rsplit_once('/').map_or(*path, |(_, name)| name);
					let always = (Timestamp::new(0, 0), recorded.statement.id);
					self.homes.entry(folder).or_default().push((always, home));
					let names = self.names.entry(folder).or_default();
					names.push((always, name.to_owned()));
					self.kinds.insert(folder, Kind::Folder);
					inside.entry(home).or_default().insert(folder);
				}
				ways.insert(key.clone(), way);
			}
			let home = ways[&key][0];
			self.homes.entry(entity).or_default().push((at, home));
			let names = self.names.entry(entity).or_default();
			names.push((at, name.to_owned()));
			inside.entry(home).or_default().insert(entity);
		}
		Ok(())
	}

	/// Reads what changes told of one thing.
	fn read_one<S: Statements>(
		&mut self,
		state: &State<S>,
		reading: &Reading<'_>,
		entity: EntityId,
	) -> Result<(), NodeError>
	where
		NodeError: From<S::Error>,
	{
		let storage = state.storage();
		let mut kind = None;
		let mut told: Vec<((ChangeId, Timestamp), FieldName, Option<Value>)> = Vec::new();
		for (field, ids) in storage.of_entity(entity)? {
			for id in ids {
				let Some(recorded) = storage.get(id)? else {
					continue;
				};
				let value = &recorded.statement.value;
				if field == fields::TYPE
					&& let Some(name) = value.as_text()
				{
					kind = match name {
						name if name == GIT_REPOSITORY.as_str() => Some(Kind::Repository),
						name if name == FOLDER.as_str() || name == TREE.as_str() => {
							Some(Kind::Folder)
						}
						name if is_kept(name) => Some(Kind::File),
						_ => kind,
					};
				}
				let named_by_path = (self.in_trees.get(&entity))
					.is_some_and(|first| first.is_none_or(|first| recorded.at < first));
				if field == fields::NAME
					&& !named_by_path
					&& let Some(name) = value.as_name_text()
				{
					let at = (recorded.at, id);
					let name = Name::new(name).full().to_owned();
					self.names.entry(entity).or_default().push((at, name));
				}
				// That a tree became folders is no change to what is in it.
				let turned = (recorded.statement.qualifiers.get(&fields::MIGRATED_FROM))
					.and_then(migration::read_note)
					.is_some_and(|(migration, _)| migration == TREES_TO_FOLDERS);
				if !turned && let Some(change) = change_of(reading, &recorded)? {
					told.push(((change, recorded.at), field.clone(), Some(value.clone())));
				}
				// A record of a repository may only lose a value, such as a remote.
				if RECORD.contains(&field) {
					for removal in storage.removals(id)? {
						if let Some(change) = removal.change.map(ChangeId::from_hash) {
							let from = reading.changes.removal_restated_from(change, id)?;
							let made = (from.unwrap_or(change), removal.at);
							told.push((made, field.clone(), None));
						}
					}
				}
			}
		}
		let Some(kind) = kind else {
			return Ok(());
		};
		self.kinds.insert(entity, kind);
		for (change, field, value) in told {
			let about = self.told.entry(change).or_default();
			let said = about.entry(entity).or_default();
			match value {
				Some(value) => drop(said.fields.insert(field, value)),
				None => said.removed = true,
			}
		}
		Ok(())
	}

	/// The path that something had at a moment, or before it, if it was in the folder then,
	/// with the folders that it was in, the innermost first.
	fn way_to(
		&self,
		entity: EntityId,
		at: Timestamp,
		before: bool,
	) -> Option<(String, Vec<EntityId>)> {
		let mut names = Vec::new();
		let mut way = Vec::new();
		let mut next = entity;
		while !self.roots.contains(&next) {
			if way.contains(&next) {
				return None;
			}
			names.push(last_by(&self.names, next, at, before)?);
			way.push(next);
			let home = last_by(&self.homes, next, at, before);
			next = home.copied().unwrap_or(self.top);
			if next == self.top && !self.roots.contains(&self.top) {
				return None;
			}
		}
		let path = (names.iter().rev()).fold(String::new(), |path, name| joined(&path, name));
		way.remove(0);
		Some((path, way))
	}

	/// The path that something had at a moment, or before it, if it was in the folder then.
	fn path(&self, entity: EntityId, at: Timestamp, before: bool) -> Option<String> {
		self.way_to(entity, at, before).map(|(path, _)| path)
	}

	/// Whether what a change said at a moment is about `chosen`: about it, about something in
	/// it, or about where a folder that it was in is.
	fn is_about(&self, about: &BTreeMap<EntityId, Said>, chosen: EntityId, at: Timestamp) -> bool {
		let within = |inner: EntityId, outer: EntityId| {
			[true, false].into_iter().any(|before| {
				self.way_to(inner, at, before)
					.is_some_and(|(_, way)| way.contains(&outer))
			})
		};
		about.iter().any(|(&entity, said)| {
			entity == chosen
				|| within(entity, chosen)
				|| (said.is_of_place() && !said.has(&fields::TYPE) && within(chosen, entity))
		})
	}

	/// What the folder holds at `path` as it is `now`, or else held there last: a file or a
	/// link before a folder, and that before a Git repository.
	fn held_at(&self, path: &str, now: &FolderState) -> Option<EntityId> {
		let file = now.by_path.get(path).map(|current| current.entity);
		let folder = || now.folders.get(path)?.first().copied();
		let repository = || {
			let mut recorded = now.repositories.values();
			recorded
				.find(|recorded| recorded.path == path)
				.map(|recorded| recorded.entity)
		};
		// Of what is gone, what came to the path last.
		let gone = || {
			let came = |entity: EntityId| {
				let last = |at: Option<&(Timestamp, StatementId)>| at.map(|(at, _)| *at);
				let name = self.names.get(&entity).and_then(|list| list.last());
				let home = self.homes.get(&entity).and_then(|list| list.last());
				last(name.map(|(at, _)| at)).max(last(home.map(|(at, _)| at)))
			};
			(self.kinds.keys().copied())
				.filter(|&entity| {
					let last = came(entity).and_then(|at| self.path(entity, at, false));
					last.is_some_and(|last| last == path)
				})
				.max_by_key(|&entity| came(entity))
		};
		file.or_else(folder).or_else(repository).or_else(gone)
	}

	/// What a change that said `said` of something did to it, at the path it had then, or
	/// before for what it moved or took away.
	fn what_it_did(&self, (entity, said): (EntityId, &Said), at: Timestamp) -> Option<PlaceChange> {
		let kind = self.kinds[&entity];
		let shown = |path: String| match kind {
			Kind::Folder => format!("{path}/"),
			_ => path,
		};
		// Only a path that a folder on a disk may hold shows, as in a diff.
		let safe = |path: Option<String>| path.filter(|path| is_safe_path(path));
		let now = safe(self.path(entity, at, false));
		let before = safe(self.path(entity, at, true));
		let change = |path: String, change: Change| Some(PlaceChange { path, change });
		if said.fields.get(&fields::DELETED) == Some(&Value::Boolean(true)) {
			return change(shown(before.or(now)?), Change::Deleted);
		}
		if said.has(&fields::TYPE) {
			return change(shown(now?), Change::New);
		}
		if said.is_of_place() {
			match (before, &now) {
				// Moved into the folder, or out of it.
				(None, Some(now)) => return change(shown(now.clone()), Change::New),
				(Some(before), None) => return change(shown(before), Change::Deleted),
				(Some(before), Some(now)) if before != *now => {
					let from = shown(before);
					return change(shown(now.clone()), Change::Moved { from });
				}
				_ => {}
			}
		}
		let did = match kind {
			Kind::Folder => return None,
			Kind::Repository => (said.removed || RECORD.iter().any(|field| said.has(field)))
				.then_some(Change::Edited),
			// A secret file's new version is sealed, and shows by its size, which is ordinary.
			Kind::File
				if [CONTENT, SECRET_CONTENT, SIZE, LINK_TARGET]
					.iter()
					.any(|field| said.has(field)) =>
			{
				Some(Change::Edited)
			}
			Kind::File => match said.fields.get(&EXECUTABLE) {
				Some(Value::Boolean(executable)) => Some(Change::Executable(*executable)),
				_ => None,
			},
		};
		change(now?, did?)
	}
}

/// The fields that record a Git repository, but for where it is.
const RECORD: [FieldName; 5] = [
	GIT_REMOTE,
	GIT_BRANCH,
	GIT_UPSTREAM,
	GIT_UPSTREAM_BRANCH,
	GIT_COMMIT,
];

/// The revision of the commit that each change is a part of.
fn revisions_by_part<S: Statements>(
	state: &State<S>,
	reading: &Reading<'_>,
) -> Result<BTreeMap<Hash, EntityId>, NodeError>
where
	NodeError: From<S::Error>,
{
	let commits = Commits::read(state, &reading.changes)?;
	let mut by_part = BTreeMap::new();
	for commit in commits.all() {
		for part in commits.parts(commit)? {
			by_part.insert(*part.hash(), commit.entity);
		}
	}
	Ok(by_part)
}

/// The types of what is kept in folders.
const KEPT: [TypeName; 5] = [FILE, SECRET_FILE, SYMBOLIC_LINK, FOLDER, GIT_REPOSITORY];

/// Whether something of the type `name` is kept in folders.
fn is_kept(name: &str) -> bool {
	KEPT.iter().any(|kind| kind.as_str() == name)
}

/// The last value of something by a moment, or before it.
fn last_by<T>(over_time: &OverTime<T>, of: EntityId, at: Timestamp, before: bool) -> Option<&T> {
	let list = over_time.get(&of)?;
	(list.iter().rev())
		.find(|((when, _), _)| if before { *when < at } else { *when <= at })
		.map(|(_, value)| value)
}

/// The lines of a text, without their ends.
pub(super) fn split_lines(text: &str) -> Vec<String> {
	text.lines().map(str::to_owned).collect()
}

/// Of each line of `after`, what made it, if `before`, whose lines `blamed` says what made,
/// held it already.
fn carried(before: &str, after: &str, blamed: &[(String, Made)]) -> Vec<Option<Made>> {
	let after_lines = nibkeep_merge::lines(after.as_bytes());
	let hunks = nibkeep_merge::diff(&nibkeep_merge::lines(before.as_bytes()), &after_lines);
	let made = |line: usize| blamed.get(line).map(|(_, made)| *made);
	let mut lines = Vec::with_capacity(after_lines.len());
	let mut old = 0;
	for hunk in &hunks {
		lines.extend((old..hunk.old.start).map(made));
		lines.extend(hunk.new.clone().map(|_| None));
		old = hunk.old.end;
	}
	lines.extend((old..).take(after_lines.len() - lines.len()).map(made));
	lines
}
