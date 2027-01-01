//! Values written in plain into a field that others make secret for good, by changes that count
//! and one that does not, before, at the same time and after, with purges that state them
//! again, in every order of arrival, also with payloads that come late.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Display, Formatter};

use super::{Made, Space, Who, arrange, at, check_all, draft, received, sets};
use crate::common::{assert, field, text};
use nibkeep_base::{EntityId, StatementId};
use nibkeep_log::{Log, Payload};
use nibkeep_model::storage::{Infallibly, Statements};
use nibkeep_model::{Operation, Statement, Value, fields};
use nibkeep_testkit::{Only as _, TestRng};

const PIN: &str = "org.example.pin";
const NOTE: &str = "org.example.note";

/// A value of the cases.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Item {
	/// The PIN in plain, which the first change writes beside a note.
	Pin,
	Note,
	/// A PIN written in plain by somebody who knows that the field is secret.
	Knowingly,
	/// A PIN sealed, as a replica that knows it does.
	Sealed,
}

impl Item {
	const ALL: [Self; 4] = [Self::Pin, Self::Note, Self::Knowingly, Self::Sealed];

	fn field(self) -> &'static str {
		if self == Self::Note { NOTE } else { PIN }
	}
}

/// A change that the cases are made of.
struct Piece {
	name: &'static str,
	who: Who,
	/// The pieces that its author has, with all that they need.
	knows: &'static [usize],
	does: Does,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Does {
	Writes(&'static [Item]),
	/// Makes the field of the PIN secret for good.
	Marks,
	/// Purges this value, and so the change that wrote it.
	Purges(Item),
}

const fn piece(name: &'static str, who: Who, knows: &'static [usize], does: Does) -> Piece {
	Piece {
		name,
		who,
		knows,
		does,
	}
}

/// The first change, which others purge.
const FIRST: usize = 0;

const PIECES: [Piece; 9] = [
	piece(
		"plain PIN and note",
		Who::Editor,
		&[],
		Does::Writes(&[Item::Pin, Item::Note]),
	),
	piece("made secret", Who::Admin, &[], Does::Marks),
	piece("made secret after", Who::Admin, &[FIRST], Does::Marks),
	piece("made secret by a viewer", Who::Viewer, &[], Does::Marks),
	piece(
		"knowingly plain",
		Who::Editor,
		&[1],
		Does::Writes(&[Item::Knowingly]),
	),
	piece("sealed", Who::Editor, &[1], Does::Writes(&[Item::Sealed])),
	piece(
		"note purged",
		Who::Admin,
		&[FIRST],
		Does::Purges(Item::Note),
	),
	piece(
		"note purged once secret",
		Who::Admin,
		&[FIRST, 2],
		Does::Purges(Item::Note),
	),
	piece("PIN purged", Who::Admin, &[FIRST], Does::Purges(Item::Pin)),
];

/// A case: some pieces in an order of arrival.
struct Case {
	order: Vec<usize>,
	/// Whether payloads and keys come after every header.
	parts_late: bool,
}

impl Display for Case {
	fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
		let names: Vec<&str> = self.order.iter().map(|&at| PIECES[at].name).collect();
		formatter.write_str(&names.join(", "))?;
		formatter.write_str(if self.parts_late { "; parts late" } else { "" })
	}
}

/// What shows of the pieces `here`, by the rule: a plain value that a change says, itself or
/// again after another, counts only if no counting change makes the field secret, or if one does
/// that knew the change that said it first; and a change that says one that does not count adds
/// nothing. A purge takes the first change away whatever becomes of what it says again.
fn right(here: &BTreeSet<usize>) -> BTreeSet<Item> {
	let accepted: Vec<usize> = (here.iter().copied())
		.filter(|&at| PIECES[at].knows.iter().all(|known| here.contains(known)))
		.collect();
	let marks: Vec<&Piece> = (accepted.iter().map(|&at| &PIECES[at]))
		.filter(|piece| piece.does == Does::Marks && piece.who == Who::Admin)
		.collect();
	let counts_plainly =
		|first: usize| marks.is_empty() || marks.iter().any(|mark| mark.knows.contains(&first));
	let purged = (accepted.iter()).any(|&at| matches!(PIECES[at].does, Does::Purges(_)));
	let mut shown = BTreeSet::new();
	for &at in &accepted {
		let (first, says) = match PIECES[at].does {
			Does::Writes(_) if at == FIRST && purged => continue,
			Does::Writes(items) => (at, items.to_vec()),
			Does::Marks => continue,
			Does::Purges(Item::Pin) => (FIRST, vec![Item::Note]),
			Does::Purges(_) => (FIRST, vec![Item::Pin]),
		};
		let plainly_said = |item: &Item| matches!(item, Item::Pin | Item::Knowingly);
		if counts_plainly(first) || !says.iter().any(plainly_said) {
			shown.extend(says);
		}
	}
	shown
}

/// The space of the cases, with what each piece is.
struct Plain {
	space: Space,
	items: BTreeMap<Item, StatementId>,
	pieces: Vec<Made>,
}

impl Plain {
	fn new() -> Self {
		let rng = &mut TestRng::new("small cases of plain values");
		let mut plain = Self {
			space: Space::new(true, rng),
			items: Item::ALL.map(|item| (item, rng.statement_id())).into(),
			pieces: Vec::new(),
		};
		let person = rng.entity_id();
		for number in 0..PIECES.len() {
			let made = plain.make(number, person, rng);
			plain.pieces.push(made);
		}
		plain
	}

	fn make(&self, number: usize, person: EntityId, rng: &mut TestRng) -> Made {
		let piece = &PIECES[number];
		let known: Vec<Made> = (piece.knows.iter())
			.map(|&known| self.pieces[known].clone())
			.collect();
		let after = 1_000 * (number as u64 + 1);
		let mut log = self.space.maker(piece.who, &known);
		let keys = &self.space.keys;
		let write = |item: &Item| {
			let value = text(&format!("{item:?}"));
			let statement = Statement::new(self.items[item], person, field(item.field()), value);
			Operation::replace(statement, [])
		};
		match piece.does {
			Does::Writes([Item::Knowingly]) => {
				let mut plainly = draft(&log, after);
				plainly.payload = Payload::from(vec![write(&Item::Knowingly)]);
				self.space.sign(piece.who, &plainly, rng).into()
			}
			Does::Writes(items) => {
				if items == [Item::Sealed] {
					// As a library does once its log says that the field is secret.
					log.set_secret_fields([field(PIN)]);
				}
				let operations = items.iter().map(write).collect();
				let parcel =
					(self.space).commit(piece.who, (&mut log, keys), operations, after, rng);
				let sealed = self.items[&Item::Sealed];
				let record_keys = (log.wrapped_keys_of(sealed).infallible().into_iter())
					.map(|key| (sealed, key))
					.collect();
				Made {
					parcel,
					record_keys,
				}
			}
			Does::Marks => {
				let secret = Value::Text(PIN.to_owned());
				let about = rng.entity_id();
				let marking = vec![assert(rng, about, fields::SECRET_FIELD, secret)];
				(self.space)
					.commit(piece.who, (&mut log, keys), marking, after, rng)
					.into()
			}
			Does::Purges(item) => {
				let key = self.space.key(piece.who);
				let purge = log.purge(key, keys, [self.items[&item]], at(after), rng);
				let purge = purge.expect("purges").only();
				assert_eq!(
					purge.change.purges().changes,
					[self.pieces[FIRST].id()].into()
				);
				purge.into()
			}
		}
	}

	fn compare(&self, log: &Log, here: &BTreeSet<usize>) -> Result<(), String> {
		let right = right(here);
		let shown: BTreeSet<Item> = (self.items.iter())
			.filter(|(_, id)| log.state().storage().get(**id).infallible().is_some())
			.map(|(item, _)| *item)
			.collect();
		if shown != right {
			return Err(format!("{shown:?} show, but {right:?} should"));
		}
		// Whatever a payload says, every change counts but the viewer's.
		for &at in here {
			let set_aside = log.is_set_aside(self.pieces[at].id()).infallible();
			if set_aside != (PIECES[at].who == Who::Viewer) {
				return Err(format!("set aside: {set_aside}, \"{}\"", PIECES[at].name));
			}
		}
		Ok(())
	}

	/// Has the pieces arrive, and compares after each, unless their payloads are to come; then
	/// after another replica offered all of them again.
	fn check(&self, case: &Case, tell: &dyn Fn(&str)) -> Result<(), String> {
		let mut log = self.space.replica();
		let keys = &self.space.keys;
		let mut here = BTreeSet::new();
		for &at in &case.order {
			here.insert(at);
			if case.parts_late {
				let mut header = self.pieces[at].parcel.clone();
				header.payload = None;
				header.keys.clear();
				(log.receive(header, keys, received())).map_err(|error| error.to_string())?;
				continue;
			}
			self.pieces[at].give(&mut log, keys);
			tell(&format!("{}: {:?}", PIECES[at].name, right(&here)));
			self.compare(&log, &here)
				.map_err(|wrong| format!("after \"{}\": {wrong}", PIECES[at].name))?;
		}
		for &at in &case.order {
			self.pieces[at].give(&mut log, keys);
		}
		self.compare(&log, &here)
			.map_err(|wrong| format!("in the end: {wrong}"))
	}
}

/// Checks every order of at most `most` pieces that hold together, both as they are and with
/// their payloads late.
fn check(most: usize, count: usize) {
	let mut cases = Vec::new();
	for some in sets(PIECES.len(), most, |at| {
		PIECES[at].knows.iter().copied().collect()
	}) {
		let some: Vec<usize> = some.into_iter().collect();
		for order in arrange(&some, |one, other| one == other) {
			cases.extend([false, true].map(|parts_late| Case {
				order: order.clone(),
				parts_late,
			}));
		}
	}
	let plain = Plain::new();
	check_all(&cases, count, |case, tell| plain.check(case, tell));
}

#[test]
fn a_plain_value_of_a_secret_field_shows_only_from_before_it_was_secret() {
	check(3, 232);
}

/// 45,784 cases: about two minutes in a release build.
#[test]
#[ignore = "long: every order of six changes, run by hand in release"]
fn a_plain_value_of_a_secret_field_shows_only_from_before_it_was_secret_in_every_order() {
	check(6, 45_784);
}
