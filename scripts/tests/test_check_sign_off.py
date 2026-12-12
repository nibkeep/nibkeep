"""Tests of scripts/check-sign-off.py: which commits of a branch lack the sign-off.

    python3 -m unittest discover -s scripts/tests
"""

import importlib.util
import os
import pathlib
import subprocess
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent.parent
spec = importlib.util.spec_from_file_location("check_sign_off", ROOT / "scripts" / "check-sign-off.py")
check_sign_off = importlib.util.module_from_spec(spec)
spec.loader.exec_module(check_sign_off)

ADA = "Signed-off-by: Ada Lovelace <ada@example.org>"
# Git as nobody has configured it, so that no setting of this computer's takes part.
ENVIRONMENT = {
	**os.environ,
	"GIT_CONFIG_GLOBAL": os.devnull,
	"GIT_CONFIG_NOSYSTEM": "1",
	"GIT_AUTHOR_NAME": "Ada Lovelace",
	"GIT_AUTHOR_EMAIL": "ada@example.org",
	"GIT_COMMITTER_NAME": "Ada Lovelace",
	"GIT_COMMITTER_EMAIL": "ada@example.org",
}


class SignOff(unittest.TestCase):
	def setUp(self):
		folder = tempfile.TemporaryDirectory()
		self.addCleanup(folder.cleanup)
		self.repository = folder.name
		self.git("init", "--quiet", "--initial-branch", "main")
		self.commit("Start without a sign-off")
		self.git("switch", "--quiet", "--create", "fix/wrong-date")

	def git(self, *arguments, text=None):
		subprocess.run(
			["git", *arguments], cwd=self.repository, env=ENVIRONMENT, input=text, encoding="utf-8",
			check=True, capture_output=True,
		)

	def commit(self, message):
		self.git("commit", "--quiet", "--allow-empty", "--file", "-", text=message)

	def unsigned(self):
		"""The subjects of the commits that lack the sign-off, and how many were checked."""
		checked, missing = check_sign_off.unsigned("main", self.repository)
		return checked, [subject for _, subject in missing]

	def test_only_the_commits_that_the_base_lacks_are_checked(self):
		self.assertEqual(self.unsigned(), (0, []))
		self.commit(f"Fix the date\n\n{ADA}")
		self.assertEqual(self.unsigned(), (1, []))

	def test_every_commit_needs_the_line_and_the_oldest_comes_first(self):
		self.commit("Fix the date")
		self.commit(f"Fix the time\n\n{ADA}")
		self.commit("Test both\n\nA body, but no sign-off.")
		self.assertEqual(self.unsigned(), (3, ["Fix the date", "Test both"]))

	def test_git_itself_writes_a_line_that_counts(self):
		self.git("commit", "--quiet", "--allow-empty", "--signoff", "--message", "Fix the date")
		self.assertEqual(self.unsigned(), (1, []))

	def test_who_passes_on_a_change_may_sign_it_off(self):
		self.commit("Fix the date\n\nSigned-off-by: Grace Hopper <grace@example.org>")
		self.assertEqual(self.unsigned(), (1, []))

	def test_the_line_stands_among_other_trailers(self):
		self.commit(f"Fix the date\n\nFixes: #12\n{ADA}\nReviewed-by: Grace Hopper <grace@example.org>")
		self.assertEqual(self.unsigned(), (1, []))

	def test_a_line_without_a_name_or_an_address_does_not_count(self):
		for line in ("Signed-off-by:", "Signed-off-by: Ada Lovelace", "Signed-off-by: <ada@example.org>"):
			self.commit(f"Fix the date\n\n{line}")
		self.assertEqual(self.unsigned(), (3, ["Fix the date"] * 3))

	def test_speaking_of_a_sign_off_is_none(self):
		self.commit(f"Explain the sign-off\n\nThe line reads `{ADA}`,\nand git commit -s adds it.")
		self.assertEqual(self.unsigned(), (1, ["Explain the sign-off"]))

	def test_a_merge_needs_none_but_the_commits_it_brings_do(self):
		self.git("switch", "--quiet", "--create", "fix/wrong-time")
		self.commit("Fix the time")
		self.git("switch", "--quiet", "fix/wrong-date")
		self.commit(f"Fix the date\n\n{ADA}")
		self.git("merge", "--quiet", "--no-ff", "--message", "Merge the two", "fix/wrong-time")
		self.assertEqual(self.unsigned(), (2, ["Fix the time"]))

	def test_a_base_that_is_not_there_is_an_error(self):
		with self.assertRaises(SystemExit) as error:
			check_sign_off.unsigned("origin/main", self.repository)
		self.assertIn("origin/main", str(error.exception))

	def test_a_subject_cannot_write_to_the_terminal(self):
		self.commit("Fix \x1b[31mthe date")
		self.assertEqual(self.unsigned(), (1, ["Fix ?[31mthe date"]))


if __name__ == "__main__":
	unittest.main()
