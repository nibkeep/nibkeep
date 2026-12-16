# Mailboxes

- **Version:** 2

Version 2 gives each mailbox a plan, which its token sets and a newer token renews: its storage limit, whether the relay forwards for its replicas, and when it ends (section 3). Tokens may be signed by keys that the relay's operator trusts, besides the relay's own. Its tokens and its state are of another form than version 1's, which no release had, so the protocol keeps its name.

This specification describes mailboxes: stores on a relay, which hold no keys, where replicas leave the sealed changes and blobs of their spaces for each other, so that replicas that are never online at the same time still sync. It gives the protocol `nibkeep/mailbox/1`, what a mailbox takes and keeps, and what it destroys and when. What replicas do with a mailbox is in [Sync](sync.md#8-mailboxes), and where a space names its mailbox is in [Identity](identity.md#12-mailboxes). The [technical design](../Technical-design.md#109-mailboxes) gives the reasons for the choices. Structures are canonical CBOR ([Encoding](encoding.md)); keys, signatures and sealed messages are those of [Cryptography](crypto.md).

## 1. Terms

| Term | Meaning |
| --- | --- |
| Relay | A server that runs `nibrelay`. It holds no key of a space, and opens no change ([technical design](../Technical-design.md#107-relays)) |
| Mailbox | A store on a relay that belongs to one user, its *owner*. It holds logs |
| Mailbox ID | An identifier ([Encoding](encoding.md#2-identifiers)) that the relay draws for the mailbox |
| Log | The changes of one space or group in a mailbox, with their sealed payloads, wrapped keys and blobs, and the pages of accounts of copies. A log is named by its space's or group's ID |
| Owner device | A replica of the owner's, named by the ID of its key ([Cryptography](crypto.md#4-signatures)). Owner devices control the mailbox |
| Access list | The IDs of the keys of the replicas that may use one log of a mailbox, besides the owner devices |
| Item | A thing that a log holds, as a sync reconciles it ([Sync](sync.md#3-syncing)): a change, a wrapped record key, a wrapped blob key or a page of an account. Sealed blobs are apart |
| Destroy order | An owner device's message that tells the mailbox to destroy items or blobs |
| Wait time | How long a mailbox keeps what an order destroys, from the order on: 30 days unless the relay's operator sets it otherwise |
| Kept file, temporary file | A blob that the mailbox keeps until an order releases it, or for 30 days at most |
| Token | Signed data that opens a mailbox, or renews its plan |
| Issuer | The key that signs a token: the relay's endpoint key, or one that the relay's operator trusts |
| Plan | What a mailbox may use: its storage limit, whether the relay forwards for its replicas, and when it ends, as its latest token sets them |
| Guest pass | A code that lets one new device use the relay's forwarding for an hour |

## 2. The mailbox endpoint

A relay that keeps mailboxes runs an iroh endpoint of its own, apart from the ports that forward ([technical design](../Technical-design.md#107-relays)). Its endpoint key is a random Ed25519 key that the relay makes the first time it starts, and keeps. Its public key, the relay's *endpoint ID*, names the relay in the records of mailboxes ([Identity](identity.md#12-mailboxes)), in links and in tokens. The relay takes connections at one UDP port, 53340 unless its operator sets another, on every address of the server.

Connections are those between replicas ([Sync](sync.md#1-connections)): QUIC with TLS 1.3, whose only key exchange is X25519MLKEM768, where TLS proves the relay's endpoint key and the replica's. A replica connects to the relay's endpoint ID at the host and port that the mailbox's record names, as to a peer's addresses, and through no relay. The endpoint speaks one protocol, named by its ALPN, `nibkeep/mailbox/1`. Its framing, its binding, its waits, its limits on connections that wait for their first message, and its reasons for an end, `[0, reason]`, are those of a sync ([Sync](sync.md#1-connections)).

The relay answers at most 64 connections at once, at most 2 from one endpoint, and, once a hello proved the replica's key (section 4), at most 4 of one key, whatever its endpoints. It ends others with `[0, 3]` (busy).

## 3. Tokens and links

A mailbox is opened with a *token*, which an issuer signs and the person who is to own the mailbox gets as a link. The token is the canonical encoding of `[2, issuer, mailbox, serial, storage, forwards, until, ends, signature]`:

| Item | Content |
| --- | --- |
| `2` | The token's version |
| `issuer` | The public Ed25519 key, 32 bytes, that signs the token: the relay's endpoint key, or a key that the relay's operator lists as an issuer |
| `mailbox` | The mailbox ID, which the issuer draws for a new mailbox |
| `serial` | A number that orders the issuer's tokens for the mailbox: a later token has a higher one |
| `storage` | The mailbox's storage limit, in bytes |
| `forwards` | `true` if the relay forwards for the mailbox's replicas where it forwards only for those listed (section 7) |
| `until` | The milliseconds since 1970 after which the token works no more |
| `ends` | The milliseconds since 1970 at which the mailbox's plan ends, or `null` for a plan without end |
| `signature` | An Ed25519 signature ([Cryptography](crypto.md#4-signatures)) by the issuer, with the context `nibkeep 2026-12 mailbox token`, of the canonical encoding of `[2, issuer, mailbox, serial, storage, forwards, until, ends]` |

The link is `nibkeep:mailbox/ENDPOINT?at=ENTRY&token=TOKEN`: `ENDPOINT` is the relay's endpoint ID in z-base-32, in lowercase, as in a pairing link ([Sync](sync.md#2-pairing)); `ENTRY` is the host and port of the relay's endpoint, an address as a replica states one ([Sync](sync.md#1-connections)), percent-encoded where a URI's query needs it; `TOKEN` is the token in base64url without padding. A reader skips other parameters.

**Which tokens work.** The relay takes a token whose issuer is its own endpoint key or one that its operator lists, whose signature checks, whose time `until` has not passed, and whose plan has not ended. Its operator may list keys of a service that sells plans, which signs tokens for the people who pay, so that the relay checks a token by itself and the service sees no connection.

**Opening.** A token is a secret until it is used: whoever presents it first becomes the mailbox's owner. A token for a mailbox that the relay does not keep, and did not close, opens it for the replica that presents it, which becomes its first owner device. The mailbox's plan is then the token's: its storage limit, whether the relay forwards for its replicas, and its end; the relay keeps the token's issuer and serial with the plan.

**Renewing.** A token for a mailbox that the relay keeps works for an owner device of that mailbox, if its issuer is the plan's: the relay answers it as a hello to the mailbox, so that an answer that was lost costs nothing; and if its serial is higher than the plan's, the plan takes the token's storage limit, forwarding and end, and its serial. It refuses the token to any other replica. The relay's operator can also give the relay tokens, as a service that sells plans sends its relays the new ones; they renew by the same rule, and so does a token that comes once a plan ended, until the relay destroys the mailbox. The operator can also set a mailbox's plan directly.

**The end of a plan.** Once a plan's end has passed, by the relay's clock, the mailbox takes nothing in a sync: no change, key, page or blob, and it asks for no blob. The relay forwards for none of its replicas on its account (section 7), and the mailbox gives no guest pass. Replicas that may use it still say hello, read its state, take what it holds, set owner devices and access lists, make, cancel and lift orders, and object. Once the relay's own wait time has passed since the plan's end, the relay destroys the mailbox, as an order to close it does, unless a token renewed the plan before. The mailbox's own wait time, which owner devices may set longer, does not put this off: it holds back their orders, and the plan's end is the relay's.

## 4. Messages

The replica connects and speaks first; the relay answers. The connection has four phases, in order: the hello, requests, a sync of logs, and blobs. In each phase, the messages are those that the phase names, and each is read as its phase says: a kind may mean one thing in one phase and another in the next, as `[2]`, `[8]` and `[9]` do.

### The hello

The replica's first message is one of:

| Message | Meaning |
| --- | --- |
| `[1, key, signature, mailbox]` | A hello to a mailbox: the replica's short key, and its Ed25519 signature, as in a sync's hello ([Sync](sync.md#3-syncing)), with the context `nibkeep sync hello`, of `[binding, own endpoint ID, relay's endpoint ID]`; and the mailbox ID |
| `[2, key, signature, token]` | A hello that opens a mailbox or renews its plan: as above, with the token in place of the mailbox ID, as a byte string that holds its canonical encoding (section 3) |
| `[3, pass]` | A guest pass, 16 bytes (section 7) |

The relay checks the signature. It answers a hello with `[1, mailbox, owner, logs]`: the mailbox ID; `owner`, `true` if the ID of the replica's key is an owner device's; and `logs`, the sorted IDs of the logs that the replica may use: every log for an owner device, and for another replica those whose access list names its key, or to which a listed replica added it (`[23]`). It ends with `[0, 2]` (refused) a hello whose signature does not check, to a mailbox that it does not keep, from a replica that is neither an owner device nor on an access list there, and a token that does not work for the replica (section 3). The replica proves its key by the signature and its endpoint by TLS, so the relay knows which endpoint ID a key uses.

It answers a guest pass with `[3, until]`, the milliseconds since 1970 until which it forwards for the endpoint that presented it, or `[0, 2]`. The connection then ends.

### Requests

After the answer to its hello, the replica sends requests, one at a time, and the relay answers each before the next. A request that the replica may not make, as one that only owner devices make, gets `[0, 2]`, and the connection ends. One that breaks a limit below breaks the protocol, as does a list of keys, items or hashes that is not sorted or repeats one. A number in `[25]`, `[26]` or `[27]` that names no open or stopped order changes nothing, and gets the same answer, as does `[27]` for an order that is open.

| Request | Who | Answer | Meaning |
| --- | --- | --- | --- |
| `[20]` | Any | `[20, state]` | Reads the mailbox's state (below) |
| `[21, log, first, list]` | Owner | `[21]` | Adds a log with the ID of its first change, `first`, or sets the access list of one that the mailbox holds, whose first change must then be `first`. `list` is the sorted IDs of keys, at most 256; a key that it no longer names leaves once the wait time has passed (section 5). A mailbox holds at most 256 logs |
| `[22, owners]` | Owner | `[22]` | Sets the owner devices: the sorted IDs of keys, 1 to 64 of them; a key that it no longer names leaves once the wait time has passed (section 5) |
| `[23, log, key]` | Listed | `[23]` | Adds the ID of one key to the log's access list until an owner device next sets that list (section 5). Only an owner device or a replica that the list itself names adds one; a replica whose key was added adds none, and gets `[0, 2]`. A replica has one such key at a time in a log: a second replaces the first. A log holds at most 320 such keys; beyond them, as while keys leave, a replica that added none there gets `[0, 3]` |
| `[24, order]` | Owner | `[24, number]` | A destroy order (section 6), and the number that the mailbox gives it; `null` for an order that names a log, a change or a blob that the mailbox does not hold, or a change that is not a purge, which it does not take, and while the mailbox holds 64 orders open or stopped. An order that the mailbox holds already, open or stopped, gets that order's number |
| `[25, number]` | Owner | `[25]` | Cancels an open or stopped order |
| `[26, number]` | Listed | `[26]` | Objects to an open order on a log that the replica may use, which stops it (section 6) |
| `[27, number]` | Owner | `[27]` | Lifts the objections to a stopped order, which opens it again |
| `[28, days]` | Owner | `[28]` | Sets the mailbox's wait time in days: from the relay's wait time to 365. A longer one holds at once, a shorter one once the wait time before it has passed since the request |
| `[29]` | Any | `[29, pass, until]` | A guest pass, 16 random bytes, and when it expires (section 7). A mailbox ordered closed gives none, nor does one whose plan does not forward or has ended (section 3): it answers `[0, 2]` |
| `[2, logs]` | Any | `[2, logs]` | Begins the sync of logs: as a sync's spaces ([Sync](sync.md#3-syncing)), the sorted IDs of logs that the replica syncs, at most 256, and the relay's answer, those of them that it holds and the replica may use; it passes over the others |
| `[8]` | Any | `[8]` | Ends without a sync. The connection closes |

*Any* is a replica that the hello answered, *Owner* an owner device, *Listed* a replica that may use the log named: an owner device, or one that the log's access list names.

**The state** is `[storage, used, wait, upload, uploaded, owners, logs, orders, leaving, forwards, ends, destroys]`:

| Item | Content |
| --- | --- |
| `storage` | The storage limit, in bytes |
| `used` | The bytes that the mailbox holds, but those in the wait time (section 6) |
| `wait` | The wait time, in days |
| `upload` | How many bytes each replica may upload in a day (section 5) |
| `uploaded` | How many it uploaded since the relay's last midnight, in UTC, counted for this replica (section 5) |
| `owners` | The sorted IDs of the owner devices' keys, as the last `[22]` named them; empty for a replica that is not one |
| `logs` | For each log that the replica may use, `[log, first, list, added, leaving]`: its ID, the ID of its first change, its access list as the last `[21]` named it, the keys that listed replicas added (`[23]`) as `[key, by]`, sorted, and the keys leaving its list, as `leaving` below |
| `orders` | For each order that is open or stopped on a log that the replica may use, or on the mailbox: `[number, order, by, made, due, objections]`, where `by` is the ID of the key that made it, `made` when, `due` when the mailbox destroys what it names, or `null` while it is stopped, and `objections` the IDs of the keys that objected, sorted, at most 256: later objections stop the order too, but are not listed |
| `leaving` | The keys leaving the owner devices (section 5), as `[key, until]`: the key's ID and when it leaves, sorted by the IDs, at most 64; empty for a replica that is not an owner device |
| `forwards` | Whether the plan has the relay forward for the mailbox's replicas (section 3) |
| `ends` | When the plan ends, in milliseconds since 1970, or `null` for a plan without end |
| `destroys` | `null` while the plan runs; once it ended, when the relay destroys the mailbox, unless a token renews the plan before (section 3) |

### The sync of logs

From `[2, logs]` on, the replica syncs the logs as a sync's initiator does, and the relay answers as its responder, as section 3 of [Sync](sync.md#3-syncing) says from "Spaces" to "Ending", where the space is the log, with these differences:

- The relay holds no account of copies of its own. It brings none up to date, and lists none in its set; it lists the pages that replicas gave it, as it keeps them.
- Its set lists the changes that it holds, accepted or waiting (section 5), but none that an order hides (section 6). A change is `complete` there if the relay holds its sealed payload and a wrapped key that the change's author or an owner device gave it (section 5).
- It sends with a change every wrapped key that it holds for it.
- Blobs move in the next phase, as with blobs apart ([Sync](sync.md#3-syncing)): the replica asks for none with `[9]`, not even with an empty one, as the blobs move in the next phase anyway; and to each `[9, log, sealed hashes]` of the relay's it answers `[6, log]` alone, and notes what the relay asked for. The relay asks, among the blobs of the log for which it holds a wrapped key, for those that it lacks; as in a sync, its answer to `[10, log]` may ask for none.
- The replica puts no challenges to the relay, and the relay puts none to the replica.

After `[8]` and its answer, the connection goes on to the blobs.

### Blobs

The replica moves the blobs of each log synced, in the order of the logs, as the initiator of `nibkeep/blob/1` does, from its reads and offers ([Blobs](blob.md)), without a hello, with these differences:

- It offers the blobs that the relay asked for in the sync, those that it holds; and reads those that it keeps and lacks ([Storage policies](policies.md#6-what-a-replica-keeps)), among those for which it holds a wrapped key in the log.
- An offer is `[sealed hash, size, kept]`, where `kept` is `true` for a blob that the mailbox is to keep, and `false` for a temporary one, as the mailbox's record says ([Identity](identity.md#12-mailboxes)). An offer without `kept` breaks the protocol here, as one with it does between replicas.
- The relay takes a blob that it asked for, with room for it (section 5), from the offset of the part that it holds.

The replica ends with `[9]`, the relay answers `[9]`, and the connection closes. A replica that has no blob to move sends `[9]` at once.

## 5. What a mailbox takes and keeps

**Logs.** An owner device adds a log, with the ID of its first change. The relay takes into the log only what a replica that may use it sends: an owner device, or a replica that the access list names. The relay never tells a replica that what it holds is valid, and replicas check everything they take from it as they would from a peer ([Log](log.md#2-accepting-changes)).

**The checks of a change.** The relay checks each change as a replica does ([Log](log.md#2-accepting-changes)), but without the space's keys, as its header alone allows: steps 1 to 7, with the log's first change as the change that founded the space, and once its parents are taken, that its timestamp is later than theirs, and that it purges or restores no change that it holds which governs the space. It does not check that the author may write to the space, as only the space's keys open the member list, nor that what a purge or a restore names is among its ancestors, as a walk of a long log for each purge would cost the relay much and the sender little. So it keeps changes that replicas refuse, such as an outsider's, a purge of what it does not build on, and their descendants. It never decides whether a change counts, and never acts on a purge or a restore: it destroys only by an order (section 6). It drops a sealed payload whose hash is not the header's. A change that it rejects for good, with what builds on it, it does not take again.

**Waiting changes.** A change whose parents the relay does not hold yet waits, as on a replica, and is listed in its set. Each replica that may use the log has at most 10,000 changes waiting in it at once, counted as its upload limit is; a change that waits for 30 days is dropped, as is, so, one that waits for a change that the relay does not take.

**Wrapped keys.** The relay cannot tell a good wrapped key from a bad one. It keeps, for each change, the first wrapped key that each replica gave it, and a replica cannot replace its own. A change is complete once the relay holds its sealed payload and a key from the change's author or from an owner device. So one replica that sends wrong keys spoils no key of another's.

**Wrapped record keys and wrapped blob keys** are kept as they come, as the relay cannot check them; their item IDs hold their bytes, so a wrong one hides no other. **Pages of accounts** are kept as a replica keeps them ([Log](log.md#11-accounts-of-copies)), the latest of each author and page, but for whether their author counts, which only the space's keys tell.

**Blobs.** The relay asks for the blobs of a log for which it holds a wrapped key, and keeps one whose bytes have its sealed hash, as a replica does, in parts while it comes ([Blobs](blob.md#4-parts-that-stop)). A part goes on only from its end, so no transfer cuts another's. A blob is a *kept file* or a *temporary file* as the replica whose transfer completed it labelled it, and its size is that of the bytes with its hash. A kept file stays until an order releases it. A temporary file goes 30 days after it came, or earlier where the mailbox needs room for what it takes, the oldest first. Once it went, the relay asks for it no more, and takes it again only as a kept file.

**The storage limit.** A mailbox holds at most its plan's storage limit, in bytes: the changes, payloads, keys, pages and blobs of every log, including waiting changes and parts, but not what is in the wait time. Where something would not fit, the relay first deletes temporary files, the oldest first, as the bytes that it takes come, and never for what it does not take; then it takes no more sealed payloads, blobs or pages, but still takes a change's header and wrapped keys, which take little room, as a replica with a full disk does ([Sync](sync.md#3-syncing)).

**The upload limit.** Each replica may upload at most so many bytes in a day, as the relay's operator sets it, counted from the relay's midnight in UTC: every header that it sends, whether the relay takes it or not, as the relay keeps the IDs of those that it rejects, and the payloads, keys, pages and blobs that the relay takes. A blob's bytes count as they come, on the day they come, whatever other connections the replica holds. What would take it over the limit, the relay does not take that day, headers included, so that no replica uploads more in a day (section 8). A key that a listed replica added to an access list (`[23]`) counts against the limit of the replica that added it, and so do the changes that it leaves waiting. A replica that is an owner device or on an access list counts against its own limit, in every log.

**Owner devices and access lists.** The first owner device is the replica that opened the mailbox. An owner device sets the owner devices, and each log's access list, as [Sync](sync.md#8-mailboxes) says. A replica that a log's access list names may add one key to it (`[23]`), as for a new device of its user: the key may use the log until an owner device next sets the log's list, which then names it or not.

**Keys that leave.** A key that a set of the owner devices (`[22]`) or of a log's access list (`[21]`) no longer names leaves once the wait time has passed (section 6): until then it may do all that it did, and the state lists it as leaving, with when. A set that names it again keeps it. So an owner device that turned against its user cannot take the others off before they see it, object and cancel. A mailbox has at most 64 owner devices leaving at once, and each log 256 keys leaving its list; beyond those, the keys that became owner devices or joined the list last leave at once. Once a key left, the keys that it added (`[23]`) go too, but in a log whose list still names it.

## 6. Destroy orders

The relay destroys what a log holds only by an order of an owner device, and only after the wait time, by its own clock. No replica can make the wait time shorter than the relay's, which only the relay's operator can shorten, for the whole relay; and an owner device that shortens a mailbox's own (`[28]`) does so only once the wait time before has passed.

**Orders.**

| Order | Meaning |
| --- | --- |
| `[1, log, change]` | A purge: destroy what the change, a purge that the log holds as accepted, names in its purges: the sealed payloads and wrapped keys of the changes, the wrapped record keys of the statements, and the blobs and wrapped blob keys of the sealed hashes |
| `[2, log, items]` | Bad items: destroy the items whose item IDs ([Sync](sync.md#3-syncing)) the array names, 1 to 1,024 of them, among those that the log holds: data that replicas refused, such as a change of a key that the space does not list, with what builds on it |
| `[3, log, sealed hashes]` | Release kept files: the blobs, 1 to 1,024 of them, become temporary files once the wait time ends, and then go as temporary files do (section 5): at once, if they came 30 days before or more |
| `[4, log]` | Remove a log: destroy all it holds |
| `[5]` | Close the mailbox: destroy all it holds, and the mailbox |

**The wait.** From the order on, the relay no longer lists or sends what the order names, and takes it from no replica again; but it keeps it. An order of bad items hides what builds on the changes it names too, and the relay takes no change whose parent it hides; one that waits for such a parent is dropped as waiting changes are (section 5). An order that releases kept files hides nothing. Once the wait time has passed since the order was made, or since its objections were last lifted, it destroys it, unless the order was cancelled or is stopped. A mailbox ordered closed lists, sends and takes nothing once its order is made, and gives no guest pass; replicas that may use it still say hello, to read the state and object, and its owner devices can cancel the order. They can also still set the owner devices and access lists, and listed replicas add keys (`[21]` to `[23]`), as a device's upkeep sets them before it cancels; so too in a log whose removal is ordered. Once it destroyed them, it keeps the IDs of the changes whose payloads and keys a purge or an order of bad items destroyed, the IDs of the statements whose record keys a purge destroyed, and the item IDs and sealed hashes of the rest, and takes them from no replica again, so that a replica that has not heard of the purge yet does not bring them back; it forgets those of a log that it removed, or of a mailbox that it closed.

**Objections.** Each replica that may use the order's log, or any replica that may use the mailbox for an order of kind 5, reads the open orders in the state (section 4), and may object (`[26]`). An objection stops the order: nothing is destroyed while it stands. An owner device either cancels the order, which lists and sends what it names again, or lifts its objections (`[27]`), which opens it again with the wait time from then on. A replica may object again.

The wait time applies alike to a purge, to a kept file that is released, to a log that is removed and to a mailbox that is closed.

## 7. Guest passes

A replica that the hello answered may ask for a guest pass (`[29]`): 16 random bytes, which work once, for one hour. A mailbox has at most 16 passes that have not expired at once, whether presented or not; a 17th ask gets `[0, 3]`. A new device presents the pass to the relay's endpoint (`[3, pass]`). The relay then forwards for that device's endpoint for an hour, even where it forwards only for those listed ([technical design](../Technical-design.md#107-relays)). A pass that was presented, or that expired, works no more.

A link to pair a device or to invite someone ([Sync](sync.md#2-pairing)) may carry a pass in the parameter `guest`: the relay's endpoint ID in z-base-32, `@`, the host and port of its endpoint, `/`, and the pass in base64url without padding. A device that reads one presents the pass before it connects through the relay that the link names.

**Whom the relay forwards for.** A relay that forwards only for those listed also forwards for the endpoints of the replicas that its mailboxes' owner devices and access lists name, as each last proved its key by a hello, of the mailboxes whose plans forward and have not ended (section 3), and for the endpoints that presented a pass in the last hour.

## 8. What a relay can do

A relay holds no key of a space, so it cannot read or forge a change, a payload, a key or a blob: what it sends is what replicas made, or is refused. A relay that lies can still:

- withhold what it holds, or send it late, so that replicas that sync only through it lag;
- send what it holds to anyone, sealed;
- keep what it should destroy, or destroy what it should keep.

So replicas never take a relay's word for what is valid, and never delete a copy of their own because a mailbox holds one. A replica that gets from a mailbox what the relay's own checks drop (section 5), a change of another log or a payload that is not its change's, ends the sync there, keeping what came before, and reports the sync with that mailbox as failed; what a relay may hold, such as an outsider's change, it refuses as from a peer, and goes on. A replica on an access list that turned against its user can send what an outsider could, at most its upload limit in a day: changes that replicas refuse, wrong keys that spoil no other replica's key, changes that wait, objections that keep data, and passes. An owner device that turned against its user can also make orders, which the wait time holds, and which replicas object to where their own logs disagree ([Sync](sync.md#8-mailboxes)); and take the other keys off the owner devices and the access lists, or shorten the wait time, which the wait time holds too, so that the others object and cancel meanwhile.
