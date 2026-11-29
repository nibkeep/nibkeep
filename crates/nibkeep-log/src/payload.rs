//! What a change holds: ordinary operations, sealed secret statements, and what it states
//! again of the changes it purges.

use std::collections::{BTreeMap, BTreeSet};

use nibkeep_base::cbor::{self, FromCbor, ToCbor, Value as Cbor};
use nibkeep_base::{SpaceId, StatementId};
use nibkeep_crypto::rand_core::CryptoRng;
use nibkeep_crypto::{Envelope, Key};
use nibkeep_model::{Operation, Statement};

use crate::ChangeId;
use crate::change::{read_by_statement, write_by_statement};
use crate::keys::associated_data;

/// The content of a change, which the change's header does not hold.
///
/// In CBOR, a payload is the array `[operations, sealed, restated]`, where `restated` is
/// an array of `[change, operations, sealed]`, in ascending order of the changes' IDs.
/// `docs/spec/log.md` describes the format.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Payload {
	/// The operations that everyone with the space key can read.
	pub operations: Vec<Operation>,
	/// Secret statements, by ID, each encrypted with its record key, with what it
	/// supersedes. What they supersede is also retracted in `operations`, so that every
	/// replica applies it.
	pub sealed: BTreeMap<StatementId, Envelope>,
	/// What the change states again of earlier changes, by the change each came from: the
	/// rest of the changes it purges.
	pub restated: BTreeMap<ChangeId, Restated>,
}

/// What a purge states again of one earlier change: its operations and sealed statements
/// but those purged, with their statement IDs. They count from the time of the change they
/// came from, and show from the purge on.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Restated {
	/// The operations.
	pub operations: Vec<Operation>,
	/// The secret statements, sealed as they were.
	pub sealed: BTreeMap<StatementId, Envelope>,
}

impl Restated {
	/// Whether it states nothing again.
	#[must_use]
	pub fn is_empty(&self) -> bool {
		self.operations.is_empty() && self.sealed.is_empty()
	}
}

impl Payload {
	/// Every operation of the payload, its own and those it states again.
	pub fn all_operations(&self) -> impl Iterator<Item = &Operation> {
		self.operations.iter().chain(
			self.restated
				.values()
				.flat_map(|restated| restated.operations.iter()),
		)
	}

	/// Every statement the payload seals, its own and those it states again.
	pub fn all_sealed(&self) -> impl Iterator<Item = (&StatementId, &Envelope)> {
		self.sealed.iter().chain(
			self.restated
				.values()
				.flat_map(|restated| restated.sealed.iter()),
		)
	}
}

impl From<Vec<Operation>> for Payload {
	fn from(operations: Vec<Operation>) -> Self {
		Self {
			operations,
			..Self::default()
		}
	}
}

/// A sealed statement, opened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Unsealed {
	/// The statement.
	pub(crate) statement: Statement,
	/// The statements it superseded, which only those who open it learn: `None` for one
	/// sealed alone, in the earlier form, which replaced what its change retracts.
	pub(crate) superseded: Option<BTreeSet<StatementId>>,
}

/// Encrypts a secret statement with its record key, with the statements it supersedes: the
/// array `[statement, superseded]`, where `superseded` is an array of statement IDs in
/// ascending order.
pub(crate) fn seal(
	space: SpaceId,
	statement: &Statement,
	superseded: &BTreeSet<StatementId>,
	record_key: &Key,
	rng: &mut impl CryptoRng,
) -> Envelope {
	let sealed = Cbor::Array(vec![
		statement.to_cbor(),
		Cbor::Array(superseded.iter().map(ToCbor::to_cbor).collect()),
	]);
	Envelope::seal(
		record_key,
		&cbor::to_vec(&sealed),
		&associated_data(space, &statement.id),
		rng,
	)
}

/// Decrypts a sealed statement with its record key: `[statement, superseded]`, or a
/// statement alone, as sealed before what it superseded was sealed with it. Returns `None`
/// if it does not open, has neither form, or is not the statement with this ID.
pub(crate) fn open_sealed(
	space: SpaceId,
	id: StatementId,
	envelope: &Envelope,
	record_key: &Key,
) -> Option<Unsealed> {
	let plaintext = envelope
		.open(record_key, &associated_data(space, &id))
		.ok()?;
	let sealed: Cbor = cbor::from_slice(&plaintext).ok()?;
	let unsealed = match &sealed {
		Cbor::Array(items) => match items.as_slice() {
			[statement, superseded] => Unsealed {
				statement: Statement::from_cbor(statement).ok()?,
				superseded: Some(read_ids(superseded)?),
			},
			_ => Unsealed {
				statement: Statement::from_cbor(&sealed).ok()?,
				superseded: None,
			},
		},
		_ => return None,
	};
	(unsealed.statement.id == id).then_some(unsealed)
}

/// Reads an array of statement IDs in strictly ascending order.
fn read_ids(value: &Cbor) -> Option<BTreeSet<StatementId>> {
	let ids = Vec::<StatementId>::from_cbor(value).ok()?;
	if ids.windows(2).any(|pair| pair[0] >= pair[1]) {
		return None;
	}
	Some(ids.into_iter().collect())
}

impl ToCbor for Payload {
	fn to_cbor(&self) -> Cbor {
		Cbor::Array(vec![
			Cbor::Array(self.operations.iter().map(ToCbor::to_cbor).collect()),
			write_by_statement(&self.sealed),
			Cbor::Array(
				self.restated
					.iter()
					.map(|(change, restated)| {
						Cbor::Array(vec![
							change.to_cbor(),
							Cbor::Array(restated.operations.iter().map(ToCbor::to_cbor).collect()),
							write_by_statement(&restated.sealed),
						])
					})
					.collect(),
			),
		])
	}
}

impl FromCbor for Payload {
	fn from_cbor(value: &Cbor) -> Result<Self, cbor::Error> {
		const EXPECTED: &str = "a payload: [operations, sealed, restated], with sealed statements and restated changes in ascending order of their IDs";
		let error = || cbor::Error::Expected(EXPECTED);
		let Cbor::Array(items) = value else {
			return Err(error());
		};
		let [operations, sealed, restated] = items.as_slice() else {
			return Err(error());
		};
		let Cbor::Array(restated) = restated else {
			return Err(error());
		};
		let mut restated_by_change: BTreeMap<ChangeId, Restated> = BTreeMap::new();
		for entry in restated {
			let Cbor::Array(entry) = entry else {
				return Err(error());
			};
			let [change, operations, sealed] = entry.as_slice() else {
				return Err(error());
			};
			let change = ChangeId::from_cbor(change)?;
			// Change IDs of one algorithm sort by their digests, as their bytes do.
			if restated_by_change
				.last_key_value()
				.is_some_and(|(&last, _)| last >= change)
			{
				return Err(error());
			}
			restated_by_change.insert(
				change,
				Restated {
					operations: Vec::from_cbor(operations)?,
					sealed: read_by_statement(sealed, EXPECTED)?,
				},
			);
		}
		Ok(Self {
			operations: Vec::from_cbor(operations)?,
			sealed: read_by_statement(sealed, EXPECTED)?,
			restated: restated_by_change,
		})
	}
}

#[cfg(test)]
mod tests {
	use nibkeep_model::Value;
	use nibkeep_testkit::TestRng;

	use super::*;

	fn statement(rng: &mut TestRng) -> Statement {
		Statement::new(
			rng.statement_id(),
			rng.entity_id(),
			"local.codes".parse().expect("a field name"),
			Value::Text("a code".to_owned()),
		)
	}

	/// A statement sealed with what it superseded opens to both, and only with its ID.
	#[test]
	fn a_sealed_statement_opens_with_what_it_superseded() {
		let mut rng = TestRng::new("sealed with what it superseded");
		let space = rng.space_id();
		let key = Key::generate(&mut rng);
		let statement = statement(&mut rng);
		let superseded: BTreeSet<StatementId> = [rng.statement_id(), rng.statement_id()]
			.into_iter()
			.collect();
		let envelope = seal(space, &statement, &superseded, &key, &mut rng);
		assert_eq!(
			open_sealed(space, statement.id, &envelope, &key),
			Some(Unsealed {
				statement: statement.clone(),
				superseded: Some(superseded),
			})
		);
		assert_eq!(
			open_sealed(space, rng.statement_id(), &envelope, &key),
			None
		);
		let none = seal(space, &statement, &BTreeSet::new(), &key, &mut rng);
		assert_eq!(
			open_sealed(space, statement.id, &none, &key).and_then(|unsealed| unsealed.superseded),
			Some(BTreeSet::new())
		);
	}

	/// A statement sealed alone, in the earlier form, opens with nothing said of what it
	/// superseded; one whose superseded statements are out of order does not open.
	#[test]
	fn a_statement_sealed_alone_or_out_of_order() {
		let mut rng = TestRng::new("sealed alone");
		let space = rng.space_id();
		let key = Key::generate(&mut rng);
		let statement = statement(&mut rng);
		let data = associated_data(space, &statement.id);
		let alone = Envelope::seal(&key, &cbor::to_vec(&statement), &data, &mut rng);
		assert_eq!(
			open_sealed(space, statement.id, &alone, &key),
			Some(Unsealed {
				statement: statement.clone(),
				superseded: None,
			})
		);
		let (low, high) = {
			let (one, other) = (rng.statement_id(), rng.statement_id());
			(one.min(other), one.max(other))
		};
		let disordered = Cbor::Array(vec![
			statement.to_cbor(),
			Cbor::Array(vec![high.to_cbor(), low.to_cbor()]),
		]);
		let envelope = Envelope::seal(&key, &cbor::to_vec(&disordered), &data, &mut rng);
		assert_eq!(open_sealed(space, statement.id, &envelope, &key), None);
	}
}
