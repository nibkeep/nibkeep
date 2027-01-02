//! Two computers of the person's, never online together once they paired, sync through a
//! mailbox ([sync, section 8]) that `nibrelay --mailboxes` keeps, run on this computer: its
//! operator makes the link, the laptop opens the mailbox with it, the desktop learns of it as
//! it joins, and the laptop names it to the mailbox as they pair; then a change goes from the
//! desktop to the laptop, and a change and a file from the laptop to the desktop, through it.
//!
//! [sync, section 8]: https://github.com/nibkeep/nibkeep/blob/main/docs/spec/sync.md#8-mailboxes

use std::fs;

use nibkeep_end_to_end::{Device, EndToEnd, Relay, str};

use crate::common::pairing_alone;

#[test]
#[ignore = "end-to-end: cargo end-to-end"]
fn two_computers_never_online_together_sync_through_a_mailbox() {
	let test = EndToEnd::new("mailbox");
	let relay = test.relay_with_mailboxes();
	let link = relay.mailbox_link("1GiB");
	assert!(link.starts_with("nibkeep:mailbox/"), "{link}");
	let (laptop, desktop) = (test.device("laptop"), test.device("desktop"));
	let mailbox = opened(&laptop, &link);

	// The desktop joins, and learns of the mailbox from the personal space; the two are never
	// online together after.
	let alone = pairing_alone();
	let mut pairing = laptop.start(&["device", "pair"]);
	let code = pairing.wait_for(r"\d\d-\d{3}-\d{3}");
	desktop
		.nib(&["init", "--join", &code, "--device", "desktop"])
		.ok();
	pairing.finish().ok().stdout_eq(str![[r#"
...
Paired nib on desktop.
Synced with it: sent 12 changes, received nothing.
Synced through your mailbox [ID] at [..]: sent [..], received nothing.

"#]]);
	drop(alone);

	// The desktop goes first: the laptop named it to the mailbox as it paired, so it leaves a
	// change there while the laptop is away, and the laptop takes it at its next sync.
	desktop.nib(&["new", "person", "name=Ada Lovelace"]).ok();
	desktop
		.nib(&["sync", "--wait", "0"])
		.ok()
		.stdout_eq(str![[r#"
Looking for your other devices…
nib on laptop: not found on the network.
Synced through your mailbox [ID] at [..]: sent [..], received [..].

"#]]);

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
Synced through your mailbox [ID] at [..]: sent [..] changes, 1 key, 1 file (51 bytes), received [..].

"#]]);
	laptop
		.nib(&["show", "Ada Lovelace"])
		.ok()
		.stdout_eq(str![[r#"
Ada Lovelace
...
"#]]);
	desktop
		.nib(&["sync", "--wait", "0"])
		.ok()
		.stdout_eq(str![[r#"
Looking for your other devices…
nib on laptop: not found on the network.
Synced through your mailbox [ID] at [..]: sent nothing, received [..] changes, 1 key, 1 file (51 bytes).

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

	both_list(&[&laptop, &desktop], &relay, &mailbox);
	counted_by_both(&laptop, &desktop);
}

/// That both devices count the mailbox as a copy of the report, once the laptop's person says
/// that it is kept away from home.
fn counted_by_both(laptop: &Device, desktop: &Device) {
	laptop
		.nib(&["mailbox", "mark", "--away"])
		.ok()
		.stdout_eq(str![[r#"
Your mailbox [ID] at [..] is kept away from home: the files that it keeps for good count as copies there, once your devices next sync with it. nib policy check shows them.

"#]]);
	for device in [laptop, desktop] {
		// The laptop's first sync sends the mark, and the account the sync after.
		device.nib(&["sync", "--wait", "0"]).ok();
		device.nib(&["sync", "--wait", "0"]).ok();
		let found = device.nib(&["file", "where", "report.txt"]).ok();
		assert!(found.stdout.contains("the mailbox at 127.0.0.1"), "{found}");
	}
}

/// Makes the laptop's library and opens the mailbox of `link` from it; returns the
/// mailbox's ID.
fn opened(laptop: &Device, link: &str) -> String {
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
		.nib(&["mailbox", "open", link])
		.ok()
		.stdout_eq(str![[r#"
Opened the mailbox [ID] at [..], and put your personal space in it: it keeps files of up to 1 MiB until you release them, larger ones for 30 days at most.
Synced through your mailbox [ID] at [..]: sent 8 changes, received nothing.
Your other devices use it once they learn of it, at their next sync with this one. Put a shared space in it with nib mailbox add.

"#]]);
	opened
		.stdout
		.strip_prefix("Opened the mailbox ")
		.and_then(|rest| rest.split_once(' '))
		.expect("the mailbox's ID")
		.0
		.to_owned()
}

/// That both `devices` list `mailbox` as theirs, and its relay as a mailbox of two owner
/// devices.
fn both_list(devices: &[&Device], relay: &Relay, mailbox: &str) {
	for device in devices {
		let listed = device.nib(&["mailbox", "list"]).ok().stdout_eq(str![[r#"
Your mailbox [ID] at [..]
  Personal: files of up to 1 MiB kept
  Synced [TIME]
  Uses [..] of 1 GiB; waits 30 days before it carries out an order
  Counts as no copy: if its relay is away from home, nib mailbox mark --away says so

"#]]);
		assert!(listed.stdout.contains(mailbox), "{listed}");
	}
	relay_lists(relay, mailbox);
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
