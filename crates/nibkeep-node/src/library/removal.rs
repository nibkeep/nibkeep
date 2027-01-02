//! Removing the copies that this replica no longer keeps, once copies on other disks have
//! proven, right then, that they stand for them ([technical design: the planner]): a pass
//! plans the removals and the challenges to put to replicas found on the network or at the
//! addresses that they state, the syncs with those replicas put them, and the copies whose
//! proofs came in time go. A disk stands as an archive node's, or as kept away from home,
//! only once its marks have stood 30 days in this replica's records, and what a file needs
//! counts for less only once it has been less for as long.
//!
//! [technical design: the planner]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#99-the-planner

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use nibkeep_base::{EntityId, Hash, SpaceId};
use nibkeep_crypto::rand_core::CryptoRng;
use nibkeep_crypto::{BlobReader, KeyId};
use nibkeep_log::{BlobKey, SaidOfBlob};
use nibkeep_model::storage::Statements;
use nibkeep_std::{CONTENT, FILE, PACK};
use nibkeep_store::HeldBlob;
use nibkeep_sync::Challenge;

use super::Library;
use super::accounts::{Checked, DiskMarks, disk_id};
use super::behind::WaitingMove;
use super::checking::COUNTS_FOR_MILLIS;
use super::mailboxes::UsedMailbox;
use super::opening::Holds;
use super::planner::Keeps;
use super::policies::{Kept, Policies, facts_of, own_choices};
use crate::role::{AskedOf, Records};
use crate::{DeviceRole, Needs, NodeError, Replica};

/// How long the proofs of a replica stand after it was asked for them: 8 minutes, short of
/// the 10 for which it holds what it proved, so that it holds them still when the copies
/// here go, even if the clocks of the two run a little apart.
const PROOFS_STAND: Duration = Duration::from_secs(480);

/// How many copies a pass removes at most, so that a device removes a little at a time.
pub const REMOVALS_AT_ONCE: usize = 1024;

/// How many copies a pass asks mailboxes to prove at most: 256, as a relay may read each from a
/// bucket that its operator pays to read.
const ASKED_OF_MAILBOXES: usize = 256;

/// How long a disk must have been marked as an archive node's, or as kept away from home,
/// as this replica's records keep it, before it stands as one for a copy that this replica
/// removes: 30 days, in milliseconds. So a device that marks itself so stands for no copy
/// before then ([technical design: the planner]).
///
/// [technical design: the planner]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#99-the-planner
const MARKS_STAND: u64 = 30 * 86_400_000;

/// How long a policy, a rule or what is said of a file must have asked for fewer copies, as this
/// replica's records keep it, before a pass goes by it: as long as a mark must have stood, and
/// for the same reason. Any replica that may write to a space can lower what its files need.
const NEEDS_STAND: u64 = MARKS_STAND;

/// How many bytes of sealed blobs a pass reads at most to tell what they hold, but for the
/// last one it began, so that a pass, which no sync runs beside, ends soon: 1 GiB.
const OPENED_AT_ONCE: u64 = 1 << 30;

/// What a pass opened of the sealed blobs whose content only their keys claimed.
struct Opened<'a> {
	/// How many bytes it read.
	bytes: u64,
	/// The time to note, and whether to stop reading.
	now: u64,
	stop: &'a dyn Fn() -> bool,
	/// Whether it left some to the next pass.
	more: bool,
	/// The spaces where a wrong key was dropped.
	dropped: BTreeSet<SpaceId>,
}

/// A copy that a pass is to remove: a sealed blob of a space that this replica holds and no
/// longer keeps.
struct Candidate {
	space: SpaceId,
	sealed: Hash,
	content: Hash,
	/// Its size in bytes.
	size: u64,
	/// For each disk that may stand for it, the replica there asked to prove its copy, with
	/// how the disk stands marked.
	provers: Vec<(Prover, DiskMarks)>,
	/// How many of those are to prove their copies, how many of those archive nodes', and
	/// how many kept away from home.
	needed: usize,
	archived: usize,
	away: usize,
	/// How many copies this replica's own disk keeps besides: one where it holds an
	/// unchanged original of a content that its policy keeps in place.
	own: usize,
	/// The mailboxes that may stand for one copy away from home, by the keys that stand for
	/// them among the provers, where the other disks fall one short: one of them is to prove
	/// it too then. Empty where the other disks are enough.
	mailboxes: Vec<[u8; 32]>,
	/// What stands for it.
	instead: Instead,
}

impl Candidate {
	/// One that goes without proofs, as this replica holds what stands for it.
	const fn unproven(space: SpaceId, (sealed, content): (Hash, Hash), instead: Instead) -> Self {
		Self {
			space,
			sealed,
			content,
			size: 0,
			provers: Vec::new(),
			needed: 0,
			archived: 0,
			away: 0,
			own: 0,
			mailboxes: Vec::new(),
			instead,
		}
	}
}

/// What stands for a copy that is to go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Instead {
	/// The copies on other disks, once they prove theirs.
	Others,
	/// The sealed copy of its content with a smaller sealed hash that this replica holds: it is
	/// that copy's twin, as their keys claim, and goes without proofs, as the disk keeps the
	/// content in the other, once this replica opened both and found it there.
	Twin(Hash),
	/// Packs that this replica holds and read back: only versions that they give need it, so it
	/// goes without proofs too, once this replica opened it and found the content.
	Packs,
}

/// The challenges put to a replica in a space, by the hash each names and whether it is
/// plain, each with the answer expected.
type ChallengesOf = BTreeMap<(Hash, bool), (Challenge, [u8; 32])>;

/// What a pass asks of one replica: the challenges to put to it in each space, each with
/// the answer that this replica's own copy gives; when they were put; and which it proved.
#[derive(Clone, Default)]
struct Asking {
	challenges: BTreeMap<SpaceId, ChallengesOf>,
	asked: Option<Instant>,
	proven: BTreeSet<(SpaceId, Hash, bool)>,
}

/// A pass of removals, as [`Library::plan_removals`] plans it: the copies to remove, and
/// what to ask the replicas that are to prove theirs, which a sync with each of
/// [`Removals::provers`] puts to them ([`crate::Syncing::proving`]).
#[derive(Default)]
pub struct Removals {
	candidates: Vec<Candidate>,
	asking: BTreeMap<[u8; 32], Asking>,
	provers: Vec<Replica>,
	/// How many copies that it no longer keeps stay for now: too few disks that the pass
	/// reaches stand for them as their policy asks, or the pass had room for no more.
	waiting: usize,
	/// Whether more copies could be removed than the pass had room for.
	more: bool,
	/// This replica's moves whose leftovers wait for their content's copies in the new space
	/// to be proven.
	moves: Vec<MovePurge>,
	/// The backups plugged into this computer that may stand for copies, by the key that
	/// stands for each among the provers, with their folders: this replica reads them itself.
	backups: BTreeMap<[u8; 32], PathBuf>,
	/// The mailboxes of the person's that may stand for a copy.
	mailboxes: Vec<UsedMailbox>,
}

/// A move of this replica's whose leftovers a pass purges once the copies in the new space
/// of the content they hold are proven: the old space and entity, and for each content, or
/// pack that gives some of them, the new space, the sealed copy there that this replica holds,
/// its content, and the replicas chosen to prove theirs.
struct MovePurge {
	space: SpaceId,
	entity: EntityId,
	/// The space it moved into, as the pass planned.
	now_in: SpaceId,
	proofs: Vec<(SpaceId, Hash, Hash, Vec<Prover>)>,
}

/// A replica asked to prove a copy, by its key, and whether it proves an original, by the
/// content's own bytes, rather than a sealed copy.
type Prover = ([u8; 32], bool);

/// The contents that this replica's own moves wait to purge what they left behind of, by the
/// spaces they moved into, whose copies there it keeps meanwhile.
fn contents_moving(moves: &[WaitingMove]) -> BTreeMap<SpaceId, BTreeSet<Hash>> {
	let mut moving: BTreeMap<SpaceId, BTreeSet<Hash>> = BTreeMap::new();
	for waiting in moves {
		moving
			.entry(waiting.now_in)
			.or_default()
			.extend(waiting.contents.iter().map(|(content, _)| *content));
	}
	moving
}

/// Those of the copies that could go which a pass takes, [`REMOVALS_AT_ONCE`] at most, and
/// [`ASKED_OF_MAILBOXES`] of those that a mailbox is to stand for: from a random place, so that
/// copies whose proofs keep failing do not take every pass's room. The others wait, as
/// `removals` then says.
fn at_once(
	mut eligible: Vec<Candidate>,
	removals: &mut Removals,
	rng: &mut impl CryptoRng,
) -> Vec<Candidate> {
	let all = eligible.len();
	if all > ASKED_OF_MAILBOXES {
		let mut bytes = [0; 8];
		rng.fill_bytes(&mut bytes);
		let start = usize::try_from(u64::from_le_bytes(bytes) % all as u64).unwrap_or(0);
		eligible.rotate_left(start);
	}
	let mut of_mailboxes = 0;
	eligible.retain(|candidate| {
		of_mailboxes += usize::from(!candidate.mailboxes.is_empty());
		candidate.mailboxes.is_empty() || of_mailboxes <= ASKED_OF_MAILBOXES
	});
	eligible.truncate(REMOVALS_AT_ONCE);
	if eligible.len() < all {
		removals.waiting += all - eligible.len();
		removals.more = true;
	}
	eligible
}

/// What the copies of a content of a space need, as `needs` gives the strictest policy of
/// the files that hold or held each content: where this replica keeps nothing of the space,
/// as it drops it, a content that no file holds, as a thumbnail's or a secret file's, needs
/// one copy elsewhere, as every replica keeps it; elsewhere, what a file needs that no rule
/// chooses for.
fn needs_of(needs: &BTreeMap<Hash, Needs>, content: &Hash, keeps: &Keeps) -> Needs {
	needs
		.get(content)
		.copied()
		.unwrap_or(if *keeps == Keeps::Nothing {
			Needs::ONE
		} else {
			Needs::FALLBACK
		})
}

impl Removed {
	/// Counts what the rest of the pass did too.
	pub(crate) fn add(&mut self, rest: Self) {
		self.copies += rest.copies;
		self.bytes = self.bytes.saturating_add(rest.bytes);
		self.packed += rest.packed;
		self.packed_bytes = self.packed_bytes.saturating_add(rest.packed_bytes);
		self.waiting += rest.waiting;
		self.more |= rest.more;
		self.moves += rest.moves;
		self.deleted.extend(rest.deleted);
		self.failed.extend(rest.failed);
	}
}

impl Removals {
	/// The replicas to sync with, so that they prove their copies: on the network, or at the
	/// addresses that they state.
	#[must_use]
	pub fn provers(&self) -> &[Replica] {
		&self.provers
	}

	/// The challenges to put to `peer` in a space, noting when they were first put to it.
	pub(crate) fn challenges(&mut self, space: SpaceId, peer: KeyId) -> Vec<Challenge> {
		let Some(asking) = self.asking.get_mut(peer.as_bytes()) else {
			return Vec::new();
		};
		let Some(challenges) = asking.challenges.get(&space) else {
			return Vec::new();
		};
		asking.asked.get_or_insert_with(Instant::now);
		challenges
			.values()
			.map(|(challenge, _)| challenge.clone())
			.collect()
	}

	/// Takes `peer`'s answers to the challenges put to it in a space: those that its own
	/// copy also gives prove its copies.
	pub(crate) fn proved(
		&mut self,
		space: SpaceId,
		peer: KeyId,
		challenges: &[Challenge],
		answers: &[Option<[u8; 32]>],
	) {
		let Some(asking) = self.asking.get_mut(peer.as_bytes()) else {
			return;
		};
		let Some(expected) = asking.challenges.get(&space) else {
			return;
		};
		for (challenge, answer) in challenges.iter().zip(answers) {
			if expected
				.get(&(challenge.sealed, challenge.plain))
				.is_some_and(|(put, answered)| put == challenge && *answer == Some(*answered))
			{
				asking
					.proven
					.insert((space, challenge.sealed, challenge.plain));
			}
		}
	}

	/// The mailboxes that the pass asks to prove copies.
	pub(crate) fn mailboxes(&self) -> Vec<UsedMailbox> {
		(self.mailboxes.iter())
			.filter(|used| self.asking.contains_key(&used.prover()))
			.cloned()
			.collect()
	}

	/// The challenges to put to the mailbox that `prover` stands for, in each space: those of
	/// the copies that the other disks asked proved theirs for, but for the one that a mailbox
	/// stands for, and that no other mailbox proved yet. Notes when they are put.
	pub(crate) fn left_to_mailboxes(&mut self, prover: KeyId) -> BTreeMap<SpaceId, Vec<Challenge>> {
		let Some(asking) = self.asking.get(prover.as_bytes()) else {
			return BTreeMap::new();
		};
		let mut left: BTreeMap<SpaceId, BTreeMap<Hash, Challenge>> = BTreeMap::new();
		for candidate in &self.candidates {
			if candidate.mailboxes.contains(prover.as_bytes())
				&& self.others_proved(candidate, true)
				&& !self.mailbox_proved(candidate)
				&& let Some(challenges) = asking.challenges.get(&candidate.space)
				&& let Some((challenge, _)) = challenges.get(&(candidate.sealed, false))
			{
				(left.entry(candidate.space).or_default())
					.insert(candidate.sealed, challenge.clone());
			}
		}
		if !left.is_empty()
			&& let Some(asking) = self.asking.get_mut(prover.as_bytes())
		{
			asking.asked.get_or_insert_with(Instant::now);
		}
		(left.into_iter())
			.map(|(space, challenges)| (space, challenges.into_values().collect()))
			.collect()
	}

	/// Takes out of the pass the copies that a mailbox is to stand for, so that the others go
	/// before mailboxes are asked, which may take long.
	pub(crate) fn take_those_of_mailboxes(&mut self) -> Self {
		let (theirs, others) = (std::mem::take(&mut self.candidates).into_iter())
			.partition(|candidate| !candidate.mailboxes.is_empty());
		self.candidates = others;
		Self {
			candidates: theirs,
			asking: self.asking.clone(),
			mailboxes: std::mem::take(&mut self.mailboxes),
			..Self::default()
		}
	}

	/// Whether the pass has copies to remove.
	pub(crate) const fn has_candidates(&self) -> bool {
		!self.candidates.is_empty()
	}

	/// The mailboxes of those that may stand for a candidate that proved its copy, while their
	/// proofs stand.
	fn proved_by<'r>(&'r self, candidate: &'r Candidate) -> impl Iterator<Item = &'r [u8; 32]> {
		(candidate.mailboxes.iter()).filter(|prover| {
			let of = (&candidate.sealed, &candidate.content);
			self.all_proved(candidate.space, of, &[(**prover, false)])
		})
	}

	/// Whether one of the mailboxes that may stand for a candidate proved its copy, while its
	/// proofs stand.
	fn mailbox_proved(&self, candidate: &Candidate) -> bool {
		self.proved_by(candidate).next().is_some()
	}

	/// Whether enough of those asked for a candidate proved their copies, while their proofs
	/// stand: of the replicas and backups, as [`Removals::others_proved`] says, and a mailbox
	/// where one is to stand for a copy.
	fn proven(&self, candidate: &Candidate, in_place: bool) -> bool {
		self.others_proved(candidate, in_place)
			&& (candidate.mailboxes.is_empty() || self.mailbox_proved(candidate))
	}

	/// Whether enough of the replicas and backups asked for a candidate proved their copies,
	/// while their proofs stand: as many as it needs, and as many of them archive nodes' and
	/// away from home as it needs; one that proved an original only where `in_place` says that
	/// an original counts.
	fn others_proved(&self, candidate: &Candidate, in_place: bool) -> bool {
		let proved: Vec<&(Prover, DiskMarks)> = candidate
			.provers
			.iter()
			.filter(|(prover, _)| in_place || !prover.1)
			.filter(|(prover, _)| {
				self.all_proved(
					candidate.space,
					(&candidate.sealed, &candidate.content),
					std::slice::from_ref(prover),
				)
			})
			.collect();
		proved.len() >= candidate.needed
			&& proved.iter().filter(|(_, marks)| marks.archive).count() >= candidate.archived
			&& proved.iter().filter(|(_, marks)| marks.away).count() >= candidate.away
	}

	/// Whether each of `provers` proved its copy, of a sealed blob of a space or of its
	/// content as an original, while its proofs stand.
	fn all_proved(
		&self,
		space: SpaceId,
		(sealed, content): (&Hash, &Hash),
		provers: &[Prover],
	) -> bool {
		provers.iter().all(|(prover, plain)| {
			let of = if *plain { *content } else { *sealed };
			self.asking.get(prover).is_some_and(|asking| {
				asking
					.asked
					.is_some_and(|asked| asked.elapsed() < PROOFS_STAND)
					&& asking.proven.contains(&(space, of, *plain))
			})
		})
	}

	/// Notes a challenge to put to a replica of a sealed blob of a space, with the answer
	/// expected; one put to it already for that blob stands, and serves both. A backup
	/// plugged in here answers at once, as this replica reads its copy itself.
	fn ask(&mut self, prover: [u8; 32], space: SpaceId, challenge: Challenge, expected: [u8; 32]) {
		let folder = self.backups.get(&prover).cloned();
		let asking = self.asking.entry(prover).or_default();
		let key = (challenge.sealed, challenge.plain);
		if let Some(folder) = folder
			&& !challenge.plain
		{
			let answered = File::open(folder.join(crate::backup::blob_path(&challenge.sealed)))
				.ok()
				.and_then(|mut file| answer_from(&challenge, &mut file).ok());
			if answered == Some(expected) {
				asking.asked.get_or_insert_with(Instant::now);
				asking.proven.insert((space, challenge.sealed, false));
			}
		}
		asking
			.challenges
			.entry(space)
			.or_default()
			.entry(key)
			.or_insert((challenge, expected));
	}
}

/// What a pass of removals did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Removed {
	/// How many copies it removed.
	pub copies: usize,
	/// Their bytes.
	pub bytes: u64,
	/// How many copies it removed besides whose versions this replica reads from packs.
	pub packed: usize,
	/// Their bytes.
	pub packed_bytes: u64,
	/// How many copies that this replica no longer keeps stay for now: too few of their
	/// copies elsewhere were reached and proven, on disks that stand as their policy asks,
	/// another replica holds them for its own removal, or the pass had room for no more.
	pub waiting: usize,
	/// Whether more could be removed than the pass had room for, so that another pass
	/// soon removes more.
	pub more: bool,
	/// How many of this replica's moves it purged what they left behind, once the copies
	/// in the new space of the content they held were proven.
	pub moves: usize,
	/// The copies of this device's checkouts that those purges deleted.
	pub deleted: Vec<std::path::PathBuf>,
	/// Why purges that it tried failed, which the next pass tries again.
	pub failed: Vec<String>,
}

/// The replicas reached on each disk other than this replica's, in the order of their keys:
/// each with the sealed blobs, and the contents of unchanged originals, that its latest
/// account lists, and how the disk stands marked.
type OnDisks = BTreeMap<Hash, Vec<OnDisk>>;

/// What may stand for copies of a space elsewhere: the keys of the replicas that a pass
/// reaches, on the network or at the addresses that they state; the backups plugged in
/// here; and the space's disks whose marks stand, by their IDs.
type Standing<'a> = (
	&'a BTreeSet<[u8; 32]>,
	&'a [BackupHere],
	&'a BTreeMap<Hash, DiskMarks>,
);

/// A backup plugged into this computer, as a pass of removals reads it.
struct BackupHere {
	/// The key that stands for it among the provers.
	prover: [u8; 32],
	/// What names its disk.
	disk: Vec<u8>,
	/// The spaces whose items it holds here.
	spaces: Vec<SpaceId>,
	/// Whether it is kept away from home.
	away: bool,
	/// The sealed blobs it holds in files of their own, with when each was last checked.
	sealed: Checked,
	/// Its folder.
	folder: PathBuf,
}

/// A mailbox of the person's that may stand for copies of a space: marked as kept away from
/// home for as long as a mark is to stand.
struct MailboxThere {
	/// The key that stands for it among the provers.
	prover: [u8; 32],
	/// Its relay's disk.
	disk: Hash,
	/// What it keeps, as its account says, with when the relay last read each in full.
	sealed: Checked,
}

/// The key that stands for a backup among the provers of a pass: no replica's, as it is
/// derived from the backup's ID.
fn backup_prover(backup: EntityId) -> [u8; 32] {
	let mut hasher = blake3::Hasher::new_derive_key("nibkeep 2026-11 backup prover");
	hasher.update(backup.as_bytes());
	*hasher.finalize().as_bytes()
}

/// A replica reached on a disk, or a backup plugged in here, as [`OnDisks`] holds it.
struct OnDisk {
	key: [u8; 32],
	sealed: Checked,
	plain: Checked,
	/// How the disk stands marked: a replica's as its marks stand in this replica's records,
	/// a backup's as its record marks it.
	marks: DiskMarks,
}

/// The disks that may stand for a copy of a sealed blob of a content whose policy asks for
/// `needs`, if enough can, besides `own` copies on this replica's disk: on each, the first
/// replica reached, or backup plugged in here, whose account lists, checked since `since`, an
/// unchanged original of the content, where the policy keeps it in place, or else the sealed
/// blob. At least one other disk unless `own` copies are enough. Returns each disk's prover,
/// with whether it is to prove an original and how the disk stands marked, in the order
/// they are chosen in: those away from home that the policy asks for first, then the
/// archive nodes' that it asks for, then originals, then archive nodes', then any; and how
/// many of them are to prove their copies, how many of those archive nodes', and how many
/// away. `None` if too few disks can.
fn choose_disks(
	(sealed, content): (&Hash, &Hash),
	(needs, own): (Needs, usize),
	disks: &OnDisks,
	since: u64,
) -> Option<Chosen> {
	let in_place = needs.kept == Kept::InPlace;
	let counts = |checked: Option<&u64>| checked.is_some_and(|checked| *checked >= since);
	// For each disk, the prover there, whether the disk is an archive node's, and whether it
	// is away from home.
	let mut found: Vec<(Prover, bool, bool)> = Vec::new();
	for replicas in disks.values() {
		let original = replicas
			.iter()
			.find(|replica| in_place && counts(replica.plain.get(content)))
			.map(|replica| {
				(
					(replica.key, true),
					replica.marks.archive,
					replica.marks.away,
				)
			});
		if let Some(prover) = original.or_else(|| {
			replicas
				.iter()
				.find(|replica| counts(replica.sealed.get(sealed)))
				.map(|replica| {
					(
						(replica.key, false),
						replica.marks.archive,
						replica.marks.away,
					)
				})
		}) {
			found.push(prover);
		}
	}
	let away_needed = needs.away as usize;
	let archived_needed = needs.archived as usize;
	let total = (needs.copies as usize)
		.max(archived_needed)
		.max(away_needed)
		.max(1)
		.saturating_sub(own);
	let away_found = found.iter().filter(|(_, _, away)| *away).count();
	let archive_found = found.iter().filter(|(_, archive, _)| *archive).count();
	if away_found < away_needed || archive_found < archived_needed || found.len() < total {
		return None;
	}
	// Those away from home that the policy asks for first, archive nodes' first among them;
	// then the archive nodes' that it asks for, originals first among them; then originals,
	// where the policy keeps the content in place, as they are its copies; then archive
	// nodes'; then any.
	found.sort_by_key(|((_, original), archive, away)| (!*away, !*archive, !*original));
	let mut chosen: Vec<(Prover, bool, bool)> = found
		.iter()
		.filter(|(_, _, away)| *away)
		.take(away_needed)
		.copied()
		.collect();
	let archived_chosen = chosen.iter().filter(|(_, archive, _)| *archive).count();
	let mut by_archive = found.clone();
	by_archive.sort_by_key(|((_, original), archive, _)| (!*archive, !*original));
	chosen.extend(
		by_archive
			.into_iter()
			.filter(|candidate| candidate.1 && !chosen.contains(candidate))
			.take(archived_needed.saturating_sub(archived_chosen))
			.collect::<Vec<_>>(),
	);
	let mut rest: Vec<(Prover, bool, bool)> = found
		.into_iter()
		.filter(|candidate| !chosen.contains(candidate))
		.collect();
	rest.sort_by_key(|((_, original), archive, _)| (!*original, !*archive));
	// All are asked, the first `total` chosen, and any that prove make up for those that do
	// not, as an original edited since its account was issued.
	chosen.extend(rest);
	Some(Chosen {
		provers: chosen
			.into_iter()
			.map(|(prover, archive, away)| (prover, DiskMarks { archive, away }))
			.collect(),
		needed: total,
		archived: archived_needed,
		away: away_needed,
	})
}

/// The disks that may stand for a copy as [`choose_disks`] chooses them, and, where too few
/// can, one short of them, with the mailboxes of which one is to stand for that one: for a
/// single copy away from home, never an archive node's, and never with no other disk, however
/// many mailboxes keep it.
fn choose_with_mailboxes(
	(sealed, content): (&Hash, &Hash),
	(needs, own): (Needs, usize),
	(disks, mailboxes): (&OnDisks, &[MailboxThere]),
	since: u64,
) -> Option<(Chosen, Vec<[u8; 32]>)> {
	if let Some(chosen) = choose_disks((sealed, content), (needs, own), disks, since) {
		return Some((chosen, Vec::new()));
	}
	let standing: Vec<[u8; 32]> = (mailboxes.iter())
		.filter(|there| !disks.contains_key(&there.disk))
		.filter(|there| (there.sealed.get(sealed)).is_some_and(|checked| *checked >= since))
		.map(|there| there.prover)
		.collect();
	if standing.is_empty() {
		return None;
	}
	let away = needs.away.saturating_sub(1);
	let copies = (needs.copies.max(needs.archived).max(needs.away)).saturating_sub(1);
	let own_copies = u32::try_from(own).unwrap_or(u32::MAX);
	let others = Needs {
		// One other disk at least, besides what this replica's own disk keeps.
		copies: copies.max(own_copies.saturating_add(1)),
		away,
		..needs
	};
	let chosen = choose_disks((sealed, content), (others, own), disks, since)?;
	Some((chosen, standing))
}

/// The replicas that may stand for a copy, as [`choose_disks`] chooses them.
struct Chosen {
	provers: Vec<(Prover, DiskMarks)>,
	needed: usize,
	archived: usize,
	away: usize,
}

/// A challenge to put to a replica, by its key, with the answer expected.
type Put = ([u8; 32], Challenge, [u8; 32]);

/// The challenges to put to `provers` of a sealed blob of `size` bytes, each with the answer
/// that this replica's copy, `blob`, gives, or, to a replica that proves an original, the
/// answer that the content gives, as `plain` reads it opened from that copy; `None` if that
/// copy cannot be read, which is no copy to check others against.
fn challenges_for(
	(sealed, size, blob): (Hash, u64, &mut HeldBlob),
	plain: Option<(Hash, &mut BlobReader<HeldBlob>)>,
	provers: &[(Prover, DiskMarks)],
	rng: &mut impl CryptoRng,
) -> Option<Vec<Put>> {
	let mut put = Vec::new();
	let mut plain = plain;
	for ((prover, original), _) in provers {
		let (challenge, expected) = if *original {
			let (content, reader) = plain.as_mut()?;
			let len = reader.seek(SeekFrom::End(0)).ok()?;
			let challenge = Challenge::random_plain(*content, len, rng);
			let expected = challenge
				.answer(|offset, out| {
					reader.seek(SeekFrom::Start(offset))?;
					reader.read_exact(out)
				})
				.ok()?;
			(challenge, expected)
		} else {
			let challenge = Challenge::random(sealed, size, rng);
			let expected = answer_from(&challenge, blob).ok()?;
			(challenge, expected)
		};
		put.push((*prover, challenge, expected));
	}
	Some(put)
}

/// The answer to a challenge from the bytes of a sealed blob, or of a file.
pub(crate) fn answer_from(
	challenge: &Challenge,
	bytes: &mut (impl Read + Seek),
) -> io::Result<[u8; 32]> {
	challenge.answer(|offset, out| {
		bytes.seek(SeekFrom::Start(offset))?;
		bytes.read_exact(out)
	})
}

/// On a device that waits before purging, its sync records, which keep since when it no
/// longer keeps each copy, and its waits; `None` on one that never waited.
type DeviceWaits<'a> = Option<(&'a Records, &'a [(u64, u64)])>;

/// Brings up to date in `records`, as of `wall_millis`, since when each of `counting`, the
/// mailboxes that the person marked as kept away from home, counts in each space that this
/// replica syncs with it; returns those whose marks have stood [`MARKS_STAND`] there. They are
/// kept apart from the disks' marks, whose IDs other replicas state, and each for the mailbox
/// rather than its relay, so that another one there waits anew.
///
/// Then leaves in `counting` those that the last sync reached: another proves nothing now, a
/// later sync tries there again, and the other disks prove nothing in vain meanwhile.
fn mailboxes_standing(
	records: &Records,
	counting: &mut Vec<UsedMailbox>,
	wall_millis: u64,
) -> Result<BTreeSet<(SpaceId, [u8; 32])>, NodeError> {
	let since = records.mark_mailboxes(counting, wall_millis)?;
	if !counting.is_empty() {
		let recorded = records.mailboxes()?;
		counting.retain(|used| {
			(recorded.get(&used.mailbox)).is_none_or(|synced| synced.error.is_none())
		});
	}
	Ok((since.into_iter())
		.filter(|(_, since)| wall_millis.saturating_sub(*since) >= MARKS_STAND)
		.map(|(of, _)| of)
		.collect())
}

impl Library {
	/// Plans a pass of removals, as of `wall_millis`: the sealed blobs that this replica
	/// holds and no longer keeps, as the planner says, at most [`REMOVALS_AT_ONCE`] of them,
	/// and for each, other disks whose copies together meet the strictest policy of the files
	/// that hold or held its content without this replica's, each with a replica on it whose
	/// latest account lists a copy checked in the last 8 weeks, found on the network, as its
	/// `found` endpoint says, or stating addresses where it is reached; or a backup plugged
	/// into this computer, which this replica reads itself and proves at once; the challenges
	/// to put to those replicas, with the answers that this replica's copies give.
	///
	/// A replica's disk stands as an archive node's, or as kept away from home, as the latest
	/// accounts of all the replicas on it say, only once they have said so for 30 days, from
	/// when a pass first found it so: the pass brings `records` up to date first. A copy that
	/// another space of the replica keeps a key for waits, as that space may keep it. So does
	/// one that this replica holds for another, as `records` say, which is about to remove its
	/// own: asking that one to prove its copy would hold it there in turn, and the two would
	/// keep each other from removing for as long as both try.
	///
	/// What a content needs is the strictest that was asked for it in the last 30 days, as the
	/// passes found it and `records` keep it.
	///
	/// # Errors
	///
	/// Returns an error if the library or the records cannot be read.
	pub fn plan_removals(
		&self,
		records: &Records,
		found: &BTreeSet<[u8; 32]>,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<Removals, NodeError> {
		let plan = self.plan(wall_millis)?;
		let held = records.holds(wall_millis)?;
		let mut removals = Removals::default();
		let mut counting = self.mailboxes_marked()?;
		let marks = self.marks_standing(records, plan.keys().copied(), wall_millis)?;
		let mailboxes_stand = mailboxes_standing(records, &mut counting, wall_millis)?;
		let unmarked = BTreeMap::new();
		let reached = self.reached_replicas(found)?;
		let reached_keys: BTreeSet<[u8; 32]> = reached.keys().copied().collect();
		// The backups plugged in here, which this replica reads itself: looked for only if
		// anything may go.
		let moves = self.moves_waiting_for_copies()?;
		let anything = plan.values().any(|keeps| *keeps != Keeps::All) || !moves.is_empty();
		let local = if anything {
			self.backups_here(records)?
		} else {
			Vec::new()
		};
		removals.backups = (local.iter())
			.map(|here| (here.prover, here.folder.clone()))
			.collect();
		let mut eligible = Vec::new();
		let moving = contents_moving(&moves);
		let mut needs = BTreeMap::new();
		// A device that waits before purging lets nothing go on another device's word before
		// its wait has passed since it stopped keeping it.
		let waits = self.space(self.info.personal)?.stored.waits()?;
		let waiting = waits.iter().any(|(_, wait)| *wait > 0);
		let mut unkept_now = BTreeSet::new();
		for (&space, keeps) in &plan {
			let twins = self.twins(space)?;
			// What only versions need that packs give goes as this replica read those packs back,
			// on no other device's word, so also on a device that waits. In a space that this
			// device drops, every blob goes as others prove theirs.
			let spare = if *keeps == Keeps::Nothing {
				Vec::new()
			} else {
				self.spare_blobs(space, &twins)?
			};
			let apart: BTreeSet<Hash> = (twins.iter().map(|(sealed, _, _)| *sealed))
				.chain(spare.iter().map(|(sealed, _)| *sealed))
				.collect();
			let unkept = if *keeps == Keeps::All {
				Vec::new()
			} else {
				self.unkept(space, keeps, &apart)?
			};
			let contents = (unkept.iter().map(|(_, content)| *content))
				.chain(moving.get(&space).into_iter().flatten().copied());
			let needs = needs.entry(space).or_insert(self.needs_standing(
				space,
				contents,
				(records, wall_millis),
			)?);
			if *keeps != Keeps::All {
				let waits = waiting.then_some((records, waits.as_slice()));
				let standing = (
					&reached_keys,
					local.as_slice(),
					marks.get(&space).unwrap_or(&unmarked),
				);
				// A device that drops the space leaves it to no relay.
				let mailboxes = if *keeps == Keeps::Nothing || unkept.is_empty() {
					Vec::new()
				} else {
					self.mailboxes_there(space, &counting, &mailboxes_stand)?
				};
				eligible.extend(self.eligible_in(
					(space, keeps, needs),
					unkept,
					(standing, &mailboxes, &held, moving.get(&space)),
					(wall_millis, waits, &mut unkept_now),
					&mut removals.waiting,
				)?);
			}
			let spare =
				(spare.into_iter()).map(|(sealed, content)| (sealed, content, Instead::Packs));
			let twins = (twins.into_iter())
				.map(|(sealed, content, smaller)| (sealed, content, Instead::Twin(smaller)));
			for (sealed, content, instead) in twins.chain(spare) {
				if held.contains(&sealed) {
					removals.waiting += 1;
					continue;
				}
				eligible.push(Candidate::unproven(space, (sealed, content), instead));
			}
		}
		removals.mailboxes = counting;
		records.forget_unkept_but(&unkept_now)?;
		records.forget_needs_but(&plan.keys().copied().collect())?;
		for candidate in at_once(eligible, &mut removals, rng) {
			self.put_challenges(&mut removals, candidate, rng)?;
		}
		for waiting in moves {
			let standing = (
				&reached_keys,
				local.as_slice(),
				marks.get(&waiting.now_in).unwrap_or(&unmarked),
			);
			let needs = needs.entry(waiting.now_in).or_default();
			self.plan_move_purge(&mut removals, (waiting, needs), standing, wall_millis, rng)?;
		}
		removals.provers = removals
			.asking
			.keys()
			.filter_map(|prover| reached.get(prover).cloned())
			.collect();
		Ok(removals)
	}

	/// The other replicas, neither revoked nor deleted, that a pass reaches, by their keys:
	/// those whose endpoints were `found` on the network, and those that state addresses
	/// where they are reached.
	fn reached_replicas(
		&self,
		found: &BTreeSet<[u8; 32]>,
	) -> Result<BTreeMap<[u8; 32], Replica>, NodeError> {
		let mut replicas = BTreeMap::new();
		for replica in self.replicas()?.into_iter().chain(self.peers()?) {
			if replica.this || replica.revoked || replica.deleted {
				continue;
			}
			if let (Some(id), Some(endpoint)) = (
				replica
					.signing
					.as_ref()
					.map(nibkeep_crypto::VerifyingKey::id),
				replica.endpoint,
			) && (found.contains(&endpoint) || !replica.addresses.is_empty())
			{
				replicas.entry(*id.as_bytes()).or_insert(replica);
			}
		}
		Ok(replicas)
	}

	/// Brings up to date in `records`, as of `wall_millis`, how the other replicas' disks of
	/// each of `spaces` are marked, as the latest accounts of all the replicas on each say;
	/// returns, for each space, the disks whose marks have stood [`MARKS_STAND`], each with
	/// the marks that stand. This replica's own disk is left out.
	fn marks_standing(
		&self,
		records: &Records,
		spaces: impl Iterator<Item = SpaceId>,
		wall_millis: u64,
	) -> Result<BTreeMap<SpaceId, BTreeMap<Hash, DiskMarks>>, NodeError> {
		let mut marked = BTreeMap::new();
		for space in spaces {
			let mut disks = self.marked_disks(space)?;
			disks.remove(&self.own_disk(space));
			marked.insert(space, disks);
		}
		let stands = |since: Option<u64>| {
			since.is_some_and(|since| wall_millis.saturating_sub(since) >= MARKS_STAND)
		};
		let mut standing: BTreeMap<SpaceId, BTreeMap<Hash, DiskMarks>> = BTreeMap::new();
		for ((space, disk), since) in records.mark_disks(&marked, wall_millis)? {
			let marks = DiskMarks {
				archive: stands(since.archive),
				away: stands(since.away),
			};
			if marks.archive || marks.away {
				standing.entry(space).or_default().insert(disk, marks);
			}
		}
		Ok(standing)
	}

	/// What the copies of each of these contents of a space need, as
	/// [`Library::needs_of_contents`] gives it, before this replica removes its own or what a
	/// move left behind of it: no less than what was asked in the last 30 days, as its passes
	/// found it, which this brings up to date in the records as of `wall_millis`.
	///
	/// A content that the passes did not look at before, as it was kept, counts as one of which
	/// as much was asked as of any file of the space; and in a space that they did not look at
	/// before, that counts as what is asked of a file that no policy speaks of.
	fn needs_standing(
		&self,
		space: SpaceId,
		contents: impl IntoIterator<Item = Hash>,
		(records, wall_millis): (&Records, u64),
	) -> Result<BTreeMap<Hash, Needs>, NodeError> {
		let at = (wall_millis, NEEDS_STAND);
		let contents: BTreeSet<Hash> = contents.into_iter().collect();
		let policies = self.read_policies(space)?;
		let mut needs = self.needs_by(space, &policies, contents.iter().copied())?;
		let of_any = policies.of_any_file();
		let any_file = BTreeMap::from([(Vec::new(), Some(of_any))]);
		let before = records.note_needs(
			(space, AskedOf::AnyFile),
			&any_file,
			Some(Needs::FALLBACK),
			at,
		)?;
		let any = (before.into_values()).fold(of_any, Needs::strictest);
		let of_contents = (needs.iter())
			.map(|(content, needs)| {
				let more = (*needs != of_any).then_some(*needs);
				(content.digest().to_vec(), more)
			})
			.collect();
		let before = records.note_needs((space, AskedOf::Content), &of_contents, Some(any), at)?;
		for (content, needs) in &mut needs {
			if *needs == of_any {
				*needs = any;
			}
			if let Some(asked) = before.get(content.digest()) {
				*needs = needs.strictest(*asked);
			}
		}
		// What the policies asked before they were changed, of the files that they speak of now.
		let asked = (policies.asked())
			.map(|(id, needs)| (id.as_bytes().to_vec(), Some(needs)))
			.collect();
		let before = records.note_needs((space, AskedOf::Policy), &asked, None, at)?;
		if !before.is_empty() {
			let mut raised = policies;
			raised.raise(|id| before.get(id.as_bytes().as_slice()).copied());
			for (content, asked) in self.needs_by(space, &raised, contents)? {
				needs
					.entry(content)
					.and_modify(|needs| *needs = needs.strictest(asked))
					.or_insert(asked);
			}
		}
		Ok(needs)
	}

	/// The copies of a space that this replica could remove now, of those it no longer keeps
	/// as `keeps` says, `unkept`, each with the disks chosen to stand for it, as many as its
	/// content `needs`, as [`Library::plan_removals`] says; `waiting` counts those that cannot
	/// go yet.
	fn eligible_in(
		&self,
		(space, keeps, needs): (SpaceId, &Keeps, &BTreeMap<Hash, Needs>),
		mut unkept: Vec<(Hash, Hash)>,
		(standing, mailboxes, held, moving): (
			Standing<'_>,
			&[MailboxThere],
			&BTreeSet<Hash>,
			Option<&BTreeSet<Hash>>,
		),
		(wall_millis, waits, unkept_now): (u64, DeviceWaits<'_>, &mut BTreeSet<Hash>),
		waiting: &mut usize,
	) -> Result<Vec<Candidate>, NodeError> {
		// A copy that this replica's own move waits for stays until the move's leftovers go,
		// as the replica checks the others' proofs against it.
		if let Some(moving) = moving {
			unkept.retain(|(_, content)| !moving.contains(content));
		}
		// On a device that waits, a copy goes only once its wait has passed since the device
		// first found that it no longer keeps it, as when its policy took it out of the store,
		// or the device is no longer an archive node.
		if let Some((records, waits)) = waits {
			let sealed: Vec<Hash> = unkept.iter().map(|(sealed, _)| *sealed).collect();
			unkept_now.extend(sealed.iter().copied());
			let since = records.unkept_since(&sealed, wall_millis)?;
			unkept.retain(|(sealed, _)| {
				let at = since.get(sealed).copied().unwrap_or(wall_millis);
				let due = at.saturating_add(super::waiting::wait_at(waits, at)) <= wall_millis;
				if !due {
					*waiting += 1;
				}
				due
			});
		}
		if unkept.is_empty() {
			return Ok(Vec::new());
		}
		let since = wall_millis.saturating_sub(COUNTS_FOR_MILLIS);
		// Originals stand for copies of a content only where its policy keeps it in place:
		// read only if such a content is to go.
		let in_place = unkept.iter().any(|(_, content)| {
			needs
				.get(content)
				.is_some_and(|needs| needs.kept == Kept::InPlace)
		});
		let disks = self.disks_of(space, standing, in_place)?;
		// A device that drops the space counts none of its originals, which stay its person's
		// files, no longer counted, once the space is gone.
		let originals = if in_place && *keeps != Keeps::Nothing {
			self.own_originals(space, since)?
		} else {
			BTreeSet::new()
		};
		let mut eligible = Vec::new();
		for (sealed, content) in unkept {
			if held.contains(&sealed) {
				*waiting += 1;
				continue;
			}
			let needs = needs_of(needs, &content, keeps);
			let own = usize::from(needs.kept == Kept::InPlace && originals.contains(&content));
			let of = (&sealed, &content);
			let Some((chosen, mailboxes)) =
				choose_with_mailboxes(of, (needs, own), (&disks, mailboxes), since)
			else {
				*waiting += 1;
				continue;
			};
			eligible.push(Candidate {
				space,
				sealed,
				content,
				size: 0,
				provers: chosen.provers,
				needed: chosen.needed,
				archived: chosen.archived,
				away: chosen.away,
				own,
				mailboxes,
				instead: Instead::Others,
			});
		}
		Ok(eligible)
	}

	/// Adds a copy to a pass, with a challenge for each replica that is to prove its own,
	/// and the answer that this replica's copy gives; one that cannot be read here waits.
	fn put_challenges(
		&self,
		removals: &mut Removals,
		mut candidate: Candidate,
		rng: &mut impl CryptoRng,
	) -> Result<(), NodeError> {
		let stored = &self.space(candidate.space)?.stored;
		let Some((size, mut file)) = stored.open_sealed_blob(&candidate.sealed)? else {
			// Gone meanwhile, as a check moved it aside: it is to come again first.
			removals.waiting += 1;
			return Ok(());
		};
		candidate.size = size;
		let mut reader = if candidate.provers.iter().any(|((_, original), _)| *original) {
			let Ok(reader) = stored.open_blob(&candidate.content) else {
				removals.waiting += 1;
				return Ok(());
			};
			Some(reader)
		} else {
			None
		};
		let plain = reader.as_mut().map(|reader| (candidate.content, reader));
		let mut provers = candidate.provers.clone();
		provers.extend((candidate.mailboxes.iter()).map(|prover| {
			let marks = DiskMarks {
				archive: false,
				away: true,
			};
			((*prover, false), marks)
		}));
		let of = (candidate.sealed, size, &mut file);
		let Some(put) = challenges_for(of, plain, &provers, rng) else {
			removals.waiting += 1;
			return Ok(());
		};
		for (prover, challenge, expected) in put {
			removals.ask(prover, candidate.space, challenge, expected);
		}
		removals.candidates.push(candidate);
		Ok(())
	}

	/// Removes the copies of a pass whose proofs came while they stand, as of `wall_millis`,
	/// those that this replica still does not keep and whose policy the proven copies still
	/// meet: marked first in `records` as being removed, so that this replica proves none of
	/// them to another meanwhile, and none that it holds for another, which it proved. Its
	/// account then says that it no longer holds them. Then it purges what this replica's
	/// moves left behind, of those whose content's copies in the new space were proven while
	/// they stand, and this replica holds still and opened; and removes the copies that others
	/// here stand for, once it opened them too: twins, and what only versions need that packs
	/// give. It opens no more once `stop` says so. Last, it moves on the drops of spaces that this replica
	/// makes ([`Library::drop_space`]).
	///
	/// # Errors
	///
	/// Returns an error if the library cannot be read, the records cannot be written, or a
	/// file cannot be removed; those removed before stay removed.
	pub fn remove_proven(
		&mut self,
		removals: &Removals,
		records: &Records,
		(wall_millis, stop): (u64, &dyn Fn() -> bool),
		rng: &mut impl CryptoRng,
	) -> Result<Removed, NodeError> {
		let mut opened = Opened {
			bytes: 0,
			now: wall_millis,
			stop,
			more: false,
			dropped: BTreeSet::new(),
		};
		let mut removed = self.remove_copies((removals, records), &mut opened, rng)?;
		for purge in &removals.moves {
			// Before it asks whether the proofs stand, as reading may take longer than that.
			match self.open_moved(purge, &mut opened) {
				Ok(true) => {}
				Ok(false) => continue,
				Err(error) => {
					removed.failed.push(error.to_string());
					continue;
				}
			}
			let proved = purge
				.proofs
				.iter()
				.all(|(space, sealed, content, provers)| {
					self.spaces
						.get(space)
						.is_some_and(|open| open.stored.holds_sealed(sealed))
						&& removals.all_proved(*space, (sealed, content), provers)
				});
			// The move counts still, as the syncs of the pass may have brought it set aside, or
			// this replica revoked.
			let stands = || -> Result<bool, NodeError> {
				Ok(self.check_not_revoked(purge.space).is_ok()
					&& self
						.moved_into(purge.space, purge.entity)?
						.is_some_and(|(now_in, _)| now_in == purge.now_in))
			};
			if !proved || !stands()? {
				continue;
			}
			// A purge that fails waits for the next pass, and the pass goes on.
			match self.purge_left_behind(purge.space, purge.entity, wall_millis, rng) {
				Ok(Some(deleted)) => {
					removed.moves += 1;
					removed.deleted.extend(deleted);
					let copies: Vec<Hash> = purge.proofs.iter().map(|proof| proof.1).collect();
					self.forget_read(&copies);
				}
				Ok(None) => {}
				Err(error) => removed.failed.push(error.to_string()),
			}
		}
		// These come after all that needs proofs, as reading them may take longer than proofs
		// stand. One that fails waits for the next pass.
		if let Err(error) = self.remove_doubled((removals, records), &mut opened, &mut removed, rng)
		{
			removed.failed.push(error.to_string());
		}
		removed.more |= opened.more;
		// What a wrong key claimed is no longer held, as the account says from now on.
		for space in opened.dropped {
			self.accounts_refreshed.borrow_mut().remove(&space);
			let _ = self.refresh_account(space, wall_millis, rng);
		}
		// The drops whose last copies went now state their choices, to sync next.
		if let Err(error) = self.settle_drops(wall_millis, rng) {
			removed.failed.push(error.to_string());
		}
		Ok(removed)
	}

	/// Removes the copies of a pass whose proofs came while they stand, as
	/// [`Library::remove_proven`] says: those that sealed copies elsewhere stand for, then
	/// those that need an original's content to stand for them, once this replica opened them
	/// and found that content, as an original proves nothing of a copy that a key alone calls
	/// the same.
	fn remove_copies(
		&mut self,
		(removals, records): (&Removals, &Records),
		opened: &mut Opened<'_>,
		rng: &mut impl CryptoRng,
	) -> Result<Removed, NodeError> {
		let wall_millis = opened.now;
		let mut removed = Removed {
			waiting: removals.waiting,
			more: removals.more,
			..Removed::default()
		};
		if removals.candidates.is_empty() {
			return Ok(removed);
		}
		let due = self.still_due(removals, wall_millis, &mut removed.waiting)?;
		let (by_original, due): (Vec<_>, Vec<_>) =
			due.into_iter().partition(|(candidate, in_place)| {
				*in_place
					&& removals.proven(candidate, true)
					&& (candidate.own > 0 || !removals.proven(candidate, false))
			});
		self.remove_due((removals, records), due, wall_millis, &mut removed, rng)?;
		let mut due = Vec::new();
		for (candidate, in_place) in by_original {
			let copy = [candidate.sealed];
			match self.open_all(candidate.space, (&copy, &candidate.content), opened)? {
				Holds::Yes => due.push((candidate, in_place)),
				Holds::No => {}
				Holds::Untold => removed.waiting += 1,
			}
		}
		let read: Vec<(&Candidate, bool)> = due.clone();
		self.remove_due((removals, records), due, wall_millis, &mut removed, rng)?;
		for (candidate, _) in read {
			self.forget_removed(candidate, &[candidate.sealed])?;
		}
		Ok(removed)
	}

	/// Opens sealed blobs of a space that their keys say to hold `content`, each unless this
	/// program read it before, until one does not: whether all hold it. A wrong key is
	/// dropped. A pass reads at most [`OPENED_AT_ONCE`], and none once it is told to stop.
	fn open_all(
		&mut self,
		space: SpaceId,
		(copies, content): (&[Hash], &Hash),
		opened: &mut Opened<'_>,
	) -> Result<Holds, NodeError> {
		if opened.bytes >= OPENED_AT_ONCE || (opened.stop)() {
			opened.more = true;
			return Ok(Holds::Untold);
		}
		for sealed in copies {
			let open = self.space(space)?;
			let ordinary = (open.stored.log().blob_key_as(sealed, false, &open.keys)?)
				.is_some_and(|key| key.content == *content);
			let claim = (sealed, content, !ordinary);
			let (holds, bytes) = self.blob_holds(space, claim, opened.now, opened.stop)?;
			opened.bytes = opened.bytes.saturating_add(bytes);
			if holds == Holds::No {
				opened.dropped.insert(space);
			}
			if holds != Holds::Yes {
				return Ok(holds);
			}
		}
		Ok(Holds::Yes)
	}

	/// Whether this replica's copies in the new space of the content that a move of its own
	/// left behind, to be purged there, hold that content: the others prove the same bytes,
	/// whatever they are.
	fn open_moved(
		&mut self,
		purge: &MovePurge,
		opened: &mut Opened<'_>,
	) -> Result<bool, NodeError> {
		for (space, sealed, content, _) in &purge.proofs {
			if self.open_all(*space, (&[*sealed], content), opened)? != Holds::Yes {
				return Ok(false);
			}
		}
		Ok(true)
	}

	/// Forgets what this program read of a candidate for removal, once it is gone.
	fn forget_removed(&self, candidate: &Candidate, read: &[Hash]) -> Result<(), NodeError> {
		let stored = &self.space(candidate.space)?.stored;
		if !stored.holds_sealed(&candidate.sealed) {
			self.forget_read(read);
		}
		Ok(())
	}

	/// Removes the copies of a pass that others of this replica stand for, once it opened them
	/// and found the content that their keys claim: a claim may come from an infected device,
	/// and the copy be the only one of something else. Of twins, it opens both: the smaller
	/// one, which stays, may be the one that a key calls what it is not. What packs give was
	/// read back from them before. A claim found wrong goes with its key.
	fn remove_doubled(
		&mut self,
		(removals, records): (&Removals, &Records),
		opened: &mut Opened<'_>,
		removed: &mut Removed,
		rng: &mut impl CryptoRng,
	) -> Result<(), NodeError> {
		let mut read = Vec::new();
		for candidate in &removals.candidates {
			let copies = match candidate.instead {
				Instead::Twin(smaller) => vec![smaller, candidate.sealed],
				Instead::Packs => vec![candidate.sealed],
				Instead::Others => continue,
			};
			match self.open_all(candidate.space, (&copies, &candidate.content), opened)? {
				Holds::Yes => read.push((candidate, copies)),
				Holds::No => {}
				Holds::Untold => removed.waiting += 1,
			}
		}
		// Reading took a while, in which another program may have purged a copy, or moved it
		// aside.
		let mut due = Vec::new();
		for (candidate, copies) in &read {
			let open = self.space(candidate.space)?;
			let mut stands = true;
			for sealed in copies {
				stands = stands
					&& open.stored.holds_sealed(sealed)
					&& (open.stored.log().opened_blob_key(sealed, &open.keys)?)
						.is_some_and(|key| !key.is_secret() && key.content == candidate.content);
			}
			if stands {
				due.push((*candidate, false));
			} else {
				removed.waiting += 1;
			}
		}
		let result = self.remove_due((removals, records), due, opened.now, removed, rng);
		for (candidate, copies) in read {
			self.forget_removed(candidate, &copies)?;
		}
		result
	}

	/// Removes the copies of a pass that are due, each with whether its policy keeps it in
	/// place, whose proofs, if they need any, stand: marked in `records` meanwhile.
	fn remove_due(
		&mut self,
		(removals, records): (&Removals, &Records),
		due: Vec<(&Candidate, bool)>,
		wall_millis: u64,
		removed: &mut Removed,
		rng: &mut impl CryptoRng,
	) -> Result<(), NodeError> {
		let all: Vec<Hash> = due.iter().map(|(candidate, _)| candidate.sealed).collect();
		if all.is_empty() {
			return Ok(());
		}
		let marked = records.begin_removing(&all, wall_millis)?;
		// Whether the proofs stand is asked last, just before the copies go, so that the
		// provers hold theirs still.
		let mut by_space: BTreeMap<SpaceId, Vec<&Candidate>> = BTreeMap::new();
		for (candidate, in_place) in due {
			if marked.contains(&candidate.sealed) && removals.proven(candidate, in_place) {
				by_space.entry(candidate.space).or_default().push(candidate);
			} else {
				removed.waiting += 1;
			}
		}
		let mut failed = None;
		let mut touched = Vec::new();
		for (space, candidates) in by_space {
			let picked = |spare: bool| -> Vec<Hash> {
				(candidates.iter())
					.filter(|candidate| (candidate.instead == Instead::Packs) == spare)
					.map(|candidate| candidate.sealed)
					.collect()
			};
			let mut gone = BTreeSet::new();
			for spare in [false, true] {
				let went = match self.spaces.get_mut(&space) {
					Some(open) if spare => {
						(open.stored).remove_spare_blobs(&open.keys, &picked(true))
					}
					Some(open) => open.stored.remove_sealed_blobs(&picked(false)),
					None => Err(nibkeep_store::StoreError::Io(io::Error::from(
						io::ErrorKind::NotFound,
					))),
				};
				match went {
					Ok(went) => gone.extend(went),
					Err(error) => {
						failed.get_or_insert(error);
					}
				}
			}
			for candidate in candidates {
				if !gone.contains(&candidate.sealed) {
					removed.waiting += 1;
				} else if candidate.instead == Instead::Packs {
					removed.packed += 1;
					removed.packed_bytes = removed.packed_bytes.saturating_add(candidate.size);
				} else {
					removed.copies += 1;
					removed.bytes = removed.bytes.saturating_add(candidate.size);
				}
			}
			if !gone.is_empty() {
				touched.push(space);
			}
		}
		// The marks go whatever happened, so that no blob stays unproved for others.
		let ended = records.end_removing(&all);
		for space in touched {
			// Its account says so now, rather than at a sync a minute later.
			self.accounts_refreshed.borrow_mut().remove(&space);
			let _ = self.refresh_account(space, wall_millis, rng);
		}
		ended?;
		match failed {
			Some(error) => Err(error.into()),
			None => Ok(()),
		}
	}

	/// The contents of this device's originals of a space, kept where they were found, that
	/// stand for copies where a policy keeps them in place: those of origins that recorded the
	/// content they found, unchanged by their size and modification time, and found holding
	/// it by a check since `since`; never a checkout, which NibKeep deletes and the person
	/// edits.
	fn own_originals(&self, space: SpaceId, since: u64) -> Result<BTreeSet<Hash>, NodeError> {
		let checks: BTreeMap<(String, Hash), (u64, bool)> = self
			.space(space)?
			.stored
			.place_checks()?
			.into_iter()
			.map(|check| ((check.path, check.content), (check.checked, check.held)))
			.collect();
		Ok(self
			.origin_places_here(space)?
			.into_iter()
			.filter(|place| place.untouched)
			.filter(|place| {
				checks
					.get(&(place.path.clone(), place.content))
					.is_some_and(|(checked, held)| *held && *checked >= since)
			})
			.map(|place| place.content)
			.collect())
	}

	/// The replicas reached on each disk of a space other than this replica's, whose keys
	/// `standing` gives, with what their latest accounts list there, and the backups plugged
	/// in here that hold the space; each disk marked as its marks stand.
	fn disks_of(
		&self,
		space: SpaceId,
		(reached, local, marks): Standing<'_>,
		originals: bool,
	) -> Result<OnDisks, NodeError> {
		let own_disk = self.own_disk(space);
		let mut disks = OnDisks::new();
		for (key, listed) in self.listed_by(space, reached, originals)? {
			if listed.disk != own_disk {
				disks.entry(listed.disk).or_default().push(OnDisk {
					key,
					sealed: listed.sealed,
					plain: listed.plain,
					marks: marks.get(&listed.disk).copied().unwrap_or_default(),
				});
			}
		}
		// The backups plugged in here that hold the space, each keeping what an archive node
		// keeps.
		let own = self.replica.signing.verifying_key();
		for here in local {
			if !here.spaces.contains(&space) {
				continue;
			}
			let disk = disk_id(space, Some(&here.disk), &own);
			if disk != own_disk {
				disks.entry(disk).or_default().push(OnDisk {
					key: here.prover,
					sealed: here.sealed.clone(),
					plain: Checked::new(),
					marks: DiskMarks {
						archive: true,
						away: here.away,
					},
				});
			}
		}
		// A disk is an archive node's, or away from home, only if all on it are, as counting
		// says.
		for on_disk in disks.values_mut() {
			let marks = DiskMarks {
				archive: on_disk.iter().all(|each| each.marks.archive),
				away: on_disk.iter().all(|each| each.marks.away),
			};
			for each in on_disk.iter_mut() {
				each.marks = marks;
			}
		}
		Ok(disks)
	}

	/// Those of `mailboxes`, which the person marked, whose marks stand in a space, as
	/// `standing` says by their provers, with what their accounts say that they keep there.
	fn mailboxes_there(
		&self,
		space: SpaceId,
		mailboxes: &[UsedMailbox],
		standing: &BTreeSet<(SpaceId, [u8; 32])>,
	) -> Result<Vec<MailboxThere>, NodeError> {
		let own_disk = self.own_disk(space);
		let mut there = Vec::new();
		for used in mailboxes {
			let disk = used.disk(space);
			if !used.logs.contains(&space)
				|| disk == own_disk
				|| !standing.contains(&(space, used.prover()))
			{
				continue;
			}
			if let Some(account) = self.mailbox_account(space, used)? {
				there.push(MailboxThere {
					prover: used.prover(),
					disk,
					sealed: account.blobs.into_iter().collect(),
				});
			}
		}
		Ok(there)
	}

	/// The backups plugged into this computer, found where `records` say they were last found
	/// or at their folders' paths on the drives mounted, each with what its folder says it
	/// holds in files of its own, with when each was last checked.
	fn backups_here(&self, records: &Records) -> Result<Vec<BackupHere>, NodeError> {
		let remembered = records
			.backup_folders()?
			.into_iter()
			.map(|(backup, found)| (backup, found.folder))
			.collect();
		let mut here = Vec::new();
		for (backup, folder) in self.find_backups(&remembered)? {
			// One being updated, or cut short while it was, stands for nothing until an update
			// has read it back; one that cannot be read now stands for nothing either, and the
			// pass goes on.
			let in_folder = crate::backup::InFileSystem::new(&folder);
			if crate::backup::marked_in_use(&in_folder) {
				continue;
			}
			let Ok(files) = crate::backup::blob_files_in(&in_folder) else {
				continue;
			};
			let record = crate::backup::read_record(&in_folder);
			let sealed: Checked = files
				.into_keys()
				.map(|sealed| (sealed, record.checks.get(&sealed).copied().unwrap_or(0)))
				.collect();
			here.push(BackupHere {
				prover: backup_prover(backup.id),
				disk: crate::backup::disk_name(&in_folder, backup.id),
				spaces: self.backup_spaces(&backup)?,
				away: backup.away,
				sealed,
				folder,
			});
		}
		Ok(here)
	}

	/// Adds to a pass a move of this replica's whose leftovers hold content: for each
	/// content, a sealed copy in the new space that this replica holds, or one of a pack that
	/// it reads the content from there, and replicas that the pass reaches on other disks, whose
	/// keys `standing` gives, whose accounts there list it, as many as make, with this replica's
	/// disk, the copies that the content `needs` there, archive nodes' among them only
	/// once this replica's device is one or a disk of the new space stands as one, and none away
	/// from home; with challenges for them. A move with a content that this replica holds in
	/// neither way in the new space, or that too few disks hold, waits.
	fn plan_move_purge(
		&self,
		removals: &mut Removals,
		(waiting, needs): (WaitingMove, &BTreeMap<Hash, Needs>),
		standing: Standing<'_>,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<(), NodeError> {
		let new_space = waiting.now_in;
		let own_archive = self.device_marks(self.info.device)?.role == DeviceRole::Archive;
		let archive_counts = own_archive || standing.2.values().any(|marks| marks.archive);
		let disks = self.disks_of(new_space, standing, false)?;
		let since = wall_millis.saturating_sub(COUNTS_FOR_MILLIS);
		let open = self.space(new_space)?;
		let stored = &open.stored;
		let log = stored.log();
		let mut proofs = Vec::new();
		let mut put = Vec::new();
		let mut asked = BTreeSet::new();
		for (content, secret) in waiting.contents {
			// Each with the content that it is to hold when opened: this one, or the pack.
			let keyed: Vec<Hash> = if secret {
				(log.secret_blob_keys(&content))
					.map(|(copy, _)| *copy)
					.collect()
			} else {
				let mut keyed = Vec::new();
				for (copy, _) in log.ordinary_blob_keys(&content, &open.keys)? {
					// Not one that another key counts for, as opening it tells of that key.
					let counts = log.blob_key_as(&copy, false, &open.keys)?;
					if counts.is_some_and(|key| key.content == content) && !keyed.contains(&copy) {
						keyed.push(copy);
					}
				}
				keyed
			};
			let mut copies: Vec<(Hash, Hash)> = (keyed.into_iter())
				.filter(|copy| stored.holds_sealed(copy))
				.map(|copy| (copy, content))
				.collect();
			if !secret {
				copies.extend(stored.packs_giving(&content)?);
			}
			let policy = needs.get(&content).copied().unwrap_or(Needs::FALLBACK);
			// This replica's copy is one of them; at least one other, so that another device
			// holds the new entity, as the purge always waited for.
			let others = Needs {
				copies: policy.copies.saturating_sub(1).max(1),
				away: 0,
				archived: if archive_counts {
					policy.archived.saturating_sub(u32::from(own_archive))
				} else {
					0
				},
				kept: policy.kept,
			};
			// Sealed copies alone, as an original kept in place holds no copy of the new space.
			let sealed_only = Needs {
				kept: Kept::Store,
				..others
			};
			let Some((sealed, holds, chosen)) = copies.iter().find_map(|(sealed, holds)| {
				let chosen = choose_disks((sealed, holds), (sealed_only, 0), &disks, since)?;
				Some((*sealed, *holds, chosen))
			}) else {
				return Ok(());
			};
			// One pack gives many versions, and proves as much for each as they need alike.
			if !asked.insert((sealed, sealed_only)) {
				continue;
			}
			let Some((size, mut file)) = stored.open_sealed_blob(&sealed)? else {
				return Ok(());
			};
			// Those chosen alone, as each must prove: the others make up for none.
			let provers: Vec<(Prover, DiskMarks)> =
				chosen.provers.into_iter().take(chosen.needed).collect();
			let Some(challenges) = challenges_for((sealed, size, &mut file), None, &provers, rng)
			else {
				return Ok(());
			};
			put.extend(challenges);
			proofs.push((
				new_space,
				sealed,
				holds,
				provers.into_iter().map(|(prover, _)| prover).collect(),
			));
		}
		for (prover, challenge, expected) in put {
			removals.ask(prover, new_space, challenge, expected);
		}
		removals.moves.push(MovePurge {
			space: waiting.space,
			entity: waiting.entity,
			now_in: new_space,
			proofs,
		});
		Ok(())
	}

	/// The copies of a pass that are still to go, as of `wall_millis`, but those that need no
	/// proofs: those that this replica still does not keep and whose policy the disks chosen,
	/// with this replica's original where it counts, still meet, each with whether the policy
	/// keeps it in place, so that originals proved count; `waiting` counts the others but those
	/// kept now. A mailbox stands for a copy only if one that proved it is still marked, as a sync
	/// of the pass may have brought that it is not.
	fn still_due<'r>(
		&self,
		removals: &'r Removals,
		wall_millis: u64,
		waiting: &mut usize,
	) -> Result<Vec<(&'r Candidate, bool)>, NodeError> {
		let plan = self.plan(wall_millis)?;
		let since = wall_millis.saturating_sub(COUNTS_FOR_MILLIS);
		let mut needs: BTreeMap<SpaceId, BTreeMap<Hash, Needs>> = BTreeMap::new();
		let mut originals: BTreeMap<SpaceId, BTreeSet<Hash>> = BTreeMap::new();
		let mut kept_back = Vec::new();
		let counting: BTreeMap<[u8; 32], UsedMailbox> =
			if (removals.candidates.iter()).all(|candidate| candidate.mailboxes.is_empty()) {
				BTreeMap::new()
			} else {
				let marked = self.mailboxes_marked()?.into_iter();
				marked.map(|used| (used.prover(), used)).collect()
			};
		for candidate in &removals.candidates {
			// What a copy here stands for goes whatever the replica keeps, once it was opened.
			if candidate.instead != Instead::Others {
				continue;
			}
			// One that the replica keeps now, as a sync brought a pin, stays and waits for
			// nothing.
			if plan
				.get(&candidate.space)
				.is_none_or(|keeps| keeps.keeps(&candidate.content))
			{
				continue;
			}
			if let Entry::Vacant(entry) = needs.entry(candidate.space) {
				let of_space = removals
					.candidates
					.iter()
					.filter(|of| of.space == candidate.space && of.instead == Instead::Others)
					.map(|of| of.content);
				entry.insert(self.needs_of_contents(candidate.space, of_space)?);
			}
			let keeps = plan.get(&candidate.space).unwrap_or(&Keeps::All);
			let now_needs = needs
				.get(&candidate.space)
				.map_or(Needs::FALLBACK, |needs| {
					needs_of(needs, &candidate.content, keeps)
				});
			let in_place = now_needs.kept == Kept::InPlace;
			// An original here counts while the policy keeps the content in place, and it is
			// unchanged and checked still.
			let own = if in_place && candidate.own > 0 {
				if let Entry::Vacant(entry) = originals.entry(candidate.space) {
					entry.insert(self.own_originals(candidate.space, since)?);
				}
				usize::from(
					originals
						.get(&candidate.space)
						.is_some_and(|here| here.contains(&candidate.content)),
				)
			} else {
				0
			};
			let mailbox = usize::from(
				*keeps != Keeps::Nothing
					&& (removals.proved_by(candidate)).any(|prover| {
						(counting.get(prover))
							.is_some_and(|used| used.logs.contains(&candidate.space))
					}),
			);
			let met = now_needs.away as usize <= candidate.away + mailbox
				&& candidate.needed + own + mailbox >= now_needs.copies.max(1) as usize;
			if met {
				kept_back.push((candidate, in_place));
			} else {
				*waiting += 1;
			}
		}
		Ok(kept_back)
	}

	/// The sealed blobs of a space that this replica holds and does not keep, with their
	/// contents: ordinary ones, whose contents all their keys tell alike, or any where it keeps
	/// nothing of the space, and that no other space of the replica keeps a key for. Those of
	/// `apart` go another way.
	fn unkept(
		&self,
		space: SpaceId,
		keeps: &Keeps,
		apart: &BTreeSet<Hash>,
	) -> Result<Vec<(Hash, Hash)>, NodeError> {
		let open = self.space(space)?;
		let stored = &open.stored;
		// Of a blob with keys of both kinds, the secret one, which comes last.
		let opened: BTreeMap<Hash, BlobKey> = stored.opened_blob_keys()?.into_iter().collect();
		// A space that this device drops keeps no blob, a secret one neither: one whose
		// content cannot be read here, as while the secrets are locked, stands for its content
		// by its sealed hash, and needs one copy elsewhere, as every replica keeps it.
		let nothing = *keeps == Keeps::Nothing;
		let mut unkept: Vec<(Hash, Hash)> = stored
			.sealed_blobs()?
			.into_iter()
			.filter_map(|sealed| match opened.get(&sealed) {
				Some(key) if nothing || !key.is_secret() => {
					(!keeps.keeps(&key.content)).then_some((sealed, key.content))
				}
				Some(_) => None,
				None => nothing.then_some((sealed, sealed)),
			})
			.collect();
		if !nothing {
			let mut told = Vec::with_capacity(unkept.len());
			for (sealed, content) in unkept {
				let said = stored.log().said_of_blob(&sealed, &open.keys)?;
				if matches!(said, SaidOfBlob::One(_)) {
					told.push((sealed, content));
				}
			}
			unkept = told;
		}
		if unkept.is_empty() {
			return Ok(unkept);
		}
		let sealed: Vec<Hash> = unkept.iter().map(|(sealed, _)| *sealed).collect();
		let elsewhere = stored.keyed_elsewhere(&sealed);
		Ok(unkept
			.into_iter()
			.filter(|(sealed, _)| !elsewhere.contains(sealed) && !apart.contains(sealed))
			.collect())
	}

	/// The sealed blobs of a space that this replica holds and that only versions need which it
	/// reads from packs, with their contents: none of its twins, nor one that another space of
	/// the replica keeps a key for.
	fn spare_blobs(
		&self,
		space: SpaceId,
		twins: &[(Hash, Hash, Hash)],
	) -> Result<Vec<(Hash, Hash)>, NodeError> {
		let open = self.space(space)?;
		let mut blobs = open.stored.packs(&open.keys).spare()?.blobs;
		for (sealed, _, _) in twins {
			blobs.remove(sealed);
		}
		let sealed: Vec<Hash> = blobs.keys().copied().collect();
		let elsewhere = open.stored.keyed_elsewhere(&sealed);
		blobs.retain(|sealed, _| !elsewhere.contains(sealed));
		Ok(blobs.into_iter().collect())
	}

	/// The sealed blobs of a space that this replica holds beside another ordinary sealed
	/// copy of the same content, of the space too, with a smaller sealed hash: each with its
	/// content and the smallest such copy, as their keys claim, which only opening them
	/// shows ([`Library::remove_proven`]). One that another space of the replica keeps a key
	/// for is left out, as that space may lack the smaller copy's key.
	fn twins(&self, space: SpaceId) -> Result<Vec<(Hash, Hash, Hash)>, NodeError> {
		let open = self.space(space)?;
		let stored = &open.stored;
		let mut twins = Vec::new();
		// New text of versions is not among them: a purge of one version destroys the keys of
		// its new text alone, so each copy of that is a version's own.
		for (content, sealed) in stored.log().contents_sealed_twice(&open.keys)? {
			let mut held = (sealed.into_iter()).filter(|sealed| stored.holds_sealed(sealed));
			if let Some(smallest) = held.next() {
				twins.extend(held.map(|sealed| (sealed, content, smallest)));
			}
		}
		if twins.is_empty() {
			return Ok(twins);
		}
		twins.sort_unstable();
		let sealed: Vec<Hash> = twins.iter().map(|(sealed, _, _)| *sealed).collect();
		let elsewhere = stored.keyed_elsewhere(&sealed);
		Ok(twins
			.into_iter()
			.filter(|(sealed, _, _)| !elsewhere.contains(sealed))
			.collect())
	}

	/// How many of the sealed blobs of a space that this replica holds, and that no other
	/// space of it keeps a key for, other disks' accounts, as `copies` gives them, show
	/// fewer copies of than they need where this replica keeps nothing of the space, as
	/// [`Library::drop_space`] counts them: those a drop could never remove. A content that a
	/// policy keeps in place is left to the check of files, as originals stand for it.
	pub(crate) fn blobs_short_elsewhere(
		&self,
		space: SpaceId,
		copies: &super::accounts::Copies,
	) -> Result<usize, NodeError> {
		let unkept = self.unkept(space, &Keeps::Nothing, &BTreeSet::new())?;
		if unkept.is_empty() {
			return Ok(0);
		}
		let contents = unkept.iter().map(|(_, content)| *content);
		let needs = self.needs_of_contents(space, contents)?;
		let mut short = 0;
		for (sealed, content) in unkept {
			let needs = needs_of(&needs, &content, &Keeps::Nothing);
			if needs.kept == Kept::InPlace {
				continue;
			}
			let (mut disks, _) = copies.holding(&[vec![sealed]], (&[], None));
			disks.remove(&super::accounts::Copies::OWN);
			let (away, archived) = copies.marked(&disks);
			short += usize::from(needs.lacks(disks.len(), away, archived).any());
		}
		Ok(short)
	}

	/// What the copies of each of these contents of a space need, of those that a file holds or
	/// held, deleted or not, that are new text of a version that one does, or a pack of its
	/// versions: the strictest of the policies chosen for those files. A sealed copy that another
	/// version of the file is read from is kept in the store, as no original stands for it.
	fn needs_of_contents(
		&self,
		space: SpaceId,
		contents: impl IntoIterator<Item = Hash>,
	) -> Result<BTreeMap<Hash, Needs>, NodeError> {
		self.needs_by(space, &self.read_policies(space)?, contents)
	}

	/// What the copies of each of these contents of a space need by `policies`, as
	/// [`Library::needs_of_contents`] says.
	fn needs_by(
		&self,
		space: SpaceId,
		policies: &Policies,
		contents: impl IntoIterator<Item = Hash>,
	) -> Result<BTreeMap<Hash, Needs>, NodeError> {
		let open = self.space(space)?;
		let state = open.stored.log().state();
		let mut needs: BTreeMap<Hash, Needs> = BTreeMap::new();
		let mut files: BTreeMap<EntityId, Option<Needs>> = BTreeMap::new();
		let log = open.stored.log();
		for content in contents {
			if needs.contains_key(&content) {
				continue;
			}
			let mut strictest: Option<Needs> = None;
			let mut stating = state.storage().holding(&content)?;
			let mut is_read_from = false;
			for (_, text) in log.text_keys(&content, &open.keys)? {
				if let Some(version) = text.version() {
					is_read_from = true;
					stating.extend(state.storage().holding(&version)?);
				}
			}
			for recorded in stating {
				if recorded.statement.field == PACK {
					is_read_from = true;
				} else if recorded.statement.field != CONTENT {
					continue;
				}
				let file = state.canonical(recorded.statement.entity)?;
				let chosen = match files.entry(file) {
					Entry::Occupied(known) => *known.get(),
					Entry::Vacant(entry) => {
						let is_file = state.types(file)?.contains(&FILE);
						*entry.insert(if is_file {
							let own = own_choices(state, file)?;
							Some(policies.choose(&own, &facts_of(state, file)?).needs)
						} else {
							None
						})
					}
				};
				is_read_from = is_read_from
					|| (chosen.is_some_and(|needs| needs.kept == Kept::InPlace)
						&& self
							.named_by_file(space, &state.merged(file)?)?
							.contains(&content));
				strictest = match (strictest, chosen) {
					(Some(one), Some(other)) => Some(one.strictest(other)),
					(one, other) => one.or(other),
				};
			}
			if let Some(strictest) = strictest.as_mut().filter(|_| is_read_from) {
				strictest.kept = Kept::Store;
			}
			needs.extend(strictest.map(|strictest| (content, strictest)));
		}
		Ok(needs)
	}
}
