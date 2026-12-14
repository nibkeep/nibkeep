//! The number of a secret's copy on macOS, which goes beside the text that `arboard` copied,
//! as its own mark for clipboard histories does.

use objc2_app_kit::NSPasteboard;
use objc2_foundation::NSString;

/// The type of pasteboard data that holds the number of a secret's copy.
const NUMBER: &str = "org.nibkeep.copy-number";

/// Numbers the secret just copied to `pasteboard`, and returns its number, if it could be put
/// beside it: the pasteboard's count of changes, which it tells for no later copy.
pub(super) fn number_copy(pasteboard: &NSPasteboard) -> Option<isize> {
	let number = pasteboard.changeCount();
	pasteboard
		.setString_forType(
			&NSString::from_str(&number.to_string()),
			&NSString::from_str(NUMBER),
		)
		.then_some(number)
}

/// The number of the secret's copy on `pasteboard`, if what it holds carries one.
pub(super) fn copy_number(pasteboard: &NSPasteboard) -> Option<isize> {
	let number = pasteboard.stringForType(&NSString::from_str(NUMBER))?;
	number.to_string().parse().ok()
}

#[cfg(test)]
mod tests {
	use super::*;

	/// On a pasteboard of its own, never the person's.
	#[test]
	fn each_copy_has_a_number_of_its_own_which_goes_with_it() {
		let pasteboard = NSPasteboard::pasteboardWithUniqueName();
		let copy = || {
			pasteboard.clearContents();
			let text = NSString::from_str("public.utf8-plain-text");
			assert!(pasteboard.setString_forType(&NSString::from_str("hunter2"), &text));
		};
		copy();
		let first = number_copy(&pasteboard);
		assert!(first.is_some());
		assert_eq!(copy_number(&pasteboard), first);
		// The same text, put back by a program that gives it no number.
		copy();
		assert_eq!(copy_number(&pasteboard), None);
		let second = number_copy(&pasteboard);
		assert!(second.is_some());
		assert_ne!(second, first);
	}
}
