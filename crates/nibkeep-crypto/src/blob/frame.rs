//! Small contents compressed whole, each into one Zstandard frame, as a recipe is before it
//! is sealed.

use zstd::bulk;
use zstd::zstd_safe::{find_frame_compressed_size, get_dict_id_from_frame, get_frame_content_size};

use super::blocks::{FRAME, LEVEL};

/// Compresses `bytes` into one frame, which states their length; `None` if that is no
/// shorter.
#[must_use]
pub fn compress(bytes: &[u8]) -> Option<Vec<u8>> {
	bulk::compress(bytes, LEVEL)
		.ok()
		.filter(|frame| frame.len() < bytes.len())
}

/// The content of a frame that [`compress`] made; `None` if it is not one frame that states a
/// length of at most `most` bytes, names no dictionary and holds as much as it states.
#[must_use]
pub fn decompress(frame: &[u8], most: usize) -> Option<Vec<u8>> {
	if !frame.starts_with(&FRAME)
		|| find_frame_compressed_size(frame) != Ok(frame.len())
		|| get_dict_id_from_frame(frame).is_some()
	{
		return None;
	}
	let length = usize::try_from(get_frame_content_size(frame).ok()??).ok()?;
	if length > most {
		return None;
	}
	bulk::decompress(frame, length)
		.ok()
		.filter(|content| content.len() == length)
}
