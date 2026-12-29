//! Keeping a mailbox of the person's in step, as an owner device
//! ([Sync, section 8](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/sync.md#8-mailboxes)):
//! before the sync, what is certain whatever the sync brings, such as that a revoked key goes;
//! after it, what it may have changed, such as who the person's devices are: a device that was
//! away knows neither those added meanwhile nor those revoked, and would take the first off and
//! bring the second back.

use std::collections::BTreeSet;

use nibkeep_base::SpaceId;
use nibkeep_crypto::KeyId;
use nibkeep_log::ChangeId;
use nibkeep_sync::Transport;
use nibkeep_sync::mailbox::{
	LeavingOwner, LogState, MOST_ASKED, MOST_ORDERS, MailboxSession, MailboxState, MailboxSynced,
	Order, SignedRecovery,
};

use super::releases::PurgeWaits;
use super::{MailboxUpkeep, Read, disagrees, logs_there};
use crate::library::mailboxes::UsedMailbox;
use crate::library::recovery::MailboxRecoveryKeys;
use crate::role::Records;
use crate::{Library, NodeError};

/// Brings a mailbox in step before the sync, with the state that the replica read, which this
/// changes as it changes the mailbox, for `logs`, those that its records put there: takes off
/// the keys that the replica knows to be revoked or ended, adds the logs that the mailbox
/// lacks, orders each purge that counts and that it has not ordered yet, as `records` say, but
/// those that it returns, which wait for packs; cancels the orders that it does not agree with,
/// but releases, which it judges after the sync; and takes a revoked code off the recovery file.
pub(super) fn before<T: Transport>(
	library: &Library,
	session: &mut MailboxSession<'_, T>,
	(used, state, logs): (&UsedMailbox, &mut MailboxState, &BTreeSet<SpaceId>),
	(records, at): (Option<&Records>, u64),
	upkeep: &mut MailboxUpkeep,
) -> Result<Vec<PurgeWaits>, NodeError> {
	take_off(library, session, (state, logs), upkeep)?;
	let owners = library.owner_devices()?;
	for &log in logs {
		if state.logs.iter().any(|held| held.log == log) {
			continue;
		}
		// A log that the replica holds empty, as a space that it learned of through this
		// mailbox, or cannot read, it adds once it holds the log's first change: the sync
		// brings it.
		let Ok(Some(first)) = library.first_change(log) else {
			continue;
		};
		let list = library.access_list(log, &owners)?;
		session.set_log(log, first, list.clone())?;
		state.logs.push(LogState {
			log,
			first,
			list,
			added: Vec::new(),
			leaving: Vec::new(),
		});
		upkeep.logs.push(log);
	}
	let waiting = orders(library, session, (used, state, logs), (records, at), upkeep)?;
	let keys = library.mailbox_recovery_keys()?;
	if names_revoked(state, &keys) {
		let copy = recovery_copy(library, session, state)?;
		if let Some(recovery) = &mut state.recovery {
			recovery.keys = copy.as_ref().map_or_default(SignedRecovery::keys);
			recovery.by = copy.as_ref().map(|_| library.own_key_id());
		}
		session.set_recovery(copy)?;
		upkeep.recovery = true;
	}
	Ok(waiting)
}

/// Whether a mailbox takes a recovery file: one whose plan ended or keeps nothing takes none.
fn keeps_recovery(state: &MailboxState) -> bool {
	state.storage.is_some() && !state.ended()
}

/// Whether the recovery file of a mailbox whose state is `state` is for a recovery key that
/// the personal space revokes, as `keys` say.
fn names_revoked(state: &MailboxState, keys: &MailboxRecoveryKeys) -> bool {
	state.recovery.as_ref().is_some_and(|recovery| {
		(recovery.keys.iter()).any(|key| keys.revoked.contains(key) && !keys.standing.contains(key))
	})
}

/// The recovery file to set in a mailbox whose state is `state`; `None` to take away the one
/// there: where no code stands, and where the mailbox takes no other, so that the file goes
/// with the codes that stand too, until its plan is renewed.
fn recovery_copy<T: Transport>(
	library: &Library,
	session: &MailboxSession<'_, T>,
	state: &MailboxState,
) -> Result<Option<SignedRecovery>, NodeError> {
	if !keeps_recovery(state) {
		return Ok(None);
	}
	library.mailbox_recovery_copy(&session.relay(), session.welcome().mailbox)
}

/// Takes the keys off the owner devices and the access lists that the replica knows to be
/// revoked or ended, and leaves the others as they are.
fn take_off<T: Transport>(
	library: &Library,
	session: &mut MailboxSession<'_, T>,
	(state, logs): (&mut MailboxState, &BTreeSet<SpaceId>),
	upkeep: &mut MailboxUpkeep,
) -> Result<(), NodeError> {
	let ended = library.ended_keys(library.personal_space())?;
	let own = library.own_key_id();
	if state.owners.iter().any(|key| ended.contains(key)) && state.owners.contains(&own) {
		state.owners.retain(|key| !ended.contains(key));
		session.set_owners(state.owners.clone())?;
		upkeep.owners = true;
	}
	for held in &mut state.logs {
		if !logs.contains(&held.log)
			|| (held.list.is_empty() && held.added.is_empty())
			|| !matches!(library.first_change(held.log), Ok(Some(first)) if first == held.first)
		{
			continue;
		}
		let ended = library.ended_keys(held.log)?;
		if !names_ended(held, &ended) {
			continue;
		}
		held.list.retain(|key| !ended.contains(key));
		held.added.clear();
		session.set_log(held.log, held.first, held.list.clone())?;
		upkeep.logs.push(held.log);
	}
	Ok(())
}

/// Whether a log's access list names a key of `ended`, or a key that one of them added, or one
/// of them that another added. An added key stays until an owner device sets the list.
fn names_ended(held: &LogState, ended: &BTreeSet<KeyId>) -> bool {
	held.list.iter().any(|key| ended.contains(key))
		|| held
			.added
			.iter()
			.any(|added| ended.contains(&added.key) || ended.contains(&added.by))
}

/// Orders the purges that count and that the replica has not ordered yet, where the mailbox
/// holds anything, and cancels the orders that it does not agree with. Returns the purges whose
/// orders wait for packs.
fn orders<T: Transport>(
	library: &Library,
	session: &mut MailboxSession<'_, T>,
	(used, state, logs): (&UsedMailbox, &MailboxState, &BTreeSet<SpaceId>),
	(records, at): (Option<&Records>, u64),
	upkeep: &mut MailboxUpkeep,
) -> Result<Vec<PurgeWaits>, NodeError> {
	let mut read = Read::default();
	let mut waiting = Vec::new();
	let (mut asked, mut open_now) = (0, state.orders.len());
	if state.used > 0 {
		let ordered = match records {
			Some(records) => records.ordered(used.mailbox)?,
			None => BTreeSet::new(),
		};
		for &log in logs {
			for change in read.purges(library, log)?.clone() {
				if ordered.contains(&(log, change)) {
					continue;
				}
				let order = Order::Purge { log, change };
				let open = state.orders.iter().find(|open| open.order == order);
				let number = if let Some(open) = open {
					Some(open.number)
				} else {
					let packs = library.order_waits_for(log, change, at)?;
					if !packs.is_empty() {
						waiting.push(PurgeWaits { log, change, packs });
						continue;
					}
					// The mailbox takes no more orders, or so many requests, in one connection:
					// the rest are ordered at a later sync.
					if asked == MOST_ASKED || open_now >= MOST_ORDERS {
						continue;
					}
					asked += 1;
					// None while the mailbox does not hold the purge, as before the sync that
					// brings it: it is ordered at the next.
					let number = session.order(order.clone())?;
					if let Some(number) = number {
						upkeep.ordered.push((number, order));
						open_now += 1;
					}
					number
				};
				if let (Some(_), Some(records)) = (number, records) {
					records.record_ordered(used.mailbox, log, change, at)?;
				}
			}
		}
	}
	for open in &state.orders {
		let cancels = match &open.order {
			Order::RemoveLog { log } => used.logs.contains(log),
			// The replica syncs with it as a space that it holds names it.
			Order::Close => true,
			order => {
				order.log().is_none_or(|log| logs.contains(&log))
					&& disagrees(library, order, &mut read)?
			}
		};
		if cancels {
			session.cancel(open.number)?;
			upkeep.cancelled.push(open.number);
		}
	}
	Ok(waiting)
}

/// What a sync leaves to do to bring a mailbox in step, as a state of it and what the replica
/// holds now tell.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct After {
	/// The owner devices to set, the one that ranks first before the others.
	owners: Option<Vec<KeyId>>,
	/// The logs whose access lists to set, each with its first change.
	lists: Vec<(SpaceId, ChangeId, Vec<KeyId>)>,
	/// Whether to set the recovery file, or take it away.
	recovery: bool,
	/// The logs to order removed.
	removed: Vec<SpaceId>,
}

impl After {
	/// What is to do to a mailbox whose state is `state`, once the replica synced `synced`
	/// with it.
	pub(super) fn of(
		library: &Library,
		used: &UsedMailbox,
		state: &MailboxState,
		synced: &MailboxSynced,
	) -> Result<Self, NodeError> {
		let owners = library.owner_devices()?;
		let named = logs_there(library, used)?;
		let unnamed = unnamed_logs(library, &named, state, synced);
		let mut lists = Vec::new();
		let logs: BTreeSet<SpaceId> = synced.logs.iter().map(|log| log.space).collect();
		for log in logs {
			if !named.contains(&log) {
				continue;
			}
			let Ok(Some(first)) = library.first_change(log) else {
				continue;
			};
			let list = library.access_list(log, &owners)?;
			if let Some(held) = state.logs.iter().find(|held| held.log == log) {
				// One whose first change is another is no log of this space's: the sync checked
				// what it brought.
				if held.first != first {
					continue;
				}
				if held.list == list
					&& (held.added.is_empty() || !names_ended(held, &library.ended_keys(log)?))
				{
					continue;
				}
			}
			lists.push((log, first, list));
		}
		let keys = library.mailbox_recovery_keys()?;
		let recovery = names_revoked(state, &keys)
			|| keeps_recovery(state)
				&& state.recovery.as_ref().is_some_and(|recovery| {
					recovery.keys != keys.standing
						|| recovery.by.is_some_and(|by| !owners.contains(&by))
				});
		let sets = sets_owners(library.own_key_id(), &state.owners, &owners)
			|| makes_final(library, &state.leaving)?;
		Ok(Self {
			owners: sets.then_some(owners),
			lists,
			recovery,
			removed: unnamed,
		})
	}

	pub(super) fn is_empty(&self) -> bool {
		*self == Self::default()
	}

	/// Does it, over a connection whose hello the mailbox answered as an owner device's, and
	/// changes `state` as it changes the recovery file.
	pub(super) fn run<T: Transport>(
		self,
		library: &Library,
		(session, state): (&mut MailboxSession<'_, T>, &mut MailboxState),
		upkeep: &mut MailboxUpkeep,
	) -> Result<(), NodeError> {
		if let Some(owners) = self.owners {
			session.set_owners(owners)?;
			upkeep.owners = true;
		}
		for (log, first, list) in self.lists {
			session.set_log(log, first, list)?;
			if !upkeep.logs.contains(&log) {
				upkeep.logs.push(log);
			}
		}
		if self.recovery {
			let copy = recovery_copy(library, session, state)?;
			if let Some(recovery) = &mut state.recovery {
				recovery.keys = copy.as_ref().map_or_default(SignedRecovery::keys);
			}
			session.set_recovery(copy)?;
			upkeep.recovery = true;
		}
		for log in self.removed {
			let order = Order::RemoveLog { log };
			if let Some(number) = session.order(order.clone())? {
				upkeep.ordered.push((number, order));
			}
		}
		Ok(())
	}
}

/// Whether this replica sets the owner devices, the same ones again, so that one that a younger
/// device took off comes back no more by itself: where its revocation in the personal space is
/// final, as this replica, which was added before it, now tells the mailbox.
fn makes_final(library: &Library, leaving: &[LeavingOwner]) -> Result<bool, NodeError> {
	for leaving in leaving {
		if leaving.older && library.revoked_for_good_by_older(leaving.key)? {
			return Ok(true);
		}
	}
	Ok(false)
}

/// Whether a device whose key is `own` sets the owner devices to `owners`, the one that ranks
/// first before the others, where a mailbox names `stated`, the oldest first: where others
/// are named, or where it stands before one that ranks before it, whose place it then gives
/// up, as a phone that opened the mailbox does for the computer that the person had before.
fn sets_owners(own: KeyId, stated: &[KeyId], owners: &[KeyId]) -> bool {
	if owners.is_empty() {
		return false;
	}
	let sorted = |keys: &[KeyId]| keys.iter().copied().collect::<BTreeSet<_>>();
	if sorted(stated) != sorted(owners) {
		return true;
	}
	let before = |keys: &[KeyId]| -> BTreeSet<KeyId> {
		keys.iter().copied().take_while(|key| *key != own).collect()
	};
	!before(owners).is_subset(&before(stated))
}

/// The logs that the mailbox holds and the replica holds and is listed in, that no space that
/// it holds names any more, as they are not among `named`, and that no order removes yet, as
/// `state` says.
/// Only of the logs that `synced` synced, so that the replica knows what the mailbox held of
/// them, and that it holds a first change of: a space that it learned of in that sync, as
/// through the personal space's log, it holds empty, and its records, which may name the
/// mailbox, come at the next.
fn unnamed_logs(
	library: &Library,
	named: &BTreeSet<SpaceId>,
	state: &MailboxState,
	synced: &MailboxSynced,
) -> Vec<SpaceId> {
	let removing: BTreeSet<SpaceId> = state
		.orders
		.iter()
		.filter_map(|open| match open.order {
			Order::RemoveLog { log } => Some(log),
			_ => None,
		})
		.collect();
	let held: BTreeSet<SpaceId> = library.held_spaces().into_iter().collect();
	let synced: BTreeSet<SpaceId> = synced.logs.iter().map(|log| log.space).collect();
	state
		.logs
		.iter()
		.map(|held| held.log)
		.filter(|log| {
			held.contains(log)
				&& synced.contains(log)
				&& !named.contains(log)
				&& !removing.contains(log)
				&& library.holds_space(*log)
				&& matches!(library.first_change(*log), Ok(Some(_)))
		})
		.collect()
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_device_gives_up_its_own_place_and_no_other_ones() {
		let [computer, phone, tablet] = [1, 2, 3].map(|n| KeyId::from_bytes([n; 32]));
		let ranked = [computer, phone, tablet];
		// Others named: whoever syncs sets them.
		assert!(sets_owners(phone, &[phone], &ranked));
		assert!(sets_owners(
			computer,
			&[computer, phone, tablet],
			&[computer, phone]
		));
		// The phone opened the mailbox: it alone gives up its place, for the computer.
		let stated = [phone, computer, tablet];
		assert!(sets_owners(phone, &stated, &ranked));
		assert!(!sets_owners(computer, &stated, &ranked));
		assert!(!sets_owners(tablet, &stated, &ranked));
		for own in ranked {
			assert!(!sets_owners(own, &ranked, &ranked));
		}
		// The last one stands before both: it gives up its place; then the phone does.
		let stated = [tablet, phone, computer];
		assert!(sets_owners(tablet, &stated, &ranked));
		assert!(sets_owners(phone, &stated, &ranked));
		assert!(!sets_owners(computer, &stated, &ranked));
		assert!(!sets_owners(phone, &[phone], &[]));
	}
}
