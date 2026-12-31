//! What everyone wrote in a space, and what follows from it by the rules: worked out here
//! apart from the engine, and more simply, as there are few changes and few people.
//!
//! The engine alone says which changes count on a device ([`Seen`]). [`Judge`] holds that
//! against what a change needs to count, and works out from the changes that do count which
//! roles the people have and which values the notes hold.

use std::collections::{BTreeMap, BTreeSet};

use nibkeep_base::cbor;
use nibkeep_base::{EntityId, Hash, SpaceId, StatementId};
use nibkeep_crypto::{KeyId, VerifyingKey};
use nibkeep_governance::{Anchor, Role, device_record, replica_record};
use nibkeep_log::{
	Change, ChangeId, Kind, Parcel, Payload, Purges, Restores, SpaceKeys, WrappedKey,
};
use nibkeep_model::{FieldName, Operation, Statement, Value, fields};
use nibkeep_time::Timestamp;

/// A set of changes, by their places in a [`Story`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Places(Vec<u64>);

impl Places {
	pub(super) fn insert(&mut self, place: usize) {
		if self.0.len() <= place / 64 {
			self.0.resize(place / 64 + 1, 0);
		}
		self.0[place / 64] |= 1 << (place % 64);
	}

	pub(super) fn contains(&self, place: usize) -> bool {
		(self.0.get(place / 64)).is_some_and(|word| word >> (place % 64) & 1 == 1)
	}

	fn add_all(&mut self, others: &Self) {
		if self.0.len() < others.0.len() {
			self.0.resize(others.0.len(), 0);
		}
		for (word, other) in self.0.iter_mut().zip(&others.0) {
			*word |= other;
		}
	}
}

/// A change, as those who hold the space's keys and its secrets read it.
#[derive(Debug)]
pub(super) struct Fact {
	pub(super) id: ChangeId,
	pub(super) author: KeyId,
	pub(super) governs: bool,
	pub(super) at: Timestamp,
	pub(super) epoch: u64,
	/// The changes that it builds on, directly or not.
	pub(super) before: Places,
	/// What it holds, or `None` if it adds nothing: nobody can read it, or it is not what a
	/// change of its kind may hold.
	pub(super) payload: Option<Payload>,
	pub(super) seals: BTreeSet<StatementId>,
	pub(super) purges: Purges,
	pub(super) restores: Restores,
	/// What the infected device made it for, if it made it.
	pub(super) forged: Option<String>,
}

impl Fact {
	/// The anchors that it states.
	pub(super) fn anchors(&self) -> impl Iterator<Item = Anchor> + '_ {
		asserted(self.payload.iter().flat_map(|payload| &payload.operations))
			.filter(|said| self.governs && said.field == fields::ANCHOR)
			.filter_map(|said| text(&said.value).and_then(Anchor::from_text))
	}
}

/// Whose a key is in the space.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Holder {
	/// Their record: in the space itself, or in the group that they are in it through.
	pub(super) record: EntityId,
	pub(super) through_group: bool,
	/// Whether the key is an AI agent's.
	pub(super) agent: bool,
	/// The change that lists it, if it is one that the infected device made up.
	pub(super) listed_by: Option<ChangeId>,
	/// Whether that change lists it as the rules want it: with the key's own listing.
	pub(super) listed_truly: bool,
}

/// A secret statement, as whoever wrote it knows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Secret {
	pub(super) id: StatementId,
	/// The change that seals it.
	pub(super) sealed_in: ChangeId,
	pub(super) entity: EntityId,
	pub(super) field: FieldName,
	pub(super) value: Value,
	/// The secrets key that opens it, by its number and its hash, where the infected device
	/// sealed it: one that it made up opens it for nobody else.
	pub(super) sealed_to: Option<(u64, Hash)>,
	/// The key that opens it, wrapped, where the infected device sealed it.
	pub(super) wrapped: Option<WrappedKey>,
}

/// The changes of a space, each after those it builds on.
pub(super) struct Story {
	pub(super) space: SpaceId,
	pub(super) facts: Vec<Fact>,
	places: BTreeMap<ChangeId, usize>,
	/// The changes that nobody held the key of when they were added.
	unread: Vec<(usize, Parcel)>,
	/// Whose the keys are that sign changes in it.
	pub(super) holders: BTreeMap<KeyId, Holder>,
	/// The records of the people in it, the groups' too.
	pub(super) people: BTreeSet<EntityId>,
	/// The record of the group that is in it, if one is.
	pub(super) group_record: Option<EntityId>,
	/// The secret statements that anyone wrote.
	pub(super) secrets: Vec<Secret>,
	/// The changes of the group in it by which Ada's laptop ended the infected device's
	/// person there, with everything that builds on them there.
	pub(super) ends_in_group: BTreeSet<ChangeId>,
	/// Whom those ended: their record in the group. Everyone else in it stays.
	pub(super) ended_in_group: Option<EntityId>,
	/// The changes of the group in it by which it withdraws from the space, or someone's
	/// place in it ends, whoever made them, with everything that builds on them there. Those
	/// that count in the group end the ones whom they are of; which count, nothing here says.
	pub(super) may_end_in_group: BTreeSet<ChangeId>,
}

impl Story {
	pub(super) fn new(space: SpaceId, group_record: Option<EntityId>) -> Self {
		Self {
			space,
			facts: Vec::new(),
			places: BTreeMap::new(),
			unread: Vec::new(),
			holders: BTreeMap::new(),
			people: group_record.into_iter().collect(),
			group_record,
			secrets: Vec::new(),
			ends_in_group: BTreeSet::new(),
			ended_in_group: None,
			may_end_in_group: BTreeSet::new(),
		}
	}

	pub(super) fn place(&self, id: &ChangeId) -> Option<usize> {
		self.places.get(id).copied()
	}

	pub(super) fn fact(&self, id: &ChangeId) -> Option<&Fact> {
		self.place(id).map(|place| &self.facts[place])
	}

	/// Whether every change that a parcel's builds on is in the story.
	pub(super) fn knows_past_of(&self, parcel: &Parcel) -> bool {
		(parcel.change.parents().iter()).all(|parent| self.places.contains_key(parent))
	}

	/// Adds a change whose past is in the story, opened with `keys`.
	pub(super) fn add(&mut self, parcel: &Parcel, keys: &SpaceKeys, forged: Option<String>) {
		let change = &parcel.change;
		if self.places.contains_key(&change.id()) {
			return;
		}
		let mut before = Places::default();
		for parent in change.parents() {
			let place = self.places[parent];
			before.insert(place);
			before.add_all(&self.facts[place].before);
		}
		if keys.get(change.epoch()).is_none() {
			self.unread.push((self.facts.len(), parcel.clone()));
		}
		let payload = self.opened(parcel, &before, keys);
		self.places.insert(change.id(), self.facts.len());
		self.facts.push(Fact {
			id: change.id(),
			author: change.author(),
			governs: change.kind() == Kind::Governing,
			at: change.timestamp(),
			epoch: change.epoch(),
			before,
			payload,
			seals: change.sealed().keys().copied().collect(),
			purges: change.purges().clone(),
			restores: change.restores().clone(),
			forged,
		});
	}

	/// What a change holds, opened with `keys`, if it holds what a change of its kind may.
	fn opened(&self, parcel: &Parcel, before: &Places, keys: &SpaceKeys) -> Option<Payload> {
		let change = &parcel.change;
		(change.open_with_any(parcel.payload.as_ref()?, &parcel.keys, keys))
			.ok()
			.flatten()
			.filter(|payload| {
				(payload.restated.keys()).all(|source| {
					self.place(source)
						.is_some_and(|source| before.contains(source))
				}) && may_hold(change, payload)
			})
	}

	/// Reads the changes whose keys nobody held until now.
	pub(super) fn read_again(&mut self, keys: &SpaceKeys) {
		for (place, parcel) in std::mem::take(&mut self.unread) {
			if keys.get(parcel.change.epoch()).is_none() {
				self.unread.push((place, parcel));
				continue;
			}
			let payload = self.opened(&parcel, &self.facts[place].before, keys);
			self.facts[place].payload = payload;
		}
	}

	/// Whether the change at `place` builds on the one at `earlier`.
	pub(super) fn builds_on(&self, place: usize, earlier: usize) -> bool {
		self.facts[place].before.contains(earlier)
	}

	/// The changes of `places`, with every change that builds on one of them.
	pub(super) fn with_what_builds_on(&self, places: &[usize]) -> BTreeSet<ChangeId> {
		(self.facts.iter().enumerate())
			.filter(|(place, _)| {
				(places.iter()).any(|end| place == end || self.builds_on(*place, *end))
			})
			.map(|(_, fact)| fact.id)
			.collect()
	}

	/// The changes that say, truly or not, that the group withdraws, that someone's role in it
	/// is too low to write by it, or that a key is revoked.
	pub(super) fn may_end_someone(&self) -> Vec<usize> {
		(self.facts.iter().enumerate())
			.filter(|(_, fact)| fact.governs)
			.filter(|(_, fact)| {
				asserted(fact.payload.iter().flat_map(|payload| &payload.operations)).any(|said| {
					[fields::WITHDRAWN, fields::REVOKED].contains(&said.field)
						|| (said.field == fields::ROLE
							&& ["none", "viewer"].map(Some).contains(&text(&said.value)))
				})
			})
			.map(|(place, _)| place)
			.collect()
	}

	/// The records that are a person's own, by the keys that are theirs: their member's, and
	/// those of their replicas and devices.
	pub(super) fn own_records(&self, holder: &Holder) -> BTreeSet<EntityId> {
		(self.holders.iter())
			.filter(|(_, other)| other.record == holder.record)
			.flat_map(|(key, _)| {
				[
					replica_record(self.space, key),
					device_record(self.space, key),
				]
			})
			.chain((!holder.through_group).then_some(holder.record))
			.collect()
	}

	/// The records of everyone in the space.
	fn all_records(&self) -> BTreeSet<EntityId> {
		(self.holders.values())
			.flat_map(|holder| self.own_records(holder))
			.chain(self.people.iter().copied())
			.collect()
	}
}

/// Whether a change of its kind may hold a payload: what governs is in governing changes
/// alone, with nothing else, and one that restores holds nothing.
fn may_hold(change: &Change, payload: &Payload) -> bool {
	if change.kind() == Kind::Governing {
		let governs = |operation: &Operation| match operation {
			Operation::Assert { statement, .. } => {
				fields::is_governing(&statement.field)
					|| fields::is_later_governing(&statement.field)
			}
			Operation::Retract { .. } => true,
			Operation::RetractSecret { .. } | Operation::Unknown(_) => false,
		};
		return payload.restated.is_empty() && payload.operations.iter().all(governs);
	}
	if !change.restores().is_empty() {
		return *payload == Payload::default();
	}
	!asserted(payload.all_operations()).any(|said| fields::is_governing(&said.field))
}

/// The statements that a change's operations assert.
pub(super) fn asserted<'a>(
	operations: impl IntoIterator<Item = &'a Operation>,
) -> impl Iterator<Item = &'a Statement> {
	(operations.into_iter()).filter_map(|operation| match operation {
		Operation::Assert { statement, .. } => Some(statement),
		_ => None,
	})
}

fn text(value: &Value) -> Option<&str> {
	match value {
		Value::Text(text) => Some(text),
		_ => None,
	}
}

/// The changes of a story that a device holds, which of them it can read, having them whole
/// and their space keys, and which count there, by the engine. A governing change that adds
/// nothing is `idle`: it neither counts nor is set aside. An anchor that names a change of
/// the group which the device lacks is `unfinished`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Seen {
	pub(super) held: Places,
	pub(super) complete: Places,
	pub(super) counted: Places,
	pub(super) idle: Places,
	pub(super) unfinished: Places,
}

/// A statement that holds, by the changes that count.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Current {
	pub(super) field: FieldName,
	pub(super) value: Value,
	/// The change that seals it, if it is a secret.
	pub(super) sealed_in: Option<ChangeId>,
}

/// What follows from the changes that count on a device.
pub(super) struct Judge<'a> {
	pub(super) story: &'a Story,
	pub(super) seen: &'a Seen,
	/// The records of everyone in the space, and those that are each person's own.
	records: BTreeSet<EntityId>,
	/// The roles that changes that count give: the change, whom, and which.
	pub(super) gifts: Vec<(usize, EntityId, Role)>,
	/// The keys that changes that count revoke.
	revoked: Vec<(usize, KeyId)>,
	/// The changes that count and accept others.
	accepts: Vec<(usize, ChangeId)>,
	/// The anchors that count and name an end of someone's in the group.
	ends: Vec<usize>,
	/// The anchors that count and name what may end someone in the group.
	may_end: Vec<usize>,
	/// Which fields changes that count make secret for good.
	sealing: Vec<(usize, FieldName)>,
	/// Whether AI agents may write, as changes that count say.
	agents: Vec<(usize, bool)>,
}

impl<'a> Judge<'a> {
	pub(super) fn new(story: &'a Story, seen: &'a Seen) -> Self {
		let mut judge = Self {
			story,
			seen,
			records: story.all_records(),
			gifts: Vec::new(),
			revoked: Vec::new(),
			accepts: Vec::new(),
			ends: Vec::new(),
			may_end: Vec::new(),
			sealing: Vec::new(),
			agents: Vec::new(),
		};
		for (place, fact) in story.facts.iter().enumerate() {
			if !fact.governs || !judge.counts(place) {
				continue;
			}
			let Some(payload) = judge.payload(place) else {
				continue;
			};
			for statement in asserted(&payload.operations) {
				let said = text(&statement.value);
				if statement.field == fields::ROLE {
					let role = said.and_then(Role::from_text);
					(judge.gifts).extend(role.map(|role| (place, statement.entity, role)));
				} else if statement.field == fields::REVOKED {
					let key = said.and_then(VerifyingKey::from_text);
					(judge.revoked).extend(key.map(|key| (place, key.id())));
				} else if statement.field == fields::ACCEPTED {
					let of = said.and_then(|said| said.parse().ok());
					(judge.accepts).extend(of.map(|of| (place, of)));
				} else if statement.field == fields::SECRET_FIELD {
					let field = said.and_then(|said| said.parse().ok());
					(judge.sealing).extend(field.map(|field| (place, field)));
				} else if statement.field == fields::AI_AGENTS {
					let allowed = statement.value == Value::Boolean(true);
					judge.agents.push((place, allowed));
				} else if statement.field == fields::ANCHOR {
					let anchor = said.and_then(Anchor::from_text);
					let names = |ends: &BTreeSet<ChangeId>| {
						(anchor.iter().flat_map(|anchor| &anchor.changes))
							.any(|change| ends.contains(change))
					};
					let (names_end, may_end) =
						(names(&story.ends_in_group), names(&story.may_end_in_group));
					judge.may_end.extend(may_end.then_some(place));
					judge.ends.extend(names_end.then_some(place));
				}
			}
		}
		judge
	}

	pub(super) fn counts(&self, place: usize) -> bool {
		self.seen.counted.contains(place)
	}

	/// What a change holds, if the device has it.
	fn payload(&self, place: usize) -> Option<&'a Payload> {
		(self.seen.complete.contains(place))
			.then(|| self.story.facts[place].payload.as_ref())
			.flatten()
	}

	/// The changes of `said`, by their places, that no other of them builds on.
	fn latest<T: Copy>(&self, said: &[(usize, T)]) -> Vec<T> {
		(said.iter())
			.filter(|(place, _)| {
				!(said.iter()).any(|(other, _)| self.story.builds_on(*other, *place))
			})
			.map(|(_, said)| *said)
			.collect()
	}

	/// The role that someone has by all the changes that count: the lowest of the latest.
	pub(super) fn role(&self, record: EntityId) -> Role {
		let given: Vec<(usize, Role)> = (self.gifts.iter())
			.filter(|(_, whom, _)| *whom == record)
			.map(|(place, _, role)| (*place, *role))
			.collect();
		self.latest(&given).into_iter().min().unwrap_or(Role::None)
	}

	/// The role that someone had at a change: the one that it knew of, lowered by every lower
	/// one given without knowing of the change.
	fn role_at(&self, place: usize, record: EntityId) -> Role {
		let given = |knew: bool| {
			(self.gifts.iter())
				.filter(move |(gift, whom, _)| {
					*whom == record && self.story.builds_on(place, *gift) == knew
				})
				.map(|(gift, _, role)| (*gift, *role))
		};
		let known: Vec<(usize, Role)> = given(true).collect();
		let Some(role) = self.latest(&known).into_iter().min() else {
			return Role::None;
		};
		given(false)
			.filter(|(gift, _)| *gift != place && !self.story.builds_on(*gift, place))
			.map(|(_, lower)| lower)
			.fold(role, Role::min)
	}

	/// Why a change must not count, by the rules that section 8 of the log's specification
	/// gives, if it must not. A change of which nothing is said here may count or not.
	pub(super) fn why_not(&self, place: usize) -> Option<String> {
		// The first change makes the space, and counts by its listing alone.
		if place == 0 {
			return None;
		}
		let story = self.story;
		let fact = &story.facts[place];
		let Some(holder) = story.holders.get(&fact.author) else {
			return Some("rule 7: nobody listed its key".to_owned());
		};
		if let Some(listed_by) = &holder.listed_by {
			let known = (story.place(listed_by))
				.is_some_and(|listing| listing == place || story.builds_on(place, listing));
			if !known {
				return Some("rule 7: it knows of no listing of its key".to_owned());
			}
			if !holder.listed_truly {
				return Some("rule 7: its key never signed to be listed".to_owned());
			}
		}
		if self.seen.unfinished.contains(place) {
			return Some("section 9: it names a change of the group that is not there".to_owned());
		}
		if self.acts_for_another(place, holder) {
			return Some("rule 7: it lists or revokes a device of someone else's".to_owned());
		}
		let accepted = !fact.governs
			&& (self.accepts.iter()).any(|(accepting, of)| {
				*of == fact.id
					&& story.builds_on(*accepting, place)
					&& story.facts[*accepting].author != fact.author
			});
		for (revoking, key) in &self.revoked {
			if *key == fact.author && *revoking != place && !story.builds_on(*revoking, place) {
				if accepted {
					break;
				}
				return Some(
					"rule 4: its key was revoked by one that it does not come before".into(),
				);
			}
		}
		let record = if holder.through_group {
			story.group_record.expect("the group is in the space")
		} else {
			holder.record
		};
		let mut role = self.role_at(place, record);
		if holder.through_group {
			role = role.min(Role::Editor);
			let is_theirs = story.ended_in_group == Some(holder.record);
			if is_theirs && self.is_after_the_end(place) && !accepted {
				return Some("rule 4: the group had ended its author".to_owned());
			}
		}
		let lists_an_agent = fact.governs
			&& (self.payload(place)).is_some_and(|payload| {
				asserted(&payload.operations).any(|said| said.field == fields::AI_AGENT)
			});
		if lists_an_agent && !self.allows_agents(place) {
			return Some("rule 6: it lists an AI agent, which the space did not allow".to_owned());
		}
		let (need, why) = self.need(place, holder);
		if holder.agent
			&& let Some(why) = self.not_for_agents(place)
		{
			return Some(why);
		}
		(role < need && !accepted).then(|| {
			format!("rules 3 and 6: its author was {role:?} there, and {why} needs {need:?}")
		})
	}

	/// Whether a change of someone whom the group ended comes after that end: it knows of it,
	/// by an anchor that it builds on or is, or none of the end's first anchors, those that
	/// build on no other anchor that names it, builds on the change (section 9).
	fn is_after_the_end(&self, place: usize) -> bool {
		let story = self.story;
		let knows = |anchor: &usize| *anchor == place || story.builds_on(place, *anchor);
		let is_first =
			|anchor: &usize| !(self.ends.iter()).any(|other| story.builds_on(*anchor, *other));
		!self.ends.is_empty()
			&& (self.ends.iter().any(knows)
				|| !(self.ends.iter().filter(|anchor| is_first(anchor)))
					.any(|anchor| story.builds_on(*anchor, place)))
	}

	/// Whether what the group says of itself may set a change aside, whose author is in the
	/// space through it alone: an anchor that the change does not come before, or the change
	/// itself as one, names a withdrawal of the group, or an end of someone's in it. Whether
	/// it does turns on what counts in the group, which the judge of the space does not know.
	pub(super) fn may_be_ended_by_the_group(&self, place: usize) -> bool {
		let author = self.story.holders.get(&self.story.facts[place].author);
		author.is_some_and(|holder| holder.through_group)
			&& ((self.may_end.iter()).any(|anchor| !self.story.builds_on(*anchor, place))
				|| self.anchors_what_may_end(place))
	}

	/// Whether a change is itself an anchor that names what may end someone in the group.
	fn anchors_what_may_end(&self, place: usize) -> bool {
		(self.story.facts[place].anchors())
			.flat_map(|anchor| anchor.changes)
			.any(|change| self.story.may_end_in_group.contains(&change))
	}

	/// Whether a change lists a key for another member than its author's, or revokes one of
	/// theirs. Whoever lets a new member in lists their first device with them.
	fn acts_for_another(&self, place: usize, holder: &Holder) -> bool {
		let Some(payload) = self
			.payload(place)
			.filter(|_| self.story.facts[place].governs)
		else {
			return false;
		};
		let keyed: BTreeSet<EntityId> = asserted(&payload.operations)
			.filter(|said| said.field == fields::SIGNING_KEY)
			.map(|said| said.entity)
			.collect();
		let makes = |change: usize, member: EntityId| {
			self.payload(change).is_some_and(|payload| {
				asserted(&payload.operations)
					.any(|said| said.field == fields::USER_ID && said.entity == member)
			})
		};
		let lets_in = |member: EntityId| {
			makes(place, member)
				&& !(0..place)
					.any(|before| self.story.builds_on(place, before) && makes(before, member))
		};
		asserted(&payload.operations).any(|said| {
			if said.field == fields::OWNER && keyed.contains(&said.entity) {
				let owner = said.value.as_reference();
				owner.is_some_and(|owner| {
					owner != holder.record && self.story.people.contains(&owner) && !lets_in(owner)
				})
			} else {
				said.field == fields::REVOKED
					&& (text(&said.value).and_then(VerifyingKey::from_text))
						.and_then(|key| self.story.holders.get(&key.id()))
						.is_some_and(|other| other.record != holder.record)
			}
		})
	}

	/// Whether an AI agent may write at a change, by the changes that it builds on.
	fn allows_agents(&self, place: usize) -> bool {
		let known: Vec<(usize, bool)> = (self.agents.iter())
			.filter(|(said, _)| self.story.builds_on(place, *said))
			.copied()
			.collect();
		let known = self.latest(&known);
		!known.is_empty() && !known.contains(&false)
	}

	/// What an AI agent's change does that none may.
	fn not_for_agents(&self, place: usize) -> Option<String> {
		let fact = &self.story.facts[place];
		if !self.allows_agents(place) {
			return Some("rule 6: it is an AI agent's, which the space did not allow".to_owned());
		}
		let does = if fact.governs {
			"governs"
		} else if !fact.purges.is_empty() {
			"purges"
		} else if !fact.restores.is_empty() {
			"restores"
		} else if !fact.seals.is_empty() {
			"seals"
		} else {
			return None;
		};
		Some(format!("rule 6: it is an AI agent's, and {does}"))
	}

	/// The lowest role that lets someone write a change, as far as is certain, and why.
	fn need(&self, place: usize, holder: &Holder) -> (Role, &'static str) {
		let fact = &self.story.facts[place];
		let own = self.story.own_records(holder);
		let mut need = (Role::Viewer, "it");
		let mut needs = |role: Role, why: &'static str| {
			if role > need.0 {
				need = (role, why);
			}
		};
		if !fact.seals.is_empty() {
			needs(Role::Editor, "a sealed statement");
		}
		let of_others = |changes: &BTreeSet<ChangeId>| {
			changes.iter().any(|change| {
				(self.story.fact(change))
					.and_then(|purged| self.story.holders.get(&purged.author))
					.is_none_or(|author| author.record != holder.record)
			})
		};
		for (changes, statements, blobs) in [
			(
				&fact.purges.changes,
				&fact.purges.statements,
				&fact.purges.blobs,
			),
			(
				&fact.restores.changes,
				&fact.restores.statements,
				&fact.restores.blobs,
			),
		] {
			if !changes.is_empty() {
				needs(Role::Editor, "a purge or a restore");
			}
			if of_others(changes) {
				needs(Role::Admin, "a purge or a restore of another's change");
			}
			for statement in statements {
				needs(Role::Editor, "a purge or a restore of a secret");
				let theirs = (self.story.facts.iter().enumerate())
					.filter(|(sealing, fact)| {
						fact.seals.contains(statement) && self.story.builds_on(place, *sealing)
					})
					.all(|(_, sealing)| {
						(self.story.holders.get(&sealing.author))
							.is_some_and(|author| author.record != holder.record)
					});
				if theirs {
					needs(Role::Admin, "a purge or a restore of another's secret");
				}
			}
			if !blobs.is_empty() {
				needs(Role::Admin, "a purge or a restore of a blob");
			}
		}
		let Some(payload) = self.payload(place) else {
			return need;
		};
		for operation in payload.all_operations() {
			if fact.governs {
				if let Operation::Assert { statement, .. } = operation {
					let (role, why) = Self::need_to_govern(statement, holder, &own);
					needs(role, why);
				}
				continue;
			}
			let entity = match operation {
				Operation::Assert {
					statement: _,
					supersedes,
					any_entity: true,
				} if !supersedes.is_empty() => None,
				Operation::Assert { statement, .. } => Some(statement.entity),
				Operation::Retract { entity, .. } => *entity,
				Operation::RetractSecret { .. } => {
					needs(Role::Editor, "a retraction of secrets");
					continue;
				}
				Operation::Unknown(_) => None,
			};
			match entity {
				None => needs(Role::Admin, "an operation that names no entity"),
				Some(entity) if own.contains(&entity) => {}
				Some(entity) if self.records.contains(&entity) => {
					needs(Role::Admin, "a word on another member's record");
				}
				Some(_) => needs(Role::Editor, "a word on what is nobody's record"),
			}
		}
		need
	}

	/// The lowest role that lets someone state this in a governing change, as far as is
	/// certain, and what it is.
	fn need_to_govern(
		statement: &Statement,
		holder: &Holder,
		own: &BTreeSet<EntityId>,
	) -> (Role, &'static str) {
		const FOR_ADMINS: [FieldName; 13] = [
			fields::USER_ID,
			fields::ACCEPTED,
			fields::SECRET_FIELD,
			fields::SPACE_ENTRY,
			fields::AI_AGENTS,
			fields::GROUP,
			fields::JOINED,
			fields::WITHDRAWN,
			fields::MADE_FOR,
			fields::REJECTED,
			fields::SPACE_KIND,
			fields::MAILBOX,
			fields::NEW_SPACES,
		];
		let field = &statement.field;
		let entity = statement.entity;
		if *field == fields::ROLE {
			let leaves = entity == holder.record && text(&statement.value) == Some("none");
			return if leaves {
				(Role::Viewer, "leaving")
			} else {
				(Role::Admin, "a role")
			};
		}
		if FOR_ADMINS.contains(field) || !fields::is_known(field) {
			return (Role::Admin, "what only an admin states");
		}
		if *field == fields::CLAIM {
			return (Role::Editor, "a claim");
		}
		if *field == fields::KEPT_OUT
			&& !(own.contains(&entity) && statement.value == Value::Boolean(true))
		{
			return (Role::Admin, "who is kept out");
		}
		(Role::Viewer, "it")
	}

	/// The changes that changes that count purge, and none restores that knows of the purge.
	pub(super) fn purged(&self) -> BTreeSet<ChangeId> {
		self.purged_of(|purges| &purges.changes, |restores| &restores.changes)
	}

	/// The secret statements purged so.
	fn purged_statements(&self) -> BTreeSet<StatementId> {
		self.purged_of(|purges| &purges.statements, |restores| &restores.statements)
	}

	/// The sealed blobs purged so.
	pub(super) fn purged_blobs(&self) -> BTreeSet<Hash> {
		self.purged_of(|purges| &purges.blobs, |restores| &restores.blobs)
	}

	fn purged_of<T: Ord + Copy + 'a>(
		&self,
		purges: impl Fn(&'a Purges) -> &'a BTreeSet<T>,
		restores: impl Fn(&'a Restores) -> &'a BTreeSet<T>,
	) -> BTreeSet<T> {
		let counted =
			|| (self.story.facts.iter().enumerate()).filter(|(place, _)| self.counts(*place));
		counted()
			.flat_map(|(place, fact)| purges(&fact.purges).iter().map(move |item| (place, *item)))
			.filter(|(purge, item)| {
				!counted().any(|(place, fact)| {
					restores(&fact.restores).contains(item) && self.story.builds_on(place, *purge)
				})
			})
			.map(|(_, item)| item)
			.collect()
	}

	/// Whether an ordinary change writes in plain what is secret for good.
	fn writes_a_secret_in_plain(&self, place: usize, payload: &Payload) -> bool {
		!self.story.facts[place].governs
			&& asserted(payload.all_operations()).any(|statement| {
				let sealing = || {
					(self.sealing.iter())
						.filter(|(_, field)| *field == statement.field)
						.map(|(sealing, _)| *sealing)
				};
				sealing().next().is_some()
					&& !sealing().any(|sealing| self.story.builds_on(sealing, place))
			})
	}

	/// The statements that hold, by the changes that count, of those the story knows: the
	/// secret ones as whoever wrote them knows them, each from the first change that seals it
	/// and that it opens from. Two about different entities are two, whatever their ID.
	pub(super) fn current(
		&self,
		opens: impl Fn(&Secret) -> bool,
	) -> BTreeMap<(StatementId, EntityId), Current> {
		let purged = self.purged();
		let mut asserted: BTreeMap<(StatementId, EntityId), &Statement> = BTreeMap::new();
		let mut sealed: BTreeSet<(ChangeId, StatementId)> = BTreeSet::new();
		let mut superseded: BTreeSet<(Option<EntityId>, StatementId)> = BTreeSet::new();
		let mut secrets_superseded: BTreeSet<StatementId> = BTreeSet::new();
		for (place, fact) in self.story.facts.iter().enumerate() {
			if !self.counts(place) || purged.contains(&fact.id) {
				continue;
			}
			let Some(payload) = self.payload(place) else {
				continue;
			};
			if self.writes_a_secret_in_plain(place, payload) {
				continue;
			}
			sealed.extend(
				(payload.sealed.keys())
					.filter(|id| fact.seals.contains(id))
					.map(|id| (fact.id, *id)),
			);
			for (from, again) in &payload.restated {
				sealed.extend(again.sealed.keys().map(|id| (*from, *id)));
			}
			for operation in payload.all_operations() {
				match operation {
					Operation::Assert {
						statement,
						supersedes,
						any_entity,
					} => {
						let entity = (!any_entity).then_some(statement.entity);
						superseded.extend(supersedes.iter().map(|id| (entity, *id)));
						asserted
							.entry((statement.id, statement.entity))
							.and_modify(|kept| {
								if cbor::to_vec(statement) < cbor::to_vec(*kept) {
									*kept = statement;
								}
							})
							.or_insert(statement);
					}
					Operation::Retract { entity, statements } => {
						superseded.extend(statements.iter().map(|id| (*entity, *id)));
					}
					Operation::RetractSecret { statements } => {
						secrets_superseded.extend(statements.iter().copied());
					}
					Operation::Unknown(_) => {}
				}
			}
		}
		let holds = |entity: EntityId, id: StatementId| {
			!superseded.contains(&(Some(entity), id)) && !superseded.contains(&(None, id))
		};
		let gone = self.purged_statements();
		let mut secrets: BTreeMap<(StatementId, EntityId), (usize, &Secret)> = BTreeMap::new();
		for secret in &self.story.secrets {
			let (id, entity) = (secret.id, secret.entity);
			// A change whose past nobody has is in no story, and counts for nobody.
			let Some(place) = self.story.place(&secret.sealed_in) else {
				continue;
			};
			let is_there = sealed.contains(&(secret.sealed_in, id))
				&& !asserted.contains_key(&(id, entity))
				&& !gone.contains(&id)
				&& !secrets_superseded.contains(&id)
				&& holds(entity, id);
			if !is_there || !opens(secret) {
				continue;
			}
			let order = |place: usize| (self.story.facts[place].at, self.story.facts[place].id);
			let first = secrets.entry((id, entity)).or_insert((place, secret));
			if order(place) < order(first.0) {
				*first = (place, secret);
			}
		}
		let secrets = secrets.into_iter().map(|(which, (_, secret))| {
			let current = Current {
				field: secret.field.clone(),
				value: secret.value.clone(),
				sealed_in: Some(secret.sealed_in),
			};
			(which, current)
		});
		(asserted.into_iter())
			.filter(|((id, entity), _)| holds(*entity, *id))
			.map(|(which, statement)| {
				let current = Current {
					field: statement.field.clone(),
					value: statement.value.clone(),
					sealed_in: None,
				};
				(which, current)
			})
			.chain(secrets)
			.collect()
	}
}

/// The canonical encoding of a value, by which values are told apart.
pub(super) fn encoded(value: &Value) -> Vec<u8> {
	cbor::to_vec(value)
}
