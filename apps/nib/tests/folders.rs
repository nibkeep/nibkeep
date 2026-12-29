//! Places by commits: folders of a space that NibKeep keeps on the disk with every version, as
//! Git keeps a working tree, committed in one change each, with a revision, through commands
//! named as Git, Mercurial, Subversion, Fossil and Jujutsu name theirs ([technical design:
//! places by commits]).
//!
//! [technical design: places by commits]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#155-places-by-commits

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::common::{Reader, Test, library};
use clap::Parser;
use nibkeep_cli::{Cli, CliError};
use nibkeep_node::{NodeError, before_placing_at, declare_free_space, resolved_path};

/// Writes a file, with its folders, and makes it look written an hour ago, so that what
/// reads it again only because it was written a moment ago does not.
fn write(root: &Path, path: &str, content: &str) {
	let path = root.join(path);
	fs::create_dir_all(path.parent().expect("a folder")).expect("makes folders");
	fs::write(&path, content).expect("writes");
	let hour_ago = SystemTime::now() - Duration::from_secs(3_600);
	fs::File::options()
		.write(true)
		.open(&path)
		.and_then(|file| file.set_modified(hour_ago))
		.expect("ages");
}

/// The output with every short ID, eight hexadecimal digits, replaced by `<id>`.
fn ids_hidden(output: &str) -> String {
	output
		.split_inclusive(|c: char| c.is_whitespace() || c == ',')
		.map(|token| {
			let word = token.trim_end_matches(|c: char| c.is_whitespace() || c == ',');
			if word.len() == 8 && word.chars().all(|c| c.is_ascii_hexdigit()) {
				format!("<id>{}", &token[word.len()..])
			} else {
				token.to_owned()
			}
		})
		.collect()
}

/// A library whose folder holds a few files, and is a place by commits.
fn with_folder(name: &str) -> Test {
	let mut test = library(name);
	let here = test.here.clone();
	write(&here, "notes.md", "# Notes\n");
	write(&here, "docs/plan.md", "Plan\n");
	write(&here, ".nibignore", "*.log\n");
	write(&here, "build.log", "noise\n");
	test.nib(&["init", "--yes", "--message", "Start"])
		.expect("starts");
	test
}

#[test]
fn init_in_a_library_keeps_its_folder_once_the_person_agrees() {
	let mut test = library("place init asks");
	let here = test.here.clone();
	write(&here, "notes.md", "# Notes\n");
	write(&here, "docs/plan.md", "Plan\n");

	// Without a terminal, nothing starts.
	assert!(matches!(
		test.nib(&["init"]),
		Err(CliError::UnconfirmedStart)
	));
	// Asked, the person says no.
	test.answers = Some(["n"].into());
	assert!(matches!(
		test.nib(&["init"]),
		Err(CliError::UnconfirmedStart)
	));
	assert_eq!(test.questions.len(), 1);
	let question = &test.questions[0];
	assert!(question.contains("2 files"), "{question}");
	assert!(question.contains("purge"), "{question}");
	// And then yes.
	test.answers = Some(["y"].into());
	let started = test.nib(&["init"]).expect("starts");
	let name = here
		.file_name()
		.and_then(|name| name.to_str())
		.expect("a name");
	assert_eq!(
		ids_hidden(&started),
		format!(
			"Added the folder {name}, kept in {}: 2 files, committed as revision <id>\n",
			here.display()
		)
	);
	assert!(matches!(
		test.nib(&["init", "--yes"]),
		Err(CliError::Node(NodeError::PlaceInPlace(_)))
	));
}

#[test]
fn init_makes_a_library_only_where_none_is_found() {
	// Outside every library, init given a folder or a message, which only a place takes, says
	// how to make a library or join one.
	let mut test = Test::new("place init outside");
	for arguments in [
		&["init", "."][..],
		&["init", "--message", "Start"],
		&["init", "--yes"],
	] {
		let refused = test.nib(arguments);
		assert!(
			matches!(refused, Err(CliError::NoLibraryForFolder(_))),
			"{arguments:?}: {refused:?}"
		);
		let said = refused.expect_err("refused").to_string();
		assert!(said.contains("in your library's folder"), "{said}");
		assert!(said.contains("nib init alone"), "{said}");
		assert!(said.contains("nib init --join"), "{said}");
	}
	assert!(nibkeep_node::Library::replica_folder(&test.here.join(".nib")).is_err());
	// Init alone makes a library there, as git init makes a repository; again, in the
	// library's folder, it makes a folder of the space of it.
	test.answer(&["correct horse", "correct horse"]);
	let started = test.nib(&["init"]).expect("makes a library");
	assert!(
		started.starts_with("Ada Lovelace, on laptop, in "),
		"{started}"
	);
	write(&test.here, "notes.md", "# Notes\n");
	test.answer(&["correct horse"]);
	let folder = test.nib(&["init", "--yes"]).expect("makes a folder");
	assert!(folder.starts_with("Added the folder "), "{folder}");
	// The library is looked for from the folder given, as Git looks for a repository.
	let mut test = library("place init folder");
	let notes = test.here.join("notes");
	write(
		&notes, "notes.md", "# Notes
",
	);
	test.here =
		nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), "place init elsewhere");
	let started = test
		.nib(&["init", notes.to_str().expect("UTF-8"), "--yes"])
		.expect("starts");
	assert!(started.contains("1 file"), "{started}");
	// What makes a library is never taken for a folder, nor the other way round.
	let parses = |arguments: &[&str]| {
		Cli::try_parse_from(std::iter::once("nib").chain(arguments.iter().copied())).is_ok()
	};
	assert!(parses(&["init", "--name", "Ada", "--passphrase"]));
	assert!(parses(&["init", "--passphrase", "--device", "laptop"]));
	assert!(parses(&["init", "notes", "--yes", "-m", "Start"]));
	assert!(!parses(&["init", "notes", "--passphrase"]));
	assert!(!parses(&["init", "--device", "laptop", "--yes"]));
	assert!(!parses(&["init", "--name", "Ada", "--message", "Start"]));
	assert!(!parses(&["init", "--join", "37-482-177", "notes"]));
}

/// A folder of its own beside the test's library, with a file in it.
fn beside(name: &str) -> std::path::PathBuf {
	let folder = nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), name);
	write(&folder, "notes.md", "# Notes\n");
	folder
}

/// The library that the `.nib` file in a place names, as the file system resolves it.
fn named_in(folder: &Path) -> std::path::PathBuf {
	let text = fs::read_to_string(folder.join(".nib")).expect("reads the file");
	let named = text
		.strip_prefix("library: ")
		.and_then(|rest| rest.strip_suffix('\n'))
		.expect("one line naming the library");
	fs::canonicalize(named).expect("a folder")
}

#[test]
fn init_in_the_librarys_folder_keeps_any_folder_which_then_names_the_library() {
	let mut test = library("place init beside");
	let library = test.here.clone();
	let project = beside("place init beside, project");
	let name = project
		.file_name()
		.and_then(|name| name.to_str())
		.expect("a name")
		.to_owned();

	// From the library's folder, as git worktree add makes a worktree of the repository there.
	let started = test
		.nib(&[
			"init",
			project.to_str().expect("UTF-8"),
			"--yes",
			"-m",
			"Start",
		])
		.expect("starts");
	assert_eq!(
		ids_hidden(&started),
		format!(
			"Added the folder {name}, kept in {}: 1 file, committed as revision <id>\nWrote .nib into it, which tells nib there which library to use\n",
			project.display()
		)
	);
	assert_eq!(
		named_in(&project),
		fs::canonicalize(&library).expect("a folder")
	);

	// In the place, and in the folders in it, nib finds the library by it, and never takes the
	// file into the space.
	test.here.clone_from(&project);
	assert_eq!(
		test.nib(&["status"]).expect("status"),
		"Nothing changed in the copy here\n"
	);
	write(&project, "docs/plan.md", "Plan\n");
	test.here = project.join("docs");
	assert_eq!(
		test.nib(&["status"]).expect("status"),
		"new       docs/plan.md\n"
	);
	let committed = test.nib(&["commit", "-m", "Plan"]).expect("commits");
	assert_eq!(
		ids_hidden(&committed),
		"Committed 1 change as revision <id>\n  new       docs/plan.md\n"
	);
	let whole = test.nib(&["status", "--library-wide"]).expect("status");
	assert!(whole.starts_with("Ada, on laptop, in "), "{whole}");

	// For programs, the file it wrote; and none for a place in the library's folder, where nib
	// finds the library anyway.
	test.here.clone_from(&library);
	let other = beside("place init beside, other");
	let shown = test.json(&["init", other.to_str().expect("UTF-8"), "--yes"]);
	assert_eq!(
		shown["pointer"],
		other.join(".nib").display().to_string(),
		"{shown}"
	);
	write(&library, "inside/notes.md", "# Notes\n");
	let shown = test.json(&["init", "inside", "--yes"]);
	assert_eq!(shown["pointer"], serde_json::Value::Null, "{shown}");
	assert!(!library.join("inside/.nib").exists());
}

#[test]
fn a_nib_file_counts_only_for_a_place_of_its_library_there() {
	let mut test = library("place pointer checked");
	let library = test.here.clone();
	let project = beside("place pointer checked, project");
	test.nib(&["init", project.to_str().expect("UTF-8"), "--yes"])
		.expect("starts");

	// A copy of the place's folder, as in an archive from elsewhere, names the library, which
	// keeps no folder there: nib does not take it.
	let copy = nibkeep_testkit::empty_directory(
		env!("CARGO_TARGET_TMPDIR"),
		"place pointer checked, copy",
	);
	fs::copy(project.join(".nib"), copy.join(".nib")).expect("copies");
	test.here.clone_from(&copy);
	for arguments in [
		&["status"][..],
		&["status", "--library-wide"],
		&["device", "list"],
	] {
		let refused = test.nib(arguments);
		assert!(
			matches!(refused, Err(CliError::StrayPointer { .. })),
			"{arguments:?}: {refused:?}"
		);
	}

	// A file that names no library, or is not a line that names one, stops nib, which looks
	// no further.
	let bad = [
		format!("library: {}\n", copy.display()),
		"library: relative\n".to_owned(),
		"something else\n".to_owned(),
		String::new(),
	];
	for text in bad {
		fs::write(copy.join(".nib"), &text).expect("writes");
		let refused = test.nib(&["status"]);
		assert!(
			matches!(refused, Err(CliError::BadPointer { .. })),
			"{text:?}: {refused:?}"
		);
	}

	// Nor does nib leave NIBKEEP_CEILING for a library above it, as a build under development
	// must not.
	let inner = copy.join("inner");
	fs::create_dir_all(&inner).expect("makes a folder");
	fs::write(
		inner.join(".nib"),
		format!("library: {}\n", library.display()),
	)
	.expect("writes");
	test.here.clone_from(&inner);
	test.ceiling = Some(copy.clone());
	let refused = test.nib(&["status"]);
	assert!(
		matches!(refused, Err(CliError::BadPointer { .. })),
		"{refused:?}"
	);
	let said = refused.expect_err("refused").to_string();
	assert!(said.contains("NIBKEEP_CEILING"), "{said}");
}

#[test]
fn init_writes_a_lost_nib_file_again() {
	let mut test = library("place pointer lost");
	let library = test.here.clone();
	let project = beside("place pointer lost, project");
	let folder = project.to_str().expect("UTF-8").to_owned();
	test.nib(&["init", &folder, "--yes"]).expect("starts");
	let name = project
		.file_name()
		.and_then(|name| name.to_str())
		.expect("a name")
		.to_owned();

	// Without the file, nib finds no library in the place's folder.
	fs::remove_file(project.join(".nib")).expect("deletes");
	test.here.clone_from(&project);
	assert!(matches!(test.nib(&["status"]), Err(CliError::NotInLibrary)));

	// nib init in the library's folder writes it again, without asking, as the space is there.
	test.here.clone_from(&library);
	assert_eq!(
		test.nib(&["init", &folder]).expect("writes it again"),
		format!(
			"Wrote .nib again into {}, which holds the folder {name}, which tells nib there which library to use\n",
			project.display()
		)
	);
	assert_eq!(
		named_in(&project),
		fs::canonicalize(&library).expect("a folder")
	);
	// So it does for a file that names no library, as after the library's folder moved.
	fs::write(project.join(".nib"), "library: /nowhere\n").expect("writes");
	test.nib(&["init", &folder]).expect("writes it again");
	assert_eq!(
		named_in(&project),
		fs::canonicalize(&library).expect("a folder")
	);
	test.here.clone_from(&project);
	assert_eq!(
		test.nib(&["status"]).expect("status"),
		"Nothing changed in the copy here\n"
	);

	// For programs, as a folder that starts, with nothing committed.
	fs::remove_file(project.join(".nib")).expect("deletes");
	test.here.clone_from(&library);
	let shown = test.json(&["init", &folder]);
	assert_eq!(shown["revision"], serde_json::Value::Null, "{shown}");
	assert_eq!(shown["changes"], serde_json::json!([]), "{shown}");
	assert_eq!(
		shown["pointer"],
		project.join(".nib").display().to_string(),
		"{shown}"
	);

	// With the file there, the folder is one of the space already.
	assert!(matches!(
		test.nib(&["init", &folder, "--yes"]),
		Err(CliError::Node(NodeError::PlaceInPlace(_)))
	));
}

#[test]
fn init_makes_a_copy_of_a_place_a_folder_of_its_own() {
	let mut test = library("place pointer copied");
	let library = test.here.clone();
	let project = beside("place pointer copied, project");
	test.nib(&["init", project.to_str().expect("UTF-8"), "--yes"])
		.expect("starts");

	// A copy holds the folder's .nib file, which names the library that keeps no folder there:
	// init takes it all the same, and writes it anew.
	let copy = beside("place pointer copied, copy");
	fs::copy(project.join(".nib"), copy.join(".nib")).expect("copies");
	let started = test
		.nib(&["init", copy.to_str().expect("UTF-8"), "--yes"])
		.expect("starts");
	assert!(started.starts_with("Added the folder "), "{started}");
	assert_eq!(
		named_in(&copy),
		fs::canonicalize(&library).expect("a folder")
	);
	test.here.clone_from(&copy);
	assert_eq!(
		test.nib(&["status"]).expect("status"),
		"Nothing changed in the copy here\n"
	);
	// So in the copy itself, outside every library's folder.
	let again = beside("place pointer copied, again");
	fs::copy(project.join(".nib"), again.join(".nib")).expect("copies");
	test.here.clone_from(&again);
	let started = test.nib(&["init", "--yes"]).expect("starts");
	assert!(started.starts_with("Added the folder "), "{started}");
}

#[test]
fn a_folder_in_the_librarys_folder_keeps_no_nib_file() {
	let mut test = library("place pointer inside");
	let library = test.here.clone();
	let copied = library.join("copied");
	let file = copied.join(".nib");

	// A folder copied in with the .nib file of a place elsewhere, which names no library here
	// and would take over the commands there: nib finds the library without it, so init takes
	// it away.
	write(&library, "copied/notes.md", "# Notes\n");
	fs::write(&file, "library: /nowhere\n").expect("writes");
	let started = test.nib(&["init", "copied", "--yes"]).expect("starts");
	assert!(
		started.starts_with("Added the folder copied, kept in "),
		"{started}"
	);
	assert!(
		started.ends_with("Took away .nib from it, where nib finds the library without it\n"),
		"{started}"
	);
	assert!(!file.exists());
	test.here.clone_from(&copied);
	assert_eq!(
		test.nib(&["status"]).expect("status"),
		"Nothing changed in the copy here\n"
	);

	// One left there later, as by an older program, stops nib there; nib init in the library's
	// folder takes it away, without asking, as the space is there.
	fs::write(&file, "library: /nowhere\n").expect("writes");
	assert!(matches!(
		test.nib(&["status"]),
		Err(CliError::BadPointer { .. })
	));
	test.here.clone_from(&library);
	assert_eq!(
		test.nib(&["init", "copied"]).expect("takes it away"),
		format!(
			"Took away .nib from {}, which holds the folder copied, where nib finds the library without it\n",
			copied.display()
		)
	);
	assert!(!file.exists());
	test.here.clone_from(&copied);
	assert_eq!(
		test.nib(&["status"]).expect("status"),
		"Nothing changed in the copy here\n"
	);

	// For programs, as a folder that starts, with nothing committed.
	fs::write(&file, format!("library: {}\n", library.display())).expect("writes");
	test.here.clone_from(&library);
	let shown = test.json(&["init", "copied"]);
	assert_eq!(shown["revision"], serde_json::Value::Null, "{shown}");
	assert_eq!(shown["pointer"], serde_json::Value::Null, "{shown}");
	assert_eq!(
		shown["pointer_taken_away"],
		file.display().to_string(),
		"{shown}"
	);
	// A link to a file, which nib would read as one, goes too; what it links to stays.
	#[cfg(unix)]
	{
		let target = beside("place pointer inside, elsewhere").join("old.nib");
		fs::write(&target, "library: /nowhere\n").expect("writes");
		std::os::unix::fs::symlink(&target, &file).expect("links");
		test.nib(&["init", "copied"]).expect("takes it away");
		assert!(fs::symlink_metadata(&file).is_err());
		assert!(target.is_file());
	}
	// With nothing there to take away, the folder is one of the space already.
	assert!(matches!(
		test.nib(&["init", "copied", "--yes"]),
		Err(CliError::Node(NodeError::PlaceInPlace(_)))
	));

	// A folder in its place, which holds no library, stays, as nib passes it by.
	write(&library, "kept/notes.md", "# Notes\n");
	fs::create_dir(library.join("kept/.nib")).expect("makes a folder");
	let shown = test.json(&["init", "kept", "--yes"]);
	assert_eq!(
		shown["pointer_taken_away"],
		serde_json::Value::Null,
		"{shown}"
	);
	assert!(library.join("kept/.nib").is_dir());
	test.here = library.join("kept");
	assert_eq!(
		test.nib(&["status"]).expect("status"),
		"Nothing changed in the copy here\n"
	);
}

#[test]
fn what_concerns_the_librarys_place_does_not_follow_a_nib_file() {
	let mut test = library("place pointer place");
	let project = beside("place pointer place, project");
	test.nib(&["init", project.to_str().expect("UTF-8"), "--yes"])
		.expect("starts");
	test.here.clone_from(&project);
	for arguments in [
		&["verify", "--drive-checked"][..],
		&["verify", "--gone", "Passwords"],
		&["sync", "--at-login", "on"],
	] {
		let refused = test.nib(arguments);
		assert!(
			matches!(refused, Err(CliError::ThroughPointer(_))),
			"{arguments:?}: {refused:?}"
		);
	}
}

#[test]
fn init_starts_no_folder_where_its_nib_file_cannot_go() {
	let mut test = library("place pointer in the way");
	let library = test.here.clone();
	let project = beside("place pointer in the way, project");
	fs::create_dir(project.join(".nib")).expect("makes a folder");
	let folder = project.to_str().expect("UTF-8").to_owned();
	let refused = test.nib(&["init", &folder, "--yes"]);
	assert!(
		matches!(refused, Err(CliError::PointerInTheWay(_))),
		"{refused:?}"
	);
	// Nothing started, so once the way is clear, it starts.
	fs::remove_dir(project.join(".nib")).expect("deletes");
	test.nib(&["init", &folder, "--yes"]).expect("starts");

	// With --library, from a folder in no library, the same.
	let elsewhere = nibkeep_testkit::empty_directory(
		env!("CARGO_TARGET_TMPDIR"),
		"place pointer in the way, elsewhere",
	);
	let other = beside("place pointer in the way, other");
	test.here.clone_from(&elsewhere);
	let named = library.to_str().expect("UTF-8");
	test.nib(&[
		"--library",
		named,
		"init",
		other.to_str().expect("UTF-8"),
		"--yes",
	])
	.expect("starts");
	assert_eq!(
		named_in(&other),
		fs::canonicalize(&library).expect("a folder")
	);
	test.here.clone_from(&other);
	assert_eq!(
		test.nib(&["status"]).expect("status"),
		"Nothing changed in the copy here\n"
	);
}

#[test]
fn status_and_commit_show_and_record_what_changed() {
	let mut test = with_folder("place status and commit");
	let here = test.here.clone();
	assert_eq!(
		test.nib(&["status"]).expect("status"),
		"Nothing changed in the copy here\n"
	);
	write(&here, "notes.md", "# Notes, edited\n");
	write(&here, "docs/new.md", "New\n");
	fs::remove_file(here.join("docs/plan.md")).expect("deletes");
	write(&here, "more.log", "left out\n");
	let status = test.nib(&["status"]).expect("status");
	assert_eq!(
		status,
		"deleted   docs/plan.md\nnew       docs/new.md\nedited    notes.md\n"
	);
	assert_eq!(test.nib(&["st"]).expect("status"), status);
	let shown = test.json(&["status"]);
	assert_eq!(shown["changes"][0]["path"], "docs/new.md");
	assert_eq!(shown["changes"][0]["change"], "new");
	assert_eq!(shown["changes"][1]["change"], "deleted");
	assert_eq!(shown["root"], here.display().to_string());
	// The library's status, from inside a folder too.
	let whole = test.nib(&["status", "--library-wide"]).expect("status");
	assert!(whole.starts_with("Ada, on laptop, in "), "{whole}");
	let whole = test.json(&["status", "--library-wide"]);
	assert_eq!(whole["user"]["name"], "Ada");
	assert!(whole.get("folder").is_none(), "{whole}");

	// From a folder inside the place, a path is relative to it.
	test.here = here.join("docs");
	let committed = test
		.nib(&["commit", "new.md", "plan.md", "--message", "Docs"])
		.expect("commits");
	assert_eq!(
		ids_hidden(&committed),
		"Committed 2 changes as revision <id>\n  deleted   docs/plan.md\n  new       docs/new.md\n"
	);
	test.here = here.clone();
	assert_eq!(
		test.nib(&["status"]).expect("status"),
		"edited    notes.md\n"
	);
	let committed = test.json(&["commit"]);
	assert_eq!(committed["parts"], 1);
	assert!(committed["revision"].is_string());
	assert_eq!(committed["changes"][0]["path"], "notes.md");
	assert_eq!(
		test.nib(&["commit"]).expect("commits"),
		"Nothing to commit\n"
	);
	// As Mercurial and Subversion name it, and with Git's -a, which is what commit does.
	write(&here, "notes.md", "# Notes, again\n");
	let committed = test.nib(&["ci", "-a", "-m", "Again"]).expect("commits");
	assert!(committed.contains("edited    notes.md"), "{committed}");
	assert!(
		Cli::try_parse_from(["nib", "commit", "-a", "notes.md"]).is_err(),
		"-a means every change, so takes no paths"
	);
	// A revision is an entity, found by the words of its message.
	let found = test.nib(&["find", "Docs"]).expect("finds");
	assert!(found.contains("std.revision"), "{found}");
}

#[test]
fn status_lists_the_files_that_did_not_change_and_what_is_ignored_when_asked() {
	let mut test = with_folder("place status all");
	let here = test.here.clone();
	write(&here, "keep.tmp", "kept\n");
	test.nib(&["commit", "-m", "Keep"]).expect("commits");
	// A folder left out whole is one path, and a file the space holds stays its own though a
	// .nibignore names it now.
	write(&here, ".nibignore", "*.log\n*.tmp\ntarget/\n");
	write(&here, "target/out/a.bin", "a\n");
	write(&here, "target/b.bin", "b\n");
	write(&here, "docs/draft.tmp", "draft\n");
	write(&here, "notes.md", "# Notes, edited\n");
	let changed = "edited    .nibignore\nedited    notes.md\n";
	let clean = "clean     docs/plan.md\nclean     keep.tmp\n";
	let ignored = "ignored   build.log\nignored   docs/draft.tmp\nignored   target/\n";
	assert_eq!(test.nib(&["status"]).expect("status"), changed);
	assert_eq!(
		test.nib(&["status", "--all"]).expect("status"),
		format!("{changed}{clean}{ignored}")
	);
	assert_eq!(
		test.nib(&["status", "-c"]).expect("status"),
		format!("{changed}{clean}")
	);
	assert_eq!(
		test.nib(&["status", "-i"]).expect("status"),
		format!("{changed}{ignored}")
	);
	assert_eq!(
		test.nib(&["st", "-A"]).expect("status"),
		test.nib(&["status", "--clean", "--ignored"])
			.expect("status")
	);
	let shown = test.json(&["status", "--all"]);
	assert_eq!(
		shown["clean"],
		serde_json::json!(["docs/plan.md", "keep.tmp"])
	);
	assert_eq!(
		shown["ignored"],
		serde_json::json!(["build.log", "docs/draft.tmp", "target/"])
	);
	// Most of a folder's paths, so only when asked.
	let shown = test.json(&["status"]);
	assert!(shown.get("clean").is_none(), "{shown}");
	assert!(shown.get("ignored").is_none(), "{shown}");
	assert!(Cli::try_parse_from(["nib", "status", "--all", "--library-wide"]).is_err());
	assert!(Cli::try_parse_from(["nib", "status", "--ignored", "--secrets"]).is_err());

	// Committed, a file is clean; deleted, it is a change and no longer clean.
	test.nib(&["commit", "-m", "Ignore more"]).expect("commits");
	fs::remove_file(here.join("docs/plan.md")).expect("deletes");
	assert_eq!(
		test.nib(&["status", "--clean"]).expect("status"),
		"deleted   docs/plan.md\nclean     .nibignore\nclean     docs/\nclean     keep.tmp\nclean     notes.md\n"
	);

	// A folder left out whole is listed though the space holds a file in it, which stays
	// clean; a pattern taken back lists what it leaves out one by one.
	test.nib(&["commit", "-m", "Drop the plan"])
		.expect("commits");
	write(&here, "out/kept.txt", "kept\n");
	test.nib(&["commit", "-m", "Keep"]).expect("commits");
	write(
		&here,
		".nibignore",
		"*.log\n*.tmp\ntarget/\nout/\ncache/*\n!cache/keep/\n",
	);
	write(&here, "out/new.txt", "new\n");
	write(&here, "cache/a/one.bin", "1\n");
	write(&here, "cache/b.bin", "2\n");
	write(&here, "cache/keep/two.bin", "2\n");
	let shown = test.json(&["status", "--all"]);
	assert_eq!(
		shown["ignored"],
		serde_json::json!([
			"build.log",
			"cache/a/",
			"cache/b.bin",
			"docs/draft.tmp",
			"out/",
			"target/"
		])
	);
	assert_eq!(
		shown["clean"],
		serde_json::json!(["docs/", "keep.tmp", "notes.md", "out/kept.txt"])
	);
	assert_eq!(shown["changes"][0]["path"], ".nibignore");
	assert_eq!(shown["changes"][1]["path"], "cache/keep/two.bin");
}

#[test]
fn status_lists_every_file_of_a_folder_in_another_space() {
	let mut test = library("place status all in a space");
	let top = test.here.clone();
	test.nib(&["space", "new", "Work"]).expect("makes");
	test.here = top.join("work");
	write(&test.here, "notes.md", "# Notes\n");
	write(&test.here, ".nibignore", "*.log\n");
	write(&test.here, "build.log", "noise\n");
	test.nib(&["--space", "Work", "init", "--yes"])
		.expect("starts");
	write(&test.here, "draft.md", "# Draft\n");
	// The space is the folder's, here as without --all, not the library's first.
	assert_eq!(
		test.nib(&["status"]).expect("status"),
		"new       draft.md\n"
	);
	assert_eq!(
		test.nib(&["status", "--all"]).expect("status"),
		"new       draft.md\nclean     .nibignore\nclean     notes.md\nignored   build.log\n"
	);
}

#[test]
fn a_move_moves_the_copy_and_the_file_at_once() {
	let mut test = with_folder("place move");
	let here = test.here.clone();
	let moved = test
		.nib(&["mv", "notes.md", "docs/notes.md"])
		.expect("moves");
	assert_eq!(
		ids_hidden(&moved),
		"Moved notes.md to docs/notes.md, as revision <id>\n"
	);
	assert!(here.join("docs/notes.md").exists());
	assert!(!here.join("notes.md").exists());
	assert_eq!(
		test.nib(&["status"]).expect("status"),
		"Nothing changed in the copy here\n"
	);
	// As Mercurial names it.
	test.nib(&["rename", "docs/notes.md", "notes.md"])
		.expect("moves");
	assert!(here.join("notes.md").exists());
	assert!(matches!(
		test.nib(&["mv", "notes.md", ".nib/notes.md"]),
		Err(CliError::Node(NodeError::UnsafePath(_)))
	));
}

#[test]
fn rm_deletes_copies_and_the_next_commit_records_it() {
	let mut test = with_folder("place rm");
	let here = test.here.clone();
	let removed = test.nib(&["rm", "notes.md"]).expect("removes");
	assert_eq!(
		removed,
		"removed   notes.md\nNothing is recorded: nib commit records it.\n"
	);
	assert!(!here.join("notes.md").exists());
	assert_eq!(
		test.nib(&["status"]).expect("status"),
		"deleted   notes.md\n"
	);
	// A folder, with Git's -r or without, as Mercurial's remove takes one.
	let removed = test.json(&["remove", "-r", "docs"]);
	assert_eq!(removed["removed"], serde_json::json!(["docs/plan.md"]));
	assert!(!here.join("docs").exists());
	// An edited copy stays, unless forced.
	test.nib(&["restore", "notes.md"]).expect("restores");
	write(&here, "notes.md", "# Notes, edited\n");
	assert!(matches!(
		test.nib(&["rm", "notes.md"]),
		Err(CliError::Node(NodeError::EditedCopy(_)))
	));
	let removed = test.nib(&["rm", "--force", "notes.md"]).expect("removes");
	assert_eq!(
		removed,
		"removed   notes.md, kept as save:1\nNothing is recorded: nib commit records it.\n"
	);
	assert!(!here.join("notes.md").exists());
	// A new file goes so too, if it is named.
	write(&here, "new.md", "never committed\n");
	assert!(matches!(
		test.nib(&["rm", "new.md"]),
		Err(CliError::Node(NodeError::NotInFolder(_)))
	));
	let removed = test.json(&["rm", "--force", "new.md"]);
	assert_eq!(removed["kept"][0]["save"], "save:2");
	assert!(!here.join("new.md").exists());
	let committed = test.nib(&["commit", "-m", "Gone"]).expect("commits");
	assert!(committed.contains("deleted   notes.md"), "{committed}");
	assert!(committed.contains("deleted   docs/plan.md"), "{committed}");
}

#[test]
fn outside_a_place_its_commands_say_so() {
	let mut test = library("place outside");
	assert!(matches!(
		test.nib(&["commit"]),
		Err(CliError::NotInFolder(_))
	));
	// The library's status, as there is no folder's to show.
	let status = test.nib(&["status"]).expect("status");
	assert!(status.starts_with("Ada, on laptop, in "), "{status}");
	// Only a folder has files to list.
	assert!(matches!(
		test.nib(&["status", "--all"]),
		Err(CliError::NotInFolder(_))
	));
	// Reading history names the other ways in.
	let refused = test.nib(&["log"]);
	assert!(
		matches!(refused, Err(CliError::NoPlaceHere(_))),
		"{refused:?}"
	);
	let said = refused.expect_err("refused").to_string();
	assert!(said.contains("--folder"), "{said}");
	assert!(said.contains("nib history"), "{said}");
}

#[test]
fn what_nib_lacks_says_what_to_do_instead() {
	let mut test = with_folder("place lacks");
	for (command, instead) in [
		(&["add", "."][..], "nib commit takes in new files"),
		(&["add", "-A"][..], "nib commit takes in new files"),
		(&["checkout", "main"][..], "nib clone"),
		(&["branch"][..], "no branches"),
		(&["tag", "v1"][..], "no branches"),
		(&["stash"][..], "no stash"),
		(&["reset", "--hard"][..], "nib restore"),
		(&["rebase", "main"][..], "no branches"),
		(&["fetch"][..], "nib sync"),
		(&["update"][..], "nib pull"),
	] {
		let refused = test.nib(command);
		let Err(error @ CliError::NoSuchCommand { .. }) = refused else {
			panic!("{command:?}: {refused:?}");
		};
		let said = error.to_string();
		assert!(said.contains(instead), "{command:?}: {said}");
		assert!(
			said.starts_with(&format!("there is no {} command", command[0])),
			"{said}"
		);
	}
}

#[test]
fn files_outside_places_leave_places_alone() {
	let mut test = with_folder("place and files");
	let here = test.here.clone();
	// In a folder, the files of a place are left out, as checkouts are; named, they fail.
	let docs = here.join("docs");
	let added = test.json(&["file", "add", docs.to_str().expect("UTF-8")]);
	assert_eq!(added["files"].as_array().map(Vec::len), Some(0));
	assert_eq!(added["left_out"], 1);
	let notes = here.join("notes.md");
	let named = test.nib_printing(&["file", "add", notes.to_str().expect("UTF-8")]);
	assert!(
		named
			.0
			.contains("in a place on this device, which records it"),
		"{}",
		named.0
	);
	assert!(matches!(named.1, Err(CliError::FilesFailed(1))));
	// A copy of one of them elsewhere is a checkout as any other, which no commit takes in.
	let copy = here.join("out.md");
	let copy = copy.to_str().expect("UTF-8");
	test.nib(&["file", "checkout", "plan.md", copy])
		.expect("checks it out");
	let status = test.json(&["status"]);
	assert_eq!(status["changes"], serde_json::json!([]));
}

/// A library whose folder is a place, with a second commit that edits notes.md; the revisions'
/// IDs are returned, from the JSON of the commits.
fn with_two_commits(name: &str) -> (Test, Vec<String>) {
	let mut test = library(name);
	let here = test.here.clone();
	write(&here, "notes.md", "one\ntwo\n");
	write(&here, "old.txt", "Old\n");
	let started = test.json(&["init", "--yes", "--message", "Start"]);
	write(&here, "notes.md", "one\nTWO\n");
	fs::remove_file(here.join("old.txt")).expect("deletes");
	let second = test.json(&["commit", "--message", "Second"]);
	let revision =
		|shown: &serde_json::Value| shown["revision"].as_str().expect("a revision").to_owned();
	let revisions = vec![revision(&started), revision(&second)];
	(test, revisions)
}

#[test]
fn log_diff_and_blame_read_the_space_s_history() {
	let (mut test, revisions) = with_two_commits("place history commands");
	let log = test.nib(&["log"]).expect("logs");
	let lines: Vec<&str> = log.lines().collect();
	assert!(
		lines[0].starts_with("revision ") && lines[0].ends_with("Ada"),
		"{log}"
	);
	assert_eq!(lines[1], "    Second");
	assert_eq!(
		&lines[2..4],
		["  deleted   old.txt", "  edited    notes.md"]
	);
	assert!(log.contains("    Start"), "{log}");
	let notes_log = test.json(&["log", "notes.md"]);
	assert_eq!(notes_log.as_array().map(Vec::len), Some(2));
	// The copy here holds both, as this device made them.
	assert_eq!(notes_log[0]["in_copy"], true);

	let diff = test
		.nib(&["diff", &revisions[0], &revisions[1]])
		.expect("diffs");
	assert!(diff.contains("deleted   old.txt"), "{diff}");
	assert!(diff.contains("-two\n+TWO\n"), "{diff}");
	// As Mercurial, Fossil and Jujutsu name the two points.
	let named = test
		.nib(&["diff", "--from", &revisions[0], "--to", &revisions[1]])
		.expect("diffs");
	assert_eq!(named, diff);
	write(&test.here.clone(), "notes.md", "one\nTWO\nthree\n");
	let diff = test.nib(&["diff"]).expect("diffs the copy");
	assert!(diff.starts_with("edited    notes.md\n"), "{diff}");
	assert!(diff.contains("+three"), "{diff}");

	let blame = test.json(&["blame", "notes.md"]);
	assert_eq!(blame[0]["text"], "one");
	assert_eq!(blame[0]["revision"], revisions[0]);
	assert_eq!(blame[1]["revision"], revisions[1]);
	assert_eq!(test.json(&["annotate", "notes.md"]), blame);
}

#[test]
fn diff_takes_paths_after_its_revisions_as_git_diff_does() {
	let (mut test, revisions) = with_two_commits("place diff paths");
	let here = test.here.clone();
	write(&here, "notes.md", "one\nTWO\nthree\n");
	write(&here, "docs/other.md", "Other\n");
	// A file's name is a path, though it also names the file's entity.
	let diff = test.nib(&["diff", "notes.md"]).expect("diffs a file");
	assert!(diff.starts_with("edited    notes.md\n"), "{diff}");
	assert!(diff.contains("+three"), "{diff}");
	assert!(!diff.contains("other.md"), "{diff}");
	let diff = test.nib(&["diff", "docs/"]).expect("diffs a folder");
	assert!(diff.starts_with("new       docs/other.md\n"), "{diff}");
	assert!(!diff.contains("notes.md"), "{diff}");
	// After the revisions, a file that the copy no longer holds too.
	let diff = test
		.nib(&["diff", &revisions[0], &revisions[1], "old.txt"])
		.expect("diffs");
	assert!(diff.starts_with("deleted   old.txt\n"), "{diff}");
	assert!(!diff.contains("notes.md"), "{diff}");
	// After --, also with --from.
	let diff = test
		.nib(&["diff", "--from", &revisions[0], "--", "notes.md"])
		.expect("diffs");
	assert!(diff.contains("-two\n+TWO\n"), "{diff}");
	assert!(!diff.contains("old.txt"), "{diff}");
	// What is neither a revision nor a path is refused, as what it is.
	let refused = test.nib(&["diff", "nothing.md"]).expect_err("refuses");
	assert_eq!(
		refused.to_string(),
		"nothing.md is no revision of the folder, nor a path in it"
	);
	// Two files of one name make no revision ambiguous.
	write(&here, "a/same.md", "A\n");
	write(&here, "b/same.md", "B\n");
	test.nib(&["commit", "--message", "Same"]).expect("commits");
	let refused = test.nib(&["diff", "same.md"]).expect_err("refuses");
	assert!(
		matches!(refused, CliError::NoRevisionOrPath(ref named) if named == "same.md"),
		"{refused:?}"
	);
	let refused = test
		.nib(&["diff", "--from", "notes.md"])
		.expect_err("refuses");
	assert_eq!(refused.to_string(), "the folder has no revision notes.md");
	let refused = test
		.nib(&["diff", &revisions[0], &revisions[1], &revisions[0]])
		.expect_err("refuses");
	assert_eq!(
		refused.to_string(),
		"nib diff compares two revisions at most, then takes paths"
	);
}

#[test]
fn show_of_a_revision_shows_what_it_changed() {
	let (mut test, revisions) = with_two_commits("place show revision");
	let shown = test.nib(&["show", &revisions[1]]).expect("shows");
	assert!(shown.contains("Second"), "{shown}");
	assert!(shown.contains("\ndeleted   old.txt\n"), "{shown}");
	assert!(shown.contains("\nedited    notes.md\n"), "{shown}");
	assert!(shown.contains("-two\n+TWO\n"), "{shown}");
	let shown = test.json(&["show", &revisions[1]]);
	assert_eq!(shown["diff"][0]["path"], "notes.md");
	assert_eq!(shown["diff"][0]["change"], "edited");
	assert_eq!(shown["diff"][1]["path"], "old.txt");
	// Another entity shows no diff.
	let notes = test.json(&["show", "notes.md"]);
	assert!(notes.get("diff").is_none(), "{notes}");
}

#[test]
fn diff_and_show_take_how_many_lines_to_show_around_a_change() {
	let mut test = library("place diff context");
	let here = test.here.clone();
	let lines: Vec<String> = (1..=20).map(|n| format!("line {n}")).collect();
	write(&here, "long.md", &format!("{}\n", lines.join("\n")));
	let started = test.json(&["init", "--yes", "--message", "Start"]);
	let start = started["revision"].as_str().expect("a revision").to_owned();
	let mut edited = lines.clone();
	edited[9] = "LINE 10".to_owned();
	write(&here, "long.md", &format!("{}\n", edited.join("\n")));
	let patch = |diff: &serde_json::Value| diff[0]["patch"].as_str().expect("a patch").to_owned();

	// Three lines around a change unless asked, as Git shows.
	let three = patch(&test.json(&["diff"]));
	assert!(three.contains("@@ -7,7 +7,7 @@"), "{three}");
	assert!(
		three.contains(" line 7\n") && !three.contains(" line 6\n"),
		"{three}"
	);
	// None: the changed lines alone.
	let none = patch(&test.json(&["diff", "-U", "0"]));
	assert!(none.contains("@@ -10 +10 @@"), "{none}");
	assert!(!none.contains(" line 9\n"), "{none}");
	// More than the file holds: all of it.
	let all = patch(&test.json(&["diff", "--unified", "1000", "long.md"]));
	assert!(all.contains("@@ -1,20 +1,20 @@"), "{all}");
	assert!(
		all.contains(" line 1\n") && all.contains(" line 20\n"),
		"{all}"
	);

	// A revision shows the same way.
	let second = test.json(&["commit", "--message", "Shout"]);
	let revision = second["revision"].as_str().expect("a revision").to_owned();
	let shown = test.json(&["show", &revision, "-U", "1"]);
	let one = shown["diff"][0]["patch"].as_str().expect("a patch");
	assert!(one.contains("@@ -9,3 +9,3 @@"), "{one}");
	let printed = test
		.nib(&["show", &revision, "--unified", "0"])
		.expect("shows");
	assert!(printed.contains("-line 10\n+LINE 10\n"), "{printed}");
	assert!(!printed.contains(" line 9\n"), "{printed}");
	// Between two revisions, as for the copy.
	let between = test
		.nib(&["diff", "-U", "0", &start, &revision])
		.expect("diffs");
	assert!(between.contains("@@ -10 +10 @@"), "{between}");
}

/// Text without the escapes that color it.
fn uncolored(text: &str) -> String {
	[
		"\u{1b}[1m",
		"\u{1b}[31m",
		"\u{1b}[32m",
		"\u{1b}[36m",
		"\u{1b}[m",
	]
	.iter()
	.fold(text.to_owned(), |text, escape| text.replace(escape, ""))
}

#[test]
fn diff_and_show_color_their_lines_on_a_terminal_as_git_does() {
	let (mut test, revisions) = with_two_commits("place diff colors");
	let between = ["diff", revisions[0].as_str(), revisions[1].as_str()];
	// For a program that reads what nib prints, no colors.
	let plain = test.nib(&between).expect("diffs");
	assert!(!plain.contains('\u{1b}'), "{plain:?}");

	// On a terminal, Git's: files and their headers bold, the hunks' lines cyan, removed
	// lines red and added ones green, each line ending its color.
	test.reader = Reader::ColorTerminal;
	let colored = test.nib(&between).expect("diffs");
	assert_eq!(
		colored,
		"\u{1b}[1medited    notes.md\u{1b}[m\n\
		 \u{1b}[1m--- a/notes.md\u{1b}[m\n\
		 \u{1b}[1m+++ b/notes.md\u{1b}[m\n\
		 \u{1b}[36m@@ -1,2 +1,2 @@\u{1b}[m\n \
		 one\n\
		 \u{1b}[31m-two\u{1b}[m\n\
		 \u{1b}[32m+TWO\u{1b}[m\n\
		 \u{1b}[1mdeleted   old.txt\u{1b}[m\n\
		 \u{1b}[1m--- a/old.txt\u{1b}[m\n\
		 \u{1b}[1m+++ b/old.txt\u{1b}[m\n\
		 \u{1b}[36m@@ -1 +0,0 @@\u{1b}[m\n\
		 \u{1b}[31m-Old\u{1b}[m\n"
	);
	assert_eq!(uncolored(&colored), plain);
	let never = test
		.nib(&["diff", "--color=never", &revisions[0], &revisions[1]])
		.expect("diffs");
	assert_eq!(never, plain);

	// Asked for, also for a program, as git diff --color is; alone, it takes no revision
	// for its value.
	test.reader = Reader::Program;
	let asked = test
		.nib(&["diff", "--color", &revisions[0], &revisions[1]])
		.expect("diffs");
	assert_eq!(asked, colored);
	let always = test
		.nib(&["diff", "--color=always", &revisions[0], &revisions[1]])
		.expect("diffs");
	assert_eq!(always, colored);
	let auto = test
		.nib(&["diff", "--color=auto", &revisions[0], &revisions[1]])
		.expect("diffs");
	assert_eq!(auto, plain);
	// JSON stays as it is.
	let json = test.nib(&["--json", "diff", "--color", &revisions[0], &revisions[1]]);
	assert!(!json.expect("diffs").contains("\\u001b"));

	// A removed line that starts as a header does, or an added one, is colored as a line.
	let here = test.here.clone();
	write(&here, "notes.md", "-- one\nTWO\n");
	test.nib(&["commit", "--message", "Dashes"])
		.expect("commits");
	write(&here, "notes.md", "++ one\nTWO\n");
	let lookalike = test.nib(&["diff", "--color"]).expect("diffs");
	assert!(
		lookalike.contains(
			"\u{1b}[36m@@ -1,2 +1,2 @@\u{1b}[m\n\
			 \u{1b}[31m--- one\u{1b}[m\n\
			 \u{1b}[32m+++ one\u{1b}[m\n TWO\n"
		),
		"{lookalike:?}"
	);

	// Each hunk's header is cyan, a line's color ends before its carriage return, and the
	// note that a file ends without a line break stays plain.
	let lines: Vec<String> = (1..=12).map(|n| format!("line {n}\r")).collect();
	write(&here, "far.md", &lines.join("\n"));
	test.nib(&["commit", "--message", "Far"]).expect("commits");
	let mut edited = lines.clone();
	edited[0] = "LINE 1\r".to_owned();
	edited[11] = "LINE 12\r".to_owned();
	write(&here, "far.md", &edited.join("\n"));
	let far = test
		.nib(&["diff", "--color", "-U", "1", "far.md"])
		.expect("diffs");
	assert_eq!(
		far,
		"\u{1b}[1medited    far.md\u{1b}[m\n\
		 \u{1b}[1m--- a/far.md\u{1b}[m\n\
		 \u{1b}[1m+++ b/far.md\u{1b}[m\n\
		 \u{1b}[36m@@ -1,2 +1,2 @@\u{1b}[m\n\
		 \u{1b}[31m-line 1\u{1b}[m\r\n\
		 \u{1b}[32m+LINE 1\u{1b}[m\r\n \
		 line 2\r\n\
		 \u{1b}[36m@@ -11,2 +11,2 @@\u{1b}[m\n \
		 line 11\r\n\
		 \u{1b}[31m-line 12\u{1b}[m\r\n\
		 \\ No newline at end of file\n\
		 \u{1b}[32m+LINE 12\u{1b}[m\r\n\
		 \\ No newline at end of file\n",
		"{far:?}"
	);
	let plain = test.nib(&["diff", "-U", "1", "far.md"]).expect("diffs");
	assert_eq!(uncolored(&far), plain);

	// nib show colors the diff of a revision the same way.
	let shown = test
		.nib(&["show", "--color", &revisions[1]])
		.expect("shows");
	assert!(
		shown.contains("\u{1b}[31m-two\u{1b}[m\n\u{1b}[32m+TWO\u{1b}[m\n"),
		"{shown:?}"
	);
	test.reader = Reader::ColorTerminal;
	assert_eq!(test.nib(&["show", &revisions[1]]).expect("shows"), shown);
	let plain = test
		.nib(&["show", "--color=never", &revisions[1]])
		.expect("shows");
	assert_eq!(plain, uncolored(&shown));
}

#[test]
fn restore_and_revert_write_the_copy_and_record_nothing() {
	let (mut test, revisions) = with_two_commits("place going back");
	let here = test.here.clone();
	let restored = test.nib(&["restore", "old.txt"]).expect("restores");
	assert_eq!(
		restored,
		"restored  old.txt\nNothing is recorded: nib commit records what you keep.\n"
	);
	assert_eq!(
		fs::read_to_string(here.join("old.txt")).expect("reads"),
		"Old\n"
	);
	fs::remove_file(here.join("old.txt")).expect("deletes it again");
	let reverted = test.nib(&["revert", &revisions[1]]).expect("reverts");
	assert!(reverted.contains("written   notes.md"), "{reverted}");
	assert!(reverted.contains("written   old.txt"), "{reverted}");
	assert_eq!(
		fs::read_to_string(here.join("notes.md")).expect("reads"),
		"one\ntwo\n"
	);
	let status = test.nib(&["status"]).expect("status");
	assert_eq!(status, "new       old.txt\nedited    notes.md\n");

	// Restoring over edits discards them from the copy, and keeps them as a save.
	let restored = test
		.nib(&["restore", "notes.md", "-r", &revisions[1]])
		.expect("restores");
	let (save, said) = (restored.strip_prefix("restored  notes.md, your edits kept as "))
		.and_then(|rest| rest.split_once('\n'))
		.expect("names the save");
	assert_eq!(
		said,
		"Nothing is recorded: nib commit records what you keep.\n"
	);
	let read = || fs::read_to_string(here.join("notes.md")).expect("reads");
	assert_eq!(read(), "one\nTWO\n");
	test.nib(&["restore", save]).expect("restores");
	assert_eq!(read(), "one\ntwo\n");
	test.nib(&["restore", "notes.md", "-r", &revisions[1]])
		.expect("restores");
	let restored = test.json(&["restore", "old.txt", "--at", &revisions[0]]);
	assert_eq!(restored["written"], serde_json::json!([]));
	fs::remove_file(here.join("old.txt")).expect("deletes");

	// As Mercurial and Fossil name it; a path is for restore.
	test.nib(&["backout", &revisions[1]]).expect("reverts");
	let refused = test.nib(&["revert", "notes.md"]);
	assert!(
		matches!(refused, Err(CliError::RevertTakesRevision(_))),
		"{refused:?}"
	);
	let said = refused.expect_err("refused").to_string();
	assert!(said.contains("nib restore notes.md"), "{said}");
}

#[test]
fn commit_takes_a_folder_alone() {
	let (mut test, _) = with_two_commits("place commit alone");
	let here = test.here.clone();
	write(&here, "docs/plan.md", "plan\n");
	test.nib(&["commit", "-m", "Docs"]).expect("commits");
	fs::rename(here.join("docs"), here.join("papers")).expect("renames");
	write(&here, "papers/plan.md", "plan, edited\n");
	let committed = test.json(&["commit", "-m", "Rename", "--alone", "papers/"]);
	assert_eq!(
		committed["changes"],
		serde_json::json!([{ "change": "moved", "from": "docs/", "path": "papers/" }])
	);
	assert_eq!(
		test.nib(&["status"]).expect("status"),
		"edited    papers/plan.md\n"
	);
	for other in ["--all", "--pin=papers"] {
		let words = ["nib", "commit", "--alone", "papers", other];
		assert!(Cli::try_parse_from(words).is_err(), "{other}");
	}
}

#[test]
fn restore_brings_back_a_folder_renamed_here_and_a_status_lists_empty_ones() {
	let (mut test, _) = with_two_commits("place going back, folders");
	let here = test.here.clone();
	write(&here, "docs/plan.md", "plan\n");
	fs::create_dir(here.join("empty")).expect("makes a folder");
	test.nib(&["commit", "-m", "Folders"]).expect("commits");
	assert_eq!(
		test.json(&["status", "--clean"])["clean"],
		serde_json::json!(["docs/plan.md", "empty/", "notes.md"])
	);
	fs::rename(here.join("docs"), here.join("papers")).expect("renames");
	fs::rename(here.join("empty"), here.join("hollow")).expect("renames");
	assert_eq!(
		test.nib(&["restore", "docs"]).expect("restores"),
		"moved     docs/, back from papers/\nNothing is recorded: nib commit records what you keep.\n"
	);
	let restored = test.json(&["restore", "."]);
	assert_eq!(
		restored["moved"],
		serde_json::json!([{ "from": "hollow/", "to": "empty/" }])
	);
	assert_eq!(restored["written"], serde_json::json!([]));
	assert_eq!(
		test.nib(&["status"]).expect("status"),
		"Nothing changed in the copy here\n"
	);
}

#[test]
fn a_status_says_when_nothing_waits_to_be_committed_whatever_else_it_lists() {
	let (mut test, _) = with_two_commits("place nothing to commit");
	let here = test.here.clone();
	// A restore over edits that there is no room to save keeps them beside the copy, which the
	// status lists and no commit takes.
	write(&here, "notes.md", "mine\n");
	for replica in replicas(&here) {
		declare_free_space(&replica, Some(0));
	}
	let restored = test.nib(&["restore", "notes.md"]).expect("restores");
	assert!(
		restored.starts_with("restored  notes.md, your edits kept as notes.md.orig\n"),
		"{restored}"
	);
	let said = "not kept  notes.md, as a save on this device: ";
	write(&here, "notes.md", "mine again\n");
	let status = test.nib(&["status"]).expect("status");
	assert!(status.contains(said), "{status}");
	write(&here, "notes.md", "one\nTWO\n");
	for replica in replicas(&here) {
		declare_free_space(&replica, None);
	}
	let clean = "Nothing changed in the copy here\n\
		skipped   notes.md.orig: NibKeep wrote it, the edits a restore took from the copy; \
		rename it to keep it in the space\n";
	assert_eq!(test.nib(&["status"]).expect("status"), clean);

	// What a commit recorded is listed under it, set in, so that a status printed right after
	// it does not read as one with it.
	write(&here, "notes.md", "one\nTWO\nthree\n");
	assert_eq!(
		test.nib(&["status"]).expect("status"),
		"edited    notes.md\nskipped   notes.md.orig: NibKeep wrote it, the edits a restore \
		 took from the copy; rename it to keep it in the space\n"
	);
	let committed = test.nib(&["commit", "-m", "Third"]).expect("commits");
	assert_eq!(
		ids_hidden(&committed),
		"Committed 1 change as revision <id>\n  edited    notes.md\n"
	);
	assert_eq!(test.nib(&["status"]).expect("status"), clean);
}

#[test]
fn a_folder_goes_into_another_of_the_space_and_is_found_by_its_path() {
	let mut test = library("place in another");
	let here = test.here.clone();
	test.nib(&["space", "new", "Household"]).expect("makes");
	test.nib(&["--space", "Household", "new", "std.folder", "name=Work"])
		.expect("makes a folder");
	write(&here, "site/index.html", "<h1>\n");
	assert!(matches!(
		test.nib(&["init", "site", "--in", "Nowhere", "--yes"]),
		Err(CliError::Node(NodeError::NoEntity(_)))
	));
	// The folder named says which space it goes into.
	test.nib(&["init", "site", "--in", "work", "--yes", "-m", "Start"])
		.expect("adds it");
	let log = test.nib(&["log", "--folder", "Work/site"]).expect("log");
	assert!(log.contains("Start"), "{log}");
	// What holds it has a link to it, not a second copy.
	assert_eq!(
		test.nib(&["clone", "Work"]).expect("clones"),
		format!(
			"Wrote 0 files into {}, which is this device's copy of it\n\
			 link      site, to the folder's own place at {}\n",
			here.join("Work").display(),
			here.join("site").display()
		)
	);
	assert!(here.join("Work/site/index.html").is_file());
}

#[test]
fn a_folder_that_holds_something_is_not_deleted_unseen() {
	let mut test = library("place deleted unseen");
	let here = test.here.clone();
	test.nib(&["new", "std.folder", "name=Work"])
		.expect("makes");
	write(&here, "site/index.html", "<h1>\n");
	test.nib(&["init", "site", "--in", "Work", "--yes"])
		.expect("adds it");
	let refused = test
		.nib(&["edit", "Work", "--delete"])
		.expect_err("refuses");
	assert_eq!(
		refused.to_string(),
		"Work holds 2 files and folders, which would be deleted with it unseen; delete them \
		 first, one by one or in a copy of the folder, which nib clone writes"
	);
	test.nib(&["edit", "index.html", "--delete"])
		.expect("deletes a file");
	test.nib(&["edit", "site", "--delete"])
		.expect("deletes a folder that holds nothing");
	test.nib(&["edit", "Work", "--delete"])
		.expect("deletes the other");
}

/// The path, the folder on this device, and the one it lies in, of every folder that
/// `nib --json list` lists with these arguments.
fn whereabouts(test: &mut Test, arguments: &[&str]) -> Vec<[Option<String>; 3]> {
	let listed = test.json(&[&["list", "folder"], arguments].concat());
	(listed.as_array().expect("a list").iter())
		.map(|folder| ["path", "root", "within"].map(|key| folder[key].as_str().map(str::to_owned)))
		.collect()
}

#[test]
fn folders_are_listed_by_their_paths_with_where_this_device_keeps_them() {
	let mut test = library("folders listed");
	let here = test.here.clone();
	write(&here, "Work/src/main.rs", "fn main() {}\n");
	test.nib(&["init", "Work", "--yes"]).expect("starts");
	test.nib(&["new", "std.folder", "name=Home"])
		.expect("makes a folder");
	write(&here, "elsewhere/src/index.html", "<h1>\n");
	test.nib(&["init", "elsewhere", "--in", "Home", "--yes"])
		.expect("adds it");
	let at = |folder: &str| here.join(folder).display().to_string();
	let (work, elsewhere) = (at("Work"), at("elsewhere"));
	assert_eq!(
		ids_hidden(&test.nib(&["list", "folder"]).expect("lists")),
		format!(
			"<id>  Home                std.folder\n\
			 <id>  Home/elsewhere      std.folder  (here in {elsewhere})\n\
			 <id>  Home/elsewhere/src  std.folder\n\
			 <id>  Work                std.folder  (here in {work})\n\
			 <id>  Work/src            std.folder\n"
		)
	);
	let some = |text: &str| Some(text.to_owned());
	assert_eq!(
		whereabouts(&mut test, &[]),
		[
			[some("Home"), None, None],
			[some("Home/elsewhere"), some(&elsewhere), None],
			[some("Home/elsewhere/src"), None, some(&elsewhere)],
			[some("Work"), some(&work), None],
			[some("Work/src"), None, some(&work)],
		]
	);
	// Those that meet a condition say it too.
	assert_eq!(
		whereabouts(&mut test, &["--where", "name=src"]),
		[
			[some("Home/elsewhere/src"), None, some(&elsewhere)],
			[some("Work/src"), None, some(&work)],
		]
	);
	// As they were on a day, folders go by their names then, and say nothing of today.
	let then = test.json(&["list", "folder", "--on", "2100-01-01"]);
	assert_eq!(then.as_array().expect("a list").len(), 5);
	assert!(then[0].get("path").is_none(), "{then}");
	// So do lists of anything else.
	let all = test.json(&["list"]);
	let files = test.json(&["list", "std.file"]);
	assert!(all[0].get("path").is_none(), "{all}");
	assert!(files[0].get("path").is_none(), "{files}");
}

#[test]
fn a_folder_in_a_deleted_one_is_not_listed() {
	let mut test = library("folders listed, deleted");
	let here = test.here.clone();
	test.nib(&["space", "new", "Household"]).expect("makes");
	test.nib(&["clone", "Household"]).expect("clones it");
	let household = here.join("Household");
	test.here.clone_from(&household);
	write(&household, "Trips/2025/plan.md", "Plan\n");
	write(&household, "Trips/2026/plan.md", "Another\n");
	write(&household, "Recipes/soup.md", "Soup\n");
	test.nib(&["commit", "-m", "Start"]).expect("commits");
	let within = Some(household.display().to_string());
	let folder = |path: &str| [Some(path.to_owned()), None, within.clone()];
	let listed = ["Recipes", "Trips", "Trips/2025", "Trips/2026"].map(folder);
	assert_eq!(whereabouts(&mut test, &["--space", "Household"]), listed);
	fs::remove_dir_all(household.join("Trips")).expect("deletes");
	test.nib(&["commit", "-m", "No trips"]).expect("commits");
	assert_eq!(
		whereabouts(&mut test, &["--space", "Household"]),
		[folder("Recipes")]
	);
}

#[test]
fn a_file_in_a_deleted_folder_is_listed_and_found_no_more_and_can_be_restored() {
	let mut test = library("files gone with a folder");
	let here = test.here.clone();
	write(&here, "Work/plan/ideas.md", "Ideas\n");
	write(&here, "Work/plan/steps.md", "Steps\n");
	write(&here, "Work/notes.md", "Notes\n");
	test.nib(&["init", "Work", "--yes"]).expect("starts");
	let work = here.join("Work");
	test.here.clone_from(&work);
	fs::remove_dir_all(work.join("plan")).expect("deletes");
	test.nib(&["commit", "-m", "No plan"]).expect("commits");
	let only_notes = "<id>  notes.md  std.file\n";
	let mut lists = |arguments: &[&str]| ids_hidden(&test.nib(arguments).expect("lists"));
	assert_eq!(lists(&["list", "std.file"]), only_notes);
	assert_eq!(lists(&["list", "--where", "name=ideas.md"]), "");
	assert_eq!(lists(&["find", "md"]), only_notes);
	assert_eq!(lists(&["find", "ideas"]), "");
	let shown = test.json(&["show", "ideas.md"]);
	assert_eq!(shown["deleted"], true, "{shown}");
	test.nib(&["edit", "ideas.md", "--restore"])
		.expect("restores it");
	test.nib(&["pull", "--no-sync"]).expect("writes it");
	assert!(work.join("plan/ideas.md").is_file());
	assert!(!work.join("plan/steps.md").exists());
	let listed = ids_hidden(&test.nib(&["list", "std.file"]).expect("lists"));
	assert_eq!(
		listed,
		"<id>  ideas.md  std.file\n<id>  notes.md  std.file\n"
	);
}

#[test]
fn a_whole_space_is_cloned_by_its_name() {
	let mut test = library("place of a space");
	let here = test.here.clone();
	test.nib(&["space", "new", "Household"]).expect("makes");
	test.nib(&["--space", "Household", "new", "std.folder", "name=Work"])
		.expect("makes a folder");
	let written = test.nib(&["clone", "household"]).expect("clones it");
	let household = here.join("Household");
	assert!(
		written.contains(&household.display().to_string()),
		"{written}"
	);
	assert!(household.join("Work").is_dir());
	test.here.clone_from(&household);
	write(&household, "Work/plan.md", "Plan\n");
	test.nib(&["commit", "-m", "Plan"]).expect("commits");
	assert_eq!(
		test.nib(&["status"]).expect("status"),
		"Nothing changed in the copy here\n"
	);
	let log = test.nib(&["log", "--folder", "Household"]).expect("log");
	assert!(log.contains("Plan"), "{log}");
}

#[test]
fn a_folder_with_a_place_of_its_own_is_a_link_in_the_place_of_the_whole_space() {
	let mut test = library("place links");
	let here = test.here.clone();
	test.nib(&["space", "new", "Household"]).expect("makes");
	write(&here, "site/index.html", "<h1>\n");
	test.nib(&["--space", "Household", "init", "site", "--yes"])
		.expect("starts");
	let site = fs::canonicalize(here.join("site")).expect("a folder");
	let written = test.nib(&["clone", "household"]).expect("clones it");
	let household = here.join("Household");
	assert!(
		written.contains("link      site, to the folder's own place at "),
		"{written}"
	);
	assert_eq!(
		fs::canonicalize(household.join("site")).expect("a link"),
		site
	);
	test.here.clone_from(&household);
	let status = test.nib(&["status"]).expect("status");
	assert!(
		status.starts_with(
			"Nothing changed in the copy here\nlink      site, to the folder's own place at "
		),
		"{status}"
	);
	let shown = test.json(&["status"]);
	assert_eq!(shown["linked"][0]["path"], "site", "{shown}");
	assert!(matches!(
		test.nib(&["rm", "site"]),
		Err(CliError::Node(NodeError::OwnPlace { .. }))
	));

	// In the link, commands work on the folder's own place.
	write(&household, "site/index.html", "<h1>Site\n");
	assert_eq!(
		test.nib(&["status"]).expect("status"),
		status,
		"the folder's own place has the edit"
	);
	test.here = household.join("site");
	let inside = test.nib(&["status"]).expect("status");
	assert!(inside.contains("index.html"), "{inside}");
	test.nib(&["commit", "-m", "Site"]).expect("commits");
	assert!(
		test.nib(&["log"]).expect("log").contains("Site"),
		"it is recorded"
	);

	// The link that is gone comes with the next pull.
	test.here.clone_from(&household);
	let link = household.join("site");
	(fs::remove_dir(&link).or_else(|_| fs::remove_file(&link))).expect("removes the link");
	let pulled = test.nib(&["pull", "--no-sync"]).expect("pulls");
	assert!(pulled.starts_with("link      site, to "), "{pulled}");
	assert!(link.join("index.html").is_file());
}

#[test]
fn a_folder_is_cloned_into_a_new_folder_at_a_revision() {
	let (mut test, revisions) = with_two_commits("place cloned");
	let here = test.here.clone();
	let name = here
		.file_name()
		.and_then(|name| name.to_str())
		.expect("a name")
		.to_owned();
	let picture = here
		.parent()
		.expect("a parent")
		.join("place cloned, picture");
	let _ = fs::remove_dir_all(&picture);
	let written = test
		.nib(&[
			"clone",
			&name,
			picture.to_str().expect("UTF-8"),
			"-r",
			&revisions[0],
		])
		.expect("writes");
	assert_eq!(
		written,
		format!(
			"Wrote 2 files into {}, a picture of the past, which is no copy\n",
			picture.display()
		)
	);
	assert_eq!(
		fs::read_to_string(picture.join("notes.md")).expect("reads"),
		"one\ntwo\n"
	);
	assert!(matches!(
		test.nib(&["clone", &name, picture.to_str().expect("UTF-8")]),
		Err(CliError::Node(NodeError::PlaceHereAlready(_)))
	));
	// Without a path, a folder of its name, in the current one.
	let elsewhere =
		nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), "place cloned, elsewhere");
	test.here.clone_from(&elsewhere);
	let library = here.to_str().expect("UTF-8");
	test.nib(&["--library", library, "clone", &name, "--at", &revisions[1]])
		.expect("writes");
	assert_eq!(
		fs::read_to_string(elsewhere.join(&name).join("notes.md")).expect("reads"),
		"one\nTWO\n"
	);
}

#[test]
fn pull_without_syncing_brings_the_copy_to_the_folder_as_it_is() {
	let mut test = with_folder("place update command");
	let here = test.here.clone();
	assert_eq!(
		test.nib(&["pull", "--no-sync"]).expect("updates"),
		"The copy here is as the space has the folder\n"
	);
	// Elsewhere, as with nib edit on another device, a file moves.
	test.nib(&["edit", "plan.md", "org.nibkeep.name=later.md"])
		.expect("moves it in the space");
	let updated = test.nib(&["pull", "--no-sync"]).expect("updates");
	assert_eq!(updated, "moved     docs/later.md, from docs/plan.md\n");
	assert!(here.join("docs/later.md").exists());
	assert_eq!(
		test.nib(&["status"]).expect("status"),
		"Nothing changed in the copy here\n"
	);
}

#[test]
fn pull_syncs_then_updates_and_push_syncs() {
	let mut test = with_folder("place pull");
	let here = test.here.clone();
	test.nib(&["edit", "plan.md", "org.nibkeep.name=later.md"])
		.expect("moves it in the space");
	// A library on one device has nothing to sync with, which pull says once it updated.
	let (pulled, result) = test.nib_printing(&["pull", "--wait", "0"]);
	assert_eq!(pulled, "moved     docs/later.md, from docs/plan.md\n");
	assert!(
		matches!(result, Err(CliError::Node(NodeError::NoOtherReplicas))),
		"{result:?}"
	);
	assert!(here.join("docs/later.md").exists());
	let (pulled, result) = test.nib_printing(&["--json", "pull", "--wait", "0"]);
	assert!(result.is_err());
	let pulled: serde_json::Value = serde_json::from_str(&pulled).expect("JSON");
	assert_eq!(pulled["sync"], serde_json::Value::Null);
	assert_eq!(pulled["update"]["written"], serde_json::json!([]));
	assert!(matches!(
		test.nib(&["push", "--wait", "0"]),
		Err(CliError::Node(NodeError::NoOtherReplicas))
	));
}

/// Runs the test's Git in `folder`, and returns what it wrote.
fn git(test: &Test, folder: &Path, arguments: &[&str]) -> String {
	let output = test
		.git_command()
		.arg("-C")
		.arg(folder)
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

/// A library whose folder holds notes and a Git repository at `proj`, on `main`, whose
/// `origin` is an address with a token in it, which the test's Git takes to a bare repository
/// beside it that holds the first commit; then a place.
fn with_repository(name: &str) -> Test {
	let mut test = with_repository_unstarted(name);
	test.nib(&["init", "--yes", "--message", "Start"])
		.expect("starts");
	test
}

/// The library of [`with_repository`], before its folder is a place.
fn with_repository_unstarted(name: &str) -> Test {
	let test = library(name);
	let here = test.here.clone();
	write(&here, "notes.md", "# Notes\n");
	let remote =
		nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), &format!("{name}, remote"));
	git(&test, &remote, &["init", "--quiet", "--bare"]);
	// What the person's Git would reach over the network, it reaches on the disk, as its settings
	// allow for an address from another device too.
	let settings = format!(
		"{}[url \"{}\"]\n\tinsteadOf = https://example.invalid/proj.git\n\tinsteadOf = https://ada:secret-token@example.invalid/proj.git\n[protocol \"file\"]\n\tallow = always\n",
		fs::read_to_string(test.git_home.join("config")).expect("reads"),
		remote.display().to_string().replace('\\', "/")
	);
	fs::write(test.git_home.join("config"), settings).expect("writes");
	let proj = here.join("proj");
	fs::create_dir(&proj).expect("makes a folder");
	git(&test, &proj, &["init", "--quiet"]);
	write(&here, "proj/README.md", "Proj\n");
	git(&test, &proj, &["add", "README.md"]);
	git(&test, &proj, &["commit", "--quiet", "-m", "First"]);
	git(
		&test,
		&proj,
		&[
			"remote",
			"add",
			"origin",
			"https://ada:secret-token@example.invalid/proj.git",
		],
	);
	git(
		&test,
		&proj,
		&["push", "--quiet", "--set-upstream", "origin", "main"],
	);
	test
}

#[test]
fn a_folder_records_its_git_repositories_when_it_starts() {
	let mut test = with_repository_unstarted("place git start");
	let started = test
		.nib(&["init", "--yes", "--message", "Start"])
		.expect("starts");
	assert!(
		started.contains("\n  new       proj, a Git repository"),
		"{started}"
	);
	assert!(!started.contains("README"), "{started}");
	let status = test.nib(&["status"]).expect("status");
	assert_eq!(status, "Nothing changed in the copy here\n");
	let listed = test.json(&["status", "--json"]);
	assert_eq!(listed["repositories"], serde_json::json!([]));
	assert_eq!(listed["only_here"], serde_json::json!([]));
}

#[test]
fn status_names_the_work_that_only_this_computer_holds() {
	let mut test = with_repository("place git work here");
	let proj = test.here.join("proj");
	write(&test.here, "proj/more.md", "More\n");
	git(&test, &proj, &["add", "more.md"]);
	git(&test, &proj, &["commit", "--quiet", "-m", "Not pushed"]);
	write(&test.here, "proj/draft.md", "Draft\n");
	let status = test.nib(&["status"]).expect("status");
	assert!(
		status.contains(
			"only here proj, a Git repository: changes not committed, 1 commit not pushed"
		),
		"{status}"
	);
	// Every folder that holds a repository, whatever it holds, and none of it as ignored.
	let shown = test.json(&["status", "--all"]);
	assert_eq!(shown["repositories_here"], serde_json::json!(["proj"]));
	assert_eq!(shown["only_here"][0]["path"], "proj");
	let listed = shown.to_string();
	assert!(!listed.contains("proj/"), "{listed}");
	assert!(!listed.contains("more.md"), "{listed}");
}

#[test]
fn status_leaves_a_repositorys_stashes_out_of_the_work_only_here() {
	let mut test = with_repository("place git stash");
	let proj = test.here.join("proj");
	write(&test.here, "proj/README.md", "Set aside\n");
	git(&test, &proj, &["stash", "--quiet"]);
	assert_ne!(git(&test, &proj, &["stash", "list"]), "");
	let listed = test.json(&["status", "--json"]);
	assert_eq!(listed["only_here"], serde_json::json!([]));
}

#[test]
fn a_commit_records_what_changed_of_a_repository_and_pin_pins_it() {
	let mut test = with_repository("place git commit");
	let proj = test.here.join("proj");
	git(
		&test,
		&proj,
		&["remote", "add", "backup", "git@example.invalid:me/proj.git"],
	);
	let committed = test.nib(&["commit", "-m", "Backup"]).expect("commits");
	assert!(
		committed
			.contains("\n  edited    proj, a Git repository's remotes, branch or pinned commit"),
		"{committed}"
	);
	// The repository's change counts, as the files' do.
	assert!(
		committed.starts_with("Committed 1 change as revision "),
		"{committed}"
	);
	let head = git(&test, &proj, &["rev-parse", "HEAD"]);
	let pinned = test.nib(&["commit", "--pin", "proj"]).expect("pins");
	assert_eq!(
		ids_hidden(&pinned),
		format!("Pinned proj at {}, as revision <id>\n", &head[..12])
	);
	let unpinned = test.nib(&["commit", "--unpin", "proj"]).expect("unpins");
	assert_eq!(ids_hidden(&unpinned), "Unpinned proj, as revision <id>\n");
	assert!(matches!(
		test.nib(&["commit", "--pin", "notes.md"]),
		Err(CliError::NoGitCommit(_) | CliError::Node(NodeError::NoRepository(_)))
	));
}

#[test]
fn the_log_show_and_diff_tell_what_changed_of_a_repository_s_record() {
	let mut test = with_repository("place git history");
	let proj = test.here.join("proj");
	let ssh = "git@example.invalid:me/proj.git";
	git(&test, &proj, &["remote", "set-url", "origin", ssh]);
	let heading = "edited    proj, a Git repository's remotes, branch or pinned commit\n";
	let lines = format!(
		"-remote origin https://example.invalid/proj.git\n+remote origin {ssh}\n branch main -> origin/main\n"
	);
	// Before the commit, as it would record it.
	let diff = test.nib(&["diff"]).expect("diffs");
	assert!(diff.starts_with(heading), "{diff}");
	assert!(diff.ends_with(&lines), "{diff}");
	assert_eq!(test.nib(&["diff", "--", "proj"]).expect("diffs"), diff);
	assert_eq!(
		test.nib(&["diff", "--", "notes.md"]).expect("diffs"),
		"No differences\n"
	);
	test.nib(&["commit", "-m", "Take proj over SSH"])
		.expect("commits");
	assert_eq!(test.nib(&["diff"]).expect("diffs"), "No differences\n");

	let log = test.nib(&["log"]).expect("logs");
	assert!(log.contains(&format!("\n  {heading}")), "{log}");
	assert!(
		log.contains("\n  new       proj, a Git repository\n"),
		"{log}"
	);
	let log = test.json(&["log"]);
	assert_eq!(log[0]["changes"], serde_json::json!([]));
	assert_eq!(
		log[0]["repositories"],
		serde_json::json!([{ "path": "proj", "change": "edited" }])
	);
	assert_eq!(
		test.json(&["log", "proj"]).as_array().map(Vec::len),
		Some(2)
	);

	let revision = log[0]["revision"].as_str().expect("a commit").to_owned();
	let shown = test.nib(&["show", &revision]).expect("shows");
	assert!(shown.contains(&format!("\n{heading}")), "{shown}");
	assert!(shown.ends_with(&lines), "{shown}");
	let shown = test.json(&["show", &revision]);
	let diff = &shown["diff"][0];
	assert_eq!(diff["path"], "proj");
	assert_eq!(diff["repository"], true);
	assert!(
		diff["patch"]
			.as_str()
			.is_some_and(|patch| patch.ends_with(&lines)),
		"{diff}"
	);
	// A revert names what it leaves.
	let reverted = test.nib(&["revert", &revision]).expect("reverts");
	assert!(reverted.starts_with("skipped   proj: "), "{reverted}");
}

#[test]
fn status_and_diff_tell_that_the_space_s_only_repository_is_gone() {
	let mut test = with_repository("place git gone");
	fs::remove_dir_all(test.here.join("proj")).expect("deletes");
	let status = test.nib(&["status"]).expect("status");
	assert!(
		status.contains("deleted   proj, a Git repository\n"),
		"{status}"
	);
	let diff = test.nib(&["diff"]).expect("diffs");
	assert!(
		diff.starts_with("deleted   proj, a Git repository\n"),
		"{diff}"
	);
	let committed = test.nib(&["commit", "-m", "Gone"]).expect("commits");
	assert!(
		committed.contains("deleted   proj, a Git repository\n"),
		"{committed}"
	);
}

/// The folders of the copies of a library, which its folder holds.
fn replicas(library: &Path) -> Vec<PathBuf> {
	(fs::read_dir(library.join(".nib/replicas")).expect("lists"))
		.map(|replica| replica.expect("reads").path())
		.collect()
}

/// The repository `proj` of a test's place gone, as on a computer that never had it: its
/// folder, and the index of copies with it.
fn as_never_cloned(test: &Test) {
	fs::remove_dir_all(test.here.join("proj")).expect("deletes");
	for replica in replicas(&test.here) {
		let index = replica.join("places.sqlite");
		if index.exists() {
			fs::remove_file(index).expect("loses the index");
		}
	}
}

#[test]
fn update_clones_a_repository_this_copy_lacks_once_the_person_agrees() {
	let mut test = with_repository("place git clone");
	as_never_cloned(&test);
	let listed = test
		.nib(&["pull", "--no-sync", "--no-clone"])
		.expect("updates");
	assert!(
		listed.contains(
			"to clone  proj, from https://example.invalid/proj.git (origin), recorded by"
		),
		"{listed}"
	);
	assert!(listed.contains("nib pull --clone clones it"), "{listed}");
	assert!(!test.here.join("proj").exists());
	// Asked, the person says no, then yes.
	test.answers = Some(["n"].into_iter().collect());
	test.nib(&["pull", "--no-sync"]).expect("updates");
	assert!(!test.here.join("proj").exists());
	test.answers = Some(["y"].into_iter().collect());
	let cloned = test.nib(&["pull", "--no-sync"]).expect("updates");
	assert!(cloned.contains("cloned    proj"), "{cloned}");
	assert!(
		test.questions
			.iter()
			.any(|question| question.contains("proj from https://example.invalid/proj.git"))
	);
	let proj = test.here.join("proj");
	assert_eq!(
		fs::read_to_string(proj.join("README.md")).expect("reads"),
		"Proj\n"
	);
	assert_eq!(
		git(&test, &proj, &["config", "--get", "remote.origin.url"]),
		"https://example.invalid/proj.git"
	);
	assert_eq!(git(&test, &proj, &["branch", "--show-current"]), "main");
	// It works where it is now, though Git cloned it elsewhere, and leaves nothing there.
	assert_eq!(git(&test, &proj, &["status", "--porcelain"]), "");
	git(&test, &proj, &["fetch", "--quiet", "origin"]);
	git(&test, &proj, &["fsck", "--strict"]);
	assert_eq!(clones_beside(&test), 0);
	// Not listed again.
	let again = test.nib(&["pull", "--no-sync"]).expect("updates");
	assert!(!again.contains("proj"), "{again}");
}

#[test]
fn a_branch_that_no_remote_has_is_cloned_as_the_remote_s_own() {
	let mut test = with_repository("place git branch not pushed");
	let proj = test.here.join("proj");
	git(&test, &proj, &["switch", "--quiet", "--create", "feature"]);
	test.nib(&["commit", "-m", "Feature"]).expect("commits");
	as_never_cloned(&test);
	let cloned = test
		.nib(&["pull", "--no-sync", "--clone"])
		.expect("updates");
	assert!(cloned.contains("cloned    proj"), "{cloned}");
	assert_eq!(git(&test, &proj, &["branch", "--show-current"]), "main");
}

#[test]
fn a_branch_named_otherwise_on_its_remote_is_cloned_by_its_name_there() {
	let mut test = with_repository("place git branch named otherwise");
	let proj = test.here.join("proj");
	git(&test, &proj, &["switch", "--quiet", "--create", "fix/x"]);
	// Not pushed yet, it follows nothing; nor does it follow a pull request, which is no
	// branch.
	let diff = test.nib(&["diff"]).expect("diffs");
	assert!(
		diff.ends_with("\n-branch main -> origin/main\n+branch fix/x\n"),
		"{diff}"
	);
	git(&test, &proj, &["config", "branch.fix/x.remote", "origin"]);
	git(
		&test,
		&proj,
		&["config", "branch.fix/x.merge", "refs/pull/1/head"],
	);
	assert_eq!(test.nib(&["diff"]).expect("diffs"), diff);
	write(&test.here, "proj/fix.md", "Fix\n");
	git(&test, &proj, &["add", "fix.md"]);
	git(&test, &proj, &["commit", "--quiet", "-m", "Fix"]);
	git(
		&test,
		&proj,
		&["push", "--quiet", "--set-upstream", "origin", "fix/x:bug"],
	);
	let diff = test.nib(&["diff"]).expect("diffs");
	assert!(diff.ends_with("\n+branch fix/x -> origin/bug\n"), "{diff}");
	test.nib(&["commit", "-m", "Fix x"]).expect("commits");
	as_never_cloned(&test);
	let cloned = test
		.nib(&["pull", "--no-sync", "--clone"])
		.expect("updates");
	assert!(cloned.contains("cloned    proj"), "{cloned}");
	assert!(proj.join("fix.md").exists());
	assert_eq!(git(&test, &proj, &["branch", "--show-current"]), "fix/x");
	assert_eq!(
		git(&test, &proj, &["rev-parse", "--abbrev-ref", "@{upstream}"]),
		"origin/bug"
	);
	assert_eq!(test.nib(&["diff"]).expect("diffs"), "No differences\n");
	// A name that differs in case alone is another too, also where files take it for one.
	git(&test, &proj, &["push", "--quiet", "origin", "fix/x:CASE"]);
	git(&test, &proj, &["fetch", "--quiet", "origin"]);
	git(
		&test,
		&proj,
		&[
			"switch",
			"--quiet",
			"--create",
			"case",
			"--track",
			"origin/CASE",
		],
	);
	test.nib(&["commit", "-m", "Case"]).expect("commits");
	as_never_cloned(&test);
	let cloned = test
		.nib(&["pull", "--no-sync", "--clone"])
		.expect("updates");
	assert!(cloned.contains("cloned    proj"), "{cloned}");
	assert_eq!(git(&test, &proj, &["branch", "--show-current"]), "case");
}

#[test]
fn a_clone_that_fails_leaves_nothing_behind() {
	let mut test = with_repository("place git clone fails");
	let proj = test.here.join("proj");
	write(&test.here, "proj/local.md", "Only here\n");
	git(&test, &proj, &["add", "local.md"]);
	git(&test, &proj, &["commit", "--quiet", "-m", "Not pushed"]);
	test.nib(&["commit", "--pin", "proj"]).expect("pins");
	as_never_cloned(&test);
	let failed = test
		.nib(&["pull", "--no-sync", "--clone"])
		.expect("updates");
	assert!(failed.contains("could not clone proj"), "{failed}");
	assert!(!proj.exists());
	assert_eq!(clones_beside(&test), 0);
}

#[test]
fn a_clone_reads_its_long_paths_where_it_is_then() {
	let mut test = with_repository("place git long");
	let proj = test.here.join("proj");
	let long = format!(
		"{0}/{0}/{0}/{0}/{0}/long.txt",
		"a-folder-of-fifty-".repeat(3)
	);
	write(&test.here, &format!("proj/{long}"), "long\n");
	let settings = ["-c", "core.longpaths=true"];
	for arguments in [
		&["add", "."][..],
		&["commit", "--quiet", "-m", "Long"],
		&["push", "--quiet"],
	] {
		git(&test, &proj, &[&settings, arguments].concat());
	}
	test.nib(&["commit", "-m", "Long"]).expect("commits");
	as_never_cloned(&test);
	let cloned = test
		.nib(&["pull", "--no-sync", "--clone"])
		.expect("updates");
	assert!(cloned.contains("cloned    proj"), "{cloned}");
	assert_eq!(
		fs::read_to_string(proj.join(&long)).expect("reads"),
		"long\n"
	);
	assert_eq!(git(&test, &proj, &["status", "--porcelain"]), "");
	// Git says no more than a warning of a path too long for it: an edit shows that it reads
	// the file.
	write(&test.here, &format!("proj/{long}"), "long, edited\n");
	git(&test, &proj, &["add", "."]);
	assert_eq!(
		git(&test, &proj, &["status", "--porcelain"]),
		format!("M  {long}")
	);
}

/// How many hidden folders that Git clones into are in a test's place.
fn clones_beside(test: &Test) -> usize {
	fs::read_dir(&test.here)
		.expect("lists")
		.map(|entry| entry.expect("an entry").file_name())
		.filter(|name| name.to_string_lossy().starts_with(".nib-clone-"))
		.count()
}

#[test]
fn a_move_or_a_clone_says_what_came_into_its_place_and_leaves_it() {
	let mut test = with_repository("place git raced");
	let root = resolved_path(&test.here).expect("resolves");
	let arrives = |path: &str| {
		let place = root.join(path);
		let at = place.clone();
		before_placing_at(&place, move || fs::write(at, "mine").expect("writes"));
		place
	};
	let place = arrives("plan.md");
	let refused = test
		.nib(&["mv", "notes.md", "plan.md"])
		.expect_err("its place is taken");
	let says = format!("{} exists already", place.display());
	assert!(refused.to_string().contains(&says), "{refused}");
	assert_eq!(fs::read_to_string(&place).expect("reads"), "mine");
	assert_eq!(
		fs::read_to_string(root.join("notes.md")).expect("reads"),
		"# Notes\n"
	);

	as_never_cloned(&test);
	let place = arrives("proj");
	let failed = test
		.nib(&["pull", "--no-sync", "--clone"])
		.expect("updates");
	let says = format!("{} exists already", place.display());
	assert!(
		failed.contains("could not clone proj") && failed.contains(&says),
		"{failed}"
	);
	assert_eq!(fs::read_to_string(&place).expect("reads"), "mine");
	assert_eq!(clones_beside(&test), 0);
}

#[test]
fn a_folder_keeps_its_env_as_a_secret_file_read_with_the_secrets_alone() {
	let mut test = library("place secrets");
	let here = test.here.clone();
	write(&here, "notes.md", "# Notes\n");
	write(&here, ".env", "TOKEN=s3ntinel\n");
	// The library's first secret sets up its secrets, with a passphrase of their own.
	test.passphrases = ["secrets passphrase", "secrets passphrase"].into();
	let started = test.nib(&["init", "--yes"]).expect("starts");
	assert!(started.contains("\n  secret    .env"), "{started}");
	assert!(started.contains("2 files"), "{started}");

	// A later edit is a secret file's, which needs the passphrase to commit.
	write(&here, ".env", "TOKEN=again\n");
	let status = test.nib(&["status"]).expect("status");
	assert!(status.contains("edited    .env"), "{status}");
	assert!(status.contains("secret    .env"), "{status}");
	assert!(matches!(
		test.nib(&["commit"]),
		Err(CliError::Node(NodeError::SecretsNeeded(_)))
	));
	let left = test
		.nib(&["commit", "--leave-secrets"])
		.expect("commits the rest");
	assert!(left.contains("\n  left      .env"), "{left}");
	test.passphrases = ["secrets passphrase"].into();
	let committed = test.nib(&["commit"]).expect("commits");
	assert!(committed.contains("\n  secret    .env"), "{committed}");

	// Its lines show only when asked for.
	write(&here, ".env", "TOKEN=third\n");
	let diff = test.nib(&["diff"]).expect("diffs");
	assert!(diff.contains("edited    .env"), "{diff}");
	assert!(!diff.contains("TOKEN"), "{diff}");
	test.passphrases = ["secrets passphrase"].into();
	let shown = test.nib(&["diff", "--secrets"]).expect("diffs");
	assert!(shown.contains("+TOKEN=third"), "{shown}");
	assert!(matches!(
		test.nib(&["blame", ".env"]),
		Err(CliError::Node(NodeError::SecretLines(_)))
	));

	// The status names the secret files, and the ordinary ones that look secret, when asked:
	// a file taken in as ordinary on purpose, such as a public certificate, is not named in
	// every status.
	write(&here, "public.pem", "public\n");
	test.nib(&["commit", "--ordinary", "public.pem", "--leave-secrets"])
		.expect("commits");
	let status = test.nib(&["status"]).expect("status");
	assert!(!status.contains("public.pem"), "{status}");
	let listed = test.nib(&["status", "--secrets"]).expect("lists");
	assert!(listed.contains("secret    .env"), "{listed}");
	assert!(
		listed.contains("ordinary  public.pem, which looks secret: nib commit --secret public.pem"),
		"{listed}"
	);
	let listed = test.json(&["status", "--secrets"]);
	assert_eq!(listed["secret"][0], ".env");
	assert_eq!(listed["looking_secret"][0], "public.pem");
}

#[test]
fn a_folder_of_another_space_takes_its_first_secret_file_as_the_personal_space_s_would() {
	let mut test = library("place secrets in a space");
	let top = test.here.clone();
	test.nib(&["space", "new", "Rig"]).expect("makes");
	test.nib(&["space", "new", "Work"]).expect("makes");
	test.here = top.join("rig");
	write(&test.here, "notes.md", "# Notes\n");
	write(&test.here, ".nibsecret", "power-switch/wifi.env\n");
	test.nib(&["--space", "Rig", "init", "--yes"])
		.expect("starts");
	// The library's first secret sets up its secrets, and the space's with them.
	write(&test.here, "power-switch/wifi.env", "PASSWORD=s3ntinel\n");
	test.passphrases = ["secrets passphrase", "secrets passphrase"].into();
	let committed = test.nib(&["commit"]).expect("commits");
	assert!(
		committed.contains("\n  secret    power-switch/wifi.env"),
		"{committed}"
	);
	// In a space that has none yet, the passphrase of the locked secrets is enough.
	test.here = top.join("work");
	write(&test.here, "notes.md", "# Notes\n");
	test.nib(&["--space", "Work", "init", "--yes"])
		.expect("starts");
	write(&test.here, ".env", "TOKEN=s3ntinel\n");
	test.passphrases = ["secrets passphrase"].into();
	let committed = test.nib(&["commit"]).expect("commits");
	assert!(committed.contains("\n  secret    .env"), "{committed}");
}

#[test]
fn update_asks_before_it_moves_a_secret_file_where_another_device_moved_it() {
	let mut test = library("place secret moved");
	let here = test.here.clone();
	write(&here, "notes.md", "# Notes\n");
	write(&here, ".env", "TOKEN=s3ntinel\n");
	test.passphrases = ["secrets passphrase", "secrets passphrase"].into();
	test.nib(&["init", "--yes"]).expect("starts");
	test.nib(&["edit", ".env", "org.nibkeep.name=env.txt"])
		.expect("renames it, as another device may");
	let held = test.nib(&["pull", "--no-sync"]).expect("updates");
	assert!(held.contains("held      .env -> env.txt"), "{held}");
	assert!(here.join(".env").exists());
	// At a terminal, it asks for the secrets, and whether to write the move.
	test.answers = Some(["y"].into());
	test.passphrases = ["secrets passphrase"].into();
	let moved = test.nib(&["pull", "--no-sync"]).expect("updates");
	assert_eq!(test.questions.len(), 1, "{:?}", test.questions);
	assert!(moved.contains("moved     env.txt, from .env"), "{moved}");
	assert!(here.join("env.txt").exists());
}

#[test]
fn commands_find_a_folder_by_its_name_among_those_with_commits_alone() {
	let mut test = library("place named as its space");
	let top = test.here.clone();
	test.nib(&["space", "new", "Notes"]).expect("makes");
	test.here = top.join("notes");
	write(&test.here, "plan.md", "Plan\n");
	test.nib(&["--space", "Notes", "init", "--yes", "--message", "Start"])
		.expect("starts");
	test.here = top.clone();
	// The space's own record and the name the personal space keeps for it share the folder's
	// name, in any case: only the folder is a folder.
	let log = test.nib(&["log", "--folder", "NOTES"]).expect("finds it");
	assert!(log.contains("Start"), "{log}");
	let revision = test.json(&["log", "--folder", "notes"])[0]["revision"]
		.as_str()
		.expect("a revision")
		.to_owned();
	let picture = top.join("picture");
	let written = test
		.nib(&[
			"clone",
			"notes",
			picture.to_str().expect("UTF-8"),
			"-r",
			&revision,
		])
		.expect("writes");
	assert!(written.starts_with("Wrote 1 file into"), "{written}");
	assert_eq!(
		fs::read_to_string(picture.join("plan.md")).expect("reads"),
		"Plan\n"
	);
	// What is no folder is not taken for one.
	assert!(matches!(
		test.nib(&["log", "--folder", "Ada"]),
		Err(CliError::Node(NodeError::NotAFolder(_)))
	));
	assert!(matches!(
		test.nib(&["clone", "nowhere"]),
		Err(CliError::Node(NodeError::NoEntity(_)))
	));
}

/// A time after the tests' changes, for pairing and syncing.
fn later() -> u64 {
	nibkeep_testkit::millis_at("2026-10-12", 11, 0)
}

/// A test's library, opened as nib opens it, with the mock keystore.
fn open(test: &Test) -> nibkeep_node::Library {
	nibkeep_node::Library::open(&test.here.join(".nib"), &nibkeep_node::Unlocker::Keystore)
		.expect("opens")
}

#[test]
fn a_device_that_asked_for_the_secrets_writes_the_rest_of_a_folder_and_is_told_where_to_get_them() {
	let mut laptop = library("place secrets not given laptop");
	let top = laptop.here.clone();
	laptop.nib(&["space", "new", "Notes"]).expect("makes");
	laptop.here = top.join("notes");
	write(&laptop.here, "plan.md", "Plan\n");
	write(&laptop.here, ".env", "TOKEN=s3ntinel\n");
	laptop.passphrases = ["laptop secrets", "laptop secrets"].into();
	laptop
		.nib(&["--space", "Notes", "init", "--yes", "--message", "Start"])
		.expect("starts");
	laptop.here = top;
	let laptop_id = laptop.json(&["device", "list"])[0]["id"]
		.as_str()
		.expect("an ID")
		.to_owned();

	// The desk joins and asks for the secrets, as nib init --join --secrets does, before the
	// space has arrived; the laptop gives nobody the secrets while they are locked there.
	let mut desk = Test::with_keystore("place secrets not given desk");
	crate::common::pair_on_localhost(
		&mut open(&laptop),
		&desk.here.join(".nib"),
		("desk", None),
		&nibkeep_node::NewProtection::Keystore {
			service: nibkeep_node::KEYSTORE_SERVICE,
		},
		later(),
		&mut nibkeep_testkit::TestRng::new("pairing the desk"),
	);
	desk.passphrases = ["desk secrets", "desk secrets"].into();
	desk.nib(&["secret", "ask", &laptop_id[..8]]).expect("asks");
	// The first sync takes the space, the second brings what it holds.
	crate::common::sync_on_localhost(&desk, &laptop, later);
	crate::common::sync_on_localhost(&desk, &laptop, later);
	let desk_id = desk.json(&["device", "list"])[0]["id"]
		.as_str()
		.expect("an ID")
		.to_owned();
	let listed = desk.nib(&["device", "list"]).expect("lists");
	assert!(
		listed.contains(
			"(this one; asked for the secrets: a device that holds them gives them with nib secret give)"
		),
		"{listed}"
	);

	// At a terminal, the clone asks for no passphrase, as the desk holds no secrets yet: it
	// writes the rest, and says where to give them.
	desk.answers = Some(std::collections::VecDeque::new());
	let asked = desk.asked;
	let notes = desk.here.join("notes");
	let cloned = desk
		.nib(&["clone", "notes", notes.to_str().expect("UTF-8")])
		.expect("writes the rest");
	assert_eq!(desk.asked, asked, "{cloned}");
	assert!(cloned.starts_with("Wrote 1 file into"), "{cloned}");
	assert!(cloned.contains("\nsealed    .env: "), "{cloned}");
	assert!(
		cloned.contains(&format!(
			"This device asked for the secrets, and was not given them yet: on nib on laptop, run nib secret give {}; nib pull writes the secret files once they have arrived.",
			&desk_id[..8]
		)),
		"{cloned}"
	);
	assert_eq!(
		fs::read_to_string(notes.join("plan.md")).expect("reads"),
		"Plan\n"
	);
	assert!(!notes.join(".env").exists());
	// A pull says so too, and asks nothing.
	let top = desk.here.clone();
	desk.here = notes.clone();
	let pulled = desk.nib(&["pull", "--no-sync"]).expect("updates");
	assert!(
		pulled.contains("This device asked for the secrets, and was not given them yet"),
		"{pulled}"
	);
	assert_eq!(desk.asked, asked, "{pulled}");
	desk.here = top;

	// The laptop gives them, the space's with them, as the desk stated its key there once
	// the space arrived; the next pull, with the desk's own passphrase, writes the file.
	crate::common::sync_on_localhost(&desk, &laptop, later);
	let listed = laptop.nib(&["device", "list"]).expect("lists");
	assert!(
		listed.contains(&format!(
			"asks for the secrets: nib secret give {} gives them",
			&desk_id[..8]
		)),
		"{listed}"
	);
	laptop.passphrases = ["laptop secrets"].into();
	laptop.nib(&["secret", "give", "desk"]).expect("gives");
	crate::common::sync_on_localhost(&desk, &laptop, later);
	desk.here = notes.clone();
	desk.passphrases = ["desk secrets"].into();
	let pulled = desk.nib(&["pull", "--no-sync"]).expect("updates");
	assert_eq!(desk.asked, asked + 1, "{pulled}");
	assert!(!pulled.contains("not given them yet"), "{pulled}");
	assert_eq!(
		fs::read_to_string(notes.join(".env")).expect("reads"),
		"TOKEN=s3ntinel\n"
	);
}

#[test]
fn a_device_that_never_asked_for_the_secrets_is_told_how_to_ask() {
	let mut laptop = library("place secrets never asked laptop");
	write(&laptop.here, "plan.md", "Plan\n");
	write(&laptop.here, ".env", "TOKEN=s3ntinel\n");
	laptop.passphrases = ["laptop secrets", "laptop secrets"].into();
	laptop
		.nib(&["init", "--yes", "--message", "Start"])
		.expect("starts");
	let laptop_id = laptop.json(&["device", "list"])[0]["id"]
		.as_str()
		.expect("an ID")
		.to_owned();
	let mut desk = Test::with_keystore("place secrets never asked desk");
	crate::common::pair_on_localhost(
		&mut open(&laptop),
		&desk.here.join(".nib"),
		("desk", None),
		&nibkeep_node::NewProtection::Keystore {
			service: nibkeep_node::KEYSTORE_SERVICE,
		},
		later(),
		&mut nibkeep_testkit::TestRng::new("pairing the desk that never asks"),
	);
	let notes = desk.here.join("notes");
	let folder = laptop.json(&["status"])["folder"]
		.as_str()
		.expect("the folder's ID")
		.to_owned();
	let cloned = desk
		.nib(&["clone", &folder, notes.to_str().expect("UTF-8")])
		.expect("writes the rest");
	assert!(cloned.contains("\nsealed    .env: "), "{cloned}");
	assert!(
		cloned.contains(&format!(
			"Another device holds the secrets: nib secret ask {} asks for them; nib pull writes the secret files once they have arrived.",
			&laptop_id[..8]
		)),
		"{cloned}"
	);
}

#[test]
fn a_version_s_history_says_when_its_file_was_last_modified() {
	let mut test = with_folder("place modified");
	let history = test.json(&["history", "notes.md", "std.content"]);
	let version = &history["fields"][0]["values"][0];
	let modified = version["modified"].as_str().expect("an hour ago");
	let shown = (test.nib(&["history", "notes.md", "std.content"])).expect("shows");
	let note = format!("the file last modified {modified}");
	assert!(shown.contains(&note), "{shown}");
	// One saved just now needs no other time than its version's.
	fs::write(test.here.join("notes.md"), "# Notes, edited\n").expect("writes");
	test.nib(&["commit", "-m", "Edited"]).expect("commits");
	let history = test.json(&["history", "notes.md", "std.content"]);
	let version = &history["fields"][0]["values"][1];
	assert!(version["modified"].is_null(), "{version}");
}

#[test]
fn a_folder_is_live_from_init_or_as_mode_sets_it() {
	let mut test = library("place live");
	let here = test.here.clone();
	write(&here, "notes.md", "# Notes\n");
	let started = test.nib(&["init", "--yes", "--live"]).expect("starts");
	assert!(
		started.contains("\nLive, but no program syncs this library now"),
		"{started}"
	);
	let status = |test: &mut Test| {
		let printed = test.nib(&["--json", "status"]).expect("prints");
		let status: serde_json::Value = serde_json::from_str(&printed).expect("JSON");
		status["mode"].as_str().expect("a mode").to_owned()
	};
	assert_eq!(status(&mut test), "live");
	assert_eq!(
		test.nib(&["status"]).expect("prints"),
		"Nothing changed in the copy here\nLive, but no program syncs this library now, so nothing is recorded or written: nib sync --at-login on has one do it from every login\n"
	);
	let set = test.nib(&["mode", "commits"]).expect("sets");
	assert!(set.starts_with("By commits: nib commit records"), "{set}");
	assert_eq!(test.nib(&["mode"]).expect("prints"), set);
	assert_eq!(status(&mut test), "commits");
	let set = test.nib(&["--json", "mode", "live"]).expect("sets");
	let set: serde_json::Value = serde_json::from_str(&set).expect("JSON");
	assert_eq!(set["mode"], "live");
	assert_eq!(set["synced_by"], serde_json::Value::Null);

	// A commit there takes what is saved and not recorded yet, and names the state.
	write(&here, "notes.md", "# Notes\n\nOne.\n");
	let committed = test
		.nib(&["commit", "--message", "The first notes"])
		.expect("commits");
	assert!(committed.contains("notes.md"), "{committed}");
	assert_eq!(status(&mut test), "live");
	// What a live folder saves outside commits, the log names as saved.
	let log = test.nib(&["log"]).expect("prints");
	let entries: Vec<&str> = (log.lines())
		.filter(|line| !line.is_empty() && !line.starts_with(' '))
		.map(|line| line.split_once("  ").expect("a time").0)
		.collect();
	assert!(entries[0].starts_with("revision "), "{log}");
	assert_eq!(entries[1], "saved", "{log}");

	// A picture of the past is no place, so it is not live.
	let past = [
		"nib",
		"clone",
		"notes",
		"past",
		"--live",
		"--as-of",
		"2026-01-01",
	];
	assert!(Cli::try_parse_from(past).is_err());
	// Outside a place, there is no mode.
	test.here = here.parent().expect("a folder").to_path_buf();
	assert!(test.nib(&["mode"]).is_err());
}
