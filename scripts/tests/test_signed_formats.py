"""Every context that something is signed with has its line in the cryptography
specification, which says who signs it, for whom and for where, and every line there is of
a context that the code uses.

Run it from anywhere: python3 -m unittest discover -s scripts/tests
"""

import pathlib
import re
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent.parent
SPECIFICATION = ROOT / "docs" / "spec" / "crypto.md"
HEADING = "### What is signed"

# A constant that holds a context, and a call that signs or checks with one. A literal in
# place of the constant is caught by the last pattern.
CONSTANT = re.compile(r'const ([A-Z][A-Z0-9_]*): &(?:\'static )?str = "(nibkeep [^"]*)";')
CALL = re.compile(r"\.(?:sign|sign_ed25519|verify)\(\s*([A-Z][A-Z0-9_]*)\s*,")
LITERAL = re.compile(r'\.(?:sign|sign_ed25519|verify)\(\s*"([^"]*)"\s*,')
TESTS = re.compile(r"^#\[cfg\(test\)\]\nmod \w+ \{\n.*?^\}\n", re.M | re.S)


def sources():
	"""The code of what is shipped, by path: without tests and what is for them alone."""
	for path in sorted((*ROOT.glob("crates/*/src/**/*.rs"), *ROOT.glob("apps/*/src/**/*.rs"))):
		yield path, TESTS.sub("", path.read_text(encoding="utf-8"))


def signed_in_code():
	"""The contexts that the code signs or checks with, and the calls whose context is not a
	constant of the crate, by path."""
	contexts, unknown = set(), []
	constants = {}
	files = list(sources())
	for path, text in files:
		crate = path.relative_to(ROOT).parts[:2]
		for name, value in CONSTANT.findall(text):
			constants.setdefault(crate, {}).setdefault(name, {})[path] = value
	for path, text in files:
		crate = path.relative_to(ROOT).parts[:2]
		for name in CALL.findall(text):
			found = constants.get(crate, {}).get(name, {})
			# Its own, or else that of another file of the crate, from which it takes it.
			values = {found[path]} if path in found else set(found.values())
			if len(values) == 1:
				contexts |= values
			else:
				unknown.append(f"{path.relative_to(ROOT).as_posix()}: {name}")
		for value in LITERAL.findall(text):
			if value.startswith("nibkeep"):
				unknown.append(f"{path.relative_to(ROOT).as_posix()}: \"{value}\"")
	return contexts, unknown


def listed():
	"""The contexts in the first column of the specification's tables of what is signed."""
	text = SPECIFICATION.read_text(encoding="utf-8")
	section = text.split(HEADING, 1)[1].split("\n## ", 1)[0]
	return set(re.findall(r"^\| `(nibkeep [^`]*)`", section, re.M))


class SignedFormats(unittest.TestCase):
	def test_every_signed_format_says_for_whom_and_where(self):
		contexts, unknown = signed_in_code()
		self.assertEqual(unknown, [], "contexts that are no constant of their crate")
		self.assertGreater(len(contexts), 10, "the code's contexts were not found")
		self.assertEqual(
			contexts - listed(), set(), f"no line in {SPECIFICATION.name}, {HEADING}",
		)
		self.assertEqual(listed() - contexts, set(), "lines of contexts that no code uses")


if __name__ == "__main__":
	unittest.main()
