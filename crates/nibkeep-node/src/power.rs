//! Whether this computer runs on its battery, so that work that can wait does.

/// Whether this computer runs on its battery now: not if it has none, or if that cannot be told.
#[cfg(windows)]
pub(crate) fn on_battery() -> bool {
	nibkeep_drives::on_battery()
}

/// Whether this computer runs on its battery now: not if it has none, or if that cannot be told.
#[cfg(target_os = "macos")]
pub(crate) fn on_battery() -> bool {
	let told = crate::programs::command(std::path::Path::new("/usr/bin/pmset"))
		.and_then(|mut command| command.args(["-g", "batt"]).output());
	told.is_ok_and(|told| draws_from_battery(&String::from_utf8_lossy(&told.stdout)))
}

/// Whether this computer runs on its battery now: not if it has none, or if that cannot be told.
#[cfg(not(any(windows, target_os = "macos")))]
pub(crate) fn on_battery() -> bool {
	discharges(std::path::Path::new("/sys/class/power_supply"))
}

/// What `pmset -g batt` says first: `Now drawing from 'Battery Power'`, or `'AC Power'`.
#[cfg(any(test, target_os = "macos"))]
fn draws_from_battery(told: &str) -> bool {
	(told.lines().next()).is_some_and(|line| line.contains("'Battery Power'"))
}

/// Whether a battery of the computer itself, of those that Linux lists in `folder`, gives power,
/// not one of a mouse or a headset, whose scope says that it is a device's.
#[cfg(any(test, not(any(windows, target_os = "macos"))))]
fn discharges(folder: &std::path::Path) -> bool {
	let Ok(supplies) = std::fs::read_dir(folder) else {
		return false;
	};
	supplies.flatten().any(|supply| {
		let says = |what: &str| std::fs::read_to_string(supply.path().join(what));
		says("type").is_ok_and(|kind| kind.trim() == "Battery")
			&& says("status").is_ok_and(|status| status.trim() == "Discharging")
			&& !says("scope").is_ok_and(|scope| scope.trim() == "Device")
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_battery_is_told_from_mains_and_from_a_mouse() {
		let folder = nibkeep_testkit::empty_directory(std::env::temp_dir(), "nibkeep power");
		let supply = |name: &str, says: &[(&str, &str)]| {
			let of = folder.join(name);
			std::fs::create_dir_all(&of).expect("makes a folder");
			for (what, value) in says {
				std::fs::write(of.join(what), format!("{value}\n")).expect("writes");
			}
		};
		assert!(!discharges(&folder), "it has no battery");
		assert!(!discharges(&folder.join("none")));
		supply("AC", &[("type", "Mains"), ("online", "0")]);
		let mouse = [
			("type", "Battery"),
			("status", "Discharging"),
			("scope", "Device"),
		];
		supply("hidpp_battery_0", &mouse);
		supply("BAT0", &[("type", "Battery"), ("status", "Charging")]);
		assert!(!discharges(&folder));
		supply("BAT0", &[("status", "Discharging")]);
		assert!(discharges(&folder));
	}

	#[test]
	fn what_macos_says_tells_a_battery_from_mains() {
		let battery =
			"Now drawing from 'Battery Power'\n -InternalBattery-0 (id=1)\t85%; discharging";
		assert!(draws_from_battery(battery));
		let mains = "Now drawing from 'AC Power'\n -InternalBattery-0 (id=1)\t85%; charging";
		assert!(!draws_from_battery(mains));
		assert!(!draws_from_battery(""));
	}

	#[test]
	fn this_computer_tells() {
		// Whatever it says: that it can be asked.
		let _ = on_battery();
	}
}
