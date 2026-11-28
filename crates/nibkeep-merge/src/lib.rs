//! Three-way merges of text, and the diffs they are made of, alike on every replica.
//!
//! - [`merge`] merges the changes that two sides made to a text: by lines, then by words
//!   where lines clash. A change made alike on both sides counts once, and changes that
//!   overlap or touch clash. The result, [`Merged`], is the merged text in pieces, with the
//!   [`Clash`]es in place, which it can write between Git's conflict markers.
//! - [`diff`] finds the runs of tokens that differ between two sequences, as [`Hunk`]s, and
//!   [`unified`] writes the differences of two texts as `git diff` does.
//!
//! What a merge gives depends on its three texts alone, never on time or on the device, so
//! that every replica shows the same merge of the same edits. Its rules, its limits and its
//! test vectors are specified in `docs/spec/merge.md`. This crate does no I/O.

mod diff;
mod merge;
mod patch;

pub use diff::{Hunk, diff};
pub use merge::{Clash, Labels, Merged, Piece, Side, lines, merge};
pub use patch::unified;
