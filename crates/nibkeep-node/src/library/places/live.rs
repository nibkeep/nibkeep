//! Live places: folders of a space that this device keeps in step with it by itself, as a
//! program for a person's files does. A save on disk is recorded once the file rests, and what
//! other devices recorded is written as it arrives, with nobody asked
//! ([technical design: live places]).
//!
//! [technical design: live places]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#154-live-places

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use nibkeep_base::{EntityId, SpaceId};
use nibkeep_crypto::rand_core::CryptoRng;
use nibkeep_model::Value;
use nibkeep_std::{PLACE_COMMITS, PLACE_LIVE, PLACE_MODE};

use super::PLACE_TYPES;
use super::commit::replacing;
use crate::NodeError;
use crate::library::Library;

/// How a place keeps in step with its space ([specification: places]).
///
/// [specification: places]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/files.md#9-places
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PlaceMode {
	/// By itself: every save is recorded, and what arrives is written.
	Live,
	/// As the person says: a commit records, and a pull writes.
	#[default]
	Commits,
}

impl PlaceMode {
	/// The code that a place's record holds.
	#[must_use]
	pub const fn code(self) -> &'static str {
		match self {
			Self::Live => PLACE_LIVE,
			Self::Commits => PLACE_COMMITS,
		}
	}

	/// The mode that a code names: by commits, which writes nothing unasked, if it is one that
	/// this version does not know.
	#[must_use]
	pub fn of_code(code: &str) -> Self {
		if code == PLACE_LIVE {
			Self::Live
		} else {
			Self::Commits
		}
	}
}

impl Library {
	/// The live places of a space on this device: where each folder's is.
	///
	/// # Errors
	///
	/// Returns an error if the library does not hold the space, or its places cannot be read.
	pub fn live_places(&self, space: SpaceId) -> Result<BTreeMap<EntityId, PathBuf>, NodeError> {
		let places = self.places_here(space)?;
		Ok((places.into_iter())
			.filter(|(_, kept)| kept.mode == PlaceMode::Live)
			.map(|(folder, kept)| (folder, kept.directory))
			.collect())
	}

	/// Whether a folder of any space has a live place on this device, which the program that
	/// holds the sync role keeps in step, also where the library is on no other device.
	///
	/// # Errors
	///
	/// Returns an error if the places cannot be read.
	pub fn has_live_places(&self) -> Result<bool, NodeError> {
		for space in self.spaces() {
			if !self.live_places(space)?.is_empty() {
				return Ok(true);
			}
		}
		Ok(false)
	}

	/// How the place of a folder on this device keeps in step.
	///
	/// # Errors
	///
	/// Returns [`NodeError::NoPlaceHere`] if the folder has no place on this device, and an
	/// error if its places cannot be read.
	pub fn place_mode(&self, space: SpaceId, folder: EntityId) -> Result<PlaceMode, NodeError> {
		Ok(self.kept_at(space, folder)?.mode)
	}

	/// Sets how the place of a folder on this device keeps in step from now on. It says so in
	/// the place's record too, for the person's other devices to show; what counts is this
	/// replica's own word.
	///
	/// # Errors
	///
	/// Returns [`NodeError::NoPlaceHere`] if the folder has no place on this device,
	/// [`NodeError::PlaceUnsettled`] if one is to become live while conflicts in it wait for
	/// the person, as nobody is asked there, and an error if saving fails.
	pub fn set_place_mode(
		&mut self,
		space: SpaceId,
		folder: EntityId,
		mode: PlaceMode,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<(), NodeError> {
		self.check_not_revoked(space)?;
		let _locked = self.lock_places()?;
		let folder = self.space(space)?.stored.log().state().canonical(folder)?;
		let mut kept = self
			.places_here(space)?
			.remove(&folder)
			.ok_or_else(|| NodeError::NoPlaceHere(folder.to_string()))?;
		let index = self.index()?;
		if mode == PlaceMode::Live {
			let unsettled: Vec<String> = (index.conflicts(folder)?.into_iter())
				.filter(|(_, conflict)| !conflict.settled)
				.map(|(path, _)| path)
				.collect();
			if !unsettled.is_empty() {
				return Err(NodeError::PlaceUnsettled(unsettled));
			}
		}
		self.install_standard(space, &PLACE_TYPES, wall_millis, rng)?;
		if self.mode_said(space, kept.place)? != Some(mode) {
			let state = self.space(space)?.stored.log().state();
			let code = Value::Text(mode.code().to_owned());
			let operation = replacing(state, kept.place, PLACE_MODE, code, rng)?;
			self.commit(space, vec![operation], wall_millis, rng)?;
		}
		kept.mode = mode;
		index.keep_place(space, folder, &kept)
	}

	/// The mode that this replica stated in a place's record; `None` if it stated none, or
	/// another replica stated one since, which can have this one do nothing unasked.
	pub(super) fn mode_said(
		&self,
		space: SpaceId,
		place: EntityId,
	) -> Result<Option<PlaceMode>, NodeError> {
		let log = self.space(space)?.stored.log();
		let this_replica = self.replica.signing.id();
		let mut said = BTreeSet::new();
		for statement in log.state().current(place, &PLACE_MODE)? {
			if log.author_of(statement.id)? != Some(this_replica) {
				return Ok(None);
			}
			said.insert(statement.value.as_text().map(PlaceMode::of_code));
		}
		// It states one at a time.
		Ok(said.pop_first().flatten().filter(|_| said.is_empty()))
	}
}
