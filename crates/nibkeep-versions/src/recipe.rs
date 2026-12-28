//! What a recipe holds, and its form (`docs/spec/files.md`, section 5).

use std::collections::HashMap;

use nibkeep_base::Hash;
use nibkeep_base::cbor::{self, FromCbor, ToCbor, Value};

/// The most bytes that a recipe's canonical encoding takes.
pub const MAX_RECIPE_LEN: usize = 1 << 20;

/// The most pieces that a recipe has.
pub const MAX_PIECES: usize = 65_536;

/// A piece of a content that a recipe puts together.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Piece {
	/// New text, held by the recipe itself.
	New(Vec<u8>),
	/// A range of another content.
	Taken {
		/// Which of [`Recipe::contents`], counted from 0.
		content: usize,
		/// Where the range starts in it.
		start: u64,
		/// How many bytes it has.
		length: u64,
	},
}

impl Piece {
	/// How many bytes the piece has.
	#[must_use]
	pub fn length(&self) -> u64 {
		match self {
			Self::New(text) => text.len() as u64,
			Self::Taken { length, .. } => *length,
		}
	}
}

/// How a content is put together: from ranges of other contents, each of which has a blob of
/// its own, and from new text.
///
/// In CBOR, a recipe is the array `[contents, pieces]`: the hashes of the contents that the
/// pieces are taken from, in the order in which the pieces first name them, and the pieces in
/// order, each a byte string, or `[content, start, length]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recipe {
	contents: Vec<Hash>,
	pieces: Vec<Piece>,
	/// Where each piece ends in the content: the lengths, added up.
	ends: Vec<u64>,
}

const EXPECTED: &str = "a recipe: [contents, pieces], the contents in the order in which the pieces first name them, and at most 65,536 pieces, none empty, each new text or [content, start, length]";

impl Recipe {
	/// The recipe of these pieces, whose ranges are of contents given by their hashes.
	/// Pieces of no bytes are left out, and pieces that continue one another are one. `None` if
	/// it breaks a bound that a recipe has.
	#[must_use]
	pub fn new(contents: &[Hash], pieces: impl IntoIterator<Item = Piece>) -> Option<Self> {
		let mut joined: Vec<Piece> = Vec::new();
		for piece in pieces {
			if piece.length() == 0 {
				continue;
			}
			match (joined.last_mut(), piece) {
				(Some(Piece::New(text)), Piece::New(more)) => text.extend(more),
				(
					Some(Piece::Taken {
						content,
						start,
						length,
					}),
					Piece::Taken {
						content: same,
						start: next,
						length: more,
					},
				) if *content == same && start.checked_add(*length) == Some(next) => *length += more,
				(_, piece) => joined.push(piece),
			}
		}
		// Two contents given twice are one, and one that no piece names is none.
		let mut named: Vec<Hash> = Vec::new();
		let mut numbers: HashMap<Hash, usize> = HashMap::new();
		for piece in &mut joined {
			if let Piece::Taken { content, .. } = piece {
				let hash = *contents.get(*content)?;
				*content = *numbers.entry(hash).or_insert_with(|| {
					named.push(hash);
					named.len() - 1
				});
			}
		}
		let recipe = Self::checked(named, joined)?;
		(cbor::encoded_len(&recipe.to_cbor()) <= MAX_RECIPE_LEN).then_some(recipe)
	}

	/// The recipe of these pieces, each of at least one byte, however many they are: one that a
	/// program follows and never writes, as what a pack holds.
	pub(crate) fn unbounded(contents: Vec<Hash>, pieces: Vec<Piece>) -> Self {
		let ends = (pieces.iter())
			.scan(0, |end, piece| {
				*end += piece.length();
				Some(*end)
			})
			.collect();
		Self {
			contents,
			pieces,
			ends,
		}
	}

	/// The recipe of these parts, if it has the form of one.
	fn checked(contents: Vec<Hash>, pieces: Vec<Piece>) -> Option<Self> {
		if pieces.len() > MAX_PIECES {
			return None;
		}
		let mut ends = Vec::with_capacity(pieces.len());
		let (mut named, mut end) = (0, 0_u64);
		for piece in &pieces {
			if let Piece::Taken {
				content,
				start,
				length,
			} = piece
			{
				start.checked_add(*length)?;
				// The first that names a content names the next one.
				match content.cmp(&named) {
					std::cmp::Ordering::Less => {}
					std::cmp::Ordering::Equal => named += 1,
					std::cmp::Ordering::Greater => return None,
				}
			}
			if piece.length() == 0 {
				return None;
			}
			end = end.checked_add(piece.length())?;
			ends.push(end);
		}
		let mut sorted: Vec<&Hash> = contents.iter().collect();
		sorted.sort_unstable();
		let doubled = sorted.windows(2).any(|pair| pair[0] == pair[1]);
		(named == contents.len() && !doubled).then_some(Self {
			contents,
			pieces,
			ends,
		})
	}

	/// The contents that pieces are taken from, in the order in which the pieces first name
	/// them.
	#[must_use]
	pub fn contents(&self) -> &[Hash] {
		&self.contents
	}

	/// The pieces, in order.
	#[must_use]
	pub fn pieces(&self) -> &[Piece] {
		&self.pieces
	}

	/// How long the content is that it puts together.
	#[must_use]
	pub fn length(&self) -> u64 {
		self.ends.last().copied().unwrap_or(0)
	}

	/// The piece that holds the byte at `position`, with where it starts in the content.
	pub(crate) fn piece_at(&self, position: u64) -> Option<(&Piece, u64)> {
		let index = self.ends.partition_point(|&end| end <= position);
		let piece = self.pieces.get(index)?;
		Some((piece, self.ends[index] - piece.length()))
	}

	/// How many bytes of each of [`Recipe::contents`] the pieces take, each byte counted once.
	#[must_use]
	pub fn taken(&self) -> Vec<u64> {
		let mut ranges: Vec<Vec<(u64, u64)>> = vec![Vec::new(); self.contents.len()];
		for piece in &self.pieces {
			if let Piece::Taken {
				content,
				start,
				length,
			} = piece
			{
				ranges[*content].push((*start, start + length));
			}
		}
		(ranges.into_iter())
			.map(|mut ranges| {
				ranges.sort_unstable();
				let (mut taken, mut reached) = (0, 0);
				for (start, end) in ranges {
					taken += end.saturating_sub(start.max(reached));
					reached = reached.max(end);
				}
				taken
			})
			.collect()
	}
}

impl ToCbor for Recipe {
	fn to_cbor(&self) -> Value {
		let pieces = self.pieces.iter().map(|piece| match piece {
			Piece::New(text) => Value::Bytes(text.clone()),
			Piece::Taken {
				content,
				start,
				length,
			} => Value::Array(vec![
				(*content as u64).to_cbor(),
				start.to_cbor(),
				length.to_cbor(),
			]),
		});
		Value::Array(vec![
			Value::Array(self.contents.iter().map(ToCbor::to_cbor).collect()),
			Value::Array(pieces.collect()),
		])
	}
}

impl FromCbor for Recipe {
	fn from_cbor(value: &Value) -> Result<Self, cbor::Error> {
		const ERROR: cbor::Error = cbor::Error::Expected(EXPECTED);
		let Value::Array(items) = value else {
			return Err(ERROR);
		};
		let [contents, Value::Array(pieces)] = items.as_slice() else {
			return Err(ERROR);
		};
		let pieces = (pieces.iter())
			.map(|piece| match piece {
				Value::Bytes(text) => Ok(Piece::New(text.clone())),
				Value::Array(items) => {
					let [content, start, length] = items.as_slice() else {
						return Err(ERROR);
					};
					Ok(Piece::Taken {
						content: usize::try_from(u64::from_cbor(content)?).map_err(|_| ERROR)?,
						start: u64::from_cbor(start)?,
						length: u64::from_cbor(length)?,
					})
				}
				_ => Err(ERROR),
			})
			.collect::<Result<_, _>>()?;
		Self::checked(Vec::from_cbor(contents)?, pieces).ok_or(ERROR)
	}
}
