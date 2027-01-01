//! The people, keys and governing changes of the small cases, and the engine's answer to one.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::convert::Infallible;
use std::fmt;

use nibkeep_base::{ChangeId, EntityId, Hash, SpaceId, StatementId};
use nibkeep_crypto::{DecryptionKey, EncryptionKey, KeyId, RecoveryCode, SigningKey};
use nibkeep_governance::rules::{Fact, Header, decide};
use nibkeep_governance::{
	Anchor, Choice, Followed, GroupRef, Joining, Listing, RecoveryListing, RecoveryStatement, Role,
	agree_to_join, anchor, encryption_key_text, list_by_recovery_code, recovery_record,
	replica_record, revoke_recovery_code, state_recovery_code, withdraw_from,
};
use nibkeep_model::{FieldName, Operation, Statement, Value, fields};
use nibkeep_testkit::TestRng;
use nibkeep_time::Timestamp;

use super::groups::GroupAct;

/// Some of the changes of a case, by their places in it: change `i` is in it if bit `i` is set.
pub(super) type Set = u32;

pub(super) fn holds(set: Set, at: usize) -> bool {
	set & (1 << at) != 0
}

pub(super) fn each(set: Set) -> impl DoubleEndedIterator<Item = usize> {
	(0..Set::BITS as usize).filter(move |&at| holds(set, at))
}

/// A person, by their record in the space.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(super) enum Person {
	Founder,
	Partner,
	Sister,
}

pub(super) const PEOPLE: [Person; 3] = [Person::Founder, Person::Partner, Person::Sister];

/// A key: a device's of one of the people, or an AI agent's of the founder's.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(super) enum Key {
	/// The founder's two devices, of which the first founds the space.
	Desktop,
	Laptop,
	/// The partner's two.
	Partners,
	PartnersNew,
	/// The sister's two.
	Sisters,
	SistersNew,
	/// The AI agent's.
	Agent,
}

pub(super) const KEYS: usize = 7;

impl Key {
	/// Whose it is.
	pub(super) fn owner(self) -> Person {
		match self {
			Self::Desktop | Self::Laptop | Self::Agent => Person::Founder,
			Self::Partners | Self::PartnersNew => Person::Partner,
			Self::Sisters | Self::SistersNew => Person::Sister,
		}
	}
}

/// What a governing change of a case does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(super) enum Act {
	/// Founds the space: lists its author, and makes the founder an admin in one with members.
	Found {
		members: bool,
	},
	/// Makes a person a member with a role, and lists their first device.
	Invite(Key, Role),
	/// Lists a key for a person, with the listing that the key itself signed for them.
	List(Key, Person),
	/// The same with the person's user ID beside it, as an invitation has it.
	ListAsNew(Key, Person),
	Revoke(Key),
	Give(Person, Role),
	/// Passes a space key on, which every member may, and which governs nothing else.
	Pass,
	/// Says whether the space allows AI agents.
	AllowAgents(bool),
	/// Names a person's recovery code, and revokes it.
	NameCode(Person),
	RevokeCode(Person),
	/// Lists its author for a person by that person's recovery code.
	ListByCode(Person),
	/// Claims the admin role on a person's record.
	Claim(Person),
	/// Rejects the claim that the change at this place made, and takes back its statement.
	Reject(usize),
	Withdraw(usize, Person),
	/// States a device's choice of the space, by its number and whether it holds the space.
	Choose(Key, u64, bool),
	/// Does something about the group in the space.
	Group(GroupAct),
}

/// A governing change of a case: its author, what it does, and the changes it builds on.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Change {
	pub(super) author: Key,
	pub(super) act: Act,
	pub(super) below: Set,
}

/// Governing changes in the order of their timestamps, each [`Case::step`] milliseconds after
/// the one before.
#[derive(Clone)]
pub(super) struct Case {
	pub(super) step: u64,
	pub(super) changes: Vec<Change>,
}

impl Case {
	pub(super) fn all(&self) -> Set {
		(1 << self.changes.len()) - 1
	}

	pub(super) fn time(&self, at: usize) -> u64 {
		time_of(at, self.step)
	}

	pub(super) fn builds_on(&self, at: usize, earlier: usize) -> bool {
		holds(self.changes[at].below, earlier)
	}

	/// Whether neither of two changes builds on the other.
	pub(super) fn apart(&self, a: usize, b: usize) -> bool {
		a != b && !self.builds_on(a, b) && !self.builds_on(b, a)
	}

	pub(super) fn members(&self) -> bool {
		self.changes[0].act == Act::Found { members: true }
	}
}

impl fmt::Debug for Case {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		for (at, change) in self.changes.iter().enumerate() {
			let below: Vec<usize> = each(change.below).collect();
			writeln!(
				f,
				"  {at}: {:?} {:?}, builds on {below:?}",
				change.author, change.act
			)?;
		}
		Ok(())
	}
}

/// Where a change is: in the space, or in the group that is in it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Place {
	Space,
	Group,
}

/// The IDs and keys behind the cases.
pub(super) struct World {
	space: SpaceId,
	group: SpaceId,
	/// The group's record in the space.
	group_record: EntityId,
	keys: Vec<(SigningKey, EncryptionKey)>,
	/// The people's records in the space, and in the group.
	people: [Vec<EntityId>; 2],
	codes: Vec<RecoveryCode>,
	/// What each change says, by its place, author and act, as its signatures take long to check.
	facts: HashMap<(Place, usize, Key, Act, u64), Fact>,
	/// Which of the group's changes count, by those that are there.
	of_group: HashMap<Set, Set>,
	/// What the space follows of the group, by the changes that are there.
	following: HashMap<Set, BTreeMap<SpaceId, Followed>>,
}

/// A change's header, for reading what its payload says.
struct Head {
	id: ChangeId,
	author: KeyId,
	at: Timestamp,
	root: bool,
	space: SpaceId,
}

impl Header for Head {
	fn id(&self) -> ChangeId {
		self.id
	}
	fn author(&self) -> KeyId {
		self.author
	}
	fn timestamp(&self) -> Timestamp {
		self.at
	}
	fn is_root(&self) -> bool {
		self.root
	}
	fn space(&self) -> SpaceId {
		self.space
	}
	fn purges_or_seals(&self) -> bool {
		false
	}
}

/// When the change at a place among others was made, with `step` milliseconds between them.
fn time_of(at: usize, step: u64) -> u64 {
	1_000_000 + step * at as u64
}

/// The ID of a change of the space or the group, by when it comes there.
fn change_id(place: Place, at: usize) -> ChangeId {
	let name = format!("{place:?} {at}");
	ChangeId::from_hash(Hash::of(name.as_bytes()))
}

/// The ID of the statement by which a change of the space claims the admin role.
fn claim_id(at: usize) -> StatementId {
	TestRng::new(&format!("the claim of change {at}")).statement_id()
}

/// The ID of the statement that adds the group to the space.
fn addition_id() -> StatementId {
	TestRng::new("the addition").statement_id()
}

/// The facts that each of some changes of a case builds on, by index.
fn ancestry(case: &Case, places: &[usize]) -> Vec<BTreeSet<usize>> {
	(places.iter())
		.map(|&at| {
			(places.iter().enumerate())
				.filter(|&(_, &earlier)| case.builds_on(at, earlier))
				.map(|(index, _)| index)
				.collect()
		})
		.collect()
}

impl World {
	pub(super) fn new() -> Self {
		let mut rng = TestRng::new("small cases");
		let mut people = || PEOPLE.iter().map(|_| rng.entity_id()).collect();
		let people = [people(), people()];
		Self {
			space: rng.space_id(),
			group: rng.space_id(),
			group_record: rng.entity_id(),
			people,
			keys: (0..KEYS)
				.map(|_| {
					let signing = rng.signing_key();
					(signing, DecryptionKey::generate(&mut rng).encryption_key())
				})
				.collect(),
			codes: PEOPLE
				.iter()
				.map(|_| RecoveryCode::generate(&mut rng))
				.collect(),
			facts: HashMap::new(),
			of_group: HashMap::new(),
			following: HashMap::new(),
		}
	}

	/// Which changes of a case count, by the engine, where only those in `held` are there.
	pub(super) fn decide(&mut self, case: &Case, held: Set) -> Set {
		self.decide_at(Place::Space, case, held, None)
	}

	/// The same in a space with a group in it, of whose changes only those in `of_group` are
	/// there.
	pub(super) fn decide_with(
		&mut self,
		(case, held): (&Case, Set),
		(group, of_group): (&Case, Set),
	) -> Set {
		let following = self.following.remove(&of_group).unwrap_or_else(|| {
			let places: Vec<usize> = each(of_group & group.all()).collect();
			let facts = (places.iter())
				.map(|&at| self.fact(Place::Group, group, at).clone())
				.collect();
			let followed = Followed::new(self.group, facts, ancestry(group, &places));
			BTreeMap::from([(self.group, followed)])
		});
		let counting = self.decide_at(Place::Space, case, held, Some(&following));
		self.following.insert(of_group, following);
		counting
	}

	/// Which of the group's changes count, by the group's own rules, where only those in
	/// `held` are there.
	pub(super) fn decide_group(&mut self, group: &Case, held: Set) -> Set {
		if let Some(&counting) = self.of_group.get(&held) {
			return counting;
		}
		let counting = self.decide_at(Place::Group, group, held, None);
		self.of_group.insert(held, counting);
		counting
	}

	/// Which of some changes, made `step` milliseconds apart, count, by their places, where each
	/// knows those that `below` says of it: for more of them than a [`Set`] holds.
	pub(super) fn decide_many(
		&mut self,
		(changes, step): (&[(Key, Act)], u64),
		below: &[BTreeSet<usize>],
	) -> BTreeSet<usize> {
		let facts: Vec<Fact> = (changes.iter().enumerate())
			.map(|(at, &(author, act))| self.make_fact(Place::Space, at, (author, act), step))
			.collect();
		self.decide_facts(&facts, below)
	}

	/// The facts of a space where a viewer, as often as `rings` says, lists three new devices, each
	/// of which then revokes the next, knowing nothing that another revoked; with what each knows.
	pub(super) fn rings(&mut self, rings: usize) -> (Vec<Fact>, Vec<BTreeSet<usize>>) {
		const DEVICES: [Key; 3] = [Key::PartnersNew, Key::Laptop, Key::SistersNew];
		const STEP: u64 = 1_000;
		let mut rng = TestRng::new("rings");
		let mut facts = Vec::new();
		let mut below = Vec::new();
		// What a viewer's devices know: who is in the space, and which devices are listed.
		let mut listed = BTreeSet::new();
		let mut add = |fact: Fact, listed: &BTreeSet<usize>| {
			facts.push(fact);
			below.push(listed.clone());
		};
		let begins = [
			(Key::Desktop, Act::Found { members: true }),
			(Key::Desktop, Act::Invite(Key::Partners, Role::Viewer)),
		];
		for (at, change) in begins.into_iter().enumerate() {
			add(self.make_fact(Place::Space, at, change, STEP), &listed);
			listed.insert(at);
		}
		for first in (0..rings).map(|ring| begins.len() + 2 * DEVICES.len() * ring) {
			for key in DEVICES {
				let encryption = DecryptionKey::generate(&mut rng).encryption_key();
				self.keys[key as usize] = (rng.signing_key(), encryption);
			}
			for (at, key) in (first..).zip(DEVICES) {
				let lists = (Key::Partners, Act::List(key, Person::Partner));
				add(self.make_fact(Place::Space, at, lists, STEP), &listed);
				listed.insert(at);
			}
			for (place, key) in DEVICES.into_iter().enumerate() {
				let at = first + DEVICES.len() + place;
				let next = DEVICES[(place + 1) % DEVICES.len()];
				let revokes = (key, Act::Revoke(next));
				add(self.make_fact(Place::Space, at, revokes, STEP), &listed);
			}
		}
		(facts, below)
	}

	/// Which of some facts of the space count, by their places, where each knows those that
	/// `below` says of it.
	pub(super) fn decide_facts(
		&self,
		facts: &[Fact],
		below: &[BTreeSet<usize>],
	) -> BTreeSet<usize> {
		let of_id: BTreeMap<ChangeId, usize> = (0..facts.len())
			.map(|at| (change_id(Place::Space, at), at))
			.collect();
		let Ok(counting) =
			decide::<Infallible>(facts, Some(below), (self.space, None), |earlier, of| {
				let (earlier, of) = (of_id[&earlier], of_id[&of]);
				Ok(earlier == of || below[of].contains(&earlier))
			});
		counting.iter().map(|id| of_id[id]).collect()
	}

	fn decide_at(
		&mut self,
		place: Place,
		case: &Case,
		held: Set,
		following: Option<&BTreeMap<SpaceId, Followed>>,
	) -> Set {
		let places: Vec<usize> = each(held & case.all()).collect();
		let facts: Vec<Fact> = places
			.iter()
			.map(|&at| self.fact(place, case, at).clone())
			.collect();
		let ancestors = ancestry(case, &places);
		let of_id: BTreeMap<ChangeId, usize> = (places.iter())
			.map(|&at| (change_id(place, at), at))
			.collect();
		let Ok(counting) = decide::<Infallible>(
			&facts,
			case.members().then_some(ancestors.as_slice()),
			(self.space_at(place), following),
			|earlier, of| {
				Ok(earlier == of
					|| (of_id.get(&of).zip(of_id.get(&earlier)))
						.is_some_and(|(&of, &earlier)| case.builds_on(of, earlier)))
			},
		);
		counting.iter().fold(0, |set, id| set | (1 << of_id[id]))
	}

	fn space_at(&self, place: Place) -> SpaceId {
		match place {
			Place::Space => self.space,
			Place::Group => self.group,
		}
	}

	fn fact(&mut self, place: Place, case: &Case, at: usize) -> &Fact {
		let Change { author, act, .. } = case.changes[at];
		let known = (place, at, author, act, case.step);
		if !self.facts.contains_key(&known) {
			let fact = self.make_fact(place, at, (author, act), case.step);
			self.facts.insert(known, fact);
		}
		&self.facts[&known]
	}

	/// What the change at a place among others says, with `step` milliseconds between them.
	fn make_fact(&self, place: Place, at: usize, (author, act): (Key, Act), step: u64) -> Fact {
		let head = Head {
			id: change_id(place, at),
			author: self.keys[author as usize].0.id(),
			at: Timestamp::new(time_of(at, step), 0),
			root: at == 0,
			space: self.space_at(place),
		};
		let mut fact = Fact::read(&head, &self.operations(place, at, author, act));
		fact.keep_signed();
		fact
	}

	fn record(&self, place: Place, person: Person) -> EntityId {
		self.people[place as usize][person as usize]
	}

	#[expect(clippy::too_many_lines, reason = "one arm for each act")]
	fn operations(&self, place: Place, at: usize, author: Key, act: Act) -> Vec<Operation> {
		let space = self.space_at(place);
		let mut rng = TestRng::new(&format!("{place:?} {at} {author:?} {act:?}"));
		let mut assert = |entity: EntityId, field: FieldName, value: Value| {
			Operation::assert(Statement::new(rng.statement_id(), entity, field, value))
		};
		let role = |role: Role| Value::Text(role.as_text().to_owned());
		match act {
			Act::Found { members } => {
				let mut operations = Vec::new();
				if members {
					let record = self.record(place, author.owner());
					operations.push(assert(record, fields::USER_ID, user(author.owner())));
					operations.push(assert(record, fields::ROLE, role(Role::Admin)));
				}
				operations.extend(self.listing(place, (author, author.owner()), assert));
				operations
			}
			Act::Invite(key, given) => {
				let record = self.record(place, key.owner());
				let mut operations = vec![
					assert(record, fields::USER_ID, user(key.owner())),
					assert(record, fields::ROLE, role(given)),
				];
				operations.extend(self.listing(place, (key, key.owner()), assert));
				operations
			}
			Act::List(key, owner) => self.listing(place, (key, owner), assert),
			Act::ListAsNew(key, owner) => {
				let mut operations = vec![assert(
					self.record(place, owner),
					fields::USER_ID,
					user(owner),
				)];
				operations.extend(self.listing(place, (key, owner), assert));
				operations
			}
			Act::Revoke(key) => {
				let revoked = self.keys[key as usize].0.verifying_key();
				let record = replica_record(space, &revoked);
				vec![assert(
					record,
					fields::REVOKED,
					Value::Text(revoked.to_text()),
				)]
			}
			Act::Give(person, given) => {
				vec![assert(
					self.record(place, person),
					fields::ROLE,
					role(given),
				)]
			}
			Act::Pass => {
				let record = replica_record(space, self.keys[author as usize].0.id());
				vec![assert(
					record,
					fields::SPACE_KEY,
					Value::Text("a key".to_owned()),
				)]
			}
			Act::AllowAgents(allows) => {
				let space = EntityId::from_bytes(*space.as_bytes());
				vec![assert(space, fields::AI_AGENTS, Value::Boolean(allows))]
			}
			Act::NameCode(person) => {
				let code = &self.codes[person as usize];
				let maker = self.keys[author as usize].0.id();
				let stated = RecoveryStatement::sign(code, self.record(place, person), maker);
				vec![state_recovery_code(space, &stated, &mut rng)]
			}
			Act::RevokeCode(person) => {
				let key = self.codes[person as usize].signing_key().verifying_key();
				let record = recovery_record(space, self.record(place, person), &key);
				vec![revoke_recovery_code(record, &key, &mut rng)]
			}
			Act::ListByCode(person) => {
				let mut operations = self.listing(place, (author, person), assert);
				let (signing, encryption) = &self.keys[author as usize];
				let record = replica_record(space, signing.id());
				let listing = RecoveryListing::sign(
					&self.codes[person as usize],
					(space, record, self.record(place, person)),
					signing.verifying_key(),
					encryption,
				);
				operations.push(list_by_recovery_code(&listing, &mut rng));
				operations
			}
			Act::Claim(person) => vec![Operation::assert(Statement::new(
				claim_id(at),
				self.record(place, person),
				fields::CLAIM,
				Value::Boolean(true),
			))],
			Act::Reject(claim) => {
				let record = replica_record(space, self.keys[author as usize].0.id());
				vec![assert(
					record,
					fields::REJECTED,
					Value::Text(change_id(place, claim).to_string()),
				)]
			}
			Act::Withdraw(claim, person) => {
				vec![Operation::retract(
					self.record(place, person),
					[claim_id(claim)],
				)]
			}
			Act::Choose(key, number, chosen) => {
				let choice = Choice::sign(&self.keys[key as usize].0, space, number, chosen);
				vec![assert(
					choice.record,
					fields::SPACE_CHOICE,
					Value::Text(choice.to_text()),
				)]
			}
			Act::Group(group) => self.about_group(group, &mut rng),
		}
	}

	fn about_group(&self, act: GroupAct, rng: &mut TestRng) -> Vec<Operation> {
		let joining = Joining {
			space: self.space,
			root: change_id(Place::Space, 0),
			addition: addition_id(),
		};
		let of_group = EntityId::from_bytes(*self.group.as_bytes());
		let mut assert = |entity: EntityId, field: FieldName, value: Value| {
			Operation::assert(Statement::new(rng.statement_id(), entity, field, value))
		};
		let role = |role: Role| Value::Text(role.as_text().to_owned());
		match act {
			GroupAct::Add(given) => {
				let group = GroupRef {
					group: self.group,
					root: change_id(Place::Group, 0),
					key: Hash::of(b"the group's first key"),
				};
				vec![
					Operation::assert(Statement::new(
						addition_id(),
						self.group_record,
						fields::GROUP,
						Value::Text(group.to_text()),
					)),
					assert(self.group_record, fields::ROLE, role(given)),
				]
			}
			GroupAct::Give(given) => vec![assert(self.group_record, fields::ROLE, role(given))],
			GroupAct::Anchor(last) => {
				let named = Anchor {
					group: self.group,
					changes: vec![change_id(Place::Group, last)],
				};
				anchor(self.group_record, &named, None, rng)
			}
			GroupAct::KeepOut(key, out) => {
				let record = replica_record(self.space, self.keys[key as usize].0.id());
				vec![assert(record, fields::KEPT_OUT, Value::Boolean(out))]
			}
			GroupAct::MakeFor(key, person) => {
				let key = self.keys[key as usize].0.verifying_key();
				vec![assert(
					self.record(Place::Space, person),
					fields::MADE_FOR,
					Value::Text(key.to_text()),
				)]
			}
			GroupAct::Agree => vec![agree_to_join(of_group, &joining, rng)],
			GroupAct::Withdraw => vec![withdraw_from(of_group, &joining, rng)],
		}
	}

	/// The operations that list a key for a person, with the listing that the key signed.
	fn listing(
		&self,
		place: Place,
		(key, owner): (Key, Person),
		mut assert: impl FnMut(EntityId, FieldName, Value) -> Operation,
	) -> Vec<Operation> {
		let (signing, encryption) = &self.keys[key as usize];
		let agent = key == Key::Agent;
		let owner = self.record(place, owner);
		let listing = Listing::sign(signing, encryption, self.space_at(place), (owner, agent));
		let record = listing.record;
		let mut operations = vec![
			assert(
				record,
				fields::SIGNING_KEY,
				Value::Text(signing.verifying_key().to_text()),
			),
			assert(record, fields::OWNER, Value::Reference(owner)),
			assert(
				record,
				fields::ENCRYPTION_KEY,
				Value::Text(encryption_key_text(encryption)),
			),
			assert(record, fields::LISTING, Value::Text(listing.to_text())),
		];
		if agent {
			operations.push(assert(record, fields::AI_AGENT, Value::Boolean(true)));
		}
		operations
	}
}

/// The user ID of a person.
fn user(person: Person) -> Value {
	Value::Text(format!("{person:?}"))
}
