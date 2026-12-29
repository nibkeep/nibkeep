//! A command run apart from the test and from the person at the computer: on Unix in a session
//! of its own, with no terminal to ask on, and on Windows in a console that nobody sees, and in
//! a job of its own; or, on both, with a terminal of its own, which the test types into. It
//! ends with what it started there, whether the test kills it, it ends by itself, or the test is
//! interrupted.

// Only a console of Windows draws its screen, but the tests of how it is read run everywhere.
#[cfg(any(windows, test))]
mod screen;
#[cfg(windows)]
mod windows;

use std::io::{ErrorKind, Read, Write};
#[cfg(unix)]
use std::process::Child;
use std::process::{ChildStdin, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[cfg(windows)]
use windows::Child;

/// The side of a terminal that the test types into: on Unix, also the one that it reads.
#[cfg(unix)]
type Terminal = std::fs::File;
#[cfg(windows)]
type Terminal = windows::Console;

/// A running command, with what it printed so far.
pub(crate) struct Process {
	child: Child,
	/// Its standard input, where the test writes to it, until the test closes it.
	stdin: Option<ChildStdin>,
	stdout: Arc<Mutex<Vec<u8>>>,
	/// What it printed on its standard error, or for a command at a terminal, what came from
	/// the terminal.
	stderr: Arc<Mutex<Vec<u8>>>,
	/// Its terminal, for a command at a terminal.
	terminal: Option<Terminal>,
	readers: Vec<JoinHandle<()>>,
	/// How it ended, once it has.
	ended: Option<ExitStatus>,
	#[cfg(windows)]
	job: Option<windows::Job>,
}

impl Process {
	/// Starts `command`, which writes to pipes that the process reads as it goes, and reads
	/// nothing: its standard input is empty.
	pub(crate) fn start(command: Command) -> Self {
		Self::start_reading(command, false)
	}

	/// Starts `command`, as [`Process::start`] does, with standard input that the test writes
	/// to, with [`Process::write`], if `input`.
	pub(crate) fn start_reading(mut command: Command, input: bool) -> Self {
		command
			.stdin(if input { Stdio::piped() } else { Stdio::null() })
			.stderr(Stdio::piped());
		Self::spawn(command, None)
	}

	/// Starts `command` at a terminal of its own, as a person runs it: the terminal is its
	/// controlling terminal, where it asks for passphrases, its standard input and its
	/// standard error, and the test types into it, with [`Process::type_at_terminal`]. Its
	/// standard output goes to a pipe, as for every command, for the test to compare.
	#[cfg(unix)]
	pub(crate) fn start_at_terminal(mut command: Command) -> Self {
		let (ours, its) = unix::open_terminal();
		command
			.stdin(its.try_clone().expect("shares the terminal"))
			.stderr(its);
		Self::spawn(command, Some(ours))
	}

	/// Starts `command`, which names its program by its full path and sets all its variables, at
	/// a terminal of its own, a pseudo-console, as on Unix.
	#[cfg(windows)]
	#[allow(clippy::needless_pass_by_value)] // As on Unix.
	pub(crate) fn start_at_terminal(command: Command) -> Self {
		let (console, drawn) = windows::Console::open();
		let (child, stdout) = console.start(&command);
		Self::started(child, None, stdout, Some(Box::new(drawn)), Some(console))
	}

	/// Starts `command`, whose standard input and error are set, with its standard output
	/// to a pipe, apart, and at `terminal` if it is given, the test's side of a terminal, which
	/// on Windows std starts nothing at.
	fn spawn(mut command: Command, terminal: Option<Terminal>) -> Self {
		command.stdout(Stdio::piped());
		apart(&mut command);
		#[cfg(unix)]
		if terminal.is_some() {
			unix::controlled_by_its_terminal(&mut command);
		}
		#[cfg(windows)]
		let alone = windows::starting();
		let mut child = command
			.spawn()
			.unwrap_or_else(|error| panic!("cannot start {command:?}: {error}"));
		#[cfg(windows)]
		drop(alone);
		// The command holds the test's copies of the terminal's other side: closed, the
		// terminal ends when the program and what it started have closed theirs.
		drop(command);
		#[cfg(unix)]
		unix::started(&child);
		let stdin = child.stdin.take();
		let stdout = child.stdout.take().expect("piped");
		let stderr = child.stderr.take().map(|piped| Box::new(piped) as _);
		#[cfg(unix)]
		let stderr = stderr.or_else(|| {
			let terminal = terminal.as_ref()?;
			Some(Box::new(terminal.try_clone().expect("reads the terminal")) as _)
		});
		#[cfg(windows)]
		let child = Child::from(child);
		Self::started(child, stdin, stdout, stderr, terminal)
	}

	/// The command that runs as `child`, with what it prints read from `printed`, and what it
	/// prints on its standard error, or what its terminal shows, from `errors`.
	fn started(
		child: Child,
		stdin: Option<ChildStdin>,
		printed: impl Read + Send + 'static,
		errors: Option<Box<dyn Read + Send>>,
		terminal: Option<Terminal>,
	) -> Self {
		#[cfg(windows)]
		let job = windows::Job::around(&child);
		let stdout = Arc::default();
		let stderr = Arc::default();
		let mut readers = vec![read_into(printed, Arc::clone(&stdout))];
		if let Some(errors) = errors {
			readers.push(read_into(errors, Arc::clone(&stderr)));
		}
		Self {
			child,
			stdin,
			stdout,
			stderr,
			terminal,
			readers,
			ended: None,
			#[cfg(windows)]
			job,
		}
	}

	/// Types `text` at its terminal, as keys that a person presses: `\r` for Enter. Returns
	/// whether it could: not without a terminal, or once the terminal ended.
	pub(crate) fn type_at_terminal(&mut self, text: &str) -> bool {
		self.terminal.as_mut().is_some_and(|terminal| {
			terminal
				.write_all(text.as_bytes())
				.and_then(|()| terminal.flush())
				.is_ok()
		})
	}

	/// What its terminal showed after the first `from` bytes, with the line ends of files,
	/// and how many bytes it showed in all.
	#[cfg(unix)]
	pub(crate) fn shown_since(&self, from: usize) -> (String, usize) {
		let shown = self.stderr.lock().unwrap_or_else(PoisonError::into_inner);
		let since = String::from_utf8_lossy(shown.get(from..).unwrap_or_default());
		(since.replace("\r\n", "\n"), shown.len())
	}

	/// What its terminal showed after the first `from` bytes of its text, with the line ends of
	/// files, and how many bytes that text has in all.
	#[cfg(windows)]
	pub(crate) fn shown_since(&self, from: usize) -> (String, usize) {
		let shown = self.stderr();
		let since = shown.as_bytes().get(from..).unwrap_or_default();
		(String::from_utf8_lossy(since).into_owned(), shown.len())
	}

	/// Whether its terminal would not show what is typed now, as when the program reads a
	/// passphrase: not without a terminal, or if its settings cannot be read.
	#[cfg(unix)]
	pub(crate) fn hides_typing(&self) -> bool {
		self.terminal.as_ref().and_then(unix::echoes) == Some(false)
	}

	/// Whether its terminal would not show what is typed now: always, as a console of Windows
	/// shows what is typed only when a program reads it, by the settings of that time. So a
	/// passphrase typed before the program hides it is not shown either.
	#[cfg(windows)]
	pub(crate) fn hides_typing(&self) -> bool {
		self.terminal.is_some()
	}

	/// Writes `text` to its standard input. Returns whether it could: not once it ended, or
	/// its input was closed.
	pub(crate) fn write(&mut self, text: &str) -> bool {
		self.stdin.as_mut().is_some_and(|stdin| {
			stdin
				.write_all(text.as_bytes())
				.and_then(|()| stdin.flush())
				.is_ok()
		})
	}

	/// Closes its standard input, which it then reads to the end.
	pub(crate) fn close_input(&mut self) {
		self.stdin = None;
	}

	/// What it printed so far on its standard output.
	pub(crate) fn stdout(&self) -> String {
		text(&self.stdout)
	}

	/// What it printed so far on its standard error, or for a command at a terminal, what
	/// the terminal showed, with the line ends of files.
	pub(crate) fn stderr(&self) -> String {
		if self.terminal.is_none() {
			return text(&self.stderr);
		}
		#[cfg(unix)]
		return text(&self.stderr).replace("\r\n", "\n");
		#[cfg(windows)]
		return screen::text(&self.stderr.lock().unwrap_or_else(PoisonError::into_inner));
	}

	/// How it ended, if it has: then, what it started has ended too, and what it printed has
	/// all been read.
	pub(crate) fn ended(&mut self) -> Option<ExitStatus> {
		if self.ended.is_some() {
			return self.ended;
		}
		// On Unix, what it started is ended before it is waited for: until then, its
		// process group cannot be another's.
		#[cfg(unix)]
		if unix::exited(&self.child) {
			unix::kill_group(&self.child);
		} else {
			return None;
		}
		if let Some(status) = self.child.try_wait().expect("looks at the program") {
			self.end_the_rest();
			self.ended = Some(status);
		}
		self.ended
	}

	/// Waits until it ends, for as long as `patience`.
	pub(crate) fn wait(&mut self, patience: Duration) -> Option<ExitStatus> {
		let started = Instant::now();
		loop {
			if let Some(status) = self.ended() {
				return Some(status);
			}
			if started.elapsed() >= patience {
				return None;
			}
			std::thread::sleep(Duration::from_millis(10));
		}
	}

	/// Interrupts it, with what it started, as Ctrl-C on a terminal does, unless it ended. On
	/// Windows, that takes a terminal, where the test types Ctrl-C: a program can send it only
	/// to those that share its own console.
	pub(crate) fn interrupt(&mut self) {
		if self.ended().is_none() {
			#[cfg(unix)]
			unix::interrupt_group(&self.child);
			#[cfg(windows)]
			assert!(self.type_at_terminal("\x03"), "no terminal takes Ctrl-C");
		}
	}

	/// Asks it to end, with what it started, with SIGTERM, unless it ended.
	#[cfg(unix)]
	pub(crate) fn terminate(&mut self) {
		if self.ended().is_none() {
			unix::terminate_group(&self.child);
		}
	}

	/// Kills it at once, with what it started, and waits until it is gone.
	pub(crate) fn kill(&mut self) -> ExitStatus {
		if let Some(status) = self.ended {
			return status;
		}
		#[cfg(unix)]
		unix::kill_group(&self.child);
		#[cfg(windows)]
		if let Some(job) = &self.job {
			job.kill();
		}
		let _ = self.child.kill();
		let status = self.child.wait().expect("waits for the program");
		self.end_the_rest();
		self.ended = Some(status);
		status
	}

	/// Ends what it started and left running, which on Unix is done before it is waited for,
	/// and waits a little for the rest of what it printed: not for ever, in case something it
	/// started holds its output open.
	fn end_the_rest(&mut self) {
		#[cfg(unix)]
		unix::ended(&self.child);
		#[cfg(windows)]
		if let Some(job) = &self.job {
			job.kill();
		}
		// A console ends only when it is closed, and then shows the last that was printed.
		#[cfg(windows)]
		if let Some(console) = &mut self.terminal {
			console.close();
		}
		let started = Instant::now();
		while self.readers.iter().any(|reader| !reader.is_finished())
			&& started.elapsed() < Duration::from_secs(5)
		{
			std::thread::sleep(Duration::from_millis(5));
		}
	}
}

impl Drop for Process {
	fn drop(&mut self) {
		self.kill();
	}
}

fn text(bytes: &Mutex<Vec<u8>>) -> String {
	String::from_utf8_lossy(&bytes.lock().unwrap_or_else(PoisonError::into_inner)).into_owned()
}

/// Reads all that `from` gives into `into`, on a thread of its own.
fn read_into(mut from: impl Read + Send + 'static, into: Arc<Mutex<Vec<u8>>>) -> JoinHandle<()> {
	std::thread::spawn(move || {
		let mut buffer = [0; 8192];
		loop {
			match from.read(&mut buffer) {
				Ok(0) => break,
				Ok(read) => into
					.lock()
					.unwrap_or_else(PoisonError::into_inner)
					.extend_from_slice(&buffer[..read]),
				Err(error) if error.kind() == ErrorKind::Interrupted => {}
				Err(_) => break,
			}
		}
	})
}

/// Sets the command up to run apart: on Unix, a session of its own, so that it has no
/// controlling terminal, and a process group of its own, which ends with it; on Linux, also
/// killed when the thread that started it ends, as when the test is killed. On other Unixes,
/// a test killed at once, rather than interrupted, leaves its commands running.
#[cfg(unix)]
#[allow(unsafe_code)]
fn apart(command: &mut Command) {
	use std::os::unix::process::CommandExt;
	// SAFETY: between fork and exec, the closure calls only setsid and prctl, which are
	// async-signal-safe, and allocates nothing.
	unsafe {
		command.pre_exec(|| {
			if libc::setsid() == -1 {
				return Err(std::io::Error::last_os_error());
			}
			#[cfg(target_os = "linux")]
			if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) == -1 {
				return Err(std::io::Error::last_os_error());
			}
			Ok(())
		});
	}
}

/// Sets the command up to run apart: on Windows, a console of its own that nobody sees, so
/// that it never reads the person's keys, and that what it starts, such as Git, opens no
/// window either. A question that it asks there waits until the test kills it.
#[cfg(windows)]
fn apart(command: &mut Command) {
	use std::os::windows::process::CommandExt;
	const CREATE_NO_WINDOW: u32 = 0x0800_0000;
	command.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(unix)]
mod unix {
	use std::ffi::CStr;
	use std::fs::{File, OpenOptions};
	use std::os::fd::AsRawFd;
	use std::os::unix::fs::OpenOptionsExt;
	use std::os::unix::process::CommandExt;
	use std::process::{Child, Command};
	use std::sync::{Mutex, Once, PoisonError};

	/// A new terminal, a pseudo-terminal: the side that the test reads and types into, and
	/// the side that the program has. Both are closed in the programs that other tests start
	/// meanwhile, as std opens every file, and neither becomes the test's own terminal.
	#[allow(unsafe_code)]
	pub(super) fn open_terminal() -> (File, File) {
		/// `ptsname` names the other side in a buffer of its own, which another call
		/// overwrites.
		static NAMING: Mutex<()> = Mutex::new(());
		let ours = OpenOptions::new()
			.read(true)
			.write(true)
			.custom_flags(libc::O_NOCTTY)
			.open("/dev/ptmx")
			.expect("opens a pseudo-terminal");
		let fd = ours.as_raw_fd();
		let its_name = {
			let _naming = NAMING.lock().unwrap_or_else(PoisonError::into_inner);
			// SAFETY: the calls take the descriptor of a pseudo-terminal that `ours` holds
			// open. ptsname's buffer is read before the lock goes, and only this function
			// calls it in the test.
			unsafe {
				assert!(
					libc::grantpt(fd) == 0 && libc::unlockpt(fd) == 0,
					"cannot unlock the pseudo-terminal: {}",
					std::io::Error::last_os_error()
				);
				let name = libc::ptsname(fd);
				assert!(!name.is_null(), "the pseudo-terminal has no name");
				CStr::from_ptr(name).to_owned()
			}
		};
		let its = OpenOptions::new()
			.read(true)
			.write(true)
			.custom_flags(libc::O_NOCTTY)
			.open(its_name.to_str().expect("a path in UTF-8"))
			.expect("opens the program's side of the pseudo-terminal");
		(ours, its)
	}

	/// Makes the terminal of the command's standard input its controlling terminal, as a
	/// terminal is of the programs that a person starts there: where `/dev/tty` leads, which
	/// passphrases are read from. It must come after [`super::apart`], as only the leader of
	/// a session without one takes a controlling terminal.
	#[allow(unsafe_code)]
	pub(super) fn controlled_by_its_terminal(command: &mut Command) {
		// SAFETY: between fork and exec, the closure calls only ioctl, which is
		// async-signal-safe, and allocates nothing. Standard input is the terminal by then.
		unsafe {
			command.pre_exec(|| {
				if libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY as _, 0) == -1 {
					return Err(std::io::Error::last_os_error());
				}
				Ok(())
			});
		}
	}

	/// Whether the terminal shows what is typed: the settings of a pseudo-terminal, which its
	/// two sides share. `None` if they cannot be read.
	#[allow(unsafe_code)]
	pub(super) fn echoes(terminal: &File) -> Option<bool> {
		// SAFETY: `settings` is a zeroed structure on the stack that tcgetattr fills, for a
		// descriptor that `terminal` holds open.
		unsafe {
			let mut settings: libc::termios = std::mem::zeroed();
			(libc::tcgetattr(terminal.as_raw_fd(), &raw mut settings) == 0)
				.then_some(settings.c_lflag & libc::ECHO != 0)
		}
	}

	/// The process groups of the commands running, which an interruption of the test ends:
	/// in sessions of their own, they do not get the terminal's Ctrl-C.
	static RUNNING: Mutex<Vec<libc::pid_t>> = Mutex::new(Vec::new());

	fn group(child: &Child) -> Option<libc::pid_t> {
		libc::pid_t::try_from(child.id()).ok()
	}

	pub(super) fn started(child: &Child) {
		static HANDLER: Once = Once::new();
		HANDLER.call_once(|| {
			// Another handler of the test's own would win; then that one cleans up.
			let _ = ctrlc::set_handler(|| {
				for &group in RUNNING
					.lock()
					.unwrap_or_else(PoisonError::into_inner)
					.iter()
				{
					signal_group(group);
				}
				std::process::exit(130);
			});
		});
		if let Some(group) = group(child) {
			RUNNING
				.lock()
				.unwrap_or_else(PoisonError::into_inner)
				.push(group);
		}
	}

	/// Whether the command has exited, without waiting for it: until it is waited for, its
	/// process ID, and so its group's, stays its own.
	#[allow(unsafe_code)]
	pub(super) fn exited(child: &Child) -> bool {
		let Some(pid) = group(child).and_then(|pid| libc::id_t::try_from(pid).ok()) else {
			return false;
		};
		// SAFETY: `info` is a zeroed structure on the stack that waitid fills; WNOWAIT leaves
		// the command to be waited for, and WNOHANG returns at once.
		unsafe {
			let mut info: libc::siginfo_t = std::mem::zeroed();
			let found = libc::waitid(
				libc::P_PID,
				pid,
				&raw mut info,
				libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
			);
			found == 0 && pid_of(&info) != 0
		}
	}

	/// The process that a `siginfo_t` that waitid filled tells of, or 0 for none.
	#[cfg(target_os = "linux")]
	#[allow(unsafe_code)]
	fn pid_of(info: &libc::siginfo_t) -> libc::pid_t {
		// SAFETY: waitid fills the field of the process for the codes it gives.
		unsafe { info.si_pid() }
	}

	#[cfg(not(target_os = "linux"))]
	fn pid_of(info: &libc::siginfo_t) -> libc::pid_t {
		info.si_pid
	}

	pub(super) fn ended(child: &Child) {
		if let Some(group) = group(child) {
			RUNNING
				.lock()
				.unwrap_or_else(PoisonError::into_inner)
				.retain(|&running| running != group);
		}
	}

	/// Kills the command's process group: the command, which leads it, and what it started
	/// that stayed in it.
	pub(super) fn kill_group(child: &Child) {
		if let Some(group) = group(child) {
			signal_group(group);
		}
	}

	/// Interrupts the command's process group, as Ctrl-C on a terminal does.
	pub(super) fn interrupt_group(child: &Child) {
		if let Some(group) = group(child) {
			send(group, libc::SIGINT);
		}
	}

	/// Asks the command's process group to end, as the system's service manager does.
	pub(super) fn terminate_group(child: &Child) {
		if let Some(group) = group(child) {
			send(group, libc::SIGTERM);
		}
	}

	fn signal_group(group: libc::pid_t) {
		send(group, libc::SIGKILL);
	}

	#[allow(unsafe_code)]
	fn send(group: libc::pid_t, signal: libc::c_int) {
		// SAFETY: killpg takes plain integers and touches no memory of this process. The
		// group is the one that the command leads, which lives on while it or a program
		// it started is in it.
		unsafe {
			libc::killpg(group, signal);
		}
	}
}

#[cfg(all(test, windows))]
mod tests {
	use super::*;

	/// The shell of Windows that runs `line`, with the variables that it needs.
	fn shell(line: &str) -> Command {
		let shell = std::env::var_os("ComSpec").expect("the shell's path");
		let mut command = Command::new(shell);
		command.args(["/d", "/v:on", "/c", line]).env_clear();
		for name in ["SystemRoot", "PATH"] {
			command.env(name, std::env::var_os(name).unwrap_or_default());
		}
		command
	}

	fn finished(process: &mut Process) -> Option<i32> {
		let status = process.wait(Duration::from_secs(60));
		status.expect("it ends by itself").code()
	}

	#[test]
	fn a_command_at_a_terminal_reads_and_shows_there_and_prints_apart() {
		let mut command =
			shell("(echo Shown)>&2& set /p name=& echo Printed !name!, %GREETING%& exit 7");
		command.env("GREETING", "Hello");
		let mut process = Process::start_at_terminal(command);
		assert!(process.type_at_terminal("Ada\r"));
		assert_eq!(finished(&mut process), Some(7));
		assert_eq!(process.stdout(), "Printed Ada, Hello\r\n");
		assert_eq!(process.stderr(), "Shown\nAda\n");
	}

	/// A command at a terminal that started a program which runs for ten minutes.
	fn pinging() -> Process {
		let mut process = Process::start_at_terminal(shell("ping -n 600 127.0.0.1"));
		let started = Instant::now();
		while !process.stdout().contains("127.0.0.1") {
			assert!(process.ended().is_none(), "{}", process.stdout());
			assert!(started.elapsed() < Duration::from_secs(60), "it starts");
			std::thread::sleep(Duration::from_millis(10));
		}
		process
	}

	#[test]
	fn a_command_at_a_terminal_is_killed_with_what_it_started() {
		let mut process = pinging();
		assert_eq!(process.kill().code(), Some(137));
		// What it started held its output open, which has ended.
		assert!(process.readers.iter().all(JoinHandle::is_finished));
	}

	#[test]
	fn ctrl_c_ends_what_runs_at_a_terminal() {
		let mut process = pinging();
		process.interrupt();
		// Long before the ten minutes are over.
		finished(&mut process);
	}

	#[test]
	fn a_terminal_shows_the_lines_that_scrolled_away_too() {
		let lines = usize::from(screen::ROWS.unsigned_abs()) * 2;
		let mut process = Process::start_at_terminal(shell(&format!(
			"(for /l %i in (1,1,{lines}) do @echo Line %i)>&2"
		)));
		assert_eq!(finished(&mut process), Some(0));
		let written = (1..=lines).fold(String::new(), |text, line| format!("{text}Line {line}\n"));
		assert_eq!(process.stderr(), written);
	}
}
