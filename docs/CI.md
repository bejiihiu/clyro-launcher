# CI and releases

The workflows live in `.github/workflows/`. CI is deliberately split into a fast
formatting gate, a dependency policy gate, and one build-and-test job per OS so
the expensive gpui build is not repeated.

## What runs

| Job | Runner | Timeout | Checks |
|---|---|---|---|
| `fmt` | ubuntu-latest | 10 min | `cargo fmt --all -- --check` |
| `cargo-deny` | ubuntu-latest | 30 min | `cargo deny check licenses advisories` against `deny.toml` |
| `test (<os>)` | ubuntu-latest, windows-latest | 120 min | clippy (`--workspace --all-targets --all-features --locked -D warnings`), tests (`--workspace --all-features --locked`), workspace build (`--locked`), rustdoc on Linux |

CI runs on pushes to `main`, every pull request, and manual dispatch. A newer
run on the same ref cancels the previous one. All jobs have `contents: read`;
only the release publish job gets `contents: write`.

The `test` job runs clippy first so lint failures fail before the slower test
and documentation steps. Cargo artifacts are shared between those steps inside
the job, so clippy, tests, the build and rustdoc do not recompile the whole
dependency graph.

## Toolchain

The repository has a `rust-toolchain.toml` that pins
`1.100.0-x86_64-pc-windows-gnu` for local development on this host. That triple
is host-specific, so CI sets `RUSTUP_TOOLCHAIN=stable` and lets each runner use
its native host toolchain instead:

- Linux: `stable-x86_64-unknown-linux-gnu`
- Windows: `stable-x86_64-pc-windows-msvc`

The toolchain comes from `dtolnay/rust-toolchain@stable`: the fmt job installs
`rustfmt`, and the test job installs `clippy`. If you need a fully pinned
compiler later, replace `stable` with a concrete version in both the workflow
env and the action input.

## Linux system dependencies

gpui links against X11, Wayland, fontconfig, ALSA and the Vulkan loader. The
package list in `.github/actions/linux-deps/action.yml` is derived from the
dependency installer at the pinned zed tag (`script/linux` at the gpui tag in
the root manifest), trimmed to what building and linking needs. Both CI and the
release build use that composite action, so the list is maintained in one place.

The only conditional package is `libstdc++-14-dev`: Ubuntu 24.04+ needs the
matching C++20 headers for gpui's C++ dependencies, while older images do not
ship that package.

`cargo test` and `cargo build` do not need a GPU or a display. The Vulkan loader
is installed because the binary links against it, not because CI renders
anything.

## Reproducing locally

From the repository root:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --all-features --locked
cargo build --workspace --locked
cargo doc --workspace --no-deps --locked
cargo deny check licenses advisories
```

`cargo deny` is not part of the normal Rust toolchain. Install the same version
CI uses:

```bash
cargo install cargo-deny --version 0.22.3 --locked
```

On a clean Debian/Ubuntu machine, install the Linux packages first. The list is
in `.github/actions/linux-deps/action.yml`; run the same `apt-get` commands (with
`sudo`) before building.

All build, test and documentation commands in CI pass `--locked`. If you change
dependencies, update `Cargo.lock` in the same commit or CI will fail before
compiling.

## cargo-deny policy

`deny.toml` is the single policy file. CI gates two checks:

- **licenses** — only the permissive licenses listed under `[licenses].allow`
  are accepted. `confidence-threshold = 0.8` is the project's chosen tolerance
  for fuzzy license detection; lowering it would accept less certain matches.
  If a new dependency needs a license that is not on the list, read that crate's
  license first, then add the identifier with a comment explaining which crate
  needs it.
- **advisories** — the RustSec database is fetched on every run, so the result
  changes when a new advisory is published. `[advisories].ignore` contains only
  the known unmaintained crates that arrive through the gpui/keyring stack and
  have no maintained replacement in the tree today. Each entry carries a reason.
  Do not add an ignore for a vulnerability that can be fixed by upgrading; fix
  the dependency instead.

The checks run on Linux only. Licenses and advisories are properties of the
lockfile, not of the host, so one runner is enough. `bans` and `sources` are not
gated in this workflow; add them to `deny.toml` and the workflow command if the
project starts enforcing duplicate versions or registry allowlists.

## Release workflow

`.github/workflows/release.yml` runs on tags matching `v*` and on manual dispatch with an
existing tag name. The two build jobs never cancel each other, and the publish job is the
only one with `contents: write`.

1. Both runners check out the tag explicitly (`RELEASE_TAG` is the pushed tag or the
   dispatch input). This matters for manual dispatch, where the workflow ref would
   otherwise be a branch.
2. `cargo build --release --locked --package clyro-launcher` builds the desktop
   binary. The Linux job installs the same system packages as CI.
3. Each platform packages the binary together with `LICENSE`, `README.md` and
   `CHANGELOG.md`:
   - `clyro-launcher-<tag>-windows-x86_64.zip`
   - `clyro-launcher-<tag>-linux-x86_64.tar.gz`
4. The archives are uploaded as workflow artifacts (14 day retention).
5. The publish job validates that `RELEASE_TAG` starts with `v` and that the tag exists,
   then downloads both artifacts and creates a **draft** GitHub release with generated
   notes. If a draft with the same tag already exists, it re-uploads (clobbers) the
   assets; a published release is left alone and the job fails rather than modifying it.

No signing keys or repository secrets beyond the default `GITHUB_TOKEN` are required.
Publishing the draft is a manual step in the GitHub UI; the tag itself can be created
before or after the workflow starts as long as it exists when the publish job runs.

The human checklist that goes around this workflow is [RELEASE.md](RELEASE.md).

## Actions used

The workflows use maintained major versions:

- `actions/checkout@v7`
- `actions/upload-artifact@v7`
- `actions/download-artifact@v8`
- `dtolnay/rust-toolchain@stable`
- `Swatinem/rust-cache@v2`
- `taiki-e/install-action@v2` (installs `cargo-deny@0.22.3`)
