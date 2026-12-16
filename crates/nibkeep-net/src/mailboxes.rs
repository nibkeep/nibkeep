//! A relay's mailboxes, served at its mailbox endpoint: each connection on a thread of its
//! own, with the limits of `docs/spec/mailbox.md`, section 2.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use nibkeep_sync::mailbox::{MOST_CONNECTIONS, MOST_FROM_ONE, Mailboxes, Served, respond_mailbox};
use nibkeep_sync::{Reason, SyncError, end_message};

use crate::{LOOK_EVERY, NetError, Network, start_error};

/// How long stopping waits for the connections being answered to end, once the endpoint is
/// closed.
const STOP_TIMEOUT: Duration = Duration::from_secs(10);

/// Serves a relay's mailboxes at its mailbox endpoint ([`Network::start_mailboxes`]): a
/// thread takes the connections, and answers each on a thread of its own with
/// [`respond_mailbox`], at most [`MOST_CONNECTIONS`] at once and [`MOST_FROM_ONE`] from one
/// endpoint. It ends others at once with `[0, 3]`, busy. It serves until it is dropped.
pub struct MailboxServer {
	/// The endpoint, until the server stops.
	network: Option<Arc<Network>>,
	stop: Arc<AtomicBool>,
	taking: Option<JoinHandle<()>>,
	answering: Arc<Answering>,
}

/// The connections being answered: how many in all, and from each endpoint.
#[derive(Default)]
struct Answering {
	counts: Mutex<(usize, BTreeMap<[u8; 32], usize>)>,
	/// Told each time a connection ends.
	ended: Condvar,
}

/// A connection's place among those being answered, which it holds until it ends.
struct Place {
	answering: Arc<Answering>,
	peer: [u8; 32],
}

impl Place {
	/// A place for a connection from `peer`, if there is one.
	fn take(answering: &Arc<Answering>, peer: [u8; 32]) -> Option<Self> {
		let mut counts = answering
			.counts
			.lock()
			.unwrap_or_else(PoisonError::into_inner);
		let (all, from) = &mut *counts;
		let of_peer = from.entry(peer).or_default();
		if *all >= MOST_CONNECTIONS || *of_peer >= MOST_FROM_ONE {
			if *of_peer == 0 {
				from.remove(&peer);
			}
			return None;
		}
		*all += 1;
		*of_peer += 1;
		Some(Self {
			answering: answering.clone(),
			peer,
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
		let (all, from) = &mut *counts;
		*all -= 1;
		if let Some(of_peer) = from.get_mut(&self.peer) {
			*of_peer -= 1;
			if *of_peer == 0 {
				from.remove(&self.peer);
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
		let network = Arc::new(network);
		let stop = Arc::new(AtomicBool::new(false));
		let answering = Arc::new(Answering::default());
		let answered = Arc::new(answered);
		let taking = {
			let (network, stop, answering) = (network.clone(), stop.clone(), answering.clone());
			std::thread::Builder::new()
				.name("mailboxes".to_owned())
				.spawn(move || {
					take(&network, &stop, &answering, &mailboxes, &answered);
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
			.0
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
			.wait_timeout_while(counts, STOP_TIMEOUT, |(all, _)| *all > 0);
	}
}

/// Takes the connections that come to `network`, until `stop`, and answers each on a thread
/// of its own while there is a place for it.
fn take<M, A>(
	network: &Network,
	stop: &AtomicBool,
	answering: &Arc<Answering>,
	mailboxes: &M,
	answered: &Arc<A>,
) where
	M: Mailboxes + Clone + Send + 'static,
	A: Fn([u8; 32], &Result<Served, SyncError>) + Send + Sync + 'static,
{
	while !stop.load(Ordering::Relaxed) {
		let connection = match network.accept(Some(LOOK_EVERY)) {
			Ok(Some(connection)) => connection,
			Ok(None) => continue,
			// The endpoint was closed.
			Err(_) => return,
		};
		let peer = connection.peer();
		let Some(place) = Place::take(answering, peer) else {
			connection.end_with(&end_message(Reason::Busy));
			continue;
		};
		let (mut mailboxes, answered) = (mailboxes.clone(), answered.clone());
		// A thread that cannot start drops the connection, and its place, with it.
		let _ = std::thread::Builder::new()
			.name("mailbox".to_owned())
			.spawn(move || {
				let mut connection = connection;
				let served = respond_mailbox(&mut connection, &mut mailboxes);
				connection.close();
				answered(peer, &served);
				drop(place);
			});
	}
}
