"""Every test that the plan names beside a guarantee, and the development notes beside a rule
of Windows, is there and runs without being asked for, and each of them has one.

Run it from anywhere: python3 -m unittest discover -s scripts/tests
"""

import pathlib
import re
import unittest

from rust_source import attributes

ROOT = pathlib.Path(__file__).resolve().parent.parent.parent
GUARANTEES = ("Plan.md", "**Guarantees that tests keep,**")
WINDOWS = ("Development.md", "\n## What Windows does otherwise\n")

NAMED = re.compile(r"`(nibkeep-[a-z-]+) (\w+(?:::\w+)*)::(\w+)`")
NAMES = re.compile(r"`nibkeep-[^`]*::[^`]*`")
IGNORED = re.compile(r"#\s*\[\s*ignore\b")
PACKAGE = re.compile(r'^\[package\]\n(?:.*\n)*?name = "([^"]+)"', re.M)


def lines_of(document, beginning):
	"""The lines of a list, each with the tests of what it says."""
	text = (ROOT / "docs" / document).read_text(encoding="utf-8")
	section = re.split(r"\n##+ ", text.split(beginning, 1)[1], maxsplit=1)[0]
	return [line for line in section.splitlines() if line.startswith("- ")]


def packages():
	"""The folder of each package of the workspace."""
	found = {}
	for manifest in (*ROOT.glob("crates/*/Cargo.toml"), *ROOT.glob("apps/*/Cargo.toml")):
		name = PACKAGE.search(manifest.read_text(encoding="utf-8"))
		if name:
			found[name.group(1)] = manifest.parent
	return found


def runs(text, name):
	"""Whether a file has a test of this name that is not ignored, or on some systems alone."""
	return any(
		any(re.fullmatch(r"#\s*\[\s*test\s*\]", attribute) for attribute in found)
		and not any(IGNORED.match(attribute) for attribute in found)
		for found in attributes(text, name)
	)


def is_run(folder, module, name):
	"""Whether the module, a file of tests or of code with its tests in it, has a test of this
	name that is not ignored."""
	file = module.replace("::", "/") + ".rs"
	return any(
		runs(path.read_text(encoding="utf-8"), name)
		for path in (*folder.glob(f"tests/**/{file}"), *folder.glob(f"src/**/{file}"))
	)


class Guarantees(unittest.TestCase):
	def test_every_guarantee_names_tests_that_run(self):
		self.check(lines_of(*GUARANTEES), 20)

	def test_every_rule_of_windows_names_tests_that_run(self):
		self.check(lines_of(*WINDOWS), 8)

	def check(self, listed, least):
		folders = packages()
		self.assertGreater(len(listed), least, "the list was not found")
		for line in listed:
			named = NAMED.findall(line)
			self.assertTrue(named, f"no test beside: {line}")
			self.assertEqual(len(named), len(NAMES.findall(line)), f"no name of a test: {line}")
			for package, module, name in named:
				self.assertIn(package, folders, line)
				self.assertTrue(
					is_run(folders[package], module, name),
					f"no such test: {package} {module}::{name}",
				)


class Scanner(unittest.TestCase):
	def test_a_test_runs_whatever_else_is_said_of_it(self):
		for before in (
			"#[test]\n",
			"#[test]\n\n",
			"/// What it is.\n#[test]\n// Why.\n",
			"#[test]\n#[expect(\n\tclippy::too_many_lines,\n\treason = \"it ] is [ long\"\n)]\n",
			"#[cfg(unix)]\n#[test]\n/* #[ignore] */\n",
			"#[test]\n/// Not `#[ignore]`.\npub(crate) async ",
			"#[ignore]\nfn other() {}\n\n#[test]\n",
			"#[test]\n#[doc = \"#[ignore]\"]\n",
		):
			with self.subTest(before):
				self.assertTrue(runs(f"mod tests {{\n{before}fn it() {{}}\n}}\n", "it"))

	def test_an_ignored_test_does_not_run(self):
		for before in (
			"#[ignore]\n#[test]\n",
			"#[test]\n#[ignore = \"minutes long\"]\n",
			"#[ignore]\n\n#[test]\n",
			"#[test]\n#[ignore]\n\n// Why.\n\n",
			"#[ignore = \"long\"]\n#[expect(\n\tclippy::all,\n\treason = \"long\"\n)]\n#[test]\n",
			"#[test]\n#[ignore = \"of ] two\n\tlines\"]\n#[allow(\n\tunused\n)]\n",
			"#[test] #[ignore] ",
		):
			with self.subTest(before):
				self.assertFalse(runs(f"{before}fn it() {{}}\n", "it"))

	def test_what_is_no_test_does_not_run(self):
		for text in (
			"fn it() {}",
			"#[test]\nfn it_too() {}",
			"#[test]\nfn other() {}\n\nfn it() {}",
			"// #[test]\nfn it() {}",
			"/*\n#[test]\nfn it() {}\n*/",
			"#![test]\nfn it() {}",
		):
			with self.subTest(text):
				self.assertFalse(runs(text, "it"))


if __name__ == "__main__":
	unittest.main()
