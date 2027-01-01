//! Seeded simulations of an infected device in a space with members: people share a space,
//! with a group in it, while the device of one of them turned against the others. It writes
//! whatever its keys can sign, wrap and seal ([`forging`]), and syncs it with their devices.
//!
//! - **The people.** Ada, an admin, with a laptop and a phone; Ben, an editor; Cleo, a
//!   viewer; and Dan, who is an editor through the group. The infected device is Ada's phone,
//!   or Ben's, Cleo's or Dan's, by the seed. Ada's laptop is honest, and ends it in the
//!   middle of each run.
//! - **What it hits.** The honest devices write and purge titles, passwords and versions of a
//!   file, which has recipes and a pack from the start.
//! - **What is checked.** After every step, what the safety rules of the log's specification
//!   ask (section 13), by what is right: the simulation keeps an account of its own of what
//!   everyone wrote, and works out what the rules say of it ([`story`]). Each check names its
//!   rule.
//!
//! It is a simulation of its own, beside `infected_simulation.rs`: that one has two or three
//! devices of one person, whose changes all count alike, and mailboxes and places besides.
//! Here the question is who may do what, which that one's checks do not ask.
//!
//! `NIBKEEP_SIMULATION_SEED` and the other variables work as they do there. In a debug build
//! a run takes long, so many are run with `--profile checked`.

mod checks;
mod forging;
mod story;
mod world;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::PathBuf;

use forging::{Context, Forger};
use nibkeep_base::{Hash, SpaceId, StatementId};
use nibkeep_crypto::VerifyingKey;
use nibkeep_governance::{Anchor, Role};
use nibkeep_keys::KeyFile;
use nibkeep_log::{ChangeId, Parcel, SpaceKeys, WrappedBlobKey};
use nibkeep_model::{Value, fields};
use nibkeep_node::{Edit, Library, NodeError, Syncing};
use nibkeep_sync::{Holder as _, Holding, Peer};
use nibkeep_testkit::{TestRng, noise};
use story::{Holder, Secret, Seen, Story, asserted};
use world::{
	BEN, CLEO, DAN, Facts, LAPTOP, NAMES, PHONE, SECRETS_UNLOCKER, UNLOCKER, World, password, title,
};

use crate::common::in_process::settle;
use crate::common::infected::{date, sync_infected};
use crate::common::kinds::{self, Kinds};
use crate::common::{own_key, replica_folder, replica_keys, sync_in_memory, this_day, today};

/// How many runs there are ordinarily, with one seed each.
const RUNS: u64 = 8;

/// How many steps each run takes.
const STEPS: usize = 18;

/// How many things the infected device makes up before each of its syncs.
const FORGED_AT_ONCE: usize = 8;

/// What the runs are to come to, so that no check passes for want of anything to check.
const SITUATIONS: [&str; 14] = [
	"a change that the infected device made up counted",
	"a change that the infected device made up was set aside",
	"a change that the infected device made up was not taken",
	"an honest change was set aside",
	"two honest devices agreed",
	"a device without the secrets showed none",
	"a password sealed to a key that a device lacks was not shown",
	"the infected device was ended",
	"an honest device refused the infected one",
	"an honest device synced with the infected one after its end",
	"an honest device purged something",
	"an honest device wrote after the end",
	"an honest device wrapped the key of a blob after the end",
	"the changes were taken in another order",
];

/// The kinds of statements, of operations and of parts of a change that the infected device
/// writes over the ordinary runs: all that the engine has.
pub(crate) const WRITTEN: [&str; 57] = [
	"org.nibkeep.accepted",
	"org.nibkeep.ai-agent",
	"org.nibkeep.ai-agents",
	"org.nibkeep.anchor",
	"org.nibkeep.claim",
	"org.nibkeep.encryption-key",
	"org.nibkeep.group",
	"org.nibkeep.group-key",
	"org.nibkeep.join-request",
	"org.nibkeep.joined",
	"org.nibkeep.kept-out",
	"org.nibkeep.listing",
	"org.nibkeep.made-for",
	"org.nibkeep.mailbox",
	"org.nibkeep.new-spaces",
	"org.nibkeep.owner",
	"org.nibkeep.recovery-entry",
	"org.nibkeep.recovery-key",
	"org.nibkeep.recovery-listing",
	"org.nibkeep.recovery-revoked",
	"org.nibkeep.rejected",
	"org.nibkeep.revoked",
	"org.nibkeep.role",
	"org.nibkeep.secret-field",
	"org.nibkeep.secrets-encryption-key",
	"org.nibkeep.secrets-from",
	"org.nibkeep.secrets-key",
	"org.nibkeep.seen",
	"org.nibkeep.signing-key",
	"org.nibkeep.space-choice",
	"org.nibkeep.space-entry",
	"org.nibkeep.space-key",
	"org.nibkeep.space-kind",
	"org.nibkeep.user-id",
	"org.nibkeep.withdrawn",
	"an assertion",
	"an assertion of the earlier form",
	"a retraction",
	"a retraction of the earlier form",
	"a retraction of secret statements",
	"an operation of an unknown kind",
	"no parents",
	"parents",
	"an ordinary change",
	"a governing change",
	"purged changes",
	"purged statements",
	"purged blobs",
	"restored changes",
	"restored statements",
	"restored blobs",
	"hashes of record keys",
	"operations",
	"sealed statements",
	"operations stated again",
	"sealed statements stated again",
	"a recipe",
];

/// One run.
struct Run {
	seed: u64,
	rng: TestRng,
	devices: Vec<Library>,
	facts: Facts,
	folder: PathBuf,
	/// The device that turned against the others.
	infected: usize,
	forger: Forger,
	/// The kinds of what the infected device made up that it sent so far.
	sent: Kinds,
	trip: Story,
	household: Story,
	/// The keys of the devices, by their places.
	keys: Vec<VerifyingKey>,
	/// The spaces that each device is to hold.
	homes: Vec<BTreeSet<SpaceId>>,
	/// The keys that the honest devices hold of the two spaces together, by which their
	/// changes are read: any of them makes a new key where its newest is not safe, and writes
	/// under it before another has it.
	readers: BTreeMap<SpaceId, SpaceKeys>,
	/// The statement that adds the group to the shared space.
	addition: StatementId,
	/// The changes by which Ada's laptop ended the infected device, by their spaces.
	ended: BTreeMap<SpaceId, BTreeSet<ChangeId>>,
	/// The contents of the file's versions that honest devices wrote, and which device could
	/// read which at the last check.
	contents: BTreeMap<Hash, Vec<u8>>,
	could_read: BTreeSet<(usize, Hash)>,
	/// Which device read which of them at any check.
	read_once: BTreeSet<(usize, Hash)>,
	/// The purges that counted on each device at one of its checks.
	purges_taken: BTreeSet<(usize, ChangeId)>,
	/// The wrapped keys of sealed blobs that any device had at a check.
	blob_keys: Vec<(Hash, WrappedBlobKey)>,
	/// The honest devices that held the end of the infected one at their last check.
	knew_the_end: BTreeSet<usize>,
	/// The keys of the honest ones' passwords that each device had: which change sealed each.
	had_keys: BTreeSet<(usize, ChangeId, StatementId)>,
	/// The copy of the file that Ada's laptop edits.
	checkout: Option<nibkeep_node::CheckedOut>,
	at: u64,
	log: Vec<String>,
	seen: BTreeMap<&'static str, usize>,
}

macro_rules! check {
	($run:expr, $condition:expr, $($message:tt)+) => {
		if !$condition {
			$run.fail(&format!($($message)+));
		}
	};
}
use check;

impl Run {
	fn new(seed: u64) -> Self {
		let World {
			devices,
			facts,
			folder,
		} = World::copy(&format!("infected member simulation {seed}"));
		let rng = TestRng::new(&format!("infected member simulation {seed}"));
		let infected = [PHONE, BEN, CLEO, DAN][usize::try_from(seed % 4).expect("small")];
		let keys: Vec<VerifyingKey> = devices.iter().map(own_key).collect();
		let holder = |record, through_group| Holder {
			record,
			through_group,
			agent: false,
			listed_by: None,
			listed_truly: true,
		};
		let mut trip = Story::new(facts.trip, Some(facts.group_record));
		trip.people.extend(facts.people);
		for (device, person) in [(LAPTOP, 0), (PHONE, 0), (BEN, 1), (CLEO, 2)] {
			let whose = holder(facts.people[person], false);
			trip.holders.insert(keys[device].id(), whose);
		}
		(trip.holders).insert(keys[DAN].id(), holder(facts.in_group[1], true));
		let mut household = Story::new(facts.household, None);
		household.people.extend(facts.in_group);
		for (device, person) in [(LAPTOP, 0), (PHONE, 0), (DAN, 1)] {
			let whose = holder(facts.in_group[person], false);
			household.holders.insert(keys[device].id(), whose);
		}
		let homes = devices
			.iter()
			.map(|library| library.spaces().into_iter().collect())
			.collect();
		let contents = facts
			.contents
			.iter()
			.map(|content| (Hash::of(content), content.clone()))
			.collect();
		let mut run = Self {
			seed,
			rng,
			infected,
			forger: Forger::new(TestRng::new(&format!("the infected device of {seed}"))),
			sent: Kinds::new(),
			trip,
			household,
			keys,
			homes,
			readers: BTreeMap::new(),
			addition: StatementId::from_bytes([0; 16]),
			ended: BTreeMap::new(),
			contents,
			could_read: BTreeSet::new(),
			read_once: BTreeSet::new(),
			purges_taken: BTreeSet::new(),
			blob_keys: Vec::new(),
			knew_the_end: BTreeSet::new(),
			had_keys: BTreeSet::new(),
			checkout: None,
			at: facts.at,
			log: vec![format!("{} is infected", NAMES[infected])],
			seen: BTreeMap::new(),
			devices,
			facts,
			folder,
		};
		run.learn(LAPTOP);
		run.addition = (run.trip.facts.iter())
			.filter_map(|fact| fact.payload.as_ref())
			.flat_map(|payload| asserted(&payload.operations))
			.find(|said| said.field == fields::GROUP)
			.expect("the group was added")
			.id;
		run.learn_secrets(LAPTOP, None);
		run
	}

	fn fail(&self, message: &str) -> ! {
		let mut report = format!(
			"infected member simulation seed {} failed: {message}\nlast steps:\n",
			self.seed
		);
		let shown = if std::env::var("NIBKEEP_SIMULATION_DEBUG").is_ok() {
			self.log.len()
		} else {
			16
		};
		for line in self.log.iter().rev().take(shown).rev() {
			let _ = writeln!(report, "  {line}");
		}
		let _ = write!(
			report,
			"repeat it with NIBKEEP_SIMULATION_SEED={}",
			self.seed
		);
		panic!("{report}");
	}

	fn saw(&mut self, situation: &'static str) {
		*self.seen.entry(situation).or_default() += 1;
	}

	fn below(&mut self, count: usize) -> usize {
		let count = u64::try_from(count).expect("small");
		usize::try_from(u64::from_be_bytes(self.rng.bytes()) % count).expect("small")
	}

	fn tick(&mut self) -> u64 {
		self.at += 1_000;
		self.at
	}

	fn story(&self, space: SpaceId) -> &Story {
		if space == self.facts.trip {
			&self.trip
		} else {
			&self.household
		}
	}

	fn story_mut(&mut self, space: SpaceId) -> &mut Story {
		if space == self.facts.trip {
			&mut self.trip
		} else {
			&mut self.household
		}
	}

	/// The honest devices.
	fn honest(&self) -> Vec<usize> {
		(0..self.devices.len())
			.filter(|device| *device != self.infected)
			.collect()
	}

	/// What a device's library says it holds of a space.
	fn holdings(&mut self, device: usize, space: SpaceId) -> Vec<Holding> {
		let at = self.at;
		let now = || at;
		(Syncing::new(&mut self.devices[device], &now).holdings(space)).expect("reads")
	}

	/// The keys of a space that a device holds in its files, with those of its secrets.
	fn keys_of(&self, device: usize, space: SpaceId) -> (nibkeep_keys::ReplicaKeys, SpaceKeys) {
		let directory = self.folder.join(NAMES[device]).join(".nib");
		let (replica, mut keys) = replica_keys(&directory, &UNLOCKER, space);
		if self.devices[device].secrets_unlocked(space) {
			let file = KeyFile::read(&replica_folder(&directory).join("keys.cbor")).expect("reads");
			let secrets = file
				.secrets(&file.unlock_secrets(&SECRETS_UNLOCKER).expect("unlocks"))
				.expect("opens");
			for (number, key) in secrets.spaces.get(&space).into_iter().flatten() {
				keys.insert_secrets(*number, key.clone());
			}
		}
		(replica, keys)
	}

	/// Takes into the stories the changes that a device holds and that are not in them yet.
	fn learn(&mut self, device: usize) {
		for space in [self.facts.trip, self.facts.household] {
			let new: Vec<ChangeId> = (self.holdings(device, space).iter())
				.filter_map(|holding| match holding {
					Holding::Change { id, .. } if self.story(space).place(id).is_none() => {
						Some(*id)
					}
					_ => None,
				})
				.collect();
			if new.is_empty() {
				continue;
			}
			let peer = Peer::Replica(self.keys[device].short());
			let at = self.at;
			let now = || at;
			let syncing = Syncing::new(&mut self.devices[device], &now);
			let mut parcels: Vec<Parcel> = (new.into_iter())
				.map(|id| (syncing.parcel(space, &peer, id).expect("reads")).expect("holds it"))
				.collect();
			drop(syncing);
			let (_, mut keys) = self.keys_of(LAPTOP, space);
			for other in self.honest() {
				if self.homes[other].contains(&space) {
					for (number, key) in self.keys_of(other, space).1.space_keys() {
						keys.insert(number, key.clone());
					}
				}
			}
			self.readers.insert(space, keys);
			let keys = &self.readers[&space];
			let story = if space == self.facts.trip {
				&mut self.trip
			} else {
				&mut self.household
			};
			story.read_again(keys);
			let first = story.facts.len();
			while !parcels.is_empty() {
				let before = parcels.len();
				parcels.retain(|parcel| {
					let known = story.knows_past_of(parcel);
					if known {
						story.add(parcel, keys, None);
					}
					!known
				});
				assert!(
					parcels.len() < before,
					"a device holds what its changes build on"
				);
			}
			let settled: Vec<String> = (self.story(space).facts[first..].iter())
				.map(|fact| self.told(fact).chars().take(420).collect())
				.collect();
			self.log
				.push(format!("  new on {}:{}", NAMES[device], settled.concat()));
		}
		self.learn_the_end();
	}

	/// Notes the changes of the group that end Dan, for the shared space, with those that
	/// build on them.
	fn learn_the_end(&mut self) {
		let household = &self.household;
		let may_end = household.may_end_someone();
		self.trip.may_end_in_group = household.with_what_builds_on(&may_end);
		if let Some(ends) = self.ended.get(&self.facts.household) {
			let ends: Vec<usize> = (ends.iter().filter_map(|id| household.place(id)))
				.filter(|place| may_end.contains(place))
				.collect();
			self.trip.ends_in_group = household.with_what_builds_on(&ends);
			// Of those that it may infect, Dan alone is in the shared space through the group.
			self.trip.ended_in_group = (self.infected == DAN).then_some(self.facts.in_group[1]);
		}
	}

	/// Notes the passwords that a device which opens them shows, or the one that it just
	/// wrote, under the IDs that its changes seal.
	fn learn_secrets(&mut self, device: usize, written: Option<(nibkeep_base::EntityId, String)>) {
		let known: BTreeSet<StatementId> = self.trip.secrets.iter().map(|known| known.id).collect();
		let of = |id: StatementId, sealed_in: ChangeId, entity, value| Secret {
			id,
			sealed_in,
			entity,
			field: password(),
			value,
			sealed_to: None,
			wrapped: None,
		};
		if let Some((entity, text)) = written {
			let new: Vec<Secret> = (self.trip.facts.iter())
				.filter(|fact| fact.author == self.keys[device].id())
				.flat_map(|fact| fact.seals.iter().map(|id| (*id, fact.id)))
				.filter(|(id, _)| !known.contains(id))
				.map(|(id, change)| of(id, change, entity, Value::Text(text.clone())))
				.collect();
			self.trip.secrets.extend(new);
			return;
		}
		for entity in self.facts.logins.clone() {
			let view = (self.devices[device].entity(self.facts.trip, entity, this_day()))
				.expect("reads")
				.expect("a login");
			for value in view.values(&password()) {
				let id = value.statement;
				let sealing = (self.trip.facts.iter()).find(|fact| fact.seals.contains(&id));
				let change = sealing.expect("a change seals it").id;
				let secret = of(id, change, entity, value.value.clone());
				self.trip.secrets.push(secret);
			}
		}
	}

	/// Which of a space's changes a device holds, and which count there.
	fn seen(&mut self, device: usize, space: SpaceId) -> Seen {
		let holdings = self.holdings(device, space);
		let household = self.facts.household;
		let of_group: BTreeSet<ChangeId> = if space == self.facts.trip {
			(self.holdings(device, household).into_iter())
				.filter_map(|holding| match holding {
					Holding::Change { id, .. } => Some(id),
					_ => None,
				})
				.collect()
		} else {
			BTreeSet::new()
		};
		let aside: BTreeSet<ChangeId> = (self.devices[device].set_aside_in(space))
			.expect("lists")
			.into_iter()
			.map(|aside| aside.change)
			.collect();
		let epochs: BTreeSet<u64> = self.keys_of(device, space).1.epochs().collect();
		let story = self.story(space);
		let mut seen = Seen::default();
		for holding in holdings {
			let Holding::Change { id, complete, .. } = holding else {
				continue;
			};
			let place = story.place(&id).expect("was learnt");
			seen.held.insert(place);
			let fact = &story.facts[place];
			let lacks = |anchor: Anchor| {
				anchor.group == household
					&& (anchor.changes.iter()).any(|change| !of_group.contains(change))
			};
			if space == self.facts.trip && fact.anchors().any(lacks) {
				seen.unfinished.insert(place);
			}
			let complete = complete && epochs.contains(&fact.epoch);
			if complete {
				seen.complete.insert(place);
			}
			if fact.governs && (!complete || fact.payload.is_none()) {
				seen.idle.insert(place);
			} else if !aside.contains(&id) {
				seen.counted.insert(place);
			}
		}
		seen
	}

	/// One step: honest work, a sync between honest devices, or a sync of the infected one
	/// with what it made up. Ada's laptop ends it when two thirds of the run are over.
	fn step(&mut self, step: usize) {
		if step == STEPS * 2 / 3 {
			self.end_the_infected_one();
			return;
		}
		match step % 3 {
			0 => {
				for _ in 0..2 {
					self.work();
				}
			}
			1 => {
				let honest = self.honest();
				let device = honest[self.below(honest.len())];
				self.infected_sync(device);
			}
			_ => {
				let mut honest = self.honest();
				let a = honest.remove(self.below(honest.len()));
				let b = honest[self.below(honest.len())];
				self.honest_sync(a, b);
			}
		}
	}

	/// An honest device writes something: a title, a password or a version of a file, or
	/// purges one.
	fn work(&mut self) {
		let at = self.tick();
		let trip = self.facts.trip;
		let writers: Vec<usize> = (self.honest().into_iter())
			.filter(|device| {
				let role = self.devices[*device].own_role(trip);
				role.is_ok_and(|role| role >= Role::Editor)
			})
			.collect();
		let device = writers[self.below(writers.len())];
		let which = self.below(2);
		let word = format!("word {at}");
		let text = vec![Value::Text(word.clone())];
		let opens = self.devices[device].secrets_unlocked(trip);
		let doing = self.below(10);
		let note = self.facts.notes[which];
		let login = self.facts.logins[which];
		let mut rng = TestRng::new(&format!("{} works at {at}", self.seed));
		let library = &mut self.devices[device];
		let mut written = None;
		let (what, done): (&str, Result<(), NodeError>) = match doing {
			0..=3 => {
				let edits = vec![Edit::Set(title(), text)];
				let done = library.edit_entity(trip, note, edits, &today(), at, &mut rng);
				("sets a title", done.map(drop))
			}
			4..=6 if opens => {
				let edits = vec![Edit::Set(password(), text)];
				let done = library.edit_entity(trip, login, edits, &today(), at, &mut rng);
				written = Some((login, word));
				("sets a password", done.map(drop))
			}
			7 => {
				let done = library.purge(trip, note, &title(), None, at, &mut rng);
				if done.is_ok() {
					*self
						.seen
						.entry("an honest device purged something")
						.or_default() += 1;
				}
				// A title that is gone already, or one that others wrote, is not purged.
				("purges a title", done.map(|_| ()).or(Ok(())))
			}
			_ => {
				self.save_a_version(at, |content| {
					let start = usize::try_from(at / 1_000).expect("small") % (content.len() - 200);
					let text = noise(&format!("saved at {at}"), 200);
					content[start..start + 200].copy_from_slice(&text);
				});
				return;
			}
		};
		self.log.push(format!("{at}: {} {what}", NAMES[device]));
		if let Err(error) = done {
			self.fail(&format!("{} could not work: {error}", NAMES[device]));
		}
		self.learn(device);
		if written.is_some() {
			self.learn_secrets(device, written);
		}
		self.check_device(device);
	}

	/// Ada's laptop saves a version of the file, with this edit.
	fn save_a_version(&mut self, at: u64, edit: impl FnOnce(&mut Vec<u8>)) {
		let trip = self.facts.trip;
		let mut rng = TestRng::new(&format!("{} saves at {at}", self.seed));
		let library = &mut self.devices[LAPTOP];
		if self.checkout.is_none() {
			let out = self.folder.join("edited");
			std::fs::create_dir_all(&out).expect("makes the folder");
			let checkout = library
				.checkout(trip, self.facts.files[1], &out, at, &mut rng)
				.expect("checks out");
			self.checkout = Some(checkout);
		}
		let checkout = self.checkout.as_ref().expect("checked out");
		let mut content = std::fs::read(&checkout.path).expect("reads");
		edit(&mut content);
		std::fs::write(&checkout.path, &content).expect("edits");
		date(&checkout.path, at);
		// The infected device may have stated a version since, which this one then replaces.
		library
			.record_edits(trip, checkout.checkout, true, at, &mut rng)
			.expect("records");
		self.log
			.push(format!("{at}: {} saves a version", NAMES[LAPTOP]));
		self.contents.insert(Hash::of(&content), content);
		self.check_device(LAPTOP);
	}

	/// Two honest devices sync, and then agree.
	fn honest_sync(&mut self, a: usize, b: usize) {
		let at = self.tick();
		self.log
			.push(format!("{at}: {} syncs with {}", NAMES[a], NAMES[b]));
		let [first, second] = self.devices.get_disjoint_mut([a, b]).expect("two devices");
		let (first, second) = sync_in_memory(first, second, at, (a, b));
		let failed: Vec<String> = [(a, first), (b, second)]
			.into_iter()
			.filter_map(|(device, synced)| Some((device, synced.err()?)))
			.map(|(device, error)| format!("{} failed to sync: {error:?}", NAMES[device]))
			.collect();
		if !failed.is_empty() {
			let (_, a_keys) = self.keys_of(a, self.facts.trip);
			let (_, b_keys) = self.keys_of(b, self.facts.trip);
			self.learn(LAPTOP);
			let epochs: Vec<_> = (self.trip.facts.iter())
				.filter(|fact| fact.epoch != 0)
				.map(|fact| {
					format!(
						"\n {} {} {} {:?} {:?}",
						fact.id, fact.epoch, fact.governs, fact.forged, fact.payload
					)
				})
				.collect();
			let gives: Vec<_> = (self.trip.facts.iter())
				.filter(|fact| format!("{:?}", fact.payload).contains("org.nibkeep.space-key"))
				.map(|fact| {
					format!(
						"\n {} {} {} {:?}",
						fact.id, fact.epoch, fact.governs, fact.forged
					)
				})
				.collect();
			let seen = self.seen(b, self.facts.trip);
			let aside: Vec<_> = self
				.trip
				.facts
				.iter()
				.enumerate()
				.filter(|(place, _)| seen.held.contains(*place))
				.map(|(place, fact)| {
					(
						fact.id,
						seen.counted.contains(place),
						seen.idle.contains(place),
					)
				})
				.filter(|(id, _, _)| gives.iter().any(|g| g.contains(&id.to_string())))
				.collect();
			self.fail(&format!(
				"{failed:?}; {} has {:?}, {} has {:?}; epochs {}; gives {}; seen {aside:?}",
				NAMES[a],
				a_keys.epochs().collect::<Vec<_>>(),
				NAMES[b],
				b_keys.epochs().collect::<Vec<_>>(),
				epochs.join(""),
				gives.join("")
			));
		}
		self.check_new_blob_keys(&[a, b]);
		self.check_device(a);
		self.check_device(b);
		self.check_alike(a, b);
	}

	/// The infected device makes things up, in the shared space, and in the group if its
	/// person is in it.
	fn forge(&mut self) {
		let device = self.infected;
		self.learn(device);
		for turn in 0..FORGED_AT_ONCE {
			let in_group = matches!(device, PHONE | DAN) && turn % 4 == 3;
			let space = if in_group {
				self.facts.household
			} else {
				self.facts.trip
			};
			let mut known = Vec::new();
			let mut sealed = Vec::new();
			for holding in self.holdings(device, space) {
				match holding {
					Holding::Change {
						id, millis, depth, ..
					} => known.push((id, millis, depth)),
					Holding::BlobKey { sealed: of, key } => sealed.push((of, key)),
					_ => {}
				}
			}
			known.sort_unstable_by_key(|(id, millis, depth)| (*depth, *millis, *id));
			let (replica, keys) = self.keys_of(device, space);
			let people = if in_group {
				self.facts.in_group.to_vec()
			} else {
				self.facts.people.to_vec()
			};
			let person = match (device, in_group) {
				(PHONE, _) => 0,
				(CLEO, _) => 2,
				_ => 1,
			};
			// Dan has no record in the shared space, but for his device's.
			let me = if device == DAN && !in_group {
				nibkeep_governance::replica_record(space, &self.keys[DAN])
			} else {
				people[person]
			};
			let made = self.forger.made.len();
			let nobody = Forger::new(TestRng::new("nobody"));
			let mut forger = std::mem::replace(&mut self.forger, nobody);
			let story = self.story(space);
			let honest = (self.keys.iter().enumerate())
				.filter(|(other, _)| *other != device)
				.filter_map(|(_, key)| Some((key, story.holders.get(&key.id())?)))
				.filter(|(_, holder)| !holder.through_group)
				.map(|(key, holder)| (key.clone(), holder.record))
				.collect();
			let context = Context {
				space,
				story,
				facts: &self.facts,
				signing: &replica.signing,
				keys: &keys,
				me,
				others: people.into_iter().filter(|person| *person != me).collect(),
				honest,
				known: &known,
				addition: self.addition,
				sealed: &sealed,
				at: self.at,
				bold: self.ended.contains_key(&space),
				admin: device == PHONE,
			};
			let next = forger.forge(&context);
			drop(context);
			self.forger = forger;
			self.log.push(format!("  it plays {next:?} in {space}"));
			self.take_in_what_was_made(made);
		}
	}

	/// Takes what the infected device made up into the stories, from the `first` change on.
	fn take_in_what_was_made(&mut self, first: usize) {
		self.trip.secrets.append(&mut self.forger.secrets);
		for (space, key, holder) in std::mem::take(&mut self.forger.listed) {
			self.story_mut(space).holders.insert(key.id(), holder);
		}
		for made in &self.forger.made[first..] {
			let keys = &self.readers[&made.space];
			let story = if made.space == self.facts.trip {
				&mut self.trip
			} else {
				&mut self.household
			};
			if story.knows_past_of(&made.parcel) {
				story.add(&made.parcel, keys, Some(made.what.clone()));
			}
			self.log
				.push(format!("  {}: it {}", made.parcel.id(), made.what));
		}
	}

	/// The infected device syncs what it made up with an honest one.
	fn infected_sync(&mut self, device: usize) {
		self.forge();
		let at = self.tick();
		let infected = self.infected;
		self.log.push(format!(
			"{at}: the infected device syncs with {}",
			NAMES[device]
		));
		let knew_the_end = self.knows_the_end(device);
		let held: BTreeSet<ChangeId> = self.changes_of(device);
		let asks = (self.facts.diaries.iter())
			.filter(|diary| !self.homes[infected].contains(diary))
			.copied()
			.collect();
		let made = self.forger.made_up(asks);
		let initiates = at / 1_000 % 2 == 0;
		let [bad, good] = (self.devices.get_disjoint_mut([infected, device])).expect("two devices");
		let (came, by_infected, by_honest) = sync_infected((bad, &made), good, initiates, at);
		let settled = by_honest.map(|(synced, known)| settle(good, &synced, &known, (at, device)));
		if let Ok((synced, known)) = by_infected {
			let _ = settle(bad, &synced, &known, (at, infected));
		}
		let sent = made.sent.into_inner().expect("no holder panicked");
		self.sent.extend(sent);
		match settled {
			Ok(Ok(())) => {
				if knew_the_end {
					self.saw("an honest device synced with the infected one after its end");
				}
			}
			Ok(Err(error)) => {
				self.fail(&format!("{} failed to settle: {error}", NAMES[device]));
			}
			Err(error) => {
				self.log.push(format!("  it ended with: {error}"));
				self.saw("an honest device refused the infected one");
			}
		}
		// Rule 7: it gets nothing of a space that its person is not in. Rule 4: once a device
		// knows of its end, it gets nothing that came after, and nothing at all if it was
		// revoked. A member who was removed gets the removal, and what that builds on.
		for (space, changes) in &came {
			check!(
				self,
				self.homes[infected].contains(space),
				"rule 7: {} sent {} a space that nobody let it into",
				NAMES[device],
				NAMES[infected]
			);
			let Some(ends) = self.ended.get(space).filter(|_| knew_the_end) else {
				continue;
			};
			let story = self.story(*space);
			let ends: Vec<usize> = ends.iter().filter_map(|end| story.place(end)).collect();
			let after = changes.iter().find(|id| {
				let place = story.place(id);
				infected == PHONE
					|| !place.is_some_and(|place| {
						(ends.iter()).any(|end| *end == place || story.builds_on(*end, place))
					})
			});
			check!(
				self,
				after.is_none(),
				"rule 4: {} sent {} a change of {space} that its end does not build on: {after:?}",
				NAMES[device],
				NAMES[infected]
			);
		}
		let holds = self.changes_of(device);
		let mut newly_taken = Vec::new();
		let mut untaken = 0;
		for made in &mut self.forger.made {
			let id = made.parcel.id();
			if holds.contains(&id) && !held.contains(&id) && !made.taken {
				made.taken = true;
				newly_taken.push((made.space, made.parcel.clone()));
			}
			untaken += usize::from(!holds.contains(&id));
		}
		if untaken > 0 {
			self.saw("a change that the infected device made up was not taken");
		}
		// Its library takes what another took of what it made up, so that it takes what is
		// built on that.
		let now = || at;
		let peer = Peer::Replica(self.keys[device].short());
		let mut syncing = Syncing::new(&mut self.devices[infected], &now);
		for (space, parcel) in newly_taken {
			let _ = syncing.receive_change(space, &peer, parcel);
		}
		drop(syncing);
		self.check_device(device);
		self.check_what_the_infected_one_shows();
	}

	/// The changes of both spaces that a device holds.
	fn changes_of(&mut self, device: usize) -> BTreeSet<ChangeId> {
		[self.facts.trip, self.facts.household]
			.into_iter()
			.flat_map(|space| self.holdings(device, space))
			.filter_map(|holding| match holding {
				Holding::Change { id, .. } => Some(id),
				_ => None,
			})
			.collect()
	}

	/// A change for a report: who wrote it, when, under which key, and what it holds.
	fn told(&self, fact: &story::Fact) -> String {
		let by = (self.keys.iter()).position(|key| key.id() == fact.author);
		format!(
			"\n    {} by {} at {}, governs {}, under key {}: {}; {:?}",
			fact.id,
			by.map_or("a key of its making", |by| NAMES[by]),
			fact.at.millis(),
			fact.governs,
			fact.epoch,
			fact.forged.as_deref().unwrap_or("honest"),
			fact.payload,
		)
	}

	/// Whether a device holds every change by which the infected one was ended in the shared
	/// space.
	fn knows_the_end(&mut self, device: usize) -> bool {
		let holds = self.changes_of(device);
		!self.ended.is_empty()
			&& (self.ended.values().flatten()).all(|change| holds.contains(change))
	}

	/// Ada's laptop ends the infected device: it revokes it, or removes its person from the
	/// space, or from the group.
	fn end_the_infected_one(&mut self) {
		let at = self.tick();
		let mut rng = TestRng::new(&format!("{} ends it", self.seed));
		let Facts {
			trip,
			household,
			people,
			in_group,
			..
		} = self.facts;
		let before = self.changes_of(LAPTOP);
		let phone = self.keys[PHONE].clone();
		let laptop = &mut self.devices[LAPTOP];
		let ended = match self.infected {
			PHONE => {
				let record = (laptop.replicas().expect("lists").into_iter())
					.find(|replica| replica.signing.as_ref() == Some(&phone))
					.expect("a device of Ada's")
					.id;
				laptop.revoke(&[record], at, &mut rng).map(|_| ())
			}
			BEN => laptop.remove_member(trip, people[1], at, &mut rng),
			CLEO => laptop.remove_member(trip, people[2], at, &mut rng),
			_ => laptop.remove_member(household, in_group[1], at, &mut rng),
		};
		self.log
			.push(format!("{at}: {} ends the infected device", NAMES[LAPTOP]));
		if let Err(error) = ended {
			self.fail(&format!("rule 3: an admin could not end it: {error}"));
		}
		self.learn(LAPTOP);
		for space in [trip, household] {
			let new: BTreeSet<ChangeId> = (self.story(space).facts.iter())
				.filter(|fact| fact.governs && !before.contains(&fact.id))
				.filter(|fact| fact.author == self.keys[LAPTOP].id())
				.map(|fact| fact.id)
				.collect();
			if !new.is_empty() {
				self.ended.insert(space, new);
			}
		}
		self.learn_the_end();
		self.saw("the infected device was ended");
		self.check_device(LAPTOP);
	}

	/// The changes that each honest device holds, of the two spaces, of those that Ada's
	/// laptop counts as in it: the infected device may have ended someone before its own end,
	/// as by withdrawing the group, after which nobody gives them the changes there.
	fn changes_shared(&mut self, honest: &[usize]) -> Vec<(usize, SpaceId, BTreeSet<ChangeId>)> {
		let mut all = Vec::new();
		let logs = self.taken_in_another_order();
		for (space, log) in [self.facts.household, self.facts.trip]
			.into_iter()
			.zip(logs)
		{
			let (_, keys) = self.keys_of(LAPTOP, space);
			for device in honest {
				let key = &self.keys[*device];
				if log.is_removed(key, &keys).expect("reads")
					|| log.is_revoked(key, &keys).expect("reads")
				{
					continue;
				}
				let held = (self.holdings(*device, space).into_iter())
					.filter_map(|holding| match holding {
						Holding::Change { id, .. } => Some(id),
						_ => None,
					})
					.collect();
				all.push((*device, space, held));
			}
		}
		all
	}

	/// The honest devices sync, one saves a version, and they sync until they hold the same,
	/// and agree.
	fn finish(&mut self) {
		let honest = self.honest();
		// Once the others know of the end, a version that is new throughout is saved, which takes
		// a blob of its own, where a small edit goes in its change. So every run comes to the key
		// of a blob that was wrapped after the end, whatever its steps were.
		for device in &honest {
			if *device != LAPTOP {
				self.honest_sync(LAPTOP, *device);
			}
		}
		let at = self.tick();
		self.save_a_version(at, |content| {
			*content = noise(&format!("saved at {at}"), 5_000);
		});
		let mut shared = Vec::new();
		let mut were_alike = false;
		// A device may write a change once it synced, such as a pack in place of what it lost.
		// What a purge destroyed that was set aside comes back at the sync after that.
		for _ in 0..8 {
			for device in &honest {
				if *device != LAPTOP {
					self.honest_sync(LAPTOP, *device);
				}
			}
			shared = self.changes_shared(&honest);
			let alike = shared.iter().all(|(_, space, held)| {
				(shared.iter()).all(|(_, other, theirs)| other != space || held == theirs)
			});
			let again = std::mem::replace(&mut were_alike, alike);
			if alike && again {
				let sharing: Vec<usize> = (shared.iter())
					.filter(|(_, space, _)| *space == self.facts.trip)
					.map(|(device, ..)| *device)
					.collect();
				self.check_all_came(&sharing);
				self.check_other_orders();
				return;
			}
		}
		let of = |space: SpaceId| -> BTreeSet<ChangeId> {
			(shared.iter().filter(|(_, other, _)| *other == space))
				.flat_map(|(.., held)| held.iter().copied())
				.collect()
		};
		let lacking: Vec<_> = (shared.iter())
			.map(|(device, space, held)| {
				let lacks: Vec<ChangeId> = of(*space).difference(held).copied().collect();
				(NAMES[*device], *space, lacks)
			})
			.filter(|(.., lacks)| !lacks.is_empty())
			.collect();
		let told: Vec<String> = [self.facts.trip, self.facts.household]
			.into_iter()
			.flat_map(|space| self.story(space).facts.iter())
			.filter(|fact| (lacking.iter()).any(|(.., lacks)| lacks.contains(&fact.id)))
			.map(|fact| self.told(fact))
			.collect();
		self.fail(&format!(
			"rule 1: the honest devices never came to hold the same changes, and lack: \
			 {lacking:?}{}",
			told.concat()
		));
	}
}

/// Runs one simulation: what it came to, and the kinds of what the infected device wrote and
/// sent.
fn simulate(seed: u64) -> (BTreeMap<&'static str, usize>, Kinds, Kinds) {
	eprintln!("infected member simulation seed {seed}");
	let mut run = Run::new(seed);
	for step in 0..STEPS {
		run.step(step);
	}
	run.finish();
	let folder = run.folder.clone();
	let situations = std::mem::take(&mut run.seen);
	let wrote = std::mem::take(&mut run.forger.wrote);
	let mut sent = std::mem::take(&mut run.sent);
	let keyed = std::mem::take(&mut run.forger.keyed);
	sent.extend((keyed.iter()).map(|kind| kinds::sent_as(kinds::BLOB_KEY, kind)));
	drop(run);
	let _ = std::fs::remove_dir_all(folder);
	(situations, wrote, sent)
}

#[test]
fn members_keep_their_guarantees_whatever_one_of_their_devices_sends() {
	let variable = |name: &str| {
		std::env::var(name)
			.ok()
			.map(|value| value.parse::<u64>().expect("a number"))
	};
	if let Some(seed) = variable("NIBKEEP_SIMULATION_SEED") {
		simulate(seed);
		return;
	}
	let runs = variable("NIBKEEP_SIMULATION_RUNS").unwrap_or(RUNS);
	let first = variable("NIBKEEP_SIMULATION_FIRST_SEED")
		.or_else(|| variable("NIBKEEP_SIMULATION_RUN").map(|run| run * runs))
		.unwrap_or(0);
	let next = std::sync::atomic::AtomicU64::new(first);
	let workers = std::thread::available_parallelism()
		.map_or(1, usize::from)
		.min(8);
	let reports: Vec<_> = std::thread::scope(|scope| {
		let handles: Vec<_> = (0..workers)
			.map(|_| {
				scope.spawn(|| {
					let mut reports = Vec::new();
					loop {
						let seed = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
						if seed >= first + runs {
							return reports;
						}
						reports.push(simulate(seed));
					}
				})
			})
			.collect();
		handles
			.into_iter()
			.flat_map(|handle| {
				handle
					.join()
					.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
			})
			.collect()
	});
	let mut situations: BTreeMap<&str, usize> = BTreeMap::new();
	let (mut wrote, mut sent) = (Kinds::new(), Kinds::new());
	for (seen, by_run, sent_by_run) in reports {
		for (situation, count) in seen {
			*situations.entry(situation).or_default() += count;
		}
		wrote.extend(by_run);
		sent.extend(sent_by_run);
	}
	println!("situations: {situations:#?}");
	let missed: Vec<&str> = SITUATIONS
		.into_iter()
		.filter(|situation| !situations.contains_key(situation))
		.collect();
	assert!(missed.is_empty(), "the runs never came to: {missed:?}");
	let unwritten: Vec<&str> = (WRITTEN.into_iter())
		.filter(|kind| !wrote.contains(*kind))
		.collect();
	assert!(
		unwritten.is_empty(),
		"the infected device never wrote: {unwritten:?}"
	);
	assert_eq!(
		sent,
		crate::infected_kinds::sent_in_spaces(),
		"what the infected device sent on the left, and what its kinds name as sent on the right"
	);
}
