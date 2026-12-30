//! The program's tests, one binary of them: each file is a module.

#![allow(clippy::disallowed_methods, clippy::disallowed_macros)] // Tests may.

mod mailboxes;
mod moves;
// Its tests end the program with signals, which Windows lacks.
#[cfg(unix)]
mod run;
mod settings;

use std::ffi::OsString;
use std::io::{BufRead as _, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

/// How long a test waits for what should come within moments.
const WAIT: Duration = Duration::from_secs(20);

/// A folder of the test's own, empty, under Cargo's folder for tests' files.
fn folder(name: &str) -> PathBuf {
	let folder = Path::new(env!("CARGO_TARGET_TMPDIR"))
		.join("nibrelay")
		.join(name);
	let _ = std::fs::remove_dir_all(&folder);
	std::fs::create_dir_all(&folder).expect("a folder");
	folder
}

/// `nibrelay` with these arguments and variables, and none of its own variables besides.
fn nibrelay(arguments: &[&str], variables: &[(&str, OsString)]) -> Command {
	let mut command = Command::new(env!("CARGO_BIN_EXE_nibrelay"));
	for (name, _) in std::env::vars_os() {
		if name.to_string_lossy().starts_with("NIBKEEP_RELAY_") {
			command.env_remove(name);
		}
	}
	command.args(arguments);
	for (name, value) in variables {
		command.env(name, value);
	}
	command
}

/// What `nibrelay` with these arguments and variables does, run to its end.
fn run(arguments: &[&str], variables: &[(&str, OsString)]) -> Output {
	nibrelay(arguments, variables)
		.stdin(Stdio::null())
		.output()
		.expect("runs")
}

/// Runs `nibrelay` to its end with `input` on its standard input.
fn run_with_input(arguments: &[&str], variables: &[(&str, OsString)], input: &str) -> Output {
	use std::io::Write as _;
	let mut child = nibrelay(arguments, variables)
		.stdin(Stdio::piped())
		.stdout(Stdio::piped())
		.stderr(Stdio::piped())
		.spawn()
		.expect("starts");
	child
		.stdin
		.take()
		.expect("its standard input")
		.write_all(input.as_bytes())
		.expect("writes");
	child.wait_with_output().expect("runs")
}

/// A running `nibrelay`, killed if the test ends before it.
struct Running {
	child: Child,
	lines: Receiver<String>,
	seen: Vec<String>,
}

impl Running {
	/// Starts `nibrelay`, reading its standard error line by line.
	fn start(arguments: &[&str], variables: &[(&str, OsString)]) -> Self {
		let mut child = nibrelay(arguments, variables)
			.stdin(Stdio::null())
			.stdout(Stdio::null())
			.stderr(Stdio::piped())
			.spawn()
			.expect("starts");
		let stderr = child.stderr.take().expect("its standard error");
		let (sender, lines) = channel();
		std::thread::spawn(move || {
			for line in BufReader::new(stderr).lines() {
				let Ok(line) = line else { break };
				if sender.send(line).is_err() {
					break;
				}
			}
		});
		Self {
			child,
			lines,
			seen: Vec::new(),
		}
	}

	/// Waits for the first line that begins with `start`, after those seen.
	fn line(&mut self, start: &str) -> String {
		let deadline = Instant::now() + WAIT;
		loop {
			let left = deadline.saturating_duration_since(Instant::now());
			match self.lines.recv_timeout(left) {
				Ok(line) => {
					self.seen.push(line.clone());
					if line.starts_with(start) {
						return line;
					}
				}
				Err(error) => panic!("no line {start:?} ({error}); it wrote {:#?}", self.seen),
			}
		}
	}

	/// The address after `label` in its line of the ports, as `HTTPS at 127.0.0.1:41234`.
	#[cfg(unix)]
	fn address(line: &str, label: &str) -> std::net::SocketAddr {
		let after = line
			.split(&format!("{label} at "))
			.nth(1)
			.expect("the port's label");
		after
			.split([',', ' '])
			.next()
			.and_then(|address| address.trim_end_matches('.').parse().ok())
			.expect("an address")
	}

	/// Sends it a signal, by its name, such as `TERM`, and waits for it to end: its
	/// status.
	#[cfg(unix)]
	fn signal(self, name: &str) -> Option<i32> {
		self.end(name).0
	}

	/// Sends it a signal, by its name, such as `TERM`, and waits for it to end: its
	/// status, and the lines that it wrote after those seen.
	#[cfg(unix)]
	fn end(mut self, name: &str) -> (Option<i32>, Vec<String>) {
		use std::sync::mpsc::RecvTimeoutError;
		let status = Command::new("kill")
			.args(["-s", name, &self.child.id().to_string()])
			.status()
			.expect("kill runs");
		assert!(status.success());
		let deadline = Instant::now() + WAIT;
		let status = loop {
			if let Some(status) = self.child.try_wait().expect("its status") {
				break status.code();
			}
			assert!(Instant::now() < deadline, "it did not end");
			std::thread::sleep(Duration::from_millis(20));
		};
		let mut rest = Vec::new();
		loop {
			let left = deadline.saturating_duration_since(Instant::now());
			match self.lines.recv_timeout(left) {
				Ok(line) => rest.push(line),
				Err(RecvTimeoutError::Disconnected) => break,
				Err(RecvTimeoutError::Timeout) => panic!("its standard error did not end"),
			}
		}
		(status, rest)
	}
}

impl Drop for Running {
	fn drop(&mut self) {
		let _ = self.child.kill();
		let _ = self.child.wait();
	}
}
