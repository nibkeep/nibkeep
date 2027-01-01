# NibKeep

NibKeep is a local-first, peer-to-peer system for personal data. It keeps a typed, versioned graph of the things in your life, together with the files they refer to, and replicates it across your own devices and those of the people you share it with. It needs no company's server.

> [!NOTE]
> NibKeep is in early development. Its crates are on [crates.io](https://crates.io/crates/nibkeep) at 0.x, while their API still changes freely. Each of its formats has a version of its own, and changes only by a new one; every later version of NibKeep reads what the earlier ones wrote. What it still does imperfectly is in the [known limits](https://nibkeep.org/nibkeep/Known-limits.html).

## Why

- **Never lose data.** Every change is kept and says who made it, so any past state can be restored. NibKeep knows where every file is, and says when it has too few copies.
- **Private by default.** Data is encrypted end to end, with separate keys for each space. You share a space with exactly the people you choose.
- **The network is optional.** Each device holds what it needs, works offline, and syncs whenever it reaches another. No account with any company is needed.
- **Your data outlives NibKeep.** The formats and the sync protocol are documented and versioned, and everything exports to ordinary files.

## Try it

> [!WARNING]
> Nobody outside the project has reviewed NibKeep's security yet. Try it with data that you also keep elsewhere, and keep your real passwords in the password manager you use now.

Each [release](https://github.com/nibkeep/nibkeep/releases) has the command-line tool, `nib`, built for Linux, Windows and macOS, with `nibsync` beside it. With a current stable Rust toolchain, you can build both instead:

```sh
cargo install --locked nibkeep-cli
```

Then, in an empty folder:

```console
$ nib init --name "Ada Lovelace"
$ nib new pen-name name="James S. A. Corey"
$ nib new book name="Leviathan Wakes" published=2011 author="James S. A. Corey"
$ nib find corey
986fba85  James S. A. Corey  std.pen-name
cb770ef0  Leviathan Wakes    std.book  (via James S. A. Corey)
```

[Getting started](https://nibkeep.org/nibkeep/Getting-started.html) goes on from there: history, folders that work as Git repositories do, and a second computer that syncs with the first.

A program of your own takes the engine as one crate, [`nibkeep`](https://docs.rs/nibkeep).

## Documents

The [documentation](https://nibkeep.org/nibkeep/) says what NibKeep is for, how it is built and why, which formats it stores and sends, and how it gets built step by step. Start with the [design guidelines](https://nibkeep.org/nibkeep/Design.html), then the [technical design](https://nibkeep.org/nibkeep/Technical-design.html). The same documents are in [`docs/`](https://github.com/nibkeep/nibkeep/tree/main/docs), and [Development](https://nibkeep.org/nibkeep/Development.html#the-documentation) says how to build the book yourself.

## Building

NibKeep is written in Rust. You need a current stable toolchain and a C compiler:

```sh
cargo build
cargo test -p nibkeep-model
```

The second runs the tests of one crate; those of the whole workspace take half an hour or more. Started by cargo, `nib` never opens a library of your own. Try it on a scratch library, whose folder you name:

```sh
cargo run --bin nib -- --library target/scratch init --passphrase
```

## Getting help and taking part

- **A question, or an idea to talk over?** Ask in the [discussions](https://github.com/nibkeep/nibkeep/discussions).
- **Something does not work, or is missing?** [Open an issue](https://github.com/nibkeep/nibkeep/issues/new/choose).
- **A security problem?** Please report it privately, as [SECURITY.md](https://github.com/nibkeep/nibkeep/blob/main/SECURITY.md) describes.
- **Want to help?** Code, documentation and reports from your own devices are all welcome: see [CONTRIBUTING.md](https://github.com/nibkeep/nibkeep/blob/main/CONTRIBUTING.md). [GOVERNANCE.md](https://github.com/nibkeep/nibkeep/blob/main/GOVERNANCE.md) says who decides, and how.

## License

The code is licensed under either the [MIT license](https://github.com/nibkeep/nibkeep/blob/main/LICENSE-MIT) or the [Apache License 2.0](https://github.com/nibkeep/nibkeep/blob/main/LICENSE-APACHE), at your option. The documentation and specifications in `docs/` are licensed under [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/).
