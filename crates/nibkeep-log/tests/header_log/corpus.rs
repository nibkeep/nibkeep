//! Corpora of changes that devices of a family make with the engine's own logs, with the
//! changes that an outsider, a revoked device and faulty devices make, for the header log to
//! take in every order. Changes that no device's log makes are made with `Change::create`,
//! and the one bad signature by flipping one bit of a real one.

use nibkeep_testkit::Only as _;
use std::collections::BTreeSet;

use nibkeep_base::cbor::{self, Value as Cbor};
use nibkeep_base::{EntityId, Hash, SpaceId, StatementId};
use nibkeep_crypto::{DecryptionKey, EncryptionKey, SigningKey};
use nibkeep_governance::{Anchor, GroupRef, Joining, Listing, encryption_key_text, replica_record};
use nibkeep_log::{
	Change, ChangeId, Draft, Kind, Log, LogError, Parcel, Payload, Purges, SpaceKeys,
};
use nibkeep_model::storage::Infallibly;
use nibkeep_model::{FieldName, Operation, Statement, Value, fields};
use nibkeep_testkit::{TestRng, millis_at};
use nibkeep_time::{Clock, Timestamp};

/// How far ahead of the wall clock a received change may be: an hour.
pub(crate) const DRIFT: u64 = 3_600_000;

const CAPTION: &str = "org.example.caption";
const ADMIN: &str = "admin";
const EDITOR: &str = "editor";
const VIEWER: &str = "viewer";

/// Which log of a corpus a change belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Which {
	Space,
	Group,
}

/// A change as it travels, with what it is.
#[derive(Clone, Debug)]
pub(crate) struct Item {
	/// A short name; two items share one when they carry the same change.
	pub(crate) label: &'static str,
	pub(crate) which: Which,
	pub(crate) parcel: Parcel,
}

impl Item {
	pub(crate) fn id(&self) -> ChangeId {
		self.parcel.id()
	}

	/// Whether the item's sealed payload is its change's.
	pub(crate) fn right_payload(&self) -> bool {
		self.parcel
			.payload
			.as_ref()
			.is_some_and(|payload| payload.hash() == *self.parcel.change.payload_hash())
	}
}

/// A space's or a group's ID, first change and keys.
#[derive(Clone, Debug)]
pub(crate) struct World {
	pub(crate) id: SpaceId,
	pub(crate) root: ChangeId,
	pub(crate) keys: SpaceKeys,
}

/// A corpus: its items in the order they were made, the space, the group it follows, if
/// any, and the wall clock time at which they are received.
pub(crate) struct Corpus {
	pub(crate) items: Vec<Item>,
	pub(crate) space: World,
	pub(crate) group: Option<World>,
	pub(crate) wall: u64,
}

fn no_change() -> ChangeId {
	ChangeId::from_hash(Hash::of(&[]))
}

fn statement_of(operation: &Operation) -> StatementId {
	match operation {
		Operation::Assert { statement, .. } => statement.id,
		_ => unreachable!("an assertion"),
	}
}

fn assert(rng: &mut TestRng, entity: EntityId, field: FieldName, value: Value) -> Operation {
	Operation::assert(Statement::new(rng.statement_id(), entity, field, value))
}

fn caption_of(rng: &mut TestRng, photo: EntityId, text: &str) -> Operation {
	assert(
		rng,
		photo,
		FieldName::from_static(CAPTION),
		Value::Text(text.to_owned()),
	)
}

fn making_member(rng: &mut TestRng, record: EntityId, role: &str) -> Vec<Operation> {
	let user = rng.entity_id().to_string();
	vec![
		assert(rng, record, fields::USER_ID, Value::Text(user)),
		assert(rng, record, fields::ROLE, Value::Text(role.to_owned())),
	]
}

fn listing(
	rng: &mut TestRng,
	space: SpaceId,
	(key, encryption): (&SigningKey, &EncryptionKey),
	member: EntityId,
) -> Vec<Operation> {
	let signed = Listing::sign(key, encryption, space, (member, false));
	let record = signed.record;
	let key_text = key.verifying_key().to_text();
	let encryption = encryption_key_text(encryption);
	vec![
		assert(rng, record, fields::SIGNING_KEY, Value::Text(key_text)),
		assert(rng, record, fields::OWNER, Value::Reference(member)),
		assert(rng, record, fields::ENCRYPTION_KEY, Value::Text(encryption)),
		assert(rng, record, fields::LISTING, Value::Text(signed.to_text())),
	]
}

/// Every change of a log, parents first, as a sync sends them.
fn parcels_of(from: &Log) -> Vec<Parcel> {
	let mut summaries = from.summaries().infallible();
	summaries.sort_by_key(|summary| (summary.depth, summary.id));
	summaries
		.iter()
		.map(|summary| {
			from.parcel(summary.id)
				.infallible()
				.expect("an accepted change")
		})
		.collect()
}

/// A device: its keys and its copies of the space's log and of the group's.
struct Device {
	key: SigningKey,
	encryption: EncryptionKey,
	member: usize,
	space: Log,
	group: Log,
}

/// A corpus being made.
struct Maker {
	rng: TestRng,
	now: u64,
	space: World,
	group: Option<World>,
	/// Each member's record, in the space and in the group.
	members: Vec<EntityId>,
	group_members: Vec<EntityId>,
	devices: Vec<Device>,
	photo: EntityId,
	items: Vec<Item>,
}

impl Maker {
	/// A maker with a device for each entry of `member_of`, of that member.
	fn new(seed: &str, member_of: &[usize], with_group: bool) -> Self {
		let mut rng = TestRng::new(seed);
		let space = World {
			id: rng.space_id(),
			root: no_change(),
			keys: SpaceKeys::new(0, rng.key()),
		};
		let group = with_group.then(|| World {
			id: rng.space_id(),
			root: no_change(),
			keys: SpaceKeys::new(0, rng.key()),
		});
		let count = member_of.iter().max().map_or(0, |last| last + 1);
		let members = (0..count).map(|_| rng.entity_id()).collect();
		let group_members = (0..count).map(|_| rng.entity_id()).collect();
		let group_id = group.as_ref().map_or(space.id, |group| group.id);
		let devices = member_of
			.iter()
			.map(|&member| {
				let mut space_log = Log::new(space.id, Clock::new(DRIFT));
				space_log.expect_governed();
				let mut group_log = Log::new(group_id, Clock::new(DRIFT));
				group_log.expect_governed();
				Device {
					key: rng.signing_key(),
					encryption: DecryptionKey::generate(&mut rng).encryption_key(),
					member,
					space: space_log,
					group: group_log,
				}
			})
			.collect();
		let photo = rng.entity_id();
		Self {
			rng,
			now: millis_at("2026-12-13", 9, 0),
			space,
			group,
			members,
			group_members,
			devices,
			photo,
			items: Vec::new(),
		}
	}

	fn tick(&mut self) -> u64 {
		self.now += 1_000;
		self.now
	}

	fn world(&self, which: Which) -> &World {
		match which {
			Which::Space => &self.space,
			Which::Group => self.group.as_ref().expect("a group"),
		}
	}

	fn log_mut(&mut self, which: Which, device: usize) -> &mut Log {
		match which {
			Which::Space => &mut self.devices[device].space,
			Which::Group => &mut self.devices[device].group,
		}
	}

	fn record(&self, which: Which, member: usize) -> EntityId {
		match which {
			Which::Space => self.members[member],
			Which::Group => self.group_members[member],
		}
	}

	fn listing_of(&mut self, which: Which, device: usize) -> Vec<Operation> {
		let space = self.world(which).id;
		let member = self.record(which, self.devices[device].member);
		let key = self.devices[device].key.clone();
		let encryption = self.devices[device].encryption.clone();
		listing(&mut self.rng, space, (&key, &encryption), member)
	}

	fn making(&mut self, which: Which, member: usize, role: &str) -> Vec<Operation> {
		let record = self.record(which, member);
		making_member(&mut self.rng, record, role)
	}

	/// A device commits operations in a log, as its app does.
	fn commit(&mut self, which: Which, device: usize, operations: Vec<Operation>) -> Parcel {
		let wall = self.tick();
		let keys = self.world(which).keys.clone();
		let key = self.devices[device].key.clone();
		let mut rng = std::mem::replace(&mut self.rng, TestRng::new("placeholder"));
		let parcel = self
			.log_mut(which, device)
			.commit(&key, &keys, operations, wall, &mut rng)
			.expect("commits");
		self.rng = rng;
		parcel
	}

	fn keep(&mut self, label: &'static str, which: Which, parcel: &Parcel) {
		self.items.push(Item {
			label,
			which,
			parcel: parcel.clone(),
		});
	}

	fn caption(&mut self, device: usize, text: &str) -> (Parcel, StatementId) {
		let operation = caption_of(&mut self.rng, self.photo, text);
		let statement = statement_of(&operation);
		(
			self.commit(Which::Space, device, vec![operation]),
			statement,
		)
	}

	fn purge(&mut self, device: usize, statement: StatementId) -> Parcel {
		let (wall, keys) = (self.tick(), self.space.keys.clone());
		let key = self.devices[device].key.clone();
		let mut rng = std::mem::replace(&mut self.rng, TestRng::new("placeholder"));
		let parcel = self.devices[device]
			.space
			.purge(&key, &keys, [statement], wall, &mut rng)
			.expect("makes the purge")
			.only();
		self.rng = rng;
		parcel
	}

	/// Device `to` receives what device `from` has of a log; for the space, the group's
	/// first, which it then follows. Changes of keys that it knows no listing of are not
	/// kept, as a sync drops them.
	fn sync(&mut self, which: Which, from: usize, to: usize) {
		if which == Which::Space && self.group.is_some() {
			self.sync(Which::Group, from, to);
		}
		let wall = self.tick();
		let keys = self.world(which).keys.clone();
		let parcels = match which {
			Which::Space => parcels_of(&self.devices[from].space),
			Which::Group => parcels_of(&self.devices[from].group),
		};
		let log = self.log_mut(which, to);
		for parcel in parcels {
			match log.receive(parcel, &keys, wall) {
				Ok(_) | Err(LogError::UnknownAuthor) => {}
				Err(error) => panic!("takes the change: {error}"),
			}
		}
		if which == Which::Group {
			self.follow(to);
		}
	}

	fn follow(&mut self, device: usize) {
		let Some(group) = &self.group else { return };
		let (group_keys, space_keys) = (group.keys.clone(), self.space.keys.clone());
		let followed = self.devices[device]
			.group
			.followed(&group_keys)
			.expect("reads the group");
		self.devices[device]
			.space
			.follow(vec![followed], &space_keys)
			.expect("follows the group");
	}

	/// Every device receives what every other has.
	fn sync_all(&mut self) {
		let count = self.devices.len();
		for _ in 0..2 {
			for from in 0..count {
				for to in 0..count {
					if from != to {
						self.sync(Which::Space, from, to);
					}
				}
			}
		}
	}

	fn heads(&self, device: usize) -> BTreeSet<ChangeId> {
		self.devices[device].space.heads().infallible()
	}

	/// A change that no device's app makes, signed with `author`.
	fn create(
		&mut self,
		author: &SigningKey,
		keys: &SpaceKeys,
		(kind, parents, millis): (Kind, BTreeSet<ChangeId>, u64),
		payload: Payload,
		purges: Purges,
	) -> Parcel {
		let mut draft = Draft::new(parents, Timestamp::new(millis, 0), payload);
		draft.kind = kind;
		draft.purges = purges;
		Change::create(self.space.id, keys, author, &draft, &mut self.rng)
	}

	/// An ordinary caption that no device's app makes, by `author` on `parents`.
	fn create_caption(
		&mut self,
		author: &SigningKey,
		keys: &SpaceKeys,
		(parents, millis): (BTreeSet<ChangeId>, u64),
		text: &str,
	) -> Parcel {
		let op = caption_of(&mut self.rng, self.photo, text);
		self.create(
			author,
			keys,
			(Kind::Ordinary, parents, millis),
			Payload::from(vec![op]),
			Purges::default(),
		)
	}

	/// An assertion of a text value.
	fn text(&mut self, entity: EntityId, field: FieldName, text: &str) -> Operation {
		assert(&mut self.rng, entity, field, Value::Text(text.to_owned()))
	}

	/// The corpus made, received a minute after its last change.
	fn corpus(mut self) -> Corpus {
		let wall = self.tick() + 60_000;
		Corpus {
			items: self.items,
			space: self.space,
			group: self.group,
			wall,
		}
	}

	/// The latest timestamp's milliseconds among a device's heads.
	fn latest(&self, device: usize) -> u64 {
		self.heads(device)
			.iter()
			.filter_map(|&id| self.devices[device].space.change(id).infallible())
			.map(|change| change.timestamp().millis())
			.max()
			.unwrap_or(0)
	}
}

const FOUNDER: usize = 0;
const PARTNER: usize = 1;
const SISTER: usize = 2;

/// A purge of the given changes alone.
fn purging(changes: impl IntoIterator<Item = ChangeId>) -> Purges {
	Purges {
		changes: changes.into_iter().collect(),
		..Purges::default()
	}
}

/// A family's space: the founder, admin, with a phone, a laptop and a tablet listed later;
/// the partner, editor, with a phone and an old phone that she revokes; the sister, viewer,
/// with a phone; and changes of an outsider, of the revoked phone and of faulty devices.
pub(crate) fn family() -> Corpus {
	let mut m = Maker::new(
		"header log family",
		&[FOUNDER, FOUNDER, PARTNER, SISTER, FOUNDER, PARTNER],
		false,
	);
	let caption_admin = members_write_and_purge(&mut m);
	outsider(&mut m, &caption_admin);
	rejected_by_headers(&mut m);
	refused_or_named_wrongly(&mut m, &caption_admin);
	m.corpus()
}

/// The family's members write, purge and restore, and one revokes a device of hers.
/// Returns the admin's caption, which others purge.
fn members_write_and_purge(m: &mut Maker) -> Parcel {
	let s = Which::Space;
	let mut founding = m.making(s, FOUNDER, ADMIN);
	founding.extend(m.listing_of(s, 0));
	let root = m.commit(s, 0, founding);
	m.space.root = root.id();
	m.keep("root", s, &root);
	let ops = m.listing_of(s, 1);
	let p = m.commit(s, 0, ops);
	m.keep("list-laptop", s, &p);
	for (member, device, role, label) in [
		(PARTNER, 2, EDITOR, "invite-editor"),
		(SISTER, 3, VIEWER, "invite-viewer"),
	] {
		let mut ops = m.making(s, member, role);
		ops.extend(m.listing_of(s, device));
		let p = m.commit(s, 0, ops);
		m.keep(label, s, &p);
	}
	m.sync_all();

	let (caption_admin, statement_admin) = m.caption(0, "Grandma at the lake");
	m.keep("caption-admin", s, &caption_admin);
	let (p, statement_laptop) = m.caption(1, "From the laptop");
	m.keep("caption-laptop", s, &p);
	let (caption_editor, statement_editor) = m.caption(2, "At the lake, 1971");
	m.keep("caption-editor", s, &caption_editor);
	// The viewer writes on a record that is not hers: it does not count.
	let (p, _) = m.caption(3, "A viewer's caption");
	m.keep("caption-viewer", s, &p);
	let phone = replica_record(m.space.id, m.devices[3].key.verifying_key());
	let op = m.text(phone, fields::NAME, "Her phone");
	let p = m.commit(s, 3, vec![op]);
	m.keep("viewer-own-record", s, &p);
	m.sync_all();

	let ops = m.listing_of(s, 4);
	let p = m.commit(s, 0, ops);
	m.keep("list-tablet", s, &p);
	m.sync_all();
	let (p, _) = m.caption(4, "From the tablet");
	m.keep("tablet-writes", s, &p);
	let ops = m.listing_of(s, 5);
	let p = m.commit(s, 2, ops);
	m.keep("list-old-phone", s, &p);
	m.sync_all();
	let (p, statement_old) = m.caption(5, "From the old phone");
	m.keep("old-phone-writes", s, &p);
	m.sync_all();

	// The editor revokes her old phone, which writes and purges before it hears of it,
	// and writes again after.
	let revoked = m.devices[5].key.verifying_key();
	let record = replica_record(m.space.id, revoked.clone());
	let op = m.text(record, fields::REVOKED, &revoked.to_text());
	let p = m.commit(s, 2, vec![op]);
	m.keep("revoke-old-phone", s, &p);
	let (p, _) = m.caption(5, "Written after the revocation, not knowing");
	m.keep("revoked-writes", s, &p);
	let p = m.purge(5, statement_old);
	m.keep("revoked-purges", s, &p);
	m.sync_all();
	let (p, _) = m.caption(5, "Written after the revocation, knowing");
	m.keep("revoked-writes-after", s, &p);
	m.sync_all();

	// Purges that count, by the admin, and that do not, by the viewer, and by the editor of
	// what is not hers.
	let p = m.purge(0, statement_editor);
	m.keep("admin-purges", s, &p);
	let p = m.purge(3, statement_admin);
	m.keep("viewer-purges", s, &p);
	let p = m.purge(2, statement_admin);
	m.keep("editor-purges-other", s, &p);
	m.sync_all();

	// The admin restores what she purged, and purges another caption for good.
	let (now, keys) = (m.tick(), m.space.keys.clone());
	let admin = m.devices[0].key.clone();
	let mut rng = std::mem::replace(&mut m.rng, TestRng::new("placeholder"));
	let p = m.devices[0]
		.space
		.restore_purged(&admin, &keys, purging([caption_editor.id()]), now, &mut rng)
		.expect("restores");
	m.rng = rng;
	m.keep("admin-restores", s, &p);
	m.sync_all();
	let p = m.purge(0, statement_laptop);
	m.keep("admin-purges-for-good", s, &p);
	m.sync_all();

	// A second space key, as after a rotation.
	m.space.keys.insert(0x5eed_0000_0000_0001, m.rng.key());
	m.space.keys.write_with(Some(0x5eed_0000_0000_0001));
	let (p, _) = m.caption(0, "Under the second key");
	m.keep("second-key", s, &p);
	m.sync_all();
	caption_admin
}

/// A key that no governing change lists, but that has the space key, writes, lists itself
/// and purges; and a listed device builds on what it wrote.
fn outsider(m: &mut Maker, caption_admin: &Parcel) {
	let s = Which::Space;
	let outsider = m.rng.signing_key();
	let outsider_encryption = DecryptionKey::generate(&mut m.rng).encryption_key();
	let (keys, first) = (m.space.keys.clone(), m.space.keys.writing_with(0));
	let heads = m.heads(0);
	let at = m.tick();
	let outsider_caption = m.create_caption(&outsider, &first, (heads.clone(), at), "spam");
	m.keep("outsider-writes", s, &outsider_caption);
	let member = m.rng.entity_id();
	let mut ops = making_member(&mut m.rng, member, ADMIN);
	ops.extend(listing(
		&mut m.rng,
		m.space.id,
		(&outsider, &outsider_encryption),
		member,
	));
	let at = m.tick();
	let p = m.create(
		&outsider,
		&first,
		(Kind::Governing, heads.clone(), at),
		Payload::from(ops),
		Purges::default(),
	);
	m.keep("outsider-lists-itself", s, &p);
	let at = m.tick();
	let p = m.create(
		&outsider,
		&first,
		(Kind::Ordinary, heads, at),
		Payload::default(),
		purging([caption_admin.id()]),
	);
	m.keep("outsider-purges", s, &p);
	let laptop = m.devices[1].key.clone();
	let at = m.tick();
	let p = m.create_caption(
		&laptop,
		&keys,
		(BTreeSet::from([outsider_caption.id()]), at),
		"on spam",
	);
	m.keep("listed-on-outsider", s, &p);
}

/// Changes that their headers reject for good, with what builds on them.
fn rejected_by_headers(m: &mut Maker) {
	let s = Which::Space;
	let (admin, keys) = (m.devices[0].key.clone(), m.space.keys.clone());
	let heads = m.heads(0);
	let at = m.tick();
	let op = m.text(m.members[SISTER], fields::ROLE, EDITOR);
	let governing_epoch = m.create(
		&admin,
		&keys,
		(Kind::Governing, heads.clone(), at),
		Payload::from(vec![op]),
		Purges::default(),
	);
	m.keep("governing-epoch", s, &governing_epoch);
	let latest = m.latest(0);
	let not_after = m.create_caption(&admin, &keys, (heads.clone(), latest), "too early");
	m.keep("not-after-parents", s, &not_after);
	for (parent, labels) in [
		(
			governing_epoch.id(),
			["child-of-rejected", "grandchild-of-rejected"],
		),
		(
			not_after.id(),
			["child-of-not-after", "grandchild-of-not-after"],
		),
	] {
		let mut parent = parent;
		for label in labels {
			let at = m.tick();
			let p = m.create_caption(&admin, &keys, (BTreeSet::from([parent]), at), label);
			m.keep(label, s, &p);
			parent = p.id();
		}
	}
	let at = m.tick();
	let p = m.create(
		&admin,
		&keys,
		(Kind::Ordinary, heads.clone(), at),
		Payload::default(),
		purging([m.space.root]),
	);
	m.keep("purges-governing", s, &p);
	// A change that the tablet makes and the admin's phone does not have, and the phone's
	// purge of it.
	let (tablet_late, _) = m.caption(4, "Not seen by the phone");
	m.keep("tablet-late", s, &tablet_late);
	let at = m.tick();
	let p = m.create(
		&admin,
		&keys,
		(Kind::Ordinary, heads, at),
		Payload::default(),
		purging([tablet_late.id()]),
	);
	m.keep("purges-not-ancestor", s, &p);
	let at = m.tick();
	let mut ops = making_member(&mut m.rng, m.members[FOUNDER], ADMIN);
	let encryption = m.devices[0].encryption.clone();
	ops.extend(listing(
		&mut m.rng,
		m.space.id,
		(&admin, &encryption),
		m.members[FOUNDER],
	));
	let p = m.create(
		&admin,
		&keys.writing_with(0),
		(Kind::Governing, BTreeSet::new(), at),
		Payload::from(ops),
		Purges::default(),
	);
	m.keep("second-root", s, &p);
	let at = m.tick();
	let p = m.create_caption(&admin, &keys, (BTreeSet::new(), at), "no parents");
	m.keep("ungoverned-root", s, &p);
}

/// Changes that their headers refuse, and a change with another's payload, then with its
/// own.
fn refused_or_named_wrongly(m: &mut Maker, caption_admin: &Parcel) {
	let s = Which::Space;
	let (admin, keys) = (m.devices[0].key.clone(), m.space.keys.clone());
	let heads = m.heads(0);
	let at = m.tick();
	let good = m.create_caption(&admin, &keys, (heads.clone(), at), "forged");
	let Cbor::Array(mut items) = cbor::decode(&cbor::to_vec(&good.change)).expect("decodes") else {
		panic!("a change is an array");
	};
	let Cbor::Array(signature) = &mut items[2] else {
		panic!("the signature is an array");
	};
	let Cbor::Bytes(bytes) = &mut signature[1] else {
		panic!("the signature's bytes");
	};
	bytes[0] ^= 1;
	let forged = Parcel {
		change: cbor::from_slice(&cbor::encode(&Cbor::Array(items))).expect("well-formed"),
		..good
	};
	m.keep("bad-signature", s, &forged);
	let far = m.now + 3 * DRIFT;
	let p = m.create_caption(&admin, &keys, (heads.clone(), far), "from the future");
	m.keep("far-future", s, &p);
	let at = m.tick();
	let op = m.text(m.members[SISTER], fields::ROLE, VIEWER);
	let p = m.create(
		&admin,
		&keys.writing_with(0),
		(Kind::Governing, heads.clone(), at),
		Payload::from(vec![op]),
		purging([caption_admin.id()]),
	);
	m.keep("mixed-governing", s, &p);
	let at = m.tick();
	let right = m.create_caption(&admin, &keys, (heads, at), "with a wrong payload");
	let wrong = Parcel {
		payload: caption_admin.payload.clone(),
		..right.clone()
	};
	m.keep("wrong-payload", s, &wrong);
	m.keep("wrong-payload", s, &right);
}

const MOTHER: usize = 0;
const SON: usize = 1;
const GRANDMA: usize = 2;

/// A family's space that follows a household's group: the son is listed in the group alone,
/// and writes in the space through it.
pub(crate) fn groups() -> Corpus {
	let mut m = Maker::new("header log groups", &[MOTHER, SON, GRANDMA], true);
	let (s, g) = (Which::Space, Which::Group);
	for (which, label) in [(g, "group-root"), (s, "space-root")] {
		let mut founding = m.making(which, MOTHER, ADMIN);
		founding.extend(m.listing_of(which, 0));
		let p = m.commit(which, 0, founding);
		match which {
			Which::Space => m.space.root = p.id(),
			Which::Group => m.group.as_mut().expect("a group").root = p.id(),
		}
		m.keep(label, which, &p);
	}
	let mut ops = m.making(g, SON, EDITOR);
	ops.extend(m.listing_of(g, 1));
	let p = m.commit(g, 0, ops);
	m.keep("group-invites-son", g, &p);
	m.sync(g, 0, 1);
	let mut ops = m.making(s, GRANDMA, VIEWER);
	ops.extend(m.listing_of(s, 2));
	let p = m.commit(s, 0, ops);
	m.keep("space-invites-grandma", s, &p);

	// The mother adds the household to the family as editors.
	let group = m.group.clone().expect("a group");
	let record = m.rng.entity_id();
	let reference = GroupRef {
		group: group.id,
		root: group.root,
		key: nibkeep_crypto::key_hash(group.keys.space_keys().next().expect("a key").1),
	};
	let addition = m.rng.statement_id();
	let ops = vec![
		Operation::assert(Statement::new(
			addition,
			record,
			fields::GROUP,
			Value::Text(reference.to_text()),
		)),
		m.text(record, fields::ROLE, EDITOR),
	];
	let p = m.commit(s, 0, ops);
	m.keep("space-adds-group", s, &p);
	m.sync_all();
	let (p, _) = m.caption(1, "before the agreement");
	m.keep("son-writes-early", s, &p);
	let joining = Joining {
		space: m.space.id,
		root: m.space.root,
		addition,
	};
	let agreements = m.rng.entity_id();
	let op = m.text(agreements, fields::JOINED, &joining.to_text());
	let p = m.commit(g, 0, vec![op]);
	m.keep("group-agrees", g, &p);
	m.follow(0);
	let heads = m.devices[0]
		.group
		.followed(&group.keys)
		.expect("reads the group")
		.heads();
	let anchor = Anchor {
		group: group.id,
		changes: heads,
	};
	let op = m.text(record, fields::ANCHOR, &anchor.to_text());
	let p = m.commit(s, 0, vec![op]);
	m.keep("space-anchors", s, &p);
	m.sync_all();
	let (p, _) = m.caption(1, "after the anchor");
	m.keep("son-writes", s, &p);
	let phone = replica_record(m.space.id, m.devices[1].key.verifying_key());
	let op = m.text(phone, fields::NAME, "The son's phone");
	let p = m.commit(s, 1, vec![op]);
	m.keep("son-names-own-phone", s, &p);
	m.sync_all();
	let (p, _) = m.caption(2, "a viewer's");
	m.keep("grandma-writes", s, &p);
	m.corpus()
}
