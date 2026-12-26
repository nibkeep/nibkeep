//! Which folder of a space a place keeps: found by its ID, path or name, or the whole space;
//! made in another folder; and each in one place of a device
//! ([technical design: places by commits]).
//!
//! [technical design: places by commits]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#155-places-by-commits

use std::collections::BTreeSet;
use std::path::Path;

use nibkeep_base::{EntityId, SpaceId};
use nibkeep_crypto::PassphraseParams;
use nibkeep_files::top;
use nibkeep_node::{Commit, FolderPoint, Library, NewProtection, NodeError};
use nibkeep_std::{BOOK, LOGIN};
use nibkeep_testkit::TestRng;

use crate::common::copies::{new_folder, scratch, write_at};
use crate::common::{library, make_folder, placing, today};

/// 2026-10-10T12:00:00Z, in milliseconds.
fn now() -> u64 {
	nibkeep_testkit::millis_at("2026-10-10", 12, 0)
}

/// The paths of the files that a folder shows.
fn paths(library: &Library, space: SpaceId, folder: EntityId) -> BTreeSet<String> {
	let entries = library.folder_entries(space, folder).expect("reads");
	entries.into_iter().map(|entry| entry.path).collect()
}

#[test]
fn a_folder_is_found_by_its_id_its_path_or_its_name_and_a_space_by_its_own() {
	let mut rng = TestRng::new("place homes found");
	let (_, mut library) = library("place homes found", &mut rng);
	let personal = library.personal_space();
	let work = make_folder(&mut library, (top(personal), "Work"), now(), &mut rng);
	let site = make_folder(&mut library, (work, "Site"), now(), &mut rng);
	let old = make_folder(&mut library, (top(personal), "Old"), now(), &mut rng);
	let old_site = make_folder(&mut library, (old, "Site"), now(), &mut rng);
	let shared = library
		.create_space("Household", now() + 1_000, &mut rng)
		.expect("makes a space");
	for (reference, found) in [
		(site.to_string().as_str(), site),
		("Work/Site", site),
		("Old/Site", old_site),
		("Work", work),
		("work", work),
	] {
		let located = library.locate_folder(reference).expect("finds it");
		assert_eq!(located, (personal, found), "{reference}");
	}
	// Two folders have the name, and their paths tell them apart.
	assert!(matches!(
		library.locate_folder("Site"),
		Err(NodeError::Ambiguous { candidates, .. }) if candidates.len() == 2
	));
	assert!(matches!(
		library.locate_folder("Work/Nothing"),
		Err(NodeError::NoEntity(_))
	));
	// A whole space, by its name or its ID.
	for reference in ["household", &shared.to_string()] {
		let located = library.locate_folder(reference).expect("finds it");
		assert_eq!(located, (shared, top(shared)), "{reference}");
	}
	// At the top, a folder comes before others of its name, and before a space.
	let top_site = make_folder(&mut library, (top(personal), "Site"), now(), &mut rng);
	assert_eq!(
		library.locate_folder("Site").expect("finds it"),
		(personal, top_site)
	);
	let household = make_folder(&mut library, (work, "Household"), now(), &mut rng);
	assert_eq!(
		library.locate_folder("Household").expect("finds it"),
		(personal, household)
	);
	// In the space chosen alone.
	library.choose_space(Some(shared)).expect("chooses it");
	assert!(library.locate_folder("Work").is_err());
	assert_eq!(
		library.locate_folder("Household").expect("finds it"),
		(shared, top(shared))
	);
}

#[test]
fn a_place_is_made_in_a_folder_of_the_space() {
	let mut rng = TestRng::new("place homes made in");
	let (_, mut library) = library("place homes made in", &mut rng);
	let personal = library.personal_space();
	let work = make_folder(&mut library, (top(personal), "Work"), now(), &mut rng);
	let site = scratch("place homes made in, site");
	write_at(&site, "index.html", b"<h1>\n");
	let mut start = |library: &mut Library, home, at: &Path| {
		let commit = Commit::new(None);
		library.start_place_with((personal, Some(home)), at, &commit, now() + 1_000, &mut rng)
	};
	let started = start(&mut library, work, &site).expect("starts");
	let name = "place homes made in, site";
	assert_eq!(
		paths(&library, personal, work),
		BTreeSet::from([format!("{name}/index.html")])
	);
	// Also in a folder that this device keeps, which has a link to it in its stead.
	let inside = scratch("place homes made in, inside");
	write_at(&inside, "a.txt", b"a\n");
	let nested = start(&mut library, started.folder, &inside).expect("starts");
	let status = library
		.place_status(personal, started.folder)
		.expect("status");
	let path = "place homes made in, inside".to_owned();
	assert_eq!(status.linked, [(path, nested.root)]);
	let inside = scratch("place homes made in, a book");
	let book = library
		.create_entity(
			personal,
			&[BOOK],
			vec![],
			now() + 2_000,
			&mut TestRng::new("place homes made in, book"),
		)
		.expect("adds a book");
	assert!(matches!(
		start(&mut library, book, &inside),
		Err(NodeError::NotAFolder(_))
	));
}

#[test]
fn a_folder_has_one_place_on_a_device() {
	let mut rng = TestRng::new("place homes once");
	let (_, mut library) = library("place homes once", &mut rng);
	let personal = library.personal_space();
	let work = make_folder(&mut library, (top(personal), "Work"), now(), &mut rng);
	let site = make_folder(&mut library, (work, "Site"), now(), &mut rng);
	let pages = make_folder(&mut library, (site, "Pages"), now(), &mut rng);
	let other = make_folder(&mut library, (work, "Other"), now(), &mut rng);
	let mut clone = |library: &mut Library, folder, name: &str, at| {
		let into = new_folder(&format!("place homes once, {name}"));
		library
			.write_folder(personal, folder, &into, at, now() + 1_000, &mut rng)
			.map(|_| into)
	};
	let kept = clone(&mut library, site, "site", FolderPoint::Now).expect("writes");
	let twice = clone(&mut library, site, "twice", FolderPoint::Now);
	assert!(
		matches!(&twice, Err(NodeError::PlaceHereAlready(there)) if *there == kept),
		"{twice:?}"
	);
	// But what holds it, what it holds and what is beside it can have places too.
	let whole = clone(&mut library, top(personal), "whole", FolderPoint::Now).expect("writes");
	let work_here = clone(&mut library, work, "work", FolderPoint::Now).expect("writes");
	let pages_here = clone(&mut library, pages, "pages", FolderPoint::Now).expect("writes");
	clone(&mut library, other, "other", FolderPoint::Now).expect("writes");
	for (folder, at) in [(top(personal), whole), (work, work_here), (site, kept)] {
		library.update_place(personal, folder).expect("pulls");
		for (path, own) in library
			.place_status(personal, folder)
			.expect("status")
			.linked
		{
			assert_eq!(std::fs::read_link(at.join(path)).expect("a link"), own);
		}
	}
	assert!(pages_here.is_dir());
	// A picture of the past is no copy.
	let past = FolderPoint::AsOf(now() + 2_000);
	clone(&mut library, work, "past", past).expect("writes a picture");
}

#[test]
fn a_whole_space_is_a_place_without_what_is_attached_to_its_records() {
	let mut rng = TestRng::new("place homes whole");
	let (_, mut library) = library("place homes whole", &mut rng);
	let personal = library.personal_space();
	let cheap = PassphraseParams::new(64, 1, 1).expect("valid");
	let passphrase = NewProtection::Passphrase("tr0ub4dor", cheap);
	library
		.set_up_secrets(&passphrase, now(), &mut rng)
		.expect("sets up");
	let whole = top(personal);
	let papers = make_folder(&mut library, (whole, "Papers"), now(), &mut rng);
	let login = library
		.create_entity(personal, &[LOGIN], vec![], now(), &mut rng)
		.expect("adds a login");
	let scan = library
		.add_secret_file(
			personal,
			"passport.pdf",
			&b"a passport"[..],
			&[login],
			now() + 1_000,
			&mut rng,
		)
		.expect("adds")
		.file;
	let into = new_folder("place homes whole, on disk");
	let written = library
		.write_folder(
			personal,
			whole,
			&into,
			FolderPoint::Now,
			now() + 2_000,
			&mut rng,
		)
		.expect("writes");
	assert_eq!(written.written, ["Papers/"]);
	assert!(into.join("Papers").is_dir());
	assert!(!into.join("passport.pdf").exists());
	// What is new there goes to the top, or to the folder it is in.
	write_at(&into, "list.txt", b"milk\n");
	write_at(&into, "Papers/tax.txt", b"tax\n");
	library
		.commit_place(
			personal,
			whole,
			&Commit::new(Some("Papers")),
			now() + 3_000,
			&mut rng,
		)
		.expect("commits");
	assert_eq!(
		paths(&library, personal, whole),
		["Papers/tax.txt", "list.txt"].map(str::to_owned).into()
	);
	assert_eq!(
		paths(&library, personal, papers),
		["tax.txt".to_owned()].into()
	);
	let status = library.place_status(personal, whole).expect("status");
	nibkeep_testkit::assert_empty!(status.changes);
	nibkeep_testkit::assert_empty!(status.behind);
	// Once the person puts the scan into a folder, it is a file as any other.
	library
		.edit_entity(
			personal,
			scan,
			placing(papers, "passport.pdf"),
			&today(),
			now() + 4_000,
			&mut rng,
		)
		.expect("puts it there");
	assert!(paths(&library, personal, papers).contains("passport.pdf"));
}
