//! The mailboxes' bucket: the options that name it and its keys, the checks as the relay
//! starts, and the mover, a thread that takes whole blobs there and deletes the objects of
//! blobs that went
//! ([technical design](https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#109-mailboxes)).

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use nibkeep_relay::bucket::{Bucket, BucketKeys, BucketPlace};
use nibkeep_relay::mailbox::MailboxStore;

use crate::mailboxes::{NotStarted, tell};
use crate::{Held, given, line};

/// How often the mover looks for whole blobs to take to the bucket, and objects to delete.
const EVERY: Duration = Duration::from_secs(60);

/// The bucket where the mailboxes keep whole blobs, as the operator names it.
#[derive(Debug, Clone, Default, clap::Args)]
pub(crate) struct BucketOptions {
	/// The bucket where the mailboxes keep whole blobs, by its URL with the bucket's name as
	/// its path, such as `https://s3.example.com/mailboxes`; more path after it begins the
	/// objects' keys. Parts of blobs stay in the folder of --mailboxes, and so do whole blobs
	/// without a bucket.
	#[arg(long, value_name = "URL", env = "NIBKEEP_RELAY_BUCKET", global = true)]
	pub bucket: Option<String>,
	/// The bucket's region, as its service names it.
	#[arg(
		long,
		value_name = "REGION",
		env = "NIBKEEP_RELAY_BUCKET_REGION",
		default_value = "us-east-1",
		global = true
	)]
	pub bucket_region: String,
	/// The file of the bucket's access key, readable by its owner alone: the key's ID on its
	/// first line, and its secret on the second.
	#[arg(
		long,
		value_name = "FILE",
		env = "NIBKEEP_RELAY_BUCKET_KEYS",
		global = true
	)]
	pub bucket_keys: Option<PathBuf>,
}

impl BucketOptions {
	/// The bucket, if one is named, or why its options do not hold.
	pub(crate) fn open(&self) -> Result<Option<Bucket>, String> {
		let url = self.bucket.as_deref().filter(|url| !url.is_empty());
		match (url, given(self.bucket_keys.clone())) {
			(None, None) => Ok(None),
			(Some(_), None) => {
				Err("the bucket needs its access key: --bucket-keys FILE".to_owned())
			}
			(None, Some(_)) => Err("--bucket-keys goes with --bucket URL".to_owned()),
			(Some(url), Some(keys)) => {
				let place = BucketPlace::parse(url, &self.bucket_region)
					.map_err(|why| format!("--bucket {url:?} does not hold: {why}"))?;
				let keys = BucketKeys::read(&keys)?;
				Bucket::open(place, keys)
					.map(Some)
					.map_err(|error| format!("cannot open the bucket: {error}"))
			}
		}
	}
}

/// Gives the mailboxes their bucket as the relay starts, once it answered; or, without one,
/// checks that their database names none, as their blobs would be out of reach.
pub(crate) fn attach(store: &MailboxStore, options: &BucketOptions) -> Result<(), NotStarted> {
	let Some(bucket) = options.open().map_err(NotStarted::Settings)? else {
		let objects = store
			.objects()
			.map_err(|error| NotStarted::Failed(format!("cannot read the mailboxes: {error}")))?;
		if objects.blobs > 0 || objects.to_delete > 0 {
			return Err(NotStarted::Settings(format!(
				"the mailboxes keep {} whole blobs in a bucket, and have {} objects to delete there: give it with --bucket URL and --bucket-keys FILE",
				objects.blobs, objects.to_delete
			)));
		}
		return Ok(());
	};
	let place = bucket.place().to_string();
	let answers = match bucket.check() {
		Ok(()) => true,
		Err(error) if error.refuses_the_keys() => {
			return Err(NotStarted::Settings(format!(
				"the bucket at {place} refuses its key: {error}"
			)));
		}
		// It may come back: until then, whole blobs wait in the folder.
		Err(error) => {
			line(&format!(
				"Warning: {error}. Whole blobs wait in the folder until it answers."
			));
			false
		}
	};
	store
		.use_bucket(bucket)
		.map_err(|error| NotStarted::Failed(error.to_string()))?;
	if answers && !holds_its_objects(store).map_err(NotStarted::Failed)? {
		return Err(NotStarted::Settings(wrong_bucket(&place)));
	}
	Ok(())
}

/// Whether the mailboxes' bucket holds what their database names there: a wrong URL, bucket
/// or prefix would have every read drop a blob as lost.
pub(crate) fn holds_its_objects(store: &MailboxStore) -> Result<bool, String> {
	store
		.bucket_holds_its_objects()
		.map_err(|error| format!("cannot check the bucket: {error}"))
}

/// Why a bucket that lacks the mailboxes' objects is refused.
pub(crate) fn wrong_bucket(place: &str) -> String {
	format!(
		"the bucket at {place} holds none of the objects that the mailboxes name there: check its URL, its prefix and its region"
	)
}

/// A thread that takes whole blobs to the bucket and deletes the objects of blobs that
/// went, at once and then every minute, until dropped.
pub(crate) struct Mover {
	stop: Arc<AtomicBool>,
	wake: Option<Sender<()>>,
	thread: Option<JoinHandle<()>>,
}

impl Mover {
	/// Starts it, if the mailboxes have a bucket.
	pub(crate) fn start(store: &MailboxStore) -> Result<Option<Self>, NotStarted> {
		if store.bucket().is_none() {
			return Ok(None);
		}
		let stop = Arc::new(AtomicBool::new(false));
		let (wake, woken) = mpsc::channel();
		let thread = {
			let store = store.clone();
			let stop = stop.clone();
			std::thread::Builder::new()
				.name("mailbox-bucket".to_owned())
				.spawn(move || {
					let held = Mutex::new(Held::default());
					loop {
						work(&store, &stop, &held);
						match woken.recv_timeout(EVERY) {
							Err(RecvTimeoutError::Timeout) => {}
							Ok(()) | Err(RecvTimeoutError::Disconnected) => return,
						}
					}
				})
				.map_err(|error| NotStarted::Failed(format!("cannot start a thread: {error}")))?
		};
		Ok(Some(Self {
			stop,
			wake: Some(wake),
			thread: Some(thread),
		}))
	}
}

impl Drop for Mover {
	fn drop(&mut self) {
		self.stop.store(true, Ordering::Relaxed);
		drop(self.wake.take());
		if let Some(thread) = self.thread.take() {
			let _ = thread.join();
		}
	}
}

/// One pass of the mover: moves what waits, then deletes what went.
fn work(store: &MailboxStore, stop: &AtomicBool, held: &Mutex<Held>) {
	let stopped = || stop.load(Ordering::Relaxed);
	match store.move_to_bucket(&stopped) {
		Ok(moved) if moved.dropped > 0 => line(&format!(
			"Dropped {} whole blobs whose bytes were lost or changed in the folder: their mailboxes ask for them again.",
			moved.dropped
		)),
		Ok(_) => {}
		Err(error) => tell(
			held,
			&format!(
				"Error: whole blobs cannot go to the bucket: {error}. They wait in the folder, and are tried again in a minute."
			),
		),
	}
	if let Err(error) = store.delete_from_bucket(&stopped) {
		tell(
			held,
			&format!("Error: objects of the bucket cannot be deleted: {error}."),
		);
	}
}
