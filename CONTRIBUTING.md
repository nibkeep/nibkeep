# Contributing to NibKeep

Thank you for your interest. NibKeep is in early development, so the best way to help right now is to read the [design guidelines](docs/Design.md) and the [development plan](docs/Plan.md), and to open an issue before starting larger work.

## Before you start

- **Decisions** live in the [technical design](docs/Technical-design.md), with their reasons. A change that needs a new technical decision, or changes one, updates it in the same change; one that needs discussion starts with an issue.
- **Security problems** are reported privately, never in a public issue. See [SECURITY.md](SECURITY.md).

## Your first change

You need a current stable Rust toolchain, and Python 3.11 or later for the scripts in `scripts/`. Before sending a change, run:

```sh
cargo fmt --all
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --all-features --no-deps
cargo deny check
```

`cargo deny` is installed with `cargo install --locked cargo-deny`.

How to run the other tests, the benchmarks and the book is in [Development](docs/Development.md).

## Conventions

The conventions are described in the [plan](docs/Plan.md#3-engineering-conventions). In short:

- **Tests first.** New behavior starts with a test that describes it.
- **Formatting** uses tabs, as configured in `rustfmt.toml`.
- **No `unsafe` code,** but in the few crates that the [technical design](docs/Technical-design.md#1-code-layout) names, and the one call with which `nibkeep-bench` asks Windows for its peak memory, where its crate only denies `unsafe` code.
- **Deterministic tests.** Code without I/O takes clocks and random number generators as parameters.
- **No secrets in logs,** error messages or panic messages.
- **Errors** use `thiserror`, in the libraries and in `nib` alike.
- **Dependencies** are added sparingly. Their licenses must be among those allowed in `deny.toml`: GPL, AGPL and LGPL code cannot be used.

## Signing off your commits

Every commit that you contribute needs a `Signed-off-by` line. By adding it, you certify the [Developer Certificate of Origin](https://developercertificate.org/): that you wrote the change or otherwise have the right to submit it under the project's licenses. Git adds the line for you:

```sh
git commit -s
```

There is no contributor license agreement. You keep the copyright to your contributions.

## Licensing of contributions

Code you contribute is licensed under both the [MIT license](LICENSE-MIT) and the [Apache License 2.0](LICENSE-APACHE), so that anyone may use it under either, and documentation under [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/), the same licenses as the rest of the project.

## Code of conduct

Everyone taking part in the project follows the [code of conduct](CODE_OF_CONDUCT.md).
