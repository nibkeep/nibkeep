//! A plugin runs in a helper process, which the test program is too: started with `helper`
//! and a mode, it serves one run; started otherwise, it runs the tests. Its `main` is its
//! own, as the harness would take the helper's standard streams.

#![allow(clippy::disallowed_methods, clippy::disallowed_macros)] // Tests may.

use std::env;
use std::io::Write;
use std::process::{self, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use nibkeep_plugins::{Error, Execution, Host, Limits, Options, Plugin, Stop, helper};

/// Both ways of running a plugin, which every test tries.
const EXECUTIONS: [Execution; 2] = [Execution::Compiled, Execution::Interpreted];

/// Limits that no test's plugin reaches unless it means to.
const LIMITS: Limits = Limits {
	deadline: Duration::from_secs(10),
	memory: 16 << 20,
};

/// How long a helper may take, unless a test means it to run out.
const TIMEOUT: Duration = Duration::from_secs(60);

/// A plugin, with a memory, that doubles a number, or never returns.
const PLUGIN: &str = r#"(component
	(core module $m
		(memory 1)
		(func (export "double") (param i32) (result i32)
			local.get 0
			i32.const 2
			i32.mul)
		(func (export "spin")
			(loop $forever
				br $forever)))
	(core instance $i (instantiate $m))
	(func (export "double") (param "n" u32) (result u32)
		(canon lift (core func $i "double")))
	(func (export "spin")
		(canon lift (core func $i "spin"))))"#;

/// The helper's side: runs the plugin as `mode` says.
fn serve(mode: &str) {
	match mode {
		// Refuses at once, before reading its request.
		"refuse" => {
			let message = b"refused";
			let mut answer = vec![9];
			answer.extend_from_slice(&(message.len() as u64).to_le_bytes());
			answer.extend_from_slice(message);
			std::io::stdout().write_all(&answer).expect("answered");
			return;
		}
		// Leaves a process of its own behind, which holds its output open, and ends.
		"leave" => {
			let program = env::current_exe().expect("this program");
			// Left running on purpose: it is to outlive the helper, which ends here.
			#[allow(clippy::zombie_processes)]
			Command::new(program)
				.arg("sleep")
				.stdin(Stdio::null())
				.spawn()
				.expect("started");
			return;
		}
		_ => {}
	}
	let served = helper::serve(|host, plugin, limits, input| {
		match mode {
			"hang" => thread::sleep(Duration::from_secs(600)),
			"crash" => process::exit(3),
			"garbage" => {
				let _ = std::io::stdout().write_all(b"\x07not an answer");
				process::exit(0);
			}
			_ => {}
		}
		run(host, plugin, limits, input, mode)
	});
	served.expect("served");
}

/// Runs the plugin's function `name` with the number in `input`, and gives back the answer.
fn run(
	host: &Host,
	plugin: &Plugin,
	limits: Limits,
	input: &[u8],
	name: &str,
) -> Result<Vec<u8>, Error> {
	let linker = host.linker::<()>();
	let mut running = host.prepare(&linker, plugin)?.start((), limits)?;
	if name == "spin" {
		running.call(|store, instance| {
			instance
				.get_typed_func::<(), ()>(&mut *store, "spin")?
				.call(&mut *store, ())
		})?;
		return Ok(Vec::new());
	}
	let wipes = u8::from(host.wipe_memory());
	let n = u32::from_le_bytes(
		input
			.try_into()
			.map_err(|_| Error::Helper("not a number".to_owned()))?,
	);
	let (doubled,) = running.call(|store, instance| {
		instance
			.get_typed_func::<(u32,), (u32,)>(&mut *store, "double")?
			.call(&mut *store, (n,))
	})?;
	let mut answer = doubled.to_le_bytes().to_vec();
	answer.push(wipes);
	Ok(answer)
}

/// The app's side: a host, the plugin saved on it, and a run of it in a helper.
fn host(execution: Execution, wipe_memory: bool) -> (Host, Vec<u8>) {
	let host = Host::new(Options {
		execution,
		wipe_memory,
		..Options::default()
	})
	.expect("a host");
	let plugin = host
		.compile(&wat::parse_str(PLUGIN).expect("a component"))
		.expect("compiled");
	let saved = host.save(&plugin).expect("saved");
	(host, saved)
}

fn in_helper(
	host: &Host,
	saved: &[u8],
	mode: &str,
	limits: Limits,
	timeout: Duration,
) -> Result<Vec<u8>, Error> {
	let program = env::current_exe().expect("this program");
	let mut command = Command::new(program);
	command.arg("helper").arg(mode);
	helper::run(
		host,
		&mut command,
		saved,
		limits,
		&21u32.to_le_bytes(),
		timeout,
	)
	.map(|answer| answer.to_vec())
}

fn runs_a_plugin_in_a_helper_with_the_hosts_options() {
	for execution in EXECUTIONS {
		for wipe_memory in [false, true] {
			let (host, saved) = host(execution, wipe_memory);
			let answer = in_helper(&host, &saved, "double", LIMITS, TIMEOUT).expect("an answer");
			assert_eq!(
				answer,
				[42, 0, 0, 0, u8::from(wipe_memory)],
				"{execution:?}"
			);
		}
	}
}

fn a_plugin_stopped_in_a_helper_is_stopped_for_the_app() {
	for execution in EXECUTIONS {
		let (host, saved) = host(execution, true);
		let limits = Limits {
			deadline: Duration::from_millis(50),
			..LIMITS
		};
		let answer = in_helper(&host, &saved, "spin", limits, TIMEOUT);
		assert!(
			matches!(answer, Err(Error::Stopped(Stop::Deadline))),
			"{execution:?}: {answer:?}"
		);
	}
}

fn a_helper_loads_only_what_its_hosts_key_sealed() {
	let (app, _) = host(Execution::Compiled, true);
	let (_, foreign) = host(Execution::Compiled, true);
	let answer = in_helper(&app, &foreign, "double", LIMITS, TIMEOUT);
	assert!(matches!(answer, Err(Error::Foreign)), "{answer:?}");
}

fn a_helper_that_does_not_answer_in_time_is_ended() {
	let (host, saved) = host(Execution::Compiled, true);
	let started = Instant::now();
	let answer = in_helper(&host, &saved, "hang", LIMITS, Duration::from_millis(500));
	assert!(matches!(answer, Err(Error::Helper(_))), "{answer:?}");
	assert!(
		started.elapsed() < Duration::from_secs(30),
		"{:?}",
		started.elapsed()
	);
}

fn a_helper_that_ends_without_an_answer_or_with_another_fails() {
	let (host, saved) = host(Execution::Compiled, true);
	for mode in ["crash", "garbage"] {
		let answer = in_helper(&host, &saved, mode, LIMITS, TIMEOUT);
		assert!(
			matches!(answer, Err(Error::Helper(_))),
			"{mode}: {answer:?}"
		);
	}
}

fn a_helper_that_refuses_before_reading_its_request_is_heard() {
	let (host, saved) = host(Execution::Compiled, true);
	let program = env::current_exe().expect("this program");
	let mut command = Command::new(program);
	command.arg("helper").arg("refuse");
	// More than a pipe holds, so that writing it fails once the helper is gone.
	let input = vec![7; 16 << 20];
	let answer = helper::run(&host, &mut command, &saved, LIMITS, &input, TIMEOUT);
	assert!(
		matches!(&answer, Err(Error::Helper(message)) if message == "refused"),
		"{answer:?}"
	);
}

fn a_helper_whose_output_another_process_holds_open_fails_at_once() {
	let (host, saved) = host(Execution::Compiled, true);
	let started = Instant::now();
	let answer = in_helper(&host, &saved, "leave", LIMITS, TIMEOUT);
	assert!(matches!(answer, Err(Error::Helper(_))), "{answer:?}");
	assert!(
		started.elapsed() < Duration::from_secs(10),
		"{:?}",
		started.elapsed()
	);
}

fn a_program_that_is_no_helper_fails() {
	let (host, saved) = host(Execution::Compiled, true);
	let program = if cfg!(windows) { "cmd" } else { "true" };
	let mut command = Command::new(program);
	if cfg!(windows) {
		command.args(["/c", "exit 0"]);
	}
	let answer = helper::run(&host, &mut command, &saved, LIMITS, &[], TIMEOUT);
	assert!(matches!(answer, Err(Error::Helper(_))), "{answer:?}");
}

fn main() {
	let mut args = env::args().skip(1);
	match args.next().as_deref() {
		Some("helper") => {
			serve(&args.next().unwrap_or_default());
			return;
		}
		Some("sleep") => {
			thread::sleep(Duration::from_secs(20));
			return;
		}
		_ => {}
	}
	let tests: [(&str, fn()); 8] = [
		(
			"runs_a_plugin_in_a_helper_with_the_hosts_options",
			runs_a_plugin_in_a_helper_with_the_hosts_options,
		),
		(
			"a_plugin_stopped_in_a_helper_is_stopped_for_the_app",
			a_plugin_stopped_in_a_helper_is_stopped_for_the_app,
		),
		(
			"a_helper_loads_only_what_its_hosts_key_sealed",
			a_helper_loads_only_what_its_hosts_key_sealed,
		),
		(
			"a_helper_that_does_not_answer_in_time_is_ended",
			a_helper_that_does_not_answer_in_time_is_ended,
		),
		(
			"a_helper_that_ends_without_an_answer_or_with_another_fails",
			a_helper_that_ends_without_an_answer_or_with_another_fails,
		),
		(
			"a_helper_that_refuses_before_reading_its_request_is_heard",
			a_helper_that_refuses_before_reading_its_request_is_heard,
		),
		(
			"a_helper_whose_output_another_process_holds_open_fails_at_once",
			a_helper_whose_output_another_process_holds_open_fails_at_once,
		),
		(
			"a_program_that_is_no_helper_fails",
			a_program_that_is_no_helper_fails,
		),
	];
	if cfg!(target_os = "ios") {
		// As the harness says it, which scripts/test-on-device.py reads.
		println!(
			"test result: ok. 0 passed; 0 failed; {} ignored, as an iOS app may not start a process",
			tests.len()
		);
		return;
	}
	// As the harness does, for `cargo nextest` and scripts/test-on-device.py, which list the
	// tests and run each in a process of its own.
	let args: Vec<String> = env::args().skip(1).collect();
	if args.iter().any(|arg| arg == "--list") {
		if !args.iter().any(|arg| arg == "--ignored") {
			for (name, _) in tests {
				println!("helper::{name}: test");
			}
		}
		return;
	}
	let exact = args.iter().any(|arg| arg == "--exact");
	let mut passed = 0;
	for (name, test) in tests {
		let name = format!("helper::{name}");
		if exact && !args.contains(&name) {
			continue;
		}
		println!("test {name} ...");
		test();
		passed += 1;
	}
	println!("test result: ok. {passed} passed; 0 failed; 0 ignored");
}
