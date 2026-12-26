//! Versions of a file that clash, settled apart as files of their own.

use nibkeep_base::{EntityId, SpaceId, StatementId};
use nibkeep_files::{FileBeside, Folders, SETTLED_APART, SettledApart, free_name, marked};
use nibkeep_model::migration::{self, Write};
use nibkeep_model::storage::Infallibly as _;
use nibkeep_model::{FieldName, Operation, Qualifiers, Value, fields};
use nibkeep_std::{
	CONTENT, EXECUTABLE, FILE, LINK_TARGET, MEDIA_TYPE, PARENT_FOLDER, SECRET_CONTENT, SECRET_FILE,
	SIZE, SYMBOLIC_LINK,
};

use crate::common::{Device, World, content, sync};

/// The devices' names, by who they are.
const NAMES: [&str; 3] = ["Laptop", "Desk", "Phone"];

/// What settling the versions of a file apart writes, as a device has it; the versions, by the
/// numbers of the devices that made them.
fn settled(
	world: &World,
	on: &Device,
	file: EntityId,
	versions: &[(StatementId, usize)],
) -> Option<SettledApart> {
	let state = world.state(on);
	let here = world.here(on);
	let folders = Folders::read(&state, world.space, &here).infallible();
	let versions: Vec<(StatementId, String)> = (versions.iter())
		.map(|&(id, who)| (id, NAMES[who].to_owned()))
		.collect();
	folders.settled_apart(file, &versions, false).infallible()
}

/// Two versions of a file that two devices made apart, which one of them holds: the file, and
/// the versions with who made each, in the order of their IDs.
fn made_apart(
	world: &mut World,
	(of_type, field, name): (&nibkeep_model::TypeName, FieldName, &str),
	values: [Value; 2],
) -> (Device, EntityId, Vec<(StatementId, usize)>) {
	let mut laptop = Device::of(0);
	let mut desk = Device::of(1);
	let top = world.top();
	let home = world.folder(&mut laptop, "Letters", top);
	let file = world.make(&mut laptop, of_type, name, home);
	sync(&mut laptop, &mut desk);
	let [one, other] = values;
	world.put(&mut laptop, file, field.clone(), one);
	let mut versions = vec![(world.current(&laptop, file, &field)[0], 0)];
	world.put(&mut desk, file, field.clone(), other);
	versions.push((world.current(&desk, file, &field)[0], 1));
	sync(&mut laptop, &mut desk);
	versions.sort_unstable();
	(laptop, file, versions)
}

/// The fields that writes are to, in their order, with their values.
fn said(writes: &[Write]) -> Vec<(FieldName, Value)> {
	(writes.iter())
		.map(|write| (write.field.clone(), write.value.clone()))
		.collect()
}

#[test]
fn the_first_version_stays_the_file_s_and_the_other_becomes_a_file_beside_it() {
	let mut world = World::new("apart");
	let values = [content("the laptop's"), content("the desk's")];
	let (laptop, file, versions) =
		made_apart(&mut world, (&FILE, CONTENT, "plan.odt"), values.clone());
	let settled = settled(&world, &laptop, file, &versions).expect("they clash");
	let [(first, first_by), (second, second_by)] = versions[..] else {
		panic!("two versions, not {versions:?}");
	};
	assert_eq!(said(&settled.own), [(CONTENT, values[first_by].clone())]);
	assert_eq!(settled.own[0].replaces, [first, second].into());
	assert_eq!(settled.own[0].made, None);
	let [beside] = settled.beside.as_slice() else {
		panic!("one file, not {:?}", settled.beside);
	};
	let label = second.to_string();
	let name = format!("plan (edited on {}).odt", NAMES[second_by]);
	assert_eq!(beside.name, name);
	assert_eq!(beside.version, second);
	assert_eq!(
		beside.entity,
		migration::entity_id(world.space, &SETTLED_APART, file, &label)
	);
	let home = world.home(&laptop, file);
	assert_eq!(
		said(&beside.writes),
		[
			(fields::TYPE, Value::Text(FILE.to_string())),
			(
				fields::NAME,
				Value::Name(nibkeep_model::Name::new(name.as_str()))
			),
			(PARENT_FOLDER, Value::Reference(home)),
			(CONTENT, values[second_by].clone()),
		]
	);
	for write in &beside.writes {
		assert_eq!(write.replaces, [second].into());
		assert_eq!(write.made.as_ref(), Some(&label));
	}
}

#[test]
fn a_file_beside_has_the_media_type_and_the_bit_of_the_file_and_when_its_version_was_modified() {
	let mut world = World::new("apart whole");
	let values = [content("the laptop's"), content("the desk's")];
	let (mut laptop, file, mut versions) =
		made_apart(&mut world, (&FILE, CONTENT, "run.sh"), values);
	let of_type = Value::Text("text/x-shellscript".to_owned());
	world.put(&mut laptop, file, MEDIA_TYPE, of_type.clone());
	// The phone's version says when it was last modified, and that a migration wrote it.
	let modified: nibkeep_time::Edtf = "2026-11-03T10:15:00Z".parse().expect("a time");
	let at = Qualifiers::new().with(fields::MODIFIED, Value::Date(modified));
	let note = migration::note(&SETTLED_APART, [versions[0].0]).expect("a note");
	let version = world.statement(file, CONTENT, content("the phone's"));
	let version = version.with_qualifiers(at.clone().with(fields::MIGRATED_FROM, note));
	let phone_s = version.id;
	world.record(&mut Device::of(2), vec![Operation::assert(version.clone())]);
	world.record(&mut laptop, vec![Operation::assert(version)]);
	versions.push((phone_s, 2));
	versions.sort_unstable();
	let state = world.state(&laptop);
	let here = world.here(&laptop);
	let folders = Folders::read(&state, world.space, &here).infallible();
	let named: Vec<(StatementId, String)> = (versions.iter().rev())
		.map(|&(id, who)| (id, NAMES[who].to_owned()))
		.collect();
	let settled = folders.settled_apart(file, &named, true).infallible();
	let settled = settled.expect("they clash");
	assert_eq!(settled.beside.len(), 2);
	for beside in &settled.beside {
		let said = said(&beside.writes);
		assert_eq!(said.len(), 6);
		assert_eq!(said[3], (MEDIA_TYPE, of_type.clone()));
		assert_eq!(said[4].0, CONTENT);
		assert_eq!(said[5], (EXECUTABLE, Value::Boolean(true)));
	}
	let again = (settled.beside.iter().flat_map(|beside| &beside.writes))
		.chain(&settled.own)
		.find(|write| write.value == content("the phone's"));
	assert_eq!(again.expect("the phone's version").qualifiers, at);
}

#[test]
fn versions_of_one_content_are_one() {
	let mut world = World::new("apart alike");
	// One device states how long the content is, as every new version does.
	let hash = content("alike").as_content().expect("a content");
	let values = [content("alike"), Value::content_of(hash, 5)];
	let (mut laptop, file, mut versions) =
		made_apart(&mut world, (&FILE, CONTENT, "a.bin"), values);
	assert_eq!(settled(&world, &laptop, file, &versions), None);
	let other = world.statement(file, CONTENT, content("another"));
	versions.push((other.id, 2));
	world.record(&mut laptop, vec![Operation::assert(other)]);
	let settled = settled(&world, &laptop, file, &versions).expect("they clash");
	assert_eq!(settled.beside.len(), 1);
	assert_eq!(settled.own[0].replaces.len(), 3);
}

#[test]
fn a_secret_file_says_its_size_apart_and_a_link_has_its_target() {
	let mut world = World::new("apart secret");
	let long = |text: &str, length| {
		Value::content_of(content(text).as_content().expect("a content"), length)
	};
	let values = [long("the laptop's", 12), long("the desk's", 10)];
	let (laptop, file, versions) = made_apart(
		&mut world,
		(&SECRET_FILE, SECRET_CONTENT, ".env"),
		values.clone(),
	);
	let settled_file = settled(&world, &laptop, file, &versions).expect("they clash");
	let size = |who: usize| (SIZE, Value::Integer([12, 10][who]));
	let (first, second) = (versions[0].1, versions[1].1);
	assert_eq!(
		said(&settled_file.own),
		[(SECRET_CONTENT, values[first].clone()), size(first)]
	);
	let beside = said(&settled_file.beside[0].writes);
	assert_eq!(beside[0].1, Value::Text(SECRET_FILE.to_string()));
	assert_eq!(
		beside[3..],
		[size(second), (SECRET_CONTENT, values[second].clone())]
	);

	let targets = ["one", "other"].map(|target| Value::Text(target.to_owned()));
	let (laptop, link, versions) = made_apart(
		&mut world,
		(&SYMBOLIC_LINK, LINK_TARGET, "latest"),
		targets.clone(),
	);
	let settled_link = settled(&world, &laptop, link, &versions).expect("they clash");
	assert_eq!(
		said(&settled_link.own),
		[(LINK_TARGET, targets[versions[0].1].clone())]
	);
	let beside = said(&settled_link.beside[0].writes);
	assert_eq!(beside[3..], [(LINK_TARGET, targets[versions[1].1].clone())]);
}

#[test]
fn what_is_no_file_of_a_folder_is_not_settled() {
	let mut world = World::new("apart nothing");
	let mut laptop = Device::of(0);
	let top = world.top();
	let folder = world.folder(&mut laptop, "Letters", top);
	let file = world.file(&mut laptop, "one.txt", folder);
	let only = world.current(&laptop, file, &CONTENT)[0];
	let name = world.current(&laptop, folder, &fields::NAME)[0];
	for (entity, versions) in [
		(folder, vec![(only, 0), (name, 1)]),
		(file, vec![(only, 0)]),
		(file, vec![]),
	] {
		assert_eq!(settled(&world, &laptop, entity, &versions), None);
	}
}

/// The vectors of `docs/spec/files.md`, section 10.
#[test]
fn the_ids_are_those_of_the_specification() {
	let bytes = |from: u8| std::array::from_fn(|at| from + u8::try_from(at).expect("small"));
	let space = SpaceId::from_bytes(bytes(0));
	let file = EntityId::from_bytes(bytes(16));
	let first = StatementId::from_bytes(bytes(32));
	let second = StatementId::from_bytes(bytes(48));
	let written = |from: &[StatementId], n| {
		migration::statement_id(space, &SETTLED_APART, from.iter().copied(), n).to_string()
	};
	assert_eq!(
		written(&[first, second], 0),
		"2ce6ce65-60c9-4888-949d-94e7d17ae2d8"
	);
	assert_eq!(
		migration::entity_id(space, &SETTLED_APART, file, &second.to_string()).to_string(),
		"81d61228-ecc9-47da-889d-6b6237c0559a"
	);
	assert_eq!(
		written(&[second], 0),
		"4923edd3-bc33-44bf-85f1-3449488a733d"
	);
}

#[test]
fn a_mark_goes_before_the_extension() {
	for (name, with) in [
		("plan.odt", "plan (2).odt"),
		("photos.tar.gz", "photos.tar (2).gz"),
		("Makefile", "Makefile (2)"),
		(".bashrc", ".bashrc (2)"),
		("..x", "..x (2)"),
		(".config.toml", ".config (2).toml"),
		("v1. Last one", "v1. Last one (2)"),
		("notes.", "notes (2)."),
		("a.averyveryverylongone", "a.averyveryverylongone (2)"),
	] {
		assert_eq!(marked(name, "2"), with);
	}
}

#[test]
fn a_name_that_is_taken_gets_the_first_number_that_is_free() {
	let taken = ["plan.odt", "plan (2).odt", "plan (3).odt", "plan (5).odt"];
	for (name, free) in [
		("plan.odt", "plan (4).odt"),
		("plan (2).odt", "plan (4).odt"),
		("plan (5).odt", "plan (4).odt"),
		("list.odt", "list (2).odt"),
		("Makefile", "Makefile (2)"),
		(".env", ".env (2)"),
		// What a person put in brackets stays.
		("report (2019).odt", "report (2019) (2).odt"),
		("part (1).odt", "part (1) (2).odt"),
		("part (02).odt", "part (02) (2).odt"),
		("part(2).odt", "part(2) (2).odt"),
		(" (2).odt", " (2) (2).odt"),
	] {
		assert_eq!(free_name(name, |name| !taken.contains(&name)), free);
	}
}

#[test]
fn a_marked_name_fits_in_a_file_system() {
	let name = format!("{}.odt", "ä".repeat(130));
	for (mark, length) in [("edited on Laptop", 255), ("edited on Laptop2", 254)] {
		let with = marked(&name, mark);
		assert_eq!(with.len(), length);
		assert!(with.ends_with(&format!("ä ({mark}).odt")), "{with}");
	}
}

#[test]
fn a_device_s_name_is_one_that_every_system_can_hold() {
	let mut world = World::new("apart device");
	let values = [content("one"), content("other")];
	let (laptop, file, versions) = made_apart(&mut world, (&FILE, CONTENT, "a.txt"), values);
	let state = world.state(&laptop);
	let here = world.here(&laptop);
	let folders = Folders::read(&state, world.space, &here).infallible();
	let long = "m".repeat(80);
	for (device, shown) in [
		("Olga's \"old\"\n PC: 1/2", "Olga's -old-- PC- 1-2"),
		("  ", "another device"),
		("", "another device"),
		("e\u{301}", "\u{e9}"),
		(long.as_str(), &long[..64]),
	] {
		let versions: Vec<(StatementId, String)> = (versions.iter())
			.map(|&(id, _)| (id, device.to_owned()))
			.collect();
		let settled = folders.settled_apart(file, &versions, false).infallible();
		let beside: Vec<FileBeside> = settled.expect("they clash").beside;
		assert_eq!(beside[0].name, format!("a (edited on {shown}).txt"));
	}
}
