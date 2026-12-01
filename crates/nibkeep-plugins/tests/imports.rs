//! Of WASI, a plugin has the clocks' readings, random numbers, an empty environment and no
//! folders, under whichever release of WASI 0.2 it imports; it starts though it imports
//! files, the network, the standard streams or waiting, and stops if it calls them.

use nibkeep_plugins::{Error, Stop};

use super::{EXECUTIONS, LIMITS, call, host, start};

/// A plugin that reads WASI's random numbers and its monotonic clock, as of `version`.
fn random_and_clock(version: &str) -> String {
	format!(
		r#"(component
	(import "wasi:random/random@{version}" (instance $random
		(export "get-random-u64" (func (result u64)))))
	(import "wasi:clocks/monotonic-clock@{version}" (instance $clock
		(export "now" (func (result u64)))))
	(alias export $random "get-random-u64" (func $random_u64))
	(alias export $clock "now" (func $now))
	(core func $random_u64_core (canon lower (func $random_u64)))
	(core func $now_core (canon lower (func $now)))
	(core module $m
		(import "wasi" "random" (func $random (result i64)))
		(import "wasi" "now" (func $now (result i64)))
		(func (export "random") (result i64) call $random)
		(func (export "now") (result i64) call $now))
	(core instance $wasi
		(export "random" (func $random_u64_core))
		(export "now" (func $now_core)))
	(core instance $i (instantiate $m (with "wasi" (instance $wasi))))
	(func (export "random") (result u64) (canon lift (core func $i "random")))
	(func (export "now") (result u64) (canon lift (core func $i "now"))))"#
	)
}

/// A plugin that asks WASI for random bytes, its arguments and the time of day, which come
/// back in its memory: it gives back how many bytes and arguments it got, and the seconds.
const IN_MEMORY: &str = r#"(component
	(import "wasi:random/random@0.2.3" (instance $random
		(export "get-random-bytes" (func (param "len" u64) (result (list u8))))))
	(import "wasi:cli/environment@0.2.3" (instance $environment
		(export "get-arguments" (func (result (list string))))))
	(import "wasi:clocks/wall-clock@0.2.3" (instance $wall
		(type $datetime (record (field "seconds" u64) (field "nanoseconds" u32)))
		(export "datetime" (type $datetime_export (eq $datetime)))
		(export "now" (func (result $datetime_export)))))
	(core module $memory
		(memory (export "memory") 1)
		(global $next (mut i32) (i32.const 1024))
		(func (export "realloc") (param i32 i32 i32 i32) (result i32)
			(local $at i32)
			global.get $next
			local.get 2
			i32.add
			i32.const 1
			i32.sub
			i32.const 0
			local.get 2
			i32.sub
			i32.and
			local.tee $at
			local.get 3
			i32.add
			global.set $next
			local.get $at))
	(core instance $memory_instance (instantiate $memory))
	(alias core export $memory_instance "memory" (core memory $mem))
	(alias core export $memory_instance "realloc" (core func $realloc))
	(alias export $random "get-random-bytes" (func $bytes))
	(alias export $environment "get-arguments" (func $arguments))
	(alias export $wall "now" (func $now))
	(core func $bytes_core (canon lower (func $bytes) (memory $mem) (realloc $realloc)))
	(core func $arguments_core (canon lower (func $arguments) (memory $mem) (realloc $realloc)))
	(core func $now_core (canon lower (func $now) (memory $mem)))
	(core module $m
		(import "memory" "memory" (memory 1))
		(import "wasi" "bytes" (func $bytes (param i64 i32)))
		(import "wasi" "arguments" (func $arguments (param i32)))
		(import "wasi" "now" (func $now (param i32)))
		(func (export "bytes") (param i64) (result i32)
			local.get 0
			i32.const 0
			call $bytes
			i32.const 4
			i32.load)
		(func (export "arguments") (result i32)
			i32.const 0
			call $arguments
			i32.const 4
			i32.load)
		(func (export "seconds") (result i64)
			i32.const 0
			call $now
			i32.const 0
			i64.load))
	(core instance $wasi
		(export "bytes" (func $bytes_core))
		(export "arguments" (func $arguments_core))
		(export "now" (func $now_core)))
	(core instance $i (instantiate $m
		(with "memory" (instance $memory_instance))
		(with "wasi" (instance $wasi))))
	(func (export "bytes") (param "len" u64) (result u32) (canon lift (core func $i "bytes")))
	(func (export "arguments") (result u32) (canon lift (core func $i "arguments")))
	(func (export "seconds") (result u64) (canon lift (core func $i "seconds"))))"#;

/// A plugin that asks WASI for the folders it may open files in, as wasi-libc does before it
/// opens a file: it gives back how many it got.
const FOLDERS: &str = r#"(component $plugin
	(import "wasi:filesystem/types@0.2.12" (instance $types
		(export "descriptor" (type (sub resource)))))
	(alias export $types "descriptor" (type $descriptor))
	(import "wasi:filesystem/preopens@0.2.12" (instance $preopens
		(alias outer $plugin $descriptor (type $outer))
		(export "descriptor" (type $folder (eq $outer)))
		(export "get-directories" (func (result (list (tuple (own $folder) string)))))))
	(core module $memory
		(memory (export "memory") 1)
		(func (export "realloc") (param i32 i32 i32 i32) (result i32)
			i32.const 1024))
	(core instance $memory_instance (instantiate $memory))
	(alias core export $memory_instance "memory" (core memory $mem))
	(alias core export $memory_instance "realloc" (core func $realloc))
	(alias export $preopens "get-directories" (func $folders))
	(core func $folders_core (canon lower (func $folders) (memory $mem) (realloc $realloc)))
	(core module $m
		(import "memory" "memory" (memory 1))
		(import "wasi" "folders" (func $folders (param i32)))
		(func (export "folders") (result i32)
			i32.const 0
			call $folders
			i32.const 4
			i32.load))
	(core instance $wasi (export "folders" (func $folders_core)))
	(core instance $i (instantiate $m
		(with "memory" (instance $memory_instance))
		(with "wasi" (instance $wasi))))
	(func (export "folders") (result u32) (canon lift (core func $i "folders"))))"#;

/// A plugin that imports `interface` of WASI, with a function `name` that it calls.
///
/// The function's type is simpler than WASI's own: had the host given the plugin that
/// function, the plugin would not even start, its type being another.
fn importing(interface: &str, name: &str) -> String {
	format!(
		r#"(component
	(import "{interface}" (instance $wasi
		(export "{name}" (func (result u32)))))
	(alias export $wasi "{name}" (func $imported))
	(core func $imported_core (canon lower (func $imported)))
	(core module $m
		(import "wasi" "imported" (func $imported (result i32)))
		(func (export "reach") (result i32) call $imported))
	(core instance $wasi_core (export "imported" (func $imported_core)))
	(core instance $i (instantiate $m (with "wasi" (instance $wasi_core))))
	(func (export "reach") (result u32) (canon lift (core func $i "reach"))))"#
	)
}

#[test]
fn imports_a_plugin_reads_clocks_and_random_numbers_of_any_release_of_wasi() {
	for execution in EXECUTIONS {
		let host = host(execution);
		for version in ["0.2.0", "0.2.3", "0.2.12", "0.2.99"] {
			let mut running = start(&host, &random_and_clock(version), LIMITS).expect("started");
			let (first,): (u64,) = call(&mut running, "random", ()).expect("a number");
			let (second,): (u64,) = call(&mut running, "random", ()).expect("a number");
			assert_ne!(first, second, "{execution:?}, {version}");
			let (earlier,): (u64,) = call(&mut running, "now", ()).expect("a time");
			let (later,): (u64,) = call(&mut running, "now", ()).expect("a time");
			assert!(later >= earlier, "{execution:?}, {version}");
		}
	}
}

#[test]
fn imports_a_plugin_gets_random_bytes_the_time_of_day_and_no_arguments() {
	for execution in EXECUTIONS {
		let host = host(execution);
		let mut running = start(&host, IN_MEMORY, LIMITS).expect("started");
		let (bytes,): (u32,) = call(&mut running, "bytes", (16u64,)).expect("bytes");
		assert_eq!(bytes, 16, "{execution:?}");
		let (arguments,): (u32,) = call(&mut running, "arguments", ()).expect("arguments");
		assert_eq!(arguments, 0, "{execution:?}");
		let (seconds,): (u64,) = call(&mut running, "seconds", ()).expect("the time");
		// Some time after this test was written, in November 2026.
		assert!(seconds > 1_795_000_000, "{execution:?}: {seconds}");
	}
}

#[test]
fn imports_a_plugin_has_no_folders_to_open_files_in() {
	for execution in EXECUTIONS {
		let host = host(execution);
		let mut running = start(&host, FOLDERS, LIMITS).expect("started");
		let (folders,): (u32,) = call(&mut running, "folders", ()).expect("folders");
		assert_eq!(folders, 0, "{execution:?}");
	}
}

#[test]
fn imports_a_plugin_that_asks_for_more_random_bytes_than_it_may_hold_is_stopped() {
	for execution in EXECUTIONS {
		let host = host(execution);
		let mut running = start(&host, IN_MEMORY, LIMITS).expect("started");
		let asked: Result<(u32,), Error> = call(&mut running, "bytes", (1u64 << 40,));
		assert!(
			matches!(asked, Err(Error::Stopped(Stop::Memory))),
			"{execution:?}: {asked:?}"
		);
	}
}

#[test]
fn imports_a_plugin_that_reaches_for_files_the_network_streams_or_waiting_is_stopped() {
	let reaching = [
		("wasi:filesystem/types@0.2.12", "filesystem-error-code"),
		("wasi:sockets/instance-network@0.2.12", "instance-network"),
		("wasi:sockets/tcp-create-socket@0.2.12", "create-tcp-socket"),
		("wasi:sockets/ip-name-lookup@0.2.12", "resolve-addresses"),
		("wasi:cli/exit@0.2.12", "exit"),
		("wasi:cli/stdin@0.2.12", "get-stdin"),
		("wasi:cli/stdout@0.2.12", "get-stdout"),
		("wasi:cli/stderr@0.2.12", "get-stderr"),
		("wasi:io/poll@0.2.12", "poll"),
		// Waiting would hold the host's thread past any deadline.
		("wasi:clocks/monotonic-clock@0.2.12", "subscribe-duration"),
		("wasi:clocks/monotonic-clock@0.2.3", "subscribe-instant"),
		// Another version of WASI, whose functions may have other types.
		("wasi:random/random@0.3.0", "get-random-u64"),
	];
	for execution in EXECUTIONS {
		let host = host(execution);
		for (interface, name) in reaching {
			let mut running = start(&host, &importing(interface, name), LIMITS).expect("started");
			let reached: Result<(u32,), Error> = call(&mut running, "reach", ());
			let Err(Error::Stopped(Stop::Trap(message))) = reached else {
				panic!("{execution:?}, {interface}: {reached:?}");
			};
			assert!(message.contains(interface), "{execution:?}: {message}");
		}
	}
}

#[test]
fn imports_a_plugin_that_imports_a_wasi_function_with_another_type_does_not_start() {
	for execution in EXECUTIONS {
		let host = host(execution);
		let started = start(
			&host,
			&importing("wasi:random/random@0.2.12", "get-random-u64"),
			LIMITS,
		);
		assert!(
			matches!(started, Err(Error::Link(_))),
			"{execution:?}: {:?}",
			started.err()
		);
	}
}
