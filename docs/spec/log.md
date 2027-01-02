# Log

- **Version:** 8

Version 8 adds pages about mailboxes (section 11). It changes no change, and not which changes count. Engines of version 7 take such a page for one about a backup whose record they lack, and show the mailbox as a backup without a name, which is an archive node's as every backup is. They remove no copy for it, as it proves none. But such an engine counts it among the other disks when a person drops a space, where it says whether the space's changes and files are on enough of them.

Version 7 changes what a purge adds, and which changes count:

- Each part of what a purge states again is decided by itself, so a secret written in plain in one adds nothing, and the others add what they hold (section 8), where version 6 had the whole payload add nothing. A purge may state a sealed statement again from several changes (section 7), which version 6 took for a payload without the right form. So what such a purge took along by the earlier rules is there again. Only a purge states anything again (section 7), and secret statements about two entities with one ID both open (section 5).
- A recovery code gives nobody more than it lists. A change that lists its author by a code is the code's owner's only if the code lists that author, not if it was revoked or no counting change names it, and only where no listing that the change builds on lists the key (section 8). Of two keys that revoke each other, one that the space itself does not list goes, as where only a group lists it.
- Of changes that wait for each other, one counts first that nobody who comes before its author could set aside (section 8). So a removal or a revocation does not wait for what the one it ends wrote. A claim gives nothing at a change that withdraws it (section 10). Whether an anchor counts is decided with what it names itself (section 9).
- Who leaves after two admins stepped down at once is out: only one of the two changes that left no admin does not count (section 8).

It stores nothing new. Engines of version 6 decide some changes otherwise, so devices show the same only once all of them run version 7. A replica decides all changes of a space again, once, as it first opens the space with this version.

Version 6 changes which changes count, so that nobody can keep the changes of others from being decided, and every replica that holds the same changes decides them alike. Governing changes that could never count are set aside first, and of changes that wait for each other, the one of the author who comes first counts (section 8). Only counting changes make a record a member's (section 8) or a group's (section 9), and whoever was made an admin comes before everyone who claimed the role (section 10). The headers that a change builds on say which changes seal a statement (sections 5 and 8), and a replica keeps a secret blob key beside an ordinary one until it has read the blob (section 6). A new space key's number comes from its hash (section 1). It stores nothing new in a change. Engines of versions 3 to 5 decide some of these changes otherwise, so devices decide alike only once all of them run version 6. A replica decides all changes of a space again, once, as it first opens the space with this version.

Version 5 adds recipes, which travel beside changes and which the header names (sections 1 and 5), and wrapped keys for new text of a version (section 6), with what a replica does so that a purge of some versions of a file leaves the others readable (section 7). The header of a change without a recipe keeps its form, and which changes count stays as it was. Engines of version 4 do not read a header that names a recipe, so no replica syncs with them ([Sync](sync.md)).

Version 4 changes one rule of which changes count: an ordinary change that writes a secret in plain counts by its header, and only its payload adds nothing, where version 3 set the whole change aside (section 8, secret fields). It stores nothing new, so engines of version 3 read and write what version 4 stores. They still set such a change aside whole, so devices decide it alike only once all of them run version 4. A replica decides again the changes it set aside whenever the counting governing changes change, so one that version 3 set aside for this counts from then on.

Each space keeps a log of its changes ([6.5](../Design.md#65-history-and-deletion)). A change is a set of operations ([Data model](model.md#5-operations)) that one replica made at one time, signed by that replica. Its payload is sealed under a key of its own, which the space key opens. This specification describes changes, how a replica accepts them, and the history and ordered lists built on them. The reasons for the choices are in the [technical design](../Technical-design.md#61-changes). Structures are written in canonical CBOR as described in [Encoding](encoding.md).

Every change has a key of its own, so any value can be purged ([technical design](../Technical-design.md#64-purging)). A change is accepted on its header alone (section 2). A purge destroys the keys and payloads of the changes that held a value, and states again what else they held (section 7).

## 1. Changes

A change is the CBOR array `[2, header, signature]`:

| Item | Content |
| --- | --- |
| `2` | Suite 2: the format described here. Suite 1, whose changes Ed25519 alone signed, is no longer read |
| `header` | The array described below |
| `signature` | The author's signature ([Cryptography](crypto.md#4-signatures)) of the canonical encoding of the header, with the context `nibkeep change`: in a change that governs the space, a signature of both halves of the author's key; in an ordinary change, an Ed25519 signature, of its Ed25519 half alone ([technical design](../Technical-design.md#41-hybrid-signatures)) |

The header is the array `[space, epoch, author, parents, timestamp, kind, payload hash, key hash, sealed, purges]`, followed by `restores` in a change that restores anything (section 7), or by `recipe` in an ordinary change that has a recipe (section 5), never by both:

| Item | Content |
| --- | --- |
| `space` | The ID of the space |
| `epoch` | The number of the space key that wraps the change's key: 0 for the space's first key, and for each new key a number from its hash ([Identity](identity.md#4-revoking-replicas)). New changes use the newest key, but governing changes use key 0 (section 8). Replicas keep older keys to read older changes |
| `author` | The key of the replica that made the change: in a change that governs the space, its verifying key; in an ordinary change, its short key ([Cryptography](crypto.md#4-signatures)). Either names the key by its ID, as the rules below do |
| `parents` | The IDs of the changes the author's log ended with, its *heads*, when the author made the change; but a governing change that lists or revokes a replica or sets a role leaves out what builds on a governing change whose payload the author has not read, where it can (section 8). Sorted by their bytes, without duplicates |
| `timestamp` | The system time of the change ([Time](time.md#3-system-time)) |
| `kind` | `0` for an ordinary change, `1` for a change that governs the space (below) |
| `payload hash` | The hash of the sealed payload's canonical encoding |
| `key hash` | The hash of the change key (below) |
| `sealed` | The secret statements the payload seals: an array of `[id, record key hash]`, sorted by ID, without duplicates, where `record key hash` is the hash of the statement's record key (section 5) |
| `purges` | What the change purges: the array `[changes, statements, blobs]` of the IDs of changes, the IDs of secret statements and the sealed hashes of blobs, each sorted by its bytes, without duplicates |
| `restores` | Only in a change that restores: what it restores of what purges destroyed, an array of the same form as `purges` whose three parts are not all empty. A header with an empty `restores` is not a change's |
| `recipe` | Only in a change that has a recipe: a byte string, the first 16 bytes of the BLAKE3 digest of the sealed recipe's canonical encoding |

**Change IDs.** A change's ID is the BLAKE3 hash of its canonical encoding, written as a hash ([Encoding](encoding.md)).

**Change keys.** Each change's payload (section 5) is sealed in an envelope ([Cryptography](crypto.md#2-envelopes)) with a random key of its own, the *change key*, and the associated data `[space, key hash]`. The change key is wrapped with the key derived from the space key of the change's epoch with the context `nibkeep 2026-10 change keys`, and the associated data `[space, change ID]`, so it opens for no other change. The nonce of its envelope is the first 24 bytes of the digest of the change's ID, so every replica wraps it alike, and one that stores it leaves the nonce out ([Storage](storage.md#2-the-log-file)). One nonce never seals two keys, as the header holds the key's hash, and the ID covers the header. A replica also takes a key wrapped under another nonce, as every key was before version 3, and keeps it wrapped as above once it can open it. The *sealed payload* and the *wrapped change key* are each an envelope in CBOR. A wrapped change key whose nonce and ciphertext take more than the 72 bytes of a wrapped key does not read. Neither is part of the change: both are stored and travel beside it, so purging can delete them while the change stays. So does a change's recipe, if it has one (section 5).

**Key hashes.** The hash of a change key or a record key is the BLAKE3 hash, written as a hash, of the 32 bytes of the key derived from it with the context `nibkeep 2026-10 key hashes`. A key whose hash is not the one the header holds is dropped, and so is a sealed payload whose hash is not the header's. The header needs these hashes because envelopes do not commit to their key ([technical design](../Technical-design.md#61-changes)).

**Governing the space.** The space's members, their roles and their replicas' keys decide whether a change may be made, or may purge ([6.10](../Design.md#610-users-people-and-devices)), so every replica must read them alike. They are set by statements of the fields `org.nibkeep.signing-key`, `org.nibkeep.encryption-key`, `org.nibkeep.owner`, `org.nibkeep.revoked`, `org.nibkeep.space-key`, `org.nibkeep.accepted`, `org.nibkeep.ai-agent`, `org.nibkeep.secret-field`, `org.nibkeep.secrets-encryption-key`, `org.nibkeep.secrets-from`, `org.nibkeep.secrets-key`, `org.nibkeep.role`, `org.nibkeep.user-id`, `org.nibkeep.listing`, `org.nibkeep.space-entry`, `org.nibkeep.ai-agents`, `org.nibkeep.group`, `org.nibkeep.anchor`, `org.nibkeep.joined`, `org.nibkeep.withdrawn`, `org.nibkeep.join-request`, `org.nibkeep.group-key`, `org.nibkeep.space-kind`, `org.nibkeep.made-for`, `org.nibkeep.kept-out`, `org.nibkeep.claim`, `org.nibkeep.rejected`, `org.nibkeep.seen`, `org.nibkeep.recovery-key`, `org.nibkeep.recovery-revoked`, `org.nibkeep.recovery-listing`, `org.nibkeep.recovery-entry`, `org.nibkeep.space-choice` and `org.nibkeep.new-spaces` ([Identity](identity.md), sections 8, 9 and 11).

- A change of kind `1` holds only statements of these fields, and retractions. It seals and purges nothing, and is never purged.
- A change of kind `0` holds no statement of these fields.
- A change of kind `1` may also state a field whose name starts with `org.nibkeep.` and that this version does not know. The statement is kept, and has no effect here.
- NibKeep's other fields, those this version knows, never stand in a change of kind `1`. That set is fixed at version 1 for every later version: a field of NibKeep's own that a later version adds, governing or not, never makes a change of kind `1` add nothing ([technical design](../Technical-design.md#65-which-changes-count)).
- A replica that makes a change also counts as governing anything that retracts or replaces a statement of these fields that it holds. For a change it receives, that depends on statements that may not have arrived, so replicas check it once members and roles decide who may govern.

## 2. Accepting changes

A replica accepts a change from another replica after checking, in this order, that:

1. the change has the form described above;
2. its space is the log's space;
3. its signature is valid for its author, of the form its kind takes;
4. if it governs the space, it seals and purges nothing, and its epoch is 0 (section 8). One of another epoch is rejected for good, with every change that builds on it, as the header alone decides;
5. its timestamp is not too far ahead of the wall clock of the replica's device ([Time](time.md#3-system-time));
6. none of its parents was rejected;
7. if it has no parents, in a space whose first change must govern it: it governs the space, and the log holds no accepted change yet. If the replica was told which change founded the space, it is that change, or one of them where several tell it. What gave the replica the space's first key tells it: an entry of the personal space ([Identity](identity.md#8-spaces-of-ones-own)), an invitation, an entry in a group, or, for a group's own log, a space's record of the group. Any other change without parents is then refused, without being rejected, so the real first change is taken when it comes.

Whether an accepted change counts depends on whether its author may write to the space (section 8).

A change waits until all its parents are accepted. A replica may limit how many changes wait, and refuse more until their parents arrive. Once its parents are accepted, the change's timestamp must be later than theirs, the changes it purges must be its ancestors and of kind `0`, and the statements it purges must be sealed in its ancestors, as their headers say (section 5), whatever else seals them. A change that fails these checks is rejected for good, with every change that builds on it. The checks depend only on the headers of the change and of those it builds on, so every replica decides the same, and none needs to ask for such changes again.

A change is accepted on its header alone, and every replica acts at once on what its header says: the statements it seals and what it purges. The change's operations, and each sealed statement the replica can open (section 5), are applied once its sealed payload and a wrapped key that opens to its change key are both there, in either order, with the change's timestamp as the time they were recorded ([Data model](model.md#6-current-values)). Until then the change adds nothing else. A payload that opens adds nothing, for good, if it does not have the form of section 5, seals other statements than the header names, does not fit the change's kind, or states again what came from a change it does not build on (section 7). A part of it that writes a secret in plain adds nothing while it does (section 8). The replica's clock takes a change's timestamp into account only once the change is accepted. Whatever order changes, payloads and keys arrive in, every replica decides the same.

A replica that lacks the space key of a change's epoch keeps a few of the change's wrapped keys, as it cannot tell which is good, and applies the change once it gets that space key.

## 3. History

The *heads* of a log are the changes that no other change names as a parent. A new change names the heads as its parents, so every change comes after everything its author had seen. Changes stay in the log for good. Two changes are *concurrent* when neither builds on the other.

**As of.** The state of a space as of a system time is the result of applying the changes whose timestamps are at most that time, as far as they were not purged; what a purge states again shows from the purge on (section 7). As every change is later than its parents, no change appears without the changes it builds on. Timestamps are only what the authors' replicas claim ([technical design](../Technical-design.md#61-changes)).

**Attribution.** The author of a statement is the author of the change that first asserted it: the one with the earliest timestamp, and of those, the one with the smallest ID. A statement that a purge stated again is attributed to the purge's author.

## 4. Ordered lists

A list is an entity whose items belong to it through *memberships*: entities of type `org.nibkeep.membership` with these fields ([6.2](../Design.md#62-relationships)):

| Field | Value | Multiplicity |
| --- | --- | --- |
| `org.nibkeep.list` | Reference to the list; a role | One |
| `org.nibkeep.item` | Reference to the item; a role | One |
| `org.nibkeep.position` | Text: a position key | Last writer wins |

Other facts, such as who added or recommended the item, are fields of the membership too.

**Position keys** are non-empty strings of the 62 characters `0`–`9`, `A`–`Z` and `a`–`z` that do not end in `0`, compared by their bytes. Between two different keys there is always room for another, so moving an item needs a new key for that item only.

**Order.** The items of a list are the entities of type `org.nibkeep.membership` that refer to it and are not deleted, sorted by position key. Memberships without a valid key come first, and memberships with equal keys are sorted by ID.

**Moving** an item gives its membership a key between those of its new neighbours. If several memberships after the new place share the key of the one before it, which happens only when items were placed concurrently, they get new keys too, in their order.

If two replicas move the same item at once, the key recorded last counts, so the item appears once, at one of the two places. Whatever happens concurrently, no item is lost or listed twice.

## 5. Payloads and secret fields

The values of secret fields are encrypted twice ([6.9](../Design.md#69-secrets)): with their change's key, as part of its payload, and with a key of their own, the *record key*, which only the space's secrets key opens. A field is secret when a type of the space marks it so ([Data model](model.md#9-secret-fields)).

**Payload.** The payload of a change holds the array `[operations, sealed, restated]`:

| Item | Content |
| --- | --- |
| `operations` | The operations that everyone with the space key can read |
| `sealed` | Secret statements: an array of `[id, envelope]`, where `id` is the statement's ID and `envelope` holds `[statement, superseded]`, the statement and the IDs of the statements it supersedes in ascending order, encrypted with its record key with the associated data `[space, id]`; sorted by ID, without duplicates |
| `restated` | What a purge states again (section 7): an array of `[change, operations, sealed]`, sorted by the changes' IDs, without duplicates, where `change` is the ID of the change that these operations and sealed statements came from |

The IDs of the statements sealed in `sealed` and `restated` together are those of the header's `sealed`. Several changes in `restated` may hold one of them, as a purge by version 6 or earlier may.

A sealed statement is asserted, and what it supersedes is retracted in `operations`. IDs reveal nothing, so every replica applies the supersession, whether or not it can open the statement, and also after the statement is purged. The secret statements it supersedes are retracted with a retraction of secret statements, `[4, superseded]`, which names no entity; so is a secret statement taken away without a new one. An ordinary statement that it supersedes, written before its field was made secret, is retracted from its entity ([Data model](model.md#5-operations)). A replica writes one retraction of secret statements in a change, for all the secret statements the change takes away. So which statement a sealed one replaced, for its history ([Data model](model.md#5-operations)), is known from its `superseded`, which only those who open it read. An envelope that holds a statement alone, as version 1 sealed it, replaced every statement that its part of the change retracts. An engine of version 1 does not open a statement sealed with `superseded`, and ignores it while it applies the retraction beside it, so a value that a later engine edited looks removed there: every device that holds the secrets takes version 2 before one of them writes secret values.

**Record keys** are random keys, one for each secret statement, known by the statement's ID. A record key is wrapped ([Cryptography](crypto.md#2-envelopes)) with the key derived from the space's secrets key with the context `nibkeep 2026-10 record keys`, and the associated data `[space, id]`. A wrapped key is the CBOR array `[epoch, envelope]`, where `epoch` is the number of the secrets key; one whose envelope's nonce and ciphertext take more than 72 bytes does not read. Wrapped keys are not part of changes: they are stored and travel on their own, so they can be destroyed.

**Reading secrets.** A replica opens a sealed statement once it has the change with its payload and key, the wrapped record key and the secrets key, and asserts it with the change's timestamp. Until then it keeps the sealed statement as it is, so an archive node stores and passes on changes and wrapped keys it cannot open.

- A sealed statement that does not open with its record key, or does not have its ID, is ignored.
- Of several under one ID that a purge states again from several changes, the first that opens counts for each entity, in the order of those changes' IDs.
- A replica may keep a few wrapped keys for one statement, such as keys wrapped with different secrets keys. It drops those that do not open with the secrets key they name.
- One that opens to a key whose hash no header of a change that seals the statement names is kept, and opens nothing: another change may seal the statement too, and is still to come. Where there is no room for another key, one whose hash such a header names takes the place of those whose hash none does.
- Several changes may seal one statement, as their headers say: devices that run one migration at once do this ([Data model](model.md#12-migrations)), and so does a purge that states a value again; otherwise only a faulty replica does. For each entity, the statement opens from the first of them, by timestamp and then by ID, that counts and that the replica can open it from, as statements about two entities with one ID are two ([Data model](model.md#6-current-values)). So a change that names a statement without sealing a value for it hides nothing, and nor does one that seals a value of another entity.

A replica locks its secrets by forgetting the statements it opened, and the secrets key.

**Recipes.** A change that records a version of a file may have a *recipe* beside it, which says how to put the version's content together ([Files and folders](files.md#5-where-a-content-comes-from)). The sealed recipe is an envelope ([Cryptography](crypto.md#2-envelopes)) under the key derived from the change key with the context `nibkeep 2026-12 recipes`, and the associated data `[space, key hash]`, as the payload has. It holds one byte, then the recipe's canonical encoding: `0` before the encoding as it is, or `1` before the encoding compressed, as one Zstandard frame ([RFC 8878](https://www.rfc-editor.org/rfc/rfc8878)) that states its content's size, at most 1 MiB, and names no dictionary.

- A change is accepted, counts and applies without its recipe. A replica keeps only the recipe that the header names, and drops any other. The header names the recipe as it is sealed, so also a replica without the space key tells the right one.
- A header still names a recipe that is gone. That confirms no guess of what was in it, as the envelope's random nonce went with it.
- A replica passes on the recipe it keeps, and may drop it once it is spare ([Files and folders](files.md#6-packs)). A change has a recipe only while its sealed payload is there.
- A purge of the change destroys the recipe with the change key, and every replica that accepts the purge deletes it with the payload.

**Purging.** A change whose header names a statement in its purges destroys its record key. Every replica that accepts the change deletes the wrapped key, forgets the opened statement, and ignores the wrapped key if it ever arrives again. So the value becomes unreadable everywhere, even with the secrets key.

## 6. Blob keys

Every blob in a space is sealed with a key of its own, its *blob key* ([Cryptography](crypto.md#6-sealed-blobs)), so purging can destroy it ([technical design](../Technical-design.md#79-blobs)). The space's statements refer to a blob by its content hash ([Data model](model.md#2-values)). A sealed blob is stored and travels under its sealed hash.

**Wrapped blob keys.** A blob key is wrapped with the key derived from a space key with the context `nibkeep 2026-10 blob keys`, and the associated data `[space, sealed hash]`. The envelope ([Cryptography](crypto.md#2-envelopes)) holds the CBOR array `[content hash, blob key]`, so the content hash stays as secret as the content. A wrapped blob key is the CBOR array `[epoch, envelope]`, where `epoch` is the number of the space key. One whose envelope's nonce and ciphertext take more than 256 bytes does not read: every form below takes less, with the longest hashes. It is known by the sealed hash. Like a wrapped record key, it is stored and travels on its own, outside changes, so it can be destroyed.

**New text of a version.** Text sealed apart for a recipe is no content that a statement names ([Files and folders](files.md#5-where-a-content-comes-from)). Its envelope holds `[content hash, blob key, version]`, where `version` is the content hash of the version it was made for. So a replica knows whose it is said to be, and destroys it with the version. As with the content hash, this is only a claim: before a replica deletes such a blob as no longer needed, it looks at the content itself ([Files and folders](files.md#6-packs)).

**Secret blob keys.** The content of a secret field, such as a secret file's ([technical design](../Technical-design.md#95-secret-files)), is sealed with a blob key wrapped twice, as a secret value is (section 5). The inner envelope holds `[content hash, blob key]`, wrapped with the key derived from a secrets key with the context `nibkeep 2026-10 secret blob keys`, and the associated data `[space, sealed hash]`. The outer envelope, the wrapped blob key's, holds the CBOR array `[secrets epoch, inner envelope]` in place of `[content hash, blob key]`, where `secrets epoch` is the number of the secrets key. A hash is never an integer, so the two are told apart. Opening it takes a space key and the secrets key.

**Opening.** A replica opens a wrapped blob key with the space key it names, as it receives the key and whenever it needs the blob. It drops one that does not open, or holds neither a content hash and a 32-byte key, with or without the content hash of a version, nor the number of a secrets key and an envelope. It opens the inner envelope of a secret blob key while its secrets are unlocked, and drops one that does not open with the secrets key it names, or does not hold a content hash and a 32-byte key.

- It keeps a few wrapped blob keys for one sealed hash, and passes them on: up to four ordinary ones and four secret ones, so that whoever forges keys of one kind keeps out none of the other. It cannot tell the kind of one whose space key it lacks, and keeps such a one only while it has fewer than four in all.
- A wrapped key it can open in part, such as a secret blob key whose secrets key it lacks, is never replaced by another; only one whose space key it lacks is.
- An ordinary key and a secret one stand beside each other for one sealed hash, as either may be false, until the replica has read the whole blob with one of them (below). Until then, it reads the blob with the first that opens it, the secret one first.
- Of two ordinary ones for the same sealed hash, one that says to be of a content comes before one that says to be of new text of a version, so that no key hides a content by calling it text. But a replica that looks for a content, or for new text, finds the blob by any key that says so.
- When it locks its secrets, it forgets the secret blob keys it opened.

**What a key claims.** Wrapped blob keys are not signed, and any device that holds the space key can make one for any sealed blob. So the content hash in a wrapped blob key is only a claim until the replica has read the whole sealed blob with the key and hashed its content. A replica checks a claim so before it deletes, purges or leaves unsealed anything on the strength of it:

- before it removes one of two sealed blobs of one content, one that an original stands for, or what a move left behind ([Storage policies](policies.md#7-removing-copies));
- before it leaves out a content that it is to seal, as one it holds already, in an import, a move, a new version of a file or as a checkout ends. One that it holds by a recipe or in a pack ([Files and folders](files.md#5-where-a-content-comes-from)), it reads whole that way;
- before it purges the content (*Purging content*, section 7).

**Keys that disagree.** The keys of a sealed blob *disagree* if two of them that the replica opened name another content or another blob key, or one calls new text what the other calls a content. A replica cannot tell what they say together if it cannot open one of them, as a secret one while its secrets are locked, or if it holds four of one kind, as it may have left out the blob's own. In each of these cases a replica goes by none of the keys where it lets something go, until it has read the blob:

- it does not count the blob as spare ([Files and folders](files.md#6-packs)), nor as one that it no longer keeps ([Storage policies](policies.md#7-removing-copies));
- it takes no version to lose its source because a purge names the blob (section 7);
- it orders no mailbox to release the blob, and cancels an order to ([Synchronization](sync.md#8-mailboxes)).

So whoever adds a false key can keep a blob in place longer, but has none deleted.

What a check finds:

- When a sealed blob whose bytes have its sealed hash does not open with the key to the content claimed, the replica drops that wrapped key. It opens another that it has for the sealed hash, if one opens.
- When a sealed blob opens with a key to the content claimed, the replica drops its other opened keys for the sealed hash that name another content or another blob key: they were false.
- Without another, it counts the blob as no copy of the content, and asks for another sealed blob of it.
- It keeps the blob's file: the false key may have been made for a good blob, whose own key is still to come.
- It may refuse the dropped key when another replica offers it again. A key that comes for a blob whose file is in place, but which no space of the replica has a key for, counts only once the blob was opened with it.

**Sealing.** A replica seals content only with a new blob key made for that content, never with a blob key it received, whose content hash is only a claim. Content in a secret field is sealed with a secret blob key, other content with an ordinary one. Content that a replica already holds with a key of the same kind, as reading that sealed blob shows, is not sealed again, so it is stored at most once for each kind.

That holds across the replica's spaces too ([technical design](../Technical-design.md#79-blobs)). When an import or a move adds content to a space, and another space of the replica holds that content with a key of the same kind, the replica first reads that sealed blob whole, which checks the content hash its key claims. It then wraps the blob key for the space, as a key of the same kind, with the space's own keys. A space that purged that sealed hash seals the content anew. Keys are wrapped this way only within their kind, and an AI agent's replica, which seals nothing, wraps none ([technical design](../Technical-design.md#14-ai-agents)).

**Purging.** A change whose header names sealed hashes in its purges destroys their blob keys in its space. Every replica that accepts the change deletes the space's wrapped blob keys and its sealed blobs, except those that another space of the replica keeps keys for, which stay readable through that space. The space ignores them if they ever arrive again; another space does not. A change may name any sealed hash. To purge a blob, a replica names the sealed hashes of all the blob keys of its kind, secret or ordinary, that it has opened for the blob's content hash. The same content in a field of the other kind is sealed apart, and stays.

## 7. Purging values

Any value can be purged through the key of the change that asserted it ([technical design](../Technical-design.md#64-purging)). A secret value is purged through its record key alone (section 5).

**Purging changes.** A change whose header names changes in its purges destroys their keys and payloads. Every replica that accepts it deletes their sealed payloads and wrapped keys, ignores them if they ever arrive again, and builds its state again without their operations. Their headers stay: their authors, times, parents and the hashes they hold. Only changes of kind `0` that the purge builds on can be purged (section 2). A statement sealed in a purged change is held by the purge that states it again, if one does.

**Restating.** The purge states again, in its payload's `restated`, everything else the purged changes held, by the change each part came from: their operations and sealed statements, with their statement IDs, but not the assertions of the purged values. What a purged value replaced stays replaced: the purge states that as a retraction. The changes that `restated` names must be ancestors of the purge. Only a change that purges changes states anything again: a payload with a `restated` in any other change adds nothing.

**A sealed statement in several of them,** as devices that run one migration at once write, is sealed under a record key of each device's own, while a header names one record key for each statement (section 1). So the purge states one of these sealings again, that of the earliest change, and a further purge, which builds on it, purges the change that holds the next and states that again. The replica may not know which of them opens, as while its secrets are locked, so it leaves none out.

- When the space decides which value was written last, a restated statement counts from the time of the change it came from, so purging never changes which value is current.
- It shows from the purge on, and is attributed to the purge's author.
- What a restated operation supersedes is superseded from the purge on.
- As of a time between a change and its purge, the space shows neither what was purged nor the rest of that change.

**Purging content.** A value that refers to a blob, such as a file's content, is purged with the blob. The change that purges every value holding the content hash in a field of one kind, secret or ordinary, or the last of them, also names in its purges the sealed hashes of every blob key of that kind the replica has opened for it (section 6; [technical design](../Technical-design.md#92-checkouts) and [secret files](../Technical-design.md#95-secret-files)). So what a purge takes away does not depend on whether the secrets are unlocked. It also names those that any of their keys calls new text made for a version with that content, and those of every pack that holds one, as [Files and folders](files.md#7-purging-versions) says. But new text that a statement states as a content too stays: which version a text was made for is only a claim, and reading the blob does not check it. A change that purges only some of the values, as those of one file where another has the same content, leaves the content's blob keys, so it stays readable through the others.

The keys only claim to be of that content (section 6), so a replica first reads each sealed blob it holds that any of its keys, opened or not, says to hold the content:

- It drops the keys that are wrong. So a purge leaves a blob that holds something else, and takes one that a wrong key called something else.
- A blob that it does not hold, it purges by its key's word, as it can read nothing else.
- It refuses the purge if the keys of a blob that it cannot read disagree on the content, and it has the blob's file, or the latest account of another replica or of a backup lists the blob (section 11). A replica that can read it purges the content.

**Purging some versions of a file** may destroy what its other versions are read from. So a replica gives those another source first, whether it makes the purge or receives it, and may take in one that it received only as the sync ends ([Files and folders](files.md#7-purging-versions)).

**Purging a value** means purging every change that asserted it: a text edited five times was asserted five times. A replica finds the changes it can see:

- the one that first asserted it;
- every other that asserted it too, as devices that run one migration at once do ([Data model](model.md#12-migrations)), or that asserted another statement under its ID, as only a faulty replica does;
- the purges that state it again.

Where one of those is a purge, the new purge also names the change that the value was stated again from, and every other purge of that change that the earlier one purged in turn, whether that had purged it itself or through a purge of its own, although their payloads are gone. So the value stays purged if the earlier purge counts no more. Whatever else the earlier purge took from that change then stays purged too, until a change restores it, as nobody can state again what they cannot read.

A value that a migration wrote is purged with the statements it was moved from, as its note names them, and theirs ([Data model](model.md#12-migrations)), so that no older shape keeps it.

A copy asserted concurrently on a replica that had not seen the purge needs a further purge. So do the values of one change that two replicas purge concurrently, one each, as each purge states the other's value again.

**Restoring.** A change whose header names `restores` gives back what purges destroyed, as a copy that waits before purging does when its owner stops a purge ([technical design](../Technical-design.md#911-copies-that-wait)).

- It is an ordinary change that purges nothing.
- It names only what a purge may: changes of kind `0` that it builds on, statements sealed in changes it builds on, and any sealed hashes of blobs. One that names others is rejected for good.
- It holds nothing else: its header seals nothing, and its payload, once read, is empty, or it adds nothing.

Of what the counting changes purge, an item stays purged unless a counting change that restores it builds on the purge: a restore does not undo a purge it has not seen. What is no longer purged is as a set-aside purge leaves it (section 8): a change takes its sealed payload and wrapped key from a replica that kept them, checked against the hashes in its header, and its operations count again with their own time. A later purge that builds on the restore purges again what it names. A purge that comes to count only after a counting restore builds on it, such as one set aside and then accepted, destroys nothing that the restore gives back.

## 8. Which changes count

A space whose first change governs it lists its replicas, and only their changes count ([technical design](../Technical-design.md#11-revocation-and-new-keys)). Every NibKeep space is founded so ([Identity](identity.md#2-a-new-library)). In a space where no change without parents governs, every change counts.

A change that does not count is *set aside*. The replica keeps it and passes it on, as it does every accepted change, but applies none of its operations and acts on nothing its header says: it seals and purges nothing.

A replica refuses, without rejecting it, a change from another replica by a key whose ID no governing change it can read lists, other than by the key itself or by a recovery code. It takes the change when it comes again after such a listing. It takes a governing change that lists its own author by a recovery code if it can read the change with the keys it holds, and a governing change it can read names the code (below), whether either counts or not.

Whether a change counts depends on the governing changes the replica can read, so it may change as they arrive. Every replica that holds the same changes decides the same. What the rules below are there to keep is in section 13.

**Listing.** A governing change *lists* a key when it asserts the key, as the text of its verifying key ([Cryptography](crypto.md#4-signatures)), as a replica's `org.nibkeep.signing-key`, with the key's own listing ([Identity](identity.md#8-spaces-of-ones-own)). It *revokes* a key when it asserts the key, in the same text form, as a replica's `org.nibkeep.revoked`: a revocation names the key it revokes. Keys are told apart by their IDs: a change's author is the listed key whose ID is the author's, so an ordinary change, which names its author by a short key, needs a listing that names the full key. A governing change lists a key on a record only if it also asserts there a listing of the key:

- whose space is the change's space;
- whose record is that record, derived from the space and the key's ID;
- whose owner the change asserts as the record's `org.nibkeep.owner`, and no other;
- whose encryption key's hash is that of the record's `org.nibkeep.encryption-key` that the change asserts, and of no other it asserts there;
- whose mark is `true` exactly when the change asserts `org.nibkeep.ai-agent` on the record;
- whose signature verifies.

Any other statement of a key lists nothing, for any rule of this section: not for when a key was listed, nor for whether it is an AI agent's, nor for which keys a replica takes changes of. The space's first change counts if it lists its own author. Another governing change counts only if a counting governing change before it, by timestamp and then by ID, lists its author's key, or it lists its author by a recovery code. An ordinary change counts only if a counting governing change lists its author's key.

**Listing by a recovery code.** A governing change lists its own author *by a recovery code* ([Identity](identity.md#11-recovery-codes)) if, on a record where it lists the author's key, it asserts no `org.nibkeep.ai-agent` and asserts a recovery listing whose space is the change's space, whose record is that record, whose key is the author's, whose owner and encryption key meet the same conditions as a listing's (above), and whose signature verifies. The change must also list the key on that record with the key's own listing, for the same owner, as every listing does. Such a listing lists its author only if:

- a counting governing change that it builds on names the listing's recovery key for its owner, with a statement of `org.nibkeep.recovery-key` on the record derived from the space, the owner and the recovery key, whose signature verifies; and
- every counting governing change that revokes that code on that record, with a statement of `org.nibkeep.recovery-revoked` naming the recovery key, builds on it, as for a revoked replica's changes.

In a space with members, the statement that names the code counts only from a replica of the owner's, so a code that another member named lists nobody.

**Spaces with members.** A space whose first change asserts a statement of `org.nibkeep.role` has members, as every space but a user's personal one does ([Identity](identity.md#8-spaces-of-ones-own)).

**Roles.** In a space with members, a change also counts only if its author's role at the change allows it ([technical design](../Technical-design.md#13-sharing)):

- *Whose key it is.* A key's member at a change is the owner that the latest counting listing of the key, among the governing changes the change builds on, names. A change whose author no such listing names has no member, and counts for nothing, so a replica writes in such a space only once it holds its own listing. The space's first change lists its own author. A change that lists its author by a recovery code, and builds on no counting listing of the key, is the listing owner's, with that member's role at the change, an admin's too. That holds only if the listing lists its author (above): by a code that no counting change names, or that one revoked, the change is nobody's.
- *A member's records* at a change are the member's own record, and the records of the replicas that counting listings among the governing changes it builds on list for the member, with their devices' records, derived from the space and the key's ID ([Identity](identity.md#8-spaces-of-ones-own)). *Members' records* at a change are those that the counting governing changes it builds on name by user IDs, roles, listings and as groups' records (section 9). One that does not count, such as a viewer's that gives an entry a role, makes no record a member's.
- *The role at a change.* Counting governing changes that the change builds on give the member roles, as statements of `org.nibkeep.role` on the member's record: `admin`, `editor`, `viewer`, or `none` for one who left or was removed. The role is the lowest of those that no other of them builds on, lowered by each counting governing change that gives the member a lower role and is concurrent with the change.
- *Ordinary changes.*
  - A viewer's role allows operations on the member's own records.
  - An editor's also allows operations on every other entity but other members' records; purges of changes whose authors' members at them were the member, and of statements that such changes alone seal; and sealed statements, whose entities only those who open them see, and retractions of secret statements, which take away nothing else, whatever their IDs are ([Data model](model.md#5-operations)).
  - An admin's allows anything, purges of other changes, of statements sealed in them and of blobs included.
  - Which changes seal a statement is told by the headers of the changes that the purge builds on, those left out whose author had no editor's or admin's role by what they build on. With none left, purging the statement needs an admin.
  - What a change seals needs an editor by its header alone, whether its payload can be read or not.
  - What a change restores needs what a purge of it would.
  - Each operation is judged by the entity it names ([Data model](model.md#5-operations)). One that names none, is of an unknown kind, or is of the earlier form that supersedes something, needs an admin.
- *Governing changes.*
  - Every member may list and revoke the replicas of their own member, state what is on those replicas' records, give space keys and secrets keys, and take their own role away, with `none`. Listing or revoking another member's replicas counts for nobody, an admin included.
  - A member may name a recovery code of their own, and revoke it, on the record derived from the space, their member's record and the code's recovery key ([Identity](identity.md#11-recovery-codes)). Their member's record is one of theirs in the space itself or, for a path through a group, their record in the group that lists their key. A statement of `org.nibkeep.recovery-key`, `org.nibkeep.recovery-entry` or `org.nibkeep.recovery-revoked` on any other record counts for nobody, an admin included. One whose text names no key needs an admin.
  - What an assertion replaces needs what a retraction from its entity would.
  - Everything else needs an admin: roles, a role this version does not know included; members' user IDs; acceptances; fields made secret for good; a user's spaces; that a replica takes the secrets from itself, as `org.nibkeep.secrets-from` naming its own record, which sets them up ([Identity](identity.md#6-secrets)); operations of unknown kinds; statements of fields this version does not know (section 1); and listing the replica that joins on the record of a member that the same change makes, which no governing change it builds on names by a user ID or a role, as an invitation does.
  - Whether the space allows AI agents, `org.nibkeep.ai-agents`, `true` or `false`, needs an admin. The statement counts on whatever entity it is, by convention the space's own, and a retraction of it takes nothing back: an admin states `false`. A space allows none until an admin says it does, and a value this version does not know allows none.
  - A listing that marks its replica as an AI agent's counts only where the space allows AI agents at the change: where, of the counting governing changes it builds on that state it, and the change itself, those that no other of them builds on all say `true`.
  - The space's first change counts by its listing alone.
- *Never without an admin.*
  - Of two concurrent governing changes that lower each other's authors' roles below what they need, the one whose author became an admin later sets nothing aside.
  - When someone became an admin is the earliest governing change, by timestamp and then by ID, that gives their record `admin` and whose author's member had become one before it, back to the first change, whether those changes count or not, but for those that could never count (below). For this, a key's member is the owner that its first listing names, or that a later listing names whose author had become an admin before it, as when a member comes back. A record made for a member through a group (section 9) is the first listing of the key it names, made by its author. Someone whose time is unknown became an admin after everyone else. Who claimed the role comes after everyone whom these changes alone made one (section 10).
  - Then, of the counting governing changes, one that leaves the space with members and no admin, by the counting ones it builds on and its own statements, does not count, unless those that it builds on leave none already, as where two admins stepped down at once before somebody else left. If those that count leave none only together, the latest that took the role from an admin does not count. Each time one is set aside, the others are decided again.
- *Acceptance.* In a space with members, an acceptance counts only from an admin, and an accepted change counts only if, by the governing changes it builds on, the role that its author's member had allows it, the space allows AI agents where its author is one, and its author's choice holds the space. Acceptance lifts only what a lower role, a removal, a revocation, a stop to AI agents or a choice not to hold the space that the change did not know of set aside.

**Revocation.** A change whose author's key is revoked counts only if it is an ancestor of every counting change that revokes that key, or is that change itself: only what every replica that revoked it had.

Of two concurrent governing changes that each revoke the other's author, the one by the key listed through a recovery code, or else by the key listed later, does not set the other aside. A key that no governing change of the space lists so, as one that only a group lists (section 9), comes after all others.

- When a key was listed is the earliest governing change, by timestamp and then by ID, that lists it and whose author was listed before it, back to the space's first change, which lists its own author.
- Another change that lists its own author does not count for this. But one that lists it by a code gets the time of a governing change before it that names the code for the listing's owner, if that change's author was listed before that change.
- A key is listed through a code if the change that gave it its time lists it by a code, or is by a key listed through a code.

**What could never count.** In a space with members, a governing change that could not count, however the others are decided, is set aside before any other is decided. So nobody keeps what others wrote undecided with changes such as a viewer's that gives roles. A replica goes through the governing changes by timestamp and then by ID, and takes what those before say, but those that could never count. By those of them that a change builds on, it could count only if its author's key is no AI agent's, and:

- *its author could be somebody:* one lists the author's key for an owner, one names the recovery code that the change lists its author by, or any change of a group that the space follows (section 9) lists the key. Where the space follows groups, the author's records are all those that such listings join by a key on two of them;
- *what is a member's own could be the author's:* each replica that it lists or revokes, each record that it claims the admin role for (section 10), and each recovery code that it names or revokes. A replica may also be listed for a member whom the change itself makes by a user ID, which needs an admin, on a record that nothing it builds on makes a member's or a group's, or on the record that one of them made for a member through a group whose key is one of the author's; and
- *the author could have the role* that what the change holds needs, whoever its author is: one of them gives a record of the author's that role or a higher one, the author could be a member through a group, for an editor's role, or a claim on a record of the author's was made at least 30 days before the change.

The space's first change is never set aside so.

**Changes that wait for each other.** Whether a change counts may wait for others: those that list its author, revoke its author's key, revoke the recovery code that lists its author where no counting change that it builds on lists them, or lower its author's role, also through a group or by keeping them out (section 9). What the undecided ones leave open of an author, their records and keys, their role and whether they are kept out, has a least, which is theirs in any case, and a most, all that could be theirs. A change is judged by both, and by what it needs in each, and waits only while the two give it different verdicts. So one that lists a key again for the member whose key it is, or gives a member the role that they have, keeps nobody waiting; nor does one that leaves open who else an author is, where what is theirs in any case gives them the right to what they did. The one exception is a claim to the admin role (section 10): what needs a claimant's role as an admin waits for whatever could tell who saw the claim, and when. Changes may wait for each other in turn, as where three replicas revoke each other in a ring. Once no more can be decided otherwise, a replica takes the changes that nothing but undecided changes could set aside: their authors are listed by a counting change, or by a code that one names, and what is theirs in any case allows them. Of those, one counts, by who comes first among their authors: in a space with members, the author whose member became an admin first, as above; else, or where that is the same, one whose key was not listed through a recovery code, then the one whose key was listed first, those that no governing change of the space lists last. While whose key an author's is waits for others, it is the member's whom the latest counting listing that the change builds on names, or, with none, the one's whom its listings name for when someone became an admin: so a listing that may not count yet puts nobody before others, nor after them.

- One counts that no undecided change by somebody who comes before its author could set aside. Where its author has the role that it needs by several paths (section 9), what lowers one of them sets it aside only with what lowers each of the others that is left. A path that is itself undecided is not among these: where no other is left, the change waits for what decides it. So a removal or a revocation by somebody who comes first stands, whatever the one it ends wrote, unless whether its author had the right to it waits in the same ring ([known limits](../Known-limits.md#trust-between-devices)).
- Where each has such a change, it is the one for which the first author of such changes comes last: so what the first of all ended stays ended.
- Of several, it is the one whose author comes first, and then the earliest.

The rest is decided from there, as often as needed. Where no such change is left, the earliest that is undecided does not count.

**AI agents.** A key is an AI agent's if the governing change by which it was listed, as the rule for revocations defines it, asserts `org.nibkeep.ai-agent`, with the value `true`, on the record it lists the key for, whether that change counts or not.

- A governing change by an AI agent's key does not count, and lists nothing.
- An ordinary change by an AI agent's key does not count if its header purges, restores or seals anything, or its payload asserts a statement that an AI agent may not write ([Identity](identity.md#5-ai-agents)) or retracts secret statements. The header decides as soon as the change is accepted, and the payload once it is read, from what the payload holds alone, also where it has a form that adds nothing. Such a change is never accepted.
- In a space with members, an ordinary change by an AI agent's key also counts only where the space allows AI agents at the change, by the counting governing changes it builds on, as for listings above. It does not count if a counting governing change concurrent with it says the space allows none. So stopping AI agents ends them as a removal does; an admin may accept what they wrote without knowing of it. Allowing them again lets what an AI agent writes after count again.

**Choices.** In a space with members, a governing change states a device's *choice* of the space as `org.nibkeep.space-choice` on the record derived from the space and the ID of the device's key ([Identity](identity.md#8-spaces-of-ones-own)), with the device's signature. A choice that does not verify, or names another record or another space, lists nothing and counts for nothing. Only a replica of the device's member states it there, the device itself or another; not even an admin of another member's.

- Of a key's choices that counting governing changes state, the one with the highest number *stands*; of two with one number, the one that does not hold the space. A key with none holds the space.
- A key whose standing choice does not hold the space is ended there, as a removal ends a member's replica. A governing change by the key does not count if the standing choice among the governing changes it builds on does not hold the space. An ordinary change by the key counts only if that choice holds the space, and not if a counting choice not to hold it that outranks that one is concurrent with it; an admin may accept such a change.
- A key comes back only by a counting choice of its own to hold the space, with a higher number, which another replica of its member states, as its own governing changes count for nothing while it is ended. A listing of it again changes nothing.
- A change by a key whose standing choice, among the governing changes it builds on and the change itself, does not hold the space gives nothing out: a key whose rotation it is, or that it gives, is not given out ([Identity](identity.md#4-revoking-replicas)).

In a space without members, the personal space too, choices count for nothing.

**Secret fields.** An ordinary change's payload has parts: its own operations and sealed statements are one, and what it states again from each change (section 7) is one each. A part *writes a secret in plain* if it asserts, without sealing it, a statement of a field that a counting governing change makes secret for good, with a statement of `org.nibkeep.secret-field` ([Data model](model.md#9-secret-fields)), unless such a change for that field builds on the change that the part came from. So only values written before the field became secret count in plain. Fields whose names start with `org.nibkeep.` are left out, as no replica seals them. Every replica holds key 0, which wraps every governing change, so it reads that the field is secret, and every replica seals what it knows to be secret ([technical design](../Technical-design.md#12-secrets)).

- Whether a change with such a part counts depends on the other rules of this section alone. Where it counts, its header is acted on as any counting change's: what it seals, purges and restores.
- The part adds nothing: neither its operations, nor its sealed statements. The other parts add what they hold, so a purge takes nothing along that was written apart. But one that asserts a statement of the same ID and entity as a part that adds nothing, and that came from a change of the same timestamp, adds nothing either: a state tells what a purge states again apart by those times. A replica that never reads the payload, as when a purge destroyed it first, decides the change as one that read it.
- The payload decides once it is read. A governing change that makes a field secret has the ordinary changes it does not build on decided again, and so has one that no longer counts: a part that no longer writes a secret in plain adds what it holds.

**Acceptance.** An ordinary change counts, whatever the rules of listing and revocation above say, if a counting governing change by another key, which builds on it, names it in a statement of `org.nibkeep.accepted`, whose value is the change's ID as text ([Encoding](encoding.md)). So a replica cannot accept, before it is revoked, what it keeps back to send later. In a space with members, the rules of roles, AI agents and choices still apply by the governing changes that the accepted change builds on, as those rules say. Acceptance never lifts what an AI agent's change may not hold (AI agents, above), nor the rule of secret fields: what an accepted change writes of a secret in plain still adds nothing. A governing change is never accepted: a replica that a revoked one revoked stays, whatever is accepted.

**Setting aside.**

- Which accepted changes seal a statement is recorded by their headers, whether they count or not.
- A change that restores, set aside, restores nothing: what it restored is purged again, and destroyed again where it came back.
- A change that counted and is set aside is taken out of the state, which is built again without it.
- A replica deletes from its storage only what counting purges destroyed. A set-aside purge deletes nothing, and one that comes to count deletes then.
- A purge of a set-aside change has it decided by its header alone, as a replica that never read its payload decides it. One set aside for what its header says stays so.
- What a set-aside change's header purged is no longer purged, unless a counting change purges it too. A change whose key and payload it destroyed is pending again, and takes them from another replica that has them. A statement or a blob whose key it destroyed takes its wrapped key from another replica. A sealed statement is opened again from the first change that counts (section 5).
- A set-aside change that comes to count is taken in as if it had just been accepted.

**Every replica reads every governing change.** A governing change is wrapped with the space key of number 0, which every replica holds (section 2). A replica builds a governing change that lists or revokes a replica or sets a role on no governing change whose payload it has not read, and on no change that builds on one. Only where such a change would not count so, and would count on every change that the replica holds, does it build on them all, as where its author was itself listed on an unread one. Its other changes build on every change it holds. The [technical design](../Technical-design.md#11-revocation-and-new-keys) gives the reasons for both rules.

A governing change whose payload the replica cannot read yet lists and revokes nothing, and counts once it is read, if the rules say so. One whose payload does not have the form that a governing change must have (section 1) lists and revokes nothing at all. Who the replicas are is what the counting governing changes assert: their retractions change nothing of it, as revoking is the only way out ([Identity](identity.md#4-revoking-replicas)). Governing changes are few, so a replica reads all of them to decide. A revocation also reads the revoked keys' changes, and walks the history from the revocation down to the oldest of them.

## 9. Groups

A group is a space with members and no data of its own, with the roles and rules of section 8 ([Technical design](../Technical-design.md#138-groups)). A space that a group is in follows the group's governing changes, which the replica keeps in a log of the group's own and decides by the group's own rules. They take effect in the space at the space's own governing changes that name them, its *anchors*.

A replica follows, for good, each group whose record a governing change of the space, or of a group it follows, makes. Where a record in the space, or in a group it follows, names such a group, the replica takes the changes of the keys that the group's governing changes list, counting or not, but AI agents' keys, as it does for the keys the space lists (section 8). Whoever adds groups to a space could name any other space as one, whose changes its members would then get. So a replica that holds the space named follows it, and sends its log along, only if it is a group that agreed: not its personal space, but a space whose first change is the one named and makes it a group, with a counting agreement (below) to that addition, withdrawn since or not. The agreement may not have come yet to a replica that is not in the group, or is no longer, and holds its log through this addition alone: that one follows it all the same.

**Statements.**

- In the space, `org.nibkeep.group` on a member's record says which group the record is: the canonical encoding of `[group, root, key]` in base64url without padding. `root` is the ID of the group's first change, and `key` the hash of its first key, computed as the hash of a change key is ([section 1](#1-changes)), which the log leaves to the replicas. That statement is the group's *addition*.
- A record is a group's at a change if a counting governing change that the change builds on, or the change itself, states one on it. Making one needs an admin, as making a member's record does. It counts only on a record that is new at the change or is a group's already, as a group has a record of its own and never a member's.
- A role on a group's record is the group's role in the space. `admin` there counts for nothing, as a group is never an admin.
- `org.nibkeep.anchor` is an anchor: `[group, changes]`, the group's governing changes that it names, by convention those that no other of them builds on. Every member may state one, on any entity, by convention the group's record. An anchor that names a change the replica holds as no governing change of a group it follows cannot count yet.
- In the group, `org.nibkeep.joined` is the group's agreement to join a space, `[space, root, addition]`: the space, its first change, and the statement ID of the addition there. `org.nibkeep.withdrawn`, in the same form, withdraws it for good. Both need an admin of the group, as statements that section 8 gives no other role.
- Every member may state `org.nibkeep.group-key` in a space and `org.nibkeep.join-request` in a group ([Identity](identity.md#10-groups)). `org.nibkeep.space-kind` needs an admin, and a replica reads it in a space's first change alone.

**What a change knows.** A change of the space *knows* the group changes that the counting anchors among the governing changes it builds on name, and every one they build on. For whether it counts itself, an anchor also knows those it names. The group changes that the space's counting anchors name, with those they build on, are decided by the group's rules among themselves alone, as section 8 decides a space's; for whether an anchor counts, so are those that it names, as if it counted, both for what they give its author and for what lowers it. So one that names what ends its own author there does not count, and sets no other aside. So a group change that no counting anchor names changes nothing in the space yet. One that the group's rules set aside, once the space knows why, gave nothing at any change that relied on it, and a removal that they set aside took nothing.

**A group in the space.** At a change, a group is in the space if:

- a counting change that it builds on, or the change itself, makes the group's record, the first such change naming its addition;
- the record names the first change of the group's log that the replica follows;
- a counting agreement that the change knows names that addition and the space's first change; and
- no counting withdrawal that it knows withdraws it.

The group's role there is its record's, by the rules of section 8.

**Keys listed through a group.** At a change, a key is listed through a group in the space if a counting listing among the group changes it knows lists it, the latest naming its member there. This excludes an AI agent's key, which counts only where the space lists it itself, and a key that a counting revocation among them revokes.

- Such a key counts as listed for the rules of section 8. So does, for a change it signed, a key that a counting listing lists among the group changes that the counting anchors name, in any group the space follows, as its standing at the change decides whether the change counts, also once its paths have ended.
- The path through the group gives the lower of the group's role in the space and the member's role in the group by the group changes that the change knows, and never more than an editor's.
- A key that a counting revocation of a group, which the change knows, revokes is ended in the space on every path, the space's own record included.

**Groups inside groups.** A group in the space, or inside one, at every level, may have groups in it, as a space does. The space knows each group at every level through its own anchors alone. At a change, a group is inside a group that is in the space, or inside one that is, if:

- a counting change of the outer group that the change knows makes the inner group's record, the first such change naming its addition;
- the record names the first change of the inner group's log that the replica follows;
- the outer group's counting changes that the change knows give the record a role other than `none`; and
- a counting agreement of the inner group that the change knows names that addition and the outer group's first change, and no counting withdrawal that it knows withdraws it.

Every group's changes are decided by its rules among those that the counting anchors name, as for a group in the space, the groups inside it left out. A key listed in the inner group gets a path as one listed through the outer group, with the member's role in the inner group lowered, at every level, to the role of the inner group's record. A path passes each group once, and never the space, so groups that hold each other give nothing through the cycle. Every path counts, however many there are.

**Direct members and keeping out.**

- In the space, `org.nibkeep.made-for` on a member's record names a key of a member through a group, and needs an admin. A replica's listing of its own key on that record, with the listing it signed, counts if a counting change that it builds on states `org.nibkeep.made-for` on the record naming a key of the replica's person, as below. So the person becomes a direct member, with the record's role.
- `org.nibkeep.kept-out` on the record derived from the space and a key's ID says whether the key's person is kept out of the space through groups. `true` on a record of the author's person's keys needs any member; anything else needs an admin.
- At a change, a person is kept out if, for the record of one of their keys, of the counting changes that it builds on and that say so, one that no other of them builds on states `true`. They then have no path through a group.
- A counting change that keeps the author's person out and is concurrent with the change lowers every such path, as a lower role does.
- Keeping out a person whom nothing else gives a role ends their replicas, as a removal does. A removal from the space ends no replica of a person whom a group still gives a role.

**One person.** A key's records at a change are joined into one person where a key is listed on two of them and is not revoked, by the counting governing changes of the space that the change builds on or by a counting revocation of a group that it knows. These are the space's own records, by its counting listings among the changes the change builds on, and the members' records in the groups in it, by the listings above. Records are never joined by the user IDs they name.

- A person's member is the space's own record whose listing names the key, if one does, or else the smallest of their records in the space, or else of their records in groups.
- Their role at the change is the highest over every path: each of their records in the space, by the rules of section 8, and each path through a group.
- Their records, for what a role allows, are those of each of their records in the space, and the records in the space of each of their keys' replicas and devices, derived from the space and the key's ID (section 8).
- Every member may revoke their keys in the space, whichever path lists them.

**What counts.** The rules of section 8 apply, with the person's role over every path. A group change's *first anchors* are the counting anchors that name it and build on no other counting anchor that names it. A path is lowered at a change:

- by the counting governing changes of the space that give the path's record in the space a lower role and are concurrent with the change, as section 8 says;
- through a group, also by each group change that the change does not know, that the counting anchors name, and that gives the path's member a lower role in the group, or withdraws the group's agreement, unless one of its first anchors builds on the change;
- through a group inside a group, also by each change of the outer group that gives the inner group's record a lower role, and each change of the inner group that withdraws its agreement to join the outer group, at every level, with the same exception.

A group change that revokes the change's key lowers every path, unless one of its first anchors builds on the change. A change is set aside if every path that allowed it is lowered. A removed member's own anchor keeps nothing, as it knows the removal and counts for nothing.

**Which anchors count.** Which anchors count decides what the groups give, which decides which anchors count, and so do the changes that make groups' records. A replica takes every anchor and every such change that can count to count, decides, and decides again with those that counted, until they are those taken. Each anchor that it does not take, and that names more than those it takes, is judged by what it names itself, as above, however many there are. After eight rounds, it takes only those that counted and were taken, which are fewer each time, and sets aside those it does not take, until those that count are those taken. Every replica that holds the same changes decides the same.

## 10. Claims to the admin role

In a space with members ([Technical design](../Technical-design.md#139-claims-to-the-admin-role)):

- a direct member claims the admin role with `org.nibkeep.claim`, `true`, on their own record, which needs an editor;
- `org.nibkeep.rejected`, naming a claim's change by its ID, rejects it, which needs an admin;
- `org.nibkeep.seen`, naming a claim's or a rejection's change, on the replica's own record, shows that a replica saw it, which needs any member.

**Seen.** A change *sees* a claim, or a rejection, if it is a governing change that builds on it, whether it counts or not, and its author is a person, as section 9 joins records into one, none of whose records is the claimant's, or the rejector's. A claim is first seen at the earliest change, by timestamp and then by ID, that sees it.

**Taking effect.** At a change of the claimant, a counting claim that the change builds on makes their record an admin's if the record's role there is an editor's, and the change is timestamped at least 30 days after the earliest change that sees the claim and that the change builds on or is. Until 60 days after that change, the role allows no acceptance, rejection of a claim, `admin` given to anyone, lower role given to an admin by the change's ancestors, or, in an ordinary change, purge or restore. At a change that itself withdraws the claim or rejects it, as below, the claim gives nothing: so its claimant withdraws it as long as they are an editor, also once it took effect. A change that needs no more than its author's role without a claim waits for none, and one claim that is decided to give the role is enough.

So a claimant lowered below an editor, or removed, gets nothing from the claim, also where the change did not know of it. The claim gives nothing at any change if a counting change withdraws it, or if a counting rejection of it is seen at or before 60 days after the claim was first seen, however the rejection is dated. A change withdraws it if it retracts or replaces the claim's statement by an operation scoped to the claimant's record, which needs the claimant or an admin, or of the earlier form that reaches any entity, which needs an admin ([Data model](model.md#5-operations)): one scoped to another entity, such as its author's own record, which any member may touch, withdraws nothing, as it removes nothing from the state. For seniority (section 8), a claim that a key of the claimant's own member made has them become an admin 60 days after it, the earliest it can be settled. They, and whoever only they made an admin, come after everyone whom the first change or an admin made by it, back along who made whom, made one, however the claim is dated.

## 11. Accounts of copies

Each replica tells the other replicas of a space what it holds there, in an *account* that it signs and seals with the space key, and that they pass on ([Technical design](../Technical-design.md#96-where-the-copies-are)). An account is split into *pages*, so only what changes is issued again. A page is the CBOR array `[2, header, body, signature]`, where `2` names version 2 of pages, the one described here:

| Item | Content |
| --- | --- |
| `header` | `[space, epoch, author, page, issued]`: the space's ID; the number of the space key that seals the body (section 1); the short key of the replica that issued the page ([Cryptography](crypto.md#4-signatures)); which page it is, below; and when it was issued, in milliseconds since 1970 (UTC) |
| `body` | An envelope ([Cryptography](crypto.md#2-envelopes)) of what the page tells, sealed with the key derived from that space key with the context `nibkeep 2026-11 accounts`, with the canonical encoding of the header as associated data |
| `signature` | The author's Ed25519 signature ([Cryptography](crypto.md#4-signatures)), of its key's Ed25519 half alone, with the context `nibkeep account`, of the canonical encoding of `[header, body]`: a forged page hands over nothing |

A page's number says what it tells:

| Page | Number | Body |
| --- | --- | --- |
| The head | 0 | `[disk, role, away, heads, damaged, unrepaired, waits]`: the ID of the replica's disk in the space, as a hash; its device's role as its user marked it, `archive` or `everyday` ([Identity](identity.md#1-users-people-devices-and-replicas)); whether its device is kept away from home; the replica's heads, sorted, so the space's changes it holds are these and what they build on; how many of its copies of the space's files its checks found damaged in the 4 weeks before the page was issued, those still damaged included; how many of those are damaged still ([Technical design](../Technical-design.md#97-checking-and-repair)); and how many days its device waits before it destroys what a purge destroys, as the wait in force when the page was issued, 0 for none ([Technical design](../Technical-design.md#911-copies-that-wait)) |
| Sealed blobs | 256 + `n` | `[[sealed hash, checked], …]`: the sealed blobs of the space that the replica holds whose sealed hash's digest starts with the byte `n`, sorted by sealed hash, each with when the replica last read it in full and found it intact, in milliseconds since 1970, or 0 if it never did |
| Plain copies | 512 + `n` | `[[file, content, checked], …]`: the files of the space whose ID starts with the byte `n` of which the replica's device holds an unchanged plain copy, an original kept where it was found, a checkout, or the file in a place ([Files and folders](files.md#9-places)), that its last check did not find damaged; each with the content hash of what the copy holds, and when the replica last read such a copy in full and found that content, in milliseconds since 1970, or 0 if it never did; sorted by file and content |

A page longer than 4 MiB, or that lists something twice, out of order, or on another page than its first byte names, does not read.

**The disk's ID** is the BLAKE3 hash of the 32 bytes of `BLAKE3-keyed-hash(key, name)`, with the key `BLAKE3-derive-key("nibkeep 2026-11 disk", space ID)` and the space ID as its 16 bytes. `name` is `disk`, a zero byte and what names the disk ([Storage](storage.md#11-which-replica-is-here)), or, where nothing names it, `replica`, a zero byte and the 32 bytes of the replica's key ID.

**Issuing.** A replica issues a page again only when what it tells changes, and a page it no longer has anything for as an empty one, each at least a millisecond later than its last page of that number. It keeps only its own latest pages.

**Taking.** A replica keeps a page that another replica sent if:

- the page reads, and its signature checks;
- the replica's disk keeps 1 GiB free after it, as for blobs ([Sync](sync.md#3-syncing));
- the page is of the space;
- its author is a replica of the space that counts there, listed and neither revoked nor removed, and not the replica itself;
- it is later than the page of that author and number that the replica keeps, if any: issued later, or at the same time with a larger hash of its encoding.

Only the pages of replicas that count are counted, or passed on. A page's body needs the space key to open, but its signature does not: a replica keeps and passes on a page it cannot open yet.

**Pages about backups.** A replica that updates a backup ([Storage](storage.md#6-backups)) issues the backup's account in each space that the backup holds and where the replica counts, as pages that it signs. Their header's `page` is `[backup, number]`, with the ID of the backup's record as an identifier ([Encoding](encoding.md#2-identifiers)) and the page's number, 0 for the head or `256 + n` for sealed blobs. A backup's account lists no plain copies.

A backup's head is `[disk, away, heads, damaged, unrepaired, update, waits]`:

- the backup's disk's ID, as above, where what names the disk is what names the drive that holds the backup's folder ([Storage](storage.md#11-which-replica-is-here)), or, on a network share or where nothing names it, `backup`, a zero byte and the backup's ID as its 16 bytes;
- whether the backup is marked as kept away from home;
- the issuing replica's heads, which the backup holds after the update;
- how many of its copies of the space's blobs checks found damaged in the 4 weeks before, and how many of those it holds no intact copy of, so that no space learns of another's;
- the number of the update ([Storage](storage.md#6-backups));
- how many days the backup waits before what a purge destroyed leaves it, as its record says after the update, 0 for none.

Its pages of sealed blobs list the blobs that the backup holds and whose key a pack of the space holds, each with when it was last read in full. Such pages are issued, kept and passed on as a replica's own are, by author, backup and number. But a replica keeps pages of each author about at most 8 backups in a space. Of the pages about one backup that a replica keeps, of replicas that count in the space, this one included, those of the author whose head names the greatest update, or, of equal updates, was issued latest, tell of the backup.

**Pages about mailboxes.** An owner device of a mailbox ([Mailboxes](mailbox.md)) issues the account of the mailbox in each space that it holds there and where the device counts, as pages of the same form as those about a backup. The identifier in `page` is the mailbox's *account ID*: the first 16 bytes of `BLAKE3-derive-key("nibkeep 2027-01 mailbox account", relay's endpoint ID, mailbox ID)`, with the bits of a UUID of version 8 set ([RFC 9562](https://www.rfc-editor.org/rfc/rfc9562.html)). No record of a backup has an ID of that version, so a replica tells the two apart by it. In the head:

- the disk's ID is as above, where what names the disk is `relay`, a zero byte and the 32 bytes of the relay's endpoint ID, so that two mailboxes on one relay are one disk. A replica goes by the ID that it derives itself, and not by the one in the page;
- `away` is `true` if the person marks the mailbox as kept away from home ([Identity](identity.md#12-mailboxes)). Where it is `false`, the mailbox counts as no copy;
- the heads are those that the mailbox holds, with what they build on, as the owner device last found it ([Sync](sync.md#8-mailboxes));
- what was found damaged is what the relay says;
- the update is one more than that of the account that told of the mailbox before; and the wait is 0.

Its pages of sealed blobs list what the mailbox keeps for good, each with when the relay last read it in full. A replica takes pages about each mailbox that it syncs the space with, however many backups their author speaks for, and about at most 8 other mailboxes from one author, such as one that the space named until lately. Those count for nothing. Which author's pages tell of it is decided as for a backup, but of a mailbox of the replica's own user only among the pages of that user's owner devices.

## 12. Drafts

A replica's *drafts* in a space are the last saves of the paths in its places by commits there that no commit recorded yet ([Storage](storage.md#18-saves)). It tells the user's other replicas of them in one *record* for each space, which each newer one replaces, so that a person's work not committed yet outlives the disk it is on ([Technical design](../Technical-design.md#1511-drafts-on-the-persons-other-devices)). The records are in the user's personal space, whatever space they are of, so no other member of a shared space is ever sent one.

A record is the CBOR array `[1, header, body, signature]`:

| Item | Content |
| --- | --- |
| `header` | `[personal, epoch, space, replica, author, issued, parts]`: the ID of the personal space; the number of its key that seals the body; the space that the drafts are in; the ID of the key of the replica whose drafts they are, as its 32 bytes; the short key of the replica that issued the record ([Cryptography](crypto.md#4-signatures)); when it was issued, in milliseconds since 1970 (UTC); and its parts, as `[[sealed hash, size], …]`, sorted by sealed hash |
| `body` | An envelope ([Cryptography](crypto.md#2-envelopes)) of the drafts, as `[draft, …]`, sealed with the key derived from that key of the personal space with the context `nibkeep 2026-12 drafts`, with the canonical encoding of the header as associated data |
| `signature` | The author's Ed25519 signature, of its key's Ed25519 half alone, with the context `nibkeep drafts`, of the canonical encoding of `[header, body]` |

A draft is `[number, at, folder, path, entity, executable, content, from]`, sorted by number:

- `number`: the number of the save on its replica;
- `at`: when it was found, in milliseconds since 1970;
- `folder` and `path`: the place's folder, and the path in it;
- `entity`: the file, or `null` for one that the space does not have;
- `executable`: the executable bit;
- `content`: for a file, `[0, content hash, length, sealed hash, key]`, with the part that holds it and its key; for a link, `[1, target]`;
- `from`: the content hashes of the versions it was edited from, sorted.

**Parts.** A *part* is the sealed blob ([Cryptography](crypto.md#6-sealed-blobs)) of a content that a draft holds, or several do, under a random key of its own. A draft that stays from one record to the next keeps its part, so only what changed is sent again. A part is no blob of any space: no change names it, and it goes as the last record that names it does.

**What a record holds.** A record is at most 4 MiB long, and its parts take at most 256 MiB together; one that is longer or takes more does not read, nor one whose drafts name another part than its header does, or not all of them. A replica whose drafts do not fit tells those of files that the space has before new ones, and of each the smaller before the larger, as long as they fit. It tells of no secret file.

**Issuing.** A replica issues its record of a space again as its drafts there change, with none left as an empty one, at least a millisecond later than the last record of its drafts that it knows. Any other of the user's replicas may issue it too: as the person deletes a draft there, and as said below. The replica whose drafts they are issues its own again if it still has a draft that this one lacks.

**A revoked replica's drafts.** A device that broke is revoked, and its drafts are to stay. A replica that keeps a record whose author does not count any more, and can open it, issues it again itself, with the same drafts and parts, a millisecond later. Of a revoked replica, it leaves out the drafts whose content the space holds by now, as those of a file that the person brought back and committed. Records are passed on only while their authors count.

**Taking.** A replica takes a record that another sent if:

- it reads, and its signature checks;
- it is of the replica's personal space, and of a space that the replica holds and has not left;
- its author is a replica of the personal space that counts there, neither revoked nor an AI agent's;
- the replica whose drafts they are is one that the personal space listed, and no AI agent's;
- it was issued no further ahead of the wall clock of the replica's device than a change may be made ([Time](time.md#3-system-time));
- it is later than the record of that space and replica that it keeps, if any: issued later, or at the same time with a larger hash of its encoding;
- the replica's disk keeps 1 GiB free after it.

An AI agent's replica ([Identity](identity.md#5-ai-agents)) neither issues, takes nor is sent a record.

**Purges.** A purge reaches the drafts that a replica keeps, whoever's they are, as it reaches its own saves ([Storage](storage.md#18-saves)): one that holds what a purged version held, or was edited from such a version. The replica that finds one issues the record again itself without it, so its part goes there and, as they sync, on the user's other replicas. Nothing left tells what a purged version held, so a replica finds this of the versions that it knew before, and notes which of those that drafts name it knows.

A replica that drops a space deletes the records of it that it keeps.

## 13. What always holds

The rules above decide one case at a time. The ten safety rules here say what they are for. They are to hold whatever a device that turned against its user writes, and in whatever order changes arrive. They add nothing to which changes count: where one of them does not hold, the rules above or an engine are at fault. Tests check them, and name them by their numbers.

1. **Everyone decides alike.** Replicas that hold the same changes, and have read the same ones, agree on which changes count, who has which role, and what is purged.
2. **What could never count changes nothing.** A change that its author never had the right to make sets no other change aside, keeps none waiting, and makes nobody come first. It can only show two things: that its author saw a claim (section 10), and that a record is taken, so that an invitation that builds on it makes no new member of that record (section 8).
3. **A role comes from an admin.** Whoever has a role has it from the space's first change, or from an admin who gave it to them or to a group that they are in. Their new device has the same role, also one that their recovery code lists. A group never makes an admin. Nobody acts on a role that they did not know they had. The one exception is a claim: it makes an editor an admin after 30 days in which another member saw it, unless an admin rejects it.
4. **What was ended stays ended.** Once a removal, a lower role or a revocation counts, nothing undoes it that the one it ended writes, or anyone who is there only through them. It stops counting only in two cases: someone else who may end its author did so without knowing of it, or the one it ended also ended its author and came first (section 8). A removed member comes back only by an admin, and a revoked key never does. Where changes that end each other's authors wait for each other in a ring, this rule may not hold ([known limits](../Known-limits.md#trust-between-devices)).
5. **There is always an admin.** While a space with members has any, one of them is an admin in the space itself, not through a group. A change that would leave none does not count.
6. **Viewers and AI agents keep to what is theirs.** A viewer changes only their own records and devices, and may leave. As every member, they may pass on the space's keys. An editor changes no other member's records, and purges only what their own devices wrote. An AI agent's key lists nobody, gives no role and no key, purges, restores and seals nothing, and is never given the secrets.
7. **Nobody lets themselves in.** What a key writes counts only if a counting change lists the key, with the key's own signature, or if someone who may do so accepts what it wrote (section 8). A key lists itself only by a recovery code that its member named, or on a record that an admin made for it. In a space with members, only a person's own devices add or revoke that person's devices, but for the first one, which comes with an admin's invitation. Naming a space as a group gives nobody its changes or its keys, unless an admin of that space agreed.
8. **A secret is shown to nobody else, and hidden by nothing that does not count.** A sealed value stays readable, for those who hold the secrets and its key, until a counting change takes it away. A change that only names its statement hides nothing. In a field that is secret for good, a value in plain shows only if it was written before the field became secret.
9. **A false key costs no content.** Anyone who holds the space key can make a key for a blob, or a recipe or a pack that promises a content. Each is only a claim until the replica has read what it promises. A replica that holds a content and its true key goes on reading it, and deletes nothing on the word of another key. False ones only make it keep more.
10. **A purge takes what it names, and nothing else.** Only a purge that counts destroys anything. What else the purged changes held stays, with its own time, and the values that are current stay current. A secret value is named by its statement ID alone, so one that a faulty device gave the ID of another goes with it, and a program says so before the purge. What was purged comes back only by a counting restore that builds on the purge, or if the purge counts no more and no later purge took it over (section 7). Of purges made at the same time, each is carried out. Where one of them states again what another took away, that value needs one more purge (section 7).
