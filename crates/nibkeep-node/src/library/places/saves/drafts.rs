//! What the user's other devices hold that no commit recorded yet, as each tells the others
//! ([specification], [technical design]): this device's own drafts, told as they change, and
//! those of the others, kept in case the disk that they are on breaks.
//!
//! [specification]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/log.md#12-drafts
//! [technical design]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#1511-drafts-on-the-persons-other-devices

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::time::Duration;

use nibkeep_base::{Hash, SpaceId};
use nibkeep_crypto::rand_core::CryptoRng;
use nibkeep_crypto::{BlobReader, KeyId};
use nibkeep_log::drafts::{
	Draft, DraftContent, DraftPart, DraftsOf, DraftsRecord, MAX_DRAFTS_LEN, MAX_PARTS_SIZE,
};
use nibkeep_store::{
	KeptDrafts, KeptRecord, KnownVersions, Looks, NewPart, PartBytes, Save, SaveId, Saved, Saves,
	StoreError,
};

use crate::NodeError;
use crate::library::places::index::SecretVersions;
use crate::library::places::paths::is_safe_path;
use crate::library::{Library, MAX_DRIFT_MILLIS};

/// How long a sync waits for the program that works in the places, as the holder of the sync
/// role does for a moment when it begins, before it goes on without telling of new drafts.
const WAITS: Duration = Duration::from_secs(3);

/// The context of the key that the drafts are encrypted under on this device.
const CONTEXT: &str = "nibkeep 2026-12 kept drafts";

/// How much of what a record may hold is left free, for what sealing adds.
const SPARE: usize = 64 << 10;
const SPARE_IN_PARTS: u64 = 1 << 20;

/// How many bytes a draft takes in a record, at most, besides its path, its target and the
/// versions that it was edited from; and how many each of those takes.
const DRAFT_TAKES: usize = 256;
const VERSION_TAKES: usize = 36;

/// A record that is kept, opened.
struct Told {
	kept: KeptRecord,
	record: DraftsRecord,
	drafts: Vec<Draft>,
}

/// The drafts of this device in a space, as its last record does not tell them.
struct Untold {
	saves: Vec<Save>,
	/// The parts that the last record names and that are held, by their contents.
	held: BTreeMap<Hash, DraftPart>,
	/// When a new record is issued at the earliest, in milliseconds since 1970.
	after: u64,
}

/// Which of the drafts of a space a purge reaches: those that hold one of these contents, or
/// were edited from it, whatever file it was of, or one of these versions of a file.
struct Reached<'a> {
	contents: &'a BTreeSet<Hash>,
	versions: KnownVersions,
}

impl Reached<'_> {
	fn reaches(&self, draft: &Draft) -> bool {
		contents_of(draft).any(|content| {
			let version = draft.entity.map(|entity| (entity, content));
			self.contents.contains(&content)
				|| version.is_some_and(|version| self.versions.get(&version) == Some(&true))
		})
	}
}

/// The contents that a draft holds or was edited from.
fn contents_of(draft: &Draft) -> impl Iterator<Item = Hash> + '_ {
	let holds = match &draft.content {
		DraftContent::File { content, .. } => Some(*content),
		DraftContent::Link(_) => None,
	};
	holds.into_iter().chain(draft.from.iter().copied())
}

/// Whether a draft is what a save tells: one of the same number, unless the device's saves were
/// begun anew since.
fn is_of(draft: &Draft, save: &Save) -> bool {
	let holds_it = match (&draft.content, &save.saved) {
		(DraftContent::File { content, .. }, Saved::File { content: saved, .. }) => {
			content == saved
		}
		(DraftContent::Link(target), Saved::Link { target: saved }) => target == saved,
		_ => false,
	};
	holds_it
		&& (draft.number, draft.at) == (save.id.number(), save.kept_at)
		&& draft.path == save.path
}

/// Whether a save holds a version of its file that a purge took, or was edited from one.
fn is_reached(save: &Save, known: &KnownVersions) -> bool {
	let Some(entity) = save.entity else {
		return false;
	};
	let holds = match &save.saved {
		Saved::File { content, .. } => Some(content),
		Saved::Link { .. } | Saved::Secret { .. } => None,
	};
	(holds.into_iter().chain(&save.from))
		.any(|&content| known.get(&(entity, content)) == Some(&true))
}

/// A draft of the device of a replica, as a save.
fn as_save(of: DraftsOf, draft: &Draft) -> Save {
	Save {
		id: SaveId::from_number(draft.number),
		device: Some(of.replica),
		space: of.space,
		folder: draft.folder,
		path: draft.path.clone(),
		entity: draft.entity,
		kept_at: draft.at,
		saved: match &draft.content {
			DraftContent::File {
				content, length, ..
			} => Saved::File {
				content: *content,
				length: *length,
			},
			DraftContent::Link(target) => Saved::Link {
				target: target.clone(),
			},
		},
		executable: draft.executable,
		looks: Looks {
			size: 0,
			modified: None,
			read_at: 0,
		},
		from: draft.from.clone(),
		became: None,
		is_past: false,
	}
}

/// How many bytes a save takes at most as a draft in a record.
fn takes_at_most(save: &Save) -> usize {
	let target = match &save.saved {
		Saved::Link { target } => target.len(),
		_ => 0,
	};
	DRAFT_TAKES + save.path.len() + target + save.from.len() * VERSION_TAKES
}

/// Those of the last saves of a space's places that fit in one record: of the files that the space
/// has before new ones, and of each the smaller before the larger. None of a secret file.
fn that_fit(mut saves: Vec<Save>) -> Vec<Save> {
	let size = |save: &Save| match &save.saved {
		Saved::File { length, .. } => *length,
		Saved::Link { .. } | Saved::Secret { .. } => 0,
	};
	saves.retain(|save| !matches!(save.saved, Saved::Secret { .. }));
	saves.sort_by_key(|save| (save.entity.is_none(), size(save), save.id));
	let mut record = MAX_DRAFTS_LEN - SPARE;
	let mut parts = MAX_PARTS_SIZE - SPARE_IN_PARTS;
	saves.retain(|save| {
		let (Some(record_left), Some(parts_left)) = (
			record.checked_sub(takes_at_most(save)),
			parts.checked_sub(size(save)),
		) else {
			return false;
		};
		(record, parts) = (record_left, parts_left);
		true
	});
	saves.sort_by_key(|save| save.id);
	saves
}

impl Library {
	/// Whether this replica keeps any records of drafts.
	fn has_drafts(&self) -> bool {
		KeptDrafts::are_in(self.directory())
	}

	/// Does something with the drafts, making their database if there is none. Damaged ones are
	/// deleted: the other devices tell theirs again, and this one its own.
	fn with_drafts<T>(
		&self,
		does: impl FnOnce(&mut KeptDrafts) -> Result<T, StoreError>,
	) -> Result<T, StoreError> {
		let done = KeptDrafts::open(self.directory(), &self.derived_key(CONTEXT))
			.and_then(|mut kept| does(&mut kept));
		if let Err(error) = &done
			&& Saves::is_damage(error)
		{
			KeptDrafts::delete(self.directory())?;
		}
		done
	}

	/// Whether this replica tells the user's others of drafts, and hears of theirs: one that
	/// counts in the personal space, and is no AI agent's.
	pub(crate) fn tells_drafts(&self) -> Result<bool, NodeError> {
		self.is_told_drafts(self.replica.signing.id())
	}

	/// Whether the replica whose key is `key` is one of the user's that records of drafts are for
	/// and from.
	pub(crate) fn is_told_drafts(&self, key: impl Into<KeyId>) -> Result<bool, NodeError> {
		let key = key.into();
		let open = self.space(self.info.personal)?;
		Ok(self.counts_in(self.info.personal, key)?
			&& !open.stored.log().is_ai_agent(key, &open.keys)?)
	}

	/// The records of drafts that this replica keeps.
	fn records_of_drafts(&self) -> Result<Vec<KeptRecord>, NodeError> {
		if !self.has_drafts() {
			return Ok(Vec::new());
		}
		Ok(self.with_drafts(|kept| kept.records())?)
	}

	/// The records that a sync offers, by the hash of each one's encoding, with when it was
	/// issued: those whose authors count.
	pub(crate) fn drafts_to_offer(&self) -> Result<Vec<(Hash, u64)>, NodeError> {
		let mut counting: BTreeMap<KeyId, bool> = BTreeMap::new();
		let mut offered = Vec::new();
		for kept in self.records_of_drafts()? {
			let counts = match counting.get(&kept.author) {
				Some(&counts) => counts,
				None => self.is_told_drafts(kept.author)?,
			};
			counting.insert(kept.author, counts);
			if counts {
				offered.push((kept.id, kept.issued));
			}
		}
		Ok(offered)
	}

	/// The space of a record that this replica keeps, by the hash of its encoding.
	pub(crate) fn space_of_drafts(&self, id: &Hash) -> Result<Option<SpaceId>, NodeError> {
		let records = self.records_of_drafts()?;
		Ok((records.into_iter())
			.find(|kept| kept.id == *id)
			.map(|kept| kept.of.space))
	}

	/// The encoding of a record that this replica keeps, by its hash.
	pub(crate) fn record_of_drafts(&self, id: &Hash) -> Result<Option<Vec<u8>>, NodeError> {
		if !self.has_drafts() {
			return Ok(None);
		}
		Ok(self.with_drafts(|kept| kept.record(id))?)
	}

	/// Opens a record that is kept; `None` if it is not kept any more, or does not open.
	fn told(&self, kept: KeptRecord) -> Result<Option<Told>, NodeError> {
		let Some(bytes) = self.record_of_drafts(&kept.id)? else {
			return Ok(None);
		};
		let personal = self.space(self.info.personal)?;
		let opened = DraftsRecord::from_bytes(&bytes)
			.and_then(|record| Ok((record.open(&personal.keys)?, record)));
		Ok(opened.ok().map(|(drafts, record)| Told {
			kept,
			record,
			drafts,
		}))
	}

	/// Issues a record of the drafts of a replica, at `issued`, and keeps it with the parts of it
	/// that were made here.
	fn issue_drafts(
		&self,
		of: DraftsOf,
		(issued, drafts): (u64, &[Draft]),
		parts: Vec<NewPart>,
		rng: &mut impl CryptoRng,
	) -> Result<(), NodeError> {
		let personal = self.space(self.info.personal)?;
		let keys = (self.info.personal, &personal.keys);
		let signing = &self.replica.signing;
		let record = DraftsRecord::issue(keys, signing, of, (issued, drafts), rng);
		self.with_drafts(|kept| kept.keep(&record, parts))?;
		Ok(())
	}

	/// Tells the drafts of each space of this device anew where they changed, and settles those
	/// that it keeps of the user's others, before the personal space syncs. While another program
	/// works in the places for longer than [`WAITS`], they wait for the next sync.
	pub(crate) fn refresh_drafts(
		&self,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<(), NodeError> {
		if !self.tells_drafts()? {
			return Ok(());
		}
		if (self.has_saves() || self.has_drafts())
			&& let Some(_locked) = self.lock_places_within(WAITS)?
		{
			for &space in self.spaces.keys() {
				// What fails in one space keeps no other from it.
				let _ = self.tell_own_drafts(space, wall_millis, rng);
			}
		}
		let spaces: BTreeSet<SpaceId> = (self.records_of_drafts()?.iter())
			.map(|kept| kept.of.space)
			.collect();
		for space in spaces {
			let _ = self.settle_drafts(space, false, rng);
		}
		Ok(())
	}

	/// Issues the record of this device's own drafts in a space, if they are others than the
	/// last one tells. The caller holds the lock of the places.
	fn tell_own_drafts(
		&self,
		space: SpaceId,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<(), NodeError> {
		let Some(untold) = self.untold_drafts(space)? else {
			return Ok(());
		};
		let of = DraftsOf {
			space,
			replica: self.replica.signing.id(),
		};
		let (drafts, parts) = self.drafts_of(&untold.saves, untold.held, rng)?;
		let issued = wall_millis.max(untold.after);
		self.issue_drafts(of, (issued, &drafts), parts, rng)
	}

	/// Whether this device has drafts that it has yet to tell the user's others of, or told of
	/// some that it has no more; `None` while another program works in its places.
	pub(crate) fn has_drafts_to_tell(&self) -> Result<Option<bool>, NodeError> {
		if !self.tells_drafts()? {
			return Ok(Some(false));
		}
		let Some(_locked) = self.try_lock_places()? else {
			return Ok(None);
		};
		for &space in self.spaces.keys() {
			if self.untold_drafts(space)?.is_some() {
				return Ok(Some(true));
			}
		}
		Ok(Some(false))
	}

	/// The saves that are this device's drafts in a space now, if they are others than its last
	/// record tells. The caller holds the lock of the places.
	fn untold_drafts(&self, space: SpaceId) -> Result<Option<Untold>, NodeError> {
		let of = DraftsOf {
			space,
			replica: self.replica.signing.id(),
		};
		let last = (self.records_of_drafts()?.into_iter()).find(|kept| kept.of == of);
		let places = self.places_here(space)?;
		if (last.is_none() && (places.is_empty() || !self.has_saves())) || self.has_left(space)? {
			return Ok(None);
		}
		let mut saves = Vec::new();
		if self.has_saves() && !places.is_empty() {
			// A purge that came takes saves along first.
			self.learn_purges(space, &self.index()?)?;
			for (&folder, _) in places.iter().filter(|(_, kept)| !kept.mode.is_live()) {
				saves.extend(
					self.with_saves(|saves| saves.last_open(folder))?
						.into_values(),
				);
			}
		}
		if self.has_drafts() && !saves.is_empty() {
			let known = self.with_drafts(|kept| kept.known(space))?;
			saves.retain(|save| !is_reached(save, &known));
		}
		let saves = that_fit(saves);
		let after = (last.as_ref()).map_or(0, |kept| kept.issued.saturating_add(1));
		let last = last.map(|kept| self.told(kept)).transpose()?.flatten();
		let held = self.parts_held_of(last.as_ref())?;
		let told = last.as_ref().map_or_default(|told| told.drafts.as_slice());
		let sealed: BTreeSet<Hash> = held.values().map(|part| part.sealed).collect();
		let all_held =
			(told.iter().filter_map(Draft::part)).all(|part| sealed.contains(&part.sealed));
		let same = told.len() == saves.len()
			&& (told.iter().zip(&saves)).all(|(draft, save)| is_of(draft, save))
			&& all_held;
		if same && (last.is_some() || saves.is_empty()) {
			return Ok(None);
		}
		Ok(Some(Untold { saves, held, after }))
	}

	/// The parts of a record that are held here, by the contents that they hold.
	fn parts_held_of(&self, told: Option<&Told>) -> Result<BTreeMap<Hash, DraftPart>, NodeError> {
		let mut held = BTreeMap::new();
		let Some(told) = told else {
			return Ok(held);
		};
		self.with_drafts(|kept| {
			for draft in &told.drafts {
				if let DraftContent::File { content, part, .. } = &draft.content
					&& kept.holds(&part.sealed)?
				{
					held.insert(*content, part.clone());
				}
			}
			Ok(())
		})?;
		Ok(held)
	}

	/// The drafts that saves are, with the parts that had to be made for them: those `held`
	/// already stay. A save that cannot be read is left out. The caller holds the lock of the
	/// places.
	fn drafts_of(
		&self,
		saves: &[Save],
		mut held: BTreeMap<Hash, DraftPart>,
		rng: &mut impl CryptoRng,
	) -> Result<(Vec<Draft>, Vec<NewPart>), NodeError> {
		let (mut drafts, mut made) = (Vec::new(), Vec::new());
		for save in saves {
			let content = match &save.saved {
				Saved::Link { target } => DraftContent::Link(target.clone()),
				Saved::Secret { .. } => continue,
				Saved::File { content, length } => {
					let part = match held.get(content) {
						Some(part) => part.clone(),
						None => match self.seal_part((content, *length), rng) {
							Ok(Some((part, new))) => {
								made.push(new);
								held.insert(*content, part.clone());
								part
							}
							Ok(None) | Err(StoreError::Io(_)) => continue,
							Err(error) => return Err(error.into()),
						},
					};
					DraftContent::File {
						content: *content,
						length: *length,
						part,
					}
				}
			};
			let mut from = save.from.clone();
			from.sort_unstable();
			from.dedup();
			drafts.push(Draft {
				number: save.id.number(),
				at: save.kept_at,
				folder: save.folder,
				path: save.path.clone(),
				entity: save.entity,
				executable: save.executable,
				content,
				from,
			});
		}
		Ok((drafts, made))
	}

	/// Seals the content of a save as a part, or shares the file of the saves that is a sealed
	/// blob of it already; `None` if the saves do not have it as it was.
	fn seal_part(
		&self,
		(content, length): (&Hash, u64),
		rng: &mut impl CryptoRng,
	) -> Result<Option<(DraftPart, NewPart)>, StoreError> {
		let (file, reader) = self.with_saves(|saves| {
			let file = saves.sealed_file(content)?;
			let reader = match &file {
				Some(_) => None,
				None => saves.open_content(content)?,
			};
			Ok((file, reader))
		})?;
		if let Some((path, key)) = file {
			let new = self.with_drafts(|kept| kept.share(path))?;
			let (sealed, size) = (new.sealed, new.size);
			return Ok(Some((DraftPart { sealed, size, key }, new)));
		}
		let Some(reader) = reader else {
			return Ok(None);
		};
		let (sealed, key, new) = self.with_drafts(|kept| kept.seal((reader, length), rng))?;
		if sealed.content != *content {
			return Ok(None);
		}
		let part = DraftPart {
			sealed: sealed.sealed,
			size: new.size,
			key,
		};
		Ok(Some((part, new)))
	}

	/// Takes a record of drafts that one of the user's other replicas sent, and returns its space
	/// if it is kept, as the specification says which are.
	pub(crate) fn take_drafts(
		&self,
		bytes: &[u8],
		wall_millis: u64,
	) -> Result<Option<SpaceId>, NodeError> {
		let personal = self.space(self.info.personal)?;
		let Ok(record) = DraftsRecord::from_bytes(bytes) else {
			return Ok(None);
		};
		let of = record.of();
		let is_known = |replica: KeyId| -> Result<bool, NodeError> {
			let log = personal.stored.log();
			Ok(log.is_listed(replica, &personal.keys)?
				&& !log.is_ai_agent(replica, &personal.keys)?)
		};
		let taken = record.personal() == self.info.personal
			&& self.spaces.contains_key(&of.space)
			&& !self.has_left(of.space)?
			&& self.is_told_drafts(record.author())?
			&& is_known(of.replica)?
			&& record.issued() <= wall_millis.saturating_add(MAX_DRIFT_MILLIS)
			&& record.open(&personal.keys).is_ok()
			&& self.with_drafts(|kept| kept.keep(&record, Vec::new()))?;
		Ok(taken.then_some(of.space))
	}

	/// The parts of the records kept here that are not held.
	pub(crate) fn parts_lacking(&self) -> Result<BTreeSet<Hash>, NodeError> {
		if !self.has_drafts() {
			return Ok(BTreeSet::new());
		}
		Ok(self.with_drafts(|kept| kept.lacking())?)
	}

	/// Whether a record kept here names a part of this hash and size that is not held.
	pub(crate) fn lacks_part(&self, sealed: &Hash, size: u64) -> Result<bool, NodeError> {
		Ok(self.has_drafts() && self.with_drafts(|kept| kept.lacks(sealed, size))?)
	}

	/// Takes a part that another replica sent, and returns whether it is kept.
	pub(crate) fn take_part(
		&self,
		sealed: &Hash,
		size: u64,
		bytes: &mut dyn Read,
	) -> Result<bool, NodeError> {
		Ok(self.with_drafts(|kept| kept.receive(sealed, size, bytes))?)
	}

	/// The bytes of a part that is held, with its size.
	pub(crate) fn part_bytes(&self, sealed: &Hash) -> Result<Option<(u64, PartBytes)>, NodeError> {
		if !self.has_drafts() {
			return Ok(None);
		}
		Ok(self.with_drafts(|kept| kept.open_part(sealed))?)
	}

	/// Settles the drafts that are kept of a space: those that a purge reached go, and the records
	/// of replicas that do not count any more are issued again, so that they stay. It looks for
	/// purged ones once `came` says that something came, or as a purge did.
	pub(crate) fn settle_drafts(
		&self,
		space: SpaceId,
		came: bool,
		rng: &mut impl CryptoRng,
	) -> Result<(), NodeError> {
		self.settle_drafts_with(space, (came, &BTreeSet::new()), rng)
	}

	/// Deletes the drafts of a space that hold one of the `contents` which a purge made here took
	/// away, or were edited from it.
	pub(crate) fn purge_drafts(
		&self,
		space: SpaceId,
		contents: &BTreeSet<Hash>,
		rng: &mut impl CryptoRng,
	) -> Result<(), NodeError> {
		self.settle_drafts_with(space, (true, contents), rng)
	}

	fn settle_drafts_with(
		&self,
		space: SpaceId,
		(came, contents): (bool, &BTreeSet<Hash>),
		rng: &mut impl CryptoRng,
	) -> Result<(), NodeError> {
		let mut records = self.records_of_drafts()?;
		records.retain(|kept| kept.of.space == space);
		if records.is_empty() || !self.spaces.contains_key(&space) || !self.tells_drafts()? {
			return Ok(());
		}
		let purges = self.purges_of(space)?;
		let mut lost = BTreeSet::new();
		for kept in &records {
			if !self.counts_in(self.info.personal, kept.of.replica)? {
				lost.insert(kept.of.replica);
			}
		}
		// What the space holds by now of a lost device's drafts is looked for each time.
		let look = came
			|| !lost.is_empty()
			|| self.with_drafts(|kept| kept.looked(space))? != Some(purges);
		let mut authored = Vec::new();
		for kept in records {
			let counts = self.is_told_drafts(kept.author)?;
			if look || !counts {
				authored.extend(self.told(kept)?.map(|told| (told, counts)));
			}
		}
		let mut reached = Reached {
			contents,
			versions: KnownVersions::new(),
		};
		if look {
			let before = self.with_drafts(|kept| kept.known(space))?;
			reached.versions = self.known_versions(space, &before, &authored)?;
		}
		for (told, counts) in &authored {
			let lost = lost.contains(&told.kept.of.replica);
			let mut left = Vec::new();
			for draft in &told.drafts {
				let goes = reached.reaches(draft) || (lost && self.is_in_space(space, draft)?);
				if !goes {
					left.push(draft.clone());
				}
			}
			if left.len() < told.drafts.len() || !counts {
				let issued = told.record.issued().saturating_add(1);
				self.issue_drafts(told.record.of(), (issued, &left), Vec::new(), rng)?;
			}
		}
		if look {
			let known = &reached.versions;
			self.with_drafts(|kept| kept.note_known(space, (purges, known)))?;
		}
		Ok(())
	}

	/// The versions that the drafts of a space hold or were edited from, of those known `before`
	/// and those that the space has now, each with whether a purge took it since. Those that a
	/// purge took stay known, as a device may tell of one again that has yet to learn of it.
	fn known_versions(
		&self,
		space: SpaceId,
		before: &KnownVersions,
		told: &[(Told, bool)],
	) -> Result<KnownVersions, NodeError> {
		let named: BTreeSet<_> = (told.iter())
			.flat_map(|(told, _)| &told.drafts)
			.filter_map(|draft| draft.entity.map(|entity| (entity, draft)))
			.flat_map(|(entity, draft)| contents_of(draft).map(move |content| (entity, content)))
			.collect();
		let none = SecretVersions::new();
		let mut known: KnownVersions = (before.iter())
			.filter(|(version, purged)| **purged && !named.contains(*version))
			.map(|(version, _)| (*version, true))
			.collect();
		for version in named {
			// One of a file that this replica has yet to hear of is not there either.
			let is_purged = self.is_purged(space, version, &none)?;
			if !is_purged || before.contains_key(&version) {
				known.insert(version, is_purged);
			}
		}
		Ok(known)
	}

	/// Whether a space holds what a draft of a file does.
	fn is_in_space(&self, space: SpaceId, draft: &Draft) -> Result<bool, NodeError> {
		let DraftContent::File { content, .. } = &draft.content else {
			return Ok(false);
		};
		if let Some(entity) = draft.entity {
			let none = SecretVersions::new();
			return Ok(!self.is_purged(space, (entity, *content), &none)?);
		}
		let open = self.space(space)?;
		Ok(!(open.stored.log().ordinary_blob_keys(content, &open.keys)?).is_empty())
	}

	/// Reads what is held of what the drafts hold, and lets go of what is damaged, which comes
	/// again. Returns how many contents were read, and how many of them went.
	pub(super) fn check_drafts(&self) -> Result<(usize, usize), NodeError> {
		if !self.has_drafts() {
			return Ok((0, 0));
		}
		Ok(self.with_drafts(KeptDrafts::check)?)
	}

	/// Deletes the drafts of a space that are kept, as this device drops the space.
	pub(crate) fn forget_drafts(&self, space: SpaceId) -> Result<(), NodeError> {
		if self.has_drafts() {
			self.with_drafts(|kept| kept.forget_space(space))?;
		}
		Ok(())
	}

	/// What the user's other devices hold in their places of a folder that no commit recorded, as
	/// far as each told this one: of each path the last save, the newest first. A device that
	/// broke told it before; one that works tells it as it syncs, until it is committed there.
	///
	/// # Errors
	///
	/// Returns [`NodeError::AiAgentMayNot`] if the library acts as an AI client, and an error if
	/// the folder is unknown, or the drafts cannot be read.
	pub fn saves_on_other_devices(
		&self,
		space: SpaceId,
		folder: nibkeep_base::EntityId,
	) -> Result<Vec<Save>, NodeError> {
		self.check_reads_saves()?;
		let own = self.replica.signing.id();
		let state = self.space(space)?.stored.log().state();
		let folder = state.canonical(folder)?;
		let mut saves = Vec::new();
		for kept in self.records_of_drafts()? {
			if kept.of.space != space || kept.of.replica == own {
				continue;
			}
			let of = kept.of;
			let drafts = self.told(kept)?.map_or_default(|told| told.drafts);
			for draft in drafts {
				if is_safe_path(&draft.path) && state.canonical(draft.folder)? == folder {
					let folder = Save {
						folder,
						..as_save(of, &draft)
					};
					saves.push(folder);
				}
			}
		}
		saves.sort_by_key(|save| (std::cmp::Reverse(save.kept_at), save.device, save.id));
		Ok(saves)
	}

	/// The devices that told this one of drafts of a space that this library has open, by the
	/// keys of their replicas, but itself.
	///
	/// # Errors
	///
	/// Returns [`NodeError::AiAgentMayNot`] if the library acts as an AI client, and an error if
	/// the drafts cannot be read.
	pub fn devices_with_saves(&self) -> Result<BTreeSet<KeyId>, NodeError> {
		self.check_reads_saves()?;
		let own = self.replica.signing.id();
		Ok((self.records_of_drafts()?.into_iter())
			.filter(|kept| self.spaces.contains_key(&kept.of.space))
			.map(|kept| kept.of.replica)
			.filter(|replica| *replica != own)
			.collect())
	}

	/// One of the saves that another of the user's devices told of, by the key of its replica.
	///
	/// # Errors
	///
	/// Returns [`NodeError::NoSaveOf`] if it told of none such, or tells of it no more, or it is
	/// of a space that this library does not have open, [`NodeError::AiAgentMayNot`] if the
	/// library acts as an AI client, and an error if the drafts cannot be read.
	pub fn save_of(&self, device: KeyId, id: SaveId) -> Result<Save, NodeError> {
		self.check_reads_saves()?;
		for kept in self.records_of_drafts()? {
			if kept.of.replica != device || !self.spaces.contains_key(&kept.of.space) {
				continue;
			}
			let of = kept.of;
			let drafts = self.told(kept)?.map_or_default(|told| told.drafts);
			let found = (drafts.iter())
				.find(|draft| draft.number == id.number() && is_safe_path(&draft.path));
			if let Some(draft) = found {
				let state = self.space(of.space)?.stored.log().state();
				return Ok(Save {
					folder: state.canonical(draft.folder)?,
					..as_save(of, draft)
				});
			}
		}
		Err(NodeError::NoSaveOf(id))
	}

	/// Deletes saves that other devices told of, here and, as they sync, on the user's others. A
	/// device that still has such a save tells of it again.
	///
	/// # Errors
	///
	/// Returns [`NodeError::NoSaveOf`] if one of them is not kept, and deletes none then,
	/// [`NodeError::AiAgentMayNot`] if this replica is an AI agent's, and an error if the drafts
	/// cannot be read or written.
	pub fn delete_saves_of_others(
		&self,
		saves: &[(KeyId, SaveId)],
		rng: &mut impl CryptoRng,
	) -> Result<(), NodeError> {
		self.check_not_ai_agent("delete the saves of other devices")?;
		let mut going: BTreeMap<DraftsOf, BTreeSet<u64>> = BTreeMap::new();
		for &(device, id) in saves {
			let save = self.save_of(device, id)?;
			let of = DraftsOf {
				space: save.space,
				replica: device,
			};
			going.entry(of).or_default().insert(id.number());
		}
		for kept in self.records_of_drafts()? {
			let Some(numbers) = going.get(&kept.of) else {
				continue;
			};
			if let Some(told) = self.told(kept)? {
				let mut left = told.drafts;
				left.retain(|draft| !numbers.contains(&draft.number));
				let issued = told.record.issued().saturating_add(1);
				self.issue_drafts(told.record.of(), (issued, &left), Vec::new(), rng)?;
			}
		}
		Ok(())
	}

	/// A reader of what a save of a file holds that another device told of; `None` if its part has
	/// not come, or it is told of no more.
	pub(super) fn open_draft(
		&self,
		save: &Save,
	) -> Result<Option<BlobReader<PartBytes>>, NodeError> {
		let (Some(replica), Saved::File { content, .. }) = (save.device, &save.saved) else {
			return Ok(None);
		};
		let of = DraftsOf {
			space: save.space,
			replica,
		};
		let kept = (self.records_of_drafts()?.into_iter()).find(|kept| kept.of == of);
		let told = kept.map(|kept| self.told(kept)).transpose()?.flatten();
		let part = (told.iter().flat_map(|told| &told.drafts)).find_map(|draft| {
			let of_content = matches!(&draft.content, DraftContent::File { content: held, .. } if held == content);
			draft.part().filter(|_| of_content)
		});
		let Some(part) = part else {
			return Ok(None);
		};
		let Some((_, bytes)) = self.part_bytes(&part.sealed)? else {
			return Ok(None);
		};
		let reader = BlobReader::new(&part.key, *content, bytes).map_err(StoreError::Io)?;
		Ok(Some(reader))
	}
}

#[cfg(test)]
mod tests {
	use nibkeep_base::EntityId;
	use nibkeep_crypto::{Key, SigningKey};
	use nibkeep_log::SpaceKeys;
	use nibkeep_testkit::TestRng;

	use super::*;

	fn draft(number: u64, length: u64, rng: &mut TestRng) -> Draft {
		let mut from = vec![Hash::of(b"one version"), Hash::of(b"another")];
		from.sort_unstable();
		Draft {
			number,
			at: u64::MAX,
			folder: EntityId::random(rng),
			path: format!("notes/{number}.md"),
			entity: Some(EntityId::random(rng)),
			executable: true,
			content: DraftContent::File {
				content: Hash::of(&number.to_be_bytes()),
				length,
				part: DraftPart {
					sealed: Hash::of(&(!number).to_be_bytes()),
					size: 1_000,
					key: Key::generate(rng),
				},
			},
			from,
		}
	}

	#[test]
	fn a_draft_takes_no_more_of_a_record_than_is_counted_for_it() {
		let mut rng = TestRng::new("what drafts take");
		let signing = SigningKey::generate(&mut rng);
		let of = DraftsOf {
			space: SpaceId::random(&mut rng),
			replica: signing.id(),
		};
		let personal = SpaceId::random(&mut rng);
		let keys = SpaceKeys::new(u64::MAX, Key::generate(&mut rng));
		// Numbers and lengths of nine bytes, the most that they take.
		let mut drafts: Vec<Draft> = (0..200)
			.map(|number| draft(u64::MAX - number, u64::MAX, &mut rng))
			.collect();
		for (count, draft) in drafts.iter_mut().enumerate() {
			match count % 3 {
				0 => {}
				1 => {
					draft.from.clear();
					draft.path = "a".repeat(300);
				}
				_ => {
					draft.content = DraftContent::Link("releases/".repeat(40));
					draft.entity = None;
				}
			}
		}
		let mut length = |drafts: &[Draft]| {
			DraftsRecord::issue((personal, &keys), &signing, of, (0, drafts), &mut rng)
				.to_bytes()
				.len()
		};
		let empty = length(&[]);
		for drafts in [&drafts[..], &drafts[..1], &drafts[1..2], &drafts[2..3]] {
			let counted: usize = (drafts.iter())
				.map(|draft| takes_at_most(&as_save(of, draft)))
				.sum();
			let taken = length(drafts) - empty;
			assert!(taken <= counted, "{taken} {counted}");
		}
	}

	#[test]
	fn edits_go_before_new_files_and_small_before_large() {
		let mut rng = TestRng::new("which drafts fit");
		let of = DraftsOf {
			space: SpaceId::random(&mut rng),
			replica: SigningKey::generate(&mut rng).id(),
		};
		let half = MAX_PARTS_SIZE / 2;
		let new = Draft {
			entity: None,
			from: Vec::new(),
			..draft(1, 10, &mut rng)
		};
		let saves = [
			new.clone(),
			draft(2, half, &mut rng),
			draft(3, half - 1, &mut rng),
			draft(4, 10, &mut rng),
		];
		let fit = |drafts: &[Draft]| -> Vec<u64> {
			that_fit(drafts.iter().map(|draft| as_save(of, draft)).collect())
				.iter()
				.map(|save| save.id.number())
				.collect()
		};
		assert_eq!(fit(&saves), [1, 3, 4]);
		let film = draft(5, MAX_PARTS_SIZE - SPARE_IN_PARTS, &mut rng);
		assert_eq!(fit(&[new, film]), [5]);
	}
}
