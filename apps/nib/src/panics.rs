//! What a panic prints, but for one that is no fault: on Android, the crates below iroh ask for
//! the Java VM of an app, to read the network's settings from it. A program that runs in a
//! shell has none; the crate that keeps it panics, and those crates catch that and do without.
//! Rust prints a panic's message before anything catches it, so each look for a relay would
//! print one.

use std::panic::PanicHookInfo;

/// What `ndk-context` panics with where no app gave the Java VM.
const NO_CONTEXT: &str = "android context was not initialized";

/// On Android, has a panic for want of an app's context print nothing, and every other print
/// what it did; elsewhere, does nothing. For a program with no Java VM, as it starts.
pub fn pass_over_missing_android_context() {
	if !cfg!(target_os = "android") {
		return;
	}
	let prints = std::panic::take_hook();
	std::panic::set_hook(Box::new(move |panic| {
		if !lacks_context(panic) {
			prints(panic);
		}
	}));
}

/// Whether a panic is the one of `ndk-context` that no app gave a context.
fn lacks_context(panic: &PanicHookInfo<'_>) -> bool {
	panic.payload_as_str() == Some(NO_CONTEXT)
		&& panic
			.location()
			.is_some_and(|location| location.file().contains("ndk-context"))
}

#[cfg(test)]
mod tests {
	use std::sync::{Arc, Mutex};

	use super::*;

	/// The same words from anywhere else are a fault, and print.
	#[test]
	fn a_panic_of_another_place_prints() {
		let seen = Arc::new(Mutex::new(Vec::new()));
		let before = std::panic::take_hook();
		let noted = Arc::clone(&seen);
		let this = std::thread::current().id();
		std::panic::set_hook(Box::new(move |panic| {
			if std::thread::current().id() == this {
				noted.lock().expect("locks").push(lacks_context(panic));
			}
		}));
		let caught = [NO_CONTEXT, "another"]
			.map(|text| std::panic::catch_unwind(|| panic!("{text}")).is_err());
		std::panic::set_hook(before);
		assert_eq!(caught, [true, true]);
		assert_eq!(*seen.lock().expect("locks"), [false, false]);
	}
}
