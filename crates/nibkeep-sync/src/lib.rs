//! How NibKeep replicas pair and sync their spaces: the messages they send, reconciling
//! what two replicas hold with negentropy, and the exchanges of pairing and syncing, which
//! run over any [`Transport`] and work on the replica's data through the traits
//! [`Holder`] and [`Sponsoring`]. The crate does no I/O of its own, so that the simulation
//! can run many replicas in one process.
//!
//! The protocol is specified in `docs/spec/sync.md`, and the reasons for it are in
//! `docs/Technical-design.md`, section 10.

mod blob;
mod error;
mod invite;
pub mod mailbox;
mod message;
mod pack;
mod pair;
mod proof;
mod reconcile;
mod session;
mod side;
mod transport;

pub use blob::{BLOBS_AT_ONCE, Keeps, initiate_blobs, respond_blobs};
pub use error::{Reason, SyncError};
pub use invite::{Accepting, Invitation, Inviting, accept, invite};
pub use message::end_message;
pub use pack::{MOST_PACK_BLOB, PACK_SIZE, PackItem, PackReader, pack_header, pack_item};
pub use pair::{Joined, Sponsored, Sponsoring, join, joined, refuse, sponsor};
pub use proof::{
	CHALLENGES_AT_ONCE, Challenge, MOST_RANGE_LEN, MOST_RANGES, RANGE_LEN, RANGES, Range,
};
pub use reconcile::{Holding, Listed, item_id};
pub use session::{
	BlobBytes, Counts, Holder, Peer, SpaceSynced, Synced, hello_of, initiate, initiate_apart,
	respond,
};
pub use transport::{MAX_MESSAGE_LEN, Transport, TransportError};

/// How many listings by a recovery code an initiator's hello carries at most: one for each
/// space or group that lists it by a code ([Sync](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/sync.md#3-syncing)).
pub const MOST_INTRODUCTIONS: usize = 1024;

/// What the fuzz targets reach: reading the messages that other devices send.
#[doc(hidden)]
pub mod fuzzing {
	use nibkeep_base::{Hash, SpaceId};

	use crate::blob::{BlobMessage, BlobRead};
	use crate::message::{InviteMessage, Item, PairMessage, SyncMessage};
	use crate::reconcile::Reconciling;
	use crate::{Holding, Reason};

	/// Reads a message of pairing, and writes it out again, if it is one.
	#[must_use]
	pub fn pair_message(bytes: &[u8]) -> Option<Vec<u8>> {
		PairMessage::decode(bytes)
			.ok()
			.map(|message| message.encode())
	}

	/// Reads a message of an invitation, and writes it out again, if it is one.
	#[must_use]
	pub fn invite_message(bytes: &[u8]) -> Option<Vec<u8>> {
		InviteMessage::decode(bytes)
			.ok()
			.map(|message| message.encode())
	}

	/// Reads a message of syncing, and writes it out again, if it is one.
	#[must_use]
	pub fn sync_message(bytes: &[u8]) -> Option<Vec<u8>> {
		SyncMessage::decode(bytes)
			.ok()
			.map(|message| message.encode())
	}

	/// Reads a message of `nibkeep/blob/1`, and writes it out again, if it is one.
	#[must_use]
	pub fn blob_message(bytes: &[u8]) -> Option<Vec<u8>> {
		BlobMessage::decode(bytes)
			.ok()
			.map(|message| message.encode())
	}

	/// Messages of `nibkeep/blob/1`, as seeds for the fuzz targets.
	#[must_use]
	pub fn blob_samples() -> Named {
		let space = SpaceId::from_bytes([5; 16]);
		let sealed = Hash::of(b"sealed");
		let signing = nibkeep_crypto::SigningKey::from_bytes(&[6; 32]);
		vec![
			("end", BlobMessage::End(Reason::Refused).encode()),
			(
				"hello",
				BlobMessage::Hello(
					Box::new(signing.short_key()),
					signing.sign_ed25519("sample", b"hello"),
				)
				.encode(),
			),
			(
				"read",
				BlobMessage::Read(
					space,
					vec![
						BlobRead {
							sealed,
							offset: 0,
							len: None,
						},
						BlobRead {
							sealed,
							offset: 1 << 20,
							len: Some(4096),
						},
					],
				)
				.encode(),
			),
			("follows", BlobMessage::Follows(sealed, Some(7)).encode()),
			("follows-not", BlobMessage::Follows(sealed, None).encode()),
			("ended", BlobMessage::Ended(space).encode()),
			(
				"offer",
				BlobMessage::Offer(
					space,
					vec![crate::side::Offered {
						sealed,
						size: std::num::NonZeroU64::new(7).expect("not 0"),
						kept: None,
					}],
				)
				.encode(),
			),
			(
				"offer-labelled",
				BlobMessage::Offer(
					space,
					vec![
						crate::side::Offered {
							sealed,
							size: std::num::NonZeroU64::new(7).expect("not 0"),
							kept: Some(true),
						},
						crate::side::Offered {
							sealed: Hash::of(b"temporary"),
							size: std::num::NonZeroU64::new(1 << 30).expect("not 0"),
							kept: Some(false),
						},
					],
				)
				.encode(),
			),
			(
				"offsets",
				BlobMessage::Offsets(space, vec![Some(3), None]).encode(),
			),
			("bytes", BlobMessage::Bytes(b"sealed!".to_vec()).encode()),
			("kept", BlobMessage::Kept(space, 1).encode()),
			("done", BlobMessage::Done.encode()),
		]
	}

	/// Tokens, and the links to a mailbox, of a guest pass and for a recovery, as seeds.
	fn sample_links(
		relay: &nibkeep_crypto::Ed25519SigningKey,
		token: crate::mailbox::Token,
	) -> [(&'static str, u8, Vec<u8>); 5] {
		use crate::mailbox::{GuestLink, MailboxLink, Plan, RecoveryLink, Token};

		let link = MailboxLink {
			relay: *relay.verifying_key().as_bytes(),
			at: "relay.example.org:53340".to_owned(),
			token,
		};
		let guest = GuestLink {
			relay: *relay.verifying_key().as_bytes(),
			at: "[2001:db8::1]:53340".to_owned(),
			pass: [2; 16],
		};
		let recover = RecoveryLink {
			relay: link.relay,
			at: link.at.clone(),
		};
		let forwarding = Token::sign_plan(
			relay,
			&link.relay,
			token.mailbox,
			2,
			Plan::forwarding(),
			1_800_000_000_000,
		);
		[
			("token", 4, token.to_bytes()),
			("forwarding-token", 4, forwarding.to_bytes()),
			("recovery-link", 7, recover.to_string().into_bytes()),
			("link", 5, link.to_string().into_bytes()),
			("guest-link", 6, guest.to_string().into_bytes()),
		]
	}

	/// A mailbox's state, as a seed.
	fn sample_state(
		log: SpaceId,
		change: nibkeep_base::ChangeId,
		key: nibkeep_crypto::KeyId,
		other: nibkeep_crypto::KeyId,
	) -> crate::mailbox::MailboxState {
		use crate::mailbox::{
			AddedKey, Leaving, LeavingOwner, LogState, MailboxState, Order, OrderState,
			RecoveryJoin, RecoveryState,
		};

		MailboxState {
			storage: Some(1 << 30),
			used: 4096,
			wait: 30,
			upload: 1 << 28,
			uploaded: 512,
			owners: vec![key],
			logs: vec![LogState {
				log,
				first: change,
				list: vec![key, other],
				added: vec![AddedKey {
					key: other,
					by: key,
				}],
				leaving: vec![Leaving {
					key: other,
					until: 1_802_592_000_000,
					by: key,
				}],
			}],
			orders: vec![
				OrderState {
					number: 1,
					order: Order::RemoveLog { log },
					by: key,
					made: 1_800_000_000_000,
					due: Some(1_802_592_000_000),
					objections: Vec::new(),
				},
				OrderState {
					number: 2,
					order: Order::Close,
					by: key,
					made: 1_800_000_000_000,
					due: None,
					objections: vec![other],
				},
			],
			leaving: vec![LeavingOwner {
				key: other,
				until: 1_802_592_000_000,
				by: key,
				older: true,
			}],
			forwards: true,
			ends: Some(1_800_000_000_000),
			destroys: Some(1_802_592_000_000),
			empties: None,
			recovery: Some(RecoveryState {
				keys: vec![other],
				by: Some(key),
				joins: vec![RecoveryJoin {
					key,
					recovery: other,
					at: 1_800_000_000_000,
				}],
			}),
		}
	}

	/// Reads a pack to its end, and checks that each item writes out again as it reads;
	/// `None` if it is no pack, or holds what a pack does not.
	#[must_use]
	pub fn pack(bytes: &[u8]) -> Option<()> {
		let mut reader = crate::PackReader::new(bytes).ok()?;
		let space = reader.space();
		while let Some((item, start, length)) = reader.next_item().ok()? {
			let written = crate::pack_item(space, &item);
			assert!(
				bytes.get(start..start + length) == Some(written.as_slice()),
				"an item of a pack writes out as it was read"
			);
			assert!(
				crate::PackReader::item_at(space, &written).ok().as_ref() == Some(&item),
				"an item reads alone as in its pack"
			);
		}
		Some(())
	}

	/// Answers a message of negentropy as each side, over a few items.
	pub fn negentropy(bytes: &[u8]) {
		let holdings = || {
			(0..40_u8)
				.map(|byte| Holding::Account {
					id: Hash::of(&[byte]),
					issued: u64::from(byte),
				})
				.collect::<Vec<_>>()
				.into()
		};
		if let Ok(mut responder) = Reconciling::new(holdings()) {
			let _ = responder.respond(bytes);
		}
		if let Ok(mut initiator) = Reconciling::new(holdings())
			&& initiator.initiate().is_ok()
		{
			let _ = initiator.answer(bytes, &mut Vec::new(), &mut Vec::new());
		}
	}

	/// The first message of negentropy over a few items, as a seed.
	///
	/// # Panics
	///
	/// Never: the items are few and well formed.
	#[must_use]
	pub fn negentropy_sample() -> Vec<u8> {
		let mut initiator = Reconciling::new(
			(0..3_u8)
				.map(|byte| Holding::Account {
					id: Hash::of(&[byte]),
					issued: u64::from(byte),
				})
				.collect::<Vec<_>>()
				.into(),
		)
		.expect("a set");
		initiator.initiate().expect("a message")
	}

	/// Messages, each with its name.
	pub type Named = Vec<(&'static str, Vec<u8>)>;

	/// Reads what `nibkeep/mailbox/2` carries, by the reader that `reader` names, and writes
	/// it out again, if it is that: 0 the replica's hello, 1 the relay's answer to it, 2 a
	/// request, 3 an answer to one, 4 a token, 5 a link to a mailbox, 6 a guest pass's
	/// parameter of a link, 7 a link for a recovery.
	#[must_use]
	pub fn mailbox_message(reader: u8, bytes: &[u8]) -> Option<Vec<u8>> {
		use crate::mailbox::message::{Answer, Hello, HelloAnswer, Request};
		use crate::mailbox::{GuestLink, MailboxLink, RecoveryLink, Token};
		let text = || std::str::from_utf8(bytes).ok();
		match reader {
			0 => Hello::decode(bytes).ok().map(|read| read.encode()),
			1 => HelloAnswer::decode(bytes).ok().map(|read| read.encode()),
			2 => Request::decode(bytes).ok().map(|read| read.encode()),
			3 => Answer::decode(bytes).ok().map(|read| read.encode()),
			4 => Token::from_bytes(bytes).map(|read| read.to_bytes()),
			5 => text()?
				.parse::<MailboxLink>()
				.ok()
				.map(|read| read.to_string().into_bytes()),
			6 => text()?
				.parse::<GuestLink>()
				.ok()
				.map(|read| read.to_string().into_bytes()),
			7 => text()?
				.parse::<RecoveryLink>()
				.ok()
				.map(|read| read.to_string().into_bytes()),
			_ => None,
		}
	}

	/// Reads text as a link to a mailbox, as a guest pass's parameter and as a link for a
	/// recovery, and checks that what is read writes out as text that reads the same.
	///
	/// # Panics
	///
	/// If it does not.
	pub fn mailbox_links(bytes: &[u8]) {
		use crate::mailbox::{GuestLink, MailboxLink, RecoveryLink};
		let Ok(text) = std::str::from_utf8(bytes) else {
			return;
		};
		if let Ok(link) = text.parse::<MailboxLink>() {
			let again = link.to_string().parse::<MailboxLink>();
			assert!(again.as_ref() == Ok(&link), "a link writes out as it reads");
		}
		if let Ok(guest) = text.parse::<GuestLink>() {
			let again = guest.to_string().parse::<GuestLink>();
			assert!(
				again.as_ref() == Ok(&guest),
				"a pass writes out as it reads"
			);
		}
		if let Ok(link) = text.parse::<RecoveryLink>() {
			let again = link.to_string().parse::<RecoveryLink>();
			assert!(again.as_ref() == Ok(&link), "a link writes out as it reads");
		}
	}

	/// What `nibkeep/mailbox/2` carries, each with its name and the reader of
	/// [`mailbox_message`] that reads it, as seeds for the fuzz targets.
	#[must_use]
	#[expect(
		clippy::too_many_lines,
		reason = "a list of samples, one for each message"
	)]
	pub fn mailbox_samples() -> Vec<(&'static str, u8, Vec<u8>)> {
		use nibkeep_base::{ChangeId, MailboxId};
		use nibkeep_crypto::{Ed25519SigningKey, KeyId};

		use crate::mailbox::message::{Answer, Hello, HelloAnswer, RecoveryHello, Request};
		use crate::mailbox::{
			FoundMailbox, GuestPass, Inventory, Order, RecoverySigner, SignedRecovery, Token,
			Welcome,
		};

		let signing = nibkeep_crypto::SigningKey::from_bytes(&[6; 32]);
		let relay = Ed25519SigningKey::from_bytes(&[7; 32]);
		let mailbox = MailboxId::from_bytes([4; 16]);
		let log = SpaceId::from_bytes([5; 16]);
		let token = Token::sign(&relay, mailbox, 1 << 30, 1_800_000_000_000);
		let (key, other) = (KeyId::from_bytes([3; 32]), KeyId::from_bytes([8; 32]));
		let change = ChangeId::from_hash(Hash::of(b"change"));
		let sealed = Hash::of(b"sealed");
		let hello = || {
			(
				Box::new(signing.short_key()),
				signing.sign_ed25519("sample", b"hello"),
			)
		};
		let state = sample_state(log, change, key, other);
		let request = |name, request: Request| (name, 2, request.encode());
		let answer = |name, answer: Answer| (name, 3, answer.encode());
		vec![
			("hello", 0, {
				let (key, signature) = hello();
				Hello::Mailbox(key, signature, mailbox).encode()
			}),
			("open", 0, {
				let (key, signature) = hello();
				Hello::Open(key, signature, Box::new(token)).encode()
			}),
			("guest", 0, Hello::Guest([2; 16]).encode()),
			("find", 0, {
				let (key, signature) = hello();
				Hello::Find(key, signature).encode()
			}),
			("recover", 0, {
				let (key, signature) = hello();
				Hello::Recover(Box::new(RecoveryHello {
					key: *key,
					signature,
					recovery: *key,
					recovery_signature: signature,
					mailbox,
				}))
				.encode()
			}),
			(
				"welcome",
				1,
				HelloAnswer::Welcome(Welcome {
					mailbox,
					owner: true,
					logs: vec![log],
					takes: vec![log],
				})
				.encode(),
			),
			(
				"found",
				1,
				HelloAnswer::Found(vec![FoundMailbox {
					mailbox,
					file: b"recovery".to_vec(),
				}])
				.encode(),
			),
			("until", 1, HelloAnswer::Until(1_800_003_600_000).encode()),
			("refused", 1, HelloAnswer::End(Reason::Refused).encode()),
			request("state", Request::State),
			request("set-log", Request::SetLog(log, change, vec![key, other])),
			request("set-owners", Request::SetOwners(vec![other, key])),
			request("add-key", Request::AddKey(log, other)),
			request("purge", Request::Order(Order::Purge { log, change })),
			request(
				"bad-items",
				Request::Order(Order::BadItems {
					log,
					items: vec![[1; 32], [2; 32]],
				}),
			),
			request(
				"release",
				Request::Order(Order::Release {
					log,
					blobs: vec![sealed],
				}),
			),
			request(
				"release-recipes",
				Request::Order(Order::ReleaseRecipes {
					log,
					changes: vec![change],
				}),
			),
			request("remove-log", Request::Order(Order::RemoveLog { log })),
			request("close", Request::Order(Order::Close)),
			request("cancel", Request::Cancel(1)),
			request("object", Request::Object(1)),
			request("lift", Request::Lift(1)),
			request("set-wait", Request::SetWait(60)),
			request("guest-pass", Request::GuestPass),
			request(
				"set-recovery",
				Request::SetRecovery(Some(SignedRecovery::sign(
					(relay.verifying_key().as_bytes(), mailbox),
					&[8, 9].map(|n| {
						let code = nibkeep_crypto::SigningKey::from_bytes(&[n; 32]);
						RecoverySigner::of(&code, Ed25519SigningKey::from_bytes(&[n; 32]))
					}),
					b"recovery".to_vec(),
				))),
			),
			request("no-recovery", Request::SetRecovery(None)),
			request("inventory", Request::Inventory(log, None)),
			request("inventory-after", Request::Inventory(log, Some(sealed))),
			request("prove", {
				let challenge = crate::Challenge {
					sealed,
					key: [3; 32],
					ranges: vec![crate::Range { offset: 0, len: 7 }],
					plain: false,
				};
				Request::Prove(log, vec![challenge])
			}),
			request("sync", Request::Sync(vec![log])),
			request("end", Request::End),
			answer("state-answered", Answer::State(Box::new(state))),
			answer("done", Answer::Done(21)),
			answer("ordered", Answer::Ordered(Some(1))),
			answer("not-ordered", Answer::Ordered(None)),
			answer(
				"pass",
				Answer::Pass(GuestPass {
					pass: [2; 16],
					until: 1_800_003_600_000,
				}),
			),
			answer("inventory-answered", {
				Answer::Inventory(Inventory {
					damaged: 2,
					unrepaired: 1,
					blobs: vec![(sealed, 1_800_000_000_000)],
				})
			}),
			answer("proofs", Answer::Proofs(vec![Some([4; 32]), None])),
			answer("logs", Answer::Logs(vec![log])),
			answer("busy", Answer::End(Reason::Busy)),
		]
		.into_iter()
		.chain(sample_links(&relay, token))
		.collect()
	}

	/// Messages of an invitation, as seeds for the fuzz targets.
	#[must_use]
	pub fn invitation_samples() -> Named {
		vec![
			("end", InviteMessage::End(Reason::Declined).encode()),
			("pake", InviteMessage::Pake(vec![0x41; 33], None).encode()),
			(
				"pake-proven",
				InviteMessage::Pake(vec![0x41; 33], Some([3; 32])).encode(),
			),
			(
				"listing",
				InviteMessage::Listing("bGlzdGluZw".to_owned(), [3; 32]).encode(),
			),
			("joined", InviteMessage::Joined.encode()),
		]
	}

	/// Messages of each kind, as seeds for the fuzz targets: pairing's first, then
	/// syncing's.
	#[must_use]
	pub fn samples() -> (Named, Named) {
		let space = SpaceId::from_bytes([5; 16]);
		let pairing = vec![
			("end", PairMessage::End(Reason::WrongCode).encode()),
			("pake", PairMessage::Pake(vec![0x41; 33], None).encode()),
			(
				"pake-proven",
				PairMessage::Pake(vec![0x41; 33], Some([3; 32])).encode(),
			),
			("joined", PairMessage::Joined(Vec::new()).encode()),
			(
				"joined-listing",
				PairMessage::Joined(vec!["bGlzdGluZw".to_owned()]).encode(),
			),
		];
		let first = negentropy_sample();
		let signing = nibkeep_crypto::SigningKey::from_bytes(&[6; 32]);
		let code = nibkeep_crypto::SigningKey::from_bytes(&[8; 32]);
		let listing = nibkeep_governance::RecoveryListing {
			space,
			record: nibkeep_base::EntityId::from_bytes([1; 16]),
			owner: nibkeep_base::EntityId::from_bytes([2; 16]),
			encryption: Hash::of(b"encryption key"),
			key: signing.id(),
			recovery_key: code.verifying_key(),
			signature: code.sign("sample", b"listing"),
		};
		let hello = |listings| {
			SyncMessage::Hello(
				Box::new(signing.short_key()),
				signing.sign_ed25519("sample", b"hello"),
				listings,
			)
			.encode()
		};
		let syncing = vec![
			("end", SyncMessage::End(Reason::Busy).encode()),
			("hello", hello(Vec::new())),
			("hello-listings", hello(vec![listing])),
			("spaces", SyncMessage::Spaces(vec![space]).encode()),
			("reconcile", SyncMessage::Reconcile(space, first).encode()),
			(
				"blob",
				SyncMessage::Item(space, Item::Blob(Hash::of(b"sealed"), 7)).encode(),
			),
			("wanted", SyncMessage::Wanted(space, vec![[9; 32]]).encode()),
			("sent", SyncMessage::Sent(space).encode()),
			("bytes", SyncMessage::Bytes(b"sealed!".to_vec()).encode()),
			("done", SyncMessage::Done.encode()),
			(
				"asked",
				SyncMessage::Asked(space, vec![Hash::of(b"sealed")]).encode(),
			),
			("your-asks", SyncMessage::YourAsks(space).encode()),
			(
				"prove",
				SyncMessage::Prove(
					space,
					vec![crate::Challenge {
						sealed: Hash::of(b"sealed"),
						key: [3; 32],
						ranges: vec![crate::Range { offset: 0, len: 7 }],
						plain: true,
					}],
				)
				.encode(),
			),
			(
				"proofs",
				SyncMessage::Proofs(space, vec![Some([4; 32]), None]).encode(),
			),
		];
		(pairing, syncing)
	}
}
