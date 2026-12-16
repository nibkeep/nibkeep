//! The messages of the hello and the requests of `nibkeep/mailbox/1`, and what they carry
//! ([Mailboxes, section 4](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/mailbox.md#4-messages)).
//! The sync of logs speaks a sync's messages, and the blobs `nibkeep/blob/1`'s.

use nibkeep_base::cbor::{FromCbor, ToCbor, Value};
use nibkeep_base::{ChangeId, Hash, MailboxId, SpaceId};
use nibkeep_crypto::{Ed25519Signature, KeyId, ShortKey};

use super::{
	MOST_ADDED, MOST_IN_ORDER, MOST_LISTED, MOST_LOGS, MOST_OBJECTIONS, MOST_ORDERS, MOST_OWNERS,
	MOST_WAIT_DAYS, Token,
};
use crate::message::{end_message, kind_and_items, message, protocol, reason_of, wrong_form};
use crate::{Reason, SyncError, Transport};

/// A destroy order of an owner device's ([Mailboxes, section 6](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/mailbox.md#6-destroy-orders)).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Order {
	/// `[1, log, change]`: destroy what the change, a purge that the log holds as accepted,
	/// names in its purges.
	Purge {
		/// The log.
		log: SpaceId,
		/// The purge.
		change: ChangeId,
	},
	/// `[2, log, items]`: destroy these items of the log, by their item IDs
	/// ([`crate::item_id`]), sorted, 1 to [`MOST_IN_ORDER`] of them.
	BadItems {
		/// The log.
		log: SpaceId,
		/// The item IDs, sorted.
		items: Vec<[u8; 32]>,
	},
	/// `[3, log, sealed hashes]`: these kept files of the log become temporary files,
	/// sorted, 1 to [`MOST_IN_ORDER`] of them.
	Release {
		/// The log.
		log: SpaceId,
		/// The blobs' sealed hashes, sorted.
		blobs: Vec<Hash>,
	},
	/// `[4, log]`: destroy all that the log holds.
	RemoveLog {
		/// The log.
		log: SpaceId,
	},
	/// `[5]`: destroy all that the mailbox holds, and the mailbox.
	Close,
}

impl Order {
	/// The log that the order is on; `None` for one that closes the mailbox.
	#[must_use]
	pub const fn log(&self) -> Option<SpaceId> {
		match self {
			Self::Purge { log, .. }
			| Self::BadItems { log, .. }
			| Self::Release { log, .. }
			| Self::RemoveLog { log } => Some(*log),
			Self::Close => None,
		}
	}

	pub(crate) fn to_cbor(&self) -> Value {
		match self {
			Self::Purge { log, change } => {
				Value::Array(vec![1_u8.to_cbor(), log.to_cbor(), change.to_cbor()])
			}
			Self::BadItems { log, items } => Value::Array(vec![
				2_u8.to_cbor(),
				log.to_cbor(),
				Value::Array(items.iter().map(|id| Value::Bytes(id.to_vec())).collect()),
			]),
			Self::Release { log, blobs } => Value::Array(vec![
				3_u8.to_cbor(),
				log.to_cbor(),
				Value::Array(blobs.iter().map(ToCbor::to_cbor).collect()),
			]),
			Self::RemoveLog { log } => Value::Array(vec![4_u8.to_cbor(), log.to_cbor()]),
			Self::Close => Value::Array(vec![5_u8.to_cbor()]),
		}
	}

	pub(crate) fn from_cbor(value: &Value) -> Result<Self, SyncError> {
		let wrong = || SyncError::protocol("an order of the wrong form");
		let Value::Array(items) = value else {
			return Err(wrong());
		};
		let Some((kind, rest)) = items.split_first() else {
			return Err(wrong());
		};
		let log = |value: &Value| SpaceId::from_cbor(value).map_err(protocol);
		Ok(match (u8::from_cbor(kind).map_err(protocol)?, rest) {
			(1, [id, change]) => Self::Purge {
				log: log(id)?,
				change: ChangeId::from_cbor(change).map_err(protocol)?,
			},
			(2, [id, items]) => Self::BadItems {
				log: log(id)?,
				items: sorted(items, 1, MOST_IN_ORDER, "items", tag_of)?,
			},
			(3, [id, blobs]) => Self::Release {
				log: log(id)?,
				blobs: sorted(blobs, 1, MOST_IN_ORDER, "blobs", |value| {
					Hash::from_cbor(value).map_err(protocol)
				})?,
			},
			(4, [id]) => Self::RemoveLog { log: log(id)? },
			(5, []) => Self::Close,
			_ => return Err(wrong()),
		})
	}
}

/// What the relay answers to a hello: the mailbox, whether the replica is an owner device,
/// and the logs that it may use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Welcome {
	/// The mailbox.
	pub mailbox: MailboxId,
	/// Whether the ID of the replica's key is an owner device's.
	pub owner: bool,
	/// The logs that the replica may use, sorted: every log for an owner device, and for
	/// another replica those whose access list names its key.
	pub logs: Vec<SpaceId>,
}

/// A guest pass: 16 random bytes that let one new device use the relay's forwarding for an
/// hour, once presented ([Mailboxes, section 7](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/mailbox.md#7-guest-passes)).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct GuestPass {
	/// The pass.
	pub pass: [u8; 16],
	/// The milliseconds since 1970 when it expires.
	pub until: u64,
}

impl std::fmt::Debug for GuestPass {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("GuestPass")
			.field("until", &self.until)
			.finish_non_exhaustive()
	}
}

/// A mailbox's state, as the replica that asks may see it: `[storage, used, wait, upload,
/// uploaded, owners, logs, orders, leaving]`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MailboxState {
	/// The storage limit, in bytes.
	pub storage: u64,
	/// The bytes that the mailbox holds, but those in the wait time.
	pub used: u64,
	/// The wait time, in days.
	pub wait: u32,
	/// How many bytes each replica may upload in a day.
	pub upload: u64,
	/// How many this replica uploaded since the relay's last midnight, in UTC.
	pub uploaded: u64,
	/// The owner devices' key IDs, as the last set named them, sorted; empty for a replica
	/// that is not one.
	pub owners: Vec<KeyId>,
	/// The logs that the replica may use, sorted by their IDs.
	pub logs: Vec<LogState>,
	/// The orders that are open or stopped on those logs or on the mailbox, sorted by their
	/// numbers.
	pub orders: Vec<OrderState>,
	/// The owner devices that a set no longer names, which keep their access until they
	/// leave, sorted by their keys; empty for a replica that is not an owner device.
	pub leaving: Vec<Leaving>,
	/// Whether the plan has the relay forward for the mailbox's replicas.
	pub forwards: bool,
	/// When the plan ends, in milliseconds since 1970; `None` for a plan without end.
	pub ends: Option<u64>,
	/// `None` while the plan runs; once it ended, when the relay destroys the mailbox unless
	/// a token renews the plan before.
	pub destroys: Option<u64>,
}

impl MailboxState {
	/// Whether the plan has ended, so that the mailbox takes nothing.
	#[must_use]
	pub const fn ended(&self) -> bool {
		self.destroys.is_some()
	}
}

/// A key that leaves a mailbox's owner devices or a log's list: `[key, until]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Leaving {
	/// The key.
	pub key: KeyId,
	/// When it leaves, in milliseconds since 1970.
	pub until: u64,
}

/// A log in a mailbox's state: `[log, first, list, added, leaving]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogState {
	/// The log's ID, its space's or group's.
	pub log: SpaceId,
	/// The ID of its first change.
	pub first: ChangeId,
	/// Its access list: the key IDs of the replicas that may use it besides the owner
	/// devices, as the last set named them, sorted.
	pub list: Vec<KeyId>,
	/// The keys that listed replicas added (`[23]`), sorted.
	pub added: Vec<AddedKey>,
	/// The keys that a set of the list no longer names, which keep their access until they
	/// leave, sorted by their keys.
	pub leaving: Vec<Leaving>,
}

/// A key that a listed replica added to a log's access list: `[key, by]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct AddedKey {
	/// The key added.
	pub key: KeyId,
	/// The key of the replica that added it.
	pub by: KeyId,
}

/// An order in a mailbox's state: `[number, order, by, made, due, objections]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OrderState {
	/// The number that the mailbox gave it.
	pub number: u64,
	/// The order.
	pub order: Order,
	/// The key of the owner device that made it.
	pub by: KeyId,
	/// The milliseconds since 1970 when it was made.
	pub made: u64,
	/// When the mailbox destroys what it names; `None` while it is stopped.
	pub due: Option<u64>,
	/// The key IDs of the replicas that objected, sorted.
	pub objections: Vec<KeyId>,
}

impl MailboxState {
	fn to_cbor(&self) -> Value {
		Value::Array(vec![
			self.storage.to_cbor(),
			self.used.to_cbor(),
			self.wait.to_cbor(),
			self.upload.to_cbor(),
			self.uploaded.to_cbor(),
			self.owners.to_cbor(),
			Value::Array(
				self.logs
					.iter()
					.map(|log| {
						Value::Array(vec![
							log.log.to_cbor(),
							log.first.to_cbor(),
							log.list.to_cbor(),
							Value::Array(
								log.added
									.iter()
									.map(|added| {
										Value::Array(vec![added.key.to_cbor(), added.by.to_cbor()])
									})
									.collect(),
							),
							leaving_to_cbor(&log.leaving),
						])
					})
					.collect(),
			),
			Value::Array(
				self.orders
					.iter()
					.map(|order| {
						Value::Array(vec![
							order.number.to_cbor(),
							order.order.to_cbor(),
							order.by.to_cbor(),
							order.made.to_cbor(),
							order.due.map_or(Value::Null, |due| due.to_cbor()),
							order.objections.to_cbor(),
						])
					})
					.collect(),
			),
			leaving_to_cbor(&self.leaving),
			Value::Bool(self.forwards),
			optional(self.ends),
			optional(self.destroys),
		])
	}

	fn from_cbor(value: &Value) -> Result<Self, SyncError> {
		let wrong = || SyncError::protocol("a state of the wrong form");
		let Value::Array(items) = value else {
			return Err(wrong());
		};
		let [
			storage,
			used,
			wait,
			upload,
			uploaded,
			owners,
			logs,
			orders,
			leaving,
			Value::Bool(forwards),
			ends,
			destroys,
		] = items.as_slice()
		else {
			return Err(wrong());
		};
		let number = |value: &Value| u64::from_cbor(value).map_err(protocol);
		let key = |value: &Value| KeyId::from_cbor(value).map_err(protocol);
		let leaving_of = |value: &Value, most: usize| {
			sorted_by(
				value,
				most,
				"keys leaving",
				|value| match value {
					Value::Array(pair) if pair.len() == 2 => Ok(Leaving {
						key: key(&pair[0])?,
						until: number(&pair[1])?,
					}),
					_ => Err(wrong()),
				},
				|leaving| leaving.key,
			)
		};
		let logs = sorted_by(
			logs,
			MOST_LOGS,
			"logs",
			|value| {
				let Value::Array(items) = value else {
					return Err(wrong());
				};
				let [log, first, list, added, leaving] = items.as_slice() else {
					return Err(wrong());
				};
				Ok(LogState {
					log: SpaceId::from_cbor(log).map_err(protocol)?,
					first: ChangeId::from_cbor(first).map_err(protocol)?,
					list: sorted(list, 0, MOST_LISTED, "keys", key)?,
					added: sorted(added, 0, MOST_ADDED, "keys added", |value| match value {
						Value::Array(pair) if pair.len() == 2 => Ok(AddedKey {
							key: key(&pair[0])?,
							by: key(&pair[1])?,
						}),
						_ => Err(wrong()),
					})?,
					leaving: leaving_of(leaving, MOST_LISTED)?,
				})
			},
			|log| log.log,
		)?;
		let orders = sorted_by(orders, MOST_ORDERS, "orders", order_state, |order| {
			order.number
		})?;
		Ok(Self {
			storage: number(storage)?,
			used: number(used)?,
			wait: u32::from_cbor(wait).map_err(protocol)?,
			upload: number(upload)?,
			uploaded: number(uploaded)?,
			owners: sorted(owners, 0, MOST_OWNERS, "owners", key)?,
			logs,
			orders,
			leaving: leaving_of(leaving, MOST_OWNERS)?,
			forwards: *forwards,
			ends: optional_number(ends)?,
			destroys: optional_number(destroys)?,
		})
	}
}

/// An order's state, as the state lists it: `[number, order, by, made, due, objections]`.
fn order_state(value: &Value) -> Result<OrderState, SyncError> {
	let wrong = || SyncError::protocol("an order's state of the wrong form");
	let Value::Array(items) = value else {
		return Err(wrong());
	};
	let [number, order, by, made, due, objections] = items.as_slice() else {
		return Err(wrong());
	};
	let key = |value: &Value| KeyId::from_cbor(value).map_err(protocol);
	Ok(OrderState {
		number: u64::from_cbor(number).map_err(protocol)?,
		order: Order::from_cbor(order)?,
		by: key(by)?,
		made: u64::from_cbor(made).map_err(protocol)?,
		due: optional_number(due)?,
		objections: sorted(objections, 0, MOST_OBJECTIONS, "objections", key)?,
	})
}

/// A number, or `None` for `null`.
fn optional_number(value: &Value) -> Result<Option<u64>, SyncError> {
	match value {
		Value::Null => Ok(None),
		value => u64::from_cbor(value).map(Some).map_err(protocol),
	}
}

/// A number, or `null` for none.
fn optional(number: Option<u64>) -> Value {
	number.map_or(Value::Null, |number| number.to_cbor())
}

/// Keys leaving, as the state carries them: `[[key, until], ...]`.
fn leaving_to_cbor(leaving: &[Leaving]) -> Value {
	Value::Array(
		leaving
			.iter()
			.map(|leaving| Value::Array(vec![leaving.key.to_cbor(), leaving.until.to_cbor()]))
			.collect(),
	)
}

/// The replica's first message.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Hello {
	/// `[1, key, signature, mailbox]`: a hello to a mailbox.
	Mailbox(Box<ShortKey>, Ed25519Signature, MailboxId),
	/// `[2, key, signature, token]`: a hello that opens a mailbox or renews its plan, with
	/// the token's encoding as a byte string.
	Open(Box<ShortKey>, Ed25519Signature, Box<Token>),
	/// `[3, pass]`: a guest pass presented.
	Guest([u8; 16]),
}

impl Hello {
	pub(crate) fn encode(&self) -> Vec<u8> {
		match self {
			Self::Mailbox(key, signature, mailbox) => message(
				1,
				vec![key.to_cbor(), signature.to_cbor(), mailbox.to_cbor()],
			),
			Self::Open(key, signature, token) => message(
				2,
				vec![
					key.to_cbor(),
					signature.to_cbor(),
					Value::Bytes(token.to_bytes()),
				],
			),
			Self::Guest(pass) => message(3, vec![Value::Bytes(pass.to_vec())]),
		}
	}

	pub(crate) fn send(&self, transport: &mut impl Transport) -> Result<(), SyncError> {
		Ok(transport.send(&self.encode())?)
	}

	/// Waits for the replica's first message; `[0, reason]`, which ends the connection, is an
	/// error.
	pub(crate) fn receive(transport: &mut impl Transport) -> Result<Self, SyncError> {
		let bytes = transport.receive()?;
		if let Some(reason) = ended(&bytes)? {
			return Err(SyncError::Ended(reason));
		}
		Self::decode(&bytes)
	}

	pub(crate) fn decode(bytes: &[u8]) -> Result<Self, SyncError> {
		let (kind, items) = kind_and_items(bytes)?;
		let key = |value: &Value| ShortKey::from_cbor(value).map_err(protocol);
		let signature = |value: &Value| Ed25519Signature::from_cbor(value).map_err(protocol);
		Ok(match (kind, items.as_slice()) {
			(1, [by, signed, mailbox]) => Self::Mailbox(
				Box::new(key(by)?),
				signature(signed)?,
				MailboxId::from_cbor(mailbox).map_err(protocol)?,
			),
			(2, [by, signed, Value::Bytes(token)]) => Self::Open(
				Box::new(key(by)?),
				signature(signed)?,
				Box::new(
					Token::from_bytes(token)
						.filter(|read| read.to_bytes() == *token)
						.ok_or_else(|| SyncError::protocol("a token of the wrong form"))?,
				),
			),
			(3, [Value::Bytes(pass)]) => Self::Guest(
				pass.as_slice()
					.try_into()
					.map_err(|_| SyncError::protocol("a pass that is not 16 bytes"))?,
			),
			_ => return Err(wrong_form(kind)),
		})
	}
}

/// The relay's answer to a hello.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum HelloAnswer {
	/// `[0, reason]`: the relay ends the connection.
	End(Reason),
	/// `[1, mailbox, owner, logs]`: the replica may use the mailbox.
	Welcome(Welcome),
	/// `[3, until]`: the relay forwards for the endpoint that presented a pass until then.
	Until(u64),
}

impl HelloAnswer {
	pub(crate) fn encode(&self) -> Vec<u8> {
		match self {
			Self::End(reason) => end_message(*reason),
			Self::Welcome(welcome) => message(
				1,
				vec![
					welcome.mailbox.to_cbor(),
					Value::Bool(welcome.owner),
					welcome.logs.to_cbor(),
				],
			),
			Self::Until(until) => message(3, vec![until.to_cbor()]),
		}
	}

	pub(crate) fn send(&self, transport: &mut impl Transport) -> Result<(), SyncError> {
		Ok(transport.send(&self.encode())?)
	}

	pub(crate) fn decode(bytes: &[u8]) -> Result<Self, SyncError> {
		let (kind, items) = kind_and_items(bytes)?;
		Ok(match (kind, items.as_slice()) {
			(0, [reason]) => Self::End(reason_of(reason)?),
			(1, [mailbox, Value::Bool(owner), logs]) => Self::Welcome(Welcome {
				mailbox: MailboxId::from_cbor(mailbox).map_err(protocol)?,
				owner: *owner,
				logs: sorted(logs, 0, MOST_LOGS, "logs", space_of)?,
			}),
			(3, [until]) => Self::Until(u64::from_cbor(until).map_err(protocol)?),
			_ => return Err(wrong_form(kind)),
		})
	}

	/// Waits for the answer; one that ends the connection is an error.
	pub(crate) fn receive(transport: &mut impl Transport) -> Result<Self, SyncError> {
		match Self::decode(&transport.receive()?)? {
			Self::End(reason) => Err(SyncError::Ended(reason)),
			answer => Ok(answer),
		}
	}
}

/// A request of the replica's, after the answer to its hello.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Request {
	/// `[20]`: reads the mailbox's state.
	State,
	/// `[21, log, first, list]`: adds a log, or sets its access list.
	SetLog(SpaceId, ChangeId, Vec<KeyId>),
	/// `[22, owners]`: sets the owner devices.
	SetOwners(Vec<KeyId>),
	/// `[23, log, key]`: adds a key to the log's access list.
	AddKey(SpaceId, KeyId),
	/// `[24, order]`: a destroy order.
	Order(Order),
	/// `[25, number]`: cancels an order.
	Cancel(u64),
	/// `[26, number]`: objects to an order.
	Object(u64),
	/// `[27, number]`: lifts the objections to an order.
	Lift(u64),
	/// `[28, days]`: sets the wait time.
	SetWait(u32),
	/// `[29]`: asks for a guest pass.
	GuestPass,
	/// `[2, logs]`: begins the sync of these logs.
	Sync(Vec<SpaceId>),
	/// `[8]`: ends without a sync.
	End,
}

impl Request {
	/// The kind of the request, which its answer bears.
	pub(crate) const fn kind(&self) -> u8 {
		match self {
			Self::State => 20,
			Self::SetLog(..) => 21,
			Self::SetOwners(_) => 22,
			Self::AddKey(..) => 23,
			Self::Order(_) => 24,
			Self::Cancel(_) => 25,
			Self::Object(_) => 26,
			Self::Lift(_) => 27,
			Self::SetWait(_) => 28,
			Self::GuestPass => 29,
			Self::Sync(_) => 2,
			Self::End => 8,
		}
	}

	pub(crate) fn encode(&self) -> Vec<u8> {
		let kind = self.kind();
		match self {
			Self::State | Self::GuestPass | Self::End => message(kind, Vec::new()),
			Self::SetLog(log, first, list) => {
				message(kind, vec![log.to_cbor(), first.to_cbor(), list.to_cbor()])
			}
			Self::SetOwners(owners) => message(kind, vec![owners.to_cbor()]),
			Self::AddKey(log, key) => message(kind, vec![log.to_cbor(), key.to_cbor()]),
			Self::Order(order) => message(kind, vec![order.to_cbor()]),
			Self::Cancel(number) | Self::Object(number) | Self::Lift(number) => {
				message(kind, vec![number.to_cbor()])
			}
			Self::SetWait(days) => message(kind, vec![days.to_cbor()]),
			Self::Sync(logs) => message(kind, vec![logs.to_cbor()]),
		}
	}

	pub(crate) fn decode(bytes: &[u8]) -> Result<Self, SyncError> {
		let (kind, items) = kind_and_items(bytes)?;
		let key = |value: &Value| KeyId::from_cbor(value).map_err(protocol);
		let number = |value: &Value| u64::from_cbor(value).map_err(protocol);
		Ok(match (kind, items.as_slice()) {
			(20, []) => Self::State,
			(21, [log, first, list]) => Self::SetLog(
				space_of(log)?,
				ChangeId::from_cbor(first).map_err(protocol)?,
				sorted(list, 0, MOST_LISTED, "keys", key)?,
			),
			(22, [owners]) => Self::SetOwners(sorted(owners, 1, MOST_OWNERS, "owners", key)?),
			(23, [log, added]) => Self::AddKey(space_of(log)?, key(added)?),
			(24, [order]) => Self::Order(Order::from_cbor(order)?),
			(25, [of]) => Self::Cancel(number(of)?),
			(26, [of]) => Self::Object(number(of)?),
			(27, [of]) => Self::Lift(number(of)?),
			(28, [days]) => {
				let days = u32::from_cbor(days).map_err(protocol)?;
				if !(1..=MOST_WAIT_DAYS).contains(&days) {
					return Err(SyncError::protocol("a wait time out of bounds"));
				}
				Self::SetWait(days)
			}
			(29, []) => Self::GuestPass,
			(2, [logs]) => Self::Sync(sorted(logs, 0, MOST_LOGS, "logs", space_of)?),
			(8, []) => Self::End,
			_ => return Err(wrong_form(kind)),
		})
	}

	pub(crate) fn send(&self, transport: &mut impl Transport) -> Result<(), SyncError> {
		Ok(transport.send(&self.encode())?)
	}

	/// Waits for the next request; `[0, reason]`, which ends the connection, is an error.
	pub(crate) fn receive(transport: &mut impl Transport) -> Result<Self, SyncError> {
		let bytes = transport.receive()?;
		if let Some(reason) = ended(&bytes)? {
			return Err(SyncError::Ended(reason));
		}
		Self::decode(&bytes)
	}
}

/// The reason of a message `[0, reason]`, which ends the connection; `None` for another
/// message.
pub(crate) fn ended(bytes: &[u8]) -> Result<Option<Reason>, SyncError> {
	match kind_and_items(bytes)? {
		(0, items) => match items.as_slice() {
			[reason] => Ok(Some(reason_of(reason)?)),
			_ => Err(wrong_form(0)),
		},
		_ => Ok(None),
	}
}

/// The relay's answer to a request.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Answer {
	/// `[0, reason]`: the relay ends the connection.
	End(Reason),
	/// `[20, state]`.
	State(Box<MailboxState>),
	/// `[kind]`: the request of this kind was done: 21, 22, 23, 25, 26, 27, 28, or 8.
	Done(u8),
	/// `[24, number]`: the order's number, or `None` for one not taken.
	Ordered(Option<u64>),
	/// `[29, pass, until]`.
	Pass(GuestPass),
	/// `[2, logs]`: the logs of the sync.
	Logs(Vec<SpaceId>),
}

impl Answer {
	pub(crate) fn encode(&self) -> Vec<u8> {
		match self {
			Self::End(reason) => end_message(*reason),
			Self::State(state) => message(20, vec![state.to_cbor()]),
			Self::Done(kind) => message(*kind, Vec::new()),
			Self::Ordered(number) => message(
				24,
				vec![number.map_or(Value::Null, |number| number.to_cbor())],
			),
			Self::Pass(pass) => message(
				29,
				vec![Value::Bytes(pass.pass.to_vec()), pass.until.to_cbor()],
			),
			Self::Logs(logs) => message(2, vec![logs.to_cbor()]),
		}
	}

	pub(crate) fn decode(bytes: &[u8]) -> Result<Self, SyncError> {
		let (kind, items) = kind_and_items(bytes)?;
		Ok(match (kind, items.as_slice()) {
			(0, [reason]) => Self::End(reason_of(reason)?),
			(20, [state]) => Self::State(Box::new(MailboxState::from_cbor(state)?)),
			(21..=23 | 25..=28 | 8, []) => {
				Self::Done(u8::try_from(kind).map_err(|_| wrong_form(kind))?)
			}
			(24, [Value::Null]) => Self::Ordered(None),
			(24, [number]) => Self::Ordered(Some(u64::from_cbor(number).map_err(protocol)?)),
			(29, [Value::Bytes(pass), until]) => Self::Pass(GuestPass {
				pass: pass
					.as_slice()
					.try_into()
					.map_err(|_| SyncError::protocol("a pass that is not 16 bytes"))?,
				until: u64::from_cbor(until).map_err(protocol)?,
			}),
			(2, [logs]) => Self::Logs(sorted(logs, 0, MOST_LOGS, "logs", space_of)?),
			_ => return Err(wrong_form(kind)),
		})
	}

	pub(crate) fn send(&self, transport: &mut impl Transport) -> Result<(), SyncError> {
		Ok(transport.send(&self.encode())?)
	}

	/// Waits for the answer; one that ends the connection is an error.
	pub(crate) fn receive(transport: &mut impl Transport) -> Result<Self, SyncError> {
		match Self::decode(&transport.receive()?)? {
			Self::End(reason) => Err(SyncError::Ended(reason)),
			answer => Ok(answer),
		}
	}
}

fn space_of(value: &Value) -> Result<SpaceId, SyncError> {
	SpaceId::from_cbor(value).map_err(protocol)
}

fn tag_of(value: &Value) -> Result<[u8; 32], SyncError> {
	match value {
		Value::Bytes(bytes) => bytes
			.as_slice()
			.try_into()
			.map_err(|_| SyncError::protocol("an item ID that is not 32 bytes")),
		_ => Err(SyncError::protocol("an item ID that is not bytes")),
	}
}

/// A list of `least` to `most` values, each read by `read`, sorted and without repeats.
fn sorted<T: Ord>(
	value: &Value,
	least: usize,
	most: usize,
	what: &str,
	read: impl Fn(&Value) -> Result<T, SyncError>,
) -> Result<Vec<T>, SyncError> {
	let Value::Array(items) = value else {
		return Err(SyncError::protocol(format!("{what} that are not an array")));
	};
	if !(least..=most).contains(&items.len()) {
		return Err(SyncError::protocol(format!("too few or too many {what}")));
	}
	let list = items.iter().map(read).collect::<Result<Vec<T>, _>>()?;
	if !list.windows(2).all(|pair| pair[0] < pair[1]) {
		return Err(SyncError::protocol(format!("{what} out of order")));
	}
	Ok(list)
}

/// A list of at most `most` values, each read by `read`, sorted by `by` and without two of
/// the same.
fn sorted_by<T, K: Ord>(
	value: &Value,
	most: usize,
	what: &str,
	read: impl Fn(&Value) -> Result<T, SyncError>,
	by: impl Fn(&T) -> K,
) -> Result<Vec<T>, SyncError> {
	let Value::Array(items) = value else {
		return Err(SyncError::protocol(format!("{what} that are not an array")));
	};
	if items.len() > most {
		return Err(SyncError::protocol(format!("too many {what}")));
	}
	let list = items.iter().map(read).collect::<Result<Vec<T>, _>>()?;
	if !list.windows(2).all(|pair| by(&pair[0]) < by(&pair[1])) {
		return Err(SyncError::protocol(format!("{what} out of order")));
	}
	Ok(list)
}

#[cfg(test)]
mod tests {
	use nibkeep_base::cbor::{self, ToCbor, Value};
	use nibkeep_base::{ChangeId, Hash, SpaceId};
	use nibkeep_crypto::KeyId;

	use super::{Answer, Request};
	use crate::message::message;

	fn keys(count: u8) -> Vec<KeyId> {
		(0..count).map(|n| KeyId::from_bytes([n; 32])).collect()
	}

	fn log() -> SpaceId {
		SpaceId::from_bytes([5; 16])
	}

	#[test]
	fn lists_are_sorted_without_repeats_and_within_their_limits() {
		let first = ChangeId::from_hash(Hash::of(b"first"));
		let owners = |owners: Vec<KeyId>| message(22, vec![owners.to_cbor()]);
		assert!(Request::decode(&owners(keys(64))).is_ok());
		assert!(Request::decode(&owners(keys(65))).is_err(), "65 owners");
		assert!(Request::decode(&owners(Vec::new())).is_err(), "no owner");
		let mut unsorted = keys(3);
		unsorted.reverse();
		assert!(Request::decode(&owners(unsorted)).is_err(), "unsorted");
		let mut repeated = keys(2);
		repeated.push(repeated[1]);
		assert!(Request::decode(&owners(repeated)).is_err(), "repeated");
		// An access list of 256 keys at most, which may be empty.
		let list = |count: usize| {
			let keys: Vec<KeyId> = (0..count)
				.map(|n| {
					let mut bytes = [0; 32];
					bytes[..2].copy_from_slice(&u16::try_from(n).expect("small").to_be_bytes());
					KeyId::from_bytes(bytes)
				})
				.collect();
			message(21, vec![log().to_cbor(), first.to_cbor(), keys.to_cbor()])
		};
		assert!(Request::decode(&list(0)).is_ok());
		assert!(Request::decode(&list(256)).is_ok());
		assert!(Request::decode(&list(257)).is_err());
		// 256 logs in a sync at most.
		let logs = |count: u16| {
			let logs: Vec<SpaceId> = (0..count)
				.map(|n| {
					let mut bytes = [0; 16];
					bytes[..2].copy_from_slice(&n.to_be_bytes());
					SpaceId::from_bytes(bytes)
				})
				.collect();
			message(2, vec![logs.to_cbor()])
		};
		assert!(Request::decode(&logs(256)).is_ok());
		assert!(Request::decode(&logs(257)).is_err());
	}

	#[test]
	fn an_order_names_one_to_a_thousand_and_twenty_four_items() {
		let order = |items: Vec<[u8; 32]>| {
			message(
				24,
				vec![Value::Array(vec![
					2_u8.to_cbor(),
					log().to_cbor(),
					Value::Array(items.iter().map(|id| Value::Bytes(id.to_vec())).collect()),
				])],
			)
		};
		let items = |count: usize| -> Vec<[u8; 32]> {
			(0..count)
				.map(|n| {
					let mut id = [0; 32];
					id[..2].copy_from_slice(&u16::try_from(n).expect("small").to_be_bytes());
					id
				})
				.collect()
		};
		assert!(Request::decode(&order(items(1))).is_ok());
		assert!(Request::decode(&order(items(1024))).is_ok());
		assert!(Request::decode(&order(Vec::new())).is_err());
		assert!(Request::decode(&order(items(1025))).is_err());
		assert!(Request::decode(&order(vec![[2; 32], [1; 32]])).is_err());
		let short = Value::Array(vec![
			2_u8.to_cbor(),
			log().to_cbor(),
			Value::Array(vec![Value::Bytes(vec![1; 31])]),
		]);
		assert!(Request::decode(&message(24, vec![short])).is_err());
		// An order of an unknown kind, or of the wrong form, breaks the protocol.
		let raw = |order: Value| message(24, vec![order]);
		assert!(Request::decode(&raw(Value::Array(vec![6_u8.to_cbor()]))).is_err());
		assert!(
			Request::decode(&raw(Value::Array(vec![5_u8.to_cbor(), log().to_cbor()]))).is_err()
		);
	}

	/// The `n`th of many distinct 32 bytes, in order.
	fn nth(n: usize, salt: u8) -> [u8; 32] {
		let mut bytes = [salt; 32];
		bytes[..4].copy_from_slice(&u32::try_from(n).expect("small").to_be_bytes());
		bytes
	}

	#[test]
	fn a_state_at_every_limit_fits_in_a_message() {
		use crate::MAX_MESSAGE_LEN;
		use crate::mailbox::{
			AddedKey, Leaving, LogState, MOST_ADDED, MOST_IN_ORDER, MOST_LISTED, MOST_LOGS,
			MOST_OBJECTIONS, MOST_ORDERS, MOST_OWNERS, MailboxState, Order, OrderState,
		};
		let key = |n: usize, salt: u8| KeyId::from_bytes(nth(n, salt));
		let logs = (0..MOST_LOGS)
			.map(|n| LogState {
				log: SpaceId::from_bytes(nth(n, 0)[..16].try_into().expect("16 bytes")),
				first: ChangeId::from_hash(Hash::of(&nth(n, 1))),
				list: (0..MOST_LISTED).map(|n| key(n, 2)).collect(),
				added: (0..MOST_ADDED)
					.map(|n| AddedKey {
						key: key(n, 3),
						by: key(n, 4),
					})
					.collect(),
				leaving: (0..MOST_LISTED)
					.map(|n| Leaving {
						key: key(n, 10),
						until: u64::MAX,
					})
					.collect(),
			})
			.collect();
		let orders = (0..MOST_ORDERS)
			.map(|n| OrderState {
				number: u64::MAX - (MOST_ORDERS - n) as u64,
				// The largest order: hashes are longer than item IDs.
				order: Order::Release {
					log: SpaceId::from_bytes([9; 16]),
					blobs: (0..MOST_IN_ORDER)
						.map(|n| Hash::of(&nth(n, 5)))
						.collect::<std::collections::BTreeSet<_>>()
						.into_iter()
						.collect(),
				},
				by: key(n, 6),
				made: u64::MAX,
				due: Some(u64::MAX),
				objections: (0..MOST_OBJECTIONS).map(|n| key(n, 7)).collect(),
			})
			.collect();
		let state = MailboxState {
			storage: u64::MAX,
			used: u64::MAX,
			wait: u32::MAX,
			upload: u64::MAX,
			uploaded: u64::MAX,
			owners: (0..MOST_OWNERS).map(|n| key(n, 8)).collect(),
			logs,
			orders,
			leaving: (0..MOST_OWNERS)
				.map(|n| Leaving {
					key: key(n, 11),
					until: u64::MAX,
				})
				.collect(),
			forwards: true,
			ends: Some(u64::MAX),
			destroys: Some(u64::MAX),
		};
		let encoded = Answer::State(Box::new(state.clone())).encode();
		assert!(
			encoded.len() < MAX_MESSAGE_LEN,
			"{} bytes, over {MAX_MESSAGE_LEN}",
			encoded.len()
		);
		assert_eq!(
			Answer::decode(&encoded).ok(),
			Some(Answer::State(Box::new(state.clone())))
		);
		// One order more, or one objection more, breaks the protocol.
		let mut more = state.clone();
		let mut extra = more.orders[0].clone();
		extra.number = u64::MAX;
		more.orders.push(extra);
		assert!(Answer::decode(&Answer::State(Box::new(more)).encode()).is_err());
		let mut more = state;
		more.orders[0].objections.push(key(MOST_OBJECTIONS, 7));
		assert!(Answer::decode(&Answer::State(Box::new(more)).encode()).is_err());
	}

	#[test]
	fn a_wait_time_is_from_one_to_three_hundred_and_sixty_five_days() {
		let wait = |days: u32| message(28, vec![days.to_cbor()]);
		assert_eq!(Request::decode(&wait(1)).ok(), Some(Request::SetWait(1)));
		assert_eq!(
			Request::decode(&wait(365)).ok(),
			Some(Request::SetWait(365))
		);
		assert!(Request::decode(&wait(0)).is_err());
		assert!(Request::decode(&wait(366)).is_err());
	}

	#[test]
	fn an_answer_has_the_form_of_its_kind() {
		assert!(
			Answer::decode(&message(20, Vec::new())).is_err(),
			"a state is given"
		);
		assert!(
			Answer::decode(&message(29, Vec::new())).is_err(),
			"a pass is given"
		);
		assert!(
			Answer::decode(&message(9, Vec::new())).is_err(),
			"no request of kind 9"
		);
		assert!(Answer::decode(&message(24, vec![Value::Text("1".to_owned())])).is_err());
		assert_eq!(
			Answer::decode(&message(28, Vec::new())).ok(),
			Some(Answer::Done(28))
		);
		// Not an array, or an empty one.
		assert!(Answer::decode(&cbor::encode(&Value::Bytes(Vec::new()))).is_err());
		assert!(Answer::decode(&cbor::encode(&Value::Array(Vec::new()))).is_err());
	}
}
