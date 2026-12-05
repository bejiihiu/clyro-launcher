# Changelog

All notable changes to Clyro Launcher are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and
this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).
Before 1.0, minor versions may contain breaking changes; they are called out explicitly.

## [Unreleased]

## [0.1.0-alpha.1] - 2026-12-05

### Added

- Single Cargo workspace combining the gpui desktop application, the launcher library
  crates and the existing authentication crates, with shared dependency versions, one
  lockfile and one lint target.
- Shared primitives for hashing, atomic filesystem writes, untrusted-path validation,
  archive guards, retries, locks and OS directories.
- Embedded SQLite layer with versioned, forward-only migrations and typed repositories
  for instances, artifacts, downloads, runtimes, installations, metadata, GC, backups and
  pack state.
- Instance domain: validated ids, manifest schema, lifecycle state machine, path layout,
  settings, events and reference-safe management.
- Content-addressed storage: multi-root layout, SHA-256 object store with SHA-1 legacy
  support, assets and legacy asset trees, Maven libraries, version profiles, runtime
  images, per-launch natives, hard-link materialization, references, integrity scanning,
  garbage collection and transactional root relocation.
- Transactional installations: staging directories, journals, immutable generations,
  atomic active-generation pointers, crash recovery and rollback.
- Download manager: global and per-host concurrency, priority classes, retry with jitter,
  HTTP range resume, `.part` files, hash-while-writing, deduplication, persistent state
  and startup recovery.
- Mojang metadata for releases, snapshots and legacy versions, with conditional requests
  and a persistent cache; Fabric, Quilt, Forge and NeoForge metadata clients and parsers.
- Dependency resolver: Maven coordinates, OS/arch/feature rules, inheritance, loader and
  installer overlays, exclusions, native classifiers, sidecar hashes and deterministic
  conflict reports.
- Installation engine for Vanilla, Fabric, Quilt, Forge and NeoForge: deterministic and
  resumable plans, disk preflight, download waves, CAS ingest, native extraction, version
  profiles, loader adapters and a default-deny processor engine with consent, allowlists,
  bounded execution, verified outputs and a journal.
- Java runtime manager: system discovery, managed Mojang runtimes, Adoptium fallback,
  compatibility checks, selection strategies, verification, update, deduplication and
  staged installation.
- Launch engine: modern and legacy argument expansion, classpath assembly, per-launch
  native directories, cleared and curated environment, auth redaction, process registry,
  log capture, graceful stop and forced kill.
- Backup and restore with scoped archives, verified staged restores, rollback, retention,
  portable export and import from native, Prism/MultiMC and plain game directories.
- Diagnostics: structured logging with redaction, rotating JSON logs, metrics, integrity
  scan and repair that fetches only missing or corrupt files, and a bounded redacted
  support bundle.
- `launcher-api`: stable facade, typed command DTOs and errors, startup recovery for
  downloads, installations, transactions, GC and stale locks, and one merged,
  operation-stamped, throttled UI event stream.
- Modpack model and lockfile: `pack.toml` and `pack.lock.json`, schema validation,
  migrations, canonical digest, draft/final stages, structured verification and semantic
  diffing.
- Modpack resolution, diffing and three-way sync with per-file policies, text merge,
  conflict reporting, backups before remote deletion and rollback descriptors.
- Modpack installation on top of the launcher engine: provider resolution, draft-to-final
  finalization, override layering, staged commit, resume and repair.
- Pack formats: native, Modrinth `.mrpack`, CurseForge ZIP, Prism/MultiMC and Packwiz,
  with structural detection, deterministic export and a loss report.
- Content providers: Modrinth, CurseForge, direct HTTP, Git commit blobs, and
  S3-compatible, HTTP and local artifact stores.
- Git repository layer through libgit2: clone, fetch, inspect, commit, tag, checkout and
  fast-forward push, with sanitized URLs and credential-store integration.
- GitHub and GitLab publishing: one multi-file commit, annotated SemVer tag, release,
  assets and channel pointers.
- Pack publishing and workflow: instance scan and provider matching, final/draft lock
  planning, deterministic repository layout, publish, fork/upstream comparison, import
  review, remote channel resolution, update, rollback and sync orchestration.
- Account support: Microsoft device-code sign-in, offline profiles, token storage in the
  OS credential store and a facade crate used by the desktop application.
- Shared cache and scratch facade (`launcher-cache`) over `cachegirl`: namespaces,
  quotas, leases, RAII temporary files, startup recovery and diagnostics snapshots.
- Desktop application wired to the real `launcher-api`: instances and installs, versions
  and loaders, Java runtimes, downloads, storage roots/relocation/GC, backups and repair,
  modpack discover/import/update/publish/fork, accounts, diagnostics and settings.
- Per-instance heap limits saved in instance settings, resume of an interrupted install
  and re-running the pinned install plan from the instance inspector; cancellable garbage
  collection, relocation, backup and repair.
- Pack import source acquisition: an HTTP(S) archive URL with an optional SHA-256, and a
  Git repository at a branch, tag or commit with an optional subdirectory. Sources are
  staged in the cache, and Git provenance records the resolved immutable commit.
- Proxy passthrough for the download, metadata, runtime and modpack provider clients
  (`http`, `https`, `socks5`, `socks5h`), with credentials redacted from logs and
  snapshots, plus live download-limit changes that apply to queued transfers without
  interrupting running ones.
- A criterion benchmark crate (`launcher-bench`) for hashing, CAS, pack parsing and
  locking, resolver, sync planning and text diffing, with deterministic local fixtures.
- Repository documentation: README, contribution and security policies, architecture
  overview, crate map, CI/release and security-model documents, and architecture decision
  records.
- Issue and pull request templates, Dependabot configuration, CI for Windows and Linux,
  and a tag-driven draft release workflow.

### Changed

- The authentication crates now inherit the root workspace package metadata and
  dependency versions instead of maintaining a nested workspace.
- Git access uses `git2` / libgit2 for reads and writes; production never spawns a system
  `git` binary.
- Download concurrency, per-host concurrency and request rate can be changed on a running
  scheduler. Queued work follows the new limits; in-flight transfers keep their slot.
- Network, proxy and offline settings are read at startup and applied on the next launch.

### Security

- Plain HTTP to loopback is off by default; a local mirror must opt in explicitly.
- Direct artifact URLs in a pack lock reject userinfo, query strings and fragments, so a
  signed or credential-bearing URL cannot be published with a pack.
- The download transport enforces the 8 GiB body ceiling for responses with no declared
  length as well as declared ones.
- Installer and game process shutdown kills the whole process tree (`taskkill /T /F` from
  an absolute system path on Windows, a dedicated process group on Unix). A Windows Job
  Object is not used because it needs raw FFI in crates that forbid unsafe code.

### Known limitations

- The desktop does not yet expose URL/Git import fields, a shared version install,
  per-instance Java strategy editing or hot config reload.
- The saved proxy reaches the download, metadata, runtime and modpack provider clients
  and, where libgit2 supports it, Git. libgit2 cannot use SOCKS proxies or proxy
  credentials, so Git operations fall back to the platform proxy for those.
- Installer processors run in a capped JVM with consent, not in an OS sandbox; see
  [docs/SECURITY_MODEL.md](docs/SECURITY_MODEL.md).
- This is the first tagged build (`0.1.0-alpha.1`) and it is an alpha: the desktop
  gaps above still apply, and APIs may change before 1.0.

[Unreleased]: https://github.com/bejiihiu/clyro-launcher/compare/v0.1.0-alpha.1...main
[0.1.0-alpha.1]: https://github.com/bejiihiu/clyro-launcher/releases/tag/v0.1.0-alpha.1
