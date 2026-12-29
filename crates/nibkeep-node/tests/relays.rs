//! Replicas that reach each other through the relay that one of them states, beside its
//! addresses (`docs/spec/sync.md`, section 1), and devices that pair, or join a space, through
//! the relay that a link names (sections 2 and 7): `nibrelay`'s server in this process, which
//! the endpoints trust as tests do. The endpoints here send nothing over IP themselves, so all
//! that they send goes through the relay.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::common::devices::Devices;
use crate::common::holders::{RELAYED, Stops, Told, clock, hold_relayed, paired, told, wait_until};
use crate::common::{TIMEOUT, library, protection, sync_in_memory, unique_folder, user_library};
use nibkeep_net::testing::{REACHES_RELAY, TestRelay};
use nibkeep_node::{
	Addresses, Closed, Entry, Joining, Library, Link, LinkKind, MemberRole, NetworkOptions,
	NodeError, PairingCode, Relay, keep_link_relay, sync_with_others,
};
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

#[test]
fn a_link_names_the_relay_given_or_its_own_or_that_of_the_other_devices() {
	let mut devices = Devices::new("links", true);
	let laptop = devices.pair("laptop", None);
	// Nothing to name.
	let none = devices.libraries[laptop].link_for(LinkKind::Pair, None);
	assert!(matches!(none, Err(NodeError::NoLink)), "{none:?}");
	// The relay given.
	let given: Relay = "https://given.example.org".parse().expect("a relay");
	let link = devices.libraries[laptop]
		.link_for(LinkKind::Pair, Some(given.clone()))
		.expect("names it");
	assert_eq!(link.endpoint, devices.libraries[laptop].endpoint());
	assert_eq!(link.addresses, addresses("https://given.example.org"));
	// The NAS's, newest of the other devices', once the laptop knows it.
	let at = devices.tick();
	devices.libraries[NAS]
		.state_addresses(
			&addresses("nas.example.org:53300 https://nas-relay.example.org"),
			at,
			&mut devices.rng,
		)
		.expect("states");
	devices.sync(NAS, laptop);
	let link = devices.libraries[laptop]
		.link_for(LinkKind::Invite, None)
		.expect("names it");
	// Not the NAS's addresses, which are not where the laptop is reached.
	assert_eq!(link.addresses, addresses("https://nas-relay.example.org"));
	assert_eq!(link.kind, LinkKind::Invite);
	// Its own, beside its own addresses, over the others'.
	let at = devices.tick();
	let own = addresses("laptop.example.org:53301 https://own.example.org:8443");
	devices.libraries[laptop]
		.state_addresses(&own, at, &mut devices.rng)
		.expect("states");
	let link = devices.libraries[laptop]
		.link_for(LinkKind::Pair, None)
		.expect("names it");
	assert_eq!(link.addresses, own);
	// And it reads back as it was shown.
	assert_eq!(link.to_string().parse::<Link>(), Ok(link));
}

/// Pairs `directory`'s new replica with `sponsor` through `relay`, which the sponsor's link
/// names: both endpoints send and take packets only through relays, so neither finds the
/// other on the network.
fn pair_through(
	sponsor: &mut Library,
	directory: &std::path::Path,
	relay: &TestRelay,
	rng: &mut TestRng,
) -> (
	Result<nibkeep_node::Paired, NodeError>,
	Result<nibkeep_node::Joined, NodeError>,
) {
	let code = PairingCode::generate(rng);
	let link = sponsor
		.link_for(LinkKind::Pair, Some(relay.url().parse().expect("a relay")))
		.expect("names the relay");
	let sponsor_network = sponsor.network(RELAYED).expect("starts");
	keep_link_relay(&sponsor_network, &link).expect("takes the relay");
	sponsor_network
		.wait_for_relay(REACHES_RELAY)
		.expect("reaches the relay");
	let shown: Link = link.to_string().parse().expect("reads");
	let joining = Joining::new("desk", "nib", rng).expect("names");
	let joiner_network = joining
		.network(NetworkOptions {
			accept: false,
			..RELAYED
		})
		.expect("starts");
	let mut sponsor_rng = TestRng::new(&format!("sponsor through {}", relay.url()));
	std::thread::scope(|scope| {
		let paired = scope.spawn(|| {
			nibkeep_node::pair(
				sponsor,
				&sponsor_network,
				&code,
				nibkeep_node::Showing::new(TIMEOUT),
				&|| clock(),
				&mut sponsor_rng,
			)
		});
		let joined = nibkeep_node::join_by_link(
			directory,
			joining,
			&joiner_network,
			(&code, &shown),
			&protection(),
			&|| clock(),
			rng,
		);
		(paired.join().expect("the sponsor ran"), joined)
	})
}

#[test]
fn a_device_pairs_through_the_relay_that_a_link_names() {
	let mut rng = TestRng::new("paired through a relay");
	let (_, mut laptop) = library("paired through a relay", &mut rng);
	let relay = TestRelay::start();
	let directory = nibkeep_testkit::empty_directory(
		env!("CARGO_TARGET_TMPDIR"),
		&unique_folder("desk paired through a relay"),
	);
	let (paired, joined) = pair_through(&mut laptop, &directory, &relay, &mut rng);
	let paired = paired.expect("pairs");
	let joined = joined.expect("joins");
	assert_eq!(paired.device, "desk");
	assert_eq!(joined.library.personal_space(), laptop.personal_space());
	assert!(joined.synced.spaces[0].received.changes > 0);
}

/// A relay that forwards for the listed alone: a holder that it does not list tells so.
#[test]
fn a_holder_tells_that_its_relay_does_not_forward_for_it() {
	let devices = paired("refused by its relay");
	let relay = TestRelay::listing(&[]);
	state_on_the_desk(&devices.laptop, &devices.desk, relay.url());
	let stop = AtomicBool::new(false);
	let on_desk = Told::default();
	std::thread::scope(|scope| {
		scope.spawn(|| hold_relayed(&devices.desk, &stop, &on_desk));
		let _stops = Stops(&stop);
		wait_until("the desk tells of the refusal", || {
			told(
				&on_desk,
				&format!("relay {}", relay.url()),
				"does not forward for this device: not listed on this relay",
			)
		});
		stop.store(true, Ordering::SeqCst);
	});
}

/// A new device whose link names a relay that does not list it, as with no guest pass or one
/// that expired, learns that the relay refused it, and not that the other device is away.
#[test]
fn a_link_whose_relay_refuses_the_new_device_says_so() {
	let mut rng = TestRng::new("refused by a link's relay");
	let (_, laptop) = library("refused by a link's relay", &mut rng);
	let relay = TestRelay::listing(&[laptop.endpoint()]);
	let code = PairingCode::generate(&mut rng);
	let link = laptop
		.link_for(LinkKind::Pair, Some(relay.url().parse().expect("a relay")))
		.expect("names it");
	let network = laptop.network(RELAYED).expect("starts");
	keep_link_relay(&network, &link).expect("takes it");
	network.wait_for_relay(REACHES_RELAY).expect("is listed");
	let directory = nibkeep_testkit::empty_directory(
		env!("CARGO_TARGET_TMPDIR"),
		&unique_folder("refused by a link's relay"),
	);
	let joining = Joining::new("desk", "nib", &mut rng).expect("names");
	let options = NetworkOptions {
		accept: false,
		..RELAYED
	};
	let joiner = joining.network(options).expect("starts");
	let refused = nibkeep_node::join_by_link(
		&directory,
		joining,
		&joiner,
		(&code, &link),
		&protection(),
		&|| clock(),
		&mut rng,
	)
	.err()
	.expect("is refused");
	assert!(
		matches!(&refused, NodeError::RelayRefused { relay: named, .. } if named == relay.url()),
		"{refused:?}"
	);
	assert!(!nibkeep_node::Library::exists(&directory));
	// So it is for one that has a library, and joins a space.
	let invited = laptop.link_for(
		LinkKind::Invite,
		Some(link.addresses.relay.expect("a relay")),
	);
	let mut guest = user_library("Bob", "phone", &mut rng);
	let guests = guest.network(options).expect("starts");
	let refused = nibkeep_node::join_space_by_link(
		&mut guest,
		&guests,
		(&code, &invited.expect("names it")),
		&|| clock(),
		&mut rng,
	);
	assert!(
		matches!(refused, Err(NodeError::RelayRefused { .. })),
		"{:?}",
		refused.err()
	);
}

#[test]
fn a_link_reaches_no_endpoint_but_its_own() {
	let mut rng = TestRng::new("a link to another");
	let (_, laptop) = library("a link to another", &mut rng);
	let relay = TestRelay::start();
	let code = PairingCode::generate(&mut rng);
	let mut link = laptop
		.link_for(LinkKind::Pair, Some(relay.url().parse().expect("a relay")))
		.expect("names it");
	// A link changed to name another endpoint, which nobody runs.
	link.endpoint[0] ^= 1;
	let network = laptop.network(RELAYED).expect("starts");
	keep_link_relay(&network, &link).expect("takes it");
	let directory = nibkeep_testkit::empty_directory(
		env!("CARGO_TARGET_TMPDIR"),
		&unique_folder("joining another"),
	);
	let joining = Joining::new("desk", "nib", &mut rng).expect("names");
	let joiner = joining
		.network(NetworkOptions {
			accept: false,
			..RELAYED
		})
		.expect("starts");
	let elsewhere = nibkeep_node::join_by_link(
		&directory,
		joining,
		&joiner,
		(&code, &link),
		&protection(),
		&|| clock(),
		&mut rng,
	);
	assert!(
		matches!(elsewhere, Err(NodeError::LinkNotReached { .. })),
		"{:?}",
		elsewhere.err()
	);
	assert!(!nibkeep_node::Library::exists(&directory));
	// An invitation's link does not pair.
	link.kind = LinkKind::Invite;
	let joining = Joining::new("desk", "nib", &mut rng).expect("names");
	let refused = nibkeep_node::join_by_link(
		&directory,
		joining,
		&joiner,
		(&code, &link),
		&protection(),
		&|| clock(),
		&mut rng,
	);
	assert!(
		matches!(
			refused,
			Err(NodeError::OtherLink {
				link: LinkKind::Invite
			})
		),
		"{:?}",
		refused.err()
	);
}

#[test]
fn a_user_joins_a_space_through_the_relay_that_a_link_names() {
	let mut rng = TestRng::new("joined through a relay");
	let mut admin = user_library("Ada", "laptop", &mut rng);
	let mut newcomer = user_library("Bob", "phone", &mut rng);
	let space = admin
		.create_space("Family", clock(), &mut rng)
		.expect("makes a space");
	let relay = TestRelay::start();
	let code = PairingCode::generate(&mut rng);
	// The admin's own relay, which its link names.
	admin
		.state_addresses(&addresses(relay.url()), clock(), &mut rng)
		.expect("states");
	let link = admin.link_for(LinkKind::Invite, None).expect("names it");
	assert_eq!(link.addresses, addresses(relay.url()));
	let admin_network = admin.network(RELAYED).expect("starts");
	admin_network
		.wait_for_relay(REACHES_RELAY)
		.expect("reaches its relay");
	let joiner_network = newcomer
		.network(NetworkOptions {
			accept: false,
			..RELAYED
		})
		.expect("starts");
	let mut admin_rng = TestRng::new("the admin through a relay");
	let (invited, joined) = std::thread::scope(|scope| {
		let invited = scope.spawn(|| {
			nibkeep_node::invite(
				&mut admin,
				&admin_network,
				&nibkeep_node::Invitation {
					space,
					role: MemberRole::Editor,
					person: None,
				},
				&code,
				&mut |_| true,
				nibkeep_node::Showing::new(TIMEOUT),
				&|| clock(),
				&mut admin_rng,
			)
		});
		let joined = nibkeep_node::join_space_by_link(
			&mut newcomer,
			&joiner_network,
			(&code, &link),
			&|| clock(),
			&mut rng,
		);
		(invited.join().expect("the admin ran"), joined)
	});
	assert_eq!(invited.expect("invites").user_name, "Bob");
	assert_eq!(joined.expect("joins").space, space);
}
