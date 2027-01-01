# Mailboxes

- **Version:** 5

Version 2 gives each mailbox a plan, which its token sets and a newer token renews: its storage limit, whether the relay forwards for its replicas, and when it ends (section 3). Tokens may be signed by keys that the relay's operator trusts, besides the relay's own. Its tokens and its state are of another form than version 1's, which no release had, so the protocol keeps its name.

Version 3 takes the rights to change anything from a replica's key as soon as an owner device takes it off, and orders the owner devices by age, so that of two that take each other off the older stays (section 5); lets a plan forward alone, with a mailbox that keeps nothing (section 3); and keeps a recovery file, by which a new replica whose person has a recovery code becomes an owner device (section 8). Its tokens, its state, its answer to a hello and the order of the owner devices are of another form than version 2's, which no release had either, so the protocol keeps its name again.

Version 4 takes the recipes of files' versions ([Files and folders](files.md#5-where-a-content-comes-from)). A change is complete only with the recipe that its header names, and an order releases the recipes that a pack replaced (sections 5 and 6). A replica may offer a blob that the relay did not ask for, which keeps a temporary file for longer or brings back one that went (sections 4 and 5). No release had version 3, so the protocol keeps its name once more.

Version 5 has a token name the relay that it is for, so that it opens or renews a mailbox there alone (section 3). A mailbox takes a recovery file only for recovery codes that signed it (section 8). Its tokens and its request `[30]` are of another form than version 4's, which no release had, so the protocol keeps its name again.

This specification describes mailboxes: stores on a relay, which hold no keys, where replicas leave the sealed changes and blobs of their spaces for each other, so that replicas that are never online at the same time still sync. It gives the protocol `nibkeep/mailbox/1`, what a mailbox takes and keeps, and what it destroys and when. What replicas do with a mailbox is in [Sync](sync.md#8-mailboxes), and where a space names its mailbox is in [Identity](identity.md#12-mailboxes). The [technical design](../Technical-design.md#109-mailboxes) gives the reasons for the choices. Structures are canonical CBOR ([Encoding](encoding.md)); keys, signatures and sealed messages are those of [Cryptography](crypto.md).

## 1. Terms

| Term | Meaning |
| --- | --- |
| Relay | A server that runs `nibrelay`. It holds no key of a space, and opens no change ([technical design](../Technical-design.md#107-relays)) |
| Mailbox | A store on a relay that belongs to one user, its *owner*. It holds logs |
| Mailbox ID | An identifier ([Encoding](encoding.md#2-identifiers)) that the relay draws for the mailbox |
| Log | The changes of one space or group in a mailbox, with their sealed payloads, wrapped keys and blobs, and the pages of accounts of copies. A log is named by its space's or group's ID |
| Owner device | A replica of the owner's, named by the ID of its key ([Cryptography](crypto.md#4-signatures)). Owner devices control the mailbox. Each has an *age* there: the order in which they became owner devices (section 5) |
| Access list | The IDs of the keys of the replicas that may use one log of a mailbox, besides the owner devices |
| Removed key | A key that an owner device took off the owner devices or an access list. Until the wait time has passed, it may read and object, and no more (section 5) |
| Item | A thing that a log holds, as a sync reconciles it ([Sync](sync.md#3-syncing)): a change, a wrapped record key, a wrapped blob key or a page of an account. Sealed blobs are apart |
| Destroy order | An owner device's message that tells the mailbox to destroy items or blobs |
| Wait time | How long a mailbox keeps what an order destroys, from the order on: 30 days unless the relay's operator sets it otherwise |
| Kept file, temporary file | A blob that the mailbox keeps until an order releases it, or for 30 days at most |
| Token | Signed data that opens a mailbox, or renews its plan |
| Issuer | The key that signs a token: the relay's endpoint key, or one that the relay's operator trusts |
| Plan | What a mailbox may use: its storage limit, or none for a mailbox that keeps nothing; whether the relay forwards for its replicas; and when it ends, as its latest token sets them |
| Guest pass | A code that lets one new device use the relay's forwarding for an hour |
| Recovery file | The file that gives a library's personal space to its recovery codes ([Identity](identity.md#11-recovery-codes)), which the mailbox keeps for a new device (section 8) |

## 2. The mailbox endpoint

A relay that keeps mailboxes runs an iroh endpoint of its own, apart from the ports that forward ([technical design](../Technical-design.md#107-relays)). Its endpoint key is a random Ed25519 key that the relay makes the first time it starts, and keeps. Its public key, the relay's *endpoint ID*, names the relay in the records of mailboxes ([Identity](identity.md#12-mailboxes)), in links and in tokens. The relay takes connections at one UDP port, 53340 unless its operator sets another, on every address of the server.

Connections are those between replicas ([Sync](sync.md#1-connections)): QUIC with TLS 1.3, whose only key exchange is X25519MLKEM768, where TLS proves the relay's endpoint key and the replica's. A replica connects to the relay's endpoint ID at the host and port that the mailbox's record names, as to a peer's addresses, and through no relay. The endpoint speaks one protocol, named by its ALPN, `nibkeep/mailbox/1`. Its framing, its binding, its waits, its limits on connections that wait for their first message, and its reasons for an end, `[0, reason]`, are those of a sync ([Sync](sync.md#1-connections)).

The relay answers at most 64 connections at once, at most 2 from one endpoint, and, once a hello proved the replica's key (section 4), at most 4 of one key, whatever its endpoints, and at most 16 to one mailbox. At most 32 of them come from endpoints that it does not know: it knows those that the replicas which may use a mailbox last proved by a hello. It ends others with `[0, 3]` (busy).

**What a connection may take.** Before the sync, or the end of a connection without one, the relay waits at most 2 minutes for each request, and 15 minutes for all of them, and answers at most 4,096: it ends with `[0, 3]` a connection that asks for more, or that asks for longer, and closes one that asks for nothing. It closes any connection after 6 hours. So a replica asks for what it needs in a row, sends at most 1,024 orders in a connection, and leaves the rest of them, and of what it had to send or take, for its next sync, which goes on from what the mailbox holds then.

## 3. Tokens and links

A mailbox is opened with a *token*, which an issuer signs and the person who is to own the mailbox gets as a link. The token is the canonical encoding of `[3, issuer, relay, mailbox, serial, storage, forwards, until, ends, signature]`:

| Item | Content |
| --- | --- |
| `3` | The token's version |
| `issuer` | The public Ed25519 key, 32 bytes, that signs the token: the relay's endpoint key, or a key that the relay's operator lists as an issuer |
| `relay` | The endpoint ID, 32 bytes, of the relay that the token is for |
| `mailbox` | The mailbox ID, which the issuer draws for a new mailbox |
| `serial` | A number that orders the issuer's tokens for the mailbox: a later token has a higher one |
| `storage` | The mailbox's storage limit, in bytes, or `null` for a mailbox that keeps nothing |
| `forwards` | `true` if the relay forwards for the mailbox's replicas where it forwards only for those listed (section 7). A token whose `storage` is `null` and whose `forwards` is `false` gives nothing, and does not read |
| `until` | The milliseconds since 1970 after which the token works no more |
| `ends` | The milliseconds since 1970 at which the mailbox's plan ends, or `null` for a plan without end |
| `signature` | An Ed25519 signature ([Cryptography](crypto.md#4-signatures)) by the issuer, with the context `nibkeep 2026-12 mailbox token`, of the canonical encoding of `[3, issuer, relay, mailbox, serial, storage, forwards, until, ends]` |

The link is `nibkeep:mailbox/ENDPOINT?at=ENTRY&token=TOKEN`: `ENDPOINT` is the relay's endpoint ID, the token's `relay`, in z-base-32, in lowercase, as in a pairing link ([Sync](sync.md#2-pairing)); `ENTRY` is the host and port of the relay's endpoint, an address as a replica states one ([Sync](sync.md#1-connections)), percent-encoded where a URI's query needs it; `TOKEN` is the token in base64url without padding. A reader skips other parameters.

**Which tokens work.** The relay takes a token whose `relay` is its own endpoint ID, whose issuer is its own endpoint key or one that its operator lists, whose signature checks, whose time `until` has not passed, and whose plan has not ended. Its operator may list keys of a service that sells plans, which signs tokens for the people who pay, so that the relay checks a token by itself and the service sees no connection. Several relays may list one issuer: a token works at the one that it names alone, so that a plan paid for once opens no mailbox at the others. Once a mailbox moved to another relay, only a token for that relay renews its plan.

**Opening.** A token is a secret until it is used: whoever presents it first becomes the mailbox's owner. A token for a mailbox that the relay does not keep, and did not close, opens it for the replica that presents it, which becomes its first owner device. The mailbox's plan is then the token's: its storage limit, whether the relay forwards for its replicas, and its end; the relay keeps the token's issuer and serial with the plan.

**Renewing.** A token for a mailbox that the relay keeps works for an owner device of that mailbox, if its issuer is the plan's: the relay answers it as a hello to the mailbox, so that an answer that was lost costs nothing; and if its serial is higher than the plan's, the plan takes the token's storage limit, forwarding and end, and its serial. It refuses the token to any other replica. The relay's operator can also give the relay tokens, as a service that sells plans sends its relays the new ones; they renew by the same rule, and so does a token that comes once a plan ended, until the relay destroys the mailbox. The operator can also set a mailbox's plan directly. An end that they set so stands: a token that an owner device presents then works as a hello and leaves the plan and its serial as they are, whatever its own serial, as it may have been signed before. Only the operator changes the plan from then on, by a token of the plan's issuer with a higher serial, which they give the relay, or by setting it again; after such a token, or a plan that they set without an end, tokens that owner devices present renew it again.

**A plan that keeps nothing.** A mailbox whose plan has no storage limit takes nothing in a sync: no change, key, page or blob, and it asks for no blob. It still has owner devices, and logs with their first changes and access lists, as these say for which replicas the relay forwards (section 7), and all that replicas may do besides is as for another. Where the plan before it had a storage limit, the mailbox still lists and sends what it holds until the relay's own wait time has passed since the plan stopped keeping; then the relay destroys what the logs hold, and the recovery file, and keeps the logs and their access lists, unless a token gave the plan a storage limit again before. It keeps then, too, what an order had it remember (section 6), so that no replica brings back what a purge destroyed.

**The end of a plan.** Once a plan's end has passed, by the relay's clock, the mailbox takes nothing in a sync, as one that keeps nothing. The relay forwards for none of its replicas on its account (section 7), and the mailbox gives no guest pass. Replicas that may use it still say hello, read its state, take what it holds, set owner devices and access lists, make, cancel and lift orders, and object. Once the relay's own wait time has passed since the plan's end, the relay destroys the mailbox, as an order to close it does, unless the plan was renewed before. The mailbox's own wait time, which owner devices may set longer, does not put this off: it holds back their orders, and the plan's end is the relay's.

## 4. Messages

The replica connects and speaks first; the relay answers. The connection has four phases, in order: the hello, requests, a sync of logs, and blobs. In each phase, the messages are those that the phase names, and each is read as its phase says: a kind may mean one thing in one phase and another in the next, as `[2]`, `[8]` and `[9]` do.

### The hello

The replica's first message is one of:

| Message | Meaning |
| --- | --- |
| `[1, key, signature, mailbox]` | A hello to a mailbox: the replica's short key, and its Ed25519 signature, as in a sync's hello ([Sync](sync.md#3-syncing)), with the context `nibkeep sync hello`, of `[binding, own endpoint ID, relay's endpoint ID]`; and the mailbox ID |
| `[2, key, signature, token]` | A hello that opens a mailbox or renews its plan: as above, with the token in place of the mailbox ID, as a byte string that holds its canonical encoding (section 3) |
| `[3, pass]` | A guest pass, 16 bytes (section 7) |
| `[4, recovery key, recovery signature]` | Asks which mailboxes a recovery code opens, and for their recovery files (section 8) |
| `[5, key, signature, recovery key, recovery signature, mailbox]` | A hello that makes the replica an owner device of a mailbox by a recovery code: `key` and `signature` as in `[1]` (section 8) |

The relay checks the signature. It answers a hello with `[1, mailbox, owner, logs, takes]`: the mailbox ID; `owner`, `true` if the ID of the replica's key is an owner device's, and not removed; `logs`, the sorted IDs of the logs that the replica may use: every log for an owner device, and for another replica those whose access list names its key, or to which a listed replica added it (`[23]`), and those that it may read as its key was removed (section 5); and `takes`, the sorted IDs of those of them in which the mailbox takes what the replica sends: none once the plan ended or while it keeps nothing (section 3), and none that it may read alone. That a log is ordered removed or the mailbox closed (section 6) shows in the state (section 4), not in `takes`. It ends with `[0, 2]` (refused) a hello whose signature does not check, to a mailbox that it does not keep, from a replica that is neither an owner device nor on an access list there, nor removed from either within the wait time, and a token that does not work for the replica (section 3). The replica proves its key by the signature and its endpoint by TLS, so the relay knows which endpoint ID a key uses.

It answers a guest pass with `[3, until]`, the milliseconds since 1970 until which it forwards for the endpoint that presented it, or `[0, 2]`. The connection then ends. The answers to `[4]` and `[5]` are in section 8.

### Requests

After the answer to its hello, the replica sends requests, one at a time, and the relay answers each before the next. A request that the replica may not make, as one that only owner devices make, gets `[0, 2]`, and the connection ends. One that breaks a limit below breaks the protocol, as does a list of keys, items or hashes that repeats one, or that is not sorted where it has to be. A number in `[25]`, `[26]` or `[27]` that names no open or stopped order changes nothing, and gets the same answer, as does `[27]` for an order that is open.

| Request | Who | Answer | Meaning |
| --- | --- | --- | --- |
| `[20]` | Any | `[20, state]` | Reads the mailbox's state (below) |
| `[21, log, first, list]` | Owner | `[21]` | Adds a log with the ID of its first change, `first`, or sets the access list of one that the mailbox holds, whose first change must then be `first`. `list` is the sorted IDs of keys, at most 256; a key that it no longer names is removed (section 5). A mailbox holds at most 256 logs |
| `[22, owners]` | Owner | `[22]` | Sets the owner devices: the IDs of keys, 1 to 64 of them, each once, in the order in which those new to the set become owner devices; a key that it no longer names is removed (section 5). A removed owner device may send it too, if it is older than the one that removed it |
| `[23, log, key]` | Listed | `[23]` | Adds the ID of one key to the log's access list until an owner device next sets that list (section 5). Only an owner device or a replica that the list itself names adds one; a replica whose key was added adds none, and gets `[0, 2]`. A replica has one such key at a time in a log: a second replaces the first. So a log holds at most 320 such keys: one of each owner device and of each key on its list |
| `[24, order]` | Owner | `[24, number]` | A destroy order (section 6), and the number that the mailbox gives it; `null` for an order that names a log, a change or a blob that the mailbox does not hold, or a change that is not a purge, which it does not take, and while the mailbox holds 64 orders open or stopped. An order that the mailbox holds already, open or stopped, gets that order's number |
| `[25, number]` | Owner | `[25]` | Cancels an open or stopped order |
| `[26, number]` | Listed | `[26]` | Objects to an open order on a log that the replica may use, which stops it (section 6) |
| `[27, number]` | Owner | `[27]` | Lifts the objections to a stopped order, which opens it again |
| `[28, days]` | Owner | `[28]` | Sets the mailbox's wait time in days: from the relay's wait time to 365. A longer one holds at once, a shorter one once the wait time before it has passed since the request. A request takes the place of one that still waits, so a longer one or one for the wait time that holds cancels it, and a shorter one waits anew |
| `[29]` | Any | `[29, pass, until]` | A guest pass, 16 random bytes, and when it expires (section 7). A mailbox ordered closed gives none, nor does one whose plan does not forward or has ended (section 3): it answers `[0, 2]` |
| `[30, keys, file]` | Owner | `[30]` | Sets the mailbox's recovery file (section 8): the recovery keys that open it, at most 16, each as `[recovery key, file key, file key signature, file signature]`, sorted by the recovery keys' IDs, and the file, a byte string of at most 128 KiB; or no keys and `null`, which takes the file away |
| `[2, logs]` | Any | `[2, logs]` | Begins the sync of logs: as a sync's spaces ([Sync](sync.md#3-syncing)), the sorted IDs of logs that the replica syncs, at most 256, and the relay's answer, those of them that it holds and the replica may use; it passes over the others |
| `[8]` | Any | `[8]` | Ends without a sync. The connection closes |

*Any* is a replica that the hello answered, *Owner* an owner device, *Listed* a replica that may use the log named: an owner device, or one that the log's access list names. A removed key is none of these: it sends only `[20]`, `[26]`, `[2, logs]` and `[8]`, and `[22]` as its row says, and gets `[0, 2]` for any other (section 5). The relay looks at each request at what the key may do then, so a key removed while its replica is connected is refused from then on, and the mailbox takes nothing more of what it sends.

**The state** is `[storage, used, wait, upload, uploaded, owners, logs, orders, leaving, forwards, ends, destroys, empties, recovery]`:

| Item | Content |
| --- | --- |
| `storage` | The storage limit, in bytes, or `null` for a mailbox that keeps nothing (section 3) |
| `used` | The bytes that the mailbox holds, but those in the wait time (section 6) |
| `wait` | The wait time, in days |
| `upload` | How many bytes each replica may upload in a day (section 5) |
| `uploaded` | How many it uploaded since the relay's last midnight, in UTC, counted for this replica (section 5); more where the mailbox's replicas together left it less, so that `upload` less `uploaded` is what it may still upload today |
| `owners` | The IDs of the owner devices' keys, the oldest first (section 5), without those removed; empty for a replica that is not one |
| `logs` | For each log that the replica may use, `[log, first, list, added, leaving]`: its ID, the ID of its first change, its access list as the last `[21]` named it, the keys that listed replicas added (`[23]`) as `[key, by]`, sorted, and the keys removed from its list, as `[key, until, by]`: the key's ID, when the relay forgets it, and the ID of the key that removed it, sorted |
| `orders` | For each order that is open or stopped on a log that the replica may use, or on the mailbox: `[number, order, by, made, due, objections]`, where `by` is the ID of the key that made it, `made` when, `due` when the mailbox destroys what it names, or `null` while it is stopped, and `objections` the IDs of the keys that objected, sorted, at most 256: later objections stop the order too, but are not listed |
| `leaving` | The keys removed from the owner devices (section 5), as `[key, until, by, older]`: the key's ID, when the relay forgets it, the ID of the key that removed it, and `true` if it is older than that one, so that it may set the owner devices; sorted by the IDs, at most 64. A removed owner device sees its own alone, and another replica none |
| `forwards` | Whether the plan has the relay forward for the mailbox's replicas (section 3) |
| `ends` | When the plan ends, in milliseconds since 1970, or `null` for a plan without end |
| `destroys` | `null` while the plan runs; once it ended, when the relay destroys the mailbox, unless the plan is renewed before (section 3) |
| `empties` | Where the plan keeps nothing and the mailbox holds what came under the plan before it, a recovery file or what an order hides (section 6) included, when the relay destroys that, unless a token gives the plan a storage limit before (section 3); `null` otherwise |
| `recovery` | The recovery file that the mailbox keeps, for an owner device (section 8): `[keys, by, joins]`, the sorted IDs of the recovery keys that open it, the ID of the key that set it, and the replicas for which a recovery key opened the mailbox in the last 30 days, owner devices already or not, as `[key, recovery key, when]`, the newest first, at most 16; `keys` is empty and `by` `null` where it keeps no file. `null` for a replica that is not an owner device |

### The sync of logs

From `[2, logs]` on, the replica syncs the logs as a sync's initiator does, and the relay answers as its responder, as section 3 of [Sync](sync.md#3-syncing) says from "Spaces" to "Ending", where the space is the log, with these differences:

- The relay holds no account of copies of its own. It brings none up to date, and lists none in its set; it lists the pages that replicas gave it, as it keeps them.
- It keeps no records of drafts ([Log](log.md#12-drafts)), so neither side lists one or asks for a part of one, and one that comes, to either side, breaks the protocol.
- It takes nothing in a log that its answer to the hello did not name among `takes`, nor once the replica's key is removed (section 5). The replica sends nothing there, and only takes.
- Its set lists the changes that it holds, accepted or waiting (section 5), but none that an order hides (section 6). A change is `complete` there if the relay holds its sealed payload, a wrapped key that the change's author or an owner device gave it, and the recipe that its header names, if it names one and no order released it (section 5); or if all that it lacks is that recipe, and the replica that it syncs with said that it does not lack it either (below).
- Where a change's header names a recipe that the replica neither holds nor lacks ([Sync](sync.md#3-syncing)), as a pack replaced it, it sends the change with `true` in place of the recipe. The relay notes that for this replica alone. So a history that was packed before it came to the mailbox is not sent again at each sync, and a replica that says so wrongly misleads no other: to them, the change is still not complete, and one that holds the recipe sends it. The relay forgets the note once it has the recipe, or once the replica asks (`[5]`) for the change that the relay listed as complete: the replica then lacks the recipe after all. In the sync in which it sends the note, it asks for the change that the relay listed as not complete, which says nothing of the recipe.
- It sends with a change every wrapped key that it holds for it, and its sealed recipe, if it holds that.
- Blobs move in the next phase, as with blobs apart ([Sync](sync.md#3-syncing)): the replica asks for none with `[9]`, not even with an empty one, as the blobs move in the next phase anyway; and to each `[9, log, sealed hashes]` of the relay's it answers `[6, log]` alone, and notes what the relay asked for. The relay asks, among the blobs of the log for which it holds a wrapped key, for those that it lacks; as in a sync, its answer to `[10, log]` may ask for none.
- The replica puts no challenges to the relay, and the relay puts none to the replica.

After `[8]` and its answer, the connection goes on to the blobs.

### Blobs

The replica moves the blobs of each log synced, in the order of the logs, as the initiator of `nibkeep/blob/1` does, from its reads and offers ([Blobs](blob.md)), without a hello, with these differences:

- It offers the blobs that the relay asked for in the sync, those that it holds. It may offer others too, for which the relay holds a wrapped key in the log, to have the mailbox keep them for good, or as temporary files from now on (below). It reads those that it keeps and lacks ([Storage policies](policies.md#6-what-a-replica-keeps)), among those for which it holds a wrapped key in the log.
- An offer is `[sealed hash, size, kept]`, where `kept` is `true` for a blob that the mailbox is to keep, and `false` for a temporary one, as the mailbox's record says ([Identity](identity.md#12-mailboxes)). An offer without `kept` breaks the protocol here, as one with it does between replicas.
- The relay takes a blob that it asked for, with room for it (section 5), from the offset of the part that it holds.
- Of a blob that it holds whole, the offset that it answers is the blob's size, so no bytes follow. A temporary file offered with `true` is a kept file from then on. One offered with `false` counts as having come now. A kept file stays one, whatever the offer says.
- A temporary file that went, it takes again as it is offered, from offset 0.
- Of any other blob that it did not ask for, and of one that an order names or destroyed, it answers `null`.

The replica ends with `[9]`, the relay answers `[9]`, and the connection closes. A replica that has no blob to move sends `[9]` at once.

## 5. What a mailbox takes and keeps

**Logs.** An owner device adds a log, with the ID of its first change. The relay takes into the log only what a replica that may use it sends: an owner device, or a replica that the access list names. The relay never tells a replica that what it holds is valid, and replicas check everything they take from it as they would from a peer ([Log](log.md#2-accepting-changes)).

**The checks of a change.** The relay checks each change as a replica does ([Log](log.md#2-accepting-changes)), but without the space's keys, as its header alone allows: steps 1 to 7, with the log's first change as the change that founded the space, and once its parents are taken, that its timestamp is later than theirs, and that it purges or restores no change that it holds which governs the space. It does not check that the author may write to the space, as only the space's keys open the member list, nor that what a purge or a restore names is among its ancestors, as a walk of a long log for each purge would cost the relay much and the sender little. So it keeps changes that replicas refuse, such as an outsider's, a purge of what it does not build on, and their descendants. It never decides whether a change counts, and never acts on a purge or a restore: it destroys only by an order (section 6). It drops a sealed payload whose hash is not the header's. A change that it rejects for good, with what builds on it, it does not take again.

**Waiting changes.** A change whose parents the relay does not hold yet waits, as on a replica, and is listed in its set. Each replica that may use the log has at most 10,000 changes waiting in it at once, counted as its upload limit is; a change that waits for 30 days is dropped, as is, so, one that waits for a change that the relay does not take.

**Wrapped keys.** The relay cannot tell a good wrapped key from a bad one. It keeps, for each change, the first wrapped key that each replica gave it, and a replica cannot replace its own. A change is complete once the relay holds its sealed payload and a key from the change's author or from an owner device. So one replica that sends wrong keys spoils no key of another's.

**Recipes.** The header of a change that has a recipe names it by a digest of the sealed recipe ([Log](log.md#1-changes)), so the relay checks a recipe as it checks a payload: it keeps the one that the header names, drops any other, and refuses one whose envelope is longer than 1 MiB and 64 bytes. It keeps it until an order destroys the change's payload or releases the recipe (section 6). What it does not hold for want of room leaves the change not complete, and a replica sends it again at a later sync.

**Wrapped record keys and wrapped blob keys** are kept as they come, as the relay cannot check them; their item IDs hold their bytes, so a wrong one hides no other. **Pages of accounts** are kept as a replica keeps them ([Log](log.md#11-accounts-of-copies)), the latest of each author and page, but for whether their author counts, which only the space's keys tell.

**Blobs.** The relay asks for the blobs of a log for which it holds a wrapped key, and keeps one whose bytes have its sealed hash, as a replica does, in parts while it comes ([Blobs](blob.md#4-parts-that-stop)). A part goes on only from its end, so no transfer cuts another's. A blob is a *kept file* or a *temporary file* as the replica whose transfer completed it labelled it, and its size is that of the bytes with its hash. A kept file stays until an order releases it. A temporary file goes 30 days after it came, or earlier where the mailbox needs room for what it takes, the oldest first. Once it went, the relay asks for it no more, and takes it again only where a replica offers it (section 4). A temporary file that an offer makes a kept one counts against the upload limit of the replica that offers it, as if it had sent the bytes, so that no replica fills a mailbox for good by labels alone; over its limit, the relay answers `null`. So a large file that is edited each day by recipes that name one blob is sent once in 30 days at most, and not with each edit.

**The storage limit.** A mailbox holds at most its plan's storage limit, in bytes: the changes, payloads, recipes, keys, pages and blobs of every log, including waiting changes and parts, but not what is in the wait time. Where something would not fit, the relay first deletes temporary files, the oldest first, as the bytes that it takes come, and never for what it does not take; then it takes no more sealed payloads, recipes, blobs or pages, but still takes a change's header and wrapped keys, which take little room, as a replica with a full disk does ([Sync](sync.md#3-syncing)). These take the mailbox over its limit by an eighth of it at most, or by 1 MiB where that is more; then it takes none of them either, and a replica offers them again at its next sync.

**The upload limit.** Each replica may upload at most so many bytes in a day, as the relay's operator sets it, counted from the relay's midnight in UTC: every header that it sends, whether the relay takes it or not, as the relay keeps the IDs of those that it rejects, and notes for which changes a replica needs no recipe, and the payloads, recipes, keys, pages and blobs that the relay takes. A blob's bytes count as they come, on the day they come, whatever other connections the replica holds. What would take it over the limit, the relay does not take that day, headers included, so that no replica uploads more in a day (section 9). A key that a listed replica added to an access list (`[23]`) counts against the limit of the replica that added it, and so do the changes that it leaves waiting. A replica that is an owner device or on an access list counts against its own limit, in every log. All replicas together upload to a mailbox at most 8 times the limit of one in a day, whatever keys the access lists name in it: past that, the relay takes no more from any until its next midnight, as from a replica at its own limit.

**Owner devices and access lists.** The first owner device is the replica that opened the mailbox. An owner device sets the owner devices, and each log's access list, as [Sync](sync.md#8-mailboxes) says. A replica that a log's access list names may add one key to it (`[23]`), as for a new device of its user: the key may use the log until an owner device next sets the log's list, which then names it or not.

**The age of owner devices.** Each owner device is older there than those that became one after it. A set of the owner devices (`[22]`) leaves those that it names again in their order, and puts those new to it after them, in the order in which it names them. A device can give up its own age, and no other's: where a set names the device that sends it after one that is new to the set or younger than it, that device counts as new to the set, at the place where the set names it. So a phone that opened a mailbox puts an older computer of its user before itself.

**Removed keys.** A key that a set of the owner devices (`[22]`) or of a log's access list (`[21]`) no longer names is *removed*, at once: in the mailbox, or in that log, the relay takes nothing more that it sends, and refuses its orders, sets, added keys, passes and whatever else changes the mailbox; it renews no plan; the relay forwards for its endpoint no more on its account (section 7), and ends what it forwarded for it; and the keys that it added (`[23]`) go, but in a log whose list still names it. A change that only it gave a wrapped key is not complete any more, unless it is the change's author. Until the wait time has passed (section 6), the key may still say hello, read the state, take what the mailbox holds, and object to orders, so that an owner device that turned against its user cannot destroy, unseen, what the devices that it removed still keep it from destroying; then the relay forgets the key. The state lists it meanwhile, with the key that removed it.

A set by an owner device that names a removed key again makes it what it was, owner devices at their age. A removed key does not come back by itself, with one exception. An owner device may remove another that is older, as a person's new phone does with a stolen computer, or a stolen phone with the person's computer, and the relay cannot tell one from the other. So a removed owner device that is older than the one that removed it may set the owner devices (`[22]`), which takes it back at its age where it names itself, and removes those that it does not name. Of two owner devices that remove each other, the older so stays, as the log decides between two replicas that revoke each other ([Log](log.md#8-which-changes-count)). This ends once an owner device that is older than the removed one sets the owner devices without naming it: the removal is that device's from then on, so the removed one may set them no more, and the relay forgets it when it would have. A person whose oldest owner device was stolen, or whose only one, gets a new mailbox from the relay's operator.

A mailbox keeps at most 64 removed owner devices, and each log 256 keys removed from its list; beyond those, it forgets the youngest at once, or those that joined the list last.

## 6. Destroy orders

The relay destroys what a log holds only by an order of an owner device, and only after the wait time, by its own clock. No replica can make the wait time shorter than the relay's, which only the relay's operator can shorten, for the whole relay; and an owner device that shortens a mailbox's own (`[28]`) does so only once the wait time before has passed.

**Orders.**

| Order | Meaning |
| --- | --- |
| `[1, log, change]` | A purge: destroy what the change, a purge that the log holds as accepted, names in its purges: the sealed payloads, recipes and wrapped keys of the changes, the wrapped record keys of the statements, and the blobs and wrapped blob keys of the sealed hashes |
| `[2, log, items]` | Bad items: destroy the items whose item IDs ([Sync](sync.md#3-syncing)) the array names, 1 to 1,024 of them, among those that the log holds: data that replicas refused, such as a change of a key that the space does not list, with what builds on it |
| `[3, log, sealed hashes]` | Release kept files: the blobs, 1 to 1,024 of them, become temporary files once the wait time ends, and then go as temporary files do (section 5): at once, if they came 30 days before or more |
| `[4, log]` | Remove a log: destroy all it holds |
| `[5]` | Close the mailbox: destroy all it holds, and the mailbox |
| `[6, log, changes]` | Release recipes: destroy the sealed recipes of the changes, 1 to 1,024 of them, those that the mailbox holds, and keep the rest of each. Such a change is complete without its recipe once the wait time ends |

**The wait.** From the order on, the relay no longer lists or sends what the order names, and takes it from no replica again; but it keeps it. An order of bad items hides what builds on the changes it names too, and the relay takes no change whose parent it hides; one that waits for such a parent is dropped as waiting changes are (section 5). An order that releases kept files or recipes hides nothing. Once the wait time has passed since the order was made, or since its objections were last lifted, it destroys it, unless the order was cancelled or is stopped. A mailbox ordered closed lists, sends and takes nothing once its order is made, and gives no guest pass; replicas that may use it still say hello, to read the state and object, and its owner devices can cancel the order. They can also still set the owner devices, the access lists and the recovery file, and listed replicas add keys (`[21]` to `[23]`, `[30]`), as a device's upkeep sets them before it cancels; so too in a log whose removal is ordered. Once it destroyed them, it keeps the IDs of the changes whose payloads and keys a purge or an order of bad items destroyed, those of the changes whose recipes an order released, the IDs of the statements whose record keys a purge destroyed, and the item IDs and sealed hashes of the rest, and takes them from no replica again, so that a replica that has not heard of the purge yet does not bring them back; it forgets those of a log that it removed, or of a mailbox that it closed.

**Objections.** Each replica that may use the order's log, or any replica that may use the mailbox for an order of kind 5, reads the open orders in the state (section 4), and may object (`[26]`). An objection stops the order: nothing is destroyed while it stands. An owner device either cancels the order, which lists and sends what it names again, or lifts its objections (`[27]`), which opens it again with the wait time from then on. A replica may object again.

The wait time applies alike to a purge, to a kept file or a recipe that is released, to a log that is removed and to a mailbox that is closed.

## 7. Guest passes

A replica that the hello answered may ask for a guest pass (`[29]`): 16 random bytes, which work once, for one hour. A mailbox has at most 16 passes that have not expired at once, whether presented or not; a 17th ask gets `[0, 3]`. A new device presents the pass to the relay's endpoint (`[3, pass]`). The relay then forwards for that device's endpoint for an hour, even where it forwards only for those listed ([technical design](../Technical-design.md#107-relays)). A pass that a mailbox gave before its plan ended, or before it was ordered closed, still works until it expires. One that was presented, or that expired, works no more, and one that nobody presented goes once the key that asked for it stands neither among the owner devices nor in any log of the mailbox, on its access list or as a key that a listed replica added (section 5).

A link to pair a device or to invite someone ([Sync](sync.md#2-pairing)) may carry a pass in the parameter `guest`: the relay's endpoint ID in z-base-32, `@`, the host and port of its endpoint, `/`, and the pass in base64url without padding. A device that reads one presents the pass before it connects through the relay that the link names.

**Whom the relay forwards for.** A relay that forwards only for those listed also forwards for the endpoints of the replicas that its mailboxes' owner devices and access lists name, as each last proved its key by a hello, but for removed keys (section 5), of the mailboxes whose plans forward and have not ended (section 3), and for the endpoints that presented a pass in the last hour. It looks at that again while such an endpoint is connected, every ten seconds at least, and lets go of one that it no longer forwards for. While it cannot tell, as when its store does not read, it lets no new endpoint in by this, and lets none go.

## 8. Recovery through a mailbox

A person who lost every device, and kept a recovery code, can bring the library back from the mailbox ([Identity](identity.md#11-recovery-codes)). The new device holds no key that the mailbox knows; it holds the code, from which it derives the recovery key ([Cryptography](crypto.md#8-recovery-codes)). So the mailbox keeps the recovery file, and the IDs of the recovery keys that open it, as an owner device last set them (`[30]`).

The relay takes a file for a recovery key only as its code signed it, so that nobody has the code find a mailbox that is not its person's. No device keeps the code, so the code signs, once, as it is named, a *file key*, an Ed25519 key whose secret every device of the person's derives ([Identity](identity.md#11-recovery-codes)). A request names each recovery key as a short key ([Cryptography](crypto.md#4-signatures)), with its file key, the recovery key's Ed25519 signature, with the context `nibkeep 2026-12 recovery file key`, of `[file key]`, and the file key's signature, with the context `nibkeep 2026-12 recovery file`, of `[relay's endpoint ID, mailbox, file hash]`, where `file hash` is the BLAKE3 hash of the file. So what a device signed for one mailbox sets no other, nor the same one on another relay. The relay ends with `[0, 2]` a request in which one of these signatures does not check, and one that sets a file in a mailbox that takes nothing, as its plan ended or keeps nothing. Such a mailbox still lets an owner device take its file away.

The relay keeps with each recovery key the owner device that set it first; a later file that names the key again leaves it so, while that device may set the owner devices (section 5). A recovery key goes, once neither that device nor the one that set the file may do so, as when an older owner device removed both, or the relay forgot them: a removed device could hold the key, and come back by it. Where only the device that set the file may, the key counts as its own from then on. The file goes with its last key. An owner device sets the file anew at its next sync where its keys are not those of the codes that stand, or a removed device set it. The file holds no secret that the relay could open, and the relay reads nothing of it. What the mailbox keeps of them counts against no limit.

**Finding the mailbox.** The new device connects to the relay's endpoint, which the person has from the recovery sheet or from the relay's operator, as a link: `nibkeep:recover/ENDPOINT?at=ENTRY`, with `ENDPOINT` and `ENTRY` as in a mailbox's link (section 3). It holds no secret and names no mailbox. The device sends `[4, recovery key, recovery signature]`: the recovery key as a short key ([Cryptography](crypto.md#4-signatures)), and its Ed25519 signature, with the context `nibkeep 2026-12 recovery hello`, of `[binding, own endpoint ID, relay's endpoint ID]`. The relay answers `[4, mailboxes]`: `[mailbox, file]` for each mailbox that keeps the recovery key's ID, the one opened last first, at most 16 of them; or `[0, 2]` if none does or the signature does not check. The connection then ends.

**Becoming an owner device.** The new device then makes its keys, and sends `[5, key, signature, recovery key, recovery signature, mailbox]` in a connection of its own: its own short key and signature as in `[1]`, and the recovery key with its signature, with the context `nibkeep 2026-12 recovery join`, of `[binding, own endpoint ID, relay's endpoint ID, key ID, mailbox]`, where `key ID` is the ID of the device's own key. Where the mailbox keeps the recovery key's ID, the relay makes the device's key an owner device, the youngest, or leaves it as it is if it is one; one that was removed it takes back, as the youngest. It answers as to `[1]`, and the connection goes on as after one. It ends with `[0, 2]` one whose signatures do not check or whose recovery key the mailbox does not keep, and with `[0, 3]` one to a mailbox with 64 owner devices. Neither the plan's end nor an order to close the mailbox keeps a device from this.

A device that sends `[5]` again while it has the code does the same again, which takes it back if another owner device removed it meanwhile, as one that does not know it yet.

**Who used a code.** The relay notes each key that a code opened the mailbox for, also one that was an owner device already, with the recovery key and when it last did, for 30 days, the last 16 of them, and shows them to the owner devices in the state. No request takes a note away. So a person whose code someone else found learns that it was used.

## 9. What a relay can do

A relay holds no key of a space, so it cannot read or forge a change, a payload, a key or a blob: what it sends is what replicas made, or is refused. A relay that lies can still:

- withhold what it holds, or send it late, so that replicas that sync only through it lag;
- list a log that nobody put in the mailbox, whose ID it knows, and learn from the sync whether the replica holds it, and which changes, keys and pages the replica lacks or holds, by their items, but nothing of what they hold, as the replica only takes from such a log ([Sync](sync.md#8-mailboxes));
- send what it holds to anyone, sealed;
- keep what it should destroy, or destroy what it should keep.

So replicas never take a relay's word for what is valid, and never delete a copy of their own because a mailbox holds one. A replica that gets from a mailbox what the relay's own checks drop (section 5), a change of another log or a payload that is not its change's, ends the sync there, keeping what came before, and reports the sync with that mailbox as failed; what a relay may hold, such as an outsider's change, it refuses as from a peer, and goes on. A replica on an access list that turned against its user can send what an outsider could, at most its upload limit in a day: changes that replicas refuse, wrong keys that spoil no other replica's key, changes that wait, objections that keep data, and passes. A removed key can do none of this but object and take what is there, sealed, until the wait time has passed. An owner device that turned against its user can also make orders, which the wait time holds, and which replicas object to where their own logs disagree ([Sync](sync.md#8-mailboxes)); shorten the wait time, which the wait time holds too; take away the recovery file, or put one there that opens nothing, until another owner device puts it back; and remove the other keys from the owner devices and the access lists. Those older than it take themselves back, and then remove it; the younger ones, and the replicas on access lists, can read and object meanwhile, until an older owner device names them again.

Who has a recovery code that the mailbox keeps, and knows the relay, has all that the mailbox holds of the code's library, and can open what the code opens. So a person whose code may have been seen revokes it, and the owner devices take it off the mailbox as they learn of that ([Identity](identity.md#11-recovery-codes)).
