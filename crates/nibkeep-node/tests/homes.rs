//! The homes of files and folders (`docs/spec/files.md`, section 1): what an older program
//! put in folders gets one home by itself, and the other folders show it too; a home it has
//! already stays; and what moves to another space goes with the folder that is its home.

use std::fs;

use crate::common::{library, now, pair_device, sync_rounds, this_day, today, values};
use nibkeep_base::EntityId;
use nibkeep_model::{FieldName, Name, TypeName, Value, fields};
use nibkeep_node::{Behind, Edit, FileFrom, Library, MoveHistory, MoveSecrets};
use nibkeep_std::{ALSO_IN, FILE, FOLDER, IN_FOLDER, LOGIN, PARENT_FOLDER};
use nibkeep_testkit::TestRng;

/// Lets a library write as a program from before homes did: it migrates nothing.
fn older(library: &mut Library) {
	library.set_migrations(Vec::new());
}

/// Lets a library migrate again, and does.
fn newer(library: &mut Library, at: u64, rng: &mut TestRng) {
	library.set_migrations(nibkeep_std::migrations());
	library
		.migrate(library.personal_space(), at, rng)
		.expect("migrates");
}

/// An entity of a type, named, in folders as `field` puts it there.
fn named(
	library: &mut Library,
	(of_type, name): (&TypeName, &str),
	(field, folders): (&FieldName, &[EntityId]),
	at: u64,
	rng: &mut TestRng,
) -> EntityId {
	let mut entered = vec![(fields::NAME, Value::Name(Name::new(name)))];
	entered.extend(
		folders
			.iter()
			.map(|folder| (field.clone(), Value::Reference(*folder))),
	);
	library
		.create_entity(
			library.personal_space(),
			std::slice::from_ref(of_type),
			entered,
			at,
			rng,
		)
		.expect("creates")
}

/// Puts an entity in one more folder, as an older program does.
fn put(library: &mut Library, (entity, folder): (EntityId, EntityId), at: u64, rng: &mut TestRng) {
	library
		.edit_entity(
			library.personal_space(),
			entity,
			vec![Edit::Add(IN_FOLDER, Value::Reference(folder))],
			&today(),
			at,
			rng,
		)
		.expect("puts it there");
}

/// The home of an entity, the folders that show it too, and those it is in by the earlier
/// shape.
fn places(library: &Library, entity: EntityId) -> [Vec<EntityId>; 3] {
	[PARENT_FOLDER, ALSO_IN, IN_FOLDER].map(|field| {
		let mut folders: Vec<EntityId> = values(library, entity, &field)
			.iter()
			.filter_map(Value::as_reference)
			.collect();
		folders.sort();
		folders
	})
}

#[test]
fn the_folder_it_was_put_in_first_becomes_its_home() {
	let mut rng = TestRng::new("homes, first");
	let (_, mut library) = library("homes, first", &mut rng);
	older(&mut library);
	let none = (&IN_FOLDER, &[][..]);
	let mut folders: Vec<EntityId> = ["Christmas", "Family", "Best"]
		.iter()
		.map(|name| named(&mut library, (&FOLDER, name), none, now(), &mut rng))
		.collect();
	// Put in them in the order of their IDs turned around, so that no ID decides.
	folders.sort();
	folders.reverse();
	let [first, second, third] = folders[..] else {
		panic!("three folders");
	};
	let photo = named(&mut library, (&FILE, "a.jpg"), none, now(), &mut rng);
	for (number, folder) in [first, second, third, second].into_iter().enumerate() {
		put(
			&mut library,
			(photo, folder),
			now() + 1000 * (number as u64 + 1),
			&mut rng,
		);
	}
	put(&mut library, (second, first), now() + 9000, &mut rng);
	let login = named(
		&mut library,
		(&LOGIN, "Bank"),
		(&IN_FOLDER, &[first, second]),
		now() + 9000,
		&mut rng,
	);

	newer(&mut library, now() + 10_000, &mut rng);
	let mut others = vec![second, third];
	others.sort();
	assert_eq!(places(&library, photo), [vec![first], others, vec![]]);
	assert_eq!(places(&library, second), [vec![first], vec![], vec![]]);
	// A record stays in all the folders it is in.
	let mut both = vec![first, second];
	both.sort();
	assert_eq!(places(&library, login), [vec![], vec![], both]);
	// Nothing is left to do.
	assert_eq!(
		library
			.migrate(library.personal_space(), now() + 11_000, &mut rng)
			.expect("migrates"),
		Vec::new()
	);
}

#[test]
fn a_home_it_has_already_stays() {
	let mut rng = TestRng::new("homes, already");
	let (_, mut library) = library("homes, already", &mut rng);
	let none = (&PARENT_FOLDER, &[][..]);
	let [documents, best] = ["Documents", "Best"]
		.map(|name| named(&mut library, (&FOLDER, name), none, now(), &mut rng));
	let letter = named(
		&mut library,
		(&FILE, "Letter.odt"),
		(&PARENT_FOLDER, &[documents]),
		now(),
		&mut rng,
	);
	// An older program puts it in one more folder, and then in its home again.
	older(&mut library);
	put(&mut library, (letter, best), now() + 1000, &mut rng);
	put(&mut library, (letter, documents), now() + 2000, &mut rng);
	newer(&mut library, now() + 3000, &mut rng);
	assert_eq!(
		places(&library, letter),
		[vec![documents], vec![best], vec![]]
	);
}

#[test]
fn a_move_by_an_older_program_meanwhile_moves_the_home() {
	let mut rng = TestRng::new("homes, meanwhile");
	let (_, mut laptop) = library("homes, meanwhile", &mut rng);
	let mut desktop = pair_device(&mut laptop, "homes, meanwhile", "desktop", &mut rng);
	older(&mut laptop);
	older(&mut desktop);
	let none = (&IN_FOLDER, &[][..]);
	let [inbox, archive] =
		["Inbox", "Archive"].map(|name| named(&mut laptop, (&FOLDER, name), none, now(), &mut rng));
	let letter = named(
		&mut laptop,
		(&FILE, "Letter.odt"),
		(&IN_FOLDER, &[inbox]),
		now(),
		&mut rng,
	);
	let at = sync_rounds(&mut laptop, &mut desktop, now(), 1);

	newer(&mut laptop, at, &mut rng);
	assert_eq!(places(&laptop, letter), [vec![inbox], vec![], vec![]]);
	desktop
		.edit_entity(
			desktop.personal_space(),
			letter,
			vec![Edit::Set(IN_FOLDER, vec![Value::Reference(archive)])],
			&today(),
			at,
			&mut rng,
		)
		.expect("moves it");
	sync_rounds(&mut laptop, &mut desktop, at, 2);
	for library in [&laptop, &desktop] {
		assert_eq!(places(library, letter), [vec![archive], vec![], vec![]]);
	}
}

#[test]
fn a_file_added_to_folders_gets_the_first_as_its_home() {
	let mut rng = TestRng::new("homes, added");
	let (_, mut library) = library("homes, added", &mut rng);
	let space = library.personal_space();
	let [christmas, best, family] = ["Christmas", "Best", "Family"].map(|name| {
		library
			.folder_named(space, (name, None), None, now(), &mut rng)
			.expect("makes it")
			.0
	});
	let on_disk =
		nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), "homes, added, files");
	let path = on_disk.join("a.txt");
	fs::write(&path, "a photo").expect("writes");
	let into = |folders: &[EntityId]| FileFrom {
		folders: folders.to_vec(),
		..FileFrom::default()
	};
	let added = library
		.add_file_from(space, &path, &into(&[christmas, best]), now(), &mut rng)
		.expect("adds");
	assert_eq!(
		places(&library, added.file),
		[vec![christmas], vec![best], vec![]]
	);
	// Found again, in folders that show it already and in one more.
	library
		.add_file_from(
			space,
			&path,
			&into(&[best, christmas, family]),
			now(),
			&mut rng,
		)
		.expect("adds");
	let mut shown = vec![best, family];
	shown.sort();
	assert_eq!(
		places(&library, added.file),
		[vec![christmas], shown, vec![]]
	);
}

#[test]
fn a_folder_is_found_by_its_name_in_its_home() {
	let mut rng = TestRng::new("homes, by name");
	let (_, mut library) = library("homes, by name", &mut rng);
	let space = library.personal_space();
	let mut folder_named = |name: &str, parent: Option<EntityId>| {
		library
			.folder_named(space, (name, parent), None, now(), &mut rng)
			.expect("finds or makes it")
	};
	let (google, made) = folder_named("Google Photos", None);
	assert!(made);
	let (inside, made) = folder_named("Best", Some(google));
	assert!(made);
	let (at_the_top, made) = folder_named("Best", None);
	assert!(made);
	assert_ne!(inside, at_the_top);
	assert_eq!(folder_named("Best", Some(google)), (inside, false));
	assert_eq!(folder_named("Best", None), (at_the_top, false));
	// One moved to the top is found there, not where it was.
	library
		.edit_entity(
			space,
			inside,
			vec![Edit::Set(
				PARENT_FOLDER,
				vec![Value::Reference(nibkeep_files::top(space))],
			)],
			&today(),
			now() + 1000,
			&mut rng,
		)
		.expect("moves it");
	let (another, made) = library
		.folder_named(space, ("Best", Some(google)), None, now() + 2000, &mut rng)
		.expect("makes it");
	assert!(made && another != inside);
}

#[test]
fn what_moves_to_another_space_goes_with_its_home() {
	let mut rng = TestRng::new("homes, another space");
	let (_, mut library) = library("homes, another space", &mut rng);
	let personal = library.personal_space();
	let household = library
		.create_space("Household", now(), &mut rng)
		.expect("makes the space");
	let mut made = |of_type: &TypeName, name: &str, home: Option<EntityId>| {
		let home: Vec<EntityId> = home.into_iter().collect();
		let homes = (&PARENT_FOLDER, home.as_slice());
		named(&mut library, (of_type, name), homes, now(), &mut rng)
	};
	let house = made(&FOLDER, "House", Some(nibkeep_files::top(personal)));
	let garden = made(&FOLDER, "Garden", Some(house));
	let plan = made(&FILE, "Plan.pdf", Some(garden));
	let best = made(&FOLDER, "Best", None);
	let rose = made(&FILE, "Rose.jpg", Some(best));
	// The garden's folder only also shows the rose, and the best photos the plan.
	for (entity, folder) in [(rose, garden), (plan, best)] {
		library
			.edit_entity(
				personal,
				entity,
				vec![Edit::Add(ALSO_IN, Value::Reference(folder))],
				&today(),
				now(),
				&mut rng,
			)
			.expect("shows it there");
	}
	let preview = library
		.move_preview(personal, garden, household)
		.expect("previews");
	assert_eq!(preview.entities, [garden, plan]);
	let mut staying = vec![house, best];
	staying.sort();
	let mut named_staying = preview.staying;
	named_staying.sort();
	assert_eq!(named_staying, staying);

	library
		.move_entity(
			personal,
			garden,
			household,
			MoveHistory::Bring,
			Behind::Keep,
			MoveSecrets::Bring,
			now() + 1000,
			&mut rng,
		)
		.expect("moves");
	let there = |entity: EntityId| {
		let (space, now) = library
			.moved_into(personal, entity)
			.expect("reads")
			.expect("moved");
		assert_eq!(space, household);
		now
	};
	let in_household = |entity: EntityId, field: &FieldName| -> Vec<Value> {
		library
			.entity(household, entity, this_day())
			.expect("reads")
			.expect("the entity")
			.values(field)
			.iter()
			.map(|shown| shown.value.clone())
			.collect()
	};
	// Its home stays, so it is at the top there; the plan is in it, as before.
	assert_eq!(
		in_household(there(garden), &PARENT_FOLDER),
		[Value::Reference(nibkeep_files::top(household))]
	);
	assert_eq!(
		in_household(there(plan), &PARENT_FOLDER),
		[Value::Reference(there(garden))]
	);
	assert_eq!(in_household(there(plan), &ALSO_IN), []);
	assert!(library.moved_into(personal, rose).expect("reads").is_none());
}
