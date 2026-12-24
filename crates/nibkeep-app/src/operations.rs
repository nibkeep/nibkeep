//! The operations that every app's interface sends alike, which [`answer`] answers: they are
//! the protocol of every app's interface, by which an interface that every app shows alike
//! talks to whichever app's core. The core asks [`answer`] first, and answers itself every
//! operation it returns `None` for, as its own: no app names an operation of its own as
//! one of these.
//!
//! What an app does besides, as an operation comes, it does before it asks [`answer`]: as a
//! library opens, forgetting what it read of the one before, or as the library locks,
//! clearing a clipboard that it wrote to. An app that answers one of these otherwise
//! answers it before it asks.
//!
//! ```
//! use nibkeep_app::{Failure, operations};
//! use serde_json::{Value as Json, json};
//!
//! /// Forgets the space shown, and what the app read of the library.
//! fn forget() {}
//!
//! fn dispatch(op: &str, request: &mut Json) -> Result<Json, Failure> {
//!     // Another library opens with these.
//!     if matches!(op, "unlock" | "join" | "create_and_join" | "finish_recovery") {
//!         forget();
//!     }
//!     if let Some(answered) = operations::answer(op, request) {
//!         return answered;
//!     }
//!     match op {
//!         "status" => Ok(json!({})),
//!         _ => Err(Failure::Request(format!("there is no operation {op}"))),
//!     }
//! }
//!
//! assert_eq!(dispatch("status", &mut json!({})).ok(), Some(json!({})));
//! ```
//!
//! # Without a library unlocked
//!
//! Setting a library up ([`setup`]):
//!
//! - `library_at`: whether the request's `folder` holds a library, and how its keys are
//!   protected ([`setup::library_at`]);
//! - `remove_unfinished`, `allow_fat` and `drive_checked`: of the library in `folder`, one
//!   that was never finished goes, one on a drive formatted FAT is allowed, and one whose
//!   drive was pulled out is checked ([`setup::remove_unfinished`], [`setup::allow_fat`],
//!   [`setup::drive_checked`]);
//! - `declare_phone`: the `folder` is the app's own on a phone ([`setup::declare_phone`]);
//! - `create_library`: makes a library, and holds it unlocked ([`setup::create`]);
//! - `unlock`: unlocks one, and holds it ([`setup::unlock`]);
//! - `join`: joins one from another device, by the code that it shows ([`setup::join`]);
//! - `from_copy`: makes this device from a copy of one ([`setup::from_copy`]);
//! - `create_and_join`: makes a library, and joins a space that someone shares
//!   ([`joining::create_and_join`]);
//! - `start_recovery`, `finish_recovery`, `stop_recovery` and `forget_recovery_code`: bringing
//!   a library back with a recovery code, and forgetting the code shown last
//!   ([`recovery::answer`]);
//! - `at_login`, `at_login_on`, `at_login_off`, `at_login_started` and `at_login_place`:
//!   syncing from login ([`at_login::answer`]);
//! - `background_sync`, `stop_background_sync`, `background_sync_state`,
//!   `background_sync_on` and `background_sync_off`: syncing in the background, as a
//!   phone's system starts it, which opens the library by the keystore itself
//!   ([`background::answer`]);
//! - `lock`: locks the library at once ([`held::lock`]); answers `{}`.
//!
//! # With the library unlocked, which they open themselves, or never
//!
//! - `serve`, `stop_serving` and `serving`: syncing with the person's other devices from now
//!   on, and how it goes ([`syncing::serve`], [`syncing::stop_serving`],
//!   [`syncing::serving`]); `stop_serving` answers `{}`;
//! - `sync`: syncing now ([`syncing::sync`]);
//! - `add_device`, `pairing` and `stop_adding`: adding a device, by a code that this one
//!   shows ([`pairing::add_device`], [`pairing::pairing`], [`pairing::stop_adding`]);
//!   `stop_adding` answers `{}`;
//! - `keep_key_in_keystore`: puts the library's key in the keystore, once its passphrase,
//!   typed again, opens it ([`background::keep_key_in_keystore`]);
//! - `join_space`: joins a space that someone shares ([`joining::join_space`]);
//! - `join_mailboxes`: takes this device's place at the person's mailboxes with a recovery
//!   code ([`recovery::join_mailboxes`]);
//! - `fetch_file`: fetches a file that other devices hold ([`fetching::fetch_file`]);
//! - `clear_opened`: removes the copies opened before ([`fetching::clear_opened`]);
//! - `add_backup` and `update_backup`: makes a backup and updates it, or updates one, with
//!   a library of their own ([`backups::add_backup`], [`backups::update_backup`]).
//!
//! # On the library, opened for them
//!
//! - `spaces_here`, `take_space`, `allow_space`, `drop_space` and `take_new_spaces`: the
//!   spaces on this device ([`holding`]);
//! - `create_space`: makes a space ([`spaces::create`]);
//! - `recovery_codes`, `new_recovery_code`, `confirm_recovery_code`, `check_recovery_code`
//!   and `revoke_recovery_code`: recovery codes ([`recovery`]);
//! - `devices` and `mark_device`: the person's devices, and how each is marked
//!   ([`devices::devices`], [`devices::mark_device`]);
//! - `space_copies`, `copied_files`, `file_copies` and `pin_file`: the copies of a space's
//!   files, the files as a table, the copies of one, and pinning files to a device
//!   ([`copies`]);
//! - `backups`, `edit_backup` and `remove_backup`: the person's backups, changing one, and
//!   forgetting one ([`backups`]).
//!
//! A failure answers `{"error": message, "kind": kind}`, as [`Failure::answer`] says, and
//! an operation on the library while it is locked fails with the kind `locked`.

use serde_json::{Value as Json, json};

use crate::held::{self, with_open};
use crate::{
	Failure, at_login, background, backups, copies, devices, fetching, holding, joining, pairing,
	recovery, setup, spaces, syncing, take,
};

/// The operations that the library, opened for them, answers.
const OPEN: [&str; 20] = [
	"spaces_here",
	"take_space",
	"allow_space",
	"drop_space",
	"take_new_spaces",
	"create_space",
	"recovery_codes",
	"new_recovery_code",
	"confirm_recovery_code",
	"check_recovery_code",
	"revoke_recovery_code",
	"devices",
	"mark_device",
	"space_copies",
	"copied_files",
	"file_copies",
	"pin_file",
	"backups",
	"edit_backup",
	"remove_backup",
];

/// Answers the operation `op` of the request, the rest of which is `request`, if it is one
/// that every app answers alike, as the module says; or `None`, for the app to answer it.
pub fn answer(op: &str, request: &mut Json) -> Option<Result<Json, Failure>> {
	Some(match op {
		"library_at" => setup::library_at(&take(request, "folder")),
		"remove_unfinished" => setup::remove_unfinished(&take(request, "folder")),
		"allow_fat" => setup::allow_fat(&take(request, "folder")),
		"drive_checked" => setup::drive_checked(&take(request, "folder")),
		"declare_phone" => Ok(setup::declare_phone(request)),
		"create_library" => setup::create(request),
		"unlock" => setup::unlock(request),
		// With `secrets`, in an app that reads them, the secrets too, protected as it says.
		"join" => setup::join(request),
		"from_copy" => setup::from_copy(request),
		"create_and_join" => joining::create_and_join(request),
		// Bringing a library back with a recovery code, on a thread of its own that holds it
		// while the person answers; and forgetting a code shown, which needs no library.
		op if recovery::CLOSED.contains(&op) => recovery::answer(op, request),
		// Syncing from login, which holds the library only to read which it is.
		op if op.starts_with("at_login") => at_login::answer(op, request),
		// Syncing in the background, which opens the library itself; and the key it needs.
		op if background::OPERATIONS.contains(&op) => background::answer(op, request),
		"lock" => {
			held::lock();
			Ok(json!({}))
		}
		// The other devices: these open the library themselves, or never.
		"serve" => syncing::serve(),
		"stop_serving" => {
			syncing::stop_serving();
			Ok(json!({}))
		}
		"serving" => syncing::serving(),
		"sync" => syncing::sync(request),
		// Adding a device, which waits on a thread of its own.
		"add_device" => pairing::add_device(request),
		"pairing" => Ok(pairing::pairing()),
		"stop_adding" => {
			pairing::stop_adding();
			Ok(json!({}))
		}
		// Joining a space, on a library of its own, so that the window's other calls go on.
		"join_space" => joining::join_space(request),
		// And joining the person's mailboxes.
		"join_mailboxes" => recovery::join_mailboxes(request),
		"fetch_file" => fetching::fetch_file(request),
		"clear_opened" => fetching::clear_opened(request),
		// Updating a backup, with a library of its own, so that the window's other calls go on.
		"add_backup" => backups::add_backup(request),
		"update_backup" => backups::update_backup(request),
		op if OPEN.contains(&op) => with_open(|library| match op {
			// The spaces on this device.
			"spaces_here" => holding::spaces_here(library),
			"take_space" => holding::take(library, request),
			"allow_space" => holding::allow(library, request),
			"drop_space" => holding::drop_space(library, request),
			"take_new_spaces" => holding::take_new_spaces(library, request),
			"create_space" => spaces::create(library, request),
			// Recovery codes, among the devices.
			"recovery_codes" => recovery::codes(library),
			"new_recovery_code" => Ok(recovery::new_code()),
			"confirm_recovery_code" => recovery::confirm(library, request),
			"check_recovery_code" => recovery::check(library, request),
			"revoke_recovery_code" => recovery::revoke(library, &take(request, "id")),
			// The person's devices, and the copies of a space's files on them.
			"devices" => devices::devices(library),
			"mark_device" => devices::mark_device(library, request),
			"space_copies" => copies::space_copies(library, request),
			"copied_files" => copies::copied_files(library, request),
			"file_copies" => copies::file_copies(library, request),
			"pin_file" => copies::pin_file(library, request),
			// The person's backups.
			"backups" => backups::backups(library),
			"edit_backup" => backups::edit_backup(library, request),
			"remove_backup" => backups::remove_backup(library, request),
			op => Err(Failure::Request(format!("there is no operation {op}"))),
		}),
		_ => return None,
	})
}
