//! A clone goes over no transport that Git keeps for addresses which the person gives it
//! themselves, as this one came from another device: only their own settings may allow more.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use nibkeep_base::EntityId;
use nibkeep_git::Git;
use nibkeep_node::ToClone;

/// Git with the settings in the file `settings` alone.
fn template(settings: &Path) -> Command {
	let mut git = Command::new("git");
	nibkeep_git::clear_variables(&mut git);
	git.env("GIT_CONFIG_NOSYSTEM", "1")
		.env("GIT_CONFIG_GLOBAL", settings);
	git
}

/// A bare repository in `folder`, and settings of Git by which the address of [`to_clone`] leads
/// to it, at `at`; `allowed`, they let Git clone from a folder.
fn settings(folder: &Path, at: &str, allowed: bool) -> PathBuf {
	let settings = folder.join("settings");
	let mut lines = format!("[url \"{at}\"]\n\tinsteadOf = https://example.invalid/a.git\n");
	if allowed {
		lines.push_str("[protocol \"file\"]\n\tallow = always\n");
	}
	fs::write(&settings, lines).expect("writes");
	let made = template(&settings)
		.args(["init", "--quiet", "--bare"])
		.arg(folder.join("server.git"))
		.status()
		.expect("runs Git");
	assert!(made.success());
	settings
}

fn to_clone() -> ToClone {
	ToClone {
		entity: EntityId::from_bytes([1; 16]),
		path: "a".to_owned(),
		remote: "origin".to_owned(),
		address: "https://example.invalid/a.git".to_owned(),
		others: Vec::new(),
		branch: None,
		remote_branch: None,
		pinned: None,
		recorded_by: "desk".to_owned(),
		refused: None,
	}
}

/// An empty folder to clone into, as the engine makes one.
fn clone_folder(folder: &Path, name: &str) -> PathBuf {
	let made = folder.join(name);
	fs::create_dir(&made).expect("makes a folder");
	made
}

#[test]
fn a_clone_from_a_folder_needs_the_persons_own_settings_to_allow_it() {
	let folder = nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), "clone transports");
	// The person's Git reaches the address in a folder, as a mirror on a drive.
	let at = folder
		.join("server.git")
		.to_string_lossy()
		.replace('\\', "/");
	let refusing = Git::from_template(&template(&settings(&folder, &at, false)));
	let why = refusing
		.clone(&to_clone(), &clone_folder(&folder, "refused"))
		.expect_err("the settings allow no folder");
	assert!(why.contains("transport 'file' not allowed"), "{why}");
	let git = Git::from_template(&template(&settings(&folder, &at, true)));
	git.clone(&to_clone(), &clone_folder(&folder, "allowed"))
		.expect("clones");
	assert!(folder.join("allowed").join(".git").is_dir());
}

#[test]
fn a_clone_runs_in_its_own_folder_where_no_folder_has_the_addresss_name() {
	let folder = nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), "clone in folder");
	// Git goes by a folder of the address's name in the folder where it runs, before it reads
	// the address. An address that leads to one tells which folder that is.
	let settings = settings(&folder, "../server.git", true);
	let git = Git::from_template(&template(&settings));
	git.clone(&to_clone(), &clone_folder(&folder, "clone"))
		.expect("clones from beside its own folder");
	assert!(folder.join("clone").join(".git").is_dir());
}
