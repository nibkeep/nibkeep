//! Where a command prints: on a terminal, no text makes the terminal act.

use std::io::{self, Write};

/// What a command prints to. On a terminal, the characters of the text that the terminal
/// would act on show as escapes, as a file, a message or a name that another device wrote
/// may hold them: to set the clipboard or the window's title, or to rewrite what the person
/// reads. Only [`Printer::code`] writes a code for the terminal. What another program reads
/// stays as it is.
pub(crate) struct Printer<'a> {
	inner: &'a mut dyn Write,
	on_terminal: bool,
	/// Whether the text so far ends in a carriage return that is not written yet: what
	/// follows tells whether it ends a line. One that nothing follows is never written.
	returned: bool,
}

impl<'a> Printer<'a> {
	/// Prints to `inner`, which is a terminal if `on_terminal`.
	pub(crate) fn new(inner: &'a mut dyn Write, on_terminal: bool) -> Self {
		Self {
			inner,
			on_terminal,
			returned: false,
		}
	}

	/// Writes a code of `nib`'s own, such as one that starts a color, for the terminal to act
	/// on.
	pub(crate) fn code(&mut self, code: &'static str) -> io::Result<()> {
		self.show_return()?;
		self.inner.write_all(code.as_bytes())
	}

	/// Shows the carriage return that the text so far ends in, if it does, as it ends no line.
	fn show_return(&mut self) -> io::Result<()> {
		if std::mem::take(&mut self.returned) {
			write!(self.inner, "{}", '\r'.escape_debug())?;
		}
		Ok(())
	}

	/// Writes text to the terminal.
	fn show(&mut self, text: &str) -> io::Result<()> {
		let mut from = 0;
		for (at, character) in text.char_indices() {
			if self.returned {
				if character == '\n' {
					self.returned = false;
					self.inner.write_all(b"\r")?;
				} else {
					self.show_return()?;
				}
			}
			if acts(character) {
				self.inner.write_all(&text.as_bytes()[from..at])?;
				from = at + character.len_utf8();
				if character == '\r' {
					self.returned = true;
				} else {
					write!(self.inner, "{}", character.escape_debug())?;
				}
			}
		}
		self.inner.write_all(&text.as_bytes()[from..])
	}
}

impl Write for Printer<'_> {
	fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
		if !self.on_terminal {
			return self.inner.write(bytes);
		}
		for chunk in bytes.utf8_chunks() {
			self.show(chunk.valid())?;
			if !chunk.invalid().is_empty() {
				self.show("\u{fffd}")?;
			}
		}
		Ok(bytes.len())
	}

	fn flush(&mut self) -> io::Result<()> {
		self.inner.flush()
	}
}

/// Whether a terminal acts on a character rather than showing it: every control character but
/// a line break and a tab, and those that reorder the text around them, which could show a
/// line other than it is. Marks and joiners that only choose how the characters beside them
/// look stay, as Persian, Hebrew and emoji need them.
fn acts(character: char) -> bool {
	(character.is_control() && !matches!(character, '\n' | '\t'))
		|| matches!(character, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

#[cfg(test)]
mod tests {
	use super::*;

	/// What a terminal, or another program, gets of text written in `parts`.
	fn printed(parts: &[&[u8]], on_terminal: bool) -> Vec<u8> {
		let mut output = Vec::new();
		let mut printer = Printer::new(&mut output, on_terminal);
		for part in parts {
			printer.write_all(part).expect("writes");
		}
		output
	}

	#[test]
	fn a_program_gets_every_byte_as_it_is() {
		let parts: [&[u8]; 3] = [b"a\x1b[2J\r", b"b\r\n\xff", "\u{9b}\u{202e}".as_bytes()];
		assert_eq!(printed(&parts, false), parts.concat());
	}

	#[test]
	fn every_character_that_a_terminal_acts_on_shows() {
		let text = "\0\u{7}\u{8}\u{b}\u{c}\u{1b}\u{7f}\u{85}\u{9b}\u{202a}\u{202e}\u{2066}\u{2069}";
		let shown = printed(&[text.as_bytes()], true);
		assert_eq!(
			String::from_utf8(shown).expect("UTF-8"),
			"\\0\\u{7}\\u{8}\\u{b}\\u{c}\\u{1b}\\u{7f}\\u{85}\\u{9b}\
			 \\u{202a}\\u{202e}\\u{2066}\\u{2069}"
		);
		// No text, whatever it holds, ends a line or a tab stop otherwise than it did.
		assert_eq!(printed(&[b"a\tb\n\nc"], true), b"a\tb\n\nc");
		// Bytes that are no text show that there were some.
		assert_eq!(printed(&[b"a\x9bb"], true), "a\u{fffd}b".as_bytes());
	}

	#[test]
	fn a_carriage_return_passes_only_where_it_ends_a_line() {
		let cases: [(&[&[u8]], &[u8]); 6] = [
			(&[b"a\r\nb"], b"a\r\nb"),
			(&[b"a\rb"], b"a\\rb"),
			(&[b"a\r\r\n"], b"a\\r\r\n"),
			// However the text is cut up.
			(&[b"a\r", b"\n"], b"a\r\n"),
			(&[b"a\r", b"", b"b"], b"a\\rb"),
			(&[b"a", b"\r", b"\r", b"\n"], b"a\\r\r\n"),
		];
		for (parts, shown) in cases {
			assert_eq!(printed(parts, true), shown, "{parts:?}");
		}
	}

	#[test]
	fn a_code_passes_and_a_carriage_return_before_it_shows() {
		let mut output = Vec::new();
		let mut printer = Printer::new(&mut output, true);
		printer.write_all(b"a\r").expect("writes");
		printer.code("\u{1b}[m").expect("writes");
		printer.write_all(b"\n\x1b[m").expect("writes");
		assert_eq!(output, b"a\\r\x1b[m\n\\u{1b}[m");
	}
}
