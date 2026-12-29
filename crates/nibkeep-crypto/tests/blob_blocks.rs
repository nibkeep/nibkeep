//! Compressed blobs: content sealed in blocks, each stored as a Zstandard frame if that is
//! shorter, with a table of their lengths at the end.

use std::io::{Cursor, ErrorKind, Read, Seek, SeekFrom};

use crate::common::{FixedBytes, hex, rng};
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use nibkeep_base::Hash;
use nibkeep_crypto::{BlobBlocks, BlobReader, Key, seal_compressed_blob};

/// The length of a block of a file's content.
const BLOCK: usize = 65_536;

/// The length of the suite and the nonce.
const HEADER_LEN: usize = 17;

/// The sealed blob of 100 letters `a` under the blob key whose bytes are 0, 1, …, 31, with the
/// nonce whose bytes are 32, 33, …, 47, as published in the specification.
const SEALED_LETTERS: &str = "
	02202122232425262728292a2b2c2d2e2fa45e61074f53b148374b4c723f8363
	90854afb09dae6b6e213c94ea1016c4d632026d00b776b857caf75807fa1253d
	f3ae597fad3396fd6deb69a50ca30000001c";

fn key() -> Key {
	Key::from_bytes(blob_key())
}

fn blob_key() -> [u8; 32] {
	std::array::from_fn(|index| u8::try_from(index).expect("small"))
}

fn nonce() -> [u8; 16] {
	std::array::from_fn(|index| u8::try_from(32 + index).expect("small"))
}

/// Text, which gets shorter.
fn text(len: usize) -> Vec<u8> {
	let lines = (0..).flat_map(|line: u32| format!("line {line} of a text\n").into_bytes());
	lines.take(len).collect()
}

/// Bytes that do not get shorter, as a photo's.
fn noise(len: usize) -> Vec<u8> {
	let mut bytes = vec![0; len];
	blake3::Hasher::new()
		.update(b"noise")
		.finalize_xof()
		.fill(&mut bytes);
	bytes
}

fn seal(blocks: BlobBlocks, content: &[u8]) -> Vec<u8> {
	let mut sealed = Vec::new();
	let mut nonces = FixedBytes::new(nonce().to_vec());
	let blob = seal_compressed_blob(&key(), blocks, content, &mut sealed, &mut nonces);
	let blob = blob.expect("seals");
	assert_eq!(blob.content, Hash::of(content));
	assert_eq!(blob.sealed, Hash::of(&sealed));
	assert_eq!(blob.len, u64::try_from(content.len()).expect("fits"));
	sealed
}

fn read_all(content: Hash, sealed: &[u8]) -> std::io::Result<Vec<u8>> {
	let mut read = Vec::new();
	BlobReader::new(&key(), content, Cursor::new(sealed))?.read_to_end(&mut read)?;
	Ok(read)
}

/// The cipher and nonces of section 6 of the cryptography specification.
struct Format(ChaCha20Poly1305);

impl Format {
	fn new() -> Self {
		let key = blake3::Hasher::new_derive_key("nibkeep 2026-12 compressed blob")
			.update(&blob_key())
			.update(&nonce())
			.finalize();
		Self(ChaCha20Poly1305::new(key.as_bytes().into()))
	}

	fn nonce(number: usize, table: bool) -> Nonce {
		let mut nonce = [0; 12];
		nonce[3..11].copy_from_slice(&u64::try_from(number).expect("fits").to_be_bytes());
		nonce[11] = u8::from(table);
		Nonce::from(nonce)
	}

	fn encrypt(&self, number: usize, table: bool, bytes: &[u8]) -> Vec<u8> {
		let nonce = Self::nonce(number, table);
		self.0.encrypt(&nonce, bytes).expect("encrypts")
	}

	/// A sealed blob of stored blocks, whose table says what `table` holds.
	fn sealed(&self, stored: &[Vec<u8>], table: &[u8]) -> Vec<u8> {
		let mut sealed = vec![2];
		sealed.extend(nonce());
		for (index, block) in stored.iter().enumerate() {
			sealed.extend(self.encrypt(index, false, block));
		}
		let table = self.encrypt(stored.len(), true, table);
		sealed.extend(&table);
		sealed.extend(u32::try_from(table.len()).expect("fits").to_be_bytes());
		sealed
	}

	/// The stored blocks of a sealed blob, with the length and the block's length that its
	/// table gives.
	fn open(&self, sealed: &[u8]) -> (u64, u8, Vec<Vec<u8>>) {
		assert_eq!(sealed[0], 2, "suite 2");
		let end = sealed.len() - 4;
		let length = u32::from_be_bytes(sealed[end..].try_into().expect("4 bytes"));
		let start = end - usize::try_from(length).expect("fits");
		let count = (end - start - 16 - 9) / 3;
		let table = self
			.0
			.decrypt(&Self::nonce(count, true), &sealed[start..end])
			.expect("the table opens");
		let mut at = HEADER_LEN;
		let blocks = (0..count).map(|index| {
			let length = &table[9 + 3 * index..][..3];
			let length = u32::from_be_bytes([0, length[0], length[1], length[2]]);
			let length = usize::try_from(length).expect("fits") + 16;
			let block = &sealed[at..at + length];
			at += length;
			self.0
				.decrypt(&Self::nonce(index, false), block)
				.expect("a block opens")
		});
		let blocks = blocks.collect();
		assert_eq!(at, start, "the blocks fill the blob up to the table");
		let length = u64::from_be_bytes(table[..8].try_into().expect("8 bytes"));
		(length, table[8], blocks)
	}
}

/// A table that says a content of `length` bytes is in blocks of 2 to the `log2`, stored as
/// `stored`.
fn table(length: usize, log2: u8, stored: &[usize]) -> Vec<u8> {
	let mut table = u64::try_from(length).expect("fits").to_be_bytes().to_vec();
	table.push(log2);
	for length in stored {
		table.extend(&u32::try_from(*length).expect("fits").to_be_bytes()[1..]);
	}
	table
}

fn frame(bytes: &[u8]) -> Vec<u8> {
	zstd::bulk::compress(bytes, 3).expect("compresses")
}

#[test]
fn contents_of_every_size_survive_compression() {
	for blocks in [BlobBlocks::Contents, BlobBlocks::Packs] {
		let block = blocks.block_len();
		for size in [
			1,
			100,
			block - 1,
			block,
			block + 1,
			2 * block,
			3 * block + 5,
		] {
			let content = text(size);
			let sealed = seal(blocks, &content);
			assert_eq!(
				read_all(Hash::of(&content), &sealed).expect("opens"),
				content,
				"{size} bytes in {blocks:?}"
			);
		}
	}
}

#[test]
fn compressed_blobs_follow_the_specification() {
	let format = Format::new();
	// Text, a block of noise, and text again, the last block not whole.
	let content = [text(BLOCK), noise(BLOCK), text(1000)].concat();
	let sealed = seal(BlobBlocks::Contents, &content);
	let (length, log2, stored) = format.open(&sealed);
	assert_eq!(length, u64::try_from(content.len()).expect("fits"));
	assert_eq!(log2, 16);
	assert_eq!(stored.len(), 3);
	for (index, (stored, block)) in stored.iter().zip(content.chunks(BLOCK)).enumerate() {
		if index == 1 {
			assert_eq!(stored, block, "stored as it is");
		} else {
			assert!(stored.len() < block.len() / 3);
			let read = zstd::bulk::decompress(stored, block.len()).expect("a frame");
			assert_eq!(read, block);
		}
	}
	let (_, log2, stored) = format.open(&seal(BlobBlocks::Packs, &text(3 << 20)));
	assert_eq!((log2, stored.len()), (20, 3));
	// What another program sealed opens too.
	let content = text(BLOCK + 10);
	let blocks = [frame(&content[..BLOCK]), content[BLOCK..].to_vec()];
	let lengths = [blocks[0].len(), 10];
	let sealed = format.sealed(&blocks, &table(content.len(), 16, &lengths));
	assert_eq!(
		read_all(Hash::of(&content), &sealed).expect("opens"),
		content
	);
	assert_eq!(
		read_all(Hash::of(&[b'a'; 100]), &hex(SEALED_LETTERS)).expect("opens"),
		[b'a'; 100],
		"the published vector"
	);
}

/// A sealed blob of zeros, but for its suite and how long it says that its table is, which
/// notes the longest read of it.
struct Claiming {
	length: u64,
	table: u32,
	at: u64,
	longest: usize,
}

impl Read for Claiming {
	fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
		self.longest = self.longest.max(buffer.len());
		let end = self.length - 4;
		let mut read = 0;
		for byte in buffer {
			*byte = match self.at {
				0 => 2,
				at if at >= self.length => break,
				at if at >= end => {
					self.table.to_be_bytes()[usize::try_from(at - end).expect("fits")]
				}
				_ => 0,
			};
			self.at += 1;
			read += 1;
		}
		Ok(read)
	}
}

impl Seek for Claiming {
	fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
		self.at = match to {
			SeekFrom::Start(at) => at,
			SeekFrom::End(by) => self.length.checked_add_signed(by).expect("fits"),
			SeekFrom::Current(by) => self.at.checked_add_signed(by).expect("fits"),
		};
		Ok(self.at)
	}
}

#[test]
fn a_table_longer_than_any_is_not_read() {
	for table in [(256 << 20) + 1, u32::MAX] {
		// One that has room for as many blocks, and one that differs by where entries end.
		for table in table..=table.saturating_add(2) {
			let mut sealed = Claiming {
				length: 1 << 40,
				table,
				at: 0,
				longest: 0,
			};
			assert!(BlobReader::new(&key(), Hash::of(b""), &mut sealed).is_err());
			assert!(sealed.longest <= HEADER_LEN, "{} bytes", sealed.longest);
		}
	}
}

#[test]
fn a_content_that_does_not_get_shorter_is_sealed_as_it_is() {
	for size in [0, 1, 1000, BLOCK, 3 * BLOCK + 5, 16 * BLOCK] {
		let content = noise(size);
		let sealed = seal(BlobBlocks::Contents, &content);
		assert_eq!(sealed[0], 1, "{size} bytes in suite 1");
		assert_eq!(
			read_all(Hash::of(&content), &sealed).expect("opens"),
			content
		);
	}
}

#[test]
fn a_long_content_that_does_not_get_shorter_is_tried_now_and_then() {
	// Forty blocks of noise, then forty of text: a try of one block in 16 finds the text.
	let content = [noise(40 * BLOCK), text(40 * BLOCK)].concat();
	let sealed = seal(BlobBlocks::Contents, &content);
	let (_, _, stored) = Format::new().open(&sealed);
	let whole: Vec<bool> = stored.iter().map(|block| block.len() == BLOCK).collect();
	assert!(whole[..48].iter().all(|whole| *whole));
	assert!(whole[48..].iter().all(|whole| !*whole), "{whole:?}");
	assert_eq!(
		read_all(Hash::of(&content), &sealed).expect("opens"),
		content
	);
}

#[test]
fn a_reader_of_a_compressed_blob_can_start_anywhere() {
	let content = [text(BLOCK), noise(BLOCK), text(300 * BLOCK + 5)].concat();
	let mut sealed = seal(BlobBlocks::Contents, &content);
	// The first block is damaged: the others still read.
	sealed[HEADER_LEN + 3] ^= 1;
	let reader = BlobReader::new(&key(), Hash::of(&content), Cursor::new(&sealed[..]));
	let mut reader = reader.expect("opens");
	assert_eq!(
		reader.len(),
		u64::try_from(content.len()).expect("fits"),
		"from the table"
	);
	for start in [
		BLOCK,
		2 * BLOCK - 3,
		2 * BLOCK,
		255 * BLOCK - 1,
		256 * BLOCK + 7,
		300 * BLOCK,
		content.len() - 2,
		content.len(),
		5 * BLOCK,
	] {
		let position = u64::try_from(start).expect("fits");
		reader.seek(SeekFrom::Start(position)).expect("seeks");
		let mut read = Vec::new();
		let part = (&mut reader).take(10).read_to_end(&mut read);
		part.expect("reads");
		let expected = &content[start..(start + 10).min(content.len())];
		assert_eq!(read, expected, "from {start}");
	}
	reader.rewind().expect("seeks");
	let error = reader.read(&mut [0; 10]).expect_err("the damaged block");
	assert_eq!(error.kind(), ErrorKind::InvalidData);
}

#[test]
fn damaged_compressed_blobs_do_not_open() {
	let content = text(3 * BLOCK + 100);
	let hash = Hash::of(&content);
	let sealed = seal(BlobBlocks::Contents, &content);
	assert_eq!(sealed[0], 2);
	// Any byte changed, in the header, the blocks, the table or its length.
	let steps = (0..sealed.len()).step_by(97);
	let ends = (0..HEADER_LEN + 20).chain(sealed.len() - 60..sealed.len());
	for changed in steps.chain(ends) {
		let mut damaged = sealed.clone();
		damaged[changed] ^= 1;
		let error = read_all(hash, &damaged).expect_err("a changed byte");
		assert_eq!(error.kind(), ErrorKind::InvalidData, "byte {changed}");
	}
	for length in (0..sealed.len()).step_by(61).chain([1, HEADER_LEN]) {
		let error = read_all(hash, &sealed[..length]).expect_err("cut short");
		assert_eq!(error.kind(), ErrorKind::InvalidData, "{length} bytes");
	}
	let longer = [&sealed[..], &[0; 30]].concat();
	let error = read_all(hash, &longer).expect_err("extended");
	assert_eq!(error.kind(), ErrorKind::InvalidData);
	let error = read_all(Hash::of(b"other"), &sealed).expect_err("another hash");
	assert_eq!(error.kind(), ErrorKind::InvalidData);
	let another = Key::generate(&mut rng("another"));
	let error = BlobReader::new(&another, hash, Cursor::new(&sealed[..]));
	assert_eq!(
		error.expect_err("another key").kind(),
		ErrorKind::InvalidData
	);
}

#[test]
fn blobs_that_their_writer_made_wrong_do_not_open() {
	let format = Format::new();
	let content = text(BLOCK + 10);
	let first = frame(&content[..BLOCK]);
	let (rest, whole) = (content[BLOCK..].to_vec(), content.len());
	let lengths = [first.len(), 10];
	let blocks = [first.clone(), rest.clone()];
	let good = table(whole, 16, &lengths);
	let two_frames = [frame(&content[..100]), frame(&content[100..BLOCK])].concat();
	let skipped = [&[0x50, 0x2a, 0x4d, 0x18, 1, 0, 0, 0, 7][..], &first].concat();
	let with = |first: Vec<u8>| {
		let table = table(whole, 16, &[first.len(), 10]);
		format.sealed(&[first, rest.clone()], &table)
	};
	let cases: [(&str, Vec<u8>); 13] = [
		(
			"a longer content than its blocks",
			format.sealed(&blocks, &table(2 * BLOCK + 1, 16, &lengths)),
		),
		(
			"a shorter one",
			format.sealed(&blocks, &table(BLOCK, 16, &lengths)),
		),
		(
			"blocks of another length",
			format.sealed(&blocks, &table(whole, 17, &lengths)),
		),
		(
			"blocks shorter than any",
			format.sealed(&[vec![7; 10]], &table(10, 15, &[10])),
		),
		(
			"blocks longer than any",
			format.sealed(&[vec![7; 10]], &table(10, 23, &[10])),
		),
		(
			"a block longer than its share",
			format.sealed(&blocks, &table(whole - 1, 16, &lengths)),
		),
		(
			"blocks that do not fill the blob",
			format.sealed(&blocks, &table(whole, 16, &[first.len() - 1, 10])),
		),
		(
			"an empty block",
			format.sealed(&[Vec::new()], &table(5, 16, &[0])),
		),
		(
			"a table cut short",
			format.sealed(&blocks, &good[..good.len() - 1]),
		),
		(
			"a frame that gives less than its share",
			with(frame(&content[..BLOCK - 1])),
		),
		(
			"a frame that gives more",
			with(frame(&[&content[..BLOCK], b"more"].concat())),
		),
		("two frames", with(two_frames)),
		("a frame to skip, then one", with(skipped)),
	];
	for (case, sealed) in cases {
		let error = read_all(Hash::of(&content), &sealed).expect_err(case);
		assert_eq!(error.kind(), ErrorKind::InvalidData, "{case}");
	}
	assert!(read_all(Hash::of(&content), &format.sealed(&blocks, &good)).is_ok());
	// An empty content has no blocks, and its table is still checked.
	let mut empty = format.sealed(&[], &table(0, 16, &[]));
	assert_eq!(read_all(Hash::of(b""), &empty).expect("opens"), b"");
	assert!(read_all(Hash::of(b"other"), &empty).is_err());
	empty[HEADER_LEN + 2] ^= 1;
	assert!(read_all(Hash::of(b""), &empty).is_err());
	// A length of the table that no blob could hold costs no memory.
	let mut huge = format.sealed(&blocks, &good);
	let end = huge.len() - 4;
	huge[end..].copy_from_slice(&u32::MAX.to_be_bytes());
	assert!(read_all(Hash::of(&content), &huge).is_err());
}
