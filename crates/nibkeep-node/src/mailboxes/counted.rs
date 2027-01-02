//! Looking at what a mailbox of the person's keeps for good, as an owner device, for the
//! account by which its files count as copies
//! ([technical design: where the copies are](https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#96-where-the-copies-are));
//! and having it prove them for a pass of removals.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use nibkeep_base::{ChangeId, SpaceId};
use nibkeep_crypto::KeyId;
use nibkeep_crypto::rand_core::CryptoRng;
use nibkeep_sync::Transport;
use nibkeep_sync::mailbox::{
	MOST_IN_INVENTORY, MOST_PROOFS_AT_ONCE, MailboxSession, MailboxSynced,
};

use super::{MailboxConnector, MailboxSyncedWith, Offered, hello, of_the_mailbox, with_session};
use crate::library::counted::{HoldsChanges, Inventoried};
use crate::library::mailboxes::UsedMailbox;
use crate::library::removal::{Removals, Removed};
use crate::role::{Looked, Records};
use crate::{Library, NodeError};

const HOUR: u64 = 3_600_000;

/// How long after the last look at a log an owner device looks again though nothing went to
/// the mailbox meanwhile: a day, as the relay's checks go on, and other devices send too.
const LOOK_AGAIN: u64 = 24 * HOUR;

/// How long after the last look at a log a device looks again once something went to the
/// mailbox: an hour for each message that an inventory of what it kept then takes, so that a
/// device that changes something all the time asks for little.
fn look_after_changes(listed: u64) -> u64 {
	(listed / MOST_IN_INVENTORY as u64)
		.saturating_add(1)
		.saturating_mul(HOUR)
}

/// A look at a log that is due.
struct Look {
	log: SpaceId,
	/// The replica's heads as the sync began, which the mailbox holds too; `None` where the sync
	/// moved a change either way, or only took the log, so that the account may lack some.
	heads: Option<Vec<ChangeId>>,
	/// How many blobs the last one listed.
	listed: u64,
}

/// After a sync with a mailbox as an owner device: asks the relay what the mailbox keeps of
/// each of `logs`, where the person marked it and a look is due, and accounts for it; or takes
/// back the account of one that the person marks no longer, or moved to another relay, or that
/// has no wait time. Of a log for which the mailbox takes nothing, as once its plan ended, it
/// accounts for nothing at once, and asks nothing. Without records, as where a library is being
/// made, it leaves all that to a later sync.
pub(super) fn account(
	library: &mut Library,
	network: &impl MailboxConnector,
	(with, synced, offered): (&MailboxSyncedWith, &MailboxSynced, &Offered),
	logs: &BTreeSet<SpaceId>,
	records: Option<&Records>,
	(now, rng): (&dyn Fn() -> u64, &mut impl CryptoRng),
) -> Result<(), NodeError> {
	let used = &with.mailbox;
	let Some(records) = records else {
		return Ok(());
	};
	// The sync may have brought that the person moved it to another relay.
	let counts = library.mailbox_counts(used)?
		&& (library.mailboxes_in_use()?.iter())
			.any(|now| now.own && now.relay == used.relay && now.mailbox == used.mailbox);
	if offered.no_wait || !counts {
		for log in logs {
			library.account_no_mailbox((*log, used), now(), rng)?;
		}
		return Ok(());
	}
	// An older relay tells of no copies, and those that an account told of before count until
	// their checks are old.
	if !offered.counts {
		return Ok(());
	}
	let at = now();
	let used = used.clone();
	let (takes, takes_not): (BTreeSet<SpaceId>, BTreeSet<SpaceId>) =
		logs.iter().partition(|log| offered.takes.contains(log));
	for log in takes_not {
		account_nothing(library, records, (&used, log), at, rng)?;
	}
	let looks = looks_due(library, (&used, synced, offered), (&takes, records), at)?;
	if looks.is_empty() {
		return Ok(());
	}
	// As of now, before it asks, so that one that fails is not tried at every sync.
	for look in &looks {
		records.record_look(
			&used,
			look.log,
			Looked {
				at,
				moved: true,
				listed: look.listed,
			},
		)?;
	}
	let mut found = Vec::new();
	let asked = with_session(library, network, &used, now, |library, mut session| {
		if session.counts() && session.welcome().owner {
			for look in looks {
				// Since the sync, its plan may have ended, or the log be gone.
				let takes = session.welcome().takes.contains(&look.log);
				let inventoried = takes
					.then(|| inventory(library, &mut session, look.log))
					.transpose()?;
				found.push((look, inventoried));
			}
		}
		Ok(session.end()?)
	});
	// What it told before the connection failed, if it did, counts all the same.
	for (look, inventoried) in found {
		let Some(inventoried) = inventoried else {
			account_nothing(library, records, (&used, look.log), at, rng)?;
			continue;
		};
		let listed = inventoried.blobs.len() as u64;
		// The account does not tell yet of every change that went there.
		let moved = look.heads.is_none();
		let holds = look.heads.map_or(HoldsChanges::AsBefore, HoldsChanges::All);
		library.account_mailbox((look.log, &used), (inventoried, holds), now(), rng)?;
		records.record_look(&used, look.log, Looked { at, moved, listed })?;
	}
	asked
}

/// Accounts for a mailbox that the person marked as holding nothing of `log`, as it takes
/// nothing for it, if its account says otherwise; and notes in `records` that a look is due soon
/// once it takes the log again, as when the plan is renewed.
fn account_nothing(
	library: &mut Library,
	records: &Records,
	(used, log): (&UsedMailbox, SpaceId),
	at: u64,
	rng: &mut impl CryptoRng,
) -> Result<(), NodeError> {
	let nothing = (Inventoried::default(), HoldsChanges::None);
	library.account_mailbox((log, used), nothing, at, rng)?;
	if let Some(looked) = records.looked(used, log)?
		&& !looked.moved
	{
		let looked = Looked {
			moved: true,
			..looked
		};
		records.record_look(used, log, looked)?;
	}
	Ok(())
}

/// The looks at a mailbox that the person marked that are due at `at`, one for each of `logs`
/// that is due; notes in `records` what the sync sent into those that are not.
fn looks_due(
	library: &Library,
	(used, synced, offered): (&UsedMailbox, &MailboxSynced, &Offered),
	(logs, records): (&BTreeSet<SpaceId>, &Records),
	at: u64,
) -> Result<Vec<Look>, NodeError> {
	let marked = library.mailbox_marked_at(used)?;
	let mut looks = Vec::new();
	for log in &synced.logs {
		if !logs.contains(&log.space) {
			continue;
		}
		let sent = log.sent.changes > 0 || log.sent.blobs > 0;
		let looked = records.looked(used, log.space)?;
		let due = match looked {
			None => true,
			Some(looked) => match at.checked_sub(looked.at) {
				None => true,
				Some(since) if since >= LOOK_AGAIN => true,
				// Marked since.
				Some(_) if marked.is_some_and(|marked| (looked.at..=at).contains(&marked)) => true,
				Some(since) if since < look_after_changes(looked.listed) => false,
				// Taken out of the space and put there again, its account tells of nothing; nor
				// where another device found that the plan ended, which was renewed since.
				Some(_) => {
					sent || looked.moved
						|| !(library.mailbox_told(log.space, used)?)
							.is_some_and(|told| told.away && !told.heads.is_empty())
				}
			},
		};
		if due {
			looks.push(Look {
				log: log.space,
				heads: offered.heads.get(&log.space).cloned(),
				listed: looked.map_or(0, |looked| looked.listed),
			});
		} else if sent && let Some(looked) = looked.filter(|looked| !looked.moved) {
			records.record_look(
				used,
				log.space,
				Looked {
					moved: true,
					..looked
				},
			)?;
		}
	}
	Ok(looks)
}

/// What the relay says that a mailbox keeps for good of `log`, of the blobs whose keys the
/// replica holds: a relay may list anything, and it is asked for little more than those fill.
fn inventory<T: Transport>(
	library: &Library,
	session: &mut MailboxSession<'_, T>,
	log: SpaceId,
) -> Result<Inventoried, NodeError> {
	let keyed = library.keyed_blobs(log)?;
	let mut found = Inventoried::default();
	let mut after = None;
	for _ in 0..keyed.len() / MOST_IN_INVENTORY + 2 {
		let page = session.inventory(log, after)?;
		found.damaged = page.damaged;
		found.unrepaired = page.unrepaired;
		after = page.blobs.last().map(|(sealed, _)| *sealed);
		let whole = page.blobs.len() < MOST_IN_INVENTORY;
		let known = (page.blobs.into_iter()).filter(|(sealed, _)| keyed.contains(sealed));
		found.blobs.extend(known);
		if whole {
			break;
		}
	}
	Ok(found)
}

/// How long a pass of removals has mailboxes prove copies at most: half the time that the proofs
/// of the disks asked before stand, so that a slow relay does not let all of them pass.
const PROVES_FOR: Duration = Duration::from_secs(240);

/// How long a pass of removals waits for a relay to end a connection at most, once it proved
/// what it was asked.
const ENDS_WITHIN: Duration = Duration::from_secs(10);

/// A mailbox that a pass of removals asked to prove copies, with why it could not be asked, if
/// so.
pub type AskedMailbox = (UsedMailbox, Result<(), NodeError>);

/// Removes the copies of a pass whose proofs came ([`Library::remove_proven`]), and then, with
/// proofs of the person's mailboxes, those that one is to stand for. Mailboxes are asked last,
/// so that they are asked only for what the other disks leave to them, and what needs none
/// waits for none. Returns what went, and the mailboxes asked.
///
/// # Errors
///
/// As [`Library::remove_proven`].
pub fn remove_with_mailboxes(
	library: &mut Library,
	network: &impl MailboxConnector,
	(mut removals, records): (Removals, &Records),
	(now, stop): (&dyn Fn() -> u64, &dyn Fn() -> bool),
	rng: &mut impl CryptoRng,
) -> Result<(Removed, Vec<AskedMailbox>), NodeError> {
	let mut theirs = removals.take_those_of_mailboxes();
	let mut removed = library.remove_proven(&removals, records, (now(), stop), rng)?;
	if !theirs.has_candidates() {
		return Ok((removed, Vec::new()));
	}
	let asked = prove_in_mailboxes(library, network, &mut theirs, now);
	removed.add(library.remove_proven(&theirs, records, (now(), stop), rng)?);
	Ok((removed, asked))
}

/// Has the person's mailboxes prove the copies that a pass of removals asks them for, of those
/// that the other disks asked proved theirs of already. It takes [`PROVES_FOR`] at most, of which
/// each mailbox gets its share, and what was not proved then waits for another pass. Returns
/// those asked, each with why it could not be asked, if so: the copies it was to prove stay.
fn prove_in_mailboxes(
	library: &mut Library,
	network: &impl MailboxConnector,
	removals: &mut Removals,
	now: &dyn Fn() -> u64,
) -> Vec<AskedMailbox> {
	let until = Instant::now() + PROVES_FOR;
	let asked = removals.mailboxes();
	let mut left = u32::try_from(asked.len()).unwrap_or(u32::MAX);
	let mut proved = Vec::new();
	for used in asked {
		let share = until.saturating_duration_since(Instant::now()) / left.max(1);
		left = left.saturating_sub(1);
		let result = prove(
			library,
			network,
			&used,
			removals,
			(now, Instant::now() + share),
		);
		proved.push((used, result));
	}
	proved
}

/// Has the mailbox `used` prove the copies that `removals` ask it for, and that the other disks
/// asked leave it to stand for, by `until`.
fn prove(
	library: &mut Library,
	network: &impl MailboxConnector,
	used: &UsedMailbox,
	removals: &mut Removals,
	(now, until): (&dyn Fn() -> u64, Instant),
) -> Result<(), NodeError> {
	let prover = KeyId::from_bytes(used.prover());
	let asked = removals.left_to_mailboxes(prover);
	if asked.is_empty() {
		return Ok(());
	}
	let left = || until.saturating_duration_since(Instant::now());
	let mut connection = network.reach_mailbox(used.relay, &used.at)?;
	connection.next_within(left());
	let acted = hello(library, &mut connection, used.mailbox, now).and_then(|mut session| {
		for (space, challenges) in asked {
			if !session.counts() || !session.welcome().logs.contains(&space) {
				continue;
			}
			for challenges in challenges.chunks(MOST_PROOFS_AT_ONCE) {
				if left().is_zero() {
					break;
				}
				session.answers_within(left());
				let answers = session.prove(space, challenges.to_vec())?;
				removals.proved(space, prover, challenges, &answers);
			}
		}
		// What it proved stands, however the connection ends.
		session.answers_within(left().min(ENDS_WITHIN));
		let _ = session.end();
		Ok(())
	});
	network.end_mailbox(connection);
	acted.map_err(|error| of_the_mailbox(&used.at, error))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_larger_mailbox_is_looked_at_less_often() {
		assert_eq!(look_after_changes(0), HOUR);
		assert_eq!(look_after_changes(MOST_IN_INVENTORY as u64), 2 * HOUR);
		// Whatever the relay listed.
		assert_eq!(look_after_changes(u64::MAX), u64::MAX);
	}
}
