//! What is gone, kept up as changes arrive: always what the folders of the space show.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;

use nibkeep_base::EntityId;
use nibkeep_files::{Folders, Gone, Notes, Touched, concerns, reconsider};
use nibkeep_model::storage::{Infallibly as _, Statements as _};
use nibkeep_model::{FieldName, Name, Operation, State, Value, fields};
use nibkeep_std::{ATTACHED_TO, FOLDER, PERSON, SIZE};
use proptest::prelude::*;

use crate::common::{Device, World, sync};

/// What a device keeps of what is gone, as its index would.
#[derive(Default)]
struct Kept {
	gone: BTreeSet<EntityId>,
	notes: RefCell<BTreeMap<EntityId, bool>>,
	/// Whether everything noted was read.
	read_all: Cell<bool>,
}

impl Notes for Kept {
	type Error = Infallible;

	fn noted(&self, entity: EntityId) -> Result<Option<bool>, Infallible> {
		Ok(self.notes.borrow().get(&entity).copied())
	}

	fn any(&self) -> Result<bool, Infallible> {
		Ok(!self.notes.borrow().is_empty())
	}

	fn all(&self) -> Result<Vec<EntityId>, Infallible> {
		self.read_all.set(true);
		Ok(self.notes.borrow().keys().copied().collect())
	}
}

/// What the operations of changes touched, given the state that holds them.
fn touched<'a>(state: &State, operations: impl IntoIterator<Item = &'a Operation>) -> Touched {
	let mut touched = Touched::default();
	let mut note = |entity: EntityId, field: &FieldName, other: Option<EntityId>| {
		if *field == fields::MERGED_INTO {
			touched.merged.insert(entity);
			touched.merged.extend(other);
		} else if concerns(field) {
			touched.entities.insert(entity);
		}
	};
	for operation in operations {
		let past = match operation {
			Operation::Assert {
				statement,
				supersedes,
				..
			} => {
				let other = statement.value.as_reference();
				note(statement.entity, &statement.field, other);
				supersedes
			}
			Operation::Retract { statements, .. } => statements,
			_ => continue,
		};
		for &id in past {
			if let Some(about) = state.storage().about(id).infallible() {
				note(about.entity, &about.field, about.reference);
			}
		}
	}
	touched
}

/// A device that takes in changes a few at a time, and keeps up what is gone.
struct Reader {
	device: Device,
	state: State,
	kept: Kept,
}

impl Reader {
	fn new() -> Self {
		Self {
			device: Device::of(9),
			state: State::new(),
			kept: Kept::default(),
		}
	}

	/// Takes in some changes, by their numbers, whose parents it holds.
	fn take(&mut self, world: &World, changes: &[usize]) {
		self.device.holds.extend(changes);
		world
			.apply_in_order(&mut self.state, &self.device, changes)
			.infallible();
		let operations = changes.iter().flat_map(|&n| &world.changes[n].operations);
		let touched = touched(&self.state, operations);
		self.kept.read_all.set(false);
		self.reconsider(world, Some(&touched));
	}

	/// Takes in all that a device holds, at once.
	fn catch_up(&mut self, world: &World, with: &Device) {
		let new: Vec<usize> = with.holds.difference(&self.device.holds).copied().collect();
		self.take(world, &new);
	}

	fn reconsider(&mut self, world: &World, touched: Option<&Touched>) {
		let here = world.here(&self.device);
		let asked = (&self.state, world.space);
		let standing = reconsider(asked, &here, &self.kept, touched).infallible();
		for (entity, gone) in standing.gone {
			if gone {
				self.kept.gone.insert(entity);
			} else {
				self.kept.gone.remove(&entity);
			}
		}
		let mut notes = self.kept.notes.borrow_mut();
		for (entity, note) in standing.notes {
			match note {
				Some(there) => notes.insert(entity, there),
				None => notes.remove(&entity),
			};
		}
	}

	/// What is gone, as the folders of the space show it, of what they can hold, or for
	/// anything else, as its own deletion says.
	fn shown_gone(&self, world: &World) -> BTreeSet<EntityId> {
		let here = world.here(&self.device);
		let folders = Folders::read(&self.state, world.space, &here).infallible();
		let contents = folders.contents(world.top()).infallible();
		let mut gone: BTreeSet<EntityId> = (contents.taken.into_values())
			.flat_map(|at| {
				let files = at.files.into_iter().map(|(file, _)| file);
				files.chain(at.folders)
			})
			.collect();
		for entity in self.state.entities().infallible() {
			if folders.kind(entity).infallible().is_none()
				&& self.state.is_deleted(entity).infallible()
			{
				gone.insert(entity);
			}
		}
		gone
	}

	/// Checks what is kept against what the folders show, and against what is told anew.
	fn check(&self, world: &World) -> Result<(), TestCaseError> {
		let canonical: BTreeSet<EntityId> = (self.kept.gone.iter().copied())
			.filter(|entity| self.state.canonical(*entity).infallible() == *entity)
			.collect();
		prop_assert_eq!(&canonical, &self.shown_gone(world));
		let mut anew = Self {
			device: self.device.clone(),
			state: self.state.clone(),
			kept: Kept::default(),
		};
		anew.reconsider(world, None);
		prop_assert_eq!(&anew.kept.gone, &canonical);
		prop_assert_eq!(&anew.kept.notes, &self.kept.notes);
		// Each asked about by itself, as of a state of the past, tells the same.
		let here = world.here(&self.device);
		let gone = Gone::from(&self.state, world.space, &here);
		let folders = Folders::read(&self.state, world.space, &here).infallible();
		for entity in self.state.entities().infallible() {
			prop_assert_eq!(gone.holds(entity).infallible(), canonical.contains(&entity));
			let is_folder = folders.is_folder(entity);
			let with = gone.went_with(entity).infallible();
			let noted = self.kept.notes.borrow().contains_key(&entity);
			prop_assert!(with.is_none() || noted);
			prop_assert!(is_folder || with.is_some() == noted);
			if let Some(folder) = with {
				prop_assert_eq!(folder, folders.home(entity).infallible());
			}
		}
		Ok(())
	}

	fn assert(&self, world: &World, gone: &[EntityId]) {
		self.check(world).expect("what is kept is what is shown");
		let gone: BTreeSet<EntityId> = gone.iter().copied().collect();
		assert_eq!(self.kept.gone, gone);
	}
}

#[test]
fn what_went_with_its_folder_is_gone_until_the_folder_is_back() {
	let mut world = World::new("goes with it");
	let mut laptop = Device::default();
	let mut reader = Reader::new();
	let top = world.top();
	let a = world.folder(&mut laptop, "a", top);
	let b = world.folder(&mut laptop, "b", a);
	let file = world.file(&mut laptop, "file", b);
	let beside = world.file(&mut laptop, "beside", top);
	reader.catch_up(&world, &laptop);
	reader.assert(&world, &[]);
	world.delete(&mut laptop, a);
	reader.catch_up(&world, &laptop);
	reader.assert(&world, &[a, b, file]);
	world.delete(&mut laptop, beside);
	reader.catch_up(&world, &laptop);
	reader.assert(&world, &[a, b, file, beside]);
	world.restore(&mut laptop, a);
	reader.catch_up(&world, &laptop);
	reader.assert(&world, &[beside]);
}

#[test]
fn what_changed_apart_from_its_deletion_is_there() {
	let mut world = World::new("changed apart");
	let (mut laptop, mut desktop) = (Device::default(), Device::default());
	let mut reader = Reader::new();
	let top = world.top();
	let a = world.folder(&mut laptop, "a", top);
	let edited = world.file(&mut laptop, "edited", a);
	let left = world.file(&mut laptop, "left alone", a);
	let alone = world.file(&mut laptop, "alone", top);
	sync(&mut laptop, &mut desktop);
	world.delete(&mut laptop, a);
	world.delete(&mut laptop, alone);
	reader.catch_up(&world, &laptop);
	reader.assert(&world, &[a, edited, left, alone]);
	world.edit(&mut desktop, edited, "a new version");
	world.edit(&mut desktop, alone, "a new version");
	reader.catch_up(&world, &desktop);
	reader.assert(&world, &[left]);
	// The folder goes once what kept it there does.
	sync(&mut laptop, &mut desktop);
	world.delete(&mut laptop, edited);
	reader.catch_up(&world, &laptop);
	reader.assert(&world, &[a, edited, left]);
}

#[test]
fn what_leaves_a_deleted_folder_is_there_and_may_take_the_folder_along() {
	let mut world = World::new("leaves");
	let mut laptop = Device::default();
	let mut reader = Reader::new();
	let top = world.top();
	let a = world.folder(&mut laptop, "a", top);
	let b = world.folder(&mut laptop, "b", a);
	let file = world.file(&mut laptop, "file", b);
	world.delete(&mut laptop, a);
	let new = world.file(&mut laptop, "new", b);
	reader.catch_up(&world, &laptop);
	reader.assert(&world, &[file]);
	world.move_to(&mut laptop, new, top);
	reader.catch_up(&world, &laptop);
	reader.assert(&world, &[a, b, file]);
	world.move_to(&mut laptop, b, top);
	reader.catch_up(&world, &laptop);
	reader.assert(&world, &[a]);
}

#[test]
fn a_late_move_that_undoes_another_tells_anew_what_is_gone() {
	let mut world = World::new("late move");
	let mut laptop = Device::default();
	let mut reader = Reader::new();
	let top = world.top();
	let deleted = world.folder(&mut laptop, "deleted", top);
	let moved = world.folder(&mut laptop, "moved", deleted);
	let file = world.file(&mut laptop, "file", moved);
	let outer = world.folder(&mut laptop, "outer", top);
	let inner = world.folder(&mut laptop, "inner", outer);
	let mut desktop = laptop.clone();
	world.move_to(&mut desktop, outer, moved);
	// Later, and apart: into a folder that is in it by then, which makes a loop, so that it
	// never left the folder that is deleted.
	world.tick = 100;
	world.move_to(&mut laptop, moved, inner);
	world.delete(&mut laptop, deleted);
	reader.catch_up(&world, &laptop);
	reader.assert(&world, &[deleted]);
	reader.catch_up(&world, &desktop);
	reader.assert(&world, &[file]);
}

#[test]
fn a_merge_that_another_takes_the_place_of_leaves_a_deleted_file_gone() {
	let mut world = World::new("two merges");
	let mut laptop = Device::default();
	let mut reader = Reader::new();
	let top = world.top();
	let mut files = ["a", "b", "c"].map(|name| world.file(&mut laptop, name, top));
	files.sort_unstable();
	let [least, edited, deleted] = files;
	let merge = |world: &mut World, device: &mut Device, into: EntityId| {
		let into = Value::Reference(into);
		world.put(device, edited, fields::MERGED_INTO, into);
	};
	let (mut desktop, mut phone) = (laptop.clone(), laptop.clone());
	world.delete(&mut laptop, deleted);
	reader.catch_up(&world, &laptop);
	reader.assert(&world, &[deleted]);
	// What was edited apart from the deletion keeps the file that it is merged into.
	world.edit(&mut desktop, edited, "a new version");
	merge(&mut world, &mut desktop, deleted);
	reader.catch_up(&world, &desktop);
	reader.assert(&world, &[]);
	// Of two merges of one file, the one into the smaller ID counts.
	merge(&mut world, &mut phone, least);
	reader.catch_up(&world, &phone);
	reader.assert(&world, &[deleted]);
}

#[test]
fn a_thing_that_no_folder_holds_is_gone_as_its_own_deletion_says() {
	let mut world = World::new("no file");
	let mut laptop = Device::default();
	let mut reader = Reader::new();
	let top = world.top();
	let person = world.make(&mut laptop, &PERSON, "Ada", top);
	let mut desktop = laptop.clone();
	world.delete(&mut laptop, person);
	world.rename(&mut desktop, person, "Ada Lovelace");
	reader.catch_up(&world, &laptop);
	reader.catch_up(&world, &desktop);
	reader.assert(&world, &[person]);
	// Nor is a file that is only attached to a record.
	let a = world.folder(&mut laptop, "a", top);
	let scan = world.entity();
	let kind = Value::Text(nibkeep_std::FILE.to_string());
	world.put(&mut laptop, scan, fields::TYPE, kind);
	world.put(&mut laptop, scan, ATTACHED_TO, Value::Reference(person));
	world.delete(&mut laptop, a);
	reader.catch_up(&world, &laptop);
	reader.assert(&world, &[person, a]);
}

#[test]
fn a_change_to_what_is_there_reads_nothing_of_what_is_gone() {
	let mut world = World::new("reads little");
	let mut laptop = Device::default();
	let mut reader = Reader::new();
	let top = world.top();
	let a = world.folder(&mut laptop, "a", top);
	world.file(&mut laptop, "file", a);
	world.delete(&mut laptop, a);
	reader.catch_up(&world, &laptop);
	assert!(reader.kept.read_all.get(), "a deleted folder is read whole");
	let b = world.folder(&mut laptop, "b", top);
	let file = world.file(&mut laptop, "file", b);
	reader.catch_up(&world, &laptop);
	assert!(!reader.kept.read_all.get(), "made");
	world.edit(&mut laptop, file, "a new version");
	world.rename(&mut laptop, b, "c");
	world.delete(&mut laptop, file);
	reader.catch_up(&world, &laptop);
	assert!(!reader.kept.read_all.get(), "edited, renamed and deleted");
	reader.check(&world).expect("what is kept is what is shown");
}

/// What a device does next, by numbers that stand for what it holds.
#[derive(Clone, Debug)]
enum Act {
	Folder(u8, u8),
	File(u8, u8),
	Move(u8, u8),
	Rename(u8),
	Edit(u8),
	Size(u8),
	Delete(u8),
	Restore(u8),
	Merge(u8, u8),
	Unmerge(u8),
	BecomeFolder(u8),
	Sync,
}

fn act() -> impl Strategy<Value = (usize, Act)> {
	let one = any::<u8>;
	let act = prop_oneof![
		3 => (one(), one()).prop_map(|(name, home)| Act::Folder(name, home)),
		3 => (one(), one()).prop_map(|(name, home)| Act::File(name, home)),
		4 => (one(), one()).prop_map(|(what, home)| Act::Move(what, home)),
		1 => one().prop_map(Act::Rename),
		2 => one().prop_map(Act::Edit),
		1 => one().prop_map(Act::Size),
		5 => one().prop_map(Act::Delete),
		2 => one().prop_map(Act::Restore),
		1 => (one(), one()).prop_map(|(from, into)| Act::Merge(from, into)),
		1 => one().prop_map(Act::Unmerge),
		1 => one().prop_map(Act::BecomeFolder),
		2 => Just(Act::Sync),
	];
	(0..3_usize, act)
}

/// Makes a history of three devices.
fn history(acts: Vec<(usize, Act)>) -> (World, Vec<Device>) {
	let mut world = World::new("random");
	let mut devices = vec![Device::default(); 3];
	// What was made, folders and all, each with the number of the change that made it: a
	// device changes only what it holds.
	let mut entities: Vec<(EntityId, usize)> = Vec::new();
	let mut folders: Vec<(EntityId, usize)> = Vec::new();
	for (step, (who, act)) in acts.into_iter().enumerate() {
		let mut device = devices[who].clone();
		let held = device.holds.clone();
		let pick = |from: &[(EntityId, usize)], n: u8| {
			let here: Vec<EntityId> = (from.iter())
				.filter(|(_, made)| held.contains(made))
				.map(|(entity, _)| *entity)
				.collect();
			(!here.is_empty()).then(|| here[usize::from(n) % here.len()])
		};
		let top = world.top();
		// Times that no two changes share.
		world.record_at(&mut device, 10_000 + step as u64 * 10, vec![]);
		match act {
			Act::Folder(name, home) => {
				let home = pick(&folders, home).unwrap_or(top);
				let made = world.folder(&mut device, &format!("folder {}", name % 4), home);
				folders.push((made, world.changes.len() - 1));
				entities.push((made, world.changes.len() - 1));
			}
			Act::File(name, home) => {
				let home = pick(&folders, home).unwrap_or(top);
				let made = world.file(&mut device, &format!("file {}", name % 4), home);
				entities.push((made, world.changes.len() - 1));
			}
			Act::Move(what, home) => {
				if let Some(what) = pick(&entities, what) {
					// To the top now and then.
					let home = (home % 5 != 0).then(|| pick(&folders, home)).flatten();
					world.move_to(&mut device, what, home.unwrap_or(top));
				}
			}
			Act::Merge(from, into) => {
				if let (Some(from), Some(into)) = (pick(&entities, from), pick(&entities, into)) {
					world.put(
						&mut device,
						from,
						fields::MERGED_INTO,
						Value::Reference(into),
					);
				}
			}
			Act::Rename(n)
			| Act::Edit(n)
			| Act::Size(n)
			| Act::Delete(n)
			| Act::Restore(n)
			| Act::Unmerge(n)
			| Act::BecomeFolder(n) => {
				if let Some(what) = pick(&entities, n) {
					change(&mut world, &mut device, (what, &act), step);
				}
			}
			Act::Sync => {
				let other = &mut devices[(who + 1) % 3];
				sync(&mut device, other);
			}
		}
		devices[who] = device;
	}
	(world, devices)
}

/// Changes one thing as `act` says.
fn change(world: &mut World, device: &mut Device, (what, act): (EntityId, &Act), step: usize) {
	match act {
		Act::Rename(_) => {
			let name = Value::Name(Name::new(format!("name {step}")));
			world.put(device, what, fields::NAME, name);
		}
		Act::Edit(_) => {
			world.edit(device, what, &step.to_string());
		}
		Act::Size(_) => {
			world.put(
				device,
				what,
				SIZE,
				Value::Integer(i64::try_from(step).expect("few steps")),
			);
		}
		Act::Delete(_) => {
			world.delete(device, what);
		}
		Act::Restore(_) => {
			world.restore(device, what);
		}
		Act::Unmerge(_) => {
			let merges = world.current(device, what, &fields::MERGED_INTO);
			world.record(device, vec![Operation::retract(what, merges)]);
		}
		_ => {
			let kind = Value::Text(FOLDER.to_string());
			world.put(device, what, fields::TYPE, kind);
		}
	}
}

proptest! {
	#![proptest_config(ProptestConfig::with_cases(600))]
	#[test]
	fn what_is_kept_of_random_histories_is_what_their_folders_show(
		acts in prop::collection::vec(act(), 1..50),
		order in any::<u64>(),
		at_once in 1..6_usize,
	) {
		let (world, devices) = history(acts);
		let mut all: BTreeSet<usize> = BTreeSet::new();
		for device in &devices {
			all.extend(&device.holds);
		}
		// The changes arrive in an order of their own, each after what it builds on, a few at a
		// time.
		let mut reader = Reader::new();
		let mut waiting = all;
		let mut arriving = Vec::new();
		let mut arrived: BTreeSet<usize> = BTreeSet::new();
		let mut random = order;
		while !waiting.is_empty() {
			let ready: Vec<usize> = (waiting.iter().copied())
				.filter(|&n| world.changes[n].built_on.is_subset(&arrived))
				.collect();
			random = random.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
			let next = ready[(random >> 33) as usize % ready.len()];
			waiting.remove(&next);
			arrived.insert(next);
			arriving.push(next);
			if arriving.len() == at_once || waiting.is_empty() {
				reader.take(&world, &std::mem::take(&mut arriving));
				reader.check(&world)?;
			}
		}
	}
}
