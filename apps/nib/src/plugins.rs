//! `nib plugin`: authors' keys and packages, and a person's approvals of plugins
//! (`docs/spec/plugins.md`). nib runs no plugin: the apps do, each those approved for it.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};

use clap::Subcommand;
use nibkeep_base::SpaceId;
use nibkeep_node::plugins::{AuthorKey, Capabilities, MAX_PACKAGE, Manifest, Package};
use nibkeep_node::{Library, NodeError, PluginApproval};
use serde_json::{Value, json};

use crate::environment::Environment;
use crate::output::print_json;
use crate::{CliError, absolute};

/// What `nib plugin` does.
#[derive(Debug, Subcommand)]
pub enum PluginCommand {
	/// Makes a key that signs your plugins' packages, in a file of its own.
	///
	/// The file holds the secret key, so keep it to yourself; nib plugin pack signs with it.
	/// People see a package's author as the ID of the key's public half, which this prints, and an
	/// update of a plugin installs only if the same key signed it.
	Key {
		/// The file to write, which must not exist yet.
		file: PathBuf,
	},
	/// Signs a plugin's component and manifest into a package, with your key.
	///
	/// The manifest is a JSON object: "id", the plugin's ID among yours, of lowercase letters,
	/// digits, - and .; "name"; "version"; "app", the ID of the app it is for;
	/// "extension-points", the app's names of those it uses; and "capabilities", what it asks
	/// for: "read" and "write", lists of types, "network", a list of hosts, "window", the
	/// app's names of parts of its window, "app", capabilities that only the app grants, and
	/// "background" and "secrets", true or false. What it leaves out it does not ask for.
	Pack {
		/// The plugin's WebAssembly component.
		component: PathBuf,
		/// The plugin's manifest, in JSON.
		#[arg(long, value_name = "FILE")]
		manifest: PathBuf,
		/// The file of your key, which nib plugin key made.
		#[arg(long, value_name = "FILE")]
		key: PathBuf,
		/// Another file of the plugin's, kept in the package at the path given, which is
		/// relative to the current folder. May be repeated.
		#[arg(long = "file", value_name = "PATH")]
		files: Vec<PathBuf>,
		/// The package to write, which must not exist yet.
		#[arg(long, short, value_name = "FILE")]
		output: PathBuf,
	},
	/// Approves a plugin's package, after showing what it may do.
	///
	/// The package names the app it is for. The approval and the package reach your other
	/// devices. The plugin runs on this device, in its app; on another device, only where the
	/// app receives plugins, as you set it in the app there. A plugin you approved before is
	/// updated to this package: if it asks for more than the package approved before, you
	/// are asked again.
	Install {
		/// The package, as nib plugin pack made it.
		package: PathBuf,
		/// A space whose entities the plugin may read and write, as it asks; the space nib
		/// works in, unless given. May be repeated.
		#[arg(long = "in", value_name = "SPACE")]
		spaces: Vec<String>,
		/// Approves what it asks for without asking, where nothing can ask.
		#[arg(long)]
		yes: bool,
	},
	/// Lists the plugins you approved, and whether each runs on this device.
	List {
		/// Only the plugins of this app, by its ID.
		#[arg(long, value_name = "APP")]
		app: Option<String>,
	},
	/// Revokes a plugin's approval, so that it runs on none of your devices.
	///
	/// Its history keeps the approval.
	Revoke {
		/// The plugin, by its name or ID, or its approval's ID, which nib plugin list shows.
		plugin: String,
		/// The app, by its ID, when plugins of several apps have that name.
		#[arg(long, value_name = "APP")]
		app: Option<String>,
	},
}

impl PluginCommand {
	/// Whether the command needs no library: an author's commands.
	pub(crate) fn needs_no_library(&self) -> bool {
		matches!(self, PluginCommand::Key { .. } | PluginCommand::Pack { .. })
	}
}

/// Runs an author's command, which needs no library.
pub(crate) fn authoring<E: Environment>(
	command: &PluginCommand,
	json: bool,
	environment: &mut E,
	output: &mut dyn Write,
) -> Result<(), CliError> {
	match command {
		PluginCommand::Key { file } => {
			key_command(&absolute(file, environment)?, json, environment, output)
		}
		PluginCommand::Pack {
			component,
			manifest,
			key,
			files,
			output: package,
		} => {
			let here = crate::current_dir(environment)?;
			let paths = Paths {
				component: &absolute(component, environment)?,
				manifest: &absolute(manifest, environment)?,
				key: &absolute(key, environment)?,
				package: &absolute(package, environment)?,
			};
			pack_command(&paths, (files, &here), json, output)
		}
		_ => unreachable!("only an author's commands need no library"),
	}
}

/// Runs a command on the person's approvals.
pub(crate) fn command<E: Environment>(
	library: &mut Library,
	command: &PluginCommand,
	json: bool,
	environment: &mut E,
	output: &mut dyn Write,
) -> Result<(), CliError> {
	match command {
		PluginCommand::Install {
			package,
			spaces,
			yes,
		} => {
			let package = absolute(package, environment)?;
			install_command(library, (&package, spaces, *yes), json, environment, output)
		}
		PluginCommand::List { app } => list_command(library, app.as_deref(), json, output),
		PluginCommand::Revoke { plugin, app } => {
			revoke_command(library, (plugin, app.as_deref()), json, environment, output)
		}
		PluginCommand::Key { .. } | PluginCommand::Pack { .. } => {
			authoring(command, json, environment, output)
		}
	}
}

fn key_command<E: Environment>(
	file: &Path,
	json: bool,
	environment: &mut E,
	output: &mut dyn Write,
) -> Result<(), CliError> {
	let key = AuthorKey::generate(environment.rng());
	let mut options = std::fs::OpenOptions::new();
	options.write(true).create_new(true);
	#[cfg(unix)]
	{
		use std::os::unix::fs::OpenOptionsExt;
		options.mode(0o600);
	}
	let mut written = match options.open(file) {
		Ok(written) => written,
		Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
			return Err(CliError::Exists(file.to_owned()));
		}
		Err(error) => return Err(error.into()),
	};
	written.write_all(key.to_file_text().as_bytes())?;
	written.sync_all()?;
	let author = key.verifying_key();
	if json {
		return print_json(
			&json!({ "file": file, "author": author.to_text(), "author_id": author.id().to_text() }),
			output,
		);
	}
	writeln!(output, "Made an author's key in {}.", file.display())?;
	writeln!(
		output,
		"The ID of its public half, which people see as the author of your packages: {}",
		author.id().to_text()
	)?;
	writeln!(
		output,
		"Keep the file to yourself: whoever has it can sign as you."
	)?;
	Ok(())
}

/// The files that `nib plugin pack` reads and writes.
struct Paths<'a> {
	component: &'a Path,
	manifest: &'a Path,
	key: &'a Path,
	package: &'a Path,
}

fn pack_command(
	paths: &Paths<'_>,
	(files, here): (&[PathBuf], &Path),
	json: bool,
	output: &mut dyn Write,
) -> Result<(), CliError> {
	let key_text = zeroize::Zeroizing::new(std::fs::read_to_string(paths.key)?);
	let key = AuthorKey::from_file_text(&key_text)
		.ok_or_else(|| CliError::PluginKey(paths.key.to_owned()))?;
	let manifest = read_manifest(&std::fs::read(paths.manifest)?)?;
	let component = std::fs::read(paths.component)?;
	let mut contents = BTreeMap::new();
	for file in files {
		let path = package_path(file).ok_or_else(|| CliError::PluginFilePath(file.clone()))?;
		contents.insert(path, std::fs::read(here.join(file))?);
	}
	let package = Package::sign(&manifest, &component, &contents, key.signing_key())
		.map_err(NodeError::Plugin)?;
	let read = Package::read(&package).map_err(NodeError::Plugin)?;
	let mut written = match std::fs::OpenOptions::new()
		.write(true)
		.create_new(true)
		.open(paths.package)
	{
		Ok(written) => written,
		Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
			return Err(CliError::Exists(paths.package.to_owned()));
		}
		Err(error) => return Err(error.into()),
	};
	written.write_all(&package)?;
	written.sync_all()?;
	if json {
		return print_json(
			&json!({
				"file": paths.package,
				"package": read.hash.to_string(),
				"plugin": manifest_json(&read),
			}),
			output,
		);
	}
	writeln!(
		output,
		"Signed {} {} into {}, the package {}.",
		manifest.name,
		manifest.version,
		paths.package.display(),
		read.hash
	)?;
	Ok(())
}

/// A file's path in a package: its path relative to the current folder, its names joined by
/// `/`, if it is one.
fn package_path(file: &Path) -> Option<String> {
	let mut names = Vec::new();
	for component in file.components() {
		match component {
			Component::Normal(name) => names.push(name.to_str()?.to_owned()),
			Component::CurDir => {}
			_ => return None,
		}
	}
	(!names.is_empty()).then(|| names.join("/"))
}

/// The manifest in a JSON object, as an author writes it: what it leaves out it does not
/// ask for, and its lists may come in any order.
fn read_manifest(json: &[u8]) -> Result<Manifest, CliError> {
	let wrong = |what: String| CliError::PluginManifest(what);
	let value: Value = serde_json::from_slice(json).map_err(|error| wrong(error.to_string()))?;
	let Value::Object(mut object) = value else {
		return Err(wrong("the manifest is not a JSON object".to_owned()));
	};
	let mut text = |key: &str| match object.remove(key) {
		Some(Value::String(text)) => Ok(text),
		_ => Err(wrong(format!("\"{key}\" is missing, or not text"))),
	};
	let id = text("id")?;
	let name = text("name")?;
	let version = text("version")?;
	let app = text("app")?;
	let list = |value: Option<Value>, key: &str| -> Result<Vec<String>, CliError> {
		let Some(value) = value else {
			return Ok(Vec::new());
		};
		let Value::Array(items) = value else {
			return Err(wrong(format!("\"{key}\" is not a list")));
		};
		let mut list = items
			.into_iter()
			.map(|item| match item {
				Value::String(text) => Ok(text),
				_ => Err(wrong(format!("\"{key}\" holds what is not text"))),
			})
			.collect::<Result<Vec<_>, _>>()?;
		list.sort();
		list.dedup();
		Ok(list)
	};
	let flag = |value: Option<Value>, key: &str| match value {
		None => Ok(false),
		Some(Value::Bool(flag)) => Ok(flag),
		Some(_) => Err(wrong(format!("\"{key}\" is not true or false"))),
	};
	let extension_points = list(object.remove("extension-points"), "extension-points")?;
	let mut asked = match object.remove("capabilities") {
		None => serde_json::Map::new(),
		Some(Value::Object(asked)) => asked,
		Some(_) => return Err(wrong("\"capabilities\" is not an object".to_owned())),
	};
	let capabilities = Capabilities {
		read: list(asked.remove("read"), "read")?,
		write: list(asked.remove("write"), "write")?,
		network: list(asked.remove("network"), "network")?,
		background: flag(asked.remove("background"), "background")?,
		window: list(asked.remove("window"), "window")?,
		secrets: flag(asked.remove("secrets"), "secrets")?,
		app: list(asked.remove("app"), "app")?,
	};
	if let Some(key) = object.keys().chain(asked.keys()).next() {
		return Err(wrong(format!("\"{key}\" is nothing a manifest says")));
	}
	Ok(Manifest {
		id,
		name,
		version,
		app,
		extension_points,
		capabilities,
	})
}

fn install_command<E: Environment>(
	library: &mut Library,
	(path, spaces, yes): (&Path, &[String], bool),
	json: bool,
	environment: &mut E,
	output: &mut dyn Write,
) -> Result<(), CliError> {
	let size = std::fs::metadata(path)?.len();
	if size > u64::try_from(MAX_PACKAGE).unwrap_or(u64::MAX) {
		return Err(NodeError::Plugin(nibkeep_node::plugins::PackageError::TooLarge).into());
	}
	let bytes = std::fs::read(path)?;
	let package = Package::read(&bytes).map_err(NodeError::Plugin)?;
	let mut granted: Vec<SpaceId> = if spaces.is_empty() {
		vec![library.default_space()]
	} else {
		spaces
			.iter()
			.map(|space| library.find_space(space))
			.collect::<Result<_, _>>()?
	};
	granted.sort_unstable();
	granted.dedup();
	let previous = library.plugin_approval_of(&package)?;
	let before = match &previous {
		Some(previous) => library.plugin_package(previous).ok().flatten(),
		None => None,
	};
	// A plugin approved before, whose package here asked for no less, is updated as asked;
	// anything else is the person's to approve.
	let asks_more = before.as_ref().is_none_or(|before| {
		!package
			.manifest
			.capabilities
			.within(&before.manifest.capabilities)
	});
	if !json {
		approval_screen(
			library,
			&package,
			&granted,
			(previous.as_ref(), before.as_ref()),
			output,
		)?;
	}
	let approved = if !asks_more || yes {
		true
	} else if json {
		false
	} else {
		environment
			.ask("Approve it? [y/N] ")?
			.is_some_and(|answer| matches!(answer.trim().to_lowercase().as_str(), "y" | "yes"))
	};
	let approval = if approved {
		let now = environment.now();
		Some(library.approve_plugin(&bytes, &granted, now, environment.rng())?)
	} else {
		None
	};
	if json {
		let mut shown = json!({
			"approved": approved,
			"update": previous.is_some(),
			"asks_more": asks_more,
			"package": package.hash.to_string(),
			"plugin": manifest_json(&package),
			"spaces": spaces_json(library, &granted)?,
		});
		if let Some(approval) = &approval {
			shown["approval"] = approval_json(library, approval)?;
		}
		print_json(&shown, output)?;
	} else if let Some(approval) = &approval {
		writeln!(
			output,
			"{} {} {} for {}; it runs on this device, and on your other devices where the app receives plugins.",
			if previous.is_some() {
				"Updated"
			} else {
				"Approved"
			},
			approval.name,
			approval.version,
			approval.app,
		)?;
	}
	if approved {
		Ok(())
	} else {
		Err(CliError::UnconfirmedPlugin)
	}
}

/// What a package asks for, as the person approves it.
fn approval_screen(
	library: &Library,
	package: &Package,
	granted: &[SpaceId],
	(previous, before): (Option<&PluginApproval>, Option<&Package>),
	output: &mut dyn Write,
) -> Result<(), CliError> {
	let manifest = &package.manifest;
	writeln!(
		output,
		"{} {}, a plugin for {}",
		manifest.name, manifest.version, manifest.app
	)?;
	writeln!(
		output,
		"  Its author's key: {}",
		package.author.id().to_text()
	)?;
	writeln!(output, "  The package: {}", package.hash)?;
	if let Some(previous) = previous {
		writeln!(
			output,
			"  It updates version {}, which you approved.",
			previous.version
		)?;
	}
	writeln!(
		output,
		"  It may do this, in the spaces {}:",
		space_names(library, granted)?.join(", ")
	)?;
	let earlier = before.map(|before| before.manifest.capabilities.describe());
	for line in manifest.capabilities.describe() {
		let new = earlier
			.as_ref()
			.is_some_and(|earlier| !earlier.contains(&line));
		writeln!(output, "    - {line}{}", if new { " (new)" } else { "" })?;
	}
	Ok(())
}

fn list_command(
	library: &Library,
	app: Option<&str>,
	json: bool,
	output: &mut dyn Write,
) -> Result<(), CliError> {
	let approvals = library.plugin_approvals(app)?;
	if json {
		let listed = approvals
			.iter()
			.map(|approval| approval_json(library, approval))
			.collect::<Result<Vec<_>, _>>()?;
		return print_json(&json!({ "plugins": listed }), output);
	}
	if approvals.is_empty() {
		writeln!(output, "You approved no plugins.")?;
		return Ok(());
	}
	for approval in &approvals {
		writeln!(
			output,
			"{} {}, for {} ({})",
			approval.name, approval.version, approval.app, approval.plugin
		)?;
		writeln!(
			output,
			"  Its author's key: {}",
			approval.author.id().to_text()
		)?;
		writeln!(output, "  The package: {}", approval.package)?;
		writeln!(output, "  Its approval: {}", approval.entity)?;
		writeln!(
			output,
			"  In the spaces: {}",
			space_names(library, &approval.spaces)?.join(", ")
		)?;
		writeln!(output, "  {}", runs(approval))?;
	}
	Ok(())
}

/// Where an approval runs, in words.
fn runs(approval: &PluginApproval) -> &'static str {
	if approval.by_ai_agent {
		"An AI agent wrote to the approval, so it runs nowhere."
	} else if approval.here {
		"Approved on this device, it runs here."
	} else {
		"Approved on another device, it runs here only where the app receives plugins."
	}
}

fn revoke_command<E: Environment>(
	library: &mut Library,
	(plugin, app): (&str, Option<&str>),
	json: bool,
	environment: &mut E,
	output: &mut dyn Write,
) -> Result<(), CliError> {
	let lowered = plugin.to_lowercase();
	let matching: Vec<PluginApproval> = library
		.plugin_approvals(app)?
		.into_iter()
		.filter(|approval| {
			approval.plugin == plugin
				|| approval.name.to_lowercase() == lowered
				|| approval.entity.to_string() == lowered
		})
		.collect();
	let approval = match matching.as_slice() {
		[] => return Err(CliError::NoSuchPlugin(plugin.to_owned())),
		[one] => one.clone(),
		several => {
			let which: Vec<String> = several
				.iter()
				.map(|approval| {
					format!(
						"{} for {}, by {} (its approval {})",
						approval.name,
						approval.app,
						approval.author.id().to_text(),
						approval.entity
					)
				})
				.collect();
			return Err(CliError::WhichPlugin {
				plugin: plugin.to_owned(),
				which: which.join("; "),
			});
		}
	};
	let now = environment.now();
	library.revoke_plugin(approval.entity, now, environment.rng())?;
	if json {
		return print_json(
			&json!({ "revoked": approval_json(library, &approval)? }),
			output,
		);
	}
	writeln!(
		output,
		"Revoked {} for {}: it runs on none of your devices. Its history keeps the approval.",
		approval.name, approval.app
	)?;
	Ok(())
}

fn space_names(library: &Library, spaces: &[SpaceId]) -> Result<Vec<String>, CliError> {
	if spaces.is_empty() {
		return Ok(vec!["none".to_owned()]);
	}
	spaces
		.iter()
		.map(|&space| {
			Ok(library
				.space_name(space)?
				.unwrap_or_else(|| "your personal space".to_owned()))
		})
		.collect()
}

fn spaces_json(library: &Library, spaces: &[SpaceId]) -> Result<Value, CliError> {
	let listed = spaces
		.iter()
		.map(|&space| Ok(json!({ "id": space.to_string(), "name": library.space_name(space)? })))
		.collect::<Result<Vec<_>, CliError>>()?;
	Ok(Value::Array(listed))
}

fn manifest_json(package: &Package) -> Value {
	let manifest = &package.manifest;
	let asked = &manifest.capabilities;
	json!({
		"id": manifest.id,
		"name": manifest.name,
		"version": manifest.version,
		"app": manifest.app,
		"author": package.author.to_text(),
		"author_id": package.author.id().to_text(),
		"extension_points": manifest.extension_points,
		"capabilities": {
			"read": asked.read,
			"write": asked.write,
			"network": asked.network,
			"background": asked.background,
			"window": asked.window,
			"secrets": asked.secrets,
			"app": asked.app,
		},
		"may": asked.describe(),
	})
}

fn approval_json(library: &Library, approval: &PluginApproval) -> Result<Value, CliError> {
	Ok(json!({
		"id": approval.entity.to_string(),
		"app": approval.app,
		"plugin": approval.plugin,
		"name": approval.name,
		"version": approval.version,
		"author": approval.author.to_text(),
		"author_id": approval.author.id().to_text(),
		"package": approval.package.to_string(),
		"spaces": spaces_json(library, &approval.spaces)?,
		"here": approval.here,
		"by_ai_agent": approval.by_ai_agent,
	}))
}
