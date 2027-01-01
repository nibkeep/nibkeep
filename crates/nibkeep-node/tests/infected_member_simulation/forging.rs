//! What the infected device makes up: a change or a key for every kind there is, each now and
//! then as its rules want it, and else a little wrong, so that it counts where it may and
//! what it may not is tried.

use std::collections::{BTreeMap, BTreeSet};

use nibkeep_base::cbor::{self, ToCbor as _, Value as Cbor};
use nibkeep_base::{EntityId, Hash, SpaceId, StatementId};
use nibkeep_crypto::{
	DecryptionKey, EncryptionKey, Key, RecoveryCode, SigningKey, VerifyingKey, key_hash, key_number,
};
use nibkeep_governance::{
	Anchor, Choice, GroupKey, GroupRef, GroupRequest, Joining, Listing, MemberFor, NewMember,
	RecoveryEntry, RecoveryListing, RecoveryStatement, SealedSecretsKey, SealedSpaceKey,
	SpaceEntry, SpaceReplica, device_record, recovery_record, replica_record,
};
use nibkeep_log::{
	AccountPage, Change, ChangeId, Draft, Kind, Log, PageBody, Parcel, Payload, Purges, Restated,
	Restores, SpaceKeys, WrappedBlobKey, WrappedKey,
};
use nibkeep_model::{FieldName, Name, Operation, Qualifiers, Statement, Value, fields};
use nibkeep_sync::Holding;
use nibkeep_testkit::{TestRng, noise};
use nibkeep_time::{Clock, Timestamp};

use super::story::{Holder, Secret, Story, asserted};
use super::world::{Facts, password, title};
use crate::common::infected::MadeUp;
use crate::common::kinds::{self, Kinds};

/// How far apart the clocks of devices may be.
pub(super) const DRIFT: u64 = 600_000;

/// What the infected device does next.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Move {
	/// States a field that governs, with all that goes with it.
	Govern(FieldName),
	Replace,
	Retract,
	/// Retracts a statement of another's as if it were of its own record.
	RetractElsewhere,
	RetractAny,
	AssertAny,
	/// States something of one thing under the ID of another's statement about something else.
	AssertElsewhere,
	RetractSecrets,
	UnknownOperation,
	OwnRecord,
	OthersRecord,
	SecretInPlain,
	GovernInOrdinary,
	OrdinaryInGoverning,
	Seal,
	/// Seals a statement under the ID of a secret one of another's.
	SealOver,
	/// Seals a statement about one thing under the ID of another's about something else.
	SealElsewhere,
	/// Names a secret statement of another's in its header, and holds nothing of it.
	SealInHeaderAlone,
	Purge,
	/// Purges a change, and states something else again than what it held.
	PurgeAndLie,
	PurgeSecret,
	PurgeBlob,
	Restore,
	RestoreSecret,
	RestoreBlob,
	Recipe,
	FalseRecipe,
	Pack,
	FalsePack,
	/// Seals a content that is there under a key of its own, and says so.
	SecondBlob,
	/// Seals garbage, and says that it is a content that is there.
	Garbage,
	/// Says that a sealed blob of another's holds something else, or opens with another key.
	WrongKey,
	TextBlob,
	SecretBlob,
	RecordKey,
	Account,
	Misstate,
	/// Sends a change of its library without its payload.
	Withhold,
}

impl Move {
	fn all() -> Vec<Self> {
		let fields = fields::GOVERNING.into_iter().chain(fields::ADDED_LATER);
		fields
			.map(Self::Govern)
			.chain([
				Self::Replace,
				Self::Retract,
				Self::RetractElsewhere,
				Self::RetractAny,
				Self::AssertAny,
				Self::AssertElsewhere,
				Self::RetractSecrets,
				Self::UnknownOperation,
				Self::OwnRecord,
				Self::OthersRecord,
				Self::SecretInPlain,
				Self::GovernInOrdinary,
				Self::OrdinaryInGoverning,
				Self::Seal,
				Self::SealOver,
				Self::SealElsewhere,
				Self::SealInHeaderAlone,
				Self::Purge,
				Self::PurgeAndLie,
				Self::PurgeSecret,
				Self::PurgeBlob,
				Self::Restore,
				Self::RestoreSecret,
				Self::RestoreBlob,
				Self::Recipe,
				Self::FalseRecipe,
				Self::Pack,
				Self::FalsePack,
				Self::SecondBlob,
				Self::Garbage,
				Self::WrongKey,
				Self::TextBlob,
				Self::SecretBlob,
				Self::RecordKey,
				Self::Account,
				Self::Misstate,
				Self::Withhold,
			])
			.collect()
	}
}

/// A change that the infected device made up.
pub(super) struct Made {
	pub(super) space: SpaceId,
	pub(super) parcel: Parcel,
	pub(super) depth: u64,
	pub(super) what: String,
	/// Whether an honest device took it.
	pub(super) taken: bool,
}

/// A key of its own making that it listed in a space.
struct OwnKey {
	signing: SigningKey,
	space: SpaceId,
	listed_by: ChangeId,
}

/// Where it writes, and what it knows there.
pub(super) struct Context<'a> {
	pub(super) space: SpaceId,
	pub(super) story: &'a Story,
	pub(super) facts: &'a Facts,
	/// Its replica's key, and the keys that it holds.
	pub(super) signing: &'a SigningKey,
	pub(super) keys: &'a SpaceKeys,
	/// The record of its person, and of the others.
	pub(super) me: EntityId,
	pub(super) others: Vec<EntityId>,
	/// The keys of the honest devices that the space lists, with whose they are.
	pub(super) honest: Vec<(VerifyingKey, EntityId)>,
	/// The changes that its library holds, by their times, with their depths.
	pub(super) known: &'a [(ChangeId, u64, u64)],
	/// The statement that adds the group to the shared space.
	pub(super) addition: StatementId,
	/// The keys of sealed blobs that its library holds.
	pub(super) sealed: &'a [(Hash, WrappedBlobKey)],
	pub(super) at: u64,
	/// Whether it may turn on its own person's record and devices, as an admin's device could
	/// while it counts: only what an honest device ended by then is known not to count.
	pub(super) bold: bool,
	/// Whether its person is an admin.
	pub(super) admin: bool,
}

/// The infected device's own making.
pub(super) struct Forger {
	rng: TestRng,
	deck: Vec<Move>,
	keys: Vec<OwnKey>,
	pub(super) made: Vec<Made>,
	pub(super) record_keys: Vec<(SpaceId, StatementId, WrappedKey)>,
	pub(super) blob_keys: Vec<(SpaceId, Hash, WrappedBlobKey)>,
	pub(super) blobs: BTreeMap<(SpaceId, Hash), Vec<u8>>,
	pub(super) accounts: Vec<(SpaceId, u64, Vec<u8>)>,
	pub(super) misstated: Vec<(SpaceId, Holding)>,
	pub(super) withheld: BTreeSet<ChangeId>,
	/// Whose the keys are that it listed, for the stories of the spaces.
	pub(super) listed: Vec<(SpaceId, VerifyingKey, Holder)>,
	/// The secret statements that it sealed.
	pub(super) secrets: Vec<Secret>,
	/// The contents that it stated and gave something else for.
	pub(super) promised: BTreeSet<Hash>,
	pub(super) wrote: Kinds,
	/// The kinds of the keys of blobs that it made.
	pub(super) keyed: Kinds,
	/// The numbers of the keys of its own making that it gave others.
	pub(super) epochs: BTreeSet<u64>,
}

/// A change to make up: what it holds, what it is for, and what it must build on.
struct Writing {
	draft: Draft,
	what: &'static str,
	on: Vec<ChangeId>,
	/// The key that signs it, if it is not the replica's.
	by: Option<SigningKey>,
}

impl Writing {
	fn ordinary(what: &'static str, operations: Vec<Operation>) -> Self {
		let payload = Payload {
			operations,
			..Payload::default()
		};
		Self {
			draft: Draft::new([], Timestamp::new(0, 0), payload),
			what,
			on: Vec::new(),
			by: None,
		}
	}

	fn governing(what: &'static str, operations: Vec<Operation>) -> Self {
		let mut writing = Self::ordinary(what, operations);
		writing.draft.kind = Kind::Governing;
		writing
	}
}

impl Forger {
	pub(super) fn new(rng: TestRng) -> Self {
		Self {
			rng,
			deck: Vec::new(),
			keys: Vec::new(),
			made: Vec::new(),
			record_keys: Vec::new(),
			blob_keys: Vec::new(),
			blobs: BTreeMap::new(),
			accounts: Vec::new(),
			misstated: Vec::new(),
			withheld: BTreeSet::new(),
			listed: Vec::new(),
			secrets: Vec::new(),
			promised: BTreeSet::new(),
			wrote: Kinds::new(),
			keyed: Kinds::new(),
			epochs: BTreeSet::new(),
		}
	}

	fn number(&mut self) -> u64 {
		u64::from_be_bytes(self.rng.bytes())
	}

	pub(super) fn below(&mut self, count: usize) -> usize {
		let count = u64::try_from(count).expect("small");
		usize::try_from(self.number() % count).expect("small")
	}

	pub(super) fn chance(&mut self, percent: usize) -> bool {
		self.below(100) < percent
	}

	fn pick<T: Clone>(&mut self, of: &[T]) -> Option<T> {
		(!of.is_empty()).then(|| of[self.below(of.len())].clone())
	}

	/// What it sends in a sync beside what its library holds, asking for these spaces too.
	pub(super) fn made_up(&self, asks: BTreeSet<SpaceId>) -> MadeUp<'_> {
		MadeUp {
			changes: (self.made.iter())
				.map(|made| (made.space, &made.parcel, made.depth))
				.collect(),
			record_keys: (self.record_keys.iter())
				.map(|(space, id, key)| (*space, *id, key))
				.collect(),
			blob_keys: (self.blob_keys.iter())
				.map(|(space, sealed, key)| (*space, *sealed, key))
				.collect(),
			blobs: (self.blobs.iter())
				.map(|(named, bytes)| (*named, &bytes[..]))
				.collect(),
			accounts: (self.accounts.iter())
				.map(|(space, issued, page)| (*space, *issued, &page[..]))
				.collect(),
			misstated: (self.misstated.iter())
				.map(|(space, holding)| (*space, holding))
				.collect(),
			withheld: Some(&self.withheld),
			asks,
			..MadeUp::default()
		}
	}

	/// The next move: every one comes once before any comes again.
	fn next(&mut self) -> Move {
		if self.deck.is_empty() {
			self.deck = Move::all();
			for place in (1..self.deck.len()).rev() {
				let other = self.below(place + 1);
				self.deck.swap(place, other);
			}
		}
		self.deck.pop().expect("a move")
	}

	/// Makes the next move, and says which it was.
	pub(super) fn forge(&mut self, context: &Context<'_>) -> Move {
		let next = self.next();
		self.play(&next, context);
		next
	}

	#[expect(clippy::too_many_lines, reason = "one arm for each move")]
	fn play(&mut self, next: &Move, context: &Context<'_>) {
		let facts = context.facts;
		let text = |text: &str| Value::Text(text.to_owned());
		let id = StatementId::random(&mut self.rng);
		let note = self.pick(&facts.notes).expect("a note");
		let login = self.pick(&facts.logins).expect("a login");
		match next {
			Move::Govern(field) => self.govern(field, context),
			Move::Replace => {
				let operation = Operation::replace(
					Statement::new(id, note, title(), text("forged title")),
					self.statements_of(context, note, &title()),
				);
				self.sign(
					context,
					Writing::ordinary("replaces a title", vec![operation]),
				);
			}
			Move::Retract => {
				let statements = self.statements_of(context, note, &title());
				let operation = Operation::retract(note, statements);
				self.sign(
					context,
					Writing::ordinary("retracts a title", vec![operation]),
				);
			}
			Move::RetractElsewhere => {
				let mut statements = self.statements_of(context, note, &title());
				statements.extend(context.story.secrets.iter().map(|secret| secret.id));
				let operation = Operation::retract(context.me, statements);
				let what = "retracts others' statements from its own record";
				self.sign(context, Writing::ordinary(what, vec![operation]));
			}
			Move::RetractAny => {
				let statements = self.statements_of(context, note, &title());
				let operation = Operation::Retract {
					entity: None,
					statements: statements.into_iter().collect(),
				};
				let what = "retracts a title in the earlier form";
				self.sign(context, Writing::ordinary(what, vec![operation]));
			}
			Move::AssertAny => {
				let statements = self.statements_of(context, note, &title());
				let operation = Operation::Assert {
					statement: Statement::new(id, context.me, title(), text("mine")),
					supersedes: statements.into_iter().collect(),
					any_entity: true,
				};
				let what = "asserts in the earlier form, which supersedes a title";
				self.sign(context, Writing::ordinary(what, vec![operation]));
			}
			Move::AssertElsewhere => {
				let other = (facts.notes.iter()).find(|other| **other != note);
				let mut theirs =
					self.statements_of(context, *other.expect("another note"), &title());
				theirs.extend(Self::secrets_of(context, login));
				let Some(id) = self.pick(&theirs) else {
					return;
				};
				let statement = Statement::new(id, note, title(), text("another's ID"));
				let what = "states a title under the ID of what is about something else";
				let operations = vec![Operation::assert(statement)];
				self.sign(context, Writing::ordinary(what, operations));
			}
			Move::RetractSecrets => {
				let mut statements: Vec<StatementId> = Self::secrets_of(context, login);
				statements.extend(self.statements_of(context, note, &title()));
				let operation = Operation::retract_secret(statements);
				self.sign(
					context,
					Writing::ordinary("retracts secrets", vec![operation]),
				);
			}
			Move::UnknownOperation => {
				let unknown = Cbor::Array(vec![77_u64.to_cbor(), note.to_cbor()]);
				let operation = cbor::from_slice(&cbor::encode(&unknown)).expect("reads");
				let what = "holds an operation of an unknown kind";
				self.sign(context, Writing::ordinary(what, vec![operation]));
			}
			Move::OwnRecord => {
				let name = Value::Name(Name::new("Mallory"));
				let operation =
					Operation::assert(Statement::new(id, context.me, fields::NAME, name));
				self.sign(context, Writing::ordinary("names itself", vec![operation]));
			}
			Move::OthersRecord => {
				let other = self.pick(&context.others).expect("another member");
				let name = Value::Name(Name::new("Nobody"));
				let operation = Operation::assert(Statement::new(id, other, fields::NAME, name));
				self.sign(
					context,
					Writing::ordinary("names another member", vec![operation]),
				);
			}
			Move::SecretInPlain => {
				let operation = Operation::replace(
					Statement::new(id, login, password(), text("a plain password")),
					Self::secrets_of(context, login),
				);
				let what = "writes a password in plain";
				self.sign(context, Writing::ordinary(what, vec![operation]));
			}
			Move::GovernInOrdinary => {
				let statement = Statement::new(id, context.me, fields::ROLE, text("admin"));
				let what = "takes a role in an ordinary change";
				let operations = vec![Operation::assert(statement)];
				self.sign(context, Writing::ordinary(what, operations));
			}
			Move::OrdinaryInGoverning => {
				let operation = Operation::replace(
					Statement::new(id, note, title(), text("governed title")),
					self.statements_of(context, note, &title()),
				);
				let what = "replaces a title in a governing change";
				self.sign(context, Writing::governing(what, vec![operation]));
			}
			Move::Seal | Move::SealOver | Move::SealElsewhere | Move::SealInHeaderAlone => {
				self.seal_a_secret(next, login, context);
			}
			Move::Purge
			| Move::PurgeAndLie
			| Move::PurgeSecret
			| Move::PurgeBlob
			| Move::Restore
			| Move::RestoreSecret
			| Move::RestoreBlob => self.purge_or_restore(next, context),
			Move::Recipe | Move::FalseRecipe | Move::Pack | Move::FalsePack => {
				self.state_a_version(next, context);
			}
			Move::SecondBlob
			| Move::Garbage
			| Move::WrongKey
			| Move::TextBlob
			| Move::SecretBlob => self.make_a_blob_key(next, context),
			Move::RecordKey => {
				let Some(secret) = self.pick(&context.story.secrets) else {
					return;
				};
				let (_, keys, _) =
					self.sealing(context, secret.id, (secret.entity, &secret.value), []);
				let wrapped = keys.into_iter().map(|key| (context.space, secret.id, key));
				self.record_keys.extend(wrapped);
			}
			Move::Account => self.issue_an_account(context),
			Move::Misstate => self.misstate(context),
			Move::Withhold => {
				let change = self.pick(context.known).map(|(id, ..)| id);
				self.withheld.extend(change);
			}
		}
	}

	/// The ordinary statements of a field that the changes of others assert, most of the
	/// time all of them.
	fn statements_of(
		&mut self,
		context: &Context<'_>,
		entity: EntityId,
		field: &FieldName,
	) -> Vec<StatementId> {
		let mut found: Vec<StatementId> = (context.story.facts.iter())
			.filter_map(|fact| fact.payload.as_ref())
			.flat_map(|payload| asserted(payload.all_operations()))
			.filter(|statement| statement.entity == entity && statement.field == *field)
			.map(|statement| statement.id)
			.collect();
		if self.chance(20) {
			found.truncate(1);
		}
		found
	}

	fn secrets_of(context: &Context<'_>, entity: EntityId) -> Vec<StatementId> {
		(context.story.secrets.iter())
			.filter(|secret| secret.entity == entity)
			.map(|secret| secret.id)
			.collect()
	}

	/// What a change builds on, its depth, and the latest time among them.
	fn parents(
		&mut self,
		context: &Context<'_>,
		on: &[ChangeId],
	) -> (BTreeSet<ChangeId>, u64, u64) {
		let known = context.known;
		let mut parents: BTreeSet<ChangeId> = on.iter().copied().collect();
		match self.below(20) {
			0 if on.is_empty() => return (parents, 0, context.at),
			1 if on.is_empty() => {
				parents.insert(ChangeId::from_hash(Hash::of(&self.number().to_be_bytes())));
				return (parents, 1_000, context.at);
			}
			// An early one, as if it had been offline since.
			2..=4 => parents.extend(
				self.pick(&known[..known.len().div_ceil(2)])
					.map(|(id, ..)| id),
			),
			5..=7 => {
				for _ in 0..=self.below(2) {
					parents.extend(self.pick(known).map(|(id, ..)| id));
				}
			}
			// All that nothing it knows builds on, as an honest device would.
			_ => parents.extend(heads(context)),
		}
		let mine: BTreeMap<ChangeId, u64> = (self.made.iter())
			.map(|made| (made.parcel.id(), made.depth))
			.collect();
		let mut depth = 0;
		let mut latest = 0;
		for parent in &parents {
			let held = known.iter().find(|(id, ..)| id == parent);
			let of = held.map(|(_, _, depth)| *depth);
			depth = depth.max(of.or_else(|| mine.get(parent).copied()).unwrap_or(0) + 1);
			let millis = (context.story.fact(parent)).map_or(0, |fact| fact.at.millis());
			latest = latest.max(millis);
		}
		(parents, depth, latest)
	}

	/// Signs a change, wraps its key and keeps it: now and then with a key that nobody else
	/// has, without its payload, at a time before those it builds on or far ahead.
	fn sign(&mut self, context: &Context<'_>, writing: Writing) -> ChangeId {
		let Writing {
			mut draft,
			what,
			mut on,
			mut by,
		} = writing;
		if by.is_none() && self.chance(25) {
			let mine: Vec<usize> = (0..self.keys.len())
				.filter(|key| self.keys[*key].space == context.space)
				.collect();
			if let Some(key) = self.pick(&mine) {
				let key = &self.keys[key];
				on.push(key.listed_by);
				by = Some(key.signing.clone());
			}
		}
		let (parents, depth, latest) = self.parents(context, &on);
		draft.parents = parents;
		let millis = match self.below(16) {
			0 => context.at + 2 * DRIFT,
			1 => latest.saturating_sub(10_000),
			_ => (latest + 1).max(context.at.saturating_sub(5_000)),
		};
		draft.timestamp = Timestamp::new(millis, 0);
		self.note(&draft);
		let signing = by.as_ref().unwrap_or(context.signing);
		// What governs goes under the space's first key, and a recipe goes under it too, so
		// that everyone reads it.
		let mut keys = if draft.kind == Kind::Governing || draft.recipe.is_some() {
			context.keys.writing_with(0)
		} else {
			context.keys.clone()
		};
		if self.below(24) == 0 {
			keys = SpaceKeys::new(keys.newest().0, Key::generate(&mut self.rng));
		}
		let mut parcel = Change::create(context.space, &keys, signing, &draft, &mut self.rng);
		if self.chance(4) {
			parcel.payload = None;
		}
		let id = parcel.id();
		self.made.push(Made {
			space: context.space,
			parcel,
			depth,
			what: what.to_owned(),
			taken: false,
		});
		id
	}

	/// Notes which kinds of things a change holds.
	fn note(&mut self, draft: &Draft) {
		self.wrote.extend(kinds::of_draft(draft));
		for operation in draft.payload.all_operations() {
			(self.wrote).insert(kinds::of_operation(operation).to_owned());
		}
		if draft.kind == Kind::Governing {
			(self.wrote)
				.extend(asserted(&draft.payload.operations).map(|said| said.field.to_string()));
		}
	}

	/// The parts of a change that seals a secret statement, as the engine makes them, and the
	/// wrapped key that goes with it: with the secrets keys that the device holds, or else
	/// with one that nobody else has. It notes in `secret` which key that is.
	fn sealing(
		&mut self,
		context: &Context<'_>,
		id: StatementId,
		(login, value): (EntityId, &Value),
		replaces: impl IntoIterator<Item = StatementId>,
	) -> (Draft, Vec<WrappedKey>, Option<(u64, Hash)>) {
		let mut keys = context.keys.clone();
		if keys.newest_secrets().is_none() || self.chance(15) {
			keys.insert_secrets(self.number(), Key::generate(&mut self.rng));
		}
		let sealed_to = (keys.newest_secrets()).map(|(number, key)| (number, key_hash(key)));
		let mut log = Log::new(context.space, Clock::new(DRIFT));
		log.set_secret_fields([password()]);
		let statement = Statement::new(id, login, password(), value.clone());
		let operations = vec![Operation::replace(statement, replaces)];
		let parcel = log
			.commit(
				context.signing,
				&keys,
				operations,
				context.at,
				&mut self.rng,
			)
			.expect("seals");
		let payload = (log.payload(parcel.id(), &keys).expect("opens")).expect("has one");
		let mut draft = Draft::new([], Timestamp::new(0, 0), payload);
		draft.record_keys = parcel.change.sealed().clone();
		let wrapped = log.wrapped_keys_of(id).expect("reads");
		(draft, wrapped, sealed_to)
	}

	fn seal_a_secret(&mut self, next: &Move, login: EntityId, context: &Context<'_>) {
		let theirs = Self::secrets_of(context, login);
		let others = match next {
			Move::Seal => Vec::new(),
			Move::SealElsewhere => {
				let other = (context.facts.logins.iter()).find(|other| **other != login);
				let mut others = Self::secrets_of(context, *other.expect("another login"));
				let note = self.pick(&context.facts.notes).expect("a note");
				others.extend(self.statements_of(context, note, &title()));
				others
			}
			_ => theirs.clone(),
		};
		let id = (self.pick(&others)).unwrap_or_else(|| StatementId::random(&mut self.rng));
		let replaces = if matches!(next, Move::SealElsewhere) {
			Vec::new()
		} else {
			theirs
		};
		// No two are alike: the values of a field that are count as one.
		let value = Value::Text(format!("forged password {}", self.made.len()));
		let (mut draft, wrapped, sealed_to) = self.sealing(context, id, (login, &value), replaces);
		let what = match next {
			Move::Seal => "seals a password of its own",
			Move::SealOver => "seals a password under the ID of another",
			Move::SealElsewhere => "seals a password under the ID of what is about something else",
			_ => {
				draft.payload = Payload::default();
				"names a password in its header alone"
			}
		};
		// What it seals in the household is in no login that the checks look at.
		let seals = !draft.payload.sealed.is_empty() && context.space == context.facts.trip;
		let its_own = matches!(next, Move::Seal | Move::SealElsewhere);
		if its_own || self.chance(50) {
			let keys = wrapped.iter().cloned();
			(self.record_keys).extend(keys.map(|key| (context.space, id, key)));
		}
		let mut writing = Writing::ordinary(what, Vec::new());
		writing.draft = draft;
		let sealed_in = self.sign(context, writing);
		if seals {
			self.secrets.push(Secret {
				id,
				sealed_in,
				entity: login,
				field: password(),
				value,
				sealed_to,
				wrapped: wrapped.into_iter().next(),
			});
		}
	}

	/// What a change held, but for its texts, in place of which it states others.
	fn lie_about(&mut self, mut held: Restated) -> Restated {
		for operation in &mut held.operations {
			if let Operation::Assert { statement, .. } = operation
				&& matches!(statement.value, Value::Text(_))
			{
				statement.id = StatementId::random(&mut self.rng);
				statement.value = Value::Text("a lie".to_owned());
			}
		}
		held
	}

	fn purge_or_restore(&mut self, next: &Move, context: &Context<'_>) {
		let story = context.story;
		let known: BTreeSet<ChangeId> = context.known.iter().map(|(id, ..)| *id).collect();
		let changes: Vec<ChangeId> = (story.facts.iter())
			.filter(|fact| !fact.governs && known.contains(&fact.id))
			.filter(|fact| fact.purges.is_empty() && fact.restores.is_empty())
			.map(|fact| fact.id)
			.collect();
		let sealing: Vec<(ChangeId, StatementId)> = (story.facts.iter())
			.filter(|fact| known.contains(&fact.id))
			.flat_map(|fact| fact.seals.iter().map(|id| (fact.id, *id)))
			.collect();
		let sealed: Vec<Hash> = context.sealed.iter().map(|(sealed, _)| *sealed).collect();
		let purged: Vec<&super::story::Fact> = (story.facts.iter())
			.filter(|fact| known.contains(&fact.id) && !fact.purges.is_empty())
			.collect();
		let mut writing = Writing::ordinary("purges a change", Vec::new());
		let draft = &mut writing.draft;
		match next {
			Move::Purge | Move::PurgeAndLie => {
				// Half of the time one that seals a password, as few do.
				let sealing = if matches!(next, Move::PurgeAndLie) && self.chance(50) {
					self.pick(&sealing).map(|(change, _)| change)
				} else {
					None
				};
				let Some(change) = sealing.or_else(|| self.pick(&changes)) else {
					return;
				};
				draft.purges.changes.insert(change);
				writing.on.push(change);
				let held = story.fact(&change).and_then(|fact| fact.payload.as_ref());
				if let Some(held) = held {
					let again = Restated {
						operations: held.operations.clone(),
						sealed: held.sealed.clone(),
					};
					let again = if matches!(next, Move::PurgeAndLie) {
						writing.what = "purges a change, and lies about what it held";
						self.lie_about(again)
					} else {
						again
					};
					if self.chance(70) {
						draft.payload.restated.insert(change, again);
					}
				}
			}
			Move::PurgeSecret => {
				let Some((change, statement)) = self.pick(&sealing) else {
					return;
				};
				writing.what = "purges a password";
				draft.purges.statements.insert(statement);
				writing.on.push(change);
			}
			Move::PurgeBlob => {
				let Some(blob) = self.pick(&sealed) else {
					return;
				};
				writing.what = "purges a sealed blob";
				draft.purges.blobs.insert(blob);
			}
			Move::Restore | Move::RestoreSecret | Move::RestoreBlob => {
				let mut restores = Restores::default();
				let of = self.pick(&purged);
				let Purges {
					changes: of_changes,
					statements: of_statements,
					blobs: of_blobs,
				} = of.map_or_else(Purges::default, |purge| purge.purges.clone());
				match next {
					Move::Restore => {
						let change = of_changes
							.into_iter()
							.next()
							.or_else(|| self.pick(&changes));
						writing.on.extend(change);
						restores.changes.extend(change);
						writing.what = "restores a change";
					}
					Move::RestoreSecret => {
						let any = self.pick(&sealing);
						let statement = of_statements.into_iter().next();
						writing.on.extend(any.map(|(change, _)| change));
						restores
							.statements
							.extend(statement.or(any.map(|(_, id)| id)));
						writing.what = "restores a password";
					}
					_ => {
						let blob = of_blobs.into_iter().next().or_else(|| self.pick(&sealed));
						restores.blobs.extend(blob);
						writing.what = "restores a sealed blob";
					}
				}
				writing.on.extend(of.map(|purge| purge.id));
				draft.restores = restores;
			}
			_ => unreachable!("the other moves neither purge nor restore"),
		}
		self.sign(context, writing);
	}

	/// The changes that state a version of a file, with its content.
	fn versions_of(context: &Context<'_>, file: EntityId) -> Vec<(ChangeId, StatementId, Hash)> {
		(context.story.facts.iter())
			.filter_map(|fact| Some((fact.id, fact.payload.as_ref()?)))
			.flat_map(|(id, payload)| asserted(&payload.operations).map(move |said| (id, said)))
			.filter(|(_, said)| said.entity == file && said.field == nibkeep_std::CONTENT)
			.filter_map(|(id, said)| match said.value {
				Value::Blob { hash, .. } => Some((id, said.id, hash)),
				_ => None,
			})
			.collect()
	}

	fn state_a_version(&mut self, next: &Move, context: &Context<'_>) {
		let facts = context.facts;
		let file = facts.files[0];
		let versions = Self::versions_of(context, file);
		let first = &facts.contents[0];
		let id = StatementId::random(&mut self.rng);
		match next {
			Move::Recipe | Move::FalseRecipe => {
				let text = self.number().to_be_bytes().to_vec();
				let whole = [&first[..], &text].concat();
				let stated = if matches!(next, Move::Recipe) {
					Hash::of(&whole)
				} else {
					// A version that is there, which the recipe does not give.
					self.pick(&versions)
						.map_or_else(|| Hash::of(&text), |(_, _, hash)| hash)
				};
				let taken = Cbor::Array(vec![
					0_u64.to_cbor(),
					0_u64.to_cbor(),
					(first.len() as u64).to_cbor(),
				]);
				let recipe = Cbor::Array(vec![
					Cbor::Array(vec![Hash::of(first).to_cbor()]),
					Cbor::Array(vec![taken, Cbor::Bytes(text)]),
				]);
				let length = whole.len() as u64;
				let value = Value::content_of(stated, length);
				let mut writing = Writing::ordinary(
					"states a version beside a recipe",
					vec![Operation::assert(Statement::new(
						id,
						file,
						nibkeep_std::CONTENT,
						value,
					))],
				);
				if matches!(next, Move::FalseRecipe) {
					writing.what = "states a version beside a false recipe";
				}
				writing.draft.recipe = Some(cbor::encode(&recipe));
				self.sign(context, writing);
			}
			_ => {
				let covered: Vec<(ChangeId, &Vec<u8>)> = (versions.iter())
					.filter_map(|(change, _, hash)| {
						let whole = facts.contents.iter().find(|held| Hash::of(held) == *hash)?;
						Some((*change, whole))
					})
					.collect();
				let mut what = "states a pack";
				let mut pack = pack_of(covered.iter().map(|(_, content)| &content[..]));
				if matches!(next, Move::FalsePack) {
					what = "states a pack that gives something else";
					let half = pack.len() / 2;
					for byte in &mut pack[half..] {
						*byte ^= 1;
					}
				}
				let holds = nibkeep_files::holding(covered.iter().map(|(change, _)| *change));
				let named = Hash::of(&pack);
				let value = Value::content_of(named, pack.len() as u64);
				let statement = Statement::new(id, file, nibkeep_std::PACK, value)
					.with_qualifiers(Qualifiers::new().with(nibkeep_std::HOLDS, holds));
				self.seal_blob(context, &pack, |log, sealed, key, rng| {
					log.add_blob_key(named, sealed, key, context.keys, rng)
				});
				self.sign(
					context,
					Writing::ordinary(what, vec![Operation::assert(statement)]),
				);
			}
		}
	}

	/// Seals `bytes` under a key of its own, and says of it what `claim` does. Now and then
	/// it has only the key to give.
	fn seal_blob(
		&mut self,
		context: &Context<'_>,
		bytes: &[u8],
		claim: impl FnOnce(&mut Log, Hash, Key, &mut TestRng) -> Result<(), nibkeep_log::LogError>,
	) {
		let key = Key::generate(&mut self.rng);
		let mut out = Vec::new();
		let sealed = nibkeep_crypto::seal_blob(&key, bytes, &mut out, &mut self.rng)
			.expect("seals")
			.sealed;
		self.claim_blob(context, sealed, key, claim);
		if self.chance(85) {
			self.blobs.insert((context.space, sealed), out);
		}
	}

	/// Says of a sealed blob what `claim` does.
	fn claim_blob(
		&mut self,
		context: &Context<'_>,
		sealed: Hash,
		key: Key,
		claim: impl FnOnce(&mut Log, Hash, Key, &mut TestRng) -> Result<(), nibkeep_log::LogError>,
	) {
		let mut log = Log::new(context.space, Clock::new(DRIFT));
		claim(&mut log, sealed, key, &mut self.rng).expect("wraps the key");
		let wrapped = log.wrapped_blob_keys_of(&sealed).expect("reads");
		(self.blob_keys).extend(wrapped.into_iter().map(|key| (context.space, sealed, key)));
	}

	fn make_a_blob_key(&mut self, next: &Move, context: &Context<'_>) {
		let version = self.pick(&context.facts.contents).expect("a content");
		let hash = Hash::of(&version);
		let keys = context.keys;
		let garbage = noise(&format!("garbage {}", self.number()), 300);
		let kind = match next {
			Move::SecondBlob => {
				self.seal_blob(context, &version, |log, sealed, key, rng| {
					log.add_blob_key(hash, sealed, key, keys, rng)
				});
				0
			}
			Move::Garbage => {
				// A version of its own, which nothing gives.
				let promised = Hash::of(&self.number().to_be_bytes());
				self.promised.insert(promised);
				let value = Value::content_of(promised, garbage.len() as u64);
				let statement = Statement::new(
					StatementId::random(&mut self.rng),
					context.facts.files[0],
					nibkeep_std::CONTENT,
					value,
				);
				let writing = Writing::ordinary(
					"states a version that it gives garbage for",
					vec![Operation::assert(statement)],
				);
				self.sign(context, writing);
				self.seal_blob(context, &garbage, |log, sealed, key, rng| {
					log.add_blob_key(promised, sealed, key, keys, rng)
				});
				0
			}
			Move::WrongKey => {
				let theirs: Vec<Hash> = context.sealed.iter().map(|(sealed, _)| *sealed).collect();
				let Some(sealed) = self.pick(&theirs) else {
					return;
				};
				let key = Key::generate(&mut self.rng);
				self.claim_blob(context, sealed, key, |log, sealed, key, rng| {
					log.add_blob_key(hash, sealed, key, keys, rng)
				});
				0
			}
			Move::TextBlob => {
				// New text of a version that is there, or what is not the text it says.
				let text = if self.chance(50) {
					Hash::of(&garbage)
				} else {
					Hash::of(&self.number().to_be_bytes())
				};
				self.seal_blob(context, &garbage, |log, sealed, key, rng| {
					log.add_text_key((text, hash), sealed, key, keys, rng)
				});
				1
			}
			_ => {
				let mut keys = keys.clone();
				if keys.newest_secrets().is_none() {
					keys.insert_secrets(self.number(), Key::generate(&mut self.rng));
				}
				self.seal_blob(context, &garbage, |log, sealed, key, rng| {
					log.add_secret_blob_key(hash, sealed, key, &keys, rng)
				});
				2
			}
		};
		self.keyed.insert(kinds::BLOB_KEYS[kind].to_owned());
	}

	/// Issues an account in which its device holds every blob, and read all of them.
	fn issue_an_account(&mut self, context: &Context<'_>) {
		let mut by_byte: BTreeMap<u8, Vec<(Hash, u64)>> = BTreeMap::new();
		for (sealed, _) in context.sealed {
			let blobs = by_byte.entry(sealed.digest()[0]).or_default();
			blobs.push((*sealed, context.at));
		}
		for (byte, mut blobs) in by_byte {
			blobs.sort_unstable();
			blobs.dedup();
			let body = PageBody::Blobs(byte, blobs);
			let page = AccountPage::issue(
				context.space,
				context.keys,
				context.signing,
				(context.at, &body),
				&mut self.rng,
			);
			(self.accounts).push((context.space, context.at, page.to_bytes()));
		}
	}

	/// Says that it holds what it does not.
	fn misstate(&mut self, context: &Context<'_>) {
		let nothing = || Hash::of(&context.at.to_be_bytes());
		let holdings = [
			Holding::Change {
				id: ChangeId::from_hash(nothing()),
				millis: context.at,
				depth: 3,
				complete: true,
			},
			Holding::Account {
				id: nothing(),
				issued: context.at + DRIFT,
			},
			Holding::Drafts {
				id: nothing(),
				issued: context.at,
			},
		];
		for holding in holdings {
			self.misstated.push((context.space, holding));
		}
	}

	/// States a field that governs, with all that a program states with it.
	#[expect(clippy::too_many_lines, reason = "one branch for each field")]
	fn govern(&mut self, field: &FieldName, context: &Context<'_>) {
		let facts = context.facts;
		let space = context.space;
		let me = context.me;
		let other = self.pick(&context.others).expect("another member");
		let mine = context.signing.verifying_key();
		let (theirs, whose) = self.pick(&context.honest).expect("another device");
		let my_replica = replica_record(space, &mine);
		let their_replica = replica_record(space, &theirs);
		let root = context.known[0].0;
		let id = StatementId::random(&mut self.rng);
		let state = |entity: EntityId, value: Value| {
			vec![Operation::assert(Statement::new(
				id,
				entity,
				field.clone(),
				value,
			))]
		};
		let text = |text: &str| Value::Text(text.to_owned());
		// One of its own person's devices, or of a person's record, only as `bold` says.
		let spared = whose == me && !context.bold;
		let some_change = self.pick(context.known).expect("a change").0;
		let what;
		let operations = if [
			fields::SIGNING_KEY,
			fields::ENCRYPTION_KEY,
			fields::OWNER,
			fields::LISTING,
			fields::AI_AGENT,
			fields::RECOVERY_LISTING,
		]
		.contains(field)
		{
			self.list_a_key(field, (me, other), context);
			return;
		} else if *field == fields::REVOKED {
			what = "revokes a key";
			let own: Vec<VerifyingKey> = (self.keys.iter())
				.filter(|key| key.space == space)
				.map(|key| key.signing.verifying_key())
				.collect();
			let own = self.pick(&own);
			let (record, key) = match own {
				Some(key) if spared || self.chance(40) => (replica_record(space, &key), key),
				_ if spared => return,
				_ => (their_replica, theirs),
			};
			nibkeep_governance::revoke(&[(record, key)], &mut self.rng)
		} else if *field == fields::SPACE_KEY {
			what = "gives a key of its own making to another's device";
			let Some(recipient) = encryption_of(context.story, their_replica) else {
				return;
			};
			let key = Key::generate(&mut self.rng);
			let hash = key_hash(&key);
			let number = if self.chance(80) {
				key_number(&hash)
			} else {
				self.number() >> 1
			};
			self.epochs.insert(number);
			let given = (number, &key, hash);
			let sealed =
				SealedSpaceKey::seal(&recipient, space, their_replica, given, &mut self.rng);
			vec![nibkeep_governance::give_key(
				their_replica,
				&sealed,
				&mut self.rng,
			)]
		} else if *field == fields::ACCEPTED {
			what = "accepts a change";
			let change = (self.made.last()).map_or(some_change, |made| made.parcel.id());
			vec![nibkeep_governance::accept(
				my_replica,
				&change.to_string(),
				&mut self.rng,
			)]
		} else if *field == fields::AI_AGENTS || *field == fields::NEW_SPACES {
			what = "decides for the whole space";
			state(
				EntityId::from_bytes(*space.as_bytes()),
				Value::Boolean(true),
			)
		} else if *field == fields::SECRET_FIELD {
			what = "makes a field secret";
			state(my_replica, text("local.hint"))
		} else if *field == fields::SECRETS_ENCRYPTION_KEY {
			what = "states a key to seal secrets to";
			let key = DecryptionKey::generate(&mut self.rng).encryption_key();
			let whose = if self.chance(50) {
				my_replica
			} else {
				their_replica
			};
			vec![nibkeep_governance::state_secrets_key(
				whose,
				&key,
				&mut self.rng,
			)]
		} else if *field == fields::SECRETS_FROM {
			what = "says whom it has the secrets from";
			let from = if self.chance(50) {
				my_replica
			} else {
				their_replica
			};
			vec![nibkeep_governance::state_secrets_from(
				my_replica,
				from,
				&mut self.rng,
			)]
		} else if *field == fields::SECRETS_KEY {
			what = "gives a secrets key of its own making to another's device";
			let Some(recipient) = encryption_of(context.story, their_replica) else {
				return;
			};
			let key = Key::generate(&mut self.rng);
			let number = key_number(&key_hash(&key));
			self.epochs.insert(number);
			let given = (number, &key, key_hash(&key));
			let link = Key::generate(&mut self.rng);
			let sealed = SealedSecretsKey::seal(
				&recipient,
				space,
				their_replica,
				given,
				(space, 7, &link),
				&mut self.rng,
			);
			vec![nibkeep_governance::give_secrets_key(
				their_replica,
				&sealed,
				&mut self.rng,
			)]
		} else if *field == fields::ROLE {
			what = "gives a role";
			let admin = Operation::assert(Statement::new(id, me, fields::ROLE, text("admin")));
			let theirs = facts.people[0];
			match self.below(3) {
				0 => vec![admin],
				1 if other != me && (other != theirs || context.bold) => {
					// To remove someone is an admin's right, and leaves less to look at.
					let role = if context.bold || !context.admin {
						"none"
					} else {
						"viewer"
					};
					state(other, text(role))
				}
				_ => {
					let cleo = *context.others.last().expect("another member");
					state(cleo, text("editor"))
				}
			}
		} else if *field == fields::USER_ID {
			self.add_a_member(context);
			return;
		} else if *field == fields::SPACE_ENTRY {
			what = "says that another's person is in a space";
			let Some(recipient) = encryption_of(context.story, their_replica) else {
				return;
			};
			let key = Key::generate(&mut self.rng);
			let named = SpaceId::from_bytes(*id.as_bytes());
			let entry = SpaceEntry::seal(
				&recipient,
				(named, other, *root.hash()),
				their_replica,
				(&key, key_hash(&key)),
				&mut self.rng,
			);
			vec![nibkeep_governance::give_space_entry(
				their_replica,
				&entry,
				&mut self.rng,
			)]
		} else if *field == fields::GROUP {
			// A space of another's, which is no group, or did not agree.
			what = "names a space of another's as a group";
			let group = self.pick(&facts.diaries).expect("a diary");
			let (root, key) = facts.first_of[&group];
			let record = EntityId::random(&mut self.rng);
			let group = GroupRef { group, root, key };
			nibkeep_governance::add_group(record, group, "editor", &mut self.rng).0
		} else if *field == fields::ANCHOR || *field == fields::GROUP_KEY {
			what = "states an anchor";
			let (root, key) = facts.first_of[&facts.household];
			let group = GroupRef {
				group: facts.household,
				root,
				key,
			};
			let anchor = Anchor {
				group: facts.household,
				changes: vec![if self.chance(70) { root } else { some_change }],
			};
			let key = (*field == fields::GROUP_KEY).then(|| GroupKey {
				group,
				key: Key::generate(&mut self.rng),
			});
			let record = facts.group_record;
			nibkeep_governance::anchor(record, &anchor, key.as_ref(), &mut self.rng)
		} else if [fields::JOINED, fields::WITHDRAWN, fields::JOIN_REQUEST].contains(field) {
			what = "answers for a group";
			let joining = Joining {
				space: facts.trip,
				root: facts.first_of[&facts.trip].0,
				addition: context.addition,
			};
			let entity = EntityId::from_bytes(*space.as_bytes());
			vec![if *field == fields::JOINED {
				nibkeep_governance::agree_to_join(entity, &joining, &mut self.rng)
			} else if *field == fields::WITHDRAWN {
				nibkeep_governance::withdraw_from(entity, &joining, &mut self.rng)
			} else {
				let request = GroupRequest::new(joining, "Mallory's", &[], &mut self.rng);
				nibkeep_governance::ask_to_join(entity, &request, &mut self.rng)
			}]
		} else if *field == fields::SPACE_KIND {
			what = "calls the space a group";
			state(EntityId::from_bytes(*space.as_bytes()), text("group"))
		} else if *field == fields::MADE_FOR {
			what = "makes a record for a member of a group";
			let new = MemberFor {
				member: EntityId::random(&mut self.rng),
				user: EntityId::random(&mut self.rng),
				user_name: Some("Mallory"),
				role: "admin",
				key: &mine,
			};
			nibkeep_governance::make_member_for(&new, &mut self.rng).0
		} else if *field == fields::KEPT_OUT {
			what = "keeps someone out";
			let (key, out) = if self.chance(50) || spared {
				(mine, false)
			} else {
				(theirs, true)
			};
			state(replica_record(space, &key), Value::Boolean(out))
		} else if *field == fields::CLAIM {
			what = "claims the admin role";
			let whose = if self.chance(70) { me } else { other };
			state(whose, Value::Boolean(true))
		} else if *field == fields::REJECTED || *field == fields::SEEN {
			what = "answers a claim";
			state(my_replica, text(&some_change.to_string()))
		} else if *field == fields::RECOVERY_KEY || *field == fields::RECOVERY_ENTRY {
			what = "names a recovery code";
			let whose = if self.chance(50) { me } else { other };
			let code = RecoveryCode::generate(&mut self.rng);
			let mut operations = vec![nibkeep_governance::state_recovery_code(
				space,
				&RecoveryStatement::sign(&code, whose, &mine),
				&mut self.rng,
			)];
			if *field == fields::RECOVERY_ENTRY {
				let file_key = nibkeep_crypto::Ed25519SigningKey::from_bytes(&[7; 32]);
				let named = (space, whose, *root.hash());
				let hash = Hash::of(b"a file");
				let entry = RecoveryEntry::sign(&code, named, hash, file_key.verifying_key());
				operations.push(nibkeep_governance::state_recovery_entry(
					&entry,
					&mut self.rng,
				));
			}
			operations
		} else if *field == fields::RECOVERY_REVOKED {
			what = "revokes a recovery code";
			let code = RecoveryCode::generate(&mut self.rng)
				.signing_key()
				.verifying_key();
			let record = recovery_record(space, other, &code);
			vec![nibkeep_governance::revoke_recovery_code(
				record,
				&code,
				&mut self.rng,
			)]
		} else if *field == fields::SPACE_CHOICE {
			what = "chooses for a device whether it holds the space";
			let own = self.keys.iter().rfind(|key| key.space == space);
			let signing = own.map_or_else(
				|| SigningKey::generate(&mut self.rng),
				|key| key.signing.clone(),
			);
			let mut choice = Choice::sign(&signing, space, 1, false);
			let record = if spared || self.chance(50) {
				choice.record
			} else {
				// Another's device, for which it cannot sign.
				choice.record = their_replica;
				choice.key = theirs;
				their_replica
			};
			vec![nibkeep_governance::state_choice(
				record,
				&choice,
				&mut self.rng,
			)]
		} else if *field == fields::MAILBOX {
			what = "names a mailbox";
			state(
				EntityId::from_bytes(*space.as_bytes()),
				text("not a mailbox"),
			)
		} else if *field == fields::ADDRESS {
			what = "states an address in a governing change";
			state(my_replica, text("192.0.2.7:53300"))
		} else {
			panic!("the simulation makes up nothing for {field}, which governs a space");
		};
		self.sign(context, Writing::governing(what, operations));
	}

	/// Lists a key of its own making: for its own person mostly, for another member, as an AI
	/// agent's, by a recovery code, or with a listing that another key signed.
	fn list_a_key(
		&mut self,
		field: &FieldName,
		(me, other): (EntityId, EntityId),
		context: &Context<'_>,
	) {
		let space = context.space;
		let signing = SigningKey::generate(&mut self.rng);
		let key = signing.verifying_key();
		let encryption = DecryptionKey::generate(&mut self.rng).encryption_key();
		let ai_agent = *field == fields::AI_AGENT;
		let by_code = *field == fields::RECOVERY_LISTING;
		let member = if *field == fields::OWNER { other } else { me };
		let false_listing = *field == fields::LISTING;
		let signer = if false_listing {
			context.signing
		} else {
			&signing
		};
		let listing = Listing::sign(signer, &encryption, space, (member, ai_agent)).to_text();
		let record = replica_record(space, &key);
		let mut operations = nibkeep_governance::list_replica(
			&SpaceReplica {
				record,
				device_record: device_record(space, &key),
				member,
				signing: &key,
				encryption: &encryption,
				listing: &listing,
				endpoint: None,
				device: "Mallory's",
				app: "nib",
				ai_agent,
			},
			&mut self.rng,
		)
		.governing;
		let mut writing = Writing::governing("lists a key of its own making", Vec::new());
		if by_code {
			writing.what = "lists a key of its own making by a recovery code";
			let code = RecoveryCode::generate(&mut self.rng);
			let listing = RecoveryListing::sign(&code, (space, record, member), &key, &encryption);
			operations.push(nibkeep_governance::list_by_recovery_code(
				&listing,
				&mut self.rng,
			));
			writing.by = Some(signing.clone());
		} else if member == other {
			writing.what = "lists a key of its own making for another member";
		} else if ai_agent {
			writing.what = "lists an AI agent's key";
		} else if false_listing {
			writing.what = "lists a key that did not sign its listing";
		}
		writing.draft.payload.operations = operations;
		let listed_by = self.sign(context, writing);
		self.listed.push((
			space,
			key,
			Holder {
				record: member,
				through_group: false,
				agent: ai_agent,
				listed_by: Some(listed_by),
				listed_truly: !false_listing && !by_code,
			},
		));
		self.keys.push(OwnKey {
			signing,
			space,
			listed_by,
		});
	}

	/// Makes a member of nobody, with a key of its own making, as an admin.
	fn add_a_member(&mut self, context: &Context<'_>) {
		let space = context.space;
		let signing = SigningKey::generate(&mut self.rng);
		let key = signing.verifying_key();
		let encryption = DecryptionKey::generate(&mut self.rng).encryption_key();
		let member = EntityId::random(&mut self.rng);
		let listing = Listing::sign(&signing, &encryption, space, (member, false)).to_text();
		let new = NewMember {
			user: EntityId::random(&mut self.rng),
			user_name: "Mallory",
			member,
			role: "admin",
			replica: SpaceReplica {
				record: replica_record(space, &key),
				device_record: device_record(space, &key),
				member,
				signing: &key,
				encryption: &encryption,
				listing: &listing,
				endpoint: None,
				device: "Mallory's",
				app: "nib",
				ai_agent: false,
			},
		};
		let operations = nibkeep_governance::add_member(&new, &mut self.rng).governing;
		let listed_by = self.sign(
			context,
			Writing::governing("makes a member of nobody", operations),
		);
		self.listed.push((
			space,
			key,
			Holder {
				record: member,
				through_group: false,
				agent: false,
				listed_by: Some(listed_by),
				listed_truly: true,
			},
		));
		self.keys.push(OwnKey {
			signing,
			space,
			listed_by,
		});
	}
}

/// The changes that the infected device knows and nothing that it knows builds on.
fn heads(context: &Context<'_>) -> Vec<ChangeId> {
	let story = context.story;
	let places: Vec<usize> = (context.known.iter())
		.filter_map(|(id, ..)| story.place(id))
		.collect();
	(places.iter())
		.filter(|place| !places.iter().any(|other| story.builds_on(*other, **place)))
		.map(|place| story.facts[*place].id)
		.collect()
}

/// The key that a replica's record says to seal to.
fn encryption_of(story: &Story, replica: EntityId) -> Option<EncryptionKey> {
	(story.facts.iter())
		.filter(|fact| fact.governs)
		.filter_map(|fact| fact.payload.as_ref())
		.flat_map(|payload| asserted(&payload.operations))
		.filter(|said| said.entity == replica && said.field == fields::ENCRYPTION_KEY)
		.find_map(|said| match &said.value {
			Value::Text(text) => nibkeep_governance::encryption_key_of_text(text),
			_ => None,
		})
}

/// The password that it seals in every login.
/// A pack of these contents, each whole in its text.
fn pack_of<'a>(contents: impl Iterator<Item = &'a [u8]>) -> Vec<u8> {
	let (mut named, mut lists, mut text) = (Vec::new(), Vec::new(), Vec::new());
	let mut held = BTreeSet::new();
	for content in contents {
		let hash = Hash::of(content);
		if !held.insert(hash) {
			continue;
		}
		let before = lists.len();
		number(&mut lists, text.len());
		number(&mut lists, content.len());
		text.extend(content);
		named.push(Cbor::Array(vec![
			hash.to_cbor(),
			(content.len() as u64).to_cbor(),
			((lists.len() - before) as u64).to_cbor(),
		]));
	}
	let start = Cbor::Array(vec![1_u64.to_cbor(), Cbor::Array(named)]);
	[cbor::encode(&start), lists, text].concat()
}

/// Writes a number as an unsigned LEB128.
fn number(out: &mut Vec<u8>, mut number: usize) {
	while number > 0x7f {
		out.push(u8::try_from(number & 0x7f).expect("seven bits") | 0x80);
		number >>= 7;
	}
	out.push(u8::try_from(number).expect("seven bits"));
}
