//! The state file: a space's state kept on disk, encrypted, which answers every query as
//! the state in memory does ([technical design: the state file]).
//!
//! [technical design: the state file]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#75-the-state-file

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::fmt::Debug;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use nibkeep_base::{EntityId, Hash, StatementId};
use nibkeep_crypto::Key;
use nibkeep_model::storage::{
	About, AsOf, Infallibly, Kept, Layers, Origin, Scope, Statements, told_apart,
};
use nibkeep_model::{FieldName, Operation, Qualifiers, State, Statement, Value, fields};
use nibkeep_std::{CONTENT, PACK};
use nibkeep_store::{Changes, EncryptedDatabase, MemoryChanges, StateFile, StoreError};
use nibkeep_testkit::TestRng;
use nibkeep_time::Timestamp;
use proptest::prelude::*;

const FIELDS: [&str; 6] = [
	"org.nibkeep.name",
	"org.example.x",
	"org.example.y",
	"org.nibkeep.merged-into",
	"org.nibkeep.deleted",
	"org.nibkeep.type",
];

/// Types, one of whose names begins with another's.
const TYPES: [&str; 3] = ["org.example.a", "org.example.ab", "org.example.b"];

fn directory(name: &str) -> PathBuf {
	nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), name)
}

fn key(seed: &str) -> Key {
	TestRng::new(seed).key()
}

/// Opens a state file of a log that holds a change made at each of the times that [`made`]
/// gives.
fn open(path: &Path, key: &Key) -> Result<StateFile, StoreError> {
	open_with(path, key, changes())
}

fn open_with(path: &Path, key: &Key, changes: Arc<dyn Changes>) -> Result<StateFile, StoreError> {
	let rng = TestRng::new(&format!("{}", path.display()));
	StateFile::open(path, key, changes, rng)
}

/// The times of changes that [`made`] tells: small ones, those whose milliseconds SQLite's
/// integers cannot hold, and the last.
const TIMES: [Timestamp; 8] = [
	at(1),
	at(2),
	at(3),
	at(4),
	at(5),
	Timestamp::new(7, 3),
	at(1 << 63),
	Timestamp::new(u64::MAX, u32::MAX),
];

/// Changes made at [`TIMES`], which tell nothing of what they made.
fn changes() -> Arc<dyn Changes> {
	let changes = MemoryChanges::default();
	for time in TIMES {
		changes.add(change_at(time), time, []);
	}
	Arc::new(changes)
}

/// The hash of the change made at this time.
fn change_at(time: Timestamp) -> Hash {
	Hash::of(format!("{} {}", time.millis(), time.counter()).as_bytes())
}

/// The origin of what the change made at this time asserted.
fn made_at(time: Timestamp) -> Origin {
	Origin::new(time, Some(change_at(time)))
}

fn made(millis: u64) -> Origin {
	made_at(at(millis))
}

/// Stand-in for random bytes: different for every `n`, and ordered like `n`.
fn bytes(n: u16) -> [u8; 16] {
	let mut bytes = [0; 16];
	bytes[..2].copy_from_slice(&n.to_be_bytes());
	bytes
}

fn statement_id(n: u16) -> StatementId {
	StatementId::from_random_bytes(bytes(n))
}

/// The ID that operations give statement `n`: of one, the ID that another goes by where
/// statements of several entities have its own, which no program gives, so that it is none's.
fn given_id(n: u16) -> StatementId {
	if n == 9 {
		told_apart(statement_id(1), entity(1))
	} else {
		statement_id(n)
	}
}

/// The IDs of statements 0 to 12, and those that they go by where statements of several of
/// the entities 0 to 3 have one of them.
fn every_id() -> impl Iterator<Item = StatementId> {
	(0..13).flat_map(|n| {
		let apart = (0..4).map(move |of| told_apart(given_id(n), entity(of)));
		std::iter::once(given_id(n)).chain(apart)
	})
}

fn entity(n: u16) -> EntityId {
	EntityId::from_random_bytes(bytes(n))
}

const fn at(millis: u64) -> Timestamp {
	Timestamp::new(millis, 0)
}

fn statement(id: u16, entity_n: u16, field: &str, value: Value) -> Statement {
	Statement::new(
		statement_id(id),
		entity(entity_n),
		field.parse().expect("a field name"),
		value,
	)
}

/// A value that suits a field, for merges and deletion to happen.
fn value_for(field: &str, n: u16) -> Value {
	match field {
		"org.nibkeep.merged-into" => Value::Reference(entity(n)),
		"org.nibkeep.deleted" => Value::Boolean(n > 0),
		"org.example.y" => Value::Text(format!("value {n}")),
		"org.nibkeep.type" => Value::Text(TYPES[usize::from(n) % 3].to_owned()),
		// Values of three kinds, two of them one content, with its length and without.
		_ => match n {
			1 => Value::content_of(content(1), 10),
			2 => Value::content_of(content(2), 20),
			3 => Value::content(content(1)),
			_ => Value::Integer(i64::from(n)),
		},
	}
}

/// One of a few contents.
fn content(n: u16) -> Hash {
	Hash::of(&n.to_be_bytes())
}

/// When each of a few changes was made, some at once, by their numbers.
const MADE: [u64; 8] = [3, 1, 4, 1, 5, 7, 2, 5];

/// A random operation on a few statements, entities and fields, in one of a few changes, which
/// sometimes states it again from an earlier time, as a purge does. Retractions of secret
/// statements name the secret ones too, 10 to 12.
fn operation() -> impl Strategy<Value = (Operation, Origin)> {
	(
		any::<bool>(),
		0..10_u16,
		0..4_u16,
		prop::sample::select(FIELDS.to_vec()),
		0..4_u16,
		prop::collection::btree_set(0..10_u16, 0..3),
		0..MADE.len(),
		prop::option::weighted(0.2, 0..3_u64),
	)
		.prop_map(
			|(assert, id, entity_n, field, value, superseded, change, earlier)| {
				let ids = |shift: u16| superseded.iter().map(move |n| given_id(n + shift));
				let operation = if assert {
					let mut asserted = statement(id, entity_n, field, value_for(field, value));
					asserted.id = given_id(id);
					Operation::replace(asserted, ids(0))
				} else if value == 0 {
					// The earlier form, which supersedes statements of any entity.
					Operation::Retract {
						entity: None,
						statements: ids(0).collect(),
					}
				} else if entity_n == 0 {
					Operation::retract_secret(ids(3))
				} else {
					Operation::retract(entity(entity_n), ids(0))
				};
				let time = MADE[change];
				let hash = Some(Hash::of(&change.to_be_bytes()));
				let origin = match earlier {
					Some(earlier) => {
						Origin::restated(at(time.saturating_sub(earlier)), at(time), hash)
					}
					None => Origin::new(at(time), hash),
				};
				(operation, origin)
			},
		)
}

/// The changes that these operations came in, which tell what each made.
fn changes_of(operations: &[(Operation, Origin)]) -> Arc<dyn Changes> {
	let changes = MemoryChanges::default();
	let mut made: BTreeMap<Hash, (Timestamp, Vec<&Operation>)> = BTreeMap::new();
	for (operation, origin) in operations {
		let change = origin.change.expect("a change");
		let made = made.entry(change);
		let (_, own) = made.or_insert_with(|| (origin.shown(), Vec::new()));
		if origin.restated.is_none() {
			own.push(operation);
		}
	}
	for (change, (at, own)) in made {
		changes.add(change, at, own);
	}
	for (operation, origin) in operations {
		if let (Some(_), Some(change)) = (origin.restated, origin.change) {
			changes.state_again(change, origin.at, [operation]);
		}
	}
	Arc::new(changes)
}

/// An operation as it acts where the secret statements `secrets` are kept with the
/// ordinary ones: a retraction of secret statements supersedes those alone, of any entity.
fn as_if_ordinary(operation: &Operation, secrets: &BTreeSet<StatementId>) -> Operation {
	match operation {
		Operation::RetractSecret { statements } => Operation::Retract {
			entity: None,
			statements: statements.intersection(secrets).copied().collect(),
		},
		other => other.clone(),
	}
}

/// The answer of the state file, which must read.
fn read<T, E: Debug>(result: Result<T, E>) -> T {
	result.expect("the state file reads")
}

/// Checks that two states answer every query alike.
fn same_answers<A, B>(one: &State<A>, other: &State<B>) -> Result<(), TestCaseError>
where
	A: Statements,
	A::Error: Debug,
	B: Statements<Error = Infallible>,
{
	prop_assert_eq!(read(one.statements()), other.statements().infallible());
	prop_assert_eq!(read(one.entities()), other.entities().infallible());
	prop_assert_eq!(
		read(one.storage().described()),
		other.storage().described().infallible()
	);
	for n in 0..4 {
		let entity = entity(n);
		prop_assert_eq!(
			read(one.canonical(entity)),
			other.canonical(entity).infallible()
		);
		prop_assert_eq!(read(one.merged(entity)), other.merged(entity).infallible());
		prop_assert_eq!(
			read(one.is_deleted(entity)),
			other.is_deleted(entity).infallible()
		);
		prop_assert_eq!(read(one.fields(entity)), other.fields(entity).infallible());
		prop_assert_eq!(read(one.types(entity)), other.types(entity).infallible());
		prop_assert_eq!(
			read(one.referrers(entity)),
			other.referrers(entity).infallible()
		);
		prop_assert_eq!(
			read(one.storage().of_entity(entity)),
			other.storage().of_entity(entity).infallible()
		);
		prop_assert_eq!(
			read(one.storage().current_of_entity(entity)),
			other.storage().current_of_entity(entity).infallible()
		);
		for field in ["org.nibkeep.merged-into", "org.example.x"] {
			let field = field.parse().expect("a field name");
			let referring = other.storage().referring_in(entity, &field).infallible();
			prop_assert_eq!(
				read(one.storage().is_referred_to_in(entity, &field)),
				!referring.is_empty()
			);
			prop_assert_eq!(read(one.storage().referring_in(entity, &field)), referring);
		}
		same_fields(one, other, entity)?;
	}
	let names = read(one.storage().field_names());
	prop_assert!(names.is_sorted());
	for name in other.storage().field_names().infallible() {
		prop_assert!(names.contains(&name), "{}", name);
	}
	for field in FIELDS {
		let field = field.parse().expect("a field name");
		prop_assert_eq!(
			read(one.storage().current_in_field(&field)),
			other.storage().current_in_field(&field).infallible()
		);
		prop_assert_eq!(
			read(one.storage().in_field(&field)),
			other.storage().in_field(&field).infallible()
		);
	}
	for name in TYPES {
		let name = name.parse().expect("a type name");
		prop_assert_eq!(
			read(one.storage().typed(&name)),
			other.storage().typed(&name).infallible()
		);
		for field in FIELDS {
			let field = field.parse().expect("a field name");
			prop_assert_eq!(
				read(one.storage().said_of_typed(&name, &field)),
				other.storage().said_of_typed(&name, &field).infallible()
			);
		}
	}
	same_ranges(one, other)?;
	for n in 0..3 {
		prop_assert_eq!(
			read(one.storage().holding(&content(n))),
			other.storage().holding(&content(n)).infallible()
		);
	}
	for id in every_id() {
		prop_assert_eq!(read(one.statement(id)), other.statement(id).infallible());
		prop_assert_eq!(read(one.recorded(id)), other.recorded(id).infallible());
		prop_assert_eq!(read(one.is_current(id)), other.is_current(id).infallible());
		prop_assert_eq!(
			read(one.storage().replaced(id)),
			other.storage().replaced(id).infallible()
		);
		prop_assert_eq!(
			read(one.storage().replaced_by(id)),
			other.storage().replaced_by(id).infallible()
		);
	}
	Ok(())
}

/// Checks that a storage, read an entity at a time, tells of each statement what another tells
/// of it by itself.
fn same_entities<A, B>(one: &A, other: &B) -> Result<(), TestCaseError>
where
	A: Statements,
	A::Error: Debug,
	B: Statements<Error = Infallible>,
{
	for entity in (0..4).map(entity) {
		let mut ids = Vec::new();
		for held in read(one.whole(entity)) {
			let id = held.id;
			ids.push(id);
			prop_assert_eq!(held.superseded, other.superseded_at(id).infallible());
			prop_assert_eq!(held.asserted_again, other.asserted_again(id).infallible());
			let recorded = other.get(id).infallible().expect("a statement");
			prop_assert_eq!(&held.about, &About::from(&recorded));
			prop_assert_eq!(read(one.about(id)), Some(held.about));
			if let Some(statement) = held.statement {
				prop_assert_eq!(statement, recorded.statement.clone());
			}
			prop_assert_eq!(read(one.get(id)), Some(recorded));
			prop_assert_eq!(held.is_secret, read(one.is_secret(id)));
		}
		let mut all: Vec<StatementId> = Vec::new();
		for (_, of_field) in other.of_entity(entity).infallible() {
			all.extend(of_field);
		}
		all.sort();
		prop_assert_eq!(ids, all);
	}
	Ok(())
}

/// Checks that two states answer alike about ranges of entities, of some fields and of all, and
/// that the parts read from them are the same.
fn same_ranges<A, B>(one: &State<A>, other: &State<B>) -> Result<(), TestCaseError>
where
	A: Statements,
	A::Error: Debug,
	B: Statements<Error = Infallible>,
{
	let all: Vec<FieldName> = FIELDS
		.iter()
		.map(|field| field.parse().expect("a field name"))
		.collect();
	let merges = other
		.storage()
		.current_in_field(&fields::MERGED_INTO)
		.infallible();
	let merges: Vec<_> = merges.iter().collect();
	for (first, last) in [(0, 3), (1, 2), (2, 2), (3, 0)] {
		let (first, last) = (entity(first), entity(last));
		for fields in [&all[..], &all[1..3], &[]] {
			prop_assert_eq!(
				read(one.storage().current_in_range(first, last, fields)),
				other
					.storage()
					.current_in_range(first, last, fields)
					.infallible()
			);
			let (part, other_part) = (
				read(one.excerpt_of_range((first, last), fields, &merges)),
				other
					.excerpt_of_range((first, last), fields, &merges)
					.infallible(),
			);
			prop_assert_eq!(
				part.statements().infallible(),
				other_part.statements().infallible()
			);
		}
	}
	Ok(())
}

/// Checks that two states answer alike about each field of an entity.
fn same_fields<A, B>(
	one: &State<A>,
	other: &State<B>,
	entity: EntityId,
) -> Result<(), TestCaseError>
where
	A: Statements,
	A::Error: Debug,
	B: Statements<Error = Infallible>,
{
	for field in FIELDS {
		let field = field.parse().expect("a field name");
		prop_assert_eq!(
			read(one.current(entity, &field)),
			other.current(entity, &field).infallible()
		);
		prop_assert_eq!(
			read(one.last_written(entity, &field)),
			other.last_written(entity, &field).infallible()
		);
		prop_assert_eq!(
			read(one.storage().count_current(entity, &field)),
			other.storage().count_current(entity, &field).infallible()
		);
		prop_assert_eq!(
			read(one.storage().has_history(entity, &field)),
			other.storage().has_history(entity, &field).infallible()
		);
		prop_assert_eq!(
			read(one.storage().removed_of_field(entity, &field)),
			other
				.storage()
				.removed_of_field(entity, &field)
				.infallible()
		);
	}
	Ok(())
}

/// Checks that a state file without opened secrets finds what the state in memory does of the
/// values edited apart from their removal, whichever change is said to build on which, and
/// that it tells whether to look for one from what it holds: a removal of a statement of the
/// field that another replaced.
fn same_unseen_removals(
	one: &State<StateFile>,
	other: &State,
	builds_on: bool,
) -> Result<(), TestCaseError> {
	let storage = other.storage();
	let replaced: BTreeSet<StatementId> = every_id()
		.flat_map(|id| storage.replaced(id).infallible())
		.collect();
	for (n, field) in (0..4).flat_map(|n| FIELDS.map(|field| (n, field))) {
		let (entity, field) = (entity(n), field.parse().expect("a field name"));
		let edited = storage
			.of_field(entity, &field)
			.infallible()
			.into_iter()
			.any(|id| {
				let mut removals = storage.removals(id).infallible().into_iter();
				replaced.contains(&id)
					&& removals.any(|removal| removal.scope.covers(Some(entity), false))
			});
		prop_assert_eq!(
			read(one.storage().may_have_removed_edited(entity, &field)),
			edited
		);
		let values = read(one.values(entity, &field, None));
		let others = other.values(entity, &field, None).infallible();
		prop_assert_eq!(&values, &others);
		for value in &values {
			prop_assert_eq!(
				read(one.unseen_removals(value, &mut |_, _| Ok::<_, StoreError>(builds_on))),
				other
					.unseen_removals(value, &mut |_, _| Ok::<_, Infallible>(builds_on))
					.infallible()
			);
		}
	}
	Ok(())
}

/// Each test case gets a file of its own.
static CASES: AtomicUsize = AtomicUsize::new(0);

/// Random secret statements, 10 to 12, which ordinary operations never assert.
fn secrets() -> impl Strategy<Value = Vec<(Statement, Timestamp)>> {
	prop::collection::btree_map(
		10..13_u16,
		(
			0..4_u16,
			prop::sample::select(FIELDS.to_vec()),
			0..4_u16,
			0..6_u64,
		),
		0..3,
	)
	.prop_map(|secrets| {
		secrets
			.into_iter()
			.map(|(id, (entity_n, field, value, millis))| {
				(
					statement(id, entity_n, field, value_for(field, value)),
					at(millis),
				)
			})
			.collect()
	})
}

/// What the seal of each secret, 10 to 12, says it replaced.
fn sealed(seals: &[BTreeSet<u16>], id: StatementId) -> Vec<StatementId> {
	(10..13_u16)
		.zip(seals)
		.find(|(n, _)| statement_id(*n) == id)
		.map_or_default(|(_, seal)| seal.iter().map(|&n| statement_id(n)).collect())
}

/// Opens the secrets, with what their seals say they replaced.
fn open_secrets(
	state: &mut State<Layers<StateFile>>,
	secrets: &[(Statement, Timestamp)],
	seals: &[BTreeSet<u16>],
) {
	for (secret, recorded) in secrets {
		let layers = state.storage_mut();
		let origin = Origin::new(*recorded, None);
		read(layers.open(secret, origin, sealed(seals, secret.id)));
	}
}

/// Applies operations, in transactions of `batch` operations, opening secrets with their
/// seals after `opened_after` of them.
fn apply_all(
	state: &mut State<Layers<StateFile>>,
	operations: &[(Operation, Origin)],
	secrets: &[(Statement, Timestamp)],
	seals: &[BTreeSet<u16>],
	batch: usize,
	opened_after: usize,
) {
	for (index, chunk) in operations.chunks(batch).enumerate() {
		if index * batch >= opened_after {
			open_secrets(state, secrets, seals);
		}
		state.storage_mut().ordinary_mut().begin().expect("begins");
		for (operation, origin) in chunk {
			state.apply_from(operation, *origin).expect("applies");
		}
		state
			.storage_mut()
			.ordinary_mut()
			.commit()
			.expect("commits");
	}
	open_secrets(state, secrets, seals);
}

proptest! {
	#![proptest_config(ProptestConfig::with_cases(48))]

	#[test]
	fn a_state_file_answers_as_the_state_in_memory_does(
		operations in prop::collection::vec(operation(), 0..32),
		secrets in secrets(),
		seals in prop::collection::vec(prop::collection::btree_set(0..13_u16, 0..3), 3),
		batch in 1..8_usize,
		opened_after in 0..32_usize,
		builds_on in any::<bool>(),
	) {
		let case = CASES.fetch_add(1, Ordering::Relaxed);
		let path = directory(&format!("answers-{case}")).join("state");
		let key = key("answers");
		let changes = changes_of(&operations);
		let file = open_with(&path, &key, Arc::clone(&changes)).expect("opens");
		let mut on_disk = State::in_storage(Layers::new(file));
		apply_all(&mut on_disk, &operations, &secrets, &seals, batch, opened_after);
		let mut in_memory = State::new();
		let secret_ids: BTreeSet<StatementId> = secrets.iter().map(|(secret, _)| secret.id).collect();
		for (operation, origin) in &operations {
			in_memory.apply_from(&as_if_ordinary(operation, &secret_ids), *origin).infallible();
		}
		for (secret, recorded) in &secrets {
			in_memory.apply(&Operation::assert(secret.clone()), *recorded).infallible();
			in_memory
				.storage_mut()
				.note_replaced(secret.id, sealed(&seals, secret.id))
				.infallible();
		}
		same_answers(&on_disk, &in_memory)?;
		same_entities(on_disk.storage(), in_memory.storage())?;
		// The file may name a field that only a statement had whose ID another has now, and names
		// those that it numbers beforehand.
		let numbered = [PACK, CONTENT];
		let given: BTreeSet<&FieldName> = operations
			.iter()
			.filter_map(|(operation, _)| match operation {
				Operation::Assert { statement, .. } => Some(&statement.field),
				_ => None,
			})
			.chain(&numbered)
			.collect();
		for name in read(on_disk.storage().ordinary().field_names()) {
			prop_assert!(given.contains(&name), "{}", name);
		}
		same_answers(&State::in_storage(Kept::of_current(on_disk.storage())), &in_memory)?;
		same_answers(&State::in_storage(Kept::of_all(on_disk.storage())), &in_memory)?;
		// Retractions are noted as they were written, of secret statements too.
		let mut written = State::new();
		for (operation, origin) in &operations {
			written.apply_from(operation, *origin).infallible();
		}
		for id in every_id() {
			prop_assert_eq!(
				read(on_disk.storage().removals(id)),
				written.storage().removals(id).infallible()
			);
		}
		// Each statement keeps when and by which change it was recorded and restated.
		let origins = |all: Vec<nibkeep_model::storage::Recorded<'_>>| -> Vec<(Statement, Origin)> {
			all.into_iter()
				.map(|recorded| {
					let origin = recorded.origin();
					(recorded.statement.into_owned(), origin)
				})
				.collect()
		};
		prop_assert_eq!(
			origins(read(on_disk.storage().all())),
			origins(in_memory.storage().all().infallible())
		);
		// And every other change that asserted it, which a purge of it takes too.
		for id in every_id() {
			prop_assert_eq!(
				read(on_disk.storage().asserted_again(id)),
				in_memory.storage().asserted_again(id).infallible()
			);
		}
		// So do they as they stood at each time, which the state file knows from when each
		// statement was recorded and first superseded.
		for millis in 0..8 {
			same_answers(
				&State::in_storage(AsOf::new(on_disk.storage(), millis)),
				&State::in_storage(AsOf::new(in_memory.storage(), millis)),
			)?;
			same_entities(
				&AsOf::new(on_disk.storage(), millis),
				&AsOf::new(in_memory.storage(), millis),
			)?;
		}

		// The secrets never reach the file.
		drop(on_disk);
		let mut ordinary = State::new();
		for (operation, origin) in &operations {
			ordinary.apply_from(operation, *origin).infallible();
		}
		let reopened = State::in_storage(open_with(&path, &key, changes).expect("opens again"));
		same_answers(&reopened, &ordinary)?;
		same_unseen_removals(&reopened, &ordinary, builds_on)?;
		same_entities(reopened.storage(), ordinary.storage())?;
		for id in every_id() {
			prop_assert_eq!(
				read(reopened.storage().asserted_again(id)),
				ordinary.storage().asserted_again(id).infallible()
			);
		}
	}
}

/// Applies one operation in a transaction of its own.
fn apply_one(state: &mut State<StateFile>, operation: &Operation, recorded: Timestamp) {
	state.storage_mut().begin().expect("begins");
	state
		.apply_from(operation, made_at(recorded))
		.expect("applies");
	state.storage_mut().commit().expect("commits");
}

#[test]
fn statements_come_back_whole() {
	let path = directory("whole").join("state");
	let key = key("whole");
	let valid_time = "1975-07~/1980".parse().expect("a date");
	let dated = statement(1, 1, "org.example.x", Value::Text("Grandma".into())).with_qualifiers(
		Qualifiers::new()
			.with(fields::VALID_TIME, Value::Date(valid_time))
			.with(fields::PREFERRED, Value::Boolean(true)),
	);
	let late = statement(2, 1, "org.example.y", Value::Integer(2));
	let latest = Timestamp::new(u64::MAX, u32::MAX);
	let mut state = State::in_storage(open(&path, &key).expect("opens"));
	apply_one(
		&mut state,
		&Operation::assert(dated.clone()),
		Timestamp::new(7, 3),
	);
	apply_one(&mut state, &Operation::assert(late.clone()), latest);
	drop(state);
	let state = State::in_storage(open(&path, &key).expect("opens again"));
	assert_eq!(
		state
			.statement(dated.id)
			.expect("reads")
			.map(std::borrow::Cow::into_owned),
		Some(dated.clone())
	);
	assert_eq!(
		state.recorded(dated.id).expect("reads"),
		Some(Timestamp::new(7, 3))
	);
	assert_eq!(state.recorded(late.id).expect("reads"), Some(latest));
}

#[test]
fn the_state_file_is_written_only_in_a_transaction() {
	let path = directory("outside").join("state");
	let mut state = State::in_storage(open(&path, &key("outside")).expect("opens"));
	let operation = Operation::assert(statement(1, 1, "org.example.x", Value::Integer(1)));
	assert!(matches!(
		state.apply_from(&operation, made(1)),
		Err(StoreError::Transaction)
	));
	assert_eq!(state.statement(statement_id(1)).expect("reads"), None);
	state.storage_mut().begin().expect("begins");
	assert!(matches!(
		state.storage_mut().begin(),
		Err(StoreError::Transaction)
	));
}

#[test]
fn an_error_in_a_transaction_ends_it() {
	let path = directory("ends").join("state");
	let key = key("ends");
	drop(open(&path, &key).expect("opens"));
	// A row whose statement does not decode, as in a damaged file.
	{
		let database = EncryptedDatabase::open(&path, &key, TestRng::new("ends")).expect("opens");
		database
			.connection()
			.execute(
				"INSERT INTO entities (n, id) VALUES (1, ?1)",
				[entity(1).as_bytes()],
			)
			.expect("numbers the entity");
		database
			.connection()
			.execute(
				"INSERT INTO statements (id, entity, field, change) VALUES (?1, 1, 3, 1)",
				[statement_id(1).as_bytes()],
			)
			.expect("inserts");
		database
			.connection()
			.execute_batch(
				"INSERT INTO fields (n, name) VALUES (3, 'org.example.x');
				INSERT INTO contents (n, content) VALUES (1, x'ff');",
			)
			.expect("inserts what it says");
	}
	let mut state = State::in_storage(open(&path, &key).expect("opens again"));
	state.storage_mut().begin().expect("begins");
	state
		.apply_from(
			&Operation::assert(statement(2, 1, "org.example.x", Value::Integer(2))),
			made(2),
		)
		.expect("applies");
	let again = Operation::assert(statement(1, 1, "org.example.x", Value::Integer(1)));
	assert!(matches!(
		state.apply_from(&again, made(3)),
		Err(StoreError::State(_))
	));
	// What the transaction wrote is left out, and the write lock is free; the file is not
	// read until a transaction begins anew, as the next change does.
	assert!(!state.storage().in_transaction());
	assert!(matches!(
		state.statement(statement_id(2)),
		Err(StoreError::State(_))
	));
	state.storage_mut().begin().expect("begins again");
	assert_eq!(state.statement(statement_id(2)).expect("reads"), None);
	state.storage_mut().rollback().expect("rolls back");
}

#[test]
fn a_transaction_rolled_back_leaves_nothing() {
	let path = directory("rolled-back").join("state");
	let key = key("rolled-back");
	let mut state = State::in_storage(open(&path, &key).expect("opens"));
	apply_one(
		&mut state,
		&Operation::assert(statement(1, 1, "org.example.x", Value::Integer(1))),
		at(1),
	);
	state.storage_mut().begin().expect("begins");
	state
		.apply_from(
			&Operation::replace(
				statement(2, 1, "org.example.x", Value::Integer(2)),
				[statement_id(1)],
			),
			made(2),
		)
		.expect("applies");
	state.storage_mut().rollback().expect("rolls back");
	assert!(state.is_current(statement_id(1)).expect("reads"));
	assert_eq!(state.statement(statement_id(2)).expect("reads"), None);
}

#[test]
fn a_state_file_of_an_earlier_format_is_made_anew_and_of_a_later_one_left_as_it_is() {
	let path = directory("other-format").join("state");
	let key = key("other-format");
	let version = |set: Option<i64>| -> i64 {
		let database =
			EncryptedDatabase::open(&path, &key, TestRng::new("other-format")).expect("opens");
		if let Some(set) = set {
			database
				.connection()
				.pragma_update(None, "user_version", set)
				.expect("sets the version");
		}
		database
			.connection()
			.pragma_query_value(None, "user_version", |row| row.get(0))
			.expect("reads the version")
	};
	let remake = || StateFile::open_or_make(&path, &key, &changes(), || TestRng::new("remade"));
	drop(open(&path, &key).expect("opens"));
	let current = version(None);
	// An earlier format, while there is one, is of no use: it is made anew.
	if current > 1 {
		version(Some(current - 1));
		assert!(matches!(open(&path, &key), Err(StoreError::State(_))));
		drop(remake().expect("made anew"));
		assert_eq!(version(None), current);
	}
	// A later one only a newer program reads, which another program on the replica may
	// be: it is never made anew.
	version(Some(current + 1));
	assert!(matches!(open(&path, &key), Err(StoreError::Newer)));
	assert!(matches!(remake(), Err(StoreError::Newer)));
	assert_eq!(version(None), current + 1, "left as it is");
}

#[test]
fn a_state_file_whose_header_is_of_a_later_version_is_left_as_it_is() {
	let path = directory("later-header").join("state");
	let key = key("later-header");
	drop(open(&path, &key).expect("opens"));
	let mut bytes = std::fs::read(&path).expect("reads");
	assert_eq!(&bytes[..16], b"nibkeep state\0\0\x01");
	bytes[15] = 2;
	std::fs::write(&path, &bytes).expect("writes");
	assert!(matches!(open(&path, &key), Err(StoreError::Newer)));
	assert!(matches!(
		StateFile::open_or_make(&path, &key, &changes(), || TestRng::new("remade")),
		Err(StoreError::Newer)
	));
	assert_eq!(std::fs::read(&path).expect("reads"), bytes, "left as it is");
}

#[test]
fn a_statement_whose_entity_has_no_number_is_damage() {
	let path = directory("unnumbered").join("state");
	let key = key("unnumbered");
	let mut state = open(&path, &key).expect("opens");
	state.begin().expect("begins");
	state
		.put(
			&statement(1, 1, "org.example.x", Value::Integer(1)),
			made(1),
		)
		.expect("puts");
	state.commit().expect("commits");
	drop(state);
	// As in a damaged file, the entity's number is gone.
	EncryptedDatabase::open(&path, &key, TestRng::new("unnumbered"))
		.expect("opens")
		.connection()
		.execute("DELETE FROM entities", [])
		.expect("deletes");
	let state = open(&path, &key).expect("opens again");
	assert!(state.contains(statement_id(1)).expect("finds"));
	assert!(matches!(
		state.get(statement_id(1)),
		Err(StoreError::State(_))
	));
}

#[test]
fn a_state_file_that_its_key_does_not_open_is_refused() {
	let path = directory("wrong-key").join("state");
	drop(open(&path, &key("right")).expect("opens"));
	assert!(matches!(
		open(&path, &key("wrong")),
		Err(StoreError::State(_))
	));
}

/// A state file that the system does not let the program open is no damage, which would
/// make it anew: the error is the system's.
#[cfg(unix)]
#[test]
fn a_state_file_that_the_system_does_not_open_is_an_error_of_the_system() {
	use std::os::unix::fs::PermissionsExt;

	let path = directory("not opened").join("state");
	drop(open(&path, &key("right")).expect("opens"));
	std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).expect("sets");
	let opened = open(&path, &key("right"));
	std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("sets");
	match opened {
		Err(StoreError::Io(error)) => {
			assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
		}
		other => panic!("{:?}", other.map(|_| ())),
	}
	open(&path, &key("right")).expect("opens");
}

#[test]
fn the_earliest_time_a_statement_was_superseded_counts() {
	let path = directory("earliest").join("state");
	let mut file = open(&path, &key("earliest")).expect("opens");
	file.begin().expect("begins");
	let id = statement_id(1);
	for time in [TIMES[7], at(5), at(1 << 63), Timestamp::new(7, 3)] {
		file.supersede(Scope::Any, [id], made_at(time))
			.expect("supersedes");
	}
	file.commit().expect("commits");
	assert_eq!(file.superseded_at(id).expect("reads"), Some(at(5)));
}

/// An operation names the entity it changes, and supersedes only statements of it, whether
/// it comes before or after the statement, and after the file is opened again.
#[test]
fn a_statement_is_superseded_only_by_operations_about_its_entity() {
	let path = directory("of-its-entity").join("state");
	let key = key("of its entity");
	let mut file = open(&path, &key).expect("opens");
	let ada = statement(1, 1, "org.nibkeep.name", Value::Text("Ada".into()));
	file.begin().expect("begins");
	file.supersede(Scope::Entity(entity(2)), [ada.id], made(2))
		.expect("supersedes");
	file.put(&ada, made(1)).expect("puts");
	file.commit().expect("commits");
	assert_eq!(file.superseded_at(ada.id).expect("reads"), None);
	assert_eq!(
		file.superseded_at_of(ada.id, entity(2), false)
			.expect("reads"),
		Some(at(2)),
		"as a statement of the other entity, it would be"
	);
	drop(file);
	let mut file = open(&path, &key).expect("opens again");
	assert_eq!(file.superseded_at(ada.id).expect("reads"), None);
	file.begin().expect("begins");
	file.supersede(Scope::Entity(entity(1)), [ada.id], made(3))
		.expect("supersedes");
	file.commit().expect("commits");
	assert_eq!(file.superseded_at(ada.id).expect("reads"), Some(at(3)));
}

/// Also where it came before what it replaced, whose ID a statement of another entity may
/// have, and comes again after it.
#[test]
fn what_a_statement_replaced_is_told_once() {
	let field = "org.nibkeep.name";
	for (case, of) in [&[0][..], &[3], &[3, 0], &[0, 3]].iter().enumerate() {
		let path = directory(&format!("replaced-once-{case}")).join("state");
		let file = open(&path, &key("replaced once")).expect("opens");
		let (mut state, mut in_memory) = (State::in_storage(file), State::new());
		let later = statement(4, 3, field, Value::Integer(4));
		let later = Operation::replace(later, [given_id(3)]);
		let before = |of: &u16| Operation::assert(statement(3, *of, field, Value::Integer(0)));
		let operations = std::iter::once(later.clone())
			.chain(of.iter().flat_map(|of| [before(of), later.clone()]));
		for operation in operations {
			apply_one(&mut state, &operation, at(3));
			in_memory.apply(&operation, at(3)).infallible();
			let replaced = read(state.storage().replaced(given_id(4)));
			assert_eq!(replaced.len(), 1, "of {of:?}");
			let expected = in_memory.storage().replaced(given_id(4));
			assert_eq!(replaced, expected.infallible(), "of {of:?}");
		}
	}
}

/// A retraction of secret statements supersedes none of the file's statements, which are
/// all ordinary, before or after they arrive: only a secret statement opened beside the
/// file, also after it is opened again.
#[test]
fn a_retraction_of_secret_statements_supersedes_only_secret_ones() {
	let path = directory("secret-scope").join("state");
	let key = key("secret scope");
	let mut file = open(&path, &key).expect("opens");
	let ada = statement(1, 1, "org.nibkeep.name", Value::Text("Ada".into()));
	let grace = statement(2, 1, "org.nibkeep.name", Value::Text("Grace".into()));
	file.begin().expect("begins");
	file.put(&ada, made(1)).expect("puts");
	file.supersede(Scope::Secret, [ada.id, grace.id], made(4))
		.expect("supersedes");
	file.supersede(Scope::Secret, [ada.id], made(2))
		.expect("supersedes");
	file.put(&grace, made(1)).expect("puts");
	file.commit().expect("commits");
	drop(file);
	let file = open(&path, &key).expect("opens again");
	assert_eq!(file.superseded_at(ada.id).expect("reads"), None);
	assert_eq!(file.superseded_at(grace.id).expect("reads"), None);
	assert_eq!(
		file.superseded_at_of(ada.id, entity(1), true)
			.expect("reads"),
		Some(at(2)),
		"a secret statement with its ID would be, from the earliest"
	);
	assert_eq!(
		file.superseded_at_of(ada.id, entity(1), false)
			.expect("reads"),
		None
	);
	// One the file does not hold, as a secret statement that this replica cannot open, any
	// operation supersedes.
	let unopened = statement_id(3);
	let mut file = file;
	file.begin().expect("begins");
	file.supersede(Scope::Secret, [unopened], made(5))
		.expect("supersedes");
	file.commit().expect("commits");
	assert_eq!(file.superseded_at(unopened).expect("reads"), Some(at(5)));
	assert!(file.is_superseded(unopened).expect("reads"));
}
