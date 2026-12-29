//! The pieces of a content in a pack: ranges of the pack's text, one after another.

use std::iter;

/// The most pieces that a content has in a pack.
pub(crate) const MAX_IN_PACK: usize = 1 << 20;

/// The longest number in a list of pieces: 64 bits, 7 in a byte.
const LONGEST_NUMBER: usize = 10;

/// Ranges of a text that are a content once joined: where each starts, and its length.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Pieces {
	ranges: Vec<(u64, u64)>,
	/// Where each range ends in the content: the lengths, added up.
	ends: Vec<u64>,
}

impl Pieces {
	/// How long the content is.
	pub(crate) fn length(&self) -> u64 {
		self.ends.last().copied().unwrap_or(0)
	}

	/// Whether they are more than a pack may give for one content.
	pub(crate) fn too_many(&self) -> bool {
		self.ranges.len() > MAX_IN_PACK
	}

	/// The ranges, in order.
	pub(crate) fn ranges(&self) -> &[(u64, u64)] {
		&self.ranges
	}

	/// Adds a range at the end, or makes the last one longer if it goes on there.
	pub(crate) fn push(&mut self, start: u64, length: u64) {
		if length == 0 {
			return;
		}
		let end = self.length() + length;
		match (self.ranges.last_mut(), self.ends.last_mut()) {
			(Some((last, held)), Some(ends)) if *last + *held == start => {
				*held += length;
				*ends = end;
			}
			_ => {
				self.ranges.push((start, length));
				self.ends.push(end);
			}
		}
	}

	/// Adds ranges at the end, one after another, and stops once they are too many: what is made
	/// of a few may be more than there is memory for.
	pub(crate) fn extend(&mut self, ranges: impl IntoIterator<Item = (u64, u64)>) {
		for (start, length) in ranges {
			if self.too_many() {
				return;
			}
			self.push(start, length);
		}
	}

	/// The ranges that `length` bytes of the content from `start` on are; fewer if the content
	/// ends before.
	pub(crate) fn slice(&self, start: u64, length: u64) -> impl Iterator<Item = (u64, u64)> {
		let mut at = start;
		let end = start.saturating_add(length).min(self.length());
		let mut next = self.ends.partition_point(|&ends| ends <= start);
		iter::from_fn(move || {
			if at >= end {
				return None;
			}
			let (from, held) = self.ranges[next];
			let ends = self.ends[next];
			let within = at - (ends - held);
			let taken = (held - within).min(end - at);
			at += taken;
			next += 1;
			Some((from + within, taken))
		})
	}

	/// Adds the list of the pieces to `list`: pairs of numbers, each an unsigned LEB128.
	pub(crate) fn write(&self, list: &mut Vec<u8>) {
		for &(start, length) in &self.ranges {
			write_number(start, list);
			write_number(length, list);
		}
	}

	/// The pieces that a list gives, of a content of `length` bytes in a text of `text_length`:
	/// `None` if it has not the form of one, or gives another length.
	pub(crate) fn read(mut list: &[u8], length: u64, text_length: u64) -> Option<Self> {
		let mut pieces = Self::default();
		while !list.is_empty() {
			let start = read_number(&mut list)?;
			let held = read_number(&mut list)?;
			if held == 0 || start.checked_add(held)? > text_length {
				return None;
			}
			let end = pieces.length().checked_add(held)?;
			// One content, however often it repeats a text, is as long as it says.
			if end > length {
				return None;
			}
			pieces.ranges.push((start, held));
			pieces.ends.push(end);
			if pieces.too_many() {
				return None;
			}
		}
		(pieces.length() == length).then_some(pieces)
	}
}

fn write_number(mut number: u64, list: &mut Vec<u8>) {
	while number >= 128 {
		list.push(u8::try_from(number % 128).expect("seven bits") | 128);
		number /= 128;
	}
	list.push(u8::try_from(number).expect("seven bits"));
}

/// The number that a list begins with, taken out of it: `None` if the list ends in it, or it is
/// not in its shortest form or needs more than 64 bits.
fn read_number(list: &mut &[u8]) -> Option<u64> {
	let mut number = 0_u64;
	for at in 0..LONGEST_NUMBER {
		let byte = *list.get(at)?;
		let bits = u64::from(byte & 127);
		let shift = 7 * u32::try_from(at).expect("at most ten");
		if (bits << shift) >> shift != bits {
			return None;
		}
		number |= bits << shift;
		if byte < 128 {
			*list = &list[at + 1..];
			return (byte != 0 || at == 0).then_some(number);
		}
	}
	None
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn numbers_have_one_form() {
		for number in [0, 1, 127, 128, 300, 1 << 32, u64::MAX - 1, u64::MAX] {
			let mut list = Vec::new();
			write_number(number, &mut list);
			assert!(list.len() <= LONGEST_NUMBER);
			list.push(7);
			let mut left = &list[..];
			assert_eq!(read_number(&mut left), Some(number));
			assert_eq!(left, [7]);
			// One that ends too early is none.
			assert_eq!(read_number(&mut &list[..list.len() - 2]), None);
		}
		assert_eq!(read_number(&mut &[0x80, 0][..]), None, "longer than needed");
		let too_large = [0xff; 9].into_iter().chain([2]).collect::<Vec<u8>>();
		assert_eq!(read_number(&mut &too_large[..]), None);
		assert_eq!(read_number(&mut &[0xff; 11][..]), None);
	}

	#[test]
	fn ranges_that_go_on_are_one_and_a_slice_takes_what_it_covers() {
		let mut pieces = Pieces::default();
		for (start, length) in [(10, 5), (15, 5), (0, 0), (100, 3), (0, 10)] {
			pieces.push(start, length);
		}
		assert_eq!(pieces.ranges(), [(10, 10), (100, 3), (0, 10)]);
		assert_eq!(pieces.length(), 23);
		let slice = |start, length| pieces.slice(start, length).collect::<Vec<_>>();
		assert_eq!(slice(0, 23), pieces.ranges());
		assert_eq!(slice(4, 8), [(14, 6), (100, 2)]);
		assert_eq!(slice(10, 3), [(100, 3)]);
		assert_eq!(slice(12, 100), [(102, 1), (0, 10)]);
		assert_eq!(slice(23, 1), []);
		assert_eq!(slice(5, 0), []);
		let mut list = Vec::new();
		pieces.write(&mut list);
		assert_eq!(Pieces::read(&list, 23, 103), Some(pieces.clone()));
		assert_eq!(Pieces::read(&list, 23, 102), None, "past the text's end");
		assert_eq!(Pieces::read(&list, 22, 103), None);
		assert_eq!(Pieces::read(&list, 24, 103), None);
		assert_eq!(Pieces::read(&list[..list.len() - 1], 23, 103), None);
		assert_eq!(Pieces::read(&[5, 0], 0, 103), None, "a piece of no bytes");
		assert_eq!(Pieces::read(&[], 0, 0), Some(Pieces::default()));
		// As many as a content may have, and one more.
		let many = [2, 1].repeat(MAX_IN_PACK + 1);
		let most = MAX_IN_PACK as u64;
		assert!(Pieces::read(&many[2..], most, 3).is_some());
		assert!(Pieces::read(&many, most + 1, 3).is_none());
	}
}
