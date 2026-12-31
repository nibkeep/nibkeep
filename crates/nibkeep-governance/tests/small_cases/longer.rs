//! Longer cases at random: more changes than there is time to go through every case of, by
//! three admins with two devices each, any of which may write what an honest one would not.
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

/// Goes through the first `count` cases, and fails if more than `most` of them break a rule,
/// with the first few, each without the changes that it breaks it without.
fn go_through(count: u64, grouped: bool, most: usize) {
	let broken = if grouped {
		broken_with_group
	} else {
		broken_alone
	};
	let threads = std::thread::available_parallelism().map_or(1, usize::from);
	let found = Mutex::new(Vec::new());
	std::thread::scope(|scope| {
		for thread in 0..threads {
			let found = &found;
			scope.spawn(move || {
				let mut world = World::new();
				for seed in (0..count).skip(thread).step_by(threads) {
					let (case, begun) = case_at_random(seed, grouped);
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
		let (mut case, begun) = case_at_random(seed, grouped);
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
	go_through(30_000, false, 0);
}

#[test]
fn some_longer_cases_with_a_group() {
	go_through(30_000, true, 0);
}

#[test]
#[ignore = "a million cases, for a release build"]
fn a_million_longer_cases() {
	go_through(1_000_000, false, 21);
}

#[test]
#[ignore = "three million cases, for a release build"]
fn three_million_longer_cases_with_a_group() {
	go_through(3_000_000, true, 25);
}
