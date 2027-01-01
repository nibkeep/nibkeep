//! Groups in spaces ([technical design: groups]): a group is a space with members and no data
//! of its own; an admin of a space who is a member of a group adds it, an admin of the group
//! agrees, and the group's members then get the space and count there, by the lower of the
//! two roles, on every device, also on a device of a member of the space alone; a removal
//! from the group takes them out of the space, which gets a new key.
//!
//! The people: Mona, an admin of the household's group and of the family's space; Sam, her
//! son, an editor in the household; Gran, a viewer of the family; and Fred, an admin of the
//! family and an editor in the household.
//!
//! [technical design: groups]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#138-groups

use std::collections::BTreeSet;
use std::path::Path;

use crate::common::devices::bytes;
use crate::common::in_process::pipes;
use crate::common::infected::parcels;
use crate::common::{
	LOGIN, forge, invite_member, login_type, now, own_key, pair_device, replica_folder,
	replica_keys, sync_in_memory, user_library,
};
use nibkeep_base::{ChangeId, EntityId, Hash, SpaceId};
use nibkeep_crypto::{KeyId, PassphraseParams};
use nibkeep_governance::{GroupRef, add_group, replica_record};
use nibkeep_log::Kind;
use nibkeep_model::{FieldName, Name, TypeName, Value};
use nibkeep_node::{Library, MemberRole, NewProtection, NodeError, Replica, Syncing, Unlocker};
use nibkeep_std::CONTENT;
use nibkeep_sync::Holder as _;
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

/// Adds an entity named `name` to `space`.
fn note(
	library: &mut Library,
	space: SpaceId,
	name: &str,
	at: u64,
	rng: &mut TestRng,
) -> Result<EntityId, NodeError> {
	library.create_entity(
		space,
		&[TypeName::from_static("std.person")],
		vec![(
			"org.nibkeep.name".parse().expect("a field"),
			Value::Name(Name::new(name)),
		)],
		at,
		rng,
	)
}

/// The names of what a search finds in a space.
fn found(library: &Library, space: SpaceId, words: &str) -> Vec<String> {
	let mut names: Vec<String> = library
		.search(space, words)
		.expect("searches")
		.into_iter()
		.filter_map(|listed| listed.name)
		.collect();
	names.sort();
	names
}

/// The family's space and the household's group, both made by Mona, with Sam in the
/// household as an editor and Gran in the family as a viewer, each synced with Mona.
struct Families {
	mona: Library,
	sam: Library,
	gran: Library,
	household: SpaceId,
	family: SpaceId,
	at: u64,
}

impl Families {
	fn new(rng: &mut TestRng) -> Self {
		let mut mona = user_library("Mona", "laptop", rng);
		let mut sam = user_library("Sam", "phone", rng);
		let mut gran = user_library("Gran", "tablet", rng);
		let mut at = now() + 100_000;
		let household = mona.create_group("Household", at, rng).expect("makes it");
		let family = mona
			.create_space("Family", at + 100, rng)
			.expect("makes it");
		note(&mut mona, family, "Wedding album", at + 200, rng).expect("adds");
		at += 2_000;
		invite_member(&mut mona, (household, MemberRole::Editor), &mut sam, at);
		at += 2_000;
		invite_member(&mut mona, (family, MemberRole::Viewer), &mut gran, at);
		at = sync_rounds(&mut mona, &mut sam, at + 1_000, 1);
		at = sync_rounds(&mut mona, &mut gran, at + 1_000, 1);
		Self {
			mona,
			sam,
			gran,
			household,
			family,
			at: at + 1_000,
		}
	}

	/// Mona and each of the others sync, in turn, `rounds` times.
	fn sync_all(&mut self, rounds: u64) {
		for _ in 0..rounds {
			self.at = sync_rounds(&mut self.mona, &mut self.sam, self.at, 1);
			self.at = sync_rounds(&mut self.mona, &mut self.gran, self.at, 1);
		}
	}
}

#[test]
fn a_groups_members_get_the_spaces_it_is_in_and_count_there() {
	let mut rng = TestRng::new("a group in a space");
	let mut families = Families::new(&mut rng);
	let (household, family) = (families.household, families.family);
	// Sam holds the household, not the family.
	assert!(families.sam.is_group(household).expect("reads"));
	assert!(!families.sam.spaces().contains(&family));
	// Mona, an admin of both, adds the household to the family as editors.
	let at = families.at;
	families
		.mona
		.add_group(family, household, MemberRole::Editor, at, &mut rng)
		.expect("adds the group");
	families.at += 1_000;
	families.sync_all(3);
	// Sam gets the family through the household, and adds to it, as an editor.
	assert!(families.sam.spaces().contains(&family));
	assert_eq!(
		families.sam.own_role(family).expect("reads"),
		MemberRole::Editor
	);
	assert_eq!(
		families.mona.own_role(family).expect("reads"),
		MemberRole::Admin
	);
	assert_eq!(
		families
			.sam
			.own_role(families.sam.personal_space())
			.expect("reads"),
		MemberRole::Admin
	);
	assert_eq!(found(&families.sam, family, "album"), ["Wedding album"]);
	let at = families.at;
	note(&mut families.sam, family, "School photos", at, &mut rng).expect("Sam adds");
	families.at += 1_000;
	families.sync_all(2);
	// Every device counts it: Gran's too, though she is in the family alone.
	for library in [&families.mona, &families.sam, &families.gran] {
		assert_eq!(found(library, family, "photos"), ["School photos"]);
	}
	let groups = families
		.gran
		.space_groups(family)
		.expect("lists the groups");
	assert_eq!(groups.len(), 1);
	assert_eq!(groups[0].group, household);
	assert_eq!(groups[0].role, MemberRole::Editor);
	assert!(groups[0].agreed);
	let mut members: Vec<(Option<String>, MemberRole)> = groups[0]
		.members
		.iter()
		.map(|member| (member.name.clone(), member.role))
		.collect();
	members.sort();
	assert_eq!(
		members,
		[
			(Some("Mona".to_owned()), MemberRole::Admin),
			(Some("Sam".to_owned()), MemberRole::Editor)
		]
	);
	// The group itself is no member of the family's own.
	let names: Vec<String> = families
		.mona
		.members(family)
		.expect("lists")
		.into_iter()
		.filter_map(|member| member.name)
		.collect();
	assert!(!names.iter().any(|name| name == "Household"));
}

#[test]
fn through_a_viewers_group_a_member_only_views() {
	let mut rng = TestRng::new("a viewers' group");
	let mut families = Families::new(&mut rng);
	let (household, family) = (families.household, families.family);
	let at = families.at;
	families
		.mona
		.add_group(family, household, MemberRole::Viewer, at, &mut rng)
		.expect("adds the group");
	families.at += 1_000;
	families.sync_all(3);
	assert_eq!(found(&families.sam, family, "album"), ["Wedding album"]);
	assert_eq!(
		families.sam.own_role(family).expect("reads"),
		MemberRole::Viewer
	);
	let at = families.at;
	note(&mut families.sam, family, "School photos", at, &mut rng).expect("writes locally");
	families.at += 1_000;
	families.sync_all(2);
	assert_eq!(
		found(&families.mona, family, "photos"),
		Vec::<String>::new()
	);
	assert_eq!(
		found(&families.gran, family, "photos"),
		Vec::<String>::new()
	);
}

#[test]
fn a_group_joins_a_space_only_once_an_admin_of_the_group_agrees() {
	let mut rng = TestRng::new("an agreement");
	let mut families = Families::new(&mut rng);
	let (household, family) = (families.household, families.family);
	// Fred, an admin of the family and an editor in the household, adds the household.
	let mut fred = user_library("Fred", "phone", &mut rng);
	let at = families.at;
	invite_member(
		&mut families.mona,
		(family, MemberRole::Admin),
		&mut fred,
		at,
	);
	invite_member(
		&mut families.mona,
		(household, MemberRole::Editor),
		&mut fred,
		at + 2_000,
	);
	let mut at = sync_rounds(&mut families.mona, &mut fred, at + 4_000, 1);
	fred.add_group(family, household, MemberRole::Editor, at, &mut rng)
		.expect("adds the group");
	at = sync_rounds(&mut fred, &mut families.mona, at + 1_000, 1);
	families.at = at + 1_000;
	families.sync_all(2);
	// Nothing reaches Sam until Mona, the household's admin, agrees.
	assert!(!families.sam.spaces().contains(&family));
	let requests = families
		.mona
		.join_requests(household)
		.expect("lists the requests");
	assert_eq!(requests.len(), 1);
	assert_eq!(requests[0].space, family);
	assert_eq!(requests[0].name.as_deref(), Some("Family"));
	assert!(!requests[0].agreed);
	// Sam, an editor in the household, cannot agree; Mona can.
	let at = families.at;
	assert!(matches!(
		families.sam.agree_to_join(household, family, at, &mut rng),
		Err(NodeError::AdminsOnly(_))
	));
	families
		.mona
		.agree_to_join(household, family, at, &mut rng)
		.expect("agrees");
	families.at += 1_000;
	families.sync_all(3);
	assert!(families.sam.spaces().contains(&family));
	assert_eq!(found(&families.sam, family, "album"), ["Wedding album"]);
}

#[test]
fn removing_someone_from_a_group_takes_them_out_of_its_spaces_with_a_new_key() {
	let mut rng = TestRng::new("a removal from a group");
	let mut families = Families::new(&mut rng);
	let (household, family) = (families.household, families.family);
	let at = families.at;
	families
		.mona
		.add_group(family, household, MemberRole::Editor, at, &mut rng)
		.expect("adds the group");
	families.at += 1_000;
	families.sync_all(3);
	let key_before = families.mona.space_key_numbers(family).expect("reads").1;
	// Mona removes Sam from the household: the family gets a new key, which Sam never gets,
	// and what Sam writes after counts for nothing.
	let sam = families
		.mona
		.find_member(household, "Sam")
		.expect("a member");
	let at = families.at;
	families
		.mona
		.remove_member(household, sam, at, &mut rng)
		.expect("removes");
	families.at += 1_000;
	families.sync_all(2);
	let key_after = families.mona.space_key_numbers(family).expect("reads").1;
	assert!(key_after > key_before, "a new key after the departure");
	let (held, _) = families.sam.space_key_numbers(family).expect("reads");
	assert!(!held.contains(&key_after));
	let at = families.at;
	let _ = note(&mut families.sam, family, "After the removal", at, &mut rng);
	families.at += 1_000;
	families.sync_all(2);
	assert_eq!(
		found(&families.mona, family, "removal"),
		Vec::<String>::new()
	);
	assert_eq!(
		found(&families.gran, family, "removal"),
		Vec::<String>::new()
	);
	// Notes added after reach Gran, not Sam.
	let at = families.at;
	note(
		&mut families.mona,
		family,
		"Christmas card list",
		at,
		&mut rng,
	)
	.expect("adds");
	families.at += 1_000;
	families.sync_all(2);
	assert_eq!(
		found(&families.gran, family, "christmas"),
		["Christmas card list"]
	);
	assert_eq!(
		found(&families.sam, family, "christmas"),
		Vec::<String>::new()
	);
}

#[test]
fn withdrawing_a_group_takes_its_members_out_of_the_space() {
	let mut rng = TestRng::new("a withdrawal");
	let mut families = Families::new(&mut rng);
	let (household, family) = (families.household, families.family);
	let at = families.at;
	families
		.mona
		.add_group(family, household, MemberRole::Editor, at, &mut rng)
		.expect("adds the group");
	families.at += 1_000;
	families.sync_all(3);
	let at = families.at;
	families
		.mona
		.withdraw_group(household, family, at, &mut rng)
		.expect("withdraws");
	families.at += 1_000;
	families.sync_all(2);
	let at = families.at;
	let _ = note(
		&mut families.sam,
		family,
		"After the withdrawal",
		at,
		&mut rng,
	);
	families.at += 1_000;
	families.sync_all(2);
	assert_eq!(
		found(&families.mona, family, "withdrawal"),
		Vec::<String>::new()
	);
	let groups = families.mona.space_groups(family).expect("lists");
	assert!(!groups[0].agreed);
}

#[test]
fn a_group_holds_no_entities_and_is_never_an_admin() {
	let mut rng = TestRng::new("no entities");
	let mut families = Families::new(&mut rng);
	let (household, family) = (families.household, families.family);
	let at = families.at;
	assert!(matches!(
		note(&mut families.mona, household, "A note", at, &mut rng),
		Err(NodeError::GroupHoldsNoData)
	));
	assert!(matches!(
		families
			.mona
			.add_group(family, household, MemberRole::Admin, at, &mut rng),
		Err(NodeError::GroupAsAdmin)
	));
	// Gran, a viewer of the family and no member of the household, adds nothing.
	assert!(
		families
			.gran
			.add_group(family, household, MemberRole::Editor, at, &mut rng)
			.is_err()
	);
}

#[test]
fn an_entity_typed_as_a_group_makes_no_space_a_group() {
	let mut rng = TestRng::new("no group by type");
	let mut families = Families::new(&mut rng);
	let family = families.family;
	let at = families.at;
	families
		.mona
		.create_entity(
			family,
			&[TypeName::from_static("org.nibkeep.group")],
			vec![(
				"org.nibkeep.name".parse().expect("a field"),
				Value::Name(Name::new("Not a group")),
			)],
			at,
			&mut rng,
		)
		.expect("adds");
	assert!(!families.mona.is_group(family).expect("reads"));
	note(
		&mut families.mona,
		family,
		"Still a space",
		at + 100,
		&mut rng,
	)
	.expect("a space holds entities");
}

#[test]
fn a_groups_record_is_never_made_an_admin_and_an_admin_takes_the_group_out() {
	let mut rng = TestRng::new("a group's record");
	let mut families = Families::new(&mut rng);
	let (household, family) = (families.household, families.family);
	let at = families.at;
	let record = families
		.mona
		.add_group(family, household, MemberRole::Editor, at, &mut rng)
		.expect("adds the group");
	assert!(matches!(
		families
			.mona
			.give_role(family, record, MemberRole::Admin, at + 100, &mut rng),
		Err(NodeError::GroupAsAdmin)
	));
	families.at += 1_000;
	families.sync_all(3);
	assert!(families.sam.spaces().contains(&family));
	let at = families.at;
	families
		.mona
		.remove_group(family, household, at, &mut rng)
		.expect("takes it out");
	families.at += 1_000;
	families.sync_all(2);
	let groups = families.mona.space_groups(family).expect("lists");
	assert_eq!(groups[0].role, MemberRole::None);
	let at = families.at;
	let _ = note(
		&mut families.sam,
		family,
		"After it was taken out",
		at,
		&mut rng,
	);
	families.at += 1_000;
	families.sync_all(2);
	assert_eq!(found(&families.mona, family, "taken"), Vec::<String>::new());
}

/// The family with the household in it as editors, synced.
fn household_in_family(rng: &mut TestRng) -> Families {
	let mut families = Families::new(rng);
	let (household, family) = (families.household, families.family);
	let at = families.at;
	families
		.mona
		.add_group(family, household, MemberRole::Editor, at, rng)
		.expect("adds the group");
	families.at += 1_000;
	families.sync_all(3);
	families
}

/// The role that a space's members, as a library lists them, give the member named `name`.
fn role_of(library: &Library, space: SpaceId, name: &str) -> Option<MemberRole> {
	library
		.members(space)
		.expect("lists")
		.into_iter()
		.find(|member| member.name.as_deref() == Some(name))
		.map(|member| member.role)
}

#[test]
fn a_member_through_a_group_made_direct_confirms_and_takes_the_role() {
	let mut rng = TestRng::new("made direct");
	let mut families = household_in_family(&mut rng);
	let family = families.family;
	// Through the household, Sam is an editor: he cannot give roles.
	assert!(matches!(
		families.sam.check_admin(family, "give roles"),
		Err(NodeError::AdminsOnly(_))
	));
	assert!(matches!(
		families.sam.confirm_direct(family, families.at, &mut rng),
		Err(NodeError::NoDirectRecord)
	));
	let sam = families
		.mona
		.find_group_member(family, "sam")
		.expect("finds Sam through the household");
	let at = families.at;
	families
		.mona
		.make_direct(family, sam, MemberRole::Admin, at, &mut rng)
		.expect("makes a record for Sam");
	families.at += 1_000;
	families.sync_all(1);
	let at = families.at;
	families
		.sam
		.confirm_direct(family, at, &mut rng)
		.expect("Sam confirms");
	families.at += 1_000;
	families.sync_all(2);
	assert_eq!(
		role_of(&families.mona, family, "Sam"),
		Some(MemberRole::Admin)
	);
	families
		.sam
		.check_admin(family, "give roles")
		.expect("Sam is an admin");
	let gran = families.sam.find_member(family, "Gran").expect("a member");
	let at = families.at;
	families
		.sam
		.give_role(family, gran, MemberRole::Editor, at, &mut rng)
		.expect("Sam gives Gran a role");
	families.at += 1_000;
	families.sync_all(2);
	assert_eq!(
		role_of(&families.mona, family, "Gran"),
		Some(MemberRole::Editor)
	);
}

#[test]
fn a_member_kept_out_stays_in_the_group_until_an_admin_lets_them_back() {
	let mut rng = TestRng::new("kept out");
	let mut families = household_in_family(&mut rng);
	let (household, family) = (families.household, families.family);
	let key_before = families.mona.space_key_numbers(family).expect("reads").1;
	let sam = families
		.mona
		.find_group_member(family, "Sam")
		.expect("finds Sam");
	let at = families.at;
	assert!(matches!(
		families.gran.keep_out(family, sam, at, &mut rng),
		Err(NodeError::AdminsOnly(_))
	));
	families
		.mona
		.keep_out(family, sam, at, &mut rng)
		.expect("keeps Sam out");
	families.at += 1_000;
	families.sync_all(2);
	let key_after = families.mona.space_key_numbers(family).expect("reads").1;
	assert!(key_after > key_before, "a new key after keeping him out");
	let (held, _) = families.sam.space_key_numbers(family).expect("reads");
	assert!(!held.contains(&key_after));
	let at = families.at;
	let _ = note(&mut families.sam, family, "Kept out", at, &mut rng);
	families.at += 1_000;
	families.sync_all(2);
	assert_eq!(found(&families.gran, family, "kept"), Vec::<String>::new());
	// He stays in the household.
	assert_eq!(
		role_of(&families.mona, household, "Sam"),
		Some(MemberRole::Editor)
	);
	// Let back in, he gets the new key, and writes again.
	let at = families.at;
	families
		.mona
		.let_in(family, sam, at, &mut rng)
		.expect("lets Sam back in");
	families.at += 1_000;
	families.sync_all(3);
	let (held, _) = families.sam.space_key_numbers(family).expect("reads");
	assert!(held.contains(&key_after));
	let at = families.at;
	note(&mut families.sam, family, "Back in", at, &mut rng).expect("Sam adds");
	families.at += 1_000;
	families.sync_all(2);
	assert_eq!(found(&families.gran, family, "back"), ["Back in"]);
}

#[test]
fn a_member_through_a_group_leaves_one_space_and_stays_in_the_group() {
	let mut rng = TestRng::new("leaving one space");
	let mut families = household_in_family(&mut rng);
	let (household, family) = (families.household, families.family);
	assert!(!families.sam.check_leave(family).expect("may leave"));
	let at = families.at;
	families
		.sam
		.leave(family, at, &mut rng)
		.expect("Sam leaves");
	families.at += 1_000;
	families.sync_all(2);
	let at = families.at;
	let _ = note(&mut families.sam, family, "After leaving", at, &mut rng);
	families.at += 1_000;
	families.sync_all(2);
	assert_eq!(
		found(&families.gran, family, "leaving"),
		Vec::<String>::new()
	);
	assert_eq!(
		role_of(&families.mona, household, "Sam"),
		Some(MemberRole::Editor)
	);
}

#[test]
fn removing_a_direct_member_who_is_in_through_a_group_keeps_them_out() {
	let mut rng = TestRng::new("removed and kept out");
	let mut families = household_in_family(&mut rng);
	let family = families.family;
	let sam = families
		.mona
		.find_group_member(family, "Sam")
		.expect("finds Sam");
	let at = families.at;
	let record = families
		.mona
		.make_direct(family, sam, MemberRole::Editor, at, &mut rng)
		.expect("makes a record for Sam");
	families.at += 1_000;
	families.sync_all(1);
	let at = families.at;
	families
		.sam
		.confirm_direct(family, at, &mut rng)
		.expect("Sam confirms");
	families.at += 1_000;
	families.sync_all(2);
	let at = families.at;
	families
		.mona
		.remove_member(family, record, at, &mut rng)
		.expect("removes Sam");
	families.at += 1_000;
	families.sync_all(2);
	let at = families.at;
	let _ = note(&mut families.sam, family, "Removed", at, &mut rng);
	families.at += 1_000;
	families.sync_all(2);
	assert_eq!(
		found(&families.gran, family, "removed"),
		Vec::<String>::new()
	);
}

#[test]
fn a_shared_group_with_one_admin_suggests_a_second() {
	let mut rng = TestRng::new("a second admin");
	let mut families = Families::new(&mut rng);
	let household = families.household;
	assert!(
		families
			.mona
			.suggests_second_admin(household)
			.expect("reads")
	);
	let sam = families
		.mona
		.find_member(household, "Sam")
		.expect("a member");
	let at = families.at;
	families
		.mona
		.give_role(household, sam, MemberRole::Admin, at, &mut rng)
		.expect("makes Sam an admin");
	assert!(
		!families
			.mona
			.suggests_second_admin(household)
			.expect("reads")
	);
}

/// Mona makes Sam, in the family through the household, a direct member with `role`, and Sam
/// confirms; returns his record.
fn make_sam_direct(families: &mut Families, role: MemberRole, rng: &mut TestRng) -> EntityId {
	let family = families.family;
	let sam = families
		.mona
		.find_group_member(family, "Sam")
		.expect("finds Sam");
	let at = families.at;
	let record = families
		.mona
		.make_direct(family, sam, role, at, rng)
		.expect("makes a record for Sam");
	families.at += 1_000;
	families.sync_all(1);
	let at = families.at;
	families
		.sam
		.confirm_direct(family, at, rng)
		.expect("Sam confirms");
	families.at += 1_000;
	families.sync_all(2);
	record
}

#[test]
fn a_direct_member_in_through_a_group_too_leaves_the_space_by_both() {
	let mut rng = TestRng::new("leaving by both");
	let mut families = household_in_family(&mut rng);
	let (household, family) = (families.household, families.family);
	make_sam_direct(&mut families, MemberRole::Editor, &mut rng);
	let at = families.at;
	families
		.sam
		.leave(family, at, &mut rng)
		.expect("Sam leaves");
	families.at += 1_000;
	families.sync_all(2);
	let at = families.at;
	let _ = note(&mut families.sam, family, "After leaving", at, &mut rng);
	families.at += 1_000;
	families.sync_all(2);
	assert_eq!(
		found(&families.gran, family, "leaving"),
		Vec::<String>::new()
	);
	assert_eq!(
		role_of(&families.mona, household, "Sam"),
		Some(MemberRole::Editor)
	);
}

#[test]
fn a_removed_direct_member_let_back_in_is_in_through_the_group_again() {
	let mut rng = TestRng::new("removed, let back in");
	let mut families = household_in_family(&mut rng);
	let family = families.family;
	let record = make_sam_direct(&mut families, MemberRole::Editor, &mut rng);
	let at = families.at;
	families
		.mona
		.remove_member(family, record, at, &mut rng)
		.expect("removes Sam");
	families.at += 1_000;
	families.sync_all(2);
	let sam = families
		.mona
		.find_group_member(family, "Sam")
		.expect("finds Sam in the household");
	let at = families.at;
	families
		.mona
		.let_in(family, sam, at, &mut rng)
		.expect("lets Sam back in");
	families.at += 1_000;
	families.sync_all(3);
	let at = families.at;
	note(
		&mut families.sam,
		family,
		"Back through the household",
		at,
		&mut rng,
	)
	.expect("Sam adds");
	families.at += 1_000;
	families.sync_all(2);
	assert_eq!(
		found(&families.gran, family, "household"),
		["Back through the household"]
	);
}

#[test]
fn removing_a_record_made_for_a_member_before_they_confirm_keeps_them_out() {
	let mut rng = TestRng::new("removed before confirming");
	let mut families = household_in_family(&mut rng);
	let family = families.family;
	let sam = families
		.mona
		.find_group_member(family, "Sam")
		.expect("finds Sam");
	let at = families.at;
	let record = families
		.mona
		.make_direct(family, sam, MemberRole::Admin, at, &mut rng)
		.expect("makes a record for Sam");
	families
		.mona
		.remove_member(family, record, at + 100, &mut rng)
		.expect("removes it");
	families.at += 1_000;
	families.sync_all(2);
	let at = families.at;
	let _ = note(&mut families.sam, family, "Still here?", at, &mut rng);
	families.at += 1_000;
	families.sync_all(2);
	assert_eq!(found(&families.gran, family, "still"), Vec::<String>::new());
}

/// How many changes each of the family's libraries keeps.
fn kept(families: &Families) -> [usize; 3] {
	[&families.mona, &families.sam, &families.gran]
		.map(|library| library.changes_kept().expect("counts"))
}

#[test]
fn syncing_with_a_group_in_a_space_settles() {
	let mut rng = TestRng::new("a group in a space settles");
	let mut families = household_in_family(&mut rng);
	let (household, family) = (families.household, families.family);
	families.sync_all(2);
	// Sam, an editor in the household, holds the family, and gives it to nobody: an entry
	// counts only from an admin of the group.
	assert!(families.sam.spaces().contains(&family));
	assert_eq!(
		families.sam.own_role(household).expect("reads"),
		MemberRole::Editor
	);
	let before = kept(&families);
	families.sync_all(3);
	families.at = sync_rounds(&mut families.sam, &mut families.gran, families.at, 2);
	assert_eq!(
		kept(&families),
		before,
		"a sync with nothing new adds no change"
	);
}

/// A member through a group whose secrets are unlocked states a key to receive the space's with
/// once, and an admin gives them the space's secrets, as they do a member of the space itself.
#[test]
fn a_member_through_a_group_states_the_key_for_the_spaces_secrets_once() {
	let mut rng = TestRng::new("secrets through a group");
	let mut families = Families::new(&mut rng);
	let (household, family) = (families.household, families.family);
	let at = families.at;
	let protected = NewProtection::Passphrase(
		"the secrets",
		PassphraseParams::new(64, 1, 1).expect("valid"),
	);
	for library in [&mut families.mona, &mut families.sam] {
		(library.set_up_secrets(&protected, at, &mut rng)).expect("sets up");
	}
	let at = at + 1_000;
	let mona = &mut families.mona;
	mona.add_group(family, household, MemberRole::Editor, at, &mut rng)
		.expect("adds the group");
	families.at = at + 1_000;
	families.sync_all(4);
	let before = kept(&families);
	families.sync_all(3);
	assert_eq!(kept(&families), before);

	// A first secret of the family's, for which Sam asks.
	let at = families.at;
	let mona = &mut families.mona;
	(mona.define_type(family, &login_type(), at, &mut rng)).expect("defines");
	let password: FieldName = "local.password".parse().expect("a field");
	let words = vec![(password.clone(), Value::Text("sesame".to_owned()))];
	let login = mona
		.create_entity(family, &[LOGIN], words, at + 100, &mut rng)
		.expect("creates");
	families.at += 1_000;
	families.sync_all(1);
	let record = |library: &Library| replica_record(family, own_key(library).id());
	let (its, theirs) = (record(&families.mona), record(&families.sam));
	let at = families.at;
	let sam = &mut families.sam;
	(sam.ask_for_space_secrets(family, its, at, &mut rng)).expect("asks");
	families.at += 1_000;
	families.sync_all(1);
	let at = families.at;
	let given = (families.mona).give_space_secrets(family, theirs, at, &mut rng);
	assert_eq!(given.expect("gives"), 1);
	families.at += 1_000;
	families.sync_all(2);
	let shown = (families.sam)
		.entity(family, login, crate::common::this_day())
		.expect("reads")
		.expect("held");
	let shown = shown.values(&password).iter().map(|value| &value.value);
	let shown: Vec<_> = shown.collect();
	assert_eq!(shown, [&Value::Text("sesame".to_owned())]);
	let before = kept(&families);
	families.sync_all(2);
	assert_eq!(kept(&families), before);
}

/// How Sam's part in the family ends in the tests of it.
#[derive(Clone, Copy, Debug)]
enum Ended {
	/// The household withdraws from the family.
	Withdrawn,
	/// The family's admin takes the household out of it.
	TakenOut,
	/// Sam is removed from the household.
	Removed,
}

/// Once a group left a space, or somebody left the group, the space has a new key at once, and
/// the devices that were in it through the group say that they are out and write nothing more
/// there, whatever changes in the group.
fn ends_once(how: Ended) {
	let mut rng = TestRng::new(&format!("in no more: {how:?}"));
	let mut families = household_in_family(&mut rng);
	let (household, family) = (families.household, families.family);
	let at = families.at;
	let mona = &mut families.mona;
	let (known, _) = families.sam.space_key_numbers(family).expect("reads");
	let (_, before) = mona.space_key_numbers(family).expect("reads");
	assert!(known.contains(&before));
	match how {
		Ended::Withdrawn => mona.withdraw_group(household, family, at, &mut rng),
		Ended::TakenOut => {
			let record = mona.space_groups(family).expect("lists")[0].record;
			mona.remove_member(family, record, at, &mut rng)
		}
		Ended::Removed => {
			let sam = mona.find_member(household, "Sam").expect("a member");
			mona.remove_member(household, sam, at, &mut rng)
		}
	}
	.expect("ends it");
	// What Mona writes next, before any sync, is under a key that Sam never had.
	let (_, after) = mona.space_key_numbers(family).expect("reads");
	assert!(!known.contains(&after));
	note(mona, family, "Christmas list", at + 100, &mut rng).expect("adds");
	families.at += 1_000;
	families.sync_all(2);
	assert_eq!(
		found(&families.gran, family, "christmas"),
		["Christmas list"]
	);
	assert!(families.sam.has_left(family).expect("reads"));
	let mut eve = user_library("Eve", "phone", &mut rng);
	let (at, role) = (families.at, (household, MemberRole::Viewer));
	invite_member(&mut families.mona, role, &mut eve, at);
	families.at += 1_000;
	families.sync_all(2);
	let before = kept(&families);
	families.sync_all(2);
	assert_eq!(kept(&families), before);
	let aside = families.sam.set_aside_in(family).expect("lists");
	assert_eq!(aside.len(), 0);
}

#[test]
fn a_group_that_withdraws_takes_its_members_out_at_once() {
	ends_once(Ended::Withdrawn);
}

#[test]
fn a_group_that_is_taken_out_takes_its_members_out_at_once() {
	ends_once(Ended::TakenOut);
}

#[test]
fn someone_removed_from_a_group_is_out_of_its_spaces_at_once() {
	ends_once(Ended::Removed);
}

/// An admin of a group who is in the space through it alone takes it out: a member of the space
/// states that there, as nothing that the admin's own devices state there counts any more, so
/// they state nothing.
#[test]
fn an_admin_who_withdraws_their_own_way_into_a_space_writes_nothing_there() {
	let mut rng = TestRng::new("an admin withdraws their own way");
	let mut families = household_in_family(&mut rng);
	let (household, family) = (families.household, families.family);
	let at = families.at;
	let mona = &mut families.mona;
	let sam = mona.find_member(household, "Sam").expect("a member");
	(mona.give_role(household, sam, MemberRole::Admin, at, &mut rng)).expect("sets");
	families.at += 1_000;
	families.sync_all(2);
	let mut other = pair_device(&mut families.sam, "an admin's other", "desk", &mut rng);
	families.at = sync_rounds(&mut families.sam, &mut other, families.at, 4);
	let at = families.at;
	(families.sam.withdraw_group(household, family, at, &mut rng)).expect("withdraws");
	families.at = sync_rounds(&mut families.sam, &mut other, at, 1);
	let before = [&families.sam, &other].map(|library| library.changes_kept().expect("counts"));
	families.at = sync_rounds(&mut families.sam, &mut other, families.at, 3);
	let after = [&families.sam, &other].map(|library| library.changes_kept().expect("counts"));
	assert_eq!(after, before);

	families.at = sync_rounds(&mut families.sam, &mut families.gran, families.at, 2);
	assert!(families.sam.has_left(family).expect("reads"));
	assert!(!families.gran.has_left(family).expect("reads"));
	let (known, _) = families.sam.space_key_numbers(family).expect("reads");
	let (_, after) = families.gran.space_key_numbers(family).expect("reads");
	assert!(!known.contains(&after));
}

/// A device that its person revokes loses, at once, the spaces that it is in through a group:
/// what the person writes next there is under a new key, and no replica syncs them with it.
#[test]
fn a_device_revoked_in_a_group_is_out_of_its_spaces_at_once() {
	let mut rng = TestRng::new("a phone in a space through a group");
	let mut families = household_in_family(&mut rng);
	let family = families.family;
	let mut lost = pair_device(&mut families.sam, "a lost phone", "lost", &mut rng);
	for _ in 0..4 {
		families.at = sync_rounds(&mut families.sam, &mut lost, families.at, 1);
		families.sync_all(1);
	}
	let (known, _) = lost.space_key_numbers(family).expect("reads");
	let (_, before) = families.sam.space_key_numbers(family).expect("reads");
	assert!(known.contains(&before));
	let key = own_key(&lost);
	let replicas = families.sam.replicas().expect("lists");
	let its = |replica: &&Replica| replica.signing.as_ref() == Some(&key);
	let record = replicas.iter().find(its).expect("listed").id;
	let at = families.at;
	(families.sam.revoke(&[record], at, &mut rng)).expect("revokes");
	let (_, after) = families.sam.space_key_numbers(family).expect("reads");
	assert!(!known.contains(&after));
	families.at += 1_000;
	families.sync_all(2);
	let wall = || at;
	for library in [&mut families.sam, &mut families.mona, &mut families.gran] {
		let shared = Syncing::new(library, &wall).spaces_with(&key.short());
		assert!(!shared.expect("tells").contains(&family));
	}
}

/// A device that its person revoked stays out of a space that the person leaves later: only the
/// person's own devices are told that they left.
#[test]
fn a_revoked_device_stays_out_of_a_space_that_its_person_leaves() {
	let mut rng = TestRng::new("revoked, and then left");
	let mut mona = user_library("Mona", "laptop", &mut rng);
	let mut sam = user_library("Sam", "desk", &mut rng);
	let mut at = now() + 100_000;
	let family = (mona.create_space("Family", at, &mut rng)).expect("makes it");
	invite_member(
		&mut mona,
		(family, MemberRole::Editor),
		&mut sam,
		at + 1_000,
	);
	at = sync_rounds(&mut mona, &mut sam, at + 3_000, 2);
	let mut lost = pair_device(&mut sam, "revoked, and then left", "lost", &mut rng);
	at = sync_rounds(&mut sam, &mut lost, at, 2);
	at = sync_rounds(&mut mona, &mut sam, at, 1);
	at = sync_rounds(&mut mona, &mut lost, at, 1);
	let key = own_key(&lost);
	let shares = |mona: &mut Library, key: &nibkeep_crypto::VerifyingKey| {
		let wall = move || at;
		let shared = Syncing::new(mona, &wall).spaces_with(&key.short());
		shared.expect("tells").contains(&family)
	};
	assert!(shares(&mut mona, &key));

	let replicas = sam.replicas().expect("lists");
	let its = |replica: &&Replica| replica.signing.as_ref() == Some(&key);
	let record = replicas.iter().find(its).expect("listed").id;
	sam.revoke(&[record], at, &mut rng).expect("revokes");
	let after = sync_rounds(&mut mona, &mut sam, at + 1_000, 1);
	assert!(!shares(&mut mona, &key));
	sam.leave(family, after, &mut rng).expect("leaves");
	sync_rounds(&mut mona, &mut sam, after + 1_000, 1);
	assert!(!shares(&mut mona, &key));
	assert!(shares(&mut mona, &own_key(&sam)));
}

/// What a library writes before it follows a group's new changes, so that a purge that comes to
/// count takes no other version, has the time that the change in the group was made at, not a
/// later one that the computer's clock said before it was put right.
#[test]
fn what_following_a_group_writes_has_the_time_of_the_change() {
	const HOUR: u64 = 60 * 60 * 1000;
	let mut rng = TestRng::new("a clock put right");
	let mut families = household_in_family(&mut rng);
	let (household, family) = (families.household, families.family);
	// A file in the family with versions that are read from each other.
	let folder = nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), "a clock put right");
	let path = folder.join("song.bin");
	let mut song = bytes(1, 100_000);
	let first = Hash::of(&song);
	std::fs::write(&path, &song).expect("writes");
	let at = families.at;
	let mona = &mut families.mona;
	let file = (mona.add_file(family, &path, at, &mut rng).expect("adds")).file;
	let out = nibkeep_testkit::empty_directory(env!("CARGO_TARGET_TMPDIR"), "a clock, checked out");
	let checked_out = (mona.checkout(family, file, &out, at + 1, &mut rng)).expect("checks out");
	for version in 2..6 {
		song.splice(50_000..50_000, *b"a new line");
		std::fs::write(&checked_out.path, &song).expect("edits");
		(mona.record_edits(family, checked_out.checkout, false, at + version, &mut rng))
			.expect("records");
	}
	families.at += 1_000;
	families.sync_all(3);
	// Mona removes Sam from the household. He purges the first version before he knows, and
	// Gran, who does not know either, passes it on.
	let sam = (families.mona.find_member(household, "Sam")).expect("a member");
	let at = families.at;
	(families.mona.remove_member(household, sam, at, &mut rng)).expect("removes");
	let first = Value::content(first);
	(families
		.sam
		.purge(family, file, &CONTENT, Some(&first), at, &mut rng))
	.expect("purges");
	families.at = sync_rounds(&mut families.sam, &mut families.gran, at + 1_000, 1);
	families.at = sync_rounds(&mut families.mona, &mut families.gran, families.at, 2);
	let set_aside = families.mona.set_aside_in(family).expect("lists");
	assert!(!set_aside.is_empty(), "the purge");
	// The computer's clock is ahead as a sync begins, and is then put right.
	let ahead = families.at + HOUR;
	drop(Syncing::new(&mut families.mona, &|| ahead));
	let own = own_key(&families.mona).id();
	let written = |mona: &mut Library| {
		let parcels = parcels(mona, family, ahead);
		(parcels.iter().map(|parcel| &parcel.change))
			.filter(|change| change.author() == own)
			.map(|change| change.timestamp().millis())
			.collect::<Vec<u64>>()
	};
	let before = written(&mut families.mona).len();
	let mut fred = user_library("Fred", "desktop", &mut rng);
	let at = families.at + 1_000;
	invite_member(
		&mut families.mona,
		(household, MemberRole::Editor),
		&mut fred,
		at,
	);
	let after = written(&mut families.mona);
	assert!(after.len() > before, "it writes in the family");
	let latest = after.into_iter().max().expect("it wrote");
	assert!(latest < at + HOUR / 2, "{} ms ahead", latest - at);
}

/// A removal from a group ends the person in a space that the group is in as soon as the
/// space's changes that say so come, before the sync is settled: the group's changes come
/// first, though its ID is the higher one. So a device that holds the end writes nothing more,
/// as the sync goes on, with a key that the person has.
#[test]
fn an_end_through_a_group_takes_effect_as_it_comes() {
	let mut rng = TestRng::new("out of a group with a purge");
	let mut families = household_in_family(&mut rng);
	let (household, family) = (families.household, families.family);
	assert!(family < household, "another seed has the group's ID higher");
	let sam = (families.mona.find_member(household, "Sam")).expect("a member");
	let at = families.at;
	(families.mona.remove_member(household, sam, at, &mut rng)).expect("removes");
	let held = parcels(&mut families.gran, family, at).len();
	let now = || at + 1_000;
	let (mut monas, mut grans) = pipes(families.mona.endpoint(), families.gran.endpoint());
	let (mona, gran) = (&mut families.mona, &mut families.gran);
	let synced = std::thread::scope(|scope| {
		let answered =
			scope.spawn(|| nibkeep_sync::respond(&mut grans, &mut Syncing::new(gran, &now)));
		let synced = nibkeep_sync::initiate(&mut monas, &mut Syncing::new(mona, &now));
		answered.join().expect("runs").expect("answers");
		synced.expect("syncs")
	});
	let order: Vec<SpaceId> = synced.spaces.iter().map(|synced| synced.space).collect();
	assert_eq!(order, [household, family]);
	assert!(
		parcels(&mut families.gran, family, at).len() > held,
		"the end came"
	);
	let waiting = families.gran.set_aside_in(family).expect("lists");
	assert!(waiting.is_empty(), "the end counts: {waiting:?}");
}

/// A device that went on writing in a group while its person was kept out of a space has many
/// anchors there that do not count. Once its person is let back in, its next sync anchors all
/// of the group's changes again, once.
#[test]
fn a_device_let_back_in_anchors_what_its_older_anchors_named() {
	let mut rng = TestRng::new("many anchors, let back in");
	let mut families = household_in_family(&mut rng);
	let (household, family) = (families.household, families.family);
	// Sam is an admin of the household, and Fred an editor there.
	let sam = (families.mona.find_member(household, "Sam")).expect("a member");
	let at = families.at;
	(families
		.mona
		.give_role(household, sam, MemberRole::Admin, at, &mut rng))
	.expect("gives it");
	let mut fred = user_library("Fred", "desktop", &mut rng);
	invite_member(
		&mut families.mona,
		(household, MemberRole::Editor),
		&mut fred,
		at + 1_000,
	);
	families.at += 3_000;
	families.at = sync_rounds(&mut families.mona, &mut fred, families.at, 3);
	families.sync_all(3);
	let own = own_key(&families.sam).id();
	let anchors = |sam: &mut Library, at: u64| {
		let aside: BTreeSet<ChangeId> = (sam.set_aside_in(family).expect("lists").iter())
			.map(|aside| aside.change)
			.collect();
		let written = (parcels(sam, family, at)
			.into_iter()
			.map(|parcel| parcel.change))
		.filter(|change| change.author() == own && change.kind() == Kind::Governing);
		let (aside, counting): (Vec<_>, Vec<_>) =
			(written.map(|change| change.id())).partition(|change| aside.contains(change));
		(aside.len(), counting.len())
	};
	let before = anchors(&mut families.sam, families.at);
	assert_eq!(before.0, 0, "all of his count");
	// Mona keeps Sam out of the family, lets him back in, and tells Gran alone.
	let kept_out = (families.mona.find_group_member(family, "Sam")).expect("finds Sam");
	let at = families.at;
	(families.mona.keep_out(family, kept_out, at, &mut rng)).expect("keeps Sam out");
	(families.mona.let_in(family, kept_out, at + 1_000, &mut rng)).expect("lets Sam back in");
	let mut at = sync_rounds(&mut families.mona, &mut families.gran, at + 1_000, 1);
	// Sam, who does not know, changes Fred's role in the household many times, and removes
	// him last. Nobody but him has these changes, so nobody else anchors them.
	let inside = (families.sam.find_member(household, "Fred")).expect("a member");
	for _ in 0..6 {
		for role in [MemberRole::Viewer, MemberRole::Editor] {
			(families
				.sam
				.give_role(household, inside, role, at, &mut rng))
			.expect("gives it");
			at += 1_000;
		}
	}
	(families.sam.remove_member(household, inside, at, &mut rng)).expect("removes Fred");
	note(&mut fred, family, "After Fred was removed", at, &mut rng).expect("Fred adds");
	// Gran's device tells his, and he anchors what no counting anchor names.
	at = sync_rounds(&mut families.sam, &mut families.gran, at, 2);
	let (aside, counting) = anchors(&mut families.sam, at);
	assert!(aside >= 13, "an anchor of each of his changes: {aside}");
	assert!(counting > before.1, "a new anchor");
	// So Fred is out of the family on Gran's device too, which has it from Sam's anchor alone.
	at = sync_rounds(&mut families.gran, &mut fred, at + 1_000, 1);
	assert_eq!(
		found(&families.gran, family, "removed"),
		Vec::<String>::new()
	);
	// And it anchors no more after.
	at = sync_rounds(&mut families.sam, &mut families.gran, at, 3);
	assert_eq!(anchors(&mut families.sam, at), (aside, counting));
}

/// The unlocker of the tests' libraries.
const UNLOCKER: Unlocker<'static> = Unlocker::Passphrase("battery staple");

/// Closes `library` and opens it again after `closed` ran on its folder.
fn while_closed<T>(library: &mut Option<Library>, closed: impl FnOnce(&Path) -> T) -> T {
	let folder = {
		let open = library.take().expect("open");
		open.library_directory().expect("a library").to_owned()
	};
	let result = closed(&folder);
	*library = Some(Library::open(&folder, &UNLOCKER).expect("opens"));
	result
}

/// Has a log's file say that the ordinary changes of `author` do not count, as rules that let
/// none of them count would leave them.
fn set_aside_changes_of(log: &rusqlite::Connection, author: &KeyId) {
	let aside = (log)
		.execute(
			"UPDATE changes SET status = 3 WHERE kind = 0 AND line IN
			 (SELECT line FROM lines JOIN authors ON a = author WHERE id = ?1)",
			[author.as_bytes().as_slice()],
		)
		.expect("sets aside");
	assert!(aside > 0);
}

#[test]
fn after_an_update_every_space_decides_again_which_changes_count() {
	let mut rng = TestRng::new("groups and an update");
	let mut families = household_in_family(&mut rng);
	let (household, family) = (families.household, families.family);
	families.sync_all(2);
	let at = families.at;
	note(&mut families.sam, family, "School photos", at, &mut rng).expect("Sam adds");
	families.at += 1_000;
	families.sync_all(2);
	// Gran's copies, as rules that let nothing of Sam's count would leave them.
	let spaces = [families.gran.personal_space(), household, family];
	let sam = own_key(&families.sam).id();
	let mut gran = Some(families.gran);
	let logs = while_closed(&mut gran, |folder| {
		spaces.map(|space| {
			let log = nibkeep_store::log_path(&replica_folder(folder), space);
			let connection = rusqlite::Connection::open(&log).expect("opens");
			(connection.execute("DELETE FROM rules", [])).expect("forgets the rules");
			if space == family {
				set_aside_changes_of(&connection, &sam);
			}
			let state = log.with_file_name("state.sqlite");
			std::fs::remove_file(state).expect("removes what is made from it");
			log
		})
	});
	let gran = gran.expect("open");
	assert_eq!(found(&gran, family, "photos"), ["School photos"]);
	drop(gran);
	for log in logs {
		let connection = rusqlite::Connection::open(log).expect("opens");
		let rules: u32 = (connection)
			.query_row("SELECT version FROM rules", [], |row| row.get(0))
			.expect("says by which rules");
		assert_eq!(rules, nibkeep_log::RULES);
	}
}

#[test]
fn a_space_that_cannot_decide_again_keeps_no_other_from_it() {
	let mut rng = TestRng::new("a space that cannot decide again");
	let mut families = household_in_family(&mut rng);
	let (household, family) = (families.household, families.family);
	families.sync_all(2);
	let at = families.at;
	note(&mut families.sam, family, "School photos", at, &mut rng).expect("Sam adds");
	families.at += 1_000;
	families.sync_all(2);
	let spaces = [families.gran.personal_space(), household, family];
	let sam = own_key(&families.sam).id();
	let mut gran = Some(families.gran);
	let logs = while_closed(&mut gran, |folder| {
		spaces.map(|space| {
			let log = nibkeep_store::log_path(&replica_folder(folder), space);
			let connection = rusqlite::Connection::open(&log).expect("opens");
			(connection.execute("DELETE FROM rules", [])).expect("forgets the rules");
			if space == family {
				set_aside_changes_of(&connection, &sam);
				// What it decides anew cannot be written, as on a disk that fails there.
				(connection)
					.execute_batch(
						"CREATE TRIGGER fails BEFORE UPDATE ON changes
						 BEGIN SELECT RAISE(ABORT, 'the disk fails'); END;",
					)
					.expect("fails from now on");
			}
			log
		})
	});
	let gran = gran.expect("open");
	assert!(gran.spaces().contains(&family), "the space itself opens");
	drop(gran);
	let decided = logs.map(|log| {
		let connection = rusqlite::Connection::open(log).expect("opens");
		(connection)
			.query_row("SELECT count(*) FROM rules", [], |row| row.get::<_, u32>(0))
			.expect("says whether it decided")
	});
	assert_eq!(decided, [1, 1, 0]);
}

/// What a record of `space` as a group names: its first change and its first key's hash, as a
/// replica that holds the space in `folder` knows them.
fn named_as_group(folder: &Path, space: SpaceId) -> GroupRef {
	let (replica, keys) = replica_keys(folder, &UNLOCKER, space);
	let path = nibkeep_store::log_path(&replica_folder(folder), space);
	let stored = nibkeep_store::StoredLog::open(&path, space, &keys, &replica.storage, 600_000, [])
		.expect("opens the log");
	let (_, first) = (keys.space_keys().find(|(epoch, _)| *epoch == 0)).expect("the first key");
	GroupRef {
		group: space,
		root: stored.log().root().expect("reads").expect("a first change"),
		key: nibkeep_crypto::key_hash(first),
	}
}

#[test]
fn a_space_that_a_member_of_another_calls_a_group_is_not_shared_with_them() {
	for role in [MemberRole::Viewer, MemberRole::Admin] {
		let mut rng = TestRng::new("not a group");
		let mut mona = user_library("Mona", "laptop", &mut rng);
		let mut max = user_library("Max", "phone", &mut rng);
		let at = now() + 100_000;
		let trip = mona.create_space("Trip", at, &mut rng).expect("makes");
		let diary = (mona.create_space("Diary", at + 100, &mut rng)).expect("makes");
		// A group of hers, which did not agree to join anything.
		let club = (mona.create_group("Club", at + 200, &mut rng)).expect("makes");
		let personal = mona.personal_space();
		invite_member(&mut mona, (trip, role), &mut max, at + 2_000);
		let at = sync_rounds(&mut mona, &mut max, at + 4_000, 2);
		let not_shared = [diary, club, personal];
		let (mut mona, mut max) = (Some(mona), Some(max));
		let named = while_closed(&mut mona, |folder| {
			not_shared.map(|space| named_as_group(folder, space))
		});
		while_closed(&mut max, |folder| {
			for (named, at) in named.into_iter().zip(at + 1_000..) {
				let record = EntityId::random(&mut rng);
				let (operations, _) = add_group(record, named, "editor", &mut rng);
				forge(folder, &UNLOCKER, (trip, operations), (None, at), &mut rng);
			}
		});
		let (mut mona, mut max) = (mona.expect("open"), max.expect("open"));
		let at = sync_rounds(&mut mona, &mut max, at + 2_000, 2);
		let theirs = own_key(&max);
		let wall = move || at;
		let shared = (Syncing::new(&mut mona, &wall).spaces_with(&theirs.short())).expect("tells");
		assert_eq!(shared, [trip], "{role:?}");
		for space in not_shared {
			let listed = mona.access_list(space, &[]).expect("lists");
			assert!(!listed.contains(&theirs.id()), "{role:?}");
		}
	}
}
