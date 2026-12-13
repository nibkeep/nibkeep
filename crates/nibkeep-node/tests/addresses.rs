//! Where a replica's peers reach it over the Internet: the addresses that it states on its own
//! record in each space it holds, which count only where its own key states them
//! (`docs/spec/sync.md`, section 1).

use crate::common::devices::Devices;
use crate::common::{invite_member, now, sync_in_memory, today, user_library};
use nibkeep_model::{Value, fields};
use nibkeep_node::{Address, Edit, Library, MemberRole};
use nibkeep_testkit::TestRng;

/// The NAS of [`Devices`], which states the addresses.
const NAS: usize = 0;

fn addresses(entries: &[&str]) -> Vec<Address> {
	entries
		.iter()
		.map(|entry| entry.parse().expect(entry))
		.collect()
}

/// The addresses that a library reads of its one peer.
fn of_the_peer(library: &Library) -> Vec<Address> {
	let peers = library.peers().expect("lists");
	assert_eq!(peers.len(), 1, "{peers:?}");
	peers[0].addresses.clone()
}

fn sync_once(a: &mut Library, b: &mut Library, at: u64) -> u64 {
	let at = at + 1_000;
	let (first, second) = sync_in_memory(a, b, at, (0, 1));
	first.unwrap_or_else(|error| panic!("the first side syncs: {error}"));
	second.unwrap_or_else(|error| panic!("the second side syncs: {error}"));
	at
}

#[test]
fn a_device_states_its_addresses_and_its_other_devices_read_them() {
	let mut devices = Devices::new("addresses stated", true);
	let laptop = devices.pair("laptop", None);
	devices.sync(NAS, laptop);
	assert_eq!(of_the_peer(&devices.libraries[laptop]), []);

	let stated = addresses(&["nas.example.org:53300", "[2001:db8::7]:53300"]);
	let at = devices.tick();
	let changed = devices.libraries[NAS]
		.state_addresses(&stated, at, &mut devices.rng)
		.expect("states");
	assert_eq!(changed, 1, "the personal space alone");
	assert_eq!(
		devices.libraries[NAS].own_addresses().expect("reads"),
		stated
	);
	// The same again changes nothing.
	let at = devices.tick();
	let again = devices.libraries[NAS]
		.state_addresses(&stated, at, &mut devices.rng)
		.expect("states");
	assert_eq!(again, 0);
	devices.sync(NAS, laptop);
	assert_eq!(of_the_peer(&devices.libraries[laptop]), stated);
	let listed = devices.libraries[laptop].replicas().expect("lists");
	let nas = listed
		.iter()
		.find(|replica| !replica.this)
		.expect("the NAS");
	assert_eq!(nas.addresses, stated);

	// Taken away, they are gone everywhere.
	let at = devices.tick();
	let cleared = devices.libraries[NAS]
		.state_addresses(&[], at, &mut devices.rng)
		.expect("takes them away");
	assert_eq!(cleared, 1);
	devices.sync(NAS, laptop);
	assert_eq!(devices.libraries[NAS].own_addresses().expect("reads"), []);
	assert_eq!(of_the_peer(&devices.libraries[laptop]), []);
}

#[test]
fn addresses_that_another_device_states_for_it_count_for_nobody() {
	let mut devices = Devices::new("addresses of another", true);
	let laptop = devices.pair("laptop", None);
	devices.sync(NAS, laptop);
	let personal = devices.personal();
	let nas = devices.libraries[laptop]
		.replicas()
		.expect("lists")
		.into_iter()
		.find(|replica| !replica.this)
		.expect("the NAS")
		.id;
	// The laptop may write to its user's records, the NAS's too, but an address there
	// sends nobody anywhere.
	let at = devices.tick();
	let elsewhere = Edit::Set(
		fields::ADDRESS,
		vec![Value::Text("elsewhere.example.org:53300".to_owned())],
	);
	devices.libraries[laptop]
		.edit_entity(
			personal,
			nas,
			vec![elsewhere],
			&today(),
			at,
			&mut devices.rng,
		)
		.expect("writes");
	devices.sync(NAS, laptop);
	assert_eq!(of_the_peer(&devices.libraries[laptop]), []);
	assert_eq!(devices.libraries[NAS].own_addresses().expect("reads"), []);

	// What the NAS states replaces it, and counts.
	let stated = addresses(&["203.0.113.7:53300"]);
	let at = devices.tick();
	devices.libraries[NAS]
		.state_addresses(&stated, at, &mut devices.rng)
		.expect("states");
	devices.sync(NAS, laptop);
	assert_eq!(of_the_peer(&devices.libraries[laptop]), stated);
}

#[test]
fn a_member_reads_the_addresses_in_the_space_that_they_share() {
	let mut rng = TestRng::new("addresses in a space");
	let mut ada = user_library("Ada", "nas", &mut rng);
	let mut bea = user_library("Bea", "phone", &mut rng);
	let mut at = now() + 100_000;
	let stated = addresses(&["nas.example.org:53300"]);
	// Stated before the space is shared, so the space gets them as the role is taken.
	ada.state_addresses(&stated, at, &mut rng).expect("states");
	at += 1_000;
	let space = ada.create_space("Family", at, &mut rng).expect("makes it");
	at += 2_000;
	invite_member(&mut ada, (space, MemberRole::Viewer), &mut bea, at);
	at = sync_once(&mut ada, &mut bea, at + 1_000);
	// A viewer's device too states its own: on its own records.
	at += 1_000;
	let phone = addresses(&["phone.example.org:53301"]);
	assert_eq!(
		bea.state_addresses(&phone, at, &mut rng).expect("states"),
		2
	);
	at = sync_once(&mut ada, &mut bea, at + 1_000);
	assert_eq!(of_the_peer(&bea), stated);
	assert_eq!(of_the_peer(&ada), phone);
	// Ada's own record in the space states them too, as the personal space does.
	at += 1_000;
	assert_eq!(
		ada.state_addresses(&stated, at, &mut rng).expect("states"),
		0
	);
}
