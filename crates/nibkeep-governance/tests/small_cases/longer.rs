//! Longer cases at random: more changes than there is time to go through every case of, by
//! three admins with two devices each, any of which may write what an honest one would not.
//! There are three kinds: the admins alone, with a group in the space that two of them are in
//! too, and with one of them who has two records in the space and keys that move between them.
//!
//! Where changes wait for each other in a ring, a few answers contradict themselves
//! ([known limits](https://github.com/nibkeep/nibkeep/blob/main/docs/Known-limits.md#trust-between-devices)),
//! so the long runs say how many cases they may report. That number only goes down.

use std::sync::Mutex;

use nibkeep_governance::Role;
use nibkeep_testkit::TestRng;

use super::groups::{self, GroupAct};
use super::reckoning::Reckoning;
use super::world::{Act, Case, Change, Key, Person, Set, World, each, holds};
use super::{ENDED, SECOND, check, set};

/// Each member's two devices, those of the member who became an admin first first, and of a
/// member's the one that was listed first.
const DEVICES: [[Key; 2]; 3] = [
	[Key::Desktop, Key::Laptop],
	[Key::Partners, Key::PartnersNew],
	[Key::Sisters, Key::SistersNew],
];

/// A case with five to nine changes added at random to those that begin it, each of which
/// knows some of those before it; and which begin it. A `grouped` one has a group in the space
/// that the partner and the sister are in too.
fn case_at_random(seed: u64, grouped: bool) -> (Case, Set) {
	let mut rng = TestRng::new(&format!("a longer case, {seed}"));
	let mut one_of = |many: usize| usize::from(u16::from_le_bytes(rng.bytes())) % many;
	let mut beginning = groups::beginning();
	beginning.truncate(if grouped { beginning.len() } else { 1 });
	beginning.extend([
		(Key::Desktop, Act::Invite(Key::Partners, Role::Admin)),
		(Key::Desktop, Act::Invite(Key::Sisters, Role::Admin)),
		(Key::Desktop, Act::List(Key::Laptop, Person::Founder)),
		(Key::Partners, Act::List(Key::PartnersNew, Person::Partner)),
		(Key::Sisters, Act::List(Key::SistersNew, Person::Sister)),
	]);
	let mut case = Case {
		step: SECOND,
		changes: Vec::new(),
	};
	for (author, act) in beginning {
		let below = case.all();
		case.changes.push(Change { author, act, below });
	}
	let begun = case.all();
	for _ in 0..5 + one_of(5) {
		let own = DEVICES[one_of(3)];
		let person = DEVICES[one_of(3)][0].owner();
		let act = match one_of(16) {
			0..=2 => Act::Give(person, [Role::None, Role::Viewer, Role::Admin][one_of(3)]),
			3..=6 => Act::Revoke(own[one_of(2)]),
			7..=10 => Act::List(own[one_of(2)], own[0].owner()),
			11 | 12 => Act::Group(GroupAct::KeepOut(
				DEVICES[1 + one_of(2)][one_of(2)],
				one_of(3) > 0,
			)),
			13 if grouped => Act::Group(GroupAct::Give([Role::None, Role::Viewer][one_of(2)])),
			14 if grouped => Act::Group(GroupAct::Anchor(1 + one_of(6))),
			_ => Act::Pass,
		};
		let below = (0..case.changes.len())
			.filter(|&at| holds(begun, at) || one_of(3) == 0)
			.fold(0, |set: Set, at| set | (1 << at) | case.changes[at].below);
		case.changes.push(Change {
			author: own[one_of(2)],
			act,
			below,
		});
	}
	(case, begun)
}

/// What a case without a group breaks. Of changes that wait for each other in a ring, one
/// counts though another ends its author where no answer would do without that: as where three
/// admins each end the next, and nobody comes first.
fn broken_alone(world: &mut World, case: &Case, begun: Set) -> Option<String> {
	let (rule, why) = check(world, case).err()?;
	let has_sound_answer = || {
		let added = case.all() & !begun;
		(0..=added)
			.filter(|some| some & !added == 0)
			.any(|some| is_sound(case, begun | some))
	};
	(rule != ENDED || has_sound_answer()).then(|| format!("{rule}: {why}"))
}

/// Whether an answer contradicts nothing: whether just those count that have the right to and
/// that none which counts ends, but for one that was refused as it would leave no admin.
fn is_sound(case: &Case, counting: Set) -> bool {
	let reckoning = Reckoning::new(case, case.all(), counting);
	let could =
		|at: usize| reckoning.has_right(at) && !each(counting).any(|by| reckoning.ends(by, at));
	let missing = |at: usize| could(at) && !reckoning.would_leave_no_admin(at);
	!reckoning.without_admin(case.all())
		&& each(counting & !1).all(could)
		&& !each(case.all() & !counting).any(missing)
}

/// What a case with a group breaks, of the one rule that a removal and a revocation last:
/// what counts though something that counts, by somebody who comes first, ended its author. It
/// may where that counts only with it, or where it counted first of a ring.
fn broken_with_group(world: &mut World, case: &Case, begun: Set) -> Option<String> {
	let group = groups::history();
	let mut decide = |held: Set| world.decide_with((case, held), (&group, group.all()));
	let counting = decide(case.all());
	let reckoning = Reckoning::new(case, case.all(), counting);
	let added = counting & !begun;
	each(added)
		.flat_map(|at| each(added).map(move |by| (at, by)))
		.filter(|&(at, by)| case.apart(at, by) && ends(&case.changes[by], &case.changes[at]))
		.find(|&(at, by)| {
			!reckoning.counts_first(at, by) && holds(decide(case.all() & !(1 << at)), by)
		})
		.map(|(at, by)| {
			format!(
				"{ENDED}: {at} counts though {by} ended its author, of {:?}",
				set(counting)
			)
		})
}

/// Whether one change takes from the author of another, who comes later, what they wrote that
/// one with: their key, or the admin role, which nobody has through a group.
fn ends(by: &Change, of: &Change) -> bool {
	let own = of.author.owner();
	let needs_admin = match of.act {
		Act::Give(person, role) => person != own || role == Role::Admin,
		Act::Group(GroupAct::Give(_)) => true,
		_ => false,
	};
	by.author < of.author
		&& match by.act {
			Act::Revoke(key) => key == of.author,
			Act::Give(person, role) => {
				needs_admin && person == own && by.author.owner() != own && role < Role::Admin
			}
			_ => false,
		}
}

/// A case without one of its changes and those that build on it.
fn without(case: &Case, gone: usize) -> Case {
	let left = each(case.all()).filter(|&at| at != gone && !case.builds_on(at, gone));
	let left: Vec<usize> = left.collect();
	let changes = left.iter().map(|&at| {
		let below = (left.iter().enumerate())
			.filter(|&(_, &earlier)| case.builds_on(at, earlier))
			.fold(0, |set: Set, (place, _)| set | (1 << place));
		Change {
			below,
			..case.changes[at]
		}
	});
	Case {
		step: case.step,
		changes: changes.collect(),
	}
}

/// A group in the space with the partner, who founded it, and the sister, by three devices.
fn group_of_two() -> Case {
	let mut group = groups::history();
	group.changes.truncate(2);
	for (author, act) in [
		(Key::Sisters, Act::List(Key::SistersNew, Person::Sister)),
		(Key::Sisters, Act::List(Key::Laptop, Person::Sister)),
		(Key::Partners, Act::Group(GroupAct::Agree)),
	] {
		let below = group.all();
		group.changes.push(Change { author, act, below });
	}
	group
}

/// The devices in [`case_between_records`].
const BETWEEN_RECORDS: [Key; 6] = [
	Key::Desktop,
	Key::Partners,
	Key::Sisters,
	Key::PartnersNew,
	Key::SistersNew,
	Key::Laptop,
];

/// A case with three to seven changes added at random to those that begin it, and which begin
/// it: the sister is in the space by two records, one of them an admin's that was made for a
/// member of the group, and lists devices from the one on the other, and other people's too.
/// Nobody lowers the founder's record, so there is always an admin.
fn case_between_records(seed: u64) -> (Case, Set) {
	let mut rng = TestRng::new(&format!("a case between records, {seed}"));
	let mut one_of = |many: usize| usize::from(u16::from_le_bytes(rng.bytes())) % many;
	let roles = [Role::Viewer, Role::Admin, Role::Admin];
	let mut case = Case {
		step: SECOND,
		changes: Vec::new(),
	};
	for (author, act) in [
		(Key::Desktop, Act::Found { members: true }),
		(Key::Desktop, Act::Group(GroupAct::Add(Role::Editor))),
		(Key::Desktop, Act::Group(GroupAct::Anchor(4))),
		(Key::Desktop, Act::Invite(Key::Partners, roles[one_of(3)])),
		(Key::Desktop, Act::Invite(Key::Sisters, roles[one_of(3)])),
		(Key::Partners, Act::List(Key::PartnersNew, Person::Partner)),
		(
			Key::Desktop,
			Act::Group(GroupAct::MakeFor(Key::Sisters, Person::Founder)),
		),
		(
			Key::Sisters,
			Act::List(
				Key::SistersNew,
				[Person::Founder, Person::Sister][one_of(2)],
			),
		),
		(
			Key::Sisters,
			Act::List(Key::Laptop, [Person::Founder, Person::Sister][one_of(2)]),
		),
	] {
		let below = case.all();
		case.changes.push(Change { author, act, below });
	}
	let begun = case.all();
	for _ in 0..3 + one_of(5) {
		let author = BETWEEN_RECORDS[1 + one_of(5)];
		let is_partner = author.owner() == Person::Partner;
		let own: &[Key] = if is_partner {
			&[Key::Partners, Key::PartnersNew]
		} else {
			&[Key::Sisters, Key::SistersNew, Key::Laptop]
		};
		let record = if is_partner {
			Person::Partner
		} else {
			[Person::Founder, Person::Sister][one_of(2)]
		};
		let act = match one_of(14) {
			0..=3 => Act::Give(
				[Person::Partner, Person::Sister][one_of(2)],
				[Role::None, Role::Viewer, Role::Admin][one_of(3)],
			),
			4..=7 => Act::Revoke(own[one_of(own.len())]),
			8..=10 => Act::List(own[one_of(own.len())], record),
			11 => Act::List(BETWEEN_RECORDS[1 + one_of(5)], record),
			12 => Act::Group(GroupAct::KeepOut(
				BETWEEN_RECORDS[1 + one_of(5)],
				one_of(3) > 0,
			)),
			_ => Act::Pass,
		};
		let below = (0..case.changes.len())
			.filter(|&at| holds(begun, at) || one_of(3) == 0)
			.fold(0, |set: Set, at| set | (1 << at) | case.changes[at].below);
		case.changes.push(Change { author, act, below });
	}
	(case, begun)
}

/// What such a case breaks: that a revocation which nothing there could end lasts, whatever
/// waits for what, or that which of two changes was made first decides nothing where neither
/// knows of the other, but for what the rules tell by when.
fn broken_between_records(world: &mut World, case: &Case, begun: Set) -> Option<String> {
	let group = group_of_two();
	let mut decide =
		|case: &Case, held: Set| world.decide_with((case, held), (&group, group.all()));
	let counting = decide(case, case.all());
	let added = counting & !begun;
	let changes = &case.changes;
	let revokes = |by: usize, of: usize| changes[by].act == Act::Revoke(changes[of].author);
	// Whatever says, without having seen it, or before it, that its author may not write it.
	let could_end = |by: usize, of: usize| {
		let act = changes[by].act;
		let lowers = matches!(
			act,
			Act::Give(_, Role::None) | Act::Group(GroupAct::KeepOut(_, true))
		);
		by != of && !case.builds_on(by, of) && (revokes(by, of) || lowers)
	};
	for by in each(added).filter(|&by| !each(case.all()).any(|other| could_end(other, by))) {
		let ends = |&at: &usize| revokes(by, at) && case.apart(at, by);
		if let Some(at) = each(added).find(ends) {
			return Some(format!(
				"{at} counts though {by} revokes its author, of {:?}",
				set(counting)
			));
		}
	}
	// Who became an admin first, and who a key was listed for last, is told by when.
	let told_by_when = |one: usize, other: usize| {
		let (one, other) = (&case.changes[one], &case.changes[other]);
		let makes_admin = |act: Act| matches!(act, Act::Give(_, Role::Admin));
		let lists = |act: Act| match act {
			Act::List(key, _) => Some(key),
			_ => None,
		};
		one.author == other.author
			|| makes_admin(one.act)
			|| makes_admin(other.act)
			|| (lists(one.act).is_some() && lists(one.act) == lists(other.act))
	};
	for at in each(case.all() & !begun).skip(1) {
		let before = at - 1;
		if !case.apart(before, at) || told_by_when(before, at) {
			continue;
		}
		let swapped = swapped(case, before);
		let then = swap(decide(&swapped, case.all()), before);
		if then != counting {
			return Some(format!(
				"{:?} count, and {:?} if {before} was made after {at}",
				set(counting),
				set(then)
			));
		}
	}
	None
}

/// Some changes, with the one at a place and the next in each other's.
fn swap(set: Set, at: usize) -> Set {
	let differ = (set >> at ^ set >> (at + 1)) & 1;
	set ^ (differ << at | differ << (at + 1))
}

/// A case with the change at a place made after the next.
fn swapped(case: &Case, at: usize) -> Case {
	let mut swapped = case.clone();
	swapped.changes.swap(at, at + 1);
	for change in &mut swapped.changes {
		change.below = swap(change.below, at);
	}
	swapped
}

/// A kind of cases: how each comes from its number, with which begin it, and what it breaks.
#[derive(Clone, Copy)]
struct Kind {
	case: fn(u64) -> (Case, Set),
	broken: fn(&mut World, &Case, Set) -> Option<String>,
}

const ALONE: Kind = Kind {
	case: |seed| case_at_random(seed, false),
	broken: broken_alone,
};
const WITH_GROUP: Kind = Kind {
	case: |seed| case_at_random(seed, true),
	broken: broken_with_group,
};
const BETWEEN: Kind = Kind {
	case: case_between_records,
	broken: broken_between_records,
};

/// Goes through the first `count` cases, and fails if more than `most` of them break a rule,
/// with the first few, each without the changes that it breaks it without.
fn go_through(count: u64, Kind { case, broken }: Kind, most: usize) {
	let threads = std::thread::available_parallelism().map_or(1, usize::from);
	let found = Mutex::new(Vec::new());
	std::thread::scope(|scope| {
		for thread in 0..threads {
			let found = &found;
			scope.spawn(move || {
				let mut world = World::new();
				for seed in (0..count).skip(thread).step_by(threads) {
					let (case, begun) = case(seed);
					if broken(&mut world, &case, begun).is_some() {
						found.lock().expect("no thread panicked").push(seed);
					}
				}
			});
		}
	});
	let mut found = found.into_inner().expect("no thread panicked");
	found.sort_unstable();
	println!("{} of {count} cases break a rule: {found:?}", found.len());
	if found.len() <= most {
		return;
	}
	let mut world = World::new();
	let told = found.iter().take(3).map(|&seed| {
		let (mut case, begun) = case(seed);
		while let Some(shorter) = each(case.all() & !begun)
			.map(|gone| without(&case, gone))
			.find(|shorter| broken(&mut world, shorter, begun).is_some())
		{
			case = shorter;
		}
		let why = broken(&mut world, &case, begun).unwrap_or_default();
		format!("case {seed}: {why}\n{case:?}")
	});
	let told: Vec<String> = told.collect();
	panic!(
		"{} of {count} cases, not {most}, such as:\n{}",
		found.len(),
		told.join("\n")
	);
}

#[test]
fn some_longer_cases() {
	go_through(30_000, ALONE, 0);
}

#[test]
fn some_longer_cases_with_a_group() {
	go_through(30_000, WITH_GROUP, 0);
}

#[test]
#[ignore = "a million cases, for a release build"]
fn a_million_longer_cases() {
	go_through(1_000_000, ALONE, 21);
}

#[test]
#[ignore = "three million cases, for a release build"]
fn three_million_longer_cases_with_a_group() {
	go_through(3_000_000, WITH_GROUP, 25);
}

#[test]
fn some_cases_between_records() {
	go_through(30_000, BETWEEN, 0);
}

#[test]
#[ignore = "a million cases, for a release build"]
fn a_million_cases_between_records() {
	go_through(1_000_000, BETWEEN, 2);
}
