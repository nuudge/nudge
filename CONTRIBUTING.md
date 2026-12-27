# Contributing to nudge

Thanks for your interest in nudge. It's under active development with sharp
edges, so fixes, features, and docs are all welcome. This guide covers the
toolchain, the local checks, and how to get a change merged.

If anything here is unclear or out of date, open an issue — that counts as a
contribution too.

## Toolchain setup

### Rust (the agent and the relay)

nudge is built with **Rust edition 2024**, so you need a recent toolchain.
Install [rustup](https://rustup.rs); nothing else is needed. `rust-toolchain.toml`
pins the channel to stable and lists the components (`rustfmt`, `clippy`,
`rust-src`, `rust-analyzer`), so rustup installs them on the first `cargo`
command in the repo.

CI builds and lints on **stable** Rust; `rust-toolchain.toml` pins the channel
so local and CI toolchains agree. Keep your stable current (`rustup update`),
since Clippy's lints evolve between releases. The lint job runs Clippy with
`-D warnings`, meaning **any warning is a hard failure**.

> **Note on mise.** The repo ships a `mise.toml`, but mise is now used only as
> a **task runner** — it no longer installs or pins the Rust toolchain (mise
> can't manage components like `rust-analyzer` and `rust-src`). Install Rust via
> rustup as above; mise is optional and just gives you task shortcuts (below).

### Android app

Contributing to the Android client (`android/`) additionally needs the
**Android SDK** and a **JDK 21** (minimum device API is 26 / Android 8.0). The
simplest path is to open `android/` in Android Studio. See the
[mobile app docs](docs/mobile-app.md#build-from-source) for the command-line build.

### Relay / deployment

The relay is a standalone workspace crate (`cargo build -p relay`) and needs
nothing beyond the Rust toolchain. Provisioning and deploying a public relay box
is documented in [`deploy/README.md`](deploy/README.md).

## Building and running

```bash
cargo build              # build everything
cargo run                # run the agent from the current directory
cargo build -p relay     # build just the relay
```

The agent needs an `ANTHROPIC_API_KEY`; see
[Getting started](docs/getting-started.md#configure-your-api-key) for how to provide it.
`.env` and
`.mcp.json` are gitignored — never commit secrets.

## Checks before you push

Run the full check bundle locally before opening a pull request. It mirrors the
GitHub Actions Rust jobs (lint and test):

```bash
mise run ci              # fmt --check + clippy -D warnings + tests
```

CI also runs the Android app's wire-decoding tests. If you change the event format or
anything else on the wire, run them too (JDK 21, no Android SDK needed):

```bash
cd android && ./gradlew :protocol:test
```

To auto-format and auto-fix lints before committing:

```bash
mise run fmt             # clippy --fix, then cargo fmt
```

`mise run` (or `mise tasks`) lists every available task.

If you'd rather not use mise, run the underlying commands directly — they are
what CI's Rust jobs run:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --all
```

## Submitting a change

1. Create a branch off `main`.
2. Keep the change focused; unrelated cleanups belong in their own PR.
3. Write a descriptive commit message. Follow the existing prefix style:
   `feat:`, `fix:`, `refactor:`, `doc:`, `chore:`.
4. Make sure `mise run ci` passes.
5. Open a **Pull Request** against `main`. CI must be green to merge.

For larger or design-affecting changes, open an issue first to discuss the
approach before investing the work.

## Where things live

The codebase is layered — `coding → core → llm`, plus `transport` and `tui`, with
`run/` as the composition root that wires them together.
[ARCHITECTURE.md](ARCHITECTURE.md#module-map) has a module map that's the fastest way to
find where a change belongs.

## Reporting bugs and security issues

- **Bugs / feature requests:** open an issue with steps to reproduce.
- **Security vulnerabilities:** nudge handles end-to-end-encrypted sessions, so
  please report security issues **privately** to the maintainer rather than in a
  public issue, to allow a fix before disclosure.

## License

By contributing, you agree that your contributions are licensed under the
[MIT License](LICENSE) that covers the project.
