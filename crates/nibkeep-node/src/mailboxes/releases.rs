//! Releasing what packs of files' versions replaced in a mailbox, and judging such orders
//! ([Sync, section 8](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/sync.md#8-mailboxes)):
//! after the sync, as that may bring the pack that an order goes by, and tells which packs the
//! mailbox holds.

use std::collections::{BTreeMap, BTreeSet};

use nibkeep_base::{Hash, SpaceId, StatementId};
use nibkeep_log::ChangeId;
use nibkeep_sync::Transport;
use nibkeep_sync::mailbox::{MOST_ASKED, MOST_IN_ORDER, MailboxSession, MailboxState, Order};

use super::MailboxUpkeep;
use crate::library::mailboxes::UsedMailbox;
use crate::library::releases::Replaced;
use crate::role::{Judged, PackThere, Records};
use crate::{Library, NodeError};

/// How many orders a mailbox has, open or stopped, once a replica orders no more releases: of
/// the 64 that one takes, so that purges find room.
const MOST_BESIDE_RELEASES: usize = 32;

const DAY: u64 = 86_400_000;

/// How long before an order is due a replica that agreed with it judges it anew as soon as the
/// log got changes, and not once a day.
const NEAR: u64 = 2 * DAY;

/// How long after an order to release something a replica orders it again, if nothing needs it
/// still: another device may have sent it once the order was carried out. By then the relay
/// waited 30 days, and kept a file as a temporary one for 30 more.
const AGAIN: u64 = 90 * DAY;

/// The same where the mailbox held nothing of what the order named, as before the other devices
/// sent it what they hold.
const AGAIN_IF_LACKING: u64 = 7 * DAY;

/// A purge whose order waits until the mailbox holds packs, each by its sealed copies.
#[derive(Debug)]
pub(super) struct PurgeWaits {
	pub(super) log: SpaceId,
	pub(super) change: ChangeId,
	pub(super) packs: Vec<BTreeSet<Hash>>,
}

/// The packs that a sync with a mailbox offers it, whether or not it asks for them, to learn
/// whether it holds them.
#[derive(Debug, Default)]
pub(super) struct Offered {
	/// Those that replaced recipes and blobs there, of each log, by the statements that refer to
	/// them.
	packs: BTreeMap<SpaceId, BTreeMap<StatementId, Hash>>,
	/// The purges whose orders wait for packs.
	pub(super) purges: Vec<PurgeWaits>,
	/// Which of them all the mailbox holds, as the sync told.
	pub(super) there: BTreeMap<SpaceId, BTreeSet<Hash>>,
	/// Whether the replica refused something that the sync brought, as its disk is full.
	pub(super) lacks_some: bool,
	/// Whether the relay tells what the mailbox keeps, for its copies to count.
	pub(super) counts: bool,
	/// Whether the relay destroys at once what an order lets go, as its operator set no wait
	/// time, so that nothing there counts.
	pub(super) no_wait: bool,
	/// The logs in which the mailbox takes what the replica sends.
	pub(super) takes: BTreeSet<SpaceId>,
	/// The replica's heads, as the sync began, of each log that it gives the mailbox and in which
	/// the sync moved no change either way, so that the mailbox holds them and all that they build
	/// on; as an owner device, where the relay tells what the mailbox keeps.
	pub(super) heads: BTreeMap<SpaceId, Vec<ChangeId>>,
}

impl Offered {
	/// Finds the packs that the mailbox is to keep and that `records` do not say it holds, or was
	/// ordered to release.
	/// `kept` gives, of each log, how long the files are that it keeps, and which packs it keeps
	/// whatever their size.
	pub(super) fn packs(
		&mut self,
		library: &Library,
		(used, kept): (&UsedMailbox, &BTreeMap<SpaceId, (u64, BTreeSet<Hash>)>),
		records: &Records,
	) -> Result<(), NodeError> {
		for (&log, (most, short)) in kept {
			let there = records.packs_there((used.mailbox, log))?;
			let mut packs = library.packs_to_offer(log, (*most, short), &there)?;
			// One that another pack replaced there is to go.
			let mut going = Vec::new();
			for (statement, sealed) in &packs {
				if (records.released_until((used.mailbox, log), sealed)?).is_some() {
					going.push(*statement);
				}
			}
			for statement in going {
				packs.remove(&statement);
			}
			if !packs.is_empty() {
				self.packs.insert(log, packs);
			}
		}
		Ok(())
	}

	/// All of them, of each log.
	pub(super) fn sealed(&self) -> BTreeMap<SpaceId, BTreeSet<Hash>> {
		let mut sealed: BTreeMap<SpaceId, BTreeSet<Hash>> = BTreeMap::new();
		for (log, packs) in &self.packs {
			sealed.entry(*log).or_default().extend(packs.values());
		}
		for purge in &self.purges {
			(sealed.entry(purge.log).or_default()).extend(purge.packs.iter().flatten());
		}
		sealed
	}

	fn holds(&self, log: SpaceId, sealed: &Hash) -> bool {
		(self.there.get(&log)).is_some_and(|there| there.contains(sealed))
	}
}

/// What an order releases: the changes whose recipes go, by their hashes, or the sealed hashes
/// of blobs. Nothing for another order.
fn named_by(order: &Order) -> Vec<Hash> {
	match order {
		Order::Release { blobs, .. } => blobs.clone(),
		Order::ReleaseRecipes { changes, .. } => {
			changes.iter().map(|change| *change.hash()).collect()
		}
		_ => Vec::new(),
	}
}

/// The orders that release recipes or files of `logs` and that name something that is still
/// needed, as [`Library::agrees_to_release`] says, with their numbers. One that the replica
/// agreed with, as `records` say, it judges again once a day, or once the log got changes since
/// if the order is due soon.
pub(super) fn disagreed(
	library: &Library,
	(used, state, logs): (&UsedMailbox, &MailboxState, &BTreeSet<SpaceId>),
	lacks_some: bool,
	(records, now): (Option<&Records>, u64),
) -> Result<Vec<(u64, Order)>, NodeError> {
	let before = match records {
		Some(records) => records.judged(used.mailbox)?,
		None => BTreeMap::new(),
	};
	let mut judged = BTreeMap::new();
	let mut against = Vec::new();
	for open in &state.orders {
		let (Order::Release { log, .. } | Order::ReleaseRecipes { log, .. }) = open.order else {
			continue;
		};
		if !logs.contains(&log) || !library.holds_space(log) {
			continue;
		}
		// What a purge takes that this replica did not take in yet, it cannot tell.
		if let Some(records) = records
			&& !records.held_back(log)?.is_empty()
		{
			continue;
		}
		let progress = library.log_progress(log)?;
		if let Some(judgement) = before.get(&open.number)
			&& now.abs_diff(judgement.at) < DAY
			&& (judgement.progress == progress
				|| open.due.is_none_or(|due| due > now.saturating_add(NEAR)))
		{
			judged.insert(open.number, *judgement);
			continue;
		}
		if !library.agrees_to_release(log, &open.order, (used.kept_of(log), lacks_some))? {
			against.push((open.number, open.order.clone()));
		} else if !lacks_some {
			judged.insert(open.number, Judged { progress, at: now });
		}
	}
	if let Some(records) = records
		&& judged != before
	{
		records.record_judged(used.mailbox, &judged, now)?;
	}
	Ok(against)
}

/// What an owner device orders and cancels in a mailbox after a sync, as packs replaced what the
/// mailbox holds.
#[derive(Debug, Default)]
pub(super) struct Releases {
	/// The orders that it cancels, as it does not agree with them.
	against: Vec<(u64, Order)>,
	/// The purges whose packs the mailbox holds by now.
	purges: Vec<(SpaceId, ChangeId)>,
	/// What it has the mailbox release of each log.
	logs: Vec<(SpaceId, Replaced)>,
	/// When it was found out.
	at: u64,
}

impl Releases {
	/// Orders nothing, and cancels these.
	pub(super) fn against(against: Vec<(u64, Order)>) -> Self {
		Self {
			against,
			..Self::default()
		}
	}

	/// What is to do in a mailbox whose state was `state` before the sync, which found out what
	/// it holds of what the replica `offered`.
	pub(super) fn of(
		library: &Library,
		(used, state, logs): (&UsedMailbox, &MailboxState, &BTreeSet<SpaceId>),
		(against, offered): (Vec<(u64, Order)>, &Offered),
		(records, now): (&Records, u64),
	) -> Result<Self, NodeError> {
		let purges = (offered.purges.iter())
			.filter(|purge| {
				(purge.packs.iter())
					.all(|copies| copies.iter().any(|sealed| offered.holds(purge.log, sealed)))
			})
			.map(|purge| (purge.log, purge.change))
			.collect();
		let mut releases = Self {
			against,
			purges,
			logs: Vec::new(),
			at: now,
		};
		for &log in logs.iter().filter(|log| library.holds_space(**log)) {
			let of = (used.mailbox, log);
			let came: BTreeMap<StatementId, PackThere> = (offered.packs.get(&log).into_iter())
				.flatten()
				.filter(|(_, sealed)| offered.holds(log, sealed))
				.map(|(statement, sealed)| {
					let (sealed, versions) = (*sealed, 0);
					(*statement, PackThere { sealed, versions })
				})
				.collect();
			records.record_packs_there(of, &came, now)?;
			// What another order releases already, whoever made it.
			let going: Vec<Hash> = (state.orders.iter())
				.filter(|open| open.order.log() == Some(log) && !releases.cancels(open.number))
				.flat_map(|open| named_by(&open.order))
				.collect();
			let may_order = |named: &Hash| -> Result<bool, NodeError> {
				let until = records.released_until(of, named)?;
				Ok(until.is_none_or(|again| again <= now))
			};
			let mut unknown = Vec::new();
			for named in going {
				if may_order(&named)? {
					unknown.push(named);
				}
			}
			records.record_released(of, (&unknown, now.saturating_add(AGAIN)), now)?;
			let mut there = records.packs_there(of)?;
			let taken_back: BTreeSet<Hash> = (releases.against.iter())
				.filter(|(_, order)| order.log() == Some(log))
				.flat_map(|(_, order)| named_by(order))
				.collect();
			if !taken_back.is_empty() || records.may_release_again(of, now)? {
				for pack in there.values_mut() {
					pack.versions = 0;
				}
			}
			let mut replaced = library.replaced_in_mailbox(log, &there)?;
			let is_to_go = |named: &Hash| -> Result<bool, NodeError> {
				Ok(taken_back.contains(named) || may_order(named)?)
			};
			let (mut recipes, mut blobs) = (BTreeSet::new(), BTreeSet::new());
			for change in replaced.recipes {
				if is_to_go(change.hash())? {
					recipes.insert(change);
				}
			}
			for sealed in replaced.blobs {
				if is_to_go(&sealed)? {
					blobs.insert(sealed);
				}
			}
			(replaced.recipes, replaced.blobs) = (recipes, blobs);
			if !replaced.recipes.is_empty() || !replaced.blobs.is_empty() {
				releases.logs.push((log, replaced));
			} else if taken_back.is_empty() {
				records.record_packs_there(of, &replaced.looked, now)?;
				records.forget_released_before(of, now)?;
			}
		}
		Ok(releases)
	}

	fn cancels(&self, number: u64) -> bool {
		self.against.iter().any(|(against, _)| *against == number)
	}

	/// Whether there is nothing to do, or nothing that the mailbox has room for, as `state` says.
	pub(super) fn is_empty(&self, state: &MailboxState) -> bool {
		self.against.is_empty()
			&& self.purges.is_empty()
			&& (self.logs.is_empty() || state.orders.len() >= MOST_BESIDE_RELEASES)
	}

	/// Does it, over a connection whose hello the mailbox answered as an owner device's, and
	/// whose state is `state` now.
	pub(super) fn run<T: Transport>(
		self,
		(session, state): (&mut MailboxSession<'_, T>, &MailboxState),
		(used, records): (&UsedMailbox, Option<&Records>),
		now: u64,
		upkeep: &mut MailboxUpkeep,
	) -> Result<(), NodeError> {
		let mut orders: BTreeMap<u64, &Order> = (state.orders.iter())
			.map(|open| (open.number, &open.order))
			.collect();
		for (number, order) in &self.against {
			// Another device may have cancelled it since.
			if orders.remove(number).is_some_and(|open| open == order) {
				session.cancel(*number)?;
				upkeep.cancelled.push(*number);
			}
			if let (Some(records), Some(log)) = (records, order.log()) {
				records.forget_released((used.mailbox, log), &named_by(order), now)?;
			}
		}
		let Some(records) = records else {
			return Ok(());
		};
		let mut count = orders.len();
		// More of them wait for a later sync, as a connection takes so many requests.
		for (log, change) in self.purges.into_iter().take(MOST_ASKED) {
			let order = Order::Purge { log, change };
			if !orders.values().any(|open| **open == order) {
				let Some(number) = session.order(order.clone())? else {
					continue;
				};
				upkeep.ordered.push((number, order));
				count += 1;
			}
			records.record_ordered(used.mailbox, log, change, now)?;
			records.look_again((used.mailbox, log), now)?;
		}
		for (log, replaced) in self.logs {
			let of = (used.mailbox, log);
			let open: BTreeSet<Hash> = (orders.values())
				.filter(|order| order.log() == Some(log))
				.flat_map(|order| named_by(order))
				.collect();
			let recipes: Vec<ChangeId> = (replaced.recipes.into_iter())
				.filter(|change| !open.contains(change.hash()))
				.collect();
			let blobs: Vec<Hash> = (replaced.blobs.into_iter())
				.filter(|sealed| !open.contains(sealed))
				.collect();
			let recipes = (recipes.chunks(MOST_IN_ORDER)).map(|changes| Order::ReleaseRecipes {
				log,
				changes: changes.to_vec(),
			});
			let blobs = (blobs.chunks(MOST_IN_ORDER)).map(|blobs| Order::Release {
				log,
				blobs: blobs.to_vec(),
			});
			let mut is_all = true;
			for order in recipes.chain(blobs) {
				if count >= MOST_BESIDE_RELEASES {
					is_all = false;
					break;
				}
				let named = named_by(&order);
				// Where the mailbox holds none of it, there is nothing to release yet.
				let again = if let Some(number) = session.order(order.clone())? {
					upkeep.ordered.push((number, order));
					count += 1;
					AGAIN
				} else {
					AGAIN_IF_LACKING
				};
				records.record_released(of, (&named, now.saturating_add(again)), now)?;
			}
			if is_all {
				records.record_packs_there(of, &replaced.looked, now)?;
				records.forget_released_before(of, self.at)?;
			}
		}
		Ok(())
	}
}
