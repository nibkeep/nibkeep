"""Every test that the plan names beside a guarantee, and the development notes beside a rule
of Windows, is there and runs without being asked for, and each of them has one.

Run it from anywhere: python3 -m unittest discover -s scripts/tests
"""

import pathlib
import re
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent.parent
GUARANTEES = ("Plan.md", "**Guarantees that tests keep,**")
WINDOWS = ("Development.md", "\n## What Windows does otherwise\n")

NAMED = re.compile(r"`(nibkeep-[a-z-]+) (\w+(?:::\w+)*)::(\w+)`")
NAMES = re.compile(r"`nibkeep-[^`]*::[^`]*`")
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


def is_run(folder, module, name):
	"""Whether the module, a file of tests or of code with its tests in it, has a test of this
	name that is not ignored."""
	file = module.replace("::", "/") + ".rs"
	for path in (*folder.glob(f"tests/**/{file}"), *folder.glob(f"src/**/{file}")):
		lines = path.read_text(encoding="utf-8").splitlines()
		for at, line in enumerate(lines):
			if not re.match(rf"\s*fn {name}\(", line):
				continue
			attributes = []
			while at > 0 and re.match(r"\s*(#\[|///|//)", lines[at - 1]):
				at -= 1
				attributes.append(lines[at].strip())
			if "#[test]" in attributes and not any(
				attribute.startswith("#[ignore") for attribute in attributes
			):
				return True
	return False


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


if __name__ == "__main__":
	unittest.main()
