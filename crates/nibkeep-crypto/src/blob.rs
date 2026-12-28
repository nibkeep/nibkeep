//! Sealed blobs: content encrypted in parts with a key of its own, so that a reader can start
//! anywhere, and purging can destroy the key. Suite 1 holds the content as it is, in chunks;
//! suite 2 holds it compressed, in blocks.

mod blocks;
mod frame;

use std::convert::Infallible;
use std::fmt;
use std::io::{self, Read, Seek, SeekFrom, Write};

use blocks::Blocks;
pub use blocks::{BlobBlocks, seal_compressed_blob};
use chacha20poly1305::aead::AeadInOut;
use chacha20poly1305::{ChaCha20Poly1305, KeyInit, Nonce, Tag};
pub use frame::{compress, decompress};
use nibkeep_base::{Hash, Hasher};
use rand_core::CryptoRng;
use zeroize::Zeroizing;

use crate::{CryptoError, Key};

/// The suite of sealed blobs that hold their content as it is.
const SUITE: u8 = 1;

/// The context of the key, derived from a blob key and a sealed blob's nonce, that
/// encrypts the chunks.
const CHUNKS_CONTEXT: &str = "nibkeep 2026-10 blob chunks";

/// How many bytes of content a chunk holds. The last chunk may hold fewer.
pub const BLOB_CHUNK_LEN: usize = 65_536;

/// [`BLOB_CHUNK_LEN`], for positions in a blob.
const CHUNK_LEN: u64 = BLOB_CHUNK_LEN as u64;

/// The length of the random nonce that follows the suite.
const NONCE_LEN: usize = 16;

/// The length of the suite and the nonce.
const HEADER_LEN: u64 = 1 + NONCE_LEN as u64;

/// The length of a chunk's tag.
const TAG_BYTES: usize = 16;

/// [`TAG_BYTES`], for positions in a blob.
const TAG_LEN: u64 = TAG_BYTES as u64;

/// The length of an encrypted chunk that is not the last: a whole chunk and its tag.
const SEALED_CHUNK_LEN: u64 = CHUNK_LEN + TAG_LEN;

/// What sealing tells about a blob.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SealedBlob {
	/// The hash of the content.
	pub content: Hash,
	/// The hash of the sealed blob.
	pub sealed: Hash,
	/// The length of the content, in bytes.
	pub len: u64,
}

/// Seals the content that `content` yields with a blob key, and writes the sealed blob to
/// `sealed`. Every sealed blob gets a random nonce, so no two are alike, even with the same
/// key and content. `docs/spec/crypto.md` describes the format.
///
/// # Errors
///
/// Returns the errors of reading the content and writing the sealed blob.
pub fn seal_blob(
	key: &Key,
	mut content: impl Read,
	mut sealed: impl Write,
	rng: &mut impl CryptoRng,
) -> io::Result<SealedBlob> {
	let mut nonce = [0; NONCE_LEN];
	rng.fill_bytes(&mut nonce);
	let cipher = cipher(CHUNKS_CONTEXT, key, &nonce);
	let mut content_hash = Hasher::new();
	let mut sealed_hash = Hasher::new();
	let mut write = |bytes: &[u8]| {
		sealed_hash.update(bytes);
		sealed.write_all(bytes)
	};
	write(&[SUITE])?;
	write(&nonce)?;
	let mut current = Zeroizing::new(vec![0; BLOB_CHUNK_LEN]);
	let mut next = Zeroizing::new(vec![0; BLOB_CHUNK_LEN]);
	let mut current_len = fill(&mut content, &mut current)?;
	let mut len = 0;
	for index in 0.. {
		// A chunk is the last one when nothing follows it, so that the last chunk is empty
		// only when the whole content is.
		let next_len = if current_len == BLOB_CHUNK_LEN {
			fill(&mut content, &mut next)?
		} else {
			0
		};
		let last = next_len == 0;
		let chunk = &mut current[..current_len];
		content_hash.update(chunk);
		let tag = encrypt(&cipher, &chunk_nonce(index, last), chunk)?;
		write(chunk)?;
		write(&tag)?;
		len += current_len as u64;
		if last {
			break;
		}
		std::mem::swap(&mut current, &mut next);
		current_len = next_len;
	}
	Ok(SealedBlob {
		content: content_hash.finalize(),
		sealed: sealed_hash.finalize(),
		len,
	})
}

/// Reads the content of a sealed blob, from any position.
///
/// A reader that reads the whole content in order, possibly reading some parts again,
/// checks the content hash as it reaches the end, and the read that reaches it fails if
/// the hash differs. A reader that reads only a part relies on the tags of the chunks or
/// blocks it reads. Damage, and a wrong key or content hash, are errors of the kind
/// [`io::ErrorKind::InvalidData`].
pub struct BlobReader<R> {
	sealed: R,
	parts: Parts,
	content: Hash,
	/// The length of the content.
	len: u64,
	/// The length of a part of the content that is not the last.
	part_len: u64,
	position: u64,
	/// Room for one part.
	buffer: Zeroizing<Vec<u8>>,
	/// The part read last: its index, and the length of its content, which is at the start
	/// of `buffer`.
	part: Option<(u64, usize)>,
	/// The hash of the content read in order from the start, and how much of it that is.
	hasher: Hasher,
	hashed: u64,
	/// Whether the content hash was checked.
	checked: bool,
}

/// The parts that a sealed blob holds its content in, by its suite.
enum Parts {
	/// The content as it is, in chunks.
	Chunks(Chunks),
	/// Compressed, in blocks.
	Blocks(Box<Blocks>),
}

impl<R: Read + Seek> BlobReader<R> {
	/// Prepares to read a sealed blob with its blob key and content hash. Checks the suite,
	/// the length of the sealed blob and, in a compressed one, the table of its blocks, but
	/// no chunk or block yet.
	///
	/// # Errors
	///
	/// Returns an error if the sealed blob cannot be read, or its suite, length or table is
	/// not that of a sealed blob.
	pub fn new(key: &Key, content: Hash, mut sealed: R) -> io::Result<Self> {
		let sealed_len = sealed.seek(SeekFrom::End(0))?;
		let mut suite = [0];
		let mut nonce = [0; NONCE_LEN];
		sealed.seek(SeekFrom::Start(0))?;
		read_exact(&mut sealed, &mut suite)?;
		read_exact(&mut sealed, &mut nonce)?;
		// Room for a part of the content, and for the tag of a chunk, decrypted in place.
		let (parts, len, part_len, room) = match suite {
			[SUITE] => {
				let chunks = Chunks::new(key, &nonce, sealed_len)?;
				let room = chunks.sealed_len.min(SEALED_CHUNK_LEN);
				let len = chunks.len();
				(Parts::Chunks(chunks), len, CHUNK_LEN, room)
			}
			[blocks::SUITE] => {
				let blocks = Blocks::open(key, &nonce, &mut sealed, sealed_len)?;
				let (len, part_len) = (blocks.len(), blocks.block_len());
				let parts = Parts::Blocks(Box::new(blocks));
				(parts, len, part_len, part_len.min(len))
			}
			_ => return Err(damaged()),
		};
		let room = usize::try_from(room).map_err(|_| damaged())?;
		Ok(Self {
			sealed,
			parts,
			content,
			len,
			part_len,
			position: 0,
			buffer: Zeroizing::new(vec![0; room]),
			part: None,
			hasher: Hasher::new(),
			hashed: 0,
			checked: false,
		})
	}

	/// The length of the content, in bytes.
	#[must_use]
	pub const fn len(&self) -> u64 {
		self.len
	}

	/// Whether the content is empty.
	#[must_use]
	pub const fn is_empty(&self) -> bool {
		self.len == 0
	}

	/// Reads a part into the buffer, unless it is there already, and returns the length of
	/// its content.
	fn load(&mut self, index: u64) -> io::Result<usize> {
		if let Some((loaded, len)) = self.part
			&& loaded == index
		{
			return Ok(len);
		}
		self.part = None;
		let len = match &mut self.parts {
			Parts::Chunks(chunks) => chunks.read(&mut self.sealed, index, &mut self.buffer)?,
			Parts::Blocks(blocks) => blocks.read(&mut self.sealed, index, &mut self.buffer)?,
		};
		self.part = Some((index, len));
		Ok(len)
	}

	/// Checks the content hash, once all of the content was read in order.
	fn check(&mut self) -> io::Result<()> {
		if self.checked {
			return Ok(());
		}
		if self.len == 0 && matches!(self.parts, Parts::Chunks(_)) {
			// No chunk was read, so the empty chunk's tag is checked here.
			self.load(0)?;
		}
		if self.hasher.finalize() != self.content {
			return Err(damaged());
		}
		self.checked = true;
		Ok(())
	}
}

impl<R: Read + Seek> Read for BlobReader<R> {
	fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
		if self.position >= self.len {
			if self.hashed == self.len {
				self.check()?;
			}
			return Ok(0);
		}
		let start = self.position;
		let part_len = self.load(start / self.part_len)?;
		let offset = usize::try_from(start % self.part_len).expect("below a part's length");
		let read = buffer.len().min(part_len - offset);
		buffer[..read].copy_from_slice(&self.buffer[offset..offset + read]);
		self.position += read as u64;
		// The hash covers the content read in order from the start, so it takes the part of
		// this read that lies beyond what it covers, if this read reaches that far.
		if start <= self.hashed && self.hashed < self.position {
			let new = usize::try_from(self.hashed - start).expect("below a part's length");
			self.hasher.update(&buffer[new..read]);
			self.hashed = self.position;
			if self.hashed == self.len {
				self.check()?;
			}
		}
		Ok(read)
	}
}

impl<R: Read + Seek> Seek for BlobReader<R> {
	fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
		let target = match position {
			SeekFrom::Start(offset) => Some(offset),
			SeekFrom::End(offset) => self.len.checked_add_signed(offset),
			SeekFrom::Current(offset) => self.position.checked_add_signed(offset),
		};
		self.position = target.ok_or_else(|| {
			io::Error::new(
				io::ErrorKind::InvalidInput,
				"cannot seek before the start of a blob",
			)
		})?;
		Ok(self.position)
	}
}

impl<R> fmt::Debug for BlobReader<R> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("BlobReader")
			.field("content", &self.content)
			.field("len", &self.len)
			.field("position", &self.position)
			.finish_non_exhaustive()
	}
}

/// The chunks of a sealed blob that holds its content as it is.
struct Chunks {
	cipher: ChaCha20Poly1305,
	/// How many there are.
	count: u64,
	/// Their length together, with their tags.
	sealed_len: u64,
}

impl Chunks {
	fn new(key: &Key, nonce: &[u8; NONCE_LEN], sealed_len: u64) -> io::Result<Self> {
		// The header, then whole chunks, then a last chunk that holds at least its tag,
		// and more unless it is the only one.
		let sealed_len = sealed_len.checked_sub(HEADER_LEN).ok_or_else(damaged)?;
		let count = sealed_len.div_ceil(SEALED_CHUNK_LEN);
		let last = sealed_len - count.saturating_sub(1) * SEALED_CHUNK_LEN;
		if count == 0 || last < TAG_LEN || (count > 1 && last == TAG_LEN) {
			return Err(damaged());
		}
		Ok(Self {
			cipher: cipher(CHUNKS_CONTEXT, key, nonce),
			count,
			sealed_len,
		})
	}

	/// The length of the content.
	const fn len(&self) -> u64 {
		self.sealed_len - self.count * TAG_LEN
	}

	/// Reads a chunk to the start of `buffer`, and returns the length of its content. Its tag
	/// follows it there.
	fn read<R: Read + Seek>(
		&self,
		sealed: &mut R,
		index: u64,
		buffer: &mut [u8],
	) -> io::Result<usize> {
		let start = index * SEALED_CHUNK_LEN;
		let len = SEALED_CHUNK_LEN.min(self.sealed_len - start);
		let chunk = &mut buffer[..usize::try_from(len).map_err(|_| damaged())?];
		sealed.seek(SeekFrom::Start(HEADER_LEN + start))?;
		read_exact(sealed, chunk)?;
		decrypt(
			&self.cipher,
			&chunk_nonce(index, index + 1 == self.count),
			chunk,
		)
	}
}

/// The cipher of a sealed blob: ChaCha20-Poly1305, under the key derived with the context of
/// its suite from the blob key followed by the nonce.
fn cipher(context: &str, key: &Key, nonce: &[u8; NONCE_LEN]) -> ChaCha20Poly1305 {
	let Ok(derived) = Key::fill_with(|bytes| {
		blake3::Hasher::new_derive_key(context)
			.update(key.expose_bytes())
			.update(nonce)
			.finalize_xof()
			.fill(bytes);
		Ok::<(), Infallible>(())
	});
	ChaCha20Poly1305::new(derived.expose_bytes().into())
}

/// Encrypts bytes in place, and returns their tag.
fn encrypt(cipher: &ChaCha20Poly1305, nonce: &Nonce, bytes: &mut [u8]) -> io::Result<Tag> {
	cipher
		.encrypt_inout_detached(nonce, &[], bytes.into())
		.map_err(|_| io::Error::other("a part of a blob is too long to encrypt"))
}

/// Decrypts in place bytes that their tag follows, and returns how many there are without it.
fn decrypt(cipher: &ChaCha20Poly1305, nonce: &Nonce, bytes: &mut [u8]) -> io::Result<usize> {
	let len = bytes.len().checked_sub(TAG_BYTES).ok_or_else(damaged)?;
	let (bytes, tag) = bytes.split_at_mut(len);
	let tag = Tag::try_from(&*tag).map_err(|_| damaged())?;
	cipher
		.decrypt_inout_detached(nonce, &[], bytes.into(), &tag)
		.map_err(|_| damaged())?;
	Ok(len)
}

/// The nonce of a chunk: its index as an 11-byte big-endian number, then whether it is the
/// last chunk. A block's is made as a chunk's that is not the last, and the table's as that of
/// a last one after them.
fn chunk_nonce(index: u64, last: bool) -> Nonce {
	let mut nonce = [0; 12];
	nonce[3..11].copy_from_slice(&index.to_be_bytes());
	nonce[11] = u8::from(last);
	Nonce::from(nonce)
}

/// Reads until `buffer` is full or the content ends. Returns how much was read.
fn fill(content: &mut impl Read, buffer: &mut [u8]) -> io::Result<usize> {
	let mut filled = 0;
	while filled < buffer.len() {
		match content.read(&mut buffer[filled..]) {
			Ok(0) => break,
			Ok(read) => filled += read,
			Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
			Err(error) => return Err(error),
		}
	}
	Ok(filled)
}

/// Fills `buffer` from a sealed blob, which is damaged if it ends before.
fn read_exact(sealed: &mut impl Read, buffer: &mut [u8]) -> io::Result<()> {
	sealed.read_exact(buffer).map_err(|error| {
		if error.kind() == io::ErrorKind::UnexpectedEof {
			damaged()
		} else {
			error
		}
	})
}

fn damaged() -> io::Error {
	io::Error::new(io::ErrorKind::InvalidData, CryptoError::Decryption)
}
