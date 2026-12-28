//! What a pack holds, its form, and reading contents from it (`docs/spec/files.md`,
//! section 6).

use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Seek, SeekFrom};
use std::ops::Range;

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
	/// their recipes give.
	pub fn comparing<R: Read + Seek>(&self, reader: R) -> Comparing<'_, R> {
		Comparing {
			pack: self,
			reader,
			pieces: HashMap::new(),
			same: HashSet::new(),
			read: 0,
		}
	}
}

/// Compares what a pack gives for versions with what their recipes give, reading only where the
/// two take their text from different places ([`Pack::comparing`]).
pub struct Comparing<'a, R> {
	pack: &'a Pack,
	reader: R,
	/// The pieces of contents that recipes named.
	pieces: HashMap<Hash, Option<Pieces>>,
	/// Which ranges of the text were found to be the same: where each starts, and their length.
	same: HashSet<(u64, u64, u64)>,
	read: u64,
}

impl<R: Read + Seek> Comparing<'_, R> {
	/// Whether the pack gives a version as `recipe` does, provided that it gives each content
	/// that the recipe names: `None` if it does not say that it holds one of those, so that
	/// comparing tells nothing.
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
					let named = recipe.contents()[*content];
					let pack = self.pack;
					let theirs = (self.pieces.entry(named)).or_insert_with(|| pack.pieces(&named));
					let Some(theirs) = theirs else {
						return Ok(None);
					};
					let there: Vec<(u64, u64)> = theirs.slice(*start, *length).collect();
					// One that takes more than the content has gives nothing.
					let whole = there.iter().map(|(_, length)| length).sum::<u64>() == *length;
					whole && self.are_same(here, there)?
				}
			};
			if !same {
				return Ok(Some(false));
			}
		}
		Ok(Some(true))
	}

	/// How many bytes of the pack it read.
	#[must_use]
	pub fn bytes_read(&self) -> u64 {
		self.read
	}

	/// Whether these ranges of the text are `text`, together.
	fn holds(
		&mut self,
		ranges: impl Iterator<Item = (u64, u64)>,
		mut text: &[u8],
	) -> io::Result<bool> {
		let mut bytes = Vec::new();
		for (start, length) in ranges {
			let mut at = 0;
			while at < length {
				let part = usize::try_from(length - at).map_or(READ_LEN, |left| left.min(READ_LEN));
				self.text(start + at, part, &mut bytes)?;
				let Some(rest) = text.strip_prefix(&bytes[..]) else {
					return Ok(false);
				};
				text = rest;
				at += part as u64;
			}
		}
		Ok(text.is_empty())
	}

	/// Whether two lists of ranges, as long as each other, are the same text.
	fn are_same(
		&mut self,
		one: impl Iterator<Item = (u64, u64)>,
		other: Vec<(u64, u64)>,
	) -> io::Result<bool> {
		let (mut one, mut other) = (one.peekable(), other.into_iter().peekable());
		while let (Some((start, left)), Some((there, left_there))) =
			(one.peek_mut(), other.peek_mut())
		{
			let length = (*left).min(*left_there);
			let compared = (*start, *there, length);
			(*start, *left) = (*start + length, *left - length);
			(*there, *left_there) = (*there + length, *left_there - length);
			let (ended, ended_there) = (*left == 0, *left_there == 0);
			if compared.0 != compared.1
				&& !self.same.contains(&compared)
				&& !self.is_same(compared)?
			{
				return Ok(false);
			}
			if ended {
				one.next();
			}
			if ended_there {
				other.next();
			}
		}
		Ok(one.peek().is_none() && other.peek().is_none())
	}

	/// Whether two ranges of the text are the same bytes, which it then remembers.
	fn is_same(&mut self, (one, other, length): (u64, u64, u64)) -> io::Result<bool> {
		let (mut ours, mut theirs) = (Vec::new(), Vec::new());
		let mut at = 0;
		while at < length {
			let part = usize::try_from(length - at).map_or(READ_LEN, |left| left.min(READ_LEN));
			self.text(one + at, part, &mut ours)?;
			self.text(other + at, part, &mut theirs)?;
			if ours != theirs {
				return Ok(false);
			}
			at += part as u64;
		}
		self.same.insert((one, other, length));
		Ok(true)
	}

	/// Reads this many bytes of the text from `start` on into `bytes`.
	fn text(&mut self, start: u64, length: usize, bytes: &mut Vec<u8>) -> io::Result<()> {
		bytes.resize(length, 0);
		self.reader
			.seek(SeekFrom::Start(self.pack.text_at + start))?;
		self.reader.read_exact(bytes)?;
		self.read += length as u64;
		Ok(())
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
