"""Tests of scripts/tests-needed.py: which pull requests need the long tests.

    python3 -m unittest discover -s scripts/tests
"""

import importlib.util
import os
import pathlib
import subprocess
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent.parent
spec = importlib.util.spec_from_file_location("tests_needed", ROOT / "scripts" / "tests-needed.py")
tests_needed = importlib.util.module_from_spec(spec)
spec.loader.exec_module(tests_needed)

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


class Files(unittest.TestCase):
	def test_documents_scripts_and_forms_need_no_tests(self):
		for path in (
			"README.md", "AGENTS.md", "book.toml", "docs/Plan.md", "docs/spec/merge.md",
			"scripts/check-links.py", "scripts/tests/test_libraries.py",
			".github/dependabot.yml", ".github/ISSUE_TEMPLATE/bug.yml", ".github/workflows/release.yml",
		):
			self.assertFalse(tests_needed.matters(path), path)

	def test_everything_else_does(self):
		for path in (
			"Cargo.toml", "Cargo.lock", "clippy.toml", ".cargo/config.toml", ".gitattributes",
			"apps/nib/src/lib.rs", "crates/nibkeep/Cargo.toml", "crates/nibkeep/README.md",
			"fixtures/README.md", "fuzz/seeds/log/1", "rust-toolchain.toml", "a-new-folder/file",
			"docs.rs", "scriptsfoo/x.py",
		):
			self.assertTrue(tests_needed.matters(path), path)

	def test_what_decides_about_the_tests_is_tried_with_them(self):
		self.assertTrue(tests_needed.matters(".github/workflows/ci.yml"))
		self.assertTrue(tests_needed.matters("scripts/tests-needed.py"))

	def test_the_files_that_decide_are_where_they_are_named(self):
		for path in tests_needed.DECIDING:
			self.assertTrue((ROOT / path).is_file(), path)


class PullRequest(unittest.TestCase):
	"""What GitHub checks out for a pull request: its branch, merged into its base."""

	def setUp(self):
		folder = tempfile.TemporaryDirectory()
		self.addCleanup(folder.cleanup)
		self.repository = pathlib.Path(folder.name)
		self.git("init", "--quiet", "--initial-branch", "main")
		self.write("crates/model/src/lib.rs", "// A crate, with enough in it that Git sees a move.\n" * 9)
		self.write("docs/Plan.md", "# Plan\n")
		self.commit()
		self.git("switch", "--quiet", "--create", "docs/plan")

	def git(self, *arguments):
		subprocess.run(
			["git", *arguments], cwd=self.repository, env=ENVIRONMENT, check=True, capture_output=True,
		)

	def write(self, path, text):
		path = self.repository / path
		path.parent.mkdir(parents=True, exist_ok=True)
		path.write_text(text, encoding="utf-8")

	def commit(self):
		self.git("add", "--all")
		self.git("commit", "--quiet", "--message", "Change something")

	def merge(self):
		self.git("switch", "--quiet", "--detach", "main")
		self.git("merge", "--quiet", "--no-ff", "--message", "Merge the pull request", "docs/plan")

	def reasons(self):
		return tests_needed.reasons(self.repository)

	def test_documents_alone_need_no_tests(self):
		self.write("docs/Plan.md", "# The plan\n")
		self.commit()
		self.merge()
		self.assertEqual(self.reasons(), [])

	def test_every_commit_of_the_pull_request_counts(self):
		self.write("crates/model/src/lib.rs", "// Changed\n")
		self.commit()
		self.write("docs/Plan.md", "# The plan\n")
		self.commit()
		self.merge()
		self.assertEqual(self.reasons(), ["crates/model/src/lib.rs"])

	def test_what_main_got_meanwhile_does_not_count(self):
		self.write("docs/Plan.md", "# The plan\n")
		self.commit()
		self.git("switch", "--quiet", "main")
		self.write("crates/model/src/lib.rs", "// Changed on main\n")
		self.commit()
		self.merge()
		self.assertEqual(self.reasons(), [])

	def test_code_moved_among_the_documents_counts(self):
		self.git("mv", "crates/model/src/lib.rs", "docs/lib.md")
		self.commit()
		self.merge()
		self.assertEqual(self.reasons(), ["crates/model/src/lib.rs"])

	def test_code_deleted_counts(self):
		self.git("rm", "--quiet", "crates/model/src/lib.rs")
		self.commit()
		self.merge()
		self.assertEqual(self.reasons(), ["crates/model/src/lib.rs"])

	def test_a_name_beyond_ascii_is_read_whole(self):
		self.write("docs/Översikt.md", "# Översikt\n")
		self.write("crates/åäö.rs", "\n")
		self.commit()
		self.merge()
		self.assertEqual(self.reasons(), ["crates/åäö.rs"])

	def test_a_commit_that_merges_nothing_is_an_error(self):
		self.write("docs/Plan.md", "# The plan\n")
		self.commit()
		with self.assertRaises(SystemExit):
			self.reasons()


if __name__ == "__main__":
	unittest.main()
