//! Which versions of a file a pack covers.

use std::convert::Infallible;

use nibkeep_base::{ChangeId, EntityId, Hash, StatementId};
use nibkeep_files::{Changes, PackOf, Start, holding, packs_of, start_of};
use nibkeep_model::storage::{Infallibly as _, Statements as _};
use nibkeep_model::{FieldName, Operation, Qualifiers, Value};
use nibkeep_std::{CONTENT, HOLDS, PACK};

use crate::common::{Device, Here, World, sync};

/// Records a pack of a file that says it holds the versions of these changes.
fn pack(world: &mut World, on: &mut Device, file: EntityId, of: &[usize]) -> usize {
	let holds = holding(of.iter().map(|&number| World::id(number)));
	state_pack(world, on, (file, PACK), holds)
}

fn state_pack(
	world: &mut World,
	on: &mut Device,
	(file, field): (EntityId, FieldName),
	holds: Value,
) -> usize {
	let value = Value::Blob {
		hash: Hash::of(b"the pack"),
		length: Some(8),
	};
	let statement = world.statement(file, field, value);
	let statement = statement.with_qualifiers(Qualifiers::new().with(HOLDS, holds));
	world.record(on, vec![Operation::assert(statement)])
}

/// The packs of a file, as a device has them.
fn packs(world: &World, on: &Device, file: EntityId) -> Vec<PackOf> {
	packs_of(&world.state(on), &world.here(on), file).infallible()
}

/// The numbers of the changes whose versions the only pack of a file covers.
fn covered(world: &World, on: &Device, file: EntityId) -> Vec<usize> {
	covered_by(world, on, file, &world.here(on))
}

fn covered_by(
	world: &World,
	on: &Device,
	file: EntityId,
	changes: &impl Changes<Error = Infallible>,
) -> Vec<usize> {
	let packs = packs(world, on, file);
	let [pack] = packs.as_slice() else {
		panic!("one pack, not {packs:?}");
	};
	let state = world.state(on);
	let versions = state.storage().of_field(file, &CONTENT).infallible();
	let covered = |version: StatementId| pack.covers(version, &state, changes).infallible();
	let mut covered: Vec<usize> = (versions.into_iter())
		.filter_map(covered)
		.map(|id| {
			(0..1000)
				.find(|&number| World::id(number) == id)
				.expect("it is")
		})
		.collect();
	covered.sort_unstable();
	covered
}

#[test]
fn a_pack_covers_the_old_versions_that_it_builds_on_and_names() {
	let mut world = World::new("packs");
	let mut laptop = Device::of(0);
	let top = world.top();
	let file = world.file(&mut laptop, "notes.md", top);
	let other = world.file(&mut laptop, "other.md", top);
	let first = 0;
	let second = world.edit(&mut laptop, file, "second");
	let third = world.edit(&mut laptop, file, "third");
	let of_other = world.edit(&mut laptop, other, "another file's");
	let last = world.edit(&mut laptop, file, "last");
	let mut desk = laptop.clone();
	desk.who = 1;
	let apart = world.edit(&mut desk, file, "apart");
	// It names one version of another file, one that is current, and one made apart.
	let named = [first, third, of_other, last, apart];
	let made = pack(&mut world, &mut laptop, file, &named);
	let after = world.edit(&mut laptop, file, "after it");
	sync(&mut laptop, &mut desk);
	for device in [&laptop, &desk] {
		assert_eq!(covered(&world, device, file), [first, third]);
	}
	let found = packs(&world, &laptop, file);
	assert_eq!(found[0].file, file);
	assert_eq!(found[0].content, Hash::of(b"the pack"));
	assert_eq!(found[0].length, Some(8));
	assert_eq!(found[0].stated_by, [World::id(made)]);
	assert_eq!(found[0].holds.len(), 5);
	nibkeep_testkit::assert_empty!(packs(&world, &laptop, other));
	// One made later, that builds on them all, covers the others too, but not the current ones.
	let mut later = laptop.clone();
	let current = world.current(&later, file, &CONTENT);
	assert_eq!(current.len(), 2, "two versions made apart are both current");
	let retracted = world.current(&laptop, file, &PACK);
	world.record(&mut later, vec![Operation::retract(file, retracted)]);
	assert_eq!(
		packs(&world, &later, file).len(),
		1,
		"a replaced one counts"
	);
	pack(&mut world, &mut later, file, &[second, last, after, apart]);
	let state = world.state(&later);
	let versions = state.storage().of_field(file, &CONTENT).infallible();
	let here = world.here(&later);
	let mut each: Vec<Vec<usize>> = (packs(&world, &later, file).iter())
		.map(|pack| {
			let covers = |of: &StatementId| pack.covers(*of, &state, &here).infallible();
			let mut covered: Vec<usize> = (versions.iter())
				.filter_map(covers)
				.map(|id| {
					(0..1000)
						.find(|&number| World::id(number) == id)
						.expect("it is")
				})
				.collect();
			covered.sort_unstable();
			covered
		})
		.collect();
	each.sort();
	assert_eq!(each, [vec![first, third], vec![second, last]]);
}

#[test]
fn a_version_that_a_purge_states_again_stays_covered() {
	let mut world = World::new("packs and a purge");
	let mut laptop = Device::of(0);
	let top = world.top();
	let file = world.file(&mut laptop, "notes.md", top);
	let second = world.edit(&mut laptop, file, "second");
	world.edit(&mut laptop, file, "last");
	let made = pack(&mut world, &mut laptop, file, &[0, second]);
	// The changes of the first version and of the pack go, and what they stated stays.
	world.purge(&mut laptop, 0, &[CONTENT]);
	assert_eq!(covered(&world, &laptop, file), [0, second]);
	world.purge(&mut laptop, made, &[PACK]);
	assert_eq!(covered(&world, &laptop, file), [0, second]);
}

/// A log that holds another change, on which every other builds, whose ID starts as one's.
struct Alike<'a>(Here<'a>, Start);

impl Changes for Alike<'_> {
	type Error = Infallible;

	fn builds_on(&self, later: ChangeId, earlier: ChangeId) -> Result<bool, Infallible> {
		Ok(earlier == other() || self.0.builds_on(later, earlier)?)
	}

	fn restated_from(
		&self,
		purge: ChangeId,
		statement: StatementId,
	) -> Result<Option<ChangeId>, Infallible> {
		self.0.restated_from(purge, statement)
	}

	fn removal_restated_from(
		&self,
		purge: ChangeId,
		statement: StatementId,
	) -> Result<Option<ChangeId>, Infallible> {
		self.0.removal_restated_from(purge, statement)
	}

	fn next_of_author(&self, of: ChangeId, most: usize) -> Result<Vec<ChangeId>, Infallible> {
		self.0.next_of_author(of, most)
	}

	fn starting(&self, start: Start) -> Result<Vec<ChangeId>, Infallible> {
		let mut starting = self.0.starting(start)?;
		starting.extend((start == self.1).then(other));
		Ok(starting)
	}

	fn is_awaited(&self, change: ChangeId) -> Result<bool, Infallible> {
		self.0.is_awaited(change)
	}
}

/// The other change of [`Alike`].
fn other() -> ChangeId {
	ChangeId::from_hash(Hash::of(b"another change"))
}

#[test]
fn a_pack_covers_neither_of_two_that_start_alike_and_none_if_it_names_them_wrongly() {
	let mut world = World::new("packs that name wrongly");
	let mut laptop = Device::of(0);
	let top = world.top();
	let file = world.file(&mut laptop, "notes.md", top);
	let second = world.edit(&mut laptop, file, "second");
	world.edit(&mut laptop, file, "last");
	let before = laptop.clone();
	pack(&mut world, &mut laptop, file, &[0, second]);
	assert_eq!(covered(&world, &laptop, file), [0, second]);
	let alike = Alike(world.here(&laptop), start_of(World::id(0)));
	assert_eq!(covered_by(&world, &laptop, file, &alike), [second]);
	let Value::Bytes(right) = holding([0, second].map(World::id)) else {
		panic!("bytes");
	};
	assert_eq!(right.len(), 16);
	let turned = [&right[8..], &right[..8]].concat();
	let twice = [&right[..], &right[8..]].concat();
	for holds in [
		Value::Bytes(turned),
		Value::Bytes(twice),
		Value::Bytes(right[..12].to_vec()),
		Value::Bytes(Vec::new()),
		Value::Integer(2),
	] {
		let mut device = before.clone();
		state_pack(&mut world, &mut device, (file, PACK), holds);
		nibkeep_testkit::assert_empty!(covered(&world, &device, file));
	}
}
