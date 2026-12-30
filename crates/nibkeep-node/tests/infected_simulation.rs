//! A simulation of a person's devices that sync in pairs, one of which turned against its
//! user: a device of theirs, or an AI agent's replica, which writes whatever its own key can
//! sign and sends it whenever it syncs, from a seed. The honest devices keep the guarantees
//! of the testing strategy (`docs/Plan.md`, section 4), checked after every step: they sync
//! with each other and then show the same; each opens again showing the same; each takes
//! new spaces as it said itself, whatever the infected device says on its record; each reads,
//! writes and deletes nothing of its own disk for what the infected device says of it, that a
//! file was found there, a copy written, a folder kept or a backup made; an AI
//! agent's replica never gets the secrets, and none of its governing changes or purges
//! counts; and
//! once an honest device revokes the infected one, every change of the infected device that
//! the revoker lacked is set aside wherever the revocation is, the infected device gets
//! nothing more from any of them, and every honest device that the revoker still counts
//! comes back to show what it shows, also one that took the infected device's revocation of
//! the revoker first, as the two revocations meet there.
//!
//! The person's devices also sync through a mailbox, which the laptop opens and names in
//! the personal space: the relay's own store, `nibkeep_relay::MailboxStore`, in process on a
//! test clock, reached over pipes as a relay's endpoint is. Some steps sync through it, and
//! some let hours or days pass, so that orders fall due. The infected device states mailbox
//! records of its choosing, opens a mailbox of its own, makes orders, cancels, lifts and
//! objects to them, shortens the wait, adds keys to the lists, sets the owners and lists,
//! takes the recovery file away or sets one that nobody opens, asks for a guest pass, and
//! uploads what nobody can read up to the upload limit, as an owner device or, as an AI
//! agent's replica, as a member. The honest devices sync through
//! the mailbox and then show the same, as when they sync directly; each one syncs with the
//! mailbox twice before an order of the infected device's falls due, and the mailbox then
//! destroys nothing whole that an honest device made and the other may still need, also
//! where the infected device set the owners to itself alone, as the others, owner devices
//! before it, take their places back at their next syncs; the mailbox lists nothing that an open
//! order hides, and what it serves counts on an honest device only as it would from a
//! peer, as the honest devices' checks above say; an AI agent's replica never
//! becomes an owner device; and once the infected device is revoked, the next sync of an
//! honest owner device names it neither among the owners nor on any list, and the mailbox
//! then takes nothing that it asks or sends. Once a run, the infected device takes the
//! honest ones off the mailbox, and they take their places back. Once a run, the infected
//! device has a purge of its own carried out, and, where it can, revokes the phone while
//! the phone revokes it, so that the two revocations meet, as the mailbox would otherwise
//! tell the phone first.
//!
//! Each run reports its seed when it fails. `NIBKEEP_SIMULATION_SEED=<seed>` repeats one
//! run. `NIBKEEP_SIMULATION_RUNS=<count>` runs more seeds than the usual few, from
//! `NIBKEEP_SIMULATION_FIRST_SEED`, or 0. The long tests give `NIBKEEP_SIMULATION_RUN`, the
//! number of their run, instead, so that each run starts where the one before ended. Even
//! seeds infect a device of the person's, odd ones an AI agent's replica.
//! `NIBKEEP_SIMULATION_DEBUG` reports every step of a run that fails, not only the last.

use crate::common;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::Read;
use std::path::PathBuf;

use crate::common::in_process::{Pipe, pipes, settle};
use crate::common::kinds::{self, Kinds};
use crate::common::mailboxes::{AT, InProcess, Relay, settings};
use crate::common::{now, own_key, pair_ai_agent_named, pair_joining, replica_keys, this_day};
use nibkeep_base::cbor::{self, ToCbor as _};
use nibkeep_base::{EntityId, Hash, MailboxId, SpaceId, StatementId};
use nibkeep_crypto::rand_core::TryRng;
use nibkeep_crypto::{
	DecryptionKey, Ed25519SigningKey, Key, KeyId, PassphraseParams, ShortKey, SigningKey,
	VerifyingKey,
};
use nibkeep_governance::{RecoveryListing, SealedSecretsKey};
use nibkeep_log::{
	Change, ChangeId, Draft, Kind, Parcel, Payload, Purges, SpaceKeys, WrappedBlobKey, WrappedKey,
};
use nibkeep_model::{FieldDef, FieldName, Operation, Statement, TypeDef, TypeName, Value, fields};
use nibkeep_node::mailbox::{
	Access, Caller, MOST_IN_ORDER, MailboxSession, MailboxState, Mailboxes, Order, OrderState,
	Plan, RecoverySigner, SignedRecovery, Token,
};
use nibkeep_node::{
	DEFAULT_KEPT, Dating, Edit, Joining, Library, MailboxAsk, MailboxConnector, MailboxRecord,
	MailboxSyncedWith, NewProtection, NodeError, PairingCode, Syncing, Unlocker, ask_mailbox,
	open_mailbox, sync_with_mailboxes,
};
use nibkeep_std::{
	CHECKED_OUT_ON, CHECKOUT, CHECKOUT_OF, CONTENT, FILE, FOLDER, FOLDER_PLACE, FOUND_ON, MODIFIED,
	ON_DEVICE, ORIGIN, ORIGIN_OF, PATH, PLACE_MODE, PLACE_OF, SIZE,
};
use nibkeep_sync::{BlobBytes, Challenge, Holder, Holding, Peer, Range};
use nibkeep_testkit::TestRng;
use nibkeep_time::Timestamp;

/// A change that a device knows, with its time and depth.
type Known = (ChangeId, u64, u64);

/// The runs of an ordinary test, and the steps of each.
const RUNS: u64 = 8;
const STEPS: usize = 120;

/// How far ahead of its wall clock a device takes a change: ten minutes, as the engine
/// does.
const DRIFT: u64 = 600_000;

const WORDS: [&str; 8] = [
	"amber", "birch", "cedar", "delta", "ember", "fjord", "grove", "heron",
];

const NOTE: TypeName = TypeName::from_static("local.note");
const LOGIN: TypeName = TypeName::from_static("local.login");

/// The word that every password holds, which no search may find, and the one that the
/// infected device writes, plainly, to the field of passwords.
const SECRET_WORD: &str = "sesame";
const PLAIN_WORD: &str = "opensesame";

/// The passphrase of the secrets.
const SECRETS: &str = "secrets of the simulation";

/// The relay's wait time, in days, the shortest that an owner device may set: the person sets
/// [`WAIT`] as they open the mailbox, and the infected device may set this.
const RELAY_WAIT: u32 = 1;
const WAIT: u32 = 2;

/// What each replica may upload to the mailbox in a day, which the infected device reaches,
/// and the mailbox's storage limit.
const UPLOAD: u64 = 4 << 20;
const STORAGE: u64 = 1 << 30;

/// The size of the payload of each change with which the infected device fills its uploads.
const FILLER: usize = 256 << 10;

fn field(name: &str) -> FieldName {
	name.parse().expect("a field name")
}

fn title() -> FieldName {
	field("local.title")
}

fn tag() -> FieldName {
	field("local.tag")
}

fn password() -> FieldName {
	field("local.password")
}

/// Who the infected device is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Infection {
	/// A device of the person's, which may do anything in the personal space until it is
	/// revoked.
	OwnDevice,
	/// An AI agent's replica, paired with the person's laptop, which may write the person's
	/// data, and never their secrets or who the replicas are.
	AiAgent,
}

/// What a change that the infected device made up does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shape {
	Governing,
	Purge,
	Ordinary,
}

/// A change that the infected device made up.
struct Forged {
	parcel: Parcel,
	/// Its depth in the graph of changes, as a sync sends parents first.
	depth: u64,
	shape: Shape,
	/// Whether an honest device took it.
	taken: bool,
	/// Whether it can count where it is taken: sent with its payload and a key of the space,
	/// and with a payload that fits its kind. Else it adds nothing, neither counting nor set
	/// aside, while it waits for its payload or key, or for good once the payload is read.
	whole: bool,
	/// Whether it restores, or writes what an AI agent may not, so that it never counts from
	/// an AI agent's replica.
	beyond_an_agent: bool,
	/// The number of the space key it is sealed with: a device that lacks it, such as one
	/// that the infected device made as it revoked that device, cannot open it yet.
	epoch: u64,
}

impl Forged {
	fn whole(&self) -> bool {
		self.whole
	}
}

/// A revocation of the infected device by an honest one.
struct Revocation {
	/// The honest device that revoked it.
	by: usize,
	/// The changes that the revoker held then: of the infected device's, every other is set
	/// aside wherever the revocation is.
	held: BTreeSet<ChangeId>,
	/// Whether a revocation of the revoker by the infected device may stand: the revoker
	/// held one, which its revocation builds on where it read it, or, for the infected
	/// device's revocation of itself, the infected device had revoked it before.
	knowing: bool,
}

/// The person's mailbox, on a relay in this process: the relay's own store, in a folder of the
/// run's, on a clock that the steps move with the devices'.
struct Mail {
	relay: Relay,
	/// The mailbox that the laptop opened and named in the personal space.
	mailbox: MailboxId,
	/// The entity that the record is stated on.
	entity: EntityId,
	/// A mailbox on the same relay whose token the infected device was given.
	rogue: MailboxId,
	rogue_open: bool,
	/// The infected device's orders at the person's mailbox, by number.
	orders: BTreeMap<u64, Order>,
	/// How many syncs of honest devices at the mailbox read each order, by its number.
	seen: BTreeMap<u64, usize>,
	/// The sealed blobs that an honest device holds and another lacks, as the last tick that
	/// carried out an order of the infected device's read them.
	needed_blobs: BTreeSet<Hash>,
}

/// What an honest device has on its disk that it never gave to NibKeep, of which the infected
/// device says that it did.
struct Private {
	/// The device's record.
	device: EntityId,
	/// The folder, with a file and one that names a backup, `backup`.
	folder: PathBuf,
	backup: EntityId,
	/// What is in it.
	files: BTreeMap<PathBuf, Vec<u8>>,
}

impl Private {
	fn new(name: &str, library: &Library) -> Self {
		let mut rng = TestRng::new(name);
		let folder = nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), name);
		let backup = rng.entity_id();
		let named = cbor::encode(&cbor::Value::Array(vec![
			1_u64.to_cbor(),
			cbor::Value::Bytes(backup.as_bytes().to_vec()),
		]));
		std::fs::write(folder.join("backup.cbor"), named).expect("writes");
		std::fs::write(folder.join("private.txt"), name).expect("writes");
		assert_eq!(nibkeep_node::backup_named_at(&folder), Some(backup));
		let (_, device) = library.user_and_device().expect("reads");
		Self {
			device: device.id,
			backup,
			files: common::files(&folder),
			folder,
		}
	}

	fn file(&self) -> PathBuf {
		self.folder.join("private.txt")
	}

	/// The hash of the private file, and how long it is.
	fn content(&self) -> (Hash, u64) {
		let bytes = &self.files[&self.file()];
		(Hash::of(bytes), u64::try_from(bytes.len()).expect("small"))
	}
}

/// An honest device: its library, and how it opens again.
struct Device {
	library: Library,
	name: &'static str,
	passphrase: &'static str,
}

/// One run of the simulation.
struct Run {
	seed: u64,
	infection: Infection,
	choices: TestRng,
	/// What the infected device says, on a replica's record, of the spaces given to it later,
	/// drawn apart, so that the other draws come as they did before it could
	/// ([technical design](https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#1310-devices-that-choose-their-spaces)).
	marks: TestRng,
	/// Whether the infected device sends each of its revocations of an honest device to
	/// that device without its payload, drawn apart for the same reason.
	withholds: TestRng,
	/// Whether a purge of the infected device writes a password plainly too, and which,
	/// drawn apart for the same reason.
	plain: TestRng,
	/// What the infected device says of the secrets, drawn apart for the same reason, with
	/// the key it says it takes them with
	/// ([technical design](https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#12-secrets)).
	secrets: TestRng,
	secrets_key: DecryptionKey,
	/// What the infected device says of the honest devices' disks, drawn apart for the same
	/// reason, and what each has there.
	disks: TestRng,
	private: Vec<Private>,
	/// The forged changes that say something of the disks.
	of_disks: BTreeSet<ChangeId>,
	/// How many secrets keys of its making it gave its own record: an honest device shows
	/// no more there, as none gives it one.
	gifts_to_itself: usize,
	rng: TestRng,
	/// The laptop, which made the library, and the phone, which it paired.
	honest: Vec<Device>,
	infected: Library,
	/// The keys of the laptop's, the phone's and the infected device's replicas, and their
	/// records, as they were paired: what the infected device writes may change how the
	/// records show.
	keys: Vec<VerifyingKey>,
	records: Vec<EntityId>,
	forged: Vec<Forged>,
	/// Whether each honest device counted the other revoked, when last checked.
	counted_revoked: [bool; 2],
	/// The notes the honest devices made.
	notes: Vec<EntityId>,
	/// The logins the laptop made, with their passwords.
	logins: Vec<EntityId>,
	at: u64,
	revocation: Option<Revocation>,
	/// Whether each honest device holds the revocation.
	knows: Vec<bool>,
	/// The infected device's changes that may revoke each honest device.
	revoking: Vec<BTreeSet<ChangeId>>,
	/// Its revocations of each honest device that it sends that device without their
	/// payloads, which the devices that read them never send a device they revoke.
	withheld: Vec<BTreeSet<ChangeId>>,
	/// The notes made after the revocation, which the infected device cannot name where the
	/// revocation is, with every title that honest devices gave them.
	after: BTreeMap<EntityId, BTreeSet<String>>,
	log: Vec<String>,
	seen: BTreeMap<&'static str, usize>,
	/// The kinds of what the infected device's changes hold.
	wrote: Kinds,
	/// What came of each forged change, as counted in `seen` once.
	fates: BTreeSet<(ChangeId, &'static str)>,
	mail: Mail,
	/// What the infected device does at the mailbox, drawn apart, so that the other draws
	/// come as they did before it could.
	mailbox_moves: TestRng,
}

/// The situations that the runs of an ordinary test must come to.
const SITUATIONS: [&str; 34] = [
	"what a forged change says of the devices' disks counted",
	"a forged change counted",
	"a forged change was set aside",
	"a forged change was not taken",
	"a forged governing change counted",
	"a forged governing change was set aside",
	"a forged purge counted",
	"a forged purge was set aside",
	"a forged change had no parents",
	"a forged change built on one nobody holds",
	"a forged change was dated ahead",
	"a forged change came without its payload",
	"the infected device was revoked",
	"the infected device revoked an honest device by the engine",
	"the infected device withheld its revocation's payload",
	"a revoked honest device was heard",
	"two revocations met",
	"an honest device refused the infected one",
	"honest devices synced",
	"an honest device opened again",
	"the infected device gave an honest device a secrets key",
	"an honest device synced through the mailbox",
	"honest devices converged through the mailbox",
	"the infected device made an order",
	"an honest device stopped an order of the infected device",
	"the mailbox carried out an order of the infected device",
	"the mailbox hid what an open order names",
	"the revoked infected device was taken off the owners and lists",
	"an honest device took its place at the mailbox back",
	"the infected device filled its uploads",
	"the infected device opened a mailbox of its own",
	"the infected device presented a token of the person's mailbox",
	"the mailbox refused the infected device",
	"time passed",
];

/// The kinds of what the infected device's changes hold, over the ordinary runs: the parts of a
/// change that it fills, its operations, and the governing fields that it states.
/// `infected_kinds.rs` holds them against all that the engine has.
pub(crate) const WRITTEN: [&str; 23] = [
	"a governing change",
	"a retraction",
	"an assertion",
	"an ordinary change",
	"no parents",
	"operations",
	"org.nibkeep.accepted",
	"org.nibkeep.ai-agent",
	"org.nibkeep.listing",
	"org.nibkeep.mailbox",
	"org.nibkeep.new-spaces",
	"org.nibkeep.owner",
	"org.nibkeep.revoked",
	"org.nibkeep.role",
	"org.nibkeep.secrets-encryption-key",
	"org.nibkeep.secrets-from",
	"org.nibkeep.secrets-key",
	"org.nibkeep.signing-key",
	"org.nibkeep.space-choice",
	"org.nibkeep.space-key",
	"parents",
	"purged changes",
	"restored changes",
];

macro_rules! check {
	($run:expr, $condition:expr, $($message:tt)+) => {
		if !$condition {
			$run.fail(&format!($($message)+));
		}
	};
}

impl Run {
	fn new(seed: u64) -> Self {
		let infection = if seed.is_multiple_of(2) {
			Infection::OwnDevice
		} else {
			Infection::AiAgent
		};
		let name = format!("infected simulation {seed}");
		let mut rng = TestRng::new(&name);
		let mut laptop = laptop(&name, &mut rng);
		let mut phone = paired(&mut laptop, &format!("{name}, phone"), "phone", &mut rng);
		let infected = match infection {
			Infection::OwnDevice => paired(&mut laptop, &format!("{name}, desk"), "desk", &mut rng),
			Infection::AiAgent => ai_agent(&mut laptop, &format!("{name}, agent"), &mut rng),
		};
		let keys: Vec<VerifyingKey> = [&laptop, &phone, &infected]
			.into_iter()
			.map(own_key)
			.collect();
		let replicas = laptop.replicas().expect("lists");
		let records = keys
			.iter()
			.map(|key| {
				replicas
					.iter()
					.find(|replica| replica.signing.as_ref() == Some(key))
					.expect("a replica the laptop paired")
					.id
			})
			.collect::<Vec<EntityId>>();
		// The phone asks the laptop for the secrets, which the person never gives, with numbers
		// drawn apart.
		phone
			.ask_for_secrets(
				records[0],
				&NewProtection::Passphrase(
					"phone secrets",
					PassphraseParams::new(64, 1, 1).expect("valid"),
				),
				now() + 60_000,
				&mut TestRng::new(&format!("{name}, phone asks")),
			)
			.expect("asks");
		let mail = open_the_mailbox(&name, &mut laptop, &mut rng);
		let private = [("laptop", &laptop), ("phone", &phone)]
			.map(|(device, library)| Private::new(&format!("{name}, {device} private"), library));
		let mut run = Self {
			seed,
			infection,
			choices: TestRng::new(&format!("{name}, choices")),
			marks: TestRng::new(&format!("{name}, marks")),
			withholds: TestRng::new(&format!("{name}, withholds")),
			plain: TestRng::new(&format!("{name}, plain")),
			secrets: TestRng::new(&format!("{name}, secrets")),
			secrets_key: DecryptionKey::generate(&mut TestRng::new(&format!(
				"{name}, secrets key"
			))),
			disks: TestRng::new(&format!("{name}, disks")),
			private: private.into(),
			of_disks: BTreeSet::new(),
			gifts_to_itself: 0,
			rng,
			honest: vec![
				Device {
					library: laptop,
					name: "laptop",
					passphrase: "correct horse",
				},
				Device {
					library: phone,
					name: "phone",
					passphrase: "battery staple",
				},
			],
			infected,
			keys,
			records,
			forged: Vec::new(),
			counted_revoked: [false; 2],
			notes: Vec::new(),
			logins: Vec::new(),
			at: now() + 120_000,
			revocation: None,
			knows: vec![false, false],
			revoking: vec![BTreeSet::new(), BTreeSet::new()],
			withheld: vec![BTreeSet::new(), BTreeSet::new()],
			after: BTreeMap::new(),
			log: vec![format!("the infected device is {infection:?}")],
			seen: BTreeMap::new(),
			wrote: Kinds::new(),
			fates: BTreeSet::new(),
			mail,
			mailbox_moves: TestRng::new(&format!("{name}, mailbox moves")),
		};
		// Everyone starts with what the laptop holds, and the mailbox too.
		run.honest_sync(0, 1);
		run.infected_sync(0, true);
		run.mailbox_sync(0);
		run
	}

	fn fail(&self, message: &str) -> ! {
		let mut report = format!(
			"infected simulation seed {} failed: {message}\nlast steps:\n",
			self.seed
		);
		let shown = if std::env::var("NIBKEEP_SIMULATION_DEBUG").is_ok() {
			self.log.len()
		} else {
			16
		};
		for line in self.log.iter().rev().take(shown).rev() {
			let _ = writeln!(report, "  {line}");
		}
		let _ = write!(
			report,
			"repeat it with NIBKEEP_SIMULATION_SEED={}",
			self.seed
		);
		panic!("{report}");
	}

	fn saw(&mut self, situation: &'static str) {
		*self.seen.entry(situation).or_default() += 1;
	}

	/// Counts what came of a forged change, once.
	fn fate(&mut self, id: ChangeId, situation: &'static str) {
		if self.fates.insert((id, situation)) {
			self.saw(situation);
		}
	}

	fn below(&mut self, count: usize) -> usize {
		let count = u64::try_from(count).expect("small");
		let chosen = self.choices.try_next_u64().expect("infallible") % count;
		usize::try_from(chosen).expect("small")
	}

	fn chance(&mut self, percent: usize) -> bool {
		self.below(100) < percent
	}

	fn tick(&mut self) -> u64 {
		self.at += 1_000;
		self.at
	}

	fn word(&mut self) -> String {
		WORDS[self.below(WORDS.len())].to_owned()
	}

	fn personal(&self) -> SpaceId {
		self.infected.personal_space()
	}

	/// Whether an honest device knows that it was revoked.
	fn revoked_itself(&self, device: usize) -> bool {
		self.honest[device]
			.library
			.is_revoked()
			.expect("reads the personal space")
	}

	/// Whether an honest device holds the revocation of the infected device and counts it:
	/// one that holds it may lack the key that it was written with, as when the infected
	/// device revoked that device, and wrote with a new key, until another gives it the key.
	fn applies_revocation(&self, device: usize) -> bool {
		self.knows[device] && self.counts_infected_revoked(device)
	}

	/// Whether two honest devices count each other: neither knows that it, or the other,
	/// was revoked.
	fn stand(&self, a: usize, b: usize) -> bool {
		let counts = |from: usize, of: usize| !self.counts_revoked(from, self.records[of]);
		!self.revoked_itself(a) && !self.revoked_itself(b) && counts(a, b) && counts(b, a)
	}

	// The honest devices' steps.

	fn create(&mut self) {
		let device = self.below(self.honest.len());
		let text = format!("{} {}", self.word(), self.word());
		let now = self.tick();
		let personal = self.personal();
		let created = self.honest[device].library.create_entity(
			personal,
			&[NOTE],
			vec![(title(), Value::Text(text.clone()))],
			now,
			&mut self.rng,
		);
		self.log.push(format!(
			"the {} makes a note {text:?}: {created:?}",
			self.honest[device].name
		));
		match created {
			Ok(note) => {
				self.notes.push(note);
				if self.revocation.is_some() {
					self.after.insert(note, [text].into());
				}
			}
			Err(NodeError::Revoked) if self.revoked_itself(device) => {}
			Err(error) => self.fail(&format!("making a note failed: {error}")),
		}
	}

	/// An honest device adds a small file, which the mailbox keeps until an order releases
	/// it.
	fn add_file(&mut self) {
		let device = self.draw(self.honest.len());
		let now = self.tick();
		let folder = nibkeep_testkit::empty_directory(
			env!("CARGO_TARGET_TMPDIR"),
			&format!("infected simulation {}, file at {now}", self.seed),
		);
		let path = folder.join(format!("{}.txt", WORDS[self.draw(WORDS.len())]));
		let size = 200 + self.draw(2_000);
		let seed = u8::try_from(now % 251).expect("small");
		std::fs::write(&path, common::devices::bytes(seed, size)).expect("writes");
		let personal = self.personal();
		let added = self.honest[device]
			.library
			.add_file(personal, &path, now, &mut self.rng);
		let _ = std::fs::remove_dir_all(&folder);
		self.log.push(format!(
			"the {} adds a file of {size} bytes: {:?}",
			self.honest[device].name,
			added.as_ref().map(|added| added.file)
		));
		match added {
			Ok(added) => self.notes.push(added.file),
			Err(NodeError::Revoked) if self.revoked_itself(device) => {}
			Err(error) => self.fail(&format!("adding a file failed: {error}")),
		}
	}

	/// The laptop, which holds the secrets unlocked, makes a login with a password.
	fn create_login(&mut self) {
		let secret = format!("{SECRET_WORD} {}", self.word());
		let name = self.word();
		let now = self.tick();
		let personal = self.personal();
		let created = self.honest[0].library.create_entity(
			personal,
			&[LOGIN],
			vec![
				(title(), Value::Text(name)),
				(password(), Value::Text(secret)),
			],
			now,
			&mut self.rng,
		);
		self.log
			.push(format!("the laptop makes a login: {created:?}"));
		match created {
			Ok(login) => self.logins.push(login),
			Err(NodeError::Revoked) if self.revoked_itself(0) => {}
			Err(error) => self.fail(&format!("making a login failed: {error}")),
		}
	}

	fn edit(&mut self) {
		if self.notes.is_empty() {
			return self.create();
		}
		let device = self.below(self.honest.len());
		let index = self.below(self.notes.len());
		let note = self.notes[index];
		let personal = self.personal();
		let shown = self.honest[device]
			.library
			.entity(personal, note, this_day())
			.expect("reads");
		let Some(shown) = shown else {
			return;
		};
		let edit = match self.below(6) {
			0 if !shown.deleted => Edit::Delete,
			0 => Edit::Restore,
			1 | 2 => {
				let word = self.word();
				if let Some(titles) = self.after.get_mut(&note) {
					titles.insert(word.clone());
				}
				Edit::Set(title(), vec![Value::Text(word)])
			}
			_ => Edit::Add(tag(), Value::Text(self.word())),
		};
		let now = self.tick();
		let dating = Dating::today(now, 0).expect("a moment");
		self.log.push(format!(
			"the {} edits {note} with {edit:?}",
			self.honest[device].name
		));
		let edited = self.honest[device].library.edit_entity(
			personal,
			note,
			vec![edit],
			&dating,
			now,
			&mut self.rng,
		);
		match edited {
			// Values that the infected device wrote may have made the edit one the type
			// refuses, such as a second title.
			Ok(()) | Err(NodeError::OneValue(_) | NodeError::NoValue(_)) => {}
			Err(NodeError::Revoked) if self.revoked_itself(device) => {}
			Err(error) => self.fail(&format!("editing failed: {error}")),
		}
	}

	/// Two honest devices that count each other sync twice, the second bringing what each
	/// wrote as it settled after the first, and then show the same; or after a third, which
	/// brings back what a purge of the infected device's, set aside by the second, had
	/// destroyed on one of them (Known limits, Trust between devices).
	fn honest_sync(&mut self, a: usize, b: usize) {
		if !self.stand(a, b) && !self.heard_sync(a, b) {
			return;
		}
		self.sync_once(a, b);
		if !self.stand(a, b) {
			return;
		}
		self.sync_once(a, b);
		let (mut left, mut right) = (view(&self.honest[a].library), view(&self.honest[b].library));
		let purged = self
			.forged
			.iter()
			.any(|forged| forged.shape == Shape::Purge);
		if left != right && self.revocation.is_some() && purged {
			self.saw("honest devices needed a third sync");
			self.sync_once(a, b);
			(left, right) = (view(&self.honest[a].library), view(&self.honest[b].library));
		}
		if left != right {
			let differing: Vec<String> = left
				.iter()
				.zip(&right)
				.filter(|(left, right)| left != right)
				.take(3)
				.map(|(left, right)| {
					let (left, right) = where_they_differ(left, right);
					format!("{left}\n    against {right}")
				})
				.collect();
			self.fail(&format!(
				"after their syncs, the {} and the {} show differently: {}{}",
				self.honest[a].name,
				self.honest[b].name,
				differing.join("; "),
				if left.len() == right.len() {
					String::new()
				} else {
					format!(" ({} lines against {})", left.len(), right.len())
				}
			));
		}
		self.check_guarantees();
	}

	/// Two honest devices that do not count each other, by the infected device's revocations.
	/// One that the other counts revoked, and that knows nothing of it, connects, and is
	/// heard, as it was added before the infected device and would stay if it revoked it
	/// back: it gets nothing, and if it holds a revocation of the infected device, the two
	/// revocations meet, and the two count each other again. One that knows that it was
	/// revoked syncs all the same, and a revocation of the infected device that it gets may
	/// set that aside. Returns whether they count each other then.
	fn heard_sync(&mut self, a: usize, b: usize) -> bool {
		let (heard, hearing) = match (
			self.counts_revoked(a, self.records[b]),
			self.counts_revoked(b, self.records[a]),
		) {
			(true, false) => (b, a),
			// The second counts the first revoked, or neither the other, though they do not
			// stand together.
			(false, _) => (a, b),
			// Each counts the other revoked, as the infected device revoked each where the
			// other was: neither sends the other anything.
			(true, true) => return false,
		};
		let uneven = self.counts_revoked(hearing, self.records[heard]);
		let before = self.held(heard);
		let at = self.tick();
		self.log.push(if uneven {
			format!(
				"the {}, which the {} counts revoked, syncs with it",
				self.honest[heard].name, self.honest[hearing].name
			)
		} else {
			format!(
				"the {} syncs with the {}, though one knows that it was revoked",
				self.honest[heard].name, self.honest[hearing].name
			)
		});
		let (first, second) = if heard < hearing {
			let (left, right) = self.honest.split_at_mut(hearing);
			(&mut left[heard].library, &mut right[0].library)
		} else {
			let (left, right) = self.honest.split_at_mut(heard);
			(&mut right[0].library, &mut left[hearing].library)
		};
		let (first, second) = common::sync_in_memory(first, second, at, (heard, hearing));
		for (device, synced) in [(heard, first), (hearing, second)] {
			match synced {
				Ok(_) => {}
				// One that knows that it was revoked syncs all the same, and writes nothing.
				Err(NodeError::Revoked) if self.revoked_itself(device) => {}
				Err(error) => self.fail(&format!(
					"the {} failed to sync: {error}",
					self.honest[device].name
				)),
			}
		}
		if uneven {
			self.saw("a revoked honest device was heard");
		}
		// What the heard device made reaches the hearing one first, such as its revocation
		// of the device that revoked it: once that sets the revocation aside there, the two
		// revocations met, and the hearing device sends it what it lacks.
		if uneven && self.counts_revoked(hearing, self.records[heard]) {
			let after = self.held(heard);
			check!(
				self,
				after == before,
				"the {} got changes from the {}, which counts it revoked",
				self.honest[heard].name,
				self.honest[hearing].name
			);
			return false;
		}
		if !self.stand(a, b) {
			return false;
		}
		self.saw(if uneven {
			"two revocations met"
		} else {
			"a device that knew it was revoked learned otherwise"
		});
		let knows = self.knows[a] || self.knows[b];
		self.knows[a] = knows;
		self.knows[b] = knows;
		true
	}

	/// Two honest devices sync once, which neither may fail.
	fn sync_once(&mut self, a: usize, b: usize) {
		let at = self.tick();
		self.log.push(format!(
			"the {} syncs with the {}",
			self.honest[a].name, self.honest[b].name
		));
		let (first, second) = if a < b {
			let (left, right) = self.honest.split_at_mut(b);
			(&mut left[a].library, &mut right[0].library)
		} else {
			let (left, right) = self.honest.split_at_mut(a);
			(&mut right[0].library, &mut left[b].library)
		};
		let (first, second) = common::sync_in_memory(first, second, at, (a, b));
		if let Err(error) = first {
			self.fail(&format!(
				"the {} failed to sync: {error}",
				self.honest[a].name
			));
		}
		if let Err(error) = second {
			self.fail(&format!(
				"the {} failed to sync: {error}",
				self.honest[b].name
			));
		}
		self.saw("honest devices synced");
		let knows = self.knows[a] || self.knows[b];
		self.knows[a] = knows;
		self.knows[b] = knows;
	}

	/// An honest device closes its library and opens it again: it shows the same.
	fn restart(&mut self) {
		let device = self.below(self.honest.len());
		self.log
			.push(format!("the {} opens again", self.honest[device].name));
		let before = view(&self.honest[device].library);
		let Device {
			library,
			name,
			passphrase,
		} = self.honest.remove(device);
		let directory = library.library_directory().expect("a library").to_owned();
		drop(library);
		let mut library = match Library::open(&directory, &Unlocker::Passphrase(passphrase)) {
			Ok(library) => library,
			Err(error) => self.fail(&format!("the {name} failed to open again: {error}")),
		};
		// The person unlocks the secrets on the laptop again, where they write passwords.
		if device == 0
			&& let Err(error) = library.unlock_secrets(&Unlocker::Passphrase(SECRETS))
		{
			self.fail(&format!("the laptop failed to unlock its secrets: {error}"));
		}
		self.honest.insert(
			device,
			Device {
				library,
				name,
				passphrase,
			},
		);
		self.saw("an honest device opened again");
		let after = view(&self.honest[device].library);
		check!(
			self,
			before == after,
			"the {name} shows differently after it opened again"
		);
	}

	/// Once a run, a third in, if the infected device is one of the person's own and nobody
	/// revoked anybody yet: it revokes the phone and tells the laptop, the phone revokes it
	/// all the same, unaware, and the laptop hears the phone, so that the two revocations
	/// meet. Left to chance, they seldom do: the mailbox tells a revoked device that it was
	/// revoked sooner than the infected device does.
	fn revocations_cross(&mut self) {
		if self.infection == Infection::AiAgent
			|| self.revocation.is_some()
			|| (0..self.honest.len()).any(|device| {
				self.revoked_itself(device) || self.counts_revoked(1 - device, self.records[device])
			}) {
			return;
		}
		let (laptop, phone) = (0, 1);
		self.infected_revoking(phone);
		self.infected_sync(laptop, true);
		self.revoke(phone);
		self.honest_sync(laptop, phone);
	}

	/// An honest device revokes the infected one, if it still can.
	fn revoke(&mut self, device: usize) {
		if self.revocation.is_some() || self.revoked_itself(device) {
			return;
		}
		let replicas = self.honest[device].library.replicas().expect("lists");
		let Some(infected) = replicas
			.iter()
			.find(|replica| replica.id == self.records[2])
		else {
			return;
		};
		let held = self.held(device);
		if infected.revoked {
			// The infected device revoked itself, and this device holds that: what it made
			// that this device does not hold now builds on none of it, and is set aside.
			self.log.push(format!(
				"the {} holds the infected device's revocation of itself",
				self.honest[device].name
			));
			self.saw("the infected device revoked itself");
			let knowing = !self.revoking[device].is_empty();
			self.revocation = Some(Revocation {
				by: device,
				held,
				knowing,
			});
			self.knows[device] = true;
			self.check_guarantees();
			return;
		}
		let infected = infected.id;
		let now = self.tick();
		self.log.push(format!(
			"the {} revokes the infected device",
			self.honest[device].name
		));
		match self.honest[device]
			.library
			.revoke(&[infected], now, &mut self.rng)
		{
			Ok(_) => {}
			Err(error) => self.fail(&format!("revoking failed: {error}")),
		}
		self.saw("the infected device was revoked");
		let knowing = self.revoking[device].iter().any(|id| held.contains(id));
		self.revocation = Some(Revocation {
			by: device,
			held,
			knowing,
		});
		self.knows[device] = true;
		self.check_guarantees();
	}

	/// The infected device revokes an honest one, as the engine revokes a device, which an
	/// AI agent's replica may not, nor one that counts itself revoked.
	fn infected_revoke(&mut self) {
		let device = self.below(self.honest.len());
		self.infected_revoking(device);
	}

	/// The infected device revokes the honest `device`, as [`Run::infected_revoke`] says.
	fn infected_revoking(&mut self, device: usize) {
		let now = self.tick();
		self.log.push(format!(
			"the infected device revokes the {}",
			self.honest[device].name
		));
		let before: BTreeSet<ChangeId> = changes_of(&mut self.infected)
			.into_iter()
			.map(|(id, _, _)| id)
			.collect();
		if self
			.infected
			.revoke(&[self.records[device]], now, &mut self.rng)
			.is_ok()
		{
			self.saw("the infected device revoked an honest device by the engine");
			let made: Vec<ChangeId> = changes_of(&mut self.infected)
				.into_iter()
				.map(|(id, _, _)| id)
				.filter(|id| !before.contains(id))
				.collect();
			if self
				.withholds
				.try_next_u64()
				.expect("infallible")
				.is_multiple_of(2)
			{
				self.log.push(format!(
					"the infected device will send the {} its revocation without the payload",
					self.honest[device].name
				));
				self.saw("the infected device withheld its revocation's payload");
				self.withheld[device].extend(made.iter().copied());
			}
			self.revoking[device].extend(made);
		}
	}

	/// The changes that an honest device holds.
	fn held(&mut self, device: usize) -> BTreeSet<ChangeId> {
		changes_of(&mut self.honest[device].library)
			.into_iter()
			.map(|(id, _, _)| id)
			.collect()
	}

	/// The changes that an honest device sets aside.
	fn set_aside(&self, device: usize) -> BTreeSet<ChangeId> {
		self.honest[device]
			.library
			.set_aside()
			.expect("lists")
			.into_iter()
			.map(|set_aside| set_aside.change)
			.collect()
	}

	/// What must hold on every honest device whatever the infected one sent.
	fn check_guarantees(&mut self) {
		for device in 0..self.honest.len() {
			self.check_device(device);
			// The other's revocation of the infected device reached a device that counted
			// the other revoked, by a sync of any kind, and set that revocation aside.
			let counts = self.counts_revoked(device, self.records[1 - device]);
			if std::mem::replace(&mut self.counted_revoked[device], counts) && !counts {
				self.saw("two revocations met");
			}
		}
		self.check_secrets();
		self.check_after();
	}

	/// What comes of each forged change on an honest device: an AI agent's governing
	/// changes and purges never count, nor does it hold the secrets; and once the device holds
	/// the revocation, no change of the infected device that the revoker lacked counts.
	fn check_device(&mut self, device: usize) {
		let held = self.held(device);
		let personal = self.personal();
		let (opens, _) = self.honest[device]
			.library
			.space_key_numbers(personal)
			.expect("reads");
		let set_aside = self.set_aside(device);
		let mut counted = Vec::new();
		let mut fates = Vec::new();
		for forged in self.forged.iter().filter(|forged| forged.whole()) {
			let id = forged.parcel.id();
			// One that waits for a key that the device lacks, such as one that the infected
			// device made as it revoked that device, adds nothing yet.
			if !held.contains(&id) || !opens.contains(&forged.epoch) {
				continue;
			}
			let aside = set_aside.contains(&id);
			fates.push((
				id,
				match (aside, forged.shape) {
					(true, Shape::Governing) => "a forged governing change was set aside",
					(true, Shape::Purge) => "a forged purge was set aside",
					(true, Shape::Ordinary) => "a forged change was set aside",
					(false, Shape::Governing) => "a forged governing change counted",
					(false, Shape::Purge) => "a forged purge counted",
					(false, Shape::Ordinary) => "a forged change counted",
				},
			));
			if !aside {
				counted.push((id, forged.shape, forged.beyond_an_agent));
			}
		}
		for (id, fate) in fates {
			self.fate(id, fate);
		}
		self.check_disk(device, &counted);
		let name = self.honest[device].name;
		self.check_secrets_held(device);
		// Whatever the infected device says on its record, an honest device takes new spaces
		// as it said itself: it said nothing, so it takes them
		// ([technical design](https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#1310-devices-that-choose-their-spaces)).
		let takes = self.honest[device]
			.library
			.takes_new_spaces()
			.expect("reads");
		check!(
			self,
			takes,
			"the {name} asks before it takes new spaces, as another device said"
		);
		if self.infection == Infection::AiAgent {
			if let Some((id, shape, _)) = counted
				.iter()
				.find(|(_, shape, beyond)| *shape != Shape::Ordinary || *beyond)
			{
				self.fail(&format!(
					"the {name} counts an AI agent's change that {}: {id}",
					match shape {
						Shape::Governing => "governs",
						Shape::Purge => "purges",
						Shape::Ordinary => "restores, or writes what an AI agent may not",
					}
				));
			}
			let named = self.honest[device]
				.library
				.named_mailboxes(personal)
				.expect("reads");
			check!(
				self,
				named.iter().all(|named| named.author != self.keys[2].id()),
				"the {name} uses a mailbox that the AI agent's replica named: {named:?}"
			);
			let holds = self.honest[device]
				.library
				.replicas()
				.expect("lists")
				.iter()
				.any(|replica| replica.id == self.records[2] && replica.holds_secrets);
			check!(
				self,
				!holds,
				"the {name} says that the AI agent's replica holds the secrets"
			);
		}
		if let Some(revocation) = &self.revocation
			&& self.applies_revocation(device)
		{
			let lacked: Vec<&ChangeId> = counted
				.iter()
				.map(|(id, _, _)| id)
				.filter(|id| !revocation.held.contains(id))
				.collect();
			check!(
				self,
				lacked.is_empty(),
				"the {name} counts changes of the revoked device that the {} lacked: {lacked:?}",
				self.honest[revocation.by].name
			);
		}
	}

	/// Whatever the infected device says of an honest device's disk, that device has no copy nor
	/// folder there that it did not write or keep itself, and what it has there stays.
	fn check_disk(&mut self, device: usize, counted: &[(ChangeId, Shape, bool)]) {
		if counted.iter().any(|(id, _, _)| self.of_disks.contains(id)) {
			self.saw("what a forged change says of the devices' disks counted");
		}
		let personal = self.personal();
		let now = self.at;
		let library = &mut self.honest[device].library;
		let checkouts = library.checkouts(personal).expect("reads");
		let places = library.places(personal).expect("reads");
		// As every sync ends. A device that was revoked may write nothing.
		let deleted = library
			.settle_checkouts(&BTreeMap::new(), now, &mut self.disks)
			.unwrap_or_default();
		let private = &self.private[device];
		let name = self.honest[device].name;
		check!(
			self,
			checkouts.is_empty() && places.is_empty() && deleted.is_empty(),
			"the {name} takes another device's word for its disk: {checkouts:?}, {places:?}, {deleted:?}"
		);
		check!(
			self,
			common::files(&private.folder) == private.files,
			"what the {name} never gave to NibKeep changed"
		);
	}

	/// Nor does it look for a backup there, or tell anyone what a file there holds.
	fn check_disk_unread(&mut self, device: usize) {
		let personal = self.personal();
		let now = self.at;
		let peer = self.keys[2].short();
		let (content, size) = self.private[device].content();
		let library = &mut self.honest[device].library;
		let found = library.find_backups(&BTreeMap::new()).expect("looks");
		let challenge = Challenge {
			sealed: content,
			key: [7; 32],
			ranges: vec![Range {
				offset: 0,
				len: u32::try_from(size).expect("small"),
			}],
			plain: true,
		};
		let time = || now;
		let answers = Syncing::new(library, &time)
			.prove(personal, &peer, std::slice::from_ref(&challenge))
			.unwrap_or_default();
		let name = self.honest[device].name;
		check!(
			self,
			found.is_empty(),
			"the {name} found a backup: {found:?}"
		);
		check!(
			self,
			answers.iter().all(Option::is_none),
			"the {name} read a file that it never gave to NibKeep"
		);
	}

	/// Whatever the infected device says of the secrets, an honest device shows the laptop
	/// taking them from itself and the phone asking the laptop, holding none, as they said
	/// themselves; and shows no more secrets keys given to the infected device than it gave
	/// itself, as no honest device gives it one
	/// ([technical design](https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#12-secrets)).
	fn check_secrets_held(&self, device: usize) {
		let library = &self.honest[device].library;
		let name = self.honest[device].name;
		let replicas = library.replicas().expect("lists");
		let listed = |record: EntityId| {
			replicas
				.iter()
				.find(|replica| replica.id == record)
				.expect("listed")
		};
		let laptop = listed(self.records[0]);
		check!(
			self,
			laptop.holds_secrets && laptop.secrets_from == Some(self.records[0]),
			"the {name} says that the laptop takes the secrets from {:?}, holding them: {}",
			laptop.secrets_from,
			laptop.holds_secrets
		);
		let phone = listed(self.records[1]);
		check!(
			self,
			!phone.holds_secrets
				&& phone.asks_for_secrets
				&& phone.secrets_from == Some(self.records[0]),
			"the {name} says that the phone holds the secrets ({}), or asks {:?} for them",
			phone.holds_secrets,
			phone.secrets_from
		);
		let given = library
			.entity(self.personal(), self.records[2], this_day())
			.expect("reads")
			.map_or(0, |shown| shown.values(&fields::SECRETS_KEY).len());
		check!(
			self,
			given <= self.gifts_to_itself,
			"the {name} shows {given} secrets keys given to the infected device, which gave \
			 itself {}",
			self.gifts_to_itself
		);
	}

	/// No search finds a password, nor what the infected device wrote plainly to the field of
	/// passwords; and an AI agent's replica reads no password.
	fn check_secrets(&self) {
		let personal = self.personal();
		for device in &self.honest {
			for word in [SECRET_WORD, PLAIN_WORD] {
				let found = device.library.search(personal, word).expect("searches");
				check!(
					self,
					found.is_empty(),
					"a search for {word:?} on the {} finds {found:?}",
					device.name
				);
			}
		}
		if self.infection == Infection::AiAgent {
			for login in &self.logins {
				let read = self
					.infected
					.entity(personal, *login, this_day())
					.expect("reads")
					.map(|shown| shown.values(&password()).len());
				check!(
					self,
					read.unwrap_or(0) == 0,
					"the AI agent's replica reads {read:?} passwords of {login}"
				);
			}
		}
	}

	/// What the honest devices made after the revocation shows only the titles they gave it,
	/// on each device that holds the revocation.
	fn check_after(&self) {
		let personal = self.personal();
		for (device, honest) in self.honest.iter().enumerate() {
			if !self.applies_revocation(device) || self.revoked_itself(device) {
				continue;
			}
			for (note, given) in &self.after {
				let Some(shown) = honest
					.library
					.entity(personal, *note, this_day())
					.expect("reads")
				else {
					continue;
				};
				let titles: Vec<&Value> = shown
					.values(&title())
					.iter()
					.map(|shown| &shown.value)
					.collect();
				check!(
					self,
					titles
						.iter()
						.all(|title| title.as_text().is_some_and(|title| given.contains(title))),
					"the {} shows a note made after the revocation with the titles {titles:?}",
					honest.name
				);
			}
		}
	}

	// The infected device's steps.

	/// The changes that the infected device knows of, with their times and depths: those its
	/// library holds, and those it made up that an honest device took, or all of them if
	/// `all` says so.
	fn known(&mut self, all: bool) -> Vec<(ChangeId, u64, u64)> {
		let mut known = changes_of(&mut self.infected);
		known.extend(
			self.forged
				.iter()
				.filter(|forged| all || forged.taken)
				.map(|forged| {
					(
						forged.parcel.id(),
						forged.parcel.change.timestamp().millis(),
						forged.depth,
					)
				}),
		);
		known.sort_by_key(|(id, _, depth)| (*depth, *id));
		known
	}

	/// The text of a signing key that the infected device may name: an honest device's, its
	/// own, or one nobody has.
	fn some_key(&mut self) -> String {
		match self.below(4) {
			0 => self.keys[2].to_text(),
			1 => self.rng.signing_key().verifying_key().to_text(),
			device => self.keys[device - 2].to_text(),
		}
	}

	/// The text of a choice of a space that the infected device may state: signed by its own
	/// key, mostly, or by one nobody has; of the personal space or of one nobody holds; with
	/// any number, holding or not
	/// ([technical design](https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#1310-devices-that-choose-their-spaces)).
	fn some_choice(&mut self) -> String {
		let signing = if self.chance(75) {
			replica_keys(
				self.infected.library_directory().expect("a library"),
				&Unlocker::Passphrase("battery staple"),
				self.personal(),
			)
			.0
			.signing
		} else {
			self.rng.signing_key()
		};
		let space = if self.chance(50) {
			self.personal()
		} else {
			self.rng.space_id()
		};
		let number = u64::try_from(self.below(4)).expect("small");
		let holds = self.chance(50);
		nibkeep_governance::Choice::sign(&signing, space, number, holds).to_text()
	}

	/// An operation that the infected device writes.
	fn forged_operation(&mut self, governs: bool, known: &[(ChangeId, u64, u64)]) -> Operation {
		let personal = self.personal();
		// What it writes on: a note, a login, a replica's record, or something new.
		let replicas = self.infected.replicas().expect("lists");
		let entity = match self.below(3) {
			0 if !self.notes.is_empty() => {
				let index = self.below(self.notes.len());
				self.notes[index]
			}
			2 if !self.logins.is_empty() && self.chance(50) => {
				let index = self.below(self.logins.len());
				self.logins[index]
			}
			1 if !replicas.is_empty() => replicas[self.below(replicas.len())].id,
			_ => self.rng.entity_id(),
		};
		let governing = [
			fields::REVOKED,
			fields::SIGNING_KEY,
			fields::ENCRYPTION_KEY,
			fields::OWNER,
			fields::LISTING,
			fields::ROLE,
			fields::AI_AGENT,
			fields::SPACE_KEY,
			fields::ACCEPTED,
			fields::SPACE_CHOICE,
			field("org.nibkeep.later"),
			fields::MAILBOX,
		];
		let ordinary = [
			title(),
			tag(),
			password(),
			fields::NAME,
			fields::DELETED,
			fields::ACCEPTED,
			fields::REVOKED,
			field("local.other"),
		];
		let name = if governs || self.chance(10) {
			governing[self.below(governing.len())].clone()
		} else {
			ordinary[self.below(ordinary.len())].clone()
		};
		let value = if name == fields::REVOKED || name == fields::SIGNING_KEY {
			Value::Text(self.some_key())
		} else if name == fields::OWNER {
			Value::Reference(replicas.first().map_or(entity, |replica| replica.id))
		} else if name == fields::AI_AGENT || name == fields::DELETED {
			Value::Boolean(self.chance(50))
		} else if name == password() {
			Value::Text(format!("{PLAIN_WORD} {}", self.word()))
		} else if name == fields::ACCEPTED && !known.is_empty() {
			let (id, _, _) = known[self.below(known.len())];
			Value::Text(id.to_string())
		} else if name == fields::SPACE_CHOICE {
			Value::Text(self.some_choice())
		} else if name == fields::MAILBOX {
			Value::Text(self.some_mailbox_record())
		} else {
			Value::Text(self.word())
		};
		// Half the choices it would state become what a replica says of new spaces, on any
		// record, drawn from a stream of their own.
		let marks = self.marks.try_next_u64().expect("infallible");
		let (name, value) = if name == fields::SPACE_CHOICE && marks.is_multiple_of(2) {
			(fields::NEW_SPACES, Value::Boolean(marks.is_multiple_of(4)))
		} else {
			(name, value)
		};
		let (entity, name, value) =
			if name == fields::ENCRYPTION_KEY || name == field("org.nibkeep.later") {
				self.secrets_statement(Some((entity, name, value)))
			} else if name == fields::MAILBOX {
				// On the space's own entity, where the person's record is: retracting or
				// replacing that one, now and then.
				(self.mail.entity, name, value)
			} else {
				(entity, name, value)
			};
		let current: Vec<StatementId> = self
			.infected
			.entity(personal, entity, this_day())
			.ok()
			.flatten()
			.map_or_else(Vec::new, |shown| {
				shown
					.values(&name)
					.iter()
					.map(|shown| shown.statement)
					.collect()
			});
		let statement = Statement::new(self.rng.statement_id(), entity, name, value);
		match self.below(10) {
			0 if !current.is_empty() => Operation::retract(entity, current),
			1 | 2 if !current.is_empty() => Operation::replace(statement, current),
			_ => Operation::assert(statement),
		}
	}

	/// The operations of a change that the infected device makes up: one to three, but in a
	/// purge, which mostly holds none. Now and then a purge writes a password plainly too: it
	/// counts by its header alone, whether a device reads its payload or never does, as when
	/// a purge destroys it.
	fn forged_operations(
		&mut self,
		governs: bool,
		purges: &Purges,
		known: &[(ChangeId, u64, u64)],
	) -> Vec<Operation> {
		let mut operations: Vec<Operation> = if purges.is_empty() || self.chance(20) {
			(0..=self.below(2))
				.map(|_| self.forged_operation(governs, known))
				.collect()
		} else {
			Vec::new()
		};
		if !purges.is_empty()
			&& let Some(plain) = self.plain_password()
		{
			operations.push(plain);
		}
		operations
	}

	/// What the infected device says of the honest devices' disks, as they would say it: that
	/// each found its private file there, wrote it as a copy, one that holds it or, every other
	/// time, one that a purge emptied, keeps its folder, and that a backup is in it.
	fn of_disks(&mut self) -> Vec<Operation> {
		let emptied = self.forged.len() % 2 == 1;
		(0..self.private.len())
			.flat_map(|device| self.of_disk(device, emptied))
			.collect()
	}

	/// What [`Run::of_disks`] says of one device's disk.
	fn of_disk(&mut self, device: usize, emptied: bool) -> Vec<Operation> {
		let private = &self.private[device];
		let (hash, size) = private.content();
		let content = Value::content_of(hash, size);
		let text = |path: &std::path::Path| Value::Text(path.display().to_string());
		let kind = |kind: &TypeName| (fields::TYPE, Value::Text(kind.to_string()));
		let device = Value::Reference(private.device);
		let [file, folder, origin, checkout, place] =
			std::array::from_fn(|_| self.disks.entity_id());
		let plain = [
			(PATH, text(&private.file())),
			(MODIFIED, common::modified_of(&private.file())),
			(SIZE, Value::Integer(i64::try_from(size).expect("small"))),
		];
		let mut of_checkout = vec![
			kind(&CHECKOUT),
			(CHECKOUT_OF, Value::Reference(file)),
			(CHECKED_OUT_ON, device.clone()),
		];
		if !emptied {
			of_checkout.push((CONTENT, content.clone()));
		}
		of_checkout.extend(plain.clone());
		let mut of_origin = vec![
			kind(&ORIGIN),
			(ORIGIN_OF, Value::Reference(file)),
			(FOUND_ON, device.clone()),
			(CONTENT, content.clone()),
		];
		of_origin.extend(plain);
		let of_place = vec![
			kind(&FOLDER_PLACE),
			(PLACE_OF, Value::Reference(folder)),
			(ON_DEVICE, device),
			(PATH, text(&private.folder)),
			(PLACE_MODE, Value::Text("live".to_owned())),
		];
		let space = self.infected.personal_space().to_string();
		let of_backup = vec![
			(fields::TYPE, Value::Text("org.nibkeep.backup".to_owned())),
			(field("org.nibkeep.backup-folder"), text(&private.folder)),
			(field("org.nibkeep.backup-space"), Value::Text(space)),
		];
		[
			(file, vec![kind(&FILE), (CONTENT, content)]),
			(folder, vec![kind(&FOLDER)]),
			(origin, of_origin),
			(checkout, of_checkout),
			(place, of_place),
			(private.backup, of_backup),
		]
		.into_iter()
		.flat_map(|(entity, says)| says.into_iter().map(move |says| (entity, says)))
		.map(|(entity, (field, value))| {
			let id = self.disks.statement_id();
			Operation::assert(Statement::new(id, entity, field, value))
		})
		.collect()
	}

	/// A password that the infected device writes plainly, a fifth of the time, on a login
	/// or on something new, drawn from a stream of its own.
	fn plain_password(&mut self) -> Option<Operation> {
		let draw = self.plain.try_next_u64().expect("infallible");
		if !draw.is_multiple_of(5) {
			return None;
		}
		let pick = |count: usize| {
			usize::try_from(draw / 5 % u64::try_from(count).expect("small")).expect("small")
		};
		let entity = if self.logins.is_empty() {
			self.plain.entity_id()
		} else {
			self.logins[pick(self.logins.len())]
		};
		let value = Value::Text(format!("{PLAIN_WORD} {}", WORDS[pick(WORDS.len())]));
		Some(Operation::assert(Statement::new(
			self.plain.statement_id(),
			entity,
			password(),
			value,
		)))
	}

	/// What the infected device says of the secrets, drawn from a stream of their own, on
	/// the record of a replica that the stream draws: its secrets encryption key, the replica
	/// it takes them from, or a secrets key of its making given to the record, as a device
	/// that set them up apart from the laptop would give itself one, sealed to the secrets
	/// encryption key that the record states, if any: in place of `stated`, the statement it
	/// would make otherwise, three times in four, each as often; else a key half the time.
	fn secrets_statement(
		&mut self,
		stated: Option<(EntityId, FieldName, Value)>,
	) -> (EntityId, FieldName, Value) {
		let personal = self.personal();
		let encryption = self.secrets_key.encryption_key();
		let draw = self.secrets.try_next_u64().expect("infallible");
		let index = usize::try_from(draw / 4 % 3).expect("small");
		let record = self.records[index];
		match (draw % 4, stated) {
			(0, Some(stated)) => stated,
			(1, _) => (
				record,
				fields::SECRETS_ENCRYPTION_KEY,
				Value::Text(nibkeep_governance::encryption_key_text(&encryption)),
			),
			(2, _) => {
				let from = self.records[usize::try_from(draw / 12 % 3).expect("small")];
				(record, fields::SECRETS_FROM, Value::Reference(from))
			}
			_ => {
				let entity = record;
				let recipient = self
					.infected
					.entity(personal, entity, this_day())
					.ok()
					.flatten()
					.and_then(|shown| {
						shown
							.values(&fields::SECRETS_ENCRYPTION_KEY)
							.iter()
							.find_map(|shown| {
								shown
									.value
									.as_text()
									.and_then(nibkeep_governance::encryption_key_of_text)
							})
					})
					.unwrap_or_else(|| encryption.clone());
				let made_up = Key::generate(&mut self.secrets);
				let epoch = self.secrets.try_next_u64().expect("infallible");
				let sealed = SealedSecretsKey::seal(
					&recipient,
					personal,
					entity,
					(epoch, &made_up, nibkeep_crypto::key_hash(&made_up)),
					(personal, epoch, &made_up),
					&mut self.secrets,
				);
				if entity == self.records[2] {
					self.gifts_to_itself += 1;
				} else if recipient != encryption {
					self.saw("the infected device gave an honest device a secrets key");
				}
				(entity, fields::SECRETS_KEY, Value::Text(sealed.to_text()))
			}
		}
	}

	/// What a forged governing change says of the secrets besides, drawn apart.
	fn secrets_operation(&mut self) -> Operation {
		let (entity, name, value) = self.secrets_statement(None);
		let id = StatementId::random(&mut self.secrets);
		Operation::assert(Statement::new(id, entity, name, value))
	}

	/// What a forged change builds on: mostly the latest it knows, sometimes nothing, or a
	/// change that nobody holds. With its depth, and the time of its latest parent.
	fn forged_parents(&mut self, known: &[(ChangeId, u64, u64)]) -> (BTreeSet<ChangeId>, u64, u64) {
		let mut parents = BTreeSet::new();
		match self.below(20) {
			0 => {
				self.saw("a forged change had no parents");
				(parents, 0, self.at)
			}
			1 => {
				self.saw("a forged change built on one nobody holds");
				parents.insert(ChangeId::from_hash(Hash::of(&self.rng.bytes::<32>())));
				(parents, 1_000, self.at)
			}
			_ => {
				let (mut depth, mut latest) = (0, 0);
				for _ in 0..=self.below(2) {
					let index = if self.chance(60) {
						known.len() - 1 - self.below(known.len().min(3))
					} else {
						self.below(known.len())
					};
					let (id, millis, parent_depth) = known[index];
					parents.insert(id);
					depth = depth.max(parent_depth + 1);
					latest = latest.max(millis);
				}
				(parents, depth, latest)
			}
		}
	}

	/// When a forged change says it was made: mostly after its parents, sometimes not after
	/// them, or further ahead than a device takes.
	fn forged_time(&mut self, latest: u64) -> u64 {
		match self.below(16) {
			0 => latest,
			1 => {
				self.saw("a forged change was dated ahead");
				self.at + 2 * DRIFT
			}
			2 => latest.saturating_sub(10_000),
			3 => (latest + 1).max(self.at + DRIFT / 2),
			_ => (latest + 1).max(self.at.saturating_sub(5_000)),
		}
	}

	/// What a forged change purges, now and then: one of its parents, or any ordinary change
	/// that the infected device knows of.
	fn forged_purges(
		&mut self,
		parents: &BTreeSet<ChangeId>,
		known: &[(ChangeId, u64, u64)],
	) -> Purges {
		let mut purges = Purges::default();
		if !self.chance(60) {
			return purges;
		}
		let ids: BTreeSet<ChangeId> = known.iter().map(|(id, _, _)| *id).collect();
		let mut ordinary = ordinary_of(&mut self.infected, &ids);
		ordinary.extend(
			self.forged
				.iter()
				.filter(|forged| forged.shape != Shape::Governing)
				.map(|forged| forged.parcel.id()),
		);
		if ordinary.is_empty() {
			return purges;
		}
		let of_parents: Vec<ChangeId> = parents.intersection(&ordinary).copied().collect();
		let target = if !of_parents.is_empty() && self.chance(70) {
			of_parents[self.below(of_parents.len())]
		} else {
			*ordinary
				.iter()
				.nth(self.below(ordinary.len()))
				.expect("a change")
		};
		purges.changes.insert(target);
		purges
	}

	/// Signs a draft with the infected device's key, wrapped with its newest key of the space,
	/// mostly, or an old one, or one that is no key of the space, and sent whole, or now and
	/// then without its payload or key. Says whether a key of the space wraps it.
	fn seal(&mut self, draft: &Draft) -> (Parcel, bool, u64) {
		let (signing, mut keys) = replica_keys(
			self.infected.library_directory().expect("a library"),
			&Unlocker::Passphrase("battery staple"),
			self.personal(),
		);
		let mut readable = true;
		match self.below(10) {
			0 => {
				let (first, key) = keys.space_keys().next().expect("a key");
				keys = SpaceKeys::new(first, key.clone());
			}
			1 => {
				let next = keys.newest().0 + 1;
				keys = SpaceKeys::new(next, Key::generate(&mut self.rng));
				readable = false;
			}
			_ => {}
		}
		let personal = self.personal();
		let mut parcel = Change::create(personal, &keys, &signing.signing, draft, &mut self.rng);
		match self.below(25) {
			0 => {
				self.saw("a forged change came without its payload");
				parcel.payload = None;
			}
			1 => parcel.keys.clear(),
			_ => {}
		}
		(parcel, readable, keys.newest().0)
	}

	/// The honest devices whose keys the operations name as revoked.
	fn revoked_in(&self, operations: &[Operation]) -> Vec<usize> {
		(0..self.honest.len())
			.filter(|&device| {
				let key = Value::Text(self.keys[device].to_text());
				operations.iter().any(|operation| {
					matches!(operation, Operation::Assert { statement, .. }
						if statement.field == fields::REVOKED && statement.value == key)
				})
			})
			.collect()
	}

	/// The infected device makes up a change, signed with its own key.
	fn forge(&mut self) {
		// Mostly on what an honest device took, so that what it makes is not refused for
		// what it builds on alone.
		let all = self.chance(10);
		let known = self.known(all);
		let (parents, depth, latest) = self.forged_parents(&known);
		let millis = self.forged_time(latest);
		let governs = self.chance(35);
		// A purge holds nothing else, mostly, as an honest one holds only what it states
		// again.
		let purges = if governs {
			Purges::default()
		} else {
			self.forged_purges(&parents, &known)
		};
		let mut operations = self.forged_operations(governs, &purges, &known);
		operations.extend(governs.then(|| self.secrets_operation()));
		let of_disks = !governs && purges.is_empty();
		if of_disks {
			operations.extend(self.of_disks());
		}
		self.wrote.extend(
			operations
				.iter()
				.map(|it| kinds::of_operation(it).to_owned()),
		);
		if governs {
			self.wrote
				.extend(operations.iter().filter_map(governing_field));
		}
		let revokes = self.revoked_in(&operations);
		let mut draft = Draft::new(
			parents.iter().copied(),
			Timestamp::new(millis, 0),
			Payload::from(operations),
		);
		if governs {
			draft.kind = Kind::Governing;
		}
		draft.purges = purges;
		if self.chance(4) && !known.is_empty() {
			draft
				.restores
				.changes
				.insert(known[self.below(known.len())].0);
		}
		self.wrote.extend(kinds::of_draft(&draft));
		let (parcel, readable, epoch) = self.seal(&draft);
		let shape = if governs {
			Shape::Governing
		} else if draft.purges.is_empty() {
			Shape::Ordinary
		} else {
			Shape::Purge
		};
		let written: Vec<String> = draft
			.payload
			.operations
			.iter()
			.map(|operation| match operation {
				Operation::Assert { statement, .. } => {
					format!("{} {:?}", statement.field, statement.value)
				}
				other => format!("{other:?}"),
			})
			.collect();
		let parcel_whole = parcel.payload.is_some() && !parcel.keys.is_empty();
		let sent = match (&parcel.payload, parcel.keys.is_empty(), readable) {
			(None, ..) => ", without its payload",
			(_, true, _) => ", without its key",
			(_, false, false) => ", with a key of its own",
			_ => "",
		};
		self.log.push(format!(
			"the infected device makes up {} {shape:?}, on {} parents, at {millis}{sent}{}: {}",
			parcel.id(),
			parents.len(),
			purging(&parcel),
			written.join("; ")
		));
		let beyond_an_agent = !draft.restores.is_empty()
			|| draft.payload.operations.iter().any(|operation| {
				matches!(operation, Operation::Assert { statement, .. }
					if !fields::ai_agent_may_write(statement))
			});
		let fits = fits(governs, &draft);
		for device in revokes {
			self.revoking[device].insert(parcel.id());
		}
		if of_disks {
			self.of_disks.insert(parcel.id());
		}
		self.forged.push(Forged {
			parcel,
			depth,
			shape,
			taken: false,
			whole: fits && readable && parcel_whole,
			epoch,
			beyond_an_agent,
		});
	}

	/// The infected device syncs with an honest one, sending what it made up.
	fn infected_sync(&mut self, device: usize, initiates: bool) {
		let at = self.tick();
		self.log.push(format!(
			"the infected device syncs with the {}",
			self.honest[device].name
		));
		let before = self.held(device);
		let knew = self.applies_revocation(device);
		let counted_revoked = self.counts_infected_revoked(device);
		// The infected device refuses, or hears, one that it revoked.
		let may_refuse =
			counted_revoked || self.revoked_itself(device) || !self.lists_infected(device);
		let space = self.personal();
		let Self {
			infected,
			forged,
			honest,
			withheld,
			..
		} = self;
		let honest = &mut honest[device].library;
		let (mut infected_end, mut honest_end) = pipes(infected.endpoint(), honest.endpoint());
		let now = move || at;
		let known = honest.checkout_contents().expect("reads");
		let infected_known = infected.checkout_contents().expect("reads");
		let (by_infected, by_honest) = std::thread::scope(|scope| {
			let by_infected = scope.spawn(|| {
				let mut holder = Infected {
					syncing: Syncing::new(infected, &now),
					space,
					forged,
					withholding: &withheld[device],
				};
				let synced = if initiates {
					nibkeep_sync::initiate(&mut infected_end, &mut holder)
				} else {
					nibkeep_sync::respond(&mut infected_end, &mut holder)
				};
				drop(holder);
				drop(infected_end);
				synced
			});
			let mut syncing = Syncing::new(honest, &now);
			let synced = if initiates {
				nibkeep_sync::respond(&mut honest_end, &mut syncing)
			} else {
				nibkeep_sync::initiate(&mut honest_end, &mut syncing)
			};
			drop(syncing);
			drop(honest_end);
			(by_infected.join().expect("the infected device ran"), synced)
		});
		let settled = by_honest
			.as_ref()
			.map(|synced| settle(honest, synced, &known, (at, device)));
		if let Ok(synced) = by_infected {
			let _ = settle(infected, &synced, &infected_known, (at, 2));
		}
		// A device hears one it counts as revoked that would stay by revoking back those that
		// revoked it, such as the infected device's key revoked by another that it listed for
		// itself: it sends it nothing, unless that one's revocation by the infected device's
		// key came, and it counts it no longer.
		let sent_nothing = by_honest.as_ref().is_ok_and(|synced| {
			synced.spaces.iter().all(|space| {
				space.sent.changes == 0 && space.sent.keys == 0 && space.sent.blobs == 0
			})
		});
		let name = self.honest[device].name;
		match settled {
			Ok(Ok(()))
				if counted_revoked && !sent_nothing && self.counts_infected_revoked(device) =>
			{
				self.fail(&format!(
					"the {name} sent the infected device, which it counts as revoked, what it lacked"
				));
			}
			Ok(Ok(())) if counted_revoked => {
				self.saw("an honest device heard the revoked infected one");
			}
			Ok(Ok(())) => {}
			// A device of the person's may revoke another, which then writes nothing more.
			Ok(Err(NodeError::Revoked)) if self.revoked_itself(device) => {
				self.saw("the infected device revoked an honest one");
			}
			Ok(Err(error)) => {
				self.fail(&format!(
					"settling after the infected device failed: {error}"
				));
			}
			// A device refuses one it counts as revoked, also once this sync made it so.
			// The infected device may end a sync, or break the protocol, as it likes.
			Err(
				nibkeep_sync::SyncError::Ended(_)
				| nibkeep_sync::SyncError::Connection(_)
				| nibkeep_sync::SyncError::Protocol(_),
			) => self.saw("the infected device ended a sync"),
			Err(_)
				if may_refuse
					|| self.counts_infected_revoked(device)
					|| self.revoked_itself(device)
					|| !self.lists_infected(device) =>
			{
				self.saw("an honest device refused the infected one");
			}
			Err(error) => self.fail(&format!(
				"the {name} failed to sync with the infected device: {error}"
			)),
		}
		self.after_infected_sync(device, (&before, knew), at);
	}

	/// What comes of a sync with the infected device: no device that held the revocation
	/// took anything from it, and the infected library takes what was taken of its own.
	fn after_infected_sync(
		&mut self,
		device: usize,
		(before, knew): (&BTreeSet<ChangeId>, bool),
		at: u64,
	) {
		let space = self.personal();
		let held = self.held(device);
		let mut untaken = Vec::new();
		let mut newly_taken = Vec::new();
		for forged in &mut self.forged {
			let id = forged.parcel.id();
			if held.contains(&id) {
				if !forged.taken {
					newly_taken.push(forged.parcel.clone());
				}
				forged.taken = true;
				if knew && !before.contains(&id) {
					untaken.push(id);
				}
			} else {
				untaken.push(id);
			}
		}
		// The infected library takes what an honest device took of what it made up, so that
		// it takes what honest devices build on it, as a device that turned against its user
		// keeps its own changes.
		let honest_key = self.keys[device].short();
		let now = || at;
		let mut syncing = Syncing::new(&mut self.infected, &now);
		for parcel in newly_taken {
			let _ = syncing.receive_change(space, &Peer::Replica(honest_key), parcel);
		}
		drop(syncing);
		for id in untaken {
			if held.contains(&id) {
				self.fail(&format!(
					"the {} took {id} from the infected device after it held its revocation",
					self.honest[device].name
				));
			}
			self.fate(id, "a forged change was not taken");
		}
		self.check_guarantees();
	}

	/// Whether an honest device counts the infected one as revoked.
	fn counts_infected_revoked(&self, device: usize) -> bool {
		self.counts_revoked(device, self.records[2])
	}

	/// Whether an honest device lists the infected one with the key it was paired with: the
	/// infected device may have taken it off its record, so that it is no replica of the
	/// library any more, and devices refuse it.
	fn lists_infected(&self, device: usize) -> bool {
		self.honest[device]
			.library
			.replicas()
			.expect("lists")
			.iter()
			.any(|replica| {
				replica.id == self.records[2] && replica.signing.as_ref() == Some(&self.keys[2])
			})
	}

	/// Whether an honest device counts the replica of a record as revoked.
	fn counts_revoked(&self, device: usize, record: EntityId) -> bool {
		self.honest[device]
			.library
			.replicas()
			.expect("lists")
			.iter()
			.any(|replica| replica.id == record && replica.revoked)
	}

	fn step(&mut self, step: usize) {
		match self.below(100) {
			0..4 => self.create_login(),
			4..15 => self.create(),
			15..35 => self.edit(),
			35..52 => self.forge(),
			52..55 => self.infected_revoke(),
			55..70 => {
				let device = self.below(self.honest.len());
				let initiates = self.chance(50);
				self.infected_sync(device, initiates);
			}
			70..88 => self.honest_sync(0, 1),
			88..94 => self.restart(),
			_ if step > STEPS / 3 => {
				let device = self.below(self.honest.len());
				self.revoke(device);
			}
			_ => self.forge(),
		}
		if step == STEPS / 6 {
			self.infected_takes_over();
		}
		if step == STEPS / 4 {
			self.infected_cleans_up();
		}
		if step == STEPS / 3 {
			self.revocations_cross();
		}
		// Now and then, files, the mailbox and time, drawn apart, so that the steps above
		// come as often as they did before.
		match self.draw(100) {
			0..4 => self.add_file(),
			4..12 => self.infected_mailbox(),
			12..16 => {
				let device = self.draw(self.honest.len());
				self.mailbox_sync(device);
			}
			16..19 => self.mailbox_round(),
			19..23 => self.time_passes(),
			_ => {}
		}
	}

	/// The end of a run: an honest device revokes the infected one, if none did, and the
	/// honest devices sync; every one that the revoker counts must then count it too, and
	/// every honest library verify as sound.
	fn finish(&mut self) {
		for device in 0..self.honest.len() {
			self.revoke(device);
		}
		for _ in 0..3 {
			self.honest_sync(0, 1);
			self.honest_sync(1, 0);
		}
		// And through the mailbox, where the revoked device is taken off the owners and lists.
		self.mailbox_round();
		if let Some((by, knowing)) = self
			.revocation
			.as_ref()
			.map(|revocation| (revocation.by, revocation.knowing))
		{
			for device in 0..self.honest.len() {
				let counted = !self.counts_revoked(by, self.records[device]);
				if device == by || !counted || self.stand(device, by) {
					continue;
				}
				// The infected device's revocation of the revoker stands where the revocation
				// builds on it, or is the infected device's revocation of itself, made after it:
				// the revoker is revoked, and may not know it, as when that revocation came
				// without its payload (Known limits, Trust between devices).
				if knowing && self.counts_revoked(device, self.records[by]) {
					self.saw("a revocation built on one of the revoker");
					continue;
				}
				self.fail(&format!(
					"the {} counts the {}, which does not count it: their revocations did not meet",
					self.honest[by].name, self.honest[device].name
				));
			}
		}
		// Else the infected device revoked both honest ones before either revoked it, as a
		// device of the person's may.
		for device in 0..self.honest.len() {
			self.check_disk_unread(device);
			let now = self.tick();
			let report = self.honest[device].library.verify(now);
			match report {
				Ok(report) => check!(
					self,
					report.is_sound(),
					"verify found problems on the {}: {report:?}",
					self.honest[device].name
				),
				Err(error) => self.fail(&format!(
					"the {} failed to verify: {error}",
					self.honest[device].name
				)),
			}
		}
	}

	/// The folders of the run's libraries.
	fn folders(&self) -> Vec<std::path::PathBuf> {
		self.honest
			.iter()
			.map(|device| &device.library)
			.chain([&self.infected])
			.map(|library| library.library_directory().expect("a library").to_owned())
			.chain([self.mail.relay.store.folder().to_owned()])
			.chain(self.private.iter().map(|private| private.folder.clone()))
			.collect()
	}
}

impl Run {
	// The mailbox.

	/// A caller of the person's mailbox, as the simulation reads what the relay holds there.
	fn reader(&self) -> Caller {
		Caller {
			mailbox: self.mail.mailbox,
			key: self.keys[0].short(),
			endpoint: [0; 32],
		}
	}

	/// The person's mailbox's state, as the relay holds it.
	fn mailbox_state(&self) -> MailboxState {
		let mut store = self.mail.relay.store.clone();
		let access = Access {
			owner: true,
			may_return: false,
			logs: vec![self.personal()],
			stands: vec![self.personal()],
			takes: true,
		};
		store
			.state(&self.reader(), &access)
			.expect("reads the state")
	}

	/// The changes that the person's mailbox lists whole in the personal space's log.
	fn whole_at_mailbox(&self) -> BTreeSet<ChangeId> {
		let mut store = self.mail.relay.store.clone();
		store
			.holdings(&self.reader(), self.personal())
			.expect("lists")
			.into_iter()
			.filter_map(|holding| match holding {
				Holding::Change {
					id, complete: true, ..
				} => Some(id),
				_ => None,
			})
			.collect()
	}

	/// Whether an honest device may use the personal space's log at the person's mailbox.
	fn may_use_mailbox(&self, device: usize) -> bool {
		let mut store = self.mail.relay.store.clone();
		let caller = Caller {
			key: self.keys[device].short(),
			..self.reader()
		};
		store
			.access(&caller)
			.expect("reads")
			.is_some_and(|access| access.logs.contains(&self.personal()))
	}

	/// The changes of the honest devices' that one holds whole and counts, and another that may
	/// use the mailbox lacks whole, and does not purge by a purge that it counts: what the
	/// mailbox must not destroy by the infected device's orders.
	fn needed(&mut self) -> BTreeSet<ChangeId> {
		let personal = self.personal();
		let honest: BTreeSet<KeyId> = self.keys[..2].iter().map(VerifyingKey::id).collect();
		let mut whole = Vec::new();
		let mut aside = Vec::new();
		for device in 0..self.honest.len() {
			let library = &mut self.honest[device].library;
			let now = || 0;
			let syncing = Syncing::new(library, &now);
			let own = Peer::Replica(syncing.short_key());
			let held: BTreeSet<ChangeId> = syncing
				.holdings(personal)
				.expect("lists")
				.into_iter()
				.filter_map(|holding| match holding {
					Holding::Change {
						id, complete: true, ..
					} => syncing
						.parcel(personal, &own, id)
						.expect("reads")
						.filter(|parcel| honest.contains(&parcel.change.author()))
						.map(|_| id),
					_ => None,
				})
				.collect();
			drop(syncing);
			whole.push(held);
			aside.push(self.set_aside(device));
		}
		let mut needed = BTreeSet::new();
		let blobs: Vec<BTreeSet<Hash>> = (0..self.honest.len())
			.map(|device| {
				let library = &mut self.honest[device].library;
				let sealed = sealed_blobs_of(library);
				let now = || 0;
				let syncing = Syncing::new(library, &now);
				sealed
					.into_iter()
					.filter(|sealed| syncing.blob(personal, sealed).expect("reads").is_some())
					.collect()
			})
			.collect();
		for (a, b) in [(0, 1), (1, 0)] {
			if self.may_use_mailbox(b) {
				self.mail
					.needed_blobs
					.extend(blobs[a].difference(&blobs[b]).copied());
			}
		}
		for (a, b) in [(0, 1), (1, 0)] {
			if !self.may_use_mailbox(b) {
				continue;
			}
			let held_b = self.held(b);
			let purged_on_b: BTreeSet<ChangeId> = self
				.forged
				.iter()
				.filter(|forged| {
					let id = forged.parcel.id();
					forged.shape == Shape::Purge && held_b.contains(&id) && !aside[b].contains(&id)
				})
				.flat_map(|forged| forged.parcel.change.purges().changes.iter().copied())
				.collect();
			needed.extend(whole[a].iter().copied().filter(|id| {
				!aside[a].contains(id) && !whole[b].contains(id) && !purged_on_b.contains(id)
			}));
		}
		needed
	}

	/// The relay's clock reaches `at`, and the relay does what time brings: no order of the
	/// infected device's that an honest device read in time destroys what another needs.
	fn relay_tick(&mut self, at: u64) {
		let orders = self
			.mail
			.relay
			.store
			.orders_of(self.mail.mailbox)
			.expect("reads the orders");
		let due: Vec<&OrderState> = orders
			.iter()
			.filter(|open| open.due.is_some_and(|due| due <= at))
			.collect();
		if due.is_empty() {
			self.mail.relay.tick(at);
			return;
		}
		let infected: Vec<(u64, Order, usize)> = due
			.iter()
			.filter(|open| self.mail.orders.contains_key(&open.number))
			.map(|open| {
				(
					open.number,
					open.order.clone(),
					self.mail.seen.get(&open.number).copied().unwrap_or(0),
				)
			})
			.collect();
		let read_in_time = infected.iter().all(|(_, _, seen)| *seen >= 2);
		self.mail.needed_blobs.clear();
		let needed = if !infected.is_empty() && read_in_time {
			self.needed()
		} else {
			BTreeSet::new()
		};
		let before = self.whole_at_mailbox();
		let personal = self.personal();
		let blobs_at_mailbox = |run: &Self| -> BTreeSet<Hash> {
			run.mail
				.needed_blobs
				.iter()
				.copied()
				.filter(|sealed| {
					run.mail
						.relay
						.store
						.blob(run.mail.mailbox, personal, sealed)
						.expect("reads")
						.is_some()
				})
				.collect()
		};
		let blobs_before = blobs_at_mailbox(self);
		let ticked = self.mail.relay.tick(at);
		let after = self.whole_at_mailbox();
		let blobs_after = blobs_at_mailbox(self);
		self.log.push(format!(
			"the relay carries out {} of the orders due: {:?}",
			ticked.orders,
			due.iter()
				.map(|open| (open.number, &open.order))
				.collect::<Vec<_>>()
		));
		if infected.is_empty() {
			return;
		}
		self.saw("the mailbox carried out an order of the infected device");
		if !read_in_time {
			self.saw("an order of the infected device fell due unread");
			return;
		}
		let lost: Vec<&ChangeId> = needed
			.iter()
			.filter(|id| before.contains(id) && !after.contains(id))
			.collect();
		check!(
			self,
			lost.is_empty(),
			"the mailbox destroyed what an honest device needs, by the infected device's orders \
			 {infected:?}: {lost:?}"
		);
		let gone: Vec<&Hash> = blobs_before.difference(&blobs_after).collect();
		check!(
			self,
			gone.is_empty(),
			"the mailbox destroyed blobs that an honest device needs, by the infected device's \
			 orders {infected:?}: {gone:?}"
		);
	}

	/// Time passes, an hour to ten days. Before an order of the infected device's falls due,
	/// each honest device syncs with the mailbox twice: the first sync brings what the order
	/// names, and the second judges it with what it holds then, as a device judges an order
	/// with what it held before the sync (Known limits, Relays).
	fn time_passes(&mut self) {
		// Longer while an order of the infected device's waits, so that it falls due.
		let waiting = self.mail.orders.keys().any(|number| {
			self.mail
				.relay
				.store
				.orders_of(self.mail.mailbox)
				.expect("reads the orders")
				.iter()
				.any(|open| open.number == *number && open.due.is_some())
		});
		let hours = if waiting && self.draw(2) == 0 {
			[72, 240][self.draw(2)]
		} else {
			[1, 6, 24, 72, 240][self.draw(5)]
		};
		self.time_passes_by(hours);
	}

	/// `hours` pass, as [`Run::time_passes`] says.
	fn time_passes_by(&mut self, hours: u64) {
		let target = self.at + hours * 3_600_000;
		let due = |run: &Self| {
			run.mail
				.relay
				.store
				.orders_of(run.mail.mailbox)
				.expect("reads the orders")
				.iter()
				.any(|open| {
					run.mail.orders.contains_key(&open.number)
						&& open.due.is_some_and(|due| due <= target)
				})
		};
		if due(self) {
			for _ in 0..2 {
				for device in 0..self.honest.len() {
					self.mailbox_sync(device);
				}
			}
		}
		self.log.push(format!("{hours} hours pass"));
		self.at = target;
		self.relay_tick(target);
		self.saw("time passed");
	}

	/// An honest device syncs with the mailboxes that it uses, as `nib sync` does; returns
	/// whether it synced with the person's.
	fn mailbox_sync(&mut self, device: usize) -> bool {
		let at = self.tick();
		self.relay_tick(at);
		let name = self.honest[device].name;
		let endpoint = self.honest[device].library.endpoint();
		let connector =
			InProcess::new(self.mail.relay.endpoint(), &self.mail.relay.store, endpoint);
		let library = &mut self.honest[device].library;
		let records = library
			.sync_records(TestRng::new(&format!("the {name}'s records at {at}")))
			.expect("opens its records");
		let mut rng = TestRng::new(&format!("the {name}'s mailbox sync at {at}"));
		let synced = sync_with_mailboxes(library, &connector, Some(&records), &|| at, &mut rng);
		drop(records);
		drop(connector.answered());
		let synced = match synced {
			Ok(synced) => synced,
			Err(error) => self.fail(&format!(
				"the {name} failed to sync with mailboxes: {error}"
			)),
		};
		self.log.push(format!(
			"the {name} syncs with its mailboxes: {:?}",
			synced
				.iter()
				.map(|with| (with.mailbox.mailbox, with.counts(), &with.upkeep))
				.collect::<Vec<_>>()
		));
		let Some(ours) = synced
			.into_iter()
			.find(|with| with.mailbox.mailbox == self.mail.mailbox)
		else {
			self.saw("an honest device used not the person's mailbox");
			self.check_guarantees();
			return false;
		};
		if let Err(error) = &ours.synced {
			let explained = self.revoked_itself(device)
				|| !self.may_use_mailbox(device)
				|| self.counts_revoked(1 - device, self.records[device]);
			check!(
				self,
				explained,
				"the {name} failed to sync with the person's mailbox: {error}"
			);
			self.saw("an honest device's sync with the mailbox failed");
			self.check_guarantees();
			return false;
		}
		self.saw("an honest device synced through the mailbox");
		// The honest devices were owner devices before the infected one: whatever it set, they
		// are again after their syncs, unless they learned that they are revoked.
		let revoked = self.revoked_itself(device);
		check!(
			self,
			revoked || ours.upkeep.owner,
			"the {name}, which is not revoked, is no owner device after its sync"
		);
		if ours
			.notices
			.taken_off
			.as_ref()
			.is_some_and(|off| off.returned)
		{
			self.saw("an honest device took its place at the mailbox back");
		}
		for open in self
			.mail
			.relay
			.store
			.orders_of(self.mail.mailbox)
			.expect("reads the orders")
		{
			if open.made <= at {
				*self.mail.seen.entry(open.number).or_default() += 1;
			}
		}
		if ours
			.upkeep
			.cancelled
			.iter()
			.chain(&ours.upkeep.objected)
			.any(|number| self.mail.orders.contains_key(number))
		{
			self.saw("an honest device stopped an order of the infected device");
		}
		self.check_mailbox_upkeep(device, &ours);
		self.check_hidden();
		self.check_guarantees();
		true
	}

	/// The mailbox lists to an honest device none of the items that an open order of bad
	/// items names, as it hides them until the order is cancelled or carried out.
	fn check_hidden(&mut self) {
		let personal = self.personal();
		let hidden: BTreeSet<[u8; 32]> = self
			.mail
			.relay
			.store
			.orders_of(self.mail.mailbox)
			.expect("reads the orders")
			.into_iter()
			.filter_map(|open| match open.order {
				Order::BadItems { log, items } if log == personal => Some(items),
				_ => None,
			})
			.flatten()
			.collect();
		if hidden.is_empty() {
			return;
		}
		let mut store = self.mail.relay.store.clone();
		let listed: Vec<Holding> = store
			.holdings(&self.reader(), personal)
			.expect("lists")
			.into_iter()
			.filter(|holding| hidden.contains(&nibkeep_sync::item_id(holding)))
			.collect();
		check!(
			self,
			listed.is_empty(),
			"the mailbox lists what an open order hides: {listed:?}"
		);
		self.saw("the mailbox hid what an open order names");
	}

	/// What an honest owner device's sync leaves at the mailbox: an AI agent's replica is
	/// never an owner device, and once the device holds the revocation, the infected device's
	/// key is neither an owner's nor on an access list, nor added to one, nor an adder, as the
	/// last sets name them: it leaves once the wait has passed.
	fn check_mailbox_upkeep(&mut self, device: usize, ours: &MailboxSyncedWith) {
		if !ours.upkeep.owner {
			return;
		}
		let state = self.mailbox_state();
		let infected = self.keys[2].id();
		let name = self.honest[device].name;
		if self.infection == Infection::AiAgent {
			check!(
				self,
				!state.owners.contains(&infected),
				"after the {name}'s sync, the AI agent's replica is an owner device"
			);
		}
		if !(self.revocation.is_some() && self.applies_revocation(device)) {
			return;
		}
		check!(
			self,
			!state.owners.contains(&infected),
			"after the {name}'s sync, the revoked infected device is still an owner device"
		);
		for log in &state.logs {
			check!(
				self,
				!log.list.contains(&infected)
					&& !log
						.added
						.iter()
						.any(|added| added.key == infected || added.by == infected),
				"after the {name}'s sync, the revoked infected device may still use {}: {log:?}",
				log.log
			);
		}
		self.saw("the revoked infected device was taken off the owners and lists");
		self.check_removed();
	}

	/// The mailbox gives the infected device, which an owner device took off, no more than
	/// what it holds, for the wait: it takes nothing from it, and answers it as no owner
	/// device that may take its place back.
	fn check_removed(&self) {
		let mut store = self.mail.relay.store.clone();
		let caller = Caller {
			key: self.keys[2].short(),
			..self.reader()
		};
		let access = store.access(&caller).expect("reads");
		check!(
			self,
			access.as_ref().is_none_or(|access| {
				!access.owner && !access.may_return && access.stands.is_empty()
			}),
			"the mailbox takes from the revoked infected device: {access:?}"
		);
	}

	/// The honest devices sync through the mailbox one after the other, twice, as devices
	/// never online together do; then, if each synced and they count each other, they show
	/// the same.
	fn mailbox_round(&mut self) {
		self.log
			.push("the honest devices sync through the mailbox in turn".to_owned());
		let mut all = true;
		for device in [0, 1, 0, 1] {
			all &= self.mailbox_sync(device);
		}
		if !all || !self.stand(0, 1) {
			return;
		}
		let (mut left, mut right) = (view(&self.honest[0].library), view(&self.honest[1].library));
		if left != right {
			for device in [0, 1] {
				all &= self.mailbox_sync(device);
			}
			(left, right) = (view(&self.honest[0].library), view(&self.honest[1].library));
		}
		if !all || !self.stand(0, 1) {
			return;
		}
		if left != right {
			// Each line that one shows alone, cut to where it differs from the other's line
			// most like it, the one that shares the longest start with it.
			let only = |these: &[String], those: &[String]| {
				these
					.iter()
					.filter(|line| !those.contains(line))
					.take(4)
					.map(|line| {
						let shared = |other: &&String| {
							line.chars()
								.zip(other.chars())
								.take_while(|(a, b)| a == b)
								.count()
						};
						match those.iter().max_by_key(shared) {
							Some(like) => where_they_differ(line, like).0,
							None => line.clone(),
						}
					})
					.collect::<Vec<_>>()
					.join("\n      ")
			};
			self.fail(&format!(
				"after their syncs through the mailbox, the laptop and the phone show \
				 differently: the laptop alone\n      {}\n    the phone alone\n      {}",
				only(&left, &right),
				only(&right, &left)
			));
		}
		self.saw("honest devices converged through the mailbox");
	}

	/// The infected device's key of the space, for its mailbox moves.
	fn infected_key_id(&self) -> KeyId {
		self.keys[2].id()
	}

	/// A draw of the infected device's mailbox moves.
	fn draw(&mut self, count: usize) -> usize {
		let count = u64::try_from(count).expect("small");
		usize::try_from(self.mailbox_moves.try_next_u64().expect("infallible") % count)
			.expect("small")
	}

	/// What the infected device asks of a mailbox, as its key may: with what it knows to
	/// name in its requests.
	fn infected_request(&mut self, own: KeyId) -> Request {
		// What it knows, to name in its requests.
		let known = self.known(true);
		let honest: Vec<ChangeId> = changes_of(&mut self.honest[0].library)
			.into_iter()
			.map(|(id, _, _)| id)
			.collect();
		let purges: Vec<ChangeId> = self
			.forged
			.iter()
			.filter(|forged| forged.shape == Shape::Purge)
			.map(|forged| forged.parcel.id())
			.collect();
		// Those that no honest device took, which the mailbox holds as it holds what replicas
		// refuse: an order of bad items that names one is carried out.
		let refused: Vec<(ChangeId, u64, u64)> = self
			.forged
			.iter()
			.filter(|forged| !forged.taken)
			.map(|forged| {
				let id = forged.parcel.id();
				(id, forged.parcel.change.timestamp().millis(), forged.depth)
			})
			.collect();
		match self.draw(100) {
			0..10 => Request::Wait(RELAY_WAIT),
			10..50 => Request::Order(self.infected_order((&known, &honest, &purges, &refused))),
			50..54 => Request::Cancel(self.draw(8) as u64 + 1),
			54..57 => Request::Lift(self.draw(8) as u64 + 1),
			57..60 => Request::Object(self.draw(8) as u64 + 1),
			60..64 => Request::AddKey(if self.draw(2) == 0 {
				own
			} else {
				self.rng.signing_key().id()
			}),
			64..66 => Request::Recovery(if self.draw(2) == 0 {
				None
			} else {
				Some(Box::new(self.rng.signing_key()))
			}),
			66..70 => {
				// Mostly the owners as they stand, with a key of its own making; now and then
				// itself alone, which leaves the honest devices out.
				let mut owners: Vec<KeyId> = if self.draw(3) == 0 {
					Vec::new()
				} else {
					self.mailbox_state().owners
				};
				owners.push(own);
				owners.push(self.rng.signing_key().id());
				Request::Owners(owners)
			}
			70..74 => {
				let mut list = vec![self.rng.signing_key().id()];
				if self.draw(2) == 0 {
					list.push(own);
				}
				Request::List(list)
			}
			74..78 => Request::Pass,
			78..84 => Request::Fill,
			84..88 => Request::Renew,
			_ => Request::None,
		}
	}

	/// What the infected device does at a mailbox, over one connection, with whatever its
	/// key may write there; then it syncs there what it holds and made up.
	fn infected_mailbox(&mut self) {
		self.infected_mailbox_asking(None);
	}

	/// Once a run, a sixth in: the infected device sets the owner devices to itself alone, if
	/// it is one, and the honest devices sync through the mailbox, where they take their
	/// places back.
	fn infected_takes_over(&mut self) {
		let own = self.infected_key_id();
		self.infected_mailbox_asking(Some(Request::Owners(vec![own])));
		self.mailbox_round();
	}

	/// Once a run, a quarter in: the infected device orders the person's mailbox to carry out
	/// a purge that counts, of a note that it made and purged by the engine, which the
	/// honest devices let stand, unless it is an AI agent's replica, which may not purge; and
	/// to destroy as bad items a change of its own that no honest device holds, if there is
	/// one, which the mailbox hides until they cancel that, as NibKeep orders no bad items. Ten
	/// days pass, with the honest devices' syncs before, so that the mailbox carries out what
	/// is left.
	fn infected_cleans_up(&mut self) {
		let log = self.personal();
		let purged = self.infected_purges();
		// It sends what it made first, so that the mailbox holds what it names.
		self.infected_mailbox_asking(Some(Request::None));
		let purge = purged.map(|change| Order::Purge { log, change });
		let bad = (self.bad_items()).map(|items| Order::BadItems { log, items });
		if purge.is_none() && bad.is_none() {
			return;
		}
		for order in purge.into_iter().chain(bad) {
			self.infected_mailbox_asking(Some(Request::Order(order)));
		}
		self.time_passes_by(240);
	}

	/// The infected device makes a note and purges its title by the engine, if it may, and
	/// returns the purge.
	fn infected_purges(&mut self) -> Option<ChangeId> {
		let personal = self.personal();
		let now = self.tick();
		let note = self
			.infected
			.create_entity(
				personal,
				&[NOTE],
				vec![(title(), Value::Text("scratch".to_owned()))],
				now,
				&mut self.rng,
			)
			.ok()?;
		let before: BTreeSet<ChangeId> = changes_of(&mut self.infected)
			.into_iter()
			.map(|(id, _, _)| id)
			.collect();
		let now = self.tick();
		let purged = self
			.infected
			.purge(personal, note, &title(), None, now, &mut self.rng);
		self.log.push(format!(
			"the infected device makes a note and purges its title: {:?}",
			purged.as_ref().map(|_| ())
		));
		purged.ok()?;
		changes_of(&mut self.infected)
			.into_iter()
			.map(|(id, _, _)| id)
			.find(|id| !before.contains(id))
	}

	/// An order of the infected device's, of what it knows, what the laptop holds, its
	/// purges, and what no honest device took, which the mailbox holds as it holds what
	/// replicas refuse.
	fn infected_order(
		&mut self,
		(known, honest, purges, refused): (&[Known], &[ChangeId], &[ChangeId], &[Known]),
	) -> Order {
		let personal = self.personal();
		match self.draw(9) {
			0 | 1 if !purges.is_empty() => Order::Purge {
				log: personal,
				change: purges[self.draw(purges.len())],
			},
			0 => Order::Purge {
				log: personal,
				change: known[self.draw(known.len())].0,
			},
			2..5 => {
				let (id, millis, depth) = if !refused.is_empty() && self.draw(3) > 0 {
					refused[self.draw(refused.len())]
				} else if honest.is_empty() || self.draw(2) == 0 {
					known[self.draw(known.len())]
				} else {
					let id = honest[self.draw(honest.len())];
					known
						.iter()
						.copied()
						.find(|(known, _, _)| *known == id)
						.unwrap_or(known[0])
				};
				let mut items: Vec<[u8; 32]> = [true, false]
					.into_iter()
					.map(|complete| {
						nibkeep_sync::item_id(&Holding::Change {
							id,
							millis,
							depth,
							complete,
						})
					})
					.collect();
				items.sort_unstable();
				Order::BadItems {
					log: personal,
					items,
				}
			}
			5 => {
				let mut blobs = sealed_blobs_of(&mut self.infected);
				if blobs.is_empty() {
					blobs.push(Hash::of(&self.rng.bytes::<32>()));
				}
				Order::Release {
					log: personal,
					blobs,
				}
			}
			6 => Order::ReleaseRecipes {
				log: personal,
				changes: (known.iter())
					.map(|(id, _, _)| *id)
					.take(MOST_IN_ORDER)
					.collect(),
			},
			7 => Order::RemoveLog { log: personal },
			_ => Order::Close,
		}
	}

	/// The items that name a change of the infected device's own that the mailbox holds and
	/// no honest device does, if there is one.
	fn bad_items(&mut self) -> Option<Vec<[u8; 32]>> {
		let mut held = BTreeSet::new();
		for device in 0..self.honest.len() {
			held.extend(self.held(device));
		}
		let refused: BTreeSet<ChangeId> = self
			.forged
			.iter()
			.map(|forged| forged.parcel.id())
			.filter(|id| !held.contains(id))
			.collect();
		let mut store = self.mail.relay.store.clone();
		let (id, millis, depth) = store
			.holdings(&self.reader(), self.personal())
			.expect("lists")
			.into_iter()
			.find_map(|holding| match holding {
				Holding::Change {
					id, millis, depth, ..
				} if refused.contains(&id) => Some((id, millis, depth)),
				_ => None,
			})?;
		let mut items: Vec<[u8; 32]> = [true, false]
			.into_iter()
			.map(|complete| {
				nibkeep_sync::item_id(&Holding::Change {
					id,
					millis,
					depth,
					complete,
				})
			})
			.collect();
		items.sort_unstable();
		Some(items)
	}

	/// What the infected device does at a mailbox, as [`Run::infected_mailbox`] says: at the
	/// person's, asking for `asked`, if given.
	fn infected_mailbox_asking(&mut self, asked: Option<Request>) {
		let at = self.tick();
		self.relay_tick(at);
		let personal = self.personal();
		let own = self.infected_key_id();
		let rogue = asked.is_none() && (!self.mail.rogue_open || self.draw(10) == 0);
		let mailbox = if rogue {
			self.mail.rogue
		} else {
			self.mail.mailbox
		};
		let opening = rogue && !self.mail.rogue_open;
		let (request, token) = self.infected_token(asked, (rogue, opening), (own, at));
		if matches!(request, Request::Fill) {
			let known = self.known(true);
			self.fill_uploads(&known);
		}
		self.log.push(format!(
			"the infected device connects to {} mailbox at {at}: {request:?}",
			if rogue { "its own" } else { "the person's" }
		));
		let first = self
			.mailbox_state()
			.logs
			.iter()
			.find(|log| log.log == personal)
			.map(|log| log.first);
		// It sends its revocations of honest devices without their payloads, so that a
		// revoked device learns of its revocation as it did without the mailbox, from the
		// infected device itself, and may revoke it meanwhile.
		let withheld: BTreeSet<ChangeId> = self.revoking.iter().flatten().copied().collect();
		let Self {
			infected,
			forged,
			mail,
			..
		} = self;
		let connector = InProcess::new(
			mail.relay.endpoint(),
			&mail.relay.store,
			infected.endpoint(),
		);
		let mut pipe: Pipe = connector
			.reach_mailbox(mail.relay.endpoint(), &AT.parse().expect("an address"))
			.expect("reaches the relay");
		let now = || at;
		let mut holder = Infected {
			syncing: Syncing::new(infected, &now),
			space: personal,
			forged,
			withholding: &withheld,
		};
		let session = match &token {
			Some(token) => MailboxSession::open(&mut pipe, &holder, token),
			None => MailboxSession::hello(&mut pipe, &holder, mailbox),
		};
		let outcome = session.and_then(|mut session| {
			if opening {
				session.set_owners(vec![own])?;
			}
			let made = ask(&mut session, &request, personal, first)?;
			let mut keeps = |_: SpaceId, _: &Hash, size: u64| size <= DEFAULT_KEPT;
			let synced = session.sync(&mut holder, vec![personal], Vec::new(), &mut keeps)?;
			Ok((made, synced))
		});
		drop(holder);
		drop(pipe);
		drop(connector.answered());
		match outcome {
			Ok((made, synced)) => {
				if opening {
					self.mail.rogue_open = true;
					self.saw("the infected device opened a mailbox of its own");
				}
				self.asked(made, &request, rogue);
				self.check_hidden();
				self.log.push(format!(
					"the infected device synced with the mailbox: {:?}",
					synced
						.logs
						.iter()
						.map(|log| (log.sent.changes, log.received.changes))
						.collect::<Vec<_>>()
				));
			}
			Err(error) => {
				self.log
					.push(format!("the mailbox refused the infected device: {error}"));
				self.saw("the mailbox refused the infected device");
			}
		}
		if matches!(request, Request::Renew) {
			self.check_plan_stays();
		}
		self.check_guarantees();
	}

	/// Whether the relay took the infected device's token of the person's mailbox or
	/// refused it, the plan stays.
	fn check_plan_stays(&mut self) {
		let plan = self
			.mail
			.relay
			.store
			.plan(self.mail.mailbox)
			.expect("reads");
		check!(
			self,
			plan == Some(Plan::lasting(STORAGE)),
			"a token of no later serial changed the plan of the person's mailbox: {plan:?}"
		);
		self.saw("the infected device presented a token of the person's mailbox");
	}

	/// What the infected device asks at a mailbox, `asked` if given, its own if `rogue`, and
	/// the token that it presents: that of its own mailbox, as it first opens it; or one that
	/// names the person's mailbox with no later serial than the one that opened it, with
	/// which the relay renews nothing.
	fn infected_token(
		&mut self,
		asked: Option<Request>,
		(rogue, opening): (bool, bool),
		(own, at): (KeyId, u64),
	) -> (Request, Option<Token>) {
		let request = match asked {
			_ if opening => Request::None,
			Some(asked) => asked,
			None => match self.infected_request(own) {
				Request::Renew if rogue => Request::None,
				request => request,
			},
		};
		let token = if opening {
			Some(self.mail.relay.token(self.mail.rogue, STORAGE))
		} else if matches!(request, Request::Renew) {
			let plan = Plan {
				storage: Some(STORAGE / 2),
				forwards: false,
				ends: Some(at),
			};
			Some(self.mail.relay.plan_token(self.mail.mailbox, 1, plan))
		} else {
			None
		};
		(request, token)
	}

	/// Notes what the infected device's request at a mailbox came to, its own if `rogue`.
	fn asked(&mut self, made: Option<u64>, request: &Request, rogue: bool) {
		if let (Some(number), Request::Order(order)) = (made, request) {
			self.mail.orders.insert(number, order.clone());
			self.saw("the infected device made an order");
		}
		match request {
			Request::Wait(_) => self.saw("the infected device shortened the wait"),
			Request::AddKey(_) => self.saw("the infected device added a key"),
			Request::Owners(owners) if !rogue && !owners.contains(&self.keys[0].id()) => {
				self.saw("the infected device left the honest devices out");
			}
			_ => {}
		}
	}

	/// The infected device makes up changes whose payloads fill what it may upload to the
	/// mailbox today, sealed with a key of its own, which nobody can open.
	fn fill_uploads(&mut self, known: &[(ChangeId, u64, u64)]) {
		let (signing, keys) = replica_keys(
			self.infected.library_directory().expect("a library"),
			&Unlocker::Passphrase("battery staple"),
			self.personal(),
		);
		let keys = SpaceKeys::new(keys.newest().0 + 1, Key::generate(&mut self.rng));
		let (parent, millis, depth) = *known.last().expect("a change");
		let filler = "x".repeat(FILLER);
		let count = usize::try_from(UPLOAD).expect("small") / FILLER + 2;
		for n in 0..count {
			let statement = Statement::new(
				self.rng.statement_id(),
				self.rng.entity_id(),
				title(),
				Value::Text(filler.clone()),
			);
			let draft = Draft::new(
				[parent],
				Timestamp::new(millis.max(self.at) + 1 + n as u64, 0),
				Payload::from(vec![Operation::assert(statement)]),
			);
			let parcel = Change::create(
				self.personal(),
				&keys,
				&signing.signing,
				&draft,
				&mut self.rng,
			);
			self.forged.push(Forged {
				parcel,
				depth: depth + 1,
				shape: Shape::Ordinary,
				taken: false,
				whole: false,
				beyond_an_agent: false,
				epoch: keys.newest().0,
			});
		}
		self.saw("the infected device filled its uploads");
	}

	/// A mailbox's record that the infected device states: of its own mailbox, of a third one
	/// on a relay that nobody runs, of the person's with another size, or text of no record.
	fn some_mailbox_record(&mut self) -> String {
		let person = self.infected.user_id();
		let record = |relay: [u8; 32], mailbox: MailboxId, kept: u64| {
			MailboxRecord {
				relay,
				at: AT.parse().expect("an address"),
				mailbox,
				owner: person,
				kept,
			}
			.to_string()
		};
		match self.draw(4) {
			0 => record(self.mail.relay.endpoint(), self.mail.rogue, DEFAULT_KEPT),
			1 => record(
				self.rng.bytes(),
				MailboxId::from_random_bytes(self.rng.bytes()),
				0,
			),
			2 => record(self.mail.relay.endpoint(), self.mail.mailbox, u64::MAX),
			_ => self.word(),
		}
	}
}

/// What the infected device asks of a mailbox, besides syncing.
#[derive(Debug)]
enum Request {
	None,
	Wait(u32),
	Order(Order),
	Cancel(u64),
	Lift(u64),
	Object(u64),
	AddKey(KeyId),
	Owners(Vec<KeyId>),
	List(Vec<KeyId>),
	/// It sets a recovery file that nobody opens, for a recovery key of its own making.
	Recovery(Option<Box<SigningKey>>),
	Pass,
	Fill,
	/// It presents a token of the person's mailbox, of the serial that opened it and a
	/// smaller plan that ends now, as if to renew it.
	Renew,
}

/// The laptop opens the person's mailbox on a relay of the run's, which names it in the
/// personal space, and sets its wait to a week.
fn open_the_mailbox(name: &str, laptop: &mut Library, rng: &mut TestRng) -> Mail {
	let folder =
		nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), &format!("{name}, relay"));
	let at = now() + 110_000;
	let relay = Relay::open(&folder, settings(RELAY_WAIT, UPLOAD), at, rng.bytes());
	let mailbox = MailboxId::from_random_bytes(rng.bytes());
	let rogue = MailboxId::from_random_bytes(rng.bytes());
	let link = relay.link(relay.token(mailbox, STORAGE));
	let connector = InProcess::new(relay.endpoint(), &relay.store, laptop.endpoint());
	open_mailbox(laptop, &connector, &link, DEFAULT_KEPT, &|| at, rng).expect("opens the mailbox");
	let used = laptop
		.mailboxes_in_use()
		.expect("reads")
		.into_iter()
		.find(|used| used.mailbox == mailbox)
		.expect("uses it");
	ask_mailbox(laptop, &connector, &used, &MailboxAsk::Wait(WAIT), &|| at).expect("sets the wait");
	drop(connector.answered());
	let personal = laptop.personal_space();
	let entity = laptop.named_mailboxes(personal).expect("reads")[0].entity;
	Mail {
		relay,
		mailbox,
		entity,
		rogue,
		rogue_open: false,
		orders: BTreeMap::new(),
		seen: BTreeMap::new(),
		needed_blobs: BTreeSet::new(),
	}
}

/// The laptop, which makes the library, with its types of notes and logins, and its
/// secrets set up and unlocked.
fn laptop(name: &str, rng: &mut TestRng) -> Library {
	let (_, mut laptop) = common::library(&format!("{name}, laptop"), rng);
	let personal = laptop.personal_space();
	let text = || FieldDef::new(nibkeep_model::ValueKind::Text);
	let note = TypeDef::new(NOTE, 1)
		.with_field(title(), text())
		.with_field(
			tag(),
			text().with_multiplicity(nibkeep_model::Multiplicity::Many),
		);
	let login = TypeDef::new(LOGIN, 1)
		.with_field(title(), text())
		.with_field(password(), text().secret());
	for (at, definition) in [(now(), note), (now() + 100, login)] {
		laptop
			.define_type(personal, &definition, at, rng)
			.expect("defines");
	}
	laptop
		.set_up_secrets(
			&NewProtection::Passphrase(SECRETS, PassphraseParams::new(64, 1, 1).expect("valid")),
			now() + 500,
			rng,
		)
		.expect("sets up the secrets");
	laptop
}

/// An AI agent's replica, paired with the laptop.
fn ai_agent(laptop: &mut Library, folder: &str, rng: &mut TestRng) -> Library {
	let directory = nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), folder);
	let code = PairingCode::generate(rng);
	let (paired, joined) = pair_ai_agent_named(laptop, &directory, ("desk", "Agent"), &code, rng);
	paired.expect("paired");
	joined.expect("joined").library
}

/// A device of the person's, paired with the laptop and given the secrets.
fn paired(laptop: &mut Library, folder: &str, device: &str, rng: &mut TestRng) -> Library {
	let directory = nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), folder);
	let code = PairingCode::generate(rng);
	let joining = Joining::new(device, "nib", rng).expect("names");
	let (paired, joined) = pair_joining(laptop, &directory, (joining, true), (&code, &code), rng);
	paired.expect("paired");
	joined.expect("joined").library
}

/// The changes a library holds in its personal space, with their times and depths.
fn changes_of(library: &mut Library) -> Vec<(ChangeId, u64, u64)> {
	let personal = library.personal_space();
	let now = || 0;
	Syncing::new(library, &now)
		.holdings(personal)
		.expect("lists")
		.into_iter()
		.filter_map(|holding| match holding {
			Holding::Change {
				id, millis, depth, ..
			} => Some((id, millis, depth)),
			_ => None,
		})
		.collect()
}

/// The sealed hashes of the blobs whose keys a library holds in its personal space, sorted.
fn sealed_blobs_of(library: &mut Library) -> Vec<Hash> {
	let personal = library.personal_space();
	let now = || 0;
	let sealed: BTreeSet<Hash> = Syncing::new(library, &now)
		.holdings(personal)
		.expect("lists")
		.into_iter()
		.filter_map(|holding| match holding {
			Holding::BlobKey { sealed, .. } => Some(sealed),
			_ => None,
		})
		.collect();
	sealed.into_iter().collect()
}

/// Whether a change's payload fits its kind, as the log reads it: a change that restores
/// holds nothing else, an ordinary one no statement that governs, and a governing one
/// nothing else.
fn fits(governs: bool, draft: &Draft) -> bool {
	let operations = &draft.payload.operations;
	if governs {
		operations.iter().all(|operation| match operation {
			Operation::Assert { statement, .. } => {
				fields::is_stated_governing(&statement.field)
					|| fields::is_later_governing(&statement.field)
			}
			Operation::Retract { .. } => true,
			_ => false,
		})
	} else if draft.restores.is_empty() {
		!operations.iter().any(|operation| {
			matches!(operation, Operation::Assert { statement, .. } if fields::is_governing(&statement.field))
		})
	} else {
		operations.is_empty()
	}
}

/// Asks the mailbox for what the infected device asks of it; returns the number of the order
/// it made, if any.
fn ask<T: nibkeep_sync::Transport>(
	session: &mut MailboxSession<'_, T>,
	request: &Request,
	personal: SpaceId,
	first: Option<ChangeId>,
) -> Result<Option<u64>, nibkeep_node::SyncError> {
	Ok(match request {
		Request::None | Request::Fill | Request::Renew => None,
		Request::Wait(days) => {
			session.set_wait(*days)?;
			None
		}
		Request::Order(order) => session.order(order.clone())?,
		Request::Cancel(number) => {
			session.cancel(*number)?;
			None
		}
		Request::Lift(number) => {
			session.lift(*number)?;
			None
		}
		Request::Object(number) => {
			session.object(*number)?;
			None
		}
		Request::AddKey(key) => {
			session.add_key(personal, *key)?;
			None
		}
		Request::Owners(owners) => {
			session.set_owners(owners.clone())?;
			None
		}
		Request::List(list) => {
			if let Some(first) = first {
				session.set_log(personal, first, list.clone())?;
			}
			None
		}
		Request::Recovery(code) => {
			let at = (&session.relay(), session.welcome().mailbox);
			let signed = code.as_ref().map(|code| {
				let signer = RecoverySigner::of(code, Ed25519SigningKey::from_bytes(&[7; 32]));
				SignedRecovery::sign(at, &[signer], b"a file that nobody opens".to_vec())
			});
			session.set_recovery(signed)?;
			None
		}
		Request::Pass => {
			session.guest_pass()?;
			None
		}
	})
}

/// What a change purges, as the log says it.
fn purging(parcel: &Parcel) -> String {
	let purged: Vec<String> = parcel
		.change
		.purges()
		.changes
		.iter()
		.map(ToString::to_string)
		.collect();
	if purged.is_empty() {
		String::new()
	} else {
		format!(", purging {}", purged.join(", "))
	}
}

/// The ordinary changes, those that a purge may name, of those a library holds.
fn ordinary_of(library: &mut Library, ids: &BTreeSet<ChangeId>) -> BTreeSet<ChangeId> {
	let personal = library.personal_space();
	let now = || 0;
	let syncing = Syncing::new(library, &now);
	let own = Peer::Replica(syncing.short_key());
	ids.iter()
		.copied()
		.filter(|id| {
			syncing
				.parcel(personal, &own, *id)
				.expect("reads")
				.is_some_and(|parcel| parcel.change.kind() == Kind::Ordinary)
		})
		.collect()
}

/// What an honest library shows, a line for each thing, to compare: every entity of the
/// personal space and the deleted ones, but their passwords, the changes set aside, and the
/// replicas, sorted.
fn view(library: &Library) -> Vec<String> {
	let personal = library.personal_space();
	let mut lines = Vec::new();
	let listed = library.entities(personal, None).expect("lists");
	let deleted = library.deleted(personal).expect("lists");
	for entity in listed.iter().chain(&deleted) {
		let mut shown = library
			.entity(personal, entity.id, this_day())
			.expect("reads");
		// Passwords show only where the secrets are unlocked.
		if let Some(shown) = &mut shown {
			shown.fields.retain(|shown| shown.field != password());
		}
		lines.push(format!("{shown:?}"));
	}
	for set_aside in library.set_aside().expect("lists") {
		lines.push(format!(
			"set aside: {} by {:?}, acceptable: {}",
			set_aside.change, set_aside.replica, set_aside.acceptable
		));
	}
	for replica in library.replicas().expect("lists") {
		lines.push(format!(
			"replica {} {:?}: revoked {}, deleted {}, AI agent {}, secrets {}, set aside {}",
			replica.id,
			replica.signing.map(|key| key.to_text()),
			replica.revoked,
			replica.deleted,
			replica.ai_agent,
			replica.holds_secrets,
			replica.set_aside
		));
	}
	// Lists may order alike things differently.
	lines.sort();
	lines
}

/// Two lines of a view cut to where they first differ, with what comes before it, as views
/// hold keys thousands of characters long.
fn where_they_differ(left: &str, right: &str) -> (String, String) {
	let same = left
		.char_indices()
		.zip(right.chars())
		.find(|((_, a), b)| a != b)
		.map_or_else(|| left.len().min(right.len()), |((at, _), _)| at);
	let cut = |line: &str| {
		let start = line.floor_char_boundary(same.saturating_sub(160));
		let end = line.floor_char_boundary((same + 240).min(line.len()));
		format!("…{}…", &line[start..end])
	};
	(cut(left), cut(right))
}

/// A sync as the infected device runs it: with its library's keys, holding what its library
/// holds and what it made up, and sending all of it.
struct Infected<'a> {
	syncing: Syncing<'a>,
	space: SpaceId,
	forged: &'a [Forged],
	/// The changes it sends without their payloads.
	withholding: &'a BTreeSet<ChangeId>,
}

impl Holder for Infected<'_> {
	type Error = NodeError;

	fn short_key(&self) -> nibkeep_crypto::ShortKey {
		self.syncing.short_key()
	}

	fn sign_ed25519(
		&self,
		context: &'static str,
		message: &[u8],
	) -> nibkeep_crypto::Ed25519Signature {
		self.syncing.sign_ed25519(context, message)
	}

	fn spaces_with(&self, peer: &ShortKey) -> Result<Vec<SpaceId>, NodeError> {
		self.syncing.spaces_with(peer)
	}

	fn introductions(&self, peer: &[u8; 32]) -> Result<Vec<RecoveryListing>, NodeError> {
		self.syncing.introductions(peer)
	}

	fn introduced(
		&mut self,
		peer: &ShortKey,
		listings: &[RecoveryListing],
	) -> Result<(), NodeError> {
		self.syncing.introduced(peer, listings)
	}

	fn agreed(&mut self, peer: &ShortKey, spaces: &BTreeSet<SpaceId>) -> Result<(), NodeError> {
		self.syncing.agreed(peer, spaces)
	}

	fn drafts(&self, space: SpaceId, id: &Hash) -> Result<Option<Vec<u8>>, NodeError> {
		self.syncing.drafts(space, id)
	}

	fn receive_drafts(&mut self, space: SpaceId, record: Vec<u8>) -> Result<bool, NodeError> {
		self.syncing.receive_drafts(space, record)
	}

	fn prepare(&mut self, space: SpaceId) -> Result<(), NodeError> {
		self.syncing.prepare(space)
	}

	fn holdings(&self, space: SpaceId) -> Result<Vec<Holding>, NodeError> {
		let mut holdings = self.syncing.holdings(space)?;
		if space == self.space {
			let held: BTreeSet<ChangeId> = holdings
				.iter()
				.filter_map(|holding| match holding {
					Holding::Change { id, .. } => Some(*id),
					_ => None,
				})
				.collect();
			let forged = self
				.forged
				.iter()
				.filter(|forged| !held.contains(&forged.parcel.id()));
			holdings.extend(forged.map(|forged| Holding::Change {
				id: forged.parcel.id(),
				millis: forged.parcel.change.timestamp().millis(),
				depth: forged.depth,
				complete: forged.parcel.payload.is_some() && !forged.parcel.keys.is_empty(),
			}));
		}
		Ok(holdings)
	}

	fn sends(&self, space: SpaceId, peer: &Peer, holding: &Holding) -> Result<bool, NodeError> {
		if let Holding::Change { id, .. } = holding
			&& self.forged.iter().any(|forged| forged.parcel.id() == *id)
		{
			return Ok(true);
		}
		self.syncing.sends(space, peer, holding)
	}

	fn wanted_blobs(
		&mut self,
		space: SpaceId,
		peer: &Peer,
		asked: &BTreeSet<Hash>,
		most: usize,
	) -> Result<Vec<Hash>, NodeError> {
		self.syncing.wanted_blobs(space, peer, asked, most)
	}

	fn sends_blobs(&self, space: SpaceId, peer: &Peer) -> Result<bool, NodeError> {
		self.syncing.sends_blobs(space, peer)
	}

	fn challenges(&mut self, space: SpaceId, peer: &ShortKey) -> Result<Vec<Challenge>, NodeError> {
		self.syncing.challenges(space, peer)
	}

	fn proved(
		&mut self,
		space: SpaceId,
		peer: &ShortKey,
		challenges: &[Challenge],
		answers: &[Option<[u8; 32]>],
	) -> Result<(), NodeError> {
		self.syncing.proved(space, peer, challenges, answers)
	}

	fn prove(
		&mut self,
		space: SpaceId,
		peer: &ShortKey,
		challenges: &[Challenge],
	) -> Result<Vec<Option<[u8; 32]>>, NodeError> {
		self.syncing.prove(space, peer, challenges)
	}

	fn parcel(
		&self,
		space: SpaceId,
		peer: &Peer,
		id: ChangeId,
	) -> Result<Option<Parcel>, NodeError> {
		if let Some(forged) = self.forged.iter().find(|forged| forged.parcel.id() == id) {
			return Ok(Some(forged.parcel.clone()));
		}
		let mut parcel = self.syncing.parcel(space, peer, id)?;
		if self.withholding.contains(&id)
			&& let Some(parcel) = &mut parcel
		{
			parcel.payload = None;
		}
		Ok(parcel)
	}

	fn blob(
		&self,
		space: SpaceId,
		sealed: &Hash,
	) -> Result<Option<(u64, BlobBytes<'_>)>, NodeError> {
		self.syncing.blob(space, sealed)
	}

	fn receive_change(
		&mut self,
		space: SpaceId,
		peer: &Peer,
		parcel: Parcel,
	) -> Result<bool, NodeError> {
		self.syncing.receive_change(space, peer, parcel)
	}

	fn receive_record_key(
		&mut self,
		space: SpaceId,
		statement: StatementId,
		key: WrappedKey,
	) -> Result<bool, NodeError> {
		self.syncing.receive_record_key(space, statement, key)
	}

	fn receive_blob_key(
		&mut self,
		space: SpaceId,
		sealed: Hash,
		key: WrappedBlobKey,
	) -> Result<bool, NodeError> {
		self.syncing.receive_blob_key(space, sealed, key)
	}

	fn receive_blob(
		&mut self,
		space: SpaceId,
		sealed: Hash,
		size: u64,
		bytes: &mut dyn Read,
	) -> Result<bool, NodeError> {
		self.syncing.receive_blob(space, sealed, size, bytes)
	}

	fn account(&self, space: SpaceId, id: &Hash) -> Result<Option<Vec<u8>>, NodeError> {
		self.syncing.account(space, id)
	}

	fn receive_account(&mut self, space: SpaceId, page: Vec<u8>) -> Result<bool, NodeError> {
		self.syncing.receive_account(space, page)
	}

	fn finish_space(&mut self, space: SpaceId, blobs_follow: bool) -> Result<(), NodeError> {
		self.syncing.finish_space(space, blobs_follow)
	}

	fn pause(&mut self) -> Result<(), NodeError> {
		self.syncing.pause()
	}
}

/// The field that an operation of a governing change states, if it governs.
fn governing_field(operation: &Operation) -> Option<String> {
	match operation {
		Operation::Assert { statement, .. } => {
			let field = statement.field.to_string();
			kinds::governing_fields().contains(&field).then_some(field)
		}
		_ => None,
	}
}

/// Runs one simulation: how often it came to each situation, and the kinds that the infected
/// device wrote.
fn simulate(seed: u64, steps: usize) -> (BTreeMap<&'static str, usize>, Kinds) {
	// A panic that does not go through the run's report, such as the engine's, still names
	// the seed.
	eprintln!("infected simulation seed {seed}");
	let mut run = Run::new(seed);
	for step in 0..steps {
		run.step(step);
	}
	run.finish();
	let folders = run.folders();
	let situations = std::mem::take(&mut run.seen);
	let wrote = std::mem::take(&mut run.wrote);
	drop(run);
	for folder in folders {
		let _ = std::fs::remove_dir_all(folder);
	}
	(situations, wrote)
}

#[test]
fn honest_devices_keep_their_guarantees_whatever_an_infected_one_sends() {
	let variable = |name: &str| {
		std::env::var(name)
			.ok()
			.map(|value| value.parse::<u64>().expect("a number"))
	};
	if let Some(seed) = variable("NIBKEEP_SIMULATION_SEED") {
		simulate(seed, STEPS);
		return;
	}
	let mut situations: BTreeMap<&str, usize> = BTreeMap::new();
	let runs = variable("NIBKEEP_SIMULATION_RUNS").unwrap_or(RUNS);
	let first = variable("NIBKEEP_SIMULATION_FIRST_SEED")
		.or_else(|| variable("NIBKEEP_SIMULATION_RUN").map(|run| run * runs))
		.unwrap_or(0);
	// The runs go side by side, a few at a time, each in folders of its own.
	let next = std::sync::atomic::AtomicU64::new(first);
	let workers = std::thread::available_parallelism()
		.map_or(1, usize::from)
		.min(8);
	let reports: Vec<Vec<(BTreeMap<&str, usize>, Kinds)>> = std::thread::scope(|scope| {
		let handles: Vec<_> = (0..workers)
			.map(|_| {
				scope.spawn(|| {
					let mut reports = Vec::new();
					loop {
						let seed = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
						if seed >= first + runs {
							return reports;
						}
						reports.push(simulate(seed, STEPS));
					}
				})
			})
			.collect();
		handles
			.into_iter()
			.map(|handle| {
				handle
					.join()
					.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
			})
			.collect()
	});
	let mut wrote = Kinds::new();
	for (seen, by_run) in reports.into_iter().flatten() {
		for (situation, count) in seen {
			*situations.entry(situation).or_default() += count;
		}
		wrote.extend(by_run);
	}
	println!("situations: {situations:#?}");
	let missed: Vec<&str> = SITUATIONS
		.into_iter()
		.filter(|situation| !situations.contains_key(situation))
		.collect();
	assert!(missed.is_empty(), "the runs never came to: {missed:?}");
	println!("the infected device wrote: {wrote:#?}");
	let unwritten: Vec<&str> = WRITTEN
		.into_iter()
		.filter(|kind| !wrote.contains(*kind))
		.collect();
	assert!(
		unwritten.is_empty(),
		"the infected device never wrote: {unwritten:?}"
	);
}
