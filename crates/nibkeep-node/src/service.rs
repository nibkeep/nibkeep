//! The service mode of `nibsync` ([technical design](https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#106-syncing-from-login)):
//! a computer with no login session and no keystore, such as a NAS, holds the sync role of
//! one library, whose keys a key file unlocks, as syncing from login holds the roles of the
//! libraries that a person chose. It takes connections at one fixed UDP port, which a router
//! can forward, or at none.

use std::net::{Ipv4Addr, UdpSocket};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use nibkeep_crypto::rand_core::CryptoRng;
use nibkeep_keys::Unlocker;

use crate::at_login::{LONGEST_WAIT, SERVICE_PROGRAM, STEP, pause};
use crate::background::Told;
use crate::{
	Background, BackgroundOptions, BackgroundState, Closed, Held, Library, NetworkOptions,
	NodeError,
};

/// How the service runs.
#[derive(Clone, Debug)]
pub struct Options {
	/// How it holds the library's role. Its endpoint takes connections at the port that
	/// `background.network.port` names, and at no other; with `None`, at any free one.
	pub background: BackgroundOptions,
	/// How long it waits before it tries again to open a library that it could not: then
	/// twice as long each time, up to a minute.
	pub look: Duration,
}

impl Options {
	/// As `nibsync`, announcing itself on the home network, taking connections at `port`,
	/// or at any free one with `None`, and looking again after two seconds.
	#[must_use]
	pub fn new(port: Option<u16>) -> Self {
		let network = NetworkOptions {
			discovery: true,
			port,
			accept: true,
			direct: true,
		};
		Self {
			background: BackgroundOptions::new(SERVICE_PROGRAM, network),
			look: Duration::from_secs(2),
		}
	}
}

/// What the service tells as it runs, for its log.
#[derive(Debug)]
pub enum Event<'a> {
	/// It could not open the library, and tries again after `again`.
	NotOpened {
		/// Why.
		error: &'a NodeError,
		/// How long it waits before it tries again.
		again: Duration,
	},
	/// What the thread that holds the role does, once it changed: it holds the role, or
	/// another program does, or holding it failed.
	State(&'a BackgroundState),
	/// What the holder did, on the holder's thread.
	Held(&'a Held),
}

/// Why the service ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ended {
	/// It was stopped.
	Stopped,
	/// The port it was to take connections on cannot be used, as another program has it.
	PortTaken {
		/// The port.
		port: u16,
		/// Why it cannot be used, as the system says.
		why: String,
	},
}

/// The wall clock, shared by the threads.
type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

/// What makes randomness for each thread, shared by the threads.
type Randomness<R> = Arc<dyn Fn() -> R + Send + Sync>;

/// What the service tells, shared by the threads.
type Tell = Arc<dyn Fn(Event<'_>) + Send + Sync>;

/// Runs the service, until stopped: opens the library in `directory` with `key`, once it
/// can, trying again as [`Options::look`] says; then holds its sync role without the
/// secrets, as an app does, or waits for the program that holds it; and opens it again once
/// the holder ends, as after another program protected the library anew. It tells what it
/// does to `tell`. `now` is the wall clock, and `rng` makes randomness for each thread.
///
/// It ends at once if the port that the options name cannot be used, and so does it if its
/// endpoint took another: a router forwards one fixed port, so no other is of use.
pub fn serve<R: CryptoRng + Send + 'static>(
	directory: &Path,
	key: &str,
	options: &Options,
	(now, rng): (
		impl Fn() -> u64 + Send + Sync + 'static,
		impl Fn() -> R + Send + Sync + 'static,
	),
	stop: &AtomicBool,
	tell: impl Fn(Event<'_>) + Send + Sync + 'static,
) -> Ended {
	let asked = options.background.network.port;
	if let Some(port) = asked
		&& let Err(error) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port))
	{
		return Ended::PortTaken {
			port,
			why: error.to_string(),
		};
	}
	let (now, rng, tell): (Clock, Randomness<R>, Tell) =
		(Arc::new(now), Arc::new(rng), Arc::new(tell));
	// The endpoint took another port, as another program took this one meanwhile.
	let taken = Arc::new(Mutex::new(None));
	let mut background = options.background.clone();
	background.told = Some(Told::new({
		let (tell, taken) = (Arc::clone(&tell), Arc::clone(&taken));
		move |held| {
			if let (
				Some(port),
				Held::Started {
					refused: Some((_, why)),
					..
				},
			) = (asked, held)
			{
				*locked(&taken) = Some(Ended::PortTaken {
					port,
					why: why.clone(),
				});
			}
			tell(Event::Held(held));
		}
	}));
	let mut wait = options.look;
	let again = |wait: &mut Duration| {
		let stopped = pause(*wait, stop);
		*wait = (*wait * 2).min(LONGEST_WAIT);
		stopped
	};
	while !stop.load(Ordering::SeqCst) {
		let closed = match open(directory, key) {
			Ok(closed) => closed,
			Err(error) => {
				tell(Event::NotOpened {
					error: &error,
					again: wait,
				});
				if again(&mut wait) {
					break;
				}
				continue;
			}
		};
		let holder = {
			let (now, rng) = (Arc::clone(&now), Arc::clone(&rng));
			Background::start(closed, background.clone(), move || now(), move || rng())
		};
		// Until stopped, or the holder ends; it starts neither holding nor failed.
		let mut told = BackgroundState::default();
		let mut held = false;
		let ended = loop {
			if let Some(ended) = locked(&taken).take() {
				break Some(ended);
			}
			let state = holder.state();
			held |= state.holding;
			if state != told {
				tell(Event::State(&state));
				told = state;
			}
			if stop.load(Ordering::SeqCst) || holder.ended() {
				break None;
			}
			std::thread::sleep(STEP);
		};
		holder.wait();
		if let Some(ended) = ended {
			return ended;
		}
		if held {
			wait = options.look;
		}
		if again(&mut wait) {
			break;
		}
	}
	Ended::Stopped
}

/// Opens the library with the key, and closes it, without its secrets, which syncing never
/// needs.
fn open(directory: &Path, key: &str) -> Result<Closed, NodeError> {
	let library = Library::open(directory, &Unlocker::Passphrase(key))?;
	Ok(library.close().without_secrets())
}

fn locked<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
	mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
