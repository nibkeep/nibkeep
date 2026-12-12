"""Checks that every commit of a branch is signed off, as CONTRIBUTING.md asks.

    python3 scripts/check-sign-off.py [BASE]

Every commit that BASE lacks, `origin/main` unless given, needs a line
`Signed-off-by: NAME <EMAIL>` among the last lines of its message, as `git commit -s`
writes it. The name may be another than the author's, as of someone who passes on a
change. Merge commits need none.
"""

import pathlib
import re
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent

SIGNER = re.compile(r"[^<>]*[^<>\s][^<>]*<[^<>\s]+@[^<>\s]+>")


def printable(text):
	"""The text without what a terminal would act on: the commits may be anyone's."""
	return "".join(character if character.isprintable() else "?" for character in text)


def unsigned(base, repository=ROOT):
	"""How many commits the one checked out has over the base, and the hash and subject of
	each that is not signed off, the oldest first."""
	done = subprocess.run(
		[
			"git", "log", "-z", "--reverse", "--no-merges", "--no-show-signature",
			"--format=%h%n%s%n%(trailers:key=Signed-off-by,valueonly)", f"{base}..HEAD", "--",
		],
		cwd=repository, capture_output=True, encoding="utf-8", errors="replace",
	)
	if done.returncode != 0:
		sys.exit(f"the commits since {base} cannot be listed: {done.stderr.strip()}")
	commits = [commit.split("\n") for commit in done.stdout.split("\0") if commit]
	missing = [
		(short, printable(subject))
		for short, subject, *signers in commits
		if not any(SIGNER.fullmatch(signer.strip()) for signer in signers)
	]
	return len(commits), missing


def main():
	# A subject that the console cannot show is no reason to fail.
	sys.stdout.reconfigure(errors="replace")
	base = sys.argv[1] if len(sys.argv) > 1 else "origin/main"
	checked, missing = unsigned(base)
	print(f"checked {checked} commits since {base}")
	if not missing:
		return
	print("not signed off:")
	for short, subject in missing:
		print(f"  {short} {subject}")
	print(f"To add your sign-off to every commit of the branch: git rebase --signoff {base}")
	print("What it states, and how to push the branch then: CONTRIBUTING.md, Signing off your commits")
	sys.exit(1)


if __name__ == "__main__":
	main()
