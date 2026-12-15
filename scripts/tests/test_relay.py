"""Tests that the relay, nibrelay, holds no code of NibKeep that handles keys or libraries:
its package, nibkeep-relay-cli, depends on no crate of NibKeep's that opens a library, reads
a keystore or a key file, or applies changes (technical design, section 10.7). It may depend
on the crates that check changes and speak the protocols, and on those below them.

    python3 -m unittest discover -s scripts/tests
"""

import pathlib
import subprocess
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent.parent
# The crates of NibKeep's that nibrelay may not run: those that open a library, read a
# keystore or a key file, or apply changes, and those above them.
FORBIDDEN = {"nibkeep-store", "nibkeep-keys", "nibkeep-node", "nibkeep-app", "nibkeep"}
# The crates that nibrelay is expected to run: the relay's own, those that check changes and
# speak the protocols, and the key exchange that devices use.
EXPECTED = {
	"nibkeep-relay-cli", "nibkeep-relay", "nibkeep-tls", "nibkeep-log", "nibkeep-sync",
	"nibkeep-net",
}


def names(tree):
	"""The packages in the lines of `cargo tree` that name one package each, as `--prefix
	none` writes them."""
	return {line.split()[0] for line in tree.splitlines() if line.strip()}


def forbidden(tree):
	"""The crates of NibKeep's in `tree` that nibrelay may not run."""
	return sorted(names(tree) & FORBIDDEN)


class Relay(unittest.TestCase):
	def test_a_crate_that_handles_keys_or_libraries_is_found(self):
		tree = (
			"nibkeep-relay-cli v0.3.0 (/src/apps/nibrelay)\n"
			"nibkeep-relay v0.3.0 (/src/crates/nibkeep-relay)\n"
			"iroh-relay v1.7.0\n"
			"nibkeep-sync v0.3.0 (/src/crates/nibkeep-sync)\n"
			"nibkeep-keys v0.3.0 (/src/crates/nibkeep-keys)\n"
			"nibkeep-crypto v0.3.0 (/src/crates/nibkeep-crypto) (*)\n"
			"nibkeep v0.3.0 (/src/crates/nibkeep)\n"
			"nibkeep-store v0.3.0 (/src/crates/nibkeep-store) (*)\n"
			"nibkeep-storefront v0.3.0\n"
			"rustls v0.23.40\n"
		)
		self.assertEqual(forbidden(tree), ["nibkeep", "nibkeep-keys", "nibkeep-store"])

	def test_nibrelay_depends_on_no_crate_that_handles_keys_or_libraries(self):
		# Its normal and build dependencies on every platform, with the features that a build
		# of the package alone has: what goes into the program or builds it, and not what
		# tests it.
		done = subprocess.run(
			[
				"cargo", "tree", "--locked", "--package", "nibkeep-relay-cli", "--edges", "normal,build",
				"--target", "all", "--prefix", "none", "--format", "{p}",
			],
			cwd=ROOT, capture_output=True, encoding="utf-8", errors="replace",
		)
		self.assertEqual(done.returncode, 0, done.stderr)
		self.assertLessEqual(EXPECTED, names(done.stdout))
		self.assertEqual(forbidden(done.stdout), [])


if __name__ == "__main__":
	unittest.main()
