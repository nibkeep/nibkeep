//! One side's data in a sync or an exchange of blobs, as the code shared by replicas and
//! mailboxes reads and writes it: a replica's [`Holder`] with the peer it syncs with, or a
//! mailbox with the replica that uses it ([`crate::mailbox`]).

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::num::NonZeroU64;

use nibkeep_base::{Hash, SpaceId, StatementId};
use nibkeep_log::{ChangeId, Parcel, WrappedBlobKey, WrappedKey};

use crate::session::Peer;
use crate::{BlobBytes, Challenge, Holder, Holding, Listed, SyncError};

/// A blob offered through `nibkeep/blob/1` or to a mailbox: its sealed hash and whole size,
/// which holds a tag at least, and, to a mailbox, whether it is to keep it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Offered {
	pub(crate) sealed: Hash,
	pub(crate) size: NonZeroU64,
	/// `Some` in an offer to a mailbox: whether it keeps the blob until an order releases
	/// it, or for 30 days at most.
	pub(crate) kept: Option<bool>,
}

/// What one side of a sync holds of a space, and takes in, with whom it syncs given.
pub(crate) trait Side {
	/// The spaces to sync, in the order in which this side syncs them as the initiator, as
	/// [`Holder::in_turn`] says. A mailbox only answers.
	fn in_turn(&mut self, spaces: Vec<SpaceId>) -> Result<Vec<SpaceId>, SyncError> {
		Ok(spaces)
	}
	fn prepare(&mut self, space: SpaceId) -> Result<(), SyncError>;
	fn listed(&mut self, space: SpaceId) -> Result<Listed, SyncError>;
	/// A wrapped key that this side listed by its item's ID, if it still holds it.
	fn key(&mut self, space: SpaceId, item: &[u8; 32]) -> Result<Option<Holding>, SyncError>;
	fn sends(&mut self, space: SpaceId, holding: &Holding) -> Result<bool, SyncError>;
	/// A change to send: one that this side listed as `complete`, or as not.
	fn parcel(
		&mut self,
		space: SpaceId,
		id: ChangeId,
		complete: bool,
	) -> Result<Option<Parcel>, SyncError>;
	/// Which of the changes that this side is about to send go behind the others, as
	/// [`Holder::behind`] says. A mailbox, which does not know which changes count, names none.
	fn behind(
		&mut self,
		space: SpaceId,
		changes: &[ChangeId],
	) -> Result<BTreeMap<ChangeId, usize>, SyncError> {
		let _ = (space, changes);
		Ok(BTreeMap::new())
	}
	/// The changes that this side is about to send a mailbox.
	fn sends_changes(&mut self, space: SpaceId, changes: &[ChangeId]) -> Result<(), SyncError>;
	fn account(&mut self, space: SpaceId, id: &Hash) -> Result<Option<Vec<u8>>, SyncError>;
	/// A record of drafts, which only replicas keep and send each other.
	fn drafts(&mut self, space: SpaceId, id: &Hash) -> Result<Option<Vec<u8>>, SyncError>;
	/// A change that came, with whether its sender says that it does without the recipe that
	/// the header names, as a replica says to a mailbox alone.
	fn receive_change(
		&mut self,
		space: SpaceId,
		parcel: Parcel,
		does_without: bool,
	) -> Result<bool, SyncError>;
	fn receive_record_key(
		&mut self,
		space: SpaceId,
		statement: StatementId,
		key: WrappedKey,
	) -> Result<bool, SyncError>;
	fn receive_blob_key(
		&mut self,
		space: SpaceId,
		sealed: Hash,
		key: WrappedBlobKey,
	) -> Result<bool, SyncError>;
	fn receive_account(&mut self, space: SpaceId, page: Vec<u8>) -> Result<bool, SyncError>;
	fn receive_drafts(&mut self, space: SpaceId, record: Vec<u8>) -> Result<bool, SyncError>;
	/// A blob that comes within a sync, which only replicas send.
	fn receive_blob(
		&mut self,
		space: SpaceId,
		sealed: Hash,
		size: u64,
		bytes: &mut dyn Read,
	) -> Result<bool, SyncError>;
	fn wanted_blobs(
		&mut self,
		space: SpaceId,
		asked: &BTreeSet<Hash>,
		most: usize,
	) -> Result<Vec<Hash>, SyncError>;
	fn sends_blobs(&mut self, space: SpaceId) -> Result<bool, SyncError>;
	/// The blobs that this side offers a mailbox besides those that it asks for.
	fn offers(&mut self, space: SpaceId) -> Result<Vec<Hash>, SyncError>;
	/// The blobs whose offer to a mailbox is settled.
	fn settled(&mut self, space: SpaceId, blobs: &[Hash]) -> Result<(), SyncError>;
	fn blob(
		&mut self,
		space: SpaceId,
		sealed: &Hash,
	) -> Result<Option<(u64, BlobBytes<'_>)>, SyncError>;
	fn blob_from(
		&mut self,
		space: SpaceId,
		sealed: &Hash,
		offset: u64,
	) -> Result<Option<(u64, BlobBytes<'_>)>, SyncError>;
	fn part(&mut self, space: SpaceId, sealed: &Hash) -> Result<u64, SyncError>;
	fn takes_blobs(
		&mut self,
		space: SpaceId,
		offers: &[Offered],
	) -> Result<Vec<Option<u64>>, SyncError>;
	fn receive_blob_from(
		&mut self,
		space: SpaceId,
		offer: &Offered,
		offset: u64,
		bytes: &mut dyn Read,
	) -> Result<bool, SyncError>;
	fn challenges(&mut self, space: SpaceId) -> Result<Vec<Challenge>, SyncError>;
	fn proved(
		&mut self,
		space: SpaceId,
		challenges: &[Challenge],
		answers: &[Option<[u8; 32]>],
	) -> Result<(), SyncError>;
	fn prove(
		&mut self,
		space: SpaceId,
		challenges: &[Challenge],
	) -> Result<Vec<Option<[u8; 32]>>, SyncError>;
	fn finish_space(&mut self, space: SpaceId, blobs_follow: bool) -> Result<(), SyncError>;
	fn pause(&mut self) -> Result<(), SyncError>;
}

/// A replica's holder, with the peer that it syncs with.
pub(crate) struct WithPeer<'h, H> {
	pub(crate) holder: &'h mut H,
	pub(crate) peer: Peer,
}

impl<H: Holder> Side for WithPeer<'_, H> {
	fn in_turn(&mut self, spaces: Vec<SpaceId>) -> Result<Vec<SpaceId>, SyncError> {
		self.holder.in_turn(spaces).map_err(SyncError::holder)
	}

	fn prepare(&mut self, space: SpaceId) -> Result<(), SyncError> {
		self.holder.prepare(space).map_err(SyncError::holder)
	}

	fn listed(&mut self, space: SpaceId) -> Result<Listed, SyncError> {
		let holdings = self.holder.holdings(space).map_err(SyncError::holder)?;
		Ok(holdings.into())
	}

	fn key(&mut self, _: SpaceId, _: &[u8; 32]) -> Result<Option<Holding>, SyncError> {
		// A replica lists its keys whole.
		Ok(None)
	}

	fn sends(&mut self, space: SpaceId, holding: &Holding) -> Result<bool, SyncError> {
		self.holder
			.sends(space, &self.peer, holding)
			.map_err(SyncError::holder)
	}

	fn parcel(
		&mut self,
		space: SpaceId,
		id: ChangeId,
		_: bool,
	) -> Result<Option<Parcel>, SyncError> {
		self.holder
			.parcel(space, &self.peer, id)
			.map_err(SyncError::holder)
	}

	fn behind(
		&mut self,
		space: SpaceId,
		changes: &[ChangeId],
	) -> Result<BTreeMap<ChangeId, usize>, SyncError> {
		(self.holder.behind(space, changes)).map_err(SyncError::holder)
	}

	fn sends_changes(&mut self, space: SpaceId, changes: &[ChangeId]) -> Result<(), SyncError> {
		let Peer::Mailbox(mailbox) = self.peer else {
			return Ok(());
		};
		self.holder
			.sends_changes(space, mailbox, changes)
			.map_err(SyncError::holder)
	}

	fn account(&mut self, space: SpaceId, id: &Hash) -> Result<Option<Vec<u8>>, SyncError> {
		self.holder.account(space, id).map_err(SyncError::holder)
	}

	fn drafts(&mut self, space: SpaceId, id: &Hash) -> Result<Option<Vec<u8>>, SyncError> {
		self.holder.drafts(space, id).map_err(SyncError::holder)
	}

	fn receive_change(
		&mut self,
		space: SpaceId,
		parcel: Parcel,
		does_without: bool,
	) -> Result<bool, SyncError> {
		if does_without {
			return Err(SyncError::protocol(
				"a replica told that its peer does without a recipe",
			));
		}
		self.holder
			.receive_change(space, &self.peer, parcel)
			.map_err(SyncError::holder)
	}

	fn receive_record_key(
		&mut self,
		space: SpaceId,
		statement: StatementId,
		key: WrappedKey,
	) -> Result<bool, SyncError> {
		self.holder
			.receive_record_key(space, statement, key)
			.map_err(SyncError::holder)
	}

	fn receive_blob_key(
		&mut self,
		space: SpaceId,
		sealed: Hash,
		key: WrappedBlobKey,
	) -> Result<bool, SyncError> {
		self.holder
			.receive_blob_key(space, sealed, key)
			.map_err(SyncError::holder)
	}

	fn receive_account(&mut self, space: SpaceId, page: Vec<u8>) -> Result<bool, SyncError> {
		self.holder
			.receive_account(space, page)
			.map_err(SyncError::holder)
	}

	fn receive_drafts(&mut self, space: SpaceId, record: Vec<u8>) -> Result<bool, SyncError> {
		if matches!(self.peer, Peer::Mailbox(_)) {
			return Err(SyncError::protocol("a record of drafts from a mailbox"));
		}
		self.holder
			.receive_drafts(space, record)
			.map_err(SyncError::holder)
	}

	fn receive_blob(
		&mut self,
		space: SpaceId,
		sealed: Hash,
		size: u64,
		bytes: &mut dyn Read,
	) -> Result<bool, SyncError> {
		self.holder
			.receive_blob(space, sealed, size, bytes)
			.map_err(SyncError::holder)
	}

	fn wanted_blobs(
		&mut self,
		space: SpaceId,
		asked: &BTreeSet<Hash>,
		most: usize,
	) -> Result<Vec<Hash>, SyncError> {
		self.holder
			.wanted_blobs(space, &self.peer, asked, most)
			.map_err(SyncError::holder)
	}

	fn sends_blobs(&mut self, space: SpaceId) -> Result<bool, SyncError> {
		self.holder
			.sends_blobs(space, &self.peer)
			.map_err(SyncError::holder)
	}

	fn offers(&mut self, space: SpaceId) -> Result<Vec<Hash>, SyncError> {
		let Peer::Mailbox(mailbox) = self.peer else {
			return Ok(Vec::new());
		};
		self.holder
			.offers(space, mailbox)
			.map_err(SyncError::holder)
	}

	fn settled(&mut self, space: SpaceId, blobs: &[Hash]) -> Result<(), SyncError> {
		let Peer::Mailbox(mailbox) = self.peer else {
			return Ok(());
		};
		self.holder
			.settled(space, mailbox, blobs)
			.map_err(SyncError::holder)
	}

	fn blob(
		&mut self,
		space: SpaceId,
		sealed: &Hash,
	) -> Result<Option<(u64, BlobBytes<'_>)>, SyncError> {
		self.holder.blob(space, sealed).map_err(SyncError::holder)
	}

	fn blob_from(
		&mut self,
		space: SpaceId,
		sealed: &Hash,
		offset: u64,
	) -> Result<Option<(u64, BlobBytes<'_>)>, SyncError> {
		self.holder
			.blob_from(space, sealed, offset)
			.map_err(SyncError::holder)
	}

	fn part(&mut self, space: SpaceId, sealed: &Hash) -> Result<u64, SyncError> {
		self.holder.part(space, sealed).map_err(SyncError::holder)
	}

	fn takes_blobs(
		&mut self,
		space: SpaceId,
		offers: &[Offered],
	) -> Result<Vec<Option<u64>>, SyncError> {
		// Only replicas offer blobs to a replica.
		let Peer::Replica(peer) = &self.peer else {
			return Ok(vec![None; offers.len()]);
		};
		let offers: Vec<(Hash, u64)> = offers
			.iter()
			.map(|offer| (offer.sealed, offer.size.get()))
			.collect();
		self.holder
			.takes_blobs(space, peer, &offers)
			.map_err(SyncError::holder)
	}

	fn receive_blob_from(
		&mut self,
		space: SpaceId,
		offer: &Offered,
		offset: u64,
		bytes: &mut dyn Read,
	) -> Result<bool, SyncError> {
		self.holder
			.receive_blob_from(space, offer.sealed, (offer.size.get(), offset), bytes)
			.map_err(SyncError::holder)
	}

	fn challenges(&mut self, space: SpaceId) -> Result<Vec<Challenge>, SyncError> {
		// A mailbox is put no challenges in a sync: it proves by a request of its own.
		let Peer::Replica(peer) = &self.peer else {
			return Ok(Vec::new());
		};
		self.holder
			.challenges(space, peer)
			.map_err(SyncError::holder)
	}

	fn proved(
		&mut self,
		space: SpaceId,
		challenges: &[Challenge],
		answers: &[Option<[u8; 32]>],
	) -> Result<(), SyncError> {
		let Peer::Replica(peer) = &self.peer else {
			return Ok(());
		};
		self.holder
			.proved(space, peer, challenges, answers)
			.map_err(SyncError::holder)
	}

	fn prove(
		&mut self,
		space: SpaceId,
		challenges: &[Challenge],
	) -> Result<Vec<Option<[u8; 32]>>, SyncError> {
		let Peer::Replica(peer) = &self.peer else {
			return Ok(vec![None; challenges.len()]);
		};
		self.holder
			.prove(space, peer, challenges)
			.map_err(SyncError::holder)
	}

	fn finish_space(&mut self, space: SpaceId, blobs_follow: bool) -> Result<(), SyncError> {
		(self.holder)
			.finish_space(space, blobs_follow)
			.map_err(SyncError::holder)
	}

	fn pause(&mut self) -> Result<(), SyncError> {
		self.holder.pause().map_err(SyncError::holder)
	}
}
