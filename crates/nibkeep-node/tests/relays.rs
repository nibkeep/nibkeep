//! Replicas that reach each other through the relay that one of them states, beside its
//! addresses (`docs/spec/sync.md`, section 1): iroh's relay server in this process, which the
//! endpoints trust as tests do. The endpoints here send nothing over IP themselves, so all
//! that they send goes through the relay.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::common::devices::Devices;
use crate::common::holders::{RELAYED, Stops, Told, clock, hold_relayed, paired, told, wait_until};
use crate::common::sync_in_memory;
use nibkeep_net::testing::TestRelay;
use nibkeep_node::{Addresses, Closed, Entry, Library, NetworkOptions, sync_with_others};
use nibkeep_testkit::TestRng;

/// The NAS of [`Devices`], which states the addresses.
const NAS: usize = 0;

/// The addresses that `entries` give, separated by single spaces.
fn addresses(entries: &str) -> Addresses {
	let entries: Vec<Entry> = entries
		.split(' ')
		.map(|entry| entry.parse().expect(entry))
		.collect();
	Addresses::from_entries(entries).expect("at most four and one relay")
}

/// The addresses that a library reads of its one peer.
fn of_the_peer(library: &Library) -> Addresses {
	let peers = library.peers().expect("lists");
	assert_eq!(peers.len(), 1, "{peers:?}");
	peers[0].addresses.clone()
}

#[test]
fn a_device_states_a_relay_beside_its_addresses_and_its_other_devices_read_it() {
	let mut devices = Devices::new("relay stated", true);
	let laptop = devices.pair("laptop", None);
	let stated = addresses("nas.example.org:53300 https://relay.example.org:8443");
	let at = devices.tick();
	devices.libraries[NAS]
		.state_addresses(&stated, at, &mut devices.rng)
		.expect("states");
	assert_eq!(
		devices.libraries[NAS].own_addresses().expect("reads"),
		stated
	);
	devices.sync(NAS, laptop);
	assert_eq!(of_the_peer(&devices.libraries[laptop]), stated);
	// A relay alone, with no address.
	let relay = addresses("https://relay.example.org");
	let at = devices.tick();
	devices.libraries[NAS]
		.state_addresses(&relay, at, &mut devices.rng)
		.expect("states");
	devices.sync(NAS, laptop);
	let read = of_the_peer(&devices.libraries[laptop]);
	assert_eq!(read.direct, Vec::new());
	assert_eq!(read, relay);
}

/// Has the desk state `entries` as where it is reached, and the laptop read them.
fn state_on_the_desk(laptop: &Closed, desk: &Closed, entries: &str) {
	// Seeded by the entries, as another statement must take another ID.
	let mut rng = TestRng::new(&format!("the desk states {entries}"));
	let mut laptop = laptop.open().expect("opens");
	let mut desk = desk.open().expect("opens");
	desk.state_addresses(&addresses(entries), clock(), &mut rng)
		.expect("states");
	let (first, second) = sync_in_memory(&mut laptop, &mut desk, clock() + 1_000, (0, 1));
	first.expect("syncs");
	second.expect("syncs");
	assert_eq!(of_the_peer(&laptop), addresses(entries));
}

/// Syncs the laptop once with the others, over an endpoint that finds nobody on the network,
/// sends and takes packets only through relays, and takes no connections.
fn laptop_syncs_through_relays(laptop: &Closed) -> Result<(), nibkeep_node::NodeError> {
	let mut library = laptop.open().expect("opens");
	let network = library
		.network(NetworkOptions {
			accept: false,
			..RELAYED
		})
		.expect("starts");
	let mut rng = TestRng::new("the laptop syncs");
	let mut synced = sync_with_others(
		&mut library,
		&network,
		Duration::from_millis(200),
		&clock,
		&mut rng,
	)
	.expect("syncs with the others");
	assert_eq!(synced.len(), 1);
	synced.remove(0).synced.map(|_| ())
}

#[test]
fn two_devices_with_no_address_in_common_sync_through_the_relay_that_one_states() {
	let devices = paired("synced through a relay");
	let relay = TestRelay::start();
	state_on_the_desk(&devices.laptop, &devices.desk, relay.url());
	let stop = AtomicBool::new(false);
	let on_desk = Told::default();
	std::thread::scope(|scope| {
		scope.spawn(|| hold_relayed(&devices.desk, &stop, &on_desk));
		let _stops = Stops(&stop);
		wait_until("the desk reaches its relay", || {
			told(&on_desk, &format!("relay {}", relay.url()), "reached")
		});
		laptop_syncs_through_relays(&devices.laptop).expect("syncs through the relay");
		wait_until("the desk answers", || told(&on_desk, "answered", ""));
		stop.store(true, Ordering::SeqCst);
	});
}

#[test]
fn a_holder_follows_a_change_of_the_relay_that_it_states() {
	let devices = paired("relay followed");
	let (first, second) = (TestRelay::start(), TestRelay::start());
	state_on_the_desk(&devices.laptop, &devices.desk, first.url());
	let stop = AtomicBool::new(false);
	let on_desk = Told::default();
	std::thread::scope(|scope| {
		scope.spawn(|| hold_relayed(&devices.desk, &stop, &on_desk));
		let _stops = Stops(&stop);
		wait_until("the desk reaches its relay", || {
			told(&on_desk, &format!("relay {}", first.url()), "reached")
		});
		laptop_syncs_through_relays(&devices.laptop).expect("syncs through the first");
		// Another program on the desk states the other relay; the holder takes it once the
		// change comes in.
		state_on_the_desk(&devices.laptop, &devices.desk, second.url());
		wait_until("the desk reaches the other relay", || {
			told(&on_desk, &format!("relay {}", second.url()), "reached")
		});
		laptop_syncs_through_relays(&devices.laptop).expect("syncs through the other");
		stop.store(true, Ordering::SeqCst);
	});
}

#[test]
fn a_holder_connects_through_the_relay_of_a_device_that_it_does_not_find() {
	let devices = paired("holders through a relay");
	let relay = TestRelay::start();
	state_on_the_desk(&devices.laptop, &devices.desk, relay.url());
	let stop = AtomicBool::new(false);
	let (on_laptop, on_desk) = (Told::default(), Told::default());
	std::thread::scope(|scope| {
		scope.spawn(|| hold_relayed(&devices.desk, &stop, &on_desk));
		let _stops = Stops(&stop);
		wait_until("the desk reaches its relay", || {
			told(&on_desk, "relay", "reached")
		});
		scope.spawn(|| hold_relayed(&devices.laptop, &stop, &on_laptop));
		// The laptop states nothing, and has no relay of its own: it connects to the desk
		// through the desk's, as it takes the role.
		wait_until("the laptop syncs with the desk", || {
			told(&on_laptop, "Synced", "synced: Ok")
		});
		wait_until("the desk answers", || told(&on_desk, "answered", ""));
		stop.store(true, Ordering::SeqCst);
	});
	assert!(!told(&on_laptop, "relay", ""), "the laptop has no relay");
}
