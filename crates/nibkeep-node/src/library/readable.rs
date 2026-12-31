//! Giving the versions of files that stay another source before a purge takes the one they are
//! read from ([files: purges]): the old versions of a file go into a pack of it, and what is
//! current, or a version alone, is sealed whole. The replica that purges does so before it
//! purges, and each other one, for what did not come from there, before it takes the purge in.
//!
//! [files: purges]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/files.md#7-purging-versions

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io;
use std::path::PathBuf;

use nibkeep_base::{EntityId, Hash, Hasher, SpaceId, StatementId};
use nibkeep_crypto::rand_core::CryptoRng;
use nibkeep_store::Going;

use super::Library;
use crate::{MemberRole, NodeError};

/// What a replica does with a version that nothing would give any more, and that it cannot read
/// either.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Unreadable {
	/// It refuses the purge, which is its own to make.
	Refuse,
	/// It leaves the version out: another replica, which reads it, gives it a source.
	LeaveOut,
}

/// The contents of versions that a purge would take the source of, which this replica is to give
/// another.
#[derive(Default)]
struct Needing {
	/// Those that it reads from its store.
	stored: BTreeSet<Hash>,
	/// Those that only a copy elsewhere on this device gives, each with where that is.
	in_place: BTreeMap<Hash, PathBuf>,
	/// Those that nothing gives here, nor would anywhere after the purge, as far as it knows.
	unreadable: BTreeSet<Hash>,
}

impl Library {
	/// The contents of versions of a space that a purge would take the source of, which this
	/// replica is to give another: those that nothing else would give, and those that only
	/// something would give which it does not hold, unless it keeps no old versions and that is
	/// what they are. A sealed copy that is the only source left is opened first, as its key's
	/// word alone does not tell what it holds.
	///
	/// # Errors
	///
	/// Returns an error if the space cannot be read.
	fn needing_sources(
		&mut self,
		space: SpaceId,
		going: &Going,
		now: u64,
	) -> Result<Needing, NodeError> {
		let open = self.space(space)?;
		let mut left = open.stored.left_by(going, &open.keys)?;
		let mut needing = Needing::default();
		if left.is_empty() {
			return Ok(needing);
		}
		if !left.by_key.is_empty() {
			let mut opened = BTreeSet::new();
			for content in &left.by_key {
				if self.opens(space, content, now)? {
					opened.insert(*content);
				}
			}
			// A wrong key is dropped by now, and a damaged copy moved aside.
			let open = self.space(space)?;
			left = open.stored.left_by(going, &open.keys)?;
			let unread = left.by_key.difference(&opened);
			left.without.extend(unread);
		}
		let open = self.space(space)?;
		if !self.keeps_every_version(space)? {
			let old = open.stored.old_versions(&left.to_come, going)?;
			for content in old.values().flat_map(BTreeMap::values) {
				left.to_come.remove(content);
			}
		}
		let mut unread = BTreeSet::new();
		for content in left.without.union(&left.to_come) {
			if open.holds_ordinary(content)? {
				needing.stored.insert(*content);
			} else {
				unread.insert(*content);
			}
		}
		needing.in_place = self.unchanged_in_place(space, &unread)?;
		needing.unreadable = (unread.into_iter())
			.filter(|content| {
				left.without.contains(content) && !needing.in_place.contains_key(content)
			})
			.collect();
		Ok(needing)
	}

	/// Whether a sealed copy that the replica holds with a content's own key holds it, as
	/// reading each shows.
	fn opens(&mut self, space: SpaceId, content: &Hash, now: u64) -> Result<bool, NodeError> {
		let copies = self.space(space)?.stored.held_copies(content, false)?;
		let copies: Vec<Hash> = copies.into_iter().map(|(sealed, _)| sealed).collect();
		let mut opens = false;
		for sealed in &copies {
			opens |= self.blob_opens(space, (sealed, content, false), now)?;
		}
		self.forget_read(&copies);
		Ok(opens)
	}

	/// Whether a purge would take something that this replica reads a version of a file from
	/// which it is to give another source ([`Library::give_sources`]).
	///
	/// # Errors
	///
	/// Returns an error if the space cannot be read.
	pub(crate) fn has_to_give(
		&mut self,
		space: SpaceId,
		going: &Going,
		now: u64,
	) -> Result<bool, NodeError> {
		let needing = self.needing_sources(space, going, now)?;
		Ok(!needing.stored.is_empty() || !needing.in_place.is_empty())
	}

	/// Gives each version of a file that stays another source, where a purge takes the one it is
	/// read from: before the purge, so that no version is lost, whatever stops this device.
	///
	/// # Errors
	///
	/// Returns [`NodeError::NotHere`], before anything is sealed, if this replica can read one of
	/// them no more and is to refuse the purge for that, and an error if a source cannot be
	/// saved.
	pub(crate) fn give_sources(
		&mut self,
		space: SpaceId,
		(going, unreadable): (&Going, Unreadable),
		now: u64,
		rng: &mut impl CryptoRng,
	) -> Result<(), NodeError> {
		let mut needing = self.needing_sources(space, going, now)?;
		let mut unread = BTreeSet::new();
		for content in &needing.stored {
			if !self.reads_whole(space, content)? {
				unread.insert(*content);
			}
		}
		if !unread.is_empty() {
			let in_place = self.unchanged_in_place(space, &unread)?;
			for content in unread {
				needing.stored.remove(&content);
				if !in_place.contains_key(&content) {
					needing.unreadable.insert(content);
				}
			}
			needing.in_place.extend(in_place);
		}
		if unreadable == Unreadable::Refuse
			&& let Some(content) = needing.unreadable.first()
		{
			return Err(NodeError::NotHere(content.to_string()));
		}
		for (content, original) in needing.in_place {
			// One that changed since is sealed as what it is now, which gives nothing.
			let sealed = match File::open(&original) {
				Ok(original) => Some(self.import_blob(space, original, now, rng)?),
				Err(_) => None,
			};
			if sealed != Some(content) && unreadable == Unreadable::Refuse {
				return Err(NodeError::NotHere(content.to_string()));
			}
		}
		let mut rest = needing.stored;
		if rest.is_empty() {
			return Ok(());
		}
		if self.may_pack(space)? && self.pack_left(space, (going, &rest), now, rng)? {
			let still = self.needing_sources(space, going, now)?.stored;
			rest.retain(|content| still.contains(content));
		}
		for content in rest {
			let reader = self.space(space)?.open_ordinary(&content)?;
			self.import_blob(space, reader, now, rng)?;
		}
		Ok(())
	}

	/// Gives the versions that the purges which are set aside would take the source of another
	/// one, before a change that governs the space, which waits for nothing, may have those
	/// purges count. What this cannot do keeps no such change back, as a revocation is one. It
	/// writes nothing where it can neither hold nor make a key that nobody who was ended holds
	/// ([`Library::settle_writing_key`]), nor before the change that gives the space such a key,
	/// which has no purge count.
	pub(crate) fn ready_for_set_aside_purges(
		&mut self,
		space: SpaceId,
		now: u64,
		rng: &mut impl CryptoRng,
	) {
		let _ = self.try_ready_for_set_aside_purges(space, now, rng);
	}

	/// As [`Library::ready_for_set_aside_purges`] does.
	fn try_ready_for_set_aside_purges(
		&mut self,
		space: SpaceId,
		now: u64,
		rng: &mut impl CryptoRng,
	) -> Result<(), NodeError> {
		let open = self.space(space)?;
		let purges = open.stored.log().purges_set_aside()?;
		if purges.is_empty() || !self.settle_writing_key(space, now, rng)? {
			return Ok(());
		}
		let open = self.space(space)?;
		let going = open.stored.going_by(&purges, &open.keys)?;
		self.take_in_packs(space, (u64::MAX, &|| false))?;
		self.give_sources(space, (&going, Unreadable::LeaveOut), now, rng)
	}

	/// Whether a content reads whole from the store.
	fn reads_whole(&self, space: SpaceId, content: &Hash) -> Result<bool, NodeError> {
		let open = self.space(space)?;
		let reads = |mut reader| io::copy(&mut reader, &mut io::sink()).is_ok();
		Ok(open.holds_ordinary(content)? && open.open_ordinary(content).is_ok_and(reads))
	}

	/// Whether a pack that this replica states would count in a space.
	pub(super) fn may_pack(&self, space: SpaceId) -> Result<bool, NodeError> {
		Ok(!self.is_ai_agent()?
			&& self.check_not_revoked(space).is_ok()
			&& matches!(
				self.own_role(space)?,
				MemberRole::Editor | MemberRole::Admin
			))
	}

	/// Puts those of `contents` that only old versions of files have into packs, one or more for
	/// each file with two at least, and reads the packs back. Returns whether it made one.
	fn pack_left(
		&mut self,
		space: SpaceId,
		(going, contents): (&Going, &BTreeSet<Hash>),
		now: u64,
		rng: &mut impl CryptoRng,
	) -> Result<bool, NodeError> {
		let old = self.space(space)?.stored.old_versions(contents, going)?;
		let mut made = false;
		for (file, versions) in old {
			made |= self.pack_versions_of(space, (file, versions, going), now, rng)?;
		}
		if made {
			self.take_in_packs(space, (u64::MAX, &|| false))?;
		}
		Ok(made)
	}

	fn pack_versions_of(
		&mut self,
		space: SpaceId,
		(file, versions, going): (EntityId, BTreeMap<StatementId, Hash>, &Going),
		now: u64,
		rng: &mut impl CryptoRng,
	) -> Result<bool, NodeError> {
		let mut rest: BTreeSet<StatementId> = versions.keys().copied().collect();
		let mut made = false;
		// Too many for one pack go into another.
		while rest.len() > 1 {
			let packed = self.sealing(space, (now, rng), |library, rng| {
				let signing = &library.replica.signing;
				let open = (library.spaces.get_mut(&space)).ok_or(NodeError::NoSpace(space))?;
				let by = (signing, &open.keys);
				Ok((open.stored).pack_these(by, (file, &rest, going), now, rng)?)
			})?;
			let before = rest.len();
			rest.retain(|version| !(versions.get(version)).is_some_and(|it| packed.contains(it)));
			if rest.len() == before {
				break;
			}
			made = true;
		}
		Ok(made)
	}

	/// Where copies of these contents are on this device outside its store, as they are now: the
	/// originals of files kept in place, and copies in folders, whose hashes tell that they did
	/// not change.
	fn unchanged_in_place(
		&self,
		space: SpaceId,
		contents: &BTreeSet<Hash>,
	) -> Result<BTreeMap<Hash, PathBuf>, NodeError> {
		let mut found = BTreeMap::new();
		if contents.is_empty() {
			return Ok(found);
		}
		let open = self.space(space)?;
		let mut places: BTreeSet<PathBuf> = BTreeSet::new();
		for content in contents {
			places.extend(self.places_found(&open.stored, space, content));
		}
		for (copy, edited) in self.place_copies_holding(space, contents, false)? {
			if !edited {
				places.insert(copy);
			}
		}
		for place in places {
			let hash = || -> io::Result<Hash> {
				let mut hasher = Hasher::new();
				io::copy(&mut File::open(&place)?, &mut hasher)?;
				Ok(hasher.finalize())
			};
			if let Ok(content) = hash()
				&& contents.contains(&content)
			{
				found.entry(content).or_insert(place);
			}
		}
		Ok(found)
	}
}
