//! Reading a file that other programs save to, out of their way: with an *opportunistic lock*,
//! an oplock, which Windows asks its holder to give up as another program needs the file,
//! while that program waits.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::windows::fs::OpenOptionsExt as _;
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
use std::path::Path;
use std::ptr;

use windows_sys::Win32::Foundation::{
	ERROR_IO_PENDING, ERROR_SHARING_VIOLATION, GetLastError, WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::{
	FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAG_OVERLAPPED, FILE_SHARE_DELETE, FILE_SHARE_READ,
};
use windows_sys::Win32::System::IO::{DeviceIoControl, OVERLAPPED};
use windows_sys::Win32::System::Ioctl::{
	FSCTL_REQUEST_OPLOCK, OPLOCK_LEVEL_CACHE_HANDLE, OPLOCK_LEVEL_CACHE_READ,
	REQUEST_OPLOCK_INPUT_BUFFER, REQUEST_OPLOCK_INPUT_FLAG_REQUEST, REQUEST_OPLOCK_OUTPUT_BUFFER,
};
use windows_sys::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};

/// The form of a request for an oplock, and of its answer.
const OPLOCK_VERSION: u16 = 1;

/// A file open to read, which makes way for the programs that save it. One that wants to write
/// it, or to put another file in its place, waits until the next read here, which closes the
/// file and fails with [`io::ErrorKind::ResourceBusy`]. Without the lock, Windows would refuse
/// that program, as it lets no file take the place of an open one, however openly it is shared.
#[derive(Debug)]
pub struct YieldingFile {
	file: Option<File>,
	/// `None` where the file system gives no such lock, as on some network drives.
	lock: Option<Oplock>,
}

impl YieldingFile {
	/// Reads `file`, which is open at `path`, out of the way of other programs; `None` if one
	/// has it open for writing.
	///
	/// # Errors
	///
	/// What Windows says if it cannot open the file again.
	pub fn new(file: File, path: &Path) -> io::Result<Option<Self>> {
		let lock = match Oplock::take(path) {
			Ok(lock) => lock,
			Err(error) if is_refused(&error) => return Ok(None),
			Err(error) => return Err(error),
		};
		Ok(Some(Self {
			file: Some(file),
			lock,
		}))
	}

	/// The file, unless another program needed it.
	fn file(&mut self) -> io::Result<&mut File> {
		if self.lock.as_ref().is_some_and(Oplock::is_asked_for) {
			// The file first, so that the program waits until nothing is open.
			self.file = None;
			self.lock = None;
		}
		(self.file.as_mut()).ok_or_else(|| {
			io::Error::new(
				io::ErrorKind::ResourceBusy,
				"another program needed the file while it was read",
			)
		})
	}
}

impl Read for YieldingFile {
	fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
		self.file()?.read(buffer)
	}
}

impl Seek for YieldingFile {
	fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
		self.file()?.seek(to)
	}
}

impl Drop for YieldingFile {
	fn drop(&mut self) {
		// Before the lock, which else would refuse whoever waits for it.
		self.file = None;
	}
}

/// Whether a program has the file at `path` open for writing.
///
/// # Errors
///
/// What Windows says if the file cannot be opened for another reason.
pub fn is_open_for_writing(path: &Path) -> io::Result<bool> {
	match Oplock::take(path) {
		Ok(_) => Ok(false),
		Err(error) if is_refused(&error) => Ok(true),
		Err(error) => Err(error),
	}
}

/// Whether Windows refused to open a file for how another program has it open.
fn is_refused(error: &io::Error) -> bool {
	let refused = i32::try_from(ERROR_SHARING_VIOLATION).ok();
	error.raw_os_error().is_some() && error.raw_os_error() == refused
}

/// An oplock on a file, held until it is dropped.
#[derive(Debug)]
struct Oplock {
	/// The file, open in a way that lets nobody write it.
	file: Option<File>,
	/// Set as the request ends: once another program needs the file, or it is closed here.
	asked_for: OwnedHandle,
	/// What the request reads and writes until it ends.
	request: Box<Request>,
}

struct Request {
	input: REQUEST_OPLOCK_INPUT_BUFFER,
	output: REQUEST_OPLOCK_OUTPUT_BUFFER,
	waiting: OVERLAPPED,
}

impl std::fmt::Debug for Request {
	fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		formatter.debug_struct("Request").finish_non_exhaustive()
	}
}

// SAFETY: the pointers in the request are to an event that the oplock owns, and Windows writes
// to the request, which stays where it is, from whatever thread. If the thread that asked ends
// first, Windows ends the request, which sets the event.
unsafe impl Send for Oplock {}

impl Oplock {
	/// Takes an oplock on the file at `path`; `None` if its file system gives none.
	fn take(path: &Path) -> io::Result<Option<Self>> {
		let file = OpenOptions::new()
			.read(true)
			.share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
			.custom_flags(FILE_FLAG_OVERLAPPED | FILE_FLAG_OPEN_REPARSE_POINT)
			.open(path)?;
		// SAFETY: a plain call for an event of no name, which is owned from here on.
		let asked_for = unsafe {
			let event = CreateEventW(ptr::null(), 1, 0, ptr::null());
			if event.is_null() {
				return Err(io::Error::last_os_error());
			}
			OwnedHandle::from_raw_handle(event)
		};
		let mut request = Box::new(Request {
			input: REQUEST_OPLOCK_INPUT_BUFFER {
				StructureVersion: OPLOCK_VERSION,
				StructureLength: length_of::<REQUEST_OPLOCK_INPUT_BUFFER, u16>(),
				RequestedOplockLevel: OPLOCK_LEVEL_CACHE_READ | OPLOCK_LEVEL_CACHE_HANDLE,
				Flags: REQUEST_OPLOCK_INPUT_FLAG_REQUEST,
			},
			output: REQUEST_OPLOCK_OUTPUT_BUFFER {
				StructureVersion: OPLOCK_VERSION,
				StructureLength: length_of::<REQUEST_OPLOCK_OUTPUT_BUFFER, u16>(),
				..REQUEST_OPLOCK_OUTPUT_BUFFER::default()
			},
			waiting: OVERLAPPED {
				hEvent: asked_for.as_raw_handle(),
				..OVERLAPPED::default()
			},
		});
		// SAFETY: an open handle, and buffers of the lengths given, which stay where they are
		// until the request ends: `drop` waits for that.
		let (done, error) = unsafe {
			let done = DeviceIoControl(
				file.as_raw_handle(),
				FSCTL_REQUEST_OPLOCK,
				(&raw const request.input).cast(),
				length_of::<REQUEST_OPLOCK_INPUT_BUFFER, u32>(),
				(&raw mut request.output).cast(),
				length_of::<REQUEST_OPLOCK_OUTPUT_BUFFER, u32>(),
				ptr::null_mut(),
				&raw mut request.waiting,
			);
			(done, GetLastError())
		};
		// One that is granted goes on until another program needs the file.
		if done != 0 || error != ERROR_IO_PENDING {
			return Ok(None);
		}
		Ok(Some(Self {
			file: Some(file),
			asked_for,
			request,
		}))
	}

	/// Whether another program waits for the file.
	fn is_asked_for(&self) -> bool {
		// SAFETY: an event that this owns.
		unsafe { WaitForSingleObject(self.asked_for.as_raw_handle(), 0) == WAIT_OBJECT_0 }
	}
}

impl Drop for Oplock {
	fn drop(&mut self) {
		// Closing the file ends the request, and lets whoever waits for the file go on.
		self.file = None;
		// SAFETY: an event that this owns, which Windows sets as the request ends.
		unsafe { WaitForSingleObject(self.asked_for.as_raw_handle(), INFINITE) };
		// Only now may what the request wrote to go.
		let _ = &self.request;
	}
}

/// The length of a structure that Windows takes with its length.
fn length_of<T, N: TryFrom<usize> + Default>() -> N {
	N::try_from(size_of::<T>()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
	use std::fs;
	use std::path::PathBuf;
	use std::sync::mpsc;
	use std::thread;
	use std::time::{Duration, Instant};

	use super::*;

	/// A new file of the test `name`, of a few pieces, with its folder.
	fn file(name: &str) -> (PathBuf, PathBuf) {
		let folder = std::env::temp_dir().join(format!(
			"nibkeep-drives-yielding-{name}-{}",
			std::process::id()
		));
		let _ = fs::remove_dir_all(&folder);
		fs::create_dir_all(&folder).expect("makes a folder");
		let path = folder.join("notes.txt");
		fs::write(&path, vec![b'x'; 10_000]).expect("writes");
		(folder, path)
	}

	fn open(path: &Path) -> YieldingFile {
		let file = File::open(path).expect("opens");
		(YieldingFile::new(file, path).expect("reads")).expect("nobody writes it")
	}

	#[test]
	fn a_file_that_a_program_writes_is_known() {
		let (folder, path) = file("written");
		assert!(!is_open_for_writing(&path).expect("tells"));
		let writer = OpenOptions::new().append(true).open(&path).expect("opens");
		assert!(is_open_for_writing(&path).expect("tells"));
		let reader = File::open(&path).expect("opens");
		let refused = YieldingFile::new(reader, &path).expect("tells");
		assert!(refused.is_none());
		drop(writer);
		assert!(!is_open_for_writing(&path).expect("tells"));
		// One that only reads it is in nobody's way.
		let _reader = File::open(&path).expect("opens");
		assert!(!is_open_for_writing(&path).expect("tells"));
		let missing = is_open_for_writing(&folder.join("none.txt")).expect_err("is not there");
		assert_eq!(missing.kind(), io::ErrorKind::NotFound);
		let _ = fs::remove_dir_all(&folder);
	}

	#[test]
	fn a_file_is_read_whole_and_from_where_it_is_asked() {
		let (folder, path) = file("whole");
		let mut reading = open(&path);
		let mut held = Vec::new();
		reading.read_to_end(&mut held).expect("reads");
		assert_eq!(held.len(), 10_000);
		assert_eq!(reading.seek(SeekFrom::Start(9_990)).expect("seeks"), 9_990);
		held.clear();
		reading.read_to_end(&mut held).expect("reads");
		assert_eq!(held.len(), 10);
		drop(reading);
		let _ = fs::remove_dir_all(&folder);
	}

	/// Has another thread do something with a file that is being read, checks that it waits,
	/// and that it is done once the reading stops.
	fn waits(name: &str, change: impl FnOnce(&Path) -> io::Result<()> + Send + 'static) {
		let (folder, path) = file(name);
		let mut reading = open(&path);
		let mut piece = [0; 100];
		reading.read_exact(&mut piece).expect("reads");
		let (tell, told) = mpsc::channel();
		let changing = path.clone();
		let program = thread::spawn(move || {
			let _ = tell.send(change(&changing));
		});
		// The thread may take a while to come to the file, on a busy computer.
		let started = Instant::now();
		let stopped = loop {
			let early = told.recv_timeout(Duration::from_millis(300));
			assert!(early.is_err(), "it waits while the file is open here");
			match reading.rewind().and_then(|()| reading.read(&mut piece)) {
				Ok(_) => assert!(started.elapsed() < Duration::from_secs(20), "no way made"),
				Err(stopped) => break stopped,
			}
		};
		assert_eq!(stopped.kind(), io::ErrorKind::ResourceBusy);
		(told.recv_timeout(Duration::from_secs(20)))
			.expect("goes on")
			.expect("and is not refused");
		program.join().expect("ends");
		assert_eq!(fs::read(&path).expect("reads"), b"saved");
		// What came after is read by who opens it anew.
		let again = reading.read(&mut piece).expect_err("stays closed");
		assert_eq!(again.kind(), io::ErrorKind::ResourceBusy);
		let _ = fs::remove_dir_all(&folder);
	}

	#[test]
	fn a_program_that_writes_the_file_waits_and_is_not_refused() {
		waits("saved", |path| fs::write(path, "saved"));
	}

	#[test]
	fn a_program_that_replaces_the_file_waits_and_is_not_refused() {
		waits("replaced", |path| {
			let beside = path.with_extension("tmp");
			fs::write(&beside, "saved")?;
			fs::rename(&beside, path)
		});
	}

	#[test]
	fn a_file_can_be_read_in_another_thread() {
		let (folder, path) = file("thread");
		let mut reading = open(&path);
		let read = thread::spawn(move || {
			let mut held = Vec::new();
			reading.read_to_end(&mut held).map(|_| held.len())
		});
		assert_eq!(read.join().expect("ends").expect("reads"), 10_000);
		let writer = fs::write(&path, "after");
		writer.expect("nothing is left open");
		let _ = fs::remove_dir_all(&folder);
	}
}
