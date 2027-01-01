//! A secret value: sealed by one change or several, named by changes that do not count or that
//! seal nothing, retracted, purged and restored, with its record keys and false ones, in every
//! order.

use std::collections::BTreeSet;
use std::fmt::{self, Display, Formatter};

use super::{Made, PASSWORD, Space, Who, arrange, check_all, draft, orders, received, sets};
use crate::common::{field, text, texts};
use nibkeep_base::{EntityId, Hash, StatementId};
use nibkeep_log::{Log, LogError, SpaceKeys, WrappedKey};
use nibkeep_model::storage::Infallibly;
use nibkeep_model::{Operation, Statement};
use nibkeep_testkit::TestRng;

/// How many keys of each false kind there are.
const FALSE_KEYS: usize = 5;

/// What a change does with the secret.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Does {
	/// Seals its value: here who does, so that each that is shown tells whose it is.
	Seals,
	/// Names it as sealed in its header, and holds nothing.
	Names,
	/// Names it with the hash of the admin's record key, which does not open what it seals.
	SealsBadly,
	Retracts,
	Purges,
	Restores,
}

/// A change of the cases.
struct Piece {
	who: Who,
	does: Does,
	/// Its time.
	at: u64,
	/// The pieces that it builds on.
	knows: &'static [usize],
	/// Whether it counts in a space with members, by whose it is and what it does: an admin may
	/// do anything, and an editor may seal, retract, and purge what they alone sealed.
	counts: bool,
}

const fn piece(who: Who, does: Does, at: u64, knows: &'static [usize], counts: bool) -> Piece {
	Piece {
		who,
		does,
		at,
		knows,
		counts,
	}
}

/// The changes of the cases. Those that could hide the value of the first two come before them
/// by their times.
const PIECES: [Piece; 23] = [
	piece(Who::Admin, Does::Seals, 20, &[], true),
	piece(Who::Editor, Does::Seals, 30, &[], true),
	piece(Who::Viewer, Does::Names, 1, &[], false),
	piece(Who::Viewer, Does::Seals, 2, &[], false),
	piece(Who::Agent, Does::Seals, 3, &[], false),
	piece(Who::Lost, Does::Seals, 4, &[], false),
	piece(Who::Editor, Does::Names, 5, &[], true),
	piece(Who::Editor, Does::SealsBadly, 6, &[], true),
	piece(Who::Stranger, Does::Seals, 7, &[], false),
	piece(Who::Editor, Does::Retracts, 40, &[0], true),
	piece(Who::Viewer, Does::Retracts, 41, &[0], false),
	piece(Who::Agent, Does::Retracts, 42, &[0], false),
	piece(Who::Admin, Does::Purges, 50, &[0], true),
	piece(Who::Admin, Does::Purges, 51, &[0, 1], true),
	piece(Who::Editor, Does::Purges, 52, &[0], false),
	piece(Who::Editor, Does::Purges, 53, &[1, 2], true),
	piece(Who::Editor, Does::Purges, 54, &[1], true),
	piece(Who::Viewer, Does::Purges, 55, &[0], false),
	piece(Who::Agent, Does::Purges, 56, &[0], false),
	piece(Who::Lost, Does::Purges, 57, &[0], false),
	piece(Who::Admin, Does::Restores, 60, &[0, 12], true),
	piece(Who::Editor, Does::Restores, 61, &[0, 12], false),
	piece(Who::Editor, Does::Purges, 58, &[1, 3], true),
];

impl Display for Piece {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		let does = match self.does {
			Does::Seals => "seals",
			Does::Names => "names",
			Does::SealsBadly => "seals badly",
			Does::Retracts => "retracts",
			Does::Purges => "purges",
			Does::Restores => "restores",
		};
		write!(formatter, "{} {does}", self.who)?;
		if self.does == Does::Purges {
			write!(formatter, " {:?}", self.knows)?;
		}
		Ok(())
	}
}

/// What arrives.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Item {
	/// One of [`PIECES`].
	Change(usize),
	/// The record key that one of them made.
	Key(usize),
	/// One of the keys that open to a record key which no change names.
	False(usize),
	/// One of the keys that do not open.
	Bad(usize),
}

impl Display for Item {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		match self {
			Self::Change(piece) => write!(formatter, "{}", PIECES[*piece]),
			Self::Key(piece) => write!(formatter, "{}'s key", PIECES[*piece].who),
			Self::False(_) => write!(formatter, "false key"),
			Self::Bad(_) => write!(formatter, "bad key"),
		}
	}
}

/// A case: whether the space has members, whether the secrets are locked while everything
/// arrives, and what does, in order.
struct Case {
	members: bool,
	locked: bool,
	items: Vec<Item>,
}

impl Display for Case {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		formatter.write_str(if self.members {
			"members"
		} else {
			"no members"
		})?;
		formatter.write_str(if self.locked { ", locked" } else { "" })?;
		for item in &self.items {
			write!(formatter, ", {item}")?;
		}
		Ok(())
	}
}

/// The space of the cases, with every piece made.
struct Secret {
	space: Space,
	login: EntityId,
	statement: StatementId,
	made: Vec<Made>,
	/// Keys that open to a record key which no change names.
	unnamed: Vec<WrappedKey>,
	/// Keys that the secrets key they name does not open.
	bad: Vec<WrappedKey>,
}

/// What the log should show of the secret.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Shown {
	/// The value, if it can be read.
	value: Option<String>,
	/// Whether it is the field's value now.
	current: bool,
	purged: bool,
}

impl Secret {
	fn new(members: bool) -> Self {
		let rng = &mut TestRng::new("small cases of a secret");
		let space = Space::new(members, rng);
		let login = rng.entity_id();
		let secret = rng.statement_id();
		let mut cases = Self {
			space,
			login,
			statement: secret,
			made: Vec::new(),
			unnamed: Vec::new(),
			bad: Vec::new(),
		};
		for piece in &PIECES {
			let made = cases.make(piece, rng);
			cases.made.push(made);
		}
		// Whoever holds the secrets makes a key for a statement by sealing it elsewhere; and
		// whoever does not, with a secrets key of their own.
		let keys = cases.space.keys.clone();
		let mut others = keys.clone();
		others.insert_secrets(0, rng.key());
		for _ in 0..FALSE_KEYS {
			let unnamed = cases.seal(Who::Editor, &keys, "none", (&[], 0), rng);
			cases.unnamed.push(unnamed.record_keys[0].1.clone());
			let bad = cases.seal(Who::Editor, &others, "none", (&[], 0), rng);
			cases.bad.push(bad.record_keys[0].1.clone());
		}
		cases
	}

	/// The pieces that build on `knows` and are made know those.
	fn known(&self, knows: &[usize]) -> Vec<Made> {
		knows
			.iter()
			.map(|&known| self.made[known].clone())
			.collect()
	}

	/// The change by which `who` seals `value`, with `keys`.
	fn seal(
		&self,
		who: Who,
		keys: &SpaceKeys,
		value: &str,
		(knows, after): (&[usize], u64),
		rng: &mut TestRng,
	) -> Made {
		let mut log = self.space.maker(who, &self.known(knows));
		let statement = Statement::new(self.statement, self.login, field(PASSWORD), text(value));
		let operations = vec![Operation::assert(statement)];
		let parcel = (self.space).commit(who, (&mut log, keys), operations, after, rng);
		let wrapped = log.wrapped_keys_of(self.statement).infallible();
		Made {
			parcel,
			record_keys: wrapped
				.into_iter()
				.map(|key| (self.statement, key))
				.collect(),
		}
	}

	/// Makes the change of `piece`.
	fn make(&self, piece: &Piece, rng: &mut TestRng) -> Made {
		let Piece { who, at: after, .. } = *piece;
		let keys = &self.space.keys;
		if piece.does == Does::Seals {
			return self.seal(who, keys, &who.to_string(), (piece.knows, after), rng);
		}
		let mut log = self.space.maker(who, &self.known(piece.knows));
		let mut draft = draft(&log, after);
		match piece.does {
			Does::Seals => unreachable!("sealed above"),
			Does::Names => {
				draft.record_keys = [(self.statement, Hash::of(b"none"))].into();
			}
			Does::SealsBadly => {
				let [admins, editors] = [0, 1].map(|piece: usize| &self.made[piece].parcel);
				draft.record_keys =
					[(self.statement, admins.change.sealed()[&self.statement])].into();
				let sealed = editors.payload.as_ref().expect("a payload");
				draft.payload = (editors.change)
					.open(sealed, &editors.keys[0], keys)
					.expect("opens");
			}
			Does::Retracts => {
				let operations = vec![Operation::retract(self.login, [self.statement])];
				let parcel = (self.space).commit(who, (&mut log, keys), operations, after, rng);
				return parcel.into();
			}
			Does::Purges => draft.purges.statements = [self.statement].into(),
			Does::Restores => draft.restores.statements = [self.statement].into(),
		}
		self.space.sign(who, &draft, rng).into()
	}

	/// What is right once the pieces of `here` have arrived, with the record keys of `opening`:
	/// the value of the first counting change, by its time, that seals one and whose key is
	/// here, unless a counting change purged it and none that builds on that one restored it.
	fn right(members: bool, here: &BTreeSet<usize>, opening: &BTreeSet<usize>) -> Shown {
		let accepted = |piece: usize| {
			here.contains(&piece) && PIECES[piece].knows.iter().all(|known| here.contains(known))
		};
		let counting = |does: Does| {
			(0..PIECES.len()).filter(move |&piece| {
				accepted(piece) && (PIECES[piece].counts || !members) && PIECES[piece].does == does
			})
		};
		let purged = counting(Does::Purges).any(|purge| {
			!counting(Does::Restores).any(|restore| PIECES[restore].knows.contains(&purge))
		});
		let first = counting(Does::Seals)
			.filter(|piece| !purged && opening.contains(piece))
			.min_by_key(|&piece| PIECES[piece].at);
		Shown {
			value: first.map(|piece| PIECES[piece].who.to_string()),
			current: first.is_some() && counting(Does::Retracts).next().is_none(),
			purged,
		}
	}

	/// What `log` shows of the secret.
	fn shown(&self, log: &Log) -> Shown {
		let statement = log.state().statement(self.statement).infallible();
		let value = statement.map(|statement| {
			let value = statement.value.as_text().expect("a text");
			value.to_owned()
		});
		let current = texts(log, self.login, PASSWORD);
		assert!(current.is_empty() || value.as_ref() == current.first());
		Shown {
			value,
			current: !current.is_empty(),
			purged: log.is_purged(self.statement).infallible(),
		}
	}

	/// Gives `log` an item, which refuses only what a stranger wrote.
	fn give(
		&self,
		log: &mut Log,
		(item, members): (Item, bool),
		keys: &SpaceKeys,
	) -> Result<(), String> {
		let key = match item {
			Item::Change(piece) => {
				let taken = log.receive(self.made[piece].parcel.clone(), keys, received());
				let stranger = members && PIECES[piece].who == Who::Stranger;
				return match taken {
					Ok(_) if !stranger => Ok(()),
					Err(LogError::UnknownAuthor) if stranger => Ok(()),
					other => Err(format!("{item} gives {other:?}")),
				};
			}
			Item::Key(piece) => &self.made[piece].record_keys[0].1,
			Item::False(which) => &self.unnamed[which],
			Item::Bad(which) => &self.bad[which],
		};
		(log.receive_wrapped_key(self.statement, key.clone(), keys))
			.map_err(|error| format!("{item} gives {error}"))
	}

	/// Whether `log` counts the changes that it should.
	fn counts(&self, log: &Log, (here, members): (&BTreeSet<usize>, bool)) -> Result<(), String> {
		for &piece in here {
			let id = self.made[piece].id();
			if !(members && PIECES[piece].who == Who::Stranger)
				&& PIECES[piece].knows.iter().all(|known| here.contains(known))
				&& log.is_set_aside(id).infallible() == (PIECES[piece].counts || !members)
			{
				return Err(format!("whether \"{}\" counts is wrong", PIECES[piece]));
			}
		}
		Ok(())
	}

	/// Compares what a log shows with what is right with the record keys of `opening`; or with
	/// some of them, where it is not `sure` that the log kept every one.
	fn compare(
		members: bool,
		shown: &Shown,
		(here, opening): (&BTreeSet<usize>, &BTreeSet<usize>),
		sure: bool,
	) -> Result<(), String> {
		let right = Self::right(members, here, opening);
		let with_some = || {
			sets(PIECES.len(), opening.len(), |piece| {
				if opening.contains(&piece) {
					BTreeSet::new()
				} else {
					[PIECES.len()].into()
				}
			})
			.iter()
			.any(|some| *shown == Self::right(members, here, some))
		};
		if *shown == right || !sure && with_some() {
			return Ok(());
		}
		Err(format!("{shown:?}, but {right:?} is right"))
	}

	/// Runs a case: each item arrives, and the log is compared with what is right after each;
	/// then the secrets are unlocked if they were locked, and another replica offers everything
	/// again.
	fn check(&self, case: &Case, tell: &dyn Fn(&str)) -> Result<(), String> {
		let mut log = self.space.replica();
		let keys = if case.locked {
			&self.space.locked
		} else {
			&self.space.keys
		};
		let mut here = BTreeSet::new();
		let mut opening = BTreeSet::new();
		let mut keyless = 0;
		// What a purge destroyed comes again once it is restored, only when it is offered again.
		let restores = (case.items.iter()).any(
			|item| matches!(item, Item::Change(piece) if PIECES[*piece].does == Does::Restores),
		);
		// Whether each key is one that the log must have kept: a replica keeps a few keys, and
		// one that a change it has names in place of those that none does.
		let mut sure = true;
		for &item in &case.items {
			self.give(&mut log, (item, case.members), keys)?;
			match item {
				Item::Change(piece) => {
					here.insert(piece);
				}
				Item::Key(piece) => {
					let room = keyless + opening.len() < 4;
					opening.insert(piece);
					sure &= room || !case.locked && opening.is_subset(&here);
				}
				Item::False(_) | Item::Bad(_) => keyless += 1,
			}
			let shown = self.shown(&log);
			tell(&format!("{item}: {shown:?}"));
			let opening = if case.locked {
				&BTreeSet::new()
			} else {
				&opening
			};
			Self::compare(case.members, &shown, (&here, opening), !restores && sure)
				.map_err(|wrong| format!("after \"{item}\": {wrong}"))?;
		}
		self.counts(&log, (&here, case.members))?;
		log.unlock_secrets(&self.space.keys)
			.map_err(|error| error.to_string())?;
		let shown = self.shown(&log);
		tell(&format!("unlocked: {shown:?}"));
		Self::compare(case.members, &shown, (&here, &opening), !restores && sure)
			.map_err(|wrong| format!("unlocked: {wrong}"))?;
		for &item in &case.items {
			if matches!(item, Item::Change(_) | Item::Key(_)) {
				self.give(&mut log, (item, case.members), &self.space.keys)?;
			}
		}
		let shown = self.shown(&log);
		tell(&format!("offered again: {shown:?}"));
		Self::compare(case.members, &shown, (&here, &opening), true)
			.map_err(|wrong| format!("offered again: {wrong}"))?;
		self.counts(&log, (&here, case.members))
	}

	/// The orders of the changes of each set of at most `most` that holds what they build on,
	/// and of their keys: every order of at most `apart` items. Of more, those in which each key
	/// comes with its change, or all of them before or after the changes; and of more changes
	/// than `permuted`, only the order of the pieces and its reverse, with each key beside its
	/// change.
	fn arrivals(most: usize, apart: usize, permuted: usize) -> Vec<Vec<Item>> {
		let mut arrivals = Vec::new();
		let needs = |piece: usize| PIECES[piece].knows.iter().copied().collect();
		for set in sets(PIECES.len(), most, needs) {
			let set: Vec<usize> = set.into_iter().collect();
			let seals = |piece: &usize| PIECES[*piece].does == Does::Seals;
			let changes = set.iter().copied().map(Item::Change);
			let keys = set.iter().copied().filter(seals).map(Item::Key);
			let items: Vec<Item> = changes.chain(keys).collect();
			if items.len() <= apart {
				let ordered = |order: Vec<usize>| order.iter().map(|&at| items[at]).collect();
				arrivals.extend(orders(items.len()).into_iter().map(ordered));
				continue;
			}
			let orders = if set.len() <= permuted {
				orders(set.len())
			} else {
				vec![(0..set.len()).collect(), (0..set.len()).rev().collect()]
			};
			for order in orders {
				let set: Vec<usize> = order.iter().map(|&at| set[at]).collect();
				let changes: Vec<Item> = set.iter().copied().map(Item::Change).collect();
				let keys: Vec<Item> = (set.iter().copied().filter(seals).map(Item::Key)).collect();
				if !keys.is_empty() && set.len() <= permuted {
					arrivals.push([keys.clone(), changes.clone()].concat());
					arrivals.push([changes, keys].concat());
				}
				let beside = (set.iter()).flat_map(|&piece| {
					[
						Some(Item::Change(piece)),
						seals(&piece).then_some(Item::Key(piece)),
					]
				});
				arrivals.push(beside.flatten().collect());
			}
		}
		arrivals
	}

	/// Every order of the secret's first change, or first two, with their keys, and no more false
	/// keys and bad ones than these.
	fn arrivals_with_false_keys(
		sealing: usize,
		(most, most_bad): (usize, usize),
	) -> Vec<Vec<Item>> {
		let mut arrivals = Vec::new();
		for (unnamed, bad) in
			(0..=most).flat_map(|unnamed| (0..=most_bad).map(move |bad| (unnamed, bad)))
		{
			let mut items: Vec<Item> = (0..sealing)
				.flat_map(|piece| [Item::Change(piece), Item::Key(piece)])
				.collect();
			items.extend((0..unnamed).map(Item::False));
			items.extend((0..bad).map(Item::Bad));
			arrivals.extend(arrange(&items, |one, other| match (one, other) {
				(Item::False(_), Item::False(_)) | (Item::Bad(_), Item::Bad(_)) => true,
				(one, other) => one == other,
			}));
		}
		arrivals
	}
}

/// Checks these arrivals in a space with members or without, with the secrets unlocked and also
/// locked where `locked` says so: `count` cases.
fn check(members: bool, arrivals: &[Vec<Item>], locked: bool, count: usize) {
	let secret = Secret::new(members);
	let cases: Vec<Case> = (arrivals.iter())
		.flat_map(|items| {
			let locked = [Some(false), locked.then_some(true)];
			locked.into_iter().flatten().map(|locked| Case {
				members,
				locked,
				items: items.clone(),
			})
		})
		.collect();
	check_all(&cases, count, |case, tell| secret.check(case, tell));
}

#[test]
fn a_secret_shows_until_it_is_taken_away() {
	check(false, &Secret::arrivals(3, 3, 3), true, 7_328);
}

#[test]
fn a_secret_shows_until_a_change_that_counts_takes_it_away() {
	check(true, &Secret::arrivals(3, 2, 0), false, 484);
}

/// Four changes, and every order of up to five items: 151,436 cases, about five minutes in a
/// release build.
#[test]
#[ignore = "long: every order of four changes and of five items, run by hand in release"]
fn a_secret_shows_until_a_change_that_counts_takes_it_away_in_every_order() {
	check(true, &Secret::arrivals(4, 5, 4), true, 151_436);
}

#[test]
fn false_record_keys_hide_no_secret() {
	check(
		false,
		&Secret::arrivals_with_false_keys(1, (FALSE_KEYS, 1)),
		true,
		1_736,
	);
}

/// 122,976 cases: about 20 seconds in a release build.
#[test]
#[ignore = "long: every order of two changes, their keys and six false ones, run by hand in release"]
fn false_record_keys_hide_no_secret_that_two_changes_seal() {
	check(
		false,
		&Secret::arrivals_with_false_keys(2, (FALSE_KEYS, 1)),
		true,
		122_976,
	);
}
