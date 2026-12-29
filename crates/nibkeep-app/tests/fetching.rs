//! Fetching a file that other devices hold, as it opens: from a device that serves, and
//! what the person is told where none gives it.

use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use getrandom::SysRng;
use getrandom::rand_core::UnwrapErr;
use nibkeep_app::{held, setup, wall_millis};
use nibkeep_node::{
	Closed, DeviceRole, Drive, Holding, Joining, Library, NetworkOptions, NewDevice, NewLibrary,
	NewProtection, Pace, PairingCode, Role, Showing,
};
use serde_json::{Value as Json, json};

use crate::{ask, folder, made, turn};

/// How long a test waits for what the devices do.
const PATIENCE: Duration = Duration::from_mins(1);

/// Waits until `done` says so, or fails after [`PATIENCE`].
fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
	let started = Instant::now();
	while !done() {
		assert!(started.elapsed() < PATIENCE, "{what}: not in time");
		std::thread::sleep(Duration::from_millis(100));
	}
}

/// Adds the file `name` of `files` to the personal space of the library held: its ID.
pub(crate) fn add(files: &Path, name: &str) -> String {
	held::with_open(|library| {
		let personal = library.personal_space();
		let added = library.add_file(
			personal,
			&files.join(name),
			wall_millis(),
			&mut UnwrapErr(SysRng),
		)?;
		Ok(added.file.to_string())
	})
	.expect("adds")
}

/// The blobs that a replica keeps, of a library in `directory`: the files in its store.
fn blobs(directory: &Path) -> Vec<PathBuf> {
	fn walk(folder: &Path, found: &mut Vec<PathBuf>) {
		for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
			let path = entry.path();
			if path.is_dir() {
				walk(&path, found);
			} else {
				found.push(path);
			}
		}
	}
	let replica = Library::replica_folder(directory).expect("a replica");
	let mut found = Vec::new();
	walk(&nibkeep_store::blob_directory(&replica), &mut found);
	found
}

#[test]
fn fetching_a_file_that_is_here_writes_it_and_one_that_no_device_holds_is_not_here() {
	let _turn = turn();
	let library = made("fetches alone");
	let files = folder("fetches alone, its files");
	std::fs::write(files.join("notes.txt"), "Plant the tulips.").expect("writes");
	// Large enough for a file of its own in the store.
	let long = nibkeep_testkit::noise("draft", 80_000);
	std::fs::write(files.join("draft.txt"), long).expect("writes");
	let notes = add(&files, "notes.txt");
	let draft = add(&files, "draft.txt");
	let views = folder("fetches alone, opened");
	// Here, it is written at once, in the space named, or the personal one.
	let personal =
		held::with_open(|library| Ok(library.personal_space().to_string())).expect("reads");
	for space in [Json::Null, json!(""), json!(personal)] {
		let fetched = ask(&json!({
			"op": "fetch_file", "space": space, "id": notes, "views": views,
		}));
		let path = fetched["path"].as_str().expect("a path");
		assert_eq!(
			std::fs::read_to_string(path).expect("reads"),
			"Plant the tulips."
		);
	}
	// A request that names no folder, or a space that is not here, is refused.
	let nowhere = ask(&json!({"op": "fetch_file", "id": notes}));
	assert_eq!(nowhere["kind"], "request", "{nowhere}");
	let elsewhere = ask(&json!({
		"op": "fetch_file", "space": "Family", "id": notes, "views": views,
	}));
	assert_eq!(
		elsewhere,
		json!({"error": "no space Family", "kind": "request"})
	);
	// Its copies gone, and kept on no other device, it is nowhere.
	assert!(!blobs(&setup::data(&library)).is_empty(), "blobs found");
	for blob in blobs(&setup::data(&library)) {
		std::fs::remove_file(blob).expect("removes");
	}
	std::fs::remove_dir_all(&files).expect("removes the originals");
	let lost = ask(&json!({"op": "fetch_file", "id": draft, "views": views}));
	assert_eq!(
		lost,
		json!({
			"error": "No device that this device knows of holds the file.",
			"kind": "not_here",
		})
	);
	// The copies opened go as the app starts again.
	assert_eq!(
		ask(&json!({"op": "clear_opened", "views": views})),
		json!({"removed": 1})
	);
	assert_eq!(ask(&json!({"op": "clear_opened"}))["kind"], "request");
	assert_eq!(ask(&json!({"op": "lock"})), json!({}));
}

/// A UDP port that is free now, on this computer.
fn free_port() -> u16 {
	UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
		.and_then(|socket| socket.local_addr())
		.expect("binds")
		.port()
}

/// Holds the sync role of a replica until `stop` is set, as `nib sync --serve` does on its
/// device: on `port`, and with the other replica at `other`, if it says where, which it
/// connects to at once, as it would to a device that it found on the network.
fn hold(closed: &Closed, port: u16, other: Option<([u8; 32], u16)>, stop: &AtomicBool) {
	let role = Role::take(closed).expect("takes").expect("free");
	let holding = Holding {
		program: "nib sync --serve",
		network: NetworkOptions {
			discovery: false,
			port: Some(port),
			accept: true,
			direct: true,
		},
		known: other
			.into_iter()
			.map(|(endpoint, port)| {
				(
					endpoint,
					vec![SocketAddr::from((Ipv4Addr::LOCALHOST, port))],
				)
			})
			.collect(),
		quiet: Duration::from_millis(200),
		appear_wait: Duration::from_millis(200),
		check: Pace::DEFAULT,
		git: None,
		thumbnailer: None,
		stop,
		now: &wall_millis,
	};
	nibkeep_node::hold(closed, role, &holding, &|| UnwrapErr(SysRng), &mut |_| {}).expect("holds");
}

/// Stops a device's holding as a test ends, also when it fails.
struct Stop<'a>(&'a AtomicBool);

impl Drop for Stop<'_> {
	fn drop(&mut self) {
		self.0.store(true, Ordering::SeqCst);
	}
}

/// A NAS, an archive node on a drive of its own, and a laptop in `laptop`'s `.nib` that
/// joined it over connections on this computer, which keeps no file but those opened: both
/// closed.
pub(crate) fn nas_and_laptop(root: &Path, laptop: &str) -> (Closed, Closed) {
	let mut rng = UnwrapErr(SysRng);
	// On a drive of its own: two folders of this computer are otherwise on one disk, and the
	// NAS's copies would count as the laptop's.
	let drive = root.join("nas");
	std::fs::create_dir_all(&drive).expect("makes");
	nibkeep_node::declare_drive(
		&drive,
		Drive {
			serial: Some(b"the NAS's drive".to_vec()),
			folder_ids: true,
			..Drive::default()
		},
		None,
	);
	let mut nas = Library::create(
		&drive.join(".nib"),
		&NewLibrary::new("Ada", "nas", "nib"),
		&NewProtection::Passphrase("nas", setup::params()),
		wall_millis(),
		&mut rng,
	)
	.expect("makes");
	let device = nas.replicas().expect("reads")[0].device.expect("a device");
	let mut marks = nas.device_marks(device).expect("reads");
	marks.role = DeviceRole::Archive;
	nas.set_device_marks(device, marks, wall_millis(), &mut rng)
		.expect("marks");
	let code = PairingCode::generate(&mut rng);
	let showing = nas.network(NetworkOptions::LOCAL).expect("starts");
	let joining = Joining::new("laptop", "Example", &mut rng).expect("names");
	let typing = joining.network(NetworkOptions::LOCAL).expect("starts");
	typing.remember(
		showing.endpoint(),
		&showing.local_addresses(),
		Some(&code.announcement()),
	);
	let joined = std::thread::scope(|scope| {
		let paired = scope.spawn(|| {
			nibkeep_node::pair_device(
				&mut nas,
				&showing,
				&code,
				(&NewDevice::computer(), false),
				Showing::new(PATIENCE),
				&wall_millis,
				&mut UnwrapErr(SysRng),
			)
		});
		let joined = nibkeep_node::join(
			&setup::data(laptop),
			joining,
			&typing,
			&code,
			&NewProtection::Passphrase("correct horse", setup::params()),
			PATIENCE,
			&wall_millis,
			&mut UnwrapErr(SysRng),
		);
		paired.join().expect("the NAS ran").expect("paired");
		joined.expect("joined")
	});
	let mut laptop = joined.library;
	let this = laptop
		.replicas()
		.expect("reads")
		.into_iter()
		.find(|replica| replica.this)
		.and_then(|replica| replica.device)
		.expect("this device");
	let mut marks = laptop.device_marks(this).expect("reads");
	marks.keeps = Some(0);
	laptop
		.set_device_marks(this, marks, wall_millis(), &mut rng)
		.expect("marks");
	(nas.close(), laptop.close())
}

/// Adds files to the personal space of a closed library: their IDs, by name.
fn add_to(closed: &Closed, files: &Path, names: &[(&str, &[u8])]) -> Vec<String> {
	let mut library = closed.open().expect("opens");
	let personal = library.personal_space();
	names
		.iter()
		.map(|(name, content)| {
			std::fs::write(files.join(name), content).expect("writes");
			let added = library
				.add_file(
					personal,
					&files.join(name),
					wall_millis(),
					&mut UnwrapErr(SysRng),
				)
				.expect("adds");
			added.file.to_string()
		})
		.collect()
}

/// Fetches a file of the personal space: the answer.
fn fetch(id: &str, views: &Path) -> Json {
	ask(&json!({"op": "fetch_file", "id": id, "views": views}))
}

#[test]
fn fetching_a_file_that_is_not_here_brings_it_from_the_device_that_holds_it() {
	let _turn = turn();
	let root = folder("fetches");
	let laptop = root.join("laptop").to_str().expect("UTF-8").to_owned();
	let (nas, laptop_closed) = nas_and_laptop(&root, &laptop);
	// The NAS adds files after the laptop joined, which the laptop then keeps none of.
	let files = root.join("to add");
	std::fs::create_dir_all(&files).expect("makes");
	let will = nibkeep_testkit::noise("will", 200_000);
	let ids = add_to(
		&nas,
		&files,
		&[
			("contract.txt", b"Signed in Lisbon."),
			("lease.txt", b"Ten years."),
			("will.txt", &will),
		],
	);
	let [contract, lease, will] = &ids[..] else {
		unreachable!("three files")
	};
	let nas_port = free_port();
	let nas_endpoint = nas.open().expect("opens").endpoint();
	let views = root.join("opened");
	let nas_stops = AtomicBool::new(false);
	let laptop_stops = AtomicBool::new(false);
	std::thread::scope(|scope| {
		let nas_holds = scope.spawn(|| hold(&nas, nas_port, None, &nas_stops));
		let _nas_stops = Stop(&nas_stops);
		// The laptop's other programs sync it: the app asks them.
		scope.spawn(|| {
			hold(
				&laptop_closed,
				free_port(),
				Some((nas_endpoint, nas_port)),
				&laptop_stops,
			);
		});
		let _laptop_stops = Stop(&laptop_stops);
		let unlocked = ask(&json!({
			"op": "unlock", "folder": laptop, "passphrase": "correct horse",
		}));
		assert!(unlocked["seconds"].is_number(), "{unlocked}");
		wait_until("the laptop learns who holds the files", || {
			held::with_open(|library| {
				let personal = library.personal_space();
				let will = library.find_entity(personal, will)?;
				Ok(!library.holders_of(personal, will)?.is_empty())
			})
			.unwrap_or(false)
		});
		// Fetched from the NAS, which serves.
		let fetched = fetch(contract, &views);
		let path = fetched["path"]
			.as_str()
			.unwrap_or_else(|| panic!("no path: {fetched}"));
		assert_eq!(
			std::fs::read_to_string(path).expect("reads"),
			"Signed in Lisbon."
		);
		// The NAS lost its copy of the will, which it says it holds.
		let nas_data = root.join("nas").join(".nib");
		let largest = blobs(&nas_data)
			.into_iter()
			.max_by_key(|blob| std::fs::metadata(blob).map_or(0, |found| found.len()))
			.expect("blobs");
		std::fs::remove_file(largest).expect("removes");
		assert_eq!(
			fetch(will, &views),
			json!({
				"error": "nas did not give will.txt; it may hold it no longer.",
				"kind": "not_here",
			})
		);
		// The NAS stopped, it is not found.
		nas_stops.store(true, Ordering::SeqCst);
		nas_holds.join().expect("the NAS ran");
		assert_eq!(
			fetch(lease, &views),
			json!({
				"error": "lease.txt is on nas, which this device did not find on the network.",
				"kind": "not_here",
			})
		);
		assert_eq!(ask(&json!({"op": "lock"})), json!({}));
	});
}
