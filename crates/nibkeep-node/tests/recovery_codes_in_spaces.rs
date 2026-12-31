//! Recovery codes in the spaces besides the personal one: a person's devices carry their
//! codes into every space they are listed in, give the codes those spaces, and carry the
//! revocations too ([technical design: recovery codes]).
//!
//! [technical design: recovery codes]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#111-recovery-codes

use std::collections::BTreeSet;

use crate::common::infected::{MadeUp, governing, heads, listing, sync_infected};
use crate::common::{
	invite_member, now, own_key, pair_device, replica_keys, sync_in_memory, user_library,
};
use nibkeep_base::{EntityId, SpaceId, StatementId};
use nibkeep_crypto::{DecryptionKey, RecoveryCode, SigningKey};
use nibkeep_governance::{
	RecoveryListing, RecoveryStatement, list_by_recovery_code, replica_record, state_recovery_code,
};
use nibkeep_log::{ChangeId, Parcel, SpaceKeys};
use nibkeep_model::{Operation, Statement, Value, fields};
use nibkeep_node::{Library, MemberRole, RecoveryKeys, Unlocker};
use nibkeep_testkit::TestRng;

/// Syncs `a` and `b` back and forth `rounds` times, from `at` on; returns the time after.
fn sync_rounds(a: &mut Library, b: &mut Library, at: u64, rounds: u64) -> u64 {
	let mut at = at;
	for round in 0..rounds {
		at += 1_000;
		let (first, second) = sync_in_memory(a, b, at, (0, 1));
		first.unwrap_or_else(|error| panic!("round {round}: the first side syncs: {error}"));
		second.unwrap_or_else(|error| panic!("round {round}: the second side syncs: {error}"));
	}
	at
}

/// How many changes a space's log holds.
fn changes(library: &Library, space: SpaceId) -> usize {
	library
		.status()
		.expect("reads")
		.spaces
		.into_iter()
		.find(|status| status.id == space)
		.expect("the space")
		.changes
}

/// What a check of `code` on `library` finds in `space`, if the space names the code.
fn in_space(library: &Library, code: &RecoveryCode, space: SpaceId) -> Option<RecoveryKeys> {
	library
		.check_recovery_code(code)
		.expect("checks")
		.spaces
		.into_iter()
		.find(|keys| keys.space == space)
}

/// The key that a library writes a space with.
fn writing_key(library: &Library, space: SpaceId) -> u64 {
	library.space_key_numbers(space).expect("reads").1
}

/// Makes a code on a library: the person wrote it down and typed it back.
fn make_code(library: &mut Library, at: u64, rng: &mut TestRng) -> RecoveryCode {
	let code = RecoveryCode::generate(rng);
	library
		.add_recovery_code(&code, false, at, rng)
		.expect("names the code");
	code
}

/// Ada's household, which Ada made, and Bea, whom she invited as an editor, synced once.
fn household(rng: &mut TestRng) -> (Library, Library, SpaceId, u64) {
	let mut ada = user_library("Ada", "laptop", rng);
	let mut bea = user_library("Bea", "phone", rng);
	let at = now() + 100_000;
	let space = ada.create_space("Household", at, rng).expect("makes it");
	invite_member(&mut ada, (space, MemberRole::Editor), &mut bea, at + 2_000);
	let at = sync_rounds(&mut ada, &mut bea, at + 3_000, 1);
	(ada, bea, space, at)
}

#[test]
fn a_code_is_given_each_space_of_its_persons_and_named_there() {
	let mut rng = TestRng::new("a code and a space of one's own");
	let mut ada = user_library("Ada", "laptop", &mut rng);
	let at = now() + 100_000;
	let space = ada.create_space("Household", at, &mut rng).expect("makes");
	let code = make_code(&mut ada, at + 1_000, &mut rng);
	let check = ada.check_recovery_code(&code).expect("checks");
	assert!(check.code.is_some());
	let personal = ada.personal_space();
	let spaces: Vec<SpaceId> = check.spaces.iter().map(|keys| keys.space).collect();
	assert_eq!(spaces.len(), 2);
	assert!(spaces.contains(&personal) && spaces.contains(&space));
	for keys in &check.spaces {
		// The personal space's first key reaches a code another way.
		assert_eq!(keys.entry, (keys.space == space).then_some(true));
		assert_eq!(keys.lacks, [] as [u64; 0]);
	}
	// A space made after the code is given to it too, and names it, once the keys settle.
	let later = ada
		.create_space("Allotment", at + 2_000, &mut rng)
		.expect("makes");
	ada.settle_keys(at + 3_000, &mut rng).expect("settles");
	let keys = in_space(&ada, &code, later).expect("the later space names it");
	assert_eq!(keys.entry, Some(true));
}

#[test]
fn a_members_devices_carry_their_code_into_a_shared_space() {
	let mut rng = TestRng::new("a code in a shared space");
	let (mut ada, mut bea, space, at) = household(&mut rng);
	let code = make_code(&mut bea, at + 1_000, &mut rng);
	// Her own device names it in the space at once, and the personal space gives the code
	// the space.
	let keys = in_space(&bea, &code, space).expect("the space names it");
	assert_eq!(keys.entry, Some(true));
	// Ada's device learns of Bea's code by syncing: the space names it, and it is none of
	// Ada's own.
	let at = sync_rounds(&mut ada, &mut bea, at + 2_000, 2);
	let check = ada.check_recovery_code(&code).expect("checks");
	assert_eq!(check.code, None);
	let [keys] = check.spaces.as_slice() else {
		panic!("the space alone: {:?}", check.spaces);
	};
	assert_eq!((keys.space, keys.entry), (space, None));
	// Syncing again adds nothing: the code is named once.
	let before = (changes(&ada, space), changes(&bea, space));
	sync_rounds(&mut ada, &mut bea, at, 2);
	assert_eq!((changes(&ada, space), changes(&bea, space)), before);
	// Ada's device carries none of Bea's codes, and has none of her own.
	assert_eq!(ada.recovery_codes().expect("lists"), []);
}

#[test]
fn a_code_made_before_its_person_joined_a_space_is_carried_there_after() {
	let mut rng = TestRng::new("a code made before joining");
	let mut ada = user_library("Ada", "laptop", &mut rng);
	let mut bea = user_library("Bea", "phone", &mut rng);
	let at = now() + 100_000;
	let code = make_code(&mut bea, at, &mut rng);
	let space = ada
		.create_space("Household", at + 1_000, &mut rng)
		.expect("makes it");
	invite_member(&mut ada, (space, MemberRole::Viewer), &mut bea, at + 2_000);
	// A viewer's device names her code there too: it is her own to name.
	sync_rounds(&mut ada, &mut bea, at + 3_000, 2);
	let keys = in_space(&bea, &code, space).expect("the space names it");
	assert_eq!(keys.entry, Some(true));
	assert!(in_space(&ada, &code, space).is_some());
}

#[test]
fn a_new_key_of_a_shared_space_is_the_codes_too_whoever_makes_it() {
	let mut rng = TestRng::new("a shared space's new key");
	let mut ada = user_library("Ada", "laptop", &mut rng);
	let mut bea = user_library("Bea", "phone", &mut rng);
	let mut cy = user_library("Cy", "tablet", &mut rng);
	let at = now() + 100_000;
	let space = ada.create_space("Household", at, &mut rng).expect("makes");
	invite_member(&mut ada, (space, MemberRole::Editor), &mut bea, at + 2_000);
	invite_member(&mut ada, (space, MemberRole::Viewer), &mut cy, at + 4_000);
	let at = sync_rounds(&mut ada, &mut bea, at + 5_000, 1);
	let code = make_code(&mut bea, at + 1_000, &mut rng);
	let at = sync_rounds(&mut ada, &mut bea, at + 2_000, 2);
	// Ada removes Cy: the new key is sealed to Bea's code by Ada's device.
	let cy_member = ada.find_member(space, "Cy").expect("a member");
	ada.remove_member(space, cy_member, at, &mut rng)
		.expect("removes");
	let number = writing_key(&ada, space);
	sync_rounds(&mut ada, &mut bea, at + 1_000, 2);
	let keys = in_space(&bea, &code, space).expect("the space names it");
	assert!(keys.opens.contains(&number), "{keys:?}");
	assert_eq!(keys.lacks, [] as [u64; 0]);
}

#[test]
fn revoking_a_code_revokes_it_in_every_space_with_a_new_key_there() {
	let mut rng = TestRng::new("a code revoked in every space");
	let (mut ada, mut bea, space, at) = household(&mut rng);
	let code = make_code(&mut bea, at + 1_000, &mut rng);
	let at = sync_rounds(&mut ada, &mut bea, at + 2_000, 2);
	let before = writing_key(&bea, space);
	let name = RecoveryCode::name_of(&code.signing_key().verifying_key());
	bea.revoke_recovery_code(&name, at, &mut rng)
		.expect("revokes");
	// The space has a new key, which the code lacks, on her device and on Ada's.
	let number = writing_key(&bea, space);
	assert_ne!(number, before);
	let at = sync_rounds(&mut ada, &mut bea, at + 1_000, 2);
	assert_eq!(writing_key(&ada, space), number);
	for library in [&ada, &bea] {
		let keys = in_space(library, &code, space).expect("the space names it");
		assert!(keys.lacks.contains(&number), "{keys:?}");
		assert!(!keys.opens.contains(&number), "{keys:?}");
	}
	// Nor is it revoked twice: syncing again adds nothing.
	let changes_before = (changes(&ada, space), changes(&bea, space));
	sync_rounds(&mut ada, &mut bea, at, 2);
	assert_eq!((changes(&ada, space), changes(&bea, space)), changes_before);
}

const UNLOCKER: Unlocker<'static> = Unlocker::Passphrase("battery staple");

/// How a code of Ada's came to list nobody.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Dead {
	/// Ada revoked it.
	Revoked,
	/// Ada's laptop named it after her phone had revoked the laptop.
	NamedTooLate,
}

/// Ada's household, with her laptop and her phone, Bea as a viewer and Cal as an editor; and a
/// code of Ada's that lists nobody any more, which Bea's device holds.
struct Household {
	phone: Library,
	bea: Library,
	cal: Library,
	space: SpaceId,
	keys: SpaceKeys,
	/// The members' records.
	adas: EntityId,
	beas: EntityId,
	code: RecoveryCode,
	/// What Bea's device builds on: what it knew before Ada revoked the code or the laptop.
	known: BTreeSet<ChangeId>,
	/// The change by which the laptop named the code, where that was too late.
	named: Option<Parcel>,
	at: u64,
	rng: TestRng,
}

impl Household {
	fn new(dead: Dead) -> Self {
		let mut rng = TestRng::new(&format!("a dead code: {dead:?}"));
		let mut laptop = user_library("Ada", "laptop", &mut rng);
		let mut bea = user_library("Bea", "phone", &mut rng);
		let mut cal = user_library("Cal", "tablet", &mut rng);
		let mut at = now() + 100_000;
		let space = (laptop.create_space("Household", at, &mut rng)).expect("makes it");
		for (role, library) in [
			(MemberRole::Viewer, &mut bea),
			(MemberRole::Editor, &mut cal),
		] {
			at += 2_000;
			invite_member(&mut laptop, (space, role), library, at);
		}
		let mut phone = pair_device(&mut laptop, &format!("Ada, {dead:?}"), "phone", &mut rng);
		at = sync_rounds(&mut laptop, &mut phone, at + 2_000, 4);
		let mut code = make_code(&mut laptop, at, &mut rng);
		for other in [&mut phone, &mut bea, &mut cal] {
			at = sync_rounds(&mut laptop, other, at + 1_000, 2);
		}
		let member = |name: &str| laptop.find_member(space, name).expect("a member");
		let (adas, beas) = (member("Ada"), member("Bea"));
		let mut known = heads(&mut bea, space, at);
		let directory = laptop.library_directory().expect("a library");
		let (replica, keys) = replica_keys(directory, &UNLOCKER, space);
		let keys = keys.writing_with(0);
		let mut named = None;
		at += 1_000;
		match dead {
			Dead::Revoked => {
				let name = RecoveryCode::name_of(&code.signing_key().verifying_key());
				(phone.revoke_recovery_code(&name, at, &mut rng)).expect("revokes");
			}
			Dead::NamedTooLate => {
				let own = own_key(&laptop);
				let lost = (phone.replicas().expect("lists").into_iter())
					.find(|replica| replica.signing.as_ref() == Some(&own))
					.expect("the laptop");
				phone.revoke(&[lost.id], at, &mut rng).expect("revokes");
				code = RecoveryCode::generate(&mut rng);
				let stated = RecoveryStatement::sign(&code, adas, own.id());
				let naming = vec![state_recovery_code(space, &stated, &mut rng)];
				let on = (known, at + 100);
				let naming = governing((space, &keys), &replica.signing, on, naming, &mut rng);
				known = BTreeSet::from([naming.id()]);
				named = Some(naming);
			}
		}
		for other in [&mut cal, &mut bea] {
			at = sync_rounds(&mut phone, other, at + 1_000, 2);
		}
		Self {
			phone,
			bea,
			cal,
			space,
			keys,
			adas,
			beas,
			code,
			known,
			named,
			at,
			rng,
		}
	}

	/// A governing change on what Bea's device builds on.
	fn governing(&mut self, key: &SigningKey, operations: Vec<Operation>) -> Parcel {
		self.at += 100;
		let on = (self.known.clone(), self.at);
		governing((self.space, &self.keys), key, on, operations, &mut self.rng)
	}

	/// Bea's device lists a second key as Bea's; and that key lists itself by Ada's code, with
	/// Ada as its owner, and makes Bea an admin.
	fn uses_the_code(&mut self) -> [Parcel; 2] {
		let (space, adas, beas) = (self.space, self.adas, self.beas);
		let directory = self.bea.library_directory().expect("a library");
		let (own, _) = replica_keys(directory, &UNLOCKER, space);
		let second = SigningKey::generate(&mut self.rng);
		let encryption = DecryptionKey::generate(&mut self.rng).encryption_key();
		let as_beas = listing((space, beas), (&second, &encryption), &mut self.rng);
		let mut by_code = listing((space, adas), (&second, &encryption), &mut self.rng);
		let key = second.verifying_key();
		let of = (space, replica_record(space, &key), adas);
		let signed = RecoveryListing::sign(&self.code, of, key, &encryption);
		by_code.push(list_by_recovery_code(&signed, &mut self.rng));
		by_code.push(Operation::assert(Statement::new(
			StatementId::random(&mut self.rng),
			beas,
			fields::ROLE,
			Value::Text("admin".to_owned()),
		)));
		[
			self.governing(&own.signing, as_beas),
			self.governing(&second, by_code),
		]
	}
}

/// Bea, a viewer whose device turned against Ada, uses a code of Ada's that lists nobody. No
/// honest device takes Bea for more than a viewer, and Ada stays the admin.
fn a_dead_code_gives_nothing(dead: Dead) {
	let mut household = Household::new(dead);
	let used = household.uses_the_code();
	let Household {
		mut phone,
		mut bea,
		mut cal,
		space,
		adas,
		beas,
		named,
		mut at,
		mut rng,
		..
	} = household;
	let changes = (named.iter().chain(&used).zip(1_000..))
		.map(|(parcel, depth)| (space, parcel, depth))
		.collect();
	let made = MadeUp {
		changes,
		..MadeUp::default()
	};
	let role = |library: &Library, of: EntityId| {
		let members = library.members(space).expect("lists");
		(members.iter().find(|member| member.record == of)).map(|member| member.role)
	};
	for honest in [&mut phone, &mut cal] {
		at += 1_000;
		let (_, _, by_honest) = sync_infected((&mut bea, &made), honest, true, at);
		by_honest.expect("syncs");
		let aside = honest.set_aside_in(space).expect("lists");
		assert!(aside.iter().any(|aside| aside.change == used[1].id()));
		assert_eq!(role(honest, beas), Some(MemberRole::Viewer));
		assert_eq!(role(honest, adas), Some(MemberRole::Admin));
	}
	let removed = bea.remove_member(space, adas, at + 1_000, &mut rng);
	assert!(removed.is_err(), "{removed:?}");
	sync_rounds(&mut phone, &mut cal, at + 2_000, 2);
	assert!(!phone.has_left(space).expect("reads"));
	assert_eq!(role(&cal, adas), Some(MemberRole::Admin));
}

#[test]
fn a_revoked_code_makes_no_viewer_an_admin() {
	a_dead_code_gives_nothing(Dead::Revoked);
}

#[test]
fn a_code_that_a_revoked_device_names_makes_no_viewer_an_admin() {
	a_dead_code_gives_nothing(Dead::NamedTooLate);
}
