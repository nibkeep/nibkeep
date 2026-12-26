//! Reading a content from its recipe.

use std::io::{self, Read, Seek, SeekFrom};

use nibkeep_base::{Hash, Hasher};

use crate::{Piece, Recipe};

/// Reads the content that a recipe puts together, from readers of the contents that it names.
/// It can start anywhere, and checks the content's hash when it reads all of it in order, as
/// a reader of a blob does.
#[derive(Debug)]
pub struct RecipeReader<R> {
	recipe: Recipe,
	/// A reader of each of the recipe's contents, with where it stands.
	sources: Vec<(R, u64)>,
	/// The content's hash, unless it needs no check.
	content: Option<Hash>,
	position: u64,
	/// The hash of what was read in order from the start, and how much that is.
	hasher: Hasher,
	hashed: u64,
}

fn damaged() -> io::Error {
	io::Error::new(
		io::ErrorKind::InvalidData,
		"a recipe does not give the content",
	)
}

impl<R: Read + Seek> RecipeReader<R> {
	/// Prepares to read `content`, of `length` bytes, by its recipe, from readers of the
	/// recipe's contents, in their order there.
	///
	/// # Errors
	///
	/// Returns an error of the kind [`io::ErrorKind::InvalidData`] if the recipe gives a
	/// content of another length, or takes a piece from past the end of a content, and an error
	/// if a reader fails.
	pub fn new(recipe: Recipe, sources: Vec<R>, content: Hash, length: u64) -> io::Result<Self> {
		Ok(Self {
			content: Some(content),
			..Self::unchecked(recipe, sources, length)?
		})
	}

	/// Prepares to read what a recipe puts together, as [`RecipeReader::new`] does, whatever its
	/// hash is.
	pub(crate) fn unchecked(recipe: Recipe, sources: Vec<R>, length: u64) -> io::Result<Self> {
		if recipe.length() != length || sources.len() != recipe.contents().len() {
			return Err(damaged());
		}
		let mut lengths = Vec::with_capacity(sources.len());
		let mut placed = Vec::with_capacity(sources.len());
		for mut source in sources {
			let length = source.seek(SeekFrom::End(0))?;
			lengths.push(length);
			placed.push((source, length));
		}
		for piece in recipe.pieces() {
			if let Piece::Taken {
				content,
				start,
				length,
			} = piece
				&& start + length > lengths[*content]
			{
				return Err(damaged());
			}
		}
		Ok(Self {
			recipe,
			sources: placed,
			content: None,
			position: 0,
			hasher: Hasher::new(),
			hashed: 0,
		})
	}

	/// How long the content is.
	#[must_use]
	pub fn len(&self) -> u64 {
		self.recipe.length()
	}

	/// Whether the content is empty.
	#[must_use]
	pub fn is_empty(&self) -> bool {
		self.len() == 0
	}

	/// Checks the hash, once all of the content was read in order.
	fn check(&self) -> io::Result<()> {
		if let Some(content) = self.content
			&& self.hashed == self.len()
			&& self.hasher.finalize() != content
		{
			return Err(damaged());
		}
		Ok(())
	}
}

impl<R: Read + Seek> Read for RecipeReader<R> {
	fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
		if buffer.is_empty() {
			return Ok(0);
		}
		let Some((piece, piece_start)) = self.recipe.piece_at(self.position) else {
			self.check()?;
			return Ok(0);
		};
		let within = self.position - piece_start;
		let left = usize::try_from(piece.length() - within).unwrap_or(usize::MAX);
		let room = buffer.len().min(left);
		let read = match piece {
			Piece::New(text) => {
				let within = usize::try_from(within).map_err(|_| damaged())?;
				buffer[..room].copy_from_slice(&text[within..within + room]);
				room
			}
			Piece::Taken { content, start, .. } => {
				let (source, stands) = &mut self.sources[*content];
				let from = start + within;
				if *stands != from {
					*stands = source.seek(SeekFrom::Start(from))?;
				}
				let read = source.read(&mut buffer[..room])?;
				if read == 0 {
					// It is shorter than it said.
					return Err(damaged());
				}
				*stands += read as u64;
				read
			}
		};
		let start = self.position;
		self.position += read as u64;
		if start <= self.hashed && self.hashed < self.position {
			let known = usize::try_from(self.hashed - start).expect("within what was read");
			self.hasher.update(&buffer[known..read]);
			self.hashed = self.position;
			self.check()?;
		}
		Ok(read)
	}
}

impl<R: Read + Seek> Seek for RecipeReader<R> {
	fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
		let target = match position {
			SeekFrom::Start(offset) => Some(offset),
			SeekFrom::End(offset) => self.len().checked_add_signed(offset),
			SeekFrom::Current(offset) => self.position.checked_add_signed(offset),
		};
		self.position = target.ok_or_else(|| {
			io::Error::new(
				io::ErrorKind::InvalidInput,
				"cannot seek before the start of a content",
			)
		})?;
		Ok(self.position)
	}
}
