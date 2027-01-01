//! Helpers shared by the tests.

// Each test file uses only some of the helpers.
#![allow(dead_code)]

pub(crate) mod copies;
pub(crate) mod devices;
pub(crate) mod holders;
pub(crate) mod in_process;
pub(crate) mod infected;
pub(crate) mod kinds;
pub(crate) mod mailboxes;
pub(crate) mod place_rounds;
pub(crate) mod place_turns;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

pub(crate) use in_process::{
	TIMEOUT, now, pair_joining, pair_joining_as, protection, sync_in_memory, sync_in_memory_proving,
};
use nibkeep_crypto::PassphraseParams;
use nibkeep_node::{
	Joining, Library, NetworkOptions, NewLibrary, NewProtection, NodeError, PairingCode, join,
	pair_ai_agent,
};
use nibkeep_testkit::TestRng;

/// Whether the file system says when a file was made, so that a folder that moved, and a file
/// that moved and was edited, is known by its number: not on Android, whose F2FS does not, so
/// that a file's number counts only as long as nobody edits it ([technical design: places]).
///
/// [technical design: places]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#151-places
pub(crate) const FILES_HAVE_NUMBERS: bool = cfg!(not(target_os = "android"));

/// Pairs a new replica in `directory`, on a device named `device`, with `sponsor`, which
/// shows `shown`, while the new one types `typed`, over connections on localhost.
pub(crate) fn pair_named(
	sponsor: &mut Library,
	directory: &Path,
	device: &str,
	(shown, typed): (&PairingCode, &PairingCode),
	rng: &mut TestRng,
) -> (
	Result<nibkeep_node::Paired, NodeError>,
	Result<nibkeep_node::Joined, NodeError>,
) {
	let joining = Joining::new(device, "nib", rng).expect("names");
	pair_joining(sponsor, directory, (joining, false), (shown, typed), rng)
}

/// Pairs a new replica of an AI agent named `name` in `directory`, on a device named
/// `device`, with `sponsor`, which shows the code that the new replica types, over
/// connections on localhost.
pub(crate) fn pair_ai_agent_named(
	sponsor: &mut Library,
	directory: &Path,
	(device, name): (&str, &str),
	code: &PairingCode,
	rng: &mut TestRng,
) -> (
	Result<nibkeep_node::Paired, NodeError>,
	Result<nibkeep_node::Joined, NodeError>,
) {
	let sponsor_network = sponsor.network(NetworkOptions::LOCAL).expect("starts");
	let joining = Joining::new(device, "nib", rng).expect("names");
	let joiner_network = joining.network(NetworkOptions::LOCAL).expect("starts");
	joiner_network.remember(
		sponsor_network.endpoint(),
		&sponsor_network.local_addresses(),
		Some(&code.announcement()),
	);
	let mut sponsor_rng = TestRng::new(&format!("sponsor of {name} in {}", directory.display()));
	std::thread::scope(|scope| {
		let paired = scope.spawn(|| {
			pair_ai_agent(
				sponsor,
				&sponsor_network,
				code,
				name,
				nibkeep_node::Showing::new(TIMEOUT),
				&|| now() + 60_000,
				&mut sponsor_rng,
			)
		});
		let joined = join(
			directory,
			joining,
			&joiner_network,
			code,
			&protection(),
			TIMEOUT,
			&|| now() + 60_000,
			rng,
		);
		(paired.join().expect("the sponsor ran"), joined)
	})
}

/// Pairs a new replica in `directory`, on a device named `desk`, as [`pair_named`] does.
pub(crate) fn pair_with(
	sponsor: &mut Library,
	directory: &Path,
	shown: &PairingCode,
	typed: &PairingCode,
	rng: &mut TestRng,
) -> (
	Result<nibkeep_node::Paired, NodeError>,
	Result<nibkeep_node::Joined, NodeError>,
) {
	pair_named(sponsor, directory, "desk", (shown, typed), rng)
}

/// The folder of the replica that is here in a library's directory.
pub(crate) fn replica_folder(directory: &Path) -> std::path::PathBuf {
	nibkeep_node::Library::replica_folder(directory).expect("a replica is here")
}

/// Commits `operations` to the personal space `personal` of the closed library in
/// `directory`, whose keys `unlocker` opens, as an infected device could by writing its own
/// files: signed with `author`, or with its replica's key; no field sealed, and nothing that
/// the engine checks before it commits checked.
pub(crate) fn forge(
	directory: &Path,
	unlocker: &nibkeep_node::Unlocker<'_>,
	(personal, operations): (nibkeep_base::SpaceId, Vec<nibkeep_model::Operation>),
	(author, at): (Option<&nibkeep_crypto::SigningKey>, u64),
	rng: &mut TestRng,
) {
	let (replica, keys) = replica_keys(directory, unlocker, personal);
	let mut stored = nibkeep_store::StoredLog::open(
		&nibkeep_store::log_path(&replica_folder(directory), personal),
		personal,
		&keys,
		&replica.storage,
		600_000,
		[],
	)
	.expect("opens the log");
	stored.set_secret_fields([]).expect("indexes again");
	stored
		.commit(
			author.unwrap_or(&replica.signing),
			&keys,
			operations,
			at,
			rng,
		)
		.expect("commits");
}

/// Puts a wrapped blob key of its own making into the closed library in `directory`, which
/// `unlocker` opens, as an infected device could write its own files, or as a sync with one
/// brings it: for the sealed blob `sealed` of `space`, claiming that `key` opens it to
/// `claimed`; and the sealed blob's bytes too, if `bytes` gives them.
pub(crate) fn plant_blob_key(
	directory: &Path,
	unlocker: &nibkeep_node::Unlocker<'_>,
	space: nibkeep_base::SpaceId,
	(sealed, bytes): (nibkeep_base::Hash, Option<&[u8]>),
	(claimed, key): (nibkeep_base::Hash, nibkeep_crypto::Key),
	rng: &mut TestRng,
) {
	let (replica, keys) = replica_keys(directory, unlocker, space);
	let mut stored = nibkeep_store::StoredLog::open(
		&nibkeep_store::log_path(&replica_folder(directory), space),
		space,
		&keys,
		&replica.storage,
		600_000,
		[],
	)
	.expect("opens the log");
	let mut infected = nibkeep_log::Log::new(space, nibkeep_time::Clock::new(600_000));
	infected
		.add_blob_key(claimed, sealed, key, &keys, rng)
		.expect("wraps the key");
	let wrapped = (infected.wrapped_blob_keys_of(&sealed)).expect("reads")[0].clone();
	stored
		.receive_blob_key(sealed, wrapped, &keys)
		.expect("keeps the key");
	if let Some(bytes) = bytes {
		let kept = stored
			.receive_sealed_blob(&keys, sealed, bytes.len() as u64, bytes)
			.expect("keeps the blob");
		assert!(kept, "the bytes have the sealed hash");
	}
}

/// Purges the ordinary sealed copies of `content` in `space` with the closed library in
/// `directory`, which `unlocker` opens, as an infected device could: without the values that
/// name the content.
pub(crate) fn purge_content(
	directory: &Path,
	unlocker: &nibkeep_node::Unlocker<'_>,
	(space, content): (nibkeep_base::SpaceId, nibkeep_base::Hash),
	at: u64,
	rng: &mut TestRng,
) {
	let (replica, keys) = replica_keys(directory, unlocker, space);
	nibkeep_store::StoredLog::open(
		&nibkeep_store::log_path(&replica_folder(directory), space),
		space,
		&keys,
		&replica.storage,
		600_000,
		[],
	)
	.expect("opens the log")
	.purge_with_blobs(&replica.signing, &keys, &[], (&[content], false), at, rng)
	.expect("purges");
}

/// The current statements of `field` on `entity` in `space`, as the closed library in
/// `directory`, which `unlocker` opens, holds them: read from its files, as an infected
/// device reads them, also those that the engine shows nowhere, such as types.
pub(crate) fn current_statements(
	directory: &Path,
	unlocker: &nibkeep_node::Unlocker<'_>,
	space: nibkeep_base::SpaceId,
	(entity, field): (nibkeep_base::EntityId, &nibkeep_model::FieldName),
) -> Vec<nibkeep_base::StatementId> {
	let (replica, keys) = replica_keys(directory, unlocker, space);
	let stored = nibkeep_store::StoredLog::open(
		&nibkeep_store::log_path(&replica_folder(directory), space),
		space,
		&keys,
		&replica.storage,
		600_000,
		[],
	)
	.expect("opens the log");
	stored
		.log()
		.state()
		.current(entity, field)
		.expect("reads")
		.iter()
		.map(|statement| statement.id)
		.collect()
}

/// The keys of the replica that is here in a library's directory, which `unlocker` opens,
/// and its keys of `space`, read from its key file, as an infected device reads them.
pub(crate) fn replica_keys(
	directory: &Path,
	unlocker: &nibkeep_node::Unlocker<'_>,
	space: nibkeep_base::SpaceId,
) -> (nibkeep_keys::ReplicaKeys, nibkeep_log::SpaceKeys) {
	let key_file =
		nibkeep_keys::KeyFile::read(&replica_folder(directory).join("keys.cbor")).expect("reads");
	let replica = key_file
		.replica(&key_file.unlock_replica(unlocker).expect("unlocks"))
		.expect("opens");
	let mut epochs = replica.spaces[&space].iter();
	let (&first, key) = epochs.next().expect("a key");
	let mut keys = nibkeep_log::SpaceKeys::new(first, key.clone());
	for (&epoch, key) in epochs {
		keys.insert(epoch, key.clone());
	}
	(replica, keys)
}

/// The ID of the signing key of a library's replica, whose key file `unlocker` opens, by
/// which a recovery code names it as its maker.
pub(crate) fn signing_key(
	library: &Library,
	unlocker: &nibkeep_node::Unlocker<'_>,
) -> nibkeep_crypto::KeyId {
	let directory = library.library_directory().expect("a library");
	let (replica, _) = replica_keys(directory, unlocker, library.personal_space());
	replica.signing.id()
}

/// A new library of a computer, also where the tests run on a phone: it takes a space given
/// to it later at once.
pub(crate) fn computer<'a>(user: &'a str, device: &'a str) -> NewLibrary<'a> {
	NewLibrary::new(user, device, "nib").with_asks_first(false)
}

/// A new library, in a directory of its own, protected by a quick passphrase.
pub(crate) fn library(name: &str, rng: &mut TestRng) -> (PathBuf, Library) {
	let directory = nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), name);
	let library = library_at(&directory, rng);
	(directory, library)
}

/// A new library in the folder `directory`.
pub(crate) fn library_at(directory: &Path, rng: &mut TestRng) -> Library {
	let protection = NewProtection::Passphrase(
		"correct horse",
		PassphraseParams::new(64, 1, 1).expect("valid"),
	);
	Library::create(
		directory,
		&computer("Ada", "laptop"),
		&protection,
		now(),
		rng,
	)
	.expect("creates")
}

/// A clock for [`Library::set_ticks`] by which no two changes come within one burst, however fast
/// the computer: each reading is a minute after the last. A burst holds the state file's write
/// lock until the library is used again, so a test that opens a library twice at once would wait
/// for itself.
pub(crate) fn no_bursts() -> nibkeep_node::Ticks {
	let started = std::time::Instant::now();
	let minutes = std::sync::atomic::AtomicU64::new(0);
	nibkeep_node::Ticks::from_fn(move || {
		let read = minutes.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
		started + std::time::Duration::from_secs(60 * read)
	})
}

/// Editing and viewing today, at [`now`], two hours east of UTC.
pub(crate) fn today() -> nibkeep_node::Dating {
	nibkeep_node::Dating::today(now(), 120).expect("a valid moment")
}

/// The day of [`now`], two hours east of UTC.
pub(crate) fn this_day() -> nibkeep_time::Day {
	today().day
}

/// The folder and the name that make the place of something, as a new entity states them.
pub(crate) fn placed(
	folder: nibkeep_base::EntityId,
	name: &str,
) -> [(nibkeep_model::FieldName, nibkeep_model::Value); 2] {
	use nibkeep_model::{Name, Value, fields};
	[
		(nibkeep_std::PARENT_FOLDER, Value::Reference(folder)),
		(fields::NAME, Value::Name(Name::new(name))),
	]
}

/// The edits that move something into a folder, by a name.
pub(crate) fn placing(folder: nibkeep_base::EntityId, name: &str) -> Vec<nibkeep_node::Edit> {
	placed(folder, name)
		.into_iter()
		.map(|(field, value)| nibkeep_node::Edit::Set(field, vec![value]))
		.collect()
}

/// Makes a folder in the personal space, inside another, by a change of its own.
pub(crate) fn make_folder(
	library: &mut Library,
	(inside, name): (nibkeep_base::EntityId, &str),
	at: u64,
	rng: &mut TestRng,
) -> nibkeep_base::EntityId {
	let personal = library.personal_space();
	library
		.create_entity(
			personal,
			&[nibkeep_std::FOLDER],
			placed(inside, name).into(),
			at,
			rng,
		)
		.expect("makes a folder")
}

/// The values of a field of an entity of the personal space, as the library shows them on
/// [`this_day`].
pub(crate) fn values(
	library: &Library,
	entity: nibkeep_base::EntityId,
	field: &nibkeep_model::FieldName,
) -> Vec<nibkeep_model::Value> {
	library
		.entity(library.personal_space(), entity, this_day())
		.expect("reads")
		.expect("the entity")
		.values(field)
		.iter()
		.map(|shown| shown.value.clone())
		.collect()
}

/// Runs a pass of removals on `remover` in memory, as its holder of the sync role does, with
/// `other` found on the network, at `at`: plans it, syncs with `other` if it is to prove
/// copies, putting the challenges, and removes what it proved.
pub(crate) fn remove_in_memory(
	remover: &mut Library,
	other: &mut Library,
	at: u64,
	sides: (usize, usize),
) -> nibkeep_node::Removed {
	let found = std::collections::BTreeSet::from([other.endpoint()]);
	let records = remover
		.sync_records(TestRng::new(&format!("records of {} at {at}", sides.0)))
		.expect("opens");
	let mut rng = TestRng::new(&format!("removals of {} at {at}", sides.0));
	let mut removals = remover
		.plan_removals(&records, &found, at, &mut rng)
		.expect("plans");
	if !removals.provers().is_empty() {
		let (first, second) =
			sync_in_memory_proving(remover, other, at, sides, Some(&mut removals));
		first.expect("syncs");
		second.expect("syncs");
	}
	remover
		.remove_proven(&removals, &records, (at, &|| false), &mut rng)
		.expect("removes")
}

/// The type of logins, whose passwords are secret.
pub(crate) const LOGIN: nibkeep_model::TypeName =
	nibkeep_model::TypeName::from_static("local.login");

/// The type of logins: a title, and a password, which is secret.
pub(crate) fn login_type() -> nibkeep_model::TypeDef {
	use nibkeep_model::{FieldDef, ValueKind};
	nibkeep_model::TypeDef::new(LOGIN, 1)
		.with_field(
			"local.title".parse().expect("a field name"),
			FieldDef::new(ValueKind::Text),
		)
		.with_field(
			"local.password".parse().expect("a field name"),
			FieldDef::new(ValueKind::Text).secret(),
		)
}

/// The values that a login's password shows today.
pub(crate) fn passwords(
	library: &Library,
	login: nibkeep_base::EntityId,
) -> Vec<nibkeep_model::Value> {
	let password: nibkeep_model::FieldName = "local.password".parse().expect("a field name");
	library
		.entity(library.personal_space(), login, this_day())
		.expect("reads")
		.expect("the login")
		.values(&password)
		.iter()
		.map(|shown| shown.value.clone())
		.collect()
}

/// A name for a folder of the tests, which run at once, that no other test of the program takes.
pub(crate) fn unique_folder(name: &str) -> String {
	static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
	format!(
		"{name} {}",
		NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
	)
}

/// A new library of a user named `user`, on a device named `device`, in a folder of its own.
pub(crate) fn user_library(user: &str, device: &str, rng: &mut TestRng) -> Library {
	let directory = nibkeep_testkit::empty_directory(
		env!("CARGO_TARGET_TMPDIR"),
		&unique_folder(&format!("{user} {device}")),
	);
	Library::create(
		&directory,
		&computer(user, device),
		&protection(),
		now(),
		rng,
	)
	.expect("creates")
}

/// Invites the user of `newcomer` to `space` of `admin`, as `role`, over connections on
/// localhost, and returns their member record.
pub(crate) fn invite_member(
	admin: &mut Library,
	(space, role): (nibkeep_base::SpaceId, nibkeep_node::MemberRole),
	newcomer: &mut Library,
	at: u64,
) -> nibkeep_base::EntityId {
	let mut rng = TestRng::new(&format!("inviting at {at}"));
	let code = PairingCode::generate(&mut rng);
	let admin_network = admin.network(NetworkOptions::LOCAL).expect("starts");
	let joiner_network = newcomer.network(NetworkOptions::LOCAL).expect("starts");
	joiner_network.remember(
		admin_network.endpoint(),
		&admin_network.local_addresses(),
		Some(&code.invitation_announcement()),
	);
	let mut admin_rng = TestRng::new(&format!("admin inviting at {at}"));
	let (invited, joined) = std::thread::scope(|scope| {
		let invited = scope.spawn(|| {
			nibkeep_node::invite(
				admin,
				&admin_network,
				&nibkeep_node::Invitation {
					space,
					role,
					person: None,
				},
				&code,
				&mut |_| true,
				nibkeep_node::Showing::new(TIMEOUT),
				&|| at,
				&mut admin_rng,
			)
		});
		let joined =
			nibkeep_node::join_space(newcomer, &joiner_network, &code, TIMEOUT, &|| at, &mut rng);
		(invited.join().expect("the admin ran"), joined)
	});
	joined.expect("joins");
	invited.expect("invites").member
}

/// Every file under a folder, with its bytes, to tell that nothing was written there.
pub(crate) fn files(folder: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
	let mut all = std::collections::BTreeMap::new();
	for entry in std::fs::read_dir(folder).expect("lists") {
		let entry = entry.expect("an entry");
		if entry.file_type().expect("a type").is_dir() {
			all.extend(files(&entry.path()));
		} else {
			all.insert(entry.path(), std::fs::read(entry.path()).expect("reads"));
		}
	}
	all
}

/// Pairs a new device of the person's, named `device`, with `sponsor`, in a folder named
/// after the test's `name` and the device.
pub(crate) fn pair_device(
	sponsor: &mut Library,
	name: &str,
	device: &str,
	rng: &mut TestRng,
) -> Library {
	let directory =
		nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), &format!("{name}, {device}"));
	let code = PairingCode::generate(rng);
	let (paired, joined) = pair_named(sponsor, &directory, device, (&code, &code), rng);
	paired.expect("paired");
	joined.expect("joined").library
}

/// Pairs a new device of the person's, named `device`, with `sponsor`, as the person chose
/// there, `new_device`, in a folder named after the test's `name` and the device.
pub(crate) fn pair_device_as(
	sponsor: &mut Library,
	(name, device): (&str, &str),
	new_device: &nibkeep_node::NewDevice,
	rng: &mut TestRng,
) -> Library {
	let directory =
		nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), &format!("{name}, {device}"));
	let code = PairingCode::generate(rng);
	let joining = Joining::new(device, "nib", rng).expect("names");
	let (paired, joined) = pair_joining_as(
		sponsor,
		&directory,
		(joining, false, new_device),
		(&code, &code),
		rng,
	);
	paired.expect("paired");
	joined.expect("joined").library
}

/// The record of `library`'s own replica in its personal space.
pub(crate) fn own_record(library: &Library) -> nibkeep_base::EntityId {
	library
		.replicas()
		.expect("lists")
		.into_iter()
		.find(|replica| replica.this)
		.map(|replica| replica.id)
		.expect("its record")
}

/// The verifying key of `library`'s own replica.
pub(crate) fn own_key(library: &Library) -> nibkeep_crypto::VerifyingKey {
	library
		.replicas()
		.expect("lists")
		.into_iter()
		.find(|replica| replica.this)
		.and_then(|replica| replica.signing)
		.expect("its key")
}

/// The changes that a library holds of a space.
pub(crate) fn changes_of(
	library: &mut Library,
	space: nibkeep_base::SpaceId,
	at: u64,
) -> BTreeMap<nibkeep_log::ChangeId, nibkeep_log::Change> {
	use nibkeep_sync::{Holder as _, Holding, Peer};

	let peer = Peer::Replica(own_key(library).short());
	let now = move || at;
	let syncing = nibkeep_node::Syncing::new(library, &now);
	let holdings = syncing.holdings(space).expect("reads");
	(holdings.into_iter())
		.filter_map(|holding| match holding {
			Holding::Change { id, .. } => Some(id),
			_ => None,
		})
		.map(|id| {
			let parcel = syncing.parcel(space, &peer, id).expect("reads");
			(id, parcel.expect("holds it").change)
		})
		.collect()
}

/// The numbers of the space keys that wrap the ordinary changes which `author` made knowing of
/// a governing change that came since `before`, among all that a library holds `now`.
pub(crate) fn keys_since(
	before: &BTreeMap<nibkeep_log::ChangeId, nibkeep_log::Change>,
	now: &BTreeMap<nibkeep_log::ChangeId, nibkeep_log::Change>,
	author: nibkeep_crypto::KeyId,
) -> Vec<u64> {
	let new = || now.iter().filter(|(id, _)| !before.contains_key(*id));
	let governs = |change: &nibkeep_log::Change| change.kind() == nibkeep_log::Kind::Governing;
	let mut knowing: BTreeSet<_> = (new().filter(|(_, change)| governs(change)))
		.map(|(&id, _)| id)
		.collect();
	// Until no more is found: the changes are in no order.
	loop {
		let more: Vec<_> = new()
			.filter(|(id, change)| {
				!knowing.contains(*id) && change.parents().iter().any(|it| knowing.contains(it))
			})
			.map(|(&id, _)| id)
			.collect();
		if more.is_empty() {
			break;
		}
		knowing.extend(more);
	}
	new()
		.filter(|(id, change)| {
			knowing.contains(*id) && !governs(change) && change.author() == author
		})
		.map(|(_, change)| change.epoch())
		.collect()
}

/// Whether the replica whose key is `key` is listed in `space`, as `library` knows it, for
/// any member, and whether it is revoked there.
pub(crate) fn listed_there(
	library: &Library,
	space: nibkeep_base::SpaceId,
	key: &nibkeep_crypto::VerifyingKey,
) -> Option<bool> {
	library
		.members(space)
		.expect("lists")
		.iter()
		.flat_map(|member| &member.replicas)
		.find(|replica| replica.signing == *key)
		.map(|replica| replica.revoked)
}

/// Syncs `a` and `b` back and forth `rounds` times, from `at` on; returns the time after.
pub(crate) fn sync_rounds(a: &mut Library, b: &mut Library, at: u64, rounds: u64) -> u64 {
	let mut at = at;
	for round in 0..rounds {
		at += 1_000;
		let (first, second) = sync_in_memory(a, b, at, (0, 1));
		first.unwrap_or_else(|error| panic!("round {round}: the first side syncs: {error}"));
		second.unwrap_or_else(|error| panic!("round {round}: the second side syncs: {error}"));
	}
	at
}

/// Checks that every content that the entities of these types name in the personal space is
/// recorded with its length, and returns how many those are.
pub(crate) fn contents_with_length(library: &Library, types: &[nibkeep_model::TypeName]) -> usize {
	let personal = library.personal_space();
	let mut count = 0;
	for of_type in types {
		for listed in library.entities(personal, Some(of_type)).expect("lists") {
			let view = library
				.entity(personal, listed.id, this_day())
				.expect("reads")
				.expect("the entity");
			for shown in view.fields.iter().flat_map(|field| &field.values) {
				if let nibkeep_model::Value::Blob { hash, length } = &shown.value {
					let content = library.file_content(personal, hash, u64::MAX);
					let content = content.expect("reads").expect("held here");
					assert_eq!(*length, Some(content.len() as u64), "{of_type}");
					count += 1;
				}
			}
		}
	}
	count
}

/// Writes the SHA-256 sum of a file of an export again, as someone who changed it might.
pub(crate) fn sum_again(directory: &Path, path: &str) {
	use sha2::Digest as _;
	let sum = sha2::Sha256::digest(std::fs::read(directory.join(path)).expect("the file"))
		.iter()
		.fold(String::new(), |mut sum, byte| {
			use std::fmt::Write as _;
			let _ = write!(sum, "{byte:02x}");
			sum
		});
	let mut sums = String::new();
	for line in std::fs::read_to_string(directory.join("SHA256SUMS"))
		.expect("sums")
		.lines()
	{
		if line.ends_with(&format!("  {path}")) {
			sums.push_str(&sum);
			sums.push_str("  ");
			sums.push_str(path);
		} else {
			sums.push_str(line);
		}
		sums.push('\n');
	}
	std::fs::write(directory.join("SHA256SUMS"), sums).expect("writes");
}

/// When a file was modified, as a record of it says.
pub(crate) fn modified_of(path: &Path) -> nibkeep_model::Value {
	let at = (std::fs::metadata(path).and_then(|metadata| metadata.modified())).expect("a time");
	let since = at.duration_since(std::time::UNIX_EPOCH).expect("since");
	let millis = u64::try_from(since.as_millis()).expect("fits");
	let day = nibkeep_time::Day::from_unix_millis(millis, 0).expect("a day");
	let second = nibkeep_time::Day::second_of_day(millis, 0);
	nibkeep_model::Value::Date(nibkeep_time::Edtf::moment(day, second, 0).expect("a moment"))
}

/// Puts a link to the folder `to` at `at`, in place of the empty folder there: on Windows a
/// junction, which takes no right that a user lacks.
pub(crate) fn link_in_place_of(at: &Path, to: &Path) {
	std::fs::remove_dir(at).expect("removes the folder");
	#[cfg(unix)]
	std::os::unix::fs::symlink(to, at).expect("links");
	#[cfg(windows)]
	{
		let made = std::process::Command::new("cmd")
			.args(["/d", "/c", "mklink", "/J"])
			.args([at, to])
			.output()
			.expect("runs cmd");
		assert!(made.status.success(), "{made:?}");
	}
}
