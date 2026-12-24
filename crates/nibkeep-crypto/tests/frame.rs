//! Small contents compressed whole, into one frame that states their length.

use std::io::Write as _;

use nibkeep_base::Hash;
use nibkeep_crypto::{compress, decompress};

#[test]
fn a_content_is_compressed_only_where_that_makes_it_shorter() {
	let words = b"the same words, ".repeat(100);
	let frame = compress(&words).expect("shorter");
	assert!(frame.len() < 60, "{}", frame.len());
	assert_eq!(decompress(&frame, words.len()), Some(words));
	let digests: Vec<u8> = (0..30_u8)
		.flat_map(|index| Hash::of(&[index]).digest().to_vec())
		.collect();
	assert_eq!(compress(&digests), None);
	assert_eq!(compress(b""), None);
}

#[test]
fn what_is_not_one_frame_that_states_its_length_does_not_open() {
	let words = b"the same words, ".repeat(100);
	let frame = compress(&words).expect("shorter");
	assert_eq!(
		decompress(&frame, words.len() - 1),
		None,
		"longer than asked"
	);
	assert_eq!(decompress(&frame[..frame.len() - 1], words.len()), None);
	assert_eq!(decompress(&[], 10), None);
	assert_eq!(decompress(&words, words.len()), None);
	// Another frame after it, one to pass over before it, or a byte more.
	let twice = [frame.as_slice(), &frame].concat();
	assert_eq!(decompress(&twice, 2 * words.len()), None);
	let passed = [&[0x50, 0x2a, 0x4d, 0x18, 0, 0, 0, 0], frame.as_slice()].concat();
	assert_eq!(decompress(&passed, words.len()), None);
	let longer = [frame.as_slice(), &[0]].concat();
	assert_eq!(decompress(&longer, words.len()), None);
	// One written as a stream does not say how long its content is.
	let mut stream = zstd::Encoder::new(Vec::new(), 3).expect("starts");
	stream.write_all(&words).expect("compresses");
	let stream = stream.finish().expect("ends");
	assert_eq!(decompress(&stream, words.len()), None);
}
