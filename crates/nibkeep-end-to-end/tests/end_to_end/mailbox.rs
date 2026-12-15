//! Two computers of the person's, never online together once they paired, sync through a
//! mailbox ([sync, section 8]) that `nibrelay --mailboxes` keeps, run on this computer: its
//! operator makes the link, the laptop opens the mailbox with it, the desktop learns of it as
//! it joins, and a change and a file go from the laptop to the desktop through it.
//!
//! [sync, section 8]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/sync.md#8-mailboxes

use std::fs;

use nibkeep_end_to_end::{EndToEnd, Relay, str};

use crate::common::pairing_alone;

#[test]
#[ignore = "end-to-end: cargo end-to-end"]
fn two_computers_never_online_together_sync_through_a_mailbox() {
	let test = EndToEnd::new("mailbox");
	let relay = test.relay_with_mailboxes();
	let link = relay.mailbox_link("1GiB");
	assert!(link.starts_with("nibkeep:mailbox/"), "{link}");
	let (laptop, desktop) = (test.device("laptop"), test.device("desktop"));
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
	let opened = laptop
		.nib(&["mailbox", "open", &link])
		.ok()
		.stdout_eq(str![[r#"
Opened the mailbox [ID] at [..], and put your personal space in it: it keeps files of up to 1 MiB until you release them, larger ones for 30 days at most.
Synced through your mailbox [ID] at [..]: sent 8 changes, received nothing.
Your other devices use it once they learn of it, at their next sync with this one. Put a shared space in it with nib mailbox add.

"#]]);
	let mailbox = opened
		.stdout
		.strip_prefix("Opened the mailbox ")
		.and_then(|rest| rest.split_once(' '))
		.expect("the mailbox's ID")
		.0
		.to_owned();

	// The desktop joins, and learns of the mailbox from the personal space; the two are never
	// online together after.
	let alone = pairing_alone();
	let mut pairing = laptop.start(&["device", "pair"]);
	let code = pairing.wait_for(r"\d\d-\d{3}-\d{3}");
	desktop
		.nib(&["init", "--join", &code, "--device", "desktop"])
		.ok();
	pairing.finish().ok();
	drop(alone);

	// The laptop leaves a change and a file in the mailbox, and the desktop takes them there.
	laptop.nib(&["new", "person", "name=Grace Hopper"]).ok();
	fs::write(laptop.library().join("report.txt"), "Quarterly report.\n").expect("writes");
	laptop.nib(&["file", "add", "report.txt"]).ok();
	laptop
		.nib(&["sync", "--wait", "0"])
		.ok()
		.stdout_eq(str![[r#"
Looking for your other devices…
nib on desktop: not found on the network.
Synced through your mailbox [ID] at [..]: sent 12 changes, 1 key, 1 file (51 bytes), received nothing.

"#]]);
	desktop
		.nib(&["sync", "--wait", "0"])
		.ok()
		.stdout_eq(str![[r#"
Looking for your other devices…
nib on laptop: not found on the network.
Synced through your mailbox [ID] at [..]: sent nothing, received 8 changes, 1 key, 1 file (51 bytes).

"#]]);
	desktop
		.nib(&["show", "Grace Hopper"])
		.ok()
		.stdout_eq(str![[r#"
Grace Hopper
  id                [ID]
  type              std.person
  org.nibkeep.name  Grace Hopper

"#]]);
	// The file came with the sync, so the checkout needs no other device.
	let out = desktop.folder().join("out");
	fs::create_dir(&out).expect("makes a folder");
	desktop
		.nib(&[
			"file",
			"checkout",
			"report.txt",
			out.to_str().expect("text"),
		])
		.ok()
		.stdout_eq(str![[r#"
Checked out report.txt to [ROOT]/desktop/out/report.txt

"#]]);
	assert_eq!(
		fs::read_to_string(out.join("report.txt")).expect("reads"),
		"Quarterly report.\n"
	);

	// Both list the mailbox as theirs, and its relay as a mailbox of two owner devices.
	for device in [&laptop, &desktop] {
		let listed = device.nib(&["mailbox", "list"]).ok().stdout_eq(str![[r#"
Your mailbox [ID] at [..]
  Personal: files of up to 1 MiB kept
  Synced [TIME]
  Uses [..] of 1 GiB; waits 30 days before it carries out an order

"#]]);
		assert!(listed.stdout.contains(&mailbox), "{listed}");
	}
	relay_lists(&relay, &mailbox);
}

/// That the relay lists one mailbox, `mailbox`, with one log, two owner devices and no order
/// open, as `nibrelay mailbox list` shows it to its operator.
fn relay_lists(relay: &Relay, mailbox: &str) {
	let listed = relay.mailbox_list();
	let rows: Vec<Vec<&str>> = listed
		.lines()
		.skip(1)
		.map(|row| row.split_whitespace().collect())
		.collect();
	assert_eq!(rows.len(), 1, "{listed}");
	assert_eq!(rows[0][0], mailbox, "{listed}");
	assert_eq!(rows[0][rows[0].len() - 3..], ["1", "2", "0"], "{listed}");
}
