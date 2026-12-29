//! What a pack holds, its form, and reading contents from it (`docs/spec/files.md`,
//! section 6).

use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Seek, SeekFrom};
use std::ops::Range;
use std::rc::Rc;

use nibkeep_base::Hash;
use nibkeep_base::cbor::{self, DecodeErrorKind, FromCbor, ToCbor, Value};

use crate::pieces::Pieces;
use crate::{Piece, Recipe, RecipeReader};

/// The most bytes that the lists of pieces of a pack take together.
pub const MAX_LISTS_LEN: usize = 64 << 20;

/// The most contents that a pack holds.
pub const MAX_CONTENTS: usize = 1 << 18;

/// The number of the form.
const FORM: u8 = 1;

/// More than what one entry of the contents takes, and than what comes before the first.
const LONGEST_ENTRY: usize = 128;

/// How much is read at a time.
const READ_LEN: usize = 64 * 1024;

/// How much of a pack is opened to read any of it: the blocks that it is sealed in are this
/// long.
const BLOCK_LEN: u64 = 1 << 20;

/// What a look at one piece counts as, in bytes read.
const LOOK: u64 = 64;

/// How much work is done between two looks at whether to stop.
const BETWEEN_STOPS: u64 = 1 << 20;

/// The most pieces that are kept of the contents that recipes name, and the most ranges found
/// to be the same: they take some 100 MB each.
const MOST_KEPT: usize = 1 << 21;

/// A content in a pack.
#[derive(Clone, Debug)]
struct Packed {
	content: Hash,
	length: u64,
	/// Where its list of pieces is, among the lists.
	list: Range<usize>,
}

/// What a pack holds, without its text: the contents of versions of one file, and the pieces of
/// the text that each consists of.
#[derive(Clone, Debug)]
pub struct Pack {
	contents: Vec<Packed>,
	numbers: HashMap<Hash, usize>,
	lists: Vec<u8>,
	/// Where the text starts in the pack, and how long it is.
	text_at: u64,
	text_length: u64,
}

impl Pack {
	/// Reads what the pack holds that `reader` gives from its start on: `None` if it has not
	/// the form of one.
	///
	/// # Errors
	///
	/// Returns an error if the reader fails.
	pub fn read(mut reader: impl Read + Seek) -> io::Result<Option<Self>> {
		let length = reader.seek(SeekFrom::End(0))?;
		reader.seek(SeekFrom::Start(0))?;
		let mut head = Head {
			reader,
			bytes: Vec::new(),
			at: 0,
			passed: 0,
		};
		let Some(entries) = head.entries()? else {
			return Ok(None);
		};
		let mut contents = Vec::new();
		let mut numbers = HashMap::new();
		let mut size = 0;
		for number in 0..entries {
			let Some((content, length, list)) = head.entry()? else {
				return Ok(None);
			};
			let end = usize::try_from(list)
				.ok()
				.and_then(|list| list.checked_add(size));
			let Some(end) = end.filter(|&end| end <= MAX_LISTS_LEN) else {
				return Ok(None);
			};
			if numbers.insert(content, number).is_some() {
				return Ok(None);
			}
			let list = size..end;
			size = end;
			contents.push(Packed {
				content,
				length,
				list,
			});
		}
		let text_at = head.passed + size as u64;
		let Some(text_length) = length.checked_sub(text_at) else {
			return Ok(None);
		};
		let lists = head.rest(size)?;
		Ok(Some(Self {
			contents,
			numbers,
			lists,
			text_at,
			text_length,
		}))
	}

	/// The contents that it says it holds, with their lengths, in their order there.
	pub fn contents(&self) -> impl Iterator<Item = (&Hash, u64)> {
		(self.contents.iter()).map(|packed| (&packed.content, packed.length))
	}

	/// How long a content is that it says it holds.
	#[must_use]
	pub fn length_of(&self, content: &Hash) -> Option<u64> {
		let number = *self.numbers.get(content)?;
		Some(self.contents[number].length)
	}

	/// The pieces of a content, if the pack holds it and its list has the form of one.
	fn pieces(&self, content: &Hash) -> Option<Pieces> {
		let packed = &self.contents[*self.numbers.get(content)?];
		let list = &self.lists[packed.list.clone()];
		Pieces::read(list, packed.length, self.text_length)
	}

	/// A reader of a content that the pack holds, from a reader of the pack: `None` if it holds
	/// none of this hash. It checks the content's hash when it reads all of it in order.
	///
	/// # Errors
	///
	/// Returns an error if the reader fails.
	pub fn reader<R: Read + Seek>(
		&self,
		content: &Hash,
		pack: R,
	) -> io::Result<Option<RecipeReader<R>>> {
		let Some(pieces) = self.pieces(content) else {
			return Ok(None);
		};
		let taken = pieces.ranges().iter().map(|&(start, length)| Piece::Taken {
			content: 0,
			start: self.text_at + start,
			length,
		});
		// A content of no bytes takes nothing from the pack.
		let (named, source) = if pieces.length() == 0 {
			(Vec::new(), Vec::new())
		} else {
			(vec![*content], vec![pack])
		};
		let length = pieces.length();
		let recipe = Recipe::unbounded(named, taken.collect());
		RecipeReader::new(recipe, source, *content, length).map(Some)
	}

	/// Prepares to compare what the pack, which `reader` reads, gives for versions with what
	/// their recipes give, until that took as much work as reading `most` bytes of the pack, or
	/// `stop` says to stop.
	pub fn comparing<'a, R: Read + Seek>(
		&'a self,
		reader: R,
		(most, stop): (u64, &'a dyn Fn() -> bool),
	) -> Comparing<'a, R> {
		Comparing {
			pack: self,
			reader,
			pieces: HashMap::new(),
			kept: 0,
			same: HashSet::new(),
			read: 0,
			left: most,
			stop,
			block: None,
		}
	}
}

/// Compares what a pack gives for versions with what their recipes give, reading only where the
/// two take their text from different places ([`Pack::comparing`]).
pub struct Comparing<'a, R> {
	pack: &'a Pack,
	reader: R,
	/// The pieces of contents that recipes named, and how many those are.
	pieces: HashMap<Hash, Option<Rc<Pieces>>>,
	kept: usize,
	/// Which ranges of the text were found to be the same: where each starts, and their length.
	same: HashSet<(u64, u64, u64)>,
	read: u64,
	/// How much more it may do: the bytes it reads, with the whole block for a read in another
	/// than the last, and [`LOOK`] for each piece it looks at.
	left: u64,
	stop: &'a dyn Fn() -> bool,
	/// The block of the pack that it read last.
	block: Option<u64>,
}

impl<R: Read + Seek> Comparing<'_, R> {
	/// Whether the pack gives a version as `recipe` does, provided that it gives each content
	/// that the recipe names. `None` if comparing tells nothing: the pack does not say that it
	/// holds one of those, or it took as much work as it may, or was stopped.
	///
	/// # Errors
	///
	/// Returns an error if the reader fails.
	pub fn gives(&mut self, version: &Hash, recipe: &Recipe) -> io::Result<Option<bool>> {
		let Some(ours) = self.pack.pieces(version) else {
			return Ok(Some(false));
		};
		if ours.length() != recipe.length() {
			return Ok(Some(false));
		}
		if !self.may_look(ours.ranges().len()) {
			return Ok(None);
		}
		let mut at = 0;
		for piece in recipe.pieces() {
			let here = ours.slice(at, piece.length());
			at += piece.length();
			let same = match piece {
				Piece::New(text) => self.holds(here, text)?,
				Piece::Taken {
					content,
					start,
					length,
				} => {
					let Some(theirs) = self.pieces_of(&recipe.contents()[*content]) else {
						return Ok(None);
					};
					// One that takes more than the content has gives nothing.
					let end = start.checked_add(*length);
					if end.is_none_or(|end| end > theirs.length()) {
						return Ok(Some(false));
					}
					self.are_same(here, theirs.slice(*start, *length))?
				}
			};
			if same != Some(true) {
				return Ok(same);
			}
		}
		Ok(Some(true))
	}

	/// How many bytes of the pack it read.
	#[must_use]
	pub fn bytes_read(&self) -> u64 {
		self.read
	}

	/// Whether it may do this much more, which then counts.
	fn may(&mut self, work: u64) -> bool {
		let Some(left) = self.left.checked_sub(work) else {
			self.left = 0;
			return false;
		};
		let looks = left / BETWEEN_STOPS != self.left / BETWEEN_STOPS;
		self.left = if looks && (self.stop)() { 0 } else { left };
		self.left > 0
	}

	/// Whether it may look at so many pieces.
	fn may_look(&mut self, pieces: usize) -> bool {
		self.may(LOOK.saturating_mul(pieces as u64))
	}

	/// The pieces of a content that a recipe names: `None` if the pack does not hold it, or
	/// reading them would be too much work. It keeps them for the next recipes, unless they
	/// become too many.
	fn pieces_of(&mut self, content: &Hash) -> Option<Rc<Pieces>> {
		if let Some(known) = self.pieces.get(content) {
			return known.clone();
		}
		let pieces = self.pack.pieces(content).map(Rc::new);
		let count = pieces.as_ref().map_or(0, |pieces| pieces.ranges().len());
		if !self.may_look(count) {
			return None;
		}
		if self.kept + count > MOST_KEPT {
			self.pieces.clear();
			self.kept = 0;
		}
		self.kept += count;
		self.pieces.insert(*content, pieces.clone());
		pieces
	}

	/// Whether these ranges of the text are `text`, together: `None` if finding out would be
	/// too much work.
	fn holds(
		&mut self,
		ranges: impl Iterator<Item = (u64, u64)>,
		mut text: &[u8],
	) -> io::Result<Option<bool>> {
		let mut bytes = Vec::new();
		for (start, length) in ranges {
			let mut at = 0;
			while at < length {
				let part = usize::try_from(length - at).map_or(READ_LEN, |left| left.min(READ_LEN));
				if !self.text(start + at, part, &mut bytes)? {
					return Ok(None);
				}
				let Some(rest) = text.strip_prefix(&bytes[..]) else {
					return Ok(Some(false));
				};
				text = rest;
				at += part as u64;
			}
		}
		Ok(Some(text.is_empty()))
	}

	/// Whether two lists of ranges, as long as each other, are the same text: `None` if finding
	/// out would be too much work.
	fn are_same(
		&mut self,
		one: impl Iterator<Item = (u64, u64)>,
		other: impl Iterator<Item = (u64, u64)>,
	) -> io::Result<Option<bool>> {
		let (mut one, mut other) = (one.peekable(), other.peekable());
		while let (Some((start, left)), Some((there, left_there))) =
			(one.peek_mut(), other.peek_mut())
		{
			if !self.may_look(1) {
				return Ok(None);
			}
			let length = (*left).min(*left_there);
			let compared = (*start, *there, length);
			(*start, *left) = (*start + length, *left - length);
			(*there, *left_there) = (*there + length, *left_there - length);
			let (ended, ended_there) = (*left == 0, *left_there == 0);
			if compared.0 != compared.1 && !self.same.contains(&compared) {
				let same = self.is_same(compared)?;
				if same != Some(true) {
					return Ok(same);
				}
			}
			if ended {
				one.next();
			}
			if ended_there {
				other.next();
			}
		}
		Ok(Some(one.peek().is_none() && other.peek().is_none()))
	}

	/// Whether two ranges of the text are the same bytes, which it then remembers: `None` if
	/// finding out would be too much work.
	fn is_same(&mut self, (one, other, length): (u64, u64, u64)) -> io::Result<Option<bool>> {
		let (mut ours, mut theirs) = (Vec::new(), Vec::new());
		let mut at = 0;
		while at < length {
			let part = usize::try_from(length - at).map_or(READ_LEN, |left| left.min(READ_LEN));
			if !self.text(one + at, part, &mut ours)?
				|| !self.text(other + at, part, &mut theirs)?
			{
				return Ok(None);
			}
			if ours != theirs {
				return Ok(Some(false));
			}
			at += part as u64;
		}
		if self.same.len() >= MOST_KEPT {
			self.same.clear();
		}
		self.same.insert((one, other, length));
		Ok(Some(true))
	}

	/// Reads this many bytes of the text from `start` on into `bytes`, at least one, unless that
	/// would be too much work. Returns whether it did.
	fn text(&mut self, start: u64, length: usize, bytes: &mut Vec<u8>) -> io::Result<bool> {
		let at = self.pack.text_at + start;
		let blocks = (at / BLOCK_LEN, (at + length as u64 - 1) / BLOCK_LEN);
		let opened = blocks.1 - blocks.0 + u64::from(self.block != Some(blocks.0));
		if !self.may(opened * BLOCK_LEN + length as u64) {
			return Ok(false);
		}
		self.block = Some(blocks.1);
		bytes.resize(length, 0);
		self.reader.seek(SeekFrom::Start(at))?;
		self.reader.read_exact(bytes)?;
		self.read += length as u64;
		Ok(true)
	}
}

/// The start of a pack, read as it is needed: its contents may be many, or be said to be.
struct Head<R> {
	reader: R,
	bytes: Vec<u8>,
	/// Where in `bytes` the rest starts, and in the pack.
	at: usize,
	passed: u64,
}

impl<R: Read> Head<R> {
	/// What comes next: at least one entry, unless the pack ends before.
	fn next(&mut self) -> io::Result<&[u8]> {
		if self.bytes.len() - self.at < LONGEST_ENTRY {
			self.bytes.drain(..self.at);
			self.at = 0;
			let room = (READ_LEN - self.bytes.len()) as u64;
			self.reader
				.by_ref()
				.take(room)
				.read_to_end(&mut self.bytes)?;
		}
		Ok(&self.bytes[self.at..])
	}

	fn pass(&mut self, bytes: usize) {
		self.at += bytes;
		self.passed += bytes as u64;
	}

	/// The CBOR value that comes next, and passes it. `None` if there is none in its canonical
	/// form, or it takes more than an entry does.
	fn value(&mut self) -> io::Result<Option<Value>> {
		let next = self.next()?;
		let next = &next[..next.len().min(LONGEST_ENTRY)];
		let Ok((value, length)) = cbor::decode_first(next) else {
			return Ok(None);
		};
		self.pass(length);
		Ok(Some(value))
	}

	/// How many contents the pack says it holds, with what stands before the first: an array of
	/// the form's number, and an array of the contents.
	fn entries(&mut self) -> io::Result<Option<usize>> {
		// An array of two, then the number 1.
		if !self.next()?.starts_with(&[0x82, FORM]) {
			return Ok(None);
		}
		self.pass(2);
		// The length of an array is written as a number is, but for the first three bits.
		let next = self.next()?;
		let mut start: Vec<u8> = next[..next.len().min(9)].to_vec();
		match start.first_mut() {
			Some(first) if *first >> 5 == 4 => *first &= 0x1f,
			_ => return Ok(None),
		}
		let count = match cbor::decode_first(&start) {
			Ok((value, length)) => {
				self.pass(length);
				u64::from_cbor(&value).ok()
			}
			Err(error) => {
				debug_assert_ne!(error.kind(), &DecodeErrorKind::TrailingBytes);
				None
			}
		};
		Ok(count
			.and_then(|count| usize::try_from(count).ok())
			.filter(|&count| count <= MAX_CONTENTS))
	}

	/// The next entry: a content's hash, its length, and the size of its list of pieces.
	fn entry(&mut self) -> io::Result<Option<(Hash, u64, u64)>> {
		let Some(Value::Array(items)) = self.value()? else {
			return Ok(None);
		};
		let [content, length, list] = items.as_slice() else {
			return Ok(None);
		};
		let read = (|| {
			Some((
				Hash::from_cbor(content).ok()?,
				u64::from_cbor(length).ok()?,
				u64::from_cbor(list).ok()?,
			))
		})();
		Ok(read)
	}

	/// The next `length` bytes, which end the start of the pack.
	fn rest(mut self, length: usize) -> io::Result<Vec<u8>> {
		let mut bytes = self.bytes.split_off(self.at);
		let held = bytes.len().min(length);
		bytes.truncate(held);
		bytes.resize(length, 0);
		self.reader.read_exact(&mut bytes[held..])?;
		Ok(bytes)
	}
}

/// The start of a pack that holds these contents, each with its length and the size of its
/// list of pieces.
pub(crate) fn start_of(contents: impl ExactSizeIterator<Item = (Hash, u64, usize)>) -> Vec<u8> {
	let contents = contents
		.map(|(content, length, list)| {
			Value::Array(vec![
				content.to_cbor(),
				length.to_cbor(),
				(list as u64).to_cbor(),
			])
		})
		.collect();
	cbor::encode(&Value::Array(vec![
		u64::from(FORM).to_cbor(),
		Value::Array(contents),
	]))
}
