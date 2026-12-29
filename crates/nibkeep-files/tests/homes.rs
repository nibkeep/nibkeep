//! Where files and folders are: the order of moves, loops, and what no home names.

use nibkeep_files::{DEEPEST, Folders, Kind, NoPath};
use nibkeep_model::storage::Infallibly as _;
use nibkeep_model::{Name, Operation, Value, fields};
use nibkeep_std::{ATTACHED_TO, BOOK, FILE, FOLDER, PARENT_FOLDER, SECRET_FILE};

use crate::common::{Device, World, listed, sync};

#[test]
fn the_move_recorded_last_counts() {
	let mut world = World::new("last move");
	let (mut laptop, mut desktop) = (Device::default(), Device::default());
	let top = world.top();
	let a = world.folder(&mut laptop, "a", top);
	let b = world.folder(&mut laptop, "b", top);
	let file = world.file(&mut laptop, "file", top);
	sync(&mut laptop, &mut desktop);
	world.record_at(&mut laptop, 5000, vec![]);
	world.move_to(&mut desktop, file, b);
	world.move_to(&mut laptop, file, a);
	sync(&mut laptop, &mut desktop);
	// Both moves are current, as neither saw the other, and the later one counts.
	assert_eq!(world.current(&laptop, file, &PARENT_FOLDER).len(), 2);
	assert_eq!(world.home(&laptop, file), a);
	assert_eq!(world.paths(&desktop), ["a/", "a/file", "b/"]);
}

#[test]
fn a_file_attached_to_a_record_is_in_a_folder_only_once_put_in_one() {
	let mut world = World::new("attached");
	let mut laptop = Device::default();
	let top = world.top();
	let folder = world.folder(&mut laptop, "Papers", top);
	let record = world.entity();
	let is_book = world.statement(record, fields::TYPE, Value::Text(BOOK.to_string()));
	world.record(&mut laptop, vec![Operation::assert(is_book)]);
	let scan = world.entity();
	let said = [
		(fields::TYPE, Value::Text(SECRET_FILE.to_string())),
		(fields::NAME, Value::Name(Name::new("passport.pdf"))),
		(ATTACHED_TO, Value::Reference(record)),
	]
	.map(|(field, value)| Operation::assert(world.statement(scan, field, value)));
	world.record(&mut laptop, said.to_vec());
	// A place of the whole space writes no copy of it.
	assert_eq!(world.paths(&laptop), ["Papers/"]);
	nibkeep_testkit::assert_empty!(world.contents(&laptop, top).apart);
	let mut desktop = laptop.clone();
	world.move_to(&mut laptop, scan, folder);
	assert_eq!(world.paths(&laptop), ["Papers/", "Papers/passport.pdf"]);
	world.move_to(&mut laptop, scan, top);
	assert_eq!(world.paths(&laptop), ["Papers/", "passport.pdf"]);
	// Attached to nothing any more, it is a file as any other.
	let attached = world.current(&desktop, scan, &ATTACHED_TO);
	world.record(&mut desktop, vec![Operation::retract(scan, attached)]);
	assert_eq!(world.paths(&desktop), ["Papers/", "passport.pdf"]);
}

#[test]
fn a_change_moves_a_folder_with_all_it_holds() {
	let mut world = World::new("a folder moves");
	let mut laptop = Device::default();
	let top = world.top();
	let a = world.folder(&mut laptop, "a", top);
	let b = world.folder(&mut laptop, "b", a);
	world.file(&mut laptop, "file", b);
	let c = world.folder(&mut laptop, "c", top);
	world.move_to(&mut laptop, b, c);
	assert_eq!(world.paths(&laptop), ["a/", "c/", "c/b/", "c/b/file"]);
	world.rename(&mut laptop, c, "d");
	assert_eq!(world.paths(&laptop), ["a/", "d/", "d/b/", "d/b/file"]);
	assert_eq!(listed(&world.contents(&laptop, b)), ["file"]);
}

#[test]
fn two_folders_moved_into_each_other_apart_make_no_loop() {
	let mut world = World::new("no loop");
	let (mut laptop, mut desktop) = (Device::default(), Device::default());
	let top = world.top();
	let a = world.folder(&mut laptop, "a", top);
	let b = world.folder(&mut laptop, "b", top);
	world.file(&mut laptop, "in a", a);
	world.file(&mut laptop, "in b", b);
	sync(&mut laptop, &mut desktop);
	world.move_to(&mut laptop, a, b);
	world.record_at(&mut desktop, 5000, vec![]);
	world.move_to(&mut desktop, b, a);
	sync(&mut laptop, &mut desktop);
	// The one recorded last would close the loop, and is skipped.
	assert_eq!(world.paths(&laptop), ["b/", "b/a/", "b/a/in a", "b/in b"]);
	assert_eq!(world.paths(&desktop), world.paths(&laptop));
	// Once the loop would be open, a new move goes through.
	world.move_to(&mut laptop, a, top);
	world.move_to(&mut laptop, b, a);
	assert_eq!(world.paths(&laptop), ["a/", "a/b/", "a/b/in b", "a/in a"]);
}

#[test]
fn a_folder_never_moves_into_itself() {
	let mut world = World::new("into itself");
	let mut laptop = Device::default();
	let top = world.top();
	let a = world.folder(&mut laptop, "a", top);
	let b = world.folder(&mut laptop, "b", a);
	world.move_to(&mut laptop, a, a);
	assert_eq!(world.home(&laptop, a), top);
	world.move_to(&mut laptop, a, b);
	assert_eq!(world.home(&laptop, a), top);
}

#[test]
fn what_no_folder_holds_is_at_the_top() {
	let mut world = World::new("at the top");
	let mut laptop = Device::default();
	let top = world.top();
	let a = world.folder(&mut laptop, "a", top);
	let in_a = world.file(&mut laptop, "in a", a);
	let nowhere = world.entity();
	let operations = [
		(fields::TYPE, Value::Text(FILE.to_string())),
		(fields::NAME, Value::Name(Name::new("nowhere"))),
	]
	.map(|(field, value)| Operation::assert(world.statement(nowhere, field, value)));
	world.record(&mut laptop, operations.into());
	// A home that is no folder, or that is not here, is the top.
	world.file(&mut laptop, "in a file", in_a);
	let elsewhere = world.entity();
	world.file(&mut laptop, "elsewhere", elsewhere);
	// What folders do not hold is not listed.
	world.make(&mut laptop, &BOOK, "a book", a);
	assert_eq!(
		world.paths(&laptop),
		["a/", "a/in a", "elsewhere", "in a file", "nowhere"]
	);
	// A retraction moves nothing.
	let homes = world.current(&laptop, in_a, &PARENT_FOLDER);
	world.record(&mut laptop, vec![Operation::retract(in_a, homes)]);
	assert_eq!(world.home(&laptop, in_a), a);
}

#[test]
fn of_moves_at_one_time_none_goes_before_one_that_it_replaced() {
	let mut world = World::new("at one time");
	let mut laptop = Device::default();
	let top = world.top();
	let folders = ["a", "b", "c"].map(|name| world.folder(&mut laptop, name, top));
	world.tick = 0;
	// However their random IDs order, each move replaces the one before.
	for _ in 0..8 {
		let file = world.file(&mut laptop, "file", top);
		for folder in folders {
			world.move_to(&mut laptop, file, folder);
			assert_eq!(world.home(&laptop, file), folder);
		}
	}
	// Two that say they replaced each other, as only a faulty device writes, are read alike
	// everywhere.
	let file = world.file(&mut laptop, "file", top);
	let one = world.statement(file, PARENT_FOLDER, Value::Reference(folders[0]));
	let other = world.statement(file, PARENT_FOLDER, Value::Reference(folders[1]));
	let last = if one.id < other.id {
		folders[1]
	} else {
		folders[0]
	};
	let operations = vec![
		Operation::replace(one.clone(), [other.id]),
		Operation::replace(other, [one.id]),
	];
	world.record_at(&mut laptop, 9000, operations);
	assert_eq!(world.home(&laptop, file), last);
}

#[test]
fn what_is_merged_into_a_folder_moves_it() {
	let mut world = World::new("merged, moved");
	let mut laptop = Device::default();
	let top = world.top();
	let a = world.folder(&mut laptop, "a", top);
	let b = world.folder(&mut laptop, "b", top);
	// No folder, but put into one after the folder it is merged into was made.
	let book = world.make(&mut laptop, &BOOK, "a book", b);
	world.put(&mut laptop, book, fields::MERGED_INTO, Value::Reference(a));
	assert_eq!(world.home(&laptop, a), b);
	assert_eq!(world.contents(&laptop, b).paths.len(), 1);
}

#[test]
fn a_folder_merged_into_another_leads_to_it() {
	let mut world = World::new("merged");
	let mut laptop = Device::default();
	let top = world.top();
	let a = world.folder(&mut laptop, "a", top);
	let b = world.folder(&mut laptop, "b", top);
	let in_a = world.file(&mut laptop, "in a", a);
	world.file(&mut laptop, "in b", b);
	world.record_at(&mut laptop, 5000, vec![]);
	world.rename(&mut laptop, b, "both");
	world.put(&mut laptop, a, fields::MERGED_INTO, Value::Reference(b));
	assert_eq!(world.home(&laptop, in_a), b);
	assert_eq!(world.paths(&laptop), ["both/", "both/in a", "both/in b"]);
}

#[test]
fn nothing_said_of_the_top_counts() {
	let mut world = World::new("the top");
	let mut infected = Device::default();
	let top = world.top();
	let a = world.folder(&mut infected, "a", top);
	let file = world.file(&mut infected, "file", a);
	let at_top = world.file(&mut infected, "at the top", top);
	let before = world.paths(&infected);
	world.delete(&mut infected, top);
	world.put(&mut infected, top, fields::MERGED_INTO, Value::Reference(a));
	world.put(&mut infected, top, PARENT_FOLDER, Value::Reference(a));
	world.put(
		&mut infected,
		top,
		fields::TYPE,
		Value::Text(FOLDER.to_string()),
	);
	assert_eq!(world.paths(&infected), before);
	assert_eq!(world.home(&infected, at_top), top);
	// Nor is anything merged into it.
	world.put(&mut infected, a, fields::MERGED_INTO, Value::Reference(top));
	assert_eq!(world.home(&infected, file), a);
	assert_eq!(world.paths(&infected), before);
}

#[test]
fn a_folder_and_a_secret_file_stay_what_they_were() {
	let mut world = World::new("stay");
	let mut infected = Device::default();
	let top = world.top();
	let a = world.folder(&mut infected, "a", top);
	let file = world.file(&mut infected, "file", a);
	let secret = world.make(&mut infected, &SECRET_FILE, "secret", a);
	for entity in [a, secret] {
		world.put(
			&mut infected,
			entity,
			fields::TYPE,
			Value::Text(FILE.to_string()),
		);
	}
	assert_eq!(world.home(&infected, file), a);
	let state = world.state(&infected);
	let here = world.here(&infected);
	let folders = Folders::read(&state, world.space, &here).infallible();
	assert_eq!(folders.kind(a).infallible(), Some(Kind::Folder));
	assert_eq!(folders.kind(secret).infallible(), Some(Kind::SecretFile));
	assert_eq!(folders.kind(file).infallible(), Some(Kind::File));
	assert_eq!(folders.kind(top).infallible(), None);
}

#[test]
fn no_folder_moves_into_one_that_is_too_deep() {
	let mut world = World::new("too deep");
	let mut infected = Device::default();
	let top = world.top();
	let mut chain = Vec::new();
	let mut at = top;
	for _ in 0..DEEPEST + 2 {
		at = world.folder(&mut infected, "d", at);
		chain.push(at);
	}
	// The last one is in as many folders as may be, and so has no path.
	assert_eq!(world.home(&infected, at), chain[DEEPEST]);
	let deeper = world.folder(&mut infected, "deeper", at);
	assert_eq!(world.home(&infected, deeper), top);
	let contents = world.contents(&infected, top);
	assert_eq!(contents.apart, [(at, NoPath::Depth)]);
	let deepest = format!("{}d", "d/".repeat(DEEPEST));
	assert!(contents.paths.contains_key(&deepest));
}

#[test]
fn no_folder_moves_to_where_what_it_holds_is_too_deep() {
	let mut world = World::new("too deep below");
	let mut infected = Device::default();
	let top = world.top();
	// Each new folder at the top takes in all those before it.
	let mut holder = world.folder(&mut infected, "d", top);
	let lowest = holder;
	for _ in 0..=DEEPEST {
		let next = world.folder(&mut infected, "d", top);
		world.move_to(&mut infected, holder, next);
		holder = next;
	}
	// The lowest is in as many folders as may be, and what holds it goes into none.
	let next = world.folder(&mut infected, "e", top);
	world.move_to(&mut infected, holder, next);
	assert_eq!(world.home(&infected, holder), top);
	assert_eq!(
		world.contents(&infected, top).apart,
		[(lowest, NoPath::Depth)]
	);
	assert_eq!(world.folder_paths(&infected)[&lowest], None);
	// Once the lowest is elsewhere, it does.
	world.move_to(&mut infected, lowest, top);
	world.move_to(&mut infected, holder, next);
	assert_eq!(world.home(&infected, holder), next);
	// Now nothing goes into the deepest, until all of it is back at the top.
	let state = world.state(&infected);
	let here = world.here(&infected);
	let folders = Folders::read(&state, world.space, &here).infallible();
	let deepest = folders.folder_at(&format!("e{}", "/d".repeat(DEEPEST + 1)));
	let deepest = deepest.infallible().expect("the deepest folder");
	assert_eq!(folders.way_to(deepest).len(), DEEPEST + 2);
	world.move_to(&mut infected, lowest, deepest);
	assert_eq!(world.home(&infected, lowest), top);
	world.move_to(&mut infected, holder, top);
	assert_eq!(world.home(&infected, holder), top);
	world.move_to(&mut infected, lowest, deepest);
	assert_eq!(world.home(&infected, lowest), deepest);
}

#[test]
fn folders_of_records_that_go_too_deep_are_listed() {
	let mut world = World::new("records too deep");
	let mut infected = Device::default();
	let top = world.top();
	let mut at = top;
	for _ in 0..=DEEPEST {
		at = world.folder(&mut infected, "d", at);
	}
	world.login(&mut infected, at);
	let of_records = |world: &World, device: &Device| world.contents(device, top).of_records;
	assert_eq!(of_records(&world, &infected).len(), DEEPEST + 1);
	// One that is too deep has no path, so the folder that holds it is not of records alone.
	let lowest = world.folder(&mut infected, "d", at);
	world.login(&mut infected, lowest);
	nibkeep_testkit::assert_empty!(of_records(&world, &infected));
}
