//! A holder of the sync role whose process has no more files to open: it refuses the syncs
//! it cannot answer, says why, and goes on; once files are free, it answers again
//! ([technical design](https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#105-the-sync-role)).
//! A binary of its own, as it lowers the process's limit of open files.

#![cfg(unix)]

mod common;

use std::fs::File;
use std::sync::atomic::{AtomicBool, Ordering};

use common::holders::{Stops, Told, call, caller, free_port, hold, paired, told, wait_until};
use nibkeep_sync::{Reason, SyncError};
use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};

#[test]
fn a_holder_out_of_files_refuses_says_why_and_goes_on() {
	// Few files, so that they run out at once.
	let limit = getrlimit(Resource::Nofile);
	setrlimit(
		Resource::Nofile,
		Rlimit {
			current: Some(256),
			maximum: limit.maximum,
		},
	)
	.expect("lowers the limit");
	let devices = paired("out of files");
	let (mut laptop, laptop_network) = caller(&devices.laptop);
	let desk_endpoint = devices.desk.open().expect("opens").endpoint();
	let port = free_port();
	let stop = AtomicBool::new(false);
	let told_here = Told::default();
	std::thread::scope(|scope| {
		let holder = scope.spawn(|| hold(&devices.desk, port, &stop, &told_here));
		let _stops = Stops(&stop);
		wait_until("the holder starts", || told(&told_here, "started", ""));
		// Every file that the process may open, taken; again as other work of the holder
		// ends, and lets go of some.
		let mut taken = Vec::new();
		let mut take = || {
			while let Ok(file) = File::open("/dev/null") {
				taken.push(file);
			}
		};
		take();
		wait_until("the holder says why it fails", || {
			told(&told_here, "failed: ", "Too many open files")
		});
		assert!(!holder.is_finished(), "the holder ended");
		// The holder takes the sync, and refuses it, as it cannot open the library: the
		// sync failed, and the holder is never "busy".
		std::thread::sleep(std::time::Duration::from_secs(1));
		take();
		let failed = call(&mut laptop, &laptop_network, (desk_endpoint, port));
		assert!(
			matches!(failed, Err(SyncError::Ended(Reason::Failed))),
			"{failed:?}"
		);
		wait_until("the holder names the error", || {
			told(&told_here, "refused: ", "open")
		});
		drop(take);
		drop(taken);
		call(&mut laptop, &laptop_network, (desk_endpoint, port)).expect("syncs");
		assert!(!holder.is_finished(), "the holder ended");
		stop.store(true, Ordering::SeqCst);
	});
	let lines = told_here.into_inner().expect("unlocks");
	assert!(
		!lines.iter().any(|line| line.contains("to itself")),
		"{lines:#?}"
	);
	setrlimit(Resource::Nofile, limit).expect("restores the limit");
}
