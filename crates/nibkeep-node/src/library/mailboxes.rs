//! The mailboxes that a space names, through which its replicas sync when they are never
//! online at the same time: the record `org.nibkeep.mailbox`, which counts only in a
//! governing change that counts, and so in a space with members only as an admin's
//! ([identity specification](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/identity.md#12-mailboxes));
//! which mailboxes a replica uses, which logs it syncs with each, and who may use each log
//! ([sync specification](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/sync.md#8-mailboxes)).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;

use nibkeep_base::{EntityId, MailboxId, SpaceId, StatementId};
use nibkeep_crypto::rand_core::CryptoRng;
use nibkeep_crypto::{KeyId, VerifyingKey};
use nibkeep_governance::Role as MemberRole;
use nibkeep_log::ChangeId;
use nibkeep_model::{Operation, Statement, Value, fields};
use nibkeep_sync::mailbox::{MOST_LISTED, MOST_OWNERS, from_z_base_32, z_base_32};
use nibkeep_time::Timestamp;

use super::Library;
use super::addresses::{Address, Relay};
use crate::NodeError;

/// The most mailboxes that stand in a space.
pub const MOST_MAILBOXES: usize = 2;

/// The largest file that a mailbox keeps until it is released, unless the person says
/// otherwise: 1 MiB, which takes in notes, documents and small pictures, while photos and
/// videos travel as temporary files, which go after 30 days, so that a family's photos do
/// not fill the mailbox for good.
pub const DEFAULT_KEPT: u64 = 1 << 20;

/// A space's record of a mailbox: the relay, where its mailbox endpoint is, the mailbox, its
/// owner, and the largest file that it keeps until it is released.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MailboxRecord {
	/// The relay's endpoint ID.
	pub relay: [u8; 32],
	/// The host and port of the relay's mailbox endpoint.
	pub at: Address,
	/// The mailbox.
	pub mailbox: MailboxId,
	/// The ID of the user who owns it.
	pub owner: EntityId,
	/// The size, in bytes, of the largest file that the mailbox keeps until it is released;
	/// a larger one is a temporary file.
	pub kept: u64,
}

/// The rank of a record of a mailbox among those that the spaces a replica holds state, to
/// say where it is and whose it is: whether it is outside the personal space, then its time.
type Rank = (bool, Timestamp);

/// A text that is no mailbox's record of this version, which a replica skips.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("not a mailbox's record")]
pub struct NotARecord;

impl fmt::Display for MailboxRecord {
	/// The record's five entries, separated by single spaces.
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(
			f,
			"{} {} {} {} {}",
			z_base_32(&self.relay),
			self.at,
			self.mailbox,
			self.owner,
			self.kept
		)
	}
}

impl FromStr for MailboxRecord {
	type Err = NotARecord;

	/// Reads a record of exactly five entries, each in the form that the identity
	/// specification gives it: the relay in lowercase z-base-32, an address, two identifiers
	/// in their text form, and a decimal size without leading zeros.
	fn from_str(text: &str) -> Result<Self, Self::Err> {
		let entries: Vec<&str> = text.split(' ').collect();
		let [relay, at, mailbox, owner, kept] = entries[..] else {
			return Err(NotARecord);
		};
		let relay = from_z_base_32(relay)
			.filter(|read| z_base_32(read) == relay)
			.ok_or(NotARecord)?;
		let is_decimal = !kept.is_empty()
			&& kept.bytes().all(|byte| byte.is_ascii_digit())
			&& (kept == "0" || !kept.starts_with('0'));
		if !is_decimal {
			return Err(NotARecord);
		}
		Ok(Self {
			relay,
			at: at.parse().map_err(|_| NotARecord)?,
			mailbox: read_id(mailbox)?,
			owner: read_id(owner)?,
			kept: kept.parse().map_err(|_| NotARecord)?,
		})
	}
}

/// An identifier in its text form, as written by its own `Display`, and no other.
fn read_id<T: FromStr + fmt::Display>(text: &str) -> Result<T, NotARecord> {
	let id: T = text.parse().map_err(|_| NotARecord)?;
	if id.to_string() == text {
		Ok(id)
	} else {
		Err(NotARecord)
	}
}

/// A mailbox that a space names, by a statement that stands there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamedMailbox {
	/// The record.
	pub record: MailboxRecord,
	/// The statement that states it.
	pub statement: StatementId,
	/// The entity that it is stated on.
	pub entity: EntityId,
	/// The key whose governing change stated it.
	pub author: KeyId,
	/// The time of that change.
	pub stated: Timestamp,
}

/// A mailbox that this replica uses, as the spaces that it holds name it: those whose
/// records name the mailbox, owned by its user or by a member of the space with a role.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsedMailbox {
	/// The relay's endpoint ID.
	pub relay: [u8; 32],
	/// The host and port of the relay's mailbox endpoint, as the earliest record names it.
	pub at: Address,
	/// The mailbox.
	pub mailbox: MailboxId,
	/// The ID of the user who owns it.
	pub owner: EntityId,
	/// The owner's name: the user's own, or the member's in a space that names it.
	pub owner_name: Option<String>,
	/// Whether the owner is this replica's user, so that its devices control the mailbox.
	pub own: bool,
	/// The spaces that name it, in the order of their IDs.
	pub spaces: Vec<MailboxUse>,
	/// The logs that this replica syncs with it: the spaces that name it, and the groups whose
	/// logs their syncs carry, sorted.
	pub logs: Vec<SpaceId>,
}

/// A space that names a mailbox that this replica uses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MailboxUse {
	/// The space.
	pub space: SpaceId,
	/// The largest file that the mailbox keeps for good, as the space's record says.
	pub kept: u64,
	/// Whether another person chose the mailbox: the record was stated by a replica of a
	/// member who is not this replica's user.
	pub by_other: bool,
}

/// The owner of a mailbox that a replica uses, as [`Library::owner_in`] finds it.
struct Owner {
	/// The owner's name, if it has one.
	name: Option<String>,
}

impl UsedMailbox {
	/// Whether the mailbox's endpoint is on the host of `relay`, whose links may carry a
	/// guest pass of it.
	#[must_use]
	pub fn on_host_of(&self, relay: &Relay) -> bool {
		self.at.host().eq_ignore_ascii_case(&relay.host())
	}

	/// The largest file of `log` that the mailbox keeps for good: as the space's record says,
	/// or for a group's log, which holds no files, the most that a space that carries it says.
	#[must_use]
	pub fn kept_of(&self, log: SpaceId) -> u64 {
		self.spaces
			.iter()
			.find(|used| used.space == log)
			.map_or_else(
				|| self.spaces.iter().map(|used| used.kept).max().unwrap_or(0),
				|used| used.kept,
			)
	}
}

impl Library {
	/// The mailboxes that a space names, as they stand: of the counting governing changes'
	/// records of a mailbox that no counting governing change retracted, those of the two
	/// earliest changes, by timestamp and then by ID, each mailbox once. A value of another
	/// form is skipped.
	///
	/// # Errors
	///
	/// Returns an error if the space cannot be read.
	pub fn named_mailboxes(&self, space: SpaceId) -> Result<Vec<NamedMailbox>, NodeError> {
		let mut named = self.mailbox_statements(space)?;
		let mut seen = BTreeSet::new();
		named.retain(|found| seen.insert((found.record.relay, found.record.mailbox)));
		named.truncate(MOST_MAILBOXES);
		Ok(named)
	}

	/// Every record of a mailbox in a space that a counting governing change states and none
	/// retracts, in the order of their changes, by timestamp and then by ID; a value of
	/// another form is skipped.
	fn mailbox_statements(&self, space: SpaceId) -> Result<Vec<NamedMailbox>, NodeError> {
		let open = self.space(space)?;
		let log = open.stored.log();
		let retracted = log.governing_retractions(&open.keys)?;
		let mut found: Vec<(Timestamp, ChangeId, NamedMailbox)> = Vec::new();
		for governing in log.governing_statements(&open.keys)? {
			let Some(text) = governing.counting_text(&fields::MAILBOX) else {
				continue;
			};
			// Only a retraction scoped to the statement's own entity takes it away, as
			// governance allowed the author that entity alone.
			let id = governing.statement.id;
			if retracted.contains(&(Some(governing.statement.entity), id))
				|| retracted.contains(&(None, id))
			{
				continue;
			}
			let Ok(record) = text.parse::<MailboxRecord>() else {
				continue;
			};
			found.push((
				governing.timestamp,
				governing.change,
				NamedMailbox {
					record,
					statement: governing.statement.id,
					entity: governing.statement.entity,
					author: governing.author,
					stated: governing.timestamp,
				},
			));
		}
		found.sort_by_key(|(at, change, named)| (*at, *change, named.statement));
		Ok(found.into_iter().map(|(_, _, named)| named).collect())
	}

	/// Names a mailbox in a space, in a governing change: in place of the space's record of
	/// the same mailbox, if there is one, as to change the largest file that it keeps. In a
	/// space with members only an admin's record counts; in the personal space, any of the
	/// user's replicas'.
	///
	/// # Errors
	///
	/// Returns [`NodeError::AdminsOnly`] if this replica's member is no admin of a space with
	/// members, [`NodeError::AiAgentMayNot`] for an AI agent's replica,
	/// [`NodeError::TwoMailboxes`] if the space names two others, and an error if the space
	/// cannot be read or the change saved.
	pub fn name_mailbox(
		&mut self,
		space: SpaceId,
		record: &MailboxRecord,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<(), NodeError> {
		self.check_naming(space, record)?;
		let same = |found: &NamedMailbox| {
			found.record.relay == record.relay && found.record.mailbox == record.mailbox
		};
		let entity = self
			.space(space)?
			.own_entity()?
			.ok_or_else(|| NodeError::Damaged(format!("the space {space} has no record")))?;
		// Every record of the same mailbox goes, wherever it is stated.
		let mut replaced: BTreeMap<EntityId, Vec<StatementId>> = BTreeMap::new();
		for found in self
			.mailbox_statements(space)?
			.iter()
			.filter(|found| same(found))
		{
			replaced
				.entry(found.entity)
				.or_default()
				.push(found.statement);
		}
		let mut operations = vec![Operation::replace(
			Statement::new(
				StatementId::random(rng),
				entity,
				fields::MAILBOX,
				Value::Text(record.to_string()),
			),
			replaced.remove(&entity).unwrap_or_default(),
		)];
		operations.extend(
			replaced
				.into_iter()
				.map(|(entity, statements)| Operation::retract(entity, statements)),
		);
		self.commit(space, operations, wall_millis, rng)
	}

	/// Takes a mailbox out of a space: retracts, in a governing change, every record there
	/// that names it. Returns whether the space named it.
	///
	/// # Errors
	///
	/// As [`Library::name_mailbox`].
	pub fn unname_mailbox(
		&mut self,
		space: SpaceId,
		mailbox: MailboxId,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<bool, NodeError> {
		self.check_mailbox_governs(space)?;
		let mut retracted: BTreeMap<EntityId, Vec<StatementId>> = BTreeMap::new();
		for found in self.mailbox_statements(space)? {
			if found.record.mailbox == mailbox {
				retracted
					.entry(found.entity)
					.or_default()
					.push(found.statement);
			}
		}
		if retracted.is_empty() {
			return Ok(false);
		}
		let operations = retracted
			.into_iter()
			.map(|(entity, statements)| Operation::retract(entity, statements))
			.collect();
		let before = self.own_mailboxes_named(space, mailbox)?;
		self.commit(space, operations, wall_millis, rng)?;
		self.withdraw_where_not_used(before, wall_millis, rng)?;
		Ok(true)
	}

	/// Moves the records of `mailbox` in a space to the relay `relay` at `at`: replaces, in
	/// one governing change, every record there that names the mailbox, at any relay, with one
	/// that names the new relay, of the owner and largest kept file of the earliest. Returns
	/// whether the space named the mailbox.
	///
	/// # Errors
	///
	/// As [`Library::name_mailbox`].
	pub fn move_mailbox(
		&mut self,
		space: SpaceId,
		mailbox: MailboxId,
		(relay, at): ([u8; 32], &Address),
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<bool, NodeError> {
		self.check_mailbox_governs(space)?;
		let found: Vec<NamedMailbox> = self
			.mailbox_statements(space)?
			.into_iter()
			.filter(|found| found.record.mailbox == mailbox)
			.collect();
		let Some(first) = found.first() else {
			return Ok(false);
		};
		let record = MailboxRecord {
			relay,
			at: at.clone(),
			..first.record.clone()
		};
		let entity = self
			.space(space)?
			.own_entity()?
			.ok_or_else(|| NodeError::Damaged(format!("the space {space} has no record")))?;
		let mut replaced: BTreeMap<EntityId, Vec<StatementId>> = BTreeMap::new();
		for found in &found {
			replaced
				.entry(found.entity)
				.or_default()
				.push(found.statement);
		}
		let mut operations = vec![Operation::replace(
			Statement::new(
				StatementId::random(rng),
				entity,
				fields::MAILBOX,
				Value::Text(record.to_string()),
			),
			replaced.remove(&entity).unwrap_or_default(),
		)];
		operations.extend(
			replaced
				.into_iter()
				.map(|(entity, statements)| Operation::retract(entity, statements)),
		);
		let mut before = self.own_mailboxes_named(space, mailbox)?;
		before.retain(|before| before.relay != relay);
		self.commit(space, operations, wall_millis, rng)?;
		self.withdraw_where_not_used(before, wall_millis, rng)?;
		Ok(true)
	}

	/// Withdraws the accounts of each of the mailboxes `before` in those of its logs that no
	/// space puts there any more: a group of one may be in another.
	fn withdraw_where_not_used(
		&mut self,
		before: Vec<UsedMailbox>,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<(), NodeError> {
		let used = self.mailboxes_in_use()?;
		for mut before in before {
			before.logs.retain(|log| {
				!used.iter().any(|now| {
					now.relay == before.relay
						&& now.mailbox == before.mailbox
						&& now.logs.contains(log)
				})
			});
			self.withdraw_accounts(&before, wall_millis, rng)?;
		}
		Ok(())
	}

	/// The person's own mailbox of this ID, at each relay where the records of a space name it:
	/// by those records alone, as the personal space may not name it there any more.
	fn own_mailboxes_named(
		&self,
		space: SpaceId,
		mailbox: MailboxId,
	) -> Result<Vec<UsedMailbox>, NodeError> {
		let mut named: BTreeMap<[u8; 32], UsedMailbox> = BTreeMap::new();
		let mut logs = vec![space];
		logs.extend(self.inner_groups(space).unwrap_or_default());
		logs.retain(|log| self.spaces.contains_key(log));
		for found in self.mailbox_statements(space)? {
			let record = found.record;
			if record.mailbox == mailbox && record.owner == self.info.user {
				named.entry(record.relay).or_insert(UsedMailbox {
					relay: record.relay,
					at: record.at,
					mailbox,
					owner: record.owner,
					owner_name: None,
					own: true,
					spaces: Vec::new(),
					logs: logs.clone(),
				});
			}
		}
		Ok(named.into_values().collect())
	}

	/// Checks that this replica may name `record`'s mailbox in a space: as
	/// [`Library::check_mailbox_governs`] says, where the space names fewer than two others.
	pub(crate) fn check_naming(
		&self,
		space: SpaceId,
		record: &MailboxRecord,
	) -> Result<(), NodeError> {
		self.check_mailbox_governs(space)?;
		let named = self.named_mailboxes(space)?;
		let same = named.iter().any(|found| {
			found.record.relay == record.relay && found.record.mailbox == record.mailbox
		});
		if named.len() >= MOST_MAILBOXES && !same {
			return Err(NodeError::TwoMailboxes);
		}
		Ok(())
	}

	/// Whether a mailbox that this replica uses is on the host of `relay`, so that a link
	/// through that relay may carry a guest pass ([`crate::link_with_guest`]).
	///
	/// # Errors
	///
	/// Returns an error if the personal space cannot be read.
	pub fn has_mailbox_on(&self, relay: &Relay) -> Result<bool, NodeError> {
		Ok(self
			.mailboxes_in_use()?
			.iter()
			.any(|used| used.on_host_of(relay)))
	}

	/// The ID of this replica's user.
	#[must_use]
	pub fn user_id(&self) -> EntityId {
		self.info.user
	}

	/// The ID of this replica's own signing key.
	pub(crate) fn own_key_id(&self) -> KeyId {
		self.replica.signing.id()
	}

	/// Whether the replica holds a space or group, and is not revoked there.
	pub(crate) fn holds_space(&self, space: SpaceId) -> bool {
		self.spaces.contains_key(&space) && self.check_not_revoked(space).is_ok()
	}

	/// Checks that this replica may name a mailbox in a space, or take one out, as
	/// [`Library::name_mailbox`] says.
	///
	/// # Errors
	///
	/// Those of [`Library::name_mailbox`] that come before it writes.
	pub fn check_may_name_mailbox(&self, space: SpaceId) -> Result<(), NodeError> {
		self.check_mailbox_governs(space)
	}

	/// Checks that this replica may name a mailbox in a space, or take one out: an admin's in
	/// a space with members, and none of an AI agent's.
	fn check_mailbox_governs(&self, space: SpaceId) -> Result<(), NodeError> {
		self.check_not_revoked(space)?;
		if self.is_ai_agent()? {
			return Err(NodeError::AiAgentMayNot("put a space in a mailbox"));
		}
		if space != self.info.personal && self.has_members(space)? {
			self.check_admin(space, "put the space in a mailbox, or take it out")?;
		}
		Ok(())
	}

	/// The mailboxes that this replica uses: those that the spaces it holds name, whose
	/// owner is its user, or a member of the space with a role, directly or through a group
	/// in it; each with the logs that it syncs there. A space that cannot be read, but the
	/// personal space, is passed over.
	///
	/// The personal space's record of a mailbox says where it is and whose it is, as only
	/// the user's devices state it; another's, the earliest record. A mailbox is the user's
	/// own only if the personal space names it: an admin of another space may name any
	/// mailbox there, as of any member, the user too.
	///
	/// # Errors
	///
	/// Returns an error if the personal space cannot be read.
	pub fn mailboxes_in_use(&self) -> Result<Vec<UsedMailbox>, NodeError> {
		let personal = self.info.personal;
		// Each mailbox with the rank of the record that says where it is: the personal
		// space's first, then the earliest.
		let mut used: BTreeMap<([u8; 32], MailboxId), (Rank, UsedMailbox)> = BTreeMap::new();
		for space in self.held_spaces() {
			let named = match self.named_mailboxes(space) {
				Ok(named) => named,
				Err(error) if space == self.info.personal => return Err(error),
				Err(_) => continue,
			};
			for found in named {
				let record = &found.record;
				let Ok(Some(Owner { name: owner_name })) = self.owner_in(space, record.owner)
				else {
					continue;
				};
				let by_other = self.stated_by_other(space, found.author).unwrap_or(false);
				// In the personal space, every record that counts is of the user's own.
				let rank = (space != personal, found.stated);
				let entry = used
					.entry((record.relay, record.mailbox))
					.or_insert_with(|| {
						(
							rank,
							UsedMailbox {
								relay: record.relay,
								at: record.at.clone(),
								mailbox: record.mailbox,
								owner: record.owner,
								owner_name: owner_name.clone(),
								own: false,
								spaces: Vec::new(),
								logs: Vec::new(),
							},
						)
					});
				if rank < entry.0 {
					entry.0 = rank;
					entry.1.at = record.at.clone();
					entry.1.owner = record.owner;
					entry.1.owner_name = owner_name;
				}
				entry.1.own |= space == personal && record.owner == self.info.user;
				entry.1.spaces.push(MailboxUse {
					space,
					kept: record.kept,
					by_other,
				});
			}
		}
		let mut mailboxes = Vec::new();
		for (_, (_, mut mailbox)) in used {
			let mut logs = BTreeSet::new();
			for used in &mailbox.spaces {
				logs.insert(used.space);
				for group in self.inner_groups(used.space).unwrap_or_default() {
					if self.spaces.contains_key(&group) {
						logs.insert(group);
					}
				}
			}
			mailbox.spaces.sort_by_key(|used| used.space);
			mailbox.logs = logs.into_iter().collect();
			mailboxes.push(mailbox);
		}
		Ok(mailboxes)
	}

	/// Whether this replica uses a mailbox of `owner` that `space` names: the owner, with its
	/// name, if it is its user, or a member of the space with a role, directly or through a
	/// group in it; `None` if not. A path through a group gives the lower of the group's role
	/// and the member's there, at every level, so only a group that is in the space, and has
	/// a role other than `none` there, gives one.
	fn owner_in(&self, space: SpaceId, owner: EntityId) -> Result<Option<Owner>, NodeError> {
		if owner == self.info.user {
			return Ok(Some(Owner {
				name: self.user_and_device()?.0.name,
			}));
		}
		if space == self.info.personal || !self.has_members(space)? {
			return Ok(None);
		}
		let mut places = vec![space];
		let mut seen = BTreeSet::from([space]);
		while let Some(place) = places.pop() {
			let open = self.space(place)?;
			for group in open.stored.log().groups(&open.keys)? {
				let inner = group.group.group;
				if group.agreed
					&& group.role.is_some_and(|role| role != MemberRole::None)
					&& self.spaces.contains_key(&inner)
					&& seen.insert(inner)
				{
					places.push(inner);
				}
			}
			let roles = open.stored.log().member_roles(&open.keys)?;
			let (users, _) = self.users_and_owners(place)?;
			for (record, user) in users {
				if user == owner
					&& roles
						.get(&record)
						.is_some_and(|role| *role != MemberRole::None)
				{
					let name = super::entities::display_name(
						open.stored.log().state(),
						&open.types,
						&self.languages,
						record,
					)?;
					return Ok(Some(Owner { name }));
				}
			}
		}
		Ok(None)
	}

	/// Whether the key that stated a record in a space is another person's: a replica of a
	/// member whose user is not this replica's.
	fn stated_by_other(&self, space: SpaceId, author: KeyId) -> Result<bool, NodeError> {
		if space == self.info.personal || !self.has_members(space)? {
			return Ok(false);
		}
		let (users, owners) = self.users_and_owners(space)?;
		Ok(owners
			.get(author.as_bytes())
			.and_then(|member| users.get(member))
			.is_none_or(|user| *user != self.info.user))
	}

	/// The owner devices of this replica's user's mailboxes: the user's replicas that the
	/// personal space lists and does not revoke, but AI agents', by the IDs of their keys, in
	/// the order in which the log ranks them when two revoke each other: those listed
	/// otherwise before those listed through a recovery code, and of each the one listed first
	/// before the others. At most [`MOST_OWNERS`].
	///
	/// # Errors
	///
	/// Returns an error if the personal space cannot be read.
	pub fn owner_devices(&self) -> Result<Vec<KeyId>, NodeError> {
		let mut owners: Vec<KeyId> = self
			.replicas()?
			.into_iter()
			.filter(|replica| !replica.revoked && !replica.ai_agent)
			.filter_map(|replica| replica.signing.map(|key| key.id()))
			.collect();
		let open = self.space(self.info.personal)?;
		open.stored.log().sort_by_added(&mut owners, &open.keys)?;
		owners.truncate(MOST_OWNERS);
		Ok(owners)
	}

	/// The name of the user's device whose replica has `key`, as the personal space tells it;
	/// `None` if it lists no such replica, or the device has no name.
	pub(crate) fn device_with(&self, key: KeyId) -> Result<Option<String>, NodeError> {
		Ok(self
			.replicas()?
			.into_iter()
			.find(|replica| replica.signing.as_ref().map(VerifyingKey::id) == Some(key))
			.and_then(|replica| replica.device_name))
	}

	/// Whether the personal space revokes `key` for good, so that it could not revoke back who
	/// revoked it and stay, and this replica was added there before it.
	pub(crate) fn revoked_for_good_by_older(&self, key: KeyId) -> Result<bool, NodeError> {
		let open = self.space(self.info.personal)?;
		let log = open.stored.log();
		Ok(log.is_revoked(key, &open.keys)?
			&& !log.may_revoke_back(key, &open.keys)?
			&& log.added_before(self.own_key_id(), key, &open.keys)?)
	}

	/// Whether the personal space lists a replica with `key`, revoked or not.
	pub(crate) fn knows_replica(&self, key: KeyId) -> Result<bool, NodeError> {
		let roster = self.roster(self.info.personal)?;
		Ok(roster.replicas().any(|replica| {
			roster
				.keys_of(replica)
				.iter()
				.any(|known| known.id() == key)
		}))
	}

	/// The access list of a log in a mailbox: the keys of the replicas with which this
	/// replica syncs that space or group (sync specification, section 4), listed there and
	/// neither revoked nor ended, so that no heard replica is on it; and, for a group, those
	/// of each space that adds it and that remain there. Without this replica's own key, and
	/// without `owners`, which use every log anyway; sorted, at most [`MOST_LISTED`].
	///
	/// # Errors
	///
	/// Returns an error if the log's space cannot be read.
	pub fn access_list(&self, log: SpaceId, owners: &[KeyId]) -> Result<Vec<KeyId>, NodeError> {
		let mut keys = self.remaining_keys(log)?;
		for space in self.spaces() {
			if space == log || space == self.info.personal {
				continue;
			}
			if self.inner_groups(space).unwrap_or_default().contains(&log)
				&& let Ok(more) = self.remaining_keys(space)
			{
				keys.extend(more);
			}
		}
		keys.remove(&self.replica.signing.id());
		for owner in owners {
			keys.remove(owner);
		}
		Ok(keys.into_iter().take(MOST_LISTED).collect())
	}

	/// The keys of the replicas that this replica knows to have used a space or group, and
	/// that may use it no more: those that it lists, directly or through its groups, and
	/// revokes or ends, and its user's revoked replicas'. A key that a mailbox's list added,
	/// or that one of them added there, goes as an owner device sets the list again.
	///
	/// # Errors
	///
	/// Returns an error if the space or the personal space cannot be read.
	pub(crate) fn ended_keys(&self, space: SpaceId) -> Result<BTreeSet<KeyId>, NodeError> {
		let open = self.space(space)?;
		let log = open.stored.log();
		let roster = log.roster(&open.keys)?;
		let mut known: BTreeSet<KeyId> = roster
			.replicas()
			.flat_map(|record| roster.keys_of(record).iter().map(VerifyingKey::id))
			.collect();
		known.extend(log.listed_through_groups(&open.keys)?);
		let remaining = self.remaining_keys(space)?;
		let mut ended: BTreeSet<KeyId> = known.difference(&remaining).copied().collect();
		for replica in self.replicas()? {
			if replica.revoked
				&& let Some(key) = &replica.signing
			{
				ended.insert(key.id());
			}
		}
		Ok(ended)
	}

	/// The keys that a space lists, directly or through its groups, and neither revokes nor
	/// ends.
	fn remaining_keys(&self, space: SpaceId) -> Result<BTreeSet<KeyId>, NodeError> {
		let open = self.space(space)?;
		let log = open.stored.log();
		let roster = log.roster(&open.keys)?;
		let mut listed: BTreeSet<KeyId> = roster
			.replicas()
			.flat_map(|record| roster.keys_of(record).iter().map(VerifyingKey::id))
			.collect();
		listed.extend(log.listed_through_groups(&open.keys)?);
		let mut remaining = BTreeSet::new();
		for key in listed {
			if log.is_listed(key, &open.keys)?
				&& !log.is_revoked(key, &open.keys)?
				&& !log.is_removed(key, &open.keys)?
			{
				remaining.insert(key);
			}
		}
		Ok(remaining)
	}

	/// The first change of a space or group that this replica holds, which names its log in
	/// a mailbox; `None` while it holds nothing of it, as a space that it learned of and has
	/// not synced yet.
	///
	/// # Errors
	///
	/// Returns an error if the space cannot be read.
	pub(crate) fn first_change(&self, space: SpaceId) -> Result<Option<ChangeId>, NodeError> {
		Ok(self.space(space)?.stored.log().root()?)
	}

	/// The purges that count in a space: each that keeps something purged, as
	/// [`nibkeep_log::Log::purged_by`] says.
	pub(crate) fn counting_purges(&self, space: SpaceId) -> Result<BTreeSet<ChangeId>, NodeError> {
		let purged = self.space(space)?.stored.log().purged_by()?;
		Ok(purged
			.changes
			.values()
			.chain(purged.statements.values())
			.chain(purged.blobs.values())
			.copied()
			.collect())
	}

	/// Whether this replica holds a change of a space, accepted, waiting or rejected, and
	/// whether it counts: one that it rejected does not.
	pub(crate) fn held_change(
		&self,
		space: SpaceId,
		change: ChangeId,
	) -> Result<Option<bool>, NodeError> {
		let log = self.space(space)?.stored.log();
		if log.rejected().contains_key(&change) {
			return Ok(Some(false));
		}
		if !log.contains(change)? {
			return Ok(None);
		}
		Ok(Some(!log.is_set_aside(change)?))
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	const RELAY: [u8; 32] = [7; 32];

	fn record() -> MailboxRecord {
		MailboxRecord {
			relay: RELAY,
			at: "relay.example.org:53340".parse().expect("an address"),
			mailbox: MailboxId::from_bytes([1; 16]),
			owner: EntityId::from_bytes([2; 16]),
			kept: DEFAULT_KEPT,
		}
	}

	#[test]
	fn a_record_reads_back_as_written() {
		let text = record().to_string();
		let entries: Vec<&str> = text.split(' ').collect();
		assert_eq!(entries.len(), 5);
		assert_eq!(entries[0], z_base_32(&RELAY));
		assert_eq!(entries[1], "relay.example.org:53340");
		assert_eq!(entries[4], "1048576");
		assert_eq!(text.parse::<MailboxRecord>(), Ok(record()));
		let ipv6 = MailboxRecord {
			at: "[2001:db8::7]:53340".parse().expect("an address"),
			kept: 0,
			..record()
		};
		assert_eq!(ipv6.to_string().parse::<MailboxRecord>(), Ok(ipv6));
	}

	#[test]
	fn a_record_of_another_form_is_skipped() {
		let good = record().to_string();
		let entries: Vec<&str> = good.split(' ').collect();
		let with = |n: usize, entry: &str| {
			let mut changed = entries.clone();
			changed[n] = entry;
			changed.join(" ")
		};
		let upper = entries[0].to_uppercase();
		for wrong in [
			String::new(),
			entries[..4].join(" "),
			format!("{good} more"),
			format!("{good} "),
			good.replace(' ', "  "),
			with(0, &upper),
			with(0, "relay"),
			with(1, "relay.example.org"),
			with(1, "https://relay.example.org"),
			// Uppercase, which reads as an ID but is not its text form.
			with(2, "0A0A0A0A-0A0A-0A0A-0A0A-0A0A0A0A0A0A"),
			with(2, "mailbox"),
			with(3, "owner"),
			with(4, "01048576"),
			with(4, "+1"),
			with(4, "-1"),
			with(4, "1.5"),
			with(4, ""),
			with(4, "18446744073709551616"),
		] {
			assert_eq!(wrong.parse::<MailboxRecord>(), Err(NotARecord), "{wrong:?}");
		}
	}
}
