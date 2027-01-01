"""Tests of scripts/test-on-device.py: what the iPhone's runner writes into a test's app, how
it judges how the app ended, and how the other devices' runner runs each test by itself. Runs
anywhere, without a device.

    python3 -m unittest discover -s scripts/tests
"""

import contextlib
import importlib.util
import io
import os
import pathlib
import re
import shutil
import subprocess
import sys
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent.parent
sys.path.insert(0, str(ROOT / "scripts"))
spec = importlib.util.spec_from_file_location("test_on_device", ROOT / "scripts" / "test-on-device.py")
test_on_device = importlib.util.module_from_spec(spec)
spec.loader.exec_module(test_on_device)
Ios = test_on_device.Ios


class AppInfo(unittest.TestCase):
	def test_it_names_the_bundle_and_the_executable(self):
		info = Ios.info("org.example.Tests", "store-0123456789abcdef")
		self.assertEqual(info["CFBundleIdentifier"], "org.example.Tests")
		self.assertEqual(info["CFBundleExecutable"], "store-0123456789abcdef")
		self.assertEqual(info["MinimumOSVersion"], Ios.DEPLOYMENT_TARGET)

	def test_it_declares_the_service_that_replicas_announce(self):
		# iOS lets an app browse only the Bonjour services that it declares.
		discovery = (ROOT / "crates" / "nibkeep-net" / "src" / "discovery.rs").read_text(encoding="utf-8")
		kind = re.search(r'const KIND: &str = "([^"]+)";', discovery).group(1)
		info = Ios.info("org.example.Tests", "store-0123456789abcdef")
		self.assertEqual(info["NSBonjourServices"], [kind])
		self.assertTrue(info["NSLocalNetworkUsageDescription"])


class Debugger(unittest.TestCase):
	def test_it_is_xcodes_unless_another_is_named(self):
		xcodes = {"DEVELOPER_DIR": "/Xcode", "HOME": "/home"}
		self.assertEqual(Ios.debugger(xcodes), (["xcrun", "lldb"], xcodes))
		named = {**xcodes, "IOS_LLDB": "/tools/lldb"}
		self.assertEqual(Ios.debugger(named), (["/tools/lldb"], {"HOME": "/home", "IOS_LLDB": "/tools/lldb"}))


class Verdict(unittest.TestCase):
	def test_tests_that_pass_pass(self):
		self.assertEqual(Ios.verdict(0, 0, [True, True], []), (0, None))

	def test_a_failed_test_fails_whatever_devicectl_returns(self):
		# devicectl returns what the app returned since Xcode 27.2, and 0 before it.
		for launched in (0, 1):
			self.assertEqual(Ios.verdict(launched, 101, [True, False], []), (101, None))
		self.assertEqual(Ios.verdict(0, 0, [True, False], []), (101, None))

	def test_an_app_that_never_ended_with_a_code_was_not_launched_or_crashed(self):
		code, said = Ios.verdict(1, None, [], [])
		self.assertEqual(code, 1)
		self.assertIn("could not launch", said)
		code, said = Ios.verdict(0, None, [], [])
		self.assertEqual(code, 1)
		self.assertIn("crashed, or was ended", said)

	def test_tests_that_end_without_a_summary_crashed(self):
		code, said = Ios.verdict(0, 0, [], [])
		self.assertEqual(code, 1)
		self.assertIn("without a summary", said)

	def test_a_listing_has_no_summary(self):
		self.assertEqual(Ios.verdict(0, 0, [], ["--list"]), (0, None))
		self.assertEqual(Ios.verdict(1, 2, [], ["--help"]), (2, None))


class Here(test_on_device.Remote):
	"""This computer as the device, with a shell script as the test executable."""

	def shell(self, command):
		return subprocess.run(["sh", "-c", command], check=False).returncode

	def capture(self, command):
		done = subprocess.run(["sh", "-c", command], capture_output=True, text=True, check=False)
		return done.returncode, done.stdout

	def push(self, local, remote):
		shutil.copy(local, remote)
		return 0


# Lists what it is asked for, and runs the one test that it is given: each leaves a file in
# its folder, which must be empty before.
PROGRAM = """#!/bin/sh
case "$*" in
*--list*)
	printf 'a::passes: test\\na::waits: test\\n'
	case "$*" in *--skip*) ;; *) printf 'b::fails: test\\nb::crashes: test\\n' ;; esac
	exit ;;
esac
[ -z "$(ls)" ] && [ "$PWD" = "$NIBKEEP_TEST_DIR" ] && touch left || exit 3
case "$2" in
a::passes) echo "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured" ;;
a::waits) echo "test result: ok. 0 passed; 0 failed; 1 ignored; 0 measured" ;;
b::fails) echo "it is wrong" >&2; echo "test result: FAILED. 0 passed; 1 failed; 0 ignored"; exit 101 ;;
b::crashes) exit 134 ;;
esac
"""


@unittest.skipIf(os.name == "nt", "needs a shell")
class EachByItself(unittest.TestCase):
	def run_program(self, *arguments):
		with tempfile.TemporaryDirectory() as folder:
			program = pathlib.Path(folder) / "program"
			program.write_text(PROGRAM, encoding="utf-8")
			program.chmod(0o755)
			here = Here()
			here.directory = f"{folder}/device"
			os.mkdir(here.directory)
			said = io.StringIO()
			with contextlib.redirect_stdout(said):
				code = here.run(str(program), list(arguments))
			self.assertEqual(os.listdir(here.directory), [])
			return code, said.getvalue()

	def test_a_failure_and_a_crash_fail_the_run_and_say_what_was_printed(self):
		code, said = self.run_program()
		self.assertEqual(code, 101)
		self.assertIn("test a::passes ... ok", said)
		self.assertIn("test a::waits ... ignored", said)
		self.assertIn("test b::fails ... FAILED, with 101\nit is wrong", said)
		self.assertIn("test b::crashes ... FAILED, with 134", said)
		self.assertIn("test result: FAILED. 1 passed; 2 failed; 1 ignored", said)

	def test_tests_that_pass_pass(self):
		code, said = self.run_program("--skip", "b::", "--test-threads=1")
		self.assertEqual(code, 0)
		self.assertIn("test result: ok. 1 passed; 0 failed; 1 ignored", said)

	def test_what_chooses_tests_goes_to_the_list_alone(self):
		split = test_on_device.split_arguments
		self.assertEqual(
			split(["spaces::", "--skip", "slow", "--nocapture", "--test-threads", "2"]),
			(["spaces::", "--skip", "slow"], ["--nocapture"], 2),
		)
		self.assertEqual(
			split(["--exact", "a::b", "--ignored", "--test-threads=3"]),
			(["--exact", "a::b", "--ignored"], ["--ignored"], 3),
		)
		self.assertEqual(split([]), ([], [], None))


if __name__ == "__main__":
	unittest.main()
