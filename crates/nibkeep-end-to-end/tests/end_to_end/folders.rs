//! Folders on two computers ([technical design: places by commits]): a folder of files and Git repositories
//! that one computer starts and the other writes, with its repositories cloned from where
//! they come from; and commits made apart on both, which compete until one settles them.
//!
//! [technical design: places by commits]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#155-places-by-commits

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use nibkeep_end_to_end::{Device, EndToEnd, Ran, str};

use crate::common::{paired, pairing_alone, synced};

/// Writes a file, with the folders it is in.
fn write(root: &Path, path: &str, content: &[u8]) {
	let path = root.join(path);
	fs::create_dir_all(path.parent().expect("a folder")).expect("makes folders");
	fs::write(&path, content).expect("writes");
}

/// Every file in a folder and the folders in it, by its path, with its content; but what
/// Git and NibKeep keep of their own.
fn files(root: &Path) -> BTreeMap<String, Vec<u8>> {
	let mut files = BTreeMap::new();
	let mut folders = vec![root.to_owned()];
	while let Some(folder) = folders.pop() {
		for entry in fs::read_dir(&folder).expect("lists") {
			let path = entry.expect("an entry").path();
			let name = path.file_name().expect("a name");
			if name == ".git" || name == ".nib" {
				continue;
			}
			if path.is_dir() {
				folders.push(path);
				continue;
			}
			let relative = path
				.strip_prefix(root)
				.expect("in the folder")
				.to_string_lossy()
				.replace('\\', "/");
			files.insert(relative, fs::read(&path).expect("reads"));
		}
	}
	files
}

/// Runs nib in the folder's copy on a device.
fn in_folder(device: &Device, folder: &Path, arguments: &[&str]) -> Ran {
	let mut command = device.command(arguments);
	command.current_dir(folder);
	device.run(command)
}

/// What the device's Git prints, trimmed.
fn git(device: &Device, folder: &Path, arguments: &[&str]) -> String {
	device.git(folder, arguments).ok().stdout.trim().to_owned()
}

/// A bare repository in the test's folder, which the devices' Git reaches at
/// `https://example.invalid/NAME.git`, with or without a token in the address, as it would
/// reach a server. Their settings allow a clone from a folder, as Git else refuses one here.
fn server(test: &EndToEnd, devices: &[&Device], name: &str) {
	let repository = test.folder().join("server").join(format!("{name}.git"));
	fs::create_dir_all(&repository).expect("makes a folder");
	let first = devices.first().expect("a device that reaches the server");
	first.git(&repository, &["init", "--quiet", "--bare"]).ok();
	// As Git's settings write a path: with slashes on Windows too, and quotes and
	// backslashes escaped.
	let path = repository.to_string_lossy();
	let path = if cfg!(windows) {
		path.replace('\\', "/")
	} else {
		path.replace('\\', "\\\\")
	};
	let at = path.replace('"', "\\\"");
	for device in devices {
		device.git_config(&format!(
			"[url \"{at}\"]\n\tinsteadOf = https://example.invalid/{name}.git\n\tinsteadOf = https://ada:secret-token@example.invalid/{name}.git\n[protocol \"file\"]\n\tallow = always\n"
		));
	}
}

/// A Git repository at `folder` on `main`, with a first commit, pushed to its server through
/// an address with a token in it.
fn repository(device: &Device, folder: &Path, name: &str) {
	write(folder, "README.md", format!("{name}\n").as_bytes());
	device.git(folder, &["init", "--quiet"]).ok();
	device.git(folder, &["add", "README.md"]).ok();
	device
		.git(folder, &["commit", "--quiet", "-m", "First"])
		.ok();
	let address = format!("https://ada:secret-token@example.invalid/{name}.git");
	device
		.git(folder, &["remote", "add", "origin", &address])
		.ok();
	device
		.git(
			folder,
			&["push", "--quiet", "--set-upstream", "origin", "main"],
		)
		.ok();
}

#[test]
#[ignore = "end-to-end: cargo end-to-end"]
fn a_folder_and_its_git_repositories_reach_the_other_computer() {
	let test = EndToEnd::new("place written elsewhere");
	// Recorded by no device, as the test checks as it ends.
	test.secret("secret-token");
	let (laptop, desktop) = paired(&test);
	server(&test, &[&laptop, &desktop], "proj");
	server(&test, &[&laptop, &desktop], "tools");

	// The laptop starts a folder of notes and a repository.
	let notes = laptop.library().join("notes");
	write(&notes, "notes.md", b"# Notes\n");
	write(&notes, "docs/plan.md", b"Plan\n");
	repository(&laptop, &notes.join("proj"), "proj");
	laptop
		.nib(&["init", "notes", "--yes", "--message", "Start"])
		.ok()
		.stdout_eq(str![[r#"
Added the folder notes, kept in [ROOT]/laptop/library/notes: 2 files, committed as revision [SHORT_ID]
  new       proj, a Git repository

"#]]);
	synced(&laptop, &desktop).ok();

	// The desktop writes it, and clones the repository from its server, by the address
	// without the token, which no device records.
	desktop
		.nib(&["clone", "notes", "notes", "--clone"])
		.ok()
		.stdout_eq(str![[r#"
Wrote 2 files into [ROOT]/desktop/library/notes, which is this device's copy of it
cloned    proj, from https://example.invalid/proj.git (origin), recorded by laptop

"#]]);
	let on_desktop = desktop.library().join("notes");
	assert_eq!(files(&on_desktop), files(&notes));
	assert_eq!(
		git(&desktop, &on_desktop.join("proj"), &["rev-parse", "HEAD"]),
		git(&laptop, &notes.join("proj"), &["rev-parse", "HEAD"])
	);
	assert_eq!(
		git(
			&desktop,
			&on_desktop.join("proj"),
			&["config", "--get", "remote.origin.url"]
		),
		"https://example.invalid/proj.git"
	);
	in_folder(&desktop, &on_desktop, &["status"])
		.ok()
		.stdout_eq(str![[r#"
Nothing changed in the copy here

"#]]);

	// A repository that the laptop adds later is listed on the desktop, and cloned once the
	// person agrees.
	repository(&laptop, &notes.join("tools"), "tools");
	in_folder(&laptop, &notes, &["commit", "--message", "Tools"])
		.ok()
		.stdout_eq(str![[r#"
Committed 1 change as revision [SHORT_ID]
  new       tools, a Git repository

"#]]);
	synced(&laptop, &desktop).ok();
	in_folder(&desktop, &on_desktop, &["pull", "--no-sync", "--no-clone"])
		.ok()
		.stdout_eq(str![[r#"
to clone  tools, from https://example.invalid/tools.git (origin), recorded by laptop: nib pull --clone clones it

"#]]);
	in_folder(&desktop, &on_desktop, &["pull", "--no-sync", "--clone"])
		.ok()
		.stdout_eq(str![[r#"
cloned    tools, from https://example.invalid/tools.git (origin), recorded by laptop

"#]]);
	assert_eq!(files(&on_desktop), files(&notes));
	in_folder(&desktop, &on_desktop, &["status"])
		.ok()
		.stdout_eq(str![[r#"
Nothing changed in the copy here

"#]]);
}

#[test]
#[ignore = "end-to-end: cargo end-to-end"]
fn a_folder_outside_the_librarys_folder_finds_the_library_on_both_computers() {
	let test = EndToEnd::new("place outside the library");
	let (laptop, desktop) = paired(&test);

	// The laptop makes a folder outside the library's folder one of the space, from the
	// library's folder, and works in it without naming the library.
	let notes = laptop.folder().join("projects").join("notes");
	write(&notes, "notes.md", b"# Notes\n");
	laptop
		.nib(&[
			"init",
			notes.to_str().expect("UTF-8"),
			"--yes",
			"--message",
			"Start",
		])
		.ok()
		.stdout_eq(str![[r#"
Added the folder notes, kept in [ROOT]/laptop/projects/notes: 1 file, committed as revision [SHORT_ID]
Wrote .nib into it, which tells nib there which library to use

"#]]);
	write(&notes, "plan.md", b"Plan\n");
	in_folder(&laptop, &notes, &["commit", "--message", "Plan"])
		.ok()
		.stdout_eq(str![[r#"
Committed 1 change as revision [SHORT_ID]
  new       plan.md

"#]]);
	synced(&laptop, &desktop).ok();

	// The desktop writes it outside its library's folder too.
	let on_desktop = desktop.folder().join("projects").join("notes");
	desktop
		.nib(&["clone", "notes", on_desktop.to_str().expect("UTF-8")])
		.ok()
		.stdout_eq(str![[r#"
Wrote 2 files into [ROOT]/desktop/projects/notes, which is this device's copy of it
Wrote .nib into it, which tells nib there which library to use

"#]]);
	assert_eq!(files(&on_desktop), files(&notes));
	in_folder(&desktop, &on_desktop, &["status"])
		.ok()
		.stdout_eq(str![[r#"
Nothing changed in the copy here

"#]]);
}

#[test]
#[ignore = "end-to-end: cargo end-to-end"]
fn a_folder_written_into_a_folder_that_holds_files_keeps_them() {
	let test = EndToEnd::new("place written over files");
	let (laptop, desktop) = paired(&test);
	let notes = laptop.library().join("notes");
	write(&notes, "notes.md", b"# Notes\n");
	write(&notes, "plan.md", b"Plan\n");
	write(&notes, "todo.md", b"Todo\n");
	laptop
		.nib(&["init", "notes", "--yes", "--message", "Start"])
		.ok()
		.stdout_eq(str![[r#"
Added the folder notes, kept in [ROOT]/laptop/library/notes: 3 files, committed as revision [SHORT_ID]

"#]]);
	synced(&laptop, &desktop).ok();

	// The desktop has a folder of its own there already: one file as the space has it, one
	// that differs, and one the space does not have.
	let on_desktop = desktop.library().join("notes");
	write(&on_desktop, "notes.md", b"# Notes\n");
	write(&on_desktop, "plan.md", b"My plan\n");
	write(&on_desktop, "mine.md", b"Mine\n");
	desktop
		.nib(&["clone", "notes", "notes"])
		.ok()
		.stdout_eq(str![[r#"
Wrote 1 file into [ROOT]/desktop/library/notes, which is this device's copy of it
1 file there held the space's version already
differs   plan.md: kept as an edit; nib diff shows it, nib restore writes the space's version
1 file there is not in the space: the next commit adds it, unless .nibignore leaves it out

"#]]);
	in_folder(&desktop, &on_desktop, &["status"])
		.ok()
		.stdout_eq(str![[r#"
new       mine.md
edited    plan.md

"#]]);
	in_folder(&desktop, &on_desktop, &["restore", "plan.md"]).ok();
	let plan = || fs::read_to_string(on_desktop.join("plan.md")).expect("reads");
	assert_eq!(plan(), "Plan\n");
	// What it wrote over is kept as a save, and comes back.
	in_folder(&desktop, &on_desktop, &["log", "--saves", "plan.md"])
		.ok()
		.stdout_eq(str![[r#"
save:2  [TIME]  plan.md, 8 bytes

"#]]);
	in_folder(&desktop, &on_desktop, &["restore", "save:2"]).ok();
	assert_eq!(plan(), "My plan\n");
}

#[test]
#[ignore = "end-to-end: cargo end-to-end"]
fn what_a_computer_did_not_commit_comes_back_on_the_other() {
	let test = EndToEnd::new("drafts on the other computer");
	let (laptop, desktop) = paired(&test);
	let notes = laptop.library().join("notes");
	write(&notes, "notes.md", b"# Notes\n");
	laptop
		.nib(&["init", "notes", "--yes", "--message", "Start"])
		.ok();
	synced(&laptop, &desktop).ok();
	desktop.nib(&["clone", "notes", "notes"]).ok();
	let on_desktop = desktop.library().join("notes");

	// Edited and synced, but not committed.
	write(&notes, "notes.md", b"# Notes\nHalf done\n");
	write(&notes, "new.md", b"New\n");
	in_folder(&laptop, &notes, &["status"]).ok();
	synced(&laptop, &desktop).ok();

	in_folder(&desktop, &on_desktop, &["pull"]).ok();
	assert_eq!(
		fs::read_to_string(on_desktop.join("notes.md")).expect("reads"),
		"# Notes\n"
	);
	in_folder(&desktop, &on_desktop, &["log", "--saves"])
		.ok()
		.stdout_eq(str![[r#"
save:1@laptop  [TIME]  new.md, 4 bytes
save:2@laptop  [TIME]  notes.md, 18 bytes

"#]]);
	in_folder(&desktop, &on_desktop, &["restore", "save:1@laptop"]).ok();
	in_folder(&desktop, &on_desktop, &["restore", "save:2@laptop"]).ok();
	assert_eq!(files(&on_desktop), files(&notes));

	// Once it is committed there, nothing is left to bring back.
	in_folder(&laptop, &notes, &["commit", "--message", "Done"]).ok();
	synced(&laptop, &desktop).ok();
	in_folder(&desktop, &on_desktop, &["log", "--saves"])
		.ok()
		.stdout_eq(str![[r#"
No saves are kept

"#]]);
}

#[test]
#[ignore = "end-to-end: cargo end-to-end"]
fn a_folder_inside_another_and_a_whole_space_are_written_on_the_other_computer() {
	let test = EndToEnd::new("place inside a folder");
	let (laptop, desktop) = paired(&test);

	// The laptop puts its notes into a folder of a shared household, which it does not keep.
	laptop.nib(&["space", "new", "Household"]).ok();
	laptop
		.nib(&["--space", "Household", "new", "std.folder", "name=Work"])
		.ok();
	let notes = laptop.library().join("notes");
	write(&notes, "notes.md", b"# Notes\n");
	laptop
		.nib(&["init", "notes", "--in", "Work", "--yes"])
		.ok()
		.stdout_eq(str![[r#"
Added the folder notes, kept in [ROOT]/laptop/library/notes: 1 file, committed as revision [SHORT_ID]

"#]]);
	// The desktop learns of the new space, takes it, and then gets what is in it.
	for _ in 0..3 {
		synced(&laptop, &desktop).ok();
	}
	desktop
		.nib(&["log", "--folder", "Work/notes"])
		.ok()
		.stdout_eq(str![[r#"
revision [SHORT_ID]  [TIME]  Ada
  new       notes.md

"#]]);

	// The desktop writes the whole space, with the folders on the way, and adds to it.
	desktop
		.nib(&["clone", "Household"])
		.ok()
		.stdout_eq(str![[r#"
Wrote 1 file into [ROOT]/desktop/library/Household, which is this device's copy of it

"#]]);
	let household = desktop.library().join("Household");
	write(&household, "Work/notes/plan.md", b"Plan\n");
	write(&household, "list.txt", b"milk\n");
	in_folder(&desktop, &household, &["commit", "--message", "Plan"])
		.ok()
		.stdout_eq(str![[r#"
Committed 2 changes as revision [SHORT_ID]
  new       Work/notes/plan.md
  new       list.txt

"#]]);

	// The laptop's copy of the folder takes what is in it, and nothing else of the space.
	synced(&laptop, &desktop).ok();
	in_folder(&laptop, &notes, &["pull", "--no-sync"])
		.ok()
		.stdout_eq(str![[r#"
written   plan.md

"#]]);
	assert_eq!(files(&notes), files(&household.join("Work").join("notes")));
	in_folder(&laptop, &notes, &["status"])
		.ok()
		.stdout_eq(str![[r#"
Nothing changed in the copy here

"#]]);
}

/// Both computers edit apart, and commit: other lines of one file, one line of another, and
/// a photo; the laptop adds a file, and edits one that the desktop deletes.
fn commit_apart(laptop: &Device, notes: &Path, desktop: &Device, on_desktop: &Path) {
	write(notes, "notes.md", b"ONE, laptop\ntwo\nthree\nfour\n");
	write(notes, "plan.md", b"Plan: run\n");
	write(notes, "photo.bin", &[0, 1, 2, 3]);
	write(notes, "new.md", b"New on the laptop\n");
	write(notes, "old.md", b"Old, and kept\n");
	in_folder(laptop, notes, &["commit", "--message", "Laptop"])
		.ok()
		.stdout_eq(str![[r#"
Committed 5 changes as revision [SHORT_ID]
  new       new.md
  edited    notes.md
  edited    old.md
  edited    photo.bin
  edited    plan.md

"#]]);
	write(on_desktop, "notes.md", b"one\ntwo\nthree\nFOUR, desktop\n");
	write(on_desktop, "plan.md", b"Plan: swim today\n");
	write(on_desktop, "photo.bin", &[0, 9]);
	fs::remove_file(on_desktop.join("old.md")).expect("deletes");
	in_folder(desktop, on_desktop, &["commit", "--message", "Desktop"])
		.ok()
		.stdout_eq(str![[r#"
Committed 4 changes as revision [SHORT_ID]
  deleted   old.md
  edited    notes.md
  edited    photo.bin
  edited    plan.md

"#]]);
}

/// Synced, the desktop's pull merges what merges, and leaves conflicts where the commits
/// clash: the plan's text with markers, and the photo as its copy has it. The file that it
/// deleted is back, as the laptop edited it. The desktop settles them: one plan, and the
/// laptop's photo.
fn settle_on_desktop(laptop: &Device, desktop: &Device, on_desktop: &Path) {
	synced(laptop, desktop).ok();
	let status = in_folder(desktop, on_desktop, &["--json", "status"])
		.ok()
		.json();
	assert_eq!(
		status["behind"],
		serde_json::json!(["new.md", "notes.md", "old.md", "photo.bin", "plan.md"])
	);
	in_folder(desktop, on_desktop, &["pull", "--no-sync"])
		.ok()
		.stdout_eq(str![[r#"
written   new.md
written   old.md
merged    notes.md
conflict  photo.bin: nib resolve settles it
conflict  plan.md: nib resolve settles it

"#]]);
	assert_eq!(
		fs::read_to_string(on_desktop.join("notes.md")).expect("reads"),
		"ONE, laptop\ntwo\nthree\nFOUR, desktop\n"
	);
	let plan = fs::read_to_string(on_desktop.join("plan.md")).expect("reads");
	assert!(
		plan.contains("<<<<<<<") && plan.contains("Plan: run") && plan.contains("Plan: swim today"),
		"{plan}"
	);
	assert_eq!(
		fs::read_to_string(on_desktop.join("old.md")).expect("reads"),
		"Old, and kept\n"
	);
	assert!(!on_desktop.join("photo.bin.conflict-laptop").exists());
	in_folder(desktop, on_desktop, &["commit", "--message", "Too soon"])
		.fails()
		.stderr_eq(str![[r#"
nib: photo.bin, plan.md are in conflict; settle them first

"#]]);

	write(on_desktop, "plan.md", b"Plan: run, then swim\n");
	in_folder(desktop, on_desktop, &["resolve", "plan.md"]).ok();
	in_folder(desktop, on_desktop, &["resolve", "--theirs", "photo.bin"])
		.ok()
		.stdout_eq(str![[r#"
settled   photo.bin
Nothing is recorded: nib commit records it, for every device.

"#]]);
	assert_eq!(
		fs::read(on_desktop.join("photo.bin")).expect("reads"),
		[0, 1, 2, 3]
	);
	in_folder(desktop, on_desktop, &["commit", "--message", "Settled"])
		.ok()
		.stdout_eq(str![[r#"
Committed 2 changes as revision [SHORT_ID]
  edited    photo.bin
  edited    plan.md

"#]]);
}

#[test]
#[ignore = "end-to-end: cargo end-to-end"]
fn commits_made_apart_merge_and_clash_until_one_computer_settles_them() {
	let test = EndToEnd::new("place commits apart");
	let (laptop, desktop) = paired(&test);
	let notes = laptop.library().join("notes");
	write(&notes, "notes.md", b"one\ntwo\nthree\nfour\n");
	write(&notes, "plan.md", b"Plan: walk\n");
	write(&notes, "photo.bin", &[0, 1, 2]);
	write(&notes, "old.md", b"Old\n");
	laptop
		.nib(&["init", "notes", "--yes", "--message", "Start"])
		.ok();
	synced(&laptop, &desktop).ok();
	desktop.nib(&["clone", "notes", "notes"]).ok();
	let on_desktop = desktop.library().join("notes");

	commit_apart(&laptop, &notes, &desktop, &on_desktop);

	settle_on_desktop(&laptop, &desktop, &on_desktop);

	// The laptop takes what settled it, and both copies are the same, with nothing left to
	// commit or settle.
	synced(&laptop, &desktop).ok();
	in_folder(&laptop, &notes, &["pull", "--no-sync"])
		.ok()
		.stdout_eq(str![[r#"
written   plan.md
merged    notes.md

"#]]);
	assert_eq!(files(&notes), files(&on_desktop));
	for (device, folder) in [(&laptop, &notes), (&desktop, &on_desktop)] {
		in_folder(device, folder, &["status"])
			.ok()
			.stdout_eq(str![[r#"
Nothing changed in the copy here

"#]]);
	}
	in_folder(&laptop, &notes, &["log"])
		.ok()
		.stdout_eq(str![[r#"
revision [SHORT_ID]  [TIME]  Ada
    Settled
  edited    photo.bin
  edited    plan.md

revision [SHORT_ID]  [TIME]  Ada
    Desktop
  deleted   old.md
  edited    notes.md
  edited    photo.bin
  edited    plan.md

revision [SHORT_ID]  [TIME]  Ada
    Laptop
  new       new.md
  edited    notes.md
  edited    old.md
  edited    photo.bin
  edited    plan.md

revision [SHORT_ID]  [TIME]  Ada
    Start
  new       notes.md
  new       old.md
  new       photo.bin
  new       plan.md

"#]]);
}

/// The passphrase of the secrets on the laptop, in the story of a computer added.
const LAPTOP_SECRETS: &str = "The secrets of the laptop in place on a new computer";
/// The passphrase of the secrets that the new computer asks for, in that story.
const DESKTOP_SECRETS: &str = "The secrets of the desktop in place on a new computer";

// It runs at a terminal, where nib asks for passphrases, and must not where it has nothing to
// unlock.
#[test]
#[ignore = "end-to-end: cargo end-to-end"]
fn a_new_computer_writes_a_folder_of_another_space_by_its_name_before_it_has_the_secrets() {
	let test = EndToEnd::new("place on a new computer");
	for secret in ["secret-token", LAPTOP_SECRETS, DESKTOP_SECRETS] {
		test.secret(secret);
	}
	let laptop = test.device("laptop");
	let desktop = test.device("desktop");
	laptop
		.nib(&[
			"init",
			"--name",
			"Ada",
			"--device",
			"laptop",
			"--languages",
			"en",
		])
		.ok();
	server(&test, &[&laptop, &desktop], "proj");

	// The laptop keeps a folder in a space that has the folder's name, with a secret file, which
	// sets up the library's secrets, and a Git repository.
	laptop.nib(&["space", "new", "Notes"]).ok();
	let notes = laptop.library().join("notes");
	write(&notes, "notes.md", b"# Notes\n");
	write(&notes, ".env", b"TOKEN=s3ntinel\n");
	repository(&laptop, &notes.join("proj"), "proj");
	let mut starting = laptop.start_at_terminal(&[
		"--space",
		"Notes",
		"init",
		"notes",
		"--yes",
		"--message",
		"Start",
	]);
	starting.answer_unseen(
		"The library's first secret. A passphrase for its secrets, not the library's: ",
		LAPTOP_SECRETS,
	);
	starting.answer_unseen("The passphrase again: ", LAPTOP_SECRETS);
	starting.finish().ok();

	// The desktop joins, asking for the secrets, which the laptop gives nobody while they
	// are locked there.
	let alone = pairing_alone();
	let mut pairing = laptop.start(&["device", "pair"]);
	let code = pairing.wait_for(r"\d\d-\d{3}-\d{3}");
	let mut joining =
		desktop.start_at_terminal(&["init", "--join", &code, "--device", "desktop", "--secrets"]);
	joining.answer_unseen(
		"A passphrase for the secrets on this device, not the library's: ",
		DESKTOP_SECRETS,
	);
	joining.answer_unseen("The passphrase again: ", DESKTOP_SECRETS);
	joining.finish().ok();
	pairing.finish().ok();
	drop(alone);

	// It writes the folder by its name, which the space shares, while the laptop serves: the
	// space has not arrived, so it syncs first. It asks for no passphrase, as it has no
	// secrets to unlock, writes the rest, and says where to get the secrets.
	let on_desktop = desktop.library().join("notes");
	let serving = laptop.start(&["sync", "--serve"]);
	let cloning = desktop.start_at_terminal(&[
		"clone",
		"notes",
		on_desktop.to_str().expect("UTF-8"),
		"--clone",
	]);
	let cloned = cloning.finish().ok();
	let _ = serving.kill();
	for line in [
		"Wrote 1 file into ",
		"sealed    .env: a secret file, not written here",
		"cloned    proj, from https://example.invalid/proj.git (origin), recorded by laptop",
		"This device asked for the secrets, and was not given them yet: on nib on laptop, run nib secret give ",
	] {
		assert!(cloned.stdout.contains(line), "{cloned}");
	}
	assert!(!cloned.stderr.contains("Passphrase"), "{cloned}");
	assert!(!on_desktop.join(".env").exists());

	// The laptop gives them; the desktop's next pull, with its own passphrase, writes the
	// secret file, and the copy is the laptop's.
	let serving = laptop.start(&["sync", "--serve"]);
	desktop.nib(&["sync"]).ok();
	let _ = serving.kill();
	let mut giving = laptop.start_at_terminal(&["secret", "give", "desktop"]);
	giving.answer_unseen("Passphrase for secrets: ", LAPTOP_SECRETS);
	giving.finish().ok();
	let serving = laptop.start(&["sync", "--serve"]);
	let mut command = desktop.command(&["pull"]);
	command.current_dir(&on_desktop);
	let mut pulling = desktop.start_command_at_terminal(command);
	pulling.answer_unseen("Passphrase for secrets: ", DESKTOP_SECRETS);
	let pulled = pulling.finish().ok();
	let _ = serving.kill();
	assert_eq!(files(&on_desktop), files(&notes), "{pulled}");
}
