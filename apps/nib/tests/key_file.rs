//! `--key-file`: a file of a random key that `nib init` makes, readable by its owner alone,
//! which protects the library's keys as a passphrase does, for a server that nobody types
//! at, such as a NAS; never the library's secrets
//! ([technical design](https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#106-syncing-from-login)).

use std::path::{Path, PathBuf};

use crate::common::{Test, library};
use nibkeep_cli::CliError;

/// A path beside the test's library, with no file left there by an earlier run.
fn beside(test: &Test, name: &str) -> PathBuf {
	let path = test.here.parent().expect("a folder").join(format!(
		"{} {name}",
		test.here.file_name().expect("a name").to_string_lossy()
	));
	if let Err(error) = std::fs::remove_file(&path) {
		assert_eq!(error.kind(), std::io::ErrorKind::NotFound, "{error}");
	}
	path
}

fn text(path: &Path) -> &str {
	path.to_str().expect("UTF-8")
}

#[test]
fn init_makes_the_key_file_which_then_unlocks_the_library() {
	let mut test = Test::new("key file init");
	let key = beside(&test, "key");
	let started = test
		.nib(&["init", "--name", "Ada", "--key-file", text(&key)])
		.expect("starts");
	assert!(started.starts_with("Ada, on laptop, in "), "{started}");
	assert_eq!(test.asked, 0, "nothing is asked for, with no keystore");

	// 256 random bits, as 64 hexadecimal digits on a line.
	let written = std::fs::read_to_string(&key).expect("reads");
	let digits = written.strip_suffix('\n').expect("a line");
	assert_eq!(digits.len(), 64, "{written:?}");
	assert!(
		digits
			.chars()
			.all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)),
		"{written:?}"
	);
	#[cfg(unix)]
	{
		use std::os::unix::fs::PermissionsExt;
		let mode = std::fs::metadata(&key).expect("reads").permissions().mode();
		assert_eq!(mode & 0o777, 0o600, "readable by its owner alone");
	}

	assert!(
		test.nib(&["--key-file", text(&key), "status"])
			.expect("opens")
			.starts_with("Ada, on laptop, in ")
	);
	assert_eq!(test.asked, 0);
	// It is the passphrase of the library's keys, which a person never types.
	test.answer(&["correct horse"]);
	assert!(matches!(
		test.nib(&["status"]),
		Err(CliError::Node(nibkeep_node::NodeError::Keys(
			nibkeep_node::KeysError::WrongPassphrase
		)))
	));
	// Over a passphrase file, as one in the environment may name.
	let passphrase = beside(&test, "passphrase");
	nibkeep_testkit::write_private(&passphrase, "correct horse\n");
	test.nib(&[
		"--passphrase-file",
		text(&passphrase),
		"--key-file",
		text(&key),
		"status",
	])
	.expect("opens with the key file");
}

#[test]
fn a_file_that_is_there_is_never_replaced() {
	let mut test = Test::new("key file there");
	let key = beside(&test, "key");
	nibkeep_testkit::write_private(&key, "another library's key\n");
	let refused = test.nib(&["init", "--name", "Ada", "--key-file", text(&key)]);
	assert_eq!(
		refused.expect_err("refused").to_string(),
		format!(
			"the key file {} is there already; nib makes a new one, and never replaces a file, which may unlock another library",
			key.display()
		)
	);
	assert_eq!(
		std::fs::read_to_string(&key).expect("reads"),
		"another library's key\n"
	);
	assert!(!test.here.join(".nib").exists(), "nothing was started");
}

#[test]
fn a_key_file_that_protects_no_new_library_goes() {
	// Refused where a library is: the file made for it goes, so that a new try makes it.
	let mut test = library("key file not used");
	let key = beside(&test, "key");
	let refused = test.nib(&["init", "--name", "Ada", "--key-file", text(&key)]);
	assert!(
		matches!(
			refused,
			Err(CliError::Node(nibkeep_node::NodeError::Exists))
		),
		"{refused:?}"
	);
	assert!(!key.exists(), "the key file went");
	let joined = test.nib(&["init", "--join", "12-345-678", "--key-file", text(&key)]);
	assert!(
		matches!(joined, Err(CliError::Node(nibkeep_node::NodeError::Exists))),
		"{joined:?}"
	);
	assert!(!key.exists(), "the key file went");
}

#[test]
fn a_device_that_a_key_file_unlocks_never_holds_the_secrets() {
	let mut test = Test::new("key file secrets");
	let key = beside(&test, "key");
	let refused = test.nib(&[
		"init",
		"--join",
		"12-345-678",
		"--secrets",
		"--key-file",
		text(&key),
	]);
	assert!(
		matches!(refused, Err(CliError::KeyFileSecrets)),
		"{refused:?}"
	);
	assert!(!key.exists(), "no key file was made");
	assert_eq!(test.asked, 0, "no passphrase for the secrets was asked for");

	// Nor does a key file bring a library back, as a recovery may bring its secrets.
	let refused = test.nib(&["recovery", "restore", "--key-file", text(&key)]);
	assert!(
		matches!(refused, Err(CliError::KeyFileRecovery)),
		"{refused:?}"
	);
	assert!(!key.exists(), "no key file was made");

	// The key file opens the library, and the secrets' own passphrase their keys.
	test.nib(&["init", "--name", "Ada", "--key-file", text(&key)])
		.expect("starts");
	test.nib(&[
		"--key-file",
		text(&key),
		"type",
		"add",
		"login",
		"title:text",
		"password:text:secret",
	])
	.expect("adds the type");
	test.nib(&["--key-file", text(&key), "new", "login", "title=Bank"])
		.expect("adds the login");
	test.answer(&["tr0ub4dor", "tr0ub4dor", "hunter2", "hunter2"]);
	test.nib(&[
		"--key-file",
		text(&key),
		"secret",
		"set",
		"Bank",
		"password",
	])
	.expect("sets");
	assert_eq!(test.asked, 4, "the secrets' passphrase, and the value");
	let shown = test.nib(&[
		"--key-file",
		text(&key),
		"secret",
		"show",
		"Bank",
		"password",
	]);
	assert!(shown.is_err(), "{shown:?}");
	assert_eq!(
		test.asked, 5,
		"the secrets' passphrase was asked for all the same"
	);
}

#[test]
fn without_a_keystore_or_a_terminal_init_says_what_to_give() {
	let mut test = Test::new("key file no keystore");
	let refused = test.nib(&["init", "--name", "Ada"]);
	assert!(
		matches!(refused, Err(CliError::NoKeystoreToStart)),
		"{refused:?}"
	);
	let said = refused.expect_err("refused").to_string();
	assert!(
		said.starts_with("there is no platform keystore here for the library's keys")
			&& said.contains("--key-file")
			&& said.contains("--passphrase"),
		"{said}"
	);
	assert!(
		!test.here.join(".nib").exists()
			|| nibkeep_node::Library::protection(&test.here.join(".nib")).is_err(),
		"no library was made"
	);
	// At a terminal, it asks for a passphrase, as before.
	test.answer(&["correct horse", "correct horse"]);
	test.nib(&["init", "--name", "Ada"]).expect("starts");
	assert_eq!(test.asked, 3);
}
