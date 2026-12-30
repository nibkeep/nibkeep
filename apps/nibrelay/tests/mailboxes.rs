//! A relay's mailboxes: `nibrelay` serves them with `--mailboxes`, makes the links that open
//! them, and lists them; and two devices sync two logs through the relay's store, behind its
//! endpoint, over this computer's network.

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;

use nibkeep_base::{ChangeId, Hash, MailboxId, SpaceId, StatementId};
use nibkeep_crypto::{Ed25519Signature, Ed25519SigningKey, KeyId, ShortKey, SigningKey};
use nibkeep_log::{Change, Draft, Kind, Parcel, Payload, SpaceKeys, WrappedBlobKey, WrappedKey};
use nibkeep_net::{MailboxServer, Network, Options};
use nibkeep_relay::mailbox::{MailboxStore, Settings};
use nibkeep_sync::mailbox::{MailboxLink, MailboxSession, MailboxSynced, Plan, Token, z_base_32};
use nibkeep_sync::{BlobBytes, Holder, Holding, Peer};
use nibkeep_testkit::TestRng;
use nibkeep_time::Timestamp;

use crate::{Running, folder, run, run_with_input};

/// How long a device waits for the relay.
const TIMEOUT: Duration = Duration::from_secs(20);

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

fn text(path: &Path) -> String {
	path.to_str().expect("a path in UTF-8").to_owned()
}

/// The endpoint ID and port in the relay's line of its mailboxes.
fn endpoint_and_port(line: &str) -> (String, u16) {
	let rest = line
		.strip_prefix("Taking mailboxes' connections for the endpoint ")
		.expect("the mailboxes' line");
	let (endpoint, port) = rest.split_once(" at UDP port ").expect("its port");
	(
		endpoint.to_owned(),
		port.trim_end_matches('.').parse().expect("a port"),
	)
}

/// A device's endpoint, which only connects.
fn device(secret: u8) -> Network {
	let options = Options {
		accept: false,
		..Options::LOCAL
	};
	Network::start(&[secret; 32], options).expect("starts")
}

#[test]
fn a_relay_with_mailboxes_makes_links_that_open_them_and_lists_them() {
	let folder = folder("mailboxes-run");
	let mailboxes = folder.join("mailboxes");
	let arguments = arguments(&folder, &mailboxes);
	let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
	let folder_text = text(&mailboxes);
	// Before the relay made its folder, there is no key to sign a link with.
	let early = run(
		&[
			"mailbox",
			"link",
			"--mailboxes",
			&folder_text,
			"--storage",
			"1GiB",
		],
		&[("NIBKEEP_RELAY_HOST", OsString::from("localhost"))],
	);
	assert_eq!(early.status.code(), Some(2));
	assert!(
		String::from_utf8_lossy(&early.stderr).contains("start the relay"),
		"{early:?}"
	);

	// A listed relay, which forwards for its mailboxes' devices too.
	let list = text(&folder.join("endpoints"));
	std::fs::write(&list, "# Nobody yet.\n").expect("a list");
	let listed = [&arguments[..], &["--access", "listed", "--list", &list]].concat();
	let mut running = Running::start(&listed, &[]);
	assert_eq!(
		running.line("nibrelay "),
		format!(
			"nibrelay {} forwards for the devices that {list} lists and those of its mailboxes.",
			env!("CARGO_PKG_VERSION")
		)
	);
	assert_eq!(
		running.line("It keeps mailboxes"),
		format!(
			"It keeps mailboxes in {folder_text}, with a wait time of 30 days; each replica may upload 1 GiB a day to a mailbox."
		)
	);
	let (endpoint, port) = endpoint_and_port(&running.line("Taking mailboxes'"));
	// A link for the operator to give, signed by the endpoint's key.
	let made = run(
		&[
			"mailbox",
			"link",
			"--storage",
			"1.5 GiB",
			"--days",
			"2",
			"--mailbox-port",
			&port.to_string(),
		],
		&[
			("NIBKEEP_RELAY_HOST", OsString::from("localhost")),
			("NIBKEEP_RELAY_MAILBOXES", OsString::from(&folder_text)),
		],
	);
	assert_eq!(made.status.code(), Some(0), "{made:?}");
	let link: MailboxLink = String::from_utf8_lossy(&made.stdout)
		.trim_end()
		.parse()
		.expect("a link");
	assert_eq!(z_base_32(&link.relay), endpoint);
	assert_eq!(link.at, format!("localhost:{port}"));
	assert_eq!(link.token.plan, Plan::lasting(3 << 29));
	assert!(link.token.verify());
	assert_eq!([link.token.issuer, link.token.relay], [link.relay; 2]);
	let told = String::from_utf8_lossy(&made.stderr);
	assert!(
		told.starts_with("A link for a mailbox of 1.5 GiB with forwarding, without end, "),
		"{told}"
	);
	a_link_takes_a_plan(&folder_text);

	// A device opens the mailbox with it, at the relay's endpoint.
	let network = device(51);
	let mut holder = Shelf::new(SigningKey::from_bytes(&[52; 32]));
	let space = SpaceId::from_bytes([53; 16]);
	holder.spaces.insert(space, Log::default());
	let address = format!("127.0.0.1:{port}").parse().expect("an address");
	let mut connection = network
		.connect_mailbox(link.relay, &[address], TIMEOUT)
		.expect("connects");
	let mut session = MailboxSession::open(&mut connection, &holder, &link.token).expect("opens");
	assert!(session.welcome().owner);
	session
		.set_log(space, ChangeId::from_hash(Hash::of(b"root")), Vec::new())
		.expect("adds a log");
	session.end().expect("ends");
	connection.close();

	let listed = run(&["mailbox", "list", "--mailboxes", &folder_text], &[]);
	assert_eq!(listed.status.code(), Some(0), "{listed:?}");
	let table = String::from_utf8_lossy(&listed.stdout);
	let lines: Vec<&str> = table.lines().collect();
	assert_eq!(lines.len(), 2, "{table}");
	let row: Vec<&str> = lines[1].split_whitespace().collect();
	assert_eq!(row[0], link.token.mailbox.to_string());
	// Used, storage, forwarding, the plan's end, logs, owners and orders.
	assert_eq!(
		row[4..],
		["B", "1.5", "GiB", "on", "never", "1", "1", "0"],
		"{table}"
	);

	plans_are_renewed_and_set(&mailboxes, link.token.mailbox);
	restarts_as_it_was(running, &arguments, &endpoint);
}

/// A token that names another relay renews no plan here, though the relay's own key signed it.
fn a_token_for_another_relay_renews_nothing(
	folder: &str,
	relay: &Ed25519SigningKey,
	mailbox: MailboxId,
) {
	let plan = Plan::lasting(3 << 30);
	let elsewhere = Token::sign_plan(relay, &[9; 32], mailbox, 3, plan, u64::MAX);
	let refused = run_with_input(
		&["mailbox", "renew", "--mailboxes", folder],
		&[],
		&elsewhere.to_text(),
	);
	assert_eq!(refused.status.code(), Some(1), "{refused:?}");
	assert_eq!(
		String::from_utf8_lossy(&refused.stdout),
		format!("{mailbox}: the token is for another relay\n"),
		"{refused:?}"
	);
}

/// The operator renews the plan of `mailbox` with a later token, sets it, lists its use, and
/// lists a service's key as an issuer, while the relay runs.
fn plans_are_renewed_and_set(mailboxes: &Path, mailbox: MailboxId) {
	let folder = text(mailboxes);
	let secret: [u8; 32] = std::fs::read(mailboxes.join("endpoint.key"))
		.expect("the key")
		.try_into()
		.expect("32 bytes");
	let relay = Ed25519SigningKey::from_bytes(&secret);
	let endpoint = *relay.verifying_key().as_bytes();
	// 2100-01-01 at midnight in UTC.
	let ends = 4_102_444_800_000;
	let plan = Plan {
		storage: Some(2 << 30),
		forwards: false,
		ends: Some(ends),
	};
	let later = Token::sign_plan(&relay, &endpoint, mailbox, 2, plan, u64::MAX);
	let input = format!("{}\n\nnot a token\n{}\n", later.to_text(), later.to_text());
	let renewed = run_with_input(&["mailbox", "renew", "--mailboxes", &folder], &[], &input);
	assert_eq!(renewed.status.code(), Some(1), "{renewed:?}");
	let told = String::from_utf8_lossy(&renewed.stdout);
	assert_eq!(
		told.lines().collect::<Vec<_>>(),
		[
			format!("{mailbox}: renewed: 2 GiB without forwarding, until 2100-01-01 00:00 UTC"),
			format!("{mailbox}: its plan has this token's terms, or later ones"),
		],
		"{renewed:?}"
	);
	assert!(
		String::from_utf8_lossy(&renewed.stderr).contains("Line 3: no token"),
		"{renewed:?}"
	);

	a_token_for_another_relay_renews_nothing(&folder, &relay, mailbox);

	// A token of another key renews nothing: its issuer is not listed.
	let other = Ed25519SigningKey::from_bytes(&[9; 32]);
	let foreign = Token::sign_plan(&other, &endpoint, mailbox, 3, plan, u64::MAX);
	let refused = run_with_input(
		&["mailbox", "renew", "--mailboxes", &folder],
		&[],
		&foreign.to_text(),
	);
	assert_eq!(refused.status.code(), Some(1), "{refused:?}");
	assert!(
		String::from_utf8_lossy(&refused.stdout).contains("the token does not work"),
		"{refused:?}"
	);
	// Listed, it still renews nothing: another issuer signs the mailbox's plan.
	let issuer = z_base_32(other.verifying_key().as_bytes());
	let added = run(
		&["mailbox", "issuer", "add", &issuer, "--mailboxes", &folder],
		&[],
	);
	assert_eq!(added.status.code(), Some(0), "{added:?}");
	let listed = run(&["mailbox", "issuer", "list", "--mailboxes", &folder], &[]);
	let keys = String::from_utf8_lossy(&listed.stdout);
	assert_eq!(
		keys.lines().collect::<Vec<_>>(),
		[
			format!(
				"{}  (the relay's own)",
				z_base_32(relay.verifying_key().as_bytes())
			),
			issuer.clone(),
		]
	);
	let refused = run_with_input(
		&["mailbox", "renew", "--mailboxes", &folder],
		&[],
		&foreign.to_text(),
	);
	assert!(
		String::from_utf8_lossy(&refused.stdout).contains("another issuer signs"),
		"{refused:?}"
	);
	let removed = run(
		&[
			"mailbox",
			"issuer",
			"remove",
			&issuer,
			"--mailboxes",
			&folder,
		],
		&[],
	);
	assert_eq!(removed.status.code(), Some(0), "{removed:?}");
	let again = run(
		&[
			"mailbox",
			"issuer",
			"remove",
			&issuer,
			"--mailboxes",
			&folder,
		],
		&[],
	);
	assert_eq!(again.status.code(), Some(2), "{again:?}");

	an_end_set_by_hand_stands_until_the_operator_renews(&folder, &relay, mailbox);
	plans_are_set_and_use_listed(&folder, mailbox);
}

/// The operator ends the plan of `mailbox`, which a token on the command line renews.
fn an_end_set_by_hand_stands_until_the_operator_renews(
	folder: &str,
	relay: &Ed25519SigningKey,
	mailbox: MailboxId,
) {
	let id = mailbox.to_string();
	let set = |arguments: &[&str]| {
		let arguments = [
			&["mailbox", "plan", &id, "--mailboxes", folder][..],
			arguments,
		];
		let set = run(&arguments.concat(), &[]);
		assert_eq!(set.status.code(), Some(0), "{set:?}");
		String::from_utf8_lossy(&set.stderr).into_owned()
	};
	assert!(set(&["--ends", "now"]).contains("This end stands: "));
	assert!(!set(&["--storage", "2GiB"]).contains("This end stands: "));
	let endpoint = *relay.verifying_key().as_bytes();
	let later = Token::sign_plan(
		relay,
		&endpoint,
		mailbox,
		4,
		Plan::lasting(2 << 30),
		u64::MAX,
	);
	let renewed = run_with_input(
		&["mailbox", "renew", "--mailboxes", folder],
		&[],
		&later.to_text(),
	);
	assert_eq!(renewed.status.code(), Some(0), "{renewed:?}");
	assert_eq!(
		String::from_utf8_lossy(&renewed.stdout),
		format!("{mailbox}: renewed: 2 GiB with forwarding, without end\n")
	);
	assert!(!set(&["--ends", "never"]).contains("This end stands: "));
}

/// A link of a plan that only forwards, and one of a plan without forwarding, which ends on a
/// day.
fn a_link_takes_a_plan(folder: &str) {
	a_link_takes_a_plan_that_only_forwards(folder);
	let made = run(
		&[
			"mailbox",
			"link",
			"--storage",
			"1GiB",
			"--forwarding",
			"off",
			"--ends",
			"2100-01-01",
			"--mailboxes",
			folder,
		],
		&[("NIBKEEP_RELAY_HOST", OsString::from("localhost"))],
	);
	assert_eq!(made.status.code(), Some(0), "{made:?}");
	let link: MailboxLink = String::from_utf8_lossy(&made.stdout)
		.trim_end()
		.parse()
		.expect("a link");
	assert_eq!(
		link.token.plan,
		Plan {
			storage: Some(1 << 30),
			forwards: false,
			ends: Some(4_102_444_800_000),
		}
	);
}

/// A link of a plan that keeps nothing, which makes the relay forward alone; a plan that does
/// not even forward is none.
fn a_link_takes_a_plan_that_only_forwards(folder: &str) {
	let link = |more: &[&str]| {
		let arguments = [
			&["mailbox", "link", "--storage", "none"][..],
			more,
			&["--mailboxes", folder],
		]
		.concat();
		run(
			&arguments,
			&[("NIBKEEP_RELAY_HOST", OsString::from("localhost"))],
		)
	};
	let made = link(&[]);
	assert_eq!(made.status.code(), Some(0), "{made:?}");
	let opened: MailboxLink = String::from_utf8_lossy(&made.stdout)
		.trim_end()
		.parse()
		.expect("a link");
	assert_eq!(opened.token.plan, Plan::forwarding());
	assert!(
		String::from_utf8_lossy(&made.stderr)
			.starts_with("A link for a mailbox of forwarding alone, without end, "),
		"{made:?}"
	);
	let nothing = link(&["--forwarding", "off"]);
	assert_eq!(nothing.status.code(), Some(2), "{nothing:?}");
}

/// The operator has a mailbox keep nothing, and then keep again before it is emptied.
fn a_plan_keeps_nothing_and_keeps_again(folder: &str, mailbox: MailboxId) {
	let plan = |storage: &str| {
		run(
			&[
				"mailbox",
				"plan",
				&mailbox.to_string(),
				"--storage",
				storage,
				"--mailboxes",
				folder,
			],
			&[],
		)
	};
	let listed = || {
		let listed = run(&["mailbox", "list", "--mailboxes", folder], &[]);
		String::from_utf8_lossy(&listed.stdout).into_owned()
	};
	let none = plan("none");
	assert_eq!(none.status.code(), Some(0), "{none:?}");
	let told = String::from_utf8_lossy(&none.stderr);
	assert!(
		told.starts_with(&format!(
			"The plan of {mailbox} is forwarding alone, without end."
		)),
		"{told}"
	);
	assert!(listed().contains("  none "), "{}", listed());
	let again = plan("2GiB");
	assert_eq!(again.status.code(), Some(0), "{again:?}");
	assert!(listed().contains("  2 GiB "), "{}", listed());
	assert!(!listed().contains("emptied"), "{}", listed());
}

/// The operator sets the plan of `mailbox` and lists its use, while the relay runs.
fn plans_are_set_and_use_listed(folder: &str, mailbox: MailboxId) {
	// The operator ends the plan now: the mailbox goes once the wait time has passed.
	let ended = run(
		&[
			"mailbox",
			"plan",
			&mailbox.to_string(),
			"--ends",
			"now",
			"--forwarding",
			"on",
			"--mailboxes",
			folder,
		],
		&[],
	);
	assert_eq!(ended.status.code(), Some(0), "{ended:?}");
	assert!(
		String::from_utf8_lossy(&ended.stderr).starts_with(&format!(
			"The plan of {mailbox} is 2 GiB with forwarding, until "
		)),
		"{ended:?}"
	);
	let listed = run(&["mailbox", "list", "--mailboxes", folder], &[]);
	let table = String::from_utf8_lossy(&listed.stdout);
	assert!(table.contains("ended, goes "), "{table}");
	let unknown = run(
		&[
			"mailbox",
			"plan",
			&MailboxId::from_bytes([1; 16]).to_string(),
			"--ends",
			"never",
			"--mailboxes",
			folder,
		],
		&[],
	);
	assert_eq!(unknown.status.code(), Some(2), "{unknown:?}");
	let lasting = run(
		&[
			"mailbox",
			"plan",
			&mailbox.to_string(),
			"--ends",
			"never",
			"--mailboxes",
			folder,
		],
		&[],
	);
	assert_eq!(lasting.status.code(), Some(0), "{lasting:?}");
	a_plan_keeps_nothing_and_keeps_again(folder, mailbox);

	// Its use: the one connection that opened it, and nothing taken or given.
	let usage = run(&["mailbox", "usage", "--json", "--mailboxes", folder], &[]);
	assert_eq!(usage.status.code(), Some(0), "{usage:?}");
	let usage = String::from_utf8_lossy(&usage.stdout);
	let lines: Vec<&str> = usage.lines().collect();
	assert_eq!(lines.len(), 1, "{usage}");
	assert!(
		lines[0].starts_with(&format!("{{\"mailbox\":\"{mailbox}\",\"day\":\"")),
		"{usage}"
	);
	assert!(
		lines[0].ends_with(r#","taken":0,"given":0,"connections":1}"#),
		"{usage}"
	);
}

/// Stops the relay that `running` is, and starts it again with `arguments`: it serves the
/// same `endpoint`, as it keeps its key, and its mailboxes.
fn restarts_as_it_was(running: Running, arguments: &[&str], endpoint: &str) {
	// It stops on SIGTERM where there is one; elsewhere the test ends its process.
	#[cfg(unix)]
	{
		let (status, rest) = running.end("TERM");
		assert_eq!(status, Some(0));
		assert_eq!(rest, ["Stopped."]);
	}
	#[cfg(not(unix))]
	drop(running);
	// It keeps its key: a restart serves the same endpoint, and the mailbox.
	let mut running = Running::start(arguments, &[]);
	let (again, _) = endpoint_and_port(&running.line("Taking mailboxes'"));
	assert_eq!(again, endpoint);
	#[cfg(unix)]
	assert_eq!(running.end("TERM").0, Some(0));
}

#[test]
fn mailbox_settings_that_do_not_hold_end_it_with_status_2() {
	let folder = folder("mailboxes-settings");
	let mailboxes = text(&folder.join("mailboxes"));
	let empty = folder.join("empty");
	std::fs::create_dir_all(&empty).expect("a folder");
	let empty = text(&empty);
	let host = ["--host", "relay.example.org", "--acme-cache", "cache"];
	for (arguments, says) in [
		(
			&[&host[..], &["--mailboxes", &mailboxes, "--wait-days", "31"]].concat()[..],
			"--wait-days",
		),
		(
			&[
				&host[..],
				&["--mailboxes", &mailboxes, "--upload-limit", "5PB"],
			]
			.concat()[..],
			"--upload-limit",
		),
		(&["mailbox", "link", "--storage", "1GiB"][..], "--mailboxes"),
		(
			&[
				"mailbox",
				"link",
				"--mailboxes",
				&empty,
				"--storage",
				"1GiB",
			][..],
			"start the relay",
		),
		(
			&[
				"mailbox",
				"link",
				"--mailboxes",
				&empty,
				"--storage",
				"lots",
			][..],
			"--storage",
		),
		(
			&["mailbox", "list", "--mailboxes", &empty][..],
			"start the relay",
		),
	] {
		let output = run(arguments, &[]);
		let stderr = String::from_utf8_lossy(&output.stderr);
		assert_eq!(output.status.code(), Some(2), "{arguments:?}: {stderr}");
		assert!(stderr.contains(says), "{arguments:?}: {stderr}");
	}
	// A link needs the relay's name.
	let key = nibkeep_relay::mailbox::endpoint_secret(&folder.join("empty")).expect("a key");
	let output = run(
		&[
			"mailbox",
			"link",
			"--mailboxes",
			&empty,
			"--storage",
			"1GiB",
		],
		&[],
	);
	assert_eq!(output.status.code(), Some(2));
	assert!(String::from_utf8_lossy(&output.stderr).contains("--host"));
	let output = run(
		&[
			"mailbox",
			"link",
			"--mailboxes",
			&empty,
			"--storage",
			"1GiB",
			"--at",
			"relay.example.org:443",
		],
		&[],
	);
	assert_eq!(output.status.code(), Some(0));
	let link: MailboxLink = String::from_utf8_lossy(&output.stdout)
		.trim_end()
		.parse()
		.expect("a link");
	assert_eq!(link.at, "relay.example.org:443");
	assert_eq!(
		link.relay,
		*Ed25519SigningKey::from_bytes(&key)
			.verifying_key()
			.as_bytes()
	);
}

/// What a device holds of a log: its changes, with their depths.
#[derive(Default)]
struct Log {
	changes: BTreeMap<ChangeId, (Parcel, u64)>,
}

impl Log {
	fn add(&mut self, parcel: Parcel) {
		let depth = parcel
			.change
			.parents()
			.iter()
			.filter_map(|parent| self.changes.get(parent).map(|(_, depth)| *depth))
			.max()
			.unwrap_or(0)
			+ 1;
		self.changes.insert(parcel.id(), (parcel, depth));
	}
}

/// A device that holds changes of some logs, whole, and checks nothing, as the relay checks
/// what it takes.
struct Shelf {
	key: SigningKey,
	spaces: BTreeMap<SpaceId, Log>,
}

impl Shelf {
	fn new(key: SigningKey) -> Self {
		Self {
			key,
			spaces: BTreeMap::new(),
		}
	}

	/// What it holds of each log: the IDs of the changes.
	fn held(&self) -> BTreeMap<SpaceId, BTreeSet<ChangeId>> {
		self.spaces
			.iter()
			.map(|(space, log)| (*space, log.changes.keys().copied().collect()))
			.collect()
	}
}

impl Holder for Shelf {
	type Error = Infallible;

	fn short_key(&self) -> ShortKey {
		self.key.short_key()
	}

	fn sign_ed25519(&self, context: &'static str, message: &[u8]) -> Ed25519Signature {
		self.key.sign_ed25519(context, message)
	}

	fn spaces_with(&self, _: &ShortKey) -> Result<Vec<SpaceId>, Infallible> {
		Ok(self.spaces.keys().copied().collect())
	}

	fn holdings(&self, space: SpaceId) -> Result<Vec<Holding>, Infallible> {
		Ok(self.spaces.get(&space).map_or_else(Vec::new, |log| {
			log.changes
				.iter()
				.map(|(id, (parcel, depth))| Holding::Change {
					id: *id,
					millis: parcel.change.timestamp().millis(),
					depth: *depth,
					complete: true,
				})
				.collect()
		}))
	}

	fn wanted_blobs(
		&mut self,
		_: SpaceId,
		_: &Peer,
		_: &BTreeSet<Hash>,
		_: usize,
	) -> Result<Vec<Hash>, Infallible> {
		Ok(Vec::new())
	}

	fn parcel(&self, space: SpaceId, _: &Peer, id: ChangeId) -> Result<Option<Parcel>, Infallible> {
		Ok(self
			.spaces
			.get(&space)
			.and_then(|log| log.changes.get(&id))
			.map(|(parcel, _)| parcel.clone()))
	}

	fn blob(&self, _: SpaceId, _: &Hash) -> Result<Option<(u64, BlobBytes<'_>)>, Infallible> {
		Ok(None)
	}

	fn receive_change(
		&mut self,
		space: SpaceId,
		_: &Peer,
		parcel: Parcel,
	) -> Result<bool, Infallible> {
		let log = self.spaces.entry(space).or_default();
		let new = !log.changes.contains_key(&parcel.id());
		log.add(parcel);
		Ok(new)
	}

	fn receive_record_key(
		&mut self,
		_: SpaceId,
		_: StatementId,
		_: WrappedKey,
	) -> Result<bool, Infallible> {
		Ok(false)
	}

	fn receive_blob_key(
		&mut self,
		_: SpaceId,
		_: Hash,
		_: WrappedBlobKey,
	) -> Result<bool, Infallible> {
		Ok(false)
	}

	fn receive_blob(
		&mut self,
		_: SpaceId,
		_: Hash,
		_: u64,
		_: &mut dyn std::io::Read,
	) -> Result<bool, Infallible> {
		Ok(false)
	}

	fn finish_space(&mut self, _: SpaceId, _: bool) -> Result<(), Infallible> {
		Ok(())
	}
}

/// The relay's mailboxes, in a folder of the test's, served at their endpoint.
struct Relay {
	key: Ed25519SigningKey,
	server: MailboxServer,
	store: MailboxStore,
}

impl Relay {
	fn start(name: &str, secret: &[u8; 32]) -> Self {
		let store =
			MailboxStore::open(&folder(name), Settings::default()).expect("the mailboxes open");
		let network = Network::start_mailboxes(secret, None).expect("the endpoint starts");
		let server = MailboxServer::start(network, store.clone(), |_, _| {}).expect("serves");
		Self {
			key: Ed25519SigningKey::from_bytes(secret),
			server,
			store,
		}
	}

	/// Runs `then` in a session of `device` at the mailbox, after its hello, or after it
	/// opened the mailbox with `token`.
	fn session<R>(
		&self,
		network: &Network,
		device: &mut Shelf,
		mailbox: MailboxId,
		token: Option<&Token>,
		then: impl FnOnce(MailboxSession<'_, nibkeep_net::Connection>, &mut Shelf) -> R,
	) -> R {
		let mut connection = network
			.connect_mailbox(self.server.endpoint(), &self.server.addresses(), TIMEOUT)
			.expect("connects");
		let session = match token {
			Some(token) => MailboxSession::open(&mut connection, &*device, token),
			None => MailboxSession::hello(&mut connection, &*device, mailbox),
		}
		.expect("answered");
		let result = then(session, device);
		connection.close();
		result
	}

	fn sync(&self, network: &Network, device: &mut Shelf, mailbox: MailboxId) -> MailboxSynced {
		self.session(network, device, mailbox, None, |session, device| {
			let logs = device.spaces.keys().copied().collect();
			session
				.sync(device, logs, Vec::new(), &mut |_, _, _| true)
				.expect("syncs")
		})
	}
}

/// How many changes a sync sent and received, in all.
fn changes(synced: &MailboxSynced) -> (usize, usize) {
	synced.logs.iter().fold((0, 0), |(sent, received), log| {
		(sent + log.sent.changes, received + log.received.changes)
	})
}

/// A change by `author` on `parents`, at `millis`: the first of a log, which governs it,
/// where it has none.
fn change(
	rng: &mut TestRng,
	(space, keys): (SpaceId, &SpaceKeys),
	author: &SigningKey,
	parents: &[ChangeId],
	millis: u64,
) -> Parcel {
	let mut draft = Draft::new(
		parents.iter().copied(),
		Timestamp::new(millis, 0),
		Payload::default(),
	);
	if parents.is_empty() {
		draft.kind = Kind::Governing;
	}
	Change::create(space, keys, author, &draft, rng)
}

#[test]
fn two_devices_sync_two_logs_through_the_relays_store_over_this_computers_network() {
	let mut rng = TestRng::new("two logs through the relay");
	let relay = Relay::start("mailboxes-two-logs", &[61; 32]);
	let (owner_network, other_network) = (device(62), device(63));
	let (mut owner, mut other) = (Shelf::new(rng.signing_key()), Shelf::new(rng.signing_key()));
	// Two logs, each with its first change and three that build on it, all a day old.
	let wall = relay.store.time() - 86_400_000;
	let mut roots = Vec::new();
	let mut keys = BTreeMap::new();
	for n in 0..2 {
		let space = rng.space_id();
		let space_keys = SpaceKeys::new(0, rng.key());
		let root = change(&mut rng, (space, &space_keys), &owner.key, &[], wall + n);
		let mut parent = root.id();
		roots.push((space, root.id()));
		let log = owner.spaces.entry(space).or_default();
		log.add(root);
		for step in 1..=3 {
			let parcel = change(
				&mut rng,
				(space, &space_keys),
				&owner.key,
				&[parent],
				wall + step * 1000,
			);
			parent = parcel.id();
			log.add(parcel);
		}
		other.spaces.insert(space, Log::default());
		keys.insert(space, space_keys);
	}
	// The owner device opens the mailbox, adds both logs, and lists the other device.
	let token = Token::sign(
		&relay.key,
		MailboxId::from_random_bytes(rng.bytes()),
		1 << 30,
		relay.store.time() + 86_400_000,
	);
	let mailbox = token.mailbox;
	let other_id: KeyId = other.key.id();
	relay.session(
		&owner_network,
		&mut owner,
		mailbox,
		Some(&token),
		|mut session, _| {
			for (space, root) in &roots {
				session
					.set_log(*space, *root, vec![other_id])
					.expect("adds the log");
			}
			session.end().expect("ends");
		},
	);
	let synced = relay.sync(&owner_network, &mut owner, mailbox);
	assert_eq!(changes(&synced), (8, 0));
	// The other device takes them all from the mailbox.
	let synced = relay.sync(&other_network, &mut other, mailbox);
	assert_eq!(changes(&synced), (0, 8));
	assert_eq!(other.held(), owner.held());
	// And what it writes comes to the owner device.
	let (space, _) = roots[1];
	let head = *other.spaces[&space]
		.changes
		.iter()
		.max_by_key(|(_, (_, depth))| *depth)
		.expect("a change")
		.0;
	let written = change(
		&mut rng,
		(space, &keys[&space]),
		&other.key,
		&[head],
		wall + 9000,
	);
	other.spaces.get_mut(&space).expect("the log").add(written);
	assert_eq!(
		changes(&relay.sync(&other_network, &mut other, mailbox)),
		(1, 0)
	);
	assert_eq!(
		changes(&relay.sync(&owner_network, &mut owner, mailbox)),
		(0, 1)
	);
	assert_eq!(other.held(), owner.held());
	assert_eq!(
		changes(&relay.sync(&owner_network, &mut owner, mailbox)),
		(0, 0)
	);
}
