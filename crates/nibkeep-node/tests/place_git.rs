//! The Git repositories in places by commits: recorded by their remotes, branches and pinned
//! commits, as `nib` reads them from Git, with no credential; listed to clone on another
//! device, never from an address that could make Git run anything but a clone over an
//! encrypted connection, nor one that an AI agent's replica recorded; and cloned only into
//! folders checked as a file's place is ([technical design: places by commits]).
//!
//! [technical design: places by commits]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#155-places-by-commits

use crate::common;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use crate::common::{library, make_folder, now, placed, placing, sync_in_memory};
use nibkeep_base::EntityId;
use nibkeep_model::Value;
use nibkeep_node::{
	Change, Commit, Edit, FileDiff, FolderPoint, GitReader, GitRepository, Keeping, Library,
	NodeError, Paces, PairingCode, PlaceChange, PlaceMode, RecordedRepository, ToClone,
	before_placing_at, resolved_path,
};
use nibkeep_testkit::TestRng;

/// A folder of its own, as the file system resolves it.
fn scratch(name: &str) -> PathBuf {
	let made = nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), name);
	resolved_path(&made).expect("resolves")
}

/// A new folder's place, where nothing is yet.
fn new_folder(name: &str) -> PathBuf {
	let made = scratch(name);
	fs::remove_dir(&made).expect("removes");
	made
}

/// Writes a file and makes it look written an hour ago.
fn write(root: &Path, path: &str, content: &[u8]) {
	let path = root.join(path);
	fs::create_dir_all(path.parent().expect("a folder")).expect("makes folders");
	fs::write(&path, content).expect("writes");
	let then = SystemTime::now() - Duration::from_secs(3_600);
	fs::File::options()
		.write(true)
		.open(&path)
		.and_then(|file| file.set_modified(then))
		.expect("ages");
}

/// Makes `path` hold a Git repository, as far as a folder can tell: a `.git` folder, and a
/// file of its own.
fn repository_at(root: &Path, path: &str) {
	let folder = root.join(path);
	fs::create_dir_all(folder.join(".git")).expect("makes a repository");
	write(&folder, "code.rs", b"fn main() {}\n");
}

/// A commit named by 40 times `digit`.
fn commit(digit: char) -> String {
	std::iter::repeat_n(digit, 40).collect()
}

/// What Git would say of a repository at `path` with `remotes`, on `main`, following
/// `origin`, at the commit of `digit`s.
fn described(path: &str, remotes: &[(&str, &str)], digit: char) -> GitRepository {
	GitRepository {
		path: path.to_owned(),
		remotes: remotes
			.iter()
			.map(|(name, address)| ((*name).to_owned(), (*address).to_owned()))
			.collect(),
		branch: Some("main".to_owned()),
		upstream: Some("origin".to_owned()),
		upstream_branch: Some("main".to_owned()),
		commit: Some(commit(digit)),
	}
}

const ORIGIN: (&str, &str) = ("origin", "https://example.com/me/proj.git");

/// A library with a place that holds `notes.md` and a repository at `proj`, recorded as Git
/// describes it.
struct One {
	library: Library,
	folder: EntityId,
	root: PathBuf,
	at: u64,
	rng: TestRng,
}

impl One {
	fn new(name: &str, remotes: &[(&str, &str)]) -> Self {
		let mut rng = TestRng::new(name);
		let (_, mut library) = library(&format!("{name}, laptop"), &mut rng);
		let root = scratch(&format!("{name}, on laptop"));
		write(&root, "notes.md", b"notes\n");
		repository_at(&root, "proj");
		let personal = library.personal_space();
		let repositories = [described("proj", remotes, 'a')];
		let started = library
			.start_place_with(
				(personal, None),
				&root,
				&Commit::new(Some("Start")).with_repositories(&repositories),
				now() + 1_000,
				&mut rng,
			)
			.expect("starts");
		Self {
			library,
			folder: started.folder,
			root,
			at: now() + 2_000,
			rng,
		}
	}

	fn tick(&mut self) -> u64 {
		self.at += 1_000;
		self.at
	}

	fn commit_with(&mut self, repositories: &[GitRepository]) -> Vec<PlaceChange> {
		let at = self.tick();
		let personal = self.library.personal_space();
		self.library
			.commit_place(
				personal,
				self.folder,
				&Commit::new(None).with_repositories(repositories),
				at,
				&mut self.rng,
			)
			.expect("commits")
			.repositories
	}

	fn set_live(&mut self) {
		let (personal, at) = (self.library.personal_space(), self.tick());
		self.library
			.set_place_mode(personal, self.folder, PlaceMode::Live, at, &mut self.rng)
			.expect("sets it live");
	}

	fn recorded(&self) -> Vec<RecordedRepository> {
		let personal = self.library.personal_space();
		self.library
			.folder_repositories(personal, self.folder)
			.expect("lists")
	}
}

#[test]
fn a_commit_records_each_repository_by_its_remotes_with_no_credential() {
	let one = One::new(
		"place git records",
		&[
			(
				"origin",
				"https://ada:secret-token@example.com/me/proj.git?private_token=1",
			),
			("backup", "ssh://git:password@backup.example/me/proj.git"),
		],
	);
	let recorded = one.recorded();
	assert_eq!(recorded.len(), 1);
	let proj = &recorded[0];
	assert_eq!(proj.path, "proj");
	assert_eq!(
		proj.remotes,
		[
			(
				"backup".to_owned(),
				"ssh://git@backup.example/me/proj.git".to_owned()
			),
			(
				"origin".to_owned(),
				"https://example.com/me/proj.git".to_owned()
			),
		]
	);
	assert_eq!(proj.branch.as_deref(), Some("main"));
	assert_eq!(proj.upstream.as_deref(), Some("origin"));
	assert_eq!(proj.pinned, None);
	assert!(proj.here);
	// The repository is a reference, never file by file.
	let personal = one.library.personal_space();
	let entries = one
		.library
		.folder_entries(personal, one.folder)
		.expect("lists");
	assert!(entries.iter().all(|entry| !entry.path.starts_with("proj")));
	let status = one
		.library
		.place_status(personal, one.folder)
		.expect("status");
	assert_eq!(status.repositories, ["proj"]);
}

#[test]
fn a_repository_whose_remotes_or_branch_change_is_recorded_again() {
	let mut one = One::new("place git changes", &[ORIGIN]);
	let mut edited = described(
		"proj",
		&[ORIGIN, ("fork", "git@example.com:me/fork.git")],
		'b',
	);
	edited.branch = Some("work".to_owned());
	let changes = one.commit_with(&[edited]);
	assert_eq!(
		changes,
		[PlaceChange {
			path: "proj".to_owned(),
			change: Change::Edited
		}]
	);
	let recorded = one.recorded();
	assert_eq!(recorded[0].branch.as_deref(), Some("work"));
	assert_eq!(recorded[0].remotes.len(), 2);
	// The same again records nothing; an unpinned repository's commit is not recorded.
	let mut same = described(
		"proj",
		&[ORIGIN, ("fork", "git@example.com:me/fork.git")],
		'c',
	);
	same.branch = Some("work".to_owned());
	nibkeep_testkit::assert_empty!(one.commit_with(&[same]));
}

#[test]
fn a_repository_moved_keeps_its_record() {
	let mut one = One::new("place git moves", &[ORIGIN]);
	let entity = one.recorded()[0].entity;
	fs::create_dir(one.root.join("tools")).expect("makes a folder");
	fs::rename(one.root.join("proj"), one.root.join("tools/proj")).expect("moves");
	let changes = one.commit_with(&[described("tools/proj", &[ORIGIN], 'a')]);
	assert_eq!(
		changes,
		[PlaceChange {
			path: "tools/proj".to_owned(),
			change: Change::Moved {
				from: "proj".to_owned()
			}
		}]
	);
	let recorded = one.recorded();
	assert_eq!(recorded.len(), 1);
	assert_eq!(recorded[0].entity, entity);
	assert_eq!(recorded[0].path, "tools/proj");
}

#[test]
fn a_repository_whose_folder_is_gone_is_deleted_from_the_folder_only_when_git_was_read() {
	let mut one = One::new("place git deletes", &[ORIGIN]);
	fs::remove_dir_all(one.root.join("proj")).expect("deletes");
	// A commit that was not told what Git says leaves repositories as they are.
	write(&one.root, "notes.md", b"notes, again\n");
	let at = one.tick();
	let personal = one.library.personal_space();
	one.library
		.commit_place(personal, one.folder, &Commit::new(None), at, &mut one.rng)
		.expect("commits");
	assert_eq!(one.recorded().len(), 1);
	let changes = one.commit_with(&[]);
	assert_eq!(
		changes,
		[PlaceChange {
			path: "proj".to_owned(),
			change: Change::Deleted
		}]
	);
	nibkeep_testkit::assert_empty!(one.recorded());
}

#[test]
fn a_pinned_repository_keeps_the_commit_that_git_says() {
	let mut one = One::new("place git pins", &[ORIGIN]);
	let personal = one.library.personal_space();
	let at = one.tick();
	one.library
		.pin_repository(
			personal,
			one.folder,
			"proj",
			Some(&commit('a')),
			at,
			&mut one.rng,
		)
		.expect("pins");
	assert_eq!(one.recorded()[0].pinned, Some(commit('a')));
	one.commit_with(&[described("proj", &[ORIGIN], 'b')]);
	assert_eq!(one.recorded()[0].pinned, Some(commit('b')));
	let at = one.tick();
	one.library
		.pin_repository(personal, one.folder, "proj", None, at, &mut one.rng)
		.expect("unpins");
	assert_eq!(one.recorded()[0].pinned, None);
	one.commit_with(&[described("proj", &[ORIGIN], 'c')]);
	assert_eq!(one.recorded()[0].pinned, None);
	let at = one.tick();
	assert!(matches!(
		one.library
			.pin_repository(personal, one.folder, "proj", Some("HEAD"), at, &mut one.rng),
		Err(NodeError::NotACommit(_))
	));
	let at = one.tick();
	assert!(matches!(
		one.library.pin_repository(
			personal,
			one.folder,
			"nowhere",
			Some(&commit('d')),
			at,
			&mut one.rng
		),
		Err(NodeError::NoRepository(_))
	));
}

/// A desk that joined the library of `One`, with no copy of the folder yet.
fn desk_of(one: &mut One, name: &str) -> Library {
	let desk_directory = new_folder(&format!("{name}, desk"));
	let code = PairingCode::generate(&mut one.rng);
	let (paired, joined) = common::pair_with(
		&mut one.library,
		&desk_directory,
		&code,
		&code,
		&mut one.rng,
	);
	paired.expect("the laptop paired");
	joined.expect("the desk joined").library
}

#[test]
fn a_repository_where_a_folder_is_written_is_left_as_it_is() {
	let name = "place written over its repository";
	let mut one = One::new(name, &[("origin", "https://example.com/proj.git")]);
	let mut desk = desk_of(&mut one, name);
	let on_desk = scratch(&format!("{name}, on desk"));
	repository_at(&on_desk, "proj");
	write(&on_desk, "proj/mine.rs", b"// mine\n");
	let personal = desk.personal_space();
	let written = desk
		.write_folder(
			personal,
			one.folder,
			&on_desk,
			FolderPoint::Now,
			now() + 70_000,
			&mut one.rng,
		)
		.expect("writes beside the repository");
	assert_eq!(written.written, ["notes.md"]);
	// The repository is the folder's, and what is inside it is Git's.
	nibkeep_testkit::assert_empty!(written.others);
	nibkeep_testkit::assert_empty!(
		desk.repositories_to_clone(personal, one.folder)
			.expect("lists")
	);
	assert_eq!(
		fs::read_to_string(on_desk.join("proj/mine.rs")).expect("reads"),
		"// mine\n"
	);
	let status = desk.place_status(personal, one.folder).expect("status");
	nibkeep_testkit::assert_empty!(status.changes);
}

/// The laptop's library of `One`, and a desk that joined it and wrote the folder.
struct Two {
	one: One,
	desk: Library,
	on_desk: PathBuf,
}

impl Two {
	fn new(name: &str, remotes: &[(&str, &str)]) -> Self {
		let mut one = One::new(name, remotes);
		let mut desk = desk_of(&mut one, name);
		let on_desk = new_folder(&format!("{name}, on desk"));
		let personal = desk.personal_space();
		desk.write_folder(
			personal,
			one.folder,
			&on_desk,
			FolderPoint::Now,
			now() + 70_000,
			&mut one.rng,
		)
		.expect("the desk writes its copy");
		one.at = now() + 80_000;
		Self { one, desk, on_desk }
	}

	/// The desk clones `proj`, as Git then describes it.
	fn clone_proj(&mut self, cloned: &GitRepository) {
		let personal = self.desk.personal_space();
		let folder = self.one.folder;
		let listed = self
			.desk
			.repositories_to_clone(personal, folder)
			.expect("lists");
		let proj = listed
			.iter()
			.find(|repository| repository.path == "proj")
			.expect("listed");
		let place = self
			.desk
			.prepare_clone(personal, folder, proj)
			.expect("prepares");
		repository_at(&place.folder, "");
		self.desk
			.repository_cloned(personal, folder, (proj, cloned), place)
			.expect("notes");
	}

	/// What the desk may clone: the repository `proj`, which its copy lacks.
	fn proj_to_clone(&self) -> ToClone {
		let personal = self.desk.personal_space();
		self.desk
			.repositories_to_clone(personal, self.one.folder)
			.expect("lists")
			.remove(0)
	}

	fn sync(&mut self) {
		let at = self.one.tick();
		let (first, second) = sync_in_memory(&mut self.one.library, &mut self.desk, at, (1, 2));
		first.expect("the laptop syncs");
		second.expect("the desk syncs");
	}
}

#[test]
fn another_device_lists_the_repositories_to_clone_and_where_they_come_from() {
	let mut two = Two::new(
		"place git to clone",
		&[ORIGIN, ("backup", "ssh://git@backup.example/me/proj.git")],
	);
	let personal = two.desk.personal_space();
	let folder = two.one.folder;
	let to_clone = two
		.desk
		.repositories_to_clone(personal, folder)
		.expect("lists");
	assert_eq!(to_clone.len(), 1);
	let proj = &to_clone[0];
	assert_eq!(proj.path, "proj");
	assert_eq!((proj.remote.as_str(), proj.address.as_str()), ORIGIN);
	assert_eq!(
		proj.others,
		[(
			"backup".to_owned(),
			"ssh://git@backup.example/me/proj.git".to_owned()
		)]
	);
	assert_eq!(proj.branch.as_deref(), Some("main"));
	assert_eq!(proj.recorded_by, "laptop");
	assert_eq!(proj.refused, None);
	assert!(
		!two.desk
			.folder_repositories(personal, folder)
			.expect("lists")[0]
			.here
	);
	// Not cloned here is not deleted: a commit here leaves it in the folder.
	write(&two.on_desk, "notes.md", b"notes, from the desk\n");
	let at = two.one.tick();
	two.desk
		.commit_place(
			personal,
			folder,
			&Commit::new(None).with_repositories(&[]),
			at,
			&mut two.one.rng,
		)
		.expect("commits");
	assert_eq!(
		two.desk
			.folder_repositories(personal, folder)
			.expect("lists")
			.len(),
		1
	);
	// Git clones into a hidden folder beside its place, which no status or commit sees, and
	// it is noted once it is in its place.
	let place = two
		.desk
		.prepare_clone(personal, folder, proj)
		.expect("prepares");
	assert!(place.folder.is_dir());
	repository_at(&place.folder, "");
	assert!(!two.on_desk.join("proj").exists());
	let status = two.desk.place_status(personal, folder).expect("status");
	nibkeep_testkit::assert_empty!(status.changes);
	nibkeep_testkit::assert_empty!(status.repositories);
	assert!(place.folder.join("code.rs").exists(), "the clone runs on");
	let described = described("proj", &[ORIGIN], 'a');
	two.desk
		.repository_cloned(personal, folder, (proj, &described), place)
		.expect("notes");
	assert_eq!(names_in(&two.on_desk), ["notes.md", "proj"]);
	assert!(two.on_desk.join("proj/.git").is_dir());
	assert!(two.on_desk.join("proj/code.rs").exists());
	nibkeep_testkit::assert_empty!(
		two.desk
			.repositories_to_clone(personal, folder)
			.expect("lists")
	);
	assert!(
		two.desk
			.folder_repositories(personal, folder)
			.expect("lists")[0]
			.here
	);
	two.sync();
}

/// The names in a folder, sorted.
fn names_in(folder: &Path) -> Vec<String> {
	let mut names: Vec<String> = fs::read_dir(folder)
		.expect("lists")
		.map(|entry| entry.expect("an entry").file_name())
		.map(|name| name.into_string().expect("Unicode"))
		.collect();
	names.sort();
	names
}

#[test]
fn a_clone_replaces_nothing_that_comes_into_its_place_meanwhile() {
	let two = Two::new("place git clone raced", &[ORIGIN]);
	let personal = two.desk.personal_space();
	let folder = two.one.folder;
	let proj = two.proj_to_clone();
	let cloned = described("proj", &[ORIGIN], 'a');
	let at = two.on_desk.join("proj");
	let cloning = || {
		let place = two
			.desk
			.prepare_clone(personal, folder, &proj)
			.expect("prepares");
		repository_at(&place.folder, "");
		place
	};
	let taken = |noted: Result<(), NodeError>| {
		assert!(
			matches!(&noted, Err(NodeError::PlaceTaken(place)) if *place == at),
			"{noted:?}"
		);
		assert_eq!(fs::read_to_string(&at).expect("reads"), "mine");
		// The clone is gone.
		assert_eq!(names_in(&two.on_desk), ["notes.md", "proj"]);
		fs::remove_file(&at).expect("deletes");
	};
	// While Git clones, and once the place was found free.
	let place = cloning();
	fs::write(&at, "mine").expect("writes");
	taken(
		two.desk
			.repository_cloned(personal, folder, (&proj, &cloned), place),
	);
	let place = cloning();
	let arrives = at.clone();
	before_placing_at(&at, move || fs::write(arrives, "mine").expect("writes"));
	taken(
		two.desk
			.repository_cloned(personal, folder, (&proj, &cloned), place),
	);
	// Nothing was noted: it is still to clone.
	assert_eq!(two.proj_to_clone(), proj);
}

#[test]
fn a_clone_that_stops_leaves_nothing_once_the_folder_is_looked_at() {
	let two = Two::new("place git clone stopped", &[ORIGIN]);
	let personal = two.desk.personal_space();
	let folder = two.one.folder;
	let proj = two.proj_to_clone();
	let place = two
		.desk
		.prepare_clone(personal, folder, &proj)
		.expect("prepares");
	repository_at(&place.folder, "");
	// Another program neither clones it too, nor takes its folder for one left behind.
	assert!(matches!(
		two.desk.prepare_clone(personal, folder, &proj),
		Err(NodeError::CloneRuns { .. })
	));
	two.desk.place_status(personal, folder).expect("status");
	assert!(place.folder.join("code.rs").exists());
	// One that fails is removed.
	let clone = place.folder.clone();
	let hidden = clone.parent().expect("a folder").to_owned();
	drop(place);
	assert_eq!(names_in(&two.on_desk), ["notes.md"]);
	// As a program that was stopped leaves it: with its lock, which nothing holds.
	let stopped = || {
		repository_at(&clone, "");
		fs::write(hidden.join("lock"), "").expect("writes");
	};
	stopped();
	let status = two.desk.place_status(personal, folder).expect("status");
	nibkeep_testkit::assert_empty!(status.changes);
	nibkeep_testkit::assert_empty!(status.repositories);
	assert_eq!(names_in(&two.on_desk), ["notes.md"]);
	// A new clone takes its place too.
	stopped();
	let place = two
		.desk
		.prepare_clone(personal, folder, &proj)
		.expect("prepares");
	nibkeep_testkit::assert_empty!(names_in(&place.folder));
	drop(place);
	// One in a folder where the space records no repository any more goes too.
	let elsewhere = two.on_desk.join("tools/.nib-clone-0123456789abcdef");
	repository_at(&elsewhere, "clone");
	fs::write(elsewhere.join("lock"), "").expect("writes");
	two.desk.place_status(personal, folder).expect("status");
	nibkeep_testkit::assert_empty!(names_in(&two.on_desk.join("tools")));
}

/// On Windows, the lock that a clone holds keeps the folders around it in their place.
#[cfg(unix)]
#[test]
fn a_clone_does_not_go_through_a_link_put_in_place_of_a_folder_around_it() {
	let mut two = Two::new("place git clone relinked", &[ORIGIN]);
	let personal = two.desk.personal_space();
	let folder = two.one.folder;
	fs::create_dir(two.one.root.join("tools")).expect("makes a folder");
	fs::rename(two.one.root.join("proj"), two.one.root.join("tools/proj")).expect("moves");
	let cloned = described("tools/proj", &[ORIGIN], 'a');
	two.one.commit_with(std::slice::from_ref(&cloned));
	two.sync();
	two.desk.update_place(personal, folder).expect("updates");
	let proj = two.proj_to_clone();
	let place = two
		.desk
		.prepare_clone(personal, folder, &proj)
		.expect("prepares");
	repository_at(&place.folder, "");
	let outside = scratch("place git clone relinked, outside");
	fs::rename(two.on_desk.join("tools"), outside.join("tools")).expect("moves");
	std::os::unix::fs::symlink(outside.join("tools"), two.on_desk.join("tools")).expect("links");
	assert!(matches!(
		two.desk
			.repository_cloned(personal, folder, (&proj, &cloned), place),
		Err(NodeError::UnsafePath(_))
	));
	nibkeep_testkit::assert_empty!(names_in(&outside.join("tools")));
}

#[test]
fn a_repository_whose_place_something_else_holds_is_listed_as_not_cloned() {
	let name = "place git place taken";
	let mut one = One::new(name, &[ORIGIN]);
	let desk_directory = new_folder(&format!("{name}, desk"));
	let code = PairingCode::generate(&mut one.rng);
	let (paired, joined) = common::pair_with(
		&mut one.library,
		&desk_directory,
		&code,
		&code,
		&mut one.rng,
	);
	paired.expect("the laptop paired");
	let mut desk = joined.expect("the desk joined").library;
	// The repository's files, unpacked rather than cloned: no Git repository.
	let on_desk = scratch(&format!("{name}, on desk"));
	write(&on_desk, "proj/code.rs", b"fn main() {}\n");
	let personal = desk.personal_space();
	let folder = one.folder;
	desk.write_folder(
		personal,
		folder,
		&on_desk,
		FolderPoint::Now,
		now() + 70_000,
		&mut one.rng,
	)
	.expect("writes the folder beside what is there");
	let to_clone = desk.repositories_to_clone(personal, folder).expect("lists");
	assert_eq!(to_clone.len(), 1);
	assert_eq!(to_clone[0].path, "proj");
	assert_eq!(
		to_clone[0].refused.as_deref(),
		Some("something that holds no Git repository is at its path")
	);
	assert_eq!(
		fs::read_to_string(on_desk.join("proj/code.rs")).expect("reads"),
		"fn main() {}\n"
	);
}

#[test]
fn addresses_that_could_make_git_run_anything_but_a_clone_are_refused() {
	for (number, address) in [
		"http://example.com/me/proj.git",
		"git://example.com/me/proj.git",
		"ssh://-oProxyCommand=touch%20pwned/proj",
		"-oProxyCommand=touch:proj",
		"/home/ada/proj.git",
		"ext::sh -c touch% pwned",
		r"\\server\share\proj:git",
	]
	.into_iter()
	.enumerate()
	{
		// Named by number: Windows takes no colon in a folder's name.
		let two = Two::new(
			&format!("place git refuses {number}"),
			&[("origin", address)],
		);
		let personal = two.desk.personal_space();
		let to_clone = two
			.desk
			.repositories_to_clone(personal, two.one.folder)
			.expect("lists");
		assert!(to_clone[0].refused.is_some(), "{address}: {to_clone:?}");
	}
}

#[test]
fn a_branch_that_git_could_read_as_an_option_is_refused() {
	let mut one = One::new("place git branch option", &[ORIGIN]);
	let mut odd = described("proj", &[ORIGIN], 'a');
	odd.branch = Some("--upload-pack=touch pwned".to_owned());
	one.commit_with(&[odd]);
	let personal = one.library.personal_space();
	fs::remove_dir_all(one.root.join("proj")).expect("deletes");
	let one = forget_index(one);
	let to_clone = one
		.library
		.repositories_to_clone(personal, one.folder)
		.expect("lists");
	assert!(to_clone[0].refused.is_some(), "{to_clone:?}");
}

/// The library of `one` with its index of copies lost, as a crash on a new disk leaves it.
fn forget_index(one: One) -> One {
	let One {
		library,
		folder,
		root,
		at,
		rng,
	} = one;
	let replica = library.close();
	fs::remove_file(replica.directory().join("places.sqlite")).expect("loses the index");
	let library = replica.open().expect("opens");
	One {
		library,
		folder,
		root,
		at,
		rng,
	}
}

#[test]
fn an_address_that_an_ai_agent_s_replica_recorded_is_never_cloned() {
	let mut one = One::new("place git agent", &[ORIGIN]);
	let agent_directory = new_folder("place git agent, agent");
	let code = PairingCode::generate(&mut one.rng);
	let (paired, joined) = common::pair_ai_agent_named(
		&mut one.library,
		&agent_directory,
		("laptop", "Helper"),
		&code,
		&mut one.rng,
	);
	paired.expect("the laptop paired");
	let mut agent = joined.expect("the agent joined").library;
	let personal = agent.personal_space();
	// The agent's replica adds a repository to the space.
	let [home, name] = placed(one.folder, "helper");
	agent
		.create_entity(
			personal,
			&[nibkeep_std::GIT_REPOSITORY],
			vec![
				home,
				name,
				(
					nibkeep_std::GIT_REMOTE,
					Value::Text("origin https://example.com/helper.git".to_owned()),
				),
			],
			now() + 90_000,
			&mut one.rng,
		)
		.expect("records");
	// Its replica replaces nothing of the person's repository, whose rest a clone would trust.
	let proj = one.recorded()[0].entity;
	let branch = Value::Text("helper-work".to_owned());
	let replacing = agent.edit_entity(
		personal,
		proj,
		vec![Edit::Set(nibkeep_std::GIT_BRANCH, vec![branch.clone()])],
		&common::today(),
		now() + 91_000,
		&mut one.rng,
	);
	assert!(
		matches!(replacing, Err(NodeError::AiAgentMayNot(_))),
		"{replacing:?}"
	);
	// But it gives the repository a branch and a commit of its choice beside the person's.
	agent
		.edit_entity(
			personal,
			proj,
			vec![
				Edit::Add(nibkeep_std::GIT_BRANCH, branch),
				Edit::Add(nibkeep_std::GIT_COMMIT, Value::Text(commit('f'))),
			],
			&common::today(),
			now() + 91_000,
			&mut one.rng,
		)
		.expect("edits");
	let at = one.tick() + 100_000;
	let (first, second) = sync_in_memory(&mut one.library, &mut agent, at, (1, 2));
	first.expect("the laptop syncs");
	second.expect("the agent syncs");
	fs::remove_dir_all(one.root.join("proj")).expect("deletes");
	let one = forget_index(one);
	let to_clone = one
		.library
		.repositories_to_clone(personal, one.folder)
		.expect("lists");
	assert_eq!(to_clone.len(), 2, "{to_clone:?}");
	for repository in &to_clone {
		let why = repository.refused.as_deref().unwrap_or_default();
		assert!(why.contains("AI agent"), "{repository:?}");
	}
}

#[test]
fn a_clone_is_never_made_through_a_link_nor_into_git_s_folders() {
	let mut one = One::new("place git clone place", &[ORIGIN]);
	let personal = one.library.personal_space();
	// What another replica might record: a path into `.git`, or out of the folder.
	let git = make_folder(
		&mut one.library,
		(one.folder, ".git"),
		now() + 4_000,
		&mut one.rng,
	);
	let a = make_folder(
		&mut one.library,
		(one.folder, "a"),
		now() + 4_000,
		&mut one.rng,
	);
	let in_a = make_folder(&mut one.library, (a, ".GIT"), now() + 4_000, &mut one.rng);
	for (folder, name) in [(git, "hooks"), (in_a, "x"), (one.folder, "../outside")] {
		let [home, name] = placed(folder, name);
		let created = one.library.create_entity(
			personal,
			&[nibkeep_std::GIT_REPOSITORY],
			vec![
				home,
				name,
				(
					nibkeep_std::GIT_REMOTE,
					Value::Text("origin https://example.com/x.git".to_owned()),
				),
			],
			now() + 5_000,
			&mut one.rng,
		);
		created.expect("records");
	}
	let to_clone = one
		.library
		.repositories_to_clone(personal, one.folder)
		.expect("lists");
	nibkeep_testkit::assert_empty!(to_clone);
	// Through a link to another folder.
	#[cfg(unix)]
	{
		let elsewhere = scratch("place git clone place, elsewhere");
		std::os::unix::fs::symlink(&elsewhere, one.root.join("linked")).expect("links");
		let linked = (one.folder, "linked");
		let linked = make_folder(&mut one.library, linked, now() + 5_000, &mut one.rng);
		let [home, name] = placed(linked, "proj");
		let created = one.library.create_entity(
			personal,
			&[nibkeep_std::GIT_REPOSITORY],
			vec![
				home,
				name,
				(
					nibkeep_std::GIT_REMOTE,
					Value::Text("origin https://example.com/x.git".to_owned()),
				),
			],
			now() + 6_000,
			&mut one.rng,
		);
		created.expect("records");
		let listed = one
			.library
			.repositories_to_clone(personal, one.folder)
			.expect("lists");
		let to = listed
			.iter()
			.find(|repository| repository.path == "linked/proj")
			.expect("listed");
		assert!(one.library.prepare_clone(personal, one.folder, to).is_err());
		assert!(!elsewhere.join("proj").exists());
	}
}

#[test]
fn a_repository_recorded_below_the_library_s_folder_is_never_cloned() {
	let mut one = One::new("place git below nib", &[ORIGIN]);
	let personal = one.library.personal_space();
	let at = one.tick();
	let [home, name] = placed(one.folder, "lib");
	let remote = Value::Text("origin https://example.com/lib.git".to_owned());
	let lib = one
		.library
		.create_entity(
			personal,
			&[nibkeep_std::GIT_REPOSITORY],
			vec![home, name, (nibkeep_std::GIT_REMOTE, remote)],
			at,
			&mut one.rng,
		)
		.expect("records");
	let listed = |one: &One| {
		let listed = one.library.repositories_to_clone(personal, one.folder);
		listed.expect("lists")
	};
	let [mut to] = <[_; 1]>::try_from(listed(&one)).expect("the one that is not here");
	assert_eq!((to.path.as_str(), &to.refused), ("lib", &None));
	// Once a clone was offered, its record is moved below `.nib`, at any depth.
	let nib = make_folder(&mut one.library, (one.folder, ".nib"), at, &mut one.rng);
	let deep = make_folder(&mut one.library, (nib, "deep"), at, &mut one.rng);
	for (home, name, path) in [
		(one.folder, ".nib", ".nib"),
		(nib, "lib", ".nib/lib"),
		(deep, "lib", ".nib/deep/lib"),
	] {
		let at = one.tick();
		one.library
			.edit_entity(
				personal,
				lib,
				common::placing(home, name),
				&common::today(),
				at,
				&mut one.rng,
			)
			.expect("moves the record");
		nibkeep_testkit::assert_empty!(listed(&one));
		for asked in ["lib", path] {
			asked.clone_into(&mut to.path);
			let prepared = one.library.prepare_clone(personal, one.folder, &to);
			assert!(prepared.is_err(), "{asked}: {prepared:?}");
		}
		assert!(!one.root.join(".nib").exists());
	}
}

/// Names that Linux and macOS take, and Windows reads as another path: a drive's own folder in
/// place of the place's, a part of another file, a device, and a name without its end.
const ODD_NAMES: [&str; 5] = [
	"C:nibkeep-odd-clone",
	"in/C:nibkeep-odd-clone",
	"notes.md:hidden",
	"NUL",
	"end.",
];

#[test]
fn a_repository_whose_name_windows_reads_as_another_path_is_not_cloned_there() {
	let mut one = One::new("place git odd names", &[ORIGIN]);
	let personal = one.library.personal_space();
	let at = now() + 4_000;
	let inside = make_folder(&mut one.library, (one.folder, "in"), at, &mut one.rng);
	for path in ODD_NAMES {
		let (home, name) = match path.split_once('/') {
			Some((_, name)) => (inside, name),
			None => (one.folder, path),
		};
		let [home, name] = placed(home, name);
		let remote = Value::Text("origin https://example.com/x.git".to_owned());
		one.library
			.create_entity(
				personal,
				&[nibkeep_std::GIT_REPOSITORY],
				vec![home, name, (nibkeep_std::GIT_REMOTE, remote)],
				now() + 5_000,
				&mut one.rng,
			)
			.expect("records");
	}
	let to_clone = one
		.library
		.repositories_to_clone(personal, one.folder)
		.expect("lists");
	// Each is told, with why it cannot be cloned here, if it cannot.
	for path in ODD_NAMES {
		let to = to_clone
			.iter()
			.find(|to| to.path == path)
			.unwrap_or_else(|| panic!("{path} is listed: {to_clone:?}"));
		let why = cfg!(windows).then_some("this system cannot write its name");
		assert_eq!(to.refused.as_deref(), why, "{path}");
		let place = one.library.prepare_clone(personal, one.folder, to);
		assert_eq!(place.is_err(), cfg!(windows), "{path}: {place:?}");
	}
}

#[test]
fn a_repository_added_elsewhere_is_listed_after_an_update_and_one_deleted_elsewhere_stays() {
	let mut two = Two::new("place git elsewhere", &[ORIGIN]);
	let personal = two.desk.personal_space();
	let folder = two.one.folder;
	// The desk clones proj.
	two.clone_proj(&described("proj", &[ORIGIN], 'a'));
	// The laptop adds another, and deletes proj.
	repository_at(&two.one.root, "lib");
	fs::remove_dir_all(two.one.root.join("proj")).expect("deletes");
	two.one.commit_with(&[described(
		"lib",
		&[("origin", "https://example.com/me/lib.git")],
		'e',
	)]);
	two.sync();
	two.desk.update_place(personal, folder).expect("updates");
	let to_clone = two
		.desk
		.repositories_to_clone(personal, folder)
		.expect("lists");
	assert_eq!(to_clone.len(), 1);
	assert_eq!(to_clone[0].path, "lib");
	// The desk's proj stays, with the work it may hold, and its commits leave it out.
	assert!(two.on_desk.join("proj/code.rs").exists());
	let at = two.one.tick();
	let committed = two
		.desk
		.commit_place(
			personal,
			folder,
			&Commit::new(None).with_repositories(&[described("proj", &[ORIGIN], 'a')]),
			at,
			&mut two.one.rng,
		)
		.expect("commits");
	nibkeep_testkit::assert_empty!(committed.repositories);
	let recorded = two
		.desk
		.folder_repositories(personal, folder)
		.expect("lists");
	assert_eq!(recorded.len(), 1);
	assert_eq!(recorded[0].path, "lib");
}

#[test]
fn a_commit_of_some_paths_leaves_the_other_repositories_as_they_are() {
	let mut one = One::new("place git some paths", &[ORIGIN]);
	write(&one.root, "notes.md", b"notes, again\n");
	let at = one.tick();
	let personal = one.library.personal_space();
	let committed = one
		.library
		.commit_place(
			personal,
			one.folder,
			&Commit::new(None)
				.with_paths(vec!["notes.md".to_owned()])
				.with_repositories(&[]),
			at,
			&mut one.rng,
		)
		.expect("commits");
	nibkeep_testkit::assert_empty!(committed.repositories);
	assert_eq!(one.recorded().len(), 1);
}

#[test]
fn a_device_records_only_what_changed_of_a_repository_there() {
	let backup = ("backup", "/mnt/usb/proj.git");
	let mut two = Two::new("place git each device", &[ORIGIN, backup]);
	let personal = two.desk.personal_space();
	let folder = two.one.folder;
	let to_clone = two
		.desk
		.repositories_to_clone(personal, folder)
		.expect("lists");
	// A clone takes only what it may: origin, not the folder on a drive.
	assert_eq!(to_clone[0].others, []);
	let cloned = described("proj", &[ORIGIN], 'a');
	two.clone_proj(&cloned);
	// The desk's commits leave the laptop's backup in the record.
	let at = two.one.tick();
	let committed = two
		.desk
		.commit_place(
			personal,
			folder,
			&Commit::new(None).with_repositories(&[cloned]),
			at,
			&mut two.one.rng,
		)
		.expect("commits");
	nibkeep_testkit::assert_empty!(committed.repositories);
	// A remote the desk adds is recorded, beside the laptop's.
	let mut added = described(
		"proj",
		&[ORIGIN, ("fork", "git@example.com:me/fork.git")],
		'a',
	);
	added.branch = Some("main".to_owned());
	let at = two.one.tick();
	two.desk
		.commit_place(
			personal,
			folder,
			&Commit::new(None).with_repositories(&[added]),
			at,
			&mut two.one.rng,
		)
		.expect("commits");
	let remotes: Vec<String> = two
		.desk
		.folder_repositories(personal, folder)
		.expect("lists")[0]
		.remotes
		.iter()
		.map(|(name, _)| name.clone())
		.collect();
	assert_eq!(remotes, ["backup", "fork", "origin"]);
}

#[test]
fn a_clone_comes_from_a_remote_it_may_take_and_never_goes_inside_another_repository() {
	let mut one = One::new(
		"place git choice",
		&[("backup", "/mnt/usb/proj.git"), ORIGIN],
	);
	let mut odd = described("proj", &[("backup", "/mnt/usb/proj.git"), ORIGIN], 'a');
	odd.upstream = Some("backup".to_owned());
	one.commit_with(&[odd]);
	let personal = one.library.personal_space();
	let mut one = forget_index(one);
	fs::remove_dir_all(one.root.join("proj")).expect("deletes");
	let to_clone = one
		.library
		.repositories_to_clone(personal, one.folder)
		.expect("lists");
	let proj = to_clone
		.iter()
		.find(|repository| repository.path == "proj")
		.expect("listed");
	assert_eq!(
		(proj.remote.as_str(), proj.refused.as_deref()),
		("origin", None)
	);
	let _ = one.tick();
}

#[test]
fn a_repository_recorded_inside_another_one_s_folder_is_never_cloned_there() {
	let mut one = One::new("place git nested", &[ORIGIN]);
	let personal = one.library.personal_space();
	// Another replica records a repository inside a folder where proj is.
	let proj = make_folder(
		&mut one.library,
		(one.folder, "proj"),
		now() + 8_000,
		&mut one.rng,
	);
	let vendor = make_folder(
		&mut one.library,
		(proj, "vendor"),
		now() + 8_000,
		&mut one.rng,
	);
	let [home, name] = placed(vendor, "x");
	one.library
		.create_entity(
			personal,
			&[nibkeep_std::GIT_REPOSITORY],
			vec![
				home,
				name,
				(
					nibkeep_std::GIT_REMOTE,
					Value::Text("origin https://example.com/x.git".to_owned()),
				),
			],
			now() + 9_000,
			&mut one.rng,
		)
		.expect("records");
	let one = forget_index(one);
	let to_clone = one
		.library
		.repositories_to_clone(personal, one.folder)
		.expect("lists");
	let inside = to_clone
		.iter()
		.find(|repository| repository.path == "proj/vendor/x")
		.expect("listed");
	assert_eq!(
		inside.refused.as_deref(),
		Some("it is inside another Git repository")
	);
}

#[test]
fn a_copy_with_nothing_left_deletes_no_repository_without_force() {
	let mut rng = TestRng::new("place git emptied");
	let (_, mut library) = library("place git emptied, laptop", &mut rng);
	let root = scratch("place git emptied, on laptop");
	repository_at(&root, "proj");
	let personal = library.personal_space();
	let repositories = [described("proj", &[ORIGIN], 'a')];
	let folder = library
		.start_place_with(
			(personal, None),
			&root,
			&Commit::new(None).with_repositories(&repositories),
			now() + 1_000,
			&mut rng,
		)
		.expect("starts")
		.folder;
	fs::remove_dir_all(root.join("proj")).expect("empties");
	assert!(matches!(
		library.commit_place(
			personal,
			folder,
			&Commit::new(None).with_repositories(&[]),
			now() + 2_000,
			&mut rng
		),
		Err(NodeError::PlaceEmptied(_))
	));
}

#[cfg(unix)]
#[test]
fn a_repository_in_a_folder_that_cannot_be_read_is_not_taken_for_deleted() {
	use std::os::unix::fs::PermissionsExt as _;
	let mut rng = TestRng::new("place git unreadable");
	let (_, mut library) = library("place git unreadable, laptop", &mut rng);
	let root = scratch("place git unreadable, on laptop");
	write(&root, "notes.md", b"notes\n");
	repository_at(&root, "work/proj");
	let personal = library.personal_space();
	let repositories = [described("work/proj", &[ORIGIN], 'a')];
	let folder = library
		.start_place_with(
			(personal, None),
			&root,
			&Commit::new(None).with_repositories(&repositories),
			now() + 1_000,
			&mut rng,
		)
		.expect("starts")
		.folder;
	fs::set_permissions(root.join("work"), fs::Permissions::from_mode(0o000)).expect("locks");
	let committed = library.commit_place(
		personal,
		folder,
		&Commit::new(None).with_repositories(&[]),
		now() + 2_000,
		&mut rng,
	);
	fs::set_permissions(root.join("work"), fs::Permissions::from_mode(0o755)).expect("unlocks");
	nibkeep_testkit::assert_empty!(committed.expect("commits").repositories);
	assert_eq!(
		library
			.folder_repositories(personal, folder)
			.expect("lists")
			.len(),
		1
	);
}

#[test]
fn a_move_counts_when_either_end_is_chosen() {
	let mut one = One::new("place git move chosen", &[ORIGIN]);
	let entity = one.recorded()[0].entity;
	fs::create_dir(one.root.join("tools")).expect("makes a folder");
	fs::rename(one.root.join("proj"), one.root.join("tools/proj")).expect("moves");
	let at = one.tick();
	let personal = one.library.personal_space();
	let repositories = [described("tools/proj", &[ORIGIN], 'a')];
	let committed = one
		.library
		.commit_place(
			personal,
			one.folder,
			&Commit::new(None)
				.with_paths(vec!["proj".to_owned()])
				.with_repositories(&repositories),
			at,
			&mut one.rng,
		)
		.expect("commits");
	assert_eq!(
		committed.repositories,
		[PlaceChange {
			path: "tools/proj".to_owned(),
			change: Change::Moved {
				from: "proj".to_owned()
			}
		}]
	);
	assert_eq!(one.recorded()[0].entity, entity);
}

#[test]
fn a_folder_whose_git_is_gone_is_no_repository_any_longer() {
	let mut one = One::new("place git no longer", &[ORIGIN]);
	fs::remove_dir_all(one.root.join("proj/.git")).expect("deletes");
	let changes = one.commit_with(&[]);
	assert_eq!(
		changes,
		[PlaceChange {
			path: "proj".to_owned(),
			change: Change::Deleted
		}]
	);
	let personal = one.library.personal_space();
	let entries = one
		.library
		.folder_entries(personal, one.folder)
		.expect("lists");
	assert!(entries.iter().any(|entry| entry.path == "proj/code.rs"));
}

#[test]
fn nothing_is_written_into_a_git_repository_s_folder() {
	let mut two = Two::new("place git nothing inside", &[ORIGIN]);
	let personal = two.desk.personal_space();
	let folder = two.one.folder;
	two.clone_proj(&described("proj", &[ORIGIN], 'a'));
	// Another replica records a file inside a folder where proj is.
	let laptop = &mut two.one;
	let proj = make_folder(
		&mut laptop.library,
		(folder, "proj"),
		now() + 84_000,
		&mut laptop.rng,
	);
	two.one
		.library
		.create_entity(
			personal,
			&[nibkeep_std::FILE],
			placed(proj, ".envrc").into(),
			now() + 85_000,
			&mut two.one.rng,
		)
		.expect("records");
	two.sync();
	two.desk.update_place(personal, folder).expect("updates");
	assert!(!two.on_desk.join("proj/.envrc").exists());
}

#[test]
fn a_commit_cut_short_records_no_repository() {
	let mut one = One::new("place git cut short", &[ORIGIN]);
	write(&one.root, "a.txt", b"a\n");
	write(&one.root, "b.txt", b"b\n");
	repository_at(&one.root, "lib");
	let at = one.tick();
	let personal = one.library.personal_space();
	let repositories = [
		described("proj", &[ORIGIN], 'a'),
		described("lib", &[("origin", "https://example.com/me/lib.git")], 'b'),
	];
	one.library
		.commit_place(
			personal,
			one.folder,
			&Commit::new(None)
				.cut_after(1)
				.with_repositories(&repositories),
			at,
			&mut one.rng,
		)
		.expect("commits a part");
	assert_eq!(one.recorded().len(), 1);
}

#[test]
fn files_in_a_folder_that_became_a_repository_are_left_to_git() {
	let mut two = Two::new("place git became repository", &[ORIGIN]);
	write(&two.one.root, "notes/todo.md", b"todo\n");
	write(&two.one.root, "notes/old.md", b"old\n");
	two.one.commit_with(&[]);
	two.sync();
	let personal = two.desk.personal_space();
	let folder = two.one.folder;
	two.desk.update_place(personal, folder).expect("updates");
	// The person makes notes a repository on the desk; the laptop edits and deletes.
	fs::create_dir(two.on_desk.join("notes/.git")).expect("makes a repository");
	write(&two.one.root, "notes/todo.md", b"todo, edited\n");
	fs::remove_file(two.one.root.join("notes/old.md")).expect("deletes");
	two.one.commit_with(&[]);
	two.sync();
	two.desk.update_place(personal, folder).expect("updates");
	assert_eq!(
		fs::read_to_string(two.on_desk.join("notes/todo.md")).expect("reads"),
		"todo\n"
	);
	assert!(two.on_desk.join("notes/old.md").exists());
}

#[test]
fn an_upstream_that_is_no_remote_s_name_is_not_recorded() {
	let mut one = One::new("place git upstream address", &[ORIGIN]);
	let mut odd = described("proj", &[ORIGIN], 'a');
	odd.upstream = Some("https://ada:secret-token@example.com/fork.git".to_owned());
	odd.branch = Some("other".to_owned());
	one.commit_with(&[odd]);
	let recorded = one.recorded();
	assert_eq!(recorded[0].branch.as_deref(), Some("other"));
	assert_ne!(
		recorded[0].upstream.as_deref(),
		Some("https://ada:secret-token@example.com/fork.git")
	);
}

#[test]
fn a_bare_repository_is_neither_files_nor_a_reference() {
	let mut one = One::new("place git bare", &[ORIGIN]);
	write(
		&one.root,
		"backups/notes.git/HEAD",
		b"ref: refs/heads/main\n",
	);
	write(
		&one.root,
		"backups/notes.git/hooks/post-receive",
		b"#!/bin/sh\n",
	);
	fs::create_dir_all(one.root.join("backups/notes.git/objects")).expect("makes a folder");
	fs::create_dir_all(one.root.join("backups/notes.git/refs")).expect("makes a folder");
	one.commit_with(&[]);
	let personal = one.library.personal_space();
	let entries = one
		.library
		.folder_entries(personal, one.folder)
		.expect("lists");
	assert!(
		entries
			.iter()
			.all(|entry| !entry.path.starts_with("backups/"))
	);
	let status = one
		.library
		.place_status(personal, one.folder)
		.expect("status");
	assert_eq!(status.repositories, ["proj"]);
}

#[test]
fn a_clone_is_refused_once_what_the_person_agreed_to_changed() {
	let mut two = Two::new("place git agreed", &[ORIGIN]);
	let personal = two.desk.personal_space();
	let folder = two.one.folder;
	let asked = two
		.desk
		.repositories_to_clone(personal, folder)
		.expect("lists")
		.remove(0);
	// Meanwhile the laptop moves it.
	fs::create_dir(two.one.root.join("tools")).expect("makes a folder");
	fs::rename(two.one.root.join("proj"), two.one.root.join("tools/proj")).expect("moves");
	two.one
		.commit_with(&[described("tools/proj", &[ORIGIN], 'a')]);
	two.sync();
	assert!(matches!(
		two.desk.prepare_clone(personal, folder, &asked),
		Err(NodeError::RepositoryChanged(_))
	));
	assert!(!two.on_desk.join("tools/proj").exists());
}

#[test]
fn branches_checked_out_apart_on_two_devices_are_a_conflict_to_settle() {
	let mut two = Two::new("place git branches apart", &[ORIGIN]);
	let personal = two.desk.personal_space();
	let folder = two.one.folder;
	let cloned = described("proj", &[ORIGIN], 'a');
	two.clone_proj(&cloned);
	let mut on_laptop = described("proj", &[ORIGIN], 'a');
	on_laptop.branch = Some("laptop-work".to_owned());
	two.one.commit_with(&[on_laptop]);
	let mut on_desk = cloned;
	on_desk.branch = Some("desk-work".to_owned());
	let at = two.one.tick();
	two.desk
		.commit_place(
			personal,
			folder,
			&Commit::new(None).with_repositories(&[on_desk]),
			at,
			&mut two.one.rng,
		)
		.expect("commits");
	two.sync();
	for library in [&two.one.library, &two.desk] {
		let conflicts = library
			.conflicts(personal, common::this_day())
			.expect("lists");
		assert!(
			conflicts
				.iter()
				.any(|conflict| conflict.field == nibkeep_std::GIT_BRANCH && conflict.clash),
			"{conflicts:?}"
		);
	}
}

/// What the log says of repositories, newest first: each entry's changes to them.
fn logged(one: &One, path: Option<&str>) -> Vec<Vec<(String, Change)>> {
	let personal = one.library.personal_space();
	one.library
		.folder_log(personal, one.folder, path)
		.expect("reads")
		.into_iter()
		.map(|entry| {
			assert!(
				entry.changes.iter().all(|change| change.path != "proj"),
				"a repository is none of the files: {:?}",
				entry.changes
			);
			entry
				.repositories
				.into_iter()
				.map(|change| (change.path, change.change))
				.collect()
		})
		.collect()
}

/// The last revision of a folder.
fn last_revision(one: &One) -> EntityId {
	let personal = one.library.personal_space();
	one.library
		.folder_log(personal, one.folder, None)
		.expect("reads")[0]
		.revision
		.expect("a commit")
}

/// What the last revision changed, as its diff shows it.
fn last_diff(one: &One) -> Vec<FileDiff> {
	let personal = one.library.personal_space();
	one.library
		.revision_diff(personal, last_revision(one), false)
		.expect("diffs")
		.expect("a revision")
}

const BACKUP: (&str, &str) = ("backup", "git@backup.example:me/proj.git");

#[test]
fn the_log_lists_every_change_to_what_a_folder_records_of_a_repository() {
	let mut one = One::new("place git log", &[ORIGIN]);
	let edited = || vec![("proj".to_owned(), Change::Edited)];
	// A remote added, then taken away, which states nothing new of the repository; then its
	// branch, with none checked out; then a pin, and its end.
	one.commit_with(&[described("proj", &[ORIGIN, BACKUP], 'a')]);
	one.commit_with(&[described("proj", &[ORIGIN], 'a')]);
	let mut detached = described("proj", &[ORIGIN], 'a');
	detached.branch = None;
	one.commit_with(std::slice::from_ref(&detached));
	let personal = one.library.personal_space();
	for pinned in [Some(commit('a')), None] {
		let at = one.tick();
		one.library
			.pin_repository(
				personal,
				one.folder,
				"proj",
				pinned.as_deref(),
				at,
				&mut one.rng,
			)
			.expect("pins");
	}
	// A commit of a file alone says nothing of the repository.
	write(&one.root, "notes.md", b"notes, again\n");
	one.commit_with(&[detached]);
	let new = vec![("proj".to_owned(), Change::New)];
	assert_eq!(
		logged(&one, None),
		[
			vec![],
			edited(),
			edited(),
			edited(),
			edited(),
			edited(),
			new.clone()
		]
	);
	// The log of the repository's own path leaves the file's commit out.
	assert_eq!(
		logged(&one, Some("proj")),
		[edited(), edited(), edited(), edited(), edited(), new]
	);
}

#[test]
fn the_log_follows_a_repository_that_moved_and_was_deleted() {
	let mut one = One::new("place git log moves", &[ORIGIN]);
	fs::create_dir(one.root.join("tools")).expect("makes a folder");
	fs::rename(one.root.join("proj"), one.root.join("tools/proj")).expect("moves");
	one.commit_with(&[described("tools/proj", &[ORIGIN], 'a')]);
	fs::remove_dir_all(one.root.join("tools/proj")).expect("deletes");
	one.commit_with(&[]);
	let from = "proj".to_owned();
	assert_eq!(
		logged(&one, None),
		[
			vec![("tools/proj".to_owned(), Change::Deleted)],
			vec![("tools/proj".to_owned(), Change::Moved { from })],
			vec![("proj".to_owned(), Change::New)],
		]
	);
}

#[test]
fn the_log_of_a_path_is_of_what_held_it_last() {
	let mut one = One::new("place git log path", &[ORIGIN]);
	let proj = || described("proj", &[ORIGIN], 'a');
	fs::remove_file(one.root.join("notes.md")).expect("deletes");
	one.commit_with(&[proj()]);
	// A repository takes the path of the file, and goes too.
	fs::create_dir_all(one.root.join("notes.md/.git")).expect("makes a repository");
	one.commit_with(&[described("notes.md", &[ORIGIN], 'b'), proj()]);
	fs::remove_dir_all(one.root.join("notes.md")).expect("deletes");
	one.commit_with(&[proj()]);
	assert_eq!(
		logged(&one, Some("notes.md")),
		[
			vec![("notes.md".to_owned(), Change::Deleted)],
			vec![("notes.md".to_owned(), Change::New)],
		]
	);
}

#[test]
fn a_revision_s_diff_shows_what_it_changed_of_a_repository_s_record() {
	let mut one = One::new("place git revision diff", &[ORIGIN]);
	let first = last_diff(&one);
	let shown: Vec<(&str, &Change, bool)> = first
		.iter()
		.map(|diff| (diff.path.as_str(), &diff.change, diff.repository))
		.collect();
	assert_eq!(
		shown,
		[
			("notes.md", &Change::New, false),
			("proj", &Change::New, true)
		]
	);
	assert_eq!(
		first[1].patch.as_deref(),
		Some(
			"--- a/proj\n+++ b/proj\n@@ -0,0 +1,2 @@\n\
			+remote origin https://example.com/me/proj.git\n+branch main -> origin/main\n"
		)
	);
	let ssh = ("origin", "git@example.com:me/proj.git");
	one.commit_with(&[described("proj", &[ssh], 'a')]);
	let diff = last_diff(&one);
	assert_eq!(diff.len(), 1, "{diff:?}");
	assert_eq!(diff[0].change, Change::Edited);
	assert!(!diff[0].binary && !diff[0].secret);
	assert_eq!(
		diff[0].patch.as_deref(),
		Some(
			"--- a/proj\n+++ b/proj\n@@ -1,2 +1,2 @@\n\
			-remote origin https://example.com/me/proj.git\n\
			+remote origin git@example.com:me/proj.git\n branch main -> origin/main\n"
		)
	);
	// A pin is a commit, and the only one that shows.
	let at = one.tick();
	let personal = one.library.personal_space();
	one.library
		.pin_repository(
			personal,
			one.folder,
			"proj",
			Some(&commit('a')),
			at,
			&mut one.rng,
		)
		.expect("pins");
	let patch = last_diff(&one)[0].patch.clone().expect("a diff");
	assert!(
		patch.contains(&format!("\n+commit {}\n", commit('a'))),
		"{patch}"
	);
	// Moved as it was, it has no lines to show.
	fs::create_dir(one.root.join("tools")).expect("makes a folder");
	fs::rename(one.root.join("proj"), one.root.join("tools/proj")).expect("moves");
	one.commit_with(&[described("tools/proj", &[ssh], 'a')]);
	let from = "proj".to_owned();
	let moved = last_diff(&one);
	assert_eq!(moved.len(), 1, "{moved:?}");
	assert_eq!(moved[0].path, "tools/proj");
	assert_eq!(moved[0].change, Change::Moved { from });
	assert_eq!(moved[0].patch, None);
	// Deleted, its record goes.
	fs::remove_dir_all(one.root.join("tools/proj")).expect("deletes");
	one.commit_with(&[]);
	let gone = last_diff(&one);
	assert_eq!(gone[0].change, Change::Deleted);
	let patch = gone[0].patch.as_deref().expect("a diff");
	assert!(
		patch.contains("\n-remote origin git@example.com:me/proj.git\n"),
		"{patch}"
	);
}

#[test]
fn a_branch_shows_on_one_line_with_the_branch_it_follows() {
	let fork = ("fork", "git@example.com:me/fork.git");
	let mut one = One::new("place git branch line", &[ORIGIN, fork]);
	let mut lines_after = |upstream: Option<(&str, &str)>| {
		let mut now = described("proj", &[ORIGIN, fork], 'a');
		now.branch = Some("fix/x".to_owned());
		now.upstream = upstream.map(|(remote, _)| remote.to_owned());
		now.upstream_branch = upstream.map(|(_, there)| there.to_owned());
		one.commit_with(&[now]);
		let patch = last_diff(&one)[0].patch.clone().expect("a diff");
		let changed: Vec<String> = patch
			.lines()
			.skip(2)
			.filter(|line| line.starts_with(['+', '-']))
			.map(ToOwned::to_owned)
			.collect();
		changed
	};
	// A branch of its own, not pushed yet.
	assert_eq!(
		lines_after(None),
		["-branch main -> origin/main", "+branch fix/x"]
	);
	assert_eq!(
		lines_after(Some(("origin", "fix/x"))),
		["-branch fix/x", "+branch fix/x -> origin/fix/x"]
	);
	// Named otherwise there, and then on another remote.
	assert_eq!(
		lines_after(Some(("origin", "bug"))),
		[
			"-branch fix/x -> origin/fix/x",
			"+branch fix/x -> origin/bug"
		]
	);
	assert_eq!(
		lines_after(Some(("fork", "fix/x"))),
		["-branch fix/x -> origin/bug", "+branch fix/x -> fork/fix/x"]
	);
}

#[test]
fn a_branch_s_name_on_its_remote_is_recorded_only_if_it_is_another() {
	let mut one = One::new("place git upstream branch", &[ORIGIN]);
	assert_eq!(one.recorded()[0].upstream_branch, None);
	let mut renamed = described("proj", &[ORIGIN], 'a');
	renamed.upstream_branch = Some("trunk".to_owned());
	assert_eq!(one.commit_with(&[renamed.clone()]).len(), 1);
	assert_eq!(one.recorded()[0].upstream_branch.as_deref(), Some("trunk"));
	nibkeep_testkit::assert_empty!(one.commit_with(&[renamed]));
	one.commit_with(&[described("proj", &[ORIGIN], 'a')]);
	assert_eq!(one.recorded()[0].upstream_branch, None);
}

#[test]
fn a_branch_is_recorded_with_what_it_follows_not_with_what_another_device_s_did() {
	let fork = ("fork", "git@example.com:me/fork.git");
	let mut two = Two::new("place git branch whole", &[ORIGIN, fork]);
	let personal = two.desk.personal_space();
	let folder = two.one.folder;
	let cloned = described("proj", &[ORIGIN, fork], 'a');
	two.clone_proj(&cloned);
	let mut on_laptop = cloned.clone();
	on_laptop.branch = Some("laptop-work".to_owned());
	on_laptop.upstream = Some("fork".to_owned());
	on_laptop.upstream_branch = Some("theirs".to_owned());
	two.one.commit_with(&[on_laptop]);
	two.sync();
	// The desk's branch follows `origin`, as the one before it did there.
	let mut on_desk = cloned;
	on_desk.branch = Some("desk-work".to_owned());
	on_desk.upstream_branch = Some("desk-work".to_owned());
	let at = two.one.tick();
	two.desk
		.commit_place(
			personal,
			folder,
			&Commit::new(None).with_repositories(&[on_desk]),
			at,
			&mut two.one.rng,
		)
		.expect("commits");
	let recorded = two
		.desk
		.folder_repositories(personal, folder)
		.expect("lists");
	assert_eq!(recorded[0].branch.as_deref(), Some("desk-work"));
	assert_eq!(recorded[0].upstream.as_deref(), Some("origin"));
	assert_eq!(recorded[0].upstream_branch, None);
}

#[test]
fn what_a_branch_follows_is_not_recorded_over_the_branch_another_device_switched_to() {
	let mut two = Two::new("place git upstream elsewhere", &[ORIGIN]);
	let personal = two.desk.personal_space();
	let folder = two.one.folder;
	two.clone_proj(&described("proj", &[ORIGIN], 'a'));
	let mut on_laptop = described("proj", &[ORIGIN], 'a');
	on_laptop.branch = Some("fix/x".to_owned());
	on_laptop.upstream_branch = Some("fix/x".to_owned());
	two.one.commit_with(&[on_laptop]);
	two.sync();
	// The desk stays on `main`, which follows another branch now.
	let mut on_desk = described("proj", &[ORIGIN], 'a');
	on_desk.upstream_branch = Some("trunk".to_owned());
	let at = two.one.tick();
	let committed = two
		.desk
		.commit_place(
			personal,
			folder,
			&Commit::new(None).with_repositories(&[on_desk]),
			at,
			&mut two.one.rng,
		)
		.expect("commits");
	nibkeep_testkit::assert_empty!(committed.repositories);
	let recorded = two
		.desk
		.folder_repositories(personal, folder)
		.expect("lists");
	assert_eq!(recorded[0].branch.as_deref(), Some("fix/x"));
	assert_eq!(recorded[0].upstream_branch, None);
}

#[test]
fn a_name_on_the_remote_counts_only_for_the_branch_it_is_of() {
	let mut one = One::new("place git upstream of another", &[ORIGIN]);
	let mut on = |branch: &str, there: &str| {
		let mut now = described("proj", &[ORIGIN], 'a');
		now.branch = Some(branch.to_owned());
		now.upstream_branch = Some(there.to_owned());
		one.commit_with(&[now]);
		one.recorded().remove(0)
	};
	assert_eq!(on("fix/x", "bug").upstream_branch.as_deref(), Some("bug"));
	// Another branch that follows the same one is recorded as it is.
	assert_eq!(on("fix/y", "bug").upstream_branch.as_deref(), Some("bug"));
	assert_eq!(on("fix/x", "bug").upstream_branch.as_deref(), Some("bug"));
	// A `nib` that does not know the field switches to another branch and leaves it.
	let personal = one.library.personal_space();
	let entity = one.recorded()[0].entity;
	let at = one.tick();
	let main = vec![Value::Text("main".to_owned())];
	one.library
		.edit_entity(
			personal,
			entity,
			vec![Edit::Set(nibkeep_std::GIT_BRANCH, main)],
			&common::today(),
			at,
			&mut one.rng,
		)
		.expect("edits");
	assert_eq!(one.recorded()[0].branch.as_deref(), Some("main"));
	assert_eq!(one.recorded()[0].upstream_branch, None);
	// Nor does it come back with the branch it was of, once a commit saw it.
	let mut on = |branch: &str, there: &str| {
		let mut now = described("proj", &[ORIGIN], 'a');
		now.branch = Some(branch.to_owned());
		now.upstream_branch = Some(there.to_owned());
		one.commit_with(&[now]);
		one.recorded().remove(0)
	};
	assert_eq!(on("fix/z", "fix/z").upstream_branch, None);
	assert_eq!(on("fix/x", "fix/x").upstream_branch, None);
}

#[test]
fn a_clone_takes_the_branch_by_its_name_on_the_remote_it_comes_from() {
	let fork = ("fork", "git@example.com:me/fork.git");
	let mut two = Two::new("place git clone upstream branch", &[ORIGIN, fork]);
	let mut work = described("proj", &[ORIGIN, fork], 'a');
	work.branch = Some("fix/x".to_owned());
	work.upstream = Some("fork".to_owned());
	work.upstream_branch = Some("bug".to_owned());
	two.one.commit_with(&[work.clone()]);
	two.sync();
	let proj = two.proj_to_clone();
	assert_eq!(proj.remote, "fork");
	assert_eq!(proj.branch.as_deref(), Some("fix/x"));
	assert_eq!(proj.remote_branch.as_deref(), Some("bug"));
	// Nothing Git could read as an option.
	work.upstream_branch = Some("--upload-pack=touch".to_owned());
	two.one.commit_with(&[work.clone()]);
	two.sync();
	assert!(two.proj_to_clone().refused.is_some());
	// The name is the followed remote's, and no other's.
	work.remotes = vec![
		("origin".to_owned(), ORIGIN.1.to_owned()),
		("fork".to_owned(), "/mnt/usb/fork.git".to_owned()),
	];
	work.upstream_branch = Some("bug".to_owned());
	two.one.commit_with(&[work]);
	two.sync();
	let proj = two.proj_to_clone();
	assert_eq!(proj.remote, "origin");
	assert_eq!((proj.remote_branch, proj.refused), (None, None));
}

#[test]
fn a_diff_of_the_copy_shows_what_a_commit_would_record_of_a_repository() {
	let mut one = One::new("place git copy diff", &[ORIGIN]);
	let personal = one.library.personal_space();
	write(&one.root, "notes.md", b"notes, again\n");
	repository_at(&one.root, "another");
	let now = [
		described("another", &[BACKUP], 'b'),
		described("proj", &[ORIGIN, BACKUP], 'a'),
	];
	let read = |found: &[String]| {
		assert_eq!(found, ["another", "proj"]);
		now.to_vec()
	};
	let before_commit = one
		.library
		.place_diff(personal, one.folder, (false, 0), &read)
		.expect("diffs");
	let shown: Vec<(&str, &Change, bool)> = before_commit
		.iter()
		.map(|diff| (diff.path.as_str(), &diff.change, diff.repository))
		.collect();
	assert_eq!(
		shown,
		[
			("another", &Change::New, true),
			("notes.md", &Change::Edited, false),
			("proj", &Change::Edited, true),
		]
	);
	let patch = before_commit[2].patch.as_deref().expect("a diff");
	assert!(
		patch.ends_with("\n+remote backup git@backup.example:me/proj.git\n"),
		"{patch}"
	);
	// It is what the commit records.
	one.commit_with(&now);
	let revision = last_revision(&one);
	let recorded = one
		.library
		.revision_diff_with_context(personal, revision, (false, 0))
		.expect("diffs")
		.expect("a revision");
	assert_eq!(recorded, before_commit);
	nibkeep_testkit::assert_empty!(
		one.library
			.place_diff(personal, one.folder, (false, 0), &read)
			.expect("diffs")
	);
}

#[test]
fn a_revert_leaves_repositories_and_says_so() {
	let mut one = One::new("place git revert", &[ORIGIN]);
	one.commit_with(&[described("proj", &[ORIGIN, BACKUP], 'a')]);
	let personal = one.library.personal_space();
	let reverted = one
		.library
		.revert_in_folder(personal, one.folder, last_revision(&one))
		.expect("reverts");
	assert_eq!(reverted.skipped.len(), 1, "{reverted:?}");
	assert_eq!(reverted.skipped[0].0, "proj");
	assert!(
		reverted.skipped[0].1.contains("Git repository"),
		"{reverted:?}"
	);
	nibkeep_testkit::assert_empty!(reverted.written);
}

#[test]
fn what_another_replica_records_of_a_repository_forges_no_line_and_no_path() {
	let mut one = One::new("place git forged", &[ORIGIN]);
	let personal = one.library.personal_space();
	let entity = one.recorded()[0].entity;
	let mut edit = |field, value: &str| {
		one.at += 1_000;
		one.library
			.edit_entity(
				personal,
				entity,
				vec![Edit::Set(field, vec![Value::Text(value.to_owned())])],
				&common::today(),
				one.at,
				&mut one.rng,
			)
			.expect("edits");
	};
	edit(
		nibkeep_std::GIT_BRANCH,
		"main\nremote origin forged\u{1b}[2J",
	);
	one.commit_with(&[described("proj", &[ORIGIN, BACKUP], 'a')]);
	let patch = last_diff(&one)[0].patch.clone().expect("a diff");
	assert!(!patch.contains("\nremote origin forged"), "{patch}");
	assert!(!patch.contains("\n remote origin forged"), "{patch}");
	assert!(!patch.contains('\u{1b}'), "{patch}");
	// At a path out of the folder it is nowhere, and no such path is shown.
	one.at += 1_000;
	one.library
		.edit_entity(
			personal,
			entity,
			placing(one.folder, "../elsewhere"),
			&common::today(),
			one.at,
			&mut one.rng,
		)
		.expect("edits");
	let log = one
		.library
		.folder_log(personal, one.folder, None)
		.expect("reads");
	assert_eq!(
		log[0].repositories,
		[PlaceChange {
			path: "proj".to_owned(),
			change: Change::Deleted
		}]
	);
}

/// What Git says of the repositories in a live place, by path, as its reader in a test has it,
/// and how often it was asked about each.
#[derive(Clone, Default)]
struct Told {
	says: Arc<Mutex<BTreeMap<String, GitRepository>>>,
	asked: Arc<Mutex<Vec<String>>>,
}

impl Told {
	fn reader(&self) -> GitReader {
		let told = self.clone();
		GitReader::new(move |_, paths| {
			let says = told.says.lock().expect("no test failed");
			(told.asked.lock().expect("no test failed")).extend(paths.iter().cloned());
			(paths.iter())
				.filter_map(|path| says.get(path).cloned())
				.collect()
		})
	}

	fn say(&self, repository: GitRepository) {
		let mut says = self.says.lock().expect("no test failed");
		says.insert(repository.path.clone(), repository);
	}

	/// What it was asked about since the last time.
	fn asked(&self) -> Vec<String> {
		std::mem::take(&mut *self.asked.lock().expect("no test failed"))
	}
}

/// Writes one of the files by which Git keeps what a repository's branch, remotes and commits
/// are, as Git does.
fn git_writes(root: &Path, file: &str, content: &str) {
	let path = root.join(file);
	fs::create_dir_all(path.parent().expect("a folder")).expect("makes folders");
	fs::write(path, content).expect("writes");
}

/// A live place that holds a repository at `proj`, kept in step as the holder of the sync role
/// does, at the seconds told from its start.
struct LiveGit {
	one: One,
	told: Told,
	paces: Paces,
	start: Instant,
}

impl LiveGit {
	fn new(name: &str) -> Self {
		let mut one = One::new(name, &[ORIGIN]);
		one.set_live();
		let told = Told::default();
		told.say(described("proj", &[ORIGIN], 'a'));
		git_writes(&one.root, "proj/.git/HEAD", "ref: refs/heads/main\n");
		Self {
			one,
			told,
			paces: Paces::new(),
			start: Instant::now(),
		}
	}

	/// Makes a pass, and returns what it recorded of repositories, by path, and in how many
	/// seconds from the start the next is due.
	fn pass(&mut self, seconds: u64) -> (Vec<PlaceChange>, Option<u64>) {
		let git = self.told.reader();
		let keeping = Keeping::new()
			.paced(&mut self.paces, self.start + Duration::from_secs(seconds))
			.reading_git(&git);
		let one = &mut self.one;
		let (personal, at) = (one.library.personal_space(), one.tick());
		let kept = (one.library).keep_in_step(personal, one.folder, keeping, at, &mut one.rng);
		let mut recorded = kept.expect("keeps in step").repositories;
		recorded.sort_by(|a, b| a.path.cmp(&b.path));
		let next = self.paces.next_look();
		(recorded, next.map(|next| (next - self.start).as_secs()))
	}
}

fn changed(path: &str, change: Change) -> PlaceChange {
	PlaceChange {
		path: path.to_owned(),
		change,
	}
}

#[test]
fn a_live_place_records_a_repository_once_it_rests() {
	let mut live = LiveGit::new("live git");
	let root = live.one.root.clone();
	// Git is asked once about one that is there, and again only once something was done in it.
	assert_eq!(live.pass(0), (vec![], None));
	assert_eq!(live.told.asked(), ["proj"]);
	assert_eq!(live.pass(10), (vec![], None));
	write(&root, "proj/code.rs", b"fn main() { run() }\n");
	assert_eq!(live.pass(20), (vec![], None));
	assert_eq!(live.told.asked(), [""; 0]);
	// A branch checked out is recorded once the repository rests.
	let mut on_branch = described("proj", &[ORIGIN], 'b');
	on_branch.branch = Some("fix".to_owned());
	(on_branch.upstream, on_branch.upstream_branch) = (None, None);
	live.told.say(on_branch.clone());
	git_writes(&root, "proj/.git/HEAD", "ref: refs/heads/fix\n");
	assert_eq!(live.pass(30), (vec![], Some(32)));
	git_writes(&root, "proj/.git/logs/HEAD", "checkout\n");
	assert_eq!(live.pass(31), (vec![], Some(33)));
	assert_eq!(live.told.asked(), [""; 0]);
	assert_eq!(live.pass(33), (vec![changed("proj", Change::Edited)], None));
	assert_eq!(live.told.asked(), ["proj"]);
	assert_eq!(live.one.recorded()[0].branch.as_deref(), Some("fix"));
	// A commit asks Git, and records nothing, as the repository is not pinned.
	on_branch.commit = Some(commit('c'));
	live.told.say(on_branch);
	git_writes(&root, "proj/.git/logs/HEAD", "checkout\ncommit\n");
	live.pass(40);
	assert_eq!(live.pass(42), (vec![], None));
	assert_eq!(live.told.asked(), ["proj"]);
	// Git's own files are as Git left them, and none came.
	let git_folder = root.join("proj/.git");
	let mut held: Vec<String> = common::files(&git_folder)
		.into_iter()
		.map(|(path, content)| {
			let path = path.strip_prefix(&git_folder).unwrap_or(&path);
			let path = path.to_string_lossy().replace('\\', "/");
			format!("{path}: {}", String::from_utf8_lossy(&content))
		})
		.collect();
	held.sort();
	assert_eq!(
		held,
		[
			"HEAD: ref: refs/heads/fix\n",
			"logs/HEAD: checkout\ncommit\n"
		]
	);
}

#[test]
fn a_live_place_records_repositories_that_come_move_and_go() {
	let mut live = LiveGit::new("live git moved");
	let root = live.one.root.clone();
	live.pass(0);
	live.told.say(described("moved", &[ORIGIN], 'a'));
	let other = [("origin", "https://example.com/me/other.git")];
	live.told.say(described("other", &other, 'd'));
	fs::rename(root.join("proj"), root.join("moved")).expect("moves");
	repository_at(&root, "other");
	assert_eq!(live.pass(50), (vec![], Some(52)));
	let from = "proj".to_owned();
	let expected = vec![
		changed("moved", Change::Moved { from }),
		changed("other", Change::New),
	];
	assert_eq!(live.pass(52), (expected, None));
	fs::remove_dir_all(root.join("other")).expect("deletes");
	assert_eq!(live.pass(60).0, []);
	assert_eq!(live.pass(62).0, [changed("other", Change::Deleted)]);
	let recorded = live.one.recorded();
	assert_eq!(recorded.len(), 1);
	assert_eq!(recorded[0].path, "moved");
}

#[test]
fn a_live_place_with_no_reader_of_git_leaves_repositories_as_they_are() {
	let mut one = One::new("live no git", &[ORIGIN]);
	one.set_live();
	let personal = one.library.personal_space();
	let folder = one.folder;
	fs::remove_dir_all(one.root.join("proj")).expect("deletes");
	let at = one.tick();
	let kept = one
		.library
		.keep_in_step(personal, folder, Keeping::new(), at, &mut one.rng)
		.expect("keeps in step");
	assert_eq!(kept.repositories, []);
	assert_eq!(one.recorded().len(), 1);
	// With one, and all recorded at once, it is gone from the space too.
	let at = one.tick();
	let git = Told::default().reader();
	let keeping = Keeping::new().reading_git(&git);
	let kept = one
		.library
		.keep_in_step(personal, folder, keeping, at, &mut one.rng)
		.expect("keeps in step");
	assert_eq!(kept.repositories.len(), 1);
	assert_eq!(one.recorded(), []);
}
