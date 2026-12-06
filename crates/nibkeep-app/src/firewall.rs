//! What of the firewall may keep the person's other devices from reaching this computer, as
//! `nib` notes it: on Windows, a home network that Windows counts as public or as a
//! domain's, where NibKeep's rule does not apply, and a rule that blocks the app's program
//! or the `nibsync` beside it. A sync, adding a device or a join asks Windows only once it
//! found none of the other devices, as asking takes a second or two. Elsewhere there is
//! nothing to ask.
//!
//! The answer is data, for the app to word: a list of `{"kind": "public_network", "name":
//! …}`, `{"kind": "domain_network", "name": …}` and `{"kind": "program", "path": …}`.

use std::sync::Mutex;

use nibkeep_node::NodeError;
use nibkeep_node::at_login::FirewallBlock;
use serde_json::{Value as Json, json};

use crate::{Failure, locked};

/// What every check answers, as a test set it with [`fake`]; `None`, they ask.
static FAKE: Mutex<Option<Vec<FirewallBlock>>> = Mutex::new(None);

/// For tests, which keep away from the computer's firewall: has every check started from
/// now on answer `blocks`, at once, or with `None`, ask again.
pub fn fake(blocks: Option<Vec<FirewallBlock>>) {
	*locked(&FAKE) = blocks;
}

/// A check of what of the firewall may keep the other devices out: its answer, or `None`
/// until it is read, when it asks.
#[derive(Debug)]
pub struct Check(Option<Vec<FirewallBlock>>);

impl Check {
	/// Starts a check, which asks Windows only once it is read, and leaves nothing running
	/// if it is not: of the app's own program and the `nibsync` beside it, if it ships one.
	/// As a test faked it, the answer is known at once.
	#[must_use]
	pub fn start() -> Self {
		Self(locked(&FAKE).clone())
	}

	/// A check whose answer is `blocks`.
	#[must_use]
	pub fn answered(blocks: Vec<FirewallBlock>) -> Self {
		Self(Some(blocks))
	}

	/// The answer, asked now if it is not known: none if asking failed, or off Windows.
	#[must_use]
	pub fn blocks(self) -> Vec<FirewallBlock> {
		self.0.unwrap_or_else(asked)
	}

	/// The answer as JSON, asked now if it is not known.
	#[must_use]
	pub fn answer(self) -> Json {
		answer(&self.blocks())
	}

	/// The failure that `error` comes to: if it says that none of the other devices was
	/// found, one that says what of the firewall may keep them out, as this check answers;
	/// otherwise the engine's, without asking.
	#[must_use]
	pub fn failure(self, error: NodeError) -> Failure {
		if found_none(&error) {
			Failure::FoundNone {
				firewall: self.blocks(),
				error,
			}
		} else {
			error.into()
		}
	}
}

/// Whether `error` says that adding a device, inviting or joining found none on the
/// network, which a firewall may cause: no device showed the code, or none came while this
/// one showed it.
#[must_use]
pub fn found_none(error: &NodeError) -> bool {
	matches!(
		error,
		NodeError::NoSponsor | NodeError::PairingExpired | NodeError::InvitationExpired
	)
}

/// What of the firewall may keep the other devices out, as JSON, each as the module says.
#[must_use]
pub fn answer(blocks: &[FirewallBlock]) -> Json {
	blocks
		.iter()
		.map(|block| match block {
			FirewallBlock::PublicNetwork(name) => json!({"kind": "public_network", "name": name}),
			FirewallBlock::DomainNetwork(name) => json!({"kind": "domain_network", "name": name}),
			FirewallBlock::Program(path) => {
				json!({"kind": "program", "path": path.to_string_lossy()})
			}
		})
		.collect()
}

/// What Windows answers of the app's programs, as [`Check::blocks`] asks: none elsewhere.
fn asked() -> Vec<FirewallBlock> {
	#[cfg(windows)]
	{
		nibkeep_node::at_login::firewall::blocks(&programs())
	}
	#[cfg(not(windows))]
	Vec::new()
}

/// The programs that the other devices reach here: the app's own, and the `nibsync` beside
/// it, if it ships one, which syncs from login.
#[cfg(windows)]
fn programs() -> Vec<std::path::PathBuf> {
	let Ok(own) = std::env::current_exe() else {
		return Vec::new();
	};
	let name = format!(
		"{}{}",
		nibkeep_node::at_login::SERVICE_PROGRAM,
		std::env::consts::EXE_SUFFIX
	);
	let service = own.with_file_name(name);
	let mut programs = vec![own];
	if service.is_file() {
		programs.push(service);
	}
	programs
}

#[cfg(test)]
mod tests {
	use nibkeep_node::NodeError;
	use nibkeep_node::at_login::FirewallBlock;
	use serde_json::json;

	use super::{Check, answer};
	use crate::Failure;

	#[test]
	fn a_check_asks_nothing_until_it_is_read() {
		// Started as a sync starts, and dropped when it found a device: nothing was asked,
		// so no PowerShell is left running when the app ends. The crate's unit tests fake
		// no answer, so this check would ask Windows if it were read.
		assert_eq!(Check::start().0, None);
	}

	#[test]
	fn firewall_blocks_are_data_for_the_app_to_word() {
		let blocks = vec![
			FirewallBlock::PublicNetwork("Дом".to_owned()),
			FirewallBlock::DomainNetwork("Office".to_owned()),
			FirewallBlock::Program(r"C:\Apps\nibsync.exe".into()),
		];
		assert_eq!(
			answer(&blocks),
			json!([
				{"kind": "public_network", "name": "Дом"},
				{"kind": "domain_network", "name": "Office"},
				{"kind": "program", "path": r"C:\Apps\nibsync.exe"},
			])
		);
		assert_eq!(answer(&[]), json!([]));
	}

	#[test]
	fn firewall_blocks_go_with_a_failure_that_found_no_device_alone() {
		let blocks = || vec![FirewallBlock::PublicNetwork("Home".to_owned())];
		for error in [
			NodeError::NoSponsor,
			NodeError::PairingExpired,
			NodeError::InvitationExpired,
		] {
			let message = error.to_string();
			let failure = Check::answered(blocks()).failure(error);
			assert!(matches!(failure, Failure::FoundNone { .. }), "{failure:?}");
			assert_eq!(
				failure.answer(),
				json!({
					"error": message,
					"kind": "engine",
					"firewall": [{"kind": "public_network", "name": "Home"}],
				})
			);
		}
		// Nothing blocks: the answer is the engine's, as before.
		assert_eq!(
			Check::answered(Vec::new())
				.failure(NodeError::NoSponsor)
				.answer(),
			Failure::Node(NodeError::NoSponsor).answer()
		);
		// Another failure is no firewall's doing.
		assert_eq!(
			Check::answered(blocks())
				.failure(NodeError::NoOtherReplicas)
				.answer(),
			Failure::Node(NodeError::NoOtherReplicas).answer()
		);
	}
}
