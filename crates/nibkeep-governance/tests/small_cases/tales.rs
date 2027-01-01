//! Cases of more changes than [`super::Cases`] goes through, each a few that somebody chose to
//! write together: in every order in time, and with any of them missing.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use nibkeep_governance::Role;

use super::groups::{self, GroupAct};
use super::world::{Act, Case, Change, Key, Person, Set, World, holds};
use super::{DAY, SECOND, check, set, shared};

/// What is added to a beginning whose changes each know those before: by whom, and which of
/// what is added it builds on, by their places here, with all of the beginning.
struct Tale {
	beginning: Vec<(Key, Act)>,
	added: Vec<(Key, Act, &'static [usize])>,
}

impl Tale {
	/// Gives `each_case` every case of it, with where each of what is added is there.
	fn each(&self, each_case: &mut impl FnMut(&Case, &[Option<usize>])) {
		for there in 0..1 << self.added.len() {
			let mut case = Case {
				step: SECOND,
				changes: Vec::new(),
			};
			for &(author, act) in &self.beginning {
				let below = case.all();
				case.changes.push(Change { author, act, below });
			}
			self.extend(
				&mut case,
				&mut vec![None; self.added.len()],
				there,
				each_case,
			);
		}
	}

	/// Adds one of those of `there` that are not placed yet and whose parents are.
	fn extend(
		&self,
		case: &mut Case,
		places: &mut Vec<Option<usize>>,
		there: Set,
		each_case: &mut impl FnMut(&Case, &[Option<usize>]),
	) {
		let mut is_whole = true;
		for (at, &(author, act, parents)) in self.added.iter().enumerate() {
			if !holds(there, at) || places[at].is_some() {
				continue;
			}
			is_whole = false;
			if (parents.iter()).any(|&parent| holds(there, parent) && places[parent].is_none()) {
				continue;
			}
			let below = (parents.iter())
				.filter_map(|&parent| places[parent])
				.fold((1 << self.beginning.len()) - 1, |set: Set, parent| {
					set | (1 << parent) | case.changes[parent].below
				});
			places[at] = Some(case.changes.len());
			case.changes.push(Change { author, act, below });
			self.extend(case, places, there, each_case);
			case.changes.pop();
			places[at] = None;
		}
		if is_whole {
			each_case(case, places);
		}
	}

	/// Checks every case of it against the rules.
	fn check(&self) {
		let mut world = World::new();
		let mut count = 0;
		self.each(&mut |case, _| {
			count += 1;
			if let Err((rule, why)) = check(&mut world, case) {
				panic!("{rule}: {why}\n{case:?}");
			}
		});
		println!("{count} cases");
	}

	/// In a space with a group in it that did what `group` says: that of two of what is added,
	/// where both are there, the first counts and the second does not, wherever everything of
	/// `with` is there.
	fn first_ends_second(&self, group: &Case, (first, second): (usize, usize), with: &[usize]) {
		let with = [&[first, second], with].concat();
		self.each_with(group, &with, |counting, at| {
			holds(counting, at[first]) && !holds(counting, at[second])
		});
	}

	/// The same: that one of what is added counts, wherever everything of `with` is there.
	fn it_counts(&self, group: &Case, it: usize, with: &[usize]) {
		self.each_with(group, &[&[it], with].concat(), |counting, at| {
			holds(counting, at[it])
		});
	}

	/// Checks which count in every case where everything of `with` is there, by where each of
	/// what is added is.
	fn each_with(&self, group: &Case, with: &[usize], is_right: impl Fn(Set, &[usize]) -> bool) {
		let mut world = World::new();
		let mut count = 0;
		self.each(&mut |case, places| {
			if with.iter().any(|&added| places[added].is_none()) {
				return;
			}
			count += 1;
			let at: Vec<usize> = places.iter().map(|at| at.unwrap_or(usize::MAX)).collect();
			let counting = world.decide_with((case, case.all()), (group, group.all()));
			assert!(
				is_right(counting, &at),
				"of what is added, at {places:?}, {:?} count:\n{case:?}",
				set(counting)
			);
		});
		assert_ne!(count, 0, "no case has all");
	}
}

/// Only an invitation makes a member of a record, and none that builds on a change which names
/// it: a key listed so on the record of somebody who is a member writes nothing in their
/// name, and a removal stands whatever such a key says.
#[test]
fn nobody_ends_in_the_name_of_another_member() {
	let (founder, partner) = (Person::Founder, Person::Partner);
	Tale {
		beginning: vec![
			(Key::Desktop, Act::Found { members: true }),
			(Key::Desktop, Act::Invite(Key::Sisters, Role::Admin)),
			(Key::Desktop, Act::Invite(Key::Partners, Role::Admin)),
		],
		added: vec![
			(Key::Partners, Act::Give(Person::Sister, Role::Admin), &[]),
			(Key::Sisters, Act::Give(partner, Role::None), &[0]),
			(Key::Partners, Act::Give(partner, Role::Admin), &[]),
			(Key::Partners, Act::List(Key::Partners, partner), &[]),
			(
				Key::Partners,
				Act::ListAsNew(Key::PartnersNew, founder),
				&[3],
			),
			(Key::PartnersNew, Act::Give(partner, Role::None), &[2, 4]),
		],
	}
	.check();
}

/// A record that an admin made for a member of a group takes the devices of that member alone:
/// what a key that another member lists on it writes could never count, and makes nobody an
/// admin earlier.
#[test]
fn a_record_made_for_a_member_of_a_group_is_for_their_keys_alone() {
	let (founder, partner) = (Person::Founder, Person::Partner);
	let mut beginning = groups::beginning();
	let made = Act::Group(GroupAct::MakeFor(Key::Sisters, founder));
	beginning.push((Key::Desktop, made));
	beginning.push((Key::Desktop, Act::Invite(Key::Partners, Role::Viewer)));
	Tale {
		beginning,
		added: vec![
			(Key::Partners, Act::List(Key::PartnersNew, founder), &[]),
			(Key::PartnersNew, Act::Give(partner, Role::Admin), &[0]),
			(Key::Desktop, Act::Invite(Key::SistersNew, Role::Admin), &[]),
			(Key::Desktop, Act::Give(partner, Role::Admin), &[2]),
			(Key::SistersNew, Act::Give(partner, Role::None), &[3]),
			(Key::Partners, Act::Give(Person::Sister, Role::None), &[3]),
		],
	}
	.first_ends_second(&groups::history(), (4, 5), &[2, 3]);
}

/// A key that lists itself by a recovery code, and that another change lists too, which it
/// does not know: what revokes the code ends it, though that waits for others.
#[test]
fn what_revokes_a_code_ends_what_hangs_on_it_alone() {
	let partner = Person::Partner;
	let mut beginning = shared(Role::Admin, Role::Admin);
	beginning.push((Key::Sisters, Act::List(Key::SistersNew, Person::Sister)));
	beginning.push((Key::Partners, Act::NameCode(partner)));
	Tale {
		beginning,
		added: vec![
			(Key::SistersNew, Act::Give(partner, Role::Admin), &[]),
			(Key::SistersNew, Act::Revoke(Key::SistersNew), &[]),
			(Key::Partners, Act::Give(Person::Sister, Role::None), &[0]),
			(Key::Partners, Act::RevokeCode(partner), &[0]),
			(Key::PartnersNew, Act::ListByCode(partner), &[]),
			(Key::Partners, Act::List(Key::PartnersNew, partner), &[]),
		],
	}
	.check();
}

/// An admin's device that keeps a member of a group out, by what waits for others: twice
/// another device of theirs lists that one again, and each time it revokes the other, not
/// knowing of the other time.
#[test]
fn who_is_kept_out_does_not_come_before_what_keeps_them_out() {
	let founder = Person::Founder;
	let mut beginning = groups::beginning();
	beginning.push((Key::Desktop, Act::List(Key::Laptop, founder)));
	let keeps_out = Act::Group(GroupAct::KeepOut(Key::Sisters, true));
	Tale {
		beginning,
		added: vec![
			(Key::Laptop, Act::List(Key::Desktop, founder), &[]),
			(Key::Laptop, Act::List(Key::Desktop, founder), &[]),
			(Key::Desktop, Act::Revoke(Key::Laptop), &[0]),
			(Key::Desktop, Act::Revoke(Key::Laptop), &[1]),
			(Key::Desktop, keeps_out, &[0]),
			(Key::Sisters, Act::Pass, &[]),
		],
	}
	.first_ends_second(&groups::history(), (4, 5), &[]);
}

/// A group whose first admin comes before the second, and removes them with a second device,
/// while the second removes the first. An anchor by a revoked device names what revokes that
/// second device in the group: it counts for nothing, so the first admin's removal stands.
#[test]
fn an_anchor_that_does_not_count_decides_nothing_in_the_group() {
	let known = 0b1111;
	let changes = [
		(Key::Partners, Act::Found { members: true }, 0),
		(Key::Partners, Act::Invite(Key::Sisters, Role::Admin), 0b1),
		(
			Key::Partners,
			Act::List(Key::PartnersNew, Person::Partner),
			0b11,
		),
		(Key::Partners, Act::Group(GroupAct::Agree), 0b111),
		(Key::Partners, Act::Revoke(Key::PartnersNew), known),
		(
			Key::PartnersNew,
			Act::Give(Person::Sister, Role::None),
			known,
		),
		(Key::Sisters, Act::Give(Person::Partner, Role::None), known),
	];
	let group = Case {
		step: SECOND,
		changes: (changes.into_iter())
			.map(|(author, act, below)| Change { author, act, below })
			.collect(),
	};
	let anchor = |last: usize| Act::Group(GroupAct::Anchor(last));
	Tale {
		beginning: vec![
			(Key::Desktop, Act::Found { members: true }),
			(Key::Desktop, Act::Group(GroupAct::Add(Role::Editor))),
			(Key::Desktop, anchor(3)),
			(Key::Desktop, Act::List(Key::Laptop, Person::Founder)),
		],
		added: vec![
			(Key::Laptop, anchor(4), &[]),
			(Key::Desktop, Act::Revoke(Key::Laptop), &[]),
			(Key::Partners, anchor(5), &[]),
			(Key::Sisters, anchor(6), &[]),
		],
	}
	.first_ends_second(&group, (2, 3), &[1]);
}

/// A member of a group who leaves it, and goes on anchoring the group's changes in the space on
/// a branch of their own, each with one more: none of those counts, as each names what ended
/// its author, and however many there are, what the member anchored before stays.
#[test]
fn however_many_anchors_do_not_count_an_earlier_one_stays() {
	let three = 0b111;
	let mut changes = vec![
		(Key::Partners, Act::Found { members: true }, 0),
		(Key::Partners, Act::Invite(Key::Sisters, Role::Editor), 0b1),
		(Key::Partners, Act::Group(GroupAct::Agree), 0b11),
		(Key::Partners, Act::Pass, three),
		(Key::Sisters, Act::Give(Person::Sister, Role::None), three),
	];
	changes.extend((0..9).map(|at| {
		(
			Key::Sisters,
			Act::Pass,
			three | (((1 << at) - 1) << 5) | 0b1_0000,
		)
	}));
	let group = Case {
		step: SECOND,
		changes: (changes.into_iter())
			.map(|(author, act, below)| Change { author, act, below })
			.collect(),
	};
	let anchor = |last: usize| (Key::Sisters, Act::Group(GroupAct::Anchor(last)));
	let on_each_other: [&[usize]; 10] = [&[], &[1], &[2], &[3], &[4], &[5], &[6], &[7], &[8], &[9]];
	let mut added = vec![(anchor(3).0, anchor(3).1, on_each_other[0])];
	added.extend((0..10).map(|at| (anchor(4 + at).0, anchor(4 + at).1, on_each_other[at])));
	Tale {
		beginning: groups::beginning(),
		added,
	}
	.first_ends_second(&group, (0, 1), &[2, 3, 4, 5, 6, 7, 8, 9, 10]);
}

/// An admin who is in the space also through a group: what lowers the group there touches
/// nothing that only an admin may do, so it does not come before what they do as one, though
/// the founder writes it and it waits for others.
#[test]
fn what_lowers_a_group_does_not_come_before_what_its_member_does_as_an_admin() {
	let (founder, partner, sister) = (Person::Founder, Person::Partner, Person::Sister);
	let keeps_out = Act::Group(GroupAct::KeepOut(Key::Partners, true));
	let mut beginning = groups::beginning();
	beginning.push((Key::Desktop, Act::Invite(Key::Partners, Role::Admin)));
	beginning.push((Key::Desktop, Act::Invite(Key::Sisters, Role::Admin)));
	beginning.push((Key::Partners, Act::List(Key::PartnersNew, partner)));
	Tale {
		beginning,
		added: vec![
			(Key::Sisters, Act::Give(founder, Role::Viewer), &[]),
			(Key::Desktop, Act::Group(GroupAct::Give(Role::Viewer)), &[0]),
			(Key::Partners, Act::Give(sister, Role::None), &[]),
			(Key::PartnersNew, Act::Revoke(Key::Partners), &[]),
			(Key::Sisters, Act::Give(partner, Role::None), &[]),
			(Key::Sisters, keeps_out, &[]),
		],
	}
	.first_ends_second(&groups::history(), (2, 0), &[3, 4, 5]);
}

/// An admin who was removed, and what they did without knowing it: a change that says to keep
/// them out through groups, and that waits for others, keeps nothing of theirs, as it ends
/// only paths through a group, and theirs is their own record.
#[test]
fn what_keeps_somebody_out_through_groups_keeps_nothing_that_a_removal_ends() {
	let (partner, sister) = (Person::Partner, Person::Sister);
	let keeps_out = Act::Group(GroupAct::KeepOut(Key::Partners, true));
	let added: Vec<(Key, Act, &'static [usize])> = vec![
		(Key::SistersNew, Act::List(Key::Sisters, sister), &[]),
		(Key::SistersNew, Act::List(Key::Sisters, sister), &[]),
		(Key::Sisters, Act::Revoke(Key::SistersNew), &[0]),
		(Key::Sisters, Act::Revoke(Key::SistersNew), &[1]),
		(Key::Sisters, keeps_out, &[0]),
		(Key::Desktop, Act::Give(partner, Role::None), &[4]),
		(Key::Partners, Act::Give(sister, Role::Admin), &[4]),
	];
	let listed = (Key::Sisters, Act::List(Key::SistersNew, sister));
	let mut alone = shared(Role::Admin, Role::Admin);
	alone.push(listed);
	let mut in_a_group = groups::beginning();
	in_a_group.push((Key::Desktop, Act::Invite(Key::Partners, Role::Admin)));
	in_a_group.push((Key::Desktop, Act::Invite(Key::Sisters, Role::Admin)));
	in_a_group.push(listed);
	for (name, beginning) in [("in a group", in_a_group), ("alone", alone)] {
		println!("{name}");
		let added = added.clone();
		Tale { beginning, added }.first_ends_second(&groups::history(), (5, 6), &[0, 1, 2, 3, 4]);
	}
}

/// A member of a space and of a group in it, whose lost device revokes the one that they have
/// in hand, while the founder keeps them out of the space through groups: their own record
/// still lets them revoke the lost device, whatever that says of the record.
#[test]
fn who_is_kept_out_through_groups_revokes_a_device_as_the_member_they_are() {
	let partner = Person::Partner;
	let keeps_out = Act::Group(GroupAct::KeepOut(Key::Partners, true));
	let in_hand = (Key::Partners, Act::Revoke(Key::PartnersNew));
	let lost = (Key::PartnersNew, Act::Revoke(Key::Partners));
	let leaves = (Key::PartnersNew, Act::Give(partner, Role::None));
	let relists = (Key::Partners, Act::List(Key::PartnersNew, partner));
	let with = |(author, act): (Key, Act), knows: &'static [usize]| (author, act, knows);
	let founder = |knows: &'static [usize]| (Key::Desktop, keeps_out, knows);
	for (name, added) in [
		(
			"nothing lowers their record",
			vec![
				with(relists, &[]),
				with(in_hand, &[0]),
				with(lost, &[]),
				founder(&[2]),
			],
		),
		(
			"only the lost device lowers their record",
			vec![
				with(leaves, &[2, 3]),
				with(in_hand, &[]),
				with(lost, &[]),
				founder(&[2]),
			],
		),
	] {
		println!("{name}");
		let mut beginning = groups::beginning();
		beginning.push((Key::Desktop, Act::Invite(Key::Partners, Role::Editor)));
		beginning.push((Key::Partners, Act::List(Key::PartnersNew, partner)));
		Tale { beginning, added }.first_ends_second(&groups::history(), (1, 2), &[0, 3]);
	}
}

/// Listing a key once more for its member says nothing new, so nothing waits for it: a
/// revocation by their other device, which has seen it, counts whatever else is undecided.
#[test]
fn a_key_listed_again_for_its_member_keeps_nothing_waiting() {
	let sister = Person::Sister;
	let mut beginning = shared(Role::Viewer, Role::Admin);
	beginning.push((Key::Sisters, Act::List(Key::SistersNew, sister)));
	Tale {
		beginning,
		added: vec![
			(Key::Sisters, Act::Give(Person::Partner, Role::Admin), &[]),
			(Key::Sisters, Act::Revoke(Key::Sisters), &[]),
			(Key::Sisters, Act::List(Key::Sisters, sister), &[]),
			(Key::SistersNew, Act::Revoke(Key::Sisters), &[2]),
		],
	}
	.first_ends_second(&groups::history(), (3, 0), &[1, 2]);
}

/// A person in the space by two records, one of them an admin's that was made for them, who
/// lists a device from the one on the other: who comes first among the admins is told by the
/// record that the device is on, and while that is undecided, by the listing that counts. So a
/// removal stands, whenever what the device writes was made.
#[test]
fn a_device_between_two_records_of_a_person_undoes_no_removal() {
	let (founder, partner, sister) = (Person::Founder, Person::Partner, Person::Sister);
	let mut group = groups::history();
	group.changes.truncate(2);
	for (author, act) in [
		(Key::Sisters, Act::List(Key::SistersNew, sister)),
		(Key::Sisters, Act::List(Key::Laptop, sister)),
		(Key::Partners, Act::Group(GroupAct::Agree)),
	] {
		let below = group.all();
		group.changes.push(Change { author, act, below });
	}
	Tale {
		beginning: vec![
			(Key::Desktop, Act::Found { members: true }),
			(Key::Desktop, Act::Group(GroupAct::Add(Role::Editor))),
			(Key::Desktop, Act::Group(GroupAct::Anchor(4))),
			(Key::Desktop, Act::Invite(Key::Partners, Role::Admin)),
			(Key::Desktop, Act::Invite(Key::Sisters, Role::Viewer)),
			(
				Key::Desktop,
				Act::Group(GroupAct::MakeFor(Key::Sisters, founder)),
			),
			(Key::Sisters, Act::List(Key::SistersNew, founder)),
			(Key::Sisters, Act::List(Key::Laptop, founder)),
		],
		added: vec![
			(Key::Partners, Act::Give(sister, Role::None), &[]),
			(Key::Laptop, Act::List(Key::Laptop, sister), &[]),
			(Key::Laptop, Act::Give(partner, Role::None), &[1]),
		],
	}
	.it_counts(&group, 0, &[1, 2]);
}

/// Such a person's lost device, which lists itself on the senior record, and writes what has
/// its own revocation wait for it: it comes before nobody by that listing, as the listing ends
/// with it. So the revocation stands, and nothing that the device wrote counts beside it.
#[test]
fn a_lost_device_comes_before_nobody_by_listing_itself_again() {
	let (founder, partner, sister) = (Person::Founder, Person::Partner, Person::Sister);
	let mut group = groups::history();
	group.changes.truncate(2);
	for (author, act) in [
		(Key::Sisters, Act::List(Key::SistersNew, sister)),
		(Key::Partners, Act::Group(GroupAct::Agree)),
	] {
		let below = group.all();
		group.changes.push(Change { author, act, below });
	}
	let (lost, own) = (Key::SistersNew, Key::Sisters);
	let revokes = (own, Act::Revoke(lost), [].as_slice());
	let lists = (lost, Act::List(lost, founder), [].as_slice());
	let (lowers_own, lowers_senior) = (
		Act::Give(sister, Role::None),
		Act::Give(founder, Role::None),
	);
	let keeps_out = Act::Group(GroupAct::KeepOut(own, true));
	for (name, added) in [
		(
			"another admin's removal, beside what the revocation waits for",
			vec![
				revokes,
				lists,
				(lost, Act::Give(partner, Role::None), &[1]),
				(lost, lowers_own, &[]),
				(lost, lowers_senior, &[3]),
				(lost, keeps_out, &[4]),
			],
		),
		(
			"what the revocation waits for alone",
			vec![
				revokes,
				lists,
				(lost, lowers_own, &[1]),
				(lost, lowers_senior, &[2]),
				(lost, keeps_out, &[3]),
			],
		),
	] {
		println!("{name}");
		let others: Vec<usize> = (1..added.len()).collect();
		let tale = Tale {
			beginning: vec![
				(Key::Desktop, Act::Found { members: true }),
				(Key::Desktop, Act::Group(GroupAct::Add(Role::Editor))),
				(Key::Desktop, Act::Group(GroupAct::Anchor(3))),
				(Key::Desktop, Act::Invite(Key::Partners, Role::Admin)),
				(Key::Desktop, Act::Invite(own, Role::Admin)),
				(Key::Desktop, Act::Group(GroupAct::MakeFor(own, founder))),
				(own, Act::List(lost, sister)),
			],
			added,
		};
		for &other in &others {
			tale.first_ends_second(&group, (0, other), &others);
		}
	}
}

/// A junior admin's device lists the senior one's key on the junior's record, by a listing that
/// hangs on a revocation which the junior holds back: the senior one still comes first, by the
/// listing that counts, so the junior's removal stands. Here any device lists any key; in a
/// space, the key itself signs whose it is, so it must have been on both records.
#[test]
fn nobody_puts_an_admin_after_them_by_listing_the_admins_key_again() {
	let (partner, sister) = (Person::Partner, Person::Sister);
	Tale {
		beginning: vec![
			(Key::Desktop, Act::Found { members: true }),
			(Key::Desktop, Act::Invite(Key::Sisters, Role::Viewer)),
			(Key::Desktop, Act::Invite(Key::Partners, Role::Admin)),
			(Key::Desktop, Act::Give(sister, Role::Admin)),
			(Key::Sisters, Act::List(Key::SistersNew, sister)),
		],
		added: vec![
			(Key::SistersNew, Act::List(Key::Partners, sister), &[]),
			(Key::Partners, Act::Give(sister, Role::None), &[0]),
			(Key::Sisters, Act::Give(partner, Role::None), &[]),
			(Key::Sisters, Act::Revoke(Key::SistersNew), &[]),
		],
	}
	.first_ends_second(&groups::history(), (1, 2), &[0, 3]);
}

/// A lost device of a member who is in a group in the space too, and which writes what leaves
/// open whether the member's other device is in the group, or who else they are: that one may
/// revoke it whoever they are, so its revocation waits for none of that.
#[test]
fn a_revocation_waits_for_nothing_that_only_tells_who_else_its_author_is() {
	let sister = Person::Sister;
	let revokes = Act::Revoke(Key::Sisters);
	let promotes = Act::Give(Person::Partner, Role::Admin);
	for (name, added) in [
		(
			"whether they are in the group",
			vec![
				(Key::Sisters, promotes, [].as_slice()),
				(Key::Sisters, revokes, &[]),
				(Key::Sisters, revokes, &[]),
				(Key::SistersNew, revokes, &[1]),
			],
		),
		(
			"whether they are the partner too",
			vec![
				(Key::Sisters, promotes, &[]),
				(Key::Sisters, revokes, &[]),
				(Key::Sisters, Act::List(Key::Partners, sister), &[]),
				(Key::SistersNew, revokes, &[2]),
			],
		),
	] {
		println!("{name}");
		let mut beginning = groups::beginning();
		beginning.push((Key::Desktop, Act::Invite(Key::Partners, Role::Viewer)));
		beginning.push((Key::Desktop, Act::Invite(Key::Sisters, Role::Admin)));
		beginning.push((Key::Sisters, Act::List(Key::SistersNew, sister)));
		Tale { beginning, added }.first_ends_second(&groups::history(), (3, 0), &[1, 2]);
	}
}

/// Three devices of a viewer that revoke each other, and what one or two of them wrote after
/// about their member's own role, all undecided together: telling what they come to takes no
/// longer than there are changes to go through for each, however many there are.
#[test]
fn many_changes_that_wait_together_are_decided_soon() {
	let partner = Person::Partner;
	let mut changes = vec![
		(Key::Desktop, Act::Found { members: true }),
		(Key::Desktop, Act::Invite(Key::Partners, Role::Viewer)),
		(Key::Partners, Act::List(Key::PartnersNew, partner)),
		(Key::Partners, Act::List(Key::Laptop, partner)),
	];
	let begun = changes.len();
	changes.extend([
		(Key::Partners, Act::Revoke(Key::PartnersNew)),
		(Key::PartnersNew, Act::Revoke(Key::Laptop)),
		(Key::Laptop, Act::Revoke(Key::Partners)),
	]);
	let ring = changes.len();
	for writers in [&[Key::Partners][..], &[Key::Partners, Key::PartnersNew]] {
		let mut changes = changes.clone();
		let writes = writers
			.iter()
			.map(|key| (*key, Act::Give(partner, Role::None)));
		changes.extend(writes.cycle().take(1_000));
		// Each of a device's own builds on those that it wrote before.
		let below: Vec<BTreeSet<usize>> = (0..changes.len())
			.map(|at| match at {
				at if at < begun => (0..at).collect(),
				at if at < ring => (0..begun).collect(),
				at => {
					let first = ring + (at - ring) % writers.len();
					(0..begun)
						.chain((first..at).step_by(writers.len()))
						.collect()
				}
			})
			.collect();
		are_decided_soon((&changes, SECOND), &below);
	}
}

/// An editor who claims the admin role once a month, again and again, and then gives roles,
/// which each claim could allow: what a claim comes to is found once, however many ask.
#[test]
fn many_claims_are_decided_soon() {
	let mut changes = vec![
		(Key::Desktop, Act::Found { members: true }),
		(Key::Desktop, Act::Invite(Key::Partners, Role::Editor)),
		(Key::Desktop, Act::Invite(Key::Sisters, Role::Viewer)),
	];
	changes.extend([(Key::Partners, Act::Claim(Person::Partner)); 300]);
	changes.extend([(Key::Partners, Act::Give(Person::Sister, Role::Editor)); 300]);
	// None of the roles that they give builds on another.
	let below: Vec<BTreeSet<usize>> = (0..changes.len())
		.map(|at| (0..at.min(303)).collect())
		.collect();
	are_decided_soon((&changes, 31 * DAY), &below);
}

/// A viewer's devices, of which each three revoke each other.
#[test]
fn rings_of_devices_are_decided_each_alike() {
	rings_are_decided(50);
}

/// The same for many: telling whose a key is goes through none but the changes that list it, so
/// four times as many take about 16 times as long, and not 64. The best of some turns counts, as
/// other tests may take the computer's time.
#[test]
#[ignore = "1,200 devices, for a release build"]
fn many_rings_of_devices_are_decided_soon() {
	let (mut few, mut many) = (Duration::MAX, Duration::MAX);
	for _ in 0..4 {
		few = few.min(rings_are_decided(100));
		many = many.min(rings_are_decided(400));
	}
	assert!(many < few * 35, "{few:?}, and {many:?}");
}

/// Checks what counts of so many rings of three devices, and says how long that took.
fn rings_are_decided(rings: usize) -> Duration {
	let mut world = World::new();
	let (facts, below) = world.rings(rings);
	let start = Instant::now();
	let counting = world.decide_facts(&facts, &below);
	let took = start.elapsed();
	println!("{rings} rings, in {took:?}");
	// The first two changes, and of each ring the listings and two of the revocations.
	assert_eq!(counting.len(), 2 + 5 * rings);
	took
}

/// That deciding which of some changes count, made a step apart, where each knows those that
/// `below` says of it, takes about as long as it does now, and not many times that.
fn are_decided_soon((changes, step): (&[(Key, Act)], u64), below: &[BTreeSet<usize>]) {
	let start = Instant::now();
	let counting = World::new().decide_many((changes, step), below);
	let took = start.elapsed();
	println!("{} count of {}, in {took:?}", counting.len(), changes.len());
	assert!(took < Duration::from_secs(20), "it took {took:?}");
}
