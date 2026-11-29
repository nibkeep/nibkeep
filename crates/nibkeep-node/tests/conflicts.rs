//! Conflicts: edits of one value made apart merge and show once, those that clash are marked,
//! listed and seen three ways, a value edited apart from its removal is a conflict, and an
//! edit that names every edit behind a value settles it. Secret values merge and conflict as
//! ordinary ones do.

use crate::common::{library, now, this_day, today};
use nibkeep_base::{EntityId, StatementId};
use nibkeep_crypto::PassphraseParams;
use nibkeep_model::{FieldDef, FieldName, TypeDef, TypeName, Value, ValueKind};
use nibkeep_node::{Edit, Library, NewProtection, Piece, ShownValue, Unlocker};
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

/// The recipe's secret, a text whose values are sealed.
fn secret() -> FieldName {
	name("local.secret")
}

/// The recipe's tags: codes, and many.
fn tags() -> FieldName {
	name("local.tags")
}

/// The recipe's codes: secret, codes, and many, as a login's recovery codes are.
fn codes() -> FieldName {
	name("local.codes")
}

/// A library with a recipe whose `field` is `first`, and the recipe. For a secret field,
/// the secrets are set up first, which leaves them unlocked.
fn with_a_recipe(
	test: &str,
	field: &FieldName,
	first: &str,
	rng: &mut TestRng,
) -> (Library, EntityId) {
	let (_, library, recipe) = with_a_recipe_in(test, field, first, rng);
	(library, recipe)
}

/// A library with a recipe, as [`with_a_recipe`] makes, with the library's folder.
fn with_a_recipe_in(
	test: &str,
	field: &FieldName,
	first: &str,
	rng: &mut TestRng,
) -> (std::path::PathBuf, Library, EntityId) {
	let (directory, mut library) = library(test, rng);
	let personal = library.personal_space();
	let recipe = TypeDef::new(RECIPE, 1)
		.with_field(method(), FieldDef::new(ValueKind::Text))
		.with_field(secret(), FieldDef::new(ValueKind::Text).secret())
		.with_field(name("local.serves"), FieldDef::new(ValueKind::Integer))
		.with_field(tags(), FieldDef::new(ValueKind::Text).code().many())
		.with_field(
			codes(),
			FieldDef::new(ValueKind::Text).secret().code().many(),
		);
	library
		.define_type(personal, &recipe, now(), rng)
		.expect("defines");
	if *field == secret() || *field == codes() {
		let protection =
			NewProtection::Passphrase("tr0ub4dor", PassphraseParams::new(64, 1, 1).expect("valid"));
		library
			.set_up_secrets(&protection, now(), rng)
			.expect("sets up the secrets");
	}
	let entity = library
		.create_entity(
			personal,
			&[RECIPE],
			vec![(field.clone(), text(first))],
			now(),
			rng,
		)
		.expect("creates");
	(directory, library, entity)
}

/// The values `field` shows.
fn shown(library: &Library, entity: EntityId, field: &FieldName) -> Vec<ShownValue> {
	let personal = library.personal_space();
	library
		.entity(personal, entity, this_day())
		.expect("a space")
		.expect("the entity")
		.values(field)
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

/// Two edits of `field` made apart from `base`: one written while the other's app still
/// showed the base, which names it.
fn edited_apart(
	test: &str,
	field: &FieldName,
	base: &str,
	one: &str,
	other: &str,
) -> (Library, EntityId, TestRng) {
	let mut rng = TestRng::new(test);
	let (mut library, recipe) = with_a_recipe(test, field, base, &mut rng);
	let showing: Vec<StatementId> = shown(&library, recipe, field)[0].statements.clone();
	edit(
		&mut library,
		recipe,
		vec![Edit::Set(field.clone(), vec![text(one)])],
		&mut rng,
	);
	edit(
		&mut library,
		recipe,
		vec![Edit::Replace {
			field: field.clone(),
			shown: showing,
			values: vec![text(other)],
		}],
		&mut rng,
	);
	(library, recipe, rng)
}

#[test]
fn edits_of_one_value_made_apart_merge_and_show_once() {
	// A secret edit retracts what it replaces beside it, which is no removal.
	for field in [method(), secret()] {
		let (library, recipe, _) = edited_apart(
			&format!("conflicts merge {field}"),
			&field,
			"Mix flor, milk and two eggs. Fry on a hot pan.",
			"Mix flour, milk and two eggs. Fry on a hot pan.",
			"Mix flor, milk and two eggs. Fry on a hot pan. Serve with jam.",
		);
		let changes = changes(&library);
		let values = shown(&library, recipe, &field);
		assert_eq!(values.len(), 1, "{field}");
		let value = &values[0];
		assert_eq!(
			value.value,
			text("Mix flour, milk and two eggs. Fry on a hot pan. Serve with jam.")
		);
		assert_eq!(value.statements.len(), 2);
		assert_eq!(value.statement, value.statements[0]);
		assert_eq!(value.conflict, None, "{field}");
		// Showing the merge writes nothing, and nothing waits for a person.
		assert_eq!(self::changes(&library), changes);
		let personal = library.personal_space();
		assert_eq!(
			library.conflicts(personal, this_day()).expect("lists"),
			Vec::new(),
			"{field}"
		);
	}
}

#[test]
fn edits_that_clash_are_marked_listed_and_seen_three_ways() {
	let (library, recipe, _) = edited_apart(
		"conflicts clash",
		&method(),
		"Mix flor, milk and two eggs.",
		"Mix flour, milk and three eggs.",
		"Mix flor, milk and 2 eggs. Serve with jam.",
	);
	let value = shown(&library, recipe, &method()).remove(0);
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
		&method(),
		"Mix two eggs.",
		"Mix three eggs.",
		"Mix 2 eggs.",
	);
	let value = shown(&library, recipe, &method()).remove(0);
	let showing = value.value.clone();
	edit(
		&mut library,
		recipe,
		vec![Edit::Set(method(), vec![showing.clone()])],
		&mut rng,
	);
	let values = shown(&library, recipe, &method());
	assert_eq!(values.len(), 1);
	assert_eq!(values[0].value, showing);
	assert_eq!(values[0].statements.len(), 1);
	assert_eq!(values[0].conflict, None);
}

#[test]
fn an_editor_that_saves_a_merge_unchanged_writes_nothing() {
	for field in [method(), secret()] {
		let (mut library, recipe, mut rng) = edited_apart(
			&format!("conflicts saved unchanged {field}"),
			&field,
			"one two three",
			"ONE two three",
			"one two THREE",
		);
		let value = shown(&library, recipe, &field).remove(0);
		assert_eq!(value.value, text("ONE two THREE"));
		assert_eq!(value.conflict, None, "{field}");
		let before = changes(&library);
		// The editor names every edit behind the value it showed, which it saves as it was.
		edit(
			&mut library,
			recipe,
			vec![Edit::Replace {
				field: field.clone(),
				shown: value.statements.clone(),
				values: vec![value.value.clone()],
			}],
			&mut rng,
		);
		assert_eq!(changes(&library), before, "{field}");
		// One that names a single edit leaves the other, which merges with what it wrote.
		let personal = library.personal_space();
		let edits = library
			.conflict(personal, recipe, &field, value.statement, this_day())
			.expect("reads")
			.expect("the value")
			.edits;
		let first = edits
			.iter()
			.find(|side| side.value == Some(text("ONE two three")))
			.expect("the first edit");
		edit(
			&mut library,
			recipe,
			vec![Edit::Replace {
				field: field.clone(),
				shown: vec![first.statement],
				values: vec![text("ONE TWO three")],
			}],
			&mut rng,
		);
		let values = shown(&library, recipe, &field);
		assert_eq!(values.len(), 1);
		assert_eq!(values[0].value, text("ONE TWO THREE"), "{field}");
		assert_eq!(values[0].conflict, None, "{field}");
	}
}

#[test]
fn an_edit_made_apart_from_a_removal_is_a_conflict_until_settled() {
	for field in [method(), secret()] {
		let test = format!("conflicts removal {field}");
		let mut rng = TestRng::new(&test);
		let (mut library, recipe) = with_a_recipe(&test, &field, "Fry the eggs.", &mut rng);
		let showing = shown(&library, recipe, &field)[0].statements.clone();
		// One device edits the value; another, still showing the first, removes it.
		edit(
			&mut library,
			recipe,
			vec![Edit::Set(field.clone(), vec![text("Boil the eggs.")])],
			&mut rng,
		);
		edit(
			&mut library,
			recipe,
			vec![Edit::Replace {
				field: field.clone(),
				shown: showing.clone(),
				values: Vec::new(),
			}],
			&mut rng,
		);
		let value = shown(&library, recipe, &field).remove(0);
		assert_eq!(value.value, text("Boil the eggs."));
		let conflict = value.conflict.clone().expect("a conflict");
		assert!(!conflict.clash);
		assert_eq!(conflict.removed, showing, "{field}");
		let personal = library.personal_space();
		let listed = library.conflicts(personal, this_day()).expect("lists");
		assert_eq!(listed.len(), 1);
		assert!(listed[0].removal);
		let view = library
			.conflict(personal, recipe, &field, value.statement, this_day())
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
				field: field.clone(),
				statements: value.statements.clone(),
				values: vec![value.value.clone()],
			}],
			&mut rng,
		);
		let values = shown(&library, recipe, &field);
		assert_eq!(values.len(), 1);
		assert_eq!(values[0].value, text("Boil the eggs."));
		assert_eq!(values[0].conflict, None, "{field}");
		assert_eq!(
			library.conflicts(personal, this_day()).expect("lists"),
			Vec::new()
		);
	}
}

#[test]
fn setting_a_value_edited_apart_from_its_removal_to_itself_settles_it() {
	for field in [method(), secret()] {
		let test = format!("conflicts removal set {field}");
		let mut rng = TestRng::new(&test);
		let (mut library, recipe) = with_a_recipe(&test, &field, "Fry the eggs.", &mut rng);
		let showing = shown(&library, recipe, &field)[0].statements.clone();
		edit(
			&mut library,
			recipe,
			vec![Edit::Set(field.clone(), vec![text("Boil the eggs.")])],
			&mut rng,
		);
		edit(
			&mut library,
			recipe,
			vec![Edit::Replace {
				field: field.clone(),
				shown: showing,
				values: Vec::new(),
			}],
			&mut rng,
		);
		assert!(shown(&library, recipe, &field)[0].conflict.is_some());
		// Setting the field to what it shows, as `nib edit` does, keeps the edit.
		let before = changes(&library);
		edit(
			&mut library,
			recipe,
			vec![Edit::Set(field.clone(), vec![text("Boil the eggs.")])],
			&mut rng,
		);
		assert_eq!(changes(&library), before + 1, "{field}");
		let values = shown(&library, recipe, &field);
		assert_eq!(values.len(), 1);
		assert_eq!(values[0].value, text("Boil the eggs."));
		assert_eq!(values[0].conflict, None, "{field}");
		// Once settled, setting it to itself writes nothing.
		edit(
			&mut library,
			recipe,
			vec![Edit::Set(field.clone(), vec![text("Boil the eggs.")])],
			&mut rng,
		);
		assert_eq!(changes(&library), before + 1, "{field}");
	}
}

#[test]
fn an_edit_of_a_value_removed_since_it_was_shown_is_refused_until_settled() {
	for field in [method(), secret()] {
		let test = format!("conflicts removed meanwhile {field}");
		let mut rng = TestRng::new(&test);
		let (mut library, recipe) = with_a_recipe(&test, &field, "Fry the eggs.", &mut rng);
		let showing = shown(&library, recipe, &field)[0].statements.clone();
		// Another device removes the value while an editor shows it.
		edit(
			&mut library,
			recipe,
			vec![Edit::Set(field.clone(), Vec::new())],
			&mut rng,
		);
		let personal = library.personal_space();
		let before = changes(&library);
		let saved = library.edit_entity(
			personal,
			recipe,
			vec![Edit::Replace {
				field: field.clone(),
				shown: showing.clone(),
				values: vec![text("Boil the eggs.")],
			}],
			&today(),
			now(),
			&mut rng,
		);
		match saved {
			Err(nibkeep_node::NodeError::RemovedMeanwhile {
				field: named,
				statements,
			}) => {
				assert_eq!(named, field);
				assert_eq!(statements, showing, "{field}");
			}
			other => panic!("{field}: {other:?}"),
		}
		assert_eq!(changes(&library), before, "nothing written");
		// Removing it from the same view removes nothing more, and says nothing.
		edit(
			&mut library,
			recipe,
			vec![Edit::Replace {
				field: field.clone(),
				shown: showing.clone(),
				values: Vec::new(),
			}],
			&mut rng,
		);
		// The person chose the edit over the removal.
		edit(
			&mut library,
			recipe,
			vec![Edit::Settle {
				field: field.clone(),
				statements: showing,
				values: vec![text("Boil the eggs.")],
			}],
			&mut rng,
		);
		let values = shown(&library, recipe, &field);
		assert_eq!(values.len(), 1, "{field}");
		assert_eq!(values[0].value, text("Boil the eggs."));
		assert_eq!(values[0].conflict, None, "{field}");
	}
}

#[test]
fn settling_without_values_removes_the_value() {
	let (mut library, recipe, mut rng) = edited_apart(
		"conflicts settled by removal",
		&method(),
		"Mix two eggs.",
		"Mix three eggs.",
		"Mix 2 eggs.",
	);
	let value = shown(&library, recipe, &method()).remove(0);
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
	nibkeep_testkit::assert_empty!(shown(&library, recipe, &method()));
}

#[test]
fn competing_claims_are_listed() {
	let mut rng = TestRng::new("conflicts competing");
	let (mut library, recipe) = with_a_recipe("conflicts competing", &method(), "Fry.", &mut rng);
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

#[test]
fn a_search_finds_a_merged_value_as_it_shows() {
	let (library, recipe, _) = edited_apart(
		"conflicts search",
		&method(),
		"Mix flor, milk and two eggs.",
		"Mix flour, milk and two eggs.",
		"Mix flor, milk and two eggs. Serve with jam.",
	);
	let personal = library.personal_space();
	let found = |query: &str| -> Vec<EntityId> {
		library
			.search(personal, query)
			.expect("searches")
			.iter()
			.map(|listed| listed.id)
			.collect()
	};
	assert_eq!(found("flour jam"), [recipe]);
	assert_eq!(
		found("flor"),
		Vec::<EntityId>::new(),
		"a word an edit took out"
	);
}

#[test]
fn values_of_entities_merged_together_compete_until_the_merge_is_undone() {
	let mut rng = TestRng::new("conflicts merged");
	let (mut library, first) = with_a_recipe("conflicts merged", &method(), "Fry.", &mut rng);
	let personal = library.personal_space();
	let second = library
		.create_entity(
			personal,
			&[RECIPE],
			vec![(method(), text("Boil."))],
			now(),
			&mut rng,
		)
		.expect("creates");
	let listed = |library: &Library| library.conflicts(personal, this_day()).expect("lists");
	assert_eq!(listed(&library), Vec::new());
	library
		.merge_entities(personal, second, first, now(), &mut rng)
		.expect("merges");
	let competing = listed(&library);
	assert_eq!(competing.len(), 2, "{competing:?}");
	assert!(
		competing
			.iter()
			.all(|conflict| conflict.entity == first && conflict.competing)
	);
	library
		.undo_merge(personal, second, now(), &mut rng)
		.expect("undoes the merge");
	assert_eq!(listed(&library), Vec::new());
}

#[test]
fn conflicts_noted_are_found_again_in_a_state_file_made_anew() {
	let mut rng = TestRng::new("conflicts made anew");
	let (directory, mut library, recipe) =
		with_a_recipe_in("conflicts made anew", &method(), "Mix.", &mut rng);
	let showing = shown(&library, recipe, &method())[0].statements.clone();
	edit(
		&mut library,
		recipe,
		vec![Edit::Set(method(), vec![text("Stir.")])],
		&mut rng,
	);
	edit(
		&mut library,
		recipe,
		vec![Edit::Replace {
			field: method(),
			shown: showing,
			values: vec![text("Whisk.")],
		}],
		&mut rng,
	);
	let personal = library.personal_space();
	let before = library.conflicts(personal, this_day()).expect("lists");
	assert_eq!(before.len(), 1);
	drop(library);
	// The state file is derived from the log, which makes it anew.
	let mut state_files = Vec::new();
	let mut folders = vec![directory.clone()];
	while let Some(folder) = folders.pop() {
		for entry in std::fs::read_dir(&folder).expect("lists") {
			let path = entry.expect("an entry").path();
			if path.is_dir() {
				folders.push(path);
			} else if path.file_name().is_some_and(|name| name == "state.sqlite") {
				state_files.push(path);
			}
		}
	}
	assert_ne!(state_files.len(), 0, "the state files");
	for path in state_files {
		std::fs::remove_file(&path).expect("deletes the state file");
	}
	let library = Library::open(&directory, &Unlocker::Passphrase("correct horse")).expect("opens");
	assert_eq!(
		library.conflicts(personal, this_day()).expect("lists"),
		before
	);
}

/// Values set together in a field with many values stay values of their own, and none is in
/// conflict, secret ones too: what each sealed value replaced is sealed with it, and found
/// again once the secrets are locked and unlocked.
#[test]
fn values_set_together_stay_apart_secret_ones_too() {
	for field in [tags(), codes()] {
		let test = format!("conflicts set together {field}");
		let mut rng = TestRng::new(&test);
		let (mut library, recipe) = with_a_recipe(&test, &field, "a", &mut rng);
		let set = |library: &mut Library, values: &[&str], rng: &mut TestRng| {
			let values = values.iter().map(|value| text(value)).collect();
			edit(library, recipe, vec![Edit::Set(field.clone(), values)], rng);
		};
		set(&mut library, &["b", "c"], &mut rng);
		set(&mut library, &["b", "d", "e"], &mut rng);
		let apart = |library: &Library| {
			let mut values: Vec<(Value, usize, bool)> = shown(library, recipe, &field)
				.into_iter()
				.map(|value| {
					(
						value.value,
						value.statements.len(),
						value.conflict.is_some(),
					)
				})
				.collect();
			values.sort_by(|one, other| format!("{one:?}").cmp(&format!("{other:?}")));
			values
		};
		let expected = vec![
			(text("b"), 1, false),
			(text("d"), 1, false),
			(text("e"), 1, false),
		];
		assert_eq!(apart(&library), expected, "{field}");
		let personal = library.personal_space();
		assert_eq!(
			library.conflicts(personal, this_day()).expect("lists"),
			Vec::new(),
			"{field}"
		);
		if field == codes() {
			library.lock_secrets();
			assert_eq!(apart(&library), Vec::new());
			library
				.unlock_secrets(&Unlocker::Passphrase("tr0ub4dor"))
				.expect("unlocks");
			assert_eq!(apart(&library), expected);
		}
	}
}
