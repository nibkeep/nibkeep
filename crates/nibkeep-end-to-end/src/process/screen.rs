//! What a pseudo-console of Windows shows, read from what it writes to draw it.
//!
//! A pseudo-console does not pass on what a program writes. It keeps a screen, and draws what
//! changed there with a terminal's escapes: it moves the cursor over the space that ends a
//! prompt instead of writing it, and to the next line that holds text over those that hold
//! none. So the text is read by drawing it again, with the few escapes that it draws with; the
//! others, such as those for colors, the window's title and how keys are sent, leave the text
//! as it is. Each character is taken to fill one cell.

/// How many lines the console shows, before the first one scrolls away.
pub(super) const ROWS: i16 = 200;

/// The text that a pseudo-console with so many lines shows after it wrote `drawn`, with the line
/// ends of files, from the first line on, also where it has scrolled away, up to the last one
/// that holds text or the cursor. What `drawn` ends in the middle of is left out.
pub(super) fn text(drawn: &[u8]) -> String {
	let drawn = String::from_utf8_lossy(drawn);
	let mut screen = Screen::default();
	let mut rest = drawn.chars();
	while let Some(symbol) = rest.next() {
		match symbol {
			'\x1b' => match rest.next() {
				Some('[') => {
					let mut numbers = String::new();
					let last = rest.by_ref().find(|&symbol| {
						let last = ('@'..='~').contains(&symbol);
						if !last {
							numbers.push(symbol);
						}
						last
					});
					if let Some(last) = last {
						screen.draw(&numbers, last);
					}
				}
				// The window's title, which a bell ends, or an escape and a backslash.
				Some(']') => {
					let end = rest.by_ref().find(|&symbol| "\x07\x1b".contains(symbol));
					if end == Some('\x1b') {
						rest.next();
					}
				}
				_ => {}
			},
			'\r' => screen.column = 0,
			'\n' => screen.next_line(),
			'\x08' => screen.column = screen.column.saturating_sub(1),
			symbol if symbol.is_control() => {}
			symbol => screen.write(symbol),
		}
	}
	screen.text()
}

#[derive(Default)]
struct Screen {
	/// The lines drawn so far, those that have scrolled away first.
	lines: Vec<Vec<char>>,
	/// How many lines have scrolled away: the first line that the console shows.
	first: usize,
	/// The cursor's line, among all lines.
	line: usize,
	/// The cursor's cell in its line.
	column: usize,
}

impl Screen {
	/// Draws an escape that starts with `[`, by its numbers and the letter that ends it.
	fn draw(&mut self, numbers: &str, last: char) {
		let mut numbers = numbers.split(';').map(|number| number.parse().ok());
		let first: Option<usize> = numbers.next().flatten();
		let second: Option<usize> = numbers.next().flatten();
		// A number left out, or 0, stands for 1.
		let or_one = |number: Option<usize>| number.unwrap_or(1).max(1);
		match last {
			// The cursor goes to the right.
			'C' => self.move_to(self.line, self.column + or_one(first)),
			// The cursor goes to a line that the console shows and a cell, both from 1.
			'H' => self.move_to(self.first + or_one(first) - 1, or_one(second) - 1),
			// All that the console shows is erased.
			'J' if first == Some(2) => self.lines.truncate(self.first),
			// What it shows from the cursor on is erased.
			'J' if first.unwrap_or(0) == 0 => {
				let column = self.column;
				self.current().truncate(column);
				self.lines.truncate(self.line + 1);
			}
			// The line is erased from the cursor on.
			'K' if first.unwrap_or(0) == 0 => {
				let column = self.column;
				self.current().truncate(column);
			}
			// As many cells are erased from the cursor on.
			'X' => {
				let start = self.column;
				let end = start + or_one(first);
				let line = self.current();
				if end >= line.len() {
					line.truncate(start);
				} else {
					line[start..end].fill(' ');
				}
			}
			_ => {}
		}
	}

	/// The cursor's line, with the empty lines above it that nothing was drawn in.
	fn current(&mut self) -> &mut Vec<char> {
		if self.lines.len() <= self.line {
			self.lines.resize_with(self.line + 1, Vec::new);
		}
		&mut self.lines[self.line]
	}

	/// Moves the cursor. The cells before it that nothing was drawn in are blank.
	fn move_to(&mut self, line: usize, column: usize) {
		self.line = line;
		self.column = column;
		let line = self.current();
		if line.len() < column {
			line.resize(column, ' ');
		}
	}

	fn next_line(&mut self) {
		self.line += 1;
		if self.line - self.first >= usize::from(ROWS.unsigned_abs()) {
			self.first += 1;
		}
	}

	fn write(&mut self, symbol: char) {
		let column = self.column;
		let line = self.current();
		if line.len() <= column {
			line.resize(column + 1, ' ');
		}
		line[column] = symbol;
		self.column += 1;
	}

	fn text(mut self) -> String {
		// The cursor may be below the last line that holds text.
		self.current();
		let lines: Vec<String> = self.lines.iter().map(String::from_iter).collect();
		lines.join("\n")
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_prompt_keeps_the_space_that_the_console_only_moves_over() {
		let drawn = "\x1b[?9001h\x1b[?1004h\x1b[?25l\x1b[2J\x1b[m\x1b[HPassphrase:\x1b[1C\
			\x1b]0;C:\\nib.exe\x07\x1b[?25h";
		assert_eq!(text(drawn.as_bytes()), "Passphrase: ");
		assert_eq!(text(format!("{drawn}\r\n").as_bytes()), "Passphrase: \n");
	}

	#[test]
	fn lines_that_the_console_moves_over_are_empty() {
		let drawn = "first\x1b[4;1Hlast\x1b[?25h";
		assert_eq!(text(drawn.as_bytes()), "first\n\n\nlast");
	}

	#[test]
	fn what_is_drawn_again_takes_the_place_of_what_was_there() {
		for (drawn, shown) in [
			("wrong\rright", "right"),
			("a long line\x1b[1;7H\x1b[K", "a long"),
			("a long line\x1b[1;3H\x1b[4X", "a      line"),
			("a long line\x1b[1;7H\x1b[99X", "a long"),
			("typod\x08\x08ed", "typed"),
			("old\r\nold\x1b[2J\x1b[Hnew", "new"),
			("kept\r\nold\r\nold\x1b[2;1H\x1b[Jnew", "kept\nnew"),
			("\x1b]0;a title\x1b\\text", "text"),
		] {
			assert_eq!(text(drawn.as_bytes()), shown, "{drawn:?}");
		}
	}

	#[test]
	fn an_escape_that_has_come_only_in_part_shows_nothing() {
		for part in ["\x1b", "\x1b[", "\x1b[1", "\x1b]0;a title"] {
			assert_eq!(text(format!("text{part}").as_bytes()), "text", "{part:?}");
		}
	}

	#[test]
	fn lines_that_scroll_away_are_kept() {
		let rows = usize::from(ROWS.unsigned_abs());
		let lines: Vec<String> = (1..=rows + 2).map(|line| line.to_string()).collect();
		let drawn = format!("{}\x1b[1;1Hfirst", lines.join("\r\n"));
		let shown = text(drawn.as_bytes());
		let shown: Vec<&str> = shown.lines().collect();
		assert_eq!(shown.len(), rows + 2);
		assert_eq!(shown[..4], ["1", "2", "first", "4"]);
	}
}
