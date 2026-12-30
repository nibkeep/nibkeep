//! Values of fields.

use std::fmt;

use nibkeep_base::cbor::{self, FromCbor, ToCbor, Value as Cbor};
use nibkeep_base::{EntityId, Hash};
use nibkeep_time::Edtf;

use crate::kinds::{Decimal, Name, Quantity};

/// A value of a field: a literal, or a reference to another entity.
///
/// In CBOR, a value is the array `[kind, payload]`. Values that this version of NibKeep
/// cannot read are kept as they are.
///
/// A value may be a person's secret, and does not know it. So in a release build its debug form,
/// which a panic or a log prints, tells its kind and nothing that it holds.
#[derive(Clone, PartialEq, Eq)]
pub enum Value {
	/// Text.
	Text(String),
	/// A whole number.
	Integer(i64),
	/// Yes or no.
	Boolean(bool),
	/// A date, a date and time, or an interval, with any precision and uncertainty.
	Date(Edtf),
	/// Another entity.
	Reference(EntityId),
	/// The content of a file. Two values with one hash are the same content, whatever the
	/// lengths they give: [`Value::is_same`] compares them so, and `==` as they are written.
	Blob {
		/// The hash of the content.
		hash: Hash,
		/// How many bytes the content has, at most [`i64::MAX`]: `None` in the earlier form,
		/// which gave the hash alone.
		length: Option<u64>,
	},
	/// A decimal number, with the precision it was written with.
	Decimal(Decimal),
	/// A decimal number with its unit.
	Quantity(Quantity),
	/// The name of an entity, in its parts.
	Name(Name),
	/// Bytes, whose meaning the field fixes.
	Bytes(Vec<u8>),
	/// A value that this version of NibKeep cannot read, kept as it is.
	Unknown(UnknownValue),
}

/// A value that this version of NibKeep cannot read: one of a kind it does not know, or
/// one whose payload it cannot parse, such as a date in a newer format.
///
/// Only decoding makes one, so it never equals a value that this version can read. Its debug form
/// hides what it holds as that of [`Value`] does.
#[derive(Clone, PartialEq, Eq)]
pub struct UnknownValue {
	kind: u64,
	payload: Cbor,
}

impl UnknownValue {
	/// The kind of the value. It can be a known kind, if only the payload is unreadable.
	#[must_use]
	pub const fn kind(&self) -> ValueKind {
		ValueKind::from_code(self.kind)
	}

	/// The payload, in CBOR.
	#[must_use]
	pub const fn payload(&self) -> &Cbor {
		&self.payload
	}
}

/// Whether the debug form of a value tells what it holds: only in builds for development, whose
/// values are those of tests.
const TELLS_VALUES: bool = cfg!(debug_assertions);

impl fmt::Debug for Value {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		debug_value(self, TELLS_VALUES, f)
	}
}

impl fmt::Debug for UnknownValue {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		debug_unknown(self, TELLS_VALUES, f)
	}
}

/// Writes a value's debug form: what it holds too if `tells`, else its kind alone.
fn debug_value(value: &Value, tells: bool, f: &mut fmt::Formatter<'_>) -> fmt::Result {
	if !tells {
		return write!(f, "{:?}(..)", value.kind());
	}
	match value {
		Value::Text(text) => f.debug_tuple("Text").field(text).finish(),
		Value::Integer(integer) => f.debug_tuple("Integer").field(integer).finish(),
		Value::Boolean(boolean) => f.debug_tuple("Boolean").field(boolean).finish(),
		Value::Date(date) => f.debug_tuple("Date").field(date).finish(),
		Value::Reference(entity) => f.debug_tuple("Reference").field(entity).finish(),
		Value::Blob { hash, length } => (f.debug_struct("Blob"))
			.field("hash", hash)
			.field("length", length)
			.finish(),
		Value::Decimal(decimal) => f.debug_tuple("Decimal").field(decimal).finish(),
		Value::Quantity(quantity) => f.debug_tuple("Quantity").field(quantity).finish(),
		Value::Name(name) => f.debug_tuple("Name").field(name).finish(),
		Value::Bytes(bytes) => f.debug_tuple("Bytes").field(bytes).finish(),
		Value::Unknown(unknown) => f.debug_tuple("Unknown").field(unknown).finish(),
	}
}

/// Writes the debug form of a value that cannot be read, as [`debug_value`] does.
fn debug_unknown(value: &UnknownValue, tells: bool, f: &mut fmt::Formatter<'_>) -> fmt::Result {
	let mut shown = f.debug_struct("UnknownValue");
	shown.field("kind", &value.kind);
	if tells {
		shown.field("payload", &value.payload).finish()
	} else {
		shown.finish_non_exhaustive()
	}
}

/// The kind of a value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ValueKind {
	/// Text.
	Text,
	/// A whole number.
	Integer,
	/// Yes or no.
	Boolean,
	/// A date.
	Date,
	/// Another entity.
	Reference,
	/// The content of a file.
	Blob,
	/// A decimal number.
	Decimal,
	/// A decimal number with its unit.
	Quantity,
	/// The name of an entity.
	Name,
	/// Bytes.
	Bytes,
	/// A kind that this version of NibKeep does not know.
	Other(OtherKind),
}

/// A kind of value that this version of NibKeep does not know. Only
/// [`ValueKind::from_code`] makes one, so its number is never that of a known kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct OtherKind(u64);

impl OtherKind {
	/// The number that stands for the kind in CBOR.
	#[must_use]
	pub const fn code(self) -> u64 {
		self.0
	}
}

impl ValueKind {
	/// The number that stands for the kind in CBOR.
	#[must_use]
	pub const fn code(self) -> u64 {
		match self {
			Self::Text => 0,
			Self::Integer => 1,
			Self::Boolean => 2,
			Self::Date => 3,
			Self::Reference => 4,
			Self::Blob => 5,
			Self::Decimal => 6,
			Self::Quantity => 7,
			Self::Name => 8,
			Self::Bytes => 9,
			Self::Other(other) => other.0,
		}
	}

	/// The kind that a number stands for.
	#[must_use]
	pub const fn from_code(code: u64) -> Self {
		match code {
			0 => Self::Text,
			1 => Self::Integer,
			2 => Self::Boolean,
			3 => Self::Date,
			4 => Self::Reference,
			5 => Self::Blob,
			6 => Self::Decimal,
			7 => Self::Quantity,
			8 => Self::Name,
			9 => Self::Bytes,
			other => Self::Other(OtherKind(other)),
		}
	}
}

impl Value {
	/// The content with this hash, in the earlier form, without its length: enough to find
	/// the values that hold it.
	#[must_use]
	pub const fn content(hash: Hash) -> Self {
		Self::Blob { hash, length: None }
	}

	/// The content with this hash, of so many bytes, as every new version states it.
	#[must_use]
	pub const fn content_of(hash: Hash, length: u64) -> Self {
		Self::Blob {
			hash,
			length: Some(length),
		}
	}

	/// The canonical encoding by which values are compared and found: the value's own, but
	/// of a content the one without its length, as the hash alone says what it is.
	#[must_use]
	pub fn to_compare(&self) -> Vec<u8> {
		match self.as_content() {
			Some(hash) => cbor::to_vec(&Self::content(hash)),
			None => cbor::to_vec(self),
		}
	}

	/// Whether two values are the same: equal, or one content, whatever the lengths given.
	#[must_use]
	pub fn is_same(&self, other: &Self) -> bool {
		match (self.as_content(), other.as_content()) {
			(Some(one), Some(other)) => one == other,
			_ => self == other,
		}
	}

	/// The kind of the value.
	#[must_use]
	pub fn kind(&self) -> ValueKind {
		match self {
			Self::Text(_) => ValueKind::Text,
			Self::Integer(_) => ValueKind::Integer,
			Self::Boolean(_) => ValueKind::Boolean,
			Self::Date(_) => ValueKind::Date,
			Self::Reference(_) => ValueKind::Reference,
			Self::Blob { .. } => ValueKind::Blob,
			Self::Decimal(_) => ValueKind::Decimal,
			Self::Quantity(_) => ValueKind::Quantity,
			Self::Name(_) => ValueKind::Name,
			Self::Bytes(_) => ValueKind::Bytes,
			Self::Unknown(unknown) => unknown.kind(),
		}
	}

	/// The text, if the value is text.
	#[must_use]
	pub fn as_text(&self) -> Option<&str> {
		match self {
			Self::Text(text) => Some(text),
			_ => None,
		}
	}

	/// The date, if the value is a date.
	#[must_use]
	pub fn as_date(&self) -> Option<&Edtf> {
		match self {
			Self::Date(date) => Some(date),
			_ => None,
		}
	}

	/// The text that search finds the value by: text itself, and every part of a name.
	#[must_use]
	pub fn searchable_texts(&self) -> Vec<&str> {
		match self {
			Self::Text(text) => vec![text.as_str()],
			Self::Name(name) => name.parts().map(|(_, text)| text).collect(),
			_ => Vec::new(),
		}
	}

	/// The text to show for the value where a name is expected: a name written in full, or
	/// text.
	#[must_use]
	pub fn as_name_text(&self) -> Option<&str> {
		match self {
			Self::Name(name) => Some(name.full()),
			Self::Text(text) => Some(text),
			_ => None,
		}
	}

	/// The name, if the value is a name.
	#[must_use]
	pub fn as_name(&self) -> Option<&Name> {
		match self {
			Self::Name(name) => Some(name),
			_ => None,
		}
	}

	/// The hash of the content, if the value is one.
	#[must_use]
	pub fn as_content(&self) -> Option<Hash> {
		match self {
			Self::Blob { hash, .. } => Some(*hash),
			_ => None,
		}
	}

	/// The bytes, if the value is bytes.
	#[must_use]
	pub fn as_bytes(&self) -> Option<&[u8]> {
		match self {
			Self::Bytes(bytes) => Some(bytes),
			_ => None,
		}
	}

	/// The entity referred to, if the value is a reference.
	#[must_use]
	pub fn as_reference(&self) -> Option<EntityId> {
		match self {
			Self::Reference(entity) => Some(*entity),
			_ => None,
		}
	}
}

impl ToCbor for Value {
	fn to_cbor(&self) -> Cbor {
		let payload = match self {
			Self::Text(text) => text.to_cbor(),
			Self::Integer(integer) => integer.to_cbor(),
			Self::Boolean(boolean) => boolean.to_cbor(),
			Self::Date(date) => date.to_cbor(),
			Self::Reference(entity) => entity.to_cbor(),
			Self::Blob { hash, length: None } => hash.to_cbor(),
			Self::Blob {
				hash,
				length: Some(length),
			} => Cbor::Array(vec![hash.to_cbor(), length.to_cbor()]),
			Self::Decimal(decimal) => decimal.to_cbor(),
			Self::Quantity(quantity) => quantity.to_cbor(),
			Self::Name(name) => name.to_cbor(),
			Self::Bytes(bytes) => Cbor::Bytes(bytes.clone()),
			Self::Unknown(unknown) => unknown.payload.clone(),
		};
		Cbor::Array(vec![self.kind().code().to_cbor(), payload])
	}
}

impl FromCbor for Value {
	fn from_cbor(value: &Cbor) -> Result<Self, cbor::Error> {
		const EXPECTED: &str = "a value: [kind, payload]";
		let Cbor::Array(items) = value else {
			return Err(cbor::Error::Expected(EXPECTED));
		};
		let [kind, payload] = items.as_slice() else {
			return Err(cbor::Error::Expected(EXPECTED));
		};
		let code = u64::from_cbor(kind).map_err(|_| cbor::Error::Expected(EXPECTED))?;
		let known = match ValueKind::from_code(code) {
			ValueKind::Text => String::from_cbor(payload).ok().map(Self::Text),
			ValueKind::Integer => i64::from_cbor(payload).ok().map(Self::Integer),
			ValueKind::Boolean => bool::from_cbor(payload).ok().map(Self::Boolean),
			ValueKind::Date => Edtf::from_cbor(payload).ok().map(Self::Date),
			ValueKind::Reference => EntityId::from_cbor(payload).ok().map(Self::Reference),
			ValueKind::Blob => content_from(payload),
			ValueKind::Decimal => Decimal::from_cbor(payload).map(Self::Decimal),
			ValueKind::Quantity => Quantity::from_cbor(payload).map(Self::Quantity),
			ValueKind::Name => Name::from_cbor(payload).map(Self::Name),
			ValueKind::Bytes => match payload {
				Cbor::Bytes(bytes) => Some(Self::Bytes(bytes.clone())),
				_ => None,
			},
			ValueKind::Other(_) => None,
		};
		// What this version cannot read is kept, so that it is never lost.
		Ok(known.unwrap_or_else(|| {
			Self::Unknown(UnknownValue {
				kind: code,
				payload: payload.clone(),
			})
		}))
	}
}

/// A content: its hash alone, or `[hash, length]`.
fn content_from(payload: &Cbor) -> Option<Value> {
	let Cbor::Array(items) = payload else {
		return Hash::from_cbor(payload).ok().map(Value::content);
	};
	let [hash, length] = items.as_slice() else {
		return None;
	};
	let length = u64::from_cbor(length).ok()?;
	i64::try_from(length).ok()?;
	Some(Value::Blob {
		hash: Hash::from_cbor(hash).ok()?,
		length: Some(length),
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A value's debug form as a release build writes it.
	struct Released<'a>(&'a Value);

	impl fmt::Debug for Released<'_> {
		fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
			debug_value(self.0, false, f)
		}
	}

	struct ReleasedUnknown<'a>(&'a UnknownValue);

	impl fmt::Debug for ReleasedUnknown<'_> {
		fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
			debug_unknown(self.0, false, f)
		}
	}

	#[test]
	fn a_release_never_prints_what_a_value_holds() {
		let unknown = UnknownValue {
			kind: 99,
			payload: Cbor::Text("hunter2".to_owned()),
		};
		for value in [
			Value::Text("hunter2".to_owned()),
			Value::Name(Name::new("hunter2")),
			Value::Bytes(b"hunter2".to_vec()),
			Value::Unknown(unknown.clone()),
		] {
			// For whoever develops, it does, as an assertion that fails has to say.
			let told = format!("{value:?}");
			let bytes = format!("{:?}", b"hunter2");
			let is_told = told.contains("hunter2") || told.contains(&bytes);
			assert_eq!(is_told, TELLS_VALUES, "{told}");
			let released = format!("{:?} {:#?}", Released(&value), Released(&value));
			assert!(released.contains("(..)"), "{released}");
			assert!(!released.contains("hunter2") && !released.contains(&bytes));
		}
		let released = format!("{:?}", ReleasedUnknown(&unknown));
		assert_eq!(released, "UnknownValue { kind: 99, .. }");
		let integer = format!("{:?}", Released(&Value::Integer(4_111)));
		assert_eq!(integer, "Integer(..)");
	}
}
