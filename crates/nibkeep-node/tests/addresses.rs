//! Where a replica's peers reach it over the Internet: the addresses that it states on its own
//! record in each space it holds, which count only where its own key states them
//! (`docs/spec/sync.md`, section 1).

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::common::devices::Devices;
use crate::common::holders::{
	A_WHILE, Stops, Told, caller, clock, hold, hold_alone_for, hold_for_a_while, paired, told,
	wait_until,
};
use crate::common::{invite_member, now, sync_in_memory, today, user_library};
use nibkeep_model::{Value, fields};
use nibkeep_net::{Network, Options};
use nibkeep_node::{
	Address, Addresses, Closed, Edit, HeldUntil, Library, MemberRole, NodeError, sync_with_others,
};
use nibkeep_testkit::{TestRng, free_port};

/// The NAS of [`Devices`], which states the addresses.
const NAS: usize = 0;

fn addresses(entries: &[&str]) -> Addresses {
	Addresses {
		direct: entries
			.iter()
			.map(|entry| entry.parse::<Address>().expect(entry))
			.collect(),
		relay: None,
	}
}

/// The addresses that a library reads of its one peer.
fn of_the_peer(library: &Library) -> Addresses {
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
	assert_eq!(
		of_the_peer(&devices.libraries[laptop]),
		Addresses::default()
	);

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
		.state_addresses(&Addresses::default(), at, &mut devices.rng)
		.expect("takes them away");
	assert_eq!(cleared, 1);
	devices.sync(NAS, laptop);
	assert_eq!(
		devices.libraries[NAS].own_addresses().expect("reads"),
		Addresses::default()
	);
	assert_eq!(
		of_the_peer(&devices.libraries[laptop]),
		Addresses::default()
	);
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
	assert_eq!(
		of_the_peer(&devices.libraries[laptop]),
		Addresses::default()
	);
	assert_eq!(
		devices.libraries[NAS].own_addresses().expect("reads"),
		Addresses::default()
	);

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
fn addresses_that_another_device_writes_over_are_stated_again_from_another_space() {
	let mut devices = Devices::new("addresses written over", true);
	let laptop = devices.pair("laptop", None);
	let at = devices.tick();
	devices.libraries[NAS]
		.create_space("Photos", at, &mut devices.rng)
		.expect("makes it");
	let stated = addresses(&["nas.example.org:53300"]);
	let at = devices.tick();
	let changed = devices.libraries[NAS]
		.state_addresses(&stated, at, &mut devices.rng)
		.expect("states");
	assert_eq!(changed, 2, "the personal space and Photos");
	devices.sync(NAS, laptop);
	assert_eq!(of_the_peer(&devices.libraries[laptop]), stated);
	let personal = devices.personal();
	let nas = devices.libraries[laptop]
		.replicas()
		.expect("lists")
		.into_iter()
		.find(|replica| !replica.this)
		.expect("the NAS")
		.id;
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
	// The NAS's statement in Photos stands; once the NAS has the write, it states its own
	// again in the personal space, and the laptop has that once they sync again.
	devices.sync(NAS, laptop);
	assert_eq!(
		devices.libraries[NAS].own_addresses().expect("reads"),
		stated
	);
	devices.sync(NAS, laptop);
	assert_eq!(of_the_peer(&devices.libraries[laptop]), stated);
	// Taken away, the empty statement stands everywhere, as the latest.
	let at = devices.tick();
	assert_eq!(
		devices.libraries[NAS]
			.state_addresses(&Addresses::default(), at, &mut devices.rng)
			.expect("takes them away"),
		2
	);
	devices.sync(NAS, laptop);
	assert_eq!(
		of_the_peer(&devices.libraries[laptop]),
		Addresses::default()
	);
	assert_eq!(
		devices.libraries[NAS].own_addresses().expect("reads"),
		Addresses::default()
	);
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

/// Has the desk state `entries` as its addresses, and the laptop read them.
fn state_on_the_desk(laptop: &Closed, desk: &Closed, entries: &[&str]) {
	let mut rng = TestRng::new("stating on the desk");
	let mut laptop = laptop.open().expect("opens");
	let mut desk = desk.open().expect("opens");
	desk.state_addresses(&addresses(entries), clock(), &mut rng)
		.expect("states");
	let (first, second) = sync_in_memory(&mut laptop, &mut desk, clock() + 1_000, (0, 1));
	first.expect("syncs");
	second.expect("syncs");
	assert_eq!(of_the_peer(&laptop), addresses(entries));
}

/// Syncs the laptop once with the others, over an endpoint that finds nobody on the
/// network and takes no connections: what came of its sync with the desk.
fn laptop_syncs(laptop: &Closed) -> Result<(usize, usize), NodeError> {
	let (mut library, network) = caller(laptop);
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
	synced.remove(0).synced.map(|synced| {
		synced
			.spaces
			.iter()
			.fold((0, 0), |(received, sent), space| {
				(received + space.received.changes, sent + space.sent.changes)
			})
	})
}

#[test]
fn a_device_that_does_not_find_another_on_its_network_syncs_at_its_address() {
	let devices = paired("reached at an address");
	let port = free_port();
	let closed = std::iter::repeat_with(free_port)
		.find(|other| *other != port)
		.expect("another port");
	// A name that does not resolve, an address where nothing answers, then the desk's.
	state_on_the_desk(
		&devices.laptop,
		&devices.desk,
		&[
			"unresolvable.invalid:53300",
			&format!("127.0.0.1:{closed}"),
			&format!("127.0.0.1:{port}"),
		],
	);
	// Not reached while nothing answers there; away, not failed.
	let away = laptop_syncs(&devices.laptop);
	assert!(
		matches!(&away, Err(NodeError::NotReached { addresses, .. }) if addresses.contains("unresolvable.invalid:53300")),
		"{away:?}"
	);
	let stop = AtomicBool::new(false);
	let told_here = Told::default();
	std::thread::scope(|scope| {
		scope.spawn(|| hold(&devices.desk, port, &stop, &told_here));
		let _stops = Stops(&stop);
		wait_until("the holder starts", || told(&told_here, "started", ""));
		// The addresses are tried at once, so the dead ones before it hold nothing up.
		laptop_syncs(&devices.laptop).expect("syncs at the third address");
		wait_until("the desk answers", || told(&told_here, "answered", ""));
		stop.store(true, Ordering::SeqCst);
	});
}

#[test]
fn an_address_where_another_endpoint_answers_is_not_reached() {
	let devices = paired("another endpoint there");
	let port = free_port();
	state_on_the_desk(
		&devices.laptop,
		&devices.desk,
		&[&format!("127.0.0.1:{port}")],
	);
	// Another endpoint takes connections at the desk's address: TLS proves it is not the
	// desk's.
	let other = Network::start(
		&[7; 32],
		Options {
			discovery: false,
			port: Some(port),
			accept: true,
			direct: true,
		},
	)
	.expect("starts");
	assert_eq!(other.port(), Some(port));
	let wrong = laptop_syncs(&devices.laptop);
	assert!(
		matches!(&wrong, Err(NodeError::NotReached { .. })),
		"{wrong:?}"
	);
	assert!(
		other
			.accept(Some(Duration::ZERO))
			.expect("accepts")
			.is_none()
	);
}

#[test]
fn a_holder_for_a_while_connects_to_a_device_at_its_address_before_it_lets_go() {
	let devices = paired("for a while, an address");
	let port = free_port();
	state_on_the_desk(
		&devices.laptop,
		&devices.desk,
		&[&format!("127.0.0.1:{port}")],
	);
	let stop = AtomicBool::new(false);
	let (on_laptop, on_desk) = (Told::default(), Told::default());
	let (why, took) = std::thread::scope(|scope| {
		scope.spawn(|| hold(&devices.desk, port, &stop, &on_desk));
		let _stops = Stops(&stop);
		wait_until("the desk's holder starts", || told(&on_desk, "started", ""));
		hold_for_a_while(&devices.laptop, Vec::new(), A_WHILE, &on_laptop)
	});
	assert!(told(&on_laptop, "Synced(", "synced: Ok("), "{on_laptop:?}");
	assert_eq!(why, HeldUntil::Settled, "it was not alone");
	assert!(took < A_WHILE / 2, "let go once settled, after {took:?}");
}

/// However long its endpoint takes to start, as on a busy phone, a holder for a while counts as
/// alone only once it looked for others.
#[test]
fn a_holder_for_a_while_is_not_alone_before_it_looked_for_others() {
	let devices = paired("for a while, a slow start");
	let port = free_port();
	state_on_the_desk(
		&devices.laptop,
		&devices.desk,
		&[&format!("127.0.0.1:{port}")],
	);
	let stop = AtomicBool::new(false);
	let (on_laptop, on_desk) = (Told::default(), Told::default());
	let (why, _) = std::thread::scope(|scope| {
		scope.spawn(|| hold(&devices.desk, port, &stop, &on_desk));
		let _stops = Stops(&stop);
		wait_until("the desk's holder starts", || told(&on_desk, "started", ""));
		// It waits for nobody, so any start takes too long.
		hold_alone_for(
			Duration::ZERO,
			&devices.laptop,
			Vec::new(),
			A_WHILE,
			&on_laptop,
		)
	});
	assert!(told(&on_laptop, "Synced(", "synced: Ok("), "{on_laptop:?}");
	assert_eq!(why, HeldUntil::Settled);
}

#[test]
fn a_holder_for_a_while_that_reaches_nobody_at_an_address_was_alone() {
	let devices = paired("for a while, nobody at an address");
	// A name that does not resolve fails at once.
	state_on_the_desk(
		&devices.laptop,
		&devices.desk,
		&["unresolvable.invalid:53300"],
	);
	let on_laptop = Told::default();
	let (why, took) = hold_for_a_while(&devices.laptop, Vec::new(), A_WHILE, &on_laptop);
	assert!(told(&on_laptop, "Synced(", "NotReached"), "{on_laptop:?}");
	assert_eq!(why, HeldUntil::Alone);
	assert!(took < A_WHILE / 2, "let go after {took:?}");
}

#[test]
fn a_holder_connects_to_a_device_that_states_an_address_once_it_takes_the_role() {
	let devices = paired("holders at addresses");
	let (laptop_port, desk_port) = (free_port(), free_port());
	state_on_the_desk(
		&devices.laptop,
		&devices.desk,
		&[&format!("127.0.0.1:{desk_port}")],
	);
	let stop = AtomicBool::new(false);
	let (on_laptop, on_desk) = (Told::default(), Told::default());
	std::thread::scope(|scope| {
		scope.spawn(|| hold(&devices.desk, desk_port, &stop, &on_desk));
		let _stops = Stops(&stop);
		wait_until("the desk's holder starts", || told(&on_desk, "started", ""));
		scope.spawn(|| hold(&devices.laptop, laptop_port, &stop, &on_laptop));
		// Neither finds the other on the network; the laptop connects to the desk at its
		// address, as the desk states one and the laptop none.
		wait_until("the laptop syncs with the desk", || {
			told(&on_laptop, "Synced", "synced: Ok")
		});
		wait_until("the desk answers", || told(&on_desk, "answered", ""));
		stop.store(true, Ordering::SeqCst);
	});
	assert!(!told(&on_desk, "Synced", ""), "the desk connects to no one");
}
