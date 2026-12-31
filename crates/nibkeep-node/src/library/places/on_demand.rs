//! Files on demand: in a place of this mode, a live one, a file takes no space on the disk
//! until a program opens it ([technical design: files on demand]). What stands for it is a
//! *placeholder*, which shows its size and time, and carries a name that says which file and
//! version it stands for ([specification: places on demand]). So no program of ours reads one to
//! find out, which would bring its content. The content comes from the app that registered the
//! folder with the system, as a program reads it.
//!
//! Only Windows has such files in a folder that programs of ours can keep, its Cloud Files.
//!
//! [technical design: files on demand]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#159-files-on-demand
//! [specification: places on demand]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/files.md#places-on-demand

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::Metadata;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use nibkeep_base::{EntityId, Hash, SpaceId};
use nibkeep_model::{Value, fields};
use nibkeep_std::SECRET_FILE;
use nibkeep_time::Timestamp;

#[cfg(windows)]
use super::index::RACY_NANOS;
use super::index::{Entry, Index, Version};
use super::locate::{Listings, Located, located_in};
use super::pace::Pacing;
use super::secrecy::is_nibsecret;
use super::state::{FolderState, split};
#[cfg(windows)]
use super::walk::nanos;
use super::walk::{Found, FoundKind, NIBIGNORE, glance, look};
use super::write::{Content, Place, copy_version, not_placed, same_version};
use crate::NodeError;
use crate::library::Library;
use crate::rename::arrive;

/// The name that a placeholder carries: the file that it stands for, and the content that the
/// file had then. A folder's names the folder alone, and so does that of a file whose content
/// only the disk or the space's secrets have ([specification: places on demand]).
///
/// [specification: places on demand]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/files.md#places-on-demand
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaceholderName {
	/// The file or folder.
	pub entity: EntityId,
	/// The content of the version of the file.
	pub content: Option<Hash>,
}

/// What every name starts with, so that one of another program, or of a later form, is not
/// taken for one of these.
const FORM: &str = "nibkeep-files/1";

/// How many files are put in a folder at once at most, before it is asked whether the time is
/// over.
const TOGETHER: usize = 100;

/// How long after a first look a second one tells whether files go from a folder right now.
const LOOKS_AGAIN_AFTER: Duration = Duration::from_secs(1);

impl PlaceholderName {
	/// The bytes that the placeholder carries: the form, the entity and the content, a line
	/// each, the last without an end.
	#[must_use]
	pub fn to_bytes(&self) -> Vec<u8> {
		let content = self.content.map(|content| content.to_string());
		format!("{FORM}\n{}\n{}", self.entity, content.unwrap_or_default()).into_bytes()
	}

	/// The name that these bytes are, if they are one.
	#[must_use]
	pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
		let mut lines = std::str::from_utf8(bytes).ok()?.split('\n');
		if lines.next()? != FORM {
			return None;
		}
		let entity = lines.next()?.parse().ok()?;
		let content = match lines.next()? {
			"" => None,
			content => Some(content.parse().ok()?),
		};
		(lines.next().is_none()).then_some(Self { entity, content })
	}
}

/// What a placeholder is to show of a version of a file.
pub(super) struct Shown {
	name: PlaceholderName,
	size: u64,
	modified: SystemTime,
}

/// Whether a file's content is not all on the disk, so that reading it brings it.
pub(super) fn is_away(metadata: &Metadata) -> bool {
	#[cfg(windows)]
	{
		nibkeep_drives::is_away(metadata)
	}
	#[cfg(not(windows))]
	{
		let _ = metadata;
		false
	}
}

/// Whether files on demand can be in the folder at `root`: an app registered it with the
/// system.
pub(super) fn is_possible_in(root: &Path) -> bool {
	#[cfg(windows)]
	{
		nibkeep_drives::takes_placeholders(root)
	}
	#[cfg(not(windows))]
	{
		let _ = root;
		false
	}
}

/// The name of what is at `on_disk`, if it is a placeholder of ours, and whether it may have
/// been edited since.
pub(super) fn name_at(on_disk: &Path) -> Option<(PlaceholderName, bool)> {
	#[cfg(windows)]
	{
		let found = nibkeep_drives::placeholder_at(on_disk).ok()??;
		Some((PlaceholderName::from_bytes(&found.name)?, found.edited))
	}
	#[cfg(not(windows))]
	{
		let _ = on_disk;
		None
	}
}

/// The content that a file stands for which is not all on the disk, as its name says, if it was
/// not edited since: what reading it whole would find.
pub(super) fn content_away(found: &Found) -> Option<Hash> {
	if !found.away {
		return None;
	}
	let (name, edited) = name_at(&found.on_disk)?;
	name.content.filter(|_| !edited)
}

/// The version of `entity` that the file at `on_disk` was edited from, or is, as its name says.
pub(super) fn version_named(on_disk: &Path, entity: EntityId) -> Option<Hash> {
	let (name, _) = name_at(on_disk)?;
	name.content.filter(|_| name.entity == entity)
}

/// Makes placeholders in the folder `folder`, each by its file name there, where nothing is.
/// Returns how each went, in order.
fn make_in(folder: &Path, files: &[(&OsStr, &Shown)]) -> io::Result<Vec<io::Result<()>>> {
	#[cfg(windows)]
	{
		let names: Vec<Vec<u8>> = (files.iter())
			.map(|(_, shown)| shown.name.to_bytes())
			.collect();
		let placeholders: Vec<_> = (files.iter().zip(&names))
			.map(|((_, shown), name)| placeholder(shown, name))
			.collect();
		let files: Vec<_> = (files.iter().zip(&placeholders))
			.map(|((file, _), placeholder)| (*file, placeholder))
			.collect();
		nibkeep_drives::make_placeholders(folder, &files)
	}
	#[cfg(not(windows))]
	{
		let _ = (
			folder,
			files
				.iter()
				.map(|(_, shown)| (&shown.name, shown.size, shown.modified)),
		);
		Err(io::ErrorKind::Unsupported.into())
	}
}

/// Has the file that `found` is stand for another version, if it is still as it was found, and
/// no program writes it.
fn replace(found: &Found, shown: &Shown) -> io::Result<()> {
	#[cfg(windows)]
	{
		let name = shown.name.to_bytes();
		let seen = (found.size, found.modified.and_then(moment_of));
		nibkeep_drives::replace_with_placeholder(&found.on_disk, seen, &placeholder(shown, &name))
	}
	#[cfg(not(windows))]
	{
		let _ = (found, shown);
		Err(io::ErrorKind::Unsupported.into())
	}
}

#[cfg(windows)]
fn placeholder<'a>(shown: &Shown, name: &'a [u8]) -> nibkeep_drives::Placeholder<'a> {
	nibkeep_drives::Placeholder {
		name,
		size: shown.size,
		modified: shown.modified,
	}
}

/// Names the file that `found` is by what it holds, if it is still as it was found; one that
/// `stays` never gives its space back.
fn name_file(found: &Found, name: &PlaceholderName, stays: bool) -> io::Result<()> {
	#[cfg(windows)]
	{
		let seen = (found.size, found.modified.and_then(moment_of));
		nibkeep_drives::name_placeholder(&found.on_disk, seen, &name.to_bytes(), stays)
	}
	#[cfg(not(windows))]
	{
		let _ = (found, name, stays);
		Err(io::ErrorKind::Unsupported.into())
	}
}

/// Whether anything of a file may have changed since `read_at`, in nanoseconds since 1970, as
/// the system says by itself, or it does not say. The system's note of a change may be of a
/// moment shortly before it, so one made shortly before `read_at` may have come after it.
fn may_have_changed_since(found: &Found, read_at: i64) -> bool {
	#[cfg(windows)]
	{
		(nibkeep_drives::changed_at(&found.on_disk).ok())
			.and_then(nanos)
			.is_none_or(|changed| changed.saturating_add(RACY_NANOS) >= read_at)
	}
	#[cfg(not(windows))]
	{
		let _ = (found, read_at);
		true
	}
}

/// Names a folder, which the system then shows as in step.
fn name_folder(on_disk: &Path, entity: EntityId) -> io::Result<()> {
	#[cfg(windows)]
	{
		let name = PlaceholderName {
			entity,
			content: None,
		};
		nibkeep_drives::name_folder(on_disk, &name.to_bytes())
	}
	#[cfg(not(windows))]
	{
		let _ = (on_disk, entity);
		Err(io::ErrorKind::Unsupported.into())
	}
}

/// Whether the person asked to keep the file at `on_disk` always on this device.
fn is_kept_here(on_disk: &Path) -> bool {
	#[cfg(windows)]
	{
		std::fs::symlink_metadata(on_disk)
			.is_ok_and(|metadata| nibkeep_drives::is_kept_here(&metadata))
	}
	#[cfg(not(windows))]
	{
		let _ = on_disk;
		false
	}
}

/// Says again that the person keeps the file at `on_disk` always on this device, once another
/// file took its place. It is no more than a mark, so nothing fails without it.
fn keep_here(on_disk: &Path) {
	#[cfg(windows)]
	{
		let _ = nibkeep_drives::keep_here(on_disk);
	}
	#[cfg(not(windows))]
	{
		let _ = on_disk;
	}
}

/// A moment of nanoseconds since 1970, as the file system tells it.
#[cfg(windows)]
fn moment_of(nanos: i64) -> Option<SystemTime> {
	UNIX_EPOCH.checked_add(Duration::from_nanos(u64::try_from(nanos).ok()?))
}

/// Whether programs read the file at `path` of a place unasked, so that it is never away:
/// `.nibignore` and `.nibsecret` files.
fn is_read_unasked(path: &str) -> bool {
	split(path).1.eq_ignore_ascii_case(NIBIGNORE) || is_nibsecret(path)
}

/// Whether anything in the folder at `root` has no content on the disk.
pub(super) fn holds_any_away(root: &Path, apart: &[PathBuf]) -> bool {
	let walked = glance(root, &BTreeSet::new(), apart);
	walked.found.values().any(|found| found.away)
}

/// Whether files go from the folder at `root` right now, as while the system takes those that
/// are away because an app stopped showing it.
pub(super) fn loses_files(root: &Path, left_out: &BTreeSet<String>, apart: &[PathBuf]) -> bool {
	let before = glance(root, left_out, apart).found;
	std::thread::sleep(LOOKS_AGAIN_AFTER);
	let after = glance(root, left_out, apart).found;
	before.keys().any(|path| !after.contains_key(path))
}

impl Library {
	/// What a placeholder at `path` of a place on demand is to show of a version of `entity`;
	/// `None` if the file is written whole: a link, a secret file, a text merged here that no
	/// blob holds, a file that programs read unasked, and one of whose version the space does
	/// not say the size, or says that it is empty though its hash is not that of nothing.
	pub(super) fn shown_of(
		&self,
		space: SpaceId,
		state: &FolderState,
		(path, entity, version): (&str, EntityId, &Version),
	) -> Result<Option<Shown>, NodeError> {
		let Version::File { content, .. } = version else {
			return Ok(None);
		};
		if state.is_secret(entity) || state.text_of(version).is_some() || is_read_unasked(path) {
			return Ok(None);
		}
		let live = self.space(space)?.stored.log().state();
		for &id in state
			.heads
			.get(&entity)
			.map_or_default(|heads| &heads.content[..])
		{
			let Some(statement) = live.statement(id)? else {
				continue;
			};
			let Value::Blob {
				hash,
				length: Some(size),
			} = statement.value
			else {
				continue;
			};
			if hash != *content {
				continue;
			}
			let size = match (size, *content == Hash::of(&[])) {
				(_, true) => 0,
				(0, false) => continue,
				(size, false) => size,
			};
			let said = match statement.qualifiers.get(&fields::MODIFIED) {
				Some(Value::Date(said)) => said.local_seconds(),
				_ => None,
			};
			let said = said.and_then(|(local, offset)| {
				let seconds = local - i64::from(offset.unwrap_or(0)) * 60;
				UNIX_EPOCH.checked_add(Duration::from_secs(u64::try_from(seconds).ok()?))
			});
			let recorded = live.recorded(id)?.map_or(0, Timestamp::millis);
			return Ok(Some(Shown {
				name: PlaceholderName {
					entity,
					content: Some(*content),
				},
				size,
				modified: said.unwrap_or(UNIX_EPOCH + Duration::from_millis(recorded)),
			}));
		}
		Ok(None)
	}

	/// Puts a file on demand at the path `path` of a place, where nothing is: with its content
	/// where the person keeps what is in its folder on this device, if this device holds it.
	/// Returns what is there then, or why nothing is.
	pub(super) fn show_new(
		&self,
		space: SpaceId,
		place: Place<'_>,
		(path, content): (&str, &Content<'_>),
		shown: &Shown,
	) -> Result<Found, String> {
		let (folder, name) = split(path);
		let mut made = self.show_in(space, place, folder, &[(name, content, shown)]);
		made.pop().unwrap_or_else(|| look(&place.root.join(path)))
	}

	/// Puts files on demand in the folder at the path `folder` of a place, each with its name
	/// there, as [`Library::show_new`] does one: the way to the folder is checked, and the
	/// system is asked, once for all. Returns what is there then of each, or why nothing is, in order.
	fn show_in(
		&self,
		space: SpaceId,
		place: Place<'_>,
		folder: &str,
		files: &[(&str, &Content<'_>, &Shown)],
	) -> Vec<Result<Found, String>> {
		let names: Vec<&str> = files.iter().map(|(name, ..)| *name).collect();
		let (at, targets) = match Self::places_for(place, (folder, &names)) {
			Ok(places) => places,
			Err(why) => return files.iter().map(|_| Err(why.clone())).collect(),
		};
		let mut to_make = Vec::new();
		for (target, (.., shown)) in targets.iter().zip(files) {
			if let Ok(target) = target
				&& let Some(name) = target.file_name()
			{
				arrive(target);
				to_make.push((name, *shown));
			}
		}
		let made = match make_in(&at, &to_make) {
			Ok(made) => made,
			Err(error) => (to_make.iter())
				.map(|_| Err(io::Error::new(error.kind(), error.to_string())))
				.collect(),
		};
		let mut made = made.into_iter();
		(targets.into_iter().zip(files))
			.map(|(target, (_, content, shown))| {
				let target = target?;
				if let Some(Err(error)) = made.next() {
					return Err(not_placed(&error));
				}
				let found = look(&target)?;
				if shown.size > 0
					&& is_kept_here(&target)
					&& self
						.show_whole(space, &found, content, (shown, true))
						.is_ok()
				{
					return look(&target);
				}
				Ok(found)
			})
			.collect()
	}

	/// Puts new files on demand in a place, a folder at a time ([`Library::show_in`]), each as
	/// `what` says, by its path, file and version, and has `take` take each with what is there
	/// then, or why nothing is, or with nothing if it is one to write whole
	/// ([`Library::shown_of`]). It stops once it `is_over`, which is asked with whether
	/// anything was put there yet, and returns whether it got to all.
	pub(super) fn show_together<T>(
		&self,
		space: SpaceId,
		(place, state): (Place<'_>, &FolderState),
		(files, what): (Vec<T>, impl Fn(&T) -> (String, EntityId, Version)),
		is_over: impl Fn(bool) -> bool,
		mut take: impl FnMut(T, Option<Result<Found, String>>),
	) -> bool {
		let mut folders: BTreeMap<String, Vec<(T, String, EntityId, Version)>> = BTreeMap::new();
		for file in files {
			let (path, entity, version) = what(&file);
			let folder = split(&path).0.to_owned();
			let of_folder = folders.entry(folder).or_default();
			of_folder.push((file, path, entity, version));
		}
		let mut has_begun = false;
		for (folder, files) in folders {
			let mut files = files.into_iter().peekable();
			while files.peek().is_some() {
				if is_over(has_begun) {
					return false;
				}
				has_begun = true;
				let mut together = Vec::new();
				for (file, path, entity, version) in files.by_ref().take(TOGETHER) {
					match self.shown_of(space, state, (&path, entity, &version)) {
						Ok(Some(shown)) => together.push((file, path, version, shown)),
						Ok(None) => take(file, None),
						Err(error) => take(file, Some(Err(error.to_string()))),
					}
				}
				let contents: Vec<Content<'_>> = (together.iter())
					.map(|(_, _, version, _)| state.content(version, false))
					.collect();
				let shown: Vec<(&str, &Content<'_>, &Shown)> = (together.iter().zip(&contents))
					.map(|((_, path, _, shown), content)| (split(path).1, content, shown))
					.collect();
				let made = self.show_in(space, place, &folder, &shown);
				let files: Vec<T> = together.into_iter().map(|(file, ..)| file).collect();
				for (file, made) in files.into_iter().zip(made) {
					take(file, Some(made));
				}
			}
		}
		true
	}

	/// Has the file that `found` is stand for another version, if it is still as it was found:
	/// with its content if the person keeps it on this device, and this device holds it, or if
	/// it is empty: Windows takes a size of 0 as one to leave as it is, and nothing is to come.
	/// Returns whether it is a placeholder of that version now, which so carries its name.
	pub(super) fn show_over(
		&self,
		space: SpaceId,
		(found, content): (&Found, &Content<'_>),
		shown: &Shown,
	) -> Result<bool, String> {
		if found.kind != FoundKind::File {
			return Err("a link is in its place".to_owned());
		}
		let is_kept = is_kept_here(&found.on_disk);
		if shown.size == 0 {
			let nothing = Content::bytes(&[], false, false);
			return (self.show_whole(space, found, &nothing, (shown, is_kept))).map(|()| false);
		}
		if is_kept
			&& self
				.show_whole(space, found, content, (shown, true))
				.is_ok()
		{
			return Ok(false);
		}
		replace(found, shown)
			.map(|()| true)
			.map_err(|error| error.to_string())
	}

	/// Writes the version whole over the file that `found` is, and marks it as the person had
	/// it, if `is_kept`: always kept on this device.
	fn show_whole(
		&self,
		space: SpaceId,
		found: &Found,
		content: &Content<'_>,
		(shown, is_kept): (&Shown, bool),
	) -> Result<(), String> {
		self.write_over(space, found, content)?;
		// Without its name and its mark it is a file as any, which the next pass names.
		if let Ok(now) = look(&found.on_disk)
			&& name_file(&now, &shown.name, false).is_ok()
			&& is_kept
		{
			keep_here(&found.on_disk);
		}
		Ok(())
	}

	/// Gives the files and folders of a place on demand the names of what they hold, where the
	/// index does not say that they have them, as those of a save just recorded: from then on
	/// they can give their space back, and the system shows them as in step. What cannot be
	/// named now, as while a program has it open, is left for another pass. Returns whether the
	/// time was over first.
	pub(super) fn name_what_it_holds(
		&self,
		space: SpaceId,
		(folder, root): (EntityId, &Path),
		index: &Index,
		pacing: &Pacing<'_>,
	) -> Result<bool, NodeError> {
		let (files, folders) = index.not_named(folder)?;
		if files.is_empty() && folders.is_empty() {
			return Ok(false);
		}
		let live = self.space(space)?.stored.log().state();
		let listings = Listings::apart(&self.apart());
		let turn = pacing.turn();
		let mut named = (Vec::new(), Vec::new());
		let mut is_over = false;
		for (path, held) in folders {
			if let (Some(&entity), None) = (held.entities.first(), &held.leads_to)
				&& let Located::Here(on_disk) = located_in(&listings, root, &path)
				&& !path.is_empty()
				&& name_folder(&on_disk, entity).is_ok()
			{
				named.1.push(path);
			}
		}
		for (at, (path, entry)) in files.into_iter().enumerate() {
			// The first in any case, so that each pass gets on.
			if at > 0 && turn.is_over() {
				is_over = true;
				break;
			}
			if let Located::Here(on_disk) = located_in(&listings, root, &path)
				&& let Ok(found) = look(&on_disk)
			{
				let is_secret = live.types(entry.entity)?.contains(&SECRET_FILE);
				if name_as_held(&path, (&entry, is_secret), &found) {
					named.0.push(path);
				}
			}
		}
		index.named(folder, &named)?;
		Ok(is_over)
	}
}

/// Names a file by the version that its entry says it holds, if it is as the entry says; whether
/// it has that name now, or needs none.
fn name_as_held(path: &str, (entry, is_secret): (&Entry, bool), found: &Found) -> bool {
	let Version::File { content, .. } = &entry.version else {
		return true;
	};
	if found.kind != FoundKind::File || !entry.untouched(found.size, found.modified) {
		return false;
	}
	// The system may drop what the file holds once it has the name, so an edit that kept its
	// size and time is looked for, where the system says that something changed.
	if !found.away
		&& may_have_changed_since(found, entry.read_at)
		&& !copy_version(found).is_some_and(|holds| same_version(found, &holds, &entry.version))
	{
		return false;
	}
	// A merge of branches is on the disk alone, until a version records it.
	let is_here_alone = is_secret || !entry.parts.is_empty();
	let name = PlaceholderName {
		entity: entry.entity,
		content: (!is_here_alone).then_some(*content),
	};
	name_file(found, &name, is_here_alone || is_read_unasked(path)).is_ok()
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_name_reads_back_and_another_program_s_does_not() {
		let entity = EntityId::from_bytes([7; 16]);
		for content in [None, Some(Hash::of(b"notes"))] {
			let name = PlaceholderName { entity, content };
			assert_eq!(PlaceholderName::from_bytes(&name.to_bytes()), Some(name));
		}
		let folder = PlaceholderName {
			entity,
			content: None,
		};
		let text = String::from_utf8(folder.to_bytes()).expect("text");
		assert_eq!(text, format!("nibkeep-files/1\n{entity}\n"));
		let example = "nibkeep-files/1\n0190a5c4-7f00-7000-8000-000000000001\n\
		               blake3:6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85";
		let read = PlaceholderName::from_bytes(example.as_bytes()).expect("reads");
		assert_eq!(read.content, Some(Hash::of(b"abc")));
		assert_eq!(read.to_bytes(), example.as_bytes());
		for other in ["", "-", "nibkeep-files/2\n", &format!("{text}\n")] {
			assert_eq!(PlaceholderName::from_bytes(other.as_bytes()), None);
		}
		assert_eq!(PlaceholderName::from_bytes(&[0xff, 0xfe]), None);
	}

	/// The system notes when a file changed by a clock that is behind the one we read, so an
	/// edit right after a look may bear a moment before it.
	#[cfg(windows)]
	#[test]
	fn a_change_noted_shortly_before_a_look_may_have_come_after_it() {
		let name = format!("nibkeep-node-changed-since-{}", std::process::id());
		let folder = nibkeep_testkit::empty_directory(std::env::temp_dir(), &name);
		std::fs::write(folder.join("a.txt"), "a").expect("writes");
		let found = look(&folder.join("a.txt")).expect("is there");
		let changed = nibkeep_drives::changed_at(&found.on_disk).expect("NTFS says when");
		let changed = nanos(changed).expect("a moment");
		let tick = 15_625_000;
		for (read_at, may) in [
			(changed - tick, true),
			(changed, true),
			(changed + tick, true),
			(changed + RACY_NANOS, true),
			(changed + RACY_NANOS + 1, false),
		] {
			assert_eq!(
				may_have_changed_since(&found, read_at),
				may,
				"{}",
				read_at - changed
			);
		}
		std::fs::remove_dir_all(&folder).expect("removes");
	}

	#[test]
	fn the_files_of_rules_are_read_unasked() {
		for path in [
			".nibignore",
			"in/.nibignore",
			".nibsecret",
			"in/deep/.nibsecret",
		] {
			assert!(is_read_unasked(path), "{path}");
		}
		for path in ["nibignore", ".nibignore/a", "notes.md"] {
			assert!(!is_read_unasked(path), "{path}");
		}
	}
}
