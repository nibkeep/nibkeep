//! `nibkeep/blob/1`: the sealed blobs of spaces, moved between two replicas apart from a
//! sync: the initiator offers the blobs that the responder asked for in the sync, and reads
//! those it lacks, each from where a transfer of it that stopped left off
//! ([Blobs](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/blob.md)).

use std::collections::BTreeSet;

use nibkeep_base::cbor::{FromCbor, ToCbor, Value};
use nibkeep_base::{Hash, SpaceId};
use nibkeep_crypto::{Ed25519Signature, ShortKey};

use crate::message::{
	bytes_message, end_message, kind_and_items, message, protocol, reason_of, wrong_form,
};
use crate::session::{HELLO, Incoming, end, hello_message, send_bytes};
use crate::{Counts, Holder, Reason, SpaceSynced, SyncError, Synced, Transport};

/// How many reads or offers of blobs one message carries at most.
pub const BLOBS_AT_ONCE: usize = 1024;

/// A read of a sealed blob: from byte `offset`, `len` bytes, or all to its end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BlobRead {
	pub(crate) sealed: Hash,
	pub(crate) offset: u64,
	pub(crate) len: Option<u64>,
}

/// A message of `nibkeep/blob/1`.
#[derive(Debug)]
pub(crate) enum BlobMessage {
	/// `[0, reason]`: the sender ends the connection.
	End(Reason),
	/// `[1, key, signature]`: who the sender is.
	Hello(Box<ShortKey>, Ed25519Signature),
	/// `[2, space, reads]`: the initiator reads these sealed blobs of the space.
	Read(SpaceId, Vec<BlobRead>),
	/// `[3, sealed hash, size]`: a blob of this whole size follows, its bytes in messages
	/// `[7, bytes]`; `[3, sealed hash, null]`, one that does not.
	Follows(Hash, Option<u64>),
	/// `[4, space]`: the end of the blobs that follow for one message of reads or offers.
	Ended(SpaceId),
	/// `[5, space, offers]`: the initiator offers these sealed blobs of the space, each with
	/// its size.
	Offer(SpaceId, Vec<(Hash, u64)>),
	/// `[6, space, offsets]`: for each offer, the offset from which the responder takes the
	/// blob, or null.
	Offsets(SpaceId, Vec<Option<u64>>),
	/// `[7, bytes]`: some of a blob's bytes.
	Bytes(Vec<u8>),
	/// `[8, space, kept]`: how many of the blobs that followed the responder kept whole.
	Kept(SpaceId, u64),
	/// `[9]`: the exchange is done.
	Done,
}

impl BlobMessage {
	pub(crate) fn encode(&self) -> Vec<u8> {
		match self {
			Self::End(reason) => end_message(*reason),
			Self::Hello(key, signature) => message(1, vec![key.to_cbor(), signature.to_cbor()]),
			Self::Read(space, reads) => message(
				2,
				vec![
					space.to_cbor(),
					Value::Array(
						reads
							.iter()
							.map(|read| {
								Value::Array(vec![
									read.sealed.to_cbor(),
									read.offset.to_cbor(),
									read.len.map_or(Value::Null, |len| len.to_cbor()),
								])
							})
							.collect(),
					),
				],
			),
			Self::Follows(sealed, size) => message(
				3,
				vec![
					sealed.to_cbor(),
					size.map_or(Value::Null, |size| size.to_cbor()),
				],
			),
			Self::Ended(space) => message(4, vec![space.to_cbor()]),
			Self::Offer(space, offers) => message(
				5,
				vec![
					space.to_cbor(),
					Value::Array(
						offers
							.iter()
							.map(|(sealed, size)| {
								Value::Array(vec![sealed.to_cbor(), size.to_cbor()])
							})
							.collect(),
					),
				],
			),
			Self::Offsets(space, offsets) => message(
				6,
				vec![
					space.to_cbor(),
					Value::Array(
						offsets
							.iter()
							.map(|offset| offset.map_or(Value::Null, |offset| offset.to_cbor()))
							.collect(),
					),
				],
			),
			Self::Bytes(bytes) => bytes_message(bytes),
			Self::Kept(space, kept) => message(8, vec![space.to_cbor(), kept.to_cbor()]),
			Self::Done => message(9, Vec::new()),
		}
	}

	pub(crate) fn decode(bytes: &[u8]) -> Result<Self, SyncError> {
		let (kind, mut items) = kind_and_items(bytes)?;
		// A blob's bytes, the most of what comes, are taken as they are, not copied.
		if kind == 7
			&& let [Value::Bytes(bytes)] = items.as_slice()
			&& !bytes.is_empty()
			&& let Some(Value::Bytes(bytes)) = items.pop()
		{
			return Ok(Self::Bytes(bytes));
		}
		let space = |value: &Value| SpaceId::from_cbor(value).map_err(protocol);
		let sealed = |value: &Value| Hash::from_cbor(value).map_err(protocol);
		let number = |value: &Value| u64::from_cbor(value).map_err(protocol);
		let maybe = |value: &Value| match value {
			Value::Null => Ok(None),
			value => number(value).map(Some),
		};
		let at_once = |count: usize| (1..=BLOBS_AT_ONCE).contains(&count);
		Ok(match (kind, items.as_slice()) {
			(0, [reason]) => Self::End(reason_of(reason)?),
			(1, [key, signature]) => Self::Hello(
				Box::new(ShortKey::from_cbor(key).map_err(protocol)?),
				Ed25519Signature::from_cbor(signature).map_err(protocol)?,
			),
			(2, [id, Value::Array(reads)]) if at_once(reads.len()) => Self::Read(
				space(id)?,
				reads
					.iter()
					.map(|read| match read {
						Value::Array(read) => match read.as_slice() {
							[hash, offset, len] => Ok(BlobRead {
								sealed: sealed(hash)?,
								offset: number(offset)?,
								len: maybe(len)?,
							}),
							_ => Err(wrong_form(2)),
						},
						_ => Err(wrong_form(2)),
					})
					.collect::<Result<Vec<_>, SyncError>>()?,
			),
			(3, [hash, size]) => Self::Follows(sealed(hash)?, maybe(size)?),
			(4, [id]) => Self::Ended(space(id)?),
			(5, [id, Value::Array(offers)]) if at_once(offers.len()) => Self::Offer(
				space(id)?,
				offers
					.iter()
					.map(|offer| match offer {
						Value::Array(offer) => match offer.as_slice() {
							[hash, size] => Ok((sealed(hash)?, number(size)?)),
							_ => Err(wrong_form(5)),
						},
						_ => Err(wrong_form(5)),
					})
					.collect::<Result<Vec<_>, SyncError>>()?,
			),
			(6, [id, Value::Array(offsets)]) if at_once(offsets.len()) => Self::Offsets(
				space(id)?,
				offsets
					.iter()
					.map(maybe)
					.collect::<Result<Vec<_>, SyncError>>()?,
			),
			(8, [id, kept]) => Self::Kept(space(id)?, number(kept)?),
			(9, []) => Self::Done,
			_ => return Err(wrong_form(kind)),
		})
	}

	/// Sends the message.
	pub(crate) fn send(&self, transport: &mut impl Transport) -> Result<(), SyncError> {
		Ok(transport.send(&self.encode())?)
	}

	/// Waits for the next message; one that ends the connection is an error.
	pub(crate) fn receive(transport: &mut impl Transport) -> Result<Self, SyncError> {
		match Self::decode(&transport.receive()?)? {
			Self::End(reason) => Err(SyncError::Ended(reason)),
			message => Ok(message),
		}
	}
}

/// Moves, as the side that connected with `nibkeep/blob/1`, the sealed blobs that `synced`,
/// a sync with the same replica that left them to this protocol ([`crate::initiate_apart`]),
/// left: for each space synced, in order, it offers those that the responder asked for there
/// and that this side holds, and sends those taken; then it reads those that it keeps and
/// lacks, each from the end of the part of it that it holds ([Blobs]).
///
/// [Blobs]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/blob.md
///
/// # Errors
///
/// Returns an error if the connection fails, the other side breaks the protocol, ends the
/// connection or is another replica than `synced`'s, or the data cannot be read or written.
/// What was received before, the parts of blobs included, is kept.
pub fn initiate_blobs<T: Transport, H: Holder>(
	transport: &mut T,
	holder: &mut H,
	synced: &Synced,
) -> Result<Synced, SyncError> {
	let result = initiate_with(transport, holder, synced);
	if let Err(error) = &result {
		end(transport, error);
	}
	result
}

/// Answers, as the side that was connected to with `nibkeep/blob/1`, the reads and offers of
/// the other replica, until it is done ([Blobs]).
///
/// [Blobs]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/blob.md
///
/// # Errors
///
/// As [`initiate_blobs`], or if the other side is no replica that this one syncs with.
pub fn respond_blobs<T: Transport, H: Holder>(
	transport: &mut T,
	holder: &mut H,
) -> Result<Synced, SyncError> {
	let result = respond_with(transport, holder);
	if let Err(error) = &result {
		end(transport, error);
	}
	result
}

/// Whether a sync that left the sealed blobs to `nibkeep/blob/1` left any to move: any that
/// the responder asked for that this side holds and gives it, or any that this side keeps
/// and lacks of those that the responder holds.
///
/// # Errors
///
/// Returns an error if the data cannot be read.
pub fn blobs_to_move<H: Holder>(holder: &mut H, synced: &Synced) -> Result<bool, SyncError> {
	let peer = &synced.peer;
	for (space, asked) in &synced.left {
		if holder
			.sends_blobs(*space, peer)
			.map_err(SyncError::holder)?
		{
			for sealed in asked {
				if holder
					.blob(*space, sealed)
					.map_err(SyncError::holder)?
					.is_some()
				{
					return Ok(true);
				}
			}
		}
	}
	for space in &synced.spaces {
		if !holder
			.wanted_blobs(space.space, peer, &BTreeSet::new(), 1)
			.map_err(SyncError::holder)?
			.is_empty()
		{
			return Ok(true);
		}
	}
	Ok(false)
}

/// Sends this side's hello, as a sync's without listings.
fn send_hello(transport: &mut impl Transport, holder: &impl Holder) -> Result<(), SyncError> {
	let signed = hello_message(
		&transport.binding(),
		&transport.own_endpoint(),
		&transport.peer_endpoint(),
	);
	BlobMessage::Hello(
		Box::new(holder.short_key()),
		holder.sign_ed25519(HELLO, &signed),
	)
	.send(transport)
}

/// Waits for the other side's hello, and returns its key if its signature checks.
fn receive_hello(transport: &mut impl Transport) -> Result<ShortKey, SyncError> {
	let BlobMessage::Hello(key, signature) = BlobMessage::receive(transport)? else {
		return Err(SyncError::protocol("expected a hello"));
	};
	let signed = hello_message(
		&transport.binding(),
		&transport.peer_endpoint(),
		&transport.own_endpoint(),
	);
	key.verify(HELLO, &signed, &signature)
		.map_err(|_| SyncError::protocol("a hello whose signature does not check"))?;
	Ok(*key)
}

/// The next message, once the holder has saved what it received, if the message has not
/// arrived yet.
fn next_message<T: Transport, H: Holder>(
	transport: &mut T,
	holder: &mut H,
) -> Result<BlobMessage, SyncError> {
	if !transport.has_message() {
		holder.pause().map_err(SyncError::holder)?;
	}
	BlobMessage::receive(transport)
}

fn initiate_with<T: Transport, H: Holder>(
	transport: &mut T,
	holder: &mut H,
	synced: &Synced,
) -> Result<Synced, SyncError> {
	send_hello(transport, holder)?;
	let peer = receive_hello(transport)?;
	if peer.id() != synced.peer.id() {
		return Err(SyncError::protocol(
			"another replica than the one synced with",
		));
	}
	let shared: BTreeSet<SpaceId> = holder
		.spaces_with(&peer)
		.map_err(SyncError::holder)?
		.into_iter()
		.collect();
	if shared.is_empty() {
		return Err(SyncError::NotAReplica);
	}
	let mut spaces = Vec::new();
	for space in synced
		.spaces
		.iter()
		.map(|synced| synced.space)
		.filter(|space| shared.contains(space))
	{
		let asked = synced
			.left
			.iter()
			.find(|(of, _)| *of == space)
			.map_or(&[][..], |(_, asked)| asked.as_slice());
		let mut moved = SpaceSynced {
			space,
			sent: Counts::default(),
			received: Counts::default(),
		};
		offer(transport, holder, (space, &peer), asked, &mut moved.sent)?;
		read(transport, holder, (space, &peer), &mut moved.received)?;
		if !moved.received.is_empty() {
			holder.finish_space(space).map_err(SyncError::holder)?;
		}
		spaces.push(moved);
	}
	BlobMessage::Done.send(transport)?;
	match BlobMessage::receive(transport)? {
		BlobMessage::Done => Ok(Synced {
			peer,
			spaces,
			left: Vec::new(),
		}),
		_ => Err(SyncError::protocol("expected the end")),
	}
}

/// Offers the responder the sealed blobs of a space that it asked for, those that this side
/// holds and gives it, and sends those that it takes, from the offsets that it names.
fn offer<T: Transport, H: Holder>(
	transport: &mut T,
	holder: &mut H,
	(space, peer): (SpaceId, &ShortKey),
	asked: &[Hash],
	sent: &mut Counts,
) -> Result<(), SyncError> {
	if asked.is_empty() || !holder.sends_blobs(space, peer).map_err(SyncError::holder)? {
		return Ok(());
	}
	let mut seen = BTreeSet::new();
	let mut offers = Vec::new();
	for sealed in asked {
		if seen.insert(*sealed)
			&& let Some((size, _)) = holder.blob(space, sealed).map_err(SyncError::holder)?
		{
			offers.push((*sealed, size));
		}
	}
	for chunk in offers.chunks(BLOBS_AT_ONCE) {
		holder.pause().map_err(SyncError::holder)?;
		BlobMessage::Offer(space, chunk.to_vec()).send(transport)?;
		let BlobMessage::Offsets(of, offsets) = BlobMessage::receive(transport)? else {
			return Err(SyncError::protocol(
				"expected the offsets of the blobs offered",
			));
		};
		if of != space || offsets.len() != chunk.len() {
			return Err(SyncError::protocol("offsets out of turn"));
		}
		let (mut taken, mut bytes) = (0_u64, 0_u64);
		for (&(sealed, size), offset) in chunk.iter().zip(offsets) {
			let Some(offset) = offset else {
				continue;
			};
			if offset > size {
				return Err(SyncError::protocol("an offset past a blob's end"));
			}
			taken += 1;
			match holder
				.blob_from(space, &sealed, offset)
				.map_err(SyncError::holder)?
			{
				Some((found, mut reader)) if found == size => {
					BlobMessage::Follows(sealed, Some(size)).send(transport)?;
					send_bytes(transport, &mut reader, size - offset)?;
					bytes += size - offset;
				}
				// One that went since it was offered.
				_ => BlobMessage::Follows(sealed, None).send(transport)?,
			}
		}
		BlobMessage::Ended(space).send(transport)?;
		let BlobMessage::Kept(of, kept) = next_message(transport, holder)? else {
			return Err(SyncError::protocol("expected how many blobs were kept"));
		};
		if of != space || kept > taken {
			return Err(SyncError::protocol("blobs kept out of turn"));
		}
		sent.blobs += usize::try_from(kept).unwrap_or(usize::MAX);
		sent.blob_bytes += bytes;
	}
	Ok(())
}

/// Reads the sealed blobs of a space that this side keeps and lacks, of those that the
/// responder holds, each from the end of the part of it that this side holds.
fn read<T: Transport, H: Holder>(
	transport: &mut T,
	holder: &mut H,
	(space, peer): (SpaceId, &ShortKey),
	received: &mut Counts,
) -> Result<(), SyncError> {
	let mut asked = BTreeSet::new();
	loop {
		holder.pause().map_err(SyncError::holder)?;
		let wanted = holder
			.wanted_blobs(space, peer, &asked, BLOBS_AT_ONCE)
			.map_err(SyncError::holder)?;
		if wanted.is_empty() {
			return Ok(());
		}
		let more = wanted.len() >= BLOBS_AT_ONCE;
		let mut reads = Vec::with_capacity(wanted.len());
		for sealed in wanted.into_iter().take(BLOBS_AT_ONCE) {
			asked.insert(sealed);
			reads.push(BlobRead {
				sealed,
				offset: holder.part(space, &sealed).map_err(SyncError::holder)?,
				len: None,
			});
		}
		BlobMessage::Read(space, reads.clone()).send(transport)?;
		for read in &reads {
			let BlobMessage::Follows(sealed, size) = next_message(transport, holder)? else {
				return Err(SyncError::protocol("expected a blob read"));
			};
			if sealed != read.sealed {
				return Err(SyncError::protocol("a blob out of turn"));
			}
			let Some(size) = size else {
				continue;
			};
			let coming = size.saturating_sub(read.offset);
			let mut incoming = Incoming::new(transport, coming);
			let whole = holder.receive_blob_from(space, sealed, (size, read.offset), &mut incoming);
			incoming.finish()?;
			if whole.map_err(SyncError::holder)? {
				received.blobs += 1;
				received.blob_bytes += coming;
			}
		}
		let BlobMessage::Ended(of) = next_message(transport, holder)? else {
			return Err(SyncError::protocol("expected the end of the blobs read"));
		};
		if of != space {
			return Err(SyncError::protocol("the end of blobs of another space"));
		}
		if !more {
			return Ok(());
		}
	}
}

fn respond_with<T: Transport, H: Holder>(
	transport: &mut T,
	holder: &mut H,
) -> Result<Synced, SyncError> {
	let peer = receive_hello(transport)?;
	let shared: BTreeSet<SpaceId> = holder
		.spaces_with(&peer)
		.map_err(SyncError::holder)?
		.into_iter()
		.collect();
	// A peer that is no replica learns nothing, not even who this replica is.
	if shared.is_empty() {
		return Err(SyncError::NotAReplica);
	}
	send_hello(transport, holder)?;
	let mut spaces: Vec<SpaceSynced> = Vec::new();
	loop {
		match next_message(transport, holder)? {
			BlobMessage::Read(space, reads) => {
				// Only to a replica of the space that the space did not end.
				let gives = shared.contains(&space)
					&& holder
						.sends_blobs(space, &peer)
						.map_err(SyncError::holder)?;
				let sent = &mut of_space(&mut spaces, space).sent;
				for read in reads {
					answer_read(transport, holder, (space, gives), read, sent)?;
				}
				BlobMessage::Ended(space).send(transport)?;
			}
			BlobMessage::Offer(space, offers) => {
				let received = &mut of_space(&mut spaces, space).received;
				take_offers(
					transport,
					holder,
					(space, &peer, &shared),
					&offers,
					received,
				)?;
			}
			BlobMessage::Done => {
				for synced in &spaces {
					if !synced.received.is_empty() {
						holder
							.finish_space(synced.space)
							.map_err(SyncError::holder)?;
					}
				}
				BlobMessage::Done.send(transport)?;
				return Ok(Synced {
					peer,
					spaces,
					left: Vec::new(),
				});
			}
			_ => return Err(SyncError::protocol("a message out of turn")),
		}
	}
}

/// What went each way of a space, as the responder counts it, in the order the spaces came.
fn of_space(spaces: &mut Vec<SpaceSynced>, space: SpaceId) -> &mut SpaceSynced {
	let at = spaces
		.iter()
		.position(|synced| synced.space == space)
		.unwrap_or_else(|| {
			spaces.push(SpaceSynced {
				space,
				sent: Counts::default(),
				received: Counts::default(),
			});
			spaces.len() - 1
		});
	&mut spaces[at]
}

/// Answers a read of a sealed blob: its size and the bytes asked for, if this side gives it.
fn answer_read<T: Transport, H: Holder>(
	transport: &mut T,
	holder: &mut H,
	(space, gives): (SpaceId, bool),
	read: BlobRead,
	sent: &mut Counts,
) -> Result<(), SyncError> {
	let found = if gives {
		holder
			.blob_from(space, &read.sealed, read.offset)
			.map_err(SyncError::holder)?
	} else {
		None
	};
	let Some((size, mut reader)) = found else {
		return BlobMessage::Follows(read.sealed, None).send(transport);
	};
	BlobMessage::Follows(read.sealed, Some(size)).send(transport)?;
	let count = size
		.saturating_sub(read.offset)
		.min(read.len.unwrap_or(u64::MAX));
	send_bytes(transport, &mut reader, count)?;
	sent.blobs += 1;
	sent.blob_bytes += count;
	Ok(())
}

/// Answers offers of sealed blobs of a space with the offsets from which this side takes
/// them, then takes those that follow, and says how many it kept.
fn take_offers<T: Transport, H: Holder>(
	transport: &mut T,
	holder: &mut H,
	(space, peer, shared): (SpaceId, &ShortKey, &BTreeSet<SpaceId>),
	offers: &[(Hash, u64)],
	received: &mut Counts,
) -> Result<(), SyncError> {
	let mut offsets = if shared.contains(&space) {
		holder
			.takes_blobs(space, peer, offers)
			.map_err(SyncError::holder)?
	} else {
		Vec::new()
	};
	offsets.resize(offers.len(), None);
	for (offset, (_, size)) in offsets.iter_mut().zip(offers) {
		if offset.is_some_and(|offset| offset > *size) {
			*offset = None;
		}
	}
	BlobMessage::Offsets(space, offsets.clone()).send(transport)?;
	let mut kept = 0_u64;
	for (&(sealed, size), offset) in offers.iter().zip(offsets) {
		let Some(offset) = offset else {
			continue;
		};
		let BlobMessage::Follows(came, came_size) = next_message(transport, holder)? else {
			return Err(SyncError::protocol("expected a blob offered"));
		};
		if came != sealed {
			return Err(SyncError::protocol("a blob out of turn"));
		}
		let Some(came_size) = came_size else {
			continue;
		};
		if came_size != size {
			return Err(SyncError::protocol("a blob of another size than offered"));
		}
		let coming = size - offset;
		let mut incoming = Incoming::new(transport, coming);
		let whole = holder.receive_blob_from(space, sealed, (size, offset), &mut incoming);
		incoming.finish()?;
		if whole.map_err(SyncError::holder)? {
			kept += 1;
			received.blobs += 1;
			received.blob_bytes += coming;
		}
	}
	let BlobMessage::Ended(of) = next_message(transport, holder)? else {
		return Err(SyncError::protocol("expected the end of the blobs offered"));
	};
	if of != space {
		return Err(SyncError::protocol("the end of blobs of another space"));
	}
	BlobMessage::Kept(space, kept).send(transport)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn reads_and_offers_are_from_one_to_a_thousand_and_twenty_four() {
		let space = SpaceId::from_bytes([1; 16]);
		let read = BlobRead {
			sealed: Hash::of(b"sealed"),
			offset: 3,
			len: None,
		};
		for count in [1, BLOBS_AT_ONCE] {
			let reads = BlobMessage::Read(space, vec![read; count]).encode();
			assert!(BlobMessage::decode(&reads).is_ok());
			let offers = BlobMessage::Offer(space, vec![(read.sealed, 7); count]).encode();
			assert!(BlobMessage::decode(&offers).is_ok());
		}
		for count in [0, BLOBS_AT_ONCE + 1] {
			let reads = BlobMessage::Read(space, vec![read; count]).encode();
			assert!(BlobMessage::decode(&reads).is_err());
			let offers = BlobMessage::Offer(space, vec![(read.sealed, 7); count]).encode();
			assert!(BlobMessage::decode(&offers).is_err());
			let offsets = BlobMessage::Offsets(space, vec![None; count]).encode();
			assert!(BlobMessage::decode(&offsets).is_err());
		}
	}

	#[test]
	fn a_message_of_no_bytes_breaks_the_protocol() {
		assert!(BlobMessage::decode(&BlobMessage::Bytes(Vec::new()).encode()).is_err());
		assert!(BlobMessage::decode(&BlobMessage::Bytes(vec![1]).encode()).is_ok());
	}

	#[test]
	fn a_blob_hello_is_a_sync_hello_without_listings() {
		let signing = nibkeep_crypto::SigningKey::from_bytes(&[6; 32]);
		let signature = signing.sign_ed25519("sample", b"hello");
		let blob = BlobMessage::Hello(Box::new(signing.short_key()), signature).encode();
		let sync = crate::message::SyncMessage::Hello(
			Box::new(signing.short_key()),
			signing.sign_ed25519("sample", b"hello"),
			Vec::new(),
		)
		.encode();
		assert_eq!(blob, sync);
	}
}
