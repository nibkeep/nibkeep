//! Migrations (`docs/spec/model.md`, section 12): a device moves values of an old shape to
//! the newer one by itself, after each write and each sync, under IDs derived from what they
//! replace, so that devices that migrate at once write one statement; a correction made
//! while another device migrated follows the value to its new shape; and an AI agent's
//! replica migrates nothing.

use crate::common::{
	changes_of, keys_since, library, now, own_key, pair_device, sync_rounds, today,
};
use nibkeep_base::{EntityId, StatementId};
use nibkeep_crypto::PassphraseParams;
use nibkeep_model::migration::{self, Migrating, Migration, Write};
use nibkeep_model::{FieldDef, FieldName, MigrationName, TypeDef, TypeName, Value, ValueKind};
use nibkeep_node::{Edit, Library, NewProtection, NodeError, Unlocker};
use nibkeep_testkit::TestRng;

const PERSON: TypeName = TypeName::from_static("local.person");
const FULL_NAME: FieldName = FieldName::from_static("local.full-name");
const GIVEN: FieldName = FieldName::from_static("local.given");
const FAMILY: FieldName = FieldName::from_static("local.family");

const LOGIN: TypeName = TypeName::from_static("local.login");
const OLD_PASSWORD: FieldName = FieldName::from_static("local.old-password");
const PASSWORD: FieldName = FieldName::from_static("local.password");
const HINT: FieldName = FieldName::from_static("local.hint");

const BOOK: TypeName = TypeName::from_static("local.book");
const EDITION: TypeName = TypeName::from_static("local.edition");
const PUBLISHED: FieldName = FieldName::from_static("local.published");
const EDITION_OF: FieldName = FieldName::from_static("local.edition-of");

fn text(text: &str) -> Value {
	Value::Text(text.to_owned())
}

fn split_name() -> MigrationName {
	"local.split-names".parse().expect("a name")
}

/// Splits a full name at its last space into a given and a family name.
fn split(migrating: &Migrating<'_>) -> Vec<Write> {
	let mut writes = Vec::new();
	for statement in migrating.of_field(&FULL_NAME) {
		let Some(full) = statement.value.as_text() else {
			continue;
		};
		let (given, family) = full.rsplit_once(' ').unwrap_or((full, ""));
		writes.push(Write::new(GIVEN, text(given), [statement.id]));
		if !family.is_empty() {
			writes.push(Write::new(FAMILY, text(family), [statement.id]));
		}
	}
	writes
}

/// The migration of a person's full name to the parts of it.
fn split_names() -> Migration {
	Migration {
		name: split_name(),
		of_types: vec![PERSON],
		replaces: vec![FULL_NAME],
		reads: Vec::new(),
		run: split,
	}
}

/// Moves a book's publication date to an edition that it makes for the book.
fn to_edition(migrating: &Migrating<'_>) -> Vec<Write> {
	let mut writes = Vec::new();
	for statement in migrating.of_field(&PUBLISHED) {
		writes.push(
			Write::new(PUBLISHED, statement.value.clone(), [statement.id]).of_made("edition"),
		);
		writes.push(
			Write::new(
				EDITION_OF,
				Value::Reference(migrating.entity()),
				[statement.id],
			)
			.of_made("edition"),
		);
		writes.push(
			Write::new(
				nibkeep_model::fields::TYPE,
				Value::Text(EDITION.to_string()),
				[statement.id],
			)
			.of_made("edition"),
		);
	}
	writes
}

fn editions() -> Migration {
	Migration {
		name: "local.editions".parse().expect("a name"),
		of_types: vec![BOOK],
		replaces: vec![PUBLISHED],
		reads: Vec::new(),
		run: to_edition,
	}
}

/// A migration that writes to a field it replaces, which would migrate its own values again.
fn faulty() -> Migration {
	fn again(migrating: &Migrating<'_>) -> Vec<Write> {
		migrating
			.of_field(&FULL_NAME)
			.map(|statement| Write::new(FULL_NAME, statement.value.clone(), [statement.id]))
			.collect()
	}
	Migration {
		name: "local.again".parse().expect("a name"),
		of_types: vec![PERSON],
		replaces: vec![FULL_NAME],
		reads: Vec::new(),
		run: again,
	}
}

/// Defines a person with both shapes of a name, and a book and its edition.
fn define(library: &mut Library, rng: &mut TestRng) {
	let personal = library.personal_space();
	let one = || FieldDef::new(ValueKind::Text);
	for definition in [
		TypeDef::new(PERSON, 1)
			.with_field(FULL_NAME, one())
			.with_field(GIVEN, one())
			.with_field(FAMILY, one()),
		TypeDef::new(BOOK, 1).with_field(PUBLISHED, one()),
		TypeDef::new(EDITION, 1)
			.with_field(PUBLISHED, one())
			.with_field(EDITION_OF, FieldDef::new(ValueKind::Reference)),
	] {
		library
			.define_type(personal, &definition, now(), rng)
			.expect("defines");
	}
}

/// A person whose full name is `full`, in the old shape.
fn person(library: &mut Library, full: &str, rng: &mut TestRng) -> EntityId {
	let personal = library.personal_space();
	library
		.create_entity(
			personal,
			&[PERSON],
			vec![(FULL_NAME, text(full))],
			now(),
			rng,
		)
		.expect("creates")
}

/// The values that `entity`'s `field` shows, with the statements behind them.
fn shown(library: &Library, entity: EntityId, field: &FieldName) -> Vec<(Value, StatementId)> {
	library
		.entity(library.personal_space(), entity, today().day)
		.expect("reads")
		.expect("the entity")
		.values(field)
		.iter()
		.map(|shown| (shown.value.clone(), shown.statement))
		.collect()
}

/// The one value that `entity`'s `field` shows, from one statement, in no conflict.
fn single(library: &Library, entity: EntityId, field: &FieldName) -> Value {
	let view = library
		.entity(library.personal_space(), entity, today().day)
		.expect("reads")
		.expect("the entity");
	let [shown] = view.values(field) else {
		panic!("one value of {field}: {:?}", view.values(field));
	};
	assert_eq!(shown.statements, [shown.statement], "{shown:?}");
	assert!(shown.conflict.is_none(), "{shown:?}");
	shown.value.clone()
}

fn values(library: &Library, entity: EntityId, field: &FieldName) -> Vec<Value> {
	shown(library, entity, field)
		.into_iter()
		.map(|(value, _)| value)
		.collect()
}

#[test]
fn a_migration_moves_values_to_the_new_shape_under_ids_derived_from_what_they_replace() {
	let mut rng = TestRng::new("migrations, moved");
	let (_, mut library) = library("migrations, moved", &mut rng);
	define(&mut library, &mut rng);
	let ada = person(&mut library, "Ada Lovelace", &mut rng);
	let old = shown(&library, ada, &FULL_NAME)[0].1;
	let personal = library.personal_space();

	// Nothing runs a migration that the library does not know.
	assert_eq!(
		library.pending_migrations(personal).expect("lists"),
		Vec::new()
	);
	library.set_migrations(vec![split_names()]);
	let pending = library.pending_migrations(personal).expect("lists");
	assert_eq!(pending.len(), 1);
	assert_eq!(pending[0].migration, split_name());
	assert_eq!((pending[0].entities, pending[0].statements), (1, 1));

	let migrated = library
		.migrate(personal, now(), &mut rng)
		.expect("migrates");
	assert_eq!(migrated, pending);
	assert_eq!(values(&library, ada, &FULL_NAME), Vec::new());
	assert_eq!(
		shown(&library, ada, &GIVEN),
		[(
			text("Ada"),
			migration::statement_id(personal, &split_name(), [old], 0)
		)]
	);
	assert_eq!(
		shown(&library, ada, &FAMILY),
		[(
			text("Lovelace"),
			migration::statement_id(personal, &split_name(), [old], 1)
		)]
	);
	assert_eq!(
		library.pending_migrations(personal).expect("lists"),
		Vec::new()
	);
	assert_eq!(
		library
			.migrate(personal, now(), &mut rng)
			.expect("migrates"),
		Vec::new()
	);
	// Each value holds the migration's note, which history shows.
	let history = library
		.history(personal, ada, Some(&FAMILY))
		.expect("reads")
		.expect("a history");
	assert_eq!(
		history.fields[0].values[0].migrated,
		Some((split_name(), vec![old]))
	);
}

#[test]
fn a_write_migrates_what_it_leaves_in_an_old_shape() {
	let mut rng = TestRng::new("migrations, after a write");
	let (_, mut library) = library("migrations, after a write", &mut rng);
	define(&mut library, &mut rng);
	library.set_migrations(vec![split_names()]);
	// As an app of an older version writes it.
	let grace = person(&mut library, "Grace Hopper", &mut rng);
	assert_eq!(values(&library, grace, &FULL_NAME), Vec::new());
	assert_eq!(values(&library, grace, &GIVEN), [text("Grace")]);
	assert_eq!(values(&library, grace, &FAMILY), [text("Hopper")]);
}

#[test]
fn a_migration_makes_an_entity_under_an_id_derived_from_the_one_it_came_from() {
	let mut rng = TestRng::new("migrations, an edition");
	let (_, mut library) = library("migrations, an edition", &mut rng);
	define(&mut library, &mut rng);
	let personal = library.personal_space();
	let book = library
		.create_entity(
			personal,
			&[BOOK],
			vec![(PUBLISHED, text("1843"))],
			now(),
			&mut rng,
		)
		.expect("creates");
	library.set_migrations(vec![editions()]);
	library
		.migrate(personal, now(), &mut rng)
		.expect("migrates");
	assert_eq!(values(&library, book, &PUBLISHED), Vec::new());
	let edition = migration::entity_id(
		personal,
		&"local.editions".parse().expect("a name"),
		book,
		"edition",
	);
	assert_eq!(values(&library, edition, &PUBLISHED), [text("1843")]);
	assert_eq!(
		values(&library, edition, &EDITION_OF),
		[Value::Reference(book)]
	);
	let view = library
		.entity(personal, edition, today().day)
		.expect("reads")
		.expect("the edition");
	assert_eq!(view.types, [EDITION]);
}

#[test]
fn a_migration_that_would_migrate_its_own_values_again_is_refused() {
	let mut rng = TestRng::new("migrations, faulty");
	let (_, mut library) = library("migrations, faulty", &mut rng);
	define(&mut library, &mut rng);
	let ada = person(&mut library, "Ada Lovelace", &mut rng);
	library.set_migrations(vec![faulty()]);
	let personal = library.personal_space();
	let refused = library.migrate(personal, now(), &mut rng).unwrap_err();
	assert!(
		matches!(&refused, NodeError::FaultyMigration { migration, .. } if migration.as_str() == "local.again"),
		"{refused:?}"
	);
	// A write is not refused for it: the migration is tried again at the next.
	library
		.edit_entity(
			personal,
			ada,
			vec![Edit::Set(FULL_NAME, vec![text("Ada King")])],
			&today(),
			now(),
			&mut rng,
		)
		.expect("edits");
	assert_eq!(values(&library, ada, &FULL_NAME), [text("Ada King")]);
}

#[test]
fn devices_that_migrate_at_once_write_one_statement() {
	let mut rng = TestRng::new("migrations, at once");
	let (_, mut laptop) = library("migrations, at once", &mut rng);
	define(&mut laptop, &mut rng);
	let ada = person(&mut laptop, "Ada Lovelace", &mut rng);
	let mut desktop = pair_device(&mut laptop, "migrations, at once", "desktop", &mut rng);
	let at = sync_rounds(&mut laptop, &mut desktop, now(), 1);
	let personal = laptop.personal_space();
	assert_eq!(values(&desktop, ada, &FULL_NAME), [text("Ada Lovelace")]);

	// Both migrate before either hears of the other's.
	laptop.set_migrations(vec![split_names()]);
	desktop.set_migrations(vec![split_names()]);
	laptop.migrate(personal, at, &mut rng).expect("migrates");
	desktop.migrate(personal, at, &mut rng).expect("migrates");
	sync_rounds(&mut laptop, &mut desktop, at, 2);
	for library in [&laptop, &desktop] {
		assert_eq!(values(library, ada, &GIVEN), [text("Ada")]);
		assert_eq!(values(library, ada, &FAMILY), [text("Lovelace")]);
		assert_eq!(values(library, ada, &FULL_NAME), Vec::new());
	}
	assert_eq!(shown(&laptop, ada, &GIVEN), shown(&desktop, ada, &GIVEN));
	assert_eq!(shown(&laptop, ada, &FAMILY), shown(&desktop, ada, &FAMILY));
}

/// After two revocations at once no key is safe, and the change that gives the space another
/// would migrate, as every write does, but with one that an ended device holds.
#[test]
fn a_migration_waits_for_a_key_that_no_ended_device_holds() {
	let mut rng = TestRng::new("migrations, two ends");
	let (_, mut laptop) = library("migrations, two ends", &mut rng);
	define(&mut laptop, &mut rng);
	let ada = person(&mut laptop, "Ada Lovelace", &mut rng);
	let mut pair = |device| pair_device(&mut laptop, "migrations, two ends", device, &mut rng);
	let [phone, tablet, mut desktop] = ["phone", "tablet", "desktop"].map(&mut pair);
	let at = sync_rounds(&mut laptop, &mut desktop, now(), 1);
	for (by, lost) in [(&mut laptop, &phone), (&mut desktop, &tablet)] {
		let lost = own_key(lost).id();
		let lost = (by.replicas().expect("lists").into_iter())
			.find(|replica| (replica.signing.as_ref()).is_some_and(|key| key.id() == lost))
			.expect("lists it")
			.id;
		by.revoke(&[lost], at, &mut rng).expect("revokes");
	}
	let personal = laptop.personal_space();
	let before = changes_of(&mut laptop, personal, at);
	laptop.set_migrations(vec![split_names()]);
	let at = sync_rounds(&mut laptop, &mut desktop, at, 1);
	assert_eq!(values(&laptop, ada, &GIVEN), [text("Ada")]);
	let held = changes_of(&mut laptop, personal, at);
	person(&mut laptop, "Grace", &mut rng);
	let holds = changes_of(&mut laptop, personal, at);
	let newest = (holds.iter().find(|(id, _)| !held.contains_key(*id)))
		.expect("it wrote it")
		.1
		.epoch();
	let migrated = keys_since(&before, &held, own_key(&laptop).id());
	assert_ne!(migrated.len(), 0);
	assert!(
		migrated.iter().all(|key| *key == newest),
		"{migrated:?}, not {newest}"
	);
}

#[test]
fn a_correction_made_while_another_device_migrated_follows_the_value() {
	let mut rng = TestRng::new("migrations, a correction");
	let (_, mut laptop) = library("migrations, a correction", &mut rng);
	define(&mut laptop, &mut rng);
	let grace = person(&mut laptop, "Grace Hoper", &mut rng);
	let mut desktop = pair_device(&mut laptop, "migrations, a correction", "desktop", &mut rng);
	let at = sync_rounds(&mut laptop, &mut desktop, now(), 1);
	let personal = laptop.personal_space();

	// The laptop migrates, while the desktop, with an older program, corrects the full name.
	laptop.set_migrations(vec![split_names()]);
	laptop.migrate(personal, at, &mut rng).expect("migrates");
	assert_eq!(values(&laptop, grace, &FAMILY), [text("Hoper")]);
	desktop
		.edit_entity(
			personal,
			grace,
			vec![Edit::Set(FULL_NAME, vec![text("Grace Hopper")])],
			&today(),
			at,
			&mut rng,
		)
		.expect("corrects");

	// The laptop migrates the correction as it receives it, in place of what it migrated:
	// one statement each, and no conflict.
	sync_rounds(&mut laptop, &mut desktop, at, 2);
	for library in [&laptop, &desktop] {
		assert_eq!(single(library, grace, &GIVEN), text("Grace"));
		assert_eq!(single(library, grace, &FAMILY), text("Hopper"));
		assert_eq!(values(library, grace, &FULL_NAME), Vec::new());
	}
}

#[test]
fn a_derived_id_taken_already_gives_way_to_a_random_one() {
	let mut rng = TestRng::new("migrations, planted");
	let (directory, mut library) = library("migrations, planted", &mut rng);
	define(&mut library, &mut rng);
	let ada = person(&mut library, "Ada Lovelace", &mut rng);
	let old = shown(&library, ada, &FULL_NAME)[0].1;
	let personal = library.personal_space();
	let given = migration::statement_id(personal, &split_name(), [old], 0);
	let family = migration::statement_id(personal, &split_name(), [old], 1);
	// A replica that may write retracts, in advance, the statement the migration will write.
	drop(library);
	let unlocker = nibkeep_node::Unlocker::Passphrase("correct horse");
	crate::common::forge(
		&directory,
		&unlocker,
		(
			personal,
			vec![nibkeep_model::Operation::retract(ada, [given])],
		),
		(None, now() + 1_000),
		&mut rng,
	);
	let mut library = Library::open(&directory, &unlocker).expect("opens");
	library.set_migrations(vec![split_names()]);
	library
		.migrate(personal, now() + 2_000, &mut rng)
		.expect("migrates");
	let shown_given = shown(&library, ada, &GIVEN);
	assert_eq!(shown_given.len(), 1);
	assert_eq!(shown_given[0].0, text("Ada"));
	assert_ne!(shown_given[0].1, given);
	assert_eq!(shown(&library, ada, &FAMILY), [(text("Lovelace"), family)]);
}

#[test]
fn a_purge_of_a_migrated_value_takes_what_it_was_moved_from() {
	let mut rng = TestRng::new("migrations, purged");
	let (_, mut library) = library("migrations, purged", &mut rng);
	define(&mut library, &mut rng);
	library.set_migrations(vec![split_names()]);
	let ada = person(&mut library, "Ada Lovelace", &mut rng);
	let personal = library.personal_space();
	let history = |library: &Library, field: &FieldName| {
		library
			.history(personal, ada, Some(field))
			.expect("reads")
			.map(|history| history.fields.len())
	};
	assert_eq!(history(&library, &FULL_NAME), Some(1));
	let purge = library
		.purge(
			personal,
			ada,
			&FAMILY,
			Some(&text("Lovelace")),
			now() + 1_000,
			&mut rng,
		)
		.expect("purges");
	assert_eq!(purge.statements.len(), 2);
	assert_eq!(values(&library, ada, &FAMILY), Vec::new());
	assert_eq!(history(&library, &FULL_NAME), Some(0));
	// The given name came from the same full name, and stays.
	assert_eq!(values(&library, ada, &GIVEN), [text("Ada")]);
}

/// Moves a login's password, secret in both shapes, to the field of its newer shape; or,
/// with `to`, to another field.
fn passwords(to: &FieldName) -> Migration {
	fn to_password(migrating: &Migrating<'_>) -> Vec<Write> {
		migrating
			.of_field(&OLD_PASSWORD)
			.map(|statement| Write::new(PASSWORD, statement.value.clone(), [statement.id]))
			.collect()
	}
	fn to_hint(migrating: &Migrating<'_>) -> Vec<Write> {
		migrating
			.of_field(&OLD_PASSWORD)
			.map(|statement| Write::new(HINT, statement.value.clone(), [statement.id]))
			.collect()
	}
	let (name, run): (&str, fn(&Migrating<'_>) -> Vec<Write>) = if *to == HINT {
		("local.to-hint", to_hint)
	} else {
		("local.to-password", to_password)
	};
	Migration {
		name: name.parse().expect("a name"),
		of_types: vec![LOGIN],
		replaces: vec![OLD_PASSWORD],
		reads: Vec::new(),
		run,
	}
}

#[test]
fn a_migration_of_secret_fields_waits_for_the_secrets_and_keeps_its_values_sealed() {
	let mut rng = TestRng::new("migrations, secret");
	let (_, mut library) = library("migrations, secret", &mut rng);
	let personal = library.personal_space();
	let secret = || FieldDef::new(ValueKind::Text).secret();
	let login = TypeDef::new(LOGIN, 1)
		.with_field(OLD_PASSWORD, secret())
		.with_field(PASSWORD, secret())
		.with_field(HINT, FieldDef::new(ValueKind::Text));
	library
		.define_type(personal, &login, now(), &mut rng)
		.expect("defines");
	let protection =
		NewProtection::Passphrase("tr0ub4dor", PassphraseParams::new(64, 1, 1).expect("valid"));
	library
		.set_up_secrets(&protection, now(), &mut rng)
		.expect("sets up the secrets");
	let mail = library
		.create_entity(
			personal,
			&[LOGIN],
			vec![(OLD_PASSWORD, text("hunter2"))],
			now(),
			&mut rng,
		)
		.expect("creates");

	// A migration that would write the secret to a field this space does not hold secret is
	// refused, and moves nothing.
	library.set_migrations(vec![passwords(&HINT)]);
	assert!(matches!(
		library.migrate(personal, now() + 500, &mut rng),
		Err(NodeError::FaultyMigration { .. })
	));
	assert_eq!(values(&library, mail, &HINT), Vec::new());

	// Locked, the device cannot read what it would move, so it waits: a write leaves the
	// value as it was, and nothing is pending.
	library.set_migrations(vec![passwords(&PASSWORD)]);
	library.lock_secrets();
	library
		.edit_entity(
			personal,
			mail,
			vec![Edit::Set(HINT, vec![text("pets")])],
			&today(),
			now() + 1_000,
			&mut rng,
		)
		.expect("edits");
	assert_eq!(
		library.pending_migrations(personal).expect("lists").len(),
		0
	);
	library
		.unlock_secrets(&Unlocker::Passphrase("tr0ub4dor"))
		.expect("unlocks");
	assert_eq!(values(&library, mail, &PASSWORD), Vec::new());
	assert_eq!(values(&library, mail, &OLD_PASSWORD), [text("hunter2")]);

	// Unlocked, the next write moves it, and it stays secret.
	library
		.edit_entity(
			personal,
			mail,
			vec![Edit::Set(HINT, vec![text("cats")])],
			&today(),
			now() + 2_000,
			&mut rng,
		)
		.expect("edits");
	assert_eq!(values(&library, mail, &PASSWORD), [text("hunter2")]);
	assert_eq!(values(&library, mail, &OLD_PASSWORD), Vec::new());
	library.lock_secrets();
	assert_eq!(values(&library, mail, &PASSWORD), Vec::new());
}
