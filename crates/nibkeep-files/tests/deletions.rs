//! What a deletion takes: only what whoever deleted could know of.

use nibkeep_model::{Name, Operation, Value, fields};
use nibkeep_std::{CONTENT, EXECUTABLE, FILE, IN_FOLDER, PARENT_FOLDER, SECRET_FILE, SIZE};
use proptest::prelude::*;

use crate::common::{Device, NOTHING, World, check_listing, listed, sync};

#[test]
fn deleting_a_folder_takes_what_it_holds() {
	let mut world = World::new("takes all");
	let mut laptop = Device::default();
	let top = world.top();
	let a = world.folder(&mut laptop, "a", top);
	let b = world.folder(&mut laptop, "b", a);
	world.file(&mut laptop, "file", b);
	world.file(&mut laptop, "beside", top);
	world.delete(&mut laptop, a);
	let contents = world.contents(&laptop, top);
	assert_eq!(listed(&contents), ["beside"]);
	assert_eq!(
		contents.taken.keys().collect::<Vec<_>>(),
		["a", "a/b", "a/b/file"]
	);
	world.restore(&mut laptop, a);
	assert_eq!(world.paths(&laptop), ["a/", "a/b/", "a/b/file", "beside"]);
}

#[test]
fn what_changed_apart_from_a_deletion_stays_with_its_folders() {
	let mut world = World::new("stays");
	let (mut laptop, mut desktop) = (Device::default(), Device::default());
	let top = world.top();
	let a = world.folder(&mut laptop, "a", top);
	let b = world.folder(&mut laptop, "b", a);
	let c = world.folder(&mut laptop, "c", a);
	let edited = world.file(&mut laptop, "edited", b);
	world.file(&mut laptop, "left alone", b);
	world.file(&mut laptop, "in c", c);
	sync(&mut laptop, &mut desktop);
	world.delete(&mut laptop, a);
	world.edit(&mut desktop, edited, "a new version");
	sync(&mut laptop, &mut desktop);
	for device in [&laptop, &desktop] {
		assert_eq!(world.paths(device), ["a/", "a/b/", "a/b/edited"]);
	}
	// Deleted again, now that it was seen, it goes.
	world.delete(&mut laptop, a);
	assert_eq!(world.paths(&laptop), NOTHING);
}

#[test]
fn every_part_of_the_shape_keeps_a_file() {
	for (field, value) in [
		(fields::NAME, Value::Name(Name::new("renamed"))),
		(CONTENT, crate::common::content("edited")),
		(EXECUTABLE, Value::Boolean(true)),
	] {
		let mut world = World::new("shape");
		let mut laptop = Device::default();
		let top = world.top();
		let a = world.folder(&mut laptop, "a", top);
		let file = world.file(&mut laptop, "file", a);
		let mut desktop = laptop.clone();
		world.delete(&mut laptop, a);
		world.put(&mut desktop, file, field.clone(), value);
		sync(&mut laptop, &mut desktop);
		assert_eq!(world.paths(&laptop).len(), 2, "{field}");
	}
	// What says nothing of where or what it is does not, as a note on it.
	let mut world = World::new("no shape");
	let mut laptop = Device::default();
	let top = world.top();
	let file = world.file(&mut laptop, "file", top);
	let mut desktop = laptop.clone();
	world.delete(&mut laptop, file);
	world.put(&mut desktop, file, SIZE, Value::Integer(7));
	sync(&mut laptop, &mut desktop);
	assert_eq!(world.paths(&laptop), NOTHING);
}

#[test]
fn the_size_of_a_secret_file_tells_of_a_version() {
	let mut world = World::new("secret size");
	let mut laptop = Device::default();
	let top = world.top();
	let secret = world.make(&mut laptop, &SECRET_FILE, "secret", top);
	let mut desktop = laptop.clone();
	world.delete(&mut laptop, secret);
	world.put(&mut desktop, secret, SIZE, Value::Integer(7));
	sync(&mut laptop, &mut desktop);
	assert_eq!(world.paths(&laptop), ["secret"]);
}

#[test]
fn what_moved_in_or_out_apart_stays() {
	let mut world = World::new("moved");
	let (mut laptop, mut desktop) = (Device::default(), Device::default());
	let top = world.top();
	let a = world.folder(&mut laptop, "a", top);
	let out = world.file(&mut laptop, "out", a);
	let into = world.file(&mut laptop, "in", top);
	sync(&mut laptop, &mut desktop);
	world.delete(&mut laptop, a);
	world.move_to(&mut desktop, out, top);
	world.move_to(&mut desktop, into, a);
	world.file(&mut desktop, "new", a);
	sync(&mut laptop, &mut desktop);
	assert_eq!(world.paths(&laptop), ["a/", "a/in", "a/new", "out"]);
}

#[test]
fn a_folder_changed_apart_keeps_all_it_holds() {
	let mut world = World::new("the folder moved");
	let (mut laptop, mut desktop) = (Device::default(), Device::default());
	let top = world.top();
	let a = world.folder(&mut laptop, "a", top);
	world.file(&mut laptop, "file", a);
	sync(&mut laptop, &mut desktop);
	world.delete(&mut laptop, a);
	world.rename(&mut desktop, a, "renamed");
	sync(&mut laptop, &mut desktop);
	assert_eq!(world.paths(&laptop), ["renamed/", "renamed/file"]);
}

#[test]
fn a_later_change_brings_a_deleted_file_back() {
	let mut world = World::new("back");
	let mut laptop = Device::default();
	let top = world.top();
	let file = world.file(&mut laptop, "file", top);
	world.delete(&mut laptop, file);
	assert_eq!(world.paths(&laptop), NOTHING);
	world.edit(&mut laptop, file, "again");
	assert_eq!(world.paths(&laptop), ["file"]);
}

#[test]
fn one_of_several_deletions_is_enough() {
	let mut world = World::new("several");
	let (mut laptop, mut desktop) = (Device::default(), Device::default());
	let top = world.top();
	let a = world.folder(&mut laptop, "a", top);
	let file = world.file(&mut laptop, "file", a);
	sync(&mut laptop, &mut desktop);
	world.delete(&mut laptop, a);
	world.edit(&mut desktop, file, "edited");
	world.delete(&mut desktop, file);
	sync(&mut laptop, &mut desktop);
	assert_eq!(world.paths(&laptop), NOTHING);
	// Two that each saw a part take nothing that neither saw whole.
	let mut world = World::new("parts");
	let (mut laptop, mut desktop) = (Device::default(), Device::default());
	let top = world.top();
	let a = world.folder(&mut laptop, "a", top);
	let b = world.folder(&mut laptop, "b", a);
	sync(&mut laptop, &mut desktop);
	world.rename(&mut laptop, a, "a renamed");
	world.delete(&mut laptop, a);
	world.rename(&mut desktop, b, "b renamed");
	world.delete(&mut desktop, a);
	sync(&mut laptop, &mut desktop);
	assert_eq!(world.paths(&laptop), ["a renamed/", "a renamed/b renamed/"]);
}

#[test]
fn a_migration_running_late_brings_nothing_back() {
	let mut world = World::new("migrated");
	let mut laptop = Device::default();
	let top = world.top();
	let a = world.folder(&mut laptop, "a", top);
	let file = world.file(&mut laptop, "file", a);
	world.put(&mut laptop, file, IN_FOLDER, Value::Reference(a));
	let earlier = world.current(&laptop, file, &IN_FOLDER);
	let mut desktop = laptop.clone();
	world.delete(&mut laptop, a);
	// A device that had not seen the deletion moves the file to its newer shape.
	let written = world.migrated(file, PARENT_FOLDER, Value::Reference(a), &earlier);
	let homes = world.current(&desktop, file, &PARENT_FOLDER);
	let operation = Operation::replace(written, earlier.into_iter().chain(homes));
	world.record(&mut desktop, vec![operation]);
	sync(&mut laptop, &mut desktop);
	assert_eq!(world.paths(&laptop), NOTHING);
	// But one that comes from an edit made apart keeps the file.
	let edit = world.edit(&mut desktop, file, "edited apart");
	let Operation::Assert { statement, .. } = &world.changes[edit].operations[0] else {
		panic!("an edit asserts");
	};
	let from = statement.id;
	let written = world.migrated(file, CONTENT, crate::common::content("moved"), &[from]);
	world.record(&mut desktop, vec![Operation::replace(written, [from])]);
	sync(&mut laptop, &mut desktop);
	assert_eq!(world.paths(&laptop), ["a/", "a/file"]);
}

#[test]
fn a_note_that_names_nothing_here_or_itself_ends() {
	let mut world = World::new("notes");
	let mut laptop = Device::default();
	let top = world.top();
	let file = world.file(&mut laptop, "file", top);
	let mut infected = laptop.clone();
	world.delete(&mut laptop, file);
	let unknown = world.statement(file, CONTENT, Value::Boolean(true)).id;
	let one = world.migrated(file, CONTENT, crate::common::content("one"), &[unknown]);
	let mut other = world.migrated(file, CONTENT, crate::common::content("two"), &[one.id]);
	other.qualifiers = one.qualifiers.clone();
	let operations = vec![Operation::assert(one), Operation::assert(other)];
	world.record(&mut infected, operations);
	sync(&mut laptop, &mut infected);
	// It only takes the infected device's own statements out of the count.
	assert_eq!(world.paths(&laptop), NOTHING);
}

#[test]
fn what_a_purge_states_again_counts_as_when_it_was_made() {
	let mut world = World::new("purge");
	let mut laptop = Device::default();
	let top = world.top();
	let a = world.folder(&mut laptop, "a", top);
	let made = world.changes.len();
	let file = world.file(&mut laptop, "file", a);
	let mut desktop = laptop.clone();
	world.delete(&mut laptop, a);
	// A device that had not seen the deletion purges the first version.
	world.edit(&mut desktop, file, "without the password");
	let mut other = laptop.clone();
	let keep = [fields::TYPE, fields::NAME, PARENT_FOLDER];
	world.purge(&mut desktop, made, &keep);
	sync(&mut laptop, &mut desktop);
	assert_eq!(world.paths(&laptop), ["a/", "a/file"], "the edit keeps it");
	// Of a file with nothing new, the purge itself brings nothing back.
	let made_too = world.changes.len();
	let too = world.file(&mut other, "too", a);
	assert!(world.paths(&other).contains(&"a/too".to_owned()));
	let mut purger = other.clone();
	world.delete(&mut other, too);
	world.purge(&mut purger, made_too, &keep);
	sync(&mut other, &mut purger);
	assert!(!world.paths(&other).contains(&"a/too".to_owned()));
}

#[test]
fn a_statement_made_twice_was_seen_with_either() {
	let mut world = World::new("made twice");
	let mut laptop = Device::default();
	let top = world.top();
	let file = world.entity();
	let made = [
		(fields::TYPE, Value::Text(FILE.to_string())),
		(fields::NAME, Value::Name(Name::new("file"))),
		(PARENT_FOLDER, Value::Reference(top)),
	]
	.map(|(field, value)| Operation::assert(world.statement(file, field, value)));
	let mut desktop = Device::default();
	world.record(&mut laptop, made.clone().into());
	world.delete(&mut laptop, file);
	world.record(&mut desktop, made.into());
	sync(&mut laptop, &mut desktop);
	assert_eq!(world.paths(&laptop), NOTHING);
}

/// The rules read straight from the specification, one entity at a time: for each file and
/// folder, its home and whether it is there. Slow, and shaped unlike the crate.
mod by_the_book {
	use std::collections::{BTreeMap, BTreeSet};

	use nibkeep_base::EntityId;
	use nibkeep_model::storage::{Infallibly as _, Statements as _};
	use nibkeep_model::{Operation, Statement, Value, fields};
	use nibkeep_std::{CONTENT, FOLDER, PARENT_FOLDER};

	use crate::common::{Device, World};

	/// Every statement that a device holds, with the number of its change, in the order they
	/// were recorded, which in these tests no two share.
	fn said(world: &World, of: &Device) -> Vec<(usize, Statement)> {
		let mut said: Vec<(usize, Statement)> = Vec::new();
		for &n in &of.holds {
			for operation in &world.changes[n].operations {
				if let Operation::Assert { statement, .. } = operation {
					said.push((n, statement.clone()));
				}
			}
		}
		said.sort_by_key(|(n, statement)| (world.changes[*n].at, statement.id));
		said
	}

	pub(super) fn homes(world: &World, of: &Device) -> BTreeMap<EntityId, EntityId> {
		let said = said(world, of);
		let top = world.top();
		let entities: BTreeSet<EntityId> = said.iter().map(|(_, said)| said.entity).collect();
		let is_folder = |entity: EntityId| {
			said.iter().any(|(_, said)| {
				said.entity == entity
					&& said.field == fields::TYPE
					&& said.value == Value::Text(FOLDER.to_string())
			})
		};
		let mut homes: BTreeMap<EntityId, EntityId> =
			entities.into_iter().map(|entity| (entity, top)).collect();
		for (_, moved) in &said {
			let Value::Reference(to) = moved.value else {
				continue;
			};
			if moved.field != PARENT_FOLDER {
				continue;
			}
			let to = if is_folder(to) { to } else { top };
			let mut up = Some(to);
			let mut inside = false;
			while let Some(at) = up {
				inside |= at == moved.entity;
				up = homes.get(&at).copied().filter(|_| !inside);
			}
			if !inside {
				homes.insert(moved.entity, to);
			}
		}
		homes
	}

	/// What no deletion takes, without the folders on the way to it.
	pub(super) fn stays(world: &World, of: &Device) -> BTreeSet<EntityId> {
		let said = said(world, of);
		let homes = homes(world, of);
		let state = world.state(of);
		let is_current =
			|statement: &Statement| !state.storage().is_superseded(statement.id).infallible();
		let deletions: Vec<(usize, EntityId)> = said
			.iter()
			.filter(|(_, said)| said.field == fields::DELETED && is_current(said))
			.map(|(n, said)| (*n, said.entity))
			.collect();
		let shape = [fields::NAME, PARENT_FOLDER, CONTENT];
		let saw_all_of = |deletion: usize, entity: EntityId| {
			said.iter()
				.filter(|(_, said)| said.entity == entity && shape.contains(&said.field))
				.all(|(n, _)| *n == deletion || world.changes[deletion].built_on.contains(n))
		};
		homes
			.keys()
			.copied()
			.filter(|&entity| {
				!deletions.iter().any(|&(deletion, deleted)| {
					let mut at = entity;
					loop {
						if !saw_all_of(deletion, at) {
							return false;
						}
						if at == deleted {
							return true;
						}
						match homes.get(&at) {
							Some(&home) if home != world.top() => at = home,
							_ => return false,
						}
					}
				})
			})
			.collect()
	}
}

/// What a device does next, by numbers that stand for what it holds.
#[derive(Clone, Debug)]
enum Act {
	Folder(u8, u8),
	File(u8, u8),
	Login(u8),
	Move(u8, u8),
	Rename(u8, u8),
	Edit(u8),
	Delete(u8),
	Restore(u8),
	Sync,
}

fn act() -> impl Strategy<Value = (usize, Act)> {
	let one = any::<u8>;
	let act = prop_oneof![
		3 => (one(), one()).prop_map(|(name, home)| Act::Folder(name, home)),
		3 => (one(), one()).prop_map(|(name, home)| Act::File(name, home)),
		1 => one().prop_map(Act::Login),
		4 => (one(), one()).prop_map(|(what, home)| Act::Move(what, home)),
		2 => (one(), one()).prop_map(|(what, name)| Act::Rename(what, name)),
		2 => one().prop_map(Act::Edit),
		4 => one().prop_map(Act::Delete),
		1 => one().prop_map(Act::Restore),
		2 => Just(Act::Sync),
	];
	(0..3_usize, act)
}

proptest! {
	#![proptest_config(ProptestConfig::with_cases(400))]
	#[test]
	fn random_histories_read_as_the_specification_says(
		acts in prop::collection::vec(act(), 1..60),
		shuffle in any::<u64>(),
	) {
		let mut world = World::new("random");
		let mut devices = vec![Device::default(); 3];
		let mut entities = Vec::new();
		let mut folders = vec![world.top()];
		let names = ["a", "b", "c", "d"];
		for (step, (who, act)) in acts.into_iter().enumerate() {
			// Times that no two changes share, in an order that is not that of the devices.
			let millis = 10_000 + step as u64 * 10;
			let pick = |from: &[nibkeep_base::EntityId], n: u8| {
				(!from.is_empty()).then(|| from[usize::from(n) % from.len()])
			};
			let mut device = devices[who].clone();
			world.record_at(&mut device, millis, vec![]);
			match act {
				Act::Folder(name, home) => {
					let home = pick(&folders, home).expect("the top");
					let name = names[usize::from(name) % names.len()];
					let made = world.folder(&mut device, name, home);
					folders.push(made);
					entities.push(made);
				}
				Act::File(name, home) => {
					let home = pick(&folders, home).expect("the top");
					let name = names[usize::from(name) % names.len()];
					entities.push(world.file(&mut device, name, home));
				}
				Act::Login(home) => {
					let home = pick(&folders, home).expect("the top");
					world.login(&mut device, home);
				}
				Act::Move(what, home) => {
					if let (Some(what), Some(home)) = (pick(&entities, what), pick(&folders, home)) {
						world.move_to(&mut device, what, home);
					}
				}
				Act::Rename(what, name) => {
					if let Some(what) = pick(&entities, what) {
						world.rename(&mut device, what, names[usize::from(name) % names.len()]);
					}
				}
				Act::Edit(what) => {
					if let Some(what) = pick(&entities, what) {
						world.edit(&mut device, what, &step.to_string());
					}
				}
				Act::Delete(what) => {
					if let Some(what) = pick(&entities, what) {
						world.delete(&mut device, what);
					}
				}
				Act::Restore(what) => {
					if let Some(what) = pick(&entities, what) {
						world.restore(&mut device, what);
					}
				}
				Act::Sync => {
					let other = &mut devices[(who + 1) % 3];
					sync(&mut device, other);
				}
			}
			devices[who] = device;
		}
		for device in &devices {
			check(&world, device, shuffle)?;
		}
	}
}

/// Checks what a device shows against the rules read by the book, whatever order its changes
/// arrived in.
fn check(world: &World, device: &Device, shuffle: u64) -> Result<(), TestCaseError> {
	use std::collections::BTreeSet;

	use nibkeep_files::Folders;
	use nibkeep_model::storage::Infallibly as _;

	let homes = by_the_book::homes(world, device);
	let stays = by_the_book::stays(world, device);
	let mut order: Vec<usize> = device.holds.iter().copied().collect();
	order.sort_by_key(|&n| (n as u64 + 1).wrapping_mul(shuffle | 1));
	let state = world.state_in_order(device, &order);
	prop_assert_eq!(&state, &world.state(device));
	let here = world.here(device);
	let folders = Folders::read(&state, world.space, &here).infallible();
	let mut there = BTreeSet::new();
	for (&entity, &home) in &homes {
		// An entity that this device knows only by a change to it has no type here.
		if folders.kind(entity).infallible().is_none() {
			continue;
		}
		prop_assert_eq!(folders.home(entity).infallible(), home);
		if stays.contains(&entity) {
			let mut at = entity;
			while at != world.top() && there.insert(at) {
				at = homes[&at];
			}
		}
	}
	let contents = folders.contents(world.top()).infallible();
	let mut shown = BTreeSet::new();
	let mut listed_once = 0;
	for at in contents.paths.values() {
		listed_once += at.folders.len() + at.files.len();
		shown.extend(at.folders.iter().copied());
		shown.extend(at.files.iter().map(|(file, _)| *file));
	}
	listed_once += contents.apart.len();
	shown.extend(contents.apart.iter().map(|(entity, _)| *entity));
	prop_assert_eq!(shown.len(), listed_once, "nothing is at two paths");
	prop_assert_eq!(&shown, &there);
	// Each folder holds what the whole space shows below its path.
	for (path, at) in &contents.paths {
		let below: Vec<(&str, &nibkeep_files::AtPath)> = contents
			.paths
			.iter()
			.filter_map(|(other, at)| Some((other.strip_prefix(path)?.strip_prefix('/')?, at)))
			.collect();
		for &folder in &at.folders {
			let alone = folders.contents(folder).infallible();
			check_listing(&folders.listing(folder).infallible(), &alone);
			prop_assert_eq!(&alone.folders, &at.folders);
			prop_assert!(!alone.deleted);
			let held: Vec<(&str, &nibkeep_files::AtPath)> = alone
				.paths
				.iter()
				.map(|(path, at)| (path.as_str(), at))
				.collect();
			prop_assert_eq!(&held, &below);
		}
	}
	Ok(())
}
