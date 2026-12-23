//! Where the files and folders of a space are, and what deleting one takes, as a set of
//! changes says (`docs/spec/files.md`): rules alone, which read the statements of a
//! [`State`](nibkeep_model::State) and ask of the log only which change builds on which.
//!
//! Every file and folder has one home, a folder or the top of its space, which a statement of
//! [`PARENT_FOLDER`](nibkeep_std::PARENT_FOLDER) names. A path is stored nowhere, so one
//! change renames, moves or deletes a folder, however much is in it.

mod contents;
mod folders;

use nibkeep_base::{ChangeId, EntityId, SpaceId, StatementId};

pub use contents::{AtPath, Contents, NoPath};
pub use folders::{Folders, Kind};

/// How many folders something may be in, one in another, and still have a path; and how many
/// a folder may be in for another to move into it.
pub const DEEPEST: usize = 256;

/// The top of a space, as a home or a place names it: the entity whose ID is the space's own.
/// It is only a name. Nothing that a statement says of it counts, so nothing moves, deletes or
/// merges the top.
#[must_use]
pub fn top(space: SpaceId) -> EntityId {
	EntityId::from_bytes(*space.as_bytes())
}

/// What the log knows of the changes that made the statements of a state.
pub trait Changes {
	/// Why reading failed.
	type Error;

	/// Whether the change `later` is `earlier`, or builds on it.
	///
	/// # Errors
	///
	/// Returns an error if the log cannot be read.
	fn builds_on(&self, later: ChangeId, earlier: ChangeId) -> Result<bool, Self::Error>;

	/// The change that a statement came from, which the change `purge` took away and stated
	/// again, if the log can tell.
	///
	/// # Errors
	///
	/// Returns an error if the log cannot be read.
	fn restated_from(
		&self,
		purge: ChangeId,
		statement: StatementId,
	) -> Result<Option<ChangeId>, Self::Error>;
}
