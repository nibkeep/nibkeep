"""Says whether a pull request needs the long tests: not if it changes only files that no
test of the workspace reads, such as the documents. For continuous integration, which
gives it what GitHub checks out: the pull request merged into its base.

    python3 scripts/tests-needed.py

It looks at the files changed, not at the branch's name, which may be wrong. A file that
it does not know needs the tests. To GITHUB_OUTPUT, if that is set, it writes
`tests=run` or `tests=skip`.
"""

import os
import pathlib
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent

# What no test of the workspace reads. The documents' links, the book and the scripts have
# checks of their own, which always run.
UNREAD = ("docs/", "scripts/", ".github/")
# But what decides whether and how the tests run is tried together with them.
DECIDING = (".github/workflows/ci.yml", "scripts/tests-needed.py")


def matters(path):
	"""Whether the tests may come out differently when this file changes."""
	if path in DECIDING:
		return True
	document = "/" not in path and path.endswith(".md")
	return not (document or path == "book.toml" or path.startswith(UNREAD))


def git(repository, *arguments):
	return subprocess.run(
		["git", *arguments], cwd=repository, capture_output=True, encoding="utf-8", errors="replace",
	)


def reasons(repository=ROOT):
	"""The files that the pull request changes and the tests need to run for."""
	# Without this, the last commit of a branch would be taken for all of it.
	if git(repository, "rev-parse", "--verify", "--quiet", "HEAD^2").returncode != 0:
		sys.exit("the commit checked out is no pull request merged into its base")
	# A file moved counts in both places, so that code moved out is seen.
	done = git(repository, "diff", "--name-only", "--no-renames", "-z", "HEAD^1", "HEAD", "--")
	if done.returncode != 0:
		sys.exit(f"the files changed cannot be listed: {done.stderr.strip()}")
	return [path for path in done.stdout.split("\0") if path and matters(path)]


def main():
	# A name that the console cannot show is no reason to fail.
	sys.stdout.reconfigure(errors="replace")
	found = reasons()
	if found:
		print("the tests run, as these files changed:")
		for path in found:
			# The names are the pull request's: nothing in them may speak to the terminal.
			print("- " + "".join(character if character.isprintable() else "?" for character in path))
	else:
		print("the tests are skipped: no file changed that they read")
	if output := os.environ.get("GITHUB_OUTPUT"):
		with open(output, "a", encoding="utf-8") as file:
			file.write(f"tests={'run' if found else 'skip'}\n")


if __name__ == "__main__":
	main()
