//! Conflicts: edits of one value made apart merge and show once, those that clash are marked,
//! listed and seen three ways, a value edited apart from its removal is a conflict, and an
//! edit that names every edit behind a value settles it.

use crate::common::{library, now, this_day, today};
use nibkeep_base::{EntityId, StatementId};
use nibkeep_model::{FieldDef, FieldName, TypeDef, TypeName, Value, ValueKind};
use nibkeep_node::{Edit, Library, Piece, ShownValue};
use nibkeep_testkit::TestRng;

const RECIPE: TypeName = TypeName::from_static("local.recipe");

fn name(text: &str) -> FieldName {
	text.parse().expect("a field name")
}

fn text(text: &str) -> Value {
	Value::Text(text.to_owned())
}

fn method() -> FieldName {
	name("local.method")
}

/// A library with a recipe whose method is `first`, and the recipe.
fn with_a_recipe(test: &str, first: &str, rng: &mut TestRng) -> (Library, EntityId) {
	let (_, mut library) = library(test, rng);
	let personal = library.personal_space();
	let recipe = TypeDef::new(RECIPE, 1)
		.with_field(method(), FieldDef::new(ValueKind::Text))
		.with_field(name("local.serves"), FieldDef::new(ValueKind::Integer));
	library
		.define_type(personal, &recipe, now(), rng)
		.expect("defines");
	let entity = library
		.create_entity(
			personal,
			&[RECIPE],
			vec![(method(), text(first))],
			now(),
			rng,
		)
		.expect("creates");
	(library, entity)
}

/// The values the method shows.
fn shown(library: &Library, entity: EntityId) -> Vec<ShownValue> {
	let personal = library.personal_space();
	library
		.entity(personal, entity, this_day())
		.expect("a space")
		.expect("the entity")
		.values(&method())
		.to_vec()
}

fn edit(library: &mut Library, entity: EntityId, edits: Vec<Edit>, rng: &mut TestRng) {
	let personal = library.personal_space();
	library
		.edit_entity(personal, entity, edits, &today(), now(), rng)
		.expect("edits");
}

/// How many changes the personal space holds.
fn changes(library: &Library) -> usize {
	library.status().expect("reads the status").spaces[0].changes
}

/// Two edits of the method made apart from `base`: one written while the other's app still
/// showed the base, which names it.
fn edited_apart(test: &str, base: &str, one: &str, other: &str) -> (Library, EntityId, TestRng) {
	let mut rng = TestRng::new(test);
	let (mut library, recipe) = with_a_recipe(test, base, &mut rng);
	let showing: Vec<StatementId> = shown(&library, recipe)[0].statements.clone();
	edit(
		&mut library,
		recipe,
		vec![Edit::Set(method(), vec![text(one)])],
		&mut rng,
	);
	edit(
		&mut library,
		recipe,
		vec![Edit::Replace {
			field: method(),
			shown: showing,
			values: vec![text(other)],
		}],
		&mut rng,
	);
	(library, recipe, rng)
}

#[test]
fn edits_of_one_value_made_apart_merge_and_show_once() {
	let (library, recipe, _) = edited_apart(
		"conflicts merge",
		"Mix flor, milk and two eggs. Fry on a hot pan.",
		"Mix flour, milk and two eggs. Fry on a hot pan.",
		"Mix flor, milk and two eggs. Fry on a hot pan. Serve with jam.",
	);
	let changes = changes(&library);
	let values = shown(&library, recipe);
	assert_eq!(values.len(), 1);
	let value = &values[0];
	assert_eq!(
		value.value,
		text("Mix flour, milk and two eggs. Fry on a hot pan. Serve with jam.")
	);
	assert_eq!(value.statements.len(), 2);
	assert_eq!(value.statement, value.statements[0]);
	assert_eq!(value.conflict, None);
	// Showing the merge writes nothing, and nothing waits for a person.
	assert_eq!(self::changes(&library), changes);
	let personal = library.personal_space();
	assert_eq!(
		library.conflicts(personal, this_day()).expect("lists"),
		Vec::new()
	);
}

#[test]
fn edits_that_clash_are_marked_listed_and_seen_three_ways() {
	let (library, recipe, _) = edited_apart(
		"conflicts clash",
		"Mix flor, milk and two eggs.",
		"Mix flour, milk and three eggs.",
		"Mix flor, milk and 2 eggs. Serve with jam.",
	);
	let value = shown(&library, recipe).remove(0);
	let conflict = value.conflict.clone().expect("a conflict");
	assert!(conflict.clash);
	nibkeep_testkit::assert_empty!(conflict.removed);
	// The edit with the smaller ID shows where they clash; the rest merges.
	let personal = library.personal_space();
	let listed = library.conflicts(personal, this_day()).expect("lists");
	assert_eq!(listed.len(), 1);
	assert_eq!(
		(listed[0].entity, &listed[0].field, listed[0].statement),
		(recipe, &method(), value.statement)
	);
	assert!(listed[0].clash && !listed[0].removal && !listed[0].competing);
	let view = library
		.conflict(personal, recipe, &method(), value.statements[1], this_day())
		.expect("reads")
		.expect("the conflict");
	assert_eq!(view.base, Some(text("Mix flor, milk and two eggs.")));
	assert_eq!(view.edits.len(), 2);
	assert_eq!(view.shown, value.value);
	let clashing: Vec<&Piece> = view
		.pieces
		.iter()
		.filter(|piece| matches!(piece, Piece::Clash { .. }))
		.collect();
	assert_eq!(clashing.len(), 1);
	let Piece::Clash { base, ours, theirs } = clashing[0] else {
		unreachable!("a clash");
	};
	assert_eq!(base, "two");
	assert!(
		[ours.as_str(), theirs.as_str()] == ["three", "2"]
			|| [ours.as_str(), theirs.as_str()] == ["2", "three"]
	);
	assert!(view.edits.iter().all(|side| side.author.is_some()));
}

#[test]
fn setting_a_value_settles_its_conflict_even_with_the_side_shown() {
	let (mut library, recipe, mut rng) = edited_apart(
		"conflicts set",
		"Mix two eggs.",
		"Mix three eggs.",
		"Mix 2 eggs.",
	);
	let value = shown(&library, recipe).remove(0);
	let showing = value.value.clone();
	edit(
		&mut library,
		recipe,
		vec![Edit::Set(method(), vec![showing.clone()])],
		&mut rng,
	);
	let values = shown(&library, recipe);
	assert_eq!(values.len(), 1);
	assert_eq!(values[0].value, showing);
	assert_eq!(values[0].statements.len(), 1);
	assert_eq!(values[0].conflict, None);
}

#[test]
fn an_editor_that_saves_a_merge_unchanged_writes_nothing() {
	let (mut library, recipe, mut rng) = edited_apart(
		"conflicts saved unchanged",
		"one two three",
		"ONE two three",
		"one two THREE",
	);
	let value = shown(&library, recipe).remove(0);
	assert_eq!(value.value, text("ONE two THREE"));
	let before = changes(&library);
	// The editor names every edit behind the value it showed, which it saves as it was.
	edit(
		&mut library,
		recipe,
		vec![Edit::Replace {
			field: method(),
			shown: value.statements.clone(),
			values: vec![value.value.clone()],
		}],
		&mut rng,
	);
	assert_eq!(changes(&library), before);
	// One that names a single edit leaves the other, which merges with what it wrote.
	edit(
		&mut library,
		recipe,
		vec![Edit::Replace {
			field: method(),
			shown: vec![value.statements[0]],
			values: vec![text("ONE TWO three")],
		}],
		&mut rng,
	);
	let values = shown(&library, recipe);
	assert_eq!(values.len(), 1);
	assert_eq!(values[0].value, text("ONE TWO THREE"));
	assert_eq!(values[0].conflict, None);
}

#[test]
fn an_edit_made_apart_from_a_removal_is_a_conflict_until_settled() {
	let mut rng = TestRng::new("conflicts removal");
	let (mut library, recipe) = with_a_recipe("conflicts removal", "Fry the eggs.", &mut rng);
	let showing = shown(&library, recipe)[0].statements.clone();
	// One device edits the method; another, still showing the first, removes it.
	edit(
		&mut library,
		recipe,
		vec![Edit::Set(method(), vec![text("Boil the eggs.")])],
		&mut rng,
	);
	edit(
		&mut library,
		recipe,
		vec![Edit::Replace {
			field: method(),
			shown: showing.clone(),
			values: Vec::new(),
		}],
		&mut rng,
	);
	let value = shown(&library, recipe).remove(0);
	assert_eq!(value.value, text("Boil the eggs."));
	let conflict = value.conflict.clone().expect("a conflict");
	assert!(!conflict.clash);
	assert_eq!(conflict.removed, showing);
	let personal = library.personal_space();
	let listed = library.conflicts(personal, this_day()).expect("lists");
	assert_eq!(listed.len(), 1);
	assert!(listed[0].removal);
	let view = library
		.conflict(personal, recipe, &method(), value.statement, this_day())
		.expect("reads")
		.expect("the conflict");
	assert_eq!(view.removed.len(), 1);
	assert_eq!(view.removed[0].value, Some(text("Fry the eggs.")));
	assert!(view.removed[0].author.is_some());
	// Keeping the edit settles it: a write that knows of the removal.
	edit(
		&mut library,
		recipe,
		vec![Edit::Settle {
			field: method(),
			statements: value.statements.clone(),
			values: vec![value.value.clone()],
		}],
		&mut rng,
	);
	let values = shown(&library, recipe);
	assert_eq!(values.len(), 1);
	assert_eq!(values[0].value, text("Boil the eggs."));
	assert_eq!(values[0].conflict, None);
	assert_eq!(
		library.conflicts(personal, this_day()).expect("lists"),
		Vec::new()
	);
}

#[test]
fn settling_without_values_removes_the_value() {
	let (mut library, recipe, mut rng) = edited_apart(
		"conflicts settled by removal",
		"Mix two eggs.",
		"Mix three eggs.",
		"Mix 2 eggs.",
	);
	let value = shown(&library, recipe).remove(0);
	edit(
		&mut library,
		recipe,
		vec![Edit::Settle {
			field: method(),
			statements: value.statements,
			values: Vec::new(),
		}],
		&mut rng,
	);
	nibkeep_testkit::assert_empty!(shown(&library, recipe));
}

#[test]
fn competing_claims_are_listed() {
	let mut rng = TestRng::new("conflicts competing");
	let (mut library, recipe) = with_a_recipe("conflicts competing", "Fry.", &mut rng);
	edit(
		&mut library,
		recipe,
		vec![
			Edit::Add(name("local.serves"), Value::Integer(2)),
			Edit::Add(name("local.serves"), Value::Integer(4)),
		],
		&mut rng,
	);
	let personal = library.personal_space();
	let listed = library.conflicts(personal, this_day()).expect("lists");
	assert_eq!(listed.len(), 2);
	assert!(listed.iter().all(|conflict| conflict.competing));
}
