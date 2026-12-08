//! Plugin packages: one file, which holds a plugin's manifest, its component and its files,
//! signed by its author. Its hash is its identity, which an approval pins
//! ([`crate::PluginApproval`]); the plugin host, in the crate `nibkeep-plugins`, runs the
//! component.
//!
//! A package is the canonical CBOR encoding of `[1, contents, author, signature]`:
//!
//! - `contents` is the map of `manifest`, `component` (the WebAssembly component's bytes)
//!   and `files` (a map from a path to the file's bytes);
//! - `author` is the author's verifying key, `[1, key]`;
//! - `signature` is the author's signature, for the purpose `nibkeep plugin package`, of the
//!   BLAKE3 digest of the canonical encoding of `contents`.
//!
//! What a package may say is closed: a key that this version does not know is refused, as its
//! host could neither show it to a person nor enforce it. Every list is sorted and has no
//! repeats, so that one manifest has one encoding. The rules are specified in
//! [Plugins](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/plugins.md).

use std::collections::BTreeMap;
use std::fmt;

use nibkeep_base::Hash;
use nibkeep_base::cbor::{self, FromCbor, Map, MapKey, ToCbor, Value};
use nibkeep_crypto::rand_core::CryptoRng;
use nibkeep_crypto::{Signature, SigningKey, VerifyingKey, Zeroizing};

/// The version of the package format.
const VERSION: u64 = 2;

/// The purpose for which an author signs a package.
const CONTEXT: &str = "nibkeep plugin package";

/// The most bytes a package may hold.
pub const MAX_PACKAGE: usize = 64 << 20;

/// The first line of an author's key file.
const KEY_FILE: &str = "nibkeep plugin author key 2";

/// What a WebAssembly component begins with: the magic bytes, and the version and layer of
/// the component model's binary format.
const COMPONENT: [u8; 8] = [0x00, 0x61, 0x73, 0x6d, 0x0d, 0x00, 0x01, 0x00];

/// What a plugin is and what it asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Manifest {
	/// The plugin's ID, among its author's plugins: lowercase letters, digits, `-` and `.`.
	pub id: String,
	/// The plugin's name, as a person sees it.
	pub name: String,
	/// The plugin's version, as its author names it.
	pub version: String,
	/// The ID of the app it is for, such as `org.example.notes`.
	pub app: String,
	/// The extension points of the app's that it uses, by the app's names.
	pub extension_points: Vec<String>,
	/// What it asks to be allowed.
	pub capabilities: Capabilities,
}

/// What a plugin asks to be allowed, or what a person granted it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Capabilities {
	/// The types whose entities it reads, such as `std.book`.
	pub read: Vec<String>,
	/// The types whose entities it writes.
	pub write: Vec<String>,
	/// The network hosts it reaches, by name.
	pub network: Vec<String>,
	/// Whether it runs while the app is not open.
	pub background: bool,
	/// The parts of the app's window it adds to, by the app's names.
	pub window: Vec<String>,
	/// Whether it reads and writes the secret fields it is given.
	pub secrets: bool,
	/// Capabilities that only its app grants, by the app's names.
	pub app: Vec<String>,
}

impl Capabilities {
	/// Whether these capabilities ask for nothing beyond `granted`.
	#[must_use]
	pub fn within(&self, granted: &Capabilities) -> bool {
		let subset =
			|asked: &[String], granted: &[String]| asked.iter().all(|one| granted.contains(one));
		subset(&self.read, &granted.read)
			&& subset(&self.write, &granted.write)
			&& subset(&self.network, &granted.network)
			&& (!self.background || granted.background)
			&& subset(&self.window, &granted.window)
			&& (!self.secrets || granted.secrets)
			&& subset(&self.app, &granted.app)
	}

	/// What each capability lets a plugin do, a line each, in plain words.
	#[must_use]
	pub fn describe(&self) -> Vec<String> {
		let mut lines = Vec::new();
		for kind in &self.read {
			lines.push(format!("reads entities of the type {kind}"));
		}
		for kind in &self.write {
			lines.push(format!(
				"writes entities of the type {kind}, and may delete them; their history keeps every version"
			));
		}
		for host in &self.network {
			lines.push(format!("reaches {host} over the network"));
		}
		if self.background {
			lines.push("runs while the app is not open".to_owned());
		}
		for part in &self.window {
			lines.push(format!("adds to the app's window: {part}"));
		}
		if self.secrets {
			lines.push("reads and writes every secret it is given".to_owned());
		}
		for capability in &self.app {
			lines.push(format!("as its app grants: {capability}"));
		}
		if lines.is_empty() {
			lines.push("nothing beyond what every plugin may do".to_owned());
		}
		lines
	}
}

/// A package, read and checked.
#[derive(Clone)]
pub struct Package {
	/// What the plugin is and asks for.
	pub manifest: Manifest,
	/// The plugin's WebAssembly component.
	pub component: Vec<u8>,
	/// The plugin's other files, by path.
	pub files: BTreeMap<String, Vec<u8>>,
	/// The key of the author who signed it.
	pub author: VerifyingKey,
	/// The package's hash, its identity.
	pub hash: Hash,
}

impl fmt::Debug for Package {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Package")
			.field("manifest", &self.manifest)
			.field("author", &self.author)
			.field("hash", &self.hash)
			.finish_non_exhaustive()
	}
}

/// Why a package was refused.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum PackageError {
	/// It is larger than [`MAX_PACKAGE`].
	#[error("the package is larger than {} MiB", MAX_PACKAGE >> 20)]
	TooLarge,
	/// It is not a package of a version this host reads.
	#[error("not a plugin package of a version this program reads")]
	Version,
	/// Its encoding or its shape is not a package's.
	#[error("not a plugin package: {0}")]
	Shape(String),
	/// What it holds as its component is not a WebAssembly component.
	#[error("the package's component is not a WebAssembly component")]
	Component,
	/// A field holds what it may not.
	#[error("the package's {field} is not valid: {reason}")]
	Invalid {
		/// The field, such as `manifest.id`.
		field: String,
		/// What is wrong with it.
		reason: &'static str,
	},
	/// Its signature is not its author's.
	#[error("the package's signature is not its author's")]
	Signature,
}

impl Package {
	/// Signs a package of `manifest`, `component` and `files` with `key`, and gives back its
	/// bytes.
	///
	/// # Errors
	///
	/// Fails if the manifest or a file's path is not valid, or the package would be larger
	/// than [`MAX_PACKAGE`].
	pub fn sign(
		manifest: &Manifest,
		component: &[u8],
		files: &BTreeMap<String, Vec<u8>>,
		key: &SigningKey,
	) -> Result<Vec<u8>, PackageError> {
		check_manifest(manifest)?;
		check_component(component)?;
		for path in files.keys() {
			check_path(path)?;
		}
		let contents = contents(manifest, component, files);
		let digest = Hash::of(&cbor::encode(&contents));
		let signature = key.sign(CONTEXT, digest.digest());
		let package = Value::Array(vec![
			VERSION.to_cbor(),
			contents,
			key.verifying_key().to_cbor(),
			signature.to_cbor(),
		]);
		let bytes = cbor::encode(&package);
		if bytes.len() > MAX_PACKAGE {
			return Err(PackageError::TooLarge);
		}
		Ok(bytes)
	}

	/// Reads a package, and checks its manifest, its paths and its author's signature.
	///
	/// # Errors
	///
	/// Fails with what is wrong with it: its size, version, shape, a field, or its signature.
	pub fn read(bytes: &[u8]) -> Result<Package, PackageError> {
		if bytes.len() > MAX_PACKAGE {
			return Err(PackageError::TooLarge);
		}
		let shape = |error: cbor::Error| PackageError::Shape(error.to_string());
		let value = cbor::decode(bytes).map_err(|error| shape(error.into()))?;
		let Value::Array(items) = value else {
			return Err(PackageError::Shape("expected an array".to_owned()));
		};
		let [version, contents, author, signature] = <[Value; 4]>::try_from(items)
			.map_err(|_| PackageError::Shape("expected an array of four".to_owned()))?;
		if u64::from_cbor(&version).ok() != Some(VERSION) {
			return Err(PackageError::Version);
		}
		let author = VerifyingKey::from_cbor(&author).map_err(shape)?;
		let signature = Signature::from_cbor(&signature).map_err(shape)?;
		let digest = Hash::of(&cbor::encode(&contents));
		author
			.verify(CONTEXT, digest.digest(), &signature)
			.map_err(|_| PackageError::Signature)?;
		let mut contents = Fields::new(contents, "contents")?;
		let manifest = read_manifest(contents.take("manifest")?)?;
		let component = bytes_of(contents.take("component")?, "component")?;
		check_component(&component)?;
		let mut files = BTreeMap::new();
		for (path, file) in map_of(contents.take("files")?, "files")? {
			let MapKey::Text(path) = path else {
				return Err(PackageError::Shape("expected a path".to_owned()));
			};
			check_path(&path)?;
			files.insert(path, bytes_of(file, "files")?);
		}
		contents.done()?;
		Ok(Package {
			manifest,
			component,
			files,
			author,
			hash: Hash::of(bytes),
		})
	}
}

/// The map of a package's contents.
fn contents(manifest: &Manifest, component: &[u8], files: &BTreeMap<String, Vec<u8>>) -> Value {
	let texts =
		|list: &[String]| Value::Array(list.iter().map(|one| Value::from(one.as_str())).collect());
	let capabilities = &manifest.capabilities;
	let mut granted = Map::new();
	granted.insert("read", texts(&capabilities.read));
	granted.insert("write", texts(&capabilities.write));
	granted.insert("network", texts(&capabilities.network));
	granted.insert("background", capabilities.background);
	granted.insert("window", texts(&capabilities.window));
	granted.insert("secrets", capabilities.secrets);
	granted.insert("app", texts(&capabilities.app));
	let mut fields = Map::new();
	fields.insert("id", manifest.id.as_str());
	fields.insert("name", manifest.name.as_str());
	fields.insert("version", manifest.version.as_str());
	fields.insert("app", manifest.app.as_str());
	fields.insert("extension-points", texts(&manifest.extension_points));
	fields.insert("capabilities", granted);
	let mut file_map = Map::new();
	for (path, bytes) in files {
		file_map.insert(path.as_str(), Value::Bytes(bytes.clone()));
	}
	let mut contents = Map::new();
	contents.insert("manifest", fields);
	contents.insert("component", Value::Bytes(component.to_vec()));
	contents.insert("files", file_map);
	Value::Map(contents)
}

/// The fields of a map, taken one by one; [`Fields::done`] refuses any left over.
struct Fields {
	map: Map,
	what: &'static str,
}

impl Fields {
	fn new(value: Value, what: &'static str) -> Result<Fields, PackageError> {
		Ok(Fields {
			map: map_of(value, what)?,
			what,
		})
	}

	fn take(&mut self, key: &str) -> Result<Value, PackageError> {
		self.map
			.remove(&MapKey::from(key))
			.ok_or_else(|| PackageError::Shape(format!("{} has no {key}", self.what)))
	}

	fn done(self) -> Result<(), PackageError> {
		match self.map.iter().next() {
			None => Ok(()),
			Some((key, _)) => Err(PackageError::Shape(format!(
				"{} has {key:?}, which this program does not know",
				self.what
			))),
		}
	}
}

fn map_of(value: Value, what: &str) -> Result<Map, PackageError> {
	match value {
		Value::Map(map) => Ok(map),
		_ => Err(PackageError::Shape(format!("{what} is not a map"))),
	}
}

fn bytes_of(value: Value, what: &str) -> Result<Vec<u8>, PackageError> {
	match value {
		Value::Bytes(bytes) => Ok(bytes),
		_ => Err(PackageError::Shape(format!("{what} is not bytes"))),
	}
}

fn text_of(value: Value, field: &str) -> Result<String, PackageError> {
	match value {
		Value::Text(text) => Ok(text),
		_ => Err(PackageError::Shape(format!("{field} is not text"))),
	}
}

fn bool_of(value: &Value, field: &str) -> Result<bool, PackageError> {
	bool::from_cbor(value).map_err(|_| PackageError::Shape(format!("{field} is not true or false")))
}

fn texts_of(value: Value, field: &str) -> Result<Vec<String>, PackageError> {
	let Value::Array(items) = value else {
		return Err(PackageError::Shape(format!("{field} is not a list")));
	};
	items.into_iter().map(|item| text_of(item, field)).collect()
}

fn read_manifest(value: Value) -> Result<Manifest, PackageError> {
	let mut fields = Fields::new(value, "the manifest")?;
	let id = text_of(fields.take("id")?, "manifest.id")?;
	let name = text_of(fields.take("name")?, "manifest.name")?;
	let version = text_of(fields.take("version")?, "manifest.version")?;
	let app = text_of(fields.take("app")?, "manifest.app")?;
	let extension_points = texts_of(
		fields.take("extension-points")?,
		"manifest.extension-points",
	)?;
	let mut asked = Fields::new(fields.take("capabilities")?, "the manifest's capabilities")?;
	let capabilities = Capabilities {
		read: texts_of(asked.take("read")?, "capabilities.read")?,
		write: texts_of(asked.take("write")?, "capabilities.write")?,
		network: texts_of(asked.take("network")?, "capabilities.network")?,
		background: bool_of(&asked.take("background")?, "capabilities.background")?,
		window: texts_of(asked.take("window")?, "capabilities.window")?,
		secrets: bool_of(&asked.take("secrets")?, "capabilities.secrets")?,
		app: texts_of(asked.take("app")?, "capabilities.app")?,
	};
	asked.done()?;
	fields.done()?;
	let manifest = Manifest {
		id,
		name,
		version,
		app,
		extension_points,
		capabilities,
	};
	check_manifest(&manifest)?;
	Ok(manifest)
}

fn invalid(field: &str, reason: &'static str) -> PackageError {
	PackageError::Invalid {
		field: field.to_owned(),
		reason,
	}
}

/// A name of letters, digits and the punctuation `allowed`, 1 to `max` characters long,
/// beginning with a letter or a digit.
fn check_name(
	field: &str,
	name: &str,
	max: usize,
	allowed: &str,
	lowercase: bool,
) -> Result<(), PackageError> {
	if name.is_empty() || name.len() > max {
		return Err(invalid(field, "it is empty or too long"));
	}
	let good = |c: char| {
		(c.is_ascii_lowercase() || c.is_ascii_digit() || (!lowercase && c.is_ascii_uppercase()))
			|| allowed.contains(c)
	};
	if !name.chars().all(good) || !name.starts_with(|c: char| c.is_ascii_alphanumeric()) {
		return Err(invalid(
			field,
			"it holds a character it may not, or begins with one",
		));
	}
	Ok(())
}

/// Text a person reads: 1 to `max` characters, none of them control characters.
fn check_text(field: &str, text: &str, max: usize) -> Result<(), PackageError> {
	if text.trim().is_empty() || text.chars().count() > max {
		return Err(invalid(field, "it is empty or too long"));
	}
	if text.chars().any(char::is_control) {
		return Err(invalid(field, "it holds a control character"));
	}
	Ok(())
}

/// A list of names, sorted and with no repeats, each checked as [`check_name`] does.
fn check_list(field: &str, list: &[String], allowed: &str) -> Result<(), PackageError> {
	if !list.windows(2).all(|pair| pair[0] < pair[1]) {
		return Err(invalid(field, "it is not sorted, or repeats a name"));
	}
	list.iter()
		.try_for_each(|name| check_name(field, name, 255, allowed, true))
}

fn check_manifest(manifest: &Manifest) -> Result<(), PackageError> {
	check_name("manifest.id", &manifest.id, 64, "-.", true)?;
	check_text("manifest.name", &manifest.name, 100)?;
	check_text("manifest.version", &manifest.version, 64)?;
	check_name("manifest.app", &manifest.app, 255, "-._", false)?;
	check_list(
		"manifest.extension-points",
		&manifest.extension_points,
		"-.:",
	)?;
	let capabilities = &manifest.capabilities;
	check_list("capabilities.read", &capabilities.read, "-._")?;
	check_list("capabilities.write", &capabilities.write, "-._")?;
	check_list("capabilities.network", &capabilities.network, "-.")?;
	check_list("capabilities.window", &capabilities.window, "-.:")?;
	check_list("capabilities.app", &capabilities.app, "-.:")?;
	Ok(())
}

/// Whether `component` begins as a WebAssembly component does; the host checks the rest as
/// it compiles it.
fn check_component(component: &[u8]) -> Result<(), PackageError> {
	if component.starts_with(&COMPONENT) {
		Ok(())
	} else {
		Err(PackageError::Component)
	}
}

/// A path of a package's file: names joined by `/`, none empty, `.` or `..`.
fn check_path(path: &str) -> Result<(), PackageError> {
	let fine = !path.is_empty()
		&& path.len() <= 1024
		&& path.split('/').all(|name| {
			!name.is_empty()
				&& name != "."
				&& name != ".."
				&& !name.contains(['\\', ':'])
				&& !name.chars().any(char::is_control)
		});
	if fine {
		Ok(())
	} else {
		Err(invalid(
			"files",
			"a path is empty, absolute, or leaves the package",
		))
	}
}

/// An author's key, which signs their packages.
pub struct AuthorKey(SigningKey);

impl AuthorKey {
	/// A new key.
	#[must_use]
	pub fn generate(rng: &mut impl CryptoRng) -> AuthorKey {
		AuthorKey(SigningKey::generate(rng))
	}

	/// The key that checks this key's packages, which a person sees as the author.
	#[must_use]
	pub fn verifying_key(&self) -> VerifyingKey {
		self.0.verifying_key()
	}

	/// The key, to sign a package with.
	#[must_use]
	pub fn signing_key(&self) -> &SigningKey {
		&self.0
	}

	/// The text of the key's file: a first line that names it, and the secret key in
	/// base64url without padding.
	#[must_use]
	pub fn to_file_text(&self) -> Zeroizing<String> {
		let secret = <base64ct::Base64UrlUnpadded as base64ct::Encoding>::encode_string(
			self.0.expose_bytes(),
		);
		Zeroizing::new(format!("{KEY_FILE}\n{secret}\n"))
	}

	/// The key in the text of its file, or `None` if the text is not one.
	#[must_use]
	pub fn from_file_text(text: &str) -> Option<AuthorKey> {
		let mut lines = text.lines();
		if lines.next()? != KEY_FILE {
			return None;
		}
		let secret = Zeroizing::new(
			<base64ct::Base64UrlUnpadded as base64ct::Encoding>::decode_vec(lines.next()?.trim())
				.ok()?,
		);
		if lines.any(|line| !line.trim().is_empty()) {
			return None;
		}
		let secret: &[u8; 32] = secret.as_slice().try_into().ok()?;
		Some(AuthorKey(SigningKey::from_bytes(secret)))
	}
}

impl fmt::Debug for AuthorKey {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_tuple("AuthorKey")
			.field(&self.verifying_key())
			.finish()
	}
}
