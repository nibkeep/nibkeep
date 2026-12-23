//! Which change builds on which, and which changes an author made next, as the log file tells
//! at once: always what going from parent to parent tells, whatever the devices did apart, in
//! whatever order their changes came, and for a file that an earlier program wrote.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use nibkeep_base::{EntityId, SpaceId};
use nibkeep_crypto::SigningKey;
use nibkeep_log::{Change, ChangeId, History as _, Log, Parcel, SpaceKeys};
use nibkeep_model::{Operation, Statement, Value};
use nibkeep_store::{StoredLog, log_path};
use nibkeep_testkit::{TestRng, millis_at};
use nibkeep_time::Clock;
use proptest::prelude::*;

const DRIFT: u64 = 3_600_000;

/// A space whose devices make changes, and the one that keeps them all on disk.
struct Space {
	rng: TestRng,
	keys: SpaceKeys,
	id: SpaceId,
	entity: EntityId,
	path: PathBuf,
	/// The devices, each with its key and its log. Two may share a key, as a copy of a device.
	devices: Vec<(SigningKey, Log)>,
	/// Every change, in the order they were made.
	made: Vec<Parcel>,
	wall: u64,
}

impl Space {
	/// A space with `devices` devices and a copy of the first.
	fn new(name: &str, devices: usize) -> Self {
		let mut rng = TestRng::new(name);
		let id = rng.space_id();
		let mut signers: Vec<SigningKey> = (0..devices).map(|_| rng.signing_key()).collect();
		signers.push(signers[0].clone());
		let directory = nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), name);
		Self {
			keys: SpaceKeys::new(0, rng.key()),
			entity: rng.entity_id(),
			path: log_path(&directory, id),
			devices: signers
				.into_iter()
				.map(|key| (key, Log::new(id, Clock::new(DRIFT))))
				.collect(),
			made: Vec::new(),
			wall: millis_at("2026-12-23", 9, 0),
			rng,
			id,
		}
	}

	fn change(&mut self, device: usize) {
		let statement = Statement::new(
			self.rng.statement_id(),
			self.entity,
			"org.example.note".parse().expect("a field"),
			Value::Text(self.made.len().to_string()),
		);
		self.wall += 1;
		let (key, log) = &mut self.devices[device];
		let parcel = log
			.commit(
				key,
				&self.keys,
				vec![Operation::assert(statement)],
				self.wall,
				&mut self.rng,
			)
			.expect("commits");
		self.made.push(parcel);
	}

	/// Gives a device the first `count` of the changes that another holds, in the order they
	/// were made.
	fn give(&mut self, from: usize, to: usize, count: usize) {
		let held: BTreeSet<ChangeId> = ids(&self.devices[from].1);
		let given: Vec<Parcel> = self
			.made
			.iter()
			.filter(|parcel| held.contains(&parcel.id()))
			.take(count)
			.cloned()
			.collect();
		for parcel in given {
			self.devices[to]
				.1
				.receive(parcel, &self.keys, self.wall)
				.expect("receives");
		}
	}

	fn open(&self) -> StoredLog {
		StoredLog::open(
			&self.path,
			self.id,
			&self.keys,
			&nibkeep_testkit::storage_key(),
			DRIFT,
			[],
		)
		.expect("opens")
	}

	/// The changes, each with all that it builds on, by going from parent to parent.
	fn walked(&self) -> BTreeMap<ChangeId, (Change, BTreeSet<ChangeId>)> {
		let mut walked: BTreeMap<ChangeId, (Change, BTreeSet<ChangeId>)> = BTreeMap::new();
		for Parcel { change, .. } in &self.made {
			let mut built_on = BTreeSet::from([change.id()]);
			for parent in change.parents() {
				built_on.extend(&walked[parent].1);
			}
			walked.insert(change.id(), (change.clone(), built_on));
		}
		walked
	}

	/// Checks what the stored log tells of every pair of the changes, and of the next ones of
	/// every author.
	fn check(&self, stored: &StoredLog) {
		let walked = self.walked();
		for (&later, (change, built_on)) in &walked {
			for &earlier in walked.keys() {
				let told = stored.log().history().builds_on(later, earlier);
				assert_eq!(told.expect("reads"), Some(built_on.contains(&earlier)));
			}
			let mut next: Vec<_> = walked
				.values()
				.filter(|(other, _)| other.author() == change.author())
				.map(|(other, _)| (other.timestamp(), other.id()))
				.filter(|other| *other > (change.timestamp(), later))
				.collect();
			next.sort_unstable();
			let next: Vec<ChangeId> = next.into_iter().map(|(_, id)| id).collect();
			for at_most in [0, 1, 2, usize::MAX] {
				let told = stored.log().next_of_author(later, at_most).expect("reads");
				assert_eq!(told, next[..next.len().min(at_most)]);
			}
		}
	}
}

fn ids(log: &Log) -> BTreeSet<ChangeId> {
	log.changes()
		.expect("reads")
		.iter()
		.map(Change::id)
		.collect()
}

/// What the devices do.
#[derive(Clone, Debug)]
enum Step {
	Change(usize),
	Give(usize, usize, usize),
}

fn steps(devices: usize) -> impl Strategy<Value = Vec<Step>> {
	let device = 0..devices;
	prop::collection::vec(
		prop_oneof![
			3 => device.clone().prop_map(Step::Change),
			1 => (device.clone(), device, 1..40_usize)
				.prop_map(|(from, to, count)| Step::Give(from, to, count)),
		],
		1..40,
	)
}

/// Takes the tables of the lines out of the log file, as a program from before them left it.
fn forget_lines(space: &Space, last: i64) {
	let file = rusqlite::Connection::open(&space.path).expect("opens");
	if last == 0 {
		file.execute_batch("DROP TABLE lines; DROP TABLE lineage; DROP TABLE seen")
			.expect("drops");
	} else {
		// Only the last changes lack places, as when an earlier program wrote after a later one.
		file.execute_batch(&format!(
			"DELETE FROM lineage WHERE change IN (
				SELECT id FROM changes ORDER BY sequence DESC LIMIT {last});
			DELETE FROM seen WHERE place > coalesce(
				(SELECT max(place) FROM lineage WHERE line = seen.line), 0);
			DELETE FROM lines WHERE line NOT IN (SELECT line FROM lineage)"
		))
		.expect("deletes");
	}
}

proptest! {
	#![proptest_config(ProptestConfig { cases: 48, ..ProptestConfig::default() })]

	#[test]
	fn the_log_file_tells_what_going_from_parent_to_parent_tells(
		steps in steps(4),
		order in any::<u64>(),
	) {
		let mut space = Space::new("lines", 3);
		for step in steps {
			match step {
				Step::Change(device) => space.change(device),
				Step::Give(from, to, count) => space.give(from, to, count),
			}
		}
		let mut stored = space.open();
		let mut parcels = space.made.clone();
		parcels.sort_by_key(|parcel| blake(order, parcel.id()));
		for parcel in &parcels {
			stored.receive(parcel, &space.keys, space.wall).expect("receives");
		}
		space.check(&stored);
		drop(stored);
		space.check(&space.open());
		// An earlier program left no lines.
		forget_lines(&space, 0);
		space.check(&space.open());
	}
}

/// A number that puts the changes in some order.
fn blake(seed: u64, id: ChangeId) -> nibkeep_base::Hash {
	let mut bytes = seed.to_be_bytes().to_vec();
	bytes.extend(id.hash().to_multihash());
	nibkeep_base::Hash::of(&bytes)
}

#[test]
fn a_copy_of_a_device_goes_on_with_a_line_of_its_own() {
	let mut space = Space::new("a copy's line", 1);
	for device in [0, 0, 1, 0, 1] {
		space.change(device);
	}
	space.give(0, 1, 9);
	space.change(1);
	let mut stored = space.open();
	for parcel in &space.made {
		stored
			.receive(parcel, &space.keys, space.wall)
			.expect("receives");
	}
	space.check(&stored);
}

#[test]
fn changes_that_an_earlier_program_wrote_get_their_places_with_the_next() {
	let mut space = Space::new("lines filled in", 2);
	for device in [0, 1, 0] {
		space.change(device);
	}
	space.give(0, 1, 9);
	for device in [1, 0, 1] {
		space.change(device);
	}
	let mut stored = space.open();
	for parcel in &space.made[..5] {
		stored
			.receive(parcel, &space.keys, space.wall)
			.expect("receives");
	}
	// While the file is open, as when two programs of different versions share the space.
	forget_lines(&space, 3);
	stored
		.receive(&space.made[5], &space.keys, space.wall)
		.expect("receives");
	space.check(&stored);
}
