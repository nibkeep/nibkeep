//! Mailboxes as counted copies: the mark in the personal space that says a mailbox of the
//! person's is kept away from home, without which it counts as no copy; and the account of what
//! each such mailbox keeps, which its person's devices write as they write a backup's, from
//! what its relay tells
//! ([technical design: where the copies are]).
//!
//! [technical design: where the copies are]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#96-where-the-copies-are

use std::collections::{BTreeMap, BTreeSet};

use nibkeep_base::{ChangeId, EntityId, Hash, MailboxId, SpaceId};
use nibkeep_crypto::rand_core::CryptoRng;
use nibkeep_governance::AWAY;
use nibkeep_log::{BackupHead, PageKind};
use nibkeep_model::{FieldDef, TypeDef, TypeName, Value, ValueKind, fields};

use super::Library;
use super::accounts::{BackupAccount, disk_id};
use super::mailboxes::UsedMailbox;
use crate::NodeError;

/// The type of the marks of mailboxes, in the personal space.
pub(crate) const COUNTED_MAILBOX: TypeName = TypeName::from_static("org.nibkeep.counted-mailbox");

/// What the ID of a mailbox's mark is derived from, with the personal space, the relay and the
/// mailbox.
const MARK_CONTEXT: &str = "nibkeep 2027-01 counted mailbox";

/// What the ID that the pages about a mailbox name is derived from, with the relay and the
/// mailbox.
const ACCOUNT_CONTEXT: &str = "nibkeep 2027-01 mailbox account";

/// How old a check that an account tells of may be before the account is written anew with a
/// later one: 6 weeks, in milliseconds. The relay reads each file every 4 weeks, and a copy
/// counts for 8 after its check, so that an account says a copy's check in time, and is written
/// every few weeks rather than at each check.
const TELL_AGAIN: u64 = 42 * 86_400_000;

/// How many mailboxes that a space is not synced with one of its replicas may speak for there.
const OTHER_MAILBOXES_PER_REPLICA: usize = 8;

/// Which of the changes that a replica holds of a log a mailbox holds too, as a sync just told.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum HoldsChanges {
	/// All that it held as the sync began, whose heads these are: the replica may have made some
	/// since, as it lists a device that asked.
	All(Vec<ChangeId>),
	/// At least those that it held before, as the sync moved some, or only took the log.
	AsBefore,
	/// None that count, as the mailbox takes nothing for the log, such as once its plan ended.
	None,
}

/// What a relay says a mailbox keeps for good of a log.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Inventoried {
	/// How many of its copies the relay found damaged, as an account says.
	pub(crate) damaged: u64,
	/// How many of those it lacks still.
	pub(crate) unrepaired: u64,
	/// The sealed blobs, with when the relay last read each in full.
	pub(crate) blobs: BTreeMap<Hash, u64>,
}

/// The definition of the type of marks, which NibKeep defines in code.
pub(crate) fn types() -> [TypeDef; 1] {
	[TypeDef::new(COUNTED_MAILBOX, 1)
		.with_field(AWAY, FieldDef::new(ValueKind::Boolean).last_writer_wins())]
}

/// The ID that the pages about a mailbox on a relay name, as those about a backup name its
/// record: a UUID of version 8, which no record of a backup has, so that a replica tells the
/// two apart.
fn account_id(relay: &[u8; 32], mailbox: MailboxId) -> EntityId {
	let material = [relay.as_slice(), mailbox.as_bytes()].concat();
	let key = blake3::derive_key(ACCOUNT_CONTEXT, &material);
	let mut id = [0; 16];
	id.copy_from_slice(&key[..16]);
	id[6] = (id[6] & 0x0f) | 0x80;
	id[8] = (id[8] & 0x3f) | 0x80;
	EntityId::from_bytes(id)
}

/// Whether pages that name `about` are about a mailbox, and not a backup.
pub(crate) fn is_of_a_mailbox(about: EntityId) -> bool {
	about.as_bytes()[6] >> 4 == 8
}

/// The blobs as an account is to tell them: as `found`, but for each page, as the one `told`
/// before tells the same blobs, and no check in it is so old that a later one is to be told, as
/// it was told.
fn told_again(
	found: BTreeMap<Hash, u64>,
	told: &BTreeMap<Hash, u64>,
	now: u64,
) -> BTreeMap<Hash, u64> {
	let by_page = |blobs: &BTreeMap<Hash, u64>| {
		let mut pages: BTreeMap<u8, Vec<(Hash, u64)>> = BTreeMap::new();
		for (sealed, checked) in blobs {
			let page = pages.entry(sealed.digest()[0]).or_default();
			page.push((*sealed, *checked));
		}
		pages
	};
	let before = by_page(told);
	let mut blobs = found;
	for (page, found) in by_page(&blobs) {
		let Some(told) = before.get(&page).filter(|told| told.len() == found.len()) else {
			continue;
		};
		let fresh = told.iter().zip(&found).all(|(told, found)| {
			let recent = told.1.saturating_add(TELL_AGAIN) > now;
			// A later check than the relay tells of is corrected at once.
			told.0 == found.0 && (told.1 == found.1 || (told.1 < found.1 && recent))
		});
		if fresh {
			blobs.extend(told.iter().copied());
		}
	}
	blobs
}

impl UsedMailbox {
	/// The ID that the pages about the mailbox name.
	pub(crate) fn account_id(&self) -> EntityId {
		account_id(&self.relay, self.mailbox)
	}

	/// The ID, in a space, of the disk that the mailbox counts as: its relay's, so that two
	/// mailboxes on one relay are one disk.
	pub(crate) fn disk(&self, space: SpaceId) -> Hash {
		let name = [b"relay\0".as_slice(), &self.relay].concat();
		// The replica's key names a disk that nothing else does, and so no matter here.
		disk_id(
			space,
			Some(&name),
			nibkeep_crypto::KeyId::from_bytes([0; 32]),
		)
	}

	/// The key that stands for the mailbox among the provers of a pass of removals: no
	/// replica's, as it is derived.
	pub(crate) fn prover(&self) -> [u8; 32] {
		let mut hasher = blake3::Hasher::new_derive_key("nibkeep 2027-01 mailbox prover");
		hasher.update(&self.relay).update(self.mailbox.as_bytes());
		*hasher.finalize().as_bytes()
	}
}

impl Library {
	/// The ID of the mark of one of the person's mailboxes.
	fn mailbox_mark(&self, mailbox: &UsedMailbox) -> EntityId {
		let material = [
			self.info.personal.as_bytes().as_slice(),
			&mailbox.relay,
			mailbox.mailbox.as_bytes(),
		]
		.concat();
		EntityId::derived(MARK_CONTEXT, &material)
	}

	/// Whether `mailbox` counts as a copy: it is the person's own, and they marked it as kept
	/// away from home ([`Library::count_mailbox`]). A mark merged with another entity marks
	/// nothing, so that none of another's statements counts as the mailbox's.
	///
	/// # Errors
	///
	/// Returns an error if the personal space cannot be read.
	pub fn mailbox_counts(&self, mailbox: &UsedMailbox) -> Result<bool, NodeError> {
		Ok(mailbox.own && self.marked_away(mailbox)? && !self.mark_merged(mailbox)?)
	}

	/// Whether the mark of one of the person's mailboxes says that it is kept away from home.
	fn marked_away(&self, mailbox: &UsedMailbox) -> Result<bool, NodeError> {
		let state = self.space(self.info.personal)?.stored.log().state();
		let away = state.last_written(self.mailbox_mark(mailbox), &AWAY)?;
		Ok(away.is_some_and(|statement| statement.value == Value::Boolean(true)))
	}

	/// When the person last marked one of their mailboxes, or took the mark back, if ever.
	pub(crate) fn mailbox_marked_at(
		&self,
		mailbox: &UsedMailbox,
	) -> Result<Option<u64>, NodeError> {
		let state = self.space(self.info.personal)?.stored.log().state();
		let marks = state.current_recorded(self.mailbox_mark(mailbox), &AWAY)?;
		Ok(marks.iter().map(|mark| mark.at.millis()).max())
	}

	/// Whether the mark of one of the person's mailboxes was merged with another entity.
	fn mark_merged(&self, mailbox: &UsedMailbox) -> Result<bool, NodeError> {
		let mark = self.mailbox_mark(mailbox);
		let state = self.space(self.info.personal)?.stored.log().state();
		Ok(!state.merged(mark)?.into_iter().eq([mark]))
	}

	/// Marks one of the person's mailboxes, in the personal space, as kept away from home, so
	/// that the files that it keeps for good count as copies there, or as not: a mailbox that
	/// is not marked counts as no copy. The mark is of the mailbox on its relay, and does not
	/// go with it to another.
	///
	/// # Errors
	///
	/// Returns [`NodeError::WhichMailbox`] if the mailbox is not the person's own, or its mark
	/// was merged with another entity and so would mark nothing, [`NodeError::AiAgentMayNot`] for an AI
	/// agent's replica, and another error if the change cannot be saved.
	pub fn count_mailbox(
		&mut self,
		mailbox: &UsedMailbox,
		away: bool,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<(), NodeError> {
		if self.is_ai_agent()? {
			return Err(NodeError::AiAgentMayNot("mark a mailbox"));
		}
		if !mailbox.own {
			return Err(NodeError::WhichMailbox(format!(
				"{} is no mailbox of yours",
				mailbox.mailbox
			)));
		}
		if away && self.mark_merged(mailbox)? {
			return Err(NodeError::WhichMailbox(format!(
				"the mark of {} was merged with another entity, so that it would count for nothing: undo that merge first",
				mailbox.mailbox
			)));
		}
		if !away {
			// At once, as the relay may never be reached again, and the members of its other
			// spaces know the mailbox only by these.
			self.withdraw_accounts(mailbox, wall_millis, rng)?;
		}
		if self.marked_away(mailbox)? == away {
			return Ok(());
		}
		let personal = self.info.personal;
		let mark = self.mailbox_mark(mailbox);
		let mut values = vec![(AWAY, Value::Boolean(away))];
		let state = self.space(personal)?.stored.log().state();
		if !state.types(mark)?.contains(&COUNTED_MAILBOX) {
			values.push((fields::TYPE, Value::Text(COUNTED_MAILBOX.to_string())));
		}
		let operations = self.replacing(personal, mark, values, rng)?;
		self.commit(personal, operations, wall_millis, rng)
	}

	/// The person's mailboxes that they marked as kept away from home.
	pub(crate) fn mailboxes_marked(&self) -> Result<Vec<UsedMailbox>, NodeError> {
		let mut marked = Vec::new();
		for used in self.mailboxes_in_use()? {
			if self.mailbox_counts(&used)? {
				marked.push(used);
			}
		}
		Ok(marked)
	}

	/// The mailboxes that this replica syncs `space` with that may count as copies of it: the
	/// person's own that they marked, and other members', whose own devices' accounts tell of
	/// their marks.
	pub(crate) fn mailboxes_counting(&self, space: SpaceId) -> Result<Vec<UsedMailbox>, NodeError> {
		let mut counting = Vec::new();
		for used in self.mailboxes_in_use()? {
			if used.logs.contains(&space) && (!used.own || self.mailbox_counts(&used)?) {
				counting.push(used);
			}
		}
		Ok(counting)
	}

	/// Whether this replica takes a page about the mailbox that pages name as `about` from one
	/// of a space's replicas, which already speaks for the mailboxes `spoken_for` there: of each
	/// that it syncs the space with, and of [`OTHER_MAILBOXES_PER_REPLICA`] others, which count
	/// for nothing. Those are mostly mailboxes that the space named until lately, or that this
	/// replica does not hear of yet; refused, their pages would come again at each sync.
	pub(crate) fn takes_pages_about(
		&self,
		space: SpaceId,
		about: EntityId,
		spoken_for: impl Iterator<Item = EntityId>,
	) -> Result<bool, NodeError> {
		let used: BTreeSet<EntityId> = (self.mailboxes_in_use()?.iter())
			.filter(|used| used.logs.contains(&space))
			.map(UsedMailbox::account_id)
			.collect();
		let others = spoken_for.filter(|about| !used.contains(about)).count();
		Ok(used.contains(&about) || others < OTHER_MAILBOXES_PER_REPLICA)
	}

	/// The account of a mailbox in a space that counts: of the person's own mailbox, as one of
	/// its owner devices says, which alone hear of it from its relay as such, and of another
	/// member's, as any replica of the space.
	pub(crate) fn mailbox_account(
		&self,
		space: SpaceId,
		mailbox: &UsedMailbox,
	) -> Result<Option<BackupAccount>, NodeError> {
		self.account_of_mailbox((space, mailbox), |_| true)
	}

	/// The head alone of [`Library::mailbox_account`], which tells whether the mailbox counts:
	/// its blobs may fill many pages.
	pub(crate) fn mailbox_told(
		&self,
		space: SpaceId,
		mailbox: &UsedMailbox,
	) -> Result<Option<BackupHead>, NodeError> {
		let head = PageKind::Head.number();
		let told = self.account_of_mailbox((space, mailbox), |page| page == head)?;
		Ok(told.map(|account| account.head))
	}

	/// The account of a mailbox by those of its pages whose numbers `reads` picks.
	fn account_of_mailbox(
		&self,
		(space, mailbox): (SpaceId, &UsedMailbox),
		reads: impl Fn(u16) -> bool,
	) -> Result<Option<BackupAccount>, NodeError> {
		let id = mailbox.account_id();
		// Found by their IDs, as a space may hold many pages of its backups.
		let stored = &self.space(space)?.stored;
		let mut found = stored.backup_account_page_ids()?;
		found.retain(|page| page.backup == Some(*id.as_bytes()) && reads(page.page));
		if found.is_empty() {
			return Ok(None);
		}
		if mailbox.own {
			let owners: BTreeSet<[u8; 32]> = (self.owner_devices()?.into_iter())
				.map(|key| *key.as_bytes())
				.collect();
			found.retain(|page| owners.contains(&page.author));
		}
		let mut pages = Vec::new();
		for page in found {
			if let Some(bytes) = stored.account_page(&page.id)? {
				pages.push(page.with(bytes));
			}
		}
		Ok(self.accounts_told_by(space, pages)?.remove(&id))
	}

	/// Writes the account of one of the person's mailboxes in a space, of what its relay
	/// `found` there, if it tells something else than the one that counts: of the blobs found,
	/// those whose keys the space holds, each checked at `wall_millis` at the latest, as a
	/// relay may say anything. `holds` says which changes the mailbox holds. Returns how many
	/// pages it issued.
	pub(crate) fn account_mailbox(
		&mut self,
		(space, mailbox): (SpaceId, &UsedMailbox),
		(found, holds): (Inventoried, HoldsChanges),
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<usize, NodeError> {
		if !self.counts_in(space, self.own_key_id())? {
			return Ok(0);
		}
		let before = self.mailbox_account(space, mailbox)?;
		let heads: Vec<ChangeId> = match (holds, &before) {
			(HoldsChanges::All(heads), _) => heads,
			(HoldsChanges::AsBefore, Some(before)) => before.head.heads.clone(),
			(HoldsChanges::AsBefore, None) | (HoldsChanges::None, _) => Vec::new(),
		};
		let told: BTreeMap<Hash, u64> = (before.iter())
			.flat_map(|before| before.blobs.iter().copied())
			.collect();
		let blobs = (found.blobs.into_iter())
			.map(|(sealed, checked)| (sealed, checked.min(wall_millis)))
			.collect();
		let blobs = told_again(blobs, &told, wall_millis);
		let head = BackupHead {
			disk: mailbox.disk(space),
			away: true,
			heads,
			damaged: found.damaged,
			unrepaired: found.unrepaired,
			update: before.as_ref().map_or(0, |before| before.head.update),
			waits: 0,
		};
		if let Some(before) = &before
			&& before.head == head
			&& told == blobs
		{
			return Ok(0);
		}
		self.tell_of_mailbox((space, mailbox), (head, &blobs), wall_millis, rng)
	}

	/// Writes that one of the person's mailboxes holds nothing of a space, if an account says
	/// that it holds something: the person marks it no longer, or the space no longer names it.
	/// Returns how many pages it issued.
	pub(crate) fn account_no_mailbox(
		&mut self,
		(space, mailbox): (SpaceId, &UsedMailbox),
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<usize, NodeError> {
		let Some(before) = self.mailbox_told(space, mailbox)? else {
			return Ok(0);
		};
		if !before.away || !self.counts_in(space, self.own_key_id())? {
			return Ok(0);
		}
		let head = BackupHead {
			disk: mailbox.disk(space),
			away: false,
			heads: Vec::new(),
			damaged: 0,
			unrepaired: 0,
			update: before.update,
			waits: 0,
		};
		self.tell_of_mailbox((space, mailbox), (head, &BTreeMap::new()), wall_millis, rng)
	}

	/// Writes in each log that this replica syncs with one of the person's mailboxes that it
	/// holds nothing there, as [`Library::account_no_mailbox`] does.
	pub(crate) fn withdraw_accounts(
		&mut self,
		mailbox: &UsedMailbox,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<(), NodeError> {
		for log in &mailbox.logs {
			self.account_no_mailbox((*log, mailbox), wall_millis, rng)?;
		}
		Ok(())
	}

	/// Issues the pages of an account of a mailbox, as the one that counts from now on.
	fn tell_of_mailbox(
		&mut self,
		(space, mailbox): (SpaceId, &UsedMailbox),
		(mut head, blobs): (BackupHead, &BTreeMap<Hash, u64>),
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<usize, NodeError> {
		head.update = head.update.saturating_add(1);
		self.issue_backup_account(space, mailbox.account_id(), (head, blobs), wall_millis, rng)
	}

	/// The sealed blobs of a space whose keys this replica holds, whether it can read them now
	/// or not, as while the secrets are locked.
	pub(crate) fn keyed_blobs(&self, space: SpaceId) -> Result<BTreeSet<Hash>, NodeError> {
		let keyed = self.space(space)?.stored.log().keyed_blobs()?;
		Ok(keyed.into_iter().collect())
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	const DAY: u64 = 86_400_000;

	#[test]
	fn pages_about_a_mailbox_name_an_id_that_no_backup_has() {
		let id = account_id(&[7; 32], MailboxId::from_bytes([1; 16]));
		assert!(is_of_a_mailbox(id));
		assert_ne!(id, account_id(&[8; 32], MailboxId::from_bytes([1; 16])));
		assert!(!is_of_a_mailbox(EntityId::derived("nibkeep test", b"a")));
	}

	#[test]
	fn an_account_says_a_check_again_only_once_the_one_it_told_is_old() {
		let hash = |page: u8, n: u8| {
			let mut multihash = vec![0x1e, 32, page];
			multihash.resize(34, n);
			Hash::from_multihash(&multihash).expect("a hash")
		};
		let (a, b, other) = (hash(1, 1), hash(1, 2), hash(2, 1));
		let now = 100 * DAY;
		let told = BTreeMap::from([(a, now - 20 * DAY), (b, now - 41 * DAY), (other, 0)]);
		let found = BTreeMap::from([(a, now), (b, now), (other, now)]);
		// Every check told on the first page is recent enough; the one on the second is not.
		let again = told_again(found.clone(), &told, now);
		assert_eq!(again[&a], now - 20 * DAY);
		assert_eq!(again[&b], now - 41 * DAY);
		assert_eq!(again[&other], now);
		// A day later the page is told whole, so that its next time is weeks away.
		let again = told_again(found.clone(), &told, now + DAY);
		assert_eq!((again[&a], again[&b]), (now, now));
		// And at once when a blob came or went, or was told a later check than the relay knows.
		let fewer = BTreeMap::from([(a, now)]);
		assert_eq!(told_again(fewer.clone(), &told, now), fewer);
		let future = BTreeMap::from([(a, now + DAY), (b, now), (other, now)]);
		assert_eq!(told_again(found.clone(), &future, now), found);
	}
}
