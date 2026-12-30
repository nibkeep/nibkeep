//! Which new files of a folder are secret: those that a built-in name matches, which no folder
//! turns off, and those that a line of a `.nibsecret` file matches, in Git's syntax for
//! `.gitignore`, read from this device's copies ([technical design: secrets in folders]). What
//! a file is stays as its first commit decided.
//!
//! [technical design: secrets in folders]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#157-secrets-in-folders

use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;

use ignore::Match;
use ignore::gitignore::{Gitignore, GitignoreBuilder};

use super::walk::{Found, FoundKind, look, open_found};

/// The name of the files that say which other files are secret.
pub(crate) const NIBSECRET: &str = ".nibsecret";

/// Whether a path of a folder is that of a `.nibsecret` file, as some system reads it: without
/// regard to case, as Windows and macOS compare names.
pub(crate) fn is_nibsecret(path: &str) -> bool {
	(path.rsplit('/').next()).is_some_and(|name| name.eq_ignore_ascii_case(NIBSECRET))
}

/// How much of a `.nibsecret` file is read: more is no list of names.
const READ_LIMIT: u64 = 64 * 1024;

/// The names that are secret in every folder, in Git's syntax for `.gitignore`.
const BUILT_IN: [&str; 17] = [
	".env",
	".env.*",
	"!.env.example",
	"!.env.sample",
	"!.env.template",
	".envrc",
	"*.pem",
	"*.key",
	"*.p12",
	"*.pfx",
	"id_rsa",
	"id_dsa",
	"id_ecdsa",
	"id_ed25519",
	"id_ecdsa_sk",
	"id_ed25519_sk",
	".netrc",
];

/// The pattern that matches everything, which stands for a `.nibsecret` file that cannot be
/// read: whatever it says, no new file beside or below it goes as an ordinary one.
const EVERYTHING: &str = "*";

/// What makes a path of a place secret: the built-in names, and the `.nibsecret` files of the
/// copy, by the folder each is in, the deepest first.
#[derive(Clone, Debug)]
pub(crate) struct Rules {
	built_in: Names,
	files: Vec<(String, Names)>,
}

/// The lines that name files, of one `.nibsecret` file or the built-in ones: those that say
/// what is secret, and those that say what is not, `!name`, in turns, in their order, as the
/// last line that speaks of a file decides, and the two compare names differently ([`matcher`]).
#[derive(Clone, Debug)]
struct Names {
	turns: Vec<Turn>,
}

/// Lines one after another that say the same.
#[derive(Clone, Debug)]
struct Turn {
	is_exception: bool,
	names: Gitignore,
}

impl Names {
	/// Whether these lines say that a path is secret, by its own name or by that of a folder
	/// above it, the nearest first; `None` if none speaks of it.
	fn say(&self, path: &str) -> Option<bool> {
		let folded = fold(path);
		// Folding keeps every `/` where it was among the names, so both have as many folders.
		let mut nearest = (Path::new(path), Path::new(folded.as_str()));
		let mut is_folder = false;
		loop {
			for turn in self.turns.iter().rev() {
				let at = if turn.is_exception {
					nearest.0
				} else {
					nearest.1
				};
				match turn.names.matched(at, is_folder) {
					Match::Ignore(_) => return Some(true),
					Match::Whitelist(_) => return Some(false),
					Match::None => {}
				}
			}
			nearest = (nearest.0.parent()?, nearest.1.parent()?);
			is_folder = true;
		}
	}
}

/// A name in the one case that names are compared in, in any language's letters.
fn fold(name: &str) -> String {
	// Upper case first, as some letters have two in lower case, such as Greek's sigma.
	(name.chars().flat_map(char::to_uppercase))
		.flat_map(char::to_lowercase)
		.collect()
}

impl Default for Rules {
	fn default() -> Self {
		Self::built_in()
	}
}

impl Rules {
	/// The built-in names alone, as where the space has no copy.
	pub(crate) fn built_in() -> Self {
		Self {
			built_in: matcher(BUILT_IN.iter().copied()),
			files: Vec::new(),
		}
	}

	/// The built-in names and the `.nibsecret` files among what a copy holds, by path in the
	/// folder. One that cannot be read, is no text or is too long to be a list of names makes
	/// everything beside and below it secret.
	pub(crate) fn of_copy(found: &BTreeMap<String, Found>) -> Self {
		let mut files = Vec::new();
		for (path, at) in found {
			let folder = match path.rsplit_once('/') {
				Some((folder, NIBSECRET)) => folder.to_owned(),
				None if path == NIBSECRET => String::new(),
				_ => continue,
			};
			if at.kind != FoundKind::File {
				continue;
			}
			let text = read_text(at);
			files.push((
				folder,
				matcher(text.as_deref().unwrap_or(EVERYTHING).lines()),
			));
		}
		// The deepest first, as a folder's file speaks before those above it.
		files.sort_by_key(|(folder, _)| std::cmp::Reverse(depth(folder)));
		Self {
			built_in: matcher(BUILT_IN.iter().copied()),
			files,
		}
	}

	/// The built-in names and the `.nibsecret` files in the folders of these files, up to the
	/// place's, each file by its path there: what says whether they are secret.
	pub(crate) fn above(files: &[(&str, &Found)]) -> Self {
		let mut found = BTreeMap::new();
		for (path, at) in files {
			let mut folder = *path;
			for on_disk in at.on_disk.ancestors().skip(1) {
				let (above, name) = match folder.rsplit_once('/') {
					Some((above, _)) => (above, format!("{above}/{NIBSECRET}")),
					None => ("", NIBSECRET.to_owned()),
				};
				if !found.contains_key(&name)
					&& let Ok(at) = look(&on_disk.join(NIBSECRET))
				{
					found.insert(name, at);
				}
				folder = above;
				if folder.is_empty() {
					break;
				}
			}
		}
		Self::of_copy(&found)
	}

	/// Whether a built-in name matches a path of the folder.
	pub(crate) fn is_built_in(&self, path: &str) -> bool {
		self.built_in.say(path) == Some(true)
	}

	/// Whether a path of the folder is secret: a built-in name matches it, or else the
	/// `.nibsecret` file nearest it that speaks of it, as Git reads `.gitignore` files.
	pub(crate) fn is_secret(&self, path: &str) -> bool {
		if self.is_built_in(path) {
			return true;
		}
		for (folder, rules) in &self.files {
			let relative = if folder.is_empty() {
				path
			} else if let Some(rest) = path.strip_prefix(folder.as_str())
				&& let Some(rest) = rest.strip_prefix('/')
			{
				rest
			} else {
				continue;
			};
			if let Some(is_secret) = rules.say(relative) {
				return is_secret;
			}
		}
		false
	}
}

/// Whether a `.nibsecret` file that holds `becomes` could leave a file ordinary that it makes
/// secret while it holds `was`: unless it has all the lines that it had, in their order, and
/// what is new are only lines that name what is secret, and no exception, as `!name`.
pub(crate) fn could_expose(was: &str, becomes: &str) -> bool {
	let mut left = patterns(was).peekable();
	for line in patterns(becomes) {
		if left.next_if_eq(&line).is_none() && line.starts_with('!') {
			return true;
		}
	}
	left.next().is_some()
}

/// The lines of a `.nibsecret` file that say something: neither empty nor comments, without
/// the spaces at their ends, but for one that a backslash keeps, as Git reads them.
fn patterns(text: &str) -> impl Iterator<Item = &str> {
	text.lines()
		.filter(|line| !line.starts_with('#'))
		.map(|line| {
			if line.ends_with("\\ ") {
				line
			} else {
				line.trim_end()
			}
		})
		.filter(|line| !line.is_empty())
}

/// A matcher of the lines given, relative to the folder they are for. Lines that make no
/// matcher together, as they are too many or too long for one, match everything.
fn matcher<'a>(lines: impl Iterator<Item = &'a str>) -> Names {
	let mut turns: Vec<(bool, GitignoreBuilder)> = Vec::new();
	for line in lines {
		// Of `SERVER.KEY` as of `server.key`, on every system, as the devices of a space
		// compare names each by its own rule. But a line that says what is not secret says it
		// only of the names it spells, so that the case of a name never makes a file ordinary.
		let is_exception = line.starts_with('!');
		if turns.last().is_none_or(|(last, _)| *last != is_exception) {
			turns.push((is_exception, GitignoreBuilder::new("")));
		}
		let Some((_, builder)) = turns.last_mut() else {
			continue;
		};
		// A line that is no pattern says nothing, as Git skips it.
		let _ = if is_exception {
			builder.add_line(None, line)
		} else {
			builder.add_line(None, &fold(line))
		};
	}
	let turns: Result<_, _> = (turns.into_iter())
		.map(|(is_exception, builder)| {
			(builder.build()).map(|names| Turn {
				is_exception,
				names,
			})
		})
		.collect();
	Names {
		turns: turns.unwrap_or_else(|_: ignore::Error| vec![everything()]),
	}
}

/// What matches every path.
fn everything() -> Turn {
	let mut builder = GitignoreBuilder::new("");
	let _ = builder.add_line(None, EVERYTHING);
	Turn {
		is_exception: false,
		names: builder.build().unwrap_or_else(|_| unreachable!()),
	}
}

/// How many folders deep a folder of the place is.
fn depth(folder: &str) -> usize {
	if folder.is_empty() {
		0
	} else {
		folder.split('/').count()
	}
}

/// A small file's text, read as it was found, never through a link.
fn read_text(at: &Found) -> Option<String> {
	let mut bytes = Vec::new();
	let file = open_found(at).ok()?;
	file.take(READ_LIMIT + 1).read_to_end(&mut bytes).ok()?;
	if bytes.len() as u64 > READ_LIMIT {
		return None;
	}
	String::from_utf8(bytes).ok()
}

#[cfg(test)]
mod tests {
	use super::{Rules, could_expose, is_nibsecret, matcher};

	#[test]
	fn only_more_names_that_are_secret_expose_nothing() {
		let was = "# Ours\n!a.key2\n*.key2\n\nname\\ \n";
		for becomes in [
			was,
			"!a.key2\r\n*.key2  \nname\\ ",
			"*.pass\n!a.key2\n*.seed\n*.key2\nname\\ \n\\!odd\n #\n",
		] {
			assert!(!could_expose(was, becomes), "{becomes:?}");
		}
		for becomes in [
			"",
			"!a.key2\n*.key2\nname\\\n",
			"*.key2\n!a.key2\nname\\ \n",
			"!a.key2\n*.key2\nname\\ \n!b.key2\n",
			"!a.key2\n!a.key2\n*.key2\nname\\ \n",
		] {
			assert!(could_expose(was, becomes), "{becomes:?}");
		}
		assert!(!could_expose("", "*.pass\n"));
		assert!(could_expose("", "!a.pass\n"));
	}

	#[test]
	fn a_nibsecret_is_one_in_any_case_and_in_any_folder() {
		assert!(is_nibsecret(".nibsecret") && is_nibsecret("a/b/.NibSecret"));
		assert!(!is_nibsecret("nibsecret") && !is_nibsecret(".nibsecret/a"));
	}

	#[test]
	fn the_case_of_a_name_never_makes_a_file_ordinary() {
		let rules = Rules {
			files: vec![(
				String::new(),
				matcher(
					"*.seed\n!public.seed\n!Plain.Seed\nПароли.txt\nSchlüssel/\n!Schlüssel/a.md\n"
						.lines(),
				),
			)],
			..Rules::built_in()
		};
		for secret in [
			"a.seed",
			"A.SEED",
			"in/b.Seed",
			"PUBLIC.seed",
			"plain.seed",
			"пароли.txt",
			"in/ПАРОЛИ.TXT",
			"SCHLÜSSEL/b.md",
			"schlüssel/in/b.md",
			"SCHLÜSSEL/a.md",
		] {
			assert!(rules.is_secret(secret), "{secret}");
		}
		for ordinary in [
			"public.seed",
			"in/Plain.Seed",
			"seed",
			"Schlüssel/a.md",
			"пароли.md",
		] {
			assert!(!rules.is_secret(ordinary), "{ordinary}");
		}
	}

	#[test]
	fn the_last_line_that_speaks_of_a_name_decides_and_the_name_before_its_folder() {
		let says = |lines: &str, path: &str| matcher(lines.lines()).say(path);
		assert_eq!(says("*.a\n!b.a\n*.a\n", "b.a"), Some(true));
		assert_eq!(says("*.a\n!b.a\n*.c\n", "b.a"), Some(false));
		assert_eq!(says("in/\n!b.a\n", "in/b.a"), Some(false));
		assert_eq!(says("!in/\nb.a\n", "in/b.a"), Some(true));
		assert_eq!(says("!in/\nb.a\n", "in/deep/c"), Some(false));
		assert_eq!(says("# b.a\n\n", "b.a"), None);
		assert_eq!(says("*", "in/b.a"), Some(true));
	}

	#[test]
	fn the_built_in_names_are_secret_wherever_they_are_but_examples_of_them() {
		let rules = Rules::built_in();
		for secret in [
			".env",
			"app/.env.local",
			".envrc",
			"deploy/id_ed25519",
			"certs/server.pem",
			"tls.key",
			"store.p12",
			".netrc",
			// In any case, as other systems and programs write them.
			"SERVER.KEY",
			"certs/Cert.PFX",
			"ID_RSA",
			".ENV",
			"app/.Env.local",
		] {
			assert!(rules.is_secret(secret), "{secret}");
		}
		for ordinary in [
			".env.example",
			"app/.env.sample",
			".env.template",
			"id_rsa.pub",
			"notes.md",
			"environment.md",
			"key.txt",
		] {
			assert!(!rules.is_secret(ordinary), "{ordinary}");
		}
	}
}
