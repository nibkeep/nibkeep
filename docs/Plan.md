# NibKeep development plan

> [!NOTE]
> **Status: draft.** Last updated 2027-01-01.
> How NibKeep gets built: which Rust crates implement the layers of the [design guidelines](Design.md), in what order, and how each step is tested. The design guidelines say *what* to build and why. The [technical design](Technical-design.md) says how it is built.

## Contents

1. [Approach](#1-approach)
2. [From layers to crates](#2-from-layers-to-crates)
3. [Engineering conventions](#3-engineering-conventions)
4. [Testing strategy](#4-testing-strategy)
5. [Phases](#5-phases)
6. [Risks](#6-risks)

## 1. Approach

- **Libraries first.** The layers of the [architecture](Design.md#7-architecture-outline) become Rust libraries. The command-line tool `nib` and every app build on them. No app reaches around the engine's public API ([P8](Design.md#p8-no-privileged-plugins)).
- **Tests first.** Each library starts from unit tests written from the rules in the design guidelines, before the code that satisfies them.
- **Step by step.** Each phase ends with something usable, or with scenarios from the design guidelines that run as tests. A phase starts only when the one before it is done.
- **Crates when needed.** The crate map below is the target. A crate is created when a phase needs it, not up front.
- **Decisions in writing.** Technical decisions and their reasons are in the [technical design](Technical-design.md), changed in place when a decision changes. Product decisions are in the design guidelines.
- **Documents as a book.** The documents read on GitHub as they are, and as a book built with [mdBook](https://rust-lang.github.io/mdBook/). Continuous integration builds the book, checks every link in both forms, and publishes the book from `main` on [GitHub Pages](https://nibkeep.org/nibkeep/).

## 2. From layers to crates

### 2.1 Crate map

| Crate | Layer | What it does | I/O |
| --- | --- | --- | --- |
| `nibkeep-base` | Foundations | IDs, BLAKE3 hashes tagged with their algorithm, canonical encoding, shared error types | No |
| `nibkeep-time` | Foundations | EDTF dates and ranges, the rules of time travel, hybrid logical clocks for system time | No |
| `nibkeep-crypto` | Security | Versioned envelopes, keys that can be destroyed, signatures, Argon2id, keys sealed with HPKE and X-Wing, sealed blobs | No |
| `nibkeep-model` | Data model | Entities, types as data, fields and qualifiers, relationship entities, secret fields, concurrent values, merging and splitting entities | No |
| `nibkeep-merge` | Data model | Three-way merges of text, by lines and then by words, alike on every replica, and the diffs they are made of ([specification](spec/merge.md)) | No |
| `nibkeep-versions` | Data model | How the content of a file's version is put together from older ones, and finding what changed between them ([specification](spec/files.md#5-where-a-content-comes-from)) | No |
| `nibkeep-log` | Data model | Each space's log of signed, hash-linked changes; applying what `nibkeep-governance` decides counts; history and "as of" queries; ordered lists, and long text later | No |
| `nibkeep-testkit` | Tests | Repeatable randomness, a clock set by hand, test folders, child processes for crash tests, LazyFS mounts, test pictures | – |
| `nibkeep-store` | Storage | The log file, the state file and search, the blob store, records of which device holds what | Yes |
| `nibkeep-keys` | Security | The key file, opened by a passphrase or the platform keystore; unlocking and fresh confirmation | Yes |
| `nibkeep-sqlite-vfs` | Storage | The layer between SQLite and the file system that encrypts the state file, with `unsafe` code ([technical design](Technical-design.md#75-the-state-file)) | Yes |
| `nibkeep-std` | Vocabulary | The standard vocabulary: types for everyday subjects, such as people, organizations, books, films, games, logins and folders, which the project curates and spaces install ([Data model](spec/model.md#1-names)) | No |
| `nibkeep-files` | Data model | Where the files and folders of a space are, what a deletion takes, and what a commit names ([specification](spec/files.md)) | No |
| `nibkeep-governance` | Security | Users, replicas, spaces, members, roles, groups, claims, invitations, revocation, key distribution and rotation; the rules of which changes count; each space's roster | No |
| `nibkeep-node` | Engine | Everything an app needs behind one API: open a library, query, change, import, sync, manage devices, spaces, and folders on the disk | Yes |
| `nibkeep-cli` | App | The command-line tool, in `apps/nib`, with the binaries `nib` and `nibsync` | Yes |
| `nibkeep-app` | App | What the core of every app answers alike, as JSON: the library held between the app's calls, set up, unlocked and locked, synced, with devices added and spaces joined, the spaces on a device, recovery codes, syncing from login, fetching a file that other devices hold, the person's devices, the copies of files and backups ([technical design](Technical-design.md#17-apps)) | Yes |
| `nibkeep-generate` | Tests | The library generator behind the compatibility fixtures and the benchmarks, and `nibkeep-bench` | Yes |
| `nibkeep-sync` | Sync | Set reconciliation, blob transfer and proofs that a replica holds a copy, as a state machine without I/O. The planner and the removal of copies are in `nibkeep-node` | No |
| `nibkeep-net` | Transports | Connections through iroh, at addresses and through relays, and discovery on the home network that announces no names; bundles on a USB drive later | Yes |
| `nibkeep-tls` | Transports | TLS's post-quantum key exchange, X25519MLKEM768, as a crypto provider of ring's for rustls, which replicas and relays use; it holds no key of NibKeep's own | No |
| `nibkeep-relay` | Transports | The relay's server, on iroh's: forwards between replicas with NibKeep's key exchange, its certificate from Let's Encrypt or from files, for every endpoint or those that a list names; it holds no keys and uses no crate of NibKeep's but `nibkeep-tls` ([technical design](Technical-design.md#107-relays)) | Yes |
| `nibkeep-relay-cli` | App | The relay, in `apps/nibrelay`, with the binary `nibrelay`, for a server ([Running a relay](Relay.md)) | Yes |
| `nibkeep-bonjour` | Transports | Apple's DNS-SD, by which replicas find each other on macOS and iOS, with `unsafe` code for its C interface | Yes |
| `nibkeep-passwords` | Domain | Password records: the password generator, one-time codes, clipboard handling; importers and exporters later | Partly |
| `nibkeep-end-to-end` | Tests | The end-to-end tests of `nib`, which reach it only as a program ([technical design](Technical-design.md#18-end-to-end-tests)) | – |
| `nibkeep-drives` | Storage | What is asked of Windows with `unsafe` code for its calls: the physical drives under a volume and their partition tables ([technical design](Technical-design.md#96-where-the-copies-are)), a rename that replaces nothing, a link to a folder and which file is open ([technical design](Technical-design.md#151-places)), the folder of Windows' own programs ([technical design](Technical-design.md#106-syncing-from-login)), files and folders that only their owner opens, which it makes and tells on every system ([what Windows does otherwise](Development.md#what-windows-does-otherwise)), reading what programs save and hearing of it ([technical design](Technical-design.md#154-live-places)), and files on demand ([technical design](Technical-design.md#159-files-on-demand)) | Yes |
| `nibkeep-thumbnails` | Storage | Thumbnails of pictures, decoded in memory-safe Rust ([technical design](Technical-design.md#98-thumbnails)) | No |
| `nibkeep-git` | Engine | Runs the person's own Git for the repositories in the folders that NibKeep keeps, shielded from variables that point it elsewhere. `nib`, `nibsync` and, on a computer, `nibkeep-app` use it; the engine knows nothing of it ([technical design](Technical-design.md#156-git-repositories)) | Yes |
| `nibkeep-import` | Engine | Importers on the engine's public API, such as for Google Takeout archives, read in place ([technical design](Technical-design.md#912-importers-and-where-files-came-from)) | Yes |
| `nibkeep` | Engine | NibKeep under one name: the API of `nibkeep-node` at its root, and as modules the crates whose types that API uses: `base`, `model`, `time`, `vocabulary` (`nibkeep-std`) and `crypto` | Yes |
| `nibkeep-plugins` | Plugin host | Runs plugins, WebAssembly components, compiled or interpreted, with limits on every call, and those that read secrets in memory that is overwritten and in a helper process ([technical design](Technical-design.md#171-plugins)); their packages and approvals are `nibkeep-node`'s | Yes |

Crates without I/O are plain, synchronous Rust. They are the easiest to test and to build for phones. Only the storage, keystore, network and engine crates touch disks, keystores, networks or the clock.

### 2.2 Dependencies

Arrows point from a crate to the crates it uses. Left out of the diagram:

- `nibkeep-testkit`, which the tests of every crate use, and the tools of the tests and benchmarks, `nibkeep-generate` and `nibkeep-end-to-end`;
- the relay: `nibkeep-relay-cli`, which uses `nibkeep-relay`, which uses `nibkeep-tls` alone, as a test of the scripts checks, so that no code that handles keys or libraries runs on a relay's server;
- the crates that use no other crate of the workspace: `nibkeep-bonjour`, used by `nibkeep-net`; `nibkeep-tls`, used by `nibkeep-net` and `nibkeep-relay`; `nibkeep-drives`, used by `nibkeep-node`; `nibkeep-merge`, used by `nibkeep-model` and `nibkeep-node`; `nibkeep-plugins`, which no crate of the workspace uses; and `nibkeep-thumbnails` and `nibkeep-passwords`, used by `nib`;
- `nibkeep`, which gives the engine and the crates whose types its API uses, such as IDs, values and dates, one name.

```mermaid
flowchart TB
    cli["nibkeep-cli (nib)"]
    app["nibkeep-app"]
    import["nibkeep-import"]
    node["nibkeep-node"]
    net["nibkeep-net"]
    sync["nibkeep-sync"]
    governance["nibkeep-governance"]
    std["nibkeep-std"]
    store["nibkeep-store"]
    vfs["nibkeep-sqlite-vfs"]
    keys["nibkeep-keys"]
    log["nibkeep-log"]
    model["nibkeep-model"]
    crypto["nibkeep-crypto"]
    time["nibkeep-time"]
    base["nibkeep-base"]
    cli --> node
    app --> node
    cli --> import
    cli --> git["nibkeep-git"]
    app --> git
    git --> node
    import --> node
    node --> net
    node --> sync
    node --> store
    node --> keys
    node --> governance
    node --> std
    net --> sync
    sync --> governance
    sync --> log
    governance --> model
    governance --> crypto
    std --> model
    files["nibkeep-files"] --> std
    store --> log
    store --> files
    log --> governance
    store --> vfs
    store --> versions["nibkeep-versions"]
    versions --> base
    keys --> crypto
    log --> model
    log --> crypto
    model --> time
    time --> base
    crypto --> base
```

### 2.3 Workspace layout

```text
nibkeep/
├── Cargo.toml          workspace: shared package settings, dependencies and lints
├── crates/             the libraries
├── apps/
│   ├── nib/            package nibkeep-cli: binaries nib and nibsync
│   └── nibrelay/       package nibkeep-relay-cli: binary nibrelay
├── fixtures/           compatibility fixtures, never deleted
├── fuzz/               fuzz targets
├── book.toml           the documents as a book, built with mdBook
├── scripts/            benchmarks, device runs, checks of the documents
└── docs/
    ├── SUMMARY.md      the book's table of contents
    ├── Design.md, Technical-design.md, Plan.md, Known-limits.md, Agents.md
    └── spec/           the formats that NibKeep stores and sends
```

## 3. Engineering conventions

- **Workspace.** Edition 2024, with shared `[workspace.package]` settings (the license, MIT OR Apache-2.0, and the minimum Rust version), shared `[workspace.dependencies]` and shared `[workspace.lints]`.
- **Safety.** `unsafe` code is forbidden except in the crates that the [technical design](Technical-design.md#1-code-layout) names. Clippy warnings, pedantic ones included, fail the build.
- **Formatting** with tabs (`hard_tabs = true` in `rustfmt.toml`).
- **Determinism.** Code without I/O takes clocks and random number generators as parameters, so every test is reproducible.
- **Async** only inside `nibkeep-net`, because iroh needs it. The engine and everything below it are synchronous.
- **Errors** with `thiserror`, in the libraries and in `nib`. No logging library is in use yet; `tracing` is the choice once one is needed. No secret goes into a log, an error or a panic message.
- **Secrets** live in types that wipe themselves from memory (`zeroize`).
- **Formats.** Every format that is stored or sent is versioned and specified in `docs/spec/` before anything relies on it ([P3](Design.md#p3-your-data-outlives-nibkeep)).
- **Versions.** Formats and programs are numbered separately. Each format has its own version, a whole number stated in its specification ([version 1 of the formats](#version-1-of-the-formats)). The crates and `nib` follow [semantic versioning](https://semver.org/), as Cargo expects, and stay at 0.x while the engine's API still changes freely. Each release names the format versions it reads and writes. A 0.x release still keeps data for good: that promise belongs to the formats, not to the program's version number.
- **Dependencies.** As few as possible ([P9](Design.md#p9-small-core-proven-building-blocks)). Their licenses must be permissive, such as MIT, Apache-2.0, BSD, ISC or Zlib, or MPL-2.0, so that closed apps and app stores stay possible. `cargo-deny` checks this, and checks them against the RustSec advisory database. `cargo-about` generates the license notices that apps must show.
- **Phones from the start.** Continuous integration also builds the crates for iOS and Android, so nothing that phones cannot run slips in.
- **Project files.** `LICENSE-MIT`, `LICENSE-APACHE` and `COPYRIGHT`; `CONTRIBUTING.md`, with the DCO sign-off; `GOVERNANCE.md`, with who decides and what may be built on the engine; `CODE_OF_CONDUCT.md`; `SECURITY.md`, with private vulnerability reporting; and the forms for issues and pull requests in `.github/`.

## 4. Testing strategy

"Never lose data" ([P1](Design.md#p1-never-lose-data)) makes two promises, each tested in its own way:

- Nothing that was committed is lost, whatever crashes, fails or arrives.
- Data that one version of NibKeep wrote stays readable by every later version.

| Kind of test | Where | Examples |
| --- | --- | --- |
| **Unit tests, written first** | Every crate | "Concurrent writes to one field keep both values" |
| **Property tests** with `proptest` | Model, log, sync, time, encodings, indexes | Replicas that receive the same changes in any order end up equal; every value survives encoding and decoding; the search index finds what a scan of every statement finds |
| **Test vectors** | Crypto, encodings, formats | Published vectors for XChaCha20-Poly1305, ChaCha20-Poly1305, XAES-256-GCM, Argon2id, Ed25519, ML-DSA-65 and HPKE with X-Wing ([list](spec/crypto.md#9-test-vectors)); NibKeep's own vectors once a format is specified |
| **Compatibility fixtures** | Every format that is stored or sent | `nibkeep-generate` builds, from a fixed seed, a library that uses every feature of the engine, and grows with it. Its files are committed in `fixtures/` for every version of every format and never deleted. Every later version must read them to the same state and, once exports and history are compared, to the same export and hashes |
| **Crash and power-loss tests** | Storage, places | A child process killed while it writes changes, imports blobs, commits a folder's secret files or updates its copy. Power cuts with [LazyFS](https://github.com/dsrhaslab/lazyfs), a file system that drops, on command, data written but not synced: the library must then open, hold everything committed and be sound, and a folder's copy must hold whole versions. LazyFS creates, renames and deletes files at once, so real power cuts on a Raspberry Pi test the syncing of directories. Later: torn writes and a full disk |
| **Fuzzing** with `cargo-fuzz` | Everything that reads untrusted input | Stored records first: canonical CBOR, changes and payloads, wrapped keys, the key file, values, statements and types, envelopes, sealed blobs, and the text of dates, names and identifiers. What is read must write back as it was read, and nothing sealed opens with the wrong key. Also the messages of pairing, sync and invitations, and the packs of backups. Later, the importers for CSV, KDBX and Google Takeout. Every input that once failed stays in the seeds, which every push replays |
| **Deterministic simulation** | Engine, then sync | Random sequences of commands, replayable from a seed, checked after every step against a model of what the library should show, also after restarts that rebuild the search index. Each run counts the situations worth testing, such as competing values and refused edits, and fails if one never comes up. Replicas that sync in pairs over connections that break off converge (`nibkeep-sync`). A simulation of its own has an infected replica: a device or an AI agent's replica that writes whatever its key can sign, and does whatever a replica may at the person's mailbox, the relay's own store on a test clock, through which the honest devices sync too, while they keep the guarantees below. A relay that lies is tested apart, in each way that a relay can. Another has the infected device of a member, whatever their role, in a space with members and a group, and works out by itself what the safety rules say of all that was written. Neither writes everything everywhere ([Known limits](Known-limits.md#what-no-test-covers)). Later: several devices in the engine's simulation, crashes and reordering |
| **Scenario tests** | Engine | Each scenario in the [design guidelines](Design.md#5-scenarios) becomes a test named after it, such as `s09_shopping_history`, as soon as its pieces exist |
| **Command-line tests** | `nib` | The output of every command, run in the test process with fixed randomness and time |
| **End-to-end tests** | `nib` | The program itself, as a person or a script runs it, on devices that are folders of one computer, each with its own environment: alone, syncing over the home network, and killed while they write. Each test ends with `nib verify` on every device. They are in `nibkeep-end-to-end` ([technical design](Technical-design.md#18-end-to-end-tests)) |
| **Verification** | Engine and `nib` | `nib verify` checks every change, key, log file, state file and blob, repairs a damaged log file, state file or database of small blobs, and compares an export with the library, in tests and on real libraries |
| **Mutation testing** with `cargo-mutants` | Core crates, from time to time | Bugs planted on purpose, which some test must catch |
| **Benchmarks** | Engine, storage and search, through the Rust API, `nib` and `nib mcp`, and a first sync | Importing 10,000, 100,000 and a million entities, opening a library and building its index, searching, showing an entity as of a day, verifying; peak memory and disk space per entity ([below](#benchmarks)) |
| **Real devices** | An Android phone, an iPhone, Linux, Windows and macOS computers, a Raspberry Pi | The test suite and crash tests on real hardware and storage, with `scripts/test-on-device.py`: on Android; on an iPhone from a Mac, with Xcode's `devicectl` (without the crash tests, since an iOS app may not start a process); on a Raspberry Pi over SSH. Power cuts on a Raspberry Pi with `scripts/power-cut.py`: at a random moment while the Pi writes, an ESP32-C6 cuts its 5 V supply through a MOSFET. Emulators and simulators in CI between runs on real devices |

Quick tests run on every push. The end-to-end tests run by hand when a change touches `nib`, syncing or storage, since they need the home network's multicast. The long tests run by hand too: the simulations with many new seeds, in an optimized build that keeps the checks of a debug build; every [small case](Development.md#small-cases); every fuzz target for ten minutes; and 200 power cuts. Long runs of the property tests will join them.

**Test data.** The compatibility fixtures live in this repository and change in the same commit as the code that reads them, so no change can break old files unnoticed. Corpora that are large or not ours to publish, such as photos with unusual metadata, Takeout archives and exports of other password programs, are to live elsewhere, pinned by their hashes; none is used yet. A person's real data never goes into any repository. It is checked in place, with read-only imports, `nib verify` and exports, while the originals stay where they are ([P1](Design.md#p1-never-lose-data)).

The scenario tests double as a progress report: the scenarios that pass show what NibKeep can do.

**Guarantees that tests keep,** beyond the scenarios, written first in each phase. Beside each are tests that fail if it breaks, by crate, module and name; `scripts/tests/test_guarantees.py` checks that they are there. A guarantee without a test beside it is a wish, so a new one comes with its test.

Of what converges:

- Replicas converge whatever the order of changes, payloads and keys: `nibkeep-log log::changes_payloads_and_keys_in_any_order_give_one_state`, `nibkeep-log governance::every_order_of_arrival_ends_the_same`. Honest ones do whatever an infected one sends, or a relay that lies: `nibkeep-node infected_simulation::honest_devices_keep_their_guarantees_whatever_an_infected_one_sends`, `nibkeep-node infected_member_simulation::members_keep_their_guarantees_whatever_one_of_their_devices_sends`, `nibkeep-node lying_relay::devices_take_nothing_forged_from_a_relay_that_lies_and_converge_once_it_is_honest`. Each kind of statement, operation, key and message is sent by the infected one or left out by name: `nibkeep-node infected_kinds::an_infected_device_writes_every_kind_of_statement_and_operation_or_leaves_it_out_by_name`, `nibkeep-node infected_kinds::every_message_between_devices_and_to_a_mailbox_is_sent_or_left_out_by_name`.
- Concurrent writes keep both values: `nibkeep-log log::concurrent_writes_keep_both_values`.
- Concurrent moves in an ordered list neither lose nor duplicate items, nor bring back what another device deletes: `nibkeep-log list::concurrent_moves_neither_lose_nor_duplicate_items`, `nibkeep-log list::a_move_neither_brings_back_what_another_device_deletes_nor_loses_what_it_inserts`.
- A change with a bad signature is rejected: `nibkeep-log log::a_change_with_a_bad_signature_is_rejected`, `nibkeep-node verify::a_forged_signature_with_the_devices_own_tag_is_reported`.

Of what is kept:

- After a restart or a crash, exactly what was committed is there: `nibkeep-store crash::a_crash_while_writing_leaves_the_last_committed_state`, `nibkeep-store crash::a_crash_while_saving_batches_keeps_whole_batches`. After a power cut too, which only the long tests try ([power cuts](Development.md#power-cuts)).
- A damaged blob is detected: `nibkeep-store blobs::a_damaged_blob_is_detected`.
- The state file always equals the state rebuilt from the log: `nibkeep-store state::the_state_file_answers_as_the_log_whatever_happens_to_it`.

Of what is purged:

- A change that a counting purge names adds nothing again when its payload or key is sent again, in whatever order they arrive: `nibkeep-log purge::a_purged_value_never_comes_back`, `nibkeep-log purge::a_purged_value_stays_gone_in_whatever_order_its_purge_and_its_parts_arrive`, `nibkeep-log purge::the_key_of_a_purged_change_sent_alone_brings_nothing_back`.
- A purge never changes which value is current, and takes nothing that was written beside what it names: `nibkeep-log purge::changes_payloads_keys_and_purges_in_any_order_give_one_state`, `nibkeep-log purge::a_purge_of_one_of_two_competing_values_leaves_the_other_current`, `nibkeep-log purge::what_two_changes_sealed_beside_a_value_stays_as_the_value_is_purged`, `nibkeep-log small_cases::purges::a_purge_takes_what_it_names_and_nothing_else`.
- Only who may purge a value purges it: `nibkeep-log small_cases::purges::a_purge_counts_only_from_whoever_may_purge`.
- After a purge, neither file holds what was purged: `nibkeep-store state::after_a_purge_neither_file_holds_what_was_purged`, `nibkeep-store crash::a_crash_while_purging_leaves_nothing_purged_in_either_file`.

Of secrets:

- What is written to a secret field never enters the search index or the state file unsealed: `nibkeep-store state::the_state_file_answers_as_the_log_whatever_happens_to_it`, `nibkeep-node secrets::a_secret_value_that_an_infected_device_writes_without_sealing_it_does_not_count`. A value that was there before its field became secret stays unsealed until it is written again or purged.
- What a release prints of a value for whoever looks for a fault, as a panic may, does not tell what the value holds: `nibkeep-model value::a_release_never_prints_what_a_value_holds`.
- No error shows a secret that was refused: `nibkeep-node secrets::no_error_shows_a_secret_value_that_is_refused`, `nibkeep-cli secrets::a_secret_that_its_field_does_not_take_is_in_no_error_and_nothing_printed`.
- Copying a secret marks the clipboard as sensitive and clears it: `nibkeep-passwords clipboard::a_secret_is_copied_marked_as_sensitive_and_cleared`, `nibkeep-cli passwords::a_copied_secret_is_marked_sensitive_and_cleared_after_a_while`.

Of new devices and members:

- A pairing or invitation code allows three tries and expires: `nibkeep-node sync::a_code_takes_three_tries_and_the_last_that_fails_spends_it`, `nibkeep-node sync::a_code_that_a_person_typed_is_guessed_three_times_at_most`, `nibkeep-node invitations::an_invitation_takes_three_tries_and_expires`, `nibkeep-node invitations::an_invitation_code_that_a_person_typed_is_guessed_three_times_at_most`, `nibkeep-node sync::the_right_code_typed_after_its_time_ran_out_pairs_nothing`, `nibkeep-node invitations::the_right_invitation_code_typed_after_its_time_ran_out_adds_nobody`. A wrong one shows on both sides: `nibkeep-node sync::a_mistyped_code_is_typed_again_while_it_has_tries_left`.
- A new device tries the devices that announce its code's first two digits, three at most: `nibkeep-node sync::a_new_replica_tries_each_device_that_announces_the_digits_of_its_code`.
- Changes from a revoked device that the revoker had not received are set aside: `nibkeep-log governance::a_revoked_replicas_changes_that_the_revoker_lacked_are_set_aside`.
- A revocation ends a device and what it listed, whatever governing change came without its payload: `nibkeep-log governance::a_revocation_counts_on_what_is_read_where_that_lists_what_it_revokes`, `nibkeep-node unread_changes::a_lost_device_is_revoked_in_a_space_with_what_it_listed_whatever_it_left_out`.

Of AI agents:

- An AI agent's replica gets no secrets key, and an AI client that works on the person's own library neither has its secrets nor reads the saves: `nibkeep-node secrets::an_ai_agent_is_never_given_the_secrets`, `nibkeep-node place_saves_secret::an_ai_client_never_has_the_secrets_of_the_library_that_it_works_on`, `nibkeep-node place_saves::an_ai_client_gets_no_save`.
- No tool result holds anything secret: `nibkeep-cli mcp::nothing_secret_reaches_an_ai_agent`, `nibkeep-cli mcp::no_tool_shows_a_secret_value_or_file_of_the_ai_agents_replica`, `nibkeep-cli mcp::no_tool_shows_a_secret_value_or_file_of_the_persons_library`.
- Every replica refuses an AI agent's purges and its changes that govern a space: `nibkeep-log governance::an_ai_agents_purge_is_set_aside_and_never_accepted`, `nibkeep-node ai_agents::what_an_ai_agent_may_not_write_counts_nowhere_it_arrives`, `nibkeep-node ai_agent_keys::what_an_ai_clients_key_may_not_write_counts_nowhere`.

Of places:

- A path that leaves its place, names `.nib` or a `.git`, or goes through a link is never written or cloned into: `nibkeep-node place_history::what_a_change_says_is_never_written_outside_the_place_or_into_git_or_the_library`, `nibkeep-node place_history::a_restore_writes_no_hostile_name_outside_the_place_or_into_git_or_the_library`, `nibkeep-node place_devices::an_update_writes_nothing_through_a_link_that_comes_on_its_way_meanwhile`, `nibkeep-node place_devices::no_command_changes_anything_behind_a_link_that_is_in_place_of_a_folder`, `nibkeep-node place_git::a_repository_recorded_below_the_library_s_folder_is_never_cloned`, `nibkeep-node place_git::a_clone_is_never_made_through_a_link_nor_into_git_s_folders`.
- An edited copy never loses its edits: `nibkeep-node place_devices::an_edited_copy_never_loses_its_edits_whatever_its_size_and_time`, `nibkeep-node place_devices::an_edit_that_only_its_hash_tells_stays_when_the_folder_is_taken_away`, `nibkeep-node place_in_step::devices_that_save_at_random_end_alike_and_lose_no_text`.
- `.nibignore` leaves out what `git check-ignore` would for the same rules: `nibkeep-node places::nibignore_leaves_out_what_git_would_and_nothing_else`.
- No credential in a remote's address is recorded: `nibkeep-node place_git::a_commit_records_each_repository_by_its_remotes_with_no_credential`, `nibkeep-node git::no_credential_in_an_address_is_recorded`.

Of roles:

- Nobody acts on a role they did not know they had: `nibkeep-log roles::nobody_acts_on_a_role_they_did_not_know_they_had`, `nibkeep-log roles::nobody_governs_by_a_role_they_did_not_know_they_had`, `nibkeep-log groups::nobody_acts_on_a_role_through_a_group_that_they_did_not_know_they_had`.
- A role comes from an admin, and a space with members always has one ([Log](spec/log.md#13-what-always-holds)): `nibkeep-governance small_cases::one_added`, `nibkeep-governance small_cases::some_with_two_added`, `nibkeep-governance small_cases::some_rings_of_three_admins`.
- Only admins accept set-aside changes, and accepting never lifts a role's limits: `nibkeep-log roles::what_a_member_wrote_without_knowing_of_a_lower_role_is_set_aside_until_an_admin_accepts_it`, `nibkeep-log governance::a_replica_cannot_accept_what_it_keeps_back`, `nibkeep-node leaving::acceptance_never_lifts_what_a_role_did_not_allow`, `nibkeep-log roles::only_an_admins_own_device_accepts_what_was_set_aside`.
- No change leaves a space without a direct admin: `nibkeep-log roles::no_change_leaves_the_space_without_a_direct_admin`.
- Nobody hides a value by writing one with its ID about something else: `nibkeep-log roles::a_viewer_hides_nothing_by_writing_under_the_ids_of_others_values`, `nibkeep-model storage::a_statement_hides_none_of_another_entity`.

Of mailboxes:

- A device has a right at a mailbox only while the rules give it one, and a code that was revoked opens nothing: `nibkeep-relay life::every_life_of_four_steps_of_the_owners_holds_to_the_rules`, `nibkeep-relay life::every_life_of_three_steps_of_the_rights_holds_to_the_rules`.
- A mailbox destroys what it holds only once the wait time has passed, and never what a device objected to: `nibkeep-relay life::every_life_of_two_steps_holds_to_the_rules`, `nibkeep-relay life::every_life_of_four_steps_of_the_plan_holds_to_the_rules`.
- No device removes a copy on a mailbox's word, nor on that of the device that accounts for it: only once the relay proves the copy, and another disk proves its own: `nibkeep-node counted_mailboxes::a_mailbox_stands_for_a_copy_away_from_home_once_marked_for_30_days_and_proven`, `nibkeep-node counted_mailboxes::a_mailbox_is_never_all_that_stands_for_a_copy`, `nibkeep-node counted_mailboxes::an_infected_owner_device_s_word_for_a_mailbox_lets_no_copy_go`.

### Benchmarks

The design targets up to 10 million entities per space ([section 3](Design.md#3-goals-and-non-goals)). Benchmarks show how close NibKeep is to that, and what each change of architecture costs. The first ones showed that building the state and the search index in memory each time a space opens cannot reach the target, so both moved to disk ([the state file](Technical-design.md#75-the-state-file)). Benchmarks are not tests: they record numbers and flag slowdowns.

- **Data.** Every machine imports the same real data: about 138,000 entities from Wikidata and MusicBrainz, whose core data is in the public domain, plus a simulated household for what no source holds, such as a dog weighed for ten years (S13, S15 and S16). A script fetches the data once, and it is kept as a numbered revision in the results repository, since Wikidata changes every day. A new revision starts a new series of results, so one is added rarely: when a typical library changes, such as by holding files, not for each new type or field. One commit measured on both revisions bridges the two series. The importer's recipe has a number too, raised when what the importer makes of the data changes; a new recipe also starts a new series, and a test fails when the import of a sample changes without one. Two kinds of data are measured by hand: libraries of any size that `nibkeep-generate` makes from a seed, with every feature, secrets and files among them; and the real data with every form of every name, which shows what the data costs rather than the code. [Development](Development.md#real-data) describes both.
- **Measures.** The usual runs keep the few numbers that decide whether NibKeep is usable, so machines and commits compare at a glance:
  - the time to open a library, with its index;
  - the 95th percentile of searches for a first page of 50, which is what a person waits for while typing;
  - entities imported per second;
  - changes received per second in a new replica's first sync;
  - peak memory, which matters on phones;
  - disk space per entity, which matters for the target;
  - `nib find` and `nib edit`, each without unlocking.

  All but the last come from `nibkeep-bench`, which prints JSON. By hand, it also measures searches that list every match, showing an entity (also as of a day), and verifying a library. Small, hot code such as encoding and hashing is to be measured with [criterion](https://crates.io/crates/criterion) once that is needed.
- **Through each interface.** Most measures go through the engine's Rust API: they show what NibKeep itself costs. `nib find` and `nib edit` run as processes of their own, as a script would run them: each starts, unlocks the keys, opens the spaces it needs and builds their indexes, does the work and prints. `nib` reports the time of each of these phases, so that unlocking can be told apart: a passphrase makes it cost a fixed fraction of a second by design, and every machine unlocks with one. Through `nib mcp`, by hand, a scripted client with no language model makes a few tool calls. The server opens the library once, so these measure each call and bursts of calls, such as an AI agent importing a hundred films. A new replica's first sync is measured through the Rust API.
- **Sizes.** The real data on every machine. By hand, generated libraries of a million entities on computers with at least 8 GB of memory, and of 10 million now and then where memory allows. A Raspberry Pi 3B is left out: with 1 GB of memory and a slow processor, it took 36 seconds to open 50,000 entities of real data, too slow until opening no longer grows with the library. It stays in the power-cut tests.
- **Budgets.** Opening a space should take less than 2 seconds with 100,000 entities on an Android phone, and with a million on a desktop computer. The state on disk is meant to keep it well within that. A `nib` command, unlocking aside, should take less than half a second with 100,000 entities on a desktop computer. If it takes longer, a process that keeps the library open between commands is due ([open questions](Technical-design.md#20-open-questions)). The real data has more than 100,000 entities, so the usual runs check both budgets directly.
- **Machines.** Numbers compare only on the same machine, and each run is repeated and its median taken. The results repository describes each machine: its system, model, processor, memory and disk as the system reports them, by which a run finds its machine, and what a person adds by hand, such as the memory's speed. Each result also records the machine's own measures: one core's time for a fixed piece of work, the time to write and sync a page, and the disk's speed with a large file. They show what holds a machine back, a slow core or a slow disk. A machine whose system, processor, memory or disk changes is another machine, with a label of its own. Benchmarks run on the maintainers' own machines, by hand or on a timer, never in continuous integration, whose virtual machines have little in common with real ones.
- **Results** go to a private repository of their own, one line per run, with a branch for each branch of the code that was measured, starting from main's results. A run more than about 20% worse than the last three on the same machine, series, data revision and recipe is flagged. [Development](Development.md#benchmarks) says how to record and compare results.

The numbers as the formats reached version 1 are the baseline for every later change.

## 5. Phases

### Done so far

Each phase below is built, and its scenarios run as tests: S2, S3, S5, S9, S12 and S14 as tests named after them; S7, S11 and S17 as the tests of revocation, logins and languages; and S6, S13, S15 and S16 through the tests of their pieces, with no test of the scenario yet. What each phase brought is in the [technical design](Technical-design.md), and what is still imperfect in [Known limits](Known-limits.md).

| Phase | What it brought |
| --- | --- |
| 0. Groundwork | The workspace, its conventions, continuous integration on Linux, Windows and macOS |
| 1. Core libraries | Encoding, time, cryptography, the data model and the log, as tested Rust without I/O; S2, S5 and S9 |
| 2. Persistence on one device | The log file, sealed blobs, the key file and the platform keystores; crash tests |
| 3. The engine and `nib` | Types, entities, search, history and time travel, values that change, languages, users, relationships and the standard vocabulary, files and checkouts, storage policies, purging any value, export and import; the state file on disk, encrypted, shared by several programs; batches; the fixtures, simulation, fuzzing, power-loss tests and `nib verify`; S6, S9, S12, S13, S15, S16 and S17 |
| 4. Your own devices | Pairing and sync over the home network, revocation and new keys (S7), AI agents' replicas and `nib mcp` |
| 5. Password records | Password records, the password generator and one-time codes, secret files, copies of a replica, drives without a journal; the sync role and syncing from login; S11 |
| Places by commits | Folders with history on several computers, with their Git repositories ([technical design](Technical-design.md#155-places-by-commits)) |
| Secrets in folders | A project's `.env` and keys kept in its folder as sealed secret files, read and written only where the space's secrets are ([technical design](Technical-design.md#157-secrets-in-folders)) |
| 6. Sharing, steps 1 to 5 | Spaces of one's own and moves; members, roles and invitations; leaving, removal and new keys; one entity per change; one sealed copy per replica; groups in spaces and inside groups, through every level, with direct members and keeping out; claims to the admin role |
| 7. Files and photos across devices | Where the copies are, counted by disk; regular checks and repair; thumbnails; the planner, which keeps on each device what its role wants, fetches a file on opening it, and removes copies once other disks prove theirs; backups on drives and shares, without keys; archive nodes and backups that wait before purging; importers for folders and Google Takeout, recording where each file came from; S3 and S14 |
| Recovery codes | A printed code that brings back a user's spaces, roles and secrets from a backup, or from a library that no longer unlocks, and revokes the lost devices ([technical design](Technical-design.md#111-recovery-codes)) |
| AI agents on the person's replica | `nib mcp enable` connects an AI client on the person's own computer, with no pairing code, second folder or passphrase ([technical design](Technical-design.md#14-ai-agents)) |
| Devices that choose their spaces | Each device holds only the spaces chosen for it, with their keys and secrets ([technical design](Technical-design.md#1310-devices-that-choose-their-spaces)) |
| Files and folders | One home for each file and folder; versions that share what they have in common; folders that are live, or kept by commits; saves between commits, and drafts on the person's other devices; files on demand on Windows ([technical design](Technical-design.md#15-files-and-folders)) |
| 8. The Internet, its first part | Sync at the addresses that devices state and through relays, pairing and invitations by a link, and mailboxes, where devices that are never online at once leave changes for each other; `nibrelay`, which anyone may run ([technical design](Technical-design.md#107-relays)) |
| Version 1 of the formats | Formats that from now on change only by new versions ([below](#version-1-of-the-formats)) |

**Still to do from these phases:**

- **Phase 6:** S10 (circles) as a test.
- **Password records:** importers and exporters for CSV and KeePass's KDBX, perhaps as plugins; and an outside security review.
- **Sync without the Internet** between two phones, or a phone and a computer, over Bluetooth Low Energy, if iroh's transport for it works.
- **Recovery** with no backup and no mailbox, through another member's device, and on a phone, from a backup that the engine reads through the system's folder picker: when there is a need.
- **Thin clients,** and policies that keep fewer versions, when a phase needs them.

### Version 1 of the formats

Every format has reached version 1 or a later one, and changes only by a new version, which every later version of NibKeep reads. Several have changed since version 1, each by itself, so their numbers differ: each [specification](spec/README.md) begins with the version that it is at.

Every change to a format makes a new version. Its specification says whether engines that know only the version before can still read and write what it stores, as with a new kind of value or a new table, or must leave it alone ([engines of different versions](Technical-design.md#710-separate-apps-on-one-library)). That is what a minor or a major version number would say, so formats need no semantic versioning. Each program records in the replica the versions its engine reads, and an engine that finds a later version changes nothing and asks for an update.

**Files and folders** ([specification](spec/files.md)) changed several formats at once, in one release, so that no library goes through them twice: one home for each file and folder; recipes, packs and compressed blobs; smaller records in the log and state files; and what a sync sends. Every engine reads what the versions before wrote, and writes a replica's files anew as it first opens it. A device with an older engine does not sync with a newer one, so a space's devices are updated together.

The folders with commits that 0.4.0 made, called trees, are the one exception: nothing turns them into folders of the new shape. A tree's files show at the top of the space, without its folders and commits, and 0.4.0 still reads them. So a library with trees is made anew, from the folders on the disk.

The new version was built in this order, and reached `main` as a whole:

1. homes, names, deletions, and commits that name a state, in the engine and `nib`, with the migration to one home;
2. the new layouts of the log and state files, recipes, small blobs in a database, packs, and purges of some versions;
3. live places.

What comes after is meant to add to the formats, never to change them:

- Phase 8 added relays as a new version of the sync protocol, and what replicas say about them as ordinary statements.
- Phase 9 adds plugins' approvals and pinned versions as ordinary entities, as long as the app that runs a plugin enforces its limits, rather than a rule that every replica applies, as for AI agents. Its first step did so, with the standard type `std.plugin-approval` and a new format, plugins' packages ([Plugins](spec/plugins.md)).
- A change to which changes count, such as recovering through another member's device ([technical design](Technical-design.md#111-recovery-codes)), would be a new version of the log, which every device needs before it counts. A design that can add instead does so.

#### Post-quantum foundations

Post-quantum security replaced formats in place, before any library was in use. So no library keeps a classical key that it would later have to retire, and no rule has to move a space from one suite to another. Version 2 of the sync protocol takes the hybrid key exchange X25519MLKEM768 alone, and replicas of version 1 cannot connect to it. Hybrid signatures ([technical design](Technical-design.md#41-hybrid-signatures)) came with version 3 of the log and the sync protocol, and version 2 of the key file, plugins' packages, identity and cryptography. A library made before them is made anew.

No format is replaced this way again. What is left of the post-quantum work adds to the formats, or makes a new version like any other change: signed releases and a suite for signing keys inside secure hardware ([technical design](Technical-design.md#19-decided-not-built-yet)), and a hybrid signature in a plugin's approval ([known limits](Known-limits.md)).

The fixture of version 1 is `fixtures/libraries/v1`, written again with hybrid signatures, the one time a fixture was replaced. From now on fixtures are only ever added (`fixtures/README.md`).

### Guards for builds under development

`nib` opens the nearest library above the current folder, or else the one that `NIBKEEP_LIBRARY` names. So a build under development, run inside a folder of someone's own library, would act on that library. The tests keep to their own folders with a ceiling. Two guards cover the rest, and both are built:

1. **The repository's `.cargo/config.toml`** sets `NIBKEEP_CEILING` to the repository's folder and empties `NIBKEEP_LIBRARY` for whatever cargo starts in the repository, such as `cargo run` and the tests. A build under development then finds only libraries inside the repository's folder (`apps/nib/tests/development.rs`).
2. **The agents' rules** in `AGENTS.md` allow a build under development only on scratch libraries. This also covers a `nib` run straight from `target/`.

### Later phases

Both come after version 1 of the formats, and are meant to add to the formats only. Each will be planned in detail when it comes closer.

- **Phase 8. Phones and the Internet.** Sync over the Internet, through relays and mailboxes that anyone may run, is built, and so are files on demand on Windows; left are the file providers of the other systems ([technical design](Technical-design.md#159-files-on-demand)), and what the [known limits](Known-limits.md#relays) list of relays. Scenarios S1 (Grandma's story) and S4 ("That Christmas").
- **Phase 9. Plugins.** Plugins' packages and approvals are built, on the host that runs them ([technical design](Technical-design.md#171-plugins)); left are each app's extension points, and the host holding a plugin to its capabilities ([open questions](Technical-design.md#20-open-questions)). Scenario S8 (installing a plugin).

## 6. Risks

- **Scope.** A broad vision can keep a project for technical users only, for years. Every phase must end with something usable, and later phases wait.
- **Sync is hard to get right.** The deterministic simulations and the end-to-end tests are there to find problems while they are cheap to fix.
- **Cryptography mistakes.** Only reviewed algorithms and libraries, published test vectors, a written threat model, and an outside review before anyone else's data depends on it.
- **One maintainer.** The technical design, the specifications and a small core keep the project understandable for the next person.
- **Phones.** Constraints found late are expensive, which is why continuous integration builds for iOS and Android from the start.
