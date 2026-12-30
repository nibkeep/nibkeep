//! The physical drives that a volume is on, named by their partition tables, as Windows
//! itself reads them, for counting copies by disk ([technical design: where the copies
//! are]): the volume is asked which drives its extents are on, and each drive for its
//! layout, whose GPT's GUID or MBR's signature names it. Elsewhere this is empty: Linux
//! reads the same from udev's records, in `nibkeep-node`.
//!
//! And a rename that replaces nothing ([technical design: places by commits]), which Rust has not, and
//! which on other systems `nibkeep-node` takes from `rustix`; and the number by which a file
//! system knows a file or a folder, which tells one that moved. And reading a file out of the
//! way of the programs that save it ([technical design: live places]), and whether one has it
//! open for writing; and hearing that something changed in a folder. And a link to a folder that
//! takes no right that a user lacks. And whether the computer runs on its battery. And files that
//! take no space until a program opens them ([technical design: files on demand]). And the folder
//! that holds Windows' own programs.
//!
//! These are calls into Windows of their own, so `unsafe` code, kept to this crate.
//!
//! One thing is here for every system, so that each program asks it the same way: files and
//! folders that only their owner opens, and whether others can open one.
//!
//! [technical design: where the copies are]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#96-where-the-copies-are
//! [technical design: files on demand]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#159-files-on-demand
//! [technical design: live places]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#154-live-places
//! [technical design: places by commits]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#155-places-by-commits

#![cfg_attr(test, allow(clippy::disallowed_methods, clippy::disallowed_macros))]

#[cfg(windows)]
mod cloud;
#[cfg(windows)]
mod junction;
#[cfg(windows)]
mod number;
#[cfg(windows)]
mod power;
mod private;
#[cfg(windows)]
mod rename;
#[cfg(windows)]
mod system;
#[cfg(windows)]
mod watch;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
mod yielding;

#[cfg(windows)]
pub use cloud::{
	Placeholder, PlaceholderFound, is_away, is_kept_here, keep_here, make_placeholder,
	make_placeholders, name_folder, name_placeholder, placeholder_at, register_sync_root,
	replace_with_placeholder, takes_placeholders, unregister_sync_root,
};
#[cfg(windows)]
pub use junction::link_to_folder;
#[cfg(windows)]
pub use number::{changed_at, file_identity, file_number};
#[cfg(windows)]
pub use power::on_battery;
pub use private::{how_to_make_private, make_private_file, make_private_folder, others_may_open};
#[cfg(windows)]
pub use rename::rename_new;
#[cfg(windows)]
pub use system::system_folder;
#[cfg(windows)]
pub use watch::FolderWatch;
#[cfg(windows)]
pub use windows::partition_tables;
#[cfg(windows)]
pub use yielding::{YieldingFile, is_open_for_writing};

/// A drive's partition table, by its ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PartitionTable {
	/// A GPT, by its GUID, as 16 bytes in the order that its text gives them.
	Gpt([u8; 16]),
	/// An MBR, by its 32-bit signature.
	Mbr(u32),
}

impl PartitionTable {
	/// The GUID's 16 bytes, in the order that its text gives them, from the order that
	/// Windows keeps a GUID in memory: its first three fields little-endian.
	#[must_use]
	pub fn gpt_from_memory(guid: [u8; 16]) -> Self {
		let mut text = guid;
		text[..4].reverse();
		text[4..6].reverse();
		text[6..8].reverse();
		Self::Gpt(text)
	}
}

#[cfg(test)]
mod tests {
	use super::PartitionTable;

	#[test]
	fn a_guid_in_memory_reads_as_its_text() {
		// {00112233-4455-6677-8899-aabbccddeeff}, as Windows keeps it in memory.
		let memory = [
			0x33, 0x22, 0x11, 0x00, 0x55, 0x44, 0x77, 0x66, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
			0xee, 0xff,
		];
		assert_eq!(
			PartitionTable::gpt_from_memory(memory),
			PartitionTable::Gpt([
				0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
				0xee, 0xff,
			])
		);
	}
}
