//! The keys of one sealed blob: its own and false ones that say anything else of it, ordinary
//! and secret, of a content or of new text, in every order, before and after the blob was read,
//! with the secrets locked and unlocked, and as the blob is purged and restored.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Display, Formatter};

use super::{Made, Space, Who, arrange, check_all, draft, received, sets};
use crate::common::{assert, field};
use nibkeep_base::Hash;
use nibkeep_crypto::Key;
use nibkeep_log::{Log, SaidOfBlob, SpaceKeys, WrappedBlobKey};
use nibkeep_model::Value;
use nibkeep_model::storage::Infallibly;
use nibkeep_testkit::TestRng;

/// How many wrapped keys of a kind a replica keeps for a blob, by the specification.
const KEPT: usize = 4;

/// How often a replica is offered all keys again in the end: once more than it takes to refuse
/// the false ones of a case, four at a time.
const OFFERS: usize = 2;

/// What a wrapped key says that its blob is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
	Content,
	/// New text of a version: the other content of the cases.
	Text,
	Secret,
}

/// What a wrapped key says of the blob, and with what it was wrapped.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Claim {
	kind: Kind,
	/// Whether it names the content that the blob holds; else another one.
	right_content: bool,
	/// Whether it holds the key that opens the blob; else one of this number.
	key: Option<u8>,
	wrapped: Wrapped,
	/// Which of several that say the same, wrapped apart.
	copy: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Wrapped {
	Well,
	/// With a space key that the replica receives later.
	Later,
	/// For another blob, so that it does not open: for a secret key, only its inner part.
	Badly,
}

impl Claim {
	/// What reading the blob with it shows.
	const fn is_true(self) -> bool {
		self.right_content && self.key.is_none() && !matches!(self.wrapped, Wrapped::Badly)
	}

	/// Whether two say the same content and hold the same key.
	fn agrees(self, other: Self) -> bool {
		(self.right_content, self.key) == (other.right_content, other.key)
	}
}

impl Display for Claim {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		let kind = match self.kind {
			Kind::Content => "ordinary",
			Kind::Text => "text",
			Kind::Secret => "secret",
		};
		let content = if self.right_content { "right" } else { "other" };
		write!(formatter, "{kind} key of the {content} content")?;
		if let Some(key) = self.key {
			write!(formatter, " with false key {key}")?;
		}
		if self.copy > 0 {
			write!(formatter, ", copy {}", self.copy)?;
		}
		formatter.write_str(match self.wrapped {
			Wrapped::Well => "",
			Wrapped::Later => " under the later space key",
			Wrapped::Badly => " that does not open",
		})
	}
}

/// What happens to the replica.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Item {
	/// A wrapped key arrives.
	Key(Claim),
	/// The replica reads the blob with each key that counts, until one opens it, as a regular
	/// check does.
	Reads,
	Unlocks,
	Locks,
	/// The later space key arrives.
	SpaceKey,
	/// A change that purges the blob arrives.
	Purge(Who),
	/// The admin's change that restores it, and builds on the admin's purge.
	Restore,
}

impl Display for Item {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		match self {
			Self::Key(claim) => write!(formatter, "{claim}"),
			Self::Reads => formatter.write_str("reads"),
			Self::Unlocks => formatter.write_str("unlocks"),
			Self::Locks => formatter.write_str("locks"),
			Self::SpaceKey => formatter.write_str("the later space key"),
			Self::Purge(who) => write!(formatter, "{who} purges"),
			Self::Restore => formatter.write_str("admin restores"),
		}
	}
}

/// A case: what happens, in order, to a replica that starts with its secrets unlocked or
/// locked.
struct Case {
	locked: bool,
	items: Vec<Item>,
}

impl Display for Case {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		formatter.write_str(if self.locked { "locked" } else { "unlocked" })?;
		for item in &self.items {
			write!(formatter, ", {item}")?;
		}
		Ok(())
	}
}

/// What a wrapped key gives a replica.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Opened {
	Claim(Claim),
	/// It is a secret one, and the secrets are locked.
	Waits,
	/// The replica lacks its space key, and cannot tell its kind.
	Unknown,
	Bad,
}

/// A replica, as it is reckoned with: the wrapped keys that it keeps, by the specification's
/// section 6.
#[derive(Clone, Debug)]
struct Replica {
	locked: bool,
	later_key: bool,
	kept: Vec<Claim>,
	/// What it found wrong, reading the blob: when these are offered again, it refuses them.
	refused: Vec<Claim>,
	/// The changes that it has.
	changes: BTreeSet<Item>,
	/// Whether the space has members, so that only the admin's purge counts.
	members: bool,
}

impl Replica {
	fn open(&self, claim: Claim) -> Opened {
		match claim {
			Claim {
				wrapped: Wrapped::Later,
				..
			} if !self.later_key => Opened::Unknown,
			Claim {
				kind: Kind::Secret, ..
			} if self.locked => Opened::Waits,
			Claim {
				wrapped: Wrapped::Badly,
				..
			} => Opened::Bad,
			claim => Opened::Claim(claim),
		}
	}

	/// The keys that open.
	fn opened(&self) -> Vec<Claim> {
		(self.kept.iter())
			.filter_map(|&claim| match self.open(claim) {
				Opened::Claim(claim) => Some(claim),
				_ => None,
			})
			.collect()
	}

	fn of_kind(&self, secret: bool) -> usize {
		(self.kept.iter())
			.filter(|&&claim| {
				self.open(claim) != Opened::Unknown && (claim.kind == Kind::Secret) == secret
			})
			.count()
	}

	fn is_purged(&self) -> bool {
		(self.changes.iter()).any(|&change| match change {
			Item::Purge(Who::Admin) => !self.changes.contains(&Item::Restore),
			Item::Purge(_) => !self.members,
			_ => false,
		})
	}

	/// Keeps a wrapped key if there is room: up to four of each kind, and one whose kind it
	/// cannot tell only while it has fewer than four in all, as those give way to others.
	fn receive(&mut self, claim: Claim) {
		if self.is_purged() || self.kept.contains(&claim) {
			return;
		}
		let room = match self.open(claim) {
			Opened::Bad => false,
			Opened::Unknown => self.kept.len() < KEPT,
			_ => self.of_kind(claim.kind == Kind::Secret) < KEPT,
		};
		if !room {
			return;
		}
		self.kept.push(claim);
		while self.kept.len() > KEPT {
			let unknown = (self.kept.iter()).position(|&kept| self.open(kept) == Opened::Unknown);
			match unknown {
				Some(unknown) => self.kept.remove(unknown),
				None => break,
			};
		}
	}

	/// Drops the opened keys that are `wrong`, as reading the blob showed.
	fn refuse(&mut self, wrong: impl Fn(Claim) -> bool) {
		let opened = self.opened();
		let refused = opened.into_iter().filter(|&claim| wrong(claim));
		self.refused.extend(refused);
		(self.kept).retain(|claim| !self.refused.contains(claim));
	}

	/// Drops the keys that turn out not to open, as the replica can open more.
	fn open_all(&mut self) {
		let kept = std::mem::take(&mut self.kept);
		self.kept = kept
			.into_iter()
			.filter(|&claim| self.open(claim) != Opened::Bad)
			.collect();
	}

	/// Whether all that the keys say is the same, so that the replica may go by it: every one
	/// opens, and there are not so many of a kind that the blob's own may be left out.
	fn is_sure(&self) -> bool {
		let opened = self.opened();
		opened.len() == self.kept.len()
			&& (opened.windows(2)).all(|two| two[0].agrees(two[1]) && two[0].kind == two[1].kind)
			&& !opened.is_empty()
			&& self.of_kind(false) < KEPT
			&& self.of_kind(true) < KEPT
	}
}

/// The space of the cases, with what the blob is.
struct Blob {
	space: Space,
	/// The hash of its content, and that of another.
	contents: [Hash; 2],
	sealed: Hash,
	key: Key,
	/// The keys that false ones hold.
	false_keys: Vec<Key>,
	/// The space's keys with the later one, and the secrets.
	all: SpaceKeys,
	/// The wrapped keys that say what the claims of the cases do.
	wrapped: BTreeMap<Claim, WrappedBlobKey>,
	/// What states the content, in a document.
	document: Made,
	purges: Vec<(Item, Made)>,
}

impl Blob {
	fn new(members: bool) -> Self {
		let rng = &mut TestRng::new("small cases of blob keys");
		let space = Space::new(members, rng);
		let contents = [b"content", b"another"].map(|content| Hash::of(content));
		let sealed = Hash::of(b"sealed");
		let mut all = space.keys.clone();
		all.insert(1, rng.key());
		let page = rng.entity_id();
		let states = vec![assert(
			rng,
			page,
			field("org.example.document"),
			Value::Blob {
				hash: contents[0],
				length: None,
			},
		)];
		let mut log = space.replica();
		let document: Made =
			(space.commit(Who::Admin, (&mut log, &space.keys), states, 1, rng)).into();
		let mut purges: Vec<(Item, Made)> = Vec::new();
		for who in [Who::Admin, Who::Editor, Who::Viewer, Who::Agent] {
			let mut purge = draft(&space.maker(who, std::slice::from_ref(&document)), 10);
			purge.purges.blobs = [sealed].into();
			purges.push((Item::Purge(who), space.sign(who, &purge, rng).into()));
		}
		let known = [document.clone(), purges[0].1.clone()];
		let mut restore = draft(&space.maker(Who::Admin, &known), 20);
		restore.restores.blobs = [sealed].into();
		purges.push((Item::Restore, space.sign(Who::Admin, &restore, rng).into()));
		let mut blob = Self {
			space,
			contents,
			sealed,
			key: rng.key(),
			false_keys: (0..=KEPT).map(|_| rng.key()).collect(),
			all,
			wrapped: BTreeMap::new(),
			document,
			purges,
		};
		for claim in OWN
			.into_iter()
			.chain(FALSE)
			.chain(many(KEPT + 1).into_iter().flatten())
		{
			let wrapped = blob.wrap(claim, rng);
			blob.wrapped.insert(claim, wrapped);
		}
		blob
	}

	/// The content that a claim names, and the key that it holds.
	fn claimed(&self, claim: Claim) -> (Hash, &Key) {
		let content = self.contents[usize::from(!claim.right_content)];
		let key = claim
			.key
			.map_or(&self.key, |key| &self.false_keys[usize::from(key)]);
		(content, key)
	}

	/// The wrapped key that says so: whoever holds the space key can make it, and a secret one,
	/// whoever holds the secrets too.
	fn wrap(&self, claim: Claim, rng: &mut TestRng) -> WrappedBlobKey {
		let (content, key) = self.claimed(claim);
		let mut keys = if claim.wrapped == Wrapped::Later {
			self.all.writing_with(1)
		} else {
			self.space.keys.clone()
		};
		let mut sealed = self.sealed;
		match (claim.wrapped, claim.kind) {
			(Wrapped::Badly, Kind::Secret) => keys.insert_secrets(0, rng.key()),
			(Wrapped::Badly, _) => sealed = Hash::of(b"another"),
			_ => {}
		}
		let mut log = self.space.replica_with(&[]);
		let version = self.contents[1];
		match claim.kind {
			Kind::Content => log.add_blob_key(content, sealed, key.clone(), &keys, rng),
			Kind::Text => log.add_text_key((content, version), sealed, key.clone(), &keys, rng),
			Kind::Secret => log.add_secret_blob_key(content, sealed, key.clone(), &keys, rng),
		}
		.expect("wraps the key");
		log.wrapped_blob_keys_of(&sealed).infallible().remove(0)
	}

	/// The keys that a replica holds.
	fn keys(&self, replica: &Replica) -> SpaceKeys {
		let mut keys = if replica.later_key {
			self.all.clone()
		} else {
			self.space.keys.clone()
		};
		if replica.locked {
			keys.forget_secrets();
		}
		keys
	}

	/// Reads the blob with each key that counts, a secret one first, and drops those that do not
	/// open it, until one does, as a regular check of the blobs that a replica holds does.
	/// Returns whether one did. What it drops is reckoned with too.
	fn read(&self, log: &mut Log, replica: &mut Replica) -> bool {
		let keys = self.keys(replica);
		for secret in [true, false] {
			while let Some(key) = log.blob_key_as(&self.sealed, secret, &keys).infallible() {
				let read_with = (&key.content, &key.key);
				if key.is(&self.contents[0], &self.key) {
					log.prove_blob_key(&self.sealed, read_with, &keys)
						.expect("proves it");
					replica.refuse(|claim| !claim.is_true());
					return true;
				}
				let dropped =
					(log.drop_blob_key(&self.sealed, read_with, &keys)).expect("drops it");
				assert!(!dropped.is_empty(), "the key was there");
				replica.refuse(|claim| {
					let (content, false_key) = self.claimed(claim);
					key.is(&content, false_key)
				});
			}
		}
		false
	}

	/// What a replica finds, compared with what is right.
	fn compare(&self, log: &Log, replica: &Replica) -> Result<(), String> {
		let keys = self.keys(replica);
		let kept = (log.wrapped_blob_keys_of(&self.sealed)).infallible();
		let right = || replica.kept.iter().map(|claim| &self.wrapped[claim]);
		let same = kept.len() == right().count() && right().all(|key| kept.contains(key));
		if !same {
			return Err(format!("{} keys kept, not {:?}", kept.len(), replica.kept));
		}
		if log.is_blob_purged(&self.sealed).infallible() != replica.is_purged() {
			return Err("whether it is purged is wrong".to_owned());
		}
		// Whoever looks for the content finds the blob by an ordinary key of it, or of its text,
		// whatever others say, and by its only secret one.
		let opened = replica.opened();
		let found = log.blob_keys(&self.contents[0], &keys).infallible();
		let texts = log.text_keys(&self.contents[0], &keys).infallible();
		let secret = opened
			.iter()
			.filter(|claim| claim.kind == Kind::Secret)
			.count();
		let finds = |claim: &&Claim| claim.is_true() && (claim.kind != Kind::Secret || secret == 1);
		for claim in opened.iter().filter(finds) {
			let found = if claim.kind == Kind::Text {
				&texts
			} else {
				&found
			};
			let is_it = |(sealed, key): &(Hash, nibkeep_log::BlobKey)| {
				*sealed == self.sealed && key.is(&self.contents[0], &self.key)
			};
			if !found.iter().any(is_it) {
				return Err(format!("the {claim} does not find it"));
			}
		}
		// It reads the blob with a secret key, or with an ordinary one, of which one of a content
		// comes before one of new text.
		for secret in [true, false] {
			let counts = log
				.blob_key_as(&self.sealed, secret, &keys)
				.infallible()
				.map(|key| key.version().is_some());
			let of_kind = (opened.iter()).filter(|claim| (claim.kind == Kind::Secret) == secret);
			if counts != of_kind.map(|claim| claim.kind == Kind::Text).min() {
				return Err(format!(
					"the wrong key counts, of the secret ones: {secret}"
				));
			}
		}
		// What the replica may go by, so as to delete something, is only what all keys say.
		let said = log.said_of_blob(&self.sealed, &keys).infallible();
		let sure = replica.is_sure();
		match said {
			SaidOfBlob::One(key) if sure => {
				let (content, right) = self.claimed(opened[0]);
				if !key.is(&content, right) {
					return Err("it is taken for what no key says".to_owned());
				}
			}
			SaidOfBlob::Several(_) | SaidOfBlob::Untold if !sure => {}
			other => return Err(format!("said to be {other:?}, but sure is {sure}")),
		}
		Ok(())
	}

	/// Has `item` happen to the replica.
	fn happen(&self, log: &mut Log, replica: &mut Replica, item: Item) -> Result<(), String> {
		let failed = |error: nibkeep_log::LogError| error.to_string();
		match item {
			Item::Key(claim) => {
				let wrapped = self.wrapped[&claim].clone();
				log.receive_blob_key(self.sealed, wrapped, &self.keys(replica))
					.map_err(failed)?;
				replica.receive(claim);
			}
			Item::Reads => {
				let holds = replica.opened().iter().any(|claim| claim.is_true());
				if self.read(log, replica) != holds {
					return Err(format!("reading it, though its key is there: {holds}"));
				}
			}
			Item::Unlocks => {
				replica.locked = false;
				log.unlock_secrets(&self.keys(replica)).map_err(failed)?;
				replica.open_all();
			}
			Item::Locks => {
				replica.locked = true;
				log.lock_secrets();
			}
			Item::SpaceKey => {
				replica.later_key = true;
				log.open_blob_keys(&self.keys(replica)).map_err(failed)?;
				replica.open_all();
			}
			Item::Purge(_) | Item::Restore => {
				let made = self.purges.iter().find(|(change, _)| *change == item);
				let (_, made) = made.expect("made for it");
				log.receive(made.parcel.clone(), &self.keys(replica), received())
					.map_err(failed)?;
				replica.changes.insert(item);
				if matches!(item, Item::Purge(who) if !replica.members || who == Who::Admin) {
					replica.kept.clear();
				}
			}
		}
		Ok(())
	}

	/// Runs a case, and compares after each step; then the replica unlocks its secrets, has
	/// every space key, and is offered the keys again, but for those that it found wrong, after
	/// each time it reads the blob: it has the blob's own soon, and reads it with it.
	fn check(&self, case: &Case, tell: &dyn Fn(&str)) -> Result<(), String> {
		let mut replica = Replica {
			locked: case.locked,
			later_key: false,
			kept: Vec::new(),
			refused: Vec::new(),
			changes: BTreeSet::new(),
			members: !self.space.base.is_empty(),
		};
		let mut log = self.space.replica();
		self.document.give(&mut log, &self.keys(&replica));
		for &item in &case.items {
			self.happen(&mut log, &mut replica, item)
				.and_then(|()| self.compare(&log, &replica))
				.map_err(|wrong| format!("after \"{item}\": {wrong}"))?;
			tell(&format!("{item}: {:?}", replica.kept));
		}
		let own = |item: &Item| matches!(item, Item::Key(claim) if claim.is_true());
		let mut last = vec![Item::Unlocks, Item::SpaceKey, Item::Reads];
		for _ in 0..OFFERS {
			let keys = case
				.items
				.iter()
				.filter(|item| matches!(item, Item::Key(_)));
			last.extend(keys.copied().chain([Item::Reads]));
		}
		for item in last {
			if matches!(item, Item::Key(claim) if replica.refused.contains(&claim)) {
				continue;
			}
			self.happen(&mut log, &mut replica, item)
				.and_then(|()| self.compare(&log, &replica))
				.map_err(|wrong| format!("in the end, after \"{item}\": {wrong}"))?;
			tell(&format!("in the end, {item}: {:?}", replica.kept));
		}
		let keys = self.keys(&replica);
		let holds = !replica.is_purged() && case.items.iter().any(own);
		if self.read(&mut log, &mut replica) != holds {
			return Err("in the end, its key does not open it".to_owned());
		}
		// A purge of the content that false keys named leaves it, once it was read.
		let taken = (log.sealed_of([&self.contents[1]], false, &keys)).expect("reads");
		if holds && taken.contains(&self.sealed) {
			return Err("a purge of the other content takes it".to_owned());
		}
		Ok(())
	}
}

const fn claim(kind: Kind, right_content: bool, key: Option<u8>) -> Claim {
	Claim {
		kind,
		right_content,
		key,
		wrapped: Wrapped::Well,
		copy: 0,
	}
}

/// The false keys of the cases.
const FALSE: [Claim; 10] = [
	claim(Kind::Content, false, Some(0)),
	claim(Kind::Content, false, None),
	claim(Kind::Content, true, Some(1)),
	claim(Kind::Text, false, Some(2)),
	claim(Kind::Secret, false, Some(0)),
	claim(Kind::Secret, false, None),
	claim(Kind::Secret, true, Some(1)),
	Claim {
		wrapped: Wrapped::Later,
		..claim(Kind::Content, false, Some(3))
	},
	Claim {
		wrapped: Wrapped::Badly,
		..claim(Kind::Content, true, None)
	},
	Claim {
		wrapped: Wrapped::Badly,
		..claim(Kind::Secret, true, None)
	},
];

/// The blob's own keys: as each kind, and under the later space key.
const OWN: [Claim; 4] = [
	claim(Kind::Content, true, None),
	claim(Kind::Text, true, None),
	claim(Kind::Secret, true, None),
	Claim {
		wrapped: Wrapped::Later,
		..claim(Kind::Content, true, None)
	},
];

/// False keys of the same kind, `count` of each: of another content, ordinary and secret, and
/// ordinary ones under the later space key; and ordinary ones that all say the same.
fn many(count: usize) -> [Vec<Claim>; 4] {
	let false_keys = |kind| {
		(0..)
			.take(count)
			.map(move |key| claim(kind, false, Some(key)))
	};
	let later = |claim: Claim| Claim {
		wrapped: Wrapped::Later,
		..claim
	};
	let copies = (0..).take(count).map(|copy| Claim {
		copy,
		..claim(Kind::Content, false, Some(0))
	});
	[
		false_keys(Kind::Content).collect(),
		false_keys(Kind::Secret).collect(),
		false_keys(Kind::Content).map(later).collect(),
		copies.collect(),
	]
}

/// These items in every order that tells apart what `alike` does not call alike, with the
/// secrets locked at first where they are unlocked later.
fn in_every_order(items: &[Item]) -> impl Iterator<Item = Case> {
	let locked = items.contains(&Item::Unlocks);
	let alike = |one: &Item, other: &Item| match (one, other) {
		(Item::Key(one), Item::Key(other)) => {
			(one.kind, one.right_content, one.wrapped)
				== (other.kind, other.right_content, other.wrapped)
				&& one.key.is_some() == other.key.is_some()
		}
		(one, other) => one == other,
	};
	(arrange(items, alike).into_iter()).map(move |items| Case { locked, items })
}

/// Every order of one of the blob's own keys, at most `most` false ones, and `besides`.
fn every_order(most: usize, besides: &[Item]) -> Vec<Case> {
	let false_ones = sets(FALSE.len(), most, |_| BTreeSet::new());
	let mut cases = Vec::new();
	for own in OWN {
		for some in &false_ones {
			let false_ones = some.iter().map(|&at| FALSE[at]);
			let keys = [own].into_iter().chain(false_ones).map(Item::Key);
			cases.extend(in_every_order(
				&keys.chain(besides.iter().copied()).collect::<Vec<Item>>(),
			));
		}
	}
	cases
}

/// Every order of one of the blob's own keys, `count` false ones of the same kind, and
/// `besides`.
fn among_many(count: usize, besides: &[Item]) -> Vec<Case> {
	let mut cases = Vec::new();
	for own in OWN {
		for false_ones in many(count) {
			let keys = [own].into_iter().chain(false_ones).map(Item::Key);
			let items: Vec<Item> = keys.chain(besides.iter().copied()).collect();
			cases.extend(in_every_order(&items));
		}
	}
	cases
}

fn check(members: bool, cases: &[Case], count: usize) {
	let blob = Blob::new(members);
	check_all(cases, count, |case, tell| blob.check(case, tell));
}

#[test]
fn a_false_key_costs_no_content() {
	check(false, &every_order(2, &[Item::Reads]), 4_568);
}

#[test]
fn a_false_key_costs_no_content_where_the_secrets_were_locked() {
	let besides = [Item::Unlocks, Item::Reads, Item::SpaceKey];
	check(false, &every_order(1, &besides), 4_896);
}

#[test]
fn many_false_keys_cost_no_content() {
	check(false, &among_many(KEPT + 1, &[Item::Reads]), 672);
}

#[test]
fn only_an_admin_purges_a_blob() {
	let mut cases = Vec::new();
	for who in [Who::Editor, Who::Viewer, Who::Agent] {
		cases.extend(every_order(0, &[Item::Purge(who)]));
	}
	check(true, &cases, 24);
}

#[test]
fn a_purged_blob_comes_back_only_once_it_is_restored() {
	let mut cases = every_order(1, &[Item::Purge(Who::Admin), Item::Restore]);
	cases.extend(every_order(
		0,
		&[
			Item::Purge(Who::Admin),
			Item::Restore,
			Item::Purge(Who::Editor),
		],
	));
	check(false, &cases, 1_080);
}

/// 368,184 cases: about a minute in a release build.
#[test]
#[ignore = "long: every order of three false keys, run by hand in release"]
fn a_false_key_costs_no_content_among_three() {
	check(
		false,
		&every_order(3, &[Item::Reads, Item::SpaceKey]),
		368_184,
	);
}

/// 936,480 cases: about three minutes in a release build.
#[test]
#[ignore = "long: every order of two false keys, as the secrets are unlocked and locked, run by hand in release"]
fn a_false_key_costs_no_content_wherever_the_secrets_are_locked() {
	let besides = [Item::Unlocks, Item::Locks, Item::Reads, Item::SpaceKey];
	check(false, &every_order(2, &besides), 936_480);
}

/// 134,496 cases: about a minute in a release build.
#[test]
#[ignore = "long: every order of two false keys, a purge and a restore, run by hand in release"]
fn a_purged_blob_comes_back_only_once_it_is_restored_among_false_keys() {
	let purges = [Item::Purge(Who::Admin), Item::Restore, Item::Reads];
	check(false, &every_order(2, &purges), 134_496);
}
