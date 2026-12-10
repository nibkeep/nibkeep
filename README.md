# NibKeep

NibKeep is a local-first, peer-to-peer system for personal data. It keeps a typed, versioned graph of the things in your life, together with the files they refer to, and replicates it across your own devices and those of the people you share it with. It needs no company's server.

> [!NOTE]
> NibKeep is in early development. Its crates are on [crates.io](https://crates.io/crates/nibkeep) at 0.x, while their API still changes freely. Its formats have reached version 1, so they change only by new versions, which every later version of NibKeep reads. What it still does imperfectly is in the [known limits](https://nibkeep.org/nibkeep/Known-limits.html).

## Documents

The [documentation](https://nibkeep.org/nibkeep/) says what NibKeep is for, how it is built and why, which formats it stores and sends, and how it gets built step by step. Start with the [design guidelines](https://nibkeep.org/nibkeep/Design.html), then the [technical design](https://nibkeep.org/nibkeep/Technical-design.html). The same documents are in [`docs/`](https://github.com/nibkeep/nibkeep/tree/main/docs), and [CONTRIBUTING.md](https://github.com/nibkeep/nibkeep/blob/main/CONTRIBUTING.md#working-on-the-documentation) says how to build the book yourself.

## Building

NibKeep is written in Rust. With a current stable toolchain:

```sh
cargo build
cargo test
```

The generic command-line tool is called `nib`:

```sh
cargo run --bin nib
```

It also installs from crates.io, with `nibsync` beside it:

```sh
cargo install --locked nibkeep-cli
```

From 0.3.0 on, each version's [release](https://github.com/nibkeep/nibkeep/releases) has both built for Linux, Windows and macOS.

A program of your own takes the engine as one crate, [`nibkeep`](https://docs.rs/nibkeep).

## Contributing

See [CONTRIBUTING.md](https://github.com/nibkeep/nibkeep/blob/main/CONTRIBUTING.md). Please report security problems privately, as described in [SECURITY.md](https://github.com/nibkeep/nibkeep/blob/main/SECURITY.md).

## License

The code is licensed under either the [MIT license](https://github.com/nibkeep/nibkeep/blob/main/LICENSE-MIT) or the [Apache License 2.0](https://github.com/nibkeep/nibkeep/blob/main/LICENSE-APACHE), at your option. The documentation and specifications in `docs/` are licensed under [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/).
