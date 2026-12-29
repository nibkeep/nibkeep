# Specifications

These are the formats that NibKeep stores and sends, described precisely enough to write another implementation ([P3](../Design.md#p3-your-data-outlives-nibkeep)). A format is specified here before anything relies on it.

Each specification gives its version, which started at 1 ([the plan](../Plan.md#version-1-of-the-formats)). Every change to a format changes its version and, for structures that carry one, their suite number. Each new version says whether engines that know only the previous version can still read and write what it stores, or must leave it alone ([technical design](../Technical-design.md#710-separate-apps-on-one-library)).

| Specification | Covers |
| --- | --- |
| [Encoding](encoding.md) | Canonical CBOR, identifiers, hashes and the JSON form |
| [Time](time.md) | Fuzzy dates, the rules of time travel, and timestamps |
| [Cryptography](crypto.md) | Keys, envelopes, passphrases, signatures, and keys sealed to a public key |
| [Data model](model.md) | Names, values, statements and qualifiers, the operations that change them, and types |
| [Log](log.md) | Signed, encrypted changes, how they are accepted, history, and ordered lists |
| [Files and folders](files.md) | Where files are, what deleting takes, versions and how they are stored, commits, and the places where a device keeps a folder |
| [Merging text](merge.md) | How three texts merge, by lines and then by words, what clashes, and conflict markers |
| [Storage](storage.md) | How a device keeps its spaces on disk |
| [Key file](keys.md) | How a device keeps its keys at rest, and how they are unlocked |
| [Identity](identity.md) | Who a library and its spaces belong to, and its replicas |
| [Export](export.md) | Ordinary files, JSON and SHA-256 sums that hold a space without NibKeep |
| [Storage policies](policies.md) | How many copies files need, where, and the rules that choose |
| [Sync](sync.md) | How replicas pair, invite and sync, over the home network or the Internet |
| [Blobs between replicas](blob.md) | How replicas move sealed blobs apart from a sync, and go on with a transfer that stopped |
| [Mailboxes](mailbox.md) | Stores on relays without keys, where replicas leave their changes and blobs for each other |
| [Plugins](plugins.md) | A plugin's signed package, and a person's approval of it |
