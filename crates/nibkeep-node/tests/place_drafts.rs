//! What a person has not committed, on their other devices too: each device tells the others the
//! last save of each file, and what a broken one told comes back elsewhere ([technical design:
//! drafts on the person's other devices]).
//!
//! [technical design: drafts on the person's other devices]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#1511-drafts-on-the-persons-other-devices

use std::fs::File;
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use nibkeep_base::{Hash, SpaceId};
use nibkeep_crypto::VerifyingKey;
use nibkeep_log::drafts::{Draft, DraftContent, DraftsOf, DraftsRecord};
use nibkeep_model::Value;
use nibkeep_node::{
	Commit, KeyId, Library, MemberRole, NodeError, PairingCode, PlaceMode, Save, Syncing, Unlocker,
};
use nibkeep_std::CONTENT;
use nibkeep_sync::Holder;
use nibkeep_testkit::{TestRng, assert_empty};

use crate::common::copies::{DESK, Devices, LAPTOP, THIRD, new_folder, scratch, write_at};
use crate::common::place_turns::{DESK_PASSPHRASE, LAPTOP_PASSPHRASE};
use crate::common::{
	invite_member, library, now, pair_ai_agent_named, replica_keys, sync_in_memory, user_library,
};
use crate::purging_versions::{Comes, sync_two_apart};
use crate::role::{Stops, clock, endpoint, free_port, laptop_and_desk, run_holder, wait_until};

const FILES: &[(&str, &[u8])] = &[("a.md", b"a\n"), ("b.md", b"b\n")];

/// The saves of another device, by the path of each and what it holds, that a device knows of.
fn told_in(
	library: &Library,
	space: SpaceId,
	folder: nibkeep_base::EntityId,
) -> Vec<(String, String)> {
	let mut told: Vec<(String, String)> = (library
		.saves()
		.expect("the person's")
		.on_other_devices(space, folder))
	.expect("lists")
	.iter()
	.map(|save| {
		let mut text = String::new();
		(library
			.saves()
			.expect("the person's")
			.open(save)
			.expect("opens"))
		.read_to_string(&mut text)
		.expect("reads");
		(save.path.clone(), text)
	})
	.collect();
	told.sort();
	told
}

fn told(devices: &Devices, device: usize) -> Vec<(String, String)> {
	let library = &devices.libraries[device];
	told_in(library, library.personal_space(), devices.folder)
}

fn expected(drafts: &[(&str, &str)]) -> Vec<(String, String)> {
	(drafts.iter())
		.map(|&(path, text)| (path.to_owned(), text.to_owned()))
		.collect()
}

/// The saves that a device knows of another's, the newest first.
fn listed(devices: &Devices, device: usize) -> Vec<Save> {
	let library = &devices.libraries[device];
	(library
		.saves()
		.expect("the person's")
		.on_other_devices(library.personal_space(), devices.folder))
	.expect("lists")
}

/// Writes a file on a device, which keeps it as it looks at its place.
fn save(devices: &Devices, device: usize, path: &str, content: &str) {
	devices.write(device, path, content.as_bytes());
	assert_empty!(devices.status(device).not_kept);
}

/// The key of a library's own replica.
fn own_key(library: &Library) -> VerifyingKey {
	(library.replicas().expect("lists").into_iter())
		.find(|replica| replica.this)
		.and_then(|replica| replica.signing)
		.expect("has a key")
}

fn key_of(devices: &Devices, device: usize) -> KeyId {
	own_key(&devices.libraries[device]).id()
}

/// Revokes a device from another one.
fn revoke(devices: &mut Devices, on: usize, device: usize) {
	let key = key_of(devices, device);
	let replica = (devices.libraries[on].replicas().expect("lists"))
		.into_iter()
		.find(|replica| {
			replica
				.signing
				.as_ref()
				.is_some_and(|signing| signing.id() == key)
		})
		.expect("is listed");
	let at = devices.tick();
	devices.libraries[on]
		.revoke(&[replica.id], at, &mut devices.rng)
		.expect("revokes");
}

#[test]
fn the_other_devices_have_what_is_not_committed_until_it_is() {
	let mut devices = Devices::new("drafts told", 2, FILES);
	save(&devices, LAPTOP, "a.md", "a, edited\n");
	save(&devices, LAPTOP, "a.md", "a, edited twice\n");
	save(&devices, LAPTOP, "new.md", "new\n");
	assert_empty!(told(&devices, DESK));
	devices.sync(LAPTOP, DESK);
	let both = [("a.md", "a, edited twice\n"), ("new.md", "new\n")];
	assert_eq!(told(&devices, DESK), expected(&both));
	// The device itself has them as its own saves, and hears of none.
	assert_empty!(told(&devices, LAPTOP));
	let laptop = key_of(&devices, LAPTOP);
	let of = listed(&devices, DESK);
	assert!(of.iter().all(|save| save.device == Some(laptop)));
	assert_eq!(
		devices.libraries[DESK]
			.saves()
			.expect("the person's")
			.devices()
			.expect("reads"),
		[laptop].into()
	);

	// Only what is not committed stays, and a sync that finds nothing new sends nothing.
	save(&devices, LAPTOP, "b.md", "b, edited\n");
	devices.sync(DESK, LAPTOP);
	assert_eq!(told(&devices, DESK).len(), 3);
	let personal = devices.libraries[LAPTOP].personal_space();
	let at = devices.tick();
	let paths = vec!["a.md".to_owned(), "new.md".to_owned()];
	let commit = Commit::new(None).with_paths(paths);
	devices.libraries[LAPTOP]
		.commit_place(personal, devices.folder, &commit, at, &mut devices.rng)
		.expect("commits");
	devices.sync(LAPTOP, DESK);
	assert_eq!(told(&devices, DESK), expected(&[("b.md", "b, edited\n")]));
	let at = devices.tick();
	let (head, tail) = devices.libraries.split_at_mut(DESK);
	let (one, other) = sync_in_memory(&mut head[0], &mut tail[0], at, (1, 2));
	for synced in [one.expect("synced"), other.expect("synced")] {
		let idle = (synced.spaces.iter()).all(|space| space.sent.blobs + space.received.blobs == 0);
		assert!(idle, "{synced:?}");
	}
	devices.commit(LAPTOP);
	devices.sync(LAPTOP, DESK);
	assert_empty!(told(&devices, DESK));
}

/// Syncs two devices as over the network, where the first connects and files move over a
/// connection of their own. Returns whether files were to follow.
fn sync_apart(devices: &mut Devices, one: usize, other: usize, comes: Comes) -> bool {
	let at = devices.tick();
	let [a, b] = (devices.libraries.get_disjoint_mut([one, other])).expect("two devices");
	sync_two_apart((a, b), at, comes)
}

/// As over the network, where files move over a connection of their own.
#[test]
fn drafts_come_whole_where_files_move_apart() {
	let mut devices = Devices::new("drafts apart", 2, FILES);
	save(&devices, LAPTOP, "a.md", "a, edited\n");
	// The word of a save comes, and the connection that was to bring what it holds is lost.
	assert!(sync_apart(&mut devices, LAPTOP, DESK, Comes::Changes));
	let of = listed(&devices, DESK);
	assert_eq!(of.len(), 1);
	assert!(
		devices.libraries[DESK]
			.saves()
			.expect("the person's")
			.open(&of[0])
			.is_err()
	);
	// The next sync brings it, whoever connects.
	assert!(sync_apart(&mut devices, DESK, LAPTOP, Comes::Both));
	assert_eq!(told(&devices, DESK), expected(&[("a.md", "a, edited\n")]));
	save(&devices, LAPTOP, "b.md", "b, edited\n");
	assert!(sync_apart(&mut devices, LAPTOP, DESK, Comes::Both));
	let both = [("a.md", "a, edited\n"), ("b.md", "b, edited\n")];
	assert_eq!(told(&devices, DESK), expected(&both));
	assert!(!sync_apart(&mut devices, LAPTOP, DESK, Comes::Both));
}

/// As while the holder of the sync role looks at the places, which it does as it begins.
#[test]
fn a_sync_waits_a_moment_for_the_program_that_works_in_the_places() {
	let mut devices = Devices::new("drafts while a pass runs", 2, FILES);
	save(&devices, LAPTOP, "a.md", "a, edited\n");
	let lock = devices.libraries[LAPTOP].directory().join("places.lock");
	let lock = File::open(lock).expect("opens");
	lock.lock().expect("locks");
	let pass = thread::spawn(move || {
		thread::sleep(Duration::from_millis(400));
		lock.unlock().expect("unlocks");
	});
	devices.sync(LAPTOP, DESK);
	pass.join().expect("ends");
	assert_eq!(told(&devices, DESK), expected(&[("a.md", "a, edited\n")]));
}

#[test]
fn what_a_broken_device_told_comes_back_on_another() {
	let mut devices = Devices::new("drafts of a broken device", 3, FILES);
	save(&devices, LAPTOP, "a.md", "a, edited\n");
	save(&devices, LAPTOP, "new.md", "new\n");
	save(&devices, LAPTOP, "notes/later.md", "later\n");
	devices.sync(LAPTOP, DESK);
	// The laptop is no more: the desk revokes it, and the third hears of its drafts from the
	// desk alone.
	revoke(&mut devices, DESK, LAPTOP);
	devices.sync(DESK, THIRD);
	devices.sync(DESK, THIRD);
	let all = [
		("a.md", "a, edited\n"),
		("new.md", "new\n"),
		("notes/later.md", "later\n"),
	];
	for device in [DESK, THIRD] {
		assert_eq!(told(&devices, device), expected(&all), "{device}");
	}

	save(&devices, THIRD, "a.md", "a, by the third\n");
	for save in listed(&devices, THIRD) {
		let change = (devices.libraries[THIRD])
			.saves()
			.expect("the person's")
			.change(&save, (false, 3))
			.expect("compares");
		let patch = change[0].patch.as_deref().expect("a patch");
		let shown = if save.path == "a.md" {
			"-a\n+a, edited\n"
		} else {
			"+"
		};
		assert!(patch.contains(shown), "{patch}");
		if save.path != "notes/later.md" {
			let written = (devices.libraries[THIRD])
				.saves()
				.expect("the person's")
				.restore(&save)
				.expect("restores");
			assert_eq!(written.written, [save.path.as_str()]);
			assert_eq!(written.kept.len(), usize::from(save.path == "a.md"));
		}
	}
	assert_eq!(devices.read(THIRD, "a.md"), "a, edited\n");
	assert_eq!(devices.read(THIRD, "new.md"), "new\n");
	// Once it is committed, the space has it, and only the rest is told of.
	devices.commit(THIRD);
	devices.sync(DESK, THIRD);
	devices.sync(DESK, THIRD);
	for device in [DESK, THIRD] {
		assert_eq!(
			told(&devices, device),
			expected(&[("notes/later.md", "later\n")])
		);
	}
	// And that goes as the person deletes it, on both.
	let kept = listed(&devices, DESK);
	let named = [(kept[0].device.expect("another's"), kept[0].id)];
	(devices.libraries[DESK])
		.saves()
		.expect("the person's")
		.delete_on_other_devices(&named, &mut devices.rng)
		.expect("deletes");
	assert!(matches!(
		(devices.libraries[DESK])
			.saves()
			.expect("the person's")
			.delete_on_other_devices(&named, &mut devices.rng),
		Err(NodeError::NoSaveOf(_))
	));
	devices.sync(DESK, THIRD);
	assert_empty!(told(&devices, THIRD));
}

#[test]
fn a_device_tells_again_of_what_it_still_has() {
	let mut devices = Devices::new("drafts told again", 3, FILES);
	save(&devices, LAPTOP, "a.md", "a, edited\n");
	devices.sync(LAPTOP, DESK);
	let kept = listed(&devices, DESK);
	(devices.libraries[DESK])
		.saves()
		.expect("the person's")
		.delete_on_other_devices(
			&[(kept[0].device.expect("another's"), kept[0].id)],
			&mut devices.rng,
		)
		.expect("deletes");
	devices.sync(DESK, THIRD);
	assert_empty!(told(&devices, THIRD));
	// The laptop hears of it in one sync, and tells of its save again in the next.
	devices.sync(LAPTOP, DESK);
	devices.sync(LAPTOP, DESK);
	assert_eq!(told(&devices, DESK), expected(&[("a.md", "a, edited\n")]));
	// Its own save deleted, it is told of nowhere once they synced.
	let laptop = &devices.libraries[LAPTOP];
	let own = (laptop
		.saves()
		.expect("the person's")
		.in_folder(laptop.personal_space(), devices.folder))
	.expect("lists");
	laptop
		.saves()
		.expect("the person's")
		.delete(&[own[0].id])
		.expect("deletes");
	devices.sync_all();
	for device in [DESK, THIRD] {
		assert_empty!(told(&devices, device));
	}
}

/// Purges the version of a file on a device that holds `content`.
fn purge(devices: &mut Devices, on: usize, path: &str, content: &[u8]) {
	let entity = devices.entity(on, path);
	let personal = devices.libraries[on].personal_space();
	let values = [Value::content_of(Hash::of(content), content.len() as u64)];
	let at = devices.tick();
	devices.libraries[on]
		.purge_values(personal, (entity, &CONTENT), &values, at, &mut devices.rng)
		.expect("purges");
}

#[test]
fn a_purge_reaches_the_drafts_on_every_device() {
	let mut devices = Devices::new("drafts and purges", 3, FILES);
	let secret = b"password hunter2\n";
	devices.edit(LAPTOP, "a.md", secret);
	devices.sync_all();
	devices.update(DESK);
	devices.update(THIRD);
	// One edited from the version, one of a new file that holds it, and one that has nothing to
	// do with it.
	save(&devices, LAPTOP, "a.md", "password hunter2\nand more\n");
	save(&devices, LAPTOP, "copy.md", "password hunter2\n");
	save(&devices, LAPTOP, "b.md", "b, edited\n");
	devices.sync_all();
	assert_eq!(told(&devices, DESK).len(), 3);
	assert_eq!(told(&devices, THIRD).len(), 3);
	devices.edit(DESK, "a.md", b"nothing\n");
	purge(&mut devices, DESK, "a.md", secret);
	let left = expected(&[("b.md", "b, edited\n")]);
	assert_eq!(told(&devices, DESK), left);
	// The third takes the purge and the record without them from the desk, and from the laptop,
	// which has yet to learn of the purge, none of them back.
	devices.sync(DESK, THIRD);
	devices.sync(DESK, THIRD);
	assert_eq!(told(&devices, THIRD), left);
	devices.sync_all();
	for device in [DESK, THIRD] {
		assert_eq!(told(&devices, device), left, "{device}");
	}
}

#[test]
fn a_purge_that_comes_reaches_the_drafts_that_only_this_device_has() {
	let mut devices = Devices::new("drafts and a purge that comes", 3, FILES);
	let secret = b"password hunter2\n";
	devices.edit(LAPTOP, "a.md", secret);
	devices.sync_all();
	devices.update(THIRD);
	save(&devices, LAPTOP, "a.md", "password hunter2\nand more\n");
	save(&devices, LAPTOP, "b.md", "b, edited\n");
	devices.sync(LAPTOP, DESK);
	revoke(&mut devices, DESK, LAPTOP);
	// The third purges the version, and never heard of the draft made of it.
	devices.edit(THIRD, "a.md", b"nothing\n");
	purge(&mut devices, THIRD, "a.md", secret);
	devices.sync(DESK, THIRD);
	devices.sync(DESK, THIRD);
	let left = expected(&[("b.md", "b, edited\n")]);
	assert_eq!(told(&devices, DESK), left);
	assert_eq!(told(&devices, THIRD), left);
}

#[test]
fn only_places_by_commits_and_no_secret_files_are_told_of() {
	let mut devices = Devices::with_secrets("drafts of secrets", 2, FILES);
	devices.edit(LAPTOP, ".env", b"TOKEN=one\n");
	save(&devices, LAPTOP, ".env", "TOKEN=two\n");
	save(&devices, LAPTOP, "a.md", "a, edited\n");
	let laptop = &devices.libraries[LAPTOP];
	let own = (laptop
		.saves()
		.expect("the person's")
		.in_folder(laptop.personal_space(), devices.folder))
	.expect("lists");
	assert_eq!(own.len(), 2);
	devices.sync(LAPTOP, DESK);
	assert_eq!(told(&devices, DESK), expected(&[("a.md", "a, edited\n")]));
	// A place that turns live records what it holds, and tells of nothing.
	let personal = devices.libraries[LAPTOP].personal_space();
	let at = devices.tick();
	devices.libraries[LAPTOP]
		.set_place_mode(
			personal,
			devices.folder,
			PlaceMode::Live,
			at,
			&mut devices.rng,
		)
		.expect("turns live");
	devices.sync(LAPTOP, DESK);
	assert_empty!(told(&devices, DESK));
}

#[test]
fn members_and_ai_agents_never_hear_of_drafts() {
	let mut rng = TestRng::new("drafts in a shared space");
	let (directory, mut laptop) = library("drafts, laptop", &mut rng);
	let mut at = now() + 1_000;
	let space = (laptop.create_space("Project", at, &mut rng)).expect("makes it");
	let root = scratch("drafts, shared, on laptop");
	write_at(&root, "plan.md", b"plan\n");
	let folder = (laptop.start_place(space, &root, Some("Start"), at + 1, &mut rng))
		.expect("starts")
		.folder;
	// And one of the person's own, which the agent has too.
	let personal = laptop.personal_space();
	let own_root = scratch("drafts, own, on laptop");
	write_at(&own_root, "diary.md", b"diary\n");
	let own = (laptop.start_place(personal, &own_root, Some("Start"), at + 2, &mut rng))
		.expect("starts")
		.folder;
	let code = PairingCode::generate(&mut rng);
	let desk = new_folder("drafts, shared, desk");
	let (paired, joined) = crate::common::pair_with(&mut laptop, &desk, &code, &code, &mut rng);
	paired.expect("paired");
	let mut desk = joined.expect("joined").library;
	let code = PairingCode::generate(&mut rng);
	let agent = new_folder("drafts, shared, agent");
	let names = ("laptop", "Robin");
	let (paired, joined) = pair_ai_agent_named(&mut laptop, &agent, names, &code, &mut rng);
	paired.expect("paired");
	let mut agent = joined.expect("joined").library;
	let mut bea = user_library("Bea", "drafts, phone", &mut rng);
	at = now() + 100_000;
	invite_member(&mut laptop, (space, MemberRole::Editor), &mut bea, at);

	write_at(&root, "plan.md", b"plan, edited\n");
	laptop.place_status(space, folder).expect("keeps");
	write_at(&own_root, "diary.md", b"diary, edited\n");
	laptop.place_status(personal, own).expect("keeps");
	let mut turn = 1;
	for _ in 0..2 {
		for other in [&mut desk, &mut agent, &mut bea] {
			at += 1_000;
			turn += 2;
			let (one, two) = sync_in_memory(&mut laptop, other, at, (turn, turn + 1));
			one.expect("synced");
			two.expect("synced");
		}
	}
	let edited = expected(&[("plan.md", "plan, edited\n")]);
	assert_eq!(told_in(&desk, space, folder), edited);
	let edited = expected(&[("diary.md", "diary, edited\n")]);
	assert_eq!(told_in(&desk, personal, own), edited);
	assert!(bea.spaces().contains(&space));
	assert_empty!(told_in(&bea, space, folder));
	assert_eq!(
		(agent.folder_entries(personal, own)).expect("lists").len(),
		1
	);
	assert_empty!(told_in(&agent, personal, own));
	for other in [&agent, &bea] {
		assert!(!other.directory().join("drafts.sqlite").exists());
	}
	drop(directory);
}

/// A record of drafts, issued by a device as an infected one might, given to another as a sync
/// gives it.
struct Forging<'a> {
	devices: &'a mut Devices,
	/// Whose record it says it is of.
	of: DraftsOf,
}

impl Forging<'_> {
	/// Has the desk take a record that a device signs, `ahead` of the clock; returns whether it
	/// did.
	fn taken(&mut self, by: usize, ahead: u64) -> bool {
		let devices = &mut *self.devices;
		let personal = devices.libraries[DESK].personal_space();
		let keys_of = |device: usize| {
			let passphrase = match device {
				LAPTOP => LAPTOP_PASSPHRASE,
				_ => DESK_PASSPHRASE,
			};
			let unlocker = Unlocker::Passphrase(passphrase);
			replica_keys(&devices.directories[device], &unlocker, personal)
		};
		let (replica, _) = keys_of(by);
		let (_, keys) = keys_of(DESK);
		let at = devices.tick();
		let draft = Draft {
			number: 1,
			at,
			folder: devices.folder,
			path: "../../forged.md".to_owned(),
			entity: None,
			executable: false,
			content: DraftContent::Link("/etc/passwd".to_owned()),
			from: Vec::new(),
		};
		let safe = Draft {
			number: 2,
			path: "forged.md".to_owned(),
			..draft.clone()
		};
		let record = DraftsRecord::issue(
			(personal, &keys),
			&replica.signing,
			self.of,
			(at + ahead, &[draft, safe]),
			&mut devices.rng,
		);
		let third = own_key(&devices.libraries[THIRD]).short();
		let clock = || at;
		let mut syncing = Syncing::new(&mut devices.libraries[DESK], &clock);
		let spaces = [personal].into();
		syncing.agreed(&third, &spaces).expect("agrees");
		(syncing.receive_drafts(personal, record.to_bytes())).expect("answers")
	}
}

#[test]
fn a_record_that_nobody_may_issue_is_not_taken() {
	let mut devices = Devices::new("forged drafts", 3, FILES);
	devices.sync_all();
	let space = devices.libraries[DESK].personal_space();
	let (laptop, third) = (key_of(&devices, LAPTOP), key_of(&devices, THIRD));
	let mut rng = TestRng::new("a stranger");
	let stranger = rng.signing_key().id();
	let taken = |devices: &mut Devices, replica, space, by, ahead| {
		let of = DraftsOf { space, replica };
		Forging { devices, of }.taken(by, ahead)
	};
	// Of a replica that is not the user's, or a space that the desk does not hold, or from the
	// future.
	assert!(!taken(&mut devices, stranger, space, THIRD, 0));
	assert!(!taken(
		&mut devices,
		laptop,
		SpaceId::random(&mut rng),
		THIRD,
		0
	));
	assert!(!taken(&mut devices, laptop, space, THIRD, 3_600_000));
	assert!(taken(&mut devices, laptop, space, THIRD, 0));
	// A path out of the place is nothing that it shows.
	let shown = listed(&devices, DESK);
	assert_eq!(shown.len(), 1);
	assert_eq!(shown[0].path, "forged.md");
	// Nor from a device that was revoked.
	revoke(&mut devices, DESK, LAPTOP);
	assert!(!taken(&mut devices, third, space, LAPTOP, 0));
}

#[test]
fn who_holds_the_sync_role_tells_of_saves_unasked() {
	let (laptop, desk) = laptop_and_desk("drafts unasked");
	let root = scratch("drafts unasked, on laptop");
	write_at(&root, "a.md", b"a\n");
	let (space, folder) = {
		let mut library = laptop.open().expect("opens");
		let space = library.personal_space();
		let mut rng = TestRng::new("drafts unasked");
		let started = library.start_place(space, &root, Some("Start"), clock(), &mut rng);
		(space, started.expect("starts").folder)
	};
	let stop = AtomicBool::new(false);
	let ports = [free_port(), free_port()];
	let endpoints = [endpoint(&laptop), endpoint(&desk)];
	std::thread::scope(|scope| {
		scope.spawn(|| run_holder(&laptop, ports[0], Some((endpoints[1], ports[1])), &stop));
		scope.spawn(|| run_holder(&desk, ports[1], Some((endpoints[0], ports[0])), &stop));
		let _stops = Stops(&stop);
		wait_until("the start reaches the desk", || {
			let library = desk.open().expect("opens");
			(library.folder_entries(space, folder)).is_ok_and(|entries| entries.len() == 1)
		});
		write_at(&root, "a.md", b"a, edited\n");
		wait_until("the save reaches the desk", || {
			let library = desk.open().expect("opens");
			// What it holds comes after the word of it.
			let saves = library
				.saves()
				.expect("the person's")
				.on_other_devices(space, folder)
				.expect("lists");
			saves
				.iter()
				.any(|save| library.saves().expect("the person's").open(save).is_ok())
		});
		stop.store(true, Ordering::SeqCst);
	});
	let library = desk.open().expect("opens");
	assert_eq!(
		told_in(&library, space, folder),
		expected(&[("a.md", "a, edited\n")])
	);
}
