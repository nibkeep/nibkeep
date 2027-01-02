//! What the replica records of the releases in each mailbox, as packs of files' versions replaced
//! what it holds ([Sync, section 8](https://github.com/nibkeep/nibkeep/blob/main/docs/spec/sync.md#8-mailboxes)).

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};

use nibkeep_base::{Hash, MailboxId, SpaceId, StatementId};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

use super::{Records, database, millis};
use crate::NodeError;
use crate::library::mailboxes::UsedMailbox;

/// A pack that a mailbox holds as a kept file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PackThere {
	/// The sealed copy that it holds.
	pub(crate) sealed: Hash,
	/// How many versions the file had when the replica last ordered the release of what its
	/// packs replaced; 0 before it did.
	pub(crate) versions: u64,
}

/// A look at what a mailbox keeps of a log, as its relay told it
/// ([`crate::mailboxes::counted`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Looked {
	/// When it was.
	pub(crate) at: u64,
	/// Whether something went to the mailbox since, that the account does not tell of.
	pub(crate) moved: bool,
	/// How many blobs the mailbox kept.
	pub(crate) listed: u64,
}

/// An order that the replica agreed with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Judged {
	/// How far the order's log came then.
	pub(crate) progress: u64,
	/// When that was.
	pub(crate) at: u64,
}

impl Records {
	/// Runs `write` in a transaction, with a row for the mailbox, which whatever else is recorded
	/// of it goes with.
	fn write_of(
		&self,
		(mailbox, at): (MailboxId, u64),
		write: impl FnOnce(&Transaction<'_>) -> rusqlite::Result<()>,
	) -> Result<(), NodeError> {
		let write = || {
			let transaction = Transaction::new_unchecked(
				self.database.connection(),
				TransactionBehavior::Immediate,
			)?;
			transaction.execute(
				"INSERT INTO mailboxes (mailbox, synced) VALUES (?1, ?2)
				 ON CONFLICT (mailbox) DO NOTHING",
				params![mailbox.as_bytes().as_slice(), millis(at)],
			)?;
			write(&transaction)?;
			transaction.commit()
		};
		write().map_err(database)
	}

	/// The last look at what a mailbox keeps of a log, as it is on its relay; `None` if there was
	/// none.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be read.
	pub(crate) fn looked(
		&self,
		mailbox: &UsedMailbox,
		log: SpaceId,
	) -> Result<Option<Looked>, NodeError> {
		let connection = self.database.connection();
		let mut query = connection
			.prepare_cached(
				"SELECT at, moved, listed FROM looked
				WHERE mailbox = ?1 AND relay = ?2 AND log = ?3",
			)
			.map_err(database)?;
		let of = (
			mailbox.mailbox.as_bytes().as_slice(),
			mailbox.relay.as_slice(),
			log.as_bytes().as_slice(),
		);
		query
			.query_row(of, |row| {
				Ok(Looked {
					at: row.get::<_, i64>(0)?.unsigned_abs(),
					moved: row.get(1)?,
					listed: row.get::<_, i64>(2)?.unsigned_abs(),
				})
			})
			.optional()
			.map_err(database)
	}

	/// Records a look at what a mailbox keeps of a log.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be written.
	pub(crate) fn record_look(
		&self,
		mailbox: &UsedMailbox,
		log: SpaceId,
		looked: Looked,
	) -> Result<(), NodeError> {
		self.write_of((mailbox.mailbox, looked.at), |transaction| {
			transaction.execute(
				"INSERT OR REPLACE INTO looked (mailbox, relay, log, at, moved, listed)
				VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
				params![
					mailbox.mailbox.as_bytes().as_slice(),
					mailbox.relay.as_slice(),
					log.as_bytes().as_slice(),
					millis(looked.at),
					looked.moved,
					millis(looked.listed),
				],
			)?;
			Ok(())
		})
	}

	/// Brings up to date, at `at`, since when each of `marked`, the mailboxes that the person
	/// marks as kept away from home, has been so in each log that the replica syncs with it: one
	/// found for the first time since `at`, and one that is not there any more is forgotten.
	/// Returns since when, by the log and the mailbox's prover ([`UsedMailbox::prover`]).
	///
	/// # Errors
	///
	/// Returns an error if the database fails.
	pub(crate) fn mark_mailboxes(
		&self,
		marked: &[UsedMailbox],
		at: u64,
	) -> Result<BTreeMap<(SpaceId, [u8; 32]), u64>, NodeError> {
		let of: BTreeSet<(SpaceId, [u8; 32])> = (marked.iter())
			.flat_map(|used| used.logs.iter().map(|log| (*log, used.prover())))
			.collect();
		let run = || -> rusqlite::Result<BTreeMap<(SpaceId, [u8; 32]), u64>> {
			let transaction = Transaction::new_unchecked(
				self.database.connection(),
				TransactionBehavior::Immediate,
			)?;
			let mut since = BTreeMap::new();
			{
				let mut select = transaction
					.prepare_cached("SELECT log, mailbox, since FROM marked_mailboxes")?;
				let mut rows = select.query([])?;
				while let Some(row) = rows.next()? {
					let of = (SpaceId::from_bytes(row.get(0)?), row.get(1)?);
					since.insert(of, row.get::<_, i64>(2)?.unsigned_abs());
				}
				for gone in since.extract_if(.., |known, _| !of.contains(known)) {
					let (log, mailbox) = gone.0;
					transaction.execute(
						"DELETE FROM marked_mailboxes WHERE log = ?1 AND mailbox = ?2",
						params![log.as_bytes().as_slice(), mailbox.as_slice()],
					)?;
				}
				for new in of {
					if let Entry::Vacant(entry) = since.entry(new) {
						transaction.execute(
							"INSERT INTO marked_mailboxes (log, mailbox, since) VALUES (?1, ?2, ?3)",
							params![new.0.as_bytes().as_slice(), new.1.as_slice(), millis(at)],
						)?;
						entry.insert(at);
					}
				}
			}
			transaction.commit()?;
			Ok(since)
		};
		run().map_err(database)
	}

	/// The packs of `log` that a mailbox holds as kept files, as it took each as the replica
	/// offered it, by the statements that refer to them.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be read.
	pub(crate) fn packs_there(
		&self,
		(mailbox, log): (MailboxId, SpaceId),
	) -> Result<BTreeMap<StatementId, PackThere>, NodeError> {
		let connection = self.database.connection();
		let mut query = connection
			.prepare_cached(
				"SELECT statement, sealed, versions FROM packs_there
				WHERE mailbox = ?1 AND log = ?2",
			)
			.map_err(database)?;
		let rows = query
			.query_map(
				params![mailbox.as_bytes().as_slice(), log.as_bytes().as_slice()],
				|row| {
					Ok((
						row.get::<_, [u8; 16]>(0)?,
						row.get::<_, Vec<u8>>(1)?,
						row.get::<_, i64>(2)?,
					))
				},
			)
			.map_err(database)?;
		let mut there = BTreeMap::new();
		for row in rows {
			let (statement, sealed, versions) = row.map_err(database)?;
			if let Ok(sealed) = Hash::from_multihash(&sealed) {
				let versions = versions.unsigned_abs();
				let pack = PackThere { sealed, versions };
				there.insert(StatementId::from_bytes(statement), pack);
			}
		}
		Ok(there)
	}

	/// Records packs of `log` that a mailbox holds as kept files, as [`Records::packs_there`]
	/// gives them.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be written.
	pub(crate) fn record_packs_there(
		&self,
		(mailbox, log): (MailboxId, SpaceId),
		packs: &BTreeMap<StatementId, PackThere>,
		at: u64,
	) -> Result<(), NodeError> {
		if packs.is_empty() {
			return Ok(());
		}
		self.write_of((mailbox, at), |transaction| {
			let mut insert = transaction.prepare_cached(
				"INSERT OR REPLACE INTO packs_there (mailbox, log, statement, sealed, versions)
				VALUES (?1, ?2, ?3, ?4, ?5)",
			)?;
			for (statement, pack) in packs {
				insert.execute(params![
					mailbox.as_bytes().as_slice(),
					log.as_bytes().as_slice(),
					statement.as_bytes().as_slice(),
					pack.sealed.to_multihash(),
					millis(pack.versions)
				])?;
			}
			Ok(())
		})
	}

	/// Has the replica look anew at every file of `log` for what its packs replaced in a mailbox:
	/// as after a purge, which may take away what needed something else.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be written.
	pub(crate) fn look_again(
		&self,
		(mailbox, log): (MailboxId, SpaceId),
		at: u64,
	) -> Result<(), NodeError> {
		self.write_of((mailbox, at), |transaction| {
			transaction
				.execute(
					"UPDATE packs_there SET versions = 0 WHERE mailbox = ?1 AND log = ?2",
					params![mailbox.as_bytes().as_slice(), log.as_bytes().as_slice()],
				)
				.map(drop)
		})
	}

	/// Until when the replica does not order a mailbox again to release something of `log`, as it
	/// did, or found that another did: the recipe of the change with this hash, or the blob with
	/// this sealed hash. `None` if nothing is recorded of it.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be read.
	pub(crate) fn released_until(
		&self,
		(mailbox, log): (MailboxId, SpaceId),
		named: &Hash,
	) -> Result<Option<u64>, NodeError> {
		(self.database.connection())
			.prepare_cached(
				"SELECT again FROM released WHERE mailbox = ?1 AND log = ?2 AND named = ?3",
			)
			.and_then(|mut query| {
				let named = params![
					mailbox.as_bytes().as_slice(),
					log.as_bytes().as_slice(),
					named.to_multihash()
				];
				query
					.query_row(named, |row| row.get::<_, i64>(0))
					.optional()
			})
			.map(|again| again.map(i64::unsigned_abs))
			.map_err(database)
	}

	/// Records what a mailbox was ordered to release of `log`, and from when on it may be ordered
	/// `again`, as [`Records::released_until`] tells it. A pack among it, the mailbox is to hold no
	/// more.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be written.
	pub(crate) fn record_released(
		&self,
		(mailbox, log): (MailboxId, SpaceId),
		(released, again): (&[Hash], u64),
		at: u64,
	) -> Result<(), NodeError> {
		if released.is_empty() {
			return Ok(());
		}
		self.write_of((mailbox, at), |transaction| {
			let mut insert = transaction.prepare_cached(
				"INSERT OR REPLACE INTO released (mailbox, log, named, again)
				VALUES (?1, ?2, ?3, ?4)",
			)?;
			let mut delete = transaction.prepare_cached(
				"DELETE FROM packs_there WHERE mailbox = ?1 AND log = ?2 AND sealed = ?3",
			)?;
			let (mailbox, log) = (mailbox.as_bytes().as_slice(), log.as_bytes().as_slice());
			for named in released {
				let named = named.to_multihash();
				insert.execute(params![mailbox, log, named, millis(again)])?;
				delete.execute(params![mailbox, log, named])?;
			}
			Ok(())
		})
	}

	/// Whether something that a mailbox was ordered to release of `log` may be ordered again at
	/// `at`.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be read.
	pub(crate) fn may_release_again(
		&self,
		(mailbox, log): (MailboxId, SpaceId),
		at: u64,
	) -> Result<bool, NodeError> {
		(self.database.connection())
			.prepare_cached(
				"SELECT 1 FROM released WHERE mailbox = ?1 AND log = ?2 AND again <= ?3",
			)
			.and_then(|mut query| {
				query.exists(params![
					mailbox.as_bytes().as_slice(),
					log.as_bytes().as_slice(),
					millis(at)
				])
			})
			.map_err(database)
	}

	/// Forgets what may be ordered again at `at`, once the replica looked at it all anew: what is
	/// left of it was not to be released any more.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be written.
	pub(crate) fn forget_released_before(
		&self,
		(mailbox, log): (MailboxId, SpaceId),
		at: u64,
	) -> Result<(), NodeError> {
		if !self.may_release_again((mailbox, log), at)? {
			return Ok(());
		}
		self.write_of((mailbox, at), |transaction| {
			transaction
				.execute(
					"DELETE FROM released WHERE mailbox = ?1 AND log = ?2 AND again <= ?3",
					params![
						mailbox.as_bytes().as_slice(),
						log.as_bytes().as_slice(),
						millis(at)
					],
				)
				.map(drop)
		})
	}

	/// Forgets what an order that the replica cancelled was to release of `log`, so that what
	/// nothing needs of it is ordered anew.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be written.
	pub(crate) fn forget_released(
		&self,
		(mailbox, log): (MailboxId, SpaceId),
		released: &[Hash],
		at: u64,
	) -> Result<(), NodeError> {
		self.write_of((mailbox, at), |transaction| {
			let mut delete = transaction.prepare_cached(
				"DELETE FROM released WHERE mailbox = ?1 AND log = ?2 AND named = ?3",
			)?;
			for named in released {
				delete.execute(params![
					mailbox.as_bytes().as_slice(),
					log.as_bytes().as_slice(),
					named.to_multihash()
				])?;
			}
			Ok(())
		})?;
		self.look_again((mailbox, log), at)
	}

	/// The orders of a mailbox that the replica agreed with, by their numbers.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be read.
	pub(crate) fn judged(&self, mailbox: MailboxId) -> Result<BTreeMap<u64, Judged>, NodeError> {
		let connection = self.database.connection();
		let mut query = connection
			.prepare_cached("SELECT number, progress, at FROM judged WHERE mailbox = ?1")
			.map_err(database)?;
		let rows = query
			.query_map(params![mailbox.as_bytes().as_slice()], |row| {
				let (progress, at) = (row.get::<_, i64>(1)?, row.get::<_, i64>(2)?);
				let judged = Judged {
					progress: progress.unsigned_abs(),
					at: at.unsigned_abs(),
				};
				Ok((row.get::<_, i64>(0)?.unsigned_abs(), judged))
			})
			.map_err(database)?;
		rows.collect::<Result<_, _>>().map_err(database)
	}

	/// Records the orders of a mailbox that the replica agreed with, in place of those that it
	/// recorded before.
	///
	/// # Errors
	///
	/// Returns an error if the database cannot be written.
	pub(crate) fn record_judged(
		&self,
		mailbox: MailboxId,
		judged: &BTreeMap<u64, Judged>,
		at: u64,
	) -> Result<(), NodeError> {
		self.write_of((mailbox, at), |transaction| {
			transaction.execute(
				"DELETE FROM judged WHERE mailbox = ?1",
				params![mailbox.as_bytes().as_slice()],
			)?;
			let mut insert = transaction.prepare_cached(
				"INSERT INTO judged (mailbox, number, progress, at) VALUES (?1, ?2, ?3, ?4)",
			)?;
			for (number, judged) in judged {
				insert.execute(params![
					mailbox.as_bytes().as_slice(),
					millis(*number),
					millis(judged.progress),
					millis(judged.at)
				])?;
			}
			Ok(())
		})
	}
}
