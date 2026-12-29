//! Edits of one value merge: current statements that share history are one value, whose
//! edits merge by its kind, and a value edited apart from its removal is in conflict with it.

use std::convert::Infallible;

use crate::common::{at, entity, field, set, statement, statement_id, text};
use nibkeep_base::{Hash, StatementId};
use nibkeep_model::storage::Infallibly;
use nibkeep_model::{
	FieldDef, FieldValue, Operation, Qualifiers, Resolution, State, Value, ValueKind, fields,
};
use nibkeep_time::Day;

const NOTE: &str = "org.example.note";
const CODE: &str = "org.example.code";
const COUNT: &str = "org.example.count";
const ITEM: &str = "org.example.item";

/// The definition of text in a field with one value.
fn one_text() -> FieldDef {
	FieldDef::new(ValueKind::Text)
}

/// The values of entity 1's field, as `definition` makes them.
fn values<'a>(state: &'a State, name: &str, definition: &FieldDef) -> Vec<FieldValue<'a>> {
	state
		.values(entity(1), &field(name), Some(definition))
		.infallible()
}

/// A state with the operations applied in order.
fn applied(operations: &[Operation]) -> State {
	let mut state = State::new();
	for (n, operation) in operations.iter().enumerate() {
		state.apply(operation, at(n as u64)).infallible();
	}
	state
}

fn ids(numbers: &[u16]) -> Vec<StatementId> {
	numbers.iter().map(|&n| statement_id(n)).collect()
}

/// The recipe of the merging plan: v1, then A1 and B1 made apart from it.
fn recipe(a1: &str, b1: &str) -> State {
	applied(&[
		set(
			1,
			1,
			NOTE,
			text("Mix flor, milk and two eggs. Fry on a hot pan."),
			&[],
		),
		set(2, 1, NOTE, text(a1), &[1]),
		set(3, 1, NOTE, text(b1), &[1]),
	])
}

#[test]
fn two_edits_of_a_text_merge_by_words_into_one_value() {
	let state = recipe(
		"Mix flour, milk and two eggs. Fry on a hot pan.",
		"Mix flor, milk and two eggs. Fry on a hot pan. Serve with jam.",
	);
	let merged = values(&state, NOTE, &one_text());
	assert_eq!(merged.len(), 1);
	let value = &merged[0];
	assert_eq!(value.heads, ids(&[2, 3]));
	assert_eq!(value.statement.id, statement_id(2));
	assert_eq!(
		value.statement.value,
		text("Mix flour, milk and two eggs. Fry on a hot pan. Serve with jam.")
	);
	assert_eq!(value.clash, None);
	// It shows as one value, which competes with nothing.
	let shown = state
		.resolve_on(
			entity(1),
			&field(NOTE),
			Some(&one_text()),
			Day::from_ymd(2026, 11, 28).expect("a day"),
		)
		.infallible();
	assert_eq!(
		shown,
		Resolution::Values(vec![std::borrow::Cow::Owned(
			value.statement.clone().into_owned()
		)])
	);
}

#[test]
fn edits_of_the_same_words_clash_and_the_rest_still_merges() {
	let state = recipe(
		"Mix flour, milk and three eggs. Fry on a hot pan.",
		"Mix flor, milk and 2 eggs. Fry on a hot pan. Serve with jam.",
	);
	let merged = values(&state, NOTE, &one_text());
	let value = &merged[0];
	let clash = value.clash.as_ref().expect("a clash");
	assert_eq!(
		clash.base,
		Some((
			text("Mix flor, milk and two eggs. Fry on a hot pan."),
			Qualifiers::default()
		))
	);
	let pieces = clash.text.as_ref().expect("a text merge");
	assert_eq!(pieces.clashes().count(), 1);
	let only = pieces.clashes().next().expect("one");
	assert_eq!(
		(
			only.base.as_slice(),
			only.ours.as_slice(),
			only.theirs.as_slice()
		),
		(&b"two"[..], &b"three"[..], &b"2"[..])
	);
	// Meanwhile it shows the side of the edit with the smaller ID where they clash.
	assert_eq!(
		value.statement.value,
		text("Mix flour, milk and three eggs. Fry on a hot pan. Serve with jam.")
	);
}

#[test]
fn codes_and_other_kinds_merge_whole() {
	let code = FieldDef::new(ValueKind::Text).code();
	let edits = |kind: &str, base: Value, one: Value, two: Value| {
		applied(&[
			set(1, 1, kind, base, &[]),
			set(2, 1, kind, one, &[1]),
			set(3, 1, kind, two, &[1]),
		])
	};
	// Different changes clash, whole, with no merge of the text.
	let state = edits(
		CODE,
		text("pass word"),
		text("Pass word"),
		text("pass Word"),
	);
	let value = &values(&state, CODE, &code)[0];
	assert_eq!(value.heads, ids(&[2, 3]));
	let clash = value.clash.as_ref().expect("a clash");
	assert_eq!(clash.text, None);
	assert_eq!(value.statement.value, text("Pass word"));
	// The same change counts once.
	let state = edits(CODE, text("old"), text("new"), text("new"));
	let value = &values(&state, CODE, &code)[0];
	assert_eq!(
		(value.clash.as_ref(), &value.statement.value),
		(None, &text("new"))
	);
	// A number changed on both sides clashes, and an edit that left it as it was gives the
	// other's.
	let count = FieldDef::new(ValueKind::Integer);
	let state = edits(
		COUNT,
		Value::Integer(1),
		Value::Integer(2),
		Value::Integer(3),
	);
	assert!(values(&state, COUNT, &count)[0].clash.is_some());
	let state = edits(
		COUNT,
		Value::Integer(1),
		Value::Integer(1),
		Value::Integer(3),
	);
	let value = &values(&state, COUNT, &count)[0];
	assert_eq!(
		(value.clash.as_ref(), &value.statement.value),
		(None, &Value::Integer(3))
	);
}

#[test]
fn a_value_and_its_qualifiers_merge_as_one() {
	let place = FieldDef::new(ValueKind::Text);
	let sourced = Qualifiers::default().with(fields::SOURCE, text("the guide"));
	let state = applied(&[
		set(1, 1, NOTE, text("Split"), &[]),
		Operation::replace(
			statement(2, 1, NOTE, text("Split")).with_qualifiers(sourced.clone()),
			[statement_id(1)],
		),
		set(3, 1, NOTE, text("Dubrovnik"), &[1]),
	]);
	let value = &values(&state, NOTE, &place)[0];
	assert!(value.clash.is_some(), "the source was about Split");
	// A qualifier added on one side alone counts.
	let state = applied(&[
		set(1, 1, NOTE, text("Split"), &[]),
		Operation::replace(
			statement(2, 1, NOTE, text("Split")).with_qualifiers(sourced.clone()),
			[statement_id(1)],
		),
		set(3, 1, NOTE, text("Split"), &[1]),
	]);
	let value = &values(&state, NOTE, &place)[0];
	assert_eq!(value.clash, None);
	assert_eq!(value.statement.qualifiers, sourced);
}

#[test]
fn each_value_of_a_field_with_many_values_has_its_own_history() {
	let items = FieldDef::new(ValueKind::Text).many();
	let state = applied(&[
		set(1, 1, ITEM, text("Milk"), &[]),
		set(2, 1, ITEM, text("Eggs, large"), &[]),
		// Two edits of the eggs, made apart.
		set(3, 1, ITEM, text("Six eggs, large"), &[2]),
		set(4, 1, ITEM, text("Eggs, extra large"), &[2]),
		// Two items added apart.
		set(5, 1, ITEM, text("Bread"), &[]),
		set(6, 1, ITEM, text("Jam"), &[]),
	]);
	let found = values(&state, ITEM, &items);
	let shown: Vec<(&Value, Vec<StatementId>)> = found
		.iter()
		.map(|value| (&value.statement.value, value.heads.clone()))
		.collect();
	assert_eq!(
		shown,
		[
			(&text("Milk"), ids(&[1])),
			(&text("Six eggs, extra large"), ids(&[3, 4])),
			(&text("Bread"), ids(&[5])),
			(&text("Jam"), ids(&[6])),
		]
	);
}

#[test]
fn values_with_no_history_in_common_compete_as_claims_do() {
	let state = applied(&[
		set(1, 1, NOTE, text("Croatia"), &[]),
		set(2, 1, NOTE, text("Dubrovnik"), &[]),
	]);
	assert_eq!(values(&state, NOTE, &one_text()).len(), 2);
	assert!(matches!(
		state
			.resolve(entity(1), &field(NOTE), Some(&one_text()))
			.infallible(),
		Resolution::Competing(_)
	));
}

#[test]
fn values_of_entities_merged_together_keep_their_own_histories() {
	let state = applied(&[
		set(1, 1, NOTE, text("one"), &[]),
		set(2, 2, NOTE, text("two"), &[]),
		set(
			3,
			2,
			fields::MERGED_INTO.as_str(),
			Value::Reference(entity(1)),
			&[],
		),
	]);
	assert_eq!(values(&state, NOTE, &one_text().many()).len(), 2);
}

#[test]
fn a_field_whose_last_writer_wins_never_merges() {
	let last = FieldDef::new(ValueKind::Text).last_writer_wins();
	let state = recipe("one", "two");
	assert_eq!(values(&state, NOTE, &last).len(), 2);
}

#[test]
fn edits_merge_alike_whatever_order_they_arrive_in() {
	let operations = [
		set(1, 1, NOTE, text("a b c d"), &[]),
		set(2, 1, NOTE, text("A b c d"), &[1]),
		set(3, 1, NOTE, text("a b c D"), &[1]),
		set(4, 1, NOTE, text("a B c d"), &[1]),
	];
	let forward = applied(&operations);
	let mut reversed = operations.clone();
	reversed.reverse();
	let backward = applied(&reversed);
	let one = values(&forward, NOTE, &one_text());
	let other = values(&backward, NOTE, &one_text());
	assert_eq!(one, other);
	assert_eq!(one[0].statement.value, text("A B c D"));
	assert_eq!(one[0].heads, ids(&[2, 3, 4]));
}

#[test]
fn two_merges_of_the_same_pair_merge_from_the_merge_of_their_bases() {
	// Two devices each merged A1 and B1, and then each changed another word.
	let state = applied(&[
		set(1, 1, NOTE, text("one two three"), &[]),
		set(2, 1, NOTE, text("ONE two three"), &[1]),
		set(3, 1, NOTE, text("one two THREE"), &[1]),
		set(4, 1, NOTE, text("ONE two THREE!"), &[2, 3]),
		set(5, 1, NOTE, text("ONE TWO THREE"), &[2, 3]),
	]);
	let value = &values(&state, NOTE, &one_text())[0];
	assert_eq!(value.heads, ids(&[4, 5]));
	assert_eq!(value.clash, None);
	assert_eq!(value.statement.value, text("ONE TWO THREE!"));
}

/// The removals of entity 1's note that its value's edits did not know of, where changes
/// build on each other as `knows` says of the edit's change and the removal's.
fn unseen(state: &State, knows: bool) -> Vec<StatementId> {
	let value = values(state, NOTE, &one_text()).remove(0);
	state
		.unseen_removals::<Infallible>(&value, &mut |_, _| Ok(knows))
		.infallible()
}

fn change(n: u8) -> Hash {
	Hash::of(&[n])
}

#[test]
fn an_edit_made_apart_from_a_removal_is_in_conflict_with_it() {
	let mut state = State::new();
	let apply = |state: &mut State, operation: &Operation, n: u8| {
		state
			.apply_in(operation, at(u64::from(n)), Some(change(n)))
			.infallible();
	};
	apply(&mut state, &set(1, 1, NOTE, text("Eggs"), &[]), 1);
	apply(&mut state, &set(2, 1, NOTE, text("Two eggs"), &[1]), 2);
	apply(&mut state, &Operation::retract(entity(1), ids(&[1])), 3);
	// The edit's change does not build on the removal's: they conflict.
	assert_eq!(unseen(&state, false), ids(&[1]));
	// One that does knew of it.
	assert_eq!(unseen(&state, true), Vec::<StatementId>::new());
	// An edit that knows of the removal settles it; one that does not keeps the conflict.
	apply(&mut state, &set(4, 1, NOTE, text("Three eggs"), &[2]), 4);
	let value = values(&state, NOTE, &one_text()).remove(0);
	let knowing = state
		.unseen_removals::<Infallible>(&value, &mut |edit, removal| {
			Ok(edit == change(4) && removal == change(3))
		})
		.infallible();
	assert_eq!(knowing, Vec::<StatementId>::new());
}

#[test]
fn a_retraction_in_the_edits_own_change_or_of_another_entity_is_no_removal() {
	let mut state = State::new();
	state
		.apply_in(&set(1, 1, NOTE, text("Eggs"), &[]), at(1), Some(change(1)))
		.infallible();
	// A secret edit retracts what it replaces beside it, in its own change.
	state
		.apply_in(
			&set(2, 1, NOTE, text("Two eggs"), &[1]),
			at(2),
			Some(change(2)),
		)
		.infallible();
	state
		.apply_in(
			&Operation::retract(entity(1), ids(&[1])),
			at(2),
			Some(change(2)),
		)
		.infallible();
	assert_eq!(unseen(&state, false), Vec::<StatementId>::new());
	// A retraction that names another entity supersedes nothing of this one.
	state
		.apply_in(
			&Operation::retract(entity(9), ids(&[1])),
			at(3),
			Some(change(3)),
		)
		.infallible();
	assert_eq!(unseen(&state, false), Vec::<StatementId>::new());
}

/// Whether a change builds on another takes a walk through the log, so that asking it of
/// every edit behind a value would cost the square of their number.
#[test]
fn no_edit_that_retracts_what_it_replaces_is_asked_of_the_log() {
	let mut state = State::new();
	for n in 1..=9_u8 {
		let before: Vec<u16> = (1..u16::from(n)).rev().take(1).collect();
		let edit = set(u16::from(n), 1, NOTE, text(&format!("{n} eggs")), &before);
		let retraction = Operation::retract(entity(1), ids(&before));
		for operation in [edit, retraction] {
			state
				.apply_in(&operation, at(u64::from(n)), Some(change(n)))
				.infallible();
		}
	}
	let value = values(&state, NOTE, &one_text()).remove(0);
	assert_eq!(value.heads, ids(&[9]));
	let mut asked = 0;
	let removed = state
		.unseen_removals::<Infallible>(&value, &mut |_, _| {
			asked += 1;
			Ok(true)
		})
		.infallible();
	assert_eq!((removed, asked), (Vec::new(), 0));
}

#[test]
fn a_retraction_beside_an_edit_made_apart_is_no_removal() {
	let mut state = State::new();
	let apply = |state: &mut State, operation: &Operation, n: u8| {
		state
			.apply_in(operation, at(u64::from(n)), Some(change(n)))
			.infallible();
	};
	apply(&mut state, &set(1, 1, NOTE, text("one two three"), &[]), 1);
	// Two secret edits made apart, each retracting what it replaces beside it.
	for (n, edited) in [(2, "ONE two three"), (3, "one two THREE")] {
		apply(
			&mut state,
			&set(u16::from(n), 1, NOTE, text(edited), &[1]),
			n,
		);
		apply(&mut state, &Operation::retract(entity(1), ids(&[1])), n);
	}
	let value = values(&state, NOTE, &one_text()).remove(0);
	assert_eq!(value.statement.value, text("ONE two THREE"));
	// Neither change builds on the other's, and neither removed the statement.
	assert_eq!(unseen(&state, false), Vec::<StatementId>::new());
	// A change that replaced it only with a statement of another field removed it, as one
	// sealed in the earlier form, alone, replaced everything its change retracts.
	apply(&mut state, &set(4, 1, ITEM, text("Eggs"), &[1]), 4);
	apply(&mut state, &Operation::retract(entity(1), ids(&[1])), 4);
	assert_eq!(unseen(&state, false), ids(&[1]));
}

#[test]
fn excerpts_merge_as_the_state_does() {
	let state = recipe(
		"Mix flour, milk and two eggs. Fry on a hot pan.",
		"Mix flor, milk and two eggs. Fry on a hot pan. Serve with jam.",
	);
	let whole = values(&state, NOTE, &one_text());
	let of_fields = state.excerpt_of_fields(&[field(NOTE)]).infallible();
	assert_eq!(values(&of_fields, NOTE, &one_text()), whole);
	let of_range = state
		.excerpt_of_range((entity(1), entity(1)), &[field(NOTE)], &[])
		.infallible();
	assert_eq!(values(&of_range, NOTE, &one_text()), whole);
}

#[test]
fn edits_past_the_most_that_merge_clash_whole() {
	// A faulty replica writes many edits of one value apart: past 16, none merges.
	let mut operations = vec![set(1, 1, NOTE, text("one two"), &[])];
	for n in 2..=18 {
		operations.push(set(n, 1, NOTE, text(&format!("one two {n}")), &[1]));
	}
	let state = applied(&operations);
	let value = &values(&state, NOTE, &one_text())[0];
	assert_eq!(value.heads.len(), 17);
	assert_eq!(value.statement.value, text("one two 2"));
	let clash = value.clash.as_ref().expect("a clash");
	assert_eq!((&clash.base, &clash.text), (&None, &None));
}

#[test]
fn values_edited_apart_are_told_from_each_other_however_many() {
	// Two values, each edited in turn many times and then apart, and one that is alone. Every
	// edit builds on all those before it, so that a walk for each would take their square.
	let mut operations = vec![
		set(1, 1, NOTE, text("one"), &[]),
		set(2, 1, NOTE, text("two"), &[]),
		set(3, 1, NOTE, text("three"), &[]),
	];
	let mut last = [1, 2];
	for n in 4..2_004 {
		let of = usize::from(n % 2 == 1);
		operations.push(set(n, 1, NOTE, text(&format!("{n}")), &[last[of]]));
		last[of] = n;
	}
	for n in 2_004..4_004 {
		let of = usize::from(n % 2 == 1);
		operations.push(set(n, 1, NOTE, text(&format!("{n}")), &[last[of]]));
	}
	let state = applied(&operations);
	let many = one_text().many();
	let values = values(&state, NOTE, &many);
	let heads: Vec<usize> = values.iter().map(|value| value.heads.len()).collect();
	assert_eq!(heads, [1, 1_000, 1_000]);
	for (value, of) in values[1..].iter().zip([0, 1]) {
		let all = (2_004..4_004).filter(|n| n % 2 == of);
		assert_eq!(value.heads, all.map(statement_id).collect::<Vec<_>>());
	}
}

#[test]
fn a_removal_behind_many_edits_is_looked_at_once() {
	// A value edited in turn many times and then apart, whose first statement was removed.
	let mut operations = vec![set(1, 1, NOTE, text("1"), &[])];
	for n in 2..4_002 {
		operations.push(set(
			n,
			1,
			NOTE,
			text(&format!("{n}")),
			&[(n - 1).min(2_001)],
		));
	}
	let mut state = applied(&operations);
	let removal = Operation::retract(entity(1), ids(&[1]));
	state
		.apply_in(&removal, at(5_000), Some(change(1)))
		.infallible();
	assert_eq!(unseen(&state, false), ids(&[1]));
}

#[test]
fn a_removal_that_all_of_many_edits_know_of_is_looked_for_behind_few() {
	let mut state = applied(&[set(1, 1, NOTE, text("1"), &[])]);
	for n in 2..102 {
		let edit = set(n, 1, NOTE, text(&format!("{n}")), &[1]);
		state
			.apply_in(&edit, at(u64::from(n)), Some(change(2)))
			.infallible();
	}
	let removal = Operation::retract(entity(1), ids(&[1]));
	state
		.apply_in(&removal, at(5_000), Some(change(1)))
		.infallible();
	let value = values(&state, NOTE, &one_text()).remove(0);
	assert_eq!(value.heads.len(), 100);
	assert!(value.clash.is_some(), "more than 16 edits clash whole");
	let mut asked = 0;
	let removed = state.unseen_removals::<Infallible>(&value, &mut |_, _| {
		asked += 1;
		Ok(true)
	});
	nibkeep_testkit::assert_empty!(removed.infallible());
	assert_eq!(asked, 16);
}
