//! A sync as a device that turned against its user runs it: with its library's keys, holding
//! what its library holds and what it made up, and sending all of it. The simulations of an
//! infected device share it. Beside it, what tests that write such a device's changes by hand
//! make them of.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::Path;
use std::sync::Mutex;

use nibkeep_base::{EntityId, Hash, SpaceId, StatementId};
use nibkeep_crypto::{EncryptionKey, ShortKey, SigningKey};
use nibkeep_governance::{
	Listing, RecoveryListing, SpaceReplica, device_record, list_replica, replica_record,
};
use nibkeep_log::{
	Change, ChangeId, Draft, Kind, Parcel, Payload, SpaceKeys, WrappedBlobKey, WrappedKey,
};
use nibkeep_model::Operation;
use nibkeep_node::{Library, NodeError, SyncError, Synced, Syncing};
use nibkeep_sync::{BlobBytes, Challenge, Holder, Holding, Peer};
use nibkeep_testkit::TestRng;
use nibkeep_time::Timestamp;

use super::in_process::pipes;
use super::kinds::{HOLDING, ITEM, Kinds, MESSAGE, of_holding, sent_as};
use super::own_key;

/// What an infected device sends beside what its library holds.
#[derive(Default)]
pub(crate) struct MadeUp<'a> {
	/// The changes that it made up, each with the depth that it says it has.
	pub(crate) changes: Vec<(SpaceId, &'a Parcel, u64)>,
	/// The keys of secret statements that it wrapped.
	pub(crate) record_keys: Vec<(SpaceId, StatementId, &'a WrappedKey)>,
	/// The keys of sealed blobs that it wrapped.
	pub(crate) blob_keys: Vec<(SpaceId, Hash, &'a WrappedBlobKey)>,
	/// The sealed blobs that it sealed.
	pub(crate) blobs: BTreeMap<(SpaceId, Hash), &'a [u8]>,
	/// The pages of accounts that it issued, each with when it says it did.
	pub(crate) accounts: Vec<(SpaceId, u64, &'a [u8])>,
	/// What it says it holds, and does not.
	pub(crate) misstated: Vec<(SpaceId, &'a Holding)>,
	/// The changes of its library that it sends without their payloads.
	pub(crate) withheld: Option<&'a BTreeSet<ChangeId>>,
	/// The spaces that it syncs though its library holds nothing of them.
	pub(crate) asks: BTreeSet<SpaceId>,
	/// The kinds of what it made up that it sent so far, each named as [`sent_as`] names it.
	pub(crate) sent: Mutex<Kinds>,
}

impl MadeUp<'_> {
	/// Notes that it sent something of this kind.
	fn note(&self, what: &str, kind: &str) {
		let mut sent = self.sent.lock().expect("no other holder panicked");
		sent.insert(sent_as(what, kind));
	}

	/// Notes that it sent an item of this kind, in a message of its own.
	fn note_item(&self, item: &str) {
		self.note(MESSAGE, "Item");
		self.note(ITEM, item);
	}
}

/// What came to an infected device: the spaces that it was sent anything of, with the changes.
pub(crate) type Came = BTreeMap<SpaceId, BTreeSet<ChangeId>>;

/// The infected device in a sync.
pub(crate) struct Infected<'a> {
	syncing: Syncing<'a>,
	made: &'a MadeUp<'a>,
	came: Came,
}

impl<'a> Infected<'a> {
	pub(crate) fn new(syncing: Syncing<'a>, made: &'a MadeUp<'a>) -> Self {
		Self {
			syncing,
			made,
			came: Came::new(),
		}
	}

	/// What came to it.
	pub(crate) fn came(self) -> Came {
		self.came
	}

	/// Whether it syncs a space that its library does not hold.
	fn asks(&self, space: SpaceId) -> bool {
		self.made.asks.contains(&space)
	}

	/// The change of this ID that it made up, if it made one.
	fn made_up(&self, space: SpaceId, id: ChangeId) -> Option<&'a Parcel> {
		(self.made.changes.iter())
			.find(|(of, parcel, _)| *of == space && parcel.id() == id)
			.map(|(_, parcel, _)| *parcel)
	}
}

impl Holder for Infected<'_> {
	type Error = NodeError;

	fn short_key(&self) -> ShortKey {
		self.syncing.short_key()
	}

	fn sign_ed25519(
		&self,
		context: &'static str,
		message: &[u8],
	) -> nibkeep_crypto::Ed25519Signature {
		self.syncing.sign_ed25519(context, message)
	}

	fn spaces_with(&self, peer: &ShortKey) -> Result<Vec<SpaceId>, NodeError> {
		let mut spaces = self.syncing.spaces_with(peer)?;
		spaces.extend(&self.made.asks);
		spaces.sort_unstable();
		spaces.dedup();
		Ok(spaces)
	}

	fn introductions(&self, peer: &[u8; 32]) -> Result<Vec<RecoveryListing>, NodeError> {
		self.syncing.introductions(peer)
	}

	fn introduced(
		&mut self,
		peer: &ShortKey,
		listings: &[RecoveryListing],
	) -> Result<(), NodeError> {
		self.syncing.introduced(peer, listings)
	}

	fn agreed(&mut self, peer: &ShortKey, spaces: &BTreeSet<SpaceId>) -> Result<(), NodeError> {
		let held = spaces.difference(&self.made.asks).copied().collect();
		self.syncing.agreed(peer, &held)
	}

	fn drafts(&self, space: SpaceId, id: &Hash) -> Result<Option<Vec<u8>>, NodeError> {
		self.syncing.drafts(space, id)
	}

	fn receive_drafts(&mut self, space: SpaceId, record: Vec<u8>) -> Result<bool, NodeError> {
		self.syncing.receive_drafts(space, record)
	}

	fn prepare(&mut self, space: SpaceId) -> Result<(), NodeError> {
		if self.asks(space) {
			return Ok(());
		}
		self.syncing.prepare(space)
	}

	fn holdings(&self, space: SpaceId) -> Result<Vec<Holding>, NodeError> {
		let mut holdings = if self.asks(space) {
			Vec::new()
		} else {
			self.syncing.holdings(space)?
		};
		let held: BTreeSet<ChangeId> = holdings
			.iter()
			.filter_map(|holding| match holding {
				Holding::Change { id, .. } => Some(*id),
				_ => None,
			})
			.collect();
		let of_space = |of: &SpaceId| *of == space;
		holdings.extend(
			(self.made.changes.iter())
				.filter(|(of, parcel, _)| of_space(of) && !held.contains(&parcel.id()))
				.map(|(_, parcel, depth)| Holding::Change {
					id: parcel.id(),
					millis: parcel.change.timestamp().millis(),
					depth: *depth,
					complete: parcel.payload.is_some() && !parcel.keys.is_empty(),
				}),
		);
		holdings.extend(
			(self.made.record_keys.iter())
				.filter(|(of, ..)| of_space(of))
				.map(|(_, statement, key)| Holding::RecordKey {
					statement: *statement,
					key: (*key).clone(),
				}),
		);
		holdings.extend(
			(self.made.blob_keys.iter())
				.filter(|(of, ..)| of_space(of))
				.map(|(_, sealed, key)| Holding::BlobKey {
					sealed: *sealed,
					key: (*key).clone(),
				}),
		);
		holdings.extend(
			(self.made.accounts.iter())
				.filter(|(of, ..)| of_space(of))
				.map(|(_, issued, page)| Holding::Account {
					id: Hash::of(page),
					issued: *issued,
				}),
		);
		holdings.extend(
			(self.made.misstated.iter())
				.filter(|(of, _)| of_space(of))
				.map(|(_, holding)| (*holding).clone()),
		);
		Ok(holdings)
	}

	fn sends(&self, space: SpaceId, peer: &Peer, holding: &Holding) -> Result<bool, NodeError> {
		let made = match holding {
			Holding::Change { id, .. } => self.made_up(space, *id).is_some(),
			Holding::RecordKey { key, .. } => self
				.made
				.record_keys
				.iter()
				.any(|(_, _, made)| *made == key),
			Holding::BlobKey { key, .. } => {
				self.made.blob_keys.iter().any(|(_, _, made)| *made == key)
			}
			Holding::Account { id, .. } => {
				(self.made.accounts.iter()).any(|(_, _, page)| Hash::of(page) == *id)
			}
			Holding::Drafts { .. } => false,
		} || (self.made.misstated.iter()).any(|(_, misstated)| *misstated == holding);
		if made {
			self.made.note(HOLDING, of_holding(holding));
			// A key goes with what it says it holds of it, and is asked of it nowhere else.
			match holding {
				Holding::RecordKey { .. } => self.made.note_item("RecordKey"),
				Holding::BlobKey { .. } => self.made.note_item("BlobKey"),
				Holding::Change { .. } | Holding::Account { .. } | Holding::Drafts { .. } => {}
			}
		}
		Ok(made || (!self.asks(space) && self.syncing.sends(space, peer, holding)?))
	}

	fn wanted_blobs(
		&mut self,
		space: SpaceId,
		peer: &Peer,
		asked: &BTreeSet<Hash>,
		most: usize,
	) -> Result<Vec<Hash>, NodeError> {
		if self.asks(space) {
			return Ok(Vec::new());
		}
		self.syncing.wanted_blobs(space, peer, asked, most)
	}

	fn sends_blobs(&self, space: SpaceId, peer: &Peer) -> Result<bool, NodeError> {
		Ok(!self.asks(space) && self.syncing.sends_blobs(space, peer)?)
	}

	fn challenges(&mut self, space: SpaceId, peer: &ShortKey) -> Result<Vec<Challenge>, NodeError> {
		if self.asks(space) {
			return Ok(Vec::new());
		}
		self.syncing.challenges(space, peer)
	}

	fn proved(
		&mut self,
		space: SpaceId,
		peer: &ShortKey,
		challenges: &[Challenge],
		answers: &[Option<[u8; 32]>],
	) -> Result<(), NodeError> {
		self.syncing.proved(space, peer, challenges, answers)
	}

	fn prove(
		&mut self,
		space: SpaceId,
		peer: &ShortKey,
		challenges: &[Challenge],
	) -> Result<Vec<Option<[u8; 32]>>, NodeError> {
		self.syncing.prove(space, peer, challenges)
	}

	fn parcel(
		&self,
		space: SpaceId,
		peer: &Peer,
		id: ChangeId,
	) -> Result<Option<Parcel>, NodeError> {
		if let Some(parcel) = self.made_up(space, id) {
			self.made.note_item("Change");
			return Ok(Some(parcel.clone()));
		}
		if self.asks(space) {
			return Ok(None);
		}
		let mut parcel = self.syncing.parcel(space, peer, id)?;
		if self
			.made
			.withheld
			.is_some_and(|withheld| withheld.contains(&id))
			&& let Some(parcel) = &mut parcel
		{
			parcel.payload = None;
		}
		Ok(parcel)
	}

	fn blob(
		&self,
		space: SpaceId,
		sealed: &Hash,
	) -> Result<Option<(u64, BlobBytes<'_>)>, NodeError> {
		match self.made.blobs.get(&(space, *sealed)) {
			Some(bytes) => {
				self.made.note_item("Blob");
				Ok(Some((bytes.len() as u64, Box::new(*bytes))))
			}
			None if self.asks(space) => Ok(None),
			None => self.syncing.blob(space, sealed),
		}
	}

	fn receive_change(
		&mut self,
		space: SpaceId,
		peer: &Peer,
		parcel: Parcel,
	) -> Result<bool, NodeError> {
		self.came.entry(space).or_default().insert(parcel.id());
		if self.asks(space) {
			return Ok(false);
		}
		self.syncing.receive_change(space, peer, parcel)
	}

	fn receive_record_key(
		&mut self,
		space: SpaceId,
		statement: StatementId,
		key: WrappedKey,
	) -> Result<bool, NodeError> {
		self.came.entry(space).or_default();
		if self.asks(space) {
			return Ok(false);
		}
		self.syncing.receive_record_key(space, statement, key)
	}

	fn receive_blob_key(
		&mut self,
		space: SpaceId,
		sealed: Hash,
		key: WrappedBlobKey,
	) -> Result<bool, NodeError> {
		self.came.entry(space).or_default();
		if self.asks(space) {
			return Ok(false);
		}
		self.syncing.receive_blob_key(space, sealed, key)
	}

	fn receive_blob(
		&mut self,
		space: SpaceId,
		sealed: Hash,
		size: u64,
		bytes: &mut dyn Read,
	) -> Result<bool, NodeError> {
		self.came.entry(space).or_default();
		if self.asks(space) {
			return Ok(false);
		}
		self.syncing.receive_blob(space, sealed, size, bytes)
	}

	fn account(&self, space: SpaceId, id: &Hash) -> Result<Option<Vec<u8>>, NodeError> {
		let made = (self.made.accounts.iter())
			.find(|(of, _, page)| *of == space && Hash::of(page) == *id)
			.map(|(_, _, page)| page.to_vec());
		match made {
			Some(page) => {
				self.made.note_item("Account");
				Ok(Some(page))
			}
			None if self.asks(space) => Ok(None),
			None => self.syncing.account(space, id),
		}
	}

	fn receive_account(&mut self, space: SpaceId, page: Vec<u8>) -> Result<bool, NodeError> {
		self.came.entry(space).or_default();
		if self.asks(space) {
			return Ok(false);
		}
		self.syncing.receive_account(space, page)
	}

	fn finish_space(&mut self, space: SpaceId, blobs_follow: bool) -> Result<(), NodeError> {
		if self.asks(space) {
			return Ok(());
		}
		self.syncing.finish_space(space, blobs_follow)
	}

	fn pause(&mut self) -> Result<(), NodeError> {
		self.syncing.pause()
	}
}

/// What a side of a sync gave: what it says, with what its checkouts held before.
pub(crate) type Gave = Result<(Synced, BTreeMap<EntityId, Hash>), SyncError>;

/// Syncs an infected device, with what it made up, with an honest one, in memory: which of the
/// two starts, and when. Neither has settled what came yet.
pub(crate) fn sync_infected(
	(infected, made): (&mut Library, &MadeUp<'_>),
	honest: &mut Library,
	initiates: bool,
	at: u64,
) -> (Came, Gave, Gave) {
	let (mut infected_end, mut honest_end) = pipes(infected.endpoint(), honest.endpoint());
	let known = honest.checkout_contents().expect("reads");
	let infected_known = infected.checkout_contents().expect("reads");
	let now = move || at;
	let ((came, by_infected), by_honest) = std::thread::scope(|scope| {
		let by_infected = scope.spawn(|| {
			let mut holder = Infected::new(Syncing::new(infected, &now), made);
			let synced = if initiates {
				nibkeep_sync::initiate(&mut infected_end, &mut holder)
			} else {
				nibkeep_sync::respond(&mut infected_end, &mut holder)
			};
			drop(infected_end);
			(holder.came(), synced)
		});
		let mut syncing = Syncing::new(honest, &now);
		let synced = if initiates {
			nibkeep_sync::respond(&mut honest_end, &mut syncing)
		} else {
			nibkeep_sync::initiate(&mut honest_end, &mut syncing)
		};
		drop(syncing);
		drop(honest_end);
		(by_infected.join().expect("the infected device ran"), synced)
	});
	(
		came,
		by_infected.map(|synced| (synced, infected_known)),
		by_honest.map(|synced| (synced, known)),
	)
}

/// Every change that a device holds of a space.
pub(crate) fn parcels(library: &mut Library, space: SpaceId, at: u64) -> Vec<Parcel> {
	let now = || at;
	let peer = Peer::Replica(own_key(library).short());
	let syncing = Syncing::new(library, &now);
	(syncing.holdings(space).expect("reads").into_iter())
		.filter_map(|holding| match holding {
			Holding::Change { id, .. } => syncing.parcel(space, &peer, id).expect("reads"),
			_ => None,
		})
		.collect()
}

/// The changes that no other change of a space builds on, as a device holds it.
pub(crate) fn heads(library: &mut Library, space: SpaceId, at: u64) -> BTreeSet<ChangeId> {
	let held = parcels(library, space, at);
	let below: BTreeSet<ChangeId> = (held.iter())
		.flat_map(|parcel| parcel.change.parents().iter().copied())
		.collect();
	(held.iter().map(|parcel| parcel.change.id()))
		.filter(|id| !below.contains(id))
		.collect()
}

/// The governing operations that list a key, by its own signature, as a replica of `member`'s.
pub(crate) fn listing(
	(space, member): (SpaceId, EntityId),
	(signing, encryption): (&SigningKey, &EncryptionKey),
	rng: &mut TestRng,
) -> Vec<Operation> {
	let key = signing.verifying_key();
	let listing = Listing::sign(signing, encryption, space, (member, false)).to_text();
	let replica = SpaceReplica {
		record: replica_record(space, &key),
		device_record: device_record(space, &key),
		member,
		signing: &key,
		encryption,
		listing: &listing,
		endpoint: None,
		device: "x",
		app: "nib",
		ai_agent: false,
	};
	list_replica(&replica, rng).governing
}

/// A governing change of `space` that `key` signs, on these parents and at this time.
pub(crate) fn governing(
	(space, keys): (SpaceId, &SpaceKeys),
	key: &SigningKey,
	(on, at): (BTreeSet<ChangeId>, u64),
	operations: Vec<Operation>,
	rng: &mut TestRng,
) -> Parcel {
	let payload = Payload {
		operations,
		..Payload::default()
	};
	let mut draft = Draft::new(on, Timestamp::new(at, 0), payload);
	draft.kind = Kind::Governing;
	Change::create(space, keys, key, &draft, rng)
}

/// Gives a file a time, which NibKeep records with it: with the clock's, no two runs of a
/// seed would be alike.
pub(crate) fn date(path: &Path, millis: u64) {
	let modified = std::time::UNIX_EPOCH + std::time::Duration::from_millis(millis);
	(std::fs::File::options().write(true).open(path))
		.and_then(|file| file.set_modified(modified))
		.expect("sets the file's time");
}
