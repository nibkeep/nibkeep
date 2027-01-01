//! A relay's mailboxes at their own endpoint on this computer: a replica opens one with a
//! token and syncs with it, a guest pass works from another endpoint, the relay answers two
//! connections at once from one endpoint, and its endpoint speaks no other protocol.

use std::collections::BTreeSet;
use std::convert::Infallible;
use std::time::{Duration, Instant};

use nibkeep_base::{ChangeId, Hash, MailboxId, SpaceId, StatementId};
use nibkeep_crypto::{Ed25519Signature, ShortKey, SigningKey};
use nibkeep_log::{Parcel, WrappedBlobKey, WrappedKey};
use nibkeep_net::testing::TestMailbox;
use nibkeep_net::{NetError, Network, Options, Protocol, endpoint_text};
use nibkeep_sync::mailbox::{MailboxSession, MemoryMailboxes, present_guest, z_base_32};
use nibkeep_sync::{BlobBytes, Holder, Holding, Peer, Reason, SyncError};

const TIMEOUT: Duration = Duration::from_secs(20);

/// A replica of one space, which holds nothing in it yet.
struct Empty {
	key: SigningKey,
	space: SpaceId,
}

impl Holder for Empty {
	type Error = Infallible;

	fn short_key(&self) -> ShortKey {
		self.key.short_key()
	}

	fn sign_ed25519(&self, context: &'static str, message: &[u8]) -> Ed25519Signature {
		self.key.sign_ed25519(context, message)
	}

	fn spaces_with(&self, _: &ShortKey) -> Result<Vec<SpaceId>, Infallible> {
		Ok(vec![self.space])
	}

	fn holdings(&self, _: SpaceId) -> Result<Vec<Holding>, Infallible> {
		Ok(Vec::new())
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

	fn parcel(&self, _: SpaceId, _: &Peer, _: ChangeId) -> Result<Option<Parcel>, Infallible> {
		Ok(None)
	}

	fn blob(&self, _: SpaceId, _: &Hash) -> Result<Option<(u64, BlobBytes<'_>)>, Infallible> {
		Ok(None)
	}

	fn receive_change(&mut self, _: SpaceId, _: &Peer, _: Parcel) -> Result<bool, Infallible> {
		Ok(false)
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

/// An endpoint of a replica's that only connects.
fn device(secret: u8) -> Network {
	let options = Options {
		accept: false,
		..Options::LOCAL
	};
	Network::start(&[secret; 32], options).expect("starts")
}

#[test]
fn a_replica_opens_a_mailbox_at_its_endpoint_and_syncs_there() {
	let relay = TestMailbox::start(&[21; 32]);
	assert_eq!(relay.endpoint(), nibkeep_net::endpoint_of(&[21; 32]));
	// The endpoint's key signs the tokens, and the link names it as the network does.
	let token = relay.token(MailboxId::from_bytes([1; 16]), 1 << 30);
	assert!(token.verify());
	assert_eq!(token.issuer, relay.endpoint());
	assert_eq!(
		z_base_32(&relay.endpoint()),
		endpoint_text(&relay.endpoint())
	);
	let link = relay.link(token).to_string();
	let prefix = format!(
		"nibkeep:mailbox/{}?at=127.0.0.1:",
		endpoint_text(&relay.endpoint())
	);
	assert!(link.starts_with(&prefix), "{link}");
	let network = device(22);
	let mut holder = Empty {
		key: SigningKey::from_bytes(&[23; 32]),
		space: SpaceId::from_bytes([5; 16]),
	};
	let mut connection = network
		.connect_mailbox(relay.endpoint(), &relay.addresses(), TIMEOUT)
		.expect("connects");
	let mut session = MailboxSession::open(&mut connection, &holder, &token).expect("opens");
	assert!(session.welcome().owner);
	let first = ChangeId::from_hash(Hash::of(b"first"));
	session
		.set_log(holder.space, first, Vec::new())
		.expect("adds a log");
	let pass = session.guest_pass().expect("a pass");
	let space = holder.space;
	let synced = session
		.sync(&mut holder, vec![space], Vec::new(), &mut |_, _, _| true)
		.expect("syncs");
	assert_eq!(synced.mailbox, token.mailbox);
	assert_eq!(synced.logs.len(), 1);
	assert_eq!(synced.logs[0].space, holder.space);
	connection.close();
	// The pass works once, from the endpoint of a new device.
	let guest = device(24);
	let mut connection = guest
		.connect_mailbox(relay.endpoint(), &relay.addresses(), TIMEOUT)
		.expect("connects");
	let until = present_guest(&mut connection, &pass.pass).expect("the pass works");
	connection.close();
	assert_eq!(relay.mailboxes().forwards(&guest.endpoint()), Some(until));
	let mut connection = guest
		.connect_mailbox(relay.endpoint(), &relay.addresses(), TIMEOUT)
		.expect("connects");
	let again = present_guest(&mut connection, &pass.pass);
	assert!(
		matches!(again, Err(SyncError::Ended(Reason::Refused))),
		"{again:?}"
	);
}

#[test]
fn a_relay_answers_two_connections_from_one_endpoint_at_once() {
	let relay = TestMailbox::start(&[31; 32]);
	let token = relay.token(MailboxId::from_bytes([2; 16]), 1 << 30);
	let network = device(32);
	let holder = Empty {
		key: SigningKey::from_bytes(&[33; 32]),
		space: SpaceId::from_bytes([6; 16]),
	};
	let connect = || {
		network
			.connect_mailbox(relay.endpoint(), &relay.addresses(), TIMEOUT)
			.expect("connects")
	};
	let mut opening = connect();
	MailboxSession::open(&mut opening, &holder, &token)
		.expect("opens")
		.end()
		.expect("ends");
	opening.close();
	// Two sessions wait for their requests; a third is busy.
	let (mut first, mut second, mut third) = (connect(), connect(), connect());
	let one = MailboxSession::hello(&mut first, &holder, token.mailbox).expect("answered");
	let two = MailboxSession::hello(&mut second, &holder, token.mailbox).expect("answered");
	let busy = MailboxSession::hello(&mut third, &holder, token.mailbox).map(|_| ());
	assert!(
		matches!(busy, Err(SyncError::Ended(Reason::Busy))),
		"{busy:?}"
	);
	assert_eq!(relay.connections(), 2);
	// Once one ends, another is answered.
	one.end().expect("ends");
	first.close();
	let started = Instant::now();
	while relay.connections() > 1 {
		assert!(started.elapsed() < TIMEOUT, "the connection ended");
		std::thread::sleep(Duration::from_millis(20));
	}
	let mut fourth = connect();
	MailboxSession::hello(&mut fourth, &holder, token.mailbox)
		.expect("answered")
		.end()
		.expect("ends");
	two.end().expect("ends");
}

/// A replica that goes on asking would hold one of the relay's places for good.
#[test]
fn a_connection_to_a_mailbox_ends_once_it_lasted_as_long_as_it_may() {
	let longest = Duration::from_secs(1);
	let relay = TestMailbox::serve_each(&[51; 32], MemoryMailboxes::new(), longest);
	let token = relay.token(MailboxId::from_bytes([3; 16]), 1 << 30);
	let network = device(52);
	let holder = Empty {
		key: SigningKey::from_bytes(&[53; 32]),
		space: SpaceId::from_bytes([7; 16]),
	};
	let mut connection = network
		.connect_mailbox(relay.endpoint(), &relay.addresses(), TIMEOUT)
		.expect("connects");
	let started = Instant::now();
	let mut session = MailboxSession::open(&mut connection, &holder, &token).expect("opens");
	session.state().expect("its state");
	while session.state().is_ok() {
		assert!(started.elapsed() < TIMEOUT, "it is still answered");
		std::thread::sleep(Duration::from_millis(50));
	}
	while relay.connections() > 0 {
		assert!(started.elapsed() < TIMEOUT, "it still has its place");
		std::thread::sleep(Duration::from_millis(20));
	}
}

#[test]
fn a_mailbox_endpoint_speaks_its_protocol_alone() {
	let relay = TestMailbox::start(&[41; 32]);
	let network = device(42);
	let sync = network.connect_at(
		relay.endpoint(),
		&relay.addresses(),
		Protocol::Sync,
		TIMEOUT,
	);
	let sync = sync.err();
	assert!(matches!(sync, Some(NetError::Unsupported)), "{sync:?}");
	// And a replica's endpoint takes no connection to mailboxes.
	let replica = Network::start(&[43; 32], Options::LOCAL).expect("starts");
	let mailbox = network.connect_mailbox(replica.endpoint(), &replica.local_addresses(), TIMEOUT);
	let mailbox = mailbox.err();
	assert!(
		matches!(mailbox, Some(NetError::Unsupported)),
		"{mailbox:?}"
	);
}
