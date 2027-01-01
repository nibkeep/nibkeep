//! What a case's answer must be like, reckoned from the specification alone
//! ([log](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/log.md#8-which-changes-count)):
//! given which changes are said to count, whether each of them had the right to, and whether
//! each of the others had a reason not to. It decides nothing itself, so it shares neither the
//! engine's order of deciding nor its mistakes.

use nibkeep_governance::Role;

use super::groups::GroupAct;
use super::world::{Act, Case, KEYS, Key, PEOPLE, Person, Set, each, holds};

/// 30 days in milliseconds, which a claim to the admin role waits.
pub(super) const WAIT: u64 = 30 * 86_400_000;

/// How a key comes among others: those not listed through a recovery code first, and then by
/// the place of the change that first listed it.
type Added = (bool, usize);

/// Since when someone is an admin: by their claim alone or not, and the time.
type Since = (bool, u64);

/// How the author of a change comes among others: as an admin, by when they became one, and by
/// their key; and then the change's place.
type Rank = (Option<(bool, Option<Since>)>, bool, Option<Added>, usize);

/// A case with the changes that are there and those of them that count.
pub(super) struct Reckoning<'a> {
	case: &'a Case,
	held: Set,
	counting: Set,
	added: [Option<Added>; KEYS],
	agents: [bool; KEYS],
	since: [Option<Since>; 3],
	never: Set,
}

impl<'a> Reckoning<'a> {
	pub(super) fn new(case: &'a Case, held: Set, counting: Set) -> Self {
		let mut reckoning = Self {
			case,
			held,
			counting,
			added: [None; KEYS],
			agents: [false; KEYS],
			since: [None; 3],
			never: 0,
		};
		reckoning.reckon_added();
		if case.members() {
			reckoning.reckon_never();
			reckoning.reckon_since();
		} else {
			// Whoever is listed may do anything there, and nobody else, nor an AI agent.
			reckoning.never = each(held)
				.filter(|&at| {
					let author = case.changes[at].author as usize;
					reckoning.added[author].is_none() || reckoning.agents[author]
				})
				.fold(0, |set, at| set | (1 << at));
		}
		reckoning
	}

	/// The changes that could never count, however the others are decided, and that show nothing
	/// either: not that their author saw a claim or its rejection, nor that somebody's record
	/// was named before an invitation made it a member's.
	pub(super) fn idle(&self) -> Set {
		each(self.never)
			.filter(|&at| {
				let sees = each(self.case.changes[at].below).any(|earlier| {
					matches!(
						self.case.changes[earlier].act,
						Act::Claim(_) | Act::Reject(_)
					)
				});
				let invited_after =
					(self.case.changes.iter().enumerate()).any(|(later, change)| {
						let invited = match change.act {
							Act::Invite(key, _) => key.owner(),
							Act::ListAsNew(_, person) => person,
							_ => return false,
						};
						self.case.builds_on(later, at) && self.named(at) == Some(invited)
					});
				!sees && !invited_after
			})
			.fold(0, |set, at| set | (1 << at))
	}

	/// The key that a change lists and whom it lists it for.
	fn listed(&self, at: usize) -> Option<(Key, Person)> {
		let change = &self.case.changes[at];
		match change.act {
			Act::Found { .. } => Some((change.author, change.author.owner())),
			Act::Invite(key, _) => Some((key, key.owner())),
			Act::List(key, person) | Act::ListAsNew(key, person) => Some((key, person)),
			Act::ListByCode(person) => Some((change.author, person)),
			_ => None,
		}
	}

	/// The role that a change gives, and to whom.
	fn given(&self, at: usize) -> Option<(Person, Role)> {
		let change = &self.case.changes[at];
		match change.act {
			Act::Found { members: true } => Some((change.author.owner(), Role::Admin)),
			Act::Invite(key, role) => Some((key.owner(), role)),
			Act::Give(person, role) => Some((person, role)),
			_ => None,
		}
	}

	/// The person whose record a change makes a member's, by a role or their user ID.
	fn named(&self, at: usize) -> Option<Person> {
		match self.case.changes[at].act {
			Act::ListAsNew(_, person) => Some(person),
			_ => self.given(at).map(|(person, _)| person),
		}
	}

	/// When each key was first listed, by a key that was listed before it, and which are AI
	/// agents': whether those changes count or not.
	fn reckon_added(&mut self) {
		let mut named = [false; 3];
		for at in each(self.held) {
			let change = &self.case.changes[at];
			let author = change.author as usize;
			if at == 0 {
				self.added[author] = Some((false, 0));
			}
			if self.added[author].is_none()
				&& let Act::ListByCode(person) = change.act
				&& named[person as usize]
			{
				self.added[author] = Some((true, at));
			}
			let Some((through_code, _)) = self.added[author] else {
				continue;
			};
			if self.agents[author] {
				continue;
			}
			if let Act::NameCode(person) = change.act {
				named[person as usize] = true;
			}
			if let Some((key, _)) = self.listed(at)
				&& key != change.author
				&& self.added[key as usize].is_none()
			{
				self.added[key as usize] = Some((through_code, at));
				self.agents[key as usize] = key == Key::Agent;
			}
		}
	}

	/// The changes that could never count: those that no role allows that their author could
	/// have, by all that the changes say that they build on and that could count themselves.
	fn reckon_never(&mut self) {
		for at in each(self.held).skip(1) {
			let change = self.case.changes[at];
			let below: Vec<usize> = each(change.below & self.held & !self.never).collect();
			let named = |person: Person| {
				below
					.iter()
					.any(|&at| self.case.changes[at].act == Act::NameCode(person))
			};
			let mut records: Vec<Person> = (below.iter())
				.filter_map(|&at| self.listed(at))
				.filter(|(key, _)| *key == change.author)
				.map(|(_, person)| person)
				.collect();
			if let Act::ListByCode(person) = change.act
				&& named(person)
			{
				records.push(person);
			}
			let own = |person: &Person| records.contains(person);
			let own_key = |key: Key| {
				key == change.author
					|| (below.iter().filter_map(|&at| self.listed(at)))
						.any(|(listed, person)| listed == key && own(&person))
			};
			let could_be = |role: Role| {
				records.iter().any(|&person| {
					below.iter().any(|&earlier| {
						(self.given(earlier))
							.is_some_and(|(to, given)| to == person && given >= role)
							|| (self.case.changes[earlier].act == Act::Claim(person)
								&& self.case.time(earlier) + WAIT <= self.case.time(at))
					})
				})
			};
			let could = !self.agents[change.author as usize]
				&& !records.is_empty()
				&& match change.act {
					Act::Group(GroupAct::KeepOut(key, true)) if own_key(key) => true,
					Act::Group(GroupAct::KeepOut(..) | GroupAct::Give(_)) => could_be(Role::Admin),
					Act::Found { .. } | Act::Group(_) => false,
					Act::Pass | Act::Choose(..) | Act::Withdraw(..) => true,
					Act::List(_, person)
					| Act::ListByCode(person)
					| Act::NameCode(person)
					| Act::RevokeCode(person) => own(&person),
					Act::Revoke(key) => own_key(key),
					Act::Give(person, Role::None) if own(&person) => true,
					Act::ListAsNew(_, person) => {
						(own(&person) || self.is_new(person, at)) && could_be(Role::Admin)
					}
					Act::Claim(person) => own(&person) && could_be(Role::Editor),
					Act::Give(..) | Act::Invite(..) | Act::AllowAgents(_) | Act::Reject(_) => {
						could_be(Role::Admin)
					}
				};
			if !could {
				self.never |= 1 << at;
			}
		}
	}

	/// Since when each person is an admin: by the earliest change that made them one, by an
	/// admin before it, whether it counts or not.
	fn reckon_since(&mut self) {
		let mut owner: [Option<Person>; KEYS] = [None; KEYS];
		for at in each(self.held & !self.never) {
			let change = self.case.changes[at];
			let author = change.author as usize;
			if at == 0 {
				owner[author] = Some(change.author.owner());
			}
			if let Act::ListByCode(person) = change.act {
				owner[author].get_or_insert(person);
			}
			let now = (false, self.case.time(at));
			let earliest = |since: &mut Option<Since>, new: Since| {
				*since = Some(since.map_or(new, |since| since.min(new)));
			};
			if let Act::Claim(person) = change.act
				&& owner[author] == Some(person)
			{
				let settled = (true, self.case.time(at) + 2 * WAIT);
				earliest(&mut self.since[person as usize], settled);
			}
			let by = owner[author].and_then(|person| self.since[person as usize]);
			let by_claim = if at == 0 {
				Some(false)
			} else {
				by.filter(|(_, since)| *since < now.1)
					.map(|(by_claim, _)| by_claim)
			};
			if let Some(by_claim) = by_claim
				&& let Some((person, Role::Admin)) = self.given(at)
			{
				earliest(&mut self.since[person as usize], (by_claim, now.1));
			}
			if let Some((key, person)) = self.listed(at) {
				let member = owner[key as usize].get_or_insert(person);
				if by_claim.is_some() {
					*member = person;
				}
			}
		}
	}

	/// Those of some changes that no other of them builds on.
	fn latest(&self, of: Set) -> Set {
		each(of).fold(of, |latest, at| latest & !self.case.changes[at].below)
	}

	/// Whose key it is at a change, by the latest counting listing that the change builds on.
	fn owner(&self, key: Key, at: usize) -> Option<Person> {
		let below = self.case.changes[at].below & self.counting;
		(each(below).rev())
			.filter_map(|earlier| self.listed(earlier))
			.find(|(listed, _)| *listed == key)
			.map(|(_, person)| person)
	}

	/// The person whose change it is, by what it builds on.
	pub(super) fn author(&self, at: usize) -> Option<Person> {
		let change = &self.case.changes[at];
		let by_code = match change.act {
			Act::ListByCode(person) => Some(person),
			_ => None,
		};
		self.owner(change.author, at).or(by_code)
	}

	/// The role that some changes, all taken to count, give a person: the lowest of the latest.
	fn lowest_of_latest(&self, person: Person, among: Set) -> Role {
		let givers = each(among)
			.filter(|&at| self.given(at).is_some_and(|(to, _)| to == person))
			.fold(0, |set, at| set | (1 << at));
		each(self.latest(givers))
			.filter_map(|at| self.given(at))
			.map(|(_, role)| role)
			.min()
			.unwrap_or(Role::None)
	}

	/// A person's role at a change, by the counting changes that it builds on.
	pub(super) fn role(&self, person: Person, at: usize) -> Role {
		self.lowest_of_latest(person, self.case.changes[at].below & self.counting)
	}

	/// Whether an AI agent wrote a change.
	pub(super) fn is_agents(&self, at: usize) -> bool {
		self.agents[self.case.changes[at].author as usize]
	}

	/// Whether the space allows AI agents at a change, which may say so itself.
	fn allows_agents(&self, at: usize) -> bool {
		let said = each((self.case.changes[at].below & self.counting) | (1 << at))
			.filter(|&at| matches!(self.case.changes[at].act, Act::AllowAgents(_)))
			.fold(0, |set, at| set | (1 << at));
		said != 0
			&& each(self.latest(said)).all(|at| self.case.changes[at].act == Act::AllowAgents(true))
	}

	/// Whether a key's device holds the space at a change, by its latest choice.
	fn holds_space(&self, key: Key, at: usize) -> bool {
		(each(self.case.changes[at].below & self.counting))
			.filter_map(|earlier| match self.case.changes[earlier].act {
				Act::Choose(of, number, chosen) if of == key => Some((number, !chosen)),
				_ => None,
			})
			.max()
			.is_none_or(|(_, dropped)| !dropped)
	}

	/// Whether nothing that a change builds on names a person as a member, so that who invites
	/// them there makes the member.
	fn is_new(&self, person: Person, at: usize) -> bool {
		!each(self.case.changes[at].below & self.held).any(|at| self.named(at) == Some(person))
	}

	/// What role a change needs of its author, who is `person`; `None` where no role will do.
	fn need(&self, at: usize, person: Person) -> Option<Role> {
		let change = &self.case.changes[at];
		// A device's record is the person's at a change if a counting listing below says so, or
		// the change itself.
		let own_device = |key: Key| {
			each(change.below & self.counting)
				.chain([at])
				.filter_map(|at| self.listed(at))
				.any(|(listed, of)| listed == key && of == person)
		};
		match change.act {
			// Each member keeps themselves out through groups, by the record of a key of theirs.
			Act::Group(GroupAct::KeepOut(key, true))
				if key == change.author || self.owner(key, at) == Some(person) =>
			{
				Some(Role::Viewer)
			}
			Act::Group(GroupAct::KeepOut(..) | GroupAct::Give(_)) => Some(Role::Admin),
			Act::Found { .. } | Act::Group(_) => None,
			Act::Invite(key, _) => {
				let new = self.is_new(key.owner(), at);
				(new || key.owner() == person).then_some(Role::Admin)
			}
			Act::List(key, owner) => (owner == person
				&& (key != Key::Agent || self.allows_agents(at)))
			.then_some(Role::Viewer),
			Act::ListAsNew(_, owner) => {
				(owner == person || self.is_new(owner, at)).then_some(Role::Admin)
			}
			Act::Revoke(key) => (key == change.author || self.owner(key, at) == Some(person))
				.then_some(Role::Viewer),
			Act::Pass => Some(Role::Viewer),
			Act::Give(of, Role::None) | Act::Withdraw(_, of) if of == person => Some(Role::Viewer),
			Act::Give(..) | Act::AllowAgents(_) | Act::Reject(_) | Act::Withdraw(..) => {
				Some(Role::Admin)
			}
			Act::ListByCode(of) | Act::NameCode(of) | Act::RevokeCode(of) => {
				(of == person).then_some(Role::Viewer)
			}
			Act::Claim(of) => (of == person).then_some(Role::Editor),
			Act::Choose(key, ..) => own_device(key).then_some(Role::Viewer),
		}
	}

	/// The first change after `made`, of those among `among`, that builds on it and whose
	/// author is somebody else than `maker`, whether it counts or not.
	fn seen(&self, made: usize, maker: Person, among: Set) -> Option<usize> {
		each(among & self.held)
			.filter(|&at| self.case.builds_on(at, made))
			.find(|&at| self.author(at).is_some_and(|author| author != maker))
	}

	/// Whether a counting claim that a change builds on makes its author, who is `person`, an
	/// admin there.
	fn claimed(&self, at: usize, person: Person) -> bool {
		if self.role(person, at) != Role::Editor {
			return false;
		}
		let below = self.case.changes[at].below;
		each(below & self.counting)
			.filter(|&claim| {
				self.case.changes[claim].act == Act::Claim(person)
					&& self.author(claim) == Some(person)
			})
			.any(|claim| {
				let Some(seen) = self.seen(claim, person, below) else {
					return false;
				};
				let (seen, now) = (self.case.time(seen), self.case.time(at));
				now >= seen + WAIT
					&& !self.void(claim, person)
					&& (now >= seen + 2 * WAIT || !self.does_more_than_undo(at))
			})
	}

	/// Whether a claim gives nothing at any change: withdrawn, or rejected in time.
	fn void(&self, claim: usize, claimant: Person) -> bool {
		let first = self.seen(claim, claimant, self.held);
		let end = first.map(|seen| self.case.time(seen) + 2 * WAIT);
		each(self.counting).any(|at| match self.case.changes[at].act {
			Act::Withdraw(of, on) => of == claim && on == claimant,
			Act::Reject(of) if of == claim => (self.author(at))
				.and_then(|rejector| self.seen(at, rejector, self.held))
				.is_some_and(|seen| end.is_none_or(|end| self.case.time(seen) <= end)),
			_ => false,
		})
	}

	/// Whether a change does what a new admin by a claim may not yet.
	fn does_more_than_undo(&self, at: usize) -> bool {
		match self.case.changes[at].act {
			Act::Reject(_) => true,
			_ => self
				.given(at)
				.is_some_and(|(to, role)| role == Role::Admin || self.role(to, at) == Role::Admin),
		}
	}

	/// Whether the counting changes that a change builds on give its author the right to make
	/// it.
	pub(super) fn has_right(&self, at: usize) -> bool {
		let change = &self.case.changes[at];
		if self.agents[change.author as usize] || holds(self.never, at) {
			return false;
		}
		// A code lists its author's key only once a counting change that it builds on names it.
		let by_code = matches!(change.act, Act::ListByCode(person) if
			each(change.below & self.counting)
				.any(|at| self.case.changes[at].act == Act::NameCode(person)));
		if !self.case.members() {
			return by_code
				|| each(self.counting)
					.take_while(|&earlier| earlier < at)
					.filter_map(|earlier| self.listed(earlier))
					.any(|(key, _)| key == change.author);
		}
		if self.owner(change.author, at).is_none() && !by_code {
			return false;
		}
		let Some(person) = self.author(at) else {
			return false;
		};
		self.holds_space(change.author, at)
			&& self
				.need(at, person)
				.is_some_and(|need| need <= self.role(person, at) || self.claimed(at, person))
	}

	/// How a change comes among others that end each other's authors: in a space with members,
	/// admins by when they became one; then keys by when they were listed; and then the
	/// earliest change.
	fn rank(&self, at: usize) -> Rank {
		let person = self.author(at).filter(|_| self.case.members());
		let since = person.and_then(|person| self.since[person as usize]);
		let added = self.added[self.case.changes[at].author as usize];
		(
			self.case.members().then_some((since.is_none(), since)),
			added.is_none(),
			added,
			at,
		)
	}

	/// Whether a change counts though another ends its author, as it counted before anything said
	/// whether that one does: that one is among changes that wait for each other in a ring, or
	/// waits for such, and one of the ring comes later than this change. The author of the one
	/// that ends them does not come before theirs.
	pub(super) fn counts_first(&self, at: usize, other: usize) -> bool {
		let author = |at: usize| {
			let (member, unlisted, added, _) = self.rank(at);
			(member, unlisted, added)
		};
		if author(other) < author(at) {
			return false;
		}
		let waited_for_by = |waiting: Set| {
			each(self.held & !self.never)
				.filter(|&on| each(waiting).any(|at| self.waits_for(at, on)))
				.fold(0, |set: Set, on| set | (1 << on))
		};
		let all_from = |first: Set| {
			let (mut reached, mut further) = (0, first);
			while further != reached {
				reached = further;
				further |= waited_for_by(reached);
			}
			reached
		};
		each(all_from(1 << other))
			.filter(|&waiting| self.rank(at) < self.rank(waiting))
			.any(|waiting| holds(all_from(waited_for_by(1 << waiting)), waiting))
	}

	/// Whether it depends on change `on` whether change `at` counts: `on` ends its author, or
	/// gives them the key, the code or the role that `at` was written with.
	fn waits_for(&self, at: usize, on: usize) -> bool {
		let (change, giving) = (&self.case.changes[at], &self.case.changes[on]);
		let knows = if self.case.members() {
			self.case.builds_on(at, on)
		} else {
			on < at
		};
		let names =
			matches!(change.act, Act::ListByCode(person) if giving.act == Act::NameCode(person));
		self.ends(on, at)
			|| (knows
				&& (names
					|| (self.listed(on)).is_some_and(|(key, _)| key == change.author)
					|| (self.given(on)).is_some_and(|(to, _)| self.author(at) == Some(to))))
	}

	/// Those whom a change ends, if it ends any but its author: a person whose role it lowers,
	/// a key that it revokes, or the keys that a code that it revokes lists. Returns the
	/// changes by their keys, and whether they come before its author.
	pub(super) fn ended_by(&self, at: usize) -> Option<(Set, bool)> {
		let change = &self.case.changes[at];
		let of = |ended: &dyn Fn(usize) -> bool| {
			each(self.held)
				.filter(|&at| at != 0 && ended(at))
				.fold(0, |set, at| set | (1 << at))
		};
		let key_of = |at: usize| self.case.changes[at].author;
		match change.act {
			Act::Revoke(key) if key != change.author => Some((
				of(&|at| key_of(at) == key),
				self.key_first(key) < self.key_first(change.author),
			)),
			Act::RevokeCode(person) => {
				let keys: Vec<Key> = each(self.held)
					.filter(|&at| self.case.changes[at].act == Act::ListByCode(person))
					.map(key_of)
					.collect();
				Some((of(&|at| keys.contains(&key_of(at))), false))
			}
			Act::Give(person, role) if role < Role::Admin => {
				if self.author(at) == Some(person) {
					return None;
				}
				let since = self.since[person as usize];
				Some((
					of(&|at| self.author(at) == Some(person) || key_of(at).owner() == person),
					(since.is_none(), since) < self.senior(at),
				))
			}
			_ => None,
		}
	}

	/// Whether change `by` ends the author of change `at` without knowing of it, whether `by`
	/// counts or not: it revokes the author's key, or the code that lists them, or takes the
	/// role that `at` needs.
	pub(super) fn ends(&self, by: usize, at: usize) -> bool {
		if by == at || at == 0 {
			return false;
		}
		let (change, ending) = (&self.case.changes[at], &self.case.changes[by]);
		if self.case.builds_on(by, at) {
			return false;
		}
		if ending.act == Act::Revoke(change.author) {
			// Of two that revoke each other's keys, the one listed later ends nothing.
			let mutual = change.act == Act::Revoke(ending.author) && !self.case.builds_on(at, by);
			return !mutual || self.key_first(ending.author) <= self.key_first(change.author);
		}
		if let Act::ListByCode(person) = change.act
			&& ending.act == Act::RevokeCode(person)
		{
			return !self.listed_without_code(at);
		}
		self.lowers(by, at)
	}

	/// How a key comes among others: by how and when it was listed, one that was not last.
	fn key_first(&self, key: Key) -> (bool, Option<Added>) {
		let added = self.added[key as usize];
		(added.is_none(), added)
	}

	/// Whether something else than its code lists the author of a change.
	fn listed_without_code(&self, at: usize) -> bool {
		let author = self.case.changes[at].author;
		if self.case.members() {
			return self.owner(author, at).is_some();
		}
		each(self.counting)
			.take_while(|&earlier| earlier < at)
			.filter_map(|earlier| self.listed(earlier))
			.any(|(key, _)| key == author)
	}

	/// Whether change `by` gives the author of change `at` a lower role than `at` needs, where
	/// neither knows of the other. Of two admins who lower each other, the later one's lowers
	/// nothing.
	fn lowers(&self, by: usize, at: usize) -> bool {
		if !self.case.members() || !self.case.apart(by, at) {
			return false;
		}
		let below_need = |lowered: usize, lowering: usize| {
			let person = self.author(lowered)?;
			let need = self.need(lowered, person)?;
			let (to, role) = self.given(lowering)?;
			Some(to == person && role < need)
		};
		if below_need(at, by) != Some(true) {
			return false;
		}
		let mutual = self.has_right(by) && below_need(by, at) == Some(true);
		!mutual || self.senior(by) <= self.senior(at)
	}

	fn senior(&self, at: usize) -> (bool, Option<Since>) {
		let since = (self.author(at)).and_then(|person| self.since[person as usize]);
		(since.is_none(), since)
	}

	/// Whether some of the changes, those that count of them, leave members and no admin.
	pub(super) fn without_admin(&self, among: Set) -> bool {
		self.leaves_no_admin(among & self.counting)
	}

	/// Whether some changes, all taken to count, leave members and no admin.
	fn leaves_no_admin(&self, among: Set) -> bool {
		let roles = PEOPLE.map(|person| self.lowest_of_latest(person, among));
		self.case.members()
			&& roles.iter().any(|role| *role != Role::None)
			&& roles.iter().all(|role| *role != Role::Admin)
	}

	/// Whether a change that does not count would have taken the last admin when it was refused:
	/// from the counting changes, or from those that counted then, as the rest is decided again
	/// after each that is refused.
	pub(super) fn would_leave_no_admin(&self, at: usize) -> bool {
		self.given(at).is_some() && self.refused_after(at, 0)
	}

	/// Of some changes that count, the one that is refused, if they leave members and no admin:
	/// the first that does by those that it builds on and itself, or else the latest that took
	/// the role from an admin.
	fn refused_of(&self, then: Set) -> Option<usize> {
		let below = |at: usize| self.case.changes[at].below & then;
		let mut givers = each(then & !1).filter(|&at| self.given(at).is_some());
		givers
			.find(|&at| {
				!self.leaves_no_admin(below(at)) && self.leaves_no_admin(below(at) | (1 << at))
			})
			.or_else(|| {
				let takes = |at: usize| {
					self.given(at).is_some_and(|(person, role)| {
						role < Role::Admin
							&& self.lowest_of_latest(person, below(at)) == Role::Admin
					})
				};
				let latest = each(then & !1).rev().find(|&at| takes(at));
				latest.filter(|_| self.leaves_no_admin(then))
			})
	}

	/// Whether a change could have been refused once some were, or once more of those that do
	/// not count were.
	fn refused_after(&self, at: usize, refused: Set) -> bool {
		let could: Set = self.held & !self.never & !refused;
		let next = (0..=could)
			.filter(|then| then & !could == 0)
			.filter_map(|then| self.refused_of(then).map(|next| (next, then)))
			.filter(|&(next, _)| !holds(self.counting, next))
			.filter(|&(_, then)| self.could_have_counted(then, refused))
			.fold(0, |set: Set, (next, _)| set | (1 << next));
		holds(next, at) || each(next).any(|next| self.refused_after(at, refused | (1 << next)))
	}

	/// Whether some changes could have been those that count, once some others were refused:
	/// their authors had the right to them, and each that is missing had something against it.
	/// Its author had no right to it, or somebody who had the right to ended them, and the
	/// missing one did not know of what undid that.
	fn could_have_counted(&self, then: Set, refused: Set) -> bool {
		let reckoning = Self::new(self.case, self.held, then);
		let could = self.held & !self.never & !refused;
		each(could & !1).all(|at| {
			let has_right = reckoning.has_right(at);
			if holds(then, at) || !has_right {
				return holds(then, at) == has_right;
			}
			each(could).any(|by| {
				let undone = || {
					each(self.case.changes[at].below & then)
						.any(|undoing| reckoning.ends(undoing, by))
				};
				reckoning.ends(by, at) && reckoning.has_right(by) && !undone()
			})
		})
	}
}
