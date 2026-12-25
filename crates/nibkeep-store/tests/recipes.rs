//! Recipes in the log file: each is a row beside its change's, and the change's row holds what
//! names one that is not there.

use std::path::PathBuf;

use nibkeep_base::cbor;
use nibkeep_crypto::SigningKey;
use nibkeep_log::{ChangeId, Parcel, Received, SpaceKeys};
use nibkeep_model::{Operation, Statement, Value};
use nibkeep_store::{StoredLog, log_path};
use nibkeep_testkit::{TestRng, millis_at};

const DRIFT: u64 = 3_600_000;

fn start() -> u64 {
	millis_at("2026-12-24", 10, 0)
}

/// What a column of bytes holds.
type Column = Option<Vec<u8>>;

/// A device of a space, with the space's log on its disk.
struct Device {
	rng: TestRng,
	keys: SpaceKeys,
	author: SigningKey,
	path: PathBuf,
	space: nibkeep_base::SpaceId,
}

impl Device {
	fn new(name: &str) -> Self {
		let mut rng = TestRng::new(name);
		let (space, keys) = (rng.space_id(), SpaceKeys::new(0, rng.key()));
		Self::of(name, space, keys)
	}

	/// Another device of the same space.
	fn another(&self, name: &str) -> Self {
		Self::of(name, self.space, self.keys.clone())
	}

	fn of(name: &str, space: nibkeep_base::SpaceId, keys: SpaceKeys) -> Self {
		let mut rng = TestRng::new(name);
		let root = nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), name);
		Self {
			author: rng.signing_key(),
			rng,
			keys,
			path: log_path(&root, space),
			space,
		}
	}

	fn open(&self) -> StoredLog {
		StoredLog::open(
			&self.path,
			self.space,
			&self.keys,
			&nibkeep_testkit::storage_key(),
			DRIFT,
			[],
		)
		.expect("opens")
	}

	/// Commits a change with the recipe `recipe`.
	fn version(&mut self, stored: &mut StoredLog, recipe: &[u8]) -> Parcel {
		let statement = Statement::new(
			self.rng.statement_id(),
			self.rng.entity_id(),
			"org.nibkeep.name".parse().expect("a field name"),
			Value::Text("notes.md".into()),
		);
		stored
			.commit_with_recipe(
				&self.author,
				&self.keys,
				(vec![Operation::assert(statement)], Some(recipe.to_vec())),
				start(),
				&mut self.rng,
			)
			.expect("commits")
	}

	/// The recipe that the log holds of a change, opened.
	fn recipe(&self, stored: &StoredLog, id: ChangeId) -> Option<Vec<u8>> {
		stored.log().recipe(id, &self.keys).expect("reads")
	}

	/// The rows of the closed log file that a query for two columns gives.
	fn rows(&self, sql: &str) -> Vec<(Column, Column)> {
		let connection = rusqlite::Connection::open(&self.path).expect("opens the file");
		let mut query = connection.prepare(sql).expect("reads");
		let rows = query
			.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
			.expect("reads");
		rows.map(|row| row.expect("a row")).collect()
	}

	/// Runs `sql` on the closed log file.
	fn write(&self, sql: &str) {
		let connection = rusqlite::Connection::open(&self.path).expect("opens the file");
		assert_eq!(connection.execute(sql, []).expect("writes"), 1);
	}
}

/// What each change's row holds of its recipe, and the recipe beside it, in their order.
const RECIPES: &str = "SELECT recipe_hash, sealed FROM changes LEFT JOIN recipes USING (n)
	ORDER BY n";

/// Whether the log has all of a change, so that a sync asks for nothing more of it.
fn has_all(stored: &StoredLog, id: ChangeId) -> bool {
	let summaries = stored.log().summaries().expect("reads");
	let summary = summaries.iter().find(|summary| summary.id == id);
	summary.expect("is accepted").complete
}

#[test]
fn a_recipe_is_a_row_beside_its_changes_and_read_again() {
	let mut phone = Device::new("recipe row");
	let mut stored = phone.open();
	let parcel = phone.version(&mut stored, b"pieces");
	let sealed = parcel.recipe.clone().expect("has one");
	drop(stored);
	assert_eq!(phone.rows(RECIPES), [(None, Some(sealed.to_bytes()))]);
	let stored = phone.open();
	assert_eq!(phone.recipe(&stored, parcel.id()), Some(b"pieces".to_vec()));
	assert_eq!(
		stored.log().parcel(parcel.id()).expect("reads"),
		Some(parcel)
	);
	assert_eq!(
		stored.check_log_file(&|| false),
		Some(Vec::new()),
		"the file checks out"
	);
}

#[test]
fn a_recipe_that_comes_after_its_change_completes_it() {
	let mut phone = Device::new("recipe later");
	let laptop = phone.another("recipe later on the laptop");
	let mut on_phone = phone.open();
	let parcel = phone.version(&mut on_phone, b"pieces");
	let name = parcel.change.recipe().expect("has one");
	let without = Parcel {
		recipe: None,
		..parcel.clone()
	};
	let mut on_laptop = laptop.open();
	on_laptop
		.receive(&without, &laptop.keys, start())
		.expect("accepts the change");
	assert!(!has_all(&on_laptop, parcel.id()));
	drop(on_laptop);
	let missing = [(Some(name.as_bytes().to_vec()), None)];
	assert_eq!(laptop.rows(RECIPES), missing);

	let mut on_laptop = laptop.open();
	assert!(!has_all(&on_laptop, parcel.id()));
	assert_eq!(
		on_laptop.log().parcel(parcel.id()).expect("reads"),
		Some(without)
	);
	let received = on_laptop.receive(&parcel, &laptop.keys, start());
	assert_eq!(received.expect("keeps it"), Received::Completed);
	assert!(has_all(&on_laptop, parcel.id()));
	drop(on_laptop);
	let sealed = parcel.recipe.clone().expect("has one");
	assert_eq!(laptop.rows(RECIPES), [(None, Some(sealed.to_bytes()))]);
	let on_laptop = laptop.open();
	assert!(has_all(&on_laptop, parcel.id()));
	assert_eq!(
		on_laptop.log().parcel(parcel.id()).expect("reads"),
		Some(parcel)
	);
}

#[test]
fn a_change_that_waits_keeps_its_recipe_in_the_file() {
	let mut phone = Device::new("recipe waits");
	let laptop = phone.another("recipe waits on the laptop");
	let mut on_phone = phone.open();
	let first = phone.version(&mut on_phone, b"one");
	let second = phone.version(&mut on_phone, b"two");
	let mut on_laptop = laptop.open();
	let received = on_laptop.receive(&second, &laptop.keys, start());
	assert_eq!(received.expect("keeps it"), Received::Waiting);
	drop(on_laptop);
	let waiting = laptop.rows("SELECT recipe, NULL FROM waiting");
	assert_eq!(waiting, [(second.recipe.as_ref().map(cbor::to_vec), None)]);
	let mut on_laptop = laptop.open();
	on_laptop
		.receive(&first, &laptop.keys, start())
		.expect("accepts both");
	drop(on_laptop);
	let on_laptop = laptop.open();
	assert_eq!(laptop.recipe(&on_laptop, first.id()), Some(b"one".to_vec()));
	assert_eq!(
		laptop.recipe(&on_laptop, second.id()),
		Some(b"two".to_vec())
	);
}

#[test]
fn a_purge_deletes_the_recipe_and_leaves_its_name() {
	let mut phone = Device::new("recipe purged");
	let mut stored = phone.open();
	let parcel = phone.version(&mut stored, b"pieces");
	let name = parcel.change.recipe().expect("has one");
	let sealed = parcel.recipe.as_ref().expect("has one").to_bytes();
	let payload = stored.log().payload(parcel.id(), &phone.keys);
	let operations = payload.expect("opens").expect("is there").operations;
	let Operation::Assert { statement, .. } = &operations[0] else {
		panic!("it states something");
	};
	stored
		.purge(
			&phone.author,
			&phone.keys,
			&[statement.id],
			start(),
			&mut phone.rng,
		)
		.expect("purges");
	assert_eq!(phone.recipe(&stored, parcel.id()), None);
	drop(stored);
	let rows = phone.rows(RECIPES);
	assert_eq!(rows[0], (Some(name.as_bytes().to_vec()), None));
	let folder = phone.path.parent().expect("a folder");
	assert!(!nibkeep_testkit::holds_anywhere(folder, &sealed));
	let stored = phone.open();
	let held = stored.log().parcel(parcel.id()).expect("reads");
	assert_eq!(held.expect("held").change, parcel.change);
	assert_eq!(stored.check_log_file(&|| false), Some(Vec::new()));
}

#[test]
fn a_damaged_recipe_is_found_and_a_repair_leaves_its_change_out_or_in_without_it() {
	let mut phone = Device::new("recipe damaged");
	let mut stored = phone.open();
	let first = phone.version(&mut stored, b"one");
	let second = phone.version(&mut stored, b"two");
	drop(stored);
	phone.write("UPDATE recipes SET sealed = zeroblob(length(sealed)) WHERE n = 2");
	let stored = phone.open();
	let problems = stored.check_log_file(&|| false).expect("not stopped");
	assert_eq!(problems.len(), 1, "{problems:?}");
	drop(stored);
	let repaired = StoredLog::repair(
		&phone.path,
		phone.space,
		&phone.keys,
		&nibkeep_testkit::storage_key(),
		DRIFT,
		[],
		false,
	);
	repaired.expect("repairs");
	// What the damaged recipe was named by is lost with it, so its change comes again from
	// another replica.
	let mut stored = phone.open();
	assert_eq!(phone.recipe(&stored, first.id()), Some(b"one".to_vec()));
	assert!(!stored.log().contains(second.id()).expect("reads"));
	stored
		.receive(&second, &phone.keys, start())
		.expect("accepts it again");
	assert_eq!(phone.recipe(&stored, second.id()), Some(b"two".to_vec()));
	assert_eq!(stored.check_log_file(&|| false), Some(Vec::new()));
}

#[test]
fn a_recipe_of_no_change_is_found() {
	let mut phone = Device::new("recipe astray");
	let mut stored = phone.open();
	phone.version(&mut stored, b"pieces");
	drop(stored);
	phone.write("INSERT INTO recipes (n, sealed) VALUES (7, x'00')");
	let stored = phone.open();
	let problems = stored.check_log_file(&|| false).expect("not stopped");
	assert_eq!(problems.len(), 1, "{problems:?}");
}
