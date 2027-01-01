//! Roles in a space with members ([technical design: sharing]): which governing changes count by
//! what their authors' roles allow, never leaving the space without a direct admin; and, for
//! ordinary changes, the author's member and role at a change.
//!
//! A member's role at a change is what the counting governing changes it builds on give the
//! member, the lowest of those that no other of them builds on, lowered by each counting one
//! that gives the member a lower role and that it neither builds on nor is built on by:
//! nobody acts on a role they did not know they had, and what someone did without knowing
//! that they had lost one is set aside.
//!
//! [technical design: sharing]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#13-sharing

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::rc::Rc;
use std::sync::Arc;

use nibkeep_base::{EntityId, SpaceId};
use nibkeep_crypto::{KeyId, VerifyingKey};
use nibkeep_model::{Operation, Statement, fields};
use nibkeep_time::Timestamp;

use super::claims::{ClaimEffect, Deciding, Records, WAIT_MILLIS, after, given_at};
use super::groups::{
	Ends, GroupMember, Knowledge, Lowering, Person, Reach, Routes, key_records, person_of,
};
use super::{Codes, Fact, KeyBytes, Label};
use crate::{RecoveryEntry, RecoveryStatement};
use nibkeep_base::ChangeId;

/// A member's role in a space with members, lowest first: `none` for a member who left or
/// was removed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Role {
	/// No longer a member.
	None,
	/// Sees everything, and changes only their own records.
	Viewer,
	/// Also changes everything but other members' records, and purges what they signed.
	Editor,
	/// Everything.
	Admin,
}

impl Role {
	/// The role that a statement of [`fields::ROLE`] names, if it names one.
	#[must_use]
	pub fn from_text(text: &str) -> Option<Self> {
		match text {
			"none" => Some(Self::None),
			"viewer" => Some(Self::Viewer),
			"editor" => Some(Self::Editor),
			"admin" => Some(Self::Admin),
			_ => None,
		}
	}

	/// The role as a statement of [`fields::ROLE`] names it.
	#[must_use]
	pub const fn as_text(self) -> &'static str {
		match self {
			Self::None => "none",
			Self::Viewer => "viewer",
			Self::Editor => "editor",
			Self::Admin => "admin",
		}
	}
}

impl std::fmt::Display for Role {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(self.as_text())
	}
}

/// What a statement or a retraction of a governing change touches, which its author's role
/// must allow, besides listings, revocations and roles, which have rules of their own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Touch {
	/// A field of a replica's record that its member states: its key, encryption key, owner,
	/// listing and mark, and its secrets encryption key and source.
	Record(EntityId),
	/// What every member states: a key given to a replica, a space key or a secrets key; an
	/// anchor of a group's changes, and a group's first key; and, in a group, a request that
	/// it join a space.
	Gift,
	/// What only an admin states: acceptances, fields secret for good, members' user IDs, a
	/// user's spaces, and that a replica takes the secrets from itself, which sets them up.
	Admin,
	/// A retraction of statements of an entity, or of any, of the earlier form.
	Retraction(Option<EntityId>),
	/// A claim to the admin role, on a member's record, which only that member makes, as an
	/// editor.
	Claim(EntityId),
	/// A recovery code, or its revocation, on this record, naming this recovery key: only the
	/// replicas of the member whose record for the code it is state either.
	Code(EntityId, KeyId),
	/// A device's choice of the space, on its record there: only the replicas of its member
	/// carry it, an admin of another member's not even.
	Choice(EntityId),
}

impl Touch {
	/// What an operation of a governing change touches: what its statement does, as
	/// [`Touch::of`] says, with what it replaces, which is changed as a retraction would
	/// change it; or what it retracts; or, for an operation of an unknown kind, whatever a
	/// later version may do with it, which is for an admin alone.
	pub(super) fn of_operation(operation: &Operation) -> Vec<Self> {
		match operation {
			Operation::Assert {
				statement,
				supersedes,
				any_entity,
			} => {
				let mut touches: Vec<Self> = Self::of(statement).into_iter().collect();
				if !supersedes.is_empty() {
					touches.push(Self::Retraction((!any_entity).then_some(statement.entity)));
				}
				touches
			}
			Operation::Retract { entity, .. } => vec![Self::Retraction(*entity)],
			// A governing change holds none, as no statement that governs is secret.
			Operation::RetractSecret { .. } | Operation::Unknown(_) => vec![Self::Admin],
		}
	}

	/// What a statement of a governing change touches, if not a role or a revocation.
	pub(super) fn of(statement: &Statement) -> Option<Self> {
		let field = &statement.field;
		let records = [
			fields::SIGNING_KEY,
			fields::ENCRYPTION_KEY,
			fields::OWNER,
			fields::LISTING,
			fields::AI_AGENT,
			fields::SECRETS_ENCRYPTION_KEY,
			fields::SECRETS_FROM,
			fields::RECOVERY_LISTING,
		];
		if *field == fields::ROLE || *field == fields::REVOKED {
			None
		} else if *field == fields::CLAIM {
			Some(Self::Claim(statement.entity))
		} else if *field == fields::RECOVERY_KEY
			|| *field == fields::RECOVERY_REVOKED
			|| *field == fields::RECOVERY_ENTRY
		{
			// A member's own replicas state their member's codes, revoke them, and state the
			// entries that they signed, on the records derived for that member; a text that
			// names no key is for a later version.
			let text = statement.value.as_text();
			let key = if *field == fields::RECOVERY_KEY {
				text.and_then(RecoveryStatement::from_text)
					.map(|stated| stated.key.id())
			} else if *field == fields::RECOVERY_ENTRY {
				text.and_then(RecoveryEntry::from_text)
					.map(|entry| entry.key.id())
			} else {
				text.and_then(VerifyingKey::from_text).map(|key| key.id())
			};
			Some(key.map_or(Self::Admin, |key| Self::Code(statement.entity, key)))
		} else if *field == fields::SPACE_CHOICE {
			Some(Self::Choice(statement.entity))
		} else if *field == fields::SEEN {
			// Every member shows, on their own records, that they saw a claim or a rejection.
			Some(Self::Record(statement.entity))
		} else if *field == fields::KEPT_OUT {
			// Every member keeps their own keys out, leaving the space and staying in the
			// group; only an admin keeps others out, or lets anyone back.
			Some(if statement.value == nibkeep_model::Value::Boolean(true) {
				Self::Record(statement.entity)
			} else {
				Self::Admin
			})
		} else if *field == fields::SECRETS_FROM
			&& statement.value.as_reference() == Some(statement.entity)
		{
			// Taking the secrets from itself sets them up, which only an admin does.
			Some(Self::Admin)
		} else if records.contains(field) {
			Some(Self::Record(statement.entity))
		} else if *field == fields::SPACE_KEY
			|| *field == fields::SECRETS_KEY
			|| *field == fields::ANCHOR
			|| *field == fields::GROUP_KEY
			|| *field == fields::JOIN_REQUEST
		{
			// Every member gives keys, and anchors the groups' changes it knows.
			Some(Self::Gift)
		} else {
			Some(Self::Admin)
		}
	}
}

/// The person whose key signed a governing change, as far as decided. What is undecided of
/// them keeps a question open only where the least and the most that they could be give it
/// different answers ([`Who::has`]).
#[derive(Clone, Debug)]
struct Who {
	/// What is surely theirs; `None` if they may be nobody.
	least: Option<Person>,
	/// All that could be theirs; `None` if they are nobody.
	most: Option<Person>,
	/// Every record that could be their member.
	members: BTreeSet<EntityId>,
}

impl Who {
	/// Their member, once decided.
	fn member(&self) -> Option<EntityId> {
		let one = self.members.first().filter(|_| self.members.len() == 1);
		one.copied().filter(|_| self.least.is_some())
	}

	/// Whether nothing of them is undecided.
	fn is_decided(&self) -> bool {
		self.least == self.most && (self.most.is_none() || self.member().is_some())
	}

	/// Whether they have what a person with more has too: surely if what is surely theirs has
	/// it, and surely not if not even all that could be theirs has.
	fn has(&self, asks: impl Fn(&Person) -> Option<bool>) -> Option<bool> {
		let of = |person: &Option<Person>| person.as_ref().map_or(Some(false), &asks);
		within(of(&self.least), || of(&self.most))
	}

	/// Whether a record is one of theirs in the space itself.
	fn is_on(&self, record: EntityId) -> Option<bool> {
		self.has(|person| Some(person.direct.contains(&record)))
	}
}

/// Whether what lowers a governing change's author's role, without its knowing, leaves it
/// as it was, as far as decided.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Kept {
	/// Not decided yet: for each path that surely allowed it and is not lowered, the undecided
	/// facts of which each could lower it. A path that itself hangs on what is undecided is not
	/// among them, as nothing can be taken to count by it.
	Undecided(Vec<Vec<usize>>),
	/// Not decided yet: every path that surely allowed it is lowered, but for some of which
	/// that, or whether they allowed it, hangs on what is undecided.
	Unsure,
	/// Some path still allows it.
	Yes,
	/// Every path that allowed it is lowered.
	No,
}

impl Kept {
	/// For each path that surely allowed the change and is left, the undecided facts that could
	/// lower it.
	pub(super) fn lowering(self) -> Vec<Vec<usize>> {
		match self {
			Self::Undecided(paths) => paths,
			Self::Unsure | Self::Yes | Self::No => Vec::new(),
		}
	}
}

/// What a governing change needs of its author's role, as far as decided.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Need {
	least: Role,
	/// `None` where it may be that no role allows it, such as listing another member's replica.
	most: Option<Role>,
}

impl Need {
	/// Takes in that it needs this role too.
	fn role(&mut self, role: Role) {
		self.least = self.least.max(role);
		self.most = self.most.map(|most| most.max(role));
	}

	/// Takes in that it needs an admin unless it is about what is the author's `own`.
	fn admin_unless(&mut self, own: Option<bool>) {
		match own {
			Some(true) => {}
			Some(false) => self.role(Role::Admin),
			None => self.most = self.most.map(|_| Role::Admin),
		}
	}

	/// Takes in that no role allows it unless `holds`; `None` where it surely does not.
	fn only_if(&mut self, holds: Option<bool>) -> Option<()> {
		if holds != Some(true) {
			self.most = None;
		}
		(holds != Some(false)).then_some(())
	}
}

/// Whether a governing change's author's role allows it, as far as decided.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Verdict {
	/// Not decided yet.
	Undecided,
	/// No role of the author's allows it.
	Refused,
	/// The author's role allows it, which needs at least the first of these, and at most the
	/// second.
	Allowed { need: (Role, Role) },
}

/// A path by which a governing change's author may have a role: one of their records in the
/// space itself, or the record of a group in it.
struct Path {
	record: EntityId,
	by_group: bool,
	/// Whether it gives the role that the change needs, `None` while that is undecided.
	gives: Option<bool>,
}

/// What deciding the governing changes of a space with members needs besides their
/// listings and revocations: which facts each builds on, and who became an admin when.
pub(super) struct Members<'a> {
	facts: &'a [Fact],
	/// For each fact, the facts it builds on, by index: all come before it.
	ancestors: &'a [BTreeSet<usize>],
	/// When each member became an admin.
	admin_since: BTreeMap<EntityId, AdminSince>,
	/// The member whose key each fact's author is, whether what lists it counts or not.
	authors: Vec<Option<EntityId>>,
	/// What the groups that the space follows give in it, if it follows any.
	reach: Option<&'a Reach>,
	/// The space.
	space: SpaceId,
	/// For every key that a fact revokes, the facts that revoke it.
	revoking: BTreeMap<KeyBytes, Vec<usize>>,
	/// For every key that a fact lists, the facts that list it, so that telling whose a key is
	/// goes through no others, however many there are.
	listing: BTreeMap<KeyBytes, BTreeSet<usize>>,
	/// For every member that a fact gives a role, the facts that do, likewise.
	giving: BTreeMap<EntityId, BTreeSet<usize>>,
	/// Each fact's index, by its ID.
	index: BTreeMap<ChangeId, usize>,
	/// What each fact knows of the groups, and the keys that the groups in the space list
	/// there, found once for each fact, as they depend on the anchors taken to count alone.
	groups: RefCell<BTreeMap<usize, Rc<ThroughGroups>>>,
	/// Each fact's author's person, once decided, while the labels being decided are the
	/// same ([`Members::forget_decided`]): whatever the undecided facts come to changes it no
	/// more.
	people: RefCell<BTreeMap<usize, Rc<Who>>>,
	/// Each fact's verdict, once decided, likewise.
	verdicts: RefCell<BTreeMap<usize, Verdict>>,
	/// What each claim comes to, once decided, likewise.
	claimed: RefCell<BTreeMap<usize, Rc<Claimed>>>,
	/// The facts taken to count though the recovery code by which each lists its author could
	/// still be revoked ([`Members::settle`]).
	settled: RefCell<BTreeSet<usize>>,
	/// The facts that claim the admin role for each record.
	claims: BTreeMap<EntityId, Vec<usize>>,
	/// The keys whose choices of the space any fact states, so that deciding a fact by its
	/// author's choices costs nothing where nobody chose.
	chosen: BTreeSet<KeyBytes>,
	/// For each fact that lists its author by a recovery code, the facts that name the code
	/// and those that revoke it.
	codes: &'a Codes,
}

/// What a claim to the admin role comes to, whoever asks.
struct Claimed {
	/// The facts that saw it, in their order.
	seers: Vec<usize>,
	/// Whether it is withdrawn, or rejected in time.
	void: bool,
}

/// Whether the recovery code by which a fact lists its author lists them, as far as decided.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CodeHolds {
	/// Not decided yet whether a counting fact names it.
	Undecided,
	/// A counting fact that it builds on names it, and a revocation of it is undecided.
	Unless,
	/// A counting fact that it builds on names it, and every counting revocation of it builds
	/// on it.
	Yes,
	/// No counting fact that it builds on names it, or a counting one revokes it.
	No,
}

/// What a fact knows of the groups, and the routes by which the groups in the space give keys
/// roles there.
struct ThroughGroups {
	knowledge: Knowledge,
	routes: Routes,
}

/// How a member comes among others: whether they never became an admin, and when they did.
pub(super) type Seniority = (bool, Option<AdminSince>);

/// When a member became an admin: whether by their own claim alone, or by the word of one who
/// was, and since when. Whoever an admin promoted comes before everyone who only claimed the
/// role, however the claim is dated.
type AdminSince = (bool, (Timestamp, ChangeId));

/// When each member became an admin, for which of two who lower each other stays: the earliest
/// of `facts`, but those in `never`, which could never count, that made them one, whose author
/// was an admin before it, back to the space's first change, whether those changes count or
/// not. A key's member is the one that its first listing names; a later one that names another,
/// as when a member comes back, changes that only if its author had become an admin before it.
/// With them, the member whose key the author of each fact is so.
fn admins_since(
	facts: &[Fact],
	never: &BTreeSet<usize>,
) -> (BTreeMap<EntityId, AdminSince>, Vec<Option<EntityId>>) {
	let mut admin_since: BTreeMap<EntityId, AdminSince> = BTreeMap::new();
	let mut authors = vec![None; facts.len()];
	let mut owner: BTreeMap<KeyBytes, EntityId> = BTreeMap::new();
	for (at, fact) in facts.iter().enumerate() {
		if never.contains(&at) {
			continue;
		}
		if let Some(by_code) = fact.by_code {
			owner.entry(fact.author).or_insert(by_code.owner);
		}
		let author = if fact.root {
			fact.owner_of(&fact.author)
		} else {
			owner.get(&fact.author).copied()
		};
		authors[at] = author;
		// A claimant becomes an admin no earlier than 60 days after the claim, when it may be
		// settled: earlier than those they make.
		for (record, _) in &fact.claims {
			if author == Some(*record) {
				let since = (true, (after(fact.order.0, 2 * WAIT_MILLIS), fact.id));
				let earliest = admin_since.entry(*record).or_insert(since);
				*earliest = since.min(*earliest);
			}
		}
		let authors_since = author.and_then(|author| admin_since.get(&author).copied());
		let by_claim = match authors_since {
			_ if fact.root => Some(false),
			Some((by_claim, since)) if since < fact.order => Some(by_claim),
			_ => None,
		};
		if let Some(by_claim) = by_claim {
			for (member, _) in fact.roles.iter().filter(|(_, role)| *role == Role::Admin) {
				let since = (by_claim, fact.order);
				let earliest = admin_since.entry(*member).or_insert(since);
				*earliest = since.min(*earliest);
			}
		}
		for ((_, key), listed) in fact.lists.iter().zip(&fact.owners) {
			if let Some(listed) = *listed {
				let member = owner.entry(*key).or_insert(listed);
				if by_claim.is_some() {
					*member = listed;
				}
			}
		}
		for (record, key) in &fact.made_for {
			owner.entry(*key).or_insert(*record);
		}
	}
	(admin_since, authors)
}

/// Whether none of `facts` that a fact builds on, its `ancestors`, counting or not, makes
/// `member` a member's record, by its user ID or a role.
pub(super) fn is_new(member: EntityId, facts: &[Fact], ancestors: &BTreeSet<usize>) -> bool {
	!ancestors.iter().any(|&earlier| {
		let fact = &facts[earlier];
		fact.users.contains(&member)
			|| fact.role_of(member).is_some()
			|| fact.makes_group_record(member)
	})
}

impl<'a> Members<'a> {
	/// For `facts` in their order, each of which builds on those `ancestors` names, of which
	/// those in `never` could never count, and whose recovery codes `codes` says.
	pub(super) fn new(
		(facts, ancestors): (&'a [Fact], &'a [BTreeSet<usize>]),
		never: &BTreeSet<usize>,
		(space, reach): (SpaceId, Option<&'a Reach>),
		codes: &'a Codes,
	) -> Self {
		let mut revoking: BTreeMap<KeyBytes, Vec<usize>> = BTreeMap::new();
		let mut listing: BTreeMap<KeyBytes, BTreeSet<usize>> = BTreeMap::new();
		let mut giving: BTreeMap<EntityId, BTreeSet<usize>> = BTreeMap::new();
		for (at, fact) in facts.iter().enumerate() {
			for key in &fact.revokes {
				revoking.entry(*key).or_default().push(at);
			}
			for (_, key) in &fact.lists {
				listing.entry(*key).or_default().insert(at);
			}
			for (member, _) in &fact.roles {
				giving.entry(*member).or_default().insert(at);
			}
		}
		let (admin_since, authors) = admins_since(facts, never);
		Self {
			facts,
			ancestors,
			admin_since,
			authors,
			reach,
			space,
			revoking,
			listing,
			giving,
			index: facts
				.iter()
				.enumerate()
				.map(|(at, fact)| (fact.id, at))
				.collect(),
			groups: RefCell::default(),
			people: RefCell::default(),
			verdicts: RefCell::default(),
			claimed: RefCell::default(),
			settled: RefCell::default(),
			codes,
			chosen: facts
				.iter()
				.flat_map(|fact| fact.choices().iter().map(|(key, ..)| *key))
				.collect(),
			claims: {
				let mut claims: BTreeMap<EntityId, Vec<usize>> = BTreeMap::new();
				for (at, fact) in facts.iter().enumerate() {
					for (record, _) in &fact.claims {
						claims.entry(*record).or_default().push(at);
					}
				}
				claims
			},
		}
	}

	/// When a member became an admin, for comparing two admins: a member with no such time,
	/// as one made one by a change whose author's member is unknown, comes after every other.
	fn seniority(&self, member: EntityId) -> Seniority {
		let since = self.admin_since.get(&member).copied();
		(since.is_none(), since)
	}

	/// The seniority of fact `at`'s author's member. While whose key it is is undecided, it is
	/// that of the member whom the latest counting listing that it builds on names, or, with
	/// none, of the one whom its listings name for when someone became an admin. So a listing
	/// that may not count yet puts nobody before others, nor after them.
	pub(super) fn seniority_of_author(&self, at: usize, labels: &[Label]) -> Seniority {
		let who = self.who(at, labels);
		let listed_for = || {
			let key = &self.facts[at].author;
			let mut listings = self.listings_before(at, key).rev();
			let counting = listings.find(|&listing| labels[listing] == Label::Counts);
			(counting.and_then(|listing| self.facts[listing].owner_of(key)))
				.or(self.authors[at])
				.filter(|_| who.most.is_some())
		};
		who.member()
			.or_else(listed_for)
			.map_or((true, None), |member| self.seniority(member))
	}

	/// Forgets the people, verdicts and claims found for facts, as the labels they were decided
	/// by are to be decided anew.
	pub(super) fn forget_decided(&self) {
		self.people.borrow_mut().clear();
		self.verdicts.borrow_mut().clear();
		self.claimed.borrow_mut().clear();
		self.settled.borrow_mut().clear();
	}

	/// What fact `at` knows of the groups, and the keys that the groups in the space list
	/// there: found once.
	fn through_groups(&self, at: usize) -> Option<Rc<ThroughGroups>> {
		let reach = self.reach?;
		if let Some(found) = self.groups.borrow().get(&at) {
			return Some(Rc::clone(found));
		}
		let known: Vec<ChangeId> = self.ancestors[at]
			.iter()
			.map(|&earlier| self.facts[earlier].id)
			.collect();
		let own = self.facts[at].id;
		let knowledge = reach.knowledge(&known, reach.is_anchor(&own).then_some(own));
		let made = |change: &ChangeId| self.builds_on_or_is(at, change);
		let groups = reach.groups_in(&knowledge, made);
		let routes = reach.routes(&knowledge, &groups);
		let found = Rc::new(ThroughGroups { knowledge, routes });
		self.groups.borrow_mut().insert(at, Rc::clone(&found));
		Some(found)
	}

	/// Whether a key joins records at fact `at`, as one revoked by no counting fact that `at`
	/// builds on, and by no group by what it knows, does; `None` while one of those facts is
	/// undecided.
	fn joins(
		&self,
		key: &KeyBytes,
		at: usize,
		labels: &[Label],
		knowledge: &Knowledge,
	) -> Option<bool> {
		if self
			.reach
			.is_some_and(|reach| reach.revoked(key, knowledge))
		{
			return Some(false);
		}
		let (mut joins, mut undecided) = (true, false);
		for &revocation in self.revoking.get(key).into_iter().flatten() {
			if !self.ancestors[at].contains(&revocation) {
				continue;
			}
			match labels[revocation] {
				Label::Counts => joins = false,
				Label::Undecided => undecided = true,
				Label::SetAside => {}
			}
		}
		(!(joins && undecided)).then_some(joins)
	}

	/// Whose change fact `at` is: the person whose key its author's is there, by the space's own
	/// counting listings among the facts it builds on, and, in a space that follows groups, by
	/// the groups' listings that it knows through its anchors and its own, joined where a key
	/// that is not revoked is listed on two records. A key that a group revokes, by what it
	/// knows, is nobody's. Whoever a recovery code lists it for is said as soon as only undecided
	/// revocations of the code could keep it from listing them.
	fn who(&self, at: usize, labels: &[Label]) -> Rc<Who> {
		if let Some(found) = self.people.borrow().get(&at) {
			return Rc::clone(found);
		}
		let who = Rc::new(self.find_who(at, labels));
		if who.is_decided() && !self.waits_for_code(at, labels) {
			self.people.borrow_mut().insert(at, Rc::clone(&who));
		}
		who
	}

	/// Whether whose change fact `at` is hangs on undecided revocations of the recovery code
	/// by which it lists its author, as no counting fact that it builds on lists them.
	pub(super) fn waits_for_code(&self, at: usize, labels: &[Label]) -> bool {
		self.facts[at].by_code.is_some()
			&& !(self.listings_before(at, &self.facts[at].author))
				.any(|listing| labels[listing] == Label::Counts)
			&& self.code_holds(at, labels) == CodeHolds::Unless
	}

	/// Whether the recovery code by which fact `at` lists its author lists them: as
	/// [`Codes::holds`] says, or as [`Members::settle`] took it to.
	fn code_holds(&self, at: usize, labels: &[Label]) -> CodeHolds {
		if self.settled.borrow().contains(&at) {
			CodeHolds::Yes
		} else {
			self.codes.holds(at, labels)
		}
	}

	/// Settles whose change fact `at` is, as it is taken to count: what is decided after of
	/// the recovery code by which it lists its author changes it no more.
	pub(super) fn settle(&self, at: usize, labels: &[Label]) {
		if self.waits_for_code(at, labels) {
			self.settled.borrow_mut().insert(at);
		}
	}

	/// Whose change fact `at` is, as [`Members::who`] says, without what it found before.
	/// Only the owners of the author's key and of those that a group lists matter, as a key
	/// that the space alone lists is on one record, and joins none.
	fn find_who(&self, at: usize, labels: &[Label]) -> Who {
		let key = &self.facts[at].author;
		let through = self.through_groups(at);
		let knowledge = through.as_ref().map(|through| &through.knowledge);
		if let (Some(reach), Some(knowledge)) = (self.reach, knowledge)
			&& reach.revoked(key, knowledge)
		{
			return Who {
				least: None,
				most: None,
				members: BTreeSet::new(),
			};
		}
		let none = BTreeMap::new();
		let in_groups = (through.as_ref()).map_or(&none, |through| &through.routes.listed);
		// The least is by the keys of which it is decided whose they are and that they join
		// records, and the most by all whose they could be and that could join records.
		let mut least = (BTreeMap::new(), BTreeSet::new());
		let mut most = (BTreeMap::new(), BTreeSet::new());
		for listed in std::iter::once(key).chain(in_groups.keys()) {
			let owners = self.owners(listed, at, labels);
			let members: BTreeSet<EntityId> = owners.iter().copied().flatten().collect();
			if owners.len() == 1 {
				least.0.insert(*listed, members.clone());
			}
			most.0.insert(*listed, members);
			let joins = knowledge.map_or(Some(false), |knowledge| {
				self.joins(listed, at, labels, knowledge)
			});
			if joins == Some(true) {
				least.1.insert(*listed);
			}
			if joins != Some(false) {
				most.1.insert(*listed);
			}
		}
		let person = |(direct, joining): &(BTreeMap<_, _>, BTreeSet<KeyBytes>)| {
			person_of(key, direct, in_groups, |of| joining.contains(of))
		};
		let (least, most) = (person(&least), person(&most));
		let owners = self.owners(key, at, labels);
		let members = if least == most && owners.len() == 1 {
			most.iter().map(|person| person.member).collect()
		} else {
			// Whoever owns the key is their member, or else it is the smallest of their records, in
			// the space or else in groups.
			let smallest = (least.as_ref()).and_then(|person| person.direct.first().copied());
			let records = (most.iter().filter(|_| owners.contains(&None))).flat_map(|person| {
				let in_groups = person.members.iter().map(|member| member.member);
				(person.direct.iter().copied())
					.filter(move |record| smallest.is_none_or(|smallest| *record <= smallest))
					.chain(in_groups.filter(move |_| smallest.is_none()))
			});
			owners.iter().copied().flatten().chain(records).collect()
		};
		Who {
			least,
			most,
			members,
		}
	}

	/// Whether a group in the space lists fact `at`'s author's key, by what it knows of the
	/// groups.
	pub(super) fn listed_through_groups(&self, at: usize) -> bool {
		self.through_groups(at)
			.is_some_and(|through| through.routes.listed.contains_key(&self.facts[at].author))
	}

	/// Whether fact `at` is the change `change` or builds on it.
	fn builds_on_or_is(&self, at: usize, change: &ChangeId) -> bool {
		self.facts[at].id == *change
			|| self.ancestors[at]
				.iter()
				.any(|&earlier| self.facts[earlier].id == *change)
	}

	/// Whether a record is fact `at`'s author's: their member's, one of their keys', or that of a
	/// replica, or of its device, that the counting facts it builds on, or `at` itself, list for
	/// one of their records in the space. `None` while only an undecided one does.
	fn is_theirs(&self, record: EntityId, who: &Who, at: usize, labels: &[Label]) -> Option<bool> {
		let is_member = if who.members.contains(&record) {
			who.member().map(|_| true)
		} else {
			Some(false)
		};
		let is_on = who.has(|person| {
			let of_keys = || key_records(self.space, &person.keys).any(|of_key| of_key == record);
			if person.direct.contains(&record) || of_keys() {
				return Some(true);
			}
			any_of(self.ancestors[at].iter().chain([&at]).map(|&listing| {
				let fact = &self.facts[listing];
				let lists = (fact.lists.iter().zip(&fact.devices).zip(&fact.owners)).any(
					|(((replica, _), device), owner)| {
						[replica, device].contains(&&record)
							&& owner.is_some_and(|owner| person.direct.contains(&owner))
					},
				);
				let is_there = if listing == at {
					Some(true)
				} else {
					counts(labels[listing])
				};
				both(Some(lists), is_there)
			}))
		});
		any_of([is_member, is_on])
	}

	/// The paths by which fact `at`'s author could have a role that it needs, by the facts it
	/// builds on: one of their records in the space, or a group in the space from which a route
	/// reaches one of their members. With `lowered`, those that group changes which it does not
	/// know lower give what these leave.
	fn paths(
		&self,
		at: usize,
		who: &Who,
		(least, most): (Role, Role),
		labels: &[Label],
		lowered: bool,
	) -> Vec<Path> {
		let Some(could_be) = &who.most else {
			return Vec::new();
		};
		let direct = could_be.direct.iter().map(|&record| {
			let gives = within(self.gives(record, (at, most), labels), || {
				self.gives(record, (at, least), labels)
			});
			Path {
				record,
				by_group: false,
				gives: both(who.is_on(record), gives),
			}
		});
		let mut paths: Vec<Path> = direct.collect();
		let Some(through) = self.through_groups(at) else {
			return paths;
		};
		let unkept = |person: &Person| {
			if lowered {
				self.unkept(at, person, &through)
			} else {
				Vec::new()
			}
		};
		// A group change that revokes the key lowers every path.
		let of_most = unkept(could_be);
		if of_most.iter().any(|lowering| lowering.at.is_none()) {
			return Vec::new();
		}
		// Whoever has no path through a group is not asked whether they are kept out of them.
		if could_be.members.is_empty() {
			return paths;
		}
		// A person kept out of the space has no path through a group.
		let let_in = self.kept_out(who, at, labels).map(|out| !out);
		let routes = &through.routes;
		let best = |person: &Person, lowerings: &[Lowering]| {
			routes.best(&person.members, &lowerings.iter().collect::<Vec<_>>())
		};
		let surely = (who.least.as_ref()).map_or_else(
			|| vec![None; routes.tops.len()],
			|least| best(least, &unkept(least)),
		);
		let could_be = best(could_be, &of_most);
		for ((top, surely), could_be) in routes.tops.iter().zip(surely).zip(could_be) {
			let gives = |best, need| self.gives_through(top.record, best, (at, need), labels);
			let gives = within(gives(surely, most), || gives(could_be, least));
			paths.push(Path {
				record: top.record,
				by_group: true,
				gives: both(let_in, gives),
			});
		}
		paths
	}

	/// The group changes that fact `at` does not know, and whose first anchors do not build on
	/// it, that lower what its author has through groups as this person.
	fn unkept(&self, at: usize, person: &Person, through: &ThroughGroups) -> Vec<Lowering> {
		let Some(reach) = self.reach else {
			return Vec::new();
		};
		let fact = &self.facts[at];
		let mut lowerings = reach.lowerings(
			(Some(&fact.id), &fact.author),
			&through.routes,
			&person.members,
			&through.knowledge,
		);
		lowerings.retain(|lowering| {
			!reach.keeps(lowering, |anchor| {
				(self.index.get(anchor)).is_some_and(|&anchor| self.ancestors[anchor].contains(&at))
			})
		});
		lowerings
	}

	/// Whether a direct record has the role `need` at fact `at`: by what the counting facts it
	/// builds on give it, or by a claim that gives it an admin's there, for what undoes alone
	/// while the new admin can only undo. `None` while that hangs on what is undecided.
	///
	/// Claims are asked only where `at` needs more than what the record was given, and one that
	/// surely gives it is enough: so no change waits for a claim that it does not need, as two
	/// that withdraw a claim each would for each other.
	fn gives(&self, record: EntityId, (at, need): (usize, Role), labels: &[Label]) -> Option<bool> {
		let (least, most) = self.role(record, at, labels);
		if need <= least {
			return Some(true);
		}
		// A claim gives nothing to a member lowered below an editor, or removed, since.
		let claims = (self.claims.get(&record).into_iter().flatten())
			.filter(|claim| most >= Role::Editor && self.ancestors[at].contains(claim))
			.map(|&claim| {
				let is_editor = (least >= Role::Editor).then_some(true);
				both(is_editor, self.gives_at(claim, at, labels))
			});
		any_of(claims.chain([if need <= most { None } else { Some(false) }]))
	}

	/// Whether a group's record gives those whom the best of its routes gives `best` the role
	/// `need` at fact `at`, by what the counting facts it builds on give the record: the lower
	/// of both, never an admin's. `None` while that hangs on what is undecided.
	fn gives_through(
		&self,
		group: EntityId,
		best: Option<Role>,
		(at, need): (usize, Role),
		labels: &[Label],
	) -> Option<bool> {
		if best.is_none_or(|best| best.min(Role::Editor) < need) {
			return Some(false);
		}
		let (least, most) = self.role(group, at, labels);
		if need <= least {
			Some(true)
		} else if need <= most {
			None
		} else {
			Some(false)
		}
	}

	/// Whether a claim that fact `at` builds on gives its author's record the admin role there,
	/// for what `at` does. `None` while something that it depends on is undecided, though it may
	/// be decided either way: who saw a claim, and when, hangs on whose each change after it is.
	/// Only a claimant's change that needs an admin's role waits so.
	fn gives_at(&self, claim: usize, at: usize, labels: &[Label]) -> Option<bool> {
		let mut deciding = self.deciding_claims(labels);
		// What withdraws the claim, or rejects it, has nothing by it, and waits for no more.
		if deciding.withdraws(at, claim)
			|| deciding.rejects(at, claim)
			|| !(deciding.counts)(claim)?
		{
			return Some(false);
		}
		let Some(claimant) = (deciding.person_of)(claim)? else {
			return Some(false);
		};
		let claimed = self.claimed(claim, &claimant, labels);
		// The earliest change that `at` builds on and that shows another member saw it.
		let known = &self.ancestors[at];
		let seer = if let Some(claimed) = &claimed {
			claimed
				.seers
				.iter()
				.find(|seer| known.contains(seer))
				.copied()
		} else {
			let seers = deciding.seers(claim, &claimant, known.iter().copied(), 1)?;
			seers.first().copied()
		};
		let Some(seer) = seer else {
			return Some(false);
		};
		let Some(undoing_only) = given_at(self.facts[seer].order.0, self.facts[at].order.0) else {
			return Some(false);
		};
		// A withdrawal, or a rejection in time, voids it, by when it was first seen of all.
		let void = if let Some(claimed) = &claimed {
			claimed.void
		} else {
			let all = (claim + 1)..self.facts.len();
			let first = deciding.seers(claim, &claimant, all, 1)?;
			let first = first.first().map(|&first| self.facts[first].order.0);
			deciding.void(claim, first)?
		};
		if void {
			return Some(false);
		}
		Some(!undoing_only || !self.undoes_not(at, labels)?)
	}

	/// What a claim by the person whose records are `claimant` comes to, found once; `None`
	/// while any of it is undecided.
	fn claimed(&self, claim: usize, claimant: &Records, labels: &[Label]) -> Option<Rc<Claimed>> {
		if let Some(found) = self.claimed.borrow().get(&claim) {
			return Some(Rc::clone(found));
		}
		let mut deciding = self.deciding_claims(labels);
		let all = (claim + 1)..self.facts.len();
		let seers = deciding.seers(claim, claimant, all, usize::MAX)?;
		let first = seers.first().map(|&first| self.facts[first].order.0);
		let void = deciding.void(claim, first)?;
		let found = Rc::new(Claimed { seers, void });
		self.claimed.borrow_mut().insert(claim, Rc::clone(&found));
		Some(found)
	}

	/// How to decide claims, by what is decided of the facts.
	fn deciding_claims<'m>(
		&'m self,
		labels: &'m [Label],
	) -> Deciding<
		'm,
		impl FnMut(usize) -> Option<bool> + 'm,
		impl FnMut(usize) -> Option<Option<Records>> + 'm,
	> {
		Deciding {
			facts: self.facts,
			ancestors: self.ancestors,
			counts: |fact: usize| counts(labels[fact]),
			person_of: |fact: usize| {
				if self.waits_for_code(fact, labels) {
					return None;
				}
				let who = self.who(fact, labels);
				let Some(most) = &who.most else {
					return Some(None);
				};
				let least = (who.least.as_ref()).filter(|least| least.direct == most.direct)?;
				let records = least.direct.iter().copied().chain([who.member()?]);
				Some(Some(records.collect()))
			},
		}
	}

	/// Whether fact `at` does what a new admin by a claim cannot while they can only undo:
	/// an acceptance, a rejection of a claim, making an admin, or lowering a member whom the
	/// facts it builds on make an admin. `None` while one is undecided.
	fn undoes_not(&self, at: usize, labels: &[Label]) -> Option<bool> {
		let fact = &self.facts[at];
		if !fact.accepts.is_empty() || !fact.rejects.is_empty() {
			return Some(true);
		}
		any_of(fact.roles.iter().map(|&(member, role)| {
			let (least, most) = self.role(member, at, labels);
			let is_admin =
				(least == Role::Admin || most < Role::Admin).then(|| least == Role::Admin);
			if role == Role::Admin {
				Some(true)
			} else {
				is_admin
			}
		}))
	}

	/// The records in the space, derived from the space and each key of a person, that keep
	/// them out; none where no fact keeps anyone out.
	fn keep_out_records(&self, person: &Person) -> BTreeSet<EntityId> {
		if !self.facts.iter().any(|fact| !fact.keeps_out.is_empty()) {
			return BTreeSet::new();
		}
		keep_out_records(self.space, &person.keys)
	}

	/// Whether fact `at`'s author is kept out of the space through groups there: whether, for
	/// the record of one of their keys, of the counting facts that `at` builds on and that say
	/// whether it keeps them out, one of those that no other of them builds on does. `None`
	/// while that hangs on what is undecided.
	fn kept_out(&self, who: &Who, at: usize, labels: &[Label]) -> Option<bool> {
		who.has(|person| {
			any_of(self.keep_out_records(person).iter().map(|of| {
				// One that says both keeps them out.
				let lets_in = self.said(at, labels, |fact| {
					(fact.keeps_out.iter())
						.filter(|(record, _)| record == of)
						.map(|(_, keeps)| !keeps)
						.min()
				});
				decided(self.answers(&lets_in, true, at, labels)).map(|lets_in| !lets_in)
			}))
		})
	}

	/// The facts that keep fact `at`'s author out, each with whether it surely does, and that
	/// `at` neither builds on nor is built on by: they set aside what `at` did through a group,
	/// as a removal does.
	fn keeping_out(&self, at: usize, who: &Who) -> Vec<(usize, bool)> {
		let records = |person: &Option<Person>| {
			(person.as_ref()).map_or_default(|person| self.keep_out_records(person))
		};
		let (surely, could_be) = (records(&who.least), records(&who.most));
		(0..self.facts.len())
			.filter(|&other| self.is_apart(at, other))
			.filter_map(|other| {
				let keeps_out = |of: &BTreeSet<EntityId>| {
					(self.facts[other].keeps_out.iter())
						.any(|(record, keeps)| *keeps && of.contains(record))
				};
				keeps_out(&could_be).then(|| (other, keeps_out(&surely)))
			})
			.collect()
	}

	/// Whether neither of two facts builds on the other. Whatever a fact builds on comes before
	/// it.
	fn is_apart(&self, at: usize, other: usize) -> bool {
		at != other && !self.ancestors[at.max(other)].contains(&at.min(other))
	}

	/// Whether a counting fact that `at` builds on, by an admin, made `record` for a member
	/// through a group whose keys include one it names: the person then lists their replicas
	/// on it. `None` while one that would is undecided.
	fn made_for(&self, record: EntityId, who: &Who, at: usize, labels: &[Label]) -> Option<bool> {
		any_of(self.ancestors[at].iter().map(|&earlier| {
			let made = &self.facts[earlier].made_for;
			let for_them = who.has(|person| {
				Some((made.iter()).any(|(made, key)| *made == record && person.keys.contains(key)))
			});
			both(for_them, counts(labels[earlier]))
		}))
	}

	/// The facts that list a key, of those that fact `at` builds on, in their order.
	fn listings_before(
		&self,
		at: usize,
		key: &KeyBytes,
	) -> impl DoubleEndedIterator<Item = usize> + use<'_> {
		let listings = self.listing.get(key).into_iter().flatten().copied();
		listings.filter(move |listing| self.ancestors[at].contains(listing))
	}

	/// The members that a key could belong to at fact `at`, whichever of the undecided facts
	/// count, with `None` for nobody: the owner that the latest counting fact it builds on that
	/// lists the key names; or, for a key that no such fact lists and that lists itself at `at`
	/// by a recovery code, the owner that the code lists it for, whose role it has at once,
	/// unless the code lists nobody. So who lists a key again for its owner has nobody wait.
	fn owners(&self, key: &KeyBytes, at: usize, labels: &[Label]) -> BTreeSet<Option<EntityId>> {
		let mut owners = BTreeSet::new();
		for listing in self.listings_before(at, key).rev() {
			if labels[listing] == Label::SetAside {
				continue;
			}
			owners.insert(self.facts[listing].owner_of(key));
			if labels[listing] == Label::Counts {
				return owners;
			}
		}
		let fact = &self.facts[at];
		let by_code = fact.by_code.filter(|_| fact.author == *key);
		let holds = by_code.map_or(CodeHolds::No, |_| self.code_holds(at, labels));
		if holds != CodeHolds::No {
			owners.insert(by_code.map(|by_code| by_code.owner));
		}
		if matches!(holds, CodeHolds::No | CodeHolds::Undecided) {
			owners.insert(None);
		}
		owners
	}

	/// The lowest and the highest role that the counting facts that fact `at` builds on could
	/// give a member, whichever of the undecided ones count: of those that no other of them
	/// builds on, the lowest.
	fn role(&self, member: EntityId, at: usize, labels: &[Label]) -> (Role, Role) {
		let givers = (self.giving.get(&member).into_iter())
			.flat_map(|givers| self.ancestors[at].intersection(givers));
		let given: Vec<(usize, Role)> = givers
			.filter(|giver| labels[**giver] != Label::SetAside)
			.filter_map(|&giver| Some((giver, self.facts[giver].role_of(member)?)))
			.collect();
		self.answers(&given, Role::None, at, labels)
	}

	/// What the facts that fact `at` builds on, but for those that do not count, say of a
	/// question, each as `says` finds.
	fn said<T, I: IntoIterator<Item = T>>(
		&self,
		at: usize,
		labels: &[Label],
		says: impl Fn(&'a Fact) -> I,
	) -> Vec<(usize, T)> {
		(self.ancestors[at].iter())
			.filter(|&&earlier| labels[earlier] != Label::SetAside)
			.flat_map(|&earlier| {
				says(&self.facts[earlier])
					.into_iter()
					.map(move |said| (earlier, said))
			})
			.collect()
	}

	/// The lowest and the highest that what some facts say, that fact `at` builds on or is,
	/// comes to, whichever of the undecided ones count: the lowest of what those say that no other
	/// of them builds on, or `none`.
	fn answers<T: Copy + Ord>(
		&self,
		said: &[(usize, T)],
		none: T,
		at: usize,
		labels: &[Label],
	) -> (T, T) {
		let is_sure = |sayer: usize| sayer == at || labels[sayer] == Label::Counts;
		let among = |takes: &dyn Fn(T) -> bool| -> Vec<(usize, T)> {
			let some = said
				.iter()
				.filter(|(sayer, says)| is_sure(*sayer) || takes(*says));
			some.copied().collect()
		};
		let counting = among(&|_| false);
		let decided = self.lowest_of_latest(&counting).unwrap_or(none);
		let undecided = || said.iter().filter(|(sayer, _)| !is_sure(*sayer));
		// The lowest is what one alone says that no counting one builds on.
		let mut least = decided;
		for (sayer, says) in undecided() {
			if *says < least && !self.is_built_on(*sayer, &counting) {
				least = *says;
			}
		}
		// To come to as much as one says, the others that say as much only help.
		let levels: BTreeSet<T> = undecided().map(|(_, says)| *says).collect();
		let most = (levels.into_iter())
			.filter_map(|level| self.lowest_of_latest(&among(&|says| says >= level)))
			.fold(decided, Ord::max);
		(least, most)
	}

	/// Of what some facts say, in their order, the lowest of what those say that no other of
	/// them builds on; `None` if there are none.
	fn lowest_of_latest<T: Copy + Ord>(&self, said: &[(usize, T)]) -> Option<T> {
		let mut lowest = None;
		for (at, &(sayer, says)) in said.iter().enumerate().rev() {
			let is_lower = lowest.is_none_or(|lowest| says < lowest);
			if is_lower && !self.is_built_on(sayer, &said[at + 1..]) {
				lowest = Some(says);
			}
		}
		lowest
	}

	/// Whether one of some facts, each with what it says, builds on fact `at`.
	fn is_built_on<T>(&self, at: usize, by: &[(usize, T)]) -> bool {
		(by.iter().rev()).any(|(other, _)| self.ancestors[*other].contains(&at))
	}

	/// Whether the space allows AI agents at fact `at`: whether, of the counting facts that it
	/// builds on that say so, and `at` itself, those that no other of them builds on all
	/// allow them; a space allows none until an admin says it does. `None` while that hangs on
	/// what is undecided.
	fn allows_ai_agents(&self, at: usize, labels: &[Label]) -> Option<bool> {
		let mut said = self.said(at, labels, |fact| fact.allows_ai);
		said.extend(self.facts[at].allows_ai.map(|allows| (at, allows)));
		decided(self.answers(&said, false, at, labels))
	}

	/// Whether the device whose key is `key` holds the space at fact `at`: whether, of its
	/// choices that the counting facts it builds on state, the one with the highest number, a
	/// drop winning a tie, holds it, or none does. `None` while that hangs on what is undecided:
	/// on a choice that outranks those that count and says otherwise.
	fn holds_at(&self, key: &KeyBytes, at: usize, labels: &[Label]) -> Option<bool> {
		if !self.chosen.contains(key) {
			return Some(true);
		}
		let (counting, undecided): (Vec<_>, Vec<_>) = (self.said(at, labels, Fact::choices))
			.into_iter()
			.filter(|(_, (chooser, ..))| chooser == key)
			.map(|(earlier, (_, number, holds))| (earlier, (*number, *holds)))
			.partition(|&(earlier, _)| labels[earlier] == Label::Counts);
		let stands = standing(counting.into_iter().map(|(_, choice)| choice));
		let holds = stands.is_none_or(|(_, holds)| holds);
		let otherwise = (undecided.into_iter())
			.any(|(_, choice)| choice.1 != holds && outranks(choice, stands));
		(!otherwise).then_some(holds)
	}

	/// Whether a record is a group's by a counting fact that fact `at` builds on: `None` while
	/// one that would make it so is undecided.
	fn is_group_record(&self, record: EntityId, at: usize, labels: &[Label]) -> Option<bool> {
		any_of(self.ancestors[at].iter().map(|&earlier| {
			let makes = self.facts[earlier].makes_group_record(record);
			both(Some(makes), counts(labels[earlier]))
		}))
	}

	/// What fact `at` needs of its author's role; `None` where no role allows it.
	fn needs(&self, at: usize, who: &Who, labels: &[Label]) -> Option<Need> {
		let fact = &self.facts[at];
		let mut need = Need {
			least: Role::Viewer,
			most: Some(Role::Viewer),
		};
		// An anchor that names a change that the replica holds of no group it follows cannot
		// count yet.
		if self
			.reach
			.is_some_and(|reach| reach.is_incomplete(&fact.id))
		{
			return None;
		}
		// Only a member's own replicas list its replicas, but for the one that an admin's
		// invitation lists, on the record of the member it makes, which no change it builds on
		// names as a member's.
		for owner in &fact.owners {
			let owner = (*owner)?;
			let own = who.is_on(owner);
			if fact.users.contains(&owner) && is_new(owner, self.facts, &self.ancestors[at]) {
				need.admin_unless(own);
				continue;
			}
			// A member through a group lists their replicas on the record that an admin made for
			// them, which makes them a direct member.
			let may = any_of([own, self.made_for(owner, who, at, labels)]);
			need.only_if(may)?;
		}
		// Only a person's own replicas revoke their replicas, whichever path lists them.
		for key in &fact.revokes {
			let is_key = who.has(|person| Some(person.keys.contains(key)));
			let mut owners = (self.owners(key, at, labels).into_iter())
				.map(|owner| owner.map_or(Some(false), |owner| who.is_on(owner)));
			let first = owners.next().flatten();
			let is_owner = first.filter(|_| owners.all(|owner| owner == first));
			need.only_if(any_of([is_key, is_owner]))?;
		}
		// A group is never an admin of a space.
		for (given, role) in &fact.roles {
			let is_group = || {
				let is_made = Some(fact.makes_group_record(*given));
				any_of([is_made, self.is_group_record(*given, at, labels)])
			};
			if *role == Role::Admin {
				need.only_if(is_group().map(|is| !is))?;
			}
		}
		// A group has a record of its own, never a member's.
		for (record, ..) in &fact.group_records {
			let new =
				is_new(*record, self.facts, &self.ancestors[at]) && !fact.users.contains(record);
			if !new {
				need.only_if(self.is_group_record(*record, at, labels))?;
			}
		}
		// An AI agent's replica is listed only where the space allows AI agents.
		if !fact.marks.is_empty() {
			need.only_if(self.allows_ai_agents(at, labels))?;
		}
		// Every member may leave; only admins give roles.
		for (given, role) in &fact.roles {
			need.admin_unless(both(Some(*role == Role::None), who.is_on(*given)));
		}
		for touch in &fact.touches {
			match touch {
				Touch::Record(entity) | Touch::Retraction(Some(entity)) => {
					need.admin_unless(self.is_theirs(*entity, who, at, labels));
				}
				Touch::Gift => {}
				// Only a direct member claims, on their own record, as an editor.
				Touch::Claim(entity) => {
					need.only_if(who.is_on(*entity))?;
					need.role(Role::Editor);
				}
				// A device's choice is carried only by its member's replicas.
				Touch::Choice(entity) => {
					need.only_if(self.is_theirs(*entity, who, at, labels))?;
				}
				// A code is its member's own: nobody states or revokes another member's, an
				// admin included. A member through a group alone has their record in the
				// group, which the code's record in the space is derived from.
				Touch::Code(record, key) => {
					let own = who.has(|person| {
						let members = person.members.iter().map(|member| &member.member);
						Some(person.direct.iter().chain(members).any(|member| {
							crate::recovery_record(self.space, *member, key) == *record
						}))
					});
					need.only_if(own)?;
				}
				_ => need.role(Role::Admin),
			}
		}
		Some(need)
	}

	/// Whether fact `at`'s author's role, by the facts it builds on, allows it. The first
	/// change of the space is decided by its listing alone.
	pub(super) fn verdict(&self, at: usize, labels: &[Label]) -> Verdict {
		if let Some(&found) = self.verdicts.borrow().get(&at) {
			return found;
		}
		let verdict = self.find_verdict(at, labels);
		let is_decided = match verdict {
			Verdict::Undecided => false,
			Verdict::Refused => true,
			Verdict::Allowed {
				need: (least, most),
			} => least == most,
		};
		if is_decided && !self.waits_for_code(at, labels) {
			self.verdicts.borrow_mut().insert(at, verdict);
		}
		verdict
	}

	/// The same without what it found before.
	fn find_verdict(&self, at: usize, labels: &[Label]) -> Verdict {
		let who = self.who(at, labels);
		let Some(Need { least, most }) = self.needs(at, &who, labels) else {
			return Verdict::Refused;
		};
		// A device that dropped the space, by the facts it builds on, governs nothing there.
		let holds = self.holds_at(&self.facts[at].author, at, labels);
		let need = (least, most.unwrap_or(Role::Admin));
		let paths = self.paths(at, &who, need, labels, false);
		match both(holds, any_of(paths.iter().map(|path| path.gives))) {
			Some(false) => Verdict::Refused,
			Some(true) if most.is_some() => Verdict::Allowed { need },
			_ => Verdict::Undecided,
		}
	}

	/// Whether what would lower fact `at`'s author's role without its knowing, which its
	/// verdict allowed, leaves it as it was: whether some path that allowed it is lowered
	/// neither by a counting fact that gives a lower role and that `at` neither builds on nor
	/// is built on by, nor by a group change that it does not know and whose first anchors do
	/// not build on it. Of two admins who lower each other so, the one who became an admin
	/// later sets nothing aside.
	pub(super) fn kept(&self, at: usize, labels: &[Label]) -> Kept {
		let Verdict::Allowed { need } = self.verdict(at, labels) else {
			return Kept::Yes;
		};
		let who = self.who(at, labels);
		let (mut open, mut unsure) = (Vec::new(), false);
		for path in self.paths(at, &who, need, labels, true) {
			if path.gives == Some(false) {
				continue;
			}
			let mut lowering = self.lowering_of(at, &path, need, labels);
			if path.by_group {
				lowering.extend(self.keeping_out(at, &who));
			}
			let counting = (lowering.iter()).filter(|(other, _)| labels[*other] == Label::Counts);
			let is_lowered = any_of(counting.map(|(_, surely)| surely.then_some(true)));
			match both(path.gives, is_lowered.map(|is| !is)) {
				Some(true) => {}
				Some(false) => continue,
				None => {
					unsure = true;
					continue;
				}
			}
			let undecided = (lowering.iter().map(|(other, _)| *other))
				.filter(|&other| labels[other] == Label::Undecided);
			let undecided: Vec<usize> = undecided.collect();
			if undecided.is_empty() {
				return Kept::Yes;
			}
			open.push(undecided);
		}
		if !open.is_empty() {
			Kept::Undecided(open)
		} else if unsure {
			Kept::Unsure
		} else {
			Kept::No
		}
	}

	/// The facts that would lower the role that a path of fact `at`'s author gives below what
	/// it needs, each with whether it surely would: those that give the path's record a lower
	/// role, and that `at` neither builds on nor is built on by. Of two admins who lower each
	/// other's own records so, the one who became an admin later sets nothing aside.
	fn lowering_of(
		&self,
		at: usize,
		path: &Path,
		(least, most): (Role, Role),
		labels: &[Label],
	) -> Vec<(usize, bool)> {
		let mut lowering = Vec::new();
		for &other in self.giving.get(&path.record).into_iter().flatten() {
			if labels[other] == Label::SetAside {
				continue;
			}
			let lower = (self.facts[other].role_of(path.record)).filter(|role| *role < most);
			let Some(role) = lower.filter(|_| self.is_apart(at, other)) else {
				continue;
			};
			let mut surely = role < least;
			// Of two that lower each other's authors, the junior admin's sets nothing aside.
			let is_junior = |need: Role| {
				move |theirs: &EntityId| {
					(self.facts[at].role_of(*theirs)).is_some_and(|role| role < need)
						&& self.seniority(*theirs) > self.seniority(path.record)
				}
			};
			// What the other needs takes long to tell, and matters only for such two.
			if !path.by_group && !self.facts[at].roles.is_empty() {
				let who = self.who(other, labels);
				if who.members.iter().any(is_junior(Role::Admin)) {
					let (less, more) = match self.verdict(other, labels) {
						Verdict::Allowed { need } => need,
						Verdict::Undecided => (Role::None, Role::Admin),
						Verdict::Refused => (Role::None, Role::None),
					};
					if who.members.iter().all(is_junior(less)) {
						continue;
					}
					surely &= !who.members.iter().any(is_junior(more));
				}
			}
			lowering.push((other, surely));
		}
		lowering
	}

	/// Of the counting facts, the first in their order that would leave the space with
	/// members and no direct admin, by the facts it builds on and itself, where those alone
	/// leave one, as it is not what took the last admin otherwise; or else, if all
	/// of them together leave none, the latest that took the role from an admin. `None` if
	/// none does.
	pub(super) fn leaving_no_admin(&self, labels: &[Label]) -> Option<usize> {
		let counting = |index: &usize| labels[*index] == Label::Counts;
		for at in (0..self.facts.len()).filter(counting) {
			let fact = &self.facts[at];
			if fact.roles.is_empty() {
				continue;
			}
			let mut roles = self.roles_among(self.ancestors[at].iter().copied().filter(counting));
			if without_admin(&roles) {
				continue;
			}
			for (member, _) in &fact.roles {
				if let Some(role) = fact.role_of(*member) {
					roles.insert(*member, role);
				}
			}
			if without_admin(&roles) {
				return Some(at);
			}
		}
		if !without_admin(&self.roles_among((0..self.facts.len()).filter(counting))) {
			return None;
		}
		(0..self.facts.len()).rev().filter(counting).find(|&at| {
			self.facts[at].roles.iter().any(|(member, role)| {
				*role < Role::Admin && self.role(*member, at, labels).0 == Role::Admin
			})
		})
	}

	/// The role of each member that some of `facts` give one to, as [`Members::role`] reckons
	/// it among them.
	fn roles_among(&self, facts: impl Iterator<Item = usize>) -> BTreeMap<EntityId, Role> {
		let mut givers: BTreeMap<EntityId, Vec<(usize, Role)>> = BTreeMap::new();
		for giver in facts {
			for (member, _) in &self.facts[giver].roles {
				if let Some(role) = self.facts[giver].role_of(*member) {
					let of_member = givers.entry(*member).or_default();
					if of_member.last() != Some(&(giver, role)) {
						of_member.push((giver, role));
					}
				}
			}
		}
		givers
			.into_iter()
			.map(|(member, givers)| (member, self.lowest_of_latest(&givers).unwrap_or(Role::None)))
			.collect()
	}
}

/// Whether a fact counts, `None` while that is undecided.
fn counts(label: Label) -> Option<bool> {
	match label {
		Label::Counts => Some(true),
		Label::SetAside => Some(false),
		Label::Undecided => None,
	}
}

/// The answer to a question whose lowest and highest answers are given, `None` if they differ.
fn decided((least, most): (bool, bool)) -> Option<bool> {
	(least == most).then_some(least)
}

/// Whether both of two hold, each `None` while undecided.
fn both(one: Option<bool>, other: Option<bool>) -> Option<bool> {
	match (one, other) {
		(Some(false), _) | (_, Some(false)) => Some(false),
		(Some(true), Some(true)) => Some(true),
		_ => None,
	}
}

/// Whether something holds that lies between two answers: `surely`, which it does wherever that
/// does, and `could_be`, without which it does not; each `None` while undecided.
fn within(surely: Option<bool>, could_be: impl FnOnce() -> Option<bool>) -> Option<bool> {
	if surely == Some(true) {
		surely
	} else {
		could_be().filter(|could_be| !could_be)
	}
}

/// Whether some hold, each `None` while undecided.
fn any_of(those: impl IntoIterator<Item = Option<bool>>) -> Option<bool> {
	let mut any = Some(false);
	for one in those {
		match one {
			Some(true) => return one,
			Some(false) => {}
			None => any = None,
		}
	}
	any
}

/// Whether roles leave a space with members but no admin.
fn without_admin(roles: &BTreeMap<EntityId, Role>) -> bool {
	roles.values().any(|role| *role != Role::None)
		&& !roles.values().any(|role| *role == Role::Admin)
}

/// What the counting governing changes of a space with members say of members, keys and
/// roles, with which governing changes each builds on: what deciding an ordinary change by
/// its author's role needs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct View {
	/// The signed listings of counting changes, in their order: the change, the key, its
	/// owner, its record and its device's record.
	listings: Vec<(ChangeId, KeyBytes, EntityId, EntityId, EntityId)>,
	/// The roles that counting changes give, in their order: the change, the member and
	/// the role.
	roles: Vec<(ChangeId, EntityId, Role)>,
	/// For each governing change that the replica can read, those it builds on.
	ancestors: BTreeMap<ChangeId, Arc<BTreeSet<ChangeId>>>,
	/// For each counting governing change that names any, the records of members and of
	/// replicas and their devices that it names: by user IDs, roles and listings.
	records: BTreeMap<ChangeId, BTreeSet<EntityId>>,
	/// Whether counting changes say that the space allows AI agents, in their order.
	ai_allowed: Vec<(ChangeId, bool)>,
	/// For each governing change that the replica can read, counting or not, the keys it
	/// lists.
	listed_keys: BTreeMap<ChangeId, Vec<KeyBytes>>,
	/// The keys that counting changes revoke, with the changes, in their order.
	revocations: Vec<(ChangeId, KeyBytes)>,
	/// What counting changes say of keeping people out, in their order: the change, the
	/// record derived from the space and a key, and whether it keeps the key's person out.
	keep_outs: Vec<(ChangeId, EntityId, bool)>,
	/// What each counting claim to the admin role gives.
	claims: Vec<ClaimEffect>,
	/// The devices' choices of the space that counting changes state, in their order: the
	/// change, the key, the number and whether it holds the space.
	choices: Vec<(ChangeId, KeyBytes, u64, bool)>,
	/// The space, once known.
	space: Option<SpaceId>,
	/// What the groups that the space follows give in it, if it follows any.
	reach: Option<Reach>,
}

/// A key's person at a change, with their records and roles: what deciding an ordinary
/// change by its author's role needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Standing {
	/// Their member: the space's own record that lists their key, if one does; or else the
	/// smallest of their direct records, or else of their records in groups.
	pub member: EntityId,
	/// Their records in the space itself.
	pub direct: BTreeSet<EntityId>,
	/// The keys on their records that groups list too, and the key asked about.
	pub keys: BTreeSet<KeyBytes>,
	/// Their records: those of their records in the space, and the records there of their
	/// keys' replicas and devices.
	pub records: BTreeSet<EntityId>,
	/// What the change knows of the groups.
	pub knowledge: Knowledge,
	/// Their role by what the change builds on: the highest over every path.
	pub by_ancestors: Role,
	/// That, lowered by what lowers each path without the change's knowing.
	pub lowered: Role,
}

impl Standing {
	/// Whether it is the same person's as `other`: the same member, or records or keys in
	/// common, which join records into one person.
	#[must_use]
	pub fn is_same_person(&self, other: &Self) -> bool {
		self.member == other.member
			|| !self.direct.is_disjoint(&other.direct)
			|| !self.keys.is_disjoint(&other.keys)
	}
}

impl View {
	/// What the counting ones of `facts` say, where each builds on those `ancestors` names.
	pub(super) fn of(
		facts: &[Fact],
		ancestors: impl IntoIterator<Item = Arc<BTreeSet<ChangeId>>>,
		counting: &BTreeSet<ChangeId>,
	) -> Self {
		let mut view = Self {
			ancestors: facts.iter().map(|fact| fact.id).zip(ancestors).collect(),
			..Self::default()
		};
		for fact in facts {
			view.listed_keys
				.insert(fact.id, fact.lists.iter().map(|(_, key)| *key).collect());
		}
		for fact in facts.iter().filter(|fact| counting.contains(&fact.id)) {
			let mut records: BTreeSet<EntityId> = fact.devices.iter().copied().collect();
			records.extend(fact.lists.iter().map(|(record, _)| *record));
			records.extend(fact.roles.iter().map(|(member, _)| *member));
			records.extend(fact.users.iter().copied());
			records.extend(fact.group_records.iter().map(|(record, ..)| *record));
			if !records.is_empty() {
				view.records.insert(fact.id, records);
			}
			for (index, (record, key)) in fact.lists.iter().enumerate() {
				if let Some(owner) = fact.owners[index] {
					view.listings
						.push((fact.id, *key, owner, *record, fact.devices[index]));
				}
			}
			for (member, role) in &fact.roles {
				view.roles.push((fact.id, *member, *role));
			}
			if let Some(allows) = fact.allows_ai {
				view.ai_allowed.push((fact.id, allows));
			}
			view.revocations
				.extend(fact.revokes.iter().map(|key| (fact.id, *key)));
			view.keep_outs.extend(
				fact.keeps_out
					.iter()
					.map(|(record, keeps)| (fact.id, *record, *keeps)),
			);
			view.choices.extend(
				fact.choices()
					.iter()
					.map(|(key, number, holds)| (fact.id, *key, *number, *holds)),
			);
		}
		view
	}

	/// The same, with what each counting claim to the admin role among the facts of `space`
	/// gives, once the view knows the groups the space follows, as whose a change is depends on
	/// them. Whose each is, is found as when it was decided whether it counts.
	#[must_use]
	pub fn with_claims(
		mut self,
		(space, facts): (SpaceId, &[Fact]),
		ancestors: &[BTreeSet<usize>],
		counting: &BTreeSet<ChangeId>,
	) -> Self {
		if facts.iter().all(|fact| fact.claims.is_empty()) {
			return self;
		}
		let index: BTreeMap<ChangeId, usize> =
			(facts.iter().enumerate().map(|(at, fact)| (fact.id, at))).collect();
		let Ok(codes) = Codes::of(facts, &mut |earlier, later| {
			Ok::<_, Infallible>(ancestors[index[&later]].contains(&index[&earlier]))
		});
		let labels: Vec<Label> = (facts.iter())
			.map(|fact| {
				if counting.contains(&fact.id) {
					Label::Counts
				} else {
					Label::SetAside
				}
			})
			.collect();
		let never = BTreeSet::new();
		let groups = (space, self.reach.as_ref());
		let members = Members::new((facts, ancestors), &never, groups, &codes);
		let claims = members.deciding_claims(&labels).effects();
		self.claims = claims.unwrap_or_default();
		self
	}

	/// What each counting claim to the admin role gives.
	#[must_use]
	pub fn claims(&self) -> &[ClaimEffect] {
		&self.claims
	}

	/// Whether a claim makes a direct record an admin's at a change timestamped `at` that
	/// builds on the governing changes `known`: `Some(true)` while the new admin can only
	/// undo.
	fn claim_gives(
		&self,
		record: EntityId,
		known: &BTreeSet<ChangeId>,
		at: Timestamp,
	) -> Option<bool> {
		self.claims
			.iter()
			.filter(|effect| effect.claimant == record && known.contains(&effect.claim))
			.filter_map(|effect| effect.gives_at(at, |change| known.contains(change)))
			.min()
	}

	/// The counting changes among `among` that keep out the person whose keys are `keys`:
	/// for the record of each key, of the changes that say whether it keeps them out, those
	/// that no other of them builds on and that keep them out.
	fn keeping_out_among(
		&self,
		keys: &BTreeSet<KeyBytes>,
		mut among: impl FnMut(&ChangeId) -> bool,
	) -> Vec<ChangeId> {
		let Some(space) = self.space.filter(|_| !self.keep_outs.is_empty()) else {
			return Vec::new();
		};
		let records = keep_out_records(space, keys);
		let mut keeping = Vec::new();
		for record in &records {
			let said: Vec<(ChangeId, bool)> = self
				.keep_outs
				.iter()
				.filter(|(change, of, _)| of == record && among(change))
				.map(|(change, _, keeps)| (*change, *keeps))
				.collect();
			keeping.extend(
				self.latest(&said)
					.filter(|(_, keeps)| *keeps)
					.map(|(change, _)| change),
			);
		}
		keeping
	}

	/// Whether a counting change that keeps out the person whose keys are `keys` is unknown to
	/// a change that builds on the governing changes `known`, and `concurrent` says does not
	/// build on it either: it sets aside what the change did through a group.
	fn kept_out_unknowing(
		&self,
		keys: &BTreeSet<KeyBytes>,
		known: &BTreeSet<ChangeId>,
		mut concurrent: impl FnMut(ChangeId) -> bool,
	) -> bool {
		let Some(space) = self.space.filter(|_| !self.keep_outs.is_empty()) else {
			return false;
		};
		let records = keep_out_records(space, keys);
		self.keep_outs.iter().any(|(change, record, keeps)| {
			*keeps && records.contains(record) && !known.contains(change) && concurrent(*change)
		})
	}

	/// The counting changes that keep out a key's person, whom nothing else gives a role now:
	/// those that end the key, which a new key is written with only if its making builds on.
	#[must_use]
	pub fn keep_outs_ending(&self, key: &KeyBytes) -> Vec<ChangeId> {
		if self.keep_outs.is_empty() {
			return Vec::new();
		}
		let all: BTreeSet<ChangeId> = self.ancestors.keys().copied().collect();
		match self.standing(key, &all, NOW, |_| true) {
			Some(standing) if standing.by_ancestors == Role::None => {
				self.keeping_out_among(&standing.keys, |_| true)
			}
			_ => Vec::new(),
		}
	}

	/// Whether a key's person has a role now, by every governing change, over any path.
	#[must_use]
	pub fn has_role_now(&self, key: &KeyBytes) -> bool {
		self.key_role_now(key) > Role::None
	}

	/// The role that a key's changes have now, by every governing change: through its
	/// listing's member, directly or through groups; none for a key that no counting listing
	/// names.
	#[must_use]
	pub fn key_role_now(&self, key: &KeyBytes) -> Role {
		let all: BTreeSet<ChangeId> = self.ancestors.keys().copied().collect();
		self.standing(key, &all, NOW, |_| true)
			.map_or(Role::None, |standing| standing.by_ancestors)
	}

	/// The same, for a space that follows groups, which `reach` says what they give in.
	#[must_use]
	pub fn with_reach(mut self, space: SpaceId, reach: Option<Reach>) -> Self {
		self.space = Some(space);
		self.reach = reach;
		self
	}

	/// What the groups that the space follows give in it, if it follows any.
	#[must_use]
	pub fn reach(&self) -> Option<&Reach> {
		self.reach.as_ref()
	}

	/// The keys that the counting listings among the governing changes `known` list, each
	/// with the owner its latest such listing names.
	#[must_use]
	pub fn listed_among(&self, known: &BTreeSet<ChangeId>) -> BTreeMap<KeyBytes, EntityId> {
		let mut listed = BTreeMap::new();
		for (change, key, owner, ..) in &self.listings {
			if known.contains(change) {
				listed.insert(*key, *owner);
			}
		}
		listed
	}

	/// The keys that the governing changes `known` list, counting or not.
	pub fn listed_any_among<'s>(
		&'s self,
		known: &'s BTreeSet<ChangeId>,
	) -> impl Iterator<Item = KeyBytes> + 's {
		known
			.iter()
			.filter_map(|change| self.listed_keys.get(change))
			.flatten()
			.copied()
	}

	/// The roles that counting changes give a member, with the changes.
	#[must_use]
	pub fn roles_of(&self, member: EntityId) -> Vec<(ChangeId, Role)> {
		self.roles
			.iter()
			.filter(|(_, given, _)| *given == member)
			.map(|(change, _, role)| (*change, *role))
			.collect()
	}

	/// A direct record's role at a change that builds on the governing changes `known`, at
	/// `at`, as [`View::role`] gives it, or an admin's by a claim that gives it the role
	/// there, but for a purge while the new admin can only undo.
	fn direct_role(
		&self,
		record: EntityId,
		known: &BTreeSet<ChangeId>,
		at: Moment,
		concurrent: impl FnMut(ChangeId) -> bool,
	) -> (Role, Role) {
		let (by_ancestors, lowered) = self.role(record, known, concurrent);
		// A claim gives nothing to a member lowered below an editor, or removed, since; and
		// one lowered so without the change's knowing loses it there too.
		if by_ancestors < Role::Editor {
			return (by_ancestors, lowered);
		}
		let (timestamp, purges) = at;
		let claimed = match self.claim_gives(record, known, timestamp) {
			Some(false) => true,
			Some(true) => !purges,
			None => false,
		};
		if !claimed {
			return (by_ancestors, lowered);
		}
		let lowered = if lowered < Role::Editor {
			lowered
		} else {
			Role::Admin
		};
		(Role::Admin, lowered)
	}

	/// A key's person at a change that builds on the governing changes `known`, with their
	/// records, their role by what it builds on, and that lowered by what it does not know:
	/// the counting changes that lower a path's record and that do not build on it either,
	/// and the group changes it does not know, unless one of their first anchors builds on
	/// it, where `had(change)` says whether a governing change builds on it. `None` if no
	/// counting listing among them names the key, or a group revokes it by what the change
	/// knows.
	pub fn standing(
		&self,
		key: &KeyBytes,
		known: &BTreeSet<ChangeId>,
		at: Moment,
		mut had: impl FnMut(ChangeId) -> bool,
	) -> Option<Standing> {
		let Some(reach) = &self.reach else {
			let member = self.owner(key, known)?;
			let (by_ancestors, lowered) = self.direct_role(member, known, at, |giver| !had(giver));
			return Some(Standing {
				member,
				direct: BTreeSet::from([member]),
				keys: BTreeSet::from([*key]),
				records: self.records_of(member, known),
				knowledge: Knowledge::new(),
				by_ancestors,
				lowered,
			});
		};
		let knowledge = reach.knowledge(known, None);
		if reach.revoked(key, &knowledge) {
			return None;
		}
		let groups = reach.groups_in(&knowledge, |change| known.contains(change));
		let routes = reach.routes(&knowledge, &groups);
		let through = &routes.listed;
		// Only the owners of the key and of those that a group lists matter, as a key that
		// the space alone lists is on one record, and joins none.
		let listed = self.listed_among(known);
		let direct: BTreeMap<KeyBytes, BTreeSet<EntityId>> = std::iter::once(key)
			.chain(through.keys())
			.filter_map(|key| {
				listed
					.get(key)
					.map(|owner| (*key, BTreeSet::from([*owner])))
			})
			.collect();
		let joins = |key: &KeyBytes| {
			!reach.revoked(key, &knowledge)
				&& !self
					.revocations
					.iter()
					.any(|(change, revoked)| revoked == key && known.contains(change))
		};
		let person = person_of(key, &direct, through, joins)?;
		let mut records = BTreeSet::from([person.member]);
		let mut by_ancestors = Role::None;
		let mut lowered = Role::None;
		for &record in &person.direct {
			records.extend(self.records_of(record, known));
			let (by, low) = self.direct_role(record, known, at, |giver| !had(giver));
			by_ancestors = by_ancestors.max(by);
			lowered = lowered.max(low);
		}
		let lowerings = reach.lowerings((None, key), &routes, &person.members, &knowledge);
		let unkept: Vec<&Lowering> = lowerings
			.iter()
			.filter(|lowering| !reach.keeps(lowering, |anchor| had(*anchor)))
			.collect();
		let revoked = unkept.iter().any(|lowering| lowering.at.is_none());
		// A person kept out has no path through a group; and one kept out unknowingly, none
		// for what they did then.
		let kept_out = !person.members.is_empty()
			&& !self
				.keeping_out_among(&person.keys, |change| known.contains(change))
				.is_empty();
		let kept_out_unknowing = !person.members.is_empty()
			&& self.kept_out_unknowing(&person.keys, known, |change| !had(change));
		if !kept_out && !person.members.is_empty() {
			let by = routes.best(&person.members, &[]);
			let low = routes.best(&person.members, &unkept);
			for (top, (by, low)) in routes.tops.iter().zip(by.into_iter().zip(low)) {
				let (Some(best), Some(in_group)) = (by, low) else {
					continue;
				};
				let (group_by, group_low) = self.role(top.record, known, |giver| !had(giver));
				let by = group_by.min(best).min(Role::Editor);
				let low = if kept_out_unknowing {
					Role::None
				} else {
					group_low.min(in_group).min(Role::Editor)
				};
				by_ancestors = by_ancestors.max(by);
				lowered = lowered.max(low);
			}
		}
		if revoked {
			lowered = Role::None;
		}
		if let Some(space) = self.space {
			records.extend(key_records(space, &person.keys));
		}
		Some(Standing {
			member: person.member,
			direct: person.direct,
			keys: person.keys,
			records,
			knowledge,
			by_ancestors,
			lowered,
		})
	}

	/// Whether an entity is the record of a member, or of a listed replica or its device,
	/// by the governing changes `known`, counting or not, or, in a space that follows
	/// groups, of a replica that a group change it knows lists, or its device, by what it
	/// knows of the groups, `knowledge`.
	#[must_use]
	pub fn is_any_record(
		&self,
		entity: &EntityId,
		known: &BTreeSet<ChangeId>,
		knowledge: &Knowledge,
	) -> bool {
		self.is_record(entity, known)
			|| self
				.reach
				.as_ref()
				.is_some_and(|reach| reach.is_listed_record(entity, knowledge))
	}

	/// The keys that groups list in the space now, by every group change that its counting
	/// anchors name: those of the groups in it whose records have a role there, but AI
	/// agents' keys and revoked ones. A replica syncs with them.
	#[must_use]
	pub fn listed_through_groups_now(&self) -> BTreeSet<KeyBytes> {
		self.group_members_now().into_keys().collect()
	}

	/// The keys that the groups in the space, and those inside them, list now, each with its
	/// members there, by every group change that its counting anchors name, through the groups
	/// in it whose records have a role there.
	fn group_members_now(&self) -> BTreeMap<KeyBytes, Vec<GroupMember>> {
		let Some(reach) = &self.reach else {
			return BTreeMap::new();
		};
		let knowledge = reach.knowledge(reach.counting(), None);
		let groups: Vec<_> = reach
			.groups_in(&knowledge, |_| true)
			.into_iter()
			.filter(|(_, record, _)| self.role_now(*record).is_some_and(|role| role > Role::None))
			.collect();
		reach.routes(&knowledge, &groups).listed
	}

	/// The members of the groups that the space follows, at any level, whose keys those
	/// groups give a role in the space now, each with the highest role that one of their keys
	/// has now, as [`View::key_role_now`] says, directly or through groups: so that what is
	/// given to a member through a group alone, such as their recovery codes, is given while
	/// they are in the space.
	#[must_use]
	pub fn group_member_roles_now(&self) -> BTreeMap<EntityId, Role> {
		let mut roles: BTreeMap<EntityId, Role> = BTreeMap::new();
		for (key, members) in self.group_members_now() {
			let role = self.key_role_now(&key);
			for member in members {
				let highest = roles.entry(member.member).or_insert(Role::None);
				*highest = (*highest).max(role);
			}
		}
		roles
	}

	/// Each group that the space follows, at any level, that lists a key now, with the key's
	/// member there, but for AI agents' keys.
	#[must_use]
	pub fn group_members_of(&self, key: &KeyBytes) -> Vec<(SpaceId, EntityId)> {
		self.reach
			.as_ref()
			.map_or_default(|reach| reach.members_of_key(key))
	}

	/// For a key that a group the space follows lists, at any level, the group and the key's
	/// member there: of the groups that routes reach now, the first, as a walk level by level
	/// reaches them, whose member has a role there, or else the first group's by ID that lists
	/// it. `None` for a key that no group lists.
	#[must_use]
	pub fn group_member_of(&self, key: &KeyBytes) -> Option<(SpaceId, EntityId)> {
		let reach = self.reach.as_ref()?;
		self.group_members_now()
			.remove(key)
			.unwrap_or_default()
			.iter()
			.find(|member| member.role > Role::None)
			.map(|member| (member.group, member.member))
			.or_else(|| reach.members_of_key(key).first().copied())
	}

	/// The governing changes that the replica can read.
	pub fn facts(&self) -> impl Iterator<Item = &ChangeId> {
		self.ancestors.keys()
	}

	/// Whether a change is a governing change that the replica can read.
	#[must_use]
	pub fn is_fact(&self, change: &ChangeId) -> bool {
		self.ancestors.contains_key(change)
	}

	/// The governing changes that a governing change builds on.
	#[must_use]
	pub fn ancestors_of(&self, change: &ChangeId) -> Option<&BTreeSet<ChangeId>> {
		self.ancestors.get(change).map(Arc::as_ref)
	}

	/// The member that a key belongs to at a change that builds on the governing changes
	/// `known`: the owner that the latest counting listing among them names.
	#[must_use]
	pub fn owner(&self, key: &KeyBytes, known: &BTreeSet<ChangeId>) -> Option<EntityId> {
		self.listings
			.iter()
			.rev()
			.find(|(change, listed, ..)| listed == key && known.contains(change))
			.map(|(_, _, owner, ..)| *owner)
	}

	/// A member's records at a change that builds on the governing changes `known`: the
	/// member's own, and those of the replicas, and their devices, that counting listings
	/// among them list for the member.
	#[must_use]
	pub fn records_of(&self, member: EntityId, known: &BTreeSet<ChangeId>) -> BTreeSet<EntityId> {
		let mut records = BTreeSet::from([member]);
		for (change, _, owner, record, device) in &self.listings {
			if *owner == member && known.contains(change) {
				records.insert(*record);
				records.insert(*device);
			}
		}
		records
	}

	/// Whether an entity is the record of a member, or of a listed replica or its device, by
	/// the counting ones of the governing changes `known`: one that does not count, such as a
	/// viewer's that gives an entry a role, keeps no editor from changing the entry.
	#[must_use]
	pub fn is_record(&self, entity: &EntityId, known: &BTreeSet<ChangeId>) -> bool {
		known.iter().any(|change| {
			self.records
				.get(change)
				.is_some_and(|records| records.contains(entity))
		})
	}

	/// Each member that the counting governing changes give a role, with the role they have
	/// by all of them: the lowest of those that no other of them builds on.
	#[must_use]
	pub fn roles_now(&self) -> BTreeMap<EntityId, Role> {
		let all: BTreeSet<ChangeId> = self.ancestors.keys().copied().collect();
		let members: BTreeSet<EntityId> = self.roles.iter().map(|(_, member, _)| *member).collect();
		members
			.into_iter()
			.map(|member| (member, self.role(member, &all, |_| false).0))
			.collect()
	}

	/// A member's role by all the counting governing changes, if one gives them a role: the
	/// lowest of those that no other of them builds on.
	#[must_use]
	pub fn role_now(&self, member: EntityId) -> Option<Role> {
		if !self.roles.iter().any(|(_, given, _)| *given == member) {
			return None;
		}
		let all: BTreeSet<ChangeId> = self.ancestors.keys().copied().collect();
		Some(self.role(member, &all, |_| false).0)
	}

	/// Whether the space allows AI agents now: whether, of the counting changes that say so,
	/// those that no other of them builds on all allow them.
	#[must_use]
	pub fn allows_ai_agents(&self) -> bool {
		let latest: Vec<bool> = self
			.ai_allowed
			.iter()
			.filter(|(change, _)| {
				!self.ai_allowed.iter().any(|(other, _)| {
					self.ancestors
						.get(other)
						.is_some_and(|ancestors| ancestors.contains(change))
				})
			})
			.map(|(_, allows)| *allows)
			.collect();
		!latest.is_empty() && latest.iter().all(|allows| *allows)
	}

	/// Whether an AI agent's change that builds on the governing changes `known` may count by
	/// whether the space allows AI agents: whether, of the counting changes among them that
	/// say so, those that no other of them builds on all allow them; and that, lowered by the
	/// counting ones that allow none, that it does not build on, and that `concurrent` says do
	/// not build on it either, as a removal sets aside what was done without knowing of it.
	pub fn ai_allowed(
		&self,
		known: &BTreeSet<ChangeId>,
		mut concurrent: impl FnMut(ChangeId) -> bool,
	) -> (bool, bool) {
		let among: Vec<(ChangeId, bool)> = self
			.ai_allowed
			.iter()
			.filter(|(change, _)| known.contains(change))
			.copied()
			.collect();
		let latest: Vec<bool> = among
			.iter()
			.filter(|(change, _)| {
				!among.iter().any(|(other, _)| {
					self.ancestors
						.get(other)
						.is_some_and(|ancestors| ancestors.contains(change))
				})
			})
			.map(|(_, allows)| *allows)
			.collect();
		let by_ancestors = !latest.is_empty() && latest.iter().all(|allows| *allows);
		let mut lowered = by_ancestors;
		for (change, allows) in &self.ai_allowed {
			if lowered && !allows && !known.contains(change) && concurrent(*change) {
				lowered = false;
			}
		}
		(by_ancestors, lowered)
	}

	/// Whether the counting changes that say whether the space allows AI agents differ from
	/// those of `before`.
	#[must_use]
	pub fn ai_allowed_differs(&self, before: &Self) -> bool {
		self.ai_allowed != before.ai_allowed
	}

	/// The member that a key belongs to now: the owner that its latest counting listing, in
	/// the order of the log, names.
	#[must_use]
	pub fn owner_now(&self, key: &KeyBytes) -> Option<EntityId> {
		self.listings
			.iter()
			.rev()
			.find(|(_, listed, ..)| listed == key)
			.map(|(_, _, owner, ..)| *owner)
	}

	/// The counting changes that give a member the role none, of those that give them a role
	/// and that no other of those builds on: that removed them, or by which they left, and
	/// that no later role undid.
	#[must_use]
	pub fn removals_of_member(&self, member: EntityId) -> Vec<ChangeId> {
		let givers: Vec<(ChangeId, Role)> = self
			.roles
			.iter()
			.filter(|(_, given, _)| *given == member)
			.map(|(change, _, role)| (*change, *role))
			.collect();
		self.latest(&givers)
			.filter(|(_, role)| *role == Role::None)
			.map(|(change, _)| change)
			.collect()
	}

	/// Of changes that each say something, those that no other of them builds on.
	fn latest<'s, T: Copy + 's>(
		&'s self,
		sayers: &'s [(ChangeId, T)],
	) -> impl Iterator<Item = (ChangeId, T)> + 's {
		sayers
			.iter()
			.filter(|(change, _)| {
				!sayers.iter().any(|(other, _)| {
					self.ancestors
						.get(other)
						.is_some_and(|ancestors| ancestors.contains(change))
				})
			})
			.copied()
	}

	/// Every role that counting changes give, with the change and the member.
	pub fn all_roles(&self) -> impl Iterator<Item = (ChangeId, EntityId, Role)> + '_ {
		self.roles.iter().copied()
	}

	/// The first anchors of every group change that ends paths through the groups in the
	/// space: a new key is written with only if its making builds on each.
	#[must_use]
	pub fn departure_anchors(&self) -> BTreeSet<ChangeId> {
		let Some(reach) = &self.reach else {
			return BTreeSet::new();
		};
		reach
			.departures()
			.iter()
			.flat_map(|departure| reach.first_anchors(&departure.group, &departure.change))
			.collect()
	}

	/// For a key that a group in the space lists, at any level, by what its counting anchors
	/// name, and that has no path in the space now: what ended its paths, the first anchors of
	/// the group changes that removed its member, took a group on its paths out of the group
	/// it was in, revoked it or withdrew a group on its paths, and the space's own changes
	/// that took its groups out. Empty for any other key.
	#[must_use]
	pub fn group_removals_of(&self, key: &KeyBytes) -> Vec<ChangeId> {
		let Some(reach) = &self.reach else {
			return Vec::new();
		};
		let members = reach.members_of_key(key);
		if members.is_empty() {
			return Vec::new();
		}
		let all: BTreeSet<ChangeId> = self.ancestors.keys().copied().collect();
		let standing = self.standing(key, &all, NOW, |_| true);
		if standing
			.as_ref()
			.is_some_and(|standing| standing.by_ancestors > Role::None)
		{
			return Vec::new();
		}
		let passes = reach.passes_to(members.iter().map(|(group, _)| *group));
		let mut removals = BTreeSet::new();
		for departure in reach.departures() {
			let ends = match departure.ends {
				Ends::Member(member) => {
					members.contains(&(departure.group, member))
						|| passes.records.contains(&(departure.group, member))
				}
				Ends::Key(revoked) => revoked == *key,
				Ends::Withdrawal(from) => passes.joinings.contains(&(departure.group, from)),
			};
			if ends {
				removals.extend(reach.first_anchors(&departure.group, &departure.change));
			}
		}
		// Keeping the person out ends their paths too.
		if let Some(standing) = &standing {
			removals.extend(self.keeping_out_among(&standing.keys, |_| true));
		}
		for group in &passes.tops {
			for record in reach.records_of_group(group) {
				if self.role_now(record) == Some(Role::None) {
					removals.extend(self.removals_of_member(record));
				}
			}
		}
		removals.into_iter().collect()
	}

	/// The counting changes that give anyone the role none.
	pub fn all_removals(&self) -> impl Iterator<Item = ChangeId> + '_ {
		self.roles
			.iter()
			.filter(|(_, _, role)| *role == Role::None)
			.map(|(change, ..)| *change)
	}

	/// The counting changes that say that the space allows no AI agents.
	pub fn disallowing(&self) -> impl Iterator<Item = ChangeId> + '_ {
		self.ai_allowed
			.iter()
			.filter(|(_, allows)| !allows)
			.map(|(change, _)| *change)
	}

	/// The counting changes that say that the space allows no AI agents, of those that say
	/// whether it does and that no other of those builds on: those by which it allows none
	/// now.
	#[must_use]
	pub fn disallowing_now(&self) -> Vec<ChangeId> {
		self.latest(&self.ai_allowed)
			.filter(|(_, allows)| !allows)
			.map(|(change, _)| change)
			.collect()
	}

	/// The choices of `key` that counting changes state, each with its change.
	fn choices_of<'s>(
		&'s self,
		key: &'s KeyBytes,
	) -> impl Iterator<Item = (ChangeId, u64, bool)> + 's {
		self.choices
			.iter()
			.filter(move |(_, chooser, ..)| chooser == key)
			.map(|(change, _, number, holds)| (*change, *number, *holds))
	}

	/// Whether the device whose key is `key` holds the space now: whether, of its choices
	/// that counting changes state, the one with the highest number, a drop winning a tie,
	/// holds it, or none states one
	/// ([technical design](https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#1310-devices-that-choose-their-spaces)).
	#[must_use]
	pub fn holds_now(&self, key: &KeyBytes) -> bool {
		self.standing_choice(key).is_none_or(|(_, holds)| holds)
	}

	/// The choice of the device whose key is `key` that stands, of those that counting
	/// changes state: its number and whether it holds the space; none if none states one.
	#[must_use]
	pub fn standing_choice(&self, key: &KeyBytes) -> Option<(u64, bool)> {
		standing(
			self.choices_of(key)
				.map(|(_, number, holds)| (number, holds)),
		)
	}

	/// While the device whose key is `key` does not hold the space, the counting changes that
	/// state its choice that stands, by which it dropped the space; empty while it holds it.
	/// Ordered by ID.
	#[must_use]
	pub fn drops_of(&self, key: &KeyBytes) -> Vec<ChangeId> {
		let Some((number, false)) = self.standing_choice(key) else {
			return Vec::new();
		};
		let drops: BTreeSet<ChangeId> = self
			.choices_of(key)
			.filter(|(_, stated, holds)| *stated == number && !holds)
			.map(|(change, ..)| change)
			.collect();
		drops.into_iter().collect()
	}

	/// Every counting change that states a device's choice not to hold the space.
	pub fn all_drops(&self) -> impl Iterator<Item = ChangeId> + '_ {
		self.choices
			.iter()
			.filter(|(.., holds)| !holds)
			.map(|(change, ..)| *change)
	}

	/// Whether a change by the device whose key is `key`, which builds on the governing
	/// changes `known`, may count by the device's choices: whether, of those that counting
	/// changes among `known` state, the one that stands holds the space, or none does; and
	/// that, lowered by any counting choice not to hold it that outranks that one, is not
	/// among `known`, and that `concurrent` says does not build on the change either, as a
	/// removal sets aside what was done without knowing of it.
	pub fn holds(
		&self,
		key: &KeyBytes,
		known: &BTreeSet<ChangeId>,
		mut concurrent: impl FnMut(ChangeId) -> bool,
	) -> (bool, bool) {
		let stood = standing(
			self.choices_of(key)
				.filter(|(change, ..)| known.contains(change))
				.map(|(_, number, holds)| (number, holds)),
		);
		let by_ancestors = stood.is_none_or(|(_, holds)| holds);
		let mut lowered = by_ancestors;
		for (change, number, holds) in self.choices_of(key) {
			if lowered
				&& !holds
				&& !known.contains(&change)
				&& outranks((number, holds), stood)
				&& concurrent(change)
			{
				lowered = false;
			}
		}
		(by_ancestors, lowered)
	}

	/// Whether the roles that counting changes give, what they say of keeping people out, or
	/// what claims give, differ from those of `before`.
	#[must_use]
	pub fn roles_differ(&self, before: &Self) -> bool {
		let summaries =
			|view: &Self| -> Vec<_> { view.claims.iter().map(ClaimEffect::summary).collect() };
		self.roles != before.roles
			|| self.keep_outs != before.keep_outs
			|| summaries(self) != summaries(before)
	}

	/// The counting changes that name records of members, by which others may not change them,
	/// that name none in `before`, and those that name some there and none here: what they
	/// need of a member's role to change may differ for the changes that build on these.
	pub fn naming_records_unlike(&self, before: &Self) -> impl Iterator<Item = ChangeId> {
		let named: BTreeSet<ChangeId> = self.records.keys().copied().collect();
		let named_before = before.records.keys().copied().collect();
		named
			.symmetric_difference(&named_before)
			.copied()
			.collect::<Vec<_>>()
			.into_iter()
	}

	/// Whether a listing that counted in `before` counts no longer.
	#[must_use]
	pub fn lost_listings(&self, before: &Self) -> bool {
		before
			.listings
			.iter()
			.any(|listing| !self.listings.contains(listing))
	}

	/// A member's role at a change that builds on the governing changes `known`: what the
	/// counting ones among them give, and that lowered by the counting ones that give the
	/// member a role, that it does not build on, and that `concurrent` says do not build on
	/// it either.
	pub fn role(
		&self,
		member: EntityId,
		known: &BTreeSet<ChangeId>,
		mut concurrent: impl FnMut(ChangeId) -> bool,
	) -> (Role, Role) {
		let givers: Vec<(ChangeId, Role)> = self
			.roles
			.iter()
			.filter(|(change, given, _)| *given == member && known.contains(change))
			.map(|(change, _, role)| (*change, *role))
			.collect();
		let by_ancestors = givers
			.iter()
			.filter(|(giver, _)| {
				!givers.iter().any(|(other, _)| {
					self.ancestors
						.get(other)
						.is_some_and(|ancestors| ancestors.contains(giver))
				})
			})
			.map(|(_, role)| *role)
			.min()
			.unwrap_or(Role::None);
		let mut lowered = by_ancestors;
		for (change, given, role) in &self.roles {
			if *given == member && *role < lowered && !known.contains(change) && concurrent(*change)
			{
				lowered = *role;
			}
		}
		(by_ancestors, lowered)
	}

	/// The keys whose changes may count less than before: those of members whose roles
	/// changed, and those whose listings did.
	#[must_use]
	pub fn losing(&self, before: &Self) -> BTreeSet<KeyBytes> {
		let roles_of = |view: &Self, member: EntityId| -> Vec<(ChangeId, Role)> {
			view.roles
				.iter()
				.filter(|(_, given, _)| *given == member)
				.map(|(change, _, role)| (*change, *role))
				.collect()
		};
		let mut members: BTreeSet<EntityId> = BTreeSet::new();
		for (_, member, _) in self.roles.iter().chain(&before.roles) {
			if roles_of(self, *member) != roles_of(before, *member) {
				members.insert(*member);
			}
		}
		// Those whose claims give otherwise.
		let summaries =
			|view: &Self| -> Vec<_> { view.claims.iter().map(ClaimEffect::summary).collect() };
		let (now, then) = (summaries(self), summaries(before));
		for summary in now.iter().chain(&then) {
			if !now.contains(summary) || !then.contains(summary) {
				members.insert(summary.1);
			}
		}
		let mut losing = BTreeSet::new();
		for listing in self.listings.iter().chain(&before.listings) {
			let (_, key, owner, ..) = listing;
			if members.contains(owner)
				|| !self.listings.contains(listing)
				|| !before.listings.contains(listing)
			{
				losing.insert(*key);
			}
		}
		// Those whose choices of the space counting changes state otherwise.
		for choice in self.choices.iter().chain(&before.choices) {
			if !self.choices.contains(choice) || !before.choices.contains(choice) {
				losing.insert(choice.1);
			}
		}
		losing
	}
}

/// Of a key's choices of a space, each its number and whether it holds the space, the one
/// that stands: the one with the highest number, a drop winning a tie.
fn standing(choices: impl IntoIterator<Item = (u64, bool)>) -> Option<(u64, bool)> {
	choices
		.into_iter()
		.max_by_key(|(number, holds)| (*number, !*holds))
}

/// Whether a choice outranks the one that stands, `None` for none: by its number, a drop
/// winning a tie.
fn outranks((number, holds): (u64, bool), standing: Option<(u64, bool)>) -> bool {
	standing.is_none_or(|(stood, stood_holds)| (number, !holds) > (stood, !stood_holds))
}

/// The records in a space, derived from the space and each of `keys`, that keep a person out
/// through groups.
fn keep_out_records(space: SpaceId, keys: &BTreeSet<KeyBytes>) -> BTreeSet<EntityId> {
	keys.iter()
		.map(|key| crate::replica_record(space, KeyId::from_bytes(*key)))
		.collect()
}

/// When a change was made, and whether it purges anything: what a claim to the admin role
/// gives depends on both.
pub(super) type Moment = (Timestamp, bool);

/// The moment for what holds by the records alone, which purges nothing: before any claim to
/// the admin role takes effect, so that no claim keeps a member who was removed.
pub(super) const NOW: Moment = (Timestamp::new(0, 0), false);
