//! What a program found damaged in a replica's log files and state files, so that one that can
//! repair them does, once it has the space alone ([technical design: checking and repair]): a
//! read in one program, such as an app, may find damage that the holder of the sync role, in
//! another, repairs. It is marked in the space's folder, in the file `damage`, until a repair
//! takes it away; where the mark cannot be written, this program keeps it in memory, by the
//! path of the space's log file.
//!
//! [technical design: checking and repair]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#97-checking-and-repair

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::marks;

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

/// The name of the mark in a space's folder.
const MARK: &str = "damage";

/// What the mark says of a damaged state file; anything else asks for the repair of the
/// log file, which makes the state file anew too.
const STATE: &[u8] = b"state";

/// What the mark says of a damaged log file.
const LOG: &[u8] = b"log";

/// What was found damaged and could not be marked, by the path of each space's log file.
static FOUND: Mutex<BTreeMap<PathBuf, Damage>> = Mutex::new(BTreeMap::new());

/// The mark of the space whose log file is at `log`.
fn mark_path(log: &Path) -> PathBuf {
	log.with_file_name(MARK)
}

/// What the mark of the space whose log file is at `log` says, if there is one. A mark that
/// says nothing clear, as one that a program wrote as it ended, asks for the larger repair.
fn marked(log: &Path) -> Option<Damage> {
	fs::read(mark_path(log)).ok().map(|said| {
		if said == STATE {
			Damage::State
		} else {
			Damage::Log
		}
	})
}

/// Notes that the space whose log file is at `log` was found damaged so: in its mark, which
/// a damaged state file never writes over, or, if it cannot be written, in memory.
pub(crate) fn note(log: &Path, damage: Damage) {
	if marked(log).is_some_and(|marked| marked >= damage) {
		return;
	}
	let path = mark_path(log);
	let written = match damage {
		Damage::Log => marks::replace(&path, LOG),
		// Only where there is none, so that a damaged log file that another program marked
		// meanwhile stays marked.
		Damage::State => OpenOptions::new()
			.write(true)
			.create_new(true)
			.open(&path)
			.and_then(|mut file| file.write_all(STATE)),
	};
	if written.is_err() {
		let mut found = FOUND
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		let noted = found.entry(log.to_owned()).or_insert(damage);
		*noted = (*noted).max(damage);
	}
}

/// Forgets what was found damaged in the space whose log file is at `log`, once `repaired`
/// is made good: a repaired log file takes a damaged state file with it, but a state file
/// made anew leaves a damaged log file noted. Only a program that has the space alone
/// repairs it, so no other writes a mark meanwhile.
pub(crate) fn forget(log: &Path, repaired: Damage) {
	if marked(log).is_some_and(|marked| marked <= repaired) {
		let _ = fs::remove_file(mark_path(log));
	}
	let mut found = FOUND
		.lock()
		.unwrap_or_else(std::sync::PoisonError::into_inner);
	if found.get(log).is_some_and(|noted| *noted <= repaired) {
		found.remove(log);
	}
}

/// What this program or another found damaged in the space whose log file is at `log`, and
/// was not repaired yet, if anything.
#[must_use]
pub fn found_damaged(log: &Path) -> Option<Damage> {
	let noted = FOUND
		.lock()
		.unwrap_or_else(std::sync::PoisonError::into_inner)
		.get(log)
		.copied();
	marked(log).max(noted)
}
