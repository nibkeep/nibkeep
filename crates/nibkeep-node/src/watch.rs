//! Hearing that something changed in a folder of this device, so that a live place is looked at
//! soon after a save ([technical design: live places]).
//!
//! Windows tells that something changed, and not what. Linux tells of each file, and also when
//! a program that wrote to one closes it. macOS tells of each file, but not of its closing.
//!
//! [technical design: live places]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#154-live-places

use std::collections::BTreeSet;
use std::io;
use std::path::Path;

/// Hears that something changed in a folder, at any depth.
pub(crate) struct Watch(system::Watch);

impl Watch {
	/// Begins to listen to the folder at `root`.
	pub(crate) fn new(root: &Path) -> io::Result<Self> {
		system::Watch::new(root).map(Self)
	}

	/// Whether something changed since this was last asked, but for reading. An error once
	/// nothing more is told.
	pub(crate) fn changed(&mut self) -> io::Result<bool> {
		self.0.changed()
	}

	/// The files that programs wrote to and have not closed, by path in the folder, with `/`
	/// between names; `None` where the system does not tell it so.
	pub(crate) fn open(&self) -> Option<BTreeSet<String>> {
		self.0.open()
	}
}

#[cfg(windows)]
mod system {
	use std::collections::BTreeSet;
	use std::io;
	use std::path::Path;
	use std::time::Duration;

	pub(super) struct Watch(nibkeep_drives::FolderWatch);

	impl Watch {
		pub(super) fn new(root: &Path) -> io::Result<Self> {
			nibkeep_drives::FolderWatch::new(root).map(Self)
		}

		pub(super) fn changed(&mut self) -> io::Result<bool> {
			self.0.changed(Duration::ZERO)
		}

		#[expect(clippy::unused_self, reason = "other systems tell")]
		pub(super) fn open(&self) -> Option<BTreeSet<String>> {
			// Windows says it of each file when it is asked.
			None
		}
	}
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod system {
	use std::collections::BTreeSet;
	use std::io;
	use std::path::{Path, PathBuf};
	use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

	use notify::event::{AccessKind, AccessMode, ModifyKind};
	use notify::{Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher as _};

	pub(super) struct Watch {
		root: PathBuf,
		told: Arc<Mutex<Told>>,
		/// It tells until it is dropped.
		_watcher: RecommendedWatcher,
	}

	/// What the system told since it was asked last.
	#[derive(Default)]
	struct Told {
		changed: bool,
		failed: Option<String>,
		/// The files written to and not closed.
		open: BTreeSet<PathBuf>,
	}

	impl Told {
		fn take(&mut self, event: &Event) {
			self.changed |= match event.kind {
				EventKind::Modify(ModifyKind::Data(_)) => {
					self.open.extend(event.paths.iter().cloned());
					true
				}
				// Written to again, one that was renamed is told of by its new name.
				EventKind::Access(AccessKind::Close(AccessMode::Write))
				| EventKind::Modify(ModifyKind::Name(_))
				| EventKind::Remove(_) => {
					for path in &event.paths {
						self.open.remove(path);
					}
					true
				}
				// Reading changes nothing, this program's own above all.
				EventKind::Access(_) => false,
				_ => true,
			};
			// More happened than the system could tell.
			if event.need_rescan() {
				self.open.clear();
				self.changed = true;
			}
		}
	}

	fn locked(told: &Mutex<Told>) -> MutexGuard<'_, Told> {
		told.lock().unwrap_or_else(PoisonError::into_inner)
	}

	impl Watch {
		pub(super) fn new(root: &Path) -> io::Result<Self> {
			let told = Arc::new(Mutex::new(Told::default()));
			let hears = Arc::clone(&told);
			let config = Config::default().with_follow_symlinks(false);
			let tell = move |event: notify::Result<Event>| match event {
				Ok(event) => locked(&hears).take(&event),
				Err(error) => locked(&hears).failed = Some(error.to_string()),
			};
			let mut watcher = RecommendedWatcher::new(tell, config).map_err(io::Error::other)?;
			(watcher.watch(root, RecursiveMode::Recursive)).map_err(io::Error::other)?;
			Ok(Self {
				root: root.to_owned(),
				told,
				_watcher: watcher,
			})
		}

		pub(super) fn changed(&mut self) -> io::Result<bool> {
			let mut told = locked(&self.told);
			match told.failed.take() {
				Some(why) => Err(io::Error::other(why)),
				None => Ok(std::mem::take(&mut told.changed)),
			}
		}

		pub(super) fn open(&self) -> Option<BTreeSet<String>> {
			if cfg!(target_os = "macos") {
				return None;
			}
			let told = locked(&self.told);
			let open = (told.open.iter())
				.filter_map(|path| path.strip_prefix(&self.root).ok()?.to_str())
				.map(str::to_owned);
			Some(open.collect())
		}
	}
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
mod system {
	use std::collections::BTreeSet;
	use std::io;
	use std::path::Path;

	/// Nothing is heard here: a live place is looked at now and then.
	pub(super) enum Watch {}

	impl Watch {
		pub(super) fn new(_: &Path) -> io::Result<Self> {
			Err(io::ErrorKind::Unsupported.into())
		}

		pub(super) fn changed(&mut self) -> io::Result<bool> {
			match *self {}
		}

		pub(super) fn open(&self) -> Option<BTreeSet<String>> {
			match *self {}
		}
	}
}

#[cfg(all(test, any(windows, target_os = "linux", target_os = "macos")))]
mod tests {
	use std::fs;
	use std::io::Write as _;
	use std::time::{Duration, Instant};

	use super::*;

	/// Whether a change is told of soon.
	fn hears(watch: &mut Watch) -> bool {
		let began = Instant::now();
		while began.elapsed() < Duration::from_secs(10) {
			if watch.changed().expect("asks") {
				return true;
			}
			std::thread::sleep(Duration::from_millis(20));
		}
		false
	}

	/// Asks until nothing more is told for a while.
	fn quiet(watch: &mut Watch) {
		loop {
			std::thread::sleep(Duration::from_millis(300));
			if !watch.changed().expect("asks") {
				return;
			}
		}
	}

	#[test]
	fn changes_are_heard_also_in_folders_made_later_but_reading_is_not() {
		let folder = std::env::temp_dir().join(format!("nibkeep-watch-{}", std::process::id()));
		let _ = fs::remove_dir_all(&folder);
		fs::create_dir_all(&folder).expect("makes the folder");
		let folder = folder.canonicalize().expect("is there");
		let mut watch = Watch::new(&folder).expect("listens");
		quiet(&mut watch);
		fs::create_dir_all(folder.join("in/deep")).expect("makes folders");
		assert!(hears(&mut watch));
		quiet(&mut watch);
		let file = folder.join("in/deep/a.txt");
		let mut open = fs::File::create(&file).expect("makes a file");
		open.write_all(b"a").expect("writes");
		open.flush().expect("flushes");
		assert!(hears(&mut watch));
		quiet(&mut watch);
		if let Some(told) = watch.open() {
			assert_eq!(told, BTreeSet::from(["in/deep/a.txt".to_owned()]));
		}
		drop(open);
		quiet(&mut watch);
		assert!(watch.open().is_none_or(|open| open.is_empty()));
		assert_eq!(fs::read(&file).expect("reads"), b"a");
		std::thread::sleep(Duration::from_millis(300));
		assert!(!watch.changed().expect("asks"), "it was only read");
		fs::remove_file(&file).expect("deletes");
		assert!(hears(&mut watch));
		drop(watch);
		fs::remove_dir_all(&folder).expect("cleans up");
	}
}
