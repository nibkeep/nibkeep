//! The relay's mailboxes answer as the mailboxes in memory that `nibkeep-sync`'s tests run
//! the protocol against: the same calls, in the same order, give the same answers, but where
//! the memory's keep less than the specification asks, as noted below.
//!
//! Where they differ by design: the memory's take changes without checking them and count
//! depths from 0, so depths are not compared; they hide nothing for a purge and nothing that
//! builds on a bad item, so the scenario names a bad key; they count use and uploads
//! otherwise, so those are not compared; and they shorten the wait time at once, so the
//! scenario does not.

use std::collections::BTreeSet;
use std::fmt::Debug;
use std::io::Read as _;

use nibkeep_base::cbor::{self, ToCbor as _, Value};
use nibkeep_base::{ChangeId, Hash, MailboxId, SpaceId, StatementId};
use nibkeep_crypto::{Ed25519SigningKey, KeyId, SigningKey};
use nibkeep_log::{Change, Draft, Kind, Parcel, Payload, SpaceKeys, WrappedBlobKey, WrappedKey};
use nibkeep_relay::mailbox::Settings;
use nibkeep_relay::testing::{TestClock, mailboxes};
use nibkeep_sync::mailbox::{
	Caller, MOST_PASSES, MailboxOffer, MailboxState, Mailboxes, MemoryMailboxes, Order, Plan,
	RecoveryCopy, Token,
};
use nibkeep_sync::{Challenge, Holding, item_id};
use nibkeep_testkit::{TestRng, millis_at};
use nibkeep_time::Timestamp;

use crate::{folder, sized};

/// A day, in milliseconds.
const DAY: u64 = 86_400_000;

/// What both run on: the same keys, changes and blobs.
struct Fixture {
	relay: Ed25519SigningKey,
	mailbox: MailboxId,
	space: SpaceId,
	other_space: SpaceId,
	owner: SigningKey,
	listed: SigningKey,
	added: SigningKey,
	outsider: SigningKey,
	root: Parcel,
	child: Parcel,
	/// A change with a recipe.
	version: Parcel,
	waiting: Parcel,
	statement: StatementId,
	record_key: WrappedKey,
	blob: Vec<u8>,
	blob_key: WrappedBlobKey,
	bad_key: WrappedBlobKey,
}

fn wrapped<T: cbor::FromCbor>(rng: &mut TestRng) -> T {
	let nonce: [u8; 24] = rng.bytes();
	let ciphertext: [u8; 48] = rng.bytes();
	let value = Value::Array(vec![
		0_u8.to_cbor(),
		Value::Array(vec![
			1_u8.to_cbor(),
			Value::Bytes(nonce.to_vec()),
			Value::Bytes(ciphertext.to_vec()),
		]),
	]);
	cbor::from_slice(&cbor::encode(&value)).expect("a wrapped key")
}

impl Fixture {
	fn new() -> Self {
		let mut rng = TestRng::new("mailbox conformance");
		let space = rng.space_id();
		let keys = SpaceKeys::new(0, rng.key());
		let owner = rng.signing_key();
		let listed = rng.signing_key();
		let at = millis_at("2027-01-15", 11, 0);
		let mut draft = Draft::new([], Timestamp::new(at, 0), Payload::default());
		draft.kind = Kind::Governing;
		let root = Change::create(space, &keys, &owner, &draft, &mut rng);
		let draft = Draft::new(
			[root.id()],
			Timestamp::new(at + 1_000, 0),
			Payload::default(),
		);
		let child = Change::create(space, &keys, &listed, &draft, &mut rng);
		let mut draft = Draft::new(
			[root.id()],
			Timestamp::new(at + 1_500, 0),
			Payload::default(),
		);
		draft.recipe = Some(b"how it is put together".to_vec());
		let version = Change::create(space, &keys, &listed, &draft, &mut rng);
		let missing = ChangeId::from_hash(Hash::of(b"missing"));
		let draft = Draft::new([missing], Timestamp::new(at + 2_000, 0), Payload::default());
		let waiting = Change::create(space, &keys, &listed, &draft, &mut rng);
		let blob: Vec<u8> = (0..5_000_u32).map(|byte| (byte % 251) as u8).collect();
		Self {
			relay: Ed25519SigningKey::from_bytes(&rng.bytes()),
			mailbox: MailboxId::from_random_bytes(rng.bytes()),
			space,
			other_space: rng.space_id(),
			owner,
			listed,
			added: rng.signing_key(),
			outsider: rng.signing_key(),
			root,
			child,
			version,
			waiting,
			statement: StatementId::from_bytes(rng.bytes()),
			record_key: wrapped(&mut rng),
			blob,
			blob_key: wrapped(&mut rng),
			bad_key: wrapped(&mut rng),
		}
	}

	fn caller(&self, key: &SigningKey) -> Caller {
		Caller {
			mailbox: self.mailbox,
			key: key.short_key(),
			endpoint: *key.id().as_bytes(),
		}
	}
}

/// What a caller is listed, as both list it: changes by ID and whether complete.
fn listed<M: Mailboxes>(mailboxes: &mut M, caller: &Caller, log: SpaceId) -> Vec<String>
where
	M::Error: Debug,
{
	let mut listed: Vec<String> = mailboxes
		.holdings(caller, log)
		.expect("lists")
		.into_iter()
		.map(|holding| match holding {
			Holding::Change { id, complete, .. } => format!("change {id} {complete}"),
			other => format!("{other:?}"),
		})
		.collect();
	listed.sort();
	listed
}

/// The state, but for what the two count otherwise.
fn state<M: Mailboxes>(mailboxes: &mut M, caller: &Caller) -> String
where
	M::Error: Debug,
{
	let access = mailboxes.access(caller).expect("reads").expect("may use");
	let MailboxState {
		wait,
		owners,
		logs,
		orders,
		leaving,
		recovery,
		empties,
		..
	} = mailboxes.state(caller, &access).expect("reads");
	format!("{wait} {owners:?} {logs:?} {orders:?} {leaving:?} {recovery:?} {empties:?}")
}

/// What each call answered, in order.
type Note<'a> = &'a mut dyn FnMut(&str, String);

/// When the scenario begins.
fn start() -> u64 {
	millis_at("2027-01-15", 12, 0)
}

/// The callers of the scenario: the owner device, a listed replica, the replica whose key it
/// added, and an outsider.
fn callers(f: &Fixture) -> [Caller; 4] {
	[
		f.caller(&f.owner),
		f.caller(&f.listed),
		f.caller(&f.added),
		f.caller(&f.outsider),
	]
}

/// A mailbox opens, and its owner device sets its logs and lists.
fn opening<M: Mailboxes>(mailboxes: &mut M, f: &Fixture, note: Note<'_>)
where
	M::Error: Debug,
{
	let [owner, listed_one, added, outsider] = callers(f);
	let token = Token::sign(&f.relay, f.mailbox, 1 << 30, start() + DAY);
	note("open", format!("{:?}", mailboxes.open(&token, &owner)));
	note(
		"open again",
		format!("{:?}", mailboxes.open(&token, &outsider)),
	);
	note("access", format!("{:?}", mailboxes.access(&owner)));
	note(
		"set log",
		format!(
			"{:?}",
			mailboxes.set_log(&owner, f.space, f.root.id(), &[f.listed.id()])
		),
	);
	note(
		"set other log",
		format!(
			"{:?}",
			mailboxes.set_log(&owner, f.other_space, f.root.id(), &[])
		),
	);
	note(
		"listed access",
		format!("{:?}", mailboxes.access(&listed_one)),
	);
	note(
		"outsider access",
		format!("{:?}", mailboxes.access(&outsider)),
	);
	note(
		"add key",
		format!(
			"{:?}",
			mailboxes.add_key(&listed_one, f.space, f.added.id())
		),
	);
	note(
		"add by added",
		format!("{:?}", mailboxes.add_key(&added, f.space, f.outsider.id())),
	);
	note("added access", format!("{:?}", mailboxes.access(&added)));
	note("state", state(mailboxes, &listed_one));
}

/// Replicas leave a change without its recipe, which one does without, and then the recipe.
fn recipes<M: Mailboxes>(mailboxes: &mut M, f: &Fixture, note: Note<'_>)
where
	M::Error: Debug,
{
	let [owner, listed_one, ..] = callers(f);
	let without = Parcel {
		recipe: None,
		..f.version.clone()
	};
	let mut show = |mailboxes: &mut M, name: &str| {
		for caller in [&owner, &listed_one] {
			note(name, format!("{:?}", listed(mailboxes, caller, f.space)));
		}
	};
	let mut answers = Vec::new();
	answers.push(mailboxes.receive_change(&owner, f.space, f.child.clone(), true));
	show(mailboxes, "none to do without");
	answers.push(mailboxes.receive_change(&listed_one, f.space, without.clone(), true));
	show(mailboxes, "does without");
	for complete in [false, true] {
		let parcel = mailboxes
			.parcel(&listed_one, f.space, f.version.id(), complete)
			.expect("reads")
			.expect("holds it");
		assert_eq!(parcel.recipe, None);
		show(mailboxes, "asked for");
	}
	answers.push(mailboxes.receive_change(&listed_one, f.space, without.clone(), true));
	show(mailboxes, "does without again");
	answers.push(mailboxes.receive_change(&owner, f.space, f.version.clone(), false));
	show(mailboxes, "came");
	answers.push(mailboxes.receive_change(&listed_one, f.space, without, true));
	show(mailboxes, "held");
	note("recipes", format!("{answers:?}"));
}

/// Replicas leave changes and keys.
fn uploading<M: Mailboxes>(mailboxes: &mut M, f: &Fixture, note: Note<'_>)
where
	M::Error: Debug,
{
	let [owner, listed_one, ..] = callers(f);
	for (name, from, parcel) in [
		("root", &owner, &f.root),
		("child", &listed_one, &f.child),
		("waiting", &listed_one, &f.waiting),
		("child again", &listed_one, &f.child),
	] {
		note(
			name,
			format!(
				"{:?}",
				mailboxes.receive_change(from, f.space, parcel.clone(), false)
			),
		);
	}
	let parcel = mailboxes
		.parcel(&owner, f.space, f.child.id(), true)
		.expect("reads")
		.expect("holds it");
	note(
		"parcel",
		format!(
			"{} {}",
			parcel.payload == f.child.payload,
			parcel.keys == f.child.keys
		),
	);
	note(
		"record key",
		format!(
			"{:?}",
			mailboxes.receive_record_key(&listed_one, f.space, f.statement, f.record_key.clone())
		),
	);
	let sealed = Hash::of(&f.blob);
	note(
		"blob key",
		format!(
			"{:?}",
			mailboxes.receive_blob_key(&listed_one, f.space, sealed, f.blob_key.clone())
		),
	);
	let bad_sealed = Hash::of(b"bad");
	note(
		"bad key",
		format!(
			"{:?}",
			mailboxes.receive_blob_key(&listed_one, f.space, bad_sealed, f.bad_key.clone())
		),
	);
	note(
		"listed",
		format!("{:?}", listed(mailboxes, &owner, f.space)),
	);
}

/// A replica leaves a blob, in two parts.
fn blob<M: Mailboxes>(mailboxes: &mut M, f: &Fixture, note: Note<'_>)
where
	M::Error: Debug,
{
	let [owner, listed_one, ..] = callers(f);
	let sealed = Hash::of(&f.blob);
	let wanted = mailboxes
		.wanted_blobs(&listed_one, f.space, &BTreeSet::new(), 10)
		.expect("lists");
	note("wanted", format!("{:?}", wanted.contains(&sealed)));
	let offer = MailboxOffer {
		sealed,
		size: sized(f.blob.len() as u64),
		kept: true,
	};
	note(
		"takes",
		format!(
			"{:?}",
			mailboxes.takes_blobs(&listed_one, f.space, std::slice::from_ref(&offer))
		),
	);
	let mut part = &f.blob[..2_000];
	note(
		"part",
		format!(
			"{:?}",
			mailboxes.receive_blob_from(&listed_one, f.space, &offer, 0, &mut part)
		),
	);
	note(
		"takes the rest",
		format!(
			"{:?}",
			mailboxes.takes_blobs(&listed_one, f.space, std::slice::from_ref(&offer))
		),
	);
	let mut rest = &f.blob[2_000..];
	note(
		"rest",
		format!(
			"{:?}",
			mailboxes.receive_blob_from(&listed_one, f.space, &offer, 2_000, &mut rest)
		),
	);
	let sent = mailboxes
		.blob_from(&owner, f.space, &sealed, 0)
		.expect("reads")
		.map(|(size, mut reader)| {
			let mut bytes = Vec::new();
			reader.read_to_end(&mut bytes).expect("reads");
			(size, bytes == f.blob)
		});
	note("sent", format!("{sent:?}"));
	// Held whole, it is taken for its label alone.
	for (size, kept) in [(offer.size, false), (offer.size, true), (sized(1), true)] {
		let offer = MailboxOffer {
			size,
			kept,
			..offer
		};
		note(
			"takes the label",
			format!(
				"{:?}",
				mailboxes.takes_blobs(&listed_one, f.space, std::slice::from_ref(&offer))
			),
		);
	}
	note(
		"label",
		format!(
			"{:?}",
			mailboxes.receive_blob_from(
				&listed_one,
				f.space,
				&offer,
				offer.size.get(),
				&mut std::io::empty()
			)
		),
	);
	let keyless = MailboxOffer {
		sealed: Hash::of(b"no key"),
		..offer
	};
	note(
		"without a key",
		format!(
			"{:?}",
			mailboxes.takes_blobs(&listed_one, f.space, std::slice::from_ref(&keyless))
		),
	);
}

/// The inventory lists the kept file, and the mailbox proves it, but while an order releases
/// it.
fn counting<M: Mailboxes>(mailboxes: &mut M, f: &Fixture, note: Note<'_>)
where
	M::Error: Debug,
{
	let [owner, listed_one, ..] = callers(f);
	let sealed = Hash::of(&f.blob);
	let size = f.blob.len() as u64;
	let fair = Challenge::random(sealed, size, &mut TestRng::new("a challenge"));
	let other = Challenge {
		sealed: Hash::of(b"bad"),
		..fair.clone()
	};
	let plain = Challenge {
		plain: true,
		..fair.clone()
	};
	let challenges = [fair, other, plain];
	let mut count = |mailboxes: &mut M, name: &str| {
		for caller in [&owner, &listed_one] {
			let inventory = mailboxes.inventory(caller, f.space, None);
			note(name, format!("{inventory:?}"));
			let proofs = mailboxes.prove(caller, f.space, &challenges);
			note(name, format!("{proofs:?}"));
		}
		let after = mailboxes.inventory(&owner, f.space, Some(&sealed));
		note(name, format!("{after:?}"));
	};
	count(mailboxes, "kept");
	let release = Order::Release {
		log: f.space,
		blobs: vec![sealed],
	};
	let number = (mailboxes.order(&owner, &release).expect("orders")).expect("takes");
	let number = number.expect("a number");
	count(mailboxes, "to be released");
	(mailboxes.object(&listed_one, number).expect("objects")).expect("takes");
	count(mailboxes, "stopped");
	(mailboxes.cancel(&owner, number).expect("cancels")).expect("takes");
	count(mailboxes, "kept again");
}

/// An order of bad items hides the bad key; an objection stops it, a lift opens it, and a
/// cancel lists the key again.
fn ordering<M: Mailboxes>(mailboxes: &mut M, at: &dyn Fn(u64), f: &Fixture, note: Note<'_>)
where
	M::Error: Debug,
{
	let [owner, listed_one, ..] = callers(f);
	let bad_item = item_id(&Holding::BlobKey {
		sealed: Hash::of(b"bad"),
		key: f.bad_key.clone(),
	});
	let bad = Order::BadItems {
		log: f.space,
		items: vec![bad_item],
	};
	let number = mailboxes.order(&owner, &bad).expect("orders");
	note("order", format!("{number:?}"));
	note(
		"order again",
		format!("{:?}", mailboxes.order(&owner, &bad)),
	);
	note(
		"listed after",
		format!("{:?}", listed(mailboxes, &owner, f.space)),
	);
	let number = number.expect("takes").expect("a number");
	note(
		"order of",
		format!("{:?}", mailboxes.order_of(&owner, number)),
	);
	note(
		"object",
		format!("{:?}", mailboxes.object(&listed_one, number)),
	);
	note("stopped", state(mailboxes, &owner));
	at(start() + 10 * DAY);
	note("lift", format!("{:?}", mailboxes.lift(&owner, number)));
	note("lifted", state(mailboxes, &owner));
	note("cancel", format!("{:?}", mailboxes.cancel(&owner, number)));
	note(
		"listed again",
		format!("{:?}", listed(mailboxes, &owner, f.space)),
	);
	note(
		"order of nothing",
		format!(
			"{:?}",
			mailboxes.order(
				&owner,
				&Order::Purge {
					log: f.space,
					change: f.child.id(),
				}
			)
		),
	);
}

/// An order releases a recipe, which hides nothing, and a cancel takes it back.
fn releasing<M: Mailboxes>(mailboxes: &mut M, f: &Fixture, note: Note<'_>)
where
	M::Error: Debug,
{
	let [owner, listed_one, ..] = callers(f);
	let releases = |changes: &[&Parcel]| Order::ReleaseRecipes {
		log: f.space,
		changes: changes.iter().map(|change| change.id()).collect(),
	};
	let refused = mailboxes.order(&owner, &releases(&[&f.child]));
	note("release no recipe", format!("{refused:?}"));
	let number = mailboxes.order(&owner, &releases(&[&f.version]));
	note("release a recipe", format!("{number:?}"));
	let number = number.expect("orders").expect("takes").expect("a number");
	let mut show = |mailboxes: &mut M, name: &str| {
		note(name, state(mailboxes, &owner));
		let parcel = mailboxes.parcel(&listed_one, f.space, f.version.id(), true);
		note(name, format!("{parcel:?}"));
		let again = mailboxes.receive_change(&owner, f.space, f.version.clone(), false);
		note(name, format!("{again:?}"));
		note(name, format!("{:?}", listed(mailboxes, &owner, f.space)));
	};
	show(mailboxes, "to be released");
	(mailboxes.cancel(&owner, number).expect("cancels")).expect("takes");
	show(mailboxes, "not released");
}

/// The plan ends: the mailbox takes nothing and gives what it holds, until a later token
/// renews the plan.
fn ending<M: Mailboxes>(mailboxes: &mut M, at: &dyn Fn(u64), f: &Fixture, note: Note<'_>)
where
	M::Error: Debug,
{
	let [owner, listed_one, ..] = callers(f);
	let ends = start() + 11 * DAY;
	let plan = Plan {
		storage: Some(1 << 30),
		forwards: true,
		ends: Some(ends),
	};
	let token = Token::sign_plan(
		&f.relay,
		f.relay.verifying_key().as_bytes(),
		f.mailbox,
		2,
		plan,
		start() + 20 * DAY,
	);
	note(
		"renew by a replica that is no owner",
		format!("{:?}", mailboxes.open(&token, &listed_one)),
	);
	note("renew", format!("{:?}", mailboxes.open(&token, &owner)));
	at(ends);
	let plan_state = |mailboxes: &mut M, caller: &Caller| {
		let access = mailboxes.access(caller).expect("reads").expect("may use");
		let state = mailboxes.state(caller, &access).expect("reads");
		format!(
			"{:?} {} {:?} {:?}",
			state.storage, state.forwards, state.ends, state.destroys
		)
	};
	note("ended state", plan_state(mailboxes, &listed_one));
	let late = Hash::of(b"late");
	note(
		"ended takes a key",
		format!(
			"{:?}",
			mailboxes.receive_blob_key(&listed_one, f.space, late, f.blob_key.clone())
		),
	);
	note(
		"ended takes a change",
		format!(
			"{:?}",
			mailboxes.receive_change(&listed_one, f.space, f.waiting.clone(), false)
		),
	);
	let offer = MailboxOffer {
		sealed: late,
		size: sized(10),
		kept: false,
	};
	note(
		"ended takes a blob",
		format!(
			"{:?}",
			mailboxes.takes_blobs(&listed_one, f.space, std::slice::from_ref(&offer))
		),
	);
	note(
		"ended wants",
		format!(
			"{:?}",
			mailboxes.wanted_blobs(&listed_one, f.space, &BTreeSet::new(), 10)
		),
	);
	note("ended pass", format!("{:?}", mailboxes.guest_pass(&owner)));
	note(
		"ended gives",
		format!("{:?}", listed(mailboxes, &owner, f.space)),
	);
	let later = Token::sign_plan(
		&f.relay,
		f.relay.verifying_key().as_bytes(),
		f.mailbox,
		3,
		Plan::lasting(1 << 30),
		ends + DAY,
	);
	note("renewed", format!("{:?}", mailboxes.open(&later, &owner)));
	note("renewed state", plan_state(mailboxes, &listed_one));
}

/// Owner devices and listed replicas are removed, come back, and are forgotten.
fn removing<M: Mailboxes>(mailboxes: &mut M, at: &dyn Fn(u64), f: &Fixture, note: Note<'_>)
where
	M::Error: Debug,
{
	let [owner, listed_one, added, outsider] = callers(f);
	let from = start() + 12 * DAY;
	at(from);
	let set = |mailboxes: &mut M, by: &Caller, named: &[&SigningKey]| {
		let named: Vec<_> = named.iter().map(|key| key.id()).collect();
		format!("{:?}", mailboxes.set_owners(by, &named))
	};
	note("two", set(mailboxes, &owner, &[&f.owner, &f.outsider]));
	let pass = mailboxes.guest_pass(&outsider).expect("asks").expect("one");
	note(
		"a key of the younger's",
		format!("{:?}", mailboxes.add_key(&outsider, f.space, f.added.id())),
	);
	// Another key in its place takes away its passes that nobody presented.
	let of_added = mailboxes.guest_pass(&added).expect("asks").expect("one");
	let another = KeyId::from_bytes([77; 32]);
	note(
		"another key in its place",
		format!("{:?}", mailboxes.add_key(&outsider, f.space, another)),
	);
	note(
		"the pass of the key replaced",
		format!("{:?}", mailboxes.present(&of_added.pass, &[7; 32])),
	);
	note(
		"the first key again",
		format!("{:?}", mailboxes.add_key(&outsider, f.space, f.added.id())),
	);
	note(
		"the younger alone",
		set(mailboxes, &outsider, &[&f.outsider]),
	);
	for (name, caller) in [("owner", &owner), ("younger", &outsider)] {
		note(name, format!("{:?}", mailboxes.access(caller)));
		note(name, state(mailboxes, caller));
		note(name, format!("{:?}", listed(mailboxes, caller, f.space)));
	}
	note(
		"removed",
		format!(
			"{:?}",
			mailboxes.receive_change(&owner, f.space, f.root.clone(), false)
		),
	);
	note("the owner again", set(mailboxes, &owner, &[&f.owner]));
	note(
		"its pass",
		format!("{:?}", mailboxes.present(&pass.pass, &[8; 32])),
	);
	note("its key", format!("{:?}", mailboxes.access(&added)));
	for (name, caller) in [("owner", &owner), ("younger", &outsider)] {
		note(name, format!("{:?}", mailboxes.access(caller)));
		note(name, state(mailboxes, caller));
	}
	note(
		"off the list",
		format!(
			"{:?}",
			mailboxes.set_log(&owner, f.space, f.root.id(), &[f.added.id()])
		),
	);
	note("listed", format!("{:?}", mailboxes.access(&listed_one)));
	note("listed", state(mailboxes, &listed_one));
	let late = Hash::of(b"late");
	note(
		"listed sends",
		format!(
			"{:?}",
			mailboxes.receive_blob_key(&listed_one, f.space, late, f.blob_key.clone())
		),
	);
	note(
		"listed wants",
		format!(
			"{:?}",
			mailboxes.wanted_blobs(&listed_one, f.space, &BTreeSet::new(), 10)
		),
	);
	at(from + 30 * DAY);
	note("forgotten", format!("{:?}", mailboxes.access(&outsider)));
	note("forgotten", format!("{:?}", mailboxes.access(&listed_one)));
	note("after", state(mailboxes, &owner));
	note(
		"on the list",
		format!(
			"{:?}",
			mailboxes.set_log(&owner, f.space, f.root.id(), &[f.listed.id()])
		),
	);
	at(from + 60 * DAY);
	note("after", state(mailboxes, &owner));
}

/// A recovery file, and the devices that its code makes owner devices.
fn recovering<M: Mailboxes>(mailboxes: &mut M, at: &dyn Fn(u64), f: &Fixture, note: Note<'_>)
where
	M::Error: Debug,
{
	let [owner, _, _, new] = callers(f);
	let from = start() + 80 * DAY;
	at(from);
	let code = f.added.id();
	note("no file", format!("{:?}", mailboxes.find(&code)));
	note("no file", format!("{:?}", mailboxes.recover(&new, &code)));
	let copy = RecoveryCopy {
		keys: vec![code],
		file: b"file".to_vec(),
	};
	note(
		"file",
		format!("{:?}", mailboxes.set_recovery(&owner, Some(&copy))),
	);
	note("found", format!("{:?}", mailboxes.find(&code)));
	note("not found", format!("{:?}", mailboxes.find(&f.listed.id())));
	note("recover", format!("{:?}", mailboxes.recover(&new, &code)));
	note("recover", state(mailboxes, &new));
	at(from + DAY);
	note("again", format!("{:?}", mailboxes.recover(&new, &code)));
	note(
		"removed",
		format!("{:?}", mailboxes.set_owners(&owner, &[f.owner.id()])),
	);
	note("removed", state(mailboxes, &owner));
	note("back", format!("{:?}", mailboxes.recover(&new, &code)));
	note("back", state(mailboxes, &owner));
	note(
		"removed",
		format!("{:?}", mailboxes.set_owners(&owner, &[f.owner.id()])),
	);
	note("back", format!("{:?}", mailboxes.recover(&new, &code)));
	note(
		"its own",
		format!("{:?}", mailboxes.set_recovery(&new, Some(&copy))),
	);
	note(
		"removed",
		format!("{:?}", mailboxes.set_owners(&owner, &[f.owner.id()])),
	);
	note("removed", state(mailboxes, &owner));
	note("not back", format!("{:?}", mailboxes.recover(&new, &code)));
	note(
		"no more",
		format!("{:?}", mailboxes.set_recovery(&owner, None)),
	);
	note("no more", format!("{:?}", mailboxes.recover(&new, &code)));
	at(from + 40 * DAY);
	note("after", state(mailboxes, &owner));
}

/// A plan that keeps nothing: the mailbox gives what it holds for a while, and then nothing.
fn forwarding<M: Mailboxes>(mailboxes: &mut M, at: &dyn Fn(u64), f: &Fixture, note: Note<'_>)
where
	M::Error: Debug,
{
	let [owner, listed_one, ..] = callers(f);
	let from = start() + 130 * DAY;
	at(from);
	// But the change that waits for a missing one: the relay let it go after 30 days.
	let waiting = format!("change {} ", f.waiting.id());
	let holds = |mailboxes: &mut M| {
		let mut held = listed(mailboxes, &owner, f.space);
		held.retain(|item| !item.starts_with(&waiting));
		format!("{held:?}")
	};
	let mut renew = |mailboxes: &mut M, serial, plan| {
		let token = Token::sign_plan(
			&f.relay,
			f.relay.verifying_key().as_bytes(),
			f.mailbox,
			serial,
			plan,
			from + 60 * DAY,
		);
		note("renew", format!("{:?}", mailboxes.open(&token, &owner)));
	};
	renew(mailboxes, 4, Plan::forwarding());
	note("access", format!("{:?}", mailboxes.access(&listed_one)));
	note("state", state(mailboxes, &listed_one));
	note("holds", holds(mailboxes));
	note(
		"takes",
		format!(
			"{:?}",
			mailboxes.receive_change(&owner, f.space, f.waiting.clone(), false)
		),
	);
	let copy = RecoveryCopy {
		keys: vec![f.added.id()],
		file: b"file".to_vec(),
	};
	note(
		"no file",
		format!("{:?}", mailboxes.set_recovery(&owner, Some(&copy))),
	);
	note(
		"no file",
		format!("{:?}", mailboxes.set_recovery(&owner, None)),
	);
	at(from + 30 * DAY);
	note("emptied", format!("{:?}", mailboxes.access(&listed_one)));
	note("emptied", state(mailboxes, &owner));
	note("emptied", holds(mailboxes));
	let token = Token::sign_plan(
		&f.relay,
		f.relay.verifying_key().as_bytes(),
		f.mailbox,
		5,
		Plan::lasting(1 << 30),
		from + 60 * DAY,
	);
	note("renew", format!("{:?}", mailboxes.open(&token, &owner)));
	note(
		"takes again",
		format!(
			"{:?}",
			mailboxes.receive_change(&owner, f.space, f.root.clone(), false)
		),
	);
	note("holds", holds(mailboxes));
}

/// Wait times, guest passes, and closing.
fn closing<M: Mailboxes>(mailboxes: &mut M, f: &Fixture, note: Note<'_>)
where
	M::Error: Debug,
{
	let [owner, listed_one, added, ..] = callers(f);
	note(
		"shorter wait",
		format!("{:?}", mailboxes.set_wait(&owner, 29)),
	);
	note(
		"longer wait",
		format!("{:?}", mailboxes.set_wait(&owner, 40)),
	);
	let mut passes = Vec::new();
	for _ in 0..MOST_PASSES {
		passes.push(mailboxes.guest_pass(&owner).expect("asks").expect("a pass"));
	}
	note(
		"passes",
		format!(
			"{:?}",
			passes.iter().map(|pass| pass.until).collect::<Vec<_>>()
		),
	);
	note(
		"one pass too many",
		format!("{:?}", mailboxes.guest_pass(&owner)),
	);
	note(
		"present",
		format!("{:?}", mailboxes.present(&passes[0].pass, &[9; 32])),
	);
	note(
		"present again",
		format!("{:?}", mailboxes.present(&passes[0].pass, &[9; 32])),
	);
	note(
		"a pass once one was presented",
		format!("{:?}", mailboxes.guest_pass(&owner)),
	);
	note(
		"owners",
		format!(
			"{:?}",
			mailboxes.set_owners(&owner, &[f.owner.id(), f.added.id()])
		),
	);
	note(
		"close",
		format!("{:?}", mailboxes.order(&added, &Order::Close)),
	);
	note(
		"closing",
		format!("{:?}", listed(mailboxes, &owner, f.space)),
	);
	note(
		"closing access",
		format!("{:?}", mailboxes.access(&listed_one)),
	);
	note("closing state", state(mailboxes, &listed_one));
	note(
		"closing pass",
		format!("{:?}", mailboxes.guest_pass(&owner)),
	);
	note(
		"closing takes",
		format!(
			"{:?}",
			mailboxes.receive_change(&owner, f.space, f.root.clone(), false)
		),
	);
}

/// Runs the scenario: what each call answered, in order.
fn transcript<M: Mailboxes>(mailboxes: &mut M, at: &dyn Fn(u64), f: &Fixture) -> Vec<String>
where
	M::Error: Debug,
{
	let mut said = Vec::new();
	let mut note = |what: &str, answer: String| said.push(format!("{what}: {answer}"));
	at(start());
	opening(mailboxes, f, &mut note);
	uploading(mailboxes, f, &mut note);
	recipes(mailboxes, f, &mut note);
	blob(mailboxes, f, &mut note);
	counting(mailboxes, f, &mut note);
	ordering(mailboxes, at, f, &mut note);
	releasing(mailboxes, f, &mut note);
	ending(mailboxes, at, f, &mut note);
	removing(mailboxes, at, f, &mut note);
	recovering(mailboxes, at, f, &mut note);
	forwarding(mailboxes, at, f, &mut note);
	closing(mailboxes, f, &mut note);
	said
}

#[test]
fn the_relays_mailboxes_answer_as_those_in_memory() {
	let fixture = Fixture::new();
	let mut memory = MemoryMailboxes::new();
	let clock_of_memory = memory.clone();
	let expected = transcript(&mut memory, &|now| clock_of_memory.set_now(now), &fixture);
	let clock = TestClock::at(0);
	let mut store =
		mailboxes(&folder("mailbox conformance"), Settings::default(), &clock).expect("opens");
	// What time brings, the memory does as it is asked, and the store as the relay ticks.
	let ticking = store.clone();
	let answered = transcript(
		&mut store,
		&|now| {
			clock.set(now);
			ticking.tick(now).expect("ticks");
		},
		&fixture,
	);
	for (expected, answered) in expected.iter().zip(&answered) {
		assert_eq!(answered, expected);
	}
	assert_eq!(answered.len(), expected.len());
}

/// Without a wait time, an order would destroy a file at once, so neither counts any, until an
/// owner device sets a wait.
#[test]
fn without_a_wait_time_neither_lists_or_proves_a_file() {
	fn said<M: Mailboxes>(mailboxes: &mut M, f: &Fixture) -> Vec<String>
	where
		M::Error: Debug,
	{
		let mut said = Vec::new();
		let mut note = |what: &str, answer: String| said.push(format!("{what}: {answer}"));
		opening(mailboxes, f, &mut note);
		uploading(mailboxes, f, &mut note);
		blob(mailboxes, f, &mut note);
		let [owner, ..] = callers(f);
		let sealed = Hash::of(&f.blob);
		let size = f.blob.len() as u64;
		let challenge = Challenge::random(sealed, size, &mut TestRng::new("a challenge"));
		for counts in [false, true] {
			if counts {
				(mailboxes.set_wait(&owner, 30).expect("sets")).expect("takes");
			}
			let inventory = mailboxes.inventory(&owner, f.space, None).expect("lists");
			assert_eq!(inventory.blobs.len(), usize::from(counts), "{inventory:?}");
			let proofs = mailboxes.prove(&owner, f.space, std::slice::from_ref(&challenge));
			assert_eq!(proofs.expect("proves")[0].is_some(), counts);
			note("counts", format!("{inventory:?}"));
		}
		said
	}
	let fixture = Fixture::new();
	let mut memory = MemoryMailboxes::new();
	memory.set_relay_wait(0);
	memory.set_now(start());
	let settings = Settings {
		wait: 0,
		..Settings::default()
	};
	let clock = TestClock::at(start());
	let folder = folder("mailbox conformance, no wait");
	let mut store = mailboxes(&folder, settings, &clock).expect("opens");
	assert_eq!(said(&mut store, &fixture), said(&mut memory, &fixture));
}
