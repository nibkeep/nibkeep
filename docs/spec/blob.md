# Blobs between replicas

- **Version:** 1

This specification describes `nibkeep/blob/1`, the protocol through which replicas move the sealed blobs of their spaces ([Cryptography](crypto.md#6-sealed-blobs)), and the parts of records of drafts ([Log](log.md#12-drafts)), apart from a sync: a replica reads a blob, or a part of it, from another, and gives another the blobs that it asked for. A transfer that stops, as when the connection is lost, goes on later from where it stopped. The [technical design](../Technical-design.md#108-files-between-replicas) gives the reasons for the choices. Structures are canonical CBOR ([Encoding](encoding.md)).

A replica speaks it on the endpoint where it syncs, beside `nibkeep/sync/4`, and with the same connections, waits and limits ([Sync](sync.md#1-connections)). Replicas use it after a sync, to move the blobs that the sync left out ([Sync](sync.md#3-syncing)).

## 1. Messages

The side that connects with the ALPN `nibkeep/blob/1` is the *initiator*, the other the *responder*. The initiator opens one bidirectional stream, and both send messages on it, framed as in a sync: a 4-byte big-endian length, then the canonical encoding of an array whose first item is the message's kind. A message is at most 16 MiB long. A side that receives a malformed message, or a kind it does not expect then, closes the connection.

| Message | Meaning |
| --- | --- |
| `[0, reason]` | The end, with a reason, as in a sync ([Sync](sync.md#1-connections)) |
| `[1, key, signature]` | A hello |
| `[2, space, reads]` | Reads of the space's sealed blobs: `reads` is an array of 1 to 1,024 `[sealed hash, offset, length]`, where `offset` is the first byte to read, and `length` how many, or `null` for all to the blob's end |
| `[3, sealed hash, size]` | One blob that follows: its whole size in bytes, then its bytes in messages `[7, bytes]`; `size` is `null` for a blob that does not follow |
| `[4, space]` | The end of the blobs that follow for one message of reads or offers |
| `[5, space, offers]` | Offers of the space's sealed blobs: `offers` is an array of 1 to 1,024 `[sealed hash, size]`, each size at least 1 |
| `[6, space, offsets]` | The answer to offers: for each, in their order, the offset from which the responder takes the blob, or `null` if it does not take it |
| `[7, bytes]` | Bytes of a blob, at most 1 MiB in one message, and at least 1 byte |
| `[8, space, kept]` | How many of the blobs that followed an answer to offers the responder kept |
| `[9]` | Done |

Only the initiator asks: it sends reads, offers and done, and the responder answers each in turn. It sends the next only once the answer to the last is complete.

**Hello.** The initiator sends `[1, key, signature]`, then the responder does, as the hello of a sync, without listings ([Sync](sync.md#3-syncing)): the replica's short key, and its Ed25519 signature with the context `nibkeep sync hello` of `[binding, own endpoint ID, peer's endpoint ID]`. The binding is of this connection, so a hello is good for no other connection, of either protocol. Each side checks the signature, and refuses (`[0, 2]`) a peer that is not a replica that it syncs with in any space ([Sync](sync.md#4-who-syncs)). A replica introduced by a recovery code syncs first.

**Who may ask.** A request names one space. The responder answers it only if the initiator is a replica of that space that it syncs with, and not a heard one ([Sync](sync.md#4-who-syncs)); and a read only if the space did not end the initiator's replica ([Sync](sync.md#3-syncing)). It answers every other read with `[3, sealed hash, null]`, and every other offer with `null`.

**Done.** The initiator sends `[9]`, the responder answers `[9]`, and the connection closes.

## 2. Reading

The initiator sends `[2, space, reads]`. The responder answers each read in its order: `[3, sealed hash, size]`, then the bytes from `offset`, `length` of them or all to the end, in messages `[7, bytes]` of at most 1 MiB each, in order. It sends no bytes where the offset is at the blob's end or past it, or `length` is 0. It answers `[3, sealed hash, null]` for a blob that it does not give: one that it does not hold, for which it holds no wrapped key in the space, or that it holds only as a damaged copy aside ([Storage](storage.md#3-blobs)). In the personal space, it also gives the parts of the records of drafts that it keeps, to a replica that it tells of drafts ([Log](log.md#12-drafts)). After the last read it sends `[4, space]`.

A blob's bytes are those of its file, whose BLAKE3 hash is its sealed hash ([Storage](storage.md#3-blobs)). A reader checks them only once it holds them all (section 4).

## 3. Offering

The initiator offers the sealed blobs that the responder asked for in a sync, those that it holds ([Sync](sync.md#3-syncing)). It sends `[5, space, offers]`, with each blob's whole size. The responder answers `[6, space, offsets]`. It takes a blob only if it would ask for it in a sync ([Storage policies](policies.md#6-what-a-replica-keeps)): it holds a wrapped key for it in the space, does not hold it, and keeps it. It takes none that its disk would have less than 1 GiB free after, counting the bytes it lacks, and none whose part another connection writes. A part of a record of drafts it takes if a record that it keeps names it with that size, it lacks it, and the same room stays. For a blob it takes, the offset is how many bytes of it it holds already (section 4), or 0.

The initiator then sends, for each blob taken, in the order of the offers, `[3, sealed hash, size]` and the bytes from the offset the responder named to the blob's end, in messages `[7, bytes]`; or `[3, sealed hash, null]` for one that it no longer holds. A blob whose offset is its size has no bytes to send. It ends with `[4, space]`. The responder answers `[8, space, kept]`, the number of blobs that it kept whole.

## 4. Parts that stop

A replica that receives a blob whole, from offset 0 or after a part it held, keeps it only if the bytes have its sealed hash. It then puts it in place as a blob that a sync brought, and records it as checked ([Sync](sync.md#3-syncing)).

A replica writes the bytes of a blob that it receives from offset 0, or after a part it holds, to the part's file as they come ([Storage](storage.md#3-blobs)), but may hold a blob of up to 64 KiB that comes from offset 0 in memory, without a part. If the transfer stops before the blob is whole, the part stays, and the next read or offer of that blob goes on from its end, from any replica that holds the blob. A blob that turns out not to have its sealed hash once whole is dropped, part included, and comes again from offset 0. So a replica that sends wrong bytes wastes the transfer, but no wrong blob is kept.

What came of a part of a record of drafts is not kept if the transfer stops: it comes again from offset 0.

A part is dropped when the replica holds the blob, when no space of the replica holds a wrapped key for it, and when nothing was written to it for 7 days.

A read with a `length`, or an offset other than that of a part that the reader holds, is for a reader that keeps no blob from it, such as one that shows a part of a video. Such bytes are not checked against the sealed hash, and are not written to a part.
