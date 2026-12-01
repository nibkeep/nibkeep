//! What a plugin has of WASI, written by the host itself: reading the clocks, random numbers,
//! an empty environment, and no folders, which a plugin's standard library reaches for, as
//! wasi-libc asks for the folders it may open files in before it opens one. Everything else
//! of WASI is a trap ([`crate::Host::prepare`]): the rest of the file system, sockets, the
//! standard streams, exiting, and waiting on a clock, whose wait no deadline would cut
//! short.
//!
//! Each interface is defined under the very name the plugin imports, version and all, so
//! that a plugin built for any release of WASI 0.2 has it: Wasmtime's linker would match
//! another release of 0.2, but the traps of [`crate::Host::prepare`], made under the exact
//! name, would hide it.

use std::sync::OnceLock;
use std::time::{Instant, SystemTime};

use wasmtime::StoreContextMut;
use wasmtime::component::{ComponentType, Linker, LinkerInstance, Lower, Resource};

use crate::{OverCeiling, State};

/// A time of day as WASI's wall clock gives it, since 1970 in UTC.
#[derive(ComponentType, Lower, Clone, Copy)]
#[component(record)]
struct Datetime {
	seconds: u64,
	nanoseconds: u32,
}

/// When the host's monotonic clock started: its readings count from there.
fn started() -> Instant {
	static STARTED: OnceLock<Instant> = OnceLock::new();
	*STARTED.get_or_init(Instant::now)
}

/// `len` random bytes, from the system's source, if the plugin may hold that many.
fn random_bytes<T>(store: &StoreContextMut<'_, State<T>>, len: u64) -> wasmtime::Result<Vec<u8>> {
	let len = usize::try_from(len).unwrap_or(usize::MAX);
	// The bytes go into the plugin's memory, so more than its ceiling could never fit; and
	// the host would make them before the ceiling saw them.
	if len > store.data().ceiling.memory {
		return Err(wasmtime::Error::new(OverCeiling));
	}
	let mut bytes = vec![0; len];
	getrandom::fill(&mut bytes)?;
	Ok(bytes)
}

/// A random number, from the system's source.
fn random_u64() -> wasmtime::Result<u64> {
	let mut bytes = [0; 8];
	getrandom::fill(&mut bytes)?;
	Ok(u64::from_le_bytes(bytes))
}

/// Defines in `linker`, under `import`, the interface of WASI 0.2 that it names, if a plugin
/// has that one; does nothing for any other name, such as one of another version of WASI,
/// whose functions may have other types: those become traps.
pub(crate) fn define<T: 'static>(
	linker: &mut Linker<State<T>>,
	import: &str,
) -> wasmtime::Result<()> {
	let Some((interface, version)) = import.split_once('@') else {
		return Ok(());
	};
	if !version.starts_with("0.2.") {
		return Ok(());
	}
	let add: fn(&mut LinkerInstance<'_, State<T>>) -> wasmtime::Result<()> = match interface {
		"wasi:clocks/wall-clock" => wall_clock,
		"wasi:clocks/monotonic-clock" => monotonic_clock,
		"wasi:random/random" => random,
		"wasi:random/insecure" => insecure,
		"wasi:random/insecure-seed" => insecure_seed,
		"wasi:cli/environment" => environment,
		"wasi:filesystem/preopens" => preopens,
		_ => return Ok(()),
	};
	add(&mut linker.instance(import)?)
}

/// The time of day.
fn wall_clock<T: 'static>(instance: &mut LinkerInstance<'_, State<T>>) -> wasmtime::Result<()> {
	instance.func_wrap("now", |_, (): ()| {
		let since = SystemTime::now()
			.duration_since(SystemTime::UNIX_EPOCH)
			.unwrap_or_default();
		Ok((Datetime {
			seconds: since.as_secs(),
			nanoseconds: since.subsec_nanos(),
		},))
	})?;
	instance.func_wrap("resolution", |_, (): ()| {
		Ok((Datetime {
			seconds: 0,
			nanoseconds: 1,
		},))
	})
}

/// Nanoseconds since some moment, to measure time with, without waiting on it.
fn monotonic_clock<T: 'static>(
	instance: &mut LinkerInstance<'_, State<T>>,
) -> wasmtime::Result<()> {
	instance.func_wrap("now", |_, (): ()| {
		let nanoseconds = started().elapsed().as_nanos();
		Ok((u64::try_from(nanoseconds).unwrap_or(u64::MAX),))
	})?;
	instance.func_wrap("resolution", |_, (): ()| Ok((1u64,)))
}

/// Random numbers, from the system's source.
fn random<T: 'static>(instance: &mut LinkerInstance<'_, State<T>>) -> wasmtime::Result<()> {
	instance.func_wrap("get-random-bytes", |store, (len,): (u64,)| {
		Ok((random_bytes(&store, len)?,))
	})?;
	instance.func_wrap("get-random-u64", |_, (): ()| Ok((random_u64()?,)))
}

/// What WASI calls insecure random numbers, from the same source: a plugin needs no faster.
fn insecure<T: 'static>(instance: &mut LinkerInstance<'_, State<T>>) -> wasmtime::Result<()> {
	instance.func_wrap("get-insecure-random-bytes", |store, (len,): (u64,)| {
		Ok((random_bytes(&store, len)?,))
	})?;
	instance.func_wrap("get-insecure-random-u64", |_, (): ()| Ok((random_u64()?,)))
}

/// The seed of a hash table's keys, from the same source.
fn insecure_seed<T: 'static>(instance: &mut LinkerInstance<'_, State<T>>) -> wasmtime::Result<()> {
	instance.func_wrap("insecure-seed", |_, (): ()| {
		Ok(((random_u64()?, random_u64()?),))
	})
}

/// No variables, no arguments and no folder.
fn environment<T: 'static>(instance: &mut LinkerInstance<'_, State<T>>) -> wasmtime::Result<()> {
	instance.func_wrap("get-environment", |_, (): ()| {
		Ok((Vec::<(String, String)>::new(),))
	})?;
	instance.func_wrap("get-arguments", |_, (): ()| Ok((Vec::<String>::new(),)))?;
	instance.func_wrap("initial-cwd", |_, (): ()| Ok((None::<String>,)))
}

/// No folders, so a plugin opens no file. A folder would be a resource of WASI's file system,
/// whose type the traps of [`crate::Host::prepare`] define as the host's `()`.
fn preopens<T: 'static>(instance: &mut LinkerInstance<'_, State<T>>) -> wasmtime::Result<()> {
	instance.func_wrap("get-directories", |_, (): ()| {
		Ok((Vec::<(Resource<()>, String)>::new(),))
	})
}
