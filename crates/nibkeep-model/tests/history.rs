//! The history of a value: what each statement replaced, where competing statements split,
//! and the base they merge from, merged first where they split at several statements.

use std::collections::BTreeSet;
use std::convert::Infallible;

use crate::common::{at, field, set, statement, statement_id, text};
use nibkeep_base::StatementId;
use nibkeep_model::storage::{Infallibly, Statements};
use nibkeep_model::{FieldName, Operation, State};

const NOTE: &str = "org.example.note";

fn ids(numbers: &[u16]) -> Vec<StatementId> {
	numbers.iter().map(|&n| statement_id(n)).collect()
}

fn note() -> [FieldName; 1] {
	[field(NOTE)]
}

/// A state where statement `id` of entity 1's note holds its number as text, superseding
/// the statements in each list, applied in order.
fn edits(edits: &[(u16, &[u16])]) -> State {
	let mut state = State::new();
	for (n, (id, supersedes)) in edits.iter().enumerate() {
		state
			.apply(
				&set(*id, 1, NOTE, text(&id.to_string()), supersedes),
				at(n as u64),
			)
			.infallible();
	}
	state
}

/// The base that `heads` of entity 1's note merge from, with merges written out as
/// `merge(BASE, OURS, THEIRS)`, and a missing base as `-`.
fn merge_base(state: &State, heads: &[u16]) -> Option<String> {
	let fields = note();
	let history = state.history(crate::common::entity(1), &fields);
	history
		.merge_base::<_, Infallible>(
			&ids(heads),
			&mut |id| {
				let statement = state.statement(id).infallible();
				Ok(match statement.map(|statement| statement.value.clone()) {
					Some(nibkeep_model::Value::Text(text)) => text,
					_ => "?".to_owned(),
				})
			},
			&mut |base, ours, theirs| {
				Ok(format!(
					"merge({}, {ours}, {theirs})",
					base.map_or("-", String::as_str)
				))
			},
		)
		.infallible()
}

fn bases(state: &State, heads: &[u16]) -> Vec<StatementId> {
	let fields = note();
	state
		.history(crate::common::entity(1), &fields)
		.bases(&ids(heads))
		.infallible()
}

#[test]
fn an_assertion_notes_what_it_replaced_whatever_the_order() {
	let operations = [
		set(1, 1, NOTE, text("one"), &[]),
		set(2, 1, NOTE, text("two"), &[1]),
		set(3, 1, NOTE, text("three"), &[1, 2]),
		Operation::retract(crate::common::entity(1), ids(&[3])),
	];
	let mut forward = State::new();
	for (n, operation) in operations.iter().enumerate() {
		forward.apply(operation, at(n as u64)).infallible();
	}
	let mut backward = State::new();
	for (n, operation) in operations.iter().enumerate().rev() {
		backward.apply(operation, at(n as u64)).infallible();
	}
	assert_eq!(forward, backward);
	let storage = forward.storage();
	assert_eq!(storage.replaced(statement_id(1)).infallible(), ids(&[]));
	assert_eq!(storage.replaced(statement_id(2)).infallible(), ids(&[1]));
	assert_eq!(storage.replaced(statement_id(3)).infallible(), ids(&[1, 2]));
}

#[test]
fn two_edits_of_one_statement_split_at_it() {
	// 1 ─┬─ 2
	//    └─ 3
	let state = edits(&[(1, &[]), (2, &[1]), (3, &[1])]);
	assert_eq!(bases(&state, &[2, 3]), ids(&[1]));
	assert_eq!(merge_base(&state, &[2, 3]).as_deref(), Some("1"));
}

#[test]
fn edits_split_at_the_last_statement_both_build_on() {
	// 1 ── 2 ─┬─ 3 ── 4
	//         └─ 5
	let state = edits(&[(1, &[]), (2, &[1]), (3, &[2]), (4, &[3]), (5, &[2])]);
	assert_eq!(bases(&state, &[4, 5]), ids(&[2]));
	// Three heads too.
	let state = edits(&[(1, &[]), (2, &[1]), (3, &[2]), (4, &[2]), (5, &[1])]);
	assert_eq!(bases(&state, &[3, 4, 5]), ids(&[1]));
}

#[test]
fn a_head_that_builds_on_the_other_is_where_they_split() {
	let state = edits(&[(1, &[]), (2, &[1])]);
	assert_eq!(bases(&state, &[2, 1]), ids(&[1]));
}

#[test]
fn heads_that_share_no_history_have_no_base() {
	// Two competing claims, which replaced nothing.
	let state = edits(&[(1, &[]), (2, &[]), (3, &[1])]);
	assert_eq!(bases(&state, &[2, 3]), ids(&[]));
	assert_eq!(merge_base(&state, &[2, 3]), None);
}

#[test]
fn where_two_devices_merged_the_same_pair_those_merge_first() {
	// 1 ─┬─ 2 ─┬─ 4    each device merged 2 and 3 itself, then one edited its merge
	//    │     │╲
	//    └─ 3 ─┴─ 5 ── 6
	let state = edits(&[
		(1, &[]),
		(2, &[1]),
		(3, &[1]),
		(4, &[2, 3]),
		(5, &[2, 3]),
		(6, &[5]),
	]);
	assert_eq!(bases(&state, &[4, 6]), ids(&[2, 3]));
	assert_eq!(
		merge_base(&state, &[4, 6]).as_deref(),
		Some("merge(1, 2, 3)")
	);
	// Deeper: the bases of the bases split at several statements too.
	let state = edits(&[
		(1, &[]),
		(2, &[1]),
		(3, &[1]),
		(4, &[2, 3]),
		(5, &[2, 3]),
		(6, &[4, 5]),
		(7, &[4, 5]),
	]);
	assert_eq!(bases(&state, &[6, 7]), ids(&[4, 5]));
	assert_eq!(
		merge_base(&state, &[6, 7]).as_deref(),
		Some("merge(merge(1, 2, 3), 4, 5)")
	);
}

#[test]
fn statements_of_other_entities_and_fields_are_no_part_of_the_history() {
	let mut state = State::new();
	// Entity 2's statement 1, and entity 1's other field, statement 2.
	state
		.apply(&set(1, 2, NOTE, text("elsewhere"), &[]), at(0))
		.infallible();
	state
		.apply(&set(2, 1, "org.example.other", text("other"), &[]), at(0))
		.infallible();
	state
		.apply(&set(3, 1, NOTE, text("three"), &[]), at(1))
		.infallible();
	state
		.apply(&set(4, 1, NOTE, text("four"), &[1, 2, 3]), at(2))
		.infallible();
	state
		.apply(&set(5, 1, NOTE, text("five"), &[1, 2, 3]), at(2))
		.infallible();
	let fields = note();
	let history = state.history(crate::common::entity(1), &fields);
	assert_eq!(history.parents(statement_id(4)).infallible(), ids(&[3]));
	assert_eq!(bases(&state, &[4, 5]), ids(&[3]));
}

#[test]
fn a_statement_not_held_is_walked_through() {
	// 1 ── (8) ─┬─ 2    8, a secret statement not opened here, or a purged one
	//           └─ 3
	let mut state = edits(&[(1, &[]), (2, &[8]), (3, &[8])]);
	state
		.storage_mut()
		.note_replaced(statement_id(8), ids(&[1]))
		.infallible();
	let fields = note();
	let history = state.history(crate::common::entity(1), &fields);
	assert_eq!(history.parents(statement_id(2)).infallible(), ids(&[1]));
	assert_eq!(bases(&state, &[2, 3]), ids(&[1]));
	let graph = history.graph(ids(&[2, 3])).infallible();
	let reached: BTreeSet<StatementId> = graph.keys().copied().collect();
	assert_eq!(reached, ids(&[1, 2, 3]).into_iter().collect());
}

#[test]
fn a_history_that_goes_round_in_a_circle_ends() {
	// Only a faulty replica writes statements that replaced each other.
	let mut state = edits(&[(1, &[2]), (2, &[1]), (3, &[1]), (4, &[2])]);
	state
		.apply(&statement_round(5, &[3, 4]), at(9))
		.infallible();
	assert_eq!(bases(&state, &[3, 4]), ids(&[]));
	assert_eq!(merge_base(&state, &[3, 4]), None);
	assert_eq!(bases(&state, &[5, 3]), ids(&[3]));
}

fn statement_round(id: u16, supersedes: &[u16]) -> Operation {
	Operation::replace(
		statement(id, 1, NOTE, text(&id.to_string())),
		supersedes.iter().map(|&n| statement_id(n)),
	)
}

#[test]
fn bases_that_split_again_and_again_stop_merging() {
	// Ten statements that each replaced all of the ten before, written twice over, as only
	// a faulty replica writes: every layer splits at ten, and merging stops at its bound.
	let mut layers: Vec<(u16, Vec<u16>)> = (1..=10).map(|id| (id, vec![])).collect();
	for layer in 1..6_u16 {
		for n in 1..=10 {
			let below: Vec<u16> = (1..=10).map(|m| (layer - 1) * 10 + m).collect();
			layers.push((layer * 10 + n, below));
		}
	}
	let borrowed: Vec<(u16, &[u16])> = layers
		.iter()
		.map(|(id, below)| (*id, below.as_slice()))
		.collect();
	let state = edits(&borrowed);
	let merged = merge_base(&state, &[51, 52]).expect("a base");
	assert!(merged.matches("merge(").count() <= 64);
}
