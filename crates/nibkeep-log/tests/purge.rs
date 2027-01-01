//! Purging any value: the changes that asserted it lose their keys and payloads, and the
//! purge states again everything else they held ([technical design: purging]).
//!
//! [technical design: purging]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#64-purging

use crate::common;
use nibkeep_testkit::Only as _;

use crate::common::{DRIFT, Device, add, field, set, text, texts};
use nibkeep_base::{EntityId, StatementId};
use nibkeep_log::{Kind, Log, LogError, Parcel, Received, SpaceKeys};
use nibkeep_model::storage::{Infallibly, Removal, Statements};
use nibkeep_model::{Operation, Value};
use nibkeep_testkit::{TestRng, millis_at};
use nibkeep_time::Clock;
use proptest::prelude::*;

fn start() -> u64 {
	millis_at("2026-10-21", 9, 0)
}

const NAME: &str = "org.nibkeep.name";
const NOTE: &str = "org.example.note";
const PASSWORD: &str = "org.nibkeep.password";

/// A space with its keys, and a phone and a laptop that hold its secrets fields.
struct Space {
	rng: TestRng,
	keys: SpaceKeys,
	phone: Device,
	laptop: Device,
	ada: EntityId,
}

fn space(seed: &str) -> Space {
	let mut rng = TestRng::new(seed);
	let id = rng.space_id();
	let mut keys = SpaceKeys::new(0, rng.key());
	keys.insert_secrets(0, rng.key());
	let mut phone = Device::new(&mut rng, id);
	let mut laptop = Device::new(&mut rng, id);
	for device in [&mut phone, &mut laptop] {
		device.log.set_secret_fields([field(PASSWORD)]);
	}
	let ada = rng.entity_id();
	Space {
		rng,
		keys,
		phone,
		laptop,
		ada,
	}
}

/// The ID of the statement an operation asserts.
fn asserted(operation: &Operation) -> StatementId {
	match operation {
		Operation::Assert { statement, .. } => statement.id,
		_ => panic!("an assertion"),
	}
}

/// The values of a field as of a time, as text.
fn texts_as_of(log: &Log, millis: u64, entity: EntityId, name: &str) -> Vec<String> {
	log.state_as_of(millis)
		.current(entity, &field(name))
		.infallible()
		.iter()
		.filter_map(|statement| statement.value.as_text().map(str::to_owned))
		.collect()
}

/// An address typed into a change that also holds a note, edited once: the first change
/// asserts the address and a note, the second replaces the address.
struct Edited {
	first: Parcel,
	note: StatementId,
	old_address: StatementId,
	new_address: StatementId,
}

fn edited(space: &mut Space) -> Edited {
	let ada = space.ada;
	let address = add(
		&mut space.rng,
		ada,
		"org.example.address",
		text("1 Old Road"),
	);
	let note = add(&mut space.rng, ada, NOTE, text("met at the library"));
	let (old_address, note_id) = (asserted(&address), asserted(&note));
	let first = space
		.phone
		.commit(&space.keys, vec![address, note], start(), &mut space.rng);
	let moved = set(
		&mut space.rng,
		&space.phone.log,
		ada,
		"org.example.address",
		text("2 New Street"),
	);
	let new_address = asserted(&moved);
	space
		.phone
		.commit(&space.keys, vec![moved], start() + 60_000, &mut space.rng);
	Edited {
		first,
		note: note_id,
		old_address,
		new_address,
	}
}

#[test]
fn a_purge_destroys_the_change_and_states_the_rest_again() {
	let mut space = space("restating");
	let edited = edited(&mut space);
	space
		.laptop
		.receive_from(&space.phone, &space.keys, start() + 90_000);
	let purge_millis = start() + 120_000;
	let purge = space
		.phone
		.log
		.purge(
			&space.phone.key,
			&space.keys,
			[edited.old_address],
			purge_millis,
			&mut space.rng,
		)
		.expect("purges")
		.only();
	assert_eq!(purge.change.purges().changes.len(), 1);
	assert!(purge.change.purges().changes.contains(&edited.first.id()));
	assert_eq!(purge.change.kind(), Kind::Ordinary);
	space
		.laptop
		.log
		.receive(purge, &space.keys, purge_millis)
		.expect("accepts the purge");

	for device in [&space.phone, &space.laptop] {
		let log = &device.log;
		assert!(log.is_change_purged(edited.first.id()).infallible());
		assert!(log.sealed_payload(edited.first.id()).infallible().is_none());
		nibkeep_testkit::assert_empty!(log.change_keys_of(edited.first.id()).infallible());
		// The purged value is gone; the current value and the note stay.
		assert_eq!(log.state().statement(edited.old_address).infallible(), None);
		assert_eq!(
			texts(log, space.ada, "org.example.address"),
			["2 New Street"]
		);
		assert_eq!(texts(log, space.ada, NOTE), ["met at the library"]);
		// The note counts from its first change, and shows from the purge on, written by
		// the device that purged.
		let recorded = log
			.state()
			.storage()
			.get(edited.note)
			.infallible()
			.expect("the note");
		assert_eq!(recorded.at, edited.first.change.timestamp());
		assert_eq!(
			recorded.restated.map(nibkeep_time::Timestamp::millis),
			Some(purge_millis)
		);
		assert_eq!(
			log.author_of(edited.note).infallible(),
			Some(space.phone.key.id())
		);
		// Between the change and its purge, the space shows neither.
		nibkeep_testkit::assert_empty!(texts_as_of(log, start() + 30_000, space.ada, NOTE));
		nibkeep_testkit::assert_empty!(texts_as_of(
			log,
			start() + 30_000,
			space.ada,
			"org.example.address"
		));
		assert_eq!(
			texts_as_of(log, purge_millis, space.ada, NOTE),
			["met at the library"]
		);
	}
	assert_eq!(space.phone.log.state(), space.laptop.log.state());
}

#[test]
fn a_purged_value_never_comes_back() {
	let mut space = space("never again");
	let edited = edited(&mut space);
	space
		.phone
		.log
		.purge(
			&space.phone.key,
			&space.keys,
			[edited.old_address],
			start() + 120_000,
			&mut space.rng,
		)
		.expect("purges")
		.only();
	// The purged change, its payload and its key, sent again, add nothing.
	assert_eq!(
		space
			.phone
			.log
			.receive(edited.first.clone(), &space.keys, start() + 130_000),
		Ok(Received::Duplicate)
	);
	assert_eq!(
		space.phone.log.receive_payload(
			edited.first.id(),
			edited.first.payload.clone().expect("a payload"),
			&space.keys
		),
		Ok(false)
	);
	assert_eq!(
		space
			.phone
			.log
			.state()
			.statement(edited.old_address)
			.infallible(),
		None
	);
	nibkeep_testkit::assert_empty!(
		space
			.phone
			.log
			.change_keys_of(edited.first.id())
			.infallible()
	);

	// A device that gets everything, in any order, never shows it either.
	let parcels: Vec<Parcel> = space.phone.log.parcels().infallible();
	for parcel in parcels.iter().rev() {
		space
			.laptop
			.log
			.receive(parcel.clone(), &space.keys, start() + 130_000)
			.expect("takes the change");
	}
	space
		.laptop
		.log
		.receive(edited.first.clone(), &space.keys, start() + 130_000)
		.expect("takes the change again");
	assert_eq!(
		space
			.laptop
			.log
			.state()
			.statement(edited.old_address)
			.infallible(),
		None
	);
	assert_eq!(space.laptop.log.state(), space.phone.log.state());
}

#[test]
fn the_key_of_a_purged_change_sent_alone_brings_nothing_back() {
	let mut space = space("a key alone");
	let edited = edited(&mut space);
	// The laptop holds the payload already, but no key that opens it.
	let mut unopened = edited.first.clone();
	unopened.keys.clear();
	(space.laptop.log)
		.receive(unopened, &space.keys, start() + 90_000)
		.expect("takes the change");
	let purge = space
		.phone
		.log
		.purge(
			&space.phone.key,
			&space.keys,
			[edited.old_address],
			start() + 120_000,
			&mut space.rng,
		)
		.expect("purges")
		.only();
	space
		.laptop
		.receive_from(&space.phone, &space.keys, start() + 130_000);
	assert!(purge.change.purges().changes.contains(&edited.first.id()));
	for device in [&mut space.phone, &mut space.laptop] {
		let log = &mut device.log;
		for key in edited.first.keys.clone() {
			assert_eq!(
				log.receive_change_key(edited.first.id(), key, &space.keys),
				Ok(false)
			);
		}
		nibkeep_testkit::assert_empty!(log.change_keys_of(edited.first.id()).infallible());
		assert_eq!(log.state().statement(edited.old_address).infallible(), None);
		// Nor does the payload, sent after the key.
		let payload = edited.first.payload.clone().expect("a payload");
		assert_eq!(
			log.receive_payload(edited.first.id(), payload, &space.keys),
			Ok(false)
		);
		assert_eq!(log.state().statement(edited.old_address).infallible(), None);
		assert_eq!(texts(log, space.ada, NOTE), ["met at the library"]);
	}
}

#[test]
fn a_purged_value_stays_gone_in_whatever_order_its_purge_and_its_parts_arrive() {
	let mut space = space("every order of a purge");
	let ada = space.ada;
	let name = add(&mut space.rng, ada, NAME, text("Ada"));
	let before = space
		.phone
		.commit(&space.keys, vec![name], start() - 60_000, &mut space.rng);
	let edited = edited(&mut space);
	let second = (space.phone.log.parcels().infallible().into_iter())
		.find(|parcel| parcel.change.parents().contains(&edited.first.id()))
		.expect("the change that replaces the address");
	let purge = space
		.phone
		.log
		.purge(
			&space.phone.key,
			&space.keys,
			[edited.old_address],
			start() + 120_000,
			&mut space.rng,
		)
		.expect("purges")
		.only();
	let purged = edited.first.id();
	let payload = edited.first.payload.clone().expect("a payload");
	let key = edited.first.keys[0].clone();
	let mut header = edited.first.clone();
	(header.payload, header.keys) = (None, Vec::new());
	let whole = |parcel: &Parcel| Part::Header(Box::new(parcel.clone()));
	let parts = [
		whole(&before),
		whole(&header),
		Part::Payload(purged, payload.clone()),
		Part::Key(purged, key.clone()),
		whole(&second),
		whole(&purge),
	];
	let mut waited_with_both = 0;
	for order in 0..720 {
		// The parts in one of their orders, which the number tells.
		let (mut left, mut order) = (parts.to_vec(), order);
		let mut arriving = Vec::new();
		while !left.is_empty() {
			arriving.push(left.remove(order % left.len()));
			order /= left.len() + 1;
		}
		let mut log = Device::new(&mut space.rng, space.phone.log.space()).log;
		log.set_secret_fields([field(PASSWORD)]);
		let wall = start() + 180_000;
		let mut arrive = |part: Part| match part {
			Part::Header(parcel) => log.receive(*parcel, &space.keys, wall).map(|_| ()),
			Part::Payload(id, payload) => log.receive_payload(id, payload, &space.keys).map(|_| ()),
			Part::Key(id, key) => log.receive_change_key(id, key, &space.keys).map(|_| ()),
		};
		let mut early = Vec::new();
		for part in arriving {
			match arrive(part.clone()) {
				Ok(()) => {}
				// A payload or a key of a change that is not there yet is sent again.
				Err(LogError::UnknownChange) => early.push(part),
				Err(error) => panic!("{error}"),
			}
		}
		waited_with_both += usize::from(early.is_empty());
		// Then everything is sent once more, the payload and the key before the rest.
		for part in early.into_iter().chain(parts.iter().rev().cloned()) {
			arrive(part).expect("takes it, or has it");
		}
		assert_eq!(
			log.receive_payload(purged, payload.clone(), &space.keys),
			Ok(false)
		);
		assert_eq!(
			log.receive_change_key(purged, key.clone(), &space.keys),
			Ok(false)
		);
		assert_eq!(log.payload(purged, &space.keys), Ok(None));
		nibkeep_testkit::assert_empty!(log.change_keys_of(purged).infallible());
		assert_eq!(log.state().statement(edited.old_address).infallible(), None);
		assert_eq!(texts(&log, ada, NOTE), ["met at the library"]);
		assert_eq!(log.state(), space.phone.log.state());
	}
	assert_eq!(
		waited_with_both, 240,
		"the orders in which nothing came too early"
	);
}

#[test]
fn a_purge_of_one_of_two_competing_values_leaves_the_other_current() {
	let mut space = space("competing values");
	let ada = space.ada;
	let name = add(&mut space.rng, ada, NAME, text("Ada"));
	space
		.phone
		.commit(&space.keys, vec![name], start(), &mut space.rng);
	// The phone replaces the name, beside a note, and the laptop, which knows of no name yet,
	// writes one too.
	let on_phone = set(&mut space.rng, &space.phone.log, ada, NAME, text("Ada L."));
	let note = add(&mut space.rng, ada, NOTE, text("met at the library"));
	let on_laptop = set(
		&mut space.rng,
		&space.laptop.log,
		ada,
		NAME,
		text("Lady Ada"),
	);
	let purged = asserted(&on_phone);
	(space.phone).commit(
		&space.keys,
		vec![on_phone, note],
		start() + 20_000,
		&mut space.rng,
	);
	(space.laptop).commit(
		&space.keys,
		vec![on_laptop],
		start() + 30_000,
		&mut space.rng,
	);
	(space.phone).receive_from(&space.laptop, &space.keys, start() + 40_000);
	(space.laptop).receive_from(&space.phone, &space.keys, start() + 40_000);
	for device in [&space.phone, &space.laptop] {
		assert_eq!(names(&device.log, ada), ["Ada L.", "Lady Ada"]);
	}
	// One of the two is purged. The other stays, and neither the purged one nor the name that
	// it replaced takes its place.
	space
		.laptop
		.log
		.purge(
			&space.laptop.key,
			&space.keys,
			[purged],
			start() + 50_000,
			&mut space.rng,
		)
		.expect("purges")
		.only();
	(space.phone).receive_from(&space.laptop, &space.keys, start() + 60_000);
	for device in [&space.phone, &space.laptop] {
		assert_eq!(names(&device.log, ada), ["Lady Ada"]);
		assert_eq!(texts(&device.log, ada, NOTE), ["met at the library"]);
		assert_eq!(device.log.state().statement(purged).infallible(), None);
	}
	assert_eq!(space.phone.log.state(), space.laptop.log.state());
}

/// The current names of an entity, sorted.
fn names(log: &Log, entity: EntityId) -> Vec<String> {
	let mut names = texts(log, entity, NAME);
	names.sort();
	names
}

#[test]
fn a_device_that_applied_the_change_builds_its_state_again() {
	let mut space = space("again");
	let edited = edited(&mut space);
	space
		.laptop
		.receive_from(&space.phone, &space.keys, start() + 90_000);
	assert_eq!(
		space
			.laptop
			.log
			.state()
			.statement(edited.old_address)
			.infallible()
			.map(|statement| statement.id),
		Some(edited.old_address)
	);
	let purge = space
		.phone
		.log
		.purge(
			&space.phone.key,
			&space.keys,
			[edited.old_address, edited.new_address],
			start() + 120_000,
			&mut space.rng,
		)
		.expect("purges both addresses")
		.only();
	assert_eq!(purge.change.purges().changes.len(), 2);
	space
		.laptop
		.log
		.receive(purge, &space.keys, start() + 120_000)
		.expect("accepts the purge");
	assert!(!space.laptop.log.take_stale(), "built again in memory");
	nibkeep_testkit::assert_empty!(texts(&space.laptop.log, space.ada, "org.example.address"));
	assert_eq!(
		texts(&space.laptop.log, space.ada, NOTE),
		["met at the library"]
	);
	assert_eq!(space.laptop.log.state(), space.phone.log.state());
}

#[test]
fn a_secret_held_by_a_purged_change_is_stated_again_sealed() {
	let mut space = space("secrets restated");
	let ada = space.ada;
	let name = add(&mut space.rng, ada, NAME, text("Ada"));
	let password = add(&mut space.rng, ada, PASSWORD, text("hunter2"));
	let name_id = asserted(&name);
	space
		.phone
		.commit(&space.keys, vec![name, password], start(), &mut space.rng);
	space
		.phone
		.log
		.purge(
			&space.phone.key,
			&space.keys,
			[name_id],
			start() + 60_000,
			&mut space.rng,
		)
		.expect("purges the name")
		.only();
	space
		.laptop
		.receive_from(&space.phone, &space.keys, start() + 90_000);
	for device in [&space.phone, &space.laptop] {
		nibkeep_testkit::assert_empty!(texts(&device.log, ada, NAME));
		assert_eq!(texts(&device.log, ada, PASSWORD), ["hunter2"]);
	}
	assert_eq!(space.phone.log.state(), space.laptop.log.state());
}

#[test]
fn what_governs_the_space_cannot_be_purged() {
	let mut space = space("governing");
	let device = space.rng.entity_id();
	let key = Operation::assert(nibkeep_model::Statement::new(
		space.rng.statement_id(),
		device,
		nibkeep_model::fields::SIGNING_KEY,
		text("a key"),
	));
	let key_id = asserted(&key);
	space
		.phone
		.commit(&space.keys, vec![key], start(), &mut space.rng);
	assert_eq!(
		space.phone.log.purge(
			&space.phone.key,
			&space.keys,
			[key_id],
			start() + 60_000,
			&mut space.rng
		),
		Err(LogError::CannotPurge)
	);
}

/// What happens to the space: a value written, replacing one or not, or purged.
#[derive(Clone, Debug)]
enum Step {
	Write {
		field: usize,
		value: u8,
		replace: bool,
	},
	Purge(usize),
}

fn step() -> impl Strategy<Value = Step> {
	prop_oneof![
		4 => (0..3_usize, any::<u8>(), any::<bool>())
			.prop_map(|(field, value, replace)| Step::Write { field, value, replace }),
		1 => any::<usize>().prop_map(Step::Purge),
	]
}

/// One part of a change, as it travels.
#[derive(Clone, Debug)]
enum Part {
	Header(Box<Parcel>),
	Payload(nibkeep_log::ChangeId, nibkeep_log::SealedPayload),
	Key(nibkeep_log::ChangeId, nibkeep_log::WrappedChangeKey),
}

proptest! {
	#![proptest_config(ProptestConfig::with_cases(64))]

	#[test]
	fn changes_payloads_keys_and_purges_in_any_order_give_one_state(
		steps in prop::collection::vec(step(), 1..12),
		shuffle in prop::collection::vec(any::<u64>(), 40),
		applied_before in any::<bool>(),
	) {
		let mut space = space("purges in any order");
		let fields = ["org.example.a", "org.example.b", "org.example.c"];
		let mut written: Vec<StatementId> = Vec::new();
		let mut wall = start();
		let mut current_after_purge = Vec::new();
		for step in steps {
			wall += 1_000;
			match step {
				Step::Write { field: which, value, replace } => {
					let value = Value::Integer(i64::from(value));
					let operation = if replace {
						set(&mut space.rng, &space.phone.log, space.ada, fields[which], value)
					} else {
						add(&mut space.rng, space.ada, fields[which], value)
					};
					written.push(asserted(&operation));
					space.phone.commit(&space.keys, vec![operation], wall, &mut space.rng);
				}
				Step::Purge(which) => {
					if written.is_empty() {
						continue;
					}
					// The laptop may have applied the change before its purge arrives.
					if applied_before {
						space.laptop.receive_from(&space.phone, &space.keys, wall);
					}
					let purged = written.remove(which % written.len());
					let before: Vec<Vec<String>> = fields
						.iter()
						.map(|name| current_except(&space.phone.log, space.ada, name, purged))
						.collect();
					space
						.phone
						.log
						.purge(&space.phone.key, &space.keys, [purged], wall, &mut space.rng)
						.expect("purges").only();
					// Purging changes no other field's current values.
					let after: Vec<Vec<String>> = fields
						.iter()
						.map(|name| current_except(&space.phone.log, space.ada, name, purged))
						.collect();
					prop_assert_eq!(&before, &after);
					current_after_purge.push(purged);
				}
			}
		}
		let mut parts = Vec::new();
		for parcel in space.phone.log.parcels().infallible() {
			let id = parcel.id();
			if let Some(payload) = parcel.payload.clone() {
				parts.push(Part::Payload(id, payload));
			}
			if let Some(key) = parcel.keys.first() {
				parts.push(Part::Key(id, key.clone()));
			}
			parts.push(Part::Header(Box::new(Parcel {
				payload: None,
				keys: Vec::new(),
				..parcel
			})));
		}
		let mut ranked: Vec<(u64, Part)> = parts
			.into_iter()
			.enumerate()
			.map(|(index, part)| (shuffle[index % shuffle.len()], part))
			.collect();
		ranked.sort_by_key(|(rank, _)| *rank);
		let mut pending: Vec<Part> = ranked.into_iter().map(|(_, part)| part).collect();
		while !pending.is_empty() {
			let mut later = Vec::new();
			for part in pending {
				let unknown = match &part {
					Part::Header(parcel) => {
						if space.laptop.log.receive((**parcel).clone(), &space.keys, wall)
							== Ok(Received::Waiting)
						{
							continue;
						}
						false
					}
					Part::Payload(id, payload) => {
						space.laptop.log.receive_payload(*id, payload.clone(), &space.keys)
							== Err(LogError::UnknownChange)
					}
					Part::Key(id, key) => {
						space.laptop.log.receive_change_key(*id, key.clone(), &space.keys)
							== Err(LogError::UnknownChange)
					}
				};
				if unknown {
					later.push(part);
				}
			}
			pending = later;
		}
		prop_assert_eq!(space.laptop.log.state(), space.phone.log.state());
		for purged in current_after_purge {
			prop_assert_eq!(space.laptop.log.state().statement(purged).infallible(), None);
		}
	}
}

/// The current values of a field, as text, without a statement.
fn current_except(log: &Log, entity: EntityId, name: &str, except: StatementId) -> Vec<String> {
	log.state()
		.current(entity, &field(name))
		.infallible()
		.iter()
		.filter(|statement| statement.id != except)
		.map(|statement| format!("{:?}", statement.value))
		.collect()
}

#[test]
fn a_log_with_storage_it_cannot_make_anew_is_left_stale_for_its_owner() {
	let mut space = space("stale");
	let edited = edited(&mut space);
	// A log whose storage is not in memory: here, one wrapped so that it cannot be made
	// anew.
	let mut log = Log::with_storage(
		space.phone.log.space(),
		Clock::new(DRIFT),
		Opaque(nibkeep_model::storage::Memory::default()),
	);
	for parcel in space.phone.log.parcels().infallible() {
		log.receive(parcel, &space.keys, start() + 90_000)
			.expect("takes the change");
	}
	let purge = space
		.phone
		.log
		.purge(
			&space.phone.key,
			&space.keys,
			[edited.old_address],
			start() + 120_000,
			&mut space.rng,
		)
		.expect("purges")
		.only();
	log.receive(purge, &space.keys, start() + 120_000)
		.expect("accepts the purge");
	assert!(log.take_stale());
	assert!(!log.take_stale(), "told once");
	log.rebuild(
		Opaque(nibkeep_model::storage::Memory::default()),
		&space.keys,
	)
	.expect("builds again");
	assert_eq!(
		log.state().statement(edited.old_address).expect("reads"),
		None
	);
	assert_eq!(
		log.state().statements().expect("reads").len(),
		space.phone.log.state().statements().infallible().len()
	);
}

/// Storage in memory that does not offer to be made anew, as a file does not.
#[derive(Debug)]
struct Opaque(nibkeep_model::storage::Memory);

impl Statements for Opaque {
	type Error = std::convert::Infallible;

	fn get(
		&self,
		id: StatementId,
	) -> Result<Option<nibkeep_model::storage::Recorded<'_>>, Self::Error> {
		self.0.get(id)
	}

	fn all(&self) -> Result<Vec<nibkeep_model::storage::Recorded<'_>>, Self::Error> {
		self.0.all()
	}

	fn asserted_again(&self, id: StatementId) -> Result<Vec<nibkeep_base::Hash>, Self::Error> {
		self.0.asserted_again(id)
	}

	fn superseded_at(
		&self,
		id: StatementId,
	) -> Result<Option<nibkeep_time::Timestamp>, Self::Error> {
		self.0.superseded_at(id)
	}

	fn of_field(
		&self,
		entity: EntityId,
		field: &nibkeep_model::FieldName,
	) -> Result<Vec<StatementId>, Self::Error> {
		self.0.of_field(entity, field)
	}

	fn of_entity(
		&self,
		entity: EntityId,
	) -> Result<Vec<(nibkeep_model::FieldName, Vec<StatementId>)>, Self::Error> {
		self.0.of_entity(entity)
	}

	fn referring_to(&self, entity: EntityId) -> Result<Vec<StatementId>, Self::Error> {
		self.0.referring_to(entity)
	}

	fn entities(&self) -> Result<Vec<EntityId>, Self::Error> {
		self.0.entities()
	}

	fn tell_apart(
		&mut self,
		id: StatementId,
		entity: EntityId,
	) -> Result<StatementId, Self::Error> {
		self.0.tell_apart(id, entity)
	}

	fn going_by(&self, id: StatementId) -> Result<Vec<StatementId>, Self::Error> {
		self.0.going_by(id)
	}

	fn named_by(&self, id: StatementId) -> Result<StatementId, Self::Error> {
		self.0.named_by(id)
	}

	fn put(
		&mut self,
		statement: &nibkeep_model::Statement,
		origin: nibkeep_model::storage::Origin,
	) -> Result<(), Self::Error> {
		self.0.put(statement, origin)
	}

	fn assert_again(
		&mut self,
		id: StatementId,
		change: nibkeep_base::Hash,
	) -> Result<(), Self::Error> {
		self.0.assert_again(id, change)
	}

	fn superseded_at_of(
		&self,
		id: StatementId,
		entity: EntityId,
		secret: bool,
	) -> Result<Option<nibkeep_time::Timestamp>, Self::Error> {
		self.0.superseded_at_of(id, entity, secret)
	}

	fn supersede(
		&mut self,
		scope: nibkeep_model::storage::Scope,
		ids: impl IntoIterator<Item = StatementId>,
		by: nibkeep_model::storage::Origin,
	) -> Result<(), Self::Error> {
		self.0.supersede(scope, ids, by)
	}

	fn replaced(&self, id: StatementId) -> Result<Vec<StatementId>, Self::Error> {
		self.0.replaced(id)
	}

	fn replaced_by(&self, id: StatementId) -> Result<Vec<StatementId>, Self::Error> {
		self.0.replaced_by(id)
	}

	fn note_replaced(
		&mut self,
		id: StatementId,
		replaced: impl IntoIterator<Item = StatementId>,
	) -> Result<(), Self::Error> {
		self.0.note_replaced(id, replaced)
	}

	fn removals(&self, id: StatementId) -> Result<Vec<Removal>, Self::Error> {
		self.0.removals(id)
	}

	fn note_removed(
		&mut self,
		ids: impl IntoIterator<Item = StatementId>,
		removal: Removal,
	) -> Result<(), Self::Error> {
		self.0.note_removed(ids, removal)
	}
}

#[test]
fn values_that_concurrent_purges_state_again_go_with_a_further_purge() {
	let mut space = space("concurrent purges");
	let ada = space.ada;
	let address = add(
		&mut space.rng,
		ada,
		"org.example.address",
		text("1 Old Road"),
	);
	let phone_number = add(&mut space.rng, ada, "org.example.phone", text("555 0100"));
	let ids = [asserted(&address), asserted(&phone_number)];
	space.phone.commit(
		&space.keys,
		vec![address, phone_number],
		start(),
		&mut space.rng,
	);
	let [address, phone_number] = ids;
	space
		.laptop
		.receive_from(&space.phone, &space.keys, start() + 1_000);
	// Each device purges one value, before it sees the other's purge: each purge states
	// the other value again.
	let wall = start() + 2_000;
	let on_phone = space
		.phone
		.log
		.purge(
			&space.phone.key,
			&space.keys,
			[address],
			wall,
			&mut space.rng,
		)
		.expect("purges")
		.only();
	let on_laptop = space
		.laptop
		.log
		.purge(
			&space.laptop.key,
			&space.keys,
			[phone_number],
			wall,
			&mut space.rng,
		)
		.expect("purges")
		.only();
	space
		.phone
		.log
		.receive(on_laptop, &space.keys, wall)
		.expect("accepts");
	space
		.laptop
		.log
		.receive(on_phone, &space.keys, wall)
		.expect("accepts");
	assert_eq!(space.phone.log.state(), space.laptop.log.state());
	for id in ids {
		assert!(space.phone.log.state().statement(id).infallible().is_some());
	}
	// A further purge finds every change that states them again.
	let changes = space
		.phone
		.log
		.changes_to_purge(ids, &space.keys)
		.expect("finds them");
	assert_eq!(changes.len(), 2);
	let further = space
		.phone
		.log
		.purge(
			&space.phone.key,
			&space.keys,
			ids,
			wall + 1_000,
			&mut space.rng,
		)
		.expect("purges again")
		.only();
	space
		.laptop
		.log
		.receive(further, &space.keys, wall + 1_000)
		.expect("accepts");
	for device in [&space.phone, &space.laptop] {
		for id in ids {
			assert_eq!(device.log.state().statement(id).infallible(), None);
		}
	}
	assert_eq!(space.phone.log.state(), space.laptop.log.state());
}

#[test]
fn a_value_that_two_purges_state_again_is_purged_from_both() {
	let mut space = space("stated again twice");
	let ada = space.ada;
	let values: Vec<Operation> = ["1 Old Road", "555 0100", "met at the library"]
		.into_iter()
		.map(|value| add(&mut space.rng, ada, NOTE, text(value)))
		.collect();
	let [address, phone_number, note] = [0, 1, 2].map(|index| asserted(&values[index]));
	space
		.phone
		.commit(&space.keys, values, start(), &mut space.rng);
	space
		.laptop
		.receive_from(&space.phone, &space.keys, start() + 1_000);
	let wall = start() + 2_000;
	let on_phone = space
		.phone
		.log
		.purge(
			&space.phone.key,
			&space.keys,
			[address],
			wall,
			&mut space.rng,
		)
		.expect("purges")
		.only();
	let on_laptop = space
		.laptop
		.log
		.purge(
			&space.laptop.key,
			&space.keys,
			[phone_number],
			wall,
			&mut space.rng,
		)
		.expect("purges")
		.only();
	space
		.phone
		.log
		.receive(on_laptop, &space.keys, wall)
		.expect("accepts");
	// Both purges state the note again; purging it purges both.
	assert_eq!(
		space
			.phone
			.log
			.changes_to_purge([note], &space.keys)
			.expect("finds them")
			.len(),
		2
	);
	space
		.phone
		.log
		.purge(
			&space.phone.key,
			&space.keys,
			[note],
			wall + 1_000,
			&mut space.rng,
		)
		.expect("purges the note");
	assert_eq!(space.phone.log.state().statement(note).infallible(), None);
	space
		.laptop
		.log
		.receive(on_phone, &space.keys, wall)
		.expect("accepts");
	space
		.laptop
		.receive_from(&space.phone, &space.keys, wall + 1_000);
	assert_eq!(space.laptop.log.state().statement(note).infallible(), None);
	assert_eq!(space.phone.log.state(), space.laptop.log.state());
}

#[test]
fn a_statement_that_two_changes_assert_is_purged_from_both() {
	// Two devices that run one migration at once write the same statement, under the ID
	// that it derives, each in a change of its own.
	let mut space = space("asserted twice");
	let ada = space.ada;
	let note = add(&mut space.rng, ada, NOTE, text("met at the library"));
	let id = asserted(&note);
	space
		.phone
		.commit(&space.keys, vec![note.clone()], start(), &mut space.rng);
	space
		.laptop
		.commit(&space.keys, vec![note], start() + 1_000, &mut space.rng);
	let wall = start() + 2_000;
	space.phone.receive_from(&space.laptop, &space.keys, wall);
	space.laptop.receive_from(&space.phone, &space.keys, wall);
	for device in [&space.phone, &space.laptop] {
		assert_eq!(texts(&device.log, ada, NOTE), ["met at the library"]);
	}
	assert_eq!(space.phone.log.state(), space.laptop.log.state());
	// Each device finds both changes, whichever it applied first.
	for device in [&space.phone, &space.laptop] {
		assert_eq!(
			device
				.log
				.changes_to_purge([id], &space.keys)
				.expect("finds them")
				.len(),
			2
		);
	}
	let purge = space
		.phone
		.log
		.purge(
			&space.phone.key,
			&space.keys,
			[id],
			wall + 1_000,
			&mut space.rng,
		)
		.expect("purges")
		.only();
	space
		.laptop
		.log
		.receive(purge, &space.keys, wall + 1_000)
		.expect("accepts");
	for device in [&space.phone, &space.laptop] {
		assert_eq!(device.log.state().statement(id).infallible(), None);
		nibkeep_testkit::assert_empty!(texts(&device.log, ada, NOTE));
	}
	assert_eq!(space.phone.log.state(), space.laptop.log.state());
}

#[test]
fn a_secret_that_two_changes_seal_opens_and_is_purged_from_both() {
	// Two devices that hold the secrets migrate one secret value at once: each seals the
	// same statement with a record key of its own.
	let mut space = space("sealed twice");
	let ada = space.ada;
	let password = add(&mut space.rng, ada, PASSWORD, text("hunter2"));
	let id = asserted(&password);
	space
		.phone
		.commit(&space.keys, vec![password.clone()], start(), &mut space.rng);
	space
		.laptop
		.commit(&space.keys, vec![password], start() + 1_000, &mut space.rng);
	let wall = start() + 2_000;
	space.phone.receive_from(&space.laptop, &space.keys, wall);
	space.laptop.receive_from(&space.phone, &space.keys, wall);
	for device in [&space.phone, &space.laptop] {
		assert_eq!(texts(&device.log, ada, PASSWORD), ["hunter2"]);
	}
	assert_eq!(space.phone.log.state(), space.laptop.log.state());
	let purge = space
		.laptop
		.log
		.purge(
			&space.laptop.key,
			&space.keys,
			[id],
			wall + 1_000,
			&mut space.rng,
		)
		.expect("purges")
		.only();
	space
		.phone
		.log
		.receive(purge, &space.keys, wall + 1_000)
		.expect("accepts");
	for device in [&space.phone, &space.laptop] {
		nibkeep_testkit::assert_empty!(texts(&device.log, ada, PASSWORD));
		assert_eq!(device.log.wrapped_keys().infallible(), []);
	}
	assert_eq!(space.phone.log.state(), space.laptop.log.state());
}

#[test]
fn a_secret_sealed_twice_opens_whichever_change_and_key_come_first() {
	// A third device takes in the later sealing first, then both record keys, then the
	// earlier sealing, which comes to hold the statement: it keeps the key of each.
	let mut space = space("sealed twice, keys first");
	let ada = space.ada;
	let password = add(&mut space.rng, ada, PASSWORD, text("hunter2"));
	space
		.phone
		.commit(&space.keys, vec![password.clone()], start(), &mut space.rng);
	space
		.laptop
		.commit(&space.keys, vec![password], start() + 1_000, &mut space.rng);
	let mut desktop = common::Device::new(&mut space.rng, space.phone.log.space());
	desktop.log.set_secret_fields([field(PASSWORD)]);
	let wall = start() + 2_000;
	desktop.receive_changes_from(&space.laptop, &space.keys, wall);
	desktop.receive_keys_from(&space.phone, &space.keys);
	desktop.receive_keys_from(&space.laptop, &space.keys);
	desktop.receive_changes_from(&space.phone, &space.keys, wall);
	assert_eq!(texts(&desktop.log, ada, PASSWORD), ["hunter2"]);
	desktop.log.lock_secrets();
	desktop.log.unlock_secrets(&space.keys).expect("unlocks");
	assert_eq!(texts(&desktop.log, ada, PASSWORD), ["hunter2"]);
	assert_eq!(desktop.log.wrapped_keys().infallible().len(), 2);
}

#[test]
fn what_two_changes_sealed_beside_a_value_stays_as_the_value_is_purged() {
	// Two devices that run one migration at once write the same values, a secret one among
	// them, each sealed with a record key of its own.
	let mut space = space("sealed twice, beside a purged value");
	let ada = space.ada;
	let note = add(&mut space.rng, ada, NOTE, text("met at the library"));
	let address = add(&mut space.rng, ada, "org.example.address", text("1 Road"));
	let password = add(&mut space.rng, ada, PASSWORD, text("hunter2"));
	let id = asserted(&note);
	let values = vec![note, address, password];
	space
		.phone
		.commit(&space.keys, values.clone(), start(), &mut space.rng);
	space
		.laptop
		.commit(&space.keys, values, start() + 1_000, &mut space.rng);
	let wall = start() + 2_000;
	space.phone.receive_from(&space.laptop, &space.keys, wall);
	space.laptop.receive_from(&space.phone, &space.keys, wall);
	let purges = space
		.laptop
		.log
		.purge(
			&space.laptop.key,
			&space.keys,
			[id],
			wall + 1_000,
			&mut space.rng,
		)
		.expect("purges");
	assert_eq!(purges.len(), 2);
	for purge in purges {
		space
			.phone
			.log
			.receive(purge, &space.keys, wall + 1_000)
			.expect("accepts");
	}
	for device in [&space.phone, &space.laptop] {
		nibkeep_testkit::assert_empty!(texts(&device.log, ada, NOTE));
		assert_eq!(texts(&device.log, ada, "org.example.address"), ["1 Road"]);
		assert_eq!(texts(&device.log, ada, PASSWORD), ["hunter2"]);
	}
	assert_eq!(space.phone.log.state(), space.laptop.log.state());
}

#[test]
fn a_purge_states_a_secret_again_from_the_change_that_it_opens_from() {
	// The laptop turned against its user: it writes the phone's note again, dated before it, and
	// names the phone's record key for a password that the key does not open.
	let mut space = space("sealed badly, beside a purged value");
	let ada = space.ada;
	let note = add(&mut space.rng, ada, NOTE, text("met at the library"));
	let password = add(&mut space.rng, ada, PASSWORD, text("hunter2"));
	let ids = [&note, &password].map(asserted);
	let values = vec![note, password];
	let phones = (space.phone).commit(&space.keys, values.clone(), start(), &mut space.rng);
	let laptops = (space.laptop).commit(&space.keys, values, start(), &mut space.rng);
	let sealed = laptops.payload.as_ref().expect("a payload");
	let mut draft = nibkeep_log::Draft::new(
		[],
		nibkeep_time::Timestamp::new(start() - 1_000, 0),
		(laptops.change)
			.open(sealed, &laptops.keys[0], &space.keys)
			.expect("opens"),
	);
	draft.record_keys.clone_from(phones.change.sealed());
	let bad = nibkeep_log::Change::create(
		space.phone.log.space(),
		&space.keys,
		&space.laptop.key,
		&draft,
		&mut space.rng,
	);
	let wall = start() + 1_000;
	(space.phone.log)
		.receive(bad, &space.keys, wall)
		.expect("accepts");
	assert_eq!(texts(&space.phone.log, ada, PASSWORD), ["hunter2"]);
	let changes = (space.phone.log).changes_to_purge([ids[0]], &space.keys);
	assert_eq!(changes.expect("finds them").len(), 2);
	(space.phone.log)
		.purge(
			&space.phone.key,
			&space.keys,
			[ids[0]],
			wall,
			&mut space.rng,
		)
		.expect("purges");
	nibkeep_testkit::assert_empty!(texts(&space.phone.log, ada, NOTE));
	assert_eq!(texts(&space.phone.log, ada, PASSWORD), ["hunter2"]);
}

#[test]
fn a_purge_while_the_secrets_are_locked_keeps_the_secret_that_opens() {
	// As above, but whoever purges cannot tell which of the two changes the password opens from.
	let mut space = space("sealed badly, and purged with locked secrets");
	let ada = space.ada;
	let note = add(&mut space.rng, ada, NOTE, text("met at the library"));
	let password = add(&mut space.rng, ada, PASSWORD, text("hunter2"));
	let id = asserted(&note);
	let values = vec![note, password];
	let phones = (space.phone).commit(&space.keys, values.clone(), start(), &mut space.rng);
	let laptops = (space.laptop).commit(&space.keys, values, start(), &mut space.rng);
	let sealed = laptops.payload.as_ref().expect("a payload");
	let mut draft = nibkeep_log::Draft::new(
		[],
		nibkeep_time::Timestamp::new(start() - 1_000, 0),
		(laptops.change)
			.open(sealed, &laptops.keys[0], &space.keys)
			.expect("opens"),
	);
	draft.record_keys.clone_from(phones.change.sealed());
	let bad = nibkeep_log::Change::create(
		space.phone.log.space(),
		&space.keys,
		&space.laptop.key,
		&draft,
		&mut space.rng,
	);
	let wall = start() + 1_000;
	(space.phone.log)
		.receive(bad, &space.keys, wall)
		.expect("accepts");
	let mut locked = space.keys.clone();
	locked.forget_secrets();
	space.phone.log.lock_secrets();
	(space.phone.log)
		.purge(&space.phone.key, &locked, [id], wall, &mut space.rng)
		.expect("purges");
	let mut other = Device::new(&mut space.rng, space.phone.log.space());
	other.log.set_secret_fields([field(PASSWORD)]);
	other.receive_from(&space.phone, &space.keys, wall + 1_000);
	nibkeep_testkit::assert_empty!(texts(&other.log, ada, NOTE));
	assert_eq!(texts(&other.log, ada, PASSWORD), ["hunter2"]);
}

/// A purge by an earlier version stated a secret again from each change that sealed it, each
/// under a record key of its own, and named one of the keys. It adds what it holds: the secret
/// from where that key opens it, and what stood beside it.
#[test]
fn a_purge_that_states_a_secret_again_twice_adds_what_it_holds() {
	let mut space = space("a secret stated again twice");
	let ada = space.ada;
	let note = add(&mut space.rng, ada, NOTE, text("met at the library"));
	let address = add(&mut space.rng, ada, "org.example.address", text("1 Road"));
	let password = add(&mut space.rng, ada, PASSWORD, text("hunter2"));
	let secret = asserted(&password);
	let values = vec![note, address, password];
	let phones = (space.phone).commit(&space.keys, values.clone(), start(), &mut space.rng);
	let laptops = (space.laptop).commit(&space.keys, values, start() + 1_000, &mut space.rng);
	let wall = start() + 2_000;
	space.phone.receive_from(&space.laptop, &space.keys, wall);
	for named in [&phones, &laptops] {
		let mut payload = nibkeep_log::Payload::default();
		for change in [&phones, &laptops] {
			let sealed = change.payload.as_ref().expect("a payload");
			let mut opened = (change.change)
				.open(sealed, &change.keys[0], &space.keys)
				.expect("opens");
			opened.operations.remove(0);
			let again = nibkeep_log::Restated {
				operations: opened.operations,
				sealed: opened.sealed,
			};
			payload.restated.insert(change.id(), again);
		}
		let time = nibkeep_time::Timestamp::new(wall, 0);
		let parents = [phones.id(), laptops.id()];
		let mut draft = nibkeep_log::Draft::new(parents, time, payload);
		draft.purges.changes = parents.into();
		draft.record_keys.clone_from(named.change.sealed());
		let purge = nibkeep_log::Change::create(
			space.phone.log.space(),
			&space.keys,
			&space.laptop.key,
			&draft,
			&mut space.rng,
		);
		let mut other = Device::new(&mut space.rng, space.phone.log.space());
		other.log.set_secret_fields([field(PASSWORD)]);
		other.receive_from(&space.phone, &space.keys, wall);
		(other.log)
			.receive(purge, &space.keys, wall)
			.expect("accepts");
		nibkeep_testkit::assert_empty!(texts(&other.log, ada, NOTE));
		assert_eq!(texts(&other.log, ada, "org.example.address"), ["1 Road"]);
		assert_eq!(texts(&other.log, ada, PASSWORD), ["hunter2"]);
		assert!(!other.log.is_purged(secret).expect("reads"));
	}
}

/// A change that purges `purged` and states again what a part holds, as a change held it first,
/// by whichever program: the log asks a purge of no other form.
fn purge_by_hand(
	space: &mut Space,
	(by, at): (&nibkeep_crypto::SigningKey, u64),
	purged: &Parcel,
	(source, part): (&Parcel, nibkeep_log::Restated),
) -> Parcel {
	let mut payload = nibkeep_log::Payload::default();
	payload.restated.insert(source.id(), part);
	let time = nibkeep_time::Timestamp::new(at, 0);
	let mut draft = nibkeep_log::Draft::new([purged.id()], time, payload);
	draft.purges.changes = [purged.id()].into();
	draft.record_keys.clone_from(source.change.sealed());
	let id = space.phone.log.space();
	nibkeep_log::Change::create(id, &space.keys, by, &draft, &mut space.rng)
}

/// Two purges state a secret again from one change under the one record key that the change
/// named, and the later seals it so that the key does not open it, as a laptop turned against
/// its user does. A purge of what stands beside it in both keeps the one that opens.
#[test]
fn a_purge_keeps_each_sealing_of_a_secret_that_two_purges_state_again_from_one_change() {
	for locks in [false, true] {
		let mut space = space("sealed badly by a purge");
		let ada = space.ada;
		let note = add(&mut space.rng, ada, NOTE, text("met at the library"));
		let address = add(&mut space.rng, ada, "org.example.address", text("1 Road"));
		let password = add(&mut space.rng, ada, PASSWORD, text("hunter2"));
		let [note_id, address_id] = [&note, &address].map(asserted);
		let values = vec![note, address, password];
		let first = (space.phone).commit(&space.keys, values.clone(), start(), &mut space.rng);
		let others = (space.laptop).commit(&space.keys, values, start(), &mut space.rng);
		let sealed = others.payload.as_ref().expect("a payload");
		let mut opened = (others.change)
			.open(sealed, &others.keys[0], &space.keys)
			.expect("opens");
		opened.operations.remove(0);
		let part = nibkeep_log::Restated {
			operations: opened.operations,
			sealed: opened.sealed,
		};
		let wall = start() + 2_000;
		let laptop = space.laptop.key.clone();
		let bad = purge_by_hand(&mut space, (&laptop, wall + 500), &first, (&first, part));
		let phone = &mut space.phone;
		(phone.log)
			.purge(&phone.key, &space.keys, [note_id], wall, &mut space.rng)
			.expect("purges");
		(phone.log)
			.receive(bad, &space.keys, wall)
			.expect("accepts");
		assert_eq!(texts(&phone.log, ada, PASSWORD), ["hunter2"]);

		let mut keys = space.keys.clone();
		if locks {
			keys.forget_secrets();
			phone.log.lock_secrets();
		}
		let wall = wall + 1_000;
		(phone.log)
			.purge(&phone.key, &keys, [address_id], wall, &mut space.rng)
			.expect("purges");
		let mut other = Device::new(&mut space.rng, space.phone.log.space());
		other.log.set_secret_fields([field(PASSWORD)]);
		other.receive_from(&space.phone, &space.keys, wall + 1_000);
		nibkeep_testkit::assert_empty!(texts(&other.log, ada, "org.example.address"));
		assert_eq!(texts(&other.log, ada, PASSWORD), ["hunter2"], "{locks}");
	}
}

/// Purges by an earlier version named the purge that they purged alone, and not the change that
/// it stated a value again from. A purge of that value names all of them, however many purges
/// stated it again in turn, so it stays purged if one of these counts no more.
#[test]
fn a_purge_names_every_change_that_a_value_was_stated_again_from_by_purges_in_turn() {
	let mut space = space("stated again by purges in turn");
	let ada = space.ada;
	let values: Vec<Operation> = ["1 Old Road", "555 0100", "met at the library"]
		.map(|value| add(&mut space.rng, ada, NOTE, text(value)))
		.into();
	let note = asserted(&values[2]);
	let first = (space.phone).commit(&space.keys, values.clone(), start(), &mut space.rng);
	let phone = space.phone.key.clone();
	let mut wall = start();
	let mut made = vec![first.clone()];
	for left in [&values[1..], &values[2..], &values[2..]] {
		wall += 1_000;
		let part = nibkeep_log::Restated {
			operations: left.to_vec(),
			..Default::default()
		};
		let last = made.last().expect("the first").clone();
		let purge = purge_by_hand(&mut space, (&phone, wall), &last, (&first, part));
		(space.phone.log)
			.receive(purge.clone(), &space.keys, wall)
			.expect("accepts");
		made.push(purge);
	}
	let wall = wall + 1_000;
	let purge = (space.phone.log)
		.purge(&phone, &space.keys, [note], wall, &mut space.rng)
		.expect("purges")
		.only();
	assert_eq!(
		purge.change.purges().changes,
		made.iter().map(Parcel::id).collect()
	);
	nibkeep_testkit::assert_empty!(texts(&space.phone.log, ada, NOTE));
}
