//! The list of a listed relay: the endpoints it forwards for, read from a file, and read
//! again when the file changes.

use std::collections::HashSet;
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant};

use iroh_base::EndpointId;
use iroh_relay::server::clients::Clients;
use iroh_relay::server::{Access as Admission, AccessControl, ClientRequest};
use tokio::time::MissedTickBehavior;

use super::{Event, Events};

/// What a relay tells an endpoint that its list does not name.
const NOT_LISTED: &str = "not listed on this relay";

/// Why a list does not read.
#[derive(Debug, thiserror::Error)]
pub enum ListError {
	/// Its file cannot be read.
	#[error("cannot read the list {}: {error}", path.display())]
	Read {
		/// The file.
		path: PathBuf,
		/// Why.
		error: std::io::Error,
	},
	/// A line of it is no endpoint ID.
	#[error("line {line} of the list {} is not an endpoint ID in z-base-32", path.display())]
	Line {
		/// The file.
		path: PathBuf,
		/// The line, counted from 1.
		line: usize,
	},
}

/// How often at most the relay tells that it refused an endpoint: anyone can make keys and
/// connect, so each refusal told would let anyone fill the journal.
const TELL_REFUSALS: Duration = Duration::from_secs(10);

/// What the relay found in the list's file the last time it looked: its bytes, or why it
/// could not read them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Seen(Result<Vec<u8>, String>);

/// What the relay takes of the list's file: only what it found twice in a row, so that a
/// file caught while it is written, as empty or cut short, is not taken for the list.
#[derive(Debug)]
struct Settled {
	/// What it took last.
	taken: Seen,
	/// What it found last, if that differs from what it took.
	found: Option<Seen>,
}

impl Settled {
	/// What it found now, if it should take that: the same as the time before, and not what
	/// it took last.
	fn take(&mut self, now: Seen) -> Option<Seen> {
		if now == self.taken {
			self.found = None;
			return None;
		}
		if self.found.as_ref() == Some(&now) {
			self.found = None;
			self.taken = now.clone();
			return Some(now);
		}
		self.found = Some(now);
		None
	}
}

/// The refusals that the relay has not told.
#[derive(Debug, Default)]
struct Refusals {
	/// When it last told one.
	told: Option<Instant>,
	/// How many it refused since, untold.
	untold: usize,
}

impl Refusals {
	/// Counts a refusal at `now`: whether to tell it, with how many it did not tell before.
	fn refuse(&mut self, now: Instant) -> Option<usize> {
		if self
			.told
			.is_some_and(|told| now.saturating_duration_since(told) < TELL_REFUSALS)
		{
			self.untold += 1;
			return None;
		}
		self.told = Some(now);
		Some(std::mem::take(&mut self.untold))
	}
}

/// The endpoints that a list names: an endpoint ID in z-base-32 on each line, in either
/// case, around which spaces do not count; a `#` begins a comment, to the line's end, and
/// lines with nothing else are skipped. Otherwise, the line that is no endpoint ID,
/// counted from 1.
fn parse(text: &[u8]) -> Result<HashSet<EndpointId>, usize> {
	let text = String::from_utf8_lossy(text);
	// A byte order mark, which some editors write.
	let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
	let mut endpoints = HashSet::new();
	for (index, line) in text.lines().enumerate() {
		let entry = line.split_once('#').map_or(line, |(entry, _)| entry).trim();
		if entry.is_empty() {
			continue;
		}
		let endpoint = EndpointId::from_z32(&entry.to_ascii_lowercase()).map_err(|_| index + 1)?;
		endpoints.insert(endpoint);
	}
	Ok(endpoints)
}

/// The access of a listed relay: it admits the endpoints that its list names.
pub(super) struct Listed {
	path: PathBuf,
	endpoints: RwLock<HashSet<EndpointId>>,
	refusals: Mutex<Refusals>,
	events: Events,
}

impl fmt::Debug for Listed {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("Listed")
			.field("path", &self.path)
			.finish_non_exhaustive()
	}
}

impl Listed {
	/// Reads the list at `path`, and tells how many endpoints it names.
	pub(super) async fn read(path: PathBuf, events: Events) -> Result<(Self, Seen), ListError> {
		let bytes = match tokio::fs::read(&path).await {
			Ok(bytes) => bytes,
			Err(error) => return Err(ListError::Read { path, error }),
		};
		let endpoints = match parse(&bytes) {
			Ok(endpoints) => endpoints,
			Err(line) => return Err(ListError::Line { path, line }),
		};
		events(Event::Listed {
			endpoints: endpoints.len(),
		});
		let listed = Self {
			path,
			endpoints: RwLock::new(endpoints),
			refusals: Mutex::default(),
			events,
		};
		Ok((listed, Seen(Ok(bytes))))
	}

	/// Takes the endpoints of a new list; returns those that it no longer names.
	fn replace(&self, endpoints: HashSet<EndpointId>) -> Vec<EndpointId> {
		let mut current = self
			.endpoints
			.write()
			.unwrap_or_else(PoisonError::into_inner);
		let gone = current.difference(&endpoints).copied().collect();
		*current = endpoints;
		gone
	}
}

impl AccessControl for Listed {
	fn on_connect(&self, request: &ClientRequest) -> impl Future<Output = Admission> + Send {
		std::future::ready(self.admit(request.endpoint_id()))
	}
}

impl Listed {
	/// Whether the list names `endpoint`, telling a refusal now and then.
	fn admit(&self, endpoint: EndpointId) -> Admission {
		let listed = self
			.endpoints
			.read()
			.unwrap_or_else(PoisonError::into_inner)
			.contains(&endpoint);
		if listed {
			Admission::Allow
		} else {
			let tell = self
				.refusals
				.lock()
				.unwrap_or_else(PoisonError::into_inner)
				.refuse(Instant::now());
			if let Some(others) = tell {
				(self.events)(Event::Refused { endpoint, others });
			}
			Admission::Deny {
				reason: Some(NOT_LISTED.to_owned()),
			}
		}
	}
}

/// Looks at the list's file every `every`, and takes it anew once it changed, stayed the
/// same for one look more, and reads, letting go at once of the endpoints that it no
/// longer names. A file that does not read leaves the list as it was. It tells each change
/// once.
pub(super) async fn watch(
	listed: Arc<Listed>,
	seen: Seen,
	clients: Option<Clients>,
	every: Duration,
) {
	let mut ticks = tokio::time::interval(every);
	ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
	ticks.tick().await;
	let mut settled = Settled {
		taken: seen,
		found: None,
	};
	loop {
		ticks.tick().await;
		let read = tokio::fs::read(&listed.path).await;
		let now = Seen(read.as_ref().map(Clone::clone).map_err(ToString::to_string));
		if settled.take(now).is_none() {
			continue;
		}
		let event = match read {
			Err(error) => Event::ListNotRead(ListError::Read {
				path: listed.path.clone(),
				error,
			}),
			Ok(bytes) => match parse(&bytes) {
				Err(line) => Event::ListNotRead(ListError::Line {
					path: listed.path.clone(),
					line,
				}),
				Ok(endpoints) => {
					let count = endpoints.len();
					for endpoint in listed.replace(endpoints) {
						if let Some(clients) = &clients {
							clients.disconnect(endpoint, None);
						}
					}
					Event::Listed { endpoints: count }
				}
			},
		};
		(listed.events)(event);
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_list_is_taken_once_it_reads_the_same_twice() {
		let seen = |text: &str| Seen(Ok(text.as_bytes().to_vec()));
		let mut settled = Settled {
			taken: seen("a"),
			found: None,
		};
		assert_eq!(settled.take(seen("a")), None);
		// Caught while it is written: empty, then cut short, then whole.
		assert_eq!(settled.take(seen("")), None);
		assert_eq!(settled.take(seen("a\nb")), None);
		assert_eq!(settled.take(seen("a\nb\nc")), None);
		assert_eq!(settled.take(seen("a\nb\nc")), Some(seen("a\nb\nc")));
		assert_eq!(settled.take(seen("a\nb\nc")), None);
		// Gone for a moment and back as it was: nothing to take.
		assert_eq!(settled.take(Seen(Err("gone".to_owned()))), None);
		assert_eq!(settled.take(seen("a\nb\nc")), None);
		assert_eq!(settled.take(seen("a\nb\nc")), None);
	}

	#[test]
	fn refusals_are_told_at_most_once_in_ten_seconds_with_a_count_of_the_others() {
		let start = Instant::now();
		let mut refusals = Refusals::default();
		assert_eq!(refusals.refuse(start), Some(0));
		for second in 1..10 {
			assert_eq!(refusals.refuse(start + Duration::from_secs(second)), None);
		}
		assert_eq!(refusals.refuse(start + TELL_REFUSALS), Some(9));
		assert_eq!(refusals.refuse(start + TELL_REFUSALS * 3), Some(0));
	}

	fn endpoint(seed: u8) -> EndpointId {
		iroh_base::SecretKey::from_bytes(&[seed; 32]).public()
	}

	#[test]
	fn a_list_names_an_endpoint_on_each_line_with_comments_and_blank_lines() {
		let (anna, ben) = (endpoint(1), endpoint(2));
		let text = format!(
			"\u{feff}# Our devices\n\n{}  # Anna's phone\r\n  {}\n#{}\n",
			anna.to_z32(),
			ben.to_z32().to_ascii_uppercase(),
			endpoint(3).to_z32()
		);
		assert_eq!(parse(text.as_bytes()), Ok(HashSet::from([anna, ben])));
		assert_eq!(parse(b""), Ok(HashSet::new()));
		assert_eq!(parse(b"# nobody\n\n"), Ok(HashSet::new()));
	}

	#[test]
	fn a_line_that_is_no_endpoint_id_in_z_base_32_is_named() {
		let anna = endpoint(1);
		let z32 = anna.to_z32();
		// iroh's own form, hexadecimal, is not the list's.
		for wrong in [
			anna.to_string(),
			format!("{z32} {z32}"),
			z32[1..].to_owned(),
			format!("{z32}y"),
			"not an endpoint".to_owned(),
		] {
			let text = format!("{z32}\n{wrong}\n");
			assert_eq!(parse(text.as_bytes()), Err(2), "{wrong}");
		}
		assert_eq!(parse(b"\xff\xfe\n"), Err(1));
	}
}
