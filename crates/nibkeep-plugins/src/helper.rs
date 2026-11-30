//! A plugin in a process of its own, for plugins that read secrets: a helper, which the app
//! starts for one run ([`run`]), gives what the run needs through a pipe, and reads the
//! answer back through another, after which the helper is gone. A plugin that escaped
//! Wasmtime there would find no unlocked library, no keys and no other secrets in its
//! process.
//!
//! The helper is a program of the app's, whose `main` calls [`serve`] with the function that
//! runs the plugin as the app's world calls it. It gets what [`crate::Host::save`] made, with
//! the host's key, so it compiles nothing, and runs with the host's options, overwriting the
//! plugin's memory if the host does. It leaves no core dump on Unix, and on Linux and Android
//! no other process of the person's may read its memory.
//!
//! The input and the answer are bytes, in whatever form the app chooses. Neither is written
//! anywhere but the two pipes, and the host's copies of them are overwritten as they are
//! dropped.

use std::io::{self, Read, Write};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use zeroize::Zeroizing;

use crate::{Error, Execution, Host, Limits, Options, Plugin, Stop};

/// What a request begins with, so that a program started as a helper by mistake, or one of
/// another version, refuses it.
const MAGIC: &[u8] = b"nibkeep plugin helper 1\n";

/// The most bytes of a message in a helper's answer, such as a trap's.
const MESSAGE: usize = 64 << 10;

/// The most bytes that a request may give the helper for the plugin or its input.
const REQUEST_PART: u64 = 1 << 30;

/// How often [`run`] looks whether the helper ended.
const POLL: Duration = Duration::from_millis(5);

/// How long [`run`] waits for the rest of an answer once the helper ended.
const GRACE: Duration = Duration::from_secs(1);

/// The answer's first byte when the run succeeded.
const ANSWERED: u8 = 0;

/// Runs a plugin in a helper, started by `command`, and gives back its answer.
///
/// `saved` is what [`Host::save`] made of the plugin on `host`; the helper runs it with
/// `host`'s options and `limits`, and the app's function given to [`serve`] gets `input`.
/// The helper's standard streams are the host's to use: its input and output are the pipes,
/// and what it writes to its standard error is dropped. On Windows it gets no console
/// window. A helper that has not ended within `timeout` is killed. Its answer may be no
/// longer than the plugin's ceiling of memory.
///
/// # Errors
///
/// Fails with what the helper's run failed with, such as [`Error::Stopped`], or with
/// [`Error::Helper`] if the helper did not start, ended without an answer, gave one that is
/// not one, or did not end within `timeout`.
pub fn run(
	host: &Host,
	command: &mut Command,
	saved: &[u8],
	limits: Limits,
	input: &[u8],
	timeout: Duration,
) -> Result<Zeroizing<Vec<u8>>, Error> {
	let failed = |what: &str, error: &io::Error| Error::Helper(format!("{what}: {error}"));
	// The watch starts first, so that no helper is ever left running without one.
	let (give_child, child_given) = mpsc::channel::<Child>();
	let watch = thread::Builder::new()
		.name("plugin helper".to_owned())
		.spawn(move || child_given.recv().ok().map(|child| watch(child, timeout)))
		.map_err(|error| failed("it could not be watched", &error))?;
	command
		.stdin(Stdio::piped())
		.stdout(Stdio::piped())
		.stderr(Stdio::null());
	#[cfg(windows)]
	{
		use std::os::windows::process::CommandExt;
		// No console window for a helper started by an app with a window.
		const CREATE_NO_WINDOW: u32 = 0x0800_0000;
		command.creation_flags(CREATE_NO_WINDOW);
	}
	let mut child = match command.spawn() {
		Ok(child) => child,
		Err(error) => {
			drop(give_child);
			let _ = watch.join();
			return Err(failed("it did not start", &error));
		}
	};
	let pipes = (child.stdin.take(), child.stdout.take());
	// The watch ends the helper at `timeout`, even while this thread waits to write.
	let _ = give_child.send(child);
	let (Some(mut to_helper), Some(from_helper)) = pipes else {
		return Err(Error::Helper("it has no pipes".to_owned()));
	};
	let wrote = write_request(&mut to_helper, host, saved, limits, input);
	drop(to_helper);
	// Read on a thread of its own, as a process that the helper started may hold its output
	// open after the helper ended.
	let (give_answer, answer_given) = mpsc::channel();
	let memory = limits.memory;
	thread::Builder::new()
		.name("plugin helper's answer".to_owned())
		.spawn(move || {
			let _ = give_answer.send(read_answer(from_helper, memory));
		})
		.map_err(|error| failed("its answer could not be read", &error))?;
	let (timed_out, status) = watch
		.join()
		.ok()
		.flatten()
		.ok_or_else(|| Error::Helper("its watch failed".to_owned()))?;
	if timed_out {
		return Err(Error::Helper(format!(
			"it did not answer within {timeout:?}"
		)));
	}
	let status = status.map_err(|error| failed("it could not be waited for", &error))?;
	// The helper wrote its answer before it ended, so reading it takes a moment at most.
	if let Ok(Some(answer)) = answer_given.recv_timeout(GRACE) {
		return answer;
	}
	Err(match status.code() {
		Some(0) if wrote.is_ok() => Error::Helper("its answer is not one".to_owned()),
		Some(code) => Error::Helper(format!("it ended with code {code}, without an answer")),
		None => Error::Helper("it was ended without an answer".to_owned()),
	})
}

/// Waits for `child` to end, killing it at `timeout`: whether it was killed, and how it ended.
fn watch(mut child: Child, timeout: Duration) -> (bool, io::Result<ExitStatus>) {
	let started = Instant::now();
	loop {
		match child.try_wait() {
			Ok(Some(status)) => return (false, Ok(status)),
			Ok(None) if started.elapsed() >= timeout => {
				let _ = child.kill();
				return (true, child.wait());
			}
			Ok(None) => thread::sleep(POLL),
			Err(error) => {
				let _ = child.kill();
				return (false, Err(error));
			}
		}
	}
}

/// Writes what the helper needs: the host's options, the limits, the plugin and the input.
fn write_request(
	out: &mut impl Write,
	host: &Host,
	saved: &[u8],
	limits: Limits,
	input: &[u8],
) -> io::Result<()> {
	out.write_all(MAGIC)?;
	let execution = match host.execution {
		Execution::Compiled => 0u8,
		Execution::Interpreted => 1,
	};
	out.write_all(&[execution, u8::from(host.wipe_memory)])?;
	out.write_all(&host.key)?;
	let deadline = u64::try_from(limits.deadline.as_micros()).unwrap_or(u64::MAX);
	out.write_all(&deadline.to_le_bytes())?;
	out.write_all(&(limits.memory as u64).to_le_bytes())?;
	for part in [saved, input] {
		out.write_all(&(part.len() as u64).to_le_bytes())?;
		out.write_all(part)?;
	}
	out.flush()
}

/// What a helper's answer says, if it gave one: its output, or how the run failed. Each part
/// is read into a buffer of its own size, which is overwritten as it is dropped.
fn read_answer(mut answer: impl Read, memory: usize) -> Option<Result<Zeroizing<Vec<u8>>, Error>> {
	let mut tag = [0];
	answer.read_exact(&mut tag).ok()?;
	let mut len = [0; 8];
	answer.read_exact(&mut len).ok()?;
	let len = usize::try_from(u64::from_le_bytes(len)).ok()?;
	let most = if tag[0] == ANSWERED { memory } else { MESSAGE };
	if len > most {
		return None;
	}
	let mut bytes = Zeroizing::new(vec![0; len]);
	answer.read_exact(&mut bytes).ok()?;
	if tag[0] == ANSWERED {
		return Some(Ok(bytes));
	}
	let message = String::from_utf8(bytes.to_vec()).ok()?;
	let error = match tag[0] {
		1 => Error::Host(message),
		2 => Error::Compile(message),
		3 => Error::Foreign,
		4 => Error::Link(message),
		5 => Error::Stopped(Stop::Deadline),
		6 => Error::Stopped(Stop::Memory),
		7 => Error::Stopped(Stop::Trap(message)),
		8 => Error::Stopped(Stop::Earlier),
		9 => Error::Helper(message),
		_ => return None,
	};
	Some(Err(error))
}

/// Serves one run in a helper: reads what [`run`] wrote to its standard input, runs the
/// plugin with `run_plugin`, and writes the answer to its standard output. An app's helper
/// program calls it first thing in its `main`, and ends when it returns.
///
/// `run_plugin` gets a host made with the app's host's options, the plugin loaded, the
/// limits, and the input; it builds the app's linker, prepares and starts the plugin, calls
/// it, and gives back the output. What it fails with goes back to the app as the error of
/// [`run`].
///
/// # Errors
///
/// Fails if the standard streams fail. A request that is not one is answered with
/// [`Error::Helper`].
pub fn serve(
	run_plugin: impl FnOnce(&Host, &Plugin, Limits, &[u8]) -> Result<Vec<u8>, Error>,
) -> io::Result<()> {
	harden();
	let outcome = match read_request(&mut io::stdin().lock()) {
		Ok(request) => Host::new(request.options)
			.and_then(|host| {
				let plugin = host.load(&request.saved)?;
				Ok((host, plugin))
			})
			.and_then(|(host, plugin)| run_plugin(&host, &plugin, request.limits, &request.input))
			.map(Zeroizing::new),
		Err(error) => Err(Error::Helper(format!("its request is not one: {error}"))),
	};
	let mut out = io::stdout().lock();
	match outcome {
		Ok(output) => {
			out.write_all(&[ANSWERED])?;
			out.write_all(&(output.len() as u64).to_le_bytes())?;
			out.write_all(&output)?;
		}
		Err(error) => {
			let (tag, message) = match error {
				Error::Host(message) => (1, message),
				Error::Compile(message) => (2, message),
				Error::Foreign => (3, String::new()),
				Error::Link(message) => (4, message),
				Error::Stopped(Stop::Deadline) => (5, String::new()),
				Error::Stopped(Stop::Memory) => (6, String::new()),
				Error::Stopped(Stop::Trap(message)) => (7, message),
				Error::Stopped(Stop::Earlier) => (8, String::new()),
				Error::Helper(message) => (9, message),
			};
			let mut message = message.into_bytes();
			message.truncate(MESSAGE);
			// A message cut inside a character is no longer UTF-8: cut it at a character.
			let valid =
				std::str::from_utf8(&message).map_or_else(|error| error.valid_up_to(), str::len);
			message.truncate(valid);
			out.write_all(&[tag])?;
			out.write_all(&(message.len() as u64).to_le_bytes())?;
			out.write_all(&message)?;
		}
	}
	out.flush()
}

/// What a helper is asked to run.
struct Request {
	options: Options,
	limits: Limits,
	saved: Zeroizing<Vec<u8>>,
	input: Zeroizing<Vec<u8>>,
}

/// Reads what [`write_request`] wrote, each part into a buffer of its own size, which is
/// overwritten as it is dropped.
fn read_request(input: &mut impl Read) -> io::Result<Request> {
	let invalid = |what: &str| io::Error::new(io::ErrorKind::InvalidData, what.to_owned());
	let mut magic = [0; MAGIC.len()];
	input.read_exact(&mut magic)?;
	if magic != MAGIC {
		return Err(invalid("it does not begin as one"));
	}
	let mut flags = [0; 2];
	input.read_exact(&mut flags)?;
	let execution = match flags[0] {
		0 => Execution::Compiled,
		1 => Execution::Interpreted,
		_ => return Err(invalid("no such way of running plugins")),
	};
	let mut key = Zeroizing::new([0; 32]);
	input.read_exact(key.as_mut())?;
	let mut number = [0; 8];
	input.read_exact(&mut number)?;
	let deadline = Duration::from_micros(u64::from_le_bytes(number));
	input.read_exact(&mut number)?;
	let memory =
		usize::try_from(u64::from_le_bytes(number)).map_err(|_| invalid("too much memory"))?;
	let mut part = || -> io::Result<Zeroizing<Vec<u8>>> {
		input.read_exact(&mut number)?;
		let len = u64::from_le_bytes(number);
		if len > REQUEST_PART {
			return Err(invalid("a part too long"));
		}
		let len = usize::try_from(len).map_err(|_| invalid("a part too long"))?;
		let mut bytes = Zeroizing::new(vec![0; len]);
		input.read_exact(&mut bytes)?;
		Ok(bytes)
	};
	let saved = part()?;
	let plugin_input = part()?;
	let options = Options {
		execution,
		cache_key: Some(*key),
		wipe_memory: flags[1] != 0,
		..Options::default()
	};
	Ok(Request {
		options,
		limits: Limits { deadline, memory },
		saved,
		input: plugin_input,
	})
}

/// Keeps the helper's memory to itself: no core dump on Unix, and on Linux and Android no
/// other process of the person's may read it or attach to it.
fn harden() {
	#[cfg(unix)]
	{
		let none = rustix::process::Rlimit {
			current: Some(0),
			maximum: Some(0),
		};
		let _ = rustix::process::setrlimit(rustix::process::Resource::Core, none);
	}
	#[cfg(any(target_os = "linux", target_os = "android"))]
	{
		let _ =
			rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable);
	}
}
