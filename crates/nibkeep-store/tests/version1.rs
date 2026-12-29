//! Log files of version 1, as earlier programs wrote them: a program that has the space alone
//! writes such a file anew as it opens the space, with all that it held, and a damaged one is
//! repaired as one of today is ([storage, log file, version 1]).
//!
//! [storage, log file, version 1]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/storage.md#log-file-version-1

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use nibkeep_base::cbor::{self, ToCbor, Value as Cbor};
use nibkeep_base::{EntityId, Hash, SpaceId};
use nibkeep_crypto::{Envelope, Key, SigningKey};
use nibkeep_log::{Change, ChangeId, History as _, Kind, Log, Parcel, SpaceKeys, Status};
use nibkeep_model::{FieldName, Operation, Statement, Value};
use nibkeep_store::{Damage, PlaceCheck, Repaired, StoreError, StoredLog, found_damaged, log_path};
use nibkeep_testkit::{TestRng, millis_at};
use nibkeep_time::Clock;
use rusqlite::types::Value as Column;
use rusqlite::{Connection, params};

const DRIFT: u64 = 3_600_000;

/// The tables of version 1 whose rows differ from today's.
const TABLES: &str = "
	CREATE TABLE changes (
		sequence INTEGER PRIMARY KEY,
		id BLOB NOT NULL UNIQUE,
		change BLOB NOT NULL,
		tag BLOB NOT NULL UNIQUE,
		payload BLOB,
		depth INTEGER,
		status INTEGER,
		millis INTEGER,
		counter INTEGER,
		purging INTEGER,
		kind INTEGER
	);
	CREATE INDEX changes_pending ON changes (id) WHERE status = 0;
	CREATE INDEX changes_purging ON changes (id) WHERE status = 1 AND purging = 1;
	CREATE INDEX changes_waiting ON changes (sequence) WHERE status IS NULL;
	CREATE INDEX changes_by_time ON changes (millis, counter) WHERE status IS NOT NULL;
	CREATE INDEX changes_governing ON changes (id) WHERE kind = 1 AND status IS NOT NULL;
	CREATE INDEX changes_set_aside ON changes (id) WHERE status = 3;
	CREATE TABLE change_keys (
		change BLOB NOT NULL,
		wrapped_key BLOB NOT NULL,
		PRIMARY KEY (change, wrapped_key)
	) WITHOUT ROWID;
	CREATE TABLE heads (
		change BLOB PRIMARY KEY NOT NULL
	) WITHOUT ROWID;
	CREATE TABLE holders (
		statement BLOB PRIMARY KEY NOT NULL,
		change BLOB NOT NULL
	) WITHOUT ROWID;
	CREATE TABLE blob_keys (
		sealed BLOB NOT NULL,
		wrapped_key BLOB NOT NULL,
		PRIMARY KEY (sealed, wrapped_key)
	) WITHOUT ROWID;
";

/// The tables whose rows are the same in both versions, but for the parts of changes in `kept`.
const SAME: [&str; 10] = [
	"purged",
	"wrapped_keys",
	"verified_blobs",
	"accounts",
	"backup_accounts",
	"damaged_blobs",
	"place_checks",
	"opened",
	"kept",
	"waits",
];

/// All rows of a table.
fn rows(connection: &Connection, table: &str) -> Vec<Vec<Column>> {
	let mut query = connection
		.prepare(&format!("SELECT * FROM {table}"))
		.expect("prepares");
	let columns = query.column_count();
	query
		.query_map([], |row| {
			(0..columns).map(|column| row.get(column)).collect()
		})
		.expect("reads")
		.collect::<Result<_, _>>()
		.expect("reads")
}

/// The change's key wrapped under a random nonce, as every program did before.
fn wrapped_at_random(
	space: SpaceId,
	id: ChangeId,
	wrapped: &[u8],
	keys: &SpaceKeys,
	rng: &mut TestRng,
) -> Vec<u8> {
	let owner = cbor::encode(&Cbor::Array(vec![space.to_cbor(), id.to_cbor()]));
	let envelope: Envelope = cbor::from_slice(wrapped).expect("an envelope");
	(0..=keys.newest().0)
		.filter_map(|number| keys.get(number))
		.find_map(|key| {
			let wrapping = key.derive("nibkeep 2026-10 change keys");
			let key = envelope.open_key(&wrapping, &owner).ok()?;
			Some(cbor::to_vec(&Envelope::seal_key(
				&wrapping, &key, &owner, rng,
			)))
		})
		.unwrap_or_else(|| wrapped.to_vec())
}

/// A log file of version 1 being written.
struct Old<'a> {
	file: Connection,
	space: SpaceId,
	keys: &'a SpaceKeys,
	tags: Key,
	rng: TestRng,
}

impl Old<'_> {
	/// Writes a change, whole, at the end, with its depth and status once it is accepted.
	fn change(&self, change: &Change, payload: Option<&[u8]>, taken: Option<(u64, i64)>) {
		let encoded = cbor::to_vec(change);
		let made = change.timestamp();
		self.file
			.execute(
				"INSERT INTO changes (id, change, tag, payload, depth, status, millis, counter,
						purging, kind)
					VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
				params![
					change.id().hash().to_multihash(),
					encoded,
					self.tags.tag(&encoded).as_slice(),
					payload,
					taken.map(|(depth, _)| depth.cast_signed()),
					taken.map(|(_, status)| status),
					taken.map(|_| made.millis().cast_signed()),
					taken.map(|_| made.counter()),
					taken.map(|_| !change.purges().changes.is_empty()),
					taken.map(|_| i64::from(change.kind() == Kind::Governing)),
				],
			)
			.expect("writes a change");
	}

	/// Writes a wrapped key of a change, wrapped under a random nonce.
	fn key(&mut self, id: ChangeId, wrapped: &[u8]) {
		let wrapped = wrapped_at_random(self.space, id, wrapped, self.keys, &mut self.rng);
		self.file
			.execute(
				"INSERT OR IGNORE INTO change_keys (change, wrapped_key) VALUES (?1, ?2)",
				params![id.hash().to_multihash(), wrapped],
			)
			.expect("writes a key");
	}

	/// Copies the changes that wait for their parents, and the keys beside the changes.
	fn waiting(&mut self, from: &Connection) {
		for row in rows(from, "waiting") {
			let [_, Column::Blob(change), _, payload, _] = &row[..] else {
				panic!("a waiting change: {row:?}");
			};
			let payload = match payload {
				Column::Blob(payload) => Some(&payload[..]),
				_ => None,
			};
			let change: Change = cbor::from_slice(change).expect("a change");
			self.change(&change, payload, None);
		}
		for row in rows(from, "change_keys") {
			let [Column::Blob(change), Column::Blob(key)] = &row[..] else {
				panic!("a key: {row:?}");
			};
			let change = Hash::from_multihash(change).expect("a hash");
			self.key(ChangeId::from_hash(change), key);
		}
	}

	/// Copies which change holds each sealed statement.
	fn holders(&self, from: &Connection) {
		let mut query = from
			.prepare("SELECT h.statement, c.id FROM holders h JOIN changes c ON c.n = h.n")
			.expect("prepares");
		let mut holders = query.query([]).expect("reads");
		while let Some(row) = holders.next().expect("reads") {
			let statement: Vec<u8> = row.get(0).expect("reads");
			let digest: [u8; 32] = row.get(1).expect("reads");
			self.file
				.execute(
					"INSERT INTO holders VALUES (?1, ?2)",
					params![statement, Hash::from_blake3_digest(&digest).to_multihash()],
				)
				.expect("writes a holder");
		}
	}

	/// Writes the wrapped keys of blobs, of which the table said nothing.
	fn blob_keys(&self, from: &Connection) {
		for mut row in rows(from, "blob_keys") {
			row.truncate(3);
			self.file
				.execute(
					"INSERT INTO blob_keys VALUES (?2, ?3)",
					rusqlite::params_from_iter(row),
				)
				.expect("writes a key");
		}
	}

	/// Copies a table whose rows are the same in both versions, but for the parts of changes.
	fn table(&self, from: &Connection, table: &str) {
		let made: String = from
			.query_row(
				"SELECT group_concat(sql, ';') FROM sqlite_schema
					WHERE tbl_name = ?1 AND sql NOT NULL",
				[table],
				|row| row.get(0),
			)
			.expect("its table");
		self.file.execute_batch(&made).expect("makes the table");
		for mut row in rows(from, table) {
			if table == "kept" && row[0] == Column::Integer(0) {
				let Column::Blob(part) = &mut row[3] else {
					panic!("a part: {row:?}");
				};
				let Ok(Cbor::Array(mut items)) = cbor::decode(part) else {
					panic!("a part");
				};
				assert_eq!(items.pop(), Some(Cbor::Null), "no recipe");
				*part = cbor::encode(&Cbor::Array(items));
			}
			let marks = vec!["?"; row.len()].join(", ");
			self.file
				.execute(
					&format!("INSERT INTO {table} VALUES ({marks})"),
					rusqlite::params_from_iter(row),
				)
				.expect("writes a row");
		}
	}
}

/// Writes the closed log file at `path` as an earlier program would have it: the same changes,
/// each whole, in a table whose rows moved to the end when they changed, and everything else
/// that the file holds. The state file stays as it is.
pub(crate) fn write_as_version_1(path: &Path, space: SpaceId, keys: &SpaceKeys) {
	let storage = nibkeep_testkit::storage_key();
	let stored = StoredLog::open(path, space, keys, &storage, DRIFT, []).expect("opens");
	let history = stored.log().history();
	let mut accepted: Vec<_> = history
		.ids()
		.expect("reads")
		.into_iter()
		.map(|id| {
			history
				.get(id)
				.expect("reads")
				.expect("a change")
				.into_owned()
		})
		.collect();
	// In no order that means anything: some changed after others came.
	accepted.sort_by_key(|accepted| Hash::of(&accepted.change.id().hash().to_multihash()));
	let heads = history.heads().expect("reads");
	drop(stored);

	let written = path.with_file_name("version-1");
	let _ = fs::remove_file(&written);
	let from = Connection::open(path).expect("opens");
	let file = Connection::open(&written).expect("opens");
	file.execute_batch(&format!(
		"PRAGMA journal_mode = WAL; PRAGMA application_id = 1313423947; PRAGMA user_version = 1;
		BEGIN; {TABLES}"
	))
	.expect("makes the tables");
	let mut old = Old {
		file,
		space,
		keys,
		tags: storage.derive("nibkeep 2026-10 stored changes"),
		rng: TestRng::new("version 1"),
	};
	old.waiting(&from);
	for accepted in &accepted {
		let status = match accepted.status {
			Status::Pending => 0,
			Status::Applied => 1,
			Status::Ignored => 2,
			Status::SetAside => 3,
		};
		let payload = accepted.payload.as_ref().map(cbor::to_vec);
		old.change(
			&accepted.change,
			payload.as_deref(),
			Some((accepted.depth, status)),
		);
		for key in &accepted.keys {
			old.key(accepted.change.id(), &cbor::to_vec(key));
		}
	}
	for head in heads {
		old.file
			.execute(
				"INSERT INTO heads VALUES (?1)",
				[head.hash().to_multihash()],
			)
			.expect("writes a head");
	}
	old.holders(&from);
	for table in SAME {
		old.table(&from, table);
	}
	old.blob_keys(&from);
	drop(from);
	old.file.execute_batch("COMMIT").expect("commits");
	old.file.close().expect("closes");
	fs::rename(&written, path).expect("puts it in place");
}

/// A device with a space of its own.
struct Setup {
	rng: TestRng,
	keys: SpaceKeys,
	author: SigningKey,
	path: PathBuf,
	space: SpaceId,
	entity: EntityId,
}

impl Setup {
	fn new(test: &str) -> Self {
		let mut rng = TestRng::new(test);
		let space = rng.space_id();
		let mut keys = SpaceKeys::new(0, rng.key());
		keys.insert_secrets(0, rng.key());
		let directory = nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), test);
		Self {
			author: rng.signing_key(),
			entity: rng.entity_id(),
			path: log_path(&directory, space),
			rng,
			keys,
			space,
		}
	}

	fn open(&self) -> Result<StoredLog, StoreError> {
		self.open_with(&self.keys)
	}

	fn open_with(&self, keys: &SpaceKeys) -> Result<StoredLog, StoreError> {
		StoredLog::open(
			&self.path,
			self.space,
			keys,
			&nibkeep_testkit::storage_key(),
			DRIFT,
			[password()],
		)
	}

	fn repair(&self) -> Result<Repaired, StoreError> {
		StoredLog::repair(
			&self.path,
			self.space,
			&self.keys,
			&nibkeep_testkit::storage_key(),
			DRIFT,
			[password()],
			false,
		)
	}

	/// A statement about the entity: a password, or a note.
	fn statement(&mut self, text: &str, secret: bool) -> Statement {
		let field = if secret {
			password()
		} else {
			"org.example.note".parse().expect("a field")
		};
		Statement::new(
			self.rng.statement_id(),
			self.entity,
			field,
			Value::Text(text.into()),
		)
	}

	/// Commits a statement at `at`.
	fn commit(&mut self, stored: &mut StoredLog, text: &str, secret: bool, at: u64) -> Parcel {
		let statement = self.statement(text, secret);
		stored
			.commit(
				&self.author,
				&self.keys,
				vec![Operation::assert(statement)],
				at,
				&mut self.rng,
			)
			.expect("commits")
	}
}

/// Records a check of a plain copy, which only this device knows.
fn record_a_check(stored: &mut StoredLog) {
	let check = PlaceCheck {
		path: "/home/ada/letter.txt".to_owned(),
		content: Hash::of(b"Dear Grace"),
		checked: start(),
		held: true,
	};
	stored
		.record_checks(Vec::new(), Vec::new(), vec![check])
		.expect("records");
}

fn password() -> FieldName {
	"org.nibkeep.password".parse().expect("a field")
}

fn start() -> u64 {
	millis_at("2026-12-24", 10, 0)
}

/// The version of the log file at `path`.
fn version(path: &Path) -> i64 {
	Connection::open(path)
		.expect("opens")
		.query_row("PRAGMA user_version", [], |row| row.get(0))
		.expect("reads")
}

/// Every row of every table of the closed log file at `path`, but those that say which rows
/// changed later than others, which the order of the rows of version 1 said. The keys of blobs
/// are in the order of their blobs, without their numbers.
fn everything(path: &Path) -> BTreeMap<String, Vec<Vec<Column>>> {
	let connection = Connection::open(path).expect("opens");
	let mut query = connection
		.prepare("SELECT name FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'sqlite_%'")
		.expect("prepares");
	let names: Vec<String> = query
		.query_map([], |row| row.get(0))
		.expect("reads")
		.collect::<Result<_, _>>()
		.expect("reads");
	names
		.into_iter()
		.filter(|name| name != "later")
		.map(|name| {
			let mut rows = rows(&connection, &name);
			if name == "blob_keys" {
				rows.sort_by(|one, other| match (&one[1], &other[1]) {
					(Column::Blob(one), Column::Blob(other)) => one.cmp(other),
					_ => panic!("a sealed hash"),
				});
				for row in &mut rows {
					row.remove(0);
				}
			}
			(name, rows)
		})
		.collect()
}

/// Has a replica keep the blobs of three contents, and that of a secret one.
fn keep_blobs(setup: &mut Setup, stored: &mut StoredLog) -> (Vec<Hash>, Hash) {
	let files = [&b"a small file"[..], b"another", b"a third"]
		.into_iter()
		.map(|content| {
			(stored.import_blob(&setup.keys, content, start(), &mut setup.rng))
				.expect("keeps a blob")
		})
		.collect();
	let scan = stored
		.import_secret_blob(&setup.keys, &b"a scan"[..], start(), &mut setup.rng)
		.expect("keeps a secret blob");
	(files, scan)
}

/// Has the rules of today decide which changes count in a space whose log file says that earlier
/// ones did, and checks that they decide as `before` held it, and that it is not asked again.
fn decide_as_before(setup: &Setup, before: &BTreeMap<String, Vec<Vec<Column>>>) {
	let mut stored = setup.open().expect("opens again");
	assert!(stored.is_outdated().expect("reads"));
	stored.decide_again(&setup.keys).expect("decides");
	assert!(!stored.is_outdated().expect("reads"));
	drop(stored);
	let again = everything(&setup.path);
	for table in ["changes", "holders", "purged", "rules"] {
		assert_eq!(again[table], before[table], "{table}");
	}
}

#[test]
fn a_log_file_of_version_1_is_written_anew_with_all_that_it_held() {
	let mut setup = Setup::new("version 1, all");
	let mut stored = setup.open().expect("opens");
	// Another device, which has the space's keys and makes its changes apart.
	let other = setup.rng.signing_key();
	let mut elsewhere = Log::new(setup.space, Clock::new(DRIFT));
	elsewhere.set_secret_fields([password()]);
	let first = setup.commit(&mut stored, "one", false, start());
	let secret = setup.commit(&mut stored, "hunter2", true, start() + 1_000);
	let purged = setup.statement("my address", false);
	let id = purged.id;
	stored
		.commit(
			&setup.author,
			&setup.keys,
			vec![Operation::assert(purged)],
			start() + 2_000,
			&mut setup.rng,
		)
		.expect("commits");
	let (files, scan) = keep_blobs(&mut setup, &mut stored);
	stored.keep_destroyed(true);
	let mut there = Vec::new();
	for index in 0..5_u64 {
		let statement = setup.statement(&format!("elsewhere {index}"), index == 1);
		there.push(
			elsewhere
				.commit(
					&other,
					&setup.keys,
					vec![Operation::assert(statement)],
					start() + 2_100 + index,
					&mut setup.rng,
				)
				.expect("commits"),
		);
	}
	// The other's first two come, one without its payload; its fourth and fifth wait for the
	// third.
	let bare = Parcel {
		payload: None,
		keys: Vec::new(),
		..there[0].clone()
	};
	for parcel in [&bare, &there[1], &there[4], &there[3]] {
		stored
			.receive(parcel, &setup.keys, start() + 3_000)
			.expect("receives");
	}
	// The other purges a change that this device has, which keeps what the purge destroyed.
	stored
		.purge(
			&setup.author,
			&setup.keys,
			&[id],
			start() + 4_000,
			&mut setup.rng,
		)
		.expect("purges");
	record_a_check(&mut stored);
	drop(stored);
	let before = everything(&setup.path);
	for table in [
		"waiting",
		"wrapped_keys",
		"purged",
		"blob_keys",
		"place_checks",
		"holders",
	] {
		assert!(matches!(before[table][..], [_, ..]), "{table}");
	}

	write_as_version_1(&setup.path, setup.space, &setup.keys);
	assert_eq!(version(&setup.path), 1);
	let stored = setup.open().expect("opens");
	assert_eq!(stored.check_log_file(&|| false), Some(Vec::new()));
	assert_eq!(
		stored.check_state_file().expect("checks"),
		Vec::<String>::new()
	);
	let log = stored.log();
	assert!(log.is_complete(first.id()).expect("reads"));
	assert!(log.state().statement(id).expect("reads").is_none());
	assert_eq!(log.change_keys_of(secret.id()).expect("reads"), secret.keys);
	for file in &files {
		assert!(stored.holds_ordinary_blob(file).expect("reads"));
	}
	assert!(stored.has_secret_blob_key(&scan));
	drop(stored);
	assert_eq!(version(&setup.path), 2);
	let after = everything(&setup.path);
	for (table, rows) in before.iter().filter(|(table, _)| *table != "rules") {
		assert_eq!(&after[table], rows, "{table}");
	}
	assert!(!setup.path.with_file_name("tmp").join("repair").exists());

	decide_as_before(&setup, &before);

	// What waits goes on waiting for what it lacks, and is taken in with it.
	let mut stored = setup.open().expect("opens again");
	stored
		.receive(&there[2], &setup.keys, start() + 5_000)
		.expect("receives");
	assert!(stored.log().contains(there[4].id()).expect("reads"));
}

#[test]
fn a_log_file_of_version_1_waits_for_the_program_that_has_the_space_open() {
	let mut setup = Setup::new("version 1, in use");
	let mut stored = setup.open().expect("opens");
	let parcel = setup.commit(&mut stored, "one", false, start());
	drop(stored);
	write_as_version_1(&setup.path, setup.space, &setup.keys);
	// As an earlier program does, which has the space open.
	let lock = fs::File::open(setup.path.with_file_name("lock")).expect("its lock");
	lock.lock_shared().expect("locks");
	let before = fs::read(&setup.path).expect("reads");
	assert!(matches!(setup.open(), Err(StoreError::InUse)));
	assert!(fs::read(&setup.path).expect("reads") == before);
	lock.unlock().expect("unlocks");
	let stored = setup.open().expect("opens");
	assert!(stored.log().contains(parcel.id()).expect("reads"));
}

#[test]
fn a_change_whose_space_key_is_not_there_yet_keeps_its_key_as_it_came() {
	let mut setup = Setup::new("version 1, no key");
	// Another device's change, whose key an earlier program wrapped, comes before the space
	// key that opens it.
	let other = setup.rng.signing_key();
	let statement = setup.statement("one", false);
	let parcel = Log::new(setup.space, Clock::new(DRIFT))
		.commit(
			&other,
			&setup.keys,
			vec![Operation::assert(statement)],
			start(),
			&mut setup.rng,
		)
		.expect("commits");
	let came = wrapped_at_random(
		setup.space,
		parcel.id(),
		&cbor::to_vec(&parcel.keys[0]),
		&setup.keys,
		&mut setup.rng,
	);
	let came = Parcel {
		keys: vec![cbor::from_slice(&came).expect("a key")],
		..parcel.clone()
	};
	let later = SpaceKeys::new(1, setup.rng.key());
	let mut stored = setup.open_with(&later).expect("opens");
	stored.receive(&came, &later, start()).expect("receives");
	drop(stored);
	write_as_version_1(&setup.path, setup.space, &later);
	let mut stored = setup.open_with(&later).expect("opens");
	let kept = stored.log().change_keys_of(parcel.id()).expect("reads");
	assert_eq!(kept, came.keys);
	assert_eq!(stored.check_log_file(&|| false), Some(Vec::new()));
	let mut both = later;
	both.insert(0, setup.keys.get(0).expect("key 0").clone());
	stored.open_changes(&both).expect("opens the changes");
	assert_eq!(
		stored.log().change_keys_of(parcel.id()).expect("reads"),
		parcel.keys
	);
	assert_eq!(stored.search("one").expect("searches").len(), 1);
}

#[test]
fn a_damaged_log_file_of_version_1_is_marked_and_repaired_from_what_reads() {
	let mut setup = Setup::new("version 1, damaged");
	let mut stored = setup.open().expect("opens");
	let kept = setup.commit(&mut stored, "one", false, start());
	let lost = setup.commit(&mut stored, "two", false, start() + 1_000);
	setup.commit(&mut stored, "three", false, start() + 2_000);
	record_a_check(&mut stored);
	let checks = stored.place_checks().expect("reads");
	drop(stored);
	write_as_version_1(&setup.path, setup.space, &setup.keys);
	let id = lost.id().hash().to_multihash();
	let connection = Connection::open(&setup.path).expect("opens");
	let mut change: Vec<u8> = connection
		.query_row("SELECT change FROM changes WHERE id = ?1", [&id], |row| {
			row.get(0)
		})
		.expect("reads");
	let middle = change.len() / 2;
	change[middle] ^= 0x04;
	connection
		.execute(
			"UPDATE changes SET change = ?1 WHERE id = ?2",
			params![change, id],
		)
		.expect("writes");
	drop(connection);
	// It stays as it is, for the repair.
	let before = fs::read(&setup.path).expect("reads");
	assert!(matches!(setup.open(), Err(StoreError::Damaged(_))));
	assert!(fs::read(&setup.path).expect("reads") == before);
	assert_eq!(found_damaged(&setup.path), Some(Damage::Log));
	assert_eq!(
		setup.repair().expect("repairs"),
		Repaired { kept: 2, lost: 1 }
	);
	assert_eq!(found_damaged(&setup.path), None);
	assert_eq!(version(&setup.path), 2);
	let mut stored = setup.open().expect("opens");
	assert_eq!(stored.place_checks().expect("reads"), checks);
	assert!(stored.log().contains(kept.id()).expect("reads"));
	// The one after it waits for it.
	stored
		.receive(&lost, &setup.keys, start() + 3_000)
		.expect("receives");
	assert_eq!(stored.search("three").expect("searches").len(), 1);
	assert_eq!(stored.check_log_file(&|| false), Some(Vec::new()));
}
