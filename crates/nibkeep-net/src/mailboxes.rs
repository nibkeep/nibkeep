//! A relay's mailboxes, served at its mailbox endpoint: each connection on a thread of its
//! own, with the limits of `docs/spec/mailbox.md`, section 2.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use nibkeep_sync::mailbox::{
	LONGEST_CONNECTION, MOST_CONNECTIONS, MOST_FROM_ONE, MOST_STRANGERS, Mailboxes, Served,
	respond_mailbox,
};
use nibkeep_sync::{Reason, SyncError, end_message};

use crate::{LOOK_EVERY, NetError, Network, start_error};

/// How long stopping waits for the connections being answered to end, once the endpoint is
/// closed.
const STOP_TIMEOUT: Duration = Duration::from_secs(10);

/// How often the server asks the mailboxes anew which endpoints they know.
const KNOW_EVERY: Duration = Duration::from_mins(1);

/// Serves a relay's mailboxes at its mailbox endpoint ([`Network::start_mailboxes`]): a
/// thread takes the connections, and answers each on a thread of its own with
/// [`respond_mailbox`], at most [`MOST_CONNECTIONS`] at once, [`MOST_FROM_ONE`] from one
/// endpoint and [`MOST_STRANGERS`] from endpoints that the mailboxes do not know
/// ([`Mailboxes::known_endpoints`]). It ends others at once with `[0, 3]`, busy, and closes
/// one that lasted for [`LONGEST_CONNECTION`]. It serves until it is dropped.
pub struct MailboxServer {
	/// The endpoint, until the server stops.
	network: Option<Arc<Network>>,
	stop: Arc<AtomicBool>,
	taking: Option<JoinHandle<()>>,
	answering: Arc<Answering>,
}

/// The connections being answered.
#[derive(Default)]
struct Answering {
	counts: Mutex<AnsweringCounts>,
	/// Told each time a connection ends.
	ended: Condvar,
}

/// How many connections are being answered.
#[derive(Default)]
struct AnsweringCounts {
	/// All of them.
	all: usize,
	/// Those from endpoints that the mailboxes did not know as they came.
	strangers: usize,
	/// Those from each endpoint.
	from: BTreeMap<[u8; 32], usize>,
}

/// A connection's place among those being answered, which it holds until it ends.
struct Place {
	answering: Arc<Answering>,
	peer: [u8; 32],
	is_known: bool,
}

impl Place {
	/// A place for a connection from `peer`, which the mailboxes know or not, if there is one.
	fn take(answering: &Arc<Answering>, peer: [u8; 32], is_known: bool) -> Option<Self> {
		let mut counts = answering
			.counts
			.lock()
			.unwrap_or_else(PoisonError::into_inner);
		let of_peer = counts.from.get(&peer).copied().unwrap_or_default();
		if counts.all >= MOST_CONNECTIONS
			|| of_peer >= MOST_FROM_ONE
			|| (!is_known && counts.strangers >= MOST_STRANGERS)
		{
			return None;
		}
		counts.all += 1;
		counts.strangers += usize::from(!is_known);
		counts.from.insert(peer, of_peer + 1);
		Some(Self {
			answering: answering.clone(),
			peer,
			is_known,
		})
	}
}

impl Drop for Place {
	fn drop(&mut self) {
		let mut counts = self
			.answering
			.counts
			.lock()
			.unwrap_or_else(PoisonError::into_inner);
		counts.all -= 1;
		counts.strangers -= usize::from(!self.is_known);
		if let Some(of_peer) = counts.from.get_mut(&self.peer) {
			*of_peer -= 1;
			if *of_peer == 0 {
				counts.from.remove(&self.peer);
			}
		}
		self.answering.ended.notify_all();
	}
}

impl MailboxServer {
	/// Serves `mailboxes` at `network`, a mailbox endpoint, with a clone of them for each
	/// connection. Once a connection ends, `answered` is told the endpoint that called and
	/// how it went, as for a log.
	///
	/// # Errors
	///
	/// Returns an error if the thread that takes the connections cannot start.
	pub fn start<M, A>(network: Network, mailboxes: M, answered: A) -> Result<Self, NetError>
	where
		M: Mailboxes + Clone + Send + 'static,
		A: Fn([u8; 32], &Result<Served, SyncError>) + Send + Sync + 'static,
	{
		Self::start_with(network, mailboxes, answered, LONGEST_CONNECTION)
	}

	/// As [`MailboxServer::start`] says, with connections that last for `longest` at most.
	pub(crate) fn start_with<M, A>(
		network: Network,
		mailboxes: M,
		answered: A,
		longest: Duration,
	) -> Result<Self, NetError>
	where
		M: Mailboxes + Clone + Send + 'static,
		A: Fn([u8; 32], &Result<Served, SyncError>) + Send + Sync + 'static,
	{
		let network = Arc::new(network);
		let stop = Arc::new(AtomicBool::new(false));
		let answering = Arc::new(Answering::default());
		let answered = Arc::new(answered);
		let taking = {
			let (network, stop, answering) = (network.clone(), stop.clone(), answering.clone());
			std::thread::Builder::new()
				.name("mailboxes".to_owned())
				.spawn(move || {
					take(
						&network,
						&stop,
						&answering,
						(&mailboxes, longest),
						&answered,
					);
				})
				.map_err(start_error)?
		};
		Ok(Self {
			network: Some(network),
			stop,
			taking: Some(taking),
			answering,
		})
	}

	/// The endpoint it serves at.
	///
	/// # Panics
	///
	/// Never: the endpoint goes only as the server stops.
	#[must_use]
	pub fn network(&self) -> &Network {
		self.network.as_ref().expect("serving")
	}

	/// The mailbox endpoint's ID: the public half of its key, which signs the relay's tokens.
	#[must_use]
	pub fn endpoint(&self) -> [u8; 32] {
		self.network().endpoint()
	}

	/// The addresses it takes connections on, as this computer reaches them.
	#[must_use]
	pub fn addresses(&self) -> Vec<SocketAddr> {
		self.network().local_addresses()
	}

	/// How many connections it is answering now.
	#[must_use]
	pub fn connections(&self) -> usize {
		self.answering
			.counts
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.all
	}

	/// Stops: it takes no more connections, closes the endpoint, which ends those being
	/// answered, and waits a few seconds for their threads to end. Dropping it does the same.
	pub fn stop(self) {
		drop(self);
	}
}

impl Drop for MailboxServer {
	fn drop(&mut self) {
		self.stop.store(true, Ordering::Relaxed);
		if let Some(taking) = self.taking.take() {
			let _ = taking.join();
		}
		drop(self.network.take());
		let counts = self
			.answering
			.counts
			.lock()
			.unwrap_or_else(PoisonError::into_inner);
		let _ = self
			.answering
			.ended
			.wait_timeout_while(counts, STOP_TIMEOUT, |counts| counts.all > 0);
	}
}

/// Takes the connections that come to `network`, until `stop`, and answers each on a thread
/// of its own while there is a place for it, for `longest` at most.
fn take<M, A>(
	network: &Network,
	stop: &AtomicBool,
	answering: &Arc<Answering>,
	(mailboxes, longest): (&M, Duration),
	answered: &Arc<A>,
) where
	M: Mailboxes + Clone + Send + 'static,
	A: Fn([u8; 32], &Result<Served, SyncError>) + Send + Sync + 'static,
{
	let mut asking = mailboxes.clone();
	let mut asked: Option<Instant> = None;
	while !stop.load(Ordering::Relaxed) {
		if asked.is_none_or(|asked| asked.elapsed() >= KNOW_EVERY) {
			// Where the mailboxes cannot be read, those known before stay so.
			if let Ok(known) = asking.known_endpoints() {
				network.know(known);
			}
			asked = Some(Instant::now());
		}
		let connection = match network.accept(Some(LOOK_EVERY)) {
			Ok(Some(connection)) => connection,
			Ok(None) => continue,
			// The endpoint was closed.
			Err(_) => return,
		};
		let peer = connection.peer();
		let Some(place) = Place::take(answering, peer, network.knows(&peer)) else {
			connection.end_with(&end_message(Reason::Busy));
			continue;
		};
		let (mut mailboxes, answered) = (mailboxes.clone(), answered.clone());
		// A thread that cannot start drops the connection, and its place, with it.
		let _ = std::thread::Builder::new()
			.name("mailbox".to_owned())
			.spawn(move || {
				let mut connection = connection;
				connection.end_by(Instant::now() + longest);
				let served = respond_mailbox(&mut connection, &mut mailboxes);
				connection.close();
				answered(peer, &served);
				drop(place);
			});
	}
}

#[cfg(test)]
mod tests {
	use std::sync::Arc;

	use nibkeep_sync::mailbox::{MOST_CONNECTIONS, MOST_FROM_ONE, MOST_STRANGERS};

	use super::{Answering, Place};

	fn peer(number: usize) -> [u8; 32] {
		[u8::try_from(number).expect("a small number"); 32]
	}

	#[test]
	fn strangers_leave_places_for_endpoints_known() {
		let answering = Arc::new(Answering::default());
		let mut held: Vec<_> = (0..MOST_STRANGERS)
			.map(|number| Place::take(&answering, peer(number), false).expect("a place"))
			.collect();
		assert!(Place::take(&answering, peer(100), false).is_none());
		for number in MOST_STRANGERS..MOST_CONNECTIONS {
			held.push(Place::take(&answering, peer(number), true).expect("a place"));
		}
		assert!(Place::take(&answering, peer(100), true).is_none());
		held.truncate(MOST_STRANGERS - 1);
		assert!(Place::take(&answering, peer(100), false).is_some());
		// One endpoint has its share alone, known or not.
		let same: Vec<_> = (0..MOST_FROM_ONE)
			.map(|_| Place::take(&answering, peer(101), true).expect("a place"))
			.collect();
		assert!(Place::take(&answering, peer(101), true).is_none());
		drop((held, same));
		let counts = answering.counts.lock().expect("no panic");
		assert_eq!((counts.all, counts.strangers, counts.from.len()), (0, 0, 0));
	}
}
