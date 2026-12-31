//! Which new files of a folder are secret: those that a built-in name matches, which no folder
//! turns off, and those that a line of a `.nibsecret` file matches, in Git's syntax for
//! `.gitignore`, read from this device's copies ([technical design: secrets in folders]). What
//! a file is stays as its first commit decided.
//!
//! [technical design: secrets in folders]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#157-secrets-in-folders

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::path::Path;

use ignore::Match;
use ignore::gitignore::{Gitignore, GitignoreBuilder};

use super::patterns;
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
	/// Whether the last line that matches a file, or a folder, at this path says that it is
	/// secret; `None` if none matches it. What the lines say of the folders above it is not
	/// asked.
	fn say(&self, path: &str, is_folder: bool) -> Option<bool> {
		let folded = fold(path);
		(self.turns.iter().rev()).find_map(|turn| {
			// What is secret is so as it is spelled too: `[!a-z]` names an upper case alone.
			let folded = (!turn.is_exception && folded != path).then_some(folded.as_str());
			([Some(path), folded].into_iter().flatten()).find_map(|at| {
				match turn.names.matched(at, is_folder) {
					Match::Ignore(_) => Some(true),
					Match::Whitelist(_) => Some(false),
					Match::None => None,
				}
			})
		})
	}
}

/// The folders above a path, from the top down, and then the path itself, each with whether
/// it is one of the folders.
fn from_the_top(path: &str) -> impl Iterator<Item = (&str, bool)> {
	(path.match_indices('/'))
		.map(|(end, _)| (&path[..end], true))
		.chain([(path, false)])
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
			if at.kind != FoundKind::File || !is_nibsecret(path) {
				continue;
			}
			let folder = path.rsplit_once('/').map_or("", |(folder, _)| folder);
			let folder = folder.to_owned();
			let text = read_text(at);
			files.push((
				folder,
				matcher(patterns::lines(text.as_deref().unwrap_or(EVERYTHING))),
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
		let (mut found, mut looked) = (BTreeMap::new(), BTreeSet::new());
		for (path, at) in files {
			let mut folder = *path;
			for on_disk in at.on_disk.ancestors().skip(1) {
				folder = folder.rsplit_once('/').map_or("", |(above, _)| above);
				// Those above it were looked for with it.
				if !looked.insert(folder.to_owned()) {
					break;
				}
				for name in nibsecrets_in(on_disk) {
					if let Ok(at) = look(&on_disk.join(&name)) {
						let below = if folder.is_empty() { "" } else { "/" };
						found.insert(format!("{folder}{below}{name}"), at);
					}
				}
				if folder.is_empty() {
					break;
				}
			}
		}
		Self::of_copy(&found)
	}

	/// Whether a path of the folder is secret, as Git reads `.gitignore` files: for each folder
	/// above it from the top down, and then for the path itself, a built-in name makes it
	/// secret, or else the last line that matches it, of the nearest `.nibsecret` file above it
	/// with one. All in a secret folder is secret, whatever a line says of it by itself.
	pub(crate) fn is_secret(&self, path: &str) -> bool {
		from_the_top(path).any(|(at, is_folder)| {
			self.built_in.say(at, is_folder) == Some(true)
				|| self.nearest_says(at, is_folder) == Some(true)
		})
	}

	/// What the nearest `.nibsecret` file above a file or folder that has a line for it says.
	fn nearest_says(&self, at: &str, is_folder: bool) -> Option<bool> {
		self.files.iter().find_map(|(folder, names)| {
			let relative = if folder.is_empty() {
				at
			} else {
				at.strip_prefix(folder.as_str())?.strip_prefix('/')?
			};
			names.say(relative, is_folder)
		})
	}
}

/// The names of the `.nibsecret` files in a folder on the disk, in whatever case they are.
fn nibsecrets_in(folder: &Path) -> Vec<String> {
	let entries = fs::read_dir(folder).into_iter().flatten().flatten();
	let mut names: Vec<String> = entries
		.filter_map(|entry| entry.file_name().into_string().ok())
		.filter(|name| is_nibsecret(name))
		.collect();
	// It is looked for by its name also in a folder that cannot be listed.
	if names.is_empty() {
		names.push(NIBSECRET.to_owned());
	}
	names
}

/// Whether a `.nibsecret` file that holds `becomes` could leave a file ordinary that it makes
/// secret while it holds `was`: unless it has all the lines that it had, in their order, and
/// what is new are only lines that name what is secret, and no exception, as `!name`.
pub(crate) fn could_expose(was: &str, becomes: &str) -> bool {
	let mut left = patterns::lines(was).peekable();
	for line in patterns::lines(becomes) {
		if left.next_if_eq(&line).is_none() && line.starts_with('!') {
			return true;
		}
	}
	left.next().is_some()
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
		if is_exception {
			patterns::add(builder, line);
		} else {
			// A range such as `[Z-a]` holds more as it is spelled.
			patterns::add(builder, line);
			patterns::add(builder, &fold(line).replace("[:upper:]", "[:lower:]"));
		}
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
	patterns::add(&mut builder, EVERYTHING);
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
	use std::collections::BTreeSet;
	use std::fs;
	use std::io::Write as _;
	use std::path::PathBuf;
	use std::process::{Command, Stdio};

	use super::{Rules, could_expose, is_nibsecret, matcher, patterns};

	/// The rules of `.nibsecret` files, each by its folder and its lines, the deepest first.
	fn rules(files: &[(&str, &str)]) -> Rules {
		Rules {
			files: (files.iter())
				.map(|(folder, lines)| ((*folder).to_owned(), matcher(patterns::lines(lines))))
				.collect(),
			..Rules::built_in()
		}
	}

	#[test]
	fn only_more_names_that_are_secret_expose_nothing() {
		let was = "# Ours\n!a.key2\n*.key2\n\nname\\ \n";
		for becomes in [
			was,
			"\u{feff}!a.key2\r\n*.key2  \nname\\   ",
			"*.pass\n!a.key2\n*.seed\n*.key2\nname\\ \n\\!odd\n #\n",
		] {
			assert!(!could_expose(was, becomes), "{becomes:?}");
		}
		for becomes in [
			"",
			"!a.key2\n*.key2\nname\\\n",
			"!a.key2\n*.key2\t\nname\\ \n",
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
		let rules = rules(&[(
			"",
			"*.seed\n!public.seed\n!Plain.Seed\nПароли.txt\nSchlüssel/*\n!Schlüssel/a.md\n",
		)]);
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
	fn all_in_a_secret_folder_is_secret_whatever_a_line_says_of_it() {
		let vault = rules(&[("vault/open", "!*\n"), ("", "*.seed\n!a.seed\nvault/\n")]);
		assert!(vault.is_secret("vault/a.seed"));
		assert!(vault.is_secret("vault/open/a.md"));
		assert!(!vault.is_secret("a.seed"));
		// A name built in makes a folder secret too.
		assert!(Rules::built_in().is_secret("certs.pem/.env.example"));
		assert!(Rules::built_in().is_secret("certs.pem/a.md"));
		// A folder that a line leaves out of what is secret says nothing of what is in it.
		let taken_out = rules(&[("sub", "!in/\n"), ("", "*.seed\n")]);
		assert!(taken_out.is_secret("sub/in/a.seed"));
	}

	/// A Git repository of a test, whose `.gitignore` files say what the test's lines are to.
	struct LikeGit {
		folder: PathBuf,
	}

	impl LikeGit {
		/// `None` where there is no Git.
		fn new(name: &str) -> Option<Self> {
			if !nibkeep_testkit::has_git() {
				return None;
			}
			let name = format!("nibkeep-node-like-git-{name}-{}", std::process::id());
			let folder = nibkeep_testkit::empty_directory(std::env::temp_dir(), &name);
			fs::write(folder.join("no settings"), "").expect("writes");
			let git = Self { folder };
			let made = git.runs(&["init", "--quiet"]).wait_with_output();
			assert!(made.expect("ends").status.success());
			Some(git)
		}

		fn runs(&self, arguments: &[&str]) -> std::process::Child {
			let mut git = Command::new("git");
			git.args(["-c", "core.ignoreCase=false"])
				.args(arguments)
				.current_dir(&self.folder)
				.env("GIT_CONFIG_GLOBAL", self.folder.join("no settings"))
				.env("GIT_CONFIG_NOSYSTEM", "1")
				.stdin(Stdio::piped())
				.stdout(Stdio::piped());
			git.spawn().expect("runs Git")
		}

		/// Fails unless Git ignores those of these paths that are said to be secret, by the
		/// lines given, and no others; and unless these are more than `least`.
		fn agrees(self, asked: &[(String, bool, String)], least: usize) {
			let mut git = self.runs(&["check-ignore", "--no-index", "--stdin", "-z"]);
			let mut to_git = git.stdin.take().expect("takes paths");
			let paths: String =
				(asked.iter()).fold(String::new(), |all, (path, ..)| all + path + "\0");
			let writing = std::thread::spawn(move || to_git.write_all(paths.as_bytes()));
			let answer = git.wait_with_output().expect("ends");
			writing.join().expect("no panic").expect("takes the paths");
			assert!(answer.status.success(), "{answer:?}");
			let ignored = String::from_utf8(answer.stdout).expect("UTF-8");
			let ignored: BTreeSet<&str> = ignored.split_terminator('\0').collect();
			let (mut more, mut less) = (Vec::new(), Vec::new());
			for (path, is_secret, lines) in asked {
				match (is_secret, ignored.contains(path.as_str())) {
					// The case of a letter keeps no name from being secret.
					(true, false) if path.chars().any(char::is_uppercase) => {}
					(true, false) => more.push((path, lines)),
					(false, true) => less.push((path, lines)),
					_ => {}
				}
			}
			assert!(more.is_empty(), "secret, and not ignored: {more:#?}");
			assert!(less.is_empty(), "ignored, and not secret: {less:#?}");
			assert!(ignored.len() > least, "{}", ignored.len());
			fs::remove_dir_all(&self.folder).expect("removes");
		}
	}

	/// Every pair of these lines in a folder, and each of these alone in a folder below it, make
	/// secret what the same lines make Git ignore.
	#[test]
	fn secret_is_what_git_would_ignore_by_the_same_lines() {
		const LINES: [&str; 19] = [
			"*.a", "!*.a", "*", "!*", "in", "in/", "!in/", "in/*", "in/b.a", "!in/b.a", "!b.a",
			"/b.a", "**/deep/", "in/**", "!in/deep", "!", "{c}", "{b.a,c}", "[{b]*",
		];
		const BELOW: [&str; 6] = ["", "!b.a", "*.a", "!deep/", "deep", "!*"];
		const PATHS: [&str; 10] = [
			"b.a",
			"c.a",
			"c",
			"in/b.a",
			"in/c",
			"in/deep/b.a",
			"in/deep/c",
			"out/in/b.a",
			"{c}",
			"in/{b.a,c}",
		];
		let Some(git) = LikeGit::new("pairs") else {
			return;
		};
		let mut asked = Vec::new();
		let mut case = 0;
		for first in LINES {
			for last in LINES {
				for below in BELOW {
					let lines = format!("{first}\n{last}\n");
					let at = git.folder.join(case.to_string());
					fs::create_dir_all(at.join("in")).expect("makes the folder");
					fs::write(at.join(".gitignore"), &lines).expect("writes");
					let mut files = vec![("", lines.as_str())];
					if !below.is_empty() {
						fs::write(at.join("in/.gitignore"), below).expect("writes");
						files.insert(0, ("in", below));
					}
					let rules = rules(&files);
					for path in PATHS {
						let by = format!("{lines:?}, in: {below:?}");
						asked.push((format!("{case}/{path}"), rules.is_secret(path), by));
					}
					case += 1;
				}
			}
		}
		git.agrees(&asked, 1_000);
	}

	/// Each of these lines alone makes secret what it makes Git ignore.
	#[test]
	fn a_line_names_what_it_names_to_git() {
		const LINES: &str = concat!(
			"[[:alpha:]].a|[[:digit:]].a|[^[:alpha:]].a|[![:alpha:]].a|[[:lower:]x].a|",
			"[[:space:]].a|[[:punct:]].a|[[:alnum:]_].a|[[:xdigit:]].a|[[:nope:]].a|",
			"[:alpha:].a|[[:alpha:].a|[a-c].a|[!b].a|[^b].a|[]b].a|[!]b].a|[b-].a|[-b].a|",
			"[c-a].a|[\\]b].a|[!\\]b].a|[b\\-x].a|[\\-x].a|[\\^].a|[\\!].a|[\\^!].a|[Z-\\]].a|",
			"[Z-a].a|[+-0].a|[--1].a|[\\[:].a|[[:].a|[:]|[[:alpha:]-].a|[[:alpha:]-z].a|",
			"[!-~].a|[\\\\].a|[a\\|[a-|[a-c-x].a|[[:graph:]].a|[[:print:]].a|[[:blank:]].a|",
			"[[:cntrl:]].a|[!!].a|[!^].a|[^!b].a|[\\b].a|[b.a|b[.a|b.a]|[].a|[]|\\!b.a|\\#b.a|",
			"\\b.a|b\\.a|b.a\\|\\*.a|\\?.a|?.a|??.a|b?a|b.a\\ |b*a|*b*|b**a|**b.a|**|**/b.a|",
			"in/**/b.a|in**b.a|in/*.a|in/?.a|i[n]/b.a|in[/]b.a|in\\/b.a|in//b.a|./b.a|",
			"in/../b.a|/|//|/in|/in/|\\{c}|{c\\}|[{]c}|[[:alpha:]{].a|b.a\t| b.a|\\ b.a|b.a\r|",
			"in/***|***/b.a|/**/b.a|/*/b.a|*/b.a|*/|**/|[*].a|[?].a|[[]*|[é].a|é.a|[à-ü].a|"
		);
		const PATHS: &str = concat!(
			"b.a|x.a|1.a|_.a|-.a|].a|:.a|[.a|\\.a|!b.a|#b.a|{.a|é.a|ba|bxa|bb.a|c|{c}|[b.a|",
			"b[.a|b.a]|b.a | b.a|in/b.a|in/x.a|in/deep/b.a|in/deep/c|inb.a|inxb.a|out/b.a|",
			"out/in/b.a| .a|p]|!.a|^.a|#.a|+.a|c.a|B.a|X.a|Z.a|É.a|B.A|BA|C|in/X.a|IN/b.a|"
		);
		let Some(git) = LikeGit::new("lines") else {
			return;
		};
		let mut asked = Vec::new();
		for (case, line) in LINES.split_terminator('|').enumerate() {
			let lines = format!("{line}\n");
			let at = git.folder.join(case.to_string());
			fs::create_dir_all(&at).expect("makes the folder");
			fs::write(at.join(".gitignore"), &lines).expect("writes");
			let rules = rules(&[("", &lines)]);
			for path in PATHS.split_terminator('|') {
				asked.push((
					format!("{case}/{path}"),
					rules.is_secret(path),
					lines.clone(),
				));
			}
		}
		git.agrees(&asked, 400);
		// In the lines of secret names, the case of a letter says nothing.
		let upper = self::rules(&[("", "[[:upper:]].a\n")]);
		assert!(upper.is_secret("b.a") && upper.is_secret("B.a") && !upper.is_secret("1.a"));
	}

	#[test]
	fn the_last_line_that_speaks_of_a_name_decides() {
		let says = |lines: &str, path: &str| rules(&[("", lines)]).is_secret(path);
		assert!(says("*.a\n!b.a\n*.a\n", "b.a"));
		assert!(!says("*.a\n!b.a\n*.c\n", "b.a"));
		assert!(says("in/\n!b.a\n", "in/b.a"));
		assert!(says("!in/\nb.a\n", "in/b.a"));
		assert!(!says("# b.a\n\n", "b.a"));
		assert!(says("*", "in/b.a"));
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
