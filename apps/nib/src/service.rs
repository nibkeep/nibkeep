//! What `nibsync --service` writes to its log, as plain lines for the system's journal: the
//! words of `nib sync --serve` for what the holder does, and its own for the rest
//! ([technical design](https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#106-syncing-from-login)).

use std::path::Path;

use nibkeep_node::service::{Ended, Event};
use nibkeep_node::{Held, KeysError, NodeError};

use crate::output;

/// What the service tells of an event, as lines, each ending in a line feed; empty for an
/// event it says nothing of. `folder` is the library's, which holds it in `.nib`.
#[must_use]
pub fn event_text(event: &Event<'_>, folder: &Path) -> String {
	match event {
		Event::NotOpened { error, again } => format!(
			"Cannot open the library in {}: {}. Trying again in {} s.\n",
			folder.display(),
			why_not_opened(error),
			again.as_secs().max(1)
		),
		Event::State(state) => match (state.holding, &state.failed) {
			(true, _) => "Syncing the library with your other devices.\n".to_owned(),
			(false, Some(failed)) => {
				format!("Syncing stopped: {failed}. Trying again in 10 s.\n")
			}
			(false, None) => {
				"Another program syncs this library; nibsync takes over when it ends.\n".to_owned()
			}
		},
		Event::Held(Held::Started {
			port,
			refused: None,
		}) => port.map_or_else(
			|| "Taking connections.\n".to_owned(),
			|port| format!("Taking connections at UDP port {port}.\n"),
		),
		// The service ends, and says why.
		Event::Held(Held::Started { .. }) => String::new(),
		Event::Held(held) => {
			let mut text = Vec::new();
			let _ = output::held(held, false, &mut text);
			String::from_utf8_lossy(&text).into_owned()
		}
	}
}

/// Why the library could not be opened, in the words of a key file, which the engine's own
/// errors name a passphrase.
fn why_not_opened(error: &NodeError) -> String {
	match error {
		NodeError::Keys(KeysError::WrongPassphrase) => {
			"the key file does not unlock its keys, or its keys were changed".to_owned()
		}
		NodeError::Keys(KeysError::WrongUnlocker) => {
			"its keys are in a platform's keystore, not under a key file; nib init --key-file makes a library that a key file unlocks".to_owned()
		}
		error => error.to_string(),
	}
}

/// What the service says as it ends.
#[must_use]
pub fn ended_text(ended: &Ended) -> String {
	match ended {
		Ended::Stopped => "Stopped.\n".to_owned(),
		Ended::PortTaken { port, why } => format!(
			"The UDP port {port} cannot be used ({why}). The router forwards one port to this computer, so nibsync takes no other: stop the program that has it, or give nibsync another port with --port, and forward that one.\n"
		),
	}
}
