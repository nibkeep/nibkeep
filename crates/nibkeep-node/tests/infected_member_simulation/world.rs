//! The people of the simulation and what they share, made once: each run starts from a copy
//! of their devices, as making them takes longer than a run.
//!
//! Every device is on a drive of its own, declared so that a copy of its folder is the same
//! drive, at another place, and its library opens there as itself.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::common::infected::date;
use crate::common::{
	LOGIN, invite_member, login_type, now, pair_joining, protection, replica_keys, sync_in_memory,
	today,
};
use nibkeep_base::{EntityId, Hash, SpaceId};
use nibkeep_crypto::{PassphraseParams, VerifyingKey, key_hash};
use nibkeep_log::ChangeId;
use nibkeep_model::{FieldName, Name, TypeName, Value};
use nibkeep_node::{
	Drive, Edit, Joining, Library, MemberRole, NewProtection, PairingCode, Syncing, Unlocker,
	declare_drive,
};
use nibkeep_sync::{Holder as _, Holding};
use nibkeep_testkit::{TestRng, copy_folder, noise};

/// The passphrase of every device's secrets.
const SECRETS: &str = "secrets of the simulation";

/// The devices, by their places in [`World::devices`].
pub(super) const LAPTOP: usize = 0;
pub(super) const PHONE: usize = 1;
pub(super) const BEN: usize = 2;
pub(super) const CLEO: usize = 3;
pub(super) const DAN: usize = 4;

/// The name of each device's folder, which its person and it are called by.
pub(super) const NAMES: [&str; 5] = [
	"Ada's laptop",
	"Ada's phone",
	"Ben's tablet",
	"Cleo's netbook",
	"Dan's desktop",
];

pub(super) const NOTE: TypeName = TypeName::from_static("local.note");

pub(super) fn title() -> FieldName {
	"local.title".parse().expect("a field name")
}

pub(super) fn password() -> FieldName {
	"local.password".parse().expect("a field name")
}

pub(super) fn secrets() -> NewProtection<'static> {
	NewProtection::Passphrase(SECRETS, PassphraseParams::new(64, 1, 1).expect("valid"))
}

pub(super) const SECRETS_UNLOCKER: Unlocker<'static> = Unlocker::Passphrase(SECRETS);
pub(super) const UNLOCKER: Unlocker<'static> = Unlocker::Passphrase("battery staple");

/// What the world holds beside the devices.
#[derive(Clone, Debug)]
pub(super) struct Facts {
	/// The space that everyone shares.
	pub(super) trip: SpaceId,
	/// The group that Dan is in, which is in the shared space.
	pub(super) household: SpaceId,
	/// A space of Ada's, and one of Ben's, that nobody else has.
	pub(super) diaries: [SpaceId; 2],
	/// The notes, the logins with passwords, and the files of the shared space.
	pub(super) notes: Vec<EntityId>,
	pub(super) logins: Vec<EntityId>,
	pub(super) files: Vec<EntityId>,
	/// The contents of the files' versions.
	pub(super) contents: Vec<Vec<u8>>,
	/// The records of Ada, Ben and Cleo in the shared space, and of Ada and Dan in the group.
	pub(super) people: [EntityId; 3],
	pub(super) in_group: [EntityId; 2],
	/// The group's record in the shared space.
	pub(super) group_record: EntityId,
	/// The first change of each space above, with the hash of its first key.
	pub(super) first_of: BTreeMap<SpaceId, (ChangeId, Hash)>,
	/// When the first step is.
	pub(super) at: u64,
}

/// The devices of a run.
pub(super) struct World {
	pub(super) devices: Vec<Library>,
	pub(super) facts: Facts,
	pub(super) folder: PathBuf,
}

/// Says that each device's folder in `folder` is a drive of its own.
fn declare(folder: &Path) {
	for name in NAMES {
		let mount = folder.join(name);
		std::fs::create_dir_all(&mount).expect("makes the folder");
		let drive = Drive {
			serial: Some(name.as_bytes().to_vec()),
			system: true,
			..Drive::default()
		};
		declare_drive(&mount, drive, Some(name.as_bytes().to_vec()));
	}
}

impl World {
	/// A copy of the world, in a folder named after `name`.
	pub(super) fn copy(name: &str) -> Self {
		static MADE: OnceLock<(PathBuf, Facts)> = OnceLock::new();
		let (made, facts) = MADE.get_or_init(|| {
			let folder = nibkeep_testkit::empty_directory(
				env!("CARGO_TARGET_TMPDIR"),
				"infected member simulation, the world",
			);
			declare(&folder);
			let facts = make(&folder);
			(folder, facts)
		});
		let folder = nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), name);
		copy_folder(made, &folder);
		declare(&folder);
		let devices = NAMES
			.map(|name| {
				let directory = folder.join(name).join(".nib");
				let mut library = Library::open(&directory, &UNLOCKER).expect("opens");
				library.unlock_secrets(&SECRETS_UNLOCKER).expect("unlocks");
				library
			})
			.into();
		Self {
			devices,
			facts: facts.clone(),
			folder,
		}
	}
}

/// A person's first device, whose secrets are set up.
fn person(folder: &Path, device: usize, user: &str, rng: &mut TestRng) -> Library {
	let mut library = Library::create(
		&folder.join(NAMES[device]).join(".nib"),
		&crate::common::computer(user, NAMES[device]),
		&protection(),
		now(),
		rng,
	)
	.expect("creates");
	library
		.set_up_secrets(&secrets(), now() + 500, rng)
		.expect("sets up");
	library
}

/// Syncs two of the devices.
fn sync(devices: &mut [Library], (a, b): (usize, usize), at: &mut u64) {
	*at += 1_000;
	let [first, second] = devices.get_disjoint_mut([a, b]).expect("two devices");
	let (first, second) = sync_in_memory(first, second, *at, (a, b));
	first.expect("syncs");
	second.expect("syncs");
}

/// Makes the people's devices in `folder`, with what they share.
#[expect(clippy::too_many_lines, reason = "one step after another")]
fn make(folder: &Path) -> Facts {
	let mut rng = TestRng::new("the world of an infected member");
	let rng = &mut rng;
	let mut laptop = person(folder, LAPTOP, "Ada", rng);
	let mut at = now() + 60_000;
	let household = laptop
		.create_group("Household", at, rng)
		.expect("makes the group");
	let trip = laptop.create_space("Trip", at, rng).expect("makes it");
	let diary = laptop.create_space("Diary", at, rng).expect("makes it");
	let text = |text: &str| Value::Text(text.to_owned());
	laptop
		.define_type(trip, &login_type(), at, rng)
		.expect("defines");
	let named = |name: &str| (nibkeep_model::fields::NAME, Value::Name(Name::new(name)));
	laptop
		.create_entity(diary, &[NOTE], vec![named("Dear diary")], at, rng)
		.expect("creates");
	let notes = ["amber", "birch"].map(|word| {
		laptop
			.create_entity(trip, &[NOTE], vec![(title(), text(word))], at, rng)
			.expect("creates")
	});
	let logins = ["bank", "post"].map(|word| {
		let login = laptop
			.create_entity(trip, &[LOGIN], vec![(title(), text(word))], at, rng)
			.expect("creates");
		let secret = vec![Edit::Set(
			password(),
			vec![text(&format!("sesame of {word}"))],
		)];
		laptop
			.edit_entity(trip, login, secret, &today(), at, rng)
			.expect("sets");
		login
	});
	let mut contents = vec![noise("a map of the trip", 3_000), noise("a ticket", 2_000)];
	let files: Vec<EntityId> = (["map.bin", "ticket.bin"].iter().zip(&contents))
		.map(|(name, content)| {
			let path = folder.join(name);
			std::fs::write(&path, content).expect("writes");
			date(&path, at);
			let added = laptop.add_file(trip, &path, at, rng).expect("adds");
			assert_eq!(added.content, Hash::of(content));
			added.file
		})
		.collect();
	let out = folder.join("out");
	std::fs::create_dir_all(&out).expect("makes");
	let checkout = laptop
		.checkout(trip, files[0], &out, at, rng)
		.expect("checks out");
	for version in 0..20 {
		let mut content = contents.last().expect("one").clone();
		if version == 0 {
			content.clone_from(&contents[0]);
		}
		let passage = noise(&format!("passage {version}"), 400);
		let start = version * 700 % (content.len().min(3_000) - passage.len());
		content[start..start + passage.len()].copy_from_slice(&passage);
		std::fs::write(&checkout.path, &content).expect("edits");
		date(&checkout.path, at);
		at += 1_000;
		laptop
			.record_edits(trip, checkout.checkout, false, at, rng)
			.expect("records");
		contents.push(content);
		if version % 4 == 3 {
			laptop
				.pack_space(trip, (&|| at, &|| false), rng)
				.expect("packs");
		}
	}
	let phone = {
		let code = PairingCode::generate(rng);
		let joining = Joining::new(NAMES[PHONE], "nib", rng)
			.expect("names")
			.asking_for_secrets(secrets(), rng);
		let (paired, joined) = pair_joining(
			&mut laptop,
			&folder.join(NAMES[PHONE]).join(".nib"),
			(joining, true),
			(&code, &code),
			rng,
		);
		paired.expect("paired");
		joined.expect("joined").library
	};
	let mut ben = person(folder, BEN, "Ben", rng);
	let mut cleo = person(folder, CLEO, "Cleo", rng);
	let mut dan = person(folder, DAN, "Dan", rng);
	let bens = ben.create_space("Drafts", at, rng).expect("makes it");
	at += 100_000;
	let ben_record = invite_member(&mut laptop, (trip, MemberRole::Editor), &mut ben, at);
	at += 1_000;
	let cleo_record = invite_member(&mut laptop, (trip, MemberRole::Viewer), &mut cleo, at);
	at += 1_000;
	let dan_record = invite_member(&mut laptop, (household, MemberRole::Editor), &mut dan, at);
	at += 1_000;
	let group_record = laptop
		.add_group(trip, household, MemberRole::Editor, at, rng)
		.expect("adds the group");
	let mut devices = vec![laptop, phone, ben, cleo, dan];
	sync(&mut devices, (LAPTOP, BEN), &mut at);
	let replica_of = |library: &Library, key: &VerifyingKey| {
		(library.members(trip).expect("lists").iter())
			.flat_map(|member| &member.replicas)
			.find(|replica| replica.signing == *key)
			.expect("listed")
			.record
	};
	let keys: Vec<VerifyingKey> = devices.iter().map(crate::common::own_key).collect();
	let from = replica_of(&devices[BEN], &keys[LAPTOP]);
	devices[BEN]
		.ask_for_space_secrets(trip, from, at, rng)
		.expect("asks");
	sync(&mut devices, (LAPTOP, BEN), &mut at);
	let to = replica_of(&devices[LAPTOP], &keys[BEN]);
	devices[LAPTOP]
		.give_space_secrets(trip, to, at, rng)
		.expect("gives");
	// The phone, which has the secrets of the personal space, is given those of the trip.
	at += 1_000;
	devices[LAPTOP].settle_secrets(at, rng).expect("gives");
	for _ in 0..2 {
		for device in [PHONE, BEN, CLEO, DAN] {
			sync(&mut devices, (LAPTOP, device), &mut at);
		}
	}
	let ada_record = (devices[LAPTOP].members(trip).expect("lists").iter())
		.find(|member| member.this_user)
		.expect("a member")
		.record;
	let ada_in_group = (devices[LAPTOP].members(household).expect("lists").iter())
		.find(|member| member.this_user)
		.expect("a member")
		.record;
	let mut first_of = BTreeMap::new();
	for (device, space) in [
		(LAPTOP, trip),
		(LAPTOP, household),
		(LAPTOP, diary),
		(BEN, bens),
	] {
		let (_, keys) = replica_keys(&folder.join(NAMES[device]).join(".nib"), &UNLOCKER, space);
		let now = || at;
		let first = (Syncing::new(&mut devices[device], &now)
			.holdings(space)
			.expect("reads"))
		.into_iter()
		.filter_map(|holding| match holding {
			Holding::Change { id, depth, .. } => Some((depth, id)),
			_ => None,
		})
		.min()
		.expect("a first change");
		first_of.insert(
			space,
			(first.1, key_hash(keys.get(0).expect("the first key"))),
		);
	}
	Facts {
		first_of,
		trip,
		household,
		diaries: [diary, bens],
		notes: notes.into(),
		logins: logins.into(),
		files,
		contents,
		people: [ada_record, ben_record, cleo_record],
		in_group: [ada_in_group, dan_record],
		group_record,
		// Later than the clock of any computer that runs this. A library dates by that clock
		// too, as what it writes before it decides again when a group changes, and a run whose
		// own clock is behind it would find such a change far ahead, and refuse it.
		at: nibkeep_testkit::millis_at("2100-01-01", 10, 0),
	}
}
