//! How the contents of a file's versions are put together: from the contents that whole
//! blobs hold, and what is new.
//!
//! - A [`Recipe`] says which ranges of which contents a version consists of, and holds its
//!   new text. [`RecipeReader`] reads the version from it.
//! - [`compare`] finds what of a new content older ones hold, from which its recipe is made.
//! - A [`Pack`] holds the contents of many versions together, each piece of their text once.
//!   [`Packing`] makes one.
//!
//! The forms of a recipe and a pack are specified in `docs/spec/files.md`, sections 5 and 6. How a program finds
//! what changed is its own choice. This crate does no I/O but through the readers it is given.

mod compare;
mod pack;
mod packing;
mod pieces;
mod reader;
mod recipe;

pub use compare::{Base, Compared, NewText, compare};
pub use pack::{Comparing, MAX_CONTENTS, MAX_LISTS_LEN, Pack};
pub use packing::{Added, Packed, Packing};
pub use reader::RecipeReader;
pub use recipe::{MAX_PIECES, MAX_RECIPE_LEN, Piece, Recipe};
