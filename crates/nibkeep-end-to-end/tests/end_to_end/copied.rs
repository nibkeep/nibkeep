//! A password copied with `nib secret copy`, on a clipboard that is not the person's: it is
//! cleared after its time, or at Ctrl-C. Copied again in another terminal, it stays until the
//! second one's time, however the first one's ends.

use nibkeep_end_to_end::{Device, EndToEnd, Running, str};

/// The passphrase of the secrets.
const SECRETS: &str = "The secrets of the laptop in copied";
/// The password that is copied.
const PASSWORD: &str = "A password that goes to the clipboard";

/// `nib secret copy` at a terminal, once the password is on the clipboard, for so many seconds.
fn copying(laptop: &Device, seconds: &str) -> Running {
	let copy = ["secret", "copy", "Bank", "password"];
	let mut copying = laptop.start_at_terminal(&[&copy[..], &["--clear-after", seconds]].concat());
	copying.answer_unseen("Passphrase for secrets: ", SECRETS);
	copying.wait_for("Copied local.password of Bank");
	copying
}

#[test]
#[ignore = "end-to-end: cargo end-to-end"]
fn a_password_copied_twice_stays_until_the_second_copys_time() {
	let test = EndToEnd::new("copied");
	let laptop = test.device("laptop");
	laptop
		.nib(&["init", "--name", "Ada", "--device", "laptop"])
		.ok();
	laptop
		.nib(&["type", "add", "login", "title:text", "password:text:secret"])
		.ok();
	laptop.nib(&["new", "login", "title=Bank"]).ok();
	let mut setting = laptop.start_at_terminal(&["secret", "set", "Bank", "password"]);
	setting.answer_unseen(
		"The library's first secret. A passphrase for its secrets, not the library's: ",
		SECRETS,
	);
	setting.answer_unseen("The passphrase again: ", SECRETS);
	setting.answer_unseen("local.password: ", PASSWORD);
	setting.answer_unseen("local.password again: ", PASSWORD);
	setting.finish().ok();

	// Copied once, it goes after its time.
	copying(&laptop, "1").finish().ok().stdout_eq(str![[r#"
Copied local.password of Bank. The clipboard clears in 1 s; Ctrl+C clears it now.
Cleared the clipboard.

"#]]);

	// Copied in two terminals, it is the second's to clear: the first, whose time ends here
	// with Ctrl-C, leaves it.
	let mut first = copying(&laptop, "600");
	let mut second = copying(&laptop, "600");
	first.interrupt();
	first.finish().ok().stdout_eq(str![[r#"
Copied local.password of Bank. The clipboard clears in 600 s; Ctrl+C clears it now.
Something was copied since, which stays on the clipboard.

"#]]);
	second.interrupt();
	second.finish().ok().stdout_eq(str![[r#"
Copied local.password of Bank. The clipboard clears in 600 s; Ctrl+C clears it now.
Cleared the clipboard.

"#]]);
}
