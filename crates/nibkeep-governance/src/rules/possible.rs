//! Which governing changes of a space with members could ever count, whatever the others are
//! decided to be ([log: spaces with members]).
//!
//! Whether a change counts depends on others that lower its author's role or list its author,
//! which may wait for it in turn. So that nobody makes others wait by changes that could never
//! count, such as a viewer who gives roles, those are set aside before any other is decided:
//! the ones whose author has no role that would allow them, even if every change that they build
//! on and that could itself count does.
//!
//! [log: spaces with members]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/log.md#8-which-changes-count

use std::collections::{BTreeMap, BTreeSet};

use nibkeep_base::{EntityId, SpaceId};
use nibkeep_crypto::KeyId;

use super::claims::{WAIT_MILLIS, after};
use super::roles::{Role, Touch, is_new};
use super::{Fact, KeyBytes};

/// The members of groups that a group's changes, counting or not, list each key on, with the
/// key's own signature: by the key, each group and its member there.
pub(super) type InGroups = BTreeMap<KeyBytes, BTreeSet<(SpaceId, EntityId)>>;

/// Those of `facts`, by index, that could never count in `space`, where each builds on those
/// that `ancestors` names and `in_groups` says whose keys the groups list: those by the keys
/// `ai_agents`, and those that no role allows that their authors could have.
pub(super) fn never_counting(
	(space, facts): (SpaceId, &[Fact]),
	ancestors: &[BTreeSet<usize>],
	ai_agents: &BTreeSet<KeyBytes>,
	in_groups: Option<&InGroups>,
) -> BTreeSet<usize> {
	let mut possible = Possible {
		space,
		facts,
		ancestors,
		in_groups: in_groups.filter(|listed| !listed.is_empty()),
		on_members: BTreeMap::new(),
		listed: BTreeMap::new(),
		on_records: BTreeMap::new(),
		given: BTreeMap::new(),
		claimed: BTreeMap::new(),
		made_for: BTreeMap::new(),
		codes: BTreeMap::new(),
	};
	for (key, members) in possible.in_groups.into_iter().flatten() {
		for member in members {
			possible.on_members.entry(*member).or_default().push(*key);
		}
	}
	let mut never = BTreeSet::new();
	for (at, fact) in facts.iter().enumerate() {
		if fact.root || (!ai_agents.contains(&fact.author) && possible.could_count(at)) {
			possible.take(at);
		} else {
			never.insert(at);
		}
	}
	never
}

/// Who an author could be: their records in the space, the keys on them, and their members in
/// groups.
#[derive(Default)]
struct Author {
	records: BTreeSet<EntityId>,
	keys: BTreeSet<KeyBytes>,
	members: BTreeSet<(SpaceId, EntityId)>,
}

/// What the facts that could count say, as far as they were gone through in their order, each
/// with the fact that says it.
struct Possible<'a> {
	space: SpaceId,
	facts: &'a [Fact],
	ancestors: &'a [BTreeSet<usize>],
	in_groups: Option<&'a InGroups>,
	/// The keys on each member of a group.
	on_members: BTreeMap<(SpaceId, EntityId), Vec<KeyBytes>>,
	/// The records that list each key.
	listed: BTreeMap<KeyBytes, Vec<(usize, EntityId)>>,
	/// The keys that each record lists.
	on_records: BTreeMap<EntityId, Vec<(usize, KeyBytes)>>,
	/// The roles given to each record.
	given: BTreeMap<EntityId, Vec<(usize, Role)>>,
	/// The claims to the admin role on each record.
	claimed: BTreeMap<EntityId, Vec<usize>>,
	/// The records made for members through groups, with the key of theirs that each names.
	made_for: BTreeMap<EntityId, Vec<(usize, KeyBytes)>>,
	/// The records of recovery codes that are named.
	codes: BTreeMap<EntityId, Vec<usize>>,
}

impl Possible<'_> {
	/// Takes in what fact `at`, which could count, says.
	fn take(&mut self, at: usize) {
		let fact = &self.facts[at];
		for ((_, key), owner) in fact.lists.iter().zip(&fact.owners) {
			if let Some(owner) = owner {
				self.listed.entry(*key).or_default().push((at, *owner));
				self.on_records.entry(*owner).or_default().push((at, *key));
			}
		}
		for (record, role) in &fact.roles {
			self.given.entry(*record).or_default().push((at, *role));
		}
		for (record, _) in &fact.claims {
			self.claimed.entry(*record).or_default().push(at);
		}
		for (record, key) in &fact.made_for {
			self.made_for.entry(*record).or_default().push((at, *key));
		}
		for code in &fact.codes {
			self.codes.entry(*code).or_default().push(at);
		}
	}

	/// Whether fact `at` builds on one of `earlier`.
	fn knows(&self, at: usize, earlier: Option<&Vec<usize>>) -> bool {
		(earlier.into_iter().flatten()).any(|earlier| self.ancestors[at].contains(earlier))
	}

	/// What the facts that fact `at` builds on say of `of`, in `said`.
	fn known<'s, K: Ord, T: Copy>(
		&'s self,
		at: usize,
		said: &'s BTreeMap<K, Vec<(usize, T)>>,
		of: &K,
	) -> impl Iterator<Item = T> + 's {
		(said.get(of).into_iter().flatten())
			.filter(move |(earlier, _)| self.ancestors[at].contains(earlier))
			.map(|(_, said)| *said)
	}

	/// Who fact `at`'s author could be: by every listing that it builds on, by a recovery code
	/// that one of those facts names, and by what the groups list, joined where one key is on
	/// two records.
	fn author(&self, at: usize) -> Author {
		let fact = &self.facts[at];
		let mut author = Author::default();
		if let Some(by_code) = fact.by_code
			&& self.knows(at, self.codes.get(&by_code.code))
		{
			author.records.insert(by_code.owner);
		}
		let mut keys = vec![fact.author];
		while let Some(key) = keys.pop() {
			if !author.keys.insert(key) {
				continue;
			}
			let records: Vec<EntityId> = self.known(at, &self.listed, &key).collect();
			author.records.extend(&records);
			// Without groups, a key's own listings alone say whose it is.
			let Some(in_groups) = self.in_groups else {
				continue;
			};
			for record in &records {
				keys.extend(self.known(at, &self.on_records, record));
			}
			for member in in_groups.get(&key).into_iter().flatten() {
				if author.members.insert(*member) {
					keys.extend(self.on_members.get(member).into_iter().flatten());
				}
			}
		}
		author
	}

	/// Whether an author could have at least `role` at fact `at`: by a role that a fact it
	/// builds on gives one of their records, through a group, which is never an admin's, or by
	/// a claim made long enough before.
	fn could_have(&self, author: &Author, role: Role, at: usize) -> bool {
		let now = self.facts[at].order.0;
		(role <= Role::Editor && !author.members.is_empty())
			|| author.records.iter().any(|record| {
				let claims = self.claimed.get(record).into_iter().flatten();
				self.known(at, &self.given, record)
					.any(|given| given >= role)
					|| claims
						.filter(|claim| self.ancestors[at].contains(claim))
						.any(|&claim| after(self.facts[claim].order.0, WAIT_MILLIS) <= now)
			})
	}

	/// Whether fact `at` could count: whether its author could be somebody, and have the role
	/// that it needs whoever they are. What it needs only of some, as a statement on a record
	/// that could be their own, is left to be decided.
	fn could_count(&self, at: usize) -> bool {
		let fact = &self.facts[at];
		let author = self.author(at);
		if author.records.is_empty() && author.members.is_empty() {
			return false;
		}
		// Every member may leave and list their own replicas; only an admin gives any other
		// role, or invites.
		let mut need = Role::Viewer;
		// Nobody lists or revokes the replicas of others, but for an invitation, which makes the
		// member, and on the record that an admin made for one of the author's keys.
		let ancestors = &self.ancestors[at];
		let lists_own = fact.owners.iter().all(|owner| {
			owner.is_some_and(|owner| {
				if author.records.contains(&owner) {
					true
				} else if fact.users.contains(&owner) && is_new(owner, self.facts, ancestors) {
					need = Role::Admin;
					true
				} else {
					(self.known(at, &self.made_for, &owner)).any(|key| author.keys.contains(&key))
				}
			})
		});
		let revokes_own = fact.revokes.iter().all(|key| {
			author.keys.contains(key)
				|| (self.known(at, &self.listed, key))
					.any(|record| author.records.contains(&record))
		});
		if !lists_own || !revokes_own {
			return false;
		}
		if (fact.roles.iter())
			.any(|(given, role)| *role != Role::None || !author.records.contains(given))
		{
			need = Role::Admin;
		}
		for touch in &fact.touches {
			match touch {
				Touch::Admin | Touch::Retraction(None) => need = Role::Admin,
				Touch::Claim(record) if author.records.contains(record) => {
					need = need.max(Role::Editor);
				}
				Touch::Claim(_) => return false,
				Touch::Code(record, key) if !self.is_own_code(&author, *record, key) => {
					return false;
				}
				Touch::Code(..)
				| Touch::Gift
				| Touch::Record(_)
				| Touch::Retraction(Some(_))
				| Touch::Choice(_) => {}
			}
		}
		need == Role::Viewer || self.could_have(&author, need, at)
	}

	/// Whether `record` is one that an author states a recovery code of theirs on, with the
	/// recovery key `key`.
	fn is_own_code(&self, author: &Author, record: EntityId, key: &KeyId) -> bool {
		(author.records.iter())
			.chain(author.members.iter().map(|(_, member)| member))
			.any(|member| crate::recovery_record(self.space, *member, key) == record)
	}
}
