# Contributing to Clyro Launcher

Thanks for taking the time to help. This document covers the development setup, the
workflow we expect for changes, the style rules that CI enforces and a few security
basics.

By participating you agree to follow the [Code of Conduct](CODE_OF_CONDUCT.md). Security
issues go through [SECURITY.md](SECURITY.md), not the public issue tracker.

## Development setup

### Toolchain

- Rust **1.89 or newer**, edition 2024. The repository pins Rust 1.100.0 in
  `rust-toolchain.toml`; CI builds with the current stable toolchain.
- `rustfmt` and `clippy` components:

  ```bash
  rustup toolchain install stable --component rustfmt --component clippy
  ```

- A C/C++ toolchain. gpui, libgit2 and a few native dependencies are compiled from source.
- Linux needs the system packages listed in the [README](README.md#requirements).

### Get the code

```bash
git clone https://github.com/bejiihiu/clyro-launcher.git
cd clyro-launcher
cargo check --workspace --all-targets
```

The first build compiles gpui from a pinned Zed tag and can take several minutes.

### Useful commands

```bash
cargo run                                   # desktop app
cargo check --workspace --all-targets       # compile the whole workspace
cargo test --workspace                      # all tests
cargo test -p launcher-storage              # one crate
cargo fmt --all                             # format before committing
cargo clippy --workspace --all-targets -- -D warnings
cargo doc --workspace --no-deps --exclude clyro-launcher
```

Run `cargo fmt` before opening a pull request. CI checks formatting with
`cargo fmt --all -- --check` and will fail on unformatted code.

## Workspace and crate map

The repository is one Cargo workspace: the gpui package at the root and the libraries
under `crates/`. Dependencies point in one direction only:

```text
launcher-utils -> db / pack-core / pack-security -> launcher-core / pack-lock
  -> storage / metadata / formats -> download / resolver -> install / runtime
  -> launch -> launcher-api -> desktop app
```

The pack crates form a separate island. Only `pack-install` and `pack-workflow` bridge
into the launcher stack, and launcher crates must never depend on a pack crate.
`launcher-api` is the only crate the desktop application may call.

See [docs/CRATES.md](docs/CRATES.md) for the responsibility and dependencies of every
crate, and [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for the data flow. Architecture
decisions live in [docs/ADR/](docs/ADR/). If a change alters a documented decision, add a
new ADR that supersedes the old one.

New shared functionality goes into the lowest crate that owns it; do not copy a helper
into another crate. If you believe a new dependency is needed, check whether a maintained
crate already solves the problem and explain the choice in the pull request.

## Workflow

1. **Open an issue first for anything non-trivial.** Describe the problem, not only the
   proposed fix. Small fixes and typos can go straight to a pull request.
2. **Fork and branch.** Use a descriptive branch name:
   - `feature/short-name`
   - `fix/short-name`
   - `docs/short-name`
   - `chore/short-name`
3. **Keep the change focused.** One topic per pull request. Unrelated refactors make
   review slower and riskier.
4. **Write tests.** New behavior needs a test that fails before the change and passes
   after it. Bug fixes need a regression test where practical.
5. **Commit with Conventional Commits.** Examples:

   ```text
   feat(storage): add reference-aware garbage collector
   fix(download): resume partial files after a dropped connection
   docs(readme): describe the pack lockfile
   ```

   Keep the subject under about 72 characters. Use the body to explain *why*, not *what*
   the diff already shows.
6. **Open a pull request** against `main` using the template. Link the issue it closes.
7. **Wait for CI and review.** All checks must be green. A maintainer merges with squash;
   do not merge your own pull request.

Do not commit generated files (`target/`), local editor state, secrets, tokens, world
saves or logs.

## Code style

The workspace uses default `rustfmt` settings. Beyond formatting:

- Rust 2024 idioms: `let ... else`, `impl Trait`, native async traits where object safety
  allows, `async-trait` only for dynamic dispatch.
- Library crates start with `#![forbid(unsafe_code)]`. If a platform binding genuinely
  needs `unsafe`, keep it in a small, documented module and explain why.
- No `unwrap`, `expect` or `panic!` outside tests and `main`. Return typed errors with
  `thiserror`, keep the context chain, and never put secrets in `Display`, `Debug` or log
  output.
- No `todo!`, `unimplemented!`, placeholder success paths or fake implementations in
  library code. Test doubles belong in `#[cfg(test)]` and only at external boundaries
  such as HTTP, the clock or process spawn.
- Log with `tracing` and structured fields. Include the operation id (instance,
  installation, download, artifact, loader) so a user report can be traced end to end.
- All filesystem access goes through the storage abstraction or a documented path
  builder. No ad-hoc absolute paths, no string concatenation of paths.
- Validate every external input: archives, manifests, metadata, URLs, installer output.
  Reject path traversal, absolute and drive-relative paths, symlinks, oversized entries
  and hash mismatches.
- Put shared helpers in `launcher-utils` instead of copying them between crates. The
  dependency direction is one-way and must not gain cycles.
- Public items get doc comments that explain the contract, not the syntax. Crate roots use
  `#![warn(missing_docs)]`.
- Documentation belongs in `README.md`, `CONTRIBUTING.md`, `SECURITY.md`, `CHANGELOG.md`
  and `docs/`. Keep it in sync with the code in the same pull request.

Comments should be human and explain *why* something is done. Write user-facing strings
in clean, grammatical English.

## Tests

- Unit tests live next to the code in `#[cfg(test)]` modules.
- Integration tests use temporary directories, local HTTP servers and local Git fixtures.
  They must not depend on the public internet.
- Tests that require live network access are marked `#[ignore]` and documented.
- Test doubles are acceptable only at real boundaries (HTTP, clock, process spawn), never
  for our own domain logic.
- Concurrency and filesystem code should have tests for the failure path: interrupted
  writes, partial downloads, hash mismatches and colliding paths.
- Archive, path traversal, processor policy and lockfile tests are part of the release
  gate; do not weaken them to make a change pass.

## Review expectations

A pull request is ready to merge when:

- the change is small enough to review and does one thing;
- the tests cover both the success path and the failure path it touches;
- the error types are typed and recoverable where the UI can act on them;
- no secret, token or absolute private path appears in an error, log or event;
- public APIs have doc comments and the architecture docs still describe the code;
- the dependency direction is unchanged, or a new ADR explains why it changed;
- `cargo fmt`, `clippy -D warnings`, `cargo check` and `cargo test` pass on Windows and
  Linux.

Reviewers look for correct invariants first, then clarity, then style. A green CI run is
necessary but not sufficient: a change that hides a failure, skips a validation or adds a
second implementation of an existing mechanism will be sent back.

## Pull request checklist

- [ ] The change is focused and described in the pull request.
- [ ] Tests cover the new behavior and the failure path.
- [ ] `cargo fmt --all` was run.
- [ ] `cargo clippy --workspace --all-targets -- -D warnings` is clean.
- [ ] `cargo check --workspace --all-targets` and `cargo test --workspace` pass locally.
- [ ] Documentation, `docs/` and `CHANGELOG.md` are updated when behavior changes.
- [ ] No secrets, tokens, personal data or generated build output are included.
- [ ] Commits follow Conventional Commits.

## Security

Treat every byte that comes from the network, a Git remote, an archive or installer
metadata as hostile until it has been validated. Do not add features that execute
arbitrary code from pack metadata, and do not weaken checksum, signature or path checks
for convenience.

If you find a vulnerability, follow [SECURITY.md](SECURITY.md) and report it privately.
Never open a public issue with an exploit, a token, a session cookie or someone else's
data.
