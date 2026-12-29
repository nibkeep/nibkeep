//! Looking at a repository runs none of the programs that its own settings name, as one may
//! come in an archive that someone unpacked in a folder of NibKeep's: not what watches its
//! files, no filter, no hook, nothing that fetches for a partial clone, and none of a
//! submodule's.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use nibkeep_git::Git;

/// Git without this computer's settings.
fn template() -> Command {
	let mut git = Command::new("git");
	nibkeep_git::clear_variables(&mut git);
	git.env("GIT_CONFIG_NOSYSTEM", "1")
		.env("GIT_CONFIG_GLOBAL", "/dev/null");
	git
}

/// Runs Git in `folder`, as the one who made the repository does.
fn git(folder: &Path, arguments: &[&str]) -> String {
	let output = template()
		.arg("-C")
		.arg(folder)
		.args([
			"-c",
			"user.name=someone",
			"-c",
			"user.email=someone@invalid",
		])
		.args(["-c", "protocol.file.allow=always"])
		.args(arguments)
		.output()
		.expect("runs Git");
	assert!(
		output.status.success(),
		"git {arguments:?}: {}",
		String::from_utf8_lossy(&output.stderr)
	);
	String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

/// A folder with a repository in `repository`, with one file committed, and the folder where
/// the programs that its settings name leave a mark.
fn repository(name: &str) -> (PathBuf, PathBuf) {
	let folder = nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), name);
	let repository = folder.join("repository");
	let marks = folder.join("marks");
	fs::create_dir(&repository).expect("makes a folder");
	fs::create_dir(&marks).expect("makes a folder");
	git(&repository, &["init", "--quiet"]);
	commit(&repository);
	(repository, marks)
}

/// Commits a file in the repository.
fn commit(repository: &Path) {
	fs::write(repository.join("notes.txt"), "one\n").expect("writes");
	git(repository, &["add", "."]);
	git(repository, &["commit", "--quiet", "--message=one"]);
}

/// A shell's command that leaves `mark` in `marks`, then does `then`.
fn leaves(marks: &Path, mark: &str, then: &str) -> String {
	let path = marks.join(mark).display().to_string().replace('\\', "/");
	format!("touch '{path}'; {then}")
}

/// Edits the file, keeping its size, so that Git has to read it.
fn edit(repository: &Path) {
	fs::write(repository.join("notes.txt"), "two\n").expect("writes");
}

/// Which programs left a mark.
fn ran(marks: &Path) -> Vec<String> {
	let mut names: Vec<String> = fs::read_dir(marks)
		.expect("lists")
		.map(|entry| {
			let name = entry.expect("reads").file_name();
			name.to_string_lossy().into_owned()
		})
		.collect();
	names.sort();
	names
}

/// Everything that NibKeep asks of a repository by itself: what is only there.
fn look(repository: &Path, pinned: Option<&str>) -> Vec<String> {
	let person = Git::from_template(&template());
	assert!(
		person.describe_one(repository, "repository").is_some(),
		"it is read"
	);
	person.work_only_here(repository, pinned)
}

#[test]
fn a_program_that_watches_the_files_and_a_hook_do_not_run() {
	let (repository, marks) = repository("git watches");
	let watches = leaves(&marks, "watches", "false");
	git(&repository, &["config", "core.fsmonitor", &watches]);
	let hook = repository.join(".git/hooks/post-index-change");
	fs::create_dir_all(hook.parent().expect("a folder")).expect("makes a folder");
	fs::write(
		&hook,
		format!("#!/bin/sh\n{}\n", leaves(&marks, "hook", "true")),
	)
	.expect("writes");
	#[cfg(unix)]
	{
		use std::os::unix::fs::PermissionsExt as _;
		fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).expect("sets");
	}
	// A newer Git takes hooks from the settings too.
	let named = leaves(&marks, "named hook", "true");
	git(&repository, &["config", "hook.its.command", &named]);
	git(
		&repository,
		&["config", "hook.its.event", "post-index-change"],
	);
	edit(&repository);
	assert_eq!(
		look(&repository, None),
		["changes not committed", "no remote at all"]
	);
	assert_eq!(ran(&marks), [""; 0]);
	// They do run when a person asks Git themselves.
	git(&repository, &["status"]);
	assert!(ran(&marks).contains(&"watches".to_owned()));
}

#[test]
fn a_repository_that_names_filters_is_not_looked_through_and_says_so() {
	let (repository, marks) = repository("git filters");
	fs::write(repository.join(".git/info/attributes"), "* filter=its\n").expect("writes");
	edit(&repository);
	let said = [
		"changes not looked for, as its settings name programs to run",
		"no remote at all",
	];
	let filter = leaves(&marks, "filter", "cat");
	git(&repository, &["config", "filter.its.clean", &filter]);
	assert_eq!(look(&repository, None), said);
	git(&repository, &["config", "--unset", "filter.its.clean"]);
	assert_eq!(
		look(&repository, None),
		["changes not committed", "no remote at all"]
	);
	// Also from a file that its settings include, and by another letter case.
	fs::write(
		repository.join(".git/more"),
		format!("[FILTER \"its\"]\n\tProcess = \"{filter}\"\n"),
	)
	.expect("writes");
	git(&repository, &["config", "include.path", "more"]);
	assert_eq!(look(&repository, None), said);
	assert_eq!(ran(&marks), [""; 0]);
}

#[test]
fn filters_that_the_person_set_up_run_as_ever() {
	let (repository, marks) = repository("git own filters");
	fs::write(repository.join(".git/info/attributes"), "* filter=own\n").expect("writes");
	let settings = marks.with_file_name("settings");
	let filter = leaves(&marks, "filter", "cat");
	fs::write(
		&settings,
		format!("[filter \"own\"]\n\tclean = \"{filter}\"\n"),
	)
	.expect("writes");
	edit(&repository);
	let mut own = template();
	own.env("GIT_CONFIG_GLOBAL", &settings);
	let work = Git::from_template(&own).work_only_here(&repository, None);
	assert_eq!(work, ["changes not committed", "no remote at all"]);
	assert_eq!(ran(&marks), ["filter"]);
}

#[test]
fn an_object_that_a_partial_clone_lacks_is_not_fetched() {
	let (repository, marks) = repository("git partial");
	let elsewhere = marks.with_file_name("elsewhere").display().to_string();
	let fetches = leaves(&marks, "fetches", "false");
	for (name, value) in [
		("remote.origin.url", elsewhere.as_str()),
		("remote.origin.promisor", "true"),
		("remote.origin.uploadpack", &fetches),
		("extensions.partialClone", "origin"),
	] {
		git(&repository, &["config", name, value]);
	}
	let lacking = "1".repeat(40);
	assert_eq!(look(&repository, Some(&lacking)), ["1 commit not pushed"]);
	assert_eq!(ran(&marks), [""; 0]);
}

#[test]
fn nothing_that_a_submodule_names_runs() {
	let (repository, marks) = repository("git submodule");
	let source = marks.with_file_name("source");
	fs::create_dir(&source).expect("makes a folder");
	git(&source, &["init", "--quiet"]);
	commit(&source);
	let address = source.display().to_string();
	git(
		&repository,
		&["submodule", "--quiet", "add", &address, "inner"],
	);
	git(&repository, &["commit", "--quiet", "--message=inner"]);
	let inner = repository.join("inner");
	let watches = leaves(&marks, "watches", "false");
	git(&inner, &["config", "core.fsmonitor", &watches]);
	edit(&inner);
	assert_eq!(look(&repository, None), ["no remote at all"]);
	assert_eq!(ran(&marks), [""; 0]);
}
