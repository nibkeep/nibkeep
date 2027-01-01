//! The crate's integration tests, one binary of them: each file is a module.

#![allow(clippy::disallowed_methods, clippy::disallowed_macros)] // Tests may.

mod background;
mod backups;
mod calls;
mod copies;
mod devices;
mod fetching;
mod joining;
mod library;
mod recovery;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use keyring_core::CredentialStore;
use nibkeep_app::App;
use serde_json::{Value as Json, json};

/// The app of the tests: it reads no secrets.
static APP: App = App {
	name: "Example",
	keystore: mock,
	secrets: None,
	thumbnailer: None,
	let_go,
};

/// Set, the tests' app locks the library the next time it lets go of it.
static LOCK_AS_IT_LETS_GO: AtomicBool = AtomicBool::new(false);

/// What the tests' app does as it lets go of the library: it locks it, once, if a test
/// asked, as the person may lock it at any moment, here at a moment the test knows.
fn let_go() {
	if LOCK_AS_IT_LETS_GO.swap(false, Ordering::SeqCst) {
		nibkeep_app::held::lock();
	}
}

/// Has the tests' app lock the library the next time it lets go of it: within a call that
/// makes, joins or brings back a library, once that library is there.
fn lock_as_it_lets_go() {
	LOCK_AS_IT_LETS_GO.store(true, Ordering::SeqCst);
}

/// A keystore in memory, never the computer's.
#[expect(clippy::unnecessary_wraps, reason = "as App::keystore asks")]
fn mock() -> Option<Arc<CredentialStore>> {
	Some(keyring_core::mock::Store::new().expect("a mock store"))
}

/// The library held is the process's, so the tests that use it take turns.
static TURNS: Mutex<()> = Mutex::new(());

/// This test's turn, with the app named, and never the person's syncing from login, nor
/// the computer's firewall: nothing of it keeps the other devices out.
fn turn() -> MutexGuard<'static, ()> {
	let turn = TURNS.lock().unwrap_or_else(PoisonError::into_inner);
	LOCK_AS_IT_LETS_GO.store(false, Ordering::SeqCst);
	nibkeep_app::start(&APP);
	nibkeep_app::at_login::set_place(&mut json!({}));
	nibkeep_app::firewall::fake(Some(Vec::new()));
	turn
}

/// Has the firewall keep the other devices out, as Windows' would tell it, in the checks
/// started from now on: what the app is answered of it.
fn kept_out() -> Json {
	use nibkeep_node::at_login::FirewallBlock;
	nibkeep_app::firewall::fake(Some(vec![
		FirewallBlock::PublicNetwork("Home".to_owned()),
		FirewallBlock::DomainNetwork("Office".to_owned()),
		FirewallBlock::Program(PathBuf::from(r"C:\Apps\Example\nibsync.exe")),
	]));
	json!([
		{"kind": "public_network", "name": "Home"},
		{"kind": "domain_network", "name": "Office"},
		{"kind": "program", "path": r"C:\Apps\Example\nibsync.exe"},
	])
}

/// A folder of the test's own, empty.
fn folder(name: &str) -> PathBuf {
	nibkeep_testkit::empty_directory(std::env::temp_dir().join("nibkeep-app"), name)
}

/// Makes a library in a folder of its own, and holds it unlocked: the folder.
fn made(name: &str) -> String {
	let folder = folder(name).to_str().expect("UTF-8").to_owned();
	let made = ask(&json!({
		"op": "create_library", "folder": folder, "user": "Alex", "device": "laptop",
		"passphrase": "correct horse",
	}));
	assert_eq!(made, json!({}), "made");
	folder
}

/// Answers a request as an app's C function does, through JSON in bytes.
fn ask(request: &Json) -> Json {
	let text = nibkeep_app::call(request.to_string().as_bytes(), |request| {
		nibkeep_app::answer(&APP, request, dispatch)
	});
	let answer = serde_json::from_slice(text.as_bytes()).expect("JSON");
	nibkeep_app::free(text);
	answer
}

/// The operations of the tests' app: those that every app answers alike, and of its own,
/// one that answers that it is its own, and one that panics.
fn dispatch(op: &str, request: &mut Json) -> Result<Json, nibkeep_app::Failure> {
	nibkeep_app::operations::answer(op, request).unwrap_or_else(|| match op {
		"status" => Ok(json!({"own": true})),
		"panic" => panic!("as asked"),
		_ => Err(nibkeep_app::Failure::Request(format!(
			"there is no operation {op}"
		))),
	})
}
