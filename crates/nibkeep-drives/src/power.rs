//! Whether the computer runs on its battery, by `GetSystemPowerStatus`.

use windows_sys::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};

/// What `ACLineStatus` says of a computer that runs on its battery: 1 says that it does not, and
/// 255 that Windows cannot tell.
const OFFLINE: u8 = 0;

/// Whether the computer runs on its battery now: not if it has none, or if Windows cannot tell.
#[must_use]
pub fn on_battery() -> bool {
	let mut status = SYSTEM_POWER_STATUS::default();
	// SAFETY: `status` is a `SYSTEM_POWER_STATUS`, which the call fills and keeps no pointer to.
	let done = unsafe { GetSystemPowerStatus(&raw mut status) };
	done != 0 && status.ACLineStatus == OFFLINE
}
