//! Files move apart from a sync, through `nibkeep/blob/1`, between two libraries on this
//! computer over connections on localhost: a replica that answers one sync answers the
//! exchange that follows it; a transfer goes on from the part that one before left, and a
//! part that turns out wrong goes, and the file comes again; parts of no more use go; and a
//! replica that refuses the protocol, as one of an older version does, gets the files in a
//! sync again.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::common::{TIMEOUT, library, now, pair_with};
use nibkeep_node::{Answered, Library, NetworkOptions, PairingCode, SyncedWith, answer};
use nibkeep_testkit::TestRng;

/// A laptop's library, and a desk paired with it, which holds all it holds.
fn paired(name: &str, rng: &mut TestRng) -> (Library, Library) {
	let (_, mut laptop) = library(&format!("{name} laptop"), rng);
	let desk_directory =
		nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), &format!("{name} desk"));
	fs::remove_dir(&desk_directory).expect("removes");
	let code = PairingCode::generate(rng);
	let (paired, joined) = pair_with(&mut laptop, &desk_directory, &code, &code, rng);
	paired.expect("the laptop paired");
	(laptop, joined.expect("the desk joined").library)
}

/// Has `desk` sync with `laptop`, which answers that one sync and what follows it, at
/// `at`; `old`, with a laptop that speaks no `nibkeep/blob/1`. Returns how the desk synced,
/// how the laptop answered, and the laptop's library, open again.
fn sync(
	desk: &mut Library,
	laptop: Library,
	(at, old): (u64, bool),
	rng: &mut TestRng,
) -> (SyncedWith, Answered, Library) {
	let laptop_network = laptop.network(NetworkOptions::LOCAL).expect("starts");
	if old {
		laptop_network.speak_no_blobs();
	}
	let desk_network = desk.network(NetworkOptions::LOCAL).expect("starts");
	desk_network.remember(
		laptop_network.endpoint(),
		&laptop_network.local_addresses(),
		None,
	);
	let closed = laptop.close();
	let mut answering = TestRng::new("answering");
	let (mut synced, answered) = std::thread::scope(|scope| {
		let answered = scope.spawn(|| {
			answer(
				&closed,
				&laptop_network,
				Some(TIMEOUT),
				&|| at,
				&mut answering,
			)
		});
		let synced = nibkeep_node::sync_with_others(desk, &desk_network, TIMEOUT, &|| at, rng)
			.expect("syncs");
		let answered = answered
			.join()
			.expect("the laptop ran")
			.expect("answers")
			.expect("a sync came");
		(synced, answered)
	});
	assert_eq!(synced.len(), 1, "{synced:?}");
	(
		synced.remove(0),
		answered,
		closed.open().expect("opens again"),
	)
}

/// What a sync did in the personal space, the only one: sent and received.
fn counts(synced: &nibkeep_sync::Synced) -> (nibkeep_sync::Counts, nibkeep_sync::Counts) {
	assert_eq!(synced.spaces.len(), 1, "{synced:?}");
	(synced.spaces[0].sent, synced.spaces[0].received)
}

/// How many sealed blobs a library holds, intact.
fn files(library: &mut Library, at: u64) -> usize {
	let report = library.verify(at).expect("verifies");
	assert!(report.spaces[0].problems.is_empty(), "{report:?}");
	report.spaces[0].blobs
}

/// The one sealed blob that the replica in `replica` holds, in
/// `blobs/<algorithm>/<first two digits>/<digest>`: the name of its part,
/// `<algorithm>-<digest>`, and its bytes.
fn sealed_file(replica: &Path) -> (String, Vec<u8>) {
	let mut found = Vec::new();
	for algorithm in fs::read_dir(replica.join("blobs")).expect("lists") {
		let algorithm = algorithm.expect("lists");
		let name = algorithm.file_name().to_string_lossy().into_owned();
		if ["tmp", "kept", "damaged"].contains(&name.as_str()) || !algorithm.path().is_dir() {
			continue;
		}
		for prefix in fs::read_dir(algorithm.path()).expect("lists") {
			for file in fs::read_dir(prefix.expect("lists").path()).expect("lists") {
				let file = file.expect("lists");
				let digest = file.file_name().to_string_lossy().into_owned();
				found.push((
					format!("{name}-{digest}"),
					fs::read(file.path()).expect("reads"),
				));
			}
		}
	}
	assert_eq!(
		found.len(),
		1,
		"{:?}",
		found.iter().map(|(name, _)| name).collect::<Vec<_>>()
	);
	found.remove(0)
}

/// Where a replica keeps the part of a sealed blob named `name`.
fn part(replica: &Path, name: &str) -> PathBuf {
	replica.join("partial").join(name)
}

/// Writes a part of `bytes`, as a transfer that stopped leaves it.
fn leave_part(replica: &Path, name: &str, bytes: &[u8]) {
	fs::create_dir_all(replica.join("partial")).expect("makes the folder");
	fs::write(part(replica, name), bytes).expect("writes");
}

/// A paired laptop and desk, and a file of 3 MiB that the laptop added after, which the desk
/// lacks: its sealed blob's name and bytes.
fn with_a_file(name: &str, rng: &mut TestRng) -> (Library, Library, String, Vec<u8>) {
	let (mut laptop, desk) = paired(name, rng);
	let personal = laptop.personal_space();
	// Bytes that no compression shrinks.
	let content: Vec<u8> = (0..3 * 1024 * 1024 / 32)
		.flat_map(|_| rng.bytes::<32>())
		.collect();
	laptop
		.import_blob(personal, &content[..], now() + 10_000, rng)
		.expect("imports a blob");
	let (sealed, bytes) = sealed_file(laptop.directory());
	(laptop, desk, sealed, bytes)
}

#[test]
fn files_move_both_ways_apart_from_a_sync() {
	let mut rng = TestRng::new("apart both ways");
	let (mut laptop, mut desk) = paired("apart both ways", &mut rng);
	let personal = laptop.personal_space();
	laptop
		.import_blob(personal, &vec![1_u8; 300_000][..], now() + 10_000, &mut rng)
		.expect("imports a blob");
	desk.import_blob(personal, &vec![2_u8; 200_000][..], now() + 11_000, &mut rng)
		.expect("imports a blob");
	let (synced, answered, mut laptop) = sync(&mut desk, laptop, (now() + 20_000, false), &mut rng);
	let synced = synced.synced.expect("the desk synced");
	let answered = answered.synced.expect("the laptop answered");
	// One file each way, counted on both sides, as one sync with what followed it.
	let (sent, received) = counts(&synced);
	assert_eq!((sent.blobs, received.blobs), (1, 1), "{synced:?}");
	let (sent, received) = counts(&answered);
	assert_eq!((sent.blobs, received.blobs), (1, 1), "{answered:?}");
	assert!(synced.left.is_empty() && !synced.blobs_follow);
	assert_eq!(files(&mut desk, now() + 30_000), 2);
	assert_eq!(files(&mut laptop, now() + 30_000), 2);
	// Nothing more to move: the next sync moves no file, and connects for none.
	let (synced, answered, _) = sync(&mut desk, laptop, (now() + 40_000, false), &mut rng);
	let synced = synced.synced.expect("the desk synced");
	assert!(!synced.blobs_follow);
	let (sent, received) = counts(&synced);
	assert_eq!((sent.blobs, received.blobs), (0, 0), "{synced:?}");
	assert!(answered.synced.is_ok_and(|answered| !answered.blobs_follow));
}

#[test]
fn a_file_comes_on_from_the_part_that_a_transfer_left_and_a_wrong_part_goes() {
	let mut rng = TestRng::new("apart parts");
	let (laptop, mut desk, sealed, bytes) = with_a_file("apart parts", &mut rng);
	let replica = desk.directory().to_owned();
	// A part of wrong bytes, as a disk that damaged it leaves, is taken for what it is,
	// found wrong once the rest came, and dropped; the file is not there yet.
	leave_part(&replica, &sealed, &vec![0xee; 1024 * 1024]);
	let (synced, _, laptop) = sync(&mut desk, laptop, (now() + 20_000, false), &mut rng);
	let (_, received) = counts(&synced.synced.expect("the desk synced"));
	assert_eq!(received.blobs, 0);
	assert!(!part(&replica, &sealed).exists(), "the wrong part goes");
	assert_eq!(files(&mut desk, now() + 30_000), 0);
	// A part of the right bytes, as a transfer cut short leaves it: the rest comes, and
	// only the rest.
	let kept = 1024 * 1024 + 5;
	leave_part(&replica, &sealed, &bytes[..kept]);
	let (synced, answered, mut laptop) = sync(&mut desk, laptop, (now() + 40_000, false), &mut rng);
	let (_, received) = counts(&synced.synced.expect("the desk synced"));
	assert_eq!(received.blobs, 1);
	assert_eq!(received.blob_bytes, (bytes.len() - kept) as u64);
	let (sent, _) = counts(&answered.synced.expect("the laptop answered"));
	assert_eq!(sent.blob_bytes, (bytes.len() - kept) as u64);
	assert!(
		!part(&replica, &sealed).exists(),
		"the part became the file"
	);
	assert_eq!(files(&mut desk, now() + 50_000), 1);
	assert_eq!(sealed_file(&replica).1, bytes);
	assert_eq!(files(&mut laptop, now() + 50_000), 1);
}

#[test]
fn parts_go_once_of_no_more_use() {
	let mut rng = TestRng::new("stale parts");
	let (laptop, mut desk, sealed, bytes) = with_a_file("stale parts", &mut rng);
	let replica = desk.directory().to_owned();
	// Until the desk syncs, it holds no key for the laptop's file: a part of it is of no use.
	leave_part(&replica, &sealed, &bytes[..1_000]);
	assert_eq!(desk.drop_stale_parts(now()).expect("drops"), 1);
	assert!(!part(&replica, &sealed).exists());
	// A sync that leaves the file behind, as one whose part turned out wrong does, leaves the
	// desk its key: a part of it stays, until nothing wrote to it for 7 days.
	leave_part(&replica, &sealed, &vec![0xee; 1_000]);
	let (_, _, laptop) = sync(&mut desk, laptop, (now() + 20_000, false), &mut rng);
	assert_eq!(files(&mut desk, now() + 30_000), 0);
	leave_part(&replica, &sealed, &bytes[..1_000]);
	assert_eq!(desk.drop_stale_parts(now()).expect("drops"), 0);
	assert!(part(&replica, &sealed).exists());
	let wall = SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.expect("after 1970");
	let in_a_week = wall + Duration::from_hours(7 * 24 + 1);
	let in_a_week = u64::try_from(in_a_week.as_millis()).expect("fits");
	assert_eq!(desk.drop_stale_parts(in_a_week).expect("drops"), 1);
	assert!(!part(&replica, &sealed).exists());
	// Once the file is here, a part of it is of no use either.
	let _ = sync(&mut desk, laptop, (now() + 40_000, false), &mut rng);
	assert_eq!(files(&mut desk, now() + 50_000), 1);
	leave_part(&replica, &sealed, &bytes[..1_000]);
	assert_eq!(desk.drop_stale_parts(now()).expect("drops"), 1);
	assert!(!part(&replica, &sealed).exists());
}

#[test]
fn a_replica_that_refuses_the_protocol_gets_the_files_in_a_sync() {
	let mut rng = TestRng::new("apart refused");
	let (mut laptop, mut desk) = paired("apart refused", &mut rng);
	let personal = laptop.personal_space();
	laptop
		.import_blob(personal, &vec![3_u8; 300_000][..], now() + 10_000, &mut rng)
		.expect("imports a blob");
	desk.import_blob(personal, &vec![4_u8; 200_000][..], now() + 11_000, &mut rng)
		.expect("imports a blob");
	// The laptop answers as one of an older version: it refuses nibkeep/blob/1, so the desk
	// syncs with it again at once, with the files in the sync.
	let (synced, answered, mut laptop) = sync(&mut desk, laptop, (now() + 20_000, true), &mut rng);
	let synced = synced.synced.expect("the desk synced");
	let (sent, received) = counts(&synced);
	assert_eq!((sent.blobs, received.blobs), (1, 1), "{synced:?}");
	let (sent, received) = counts(&answered.synced.expect("the laptop answered"));
	assert_eq!((sent.blobs, received.blobs), (1, 1));
	assert_eq!(files(&mut desk, now() + 30_000), 2);
	assert_eq!(files(&mut laptop, now() + 30_000), 2);
	// For an hour, it no longer tries: the next sync carries the files at once, so the laptop
	// answers one connection alone.
	laptop
		.import_blob(personal, &vec![5_u8; 100_000][..], now() + 40_000, &mut rng)
		.expect("imports a blob");
	let (synced, answered, _) = sync(&mut desk, laptop, (now() + 50_000, true), &mut rng);
	let (_, received) = counts(&synced.synced.expect("the desk synced"));
	assert_eq!(received.blobs, 1);
	assert!(answered.synced.is_ok_and(|answered| !answered.blobs_follow));
}
