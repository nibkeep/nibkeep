//! The storage of a state: opened secret statements kept in a layer of their own answer as
//! if they were kept with the ordinary ones, and leave them as they were when forgotten.

use crate::common;

use std::collections::BTreeSet;
use std::convert::Infallible;

use crate::common::{at, entity, field, statement, statement_id, text, values};
use nibkeep_base::{Hash, StatementId};
use nibkeep_model::storage::{
	About, AsOf, Infallibly, Kept, Layers, Memory, Origin, Overlay, Statements,
};
use nibkeep_model::{Operation, State, Statement, Value};
use nibkeep_time::Timestamp;
use proptest::prelude::*;

const NAME: &str = "org.nibkeep.name";

const FIELDS: [&str; 6] = [
	NAME,
	"org.example.x",
	"org.example.photo",
	"org.nibkeep.merged-into",
	"org.nibkeep.deleted",
	"org.nibkeep.type",
];

const TYPES: [&str; 3] = ["org.example.a", "org.example.b", "org.example.c"];

/// One of a few contents.
fn content(n: u16) -> Hash {
	Hash::of(&n.to_be_bytes())
}

/// A value that suits a field, for merges and deletion to happen.
fn value_for(field_name: &str, n: u16) -> Value {
	match field_name {
		"org.nibkeep.merged-into" => Value::Reference(entity(n)),
		"org.nibkeep.deleted" => Value::Boolean(n > 0),
		// Two of the three name one content, with its length and without.
		"org.example.photo" => Value::Blob {
			hash: content(n / 2),
			length: (n > 0).then_some(10),
		},
		"org.nibkeep.type" => Value::Text(TYPES[usize::from(n) % 3].to_owned()),
		_ => Value::Integer(i64::from(n)),
	}
}

/// A random ordinary operation: it asserts statements 0 to 7, and supersedes any of 0 to
/// 11, the secret ones too, some with a retraction of secret statements.
fn ordinary() -> impl Strategy<Value = (Operation, Timestamp)> {
	(
		any::<bool>(),
		0..8_u16,
		0..3_u16,
		prop::sample::select(FIELDS.to_vec()),
		0..3_u16,
		prop::collection::btree_set(0..12_u16, 0..3),
		0..6_u64,
	)
		.prop_map(
			|(assert, id, entity_n, field_name, value, superseded, millis)| {
				let superseded = superseded.into_iter().map(statement_id);
				let operation = if assert {
					Operation::replace(
						statement(id, entity_n, field_name, value_for(field_name, value)),
						superseded,
					)
				} else if value == 0 {
					// The earlier form, which supersedes statements of any entity.
					Operation::Retract {
						entity: None,
						statements: superseded.collect(),
					}
				} else if entity_n == 0 {
					Operation::retract_secret(superseded)
				} else {
					Operation::retract(entity(entity_n), superseded)
				};
				(operation, at(millis))
			},
		)
}

/// Random secret statements, 6 to 11: ordinary operations may assert 6 and 7 too, which
/// only a faulty device does.
fn secrets() -> impl Strategy<Value = Vec<(Statement, Timestamp)>> {
	prop::collection::btree_map(
		6..12_u16,
		(
			0..3_u16,
			prop::sample::select(FIELDS.to_vec()),
			0..3_u16,
			0..6_u64,
		),
		0..4,
	)
	.prop_map(|secrets| {
		secrets
			.into_iter()
			.map(|(id, (entity_n, field_name, value, millis))| {
				(
					statement(id, entity_n, field_name, value_for(field_name, value)),
					at(millis),
				)
			})
			.collect()
	})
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

/// Checks that two states find the same by type and by content.
fn same_finds<A, B>(one: &State<A>, other: &State<B>) -> Result<(), TestCaseError>
where
	A: Statements<Error = Infallible>,
	B: Statements<Error = Infallible>,
{
	for name in TYPES {
		let name = name.parse().expect("a type name");
		prop_assert_eq!(
			one.storage().typed(&name).infallible(),
			other.storage().typed(&name).infallible()
		);
		for field in FIELDS {
			let field = field.parse().expect("a field name");
			prop_assert_eq!(
				one.storage().said_of_typed(&name, &field).infallible(),
				other.storage().said_of_typed(&name, &field).infallible()
			);
		}
	}
	for n in 0..2 {
		prop_assert_eq!(
			one.storage().holding(&content(n)).infallible(),
			other.storage().holding(&content(n)).infallible()
		);
	}
	Ok(())
}

/// Checks that two states answer every query alike.
fn same_answers<A, B>(one: &State<A>, other: &State<B>) -> Result<(), TestCaseError>
where
	A: Statements<Error = Infallible>,
	B: Statements<Error = Infallible>,
{
	prop_assert_eq!(
		one.statements().infallible(),
		other.statements().infallible()
	);
	prop_assert_eq!(one.entities().infallible(), other.entities().infallible());
	prop_assert_eq!(
		one.storage().field_names().infallible(),
		other.storage().field_names().infallible()
	);
	for field in one.storage().field_names().infallible() {
		prop_assert_eq!(
			one.storage().current_in_field(&field).infallible(),
			other.storage().current_in_field(&field).infallible()
		);
		prop_assert_eq!(
			one.storage().in_field(&field).infallible(),
			other.storage().in_field(&field).infallible()
		);
	}
	same_finds(one, other)?;
	prop_assert_eq!(
		one.storage().described().infallible(),
		other.storage().described().infallible()
	);
	for n in 0..3 {
		let entity = entity(n);
		prop_assert_eq!(
			one.canonical(entity).infallible(),
			other.canonical(entity).infallible()
		);
		prop_assert_eq!(
			one.merged(entity).infallible(),
			other.merged(entity).infallible()
		);
		prop_assert_eq!(
			one.is_deleted(entity).infallible(),
			other.is_deleted(entity).infallible()
		);
		prop_assert_eq!(
			one.fields(entity).infallible(),
			other.fields(entity).infallible()
		);
		prop_assert_eq!(
			one.referrers(entity).infallible(),
			other.referrers(entity).infallible()
		);
		prop_assert_eq!(
			one.storage().current_of_entity(entity).infallible(),
			other.storage().current_of_entity(entity).infallible()
		);
		for name in FIELDS {
			let field = field(name);
			let referring = other.storage().referring_in(entity, &field).infallible();
			let referred = one.storage().is_referred_to_in(entity, &field).infallible();
			prop_assert_eq!(referred, !referring.is_empty());
			prop_assert_eq!(
				one.storage().referring_in(entity, &field).infallible(),
				referring
			);
			prop_assert_eq!(
				one.referrers_in(entity, &field).infallible(),
				other.referrers_in(entity, &field).infallible()
			);
			prop_assert_eq!(
				one.current(entity, &field).infallible(),
				other.current(entity, &field).infallible()
			);
			prop_assert_eq!(
				one.last_written(entity, &field).infallible(),
				other.last_written(entity, &field).infallible()
			);
		}
	}
	for n in 0..12 {
		let id = statement_id(n);
		prop_assert_eq!(
			one.statement(id).infallible(),
			other.statement(id).infallible()
		);
		prop_assert_eq!(
			one.recorded(id).infallible(),
			other.recorded(id).infallible()
		);
		prop_assert_eq!(
			one.is_current(id).infallible(),
			other.is_current(id).infallible()
		);
	}
	Ok(())
}

/// Checks that two states note alike what each statement replaced, and so count alike the
/// current statements of each field and tell alike whether one of them replaced others.
fn same_history<A, B>(one: &State<A>, other: &State<B>) -> Result<(), TestCaseError>
where
	A: Statements<Error = Infallible>,
	B: Statements<Error = Infallible>,
{
	for n in 0..12 {
		let id = statement_id(n);
		prop_assert_eq!(
			one.storage().replaced(id).infallible(),
			other.storage().replaced(id).infallible()
		);
		// The same notes, from the other end.
		let replaced_by = one.storage().replaced_by(id).infallible();
		prop_assert_eq!(&replaced_by, &other.storage().replaced_by(id).infallible());
		for later in (0..12).map(statement_id) {
			if one.storage().contains(later).infallible() {
				let replaced = one.storage().replaced(later).infallible();
				prop_assert_eq!(replaced_by.contains(&later), replaced.contains(&id));
			}
		}
	}
	for n in 0..3 {
		let entity = entity(n);
		for name in FIELDS {
			let field = field(name);
			prop_assert_eq!(
				one.storage().count_current(entity, &field).infallible(),
				other.storage().count_current(entity, &field).infallible()
			);
			prop_assert_eq!(
				one.storage().has_history(entity, &field).infallible(),
				other.storage().has_history(entity, &field).infallible()
			);
			let removed: Vec<StatementId> = one
				.storage()
				.of_field(entity, &field)
				.infallible()
				.into_iter()
				.filter(|&id| {
					let secret = one.storage().is_secret(id).infallible();
					let mut removals = one.storage().removals(id).infallible().into_iter();
					removals.any(|removal| removal.scope.covers(Some(entity), secret))
				})
				.collect();
			prop_assert_eq!(
				&one.storage().removed_of_field(entity, &field).infallible(),
				&removed
			);
		}
	}
	Ok(())
}

/// Checks that two states note alike the retractions that named each statement.
fn same_removals<A, B>(one: &State<A>, other: &State<B>) -> Result<(), TestCaseError>
where
	A: Statements<Error = Infallible>,
	B: Statements<Error = Infallible>,
{
	for n in 0..12 {
		let id = statement_id(n);
		prop_assert_eq!(
			one.storage().removals(id).infallible(),
			other.storage().removals(id).infallible()
		);
	}
	Ok(())
}

/// Checks that a storage, read an entity at a time, tells of each statement what it tells of
/// it by itself, and that one that keeps what it read answers every query alike.
fn reads_entities_whole<S>(state: &State<S>) -> Result<(), TestCaseError>
where
	S: Statements<Error = Infallible>,
{
	let storage = state.storage();
	for entity in (0..3).map(entity) {
		let mut ids: Vec<StatementId> = Vec::new();
		for (_, of_field) in storage.of_entity(entity).infallible() {
			ids.extend(of_field);
		}
		ids.sort();
		let whole = storage.whole(entity).infallible();
		let held: Vec<StatementId> = whole.iter().map(|held| held.id).collect();
		prop_assert_eq!(&held, &ids);
		for held in whole {
			let id = held.id;
			prop_assert_eq!(held.superseded, storage.superseded_at(id).infallible());
			prop_assert_eq!(held.asserted_again, storage.asserted_again(id).infallible());
			prop_assert_eq!(held.is_secret, storage.is_secret(id).infallible());
			let recorded = storage.get(id).infallible().expect("a statement");
			prop_assert_eq!(held.about, About::from(&recorded));
			if let Some(statement) = held.statement {
				prop_assert_eq!(statement, recorded.statement);
			}
		}
	}
	for kept in [Kept::of_current(storage), Kept::of_all(storage)] {
		let kept = State::in_storage(kept);
		// The second time from what it read the first.
		for _ in 0..2 {
			same_answers(&kept, state)?;
			same_history(&kept, state)?;
			same_removals(&kept, state)?;
			finds_removed_edited(&kept)?;
		}
	}
	Ok(())
}

/// Checks that a storage says that a removal may have taken away a statement of a field that
/// another replaced wherever one did.
fn finds_removed_edited<S>(state: &State<S>) -> Result<(), TestCaseError>
where
	S: Statements<Error = Infallible>,
{
	let storage = state.storage();
	for id in (0..12).flat_map(|n| storage.replaced(statement_id(n)).infallible()) {
		let Some(recorded) = storage.get(id).infallible() else {
			continue;
		};
		let (entity, field) = (recorded.statement.entity, &recorded.statement.field);
		let secret = storage.is_secret(id).infallible();
		let removals = storage.removals(id).infallible();
		if removals
			.iter()
			.any(|removal| removal.scope.covers(Some(entity), secret))
		{
			prop_assert!(storage.may_have_removed_edited(entity, field).infallible());
		}
	}
	Ok(())
}

proptest! {
	#[test]
	fn opened_secrets_answer_as_if_kept_with_the_ordinary_statements(
		operations in prop::collection::vec(ordinary(), 0..24),
		secrets in secrets(),
		seals in prop::collection::vec(prop::collection::btree_set(0..12_u16, 0..3), 6),
		opened_first in any::<bool>(),
	) {
		// What the seal of each secret, 6 to 11, says it replaced.
		let sealed = |id: StatementId| -> Vec<StatementId> {
			(6..12_u16)
				.zip(&seals)
				.find(|(n, _)| statement_id(*n) == id)
				.map_or_default(|(_, seal)| seal.iter().map(|&n| statement_id(n)).collect())
		};
		// A secret with the ID of an ordinary statement does not count, whatever arrived
		// first.
		let asserted: BTreeSet<StatementId> = operations
			.iter()
			.filter_map(|(operation, _)| match operation {
				Operation::Assert { statement, .. } => Some(statement.id),
				_ => None,
			})
			.collect();
		let counting: Vec<&(Statement, Timestamp)> = secrets
			.iter()
			.filter(|(secret, _)| !asserted.contains(&secret.id))
			.collect();
		let counting_ids: BTreeSet<StatementId> =
			counting.iter().map(|(secret, _)| secret.id).collect();
		let mut layered = State::in_storage(Layers::new(Memory::default()));
		let mut together = State::new();
		let mut alone = State::new();
		let open = |layered: &mut State<Layers<Memory>>| {
			for (secret, recorded) in &secrets {
				layered
					.storage_mut()
					.open(secret, Origin::new(*recorded, None));
				layered.storage_mut().open_replaced(secret.id, sealed(secret.id));
			}
		};
		if opened_first {
			open(&mut layered);
		}
		for (operation, recorded) in &operations {
			layered.apply(operation, *recorded).infallible();
			together
				.apply(&as_if_ordinary(operation, &counting_ids), *recorded)
				.infallible();
			alone
				.apply(&as_if_ordinary(operation, &BTreeSet::new()), *recorded)
				.infallible();
		}
		if !opened_first {
			open(&mut layered);
		}
		// What a secret that does not count replaced does not count either.
		for (secret, recorded) in &counting {
			together.apply(&Operation::assert(secret.clone()), *recorded).infallible();
			together
				.storage_mut()
				.note_replaced(secret.id, sealed(secret.id))
				.infallible();
		}
		same_answers(&layered, &together)?;
		same_history(&layered, &together)?;
		// Retractions are noted as they were written, of secret statements too.
		let mut written = State::new();
		for (operation, recorded) in &operations {
			written.apply(operation, *recorded).infallible();
		}
		same_removals(&layered, &written)?;
		finds_removed_edited(&layered)?;
		reads_entities_whole(&layered)?;

		// Forgetting one, and then the rest, leaves what the ordinary statements alone say.
		if let Some((first, _)) = secrets.first() {
			layered.storage_mut().forget(first.id);
			let mut remaining = counting_ids.clone();
			remaining.remove(&first.id);
			let mut fewer = State::new();
			for (operation, recorded) in &operations {
				fewer
					.apply(&as_if_ordinary(operation, &remaining), *recorded)
					.infallible();
			}
			for (secret, recorded) in &counting {
				if secret.id != first.id {
					fewer.apply(&Operation::assert(secret.clone()), *recorded).infallible();
				}
			}
			same_answers(&layered, &fewer)?;
		}
		layered.storage_mut().forget_all();
		same_answers(&layered, &alone)?;
	}
}

#[test]
fn an_opened_secret_with_the_id_of_an_ordinary_statement_does_not_count() {
	let mut state = State::in_storage(Layers::new(Memory::default()));
	state
		.apply(
			&Operation::assert(statement(1, 1, NAME, text("Ada"))),
			at(1),
		)
		.infallible();
	// A faulty device sealed a statement with the same ID, about another entity.
	state.storage_mut().open(
		&statement(1, 2, NAME, text("hunter2")),
		Origin::new(at(2), None),
	);
	state.storage_mut().open(
		&statement(2, 2, NAME, text("Grace")),
		Origin::new(at(2), None),
	);
	assert_eq!(
		values(state.current(entity(1), &field(NAME)).infallible()),
		[text("Ada")]
	);
	assert_eq!(
		values(state.current(entity(2), &field(NAME)).infallible()),
		[text("Grace")]
	);
	assert_eq!(state.recorded(statement_id(1)).infallible(), Some(at(1)));
	assert_eq!(
		state
			.entities()
			.infallible()
			.into_iter()
			.collect::<Vec<_>>(),
		[entity(1), entity(2)]
	);
	assert_eq!(state.statements().infallible().len(), 2);
}

/// What the seal of an opened secret says it replaced counts only for a secret that counts:
/// not for an ordinary statement with its ID, which a faulty device sealed it under.
#[test]
fn what_an_opened_secret_replaced_counts_only_for_a_secret_that_counts() {
	let mut state = State::in_storage(Layers::new(Memory::default()));
	state
		.apply(
			&Operation::assert(statement(1, 1, NAME, text("Ada"))),
			at(1),
		)
		.infallible();
	let storage = state.storage_mut();
	storage.open(
		&statement(1, 2, NAME, text("hunter2")),
		Origin::new(at(2), None),
	);
	storage.open_replaced(statement_id(1), [statement_id(8)]);
	storage.open(
		&statement(2, 2, NAME, text("Grace")),
		Origin::new(at(2), None),
	);
	storage.open_replaced(statement_id(2), [statement_id(9)]);
	let (storage, name) = (state.storage(), field(NAME));
	nibkeep_testkit::assert_empty!(storage.replaced(statement_id(1)).infallible());
	assert!(!storage.has_history(entity(1), &name).infallible());
	assert_eq!(storage.count_current(entity(1), &name).infallible(), 1);
	assert_eq!(
		storage.replaced(statement_id(2)).infallible(),
		[statement_id(9)]
	);
	assert!(storage.has_history(entity(2), &name).infallible());
	assert_eq!(storage.count_current(entity(2), &name).infallible(), 1);
}

/// A retraction of secret statements takes away the secret statements with its IDs, whether
/// they are opened before it or after, and never an ordinary statement with one of them,
/// which a member who sealed a statement under the ID of another's would otherwise take away
/// unseen. An overlay of the state shows it alike.
#[test]
fn a_retraction_of_secret_statements_takes_away_no_ordinary_statement() {
	let mut state = State::in_storage(Layers::new(Memory::default()));
	state
		.apply(
			&Operation::assert(statement(1, 1, NAME, text("Ada"))),
			at(1),
		)
		.infallible();
	state.storage_mut().open(
		&statement(2, 2, NAME, text("hunter2")),
		Origin::new(at(1), None),
	);
	// A faulty device sealed a statement under the ID of Ada's name.
	state.storage_mut().open(
		&statement(1, 2, NAME, text("staple")),
		Origin::new(at(1), None),
	);
	let retraction = Operation::retract_secret([statement_id(1), statement_id(2), statement_id(3)]);
	state.apply(&retraction, at(2)).infallible();
	state.storage_mut().open(
		&statement(3, 2, NAME, text("correct horse")),
		Origin::new(at(1), None),
	);
	assert_eq!(
		values(state.current(entity(1), &field(NAME)).infallible()),
		[text("Ada")]
	);
	assert_eq!(
		values(state.current(entity(2), &field(NAME)).infallible()),
		Vec::<Value>::new()
	);
	assert_eq!(
		state.storage().superseded_at(statement_id(3)).infallible(),
		Some(at(2))
	);

	// As it stood before a secret statement was recorded, it shows none, secret or not.
	assert!(state.storage().is_secret(statement_id(2)).infallible());
	assert!(
		!AsOf::new(state.storage(), 0)
			.is_secret(statement_id(2))
			.infallible()
	);
	assert!(!state.storage().is_secret(statement_id(1)).infallible());

	// An overlay takes away a secret statement of its base, and no ordinary one.
	state.storage_mut().open(
		&statement(4, 2, NAME, text("tr0ub4dor")),
		Origin::new(at(1), None),
	);
	let mut overlay = State::in_storage(Overlay::new(state.storage()));
	assert_eq!(
		values(overlay.current(entity(2), &field(NAME)).infallible()),
		[text("tr0ub4dor")]
	);
	overlay
		.apply(
			&Operation::retract_secret([statement_id(1), statement_id(4)]),
			at(3),
		)
		.infallible();
	assert_eq!(
		values(overlay.current(entity(2), &field(NAME)).infallible()),
		Vec::<Value>::new()
	);
	assert_eq!(
		values(overlay.current(entity(1), &field(NAME)).infallible()),
		[text("Ada")]
	);
}

proptest! {
	#[test]
	fn an_overlay_answers_as_if_written_to_its_base(
		before in prop::collection::vec(ordinary(), 0..16),
		after in prop::collection::vec(ordinary(), 0..16),
	) {
		let mut base = State::new();
		let mut together = State::new();
		for (operation, recorded) in &before {
			base.apply(operation, *recorded).infallible();
			together.apply(operation, *recorded).infallible();
		}
		let untouched = base.clone();
		let mut overlay = State::in_storage(Overlay::new(base.storage()));
		for (operation, recorded) in &after {
			overlay.apply(operation, *recorded).infallible();
			together.apply(operation, *recorded).infallible();
		}
		same_answers(&overlay, &together)?;
		same_history(&overlay, &together)?;
		same_removals(&overlay, &together)?;
		finds_removed_edited(&overlay)?;
		reads_entities_whole(&overlay)?;
		drop(overlay);
		prop_assert_eq!(base, untouched, "the base is left as it was");
	}
}

/// A random operation whose statements are each one statement, whatever time asserts it:
/// its entity, field and value follow from its ID.
fn of_its_id() -> impl Strategy<Value = (Operation, Timestamp)> {
	(
		any::<bool>(),
		0..8_u16,
		prop::collection::btree_set(0..8_u16, 0..3),
		0..6_u64,
	)
		.prop_map(|(assert, id, superseded, millis)| {
			let superseded = superseded.into_iter().map(statement_id);
			let field_name = FIELDS[usize::from(id) % FIELDS.len()];
			let operation = if assert {
				Operation::replace(
					statement(id, id % 3, field_name, value_for(field_name, id % 3)),
					superseded,
				)
			} else {
				Operation::retract(entity(id % 3), superseded)
			};
			(operation, at(millis))
		})
}

proptest! {
	#[test]
	fn the_state_as_of_a_time_is_what_the_operations_until_then_build(
		operations in prop::collection::vec(of_its_id(), 0..24),
	) {
		let mut now = State::new();
		for (operation, recorded) in &operations {
			now.apply(operation, *recorded).infallible();
		}
		for millis in 0..7 {
			let mut then = State::new();
			for (operation, recorded) in &operations {
				if recorded.millis() <= millis {
					then.apply(operation, *recorded).infallible();
				}
			}
			let as_of = State::in_storage(AsOf::new(now.storage(), millis));
			same_answers(&as_of, &then)?;
			reads_entities_whole(&as_of)?;
		}
	}
}

#[test]
fn an_entity_whose_statements_were_all_replaced_is_still_described() {
	let mut state = State::new();
	state
		.apply(
			&common::set(1, 1, "org.example.note", text("Milk"), &[]),
			at(1),
		)
		.infallible();
	state
		.apply(&Operation::retract(entity(1), [statement_id(1)]), at(2))
		.infallible();
	nibkeep_testkit::assert_empty!(state.storage().entities().infallible());
	assert_eq!(state.storage().described().infallible(), [entity(1)]);
	let then = State::in_storage(AsOf::new(state.storage(), 0));
	nibkeep_testkit::assert_empty!(then.storage().described().infallible());
}

#[test]
fn a_field_counts_its_current_statements_and_tells_whether_one_replaced_others() {
	let note = field("org.example.note");
	let mut state = State::new();
	let answers = |state: &State<Memory>| {
		(
			state.storage().count_current(entity(1), &note).infallible(),
			state.storage().has_history(entity(1), &note).infallible(),
		)
	};
	assert_eq!(answers(&state), (0, false));
	state
		.apply(
			&common::set(1, 1, "org.example.note", text("Milk"), &[]),
			at(1),
		)
		.infallible();
	assert_eq!(answers(&state), (1, false));
	// An edit replaces the statement it corrects, which is no longer current.
	state
		.apply(
			&common::set(2, 1, "org.example.note", text("Oat milk"), &[1]),
			at(2),
		)
		.infallible();
	assert_eq!(answers(&state), (1, true));
	// A value added beside it replaced nothing.
	state
		.apply(
			&common::set(3, 1, "org.example.note", text("Eggs"), &[]),
			at(3),
		)
		.infallible();
	assert_eq!(answers(&state), (2, true));
	// Once the edit is removed, no current statement replaced another.
	state
		.apply(&Operation::retract(entity(1), [statement_id(2)]), at(4))
		.infallible();
	assert_eq!(answers(&state), (1, false));
	// Another entity's field is apart.
	assert_eq!(
		state.storage().count_current(entity(2), &note).infallible(),
		0
	);
	assert!(!state.storage().has_history(entity(2), &note).infallible());
}
