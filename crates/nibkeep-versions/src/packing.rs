//! Making a pack: finding the text that the contents of a file's versions have in common, so
//! that the pack holds each piece of it once.

use std::collections::HashMap;
use std::io::{self, Cursor, Read, Seek, SeekFrom};

use nibkeep_base::{Hash, Hasher};

use crate::compare::Part;
use crate::pack::{MAX_CONTENTS, MAX_LISTS_LEN, start_of};
use crate::pieces::Pieces;
use crate::{Base, Piece, Recipe, RecipeReader, compare};

/// The most pieces that the contents of a pack have together, as it is made: the memory that
/// they take is 192 MiB. What is left goes into the next.
const MOST_PIECES: usize = 1 << 23;

/// How much two new texts have in common at least, at their starts and ends, to be taken as one
/// and the same but for what is between.
const LEAST_IN_COMMON: usize = 8;

/// What came of adding a content to a pack ([`Packing`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Added {
	/// The pack holds it.
	Held,
	/// It cannot: what was read is not the content, the recipe names one that the pack does not
	/// hold, or the content would have more pieces than one may.
	Not,
	/// The pack has no room for its pieces, or for more contents.
	Full,
}

/// A pack being made: the contents of a file's versions, added from the oldest to the newest.
///
/// It holds no text, but says where that is in the contents that were added whole
/// ([`Packed`]).
#[derive(Debug, Default)]
pub struct Packing {
	/// The contents, each with its pieces.
	contents: Vec<(Hash, Pieces)>,
	numbers: HashMap<Hash, usize>,
	/// The contents' lists of pieces, one after another, and where each ends.
	lists: Vec<u8>,
	ends: Vec<usize>,
	/// The contents that the text is taken from, and the ranges of them that it is, with the new
	/// text of recipes.
	sources: Vec<Hash>,
	text: Vec<Piece>,
	text_length: u64,
	/// How many pieces the contents have together.
	pieces: usize,
	/// The new text of the recipe added last.
	literals: Literals,
}

/// The new texts of a recipe that was added.
#[derive(Debug, Default)]
struct Literals {
	/// Each, with its pieces.
	all: Vec<(Vec<u8>, Pieces)>,
	/// Which of them is these bytes.
	of: HashMap<Vec<u8>, usize>,
	/// Which of them comes after the piece that ends there in the pack's text, or is first.
	after: HashMap<Option<u64>, usize>,
}

impl Literals {
	fn push(&mut self, after: Option<u64>, bytes: &[u8], pieces: Pieces) {
		self.of.entry(bytes.to_vec()).or_insert(self.all.len());
		self.after.entry(after).or_insert(self.all.len());
		self.all.push((bytes.to_vec(), pieces));
	}

	/// The one that is most like a new text: one that is the same, or else the one that stood in
	/// the same place.
	fn like(&self, after: Option<u64>, bytes: &[u8]) -> Option<&(Vec<u8>, Pieces)> {
		let like = self.of.get(bytes).or_else(|| self.after.get(&after))?;
		Some(&self.all[*like])
	}
}

/// A pack that is ready to be written: its start, and where its text is read from.
#[derive(Debug)]
pub struct Packed {
	start: Vec<u8>,
	text: Recipe,
}

impl Packing {
	/// Whether the pack holds a content.
	#[must_use]
	pub fn holds(&self, content: &Hash) -> bool {
		self.numbers.contains_key(content)
	}

	/// How many contents it holds.
	#[must_use]
	pub fn len(&self) -> usize {
		self.contents.len()
	}

	/// Whether it holds none.
	#[must_use]
	pub fn is_empty(&self) -> bool {
		self.contents.is_empty()
	}

	/// How long its text is.
	#[must_use]
	pub fn text_length(&self) -> u64 {
		self.text_length
	}

	/// Adds a content that `reader` reads whole. What it has in common with `before`, a content
	/// that the pack holds, is in the text once.
	///
	/// # Errors
	///
	/// Returns an error if a reader fails.
	pub fn add<R: Read + Seek>(
		&mut self,
		content: Hash,
		mut reader: R,
		before: Option<Base<R>>,
	) -> io::Result<Added> {
		if self.holds(&content) {
			return Ok(Added::Held);
		}
		let before = before.and_then(|base| {
			let number = *self.numbers.get(&base.content)?;
			Some((number, base))
		});
		let mut parts = None;
		if let Some((number, base)) = before {
			reader.seek(SeekFrom::Start(0))?;
			if let Some(found) = compare(&mut reader, vec![base], u64::MAX)? {
				if found.content != content {
					return Ok(Added::Not);
				}
				parts = Some((number, found.into_parts()));
			}
		}
		// With nothing to compare it with, or too little in common, it is all new.
		let (number, parts) = if let Some(found) = parts {
			found
		} else {
			reader.seek(SeekFrom::Start(0))?;
			let mut hashing = Hashing {
				reader,
				hasher: Hasher::new(),
			};
			let length = io::copy(&mut hashing, &mut io::sink())?;
			if hashing.hasher.finalize() != content {
				return Ok(Added::Not);
			}
			(0, vec![Part::New { start: 0, length }])
		};
		let source = self.sources.len();
		let mut pieces = Pieces::default();
		let mut text = Vec::new();
		let mut length = self.text_length;
		for part in parts {
			match part {
				Part::New {
					start,
					length: more,
				} => {
					pieces.push(length, more);
					text.push(Piece::Taken {
						content: source,
						start,
						length: more,
					});
					length += more;
				}
				Part::Taken { start, length, .. } => {
					pieces.extend(self.contents[number].1.slice(start, length));
				}
			}
			if pieces.too_many() {
				return Ok(Added::Not);
			}
		}
		let added = self.keep(content, pieces, length);
		if added == Added::Held && !text.is_empty() {
			self.sources.push(content);
			self.text
				.extend(text.into_iter().filter(|piece| piece.length() > 0));
		}
		Ok(added)
	}

	/// Adds a content by its recipe, which names contents that the pack holds. Its new text is in
	/// the pack's once with what the recipe added before it held of that. Nobody checks here that
	/// the recipe gives the content.
	pub fn add_by_recipe(&mut self, content: Hash, recipe: &Recipe) -> Added {
		if self.holds(&content) {
			return Added::Held;
		}
		let numbers: Option<Vec<usize>> = (recipe.contents().iter())
			.map(|named| self.numbers.get(named).copied())
			.collect();
		let Some(numbers) = numbers else {
			return Added::Not;
		};
		let mut pieces = Pieces::default();
		let (mut literals, mut text) = (Literals::default(), Vec::new());
		let mut length = self.text_length;
		for piece in recipe.pieces() {
			match piece {
				Piece::Taken {
					content,
					start,
					length: taken,
				} => {
					// A recipe may take all of a content with as many pieces as one may have,
					// again and again: it stops at the first piece too many, or that the content
					// has not.
					let before = pieces.length();
					pieces.extend(self.contents[numbers[*content]].1.slice(*start, *taken));
					if pieces.too_many() || pieces.length() - before != *taken {
						return Added::Not;
					}
				}
				Piece::New(bytes) => {
					let after = pieces.ranges().last().map(|(start, held)| start + held);
					let like = self.literals.like(after, bytes);
					let (start, end) = like.map_or((0, 0), |(like, _)| common(like, bytes));
					let mut literal = Pieces::default();
					if let Some((_, there)) = like {
						literal.extend(there.slice(0, start as u64));
					}
					let new = &bytes[start..bytes.len() - end];
					literal.push(length, new.len() as u64);
					length += new.len() as u64;
					if !new.is_empty() {
						text.push(Piece::New(new.to_vec()));
					}
					if let Some((_, there)) = like {
						literal.extend(there.slice(there.length() - end as u64, end as u64));
					}
					pieces.extend(literal.ranges().iter().copied());
					if pieces.too_many() {
						return Added::Not;
					}
					literals.push(after, bytes, literal);
				}
			}
		}
		let added = self.keep(content, pieces, length);
		if added == Added::Held {
			self.text.extend(text);
			self.literals = literals;
		}
		added
	}

	/// Keeps a content with its pieces, with which the text is `text_length` long, if there is
	/// room.
	fn keep(&mut self, content: Hash, pieces: Pieces, text_length: u64) -> Added {
		let together = self.pieces + pieces.ranges().len();
		if self.contents.len() == MAX_CONTENTS || together > MOST_PIECES {
			return Added::Full;
		}
		let held = self.lists.len();
		pieces.write(&mut self.lists);
		if self.lists.len() > MAX_LISTS_LEN {
			self.lists.truncate(held);
			return Added::Full;
		}
		self.ends.push(self.lists.len());
		self.numbers.insert(content, self.contents.len());
		self.contents.push((content, pieces));
		self.text_length = text_length;
		self.pieces = together;
		Added::Held
	}

	/// The pack, to be written.
	#[must_use]
	pub fn finish(self) -> Packed {
		let mut before = 0;
		let contents = (self.contents.iter().zip(&self.ends)).map(|((content, pieces), &end)| {
			let size = end - before;
			before = end;
			(*content, pieces.length(), size)
		});
		let mut start = start_of(contents);
		start.extend(self.lists);
		Packed {
			start,
			text: Recipe::unbounded(self.sources, self.text),
		}
	}
}

impl Packed {
	/// The contents that the pack's text is read from, in the order in which
	/// [`Packed::reader`] takes their readers.
	#[must_use]
	pub fn sources(&self) -> &[Hash] {
		self.text.contents()
	}

	/// How long the pack is.
	#[must_use]
	pub fn len(&self) -> u64 {
		self.start.len() as u64 + self.text.length()
	}

	/// Whether it is empty, which none is.
	#[must_use]
	pub fn is_empty(&self) -> bool {
		self.len() == 0
	}

	/// A reader of the pack, from readers of the contents that its text is read from.
	///
	/// # Errors
	///
	/// Returns an error if a reader fails, or one of a content is missing or too short.
	pub fn reader<R: Read + Seek>(self, sources: Vec<R>) -> io::Result<impl Read> {
		let length = self.text.length();
		let text = RecipeReader::unchecked(self.text, sources, length)?;
		Ok(Cursor::new(self.start).chain(text))
	}
}

/// How many bytes a new text has in common with one like it, at their starts and at their ends.
fn common(like: &[u8], bytes: &[u8]) -> (usize, usize) {
	let most = bytes.len().min(like.len());
	let start = (bytes.iter().zip(like))
		.take_while(|(one, other)| one == other)
		.count();
	let end = (bytes.iter().rev().zip(like.iter().rev()))
		.take(most - start)
		.take_while(|(one, other)| one == other)
		.count();
	// A few bytes in common cost more as a piece than again.
	let worth = |common: usize| if common < LEAST_IN_COMMON { 0 } else { common };
	(worth(start), worth(end))
}

/// Hashes what it reads.
struct Hashing<R> {
	reader: R,
	hasher: Hasher,
}

impl<R: Read> Read for Hashing<R> {
	fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
		let read = self.reader.read(buffer)?;
		self.hasher.update(&buffer[..read]);
		Ok(read)
	}
}
