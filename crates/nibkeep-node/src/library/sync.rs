//! The library's replicas, and what pairing and syncing read and change: the list of
//! replicas in the personal space, a new replica's records, and each space's changes, keys
//! and blobs ([Sync](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/sync.md), [Identity](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/identity.md#3-a-new-replica)).

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, Instant};

use getrandom::SysRng;
use getrandom::rand_core::UnwrapErr;
use nibkeep_base::{EntityId, Hash, MailboxId, SpaceId, StatementId};
use nibkeep_crypto::rand_core::CryptoRng;
use nibkeep_crypto::{
	DecryptionKey, Ed25519Signature, Key, KeyId, ShortKey, SigningKey, VerifyingKey,
};
use nibkeep_governance::{
	ENCRYPTION_KEY, ENDPOINT, Grant, JoinRequest, Listing, MAX_NAME_LEN, NewReplica,
	RecoveryListing, SealedSpaceKey, encryption_key_text, endpoint_of_text, endpoint_secret,
	endpoint_text,
};
use nibkeep_keys::{
	CompartmentKey, KeyFile, NewProtection, ReplicaKeys, SealedSecrets, SecretsKeys, SpaceKeyMap,
};
use nibkeep_log::{ChangeId, LogError, Parcel, Received, SaidOfBlob, WrappedBlobKey, WrappedKey};
use nibkeep_model::{Operation, Statement, Value, fields};
use nibkeep_store::{Going, PartBytes, StoreError, log_path};
use nibkeep_sync::{Challenge, Holder, Holding, Peer, Sponsoring};

use super::opening::Holds;
use super::planner::Keeps;
use super::readable::Unreadable;
use super::removal::{Removals, answer_from};
use super::secrets::SecretsState;
use super::taking::NewDevice;
use super::{INFO, KEYS, Library, Space, code_types, new_replica_folder};
use crate::NodeError;
use crate::info::Info;
use crate::role::Records;

/// A replica of the library, as its personal space lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
#[expect(
	clippy::struct_excessive_bools,
	reason = "each says something apart of the replica, which lists show apart"
)]
pub struct Replica {
	/// The replica.
	pub id: EntityId,
	/// Its name: the name of the app that keeps it.
	pub name: Option<String>,
	/// Its device.
	pub device: Option<EntityId>,
	/// Its device's name.
	pub device_name: Option<String>,
	/// Its endpoint ID, which the others connect to, if it has one.
	pub endpoint: Option<[u8; 32]>,
	/// Where it is reached over the Internet, its addresses and its relay, as its own keys
	/// state them, if anywhere.
	pub addresses: super::addresses::Addresses,
	/// Its verifying key.
	pub signing: Option<VerifyingKey>,
	/// Whether it is this replica.
	pub this: bool,
	/// Whether it was revoked, every key of it: no replica sends it anything, and of its
	/// changes only those that every replica which revoked it had count.
	pub revoked: bool,
	/// Whether, revoked, it could still revoke back the replicas that revoked it, which were
	/// all added after it, and stay, as of two that revoke each other the one added first
	/// does: a revocation from a replica added before it ends that
	/// ([`Library::revoking_back`]). Never an AI agent's, whose revocations do not count.
	pub may_revoke_back: bool,
	/// Whether its record was deleted, which keeps it from nothing: only revoking does.
	pub deleted: bool,
	/// Whether it is an AI agent's, as the change that listed its key says.
	pub ai_agent: bool,
	/// How many of its changes are set aside in the personal space, waiting for review.
	pub set_aside: usize,
	/// Whether it holds the secrets: the records give it the secrets keys.
	pub holds_secrets: bool,
	/// Whether the records give it any secrets key at all, by whichever replica, so that it
	/// may read the secrets: what revoking it cannot take back. A replica that turned against
	/// its user can stop holding them, as the records say, by listing a key on its record.
	pub given_secrets: bool,
	/// Whether it asked for the secrets, and was not given them yet: it holds none, or holds
	/// its own apart.
	pub asks_for_secrets: bool,
	/// The replica it takes the secrets from: the one it asked, or itself.
	pub secrets_from: Option<EntityId>,
	/// Whether it holds the secrets apart from this replica: both hold them, and neither
	/// holds a key that the other does, as when the two set them up at the same time, until
	/// the person settles them
	/// ([technical design](https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#12-secrets)).
	pub secrets_apart: bool,
	/// For another user's replica, a shared space that lists it, with which this replica
	/// syncs it; `None` for the user's own.
	pub shared: Option<SpaceId>,
	/// For another user's replica, the name of the member it is of there.
	pub member: Option<String>,
	/// How the person marked its device: as an archive node, and as kept away from home;
	/// for another user's replica, unmarked, as only its own account says.
	pub marks: super::accounts::DeviceMarks,
}

impl Replica {
	/// Another member's replica, as a shared space lists it.
	pub(crate) fn of_member(
		(space, member): (SpaceId, Option<&str>),
		replica: &super::members::MemberReplica,
	) -> Self {
		Self {
			id: replica.record,
			name: replica.app.clone(),
			device: None,
			device_name: replica.device.clone(),
			endpoint: replica.endpoint,
			addresses: super::addresses::Addresses::default(),
			signing: Some(replica.signing.clone()),
			this: false,
			revoked: replica.revoked,
			may_revoke_back: false,
			deleted: false,
			ai_agent: replica.ai_agent,
			set_aside: 0,
			holds_secrets: false,
			given_secrets: false,
			asks_for_secrets: false,
			secrets_from: None,
			secrets_apart: false,
			shared: Some(space),
			member: member.map(str::to_owned),
			marks: super::accounts::DeviceMarks::default(),
		}
	}
}

impl Library {
	/// The 32-byte secret of this replica's endpoint key, derived from its signing key.
	pub(crate) fn endpoint_secret(&self) -> Key {
		endpoint_secret(&self.replica.signing)
	}

	/// This replica's endpoint ID.
	#[must_use]
	pub fn endpoint(&self) -> [u8; 32] {
		endpoint_of(&self.endpoint_secret())
	}

	/// The replicas that the personal space's counting governing changes list, with what
	/// their records say of them, revoked and deleted ones too, as all of them but the
	/// revoked sync: this one first, then the others by ID.
	///
	/// # Errors
	///
	/// Returns an error if the personal space cannot be read.
	pub fn replicas(&self) -> Result<Vec<Replica>, NodeError> {
		let personal = &self.spaces[&self.info.personal];
		let roster = personal.stored.log().roster(&personal.keys)?;
		let log = personal.stored.log();
		let state = log.state();
		let name = |entity: EntityId| {
			super::entities::display_name(state, &personal.types, &self.languages, entity)
		};
		// The changes set aside, by the key that signed them.
		let mut set_aside: std::collections::BTreeMap<[u8; 32], usize> =
			std::collections::BTreeMap::new();
		for id in log.set_aside_changes()? {
			if let Some(change) = log.change(id)? {
				*set_aside.entry(*change.author().as_bytes()).or_default() += 1;
			}
		}
		let holders = roster.secrets_holders();
		let apart = self.secrets_apart_with(self.info.personal, &roster)?;
		let mut addresses = self.addresses_by_key(
			&roster
				.replicas()
				.filter_map(|id| roster.keys_of(id).first().map(VerifyingKey::id))
				.collect::<Vec<_>>(),
		);
		let mut replicas = Vec::new();
		for id in roster.replicas() {
			// What the record says only names it: a record without a type, or deleted, or
			// another owner's, is of a replica all the same.
			let record = nibkeep_governance::replica(state, id)?;
			let keys = roster.keys_of(id);
			let mut revoked = true;
			let mut may_revoke_back = false;
			let mut ai_agent = false;
			for key in keys {
				revoked &= log.is_revoked(key, &personal.keys)?;
				may_revoke_back |= log.may_revoke_back(key, &personal.keys)?;
				ai_agent |= log.is_ai_agent(key, &personal.keys)?;
			}
			let device = record.as_ref().and_then(|record| record.device);
			replicas.push(Replica {
				id,
				name: name(id)?,
				device,
				device_name: device.map(name).transpose()?.flatten(),
				endpoint: record.as_ref().and_then(|record| record.endpoint),
				addresses: keys
					.first()
					.and_then(|key| addresses.remove(&key.id()))
					.unwrap_or_default(),
				signing: keys.first().cloned(),
				this: id == self.info.replica,
				revoked,
				may_revoke_back: revoked && may_revoke_back && !ai_agent,
				deleted: record.is_none_or(|record| record.deleted),
				ai_agent,
				set_aside: keys
					.iter()
					.filter_map(|key| set_aside.get(key.id().as_bytes()))
					.sum(),
				holds_secrets: holders.contains(&id),
				given_secrets: roster.given_any_secrets(id),
				asks_for_secrets: roster.asks_for_secrets(id, &holders),
				secrets_from: roster.secrets_from(id),
				secrets_apart: apart.contains(&id),
				shared: None,
				member: None,
				marks: device
					.map(|device| self.device_marks(device))
					.transpose()?
					.unwrap_or_default(),
			});
		}
		replicas.sort_by_key(|replica| (!replica.this, replica.id));
		Ok(replicas)
	}

	/// The replicas to sync with: the user's other replicas, then those of other members of
	/// the shared spaces that this replica is listed in, each with an endpoint and not
	/// revoked.
	///
	/// # Errors
	///
	/// Returns an error if a space cannot be read.
	pub fn peers(&self) -> Result<Vec<Replica>, NodeError> {
		let own = self.replica.signing.id();
		let mut peers: Vec<Replica> = self
			.replicas()?
			.into_iter()
			.filter(|replica| {
				!replica.this
					&& !replica.revoked
					&& replica.endpoint.is_some()
					&& replica.signing.as_ref().map(VerifyingKey::id) != Some(own)
			})
			.collect();
		let others: Vec<Replica> = self
			.other_members_replicas()
			.into_iter()
			.filter(|other| !peers.iter().any(|peer| peer.signing == other.signing))
			.collect();
		let mut addresses = self.addresses_by_key(
			&others
				.iter()
				.filter_map(|other| other.signing.as_ref().map(VerifyingKey::id))
				.collect::<Vec<_>>(),
		);
		for mut other in others {
			if let Some(key) = &other.signing {
				other.addresses = addresses.remove(&key.id()).unwrap_or_default();
			}
			if !peers.iter().any(|peer| peer.signing == other.signing) {
				peers.push(other);
			}
		}
		Ok(peers)
	}

	/// Makes sure that this replica's record has its current encryption key and endpoint ID,
	/// which an AI agent may have taken away, and that its other spaces state the addresses
	/// that the personal space does.
	/// An AI agent's replica, which may not write them, leaves them to the replica that paired
	/// it.
	///
	/// # Errors
	///
	/// Returns an error if the personal space cannot be read or the change saved.
	pub fn record_own_endpoint(
		&mut self,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<(), NodeError> {
		if self.is_ai_agent()? {
			return Ok(());
		}
		let personal = &self.spaces[&self.info.personal];
		let roster = personal.stored.log().roster(&personal.keys)?;
		let state = personal.stored.log().state();
		let endpoint = self.endpoint();
		let mut operations = Vec::new();
		if roster.encryption_of(self.info.replica).is_none() {
			operations.push(Operation::assert(Statement::new(
				StatementId::random(rng),
				self.info.replica,
				ENCRYPTION_KEY,
				Value::Text(encryption_key_text(
					&self.replica.decryption.encryption_key(),
				)),
			)));
		}
		// Read as the record reads it, the first that is an endpoint ID, but also where the
		// record is no longer a replica's, which an infected device of the user's can make
		// it: else this replica would state its endpoint again at every sync.
		let stated = state.current(self.info.replica, &ENDPOINT)?;
		let first = stated
			.iter()
			.filter_map(|statement| statement.value.as_text())
			.find_map(endpoint_of_text);
		if first != Some(endpoint) {
			let current: Vec<StatementId> = stated.iter().map(|statement| statement.id).collect();
			operations.push(Operation::replace(
				Statement::new(
					StatementId::random(rng),
					self.info.replica,
					ENDPOINT,
					Value::Text(endpoint_text(&endpoint)),
				),
				current,
			));
		}
		if !operations.is_empty() {
			self.commit(self.info.personal, operations, wall_millis, rng)?;
		}
		// The addresses it states in the personal space, in its other spaces too. A space
		// that cannot take them now keeps nobody from syncing: they follow next time.
		let _ = self.keep_addresses_in_step(wall_millis, rng);
		Ok(())
	}

	/// What to grant a replica that asks to join, and the operations that record it, as
	/// the identity specification says: who it is, and every space key sealed to it, and for
	/// an AI agent's replica, that it is one, named after the AI agent. This replica's own
	/// record gets its encryption key and endpoint ID first, if it lacks them, and the keys it
	/// holds.
	fn prepare_replica(
		&mut self,
		request: &JoinRequest,
		(endpoint, ai_agent, give_secrets): (&[u8; 32], Option<&str>, bool),
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<(Grant, Vec<Operation>, AskedFor), NodeError> {
		self.record_own_endpoint(wall_millis, rng)?;
		// So that the new replica knows which keys this one holds, and gives it none of them.
		self.give_keys(self.info.personal, wall_millis, rng)?;
		// The new replica's record is derived from the space and its key, as the keys are
		// sealed to it.
		let replica = nibkeep_governance::replica_record(self.info.personal, &request.signing);
		// Only the personal space's keys: the others reach a new replica as they reach every
		// replica of the user, through the personal space, once it asks to be listed there,
		// and never an AI agent's.
		let personal_keys: std::collections::BTreeMap<_, _> = self
			.replica
			.spaces
			.iter()
			.filter(|(space, _)| **space == self.info.personal)
			.map(|(space, keys)| (*space, keys.clone()))
			.collect();
		let sealed =
			nibkeep_governance::seal_space_keys(&request.encryption, replica, &personal_keys, rng);
		// Its records state the keys of the personal space it is granted, as sealed, but key
		// 0, which every replica holds, and keys whose rotation does not count, which no
		// replica writes with: so that a statement of a key never makes it count.
		let personal = self.info.personal;
		let roster = self.roster(personal)?;
		let mut makers = super::revocation::Makers::of(self.space(personal)?);
		let mut granted: Vec<SealedSpaceKey> = Vec::new();
		for (epoch, sealed) in sealed
			.iter()
			.filter(|space| space.space == personal)
			.flat_map(|space| &space.keys)
		{
			let Some(key) = self
				.replica
				.spaces
				.get(&personal)
				.and_then(|keys| keys.get(epoch))
			else {
				continue;
			};
			let hash = nibkeep_crypto::key_hash(key);
			if (makers.rotation(roster.rotations(*epoch, &hash))?).is_some() {
				granted.push(SealedSpaceKey {
					epoch: *epoch,
					hash,
					sealed: sealed.clone(),
				});
			}
		}
		drop(makers);
		// It asks this replica for the secrets, if the records say that this one holds them,
		// and is given them, if the person chose to, and they are unlocked; it states itself
		// that it asks, after its first sync, as only its own key may. A key that the
		// library's passphrase opens would make the two layers one.
		let asks = match &request.secrets {
			Some(key) if *key == request.encryption => {
				return Err(NodeError::Damaged(
					"the new replica asks for the secrets with the key of its replica".to_owned(),
				));
			}
			Some(key) if ai_agent.is_none() && self.secrets_state()? == SecretsState::Here => {
				let unlocked = give_secrets && self.unlock_kept_secrets()?;
				if unlocked {
					// Records that do not say yet that this replica holds them say so now.
					self.settle_secrets(wall_millis, rng)?;
				}
				let own = self.info.replica;
				let holds = self.roster(personal)?.secrets_holders().contains(&own);
				let given = if unlocked && holds {
					let held = self.space(personal)?.keys.secrets_keys();
					super::secrets::sealed_secrets_keys(held, (personal, replica), key, rng)
				} else {
					Vec::new()
				};
				holds.then_some(given)
			}
			_ => None,
		};
		let asked_for = match &asks {
			None => AskedFor::Nothing,
			Some(given) if given.is_empty() => AskedFor::Secrets,
			Some(_) => AskedFor::SecretsGiven,
		};
		let added = nibkeep_governance::add_replica(
			&NewReplica {
				space: personal,
				user: self.info.user,
				signing: &request.signing,
				encryption: &request.encryption,
				endpoint,
				device: &request.device,
				app: ai_agent.unwrap_or(&request.app),
				keys: &granted,
				ai_agent: ai_agent.is_some(),
				given: asks.as_deref().unwrap_or_default(),
				// Its key signs its listing once it knows who it is, from the grant.
				listing: None,
			},
			rng,
		);
		let mut operations = added.governing;
		operations.extend(added.operations);
		let grant = Grant {
			chosen: Vec::new(),
			asks_first: false,
			user: self.info.user,
			device: added.device,
			replica: added.replica,
			space: personal,
			sponsor: self.replica.signing.verifying_key(),
			keys: sealed,
			ai_agent: ai_agent.is_some(),
		};
		Ok((grant, operations, asked_for))
	}

	/// Revokes a replica that pairing added, after its first sync failed: the pairing
	/// failed, and as it got the space keys, the personal space gets a new key. Its records
	/// and its device's are deleted too, so that they are not listed.
	pub(crate) fn forget_replica(
		&mut self,
		grant: &Grant,
		key: &VerifyingKey,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<(), NodeError> {
		self.revoke_key(grant.replica, key, wall_millis, rng)?;
		let operations = [grant.replica, grant.device]
			.into_iter()
			.map(|entity| {
				Operation::assert(Statement::new(
					StatementId::random(rng),
					entity,
					fields::DELETED,
					Value::Boolean(true),
				))
			})
			.collect();
		self.commit(self.info.personal, operations, wall_millis, rng)
	}
}

/// The public half of an endpoint key, an Ed25519 key: the endpoint's ID.
pub(crate) fn endpoint_of(secret: &Key) -> [u8; 32] {
	nibkeep_net::endpoint_of(secret.expose_bytes())
}

/// The library as a sync reads and changes it.
pub struct Syncing<'a> {
	library: &'a mut Library,
	/// The key that a new replica trusts for its first sync, for spaces that list no replica
	/// yet: its sponsor's.
	trusted: Option<KeyId>,
	/// The peer that introduced itself with its listings by a recovery code, and the spaces
	/// and groups where a code that stands here signed its listing, which sync with it as
	/// with their replicas.
	introduced: Option<(KeyId, BTreeSet<SpaceId>)>,
	/// The wall clock, read as each change arrives.
	now: &'a dyn Fn() -> u64,
	/// How many blobs and ordinary payloads were refused, as the disk would have had too
	/// little room left, of those that this replica lacked.
	refused: usize,
	/// How many changes, wrapped keys and blobs came that this replica lacked.
	came: usize,
	/// How many bytes the disk had free, as last read, less what was received since.
	free: Option<u64>,
	/// For each space, the peers that it ended, as found since a governing change last came:
	/// what ended them, and what they may still get.
	ended: RefCell<BTreeMap<SpaceId, EndedPeers>>,
	/// The batch that saves together what is received of a space, if one is open.
	batch: Option<Receiving>,
	/// Random numbers for the envelopes of this replica's pages of accounts.
	rng: UnwrapErr<SysRng>,
	/// Pages of accounts received and checked, kept together when the batch ends.
	pages: Vec<(SpaceId, nibkeep_store::StoredPage)>,
	/// The sealed blobs received, each read whole as it came, with when: checks, recorded
	/// together as the space's sync ends.
	received_checks: Vec<(SpaceId, Hash, u64)>,
	/// The spaces that received blobs since the last were saved.
	gathering: BTreeSet<SpaceId>,
	/// The spaces that sealed blobs came into, and that were not finished since.
	blobs_came: BTreeSet<SpaceId>,
	/// What the replica keeps of each space's blobs, as worked out for this sync: again only
	/// once changes or keys came since, which may change what its files are.
	plan: Option<BTreeMap<SpaceId, Keeps>>,
	/// The sealed blobs, each of a space, that were found to be of contents which the plan does
	/// not keep, so that none of their keys is opened again until there is another plan.
	unkept: BTreeSet<(SpaceId, Hash)>,
	/// The records of the sync role, opened once the other replica asks for proofs, which
	/// hold what was proved, or once this one syncs with a mailbox, which hold what it is
	/// still to offer that.
	records: Option<Records>,
	/// The blobs that it is to offer the mailbox that it syncs with, by space, as it read them.
	offers: BTreeMap<SpaceId, BTreeSet<Hash>>,
	/// The packs that it offers the mailbox besides, by space, to learn whether it holds them,
	/// and those of them that it does.
	packs: BTreeMap<SpaceId, BTreeSet<Hash>>,
	packs_there: BTreeMap<SpaceId, BTreeSet<Hash>>,
	/// The pass of removals whose challenges this sync puts to the other replica, if one is.
	removals: Option<&'a mut Removals>,
	/// The spaces that received changes, which migrate once received.
	received: BTreeSet<SpaceId>,
	/// The sealed blobs offered through `nibkeep/blob/1` that it took, whose room on the
	/// disk it counted as it took them.
	room_taken: BTreeSet<Hash>,
	/// Purges that take what this replica reads versions of files from, which it takes in as the
	/// space's sync ends: what the versions are read from then comes with the blobs, or else
	/// this replica makes it first.
	held_back: BTreeMap<SpaceId, HeldBack>,
	/// The changes that came into each space, and the contents that sealed copies came to be
	/// known of, which may leave a recipe that nothing can come of.
	came_into: BTreeMap<SpaceId, (BTreeSet<ChangeId>, BTreeSet<Hash>)>,
	/// The spaces whose records of drafts this replica and the other tell each other: those
	/// that both sync, if both are the user's own and no AI agent's.
	tells: BTreeSet<SpaceId>,
	/// Those of them of which a record came.
	told: BTreeSet<SpaceId>,
}

/// The purges of a space that a sync takes in as it ends, and what they take away.
#[derive(Default)]
struct HeldBack {
	purges: Vec<Parcel>,
	going: Going,
	/// How many of the purges, the first ones, the records of the sync role hold, as they
	/// waited for blobs that were to come over another connection, or in another phase.
	recorded: usize,
}

/// A batch of what a sync receives of a space, saved together ([technical design: saving in
/// batches]): changes and record keys, up to [`BATCH_ITEMS`] or for [`BATCH_TIME`].
///
/// [technical design: saving in batches]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#77-saving-in-batches
struct Receiving {
	space: SpaceId,
	/// How many items it holds.
	items: usize,
	/// When it began.
	began: Instant,
}

/// How many items a batch of what a sync receives holds at most, as importers' batches do.
const BATCH_ITEMS: usize = 1_000;

/// How long a batch of what a sync receives stays open at most, as importers' batches do:
/// the space's other writers wait meanwhile.
const BATCH_TIME: Duration = Duration::from_secs(1);

/// For each peer's key, what ended its replica in a space, if anything did.
type EndedPeers = BTreeMap<[u8; 32], Option<Rc<Ended>>>;

/// What ended a peer's replica in a space, as its member left or was removed, or another
/// replica of its member's revoked it, and the changes that it may still get: those that
/// ended it and what they build on, but none at all once it is revoked.
pub(crate) struct Ended {
	/// The removals and revocations of it.
	ending: Vec<ChangeId>,
	reach: BTreeSet<ChangeId>,
	revoked: bool,
}

impl<'a> Syncing<'a> {
	/// Whether a space syncs with a peer through groups: a group's log with the replicas of
	/// each space that adds the group, which remain there, as a space's sync carries its
	/// groups' logs; and a space that this replica has nothing of yet, which a group it is in
	/// gave it, with the replicas of that group.
	fn through_groups(
		&self,
		id: SpaceId,
		governed: bool,
		peer: &ShortKey,
	) -> Result<bool, NodeError> {
		let own = self.library.replica.signing.id();
		for (&other, open) in &self.library.spaces {
			if other == id || other == self.library.info.personal {
				continue;
			}
			let log = open.stored.log();
			let remains = |key: KeyId| -> Result<bool, NodeError> {
				Ok(log.is_listed(key, &open.keys)?
					&& !log.is_revoked(key, &open.keys)?
					&& !log.is_removed(key, &open.keys)?)
			};
			let adds = self.library.inner_groups(other)?.contains(&id);
			if adds && remains(peer.id())? {
				return Ok(true);
			}
			if !governed
				&& open.is_group()?
				&& remains(own)?
				&& remains(peer.id())?
				&& gave(log, &open.keys, own, other, id)?
			{
				return Ok(true);
			}
		}
		Ok(false)
	}

	/// Whether a peer was in a space through groups alone that are in it no more: it is told so,
	/// as a member who left is ([`Syncing::ended`]), and what it made there before it knew is
	/// taken; but not one that the space or a group revoked, which nothing tells of it.
	fn left_with_its_groups(&self, space: &Space, peer: &ShortKey) -> Result<bool, NodeError> {
		let log = space.stored.log();
		if !log.is_removed(peer, &space.keys)? || log.is_revoked(peer, &space.keys)? {
			return Ok(false);
		}
		for (group, _) in log.group_members_of(peer, &space.keys)? {
			if let Some(open) = self.library.spaces.get(&group)
				&& open.stored.log().is_revoked(peer, &open.keys)?
			{
				return Ok(false);
			}
		}
		Ok(true)
	}

	/// A sync of `library`, with the wall clock `now`.
	pub fn new(library: &'a mut Library, now: &'a dyn Fn() -> u64) -> Self {
		library.observe_wall(now());
		Self {
			library,
			trusted: None,
			introduced: None,
			now,
			refused: 0,
			came: 0,
			free: None,
			ended: RefCell::new(BTreeMap::new()),
			batch: None,
			rng: UnwrapErr(SysRng),
			pages: Vec::new(),
			received_checks: Vec::new(),
			gathering: BTreeSet::new(),
			blobs_came: BTreeSet::new(),
			plan: None,
			unkept: BTreeSet::new(),
			records: None,
			offers: BTreeMap::new(),
			packs: BTreeMap::new(),
			packs_there: BTreeMap::new(),
			removals: None,
			received: BTreeSet::new(),
			room_taken: BTreeSet::new(),
			held_back: BTreeMap::new(),
			came_into: BTreeMap::new(),
			tells: BTreeSet::new(),
			told: BTreeSet::new(),
		}
	}

	/// The same, putting to the other replica the challenges that a pass of removals has for
	/// it, and noting its answers there.
	#[must_use]
	pub fn proving(mut self, removals: &'a mut Removals) -> Self {
		self.removals = Some(removals);
		self
	}

	/// What ended `peer`'s replica in a space, if the space ended it, found once for each
	/// sync of the space, and again after a governing change came.
	fn ended(&self, space: SpaceId, peer: &ShortKey) -> Result<Option<Rc<Ended>>, NodeError> {
		if let Some(found) = self
			.ended
			.borrow()
			.get(&space)
			.and_then(|peers| peers.get(peer.id().as_bytes()))
		{
			return Ok(found.clone());
		}
		let open = self.library.space(space)?;
		let log = open.stored.log();
		let removals = log.removals_of(peer, &open.keys)?;
		let revocations = log.revocations_of(Some(peer.id()), &open.keys)?;
		let found = if removals.is_empty() && revocations.is_empty() {
			None
		} else {
			// A revoked replica gets nothing, which would tell it of its revocation.
			let revoked = !revocations.is_empty();
			let reach = if revoked {
				BTreeSet::new()
			} else {
				log.with_ancestors(&removals)?
			};
			let mut ending = removals;
			ending.extend(revocations);
			Some(Rc::new(Ended {
				ending,
				reach,
				revoked,
			}))
		};
		self.ended
			.borrow_mut()
			.entry(space)
			.or_default()
			.insert(*peer.id().as_bytes(), found.clone());
		Ok(found)
	}

	/// A part of the drafts that this replica and the other tell each other of, if it is held.
	/// One that cannot be read is not there: the other side asks elsewhere.
	fn part_of_drafts(&self, space: SpaceId, sealed: &Hash) -> Option<(u64, PartBytes)> {
		if !self.tells_drafts_in(space) {
			return None;
		}
		self.library.part_bytes(sealed).ok().flatten()
	}

	/// Whether a space's sync carries records of drafts: the personal space's, between two of
	/// the user's own replicas.
	fn tells_drafts_in(&self, space: SpaceId) -> bool {
		space == self.library.info.personal && !self.tells.is_empty()
	}

	/// Whether the disk has room for `size` bytes more and 1 GiB besides. The free space is
	/// read once, and again whenever what was received since may have used up the room.
	fn has_room(&mut self, size: u64) -> Result<bool, NodeError> {
		let directory = &self.library.directory;
		let free = match self.free {
			Some(free) if leaves_room(free, size.saturating_mul(2)) => free,
			_ => crate::place::available_space(directory).map_err(NodeError::file(directory))?,
		};
		if !leaves_room(free, size) {
			self.free = Some(free);
			return Ok(false);
		}
		self.free = Some(free - size);
		Ok(true)
	}

	/// How many changes, wrapped keys and blobs came so far that this replica lacked, also of
	/// a sync that then failed.
	#[must_use]
	pub const fn came(&self) -> usize {
		self.came
	}

	/// How many blobs and ordinary changes were refused, as the disk would have had less
	/// than 1 GiB free: those that this replica lacked, and lacks still.
	#[must_use]
	pub const fn refused(&self) -> usize {
		self.refused
	}

	/// The same, for a new replica's first sync with its sponsor.
	pub(crate) fn trusting(mut self, sponsor: impl Into<KeyId>) -> Self {
		self.trusted = Some(sponsor.into());
		self
	}

	fn space(&mut self, space: SpaceId) -> Result<&mut Space, NodeError> {
		self.library
			.spaces
			.get_mut(&space)
			.ok_or(NodeError::NoSpace(space))
	}

	/// Saves what comes of `space` in a batch from now on, beginning one unless one is open:
	/// one of another space ends first. While another program has the space open, which
	/// would wait for the batch, what comes is saved item by item, as the changes of a burst
	/// are then.
	fn batch(&mut self, space: SpaceId) -> Result<(), NodeError> {
		if self
			.batch
			.as_ref()
			.is_some_and(|batch| batch.space == space)
		{
			return Ok(());
		}
		self.end_batch()?;
		let open = self.space(space)?;
		if open.stored.shared_with_others() {
			return Ok(());
		}
		open.stored.begin_batch(&open.keys)?;
		self.batch = Some(Receiving {
			space,
			items: 0,
			began: Instant::now(),
		});
		Ok(())
	}

	/// Counts an item that the open batch received, if one is open, and ends the batch once it
	/// holds [`BATCH_ITEMS`], has been open for [`BATCH_TIME`], or holds a purge, whose
	/// files and keys are to leave the disk soon.
	fn received_in_batch(&mut self) -> Result<(), NodeError> {
		let Some(batch) = &mut self.batch else {
			return Ok(());
		};
		batch.items += 1;
		let purged = self
			.library
			.spaces
			.get(&batch.space)
			.is_some_and(|open| open.stored.batch_purged());
		if purged || batch.items >= BATCH_ITEMS || batch.began.elapsed() >= BATCH_TIME {
			self.end_batch()?;
		}
		Ok(())
	}

	/// Ends the open batch, if one is, which saves what it received. If saving fails, none of
	/// it is saved, and what the library keeps of the space is read again.
	fn end_batch(&mut self) -> Result<(), NodeError> {
		let ended = match self.batch.take() {
			None => Ok(()),
			Some(batch) => {
				let ended = self.space(batch.space)?.stored.end_batch();
				if ended.is_err() {
					let _ = self.library.read_again(batch.space);
				}
				ended.map_err(NodeError::from)
			}
		};
		self.save_pages();
		ended
	}

	/// Keeps the pages of accounts received since the last were kept, together for each
	/// space. Accounts only count and show copies, so pages that cannot be kept now, as
	/// while another program holds the log file, are left for the next sync, which brings
	/// them again, and the sync goes on.
	fn save_pages(&mut self) {
		let pages = std::mem::take(&mut self.pages);
		let mut by_space: BTreeMap<SpaceId, Vec<nibkeep_store::StoredPage>> = BTreeMap::new();
		for (space, page) in pages {
			by_space.entry(space).or_default().push(page);
		}
		for (space, pages) in by_space {
			let _ = self.library.save_accounts(space, &pages);
		}
	}

	/// Records the checks of the sealed blobs received: a check that cannot be recorded
	/// waits for the regular check, and the sync goes on.
	fn save_received_checks(&mut self) {
		let _ = self.save_blobs();
		let mut by_space: BTreeMap<SpaceId, Vec<(Hash, u64)>> = BTreeMap::new();
		for (space, sealed, at) in std::mem::take(&mut self.received_checks) {
			by_space.entry(space).or_default().push((sealed, at));
		}
		for (space, intact) in by_space {
			if let Some(open) = self.library.spaces.get_mut(&space) {
				let _ = open.stored.record_checks(intact, Vec::new(), Vec::new());
			}
		}
	}
}

impl Syncing<'_> {
	/// The records of the replica's sync role, opened once it needs them.
	fn records(&mut self) -> Result<&Records, NodeError> {
		if self.records.is_none() {
			self.records = Some(self.library.sync_records(UnwrapErr(SysRng))?);
		}
		Ok((self.records.as_ref()).unwrap_or_else(|| unreachable!("set above")))
	}

	/// Has it offer the mailbox that it syncs with these packs of each space, whether or not
	/// that asks for them.
	pub(crate) fn offer_packs(&mut self, packs: BTreeMap<SpaceId, BTreeSet<Hash>>) {
		self.packs = packs;
	}

	/// The packs of each space that it offered ([`Syncing::offer_packs`]) and that the mailbox
	/// holds.
	pub(crate) fn packs_there(&mut self) -> BTreeMap<SpaceId, BTreeSet<Hash>> {
		std::mem::take(&mut self.packs_there)
	}

	/// Whether the replica holds a sealed blob of a space.
	pub(crate) fn holds_blob(&self, space: SpaceId, sealed: &Hash) -> bool {
		(self.library.spaces.get(&space)).is_some_and(|open| open.stored.holds_sealed(sealed))
	}

	/// Saves the small blobs received since the last were saved, which are saved together
	/// ([`nibkeep_store::StoredLog::gather_blobs`]).
	fn save_blobs(&mut self) -> Result<(), NodeError> {
		for space in std::mem::take(&mut self.gathering) {
			if let Some(open) = self.library.spaces.get_mut(&space) {
				open.stored.save_blobs(&open.keys)?;
			}
		}
		Ok(())
	}

	/// Holds a purge back until the space's sync ends, if it, or one that waits for it, takes
	/// what this replica reads versions of files from: says so then, and whether the change is
	/// new here. A change that governs the space waits for nothing, as it says whom to trust:
	/// this replica gives those versions another source at once.
	fn hold_back(&mut self, space: SpaceId, parcel: &Parcel) -> Result<Option<bool>, NodeError> {
		if (self.held(space)?.purges.iter()).any(|held| held.id() == parcel.id()) {
			return Ok(Some(false));
		}
		let open = self.library.space(space)?;
		let Some(going) = open.stored.going_with(parcel, &open.keys)? else {
			return Ok(None);
		};
		// Mostly it takes nothing that a version is read from, and the batch goes on.
		if open.stored.left_by(&going, &open.keys)?.is_empty() {
			return Ok(None);
		}
		self.end_batch()?;
		self.save_blobs()?;
		let now = (self.now)();
		if !self.library.has_to_give(space, &going, now)? {
			return Ok(None);
		}
		if parcel.change.kind() == nibkeep_log::Kind::Governing {
			let _ = self.give_sources(space, &going)?;
			return Ok(None);
		}
		let held_back = self.held(space)?;
		held_back.purges.push(parcel.clone());
		held_back.going = std::mem::take(&mut held_back.going).and(going);
		Ok(Some(true))
	}

	/// Gives the versions of files that lose their source another one, where none came, and
	/// returns whether they have one now: not on a full disk, nor while this replica has no key
	/// to seal it with that nobody who was ended holds, some of whom this sync may have ended.
	fn give_sources(&mut self, space: SpaceId, going: &Going) -> Result<bool, NodeError> {
		let now = (self.now)();
		if !self.library.has_to_give(space, going, now)? {
			return Ok(true);
		}
		let safe = self
			.library
			.settle_writing_key(space, now, &mut self.rng)
			.unwrap_or(false);
		let going = (going, Unreadable::LeaveOut);
		Ok(safe
			&& self.has_room(0)?
			&& (self.library)
				.give_sources(space, going, now, &mut self.rng)
				.is_ok())
	}

	/// The purges of a space that are held back, with those that wait in the records.
	fn held(&mut self, space: SpaceId) -> Result<&mut HeldBack, NodeError> {
		if !self.held_back.contains_key(&space) {
			let purges = if self.records.is_some() || self.library.has_sync_records() {
				self.records()?.held_back(space)?
			} else {
				Vec::new()
			};
			let held = self.holding(space, purges)?;
			self.held_back.insert(space, held);
		}
		Ok((self.held_back.get_mut(&space)).unwrap_or_else(|| unreachable!("inserted above")))
	}

	/// These purges, which the records hold, as they are held back.
	fn holding(&self, space: SpaceId, purges: Vec<Parcel>) -> Result<HeldBack, NodeError> {
		let mut going = Going::default();
		for purge in &purges {
			let open = self.library.space(space)?;
			if let Some(more) = open.stored.going_with(purge, &open.keys)? {
				going = going.and(more);
			}
		}
		let recorded = purges.len();
		Ok(HeldBack {
			purges,
			going,
			recorded,
		})
	}

	/// Takes in the purges of a space that were held back. Where blobs of it follow, those that
	/// this sync brought wait for them, in the records: what the versions are read from then is
	/// among them, and this replica may answer the connection that brings them with the library
	/// opened anew. One waits so once: what never comes does not stop it for good.
	fn take_in_held_back(&mut self, space: SpaceId, blobs_follow: bool) -> Result<(), NodeError> {
		let held = std::mem::take(self.held(space)?);
		if held.purges.is_empty() {
			return Ok(());
		}
		let mut purges = held.purges;
		let waiting = if blobs_follow {
			purges.split_off(held.recorded)
		} else {
			Vec::new()
		};
		if !waiting.is_empty() {
			self.records()?.hold_back(space, &waiting)?;
		}
		if !purges.is_empty() {
			self.take_in_purges(space, &purges)?;
			// One of them may take a type's definition.
			self.library.read_again(space)?;
		}
		if held.recorded > 0 {
			let taken: Vec<ChangeId> = (purges.iter().take(held.recorded))
				.map(Parcel::id)
				.collect();
			self.records()?.hold_back_no_more(space, &taken)?;
		}
		let held = self.holding(space, waiting)?;
		self.held_back.insert(space, held);
		Ok(())
	}

	/// Takes in purges, once this replica gave the versions of files that lose their source by
	/// them another one. One for which it cannot comes again at the next sync.
	fn take_in_purges(&mut self, space: SpaceId, purges: &[Parcel]) -> Result<(), NodeError> {
		self.library.take_in_packs(space, (u64::MAX, &|| false))?;
		for parcel in purges {
			let open = self.library.space(space)?;
			if let Some(going) = open.stored.going_with(parcel, &open.keys)? {
				self.end_batch()?;
				if !self.give_sources(space, &going)? {
					self.refused += 1;
					continue;
				}
			}
			self.take_in(space, parcel)?;
		}
		self.end_batch()
	}

	/// Takes in a change that came, and returns whether it is new here.
	fn take_in(&mut self, space: SpaceId, parcel: &Parcel) -> Result<bool, NodeError> {
		let wall_millis = (self.now)();
		let governs = parcel.change.kind() == nibkeep_log::Kind::Governing;
		self.batch(space)?;
		let open = self.space(space)?;
		let mut alone = false;
		let mut received = open.stored.receive(parcel, &open.keys, wall_millis);
		// A change that governs, or that waiting changes wait for, which may govern, is
		// received alone, as one made here that governs is made outside a batch.
		if matches!(received, Err(StoreError::InBatch)) {
			self.end_batch()?;
			let open = self.space(space)?;
			received = open.stored.receive(parcel, &open.keys, wall_millis);
			alone = true;
		}
		let received = match received {
			Ok(Received::Duplicate) => false,
			Ok(_) => true,
			Err(error) if refused(&error) => false,
			Err(error) => return Err(error.into()),
		};
		// Who the space ended may differ once a governing change came.
		if (governs || alone) && received {
			self.ended.borrow_mut().remove(&space);
		}
		if received {
			self.plan = None;
			self.received.insert(space);
			self.came += 1;
			if parcel.change.recipe().is_some() {
				self.came_into
					.entry(space)
					.or_default()
					.0
					.insert(parcel.id());
			}
		}
		self.received_in_batch()?;
		Ok(received)
	}

	/// The sealed blobs of a space that the replica keeps and lacks, of those that `lists`
	/// says another holds, at most `most` of them, none of `asked`: of two of one content,
	/// the one with the smallest sealed hash of those, unless one held here is smaller.
	///
	/// # Errors
	///
	/// Returns an error if the library cannot be read.
	pub(crate) fn wanted_among(
		&mut self,
		space: SpaceId,
		lists: &dyn Fn(&Hash) -> bool,
		asked: &BTreeSet<Hash>,
		most: usize,
	) -> Result<Vec<Hash>, NodeError> {
		self.save_blobs()?;
		self.held(space)?;
		if self.plan.is_none() {
			self.plan = Some(self.library.plan((self.now)())?);
			self.unkept.clear();
		}
		let keeps = self
			.plan
			.as_ref()
			.and_then(|plan| plan.get(&space))
			.cloned()
			.unwrap_or(Keeps::All);
		let open = self.library.space(space)?;
		let log = open.stored.log();
		let held: BTreeSet<Hash> = open.stored.sealed_blobs()?.into_iter().collect();
		let aside: BTreeSet<Hash> = open.stored.aside_blobs()?.into_iter().collect();
		// What a purge that is held back takes makes nothing spare.
		let going = self.held_back.get(&space).map(|held| &held.going);
		let packs = open.stored.packs(&open.keys).once_purged(going);
		let mut wanted = Vec::new();
		for sealed in log.keyed_blobs()? {
			if held.contains(&sealed) || asked.contains(&sealed) || !lists(&sealed) {
				continue;
			}
			// One whose damaged copy is kept aside comes again all the same, so that the
			// damaged copy goes, and the copy that came then goes the planner's way.
			let is_aside = aside.contains(&sealed);
			if !is_aside && self.unkept.contains(&(space, sealed)) {
				continue;
			}
			// A blob whose content this replica cannot tell, as a secret file's while the
			// secrets are locked, or one whose keys disagree, is kept, as every secret file is.
			if let SaidOfBlob::One(key) = log.said_of_blob(&sealed, &open.keys)?
				&& !key.is_secret()
			{
				let content = key.content;
				if !keeps.keeps(&content) && !is_aside {
					self.unkept.insert((space, sealed));
					continue;
				}
				// Each copy of new text is one version's own.
				if key.version().is_some() {
					if is_aside || !packs.is_spare(&content)? {
						wanted.push(sealed);
					}
					if wanted.len() >= most {
						break;
					}
					continue;
				}
				// Of sealed copies of one content, the one with the smallest sealed hash of those
				// that the other replica holds, unless one held here is smaller: a replica
				// settles on the smallest, and lets a larger one that it holds go once the
				// smaller has come.
				let copies: Vec<Hash> = (log.ordinary_blob_keys(&content, &open.keys)?.into_iter())
					.map(|(copy, _)| copy)
					.collect();
				let first_listed = copies.iter().filter(|copy| lists(copy)).min();
				let first_held = copies.iter().filter(|copy| held.contains(copy)).min();
				if first_listed != Some(&sealed) || first_held.is_some_and(|first| *first < sealed)
				{
					continue;
				}
				// Nor one that only versions need which this replica reads from a pack.
				if !is_aside && packs.is_spare(&content)? {
					continue;
				}
			}
			wanted.push(sealed);
			if wanted.len() >= most {
				break;
			}
		}
		Ok(wanted)
	}
}

impl Drop for Syncing<'_> {
	/// Saves what the open batch received, as a sync that fails keeps what it received; after
	/// a panic, leaves it out, as the log may hold a change half taken.
	fn drop(&mut self) {
		if std::thread::panicking() {
			if let Some(batch) = self.batch.take()
				&& let Some(open) = self.library.spaces.get_mut(&batch.space)
			{
				open.stored.abandon_batch();
			}
		} else {
			let _ = self.end_batch();
			self.save_received_checks();
		}
	}
}

/// The most bytes that a sealed pack takes which a sync reads back as it ends: 4 MiB, more
/// than the packs that every replica keeps.
const READ_BACK_AT_ONCE: u64 = 4 << 20;

/// How long a sync reads packs back as it ends with a space: 5 seconds.
const READ_BACK_FOR: Duration = Duration::from_secs(5);

/// How much of its disk a replica keeps free when it receives blobs: 1 GiB.
pub(crate) const MIN_FREE_BYTES: u64 = 1 << 30;

/// Whether a group's log gives the replica whose key is `own` the space `space`: whether a
/// counting statement there gives it an entry for that space, on its record in the group.
fn gave(
	log: &nibkeep_log::Log<nibkeep_store::StateFile, nibkeep_store::LogFile>,
	keys: &nibkeep_log::SpaceKeys,
	own: KeyId,
	group: SpaceId,
	space: SpaceId,
) -> Result<bool, NodeError> {
	let record = nibkeep_governance::replica_record(group, own);
	Ok(log.governing_statements(keys)?.iter().any(|governing| {
		governing.statement.entity == record
			&& governing
				.counting_text(&nibkeep_model::fields::SPACE_ENTRY)
				.and_then(nibkeep_governance::SpaceEntry::from_text)
				.is_some_and(|entry| entry.space == space)
	}))
}

/// Whether a disk with `free` bytes free has room for a blob of `size` bytes, and
/// [`MIN_FREE_BYTES`] besides.
fn leaves_room(free: u64, size: u64) -> bool {
	free.checked_sub(size)
		.is_some_and(|left| left >= MIN_FREE_BYTES)
}

/// Whether an error of receiving is the log's refusal of what came, which drops it, and not
/// a failure of the storage.
fn refused(error: &StoreError) -> bool {
	matches!(error, StoreError::Log(error) if *error != LogError::Storage)
}

impl Holder for Syncing<'_> {
	type Error = NodeError;

	fn short_key(&self) -> ShortKey {
		self.library.replica.signing.short_key()
	}

	fn sign_ed25519(&self, context: &'static str, message: &[u8]) -> Ed25519Signature {
		self.library.replica.signing.sign_ed25519(context, message)
	}

	fn spaces_with(&self, peer: &ShortKey) -> Result<Vec<SpaceId>, NodeError> {
		if peer.id() == self.library.replica.signing.id() {
			return Ok(Vec::new());
		}
		// The user's own replicas, as the personal space lists them, but AI agents'.
		let own_replica = {
			let personal = self.library.space(self.library.info.personal)?;
			let log = personal.stored.log();
			log.is_governed(&personal.keys)?
				&& log.is_listed(peer, &personal.keys)?
				&& !log.is_revoked(peer, &personal.keys)?
				&& !log.is_ai_agent(peer, &personal.keys)?
		};
		let mut spaces = Vec::new();
		for (&id, space) in &self.library.spaces {
			// Who may sync is decided by key, as the space's counting governing changes say.
			let log = space.stored.log();
			let governed = log.is_governed(&space.keys)?;
			// A replica that another of its member's revoked, but which would stay if it
			// revoked that one back, is heard: it is sent nothing, and what it made without
			// knowing of its revocation is taken, set aside, so that two replicas that revoke
			// each other meet wherever either revocation is, and the one listed first stays.
			let listed = governed
				&& log.is_listed(peer, &space.keys)?
				&& (!log.is_revoked(peer, &space.keys)?
					|| log.may_revoke_back(peer, &space.keys)?);
			// A new replica trusts its sponsor for a space it has nothing of yet, and a replica
			// its user's other replicas for a space that the personal space gave it.
			let trusted = !governed
				&& (self.trusted == Some(peer.id())
					|| (own_replica && id != self.library.info.personal));
			// A new device introduced itself here by a recovery code that stands.
			let introduced = self
				.introduced
				.as_ref()
				.is_some_and(|(key, spaces)| *key == peer.id() && spaces.contains(&id));
			if listed
				|| trusted
				|| introduced
				|| (governed && self.left_with_its_groups(space, peer)?)
				|| self.through_groups(id, governed, peer)?
			{
				spaces.push(id);
			}
		}
		Ok(spaces)
	}

	fn introductions(&self, peer: &[u8; 32]) -> Result<Vec<RecoveryListing>, NodeError> {
		// Only a replica that listed itself by a code has any.
		let own = self.library.replica.signing.id();
		let mut listings: BTreeMap<SpaceId, RecoveryListing> = BTreeMap::new();
		for (&id, open) in &self.library.spaces {
			if let Some(listing) = open.stored.log().listings_by_code(own, &open.keys)?.pop() {
				listings.insert(id, listing);
			}
		}
		if listings.is_empty() {
			return Ok(Vec::new());
		}
		// It shows them to the replica it connected to alone, by the endpoint ID that its
		// record states, for the spaces that list that replica, which holds those IDs
		// already; the personal space first, should there be more than a hello carries.
		let Some(key) = self
			.library
			.peers()?
			.into_iter()
			.find(|replica| replica.endpoint == Some(*peer))
			.and_then(|replica| replica.signing)
		else {
			return Ok(Vec::new());
		};
		let shared = self.spaces_with(&key.short())?;
		let personal = self.library.info.personal;
		let mut shown: Vec<RecoveryListing> = listings
			.into_iter()
			.filter(|(space, _)| shared.contains(space))
			.map(|(_, listing)| listing)
			.collect();
		shown.sort_by_key(|listing| listing.space != personal);
		Ok(shown)
	}

	fn introduced(
		&mut self,
		peer: &ShortKey,
		listings: &[RecoveryListing],
	) -> Result<(), NodeError> {
		// Listings of the peer's own key, by space, each space once.
		let mut by_space: BTreeMap<SpaceId, Vec<&RecoveryListing>> = BTreeMap::new();
		for listing in listings.iter().filter(|listing| listing.key == peer.id()) {
			by_space.entry(listing.space).or_default().push(listing);
		}
		// In a governed space or group held here that neither lists the peer, which syncs
		// with it anyway, nor revoked it: a listing signed by a code that counts there, one
		// that stands for a member with a role, so that strangers, and members who left,
		// still fill nobody's log. The cheap checks first, and the roster once.
		let mut spaces = BTreeSet::new();
		for (space, listings) in by_space {
			let Some(open) = self.library.spaces.get(&space) else {
				continue;
			};
			let log = open.stored.log();
			if !log.is_governed(&open.keys)?
				|| log.is_listed(peer, &open.keys)?
				|| log.is_revoked(peer, &open.keys)?
			{
				continue;
			}
			let roster = log.roster(&open.keys)?;
			let codes: BTreeSet<EntityId> = self
				.library
				.code_recipients(space, &roster, &[])?
				.iter()
				.map(|code| code.record)
				.collect();
			if listings
				.iter()
				.any(|listing| codes.contains(&listing.code_record()) && listing.verifies())
			{
				spaces.insert(space);
			}
		}
		self.introduced = Some((peer.id(), spaces));
		Ok(())
	}

	fn agreed(&mut self, peer: &ShortKey, spaces: &BTreeSet<SpaceId>) -> Result<(), NodeError> {
		let personal = self.library.info.personal;
		let tells = spaces.contains(&personal)
			&& self.library.tells_drafts()?
			&& self.library.is_told_drafts(peer)?;
		self.tells = if tells {
			spaces.clone()
		} else {
			BTreeSet::new()
		};
		Ok(())
	}

	fn prepare(&mut self, space: SpaceId) -> Result<(), NodeError> {
		self.end_batch()?;
		// Drafts that cannot be told now are told by the next sync, as pages of accounts are.
		if self.tells_drafts_in(space) {
			let wall = (self.now)();
			let personal = self.library.info.personal;
			let _ = self
				.library
				.settle_writing_key(personal, wall, &mut self.rng);
			let _ = self.library.refresh_drafts(wall, &mut self.rng);
		}
		// A replica gives an account of a space only once it counts there. Accounts only
		// count and show copies, so one that cannot be brought up to date now, as while
		// another program holds the log file, waits for the next sync, and this one goes on.
		if self
			.library
			.counts_in(space, self.library.replica.signing.id())?
		{
			let wall = (self.now)();
			let _ = self.library.refresh_account(space, wall, &mut self.rng);
		}
		Ok(())
	}

	fn in_turn(&self, spaces: Vec<SpaceId>) -> Result<Vec<SpaceId>, NodeError> {
		self.library.groups_first(spaces)
	}

	fn holdings(&self, space: SpaceId) -> Result<Vec<Holding>, NodeError> {
		let stored = &self.library.space(space)?.stored;
		let log = stored.log();
		let mut holdings: Vec<Holding> = log
			.summaries()?
			.into_iter()
			.map(|summary| Holding::Change {
				id: summary.id,
				millis: summary.millis,
				depth: summary.depth,
				complete: summary.complete,
			})
			.collect();
		holdings.extend(
			(log.wrapped_keys()?.into_iter())
				.map(|(statement, key)| Holding::RecordKey { statement, key }),
		);
		holdings.extend(
			(log.wrapped_blob_keys()?.into_iter())
				.map(|(sealed, key)| Holding::BlobKey { sealed, key }),
		);
		holdings.extend(
			self.library
				.account_holdings(space)?
				.into_iter()
				.map(|(id, issued)| Holding::Account { id, issued }),
		);
		if self.tells_drafts_in(space) {
			let offered = self.library.drafts_to_offer()?;
			holdings
				.extend((offered.into_iter()).map(|(id, issued)| Holding::Drafts { id, issued }));
		}
		Ok(holdings)
	}

	fn account(&self, space: SpaceId, id: &Hash) -> Result<Option<Vec<u8>>, NodeError> {
		self.library.account_page(space, id)
	}

	fn receive_account(&mut self, space: SpaceId, page: Vec<u8>) -> Result<bool, NodeError> {
		// Not where the disk would have too little room left after it, as for blobs; kept
		// with the others that came, once the batch of changes ends.
		if !self.has_room(u64::try_from(page.len()).unwrap_or(u64::MAX))? {
			return Ok(false);
		}
		let Some(checked) = self.library.check_account(space, &page, &self.pages)? else {
			return Ok(false);
		};
		self.pages.push((space, checked));
		Ok(true)
	}

	fn drafts(&self, space: SpaceId, id: &Hash) -> Result<Option<Vec<u8>>, NodeError> {
		if space != self.library.info.personal {
			return Ok(None);
		}
		self.library.record_of_drafts(id)
	}

	fn receive_drafts(&mut self, space: SpaceId, record: Vec<u8>) -> Result<bool, NodeError> {
		let size = u64::try_from(record.len()).unwrap_or(u64::MAX);
		if space != self.library.info.personal || self.tells.is_empty() || !self.has_room(size)? {
			return Ok(false);
		}
		let of = self.library.take_drafts(&record, (self.now)())?;
		self.told.extend(of);
		Ok(of.is_some())
	}

	fn sends(&self, space: SpaceId, peer: &Peer, holding: &Holding) -> Result<bool, NodeError> {
		// A mailbox gets everything, as a replica that keeps no account, but records of drafts,
		// which it does not keep.
		let Peer::Replica(peer) = peer else {
			return Ok(!matches!(holding, Holding::Drafts { .. }));
		};
		// Only to one that has the space that the drafts are of, too.
		if let Holding::Drafts { id, .. } = holding {
			let of = self.library.space_of_drafts(id)?;
			return Ok(of.is_some_and(|of| self.tells.contains(&of)));
		}
		// A replica whose member left or was removed, or an AI agent's where the space allows
		// none, gets the changes that ended it and what they build on, and nothing after: no
		// keys or files either, which it holds already or does without. A revoked one gets
		// nothing.
		match (self.ended(space, peer)?, holding) {
			(None, _) => Ok(true),
			(Some(ended), Holding::Change { id, .. }) => Ok(ended.reach.contains(id)),
			(Some(_), _) => Ok(false),
		}
	}

	fn wanted_blobs(
		&mut self,
		space: SpaceId,
		peer: &Peer,
		asked: &BTreeSet<Hash>,
		most: usize,
	) -> Result<Vec<Hash>, NodeError> {
		// A mailbox lists nothing: every file that it keeps and this one lacks is wanted.
		let Peer::Replica(peer) = peer else {
			return self.wanted_among(space, &|_| true, asked, most);
		};
		// Nor does a revoked replica give any.
		if self.ended(space, peer)?.is_some_and(|ended| ended.revoked) {
			return Ok(Vec::new());
		}
		let listed = self.library.listed_blobs(space, peer)?;
		let lists = |sealed: &Hash| listed.as_ref().is_none_or(|listed| listed.contains(sealed));
		let mut wanted = self.wanted_among(space, &lists, asked, most)?;
		if self.tells_drafts_in(space) {
			let parts = self.library.parts_lacking()?;
			let parts = (parts.into_iter()).filter(|part| !asked.contains(part));
			wanted.extend(parts.take(most.saturating_sub(wanted.len())));
		}
		Ok(wanted)
	}

	fn sends_blobs(&self, space: SpaceId, peer: &Peer) -> Result<bool, NodeError> {
		let Peer::Replica(peer) = peer else {
			return Ok(true);
		};
		// A replica that the space ended gets no files, which it holds already or does
		// without.
		Ok(self.ended(space, peer)?.is_none())
	}

	fn challenges(&mut self, space: SpaceId, peer: &ShortKey) -> Result<Vec<Challenge>, NodeError> {
		// A revoked replica's copies count for nothing.
		if self.ended(space, peer)?.is_some_and(|ended| ended.revoked) {
			return Ok(Vec::new());
		}
		Ok(self
			.removals
			.as_deref_mut()
			.map_or_default(|removals| removals.challenges(space, peer.id())))
	}

	fn proved(
		&mut self,
		space: SpaceId,
		peer: &ShortKey,
		challenges: &[Challenge],
		answers: &[Option<[u8; 32]>],
	) -> Result<(), NodeError> {
		if let Some(removals) = self.removals.as_deref_mut() {
			removals.proved(space, peer.id(), challenges, answers);
		}
		Ok(())
	}

	fn prove(
		&mut self,
		space: SpaceId,
		peer: &ShortKey,
		challenges: &[Challenge],
	) -> Result<Vec<Option<[u8; 32]>>, NodeError> {
		let mut answers = vec![None; challenges.len()];
		// A replica that the space ended removes nothing of it on this one's word.
		if !self.sends_blobs(space, &Peer::Replica(*peer))? {
			return Ok(answers);
		}
		// Plain challenges, of a content's own bytes, are answered from an unchanged original
		// of it on this device, which NibKeep never removes, so nothing is held for them;
		// never from a checkout, which NibKeep deletes and the person edits.
		if challenges.iter().any(|challenge| challenge.plain) {
			let originals: BTreeMap<Hash, String> = self
				.library
				.origin_places_here(space)?
				.into_iter()
				.filter(|place| place.untouched)
				.map(|place| (place.content, place.path))
				.collect();
			for (challenge, answer) in challenges.iter().zip(answers.iter_mut()) {
				if challenge.plain
					&& let Some(path) = originals.get(&challenge.sealed)
					&& let Ok(mut file) = fs::File::open(path)
				{
					*answer = answer_from(challenge, &mut file).ok();
				}
			}
		}
		let held: Vec<Hash> = {
			let stored = &self.library.space(space)?.stored;
			let mut held = Vec::new();
			for challenge in challenges.iter().filter(|challenge| !challenge.plain) {
				let sealed = challenge.sealed;
				if stored.log().has_blob_key(&sealed)? && stored.holds_sealed(&sealed) {
					held.push(sealed);
				}
			}
			held
		};
		if held.is_empty() {
			return Ok(answers);
		}
		// Held before it answers, so that it removes none of them while the other replica
		// counts on them; none that it is removing itself.
		let now = (self.now)();
		let holding = self.records()?.hold(&held, now)?;
		let stored = &self.library.space(space)?.stored;
		for (challenge, answer) in challenges.iter().zip(answers.iter_mut()) {
			if challenge.plain || !holding.contains(&challenge.sealed) {
				continue;
			}
			if let Some((_, mut file)) = stored.open_sealed_blob(&challenge.sealed)? {
				*answer = answer_from(challenge, &mut file).ok();
			}
		}
		Ok(answers)
	}

	fn parcel(
		&self,
		space: SpaceId,
		peer: &Peer,
		id: ChangeId,
	) -> Result<Option<Parcel>, NodeError> {
		let mut parcel = self.library.space(space)?.stored.log().parcel(id)?;
		// One that the space ended learns of the changes that did, and no content.
		if let Some(parcel) = &mut parcel
			&& parcel.recipe.is_some()
			&& let Peer::Replica(peer) = peer
			&& self.ended(space, peer)?.is_some()
		{
			parcel.recipe = None;
		}
		Ok(parcel)
	}

	/// The purges that this replica sets aside, and what builds on them, go behind the rest.
	/// What sets a purge aside does not build on it, so the other replica holds that before the
	/// purge comes, and destroys nothing by it.
	fn behind(
		&self,
		space: SpaceId,
		changes: &[ChangeId],
	) -> Result<BTreeMap<ChangeId, usize>, NodeError> {
		let log = self.library.space(space)?.stored.log();
		let mut set_aside = log.set_aside_changes()?;
		let sent: BTreeSet<&ChangeId> = changes.iter().collect();
		set_aside.retain(|change| sent.contains(change));
		let purges = log.purges_among(&set_aside)?;
		let purges: BTreeSet<ChangeId> = purges.iter().map(Parcel::id).collect();
		let mut behind = BTreeMap::new();
		if purges.is_empty() {
			return Ok(behind);
		}
		for id in changes {
			let change = log.change(*id)?;
			let parents = change.iter().flat_map(nibkeep_log::Change::parents);
			let most = parents.filter_map(|parent| behind.get(parent)).max();
			let far = most.copied().unwrap_or(0) + usize::from(purges.contains(id));
			if far > 0 {
				behind.insert(*id, far);
			}
		}
		Ok(behind)
	}

	fn sends_changes(
		&mut self,
		space: SpaceId,
		mailbox: MailboxId,
		changes: &[ChangeId],
	) -> Result<(), NodeError> {
		// A device that syncs only with the mailbox reads a current version by its recipe, so
		// the mailbox is to have what that names, also where it was a temporary file and went.
		let open = self.library.space(space)?;
		let blobs = open.stored.sources_of_current(changes, &open.keys)?;
		if blobs.is_empty() {
			return Ok(());
		}
		// Recorded before the first change goes: the mailbox lacks it no more then, whatever
		// comes of the connection.
		let now = (self.now)();
		self.records()?.record_offers(mailbox, space, &blobs, now)
	}

	fn offers(&mut self, space: SpaceId, mailbox: MailboxId) -> Result<Vec<Hash>, NodeError> {
		let mut offers = self.records()?.offers(mailbox, space)?;
		self.offers.insert(space, offers.iter().copied().collect());
		offers.extend(self.packs.get(&space).into_iter().flatten());
		Ok(offers)
	}

	fn settled(
		&mut self,
		space: SpaceId,
		mailbox: MailboxId,
		blobs: &[Hash],
	) -> Result<(), NodeError> {
		if let Some(packs) = self.packs.get(&space) {
			let there: Vec<Hash> = (blobs.iter().copied())
				.filter(|sealed| packs.contains(sealed) && self.holds_blob(space, sealed))
				.collect();
			self.packs_there.entry(space).or_default().extend(there);
		}
		// Of the blobs settled, most are those that the mailbox asked for itself.
		let Some(offers) = self.offers.get_mut(&space) else {
			return Ok(());
		};
		let settled: Vec<Hash> = (blobs.iter().copied())
			.filter(|sealed| offers.remove(sealed))
			.collect();
		if settled.is_empty() {
			return Ok(());
		}
		self.records()?.forget_offers(mailbox, space, &settled)
	}

	fn blob(
		&self,
		space: SpaceId,
		sealed: &Hash,
	) -> Result<Option<(u64, nibkeep_sync::BlobBytes<'_>)>, NodeError> {
		if let Some((size, file)) = (self.library.space(space)?.stored).open_sealed_blob(sealed)? {
			return Ok(Some((size, Box::new(file))));
		}
		Ok(self.part_of_drafts(space, sealed).map(|(size, part)| {
			let part: Box<dyn Read + '_> = Box::new(part);
			(size, part)
		}))
	}

	fn receive_change(
		&mut self,
		space: SpaceId,
		peer: &Peer,
		mut parcel: Parcel,
	) -> Result<bool, NodeError> {
		// A relay takes into a log no change of another space, and drops a payload or a recipe
		// that is not its change's: a mailbox that sends one lies, and the sync with it ends,
		// keeping what came before.
		if matches!(peer, Peer::Mailbox(_)) {
			if parcel.change.space() != space {
				return Err(NodeError::MailboxLied("a change of another log"));
			}
			if parcel
				.payload
				.as_ref()
				.is_some_and(|payload| payload.hash() != *parcel.change.payload_hash())
			{
				return Err(NodeError::MailboxLied("a payload that is not its change's"));
			}
			if (parcel.recipe.as_ref())
				.is_some_and(|recipe| !recipe.is_named(parcel.change.recipe()))
			{
				return Err(NodeError::MailboxLied("a recipe that is not its change's"));
			}
		}
		let peer = peer.replica();
		// Of what a replica that the space ended made itself, only what it made without
		// knowing of that, built on changes held here, which a revocation sets aside unless
		// one of its own of the replica that revoked it comes; what it passes on of others'
		// is taken as from anyone.
		if let Some(peer) = peer
			&& parcel.change.author() == peer.id()
			&& let Some(ended) = self.ended(space, peer)?
		{
			let log = self.library.space(space)?.stored.log();
			for parent in parcel.change.parents() {
				// Accepted, not only waiting, so that what it builds on is known.
				if log.change(*parent)?.is_none() {
					return Ok(false);
				}
				for &ending in &ended.ending {
					if log.is_ancestor_of(ending, *parent)? {
						return Ok(false);
					}
				}
			}
		}
		// An ordinary change's payload, too, is refused if the disk would have too little
		// room left after it. Its header is taken, so that the changes that build on it,
		// such as a revocation, are not held up; the payload comes at a later sync.
		if parcel.change.kind() == nibkeep_log::Kind::Ordinary
			&& let Some(payload) = &parcel.payload
		{
			let recipe = (parcel.recipe.as_ref()).map_or(0, nibkeep_log::SealedRecipe::byte_len);
			let size = u64::try_from(payload.byte_len() + recipe).unwrap_or(u64::MAX);
			if !self.has_room(size)? {
				parcel.payload = None;
				parcel.recipe = None;
				// A payload held already is no loss, as when a copy offers it again.
				let log = self.library.space(space)?.stored.log();
				if log.sealed_payload(parcel.id())?.is_none() {
					self.refused += 1;
				}
			}
		}
		if let Some(held_back) = self.hold_back(space, &parcel)? {
			return Ok(held_back);
		}
		self.take_in(space, &parcel)
	}

	fn receive_record_key(
		&mut self,
		space: SpaceId,
		statement: StatementId,
		key: WrappedKey,
	) -> Result<bool, NodeError> {
		self.batch(space)?;
		let open = self.space(space)?;
		let before = open.stored.log().wrapped_keys_of(statement)?.len();
		let kept = match open.stored.receive_wrapped_key(statement, key, &open.keys) {
			Err(error) if !refused(&error) => return Err(error.into()),
			_ => open.stored.log().wrapped_keys_of(statement)?.len() > before,
		};
		self.came += usize::from(kept);
		self.received_in_batch()?;
		Ok(kept)
	}

	fn receive_blob_key(
		&mut self,
		space: SpaceId,
		sealed: Hash,
		key: WrappedBlobKey,
	) -> Result<bool, NodeError> {
		// One found wrong here is not taken again from a device that still has it.
		if self.library.found_wrong(&key) {
			return Ok(false);
		}
		// Saved at once, under the replica's blob lock, which a batch would hold too long.
		self.end_batch()?;
		let open = self.space(space)?;
		let before = open.stored.log().wrapped_blob_keys_of(&sealed)?;
		let mut kept = match open.stored.receive_blob_key(sealed, key, &open.keys) {
			Err(error) if !refused(&error) => return Err(error.into()),
			_ => open.stored.log().wrapped_blob_keys_of(&sealed)? != before,
		};
		// A file in place that had no key may have lost it as a wrong one, which this may be
		// again: another program found it, or this one before it started anew. So the blob is
		// opened before the key counts, as a copy would else be taken for held, and none asked
		// for.
		let unchecked = if kept
			&& before.is_empty()
			&& open.stored.holds_sealed(&sealed)
			&& open.stored.keyed_elsewhere(&[sealed]).is_empty()
		{
			self.library.claimed_of(space, &sealed)?
		} else {
			None
		};
		if let Some((content, secret)) = unchecked {
			let now = (self.now)();
			let (holds, _) =
				self.library
					.blob_holds(space, (&sealed, &content, secret), now, &|| false)?;
			kept = holds != Holds::No;
			self.library.forget_read(&[sealed]);
		}
		if kept {
			self.plan = None;
			self.came += 1;
			let open = self.library.space(space)?;
			let mut contents = Vec::new();
			for secret in [false, true] {
				let key = (open.stored.log()).blob_key_as(&sealed, secret, &open.keys)?;
				contents.extend(key.map(|key| key.content));
			}
			self.came_into.entry(space).or_default().1.extend(contents);
		}
		Ok(kept)
	}

	fn receive_blob(
		&mut self,
		space: SpaceId,
		sealed: Hash,
		size: u64,
		bytes: &mut dyn Read,
	) -> Result<bool, NodeError> {
		// A blob takes long to come, and is written apart from the log.
		self.end_batch()?;
		// Keys come before blobs: a blob without one is no blob of the space, and whatever
		// its size, none of it is written.
		if !(self.space(space)?.stored.log()).has_blob_key(&sealed)? {
			// Or it is a part of the drafts that a device told of.
			return Ok(self.tells_drafts_in(space)
				&& self.library.lacks_part(&sealed, size)?
				&& self.has_room(size)?
				&& self.library.take_part(&sealed, size, bytes)?);
		}
		// Nor is one that would leave the disk too full, so that another replica cannot
		// fill it; the sync goes on without it.
		if !self.has_room(size)? {
			// A blob held already is no loss, as when a copy offers it again.
			let stored = &self.space(space)?.stored;
			if stored.open_sealed_blob(&sealed)?.is_none() {
				self.refused += 1;
			}
			return Ok(false);
		}
		let now = (self.now)();
		let open = self.space(space)?;
		open.stored.gather_blobs();
		let kept = (open.stored).receive_sealed_blob(&open.keys, sealed, size, bytes);
		self.gathering.insert(space);
		let kept = kept?;
		if kept {
			self.came += 1;
			self.received_checks.push((space, sealed, now));
		}
		Ok(kept)
	}

	fn blob_from(
		&self,
		space: SpaceId,
		sealed: &Hash,
		offset: u64,
	) -> Result<Option<(u64, nibkeep_sync::BlobBytes<'_>)>, NodeError> {
		if let Some((size, mut file)) =
			(self.library.space(space)?.stored).open_sealed_blob(sealed)?
		{
			file.seek(SeekFrom::Start(offset.min(size)))
				.map_err(StoreError::from)?;
			return Ok(Some((size, Box::new(file))));
		}
		let Some((size, mut part)) = self.part_of_drafts(space, sealed) else {
			return Ok(None);
		};
		part.seek(SeekFrom::Start(offset.min(size)))
			.map_err(StoreError::from)?;
		Ok(Some((size, Box::new(part))))
	}

	fn part(&self, space: SpaceId, sealed: &Hash) -> Result<u64, NodeError> {
		Ok(self.library.space(space)?.stored.sealed_part_len(sealed))
	}

	fn takes_blobs(
		&mut self,
		space: SpaceId,
		peer: &ShortKey,
		offers: &[(Hash, u64)],
	) -> Result<Vec<Option<u64>>, NodeError> {
		let mut offsets = vec![None; offers.len()];
		// A revoked replica gives no blobs, as in a sync.
		if self.ended(space, peer)?.is_some_and(|ended| ended.revoked) {
			return Ok(offsets);
		}
		// Only what this replica would ask for in a sync, so that another cannot fill its
		// disk: of what is offered, as the other holds that.
		let offered: BTreeSet<Hash> = offers.iter().map(|(sealed, _)| *sealed).collect();
		let wanted: BTreeSet<Hash> = self
			.wanted_among(
				space,
				&|sealed| offered.contains(sealed),
				&BTreeSet::new(),
				usize::MAX,
			)?
			.into_iter()
			.collect();
		for (&(sealed, size), offset) in offers.iter().zip(offsets.iter_mut()) {
			if self.room_taken.contains(&sealed) {
				continue;
			}
			// A part of the drafts comes whole or not at all.
			if self.tells_drafts_in(space) && self.library.lacks_part(&sealed, size)? {
				if self.has_room(size)? {
					self.room_taken.insert(sealed);
					*offset = Some(0);
				}
				continue;
			}
			if !wanted.contains(&sealed) {
				continue;
			}
			let stored = &self.library.space(space)?.stored;
			// None whose part another connection writes.
			if stored.sealed_part_in_use(&sealed)? {
				continue;
			}
			let part = Some(stored.sealed_part_len(&sealed)).filter(|part| *part <= size);
			let part = part.unwrap_or(0);
			if !self.has_room(size - part)? {
				self.refused += 1;
				continue;
			}
			self.room_taken.insert(sealed);
			*offset = Some(part);
		}
		Ok(offsets)
	}

	fn receive_blob_from(
		&mut self,
		space: SpaceId,
		sealed: Hash,
		(size, offset): (u64, u64),
		bytes: &mut dyn Read,
	) -> Result<bool, NodeError> {
		// A blob takes long to come, and is written apart from the log.
		self.end_batch()?;
		let taken = self.room_taken.remove(&sealed);
		if !(self.space(space)?.stored.log()).has_blob_key(&sealed)? {
			// Or it is a part of the drafts that a device told of, as in a sync.
			return Ok(offset == 0
				&& self.tells_drafts_in(space)
				&& self.library.lacks_part(&sealed, size)?
				&& (taken || self.has_room(size)?)
				&& self.library.take_part(&sealed, size, bytes)?);
		}
		// The room for a blob that it took when it was offered was counted then.
		if !taken && !self.has_room(size.saturating_sub(offset))? {
			let stored = &self.space(space)?.stored;
			if stored.open_sealed_blob(&sealed)?.is_none() {
				self.refused += 1;
			}
			return Ok(false);
		}
		let now = (self.now)();
		let open = self.space(space)?;
		open.stored.gather_blobs();
		let kept =
			(open.stored).receive_sealed_blob_from(&open.keys, sealed, (size, offset), bytes);
		self.gathering.insert(space);
		let kept = kept?;
		if kept {
			self.came += 1;
			self.received_checks.push((space, sealed, now));
			self.blobs_came.insert(space);
		}
		Ok(kept)
	}

	fn finish_space(&mut self, space: SpaceId, blobs_follow: bool) -> Result<(), NodeError> {
		self.end_batch()?;
		self.save_blobs()?;
		self.save_received_checks();
		// What came may define types, or change the lists of languages.
		self.library.read_again(space)?;
		self.take_in_held_back(space, blobs_follow)?;
		// Packs that came, or what tells of them, say which recipes this replica needs from
		// nobody. One that cannot be read back now is by the holder of the sync role.
		if self.blobs_came.remove(&space) || self.received.contains(&space) {
			let began = Instant::now();
			let stop = || began.elapsed() > READ_BACK_FOR;
			let _ = self
				.library
				.take_in_packs(space, (READ_BACK_AT_ONCE, &stop));
		}
		if let Some((changes, contents)) = self.came_into.remove(&space) {
			let open = self.space(space)?;
			open.stored
				.let_go_of_recipes((&changes, &contents), &open.keys)?;
		}
		// What came may be a purge that reaches drafts, and a record may tell of one that
		// this replica knows of already.
		let personal = space == self.library.info.personal;
		let told = if personal {
			std::mem::take(&mut self.told)
		} else {
			BTreeSet::new()
		};
		let changed = self.received.contains(&space).then_some(space);
		let of: Vec<SpaceId> = told.into_iter().chain(changed).collect();
		if !of.is_empty() {
			let (now, personal) = ((self.now)(), self.library.info.personal);
			let _ = self
				.library
				.settle_writing_key(personal, now, &mut self.rng);
		}
		for of in of {
			let _ = self.library.settle_drafts(of, true, &mut self.rng);
		}
		// What came in a type's old shape, as from a device with an older program, moves to
		// its newer one.
		if self.received.remove(&space) {
			let now = (self.now)();
			self.library.settle_commits(space);
			self.library.migrate_quietly(space, now, &mut self.rng);
			// What a space's changes name of a group then takes effect as they come. What keeps
			// one from it is told as the groups are settled after the sync.
			if self.library.is_group(space)? {
				let _ = self.library.follow_in_spaces(space, now);
				self.ended.borrow_mut().clear();
				self.plan = None;
			}
		}
		Ok(())
	}

	fn pause(&mut self) -> Result<(), NodeError> {
		self.end_batch()?;
		self.save_blobs()
	}
}

/// The library as pairing changes it: what grants a new replica the space keys, and records
/// it once it has joined.
pub struct Sponsor<'a> {
	library: &'a mut Library,
	now: &'a dyn Fn() -> u64,
	/// The name of the AI agent whose replica it adds, if it adds one.
	ai_agent: Option<String>,
	/// The spaces besides the personal one chosen for that AI agent.
	spaces: Vec<SpaceId>,
	/// What the replica granted last asked with, where it connected from, and what it was
	/// granted, for listing an AI agent's replica in the spaces chosen for it.
	granted: Option<(JoinRequest, [u8; 32], Grant)>,
	/// Whether it gives the secrets to a new replica that asks for them, as the person chose.
	give_secrets: bool,
	/// What records the replica granted last.
	pending: Option<Vec<Operation>>,
	/// What the replica granted last asked for, and got.
	asked_for: AskedFor,
	/// Whether a code matched: a joiner's request came with the tag of the code's key.
	matched: bool,
	/// What the person chose for a new device of theirs: a computer or a phone, and its
	/// spaces.
	device: NewDevice,
}

/// What a new replica asked for, besides the library, as it paired.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AskedFor {
	/// Nothing, or the secrets from a replica that holds none.
	#[default]
	Nothing,
	/// The secrets, which it was not given: the replica that added it gives them later.
	Secrets,
	/// The secrets, which it was given.
	SecretsGiven,
}

impl<'a> Sponsor<'a> {
	/// Pairing of `library`, with the wall clock `now`.
	pub fn new(library: &'a mut Library, now: &'a dyn Fn() -> u64) -> Self {
		Self {
			library,
			now,
			ai_agent: None,
			spaces: Vec::new(),
			granted: None,
			give_secrets: false,
			pending: None,
			asked_for: AskedFor::Nothing,
			matched: false,
			device: NewDevice::computer(),
		}
	}

	/// The same, pairing a device of the person's as they chose: a computer, which takes
	/// every space of this device's, or the spaces chosen, and those given to it later; or a
	/// phone, which takes the personal space alone, or the spaces chosen, and asks before it
	/// takes a space given to it later
	/// ([technical design](https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#1310-devices-that-choose-their-spaces)).
	#[must_use]
	pub fn for_device(mut self, device: NewDevice) -> Self {
		self.device = device;
		self
	}

	/// The same, giving the secrets, which are unlocked, to a new replica that asks for them:
	/// the person chose to.
	#[must_use]
	pub fn giving_secrets(mut self) -> Self {
		self.give_secrets = true;
		self
	}

	/// What the replica granted last asked for, and got.
	#[must_use]
	pub fn asked_for(&self) -> AskedFor {
		self.asked_for
	}

	/// Whether the code matched: a joiner was granted, or would have been, had granting not
	/// failed. A pairing that failed before then leaves the code for another try.
	#[must_use]
	pub const fn matched(&self) -> bool {
		self.matched
	}

	/// Pairing of `library` with an AI agent's replica, named after the AI agent, as
	/// [`Sponsor::new`] pairs a replica of the user's.
	pub fn ai_agent(library: &'a mut Library, name: &str, now: &'a dyn Fn() -> u64) -> Self {
		Self::ai_agent_in(library, (name, &[]), now)
	}

	/// The same, listing the AI agent's replica in the spaces besides the personal one that
	/// the person chose for it too, which the AI agent's replica signs its listings in.
	pub fn ai_agent_in(
		library: &'a mut Library,
		(name, spaces): (&str, &[SpaceId]),
		now: &'a dyn Fn() -> u64,
	) -> Self {
		Self {
			ai_agent: Some(name.to_owned()),
			spaces: spaces.to_vec(),
			..Self::new(library, now)
		}
	}
}

impl Sponsoring for Sponsor<'_> {
	type Error = NodeError;

	fn grant<R: CryptoRng>(
		&mut self,
		request: &JoinRequest,
		endpoint: &[u8; 32],
		rng: &mut R,
	) -> Result<Grant, NodeError> {
		// Pairing asks for a grant only once the code matched.
		self.matched = true;
		let (mut grant, operations, asked_for) = self.library.prepare_replica(
			request,
			(endpoint, self.ai_agent.as_deref(), self.give_secrets),
			(self.now)(),
			rng,
		)?;
		// The AI agent's replica signs its listing in each space chosen, as the user's
		// member there.
		self.library.check_ai_spaces(&self.spaces)?;
		let mut chosen = Vec::new();
		for &space in &self.spaces {
			let member = self.library.member_in(space)?.ok_or(NodeError::NotListed)?;
			chosen.push((space, member));
		}
		chosen.sort();
		chosen.dedup();
		grant.chosen = chosen;
		grant.asks_first = self.ai_agent.is_none() && self.device.phone;
		self.pending = Some(operations);
		self.granted = Some((request.clone(), *endpoint, grant.clone()));
		self.asked_for = asked_for;
		Ok(grant)
	}

	fn record<R: CryptoRng>(&mut self, listings: &[String], rng: &mut R) -> Result<(), NodeError> {
		let Some(operations) = self.pending.take() else {
			return Ok(());
		};
		let Some((request, endpoint, grant)) = &self.granted else {
			return Err(NodeError::Damaged(
				"pairing records a replica that it granted nothing".to_owned(),
			));
		};
		let personal = self.library.info.personal;
		let wall_millis = (self.now)();
		// Its listing in the personal space, which its key signed for the record and the
		// owner that the grant named, as an AI agent's if it is one, with the encryption key it
		// asked with, goes with its records there: no other lists it.
		let Some((own, chosen)) = listings.split_first() else {
			return Err(NodeError::Damaged(
				"the new replica sent no listing of its own".to_owned(),
			));
		};
		let encryption = nibkeep_governance::encryption_hash(&request.encryption.to_bytes());
		Listing::from_text(own)
			.filter(|listing| {
				listing.space == personal
					&& listing.record == grant.replica
					&& listing.owner == grant.user
					&& listing.ai_agent == grant.ai_agent
					&& listing.key == request.signing
					&& listing.encryption == encryption
					&& listing.verifies()
			})
			.ok_or_else(|| {
				NodeError::Damaged("the new replica's listing is not the one asked for".to_owned())
			})?;
		let mut operations = operations;
		operations.push(Operation::assert(Statement::new(
			StatementId::random(rng),
			grant.replica,
			fields::LISTING,
			Value::Text(own.clone()),
		)));
		// An AI agent's listings in the spaces chosen for it are checked before anything is
		// committed; the personal space's entries go with its records there.
		let mut listed = Vec::new();
		if let Some(name) = &self.ai_agent
			&& !grant.chosen.is_empty()
		{
			let prepared =
				self.library
					.ai_agent_listings((request, endpoint, grant, name), chosen, rng)?;
			operations.extend(prepared.entries);
			listed = prepared.spaces;
		}
		// A device of the person's gets the spaces chosen for it, with its records: it takes
		// them after its first sync, whatever it says of the spaces given to it later.
		if self.ai_agent.is_none() {
			operations.extend(self.library.entries_for_new(
				(grant.replica, &request.encryption),
				&self.device,
				rng,
			)?);
		}
		self.library
			.commit(personal, operations, wall_millis, rng)?;
		self.library.list_ai_agent(listed, wall_millis, rng)
	}
}

/// A new replica that is joining a library: its keys, and the names of its device and app,
/// before the sponsor grants it the space keys.
pub struct Joining<'a> {
	signing: SigningKey,
	decryption: DecryptionKey,
	device: String,
	app: String,
	/// The key it asks for the secrets with, if it does, and how its secrets compartment is
	/// protected.
	secrets: Option<(DecryptionKey, NewProtection<'a>)>,
	/// That compartment, once sealed, and its key.
	sealed: Option<(SealedSecrets, CompartmentKey)>,
}

impl<'a> Joining<'a> {
	/// A new replica on a device, kept by an app, with new keys.
	///
	/// # Errors
	///
	/// Returns [`NodeError::EmptyName`] if a name is empty.
	pub fn new(device: &str, app: &str, rng: &mut impl CryptoRng) -> Result<Self, NodeError> {
		if device.is_empty() || app.is_empty() {
			return Err(NodeError::EmptyName);
		}
		// The sponsor refuses longer names, which would spend the code.
		if device.len().max(app.len()) > MAX_NAME_LEN {
			return Err(NodeError::LongName(MAX_NAME_LEN));
		}
		Ok(Self {
			signing: SigningKey::generate(rng),
			decryption: DecryptionKey::generate(rng),
			device: device.to_owned(),
			app: app.to_owned(),
			secrets: None,
			sealed: None,
		})
	}

	/// Asks the sponsor for the secrets too, with a new secrets key, which the new library
	/// keeps in a secrets compartment protected as `protection` says, never by the library's
	/// passphrase: the sponsor gives them, if it holds them and the person chose to there.
	/// After its first sync, the new replica states that it asks the sponsor, with that key,
	/// and takes what was given; if the sponsor held none, the compartment is removed again.
	#[must_use]
	pub fn asking_for_secrets(
		mut self,
		protection: NewProtection<'a>,
		rng: &mut impl CryptoRng,
	) -> Self {
		self.secrets = Some((DecryptionKey::generate(rng), protection));
		self
	}

	/// Whether it asks for the secrets.
	pub(crate) fn asks_for_secrets(&self) -> bool {
		self.secrets.is_some()
	}

	/// Seals the compartment that receives the secrets, if it asks for them, before the
	/// sponsor is found: the person may turn a keystore's prompt down, which then spends no
	/// code, or take longer than the sponsor waits.
	///
	/// # Errors
	///
	/// Returns an error if the passphrase cannot be used or the keystore fails.
	pub(crate) fn seal_secrets(&mut self, rng: &mut impl CryptoRng) -> Result<(), NodeError> {
		if self.sealed.is_some() {
			return Ok(());
		}
		let Some((decryption, protection)) = &self.secrets else {
			return Ok(());
		};
		let keys = SecretsKeys {
			spaces: SpaceKeyMap::new(),
			decryption: decryption.clone(),
		};
		self.sealed = Some(SealedSecrets::seal(&keys, protection, rng)?);
		Ok(())
	}

	/// Refuses the library's own passphrase for the secrets, before the code is spent.
	pub(crate) fn check_secrets_protection(
		&self,
		protection: &NewProtection<'_>,
	) -> Result<(), NodeError> {
		if let (
			Some((_, NewProtection::Passphrase(secrets, _))),
			NewProtection::Passphrase(library, _),
		) = (&self.secrets, protection)
			&& secrets == library
		{
			return Err(NodeError::LibraryPassphrase);
		}
		Ok(())
	}

	/// What it asks the sponsor for.
	#[must_use]
	pub fn request(&self) -> JoinRequest {
		JoinRequest {
			signing: self.signing.verifying_key(),
			encryption: self.decryption.encryption_key(),
			device: self.device.clone(),
			app: self.app.clone(),
			secrets: self
				.secrets
				.as_ref()
				.map(|(decryption, _)| decryption.encryption_key()),
		}
	}

	/// The 32-byte secret of its endpoint key.
	pub(crate) fn endpoint_secret(&self) -> Key {
		endpoint_secret(&self.signing)
	}

	/// Its keys and the names of its device and app, for a replica that lists itself, as a
	/// device that a recovery code brings back does; it asks nobody for the secrets, so a
	/// request for them is dropped.
	pub(crate) fn into_parts(self) -> (SigningKey, DecryptionKey, String, String) {
		(self.signing, self.decryption, self.device, self.app)
	}

	/// Starts the new replica's endpoint, as [`Library::network`] does.
	///
	/// # Errors
	///
	/// Returns an error if networking cannot start.
	pub fn network(
		&self,
		options: nibkeep_net::Options,
	) -> Result<nibkeep_net::Network, NodeError> {
		crate::network::start_network(&self.endpoint_secret(), options)
	}

	/// Makes the library in a directory that holds none, from what the sponsor granted:
	/// the new replica's keys, protected as `protection` says, with the space keys, and the
	/// library file. Its spaces are empty until it syncs. If making it fails, what was
	/// written is removed, keystore keys included.
	///
	/// # Errors
	///
	/// Returns an error if the directory holds a library already, the grant's keys do not
	/// open or lack the personal space, or the files cannot be written.
	pub fn make(
		mut self,
		directory: &Path,
		grant: &Grant,
		protection: &NewProtection<'_>,
		rng: &mut impl CryptoRng,
	) -> Result<Library, NodeError> {
		// Its records are derived from the personal space and its key, as its listing says.
		let own = self.signing.verifying_key();
		if grant.replica != nibkeep_governance::replica_record(grant.space, &own)
			|| grant.device != nibkeep_governance::device_record(grant.space, &own)
		{
			return Err(NodeError::Damaged(
				"the grant names records that are not this replica's".to_owned(),
			));
		}
		// Sealed already, unless it was made without [`join`](crate::join).
		self.seal_secrets(rng)?;
		let sealed = self.sealed.take();
		let spaces =
			nibkeep_governance::open_space_keys(&self.decryption, grant.replica, &grant.keys)
				.map_err(|_| {
					NodeError::Damaged("the space keys of the grant do not open".to_owned())
				})?;
		if !spaces.contains_key(&grant.space) {
			return Err(NodeError::Damaged(
				"the grant lacks the keys of the personal space".to_owned(),
			));
		}
		let folder = new_replica_folder(directory, super::wall_clock(), rng)?;
		let in_use = super::in_use::InUse::take(&folder)?;
		let directory = folder.as_path();
		let keys_path = directory.join(KEYS);
		let replica = ReplicaKeys {
			signing: self.signing,
			decryption: self.decryption,
			storage: Key::generate(rng),
			spaces,
		};
		let info = Info {
			user: grant.user,
			device: grant.device,
			replica: grant.replica,
			personal: grant.space,
		};
		let (mut key_file, compartment) = match KeyFile::create(&replica, protection, rng) {
			Ok(created) => created,
			Err(error) => {
				drop(in_use);
				let _ = fs::remove_dir_all(directory);
				return Err(error.into());
			}
		};
		// The compartment that receives the secrets, if it asks for them, is written with the
		// rest of the library, so that the key it asked with is never only in memory.
		let secrets_compartment = sealed.map(|(sealed, key)| {
			key_file.put_secrets(sealed);
			key
		});
		let made = (|| {
			key_file.write(&keys_path)?;
			let code_types = code_types();
			let mut spaces = std::collections::BTreeMap::new();
			for (&id, epochs) in &replica.spaces {
				let log = log_path(directory, id);
				spaces.insert(
					id,
					Space::open(&log, id, epochs, &replica.storage, &code_types)?,
				);
			}
			info.write(&directory.join(INFO))?;
			Ok::<_, NodeError>((code_types, spaces))
		})();
		match made {
			Ok((code_types, spaces)) => {
				let mut library = Library {
					directory: directory.to_owned(),
					key_file,
					compartment,
					secrets_compartment,
					replica,
					info,
					spaces,
					chosen: None,
					code_types,
					languages: nibkeep_model::Languages::default(),
					language_statements: std::collections::BTreeSet::new(),
					in_use,
					wall: std::cell::Cell::new(super::wall_clock()),
					accounts_refreshed: std::cell::RefCell::new(BTreeMap::new()),
					keys_read: None,
					noting: std::cell::RefCell::default(),
					acting: None,
					migrations: nibkeep_std::migrations(),
					migrating: false,
					giving_key: None,
					thumbnailer: None,
				};
				library.refresh_languages()?;
				library.choose_writing_keys()?;
				Ok(library)
			}
			Err(error) => {
				drop(in_use);
				let _ = fs::remove_dir_all(directory);
				key_file.discard();
				Err(error)
			}
		}
	}
}

impl Library {
	/// Removes a library that a new replica made, keystore keys included, after its first
	/// sync failed: the pairing failed, and the sponsor deletes the replica's records.
	pub(crate) fn remove_unsynced(self) {
		let directory = self.directory.clone();
		let key_file = self.key_file.clone();
		drop(self);
		// The folder is this replica's own, made as it joined.
		let _ = fs::remove_dir_all(directory);
		key_file.discard();
	}
}

#[cfg(test)]
mod tests {
	use super::{MIN_FREE_BYTES, leaves_room};

	#[test]
	fn a_blob_is_taken_only_if_a_gibibyte_stays_free() {
		assert!(leaves_room(MIN_FREE_BYTES + 10, 10));
		assert!(!leaves_room(MIN_FREE_BYTES + 10, 11));
		assert!(!leaves_room(5, 10), "a blob larger than the free space");
		assert!(leaves_room(u64::MAX, u64::MAX - MIN_FREE_BYTES));
	}
}
