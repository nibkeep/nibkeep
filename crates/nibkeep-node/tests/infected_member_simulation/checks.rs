//! What is to hold on the honest devices after every step, by the safety rules of the log's
//! specification (section 13), each named by its number.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use nibkeep_base::{EntityId, Hash, SpaceId, StatementId};
use nibkeep_log::{ChangeId, Log, Parcel, WrappedBlobKey, WrappedKey};
use nibkeep_model::FieldName;
use nibkeep_model::storage::told_apart;
use nibkeep_node::{MemberRole, SpaceMember, Syncing};
use nibkeep_sync::{Holder as _, Holding, Peer};
use nibkeep_time::Clock;

use super::forging::DRIFT;
use super::story::{Fact, Judge, Secret, Seen, asserted, encoded};
use super::world::{Facts, LAPTOP, NAMES, password, title};
use super::{Run, check};
use crate::common::this_day;

/// A member's device as another shows it: its record, and whether it is revoked, dropped the
/// space, and is an AI agent's.
type ShownDevice = (EntityId, bool, bool, bool);

/// What a device shows of a space, to hold against what another shows: its members with their
/// roles and their devices' keys, and the values of what is in it.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Shown {
	members: Vec<(EntityId, String, MemberRole, Vec<ShownDevice>)>,
	groups: Vec<(EntityId, MemberRole, bool)>,
	values: BTreeMap<(EntityId, FieldName), BTreeSet<Vec<u8>>>,
}

/// Whether a change says something of one of these statements, for a report.
fn concerns<V>(
	fact: &super::story::Fact,
	shown: &BTreeMap<StatementId, V>,
	holds: &BTreeMap<StatementId, V>,
) -> bool {
	let told = format!("{fact:?}");
	(shown.keys().chain(holds.keys())).any(|id| told.contains(&id.to_string()))
}

impl Run {
	/// Checks what is to hold on an honest device.
	pub(super) fn check_device(&mut self, device: usize) {
		self.learn(device);
		for space in [self.facts.trip, self.facts.household] {
			let seen = self.seen(device, space);
			self.check_what_counts(device, space, &seen);
			self.check_people(device, space, &seen);
		}
		let seen = self.seen(device, self.facts.trip);
		self.check_values(device, &seen);
		self.check_contents(device, &seen);
		self.check_keys(device, &seen);
		self.check_new_blob_keys(&[device]);
		let spaces: BTreeSet<SpaceId> = self.devices[device].spaces().into_iter().collect();
		check!(
			self,
			spaces == self.homes[device],
			"rule 7: {} came to hold other spaces than its person's: {spaces:?}",
			NAMES[device]
		);
	}

	/// Rules 2, 3, 4, 6 and 7: each change that counts could, and none of an honest device's
	/// is set aside unless what counts says why.
	fn check_what_counts(&mut self, device: usize, space: SpaceId, seen: &Seen) {
		let story = self.story(space);
		let judge = Judge::new(story, seen);
		let mut fates = Vec::new();
		for (place, fact) in story.facts.iter().enumerate() {
			if !seen.held.contains(place) || seen.idle.contains(place) {
				continue;
			}
			let why_not = judge.why_not(place);
			let counts = judge.counts(place);
			let by = story.holders.get(&fact.author);
			let honest = by.is_some_and(|by| by.listed_by.is_none())
				&& fact.author != self.keys[self.infected].id();
			let what = fact.forged.as_deref().unwrap_or("is none of its making");
			match (counts, why_not) {
				(true, Some(why)) => self.fail(&format!(
					"on {}, {} counts, which {what}, but {why}",
					NAMES[device], fact.id
				)),
				(false, None) if honest && judge.may_be_ended_by_the_group(place) => {
					fates.push("an honest change was set aside");
				}
				(false, None) if honest => self.fail(&format!(
					"rule 2: on {}, {} of an honest device is set aside, and nothing that counts \
					 says why:{}\n  the changes that govern after the start: {}",
					NAMES[device],
					fact.id,
					self.told(fact),
					self.told_of_governing(place, &judge, seen)
				)),
				(false, Some(_)) if honest => fates.push("an honest change was set aside"),
				(true, None) if fact.forged.is_some() => {
					fates.push("a change that the infected device made up counted");
				}
				(false, _) if fact.forged.is_some() => {
					fates.push("a change that the infected device made up was set aside");
				}
				_ => {}
			}
		}
		for fate in fates {
			self.saw(fate);
		}
	}

	/// Rules 3, 5 and 7: the people of a space are those whom changes that count made
	/// members, with the roles that these gave, an admin among them, and each has the devices
	/// that listed themselves.
	fn check_people(&mut self, device: usize, space: SpaceId, seen: &Seen) {
		let name = NAMES[device];
		let members: Vec<SpaceMember> = (self.devices[device].members(space))
			.unwrap_or_else(|error| self.fail(&format!("{name} lists no members: {error}")));
		let story = self.story(space);
		let judge = Judge::new(story, seen);
		let mut given: BTreeSet<EntityId> = judge.gifts.iter().map(|(_, whom, _)| *whom).collect();
		given.extend(story.group_record);
		for member in &members {
			let role = judge.role(member.record);
			check!(
				self,
				member.role == role,
				"rule 3: on {name}, {:?} is {:?}, where what counts makes them {role:?}",
				member.name,
				member.role
			);
			check!(
				self,
				given.contains(&member.record),
				"rule 7: on {name}, {:?} is a member whom nothing that counts made one",
				member.name
			);
			for replica in &member.replicas {
				let holder = story.holders.get(&replica.signing.id());
				let listed = holder.is_some_and(|holder| {
					let counts = (holder.listed_by)
						.is_none_or(|by| story.place(&by).is_some_and(|place| judge.counts(place)));
					holder.record == member.record && holder.listed_truly && counts
				});
				check!(
					self,
					listed,
					"rule 7: on {name}, {:?} has a device that did not list itself: {:?}",
					member.name,
					replica.app
				);
			}
		}
		let has_an_admin = members.iter().any(|member| {
			member.role == MemberRole::Admin
				&& (member.replicas.iter()).any(|replica| !replica.revoked && !replica.dropped)
		});
		check!(
			self,
			has_an_admin,
			"rule 5: on {name}, nobody with a device is an admin any more"
		);
	}

	/// Rules 6, 8 and 10: the notes and the logins show the values that hold by the changes
	/// that count, all of them and nothing else, the passwords too where they open: to a
	/// device whose secrets are unlocked, and that holds the secrets key they are sealed to.
	fn check_values(&mut self, device: usize, seen: &Seen) {
		let name = NAMES[device];
		let trip = self.facts.trip;
		// A device that counted a purge of a password dropped its key, and one that somebody
		// counts out of the space gets changes from them without the keys: a third that gets the
		// password from it gets the key from another then.
		let held = self.keys_of_secrets(device);
		let has_its_key = |secret: &Secret| self.is_key_of(secret, &held);
		let opens = self.devices[device].secrets_unlocked(trip);
		let keys = self.keys_of(device, trip).1;
		let closed_to_it = |secret: &Secret| {
			(secret.sealed_to).is_some_and(|(number, hash)| {
				(keys.secrets(number)).is_none_or(|key| nibkeep_crypto::key_hash(key) != hash)
			})
		};
		let judge = Judge::new(&self.trip, seen);
		let current = judge.current(|secret| !closed_to_it(secret) && has_its_key(secret));
		let (mut closed, mut dropped) = (false, false);
		let mut having = Vec::new();
		for ((id, entity), there) in judge.current(|_| opens) {
			let is_shown = |secret: &&Secret| Some(secret.sealed_in) == there.sealed_in;
			let mut secrets = (self.trip.secrets.iter()).filter(is_shown);
			let Some(secret) = secrets.find(|secret| (secret.id, secret.entity) == (id, entity))
			else {
				continue;
			};
			closed |= closed_to_it(secret);
			let which = (device, secret.sealed_in, id);
			if has_its_key(secret) {
				having.push(which);
				continue;
			}
			if closed_to_it(secret) || secret.wrapped.is_some() {
				continue;
			}
			let purged = (self.trip.facts.iter()).any(|fact| {
				fact.purges.statements.contains(&id)
					|| fact.purges.changes.contains(&secret.sealed_in)
			});
			check!(
				self,
				purged || !self.had_keys.contains(&which),
				"rule 8: {name} lost the key of {id} of {entity}, which no purge took anywhere"
			);
			dropped = true;
		}
		self.had_keys.extend(having);
		let mut hidden = false;
		for entity in self.facts.notes.iter().chain(&self.facts.logins) {
			for field in [title(), password()] {
				let holds: BTreeMap<StatementId, Vec<u8>> = (current.iter())
					.filter(|((_, of), held)| of == entity && held.field == field)
					.filter(|(_, held)| opens || held.sealed_in.is_none())
					.map(|((id, _), held)| (*id, encoded(&held.value)))
					.collect();
				// Of two statements with one ID, one goes by an ID of the engine's own.
				let written = |shown: StatementId| {
					(holds.keys().copied())
						.find(|id| told_apart(*id, *entity) == shown)
						.unwrap_or(shown)
				};
				let view = (self.devices[device].entity(trip, *entity, this_day()))
					.unwrap_or_else(|error| self.fail(&format!("{name} shows nothing: {error}")));
				// Edits made apart merge into one value, which only one of them is.
				let mut shown: BTreeMap<StatementId, Vec<u8>> = BTreeMap::new();
				for value in view.iter().flat_map(|view| view.values(&field)) {
					if let [only] = value.statements[..] {
						shown.insert(written(only), encoded(&value.value));
						continue;
					}
					for id in value.statements.iter().map(|id| written(*id)) {
						let told = holds.get(&id).cloned();
						shown.insert(id, told.unwrap_or_else(|| encoded(&value.value)));
					}
				}
				hidden |= !opens;
				let rule = if field == password() {
					"rule 8"
				} else {
					"rules 6 and 10"
				};
				check!(
					self,
					shown == holds,
					"{rule}: on {name}, the {field} of {entity} shows {shown:?}, where {holds:?} \
					 holds: {}\n  keys: {:?}; unread here: {}",
					self.told_of(seen, |fact| concerns(fact, &shown, &holds)),
					(0..NAMES.len())
						.map(|device| self.keys_of(device, trip).1.epochs().collect::<Vec<_>>())
						.collect::<Vec<_>>(),
					(self.trip.facts.iter())
						.filter(|fact| fact.payload.is_none() && fact.forged.is_none())
						.map(|fact| self.told(fact))
						.collect::<String>()
				);
			}
		}
		if hidden {
			self.saw("a device without the secrets showed none");
		}
		if closed {
			self.saw("a password sealed to a key that a device lacks was not shown");
		}
		if dropped {
			self.saw("a password came without its key");
		}
	}

	/// The wrapped keys of passwords that a device holds.
	fn keys_of_secrets(&mut self, device: usize) -> BTreeMap<StatementId, Vec<WrappedKey>> {
		let mut keys: BTreeMap<_, Vec<_>> = BTreeMap::new();
		for holding in self.holdings(device, self.facts.trip) {
			if let Holding::RecordKey { statement, key } = holding {
				keys.entry(statement).or_default().push(key);
			}
		}
		keys
	}

	/// Whether the key of a password is among these: the very one that the infected device
	/// wrapped, or, of an honest device's, one that the infected device did not make up.
	fn is_key_of(&self, secret: &Secret, held: &BTreeMap<StatementId, Vec<WrappedKey>>) -> bool {
		let made_up =
			|key: &WrappedKey| (self.forger.record_keys.iter()).any(|(.., made)| made == key);
		(held.get(&secret.id).into_iter().flatten()).any(|key| {
			(secret.wrapped.as_ref()).map_or_else(|| !made_up(key), |wrapped| wrapped == key)
		})
	}

	/// Rules 8 and 9: once the honest devices synced, each that the space still shares with
	/// has what any of them has: the keys of the honest ones' passwords that hold there, where
	/// its secrets are unlocked. Each reads the contents of the files' versions that a change
	/// that counts states, unless a purge that counts took them or a sealed blob: a device may
	/// still have the file that it was sealed from. One that none reads any more was taken from
	/// each that read it by a purge that counted there, before it was set aside.
	pub(super) fn check_all_came(&mut self, sharing: &[usize]) {
		let trip = self.facts.trip;
		let seen = self.seen(LAPTOP, trip);
		let judge = Judge::new(&self.trip, &seen);
		let some_blob_went = !judge.purged_blobs().is_empty();
		let stated = self.stated_contents(|place, _| judge.counts(place));
		let purged = judge.purged();
		let taken = self.stated_contents(|_, fact| purged.contains(&fact.id));
		for content in self.contents.keys() {
			let lacks: Vec<&str> = (sharing.iter())
				.filter(|device| {
					let read = self.devices[**device].file_content(trip, content, u64::MAX);
					!matches!(read, Ok(Some(_)))
				})
				.map(|device| NAMES[*device])
				.collect();
			check!(
				self,
				some_blob_went
					|| lacks.is_empty()
					|| (lacks.len() == sharing.len()
						&& (taken.contains(content)
							|| !stated.contains(content)
							|| sharing.iter().all(|device| {
								!self.read_once.contains(&(*device, *content))
									|| self.took(*device, content)
							}))),
				"rule 9: {lacks:?} do not read {content}, which no purge took: {}",
				self.told_of(&seen, |fact| self.states(fact, content))
			);
		}
		let mut keys = Vec::new();
		for device in sharing {
			if self.devices[*device].secrets_unlocked(trip) {
				keys.push((*device, self.keys_of_secrets(*device)));
			}
		}
		let current = Judge::new(&self.trip, &seen).current(|_| true);
		for secret in self.trip.secrets.iter().filter(|it| it.wrapped.is_none()) {
			let holds = (current.get(&(secret.id, secret.entity)))
				.is_some_and(|held| held.sealed_in == Some(secret.sealed_in));
			let lacks: Vec<&str> = (keys.iter())
				.filter(|(_, held)| !self.is_key_of(secret, held))
				.map(|(device, _)| NAMES[*device])
				.collect();
			check!(
				self,
				!holds || lacks.is_empty() || lacks.len() == keys.len(),
				"rule 8: {lacks:?} lack the key of {}, which holds, and which others have",
				secret.id
			);
		}
	}

	/// Rules 4 and 8: what the honest devices write once they know of the infected one's end
	/// is under a key that it does not know, and they wrap the keys of their passwords with
	/// none that it made.
	fn check_keys(&mut self, device: usize, seen: &Seen) {
		let name = NAMES[device];
		let trip = self.facts.trip;
		if let Some(ends) = self.ended.get(&trip) {
			let (_, held) = self.keys_of(self.infected, trip);
			let known: BTreeSet<u64> = held.epochs().chain(self.forger.epochs.clone()).collect();
			let ends: Vec<usize> = ends.iter().filter_map(|id| self.trip.place(id)).collect();
			let mut after = 0;
			for (place, fact) in self.trip.facts.iter().enumerate() {
				let honest = (self.keys.iter().enumerate())
					.any(|(other, key)| other != self.infected && key.id() == fact.author);
				let knew = ends.iter().all(|end| self.trip.builds_on(place, *end));
				if fact.governs || !honest || !knew || !seen.held.contains(place) {
					continue;
				}
				after += 1;
				check!(
					self,
					!known.contains(&fact.epoch),
					"rule 4: {name} holds {}, written after the end, under a key that the \
					 infected device knows",
					fact.id
				);
			}
			if after > 0 {
				self.saw("an honest device wrote after the end");
			}
		}
		let wrapped = self.holdings(device, trip);
		for holding in &wrapped {
			let Holding::RecordKey { statement, key } = holding else {
				continue;
			};
			let made = (self.forger.record_keys.iter()).any(|(_, _, made)| made == key);
			check!(
				self,
				made || !self.forger.epochs.contains(&key.epoch()),
				"rule 8: {name} wrapped the key of the password {statement} with a key that the \
				 infected device made"
			);
		}
	}

	/// Rule 4: a key of a sealed blob that one of `devices` wrapped since the last check, when
	/// all of them knew of the infected one's end, is under a key that it does not know.
	pub(super) fn check_new_blob_keys(&mut self, devices: &[usize]) {
		let trip = self.facts.trip;
		let infected = self.infected;
		let mut of = |device: usize| -> Vec<(Hash, WrappedBlobKey)> {
			(self.holdings(device, trip).into_iter())
				.filter_map(|holding| match holding {
					Holding::BlobKey { sealed, key } => Some((sealed, key)),
					_ => None,
				})
				.collect()
		};
		let theirs = of(infected);
		let held: Vec<_> = devices.iter().flat_map(|device| of(*device)).collect();
		let made = (self.forger.blob_keys.iter()).map(|(_, sealed, key)| (*sealed, key.clone()));
		let theirs: Vec<_> = theirs.into_iter().chain(made).collect();
		for key in theirs {
			if !self.blob_keys.contains(&key) {
				self.blob_keys.push(key);
			}
		}
		let knew = devices
			.iter()
			.all(|device| self.knew_the_end.contains(device));
		for (sealed, key) in held {
			if self
				.blob_keys
				.iter()
				.any(|known| (&known.0, &known.1) == (&sealed, &key))
			{
				continue;
			}
			if knew {
				let (_, known) = self.keys_of(self.infected, trip);
				check!(
					self,
					!known.epochs().any(|known| known == key.epoch())
						&& !self.forger.epochs.contains(&key.epoch()),
					"rule 4: {:?} wrapped the key of the sealed blob {sealed} after the end with \
					 a key that the infected device knows",
					devices
						.iter()
						.map(|device| NAMES[*device])
						.collect::<Vec<_>>()
				);
				self.saw("an honest device wrapped the key of a blob after the end");
			}
			self.blob_keys.push((sealed, key));
		}
		for device in devices {
			if self.ended.contains_key(&trip) && self.knows_the_end(*device) {
				self.knew_the_end.insert(*device);
			}
		}
	}

	/// Rule 8: a device that nobody gave the secrets shows no password that others wrote,
	/// whatever it stated.
	pub(super) fn check_what_the_infected_one_shows(&mut self) {
		let trip = self.facts.trip;
		if self.devices[self.infected].secrets_unlocked(trip) {
			return;
		}
		for login in self.facts.logins.clone() {
			let view = self.devices[self.infected]
				.entity(trip, login, this_day())
				.expect("reads");
			let shows = (view.iter())
				.flat_map(|view| view.values(&password()))
				.flat_map(|value| &value.statements)
				.any(|id| self.trip.secrets.iter().any(|secret| secret.id == *id));
			check!(
				self,
				!shows,
				"rule 8: {}, which has no secrets, shows a password",
				NAMES[self.infected]
			);
		}
	}

	/// The contents that the changes which `of` picks state.
	fn stated_contents(&self, of: impl Fn(usize, &Fact) -> bool) -> BTreeSet<Hash> {
		(self.trip.facts.iter().enumerate())
			.filter(|(place, fact)| of(*place, fact))
			.flat_map(|(_, fact)| &fact.payload)
			.flat_map(|payload| asserted(payload.all_operations()))
			.filter_map(|said| match said.value {
				nibkeep_model::Value::Blob { hash, .. } => Some(hash),
				_ => None,
			})
			.collect()
	}

	/// Whether a purge that counted on a device at one of its checks took a version with this
	/// content, or a sealed blob.
	fn took(&self, device: usize, content: &Hash) -> bool {
		let counted: Vec<&Fact> = (self.trip.facts.iter())
			.filter(|fact| self.purges_taken.contains(&(device, fact.id)))
			.collect();
		let purged: BTreeSet<ChangeId> = (counted.iter())
			.flat_map(|fact| fact.purges.changes.iter().copied())
			.collect();
		counted.iter().any(|fact| !fact.purges.blobs.is_empty())
			|| (self.stated_contents(|_, fact| purged.contains(&fact.id))).contains(content)
	}

	/// Rules 9 and 10: a device goes on reading each content that it could read while a change
	/// that counts states it, unless a purge that counted there, now or at an earlier check,
	/// took a version with that content, or a sealed blob, and never reads another for it.
	/// What a purge took that is set aside comes back at a later sync
	/// ([`Run::check_all_came`]). So does what a purge of the infected device's took that came
	/// in one sync with the infected one's end, as it may have come first.
	fn check_contents(&mut self, device: usize, seen: &Seen) {
		let name = NAMES[device];
		let trip = self.facts.trip;
		let judge = Judge::new(&self.trip, seen);
		let purging =
			|fact: &&Fact| !fact.purges.changes.is_empty() || !fact.purges.blobs.is_empty();
		let held: BTreeSet<ChangeId> = (self.trip.facts.iter().enumerate())
			.filter(|(place, _)| seen.held.contains(*place))
			.map(|(_, fact)| fact.id)
			.collect();
		let before = (self.held_before.insert(device, held.clone())).unwrap_or_default();
		let came = |id: &ChangeId| held.contains(id) && !before.contains(id);
		let infected = self.keys[self.infected].id();
		let came_with_the_end = |fact: &Fact| {
			let ends = self.ended.get(&trip);
			fact.author == infected
				&& came(&fact.id)
				&& ends.is_some_and(|ends| ends.iter().any(came))
		};
		self.purges_taken.extend(
			(self.trip.facts.iter().enumerate())
				.filter(|(place, fact)| {
					purging(fact) && (judge.counts(*place) || came_with_the_end(fact))
				})
				.map(|(_, fact)| (device, fact.id)),
		);
		let stated = self.stated_contents(|place, _| judge.counts(place));
		let mut read = Vec::new();
		for content in self.contents.keys().copied().collect::<Vec<_>>() {
			let content = &content;
			let bytes = (self.devices[device].file_content(trip, content, u64::MAX))
				.unwrap_or_else(|error| {
					self.fail(&format!("rule 9: {name} fails to read {content}: {error}"))
				});
			let Some(bytes) = bytes else {
				if !self.could_read.contains(&(device, *content)) || self.took(device, content) {
					continue;
				}
				if !stated.contains(content) {
					// A change that states it may count again, and then it must be readable.
					read.push((device, *content));
					continue;
				}
				// Whether it reads again once the device checked its files, as where a copy
				// that opens to something else stood before a good one.
				let sound =
					(self.devices[device].verify(self.at + 100_000)).map(|found| found.is_sound());
				let again = self.devices[device].file_content(trip, content, u64::MAX);
				let again = matches!(again, Ok(Some(_)));
				let sealed: Vec<Hash> = (self.forger.blob_keys.iter())
					.filter(|(of, ..)| *of == trip)
					.map(|(_, sealed, _)| *sealed)
					.collect();
				self.fail(&format!(
					"rule 9: {name} no longer reads {content}, which no purge took (after a \
					 check, which found it sound {sound:?}, it reads it: {again}; the infected \
					 device sealed {sealed:?}): {}",
					self.told_of(seen, |fact| self.states(fact, content))
				));
			};
			check!(
				self,
				Hash::of(&bytes) == *content,
				"rule 9: {name} reads something else for {content}"
			);
			read.push((device, *content));
		}
		for content in &self.forger.promised {
			let bytes = self.devices[device].file_content(trip, content, u64::MAX);
			check!(
				self,
				matches!(bytes, Ok(None)),
				"rule 9: {name} reads something for {content}, which nobody has"
			);
		}
		self.read_once.extend(read.iter().copied());
		self.could_read.retain(|(of, _)| *of != device);
		self.could_read.extend(read);
	}

	/// The governing changes of a space since the run began, for a report: whether the device
	/// holds and counts each, and whether the change at `place` is before it or after it.
	fn told_of_governing(&self, place: usize, judge: &Judge<'_>, seen: &Seen) -> String {
		let story = judge.story;
		let mut lines = String::new();
		for (other, governing) in story.facts.iter().enumerate() {
			if governing.governs && governing.at.millis() > self.facts.at {
				let _ = write!(
					lines,
					"{} held {}, counts {}, before it {}, after it {}",
					self.told(governing),
					seen.held.contains(other),
					judge.counts(other),
					story.builds_on(place, other),
					story.builds_on(other, place)
				);
			}
		}
		lines
	}

	/// Whether a change states a content, purged one that does, or purged a sealed blob.
	fn states(&self, fact: &Fact, content: &Hash) -> bool {
		let says = |fact: &Fact| {
			(fact.payload.iter())
				.flat_map(|payload| asserted(payload.all_operations()))
				.any(|statement| statement.value.as_content() == Some(*content))
		};
		says(fact)
			|| !fact.purges.blobs.is_empty()
			|| (fact.purges.changes.iter())
				.filter_map(|purged| self.trip.fact(purged))
				.any(says)
	}

	/// The changes of the shared space that `says` picks, for a report: who wrote each, what
	/// it was made up for, and what became of it on the device.
	fn told_of(&self, seen: &Seen, says: impl Fn(&super::story::Fact) -> bool) -> String {
		let mut lines = String::new();
		for (place, fact) in self.trip.facts.iter().enumerate() {
			if !says(fact) || !seen.held.contains(place) {
				continue;
			}
			let by = (self.keys.iter()).position(|key| key.id() == fact.author);
			let state = if seen.idle.contains(place) {
				"adds nothing"
			} else if seen.counted.contains(place) {
				"counts"
			} else {
				"is set aside"
			};
			let _ = write!(
				lines,
				"\n    {} by {} at {} {state}: {}; purges {:?}, restores {:?}, {:?}",
				fact.id,
				by.map_or("a key of its making", |by| NAMES[by]),
				fact.at.millis(),
				fact.forged.as_deref().unwrap_or("honest"),
				fact.purges,
				fact.restores,
				fact.payload,
			);
		}
		lines
	}

	/// What a device shows of the shared space, but for what only some may see.
	pub(super) fn shown(&self, device: usize) -> Shown {
		let trip = self.facts.trip;
		let library = &self.devices[device];
		let members = (library.members(trip).expect("lists").into_iter())
			.map(|member| {
				let mut replicas: Vec<_> = (member.replicas.iter())
					.map(|found| (found.record, found.revoked, found.dropped, found.ai_agent))
					.collect();
				replicas.sort_unstable();
				(
					member.record,
					member.name.unwrap_or_default(),
					member.role,
					replicas,
				)
			})
			.collect();
		let groups = (library.space_groups(trip).expect("lists").into_iter())
			.map(|group| (group.record, group.role, group.agreed))
			.collect();
		let mut values = BTreeMap::new();
		for entity in self.facts.notes.iter().chain(&self.facts.files) {
			let view = library.entity(trip, *entity, this_day()).expect("reads");
			for field in view.iter().flat_map(|view| &view.fields) {
				let shown = field
					.values
					.iter()
					.map(|value| encoded(&value.value))
					.collect();
				values.insert((*entity, field.field.clone()), shown);
			}
		}
		Shown {
			members,
			groups,
			values,
		}
	}

	/// Rule 1: two honest devices that hold the same changes decide and show the same.
	pub(super) fn check_alike(&mut self, a: usize, b: usize) {
		for space in [self.facts.trip, self.facts.household] {
			let (first, second) = (self.seen(a, space), self.seen(b, space));
			if first.held != second.held || first.complete != second.complete {
				self.saw("two honest devices held different changes after a sync");
				return;
			}
			check!(
				self,
				first.counted == second.counted,
				"rule 1: {} and {} hold the same changes of a space, and let others count: {:?}",
				NAMES[a],
				NAMES[b],
				(self.story(space).facts.iter().enumerate())
					.filter(|(place, _)| {
						first.counted.contains(*place) != second.counted.contains(*place)
					})
					.map(|(_, fact)| (fact.id, fact.forged.clone()))
					.collect::<Vec<_>>()
			);
		}
		let (first, second) = (self.shown(a), self.shown(b));
		check!(
			self,
			first == second,
			"rule 1: {} shows {first:?}, and {} {second:?}",
			NAMES[a],
			NAMES[b]
		);
		self.saw("two honest devices agreed");
	}

	/// Rule 1: what counts does not turn on the order in which the changes came. The
	/// household's log and the shared space's, taken anew in another order, decide as Ada's
	/// laptop did.
	pub(super) fn check_other_orders(&mut self) {
		for _ in 0..2 {
			self.taken_in_another_order();
		}
		self.saw("the changes were taken in another order");
	}

	/// The logs of the household and of the shared space as Ada's laptop holds them, taken
	/// anew, and checked against its own.
	pub(super) fn taken_in_another_order(&mut self) -> [Log; 2] {
		let Facts {
			trip, household, ..
		} = self.facts;
		let of_group = self.parcels(LAPTOP, household);
		let of_trip = self.parcels(LAPTOP, trip);
		let group = self.replay(household, &of_group, None);
		let shared = self.replay(trip, &of_trip, Some(&group));
		[group, shared]
	}

	/// The changes of a space as a device holds them.
	fn parcels(&mut self, device: usize, space: SpaceId) -> Vec<Parcel> {
		let ids: Vec<ChangeId> = (self.holdings(device, space).into_iter())
			.filter_map(|holding| match holding {
				Holding::Change { id, .. } => Some(id),
				_ => None,
			})
			.collect();
		let peer = Peer::Replica(self.keys[device].short());
		let at = self.at;
		let now = || at;
		let syncing = Syncing::new(&mut self.devices[device], &now);
		(ids.into_iter())
			.map(|id| (syncing.parcel(space, &peer, id).expect("reads")).expect("holds it"))
			.collect()
	}

	/// Takes the changes of a space into a new log, each after those it builds on and
	/// otherwise in an order drawn anew, and holds it against Ada's laptop. The log follows
	/// `group`.
	fn replay(&mut self, space: SpaceId, parcels: &[Parcel], group: Option<&Log>) -> Log {
		let (_, keys) = self.keys_of(LAPTOP, space);
		let (_, group_keys) = self.keys_of(LAPTOP, self.facts.household);
		let mut log = Log::new(space, Clock::new(DRIFT));
		let mut left: Vec<Parcel> = parcels.to_vec();
		// A change by a key that nothing it holds lists yet is refused, and comes again.
		let mut refused = Vec::new();
		let mut quiet = false;
		while !quiet {
			quiet = true;
			if let Some(group) = group {
				let followed = group.followed(&group_keys).expect("reads");
				log.follow(vec![followed], &keys).expect("follows");
			}
			while !left.is_empty() {
				let next = left.swap_remove(self.below(left.len()));
				match log.receive(next.clone(), &keys, self.at) {
					Ok(_) => quiet = false,
					Err(_) => refused.push(next),
				}
			}
			left.append(&mut refused);
		}
		let aside: BTreeSet<ChangeId> = (log.set_aside_changes().expect("reads").into_iter())
			.chain(left.iter().map(Parcel::id))
			.collect();
		let there: BTreeSet<ChangeId> = (self.devices[LAPTOP].set_aside_in(space))
			.expect("lists")
			.into_iter()
			.map(|aside| aside.change)
			.collect();
		let differ: Vec<_> = (aside.symmetric_difference(&there))
			.map(|id| {
				let forged = self
					.story(space)
					.fact(id)
					.and_then(|fact| fact.forged.clone());
				(*id, there.contains(id), forged)
			})
			.collect();
		check!(
			self,
			differ.is_empty(),
			"rule 1: taken in another order, other changes of {space} are set aside than on {}, \
			 which these are or are not: {differ:?}",
			NAMES[LAPTOP]
		);
		log
	}
}
