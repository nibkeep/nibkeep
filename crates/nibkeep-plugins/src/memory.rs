//! Memory of the host's own, for plugins that read secrets ([`crate::Options::wipe_memory`]):
//! every byte that a plugin could have written is overwritten as its memory is dropped, and
//! as it moves to a larger block. While it lives, it is locked out of swap where the system
//! lets the program lock that much, and left out of core dumps on Linux and Android.
//!
//! Wasmtime frees its own memories without overwriting them, so what a plugin read would stay
//! in the process's memory, and in the system's, until something else is written there.

use std::ptr::NonNull;
use std::slice;

use wasmtime::{LinearMemory, MemoryCreator, MemoryType};
use zeroize::Zeroize;

/// WebAssembly's page: what every block's size is a multiple of.
const PAGE: usize = 64 << 10;

/// What is called, in tests, with a memory's bytes just before and just after they are
/// overwritten: `false` with what the plugin left, then `true` with the same bytes again.
#[cfg(feature = "testing")]
pub type WipeHook = fn(overwritten: bool, bytes: &[u8]);

/// Makes the memories of a host's plugins.
pub(crate) struct Creator {
	#[cfg(feature = "testing")]
	pub(crate) hook: Option<WipeHook>,
}

// SAFETY: each memory is a block of its own, zeroed, mapped from the system and never smaller
// than the size it reports (`Wiped`). The host asks for no reservation and no guard,
// as `Host::new` configures and `new_memory` checks, so compiled code checks the bounds of
// every access, and a memory may move as it grows.
#[allow(unsafe_code)]
unsafe impl MemoryCreator for Creator {
	fn new_memory(
		&self,
		_ty: MemoryType,
		minimum: usize,
		maximum: Option<usize>,
		reserved_size_in_bytes: Option<usize>,
		guard_size_in_bytes: usize,
	) -> Result<Box<dyn LinearMemory>, String> {
		// Wasmtime gives the reservation it was configured with, which is none.
		if reserved_size_in_bytes.unwrap_or(0) != 0 || guard_size_in_bytes != 0 {
			return Err("a memory of the host's own takes no reservation and no guard".to_owned());
		}
		let mut block = Block::new(minimum)?;
		block.touched = minimum;
		#[cfg(feature = "testing")]
		{
			block.hook = self.hook;
		}
		Ok(Box::new(Wiped {
			block,
			size: minimum,
			maximum,
		}))
	}
}

/// A plugin's memory: the bytes it may reach, the first `size` of its block.
struct Wiped {
	block: Block,
	size: usize,
	maximum: Option<usize>,
}

// SAFETY: `as_ptr` points to the block's first byte, and the block holds `byte_capacity`
// bytes, at least `byte_size`, all zeroed when they first become reachable: a new block is
// zeroed, and one that replaces another gets the old one's bytes and zeroes after them.
#[allow(unsafe_code)]
unsafe impl LinearMemory for Wiped {
	fn byte_size(&self) -> usize {
		self.size
	}

	fn byte_capacity(&self) -> usize {
		self.block.capacity
	}

	fn grow_to(&mut self, new_size: usize) -> wasmtime::Result<()> {
		if self.maximum.is_some_and(|maximum| new_size > maximum) {
			wasmtime::bail!("past the memory's maximum");
		}
		if new_size > self.block.capacity {
			// Twice as large, so that a plugin growing a page at a time is not copied each
			// time; but no larger than the memory may grow.
			let doubled = self.block.capacity.saturating_mul(2);
			let capacity = doubled
				.min(self.maximum.unwrap_or(usize::MAX))
				.max(new_size);
			let mut grown = Block::new(capacity).map_err(wasmtime::Error::msg)?;
			#[cfg(feature = "testing")]
			{
				grown.hook = self.block.hook;
			}
			grown
				.bytes_mut(self.size)
				.copy_from_slice(self.block.bytes(self.size));
			// The old block, dropped here, is overwritten.
			self.block = grown;
		}
		self.size = new_size;
		self.block.touched = self.block.touched.max(new_size);
		Ok(())
	}

	fn as_ptr(&self) -> *mut u8 {
		self.block.pointer.as_ptr()
	}
}

/// Memory mapped from the system, zeroed, which is overwritten as it is dropped. The system
/// gives its pages only as they are first written, so a block's room to grow costs nothing.
struct Block {
	pointer: NonNull<u8>,
	capacity: usize,
	/// How many of its first bytes a plugin could have written.
	touched: usize,
	/// Whether the system locked it out of swap.
	locked: bool,
	#[cfg(feature = "testing")]
	hook: Option<WipeHook>,
}

// SAFETY: a block is plain memory, which only the memory that owns it reaches, through
// Wasmtime, which runs one call in a store at a time.
#[allow(unsafe_code)]
unsafe impl Send for Block {}
// SAFETY: as for `Send`; a block has no methods that change it through a shared reference.
#[allow(unsafe_code)]
unsafe impl Sync for Block {}

impl Block {
	/// A zeroed block of at least `size` bytes, locked where the system allows it.
	fn new(size: usize) -> Result<Block, String> {
		let capacity = size
			.max(1)
			.checked_next_multiple_of(PAGE)
			.ok_or("a memory too large")?;
		let pointer = map(capacity).ok_or("the system gave no memory")?;
		let locked = protect(pointer, capacity);
		Ok(Block {
			pointer,
			capacity,
			touched: 0,
			locked,
			#[cfg(feature = "testing")]
			hook: None,
		})
	}

	/// The block's first `len` bytes, at most its size.
	fn bytes(&self, len: usize) -> &[u8] {
		assert!(len <= self.capacity, "within the block");
		// SAFETY: the block holds `capacity` initialized bytes (zeroed, then written by
		// the plugin), which only this block reaches while it is borrowed.
		#[allow(unsafe_code)]
		unsafe {
			slice::from_raw_parts(self.pointer.as_ptr(), len)
		}
	}

	/// The block's first `len` bytes, to change.
	fn bytes_mut(&mut self, len: usize) -> &mut [u8] {
		assert!(len <= self.capacity, "within the block");
		// SAFETY: as in `bytes`, and borrowed mutably, so nothing else reaches them.
		#[allow(unsafe_code)]
		unsafe {
			slice::from_raw_parts_mut(self.pointer.as_ptr(), len)
		}
	}
}

impl Drop for Block {
	fn drop(&mut self) {
		let touched = self.touched.min(self.capacity);
		#[cfg(feature = "testing")]
		if let Some(hook) = self.hook {
			hook(false, self.bytes(touched));
		}
		// Volatile writes, which the compiler keeps although the block is freed next.
		self.bytes_mut(touched).zeroize();
		#[cfg(feature = "testing")]
		if let Some(hook) = self.hook {
			hook(true, self.bytes(touched));
		}
		if self.locked {
			unlock(self.pointer, self.capacity);
		}
		unmap(self.pointer, self.capacity);
	}
}

/// Maps `len` bytes, a multiple of the system's page, readable, writable and zeroed.
#[allow(unsafe_code)]
fn map(len: usize) -> Option<NonNull<u8>> {
	#[cfg(unix)]
	{
		use rustix::mm::{MapFlags, ProtFlags};
		// SAFETY: a new private mapping at an address the system chooses, which overlaps
		// nothing of the program's.
		let pointer = unsafe {
			rustix::mm::mmap_anonymous(
				std::ptr::null_mut(),
				len,
				ProtFlags::READ | ProtFlags::WRITE,
				MapFlags::PRIVATE,
			)
		};
		pointer
			.ok()
			.and_then(|pointer| NonNull::new(pointer.cast()))
	}
	#[cfg(windows)]
	{
		use windows_sys::Win32::System::Memory::{
			MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc,
		};
		// SAFETY: as on Unix; Windows zeroes the pages it commits.
		let pointer = unsafe {
			VirtualAlloc(
				std::ptr::null(),
				len,
				MEM_COMMIT | MEM_RESERVE,
				PAGE_READWRITE,
			)
		};
		NonNull::new(pointer.cast())
	}
	#[cfg(not(any(unix, windows)))]
	{
		let layout = std::alloc::Layout::from_size_align(len, PAGE).ok()?;
		// SAFETY: the layout's size is at least a page, never zero.
		NonNull::new(unsafe { std::alloc::alloc_zeroed(layout) })
	}
}

/// Gives back to the system what [`map`] mapped.
#[allow(unsafe_code)]
fn unmap(
	pointer: NonNull<u8>,
	#[cfg_attr(
		windows,
		expect(
			unused_variables,
			reason = "VirtualFree releases a whole mapping by its address"
		)
	)]
	len: usize,
) {
	#[cfg(unix)]
	{
		// SAFETY: the range is a mapping that `map` made, unmapped once, here.
		let _ = unsafe { rustix::mm::munmap(pointer.as_ptr().cast(), len) };
	}
	#[cfg(windows)]
	{
		use windows_sys::Win32::System::Memory::{MEM_RELEASE, VirtualFree};
		// SAFETY: as on Unix.
		let _ = unsafe { VirtualFree(pointer.as_ptr().cast(), 0, MEM_RELEASE) };
	}
	#[cfg(not(any(unix, windows)))]
	{
		if let Ok(layout) = std::alloc::Layout::from_size_align(len, PAGE) {
			// SAFETY: as on Unix: `pointer` came from `alloc_zeroed` with this layout.
			unsafe { std::alloc::dealloc(pointer.as_ptr(), layout) }
		}
	}
}

/// Leaves the `len` bytes at `pointer` out of core dumps, where the system can, and locks
/// them out of swap, where it lets the program lock that much: whether it locked them.
#[allow(unsafe_code)]
fn protect(pointer: NonNull<u8>, len: usize) -> bool {
	#[cfg(any(target_os = "linux", target_os = "android"))]
	{
		// SAFETY: the range is a whole mapping of the program's own; the
		// advice changes what a core dump holds, never the memory itself.
		let _ = unsafe {
			rustix::mm::madvise(
				pointer.as_ptr().cast(),
				len,
				rustix::mm::Advice::LinuxDontDump,
			)
		};
	}
	#[cfg(unix)]
	{
		// SAFETY: as above; locking keeps the pages in memory and changes none of them.
		unsafe { rustix::mm::mlock(pointer.as_ptr().cast(), len) }.is_ok()
	}
	#[cfg(windows)]
	{
		// SAFETY: as above.
		unsafe {
			windows_sys::Win32::System::Memory::VirtualLock(pointer.as_ptr().cast(), len) != 0
		}
	}
	#[cfg(not(any(unix, windows)))]
	{
		let _ = (pointer, len);
		false
	}
}

/// Unlocks what [`protect`] locked.
#[allow(unsafe_code)]
fn unlock(pointer: NonNull<u8>, len: usize) {
	#[cfg(unix)]
	{
		// SAFETY: the range is what `protect` locked, still the program's own.
		let _ = unsafe { rustix::mm::munlock(pointer.as_ptr().cast(), len) };
	}
	#[cfg(windows)]
	{
		// SAFETY: as above.
		let _ = unsafe {
			windows_sys::Win32::System::Memory::VirtualUnlock(pointer.as_ptr().cast(), len)
		};
	}
	#[cfg(not(any(unix, windows)))]
	{
		let _ = (pointer, len);
	}
}
