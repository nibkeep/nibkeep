//! Every short life of a mailbox, against the relay's real store: all orders in which a few
//! devices, the relay's operator and time can act on one mailbox, up to a number of steps.
//!
//! After each step the mailbox has to hold to these rules, which say in short what sections 3
//! to 8 of [Mailboxes](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/mailbox.md) say:
//!
//! 1. **Owner devices.** A device becomes an owner device by the token that opens the mailbox,
//!    by a set of one that may set them, or by a recovery code. One that was removed may set
//!    them itself only while the device that removed it is younger than it, no older one left
//!    it out since, and the relay has not forgotten it.
//! 2. **Rights.** Only owner devices change the mailbox. Only they, the replicas on a log's
//!    access list and the keys that one of these added there send the log anything, and the
//!    relay forwards on the mailbox's account for these alone. An added key adds none, and goes
//!    with the key that added it, or once an owner device sets the list. A removed key still
//!    reads and objects, and no more, until the relay forgets it.
//! 3. **Recovery codes.** A code opens the mailbox while the recovery file names it, and the
//!    device that gave the code first or the one that set the file may set the owner devices.
//!    A code that was revoked, as an owner device took the file away, opens nothing.
//! 4. **What it takes.** A mailbox whose plan ended or keeps nothing takes nothing new, no
//!    recovery file either. Its owner devices may still do all else, and take the file away.
//! 5. **The plan.** A token renews the plan only if it is later than the plan's. One that a
//!    device presents does so only for an owner device, and never while an end that the
//!    operator set by hand stands.
//! 6. **What it destroys.** What the mailbox holds goes once the wait time has passed since an
//!    order that nobody cancelled or stopped, since the plan's end, or since the plan keeps
//!    nothing: then, and not before. For an order it is the mailbox's own wait time, which an
//!    owner device makes longer at once, and shorter only once the one before has passed. What
//!    an order destroyed comes back by no upload, and no token opens a mailbox again that was
//!    destroyed.
//! 7. **Refusals.** What the mailbox refuses leaves it as it was.
//! 8. **Other mailboxes.** What happens to one mailbox changes nothing in another.
//! 9. **Notes.** The state names each device that a code opened the mailbox for, also one that
//!    was an owner device already, with the code and when it last did, the newest first: for 30
//!    days, whatever anyone does, and no longer.
//! 10. **Guest passes.** Only a key that stands gets one, while the plan forwards and nobody
//!     ordered the mailbox closed. It works once, for an hour, and for only as long as the key
//!     that asked for it stands.
//!
//! Some rules need to know what happened before, such as who is older than whom. [`Expected`]
//! keeps that beside the store, and no more. It follows the specification, not the store's
//! code.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashSet};
use std::fmt::{self, Write as _};
use std::hash::{Hash as _, Hasher};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use nibkeep_base::{Hash, MailboxId, SpaceId, StatementId};
use nibkeep_crypto::{Ed25519SigningKey, KeyId, SigningKey};
use nibkeep_log::{
	Change, Draft, Kind, Parcel, Payload, SpaceKeys, WrappedBlobKey, WrappedChangeKey, WrappedKey,
};
use nibkeep_relay::mailbox::{DATABASE, MailboxError, MailboxStore, Renewal, Settings};
use nibkeep_relay::testing::{TestClock, mailboxes};
use nibkeep_sync::mailbox::{
	Caller, JOIN_LIFETIME, MailboxOffer, MailboxState, Mailboxes, Order, Plan, RecoveryCopy, Token,
};
use nibkeep_sync::{Holding, item_id};
use nibkeep_testkit::{TestRng, millis_at};
use nibkeep_time::Timestamp;
use rusqlite::Connection;
use rusqlite::types::Value;

use crate::store::wrapped;
use crate::{folder, sized};

/// A day, in milliseconds.
const DAY: u64 = 86_400_000;

/// The wait time of the relay, in days and in milliseconds. It is the mailbox's too, until an
/// owner device sets a longer one.
const RELAY_WAIT: u32 = 30;
const WAIT: u64 = RELAY_WAIT as u64 * DAY;

/// The storage limit of every plan that keeps something: more than any case needs.
const STORAGE: u64 = 1 << 30;

/// The relay's clock as each life begins.
fn start() -> u64 {
	millis_at("2027-01-15", 12, 0)
}

/// A rule of those above.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rule {
	OwnerDevices = 1,
	Rights,
	RecoveryCodes,
	Takes,
	Plan,
	Destroys,
	Refusals,
	OtherMailboxes,
	Notes,
	GuestPasses,
}

/// Who acts on the mailbox.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Who {
	/// The person's computer, which opens the mailbox: its oldest owner device.
	Computer,
	/// The person's phone, an owner device.
	Phone,
	/// A device that is new to the mailbox, until an owner device names it or it has the code.
	Tablet,
	/// Another person's device, on the access list of the log, and no owner device.
	Member,
	/// A device that nobody names, but for one that adds its key to the log.
	Stranger,
}

use Who::{Computer, Member, Phone, Stranger, Tablet};

const ALL: [Who; 5] = [Computer, Phone, Tablet, Member, Stranger];

/// The tokens that the relay's issuer signed for the mailbox, all of them before it opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Signed {
	/// The first: a plan that keeps and forwards, and ends in 20 days.
	First,
	/// A later one: a plan that keeps and does not forward, and ends in 50 days.
	Later,
	/// The latest: a plan that forwards and keeps nothing, without end.
	Latest,
}

use Signed::{First, Later, Latest};

impl Signed {
	const fn serial(self) -> u64 {
		match self {
			First => 1,
			Later => 2,
			Latest => 3,
		}
	}

	fn plan(self) -> Plan {
		let (storage, forwards, ends) = match self {
			First => (Some(STORAGE), true, Some(start() + 20 * DAY)),
			Later => (Some(STORAGE), false, Some(start() + 50 * DAY)),
			Latest => (None, true, None),
		};
		Plan {
			storage,
			forwards,
			ends,
		}
	}
}

/// What the relay's operator sets of the plan by hand, leaving the rest as it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ByHand {
	/// It ends now.
	Ends,
	/// It has no end.
	Lasts,
	/// It keeps nothing, and forwards.
	KeepsNothing,
	/// It keeps what comes, and forwards.
	Keeps,
}

/// A log of the mailbox.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Log {
	/// The one whose access list the member is on.
	Shared,
	/// One of the owner devices alone: nobody is on its list.
	Own,
}

use Log::{Own, Shared};

/// What a destroy order names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum What {
	/// The whole mailbox.
	Mailbox,
	/// All that a device uploads to the shared log, as bad items.
	Content,
}

/// One thing that happens to the mailbox.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
	/// A device says hello with a token.
	Present(Who, Signed),
	/// The operator gives the relay a token.
	Renew(Signed),
	/// The operator sets the plan.
	Set(ByHand),
	/// A device sets the owner devices. It names itself first, so none gives up its age.
	Owners(Who, &'static [Who]),
	/// A device sets the recovery file, which names the code, or takes it away.
	File(Who, bool),
	/// A device asks to become an owner device by the code.
	Join(Who),
	/// A device sets the shared log's access list: with the member on it, or empty.
	List(Who, bool),
	/// A device adds the log of the owner devices alone.
	AddLog(Who),
	/// A device adds another's key to the shared log.
	AddKey(Who, Who),
	/// A device sends a log a change, a wrapped record key and a wrapped blob key, and offers
	/// the blob.
	Upload(Who, Log),
	/// A device orders something destroyed.
	Order(Who, What),
	/// A device cancels that order.
	Cancel(Who, What),
	/// A device objects to that order.
	Object(Who, What),
	/// A device lifts the objections to that order.
	Lift(Who, What),
	/// A device sets the mailbox's wait time, in days.
	Wait(Who, u32),
	/// A device asks for a guest pass.
	Pass(Who),
	/// A new device presents the pass that a device was given.
	Guest(Who),
	/// Days pass, and the relay does what time brings.
	Days(u64),
}

use Step::{
	AddKey, AddLog, Cancel, Days, File, Guest, Join, Lift, List, Object, Order as Destroy, Owners,
	Pass, Present, Renew, Set, Upload, Wait,
};

/// Every step that a case may take. Each is taken in every state, also where the mailbox has
/// to refuse it.
const STEPS: &[Step] = &[
	Present(Computer, First),
	Present(Computer, Later),
	Present(Computer, Latest),
	Present(Phone, Later),
	Present(Stranger, Later),
	Renew(Later),
	Renew(Latest),
	Set(ByHand::Ends),
	Set(ByHand::Lasts),
	Set(ByHand::KeepsNothing),
	Set(ByHand::Keeps),
	Owners(Computer, &[Computer]),
	Owners(Computer, &[Computer, Phone]),
	Owners(Computer, &[Computer, Phone, Tablet]),
	Owners(Computer, &[Phone]),
	Owners(Phone, &[Phone]),
	Owners(Phone, &[Phone, Computer]),
	Owners(Phone, &[Phone, Tablet]),
	Owners(Tablet, &[Tablet]),
	Owners(Tablet, &[Tablet, Computer]),
	Owners(Member, &[Member]),
	File(Computer, true),
	File(Phone, true),
	File(Tablet, true),
	File(Member, true),
	File(Computer, false),
	File(Phone, false),
	Join(Computer),
	Join(Phone),
	Join(Tablet),
	List(Computer, true),
	List(Computer, false),
	List(Member, true),
	AddKey(Computer, Stranger),
	AddKey(Phone, Stranger),
	AddKey(Member, Stranger),
	AddKey(Stranger, Tablet),
	Upload(Computer, Shared),
	Upload(Phone, Shared),
	Upload(Tablet, Shared),
	Upload(Member, Shared),
	Upload(Stranger, Shared),
	Upload(Phone, Own),
	Upload(Member, Own),
	Upload(Stranger, Own),
	Destroy(Computer, What::Mailbox),
	Destroy(Phone, What::Mailbox),
	Destroy(Member, What::Mailbox),
	Destroy(Computer, What::Content),
	Destroy(Phone, What::Content),
	Cancel(Computer, What::Mailbox),
	Cancel(Phone, What::Mailbox),
	Cancel(Computer, What::Content),
	Cancel(Member, What::Content),
	Object(Computer, What::Mailbox),
	Object(Phone, What::Mailbox),
	Object(Member, What::Content),
	Object(Stranger, What::Mailbox),
	Lift(Computer, What::Mailbox),
	Lift(Computer, What::Content),
	Lift(Phone, What::Content),
	Lift(Member, What::Content),
	Wait(Computer, 60),
	Wait(Computer, 30),
	Wait(Phone, 60),
	Wait(Member, 60),
	Pass(Computer),
	Pass(Phone),
	Pass(Member),
	Pass(Stranger),
	Guest(Computer),
	Guest(Phone),
	Guest(Member),
	Guest(Stranger),
	Days(1),
	Days(30),
];

/// The steps before the first of a life: none, as no token opened the mailbox yet.
const UNOPENED: &[Step] = &[];

/// A family's mailbox with nothing in it.
const EMPTY: &[Step] = &[
	Present(Computer, First),
	Owners(Computer, &[Computer, Phone]),
	List(Computer, true),
	AddLog(Computer),
];

/// The same, where the member added the stranger's key, which was given a guest pass.
const ADDED: &[Step] = &[
	Present(Computer, First),
	Owners(Computer, &[Computer, Phone]),
	List(Computer, true),
	AddLog(Computer),
	AddKey(Member, Stranger),
	Pass(Stranger),
];

/// A family's mailbox that holds something, with a recovery file.
const IN_USE: &[Step] = &[
	Present(Computer, First),
	Owners(Computer, &[Computer, Phone]),
	List(Computer, true),
	AddLog(Computer),
	Upload(Computer, Shared),
	File(Computer, true),
];

impl fmt::Display for Who {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(match self {
			Computer => "the computer",
			Phone => "the phone",
			Tablet => "the tablet",
			Member => "the member",
			Stranger => "the stranger",
		})
	}
}

impl fmt::Display for What {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(match self {
			Self::Mailbox => "the mailbox",
			Self::Content => "the content",
		})
	}
}

impl fmt::Display for Step {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match *self {
			Present(who, token) => write!(f, "{who} presents the token {token:?}"),
			Renew(token) => write!(f, "the operator gives the relay the token {token:?}"),
			Set(ByHand::Ends) => f.write_str("the operator ends the plan now"),
			Set(ByHand::Lasts) => f.write_str("the operator sets the plan to have no end"),
			Set(ByHand::KeepsNothing) => f.write_str("the operator sets the plan to keep nothing"),
			Set(ByHand::Keeps) => f.write_str("the operator sets the plan to keep what comes"),
			Owners(who, named) => {
				write!(f, "{who} sets the owner devices to")?;
				for (n, named) in named.iter().enumerate() {
					write!(f, "{} {named}", if n > 0 { "," } else { "" })?;
				}
				Ok(())
			}
			File(who, true) => write!(f, "{who} sets the recovery file for the code"),
			File(who, false) => write!(f, "{who} takes the recovery file away"),
			Join(who) => write!(f, "{who} joins by the recovery code"),
			List(who, true) => write!(f, "{who} puts the member on the access list"),
			List(who, false) => write!(f, "{who} takes the member off the access list"),
			AddLog(who) => write!(f, "{who} adds the owner devices' own log"),
			AddKey(who, key) => write!(f, "{who} adds the key of {key} to the shared log"),
			Upload(who, Shared) => write!(f, "{who} uploads to the shared log"),
			Upload(who, Own) => write!(f, "{who} uploads to the owner devices' own log"),
			Destroy(who, what) => write!(f, "{who} orders {what} destroyed"),
			Cancel(who, what) => write!(f, "{who} cancels the order to destroy {what}"),
			Object(who, what) => write!(f, "{who} objects to the order to destroy {what}"),
			Lift(who, what) => write!(f, "{who} lifts the objections to destroying {what}"),
			Wait(who, days) => write!(f, "{who} sets the wait time to {days} days"),
			Pass(who) => write!(f, "{who} asks for a guest pass"),
			Guest(who) => write!(f, "a new device presents the guest pass of {who}"),
			Days(1) => f.write_str("a day passes"),
			Days(days) => write!(f, "{days} days pass"),
		}
	}
}

/// A rule that a case broke, and how.
#[derive(Debug)]
struct Broken {
	rule: Option<Rule>,
	how: String,
}

impl From<MailboxError> for Broken {
	fn from(error: MailboxError) -> Self {
		Self {
			rule: None,
			how: format!("the store failed: {error}"),
		}
	}
}

/// Holds `found` against what `rule` expects.
fn same<T: PartialEq + fmt::Debug>(
	rule: Rule,
	what: &str,
	found: &T,
	expected: &T,
) -> Result<(), Broken> {
	if found == expected {
		return Ok(());
	}
	Err(Broken {
		rule: Some(rule),
		how: format!("{what}: found {found:?}, expected {expected:?}"),
	})
}

/// What the rules need of the past, and what they expect of the mailbox by it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Expected {
	now: u64,
	stage: Stage,
	plan: Terms,
	/// The mailbox's wait time, in days, and a shorter one with the time from which it holds.
	wait: u32,
	shorter: Option<(u32, u64)>,
	/// The owner devices, the oldest first, with those removed.
	owners: Vec<(Who, Option<Removed>)>,
	/// What the logs hold that the mailbox has.
	shared: Option<Content>,
	own: Option<Content>,
	/// The member's place on the shared log's access list.
	member: Listing,
	/// The keys added to the shared log, each by the one that added it.
	added: BTreeMap<Who, Who>,
	/// The recovery code, while the mailbox keeps it.
	code: Option<Code>,
	/// The orders to destroy the mailbox and its content.
	close: Option<Due>,
	bad: Option<Due>,
	/// When the code last opened the mailbox for each device.
	joined: BTreeMap<Who, u64>,
	/// The guest passes that the mailbox knows, and whether each was presented; and whether the
	/// relay forwards for the one that presented one.
	passes: BTreeMap<Given, bool>,
	guest: bool,
}

/// The plan of a mailbox.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
struct Terms {
	/// Whether it keeps what comes, whether it forwards, and when it ends.
	keeps: bool,
	forwards: bool,
	ends: Option<u64>,
	/// Whether the operator set the end by hand, and it stands.
	by_hand: bool,
	/// The serial of the latest token that it took.
	serial: u64,
	/// Since when it keeps nothing, where the one before it kept what came.
	stopped: Option<u64>,
}

/// What a log holds of what devices upload.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Content {
	Nothing,
	Held,
	/// Nothing, as an order destroyed it.
	Destroyed,
}

/// A guest pass: which device was given it, and which of that device's it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Given(Who, u8);

impl Given {
	/// The pass itself. The mailbox makes a random one, in whose place this one is put, so that
	/// lives that come to the same state are seen to.
	fn pass(self) -> [u8; 16] {
		[self.0 as u8 * 16 + self.1; 16]
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Stage {
	Unopened,
	Kept,
	Gone,
}

/// The removal of an owner device: when the relay forgets it, and whether it may set the owner
/// devices until then.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Removed {
	until: u64,
	may_return: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Listing {
	Unknown,
	Listed,
	/// Removed, until the relay forgets it.
	Removed(u64),
}

/// Who gave the recovery code first, and who set the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Code {
	first: Who,
	by: Who,
}

/// An open order's time to destroy, or `None` for one that an objection stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Due(Option<u64>);

impl Expected {
	/// Of a mailbox that no token opened yet.
	fn unopened() -> Self {
		Self {
			now: start(),
			stage: Stage::Unopened,
			plan: Terms::default(),
			wait: RELAY_WAIT,
			shorter: None,
			owners: Vec::new(),
			shared: None,
			own: None,
			member: Listing::Unknown,
			added: BTreeMap::new(),
			code: None,
			close: None,
			bad: None,
			joined: BTreeMap::new(),
			passes: BTreeMap::new(),
			guest: false,
		}
	}

	fn owns(&self, who: Who) -> bool {
		self.owners.contains(&(who, None))
	}

	fn removal(&self, who: Who) -> Option<Removed> {
		self.owners
			.iter()
			.find(|(owner, _)| *owner == who)
			.and_then(|(_, removed)| *removed)
	}

	/// Whether a device may set the owner devices.
	fn may_set(&self, who: Who) -> bool {
		self.owns(who) || self.removal(who).is_some_and(|removed| removed.may_return)
	}

	/// Whether a device may add a key to the shared log: an owner device, or one on its list.
	fn may_add(&self, who: Who) -> bool {
		self.owns(who) || who == Member && self.member == Listing::Listed
	}

	/// Whether a device may use a log: an owner device any, and another the shared one, where
	/// the list names it or one that may add keys added its own.
	fn stands_in(&self, who: Who, log: Log) -> bool {
		self.owns(who)
			|| log == Shared && (self.may_add(who) || self.added.values().any(|key| *key == who))
	}

	fn stands(&self, who: Who) -> bool {
		self.stands_in(who, Shared)
	}

	/// Whether a device may read a log and object to the orders on it: also one removed.
	fn reads(&self, who: Who, log: Log) -> bool {
		self.stands_in(who, log)
			|| self.removal(who).is_some()
			|| log == Shared && who == Member && self.member != Listing::Unknown
	}

	/// Whether the mailbox answers a device's hello.
	fn knows(&self, who: Who) -> bool {
		self.reads(who, Shared)
	}

	fn ended(&self) -> bool {
		self.plan.ends.is_some_and(|ends| ends <= self.now)
	}

	/// Whether the plan lets the mailbox take anything.
	fn takes(&self) -> bool {
		self.stage == Stage::Kept && self.plan.keeps && !self.ended()
	}

	/// Whether the plan has the relay forward for the mailbox's replicas.
	fn forwards(&self) -> bool {
		self.plan.forwards && !self.ended()
	}

	const fn content(&self, log: Log) -> Option<Content> {
		match log {
			Shared => self.shared,
			Own => self.own,
		}
	}

	/// Whether an order hides what a log holds.
	const fn ordered(&self, log: Log) -> bool {
		self.close.is_some() || matches!(log, Shared) && self.bad.is_some()
	}

	/// Whether the mailbox lists what a log holds.
	const fn shows(&self, log: Log) -> bool {
		matches!(self.content(log), Some(Content::Held)) && !self.ordered(log)
	}

	/// Whether the mailbox holds anything that goes once its plan keeps nothing for long enough:
	/// what devices uploaded, also while an order hides it, or a recovery file.
	fn holds(&self) -> bool {
		[self.shared, self.own].contains(&Some(Content::Held)) || self.code.is_some()
	}

	/// The time until which a key that is removed now reads and objects, and at which what is
	/// ordered now is destroyed.
	fn waits_until(&self) -> u64 {
		self.now + u64::from(self.wait) * DAY
	}

	/// The pass that a device gets next.
	fn next_pass(&self, who: Who) -> Given {
		let mut passes = (0..).map(|n| Given(who, n));
		(passes.find(|pass| !self.passes.contains_key(pass))).expect("one is free")
	}

	/// The pass that a new device presents as `who`'s: one that nobody presented yet, if there
	/// is one.
	fn pass_of(&self, who: Who) -> Given {
		let mut passes = self.passes.iter();
		let given = passes.find(|(pass, presented)| pass.0 == who && !**presented);
		given.map_or(Given(who, 0), |(pass, _)| *pass)
	}

	fn order(&mut self, what: What) -> &mut Option<Due> {
		match what {
			What::Mailbox => &mut self.close,
			What::Content => &mut self.bad,
		}
	}

	/// Takes a step: whether the mailbox has to do what was asked, and the rule that says so.
	fn take(&mut self, step: Step) -> (bool, Rule) {
		if let Days(days) = step {
			self.pass(days * DAY);
			return (true, Rule::Destroys);
		}
		if let Present(who, token) = step
			&& self.stage == Stage::Unopened
			&& !token.plan().ended(self.now)
		{
			self.stage = Stage::Kept;
			self.owners.push((who, None));
			self.plan.set(token.plan(), false, token.serial(), self.now);
			return (true, Rule::OwnerDevices);
		}
		match self.stage {
			Stage::Unopened => return (false, Rule::Rights),
			Stage::Gone => return (false, Rule::Destroys),
			Stage::Kept => {}
		}
		match step {
			Present(..) | Renew(_) | Set(_) => self.take_plan(step),
			Owners(by, named) => (self.set_owners(by, named), Rule::OwnerDevices),
			File(..) | Join(_) => self.take_code(step),
			List(..) | AddLog(_) | AddKey(..) => self.take_list(step),
			Upload(who, log) => self.upload(who, log),
			Destroy(..) | Cancel(..) | Object(..) | Lift(..) | Wait(..) => self.take_order(step),
			Pass(_) | Guest(_) => self.take_pass(step),
			Days(_) => unreachable!("time passed above"),
		}
	}

	/// Takes a step that sets the recovery file or uses its code.
	fn take_code(&mut self, step: Step) -> (bool, Rule) {
		match step {
			File(by, _) if !self.owns(by) => (false, Rule::Rights),
			File(by, true) => {
				if !self.takes() {
					return (false, Rule::Takes);
				}
				let first = self.code.map_or(by, |code| code.first);
				self.code = Some(Code { first, by });
				(true, Rule::RecoveryCodes)
			}
			File(_, false) => {
				self.code = None;
				(true, Rule::Takes)
			}
			Join(who) => {
				if self.code.is_none() {
					return (false, Rule::RecoveryCodes);
				}
				if !self.owns(who) {
					self.owners.retain(|(owner, _)| *owner != who);
					self.owners.push((who, None));
				}
				self.joined.insert(who, self.now);
				(true, Rule::RecoveryCodes)
			}
			_ => unreachable!("a step without the code"),
		}
	}

	/// Takes a step that sets who may use a log.
	fn take_list(&mut self, step: Step) -> (bool, Rule) {
		match step {
			List(by, _) if !self.owns(by) => (false, Rule::Rights),
			List(_, named) => {
				self.shared.get_or_insert(Content::Nothing);
				self.member = match (named, self.member) {
					(true, _) => Listing::Listed,
					(false, Listing::Listed) => Listing::Removed(self.waits_until()),
					(false, before) => before,
				};
				self.added.clear();
				self.drop_dependent();
				(true, Rule::Rights)
			}
			AddLog(by) => {
				let may = self.owns(by);
				if may {
					self.own.get_or_insert(Content::Nothing);
				}
				(may, Rule::Rights)
			}
			AddKey(by, key) => {
				let may = self.shared.is_some() && self.may_add(by);
				if may {
					self.added.insert(by, key);
					self.drop_dependent();
				}
				(may, Rule::Rights)
			}
			_ => unreachable!("a step that sets no list"),
		}
	}

	/// Takes a step about destroy orders and the wait time.
	fn take_order(&mut self, step: Step) -> (bool, Rule) {
		match step {
			Object(who, _) if !self.knows(who) => (false, Rule::Rights),
			Object(_, what) => {
				if let Some(due) = self.order(what) {
					*due = Due(None);
				}
				(true, Rule::Rights)
			}
			Destroy(by, _) | Cancel(by, _) | Lift(by, _) | Wait(by, _) if !self.owns(by) => {
				(false, Rule::Rights)
			}
			// The mailbox takes no order that names nothing it holds.
			Destroy(_, What::Content) if self.shared != Some(Content::Held) => {
				(false, Rule::Destroys)
			}
			Destroy(_, what) => {
				let due = Due(Some(self.waits_until()));
				self.order(what).get_or_insert(due);
				(true, Rule::Destroys)
			}
			Cancel(_, what) => {
				*self.order(what) = None;
				(true, Rule::Destroys)
			}
			Lift(_, what) => {
				let due = Due(Some(self.waits_until()));
				if let Some(stopped @ Due(None)) = self.order(what) {
					*stopped = due;
				}
				(true, Rule::Destroys)
			}
			Wait(_, days) => {
				if days < self.wait {
					self.shorter = Some((days, self.waits_until()));
				} else {
					(self.wait, self.shorter) = (days, None);
				}
				(true, Rule::Destroys)
			}
			_ => unreachable!("a step about no order"),
		}
	}

	/// Takes a step about guest passes.
	fn take_pass(&mut self, step: Step) -> (bool, Rule) {
		match step {
			Pass(who) => {
				let gives = self.stands(who) && self.forwards() && self.close.is_none();
				if gives {
					self.passes.insert(self.next_pass(who), false);
				}
				(gives, Rule::GuestPasses)
			}
			Guest(who) => {
				let pass = self.pass_of(who);
				let works = self.passes.get(&pass) == Some(&false);
				if works {
					self.passes.insert(pass, true);
					self.guest = true;
				}
				(works, Rule::GuestPasses)
			}
			_ => unreachable!("a step about no pass"),
		}
	}

	/// A device uploads to a log.
	fn upload(&mut self, who: Who, log: Log) -> (bool, Rule) {
		let Some(content) = self.content(log).filter(|_| self.stands_in(who, log)) else {
			return (false, Rule::Rights);
		};
		if !self.takes() {
			return (false, Rule::Takes);
		}
		if self.ordered(log) || content == Content::Destroyed {
			return (false, Rule::Destroys);
		}
		match log {
			Shared => self.shared = Some(Content::Held),
			Own => self.own = Some(Content::Held),
		}
		(true, Rule::Destroys)
	}

	/// Takes a step that may change the plan of a mailbox that the relay keeps.
	fn take_plan(&mut self, step: Step) -> (bool, Rule) {
		let (plan, now) = (self.plan.plan(), self.now);
		match step {
			Present(_, token) | Renew(token) if token.plan().ended(self.now) => (false, Rule::Plan),
			Present(who, _) if !self.owns(who) => (false, Rule::Plan),
			Present(_, token) => {
				if token.serial() > self.plan.serial && !self.plan.by_hand {
					self.plan.set(token.plan(), false, token.serial(), now);
				}
				(true, Rule::Plan)
			}
			Renew(token) => {
				let later = token.serial() > self.plan.serial;
				if later {
					self.plan.set(token.plan(), false, token.serial(), now);
				}
				(later, Rule::Plan)
			}
			Set(by_hand) => {
				let (plan, end_by_hand) = match by_hand {
					ByHand::Ends => {
						let ends = Some(now);
						(Plan { ends, ..plan }, true)
					}
					ByHand::Lasts => (Plan { ends: None, ..plan }, false),
					ByHand::KeepsNothing | ByHand::Keeps => (
						Plan {
							storage: (by_hand == ByHand::Keeps).then_some(STORAGE),
							forwards: true,
							..plan
						},
						self.plan.by_hand,
					),
				};
				self.plan.set(plan, end_by_hand, self.plan.serial, now);
				(true, Rule::Plan)
			}
			_ => unreachable!("a step that changes no plan"),
		}
	}

	/// Sets the owner devices to `named`, as `by` asks, which names itself first or not at all;
	/// whether it may.
	fn set_owners(&mut self, by: Who, named: &[Who]) -> bool {
		if !self.may_set(by) {
			return false;
		}
		let until = self.waits_until();
		// The older ones come first.
		let mut older = true;
		for (owner, removed) in &mut self.owners {
			if *owner == by {
				older = false;
			}
			if named.contains(owner) {
				*removed = None;
				continue;
			}
			match removed {
				None => {
					*removed = Some(Removed {
						until,
						may_return: older,
					});
				}
				// An older device than the removed one leaves it out too: that is final.
				Some(removed) if !older && *owner != by => removed.may_return = false,
				Some(_) => {}
			}
		}
		for who in named {
			if !self.owns(*who) {
				self.owners.push((*who, None));
			}
		}
		self.drop_dependent();
		true
	}

	/// What hung on a key goes once the key no longer stands: the keys that it added, then the
	/// guest passes that nobody presented, and the recovery code.
	fn drop_dependent(&mut self) {
		let mut added = std::mem::take(&mut self.added);
		added.retain(|by, _| self.may_add(*by));
		self.added = added;
		let mut passes = std::mem::take(&mut self.passes);
		passes.retain(|pass, presented| *presented || self.stands(pass.0));
		self.passes = passes;
		self.keep_code();
	}

	/// The code goes once neither the device that gave it first nor the one that set the file
	/// may set the owner devices. Where only the latter may, the code is its own from then on.
	fn keep_code(&mut self) {
		self.code = self.code.and_then(|Code { first, by }| {
			if self.may_set(first) {
				Some(Code { first, by })
			} else {
				self.may_set(by).then_some(Code { first: by, by })
			}
		});
	}

	/// Time passes: what was due goes, and the relay forgets the keys removed long enough ago.
	fn pass(&mut self, millis: u64) {
		self.now += millis;
		let now = self.now;
		if self.stage != Stage::Kept {
			return;
		}
		let due = |order: Option<Due>| order.is_some_and(|due| due.0.is_some_and(|due| due <= now));
		let waited = |since: Option<u64>| since.is_some_and(|since| since + WAIT <= now);
		if due(self.close) || waited(self.plan.ends) {
			*self = Self {
				now,
				stage: Stage::Gone,
				..Self::unopened()
			};
			return;
		}
		if due(self.bad) {
			(self.shared, self.bad) = (Some(Content::Destroyed), None);
		}
		if waited(self.plan.stopped) {
			for content in [&mut self.shared, &mut self.own].into_iter().flatten() {
				if *content == Content::Held {
					*content = Content::Nothing;
				}
			}
			(self.code, self.plan.stopped) = (None, None);
		}
		if let Some((days, from)) = self.shorter
			&& from <= now
		{
			(self.wait, self.shorter) = (days, None);
		}
		// A pass works for an hour, and a guest is forwarded for one.
		self.passes.clear();
		self.guest = false;
		self.owners
			.retain(|(_, removed)| removed.is_none_or(|removed| removed.until > now));
		if matches!(self.member, Listing::Removed(until) if until <= now) {
			self.member = Listing::Unknown;
		}
		self.joined.retain(|_, at| *at + JOIN_LIFETIME > now);
		self.keep_code();
	}
}

impl Terms {
	fn plan(self) -> Plan {
		Plan {
			storage: self.keeps.then_some(STORAGE),
			forwards: self.forwards,
			ends: self.ends,
		}
	}

	fn set(&mut self, plan: Plan, by_hand: bool, serial: u64, now: u64) {
		let keeps = plan.storage.is_some();
		let stopped = if keeps {
			None
		} else if self.keeps {
			Some(now)
		} else {
			self.stopped
		};
		*self = Self {
			keeps,
			forwards: plan.forwards,
			ends: plan.ends,
			by_hand,
			serial,
			stopped,
		};
	}
}

/// A log, and what a device uploads to it: its first change, a wrapped record key, and the
/// wrapped key of a blob with the blob.
struct Uploaded {
	space: SpaceId,
	change: Parcel,
	record_key: (StatementId, WrappedKey),
	blob_key: (Hash, WrappedBlobKey),
	blob: Vec<u8>,
}

impl Uploaded {
	fn new(by: &SigningKey, rng: &mut TestRng) -> Self {
		let space = rng.space_id();
		let keys = SpaceKeys::new(0, rng.key());
		let mut draft = Draft::new([], Timestamp::new(start() - DAY, 0), Payload::default());
		draft.kind = Kind::Governing;
		let change = Change::create(space, &keys, by, &draft, rng);
		let blob = rng.bytes::<32>().to_vec();
		Self {
			space,
			// Without a wrapped key, of which the mailbox would keep one from each device.
			change: Parcel {
				keys: Vec::<WrappedChangeKey>::new(),
				..change
			},
			record_key: (rng.statement_id(), wrapped(rng)),
			blob_key: (Hash::of(&blob), wrapped(rng)),
			blob,
		}
	}

	fn offer(&self) -> MailboxOffer {
		MailboxOffer {
			sealed: self.blob_key.0,
			size: sized(self.blob.len() as u64),
			kept: true,
		}
	}

	/// The items that it is made of, for an order that names them as bad.
	fn items(&self) -> Vec<[u8; 32]> {
		let change = |complete| Holding::Change {
			id: self.change.id(),
			millis: 0,
			depth: 0,
			complete,
		};
		let record_key = Holding::RecordKey {
			statement: self.record_key.0,
			key: self.record_key.1.clone(),
		};
		let blob_key = Holding::BlobKey {
			sealed: self.blob_key.0,
			key: self.blob_key.1.clone(),
		};
		[change(true), change(false), record_key, blob_key]
			.iter()
			.map(item_id)
			.collect()
	}
}

/// Who and what takes part: the same in every life, so that lives that come to the same state
/// are seen to.
struct Cast {
	devices: BTreeMap<Who, (SigningKey, [u8; 32])>,
	relay: [u8; 32],
	tokens: [Token; 3],
	mailbox: MailboxId,
	shared: Uploaded,
	own: Uploaded,
	/// The endpoint of the new device that presents guest passes.
	guest: [u8; 32],
	code: KeyId,
	/// Another mailbox of the relay's, and the token that opens it.
	other: (MailboxId, Token),
}

impl Cast {
	fn new() -> Self {
		let mut rng = TestRng::new("every short life of a mailbox");
		let devices: BTreeMap<Who, _> = ALL
			.into_iter()
			.map(|who| (who, (rng.signing_key(), rng.bytes())))
			.collect();
		let signing = Ed25519SigningKey::from_bytes(&rng.bytes());
		let relay = *signing.verifying_key().as_bytes();
		let mailbox = MailboxId::from_random_bytes(rng.bytes());
		let other = MailboxId::from_random_bytes(rng.bytes());
		let far = start() + 1_000 * DAY;
		let tokens = [First, Later, Latest].map(|token| {
			Token::sign_plan(&signing, &relay, mailbox, token.serial(), token.plan(), far)
		});
		// The other mailbox does not forward, so that the relay forwards by this one alone.
		let quiet = Plan {
			storage: Some(STORAGE),
			forwards: false,
			ends: None,
		};
		Self {
			relay,
			tokens,
			mailbox,
			shared: Uploaded::new(&devices[&Computer].0, &mut rng),
			own: Uploaded::new(&devices[&Computer].0, &mut rng),
			guest: rng.bytes(),
			code: KeyId::from_bytes(rng.bytes()),
			other: (
				other,
				Token::sign_plan(&signing, &relay, other, 1, quiet, far),
			),
			devices,
		}
	}

	fn id(&self, who: Who) -> KeyId {
		self.devices[&who].0.id()
	}

	fn ids(&self, named: &[Who]) -> Vec<KeyId> {
		named.iter().map(|who| self.id(*who)).collect()
	}

	fn caller(&self, mailbox: MailboxId, who: Who) -> Caller {
		let (key, endpoint) = &self.devices[&who];
		Caller {
			mailbox,
			key: key.short_key(),
			endpoint: *endpoint,
		}
	}

	fn token(&self, token: Signed) -> &Token {
		&self.tokens[usize::try_from(token.serial() - 1).expect("one of three")]
	}

	const fn log(&self, log: Log) -> &Uploaded {
		match log {
			Shared => &self.shared,
			Own => &self.own,
		}
	}

	fn file(&self) -> RecoveryCopy {
		RecoveryCopy {
			keys: vec![self.code],
			file: b"file".to_vec(),
		}
	}

	fn order(&self, what: What) -> Order {
		match what {
			What::Mailbox => Order::Close,
			What::Content => Order::BadItems {
				log: self.shared.space,
				items: self.shared.items(),
			},
		}
	}
}

/// The rows of a table.
type Rows = Vec<Vec<Value>>;

/// A state of the store: the relay's clock, and all that its database holds; with what is
/// expected of it.
#[derive(Clone)]
struct State {
	tables: Vec<Arc<Rows>>,
	expected: Expected,
}

/// The bytes of what is hashed, to hash them by BLAKE3, so that no two states are taken for one.
#[derive(Default)]
struct Bytes(Vec<u8>);

impl Hasher for Bytes {
	fn write(&mut self, bytes: &[u8]) {
		self.0.extend_from_slice(bytes);
	}

	fn finish(&self) -> u64 {
		0
	}
}

impl State {
	/// The hash of the state, with the time and what is expected of it.
	fn key(&self) -> Hash {
		let mut bytes = Bytes::default();
		self.expected.hash(&mut bytes);
		for table in &self.tables {
			bytes.write_usize(table.len());
			for value in table.iter().flatten() {
				match value {
					Value::Null => bytes.write_u8(0),
					Value::Integer(number) => (1_u8, number).hash(&mut bytes),
					Value::Real(number) => (2_u8, number.to_bits()).hash(&mut bytes),
					Value::Text(text) => (3_u8, text).hash(&mut bytes),
					Value::Blob(blob) => (4_u8, blob).hash(&mut bytes),
				}
			}
		}
		Hash::of(&bytes.0)
	}
}

/// The tables that no state holds: what each replica uploaded today, and the use that the
/// operator reads. They only keep uploads from a limit that no case comes near.
const LEFT_OUT: [&str; 2] = ["uploads", "usage"];

/// The tables whose rows are the relay's own, and no mailbox's.
const OF_THE_RELAY: [&str; 5] = ["endpoints", "guests", "issuers", "marked", "objects_out"];

/// Whose the rows of a table are, by the column that says so.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Whose {
	/// A mailbox's, which this column names.
	Mailbox(usize),
	/// A log's, whose number in the table `logs` this column holds.
	Log(usize),
	/// The relay's.
	Relay,
}

impl Whose {
	/// Those of a table with these columns.
	fn of(table: &str, columns: &[String]) -> Self {
		let place = |name: &str| columns.iter().position(|column| column == name);
		let whose = (place("mailbox").map(Self::Mailbox))
			.or_else(|| place("log").map(Self::Log))
			.unwrap_or(Self::Relay);
		assert_eq!(
			whose == Self::Relay,
			OF_THE_RELAY.contains(&table),
			"whose are the rows of the table {table}?"
		);
		whose
	}
}

/// A relay's mailboxes in a folder, which one thread takes from state to state.
struct Relay<'a> {
	cast: &'a Cast,
	store: MailboxStore,
	clock: TestClock,
	/// The store's database, read and set beside the store.
	db: Connection,
	tables: Vec<String>,
	/// Whose the rows of each table are.
	whose: Vec<Whose>,
	/// What the tables hold now.
	holds: Vec<Arc<Rows>>,
	/// SQLite's number of the database's version, which the store's writes change and those
	/// beside it do not; and whether the store wrote since the last state was set.
	version: i64,
	wrote: bool,
	/// How often a state was set.
	puts: usize,
	/// What they hold before anything happens: the other mailbox alone, whose logs have these
	/// numbers.
	other: Vec<Arc<Rows>>,
	other_logs: Vec<Value>,
}

impl<'a> Relay<'a> {
	/// A relay with the other mailbox alone.
	fn new(cast: &'a Cast, name: &str) -> Self {
		let clock = TestClock::at(start());
		let folder = folder(name);
		let store = mailboxes(&folder, Settings::default(), &clock).expect("opens");
		let db = Connection::open(folder.join(DATABASE)).expect("opens");
		db.set_prepared_statement_cache_capacity(200);
		// Nothing here has to outlast a power cut, so this connection waits for no disk. It
		// writes the journal back before the store would, which does wait ([`Relay::go`]).
		db.pragma_update(None, "synchronous", "OFF").expect("sets");
		db.pragma_update(None, "wal_autocheckpoint", 0)
			.expect("sets");
		let tables: Vec<String> = db
			.prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
			.and_then(|mut query| query.query_map([], |row| row.get(0))?.collect())
			.expect("lists the tables");
		for name in LEFT_OUT {
			assert!(tables.iter().any(|table| table == name), "no table {name}");
		}
		let tables: Vec<String> = tables
			.into_iter()
			.filter(|table| !LEFT_OUT.contains(&table.as_str()))
			.collect();
		let whose = (tables.iter())
			.map(|table| Whose::of(table, &columns(&db, table)))
			.collect();
		let mut relay = Self {
			cast,
			store,
			clock,
			db,
			tables,
			whose,
			holds: Vec::new(),
			version: 0,
			wrote: true,
			puts: 0,
			other: Vec::new(),
			other_logs: Vec::new(),
		};
		relay.open_other().expect("opens the other mailbox");
		relay.look();
		relay.other.clone_from(&relay.holds);
		let logs = relay.place("logs");
		assert_eq!(columns(&relay.db, "logs")[0], "id");
		relay.other_logs = (relay.other[logs].iter())
			.map(|row| row[0].clone())
			.collect();
		assert_eq!(relay.other_logs.len(), 2, "the other mailbox's logs");
		relay
	}

	/// The place of a table among those that a state holds.
	fn place(&self, table: &str) -> usize {
		let mut tables = self.tables.iter();
		tables.position(|name| name == table).expect("a table")
	}

	/// Opens the other mailbox. Every device is an owner device there and said hello, so the
	/// relay knows the endpoint of each. It holds the same content, a file for the same code,
	/// and an order of the same number as the first here, which an objection stopped.
	fn open_other(&mut self) -> Result<(), MailboxError> {
		let (cast, mailbox) = (self.cast, self.cast.other.0);
		let owner = cast.caller(mailbox, Computer);
		assert!(self.store.open(&cast.other.1, &owner)?);
		let done = "an owner device may";
		(self.store.set_owners(&owner, &cast.ids(&ALL))?).expect(done);
		for log in [&cast.shared, &cast.own] {
			let list = [cast.id(Member)];
			(self
				.store
				.set_log(&owner, log.space, log.change.id(), &list)?)
			.expect(done);
		}
		for who in ALL {
			let caller = cast.caller(mailbox, who);
			assert!(self.store.welcome(&caller)?.is_some());
		}
		assert!(
			self.upload(&owner, &cast.shared)?
				.iter()
				.all(|taken| *taken)
		);
		(self.store.set_recovery(&owner, Some(&cast.file()))?).expect(done);
		let order = Order::RemoveLog {
			log: cast.own.space,
		};
		let number = (self.store.order(&owner, &order)?).expect(done);
		assert_eq!(number, Some(1));
		(self.store.object(&owner, 1)?).expect(done);
		Ok(())
	}

	/// All that the database holds. A table that holds what it held is the same one.
	fn read(&self) -> Vec<Arc<Rows>> {
		let rows = |table: &str| -> rusqlite::Result<Rows> {
			let mut query = self.db.prepare_cached(&format!("SELECT * FROM {table}"))?;
			let columns = query.column_count();
			query
				.query_map([], |row| {
					(0..columns).map(|column| row.get(column)).collect()
				})?
				.collect()
		};
		self.tables
			.iter()
			.enumerate()
			.map(|(n, table)| {
				let rows = rows(table).expect("reads a table");
				match self.holds.get(n) {
					Some(before) if **before == rows => before.clone(),
					_ => Arc::new(rows),
				}
			})
			.collect()
	}

	/// The state that the store is in, with what is expected of it.
	fn state(&self, expected: Expected) -> State {
		State {
			tables: self.holds.clone(),
			expected,
		}
	}

	/// Notes what the database holds after a step.
	fn look(&mut self) {
		let version = (self.db.prepare_cached("PRAGMA data_version"))
			.and_then(|mut query| query.query_row([], |row| row.get(0)))
			.expect("reads the version");
		if version != self.version {
			self.version = version;
			self.wrote = true;
			self.holds = self.read();
		}
	}

	/// Puts the store into `state`.
	fn go(&mut self, state: &State) {
		self.clock.set(state.expected.now);
		let mut held = self.holds.iter().zip(&state.tables);
		if !self.wrote && held.all(|(held, table)| Arc::ptr_eq(held, table)) {
			return;
		}
		self.puts += 1;
		let put = |relay: &mut Self| -> rusqlite::Result<()> {
			// Written back here, the journal begins anew with the transaction below.
			if relay.puts.is_multiple_of(10) {
				(relay.db).query_row("PRAGMA wal_checkpoint", [], |_| Ok(()))?;
			}
			let transaction = relay.db.unchecked_transaction()?;
			for table in LEFT_OUT {
				(transaction.prepare_cached(&format!("DELETE FROM {table}"))?).execute([])?;
			}
			for (n, table) in relay.tables.iter().enumerate() {
				let rows = &state.tables[n];
				if Arc::ptr_eq(&relay.holds[n], rows) {
					continue;
				}
				(transaction.prepare_cached(&format!("DELETE FROM {table}"))?).execute([])?;
				let Some(columns) = rows.first().map(Vec::len) else {
					continue;
				};
				let places = vec!["?"; columns].join(", ");
				let mut insert = transaction
					.prepare_cached(&format!("INSERT INTO {table} VALUES ({places})"))?;
				for row in rows.iter() {
					insert.execute(rusqlite::params_from_iter(row))?;
				}
			}
			transaction.commit()
		};
		put(self).expect("sets the database");
		self.holds.clone_from(&state.tables);
		self.wrote = false;
	}

	/// Sends what a device uploads to a log, and offers the blob: whether the mailbox took each.
	fn upload(&mut self, caller: &Caller, to: &Uploaded) -> Result<[bool; 4], MailboxError> {
		let ((sealed, blob_key), space) = (to.blob_key.clone(), to.space);
		let (statement, record_key) = to.record_key.clone();
		let store = &mut self.store;
		let change = store.receive_change(caller, space, to.change.clone(), false)?;
		let record_key = store.receive_record_key(caller, space, statement, record_key)?;
		let blob_key = store.receive_blob_key(caller, space, sealed, blob_key)?;
		let offers = store.takes_blobs(caller, space, &[to.offer()])?;
		Ok([change, record_key, blob_key, offers == [Some(0)]])
	}

	/// The number of the order to destroy `what`, or one that no order has.
	fn number(&self, what: What) -> Result<u64, MailboxError> {
		let order = self.cast.order(what);
		let orders = self.store.orders_of(self.cast.mailbox)?;
		Ok(orders
			.iter()
			.find(|state| state.order == order)
			.map_or(1_000, |state| state.number))
	}

	/// Has the store take a step, `before` which that was expected: whether it did what was
	/// asked. The checks of a token's time come first, as the relay makes them before it asks
	/// the store.
	fn take(&mut self, before: &Expected, step: Step) -> Result<bool, MailboxError> {
		let cast = self.cast;
		let mailbox = cast.mailbox;
		let caller = |who| cast.caller(mailbox, who);
		let store = &mut self.store;
		Ok(match step {
			Present(who, token) => {
				let token = cast.token(token);
				token.works_at(store.time()) && store.open(token, &caller(who))?
			}
			Renew(token) => store.renew(cast.token(token), &cast.relay)? == Renewal::Renewed,
			Set(by_hand) => {
				let Some(plan) = store.plan(mailbox)? else {
					return Ok(false);
				};
				let ends = (by_hand == ByHand::Ends).then(|| store.time());
				match by_hand {
					ByHand::Ends | ByHand::Lasts => {
						store.set_plan(mailbox, &Plan { ends, ..plan })?
					}
					ByHand::KeepsNothing => store.set_terms(mailbox, None, true)?,
					ByHand::Keeps => store.set_terms(mailbox, Some(STORAGE), true)?,
				}
			}
			Owners(who, named) => store.set_owners(&caller(who), &cast.ids(named))?.is_ok(),
			File(who, named) => {
				let file = named.then(|| cast.file());
				store.set_recovery(&caller(who), file.as_ref())?.is_ok()
			}
			Join(who) => store.recover(&caller(who), &cast.code)?.is_ok(),
			List(who, named) => {
				let list = if named { cast.ids(&[Member]) } else { vec![] };
				let (log, first) = (cast.shared.space, cast.shared.change.id());
				store.set_log(&caller(who), log, first, &list)?.is_ok()
			}
			AddLog(who) => {
				let (log, first) = (cast.own.space, cast.own.change.id());
				store.set_log(&caller(who), log, first, &[])?.is_ok()
			}
			AddKey(who, key) => {
				let log = cast.shared.space;
				store.add_key(&caller(who), log, cast.id(key))?.is_ok()
			}
			Destroy(who, what) => {
				let number = store.order(&caller(who), &cast.order(what))?;
				number.is_ok_and(|number| number.is_some())
			}
			Cancel(who, what) => {
				let number = self.number(what)?;
				self.store.cancel(&caller(who), number)?.is_ok()
			}
			Object(who, what) => {
				let number = self.number(what)?;
				self.store.object(&caller(who), number)?.is_ok()
			}
			Lift(who, what) => {
				let number = self.number(what)?;
				self.store.lift(&caller(who), number)?.is_ok()
			}
			Wait(who, days) => store.set_wait(&caller(who), days)?.is_ok(),
			Pass(who) => {
				let Ok(given) = store.guest_pass(&caller(who))? else {
					return Ok(false);
				};
				let named = before.next_pass(who).pass();
				self.db
					.prepare_cached("UPDATE passes SET pass = ?1 WHERE pass = ?2")?
					.execute([named, given.pass])?;
				true
			}
			Guest(who) => {
				let pass = before.pass_of(who).pass();
				store.present(&pass, &cast.guest)?.is_some()
			}
			Days(days) => {
				self.clock.advance(days * DAY);
				self.store.tick(self.clock.now())?;
				true
			}
			Upload(..) => unreachable!("an upload is checked apart"),
		})
	}

	/// Takes `step` from `state`, which the store is in, and holds the store to the rules: the
	/// state after it.
	fn try_step(&mut self, state: &State, step: Step) -> Result<State, Broken> {
		let mut expected = state.expected.clone();
		let (done, rule) = expected.take(step);
		if let Upload(who, log) = step {
			let caller = self.cast.caller(self.cast.mailbox, who);
			let to = self.cast.log(log);
			let new = done && state.expected.content(log) != Some(Content::Held);
			let taken = self.upload(&caller, to)?;
			let what = "whether it took the change, the two keys and the blob's offer";
			same(rule, what, &taken, &[new, new, new, done])?;
			if !done {
				// Nor does it take the blob's bytes, where a device sends them all the same.
				let (offer, mut bytes) = (to.offer(), to.blob.as_slice());
				let whole =
					(self.store).receive_blob_from(&caller, to.space, &offer, 0, &mut bytes)?;
				same(rule, "whether it took the blob", &whole, &false)?;
			}
		} else {
			let found = self.take(&state.expected, step)?;
			same(rule, "whether it did so", &found, &done)?;
		}
		self.look();
		if !done {
			for (n, table) in self.tables.iter().enumerate() {
				let what = format!("the table {table}");
				same(Rule::Refusals, &what, &self.holds[n], &state.tables[n])?;
			}
		}
		self.check_other()?;
		Ok(self.state(expected))
	}

	/// Whether a row of the table at `place` belongs to the other mailbox, or to the relay and
	/// not to this mailbox's guest.
	fn is_of_others(&self, place: usize, row: &[Value]) -> bool {
		let is = |value: &Value, bytes: &[u8]| matches!(value, Value::Blob(blob) if blob == bytes);
		match self.whose[place] {
			Whose::Mailbox(column) => is(&row[column], self.cast.other.0.as_bytes()),
			Whose::Log(column) => self.other_logs.contains(&row[column]),
			Whose::Relay => !row.iter().any(|value| is(value, &self.cast.guest)),
		}
	}

	/// Holds the rows of the other mailbox, and those of the relay, to rule 8: they are those
	/// that were there before anything happened. And nothing counts as its use.
	fn check_other(&self) -> Result<(), Broken> {
		for (n, before) in self.other.iter().enumerate() {
			if Arc::ptr_eq(before, &self.holds[n]) {
				continue;
			}
			let rows = || (self.holds[n].iter()).filter(|row| self.is_of_others(n, row));
			if !rows().eq(before.iter()) {
				let what = format!("the other mailbox in the table {}", self.tables[n]);
				let (rows, before) = (rows().collect(), before.iter().collect());
				same::<Vec<_>>(Rule::OtherMailboxes, &what, &rows, &before)?;
			}
		}
		if self.wrote {
			for table in LEFT_OUT {
				let sql = format!("SELECT COUNT(*) FROM {table} WHERE mailbox = ?1");
				let rows: u64 = (self.db.prepare_cached(&sql))
					.and_then(|mut query| {
						query.query_row([self.cast.other.0.as_bytes()], |row| row.get(0))
					})
					.expect("counts the rows");
				let what = format!("the other mailbox's rows in the table {table}");
				same(Rule::OtherMailboxes, &what, &rows, &0)?;
			}
		}
		Ok(())
	}

	/// Holds what the store tells of its state to the rules.
	fn check(&mut self, expected: &Expected) -> Result<(), Broken> {
		let (cast, mailbox) = (self.cast, self.cast.mailbox);
		let kept = expected.stage == Stage::Kept;
		let plan = self.store.plan(mailbox)?;
		same(Rule::Destroys, "the relay keeps it", &plan.is_some(), &kept)?;
		same(
			Rule::Plan,
			"the plan",
			&plan,
			&kept.then(|| expected.plan.plan()),
		)?;
		for who in ALL {
			let caller = cast.caller(mailbox, who);
			let access = self.store.access(&caller)?;
			let what = format!("the mailbox answers {who}");
			same(Rule::Rights, &what, &access.is_some(), &expected.knows(who))?;
			let forwards = self.store.forwards(&caller.endpoint)?;
			let expected_forwards = expected.stands(who) && expected.forwards();
			let what = format!("the relay forwards for {who}");
			same(Rule::Rights, &what, &forwards, &expected_forwards)?;
			let Some(access) = access else {
				continue;
			};
			let what = format!("{who} is an owner device, or may set them");
			let found = (access.owner, access.owner || access.may_return);
			let owner = (expected.owns(who), expected.may_set(who));
			same(Rule::OwnerDevices, &what, &found, &owner)?;
			let logs = |may: &dyn Fn(Log) -> bool| {
				let logs = [Shared, Own].into_iter();
				let mut logs: Vec<_> = logs
					.filter(|log| expected.content(*log).is_some() && may(*log))
					.map(|log| cast.log(log).space)
					.collect();
				logs.sort_unstable();
				logs
			};
			let what = format!("the logs that {who} reads, and may send to");
			let expected_logs = (
				logs(&|log| expected.reads(who, log)),
				logs(&|log| expected.stands_in(who, log)),
			);
			same(
				Rule::Rights,
				&what,
				&(access.logs, access.stands),
				&expected_logs,
			)?;
			same(Rule::Takes, "it takes", &access.takes, &expected.takes())?;
		}
		let guest = self.store.forwards(&cast.guest)?;
		let what = "the relay forwards for the new device";
		same(Rule::GuestPasses, what, &guest, &expected.guest)?;
		let found = self.store.find(&cast.code)?;
		let opens = found.iter().any(|found| found.mailbox == mailbox);
		let code = expected.code.is_some();
		same(Rule::RecoveryCodes, "the code opens it", &opens, &code)?;
		if kept {
			self.check_state(expected)
		} else {
			Ok(())
		}
	}

	/// Holds the state that the mailbox gives its owner devices, and what it lists, to the rules.
	fn check_state(&mut self, expected: &Expected) -> Result<(), Broken> {
		let cast = self.cast;
		let standing: Vec<Who> = (expected.owners.iter())
			.filter(|(_, removed)| removed.is_none())
			.map(|(who, _)| *who)
			.collect();
		let caller = cast.caller(cast.mailbox, standing[0]);
		let access = self.store.access(&caller)?.unwrap_or_default();
		let state = self.store.state(&caller, &access)?;
		let what = "the owner devices, the oldest first";
		let owners = cast.ids(&standing);
		same(Rule::OwnerDevices, what, &state.owners, &owners)?;
		check_keys(cast, expected, &state)?;
		check_orders(cast, expected, &state)?;
		for log in [Shared, Own] {
			let listed = self.store.listed(&caller, cast.log(log).space)?;
			let found = [
				listed.whole.len(),
				listed.record_keys.len(),
				listed.blob_keys.len(),
			];
			let shows = [usize::from(expected.shows(log)); 3];
			let what = format!("how many changes and keys the {log:?} log lists");
			same(Rule::Destroys, &what, &found, &shows)?;
		}
		Ok(())
	}
}

/// Holds what the state says of keys to the rules: those removed, those of the shared log, and
/// the recovery code's.
fn check_keys(cast: &Cast, expected: &Expected, state: &MailboxState) -> Result<(), Broken> {
	let mut leaving: Vec<_> = (expected.owners.iter())
		.filter_map(|(who, removed)| {
			removed.map(|removed| (cast.id(*who), removed.until, removed.may_return))
		})
		.collect();
	leaving.sort_unstable();
	let found: Vec<_> = (state.leaving.iter())
		.map(|leaving| (leaving.key, leaving.until, leaving.older))
		.collect();
	same(Rule::OwnerDevices, "those removed", &found, &leaving)?;

	let shared = (state.logs.iter()).find(|log| log.log == cast.shared.space);
	let found = shared.map(|log| {
		let added: Vec<_> = log
			.added
			.iter()
			.map(|added| (added.key, added.by))
			.collect();
		let leaving: Vec<_> = (log.leaving.iter())
			.map(|key| (key.key, key.until))
			.collect();
		(log.list.clone(), added, leaving)
	});
	let lists = expected.shared.map(|_| {
		let mut added: Vec<_> = (expected.added.iter())
			.map(|(by, key)| (cast.id(*key), cast.id(*by)))
			.collect();
		added.sort_unstable();
		let member = cast.id(Member);
		let (list, leaving) = match expected.member {
			Listing::Unknown => (vec![], vec![]),
			Listing::Listed => (vec![member], vec![]),
			Listing::Removed(until) => (vec![], vec![(member, until)]),
		};
		(list, added, leaving)
	});
	let what = "the shared log's list, the keys added to it and those removed";
	same(Rule::Rights, what, &found, &lists)?;

	let recovery = state.recovery.clone().unwrap_or_default();
	let by = expected.code.map(|code| cast.id(code.by));
	let codes = Vec::from_iter(by.map(|_| cast.code));
	let what = "the codes of the recovery file, and who set it";
	let found = (recovery.keys, recovery.by);
	same(Rule::RecoveryCodes, what, &found, &(codes, by))?;
	let found: Vec<_> = (recovery.joins.iter())
		.map(|join| (join.key, join.recovery, join.at))
		.collect();
	let mut joins: Vec<_> = (expected.joined.iter())
		.map(|(who, at)| (cast.id(*who), cast.code, *at))
		.collect();
	// Those of one time come by their keys.
	joins.sort_by_key(|(key, _, at)| (Reverse(*at), *key));
	let what = "whom the code opened it for, and when, the newest first";
	same(Rule::Notes, what, &found, &joins)
}

/// Holds what the state says of what goes, and when, to the rules.
fn check_orders(cast: &Cast, expected: &Expected, state: &MailboxState) -> Result<(), Broken> {
	let order = |what: What| {
		let order = cast.order(what);
		let mut orders = state.orders.iter();
		(orders.find(|state| state.order == order)).map(|state| Due(state.due))
	};
	let found = (
		order(What::Mailbox),
		order(What::Content),
		state.orders.len(),
	);
	let orders = usize::from(expected.close.is_some()) + usize::from(expected.bad.is_some());
	let due = (expected.close, expected.bad, orders);
	same(Rule::Destroys, "when the orders are due", &found, &due)?;
	same(Rule::Destroys, "the wait time", &state.wait, &expected.wait)?;
	let ends = expected.plan.ends.filter(|_| expected.ended());
	let destroys = ends.map(|ends| ends + WAIT);
	let what = "when it is destroyed";
	same(Rule::Destroys, what, &state.destroys, &destroys)?;
	let stopped = expected.plan.stopped.filter(|_| expected.holds());
	let empties = stopped.map(|stopped| stopped + WAIT);
	let what = "when it is emptied";
	same(Rule::Destroys, what, &state.empties, &empties)
}

/// The names of a table's columns.
fn columns(db: &Connection, table: &str) -> Vec<String> {
	let query = db
		.prepare(&format!("SELECT * FROM {table}"))
		.expect("reads");
	query.column_names().map(str::to_owned).collect()
}

/// How a state came to be: by the steps of a beginning, or by one from the state before it.
#[derive(Clone, Copy)]
enum Came {
	Beginning(&'static [Step]),
	From(usize, Step),
}

/// A state that a step led to.
struct Found {
	step: Step,
	key: Hash,
	state: State,
}

/// Tries every step in `state`, and gives each state that they lead to and that is not among
/// `seen`; or the step that broke a rule.
fn try_all(
	relay: &mut Relay<'_>,
	steps: &[Step],
	state: &State,
	seen: &HashSet<Hash>,
) -> Result<Vec<Found>, (Step, Broken)> {
	let mut new: Vec<Found> = Vec::new();
	for &step in steps {
		relay.go(state);
		let state = (relay.try_step(state, step)).map_err(|broken| (step, broken))?;
		let key = state.key();
		if !seen.contains(&key) && new.iter().all(|found| found.key != key) {
			new.push(Found { step, key, state });
		}
	}
	Ok(new)
}

/// Does `work` for each of `items`, which the threads of `relays` share, and gives what came of
/// each in the order of the items, so that every run finds the same.
fn share<T: Sync, R: Send>(
	relays: &mut [Relay<'_>],
	items: &[T],
	work: impl Fn(&mut Relay<'_>, &T) -> R + Sync,
) -> Vec<R> {
	let turn = AtomicUsize::new(0);
	let mut done: Vec<(usize, R)> = std::thread::scope(|scope| {
		let (turn, work) = (&turn, &work);
		let threads: Vec<_> = relays
			.iter_mut()
			.map(|relay| {
				scope.spawn(move || {
					let mut done = Vec::new();
					loop {
						let n = turn.fetch_add(1, Ordering::Relaxed);
						let Some(item) = items.get(n) else {
							return done;
						};
						done.push((n, work(relay, item)));
					}
				})
			})
			.collect();
		(threads.into_iter())
			.flat_map(|thread| thread.join().expect("a thread that tries"))
			.collect()
	});
	done.sort_unstable_by_key(|(n, _)| *n);
	done.into_iter().map(|(_, result)| result).collect()
}

/// Ends the test with the rule that a life broke, and the steps of that life: those that led
/// to the state at `at`, and `last` after them.
fn fail(came: &[Came], mut at: usize, last: Option<Step>, broken: &Broken) -> ! {
	let mut steps = Vec::from_iter(last.map(|step| step.to_string()));
	loop {
		match came[at] {
			Came::From(before, step) => {
				steps.push(step.to_string());
				at = before;
			}
			Came::Beginning(beginning) => {
				let begins = beginning.iter().rev();
				steps.extend(begins.map(|step| format!("{step} (its beginning)")));
				break;
			}
		}
	}
	let mut life = String::new();
	for (n, step) in steps.iter().rev().enumerate() {
		let _ = write!(life, "\n  {}. {step}", n + 1);
	}
	let rule = (broken.rule).map_or_else(String::new, |rule| {
		format!("rule {} ({rule:?}) is broken: ", rule as u8)
	});
	panic!("{rule}{}\nafter{life}", broken.how)
}

/// What a search tried.
#[derive(Clone, Copy, Debug)]
struct Searched {
	/// The different states that it came to.
	states: usize,
	/// The steps that it tried, each in one of these states.
	tried: usize,
}

/// Tries every life of at most `most` of `steps` after each of `beginnings`, in every order.
///
/// A state that was seen before is not gone on from again. That leaves nothing out:
///
/// - What the store does depends on the clock and its database alone, and a state holds both,
///   but for the counts of [`LEFT_OUT`]. What the store holds in memory are connections, blobs
///   on their way and bytes sent, and no step leaves any of these.
/// - What is expected later depends on [`Expected`] alone, which a state holds too.
/// - The search goes on from all states by one step at a time. So it saw the state first after
///   the fewest steps, and tried at least as many more from there as are left now.
fn search(name: &str, beginnings: &[&'static [Step]], steps: &[Step], most: usize) -> Searched {
	let cast = Cast::new();
	let threads = std::thread::available_parallelism().map_or(1, usize::from);
	let mut relays: Vec<Relay<'_>> = (0..threads.min(16))
		.map(|n| Relay::new(&cast, &format!("life-{name}-{n}")))
		.collect();
	let mut seen = HashSet::new();
	let mut came = Vec::new();
	// The states to go on from, with their places in `came`.
	let mut next: Vec<(usize, State)> = Vec::new();
	let unopened = relays[0].state(Expected::unopened());
	for &beginning in beginnings {
		let mut state = unopened.clone();
		for &step in beginning {
			relays[0].go(&state);
			let after = relays[0].try_step(&state, step);
			state = after
				.unwrap_or_else(|broken| fail(&[Came::Beginning(beginning)], 0, None, &broken));
		}
		assert!(seen.insert(state.key()), "a beginning like another");
		next.push((came.len(), state));
		came.push(Came::Beginning(beginning));
	}
	let mut tried = 0;
	for left in (0..=most).rev() {
		let checked = share(&mut relays, &next, |relay, (_, state)| {
			relay.go(state);
			relay.check(&state.expected)
		});
		for ((at, _), checked) in next.iter().zip(checked) {
			checked.unwrap_or_else(|broken| fail(&came, *at, None, &broken));
		}
		if left == 0 {
			break;
		}
		let after = share(&mut relays, &next, |relay, (_, state)| {
			try_all(relay, steps, state, &seen)
		});
		tried += next.len() * steps.len();
		let mut new = Vec::new();
		for ((at, _), after) in next.iter().zip(after) {
			let after =
				after.unwrap_or_else(|(step, broken)| fail(&came, *at, Some(step), &broken));
			for Found { step, key, state } in after {
				if seen.insert(key) {
					new.push((came.len(), state));
					came.push(Came::From(*at, step));
				}
			}
		}
		next = new;
	}
	Searched {
		states: seen.len(),
		tried,
	}
}

/// Whether a step is about who owns the mailbox: owner devices, the recovery code, and time.
const fn is_of_the_owners(step: &Step) -> bool {
	matches!(step, Owners(..) | File(..) | Join(_) | Days(_))
}

/// Whether a step is about what the mailbox keeps: its plan, what comes and goes, and time.
const fn is_of_the_plan(step: &Step) -> bool {
	matches!(
		step,
		Present(Computer, _)
			| Renew(_)
			| Set(_)
			| File(Computer, _)
			| Upload(Computer, Shared)
			| Destroy(Computer, _)
			| Cancel(Computer, _)
			| Days(_)
	)
}

/// Whether a step is about who may do what: owner devices, the access list, the keys added to
/// it, and guest passes.
const fn is_of_the_rights(step: &Step) -> bool {
	matches!(
		step,
		Owners(Computer | Phone, _)
			| List(..)
			| AddKey(..)
			| Upload(..)
			| Pass(_)
			| Guest(_)
			| Destroy(Computer, What::Mailbox)
			| Set(ByHand::Ends)
			| Days(_)
	)
}

/// Tries every life of at most `most` steps that are `among` those of the search, after each of
/// `beginnings`, and prints what it tried. That has to be `least` at least, so that a change
/// that silently leaves cases out is seen. The numbers are what the search comes to, rounded
/// down a little: a change that means to try less sets them anew.
fn run(
	name: &str,
	beginnings: &[&'static [Step]],
	among: impl Fn(&Step) -> bool,
	most: usize,
	least: Searched,
) {
	let steps: Vec<Step> = STEPS.iter().copied().filter(among).collect();
	let began = Instant::now();
	let searched = search(name, beginnings, &steps, most);
	println!(
		"{name}: up to {most} of {} steps in every order: {searched:?} in {:?}",
		steps.len(),
		began.elapsed(),
	);
	assert!(
		searched.states >= least.states && searched.tried >= least.tried,
		"it leaves out cases that it tried before: {searched:?}, not {least:?} at least"
	);
}

#[test]
fn a_change_in_another_mailbox_is_found() {
	let cast = Cast::new();
	let mut relay = Relay::new(&cast, "life-other");
	let before = relay.state(Expected::unopened());
	relay.go(&before);
	relay.check_other().expect("nothing happened yet");
	let beside = Connection::open(relay.db.path().expect("a path")).expect("opens");
	for table in relay
		.tables
		.clone()
		.iter()
		.map(String::as_str)
		.chain(LEFT_OUT)
	{
		let columns = columns(&beside, table);
		let mut row = vec![Value::Integer(1_000); columns.len()];
		if let Some(at) = columns.iter().position(|column| column == "mailbox") {
			row[at] = Value::Blob(cast.other.0.as_bytes().to_vec());
		} else if let Some(at) = columns.iter().position(|column| column == "log") {
			row[at] = relay.other_logs[0].clone();
		}
		// A table with one row for each mailbox has another in its place.
		let places = vec!["?"; columns.len()].join(", ");
		let insert = format!("INSERT OR REPLACE INTO {table} VALUES ({places})");
		(beside.execute(&insert, rusqlite::params_from_iter(row))).expect("inserts");
		relay.look();
		let found = relay.check_other().expect_err(table);
		assert_eq!(found.rule, Some(Rule::OtherMailboxes), "{table}");
		relay.go(&before);
		relay.check_other().expect("it is as it was");
	}
}

#[test]
fn every_life_of_two_steps_holds_to_the_rules() {
	let least = Searched {
		states: 1_400,
		tried: 7_220,
	};
	run("all", &[UNOPENED, EMPTY, ADDED, IN_USE], |_| true, 2, least);
}

#[test]
fn every_life_of_four_steps_of_the_owners_holds_to_the_rules() {
	let least = Searched {
		states: 1_270,
		tried: 6_230,
	};
	run("owners", &[EMPTY], is_of_the_owners, 4, least);
}

#[test]
fn every_life_of_four_steps_of_the_plan_holds_to_the_rules() {
	let least = Searched {
		states: 1_570,
		tried: 8_040,
	};
	run("plan", &[UNOPENED, IN_USE], is_of_the_plan, 4, least);
}

#[test]
fn every_life_of_three_steps_of_the_rights_holds_to_the_rules() {
	let least = Searched {
		states: 2_060,
		tried: 11_900,
	};
	run("rights", &[EMPTY, ADDED], is_of_the_rights, 3, least);
}

#[test]
#[ignore = "half a minute long: every life of three steps"]
fn every_life_of_three_steps_holds_to_the_rules() {
	let least = Searched {
		states: 14_880,
		tried: 107_000,
	};
	run(
		"all-long",
		&[UNOPENED, EMPTY, ADDED, IN_USE],
		|_| true,
		3,
		least,
	);
}

#[test]
#[ignore = "minutes long: every life of four steps"]
fn every_life_of_four_steps_holds_to_the_rules() {
	let least = Searched {
		states: 60_400,
		tried: 487_600,
	};
	run("all-longer", &[IN_USE], |_| true, 4, least);
}
