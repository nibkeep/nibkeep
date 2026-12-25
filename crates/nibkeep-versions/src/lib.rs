//! How the contents of a file's versions are put together: from the contents that whole
//! blobs hold, and what is new.
//!
//! - A [`Recipe`] says which ranges of which contents a version consists of, and holds its
//!   new text. [`RecipeReader`] reads the version from it.
//! - [`compare`] finds what of a new content older ones hold, from which its recipe is made.
//!
//! The form of a recipe is specified in `docs/spec/files.md`, section 5. How a program finds
//! what changed is its own choice. This crate does no I/O but through the readers it is given.

mod compare;
mod reader;
mod recipe;

pub use compare::{Base, Compared, NewText, compare};
pub use reader::RecipeReader;
pub use recipe::{MAX_PIECES, MAX_RECIPE_LEN, Piece, Recipe};
