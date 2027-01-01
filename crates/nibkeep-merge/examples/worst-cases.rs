//! The time and peak memory of the costliest merges and diffs that the crate's limits allow,
//! for choosing those limits on a slow device.
//!
//!     worst-cases                 every case at 256 KiB, 1 MiB and 4 MiB a text, each in a
//!                                 process of its own, one line each
//!     worst-cases CASE BYTES      one case, with texts of about BYTES each
//!
//! Each line gives the case, the bytes of one text, the milliseconds the merge or diff took,
//! the memory it added at its peak, and what it gave: clashes and their bytes, or hunks. Peak
//! memory is read from Linux's `/proc`, so it is known on Linux and Android alone.
//!
//! On an Android phone, built with the NDK's linker for `aarch64-linux-android`, pushed to
//! `/data/local/tmp` and started with `taskset f0` or `taskset 0f`, it measures the phone's
//! fast or its slow cores.

#![allow(clippy::disallowed_methods, clippy::disallowed_macros)] // Tests may.

use std::fmt::Write as _;
use std::process::Command;
use std::time::Instant;

use nibkeep_merge::{Side, diff, lines, merge};

/// The cases: the texts that cost a merge or a diff the most for their size.
const CASES: &[(&str, &str)] = &[
	(
		"newlines",
		"empty lines, a few changed on each side: the most lines a byte",
	),
	(
		"words-dense",
		"one line of one-letter words, a few changed on each side: the most words a byte",
	),
	(
		"words-scattered",
		"one line, a word in fifty changed on each side apart: merged by words",
	),
	(
		"lines-scattered",
		"a line in fifty changed on each side apart: merged by lines",
	),
	(
		"lines-disjoint",
		"every line rewritten on one side: no line in common, the search's every round",
	),
	(
		"words-disjoint",
		"one line, every word rewritten on one side",
	),
	(
		"lines-random",
		"lines of four kinds, a line in ten edited at random on each side",
	),
	(
		"words-random",
		"one line of words of four kinds, a word in ten edited at random on each side",
	),
	(
		"diff-lines-disjoint",
		"a diff of lines with no line in common",
	),
];

/// The sizes of a text that a run of every case measures.
const SIZES: &[usize] = &[256 << 10, 1 << 20, 4 << 20];

fn main() {
	let arguments: Vec<String> = std::env::args().skip(1).collect();
	match arguments.as_slice() {
		[] => every_case(),
		[case, bytes] => {
			let bytes = bytes.parse().expect("BYTES is a number");
			println!("{}", measure(case, bytes));
		}
		_ => panic!("usage: worst-cases [CASE BYTES]"),
	}
}

/// Runs every case at every size, each in a process of its own, so that each peak of memory
/// is its own.
fn every_case() {
	let program = std::env::current_exe().expect("the program's path");
	for (case, about) in CASES {
		println!("# {case}: {about}");
		for bytes in SIZES {
			let output = Command::new(&program)
				.arg(case)
				.arg(bytes.to_string())
				.output()
				.expect("the program runs");
			print!("{}", String::from_utf8_lossy(&output.stdout));
			if !output.status.success() {
				println!("{case} {bytes} failed: {}", output.status);
			}
		}
	}
}

/// Makes the texts of `case`, of about `bytes` each, merges or diffs them, and says what it
/// cost.
fn measure(case: &str, bytes: usize) -> String {
	let (base, ours, theirs) = texts(case, bytes);
	let before = memory("VmRSS:");
	let start = Instant::now();
	let gave = if case.starts_with("diff-") {
		let hunks = diff(&lines(&base), &lines(&ours));
		format!("{} hunks", hunks.len())
	} else {
		let merged = merge(&base, &ours, &theirs);
		let clashed: usize = merged.clashes().map(|clash| clash.ours.len()).sum();
		let marked = merged.taking(Side::Ours).len();
		format!(
			"{} clashes of {clashed} bytes in {marked}",
			merged.clashes().count()
		)
	};
	let took = start.elapsed();
	let added = match (before, memory("VmHWM:")) {
		(Some(before), Some(peak)) => format!("{} MiB", peak.saturating_sub(before) / 1024),
		_ => "unknown".to_owned(),
	};
	format!(
		"{case} {bytes} bytes: {:.1} ms, {added} at the peak, {gave}",
		took.as_secs_f64() * 1000.0
	)
}

/// A line of Linux's `/proc/self/status`, in KiB.
fn memory(key: &str) -> Option<usize> {
	let status = std::fs::read_to_string("/proc/self/status").ok()?;
	let line = status.lines().find(|line| line.starts_with(key))?;
	line.split_whitespace().nth(1)?.parse().ok()
}

/// The base and the two sides of `case`, of about `bytes` each.
fn texts(case: &str, bytes: usize) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
	let numbered = |count: usize, make: &dyn Fn(usize) -> String| -> Vec<String> {
		(0..count).map(make).collect()
	};
	let changed = |tokens: &[String], every: usize, at: usize, make: &dyn Fn(usize) -> String| {
		tokens
			.iter()
			.enumerate()
			.map(|(i, token)| {
				if i % every == at {
					make(i)
				} else {
					token.clone()
				}
			})
			.collect::<String>()
			.into_bytes()
	};
	match case {
		"newlines" | "words-dense" => {
			let (unit, ours, theirs): (&[u8], u8, u8) = if case == "newlines" {
				(b"\n", b'o', b't')
			} else {
				(b"a ", b'o', b't')
			};
			let base = unit.repeat(bytes / unit.len());
			let (mut mine, mut other) = (base.clone(), base.clone());
			for i in (0..base.len()).step_by(1000) {
				mine[i] = ours;
				if let Some(byte) = other.get_mut(i + 500) {
					*byte = theirs;
				}
			}
			(base, mine, other)
		}
		"words-scattered" | "lines-scattered" => {
			let (count, make): (usize, &dyn Fn(usize) -> String) = if case == "words-scattered" {
				(bytes / 8, &|i| format!("w{i} "))
			} else {
				(bytes / 32, &|i| {
					format!("line {i} of the text, with words\n")
				})
			};
			let end = if case == "words-scattered" { " " } else { "\n" };
			let base = numbered(count, make);
			let ours = changed(&base, 50, 0, &|i| format!("OURS{i}{end}"));
			let theirs = changed(&base, 50, 25, &|i| format!("THEIRS{i}{end}"));
			(base.concat().into_bytes(), ours, theirs)
		}
		"lines-disjoint" | "words-disjoint" | "diff-lines-disjoint" => {
			let end = if case == "words-disjoint" { " " } else { "\n" };
			let count = bytes / 7;
			let base = numbered_tokens(count, "b", end);
			let ours = numbered_tokens(count, "o", end);
			let theirs = format!("{base}end{end}");
			(base.into_bytes(), ours.into_bytes(), theirs.into_bytes())
		}
		"lines-random" | "words-random" => {
			let end = if case == "words-random" { " " } else { "\n" };
			let mut random = Random(1);
			let base: Vec<String> = (0..bytes / 3)
				.map(|_| format!("x{}{end}", random.below(4)))
				.collect();
			let ours = edited(&base, 2, end);
			let theirs = edited(&base, 3, end);
			(base.concat().into_bytes(), ours, theirs)
		}
		_ => panic!(
			"no case {case}; the cases are {:?}",
			CASES.iter().map(|(case, _)| case).collect::<Vec<_>>()
		),
	}
}

/// `count` tokens, each `prefix`, its number and `end`.
fn numbered_tokens(count: usize, prefix: &str, end: &str) -> String {
	let mut text = String::new();
	for i in 0..count {
		write!(text, "{prefix}{i}{end}").expect("a string takes it");
	}
	text
}

/// `tokens` with one in ten replaced, deleted or followed by another, at random.
fn edited(tokens: &[String], seed: u64, end: &str) -> Vec<u8> {
	let mut random = Random(seed);
	let mut text = String::new();
	for token in tokens {
		if random.below(10) > 0 {
			text.push_str(token);
			continue;
		}
		match random.below(3) {
			0 => write!(text, "x{}{end}", random.below(4)).expect("a string takes it"),
			1 => {}
			_ => {
				text.push_str(token);
				write!(text, "x{}{end}", random.below(4)).expect("a string takes it");
			}
		}
	}
	text.into_bytes()
}

/// `SplitMix64`, so that every device measures the same texts.
struct Random(u64);

impl Random {
	fn below(&mut self, bound: u64) -> u64 {
		self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
		let mut z = self.0;
		z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
		z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
		(z ^ (z >> 31)) % bound
	}
}
