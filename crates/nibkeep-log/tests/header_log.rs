//! The log of a space as a relay keeps it, without keys: it takes every change that a device
//! with the keys takes, in every order, destroys nothing, and rejects what headers decide.

mod corpus;

use std::borrow::Cow;
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;

use nibkeep_base::{Hash, SpaceId, StatementId};
use nibkeep_crypto::SigningKey;
use nibkeep_log::{
	Change, ChangeId, Draft, HeaderLog, HeaderReceived, HeaderStatus, HeaderStore, HeaderVerdict,
	Kind, Log, LogError, MAX_WAIT_MILLIS, MAX_WAITING_PER_UPLOADER, MemoryHeaderStore, Parcel,
	Payload, PayloadFate, Purges, Received, Rejection, SealedPayload, SpaceKeys, Uploader,
	WaitingChange,
};
use nibkeep_model::storage::Infallibly;
use nibkeep_testkit::{TestRng, millis_at};
use nibkeep_time::{Clock, ClockError, Timestamp};

use corpus::{Corpus, DRIFT, Item, Which};

/// The most passes over a corpus: a sync offers again what was refused.
const MAX_PASSES: usize = 12;

/// Where a change stands in a log, with or without keys.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Seen {
	Accepted,
	Waiting,
	Rejected(LogError),
	/// Refused, or never received.
	NotKept,
}

fn seen_by_device(log: &Log, id: ChangeId) -> Seen {
	if let Some(error) = log.rejected().get(&id) {
		return Seen::Rejected(error.clone());
	}
	if log.change(id).infallible().is_some() {
		return Seen::Accepted;
	}
	if log.contains(id).infallible() {
		return Seen::Waiting;
	}
	Seen::NotKept
}

fn seen_by_header_log(log: &HeaderLog, id: ChangeId) -> Seen {
	match log.status(id).infallible() {
		Some(HeaderStatus::Accepted) => Seen::Accepted,
		Some(HeaderStatus::Waiting { .. }) => Seen::Waiting,
		Some(HeaderStatus::Rejected(why)) => Seen::Rejected(why.into()),
		None => Seen::NotKept,
	}
}

/// A device with the keys and a relay without them, with their logs of a corpus's space
/// and of its group, if any.
struct Replicas {
	device_space: Log,
	device_group: Option<Log>,
	relay_space: HeaderLog,
	relay_group: Option<HeaderLog>,
	space_keys: SpaceKeys,
	group_keys: Option<SpaceKeys>,
}

impl Replicas {
	fn new(corpus: &Corpus) -> Self {
		let device = |id, root| {
			let mut log = Log::new(id, Clock::new(DRIFT));
			log.expect_governed();
			log.expect_roots([root]);
			log
		};
		Self {
			device_space: device(corpus.space.id, corpus.space.root),
			device_group: corpus
				.group
				.as_ref()
				.map(|group| device(group.id, group.root)),
			relay_space: HeaderLog::new(corpus.space.id, corpus.space.root, DRIFT),
			relay_group: corpus
				.group
				.as_ref()
				.map(|group| HeaderLog::new(group.id, group.root, DRIFT)),
			space_keys: corpus.space.keys.clone(),
			group_keys: corpus.group.as_ref().map(|group| group.keys.clone()),
		}
	}

	fn device(&self, which: Which) -> &Log {
		match which {
			Which::Space => &self.device_space,
			Which::Group => self.device_group.as_ref().expect("a group"),
		}
	}

	fn relay(&self, which: Which) -> &HeaderLog {
		match which {
			Which::Space => &self.relay_space,
			Which::Group => self.relay_group.as_ref().expect("a group"),
		}
	}

	/// Both receive an item; the device follows the group after each change of it.
	fn receive(&mut self, item: &Item, wall: u64) -> HeaderReceived {
		let (device, keys, relay) = match item.which {
			Which::Space => (
				&mut self.device_space,
				&self.space_keys,
				&mut self.relay_space,
			),
			Which::Group => (
				self.device_group.as_mut().expect("a group"),
				self.group_keys.as_ref().expect("a group"),
				self.relay_group.as_mut().expect("a group"),
			),
		};
		let answer = device.receive(item.parcel.clone(), keys, wall);
		let uploader = Uploader::from(item.parcel.change.author());
		let received = relay
			.receive(
				item.parcel.change.clone(),
				item.parcel.payload.clone(),
				uploader,
				wall,
			)
			.infallible();
		if item.which == Which::Group
			&& matches!(answer, Ok(Received::Accepted(_) | Received::Completed))
		{
			let group = self.device_group.as_ref().expect("a group");
			let followed = group
				.followed(self.group_keys.as_ref().expect("a group"))
				.expect("reads the group");
			self.device_space
				.follow(vec![followed], &self.space_keys)
				.expect("follows the group");
		}
		received
	}

	fn seen(&self, item: &Item) -> (Seen, Seen) {
		(
			seen_by_device(self.device(item.which), item.id()),
			seen_by_header_log(self.relay(item.which), item.id()),
		)
	}
}

/// What the header log's answer says agrees with where the changes now stand.
fn check_answer(relay: &HeaderLog, item: &Item, received: &HeaderReceived) {
	let id = item.id();
	match &received.verdict {
		HeaderVerdict::Accepted => assert_eq!(received.accepted.first(), Some(&id)),
		HeaderVerdict::Rejected(why) if !received.rejected.is_empty() => {
			assert_eq!(received.rejected[0], (id, *why));
		}
		HeaderVerdict::Refused(_) => assert_eq!(relay.status(id).infallible(), None),
		_ => assert_eq!(received.accepted, Vec::<ChangeId>::new()),
	}
	for &accepted in &received.accepted {
		assert_eq!(
			relay.status(accepted).infallible(),
			Some(HeaderStatus::Accepted)
		);
	}
	for &(rejected, why) in &received.rejected {
		assert_eq!(
			relay.status(rejected).infallible(),
			Some(HeaderStatus::Rejected(why))
		);
		assert_eq!(relay.payload(rejected).infallible(), None);
	}
	if received.payload == PayloadFate::Kept {
		assert_eq!(relay.payload(id).infallible(), item.parcel.payload);
	}
}

/// What the header log must make of each change of the corpora in the end: what its
/// header refuses or rejects, and else accepted.
fn expected(label: &str) -> Seen {
	match label {
		"bad-signature" | "far-future" | "mixed-governing" => Seen::NotKept,
		"governing-epoch" => Seen::Rejected(LogError::GoverningEpoch),
		"not-after-parents" => Seen::Rejected(LogError::NotAfterParents),
		"purges-governing" | "purges-not-ancestor" => Seen::Rejected(LogError::InvalidPurge),
		"second-root" => Seen::Rejected(LogError::SecondRoot),
		"ungoverned-root" => Seen::Rejected(LogError::UngovernedRoot),
		"child-of-rejected"
		| "grandchild-of-rejected"
		| "child-of-not-after"
		| "grandchild-of-not-after" => Seen::Rejected(LogError::RejectedParent),
		_ => Seen::Accepted,
	}
}

/// The relay never refuses or rejects what the device accepts, and never refuses what the
/// device keeps waiting. It may reject a change that the device keeps waiting, for a parent
/// that the device refused as an outsider's until its listing came: the device rejects it
/// too once it has that parent, which [`feed`] checks in the end.
fn check_kept(name: &str, item: &Item, (device, relay): &(Seen, Seen)) {
	let kept = match device {
		Seen::Accepted => *relay == Seen::Accepted,
		Seen::Waiting => *relay != Seen::NotKept,
		Seen::Rejected(_) | Seen::NotKept => true,
	};
	assert!(
		kept,
		"{name}: the device has {} as {device:?}, the relay as {relay:?}",
		item.label
	);
}

/// Feeds the corpus to a device and a relay in `order`, again and again as syncs offer
/// again what was refused, until nothing changes, and checks what the relay made of it.
fn feed(corpus: &Corpus, name: &str, order: &[usize]) {
	let mut replicas = Replicas::new(corpus);
	let mut last: Option<Vec<(Seen, Seen)>> = None;
	for _ in 0..MAX_PASSES {
		for &at in order {
			let item = &corpus.items[at];
			let received = replicas.receive(item, corpus.wall);
			check_answer(replicas.relay(item.which), item, &received);
			check_kept(name, item, &replicas.seen(item));
		}
		let now: Vec<(Seen, Seen)> = corpus
			.items
			.iter()
			.map(|item| replicas.seen(item))
			.collect();
		for (item, seen) in corpus.items.iter().zip(&now) {
			check_kept(name, item, seen);
		}
		if last.as_ref() == Some(&now) {
			break;
		}
		last = Some(now);
	}
	for item in &corpus.items {
		let (device, relay) = replicas.seen(item);
		assert_eq!(relay, expected(item.label), "{name}: {}", item.label);
		// It rejects exactly what the device rejects, in these corpora.
		assert_eq!(
			matches!(device, Seen::Rejected(_)),
			matches!(relay, Seen::Rejected(_)),
			"{name}: {} is {device:?} on the device, {relay:?} on the relay",
			item.label
		);
		if let Seen::Rejected(error) = &device {
			assert_eq!(
				&relay,
				&Seen::Rejected(error.clone()),
				"{name}: {}",
				item.label
			);
		}
		// It keeps every payload of the change that it holds, also those that purges
		// destroyed on the device, and no other.
		let held = replicas.relay(item.which).payload(item.id()).infallible();
		if relay == Seen::Accepted {
			let right = corpus
				.items
				.iter()
				.find(|other| other.id() == item.id() && other.right_payload());
			assert_eq!(
				held,
				right.and_then(|right| right.parcel.payload.clone()),
				"{name}: the payload of {}",
				item.label
			);
		} else {
			assert_eq!(held, None, "{name}: the payload of {}", item.label);
		}
		if replicas
			.device(item.which)
			.is_change_purged(item.id())
			.infallible()
		{
			assert!(held.is_some(), "{name}: {} was purged", item.label);
		}
	}
	// Nothing waits for good.
	assert_eq!(replicas.relay_space.store().waiting_count(), 0, "{name}");
	if let Some(group) = &replicas.relay_group {
		assert_eq!(group.store().waiting_count(), 0, "{name}");
	}
}

/// A small, repeatable random generator for the shuffled orders.
struct SplitMix(u64);

impl SplitMix {
	fn next(&mut self) -> u64 {
		self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
		let mut z = self.0;
		z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
		z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
		z ^ (z >> 31)
	}
}

/// The orders: as made, reversed, by change ID, the first changes first and then the rest
/// reversed, and a dozen shuffles.
fn orders(corpus: &Corpus) -> Vec<(String, Vec<usize>)> {
	let count = corpus.items.len();
	let made: Vec<usize> = (0..count).collect();
	let reverse: Vec<usize> = made.iter().rev().copied().collect();
	let mut by_id = made.clone();
	by_id.sort_by_key(|&at| (corpus.items[at].id(), at));
	let is_root =
		|at: &usize| ["root", "group-root", "space-root"].contains(&corpus.items[*at].label);
	let mut roots_first: Vec<usize> = made.iter().copied().filter(is_root).collect();
	roots_first.extend(reverse.iter().copied().filter(|at| !is_root(at)));
	let mut orders = vec![
		("made".to_owned(), made),
		("reverse".to_owned(), reverse),
		("by-id".to_owned(), by_id),
		("roots-first".to_owned(), roots_first),
	];
	for seed in 1..=12 {
		let mut order: Vec<usize> = (0..count).collect();
		let mut random = SplitMix(seed);
		for at in (1..count).rev() {
			let other = usize::try_from(random.next() % (at as u64 + 1)).expect("fits");
			order.swap(at, other);
		}
		orders.push((format!("random-{seed}"), order));
	}
	orders
}

#[test]
fn takes_what_a_device_takes_in_every_order_of_a_family() {
	let corpus = corpus::family();
	for (name, order) in orders(&corpus) {
		feed(&corpus, &name, &order);
	}
}

#[test]
fn takes_what_a_device_takes_in_every_order_of_a_space_that_follows_a_group() {
	let corpus = corpus::groups();
	for (name, order) in orders(&corpus) {
		feed(&corpus, &name, &order);
	}
}

/// A space whose changes one key signs, as the unit tests below make them.
struct Space {
	rng: TestRng,
	id: SpaceId,
	keys: SpaceKeys,
	author: SigningKey,
	now: u64,
	root: Parcel,
}

impl Space {
	fn new(seed: &str) -> Self {
		let mut rng = TestRng::new(seed);
		let id = rng.space_id();
		let keys = SpaceKeys::new(0, rng.key());
		let author = rng.signing_key();
		let now = millis_at("2026-12-15", 9, 0);
		let mut draft = Draft::new([], Timestamp::new(now, 0), Payload::default());
		draft.kind = Kind::Governing;
		let root = Change::create(id, &keys, &author, &draft, &mut rng);
		Self {
			rng,
			id,
			keys,
			author,
			now,
			root,
		}
	}

	fn log(&self) -> HeaderLog {
		HeaderLog::new(self.id, self.root.id(), DRIFT)
	}

	/// A change made with `draft`, a second after the last.
	fn make(&mut self, mut draft: Draft) -> Parcel {
		self.now += 1_000;
		draft.timestamp = Timestamp::new(self.now, 0);
		Change::create(self.id, &self.keys, &self.author, &draft, &mut self.rng)
	}

	/// An ordinary change on `parents`.
	fn on(&mut self, parents: &[ChangeId]) -> Parcel {
		self.make(Draft::new(
			parents.iter().copied(),
			Timestamp::new(0, 0),
			Payload::default(),
		))
	}

	/// An ordinary change on `parents` that purges `purges`.
	fn purging(&mut self, parents: &[ChangeId], purges: Purges) -> Parcel {
		let mut draft = Draft::new(
			parents.iter().copied(),
			Timestamp::new(0, 0),
			Payload::default(),
		);
		draft.purges = purges;
		self.make(draft)
	}

	/// A change that waits for a parent that never comes.
	fn orphan(&mut self) -> Parcel {
		let parent = ChangeId::from_hash(Hash::of(&self.now.to_le_bytes()));
		self.on(&[parent])
	}

	fn wall(&self) -> u64 {
		self.now + 60_000
	}
}

fn uploader(byte: u8) -> Uploader {
	Uploader([byte; 32])
}

/// Receives a parcel from `from`.
fn send<S: HeaderStore>(
	log: &mut HeaderLog<S>,
	parcel: &Parcel,
	from: Uploader,
	wall: u64,
) -> HeaderReceived {
	log.receive(parcel.change.clone(), parcel.payload.clone(), from, wall)
		.expect("reads and writes")
}

fn ids(parcels: &[&Parcel]) -> Vec<ChangeId> {
	parcels.iter().map(|parcel| parcel.id()).collect()
}

#[test]
fn refuses_more_waiting_changes_than_an_uploader_may_send() {
	let mut space = Space::new("waiting limit");
	let mut log = space.log();
	log.limit_waiting(3);
	let (a, b) = (uploader(1), uploader(2));
	let root = space.root.clone();
	let parent = space.on(&[root.id()]);
	let children: Vec<Parcel> = (0..4).map(|_| space.on(&[parent.id()])).collect();
	let wall = space.wall();
	for child in &children[..3] {
		assert_eq!(
			send(&mut log, child, a, wall).verdict,
			HeaderVerdict::Waiting
		);
	}
	let refused = send(&mut log, &children[3], a, wall);
	assert_eq!(
		refused.verdict,
		HeaderVerdict::Refused(LogError::TooManyWaiting)
	);
	assert_eq!(refused.payload, PayloadFate::NotTaken);
	assert!(!log.is_held(children[3].id()).infallible());
	// Another uploader's changes wait on.
	let other = space.on(&[parent.id()]);
	assert_eq!(
		send(&mut log, &other, b, wall).verdict,
		HeaderVerdict::Waiting
	);
	// Once the parents come, what waited is accepted, and the refused change is taken.
	send(&mut log, &root, a, wall);
	let accepted = send(&mut log, &parent, b, wall);
	assert_eq!(accepted.accepted.len(), 5);
	assert_eq!(accepted.accepted[0], parent.id());
	assert_eq!(log.store().waiting_count(), 0);
	let taken = send(&mut log, &children[3], a, wall);
	assert_eq!(taken.verdict, HeaderVerdict::Accepted);
}

#[test]
fn takes_ten_thousand_waiting_changes_of_one_uploader() {
	let mut space = Space::new("ten thousand");
	let a = uploader(1);
	// The store counts as many waiting changes of `a` as signing would take a minute for.
	let store = Counting {
		more_waiting: (a, MAX_WAITING_PER_UPLOADER - 2),
		..Counting::default()
	};
	let mut log = HeaderLog::with_store(space.id, space.root.id(), DRIFT, store);
	let orphans: Vec<Parcel> = (0..3).map(|_| space.orphan()).collect();
	let wall = space.wall();
	for orphan in &orphans[..2] {
		assert_eq!(
			send(&mut log, orphan, a, wall).verdict,
			HeaderVerdict::Waiting
		);
	}
	assert_eq!(
		send(&mut log, &orphans[2], a, wall).verdict,
		HeaderVerdict::Refused(LogError::TooManyWaiting)
	);
	assert_eq!(
		send(&mut log, &orphans[2], uploader(2), wall).verdict,
		HeaderVerdict::Waiting
	);
}

#[test]
fn drops_a_change_that_waited_thirty_days() {
	let mut space = Space::new("thirty days");
	let mut log = space.log();
	let a = uploader(1);
	let root = space.root.clone();
	let parent = space.on(&[root.id()]);
	let child = space.on(&[parent.id()]);
	let grandchild = space.on(&[child.id()]);
	let came = space.wall();
	send(&mut log, &root, a, came);
	send(&mut log, &child, a, came);
	let later = came + 1_000;
	send(&mut log, &grandchild, a, later);
	assert_eq!(
		log.status(child.id()).infallible(),
		Some(HeaderStatus::Waiting {
			uploader: a,
			since: came
		})
	);
	assert!(log.payload(child.id()).infallible().is_some());

	assert_eq!(
		log.expired(came + MAX_WAIT_MILLIS - 1).infallible(),
		Vec::<ChangeId>::new()
	);
	assert_eq!(
		log.expired(later + MAX_WAIT_MILLIS).infallible(),
		ids(&[&child, &grandchild])
	);
	assert_eq!(
		log.drop_expired(came + MAX_WAIT_MILLIS).infallible(),
		ids(&[&child])
	);
	// Dropped, not rejected: its payload goes, and it is taken again.
	assert_eq!(log.status(child.id()).infallible(), None);
	assert_eq!(log.payload(child.id()).infallible(), None);
	assert_eq!(log.store().waiting_from(a).infallible(), 1);
	// What waits on it waits on, until it expires too.
	assert!(log.is_held(grandchild.id()).infallible());
	let again = came + MAX_WAIT_MILLIS + 5_000;
	assert_eq!(
		send(&mut log, &child, a, again).verdict,
		HeaderVerdict::Waiting
	);
	let accepted = send(&mut log, &parent, a, again);
	assert_eq!(accepted.accepted, ids(&[&parent, &child, &grandchild]));
	assert_eq!(
		log.drop_expired(u64::MAX).infallible(),
		Vec::<ChangeId>::new()
	);
	assert!(!log.drop_waiting(child.id()).infallible());
}

#[test]
fn drops_a_payload_that_is_not_the_changes() {
	let mut space = Space::new("payloads");
	let mut log = space.log();
	let a = uploader(1);
	let root = space.root.clone();
	let wall = space.wall();
	let first = send(&mut log, &root, a, wall);
	assert_eq!(first.payload, PayloadFate::Kept);
	let change = space.on(&[root.id()]);
	let other = space.on(&[root.id()]);
	let wrong = Parcel {
		payload: other.payload.clone(),
		..change.clone()
	};
	let received = send(&mut log, &wrong, a, wall);
	assert_eq!(received.verdict, HeaderVerdict::Accepted);
	assert_eq!(received.payload, PayloadFate::Dropped);
	assert_eq!(log.payload(change.id()).infallible(), None);
	// The right one, with the change again, or alone.
	let again = send(&mut log, &change, a, wall);
	assert_eq!(again.verdict, HeaderVerdict::Held);
	assert_eq!(again.payload, PayloadFate::Kept);
	assert_eq!(log.payload(change.id()).infallible(), change.payload);
	let payload = change.payload.clone().expect("a payload");
	assert_eq!(
		log.receive_payload(change.id(), &payload).infallible(),
		PayloadFate::Duplicate
	);
	let other_payload = other.payload.clone().expect("a payload");
	assert_eq!(
		log.receive_payload(other.id(), &other_payload).infallible(),
		PayloadFate::NotTaken
	);
	// A waiting change's payload alike.
	let child = space.on(&[other.id()]);
	let wrong_child = Parcel {
		payload: change.payload.clone(),
		..child.clone()
	};
	let waiting = send(&mut log, &wrong_child, a, wall);
	assert_eq!(waiting.verdict, HeaderVerdict::Waiting);
	assert_eq!(waiting.payload, PayloadFate::Dropped);
	assert_eq!(
		log.receive_payload(child.id(), &payload).infallible(),
		PayloadFate::Dropped
	);
	let child_payload = child.payload.clone().expect("a payload");
	assert_eq!(
		log.receive_payload(child.id(), &child_payload).infallible(),
		PayloadFate::Kept
	);
	let without = send(
		&mut log,
		&Parcel {
			payload: None,
			..other.clone()
		},
		a,
		wall,
	);
	assert_eq!(without.payload, PayloadFate::Absent);
	assert_eq!(without.accepted, ids(&[&other, &child]));
	assert_eq!(log.payload(child.id()).infallible(), child.payload);
}

/// Children that came first wait on a change that is then rejected for good: they are
/// rejected with it, and nothing waits on it any more.
fn rejects_what_waits(
	log: &mut HeaderLog,
	rejected: &Parcel,
	waiting: &[&Parcel],
	why: Rejection,
	wall: u64,
) {
	let a = uploader(1);
	for child in waiting {
		assert_eq!(send(log, child, a, wall).verdict, HeaderVerdict::Waiting);
	}
	let received = send(log, rejected, a, wall);
	assert_eq!(received.verdict, HeaderVerdict::Rejected(why));
	let mut expected = vec![(rejected.id(), why)];
	expected.extend(
		waiting
			.iter()
			.map(|child| (child.id(), Rejection::RejectedParent)),
	);
	let sorted = |mut list: Vec<(ChangeId, Rejection)>| {
		list.sort();
		list
	};
	assert_eq!(sorted(received.rejected), sorted(expected));
	for child in waiting {
		assert_eq!(
			log.status(child.id()).infallible(),
			Some(HeaderStatus::Rejected(Rejection::RejectedParent))
		);
		assert_eq!(log.payload(child.id()).infallible(), None);
		// Sent again, it stays rejected.
		assert_eq!(
			send(log, child, a, wall).verdict,
			HeaderVerdict::Rejected(Rejection::RejectedParent)
		);
	}
	assert_eq!(log.store().waiting_count(), 0);
	assert_eq!(log.store().waiting_from(a).infallible(), 0);
}

#[test]
fn rejects_what_waits_on_a_change_that_its_header_rejects() {
	// A governing change of another epoch.
	let mut space = Space::new("rejected children");
	let mut log = space.log();
	let root = space.root.clone();
	let wall = space.wall() + 100_000;
	send(&mut log, &root, uploader(1), wall);
	let mut keys = space.keys.clone();
	keys.insert(7, space.rng.key());
	keys.write_with(Some(7));
	let mut draft = Draft::new(
		[root.id()],
		Timestamp::new(space.now + 1, 0),
		Payload::default(),
	);
	draft.kind = Kind::Governing;
	let epoch = Change::create(space.id, &keys, &space.author, &draft, &mut space.rng);
	let child = space.on(&[epoch.id()]);
	let grandchild = space.on(&[child.id()]);
	rejects_what_waits(
		&mut log,
		&epoch,
		&[&child, &grandchild],
		Rejection::GoverningEpoch,
		wall,
	);

	// A change on a rejected parent, which comes after its own child.
	let parent = space.on(&[epoch.id()]);
	let on_parent = space.on(&[parent.id()]);
	rejects_what_waits(
		&mut log,
		&parent,
		&[&on_parent],
		Rejection::RejectedParent,
		wall,
	);

	// A second first change, and one that does not govern the space.
	let second = space.make(Draft {
		kind: Kind::Governing,
		..Draft::new([], Timestamp::new(0, 0), Payload::default())
	});
	let on_second = space.on(&[second.id()]);
	rejects_what_waits(
		&mut log,
		&second,
		&[&on_second],
		Rejection::SecondRoot,
		space.wall(),
	);
	let ungoverned = space.on(&[]);
	let on_ungoverned = space.on(&[ungoverned.id()]);
	rejects_what_waits(
		&mut log,
		&ungoverned,
		&[&on_ungoverned],
		Rejection::UngovernedRoot,
		space.wall(),
	);
}

#[test]
fn rejects_what_waits_on_a_change_that_fails_once_its_parents_come() {
	let mut space = Space::new("rejected on release");
	let mut log = space.log();
	let a = uploader(1);
	let root = space.root.clone();
	let parent = space.on(&[root.id()]);
	// Not later than its parent.
	space.now -= 1_000;
	let early = space.on(&[parent.id()]);
	let on_early = space.on(&[early.id()]);
	let beside = space.on(&[parent.id()]);
	let wall = space.wall();
	for parcel in [&early, &on_early, &beside, &parent] {
		assert_eq!(
			send(&mut log, parcel, a, wall).verdict,
			HeaderVerdict::Waiting
		);
	}
	let received = send(&mut log, &root, a, wall);
	assert_eq!(received.verdict, HeaderVerdict::Accepted);
	let mut accepted = received.accepted.clone();
	accepted.sort();
	let mut expected = ids(&[&root, &parent, &beside]);
	expected.sort();
	assert_eq!(accepted, expected);
	let mut rejected = received.rejected;
	rejected.sort();
	let mut expected = vec![
		(early.id(), Rejection::NotAfterParents),
		(on_early.id(), Rejection::RejectedParent),
	];
	expected.sort();
	assert_eq!(rejected, expected);
	assert_eq!(log.store().waiting_count(), 0);
	assert_eq!(log.payload(early.id()).infallible(), None);
}

#[test]
fn refuses_other_changes_without_parents_until_the_first_comes() {
	let mut space = Space::new("first change");
	let mut log = space.log();
	let a = uploader(1);
	let second = space.make(Draft {
		kind: Kind::Governing,
		..Draft::new([], Timestamp::new(0, 0), Payload::default())
	});
	let ungoverned = space.on(&[]);
	let wall = space.wall();
	assert_eq!(
		send(&mut log, &second, a, wall).verdict,
		HeaderVerdict::Refused(LogError::UnexpectedRoot)
	);
	assert_eq!(
		send(&mut log, &ungoverned, a, wall).verdict,
		HeaderVerdict::Refused(LogError::UnexpectedRoot)
	);
	assert_eq!(log.status(second.id()).infallible(), None);
	let root = space.root.clone();
	assert_eq!(send(&mut log, &root, a, wall).accepted, ids(&[&root]));
	assert_eq!(
		send(&mut log, &second, a, wall).verdict,
		HeaderVerdict::Rejected(Rejection::SecondRoot)
	);
	assert_eq!(
		send(&mut log, &ungoverned, a, wall).verdict,
		HeaderVerdict::Rejected(Rejection::UngovernedRoot)
	);
	// A first change of a log that another first change founded is refused.
	let mut other = HeaderLog::new(space.id, second.id(), DRIFT);
	assert_eq!(
		send(&mut other, &root, a, wall).verdict,
		HeaderVerdict::Refused(LogError::UnexpectedRoot)
	);
	let mut elsewhere = HeaderLog::new(Space::new("elsewhere").id, root.id(), DRIFT);
	assert_eq!(
		send(&mut elsewhere, &root, a, wall).verdict,
		HeaderVerdict::Refused(LogError::OtherSpace)
	);
}

#[test]
fn refuses_a_change_from_too_far_ahead_until_its_time_comes() {
	let mut space = Space::new("clock");
	let mut log = space.log();
	let a = uploader(1);
	let root = space.root.clone();
	let wall = space.now;
	send(&mut log, &root, a, wall);
	space.now = wall + 3 * DRIFT;
	let ahead = space.on(&[root.id()]);
	let received = send(&mut log, &ahead, a, wall);
	assert!(matches!(
		received.verdict,
		HeaderVerdict::Refused(LogError::Clock(ClockError::TooFarAhead { .. }))
	));
	assert_eq!(log.status(ahead.id()).infallible(), None);
	assert_eq!(
		send(&mut log, &ahead, a, wall + 3 * DRIFT).verdict,
		HeaderVerdict::Accepted
	);
}

#[test]
fn keeps_what_a_purge_names_and_checks_only_what_it_may_name() {
	let mut space = Space::new("purges");
	let mut log = space.log();
	let a = uploader(1);
	let root = space.root.clone();
	let statement = space.rng.statement_id();
	let sealing = space.make(Draft {
		record_keys: BTreeMap::from([(statement, Hash::of(b"a record key"))]),
		..Draft::new([root.id()], Timestamp::new(0, 0), Payload::default())
	});
	let beside = space.on(&[root.id()]);
	let purge = space.purging(
		&[sealing.id()],
		Purges {
			changes: BTreeSet::from([sealing.id()]),
			statements: BTreeSet::from([statement]),
			blobs: BTreeSet::from([Hash::of(b"any blob")]),
		},
	);
	let wall = space.wall();
	for parcel in [&root, &sealing, &beside, &purge] {
		send(&mut log, parcel, a, wall);
	}
	assert_eq!(
		log.status(purge.id()).infallible(),
		Some(HeaderStatus::Accepted)
	);
	assert_eq!(log.payload(sealing.id()).infallible(), sealing.payload);
	assert_eq!(
		log.purges_of(purge.id()).infallible(),
		Some(purge.change.purges().clone())
	);
	assert_eq!(
		log.purges_of(beside.id()).infallible(),
		Some(Purges::default())
	);
	assert_eq!(
		log.restores_of(purge.id()).infallible(),
		Some(Purges::default())
	);
	assert_eq!(
		log.header(purge.id()).infallible(),
		Some(purge.change.clone())
	);

	// What a purge or a restore may not name.
	let not_ancestor = space.purging(
		&[beside.id()],
		Purges {
			statements: BTreeSet::from([statement]),
			..Purges::default()
		},
	);
	let other_statement = space.rng.statement_id();
	let unknown = space.purging(
		&[beside.id()],
		Purges {
			statements: BTreeSet::from([other_statement]),
			..Purges::default()
		},
	);
	let governing = space.purging(
		&[beside.id()],
		Purges {
			changes: BTreeSet::from([root.id()]),
			..Purges::default()
		},
	);
	let restore_and_purge = space.make(Draft {
		purges: Purges {
			changes: BTreeSet::from([sealing.id()]),
			..Purges::default()
		},
		restores: Purges {
			changes: BTreeSet::from([sealing.id()]),
			..Purges::default()
		},
		..Draft::new([purge.id()], Timestamp::new(0, 0), Payload::default())
	});
	for parcel in [&not_ancestor, &unknown, &governing, &restore_and_purge] {
		assert_eq!(
			send(&mut log, parcel, a, space.wall()).verdict,
			HeaderVerdict::Rejected(Rejection::InvalidPurge)
		);
	}
	let restore = space.make(Draft {
		restores: Purges {
			changes: BTreeSet::from([sealing.id()]),
			statements: BTreeSet::from([statement]),
			..Purges::default()
		},
		..Draft::new([purge.id()], Timestamp::new(0, 0), Payload::default())
	});
	assert_eq!(
		send(&mut log, &restore, a, space.wall()).verdict,
		HeaderVerdict::Accepted
	);
	assert_eq!(
		log.restores_of(restore.id()).infallible(),
		Some(restore.change.restores().clone())
	);
}

/// A memory store that counts how many changes an ancestry walk reads the parents of, and
/// counts more changes of one uploader waiting than it holds.
struct Counting {
	inner: MemoryHeaderStore,
	parents_read: Cell<usize>,
	more_waiting: (Uploader, usize),
}

impl Default for Counting {
	fn default() -> Self {
		Self {
			inner: MemoryHeaderStore::default(),
			parents_read: Cell::new(0),
			more_waiting: (uploader(0), 0),
		}
	}
}

impl HeaderStore for Counting {
	type Error = Infallible;

	fn accepted(&self, id: ChangeId) -> Result<Option<Cow<'_, Change>>, Infallible> {
		self.inner.accepted(id)
	}

	fn depth(&self, id: ChangeId) -> Result<Option<u64>, Infallible> {
		self.inner.depth(id)
	}

	fn parents(&self, id: ChangeId) -> Result<Option<Vec<ChangeId>>, Infallible> {
		self.parents_read.set(self.parents_read.get() + 1);
		self.inner.parents(id)
	}

	fn sealing(&self, statement: StatementId) -> Result<Vec<ChangeId>, Infallible> {
		self.inner.sealing(statement)
	}

	fn accept(&mut self, change: &Change, depth: u64) -> Result<(), Infallible> {
		self.inner.accept(change, depth)
	}

	fn rejection(&self, id: ChangeId) -> Result<Option<Rejection>, Infallible> {
		self.inner.rejection(id)
	}

	fn reject(&mut self, id: ChangeId, why: Rejection) -> Result<(), Infallible> {
		self.inner.reject(id, why)
	}

	fn waiting(&self, id: ChangeId) -> Result<Option<Cow<'_, WaitingChange>>, Infallible> {
		self.inner.waiting(id)
	}

	fn wait(&mut self, waiting: &WaitingChange) -> Result<(), Infallible> {
		self.inner.wait(waiting)
	}

	fn unwait(&mut self, id: ChangeId) -> Result<Option<WaitingChange>, Infallible> {
		self.inner.unwait(id)
	}

	fn waiting_on(&self, parent: ChangeId) -> Result<Vec<ChangeId>, Infallible> {
		self.inner.waiting_on(parent)
	}

	fn waiting_from(&self, uploader: Uploader) -> Result<usize, Infallible> {
		let (crowded, more) = self.more_waiting;
		let more = if uploader == crowded { more } else { 0 };
		Ok(self.inner.waiting_from(uploader)? + more)
	}

	fn waiting_until(&self, until: u64) -> Result<Vec<ChangeId>, Infallible> {
		self.inner.waiting_until(until)
	}

	fn payload(&self, id: ChangeId) -> Result<Option<Cow<'_, SealedPayload>>, Infallible> {
		self.inner.payload(id)
	}

	fn keep_payload(&mut self, id: ChangeId, payload: &SealedPayload) -> Result<(), Infallible> {
		self.inner.keep_payload(id, payload)
	}

	fn drop_payload(&mut self, id: ChangeId) -> Result<(), Infallible> {
		self.inner.drop_payload(id)
	}
}

#[test]
fn walks_back_only_as_deep_as_what_a_purge_names() {
	let mut space = Space::new("long chain");
	let mut log = HeaderLog::with_store(space.id, space.root.id(), DRIFT, Counting::default());
	let a = uploader(1);
	let root = space.root.clone();
	let wall = space.wall() + 10_000_000;
	send(&mut log, &root, a, wall);
	let mut chain = vec![root.id()];
	for _ in 0..600 {
		let next = space.on(&[*chain.last().expect("a change")]);
		assert_eq!(
			send(&mut log, &next, a, wall).verdict,
			HeaderVerdict::Accepted
		);
		chain.push(next.id());
	}
	let head = *chain.last().expect("a change");
	let parents_read = |log: &HeaderLog<Counting>| log.store().parents_read.replace(0);
	parents_read(&log);

	// A purge of what it builds on just below reads a few changes' parents.
	let recent = space.purging(
		&[head],
		Purges {
			changes: BTreeSet::from([chain[chain.len() - 3]]),
			..Purges::default()
		},
	);
	assert_eq!(
		send(&mut log, &recent, a, wall).verdict,
		HeaderVerdict::Accepted
	);
	assert!(parents_read(&log) <= 3);

	// One of a change near the first reads the chain down to it, once.
	let old = space.purging(
		&[recent.id()],
		Purges {
			changes: BTreeSet::from([chain[1], chain[2], chain[400]]),
			..Purges::default()
		},
	);
	assert_eq!(
		send(&mut log, &old, a, wall).verdict,
		HeaderVerdict::Accepted
	);
	let read = parents_read(&log);
	assert!(read >= chain.len() - 3 && read <= chain.len(), "{read}");

	// A branch beside the chain is no ancestor.
	let branch = space.on(&[chain[10]]);
	send(&mut log, &branch, a, wall);
	let beside = space.purging(
		&[old.id()],
		Purges {
			changes: BTreeSet::from([branch.id()]),
			..Purges::default()
		},
	);
	assert_eq!(
		send(&mut log, &beside, a, wall).verdict,
		HeaderVerdict::Rejected(Rejection::InvalidPurge)
	);
}

#[test]
fn reasons_have_numbers_of_their_own() {
	let all = [
		Rejection::GoverningEpoch,
		Rejection::RejectedParent,
		Rejection::UngovernedRoot,
		Rejection::SecondRoot,
		Rejection::NotAfterParents,
		Rejection::InvalidPurge,
	];
	for why in all {
		assert_eq!(Rejection::from_code(why.code()), Some(why));
	}
	let codes: BTreeSet<u8> = all.iter().map(|why| why.code()).collect();
	assert_eq!(codes.len(), all.len());
	assert_eq!(Rejection::from_code(0), None);
	assert_eq!(Rejection::from_code(7), None);
}
