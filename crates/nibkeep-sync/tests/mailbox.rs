//! Mailboxes, `nibkeep/mailbox/1`: a replica opens a mailbox with a token, keeps it in step,
//! and leaves its logs and blobs there for another replica, through a relay's mailboxes in
//! memory ([Mailboxes](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/mailbox.md)).

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use nibkeep_base::{ChangeId, EntityId, Hash, MailboxId, SpaceId, StatementId};
use nibkeep_crypto::{Ed25519Signature, Ed25519SigningKey, KeyId, ShortKey};
use nibkeep_log::{Parcel, SpaceKeys, WrappedBlobKey, WrappedKey};
use nibkeep_model::{FieldName, Operation, Statement, Value};
use nibkeep_sync::mailbox::{
	GuestLink, MailboxLink, MailboxSession, MailboxSynced, Mailboxes, MemoryMailboxes, Order, Plan,
	Served, Token, from_z_base_32, present_guest, respond_mailbox, z_base_32,
};
use nibkeep_sync::{BlobBytes, Holder, Holding, Peer, Reason, SyncError};
use nibkeep_testkit::TestRng;

use crate::common::{Pipe, Replica, pipes, pipes_bound};

/// A day, in milliseconds.
const DAY: u64 = 86_400_000;

/// A mebibyte: what one message of a blob's bytes carries at most.
const MIB: usize = 1 << 20;

/// The largest blob that a mailbox keeps in these tests; larger ones are temporary.
const KEPT: u64 = 10_000;

/// The wall clock of the devices, past the times of the changes they make.
const WALL: u64 = 1_000_000_000;

/// A relay, with its mailboxes in memory.
struct Relay {
	key: Ed25519SigningKey,
	endpoint: [u8; 32],
	mailboxes: MemoryMailboxes,
}

impl Relay {
	fn new(rng: &mut TestRng) -> Self {
		let key = Ed25519SigningKey::from_bytes(&rng.bytes());
		Self {
			endpoint: *key.verifying_key().as_bytes(),
			key,
			mailboxes: MemoryMailboxes::new(),
		}
	}

	/// A token for a new mailbox of a gibibyte, which expires in a day.
	fn token(&self, rng: &mut TestRng) -> Token {
		Token::sign(
			&self.key,
			MailboxId::from_random_bytes(rng.bytes()),
			1 << 30,
			self.mailboxes.now() + DAY,
		)
	}

	/// Runs a replica's side over a connection from the endpoint `from`, as the relay answers:
	/// what each side's run gave.
	fn connect<R>(
		&self,
		rng: &mut TestRng,
		from: [u8; 32],
		replica: impl FnOnce(&mut Pipe) -> R,
	) -> (R, Result<Served, SyncError>) {
		let (ours, theirs) = pipes(from, self.endpoint, rng.bytes(), None);
		self.connect_over(ours, theirs, replica)
	}

	fn connect_over<R>(
		&self,
		mut ours: Pipe,
		mut theirs: Pipe,
		replica: impl FnOnce(&mut Pipe) -> R,
	) -> (R, Result<Served, SyncError>) {
		let mut mailboxes = self.mailboxes.clone();
		std::thread::scope(|scope| {
			let relay = scope.spawn(move || {
				let served = respond_mailbox(&mut theirs, &mut mailboxes);
				drop(theirs);
				served
			});
			let result = replica(&mut ours);
			drop(ours);
			(result, relay.join().expect("the relay ran"))
		})
	}

	/// Says hello to `mailbox` as `device`, then runs `then` with the session: what each
	/// side's run gave. In a run that succeeds, the device never waits for the relay, or sends
	/// to it, while it holds what it received unsaved.
	fn session<R>(
		&self,
		rng: &mut TestRng,
		device: &mut Device,
		mailbox: MailboxId,
		then: impl FnOnce(MailboxSession<'_, Pipe>, &mut Device) -> Result<R, SyncError>,
	) -> (Result<R, SyncError>, Result<Served, SyncError>) {
		let unsaved = device.unsaved.clone();
		unsaved.store(0, Ordering::Relaxed);
		let mut noted = None;
		let ran = self.connect(rng, device.endpoint(), |end| {
			noted = Some(end.watch(&unsaved));
			let session = MailboxSession::hello(end, &*device, mailbox)?;
			then(session, device)
		});
		if ran.0.is_ok() && ran.1.is_ok() {
			let noted = noted.expect("watched").load(Ordering::Relaxed);
			assert_eq!(
				noted, 0,
				"the device waited or sent with what it received unsaved"
			);
		}
		ran
	}

	/// The same, for a request that the relay refuses: how it ended the connection.
	fn refused<R: std::fmt::Debug>(
		&self,
		rng: &mut TestRng,
		device: &mut Device,
		mailbox: MailboxId,
		then: impl FnOnce(MailboxSession<'_, Pipe>, &mut Device) -> Result<R, SyncError>,
	) -> Reason {
		let (asked, served) = self.session(rng, device, mailbox, then);
		served.expect_err("the relay refused");
		match asked.expect_err("the relay refused") {
			SyncError::Ended(reason) => reason,
			error => panic!("not ended by the relay: {error}"),
		}
	}

	/// Opens a mailbox with a new token as `owner`, which adds a log of each space it holds.
	fn opened(&self, rng: &mut TestRng, owner: &mut Device) -> MailboxId {
		let token = self.token(rng);
		let (welcome, served) = self.connect(rng, owner.endpoint(), |end| {
			let mut session = MailboxSession::open(end, &*owner, &token)?;
			let welcome = session.welcome().clone();
			for space in owner.spaces() {
				session.set_log(space, first(space), Vec::new())?;
			}
			session.end()?;
			Ok::<_, SyncError>(welcome)
		});
		served.expect("the relay answered");
		let welcome = welcome.expect("the token opened the mailbox");
		assert!(welcome.owner && welcome.logs.is_empty());
		token.mailbox
	}

	/// Syncs every space that `device` holds with `mailbox`, which keeps the blobs of up to
	/// [`KEPT`] bytes: what the device's sync did.
	fn sync(&self, rng: &mut TestRng, device: &mut Device, mailbox: MailboxId) -> MailboxSynced {
		let (synced, served) = self.session(rng, device, mailbox, |session, device| {
			let logs = device.spaces();
			session.sync(device, logs, &mut |_, _, size| size <= KEPT)
		});
		served.expect("the relay synced");
		synced.expect("the device synced")
	}

	/// Sets the access list of each of `device`'s logs to `listed`, as an owner device.
	fn list(&self, rng: &mut TestRng, owner: &mut Device, mailbox: MailboxId, listed: &[KeyId]) {
		let (set, served) = self.session(rng, owner, mailbox, |mut session, owner| {
			for space in owner.spaces() {
				session.set_log(space, first(space), listed.to_vec())?;
			}
			session.end()
		});
		served.expect("the relay answered");
		set.expect("the lists were set");
	}
}

/// A request that a session makes.
type Ask = Box<dyn FnOnce(MailboxSession<'_, Pipe>, &mut Device) -> Result<(), SyncError>>;

/// The ID that the tests give a log's first change, which a mailbox in memory does not check.
fn first(space: SpaceId) -> ChangeId {
	ChangeId::from_hash(Hash::of(space.as_bytes()))
}

/// A device of one person: a replica of each of some spaces, with one key and one endpoint.
struct Device {
	replicas: Vec<Replica>,
	unsaved: Arc<AtomicUsize>,
}

impl Device {
	fn new(rng: &mut TestRng, spaces: &[(SpaceId, SpaceKeys)]) -> Self {
		let key = rng.signing_key();
		let endpoint = rng.bytes();
		let unsaved = Arc::new(AtomicUsize::new(0));
		let replicas = spaces
			.iter()
			.map(|(space, keys)| {
				let mut replica = Replica::new(rng, *space, keys);
				replica.key = key.clone();
				replica.endpoint = endpoint;
				replica.unsaved = unsaved.clone();
				replica.wall = WALL;
				replica
			})
			.collect();
		Self { replicas, unsaved }
	}

	fn endpoint(&self) -> [u8; 32] {
		self.replicas[0].endpoint
	}

	fn id(&self) -> KeyId {
		self.replicas[0].key.id()
	}

	fn spaces(&self) -> Vec<SpaceId> {
		self.replicas.iter().map(|replica| replica.space).collect()
	}

	fn of(&self, space: SpaceId) -> &Replica {
		self.replicas
			.iter()
			.find(|replica| replica.space == space)
			.expect("a space of the device's")
	}

	fn of_mut(&mut self, space: SpaceId) -> &mut Replica {
		self.replicas
			.iter_mut()
			.find(|replica| replica.space == space)
			.expect("a space of the device's")
	}

	/// Writes a note in a space; returns the change.
	fn write(&mut self, rng: &mut TestRng, space: SpaceId, wall: u64) -> ChangeId {
		let replica = self.of_mut(space);
		let field: FieldName = "org.example.note".parse().expect("a field name");
		let statement = Statement::new(
			StatementId::random(rng),
			EntityId::random(rng),
			field,
			Value::Text(format!("a note at {wall}")),
		);
		let key = replica.key.clone();
		replica
			.log
			.commit(
				&key,
				&replica.keys,
				vec![Operation::assert(statement)],
				wall,
				rng,
			)
			.expect("commits")
			.id()
	}

	/// What it holds of each space, in a form that compares: the item IDs, and the sealed
	/// hashes of the blobs.
	fn held(&self) -> BTreeMap<SpaceId, (BTreeSet<[u8; 32]>, BTreeSet<Hash>)> {
		self.replicas
			.iter()
			.map(|replica| {
				let items = Holder::holdings(replica, replica.space)
					.unwrap_or_else(|never| match never {})
					.iter()
					.map(nibkeep_sync::item_id)
					.collect();
				(
					replica.space,
					(items, replica.blobs.keys().copied().collect()),
				)
			})
			.collect()
	}
}

impl Holder for Device {
	type Error = Infallible;

	fn short_key(&self) -> ShortKey {
		self.replicas[0].short_key()
	}

	fn sign_ed25519(&self, context: &'static str, message: &[u8]) -> Ed25519Signature {
		self.replicas[0].sign_ed25519(context, message)
	}

	fn spaces_with(&self, _: &ShortKey) -> Result<Vec<SpaceId>, Infallible> {
		Ok(self.spaces())
	}

	fn holdings(&self, space: SpaceId) -> Result<Vec<Holding>, Infallible> {
		self.of(space).holdings(space)
	}

	fn sends(&self, space: SpaceId, peer: &Peer, holding: &Holding) -> Result<bool, Infallible> {
		self.of(space).sends(space, peer, holding)
	}

	fn wanted_blobs(
		&mut self,
		space: SpaceId,
		peer: &Peer,
		asked: &BTreeSet<Hash>,
		most: usize,
	) -> Result<Vec<Hash>, Infallible> {
		self.of_mut(space).wanted_blobs(space, peer, asked, most)
	}

	fn sends_blobs(&self, space: SpaceId, peer: &Peer) -> Result<bool, Infallible> {
		self.of(space).sends_blobs(space, peer)
	}

	fn parcel(&self, space: SpaceId, id: ChangeId) -> Result<Option<Parcel>, Infallible> {
		self.of(space).parcel(space, id)
	}

	fn blob(
		&self,
		space: SpaceId,
		sealed: &Hash,
	) -> Result<Option<(u64, BlobBytes<'_>)>, Infallible> {
		self.of(space).blob(space, sealed)
	}

	fn blob_from(
		&self,
		space: SpaceId,
		sealed: &Hash,
		offset: u64,
	) -> Result<Option<(u64, BlobBytes<'_>)>, Infallible> {
		self.of(space).blob_from(space, sealed, offset)
	}

	fn receive_change(
		&mut self,
		space: SpaceId,
		peer: &Peer,
		parcel: Parcel,
	) -> Result<bool, Infallible> {
		self.of_mut(space).receive_change(space, peer, parcel)
	}

	fn receive_record_key(
		&mut self,
		space: SpaceId,
		statement: StatementId,
		key: WrappedKey,
	) -> Result<bool, Infallible> {
		self.of_mut(space).receive_record_key(space, statement, key)
	}

	fn receive_blob_key(
		&mut self,
		space: SpaceId,
		sealed: Hash,
		key: WrappedBlobKey,
	) -> Result<bool, Infallible> {
		self.of_mut(space).receive_blob_key(space, sealed, key)
	}

	fn receive_blob(
		&mut self,
		space: SpaceId,
		sealed: Hash,
		size: u64,
		bytes: &mut dyn std::io::Read,
	) -> Result<bool, Infallible> {
		self.of_mut(space).receive_blob(space, sealed, size, bytes)
	}

	fn part(&self, space: SpaceId, sealed: &Hash) -> Result<u64, Infallible> {
		self.of(space).part(space, sealed)
	}

	fn takes_blobs(
		&mut self,
		space: SpaceId,
		peer: &ShortKey,
		offers: &[(Hash, u64)],
	) -> Result<Vec<Option<u64>>, Infallible> {
		self.of_mut(space).takes_blobs(space, peer, offers)
	}

	fn receive_blob_from(
		&mut self,
		space: SpaceId,
		sealed: Hash,
		sizes: (u64, u64),
		bytes: &mut dyn std::io::Read,
	) -> Result<bool, Infallible> {
		self.of_mut(space)
			.receive_blob_from(space, sealed, sizes, bytes)
	}

	fn finish_space(&mut self, space: SpaceId) -> Result<(), Infallible> {
		self.of_mut(space).finish_space(space)
	}

	fn pause(&mut self) -> Result<(), Infallible> {
		for replica in &mut self.replicas {
			replica.pause()?;
		}
		Ok(())
	}
}

/// A relay, and two spaces of which two devices of a person each hold a replica.
fn two_devices(name: &str) -> (TestRng, Relay, Device, Device) {
	let mut rng = TestRng::new(name);
	let relay = Relay::new(&mut rng);
	let spaces: Vec<(SpaceId, SpaceKeys)> = (0..2)
		.map(|_| (rng.space_id(), SpaceKeys::new(0, rng.key())))
		.collect();
	let owner = Device::new(&mut rng, &spaces);
	let other = Device::new(&mut rng, &spaces);
	(rng, relay, owner, other)
}

/// What a sync sent or received of each log, in all: changes, blobs, and the blobs' bytes.
fn totals(synced: &MailboxSynced) -> ((usize, usize, u64), (usize, usize, u64)) {
	synced.logs.iter().fold(
		((0, 0, 0), (0, 0, 0)),
		|((sent_changes, sent_blobs, sent_bytes), (changes, blobs, bytes)), log| {
			(
				(
					sent_changes + log.sent.changes,
					sent_blobs + log.sent.blobs,
					sent_bytes + log.sent.blob_bytes,
				),
				(
					changes + log.received.changes,
					blobs + log.received.blobs,
					bytes + log.received.blob_bytes,
				),
			)
		},
	)
}

#[test]
fn every_message_reads_as_it_was_written() {
	for (name, reader, message) in nibkeep_sync::fuzzing::mailbox_samples() {
		let written = nibkeep_sync::fuzzing::mailbox_message(reader, &message);
		assert_eq!(written.as_deref(), Some(message.as_slice()), "{name}");
	}
}

#[test]
fn a_token_is_its_issuers_and_travels_in_a_link() {
	let mut rng = TestRng::new("tokens");
	let relay = Relay::new(&mut rng);
	let token = relay.token(&mut rng);
	assert!(token.verify());
	assert_eq!(token.issuer, relay.endpoint);
	assert_eq!(Token::from_bytes(&token.to_bytes()), Some(token));
	// Another issuer, or any other term, does not check.
	let other = Relay::new(&mut rng);
	for changed in [
		Token {
			issuer: other.endpoint,
			..token
		},
		Token { serial: 2, ..token },
		Token {
			until: token.until + 1,
			..token
		},
		Token {
			plan: Plan {
				storage: 1,
				..token.plan
			},
			..token
		},
		Token {
			plan: Plan {
				forwards: false,
				..token.plan
			},
			..token
		},
		Token {
			plan: Plan {
				ends: Some(token.until),
				..token.plan
			},
			..token
		},
	] {
		assert!(!changed.verify(), "{changed:?}");
		assert_eq!(Token::from_bytes(&changed.to_bytes()), Some(changed));
	}
	// A plan with an end reads back, and a token works until its time and its plan's end.
	let ending = Token::sign_plan(
		&other.key,
		token.mailbox,
		7,
		Plan {
			storage: 5 << 30,
			forwards: false,
			ends: Some(token.until - DAY / 2),
		},
		token.until,
	);
	assert!(ending.verify());
	assert_eq!(Token::from_bytes(&ending.to_bytes()), Some(ending));
	assert!(ending.works_at(token.until - DAY));
	assert!(!ending.works_at(token.until - DAY / 2));
	assert!(token.works_at(token.until) && !token.works_at(token.until + 1));
	// As text, as a link carries it.
	assert_eq!(Token::from_text(&token.to_text()), Some(token));
	assert_eq!(Token::from_text("not a token"), None);
}

#[test]
fn a_link_names_the_relay_its_endpoint_and_the_token_and_reads_back() {
	let mut rng = TestRng::new("links");
	let relay = Relay::new(&mut rng);
	let token = relay.token(&mut rng);
	let link = MailboxLink {
		relay: relay.endpoint,
		at: "[2001:db8::1]:53340".to_owned(),
		token,
	};
	let text = link.to_string();
	let prefix = format!(
		"nibkeep:mailbox/{}?at=%5B2001:db8::1%5D:53340&token=",
		z_base_32(&relay.endpoint)
	);
	assert!(text.starts_with(&prefix), "{text}");
	assert_eq!(text.parse::<MailboxLink>(), Ok(link.clone()));
	// A reader skips other parameters, and reads capitals in the endpoint as lowercase.
	let with_more = text.replacen("?at=", "?later=1&at=", 1);
	assert_eq!(with_more.parse::<MailboxLink>(), Ok(link.clone()));
	let endpoint = z_base_32(&relay.endpoint);
	let capitals = text.replacen(&endpoint, &endpoint.to_uppercase(), 1);
	assert_eq!(capitals.parse::<MailboxLink>(), Ok(link));
	for wrong in [
		"nibkeep:pair/abc?at=a:1",
		"nibkeep:mailbox/abc?at=a:1&token=AAAA",
		"",
	] {
		assert!(wrong.parse::<MailboxLink>().is_err(), "{wrong}");
	}
	// A guest pass's parameter.
	let guest = GuestLink {
		relay: relay.endpoint,
		at: "relay.example.org:53340".to_owned(),
		pass: rng.bytes(),
	};
	assert_eq!(guest.to_string().parse::<GuestLink>(), Ok(guest.clone()));
	assert!(guest.to_string().starts_with(&format!(
		"{}@relay.example.org:53340/",
		z_base_32(&relay.endpoint)
	)));
	// z-base-32 reads back, capitals as lowercase, and nothing else.
	let text = z_base_32(&relay.endpoint);
	assert_eq!(text.len(), 52);
	assert_eq!(from_z_base_32(&text), Some(relay.endpoint));
	assert_eq!(from_z_base_32(&text.to_uppercase()), Some(relay.endpoint));
	assert_eq!(from_z_base_32(&text[..51]), None);
	assert_eq!(
		from_z_base_32(&format!("{}9", &text[..51])),
		None,
		"its last bits are zero"
	);
}

#[test]
fn a_token_opens_its_mailbox_once_for_the_first_that_presents_it() {
	let (mut rng, relay, mut owner, mut other) = two_devices("open");
	let token = relay.token(&mut rng);
	let open = |rng: &mut TestRng, device: &mut Device, token: &Token| {
		let (welcome, served) = relay.connect(rng, device.endpoint(), |end| {
			let session = MailboxSession::open(end, &*device, token)?;
			let welcome = session.welcome().clone();
			session.end()?;
			Ok::<_, SyncError>(welcome)
		});
		(welcome, served)
	};
	let (welcome, served) = open(&mut rng, &mut owner, &token);
	let welcome = welcome.expect("opened");
	assert!(welcome.owner);
	assert_eq!(welcome.mailbox, token.mailbox);
	assert!(
		matches!(served, Ok(Served::Mailbox { caller, logs }) if caller.key.id() == owner.id() && logs.is_empty())
	);
	// The same replica is answered again, as an owner device.
	let (again, _) = open(&mut rng, &mut owner, &token);
	assert!(again.expect("answered again").owner);
	// Any other is refused, and learns nothing.
	let (refused, served) = open(&mut rng, &mut other, &token);
	assert!(
		matches!(refused, Err(SyncError::Ended(Reason::Refused))),
		"{refused:?}"
	);
	assert!(
		matches!(served, Err(SyncError::NotAllowed(_))),
		"{served:?}"
	);
	// A token of another relay's, or whose time passed, opens nothing.
	let foreign = Token::sign(
		&Relay::new(&mut rng).key,
		MailboxId::from_random_bytes(rng.bytes()),
		1 << 30,
		relay.mailboxes.now() + DAY,
	);
	let (refused, _) = open(&mut rng, &mut other, &foreign);
	assert!(
		matches!(refused, Err(SyncError::Ended(Reason::Refused))),
		"{refused:?}"
	);
	let expired = relay.token(&mut rng);
	relay.mailboxes.set_now(expired.until + 1);
	let (refused, _) = open(&mut rng, &mut other, &expired);
	assert!(
		matches!(refused, Err(SyncError::Ended(Reason::Refused))),
		"{refused:?}"
	);
	// The owner then says hello by the mailbox's ID; a mailbox that the relay does not keep
	// refuses it.
	let (state, _) = relay.session(&mut rng, &mut owner, token.mailbox, |mut session, _| {
		let state = session.state()?;
		session.end()?;
		Ok(state)
	});
	assert_eq!(state.expect("the state").owners, [owner.id()]);
	let unknown = MailboxId::from_random_bytes(rng.bytes());
	let reason = relay.refused(&mut rng, &mut owner, unknown, |_, _| Ok(()));
	assert_eq!(reason, Reason::Refused);
}

#[test]
fn a_hello_for_another_connection_is_refused() {
	let (mut rng, relay, mut owner, _) = two_devices("hello elsewhere");
	let mailbox = relay.opened(&mut rng, &mut owner);
	let (ours, theirs) = pipes_bound(owner.endpoint(), relay.endpoint, rng.bytes(), rng.bytes());
	let (hello, served) = relay.connect_over(ours, theirs, |end| {
		MailboxSession::hello(end, &owner, mailbox).map(|_| ())
	});
	assert!(
		matches!(hello, Err(SyncError::Ended(Reason::Refused))),
		"{hello:?}"
	);
	assert!(
		matches!(served, Err(SyncError::NotAllowed(_))),
		"{served:?}"
	);
}

#[test]
fn each_request_is_for_whom_it_says() {
	let (mut rng, relay, mut owner, mut listed) = two_devices("permissions");
	let mailbox = relay.opened(&mut rng, &mut owner);
	let spaces = owner.spaces();
	// The owner device lists the other device in the first log only.
	let (set, _) = relay.session(&mut rng, &mut owner, mailbox, |mut session, _| {
		session.set_log(spaces[0], first(spaces[0]), vec![listed.id()])?;
		session.end()
	});
	set.expect("listed");
	let (welcome, _) = relay.session(&mut rng, &mut listed, mailbox, |session, _| {
		let welcome = session.welcome().clone();
		session.end()?;
		Ok(welcome)
	});
	let welcome = welcome.expect("a listed replica is answered");
	assert!(!welcome.owner);
	assert_eq!(welcome.logs, [spaces[0]]);
	// What only owner devices ask is refused to it, each ending the connection.
	let (log, other_log) = (spaces[0], spaces[1]);
	let asks: Vec<(&str, Ask)> = vec![
		(
			"set a log",
			Box::new(move |mut session, _| session.set_log(log, first(log), Vec::new())),
		),
		(
			"set the owners",
			Box::new(|mut session, device| session.set_owners(vec![device.id()])),
		),
		(
			"order",
			Box::new(move |mut session, _| session.order(Order::RemoveLog { log }).map(|_| ())),
		),
		("cancel", Box::new(|mut session, _| session.cancel(1))),
		("lift", Box::new(|mut session, _| session.lift(1))),
		(
			"set the wait",
			Box::new(|mut session, _| session.set_wait(60)),
		),
		(
			"add a key to a log not listed",
			Box::new(move |mut session, _| session.add_key(other_log, KeyId::from_bytes([7; 32]))),
		),
	];
	for (name, ask) in asks {
		assert_eq!(
			relay.refused(&mut rng, &mut listed, mailbox, ask),
			Reason::Refused,
			"{name}"
		);
	}
	// What any replica that may use a log asks, it may.
	let added = KeyId::from_bytes([7; 32]);
	let (asked, served) = relay.session(&mut rng, &mut listed, mailbox, |mut session, _| {
		let state = session.state()?;
		session.add_key(spaces[0], added)?;
		let pass = session.guest_pass()?;
		// An objection to an order that is not there changes nothing.
		session.object(99)?;
		session.end()?;
		Ok((state, pass))
	});
	served.expect("served");
	let (state, pass) = asked.expect("allowed");
	// It sees no owner devices, and only its log.
	assert_eq!(state.owners, Vec::<KeyId>::new());
	assert_eq!(state.logs.len(), 1);
	assert_eq!(state.logs[0].list, [listed.id()]);
	assert_eq!(
		pass.until,
		relay.mailboxes.now() + nibkeep_sync::mailbox::PASS_LIFETIME
	);
	// The key added may use the log until an owner device next sets its list.
	let (state, _) = relay.session(&mut rng, &mut owner, mailbox, |mut session, _| {
		let state = session.state()?;
		session.end()?;
		Ok(state)
	});
	let state = state.expect("the owner reads the state");
	assert_eq!(state.owners, [owner.id()]);
	assert_eq!(state.logs.len(), 2, "an owner device sees every log");
	assert_eq!(state.logs[0].added.len(), 1);
	assert_eq!(
		(state.logs[0].added[0].key, state.logs[0].added[0].by),
		(added, listed.id())
	);
	relay.list(&mut rng, &mut owner, mailbox, &[listed.id()]);
	let (state, _) = relay.session(&mut rng, &mut owner, mailbox, |mut session, _| {
		let state = session.state()?;
		session.end()?;
		Ok(state)
	});
	assert_eq!(state.expect("the state").logs[0].added.len(), 0);
	// A replica on no access list is refused at its hello.
	let keys = SpaceKeys::new(0, rng.key());
	let mut stranger = Device::new(&mut rng, &[(spaces[0], keys)]);
	assert_eq!(
		relay.refused(&mut rng, &mut stranger, mailbox, |_, _| Ok(())),
		Reason::Refused
	);
}

#[test]
fn a_replica_objects_to_orders_on_the_logs_it_uses() {
	let (mut rng, relay, mut owner, mut listed) = two_devices("objections");
	let mailbox = relay.opened(&mut rng, &mut owner);
	let spaces = owner.spaces();
	let (set, _) = relay.session(&mut rng, &mut owner, mailbox, |mut session, _| {
		session.set_log(spaces[0], first(spaces[0]), vec![listed.id()])?;
		session.end()
	});
	set.expect("listed");
	// An objection to an order on a log that the replica may not use is refused; on its own
	// log, it stops the order, until the owner device lifts it.
	let (numbers, _) = relay.session(&mut rng, &mut owner, mailbox, |mut session, _| {
		session.set_log(spaces[1], first(spaces[1]), Vec::new())?;
		let on_other = session.order(Order::RemoveLog { log: spaces[1] })?;
		let on_listed = session.order(Order::RemoveLog { log: spaces[0] })?;
		// An order that the mailbox holds already gets its number.
		let again = session.order(Order::RemoveLog { log: spaces[0] })?;
		assert_eq!(again, on_listed);
		session.end()?;
		Ok((on_other.expect("taken"), on_listed.expect("taken")))
	});
	let (on_other, on_listed) = numbers.expect("ordered");
	assert_eq!(
		relay.refused(&mut rng, &mut listed, mailbox, move |mut session, _| {
			session.object(on_other)
		}),
		Reason::Refused
	);
	let (objected, _) = relay.session(&mut rng, &mut listed, mailbox, move |mut session, _| {
		session.object(on_listed)?;
		let state = session.state()?;
		session.end()?;
		Ok(state)
	});
	let state = objected.expect("objected");
	let order = state
		.orders
		.iter()
		.find(|order| order.number == on_listed)
		.expect("listed");
	assert_eq!(
		(order.due, order.objections.as_slice()),
		(None, [listed.id()].as_slice())
	);
	assert!(
		state.orders.iter().all(|order| order.number != on_other),
		"it sees no order on a log of others"
	);
	let (after, _) = relay.session(&mut rng, &mut owner, mailbox, move |mut session, _| {
		session.lift(on_listed)?;
		session.cancel(on_other)?;
		let state = session.state()?;
		session.end()?;
		Ok(state)
	});
	let state = after.expect("lifted");
	assert_eq!(state.orders.len(), 1);
	assert!(state.orders[0].due.is_some());
	assert_eq!(state.orders[0].objections, Vec::<KeyId>::new());
}

#[test]
fn two_logs_sync_through_a_mailbox_both_ways() {
	let (mut rng, relay, mut owner, mut other) = two_devices("two logs");
	let mailbox = relay.opened(&mut rng, &mut owner);
	relay.list(&mut rng, &mut owner, mailbox, &[other.id()]);
	let spaces = owner.spaces();
	for (n, space) in spaces.iter().enumerate() {
		for wall in 1..=3 {
			owner.write(&mut rng, *space, wall * 1000 + n as u64);
		}
	}
	let synced = relay.sync(&mut rng, &mut owner, mailbox);
	assert_eq!(synced.mailbox, mailbox);
	// In the order of their IDs.
	let mut sorted = spaces.clone();
	sorted.sort_unstable();
	assert_eq!(
		synced.logs.iter().map(|log| log.space).collect::<Vec<_>>(),
		sorted
	);
	assert_eq!(totals(&synced), ((6, 0, 0), (0, 0, 0)));
	// The mailbox holds them, each with its author's key.
	for space in &spaces {
		let changes = relay.mailboxes.changes(mailbox, *space);
		assert_eq!(changes.len(), 3);
		for change in changes {
			assert_eq!(
				relay.mailboxes.keys_of(mailbox, *space, change),
				[owner.id()]
			);
		}
	}
	// The other device takes them from the mailbox.
	let synced = relay.sync(&mut rng, &mut other, mailbox);
	assert_eq!(totals(&synced), ((0, 0, 0), (6, 0, 0)));
	assert_eq!(other.held(), owner.held());
	// And the other way: what the other device writes comes to the owner device.
	other.write(&mut rng, spaces[1], 9000);
	let synced = relay.sync(&mut rng, &mut other, mailbox);
	assert_eq!(totals(&synced).0, (1, 0, 0));
	let synced = relay.sync(&mut rng, &mut owner, mailbox);
	assert_eq!(totals(&synced), ((0, 0, 0), (1, 0, 0)));
	assert_eq!(other.held(), owner.held());
	// Nothing moves after.
	let synced = relay.sync(&mut rng, &mut owner, mailbox);
	assert_eq!(totals(&synced), ((0, 0, 0), (0, 0, 0)));
	// The relay syncs only the logs that a replica may use.
	relay.list(&mut rng, &mut owner, mailbox, &[]);
	let (refused, _) = relay.session(&mut rng, &mut other, mailbox, |_, _| Ok(()));
	assert!(
		matches!(refused, Err(SyncError::Ended(Reason::Refused))),
		"{refused:?}"
	);
}

#[test]
fn blobs_go_to_a_mailbox_labelled_and_come_from_it() {
	let (mut rng, relay, mut owner, mut other) = two_devices("blobs");
	let mailbox = relay.opened(&mut rng, &mut owner);
	relay.list(&mut rng, &mut owner, mailbox, &[other.id()]);
	let space = owner.spaces()[0];
	owner.write(&mut rng, space, 1000);
	let small = owner.of_mut(space).add_blob(&mut rng, 3_000);
	let large = owner.of_mut(space).add_blob(&mut rng, 2 * MIB + 7);
	let sizes = |device: &Device, sealed: &Hash| device.of(space).blobs[sealed].len() as u64;
	let (small_size, large_size) = (sizes(&owner, &small), sizes(&owner, &large));
	let synced = relay.sync(&mut rng, &mut owner, mailbox);
	assert_eq!(
		totals(&synced),
		((1, 2, small_size + large_size), (0, 0, 0))
	);
	// Each is kept or temporary as its label said.
	let (bytes, kept) = relay
		.mailboxes
		.blob(mailbox, space, &small)
		.expect("the small blob");
	assert!(kept);
	assert_eq!(Hash::of(&bytes), small);
	let (_, kept) = relay
		.mailboxes
		.blob(mailbox, space, &large)
		.expect("the large blob");
	assert!(!kept);
	// The other device reads them.
	let synced = relay.sync(&mut rng, &mut other, mailbox);
	assert_eq!(
		totals(&synced),
		((0, 0, 0), (1, 2, small_size + large_size))
	);
	assert_eq!(other.held(), owner.held());
	// A release order makes the kept file temporary once the wait time has passed, and not
	// once it is cancelled.
	let release = |rng: &mut TestRng, owner: &mut Device| {
		let (released, _) = relay.session(rng, owner, mailbox, move |mut session, _| {
			let number = session.order(Order::Release {
				log: space,
				blobs: vec![small],
			})?;
			session.end()?;
			Ok(number)
		});
		released.expect("ordered").expect("taken")
	};
	let kept = || {
		relay
			.mailboxes
			.blob(mailbox, space, &small)
			.expect("held")
			.1
	};
	let number = release(&mut rng, &mut owner);
	assert!(kept(), "kept in the wait time");
	let (cancelled, _) = relay.session(&mut rng, &mut owner, mailbox, move |mut session, _| {
		session.cancel(number)?;
		session.end()
	});
	cancelled.expect("cancelled");
	let start = relay.mailboxes.now();
	relay.mailboxes.set_now(start + 31 * DAY);
	assert!(kept(), "kept once the order is cancelled");
	release(&mut rng, &mut owner);
	assert!(kept());
	relay.mailboxes.set_now(start + 62 * DAY);
	assert!(!kept(), "temporary once the wait time passed");
}

#[test]
fn a_blob_that_stopped_going_to_a_mailbox_goes_on_from_its_part() {
	let (mut rng, relay, mut owner, _) = two_devices("upload stops");
	let mailbox = relay.opened(&mut rng, &mut owner);
	let space = owner.spaces()[0];
	let sealed = owner.of_mut(space).add_blob(&mut rng, 3 * MIB);
	let size = owner.of(space).blobs[&sealed].len() as u64;
	// The mailbox stops after 100,000 bytes of the blob, and says so, unless the device,
	// still sending, finds the connection closed first.
	relay.mailboxes.stop_blobs_after(Some(100_000));
	let (synced, served) = relay.session(&mut rng, &mut owner, mailbox, |session, device| {
		let logs = device.spaces();
		session.sync(device, logs, &mut |_, _, _| true)
	});
	assert!(
		matches!(
			synced,
			Err(SyncError::Ended(Reason::Failed) | SyncError::Connection(_))
		),
		"{synced:?}"
	);
	assert!(served.is_err());
	assert_eq!(relay.mailboxes.part(mailbox, space, &sealed), Some(100_000));
	assert!(relay.mailboxes.blob(mailbox, space, &sealed).is_none());
	// The next sync sends the rest.
	relay.mailboxes.stop_blobs_after(None);
	let synced = relay.sync(&mut rng, &mut owner, mailbox);
	assert_eq!(totals(&synced).0, (0, 1, size - 100_000));
	let (bytes, kept) = relay
		.mailboxes
		.blob(mailbox, space, &sealed)
		.expect("whole");
	assert_eq!(Hash::of(&bytes), sealed);
	assert!(kept, "labelled as the first offer was");
	assert_eq!(relay.mailboxes.part(mailbox, space, &sealed), None);
}

#[test]
fn a_mailbox_that_stops_in_the_middle_of_a_blob_leaves_a_part_that_goes_on() {
	let (mut rng, relay, mut owner, mut other) = two_devices("download stops");
	let mailbox = relay.opened(&mut rng, &mut owner);
	relay.list(&mut rng, &mut owner, mailbox, &[other.id()]);
	let space = owner.spaces()[0];
	let sealed = owner.of_mut(space).add_blob(&mut rng, 3 * MIB);
	let size = owner.of(space).blobs[&sealed].len() as u64;
	relay.sync(&mut rng, &mut owner, mailbox);
	// The mailbox stops once it sent a mebibyte.
	relay.mailboxes.stop_blobs_after(Some(MIB as u64));
	let (synced, served) = relay.session(&mut rng, &mut other, mailbox, |session, device| {
		let logs = device.spaces();
		session.sync(device, logs, &mut |_, _, _| true)
	});
	assert!(
		matches!(
			synced,
			Err(SyncError::Ended(Reason::Failed) | SyncError::Connection(_))
		),
		"{synced:?}"
	);
	assert!(served.is_err());
	let replica = other.of(space);
	assert!(!replica.blobs.contains_key(&sealed));
	assert_eq!(
		replica.parts[&sealed].len(),
		MIB,
		"what came stays as a part"
	);
	// The next sync reads the rest from the part's end.
	relay.mailboxes.stop_blobs_after(None);
	let synced = relay.sync(&mut rng, &mut other, mailbox);
	assert_eq!(totals(&synced).1, (0, 1, size - MIB as u64));
	assert_eq!(Hash::of(&other.of(space).blobs[&sealed]), sealed);
	assert_eq!(other.held(), owner.held());
}

#[test]
fn a_connection_cut_in_the_middle_of_a_blob_leaves_a_part_at_the_mailbox() {
	let (mut rng, relay, mut owner, _) = two_devices("cut");
	let mailbox = relay.opened(&mut rng, &mut owner);
	let space = owner.spaces()[0];
	let sealed = owner.of_mut(space).add_blob(&mut rng, 3 * MIB);
	let size = owner.of(space).blobs[&sealed].len() as u64;
	// The device's end is cut after more and more messages, until some of the blob came.
	let mut part = None;
	for budget in 1..64 {
		let (ours, theirs) = pipes(owner.endpoint(), relay.endpoint, rng.bytes(), Some(budget));
		let (synced, served) = relay.connect_over(ours, theirs, |end| {
			let session = MailboxSession::hello(end, &owner, mailbox)?;
			let logs = owner.spaces();
			session.sync(&mut owner, logs, &mut |_, _, _| true)
		});
		assert!(
			synced.is_err() && served.is_err(),
			"cut before the blob came whole"
		);
		if let Some(came) = relay
			.mailboxes
			.part(mailbox, space, &sealed)
			.filter(|came| *came > 0)
		{
			part = Some(came);
			break;
		}
	}
	let part = part.expect("a cut left a part");
	assert!(part < size && part % MIB as u64 == 0, "{part}");
	// The next sync sends the rest.
	let synced = relay.sync(&mut rng, &mut owner, mailbox);
	assert_eq!(totals(&synced).0, (0, 1, size - part));
	assert_eq!(
		Hash::of(
			&relay
				.mailboxes
				.blob(mailbox, space, &sealed)
				.expect("whole")
				.0
		),
		sealed
	);
}

#[test]
fn a_mailbox_refuses_what_breaks_its_limits() {
	let (mut rng, relay, mut owner, _) = two_devices("limits");
	let mailbox = relay.opened(&mut rng, &mut owner);
	// A wait time under the relay's breaks the protocol; one in bounds is taken.
	let reason = relay.refused(&mut rng, &mut owner, mailbox, |mut session, _| {
		session.set_wait(7)
	});
	assert_eq!(reason, Reason::Failed);
	let (set, _) = relay.session(&mut rng, &mut owner, mailbox, |mut session, _| {
		session.set_wait(60)?;
		let state = session.state()?;
		session.end()?;
		Ok(state.wait)
	});
	assert_eq!(set.expect("set"), 60);
	// Another first change of a log that the mailbox holds breaks it.
	let space = owner.spaces()[0];
	let reason = relay.refused(&mut rng, &mut owner, mailbox, move |mut session, _| {
		session.set_log(space, ChangeId::from_hash(Hash::of(b"another")), Vec::new())
	});
	assert_eq!(reason, Reason::Failed);
	// An order of what the mailbox does not hold is not taken.
	let (ordered, _) = relay.session(&mut rng, &mut owner, mailbox, |mut session, _| {
		let unknown = session.order(Order::RemoveLog {
			log: SpaceId::from_bytes([9; 16]),
		})?;
		let purge = session.order(Order::Purge {
			log: space,
			change: first(space),
		})?;
		session.end()?;
		Ok((unknown, purge))
	});
	assert_eq!(ordered.expect("answered"), (None, None));
	// A 257th log breaks it.
	let (added, _) = relay.session(&mut rng, &mut owner, mailbox, |mut session, _| {
		for n in 0..254_u16 {
			let mut bytes = [0; 16];
			bytes[..2].copy_from_slice(&n.to_be_bytes());
			let log = SpaceId::from_bytes(bytes);
			session.set_log(log, first(log), Vec::new())?;
		}
		session.end()
	});
	added.expect("256 logs");
	let reason = relay.refused(&mut rng, &mut owner, mailbox, |mut session, _| {
		let log = SpaceId::from_bytes([0xff; 16]);
		session.set_log(log, first(log), Vec::new())
	});
	assert_eq!(reason, Reason::Failed);
	// A 17th guest pass is refused while 16 work.
	let (passes, _) = relay.session(&mut rng, &mut owner, mailbox, |mut session, _| {
		let passes = (0..16)
			.map(|_| session.guest_pass())
			.collect::<Result<Vec<_>, _>>()?;
		session.end()?;
		Ok(passes)
	});
	let passes = passes.expect("16 passes");
	assert_eq!(
		passes
			.iter()
			.map(|pass| pass.pass)
			.collect::<BTreeSet<_>>()
			.len(),
		16
	);
	let reason = relay.refused(&mut rng, &mut owner, mailbox, |mut session, _| {
		session.guest_pass()
	});
	assert_eq!(reason, Reason::Busy);
	// A pass works once, for the endpoint that presents it.
	let new_device: [u8; 32] = rng.bytes();
	let (until, served) = relay.connect(&mut rng, new_device, |end| {
		present_guest(end, &passes[0].pass)
	});
	let until = until.expect("the pass works");
	assert_eq!(served.expect("served"), Served::Guest { until });
	assert_eq!(relay.mailboxes.forwards(&new_device), Some(until));
	let (again, _) = relay.connect(&mut rng, new_device, |end| {
		present_guest(end, &passes[0].pass)
	});
	assert!(
		matches!(again, Err(SyncError::Ended(Reason::Refused))),
		"{again:?}"
	);
	// One that expired works no more.
	relay.mailboxes.set_now(passes[1].until + 1);
	let (expired, _) = relay.connect(&mut rng, new_device, |end| {
		present_guest(end, &passes[1].pass)
	});
	assert!(
		matches!(expired, Err(SyncError::Ended(Reason::Refused))),
		"{expired:?}"
	);
}

#[test]
fn a_mailbox_ordered_closed_syncs_nothing_until_the_order_is_cancelled() {
	let (mut rng, relay, mut owner, mut other) = two_devices("close");
	let mailbox = relay.opened(&mut rng, &mut owner);
	relay.list(&mut rng, &mut owner, mailbox, &[other.id()]);
	let space = owner.spaces()[0];
	owner.write(&mut rng, space, 1000);
	let (closed, _) = relay.session(&mut rng, &mut owner, mailbox, |mut session, _| {
		let number = session.order(Order::Close)?;
		session.end()?;
		Ok(number)
	});
	let number = closed.expect("ordered").expect("taken");
	// The mailbox takes nothing, and sends nothing; a replica that uses it still objects.
	let synced = relay.sync(&mut rng, &mut owner, mailbox);
	assert_eq!(totals(&synced).1, (0, 0, 0));
	assert_eq!(
		relay.mailboxes.changes(mailbox, space),
		Vec::<ChangeId>::new()
	);
	let (objected, _) = relay.session(&mut rng, &mut other, mailbox, move |mut session, _| {
		session.object(number)?;
		let state = session.state()?;
		session.end()?;
		Ok(state)
	});
	let state = objected.expect("objected");
	assert_eq!(state.orders.len(), 1);
	assert_eq!(state.orders[0].objections, [other.id()]);
	// Once the owner device cancels it, the mailbox syncs again.
	let (cancelled, _) = relay.session(&mut rng, &mut owner, mailbox, move |mut session, _| {
		session.cancel(number)?;
		session.end()
	});
	cancelled.expect("cancelled");
	let synced = relay.sync(&mut rng, &mut owner, mailbox);
	assert_eq!(totals(&synced).0, (1, 0, 0));
	let synced = relay.sync(&mut rng, &mut other, mailbox);
	assert_eq!(totals(&synced).1, (1, 0, 0));
}

#[test]
fn a_replica_whose_key_was_added_adds_none() {
	let (mut rng, relay, mut owner, mut listed) = two_devices("added-adds-none");
	let mailbox = relay.opened(&mut rng, &mut owner);
	let log = owner.spaces()[0];
	relay.list(&mut rng, &mut owner, mailbox, &[listed.id()]);
	let keys = SpaceKeys::new(0, rng.key());
	let mut added = Device::new(&mut rng, &[(log, keys)]);
	let key = added.id();
	let (asked, _) = relay.session(&mut rng, &mut listed, mailbox, move |mut session, _| {
		session.add_key(log, key)?;
		session.end()
	});
	asked.expect("a listed replica adds a key");
	// The added replica uses the log, but adds no key of its own: else one replica could
	// chain keys without end.
	let (welcome, _) = relay.session(&mut rng, &mut added, mailbox, |session, _| {
		let welcome = session.welcome().clone();
		session.end()?;
		Ok(welcome)
	});
	assert_eq!(welcome.expect("answered").logs, [log]);
	let reason = relay.refused(&mut rng, &mut added, mailbox, move |mut session, _| {
		session.add_key(log, KeyId::from_bytes([8; 32]))
	});
	assert_eq!(reason, Reason::Refused);
}

#[test]
fn a_mailbox_takes_at_most_sixty_four_orders_at_once() {
	let (mut rng, relay, mut owner, _) = two_devices("sixty-four-orders");
	let mailbox = relay.opened(&mut rng, &mut owner);
	let (numbers, _) = relay.session(&mut rng, &mut owner, mailbox, |mut session, _| {
		let mut numbers = Vec::new();
		for n in 0..=nibkeep_sync::mailbox::MOST_ORDERS {
			let mut bytes = [0; 16];
			bytes[..2].copy_from_slice(&u16::try_from(n).expect("small").to_be_bytes());
			let log = SpaceId::from_bytes(bytes);
			session.set_log(log, first(log), Vec::new())?;
			numbers.push(session.order(Order::RemoveLog { log })?);
		}
		// The same order again gets its number.
		let again = session.order(Order::RemoveLog {
			log: SpaceId::from_bytes([0; 16]),
		})?;
		session.end()?;
		Ok((numbers, again))
	});
	let (numbers, again) = numbers.expect("answered");
	assert!(numbers[..64].iter().all(Option::is_some));
	assert_eq!(numbers[64], None, "a 65th order is not taken");
	assert_eq!(again, numbers[0]);
}

/// Opens a mailbox as `owner` with `token`, which adds a log of each space it holds.
fn open_with(relay: &Relay, rng: &mut TestRng, owner: &mut Device, token: &Token) {
	let (opened, served) = relay.connect(rng, owner.endpoint(), |end| {
		let mut session = MailboxSession::open(end, &*owner, token)?;
		for space in owner.spaces() {
			session.set_log(space, first(space), Vec::new())?;
		}
		session.end()
	});
	served.expect("the relay answered");
	opened.expect("the token opened the mailbox");
}

/// Presents `token` as `device`: the state that the relay then gives, or how it ended.
fn present(
	relay: &Relay,
	rng: &mut TestRng,
	device: &mut Device,
	token: &Token,
) -> Result<nibkeep_sync::mailbox::MailboxState, SyncError> {
	let (state, _) = relay.connect(rng, device.endpoint(), |end| {
		let mut session = MailboxSession::open(end, &*device, token)?;
		let state = session.state()?;
		session.end()?;
		Ok(state)
	});
	state
}

#[test]
fn a_token_of_an_issuer_that_the_relay_trusts_opens_a_mailbox_and_renews_its_plan() {
	let (mut rng, relay, mut owner, mut other) = two_devices("issuers");
	let issuer = Ed25519SigningKey::from_bytes(&rng.bytes());
	let mailbox = MailboxId::from_random_bytes(rng.bytes());
	let now = relay.mailboxes.now();
	let plan = |storage, ends| Plan {
		storage,
		forwards: true,
		ends: Some(ends),
	};
	let token = |serial, storage, ends| {
		Token::sign_plan(&issuer, mailbox, serial, plan(storage, ends), now + DAY)
	};
	// An issuer that the relay does not list opens nothing.
	let first_token = token(1, 1 << 30, now + 30 * DAY);
	assert!(matches!(
		present(&relay, &mut rng, &mut owner, &first_token),
		Err(SyncError::Ended(Reason::Refused))
	));
	relay.mailboxes.trust(*issuer.verifying_key().as_bytes());
	let state = present(&relay, &mut rng, &mut owner, &first_token).expect("opened");
	assert_eq!(
		(state.storage, state.forwards, state.ends, state.destroys),
		(1 << 30, true, Some(now + 30 * DAY), None)
	);
	// A newer token renews the plan for an owner device; an older or the same changes
	// nothing, and still answers it.
	let renewal = token(2, 2 << 30, now + 60 * DAY);
	let state = present(&relay, &mut rng, &mut owner, &renewal).expect("renewed");
	assert_eq!((state.storage, state.ends), (2 << 30, Some(now + 60 * DAY)));
	let state = present(&relay, &mut rng, &mut owner, &first_token).expect("answered");
	assert_eq!((state.storage, state.ends), (2 << 30, Some(now + 60 * DAY)));
	// Another replica renews nothing, even one listed, and is refused; so is a token of the
	// relay's own key for the mailbox, as the plan's issuer is another.
	relay.list(&mut rng, &mut owner, mailbox, &[other.id()]);
	let newer = token(3, 3 << 30, now + 90 * DAY);
	assert!(matches!(
		present(&relay, &mut rng, &mut other, &newer),
		Err(SyncError::Ended(Reason::Refused))
	));
	let own = Token::sign_plan(
		&relay.key,
		mailbox,
		9,
		plan(9 << 30, now + 90 * DAY),
		now + DAY,
	);
	assert!(matches!(
		present(&relay, &mut rng, &mut owner, &own),
		Err(SyncError::Ended(Reason::Refused))
	));
	assert_eq!(
		relay.mailboxes.plan(mailbox),
		Some(plan(2 << 30, now + 60 * DAY))
	);
	// A token whose plan ended opens no mailbox.
	let ended = Token::sign_plan(
		&issuer,
		MailboxId::from_random_bytes(rng.bytes()),
		1,
		plan(1 << 30, now),
		now + DAY,
	);
	assert!(matches!(
		present(&relay, &mut rng, &mut owner, &ended),
		Err(SyncError::Ended(Reason::Refused))
	));
}

#[test]
fn a_mailbox_whose_plan_ended_takes_nothing_gives_what_it_holds_and_goes() {
	let (mut rng, relay, mut owner, mut other) = two_devices("plan ended");
	let now = relay.mailboxes.now();
	let token = Token::sign_plan(
		&relay.key,
		MailboxId::from_random_bytes(rng.bytes()),
		1,
		Plan {
			storage: 1 << 30,
			forwards: true,
			ends: Some(now + DAY),
		},
		now + DAY,
	);
	let mailbox = token.mailbox;
	open_with(&relay, &mut rng, &mut owner, &token);
	relay.list(&mut rng, &mut owner, mailbox, &[other.id()]);
	let space = owner.spaces()[0];
	owner.write(&mut rng, space, 1000);
	relay.sync(&mut rng, &mut owner, mailbox);
	// The plan ends: the state says when the relay destroys the mailbox, which gives no
	// guest pass and takes nothing more, while a replica still takes what it holds.
	relay.mailboxes.set_now(now + DAY);
	owner.write(&mut rng, space, 2000);
	owner.of_mut(space).add_blob(&mut rng, 3_000);
	let (state, _) = relay.session(&mut rng, &mut owner, mailbox, |mut session, _| {
		let state = session.state()?;
		session.end()?;
		Ok(state)
	});
	let state = state.expect("the state");
	assert!(state.ended());
	assert_eq!(state.destroys, Some(now + DAY + 30 * DAY));
	let reason = relay.refused(&mut rng, &mut owner, mailbox, |mut session, _| {
		session.guest_pass().map(|_| ())
	});
	assert_eq!(reason, Reason::Refused);
	let (synced, served) = relay.session(&mut rng, &mut owner, mailbox, |session, device| {
		let logs = device.spaces();
		session.take(device, logs, &mut |_, _, _| true)
	});
	served.expect("the relay synced");
	assert_eq!(totals(&synced.expect("synced")), ((0, 0, 0), (0, 0, 0)));
	// A replica that sends all the same, as one of an older version, has nothing taken.
	relay.sync(&mut rng, &mut owner, mailbox);
	assert_eq!(relay.mailboxes.changes(mailbox, space).len(), 1);
	let synced = relay.sync(&mut rng, &mut other, mailbox);
	assert_eq!(
		totals(&synced).1.0,
		1,
		"the first change comes, the second not"
	);
	// Once the relay's wait time has passed since the plan's end, the mailbox is gone.
	relay.mailboxes.set_now(now + DAY + 30 * DAY);
	let reason = relay.refused(&mut rng, &mut owner, mailbox, |_, _| Ok(()));
	assert_eq!(reason, Reason::Refused);
}

#[test]
fn a_renewal_before_the_mailbox_goes_brings_it_back() {
	let (mut rng, relay, mut owner, _) = two_devices("renewed late");
	let now = relay.mailboxes.now();
	let plan = |ends| Plan {
		storage: 1 << 30,
		forwards: false,
		ends: Some(ends),
	};
	let mailbox = MailboxId::from_random_bytes(rng.bytes());
	let token =
		|serial, ends, until| Token::sign_plan(&relay.key, mailbox, serial, plan(ends), until);
	open_with(
		&relay,
		&mut rng,
		&mut owner,
		&token(1, now + DAY, now + DAY),
	);
	// A plan that does not forward gives no guest pass, even while it runs.
	let reason = relay.refused(&mut rng, &mut owner, mailbox, |mut session, _| {
		session.guest_pass().map(|_| ())
	});
	assert_eq!(reason, Reason::Refused);
	relay.mailboxes.set_now(now + 10 * DAY);
	let state = present(
		&relay,
		&mut rng,
		&mut owner,
		&token(2, now + 40 * DAY, now + 11 * DAY),
	)
	.expect("renewed");
	assert_eq!((state.ends, state.destroys), (Some(now + 40 * DAY), None));
	let space = owner.spaces()[0];
	owner.write(&mut rng, space, 1000);
	relay.sync(&mut rng, &mut owner, mailbox);
	assert_eq!(relay.mailboxes.changes(mailbox, space).len(), 1);
	// Past the first plan's end and its wait, the renewed mailbox stays.
	relay.mailboxes.set_now(now + 32 * DAY);
	let (state, _) = relay.session(&mut rng, &mut owner, mailbox, |mut session, _| {
		let state = session.state()?;
		session.end()?;
		Ok(state)
	});
	assert!(!state.expect("still there").ended());
}
