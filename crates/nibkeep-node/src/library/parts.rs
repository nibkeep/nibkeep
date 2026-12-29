//! The parts of sealed blobs that transfers through `nibkeep/blob/1` left as they stopped,
//! which the next transfer goes on from, and which go once they are of no more use
//! ([Blobs: parts that stop](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/blob.md#4-parts-that-stop)).

use std::time::UNIX_EPOCH;

use super::Library;
use crate::NodeError;

/// How long a part that nothing writes to stays, in milliseconds: 7 days.
const PART_KEPT: u64 = 7 * 24 * 3_600 * 1_000;

impl Library {
	/// Deletes the parts of sealed blobs that are of no more use: of a blob that the replica
	/// holds, of one that no space of it holds a wrapped key for, and any that nothing was
	/// written to for 7 days, as `now`, the wall clock in milliseconds, tells; none that a
	/// program writes now. Returns how many it deleted.
	///
	/// # Errors
	///
	/// Returns an error if the parts cannot be listed, or one cannot be deleted.
	pub fn drop_stale_parts(&self, now: u64) -> Result<usize, NodeError> {
		let replica = self.directory();
		let parts = nibkeep_store::parts(replica).map_err(NodeError::file(replica))?;
		let mut dropped = 0;
		for (sealed, written) in parts {
			let written = written.duration_since(UNIX_EPOCH).map_or(0, |since| {
				u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
			});
			let old = now.saturating_sub(written) >= PART_KEPT;
			let spaces = || self.spaces.values().map(|open| &open.stored);
			let held = spaces().any(|stored| stored.holds_sealed(&sealed));
			let mut keyed = false;
			for stored in spaces() {
				keyed = keyed || stored.log().has_blob_key(&sealed)?;
			}
			if (old || held || !keyed)
				&& nibkeep_store::drop_part(replica, &sealed).map_err(NodeError::file(replica))?
			{
				dropped += 1;
			}
		}
		Ok(dropped)
	}
}
