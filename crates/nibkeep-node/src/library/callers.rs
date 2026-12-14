//! Who may call the replica's endpoint to sync, as the library said when it was last read:
//! so that the holder of the sync role refuses a stranger before it opens the library
//! ([technical design](https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#105-the-sync-role)).

use std::collections::{BTreeMap, BTreeSet};

use nibkeep_base::{EntityId, SpaceId};
use nibkeep_crypto::{KeyId, ShortKey, VerifyingKey};
use nibkeep_governance::RecoveryListing;

use super::Library;

/// Who may call the replica's endpoint to sync: more than a sync answers, never fewer.
#[derive(Clone, Debug, Default)]
pub(crate) struct Callers {
	/// Whether anyone may, as a space could not be read: the sync then decides.
	anyone: bool,
	/// How many spaces the library holds, groups too.
	spaces: usize,
	/// The endpoints of the replicas that the replica syncs with.
	endpoints: BTreeSet<[u8; 32]>,
	/// The keys that the spaces held here list, revoked ones too, as a replica revoked
	/// may be heard.
	keys: BTreeSet<KeyId>,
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
				callers.endpoints = peers.iter().filter_map(|peer| peer.endpoint).collect();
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
	pub(crate) const fn endpoints(&self) -> &BTreeSet<[u8; 32]> {
		&self.endpoints
	}

	/// Whether the endpoint is one of a replica that the replica syncs with: a connection
	/// proves it, so it costs no more to tell.
	pub(crate) fn knows_endpoint(&self, endpoint: &[u8; 32]) -> bool {
		self.anyone || self.endpoints.contains(endpoint)
	}

	/// Whether a caller whose hello proves `key`, with `listings` by a recovery code, may
	/// sync: a space lists its key, or a listing of its key by a code that stands in a space
	/// verifies, as a sync takes it. At most one signature is checked for each space.
	pub(crate) fn admits(&self, key: &ShortKey, listings: &[RecoveryListing]) -> bool {
		if self.anyone || self.keys.contains(&key.id()) {
			return true;
		}
		let mut tried = BTreeSet::new();
		listings.iter().any(|listing| {
			listing.key == key.id()
				&& self
					.codes
					.get(&listing.space)
					.is_some_and(|codes| codes.contains(&listing.code_record()))
				&& tried.insert(listing.space)
				&& listing.verifies()
		})
	}
}
