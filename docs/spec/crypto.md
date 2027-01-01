# Cryptography

- **Version:** 3

This specification describes NibKeep's cryptographic building blocks: keys, encrypted envelopes, keys derived from passphrases, signatures, messages sealed to a public key, keys agreed from a short code, and recovery codes. The formats that use them, such as the log and invitations, fix their own context strings and associated data. The reasons for the choices are in the [technical design](../Technical-design.md#4-cryptography). Structures are written in canonical CBOR as described in [Encoding](encoding.md).

XAES-256-GCM is specified here too (section 7). It encrypts the pages of the databases that stay on one device: the state file, the sync role's records and the index of a device's places ([technical design](../Technical-design.md#4-cryptography)).

Every format starts with an integer that names its algorithms, the *suite*, so algorithms can be replaced later without guessing what old data means ([P3](../Design.md#p3-your-data-outlives-nibkeep)). Version 1 of this specification defined suite 1 of each format. Version 2 adds suite 2 of signatures, the hybrid of Ed25519 and ML-DSA-65 (section 4), which every signing key now is. Version 3 adds suite 2 of sealed blobs, which are compressed (section 6). Engines of version 2 cannot open these.

## 1. Keys

A key is 32 bytes from a cryptographically secure random number generator. Space keys, secrets keys, the keys of single records and the keys of blobs are all keys in this sense ([6.9](../Design.md#69-secrets)).

**Derived keys.** A key that serves more than one purpose is never used directly. Each purpose uses its own key, derived with BLAKE3 in key derivation mode: `BLAKE3-derive-key(context, key)`. The context is a text string that names the purpose. Context strings start with `nibkeep`, contain the month they were defined in, and name the purpose, such as `nibkeep 2026-10 record keys`. The specification of the format that uses each one fixes it.

**Tags.** A tag shows that data comes from a holder of a key. It is `BLAKE3-keyed-hash(key, data)`, 32 bytes, with BLAKE3 in keyed mode, under a key derived for that purpose alone. Tags are compared in constant time. A replica tags what it stores with its own storage key ([Storage](storage.md#2-the-log-file)), and keeps the first 16 bytes of each tag: a guess can only be tried on the replica itself, and one in 2¹²⁸ is right.

## 2. Envelopes

An envelope holds data encrypted with a key. It is the CBOR array `[1, nonce, ciphertext]`:

| Item | Content |
| --- | --- |
| `1` | Suite 1: XChaCha20-Poly1305 ([draft-irtf-cfrg-xchacha-03](https://datatracker.ietf.org/doc/html/draft-irtf-cfrg-xchacha-03)) |
| `nonce` | A byte string of 24 random bytes, new for every envelope, but for the wrapped key of a change (below) |
| `ciphertext` | A byte string: the encrypted data followed by the 16-byte authentication tag |

The *associated data* is authenticated but not stored in the envelope: opening fails unless the same bytes are given again. Formats use it to tie an envelope to its place, such as the ID of the record it belongs to, so an envelope copied elsewhere does not open.

Every device chooses its nonces at random, without coordination. The key of a change is the one exception: every device wraps it under a nonce that the change's ID gives, which can never be used for two keys ([Log](log.md#1-changes)).

**Wrapped keys.** A key encrypted with another key is an envelope whose plaintext is the 32 bytes of the key.

**Purging.** A value that may have to be purged, such as a password, is encrypted with a key of its own. That key is wrapped with a key derived from the space key, and stored apart from the value. Destroying every copy of the wrapped key makes the value unreadable, even to holders of the space key. Every change's payload is sealed this way too, with a change key, so any value can be purged ([technical design](../Technical-design.md#64-purging), [Log](log.md#1-changes)). The cipher of envelopes does not commit to its key, so a change's signed header holds the hashes of such keys, as the log describes.

## 3. Passphrases

A passphrase protects keys only on a user's own devices ([6.9](../Design.md#69-secrets)). It is turned into a key with Argon2id, version 1.3 ([RFC 9106](https://www.rfc-editor.org/rfc/rfc9106.html)):

| Input | Value |
| --- | --- |
| Password | The UTF-8 encoding of the passphrase in Unicode Normalization Form C, so a passphrase typed on different keyboards gives the same key |
| Salt | At least 8 bytes. NibKeep chooses 16 random bytes |
| Secret and associated data | Empty |
| Tag length | 32 bytes: the key |

The parameters are the CBOR array `[1, memory, iterations, lanes]`. `1` names suite 1, everything in the table above, and `memory` is in KiB. Iterations and lanes are each 1 to 16. Memory is at least 8 KiB per lane, as Argon2 requires, and at most 4 GiB (`4194304`). The upper limits stop a damaged or hostile record from making a device allocate unlimited memory or work for ever.

RFC 9106 recommends two choices of parameters:

| Where | Parameters |
| --- | --- |
| Enough memory, such as a desktop | 2 GiB, 1 iteration, 4 lanes: `[1, 2097152, 1, 4]` |
| Little memory | 64 MiB, 3 iterations, 4 lanes: `[1, 65536, 3, 4]` |

## 4. Signatures

A signing key has two halves, Ed25519 ([RFC 8032](https://www.rfc-editor.org/rfc/rfc8032.html)) and ML-DSA-65 ([FIPS 204](https://csrc.nist.gov/pubs/fips/204/final)), which make suite 2. Where a forgery would hand over keys or code, both halves sign, and a signature counts only if both verify: it holds as long as either algorithm does. Elsewhere the Ed25519 half signs alone, as suite 1, and the formats that allow that say so ([technical design](../Technical-design.md#41-hybrid-signatures)).

**The signing key** is a key of 32 bytes (section 1). Its halves are derived from it as section 1 says:

| Half | Context | Form |
| --- | --- | --- |
| Ed25519 | `nibkeep 2026-12 ed25519 signing key` | The 32 bytes are the secret key of RFC 8032 |
| ML-DSA-65 | `nibkeep 2026-12 ml-dsa signing seed` | The 32 bytes are the seed ξ from which ML-DSA.KeyGen_internal makes the key pair |

**Forms.**

| Structure | Form |
| --- | --- |
| Ed25519 key | The 32-byte public key of RFC 8032. Keys that are of small order, or not in canonical form (with a y-coordinate of at least 2²⁵⁵ − 19), are rejected |
| Verifying key | The CBOR array `[2, ed25519, ml-dsa]`, where `2` names suite 2, `ed25519` is the Ed25519 key and `ml-dsa` the 1,952-byte ML-DSA-65 public key, both as byte strings |
| Key ID | `BLAKE3-derive-key("nibkeep 2026-12 key ids", ed25519 ‖ BLAKE3(ml-dsa))`, 32 bytes, which names a verifying key. Its text form is the 32 bytes in base64url without padding, 43 characters |
| Short key | The CBOR array `[2, ed25519, hash]`, where `hash` is the 32-byte BLAKE3 hash of the ML-DSA-65 key. It checks the Ed25519 half's signatures and gives the key's ID, so a format that names an author where Ed25519 signs alone carries 68 bytes, not 1,988 |
| Verifying key as text | The Ed25519 key's 32 bytes followed by the ML-DSA-65 key's 1,952, in base64url without padding: 2,646 characters |
| Signature | The CBOR array `[2, ed25519, ml-dsa]`, where `ed25519` is the 64-byte Ed25519 signature and `ml-dsa` the 3,309-byte ML-DSA-65 signature, as byte strings |
| Ed25519 signature | The CBOR array `[1, signature]`, where `1` names suite 1 and `signature` is the 64-byte signature of the Ed25519 half alone |

**Context.** A signature never covers a message alone. Both halves of a signature cover the canonical CBOR encoding of the array `[2, context, message]`, and an Ed25519 signature covers that of `[context, message]`, where `context` is a text string that names what is signed, fixed in the format's specification, and `message` is a byte string. So a signature made for one purpose cannot pass for one made for another, and the Ed25519 half of a signature cannot pass for an Ed25519 signature. ML-DSA-65 signs in its deterministic variant, pure ML-DSA, with the empty context string of FIPS 204: NibKeep's context is in the message.

**Strict verification.** Ed25519 verification rejects a signature if:

- its scalar S is not smaller than the group order;
- its point R or the verifying key is of small order; or
- R does not equal \[S\]B − \[k\]A exactly, without multiplying by the cofactor.

So every implementation accepts exactly the same signatures, which matters because signatures become part of hashed data. ML-DSA-65 verification is that of FIPS 204, which fixes exactly what it accepts.

### What is signed

Whatever a signature leaves out, someone can claim, or use the signed thing again somewhere else. So each format answers three questions: who signs it, for whom, and for where. Each answer is in the signed bytes, or the last column says what holds instead. A new signed format gets its line here first; a test fails while a context in the code has none.

These are signed by both halves:

| Context | Signed by | Signed bytes | For whom and where | What they leave out |
| --- | --- | --- | --- | --- |
| `nibkeep change`, in a change that governs its space ([Log](log.md#1-changes)) | The replica that makes the change | The header, with the space, the author, the changes it builds on, the time, and the hashes of the sealed payload and its key | Everyone in the space | Nothing: what the payload says is sealed, and its hash is signed |
| `nibkeep listing` ([Identity](identity.md#8-spaces-of-ones-own)) | The replica that is listed | `[space, record, owner, ai-agent, encryption]` | The space, on one record, for one owner | When it was made: a listing never expires, and only a revocation ends it. The key: the record is derived from it |
| `nibkeep space choice` ([Identity](identity.md#8-spaces-of-ones-own)) | The device that chooses | `[space, record, key, number, holds]` | The space | When it was made: the highest number stands |
| `nibkeep recovery key` ([Identity](identity.md#11-recovery-codes)) | The recovery code | `[encryption hash, secrets encryption hash, maker]` | Every space of the person's | The space and the member, as one statement serves every space: a code counts only on the record derived from the space, the member and the code, and only where a replica of that member names it. The time: of two codes, the newer change tells |
| `nibkeep recovery entry` ([Identity](identity.md#11-recovery-codes)) | The recovery code | `[space, member, root, key hash]` | The person who holds the code | When it was made, as nothing it names ever changes |
| `nibkeep recovery listing` ([Identity](identity.md#11-recovery-codes)) | The recovery code | `[space, record, owner, encryption, key]` | The space, for the replica with that key | When it was made: a change that uses it counts only if every change that revokes the code builds on it |
| `nibkeep plugin package` ([Plugins](plugins.md#1-packages)) | The plugin's author | The digest of the package's contents, whose manifest names the app and the plugin | Everyone | Who may run it: a person's approval pins one package |

And these by the Ed25519 half alone, or by a key that has no other:

| Context | Signed by | Signed bytes | For whom and where | What they leave out |
| --- | --- | --- | --- | --- |
| `nibkeep change`, in an ordinary change ([Log](log.md#1-changes)) | The replica that makes the change | The header, as above | Everyone in the space | Nothing, as above |
| `nibkeep account` ([Log](log.md#11-accounts-of-copies)) | The replica whose copies it lists | `[header, body]`; the header names the space, the author, the page and when it was issued | Everyone in the space | Nothing: the page issued last stands |
| `nibkeep drafts` ([Log](log.md#12-drafts)) | The replica that issues the record | `[header, body]`; the header names the personal space, the space, the replica, the author and when it was issued | The person's own replicas | Nothing: the record issued last stands |
| `nibkeep sync hello` ([Sync](sync.md#3-syncing), [Blobs](blob.md), [Mailboxes](mailbox.md#the-hello)) | Each side of a connection | `[binding, own endpoint ID, other side's endpoint ID]` | The other side, in this connection | What is asked of a relay, a mailbox or a token: it goes in the same connection, which nobody else writes into |
| `nibkeep 2026-12 recovery hello` ([Mailboxes](mailbox.md#8-recovery-through-a-mailbox)) | The recovery code | `[binding, own endpoint ID, relay's endpoint ID]` | The relay, in this connection | Nothing |
| `nibkeep 2026-12 recovery join` ([Mailboxes](mailbox.md#8-recovery-through-a-mailbox)) | The recovery code | `[binding, own endpoint ID, relay's endpoint ID, key ID, mailbox]` | The relay, in this connection, for one mailbox and one new device | Nothing |
| `nibkeep 2026-12 recovery file key` ([Identity](identity.md#11-recovery-codes)) | The recovery code | `[file key]` | The person's own replicas | The space, the relay and the mailbox, as the code signs once and mailboxes come later: the file key signs those |
| `nibkeep 2026-12 recovery file` ([Mailboxes](mailbox.md#8-recovery-through-a-mailbox)) | The code's file key, which every replica of the person's holds | `[relay's endpoint ID, mailbox, file hash]` | The relay, for one mailbox | When it was made: an owner device, or the relay itself, can put an older file in a newer one's place |
| `nibkeep 2026-12 mailbox token` ([Mailboxes](mailbox.md#3-tokens-and-links)) | The token's issuer | `[3, issuer, relay, mailbox, serial, storage, forwards, until, ends]` | One relay, for one mailbox | Who may use it: whoever uses the link first owns the mailbox |

**Keys have no signature.** A key that is passed on is named by its hash, in a number or a statement that is signed: the number of a space key or a secrets key is taken from the key's hash ([Identity](identity.md#4-revoking-replicas)), and a change's header holds the hash of its key. A wrapped blob key has neither, so what it opens is only a claim until the whole blob is read ([Log](log.md#6-blob-keys)).

## 5. Sealing to a public key

Keys that travel between devices or people, such as a space key for a new replica or a new member, are sealed to the recipient's public key with HPKE ([RFC 9180](https://www.rfc-editor.org/rfc/rfc9180.html)) in base mode, with:

- the KEM MLKEM768-X25519 (identifier `0x647a`, [draft-ietf-hpke-pq](https://datatracker.ietf.org/doc/draft-ietf-hpke-pq/)), which is the X-Wing KEM ([draft-connolly-cfrg-xwing-kem](https://datatracker.ietf.org/doc/draft-connolly-cfrg-xwing-kem/)): a hybrid of ML-KEM-768 and X25519 that stays secure as long as either of them does;
- the KDF HKDF-SHA256 (`0x0001`);
- the AEAD ChaCha20-Poly1305 (`0x0003`).

This is the suite of age's post-quantum recipients ([age](https://github.com/C2SP/C2SP/blob/main/age.md)).

| Structure | Form |
| --- | --- |
| Decryption key | 32 random bytes, the X-Wing seed from which both private keys are expanded |
| Encryption key | The CBOR array `[1, key]`, where `1` names suite 1, the HPKE suite above, and `key` is the 1216-byte X-Wing public key as a byte string |
| Sealed message | The CBOR array `[1, enc, ciphertext]`, where `enc` is the 1120-byte encapsulated key and `ciphertext` the HPKE ciphertext with its 16-byte tag, both as byte strings |

Each message is sealed with a new encapsulation, as HPKE's SealBase does, and opened with OpenBase. HPKE's `info` is a context string as for signatures, fixed in the format's specification, encoded as UTF-8. The associated data works as for envelopes.

A sealed key is a sealed message whose plaintext is the 32 bytes of the key.

**Keys from a short code.** Pairing agrees on a key from a short code with SPAKE2 ([technical design](../Technical-design.md#10-sync-between-devices)). It uses the group Ed25519 as [python-spake2](https://github.com/warner/python-spake2) defines it, with its constants and transcript, as Magic Wormhole does. This key only authenticates what the two sides send; keys that travel are sealed to a public key as this section says. The [sync specification](sync.md#2-pairing) fixes the identities, the password and what is derived from the key.

## 6. Sealed blobs

A blob is sealed with a key of its own, its *blob key* ([Log](log.md#6-blob-keys)). It takes one of two forms: suite 1, its content as it is, or suite 2, compressed.

**As it is.** The sealed blob is the byte `0x01`, which names suite 1, then a *nonce* of 16 random bytes, new for every sealed blob, then the content in encrypted chunks:

- The content is split into chunks of 65,536 bytes. The last chunk may be shorter, and it is empty only when the whole content is.
- The chunks are encrypted with ChaCha20-Poly1305 ([RFC 8439](https://www.rfc-editor.org/rfc/rfc8439.html)), without associated data, under the key derived with the context `nibkeep 2026-10 blob chunks` from the blob key followed by the nonce. The 12-byte nonce of chunk `i`, counting from 0, is `i` as an 11-byte big-endian number, followed by the byte `0x01` for the last chunk and `0x00` for every other.
- Each encrypted chunk is the chunk's ciphertext followed by its 16-byte tag.

This is the payload format of [age](https://age-encryption.org/v1), with BLAKE3 in place of HKDF-SHA-256 to derive the chunks' key. Each chunk can be decrypted on its own, so a reader can start anywhere, such as in the middle of a video. A sealed blob that is cut short, extended, reordered or changed does not open: each chunk's nonce fixes its place, and the flag in the last chunk's nonce marks the end. The random nonce makes every sealed blob different, so even a blob key used twice would not encrypt two contents alike.

**Compressed.** The sealed blob is the byte `0x02`, which names suite 2, then a *nonce* of 16 random bytes, new for every sealed blob, then the encrypted blocks, the encrypted table, and the length of the encrypted table in 4 bytes:

- The content is split into *blocks* of 2ᵏ bytes, where `k` is from 16 to 22: 16 for contents, so 64 KiB, and 20 for packs, so 1 MiB ([Files and folders](files.md#6-packs)). The last block may be shorter, and none is empty.
- Each block is stored as one Zstandard frame ([RFC 8878](https://www.rfc-editor.org/rfc/rfc8878)) of it, which names no dictionary, or as it is. A block is a frame only if the frame is shorter than the block, so the stored length tells which. A writer stores a block as it is unless the frame saves at least a twentieth.
- The *table* is the content's length in 8 bytes, `k` in 1 byte, and the stored length of each block, before its encryption, in 3 bytes each.
- The stored blocks and the table are encrypted with ChaCha20-Poly1305, without associated data, under the key derived with the context `nibkeep 2026-12 compressed blob` from the blob key followed by the nonce. The 12-byte nonce of block `i`, counting from 0, is `i` as an 11-byte big-endian number, followed by the byte `0x00`. The table's is the number of blocks, followed by the byte `0x01`.
- Every number in the table, and the 4 bytes at the end, are big-endian.
- The encrypted table is at most 256 MiB, which is enough for a content of 5.8 TB in blocks of 64 KiB. A writer makes no longer one, and a reader opens none, as it makes room for the table before it can check it.

A reader finds the table from the end, and then any block. A blob whose table does not open, whose blocks and table do not fill it exactly, or whose block does not give exactly its share of the content does not open. A reader never takes more than a block's length out of a frame, whatever the frame says. It learns the content's length from the table alone, so where a statement gives a length too, it reads nothing of a blob whose table gives another.

A writer seals a content in suite 1 if it finds that none of its blocks gets shorter. A writer that reads a long content once need not find out: it may begin in suite 2 and store every block as it is. Content of a secret field ([Log](log.md#6-blob-keys)) is always sealed in suite 1, as how well a content shrinks tells something of it, which its length alone does not.

The *content hash* of a blob is the BLAKE3 hash of its content ([Encoding](encoding.md#3-hashes)), and its *sealed hash* is the BLAKE3 hash of the sealed blob. A reader that reads a whole blob checks its content hash. One that reads only a part relies on the tags of the chunks or blocks it reads.

## 7. Sealed records

The pages of the state file, and of the other encrypted databases, are encrypted with XAES-256-GCM ([C2SP](https://c2sp.org/XAES-256-GCM)), which is AES-256-GCM with 24-byte nonces ([technical design](../Technical-design.md#75-the-state-file)). Envelopes stay with XChaCha20-Poly1305.

A *sealed record* is a record of bytes encrypted in place under a key. It is a nonce of 24 random bytes, new for every record sealed, then the ciphertext, as long as the record, then the 16-byte tag. So it is 40 bytes longer than what it holds. The associated data is not stored, and the format that uses sealed records fixes it ([Storage](storage.md#4-encrypted-databases)). The nonces are random, without counting, for as many records as a key will ever seal.

## 8. Recovery codes

A *recovery code* is 32 bytes from a cryptographically secure random number generator, which a person keeps on paper ([technical design](../Technical-design.md#111-recovery-codes)). Nothing stretches it, as nothing can guess it.

**Derived keys.** Three keys are derived from the code as section 1 says, each from the code's 32 bytes with a context of its own:

| Key | Context | Form |
| --- | --- | --- |
| The *recovery key*, which signs | `nibkeep 2026-11 recovery signing key` | The 32 bytes are a signing key (section 4) |
| The decryption key, which opens the space keys sealed to the code | `nibkeep 2026-11 recovery decryption key` | The 32 bytes are an X-Wing seed (section 5) |
| The secrets decryption key, which opens the secrets keys sealed to the code | `nibkeep 2026-11 recovery secrets decryption key` | The 32 bytes are an X-Wing seed |

**The text.** A code is written as 65 symbols in 13 groups of five, with a hyphen between groups, such as `20016-081G9-…`. A symbol is five bits, written with the 32 characters `0123456789ABCDEFGHJKMNPQRSTVWXYZ` in this order: the digits, and the capital letters without `I`, `L`, `O` and `U`. The first four symbols of each group hold the code, and the fifth checks the group:

- The 260 bits are the four bits `0001`, which name format 1, followed by the code's 256 bits, the first byte's most significant bit first. Each five bits, in order, are a symbol, the first of them its most significant bit: 52 symbols, four to a group.
- The fifth symbol of a group is computed in the field of 32 elements. Its elements are the symbols, added by exclusive or, and its element `a`, the symbol `2`, is a root of `x⁵ + x² + 1`. With the group's four symbols `d₁` to `d₄` and the group's number `g`, from 1 to 13, as a symbol, the fifth symbol is `d₁·a⁴ + d₂·a³ + d₃·a² + d₄·a + g`. One wrong symbol in a group, two symbols of a group swapped, and a group in another group's place all show, and say which group to look at.

A program that reads a code takes letters in either case, skips hyphens and white space, and reads `I` and `L` as `1` and `O` as `0`. It refuses a text that does not have 65 symbols, a character outside the alphabet, and a group that does not check. Where every group checks, it refuses a format other than 1.

**The name.** A recovery key has a short *name*, printed beside the code to tell one sheet of paper from another. It is the first 20 bits of the key derived with the context `nibkeep 2026-11 recovery names` from the key's ID (section 4), as four symbols. It tells nothing of the code.

**Test vector.** The code whose bytes are 0, 1, …, 31 is written:

```text
20016-081G9-8186P-0W40F-J2GB1-1G6GZ-W3RG6-2491B-650N4-2RBHZ-G68T7-3CE19-T7GZX
```

Its recovery key's ID, the BLAKE3 hash of the 1,952 bytes of that key's ML-DSA-65 half, and the BLAKE3 hashes of the 1,216 bytes of its encryption key and of its secrets encryption key, are, in hexadecimal:

```text
14f54c2792050f559a148888a273ab4078b38510e961312996d46f1aba328995
96e3e6325c534be93a2f99f8caa6fa065918fcd2ce1f411dfafb2c32d9ddbe57
51649c5f35c36a6f7ce73774ea1292ee7b8ade6e4360c8bea0716773e4844d5f
27b6f92cda6dea741b9c714c8fca01b16ad07eeeef4f817e6e141c270b1285df
```

The recovery key's name is `BMNG`.

## 9. Test vectors

Implementations check themselves against these published test vectors:

- XChaCha20-Poly1305: [draft-irtf-cfrg-xchacha-03](https://datatracker.ietf.org/doc/html/draft-irtf-cfrg-xchacha-03), appendix A.3.1.
- ChaCha20-Poly1305: [RFC 8439](https://www.rfc-editor.org/rfc/rfc8439.html), section 2.8.2.
- Argon2id: the tests of the [reference implementation](https://github.com/P-H-C/phc-winner-argon2/blob/master/src/test.c).
- Ed25519: RFC 8032, section 7.1.
- ML-DSA-65: the key that the seed 0, 1, …, 31 makes, as the [examples](https://github.com/lamps-wg/dilithium-certificates/tree/main/examples) of the IETF LAMPS working group's ML-DSA certificates give it.
- HPKE with X-Wing: the test vectors of draft-ietf-hpke-pq from its [reference implementation](https://github.com/hpkewg/hpke-pq), commit `6433c8f`.
- XAES-256-GCM: the test vectors of its [C2SP specification](https://c2sp.org/XAES-256-GCM).

NibKeep's tests also check this specification's formats: envelopes built from the XChaCha20-Poly1305 test vector, and signatures over the context and message (section 4). They also build sealed blobs from ChaCha20-Poly1305 and BLAKE3 directly (section 6), and check this one. With the blob key whose bytes are 0, 1, …, 31 and the nonce whose bytes are 32, 33, …, 47, the content `nibkeep` (7 bytes in ASCII) seals to these 40 bytes, in hexadecimal:

```text
01202122232425262728292a2b2c2d2e2facbab6d359b5578295540cc903d79f19081e602f479509
```

With the same blob key and nonce, the 82 bytes of this compressed blob hold 100 times the letter `a`, as one frame:

```text
02202122232425262728292a2b2c2d2e2fa45e61074f53b148374b4c723f836390854afb09dae6b6e213c94ea1016c4d632026d00b776b857caf75807fa1253df3ae597fad3396fd6deb69a50ca30000001c
```

For tags (section 1): with the storage key whose bytes are 0, 1, …, 31, derived with the context `nibkeep 2026-10 stored changes`, the first 16 bytes of the tag of `nibkeep` are, in hexadecimal:

```text
8f044fed0112e471ec8c97afe530b224
```

For sealed records (section 7): take the key whose bytes are 0, 1, …, 31, the associated data of page 5 of a database ([Storage](storage.md#4-encrypted-databases)), which is the byte `D` followed by 5 as 8 bytes little-endian, and the nonce whose bytes are 32, 33, …, 55. The record `nibkeep` seals to these 47 bytes, in hexadecimal:

```text
202122232425262728292a2b2c2d2e2f303132333435363709793da98425a167052b9cd176b4416cd3ce94a5441a07
```
