//! The lines of `.nibignore` and `.nibsecret` files, which name files in Git's syntax for
//! `.gitignore`: read with the `ignore` crate, and as Git reads them where the crate does not.

use ignore::gitignore::GitignoreBuilder;

/// The lines of a file that say something: neither empty nor comments, without the mark that
/// some editors begin a text with, nor the spaces at their ends, but for one that a backslash
/// keeps.
pub(super) fn lines(text: &str) -> impl Iterator<Item = &str> {
	(text.strip_prefix('\u{feff}').unwrap_or(text).lines())
		.filter(|line| !line.starts_with('#'))
		.map(without_spaces_at_its_end)
		.filter(|line| !line.is_empty())
}

fn without_spaces_at_its_end(line: &str) -> &str {
	let bare = line.trim_end_matches(' ');
	let backslashes = bare.len() - bare.trim_end_matches('\\').len();
	let keeps_one = backslashes % 2 == 1 && bare.len() < line.len();
	&line[..bare.len() + usize::from(keeps_one)]
}

/// Adds a line to those of a matcher. One that is no pattern says nothing, as Git skips it.
pub(super) fn add(builder: &mut GitignoreBuilder, line: &str) {
	let _ = builder.add_line(None, &with_plain_braces(line));
}

/// A line whose braces stand for themselves, as Git takes them, where the crate reads
/// `{a,b}` as either of two names.
fn with_plain_braces(line: &str) -> String {
	let mut plain = String::with_capacity(line.len());
	let mut left = line.chars();
	while let Some(next) = left.next() {
		if matches!(next, '{' | '}') {
			plain.push('\\');
		}
		plain.push(next);
		match next {
			// What a backslash comes before stands for itself already.
			'\\' => plain.extend(left.next()),
			// So does each character of a class, such as `[a-z]`.
			'[' => {
				let (class, after) = left.as_str().split_at(rest_of_class(left.as_str()));
				plain.push_str(class);
				left = after.chars();
			}
			_ => {}
		}
	}
	plain
}

/// How long the rest of a class of characters is, behind the `[` that begins it; 0 where
/// nothing ends it, as it is no class then.
fn rest_of_class(text: &str) -> usize {
	let listed = text.strip_prefix(['!', '^']).unwrap_or(text);
	// A `]` that comes first is one of the characters.
	let start = text.len() - listed.len() + usize::from(listed.starts_with(']'));
	text[start..].find(']').map_or(0, |end| start + end + 1)
}
