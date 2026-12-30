//! Every small case of a few devices and changes, in every order of arrival, on logs in
//! memory: what a log shows, against what is right by [what always holds], rules 1, 2, 8, 9
//! and 10. What is right is reckoned here with sets, from the specification, without the
//! engine's code.
//!
//! A case that fails is named in the failure. To run it alone, and see each of its steps, set
//! `NIBKEEP_SMALL_CASE` to its name:
//!
//! ```sh
//! NIBKEEP_SMALL_CASE='…' cargo test -p nibkeep-log --test tests -- small_cases:: --nocapture
//! ```
//!
//! Each kind of case has a test of the smallest ones, which takes seconds, and a larger one that
//! is ignored, for a release build:
//!
//! ```sh
//! cargo test --release -p nibkeep-log --test tests -- --ignored small_cases::
//! ```
//!
//! [what always holds]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/log.md#13-what-always-holds

mod blob_keys;
mod plain_values;
mod purges;
mod secrets;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Display, Formatter};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::common::{self, DRIFT, listing, making_member};
use nibkeep_base::{EntityId, SpaceId};
use nibkeep_crypto::{DecryptionKey, EncryptionKey, SigningKey};
use nibkeep_log::{Change, ChangeId, Draft, Log, Parcel, Payload, SpaceKeys};
use nibkeep_model::storage::Infallibly;
use nibkeep_model::{Operation, Value, fields};
use nibkeep_testkit::{TestRng, millis_at};
use nibkeep_time::{Clock, Timestamp};

/// The secret field of the cases.
const PASSWORD: &str = "org.example.password";

/// When the space of the cases is made. Their changes come [`LATER`] after it and more.
fn start() -> u64 {
	millis_at("2026-12-01", 9, 0)
}

const LATER: u64 = 100_000;

/// The wall clock of whoever receives the changes of a case.
fn received() -> u64 {
	start() + 10 * LATER
}

/// Who writes in the cases.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Who {
	/// The founder, an admin.
	Admin,
	Editor,
	Viewer,
	/// The admin's AI agent, where the space allows AI agents.
	Agent,
	/// A device of the admin's, revoked.
	Lost,
	/// A device that nobody listed.
	Stranger,
}

impl Who {
	const ALL: [Self; 6] = [
		Self::Admin,
		Self::Editor,
		Self::Viewer,
		Self::Agent,
		Self::Lost,
		Self::Stranger,
	];
}

impl Display for Who {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		formatter.write_str(match self {
			Self::Admin => "admin",
			Self::Editor => "editor",
			Self::Viewer => "viewer",
			Self::Agent => "agent",
			Self::Lost => "lost",
			Self::Stranger => "stranger",
		})
	}
}

/// The space that a case starts with: its keys, those of everyone who writes in it, and in a
/// space with members, the changes that say who they are. In a space without, where no change
/// governs, whatever anyone writes counts, and a replica takes no time to make.
struct Space {
	id: SpaceId,
	/// With the secrets.
	keys: SpaceKeys,
	/// Without the secrets.
	locked: SpaceKeys,
	signing: Vec<SigningKey>,
	encryption: Vec<EncryptionKey>,
	/// The changes that every case starts with, in their order.
	base: Vec<Parcel>,
	/// How many of them came before the lost device was revoked.
	before_revocation: usize,
	/// The editor's record.
	editor: EntityId,
}

impl Space {
	fn new(members: bool, rng: &mut TestRng) -> Self {
		let id = rng.space_id();
		let locked = SpaceKeys::new(0, rng.key());
		let mut keys = locked.clone();
		keys.insert_secrets(0, rng.key());
		let signing = Who::ALL.map(|_| rng.signing_key()).into();
		let encryption = (Who::ALL.iter())
			.map(|_| DecryptionKey::generate(rng).encryption_key())
			.collect();
		let editor = rng.entity_id();
		let mut space = Self {
			id,
			keys,
			locked,
			signing,
			encryption,
			base: Vec::new(),
			before_revocation: 0,
			editor,
		};
		if members {
			space.take_members(rng);
		}
		space
	}

	/// Makes the changes that say who everyone is.
	fn take_members(&mut self, rng: &mut TestRng) {
		let space = self;
		let editor = space.editor;
		let [admin, viewer] = [(); 2].map(|()| rng.entity_id());
		let mut founding = making_member(rng, admin, "admin");
		founding.extend(space.listing(rng, Who::Admin, admin));
		space.found(rng, founding);
		// An invitation makes the record of the member whose replica it lists.
		let mut inviting = making_member(rng, editor, "editor");
		inviting.extend(space.listing(rng, Who::Editor, editor));
		inviting.extend(making_member(rng, viewer, "viewer"));
		inviting.extend(space.listing(rng, Who::Viewer, viewer));
		let allowing = Value::Boolean(true);
		let about = rng.entity_id();
		inviting.push(common::assert(rng, about, fields::AI_AGENTS, allowing));
		space.found(rng, inviting);
		let mut own = space.listing(rng, Who::Agent, admin);
		own.extend(space.listing(rng, Who::Lost, admin));
		space.found(rng, own);
		space.before_revocation = space.base.len();
		let lost = space.key(Who::Lost).verifying_key();
		let record = nibkeep_governance::replica_record(space.id, &lost);
		let revoked = Value::Text(lost.to_text());
		let revoking = common::assert(rng, record, fields::REVOKED, revoked);
		space.found(rng, vec![revoking]);
		let log = space.replica();
		for parcel in &space.base {
			let id = parcel.id();
			assert!(!log.is_set_aside(id).infallible(), "the space is made well");
		}
	}

	fn key(&self, who: Who) -> &SigningKey {
		&self.signing[who as usize]
	}

	fn listing(&self, rng: &mut TestRng, who: Who, member: EntityId) -> Vec<Operation> {
		let keys = (&self.signing[who as usize], &self.encryption[who as usize]);
		listing(rng, self.id, keys, (member, who == Who::Agent))
	}

	/// The admin's next change of those that every case starts with.
	fn found(&mut self, rng: &mut TestRng, operations: Vec<Operation>) {
		let mut log = self.replica();
		let wall = start() + 1_000 * self.base.len() as u64;
		let parcel = (log.commit(
			&self.signing[Who::Admin as usize],
			&self.keys,
			operations,
			wall,
			rng,
		))
		.expect("commits");
		self.base.push(parcel);
	}

	/// A replica that has what every case starts with.
	fn replica(&self) -> Log {
		self.replica_with(&self.base)
	}

	/// A replica that has these changes of those that every case starts with.
	fn replica_with(&self, base: &[Parcel]) -> Log {
		let mut log = Log::new(self.id, Clock::new(DRIFT));
		log.set_secret_fields([common::field(PASSWORD)]);
		for parcel in base {
			log.restore(parcel.clone(), &self.keys, false)
				.expect("takes it back");
		}
		log
	}

	/// A replica on which `who` writes, that has the changes of the space that they know and
	/// `known`, with their record keys. The lost device does not know that it was revoked, unless
	/// it knows a change that does.
	fn maker(&self, who: Who, known: &[Made]) -> Log {
		let mut log = if who == Who::Lost && known.is_empty() {
			self.replica_with(&self.base[..self.before_revocation])
		} else {
			self.replica()
		};
		for made in known {
			made.give(&mut log, &self.keys);
		}
		log
	}

	/// The change that `who` commits on the replica `log`, with `keys`, `after` milliseconds into
	/// the case.
	fn commit(
		&self,
		who: Who,
		(log, keys): (&mut Log, &SpaceKeys),
		operations: Vec<Operation>,
		after: u64,
		rng: &mut TestRng,
	) -> Parcel {
		(log.commit(self.key(who), keys, operations, at(after), rng)).expect("commits")
	}

	/// The change of `draft`, signed by `who`.
	fn sign(&self, who: Who, draft: &Draft, rng: &mut TestRng) -> Parcel {
		Change::create(self.id, &self.keys, self.key(who), draft, rng)
	}
}

/// The wall clock `after` milliseconds into a case.
fn at(after: u64) -> u64 {
	start() + LATER + after
}

/// The draft of a change that builds on what `log` has, `after` milliseconds into the case.
fn draft(log: &Log, after: u64) -> Draft {
	let parents = log.heads().infallible();
	Draft::new(parents, Timestamp::new(at(after), 0), Payload::default())
}

/// A change that somebody made, with the wrapped record keys of what it seals.
#[derive(Clone)]
struct Made {
	parcel: Parcel,
	record_keys: Vec<(nibkeep_base::StatementId, nibkeep_log::WrappedKey)>,
}

impl Made {
	fn id(&self) -> ChangeId {
		self.parcel.id()
	}

	/// Gives `log` all of it, as another replica that kept it does.
	fn give(&self, log: &mut Log, keys: &SpaceKeys) {
		(log.receive(self.parcel.clone(), keys, received())).expect("takes the change");
		for (statement, wrapped) in &self.record_keys {
			(log.receive_wrapped_key(*statement, wrapped.clone(), keys)).expect("takes the key");
		}
	}
}

impl From<Parcel> for Made {
	fn from(parcel: Parcel) -> Self {
		Self {
			parcel,
			record_keys: Vec::new(),
		}
	}
}

/// The variable that names the one case to run.
const ALONE: &str = "NIBKEEP_SMALL_CASE";

fn is_one_alone() -> bool {
	std::env::var_os(ALONE).is_some()
}

/// How many of the cases that failed are told.
const TOLD: usize = 10;

/// Checks every one of `cases`, which are `count`, in a few threads, and fails with the first
/// that `check` finds wrong. It tells each step to the function it is given, which prints it
/// where the case is the one that is to run alone.
fn check_all<Case: Display + Sync>(
	cases: &[Case],
	count: usize,
	check: impl Fn(&Case, &dyn Fn(&str)) -> Result<(), String> + Sync,
) {
	if let Ok(alone) = std::env::var(ALONE) {
		for case in cases.iter().filter(|case| case.to_string() == alone) {
			eprintln!("{case}");
			let checked = check(case, &|step| eprintln!("    {step}"));
			assert_eq!(checked, Ok(()), "{case}");
		}
		return;
	}
	let (next, failed) = (AtomicUsize::new(0), Mutex::new(BTreeMap::new()));
	let threads = std::thread::available_parallelism().map_or(1, |all| all.get().div_ceil(2));
	std::thread::scope(|scope| {
		for _ in 0..threads {
			scope.spawn(|| {
				while let Some((at, case)) = {
					let at = next.fetch_add(1, Ordering::Relaxed);
					cases.get(at).map(|case| (at, case))
				} {
					if let Err(wrong) = check(case, &|_| {}) {
						(failed.lock().expect("no panic"))
							.insert(at, format!("{case}\n    {wrong}"));
					}
				}
			});
		}
	});
	let failed = failed.into_inner().expect("no panic");
	assert!(
		failed.is_empty(),
		"{} of {} cases failed, such as:\n{}",
		failed.len(),
		cases.len(),
		(failed.into_values().take(TOLD).collect::<Vec<String>>()).join("\n")
	);
	assert_eq!(cases.len(), count, "as many cases as the test says");
}

/// Every order of the numbers below `count`.
fn orders(count: usize) -> Vec<Vec<usize>> {
	let mut orders = vec![Vec::new()];
	for next in 0..count {
		orders = (orders.iter())
			.flat_map(|order| {
				(0..=order.len()).map(move |place| {
					let mut longer: Vec<usize> = order.clone();
					longer.insert(place, next);
					longer
				})
			})
			.collect();
	}
	orders
}

/// Every order of `items`, but for those that differ only in which of the ones that are `alike`
/// comes first.
fn arrange<Item: Copy>(items: &[Item], alike: impl Fn(&Item, &Item) -> bool) -> Vec<Vec<Item>> {
	let mut arranged: Vec<Vec<usize>> = vec![Vec::new()];
	for _ in items {
		arranged = (arranged.iter())
			.flat_map(|order| {
				let left = |at: &usize| !order.contains(at);
				let first = |at: &usize| {
					!(0..*at).any(|other| left(&other) && alike(&items[other], &items[*at]))
				};
				let next = (0..items.len()).filter(left).filter(first);
				(next.map(|at| order.iter().copied().chain([at]).collect()))
					.collect::<Vec<Vec<usize>>>()
			})
			.collect();
	}
	let order = |order: Vec<usize>| order.into_iter().map(|at| items[at]).collect();
	arranged.into_iter().map(order).collect()
}

/// Every set of at most `most` of the numbers below `count` that holds what each of them needs.
fn sets(
	count: usize,
	most: usize,
	needs: impl Fn(usize) -> BTreeSet<usize>,
) -> Vec<BTreeSet<usize>> {
	let mut sets = vec![BTreeSet::new()];
	for next in 0..count {
		let with: Vec<BTreeSet<usize>> = (sets.iter())
			.filter(|set| set.len() < most)
			.map(|set| set.iter().copied().chain([next]).collect())
			.collect();
		sets.extend(with);
	}
	sets.retain(|set| set.iter().all(|&each| needs(each).is_subset(set)));
	sets
}
