//! Values carry their kind, and values of kinds from newer versions survive.

use crate::common::{at, entity, statement, statement_id};
use nibkeep_base::Hash;
use nibkeep_base::cbor::{self, Map, ToCbor, Value as Cbor};
use nibkeep_model::storage::Infallibly as _;
use nibkeep_model::{Operation, Qualifiers, State, Value, ValueKind, content, fields};

/// Builds the CBOR array `[kind, payload]`.
fn tagged(kind: u64, payload: Cbor) -> Vec<u8> {
	cbor::encode(&Cbor::Array(vec![kind.to_cbor(), payload]))
}

#[test]
fn each_kind_of_value_has_its_cbor_form() {
	let hash = Hash::of(b"a photo");
	let examples = [
		(Value::Text("hello".into()), tagged(0, Cbor::from("hello"))),
		(Value::Integer(-5), tagged(1, (-5_i64).to_cbor())),
		(Value::Boolean(true), tagged(2, Cbor::from(true))),
		(
			Value::Date("1985-04~".parse().expect("valid")),
			tagged(3, Cbor::from("1985-04~")),
		),
		(Value::Reference(entity(1)), tagged(4, entity(1).to_cbor())),
		(
			Value::content(hash),
			tagged(5, Cbor::Bytes(hash.to_multihash())),
		),
		(
			Value::Blob {
				hash,
				length: Some(7),
			},
			tagged(
				5,
				Cbor::Array(vec![Cbor::Bytes(hash.to_multihash()), 7_u64.to_cbor()]),
			),
		),
		(
			Value::Bytes(vec![0, 255]),
			tagged(9, Cbor::Bytes(vec![0, 255])),
		),
	];
	for (value, encoded) in examples {
		assert_eq!(cbor::to_vec(&value), encoded, "{value:?}");
		assert_eq!(cbor::from_slice::<Value>(&encoded), Ok(value));
	}
}

#[test]
fn values_report_their_kind() {
	assert_eq!(Value::Text("x".into()).kind(), ValueKind::Text);
	assert_eq!(Value::Reference(entity(1)).kind(), ValueKind::Reference);
	assert_eq!(Value::Reference(entity(1)).as_reference(), Some(entity(1)));
	assert_eq!(Value::Text("x".into()).as_reference(), None);
}

#[test]
fn values_of_unknown_kinds_survive_unchanged() {
	let mut payload = Map::new();
	payload.insert("lat", 59_i64.to_cbor());
	payload.insert("lon", 18_i64.to_cbor());
	let encoded = tagged(10, Cbor::from(payload.clone()));
	let value: Value = cbor::from_slice(&encoded).expect("decodes");
	let Value::Unknown(unknown) = &value else {
		panic!("an unknown value");
	};
	assert_eq!(unknown.kind(), ValueKind::from_code(10));
	assert_eq!(unknown.payload(), &Cbor::from(payload));
	assert_eq!(value.kind().code(), 10);
	assert_eq!(cbor::to_vec(&value), encoded);
}

#[test]
fn values_this_version_cannot_read_are_kept() {
	// Payloads that do not fit their kind, as a newer version might write them: a date in
	// a newer format, a larger integer, a hash with a new algorithm.
	let content = |more: Vec<Cbor>| {
		let hash = Cbor::Bytes(Hash::of(b"a photo").to_multihash());
		Cbor::Array(std::iter::once(hash).chain(more).collect())
	};
	let unreadable = [
		(0, tagged(0, 5_i64.to_cbor())),
		(1, tagged(1, Cbor::from("five"))),
		(1, tagged(1, (1_u64 << 63).to_cbor())),
		(2, tagged(2, Cbor::from("true"))),
		(3, tagged(3, Cbor::from("2004-?06-11"))),
		(4, tagged(4, Cbor::Bytes(vec![0; 16]))),
		(5, tagged(5, Cbor::Bytes(vec![0x99, 0x01, 0x00]))),
		(0, tagged(0, Cbor::Null)),
		// A content whose length is no number of bytes, or that says more than a length.
		(5, tagged(5, content(vec![(-1_i64).to_cbor()]))),
		(5, tagged(5, content(vec![(1_u64 << 63).to_cbor()]))),
		(5, tagged(5, content(vec![]))),
		(
			5,
			tagged(5, content(vec![7_u64.to_cbor(), 7_u64.to_cbor()])),
		),
		(9, tagged(9, Cbor::from("text"))),
	];
	for (kind, encoded) in unreadable {
		let value: Value = cbor::from_slice(&encoded).expect("kept");
		assert!(matches!(value, Value::Unknown(_)), "{value:?}");
		assert_eq!(value.kind(), ValueKind::from_code(kind));
		assert_eq!(cbor::to_vec(&value), encoded);
		// It never equals a value that can be read.
		assert_ne!(value, Value::Text("5".into()));
	}
}

#[test]
fn malformed_values_are_rejected() {
	let malformed = [
		cbor::encode(&Cbor::Array(vec![0_u64.to_cbor()])),
		cbor::encode(&Cbor::Array(vec![(-1_i64).to_cbor(), Cbor::from("x")])),
		cbor::encode(&Cbor::Array(vec![Cbor::from("text"), Cbor::from("x")])),
		cbor::encode(&Cbor::Array(vec![
			0_u64.to_cbor(),
			Cbor::from("a"),
			Cbor::from("b"),
		])),
		cbor::encode(&Cbor::from("hello")),
	];
	for encoded in malformed {
		assert!(
			cbor::from_slice::<Value>(&encoded).is_err(),
			"{encoded:02x?} was accepted"
		);
	}
}

#[test]
fn a_content_is_what_its_hash_says_whatever_its_length() {
	let of = |text: &[u8], length| Value::Blob {
		hash: Hash::of(text),
		length,
	};
	let earlier = Value::content(Hash::of(b"a photo"));
	assert_eq!(earlier, of(b"a photo", None));
	let stated = Value::content_of(Hash::of(b"a photo"), 7);
	assert_eq!(stated, of(b"a photo", Some(7)));
	for length in [None, Some(7), Some(8)] {
		let value = of(b"a photo", length);
		assert!(value.is_same(&earlier) && earlier.is_same(&value));
		assert_eq!(value.to_compare(), earlier.to_compare());
		assert_eq!(value.as_content(), Some(Hash::of(b"a photo")));
	}
	assert!(!of(b"another", Some(7)).is_same(&earlier));
	assert_ne!(of(b"another", None).to_compare(), earlier.to_compare());
	// They are written differently all the same, so two statements of one ID are told apart.
	assert_ne!(of(b"a photo", Some(7)), earlier);
}

#[test]
fn versions_that_differ_in_length_or_modification_alone_say_the_same() {
	let hash = Hash::of(b"a photo");
	let earlier = statement(1, 1, "org.example.scan", Value::content(hash));
	let modified = Value::Date("2026-12-23T10:00:00Z".parse().expect("a date"));
	let later = statement(
		2,
		1,
		"org.example.scan",
		Value::Blob {
			hash,
			length: Some(7),
		},
	)
	.with_qualifiers(Qualifiers::new().with(fields::MODIFIED, modified));
	assert_eq!(content(&earlier), content(&later));
	// It is a note that an AI agent may write, unlike those of moves and migrations.
	assert!(fields::is_note(&fields::MODIFIED));
	assert!(fields::ai_agent_may_write(&later));
}

#[test]
fn of_two_contents_with_one_id_every_order_keeps_the_same() {
	let hash = Hash::of(b"a photo");
	let of = |length| {
		let value = Value::Blob { hash, length };
		Operation::assert(statement(1, 1, "org.example.scan", value))
	};
	let kept = |lengths: [Option<u64>; 3]| {
		let mut state = State::new();
		for (length, millis) in lengths.into_iter().zip(1..) {
			state.apply(&of(length), at(millis)).infallible();
		}
		let kept = state.statement(statement_id(1)).infallible();
		kept.expect("held").value.clone()
	};
	let [a, b, c] = [None, Some(7), Some(8)];
	let first = kept([a, b, c]);
	for order in [[a, c, b], [b, a, c], [b, c, a], [c, a, b], [c, b, a]] {
		assert_eq!(kept(order), first);
	}
}
