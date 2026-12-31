//! Every small case of which governing changes count: all that a few devices can write, in
//! every order and with every shape of what builds on what, each checked against the safety
//! rules ([log](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/log.md#13-what-always-holds)).

mod groups;
mod longer;
mod reckoning;
mod tales;
mod world;

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

use nibkeep_governance::Role;

use groups::{GroupAct, ThroughGroup};
use reckoning::Reckoning;
use world::{Act, Case, Change, Key, Person, Set, World, each, holds};

/// The cases of one kind: how they begin, and what may come to it.
struct Cases {
	/// The time from one change to the next, in milliseconds.
	step: u64,
	/// What honest devices wrote, one after the other, each knowing the one before.
	beginning: Vec<(Key, Act)>,
	/// What is added, by whom: at any time after what it builds on, also before a later change
	/// of the beginning.
	moves: Vec<(Key, Act)>,
	/// The history of the group in the space, if there is one.
	group: Option<Case>,
}

impl Cases {
	/// Goes through the cases with `added` changes added, one in `one_in` of them, and says
	/// what broke a rule.
	fn check(&self, name: &str, added: usize, one_in: u64) -> Result<(), String> {
		let start = Instant::now();
		let next = AtomicUsize::new(0);
		let count = AtomicU64::new(0);
		let faults: Mutex<BTreeMap<String, (u64, String)>> = Mutex::new(BTreeMap::new());
		let threads = std::thread::available_parallelism().map_or(1, usize::from);
		std::thread::scope(|scope| {
			for _ in 0..threads {
				scope.spawn(|| {
					let mut world = World::new();
					let mut found: BTreeMap<String, (u64, String)> = BTreeMap::new();
					let mut count_here = 0;
					loop {
						let first = next.fetch_add(1, Ordering::Relaxed);
						if first >= self.moves.len() {
							break;
						}
						let mut place = first as u64;
						let mut case = Case {
							step: self.step,
							changes: Vec::new(),
						};
						self.extend(&mut case, (0, added), first, &mut |case| {
							place += 1;
							if !place.is_multiple_of(one_in) {
								return;
							}
							count_here += 1;
							let checked = match &self.group {
								Some(group) => check_with(&mut world, case, group),
								None => check(&mut world, case),
							};
							if let Err((rule, why)) = checked {
								let fault = found.entry(rule.to_owned()).or_default();
								fault.0 += 1;
								if fault.1.is_empty() || case.changes.len() < 3 {
									fault.1 = format!("{why}\n{case:?}");
								}
							}
						});
					}
					count.fetch_add(count_here, Ordering::Relaxed);
					let mut faults = faults.lock().expect("no thread panicked");
					for (rule, (times, example)) in found {
						let fault = faults.entry(rule).or_default();
						fault.0 += times;
						if fault.1.is_empty() {
							fault.1 = example;
						}
					}
				});
			}
		});
		let count = count.into_inner();
		println!(
			"{name}: {count} cases with {added} added in {:?}",
			start.elapsed()
		);
		let faults = faults.into_inner().expect("no thread panicked");
		let told: Vec<String> = faults
			.iter()
			.map(|(rule, (times, example))| format!("{rule}, in {times} cases, such as: {example}"))
			.collect();
		if told.is_empty() {
			Ok(())
		} else {
			Err(format!("{name}, of {count} cases:\n{}\n", told.join("\n")))
		}
	}

	/// Adds to a case what comes next in time, the next change of the beginning or an added
	/// one, in every way, and gives `each_case` every case that is complete. `placed` says how
	/// many of the beginning are there, and how many are still to be added, of which the first
	/// is the move `first`.
	fn extend(
		&self,
		case: &mut Case,
		(begun, to_add): (usize, usize),
		first: usize,
		each_case: &mut impl FnMut(&Case),
	) {
		if begun == self.beginning.len() && to_add == 0 {
			each_case(case);
			return;
		}
		if let Some(&(author, act)) = self.beginning.get(begun) {
			// The beginning's changes know each other alone.
			let known = (case.changes.iter().enumerate())
				.filter(|(_, change)| {
					self.beginning[..begun].contains(&(change.author, change.act))
				})
				.fold(0, |set: Set, (at, change)| set | (1 << at) | change.below);
			case.changes.push(Change {
				author,
				act,
				below: known,
			});
			self.extend(case, (begun + 1, to_add), first, each_case);
			case.changes.pop();
		}
		if begun == 0 || to_add == 0 {
			return;
		}
		let is_first = case.changes.len() == begun;
		let moves = if is_first {
			&self.moves[first..=first]
		} else {
			&self.moves[..]
		};
		let all = case.all();
		for below in (1..=all).step_by(2) {
			let whole = each(below).all(|at| case.changes[at].below & !below == 0);
			if !whole {
				continue;
			}
			for &(author, act) in moves {
				// What names another change names one that it builds on.
				let names = match act {
					Act::Reject(claim) | Act::Withdraw(claim, _) => {
						holds(below, claim) && matches!(case.changes[claim].act, Act::Claim(_))
					}
					_ => true,
				};
				if names {
					case.changes.push(Change { author, act, below });
					self.extend(case, (begun, to_add - 1), first, each_case);
					case.changes.pop();
				}
			}
		}
	}
}

/// A broken rule, by its number and short name, and what broke it.
type Broken = (&'static str, String);

const ROLE: &str = "3. A role comes from an admin";
const NEVER: &str = "2. What could never count changes nothing";
const ENDED: &str = "4. What was ended stays ended";
const ADMIN: &str = "5. There is always an admin";
const THEIRS: &str = "6. Viewers and AI agents keep to what is theirs";
const LISTED: &str = "7. Nobody lets themselves in";

fn check(world: &mut World, case: &Case) -> Result<(), Broken> {
	let all = case.all();
	let counting = world.decide(case, all);
	let reckoning = Reckoning::new(case, all, counting);
	if counting & 1 == 0 {
		return Err((ROLE, "the first change does not count".to_owned()));
	}
	for at in 1..case.changes.len() {
		let enders: Vec<usize> = each(counting)
			.filter(|&by| reckoning.ends(by, at))
			.collect();
		if holds(counting, at) {
			if !reckoning.has_right(at) {
				let rule = match reckoning.author(at) {
					_ if reckoning.is_agents(at) => THEIRS,
					None => LISTED,
					Some(person) if reckoning.role(person, at) == Role::Viewer => THEIRS,
					Some(_) => ROLE,
				};
				return Err((rule, format!("{at} counts of {:?}", set(counting))));
			}
			// Of changes that wait for each other, one counts, though another ends its author:
			// the one that comes first, or one without which the other would not count.
			let mut first = |by: usize| {
				reckoning.counts_first(at, by) || !holds(world.decide(case, all & !(1 << at)), by)
			};
			if let Some(by) = enders.iter().copied().find(|&by| !first(by)) {
				return Err((
					ENDED,
					format!(
						"{at} counts though {by} ended its author, of {:?}",
						set(counting)
					),
				));
			}
		} else if reckoning.has_right(at)
			&& enders.is_empty()
			&& !reckoning.would_leave_no_admin(at)
		{
			return Err((
				NEVER,
				format!("{at} does not count, for no reason, of {:?}", set(counting)),
			));
		}
	}
	if reckoning.without_admin(all) {
		return Err((ADMIN, format!("none is left by {:?}", set(counting))));
	}
	// Without those that could never count, the others are decided alike.
	let never = reckoning.idle();
	if never != 0 {
		let without = world.decide(case, all & !never);
		if without != counting & !never {
			return Err((
				NEVER,
				format!(
					"{:?} count, and without {:?}, {:?}",
					set(counting),
					set(never),
					set(without)
				),
			));
		}
	}
	// Nothing that the ones it ended wrote without its knowing sets an ending aside, unless
	// they come before its author.
	for at in 1..case.changes.len() {
		if holds(counting, at) {
			continue;
		}
		let Some((theirs, first)) = reckoning.ended_by(at) else {
			continue;
		};
		// Somebody else who may end its author may have done so without knowing of it.
		let by_another = each(counting & !theirs).any(|by| reckoning.ends(by, at));
		// Of what they wrote, it ends what they need the role for that it takes.
		let theirs = each(theirs)
			.filter(|&other| reckoning.ends(at, other))
			.fold(0, |set: Set, other| set | (1 << other));
		if theirs == 0 || first || by_another {
			continue;
		}
		let without = world.decide(case, all & !theirs);
		if holds(without, at) {
			return Err((
				ENDED,
				format!(
					"{:?} count, and without {:?}, by those whom {at} ends, {:?}",
					set(counting),
					set(theirs),
					set(without)
				),
			));
		}
	}
	Ok(())
}

/// The same for a space with a group in it.
fn check_with(world: &mut World, case: &Case, group: &Case) -> Result<(), Broken> {
	let all = case.all();
	let counting = world.decide_with((case, all), (group, group.all()));
	let given = ThroughGroup::new(case, group, counting);
	let (named, of_group) = given.of_group();
	let decided = world.decide_group(group, named);
	if decided != of_group {
		let (count, not) = (set(decided), set(of_group));
		return Err((
			ROLE,
			format!("of the group's, {count:?} count, not {not:?}"),
		));
	}
	for at in 1..case.changes.len() {
		let ended = given.ended_by(at);
		if holds(counting, at) {
			if !given.has_right(at) {
				return Err((ROLE, format!("{at} counts of {:?}", set(counting))));
			}
			if let Some(by) = ended {
				return Err((
					ENDED,
					format!(
						"{at} counts though {by} ended its author, of {:?}",
						set(counting)
					),
				));
			}
		} else if given.has_right(at) && ended.is_none() && !given.would_leave_no_admin(at) {
			return Err((
				NEVER,
				format!("{at} does not count, for no reason, of {:?}", set(counting)),
			));
		}
	}
	if given.without_admin() {
		return Err((ADMIN, format!("none is left by {:?}", set(counting))));
	}
	// What the group did and no counting change names decides nothing.
	let without = world.decide_with((case, all), (group, named));
	if without != counting {
		return Err((
			NEVER,
			format!(
				"{:?} count, and without what no counting change names of the group, {:?}",
				set(counting),
				set(without)
			),
		));
	}
	Ok(())
}

fn set(changes: Set) -> Vec<usize> {
	each(changes).collect()
}

fn by(authors: &[Key], acts: &[Act]) -> Vec<(Key, Act)> {
	(authors.iter())
		.flat_map(|&author| acts.iter().map(move |&act| (author, act)))
		.collect()
}

const SECOND: u64 = 1_000;
const DAY: u64 = 86_400_000;

/// The founder's space, with the partner in it, an admin, and the sister, a viewer.
fn shared(partner: Role, sister: Role) -> Vec<(Key, Act)> {
	vec![
		(Key::Desktop, Act::Found { members: true }),
		(Key::Desktop, Act::Invite(Key::Partners, partner)),
		(Key::Desktop, Act::Invite(Key::Sisters, sister)),
	]
}

/// The founder's personal space, with three devices.
fn personal() -> Vec<(Key, Act)> {
	vec![
		(Key::Desktop, Act::Found { members: false }),
		(Key::Desktop, Act::List(Key::Laptop, Person::Founder)),
		(Key::Laptop, Act::List(Key::Partners, Person::Founder)),
	]
}

/// Who gives which role to whom: three people, of whom two are admins and one a viewer.
fn roles() -> Cases {
	let mut acts = Vec::new();
	for person in world::PEOPLE {
		for role in [Role::None, Role::Viewer, Role::Editor, Role::Admin] {
			acts.push(Act::Give(person, role));
		}
	}
	Cases {
		step: SECOND,
		beginning: shared(Role::Admin, Role::Viewer),
		moves: by(&[Key::Desktop, Key::Partners, Key::Sisters], &acts),
		group: None,
	}
}

/// Three admins who remove each other, or themselves.
fn three_admins() -> Cases {
	Cases {
		step: SECOND,
		beginning: shared(Role::Admin, Role::Admin),
		moves: by(
			&[Key::Desktop, Key::Partners, Key::Sisters],
			&world::PEOPLE.map(|person| Act::Give(person, Role::None)),
		),
		group: None,
	}
}

/// Two admins who remove each other, and a word for the later one that could never count: by a
/// device of the founder's, which does not know that it is listed.
fn admins_in_turn() -> Cases {
	Cases {
		step: SECOND,
		beginning: vec![
			(Key::Desktop, Act::Found { members: true }),
			(Key::Desktop, Act::List(Key::Laptop, Person::Founder)),
			(Key::Desktop, Act::Invite(Key::Partners, Role::Admin)),
			(Key::Desktop, Act::Invite(Key::Sisters, Role::Admin)),
		],
		moves: vec![
			(Key::Laptop, Act::Give(Person::Sister, Role::Admin)),
			(Key::Partners, Act::Give(Person::Sister, Role::None)),
			(Key::Sisters, Act::Give(Person::Partner, Role::None)),
		],
		group: None,
	}
}

/// An admin who is removed, and who gives the one who removes them their role once more, lowers
/// their own and makes another admin: also in a change that they keep back.
fn kept_back() -> Cases {
	let mut moves = by(
		&[Key::Partners],
		&[
			Act::Give(Person::Founder, Role::Admin),
			Act::Give(Person::Partner, Role::Viewer),
			Act::Give(Person::Partner, Role::None),
			Act::Give(Person::Sister, Role::Admin),
		],
	);
	moves.push((Key::Desktop, Act::Give(Person::Partner, Role::None)));
	Cases {
		step: SECOND,
		beginning: shared(Role::Admin, Role::Viewer),
		moves,
		group: None,
	}
}

/// The same by a device that another of its member's revokes: it lists that one once more, and
/// revokes itself.
fn kept_back_by_a_device() -> Cases {
	let mut beginning = shared(Role::Admin, Role::Viewer);
	beginning.push((Key::Partners, Act::List(Key::PartnersNew, Person::Partner)));
	let mut moves = by(
		&[Key::PartnersNew],
		&[
			Act::List(Key::Partners, Person::Partner),
			Act::Give(Person::Partner, Role::Admin),
			Act::Revoke(Key::PartnersNew),
			Act::Give(Person::Sister, Role::Admin),
		],
	);
	moves.push((Key::Partners, Act::Revoke(Key::PartnersNew)));
	Cases {
		step: SECOND,
		beginning,
		moves,
		group: None,
	}
}

/// The same by two admins together: one gives the role once more, and the other, who is
/// removed, removes that one.
fn kept_back_by_two() -> Cases {
	Cases {
		step: SECOND,
		beginning: shared(Role::Admin, Role::Admin),
		moves: vec![
			(Key::Desktop, Act::Give(Person::Partner, Role::None)),
			(Key::Partners, Act::Give(Person::Partner, Role::Admin)),
			(Key::Partners, Act::Give(Person::Sister, Role::None)),
			(Key::Sisters, Act::Give(Person::Founder, Role::Admin)),
		],
		group: None,
	}
}

/// Devices that list and revoke each other in a space with members, for themselves and for
/// others, and people who are removed and invited.
fn devices() -> Cases {
	let mut moves = by(
		&[Key::Desktop, Key::Partners, Key::PartnersNew, Key::Sisters],
		&[
			Act::List(Key::PartnersNew, Person::Partner),
			Act::Revoke(Key::Partners),
			Act::Revoke(Key::PartnersNew),
			Act::Give(Person::Founder, Role::None),
			Act::Give(Person::Partner, Role::None),
			Act::Pass,
		],
	);
	// A stranger's key, which signs a listing of its own for whoever it likes.
	moves.extend(by(
		&[Key::Partners, Key::Sisters, Key::SistersNew],
		&[
			Act::List(Key::SistersNew, Person::Founder),
			Act::List(Key::SistersNew, Person::Sister),
			Act::Invite(Key::SistersNew, Role::Admin),
			Act::ListAsNew(Key::SistersNew, Person::Founder),
			Act::ListAsNew(Key::SistersNew, Person::Sister),
		],
	));
	moves.extend(by(
		&[Key::SistersNew],
		&[Act::Give(Person::Founder, Role::None), Act::Pass],
	));
	Cases {
		step: SECOND,
		beginning: shared(Role::Admin, Role::Viewer),
		moves,
		group: None,
	}
}

/// Devices of one person that list and revoke each other in their personal space.
fn personal_devices() -> Cases {
	let all = [
		Key::Desktop,
		Key::Laptop,
		Key::Partners,
		Key::PartnersNew,
		Key::Agent,
	];
	let mut acts: Vec<Act> = all.iter().map(|&key| Act::Revoke(key)).collect();
	acts.push(Act::List(Key::PartnersNew, Person::Founder));
	acts.push(Act::List(Key::Agent, Person::Founder));
	Cases {
		step: SECOND,
		beginning: personal(),
		moves: by(&all, &acts),
		group: None,
	}
}

/// Recovery codes, in a space with members or a personal one: named, revoked and used, by
/// the member whose they are and by others.
fn codes(members: bool) -> Cases {
	let (mut beginning, whose, others) = if members {
		(
			shared(Role::Admin, Role::Viewer),
			Person::Partner,
			Person::Sister,
		)
	} else {
		(personal(), Person::Founder, Person::Founder)
	};
	beginning.push((Key::Partners, Act::NameCode(whose)));
	let mut moves = by(
		&[Key::Desktop, Key::Partners, Key::Sisters],
		&[
			Act::NameCode(whose),
			Act::RevokeCode(whose),
			Act::Revoke(Key::Partners),
		],
	);
	moves.extend(by(
		&[Key::PartnersNew],
		&[
			Act::ListByCode(whose),
			Act::ListByCode(others),
			Act::Revoke(Key::Partners),
			Act::RevokeCode(whose),
			Act::NameCode(whose),
			Act::List(Key::SistersNew, whose),
		],
	));
	moves.extend(by(&[Key::Partners], &[Act::List(Key::PartnersNew, whose)]));
	moves.extend(by(&[Key::Partners], &[Act::Revoke(Key::PartnersNew)]));
	if members {
		moves.extend(by(
			&[Key::Desktop, Key::PartnersNew],
			&[
				Act::Give(Person::Founder, Role::None),
				Act::Give(Person::Partner, Role::None),
			],
		));
	}
	moves.sort_unstable();
	moves.dedup();
	Cases {
		step: SECOND,
		beginning,
		moves,
		group: None,
	}
}

/// A recovery code of an admin's that lists nobody any more, and a viewer's second key that
/// uses it: the code was revoked, or named by a device that was revoked before.
fn dead_codes(revoked: bool) -> Cases {
	let whose = Person::Partner;
	let mut beginning = shared(Role::Admin, Role::Viewer);
	let mut moves = by(
		&[Key::SistersNew],
		&[
			Act::ListByCode(whose),
			Act::Give(Person::Sister, Role::Admin),
			Act::Give(Person::Founder, Role::None),
			Act::Revoke(Key::Partners),
			Act::Pass,
		],
	);
	if revoked {
		beginning.push((Key::Partners, Act::NameCode(whose)));
		beginning.push((Key::Partners, Act::RevokeCode(whose)));
	} else {
		beginning.push((Key::Partners, Act::List(Key::PartnersNew, whose)));
		beginning.push((Key::PartnersNew, Act::Revoke(Key::Partners)));
		moves.push((Key::Partners, Act::NameCode(whose)));
	}
	beginning.push((Key::Sisters, Act::List(Key::SistersNew, Person::Sister)));
	Cases {
		step: SECOND,
		beginning,
		moves,
		group: None,
	}
}

/// A space with a group in it, whose founder named a recovery code, and revoked it too if
/// `revoked` says so; one of the group's members, whose key the group alone lists, uses it.
fn codes_with_a_group(revoked: bool) -> Cases {
	let whose = Person::Founder;
	let mut beginning = groups::beginning();
	beginning.push((Key::Desktop, Act::NameCode(whose)));
	if revoked {
		beginning.push((Key::Desktop, Act::RevokeCode(whose)));
	}
	let mut moves = by(
		&[Key::Desktop, Key::Sisters],
		&[
			Act::NameCode(whose),
			Act::RevokeCode(whose),
			Act::Give(whose, Role::None),
			Act::Group(GroupAct::Give(Role::None)),
			Act::Group(GroupAct::Give(Role::Viewer)),
			Act::Group(GroupAct::KeepOut(Key::Sisters, true)),
			Act::Group(GroupAct::Anchor(3)),
			Act::Group(GroupAct::Anchor(6)),
			Act::Pass,
		],
	);
	moves.push((Key::Sisters, Act::ListByCode(whose)));
	Cases {
		step: SECOND,
		beginning,
		moves,
		group: Some(groups::history()),
	}
}

/// Claims to the admin role: made, seen, rejected and withdrawn, with `days` days from each
/// change to the next, of which `made` claims are there to begin with. `seen` says whether an
/// admin saw them then, so that where two steps take 30 days, one added change comes before the
/// claim gives anything, and the next after.
fn claims(days: u64, (made, seen): (usize, bool), added: usize) -> Cases {
	let mut moves = by(
		&[Key::Desktop, Key::Partners, Key::Sisters],
		&[
			Act::Claim(Person::Partner),
			Act::Pass,
			// A new admin by a claim may do the first at once, and the second only later.
			Act::Give(Person::Sister, Role::None),
			Act::Give(Person::Sister, Role::Admin),
			Act::Give(Person::Partner, Role::Viewer),
			Act::Give(Person::Founder, Role::None),
		],
	);
	moves.push((Key::Sisters, Act::Claim(Person::Sister)));
	let mut beginning = shared(Role::Editor, Role::Viewer);
	beginning.extend(vec![(Key::Partners, Act::Claim(Person::Partner)); made]);
	if seen {
		beginning.push((Key::Desktop, Act::Pass));
	}
	for claim in 3..(beginning.len() + added) {
		moves.push((Key::Desktop, Act::Reject(claim)));
		moves.push((Key::Sisters, Act::Reject(claim)));
		moves.push((Key::Desktop, Act::Withdraw(claim, Person::Partner)));
		moves.push((Key::Partners, Act::Withdraw(claim, Person::Partner)));
		moves.push((Key::Sisters, Act::Withdraw(claim, Person::Sister)));
		moves.push((Key::Sisters, Act::Withdraw(claim, Person::Partner)));
	}
	Cases {
		step: days * DAY,
		beginning,
		moves,
		group: None,
	}
}

/// AI agents in a space with members: allowed, stopped and listed, and what their keys write.
/// `listed` says whether the founder allowed them and listed one to begin with.
fn agents(listed: bool) -> Cases {
	let mut moves = by(
		&[Key::Desktop, Key::Partners, Key::Sisters],
		&[Act::AllowAgents(true), Act::AllowAgents(false)],
	);
	moves.extend(by(
		&[Key::Desktop, Key::Partners, Key::Agent],
		&[
			Act::List(Key::Agent, Person::Founder),
			Act::List(Key::Agent, Person::Partner),
			Act::Revoke(Key::Agent),
			Act::Give(Person::Partner, Role::None),
		],
	));
	moves.extend(by(
		&[Key::Agent],
		&[
			Act::Pass,
			Act::List(Key::Laptop, Person::Founder),
			Act::Give(Person::Sister, Role::Admin),
			Act::Give(Person::Founder, Role::None),
		],
	));
	let mut beginning = shared(Role::Admin, Role::Viewer);
	if listed {
		beginning.push((Key::Desktop, Act::AllowAgents(true)));
		beginning.push((Key::Desktop, Act::List(Key::Agent, Person::Founder)));
	}
	Cases {
		step: SECOND,
		beginning,
		moves,
		group: None,
	}
}

/// Devices that choose whether to hold a space.
fn choices() -> Cases {
	let mut acts = Vec::new();
	for key in [Key::Desktop, Key::Laptop, Key::Partners] {
		for (number, chosen) in [(1, false), (1, true), (2, true)] {
			acts.push(Act::Choose(key, number, chosen));
		}
	}
	acts.push(Act::Pass);
	acts.push(Act::Give(Person::Partner, Role::None));
	acts.push(Act::Revoke(Key::Laptop));
	let mut beginning = shared(Role::Admin, Role::Viewer);
	beginning[2] = (Key::Desktop, Act::List(Key::Laptop, Person::Founder));
	Cases {
		step: SECOND,
		beginning,
		moves: by(&[Key::Desktop, Key::Laptop, Key::Partners], &acts),
		group: None,
	}
}

/// A space with a group in it, whose changes name what the group did, and whose admin lowers
/// the group and keeps its members out.
fn with_a_group() -> Cases {
	let group = groups::history();
	let anchors: Vec<Act> = (1..group.changes.len())
		.map(|last| Act::Group(GroupAct::Anchor(last)))
		.collect();
	let mut moves = by(&[Key::Desktop], &anchors);
	// The group's members name what they did or know of it, also what ends themselves there.
	let named = |changes: &[usize]| -> Vec<Act> {
		(changes.iter())
			.map(|&last| Act::Group(GroupAct::Anchor(last)))
			.collect()
	};
	moves.extend(by(&[Key::Partners], &named(&[1, 2, 3, 4, 6, 7])));
	moves.extend(by(&[Key::Sisters], &named(&[1, 2, 3, 4, 6, 7])));
	moves.extend(by(
		&[Key::Desktop, Key::Partners, Key::Sisters],
		&[
			Act::Pass,
			Act::Group(GroupAct::KeepOut(Key::Sisters, true)),
			Act::Group(GroupAct::KeepOut(Key::Sisters, false)),
			Act::Group(GroupAct::Give(Role::Viewer)),
			Act::Group(GroupAct::Give(Role::None)),
		],
	));
	moves.extend(by(
		&[Key::Desktop, Key::Partners],
		&[
			Act::Give(Person::Founder, Role::None),
			Act::Group(GroupAct::Give(Role::Admin)),
			Act::Group(GroupAct::Give(Role::Editor)),
			Act::Group(GroupAct::Add(Role::Admin)),
		],
	));
	Cases {
		step: SECOND,
		beginning: groups::beginning(),
		moves,
		group: Some(group),
	}
}

fn every_kind(added: usize, one_in: u64) {
	let kinds = [
		("roles", roles()),
		("devices", devices()),
		("personal devices", personal_devices()),
		("codes with members", codes(true)),
		("codes of a personal space", codes(false)),
		("a code that was revoked", dead_codes(true)),
		("a code that a revoked device names", dead_codes(false)),
		("codes with a group", codes_with_a_group(false)),
		("a revoked code with a group", codes_with_a_group(true)),
		("claims at 16 days", claims(16, (1, false), added)),
		("a claim seen at 16 days", claims(16, (1, true), added)),
		("claims at 31 days", claims(31, (1, false), added)),
		("claims at 61 days", claims(61, (1, false), added)),
		("two claims at 31 days", claims(31, (2, true), added)),
		("agents", agents(false)),
		("an agent that is listed", agents(true)),
		("choices", choices()),
		("a space with a group", with_a_group()),
	];
	let mut told = String::new();
	for (name, cases) in kinds {
		if let Err(faults) = cases.check(name, added, one_in) {
			told += &faults;
		}
	}
	assert!(told.is_empty(), "{told}");
}

/// Those of whom somebody is ended who keeps a change back, one in `one_in` of them.
fn every_change_kept_back(one_in: u64) {
	let kinds = [
		("kept back", kept_back(), 3, 1),
		("kept back by a device", kept_back_by_a_device(), 3, 1),
		("kept back by two", kept_back_by_two(), 4, 5),
	];
	let told: String = (kinds.iter())
		.filter_map(|(name, cases, added, times)| cases.check(name, *added, one_in * times).err())
		.collect();
	assert!(told.is_empty(), "{told}");
}

#[test]
fn one_added() {
	every_kind(1, 1);
}

/// One in 31 of the cases of [`every_two_added`], as many as a debug build checks in seconds.
#[test]
fn some_with_two_added() {
	every_kind(2, 31);
}

/// One in 31 of the cases of [`every_ring_of_three_admins`].
#[test]
fn some_rings_of_three_admins() {
	let checked = three_admins().check("three admins", 3, 31);
	assert!(checked.is_ok(), "{checked:?}");
}

/// One in seven of the cases of [`every_two_admins_in_turn`].
#[test]
fn some_of_two_admins_in_turn() {
	let checked = admins_in_turn().check("admins in turn", 3, 7);
	assert!(checked.is_ok(), "{checked:?}");
}

/// One in seven of the cases of [`every_change_is_kept_back`], and fewer of the longest.
#[test]
fn some_changes_are_kept_back() {
	every_change_kept_back(7);
}

/// Every case with two changes added, half a million of them. By hand:
/// `cargo test --profile checked -p nibkeep-governance -- small_cases::every --include-ignored`.
#[test]
#[ignore = "half a million cases, for a release build"]
fn every_two_added() {
	every_kind(2, 1);
}

#[test]
#[ignore = "a third of a million cases, for a release build"]
fn every_ring_of_three_admins() {
	let checked = three_admins().check("three admins", 3, 1);
	assert!(checked.is_ok(), "{checked:?}");
}

#[test]
#[ignore = "fifty thousand cases, for a release build"]
fn every_two_admins_in_turn() {
	let checked = admins_in_turn().check("admins in turn", 3, 1);
	assert!(checked.is_ok(), "{checked:?}");
}

#[test]
#[ignore = "half a million cases, for a release build"]
fn every_change_is_kept_back() {
	every_change_kept_back(1);
}
