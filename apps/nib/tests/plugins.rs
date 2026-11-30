//! `nib plugin`: an author makes a key and signs a package; a person approves it, sees it
//! listed, updates it, and revokes it.

use std::fs;

use nibkeep_cli::CliError;

use crate::common::{Test, library};

/// What a WebAssembly component begins with, and a little more.
const COMPONENT: &[u8] = b"\0asm\x0d\0\x01\0 and the rest of a component";

/// A manifest asking for `capabilities`, at `version`.
fn manifest(version: &str, capabilities: &str) -> String {
	format!(
		r#"{{"id": "board-games", "name": "Board games", "version": "{version}",
		"app": "org.example.lists", "extension-points": ["view", "command"],
		"capabilities": {capabilities}}}"#
	)
}

const ASKS: &str = r#"{"write": ["x.board-game"], "read": ["x.board-game", "std.person"]}"#;
const ASKS_MORE: &str = r#"{"read": ["x.board-game", "std.person"], "write": ["x.board-game"], "network": ["boardgames.example.com"]}"#;

/// A library, with an author's key in it and the package `name` of the manifest at
/// `version`, asking for `capabilities`.
fn with_package(test: &mut Test, name: &str, (version, capabilities): (&str, &str)) {
	if !test.here.join("author.key").exists() {
		test.nib(&["plugin", "key", "author.key"])
			.expect("makes a key");
	}
	fs::write(test.here.join("plugin.wasm"), COMPONENT).expect("writes");
	fs::write(
		test.here.join("manifest.json"),
		manifest(version, capabilities),
	)
	.expect("writes");
	fs::create_dir_all(test.here.join("icons")).expect("makes a folder");
	fs::write(test.here.join("icons/board.svg"), "<svg/>").expect("writes");
	test.nib(&[
		"plugin",
		"pack",
		"plugin.wasm",
		"--manifest",
		"manifest.json",
		"--key",
		"author.key",
		"--file",
		"icons/board.svg",
		"--output",
		name,
	])
	.expect("packs");
}

#[test]
fn an_authors_key_is_a_file_of_its_own() {
	let mut test = library("nib plugin key");
	let printed = test
		.nib(&["plugin", "key", "author.key"])
		.expect("makes a key");
	assert!(printed.contains("Keep the file to yourself"), "{printed}");
	let written = fs::read_to_string(test.here.join("author.key")).expect("reads");
	assert!(
		written.starts_with("nibkeep plugin author key 1\n"),
		"{written}"
	);
	#[cfg(unix)]
	{
		use std::os::unix::fs::PermissionsExt;
		let mode = fs::metadata(test.here.join("author.key"))
			.expect("reads")
			.permissions()
			.mode();
		assert_eq!(mode & 0o077, 0, "only its owner reads it");
	}
	let again = test.nib(&["plugin", "key", "author.key"]);
	assert!(matches!(again, Err(CliError::Exists(_))), "{again:?}");
	assert_eq!(
		fs::read_to_string(test.here.join("author.key")).expect("reads"),
		written
	);
}

#[test]
fn a_package_is_approved_only_when_the_person_says_so() {
	let mut test = library("nib plugin install");
	with_package(&mut test, "board-games.nibplugin", ("1.0.0", ASKS));
	// Nothing can ask, and nothing said yes.
	let (printed, result) = test.nib_printing(&["plugin", "install", "board-games.nibplugin"]);
	assert!(
		matches!(result, Err(CliError::UnconfirmedPlugin)),
		"{result:?}"
	);
	assert!(
		printed.contains("Board games 1.0.0, a plugin for org.example.lists"),
		"{printed}"
	);
	assert!(
		printed.contains("reads entities of the type std.person"),
		"{printed}"
	);
	assert!(
		printed.contains("writes entities of the type x.board-game"),
		"{printed}"
	);
	assert_eq!(
		test.json(&["plugin", "list"])["plugins"],
		serde_json::json!([])
	);
	// Asked on a terminal, the person says no, then yes.
	test.answers = Some(["n"].into());
	let refused = test.nib(&["plugin", "install", "board-games.nibplugin"]);
	assert!(
		matches!(refused, Err(CliError::UnconfirmedPlugin)),
		"{refused:?}"
	);
	test.answers = Some(["y"].into());
	let printed = test
		.nib(&["plugin", "install", "board-games.nibplugin"])
		.expect("approves");
	assert!(
		printed.contains("Approved Board games 1.0.0 for org.example.lists"),
		"{printed}"
	);
	assert_eq!(test.questions.len(), 2);
	let listed = test.json(&["plugin", "list"]);
	let plugins = listed["plugins"].as_array().expect("a list");
	assert_eq!(plugins.len(), 1);
	assert_eq!(plugins[0]["plugin"], "board-games");
	assert_eq!(plugins[0]["version"], "1.0.0");
	assert_eq!(plugins[0]["here"], true);
	assert_eq!(plugins[0]["spaces"][0]["name"], "Personal");
	let printed = test.nib(&["plugin", "list"]).expect("lists");
	assert!(
		printed.contains("Approved on this device, it runs here."),
		"{printed}"
	);
}

#[test]
fn an_update_that_asks_for_more_is_approved_again() {
	let mut test = library("nib plugin update");
	with_package(&mut test, "1.nibplugin", ("1.0.0", ASKS));
	test.nib(&["plugin", "install", "1.nibplugin", "--yes"])
		.expect("approves");
	// No more than before: updated as asked.
	with_package(&mut test, "2.nibplugin", ("1.1.0", ASKS));
	let printed = test
		.nib(&["plugin", "install", "2.nibplugin"])
		.expect("updates");
	assert!(
		printed.contains("It updates version 1.0.0, which you approved."),
		"{printed}"
	);
	assert!(printed.contains("Updated Board games 1.1.0"), "{printed}");
	// More than before: asked again, with what is new marked.
	with_package(&mut test, "3.nibplugin", ("2.0.0", ASKS_MORE));
	let (printed, result) = test.nib_printing(&["plugin", "install", "3.nibplugin"]);
	assert!(
		matches!(result, Err(CliError::UnconfirmedPlugin)),
		"{result:?}"
	);
	assert!(
		printed.contains("reaches boardgames.example.com over the network (new)"),
		"{printed}"
	);
	assert!(!printed.contains("std.person (new)"), "{printed}");
	assert_eq!(
		test.json(&["plugin", "list"])["plugins"][0]["version"],
		"1.1.0"
	);
	let json = test.json(&["plugin", "install", "3.nibplugin", "--yes"]);
	assert_eq!(json["approved"], true);
	assert_eq!(json["update"], true);
	assert_eq!(json["asks_more"], true);
	assert_eq!(
		test.json(&["plugin", "list"])["plugins"][0]["version"],
		"2.0.0"
	);
}

#[test]
fn a_revoked_plugin_is_listed_no_more() {
	let mut test = library("nib plugin revoke");
	with_package(&mut test, "board-games.nibplugin", ("1.0.0", ASKS));
	test.nib(&["plugin", "install", "board-games.nibplugin", "--yes"])
		.expect("approves");
	let missing = test.nib(&["plugin", "revoke", "chess"]);
	assert!(
		matches!(missing, Err(CliError::NoSuchPlugin(_))),
		"{missing:?}"
	);
	// Another author's plugin of the same name, for the same app: named by its approval.
	fs::remove_file(test.here.join("author.key")).expect("removes");
	with_package(&mut test, "other.nibplugin", ("1.0.0", ASKS));
	let json = test.json(&["plugin", "install", "other.nibplugin", "--yes"]);
	let other = json["approval"]["id"].as_str().expect("an ID").to_owned();
	let which = test.nib(&["plugin", "revoke", "board-games"]);
	assert!(
		matches!(which, Err(CliError::WhichPlugin { .. })),
		"{which:?}"
	);
	test.nib(&["plugin", "revoke", &other])
		.expect("revokes the other");
	let printed = test
		.nib(&["plugin", "revoke", "Board Games"])
		.expect("revokes");
	assert!(
		printed.contains("it runs on none of your devices"),
		"{printed}"
	);
	assert_eq!(
		test.nib(&["plugin", "list"]).expect("lists"),
		"You approved no plugins.\n"
	);
}

#[test]
fn a_manifest_says_only_what_manifests_say() {
	let mut test = library("nib plugin manifest");
	test.nib(&["plugin", "key", "author.key"])
		.expect("makes a key");
	fs::write(test.here.join("plugin.wasm"), COMPONENT).expect("writes");
	let manifests = [
		manifest("1.0.0", r#"{"camera": true}"#),
		r#"{"id": "x", "name": "X", "version": "1", "app": "org.example.lists", "homepage": "x"}"#
			.to_owned(),
		r#"{"name": "X", "version": "1", "app": "org.example.lists"}"#.to_owned(),
		"not JSON".to_owned(),
	];
	for manifest in manifests {
		fs::write(test.here.join("manifest.json"), &manifest).expect("writes");
		let packed = test.nib(&[
			"plugin",
			"pack",
			"plugin.wasm",
			"--manifest",
			"manifest.json",
			"--key",
			"author.key",
			"--output",
			"x.nibplugin",
		]);
		assert!(
			matches!(packed, Err(CliError::PluginManifest(_))),
			"{manifest}: {packed:?}"
		);
		assert!(!test.here.join("x.nibplugin").exists());
	}
	// A file outside the current folder, and a key that is none.
	fs::write(test.here.join("manifest.json"), manifest("1.0.0", ASKS)).expect("writes");
	let outside = test.nib(&[
		"plugin",
		"pack",
		"plugin.wasm",
		"--manifest",
		"manifest.json",
		"--key",
		"author.key",
		"--file",
		"../x",
		"--output",
		"x.nibplugin",
	]);
	assert!(
		matches!(outside, Err(CliError::PluginFilePath(_))),
		"{outside:?}"
	);
	let no_key = test.nib(&[
		"plugin",
		"pack",
		"plugin.wasm",
		"--manifest",
		"manifest.json",
		"--key",
		"manifest.json",
		"--output",
		"x.nibplugin",
	]);
	assert!(matches!(no_key, Err(CliError::PluginKey(_))), "{no_key:?}");
}
