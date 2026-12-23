//! The standard vocabulary: names under `std.`, links that follow the rules, and types that
//! a space can install as they are.

use nibkeep_model::{FieldName, Multiplicity, Types, ValueKind, fields};
use nibkeep_testkit::TestRng;

/// The types that NibKeep defines in code, as a library knows them.
fn code_types() -> Types {
	let mut types = Types::new();
	for definition in nibkeep_governance::types() {
		types.add(definition);
	}
	types
}

#[test]
fn every_name_is_standard_but_the_name_of_entities() {
	for definition in nibkeep_std::types() {
		assert!(definition.name().as_str().starts_with("std."));
		for (name, field) in definition.fields() {
			assert!(
				name.as_str().starts_with("std.") || *name == fields::NAME,
				"{name}"
			);
			if let Some(reverse) = field.reverse() {
				assert!(reverse.as_str().starts_with("std."), "{reverse}");
			}
		}
	}
}

#[test]
fn only_links_have_reverse_names_or_stand_for_what_they_refer_to() {
	for definition in nibkeep_std::types() {
		for (name, field) in definition.fields() {
			if field.reverse().is_some()
				|| field.is_stands_for()
				|| field.is_search_through()
				|| field.is_role()
			{
				assert_eq!(field.kind(), ValueKind::Reference, "{name}");
			}
			// A link that is not a role names its other end; a role is shown with its
			// relationship instead.
			if field.kind() == ValueKind::Reference && !field.is_role() {
				assert!(field.reverse().is_some(), "{name} has no reverse name");
			}
		}
	}
	let standing: Vec<String> = nibkeep_std::types()
		.iter()
		.flat_map(nibkeep_model::TypeDef::fields)
		.filter(|(_, field)| field.is_stands_for())
		.map(|(name, _)| name.to_string())
		.collect();
	assert_eq!(standing, ["std.used-by"]);
	// A search for a person finds what they wrote or translated.
	let searched: Vec<String> = nibkeep_std::types()
		.iter()
		.flat_map(nibkeep_model::TypeDef::fields)
		.filter(|(_, field)| field.is_search_through())
		.map(|(name, _)| name.to_string())
		.collect::<std::collections::BTreeSet<_>>()
		.into_iter()
		.collect();
	assert_eq!(
		searched,
		[
			"std.also-in",
			"std.author",
			"std.in-folder",
			"std.parent-folder",
			"std.translator"
		]
	);
}

#[test]
fn a_space_installs_the_types_as_they_are() {
	let mut rng = TestRng::new("installs");
	let types = code_types();
	for definition in nibkeep_std::types() {
		assert_eq!(types.check(&definition), Ok(()), "{}", definition.name());
		let operations = types.define(&definition, &mut rng);
		assert!(operations.len() > 1, "{}", definition.name());
	}
	// A field that several types list is defined alike by each.
	let mut combined = code_types();
	for definition in nibkeep_std::types() {
		combined.add(definition);
	}
	for definition in nibkeep_std::types() {
		for (name, field) in definition.fields() {
			assert_eq!(combined.field(name).as_ref(), Some(field), "{name}");
		}
	}
}

#[test]
fn every_type_and_field_has_a_label_in_english() {
	let english = nibkeep_model::Tag::parse("en").expect("a tag");
	for definition in nibkeep_std::types() {
		assert!(
			definition.labels().get(Some(&english)).is_some(),
			"{} has no label",
			definition.name()
		);
		for (name, field) in definition.fields() {
			assert!(
				field.labels().get(Some(&english)).is_some(),
				"{name} has no label"
			);
		}
	}
	// The name of entities is NibKeep's own, and labelled by NibKeep.
	let name = code_types().field(&fields::NAME).expect("defined");
	assert_eq!(name.labels().get(Some(&english)), Some("Name"));
}

#[test]
fn a_login_keeps_what_signs_in_secret_and_what_finds_it_searchable() {
	let login = nibkeep_std::types()
		.into_iter()
		.find(|definition| *definition.name() == nibkeep_std::LOGIN)
		.expect("a login type");
	let field = |name| login.field(&name).cloned().expect("listed");
	for secret in [
		nibkeep_std::PASSWORD,
		nibkeep_std::ONE_TIME_CODE,
		nibkeep_std::RECOVERY_CODE,
		nibkeep_std::SECRET_NOTES,
	] {
		assert!(field(secret.clone()).is_secret(), "{secret}");
	}
	for searchable in [
		fields::NAME,
		nibkeep_std::WEBSITE,
		nibkeep_std::USERNAME,
		nibkeep_std::USER_ID,
		nibkeep_std::EMAIL,
		nibkeep_std::PHONE,
	] {
		assert!(!field(searchable.clone()).is_secret(), "{searchable}");
		// Each but the name is a code, found whole.
		assert_eq!(
			field(searchable.clone()).is_code(),
			searchable != fields::NAME,
			"{searchable}"
		);
	}
	assert!(field(nibkeep_std::WEBSITE).is_code());
	assert_eq!(
		field(nibkeep_std::WEBSITE).multiplicity(),
		nibkeep_model::Multiplicity::Many
	);
	assert!(field(nibkeep_std::USERNAME).is_code());
	// A password has one value: two set at once compete until a person chooses.
	assert_eq!(
		field(nibkeep_std::PASSWORD).multiplicity(),
		nibkeep_model::Multiplicity::One
	);
	// Nothing else in the vocabulary is secret.
	let secret: Vec<String> = nibkeep_std::types()
		.iter()
		.flat_map(nibkeep_model::TypeDef::fields)
		.filter(|(_, field)| field.is_secret())
		.map(|(name, _)| name.to_string())
		.collect::<std::collections::BTreeSet<_>>()
		.into_iter()
		.collect();
	assert_eq!(
		secret,
		[
			"std.card-number",
			"std.one-time-code",
			"std.password",
			"std.pin",
			"std.recovery-code",
			"std.secret-content",
			"std.secret-notes",
			"std.security-code"
		]
	);
}

#[test]
fn a_payment_card_keeps_what_pays_secret_and_its_month_as_a_date() {
	let types = nibkeep_std::types();
	let card = types
		.iter()
		.find(|definition| *definition.name() == nibkeep_std::PAYMENT_CARD)
		.expect("a type of payment cards");
	let field = |name| card.field(&name).cloned().expect("listed");
	for secret in [
		nibkeep_std::CARD_NUMBER,
		nibkeep_std::SECURITY_CODE,
		nibkeep_std::PIN,
	] {
		assert!(field(secret.clone()).is_secret(), "{secret}");
		assert!(field(secret.clone()).is_code(), "{secret}");
	}
	assert!(!field(nibkeep_std::CARDHOLDER).is_secret());
	assert_eq!(field(nibkeep_std::VALID_UNTIL).kind(), ValueKind::Date);
}

#[test]
fn a_wi_fi_network_keeps_its_password_secret_and_its_name_searchable() {
	let types = nibkeep_std::types();
	let network = types
		.iter()
		.find(|definition| *definition.name() == nibkeep_std::WIFI_NETWORK)
		.expect("a type of Wi-Fi networks");
	let field = |name| network.field(&name).cloned().expect("listed");
	assert!(field(nibkeep_std::PASSWORD).is_secret());
	assert!(field(nibkeep_std::PASSWORD).is_code());
	assert!(!field(nibkeep_std::NETWORK_NAME).is_secret());
	assert!(field(nibkeep_std::NETWORK_NAME).is_code());
	// Notes and an address are text in the open, wherever they are listed.
	for listing in [
		nibkeep_std::LOGIN,
		nibkeep_std::PAYMENT_CARD,
		nibkeep_std::WIFI_NETWORK,
	] {
		let definition = types
			.iter()
			.find(|definition| *definition.name() == listing)
			.expect("listed");
		let notes = definition.field(&nibkeep_std::NOTES).expect("notes");
		assert!(!notes.is_secret(), "{listing}");
		assert_eq!(notes.kind(), ValueKind::Text);
		if listing != nibkeep_std::WIFI_NETWORK {
			let address = definition.field(&nibkeep_std::ADDRESS).expect("an address");
			assert!(!address.is_secret(), "{listing}");
			assert_eq!(address.kind(), ValueKind::Text);
		}
	}
}

#[test]
fn an_imported_record_keeps_its_ids_and_the_fields_its_import_wrote_in_order_as_codes() {
	let types = nibkeep_std::types();
	let imported = types
		.iter()
		.find(|definition| *definition.name() == nibkeep_std::IMPORTED)
		.expect("a type of imported records");
	assert_eq!(imported.version(), 3);
	for name in [
		nibkeep_std::IMPORTED_BY,
		nibkeep_std::IMPORTED_ID,
		nibkeep_std::IMPORTED_FIELDS,
		nibkeep_std::IMPORTED_ORDER,
	] {
		let field = imported.field(&name).expect("listed");
		assert!(field.is_code() && !field.is_secret(), "{name}");
	}
	assert_eq!(
		imported
			.field(&nibkeep_std::IMPORTED_FIELDS)
			.expect("listed")
			.multiplicity(),
		nibkeep_model::Multiplicity::Many
	);
	assert_eq!(
		imported
			.field(&nibkeep_std::IMPORTED_ORDER)
			.expect("listed")
			.multiplicity(),
		nibkeep_model::Multiplicity::One
	);
}

#[test]
fn a_secret_file_keeps_its_content_secret_and_what_finds_it_searchable() {
	let types = nibkeep_std::types();
	let secret_file = types
		.iter()
		.find(|definition| *definition.name() == nibkeep_std::SECRET_FILE)
		.expect("a type of secret files");
	let field = |name| secret_file.field(&name).cloned().expect("listed");
	let content = field(nibkeep_std::SECRET_CONTENT);
	assert!(content.is_secret());
	assert_eq!(content.kind(), ValueKind::Blob);
	assert_eq!(content.multiplicity(), nibkeep_model::Multiplicity::One);
	for searchable in [fields::NAME, nibkeep_std::MEDIA_TYPE, nibkeep_std::SIZE] {
		assert!(!field(searchable.clone()).is_secret(), "{searchable}");
	}
	let attached = field(nibkeep_std::ATTACHED_TO);
	assert_eq!(attached.kind(), ValueKind::Reference);
	assert_eq!(attached.multiplicity(), nibkeep_model::Multiplicity::Many);
	assert_eq!(
		attached.reverse().map(FieldName::as_str),
		Some("std.attachments")
	);
	// A search for a record does not find what is attached to it.
	assert!(!attached.is_search_through());
	// A secret file is no file: storage policies, origins and checkouts are not for it.
	assert!(secret_file.field(&nibkeep_std::CONTENT).is_none());
}

#[test]
fn only_the_content_of_a_secret_file_in_a_folder_is_secret() {
	let types = nibkeep_std::types();
	let secret_file = types
		.iter()
		.find(|definition| *definition.name() == nibkeep_std::SECRET_FILE)
		.expect("a type of secret files");
	let field = |name| secret_file.field(&name).cloned().expect("listed");
	assert_eq!(field(nibkeep_std::EXECUTABLE).kind(), ValueKind::Boolean);
	for open in [
		fields::NAME,
		nibkeep_std::PARENT_FOLDER,
		nibkeep_std::SIZE,
		nibkeep_std::EXECUTABLE,
	] {
		assert!(!field(open.clone()).is_secret(), "{open}");
	}
	assert!(field(nibkeep_std::SECRET_CONTENT).is_secret());
}

#[test]
fn folders_hold_entities_and_other_folders() {
	let types = nibkeep_std::types();
	let of = |name| {
		types
			.iter()
			.find(|definition| *definition.name() == name)
			.expect("defined")
	};
	let holds = |holder: &nibkeep_model::TypeName, field, multiplicity| {
		let in_folder = of(holder.clone()).field(&field).expect("in folders");
		assert_eq!(in_folder.kind(), ValueKind::Reference);
		assert_eq!(in_folder.multiplicity(), multiplicity);
		// A search for a folder finds what is in it.
		assert!(in_folder.is_search_through());
	};
	holds(
		&nibkeep_std::LOGIN,
		nibkeep_std::IN_FOLDER,
		Multiplicity::Many,
	);
	// What has a home is in one folder, and others may show it too: of the types that the
	// migrations cover, each names both, and none a shape that they replace.
	for migration in nibkeep_std::migrations() {
		for holder in &migration.of_types {
			holds(
				holder,
				nibkeep_std::PARENT_FOLDER,
				Multiplicity::LastWriterWins,
			);
			holds(holder, nibkeep_std::ALSO_IN, Multiplicity::Many);
			for replaced in &migration.replaces {
				assert!(of(holder.clone()).field(replaced).is_none(), "{holder}");
			}
		}
	}
	let folder = of(nibkeep_std::FOLDER);
	assert!(folder.field(&fields::NAME).is_some());
	assert!(folder.field(&nibkeep_std::DESCRIPTION).is_some());
}

#[test]
fn a_path_in_a_tree_names_the_folders_that_something_can_be_in() {
	let split = nibkeep_std::split_tree_path;
	assert_eq!(split("a.md"), (vec![], "a.md"));
	assert_eq!(split("a/b/c.md"), (vec!["a", "a/b"], "c.md"));
	// A path that no folder can hold names none.
	for path in ["/a.md", "a//a.md", "../a.md", "a/./a.md", "a\0/a.md"] {
		assert_eq!(split(path), (vec![], "a.md"), "{path:?}");
	}
	assert_eq!(split(".."), (vec![], ".."));
	let deep = |folders: usize| format!("{}a.md", "a/".repeat(folders));
	assert_eq!(split(&deep(255)).0.len(), 255);
	assert_eq!(split(&deep(256)), (vec![], "a.md"));
}

#[test]
fn files_and_links_have_versions_and_commits_have_messages() {
	let types = nibkeep_std::types();
	let of = |name| {
		types
			.iter()
			.find(|definition| *definition.name() == name)
			.expect("defined")
	};
	assert!(of(nibkeep_std::TREE).field(&fields::NAME).is_some());
	let file = of(nibkeep_std::FILE);
	let link = of(nibkeep_std::SYMBOLIC_LINK);
	assert_eq!(
		file.field(&nibkeep_std::EXECUTABLE)
			.map(nibkeep_model::FieldDef::kind),
		Some(ValueKind::Boolean)
	);
	assert!(
		link.field(&nibkeep_std::LINK_TARGET)
			.is_some_and(nibkeep_model::FieldDef::is_code)
	);
	assert!(link.field(&nibkeep_std::CONTENT).is_none());
	// A root says where the tree's folder is on a device.
	let root = of(nibkeep_std::TREE_ROOT);
	for (field, reverse) in [
		(nibkeep_std::ROOT_OF, "std.roots"),
		(nibkeep_std::ON_DEVICE, "std.roots-here"),
	] {
		let link = root.field(&field).expect("a link");
		assert_eq!(link.reverse().map(FieldName::as_str), Some(reverse));
	}
	assert!(
		root.field(&nibkeep_std::PATH)
			.is_some_and(nibkeep_model::FieldDef::is_code)
	);
	// A revision's message is text, which a search finds; nothing of a tree is secret.
	let revision = of(nibkeep_std::REVISION);
	let message = revision.field(&nibkeep_std::MESSAGE).expect("a message");
	assert_eq!(message.kind(), ValueKind::Text);
	assert!(!message.is_code());
	assert_eq!(
		revision
			.field(&nibkeep_std::PARTS)
			.map(nibkeep_model::FieldDef::kind),
		Some(ValueKind::Integer)
	);
	for tree_type in [
		nibkeep_std::TREE,
		nibkeep_std::TREE_ROOT,
		nibkeep_std::REVISION,
	] {
		assert!(of(tree_type).fields().all(|(_, field)| !field.is_secret()));
	}
}

/// People are the standard vocabulary's, whose type NibKeep names for each user.
#[test]
fn nibkeep_names_people_by_the_vocabularys_type() {
	assert_eq!(nibkeep_governance::PERSON, nibkeep_std::PERSON);
	assert!(
		nibkeep_std::types()
			.iter()
			.any(|definition| *definition.name() == nibkeep_std::PERSON)
	);
}
