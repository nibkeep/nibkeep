//! Finding what of a new content older ones hold.
//!
//! The older contents are cut into windows of one length, whose hashes go into a table. A
//! hash that rolls over the new content, byte by byte, finds the windows that it holds,
//! wherever they moved to. Each find is compared byte by byte and extended both ways. All
//! contents are read through small buffers, so they may be of any size.

use std::collections::VecDeque;
use std::io::{self, Read, Seek, SeekFrom};

use nibkeep_base::{Hash, Hasher};

use crate::{MAX_PIECES, MAX_RECIPE_LEN, Piece, Recipe};

/// The shortest window. A range that two contents share is found if it is nearly twice as
/// long, as it then holds a whole window wherever it starts.
const SHORTEST_WINDOW: u64 = 64;

/// The most windows that the table takes, of a dozen bytes each: longer contents are cut into
/// longer ones.
const MOST_WINDOWS: u64 = 1 << 20;

/// How many windows of one hash are compared, to take the longest find.
const MOST_COMPARED: usize = 16;

/// How long a find is that nothing longer is sought for.
const LONG_ENOUGH: usize = 4096;

/// How much of the older contents is read at a time, and how many such parts are kept.
const PART_LEN: u64 = 256 * 1024;
const PARTS_KEPT: usize = 8;

/// How much of a new text is held at least, to compare what comes before a find, unless the
/// windows are longer.
const LOOKED_BACK: usize = 64 * 1024;

/// How much of the new content is read at a time.
const READ_LEN: usize = 64 * 1024;

/// The multiplier of the rolling hash: odd, with its bits spread.
const FACTOR: u64 = 0x9e37_79b9_7f4a_7c15;

/// An older content to take ranges from.
#[derive(Debug)]
pub struct Base<R> {
	/// Its hash.
	pub content: Hash,
	/// A reader of it.
	pub reader: R,
}

/// What [`compare`] found: which ranges of a new content older ones hold. Of the rest, its new
/// text, it knows only where it is, so it takes little memory however much that is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Compared {
	/// The hash of the new content.
	pub content: Hash,
	/// How long it is.
	pub length: u64,
	/// The older contents.
	contents: Vec<Hash>,
	parts: Vec<Part>,
}

/// A part of the new content.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Part {
	/// New text, which starts there in the new content.
	New { start: u64, length: u64 },
	/// A range of an older content.
	Taken {
		content: usize,
		start: u64,
		length: u64,
	},
}

impl Compared {
	/// The parts of the new content, in order.
	pub(crate) fn into_parts(self) -> Vec<Part> {
		self.parts
	}

	/// How many bytes of the new content no older one holds.
	#[must_use]
	pub fn new_text_len(&self) -> u64 {
		self.new_text_at().map(|(_, length)| length).sum()
	}

	/// Where the new text is in the new content, and how long each part of it is.
	fn new_text_at(&self) -> impl DoubleEndedIterator<Item = (u64, u64)> {
		self.parts.iter().filter_map(|part| match *part {
			Part::New { start, length } => Some((start, length)),
			Part::Taken { .. } => None,
		})
	}

	/// The new text, read from `new`, the new content, to be a content of its own.
	pub fn new_text<N: Read + Seek>(&self, new: N) -> NewText<N> {
		NewText {
			reader: new,
			left: self.new_text_at().rev().collect(),
			placed: false,
		}
	}

	/// The recipe that holds the new text itself, read from `new`, the new content. `None` if
	/// it breaks a bound that recipes have.
	///
	/// # Errors
	///
	/// Returns an error if the reader fails, or the content is shorter than it was.
	pub fn recipe(&self, new: impl Read + Seek) -> io::Result<Option<Recipe>> {
		if self.new_text_len() > MAX_RECIPE_LEN as u64 {
			return Ok(None);
		}
		let mut text = self.new_text(new);
		let mut pieces = Vec::with_capacity(self.parts.len());
		for part in &self.parts {
			pieces.push(match *part {
				Part::New { length, .. } => {
					let mut new = Vec::new();
					text.by_ref().take(length).read_to_end(&mut new)?;
					Piece::New(new)
				}
				Part::Taken {
					content,
					start,
					length,
				} => Piece::Taken {
					content,
					start,
					length,
				},
			});
		}
		Ok(Recipe::new(&self.contents, pieces))
	}

	/// The recipe that takes the new text from a content of its own, `text`
	/// ([`Compared::new_text`]). `None` if it breaks a bound that recipes have.
	#[must_use]
	pub fn recipe_with(&self, text: Hash) -> Option<Recipe> {
		let contents: Vec<Hash> = self.contents.iter().copied().chain([text]).collect();
		let mut passed = 0;
		let pieces = self.parts.iter().map(|part| match *part {
			Part::New { length, .. } => {
				let start = passed;
				passed += length;
				Piece::Taken {
					content: self.contents.len(),
					start,
					length,
				}
			}
			Part::Taken {
				content,
				start,
				length,
			} => Piece::Taken {
				content,
				start,
				length,
			},
		});
		Recipe::new(&contents, pieces)
	}
}

/// Reads the new text of a content, one part after another ([`Compared::new_text`]).
#[derive(Debug)]
pub struct NewText<N> {
	reader: N,
	/// Where the parts not read yet are, and how long they are, the next one last.
	left: Vec<(u64, u64)>,
	/// Whether the reader stands where the next part starts.
	placed: bool,
}

impl<N: Read + Seek> Read for NewText<N> {
	fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
		if buffer.is_empty() {
			return Ok(0);
		}
		let Some((start, length)) = self.left.last_mut() else {
			return Ok(0);
		};
		if !self.placed {
			self.reader.seek(SeekFrom::Start(*start))?;
			self.placed = true;
		}
		let room = buffer
			.len()
			.min(usize::try_from(*length).unwrap_or(usize::MAX));
		let read = self.reader.read(&mut buffer[..room])?;
		if read == 0 {
			// It is shorter than when it was compared.
			return Err(io::ErrorKind::UnexpectedEof.into());
		}
		*start += read as u64;
		*length -= read as u64;
		if *length == 0 {
			self.left.pop();
			self.placed = false;
		}
		Ok(read)
	}
}

/// Reads `new` to its end and finds what of it `bases` hold. Returns `None` if more than
/// `most_new` bytes of it are in none of them, without reading further, or if it would take
/// more pieces than a recipe has.
///
/// # Errors
///
/// Returns an error if a reader fails, as that of a damaged blob does.
pub fn compare<R: Read + Seek>(
	new: impl Read,
	bases: Vec<Base<R>>,
	most_new: u64,
) -> io::Result<Option<Compared>> {
	let contents: Vec<Hash> = bases.iter().map(|base| base.content).collect();
	let mut old = Old::new(bases)?;
	let table = Table::of(&mut old)?;
	let mut new = New::of(new, most_new);
	Ok(find(&mut new, &mut old, &table)?.then(|| Compared {
		content: new.hasher.finalize(),
		length: new.length,
		contents,
		parts: new.parts,
	}))
}

/// Finds the parts that `new` consists of; `false` if too much of it is new, or there are too
/// many.
fn find<R: Read + Seek>(
	new: &mut New<impl Read>,
	old: &mut Old<R>,
	table: &Table,
) -> io::Result<bool> {
	let window = table.window;
	// How much of what is in no part yet was looked at, and is in no older content.
	let mut passed = 0;
	let mut rolling: Option<Rolling> = None;
	while new.holds(passed + window)? {
		let bytes = new.unplaced();
		let hash = match rolling {
			Some(hash) => hash,
			None => Rolling::of(&bytes[passed..passed + window], table.drop),
		};
		let (hash, on) = table.next_seen(hash, &bytes[passed..]);
		passed += on;
		if let Some(found) = table.longest(hash.value, &bytes[passed..], old)? {
			// What comes before it may be the same too, up to the part before.
			let before = old.same_before(found, &bytes[..passed])?;
			if !new.take_new(passed - before) {
				return Ok(false);
			}
			new.take_same(old, found, before)?;
			passed = 0;
			rolling = None;
			continue;
		}
		if new.holds(passed + window + 1)? {
			let bytes = new.unplaced();
			rolling = Some(hash.next(bytes[passed], bytes[passed + window]));
		}
		passed += 1;
		// A long new text is not held whole. What is held of it may still turn out to come
		// before a find.
		let held = LOOKED_BACK.max(window);
		if passed >= 2 * held {
			if !new.take_new(passed - held) {
				return Ok(false);
			}
			passed = held;
		}
		if passed as u64 > new.room {
			return Ok(false);
		}
	}
	let rest = new.unplaced().len();
	Ok(new.take_new(rest))
}

/// The new content, read as it is needed.
struct New<N> {
	reader: N,
	/// What was read last, of which the bytes from `placed` on are in no part yet.
	buffer: Vec<u8>,
	placed: usize,
	parts: Vec<Part>,
	ended: bool,
	hasher: Hasher,
	length: u64,
	/// How much more of it may be new text.
	room: u64,
}

impl<N: Read> New<N> {
	fn of(reader: N, most_new: u64) -> Self {
		Self {
			reader,
			buffer: Vec::new(),
			placed: 0,
			parts: Vec::new(),
			ended: false,
			hasher: Hasher::new(),
			length: 0,
			room: most_new,
		}
	}

	/// What was read and is in no part yet.
	fn unplaced(&self) -> &[u8] {
		&self.buffer[self.placed..]
	}

	/// Reads on until this many bytes are in no part yet, and returns whether they are.
	fn holds(&mut self, bytes: usize) -> io::Result<bool> {
		while self.unplaced().len() < bytes && !self.ended {
			self.buffer.drain(..self.placed);
			self.placed = 0;
			let held = self.buffer.len();
			self.buffer.resize(held + READ_LEN.max(bytes - held), 0);
			let read = loop {
				match self.reader.read(&mut self.buffer[held..]) {
					Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
					read => break read?,
				}
			};
			self.ended = read == 0;
			self.buffer.truncate(held + read);
			self.hasher.update(&self.buffer[held..]);
			self.length += read as u64;
		}
		Ok(self.unplaced().len() >= bytes)
	}

	/// Takes the next bytes as new text; `false` if that is too much, or too many parts.
	fn take_new(&mut self, bytes: usize) -> bool {
		let length = bytes as u64;
		if length > self.room || self.parts.len() >= MAX_PIECES {
			return false;
		}
		self.room -= length;
		let start = self.length - self.unplaced().len() as u64;
		self.placed += bytes;
		match self.parts.last_mut() {
			_ if length == 0 => {}
			Some(Part::New { length: before, .. }) => *before += length,
			_ => self.parts.push(Part::New { start, length }),
		}
		true
	}

	/// Takes the next `before` bytes, and those after them that are the same as the older
	/// contents from `found` on, as a range of an older content.
	fn take_same<R: Read + Seek>(
		&mut self,
		old: &mut Old<R>,
		found: u64,
		before: usize,
	) -> io::Result<()> {
		let (content, start) = old.place(found - before as u64);
		self.placed += before;
		let end = old.end_of(found);
		let mut same = 0;
		while self.holds(1)? {
			let there = old.from(found + same, end)?;
			let compared = there.len().min(self.unplaced().len());
			let alike = alike(&there[..compared], &self.unplaced()[..compared]);
			self.placed += alike;
			same += alike as u64;
			if alike < compared || compared == 0 {
				break;
			}
		}
		self.parts.push(Part::Taken {
			content,
			start,
			length: before as u64 + same,
		});
		Ok(())
	}
}

/// How many bytes two slices have in common at their start.
fn alike(one: &[u8], other: &[u8]) -> usize {
	let (ours, theirs) = (one.as_chunks::<64>().0, other.as_chunks::<64>().0);
	let whole = (ours.iter().zip(theirs))
		.take_while(|(one, other)| one == other)
		.count()
		* 64;
	let rest = (one[whole..].iter().zip(&other[whole..]))
		.take_while(|(one, other)| one == other)
		.count();
	whole + rest
}

/// The older contents, one after another, as if they were one.
struct Old<R> {
	/// Each reader, with where its content starts.
	readers: Vec<(u64, R)>,
	length: u64,
	/// The parts read last, the latest first: where each starts, and its bytes.
	parts: VecDeque<(u64, Vec<u8>)>,
}

impl<R: Read + Seek> Old<R> {
	fn new(bases: Vec<Base<R>>) -> io::Result<Self> {
		let mut readers = Vec::with_capacity(bases.len());
		let mut length = 0;
		for mut base in bases {
			let ends = base.reader.seek(SeekFrom::End(0))?;
			readers.push((length, base.reader));
			length += ends;
		}
		Ok(Self {
			readers,
			length,
			parts: VecDeque::new(),
		})
	}

	/// Which content the byte at `position` is in, and where it is there.
	fn place(&self, position: u64) -> (usize, u64) {
		let base = self
			.readers
			.partition_point(|(starts, _)| *starts <= position)
			.saturating_sub(1);
		(base, position - self.readers[base].0)
	}

	/// Where the content ends that holds the byte at `position`.
	fn end_of(&self, position: u64) -> u64 {
		let (base, _) = self.place(position);
		self.readers
			.get(base + 1)
			.map_or(self.length, |next| next.0)
	}

	/// The part that holds the byte at `position`: where it starts, and its bytes. No part
	/// reaches from one content into the next.
	fn part(&mut self, position: u64) -> io::Result<(u64, &[u8])> {
		let kept = (self.parts.iter())
			.position(|(start, bytes)| (*start..*start + bytes.len() as u64).contains(&position));
		if let Some(kept) = kept {
			if kept > 0 {
				let part = self.parts.remove(kept).expect("it is there");
				self.parts.push_front(part);
			}
		} else {
			let (base, within) = self.place(position);
			let start = within - within % PART_LEN;
			let left = self.end_of(position) - (position - within) - start;
			let mut bytes = match self.parts.len() {
				PARTS_KEPT => self.parts.pop_back().map(|(_, bytes)| bytes),
				_ => None,
			}
			.unwrap_or_default();
			bytes.resize(
				usize::try_from(left.min(PART_LEN)).expect("a part's length"),
				0,
			);
			let (starts, reader) = &mut self.readers[base];
			reader.seek(SeekFrom::Start(start))?;
			reader.read_exact(&mut bytes)?;
			self.parts.push_front((*starts + start, bytes));
		}
		let (start, bytes) = &self.parts[0];
		Ok((*start, bytes))
	}

	/// Some bytes from `position` on, of the content that ends at `end`; none at its end.
	fn from(&mut self, position: u64, end: u64) -> io::Result<&[u8]> {
		if position >= end {
			return Ok(&[]);
		}
		let (start, bytes) = self.part(position)?;
		Ok(&bytes[usize::try_from(position - start).expect("within a part")..])
	}

	/// How many bytes before `position` are the same as those at the end of `before`.
	fn same_before(&mut self, position: u64, before: &[u8]) -> io::Result<usize> {
		let starts = position - self.place(position).1;
		let mut same = 0;
		while same < before.len() && position - (same as u64) > starts {
			let last = position - same as u64 - 1;
			let (start, bytes) = self.part(last)?;
			let there = &bytes[..=usize::try_from(last - start).expect("within a part")];
			let alike = (there.iter().rev())
				.zip(before[..before.len() - same].iter().rev())
				.take_while(|(one, other)| one == other)
				.count();
			same += alike;
			if alike < there.len() {
				break;
			}
		}
		Ok(same)
	}
}

/// A hash of the bytes in a window, which moves on by one byte at a time.
#[derive(Clone, Copy)]
struct Rolling {
	value: u64,
	/// What the byte that leaves the window counts for.
	drop: u64,
}

impl Rolling {
	fn of(bytes: &[u8], drop: u64) -> Self {
		let value = (bytes.iter()).fold(0_u64, |value, &byte| {
			value.wrapping_mul(FACTOR).wrapping_add(u64::from(byte) + 1)
		});
		Self { value, drop }
	}

	fn next(self, out: u8, next: u8) -> Self {
		let left = (self.value).wrapping_sub((u64::from(out) + 1).wrapping_mul(self.drop));
		Self {
			value: left.wrapping_mul(FACTOR).wrapping_add(u64::from(next) + 1),
			drop: self.drop,
		}
	}
}

/// Where the windows of the older contents are, by their hashes.
struct Table {
	window: usize,
	/// [`Rolling::drop`] of the window's length.
	drop: u64,
	/// For each slot, the number of the last window whose hash belongs there, counted from 1.
	slots: Vec<u32>,
	shift: u32,
	/// Each window's hash, where it starts, and the number of the one before it in its slot.
	windows: Vec<(u64, u64, u32)>,
	/// Three bits for the hash of each window, all in one word. Nearly every hash that no
	/// window has is told by them alone, and they are few enough to stay close to the
	/// processor.
	seen: Vec<u64>,
	seen_shift: u32,
}

impl Table {
	fn of<R: Read + Seek>(old: &mut Old<R>) -> io::Result<Self> {
		let mut window = SHORTEST_WINDOW;
		while old.length / window > MOST_WINDOWS {
			window *= 2;
		}
		let count = usize::try_from(old.length / window).expect("at most a million");
		let bits = (count.max(8) * 2).next_power_of_two().trailing_zeros();
		let seen_bits = bits.saturating_sub(3).max(1);
		let window = usize::try_from(window).expect("a window's length");
		let mut table = Self {
			window,
			drop: (1..window).fold(1, |drop: u64, _| drop.wrapping_mul(FACTOR)),
			slots: vec![0; 1 << bits],
			shift: 64 - bits,
			windows: Vec::with_capacity(count),
			seen: vec![0; 1 << seen_bits],
			seen_shift: 64 - seen_bits,
		};
		let room = old.length.min(PART_LEN.max(window as u64));
		let mut bytes = vec![0; usize::try_from(room).expect("a part's length")];
		for (starts, reader) in &mut old.readers {
			reader.seek(SeekFrom::Start(0))?;
			let mut at = *starts;
			let mut last = None;
			loop {
				let read = fill(reader, &mut bytes)?;
				for bytes in bytes[..read].chunks_exact(window) {
					let hash = Rolling::of(bytes, 0).value;
					// Of a run of the same windows, as of zeros, the first will do.
					if last != Some(hash) {
						table.add(hash, at);
					}
					last = Some(hash);
					at += window as u64;
				}
				// A reader that ends has checked what it read.
				if read < bytes.len() || read == 0 {
					break;
				}
			}
		}
		Ok(table)
	}

	fn slot(&self, hash: u64) -> usize {
		// The high bits of a product depend on all bits of the hash.
		usize::try_from(hash.wrapping_mul(FACTOR) >> self.shift).expect("a slot's number")
	}

	fn add(&mut self, hash: u64, at: u64) {
		let slot = self.slot(hash);
		self.windows.push((hash, at, self.slots[slot]));
		self.slots[slot] = u32::try_from(self.windows.len()).expect("at most a million");
		let (word, bits) = self.seen_at(hash);
		self.seen[word] |= bits;
	}

	/// The word of [`Table::seen`] that a hash belongs to, and its bits there.
	fn seen_at(&self, hash: u64) -> (usize, u64) {
		let spread = hash.wrapping_mul(FACTOR);
		let word = usize::try_from(spread >> self.seen_shift).expect("a word's number");
		let bit = |from: u32| 1 << ((spread >> from) % 64);
		(word, bit(24) | bit(30) | bit(36))
	}

	/// Moves a window on over `bytes`, which it is at the start of, to the next one that the
	/// older contents may hold, or else to the last in `bytes`. Returns its hash, and how far
	/// it moved.
	fn next_seen(&self, mut hash: Rolling, bytes: &[u8]) -> (Rolling, usize) {
		let nexts = bytes.iter().zip(&bytes[self.window..]);
		let mut on = 0;
		for (&out, &next) in nexts {
			let (word, bits) = self.seen_at(hash.value);
			if self.seen[word] & bits == bits {
				break;
			}
			hash = hash.next(out, next);
			on += 1;
		}
		(hash, on)
	}

	/// Where the older contents hold the most of what `bytes` begins with, from the start of
	/// a window with this hash on, if any does.
	fn longest<R: Read + Seek>(
		&self,
		hash: u64,
		bytes: &[u8],
		old: &mut Old<R>,
	) -> io::Result<Option<u64>> {
		let mut next = self.slots[self.slot(hash)];
		let mut best: Option<(usize, u64)> = None;
		let mut compared = 0;
		while next != 0 && compared < MOST_COMPARED {
			let (held, at, before) = self.windows[next as usize - 1];
			next = before;
			if held != hash {
				continue;
			}
			compared += 1;
			let length = same_from(old, at, &bytes[..bytes.len().min(LONG_ENOUGH)])?;
			if length >= self.window && best.is_none_or(|(longest, _)| length > longest) {
				best = Some((length, at));
			}
			if length == LONG_ENOUGH {
				break;
			}
		}
		Ok(best.map(|(_, at)| at))
	}
}

/// How many bytes from `position` on are the same as `bytes`.
fn same_from<R: Read + Seek>(old: &mut Old<R>, position: u64, bytes: &[u8]) -> io::Result<usize> {
	let end = old.end_of(position);
	let mut same = 0;
	while same < bytes.len() {
		let there = old.from(position + same as u64, end)?;
		let compared = there.len().min(bytes.len() - same);
		let alike = alike(&there[..compared], &bytes[same..same + compared]);
		same += alike;
		if alike < compared || compared == 0 {
			break;
		}
	}
	Ok(same)
}

/// Reads until `bytes` is full or the reader ends, and returns how many bytes that is.
fn fill(reader: &mut impl Read, bytes: &mut [u8]) -> io::Result<usize> {
	let mut filled = 0;
	while filled < bytes.len() {
		match reader.read(&mut bytes[filled..]) {
			Ok(0) => break,
			Ok(read) => filled += read,
			Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
			Err(error) => return Err(error),
		}
	}
	Ok(filled)
}
