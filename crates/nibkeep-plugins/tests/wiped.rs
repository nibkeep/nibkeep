//! A host that wipes its plugins' memory overwrites every byte a plugin could have written,
//! as the plugin stops and as its memory moves to a larger block; its limits hold as ever.

use std::sync::Mutex;

use nibkeep_plugins::{Error, Execution, Host, Limits, Options, Stop, WipeHook};

use super::{EXECUTIONS, LIMITS, call, compile};

/// The secret that the tests give a plugin.
const SECRET: &str = "a secret that must not stay behind 4f9c";

/// A plugin that keeps a string it is given in its memory, and grows that memory as asked.
/// Its memory begins with data of its own, as a real plugin's does.
const KEEP: &str = r#"(component
	(core module $m
		(memory (export "memory") 1)
		(data (i32.const 16) "the plugin's own data")
		(global $next (mut i32) (i32.const 1024))
		(func (export "realloc") (param i32 i32 i32 i32) (result i32)
			(local $at i32)
			global.get $next
			local.tee $at
			local.get 3
			i32.add
			global.set $next
			local.get $at)
		(func (export "keep") (param i32 i32))
		(func (export "grow") (param i32) (result i32)
			local.get 0
			memory.grow))
	(core instance $i (instantiate $m))
	(alias core export $i "memory" (core memory $mem))
	(alias core export $i "realloc" (core func $realloc))
	(func (export "keep") (param "secret" string)
		(canon lift (core func $i "keep") (memory $mem) (realloc $realloc)))
	(func (export "grow") (param "pages" u32) (result s32)
		(canon lift (core func $i "grow"))))"#;

/// How often the secret is in `bytes`.
fn count(bytes: &[u8]) -> usize {
	bytes
		.windows(SECRET.len())
		.filter(|window| *window == SECRET.as_bytes())
		.count()
}

/// A host that wipes its plugins' memory, showing it to `hook` just before and after.
fn wiping(execution: Execution, hook: WipeHook) -> Host {
	Host::new(Options {
		execution,
		wipe_memory: true,
		wipe_hook: Some(hook),
		..Options::default()
	})
	.expect("a host")
}

/// What `seen` saw of each memory wiped: whether it was after the overwrite, and how often
/// the secret was in it.
static SEEN: Mutex<Vec<(bool, usize)>> = Mutex::new(Vec::new());

fn see(overwritten: bool, bytes: &[u8]) {
	SEEN.lock()
		.expect("not poisoned")
		.push((overwritten, count(bytes)));
}

#[test]
fn wiped_what_a_plugin_held_is_overwritten_as_it_stops_and_as_its_memory_moves() {
	for execution in EXECUTIONS {
		SEEN.lock().expect("not poisoned").clear();
		let host = wiping(execution, see);
		assert!(host.wipe_memory());
		let plugin = compile(&host, KEEP);
		let linker = host.linker();
		let mut running = host
			.prepare(&linker, &plugin)
			.and_then(|prepared| prepared.start((), LIMITS))
			.expect("started");
		let (): () = call(&mut running, "keep", (SECRET,)).expect("kept");
		// From one page to five: past the first block, so the memory moves to a larger one,
		// and the first is overwritten.
		let (before,): (i32,) = call(&mut running, "grow", (4u32,)).expect("grown");
		assert_eq!(before, 1, "{execution:?}");
		assert_eq!(
			*SEEN.lock().expect("not poisoned"),
			[(false, 1), (true, 0)],
			"{execution:?}"
		);
		drop(running);
		assert_eq!(
			*SEEN.lock().expect("not poisoned"),
			[(false, 1), (true, 0), (false, 1), (true, 0)],
			"{execution:?}"
		);
	}
}

fn ignore(_overwritten: bool, _bytes: &[u8]) {}

/// A plugin that grows its memory, a page of 64 KiB at a time, as it is asked.
const GROW: &str = r#"(component
	(core module $m
		(memory 1)
		(func (export "grow") (param i32) (result i32)
			local.get 0
			memory.grow))
	(core instance $i (instantiate $m))
	(func (export "grow") (param "pages" u32) (result s32)
		(canon lift (core func $i "grow"))))"#;

/// A plugin whose memory has a maximum of two pages.
const SMALL: &str = r#"(component
	(core module $m
		(memory 1 2)
		(func (export "grow") (param i32) (result i32)
			local.get 0
			memory.grow))
	(core instance $i (instantiate $m))
	(func (export "grow") (param "pages" u32) (result s32)
		(canon lift (core func $i "grow"))))"#;

#[test]
fn wiped_the_ceiling_and_a_memorys_maximum_hold() {
	for execution in EXECUTIONS {
		let host = wiping(execution, ignore);
		let limits = Limits {
			memory: 1 << 20,
			..LIMITS
		};
		let plugin = compile(&host, GROW);
		let linker = host.linker();
		let mut running = host
			.prepare(&linker, &plugin)
			.and_then(|prepared| prepared.start((), limits))
			.expect("started");
		let (before,): (i32,) = call(&mut running, "grow", (8u32,)).expect("grown");
		assert_eq!(before, 1, "{execution:?}");
		let grown: Result<(i32,), Error> = call(&mut running, "grow", (64u32,));
		assert!(
			matches!(grown, Err(Error::Stopped(Stop::Memory))),
			"{execution:?}: {grown:?}"
		);

		let plugin = compile(&host, SMALL);
		let mut running = host
			.prepare(&linker, &plugin)
			.and_then(|prepared| prepared.start((), limits))
			.expect("started");
		let (before,): (i32,) = call(&mut running, "grow", (1u32,)).expect("grown");
		assert_eq!(before, 1, "{execution:?}");
		// Past the maximum, a memory does not grow, and the plugin goes on.
		let (refused,): (i32,) = call(&mut running, "grow", (1u32,)).expect("answered");
		assert_eq!(refused, -1, "{execution:?}");
	}
}
