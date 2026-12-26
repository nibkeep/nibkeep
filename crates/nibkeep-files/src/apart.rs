//! Settling the versions of a file that clash apart, each as a file of its own, where nobody
//! is asked (`docs/spec/files.md`, section 4).

use std::collections::BTreeSet;

use nibkeep_base::{EntityId, StatementId};
use nibkeep_model::migration::{self, Write};
use nibkeep_model::storage::Statements;
use nibkeep_model::{FieldName, MigrationName, Name, Statement, TypeName, Value, fields};
use nibkeep_std::{
	CONTENT, EXECUTABLE, FILE, LINK_TARGET, MEDIA_TYPE, PARENT_FOLDER, SECRET_CONTENT, SECRET_FILE,
	SIZE, SYMBOLIC_LINK,
};
use unicode_normalization::UnicodeNormalization as _;

use crate::{Changes, Folders, Kind};

/// The name by which settling versions apart derives its IDs and writes its notes, as a
/// migration does.
pub const SETTLED_APART: MigrationName = MigrationName::from_static("std.settled-apart");

/// How long the name of a file may be, in bytes: what every file system in use holds.
const LONGEST_NAME: usize = 255;

/// How long the name of a device may be in a file's name, in bytes.
const LONGEST_DEVICE: usize = 64;

/// How long an extension may be, in bytes, with its dot: more is part of the name.
const LONGEST_EXTENSION: usize = 16;

/// What settling the versions of a file apart writes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettledApart {
	/// The files that the versions but the first become, whose changes come before the file's
	/// own.
	pub beside: Vec<FileBeside>,
	/// What it writes on the file: its first version again, in place of all of them.
	pub own: Vec<Write>,
}

/// A file that a version becomes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileBeside {
	/// Its entity, whose ID every device derives alike.
	pub entity: EntityId,
	/// The statement of the version that it holds.
	pub version: StatementId,
	/// Its name.
	pub name: String,
	/// What is said of it.
	pub writes: Vec<Write>,
}

impl<S: Statements, C: Changes> Folders<'_, S, C>
where
	C::Error: From<S::Error>,
{
	/// What settling the versions of `file` apart writes, given the statements of all of them,
	/// each with the name of the device that made it, and whether the file is executable.
	/// Versions of one content are one. `None` if there are not two, or if it is no file or link
	/// of a folder.
	///
	/// Whether the versions clash is the caller's to say, who can read them.
	///
	/// # Errors
	///
	/// Returns an error if the state cannot be read.
	pub fn settled_apart(
		&self,
		file: EntityId,
		versions: &[(StatementId, String)],
		executable: bool,
	) -> Result<Option<SettledApart>, C::Error> {
		let file = self.state.canonical(file)?;
		let (of_type, field) = match self.kind(file)? {
			Some(Kind::File) => (FILE, CONTENT),
			Some(Kind::SecretFile) => (SECRET_FILE, SECRET_CONTENT),
			Some(Kind::Link) => (SYMBOLIC_LINK, LINK_TARGET),
			Some(Kind::Folder | Kind::Repository) | None => return Ok(None),
		};
		let all: BTreeSet<StatementId> = versions.iter().map(|(id, _)| *id).collect();
		let mut contents = BTreeSet::new();
		let mut distinct = Vec::new();
		for &id in &all {
			if let Some(version) = self.state.statement(id)?
				&& contents.insert(version.value.to_compare())
			{
				distinct.push(version.into_owned());
			}
		}
		let Some((first, others)) = distinct.split_first().filter(|(_, rest)| !rest.is_empty())
		else {
			return Ok(None);
		};
		let mut own = vec![version_again(&field, first, all.clone())];
		own.extend(size_apart(&of_type, first).map(|size| Write::new(SIZE, size, all)));
		let shown = Shown {
			name: (self.state.last_written(file, &fields::NAME)?)
				.and_then(|name| name.value.as_name_text().map(str::to_owned))
				.unwrap_or_default(),
			home: self.home(file)?,
			media_type: (self.state.last_written(file, &MEDIA_TYPE)?)
				.map(|media_type| media_type.value.clone()),
			executable,
			of_type,
			field,
		};
		let beside = (others.iter())
			.map(|version| {
				let made_on = versions.iter().find(|(id, _)| *id == version.id);
				let device = made_on.map_or("", |(_, device)| device.as_str());
				self.beside(file, &shown, (version, device))
			})
			.collect();
		Ok(Some(SettledApart { beside, own }))
	}

	/// The file that a version made on `device` becomes, beside the one it is of.
	fn beside(
		&self,
		file: EntityId,
		shown: &Shown,
		(version, device): (&Statement, &str),
	) -> FileBeside {
		let label = version.id.to_string();
		let name = marked(&shown.name, &format!("edited on {}", in_a_name(device)));
		let write = |field: FieldName, value: Value| Write::new(field, value, [version.id]);
		let mut writes = vec![
			write(fields::TYPE, Value::Text(shown.of_type.to_string())),
			write(fields::NAME, Value::Name(Name::new(&name))),
			write(PARENT_FOLDER, Value::Reference(shown.home)),
		];
		writes.extend((shown.media_type.clone()).map(|media_type| write(MEDIA_TYPE, media_type)));
		writes.extend(size_apart(&shown.of_type, version).map(|size| write(SIZE, size)));
		writes.push(version_again(
			&shown.field,
			version,
			BTreeSet::from([version.id]),
		));
		if shown.executable {
			writes.push(write(EXECUTABLE, Value::Boolean(true)));
		}
		FileBeside {
			entity: migration::entity_id(self.space, &SETTLED_APART, file, &label),
			version: version.id,
			name,
			writes: (writes.into_iter())
				.map(|write| write.of_made(&label))
				.collect(),
		}
	}
}

/// What a file shows that the files beside it share.
struct Shown {
	name: String,
	home: EntityId,
	media_type: Option<Value>,
	executable: bool,
	of_type: TypeName,
	field: FieldName,
}

/// A version, stated again from `replaces`, with when it was last modified.
fn version_again(field: &FieldName, version: &Statement, replaces: BTreeSet<StatementId>) -> Write {
	let mut qualifiers = version.qualifiers.clone();
	qualifiers.remove(&fields::MIGRATED_FROM);
	Write::new(field.clone(), version.value.clone(), replaces).with_qualifiers(qualifiers)
}

/// The length of a secret version, which its file says apart, for a replica whose secrets are
/// locked; that of any other, its content says.
fn size_apart(of_type: &TypeName, version: &Statement) -> Option<Value> {
	match version.value {
		Value::Blob {
			length: Some(length),
			..
		} if *of_type == SECRET_FILE => i64::try_from(length).ok().map(Value::Integer),
		_ => None,
	}
}

/// A file's name with a mark in brackets before its extension, as `Plan (2).odt`, cut so that
/// a file system can hold it.
///
/// The extension is what follows the last dot, with the dot, if more than dots comes before it
/// and it is a short word: `.bashrc` and `v1. Last one` have none.
#[must_use]
pub fn marked(name: &str, mark: &str) -> String {
	let (stem, extension) = split_extension(name);
	let room = LONGEST_NAME.saturating_sub(mark.len() + extension.len() + " ()".len());
	format!("{} ({mark}){extension}", cut(stem, room))
}

/// The name that a file gets where another has its name in the folder: with ` (2)` before its
/// extension, or the first number from there on whose name `is_free`, in place of such a
/// number that the name already has, so that a third `Plan.odt` is `Plan (3).odt`.
#[must_use]
pub fn free_name(name: &str, is_free: impl Fn(&str) -> bool) -> String {
	let (stem, extension) = split_extension(name);
	let plain = format!("{}{extension}", without_number(stem));
	(2..=u32::MAX)
		.map(|number| marked(&plain, &number.to_string()))
		.find(|name| is_free(name))
		.unwrap_or_else(|| name.to_owned())
}

/// A name's part before its extension, less a number from 2 to 999 in brackets after a space.
fn without_number(stem: &str) -> &str {
	let numbered = stem
		.strip_suffix(')')
		.and_then(|rest| rest.rsplit_once(" ("))
		.filter(|(before, number)| {
			!before.is_empty()
				&& (1..=3).contains(&number.len())
				&& number.bytes().all(|byte| byte.is_ascii_digit())
				&& !number.starts_with('0')
				&& *number != "1"
		});
	numbered.map_or(stem, |(before, _)| before)
}

/// A name's part before its extension, and the extension, with its dot, as [`marked`] says.
fn split_extension(name: &str) -> (&str, &str) {
	let at = name.rfind('.').filter(|&at| {
		let extension = &name[at..];
		!name[..at].trim_matches('.').is_empty()
			&& extension.len() <= LONGEST_EXTENSION
			&& !extension.contains(char::is_whitespace)
	});
	name.split_at(at.unwrap_or(name.len()))
}

/// A device's name as a file's name can hold it on every system.
fn in_a_name(device: &str) -> String {
	let device: String = (device.trim().nfc())
		.map(|character| match character {
			'/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '-',
			character if character.is_control() => '-',
			character => character,
		})
		.collect();
	if device.is_empty() {
		"another device".to_owned()
	} else {
		cut(&device, LONGEST_DEVICE).to_owned()
	}
}

/// The start of a text, of at most so many bytes, with no half of a character.
fn cut(text: &str, longest: usize) -> &str {
	let mut end = longest.min(text.len());
	while !text.is_char_boundary(end) {
		end -= 1;
	}
	&text[..end]
}
