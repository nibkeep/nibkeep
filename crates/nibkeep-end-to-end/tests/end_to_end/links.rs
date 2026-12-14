//! A device pairs, and a person in another house joins a space, through the link that the
//! device that shows the code shows beside it, which names a relay ([sync, section 2]): the
//! relay runs in the test's own process, with a certificate that `nib` trusts as a build with
//! debug assertions does, where `NIBKEEP_TEST_RELAY` names it ([Development: relays in tests]).
//!
//! [sync, section 2]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/sync.md#2-pairing
//! [Development: relays in tests]: https://github.com/nibkeep/nibkeep/blob/main/docs/Development.md#relays-in-tests

use nibkeep_end_to_end::{EndToEnd, str};
use nibkeep_net::testing::TestRelay;

use crate::common::pairing_alone;

#[test]
#[ignore = "end-to-end: cargo end-to-end"]
fn a_device_pairs_and_a_person_joins_a_space_through_a_link() {
	let relay = TestRelay::start();
	let test = EndToEnd::new("links");
	let certificate = test.folder().join("relay certificate.der");
	std::fs::write(&certificate, relay.certificate()).expect("writes");
	test.set_variable(
		"NIBKEEP_TEST_RELAY",
		format!("{} {}", relay.url(), certificate.display()),
	);
	let (laptop, desktop, bea) = (
		test.device("laptop"),
		test.device("desktop"),
		test.device("bea"),
	);
	for (device, name, computer) in [(&laptop, "Ada", "laptop"), (&bea, "Bea", "phone")] {
		device
			.nib(&[
				"init",
				"--name",
				name,
				"--device",
				computer,
				"--languages",
				"en",
			])
			.ok();
	}

	// The laptop shows a link to the relay given beside its code, which the desktop joins at.
	let alone = pairing_alone();
	let mut pairing = laptop.start(&["device", "pair", "--link", "--relay", relay.url()]);
	let code = pairing.wait_for(r"\d\d-\d{3}-\d{3}");
	let link = pairing.wait_for(r#"nibkeep:pair/[^"\s]+"#);
	desktop
		.nib(&[
			"init", "--join", &code, "--link", &link, "--device", "desktop",
		])
		.ok()
		.stdout_eq(str![[r#"
Connecting to the device that shows the code, where the link says…
Joined the library: sent nothing, received 11 changes.
Ada, on desktop, in [ROOT]/desktop/library
Personal: 7 entities, 11 changes

"#]]);
	pairing.finish().ok().stdout_eq(str![[r#"
On the new device, in the folder for the library, run:

    nib init --join [CODE] --link "[LINK]"

The code works for 10 minutes; 3 wrong tries end it. The link reaches this device from any network: give it as you like, and the code apart from it, such as by a call. Waiting…
Paired nib on desktop.
Synced with it: sent 11 changes, received nothing.

"#]]);
	// A link to pair does not join a space.
	bea.nib(&["space", "join", &code, "--link", &link])
		.fails()
		.stderr_eq(str![[r#"
nib: this is a link to add a device of yours, not to join a space: the new device joins the library with it

"#]]);
	drop(alone);

	// The laptop states the relay; its link to invite Bea names it, as Ada gives none.
	laptop
		.nib(&["device", "address", relay.url()])
		.ok()
		.stdout_eq(str![[r#"
Devices that do not find this device on their network reach it through the relay [RELAY].

"#]]);
	laptop.nib(&["space", "new", "Household"]).ok();
	let alone = pairing_alone();
	let mut inviting = laptop.start(&["space", "invite", "Household", "--link", "--yes"]);
	let code = inviting.wait_for(r"\d\d-\d{3}-\d{3}");
	let link = inviting.wait_for(r#"nibkeep:invite/[^"\s]+"#);
	assert!(link.contains("at=https://localhost:"), "{link}");
	bea.nib(&["space", "join", &code, "--link", &link])
		.ok()
		.stdout_eq(str![[r#"
Connecting to the device that shows the code, where the link says…
Joined Household as an editor; your other devices that take new spaces get it when they sync.
Synced with it: sent nothing, received [..] changes.

"#]]);
	inviting.finish().ok().stdout_eq(str![[r#"
On their device, in their library, run:

    nib space join [CODE] --link "[LINK]"

They join Household as an editor. The code works for 10 minutes; 3 wrong tries end it. The link reaches this device from any network: give it as you like, and the code apart from it, such as by a call. Waiting…
Household has one admin. So that it is never stuck without one, consider making them an admin too, with --role admin.
Added Bea to Household as an editor, on phone.
Synced with it: sent [..] changes, received nothing.

"#]]);
	drop(alone);
}
