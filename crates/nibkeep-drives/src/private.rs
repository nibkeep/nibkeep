//! Files and folders that only their owner opens, such as a passphrase file and a server's key:
//! making one, and telling whether others can open one. On Unix the mode of a file says it; on
//! Windows its list of access does, which it takes from its folder unless it has its own.
//!
//! Who runs the computer opens them all the same: root on Unix, and on Windows the system and
//! its administrators. A file that another person's account owns is no private one on Windows,
//! as its owner may always open it and let others, unless an administrator runs this program,
//! who reads any file, or the account is one of another computer; on Unix a private one of
//! another account opens to root alone.

use std::fs::File;
use std::io;
use std::path::Path;

/// Makes a new file at `path`, open to write, that nobody but its owner opens, also not before
/// it is written to.
///
/// # Errors
///
/// [`io::ErrorKind::AlreadyExists`] if something is at `path`, and what the system says if it
/// cannot make the file.
pub fn make_private_file(path: &Path) -> io::Result<File> {
	system::make_file(path)
}

/// Makes a new folder at `path` that nobody but its owner opens, nor what is made in it later.
///
/// # Errors
///
/// [`io::ErrorKind::AlreadyExists`] if something is at `path`, and what the system says if it
/// cannot make the folder.
pub fn make_private_folder(path: &Path) -> io::Result<()> {
	system::make_folder(path)
}

/// Whether somebody but its owner may read, write or open to others the file that is open,
/// whatever is at its path since. A drive that keeps no rights, such as one with exFAT, lets
/// everybody.
///
/// # Errors
///
/// What the system says if it does not tell the file's rights.
pub fn others_may_open(file: &File) -> io::Result<bool> {
	system::others_may_open(file)
}

/// What a person does so that nobody else opens the file at `path`, to end a message with: a
/// command that they run, or that they move the file, where its drive keeps no rights.
#[must_use]
pub fn how_to_make_private(path: &Path) -> String {
	system::how_to(path)
}

#[cfg(not(windows))]
mod system {
	use std::fs::{DirBuilder, File};
	use std::io;
	use std::path::Path;

	pub(super) fn make_file(path: &Path) -> io::Result<File> {
		let mut options = File::options();
		options.write(true).create_new(true);
		#[cfg(unix)]
		std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
		options.open(path)
	}

	pub(super) fn make_folder(path: &Path) -> io::Result<()> {
		let mut builder = DirBuilder::new();
		#[cfg(unix)]
		std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
		builder.create(path)
	}

	#[cfg(unix)]
	pub(super) fn others_may_open(file: &File) -> io::Result<bool> {
		use std::os::unix::fs::PermissionsExt as _;
		Ok(file.metadata()?.permissions().mode() & 0o077 != 0)
	}

	/// A system whose rights NibKeep does not know has files that everybody may open.
	#[cfg(not(unix))]
	pub(super) fn others_may_open(_: &File) -> io::Result<bool> {
		Ok(true)
	}

	pub(super) fn how_to(path: &Path) -> String {
		// In quotes that a shell takes as they are, but for one in the path itself.
		let quoted = path.display().to_string().replace('\'', "'\\''");
		format!("make it yours alone, such as with chmod 600 '{quoted}'")
	}
}

#[cfg(windows)]
mod system {
	use std::collections::BTreeSet;
	use std::ffi::c_void;
	use std::fmt::Write as _;
	use std::fs::File;
	use std::io;
	use std::mem::size_of;
	use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
	use std::path::Path;
	use std::ptr;

	use windows_sys::Win32::Foundation::{
		ERROR_INSUFFICIENT_BUFFER, GENERIC_ALL, GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE,
	};
	use windows_sys::Win32::Security::{
		ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_REVISION, AddAccessAllowedAceEx,
		CONTAINER_INHERIT_ACE, CheckTokenMembership, CreateWellKnownSid, DACL_SECURITY_INFORMATION,
		EqualSid, GetAce, GetKernelObjectSecurity, GetLengthSid, GetSecurityDescriptorDacl,
		GetSecurityDescriptorOwner, GetTokenInformation, INHERIT_ONLY_ACE, InitializeAcl,
		InitializeSecurityDescriptor, IsWellKnownSid, OBJECT_INHERIT_ACE,
		OWNER_SECURITY_INFORMATION, PSID, SE_DACL_PROTECTED, SECURITY_ATTRIBUTES,
		SECURITY_DESCRIPTOR, SECURITY_MAX_SID_SIZE, SetSecurityDescriptorControl,
		SetSecurityDescriptorDacl, TOKEN_QUERY, TOKEN_USER, TokenUser, WELL_KNOWN_SID_TYPE,
		WinBuiltinAdministratorsSid, WinCreatorOwnerRightsSid, WinLocalSystemSid, WinWorldSid,
	};
	use windows_sys::Win32::Storage::FileSystem::{
		CREATE_NEW, CreateDirectoryW, CreateFileW, FILE_ALL_ACCESS, FILE_APPEND_DATA,
		FILE_ATTRIBUTE_NORMAL, FILE_READ_DATA, FILE_REMOTE_PROTOCOL_INFO, FILE_SHARE_DELETE,
		FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_WRITE_DATA, FileRemoteProtocolInfo,
		GetFileInformationByHandleEx, GetVolumeInformationByHandleW, WRITE_DAC, WRITE_OWNER,
	};
	use windows_sys::Win32::System::SystemServices::{
		ACCESS_ALLOWED_ACE_TYPE, ACCESS_ALLOWED_CALLBACK_ACE_TYPE, ACCESS_DENIED_ACE_TYPE,
		ACCESS_DENIED_CALLBACK_ACE_TYPE, ACCESS_DENIED_CALLBACK_OBJECT_ACE_TYPE,
		ACCESS_DENIED_OBJECT_ACE_TYPE, FILE_PERSISTENT_ACLS, SECURITY_DESCRIPTOR_REVISION,
	};
	use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

	use crate::rename::verbatim;

	/// The rights that read a file, write to it, or give these rights to others.
	const OPENS: u32 = FILE_READ_DATA
		| FILE_WRITE_DATA
		| FILE_APPEND_DATA
		| WRITE_DAC
		| WRITE_OWNER
		| GENERIC_READ
		| GENERIC_WRITE
		| GENERIC_ALL;

	/// Who runs the computer, whom no list of access keeps out.
	const RUNS_IT: [WELL_KNOWN_SID_TYPE; 2] = [WinLocalSystemSid, WinBuiltinAdministratorsSid];

	pub(super) fn make_file(path: &Path) -> io::Result<File> {
		let name = verbatim(path)?;
		let made = Alone::new(0)?.with(|attributes| {
			// SAFETY: `name` ends in a NUL, up to which the call reads it; `attributes` and what
			// they point to live through the call, which keeps no pointer; no template is given.
			unsafe {
				CreateFileW(
					name.as_ptr(),
					GENERIC_WRITE,
					FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
					attributes,
					CREATE_NEW,
					FILE_ATTRIBUTE_NORMAL,
					ptr::null_mut(),
				)
			}
		})?;
		if made == INVALID_HANDLE_VALUE {
			return Err(io::Error::last_os_error());
		}
		// SAFETY: the handle is a file's that the call just opened, and nothing else owns it.
		Ok(unsafe { File::from_raw_handle(made) })
	}

	pub(super) fn make_folder(path: &Path) -> io::Result<()> {
		let name = verbatim(path)?;
		let made = Alone::new(OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE)?.with(|attributes| {
			// SAFETY: as for the file in `make_file`.
			unsafe { CreateDirectoryW(name.as_ptr(), attributes) }
		})?;
		if made == 0 {
			return Err(io::Error::last_os_error());
		}
		Ok(())
	}

	pub(super) fn others_may_open(file: &File) -> io::Result<bool> {
		if !keeps_rights(file)? {
			return Ok(true);
		}
		let others = others_of(file)?;
		Ok(others.own_it || !others.listed.is_empty())
	}

	/// Who but the one that runs this program and those that run the computer may read, write or
	/// open to others an open file.
	#[derive(Default)]
	struct Others {
		/// Whether another account owns it, which may open it whatever its list says.
		own_it: bool,
		/// The accounts that its list lets.
		listed: Vec<Vec<u64>>,
	}

	/// Who else may open an open file: everybody where it has no list, or one that nobody can
	/// read whole.
	fn others_of(file: &File) -> io::Result<Others> {
		let everybody = || {
			Ok(Others {
				own_it: false,
				listed: vec![well_known(WinWorldSid)?],
			})
		};
		let rights = rights_of(file)?;
		let descriptor = rights.as_ptr().cast_mut().cast::<c_void>();
		let (mut owner, mut list) = (ptr::null_mut(), ptr::null_mut());
		let (mut given, mut by_default) = (0, 0);
		// SAFETY: `rights` holds a descriptor that Windows wrote, and lives to the end of this
		// function; the calls write one pointer into it, or a null one, and one flag each.
		let read = unsafe {
			GetSecurityDescriptorOwner(descriptor, &raw mut owner, &raw mut by_default) != 0
				&& GetSecurityDescriptorDacl(
					descriptor,
					&raw mut given,
					&raw mut list,
					&raw mut by_default,
				) != 0
		};
		if !read {
			return Err(io::Error::last_os_error());
		}
		// Without a list, everybody has every right.
		if given == 0 || list.is_null() || owner.is_null() {
			return everybody();
		}
		let mut others = Vec::new();
		let own = own_sid()?;
		let is_ours = (written(&copy_of(owner)?).zip(written(&own)))
			.is_some_and(|(owner, own)| is_ours(&owner, &own, runs_it(), is_elsewhere(file)));
		let own: PSID = own.as_ptr().cast_mut().cast();
		// SAFETY: `list` points to the list in `rights`, which starts with its header.
		let entries = unsafe { (*list).AceCount };
		for index in 0..u32::from(entries) {
			let mut entry = ptr::null_mut();
			// SAFETY: `list` is as above, and the call writes a pointer to an entry in it.
			if unsafe { GetAce(list, index, &raw mut entry) } == 0 {
				return Err(io::Error::last_os_error());
			}
			// SAFETY: every entry starts with its header, and Windows keeps entries aligned to 4
			// bytes, more than the header needs.
			let header = unsafe { entry.cast::<ACE_HEADER>().read() };
			let kind = u32::from(header.AceType);
			let denies = [
				ACCESS_DENIED_ACE_TYPE,
				ACCESS_DENIED_OBJECT_ACE_TYPE,
				ACCESS_DENIED_CALLBACK_ACE_TYPE,
				ACCESS_DENIED_CALLBACK_OBJECT_ACE_TYPE,
			];
			// One that only what is made in a folder takes gives no right to the folder itself.
			if denies.contains(&kind) || u32::from(header.AceFlags) & INHERIT_ONLY_ACE != 0 {
				continue;
			}
			if kind != ACCESS_ALLOWED_ACE_TYPE && kind != ACCESS_ALLOWED_CALLBACK_ACE_TYPE {
				// A kind that no file has today: nobody knows whom it lets.
				return everybody();
			}
			let entry = entry.cast::<ACCESS_ALLOWED_ACE>();
			// SAFETY: an entry of these two kinds is an `ACCESS_ALLOWED_ACE`, whose last field
			// is the start of the name of who gets the rights, which Windows checked as the list
			// was set.
			let (mask, who) = unsafe { ((*entry).Mask, (&raw mut (*entry).SidStart).cast()) };
			if mask & OPENS != 0 && !is_the_owner_or_runs_it(who, owner, own) {
				others.push(copy_of(who)?);
			}
		}
		Ok(Others {
			own_it: !is_ours,
			listed: others,
		})
	}

	/// Whether the account `owner`, of a file, is the one that runs this program, `own`, or may
	/// open it all the same, all as Windows writes them: one that runs the computer, or, on
	/// another computer, `is_elsewhere`, a person's account there, as it may know whoever runs
	/// this program by an account of its own; but not where the two are accounts of one
	/// directory, as of a company, by which both computers know everybody. A program that
	/// `runs_it`, the computer, reads any person's files, as one of root's does on Unix.
	fn is_ours(owner: &str, own: &str, runs_it: bool, is_elsewhere: bool) -> bool {
		const CLOUD: &str = "S-1-12-1-";
		const SYSTEM: &str = "S-1-5-18";
		const ADMINISTRATORS: &str = "S-1-5-32-544";
		// Of a computer or a domain, of Microsoft's cloud, and of Unix as Samba writes them;
		// not a group that every computer has, such as its users.
		let is_a_person =
			|sid: &str| (["S-1-5-21-", CLOUD, "S-1-22-1-"].iter()).any(|of| sid.starts_with(of));
		// A computer's or a company's accounts differ in the last number alone, and those of
		// Microsoft's cloud, which has one directory, in any.
		let directory = |sid: &str| {
			if sid.starts_with(CLOUD) {
				CLOUD.to_owned()
			} else {
				(sid.rsplit_once('-')).map_or_else(String::new, |(of, _)| of.to_owned())
			}
		};
		owner == own
			|| owner == SYSTEM
			|| owner == ADMINISTRATORS
			|| (is_a_person(owner)
				&& (runs_it || (is_elsewhere && directory(owner) != directory(own))))
	}

	/// Whether this program runs with the rights of who runs the computer: as the system, or as
	/// an administrator who agreed to it. The system is an administrator too.
	fn runs_it() -> bool {
		let Ok(administrators) = well_known(WinBuiltinAdministratorsSid) else {
			return false;
		};
		let mut is_one = 0;
		// SAFETY: with no token given, the call asks of the one that this thread runs with;
		// `administrators` holds a valid name, and the call writes to `is_one` alone.
		let told = unsafe {
			CheckTokenMembership(
				ptr::null_mut(),
				administrators.as_ptr().cast_mut().cast(),
				&raw mut is_one,
			)
		};
		told != 0 && is_one != 0
	}

	/// Whether an open file is on another computer, reached by its network.
	fn is_elsewhere(file: &File) -> bool {
		let mut info = FILE_REMOTE_PROTOCOL_INFO::default();
		let Ok(length) = u32::try_from(size_of::<FILE_REMOTE_PROTOCOL_INFO>()) else {
			return false;
		};
		// SAFETY: the handle is `file`'s, open while it lives; `info` holds `length` bytes, of
		// which the call writes no more, and is of numbers alone; the call keeps no pointer. It
		// fails for a file of this computer.
		unsafe {
			GetFileInformationByHandleEx(
				file.as_raw_handle(),
				FileRemoteProtocolInfo,
				(&raw mut info).cast(),
				length,
			) != 0
		}
	}

	/// Whether `who` is the file's `owner`, of whom [`others_of`] tells by itself, who runs this
	/// program, `own`, or who runs the computer.
	fn is_the_owner_or_runs_it(who: PSID, owner: PSID, own: PSID) -> bool {
		// SAFETY: the three point to valid names of accounts; the calls only read them.
		unsafe {
			EqualSid(who, owner) != 0
				|| EqualSid(who, own) != 0
				|| IsWellKnownSid(who, WinCreatorOwnerRightsSid) != 0
				|| RUNS_IT.iter().any(|kind| IsWellKnownSid(who, *kind) != 0)
		}
	}

	/// The owner and the list of access of an open file, as Windows writes them.
	fn rights_of(file: &File) -> io::Result<Vec<u64>> {
		sized(|room, length, needed| {
			// SAFETY: the handle is `file`'s, open while it lives; `room` holds `length` bytes,
			// of which the call writes at most that many, and how many it needs into `needed`.
			unsafe {
				GetKernelObjectSecurity(
					file.as_raw_handle(),
					OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
					room,
					length,
					needed,
				)
			}
		})
	}

	/// The name of the account that runs this program.
	fn own_sid() -> io::Result<Vec<u64>> {
		let mut token = ptr::null_mut();
		// SAFETY: the first call gives this process's own handle, which needs no closing; the
		// second writes a handle into `token`.
		if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut token) } == 0 {
			return Err(io::Error::last_os_error());
		}
		// SAFETY: the call just opened the handle, and nothing else owns it.
		let token = unsafe { OwnedHandle::from_raw_handle(token) };
		let user = sized(|room, length, needed| {
			// SAFETY: as in `rights_of`, with the token's handle.
			unsafe { GetTokenInformation(token.as_raw_handle(), TokenUser, room, length, needed) }
		})?;
		// SAFETY: `user` holds a `TOKEN_USER` that Windows wrote, aligned as its pointer needs,
		// which points to the name behind it in the same buffer.
		let sid = unsafe { (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid };
		copy_of(sid)
	}

	/// A copy of an account's name.
	fn copy_of(sid: PSID) -> io::Result<Vec<u64>> {
		// SAFETY: `sid` points to a valid name, whose length its header says.
		let length = unsafe { GetLengthSid(sid) };
		let length = usize::try_from(length).map_err(io::Error::other)?;
		let mut copy = vec![0_u64; length.div_ceil(size_of::<u64>())];
		// SAFETY: the name takes `length` bytes, and `copy` holds at least as many, apart from it.
		unsafe { ptr::copy_nonoverlapping(sid.cast::<u8>(), copy.as_mut_ptr().cast(), length) };
		Ok(copy)
	}

	/// The name of an account that every computer has.
	fn well_known(kind: WELL_KNOWN_SID_TYPE) -> io::Result<Vec<u64>> {
		let mut length = SECURITY_MAX_SID_SIZE;
		let room = usize::try_from(length).map_err(io::Error::other)?;
		let mut sid = vec![0_u64; room.div_ceil(size_of::<u64>())];
		// SAFETY: `sid` holds `length` bytes, of which the call writes at most that many; the
		// kinds asked for need no domain.
		let done = unsafe {
			CreateWellKnownSid(
				kind,
				ptr::null_mut(),
				sid.as_mut_ptr().cast(),
				&raw mut length,
			)
		};
		if done == 0 {
			return Err(io::Error::last_os_error());
		}
		Ok(sid)
	}

	/// What a call writes into room of the size that it asks for, aligned to 8 bytes.
	fn sized(mut call: impl FnMut(*mut c_void, u32, *mut u32) -> i32) -> io::Result<Vec<u64>> {
		let mut room = vec![0_u64; 64];
		loop {
			let length = u32::try_from(room.len() * size_of::<u64>()).map_err(io::Error::other)?;
			let mut needed = 0;
			if call(room.as_mut_ptr().cast(), length, &raw mut needed) != 0 {
				return Ok(room);
			}
			let error = io::Error::last_os_error();
			let short = i32::try_from(ERROR_INSUFFICIENT_BUFFER).ok();
			if error.raw_os_error() != short || needed <= length {
				return Err(error);
			}
			let needed = usize::try_from(needed).map_err(io::Error::other)?;
			room = vec![0; needed.div_ceil(size_of::<u64>())];
		}
	}

	/// A list of access that lets the account that runs this program, the owner and who runs the
	/// computer, and takes nothing from the folder that the file or folder is made in. The two
	/// are one person, but on a share of another computer, which knows them by another account.
	struct Alone {
		list: Vec<u64>,
	}

	impl Alone {
		/// The list, whose entries what is made in a folder takes as `inherited` says.
		fn new(inherited: u32) -> io::Result<Self> {
			let mut who = vec![own_sid()?, well_known(WinCreatorOwnerRightsSid)?];
			for kind in RUNS_IT {
				who.push(well_known(kind)?);
			}
			// More than the entries take, as each name is rounded up.
			let bytes = size_of::<ACL>()
				+ (who.iter())
					.map(|sid| size_of::<ACCESS_ALLOWED_ACE>() + sid.len() * size_of::<u64>())
					.sum::<usize>();
			let mut list = vec![0_u64; bytes.div_ceil(size_of::<u64>())];
			let length = u32::try_from(list.len() * size_of::<u64>()).map_err(io::Error::other)?;
			let start = list.as_mut_ptr().cast::<ACL>();
			// SAFETY: `list` holds `length` bytes, aligned to 8, which the call makes an empty
			// list.
			if unsafe { InitializeAcl(start, length, ACL_REVISION) } == 0 {
				return Err(io::Error::last_os_error());
			}
			for sid in who {
				// SAFETY: `start` is the list just made, with room for each entry, which the
				// call checks; `sid` holds a valid name, which it copies.
				let added = unsafe {
					AddAccessAllowedAceEx(
						start,
						ACL_REVISION,
						inherited,
						FILE_ALL_ACCESS,
						sid.as_ptr().cast_mut().cast(),
					)
				};
				if added == 0 {
					return Err(io::Error::last_os_error());
				}
			}
			Ok(Self { list })
		}

		/// What `make` gives, called with this list as what a new file or folder gets.
		fn with<T>(&self, make: impl FnOnce(*const SECURITY_ATTRIBUTES) -> T) -> io::Result<T> {
			let mut descriptor = SECURITY_DESCRIPTOR::default();
			let at = (&raw mut descriptor).cast::<c_void>();
			let list = self.list.as_ptr().cast::<ACL>();
			// SAFETY: `descriptor` lives to the end of this function, and the first call makes it
			// one; it then points to `list`, which `self` keeps as long.
			let ready = unsafe {
				InitializeSecurityDescriptor(at, SECURITY_DESCRIPTOR_REVISION) != 0
					&& SetSecurityDescriptorDacl(at, 1, list, 0) != 0
					&& SetSecurityDescriptorControl(at, SE_DACL_PROTECTED, SE_DACL_PROTECTED) != 0
			};
			if !ready {
				return Err(io::Error::last_os_error());
			}
			let length =
				u32::try_from(size_of::<SECURITY_ATTRIBUTES>()).map_err(io::Error::other)?;
			let attributes = SECURITY_ATTRIBUTES {
				nLength: length,
				lpSecurityDescriptor: at,
				bInheritHandle: 0,
			};
			Ok(make(&raw const attributes))
		}
	}

	pub(super) fn how_to(path: &Path) -> String {
		let file = File::open(path);
		if (file.as_ref()).is_ok_and(|file| keeps_rights(file).is_ok_and(|keeps| !keeps)) {
			return "move it to another drive, as this one keeps no rights of files".to_owned();
		}
		let others = file.and_then(|file| others_of(&file)).unwrap_or_default();
		if others.own_it {
			return "copy it to a new file of your own, as another account owns it".to_owned();
		}
		// By their numbers, as the names of accounts differ by the language of Windows.
		let own = own_sid().ok().and_then(|sid| written(&sid));
		let mut keep = String::new();
		for sid in (own.iter().map(String::as_str)).chain(["S-1-3-4", "S-1-5-18", "S-1-5-32-544"]) {
			let _ = write!(keep, " *{sid}:F");
		}
		let others: BTreeSet<String> = (others.listed.iter())
			.filter_map(|sid| written(sid))
			.collect();
		let mut remove = String::new();
		for (index, sid) in others.iter().enumerate() {
			let _ = write!(
				remove,
				"{} *{sid}",
				if index == 0 { " /remove:g" } else { "" }
			);
		}
		format!(
			"make it yours alone, such as with icacls \"{}\" /inheritance:r{remove} /grant:r{keep}",
			path.display()
		)
	}

	/// Whether the drive that an open file is on keeps the rights of its files: one with exFAT
	/// or FAT does not.
	fn keeps_rights(file: &File) -> io::Result<bool> {
		let mut flags = 0;
		// SAFETY: the handle is the open file's; the call writes to `flags` alone, as it may
		// leave out what is null.
		let told = unsafe {
			GetVolumeInformationByHandleW(
				file.as_raw_handle(),
				ptr::null_mut(),
				0,
				ptr::null_mut(),
				ptr::null_mut(),
				&raw mut flags,
				ptr::null_mut(),
				0,
			)
		};
		if told == 0 {
			return Err(io::Error::last_os_error());
		}
		Ok(flags & FILE_PERSISTENT_ACLS != 0)
	}

	/// An account's name as Windows writes it, such as `S-1-5-18`.
	fn written(sid: &[u64]) -> Option<String> {
		let bytes: Vec<u8> = sid.iter().flat_map(|part| part.to_ne_bytes()).collect();
		let count = usize::from(*bytes.get(1)?);
		let authority =
			(bytes.get(2..8)?.iter()).fold(0_u64, |all, &byte| all << 8 | u64::from(byte));
		let mut text = format!("S-{}-{authority}", bytes.first()?);
		for part in bytes.get(8..8 + 4 * count)?.as_chunks::<4>().0 {
			let _ = write!(text, "-{}", u32::from_le_bytes(*part));
		}
		Some(text)
	}

	#[cfg(test)]
	mod tests {
		use super::is_ours;

		#[test]
		fn a_file_of_another_account_is_no_private_one() {
			let own = "S-1-5-21-1-2-3-1001";
			let other = "S-1-5-21-1-2-3-1002";
			let users = "S-1-5-32-545";
			let system = "S-1-5-18";
			let cloud = "S-1-12-1-1-2-3-4";
			for (owner, runs, runs_it, is_elsewhere, is) in [
				(own, own, false, false, true),
				(system, own, false, false, true),
				("S-1-5-32-544", own, false, false, true),
				(other, own, false, false, false),
				(users, own, false, false, false),
				// On another computer, by its account there, but not by a group's, nor by
				// another of a directory that both computers go by.
				("S-1-5-21-7-8-9-1002", own, false, true, true),
				("S-1-22-1-1000", own, false, true, true),
				("S-1-5-21-7-8-9-1002", cloud, false, true, true),
				(other, own, false, true, false),
				("S-1-12-1-5-6-7-8", cloud, false, true, false),
				(users, own, false, true, false),
				("S-1-1-0", own, false, true, false),
				// A program of the system's, such as a service, or of an administrator who
				// agreed to it, reads a person's file.
				(own, system, true, false, true),
				(other, own, true, false, true),
				(other, own, true, true, true),
				(users, system, true, false, false),
			] {
				assert_eq!(
					is_ours(owner, runs, runs_it, is_elsewhere),
					is,
					"{owner} by {runs}, {runs_it}, {is_elsewhere}"
				);
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use std::fs;
	use std::io::Write as _;
	use std::path::PathBuf;

	use super::*;

	/// A new folder of the test `name`.
	fn folder(name: &str) -> PathBuf {
		let folder = std::env::temp_dir().join(format!(
			"nibkeep-drives-private-{name}-{}",
			std::process::id()
		));
		let _ = fs::remove_dir_all(&folder);
		fs::create_dir_all(&folder).expect("makes a folder");
		folder
	}

	fn open_to_others(path: &Path) -> bool {
		others_may_open(&File::open(path).expect("opens")).expect("the system tells its rights")
	}

	/// Lets the other users of the computer do with `path` what `rights` says: `R` to read, `W` to
	/// write.
	fn let_others(path: &Path, rights: &str) {
		#[cfg(unix)]
		{
			use std::os::unix::fs::PermissionsExt as _;
			let mode = if rights == "R" { 0o604 } else { 0o602 };
			fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("sets the mode");
		}
		// The group of users, by the name that every language of Windows has for it.
		#[cfg(windows)]
		icacls(&format!(
			"\"{}\" /grant *S-1-5-32-545:{rights}",
			path.display()
		));
	}

	/// Runs `icacls` with a command line as a person types it.
	#[cfg(windows)]
	fn icacls(arguments: &str) {
		use std::os::windows::process::CommandExt as _;
		let program = crate::system_folder()
			.expect("Windows says it")
			.join("icacls.exe");
		let done = std::process::Command::new(program)
			.raw_arg(arguments)
			.output()
			.expect("runs icacls");
		assert!(done.status.success(), "{done:?}");
	}

	#[test]
	fn a_private_file_is_its_owners_alone_and_replaces_nothing() {
		let folder = folder("file");
		let path = folder.join("key");
		let mut file = make_private_file(&path).expect("makes the file");
		assert!(!others_may_open(&file).expect("tells"));
		file.write_all(b"secret").expect("writes");
		drop(file);
		assert_eq!(fs::read(&path).expect("its owner reads it"), b"secret");
		let refused = make_private_file(&path).expect_err("something is there");
		assert_eq!(refused.kind(), io::ErrorKind::AlreadyExists);
		assert_eq!(fs::read(&path).expect("reads"), b"secret");
		fs::remove_dir_all(&folder).expect("its owner deletes it");
	}

	#[test]
	fn a_file_that_others_read_or_write_is_told_and_the_command_closes_it() {
		let folder = folder("others");
		for rights in ["R", "W"] {
			let path = folder.join(format!("open to {rights}"));
			drop(make_private_file(&path).expect("makes the file"));
			let_others(&path, rights);
			assert!(open_to_others(&path), "{rights}");
		}
		// What a person is told to run makes it theirs alone, whatever its folder gives it, and
		// whatever it gives others itself.
		let_others(&folder, "R");
		#[cfg(unix)]
		fs::set_permissions(&folder, std::os::unix::fs::PermissionsExt::from_mode(0o755))
			.expect("sets the mode");
		#[cfg(windows)]
		icacls(&format!(
			"\"{}\" /grant *S-1-5-32-545:(OI)(CI)R",
			folder.display()
		));
		let path = folder.join("a passphrase");
		fs::write(&path, "correct horse").expect("writes");
		let_others(&path, "R");
		assert!(open_to_others(&path));
		let command = how_to_make_private(&path);
		#[cfg(unix)]
		{
			let quoted = path.display().to_string().replace('\'', "'\\''");
			assert_eq!(
				command,
				format!("make it yours alone, such as with chmod 600 '{quoted}'")
			);
			fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600))
				.expect("sets the mode");
		}
		#[cfg(windows)]
		icacls(
			command
				.split_once("icacls ")
				.expect("a command of icacls")
				.1,
		);
		assert!(!open_to_others(&path), "{command}");
		assert_eq!(fs::read(&path).expect("still reads"), b"correct horse");
		fs::remove_dir_all(&folder).expect("removes");
	}

	#[test]
	fn what_is_made_in_a_private_folder_is_private_too() {
		let folder = folder("folder");
		let private = folder.join("private");
		make_private_folder(&private).expect("makes the folder");
		let refused = make_private_folder(&private).expect_err("it is there");
		assert_eq!(refused.kind(), io::ErrorKind::AlreadyExists);
		fs::create_dir(private.join("inner")).expect("makes a folder");
		let path = private.join("inner").join("a.txt");
		fs::write(&path, "a").expect("writes");
		// On Unix the folder keeps others out; on Windows each file does too.
		#[cfg(unix)]
		{
			use std::os::unix::fs::PermissionsExt as _;
			let mode = fs::metadata(&private)
				.expect("is there")
				.permissions()
				.mode();
			assert_eq!(mode & 0o777, 0o700);
		}
		#[cfg(windows)]
		assert!(!open_to_others(&path));
		fs::remove_dir_all(&folder).expect("its owner deletes it");
	}
}
