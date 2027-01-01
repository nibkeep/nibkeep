//! A folder that has a place of its own on a device, in another place there: it is on the disk
//! once, and the other place has a link to it in its stead ([technical design: places]).
//!
//! [technical design: places]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#151-places

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use nibkeep_base::{EntityId, SpaceId};
use nibkeep_files::top;
use nibkeep_model::Value;
use nibkeep_node::{
	Change, Commit, Edit, FolderPoint, GitRepository, Keeping, KeptInStep, Library, NodeError,
	PlaceMode, PlaceStatus, Updated,
};
use nibkeep_testkit::{TestRng, assert_empty};

use crate::common::copies::{edit_unseen, new_folder, scratch, write_at};
use crate::common::{self, library, link_in_place_of, make_folder, now, placing, today};

/// A library with the folder `Work` in its space, and `Work/Site` in that, each with a file.
struct Nested {
	name: String,
	library: Library,
	personal: SpaceId,
	work: EntityId,
	site: EntityId,
	at: u64,
	rng: TestRng,
}

impl Nested {
	/// With nothing in a place that stays.
	fn new(name: &str) -> Self {
		let name = format!("place links, {name}");
		let mut rng = TestRng::new(&name);
		let (_, mut library) = library(&name, &mut rng);
		let personal = library.personal_space();
		let work = make_folder(&mut library, (top(personal), "Work"), now(), &mut rng);
		let site = make_folder(&mut library, (work, "Site"), now(), &mut rng);
		let mut nested = Self {
			name,
			library,
			personal,
			work,
			site,
			at: now() + 10_000,
			rng,
		};
		let filling = nested.keep(work, "filling");
		write_at(&filling, "plan.txt", b"plan\n");
		write_at(&filling, "Site/index.html", b"<h1>\n");
		write_at(&filling, "Site/css/all.css", b"p {}\n");
		nested.commit(work);
		nested.stop_keeping(&filling);
		nested
	}

	fn tick(&mut self) -> u64 {
		self.at += 1_000;
		self.at
	}

	fn try_keep(&mut self, folder: EntityId, into: &Path) -> Result<(), NodeError> {
		let at = self.tick();
		let written = self.library.write_folder(
			self.personal,
			folder,
			into,
			FolderPoint::Now,
			at,
			&mut self.rng,
		)?;
		assert_empty!(written.skipped);
		Ok(())
	}

	/// Writes a folder into a new one on the disk, which is its place from then on.
	fn keep(&mut self, folder: EntityId, name: &str) -> PathBuf {
		let into = new_folder(&format!("{}, {name}", self.name));
		self.try_keep(folder, &into).expect("writes");
		into
	}

	fn delete(&mut self, entity: EntityId) {
		let at = self.tick();
		let gone = vec![Edit::Delete];
		self.library
			.edit_entity(self.personal, entity, gone, &today(), at, &mut self.rng)
			.expect("deletes");
	}

	/// Deletes the record of the place at `root`, whose folder stays on the disk.
	fn stop_keeping(&mut self, root: &Path) {
		let path = Value::Text(root.to_string_lossy().into_owned());
		let places = self
			.library
			.entities(self.personal, Some(&nibkeep_std::FOLDER_PLACE));
		let place = (places.expect("lists").iter())
			.map(|listed| listed.id)
			.find(|&place| {
				let view = self.library.entity(self.personal, place, today().day);
				let view = view.expect("reads").expect("it is there");
				let paths = view.values(&nibkeep_std::PATH);
				paths.iter().any(|value| value.value == path)
			})
			.expect("the place is recorded");
		self.delete(place);
	}

	/// Puts a folder of the space elsewhere in it, or gives it another name.
	fn put(&mut self, folder: EntityId, inside: EntityId, name: &str) {
		let at = self.tick();
		let placed = placing(inside, name);
		self.library
			.edit_entity(self.personal, folder, placed, &today(), at, &mut self.rng)
			.expect("puts it there");
	}

	fn commit(&mut self, folder: EntityId) -> Vec<(String, Change)> {
		let at = self.tick();
		let committed = self
			.library
			.commit_place(self.personal, folder, &Commit::new(None), at, &mut self.rng)
			.expect("commits");
		(committed.changes.into_iter())
			.map(|change| (change.path, change.change))
			.collect()
	}

	fn pull(&self, folder: EntityId) -> Updated {
		self.library
			.update_place(self.personal, folder)
			.expect("pulls")
	}

	fn status(&self, folder: EntityId) -> PlaceStatus {
		self.library
			.place_status(self.personal, folder)
			.expect("status")
	}

	fn set_live(&mut self, folder: EntityId) {
		let at = self.tick();
		self.library
			.set_place_mode(self.personal, folder, PlaceMode::Live, at, &mut self.rng)
			.expect("sets it live");
	}

	fn pass(&mut self, folder: EntityId) -> KeptInStep {
		let at = self.tick();
		self.library
			.keep_in_step(self.personal, folder, Keeping::new(), at, &mut self.rng)
			.expect("keeps in step")
	}

	/// The paths of the files that the space has in a folder.
	fn paths(&self, folder: EntityId) -> Vec<String> {
		let entries = self.library.folder_entries(self.personal, folder);
		(entries.expect("reads").into_iter())
			.map(|entry| entry.path)
			.collect()
	}

	/// The whole space, as a folder.
	fn all(&self) -> EntityId {
		top(self.personal)
	}

	/// Asserts that nothing is left to do in a place, which has these links.
	fn assert_in_step(&self, folder: EntityId, links: &[(&str, &Path)]) {
		let status = self.status(folder);
		assert_empty!(status.changes);
		assert_empty!(status.behind);
		assert_empty!(status.skipped);
		assert_empty!(status.conflicts);
		assert_eq!(status.linked, linked(links));
		for (path, to) in links {
			assert_link(&status.root.join(path), to);
		}
	}
}

fn linked(links: &[(&str, &Path)]) -> Vec<(String, PathBuf)> {
	(links.iter())
		.map(|&(path, to)| (path.to_owned(), to.to_path_buf()))
		.collect()
}

fn is_link(at: &Path) -> bool {
	fs::symlink_metadata(at).is_ok_and(|metadata| metadata.is_symlink())
}

fn assert_link(at: &Path, to: &Path) {
	assert!(is_link(at), "{} is no link", at.display());
	assert_eq!(fs::read_link(at).expect("reads the link"), to);
}

#[test]
fn taking_a_folder_away_takes_the_link_to_one_with_its_own_place_and_not_that() {
	let mut nested = Nested::new("taken away");
	let site = nested.keep(nested.site, "site");
	let work = nested.keep(nested.work, "work");
	nested.assert_in_step(nested.work, &[("Site", &site)]);
	let at = nested.tick();
	let taken = nested
		.library
		.take_away_place(nested.personal, nested.work, at, &mut nested.rng)
		.expect("takes it away");
	assert_empty!(taken.left);
	assert_eq!(fs::read_dir(&work).expect("lists").count(), 0);
	assert!(site.join("css/all.css").is_file());
	nested.assert_in_step(nested.site, &[]);
	assert_eq!(nested.paths(nested.work).len(), 3);
}

/// Removes a link to a folder, and nothing behind it.
fn remove_link(at: &Path) {
	assert!(is_link(at));
	let removed = fs::remove_dir(at).or_else(|_| fs::remove_file(at));
	removed.expect("removes the link");
}

/// All that a folder on the disk holds itself, links not followed, by path.
fn on_disk(root: &Path) -> BTreeSet<String> {
	let mut held = BTreeSet::new();
	let mut folders = vec![root.to_path_buf()];
	while let Some(folder) = folders.pop() {
		for entry in fs::read_dir(folder).expect("lists") {
			let at = entry.expect("an entry").path();
			let path = at.strip_prefix(root).expect("is in it").to_string_lossy();
			let path = path.replace('\\', "/");
			if !is_link(&at) && at.is_dir() {
				held.insert(format!("{path}/"));
				folders.push(at);
			} else {
				held.insert(path);
			}
		}
	}
	held
}

fn set(paths: &[&str]) -> BTreeSet<String> {
	paths.iter().map(|&path| path.to_owned()).collect()
}

#[test]
fn a_folder_kept_already_is_a_link_in_a_place_written_after_it() {
	let mut nested = Nested::new("kept first");
	let (work, site) = (nested.work, nested.site);
	let own = nested.keep(site, "site");
	let outer = nested.keep(work, "work");
	assert_eq!(on_disk(&outer), set(&["plan.txt", "Site"]));
	assert_eq!(on_disk(&own), set(&["index.html", "css/", "css/all.css"]));
	nested.assert_in_step(work, &[("Site", &own)]);
	nested.assert_in_step(site, &[]);
	// What is saved through the link is saved in the folder's own place, and recorded from it.
	write_at(&outer, "Site/index.html", b"<h1>New\n");
	assert_eq!(
		fs::read(own.join("index.html")).expect("reads"),
		b"<h1>New\n"
	);
	assert_empty!(nested.commit(work));
	assert_eq!(
		nested.commit(site),
		[("index.html".to_owned(), Change::Edited)]
	);
	nested.assert_in_step(work, &[("Site", &own)]);
	assert_eq!(nested.pull(work), Updated::default());
	nested.assert_in_step(site, &[]);
	// A folder still has one place.
	let twice = new_folder("place links, kept first, twice");
	assert!(matches!(
		nested.try_keep(site, &twice),
		Err(NodeError::PlaceHereAlready(there)) if there == own
	));
	// And no place is made inside another through the link.
	assert!(matches!(
		nested
			.library
			.would_start_place((nested.personal, None), &outer.join("Site/css")),
		Err(NodeError::PlaceInPlace(_))
	));
}

#[test]
fn a_copy_turns_into_a_link_once_its_folder_has_a_place_of_its_own() {
	let mut nested = Nested::new("copied first");
	let (work, site) = (nested.work, nested.site);
	let outer = nested.keep(work, "work");
	let own = nested.keep(site, "site");
	// Until a pull, the copy is as it was.
	let status = nested.status(work);
	assert_eq!(status.behind, ["Site/"]);
	assert_empty!(status.changes);
	assert!(outer.join("Site/index.html").is_file());
	let updated = nested.pull(work);
	assert_eq!(updated.linked, linked(&[("Site", &own)]));
	assert_empty!(updated.deleted);
	assert_empty!(updated.kept);
	assert_eq!(on_disk(&outer), set(&["plan.txt", "Site"]));
	nested.assert_in_step(work, &[("Site", &own)]);
	nested.assert_in_step(site, &[]);
	assert_eq!(nested.pull(work), Updated::default());
	assert_eq!(nested.paths(site), ["css/all.css", "index.html"]);
}

#[test]
fn a_copy_with_edits_stays_until_they_are_committed() {
	let mut nested = Nested::new("copied, edited");
	let (work, site) = (nested.work, nested.site);
	let outer = nested.keep(work, "work");
	write_at(&outer, "Site/index.html", b"<h1>Edited\n");
	write_at(&outer, "Site/new.txt", b"new\n");
	let own = nested.keep(site, "site");
	let updated = nested.pull(work);
	assert_empty!(updated.linked);
	let [(path, why)] = &updated.kept[..] else {
		panic!("{updated:?}");
	};
	assert_eq!(path, "Site/");
	assert!(why.contains("not recorded"), "{why}");
	assert_eq!(
		fs::read(outer.join("Site/index.html")).expect("reads"),
		b"<h1>Edited\n"
	);
	assert_eq!(nested.commit(work).len(), 2);
	assert_eq!(nested.pull(work).linked, linked(&[("Site", &own)]));
	nested.assert_in_step(work, &[("Site", &own)]);
	// The edits are the folder's, so its own place gets them.
	let mut written = nested.pull(site).written;
	written.sort();
	assert_eq!(written, ["index.html", "new.txt"]);
	assert_eq!(
		fs::read(own.join("index.html")).expect("reads"),
		b"<h1>Edited\n"
	);
}

#[test]
fn a_copy_with_an_edit_that_only_its_hash_tells_stays_until_it_is_committed() {
	let mut nested = Nested::new("copied, edited unseen");
	let (work, site) = (nested.work, nested.site);
	let outer = nested.keep(work, "work");
	// Written long before it was read, so that its size and time are taken for the copy's.
	write_at(&outer, "Site/index.html", b"<h1>\n");
	assert_empty!(nested.status(work).changes);
	edit_unseen(&outer.join("Site/index.html"), b"<h2>\n");
	assert_empty!(nested.status(work).changes);
	nested.keep(site, "site");
	let updated = nested.pull(work);
	assert_empty!(updated.linked);
	assert_eq!(updated.kept.len(), 1, "{updated:?}");
	assert_eq!(
		fs::read(outer.join("Site/index.html")).expect("reads"),
		b"<h2>\n"
	);
}

#[test]
fn what_is_deleted_from_a_copy_that_goes_is_deleted_nowhere_else() {
	let mut nested = Nested::new("copied, deleted");
	let (work, site) = (nested.work, nested.site);
	let outer = nested.keep(work, "work");
	let own = nested.keep(site, "site");
	fs::remove_file(outer.join("Site/index.html")).expect("deletes");
	assert_empty!(nested.commit(work));
	assert_eq!(nested.pull(work).linked, linked(&[("Site", &own)]));
	assert_eq!(nested.paths(site), ["css/all.css", "index.html"]);
	nested.assert_in_step(work, &[("Site", &own)]);
	// The same with the whole copy, before the link came.
	nested.stop_keeping(&own);
	nested.pull(work);
	let own = nested.keep(site, "site again");
	fs::remove_dir_all(outer.join("Site")).expect("deletes");
	assert_empty!(nested.commit(work));
	assert_eq!(nested.pull(work).linked, linked(&[("Site", &own)]));
	assert_eq!(nested.paths(site), ["css/all.css", "index.html"]);
	nested.assert_in_step(work, &[("Site", &own)]);
	// And with a link.
	let other = nested.keep(nested.all(), "all");
	nested.assert_in_step(nested.all(), &[("Work", &outer)]);
	remove_link(&other.join("Work"));
	assert_empty!(nested.commit(nested.all()));
	assert_eq!(nested.status(nested.all()).behind, ["Work/"]);
	let updated = nested.pull(nested.all());
	assert_eq!(updated.linked, linked(&[("Work", &outer)]));
	assert_eq!(nested.paths(work).len(), 3);
}

#[test]
fn a_copy_with_what_no_commit_takes_stays() {
	let mut nested = Nested::new("copied, ignored");
	let (work, site) = (nested.work, nested.site);
	let outer = nested.keep(work, "work");
	write_at(&outer, ".nibignore", b"*.log\n");
	nested.commit(work);
	write_at(&outer, "Site/build.log", b"built\n");
	let own = nested.keep(site, "site");
	let updated = nested.pull(work);
	assert_empty!(updated.linked);
	assert_eq!(updated.kept.len(), 1, "{updated:?}");
	assert!(outer.join("Site/build.log").is_file());
	assert!(outer.join("Site/index.html").is_file());
	// What arrives goes on arriving in it.
	write_at(&own, "index.html", b"<h1>Own\n");
	nested.commit(site);
	assert_eq!(nested.pull(work).written, ["Site/index.html"]);
	fs::remove_file(outer.join("Site/build.log")).expect("deletes");
	assert_eq!(nested.pull(work).linked, linked(&[("Site", &own)]));
}

#[test]
fn a_git_repository_in_a_copy_that_goes_stays_with_its_work() {
	let mut nested = Nested::new("copied, git");
	let (work, site) = (nested.work, nested.site);
	let outer = nested.keep(work, "work");
	write_at(&outer, "Site/tool/.git/HEAD", b"ref: refs/heads/main\n");
	write_at(&outer, "Site/tool/main.c", b"int main;\n");
	let own = nested.keep(site, "site");
	let updated = nested.pull(work);
	assert_empty!(updated.linked);
	assert_eq!(updated.kept.len(), 1, "{updated:?}");
	assert!(outer.join("Site/tool/main.c").is_file());
	// Once it moved to the folder's own place, the link comes.
	fs::rename(outer.join("Site/tool"), own.join("tool")).expect("moves");
	assert_eq!(nested.pull(work).linked, linked(&[("Site", &own)]));
	assert!(own.join("tool/main.c").is_file());
}

#[test]
fn a_live_place_shows_links_too() {
	let mut nested = Nested::new("live");
	let (work, site) = (nested.work, nested.site);
	let outer = nested.keep(work, "work");
	nested.set_live(work);
	assert_eq!(nested.pass(work), KeptInStep::default());
	// An edit that is not recorded yet as the folder gets a place of its own.
	write_at(&outer, "Site/index.html", b"<h1>Saved\n");
	let own = nested.keep(site, "site");
	let kept = nested.pass(work);
	assert_eq!(kept.recorded.len(), 1);
	assert_eq!(kept.updated.linked, linked(&[("Site", &own)]));
	assert_empty!(kept.waiting);
	nested.assert_in_step(work, &[("Site", &own)]);
	assert_eq!(nested.pull(site).written, ["index.html"]);
	assert_eq!(nested.pass(work), KeptInStep::default());
	// Both live, and an edit through the link.
	nested.set_live(site);
	write_at(&outer, "Site/css/all.css", b"p { margin: 0 }\n");
	assert_empty!(nested.pass(work).recorded);
	assert_eq!(nested.pass(site).recorded.len(), 1);
	assert_eq!(nested.pass(work), KeptInStep::default());
	assert_eq!(nested.pass(site), KeptInStep::default());
}

#[test]
fn a_link_is_the_seat_of_its_folder_which_moves_with_it() {
	if !common::FILES_HAVE_NUMBERS {
		return;
	}
	let mut nested = Nested::new("moved");
	let (work, site) = (nested.work, nested.site);
	let own = nested.keep(site, "site");
	let outer = nested.keep(work, "work");
	// Renamed here, it is renamed in the space.
	fs::rename(outer.join("Site"), outer.join("Web")).expect("renames the link");
	let from = "Site/".to_owned();
	assert_eq!(
		nested.commit(work),
		[("Web/".to_owned(), Change::Moved { from })]
	);
	nested.assert_in_step(work, &[("Web", &own)]);
	assert_eq!(
		nested.paths(work),
		["Web/css/all.css", "Web/index.html", "plan.txt"]
	);
	assert_link(&outer.join("Web"), &own);
	// Moved in the space, the link moves.
	let pages = {
		let at = nested.tick();
		make_folder(&mut nested.library, (work, "Pages"), at, &mut nested.rng)
	};
	nested.put(site, pages, "Site");
	let updated = nested.pull(work);
	assert_eq!(
		updated.moved,
		[("Web/".to_owned(), "Pages/Site/".to_owned())]
	);
	nested.assert_in_step(work, &[("Pages/Site", &own)]);
	// With the folder that it is in, too, here and there.
	fs::rename(outer.join("Pages"), outer.join("Sites")).expect("renames");
	nested.commit(work);
	nested.assert_in_step(work, &[("Sites/Site", &own)]);
	nested.put(pages, work, "All");
	nested.pull(work);
	nested.assert_in_step(work, &[("All/Site", &own)]);
	// Out of the folder, the link goes, and its folder stays.
	nested.put(site, nested.all(), "Site");
	assert_eq!(nested.pull(work).deleted, ["All/Site/"]);
	assert_eq!(on_disk(&outer), set(&["plan.txt", "All/"]));
	nested.assert_in_step(work, &[]);
	assert!(own.join("index.html").is_file());
	nested.assert_in_step(site, &[]);
}

#[test]
fn no_deletion_in_the_outer_place_takes_a_folder_from_its_own() {
	let mut nested = Nested::new("deleted");
	let (work, site) = (nested.work, nested.site);
	let pages = {
		let at = nested.tick();
		make_folder(&mut nested.library, (work, "Pages"), at, &mut nested.rng)
	};
	nested.put(site, pages, "Site");
	let own = nested.keep(site, "site");
	let outer = nested.keep(work, "work");
	write_at(&outer, "Pages/notes.txt", b"notes\n");
	nested.commit(work);
	// The folder that it is in, with a file there.
	assert_empty!(nested.status(work).changes);
	remove_link(&outer.join("Pages/Site"));
	fs::remove_dir_all(outer.join("Pages")).expect("deletes");
	assert_eq!(
		nested.commit(work),
		[("Pages/notes.txt".to_owned(), Change::Deleted)]
	);
	assert_eq!(nested.paths(site), ["css/all.css", "index.html"]);
	assert_eq!(nested.pull(work).linked, linked(&[("Pages/Site", &own)]));
	nested.assert_in_step(work, &[("Pages/Site", &own)]);
	// Nor one asked for.
	for path in ["Pages/Site", "Pages", ""] {
		let removed =
			(nested.library).remove_in_folder(nested.personal, work, &[path.to_owned()], true);
		assert!(
			matches!(&removed, Err(NodeError::OwnPlace { own: there, .. }) if *there == own),
			"{removed:?}"
		);
	}
	assert_link(&outer.join("Pages/Site"), &own);
	// The folder deleted, the link goes, and what is on the disk stays.
	nested.delete(site);
	assert_eq!(nested.pull(work).deleted, ["Pages/Site/"]);
	nested.assert_in_step(work, &[]);
	assert!(own.join("index.html").is_file());
}

#[test]
fn a_folder_without_a_place_of_its_own_any_more_is_written_again() {
	let mut nested = Nested::new("own place gone");
	let (work, site) = (nested.work, nested.site);
	let own = nested.keep(site, "site");
	let outer = nested.keep(work, "work");
	nested.stop_keeping(&own);
	let status = nested.status(work);
	assert_empty!(status.linked);
	assert_empty!(status.changes);
	assert_eq!(status.behind, ["Site/css/all.css", "Site/index.html"]);
	let mut written = nested.pull(work).written;
	written.sort();
	assert_eq!(written, ["Site/css/all.css", "Site/index.html"]);
	assert_eq!(
		on_disk(&outer),
		set(&[
			"plan.txt",
			"Site/",
			"Site/index.html",
			"Site/css/",
			"Site/css/all.css"
		])
	);
	nested.assert_in_step(work, &[]);
	assert!(own.join("index.html").is_file());
	// Another place of its own, and the link leads there.
	let again = nested.keep(site, "site again");
	assert_eq!(nested.pull(work).linked, linked(&[("Site", &again)]));
	nested.stop_keeping(&again);
	let third = nested.keep(site, "site once more");
	assert_eq!(nested.status(work).behind, ["Site/"]);
	assert_eq!(nested.pull(work).linked, linked(&[("Site", &third)]));
	nested.assert_in_step(work, &[("Site", &third)]);
}

#[test]
fn a_folder_kept_again_is_not_taken_for_what_its_former_place_held() {
	let mut nested = Nested::new("kept again");
	let work = nested.work;
	let former = nested.keep(work, "former");
	write_at(&former, "draft.txt", b"draft\n");
	nested.commit(work);
	let draft = nested.library.locate("draft.txt").expect("finds it").1;
	nested.put(draft, work, "letter.txt");
	nested.stop_keeping(&former);
	let outer = nested.keep(work, "again");
	assert_eq!(
		nested.paths(work),
		[
			"Site/css/all.css",
			"Site/index.html",
			"letter.txt",
			"plan.txt"
		]
	);
	nested.assert_in_step(work, &[]);
	assert_eq!(nested.pull(work), Updated::default());
	assert!(outer.join("letter.txt").is_file());
	nested.assert_in_step(work, &[]);
}

#[test]
fn a_folder_put_in_the_place_of_a_link_gives_its_files_to_the_folder() {
	let mut nested = Nested::new("folder for a link");
	let (work, site) = (nested.work, nested.site);
	let own = nested.keep(site, "site");
	let outer = nested.keep(work, "work");
	remove_link(&outer.join("Site"));
	write_at(&outer, "Site/more.txt", b"more\n");
	assert_eq!(
		nested.commit(work),
		[("Site/more.txt".to_owned(), Change::New)]
	);
	assert_eq!(nested.pull(work).linked, linked(&[("Site", &own)]));
	nested.assert_in_step(work, &[("Site", &own)]);
	assert_eq!(nested.pull(site).written, ["more.txt"]);
	assert_eq!(
		nested.paths(site),
		["css/all.css", "index.html", "more.txt"]
	);
}

#[test]
fn another_link_to_a_folder_of_the_place_is_recorded_as_nothing() {
	let mut nested = Nested::new("two links");
	let (work, site) = (nested.work, nested.site);
	let own = nested.keep(site, "site");
	let outer = nested.keep(work, "work");
	fs::create_dir(outer.join("Again")).expect("makes a folder");
	link_in_place_of(&outer.join("Again"), &own);
	let status = nested.status(work);
	assert_empty!(status.changes);
	let [(path, _)] = &status.skipped[..] else {
		panic!("{status:?}");
	};
	assert_eq!(path, "Again");
	assert_empty!(nested.commit(work));
	assert_link(&outer.join("Again"), &own);
	assert_link(&outer.join("Site"), &own);
}

#[test]
fn a_new_place_in_a_folder_kept_here_is_a_link_there() {
	let mut nested = Nested::new("started");
	let work = nested.work;
	let outer = nested.keep(work, "work");
	let tool = scratch("place links, started, tool");
	write_at(&tool, "main.c", b"int main;\n");
	let at = nested.tick();
	let started = nested
		.library
		.start_place_with(
			(nested.personal, Some(work)),
			&tool,
			&Commit::new(None),
			at,
			&mut nested.rng,
		)
		.expect("starts");
	let name = "place links, started, tool";
	assert_eq!(nested.status(work).behind, [format!("{name}/")]);
	assert_eq!(nested.pull(work).linked, linked(&[(name, &started.root)]));
	nested.assert_in_step(work, &[(name, &started.root)]);
	assert_link(&outer.join(name), &started.root);
}

#[test]
fn a_move_by_command_takes_the_link_along() {
	let mut nested = Nested::new("moved by command");
	let (work, site) = (nested.work, nested.site);
	let own = nested.keep(site, "site");
	let outer = nested.keep(work, "work");
	let move_to = |nested: &mut Nested, from, to| {
		let at = nested.tick();
		nested
			.library
			.move_in_folder(nested.personal, work, (from, to), at, &mut nested.rng)
			.expect("moves");
	};
	move_to(&mut nested, "Site", "Web");
	nested.assert_in_step(work, &[("Web", &own)]);
	assert!(!is_link(&outer.join("Site")));
	move_to(&mut nested, "Web", "sites/Web");
	nested.assert_in_step(work, &[("sites/Web", &own)]);
	move_to(&mut nested, "sites", "pages");
	nested.assert_in_step(work, &[("pages/Web", &own)]);
	assert_eq!(on_disk(&outer), set(&["plan.txt", "pages/", "pages/Web"]));
	assert_eq!(on_disk(&own), set(&["index.html", "css/", "css/all.css"]));
	nested.assert_in_step(site, &[]);
}

#[test]
fn a_link_that_nibignore_names_is_one_all_the_same() {
	let mut nested = Nested::new("ignored");
	let (work, site) = (nested.work, nested.site);
	let own = nested.keep(site, "site");
	let outer = nested.keep(work, "work");
	write_at(&outer, ".nibignore", b"Site\nPages\n");
	assert_eq!(nested.commit(work).len(), 1);
	nested.assert_in_step(work, &[("Site", &own)]);
	fs::rename(outer.join("Site"), outer.join("Pages")).expect("renames the link");
	assert_empty!(nested.status(work).changes);
	assert_eq!(nested.pull(work).linked, linked(&[("Site", &own)]));
	assert_link(&outer.join("Site"), &own);
	assert_eq!(nested.paths(site), ["css/all.css", "index.html"]);
}

#[test]
fn a_repository_in_a_folder_with_a_place_of_its_own_is_recorded_from_there() {
	let mut nested = Nested::new("repository");
	let (work, site) = (nested.work, nested.site);
	let own = nested.keep(site, "site");
	let outer = nested.keep(work, "work");
	write_at(&own, "tool/.git/HEAD", b"ref: refs/heads/main\n");
	let described = [GitRepository {
		path: "tool".to_owned(),
		remotes: vec![(
			"origin".to_owned(),
			"https://example.com/me/tool.git".to_owned(),
		)],
		branch: Some("main".to_owned()),
		upstream: Some("origin".to_owned()),
		upstream_branch: Some("main".to_owned()),
		commit: None,
	}];
	let commit_with = |nested: &mut Nested, folder, repositories: &[GitRepository]| {
		let at = nested.tick();
		let commit = Commit::new(None).with_repositories(repositories);
		let committed =
			(nested.library).commit_place(nested.personal, folder, &commit, at, &mut nested.rng);
		committed.expect("commits").repositories.len()
	};
	assert_eq!(commit_with(&mut nested, site, &described), 1);
	assert_eq!(nested.pull(work), Updated::default());
	// The outer place sees no repository there, and deletes none.
	assert_eq!(commit_with(&mut nested, work, &[]), 0);
	assert_empty!(nested.status(work).repositories);
	let recorded = |folder| {
		let recorded = nested.library.folder_repositories(nested.personal, folder);
		recorded.expect("reads").len()
	};
	assert_eq!((recorded(work), recorded(site)), (0, 1));
	assert_link(&outer.join("Site"), &own);
}

#[test]
fn a_restore_and_a_revert_leave_a_folder_with_a_place_of_its_own() {
	let mut nested = Nested::new("restored");
	let (work, site) = (nested.work, nested.site);
	let outer = nested.keep(work, "work");
	fs::remove_file(outer.join("Site/index.html")).expect("deletes");
	write_at(&outer, "plan.txt", b"another plan\n");
	let at = nested.tick();
	let commit = Commit::new(Some("Both"));
	let revision = nested
		.library
		.commit_place(nested.personal, work, &commit, at, &mut nested.rng)
		.expect("commits")
		.revision
		.expect("a revision");
	let own = nested.keep(site, "site");
	nested.pull(work);
	let before = FolderPoint::AsOf(at - 1);
	let restored = nested
		.library
		.restore_in_folder(nested.personal, work, "", before)
		.expect("restores");
	assert_eq!(restored.written, ["plan.txt"]);
	assert_eq!(on_disk(&outer), set(&["plan.txt", "Site"]));
	assert!(!own.join("index.html").exists());
	fs::write(outer.join("plan.txt"), b"another plan\n").expect("writes");
	let reverted = nested
		.library
		.revert_in_folder(nested.personal, work, revision)
		.expect("reverts");
	assert_eq!(reverted.written, ["plan.txt"]);
	assert!(!own.join("index.html").exists());
	assert_link(&outer.join("Site"), &own);
}
