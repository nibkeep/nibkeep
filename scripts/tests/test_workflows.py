"""What is released: only a commit that main holds, whose dependencies have no known
vulnerability, by a workflow whose actions cannot change by themselves. A release that was
published stays as it is.

Run it from anywhere: python3 -m unittest discover -s scripts/tests
"""

import pathlib
import re
import unittest

WORKFLOWS = pathlib.Path(__file__).resolve().parent.parent.parent / ".github" / "workflows"
RELEASES = "github.event_name == 'push' || inputs.release"

PINNED = re.compile(r"[\w.-]+/[\w./-]+@[0-9a-f]{40} # \S.*")


def blocks(text, indent, start):
	"""The parts of a workflow that each begin with `start` at `indent` spaces, by what it takes
	from their first line, without the comments."""
	found, at = {}, None
	for line in text.splitlines():
		if not line.strip() or line.lstrip().startswith("#"):
			continue
		depth = len(line) - len(line.lstrip())
		if depth <= indent:
			begins = re.fullmatch(start, line[indent:]) if depth == indent else None
			at = begins and begins[1]
			if at is not None:
				found[at] = []
		if at is not None:
			found[at].append(line)
	return {name: "\n".join(lines) for name, lines in found.items()}


def jobs(name):
	"""The jobs of a workflow by their names."""
	text = (WORKFLOWS / name).read_text(encoding="utf-8")
	return blocks(text.split("\njobs:\n")[1], 2, r"([\w-]+):")


def steps(job):
	"""The steps of a job, by their names, or by what one without a name begins with."""
	return blocks(job.split("\n    steps:\n")[1], 6, r"- (?:name: )?(.*)")


def value(block, key, indent):
	"""What a key at `indent` spaces holds on its line, or nothing."""
	found = re.search(rf"^ {{{indent}}}{key}: (.*)$", block, re.M)
	return found and found[1]


class Released(unittest.TestCase):
	def setUp(self):
		self.jobs = jobs("release.yml")
		self.check = self.jobs["check"]
		self.steps = steps(self.check)

	def test_only_a_commit_of_main_is_released(self):
		self.assertEqual(value(self.check, "RELEASES", 6), f"${{{{ {RELEASES} }}}}")
		self.assertIsNone(value(self.check, "if", 4))
		self.assertIsNone(value(self.check, "continue-on-error", 4))
		self.assertIn("fetch-depth: 0", self.check)
		step = self.steps["Only a commit of main is released"]
		self.assertEqual(value(step, "if", 8), "env.RELEASES == 'true'")
		self.assertIsNone(value(step, "continue-on-error", 8))
		refuses = r"if ! git merge-base --is-ancestor HEAD refs/remotes/origin/main; then\n.*\n\s+exit 1\n"
		self.assertRegex(step, refuses)

	def test_a_release_by_hand_runs_from_its_tag(self):
		step = self.steps["A release by hand runs from its tag"]
		self.assertIn("github.ref != format('refs/tags/{0}', inputs.ref)", value(step, "if", 8))
		self.assertIsNone(value(step, "continue-on-error", 8))
		self.assertRegex(step, r"\n\s+exit 1$")

	def test_no_dependency_with_a_known_vulnerability_is_released(self):
		step = self.steps["No dependency with a known vulnerability is released"]
		self.assertIsNone(value(step, "if", 8))
		self.assertEqual(value(step, "continue-on-error", 8), "${{ env.RELEASES != 'true' }}")
		self.assertRegex(step, r"uses: EmbarkStudios/cargo-deny-action@")
		# Every check, the advisories among them.
		self.assertEqual(value(step, "command", 10), "check")

	def test_nothing_is_built_or_published_before_the_checks(self):
		needs = {}
		for name, job in self.jobs.items():
			needs[name] = re.findall(r"[\w-]+", value(job, "needs", 4) or "")
			# Such a condition would run the job though one before it failed.
			self.assertNotRegex(value(job, "if", 4) or "", r"always|failure|cancelled", name)
		for name in needs.keys() - {"check"}:
			before, waiting = set(), [name]
			while waiting:
				for other in needs[waiting.pop()]:
					if other not in before:
						before.add(other)
						waiting.append(other)
			self.assertIn("check", before, name)

	def test_only_a_release_may_write(self):
		text = (WORKFLOWS / "release.yml").read_text(encoding="utf-8")
		self.assertIn("\npermissions:\n  contents: read\n\n", text)
		writing = {name for name, job in self.jobs.items() if re.search(r"^ +[\w-]+: write$", job, re.M)}
		self.assertEqual(writing, {"release", "image-release"})
		for name in writing:
			self.assertEqual(value(self.jobs[name], "if", 4), RELEASES)

	def test_a_published_release_stays_as_it_is(self):
		step = steps(self.jobs["release"])["Release"]
		before, after = step.split("--clobber")
		self.assertRegex(before, r"\n\s+true\)\n\s+gh release upload \"\$REF\" dist/\* $")
		self.assertRegex(step, r"\n\s+false\)\n.*\n\s+exit 0\n\s+;;")
		self.assertRegex(after, r'gh release create "\$REF" .*--verify-tag')


class Actions(unittest.TestCase):
	def test_each_is_pinned_to_a_commit(self):
		for path in sorted(WORKFLOWS.glob("*.yml")):
			used = re.findall(r"^\s*(?:- )?uses:(.*)$", path.read_text(encoding="utf-8"), re.M)
			self.assertTrue(used, path.name)
			for action in used:
				self.assertRegex(action.strip(), rf"^{PINNED.pattern}$", path.name)

	def test_the_weekly_run_fails_for_an_advisory(self):
		deny = jobs("ci.yml")["deny"]
		only = "${{ matrix.checks == 'advisories' && github.event_name != 'schedule' }}"
		self.assertEqual(value(deny, "continue-on-error", 4), only)
		text = (WORKFLOWS / "ci.yml").read_text(encoding="utf-8")
		self.assertRegex(text, r"\n  schedule:\n.*- cron: ")


if __name__ == "__main__":
	unittest.main()
