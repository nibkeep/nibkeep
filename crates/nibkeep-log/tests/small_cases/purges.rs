//! Purges, restores and new values that a few devices write, each knowing some of what the
//! others did or none of it, in every order of arrival, also with payloads or keys that come
//! late: some by those who may not, and some set aside later, as their author's role is lowered.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Display, Formatter};
use std::sync::atomic::{AtomicUsize, Ordering};

use super::{
	Made, PASSWORD, Space, Who, at, check_all, draft, is_one_alone, orders, received, sets,
};
use crate::common::{assert, field, text};
use nibkeep_base::{EntityId, StatementId};
use nibkeep_log::{ChangeId, Log, LogError, Restores};
use nibkeep_model::storage::{Infallibly, Statements};
use nibkeep_model::{Operation, Statement, Value, fields};
use nibkeep_testkit::TestRng;

const ADDRESS: &str = "org.example.address";
const PHONE: &str = "org.example.phone";
const NOTE: &str = "org.example.note";

/// The most changes of a case that arrive in every order. Of more, those of one act come
/// together.
const ALL_ORDERS: usize = 5;

/// What an act does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Deed {
	/// Writes a new address in place of the current ones.
	Writes,
	/// Purges the current addresses.
	PurgesAddress,
	/// Purges the addresses that others replaced.
	PurgesOldAddress,
	PurgesPhone,
	PurgesPassword,
	/// Purges every value that is current.
	PurgesAll,
	/// Restores everything that is purged.
	Restores,
	/// Makes the editor a viewer.
	Demotes,
	/// Purges, by its header, all that the case started with, and states nothing again.
	Destroys,
}

/// One thing that somebody does in a case, once it has some of the acts before it.
#[derive(Clone, Debug)]
struct Act {
	who: Who,
	deed: Deed,
	/// The acts that it knows, by their numbers, and those that they know.
	knows: BTreeSet<usize>,
}

/// What a case starts with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Start {
	/// The editor writes an address, a phone number and a password, and then replaces the
	/// address, and adds a note.
	Edited,
	/// The editor and the admin write the same address, phone number and password at once, as
	/// devices that run one migration do.
	Twice,
}

/// A case, which is checked in every order of arrival.
struct Case {
	members: bool,
	start: Start,
	acts: Vec<Act>,
}

impl Display for Case {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		formatter.write_str(if self.members {
			"members"
		} else {
			"no members"
		})?;
		formatter.write_str(match self.start {
			Start::Edited => ", edited",
			Start::Twice => ", twice",
		})?;
		for (number, act) in self.acts.iter().enumerate() {
			let does = match act.deed {
				Deed::Writes => "writes an address",
				Deed::PurgesAddress => "purges the address",
				Deed::PurgesOldAddress => "purges the old address",
				Deed::PurgesPhone => "purges the phone",
				Deed::PurgesPassword => "purges the password",
				Deed::PurgesAll => "purges all",
				Deed::Restores => "restores",
				Deed::Demotes => "demotes the editor",
				Deed::Destroys => "destroys",
			};
			write!(formatter, "; {number} {} {does}", act.who)?;
			for (nth, known) in act.knows.iter().enumerate() {
				write!(
					formatter,
					"{} {known}",
					if nth == 0 { " after" } else { "" }
				)?;
			}
		}
		Ok(())
	}
}

/// A value of the cases.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Item {
	/// The first address.
	Address,
	/// The address that replaced it.
	NewAddress,
	Phone,
	Note,
	Password,
	/// The address that the act of this number writes.
	Written(usize),
}

impl Item {
	/// Those of a case of `acts` acts.
	fn all(acts: usize) -> impl Iterator<Item = Self> {
		let first = [
			Self::Address,
			Self::NewAddress,
			Self::Phone,
			Self::Note,
			Self::Password,
		];
		first.into_iter().chain((0..acts).map(Self::Written))
	}

	const fn field(self) -> &'static str {
		match self {
			Self::Address | Self::NewAddress | Self::Written(_) => ADDRESS,
			Self::Phone => PHONE,
			Self::Note => NOTE,
			Self::Password => PASSWORD,
		}
	}
}

/// What a change says of a value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Part {
	Has(Item),
	Replaced(Item),
}

/// What a change does, for the reckoning: changes are known by their numbers, those that a case
/// starts with first.
#[derive(Clone, Debug)]
struct Doing {
	who: Who,
	/// Its time, in milliseconds into the case.
	at: u64,
	knows: BTreeSet<usize>,
	/// What it says, each part with the change that said it first: itself, but for what a purge
	/// states again.
	says: BTreeSet<(usize, Part)>,
	purges: BTreeSet<usize>,
	purges_password: bool,
	restores: BTreeSet<usize>,
	restores_password: bool,
	demotes: bool,
}

impl Doing {
	/// Whether something that was destroyed may be purged no longer through it, so that it is
	/// missing until another replica offers it again.
	fn brings_back(&self) -> bool {
		self.demotes || self.restores_password || !self.restores.is_empty()
	}

	/// Whether its header alone says what role it needs, as it does more than write.
	fn header_decides(&self) -> bool {
		self.brings_back()
			|| self.purges_password
			|| !self.purges.is_empty()
			|| (self.says.iter()).any(|(_, part)| *part == Part::Has(Item::Password))
	}
}

/// What is right where a replica has some of the changes.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Right {
	/// The changes that count.
	counting: BTreeSet<usize>,
	purged: BTreeSet<usize>,
	password_purged: bool,
	/// Every value that shows, in a field or its history, with the time that it counts from.
	shown: BTreeMap<Item, u64>,
	/// Those that a field has now.
	current: BTreeSet<Item>,
}

/// What an act came to.
#[derive(Clone, Debug)]
struct Done {
	/// The numbers of its changes, in their order: one, or, of a purge, one more where two
	/// changes that it purges each sealed the password, which stays.
	changes: Vec<usize>,
	/// The values that its author meant to purge.
	taking: BTreeSet<Item>,
	/// The values that were gone before, by purges that it took over, and so are gone for good
	/// by it too.
	gone_before: BTreeSet<Item>,
}

/// The changes of a case, as they are reckoned with, without a log.
struct Reckoning {
	members: bool,
	changes: Vec<Doing>,
	/// How many of them the case starts with.
	first: usize,
	acts: Vec<Done>,
}

impl Reckoning {
	fn new(members: bool, start: Start) -> Self {
		let doing = |who, at, knows: &[usize], says: &[Part]| {
			let number = usize::from(at != 10);
			Doing {
				who,
				at,
				knows: knows.iter().copied().collect(),
				says: says.iter().map(|&part| (number, part)).collect(),
				purges: BTreeSet::new(),
				purges_password: false,
				restores: BTreeSet::new(),
				restores_password: false,
				demotes: false,
			}
		};
		let written = [Item::Address, Item::Phone, Item::Password].map(Part::Has);
		let edited = [
			Part::Has(Item::NewAddress),
			Part::Replaced(Item::Address),
			Part::Has(Item::Note),
		];
		let second = match start {
			Start::Edited => doing(Who::Editor, 20, &[0], &edited),
			Start::Twice => doing(Who::Admin, 20, &[], &written),
		};
		Self {
			members,
			changes: vec![doing(Who::Editor, 10, &[], &written), second],
			first: 2,
			acts: Vec::new(),
		}
	}

	/// The changes of `here` that a replica accepts: those that build only on others of them.
	fn accepted(&self, here: &BTreeSet<usize>) -> BTreeSet<usize> {
		let known = |change: &&usize| self.changes[**change].knows.is_subset(here);
		here.iter().filter(known).copied().collect()
	}

	/// Whether `change` counts among `accepted`: in a space with members, an admin's does; an
	/// editor's unless a change that lowers their role does not build on it, and if what it
	/// purges or restores is the editor's alone; and nobody else's.
	fn counts(&self, change: usize, accepted: &BTreeSet<usize>) -> bool {
		let doing = &self.changes[change];
		if !self.members || doing.who == Who::Admin {
			return true;
		}
		let lowered = (accepted.iter().map(|&other| &self.changes[other]))
			.any(|other| other.demotes && !other.knows.contains(&change));
		let names_password = doing.purges_password || doing.restores_password;
		let mut named = (doing.purges.union(&doing.restores).copied()).chain(
			(doing.knows.iter().copied()).filter(|&known| {
				names_password
					&& matches!(self.changes[known].who, Who::Admin | Who::Editor)
					&& self.says(known, Part::Has(Item::Password))
			}),
		);
		doing.who == Who::Editor
			&& !lowered
			&& named.all(|named| self.changes[named].who == Who::Editor)
	}

	fn says(&self, change: usize, part: Part) -> bool {
		self.changes[change]
			.says
			.iter()
			.any(|(_, said)| *said == part)
	}

	/// What is right on a replica that has the changes `here`. What a counting change purges is
	/// purged, unless a counting change that builds on it restores it. The other counting
	/// changes say what shows: each value from the time of the change that first said it, and
	/// now, if none of them replaced it.
	fn right(&self, here: &BTreeSet<usize>) -> Right {
		let accepted = self.accepted(here);
		let counting: BTreeSet<usize> = (accepted.iter().copied())
			.filter(|&change| self.counts(change, &accepted))
			.collect();
		let doing = |change: usize| &self.changes[change];
		let restored = |by: usize, restores: &dyn Fn(&Doing) -> bool| {
			(counting.iter().map(|&change| doing(change)))
				.any(|other| other.knows.contains(&by) && restores(other))
		};
		let mut purged = BTreeSet::new();
		let mut password_purged = false;
		for &by in &counting {
			let gone = doing(by).purges.iter().copied();
			purged.extend(
				gone.filter(|named| !restored(by, &|other| other.restores.contains(named))),
			);
			password_purged |=
				doing(by).purges_password && !restored(by, &|other| other.restores_password);
		}
		let mut shown: BTreeMap<Item, u64> = BTreeMap::new();
		let mut replaced = BTreeSet::new();
		for &change in counting.difference(&purged) {
			for &(first, part) in &doing(change).says {
				match part {
					Part::Has(Item::Password) => {}
					Part::Has(item) => {
						let at = doing(first).at;
						let known = shown.entry(item).or_insert(at);
						*known = at.min(*known);
					}
					Part::Replaced(item) => {
						replaced.insert(item);
					}
				}
			}
		}
		// A sealed value opens from the first change that seals it, by the changes' own times.
		let sealing = (counting.difference(&purged).map(|&change| doing(change)))
			.flat_map(|by| by.says.iter().map(move |said| (by.at, said)))
			.filter(|(_, (_, part))| !password_purged && *part == Part::Has(Item::Password));
		if let Some((_, (first, _))) = sealing.min() {
			shown.insert(Item::Password, doing(*first).at);
		}
		let current = (shown.keys().copied())
			.filter(|item| !replaced.contains(item))
			.collect();
		Right {
			counting,
			purged,
			password_purged,
			shown,
			current,
		}
	}

	/// The orders in which the changes of each act come together, in their order or the other
	/// way round: every order of the acts, after what the case starts with, or, if `shuffled`,
	/// with each change that it starts with anywhere among them.
	fn orders_by_act(&self, shuffled: bool) -> Vec<Vec<usize>> {
		let acts = self.acts.iter().map(|act| act.changes.clone());
		let (before, apart): (Vec<usize>, Vec<Vec<usize>>) = if shuffled {
			let first = (0..self.first).map(|change| vec![change]);
			(Vec::new(), first.chain(acts).collect())
		} else {
			((0..self.first).collect(), acts.collect())
		};
		let ways: &[bool] = if apart.iter().any(|changes| changes.len() > 1) {
			&[false, true]
		} else {
			&[false]
		};
		let in_order = |order: &[usize], back: bool| {
			let changes = order.iter().flat_map(|&at| {
				let mut changes = apart[at].clone();
				if back {
					changes.reverse();
				}
				changes
			});
			before.iter().copied().chain(changes).collect()
		};
		(orders(apart.len()).iter())
			.flat_map(|order| ways.iter().map(|&back| in_order(order, back)))
			.collect()
	}

	/// Adds the act of this number, and returns whether there is anything for it to do.
	fn add(&mut self, number: usize, act: &Act) -> bool {
		let known = act
			.knows
			.iter()
			.flat_map(|&known| &self.acts[known].changes);
		let knows: BTreeSet<usize> = (0..self.first).chain(known.copied()).collect();
		let change = self.changes.len();
		let right = self.right(&knows);
		let mut doing = Doing {
			who: act.who,
			at: 1_000 * (number as u64 + 1),
			knows,
			says: BTreeSet::new(),
			purges: BTreeSet::new(),
			purges_password: false,
			restores: BTreeSet::new(),
			restores_password: false,
			demotes: act.deed == Deed::Demotes,
		};
		let is_address = |item: &Item| item.field() == ADDRESS;
		let current = right.current.iter().copied();
		let mut purging: BTreeSet<Item> = BTreeSet::new();
		match act.deed {
			Deed::Writes => {
				(doing.says).insert((change, Part::Has(Item::Written(number))));
				let replacing = current.filter(is_address);
				(doing.says).extend(replacing.map(|item| (change, Part::Replaced(item))));
			}
			Deed::PurgesAddress => purging.extend(current.filter(is_address)),
			Deed::PurgesOldAddress => {
				let old = right
					.shown
					.keys()
					.filter(|item| !right.current.contains(item));
				purging.extend(old);
			}
			Deed::PurgesPhone => purging.extend(current.filter(|&item| item == Item::Phone)),
			Deed::PurgesPassword => {
				purging.extend(current.filter(|&item| item == Item::Password));
			}
			Deed::PurgesAll => purging.extend(current),
			Deed::Restores => {
				doing.restores.clone_from(&right.purged);
				doing.restores_password = right.password_purged;
			}
			Deed::Destroys => {
				doing.purges = (0..self.first).collect();
				doing.purges_password = true;
			}
			Deed::Demotes => {}
		}
		doing.purges_password |= purging.contains(&Item::Password);
		let first = self.changes.len();
		let apart = self.purge(&mut doing, &purging, &right);
		let nothing = doing.says.is_empty()
			&& doing.purges.is_empty()
			&& !doing.purges_password
			&& doing.restores.is_empty()
			&& !doing.restores_password
			&& !doing.demotes;
		if !nothing {
			self.changes.push(doing);
		}
		for mut next in apart {
			// Each builds on those before it.
			next.knows.extend(first..self.changes.len());
			self.changes.push(next);
		}
		let named = self.changes[first..].iter().flat_map(|doing| &doing.purges);
		let gone_before = (named.filter(|named| right.purged.contains(named)))
			.flat_map(|&named| self.changes[named].says.iter())
			.filter_map(|&(_, part)| match part {
				Part::Has(item) if !right.shown.contains_key(&item) => Some(item),
				_ => None,
			})
			.collect();
		self.acts.push(Done {
			changes: (first..self.changes.len()).collect(),
			taking: purging,
			gone_before,
		});
		self.changes.len() > first
	}

	/// Has `doing` purge every change it knows that says one of the values, and say again what
	/// else each said, and what was taken away in it. Returns a purge apart of each whose
	/// password another of them sealed too, as one change says again one sealing of it.
	fn purge(&self, doing: &mut Doing, purging: &BTreeSet<Item>, right: &Right) -> Vec<Doing> {
		let mut apart: Vec<Doing> = Vec::new();
		let mut all: Vec<usize> = right.counting.difference(&right.purged).copied().collect();
		all.sort_by_key(|&known| self.changes[known].at);
		for known in all {
			let says = &self.changes[known].says;
			let is_taken = |part: &Part| matches!(part, Part::Has(item) if purging.contains(item));
			let ordinary = |part: &Part| is_taken(part) && *part != Part::Has(Item::Password);
			if !says.iter().any(|(_, part)| ordinary(part)) {
				continue;
			}
			// What an earlier purge that says it again had purged stays purged without it.
			let first = (says.iter().filter(|(_, part)| ordinary(part)))
				.map(|&(first, _)| first)
				.filter(|&first| first != known);
			for first in first {
				(doing.purges).extend(self.purges_of(known, first));
			}
			let rest: BTreeSet<(usize, Part)> = (says.iter().copied())
				.filter(|(_, part)| !is_taken(part))
				.collect();
			let sealed = |says: &BTreeSet<(usize, Part)>| {
				says.iter()
					.find(|(_, part)| *part == Part::Has(Item::Password))
					.map(|&(first, _)| first)
			};
			let its = sealed(&rest);
			let mut others = std::iter::once(&mut *doing).chain(&mut apart);
			let taking = others.find(|other| {
				its.is_none() || sealed(&other.says).is_none_or(|sealed| its == Some(sealed))
			});
			if let Some(taking) = taking {
				taking.purges.insert(known);
				taking.says.extend(rest);
			} else {
				let mut one = doing.clone();
				(one.purges, one.says) = ([known].into(), rest);
				one.purges_password = false;
				apart.push(one);
			}
		}
		apart
	}

	/// The change `first`, and every purge of it that `purge` purged, or that one of those did.
	fn purges_of(&self, purge: usize, first: usize) -> BTreeSet<usize> {
		let mut found: BTreeSet<usize> = [first].into();
		let mut next: Vec<usize> = self.changes[purge].purges.iter().copied().collect();
		while let Some(earlier) = next.pop() {
			let its = &self.changes[earlier].purges;
			if its.contains(&first) {
				found.insert(earlier);
			}
			next.extend(its);
		}
		found
	}

	/// Checks by the words of rule 10 alone what shows in the end: a value that a counting change
	/// wrote stays unless a counting one took it, and one that was taken is gone, unless
	/// something was restored or another change that says it was not known as it was taken. What
	/// a purge took that another took over stays gone with that one.
	fn follows_the_rule(&self, right: &Right, shown: &Shown) -> Result<(), String> {
		let counting: Vec<&Doing> = right.counting.iter().map(|&at| &self.changes[at]).collect();
		// An act of which only a part counts took what that part could.
		let counts = |change: &usize| right.counting.contains(change);
		for item in Item::all(self.changes.len() - self.first) {
			let is_there = shown.shown.contains_key(&item);
			let written = (right.counting.iter()).any(|&change| {
				self.changes[change]
					.says
					.contains(&(change, Part::Has(item)))
			});
			let taking = || self.acts.iter().filter(|act| act.taking.contains(&item));
			let mut gone = (self.acts.iter())
				.filter(|act| act.taking.contains(&item) || act.gone_before.contains(&item));
			if written && !gone.any(|act| act.changes.iter().any(counts)) && !is_there {
				return Err(format!("{item:?} is gone, though nobody took it"));
			}
			let restored = counting
				.iter()
				.any(|doing| doing.restores_password || !doing.restores.is_empty());
			let every_saying = |act: &Done| {
				let last = act.changes.last().expect("it does something");
				(right.counting.iter()).all(|&change| {
					self.changes[*last].knows.contains(&change)
						|| !self.says(change, Part::Has(item))
				})
			};
			let took = |act: &&Done| act.changes.iter().all(counts) && every_saying(act);
			if !restored && is_there && taking().any(|act| took(&act)) {
				return Err(format!("{item:?} shows, though it was purged"));
			}
		}
		Ok(())
	}
}

/// How the parts of changes arrive.
#[derive(Clone, Copy, Debug)]
enum Arrival {
	Whole,
	/// Payloads and keys come after every header.
	PartsLate,
	/// Keys come after every header and payload.
	KeysLate,
}

/// What a log shows of the values, as [`Right`] has it.
#[derive(Debug, PartialEq, Eq)]
struct Shown {
	shown: BTreeMap<Item, u64>,
	current: BTreeSet<Item>,
}

/// The space of the cases, with what they start with.
struct Purging {
	space: Space,
	person: EntityId,
	items: BTreeMap<Item, StatementId>,
	first: Vec<Made>,
}

impl Purging {
	/// The space of cases of at most `acts` acts.
	fn new(members: bool, start: Start, acts: usize) -> Self {
		let rng = &mut TestRng::new("small cases of purges");
		let mut cases = Self {
			space: Space::new(members, rng),
			person: rng.entity_id(),
			items: (Item::all(acts).map(|item| (item, rng.statement_id()))).collect(),
			first: Vec::new(),
		};
		let written = [Item::Address, Item::Phone, Item::Password];
		let write = || written.map(|item| cases.write(item, [])).into();
		let first = cases.commit((Who::Editor, 10), &[], write(), rng);
		let second = match start {
			Start::Edited => {
				let edited = vec![
					cases.write(Item::NewAddress, [Item::Address]),
					cases.write(Item::Note, []),
				];
				cases.commit((Who::Editor, 20), std::slice::from_ref(&first), edited, rng)
			}
			Start::Twice => cases.commit((Who::Admin, 20), &[], write(), rng),
		};
		cases.first = vec![first, second];
		cases
	}

	/// The operation that writes an item in place of others.
	fn write(&self, item: Item, replacing: impl IntoIterator<Item = Item>) -> Operation {
		let value = text(&format!("{item:?}"));
		let statement = Statement::new(self.items[&item], self.person, field(item.field()), value);
		let replacing = replacing.into_iter().map(|other| self.items[&other]);
		Operation::replace(statement, replacing)
	}

	/// The change that `who` commits `after` milliseconds into the case, who has `known`.
	fn commit(
		&self,
		(who, after): (Who, u64),
		known: &[Made],
		operations: Vec<Operation>,
		rng: &mut TestRng,
	) -> Made {
		let mut log = self.space.maker(who, known);
		let keys = &self.space.keys;
		let parcel = (self.space).commit(who, (&mut log, keys), operations, after, rng);
		let password = self.items[&Item::Password];
		let sealed = parcel.change.sealed().contains_key(&password);
		let wrapped = log.wrapped_keys_of(password).infallible();
		Made {
			parcel,
			record_keys: (wrapped.into_iter().filter(|_| sealed))
				.map(|key| (password, key))
				.collect(),
		}
	}

	/// Makes the changes of the act of this number, the last that was reckoned, whose author
	/// has the changes that it knows: as a replica makes them, but for one that a replica would
	/// not make. An error if what a replica makes is not as reckoned.
	fn make(
		&self,
		act: &Act,
		(reckoning, nth): (&Reckoning, usize),
		made: &[Made],
		rng: &mut TestRng,
	) -> Result<Vec<Made>, String> {
		let done = &reckoning.acts[nth];
		let number = done.changes[0];
		let doing = &reckoning.changes[number];
		let known: Vec<Made> = doing
			.knows
			.iter()
			.map(|&known| made[known].clone())
			.collect();
		let changes = |numbers: &BTreeSet<usize>| -> BTreeSet<ChangeId> {
			numbers.iter().map(|&number| made[number].id()).collect()
		};
		let password = self.items[&Item::Password];
		let mut log = self.space.maker(act.who, &known);
		let keys = &self.space.keys;
		if doing
			.knows
			.iter()
			.any(|&known| reckoning.changes[known].brings_back())
		{
			// Its author has what a purge destroyed, from another replica.
			for made in &known {
				made.give(&mut log, keys);
			}
		}
		let mut hostile = draft(&log, doing.at);
		let parcel = match act.deed {
			Deed::Writes => {
				let replacing = doing.says.iter().filter_map(|(_, part)| match part {
					Part::Replaced(item) => Some(*item),
					Part::Has(_) => None,
				});
				let item = Item::Written(nth);
				let operations = vec![self.write(item, replacing)];
				(self.space).commit(act.who, (&mut log, keys), operations, doing.at, rng)
			}
			Deed::Demotes => {
				let role = Value::Text("viewer".to_owned());
				let operations = vec![assert(rng, self.space.editor, fields::ROLE, role)];
				(self.space).commit(act.who, (&mut log, keys), operations, doing.at, rng)
			}
			Deed::Destroys => {
				hostile.purges.changes = changes(&doing.purges);
				hostile.purges.statements = [password].into();
				self.space.sign(act.who, &hostile, rng)
			}
			Deed::Restores => {
				let restores = Restores {
					changes: changes(&doing.restores),
					statements: (doing.restores_password.then_some(password))
						.into_iter()
						.collect(),
					blobs: BTreeSet::new(),
				};
				hostile.restores = restores.clone();
				let counts = reckoning.counts(number, &doing.knows);
				let key = self.space.key(act.who);
				match log.restore_purged(key, keys, restores, at(doing.at), rng) {
					Ok(parcel) if counts => parcel,
					Err(LogError::CannotRestore) if !counts => {
						self.space.sign(act.who, &hostile, rng)
					}
					other => return Err(format!("restoring gives {other:?}")),
				}
			}
			Deed::PurgesAddress
			| Deed::PurgesOldAddress
			| Deed::PurgesPhone
			| Deed::PurgesPassword
			| Deed::PurgesAll => {
				let taking = done.taking.iter();
				let statements: Vec<StatementId> = taking.map(|item| self.items[item]).collect();
				let key = self.space.key(act.who);
				let purges = (log.purge(key, keys, statements, at(doing.at), rng))
					.map_err(|error| format!("purging gives {error}"))?;
				let named: Vec<&BTreeSet<ChangeId>> = (purges.iter())
					.map(|purge| &purge.change.purges().changes)
					.collect();
				let right = (done.changes.iter()).map(|&at| changes(&reckoning.changes[at].purges));
				if !right.eq(named.iter().copied().cloned()) {
					return Err(format!("{} purges name other changes", purges.len()));
				}
				return Ok(purges.into_iter().map(Made::from).collect());
			}
		};
		Ok(vec![parcel.into()])
	}

	/// What a log shows.
	fn shown(&self, log: &Log) -> Shown {
		let mut shown = BTreeMap::new();
		let mut current = BTreeSet::new();
		for (&item, &id) in &self.items {
			if let Some(recorded) = log.state().storage().get(id).infallible() {
				shown.insert(item, recorded.at.millis() - at(0));
			}
			let now = log.state().current(self.person, &field(item.field()));
			if now.infallible().iter().any(|statement| statement.id == id) {
				current.insert(item);
			}
		}
		Shown { shown, current }
	}

	/// Checks a case in every order of arrival, but that what the case starts with comes first
	/// unless `shuffled`, and that the changes of one act come together where there are many.
	/// Returns in how many, or `None` if one of its acts has nothing to do.
	fn check(
		&self,
		case: &Case,
		shuffled: bool,
		tell: &dyn Fn(&str),
	) -> Option<Result<usize, String>> {
		let rng = &mut TestRng::new(&case.to_string());
		let mut reckoning = Reckoning::new(case.members, case.start);
		let mut made = self.first.clone();
		for (number, act) in case.acts.iter().enumerate() {
			if !reckoning.add(number, act) {
				return None;
			}
			match self.make(act, (&reckoning, number), &made, rng) {
				Ok(next) => made.extend(next),
				Err(wrong) => return Some(Err(format!("act {number}: {wrong}"))),
			}
		}
		let mut ran = 0;
		let every_order = if shuffled && made.len() <= ALL_ORDERS {
			orders(made.len())
		} else {
			reckoning.orders_by_act(shuffled)
		};
		for order in every_order {
			for arrival in [Arrival::Whole, Arrival::PartsLate, Arrival::KeysLate] {
				tell(&format!("{arrival:?} {order:?}"));
				if let Err(wrong) = self.arrive(&reckoning, &made, (&order, arrival), tell) {
					return Some(Err(format!("{arrival:?} {order:?}, {wrong}")));
				}
				ran += 1;
			}
		}
		Some(Ok(ran))
	}

	/// Has the changes arrive in this order, and compares what the log shows with what is right,
	/// after each and in the end, once another replica offered all of them again.
	fn arrive(
		&self,
		reckoning: &Reckoning,
		made: &[Made],
		(order, arrival): (&[usize], Arrival),
		tell: &dyn Fn(&str),
	) -> Result<(), String> {
		let mut log = self.space.replica();
		let keys = &self.space.keys;
		// Something destroyed and then no longer purged is missing until it is offered again.
		let brings_back = (reckoning.changes.iter())
			.any(|doing| doing.demotes || !doing.restores.is_empty() || doing.restores_password);
		let mut here = BTreeSet::new();
		for &number in order {
			let mut parcel = made[number].parcel.clone();
			match arrival {
				Arrival::Whole => made[number].give(&mut log, keys),
				Arrival::PartsLate => {
					parcel.payload = None;
					parcel.keys.clear();
				}
				Arrival::KeysLate => parcel.keys.clear(),
			}
			if !matches!(arrival, Arrival::Whole) {
				(log.receive(parcel, keys, received())).map_err(|error| error.to_string())?;
			}
			here.insert(number);
			let right = reckoning.right(&here);
			let shown = self.shown(&log);
			tell(&format!("    {number}: {shown:?}"));
			// Nobody is demoted before the change that does it can be read.
			let unread = |number: &usize| reckoning.changes[*number].demotes;
			if matches!(arrival, Arrival::Whole) || !here.iter().any(unread) {
				self.compare_purged(&log, (reckoning, made), &here, &right)
					.map_err(|wrong| format!("after {number}: {wrong}"))?;
			}
			let strict = matches!(arrival, Arrival::Whole) && !brings_back;
			compare(&shown, &right, strict).map_err(|wrong| format!("after {number}: {wrong}"))?;
		}
		let right = reckoning.right(&here);
		for (again, strict) in [(false, !brings_back), (true, true)] {
			for &number in order {
				made[number].give(&mut log, keys);
			}
			let shown = self.shown(&log);
			tell(&format!(
				"    {}: {shown:?}",
				if again { "again" } else { "all" }
			));
			self.compare_purged(&log, (reckoning, made), &here, &right)?;
			compare(&shown, &right, strict)?;
			if strict {
				reckoning.follows_the_rule(&right, &shown)?;
			}
		}
		Ok(())
	}

	/// Compares which changes a log counts, and what it holds as purged, with what is right.
	fn compare_purged(
		&self,
		log: &Log,
		(reckoning, made): (&Reckoning, &[Made]),
		here: &BTreeSet<usize>,
		right: &Right,
	) -> Result<(), String> {
		let numbers = |is: &dyn Fn(ChangeId) -> bool| -> BTreeSet<usize> {
			(reckoning.accepted(here).into_iter())
				.filter(|&number| is(made[number].id()))
				.collect()
		};
		// Whether one counts that only writes, its payload decides, once it is read.
		let keys = &self.space.keys;
		let decided = |number: &usize| {
			reckoning.changes[*number].header_decides()
				|| (log.payload(made[*number].id(), keys)).is_ok_and(|payload| payload.is_some())
		};
		let counting = numbers(&|id| !log.is_set_aside(id).infallible());
		let differ = counting.symmetric_difference(&right.counting);
		if let Some(wrong) = differ.copied().find(decided) {
			return Err(format!(
				"{counting:?} count, but {:?} should, at least {wrong}",
				right.counting
			));
		}
		let purged = numbers(&|id| log.is_change_purged(id).infallible());
		if purged != right.purged {
			return Err(format!(
				"{purged:?} are purged, but {:?} should be",
				right.purged
			));
		}
		let password = self.items[&Item::Password];
		if log.is_purged(password).infallible() != right.password_purged {
			let should = right.password_purged;
			return Err(format!("whether the password is purged should be {should}"));
		}
		// What is purged is destroyed.
		let kept = purged.iter().map(|&number| log.parcel(made[number].id()));
		let destroyed = (kept.map(|parcel| parcel.infallible().expect("accepted")))
			.all(|parcel| parcel.payload.is_none() && parcel.keys.is_empty());
		if !destroyed {
			return Err("a purged change keeps its payload or key".to_owned());
		}
		if right.password_purged && !log.wrapped_keys_of(password).infallible().is_empty() {
			return Err("the purged password keeps a key".to_owned());
		}
		Ok(())
	}
}

/// Compares what a log shows with what is right; or only that it shows nothing else, where it is
/// not `strict`, as some parts are missing.
fn compare(shown: &Shown, right: &Right, strict: bool) -> Result<(), String> {
	let same = if strict {
		shown.shown == right.shown && shown.current == right.current
	} else {
		(shown.shown.keys()).all(|item| right.shown.contains_key(item))
	};
	if same {
		return Ok(());
	}
	let (all, now) = (&right.shown, &right.current);
	Err(format!("{shown:?}, but {all:?} and now {now:?} is right"))
}

/// Every case of `count` acts from `menu`, each knowing any of the acts before it that hold
/// together.
fn cases(members: bool, start: Start, menu: &[(Who, Deed)], count: usize) -> Vec<Case> {
	let mut all: Vec<Vec<Act>> = vec![Vec::new()];
	for number in 0..count {
		all = (all.iter())
			.flat_map(|acts| {
				let known = sets(number, number, |known| acts[known].knows.clone());
				let next = (menu.iter()).flat_map(move |&(who, deed)| {
					(known.clone().into_iter()).map(move |knows| Act { who, deed, knows })
				});
				next.map(|act| acts.iter().cloned().chain([act]).collect())
			})
			.collect();
	}
	let case = |acts| Case {
		members,
		start,
		acts,
	};
	all.into_iter().map(case).collect()
}

/// Checks these cases, which are of the same space, in `count` arrivals together. Those in which
/// an act has nothing to do are passed over.
fn check(cases: &[Case], shuffled: bool, count: usize) {
	let acts = cases.iter().map(|case| case.acts.len()).max();
	let first = cases.first().expect("a case");
	let purging = Purging::new(first.members, first.start, acts.unwrap_or(0));
	let ran = AtomicUsize::new(0);
	check_all(cases, cases.len(), |case, tell| {
		let checked = purging.check(case, shuffled, tell);
		checked.unwrap_or(Ok(0)).map(|arrivals| {
			ran.fetch_add(arrivals, Ordering::Relaxed);
		})
	});
	if !is_one_alone() {
		assert_eq!(ran.into_inner(), count, "as many arrivals as the test says");
	}
}

const DEEDS: [Deed; 7] = [
	Deed::Writes,
	Deed::PurgesAddress,
	Deed::PurgesPassword,
	Deed::PurgesAll,
	Deed::Restores,
	Deed::PurgesOldAddress,
	Deed::PurgesPhone,
];

/// These deeds, all done by the admin, as it makes no difference in a space without members.
fn anyones(deeds: &[Deed]) -> Vec<(Who, Deed)> {
	deeds.iter().map(|&deed| (Who::Admin, deed)).collect()
}

/// The deeds of an admin and an editor, and of three who may not purge.
fn everyones() -> Vec<(Who, Deed)> {
	let mut menu = Vec::new();
	for who in [Who::Admin, Who::Editor] {
		menu.extend(
			[
				Deed::Writes,
				Deed::PurgesAddress,
				Deed::PurgesOldAddress,
				Deed::PurgesPhone,
				Deed::PurgesPassword,
				Deed::PurgesAll,
				Deed::Restores,
			]
			.map(|deed| (who, deed)),
		);
	}
	menu.push((Who::Admin, Deed::Demotes));
	menu.extend([Who::Viewer, Who::Agent, Who::Lost].map(|who| (who, Deed::Destroys)));
	menu
}

#[test]
fn a_purge_takes_what_it_names_and_nothing_else() {
	let menu = anyones(&DEEDS[..5]);
	check(&cases(false, Start::Edited, &menu, 2), true, 2_160);
	check(&cases(false, Start::Twice, &menu, 2), true, 5_688);
}

/// 4,802 cases in 1,004,040 arrivals: about five minutes in a release build.
#[test]
#[ignore = "long: every order of three acts and what they start with, run by hand in release"]
fn a_purge_takes_what_it_names_and_nothing_else_in_three_acts() {
	let menu = anyones(&DEEDS);
	check(&cases(false, Start::Edited, &menu, 3), true, 487_800);
	check(&cases(false, Start::Twice, &menu, 3), true, 516_240);
}

#[test]
fn a_purge_counts_only_from_whoever_may_purge() {
	let menu = [
		(Who::Admin, Deed::Demotes),
		(Who::Admin, Deed::PurgesAddress),
		(Who::Admin, Deed::Restores),
		(Who::Editor, Deed::Writes),
		(Who::Editor, Deed::PurgesAddress),
		(Who::Editor, Deed::PurgesPassword),
		(Who::Agent, Deed::Destroys),
	];
	check(&cases(true, Start::Edited, &menu, 2), false, 420);
}

#[test]
fn what_an_admin_purged_stays_purged_without_an_earlier_purge() {
	let menu = [
		(Who::Admin, Deed::Demotes),
		(Who::Admin, Deed::PurgesAll),
		(Who::Editor, Deed::PurgesAddress),
	];
	check(&cases(true, Start::Edited, &menu, 3), false, 2_232);
}

/// 19,208 cases in 485,820 arrivals: about five minutes in a release build.
#[test]
#[ignore = "long: every order of three acts of five people, run by hand in release"]
fn a_purge_counts_only_from_whoever_may_purge_in_three_acts() {
	check(&cases(true, Start::Edited, &everyones(), 3), false, 485_820);
}
