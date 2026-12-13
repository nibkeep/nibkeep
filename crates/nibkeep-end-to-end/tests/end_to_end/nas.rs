//! A NAS at home serves the person's library as a system service: it joins with a key file,
//! which `nib init --key-file` makes, and `nibsync --service` holds its sync role with no
//! keystore and no login session, until SIGTERM ends it, as the system's service manager
//! sends it ([technical design: syncing from login]). The laptop syncs with it both ways.
//!
//! [technical design: syncing from login]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#106-syncing-from-login

use nibkeep_end_to_end::{Device, EndToEnd, str};

use crate::common::pairing_alone;

/// The names of the people a device lists.
fn people(device: &Device) -> Vec<String> {
	device
		.nib(&["--json", "list", "person"])
		.ok()
		.json()
		.as_array()
		.expect("a list")
		.iter()
		.map(|person| person["name"].as_str().expect("a name").to_owned())
		.collect()
}

#[cfg(unix)]
#[test]
#[ignore = "end-to-end: cargo end-to-end"]
fn a_nas_joins_with_a_key_file_and_serves_the_library_as_a_service() {
	let test = EndToEnd::new("nas");
	let laptop = test.device("laptop");
	let nas = test.server("nas");
	let key = nas.key_file().expect("a server").to_str().expect("UTF-8");
	laptop
		.nib(&[
			"init",
			"--name",
			"Ada",
			"--device",
			"laptop",
			"--languages",
			"en",
		])
		.ok();

	// The NAS joins with a new key file, readable by its owner alone; nothing is asked.
	let alone = pairing_alone();
	let mut pairing = laptop.start(&["device", "pair"]);
	let code = pairing.wait_for(r"\d\d-\d{3}-\d{3}");
	nas.nib(&[
		"init",
		"--join",
		&code,
		"--device",
		"nas",
		"--key-file",
		key,
	])
	.ok()
	.stdout_eq(str![[r#"
Looking for the device that shows the code…
Joined the library: sent nothing, received 11 changes.
Ada, on nas, in [ROOT]/nas/library
Personal: 7 entities, 11 changes

"#]]);
	pairing.finish().ok();
	drop(alone);
	{
		use std::os::unix::fs::PermissionsExt;
		let mode = std::fs::metadata(key).expect("made").permissions().mode();
		assert_eq!(mode & 0o777, 0o600);
	}
	let written = std::fs::read_to_string(key).expect("reads");
	test.secret(written.trim_end());
	// It never replaces a key file.
	nas.nib(&["init", "--join", &code, "--key-file", key])
		.fails()
		.stderr_eq(str![[r#"
nib: the key file [ROOT]/nas/key is there already; nib makes a new one, and never replaces a file, which may unlock another library

"#]]);
	nas.nib(&["device", "mark", "nas", "--archive"]).ok();

	// The service holds the NAS's sync role, with the key file and the port of its
	// environment.
	let mut service = nas.start_nibsync(&["--service", "--library", "."]);
	service.wait_for_error(r"Taking connections at UDP port \d+\.");
	let listed = nas.nib(&["device", "list"]).ok();
	assert!(
		listed.stdout.contains("nibsync syncs this device."),
		"{listed}"
	);

	// A change on the laptop reaches the NAS, and one made on the NAS reaches the laptop.
	laptop.nib(&["new", "person", "name=Grace Hopper"]).ok();
	laptop.nib(&["sync"]).ok().stdout_eq(str![[r#"
Looking for your other devices…
Synced with nib on nas: sent 1 change, received 1 change.

"#]]);
	assert_eq!(people(&nas), ["Ada", "Grace Hopper"]);
	nas.nib(&["new", "person", "name=Alan Turing"]).ok();
	laptop.nib(&["sync"]).ok().stdout_eq(str![[r#"
Looking for your other devices…
Synced with nib on nas: sent nothing, received 1 change.

"#]]);
	assert_eq!(people(&laptop), ["Ada", "Alan Turing", "Grace Hopper"]);

	// SIGTERM ends it cleanly, and it lets go of the role.
	service.terminate();
	let ended = service.finish().ok().stdout_eq("");
	assert!(
		ended.stderr.starts_with("nibsync 0.") && ended.stderr.contains(" serves the library in "),
		"{ended}"
	);
	assert!(
		ended.stderr.contains("\nSynced with nib on laptop: "),
		"{ended}"
	);
	assert!(ended.stderr.ends_with("\nStopped.\n"), "{ended}");
	let listed = nas.nib(&["device", "list"]).ok();
	assert!(!listed.stdout.contains("syncs this device"), "{listed}");
}
