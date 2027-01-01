# Contributing to NibKeep

Thank you for your interest! NibKeep is in early development, so a question, a report that something is hard to follow, or a try on a device we do not have helps as much as code does.

## Ways to help

- **Try it** with the [getting started](docs/Getting-started.md) page, and say where you got stuck.
- **Report a bug,** or say what is missing.
- **Run it on your hardware:** other Linux distributions, home networks, USB drives, phones.
- **Improve the documentation.** A sentence that you had to read twice is worth fixing.
- **Write code.** Issues labelled [good first issue](https://github.com/nibkeep/nibkeep/labels/good%20first%20issue) need little knowledge of the rest, and those labelled [help wanted](https://github.com/nibkeep/nibkeep/labels/help%20wanted) are ready for someone to take.
- **Review the security,** of the [design](docs/Design.md#73-security-model), the [cryptography](docs/spec/crypto.md) or the code. Nobody outside the project has yet.

## Questions, bugs and ideas

- **Questions and early ideas** go to the [discussions](https://github.com/nibkeep/nibkeep/discussions).
- **Bugs** go to the [issues](https://github.com/nibkeep/nibkeep/issues/new/choose). The form asks for what we need. Please look first whether the [known limits](docs/Known-limits.md) name it already. If they do and it matters to you, open an issue all the same: that tells us what to work on.
- **Feature requests** go to the issues too. Say what you want to do and why, before how it should work. The [plan](docs/Plan.md#5-phases) says what is built and what comes next.
- **Security problems** are reported privately, never in a public issue. See [SECURITY.md](SECURITY.md).

Issues are public. Never put a passphrase, a recovery code, a file from a library's `.nib` folder or other private data in one. If a bug shows only with your own data, say so, and we will look for a way to reproduce it without.

The maintainer aims to answer within a week. If nothing happens, a friendly reminder is welcome.

## Your first change

For a small fix, just send a pull request. Before larger work, open an issue, or say in an existing one that you want to take it, so that nobody spends a weekend on something that does not fit.

You need a current stable [Rust](https://rustup.rs/) toolchain and a C compiler.

1. Fork the repository, clone your fork, and make a branch, such as `feature/shell-completions` or `fix/wrong-date`. The [conventions](#conventions) say how to name it.

2. Make the change, with a test that fails without it.

3. Run the checks, with the crate you changed in place of `nibkeep-model`:

   ```sh
   cargo fmt --all
   cargo clippy --workspace --all-targets --all-features -- -D warnings
   cargo test -p nibkeep-model --all-features
   ```

   For a change to the documents, run `python3 scripts/check-links.py` instead, which needs Python 3.11 or later.

4. Commit with [your sign-off](#signing-off-your-commits), push the branch to your fork, and open a pull request. Say what the change is for, and how you tested it. One pull request does one thing.

Leave the whole test suite to continuous integration. That runs it on Linux and Windows for every pull request, but skips it where only documents or scripts changed. Someone has to approve the first run for a new contributor. To run most of what it checks yourself:

```sh
cargo nextest run --workspace --all-features --cargo-profile checked
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --all-features --no-deps
cargo deny check
```

In PowerShell, set `$env:RUSTDOCFLAGS = "-D warnings"` before `cargo doc`. `cargo nextest` and `cargo deny` are installed with `cargo install --locked cargo-nextest cargo-deny`. The rest, such as the fuzz targets and the builds for phones, is in [`ci.yml`](.github/workflows/ci.yml).

What cargo starts inside the repository's folder never opens a NibKeep library of your own. The other tests, trying a build by hand, benchmarks and the book are in [Development](docs/Development.md).

## What happens to a pull request

- **The maintainer reviews it,** and may ask for changes. Push them as further commits, which are easier to review than a rewritten branch.
- **If it conflicts with `main`,** put your branch on top of the newest `main`, and replace the pushed one:

  ```sh
  git fetch https://github.com/nibkeep/nibkeep main
  git rebase FETCH_HEAD
  git push --force-with-lease
  ```

- **It is merged once the checks pass** and the questions are settled. Several small commits may be squashed into one.
- **If it does not fit,** you get the reason. [GOVERNANCE.md](GOVERNANCE.md) says who decides, and how.

The maintainer's own changes go the same way.

## Conventions

The conventions are described in the [plan](docs/Plan.md#3-engineering-conventions). In short:

- **Decisions** live in the [technical design](docs/Technical-design.md), with their reasons. A change that needs a new technical decision, or changes one, updates it in the same change; one that needs discussion starts with an issue.
- **Tests first.** New behavior starts with a test that describes it.
- **Formatting** uses tabs, as configured in `rustfmt.toml`.
- **No `unsafe` code,** but in the few crates that the [technical design](docs/Technical-design.md#1-code-layout) names, and the one call with which `nibkeep-bench` asks Windows for its peak memory, where its crate only denies `unsafe` code.
- **Deterministic tests.** Code without I/O takes clocks and random number generators as parameters.
- **No secrets in logs,** error messages or panic messages.
- **Errors** use `thiserror`, in the libraries and in `nib` alike.
- **Dependencies** are added sparingly. Their licenses must be among those allowed in `deny.toml`: GPL, AGPL and LGPL code cannot be used.
- **Branch names** start with the kind of change, followed by a few words in lower case with hyphens between them:
  - `feature/` for something new
  - `fix/` for a bug
  - `docs/` for documents only
  - `chore/` for everything else, such as tests, continuous integration and refactoring
- **Commit messages** have a subject line that says what the commit does, and a short body where the reason is not plain.

## Using AI tools

You may use AI tools. What you send is yours all the same: read and understand every line before you send it, test it, and answer review questions yourself. Pull requests and issues that nobody read before sending them are closed.

[AGENTS.md](AGENTS.md) has the rules for AI agents that work in this repository. Most agents read it by themselves.

## Signing off your commits

Every commit needs a `Signed-off-by` line. By adding it, you certify the [Developer Certificate of Origin](https://developercertificate.org/): that you wrote the change or otherwise have the right to submit it under the project's licenses. Git adds the line for you, and continuous integration checks that it is there:

```sh
git commit -s
```

If you forgot it, `git rebase --signoff main` adds it to every commit of your branch. If the branch is pushed already, `git push --force-with-lease` then replaces it. This and a conflict with `main` are the only good reasons to rewrite a branch under review. Only a person can certify where a change comes from, so an AI agent does not add the line by itself.

There is no contributor license agreement. You keep the copyright to your contributions.

## Licensing of contributions

Code you contribute is licensed under both the [MIT license](LICENSE-MIT) and the [Apache License 2.0](LICENSE-APACHE), so that anyone may use it under either, and documentation under [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/), the same licenses as the rest of the project.

These licenses let anyone, the maintainer included, use your code in closed-source and paid apps too. [GOVERNANCE.md](GOVERNANCE.md#open-source-and-what-is-built-on-it) says what that means for you.

## Code of conduct

Everyone taking part in the project follows the [code of conduct](CODE_OF_CONDUCT.md).
