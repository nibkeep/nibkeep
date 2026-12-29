//! The operator's commands that copy and move mailboxes: a backup of them all while the
//! relay runs, the export of one to another relay and its import there, and the delete of
//! one ([technical design](https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#109-mailboxes)).

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use nibkeep_base::MailboxId;
use nibkeep_crypto::Ed25519SigningKey;
use nibkeep_relay::bucket::BucketError;
use nibkeep_relay::mailbox::{
	DATABASE, MailboxError, MailboxStore, Settings, TransferError, endpoint_secret,
};
use nibkeep_sync::mailbox::z_base_32;

use crate::bucket::BucketOptions;
use crate::line;
use crate::mailboxes::{Fault, size_text};

/// What the operator asks to copy, move or delete.
#[derive(Debug, Clone, clap::Subcommand)]
pub(crate) enum MoveCommand {
	/// Copies the mailboxes to a folder, new or empty, while the relay runs: their database
	/// as it is at one moment, the endpoint's key, and the blobs' files. Whole blobs in the
	/// bucket stay there, and the copy names them. A relay started on the copy, with the same
	/// name and bucket, is the relay as it was, on this server or another.
	Backup {
		/// The folder of the copy, which holds the endpoint's key: keep it from others.
		folder: PathBuf,
	},
	/// Copies one mailbox to a folder, new or empty, for another relay to import: its rows and
	/// its blobs, from the folder or the bucket. This relay keeps it until you delete it, once
	/// its owner devices moved.
	Export {
		/// The mailbox, by its ID, as `nibrelay mailbox list` gives it.
		mailbox: MailboxId,
		/// The folder of the export.
		folder: PathBuf,
	},
	/// Takes a mailbox that another relay exported, and writes the command with which an
	/// owner device moves it to this relay.
	Import {
		/// The folder of the export.
		folder: PathBuf,
		/// The host and port at which devices reach the mailboxes, if not --host at
		/// --mailbox-port.
		#[arg(long, value_name = "HOST:PORT")]
		at: Option<String>,
	},
	/// Deletes a mailbox at once, with all it holds, and its objects in the bucket: no token
	/// opens it again.
	Delete {
		/// The mailbox, by its ID.
		mailbox: MailboxId,
	},
}

/// Runs the operator's `command` on the mailboxes in `folder`, whose endpoint devices reach
/// at `host` and `port`, with their bucket if one is named.
pub(crate) fn run(
	command: MoveCommand,
	folder: &Path,
	host: Option<&str>,
	port: u16,
	bucket: &BucketOptions,
) -> Result<(), Fault> {
	if !folder.join(DATABASE).is_file() {
		return Err(Fault::Settings(format!(
			"{} holds no mailboxes: start the relay with --mailboxes {0} first",
			folder.display()
		)));
	}
	// Before anything is copied: the import's command needs the relay's name.
	let at = match &command {
		MoveCommand::Import { at, .. } => {
			let at = at
				.clone()
				.or_else(|| host.map(|host| format!("{host}:{port}")));
			let Some(at) = at.filter(|at| !at.is_empty()) else {
				return Err(Fault::Settings(
					"the move needs the relay's name: --host NAME, or --at HOST:PORT".to_owned(),
				));
			};
			at
		}
		_ => String::new(),
	};
	let store = MailboxStore::open(folder, Settings::default())
		.map_err(|error| Fault::Failed(error.to_string()))?;
	if let Some(bucket) = bucket.open().map_err(Fault::Settings)? {
		let place = bucket.place().to_string();
		store
			.use_bucket(bucket)
			.map_err(|error| Fault::Failed(error.to_string()))?;
		if !crate::bucket::holds_its_objects(&store).map_err(Fault::Failed)? {
			return Err(Fault::Settings(crate::bucket::wrong_bucket(&place)));
		}
	}
	match command {
		MoveCommand::Backup { folder: copy } => backup(&store, &copy),
		MoveCommand::Export {
			mailbox,
			folder: export,
		} => {
			let exported = store.export(mailbox, &export).map_err(fault)?;
			let mut text = format!(
				"Exported the mailbox {mailbox} to {}: {} logs, and {} blobs of {}. Import it on the other relay with `nibrelay mailbox import`. This relay keeps it until you delete it with `nibrelay mailbox delete {mailbox}`, once an owner device moved it.",
				export.display(),
				exported.logs,
				exported.blobs,
				size_text(exported.bytes)
			);
			if exported.lost > 0 {
				let _ = write!(
					text,
					" {} blobs whose bytes went or were lost are left out: the mailbox asks its devices for them again.",
					exported.lost
				);
			}
			line(&text);
			Ok(())
		}
		MoveCommand::Import { folder: export, .. } => {
			let imported = store.import(&export).map_err(fault)?;
			let secret = endpoint_secret(folder).map_err(|error| {
				Fault::Failed(format!(
					"cannot read the mailboxes' key in {}: {error}",
					folder.display()
				))
			})?;
			let endpoint = Ed25519SigningKey::from_bytes(&secret).verifying_key();
			println!(
				"nib mailbox move {} --to {}@{at}",
				imported.mailbox,
				z_base_32(endpoint.as_bytes())
			);
			let mut text = format!(
				"Imported the mailbox {}: {} logs, and {} blobs of {}. An owner device moves it here with the command above; the other relay keeps it until its operator deletes it.",
				imported.mailbox,
				imported.logs,
				imported.blobs,
				size_text(imported.bytes)
			);
			if imported.dropped > 0 {
				let _ = write!(
					text,
					" {} blobs whose bytes the export lacked or held wrong are left out: the mailbox asks its devices for them again.",
					imported.dropped
				);
			}
			let issuer = store
				.plan_issuer(imported.mailbox, endpoint.as_bytes())
				.map_err(|error| Fault::Failed(error.to_string()))?;
			if let Some((issuer, false)) = issuer {
				let _ = write!(
					text,
					" Its plan is of tokens of {}, which this relay does not take: if a service signs them, list that key with `nibrelay mailbox issuer add`, so that the tokens that it signs for this relay renew the plan, or else set the plan with `nibrelay mailbox plan`.",
					z_base_32(&issuer)
				);
			}
			line(&text);
			Ok(())
		}
		MoveCommand::Delete { mailbox } => delete(&store, mailbox),
	}
}

/// Copies the mailboxes to `copy`.
fn backup(store: &MailboxStore, copy: &Path) -> Result<(), Fault> {
	let backup = store.backup(copy).map_err(fault)?;
	let mut text = format!(
		"Copied the mailboxes to {}: their database, the endpoint's key, and {} files of blobs, of {}.",
		copy.display(),
		backup.files,
		size_text(backup.bytes)
	);
	if backup.in_bucket > 0 {
		let _ = write!(
			text,
			" The bucket keeps {} whole blobs, which the copy names: a relay started on it needs that bucket, and must not run beside this one.",
			backup.in_bucket
		);
	}
	if backup.went > 0 {
		let _ = write!(
			text,
			" {} blobs went while it copied: the copy asks their devices for them again.",
			backup.went
		);
	}
	line(&text);
	Ok(())
}

/// Deletes a mailbox at once, and its objects in the bucket if the relay was given it.
fn delete(store: &MailboxStore, mailbox: MailboxId) -> Result<(), Fault> {
	let failed = |error: MailboxError| Fault::Failed(error.to_string());
	if !store.delete_mailbox(mailbox).map_err(failed)? {
		return Err(Fault::Settings(format!(
			"this relay keeps no mailbox {mailbox}"
		)));
	}
	let mut text = format!("Deleted the mailbox {mailbox} and all it held.");
	if store.bucket().is_some() {
		let deleted = store.delete_from_bucket(&|| false).map_err(failed)?;
		if deleted.left > 0 {
			let _ = write!(
				text,
				" {} objects of the bucket are left to delete, which the relay deletes once the bucket answers.",
				deleted.left
			);
		}
	} else {
		let objects = store.objects().map_err(failed)?;
		if objects.to_delete > 0 {
			let _ = write!(
				text,
				" {} objects of the bucket are left to delete, which the relay deletes as it runs with the bucket.",
				objects.to_delete
			);
		}
	}
	line(&text);
	Ok(())
}

/// What a person tells from a failed backup, export or import.
fn fault(error: TransferError) -> Fault {
	match error {
		TransferError::Store(MailboxError::Bucket(BucketError::NotGiven)) => Fault::Settings(
			"the mailbox keeps whole blobs in a bucket: give it with --bucket URL and --bucket-keys FILE"
				.to_owned(),
		),
		TransferError::Store(error) => Fault::Failed(error.to_string()),
		error => Fault::Settings(error.to_string()),
	}
}
