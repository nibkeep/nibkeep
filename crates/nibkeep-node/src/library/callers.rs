//! Who may call the replica's endpoint to sync, as the library said when it was last read:
//! so that the holder of the sync role refuses a stranger before it opens the library
//! ([technical design](https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#105-the-sync-role)).

use std::collections::{BTreeMap, BTreeSet};

use nibkeep_base::{EntityId, SpaceId};
use nibkeep_crypto::{KeyId, ShortKey, VerifyingKey};
use nibkeep_governance::RecoveryListing;

use super::Library;
use super::sync::Replica;

/// A caller that may sync, as the holder counts its syncs: a replica that has many endpoints,
/// or that states one after another, or a code that introduces many devices, is one all the
/// same; but whoever calls from an endpoint in a replica's record, which proves no key yet,
/// counts apart from whoever proves that replica's key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Caller {
	/// How it is known.
	pub(crate) known: Known,
	/// Whether it is a replica of the person's own, not revoked: in no doubt.
	pub(crate) is_own: bool,
}

/// How a caller is known.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Known {
	/// By an endpoint, which the connection proves, in the record of this replica, with which
	/// this one syncs.
	Record(EntityId),
	/// By a key that its hello proves, from another endpoint.
	Key(KeyId),
	/// By the record of the recovery code that introduces it.
	Code(EntityId),
}

/// Who may call the replica's endpoint to sync: more than a sync answers, never fewer.
#[derive(Clone, Debug, Default)]
pub(crate) struct Callers {
	/// Whether anyone may, as a space could not be read: the sync then decides.
	anyone: bool,
	/// How many spaces the library holds, groups too.
	spaces: usize,
	/// The endpoints of the replicas that the replica syncs with, each with those whose
	/// records state it: the person's own first.
	endpoints: BTreeMap<[u8; 32], Vec<Caller>>,
	/// The keys that the spaces held here list, revoked ones too, as a replica revoked
	/// may be heard.
	keys: BTreeSet<KeyId>,
	/// The keys of the person's own replicas among those, but the revoked.
	own_keys: BTreeSet<KeyId>,
	/// The records of the recovery codes that stand in each space, by which a new device of
	/// a member's introduces itself.
	codes: BTreeMap<SpaceId, BTreeSet<EntityId>>,
}

impl Library {
	/// Who may call the replica's endpoint to sync: the replicas that a space held here
	/// lists, by endpoint or by key, and a new device that a recovery code that stands in a
	/// space introduces. Its own replica is not among them.
	pub(crate) fn callers(&self) -> Callers {
		let mut callers = Callers {
			spaces: self.spaces.len(),
			..Callers::default()
		};
		let own = self.replica.signing.id();
		match self.peers() {
			Ok(peers) => {
				let is_own = |peer: &&Replica| peer.shared.is_none();
				callers.own_keys = (peers.iter().filter(is_own))
					.filter_map(|peer| peer.signing.as_ref().map(VerifyingKey::id))
					.collect();
				for peer in &peers {
					let Some(endpoint) = peer.endpoint else {
						continue;
					};
					let caller = Caller {
						known: Known::Record(peer.id),
						is_own: is_own(&peer),
					};
					callers.endpoints.entry(endpoint).or_default().push(caller);
				}
				for callers in callers.endpoints.values_mut() {
					callers.sort_by_key(|caller| !caller.is_own);
				}
			}
			Err(_) => callers.anyone = true,
		}
		for (&id, open) in &self.spaces {
			let log = open.stored.log();
			let Ok(roster) = log.roster(&open.keys) else {
				callers.anyone = true;
				continue;
			};
			for replica in roster.replicas() {
				callers
					.keys
					.extend(roster.keys_of(replica).iter().map(VerifyingKey::id));
			}
			match self.code_recipients(id, &roster, &[]) {
				Ok(codes) if codes.is_empty() => {}
				Ok(codes) => {
					callers
						.codes
						.insert(id, codes.iter().map(|code| code.record).collect());
				}
				Err(_) => callers.anyone = true,
			}
		}
		callers.keys.remove(&own);
		callers.endpoints.remove(&self.endpoint());
		callers
	}
}

impl Callers {
	/// How many spaces the library holds, groups too.
	pub(crate) const fn spaces(&self) -> usize {
		self.spaces
	}

	/// The endpoints of the replicas that the replica syncs with.
	pub(crate) fn endpoints(&self) -> BTreeSet<[u8; 32]> {
		self.endpoints.keys().copied().collect()
	}

	/// Whom a sync from this endpoint may count for: the replicas that the replica syncs with
	/// whose records state it, the person's own first. A connection proves the endpoint, so it
	/// costs no more to tell. Any may state another's endpoint, which takes no place from that
	/// one, as the sync counts for whichever of them has one. None for another endpoint.
	pub(crate) fn at_endpoint(&self, endpoint: &[u8; 32]) -> &[Caller] {
		(self.endpoints.get(endpoint)).map_or(&[], Vec::as_slice)
	}

	/// The caller whose hello proves `key`, with `listings` by a recovery code, if it may
	/// sync: a space lists its key, or a listing of its key by a code that stands in a space
	/// verifies, as a sync takes it. At most one signature is checked for each space.
	pub(crate) fn admits(&self, key: &ShortKey, listings: &[RecoveryListing]) -> Option<Caller> {
		let key = key.id();
		if self.keys.contains(&key) {
			return Some(Caller {
				known: Known::Key(key),
				is_own: self.own_keys.contains(&key),
			});
		}
		let mut tried = BTreeSet::new();
		let introduces = |listing: &&RecoveryListing| {
			listing.key == key
				&& self
					.codes
					.get(&listing.space)
					.is_some_and(|codes| codes.contains(&listing.code_record()))
				&& tried.insert(listing.space)
				&& listing.verifies()
		};
		let known = match listings.iter().find(introduces) {
			Some(listing) => Known::Code(listing.code_record()),
			None if self.anyone => Known::Key(key),
			None => return None,
		};
		Some(Caller {
			known,
			is_own: false,
		})
	}
}
