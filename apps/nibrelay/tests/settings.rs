//! What `nibrelay` takes: its version, and settings that do not hold.

use std::ffi::OsString;

use crate::{folder, run};

#[test]
fn it_tells_its_version() {
	let output = run(&["--version"], &[]);
	assert!(output.status.success());
	assert_eq!(
		String::from_utf8_lossy(&output.stdout),
		format!("nibrelay {}\n", env!("CARGO_PKG_VERSION"))
	);
}

#[test]
fn settings_that_do_not_hold_end_it_with_status_2() {
	let folder = folder("settings");
	let file = folder.join("file").into_os_string();
	let file = file.to_str().expect("a path in UTF-8");
	let host = ["--host", "relay.example.org"];
	for (arguments, says) in [
		(&[][..], "--host"),
		(&host[..], "--acme-cache"),
		(&[&host[..], &["--certificate", file]].concat()[..], "--key"),
		(&[&host[..], &["--key", file]].concat()[..], "--certificate"),
		(
			&[
				&host[..],
				&["--certificate", file, "--key", file, "--acme-cache", file],
			]
			.concat()[..],
			"--acme-cache",
		),
		(
			&[&host[..], &["--acme-cache", file, "--access", "listed"]].concat()[..],
			"--list",
		),
		(
			&[&host[..], &["--acme-cache", file, "--list", file]].concat()[..],
			"--access listed",
		),
		(
			&[&host[..], &["--acme-cache", file, "--access", "everyone"]].concat()[..],
			"everyone",
		),
		(
			&[&host[..], &["--acme-cache", file, "--rate", "4194304"]].concat()[..],
			"--rate",
		),
		(
			&[&host[..], &["--acme-cache", file, "--listen", "localhost"]].concat()[..],
			"--listen",
		),
	] {
		let output = run(arguments, &[]);
		let stderr = String::from_utf8_lossy(&output.stderr);
		assert_eq!(output.status.code(), Some(2), "{arguments:?}: {stderr}");
		assert!(stderr.contains(says), "{arguments:?}: {stderr}");
	}
	// The variables are checked alike.
	let output = run(
		&[],
		&[
			("NIBKEEP_RELAY_HOST", OsString::from("relay.example.org")),
			("NIBKEEP_RELAY_ACME_CACHE", OsString::from(file)),
			("NIBKEEP_RELAY_ACCESS", OsString::from("listed")),
		],
	);
	assert_eq!(output.status.code(), Some(2));
	assert!(String::from_utf8_lossy(&output.stderr).contains("--list"));
}

#[test]
fn a_host_that_is_no_dns_name_and_files_that_do_not_read_end_it_with_status_2() {
	let folder = folder("settings-host");
	let (certificate, key, _) =
		nibkeep_relay::testing::self_signed(&folder).expect("a certificate");
	let missing = folder.join("missing").into_os_string();
	let local = [
		"--listen",
		"127.0.0.1",
		"--https-port",
		"0",
		"--http-port",
		"0",
		"--quic-port",
		"0",
	];
	for (host, certificate, list, says) in [
		(
			"192.0.2.1",
			certificate.clone().into_os_string(),
			None,
			"\"192.0.2.1\" is not a host name that a relay can have",
		),
		("localhost", missing.clone(), None, "cannot read "),
		(
			"localhost",
			certificate.clone().into_os_string(),
			Some(missing.clone()),
			"cannot read the list ",
		),
	] {
		let mut variables = vec![
			("NIBKEEP_RELAY_HOST", OsString::from(host)),
			("NIBKEEP_RELAY_CERTIFICATE", certificate),
			("NIBKEEP_RELAY_KEY", key.clone().into_os_string()),
		];
		if let Some(list) = list {
			variables.extend([
				("NIBKEEP_RELAY_ACCESS", OsString::from("listed")),
				("NIBKEEP_RELAY_LIST", list),
			]);
		}
		let output = run(&local, &variables);
		let stderr = String::from_utf8_lossy(&output.stderr);
		assert_eq!(output.status.code(), Some(2), "{stderr}");
		assert!(stderr.contains(says), "{stderr}");
	}
}
