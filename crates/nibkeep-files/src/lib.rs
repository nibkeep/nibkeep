//! Where the files and folders of a space are, what deleting one takes, what a commit names,
//! and which versions a pack covers, as a set of changes says (`docs/spec/files.md`): rules alone, which read the statements of a
//! [`State`](nibkeep_model::State) and ask of the log only which change builds on which.
//!
//! Every file and folder has one home, a folder or the top of its space, which a statement of
//! [`PARENT_FOLDER`](nibkeep_std::PARENT_FOLDER) names. A path is stored nowhere, so one
//! change renames, moves or deletes a folder, however much is in it.

mod apart;
mod changes;
mod commits;
mod contents;
mod folders;
mod gone;
mod packs;
mod view;

use nibkeep_base::{EntityId, SpaceId};

pub use apart::{FileBeside, SETTLED_APART, SettledApart, free_name, marked};
pub use changes::{ChangeSet, Changes, stated_by};
pub use commits::{Commit, Commits, name_of_change, named_change};
pub use contents::{AtPath, Contents, Listing, NoPath};
pub use folders::{Folders, Kind};
pub use gone::{Gone, Notes, Standing, Touched, concerns, reconsider};
pub use packs::{PackOf, Start, holding, packs_of, start_of};
pub use view::View;

/// How many folders something may be in, one in another, and still have a path; and how many
/// a folder may be in for another to move into it, or into one that is moved into it.
pub const DEEPEST: usize = 256;

/// How long a path in a folder may be, in bytes: longer than any system's limit.
pub const LONGEST_PATH: usize = 4_096;

/// The top of a space, as a home or a place names it: the entity whose ID is the space's own.
/// It is only a name. Nothing that a statement says of it counts, so nothing moves, deletes or
/// merges the top.
#[must_use]
pub fn top(space: SpaceId) -> EntityId {
	EntityId::from_bytes(*space.as_bytes())
}
