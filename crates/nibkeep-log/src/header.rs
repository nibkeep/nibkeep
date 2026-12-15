//! The log of a space or a group as a relay keeps it, without its keys: it checks what the
//! headers of changes allow, and nothing that needs the space's keys
//! ([mailboxes](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/mailbox.md#5-what-a-mailbox-takes-and-keeps)).

use std::collections::BTreeSet;

use nibkeep_base::SpaceId;
use nibkeep_time::Clock;

use crate::{Change, ChangeId, Kind, LogError, Purges, Restores, SealedPayload};

pub use store::{HeaderStore, MemoryHeaderStore, Rejection, Uploader, WaitingChange};

mod store;

/// How many changes of one uploader may wait for their parents in one header log at once.
pub const MAX_WAITING_PER_UPLOADER: usize = 10_000;

/// How long a change may wait for its parents in a header log, in milliseconds: 30 days.
/// [`HeaderLog::drop_expired`] then drops it.
pub const MAX_WAIT_MILLIS: u64 = 30 * 24 * 60 * 60 * 1000;

/// The log of a space or a group as a relay keeps it, which holds no key of the space.
///
/// It checks each change as a replica does ([Log], section 2), but as its header alone
/// allows: its form, its space, its signature, that a change that governs the space seals and
/// purges nothing and is wrapped with the space's first key, its timestamp against the wall
/// clock, that none of its parents was rejected, and that a change without parents is the
/// first change that the log was made with. Once its parents are accepted, it checks that the
/// change is later than each of them, and that what it purges or restores is among its
/// ancestors and of the right kind. A change whose parents are not all accepted waits for
/// them.
///
/// It does not check that the change's author may write to the space, as only the space's
/// keys open the member list: so it keeps changes that replicas refuse, such as an
/// outsider's, and what builds on them. It never decides whether a change counts, never acts
/// on a purge or a restore, and never opens a payload. It keeps a sealed payload that has the
/// hash that the change's header holds, and drops any other.
///
/// A change that it rejects for good, it rejects with every change that builds on it, also
/// those that came first and wait, and it does not take them again. A change that it refuses
/// is not kept, and is taken if it comes again, as when its clock was too far ahead.
///
/// Each change comes from an uploader, which the log does not read. At most
/// [`MAX_WAITING_PER_UPLOADER`] changes of one uploader wait at once; the log refuses more,
/// until their parents come. A change that has waited for [`MAX_WAIT_MILLIS`] is dropped by
/// [`HeaderLog::drop_expired`], which the caller runs now and then.
///
/// What the log holds is kept in a store `S`, in memory or on disk, where reading and
/// writing may fail: every method then returns the store's error.
///
/// [Log]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/log.md#2-accepting-changes
#[derive(Debug)]
pub struct HeaderLog<S: HeaderStore = MemoryHeaderStore> {
	space: SpaceId,
	root: ChangeId,
	clock: Clock,
	waiting_limit: usize,
	store: S,
}

/// What a header log made of a change it received.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HeaderVerdict {
	/// The log accepted the change.
	Accepted,
	/// The change waits for some of its parents.
	Waiting,
	/// The log held the change already, accepted or waiting.
	Held,
	/// The change is rejected for good, now or before.
	Rejected(Rejection),
	/// The log did not keep the change, and takes it if it comes again.
	Refused(LogError),
}

/// What a header log did with a sealed payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PayloadFate {
	/// No payload came.
	Absent,
	/// The log keeps the payload.
	Kept,
	/// The log held the change's payload already.
	Duplicate,
	/// The payload's hash is not the one that the change's header holds, so the log dropped
	/// it.
	Dropped,
	/// The log does not hold the change, so it did not keep its payload either.
	NotTaken,
}

/// What became of a change that a header log received, and of the changes it decided with
/// it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeaderReceived {
	/// What the log made of the change.
	pub verdict: HeaderVerdict,
	/// The changes that the log accepted now: the change, if it did, and then the waiting
	/// changes that it completed, parents before children.
	pub accepted: Vec<ChangeId>,
	/// The changes that the log rejected for good now, with why: the change, if it did, and
	/// the waiting changes that build on it; or waiting changes that the change completed
	/// and that failed the checks that wait for their parents, with what builds on them.
	pub rejected: Vec<(ChangeId, Rejection)>,
	/// What the log did with the payload that came with the change.
	pub payload: PayloadFate,
}

impl HeaderReceived {
	fn only(verdict: HeaderVerdict, payload: PayloadFate) -> Self {
		Self {
			verdict,
			accepted: Vec::new(),
			rejected: Vec::new(),
			payload,
		}
	}
}

/// Where a change stands in a header log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeaderStatus {
	/// Accepted.
	Accepted,
	/// Waiting for some of its parents, sent by `uploader` at `since`, in milliseconds since
	/// 1970.
	Waiting {
		/// Who sent it.
		uploader: Uploader,
		/// When it came.
		since: u64,
	},
	/// Rejected for good.
	Rejected(Rejection),
}

/// The changes that a call accepted, and those it rejected, with why.
type Decided = (Vec<ChangeId>, Vec<(ChangeId, Rejection)>);

/// Why a header check did not pass: the change is refused, or rejected for good.
enum Fault {
	Refused(LogError),
	Rejected(Rejection),
}

impl HeaderLog {
	/// Returns an empty header log of a space or a group, in memory: `root` is the ID of the
	/// change that founded it, and `max_drift_millis` how far ahead of the wall clock a
	/// change's timestamp may be. A log whose `root` names no change without parents takes
	/// nothing for good: every change without parents is refused, and every other waits.
	#[must_use]
	pub fn new(space: SpaceId, root: ChangeId, max_drift_millis: u64) -> Self {
		Self::with_store(space, root, max_drift_millis, MemoryHeaderStore::default())
	}
}

impl<S: HeaderStore> HeaderLog<S> {
	/// Returns the header log of a space or a group that `store` keeps, empty or not, as
	/// [`HeaderLog::new`] says.
	#[must_use]
	pub fn with_store(space: SpaceId, root: ChangeId, max_drift_millis: u64, store: S) -> Self {
		Self {
			space,
			root,
			clock: Clock::new(max_drift_millis),
			waiting_limit: MAX_WAITING_PER_UPLOADER,
			store,
		}
	}

	/// Limits how many changes of one uploader may wait for their parents at once, which is
	/// [`MAX_WAITING_PER_UPLOADER`] unless set.
	pub fn limit_waiting(&mut self, per_uploader: usize) {
		self.waiting_limit = per_uploader;
	}

	/// The space or group whose log this is.
	#[must_use]
	pub const fn space(&self) -> SpaceId {
		self.space
	}

	/// The change that founded the space or group.
	#[must_use]
	pub const fn root(&self) -> ChangeId {
		self.root
	}

	/// The store that keeps the log.
	#[must_use]
	pub const fn store(&self) -> &S {
		&self.store
	}

	/// The store that keeps the log, to begin and end a transaction around a call. What is
	/// written there directly, the log takes as it finds it.
	pub const fn store_mut(&mut self) -> &mut S {
		&mut self.store
	}

	/// The store that kept the log.
	#[must_use]
	pub fn into_store(self) -> S {
		self.store
	}

	/// Receives a change from `uploader`, with its sealed payload if it came, at the wall
	/// clock time `wall_millis`, and says what became of it, of its payload, and of the
	/// waiting changes it decided.
	///
	/// A change that the log holds already keeps the payload if the log lacked it. A change
	/// that it rejected before stays rejected.
	///
	/// # Errors
	///
	/// Returns an error if the store cannot be read or written. The call may then have
	/// written part of what it decided.
	pub fn receive(
		&mut self,
		change: Change,
		payload: Option<SealedPayload>,
		uploader: Uploader,
		wall_millis: u64,
	) -> Result<HeaderReceived, S::Error> {
		let id = change.id();
		let not_taken = if payload.is_some() {
			PayloadFate::NotTaken
		} else {
			PayloadFate::Absent
		};
		if let Some(why) = self.store.rejection(id)? {
			return Ok(HeaderReceived::only(
				HeaderVerdict::Rejected(why),
				not_taken,
			));
		}
		if self.is_held(id)? {
			let fate = match payload {
				Some(payload) => self.add_payload(&change, &payload)?,
				None => PayloadFate::Absent,
			};
			return Ok(HeaderReceived::only(HeaderVerdict::Held, fate));
		}
		match self.check_header(&change, wall_millis)? {
			Ok(()) => {}
			Err(Fault::Refused(error)) => {
				return Ok(HeaderReceived::only(
					HeaderVerdict::Refused(error),
					not_taken,
				));
			}
			Err(Fault::Rejected(why)) => return self.rejected(id, why, not_taken),
		}
		let (payload, fate) = match payload {
			None => (None, PayloadFate::Absent),
			Some(payload) if payload.hash() == *change.payload_hash() => {
				(Some(payload), PayloadFate::Kept)
			}
			Some(_) => (None, PayloadFate::Dropped),
		};
		if !self.parents_accepted(&change)? {
			if self.store.waiting_from(uploader)? >= self.waiting_limit {
				return Ok(HeaderReceived::only(
					HeaderVerdict::Refused(LogError::TooManyWaiting),
					not_taken,
				));
			}
			self.store.wait(&WaitingChange {
				change,
				uploader,
				since: wall_millis,
			})?;
			if let Some(payload) = &payload {
				self.store.keep_payload(id, payload)?;
			}
			return Ok(HeaderReceived::only(HeaderVerdict::Waiting, fate));
		}
		if let Err(why) = self.check_accepted(&change)? {
			return self.rejected(id, why, not_taken);
		}
		self.accept(&change)?;
		if let Some(payload) = &payload {
			self.store.keep_payload(id, payload)?;
		}
		let (accepted, rejected) = self.release(id)?;
		Ok(HeaderReceived {
			verdict: HeaderVerdict::Accepted,
			accepted,
			rejected,
			payload: fate,
		})
	}

	/// Receives the sealed payload of a change, which came apart from it, and says what
	/// became of it: the log keeps it if it holds the change, accepted or waiting, lacks its
	/// payload, and the payload's hash is the one the change's header holds.
	///
	/// # Errors
	///
	/// Returns an error if the store cannot be read or written.
	pub fn receive_payload(
		&mut self,
		id: ChangeId,
		payload: &SealedPayload,
	) -> Result<PayloadFate, S::Error> {
		let Some(change) = self.header(id)? else {
			return Ok(PayloadFate::NotTaken);
		};
		self.add_payload(&change, payload)
	}

	/// Keeps the payload of a change that the log holds, as [`HeaderLog::receive_payload`]
	/// says.
	fn add_payload(
		&mut self,
		change: &Change,
		payload: &SealedPayload,
	) -> Result<PayloadFate, S::Error> {
		let id = change.id();
		if self.store.has_payload(id)? {
			return Ok(PayloadFate::Duplicate);
		}
		if payload.hash() != *change.payload_hash() {
			return Ok(PayloadFate::Dropped);
		}
		self.store.keep_payload(id, payload)?;
		Ok(PayloadFate::Kept)
	}

	/// Where a change stands in the log, if the log knows it: accepted, waiting or
	/// rejected.
	///
	/// # Errors
	///
	/// Returns an error if the store cannot be read.
	pub fn status(&self, id: ChangeId) -> Result<Option<HeaderStatus>, S::Error> {
		if self.store.depth(id)?.is_some() {
			return Ok(Some(HeaderStatus::Accepted));
		}
		if let Some(waiting) = self.store.waiting(id)? {
			return Ok(Some(HeaderStatus::Waiting {
				uploader: waiting.uploader,
				since: waiting.since,
			}));
		}
		Ok(self.store.rejection(id)?.map(HeaderStatus::Rejected))
	}

	/// Whether the log holds a change, accepted or waiting.
	///
	/// # Errors
	///
	/// Returns an error if the store cannot be read.
	pub fn is_held(&self, id: ChangeId) -> Result<bool, S::Error> {
		Ok(self.store.depth(id)?.is_some() || self.store.waiting(id)?.is_some())
	}

	/// The header of a change that the log holds, accepted or waiting.
	///
	/// # Errors
	///
	/// Returns an error if the store cannot be read.
	pub fn header(&self, id: ChangeId) -> Result<Option<Change>, S::Error> {
		if let Some(change) = self.store.accepted(id)? {
			return Ok(Some(change.into_owned()));
		}
		Ok(self
			.store
			.waiting(id)?
			.map(|waiting| waiting.into_owned().change))
	}

	/// The sealed payload of a change that the log holds, if it holds that too.
	///
	/// # Errors
	///
	/// Returns an error if the store cannot be read.
	pub fn payload(&self, id: ChangeId) -> Result<Option<SealedPayload>, S::Error> {
		Ok(self.store.payload(id)?.map(std::borrow::Cow::into_owned))
	}

	/// What an accepted change purges: the changes, secret statements and sealed blobs that
	/// its header names. Whether the purge counts, the log cannot tell.
	///
	/// # Errors
	///
	/// Returns an error if the store cannot be read.
	pub fn purges_of(&self, id: ChangeId) -> Result<Option<Purges>, S::Error> {
		Ok(self
			.store
			.accepted(id)?
			.map(|change| change.purges().clone()))
	}

	/// What an accepted change restores, as its header names it.
	///
	/// # Errors
	///
	/// Returns an error if the store cannot be read.
	pub fn restores_of(&self, id: ChangeId) -> Result<Option<Restores>, S::Error> {
		Ok(self
			.store
			.accepted(id)?
			.map(|change| change.restores().clone()))
	}

	/// The waiting changes that have waited for [`MAX_WAIT_MILLIS`] or longer at the wall
	/// clock time `wall_millis`, the earliest first.
	///
	/// # Errors
	///
	/// Returns an error if the store cannot be read.
	pub fn expired(&self, wall_millis: u64) -> Result<Vec<ChangeId>, S::Error> {
		match wall_millis.checked_sub(MAX_WAIT_MILLIS) {
			Some(until) => self.store.waiting_until(until),
			None => Ok(Vec::new()),
		}
	}

	/// Drops the waiting changes that [`HeaderLog::expired`] gives, with their payloads, and
	/// returns them. They are not rejected: the log takes them if they come again. The
	/// changes that wait on them wait on, until they expire too.
	///
	/// # Errors
	///
	/// Returns an error if the store cannot be read or written.
	pub fn drop_expired(&mut self, wall_millis: u64) -> Result<Vec<ChangeId>, S::Error> {
		let expired = self.expired(wall_millis)?;
		for &id in &expired {
			self.drop_waiting(id)?;
		}
		Ok(expired)
	}

	/// Drops a waiting change, with its payload, as [`HeaderLog::drop_expired`] does, and
	/// returns whether it waited.
	///
	/// # Errors
	///
	/// Returns an error if the store cannot be read or written.
	pub fn drop_waiting(&mut self, id: ChangeId) -> Result<bool, S::Error> {
		if self.store.unwait(id)?.is_none() {
			return Ok(false);
		}
		self.store.drop_payload(id)?;
		Ok(true)
	}

	/// The checks of a change's header that need nothing of its parents but whether they
	/// were rejected: steps 2 to 7 of [Log], section 2. Reading the change was step 1.
	///
	/// [Log]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/log.md#2-accepting-changes
	fn check_header(
		&self,
		change: &Change,
		wall_millis: u64,
	) -> Result<Result<(), Fault>, S::Error> {
		if change.space() != self.space {
			return Ok(Err(Fault::Refused(LogError::OtherSpace)));
		}
		if let Err(error) = change.verify() {
			return Ok(Err(Fault::Refused(error)));
		}
		let governing = change.kind() == Kind::Governing;
		if governing && (!change.sealed().is_empty() || change.purges_or_restores()) {
			return Ok(Err(Fault::Refused(LogError::MixedGoverning)));
		}
		if governing && change.epoch() != 0 {
			return Ok(Err(Fault::Rejected(Rejection::GoverningEpoch)));
		}
		if let Err(error) = self.clock.check(change.timestamp(), wall_millis) {
			return Ok(Err(Fault::Refused(error.into())));
		}
		for &parent in change.parents() {
			if self.store.rejection(parent)?.is_some() {
				return Ok(Err(Fault::Rejected(Rejection::RejectedParent)));
			}
		}
		if change.parents().is_empty() {
			// Until the first change comes, every other change without parents is refused,
			// so that the first is taken when it comes; then each is rejected.
			let founded = self.store.depth(self.root)?.is_some();
			if change.id() != self.root && !founded {
				return Ok(Err(Fault::Refused(LogError::UnexpectedRoot)));
			}
			if !governing {
				return Ok(Err(Fault::Rejected(Rejection::UngovernedRoot)));
			}
			if founded {
				return Ok(Err(Fault::Rejected(Rejection::SecondRoot)));
			}
		}
		Ok(Ok(()))
	}

	fn parents_accepted(&self, change: &Change) -> Result<bool, S::Error> {
		for &parent in change.parents() {
			if self.store.depth(parent)?.is_none() {
				return Ok(false);
			}
		}
		Ok(true)
	}

	/// Checks a change whose parents are all accepted: it must be later than each of them,
	/// and purge or restore only changes it builds on that do not govern the space, and
	/// statements sealed in changes it builds on. A change that restores is an ordinary one
	/// that purges and seals nothing.
	///
	/// A statement that a faulty replica sealed in several changes may be purged where any
	/// of them is an ancestor: a replica takes the earliest that counts, which only the
	/// space's keys tell, so the log takes what a replica may take.
	fn check_accepted(&self, change: &Change) -> Result<Result<(), Rejection>, S::Error> {
		for &parent in change.parents() {
			if self
				.store
				.accepted(parent)?
				.is_some_and(|parent| change.timestamp() <= parent.timestamp())
			{
				return Ok(Err(Rejection::NotAfterParents));
			}
		}
		let restores = change.restores();
		if !restores.is_empty()
			&& (change.kind() != Kind::Ordinary
				|| !change.purges().is_empty()
				|| !change.sealed().is_empty())
		{
			return Ok(Err(Rejection::InvalidPurge));
		}
		let mut among = BTreeSet::new();
		let mut statements = Vec::new();
		for named in [change.purges(), restores] {
			for &purged in &named.changes {
				if self
					.store
					.accepted(purged)?
					.is_none_or(|purged| purged.kind() != Kind::Ordinary)
				{
					return Ok(Err(Rejection::InvalidPurge));
				}
				among.insert(purged);
			}
			for &statement in &named.statements {
				let sealing = self.store.sealing(statement)?;
				if sealing.is_empty() {
					return Ok(Err(Rejection::InvalidPurge));
				}
				among.extend(sealing.iter().copied());
				statements.push(sealing);
			}
		}
		if among.is_empty() {
			return Ok(Ok(()));
		}
		let parents: Vec<ChangeId> = change.parents().iter().copied().collect();
		let found = self.store.ancestors_among(&parents, &among)?;
		let changes_found = [change.purges(), restores]
			.iter()
			.all(|named| named.changes.iter().all(|id| found.contains(id)));
		let statements_found = statements
			.iter()
			.all(|sealing| sealing.iter().any(|id| found.contains(id)));
		Ok(if changes_found && statements_found {
			Ok(())
		} else {
			Err(Rejection::InvalidPurge)
		})
	}

	/// Accepts a change whose parents are all accepted, one deeper than the deepest.
	fn accept(&mut self, change: &Change) -> Result<(), S::Error> {
		let mut deepest = 0;
		for &parent in change.parents() {
			deepest = deepest.max(self.store.depth(parent)?.unwrap_or(0));
		}
		self.store.accept(change, deepest + 1)
	}

	/// Accepts the waiting changes that the accepted change `id` completes, then those that
	/// they complete, and so on; a waiting change that fails the checks that waited for its
	/// parents is rejected, with what builds on it. Returns the changes accepted, `id`
	/// first, and those rejected.
	fn release(&mut self, id: ChangeId) -> Result<Decided, S::Error> {
		let mut accepted = vec![id];
		let mut rejected = Vec::new();
		let mut completed = vec![id];
		while let Some(parent) = completed.pop() {
			for child in self.store.waiting_on(parent)? {
				let ready = match self.store.waiting(child)? {
					Some(waiting) => self.parents_accepted(&waiting.change)?,
					None => false,
				};
				if !ready {
					continue;
				}
				let Some(waiting) = self.store.unwait(child)? else {
					continue;
				};
				match self.check_accepted(&waiting.change)? {
					Ok(()) => {
						self.accept(&waiting.change)?;
						accepted.push(child);
						completed.push(child);
					}
					Err(why) => rejected.extend(self.reject(child, why)?),
				}
			}
		}
		Ok((accepted, rejected))
	}

	/// Rejects a change for good, and says so, with the changes rejected along.
	fn rejected(
		&mut self,
		id: ChangeId,
		why: Rejection,
		payload: PayloadFate,
	) -> Result<HeaderReceived, S::Error> {
		let rejected = self.reject(id, why)?;
		Ok(HeaderReceived {
			verdict: HeaderVerdict::Rejected(why),
			accepted: Vec::new(),
			rejected,
			payload,
		})
	}

	/// Rejects a change for good, and with it every waiting change that builds on it, with
	/// their payloads. Returns them, the change first.
	fn reject(
		&mut self,
		id: ChangeId,
		why: Rejection,
	) -> Result<Vec<(ChangeId, Rejection)>, S::Error> {
		let mut rejected = Vec::new();
		let mut to_reject = vec![(id, why)];
		while let Some((id, why)) = to_reject.pop() {
			if self.store.rejection(id)?.is_some() {
				continue;
			}
			self.store.unwait(id)?;
			self.store.drop_payload(id)?;
			for child in self.store.waiting_on(id)? {
				to_reject.push((child, Rejection::RejectedParent));
			}
			self.store.reject(id, why)?;
			rejected.push((id, why));
		}
		Ok(rejected)
	}
}
