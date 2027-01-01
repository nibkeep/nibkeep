//! Packs of files' versions ([technical design: packing]): reading back those that come, letting
//! go of the recipes that they make spare, and making one for a file once enough of it is stored
//! twice. The blobs that packs make spare go with a pass of removals.
//!
//! [technical design: packing]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#153-packing

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use nibkeep_base::{EntityId, Hash, SpaceId};
use nibkeep_crypto::rand_core::CryptoRng;
use nibkeep_store::{Counts, Loose, Made, Packed};

use super::Library;
use super::entities::display_name;
use super::opening::remember_wrong;
use super::planner::SMALL_PACK;
use crate::role::{PackingLook, Records};
use crate::{MemberRole, NodeError};

/// A file has a pack due once its old versions take this many times as much, sealed whole, as
/// what its newest is read from. Sooner costs more, as each pack holds the whole file once.
const TIMES: u64 = 16;

/// As [`TIMES`], for a file whose old versions are longer than [`LARGE`] on average.
const TIMES_LARGE: u64 = 4;

/// The length from which a file is large: 10 MB.
const LARGE: u64 = 10_000_000;

/// The least that a file's old versions take, sealed whole, for a pack to be due: 64 KiB.
const LEAST: u64 = 64 << 10;

/// After how many more versions at most a file with few is looked at again.
const LOOK_AFTER: usize = 16;

/// The least that they take for a pack that a person asks for: 4 KiB, as the pack's record on
/// each device takes a part of what a smaller one would save.
const LEAST_ASKED: u64 = 4 << 10;

/// How many times shorter than what it replaces a pack is to be.
const SHRINKS_BY: u64 = 2;

/// How long a replica leaves a pack to each of the others whose turn is before its own: a day.
const TURN: u64 = 86_400_000;

/// How long a run makes packs, before it leaves the rest for the next: a minute.
const RUN_FOR: Duration = Duration::from_secs(60);

/// How soon a run is to follow one that left packs for later: 5 minutes.
const AGAIN: Duration = Duration::from_secs(300);

/// How soon a run is to follow one that left packs to other replicas: an hour.
const AGAIN_FOR_OTHERS: Duration = Duration::from_secs(3600);

/// What a run of the work on packs did ([`Library::tend_packs`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PacksTended {
	/// The packs that it made, with the files that they are of.
	pub made: Vec<PackMade>,
	/// How many recipes it let go, as this replica reads their versions from packs.
	pub recipes: usize,
	/// How soon it is to run again though nothing new comes, as it left something for later.
	pub again: Option<Duration>,
	/// Why parts of it failed, which the next run tries again.
	pub failed: Vec<String>,
}

/// A pack that was made of a file's old versions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackMade {
	/// The space.
	pub space: SpaceId,
	/// The file.
	pub file: EntityId,
	/// The file's name, if it has one.
	pub name: Option<String>,
	/// How many versions it holds.
	pub versions: usize,
	/// How many bytes what they were read from takes, sealed: whole versions, new texts and
	/// recipes.
	pub replaces: u64,
	/// How many bytes the pack takes, sealed.
	pub sealed: u64,
	/// How long it is before that, by which devices choose whether they keep it.
	pub length: u64,
}

/// How many more versions a file has at least once a pack of it is due, by how much is stored
/// twice: 0 if one is now. Each version is sealed whole once at most, in about as much room as
/// what the newest is read from.
fn due_after(loose: &Loose) -> usize {
	let mean = loose.length / (loose.blobs.max(1) as u64);
	let times = if mean > LARGE { TIMES_LARGE } else { TIMES };
	let due = loose.newest.saturating_mul(times).max(LEAST);
	let missing = due.saturating_sub(loose.sealed);
	usize::try_from(missing.div_ceil(loose.newest.max(1))).unwrap_or(usize::MAX)
}

impl Library {
	/// Takes in the packs of a space that came or went, but for those that take more than `most`
	/// bytes sealed, until `stop` says to stop: finds what comes back from each.
	pub(crate) fn take_in_packs(
		&mut self,
		space: SpaceId,
		(most, stop): (u64, &dyn Fn() -> bool),
	) -> Result<(), NodeError> {
		if self.is_dropping(space) {
			return Ok(());
		}
		let all = self.keeps_every_version(space)?;
		let keeps = |length: Option<u64>| all || length.is_some_and(|length| length <= SMALL_PACK);
		let own = self.replica.signing.verifying_key().id();
		let open = (self.spaces.get_mut(&space)).ok_or(NodeError::NoSpace(space))?;
		let (_, dropped) = (open.stored).take_in_packs((own, &open.keys), &keeps, (most, stop))?;
		remember_wrong(&self.directory, &dropped);
		Ok(())
	}

	/// Does the work on packs that is due, in every space, until `stop` says to stop: reads back
	/// the packs that came, lets go of the recipes that they make spare, and makes packs for the
	/// files whose old versions store enough twice, on a replica that keeps every version. It
	/// makes none without `making`, as on a phone, and reads no more than `making` says for one,
	/// as on a battery. A replica leaves each file to the others that can pack it whose turn is
	/// before its own for a day each, as `records` remember, so that two seldom make the same.
	///
	/// # Errors
	///
	/// Returns an error if the library cannot be read, or the records. A part that fails is in
	/// the result.
	pub fn tend_packs(
		&mut self,
		records: &Records,
		making: Option<u64>,
		(now, stop): (&dyn Fn() -> u64, &dyn Fn() -> bool),
		rng: &mut impl CryptoRng,
	) -> Result<PacksTended, NodeError> {
		let making = making.filter(|_| self.check_not_ai_agent("pack").is_ok());
		let mut tended = PacksTended::default();
		let until = Instant::now() + RUN_FOR;
		let spaces: Vec<SpaceId> = self.spaces.keys().copied().collect();
		for space in spaces {
			if stop() {
				break;
			}
			if let Err(error) = self.tend_packs_in(
				(space, records),
				(making, until),
				(now, stop),
				(&mut tended, rng),
			) {
				tended.failed.push(error.to_string());
			}
		}
		Ok(tended)
	}

	fn tend_packs_in(
		&mut self,
		(space, records): (SpaceId, &Records),
		(making, until): (Option<u64>, Instant),
		(now, stop): (&dyn Fn() -> u64, &dyn Fn() -> bool),
		(tended, rng): (&mut PacksTended, &mut impl CryptoRng),
	) -> Result<(), NodeError> {
		self.take_in_packs(space, (u64::MAX, stop))?;
		if let Some(most) = making
			&& self.keeps_every_version(space)?
			&& self.may_pack(space)?
		{
			let before = tended.made.len();
			let due = self.due_packs(space, (records, now()), (most, tended))?;
			for (loose, counts) in due {
				if stop() {
					break;
				}
				if Instant::now() >= until {
					tended.wait(AGAIN);
					break;
				}
				// Once it has twice as many, unless a pack is made now.
				let until = counts.versions + loose.versions.max(1);
				let look = PackingLook { counts, until };
				records.note_packing_begun(loose.file, look)?;
				match self.pack((space, loose.file), (now(), stop), rng) {
					Ok(Packed::Made(made)) => {
						records.forget_packing(loose.file)?;
						tended.made.push(self.pack_made((space, loose.file), made)?);
					}
					Ok(Packed::Not) if stop() => {
						records.forget_packing_begun(loose.file)?;
						break;
					}
					Ok(Packed::TooLittle | Packed::Not) => {
						records.note_packing_look(loose.file, look)?;
					}
					Err(error) => {
						records.forget_packing_begun(loose.file)?;
						return Err(error);
					}
				}
			}
			if tended.made.len() > before {
				self.take_in_packs(space, (u64::MAX, stop))?;
			}
			self.purge_stale_packs((space, records), (now, stop), (tended, rng))?;
		}
		tended.recipes += self.drop_spare_recipes(space)?;
		Ok(())
	}

	/// Purges the packs of a space that hold what a purge took, as whoever made them did not know
	/// of it, and makes ones of the versions left; in the turn of this replica, as with packing,
	/// and only where it may purge what others made.
	fn purge_stale_packs(
		&mut self,
		(space, records): (SpaceId, &Records),
		(now, stop): (&dyn Fn() -> u64, &dyn Fn() -> bool),
		(tended, rng): (&mut PacksTended, &mut impl CryptoRng),
	) -> Result<(), NodeError> {
		if self.own_role(space)? != MemberRole::Admin {
			return Ok(());
		}
		let stale = self.space(space)?.stored.stale_packs()?;
		if stale.is_empty() {
			return Ok(());
		}
		let others = self.able_to_pack(space, now())?;
		for pack in stale {
			if stop() {
				break;
			}
			let before = self.turns_before((pack.file, pack.sealed), &others);
			let since = records.pack_due_since(pack.file, now())?;
			if now() < since.saturating_add(before.saturating_mul(TURN)) {
				tended.wait(AGAIN_FOR_OTHERS);
				continue;
			}
			let contents: &[Hash] = if pack.only_packs {
				&[pack.content]
			} else {
				&[]
			};
			match self.purge_statements(space, &pack.statements, (contents, false), now(), rng) {
				Ok(_) => records.forget_packing(pack.file)?,
				// Another replica may read what this one cannot.
				Err(NodeError::NotHere(_) | NodeError::BlobKeysDisagree(_)) => {
					tended.wait(AGAIN_FOR_OTHERS);
				}
				Err(error) => return Err(error),
			}
		}
		Ok(())
	}

	/// The files of a space whose old versions this replica is to pack now, those first that
	/// store most twice, each with its counts. Looking at a file reads all of its
	/// versions, so one is looked at again only once a pack of it can be due.
	fn due_packs(
		&self,
		space: SpaceId,
		(records, wall_millis): (&Records, u64),
		(most, tended): (u64, &mut PacksTended),
	) -> Result<Vec<(Loose, Counts)>, NodeError> {
		let open = self.space(space)?;
		let least = usize::try_from(TIMES_LARGE).unwrap_or(usize::MAX);
		let looks = records.packing_looks()?;
		let mut mine = Vec::new();
		let mut others = None;
		for (file, counts) in open.stored.with_versions(least)? {
			if looks.get(&file).is_some_and(|look| look.stands(counts)) {
				continue;
			}
			let Some(loose) = open.stored.loose_versions(file, &open.keys)? else {
				let until = usize::MAX;
				records.note_packing_look(file, PackingLook { counts, until })?;
				continue;
			};
			let due_after = due_after(&loose);
			if due_after > 0 {
				// Those that are to come may make one due. Twice as many are looked at in any
				// case, as later versions may be larger.
				if loose.is_all {
					let until = counts.versions + due_after.min(counts.versions.max(LOOK_AFTER));
					records.note_packing_look(file, PackingLook { counts, until })?;
				}
				continue;
			}
			if loose.length > most {
				tended.wait(AGAIN);
				continue;
			}
			let others = match &others {
				Some(others) => others,
				None => others.insert(self.able_to_pack(space, wall_millis)?),
			};
			let before = self.turns_before((file, loose.last), others);
			let since = records.pack_due_since(file, wall_millis)?;
			if wall_millis < since.saturating_add(before.saturating_mul(TURN)) {
				tended.wait(AGAIN_FOR_OTHERS);
				continue;
			}
			mine.push((loose, counts));
		}
		mine.sort_by_key(|(loose, _)| std::cmp::Reverse(loose.sealed));
		Ok(mine)
	}

	/// The other replicas of a space that keep every version and told what they hold less than a
	/// turn before, with the sealed blobs that they hold.
	fn able_to_pack(
		&self,
		space: SpaceId,
		wall_millis: u64,
	) -> Result<BTreeMap<[u8; 32], Vec<Hash>>, NodeError> {
		let mut holding = self.lists_issued_since(space, wall_millis.saturating_sub(TURN))?;
		for blobs in holding.values_mut() {
			blobs.sort_unstable();
		}
		Ok(holding)
	}

	/// How many of `others` can pack a file and have their turn before this replica: those that
	/// hold the sealed blob `last`, as that of its last loose version, in an order that each
	/// replica finds alike, and that differs from file to file.
	fn turns_before(
		&self,
		(file, last): (EntityId, Option<Hash>),
		others: &BTreeMap<[u8; 32], Vec<Hash>>,
	) -> u64 {
		let place = |key: &[u8]| Hash::of(&[key, file.as_bytes()].concat());
		let own = place(self.replica.signing.id().as_bytes());
		let before = (others.iter()).filter(|(key, holds)| {
			last.is_some_and(|last| holds.binary_search(&last).is_ok())
				&& place(key.as_slice()) < own
		});
		before.count() as u64
	}

	/// Packs the old versions of a space's files now, as a person asks: of every file where
	/// that takes at most half of what they are read from now, whether a pack of it is due or
	/// not, and whatever other replicas do. Then reads the packs back, and lets
	/// go of the recipes that they make spare; the blobs go with the next pass of removals.
	/// `None` on a device that keeps only some versions, which leaves packs to those that keep
	/// them all.
	///
	/// # Errors
	///
	/// Returns an error if the replica is revoked or an AI agent's, the library has no such
	/// space, or it cannot be read or written.
	pub fn pack_space(
		&mut self,
		space: SpaceId,
		(now, stop): (&dyn Fn() -> u64, &dyn Fn() -> bool),
		rng: &mut impl CryptoRng,
	) -> Result<Option<PacksTended>, NodeError> {
		self.check_not_revoked(space)?;
		self.check_not_ai_agent("pack")?;
		if !self.keeps_every_version(space)? {
			return Ok(None);
		}
		let mut tended = PacksTended::default();
		self.take_in_packs(space, (u64::MAX, stop))?;
		for (file, _) in self.space(space)?.stored.with_versions(2)? {
			if stop() {
				break;
			}
			let open = self.space(space)?;
			if (open.stored.loose_versions(file, &open.keys)?)
				.is_some_and(|loose| loose.sealed >= LEAST_ASKED)
				&& let Packed::Made(made) = self.pack((space, file), (now(), stop), rng)?
			{
				tended.made.push(self.pack_made((space, file), made)?);
			}
		}
		self.take_in_packs(space, (u64::MAX, stop))?;
		tended.recipes = self.drop_spare_recipes(space)?;
		Ok(Some(tended))
	}

	/// What a pack that was made of a file is told as.
	fn pack_made(
		&self,
		(space, file): (SpaceId, EntityId),
		made: Made,
	) -> Result<PackMade, NodeError> {
		let open = self.space(space)?;
		let state = open.stored.log().state();
		let entity = state.canonical(file)?;
		Ok(PackMade {
			space,
			file,
			name: display_name(state, &open.types, &self.languages, entity)?,
			versions: made.versions,
			replaces: made.replaces,
			sealed: made.sealed,
			length: made.length,
		})
	}

	/// Makes a pack of a file's old versions.
	fn pack(
		&mut self,
		(space, file): (SpaceId, EntityId),
		(wall_millis, stop): (u64, &dyn Fn() -> bool),
		rng: &mut impl CryptoRng,
	) -> Result<Packed, NodeError> {
		self.sealing(space, (wall_millis, rng), |library, rng| {
			let signing = &library.replica.signing;
			let open = (library.spaces.get_mut(&space)).ok_or(NodeError::NoSpace(space))?;
			let by = (signing, &open.keys);
			let what = (file, SHRINKS_BY);
			Ok((open.stored).pack_versions(by, what, (wall_millis, stop), rng)?)
		})
	}

	/// Lets go of the recipes of a space that packs make spare, and returns how many went.
	fn drop_spare_recipes(&mut self, space: SpaceId) -> Result<usize, NodeError> {
		let open = (self.spaces.get_mut(&space)).ok_or(NodeError::NoSpace(space))?;
		Ok(open.stored.drop_spare_recipes(&open.keys)?)
	}
}

impl PacksTended {
	/// Notes that another run is to follow so soon.
	fn wait(&mut self, wait: Duration) {
		self.again = Some(self.again.map_or(wait, |again| again.min(wait)));
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_pack_is_due_by_what_is_stored_twice() {
		let loose = |blobs: u64, sealed: u64, length: u64| Loose {
			file: EntityId::from_bytes([1; 16]),
			last: Some(Hash::of(b"the last")),
			versions: usize::try_from(blobs).expect("fits"),
			is_all: true,
			blobs: usize::try_from(blobs).expect("fits"),
			sealed: blobs * sealed,
			length: blobs * length,
			newest: sealed,
		};
		// A page of 55 KB.
		assert_eq!(due_after(&loose(3, 20_000, 55_000)), 13);
		assert_eq!(due_after(&loose(15, 20_000, 55_000)), 1);
		assert_eq!(due_after(&loose(16, 20_000, 55_000)), 0);
		// A note that takes little, however often it was written.
		assert_eq!(due_after(&loose(100, 600, 1_500)), 10);
		assert_eq!(due_after(&loose(110, 600, 1_500)), 0);
		// A project of 100 MB.
		assert_eq!(due_after(&loose(3, 50_000_000, 100_000_000)), 1);
		assert_eq!(due_after(&loose(4, 50_000_000, 100_000_000)), 0);
	}
}
