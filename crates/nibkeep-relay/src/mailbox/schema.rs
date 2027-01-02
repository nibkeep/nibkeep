//! The mailboxes' database: its tables, made when it is new, and brought to this version where
//! an earlier relay made them.
//!
//! IDs are kept as bytes: a mailbox's, a space's and a statement's 16, a key's 32, and a
//! change's and a hash's as their CBOR encoding. A log's rows name it by its row in `logs`.

use rusqlite::{Connection, TransactionBehavior};

/// The version of the tables below, in `PRAGMA user_version`.
pub(super) const VERSION: i64 = 7;

/// The oldest version that this relay brings to its own, and whose exports it takes.
pub(super) const OLDEST: i64 = 6;

/// The tables, as one script.
const TABLES: &str = "
-- Each mailbox that a token opened, until an order closes it or the relay destroys it once
-- its plan ended.
CREATE TABLE mailboxes (
	mailbox BLOB PRIMARY KEY,
	-- The plan, as the latest token or the operator set it: the storage limit, NULL for a
	-- mailbox that keeps nothing, whether the relay forwards for the mailbox's replicas, and
	-- when it ends, NULL for never.
	storage INTEGER,
	forwards INTEGER NOT NULL,
	ends INTEGER,
	-- Whether the operator set the end by hand, which no token that a device presents changes.
	set_end INTEGER NOT NULL DEFAULT 0,
	-- Since when the plan keeps nothing, while the mailbox holds what came under the plan
	-- before it.
	stopped INTEGER,
	-- The key that signs the plan's tokens, and the serial of the latest.
	issuer BLOB NOT NULL,
	serial INTEGER NOT NULL,
	-- What it holds, in bytes, but what is in the wait time.
	used INTEGER NOT NULL DEFAULT 0,
	-- The wait time that an owner device set, in days; NULL for the relay's.
	wait INTEGER,
	-- A shorter wait time that an owner device set, which holds from `wait_from` on.
	wait_next INTEGER,
	wait_from INTEGER,
	opener BLOB NOT NULL,
	opened INTEGER NOT NULL,
	next_order INTEGER NOT NULL DEFAULT 1
) WITHOUT ROWID;
CREATE INDEX mailboxes_ends ON mailboxes (ends) WHERE ends IS NOT NULL;
CREATE INDEX mailboxes_stopped ON mailboxes (stopped) WHERE stopped IS NOT NULL;
-- The mailboxes that an order closed, or that the relay destroyed once their plans ended,
-- which no token opens again.
CREATE TABLE closed (mailbox BLOB PRIMARY KEY, at INTEGER NOT NULL) WITHOUT ROWID;
-- The keys whose tokens the relay takes besides those of its own endpoint key, as its
-- operator lists them.
CREATE TABLE issuers (key BLOB PRIMARY KEY, added INTEGER NOT NULL) WITHOUT ROWID;
-- The owner devices, the oldest of the lowest rank. One that another removed is kept until
-- `until`, with the key that removed it and whether it was older than that one; these are
-- NULL while it stands.
CREATE TABLE owners (
	mailbox BLOB,
	key BLOB,
	rank INTEGER NOT NULL,
	until INTEGER,
	by BLOB,
	older INTEGER,
	PRIMARY KEY (mailbox, key)
) WITHOUT ROWID;
CREATE INDEX owners_key ON owners (key);
CREATE TABLE logs (
	id INTEGER PRIMARY KEY,
	mailbox BLOB NOT NULL,
	log BLOB NOT NULL,
	first BLOB NOT NULL,
	UNIQUE (mailbox, log)
);
-- Each log's access list: since when each key is on it, and for one removed from it, until
-- when it is kept and the key that removed it, as `owners` keeps them.
CREATE TABLE listed (
	log INTEGER,
	key BLOB,
	since INTEGER NOT NULL,
	until INTEGER,
	by BLOB,
	PRIMARY KEY (log, key)
) WITHOUT ROWID;
CREATE INDEX listed_key ON listed (key);
-- The key that each listed replica, `by`, added to a log's list.
CREATE TABLE added (log INTEGER, by BLOB, key BLOB NOT NULL, PRIMARY KEY (log, by)) WITHOUT ROWID;
CREATE INDEX added_key ON added (key);

-- The recovery file that a mailbox keeps, the owner device that gave it, and the recovery
-- keys that open it, each with the owner device that gave it first; and the devices that a recovery key made owner devices, for 30 days.
CREATE TABLE recovery (mailbox BLOB PRIMARY KEY, file BLOB NOT NULL, by BLOB NOT NULL) WITHOUT ROWID;
CREATE TABLE recovery_keys (mailbox BLOB, key BLOB, by BLOB NOT NULL, PRIMARY KEY (mailbox, key)) WITHOUT ROWID;
CREATE INDEX recovery_keys_key ON recovery_keys (key);
CREATE TABLE recovery_joins (
	mailbox BLOB,
	key BLOB,
	recovery BLOB NOT NULL,
	at INTEGER NOT NULL,
	PRIMARY KEY (mailbox, key)
) WITHOUT ROWID;

-- Each log's changes, as its header log keeps them.
CREATE TABLE accepted (
	log INTEGER,
	id BLOB,
	header BLOB NOT NULL,
	depth INTEGER NOT NULL,
	millis INTEGER NOT NULL,
	author BLOB NOT NULL,
	-- Whether the header names a recipe.
	names_recipe INTEGER NOT NULL,
	PRIMARY KEY (log, id)
) WITHOUT ROWID;
CREATE TABLE parents (log INTEGER, child BLOB, parent BLOB, PRIMARY KEY (log, child, parent)) WITHOUT ROWID;
CREATE TABLE rejected (log INTEGER, id BLOB, why INTEGER NOT NULL, PRIMARY KEY (log, id)) WITHOUT ROWID;
CREATE TABLE waiting (
	log INTEGER,
	id BLOB,
	header BLOB NOT NULL,
	-- One more than its deepest parent held when it came: so a sync sends it after them.
	depth INTEGER NOT NULL,
	millis INTEGER NOT NULL,
	author BLOB NOT NULL,
	names_recipe INTEGER NOT NULL,
	uploader BLOB NOT NULL,
	since INTEGER NOT NULL,
	PRIMARY KEY (log, id)
) WITHOUT ROWID;
CREATE INDEX waiting_from ON waiting (log, uploader);
CREATE INDEX waiting_since ON waiting (since);
CREATE TABLE waiting_on (log INTEGER, parent BLOB, child BLOB, PRIMARY KEY (log, parent, child)) WITHOUT ROWID;
CREATE INDEX waiting_on_child ON waiting_on (log, child);
CREATE TABLE payloads (log INTEGER, id BLOB, payload BLOB NOT NULL, PRIMARY KEY (log, id)) WITHOUT ROWID;
-- The sealed recipes that the headers name, each beside its change, accepted or waiting, empty
-- once an order released it, so that the mailbox takes it no more; and the replicas that said
-- that they do without one that the mailbox does not hold.
CREATE TABLE recipes (log INTEGER, id BLOB, recipe BLOB NOT NULL, PRIMARY KEY (log, id)) WITHOUT ROWID;
CREATE TABLE does_without (log INTEGER, change BLOB, key BLOB, PRIMARY KEY (log, change, key)) WITHOUT ROWID;

-- The first wrapped key of a change that each replica, `by`, gave.
CREATE TABLE change_keys (log INTEGER, change BLOB, by BLOB, key BLOB NOT NULL, PRIMARY KEY (log, change, by)) WITHOUT ROWID;
CREATE TABLE record_keys (log INTEGER, item BLOB, statement BLOB NOT NULL, key BLOB NOT NULL, PRIMARY KEY (log, item)) WITHOUT ROWID;
CREATE INDEX record_keys_statement ON record_keys (log, statement);
CREATE TABLE blob_keys (log INTEGER, item BLOB, sealed BLOB NOT NULL, key BLOB NOT NULL, PRIMARY KEY (log, item)) WITHOUT ROWID;
CREATE INDEX blob_keys_sealed ON blob_keys (log, sealed);
-- Pages of accounts: the latest of each author's page, its slot.
CREATE TABLE pages (
	log INTEGER,
	id BLOB,
	slot BLOB NOT NULL,
	issued INTEGER NOT NULL,
	item BLOB NOT NULL,
	page BLOB NOT NULL,
	PRIMARY KEY (log, id)
) WITHOUT ROWID;
CREATE UNIQUE INDEX pages_slot ON pages (log, slot);
-- Sealed blobs, whole or parts, whose bytes are files of the folder `blobs`.
CREATE TABLE blobs (
	log INTEGER,
	sealed BLOB,
	size INTEGER NOT NULL,
	kept INTEGER NOT NULL,
	-- When it came whole, or began to come.
	came INTEGER NOT NULL,
	written INTEGER NOT NULL,
	whole INTEGER NOT NULL,
	-- When its file was last written.
	touched INTEGER NOT NULL,
	-- When the relay last read it whole and found its bytes to have its hash; 0 for never.
	checked INTEGER NOT NULL DEFAULT 0,
	PRIMARY KEY (log, sealed)
) WITHOUT ROWID;
CREATE INDEX blobs_came ON blobs (whole, kept, came);
CREATE INDEX blobs_touched ON blobs (whole, touched);
CREATE INDEX blobs_checked ON blobs (checked) WHERE whole = 1 AND kept = 1;
-- The kept files that the relay found damaged or lost in the last 4 weeks, and when.
CREATE TABLE damaged (log INTEGER, sealed BLOB, found INTEGER NOT NULL, PRIMARY KEY (log, sealed)) WITHOUT ROWID;

-- Temporary files that went, by time or for room, which the mailbox asks for no more, and
-- takes again only as a replica offers them.
CREATE TABLE gone (log INTEGER, sealed BLOB, PRIMARY KEY (log, sealed)) WITHOUT ROWID;

-- Destroy orders, open or stopped: stopped while `due` is NULL.
CREATE TABLE orders (
	mailbox BLOB,
	number INTEGER,
	encoded BLOB NOT NULL,
	by BLOB NOT NULL,
	made INTEGER NOT NULL,
	due INTEGER,
	PRIMARY KEY (mailbox, number)
) WITHOUT ROWID;
CREATE INDEX orders_due ON orders (due);
CREATE TABLE objections (mailbox BLOB, number INTEGER, key BLOB, PRIMARY KEY (mailbox, number, key)) WITHOUT ROWID;
-- What orders hide, by the order's number, and what they destroyed, by 0, which the
-- mailbox takes from no replica again: of the whole mailbox (kind 0), a log (1), a change's
-- payload, recipe and keys (2), a statement's record keys (3), a blob and its keys (4), a change
-- (5), or an item (6). `log` is the space's ID, empty for kind 0.
CREATE TABLE hidden (
	mailbox BLOB,
	log BLOB,
	kind INTEGER,
	id BLOB,
	number INTEGER,
	PRIMARY KEY (mailbox, log, kind, id, number)
) WITHOUT ROWID;
CREATE INDEX hidden_order ON hidden (mailbox, number);

-- The guest passes until they expire, presented or not, with the key that asked for each.
CREATE TABLE passes (pass BLOB PRIMARY KEY, mailbox BLOB NOT NULL, by BLOB NOT NULL, until INTEGER NOT NULL, presented INTEGER NOT NULL DEFAULT 0) WITHOUT ROWID;
CREATE INDEX passes_mailbox ON passes (mailbox, until);
-- The endpoints that presented a pass, until when the relay forwards for them.
CREATE TABLE guests (endpoint BLOB PRIMARY KEY, until INTEGER NOT NULL) WITHOUT ROWID;
-- The endpoint that each key last proved by a hello.
CREATE TABLE endpoints (key BLOB PRIMARY KEY, endpoint BLOB NOT NULL, seen INTEGER NOT NULL) WITHOUT ROWID;
CREATE INDEX endpoints_endpoint ON endpoints (endpoint);
-- What each replica uploaded to a mailbox on its last day of uploads, counted by days since
-- 1970 in UTC.
CREATE TABLE uploads (mailbox BLOB, key BLOB, day INTEGER NOT NULL, bytes INTEGER NOT NULL, PRIMARY KEY (mailbox, key)) WITHOUT ROWID;
-- What each mailbox took and gave on each day, by days since 1970 in UTC, for the operator:
-- the bytes that replicas uploaded to it, those that it sent them, and the connections that
-- it answered. Kept for `USAGE_DAYS`, also after the mailbox went.
CREATE TABLE usage (
	mailbox BLOB,
	day INTEGER,
	taken INTEGER NOT NULL DEFAULT 0,
	given INTEGER NOT NULL DEFAULT 0,
	connections INTEGER NOT NULL DEFAULT 0,
	PRIMARY KEY (mailbox, day)
) WITHOUT ROWID;
CREATE INDEX usage_day ON usage (day);

-- The whole blobs whose bytes went to the bucket, by their object's key there: no file of the
-- folder holds them any more.
CREATE TABLE in_bucket (log INTEGER, sealed BLOB, object TEXT NOT NULL UNIQUE, PRIMARY KEY (log, sealed)) WITHOUT ROWID;
-- Objects of the bucket that no blob names, to delete: those of blobs that went, until a
-- delete succeeds, and those that the mover is writing, while `writing` says when it last
-- wrote, until it names them. `upload` is a multipart upload's ID, to abandon it; a delete
-- that failed is tried again from `next` on.
CREATE TABLE objects_out (
	object TEXT PRIMARY KEY,
	upload TEXT,
	writing INTEGER,
	tries INTEGER NOT NULL DEFAULT 0,
	next INTEGER NOT NULL DEFAULT 0
) WITHOUT ROWID;
CREATE INDEX objects_out_next ON objects_out (next);
-- When the folder of the blobs was marked by its file, in one row: where the file is missing
-- since, the folder is not the one that holds the blobs.
CREATE TABLE marked (at INTEGER NOT NULL);
-- A blob that goes, by any order, time or need for room, leaves its object to delete.
CREATE TRIGGER blobs_out AFTER DELETE ON blobs BEGIN
	INSERT OR IGNORE INTO objects_out (object)
		SELECT object FROM in_bucket WHERE log = OLD.log AND sealed = OLD.sealed;
	DELETE FROM in_bucket WHERE log = OLD.log AND sealed = OLD.sealed;
END;
";

/// What brings the tables of version 6 to version 7: a blob that came before was never read
/// again, so the check begins with those.
const FROM_6: &str = "
ALTER TABLE blobs ADD COLUMN checked INTEGER NOT NULL DEFAULT 0;
CREATE INDEX blobs_checked ON blobs (checked) WHERE whole = 1 AND kept = 1;
CREATE TABLE damaged (log INTEGER, sealed BLOB, found INTEGER NOT NULL, PRIMARY KEY (log, sealed)) WITHOUT ROWID;
CREATE TABLE marked (at INTEGER NOT NULL);
";

fn version_of(db: &Connection) -> rusqlite::Result<i64> {
	db.query_row("PRAGMA user_version", [], |row| row.get(0))
}

/// Makes the tables of a new database, brings those of an earlier version to this one, and
/// refuses one of another.
pub(super) fn prepare(db: &mut Connection) -> rusqlite::Result<Result<(), i64>> {
	// Nothing waits for a program that writes, but where there is something to write.
	if version_of(db)? == VERSION {
		return Ok(Ok(()));
	}
	let transaction = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
	// Another program may have done it meanwhile.
	match version_of(&transaction)? {
		VERSION => return Ok(Ok(())),
		0 => transaction.execute_batch(TABLES)?,
		6 => transaction.execute_batch(FROM_6)?,
		version => return Ok(Err(version)),
	}
	transaction.pragma_update(None, "user_version", VERSION)?;
	transaction.commit()?;
	Ok(Ok(()))
}
