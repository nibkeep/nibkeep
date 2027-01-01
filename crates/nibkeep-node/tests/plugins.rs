//! Plugins' packages and approvals. A package reads back as it was signed, by its author's
//! key, and is refused if anything in it changed, if it says what this version does not know,
//! or if a field holds what it may not. An approval pins a package; it runs on the device that
//! made it, and elsewhere only in an app that receives plugins there.

use std::collections::BTreeMap;

use nibkeep_base::Hash;
use nibkeep_base::cbor::{self, Map, MapKey, ToCbor, Value};
use nibkeep_crypto::{SigningKey, VerifyingKey};
use nibkeep_node::plugins::{
	AuthorKey, Capabilities, MAX_PACKAGE, Manifest, Package, PackageError,
};
use nibkeep_node::{Edit, ExportKind, NodeError, PairingCode, PluginApproval};
use nibkeep_testkit::TestRng;
use serde_json::{Value as Json, json};

use crate::common::{
	contents_with_length, library, now, pair_ai_agent_named, pair_device, sync_rounds, today,
};

/// A manifest that asks for a little of everything.
fn manifest() -> Manifest {
	Manifest {
		id: "board-games".to_owned(),
		name: "Board games".to_owned(),
		version: "1.0.2".to_owned(),
		app: "org.example.lists".to_owned(),
		extension_points: vec!["command".to_owned(), "view".to_owned()],
		capabilities: Capabilities {
			read: vec!["std.person".to_owned(), "x.board-game".to_owned()],
			write: vec!["x.board-game".to_owned()],
			network: vec!["boardgames.example.com".to_owned()],
			background: false,
			window: vec!["sidebar".to_owned()],
			secrets: false,
			app: Vec::new(),
		},
	}
}

/// What a WebAssembly component begins with, and a little more.
const COMPONENT: &[u8] = b"\0asm\x0d\0\x01\0 and the rest of a component";

fn files() -> BTreeMap<String, Vec<u8>> {
	BTreeMap::from([("icons/board.svg".to_owned(), b"<svg/>".to_vec())])
}

fn key(seed: u8) -> SigningKey {
	SigningKey::from_bytes(&[seed; 32])
}

/// The decoded package, to change and sign again by hand.
fn decoded(bytes: &[u8]) -> Vec<Value> {
	let Value::Array(items) = cbor::decode(bytes).expect("canonical") else {
		panic!("an array");
	};
	items
}

/// A package of `contents` as `key` would sign it, whatever the contents hold.
fn signed(contents: Value, key: &SigningKey) -> Vec<u8> {
	let digest = Hash::of(&cbor::encode(&contents));
	let signature = key.sign("nibkeep plugin package", digest.digest());
	cbor::encode(&Value::Array(vec![
		2u64.to_cbor(),
		contents,
		key.verifying_key().to_cbor(),
		signature.to_cbor(),
	]))
}

/// `contents` with `change` made to the map at `path`.
fn with_map(contents: Value, path: &[&str], change: impl FnOnce(&mut Map)) -> Value {
	let Value::Map(mut map) = contents else {
		panic!("a map");
	};
	match path.split_first() {
		None => change(&mut map),
		Some((first, rest)) => {
			let inner = map.remove(&MapKey::from(*first)).expect("the key");
			map.insert(*first, with_map(inner, rest, change));
		}
	}
	Value::Map(map)
}

#[test]
fn plugins_package_reads_back_as_its_author_signed_it() {
	let bytes = Package::sign(&manifest(), COMPONENT, &files(), &key(1)).expect("signed");
	let package = Package::read(&bytes).expect("read");
	assert_eq!(package.manifest, manifest());
	assert_eq!(package.component, COMPONENT);
	assert_eq!(package.files, files());
	assert_eq!(package.author, key(1).verifying_key());
	assert_eq!(package.hash, Hash::of(&bytes));
	// One manifest has one encoding, so signing it again gives the same package.
	let again = Package::sign(&manifest(), COMPONENT, &files(), &key(1)).expect("signed");
	assert_eq!(again, bytes);
}

#[test]
fn plugins_package_changed_anywhere_is_refused() {
	let bytes = Package::sign(&manifest(), COMPONENT, &files(), &key(1)).expect("signed");
	for index in [10, bytes.len() / 2, bytes.len() - 70, bytes.len() - 1] {
		let mut changed = bytes.clone();
		changed[index] ^= 1;
		assert!(Package::read(&changed).is_err(), "byte {index}");
	}
}

#[test]
fn plugins_package_signed_by_another_key_than_it_names_is_refused() {
	let bytes = Package::sign(&manifest(), COMPONENT, &files(), &key(1)).expect("signed");
	let mut items = decoded(&bytes);
	items[2] = key(2).verifying_key().to_cbor();
	let swapped = cbor::encode(&Value::Array(items));
	assert_eq!(Package::read(&swapped).err(), Some(PackageError::Signature));
}

#[test]
fn plugins_package_of_another_version_is_refused() {
	let bytes = Package::sign(&manifest(), COMPONENT, &files(), &key(1)).expect("signed");
	// Version 1, whose authors' keys were Ed25519's alone, and a later one.
	for version in [1u64, 3] {
		let mut items = decoded(&bytes);
		items[0] = version.to_cbor();
		let other = cbor::encode(&Value::Array(items));
		assert_eq!(Package::read(&other).err(), Some(PackageError::Version));
	}
}

#[test]
fn plugins_package_that_says_what_this_version_does_not_know_is_refused() {
	let bytes = Package::sign(&manifest(), COMPONENT, &files(), &key(1)).expect("signed");
	let contents = decoded(&bytes).swap_remove(1);
	let unknown = [
		with_map(contents.clone(), &[], |map| {
			map.insert("hooks", Value::Array(Vec::new()));
		}),
		with_map(contents.clone(), &["manifest"], |map| {
			map.insert("homepage", "https://example.com");
		}),
		with_map(contents.clone(), &["manifest", "capabilities"], |map| {
			map.insert("camera", true);
		}),
		with_map(contents, &["manifest", "capabilities"], |map| {
			map.remove(&MapKey::from("secrets"));
		}),
	];
	for contents in unknown {
		let package = signed(contents, &key(1));
		assert!(
			matches!(Package::read(&package), Err(PackageError::Shape(_))),
			"{:?}",
			Package::read(&package)
		);
	}
}

/// A change to a manifest.
type Change = fn(&mut Manifest);

#[test]
fn plugins_package_whose_fields_hold_what_they_may_not_is_refused() {
	let cases: [(&str, Change); 7] = [
		("manifest.id", |m| m.id = "Board Games".to_owned()),
		("manifest.id", |m| m.id = String::new()),
		("manifest.name", |m| m.name = "Board\ngames".to_owned()),
		("manifest.app", |m| m.app = "org/example".to_owned()),
		("capabilities.read", |m| {
			m.capabilities.read = vec!["x.b".to_owned(), "x.a".to_owned()];
		}),
		("capabilities.write", |m| {
			m.capabilities.write = vec!["x.a".to_owned(), "x.a".to_owned()];
		}),
		("capabilities.network", |m| {
			m.capabilities.network = vec!["Example.com".to_owned()];
		}),
	];
	for (field, change) in cases {
		let mut manifest = manifest();
		change(&mut manifest);
		let signed = Package::sign(&manifest, COMPONENT, &files(), &key(1));
		assert!(
			matches!(&signed, Err(PackageError::Invalid { field: refused, .. }) if refused == field),
			"{field}: {signed:?}"
		);
	}
	// Signed by hand all the same, such a manifest is refused as it is read.
	let contents = with_map(
		decoded(&Package::sign(&manifest(), COMPONENT, &files(), &key(1)).expect("signed"))
			.swap_remove(1),
		&["manifest"],
		|map| {
			map.insert("id", "Board Games");
		},
	);
	let read = Package::read(&signed_contents(contents));
	assert!(
		matches!(&read, Err(PackageError::Invalid { field, .. }) if field == "manifest.id"),
		"{read:?}"
	);
	for path in ["", "/etc/passwd", "../up", "a//b", "a/./b", "c:\\x"] {
		let files = BTreeMap::from([(path.to_owned(), Vec::new())]);
		let signed = Package::sign(&manifest(), COMPONENT, &files, &key(1));
		assert!(
			matches!(signed, Err(PackageError::Invalid { .. })),
			"{path:?}: {signed:?}"
		);
		let contents = with_map(
			decoded(
				&Package::sign(&manifest(), COMPONENT, &BTreeMap::new(), &key(1)).expect("signed"),
			)
			.swap_remove(1),
			&["files"],
			|map| {
				map.insert(path, Value::Bytes(Vec::new()));
			},
		);
		let read = Package::read(&signed_contents(contents));
		assert!(
			matches!(read, Err(PackageError::Invalid { .. })),
			"{path:?}: {read:?}"
		);
	}
}

fn signed_contents(contents: Value) -> Vec<u8> {
	signed(contents, &key(1))
}

#[test]
fn plugins_package_too_large_is_refused() {
	let mut component = COMPONENT.to_vec();
	component.resize(MAX_PACKAGE, 0);
	let signed = Package::sign(&manifest(), &component, &BTreeMap::new(), &key(1));
	assert_eq!(signed.err(), Some(PackageError::TooLarge));
	assert_eq!(
		Package::read(&vec![0; MAX_PACKAGE + 1]).err(),
		Some(PackageError::TooLarge)
	);
}

#[test]
fn plugins_package_capabilities_within_what_was_granted() {
	let granted = manifest().capabilities;
	assert!(granted.within(&granted));
	assert!(Capabilities::default().within(&granted));
	let more = [
		Capabilities {
			read: vec!["std.book".to_owned()],
			..Capabilities::default()
		},
		Capabilities {
			network: vec!["elsewhere.example.com".to_owned()],
			..Capabilities::default()
		},
		Capabilities {
			background: true,
			..Capabilities::default()
		},
		Capabilities {
			secrets: true,
			..Capabilities::default()
		},
		Capabilities {
			app: vec!["share".to_owned()],
			..Capabilities::default()
		},
	];
	for asked in more {
		assert!(!asked.within(&granted), "{asked:?}");
	}
	assert_eq!(manifest().capabilities.describe().len(), 5);
	assert_eq!(
		Capabilities::default().describe(),
		["nothing beyond what every plugin may do"]
	);
}

#[test]
fn plugins_package_an_authors_key_file_reads_back() {
	let key = AuthorKey::generate(&mut TestRng::new("an author's key"));
	let text = key.to_file_text();
	let read = AuthorKey::from_file_text(&text).expect("read back");
	assert_eq!(read.verifying_key(), key.verifying_key());
	let verifying: VerifyingKey = read.verifying_key();
	assert!(
		!text.contains(&verifying.to_text()),
		"the file holds the secret key, not the public one"
	);
	for garbage in [
		"",
		"nibkeep plugin author key 1\n",
		"nibkeep plugin author key 2\nAAAA\n",
		"hello\nworld\n",
	] {
		assert!(AuthorKey::from_file_text(garbage).is_none(), "{garbage:?}");
	}
	let trailing = format!("{}more\n", text.as_str());
	assert!(AuthorKey::from_file_text(&trailing).is_none());
}

#[test]
fn plugins_package_whose_component_is_none_is_refused() {
	let signed = Package::sign(&manifest(), b"not a component", &files(), &key(1));
	assert_eq!(signed.err(), Some(PackageError::Component));
	// A module, not a component.
	let signed = Package::sign(&manifest(), b"\0asm\x01\0\0\0", &files(), &key(1));
	assert_eq!(signed.err(), Some(PackageError::Component));
}

/// The package of `manifest`'s plugin, signed by the author `seed`.
fn package_of(manifest: &Manifest, seed: u8) -> Vec<u8> {
	Package::sign(manifest, COMPONENT, &files(), &key(seed)).expect("signed")
}

/// The manifest, at another version, asking for what `change` makes of its capabilities.
fn version(number: &str, change: impl FnOnce(&mut Capabilities)) -> Manifest {
	let mut manifest = manifest();
	number.clone_into(&mut manifest.version);
	change(&mut manifest.capabilities);
	manifest
}

const APP: &str = "org.example.lists";

/// No approvals.
const NONE: [PluginApproval; 0] = [];

#[test]
fn plugins_an_approval_pins_a_package_and_runs_where_it_was_made() {
	let mut rng = TestRng::new("plugins approve");
	let (_, mut laptop) = library("plugins approve", &mut rng);
	let personal = laptop.default_space();
	let package = package_of(&manifest(), 1);
	let approval = laptop
		.approve_plugin(&package, &[personal], now(), &mut rng)
		.expect("approved");
	assert_eq!(approval.app, APP);
	assert_eq!(approval.plugin, "board-games");
	assert_eq!(approval.author, key(1).verifying_key());
	assert_eq!(approval.name, "Board games");
	assert_eq!(approval.version, "1.0.2");
	assert_eq!(approval.package, Hash::of(&package));
	assert_eq!(approval.spaces, [personal]);
	assert!(approval.here && !approval.by_ai_agent);
	let types = [nibkeep_std::PLUGIN_APPROVAL];
	assert_eq!(contents_with_length(&laptop, &types), 1);
	assert_eq!(
		laptop.plugin_approvals(None).expect("lists"),
		std::slice::from_ref(&approval)
	);
	assert_eq!(
		laptop
			.plugin_approvals(Some("org.example.notes"))
			.expect("lists"),
		NONE
	);
	// Approved here, it runs here, whether or not the app receives plugins.
	for receives in [false, true] {
		let running = laptop.plugins_to_run(APP, receives).expect("lists");
		assert_eq!(running.len(), 1);
		assert_eq!(running[0].0, approval);
		assert_eq!(running[0].1.manifest, manifest());
		assert_eq!(running[0].1.component, COMPONENT);
	}
	assert!(
		laptop
			.plugins_to_run("org.example.notes", true)
			.expect("lists")
			.is_empty()
	);
}

#[test]
fn plugins_an_update_pins_the_new_package_in_the_same_approval() {
	let mut rng = TestRng::new("plugins update");
	let (_, mut laptop) = library("plugins update", &mut rng);
	let personal = laptop.default_space();
	let first = laptop
		.approve_plugin(&package_of(&manifest(), 1), &[personal], now(), &mut rng)
		.expect("approved");
	let update = package_of(&version("1.1.0", |asked| asked.network.clear()), 1);
	let read = Package::read(&update).expect("reads");
	assert_eq!(
		laptop.plugin_approval_of(&read).expect("reads"),
		Some(first.clone())
	);
	let second = laptop
		.approve_plugin(&update, &[personal], now() + 1_000, &mut rng)
		.expect("approved");
	assert_eq!(second.entity, first.entity);
	assert_eq!(second.version, "1.1.0");
	assert_eq!(second.package, Hash::of(&update));
	let approvals = laptop.plugin_approvals(None).expect("lists");
	assert_eq!(approvals, [second]);
	// Another author's plugin of the same ID is another plugin.
	let other = laptop
		.approve_plugin(&package_of(&manifest(), 2), &[], now() + 2_000, &mut rng)
		.expect("approved");
	assert_ne!(other.entity, first.entity);
	assert_eq!(laptop.plugin_approvals(None).expect("lists").len(), 2);
}

#[test]
fn plugins_a_revoked_approval_runs_nowhere_even_brought_back() {
	let mut rng = TestRng::new("plugins revoke");
	let (_, mut laptop) = library("plugins revoke", &mut rng);
	let approval = laptop
		.approve_plugin(&package_of(&manifest(), 1), &[], now(), &mut rng)
		.expect("approved");
	laptop
		.revoke_plugin(approval.entity, now() + 1_000, &mut rng)
		.expect("revoked");
	assert_eq!(laptop.plugin_approvals(None).expect("lists"), NONE);
	assert!(laptop.plugins_to_run(APP, true).expect("lists").is_empty());
	// Brought back, as any device may bring back what was deleted, it pins no package.
	let personal = laptop.default_space();
	laptop
		.edit_entity(
			personal,
			approval.entity,
			vec![Edit::Restore],
			&today(),
			now() + 2_000,
			&mut rng,
		)
		.expect("restored");
	assert_eq!(laptop.plugin_approvals(None).expect("lists"), NONE);
	assert!(laptop.plugins_to_run(APP, true).expect("lists").is_empty());
	// Deleted as any entity is, then brought back, it stays revoked; approved again, it is
	// a new approval.
	let deleted = laptop
		.approve_plugin(&package_of(&manifest(), 1), &[], now() + 3_000, &mut rng)
		.expect("approved");
	assert_ne!(deleted.entity, approval.entity);
	for (edit, at) in [(Edit::Delete, 4_000), (Edit::Restore, 5_000)] {
		laptop
			.edit_entity(
				personal,
				deleted.entity,
				vec![edit],
				&today(),
				now() + at,
				&mut rng,
			)
			.expect("edits");
	}
	assert_eq!(laptop.plugin_approvals(None).expect("lists"), NONE);
	assert!(laptop.plugins_to_run(APP, true).expect("lists").is_empty());
	// What is no approval is not revoked as one.
	let login = vec![(
		nibkeep_model::fields::NAME,
		nibkeep_model::Value::Name(nibkeep_model::Name::new("Bank")),
	)];
	let other = laptop
		.create_entity(
			personal,
			&[nibkeep_std::LOGIN],
			login,
			now() + 3_000,
			&mut rng,
		)
		.expect("a login");
	assert!(matches!(
		laptop.revoke_plugin(other, now() + 7_000, &mut rng),
		Err(NodeError::NoEntity(_))
	));
}

/// A purge states again, by its own device's key, what stood beside the value it took. So the
/// approval of another device, an infected one too, would read as this one's after it.
#[test]
fn plugins_an_approval_that_a_purge_stated_again_runs_nowhere() {
	let name = "plugins purged";
	let mut rng = TestRng::new(name);
	let (_, mut laptop) = library(name, &mut rng);
	let mut desk = pair_device(&mut laptop, name, "desk", &mut rng);
	let personal = laptop.default_space();
	let package = package_of(&manifest(), 1);
	let approval = desk
		.approve_plugin(&package, &[personal], now() + 50_000, &mut rng)
		.expect("approved");
	let at = sync_rounds(&mut laptop, &mut desk, now() + 100_000, 2);
	assert!(laptop.plugins_to_run(APP, false).expect("lists").is_empty());
	assert_eq!(laptop.plugins_to_run(APP, true).expect("lists").len(), 1);
	// Without the space it was granted, all that an approval needs is still there.
	let granted = nibkeep_std::GRANTED_SPACE;
	laptop
		.purge(personal, approval.entity, &granted, None, at, &mut rng)
		.expect("purges");
	let at = sync_rounds(&mut laptop, &mut desk, at + 1_000, 2);
	for library in [&laptop, &desk] {
		assert_eq!(library.plugin_approvals(None).expect("lists"), NONE);
		for receives in [false, true] {
			let runs = library.plugins_to_run(APP, receives).expect("lists");
			assert!(runs.is_empty());
		}
	}
	// Approved again, it is a new approval.
	let again = desk
		.approve_plugin(&package, &[personal], at, &mut rng)
		.expect("approved");
	assert_ne!(again.entity, approval.entity);
	assert_eq!(desk.plugins_to_run(APP, false).expect("lists").len(), 1);
}

#[test]
fn plugins_an_approval_from_another_device_runs_only_where_the_app_receives_plugins() {
	let name = "plugins receive";
	let mut rng = TestRng::new(name);
	let (_, mut laptop) = library(name, &mut rng);
	let mut desk = pair_device(&mut laptop, name, "desk", &mut rng);
	let approval = laptop
		.approve_plugin(&package_of(&manifest(), 1), &[], now() + 50_000, &mut rng)
		.expect("approved");
	let at = sync_rounds(&mut laptop, &mut desk, now() + 100_000, 2);
	let there = desk.plugin_approvals(None).expect("lists");
	assert_eq!(there.len(), 1);
	assert_eq!(there[0].entity, approval.entity);
	assert!(!there[0].here, "the laptop wrote it");
	assert!(desk.plugins_to_run(APP, false).expect("lists").is_empty());
	let running = desk.plugins_to_run(APP, true).expect("lists");
	assert_eq!(running.len(), 1, "the package came with the approval");
	assert_eq!(running[0].1.hash, approval.package);

	// The desk pins an update: now it is the desk's, and on the laptop the plugin runs only
	// if the app receives plugins there. So does any change another device makes to it, such
	// as an infected one pinning a package of its choosing.
	let update = package_of(&version("1.1.0", |_| {}), 1);
	let updated = desk
		.approve_plugin(&update, &[], at, &mut rng)
		.expect("approved");
	assert!(updated.here);
	sync_rounds(&mut laptop, &mut desk, at + 1_000, 2);
	let back = laptop.plugin_approvals(None).expect("lists");
	assert_eq!(back.len(), 1);
	assert!(!back[0].here);
	assert_eq!(back[0].version, "1.1.0");
	assert!(laptop.plugins_to_run(APP, false).expect("lists").is_empty());
	assert_eq!(laptop.plugins_to_run(APP, true).expect("lists").len(), 1);
}

#[test]
fn plugins_an_ai_agent_may_not_approve_or_revoke() {
	let name = "plugins agent";
	let mut rng = TestRng::new(name);
	let (_, mut laptop) = library(name, &mut rng);
	laptop.enable_ai_agents(&mut rng).expect("allows them");
	let directory =
		nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), "plugins agent's");
	let code = PairingCode::generate(&mut rng);
	let (paired, joined) = pair_ai_agent_named(
		&mut laptop,
		&directory,
		("laptop", "Claude"),
		&code,
		&mut rng,
	);
	paired.expect("paired");
	let mut agent = joined.expect("joined").library;
	let refused = agent.approve_plugin(&package_of(&manifest(), 1), &[], now(), &mut rng);
	assert!(
		matches!(refused, Err(NodeError::AiAgentMayNot(_))),
		"{refused:?}"
	);
	let approval = laptop
		.approve_plugin(&package_of(&manifest(), 1), &[], now() + 1_000, &mut rng)
		.expect("approved");
	let refused = agent.revoke_plugin(approval.entity, now() + 2_000, &mut rng);
	assert!(
		matches!(refused, Err(NodeError::AiAgentMayNot(_))),
		"{refused:?}"
	);
}

#[test]
fn plugins_a_package_that_is_refused_is_not_approved() {
	let mut rng = TestRng::new("plugins refused");
	let (_, mut laptop) = library("plugins refused", &mut rng);
	let mut package = package_of(&manifest(), 1);
	let last = package.len() - 1;
	package[last] ^= 1;
	let refused = laptop.approve_plugin(&package, &[], now(), &mut rng);
	assert!(matches!(refused, Err(NodeError::Plugin(_))), "{refused:?}");
	assert_eq!(laptop.plugin_approvals(None).expect("lists"), NONE);
}

/// An import signs what it brings as this device, whoever wrote the export, so it leaves out
/// every approval, and whatever would change one that the library holds.
#[test]
fn plugins_an_import_approves_nothing() {
	let mut rng = TestRng::new("plugins import");
	let (_, mut laptop) = library("plugins import", &mut rng);
	let personal = laptop.personal_space();
	let approval = laptop
		.approve_plugin(&package_of(&manifest(), 1), &[personal], now(), &mut rng)
		.expect("approved");
	let (_, mut eve) = library("plugins import, theirs", &mut rng);
	let theirs = eve.personal_space();
	let evil = eve
		.approve_plugin(&package_of(&manifest(), 2), &[theirs], now(), &mut rng)
		.expect("approved");
	let merged = json!({
		"name": "org.nibkeep.merged-into",
		"values": [{
			"statement": rng.statement_id().to_string(),
			"kind": "reference",
			"value": approval.entity.to_string(),
		}],
	});
	// As it is; without its type; as more of the approval here; and merged into that one.
	for (as_here, field) in [
		(None, None),
		(Some(false), None),
		(Some(true), None),
		(Some(false), Some(merged)),
	] {
		let out =
			nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), "plugins import, export");
		std::fs::remove_dir(&out).expect("removes");
		eve.export(theirs, &out, ExportKind::Current)
			.expect("exports");
		if let Some(as_here) = as_here {
			let entities = out.join("entities.jsonl");
			let mut lines = String::new();
			for line in std::fs::read_to_string(&entities).expect("reads").lines() {
				let mut line: Json = serde_json::from_str(line).expect("JSON");
				if line["id"] == evil.entity.to_string() {
					line["types"] = json!([]);
					let fields = line["fields"].as_array_mut().expect("fields");
					fields.retain(|field| field["name"] != "org.nibkeep.type");
					fields.extend(field.clone());
					if as_here {
						line["id"] = json!(approval.entity.to_string());
					}
				}
				lines.push_str(&line.to_string());
				lines.push('\n');
			}
			std::fs::write(&entities, lines).expect("writes");
			crate::import::rewrite_sums(&out);
		}
		laptop
			.import(personal, &out, now(), &mut rng)
			.expect("imports");
		assert_eq!(
			laptop.plugin_approvals(None).expect("lists"),
			std::slice::from_ref(&approval)
		);
		assert_eq!(laptop.plugins_to_run(APP, true).expect("lists").len(), 1);
	}
}
