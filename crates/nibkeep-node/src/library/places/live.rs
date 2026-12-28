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
use nibkeep_std::{PLACE_COMMITS, PLACE_LIVE, PLACE_MODE, PLACE_ON_DEMAND};

use super::PLACE_TYPES;
use super::commit::{deleting, replacing};
use super::on_demand;
use crate::NodeError;
use crate::library::Library;

/// How a place keeps in step with its space ([specification: places]).
///
/// [specification: places]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/files.md#9-places
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PlaceMode {
	/// By itself: every save is recorded, and what arrives is written.
	Live,
	/// As a live one, with files that take no space on the disk until a program opens them, in
	/// a folder that an app registered with the system for that.
	OnDemand,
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
			Self::OnDemand => PLACE_ON_DEMAND,
			Self::Commits => PLACE_COMMITS,
		}
	}

	/// The mode that a code names: by commits, which writes nothing unasked, if it is one that
	/// this version does not know.
	#[must_use]
	pub fn of_code(code: &str) -> Self {
		match code {
			PLACE_LIVE => Self::Live,
			PLACE_ON_DEMAND => Self::OnDemand,
			_ => Self::Commits,
		}
	}

	/// Whether the place keeps itself in step: it is live, on demand or not.
	#[must_use]
	pub const fn is_live(self) -> bool {
		matches!(self, Self::Live | Self::OnDemand)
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
			.filter(|(_, kept)| kept.mode.is_live())
			.map(|(folder, kept)| (folder, kept.directory))
			.collect())
	}

	/// The places of a space on this device, whether or not they are there now: where each
	/// folder's is, and how it keeps in step.
	///
	/// # Errors
	///
	/// Returns an error if the library does not hold the space, or its places cannot be read.
	pub fn places(
		&self,
		space: SpaceId,
	) -> Result<BTreeMap<EntityId, (PathBuf, PlaceMode)>, NodeError> {
		let places = self.places_here(space)?;
		Ok((places.into_iter())
			.map(|(folder, kept)| (folder, (kept.directory, kept.mode)))
			.collect())
	}

	/// Whether a folder of any space has a place on this device, live or by commits, which the
	/// program that holds the sync role looks after: it keeps what programs save there, also
	/// where the library is on no other device.
	///
	/// # Errors
	///
	/// Returns an error if the places cannot be read.
	pub fn has_places(&self) -> Result<bool, NodeError> {
		for space in self.spaces() {
			if !self.places(space)?.is_empty() {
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
	/// the person, as nobody is asked there, [`NodeError::NotOnDemand`] if files on demand are
	/// asked for or given up in a folder that no app has registered for them,
	/// [`NodeError::PlaceOnDemand`] if files in it have no content on the disk, and an error if
	/// saving fails.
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
		if mode != kept.mode && (mode == PlaceMode::OnDemand || kept.mode == PlaceMode::OnDemand) {
			// Where its folder is registered no more, the system took the files that were away.
			if !on_demand::is_possible_in(&kept.directory) {
				return Err(NodeError::NotOnDemand(kept.directory));
			}
			if mode != PlaceMode::OnDemand
				&& on_demand::holds_any_away(&kept.directory, &self.apart())
			{
				return Err(NodeError::PlaceOnDemand(kept.directory));
			}
		}
		if mode.is_live() {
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
		if mode != kept.mode {
			index.set_standing(folder, None)?;
		}
		kept.mode = mode;
		index.keep_place(space, folder, &kept)
	}

	/// Ends the place of a folder on this device, and returns where it was: its record goes,
	/// and from then on its files are the person's own, which nothing records or changes. So
	/// what happens to them deletes nothing in the space.
	///
	/// # Errors
	///
	/// Returns [`NodeError::NoPlaceHere`] if the folder has no place on this device, and an
	/// error if saving fails.
	pub fn end_place(
		&mut self,
		space: SpaceId,
		folder: EntityId,
		wall_millis: u64,
		rng: &mut impl CryptoRng,
	) -> Result<PathBuf, NodeError> {
		self.check_not_revoked(space)?;
		let _locked = self.lock_places()?;
		let folder = self.space(space)?.stored.log().state().canonical(folder)?;
		let kept = self
			.places_here(space)?
			.remove(&folder)
			.ok_or_else(|| NodeError::NoPlaceHere(folder.to_string()))?;
		self.commit(space, vec![deleting(kept.place, rng)], wall_millis, rng)?;
		self.index()?.forget_place(folder)?;
		Ok(kept.directory)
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
