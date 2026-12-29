//! Bringing a library back from the mailboxes that a relay keeps, with a recovery code
//! ([Identity, section 11](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/identity.md#11-recovery-codes)):
//! the relay says which mailboxes the code opens, and gives their recovery files; the new
//! device becomes an owner device of each by the code, and takes what it holds; and once the
//! library is back, it becomes one again, and syncs.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use nibkeep_base::{MailboxId, SpaceId};
use nibkeep_crypto::rand_core::CryptoRng;
use nibkeep_crypto::{Key, RecoveryCode};
use nibkeep_net::{Network, Options as NetworkOptions};
use nibkeep_sync::mailbox::{
	FoundMailbox, MailboxLink, MailboxSession, Order, RecoveryLink, find_mailboxes,
};
use nibkeep_sync::{Reason, SyncError, Transport};

use super::{MailboxConnector, MailboxSyncedWith, sync_with_mailbox};
use crate::library::mailboxes::UsedMailbox;
use crate::library::sync::Syncing;
use crate::network::start_network;
use crate::recovery_file::{OpenedRecovery, RecoveryFile};
use crate::role::Records;
use crate::{Address, Library, NodeError};

/// How often a recovery tries to take what a mailbox holds, as the connection may fail, and
/// how often a replica that came back becomes an owner device by the code and syncs, as
/// another that does not know it yet may remove it meanwhile.
const TRIES: usize = 3;

/// What a recovery brings a library back from.
#[derive(Clone)]
pub enum RecoverySource<'a> {
	/// A backup, or a library on this computer that no longer unlocks, in this folder.
	Folder(&'a Path),
	/// The mailboxes of the person's that this relay keeps.
	Relay(RecoveryRelay<'a>),
}

impl<'a> From<&'a Path> for RecoverySource<'a> {
	fn from(folder: &'a Path) -> Self {
		Self::Folder(folder)
	}
}

impl<'a> From<&'a PathBuf> for RecoverySource<'a> {
	fn from(folder: &'a PathBuf) -> Self {
		Self::Folder(folder)
	}
}

/// A relay that keeps mailboxes of a person's, as a recovery reaches it.
#[derive(Clone)]
pub struct RecoveryRelay<'a> {
	connector: &'a dyn Reaches,
	relay: [u8; 32],
	at: Address,
}

impl<'a> RecoveryRelay<'a> {
	/// The relay that `link` names, reached over `connector`, such as a
	/// [`Network`](nibkeep_net::Network) of any key: the new device has no endpoint of its own
	/// yet.
	///
	/// # Errors
	///
	/// Returns [`NodeError::NotARecoveryLink`] if the link names no address of the form that a
	/// record takes.
	pub fn new<C: MailboxConnector>(
		connector: &'a C,
		link: &RecoveryLink,
	) -> Result<Self, NodeError> {
		Ok(Self {
			connector,
			relay: link.relay,
			at: link.at.parse().map_err(|_| NodeError::NotARecoveryLink)?,
		})
	}

	/// The relay's endpoint ID.
	#[must_use]
	pub const fn endpoint(&self) -> [u8; 32] {
		self.relay
	}

	/// Where its mailboxes are reached.
	#[must_use]
	pub const fn at(&self) -> &Address {
		&self.at
	}

	/// The mailboxes of the relay's that `code` opens, the one opened last first, whose files
	/// open to one personal space, and what the files give the code: the newest whose file
	/// opens, and the others of that library.
	pub(crate) fn find(
		&self,
		code: &RecoveryCode,
	) -> Result<(Vec<MailboxId>, OpenedRecovery), NodeError> {
		let key = code.signing_key();
		let mut found: Vec<FoundMailbox> = Vec::new();
		let asked = self
			.connector
			.with(self.relay, &self.at, &mut |mut transport| {
				found = find_mailboxes(&mut transport, &key)?;
				Ok(())
			});
		match asked {
			Err(NodeError::Sync(SyncError::Ended(Reason::Refused))) => {}
			other => other?,
		}
		let mut opened: Option<OpenedRecovery> = None;
		let mut mailboxes = Vec::new();
		let mut why = None;
		for found in found {
			let file = RecoveryFile::from_bytes(&found.file)
				.ok_or(NodeError::RecoveryFileChanged)
				.and_then(|file| file.open(code));
			match (file, &opened) {
				(Ok(file), None) => {
					opened = Some(file);
					mailboxes.push(found.mailbox);
				}
				(Ok(file), Some(first)) if file.space == first.space && file.root == first.root => {
					mailboxes.push(found.mailbox);
				}
				(Ok(_), Some(_)) => {}
				(Err(error), _) => why = why.or(Some(error)),
			}
		}
		match (opened, why) {
			(Some(opened), _) => Ok((mailboxes, opened)),
			(None, Some(error)) => Err(error),
			(None, None) => Err(NodeError::NoMailboxForCode(self.at.to_string())),
		}
	}

	/// Takes into `library`, the new replica, what `mailboxes` hold of `spaces` and it lacks,
	/// as an owner device that `code` makes it; returns which of them gave what they hold, and
	/// what came. Before, it cancels the orders that would destroy what it is to take, or that
	/// hide it, as a lost device may have made them.
	///
	/// A mailbox that fails after [`TRIES`] tries, as one that was not reached, refuses the
	/// code, or breaks the protocol, keeps nothing of the others from coming.
	///
	/// # Errors
	///
	/// Returns the first error if every mailbox failed, and any of writing the library.
	pub(crate) fn take_in(
		&self,
		library: &mut Library,
		(mailboxes, spaces): (&[MailboxId], &[SpaceId]),
		code: &RecoveryCode,
		now: &dyn Fn() -> u64,
	) -> Result<(BTreeSet<MailboxId>, TakenIn), NodeError> {
		let mut came = TakenIn::default();
		let mut gave = BTreeSet::new();
		let mut why = None;
		for &mailbox in mailboxes {
			let mut tries = 1;
			loop {
				// What a try that failed took is the library's by then.
				match self.take_once(library, (mailbox, spaces), code, now, &mut came) {
					Ok(()) => {
						gave.insert(mailbox);
						break;
					}
					Err(error) if !is_of_the_mailbox(&error) => return Err(error),
					Err(error) if tries == TRIES || !may_work_again(&error) => {
						why = why.or(Some(error));
						break;
					}
					Err(_) => tries += 1,
				}
			}
		}
		match why {
			Some(error) if gave.is_empty() => Err(error),
			_ => Ok((gave, came)),
		}
	}

	fn take_once(
		&self,
		library: &mut Library,
		(mailbox, spaces): (MailboxId, &[SpaceId]),
		code: &RecoveryCode,
		now: &dyn Fn() -> u64,
		came: &mut TakenIn,
	) -> Result<(), NodeError> {
		self.connector
			.with(self.relay, &self.at, &mut |mut transport| {
				let mut session = by_code(library, &mut transport, (mailbox, &self.at), code, now)?;
				for open in session.state()?.orders {
					if matches!(
						open.order,
						Order::Close | Order::RemoveLog { .. } | Order::BadItems { .. }
					) {
						session.cancel(open.number)?;
					}
				}
				let logs: Vec<SpaceId> = spaces
					.iter()
					.copied()
					.filter(|space| session.welcome().logs.contains(space))
					.collect();
				let mut syncing = Syncing::new(library, now);
				let synced = session.take(&mut syncing, logs, &mut |_, _, _| false);
				came.refused += syncing.refused();
				came.taken += syncing.came();
				drop(syncing);
				synced?;
				Ok(())
			})
	}
}

/// What came of mailboxes into a library that a recovery brings back, those that failed
/// before their end included.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct TakenIn {
	/// How many changes, wrapped keys and files came.
	pub(crate) taken: usize,
	/// How many the disk had no room for.
	pub(crate) refused: usize,
}

/// Whether trying again, from the hello by the code on, may help: the connection failed, once
/// it was made; or the mailbox refused what only owner devices may, after it took the code, as
/// another owner device removed this one meanwhile.
fn may_work_again(error: &NodeError) -> bool {
	matches!(
		error,
		NodeError::Sync(SyncError::Connection(_) | SyncError::Ended(Reason::Refused))
			| NodeError::MailboxRefused(_)
	)
}

/// Whether a mailbox, or its relay, is why a recovery could not take from it, rather than the
/// library that it takes into.
fn is_of_the_mailbox(error: &NodeError) -> bool {
	match error {
		NodeError::Sync(error) => !matches!(error, SyncError::Holder(_)),
		NodeError::Network(_) | NodeError::NotReached { .. } | NodeError::NoMailboxForCode(_) => {
			true
		}
		_ => false,
	}
}

/// Says hello to `mailbox`, reached at `at`, by `code`, which makes the replica an owner
/// device.
fn by_code<'t, T: Transport>(
	library: &mut Library,
	transport: &'t mut T,
	(mailbox, at): (MailboxId, &Address),
	code: &RecoveryCode,
	now: &dyn Fn() -> u64,
) -> Result<MailboxSession<'t, T>, NodeError> {
	let syncing = Syncing::new(library, now);
	MailboxSession::recover(transport, &syncing, &code.signing_key(), mailbox).map_err(|error| {
		match error {
			SyncError::Ended(Reason::Refused) => NodeError::NoMailboxForCode(at.to_string()),
			error => error.into(),
		}
	})
}

/// Makes this replica an owner device of each mailbox of the person's own that the library
/// names, by `code`, and syncs with it, recorded in `records`, as a replica does that a
/// recovery brought back: the mailbox then holds what it made, and names the devices that the
/// library lists. A mailbox that was not reached, or that does not keep the code, is in the
/// result as a sync that failed; the library is whole without it.
///
/// # Errors
///
/// Returns an error if this replica was revoked, or is an AI agent's, or the mailboxes that
/// the library uses cannot be read.
pub fn join_mailboxes(
	library: &mut Library,
	(network, records): (&impl MailboxConnector, Option<&Records>),
	code: &RecoveryCode,
	now: &dyn Fn() -> u64,
	rng: &mut impl CryptoRng,
) -> Result<Vec<MailboxSyncedWith>, NodeError> {
	library.check_not_revoked(library.personal_space())?;
	if library.is_ai_agent()? {
		return Err(NodeError::AiAgentMayNot(
			"join a mailbox with a recovery code",
		));
	}
	let own: Vec<UsedMailbox> = library
		.mailboxes_in_use()?
		.into_iter()
		.filter(|used| used.own)
		.collect();
	let mut joined = Vec::new();
	for used in own {
		let (began, kept) = (now(), library.changes_kept());
		let mut with = join(library, (network, records), &used, code, (now, rng));
		if let Some(records) = records {
			with.record(records, (began, kept));
		}
		joined.push(with);
	}
	Ok(joined)
}

/// Joins `mailbox`, and syncs, as [`join_mailboxes`] says, again while another owner device
/// removes this one meanwhile.
fn join(
	library: &mut Library,
	(network, records): (&impl MailboxConnector, Option<&Records>),
	mailbox: &UsedMailbox,
	code: &RecoveryCode,
	(now, rng): (&dyn Fn() -> u64, &mut impl CryptoRng),
) -> MailboxSyncedWith {
	let mut tries = 1;
	loop {
		let joined =
			network
				.reach_mailbox(mailbox.relay, &mailbox.at)
				.and_then(|mut connection| {
					let to = (mailbox.mailbox, &mailbox.at);
					let joined = by_code(library, &mut connection, to, code, now)
						.and_then(|session| Ok(session.end()?));
					network.end_mailbox(connection);
					joined
				});
		let with = match joined {
			Ok(()) => sync_with_mailbox(library, network, mailbox.clone(), records, now, rng),
			Err(error) => MailboxSyncedWith::failed(mailbox.clone(), error),
		};
		let again = match &with.synced {
			Ok(_) => with
				.notices
				.taken_off
				.as_ref()
				.is_some_and(|off| !off.returned),
			Err(error) => may_work_again(error),
		};
		if !again || tries == TRIES {
			return with;
		}
		tries += 1;
	}
}

/// A mailbox of the person's that their recovery codes bring the library back from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecoveryMailbox {
	/// The mailbox.
	pub mailbox: UsedMailbox,
	/// The link that names its relay, which the person keeps with the code.
	pub link: RecoveryLink,
	/// The names of the codes that stand and that open the mailbox's recovery file, as this
	/// replica last read of it as an owner device: none before that.
	pub codes: Vec<String>,
}

impl Library {
	/// The mailboxes of the person's own that a recovery code brings the library back from,
	/// once a device of theirs synced with them since the code was made, as `records` of this
	/// replica's syncs tell; but those that keep nothing, as they told it.
	///
	/// # Errors
	///
	/// Returns an error if the personal space or the records cannot be read.
	pub fn recovery_mailboxes(&self, records: &Records) -> Result<Vec<RecoveryMailbox>, NodeError> {
		let records = records.mailboxes()?;
		let mut mailboxes = Vec::new();
		for used in self.mailboxes_in_use()? {
			let record = records.get(&used.mailbox);
			let keeps_none = record.is_some_and(|record| record.notices.forwards_alone.is_some());
			if !used.own || keeps_none {
				continue;
			}
			let mut codes = Vec::new();
			for &key in record
				.iter()
				.filter_map(|record| record.recovery.as_ref())
				.flatten()
			{
				codes.extend(self.standing_code(key)?);
			}
			mailboxes.push(RecoveryMailbox {
				link: RecoveryLink {
					relay: used.relay,
					at: used.at.to_string(),
				},
				codes,
				mailbox: used,
			});
		}
		Ok(mailboxes)
	}
}

/// An endpoint of a key of its own, which nobody knows, to reach a relay's mailboxes with
/// before the new device of a recovery exists: it only connects, and announces itself to
/// nobody.
///
/// # Errors
///
/// Returns an error if networking cannot start.
pub fn recovery_network(rng: &mut impl CryptoRng) -> Result<Network, NodeError> {
	let options = NetworkOptions {
		discovery: false,
		port: None,
		accept: false,
		direct: true,
	};
	start_network(&Key::generate(rng), options)
}

/// The relay to bring a library back from that a link names, as a person typed or pasted it:
/// a recovery link, or the link that opened the mailbox, which names the relay too.
///
/// # Errors
///
/// Returns [`NodeError::NotARecoveryLink`], which never repeats a mailbox's token, if it is
/// neither.
pub fn read_recovery_link(text: &str) -> Result<RecoveryLink, NodeError> {
	let text = text.trim();
	let link = text.parse().or_else(|_| {
		text.parse().map(|link: MailboxLink| RecoveryLink {
			relay: link.relay,
			at: link.at,
		})
	});
	match link {
		Ok(link) if link.at.parse::<Address>().is_ok() => Ok(link),
		_ => Err(NodeError::NotARecoveryLink),
	}
}

/// What [`Reaches::with`] runs over a connection.
type Work<'w> = dyn FnMut(&mut dyn Transport) -> Result<(), NodeError> + 'w;

/// A [`MailboxConnector`] of any kind, so that what a recovery keeps of it names no kind.
trait Reaches {
	/// Connects to the mailbox endpoint `relay` at `at`, runs `work` over the connection, and
	/// ends it.
	fn with(&self, relay: [u8; 32], at: &Address, work: &mut Work<'_>) -> Result<(), NodeError>;
}

impl<C: MailboxConnector> Reaches for C {
	fn with(&self, relay: [u8; 32], at: &Address, work: &mut Work<'_>) -> Result<(), NodeError> {
		let mut connection = self.reach_mailbox(relay, at)?;
		let worked = work(&mut connection);
		self.end_mailbox(connection);
		worked
	}
}
