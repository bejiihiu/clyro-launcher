# Clyro Launcher

An independent, open-source Minecraft launcher written in Rust. Clyro treats every
instance as a self-contained game environment while keeping immutable game files in a
shared content-addressed store, so libraries, assets and client jars are downloaded and
stored once no matter how many instances use them.

The desktop application is built with [gpui](https://github.com/zed-industries/zed).
The launcher core is a plain Rust library: the UI asks it to do things and renders the
events it reports, but holds no game logic of its own.

## Status

**Alpha.** The workspace builds, and `cargo run` opens a native gpui desktop app wired to
the real `launcher-api` facade. Opening a data root runs migrations, probes storage,
recovers interrupted work and starts Java discovery, then every screen below drives real
services. There is no in-memory service, no seeded sample data and no mock backend in the
desktop package.

Wired in the desktop app today:

- first start: data root, Java discovery, offline profiles and Microsoft device-code
  sign-in through the OS credential store;
- instances: create, install, launch, stop, rename, duplicate, delete, open instance/game
  folders and logs, install/health state, per-instance heap limits, resume of an
  interrupted install and re-running the pinned install plan;
- versions and loaders: Mojang catalog plus Fabric, Quilt, Forge and NeoForge catalogs,
  version install/use/remove, loader install into a fresh instance;
- Java: discovered and managed runtimes, Mojang/Adoptium install, verify, remove, default
  selection and per-instance compatibility;
- downloads: real queue, add URL, pause/resume/retry/remove, clear finished, concurrency
  limits that apply live to queued work;
- storage: roots by category, enable/disable, relocation wizard, garbage-collection plan
  and apply, both cancellable while they run;
- backups: scoped archives, verify/restore/delete, retention, instance export/import,
  integrity scan and repair, with cancellation for backup and repair;
- modpacks: Modrinth/CurseForge catalog, archive/folder import review, trust and loss
  previews, processor consent, cancellable install, attach/detach, update review, sync,
  rollback, export, publish to GitHub/GitLab/generic Git, fork and compare;
- diagnostics: log tail, level/text filters, metrics snapshot and a redacted support
  bundle;
- settings: default memory for new instances, default Java major, Microsoft client ID,
  network concurrency, timeouts, redirects, the proxy URL (used by the download,
  metadata and runtime clients after a restart), offline mode and maintenance
  confirmations.

Still missing from the desktop or the facade:

- a per-instance content browser for mods, resource packs, shader packs, datapacks and
  worlds; `launcher-api` has no content/world commands yet;
- previous-generation rollback for an instance install (resume and update are wired);
- URL and Git fields in the pack import bar; the import workflow supports them, the
  desktop still takes a local path;
- a shared, instance-independent Minecraft version install; the install engine is
  instance-bound;
- per-instance Java strategy editing (memory is per instance and persisted);
- hot reload of `launcher.json`; network and proxy changes apply on the next start;
- selective fork apply; the desktop can compare, follow the upstream or fork the whole
  instance, but not accept individual upstream files;
- a SOCKS proxy field in Settings, and proxy forwarding for modpack provider and
  repository clients;
- language, theme and shortcut settings, launcher self-update and telemetry (no telemetry
  is collected);
- Microsoft sign-in without a pre-approved Azure application client ID.

There is no tagged release yet, and nothing in this repository is ready for daily use.
Public APIs may change without notice until 1.0.

## What Clyro is built to do

### Instances

- Create, clone, rename, move, import and export instances.
- Every instance owns its worlds, mods, configs, resource packs, shader packs, options,
  screenshots and logs. Nothing mutable is shared between instances by accident.
- Instance manifests record exactly which game version, loader, runtime and files an
  instance was built from, so it can be reproduced later.
- A lifecycle state machine keeps an instance from being launched while it is being
  installed, updated or repaired.

### Shared content-addressed storage

- Every immutable artifact is identified by the hash of its contents and stored once
  under `storage/objects/sha256/...`. SHA-1 objects are kept separately for legacy
  Mojang metadata.
- Artifacts become visible only after size and hash verification, followed by an atomic
  rename. A failed or interrupted download can never be mistaken for a valid file.
- Instance files are linked into the store with hard links where the filesystem supports
  them, with a copy fallback. Only immutable files are hard-linked.
- Every installation commits as an immutable generation behind an atomic pointer, so a
  half-finished update never becomes launchable and the previous generation can be
  restored.
- Reference tracking and a garbage collector decide what can be deleted, with dry-run,
  grace periods and protection for running instances and active installs.
- Multiple storage roots are supported, so the shared store can live on another drive.

### Download manager

- One downloader for the whole launcher: vanilla metadata, loader installers, libraries,
  assets, Java runtimes and modpack files all go through it.
- Bounded global and per-host concurrency, priority queues, retry with exponential
  backoff and jitter, HTTP range resume, timeouts, cancellation and redirect limits.
- An optional HTTP or HTTPS proxy (the transport also accepts `socks5`/`socks5h`), with
  credentials kept out of logs, and live limit changes that apply to queued transfers
  without aborting running ones.
- Size and checksum verification on every file, with SHA-256 as the internal identity and
  SHA-1/SHA-512/MD5 accepted only where external metadata requires them.
- Deduplication of concurrent requests for the same artifact, persistent download state
  and recovery after a restart.

### Minecraft metadata and loaders

- Mojang version metadata for releases, snapshots, old beta and old alpha, including
  legacy versions, with conditional requests and a SQLite-backed cache.
- Loader adapters for Vanilla, Fabric, Quilt, Forge and NeoForge. Loader-specific logic
  lives in the adapter, never in the instance, storage or launch code.
- A resolver for Maven coordinates, OS/arch/feature rules, inheritance, dependency
  graphs, native classifiers and conflicts.
- Forge and NeoForge installers run their processors only through an explicit,
  default-deny consent gate.

### Java runtime

- Discover installed JVMs from `JAVA_HOME`, `PATH` and the usual OS locations, match
  them against a version's requirements, and install a managed runtime from Mojang or
  Adoptium when none fits.
- Extract native libraries safely and give every launch its own native directory.

### Launch engine

- Build the classpath, arguments and environment for a version, including legacy
  argument formats, without concatenating a command string or invoking a shell.
- Start the game as a child process, stream and capture logs with token redaction, and
  report a clean exit status back to the UI.
- Support offline launch of a fully installed instance with no backend service.

### Repair, backup and diagnostics

- Scan an instance for missing, truncated or corrupted files and compare it with its
  manifest.
- Repair only what is broken; healthy artifacts are never downloaded again.
- Full and partial backups (game data only, worlds, configs, mods), restore, and
  portable import/export that does not depend on the original storage location.
- Structured logs, operation IDs, metrics and redacted diagnostic bundles that a user
  can attach to a bug report without leaking account data.

### Modpacks

- A native pack format built from two files: `pack.toml` for the human-editable
  description and dependency declarations, and `pack.lock.json` for the exact resolved
  versions, files, hashes, paths and sources. Lockfiles make releases reproducible.
- Import and export for native packs, Modrinth `.mrpack`, CurseForge modpack ZIP,
  Prism/MultiMC instance archives and Packwiz, with a loss report when a feature cannot
  be represented in the target format.
- Acquire a pack from a local archive or folder, an HTTP(S) URL with an optional
  SHA-256, or a Git repository at a branch, tag or commit with an optional subdirectory.
  Remote sources are staged in the cache and removed afterwards; an installed Git pack
  records the repository, resolved commit and subpath as provenance.
- Files can come from Modrinth, CurseForge, an immutable Git commit, S3-compatible,
  HTTP or local artifact stores, plain HTTPS, the local disk or the pack archive itself.
- Publish a pack to GitHub or GitLab through their APIs, or use the generic Git
  repository layer for clone, fetch and push. Releases use SemVer and immutable tags; a
  release channel is a pointer to one tag, not a floating set of mods.
- Update an instance with three-way sync between the last installed release, the local
  instance and the remote release. Per-file policies decide what is managed, mergeable,
  preserved or user data, and conflicts are surfaced instead of silently overwritten.
- A CurseForge import that names files only by project and file id produces a draft
  lock; the provider resolves the real file and SHA-256 before the lock is finalized.

### Desktop application

- gpui shell with screens for instances, installations, versions, Java, downloads,
  modpacks, repositories, accounts, storage, backups, diagnostics and settings.
- One `LauncherClient` owns a dedicated tokio runtime and opens `Launcher::open` in the
  background. Commands are async wrappers over the facade; events cross a bounded
  channel into one UI pump and are projected into view state.
- Long work reports progress, cancellation where the API supports it, typed errors and
  real empty/loading states. No screen invents rows or success.
- The desktop is built on Windows and Linux in CI; day-to-day UI work is exercised on
  Windows. See [docs/USAGE.md](docs/USAGE.md) for the full walkthrough.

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
  launcher-cache/           cachegirl facade: namespaces, quotas, leases, recovery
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
  credential-store/         OS keyring and OAuth token storage
  pack-core/                normalized pack model, schema and validation
  pack-lock/                lockfile build and verification
  pack-resolver/            modpack dependency resolution
  pack-diff/                release and instance diffing
  pack-sync/                three-way sync and file policies
  pack-install/             modpack install plan on top of the install engine
  pack-workflow/            import, update, rollback and sync orchestration
  pack-publish/             scan, match, plan and publish an instance as a pack
  pack-security/            archive safety, trust policy, signatures
  pack-format-api/          importer/exporter contracts and loss reporting
  pack-format-*/           native, Modrinth, CurseForge, Prism and Packwiz formats
  provider-*/               Modrinth, CurseForge, direct HTTP, Git, artifact store
  repository-api/           provider contracts for Git hosting
  repository-*/             Git, GitHub and GitLab publishing
  launcher-e2e/             test-only end-to-end scenarios over the real stack
  launcher-bench/           criterion benchmarks for storage, pack and resolver hot paths
```

See [docs/CRATES.md](docs/CRATES.md) for the one-line responsibility and dependency
direction of every crate, and [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for the data
flow and storage model.

## Requirements

- Rust **1.89 or newer**, edition 2024. The repository pins Rust 1.100.0 in
  `rust-toolchain.toml`; CI builds with the current stable toolchain.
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

# documentation for the library crates
cargo doc --workspace --no-deps --exclude clyro-launcher

# optimized build
cargo build --release
```

Builds that pull in gpui take a while; `cargo run` on a cold cache can take several
minutes. Tests are expected to run offline. Tests that need live network access are
marked `#[ignore]` and documented next to the test.

## Documentation

- [docs/USAGE.md](docs/USAGE.md) — first run, instances, modpacks, storage, backups,
  diagnostics and every confirmation in the desktop app.
- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) — layers, storage and cache models, data
  flow, events, repair and the E2E suite.
- [docs/CRATES.md](docs/CRATES.md) — crate map and dependency direction from the actual
  manifests.
- [docs/SECURITY_MODEL.md](docs/SECURITY_MODEL.md) — trust boundaries, enforced checks
  and known limitations.
- [docs/CI.md](docs/CI.md) — the CI matrix, dependency policy and release workflow.
- [docs/RELEASE.md](docs/RELEASE.md) — the checklist for cutting a tagged release.
- [docs/ADR/](docs/ADR/) — architecture decision records.

## Security

Clyro downloads code and executes installers, so the security model is deliberately
paranoid. Every file is verified before use, archives go through an explicit safety gate,
processors only run through the validated processor engine with user consent, and account
tokens live in the OS credential store rather than in manifests, logs or the database.

[docs/SECURITY_MODEL.md](docs/SECURITY_MODEL.md) lists the boundaries, what is enforced
at each one, and the limitations that remain (a JVM is not an OS sandbox, DNS rebinding
is best effort, and big mods are still code).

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
