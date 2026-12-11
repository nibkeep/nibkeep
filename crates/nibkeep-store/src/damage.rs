//! What this program found damaged in a replica's log files and state files, so that a part
//! of it that can repair them does, once it has the space alone ([technical design: checking
//! and repair]): a read in one part of a program, such as a sync, may find damage that the
//! holder of the sync role, in another, repairs. It is kept in memory, by the path of the
//! space's log file, until a repair takes it away.
//!
//! [technical design: checking and repair]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#97-checking-and-repair

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// What was found damaged in a space: its state file, which is made anew from the log file,
/// or its log file, which is repaired, as [`crate::StoredLog::repair`] says, and its state
/// file with it. A damaged log file outweighs a damaged state file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Damage {
	/// The state file.
	State,
	/// The log file.
	Log,
}

/// What was found damaged, by the path of each space's log file.
static FOUND: Mutex<BTreeMap<PathBuf, Damage>> = Mutex::new(BTreeMap::new());

/// Notes that the space whose log file is at `log` was found damaged so.
pub(crate) fn note(log: &Path, damage: Damage) {
	let mut found = FOUND
		.lock()
		.unwrap_or_else(std::sync::PoisonError::into_inner);
	let noted = found.entry(log.to_owned()).or_insert(damage);
	*noted = (*noted).max(damage);
}

/// Forgets what was found damaged in the space whose log file is at `log`, once `repaired`
/// is made good: a repaired log file takes a damaged state file with it, but a state file
/// made anew leaves a damaged log file noted.
pub(crate) fn forget(log: &Path, repaired: Damage) {
	let mut found = FOUND
		.lock()
		.unwrap_or_else(std::sync::PoisonError::into_inner);
	if found.get(log).is_some_and(|noted| *noted <= repaired) {
		found.remove(log);
	}
}

/// What this program found damaged in the space whose log file is at `log`, and has not
/// repaired yet, if anything.
#[must_use]
pub fn found_damaged(log: &Path) -> Option<Damage> {
	FOUND
		.lock()
		.unwrap_or_else(std::sync::PoisonError::into_inner)
		.get(log)
		.copied()
}
