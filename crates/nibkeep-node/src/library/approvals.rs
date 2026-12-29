//! Plugins' approvals: a person approves a plugin's package in an app, and the approval, an
//! ordinary entity of the personal space, pins that package by its hash. The package is a blob
//! of the space, so both reach the person's other devices as any entity and blob do. The app
//! that runs plugins enforces approvals; no replica's rule checks them
//! ([technical design: plugins]).
//!
//! An approval runs on the device that made it. On the person's other devices it runs only in
//! an app that the person let receive plugins there, a setting that the app keeps outside the
//! library: a device's record could hold it, but any device of the person's may write that
//! record, so an infected one could opt the others in. An approval counts as this device's
//! only if this replica's own key signed every value it holds now, which no other device can
//! sign.
//!
//! [technical design: plugins]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#171-plugins

use std::io::Cursor;

use nibkeep_base::{EntityId, Hash, SpaceId};
use nibkeep_crypto::VerifyingKey;
use nibkeep_crypto::rand_core::CryptoRng;
use nibkeep_model::{FieldName, Name, Value, fields};
use nibkeep_std::{APP, AUTHOR_KEY, GRANTED_SPACE, PACKAGE, PLUGIN_APPROVAL, PLUGIN_ID, VERSION};

use super::Library;
use super::entities::{Dating, Edit, NewValue, with_type};
use crate::NodeError;
use crate::plugins::{MAX_PACKAGE, Package, PackageError};

/// The fields of an approval, all of which this replica must have written for the approval
/// to count as this device's.
const FIELDS: [FieldName; 7] = [
	fields::NAME,
	APP,
	PLUGIN_ID,
	AUTHOR_KEY,
	VERSION,
	PACKAGE,
	GRANTED_SPACE,
];

/// A person's approval of a plugin in an app, as the personal space holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginApproval {
	/// The approval's entity.
	pub entity: EntityId,
	/// The ID of the app that the plugin is for.
	pub app: String,
	/// The plugin's ID among its author's plugins.
	pub plugin: String,
	/// The key of the plugin's author.
	pub author: VerifyingKey,
	/// The plugin's name.
	pub name: String,
	/// The plugin's version, as its author names it.
	pub version: String,
	/// The hash of the package it pins.
	pub package: Hash,
	/// The spaces the plugin is granted.
	pub spaces: Vec<SpaceId>,
	/// Whether this replica wrote every value the approval holds now: the plugin runs here
	/// whether or not the app receives plugins.
	pub here: bool,
	/// Whether an AI agent wrote a value it holds now: such an approval never runs.
	pub by_ai_agent: bool,
}

impl PluginApproval {
	/// Whether the approval is of `package`'s plugin: the same app, author and ID.
	#[must_use]
	pub fn is_of(&self, package: &Package) -> bool {
		self.app == package.manifest.app
			&& self.plugin == package.manifest.id
			&& self.author == package.author
	}
}

impl Library {
	/// The approvals of plugins that the personal space holds, for the app `app` or for every
	/// app, ordered by app and name. An approval that is revoked or was ever deleted, or whose
	/// values do not read as one, as when two devices wrote a field apart, is left out, and so is
	/// one that a purge stated again, whose signature no longer tells who approved.
	///
	/// # Errors
	///
	/// Returns an error if the personal space cannot be read.
	pub fn plugin_approvals(&self, app: Option<&str>) -> Result<Vec<PluginApproval>, NodeError> {
		let personal = self.info.personal;
		let open = self.space(personal)?;
		let state = open.stored.log().state();
		let own = self.replica.signing.id();
		let mut approvals = Vec::new();
		for entity in with_type(&open.stored, &PLUGIN_APPROVAL)? {
			// An approval once deleted stays revoked, even brought back, as any device of the
			// person's may bring back what was deleted, and the history alone shows that it was.
			if state.is_deleted(entity)? || self.was_deleted(personal, entity)? {
				continue;
			}
			let mut here = true;
			let mut by_ai_agent = false;
			let mut is_restated = false;
			let mut values: Vec<Vec<Value>> = Vec::with_capacity(FIELDS.len());
			for field in &FIELDS {
				let current = state.current(entity, field)?;
				for statement in &current {
					let signer = open.stored.log().author_of(statement.id)?;
					here &= signer == Some(own);
					is_restated |= self.is_restated(personal, statement.id)?;
					by_ai_agent |= self
						.author_of(personal, statement.id)?
						.is_some_and(|author| author.ai_agent.is_some());
				}
				values.push(
					current
						.into_iter()
						.map(|statement| statement.value.clone())
						.collect(),
				);
			}
			if is_restated {
				continue;
			}
			let one_text = |values: &[Value]| match values {
				[Value::Text(text)] => Some(text.clone()),
				_ => None,
			};
			let name = match values[0].as_slice() {
				[Value::Name(name)] => Some(name.full().to_owned()),
				_ => None,
			};
			let package = match values[5].as_slice() {
				[Value::Blob { hash, .. }] => Some(*hash),
				_ => None,
			};
			let author = one_text(&values[3]).and_then(|text| VerifyingKey::from_text(&text));
			let spaces: Option<Vec<SpaceId>> = values[6]
				.iter()
				.map(|value| match value {
					Value::Text(text) => text.parse().ok(),
					_ => None,
				})
				.collect();
			let (
				Some(name),
				Some(found_app),
				Some(plugin),
				Some(author),
				Some(version),
				Some(package),
				Some(mut spaces),
			) = (
				name,
				one_text(&values[1]),
				one_text(&values[2]),
				author,
				one_text(&values[4]),
				package,
				spaces,
			)
			else {
				continue;
			};
			if app.is_some_and(|app| app != found_app) {
				continue;
			}
			spaces.sort_unstable();
			approvals.push(PluginApproval {
				entity,
				app: found_app,
				plugin,
				author,
				name,
				version,
				package,
				spaces,
				here,
				by_ai_agent,
			});
		}
		approvals.sort_by(|a, b| {
			(a.app.as_str(), a.name.to_lowercase(), a.entity).cmp(&(
				b.app.as_str(),
				b.name.to_lowercase(),
				b.entity,
			))
		});
		Ok(approvals)
	}

	/// Whether an entity of a space was ever deleted, as its history shows.
	fn was_deleted(&self, space: SpaceId, entity: EntityId) -> Result<bool, NodeError> {
		Ok(self
			.history(space, entity, Some(&fields::DELETED))?
			.is_some_and(|history| history.fields.iter().any(|field| !field.values.is_empty())))
	}

	/// The approval of `package`'s plugin, if the person approved it: the same app, author and
	/// ID, whichever package it pins.
	///
	/// # Errors
	///
	/// Returns an error if the personal space cannot be read.
	pub fn plugin_approval_of(
		&self,
		package: &Package,
	) -> Result<Option<PluginApproval>, NodeError> {
		Ok(self
			.plugin_approvals(Some(&package.manifest.app))?
			.into_iter()
			.find(|approval| approval.is_of(package)))
	}

	/// Approves a plugin's package, given as its bytes, granting it what its manifest asks for
	/// in `spaces`: keeps the package as a blob of the personal space, and records the
	/// approval there, or, if the plugin was approved before, pins this package in its
	/// approval instead. The approval holds only what this replica writes, so it runs here.
	///
	/// Whether to ask the person again is the caller's: an update that asks for more than the
	/// package approved before ([`crate::plugins::Capabilities::within`]) needs their yes.
	///
	/// # Errors
	///
	/// Returns [`NodeError::Plugin`] if the package is refused, [`NodeError::AiAgentMayNot`]
	/// on an AI agent's replica, [`NodeError::NoSpace`] if a space is not the library's, and
	/// another error if the change cannot be saved.
	pub fn approve_plugin(
		&mut self,
		package: &[u8],
		spaces: &[SpaceId],
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<PluginApproval, NodeError> {
		self.check_not_ai_agent("approve plugins")?;
		let personal = self.info.personal;
		self.check_not_revoked(personal)?;
		let read = Package::read(package).map_err(NodeError::Plugin)?;
		for &space in spaces {
			self.space(space)?;
		}
		let previous = self.plugin_approval_of(&read)?;
		self.install_standard(personal, &[PLUGIN_APPROVAL], wall_millis, rng)?;
		let hash = self.import_blob(personal, Cursor::new(package), wall_millis, rng)?;
		debug_assert_eq!(hash, read.hash, "a blob's hash is its content's");
		let length = u64::try_from(package.len()).unwrap_or(u64::MAX);
		let manifest = &read.manifest;
		let mut spaces = spaces.to_vec();
		spaces.sort_unstable();
		spaces.dedup();
		let values = [
			(
				fields::NAME,
				vec![Value::Name(Name::new(manifest.name.clone()))],
			),
			(APP, vec![Value::Text(manifest.app.clone())]),
			(PLUGIN_ID, vec![Value::Text(manifest.id.clone())]),
			(AUTHOR_KEY, vec![Value::Text(read.author.to_text())]),
			(VERSION, vec![Value::Text(manifest.version.clone())]),
			(PACKAGE, vec![Value::content_of(read.hash, length)]),
			(
				GRANTED_SPACE,
				spaces
					.iter()
					.map(|space| Value::Text(space.to_string()))
					.collect(),
			),
		];
		let entity = if let Some(previous) = previous {
			// Every value written anew, also one that holds what it held, so that the
			// approval holds only what this replica wrote, whichever device approved the
			// plugin first.
			let state = self.space(personal)?.stored.log().state();
			let mut edits = Vec::with_capacity(values.len());
			for (field, values) in values {
				let statements: Vec<_> = state
					.current(previous.entity, &field)?
					.iter()
					.map(|statement| statement.id)
					.collect();
				edits.push(if statements.is_empty() {
					Edit::Set(field, values)
				} else {
					Edit::Settle {
						field,
						statements,
						values,
					}
				});
			}
			let dating = Dating::today(wall_millis, 0).ok_or(NodeError::Clock)?;
			self.edit_entity(personal, previous.entity, edits, &dating, wall_millis, rng)?;
			previous.entity
		} else {
			let values = values
				.into_iter()
				.flat_map(|(field, values)| {
					values
						.into_iter()
						.map(move |value| NewValue::new(field.clone(), value))
				})
				.collect();
			let (entity, operations) =
				self.new_entity(personal, &[PLUGIN_APPROVAL], values, rng)?;
			self.commit(personal, operations, wall_millis, rng)?;
			entity
		};
		self.plugin_approvals(None)?
			.into_iter()
			.find(|approval| approval.entity == entity)
			.ok_or_else(|| NodeError::NoEntity(entity.to_string()))
	}

	/// Revokes a plugin's approval: takes the package away from it, and deletes it, so that
	/// the plugin runs on no device of the person's. Its history keeps it.
	///
	/// # Errors
	///
	/// Returns [`NodeError::AiAgentMayNot`] on an AI agent's replica,
	/// [`NodeError::NoEntity`] if the entity is no approval, and another error if the change
	/// cannot be saved.
	pub fn revoke_plugin(
		&mut self,
		approval: EntityId,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<(), NodeError> {
		self.check_not_ai_agent("revoke plugins")?;
		let personal = self.info.personal;
		{
			let state = self.space(personal)?.stored.log().state();
			let entity = state.canonical(approval)?;
			if !state.types(entity)?.contains(&PLUGIN_APPROVAL) {
				return Err(NodeError::NoEntity(approval.to_string()));
			}
		}
		// Without its package, an approval that another device brings back runs nowhere.
		let edits = vec![Edit::Set(PACKAGE, Vec::new()), Edit::Delete];
		let dating = Dating::today(wall_millis, 0).ok_or(NodeError::Clock)?;
		self.edit_entity(personal, approval, edits, &dating, wall_millis, rng)
	}

	/// The package that an approval pins, read and checked, if this replica holds it: `None`
	/// until its blob arrives.
	///
	/// # Errors
	///
	/// Returns [`NodeError::Plugin`] if what the blob holds is not the approval's plugin, and
	/// another error if the personal space cannot be read.
	pub fn plugin_package(&self, approval: &PluginApproval) -> Result<Option<Package>, NodeError> {
		let limit = u64::try_from(MAX_PACKAGE).unwrap_or(u64::MAX);
		let Some(bytes) = self.file_content(self.info.personal, &approval.package, limit)? else {
			return Ok(None);
		};
		let package = Package::read(&bytes).map_err(NodeError::Plugin)?;
		if package.hash != approval.package || !approval.is_of(&package) {
			return Err(NodeError::Plugin(PackageError::Shape(
				"the package is not the approval's plugin".to_owned(),
			)));
		}
		Ok(Some(package))
	}

	/// The plugins that the app `app` runs on this device, with their packages: those approved
	/// here, and, if the app receives plugins here, as the person set it in the app, those
	/// approved on their other devices. An approval that an AI agent wrote to, or whose package
	/// has not arrived or is not its plugin's, is left out.
	///
	/// # Errors
	///
	/// Returns an error if the personal space cannot be read.
	pub fn plugins_to_run(
		&self,
		app: &str,
		receives: bool,
	) -> Result<Vec<(PluginApproval, Package)>, NodeError> {
		let mut running = Vec::new();
		for approval in self.plugin_approvals(Some(app))? {
			if approval.by_ai_agent || !(approval.here || receives) {
				continue;
			}
			if let Ok(Some(package)) = self.plugin_package(&approval) {
				running.push((approval, package));
			}
		}
		Ok(running)
	}
}
