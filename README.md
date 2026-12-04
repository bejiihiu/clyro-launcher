# Clyro Launcher

An independent, open-source Minecraft launcher written in Rust. Clyro treats every
instance as a self-contained game environment while keeping immutable game files in a
shared content-addressed store, so libraries, assets and client jars are downloaded and
stored once no matter how many instances use them.

The desktop application is built with [gpui](https://github.com/zed-industries/zed).
The launcher core is a plain Rust library: the UI asks it to do things and renders the
events it reports, but holds no game logic of its own.

## Status

**Pre-alpha.** The Rust workspace, the account and authentication crates, and the gpui
desktop shell exist today. The installation engine, storage engine, download manager,
Java runtime manager, launch engine and modpack tooling are being implemented against
the architecture described below. Public APIs will change without notice until 1.0, and
nothing in this repository is ready for daily use yet.

There are no screenshots or download links here on purpose: the launcher does not have a
usable build to show yet. When it does, they will be added with the first tagged release.

## What Clyro is built to do

### Instances

- Create, clone, rename, import and export instances.
- Every instance owns its worlds, mods, configs, resource packs, shader packs, options,
  screenshots and logs. Nothing mutable is shared between instances by accident.
- Run several instances at the same time, including different Minecraft versions and
  loaders.
- Instance manifests record exactly which game version, loader, runtime and files an
  instance was built from, so it can be reproduced later.

### Shared content-addressed storage

- Every immutable artifact is identified by the hash of its contents and stored once
  under `objects/sha1/...` and `objects/sha256/...`.
- Artifacts become visible only after size and hash verification, followed by an atomic
  commit. A failed or interrupted download can never be mistaken for a valid file.
- Instance files are linked into the store with hard links where the filesystem supports
  them, with a copy fallback. Only immutable files are hard-linked.
- Reference tracking and a garbage collector decide what can be deleted, with dry-run,
  grace periods and protection for running instances and active installs.
- Multiple storage roots are supported, so the shared store can live on another drive.

### Download manager

- One downloader for the whole launcher: vanilla metadata, loader installers, libraries,
  assets, Java runtimes and modpack files all go through it.
- Bounded global and per-host concurrency, priority queues, retry with exponential
  backoff and jitter, HTTP range resume, timeouts, cancellation and redirect limits.
- Size and checksum verification on every file, with SHA-256 as the internal identity and
  SHA-1/SHA-512/MD5 accepted only where external metadata requires them.
- Deduplication of concurrent requests for the same artifact, persistent download state
  and recovery after a restart.
- Typed handling of 401, 403, 404, 429 and 5xx responses; tokens and other secrets never
  reach logs or error messages.

### Minecraft metadata and loaders

- Mojang version metadata for releases, snapshots, old beta and old alpha, including
  legacy versions.
- Loader adapters for Vanilla, Fabric, Quilt, Forge and NeoForge. Loader-specific logic
  lives in the adapter, never in the instance, storage or launch code.
- A resolver for Maven coordinates, rule evaluation, dependency graphs and conflicts, plus
  a processor engine for loader installers that need one.

### Java runtime

- Discover installed JVMs, match them against a version's requirements, and download a
  managed runtime when none fits.
- Extract native libraries safely and pick the right runtime per instance.

### Launch engine

- Build the classpath, arguments and environment for a version, including legacy
  argument formats.
- Start the game as a child process, stream and capture logs, and report a clean exit
  status back to the UI.
- Support offline launch of a fully installed instance with no backend service.

### Repair, backup and diagnostics

- Scan an instance for missing, truncated or corrupted files and compare it with its
  manifest.
- Repair only what is broken; healthy artifacts are never downloaded again.
- Full and partial backups (game data only, worlds, configs, mods), restore, and
  import/export that does not depend on the original storage location.
- Structured logs, operation IDs and repair reports that a user can attach to a bug
  report without leaking account data.

### Modpacks

- A native pack format built from two files: `pack.toml` for the human-editable
  description and dependency declarations, and `pack.lock.json` for the exact resolved
  versions, files, hashes, paths and sources. Lockfiles make releases reproducible.
- Import and export for Modrinth `.mrpack`, CurseForge modpack ZIP, Prism/MultiMC
  instance archives and Packwiz, with a loss report when a feature cannot be represented
  in the target format.
- Files can come from Modrinth, CurseForge, GitHub Releases, Git LFS, S3/R2, plain HTTPS,
  the local disk or the pack archive itself. Big jars stay out of ordinary Git history.
- Publish a pack to GitHub, GitLab, Codeberg, Gitea, Forgejo, Bitbucket or any generic Git
  remote. Releases use SemVer and immutable tags; a release channel is a pointer to a
  specific release, not a floating set of mods.
- Update an instance with three-way sync between the last installed release, the local
  instance and the remote release. Per-file policies decide what is managed, mergeable,
  preserved or user data, and conflicts are surfaced instead of silently overwritten.

## Design principles

1. **Instance isolation.** Mutable game data belongs to one instance.
2. **Shared immutable storage.** Verified game files are content-addressed and reused.
3. **Adapters over conditionals.** Vanilla, Fabric, Quilt, Forge and NeoForge each have an
   adapter; the core does not branch on loader names.
4. **Transactional installation.** A half-finished install never becomes launchable.
5. **UI independence.** Every operation is available through the Rust API and reported as
   typed events.
6. **Offline first.** A Git URL or a local archive is enough to install a pack. No backend
   is required for the core scenarios.
7. **Hostile input.** Archives, manifests, metadata and downloaded files are validated
   before use: path traversal, absolute paths, symlinks, zip bombs, duplicate entries and
   hash mismatches are rejected.

## Workspace layout

The repository is a single Cargo workspace: the gpui application at the root plus the
library crates under `crates/`.

```text
Cargo.toml                  workspace root and desktop package
src/                        gpui desktop application
crates/
  minecraft-auth/           account and authentication crates
  launcher-utils/           shared primitives: atomics, hashing, ids, retry, paths
  launcher-db/              SQLite schema, migrations and repositories
  launcher-core/            instance model, manifest, lifecycle, events
  launcher-storage/         storage manager, CAS, assets, libraries, refs, GC
  launcher-download/        download manager, scheduler, resume, verification
  launcher-metadata/        Mojang and loader metadata clients and parsers
  launcher-resolver/        Maven coordinates, rules, dependency graph
  launcher-install/         install plans, transactions, loader adapters, processors
  launcher-runtime/         Java discovery, installation and compatibility
  launcher-launch/          classpath, arguments, environment, process management
  launcher-backup/          backup/restore and instance import/export
  launcher-diagnostics/     integrity scanning, repair reports, metrics, logging
  launcher-api/             stable facade and event stream used by the UI
  pack-core/                normalized pack model, schema and validation
  pack-lock/                lockfile build and verification
  pack-resolver/            modpack dependency resolution
  pack-diff/                release and instance diffing
  pack-sync/                three-way sync and file policies
  pack-install/             modpack install plan on top of the install engine
  pack-security/            archive safety, trust policy, signatures
  pack-format-*/           native, Modrinth, CurseForge, Prism and Packwiz formats
  provider-*/               Modrinth, CurseForge, direct HTTP, Git, artifact store
  repository-*/             Git, GitHub and GitLab publishing
  credential-store/         OS keyring and OAuth token storage
```

Not every crate exists yet; the tree above is the target layout from the architecture
documents and grows as each subsystem lands.

## Requirements

- Rust **1.88 or newer**, edition 2024. The workspace is developed on stable.
- Windows, Linux or macOS. The desktop app uses gpui, which builds from a pinned Zed tag;
  the first build is heavy and needs a working C/C++ toolchain for native dependencies.
- Linux additionally needs the usual gpui system packages, for example on Debian/Ubuntu:

  ```bash
  sudo apt-get install -y build-essential clang lld cmake pkg-config \
    libasound2-dev libfontconfig-dev libwayland-dev libxkbcommon-dev \
    libxkbcommon-x11-dev libx11-xcb-dev libvulkan1 libssl-dev libgit2-dev \
    libzstd-dev libglib2.0-dev libva-dev libsqlite3-dev
  ```

## Build, run and test

```bash
# compile everything
cargo check --workspace --all-targets

# run the desktop app
cargo run

# tests
cargo test --workspace

# formatting and lints (what CI enforces)
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings

# optimized build
cargo build --release
```

Builds that pull in gpui take a while; `cargo run` on a cold cache can take several
minutes. Tests are expected to run offline. Tests that need live network access are
marked `#[ignore]` and documented next to the test.

## Security

Clyro downloads code and executes installers, so the security model is deliberately
paranoid. Every file is verified before use, archives go through an explicit safety gate,
processors only run through the validated processor engine, and account tokens live in
the OS credential store rather than in manifests, logs or the database.

Please report vulnerabilities privately, as described in [SECURITY.md](SECURITY.md). Do
not open a public issue with a working exploit or with account data in it.

## Contributing

Development setup, branching, commit style and the review checklist are in
[CONTRIBUTING.md](CONTRIBUTING.md). Changes land through pull requests; the CI gate is
`rustfmt`, `clippy -D warnings`, `cargo check` and `cargo test` on Windows and Linux.

## Changelog

User-visible changes are recorded in [CHANGELOG.md](CHANGELOG.md) following Keep a
Changelog and Semantic Versioning.

## License

MIT, see [LICENSE](LICENSE). Clyro Launcher is not affiliated with Mojang, Microsoft,
Modrinth or CurseForge.
