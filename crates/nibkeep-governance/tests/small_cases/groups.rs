//! Small cases of a space with a group in it: the group's own history is one of a few, and the
//! space's changes name what they know of it.

use nibkeep_governance::Role;

use super::world::{Act, Case, Change, Key, Person, Set, each, holds};

/// What a governing change does about a group.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(super) enum GroupAct {
	/// In the space: adds the group with a role.
	Add(Role),
	/// In the space: gives the group a role.
	Give(Role),
	/// In the space: names the group's changes that end at the one at this place in the
	/// group's history.
	Anchor(usize),
	/// In the space: keeps the person of a key out of it through groups, or no longer.
	KeepOut(Key, bool),
	/// In the group: agrees to join the space, and withdraws that.
	Agree,
	Withdraw,
}

/// The group's history: the partner founds it, invites the sister as an editor there, and
/// agrees to join the space. What follows was each written knowing those three alone.
pub(super) fn history() -> Case {
	let three = 0b111;
	let mut changes = vec![
		Change {
			author: Key::Partners,
			act: Act::Found { members: true },
			below: 0,
		},
		Change {
			author: Key::Partners,
			act: Act::Invite(Key::Sisters, Role::Editor),
			below: 0b1,
		},
		Change {
			author: Key::Partners,
			act: Act::Group(GroupAct::Agree),
			below: 0b11,
		},
	];
	changes.extend(
		[
			(Key::Partners, Act::Give(Person::Sister, Role::None)),
			(Key::Partners, Act::Give(Person::Sister, Role::Viewer)),
			(Key::Partners, Act::Group(GroupAct::Withdraw)),
			(Key::Sisters, Act::Revoke(Key::Sisters)),
			// What the sister may not write.
			(Key::Sisters, Act::Give(Person::Partner, Role::None)),
		]
		.map(|(author, act)| Change {
			author,
			act,
			below: three,
		}),
	);
	Case {
		step: 1_000,
		changes,
	}
}

/// The space's changes that begin every case, and the last of the group's that they know.
pub(super) fn beginning() -> Vec<(Key, Act)> {
	vec![
		(Key::Desktop, Act::Found { members: true }),
		(Key::Desktop, Act::Group(GroupAct::Add(Role::Editor))),
		(Key::Desktop, Act::Group(GroupAct::Anchor(2))),
	]
}

/// What the space's changes give at each of them, reckoned from the specification alone
/// ([log](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/log.md#9-groups)).
pub(super) struct ThroughGroup<'a> {
	case: &'a Case,
	group: &'a Case,
	counting: Set,
	/// The group's changes that count, of those that the space's counting changes name.
	of_group: Set,
	/// The same for each change of the space, with those that it names itself.
	with_its_own: Vec<Set>,
}

impl<'a> ThroughGroup<'a> {
	pub(super) fn new(case: &'a Case, group: &'a Case, counting: Set) -> Self {
		let named = Self::named(case, group, counting);
		let with_its_own = (0..case.changes.len())
			.map(|at| Self::count_of(group, named | Self::named(case, group, 1 << at)))
			.collect();
		Self {
			case,
			group,
			counting,
			of_group: Self::count_of(group, named),
			with_its_own,
		}
	}

	/// Those of some of the changes of the group's [`history`] that count. Its admin's all do,
	/// as nobody may end them. The sister gives no role, and revokes her own key unless she was
	/// removed without knowing it.
	fn count_of(group: &Case, held: Set) -> Set {
		let is_removed =
			each(held).any(|at| group.changes[at].act == Act::Give(Person::Sister, Role::None));
		each(held)
			.filter(|&at| {
				let change = &group.changes[at];
				change.author == Key::Partners
					|| (change.act == Act::Revoke(change.author) && !is_removed)
			})
			.fold(0, |set, at| set | (1 << at))
	}

	/// The group's changes that the space's counting changes name, and those of them that count.
	pub(super) fn of_group(&self) -> (Set, Set) {
		let named = Self::named(self.case, self.group, self.counting);
		(named, self.of_group)
	}

	/// The group's changes that some of the space's changes name, with those they build on.
	pub(super) fn named(case: &Case, group: &Case, by: Set) -> Set {
		each(by)
			.filter_map(|at| match case.changes[at].act {
				Act::Group(GroupAct::Anchor(last)) => Some((1 << last) | group.changes[last].below),
				_ => None,
			})
			.fold(0, |named, more| named | more)
	}

	fn below(&self, at: usize) -> Set {
		self.case.changes[at].below & self.counting
	}

	/// The group's counting changes that a change of the space knows.
	fn known(&self, at: usize) -> Set {
		Self::named(self.case, self.group, self.below(at) | (1 << at)) & self.with_its_own[at]
	}

	/// Of some changes that say something each, what those that no other builds on say.
	fn latest<T>(case: &Case, among: Set, says: impl Fn(Act) -> Option<T>) -> Vec<T> {
		let sayers = each(among)
			.filter(|&at| says(case.changes[at].act).is_some())
			.fold(0, |set: Set, at| set | (1 << at));
		let latest = each(sayers).fold(sayers, |latest, at| latest & !case.changes[at].below);
		each(latest)
			.filter_map(|at| says(case.changes[at].act))
			.collect()
	}

	/// The founder's role in the space by some of its changes, as only the space itself gives it.
	fn founders(&self, among: Set) -> Role {
		Self::latest(self.case, among, |act| match act {
			Act::Found { .. } => Some(Role::Admin),
			Act::Give(Person::Founder, role) => Some(role),
			_ => None,
		})
		.into_iter()
		.min()
		.unwrap_or(Role::None)
	}

	/// The group's own role in the space at a change: none unless both sides agreed.
	fn groups(&self, at: usize) -> Role {
		let known = self.known(at);
		if !self.knows_group(at) {
			return Role::None;
		}
		let has = |act: Act| each(known).any(|at| self.group.changes[at].act == act);
		if !has(Act::Group(GroupAct::Agree)) || has(Act::Group(GroupAct::Withdraw)) {
			return Role::None;
		}
		self.record(self.below(at))
	}

	/// The role of the group's record in the space by some of its changes, whatever the group
	/// says of it.
	fn record(&self, among: Set) -> Role {
		Self::latest(self.case, among, |act| match act {
			Act::Group(GroupAct::Add(role) | GroupAct::Give(role)) => Some(role),
			_ => None,
		})
		.into_iter()
		.min()
		.unwrap_or(Role::None)
	}

	/// A person's role in the group by some of its changes.
	fn in_group(&self, person: Person, known: Set) -> Role {
		Self::latest(self.group, known, |act| match act {
			Act::Found { .. } if person == Person::Partner => Some(Role::Admin),
			Act::Invite(key, role) if key.owner() == person => Some(role),
			Act::Give(to, role) if to == person => Some(role),
			_ => None,
		})
		.into_iter()
		.min()
		.unwrap_or(Role::None)
	}

	fn kept_out(&self, person: Person, at: usize) -> bool {
		Self::latest(self.case, self.below(at), |act| match act {
			Act::Group(GroupAct::KeepOut(key, out)) if key.owner() == person => Some(out),
			_ => None,
		})
		.contains(&true)
	}

	/// The role of a change's author by what the change builds on.
	pub(super) fn role(&self, at: usize) -> Role {
		let author = self.case.changes[at].author;
		let person = author.owner();
		if person == Person::Founder {
			return self.founders(self.below(at));
		}
		let known = self.known(at);
		let revoked = each(known).any(|at| self.group.changes[at].act == Act::Revoke(author));
		if revoked || self.kept_out(person, at) {
			return Role::None;
		}
		(self.groups(at))
			.min(self.in_group(person, known))
			.min(Role::Editor)
	}

	fn knows_group(&self, at: usize) -> bool {
		each(self.below(at))
			.any(|at| matches!(self.case.changes[at].act, Act::Group(GroupAct::Add(_))))
	}

	/// What role a change needs; `None` where no role will do.
	pub(super) fn need(&self, at: usize) -> Option<Role> {
		let person = self.case.changes[at].author.owner();
		match self.case.changes[at].act {
			Act::Pass | Act::Group(GroupAct::Anchor(_)) => Some(Role::Viewer),
			Act::Give(to, Role::None) if to == person && to == Person::Founder => {
				Some(Role::Viewer)
			}
			Act::Group(GroupAct::KeepOut(key, true)) if key.owner() == person => Some(Role::Viewer),
			Act::Give(..) | Act::Invite(..) => Some(Role::Admin),
			// A group is never an admin, where it is known that the record is a group's.
			Act::Group(GroupAct::Give(Role::Admin)) if self.knows_group(at) => None,
			Act::Group(GroupAct::Add(Role::Admin)) => None,
			Act::Group(GroupAct::Add(_) | GroupAct::Give(_) | GroupAct::KeepOut(..)) => {
				Some(Role::Admin)
			}
			_ => None,
		}
	}

	pub(super) fn has_right(&self, at: usize) -> bool {
		self.need(at)
			.is_some_and(|need| need <= self.role(at) && self.role(at) != Role::None)
	}

	/// What ends the author of a change that the change did not know of: a change of the
	/// space that counts, by its place, or one of the group's.
	pub(super) fn ended_by(&self, at: usize) -> Option<String> {
		let (person, need) = (self.case.changes[at].author.owner(), self.need(at)?);
		for by in each(self.counting).filter(|&by| self.case.apart(by, at)) {
			let lowers = match self.case.changes[by].act {
				Act::Give(to, role) => to == person && role < need,
				Act::Group(GroupAct::Give(role)) => person != Person::Founder && role < need,
				Act::Group(GroupAct::KeepOut(key, true)) => {
					person != Person::Founder && key.owner() == person
				}
				_ => false,
			};
			if lowers {
				return Some(format!("{by}"));
			}
		}
		if person == Person::Founder {
			return None;
		}
		let known = self.known(at);
		each(self.of_group & !known)
			.filter(|&change| match self.group.changes[change].act {
				Act::Give(to, role) => to == person && role < need,
				Act::Revoke(key) => key == self.case.changes[at].author,
				Act::Group(GroupAct::Withdraw) => true,
				_ => false,
			})
			.find(|&change| {
				// What a first anchor of it builds on stays.
				let anchors = each(self.counting)
					.filter(|&by| holds(Self::named(self.case, self.group, 1 << by), change))
					.fold(0, |set: Set, by| set | (1 << by));
				let first = each(anchors).filter(|&by| self.case.changes[by].below & anchors == 0);
				!first.into_iter().any(|by| self.case.builds_on(by, at))
			})
			.map(|change| format!("the group's {change}"))
	}

	/// Whether the counting changes leave the space with members and no admin.
	pub(super) fn without_admin(&self) -> bool {
		self.leaves_no_admin(self.counting)
	}

	/// Whether some changes, all taken to count, leave nobody an admin, though there is a
	/// member, or the group. The group is none, but its record is an admin's where none of the
	/// changes says that it is a group's.
	fn leaves_no_admin(&self, among: Set) -> bool {
		let is_group =
			each(among).any(|at| matches!(self.case.changes[at].act, Act::Group(GroupAct::Add(_))));
		let (founders, record) = (self.founders(among), self.record(among));
		founders != Role::Admin
			&& (is_group || record != Role::Admin)
			&& (founders != Role::None || record != Role::None)
	}

	/// Whether a change that does not count would have taken the last admin when it was refused:
	/// from the counting changes, or those of them that it builds on, with any of the others
	/// that an admin made.
	pub(super) fn would_leave_no_admin(&self, at: usize) -> bool {
		let others = each(self.case.all() & !self.counting & !(1 << at))
			.filter(|&other| self.role(other) == Role::Admin)
			.fold(0, |set: Set, other| set | (1 << other));
		let takes_the_last =
			|before: Set| !self.leaves_no_admin(before) && self.leaves_no_admin(before | (1 << at));
		(0..=others).filter(|some| some & !others == 0).any(|some| {
			let with = self.counting | some;
			takes_the_last(with & self.case.changes[at].below) || takes_the_last(with)
		})
	}
}
