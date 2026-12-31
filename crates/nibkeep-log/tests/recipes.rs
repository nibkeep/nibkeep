//! Recipes: how the content of a version is put together, sealed beside the change that made
//! the version, which names it, and kept and passed on with the change's payload.

use nibkeep_base::cbor::{self, ToCbor, Value as Cbor};
use nibkeep_log::{
	Change, Draft, Kind, MAX_RECIPE_LEN, Parcel, Payload, Received, Restores, SpaceKeys,
};
use nibkeep_model::storage::Infallibly;
use nibkeep_testkit::Only as _;
use nibkeep_testkit::{TestRng, millis_at};
use nibkeep_time::Timestamp;

use crate::common::{Device, add, text};

/// Thursday morning.
fn start() -> u64 {
	millis_at("2026-12-24", 10, 0)
}

/// A space with its key and two devices.
fn setup(seed: &str) -> (TestRng, SpaceKeys, Device, Device) {
	let mut rng = TestRng::new(seed);
	let space = rng.space_id();
	let keys = SpaceKeys::new(0, rng.key());
	let first = Device::new(&mut rng, space);
	let second = Device::new(&mut rng, space);
	(rng, keys, first, second)
}

/// A change of `device` that names something, with the recipe `recipe`.
fn version(device: &mut Device, keys: &SpaceKeys, recipe: &[u8], rng: &mut TestRng) -> Parcel {
	let file = rng.entity_id();
	let operations = vec![add(rng, file, "org.nibkeep.name", text("notes.md"))];
	device
		.log
		.commit_with_recipe(
			&device.key,
			keys,
			(operations, Some(recipe.to_vec())),
			start(),
			rng,
		)
		.expect("commits")
}

/// Whether the log has all of a change, so that a sync asks for nothing more of it.
fn has_all(device: &Device, parcel: &Parcel) -> bool {
	let summaries = device.log.summaries().infallible();
	let summary = summaries.iter().find(|summary| summary.id == parcel.id());
	summary.expect("is accepted").complete
}

#[test]
fn a_recipe_is_sealed_beside_its_change_and_read_by_who_has_the_keys() {
	let (mut rng, keys, mut phone, mut laptop) = setup("sealed beside");
	let short = b"a few pieces".to_vec();
	let long = b"the same piece again and again, ".repeat(3_000);
	for recipe in [short, long] {
		let parcel = version(&mut phone, &keys, &recipe, &mut rng);
		let sealed = parcel.recipe.clone().expect("has one");
		assert_eq!(parcel.change.recipe(), Some(sealed.name()));
		assert_eq!(
			parcel.change.recipe().expect("names it").as_bytes(),
			&nibkeep_base::Hash::of(&cbor::to_vec(&sealed)).digest()[..16]
		);
		// It is compressed where that makes it shorter: 28 bytes seal it, and one tells which.
		let most = if recipe.len() < 100 {
			recipe.len()
		} else {
			200
		};
		assert!(sealed.byte_len() <= most + 41, "{}", sealed.byte_len());
		assert_eq!(
			laptop.log.receive(parcel.clone(), &keys, start()),
			Ok(Received::Accepted(vec![parcel.id()]))
		);
		for device in [&phone, &laptop] {
			let read = device.log.recipe(parcel.id(), &keys).infallible();
			assert_eq!(read, Some(recipe.clone()));
			assert_eq!(
				device.log.parcel(parcel.id()).infallible(),
				Some(parcel.clone())
			);
			assert!(has_all(device, &parcel));
		}
		let strangers = SpaceKeys::new(0, rng.key());
		assert_eq!(phone.log.recipe(parcel.id(), &strangers).infallible(), None);
	}
}

#[test]
fn the_header_names_a_recipe_only_where_there_is_one() {
	let (mut rng, keys, mut phone, _) = setup("header");
	let file = rng.entity_id();
	let operation = add(&mut rng, file, "org.nibkeep.name", text("a.md"));
	let without = phone.commit(&keys, vec![operation], start(), &mut rng);
	assert_eq!(without.change.recipe(), None);
	assert_eq!(without.recipe, None);
	assert_eq!(header(&without.change).len(), 10);

	let with = version(&mut phone, &keys, b"pieces", &mut rng);
	let items = header(&with.change);
	assert_eq!(items.len(), 11);
	assert_eq!(items[10], with.change.recipe().expect("has one").to_cbor());
	let read: Change = cbor::from_slice(&cbor::to_vec(&with.change)).expect("reads");
	assert_eq!(read, with.change);
	assert_eq!(read.verify(), Ok(()));
}

/// The items of a change's header, as it is encoded.
fn header(change: &Change) -> Vec<Cbor> {
	let Cbor::Array(items) = change.to_cbor() else {
		panic!("a change is an array");
	};
	items
		.into_iter()
		.find_map(|item| match item {
			Cbor::Array(items) if items.len() >= 10 => Some(items),
			_ => None,
		})
		.expect("a header")
}

#[test]
fn a_change_that_restores_or_governs_has_none() {
	let (mut rng, keys, phone, _) = setup("neither");
	let mut draft = Draft::new([], Timestamp::new(start(), 0), Payload::default());
	draft.recipe = Some(b"pieces".to_vec());
	draft.kind = Kind::Governing;
	let governing = Change::create(phone.log.space(), &keys, &phone.key, &draft, &mut rng);
	draft.kind = Kind::Ordinary;
	draft.restores = Restores {
		blobs: [nibkeep_base::Hash::of(b"a blob")].into(),
		..Restores::default()
	};
	let restoring = Change::create(phone.log.space(), &keys, &phone.key, &draft, &mut rng);
	for parcel in [governing, restoring] {
		assert_eq!((parcel.change.recipe(), &parcel.recipe), (None, &None));
	}

	// Nor is one read that says so: the name of a recipe in a governing change's header, or
	// beside what it restores.
	draft.restores = Restores::default();
	let named = Change::create(phone.log.space(), &keys, &phone.key, &draft, &mut rng).change;
	let mut parts = named.to_parts();
	assert_eq!(
		Change::from_parts(named.space(), parts.clone()).as_ref(),
		Ok(&named)
	);
	parts.kind = Kind::Governing;
	assert!(Change::from_parts(named.space(), parts).is_err());
}

#[test]
fn a_log_keeps_only_the_recipe_that_the_header_names_and_beside_the_payload() {
	let (mut rng, keys, mut phone, mut laptop) = setup("only its own");
	let parcel = version(&mut phone, &keys, b"pieces", &mut rng);
	let other = version(&mut phone, &keys, b"pieces", &mut rng);
	assert_ne!(
		parcel.recipe, other.recipe,
		"each is sealed with its own nonce"
	);

	// Another's is dropped, as the change arrives and later.
	let mixed = Parcel {
		recipe: other.recipe.clone(),
		..parcel.clone()
	};
	laptop
		.log
		.receive(mixed.clone(), &keys, start())
		.expect("accepts the change");
	assert_eq!(laptop.log.recipe(parcel.id(), &keys).infallible(), None);
	assert!(!has_all(&laptop, &parcel), "it lacks the recipe");
	assert_eq!(
		laptop.log.receive(mixed, &keys, start()),
		Ok(Received::Duplicate)
	);
	assert_eq!(
		laptop.log.receive(parcel.clone(), &keys, start()),
		Ok(Received::Completed)
	);
	assert!(has_all(&laptop, &parcel));
	assert_eq!(
		laptop.log.receive(parcel.clone(), &keys, start()),
		Ok(Received::Duplicate)
	);

	// One that comes without the payload is not kept: it comes again with it.
	let bare = Parcel {
		payload: None,
		..other.clone()
	};
	laptop
		.log
		.receive(bare.clone(), &keys, start())
		.expect("accepts the change");
	let held = laptop.log.parcel(other.id()).infallible().expect("held");
	assert_eq!((held.payload, held.recipe), (None, None));
	assert_eq!(
		laptop.log.receive(bare, &keys, start()),
		Ok(Received::Duplicate)
	);
	assert_eq!(
		laptop.log.receive(other.clone(), &keys, start()),
		Ok(Received::Completed)
	);
	assert_eq!(laptop.log.parcel(other.id()).infallible(), Some(other));
}

#[test]
fn a_replica_that_opened_nothing_lacks_no_recipe() {
	let (mut rng, keys, mut phone, mut laptop) = setup("unopened");
	let parcel = version(&mut phone, &keys, b"pieces", &mut rng);
	let without = Parcel {
		recipe: None,
		..parcel.clone()
	};
	let strangers = SpaceKeys::new(1, rng.key());
	laptop
		.log
		.receive(without, &strangers, start())
		.expect("accepts the change");
	assert!(has_all(&laptop, &parcel));
	// Once it has the key, it does.
	laptop.log.open_changes(&keys).expect("opens it");
	assert!(!has_all(&laptop, &parcel));
}

#[test]
fn a_change_that_waits_keeps_its_recipe() {
	let (mut rng, keys, mut phone, mut laptop) = setup("waits");
	let first = version(&mut phone, &keys, b"one", &mut rng);
	let second = version(&mut phone, &keys, b"two", &mut rng);
	let without = Parcel {
		recipe: None,
		..second.clone()
	};
	assert_eq!(
		laptop.log.receive(without, &keys, start()),
		Ok(Received::Waiting)
	);
	assert_eq!(
		laptop.log.receive(second.clone(), &keys, start()),
		Ok(Received::Completed)
	);
	assert_eq!(
		laptop.log.parcel(second.id()).infallible(),
		Some(second.clone())
	);
	laptop
		.log
		.receive(first, &keys, start())
		.expect("accepts both");
	let read = laptop.log.recipe(second.id(), &keys).infallible();
	assert_eq!(read, Some(b"two".to_vec()));
}

#[test]
fn a_purge_of_a_change_takes_its_recipe() {
	let (mut rng, keys, mut phone, mut laptop) = setup("purged");
	let parcel = version(&mut phone, &keys, b"pieces", &mut rng);
	laptop
		.log
		.receive(parcel.clone(), &keys, start())
		.expect("accepts");
	let payload = phone.log.payload(parcel.id(), &keys).expect("opens");
	let statements = payload.expect("is there").operations;
	let named = statements.iter().find_map(|operation| match operation {
		nibkeep_model::Operation::Assert { statement, .. } => Some(statement.id),
		_ => None,
	});
	let purge = phone
		.log
		.purge(&phone.key, &keys, named, start(), &mut rng)
		.expect("purges")
		.only();
	laptop
		.log
		.receive(purge, &keys, start())
		.expect("accepts the purge");
	for device in [&phone, &laptop] {
		let held = device.log.parcel(parcel.id()).infallible().expect("held");
		assert_eq!((held.payload, held.recipe), (None, None));
		assert_eq!(held.change, parcel.change, "which still names it");
	}
	assert_eq!(
		laptop.log.receive(parcel.clone(), &keys, start()),
		Ok(Received::Duplicate)
	);
	assert_eq!(laptop.log.recipe(parcel.id(), &keys).infallible(), None);
}

#[test]
fn a_recipe_that_is_too_long_is_none() {
	let (mut rng, keys, mut phone, _) = setup("too long");
	let longest = nibkeep_testkit::noise("long", MAX_RECIPE_LEN);
	let parcel = version(&mut phone, &keys, &longest, &mut rng);
	let read = phone.log.recipe(parcel.id(), &keys).infallible();
	assert_eq!(read, Some(longest));
	let longer = nibkeep_testkit::noise("long", MAX_RECIPE_LEN + 1);
	let parcel = version(&mut phone, &keys, &longer, &mut rng);
	assert_eq!((parcel.change.recipe(), &parcel.recipe), (None, &None));
}
