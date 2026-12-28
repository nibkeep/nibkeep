//! What a replica keeps of its spaces' sealed blobs, and so asks for in each sync: by its
//! device's role, size and pins, and when its files were last opened on the device
//! ([technical design: the planner]).
//!
//! [technical design: the planner]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#99-the-planner

use std::collections::{BTreeMap, BTreeSet};

use nibkeep_base::{EntityId, Hash, SpaceId, StatementId};
use nibkeep_crypto::rand_core::CryptoRng;
use nibkeep_governance::{DEVICE, PINNED};
use nibkeep_log::DeviceRole;
use nibkeep_model::storage::Statements;
use nibkeep_model::{Operation, State, Statement, Value, fields};
use nibkeep_std::{CONTENT, FILE, TAKEN};
use nibkeep_store::StoredLog;
use nibkeep_time::{Day, Start};

use super::Library;
use super::policies::{Kept, facts_of, own_choices, size_of};
use crate::{NodeError, place};

/// What an everyday computer keeps without a size set: this share of its disk's size, a
/// tenth.
const SHARE_OF_DISK: u64 = 10;

/// The longest pack of a file's versions that every replica keeps, by the length that its
/// statement gives: 3 MiB, some 1 MiB sealed.
pub(crate) const SMALL_PACK: u64 = 3 << 20;

/// How long a file opened on this device is kept whatever the size: 10 minutes, so that
/// opening it fetches it.
pub(crate) const OPENED_FOR: u64 = 600_000;

/// A moment, as files are ranked by it: a day, and a second of it, in UTC as recorded, or as
/// the camera's clock said for when a photo was taken.
pub(super) type Moment = (Day, u32);

/// The moment of a time in milliseconds since 1970.
pub(super) fn moment(millis: u64) -> Option<Moment> {
	Day::from_unix_millis(millis, 0).map(|day| (day, Day::second_of_day(millis, 0)))
}

/// What a replica keeps of a space's sealed blobs, by the contents they seal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Keeps {
	/// Every blob: on an everyday device while no device of the space is an archive node.
	All,
	/// Every blob but those of these contents: on an archive node, the contents that only
	/// files kept in place hold.
	AllBut(BTreeSet<Hash>),
	/// On an everyday device: the blobs of contents that no file of the space holds or held,
	/// which every replica keeps, and those of the files' contents that it keeps.
	Some {
		/// Every content that a file of the space holds or held, and its long packs.
		files: BTreeSet<Hash>,
		/// Those of them that it keeps.
		kept: BTreeSet<Hash>,
	},
	/// No blob: on a device that drops the space, whose copies go as the copies elsewhere
	/// are proven
	/// ([technical design](https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#1310-devices-that-choose-their-spaces)).
	Nothing,
}

impl Keeps {
	/// Whether a blob of this content is kept.
	pub(crate) fn keeps(&self, content: &Hash) -> bool {
		match self {
			Self::All => true,
			Self::AllBut(not) => !not.contains(content),
			Self::Some { files, kept } => !files.contains(content) || kept.contains(content),
			Self::Nothing => false,
		}
	}
}

/// What a space's files tell the plan.
#[derive(Default)]
struct Files {
	/// On an everyday device, every content that a file of the space holds or held, deleted
	/// or not, and the packs longer than every replica keeps.
	all: BTreeSet<Hash>,
	/// Of those packs, the ones that could make a blob spare that this replica holds, which it
	/// keeps until they did.
	packs: BTreeSet<Hash>,
	/// The current content of each file that is neither deleted nor moved away, with its
	/// size and the newest moment of the files that hold it.
	current: BTreeMap<Hash, (Moment, u64)>,
	/// The current contents kept whatever the size: those of files pinned to this device,
	/// of folders with a root on it, and opened on it lately.
	always: BTreeSet<Hash>,
	/// The current contents that only files kept in place hold, whose originals stand for
	/// them: no device keeps them sealed, but those pinned to it or in its places, and an
	/// everyday device those opened on it lately.
	in_place: BTreeSet<Hash>,
}

/// A file's current content, as an everyday device ranks it against the others of every
/// space.
struct Ranked {
	newest: Moment,
	space: SpaceId,
	content: Hash,
	size: u64,
}

impl Library {
	/// How many bytes of files this device keeps as an everyday device: as the person set it,
	/// else a tenth of the size of the disk its replica is on, on a computer, and none on a
	/// phone, which keeps thumbnails alone ([technical design: the planner]).
	///
	/// [technical design: the planner]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#99-the-planner
	///
	/// # Errors
	///
	/// Returns an error if the personal space cannot be read.
	pub fn keeps_up_to(&self) -> Result<u64, NodeError> {
		Ok(self
			.device_marks(self.info.device)?
			.keeps
			.unwrap_or_else(|| self.default_size()))
	}

	/// What this device keeps without a size set.
	fn default_size(&self) -> u64 {
		if place::whereabouts(&self.directory).phone {
			return 0;
		}
		fs4::total_space(&self.directory).map_or(0, |total| total / SHARE_OF_DISK)
	}

	/// The files pinned to one of the person's devices, in any space, by their IDs.
	///
	/// # Errors
	///
	/// Returns an error if the personal space cannot be read.
	pub fn pinned_files(&self, device: EntityId) -> Result<BTreeSet<EntityId>, NodeError> {
		let state = self.space(self.info.personal)?.stored.log().state();
		let device = state.canonical(device)?;
		Ok(state
			.current(device, &PINNED)?
			.iter()
			.filter_map(|statement| statement.value.as_reference())
			.collect())
	}

	/// Pins a file of a space to one of the person's devices that holds the space, which then
	/// keeps it whatever its size, or unpins it: in the personal space, where other members
	/// never see it. The device keeps it from its next sync.
	///
	/// # Errors
	///
	/// Returns [`NodeError::NotAFile`] if `file` is no file of the space,
	/// [`NodeError::WhichDevice`] if `device` is no device of the person's,
	/// [`NodeError::DeviceLacksSpace`] if it does not hold the space, as its choices say, and
	/// another error if the change cannot be saved.
	pub fn pin_file(
		&mut self,
		(space, file): (SpaceId, EntityId),
		device: EntityId,
		pinned: bool,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<(), NodeError> {
		// The file, and those merged into it, any of which a pin made before may name.
		let (file, members) = {
			let stored = &self.space(space)?.stored;
			let state = stored.log().state();
			let file = state.canonical(file)?;
			if pinned && (stored.is_gone(file)? || !state.types(file)?.contains(&FILE)) {
				return Err(NodeError::NotAFile(file.to_string()));
			}
			(file, state.merged(file)?)
		};
		let personal = self.info.personal;
		let state = self.space(personal)?.stored.log().state();
		let device = state.canonical(device)?;
		if state.is_deleted(device)? || !state.types(device)?.contains(&DEVICE) {
			return Err(NodeError::WhichDevice(format!(
				"{device} is no device of yours"
			)));
		}
		if pinned && !self.holding_devices(space)?.contains(&device) {
			return Err(NodeError::DeviceLacksSpace);
		}
		let current: Vec<StatementId> = state
			.current(device, &PINNED)?
			.iter()
			.filter(|statement| {
				statement
					.value
					.as_reference()
					.is_some_and(|pinned| pinned == file || members.contains(&pinned))
			})
			.map(|statement| statement.id)
			.collect();
		let operation = match (pinned, current.is_empty()) {
			(true, true) => Operation::assert(Statement::new(
				StatementId::random(rng),
				device,
				PINNED,
				Value::Reference(file),
			)),
			(false, false) => Operation::retract(device, current),
			_ => return Ok(()),
		};
		self.commit(personal, vec![operation], wall_millis, rng)
	}

	/// Records that a file of a space was opened on this device at `wall_millis`, outside the
	/// history: an everyday device then keeps it whatever its size for a while, which makes
	/// a sync fetch it, and ranks it by when it was last opened. It is never synced.
	///
	/// # Errors
	///
	/// Returns an error if the library has no such space, or the record cannot be saved.
	pub fn record_opened(
		&mut self,
		space: SpaceId,
		file: EntityId,
		wall_millis: u64,
	) -> Result<(), NodeError> {
		let open = self
			.spaces
			.get_mut(&space)
			.ok_or(NodeError::NoSpace(space))?;
		let file = open.stored.log().state().canonical(file)?;
		open.stored.record_opened(file, wall_millis)?;
		Ok(())
	}

	/// The other replicas whose latest accounts list a sealed copy of a file's current
	/// content, which a sync with one of them would bring: those to look for when the file is
	/// opened on this device and it lacks the content.
	///
	/// # Errors
	///
	/// Returns an error if the library has no such space, or it cannot be read.
	pub fn holders_of(
		&self,
		space: SpaceId,
		file: EntityId,
	) -> Result<Vec<crate::Replica>, NodeError> {
		let content = {
			let state = self.space(space)?.stored.log().state();
			let file = state.canonical(file)?;
			state
				.current(file, &CONTENT)?
				.iter()
				.find_map(|statement| match statement.value {
					Value::Blob { hash: content, .. } => Some(content),
					_ => None,
				})
		};
		let sealed = self.space(space)?.sealed_sources(content)?;
		let mut holders = Vec::new();
		for replica in self.replicas()?.into_iter().chain(self.peers()?) {
			let Some(key) = replica
				.signing
				.as_ref()
				.filter(|_| !replica.this)
				.map(nibkeep_crypto::VerifyingKey::id)
			else {
				continue;
			};
			if holders.iter().any(|holder: &crate::Replica| {
				holder
					.signing
					.as_ref()
					.map(nibkeep_crypto::VerifyingKey::id)
					== Some(key)
			}) {
				continue;
			}
			// One that holds all that the content is read from.
			if !sealed.is_empty()
				&& self.listed_blobs(space, key)?.is_some_and(|listed| {
					(sealed.iter()).all(|copies| copies.iter().any(|copy| listed.contains(copy)))
				}) {
				holders.push(replica);
			}
		}
		Ok(holders)
	}

	/// What this replica keeps of each of its spaces' sealed blobs, as of `wall_millis`
	/// ([technical design: the planner]).
	///
	/// [technical design: the planner]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#99-the-planner
	pub(crate) fn plan(&self, wall_millis: u64) -> Result<BTreeMap<SpaceId, Keeps>, NodeError> {
		let marks = self.device_marks(self.info.device)?;
		let archive = marks.role == DeviceRole::Archive;
		let pinned = self.pinned_files(self.info.device)?;
		let mut plan = BTreeMap::new();
		let mut ranked = Vec::new();
		let mut used: u64 = 0;
		for &space in self.spaces.keys() {
			if self.is_dropping(space) {
				plan.insert(space, Keeps::Nothing);
				continue;
			}
			if !archive && !self.has_archive_node(space)? {
				plan.insert(space, Keeps::All);
				continue;
			}
			let files = self.planned_files(space, (&pinned, archive), wall_millis)?;
			if archive {
				plan.insert(space, Keeps::AllBut(files.in_place));
				continue;
			}
			for content in &files.always {
				used = used.saturating_add(files.current.get(content).map_or(0, |(_, size)| *size));
			}
			ranked.extend(
				files
					.current
					.iter()
					.filter(|(content, _)| !files.always.contains(*content))
					.map(|(content, (newest, size))| Ranked {
						newest: *newest,
						space,
						content: *content,
						size: *size,
					}),
			);
			let mut kept = files.packs;
			for content in &files.always {
				kept.extend(self.kept_for_content(space, content)?);
			}
			plan.insert(
				space,
				Keeps::Some {
					files: files.all,
					kept,
				},
			);
		}
		if !ranked.is_empty() {
			let size = marks.keeps.unwrap_or_else(|| self.default_size());
			// Newest first, each that still fits: one too large for what is left is passed
			// over, so that one large file leaves room for the smaller ones after it.
			ranked.sort_by(|a, b| {
				b.newest
					.cmp(&a.newest)
					.then(a.space.cmp(&b.space))
					.then(a.content.cmp(&b.content))
			});
			for each in ranked {
				let Some(after) = used.checked_add(each.size).filter(|after| *after <= size) else {
					continue;
				};
				used = after;
				let keeping = self.kept_for_content(each.space, &each.content)?;
				if let Some(Keeps::Some { kept, .. }) = plan.get_mut(&each.space) {
					kept.extend(keeping);
				}
			}
		}
		Ok(plan)
	}

	/// Whether this replica keeps every pack of a space's files, however long, as it keeps every
	/// version: on an archive node, or while no device of the space is one.
	pub(super) fn keeps_every_version(&self, space: SpaceId) -> Result<bool, NodeError> {
		let marks = self.device_marks(self.info.device)?;
		Ok(!self.is_dropping(space)
			&& (marks.role == DeviceRole::Archive || !self.has_archive_node(space)?))
	}

	/// The contents whose sealed blobs a replica keeps so that it can read `content`: itself,
	/// and those that its recipe names.
	fn kept_for_content(
		&self,
		space: SpaceId,
		content: &Hash,
	) -> Result<BTreeSet<Hash>, NodeError> {
		let open = self.space(space)?;
		let mut kept = open.stored.sources_of(content, &open.keys)?;
		kept.insert(*content);
		Ok(kept)
	}

	/// The contents that the recipes of a file's versions name, those of the files merged into
	/// it included.
	pub(super) fn named_by_file(
		&self,
		space: SpaceId,
		members: &BTreeSet<EntityId>,
	) -> Result<BTreeSet<Hash>, NodeError> {
		let open = self.space(space)?;
		let mut named = BTreeSet::new();
		for member in members {
			named.extend(
				open.stored
					.named_by_versions((*member, &CONTENT), &open.keys)?,
			);
		}
		Ok(named)
	}

	/// What a space's files tell the plan: which contents only files kept in place hold; and
	/// on an everyday device, each other current content with when its newest file was taken
	/// or recorded, or last opened here, and which are kept whatever the size.
	fn planned_files(
		&self,
		space: SpaceId,
		(pinned, archive): (&BTreeSet<EntityId>, bool),
		wall_millis: u64,
	) -> Result<Files, NodeError> {
		let open = self.space(space)?;
		let state = open.stored.log().state();
		let storage = state.storage();
		let opened = open.stored.opened()?;
		let mut kept_here = self.kept_here(space)?;
		let policies = self.read_policies(space)?;
		let mut files = Files::default();
		if !archive {
			files.all = open.stored.contents_held_in(&FILE, &CONTENT)?;
			// New text of a version, which only files have, is no file's content itself.
			let texts = open.stored.log().texts(&open.keys)?;
			(files.all).extend(texts.into_iter().map(|(_, text)| text.content));
			let packs = open.stored.packs_if_fetched(&open.keys);
			for (pack, is_wanted) in packs.longer_than(SMALL_PACK)? {
				files.all.insert(pack);
				if is_wanted {
					files.packs.insert(pack);
				}
			}
		}
		let (mut in_store, mut in_place) = (BTreeSet::new(), BTreeSet::new());
		let mut seen = BTreeSet::new();
		for file in open
			.stored
			.find(&fields::TYPE, &Value::Text(FILE.to_string()))?
		{
			let file = state.canonical(file)?;
			if !seen.insert(file) {
				continue;
			}
			let members = state.merged(file)?;
			if gone(&open.stored, file)? || !state.types(file)?.contains(&FILE) {
				continue;
			}
			let Some((content, statement)) =
				state
					.current(file, &CONTENT)?
					.into_iter()
					.find_map(|statement| match statement.value {
						Value::Blob { hash: content, .. } => Some((content, statement.id)),
						_ => None,
					})
			else {
				continue;
			};
			let mut is_kept = || -> Result<bool, NodeError> {
				let is_pinned = members.iter().any(|member| pinned.contains(member));
				Ok(is_pinned || kept_here.holds(file)?)
			};
			let choice = policies.choose(&own_choices(state, file)?, &facts_of(state, file)?);
			// The original stands for a content's copy only where no other version is read from
			// that. One without a sealed copy anywhere, as most, is named by no recipe.
			if choice.needs.kept == Kept::Store
				|| (!(open.stored.log().blob_keys(&content, &open.keys)?).is_empty()
					&& self.named_by_file(space, &members)?.contains(&content))
				|| (archive && is_kept()?)
			{
				in_store.insert(content);
			} else {
				in_place.insert(content);
			}
			if archive {
				continue;
			}
			let opened_at = members
				.iter()
				.filter_map(|member| opened.get(member))
				.max()
				.copied();
			let taken = taken_of(state, file)?;
			let recorded = storage
				.get(statement)?
				.and_then(|recorded| moment(recorded.at.millis()));
			let newest = [taken.or(recorded), opened_at.and_then(moment)]
				.into_iter()
				.flatten()
				.max()
				.unwrap_or((
					Day::from_days_since_epoch(0).unwrap_or_else(|| unreachable!()),
					0,
				));
			let size = size_of(state, file)?.unwrap_or(0);
			let lately = opened_at.is_some_and(|at| wall_millis.saturating_sub(at) < OPENED_FOR);
			if lately || is_kept()? {
				files.always.insert(content);
			}
			let entry = files.current.entry(content).or_insert((newest, size));
			entry.0 = entry.0.max(newest);
		}
		files.in_place = in_place.difference(&in_store).copied().collect();
		// Nor does an everyday device keep the contents that only files kept in place hold,
		// whose originals stand for them, but those it keeps whatever the size.
		let (in_place, always) = (&files.in_place, &files.always);
		files
			.current
			.retain(|content, _| !in_place.contains(content) || always.contains(content));
		Ok(files)
	}
}

/// When a photo or a video was taken, as its `std.taken` starts.
pub(super) fn taken_of<S: Statements>(
	state: &State<S>,
	file: EntityId,
) -> Result<Option<Moment>, NodeError>
where
	NodeError: From<S::Error>,
{
	Ok(state
		.current(file, &TAKEN)?
		.first()
		.and_then(|statement| match &statement.value {
			Value::Date(taken) => match taken.start() {
				Start::At { day, second } => Some((day, second.unwrap_or(0))),
				Start::BeginningOfTime => None,
			},
			_ => None,
		}))
}

/// Whether an entity is gone from its space: deleted, itself or with a folder, or moved to
/// another space.
pub(super) fn gone(stored: &StoredLog, entity: EntityId) -> Result<bool, NodeError> {
	let state = stored.log().state();
	Ok(stored.is_gone(entity)? || !state.current(entity, &fields::MOVED_INTO)?.is_empty())
}
