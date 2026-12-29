//! The log of a NibKeep space: signed changes linked by their hashes, with payloads sealed
//! under keys of their own; the current state and the earlier states they build; ordered
//! lists; and the log as a relay keeps it, without the space's keys.
//!
//! The formats and rules are specified in `docs/spec/log.md`.

mod account;
mod change;
pub mod drafts;
mod error;
mod header;
pub mod history;
mod keys;
pub mod list;
mod log;
mod payload;
mod recipe;

pub use account::{AccountPage, BackupHead, DeviceRole, Head, MAX_PAGE_LEN, PageBody, PageKind};
pub use change::{
	Change, ChangeId, ChangeParts, Draft, Kind, Parcel, Purges, Restores, SealedPayload,
	WrappedChangeKey,
};
pub use error::LogError;
pub use header::{
	HeaderLog, HeaderReceived, HeaderStatus, HeaderStore, HeaderVerdict, MAX_WAIT_MILLIS,
	MAX_WAITING_PER_UPLOADER, MemoryHeaderStore, PayloadFate, Rejection, Uploader, WaitingChange,
};
pub use history::{
	Accepted, BlobKeys, History, MemoryHistory, Status, Summary, next_of_author_one_by_one,
};
pub use keys::{BlobKey, Claim, KeyOf, Says, SpaceKeys, WrappedBlobKey, WrappedKey};
pub use log::{
	Destroyed, Forged, Kept, Log, PurgedBy, RULES, Received, Review, SaidOfBlob, SpaceState,
};
pub use payload::{Payload, Restated};
pub use recipe::{MAX_RECIPE_LEN, RecipeName, SealedRecipe};
