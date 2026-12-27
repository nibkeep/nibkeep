//! The drafts that a user's replicas tell each other: each newer record replaces the one before,
//! parts come only for a record that names them, and go with it.

use std::fs;
use std::io::Read;
use std::path::PathBuf;

use nibkeep_base::{EntityId, Hash, SpaceId};
use nibkeep_crypto::rand_core::Rng;
use nibkeep_crypto::{BlobReader, Key, SigningKey};
use nibkeep_log::SpaceKeys;
use nibkeep_log::drafts::{Draft, DraftContent, DraftPart, DraftsOf, DraftsRecord};
use nibkeep_store::{KeptDrafts, NewPart};
use nibkeep_testkit::TestRng;

/// A user's two devices, by the drafts that each keeps.
struct Devices {
	laptop: (PathBuf, KeptDrafts),
	desktop: (PathBuf, KeptDrafts),
	rng: TestRng,
	personal: SpaceId,
	keys: SpaceKeys,
	signing: SigningKey,
	of: DraftsOf,
}

impl Devices {
	fn new(name: &str) -> Self {
		let mut rng = TestRng::new(name);
		let device = |which: &str| {
			let named = format!("drafts-{name}-{which}");
			let root = nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), &named);
			let kept = KeptDrafts::open(&root, &TestRng::new("drafts key").key()).expect("opens");
			(root, kept)
		};
		let signing = SigningKey::generate(&mut rng);
		Self {
			laptop: device("laptop"),
			desktop: device("desktop"),
			personal: SpaceId::random(&mut rng),
			keys: SpaceKeys::new(0, Key::generate(&mut rng)),
			of: DraftsOf {
				space: SpaceId::random(&mut rng),
				replica: signing.id(),
			},
			signing,
			rng,
		}
	}

	/// A draft of the laptop's that holds `bytes`, with its part.
	fn draft(&mut self, number: u64, bytes: &[u8]) -> (Draft, NewPart) {
		let content = (bytes, bytes.len() as u64);
		let (sealed, key, part) = (self.laptop.1).seal(content, &mut self.rng).expect("seals");
		let draft = Draft {
			number,
			at: number,
			folder: EntityId::random(&mut self.rng),
			path: format!("{number}.txt"),
			entity: None,
			executable: false,
			content: DraftContent::File {
				content: sealed.content,
				length: sealed.len,
				part: DraftPart {
					sealed: sealed.sealed,
					size: part.size,
					key,
				},
			},
			from: Vec::new(),
		};
		(draft, part)
	}

	fn record(&mut self, issued: u64, drafts: &[Draft]) -> DraftsRecord {
		let personal = (self.personal, &self.keys);
		DraftsRecord::issue(
			personal,
			&self.signing,
			self.of,
			(issued, drafts),
			&mut self.rng,
		)
	}

	/// Sends the desktop a record, and the parts that it lacks then; returns how many came.
	fn send(&mut self, record: &DraftsRecord) -> usize {
		assert!(self.desktop.1.keep(record, Vec::new()).expect("keeps"));
		self.send_parts()
	}

	/// Sends the parts that the desktop lacks, and returns how many.
	fn send_parts(&mut self) -> usize {
		let lacking = self.desktop.1.lacking().expect("reads");
		for sealed in &lacking {
			let (size, mut bytes) = (self.laptop.1.open_part(sealed))
				.expect("opens")
				.expect("held");
			assert!((self.desktop.1.receive(sealed, size, &mut bytes)).expect("receives"));
		}
		lacking.len()
	}
}

fn content_of(kept: &KeptDrafts, draft: &Draft) -> Option<Vec<u8>> {
	let DraftContent::File { content, part, .. } = &draft.content else {
		return None;
	};
	let (_, bytes) = kept.open_part(&part.sealed).expect("opens")?;
	let mut read = Vec::new();
	(BlobReader::new(&part.key, *content, bytes).expect("reads"))
		.read_to_end(&mut read)
		.expect("reads back");
	Some(read)
}

fn files_in(root: &std::path::Path) -> usize {
	fs::read_dir(root.join("drafts")).map_or(0, Iterator::count)
}

#[test]
fn a_newer_record_replaces_one_and_brings_only_what_changed() {
	let mut devices = Devices::new("replaced");
	let mut film = vec![0; 3 << 20];
	devices.rng.fill_bytes(&mut film);
	let (plan, plan_part) = devices.draft(1, b"call the printer");
	let (large, large_part) = devices.draft(2, &film);
	let first = devices.record(10, &[plan.clone(), large.clone()]);
	assert!((devices.laptop.1.keep(&first, vec![plan_part, large_part])).expect("keeps"));
	assert_eq!(devices.send(&first), 2);
	let desktop = &devices.desktop.1;
	assert_eq!(
		content_of(desktop, &plan).expect("held"),
		b"call the printer"
	);
	assert_eq!(content_of(desktop, &large).expect("held"), film);
	assert_eq!(files_in(&devices.desktop.0), 1);

	let (edited, edited_part) = devices.draft(3, b"call the printer on Monday");
	let second = devices.record(11, &[edited.clone(), large.clone()]);
	assert!((devices.laptop.1.keep(&second, vec![edited_part])).expect("keeps"));
	assert_eq!(content_of(&devices.laptop.1, &plan), None);
	assert_eq!(devices.send(&second), 1);
	let desktop = &devices.desktop.1;
	assert_eq!(content_of(desktop, &plan), None);
	assert_eq!(content_of(desktop, &large).expect("held"), film);
	// The one before does not come back, and the same one is no news.
	assert!(!(devices.desktop.1.keep(&first, Vec::new())).expect("reads"));
	assert!(!(devices.desktop.1.keep(&second, Vec::new())).expect("reads"));
	let kept = devices.desktop.1.records().expect("reads");
	assert_eq!(kept.len(), 1);
	assert_eq!((kept[0].of, kept[0].issued), (devices.of, 11));
	assert_eq!(kept[0].author, devices.signing.id());
	let encoded = devices.desktop.1.record(&kept[0].id).expect("reads");
	assert_eq!(encoded.expect("kept"), second.to_bytes());

	// A part that the disk damaged goes, and comes again.
	assert_eq!(devices.desktop.1.check().expect("reads"), (2, 0));
	let of_disk = (fs::read_dir(devices.desktop.0.join("drafts")).expect("lists"))
		.next()
		.expect("a file")
		.expect("lists")
		.path();
	let mut bytes = fs::read(&of_disk).expect("reads");
	bytes[2_000_000] ^= 1;
	fs::write(&of_disk, bytes).expect("damages");
	assert_eq!(devices.desktop.1.check().expect("reads"), (2, 1));
	assert_eq!(files_in(&devices.desktop.0), 0);
	assert_eq!(content_of(&devices.desktop.1, &large), None);
	assert_eq!(devices.send_parts(), 1);
	assert_eq!(content_of(&devices.desktop.1, &large).expect("held"), film);
	assert_eq!(devices.desktop.1.check().expect("reads"), (2, 0));

	// With all of it committed, nothing stays but the word of it.
	let empty = devices.record(12, &[]);
	assert_eq!(devices.send(&empty), 0);
	assert_eq!(devices.desktop.1.parts_held().expect("reads"), 0);
	assert_eq!(files_in(&devices.desktop.0), 0);
}

#[test]
fn only_a_part_that_a_record_names_is_taken_and_only_whole() {
	let mut devices = Devices::new("parts");
	let (draft, part) = devices.draft(1, &vec![7; 100_000]);
	let sealed = part.sealed;
	let record = devices.record(10, std::slice::from_ref(&draft));
	assert!((devices.laptop.1.keep(&record, vec![part])).expect("keeps"));
	let mut bytes = Vec::new();
	let (size, mut held) = (devices.laptop.1.open_part(&sealed))
		.expect("opens")
		.expect("held");
	held.read_to_end(&mut bytes).expect("reads");

	let desktop = &mut devices.desktop.1;
	assert!(!(desktop.receive(&sealed, size, &mut bytes.as_slice())).expect("refuses"));
	assert!(desktop.keep(&record, Vec::new()).expect("keeps"));
	assert!(desktop.lacks(&sealed, size).expect("reads"));
	let mut changed = bytes.clone();
	changed[50] ^= 1;
	assert!(!(desktop.receive(&sealed, size, &mut changed.as_slice())).expect("refuses"));
	assert!(!(desktop.receive(&sealed, size, &mut &bytes[..90])).expect("refuses"));
	assert!(!(desktop.receive(&sealed, size - 1, &mut bytes.as_slice())).expect("refuses"));
	assert!((desktop.receive(&sealed, size, &mut bytes.as_slice())).expect("takes"));
	assert!(desktop.holds(&sealed).expect("reads"));
	assert!(!(desktop.receive(&sealed, size, &mut bytes.as_slice())).expect("has it"));
}

#[test]
fn a_file_that_the_saves_hold_is_shared_and_outlives_them() {
	let mut devices = Devices::new("shared");
	let mut film = vec![0; 2 << 20];
	devices.rng.fill_bytes(&mut film);
	let key = Key::generate(&mut devices.rng);
	let mut sealed = Vec::new();
	let blocks = nibkeep_crypto::BlobBlocks::Contents;
	let blob = nibkeep_crypto::seal_compressed_blob(
		&key,
		blocks,
		film.as_slice(),
		&mut sealed,
		&mut devices.rng,
	)
	.expect("seals");
	let theirs = devices.laptop.0.join("a file of the saves");
	fs::write(&theirs, &sealed).expect("writes");
	let part = devices.laptop.1.share(theirs.clone()).expect("reads");
	assert_eq!((part.sealed, part.size), (blob.sealed, sealed.len() as u64));
	let (mut draft, _) = devices.draft(1, b"");
	draft.content = DraftContent::File {
		content: blob.content,
		length: blob.len,
		part: DraftPart {
			sealed: part.sealed,
			size: part.size,
			key,
		},
	};
	let record = devices.record(10, std::slice::from_ref(&draft));
	assert!((devices.laptop.1.keep(&record, vec![part])).expect("keeps"));
	fs::remove_file(&theirs).expect("the saves let go of it");
	assert_eq!(content_of(&devices.laptop.1, &draft).expect("held"), film);
}

#[test]
fn a_space_that_is_dropped_takes_its_records_along() {
	let mut devices = Devices::new("dropped");
	let (draft, part) = devices.draft(1, b"a plan");
	let record = devices.record(10, &[draft]);
	assert!((devices.laptop.1.keep(&record, vec![part])).expect("keeps"));
	let one = (EntityId::random(&mut devices.rng), Hash::of(b"a version"));
	let known = std::iter::once((one, true)).collect();
	let (space, kept) = (devices.of.space, &mut devices.laptop.1);
	assert_eq!(kept.looked(space).expect("reads"), None);
	kept.note_known(space, (3, &known)).expect("notes");
	assert_eq!(kept.known(space).expect("reads"), known);
	assert_eq!(kept.looked(space).expect("reads"), Some(3));

	kept.forget_space(SpaceId::random(&mut devices.rng))
		.expect("another");
	assert_eq!(kept.records().expect("reads").len(), 1);
	kept.forget_space(space).expect("forgets");
	assert_eq!(kept.records().expect("reads"), []);
	assert_eq!(kept.parts_held().expect("reads"), 0);
	assert!(kept.known(space).expect("reads").is_empty());
}
