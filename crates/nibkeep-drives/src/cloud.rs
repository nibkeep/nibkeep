//! Files that take no space until a program opens them: the placeholders of Windows' Cloud
//! Files, in a folder that an app registered as a *sync root*. A placeholder shows its size and
//! time, and carries a name that the program which made it gave it. Its content comes from the
//! app as a program reads it; while the app does not run, reading it fails at once. Making,
//! naming and replacing placeholders asks nothing of the app.
//!
//! The library that has the calls, `cldapi.dll`, is loaded as they are first needed, as some
//! servers' Windows lack it.

use std::ffi::OsStr;
use std::fs::{File, Metadata, OpenOptions};
use std::io;
use std::mem;
use std::os::windows::ffi::OsStrExt as _;
use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::os::windows::io::AsRawHandle as _;
use std::path::Path;
use std::ptr;
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Foundation::{ERROR_NOT_A_CLOUD_FILE, ERROR_NOT_FOUND, HANDLE};
use windows_sys::Win32::Storage::CloudFilters::{
	CF_CONVERT_FLAG_ALWAYS_FULL, CF_CONVERT_FLAG_MARK_IN_SYNC, CF_CONVERT_FLAGS,
	CF_CREATE_FLAG_NONE, CF_CREATE_FLAGS, CF_FILE_RANGE, CF_FS_METADATA, CF_IN_SYNC_STATE_IN_SYNC,
	CF_PIN_STATE, CF_PIN_STATE_PINNED, CF_PIN_STATE_UNSPECIFIED,
	CF_PLACEHOLDER_CREATE_FLAG_MARK_IN_SYNC, CF_PLACEHOLDER_CREATE_INFO, CF_PLACEHOLDER_INFO_CLASS,
	CF_PLACEHOLDER_INFO_STANDARD, CF_PLACEHOLDER_STANDARD_INFO, CF_POPULATION_POLICY_ALWAYS_FULL,
	CF_REGISTER_FLAG_NONE, CF_REGISTER_FLAGS, CF_SET_PIN_FLAG_NONE, CF_SET_PIN_FLAGS,
	CF_SYNC_POLICIES, CF_SYNC_REGISTRATION, CF_SYNC_ROOT_INFO_CLASS, CF_SYNC_ROOT_INFO_STANDARD,
	CF_UPDATE_FLAG_ALLOW_PARTIAL, CF_UPDATE_FLAG_ALWAYS_FULL, CF_UPDATE_FLAG_DEHYDRATE,
	CF_UPDATE_FLAG_MARK_IN_SYNC, CF_UPDATE_FLAGS,
};
use windows_sys::Win32::Storage::FileSystem::{
	DELETE, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_PINNED,
	FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS, FILE_ATTRIBUTE_RECALL_ON_OPEN,
	FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_READ_DATA,
	FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA,
};
use windows_sys::Win32::System::IO::OVERLAPPED;
use windows_sys::Win32::System::LibraryLoader::{
	GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows_sys::core::{HRESULT, PCWSTR};

/// The most bytes of a placeholder's name, by the Cloud Files.
const LONGEST_NAME: usize = 4_096;

/// The name of a placeholder of which nothing is said, as it must have one.
const NO_NAME: &[u8] = b"-";

type Create = unsafe extern "system" fn(
	PCWSTR,
	*mut CF_PLACEHOLDER_CREATE_INFO,
	u32,
	CF_CREATE_FLAGS,
	*mut u32,
) -> HRESULT;
type Convert = unsafe extern "system" fn(
	HANDLE,
	*const std::ffi::c_void,
	u32,
	CF_CONVERT_FLAGS,
	*mut i64,
	*mut OVERLAPPED,
) -> HRESULT;
type Update = unsafe extern "system" fn(
	HANDLE,
	*const CF_FS_METADATA,
	*const std::ffi::c_void,
	u32,
	*const CF_FILE_RANGE,
	u32,
	CF_UPDATE_FLAGS,
	*mut i64,
	*mut OVERLAPPED,
) -> HRESULT;
type Info = unsafe extern "system" fn(
	HANDLE,
	CF_PLACEHOLDER_INFO_CLASS,
	*mut std::ffi::c_void,
	u32,
	*mut u32,
) -> HRESULT;
type RootInfo = unsafe extern "system" fn(
	PCWSTR,
	CF_SYNC_ROOT_INFO_CLASS,
	*mut std::ffi::c_void,
	u32,
	*mut u32,
) -> HRESULT;
type SetPin =
	unsafe extern "system" fn(HANDLE, CF_PIN_STATE, CF_SET_PIN_FLAGS, *mut OVERLAPPED) -> HRESULT;
type Register = unsafe extern "system" fn(
	PCWSTR,
	*const CF_SYNC_REGISTRATION,
	*const CF_SYNC_POLICIES,
	CF_REGISTER_FLAGS,
) -> HRESULT;
type Unregister = unsafe extern "system" fn(PCWSTR) -> HRESULT;

/// The calls of the Cloud Files that are used here.
struct Calls {
	register: Register,
	unregister: Unregister,
	create: Create,
	convert: Convert,
	update: Update,
	info: Info,
	root_info: RootInfo,
	set_pin: SetPin,
}

/// The calls, where this Windows has them.
fn calls() -> io::Result<&'static Calls> {
	static CALLS: OnceLock<Option<Calls>> = OnceLock::new();
	(CALLS.get_or_init(load).as_ref()).ok_or_else(|| {
		io::Error::new(
			io::ErrorKind::Unsupported,
			"this Windows has no Cloud Files",
		)
	})
}

fn load() -> Option<Calls> {
	let library: Vec<u16> = "cldapi.dll".encode_utf16().chain([0]).collect();
	// SAFETY: a zero-terminated name, looked for in the system's own folder alone. The library
	// is never let go of, so what is found in it stays.
	let library = unsafe {
		LoadLibraryExW(
			library.as_ptr(),
			ptr::null_mut(),
			LOAD_LIBRARY_SEARCH_SYSTEM32,
		)
	};
	if library.is_null() {
		return None;
	}
	// SAFETY: a library that is loaded, and a zero-terminated name.
	let find =
		|name: &'static std::ffi::CStr| unsafe { GetProcAddress(library, name.as_ptr().cast()) };
	// SAFETY: each is the call that the Windows SDK declares by that name, of the type here.
	unsafe {
		Some(Calls {
			register: mem::transmute::<unsafe extern "system" fn() -> isize, Register>(find(
				c"CfRegisterSyncRoot",
			)?),
			unregister: mem::transmute::<unsafe extern "system" fn() -> isize, Unregister>(find(
				c"CfUnregisterSyncRoot",
			)?),
			create: mem::transmute::<unsafe extern "system" fn() -> isize, Create>(find(
				c"CfCreatePlaceholders",
			)?),
			convert: mem::transmute::<unsafe extern "system" fn() -> isize, Convert>(find(
				c"CfConvertToPlaceholder",
			)?),
			update: mem::transmute::<unsafe extern "system" fn() -> isize, Update>(find(
				c"CfUpdatePlaceholder",
			)?),
			info: mem::transmute::<unsafe extern "system" fn() -> isize, Info>(find(
				c"CfGetPlaceholderInfo",
			)?),
			root_info: mem::transmute::<unsafe extern "system" fn() -> isize, RootInfo>(find(
				c"CfGetSyncRootInfoByPath",
			)?),
			set_pin: mem::transmute::<unsafe extern "system" fn() -> isize, SetPin>(find(
				c"CfSetPinState",
			)?),
		})
	}
}

/// What a call answered, as an error with Windows' own code, if it is one.
fn answered(answer: HRESULT) -> io::Result<()> {
	/// The part of Windows that errors of the system come from, `FACILITY_WIN32`, as a failure.
	const SYSTEM: u32 = 0x8007_0000;
	if answer >= 0 {
		return Ok(());
	}
	let code = answer.cast_unsigned();
	Err(io::Error::from_raw_os_error(
		if code & 0xffff_0000 == SYSTEM {
			(code & 0xffff).cast_signed()
		} else {
			answer
		},
	))
}

/// What a placeholder shows, and its name.
#[derive(Clone, Copy, Debug)]
pub struct Placeholder<'a> {
	/// What it is known by, of 4,096 bytes at most.
	pub name: &'a [u8],
	/// The size of its content, in bytes.
	pub size: u64,
	/// When its content was last changed.
	pub modified: SystemTime,
}

/// How a placeholder on the disk is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaceholderFound {
	/// Its name.
	pub name: Vec<u8>,
	/// Whether it may have been edited since it got its name, so that what it holds may not be
	/// what its name says.
	pub edited: bool,
	/// Whether it is as it was when it got its name, as File Explorer shows it. One that was
	/// only moved since is not in step, nor edited.
	pub in_step: bool,
}

/// Whether what a file holds is not all on the disk, so that reading it has the app that
/// provides it bring it.
#[must_use]
pub fn is_away(metadata: &Metadata) -> bool {
	const AWAY: u32 = FILE_ATTRIBUTE_OFFLINE
		| FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS
		| FILE_ATTRIBUTE_RECALL_ON_OPEN;
	metadata.is_file() && metadata.file_attributes() & AWAY != 0
}

/// Whether the person asked to keep a file always on this device, or a folder with all it holds,
/// as File Explorer offers in a sync root.
#[must_use]
pub fn is_kept_here(metadata: &Metadata) -> bool {
	metadata.file_attributes() & FILE_ATTRIBUTE_PINNED != 0
}

/// Keeps the placeholder at a path always on this device, as the person asks in File Explorer.
/// That brings nothing: the app that provides its content does.
///
/// # Errors
///
/// What Windows says if it is no placeholder, or cannot be opened.
pub fn keep_here(at: &Path) -> io::Result<()> {
	set_kept(&open(at, FILE_WRITE_ATTRIBUTES)?, CF_PIN_STATE_PINNED)
}

fn set_kept(file: &File, kept: CF_PIN_STATE) -> io::Result<()> {
	// SAFETY: the handle is `file`'s, open while it lives, and the call is not overlapped.
	answered(unsafe {
		(calls()?.set_pin)(
			file.as_raw_handle(),
			kept,
			CF_SET_PIN_FLAG_NONE,
			ptr::null_mut(),
		)
	})
}

/// Whether placeholders can be made in a folder: it is a sync root that an app registered, or
/// in one.
#[must_use]
pub fn takes_placeholders(folder: &Path) -> bool {
	let Ok(calls) = calls() else {
		return false;
	};
	let mut answer = Answer::new();
	// SAFETY: a zero-terminated path, and room of the size given, aligned for the structure.
	let known = unsafe {
		(calls.root_info)(
			wide(folder).as_ptr(),
			CF_SYNC_ROOT_INFO_STANDARD,
			answer.room.as_mut_ptr().cast(),
			Answer::SIZE,
			&raw mut answer.length,
		)
	};
	answered(known).is_ok()
}

/// Registers a folder as a sync root of the program `provider`, so that placeholders can be made
/// in it. An app that people see in File Explorer registers its folders through Windows' shell
/// instead, which gives them a name and an icon there; this is for what shows nothing, such as
/// tests. Windows refuses some of the first that a computer registers, if several come at once,
/// so one that it refuses so is tried again for a second.
///
/// # Errors
///
/// What Windows says, as on a file system other than NTFS.
pub fn register_sync_root(folder: &Path, provider: &str) -> io::Result<()> {
	let provider: Vec<u16> = provider.encode_utf16().chain([0]).collect();
	let version: Vec<u16> = "1".encode_utf16().chain([0]).collect();
	// SAFETY: structures of numbers and pointers alone, for which zeros are a value.
	let (mut registration, mut policies): (CF_SYNC_REGISTRATION, CF_SYNC_POLICIES) =
		unsafe { (mem::zeroed(), mem::zeroed()) };
	registration.StructSize = size_of_u32::<CF_SYNC_REGISTRATION>();
	registration.ProviderName = provider.as_ptr();
	registration.ProviderVersion = version.as_ptr();
	policies.StructSize = size_of_u32::<CF_SYNC_POLICIES>();
	policies.Population.Primary = CF_POPULATION_POLICY_ALWAYS_FULL;
	let (calls, folder) = (calls()?, wide(folder));
	let mut tries = 0;
	loop {
		// SAFETY: a zero-terminated path, and structures whose sizes they say and whose texts,
		// zero-terminated, outlive the call.
		let registered = answered(unsafe {
			(calls.register)(
				folder.as_ptr(),
				&raw const registration,
				&raw const policies,
				CF_REGISTER_FLAG_NONE,
			)
		});
		let is_refused = (registered.as_ref())
			.is_err_and(|error| error.raw_os_error() == Some(ERROR_NOT_FOUND.cast_signed()));
		if !is_refused || tries == 20 {
			return registered;
		}
		tries += 1;
		std::thread::sleep(Duration::from_millis(50));
	}
}

/// Ends what [`register_sync_root`] did. Placeholders whose content is not on the disk go.
///
/// # Errors
///
/// What Windows says, as of a folder that is no sync root.
pub fn unregister_sync_root(folder: &Path) -> io::Result<()> {
	// SAFETY: a zero-terminated path.
	answered(unsafe { (calls()?.unregister)(wide(folder).as_ptr()) })
}

/// The size of a structure, as Windows takes it.
fn size_of_u32<T>() -> u32 {
	u32::try_from(size_of::<T>()).unwrap_or(u32::MAX)
}

/// How the placeholder at a path is; `None` if the file there is none. Nothing of its content
/// is asked for.
///
/// # Errors
///
/// What Windows says if nothing is there, or it cannot be opened.
pub fn placeholder_at(at: &Path) -> io::Result<Option<PlaceholderFound>> {
	let file = open(at, FILE_READ_ATTRIBUTES)?;
	placeholder_of(&file)
}

fn placeholder_of(file: &File) -> io::Result<Option<PlaceholderFound>> {
	let mut answer = Answer::new();
	// SAFETY: the handle is `file`'s, open while it lives; the room is of the size given, and
	// aligned for the structure.
	let said = answered(unsafe {
		(calls()?.info)(
			file.as_raw_handle(),
			CF_PLACEHOLDER_INFO_STANDARD,
			answer.room.as_mut_ptr().cast(),
			Answer::SIZE,
			&raw mut answer.length,
		)
	});
	if let Err(error) = said {
		return if error.raw_os_error() == Some(ERROR_NOT_A_CLOUD_FILE.cast_signed()) {
			Ok(None)
		} else {
			Err(error)
		};
	}
	// SAFETY: the call wrote the structure at the start of the room, which is aligned for it.
	let info = unsafe { &*answer.room.as_ptr().cast::<CF_PLACEHOLDER_STANDARD_INFO>() };
	let from = mem::offset_of!(CF_PLACEHOLDER_STANDARD_INFO, FileIdentity);
	let bytes: Vec<u8> = (answer.room.iter())
		.flat_map(|word| word.to_ne_bytes())
		.skip(from)
		.take(info.FileIdentityLength as usize)
		.collect();
	let in_step = info.InSyncState == CF_IN_SYNC_STATE_IN_SYNC;
	Ok(Some(PlaceholderFound {
		name: bytes,
		// Windows goes on counting what was written when the file gets a new name.
		edited: !in_step && info.ModifiedDataSize != 0,
		in_step,
	}))
}

/// Room for what a call tells, aligned for its structures.
struct Answer {
	room: Vec<u64>,
	length: u32,
}

impl Answer {
	/// A structure, and the longest name behind it.
	const SIZE: u32 = 8_192;

	fn new() -> Self {
		Self {
			room: vec![0; Self::SIZE as usize / 8],
			length: 0,
		}
	}
}

/// Makes a placeholder at `at`, where nothing is: at once, or not at all. An empty one is on the
/// disk, as there is nothing to bring.
///
/// # Errors
///
/// What Windows says if something is at `at`, or its folder takes no placeholders.
pub fn make_placeholder(at: &Path, placeholder: &Placeholder<'_>) -> io::Result<()> {
	let (Some(folder), Some(file)) = (at.parent(), at.file_name()) else {
		return Err(io::ErrorKind::InvalidFilename.into());
	};
	let mut made = make_placeholders(folder, &[(file, placeholder)])?;
	made.pop().unwrap_or(Ok(()))
}

/// Makes placeholders in `folder`, each with its file name there, as [`make_placeholder`] makes
/// one, in a quarter of the time that they take one by one. Returns how each went, in order.
///
/// # Errors
///
/// What Windows says if none was made, as where the folder takes no placeholders.
pub fn make_placeholders(
	folder: &Path,
	placeholders: &[(&OsStr, &Placeholder<'_>)],
) -> io::Result<Vec<io::Result<()>>> {
	let away: Vec<&(&OsStr, &Placeholder<'_>)> = (placeholders.iter())
		.filter(|(_, placeholder)| placeholder.size > 0)
		.collect();
	// First, as where Windows refuses them all, none is made, no empty one either.
	let mut answers = make_away(folder, &away)?.into_iter();
	Ok((placeholders.iter())
		.map(|(file, placeholder)| {
			if placeholder.size == 0 {
				make_empty(&folder.join(file), placeholder)
			} else {
				(answers.next()).unwrap_or_else(|| Err(io::Error::other("Windows gave no answer")))
			}
		})
		.collect())
}

/// Makes an empty file at `at`, where nothing is, with its name and time as its content's: a
/// placeholder whose content is on the disk, as Windows has one that it makes itself wait for
/// the app that provides its content, though there is none.
fn make_empty(at: &Path, placeholder: &Placeholder<'_>) -> io::Result<()> {
	let file = OpenOptions::new()
		.access_mode(FILE_READ_DATA | FILE_WRITE_DATA | FILE_WRITE_ATTRIBUTES | DELETE)
		.write(true)
		.create_new(true)
		.open(at)?;
	let made = (file.set_modified(placeholder.modified))
		.and_then(|()| convert(&file, placeholder.name, CF_CONVERT_FLAG_MARK_IN_SYNC));
	drop(file);
	if made.is_err() {
		let _ = std::fs::remove_file(at);
	}
	made
}

/// Makes placeholders of content that is away, as [`make_placeholders`] does.
fn make_away(
	folder: &Path,
	placeholders: &[&(&OsStr, &Placeholder<'_>)],
) -> io::Result<Vec<io::Result<()>>> {
	if placeholders.is_empty() {
		return Ok(Vec::new());
	}
	let files: Vec<Vec<u16>> = (placeholders.iter())
		.map(|(file, _)| file.encode_wide().chain([0]).collect())
		.collect();
	let mut create = Vec::with_capacity(files.len());
	for (file, (_, placeholder)) in files.iter().zip(placeholders) {
		create.push(CF_PLACEHOLDER_CREATE_INFO {
			RelativeFileName: file.as_ptr(),
			FsMetadata: shown(placeholder),
			FileIdentity: placeholder.name.as_ptr().cast(),
			FileIdentityLength: name_length(placeholder.name)?,
			Flags: CF_PLACEHOLDER_CREATE_FLAG_MARK_IN_SYNC,
			Result: 0,
			CreateUsn: 0,
		});
	}
	let count = u32::try_from(create.len()).map_err(|_| io::ErrorKind::InvalidInput)?;
	let mut looked_at = 0;
	// SAFETY: a zero-terminated folder, and as many placeholders as it says, whose file names and
	// names outlive the call.
	let all = answered(unsafe {
		(calls()?.create)(
			wide(folder).as_ptr(),
			create.as_mut_ptr(),
			count,
			CF_CREATE_FLAG_NONE,
			&raw mut looked_at,
		)
	});
	// Windows gives the error of one for all too: only where it did not look at each, no file
	// tells what it is.
	if looked_at < count {
		all?;
	}
	Ok((create.iter())
		.map(|created| answered(created.Result))
		.collect())
}

/// Makes the file at `at` a placeholder for other content, which takes no space from then on:
/// only if it is of the size and time that it was `seen` with, and no program has it open for
/// writing. It stays the same file, kept on the device or not as the person asked. The content is
/// not empty, as Windows takes a size of 0 as one to leave as it is: an empty file is written.
///
/// # Errors
///
/// `InvalidInput` if the content is empty, `ResourceBusy` if the file changed since, and what
/// Windows says if a program has it open for writing, or its folder takes no placeholders.
pub fn replace_with_placeholder(
	at: &Path,
	seen: (u64, Option<SystemTime>),
	placeholder: &Placeholder<'_>,
) -> io::Result<()> {
	if placeholder.size == 0 {
		return Err(io::Error::new(
			io::ErrorKind::InvalidInput,
			"an empty file is written, not shown",
		));
	}
	let file = OpenOptions::new()
		.access_mode(FILE_READ_DATA | FILE_WRITE_DATA | FILE_WRITE_ATTRIBUTES | DELETE)
		.share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
		.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
		.open(at)?;
	let metadata = file.metadata()?;
	if (metadata.len(), metadata.modified().ok()) != seen {
		return Err(io::Error::new(
			io::ErrorKind::ResourceBusy,
			"it changed meanwhile",
		));
	}
	if placeholder_of(&file)?.is_none() {
		// It holds the old content still, so it gets a name that says nothing.
		convert(&file, NO_NAME, 0)?;
	}
	// Windows frees no space of a file that the person keeps here, so it is none meanwhile.
	let is_kept = is_kept_here(&metadata);
	if is_kept {
		set_kept(&file, CF_PIN_STATE_UNSPECIFIED)?;
	}
	let replaced = replace(&file, placeholder);
	if is_kept {
		set_kept(&file, CF_PIN_STATE_PINNED)?;
	}
	replaced
}

/// Has a placeholder stand for other content, with nothing of the content before left.
fn replace(file: &File, placeholder: &Placeholder<'_>) -> io::Result<()> {
	let shown = shown(placeholder);
	let all = CF_FILE_RANGE {
		StartingOffset: 0,
		Length: -1,
	};
	// SAFETY: the handle is `file`'s, open while it lives; what it shows, its name and the range
	// outlive the call, which is not overlapped.
	answered(unsafe {
		(calls()?.update)(
			file.as_raw_handle(),
			&raw const shown,
			placeholder.name.as_ptr().cast(),
			name_length(placeholder.name)?,
			&raw const all,
			1,
			CF_UPDATE_FLAG_MARK_IN_SYNC | CF_UPDATE_FLAG_DEHYDRATE | CF_UPDATE_FLAG_ALLOW_PARTIAL,
			ptr::null_mut(),
			ptr::null_mut(),
		)
	})
}

/// Names the folder at `at`, and marks it as in step, as File Explorer shows it. What is in it
/// says so for itself.
///
/// # Errors
///
/// What Windows says if it cannot be opened, or takes no placeholders.
pub fn name_folder(at: &Path, name: &[u8]) -> io::Result<()> {
	let folder = open(at, FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES)?;
	match placeholder_of(&folder)? {
		None => convert(&folder, name, CF_CONVERT_FLAG_MARK_IN_SYNC),
		Some(found) if found.in_step && found.name == name => Ok(()),
		Some(_) => rename(&folder, name, 0),
	}
}

/// Names the file at `at` by what it holds now, and marks it as in step with that. What it
/// holds stays on the disk, or away: with `stays`, the space of a file whose content is on the
/// disk is never freed.
///
/// # Errors
///
/// `ResourceBusy` if the file is not of the size and time that it was `seen` with, and what
/// Windows says if it cannot be opened, or its folder takes no placeholders.
pub fn name_placeholder(
	at: &Path,
	seen: (u64, Option<SystemTime>),
	name: &[u8],
	stays: bool,
) -> io::Result<()> {
	let file = open(at, FILE_READ_DATA | FILE_WRITE_ATTRIBUTES | DELETE)?;
	let found = placeholder_of(&file)?;
	if found
		.as_ref()
		.is_some_and(|found| found.in_step && found.name == name)
	{
		return Ok(());
	}
	let metadata = file.metadata()?;
	if (metadata.len(), metadata.modified().ok()) != seen {
		return Err(io::Error::new(
			io::ErrorKind::ResourceBusy,
			"it changed meanwhile",
		));
	}
	if found.is_none() {
		let stays = if stays {
			CF_CONVERT_FLAG_ALWAYS_FULL
		} else {
			0
		};
		return convert(&file, name, CF_CONVERT_FLAG_MARK_IN_SYNC | stays);
	}
	let stays = if stays {
		CF_UPDATE_FLAG_ALWAYS_FULL
	} else {
		CF_UPDATE_FLAG_ALLOW_PARTIAL
	};
	rename(&file, name, stays)
}

/// Gives a placeholder another name, and marks it as in step with that.
fn rename(file: &File, name: &[u8], flags: CF_UPDATE_FLAGS) -> io::Result<()> {
	// SAFETY: the handle is `file`'s, open while it lives, and the name outlives the call, which
	// is not overlapped.
	answered(unsafe {
		(calls()?.update)(
			file.as_raw_handle(),
			ptr::null(),
			name.as_ptr().cast(),
			name_length(name)?,
			ptr::null(),
			0,
			CF_UPDATE_FLAG_MARK_IN_SYNC | flags,
			ptr::null_mut(),
			ptr::null_mut(),
		)
	})
}

fn convert(file: &File, name: &[u8], flags: CF_CONVERT_FLAGS) -> io::Result<()> {
	// SAFETY: the handle is `file`'s, open while it lives, and the name outlives the call, which
	// is not overlapped.
	answered(unsafe {
		(calls()?.convert)(
			file.as_raw_handle(),
			name.as_ptr().cast(),
			name_length(name)?,
			flags,
			ptr::null_mut(),
			ptr::null_mut(),
		)
	})
}

/// Opens a file or a folder itself, never what a link leads to, beside what other programs do
/// with it.
fn open(at: &Path, access: u32) -> io::Result<File> {
	OpenOptions::new()
		.access_mode(access)
		.share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
		.custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
		.open(at)
}

fn name_length(name: &[u8]) -> io::Result<u32> {
	if name.is_empty() || name.len() > LONGEST_NAME {
		return Err(io::Error::new(
			io::ErrorKind::InvalidInput,
			"a placeholder's name has 1 to 4,096 bytes",
		));
	}
	u32::try_from(name.len()).map_err(io::Error::other)
}

/// What a placeholder shows, as the Cloud Files take it.
fn shown(placeholder: &Placeholder<'_>) -> CF_FS_METADATA {
	let time = file_time(placeholder.modified);
	// SAFETY: a structure of numbers alone, for which zeros are a value.
	let mut shown: CF_FS_METADATA = unsafe { mem::zeroed() };
	shown.FileSize = i64::try_from(placeholder.size).unwrap_or(i64::MAX);
	shown.BasicInfo.CreationTime = time;
	shown.BasicInfo.LastAccessTime = time;
	shown.BasicInfo.LastWriteTime = time;
	shown.BasicInfo.ChangeTime = time;
	shown.BasicInfo.FileAttributes = FILE_ATTRIBUTE_NORMAL;
	shown
}

/// A moment as Windows counts it, in hundreds of nanoseconds since 1601, 1 at the least, as 0
/// stands for none.
fn file_time(at: SystemTime) -> i64 {
	const FROM_1601: i128 = 116_444_736_000_000_000;
	let since = match at.duration_since(UNIX_EPOCH) {
		Ok(since) => i128::try_from(since.as_nanos()).unwrap_or(i128::MAX),
		Err(before) => -i128::try_from(before.duration().as_nanos()).unwrap_or(i128::MAX),
	};
	i64::try_from((FROM_1601 + since.div_euclid(100)).max(1)).unwrap_or(i64::MAX)
}

fn wide(path: &Path) -> Vec<u16> {
	path.as_os_str().encode_wide().chain([0]).collect()
}

#[cfg(test)]
mod tests {
	use std::fs;
	use std::path::PathBuf;

	use super::*;

	/// A folder that is a sync root while a test runs.
	struct Root(PathBuf);

	impl Root {
		fn new(name: &str) -> Self {
			let folder = std::env::temp_dir().join(format!(
				"nibkeep-drives-cloud-{name}-{}",
				std::process::id()
			));
			let _ = fs::remove_dir_all(&folder);
			fs::create_dir_all(&folder).expect("makes a folder");
			assert!(!takes_placeholders(&folder));
			register_sync_root(&folder, "NibKeep's tests").expect("registers");
			assert!(takes_placeholders(&folder));
			Self(folder)
		}

		fn at(&self, name: &str) -> PathBuf {
			self.0.join(name)
		}
	}

	impl Drop for Root {
		fn drop(&mut self) {
			let _ = unregister_sync_root(&self.0);
			let _ = fs::remove_dir_all(&self.0);
		}
	}

	fn moment() -> SystemTime {
		UNIX_EPOCH + Duration::from_secs(1_700_000_000)
	}

	#[test]
	fn placeholders_are_made_together_and_one_in_the_way_stops_no_other() {
		let root = Root::new("together");
		fs::write(root.at("Two.txt"), "two").expect("writes");
		let shown = |name| Placeholder {
			name,
			size: 7,
			modified: moment(),
		};
		let (one, two, three) = (shown(b"one"), shown(b"two"), shown(b"three"));
		let made = make_placeholders(
			&root.0,
			&[
				("one.txt".as_ref(), &one),
				("two.txt".as_ref(), &two),
				("three.txt".as_ref(), &three),
			],
		)
		.expect("makes them");
		let made: Vec<Result<(), io::ErrorKind>> = (made.into_iter())
			.map(|made| made.map_err(|error| error.kind()))
			.collect();
		assert_eq!(made, [Ok(()), Err(io::ErrorKind::AlreadyExists), Ok(())]);
		for name in ["one", "three"] {
			let at = root.at(&format!("{name}.txt"));
			assert_eq!(stamp(&at), (7, Some(moment())));
			let found = placeholder_at(&at).expect("reads").expect("a placeholder");
			assert_eq!(found, named(name.as_bytes()));
		}
		assert_eq!(fs::read(root.at("two.txt")).expect("reads"), b"two");
		let elsewhere = std::env::temp_dir();
		assert!(make_placeholders(&elsewhere, &[("one.txt".as_ref(), &one)]).is_err());
	}

	fn stamp(at: &Path) -> (u64, Option<SystemTime>) {
		let metadata = fs::symlink_metadata(at).expect("a file");
		(metadata.len(), metadata.modified().ok())
	}

	fn named(name: &[u8]) -> PlaceholderFound {
		PlaceholderFound {
			name: name.to_vec(),
			edited: false,
			in_step: true,
		}
	}

	#[test]
	fn a_placeholder_shows_its_size_and_time_and_keeps_its_name() {
		let root = Root::new("made");
		let at = root.at("film.mkv");
		let shown = Placeholder {
			name: b"one",
			size: 5_000_000_000,
			modified: moment(),
		};
		make_placeholder(&at, &shown).expect("makes it");
		let metadata = fs::symlink_metadata(&at).expect("a file");
		assert!(is_away(&metadata));
		assert!(metadata.is_file() && !metadata.is_symlink());
		assert_eq!(stamp(&at), (5_000_000_000, Some(moment())));
		assert_eq!(
			placeholder_at(&at).expect("reads its name"),
			Some(named(b"one"))
		);
		// Nobody provides its content, so reading it fails, at once, however it is opened.
		assert!(fs::read(&at).is_err());
		let mut itself = open(&at, FILE_READ_DATA).expect("opens");
		assert!(io::Read::read(&mut itself, &mut [0; 16]).is_err());
		// Never over something.
		assert!(make_placeholder(&at, &shown).is_err());
		// It moves as any file, and keeps its name.
		fs::rename(&at, root.at("other.mkv")).expect("moves it");
		let moved = placeholder_at(&root.at("other.mkv")).expect("reads its name");
		let only_moved = PlaceholderFound {
			name: b"one".to_vec(),
			edited: false,
			in_step: false,
		};
		assert_eq!(moved, Some(only_moved));
		let other = root.at("other.mkv");
		name_placeholder(&other, stamp(&other), b"one", false).expect("names it again");
		assert_eq!(placeholder_at(&other).expect("looks"), Some(named(b"one")));
		assert!(is_away(&fs::symlink_metadata(&other).expect("a file")));
	}

	#[test]
	fn a_file_becomes_a_placeholder_of_what_it_holds_or_of_other_content() {
		let root = Root::new("named");
		let at = root.at("notes.txt");
		fs::write(&at, "notes").expect("writes");
		assert_eq!(placeholder_at(&at).expect("looks"), None);
		let seen = stamp(&at);
		assert!(name_placeholder(&at, (seen.0 + 1, seen.1), b"one", false).is_err());
		name_placeholder(&at, seen, b"one", false).expect("names it");
		assert_eq!(placeholder_at(&at).expect("looks"), Some(named(b"one")));
		assert_eq!(stamp(&at), seen);
		assert_eq!(fs::read_to_string(&at).expect("reads"), "notes");

		// An edit shows, until it gets the name of what it holds now.
		fs::write(&at, "notes, edited").expect("writes");
		let edited = placeholder_at(&at).expect("looks").expect("a placeholder");
		assert!(edited.edited && !edited.in_step);
		name_placeholder(&at, stamp(&at), b"two", false).expect("names it");
		assert_eq!(placeholder_at(&at).expect("looks"), Some(named(b"two")));
		assert_eq!(fs::read_to_string(&at).expect("reads"), "notes, edited");

		// Other content takes its place, in the same file, only as it was seen.
		let shown = Placeholder {
			name: b"three",
			size: 70,
			modified: moment(),
		};
		assert!(replace_with_placeholder(&at, seen, &shown).is_err());
		replace_with_placeholder(&at, stamp(&at), &shown).expect("replaces it");
		assert_eq!(placeholder_at(&at).expect("looks"), Some(named(b"three")));
		assert_eq!(stamp(&at), (70, Some(moment())));
		assert!(is_away(&fs::symlink_metadata(&at).expect("a file")));
	}

	#[test]
	fn an_empty_file_is_never_away() {
		let root = Root::new("empty");
		let shown = |name, size| Placeholder {
			name,
			size,
			modified: moment(),
		};
		let (one, empty, two) = (shown(b"one", 7), shown(b"empty", 0), shown(b"two", 8));
		fs::write(root.at("taken.txt"), "notes").expect("writes");
		let made = make_placeholders(
			&root.0,
			&[
				("one.txt".as_ref(), &one),
				("empty.txt".as_ref(), &empty),
				("taken.txt".as_ref(), &empty),
				("two.txt".as_ref(), &two),
			],
		)
		.expect("makes them");
		let made: Vec<Result<(), io::ErrorKind>> = (made.into_iter())
			.map(|made| made.map_err(|error| error.kind()))
			.collect();
		let taken = Err(io::ErrorKind::AlreadyExists);
		assert_eq!(made, [Ok(()), Ok(()), taken, Ok(())]);
		for (name, size) in [("one", 7), ("empty", 0), ("two", 8)] {
			let at = root.at(&format!("{name}.txt"));
			assert_eq!(stamp(&at), (size, Some(moment())), "{name}");
			let found = placeholder_at(&at).expect("looks");
			assert_eq!(found, Some(named(name.as_bytes())), "{name}");
			let metadata = fs::symlink_metadata(&at).expect("a file");
			assert_eq!(is_away(&metadata), size > 0, "{name}");
		}
		// Nobody provides any content here.
		assert_eq!(fs::read(root.at("empty.txt")).expect("reads"), b"");
		assert_eq!(fs::read(root.at("taken.txt")).expect("reads"), b"notes");
		// Windows would leave the size as it is.
		let at = root.at("one.txt");
		let refused = replace_with_placeholder(&at, stamp(&at), &empty).expect_err("refused");
		assert_eq!(refused.kind(), io::ErrorKind::InvalidInput);
		assert_eq!(placeholder_at(&at).expect("looks"), Some(named(b"one")));
		// An empty one becomes one with content again.
		let at = root.at("empty.txt");
		replace_with_placeholder(&at, stamp(&at), &two).expect("replaces it");
		assert_eq!(stamp(&at), (8, Some(moment())));
		assert!(is_away(&fs::symlink_metadata(&at).expect("a file")));
	}

	#[test]
	fn a_file_that_a_program_writes_is_not_replaced() {
		let root = Root::new("written");
		let at = root.at("notes.txt");
		fs::write(&at, "notes").expect("writes");
		let shown = Placeholder {
			name: b"one",
			size: 70,
			modified: moment(),
		};
		let writing = OpenOptions::new().append(true).open(&at).expect("opens");
		assert!(replace_with_placeholder(&at, stamp(&at), &shown).is_err());
		drop(writing);
		assert_eq!(fs::read_to_string(&at).expect("reads"), "notes");
		// One that is no placeholder yet becomes one.
		replace_with_placeholder(&at, stamp(&at), &shown).expect("replaces it");
		assert_eq!(placeholder_at(&at).expect("looks"), Some(named(b"one")));
	}

	#[test]
	fn what_stays_on_the_disk_is_replaced_too_and_a_kept_file_stays_kept() {
		let root = Root::new("stays");
		let at = root.at("rules");
		fs::write(&at, "notes").expect("writes");
		name_placeholder(&at, stamp(&at), b"one", true).expect("names it");
		assert_eq!(placeholder_at(&at).expect("looks"), Some(named(b"one")));
		assert!(!is_kept_here(&fs::symlink_metadata(&at).expect("a file")));
		keep_here(&at).expect("keeps it");
		assert!(is_kept_here(&fs::symlink_metadata(&at).expect("a file")));
		assert_eq!(placeholder_at(&at).expect("looks"), Some(named(b"one")));
		let shown = Placeholder {
			name: b"two",
			size: 70,
			modified: moment(),
		};
		replace_with_placeholder(&at, stamp(&at), &shown).expect("replaces it");
		let metadata = fs::symlink_metadata(&at).expect("a file");
		assert!(is_away(&metadata) && is_kept_here(&metadata));
		assert_eq!(placeholder_at(&at).expect("looks"), Some(named(b"two")));
	}

	#[test]
	fn what_is_away_is_not_written_before_its_content_came() {
		let root = Root::new("cut");
		let at = root.at("film.mkv");
		let shown = Placeholder {
			name: b"one",
			size: 5_000,
			modified: moment(),
		};
		make_placeholder(&at, &shown).expect("makes it");
		// No app gives the content here, so all of these fail, and the file is as it was.
		let cut = (OpenOptions::new().write(true).open(&at)).and_then(|file| file.set_len(100));
		assert!(cut.is_err());
		let longer = (OpenOptions::new().append(true).open(&at))
			.and_then(|mut file| std::io::Write::write_all(&mut file, b"more"));
		assert!(longer.is_err());
		assert!(fs::File::create(&at).is_err());
		assert_eq!(stamp(&at), (5_000, Some(moment())));
		assert_eq!(placeholder_at(&at).expect("looks"), Some(named(b"one")));
		assert!(is_away(&fs::symlink_metadata(&at).expect("a file")));
	}

	#[test]
	fn a_folder_gets_a_name_and_takes_files_as_before() {
		let root = Root::new("folder");
		let folder = root.at("Trips");
		fs::create_dir(&folder).expect("makes a folder");
		name_folder(&folder, b"trips").expect("names it");
		assert_eq!(
			placeholder_at(&folder).expect("looks"),
			Some(named(b"trips"))
		);
		fs::write(folder.join("plan.txt"), "plan").expect("writes in it");
		let listed = fs::read_dir(&folder).expect("lists it").count();
		assert_eq!(listed, 1);
		fs::rename(&folder, root.at("Journeys")).expect("renames it");
		name_folder(&root.at("Journeys"), b"trips").expect("names it again");
		let found = placeholder_at(&root.at("Journeys")).expect("looks");
		assert_eq!(found, Some(named(b"trips")));
		assert!(!is_away(
			&fs::symlink_metadata(root.at("Journeys")).expect("a folder")
		));
	}

	#[test]
	fn outside_a_sync_root_there_are_no_placeholders() {
		let folder =
			std::env::temp_dir().join(format!("nibkeep-drives-cloud-none-{}", std::process::id()));
		let _ = fs::remove_dir_all(&folder);
		fs::create_dir_all(&folder).expect("makes a folder");
		let at = folder.join("notes.txt");
		fs::write(&at, "notes").expect("writes");
		assert!(!takes_placeholders(&folder));
		assert_eq!(placeholder_at(&at).expect("looks"), None);
		assert!(!is_away(&fs::symlink_metadata(&at).expect("a file")));
		let shown = Placeholder {
			name: b"one",
			size: 5,
			modified: moment(),
		};
		assert!(make_placeholder(&folder.join("other.txt"), &shown).is_err());
		assert!(!folder.join("other.txt").exists());
		assert!(name_placeholder(&at, stamp(&at), b"one", false).is_err());
		let _ = fs::remove_dir_all(&folder);
	}
}
