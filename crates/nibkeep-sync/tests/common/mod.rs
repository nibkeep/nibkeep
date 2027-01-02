//! Replicas of a space in memory, and connections between them over channels.

// Each test file uses only some of the helpers.
#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::io::Read;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use nibkeep_base::{Hash, SpaceId, StatementId};
use nibkeep_crypto::{Ed25519Signature, Key, ShortKey, SigningKey, seal_blob};
use nibkeep_log::{ChangeId, Log, Parcel, Received, SpaceKeys, WrappedBlobKey, WrappedKey};
use nibkeep_model::storage::Infallibly;
use nibkeep_sync::{
	Challenge, Holder, Holding, Peer, SyncError, Synced, Transport, TransportError,
};
use nibkeep_testkit::TestRng;
use nibkeep_time::Clock;

/// How far ahead of a replica's wall clock a received change may be: an hour.
pub(crate) const DRIFT: u64 = 3_600_000;

/// A replica of one space, in memory, with the blobs it holds.
pub(crate) struct Replica {
	pub(crate) key: SigningKey,
	pub(crate) endpoint: [u8; 32],
	pub(crate) space: SpaceId,
	pub(crate) keys: SpaceKeys,
	pub(crate) log: Log,
	pub(crate) blobs: BTreeMap<Hash, Vec<u8>>,
	/// The verifying keys of the replicas it syncs with.
	pub(crate) peers: BTreeSet<[u8; 32]>,
	/// The wall clock, for what it receives.
	pub(crate) wall: u64,
	/// How many items it received since the sync last had it save them, as a replica that
	/// saves what it receives together would hold them unsaved.
	pub(crate) unsaved: Arc<AtomicUsize>,
	/// The sealed blobs it does not keep, and so never asks for.
	pub(crate) declines: BTreeSet<Hash>,
	/// The verifying keys of the replicas it sends no blobs to.
	pub(crate) no_blobs_to: BTreeSet<[u8; 32]>,
	/// How many sealed blobs it asked for in each ask, in order.
	pub(crate) asks: Vec<usize>,
	/// The challenges it puts to each peer, by its verifying key.
	pub(crate) challenges: BTreeMap<[u8; 32], Vec<Challenge>>,
	/// The answers it was given, with their challenges, in order.
	pub(crate) proofs: Vec<(Challenge, Option<[u8; 32]>)>,
	/// The sealed blobs it removes now, which it proves to nobody.
	pub(crate) removing: BTreeSet<Hash>,
	/// The sealed blobs it holds for others, as it proved them.
	pub(crate) held: BTreeSet<Hash>,
	/// The listings of its own key by a recovery code, which it sends as the initiator.
	pub(crate) introductions: Vec<nibkeep_governance::RecoveryListing>,
	/// The recovery keys of the codes that stand in its space, by which it takes a peer's
	/// listing of itself.
	pub(crate) codes: BTreeSet<[u8; 32]>,
	/// The peer that introduced itself in this sync by such a listing, if one did.
	pub(crate) introduced: Option<[u8; 32]>,
	/// The parts of sealed blobs that transfers through `nibkeep/blob/1` left as they
	/// stopped.
	pub(crate) parts: BTreeMap<Hash, Vec<u8>>,
	/// The latest record of drafts that it keeps, with when it was issued and the hashes of its
	/// parts.
	pub(crate) drafts: Option<(u64, Vec<u8>, Vec<Hash>)>,
	/// The spaces that it was told each sync is of.
	pub(crate) agreed: Vec<BTreeSet<SpaceId>>,
}

impl Replica {
	/// Notes an item received, unsaved until the sync pauses or finishes the space.
	fn received(&self) {
		self.unsaved.fetch_add(1, Ordering::Relaxed);
	}
}

impl Replica {
	pub(crate) fn new(rng: &mut TestRng, space: SpaceId, keys: &SpaceKeys) -> Self {
		Self {
			key: rng.signing_key(),
			endpoint: rng.bytes(),
			space,
			keys: keys.clone(),
			log: Log::new(space, Clock::new(DRIFT)),
			blobs: BTreeMap::new(),
			peers: BTreeSet::new(),
			wall: 0,
			unsaved: Arc::new(AtomicUsize::new(0)),
			declines: BTreeSet::new(),
			no_blobs_to: BTreeSet::new(),
			asks: Vec::new(),
			challenges: BTreeMap::new(),
			proofs: Vec::new(),
			removing: BTreeSet::new(),
			held: BTreeSet::new(),
			introductions: Vec::new(),
			codes: BTreeSet::new(),
			introduced: None,
			parts: BTreeMap::new(),
			drafts: None,
			agreed: Vec::new(),
		}
	}

	/// Keeps a record of drafts, issued at `issued`, with a part of `len` bytes.
	pub(crate) fn tell_drafts(&mut self, issued: u64, len: u8) -> Hash {
		let part = vec![len; len.into()];
		let sealed = Hash::of(&part);
		let record = [&issued.to_be_bytes(), sealed.digest()].concat();
		self.blobs.insert(sealed, part);
		self.drafts = Some((issued, record, vec![sealed]));
		sealed
	}

	/// The sealed blobs it keeps and lacks, sorted, none of `asked`.
	fn lacks(&self, asked: &BTreeSet<Hash>) -> Vec<Hash> {
		(self.log.keyed_blobs().infallible().into_iter())
			.filter(|sealed| {
				!self.blobs.contains_key(sealed)
					&& !self.declines.contains(sealed)
					&& !asked.contains(sealed)
			})
			.collect()
	}

	/// The parts of its drafts that it lacks.
	fn lacks_parts(&self) -> Vec<Hash> {
		let parts = (self.drafts.iter()).flat_map(|(_, _, parts)| parts.clone());
		parts
			.filter(|part| !self.blobs.contains_key(part))
			.collect()
	}

	/// Seals a blob of `len` bytes and keeps it, with its key; returns its sealed hash.
	pub(crate) fn add_blob(&mut self, rng: &mut TestRng, len: usize) -> Hash {
		let content: Vec<u8> = (0..len)
			.map(|index| u8::try_from(index % 251).expect("below 251"))
			.collect();
		let blob_key = Key::generate(rng);
		let mut sealed = Vec::new();
		let made = seal_blob(&blob_key, content.as_slice(), &mut sealed, rng).expect("seals");
		self.log
			.add_blob_key(made.content, made.sealed, blob_key, &self.keys, rng)
			.expect("adds the key");
		self.blobs.insert(made.sealed, sealed);
		made.sealed
	}
}

impl Holder for Replica {
	type Error = Infallible;

	fn short_key(&self) -> ShortKey {
		self.key.short_key()
	}

	fn sign_ed25519(&self, context: &'static str, message: &[u8]) -> Ed25519Signature {
		self.key.sign_ed25519(context, message)
	}

	fn spaces_with(&self, peer: &ShortKey) -> Result<Vec<SpaceId>, Infallible> {
		Ok(
			if self.peers.contains(peer.id().as_bytes())
				|| self.introduced == Some(*peer.id().as_bytes())
			{
				vec![self.space]
			} else {
				Vec::new()
			},
		)
	}

	fn introductions(
		&self,
		_: &[u8; 32],
	) -> Result<Vec<nibkeep_governance::RecoveryListing>, Infallible> {
		Ok(self.introductions.clone())
	}

	fn introduced(
		&mut self,
		peer: &ShortKey,
		listings: &[nibkeep_governance::RecoveryListing],
	) -> Result<(), Infallible> {
		// A listing of the peer's own key, in this space, by a code that stands here, for
		// this sync alone.
		self.introduced = listings
			.iter()
			.any(|listing| {
				listing.key == peer.id()
					&& listing.space == self.space
					&& listing.verifies()
					&& self.codes.contains(listing.recovery_key.id().as_bytes())
			})
			.then_some(*peer.id().as_bytes());
		Ok(())
	}

	fn agreed(&mut self, _: &ShortKey, spaces: &BTreeSet<SpaceId>) -> Result<(), Infallible> {
		self.agreed.push(spaces.clone());
		Ok(())
	}

	fn drafts(&self, _: SpaceId, id: &Hash) -> Result<Option<Vec<u8>>, Infallible> {
		let record = (self.drafts.as_ref()).map(|(_, record, _)| record.clone());
		Ok(record.filter(|record| Hash::of(record) == *id))
	}

	fn receive_drafts(&mut self, _: SpaceId, record: Vec<u8>) -> Result<bool, Infallible> {
		self.received();
		let (issued, part) = record.split_at(8);
		let issued = u64::from_be_bytes(issued.try_into().expect("eight bytes"));
		let later = (self.drafts.as_ref()).is_none_or(|(kept, ..)| *kept < issued);
		if later {
			let part = Hash::from_blake3_digest(part.try_into().expect("a hash"));
			self.drafts = Some((issued, record, vec![part]));
		}
		Ok(later)
	}

	fn holdings(&self, space: SpaceId) -> Result<Vec<Holding>, Infallible> {
		assert_eq!(space, self.space);
		let mut holdings: Vec<Holding> = self
			.log
			.summaries()
			.infallible()
			.into_iter()
			.map(|summary| Holding::Change {
				id: summary.id,
				millis: summary.millis,
				depth: summary.depth,
				complete: summary.complete,
			})
			.collect();
		holdings.extend(
			(self.log.wrapped_keys().infallible().into_iter())
				.map(|(statement, key)| Holding::RecordKey { statement, key }),
		);
		holdings.extend(
			self.log
				.wrapped_blob_keys()
				.infallible()
				.into_iter()
				.map(|(sealed, key)| Holding::BlobKey { sealed, key }),
		);
		holdings.extend(
			self.drafts
				.iter()
				.map(|(issued, record, _)| Holding::Drafts {
					id: Hash::of(record),
					issued: *issued,
				}),
		);
		Ok(holdings)
	}

	fn wanted_blobs(
		&mut self,
		space: SpaceId,
		_: &Peer,
		asked: &BTreeSet<Hash>,
		most: usize,
	) -> Result<Vec<Hash>, Infallible> {
		assert_eq!(space, self.space);
		// Saved before it asks, as a sync asks once what came is saved.
		assert_eq!(self.unsaved.load(Ordering::Relaxed), 0);
		let wanted: Vec<Hash> = (self.lacks(asked).into_iter())
			.chain((self.lacks_parts().into_iter()).filter(|part| !asked.contains(part)))
			.take(most)
			.collect();
		self.asks.push(wanted.len());
		Ok(wanted)
	}

	fn sends_blobs(&self, _: SpaceId, peer: &Peer) -> Result<bool, Infallible> {
		Ok(peer
			.replica()
			.is_none_or(|peer| !self.no_blobs_to.contains(peer.id().as_bytes())))
	}

	fn challenges(&mut self, _: SpaceId, peer: &ShortKey) -> Result<Vec<Challenge>, Infallible> {
		// Saved before it asks, as a sync asks once what came is saved.
		assert_eq!(self.unsaved.load(Ordering::Relaxed), 0);
		Ok(self
			.challenges
			.remove(peer.id().as_bytes())
			.unwrap_or_default())
	}

	fn proved(
		&mut self,
		_: SpaceId,
		_: &ShortKey,
		challenges: &[Challenge],
		answers: &[Option<[u8; 32]>],
	) -> Result<(), Infallible> {
		self.proofs
			.extend(challenges.iter().cloned().zip(answers.iter().copied()));
		Ok(())
	}

	fn prove(
		&mut self,
		_: SpaceId,
		_: &ShortKey,
		challenges: &[Challenge],
	) -> Result<Vec<Option<[u8; 32]>>, Infallible> {
		assert_eq!(self.unsaved.load(Ordering::Relaxed), 0);
		Ok(challenges
			.iter()
			.map(|challenge| {
				if self.removing.contains(&challenge.sealed) {
					return None;
				}
				let bytes = self.blobs.get(&challenge.sealed)?;
				// Held before it answers.
				self.held.insert(challenge.sealed);
				challenge.answer_from(bytes)
			})
			.collect())
	}

	fn parcel(&self, _: SpaceId, _: &Peer, id: ChangeId) -> Result<Option<Parcel>, Infallible> {
		Ok(self.log.parcel(id).infallible())
	}

	fn blob(
		&self,
		_: SpaceId,
		sealed: &Hash,
	) -> Result<Option<(u64, nibkeep_sync::BlobBytes<'_>)>, Infallible> {
		Ok(self.blobs.get(sealed).map(|bytes| {
			let reader: Box<dyn Read + '_> = Box::new(bytes.as_slice());
			(bytes.len() as u64, reader)
		}))
	}

	fn receive_change(&mut self, _: SpaceId, _: &Peer, parcel: Parcel) -> Result<bool, Infallible> {
		self.received();
		// What the log rejects is dropped, as a replica does.
		Ok(matches!(
			self.log.receive(parcel, &self.keys, self.wall),
			Ok(Received::Accepted(_) | Received::Waiting | Received::Completed)
		))
	}

	fn receive_record_key(
		&mut self,
		_: SpaceId,
		statement: StatementId,
		key: WrappedKey,
	) -> Result<bool, Infallible> {
		self.received();
		let before = self.log.wrapped_keys_of(statement)?.len();
		let _ = self.log.receive_wrapped_key(statement, key, &self.keys);
		Ok(self.log.wrapped_keys_of(statement)?.len() > before)
	}

	fn receive_blob_key(
		&mut self,
		_: SpaceId,
		sealed: Hash,
		key: WrappedBlobKey,
	) -> Result<bool, Infallible> {
		self.received();
		let before = self.log.wrapped_blob_keys_of(&sealed).infallible();
		let _ = self.log.receive_blob_key(sealed, key, &self.keys);
		Ok(self.log.wrapped_blob_keys_of(&sealed).infallible() != before)
	}

	fn receive_blob(
		&mut self,
		_: SpaceId,
		sealed: Hash,
		size: u64,
		bytes: &mut dyn Read,
	) -> Result<bool, Infallible> {
		// A blob takes long to come, and is saved apart, with what came before.
		self.unsaved.store(0, Ordering::Relaxed);
		// A blob without its key is not wanted, but for a part of the drafts.
		if !self.log.has_blob_key(&sealed).infallible() && !self.lacks_parts().contains(&sealed) {
			return Ok(false);
		}
		let mut received = Vec::new();
		if bytes.read_to_end(&mut received).is_ok()
			&& received.len() as u64 == size
			&& Hash::of(&received) == sealed
		{
			self.blobs.insert(sealed, received);
			return Ok(true);
		}
		Ok(false)
	}

	fn part(&self, _: SpaceId, sealed: &Hash) -> Result<u64, Infallible> {
		Ok(self.parts.get(sealed).map_or(0, |part| part.len() as u64))
	}

	fn takes_blobs(
		&mut self,
		space: SpaceId,
		peer: &ShortKey,
		offers: &[(Hash, u64)],
	) -> Result<Vec<Option<u64>>, Infallible> {
		let _ = peer;
		let lacks: BTreeSet<Hash> = (self.lacks(&BTreeSet::new()).into_iter())
			.chain(self.lacks_parts())
			.collect();
		offers
			.iter()
			.map(|(sealed, _)| {
				if lacks.contains(sealed) {
					self.part(space, sealed).map(Some)
				} else {
					Ok(None)
				}
			})
			.collect()
	}

	fn receive_blob_from(
		&mut self,
		_: SpaceId,
		sealed: Hash,
		(size, offset): (u64, u64),
		bytes: &mut dyn Read,
	) -> Result<bool, Infallible> {
		self.unsaved.store(0, Ordering::Relaxed);
		let named =
			self.log.has_blob_key(&sealed).infallible() || self.lacks_parts().contains(&sealed);
		if !named || self.blobs.contains_key(&sealed) {
			return Ok(false);
		}
		let part = self.parts.entry(sealed).or_default();
		if offset != part.len() as u64 {
			if offset != 0 {
				return Ok(false);
			}
			part.clear();
		}
		// Written as the bytes come, so that what came stays if the transfer stops.
		let mut buffer = [0; 4096];
		loop {
			match bytes.read(&mut buffer) {
				Ok(0) => break,
				Ok(count) => part.extend_from_slice(&buffer[..count]),
				Err(_) => return Ok(false),
			}
		}
		if (part.len() as u64) < size {
			return Ok(false);
		}
		// Whole: kept if it has its sealed hash, and dropped either way as a part.
		let whole = self.parts.remove(&sealed).unwrap_or_default();
		if whole.len() as u64 == size && Hash::of(&whole) == sealed {
			self.blobs.insert(sealed, whole);
			return Ok(true);
		}
		Ok(false)
	}

	fn finish_space(&mut self, _: SpaceId, _: bool) -> Result<(), Infallible> {
		self.unsaved.store(0, Ordering::Relaxed);
		Ok(())
	}

	fn pause(&mut self) -> Result<(), Infallible> {
		self.unsaved.store(0, Ordering::Relaxed);
		Ok(())
	}
}

/// One end of a connection over channels, which can be cut after a number of messages.
pub(crate) struct Pipe {
	to: Option<mpsc::Sender<Vec<u8>>>,
	from: mpsc::Receiver<Vec<u8>>,
	own: [u8; 32],
	peer: [u8; 32],
	binding: [u8; 32],
	/// How many more messages this end may send, if it is to be cut.
	budget: Option<usize>,
	/// A message taken from `from` to tell whether one had arrived, and not yet received.
	early: Option<Vec<u8>>,
	/// What its side's holder holds unsaved, and how many times this end waited for a
	/// message, or sent one, meanwhile: never, in a sync that succeeds.
	watched: Option<(Arc<AtomicUsize>, Arc<AtomicUsize>)>,
	/// How many messages it received.
	received: usize,
	/// How long its side let each of the messages take that were to come within some time.
	limits: Arc<Mutex<Vec<Duration>>>,
	/// The version of `nibkeep/mailbox` that the connection agreed on.
	pub(crate) version: u8,
}

impl Pipe {
	/// Whether the next message comes late, after its side looked whether it had come and
	/// before it waits for it, as over a network: every third, on a watched end.
	const fn late(&self) -> bool {
		self.watched.is_some() && self.received % 3 == 2
	}

	/// Watches this end: how many times it waits for a message, or sends one, while its
	/// side's holder holds what it received unsaved, as `unsaved` counts it.
	pub(crate) fn watch(&mut self, unsaved: &Arc<AtomicUsize>) -> Arc<AtomicUsize> {
		let noted = Arc::new(AtomicUsize::new(0));
		self.watched = Some((unsaved.clone(), noted.clone()));
		noted
	}

	/// How long its side let each of the messages take that were to come within some time.
	pub(crate) fn limits(&self) -> Arc<Mutex<Vec<Duration>>> {
		self.limits.clone()
	}

	/// Notes a wait or a send while its side's holder holds what it received unsaved.
	fn note_unsaved(&self) {
		if let Some((unsaved, noted)) = &self.watched
			&& unsaved.load(Ordering::Relaxed) > 0
		{
			noted.fetch_add(1, Ordering::Relaxed);
		}
	}
}

impl Transport for Pipe {
	fn send(&mut self, message: &[u8]) -> Result<(), TransportError> {
		self.note_unsaved();
		if self.budget == Some(0) {
			// The other end sees the connection close.
			self.to = None;
		}
		if let Some(budget) = &mut self.budget {
			*budget = budget.saturating_sub(1);
		}
		let to = self
			.to
			.as_ref()
			.ok_or_else(|| TransportError("cut".to_owned()))?;
		to.send(message.to_vec())
			.map_err(|_| TransportError("closed".to_owned()))
	}

	fn receive(&mut self) -> Result<Vec<u8>, TransportError> {
		if self.late() {
			self.note_unsaved();
		}
		self.received += 1;
		if let Some(message) = self.early.take() {
			return Ok(message);
		}
		match self.from.try_recv() {
			Ok(message) => return Ok(message),
			Err(mpsc::TryRecvError::Empty) => self.note_unsaved(),
			Err(mpsc::TryRecvError::Disconnected) => {}
		}
		self.from
			.recv()
			.map_err(|_| TransportError("closed".to_owned()))
	}

	fn next_within(&mut self, wait: Duration) {
		self.limits.lock().expect("not poisoned").push(wait);
	}

	fn has_message(&mut self) -> bool {
		if self.late() {
			return false;
		}
		if self.early.is_some() {
			return true;
		}
		match self.from.try_recv() {
			Ok(message) => {
				self.early = Some(message);
				true
			}
			Err(mpsc::TryRecvError::Empty) => false,
			Err(mpsc::TryRecvError::Disconnected) => true,
		}
	}

	fn mailbox_version(&self) -> u8 {
		self.version
	}

	fn binding(&self) -> [u8; 32] {
		self.binding
	}

	fn own_endpoint(&self) -> [u8; 32] {
		self.own
	}

	fn peer_endpoint(&self) -> [u8; 32] {
		self.peer
	}
}

/// A connection between two endpoints: the end of `a`, which may be cut after `budget`
/// messages, and the end of `b`.
pub(crate) fn pipes(
	a: [u8; 32],
	b: [u8; 32],
	binding: [u8; 32],
	budget: Option<usize>,
) -> (Pipe, Pipe) {
	let (a_end, mut b_end) = pipes_bound(a, b, binding, binding);
	b_end.budget = None;
	(Pipe { budget, ..a_end }, b_end)
}

/// A connection whose two ends see different bindings, as two connections that an attacker
/// joins would.
pub(crate) fn pipes_bound(
	a: [u8; 32],
	b: [u8; 32],
	binding_a: [u8; 32],
	binding_b: [u8; 32],
) -> (Pipe, Pipe) {
	let (to_b, from_a) = mpsc::channel();
	let (to_a, from_b) = mpsc::channel();
	(
		Pipe {
			to: Some(to_b),
			from: from_b,
			own: a,
			peer: b,
			binding: binding_a,
			budget: None,
			early: None,
			watched: None,
			received: 0,
			limits: Arc::default(),
			version: nibkeep_sync::mailbox::VERSION,
		},
		Pipe {
			to: Some(to_a),
			from: from_a,
			own: b,
			peer: a,
			binding: binding_b,
			budget: None,
			early: None,
			watched: None,
			received: 0,
			limits: Arc::default(),
			version: nibkeep_sync::mailbox::VERSION,
		},
	)
}

/// Syncs two replicas: `a` connects to `b`, and its end is cut after `budget` messages if
/// one is given. Returns what each side's sync gave.
pub(crate) fn sync(
	a: &mut Replica,
	b: &mut Replica,
	binding: [u8; 32],
	budget: Option<usize>,
) -> (Result<Synced, SyncError>, Result<Synced, SyncError>) {
	let (a_end, b_end) = pipes(a.endpoint, b.endpoint, binding, budget);
	sync_over(a, b, a_end, b_end)
}

/// Syncs two replicas as [`sync`] does, `a` leaving the sealed blobs to `nibkeep/blob/1`.
pub(crate) fn sync_apart(
	a: &mut Replica,
	b: &mut Replica,
	binding: [u8; 32],
	budget: Option<usize>,
) -> (Result<Synced, SyncError>, Result<Synced, SyncError>) {
	let (a_end, b_end) = pipes(a.endpoint, b.endpoint, binding, budget);
	run_over(a, b, a_end, b_end, Exchange::Apart)
}

/// Moves the sealed blobs that `synced`, `a`'s sync with `b` apart, left, over
/// `nibkeep/blob/1`: `a` connects to `b`, and its end is cut after `budget` messages if one
/// is given. Returns what each side's exchange gave.
pub(crate) fn move_blobs(
	a: &mut Replica,
	b: &mut Replica,
	binding: [u8; 32],
	budget: Option<usize>,
	synced: &Synced,
) -> (Result<Synced, SyncError>, Result<Synced, SyncError>) {
	let (a_end, b_end) = pipes(a.endpoint, b.endpoint, binding, budget);
	run_over(a, b, a_end, b_end, Exchange::Blobs(synced))
}

/// What two sides run over a connection.
#[derive(Clone, Copy)]
enum Exchange<'s> {
	/// A sync.
	Sync,
	/// A sync that leaves the blobs apart.
	Apart,
	/// The exchange of blobs that a sync apart left.
	Blobs(&'s Synced),
}

/// Syncs two replicas over the two ends of a connection: `a` connects to `b`. In a sync that
/// succeeds, neither side waits for the other, or sends to it, while it holds what it
/// received unsaved.
pub(crate) fn sync_over(
	a: &mut Replica,
	b: &mut Replica,
	a_end: Pipe,
	b_end: Pipe,
) -> (Result<Synced, SyncError>, Result<Synced, SyncError>) {
	run_over(a, b, a_end, b_end, Exchange::Sync)
}

fn run_over(
	a: &mut Replica,
	b: &mut Replica,
	mut a_end: Pipe,
	mut b_end: Pipe,
	exchange: Exchange<'_>,
) -> (Result<Synced, SyncError>, Result<Synced, SyncError>) {
	// What a sync that failed received was saved as it ended, as a replica's is.
	a.unsaved.store(0, Ordering::Relaxed);
	b.unsaved.store(0, Ordering::Relaxed);
	let noted = Arc::new(AtomicUsize::new(0));
	a_end.watched = Some((a.unsaved.clone(), noted.clone()));
	b_end.watched = Some((b.unsaved.clone(), noted.clone()));
	let synced = std::thread::scope(|scope| {
		let initiator = scope.spawn(|| {
			let synced = match exchange {
				Exchange::Sync => nibkeep_sync::initiate(&mut a_end, a),
				Exchange::Apart => nibkeep_sync::initiate_apart(&mut a_end, a),
				Exchange::Blobs(synced) => nibkeep_sync::initiate_blobs(&mut a_end, a, synced),
			};
			drop(a_end);
			synced
		});
		let responded = match exchange {
			Exchange::Blobs(_) => nibkeep_sync::respond_blobs(&mut b_end, b),
			Exchange::Sync | Exchange::Apart => nibkeep_sync::respond(&mut b_end, b),
		};
		drop(b_end);
		(initiator.join().expect("the initiator ran"), responded)
	});
	if synced.0.is_ok() && synced.1.is_ok() {
		assert_eq!(
			noted.load(Ordering::Relaxed),
			0,
			"a side waited or sent while it held what it received unsaved"
		);
	}
	synced
}
