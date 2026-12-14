//! A secret's copy on Windows: the text, the marks that keep it out of clipboard histories,
//! and the copy's number, put on the clipboard in one go. `arboard` closes the clipboard once
//! the text and its marks are there, and a program that watches the clipboard may then hold it
//! when the number is to follow.

use clipboard_win::{Clipboard, ErrorCode, SysResult, is_format_avail, raw, register_format};

use super::ClipboardError;

/// The formats that keep a copy out of clipboard histories and cloud clipboards, each holding
/// a zero ([Windows' documentation]).
///
/// [Windows' documentation]: https://learn.microsoft.com/en-us/windows/win32/dataxchg/clipboard-formats#cloud-clipboard-and-clipboard-history-formats
const KEPT_OUT: [&str; 3] = [
	"ExcludeClipboardContentFromMonitorProcessing",
	"CanUploadToCloudClipboard",
	"CanIncludeInClipboardHistory",
];

/// The format that holds the number of a secret's copy.
const NUMBER: &str = "NibKeep copy number";

/// How many times more to try to open the clipboard, 5 ms apart, while another program holds
/// it.
const ATTEMPTS: usize = 10;

/// Copies a secret, and returns the number of the copy, if it could be put beside it: what
/// Windows' counter of the clipboard's changes told then, which it tells for no later copy.
pub(super) fn copy_secret(text: &str) -> Result<Option<u32>, ClipboardError> {
	let _open = open()?;
	raw::set_string(text).map_err(failed)?;
	for format in KEPT_OUT {
		if let Err(error) = add(format, &0_u32.to_ne_bytes()) {
			// Better no copy than one that a history keeps.
			let _ = raw::empty();
			return Err(failed(error));
		}
	}
	let number = raw::seq_num().map(u32::from);
	Ok(number.filter(|number| add(NUMBER, &number.to_ne_bytes()).is_ok()))
}

/// The number of the secret's copy on the clipboard, if what it holds carries one.
pub(super) fn copy_number() -> Result<Option<u32>, ClipboardError> {
	let Some(format) = register_format(NUMBER) else {
		return Ok(None);
	};
	if !is_format_avail(format.get()) {
		return Ok(None);
	}
	let _open = open()?;
	let mut number = [0; size_of::<u32>()];
	let read = raw::get(format.get(), &mut number);
	Ok((read == Ok(number.len())).then(|| u32::from_ne_bytes(number)))
}

/// Opens the clipboard, until what is returned goes.
fn open() -> Result<Clipboard, ClipboardError> {
	Clipboard::new_attempts(ATTEMPTS)
		.map_err(|_| ClipboardError::new(arboard::Error::ClipboardOccupied.to_string()))
}

/// Puts data beside what is on the clipboard, which is open, in the format named so.
fn add(format: &str, data: &[u8]) -> SysResult<()> {
	let format = register_format(format).ok_or_else(ErrorCode::last_system)?;
	raw::set_without_clear(format.get(), data)
}

fn failed(error: ErrorCode) -> ClipboardError {
	ClipboardError::new(error.to_string())
}
