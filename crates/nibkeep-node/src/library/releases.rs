//! What mailboxes may let go of, as packs of files' versions replaced it ([Sync, section
//! 8](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/sync.md#8-mailboxes)): which packs
//! this replica offers a mailbox for that, what these replaced there, and whether an order
//! names only what nothing needs.

use std::collections::{BTreeMap, BTreeSet};

use nibkeep_base::{ChangeId, EntityId, Hash, SpaceId, StatementId};
use nibkeep_store::PackReadBack;
use nibkeep_sync::mailbox::Order;

use super::planner::SMALL_PACK;
use crate::role::PackThere;
use crate::{Library, NodeError};

/// How long after a purge was made its order waits at most for the mailbox to hold the packs
/// that were made for it.
const WAITS_FOR_PACKS: u64 = 7 * 86_400_000;

/// What the packs that a mailbox holds of a space replaced there.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Replaced {
	/// The changes whose recipes nothing needs there.
	pub(crate) recipes: BTreeSet<ChangeId>,
	/// The sealed hashes of the blobs that nothing needs there, packs among them.
	pub(crate) blobs: BTreeSet<Hash>,
	/// The packs of the files looked at, as they are to be recorded once all this is ordered.
	pub(crate) looked: BTreeMap<StatementId, PackThere>,
}

impl Library {
	/// The packs of a space that this replica holds and read back, and that a mailbox that
	/// keeps files of up to `kept` bytes keeps, whatever their length: those of versions that
	/// are at most that long.
	pub(crate) fn packs_of_short_versions(
		&self,
		space: SpaceId,
		kept: u64,
	) -> Result<BTreeSet<Hash>, NodeError> {
		let stored = &self.space(space)?.stored;
		let mut short = BTreeSet::new();
		if kept == 0 {
			return Ok(short);
		}
		for pack in stored.packs_read_back()? {
			if pack.is_held
				&& stored
					.open_sealed_blob(&pack.sealed)?
					.is_some_and(|(size, _)| size > kept)
				&& stored.is_of_short_versions(pack.statement, kept)?
			{
				short.insert(pack.sealed);
			}
		}
		Ok(short)
	}

	/// The packs of a space that this replica offers a mailbox that keeps files of up to `kept`
	/// bytes, to release there what they replaced: those that it holds, read back, and does not
	/// know to be `there`, and that the mailbox is to keep, as the packs `short` whatever their
	/// size.
	pub(crate) fn packs_to_offer(
		&self,
		space: SpaceId,
		(kept, short): (u64, &BTreeSet<Hash>),
		there: &BTreeMap<StatementId, PackThere>,
	) -> Result<BTreeMap<StatementId, Hash>, NodeError> {
		let stored = &self.space(space)?.stored;
		let mut offered = BTreeMap::new();
		for pack in stored.packs_read_back()? {
			if !pack.is_held
				|| (there.get(&pack.statement)).is_some_and(|there| there.sealed == pack.sealed)
			{
				continue;
			}
			let size = stored.open_sealed_blob(&pack.sealed)?.map(|(size, _)| size);
			if short.contains(&pack.sealed) || size.is_some_and(|size| size <= kept) {
				offered.insert(pack.statement, pack.sealed);
			}
		}
		Ok(offered)
	}

	/// What the packs of a space that a mailbox holds, `there`, replaced there: of the files that
	/// got versions since the replica looked last, or a pack. With them the recipes that this
	/// replica let go of as they named what a purge took.
	pub(crate) fn replaced_in_mailbox(
		&self,
		space: SpaceId,
		there: &BTreeMap<StatementId, PackThere>,
	) -> Result<Replaced, NodeError> {
		let open = self.space(space)?;
		let mut replaced = Replaced {
			recipes: open.stored.recipes_of_no_use()?.into_iter().collect(),
			..Replaced::default()
		};
		if there.is_empty() {
			return Ok(replaced);
		}
		let mut files: BTreeMap<EntityId, Vec<PackReadBack>> = BTreeMap::new();
		for pack in open.stored.packs_read_back()? {
			if there.contains_key(&pack.statement) {
				files.entry(pack.file).or_default().push(pack);
			}
		}
		let sealed: BTreeSet<Hash> = there.values().map(|pack| pack.sealed).collect();
		let is_there = |pack: &Hash| sealed.contains(pack);
		let packs = open.stored.packs_in_mailbox(&is_there, &open.keys);
		for (file, of_file) in files {
			let is_looked_at = |pack: &PackReadBack| {
				(there.get(&pack.statement)).is_some_and(|there| there.versions == pack.versions)
			};
			if of_file.iter().all(is_looked_at) {
				continue;
			}
			let of_no_use = packs.spare_in(file)?;
			replaced.recipes.extend(of_no_use.recipes);
			replaced.blobs.extend(of_no_use.blobs.into_keys());
			(replaced.looked).extend(of_file.iter().map(|pack| {
				let (sealed, versions) = (pack.sealed, pack.versions);
				(pack.statement, PackThere { sealed, versions })
			}));
		}
		// One that goes is there no more.
		let blobs = &replaced.blobs;
		(replaced.looked).retain(|_, pack| !blobs.contains(&pack.sealed));
		Ok(replaced)
	}

	/// Whether this replica agrees that a mailbox which keeps files of up to `kept` bytes carries
	/// out an order that releases recipes or files of a space: not so if something that it names
	/// is still needed. It says nothing against what it cannot tell: of a pack that it holds and
	/// did not read back yet, or that is longer than those it keeps; or of any that it lacks,
	/// where `lacks_some` says that some did not come, as on a full disk.
	pub(crate) fn agrees_to_release(
		&self,
		space: SpaceId,
		order: &Order,
		(kept, lacks_some): (u64, bool),
	) -> Result<bool, NodeError> {
		let open = self.space(space)?;
		let all = self.keeps_every_version(space)?;
		let may_lack = |length: Option<u64>| {
			lacks_some || !(all || length.is_some_and(|length| length <= SMALL_PACK))
		};
		let packs = open.stored.packs_supposing(&may_lack, &open.keys);
		match order {
			Order::ReleaseRecipes { changes, .. } => {
				for change in changes {
					if !packs.lets_recipe_go(*change)? {
						return Ok(false);
					}
				}
			}
			Order::Release { blobs, .. } => {
				let short = self.packs_of_short_versions(space, kept)?;
				for sealed in blobs {
					// The mailbox was never to keep it for good.
					let is_long = !short.contains(sealed)
						&& (open.stored.open_sealed_blob(sealed)?)
							.is_some_and(|(size, _)| size > kept);
					if !is_long && !packs.lets_blob_go(sealed)? {
						return Ok(false);
					}
				}
			}
			_ => {}
		}
		Ok(true)
	}

	/// The packs that the order of a purge waits for until the mailbox holds them, as the order
	/// hides at once what the versions that stay were read from: those that were made for it,
	/// each by its sealed copies. None once 7 days went by since the purge was made.
	pub(crate) fn order_waits_for(
		&self,
		space: SpaceId,
		purge: ChangeId,
		now: u64,
	) -> Result<Vec<BTreeSet<Hash>>, NodeError> {
		let open = self.space(space)?;
		let log = open.stored.log();
		let Some(change) = log.change(purge).map_err(NodeError::from)? else {
			return Ok(Vec::new());
		};
		if change.timestamp().millis().saturating_add(WAITS_FOR_PACKS) <= now {
			return Ok(Vec::new());
		}
		let mut waits = Vec::new();
		for pack in open.stored.packs_before(purge, &open.keys)? {
			let keys = log.blob_keys(&pack, &open.keys)?;
			let copies: BTreeSet<Hash> = keys.into_iter().map(|(sealed, _)| sealed).collect();
			if !copies.is_empty() {
				waits.push(copies);
			}
		}
		Ok(waits)
	}

	/// How far the log of a space came: more once it accepted another change.
	pub(crate) fn log_progress(&self, space: SpaceId) -> Result<u64, NodeError> {
		Ok(self.space(space)?.stored.progress()?)
	}
}
