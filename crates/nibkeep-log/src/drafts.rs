//! Drafts: what each of a user's replicas holds that no commit recorded yet, which it tells the
//! user's other replicas in one signed record for each space, sealed with the key of the
//! personal space
//! ([Log](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/log.md#12-drafts)).

use std::collections::BTreeMap;

use nibkeep_base::cbor::{self, FromCbor, ToCbor, Value};
use nibkeep_base::{EntityId, Hash, SpaceId};
use nibkeep_crypto::rand_core::CryptoRng;
use nibkeep_crypto::{Ed25519Signature, Envelope, Key, KeyId, ShortKey, SigningKey};

use crate::{LogError, SpaceKeys};

/// The context of the key, derived from a key of the personal space, that seals the drafts.
const DRAFTS_CONTEXT: &str = "nibkeep 2026-12 drafts";

/// The context of a record's signature.
const SIGNATURE_CONTEXT: &str = "nibkeep drafts";

/// The version of the format of records.
const VERSION: u64 = 1;

/// How long a record may be, 4 MiB, so that no replica fills another's disk with them.
pub const MAX_DRAFTS_LEN: usize = 4 * 1024 * 1024;

/// How many bytes the parts of a record may take together, 256 MiB, for the same reason.
pub const MAX_PARTS_SIZE: u64 = 256 * 1024 * 1024;

/// Where a draft's content is: a part of its record, which is a sealed blob.
#[derive(Clone, Debug)]
pub struct DraftPart {
	/// The sealed hash.
	pub sealed: Hash,
	/// The size of the sealed blob.
	pub size: u64,
	/// The key that opens it.
	pub key: Key,
}

impl PartialEq for DraftPart {
	fn eq(&self, other: &Self) -> bool {
		(self.sealed, self.size) == (other.sealed, other.size) && self.key.same_as(&other.key)
	}
}

impl Eq for DraftPart {}

/// What a draft holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DraftContent {
	/// A file's content.
	File {
		/// Its hash.
		content: Hash,
		/// How long it is.
		length: u64,
		/// The part that holds it.
		part: DraftPart,
	},
	/// A link, by its target.
	Link(String),
}

/// The last save of a path in a place by commits that no commit recorded yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Draft {
	/// The number of the save on its replica.
	pub number: u64,
	/// When it was found, in milliseconds since 1970.
	pub at: u64,
	/// The place's folder.
	pub folder: EntityId,
	/// Its path in the place.
	pub path: String,
	/// The file that the space has for it, if it has one.
	pub entity: Option<EntityId>,
	/// Whether it is executable.
	pub executable: bool,
	/// What it holds.
	pub content: DraftContent,
	/// The contents of the versions that it was edited from, sorted.
	pub from: Vec<Hash>,
}

/// The drafts of one replica in one space, as another of its user's replicas may have issued
/// them too.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DraftsOf {
	/// The space.
	pub space: SpaceId,
	/// The key of the replica.
	pub replica: KeyId,
}

/// A record of a replica's drafts in a space, which each newer one replaces.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DraftsRecord {
	personal: SpaceId,
	epoch: u64,
	of: DraftsOf,
	author: ShortKey,
	issued: u64,
	parts: BTreeMap<Hash, u64>,
	body: Envelope,
	signature: Ed25519Signature,
}

impl Draft {
	/// The part that holds its content, if it is a file's.
	#[must_use]
	pub const fn part(&self) -> Option<&DraftPart> {
		match &self.content {
			DraftContent::File { part, .. } => Some(part),
			DraftContent::Link(_) => None,
		}
	}

	fn to_cbor(&self) -> Value {
		let content = match &self.content {
			DraftContent::File {
				content,
				length,
				part,
			} => vec![
				0_u8.to_cbor(),
				content.to_cbor(),
				length.to_cbor(),
				part.sealed.to_cbor(),
				Value::Bytes(part.key.expose_bytes().to_vec()),
			],
			DraftContent::Link(target) => vec![1_u8.to_cbor(), target.to_cbor()],
		};
		Value::Array(vec![
			self.number.to_cbor(),
			self.at.to_cbor(),
			self.folder.to_cbor(),
			self.path.to_cbor(),
			(self.entity.as_ref()).map_or(Value::Null, ToCbor::to_cbor),
			self.executable.to_cbor(),
			Value::Array(content),
			self.from.to_cbor(),
		])
	}

	fn from_cbor(value: &Value, parts: &BTreeMap<Hash, u64>) -> Result<Self, LogError> {
		let operations = LogError::Operations;
		let bad = LogError::Drafts;
		let Value::Array(items) = value else {
			return Err(bad("a draft is an array of eight"));
		};
		let [
			number,
			at,
			folder,
			path,
			entity,
			executable,
			Value::Array(content),
			from,
		] = items.as_slice()
		else {
			return Err(bad("a draft is an array of eight"));
		};
		let content = match content.as_slice() {
			[kind, content, length, sealed, Value::Bytes(key)]
				if u64::from_cbor(kind).ok() == Some(0) =>
			{
				let sealed = Hash::from_cbor(sealed).map_err(operations)?;
				DraftContent::File {
					content: Hash::from_cbor(content).map_err(operations)?,
					length: u64::from_cbor(length).map_err(operations)?,
					part: DraftPart {
						sealed,
						size: *parts
							.get(&sealed)
							.ok_or(bad("a part that the header does not name"))?,
						key: Key::from_slice(key).ok_or(bad("a part's key is 32 bytes"))?,
					},
				}
			}
			[kind, target] if u64::from_cbor(kind).ok() == Some(1) => {
				DraftContent::Link(String::from_cbor(target).map_err(operations)?)
			}
			_ => return Err(bad("a draft's content is of a file or a link")),
		};
		let entity = match entity {
			Value::Null => None,
			entity => Some(EntityId::from_cbor(entity).map_err(operations)?),
		};
		let from = Vec::<Hash>::from_cbor(from).map_err(operations)?;
		if !from.is_sorted_by(|one, next| one < next) {
			return Err(bad("the versions of a draft are out of order"));
		}
		Ok(Self {
			number: u64::from_cbor(number).map_err(operations)?,
			at: u64::from_cbor(at).map_err(operations)?,
			folder: EntityId::from_cbor(folder).map_err(operations)?,
			path: String::from_cbor(path).map_err(operations)?,
			entity,
			executable: bool::from_cbor(executable).map_err(operations)?,
			content,
			from,
		})
	}
}

impl DraftsRecord {
	/// Issues a record of the `drafts` that `of` tells the replica and space of, by `signing`'s
	/// replica in the space `personal`, sealed with the newest of its `keys`, at `issued`, in
	/// milliseconds since 1970.
	#[must_use]
	pub fn issue(
		(personal, keys): (SpaceId, &SpaceKeys),
		signing: &SigningKey,
		of: DraftsOf,
		(issued, drafts): (u64, &[Draft]),
		rng: &mut impl CryptoRng,
	) -> Self {
		let (epoch, space_key) = keys.newest();
		let author = signing.short_key();
		let parts: BTreeMap<Hash, u64> = (drafts.iter())
			.filter_map(Draft::part)
			.map(|part| (part.sealed, part.size))
			.collect();
		let header = header((personal, epoch), of, (&author, issued), &parts);
		let mut drafts: Vec<&Draft> = drafts.iter().collect();
		drafts.sort_by_key(|draft| draft.number);
		let body = Value::Array(drafts.into_iter().map(Draft::to_cbor).collect());
		let body = Envelope::seal(
			&space_key.derive(DRAFTS_CONTEXT),
			&cbor::encode(&body),
			&cbor::encode(&header),
			rng,
		);
		let signature = signing.sign_ed25519(SIGNATURE_CONTEXT, &signed(&header, &body));
		Self {
			personal,
			epoch,
			of,
			author,
			issued,
			parts,
			body,
			signature,
		}
	}

	/// Reads a record from its encoding, and checks its signature: one that does not read, is
	/// longer than [`MAX_DRAFTS_LEN`], whose parts take more than [`MAX_PARTS_SIZE`], or that
	/// its author did not sign, is refused.
	///
	/// # Errors
	///
	/// Returns [`LogError::Drafts`] or [`LogError::Operations`] if the bytes are not a record,
	/// and [`LogError::InvalidSignature`] if its signature does not check.
	pub fn from_bytes(bytes: &[u8]) -> Result<Self, LogError> {
		let bad = LogError::Drafts;
		let operations = LogError::Operations;
		if bytes.len() > MAX_DRAFTS_LEN {
			return Err(bad("a record longer than 4 MiB"));
		}
		let value = cbor::decode(bytes).map_err(|error| operations(cbor::Error::Decode(error)))?;
		let Value::Array(items) = &value else {
			return Err(bad("a record is [1, header, body, signature]"));
		};
		let [version, header, body, signature] = items.as_slice() else {
			return Err(bad("a record is [1, header, body, signature]"));
		};
		if u64::from_cbor(version).ok() != Some(VERSION) {
			return Err(bad("a record of another version"));
		}
		let Value::Array(fields) = header else {
			return Err(bad("a header is an array of seven"));
		};
		let [
			personal,
			epoch,
			space,
			replica,
			author,
			issued,
			Value::Array(named),
		] = fields.as_slice()
		else {
			return Err(bad("a header is an array of seven"));
		};
		let mut parts = BTreeMap::new();
		let mut size: u64 = 0;
		for part in named {
			let Value::Array(pair) = part else {
				return Err(bad("a part is [sealed hash, size]"));
			};
			let [sealed, takes] = pair.as_slice() else {
				return Err(bad("a part is [sealed hash, size]"));
			};
			let sealed = Hash::from_cbor(sealed).map_err(operations)?;
			let takes = u64::from_cbor(takes).map_err(operations)?;
			if parts
				.last_key_value()
				.is_some_and(|(last, _)| *last >= sealed)
			{
				return Err(bad("the parts are out of order"));
			}
			size = size.saturating_add(takes);
			parts.insert(sealed, takes);
		}
		if size > MAX_PARTS_SIZE {
			return Err(bad("parts of more than 256 MiB"));
		}
		let record = Self {
			personal: SpaceId::from_cbor(personal).map_err(operations)?,
			epoch: u64::from_cbor(epoch).map_err(operations)?,
			of: DraftsOf {
				space: SpaceId::from_cbor(space).map_err(operations)?,
				replica: KeyId::from_cbor(replica).map_err(operations)?,
			},
			author: ShortKey::from_cbor(author).map_err(operations)?,
			issued: u64::from_cbor(issued).map_err(operations)?,
			parts,
			body: Envelope::from_cbor(body).map_err(operations)?,
			signature: Ed25519Signature::from_cbor(signature).map_err(operations)?,
		};
		(record.author)
			.verify(
				SIGNATURE_CONTEXT,
				&signed(header, &record.body),
				&record.signature,
			)
			.map_err(|_| LogError::InvalidSignature)?;
		Ok(record)
	}

	/// Its encoding, as it is stored and sent.
	#[must_use]
	pub fn to_bytes(&self) -> Vec<u8> {
		cbor::encode(&Value::Array(vec![
			VERSION.to_cbor(),
			self.header(),
			self.body.to_cbor(),
			self.signature.to_cbor(),
		]))
	}

	/// Opens the drafts that it tells, with the keys of the personal space.
	///
	/// # Errors
	///
	/// Returns [`LogError::UnknownEpoch`] if `keys` lack the one it was sealed with,
	/// [`LogError::Decryption`] if the body does not open, and [`LogError::Drafts`] or
	/// [`LogError::Operations`] if what it holds does not read, or needs other parts than the
	/// header names.
	pub fn open(&self, keys: &SpaceKeys) -> Result<Vec<Draft>, LogError> {
		let space_key = keys
			.get(self.epoch)
			.ok_or(LogError::UnknownEpoch(self.epoch))?;
		let key = space_key.derive(DRAFTS_CONTEXT);
		let plaintext = (self.body)
			.open(&key, &cbor::encode(&self.header()))
			.map_err(|_| LogError::Decryption)?;
		let value = cbor::decode(&plaintext)
			.map_err(|error| LogError::Operations(cbor::Error::Decode(error)))?;
		let Value::Array(items) = value else {
			return Err(LogError::Drafts("a body is an array of drafts"));
		};
		let drafts: Vec<Draft> = (items.iter())
			.map(|item| Draft::from_cbor(item, &self.parts))
			.collect::<Result<_, _>>()?;
		if !drafts.is_sorted_by(|one, next| one.number < next.number) {
			return Err(LogError::Drafts("the drafts are out of order"));
		}
		let mut held: Vec<Hash> = (drafts.iter())
			.filter_map(|draft| Some(draft.part()?.sealed))
			.collect();
		held.sort_unstable();
		held.dedup();
		if !held.iter().eq(self.parts.keys()) {
			return Err(LogError::Drafts("parts other than those of its drafts"));
		}
		Ok(drafts)
	}

	/// The personal space whose key seals it.
	#[must_use]
	pub const fn personal(&self) -> SpaceId {
		self.personal
	}

	/// Whose drafts it tells, and in which space.
	#[must_use]
	pub const fn of(&self) -> DraftsOf {
		self.of
	}

	/// The key of the replica that issued it, in short form.
	#[must_use]
	pub const fn author(&self) -> &ShortKey {
		&self.author
	}

	/// When it was issued, in milliseconds since 1970.
	#[must_use]
	pub const fn issued(&self) -> u64 {
		self.issued
	}

	/// The sizes of its parts, by their sealed hashes.
	#[must_use]
	pub const fn parts(&self) -> &BTreeMap<Hash, u64> {
		&self.parts
	}

	fn header(&self) -> Value {
		header(
			(self.personal, self.epoch),
			self.of,
			(&self.author, self.issued),
			&self.parts,
		)
	}
}

fn header(
	(personal, epoch): (SpaceId, u64),
	of: DraftsOf,
	(author, issued): (&ShortKey, u64),
	parts: &BTreeMap<Hash, u64>,
) -> Value {
	let parts = (parts.iter())
		.map(|(sealed, size)| Value::Array(vec![sealed.to_cbor(), size.to_cbor()]))
		.collect();
	Value::Array(vec![
		personal.to_cbor(),
		epoch.to_cbor(),
		of.space.to_cbor(),
		of.replica.to_cbor(),
		author.to_cbor(),
		issued.to_cbor(),
		Value::Array(parts),
	])
}

/// What a record's signature signs: the encoding of `[header, body]`.
fn signed(header: &Value, body: &Envelope) -> Vec<u8> {
	cbor::encode(&Value::Array(vec![header.clone(), body.to_cbor()]))
}

#[cfg(test)]
mod tests {
	use nibkeep_testkit::TestRng;

	use super::*;

	fn file(number: u64, text: &str, rng: &mut TestRng) -> Draft {
		let mut from = vec![Hash::of(b"one version"), Hash::of(b"another")];
		from.sort_unstable();
		Draft {
			number,
			at: 1_000 + number,
			folder: EntityId::random(rng),
			path: format!("notes/{number}.md"),
			entity: Some(EntityId::random(rng)),
			executable: false,
			content: DraftContent::File {
				content: Hash::of(text.as_bytes()),
				length: text.len() as u64,
				part: DraftPart {
					sealed: Hash::of(format!("sealed {text}").as_bytes()),
					size: 100 + number,
					key: Key::generate(rng),
				},
			},
			from,
		}
	}

	struct Issued {
		personal: SpaceId,
		keys: SpaceKeys,
		signing: SigningKey,
		of: DraftsOf,
	}

	fn issued(rng: &mut TestRng) -> Issued {
		let signing = SigningKey::generate(rng);
		Issued {
			personal: SpaceId::random(rng),
			keys: SpaceKeys::new(3, Key::generate(rng)),
			of: DraftsOf {
				space: SpaceId::random(rng),
				replica: signing.id(),
			},
			signing,
		}
	}

	impl Issued {
		fn record(&self, drafts: &[Draft], rng: &mut TestRng) -> DraftsRecord {
			let personal = (self.personal, &self.keys);
			DraftsRecord::issue(personal, &self.signing, self.of, (5_000, drafts), rng)
		}
	}

	#[test]
	fn a_record_reads_as_it_was_issued_and_opens_with_the_personal_key() {
		let mut rng = TestRng::new("drafts");
		let by = issued(&mut rng);
		let link = Draft {
			number: 9,
			entity: None,
			content: DraftContent::Link("releases/2026-12".to_owned()),
			from: Vec::new(),
			..file(9, "", &mut rng)
		};
		let drafts = [
			file(4, "a plan", &mut rng),
			file(7, "a list", &mut rng),
			link,
		];
		let backwards: Vec<Draft> = drafts.iter().rev().cloned().collect();
		let record = by.record(&backwards, &mut rng);
		let read = DraftsRecord::from_bytes(&record.to_bytes()).expect("reads");
		assert_eq!(read, record);
		assert_eq!((read.of(), read.issued()), (by.of, 5_000));
		assert_eq!(read.author(), &by.signing.short_key());
		assert_eq!(read.parts().values().sum::<u64>(), 104 + 107);
		assert_eq!(read.open(&by.keys).expect("opens"), drafts);
		assert!(matches!(
			read.open(&SpaceKeys::new(3, Key::generate(&mut rng))),
			Err(LogError::Decryption)
		));
		// With nothing left, a record says so.
		let empty = by.record(&[], &mut rng);
		assert_eq!(empty.open(&by.keys).expect("opens"), []);
	}

	#[test]
	fn a_record_that_was_changed_or_names_other_parts_is_refused() {
		let mut rng = TestRng::new("drafts, refused");
		let by = issued(&mut rng);
		let record = by.record(&[file(4, "a plan", &mut rng)], &mut rng);
		let refused = |record: &DraftsRecord| DraftsRecord::from_bytes(&record.to_bytes()).is_err();
		let other = SigningKey::generate(&mut rng);
		let body = by.record(&[], &mut rng).body;
		let changes: [&dyn Fn(&mut DraftsRecord); 8] = [
			&|record| record.personal = SpaceId::from_bytes([1; 16]),
			&|record| record.epoch += 1,
			&|record| record.of.space = SpaceId::from_bytes([1; 16]),
			&|record| record.of.replica = other.id(),
			&|record| record.author = other.short_key(),
			&|record| record.issued += 1,
			&|record| record.parts.clear(),
			&|record| record.body = body.clone(),
		];
		for (which, change) in changes.iter().enumerate() {
			let mut forged = record.clone();
			change(&mut forged);
			assert!(refused(&forged), "{which}");
		}

		// Its own author can sign what does not hold together, and then it does not open.
		let mut more = record;
		more.parts.insert(Hash::of(b"another part"), 5);
		let key = by.keys.newest().1.derive(DRAFTS_CONTEXT);
		let header = more.header();
		let drafts = Value::Array(vec![file(4, "a plan", &mut rng).to_cbor()]);
		more.body = Envelope::seal(
			&key,
			&cbor::encode(&drafts),
			&cbor::encode(&header),
			&mut rng,
		);
		let signed = signed(&header, &more.body);
		more.signature = by.signing.sign_ed25519(SIGNATURE_CONTEXT, &signed);
		let read = DraftsRecord::from_bytes(&more.to_bytes()).expect("reads");
		assert!(matches!(read.open(&by.keys), Err(LogError::Drafts(_))));
	}

	#[test]
	fn a_record_says_how_much_it_may_take() {
		let mut rng = TestRng::new("drafts, sizes");
		let by = issued(&mut rng);
		let mut large = file(1, "a film", &mut rng);
		let DraftContent::File { part, .. } = &mut large.content else {
			unreachable!("a file");
		};
		part.size = MAX_PARTS_SIZE - 102;
		let small = file(2, "a note", &mut rng);
		let fits = by.record(&[large.clone(), small.clone()], &mut rng);
		DraftsRecord::from_bytes(&fits.to_bytes()).expect("fits");
		let over = by.record(&[large, small, file(3, "one more", &mut rng)], &mut rng);
		assert!(matches!(
			DraftsRecord::from_bytes(&over.to_bytes()),
			Err(LogError::Drafts(_))
		));
	}
}
