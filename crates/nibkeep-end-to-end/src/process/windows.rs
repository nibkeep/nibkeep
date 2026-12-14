//! What running a command apart takes on Windows: a job, which ends with everything that was
//! started in it, and for a command at a terminal, a pseudo-console, in which std starts no
//! program, and a window station, whose clipboard is not the person's.

use std::ffi::OsStr;
use std::io::{self, PipeReader, PipeWriter, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::ExitStatusExt;
use std::process::{Command, ExitStatus};
use std::ptr::{null, null_mut};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

use windows_sys::Win32::Foundation::{
	CloseHandle, GENERIC_ALL, HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation, WAIT_OBJECT_0,
	WAIT_TIMEOUT,
};
use windows_sys::Win32::System::Console::{
	COORD, ClosePseudoConsole, CreatePseudoConsole, HPCON, SetConsoleCtrlHandler,
};
use windows_sys::Win32::System::JobObjects::{
	AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
	JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
	SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::StationsAndDesktops::{
	CreateDesktopW, CreateWindowStationW, GetProcessWindowStation, GetUserObjectInformationW,
	SetProcessWindowStation, UOI_NAME,
};
use windows_sys::Win32::System::Threading::{
	CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList,
	EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, INFINITE, InitializeProcThreadAttributeList,
	PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOEXW,
	TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
};

use super::screen;

/// How many cells a line of a console has: more than any line that `nib` prints, so that it
/// breaks none.
const COLUMNS: i16 = 1000;

/// Waits until no other command is being started, and holds that until the guard goes. A
/// program gets every handle of the test that is open for its children at the time, so one
/// started meanwhile would hold the output of a command at a terminal open.
pub(super) fn starting() -> MutexGuard<'static, ()> {
	static STARTING: Mutex<()> = Mutex::new(());
	STARTING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The desktop of a window station of the tests' own, named as `CreateProcessW` takes it. A
/// clipboard belongs to a window station, so what is started there copies to a clipboard that
/// is not the person's, and shows them no window. Called while no other command is started, as
/// the test's process enters the station for a moment to make the desktop there.
#[allow(unsafe_code)]
fn desktop(_alone: &MutexGuard<'static, ()>) -> &'static [u16] {
	static DESKTOP: OnceLock<Vec<u16>> = OnceLock::new();
	DESKTOP.get_or_init(|| {
		let check = |done: bool| {
			assert!(
				done,
				"cannot make a window station: {}",
				io::Error::last_os_error()
			);
		};
		let mut name = [0_u16; 256];
		// SAFETY: the pointers are to texts that end with a zero and to a buffer, given with
		// its size, which live until the block ends, or are null where Windows takes that. The
		// handles are the ones that Windows gave, checked, and the two made here are never
		// closed, so that the station lasts as long as the test's process.
		unsafe {
			// Only an administrator may name one: Windows names it after the person's session,
			// and gives the same one again.
			let station = CreateWindowStationW(null(), 0, GENERIC_ALL, null());
			check(!station.is_null());
			let persons = GetProcessWindowStation();
			check(SetProcessWindowStation(station) != 0);
			let desktop = CreateDesktopW(
				wide(OsStr::new("tests")).as_ptr(),
				null(),
				null(),
				0,
				GENERIC_ALL,
				null(),
			);
			let made = io::Error::last_os_error();
			check(SetProcessWindowStation(persons) != 0);
			assert!(!desktop.is_null(), "cannot make a desktop: {made}");
			check(
				GetUserObjectInformationW(
					station,
					UOI_NAME,
					name.as_mut_ptr().cast(),
					u32::try_from(size_of_val(&name)).expect("a small buffer"),
					null_mut(),
				) != 0,
			);
		}
		let name = name.split(|symbol| *symbol == 0).next().expect("a name");
		let name = String::from_utf16(name).expect("a name in Unicode");
		wide(OsStr::new(&format!("{name}\\tests")))
	})
}

/// A command that was started: std's own can only be one that std started.
pub(super) struct Child(OwnedHandle);

impl From<std::process::Child> for Child {
	fn from(child: std::process::Child) -> Self {
		Self(child.into())
	}
}

impl Child {
	/// How it ended, if it has.
	pub(super) fn try_wait(&self) -> io::Result<Option<ExitStatus>> {
		self.wait_for(0)
	}

	/// Waits until it ends.
	pub(super) fn wait(&self) -> io::Result<ExitStatus> {
		self.wait_for(INFINITE)?
			.ok_or_else(|| io::Error::from(io::ErrorKind::TimedOut))
	}

	#[allow(unsafe_code)]
	fn wait_for(&self, milliseconds: u32) -> io::Result<Option<ExitStatus>> {
		let mut code = 0;
		// SAFETY: the calls take the process's handle, open as long as `self`, and a pointer to
		// a number on the stack.
		unsafe {
			match WaitForSingleObject(self.0.as_raw_handle(), milliseconds) {
				WAIT_OBJECT_0 => {}
				WAIT_TIMEOUT => return Ok(None),
				_ => return Err(io::Error::last_os_error()),
			}
			if GetExitCodeProcess(self.0.as_raw_handle(), &raw mut code) == 0 {
				return Err(io::Error::last_os_error());
			}
		}
		Ok(Some(ExitStatus::from_raw(code)))
	}

	/// Kills it, but not what it started, unless it has ended.
	#[allow(unsafe_code)]
	pub(super) fn kill(&self) -> io::Result<()> {
		// SAFETY: the handle is the process's, open as long as `self`.
		if unsafe { TerminateProcess(self.0.as_raw_handle(), 1) } == 0 {
			return Err(io::Error::last_os_error());
		}
		Ok(())
	}
}

/// A console with no window, a pseudo-console: it takes what the test writes to it as keys that
/// a person types, and draws what it shows into a pipe ([`screen::text`]). It is the console of
/// the programs started in it, where `CONIN$` leads, which passphrases are read from.
pub(super) struct Console {
	/// Until it is closed.
	console: Option<HPCON>,
	keys: PipeWriter,
}

impl Console {
	/// A new console, and what it draws, which must be read for it to go on.
	#[allow(unsafe_code)]
	pub(super) fn open() -> (Self, PipeReader) {
		let (its_keys, keys) = io::pipe().expect("a pipe");
		let (drawn, its_screen) = io::pipe().expect("a pipe");
		let size = COORD {
			X: COLUMNS,
			Y: screen::ROWS,
		};
		let mut console: HPCON = 0;
		// SAFETY: the call takes the handles of two pipes, which it copies for the console, and
		// a pointer to a number on the stack.
		let result = unsafe {
			CreatePseudoConsole(
				size,
				its_keys.as_raw_handle(),
				its_screen.as_raw_handle(),
				0,
				&raw mut console,
			)
		};
		assert!(
			result >= 0,
			"cannot open a pseudo-console: {}",
			io::Error::from_raw_os_error(result)
		);
		let console = Some(console);
		(Self { console, keys }, drawn)
	}

	/// Starts `command` in the console, with the console as its standard input and error, and
	/// its standard output apart, in the pipe returned. `command` names its program by its full
	/// path, and the program gets the variables set on it and no others. The console must be
	/// open still.
	#[allow(unsafe_code)]
	pub(super) fn start(&self, command: &Command) -> (Child, PipeReader) {
		let console = self.console.expect("the console is open");
		let (stdout, its_stdout) = io::pipe().expect("a pipe");
		let program = wide(command.get_program());
		let mut line = wide(OsStr::new(&command_line(command)));
		let mut environment: Vec<u16> = command
			.get_envs()
			.filter_map(|(name, value)| Some((name, value?)))
			.flat_map(|(name, value)| {
				name.encode_wide()
					.chain([u16::from(b'=')])
					.chain(wide(value))
			})
			.collect();
		// A zero ends the list, and where it is empty, two.
		environment.extend([0, 0]);
		let folder = command
			.get_current_dir()
			.map(|folder| wide(folder.as_ref()));
		let check = |done: i32| {
			assert!(
				done != 0,
				"cannot start {command:?}: {}",
				io::Error::last_os_error()
			);
		};

		let alone = starting();
		let desktop = desktop(&alone);
		// SAFETY: each pointer is to a buffer or structure that lives until the block ends: the
		// texts, which end with a zero, and of which Windows writes into the command line alone;
		// the list of attributes, as large as Windows asks, for one attribute; and its value, the
		// console's handle, which is open. The handles that CreateProcessW gives are owned, or
		// closed, here alone.
		let process = unsafe {
			// A program takes Ctrl-C only if its parent does, as the test does not when it was
			// itself started in a process group of its own.
			SetConsoleCtrlHandler(None, 0);
			let mut size = 0;
			// Without a list, it fails, and tells the size of one.
			InitializeProcThreadAttributeList(null_mut(), 1, 0, &raw mut size);
			let mut attributes = vec![0_usize; size.div_ceil(size_of::<usize>())];
			let attributes = attributes.as_mut_ptr().cast();
			check(InitializeProcThreadAttributeList(
				attributes,
				1,
				0,
				&raw mut size,
			));
			check(UpdateProcThreadAttribute(
				attributes,
				0,
				PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
				console as *const _,
				size_of::<HPCON>(),
				null_mut(),
				null(),
			));
			// The standard handles left empty become the console's.
			let mut startup: STARTUPINFOEXW = std::mem::zeroed();
			startup.StartupInfo.cb =
				u32::try_from(size_of::<STARTUPINFOEXW>()).expect("a small structure");
			startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
			startup.StartupInfo.hStdOutput = its_stdout.as_raw_handle();
			startup.StartupInfo.lpDesktop = desktop.as_ptr().cast_mut();
			startup.lpAttributeList = attributes;
			check(SetHandleInformation(
				its_stdout.as_raw_handle(),
				HANDLE_FLAG_INHERIT,
				HANDLE_FLAG_INHERIT,
			));
			let mut started: PROCESS_INFORMATION = std::mem::zeroed();
			check(CreateProcessW(
				program.as_ptr(),
				line.as_mut_ptr(),
				null(),
				null(),
				1,
				EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
				environment.as_ptr().cast(),
				folder.as_ref().map_or(null(), Vec::as_ptr),
				(&raw const startup).cast(),
				&raw mut started,
			));
			DeleteProcThreadAttributeList(attributes);
			CloseHandle(started.hThread);
			OwnedHandle::from_raw_handle(started.hProcess)
		};
		// The program holds its standard output alone, before another one is started.
		drop(its_stdout);
		(Child(process), stdout)
	}

	/// Closes it: it draws what it has not yet drawn, and what it draws ends.
	#[allow(unsafe_code)]
	pub(super) fn close(&mut self) {
		if let Some(console) = self.console.take() {
			// SAFETY: the console is this one's, and is closed only here.
			unsafe {
				ClosePseudoConsole(console);
			}
		}
	}
}

impl Write for Console {
	fn write(&mut self, keys: &[u8]) -> io::Result<usize> {
		self.keys.write(keys)
	}

	fn flush(&mut self) -> io::Result<()> {
		self.keys.flush()
	}
}

impl Drop for Console {
	fn drop(&mut self) {
		self.close();
	}
}

/// Text as Windows takes it, with the zero that ends it.
fn wide(text: &OsStr) -> Vec<u16> {
	text.encode_wide().chain([0]).collect()
}

/// The command line from which the program reads its name and its arguments again.
fn command_line(command: &Command) -> String {
	let words: Vec<String> = std::iter::once(command.get_program())
		.chain(command.get_args())
		.map(|word| quoted(word.to_str().expect("text in Unicode")))
		.collect();
	words.join(" ")
}

/// An argument as a program reads it from its command line, quoted as std does: in quotes only
/// if it is empty or holds a space, as the shell takes its options only without; each quote in
/// it after a backslash, and the backslashes before a quote doubled, also before the one that
/// ends it. Elsewhere, a backslash stands for itself.
fn quoted(argument: &str) -> String {
	let in_quotes = argument.is_empty() || argument.contains([' ', '\t']);
	let mut quoted = String::new();
	if in_quotes {
		quoted.push('"');
	}
	let mut backslashes = 0;
	for symbol in argument.chars() {
		if symbol == '"' {
			quoted.push_str(&"\\".repeat(backslashes + 1));
		}
		backslashes = if symbol == '\\' { backslashes + 1 } else { 0 };
		quoted.push(symbol);
	}
	if in_quotes {
		quoted.push_str(&"\\".repeat(backslashes));
		quoted.push('"');
	}
	quoted
}

/// A job that holds the command and what it starts, killed with them when it closes: when
/// the test ends it, or when the test's process ends, however it ends.
pub(super) struct Job(HANDLE);

impl Job {
	/// A job around `child`, if Windows makes one. A program that the command starts
	/// before it is in the job is not in it.
	#[allow(unsafe_code)]
	pub(super) fn around(child: &Child) -> Option<Self> {
		// SAFETY: the calls take a job handle that this function made and checked, the
		// child's own handle, which lives as long as `child`, and a pointer to a
		// structure on the stack, with its size.
		unsafe {
			let job = CreateJobObjectW(null(), null());
			if job.is_null() {
				return None;
			}
			let job = Self(job);
			let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
			limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
			let size = u32::try_from(size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>())
				.expect("a small structure");
			let limited = SetInformationJobObject(
				job.0,
				JobObjectExtendedLimitInformation,
				(&raw const limits).cast(),
				size,
			);
			let assigned = AssignProcessToJobObject(job.0, child.0.as_raw_handle());
			(limited != 0 && assigned != 0).then_some(job)
		}
	}

	/// Kills every program in the job, with an exit code that no program of NibKeep ends
	/// with by itself, as a signal's 128 + 9 is on Unix.
	#[allow(unsafe_code)]
	pub(super) fn kill(&self) {
		// SAFETY: the handle is this job's, open until it is dropped.
		unsafe {
			TerminateJobObject(self.0, 137);
		}
	}
}

impl Drop for Job {
	#[allow(unsafe_code)]
	fn drop(&mut self) {
		// SAFETY: the handle is this job's, and is closed only here.
		unsafe {
			CloseHandle(self.0);
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn an_argument_is_quoted_so_that_the_program_reads_it_as_it_is() {
		assert_eq!(quoted("init"), "init");
		assert_eq!(quoted(r"C:\drive\"), r"C:\drive\");
		assert_eq!(quoted(""), r#""""#);
		assert_eq!(quoted("name=Grace Hopper"), r#""name=Grace Hopper""#);
		assert_eq!(quoted(r"C:\USB drive\"), r#""C:\USB drive\\""#);
		assert_eq!(quoted(r#"a "nib" \" here"#), r#""a \"nib\" \\\" here""#);
	}
}
