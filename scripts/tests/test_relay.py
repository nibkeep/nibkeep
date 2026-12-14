"""Tests that the relay, nibrelay, holds no code of NibKeep that handles keys or libraries:
its package, nibkeep-relay-cli, depends on no crate of NibKeep's but the relay's own and
nibkeep-tls, the key exchange that devices use (technical design, section 10.7).

    python3 -m unittest discover -s scripts/tests
"""

import pathlib
import subprocess
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent.parent
# The crates of NibKeep's that nibrelay may run.
RELAY = {"nibkeep-relay-cli", "nibkeep-relay", "nibkeep-tls"}


def foreign(tree):
	"""The crates of NibKeep's, other than the relay's, in the lines of `cargo tree` that
	name one package each, as `--prefix none` writes them."""
	names = {line.split()[0] for line in tree.splitlines() if line.strip()}
	return sorted(name for name in names if name.startswith("nibkeep") and name not in RELAY)


class Relay(unittest.TestCase):
	def test_a_crate_of_nibkeep_s_other_than_the_relay_s_is_found(self):
		tree = (
			"nibkeep-relay-cli v0.3.0 (/src/apps/nibrelay)\n"
			"nibkeep-relay v0.3.0 (/src/crates/nibkeep-relay)\n"
			"iroh-relay v1.7.0\n"
			"nibkeep-tls v0.3.0 (/src/crates/nibkeep-tls)\n"
			"nibkeep-keys v0.3.0 (/src/crates/nibkeep-keys)\n"
			"nibkeep-crypto v0.3.0 (/src/crates/nibkeep-crypto) (*)\n"
			"rustls v0.23.40\n"
		)
		self.assertEqual(foreign(tree), ["nibkeep-crypto", "nibkeep-keys"])

	def test_nibrelay_depends_on_no_crate_of_nibkeep_s_but_the_relay_s_and_tls(self):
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
		self.assertIn("nibkeep-relay ", done.stdout)
		self.assertEqual(foreign(done.stdout), [])


if __name__ == "__main__":
	unittest.main()
