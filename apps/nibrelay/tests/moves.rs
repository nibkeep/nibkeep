//! A relay's mailboxes with a bucket, and the operator's commands that back them up, move
//! one to another relay, and delete one: `nibrelay` with `--bucket` takes whole blobs there
//! as it runs, and refuses to start where its settings leave blobs out of reach.

use std::path::{Path, PathBuf};
use std::time::Instant;

use nibkeep_base::{Hash, MailboxId, SpaceId};
use nibkeep_crypto::Ed25519SigningKey;
use nibkeep_log::{Change, Draft, Kind, Parcel, Payload, SpaceKeys, WrappedBlobKey};
use nibkeep_relay::mailbox::{MailboxStore, Settings, endpoint_secret};
use nibkeep_relay::testing::FakeBucket;
use nibkeep_sync::mailbox::{Caller, MAILBOX_PORT, MailboxOffer, Mailboxes, Token, z_base_32};
use nibkeep_testkit::TestRng;
use nibkeep_time::Timestamp;

use crate::{Running, WAIT, folder, run};

/// A day, in milliseconds.
const DAY: u64 = 86_400_000;

fn text(path: &Path) -> String {
	path.to_str().expect("a path in UTF-8").to_owned()
}

/// The milliseconds since 1970 now.
fn now() -> u64 {
	u64::try_from(
		std::time::SystemTime::now()
			.duration_since(std::time::UNIX_EPOCH)
			.expect("after 1970")
			.as_millis(),
	)
	.expect("in 64 bits")
}

/// A mailbox that its owner device opened in the mailboxes of `folder`, as a relay started
/// there keeps them, with one log and a whole blob of each size: its ID, the log, and the
/// blobs' bytes and sealed hashes.
struct Filled {
	mailbox: MailboxId,
	space: SpaceId,
	blobs: Vec<(Vec<u8>, Hash)>,
}

fn fill(name: &str, folder: &Path, sizes: &[usize]) -> Filled {
	let mut rng = TestRng::new(name);
	let mut store = MailboxStore::open(folder, Settings::default()).expect("opens");
	let relay = Ed25519SigningKey::from_bytes(&endpoint_secret(folder).expect("a key"));
	let owner = rng.signing_key();
	let space = rng.space_id();
	let keys = SpaceKeys::new(0, rng.key());
	let mut draft = Draft::new([], Timestamp::new(now() - DAY, 0), Payload::default());
	draft.kind = Kind::Governing;
	let root: Parcel = Change::create(space, &keys, &owner, &draft, &mut rng);
	let mailbox = MailboxId::from_random_bytes(rng.bytes());
	let caller = Caller {
		mailbox,
		key: owner.short_key(),
		endpoint: [7; 32],
	};
	let token = Token::sign(&relay, mailbox, 1 << 30, now() + DAY);
	assert!(store.open(&token, &caller).expect("opens"));
	store
		.set_log(&caller, space, root.id(), &[])
		.expect("sets")
		.expect("takes");
	let mut blobs = Vec::new();
	for &size in sizes {
		let mut bytes = vec![0; size];
		for chunk in bytes.chunks_mut(32) {
			let random: [u8; 32] = rng.bytes();
			chunk.copy_from_slice(&random[..chunk.len()]);
		}
		let sealed = Hash::of(&bytes);
		store
			.receive_blob_key(&caller, space, sealed, wrapped(&mut rng))
			.expect("receives");
		let offer = MailboxOffer {
			sealed,
			size: size as u64,
			kept: true,
		};
		let mut rest = &bytes[..];
		assert!(
			store
				.receive_blob_from(&caller, space, &offer, 0, &mut rest)
				.expect("receives")
		);
		blobs.push((bytes, sealed));
	}
	Filled {
		mailbox,
		space,
		blobs,
	}
}

/// A wrapped key, which the relay cannot tell from a good one: random bytes.
fn wrapped(rng: &mut TestRng) -> WrappedBlobKey {
	use nibkeep_base::cbor::{self, ToCbor as _, Value};
	let nonce: [u8; 24] = rng.bytes();
	let ciphertext: [u8; 48] = rng.bytes();
	let value = Value::Array(vec![
		0_u8.to_cbor(),
		Value::Array(vec![
			1_u8.to_cbor(),
			Value::Bytes(nonce.to_vec()),
			Value::Bytes(ciphertext.to_vec()),
		]),
	]);
	cbor::from_slice(&cbor::encode(&value)).expect("a wrapped key")
}

/// The options that name the fake bucket, with its key in a file of `folder`.
fn bucket_options(fake: &FakeBucket, folder: &Path) -> Vec<String> {
	let keys = folder.join("bucket.keys");
	fake.write_keys(&keys).expect("writes");
	vec![
		"--bucket".to_owned(),
		fake.url(),
		"--bucket-region".to_owned(),
		fake.region().to_owned(),
		"--bucket-keys".to_owned(),
		text(&keys),
	]
}

/// `nibrelay mailbox` with these arguments: its status, standard output and standard error.
fn mailbox(arguments: &[&str]) -> (Option<i32>, String, String) {
	let output = run(&[&["mailbox"][..], arguments].concat(), &[]);
	(
		output.status.code(),
		String::from_utf8_lossy(&output.stdout).into_owned(),
		String::from_utf8_lossy(&output.stderr).into_owned(),
	)
}

/// Mailboxes of a relay that runs with the fake bucket, which took a mailbox's two whole
/// blobs, and holds another mailbox's in its folder.
struct Relay {
	folder: PathBuf,
	from: PathBuf,
	fake: FakeBucket,
	bucket: Vec<String>,
	running: MailboxStore,
	filled: Filled,
	later: Filled,
}

impl Relay {
	fn new(name: &str) -> Self {
		let folder = folder(name);
		let from = folder.join("from");
		let filled = fill(name, &from, &[70_000, 3_000]);
		let fake = FakeBucket::start().expect("a bucket");
		let bucket = bucket_options(&fake, &folder);
		let running = MailboxStore::open(&from, Settings::default()).expect("opens");
		running
			.use_bucket(fake.client().expect("a client"))
			.expect("takes it");
		let moved = running.move_to_bucket(&|| false).expect("moves");
		assert_eq!(moved.blobs, 2);
		let later = fill(&format!("{name}, later"), &from, &[1_000]);
		Self {
			folder,
			from,
			fake,
			bucket,
			running,
			filled,
			later,
		}
	}
}

#[test]
fn the_operator_backs_up_the_mailboxes_while_the_relay_runs() {
	let relay = Relay::new("moves-backup");
	let (folder, from, fake, filled) = (&relay.folder, &relay.from, &relay.fake, &relay.filled);
	let (bytes, sealed) = &filled.blobs[1];
	let from_text = text(from);
	// A backup while it runs: the database, the key and the folder's blob; the bucket keeps
	// the rest.
	let copy = folder.join("copy");
	let (status, _, said) = mailbox(&["backup", &text(&copy), "--mailboxes", &from_text]);
	assert_eq!(status, Some(0), "{said}");
	assert!(said.contains("1 files of blobs"), "{said}");
	assert!(said.contains("The bucket keeps 2 whole blobs"), "{said}");
	assert_eq!(
		endpoint_secret(&copy).expect("a key"),
		endpoint_secret(from).expect("a key")
	);
	let copied = MailboxStore::open(&copy, Settings::default()).expect("opens");
	copied
		.use_bucket(fake.client().expect("a client"))
		.expect("takes it");
	assert_eq!(
		copied
			.blob(filled.mailbox, filled.space, sealed)
			.expect("reads")
			.map(|(bytes, _)| bytes),
		Some(bytes.clone())
	);
	assert_eq!(copied.mailboxes().expect("lists").len(), 2);
	drop(copied);
	// Again into the same folder: refused, as it is not empty.
	let (status, _, said) = mailbox(&["backup", &text(&copy), "--mailboxes", &from_text]);
	assert_eq!(status, Some(2), "{said}");
	assert!(said.contains("not empty"), "{said}");
}

#[test]
fn the_operator_moves_a_mailbox_to_another_relay_and_deletes_it() {
	let relay = Relay::new("moves-commands");
	let (folder, fake, filled, later) = (&relay.folder, &relay.fake, &relay.filled, &relay.later);
	let bucket: Vec<&str> = relay.bucket.iter().map(String::as_str).collect();
	let running = &relay.running;
	let from_text = text(&relay.from);
	let mailbox_id = filled.mailbox.to_string();

	// An export needs the bucket, where its blobs are.
	let export = folder.join("export");
	let export_text = text(&export);
	let (status, _, said) = mailbox(&[
		"export",
		&mailbox_id,
		&export_text,
		"--mailboxes",
		&from_text,
	]);
	assert_eq!(status, Some(2), "{said}");
	assert!(said.contains("--bucket URL"), "{said}");
	let (status, _, said) = mailbox(
		&[
			&[
				"export",
				&mailbox_id,
				&export_text,
				"--mailboxes",
				&from_text,
			][..],
			&bucket,
		]
		.concat(),
	);
	assert_eq!(status, Some(0), "{said}");
	assert!(said.contains("2 blobs of 71 KiB"), "{said}");

	// Another relay imports it, and says how an owner device moves it there.
	let to = folder.join("to");
	drop(MailboxStore::open(&to, Settings::default()).expect("opens"));
	let key = Ed25519SigningKey::from_bytes(&endpoint_secret(&to).expect("a key"));
	let to_text = text(&to);
	let (status, _, said) = mailbox(&["import", &export_text, "--mailboxes", &to_text]);
	assert_eq!(status, Some(2), "{said}");
	assert!(said.contains("--host NAME"), "{said}");
	let (status, out, said) = mailbox(&[
		"import",
		&export_text,
		"--mailboxes",
		&to_text,
		"--host",
		"relay.example.org",
	]);
	assert_eq!(status, Some(0), "{said}");
	assert_eq!(
		out,
		format!(
			"nib mailbox move {mailbox_id} --to {}@relay.example.org:{MAILBOX_PORT}\n",
			z_base_32(key.verifying_key().as_bytes())
		)
	);
	assert!(said.contains("Imported the mailbox"), "{said}");
	// Its plan's issuer, the relay it left, is not taken here unless listed.
	assert!(said.contains("which this relay does not take"), "{said}");
	let taken = MailboxStore::open(&to, Settings::default()).expect("opens");
	for (bytes, sealed) in &filled.blobs {
		assert_eq!(
			taken
				.blob(filled.mailbox, filled.space, sealed)
				.expect("reads")
				.map(|(bytes, _)| bytes),
			Some(bytes.clone())
		);
	}
	drop(taken);

	// The relay it left deletes it, with its objects in the bucket.
	let (status, _, said) = mailbox(
		&[
			&["delete", &mailbox_id, "--mailboxes", &from_text][..],
			&bucket,
		]
		.concat(),
	);
	assert_eq!(status, Some(0), "{said}");
	assert_eq!(fake.objects().len(), 0, "{said}");
	let left: Vec<MailboxId> = running
		.mailboxes()
		.expect("lists")
		.into_iter()
		.map(|summary| summary.mailbox)
		.collect();
	assert_eq!(left, vec![later.mailbox]);
	let (status, _, said) = mailbox(&["delete", &mailbox_id, "--mailboxes", &from_text]);
	assert_eq!(status, Some(2), "{said}");
	assert!(said.contains("keeps no mailbox"), "{said}");
	// It takes it back no more.
	let (status, _, said) = mailbox(&[
		"import",
		&export_text,
		"--mailboxes",
		&from_text,
		"--at",
		"relay.example.org:53340",
	]);
	assert_eq!(status, Some(2), "{said}");
	assert!(said.contains("closed"), "{said}");
}

/// The arguments of a relay on this computer alone, at free ports, with a certificate of
/// its own, and with its mailboxes in `mailboxes`.
fn arguments(folder: &Path, mailboxes: &Path) -> Vec<String> {
	let (certificate, key, _) = nibkeep_relay::testing::self_signed(folder).expect("a certificate");
	[
		"--host",
		"localhost",
		"--listen",
		"127.0.0.1",
		"--https-port",
		"0",
		"--http-port",
		"0",
		"--quic-port",
		"0",
		"--mailbox-port",
		"0",
	]
	.into_iter()
	.map(str::to_owned)
	.chain([
		"--certificate".to_owned(),
		text(&certificate),
		"--key".to_owned(),
		text(&key),
		"--mailboxes".to_owned(),
		text(mailboxes),
	])
	.collect()
}

#[test]
fn a_relay_with_a_bucket_takes_whole_blobs_there_as_it_runs() {
	let folder = folder("moves-mover");
	let mailboxes: PathBuf = folder.join("mailboxes");
	fill("moves-mover", &mailboxes, &[5_000, 6_000]);
	let fake = FakeBucket::start().expect("a bucket");
	let arguments = [
		arguments(&folder, &mailboxes),
		bucket_options(&fake, &folder),
	]
	.concat();
	let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
	let mut running = Running::start(&arguments, &[]);
	let kept = running.line("It keeps mailboxes in ");
	assert!(
		kept.ends_with(&format!("Whole blobs go to the bucket {}.", fake.place())),
		"{kept}"
	);
	let deadline = Instant::now() + WAIT;
	while fake.objects().len() < 2 {
		assert!(
			Instant::now() < deadline,
			"the blobs did not go to the bucket"
		);
		std::thread::sleep(std::time::Duration::from_millis(50));
	}
	#[cfg(unix)]
	assert_eq!(running.signal("TERM"), Some(0));
	#[cfg(not(unix))]
	drop(running);
	// Nor with another bucket, as by a wrong prefix, where every read would find them lost.
	let other = FakeBucket::start().expect("a bucket");
	let elsewhere = folder.join("elsewhere");
	std::fs::create_dir_all(&elsewhere).expect("a folder");
	let wrong = [
		arguments
			.iter()
			.take_while(|argument| **argument != "--bucket")
			.map(|argument| (*argument).to_owned())
			.collect(),
		bucket_options(&other, &elsewhere),
	]
	.concat();
	let wrong: Vec<&str> = wrong.iter().map(String::as_str).collect();
	let output = run(&wrong, &[]);
	assert_eq!(output.status.code(), Some(2), "{output:?}");
	assert!(
		String::from_utf8_lossy(&output.stderr).contains("holds none of the objects"),
		"{output:?}"
	);
	// Without the bucket, its mailboxes' blobs are out of reach: it does not start.
	let without: Vec<&str> = arguments
		.iter()
		.take_while(|argument| **argument != "--bucket")
		.copied()
		.collect();
	let output = run(&without, &[]);
	assert_eq!(output.status.code(), Some(2), "{output:?}");
	assert!(
		String::from_utf8_lossy(&output.stderr).contains("keep 2 whole blobs in a bucket"),
		"{output:?}"
	);
}

#[test]
fn bucket_settings_that_do_not_hold_end_it_with_status_2() {
	let folder = folder("moves-settings");
	let mailboxes = folder.join("mailboxes");
	let fake = FakeBucket::start().expect("a bucket");
	let relay = arguments(&folder, &mailboxes);
	let keys = folder.join("bucket.keys");
	fake.write_keys(&keys).expect("writes");
	let wrong = folder.join("wrong.keys");
	fake.write_keys(&wrong).expect("writes");
	let id = std::fs::read_to_string(&wrong).expect("reads");
	let id = id.lines().next().expect("an ID").to_owned();
	std::fs::write(&wrong, format!("{id}\nnot-the-secret\n")).expect("writes");
	let open = folder.join("open.keys");
	fake.write_keys(&open).expect("writes");
	#[cfg(unix)]
	{
		use std::os::unix::fs::PermissionsExt as _;
		std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o644)).expect("sets");
	}
	let url = fake.url();
	let keys_text = text(&keys);
	let wrong_text = text(&wrong);
	let open_text = text(&open);
	let mut cases: Vec<(Vec<&str>, &str)> = vec![
		(vec!["--bucket", &url], "--bucket-keys FILE"),
		(vec!["--bucket-keys", &keys_text], "goes with --bucket URL"),
		(
			vec![
				"--bucket",
				"http://s3.example.com/mailboxes",
				"--bucket-keys",
				&keys_text,
			],
			"--bucket",
		),
		(
			vec![
				"--bucket",
				&url,
				"--bucket-region",
				fake.region(),
				"--bucket-keys",
				&wrong_text,
			],
			"refuses its key",
		),
	];
	#[cfg(unix)]
	cases.push((
		vec![
			"--bucket",
			&url,
			"--bucket-region",
			fake.region(),
			"--bucket-keys",
			&open_text,
		],
		"other users may read it",
	));
	for (bucket, says) in cases {
		let arguments: Vec<&str> = relay
			.iter()
			.map(String::as_str)
			.chain(bucket.iter().copied())
			.collect();
		let output = run(&arguments, &[]);
		let said = String::from_utf8_lossy(&output.stderr);
		assert_eq!(output.status.code(), Some(2), "{bucket:?}: {said}");
		assert!(said.contains(says), "{bucket:?}: {said}");
		// Nor does it write the secret anywhere.
		assert!(!said.contains("test/secret"), "{said}");
		assert!(!said.contains("not-the-secret"), "{said}");
	}
}
