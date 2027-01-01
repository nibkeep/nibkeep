//! The lines of `.nibignore` and `.nibsecret` files, which name files in Git's syntax for
//! `.gitignore`: read with the `ignore` crate, and as Git reads them where the crate does not.

use std::str::Chars;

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
	if let Some(line) = for_the_crate(line) {
		let _ = builder.add_line(None, &line);
	}
}

/// A line as the crate reads it as Git reads this one, or `None` if Git finds nothing by it. The
/// crate takes `{a,b}` for either of two names, no more than two stars together, and has its own
/// rules for a class.
fn for_the_crate(line: &str) -> Option<String> {
	let mut plain = String::with_capacity(line.len());
	let mut left = line.chars();
	let mut stars = 0;
	while let Some(next) = left.next() {
		stars = if next == '*' { stars + 1 } else { 0 };
		match next {
			'*' if stars > 2 => {}
			'{' | '}' => plain.extend(['\\', next]),
			// What a backslash comes before stands for itself.
			'\\' => {
				plain.push(next);
				plain.extend(left.next());
			}
			'[' => plain.push_str(&class(&mut left)?),
			_ => plain.push(next),
		}
	}
	Some(plain)
}

/// The names of kinds of characters that Git knows in a class, as in `[[:digit:]]`.
const KINDS: [&str; 12] = [
	"alnum", "alpha", "blank", "cntrl", "digit", "graph", "lower", "print", "punct", "space",
	"upper", "xdigit",
];

/// A class of characters, such as `[a-z_]`, for the crate, which knows no backslash there; `left`
/// is what follows its `[`, and then what follows the class. `None` if it does not end, or names
/// a kind that Git does not know.
fn class(left: &mut Chars<'_>) -> Option<String> {
	let is_other = left.as_str().starts_with(['!', '^']);
	if is_other {
		left.next();
	}
	let (mut ranges, mut kinds) = (Vec::new(), String::new());
	// What a range may begin with.
	let mut before: Option<char> = None;
	let mut is_first = true;
	loop {
		let next = left.next()?;
		let one = match next {
			// One that comes first is one of the characters.
			']' if !is_first => break,
			'-' if before.is_some() && !left.as_str().starts_with(']') => {
				let to = match left.next()? {
					'\\' => left.next()?,
					to => to,
				};
				ranges.push((before.take()?, to));
				continue;
			}
			'[' if left.as_str().starts_with(':') => {
				let (kind, after) = left.as_str()[1..].split_once(']')?;
				if let Some(kind) = kind.strip_suffix(':') {
					if !KINDS.contains(&kind) {
						return None;
					}
					kinds.extend(["[:", kind, ":]"]);
					*left = after.chars();
					(before, is_first) = (None, false);
					continue;
				}
				next
			}
			'\\' => left.next()?,
			_ => next,
		};
		ranges.push((one, one));
		(before, is_first) = (Some(one), false);
	}
	let holds = |one| ranges.iter().any(|&(from, to)| from <= one && one <= to);
	let mut class = String::from(if is_other { "[!" } else { "[" });
	// To the crate, a `]` stands for itself only first, and a `-` last. What begins the class
	// otherwise is in no name, so that no other character is taken for the sign of the class.
	class.push(if holds(']') { ']' } else { '\0' });
	for &(from, to) in &ranges {
		for (from, to) in [
			(from, to.min(',')),
			(from.max('.'), to.min('\\')),
			(from.max('^'), to),
		] {
			if from <= to {
				class.extend([from, '-', to]);
			}
		}
	}
	class.push_str(&kinds);
	if holds('-') {
		class.push('-');
	}
	class.push(']');
	Some(class)
}
