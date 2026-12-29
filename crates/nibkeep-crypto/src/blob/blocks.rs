//! The compressed form of a sealed blob, suite 2: content in blocks, each stored as a
//! Zstandard frame of it if that is shorter, and a table of their lengths at the end.

use std::io::{self, Read, Seek, SeekFrom, Write};

use chacha20poly1305::ChaCha20Poly1305;
use nibkeep_base::Hasher;
use rand_core::CryptoRng;
use zeroize::Zeroizing;
use zstd::bulk::{Compressor, Decompressor};
use zstd::zstd_safe::{compress_bound, find_frame_compressed_size};

use super::{
	HEADER_LEN, NONCE_LEN, SealedBlob, TAG_BYTES, TAG_LEN, chunk_nonce, cipher, damaged, decrypt,
	encrypt, fill, read_exact, seal_blob,
};
use crate::Key;

/// The suite of compressed blobs.
pub(super) const SUITE: u8 = 2;

/// The context of the key, derived from a blob key and a sealed blob's nonce, that encrypts
/// the blocks and the table.
const CONTEXT: &str = "nibkeep 2026-12 compressed blob";

/// The lengths a block may have, as powers of two.
const LOG2: std::ops::RangeInclusive<u8> = 16..=22;

/// What the table starts with: the content's length, and that of its blocks.
const TABLE_START: usize = 9;

/// The length of a block's entry in the table: the length it is stored in.
const ENTRY: usize = 3;

/// The length of the encrypted table's length, which ends the sealed blob.
const TABLE_LEN: u64 = 4;

/// The most bytes that an encrypted table takes, as a reader makes room for it before it can
/// check it: that of a content of 5.8 TB in blocks of 64 KiB.
const MOST_TABLE: u64 = 256 << 20;

/// How many blocks go from one position that a reader keeps to the next. It finds the blocks
/// between them from the table.
const MARKED: usize = 256;

/// How hard blocks are compressed. A higher level takes several times as long, for little.
pub(super) const LEVEL: i32 = 3;

/// How many blocks are tried, one after another, before most are taken to get no shorter.
const TRIES: u64 = 16;

/// One block in how many is still tried after that, until one gets shorter.
const TRIED: u64 = 16;

/// How much of a content that gets no shorter is held, to seal it as it is if that is all.
const HELD: usize = 1 << 20;

/// What a Zstandard frame starts with.
pub(super) const FRAME: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];

/// The blocks that a compressed blob holds its content in, each of which is read whole.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlobBlocks {
	/// Blocks of 64 KiB, for a content of which a part may be read.
	Contents,
	/// Blocks of 1 MiB, for a pack, which gets shorter the more of it is compressed together.
	Packs,
}

impl BlobBlocks {
	/// The length of a block of content, in bytes. The last one may be shorter.
	#[must_use]
	pub const fn block_len(self) -> usize {
		1 << self.log2()
	}

	/// The length of a block, as a power of two.
	const fn log2(self) -> u8 {
		match self {
			Self::Contents => 16,
			Self::Packs => 20,
		}
	}
}

/// Seals the content that `content` yields with a blob key, compressed, and writes the sealed
/// blob to `sealed`. A content none of whose first blocks gets shorter is sealed as
/// [`seal_blob`] does if they are all of it. How much shorter the others get shows in the sealed
/// blob's length, so this is not for secret contents.
/// `docs/spec/crypto.md` describes the format.
///
/// # Errors
///
/// Returns the errors of reading the content and writing the sealed blob.
pub fn seal_compressed_blob(
	key: &Key,
	blocks: BlobBlocks,
	mut content: impl Read,
	sealed: impl Write,
	rng: &mut impl CryptoRng,
) -> io::Result<SealedBlob> {
	let mut shortener = Shortener::new(blocks)?;
	let mut block = Zeroizing::new(vec![0; blocks.block_len()]);
	// The blocks read before one got shorter, which are all stored as they are.
	let mut held = Zeroizing::new(Vec::new());
	let mut writer = loop {
		let len = fill(&mut content, &mut block)?;
		let block = &block[..len];
		if block.is_empty() {
			return seal_blob(key, &held[..], sealed, rng);
		}
		let frame = shortener.frame(block)?;
		if frame.is_none() && held.len() < HELD {
			if held.is_empty() {
				// At once, so that no copy is left behind as it grows; a block that is not
				// whole is all there is.
				let whole = block.len() == blocks.block_len();
				held.reserve_exact(if whole { HELD } else { block.len() });
			}
			held.extend_from_slice(block);
			continue;
		}
		let mut writer = Writer::begin(key, blocks, sealed, rng)?;
		for block in held.chunks(blocks.block_len()) {
			writer.add(block, None)?;
		}
		writer.add(block, frame)?;
		break writer;
	};
	drop(held);
	loop {
		let len = fill(&mut content, &mut block)?;
		let block = &block[..len];
		if block.is_empty() {
			return writer.end();
		}
		writer.add(block, shortener.frame(block)?)?;
	}
}

/// Makes frames of blocks, where that saves enough.
struct Shortener {
	compressor: Compressor<'static>,
	frame: Zeroizing<Vec<u8>>,
	/// How many blocks were asked for.
	blocks: u64,
	/// How many of the last ones got no shorter, or were not tried.
	whole: u64,
}

impl Shortener {
	fn new(blocks: BlobBlocks) -> io::Result<Self> {
		Ok(Self {
			compressor: Compressor::new(LEVEL)?,
			frame: Zeroizing::new(Vec::with_capacity(compress_bound(blocks.block_len()))),
			blocks: 0,
			whole: 0,
		})
	}

	/// A frame of the next block, if it saves at least a twentieth of it. After blocks that
	/// got no shorter, as a photo's or a video's, only some are tried.
	fn frame(&mut self, block: &[u8]) -> io::Result<Option<&[u8]>> {
		let tried = self.whole < TRIES || self.blocks.is_multiple_of(TRIED);
		self.blocks += 1;
		if tried {
			self.compressor
				.compress_to_buffer(block, &mut *self.frame)?;
			if self.frame.len() <= block.len() - block.len().div_ceil(20) {
				self.whole = 0;
				return Ok(Some(&self.frame));
			}
		}
		self.whole += 1;
		Ok(None)
	}
}

/// Writes a compressed blob, block by block.
struct Writer<W> {
	sealed: W,
	cipher: ChaCha20Poly1305,
	content_hash: Hasher,
	sealed_hash: Hasher,
	len: u64,
	blocks: u64,
	/// The table, but for the content's length, known at the end.
	table: Vec<u8>,
	/// Room to encrypt a block.
	stored: Zeroizing<Vec<u8>>,
}

impl<W: Write> Writer<W> {
	fn begin(
		key: &Key,
		blocks: BlobBlocks,
		sealed: W,
		rng: &mut impl CryptoRng,
	) -> io::Result<Self> {
		let mut nonce = [0; NONCE_LEN];
		rng.fill_bytes(&mut nonce);
		let mut table = vec![0; TABLE_START];
		table[TABLE_START - 1] = blocks.log2();
		let mut writer = Self {
			sealed,
			cipher: cipher(CONTEXT, key, &nonce),
			content_hash: Hasher::new(),
			sealed_hash: Hasher::new(),
			len: 0,
			blocks: 0,
			table,
			stored: Zeroizing::new(Vec::with_capacity(blocks.block_len())),
		};
		writer.write(&[SUITE])?;
		writer.write(&nonce)?;
		Ok(writer)
	}

	fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
		self.sealed_hash.update(bytes);
		self.sealed.write_all(bytes)
	}

	/// Adds the next block of the content, stored as `frame` if there is one.
	fn add(&mut self, block: &[u8], frame: Option<&[u8]>) -> io::Result<()> {
		self.content_hash.update(block);
		self.len += block.len() as u64;
		let mut stored = std::mem::take(&mut self.stored);
		stored.clear();
		stored.extend_from_slice(frame.unwrap_or(block));
		let len = u32::try_from(stored.len()).map_err(|_| too_long())?;
		if (self.table.len() + ENTRY) as u64 + TAG_LEN > MOST_TABLE {
			return Err(too_long());
		}
		self.table
			.extend_from_slice(&len.to_be_bytes()[4 - ENTRY..]);
		let tag = encrypt(&self.cipher, &chunk_nonce(self.blocks, false), &mut stored)?;
		self.blocks += 1;
		self.write(&stored)?;
		self.stored = stored;
		self.write(&tag)
	}

	/// Writes the table and its length.
	fn end(mut self) -> io::Result<SealedBlob> {
		let mut table = std::mem::take(&mut self.table);
		table[..TABLE_START - 1].copy_from_slice(&self.len.to_be_bytes());
		let tag = encrypt(&self.cipher, &chunk_nonce(self.blocks, true), &mut table)?;
		let len = u32::try_from(table.len() + tag.len()).map_err(|_| too_long())?;
		self.write(&table)?;
		self.write(&tag)?;
		self.write(&len.to_be_bytes())?;
		Ok(SealedBlob {
			content: self.content_hash.finalize(),
			sealed: self.sealed_hash.finalize(),
			len: self.len,
		})
	}
}

/// The blocks of a compressed blob that is read.
pub(super) struct Blocks {
	cipher: ChaCha20Poly1305,
	/// The length of the content.
	len: u64,
	/// The length of a block of it that is not the last.
	block_len: u64,
	/// The length each block is stored in, [`ENTRY`] bytes for each.
	stored_lens: Vec<u8>,
	/// Where every [`MARKED`]th block starts in the sealed blob.
	marks: Vec<u64>,
	/// Room for a stored block and its tag.
	stored: Zeroizing<Vec<u8>>,
	/// Made once a block needs it.
	decompressor: Option<Decompressor<'static>>,
}

impl Blocks {
	/// Reads and checks the table of a sealed blob of `sealed_len` bytes.
	pub(super) fn open<R: Read + Seek>(
		key: &Key,
		nonce: &[u8; NONCE_LEN],
		sealed: &mut R,
		sealed_len: u64,
	) -> io::Result<Self> {
		let end = sealed_len.checked_sub(TABLE_LEN).ok_or_else(damaged)?;
		sealed.seek(SeekFrom::Start(end))?;
		let mut table_len = [0; 4];
		read_exact(sealed, &mut table_len)?;
		let table_len = u64::from(u32::from_be_bytes(table_len));
		if table_len > MOST_TABLE {
			return Err(damaged());
		}
		let entries = table_len
			.checked_sub(TABLE_START as u64 + TAG_LEN)
			.filter(|entries| entries.is_multiple_of(ENTRY as u64))
			.ok_or_else(damaged)?;
		let count = entries / ENTRY as u64;
		// Each block takes at least a byte and its tag, so a table that claims more blocks
		// than the blob has room for takes no memory.
		let start = end.checked_sub(table_len).ok_or_else(damaged)?;
		if start < HEADER_LEN + count * (1 + TAG_LEN) {
			return Err(damaged());
		}
		let cipher = cipher(CONTEXT, key, nonce);
		let mut table = vec![0; usize::try_from(table_len).map_err(|_| damaged())?];
		sealed.seek(SeekFrom::Start(start))?;
		read_exact(sealed, &mut table)?;
		let opened = decrypt(&cipher, &chunk_nonce(count, true), &mut table)?;
		table.truncate(opened);

		let stored_lens = table.split_off(TABLE_START);
		let (len, log2) = table.split_at(TABLE_START - 1);
		let len = u64::from_be_bytes(len.try_into().map_err(|_| damaged())?);
		let block_len = match log2 {
			[log2] if LOG2.contains(log2) => 1_u64 << log2,
			_ => return Err(damaged()),
		};
		if len.div_ceil(block_len) != count {
			return Err(damaged());
		}
		let mut blocks = Self {
			cipher,
			len,
			block_len,
			stored_lens,
			marks: Vec::new(),
			stored: Zeroizing::new(Vec::new()),
			decompressor: None,
		};
		let mut at = HEADER_LEN;
		for index in 0..count {
			if index.is_multiple_of(MARKED as u64) {
				blocks.marks.push(at);
			}
			let stored = blocks.stored_len(index)?;
			if stored == 0 || stored > blocks.content_len(index) {
				return Err(damaged());
			}
			at += stored + TAG_LEN;
		}
		if at != start {
			return Err(damaged());
		}
		Ok(blocks)
	}

	/// The length of the content.
	pub(super) const fn len(&self) -> u64 {
		self.len
	}

	/// The length of a block of the content that is not the last.
	pub(super) const fn block_len(&self) -> u64 {
		self.block_len
	}

	/// How much of the content a block holds.
	fn content_len(&self, index: u64) -> u64 {
		self.block_len.min(self.len - index * self.block_len)
	}

	/// The length that a block is stored in, without its tag.
	fn stored_len(&self, index: u64) -> io::Result<u64> {
		let at = usize::try_from(index).map_err(|_| damaged())? * ENTRY;
		let entry = self.stored_lens.get(at..at + ENTRY).ok_or_else(damaged)?;
		Ok(entry
			.iter()
			.fold(0, |len, byte| len << 8 | u64::from(*byte)))
	}

	/// Where a block starts in the sealed blob.
	fn start(&self, index: u64) -> io::Result<u64> {
		let marked = MARKED as u64;
		let mark = usize::try_from(index / marked).map_err(|_| damaged())?;
		let mut at = *self.marks.get(mark).ok_or_else(damaged)?;
		for before in index - index % marked..index {
			at += self.stored_len(before)? + TAG_LEN;
		}
		Ok(at)
	}

	/// Reads a block into `content`, and returns how much of it the block filled.
	pub(super) fn read<R: Read + Seek>(
		&mut self,
		sealed: &mut R,
		index: u64,
		content: &mut [u8],
	) -> io::Result<usize> {
		let len = usize::try_from(self.content_len(index)).map_err(|_| damaged())?;
		let content = content.get_mut(..len).ok_or_else(damaged)?;
		let stored_len = usize::try_from(self.stored_len(index)?).map_err(|_| damaged())?;
		sealed.seek(SeekFrom::Start(self.start(index)?))?;
		if self.stored.len() < stored_len + TAG_BYTES {
			self.stored = Zeroizing::new(vec![0; stored_len + TAG_BYTES]);
		}
		let stored = &mut self.stored[..stored_len + TAG_BYTES];
		read_exact(sealed, stored)?;
		let opened = decrypt(&self.cipher, &chunk_nonce(index, false), stored)?;
		let stored = &stored[..opened];
		if stored.len() == len {
			content.copy_from_slice(stored);
			return Ok(len);
		}
		// One frame and nothing else, as Zstandard would read several, or pass over some.
		if !stored.starts_with(&FRAME) || find_frame_compressed_size(stored) != Ok(stored.len()) {
			return Err(damaged());
		}
		let decompressor = match &mut self.decompressor {
			Some(decompressor) => decompressor,
			none => none.insert(Decompressor::new()?),
		};
		// Whatever the frame says, it is given no more room than the block's length.
		match decompressor.decompress_to_buffer(stored, content) {
			Ok(read) if read == len => Ok(len),
			_ => Err(damaged()),
		}
	}
}

fn too_long() -> io::Error {
	io::Error::other("a content is too long to seal")
}
