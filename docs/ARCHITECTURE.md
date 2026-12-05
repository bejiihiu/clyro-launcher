# Architecture

This document describes how the implemented launcher is put together: the layering,
where data lives, how an installation or launch moves through the system, how the UI
observes progress and where trust boundaries sit. It is a map of the real crates, not a
roadmap. [USAGE.md](USAGE.md) covers the desktop flows and [SECURITY_MODEL.md](SECURITY_MODEL.md)
covers the threat boundaries in detail.

## Runtime shape

The desktop application is built around one gpui event loop and one tokio runtime.
Commands return futures, long work runs on tokio, and progress comes back as typed events
on a broadcast channel. The UI is not allowed to read the database or the filesystem
directly, and it never spawns the game itself.

`launcher-api` is the seam. It opens the database, storage, downloader, metadata clients,
installer, runtime manager, launcher, backup service, diagnostics and auth manager, then
supervises their event streams. Below that seam every workflow stays in the crate that
owns its invariants; the facade maps commands and events, it is not a second engine.

## Layers

Dependencies point downward only. See [CRATES.md](CRATES.md) for the exact graph.

| Layer | Crates | Role |
| --- | --- | --- |
| Primitives | `launcher-utils`, `launcher-cache`, `credential-store`, `launcher-db` | Hashing, atomic files, path gates, scratch/caches, SQLite, secrets. |
| Domain | `launcher-core`, `pack-core`, `pack-security` | Instance model, pack model, archive/trust/signature gates. |
| Content | `launcher-storage`, `launcher-metadata`, `launcher-resolver` | CAS and layout, external metadata, dependency resolution. |
| Work | `launcher-download`, `launcher-install`, `launcher-runtime`, `launcher-backup`, `launcher-diagnostics` | Transfers, install plans, Java provisioning, backup, repair. |
| Execution | `launcher-launch` | Classpath, argv, environment and child-process ownership. |
| Modpacks | `pack-lock`, `pack-resolver`, `pack-diff`, `pack-sync`, `pack-install`, `pack-workflow`, `pack-publish`, `pack-format-*`, `provider-*`, `repository-*` | Reproducible packs, formats, providers and publishing. |
| Facade | `launcher-api` | Stable commands, DTOs, startup recovery and the merged event stream. |
| Verification | `launcher-e2e` | Test-only scenarios over the real stack and one loopback origin. |

The modpack island is separate from the launcher stack. `pack-install` and
`pack-workflow` are the only crates that bridge into installation, storage and transfer;
no crate below the facade depends on a pack crate.

## Storage model

### Roots and categories

A data root contains `storage.json` plus the instance and storage trees. Storage is
divided into categories (`instances`, `objects`, `assets`, `libraries`, `versions`,
`runtimes`, `natives`, `metadata`, `installers`, `downloads`, `backups`, `cache`). Each
category can have several roots with a priority and an enabled flag, so large immutable
content can live on another disk while instances stay local. Resolution by category and
priority is centralized in `launcher-storage`.

```text
<data root>/
  launcher.json
  launcher.db
  storage.json
  auth/accounts.json
  cache/                      managed by launcher-cache
  logs/
  instances/<id>/
  storage/objects/sha256/<ab>/<rest>
  storage/assets/objects/<ab>/<rest>
  storage/assets/indexes/<id>.json
  storage/libraries/<group>/<artifact>/<version>/<file>
  storage/versions/vanilla/<id>/
  storage/versions/derived/<loader>/<id>/
  storage/runtimes/<os>-<arch>/java-<major>/
  storage/natives/<instance>/<launch>/
```

### Content-addressed objects

SHA-256 is the internal identity. A `put` streams the bytes into a temporary file on the
destination volume, hashes while writing, syncs, and only then renames the file into its
shard. A size or digest mismatch removes the temporary file; no final object is created.
Concurrent puts for the same digest collapse on an in-process lock and a cross-process
lock file.

SHA-1 objects are stored separately for legacy Mojang metadata. They are verification
inputs, not mutable identity.

### References and generations

An object is kept alive by references `(artifact, owner type, owner id, purpose)`. The
garbage collector plans from those references, applies a grace period, skips running
instances and active installs, and never deletes an object that a live generation or
installation still names.

An installation writes into a staging directory and, on commit, renames it to an
immutable generation directory and atomically rewrites the instance's active-generation
pointer. Readers see either the old generation or the new one. A journal records every
state transition, so startup recovery can finish a commit that was interrupted after the
rename or delete a staging tree that was never referenced.

### Instance layout

The instance manifest is the source of truth; the `instances` database row is a derived
index for listing and status. Mutable game data lives under the instance's `game/`
directory. Immutable files are linked from the shared store with hard links where
possible and copied otherwise.

### Cache and scratch space

`launcher-cache` is the single owner of temporary files, staging directories and small
in-memory caches. It is a typed facade over `cachegirl`, which owns the registry,
namespaces, quotas, ownership modes, leases, cleanup engine and crash recovery. The
facade adds launcher policy on top:

- one flat namespace per subsystem (`download-scratch`, `install-staging`,
  `processor-staging`, `runtime-staging`, `provider-http`, `diagnostics-repair`,
  `format-staging`, `diagnostics-bundles`) so one subsystem cannot see or release
  another's resources while the manager still enforces a total quota;
- a manager-wide default of 4 GiB / 50,000 resources plus per-namespace fairness quotas,
  and a 24-hour fallback TTL;
- RAII `TempFileGuard` / `TempDirGuard` values that delete on drop, and explicit
  `ResourceLease` values that keep a resource alive until released;
- a canonical-root check on every returned path, with `CacheError::Escape` when a path
  leaves the root.

Opening the manager creates `<data root>/cache`, writes an instance lock, reclaims stale
instance directories left by crashed runs and enables the shutdown sweep. Symlinks are
rejected. A crash leaves enough state for the next startup to recover; leased resources
are deferred to a later cleanup instead of being deleted underneath a live task.

The read-only `CacheSnapshot` feeds diagnostics: namespaces, resources, tracked bytes,
expired and pending resources, cleanup runs, released resources, freed bytes, active
leases and per-namespace usage.

The current integration uses `provider-http` for conditional metadata responses,
`install-staging` for extraction, `processor-staging` for per-run processor scratch,
`runtime-staging` for Java install directories, `diagnostics-repair` for repair staging
and `diagnostics-bundles` for finished support bundles. Downloads deliberately keep their
stable `.part` files and resume through the download manager rather than a cache
namespace. `format-staging` and `download-scratch` are registered presets available to
subsystems that adopt them.

## Network and transfer layer

Everything that fetches bytes goes through `launcher-download`. One `HttpTransport`
carries the User-Agent, connect and read timeouts, a bounded redirect policy, an 8 GiB
response-body ceiling (also enforced when a response never declares a length) and an
optional proxy. Accepted proxy schemes are `http`, `https`, `socks5h` and `socks5`;
`socks5h` resolves destination DNS through the proxy. `Debug`, the `NetworkSettings`
snapshot and `Transport::proxy_endpoint` render only `scheme://host:port`, so proxy
userinfo never reaches a log, event or error.

`LauncherConfig` forwards its proxy to the download, metadata and runtime clients.
Provider and repository clients each accept a proxy setting, but the facade does not
populate it yet, so modpack provider traffic and Git hosting calls use the
platform/environment proxy.

The scheduler keeps a global and a per-host concurrency cap plus a per-host request-rate
gate. `DownloadManager::set_limits` (and `update_config` for the live subset) validates
the limits, swaps the scheduler config and the rate gate, and wakes the dispatcher:
queued transfers start or wait under the new cap, while in-flight transfers keep their
slot and are never aborted by a limit change. Transport, retry policy, CAS and event
buffering are fixed for the manager's lifetime.

Concurrent requests for the same bytes collapse on a `TransferKey` (SHA-256 first, then
SHA-1, then the URL) into one transfer with many waiters. Assets take a separate path:
`fetch_assets` groups objects by SHA-1 so one object can be linked into every logical
path that needs it, then runs the groups through bounded `buffer_unordered` with the
plan concurrency clamped to 1–32. A user cancel or the first hard error trips a shared
abort token, which releases the manager tasks and temporary files still in flight;
verified files already ingested stay for a later resume. Install-critical assets use
normal priority rather than background.

## Installation flow

```text
InstallRequest
  -> validate request (no floating versions, sane concurrency, absolute custom Java)
  -> Mojang metadata: game version, asset index, Java requirement
  -> loader adapter (vanilla/fabric/quilt/forge/neoforge) -> merged profile
  -> resolver: classpath, natives, assets, installer libraries, conflicts
  -> InstallPlan (deterministic, serializable, persisted with every step)
  -> disk-space preflight
  -> download waves by priority
  -> verify size/hash -> CAS ingest -> link into the instance layout
  -> extract natives -> write version profile -> run approved processors
  -> verify -> storage transaction -> immutable generation commit -> Ready
```

The plan is the contract between planning and execution. It is stored in
`instance_installations` and each step has its own row, so a restart can resume, recover
or roll back without resolving metadata again. Verified files are never downloaded twice.

### Processor policy

Forge and NeoForge processors are third-party Java programs, so the policy is a hard gate
before any resolution or spawn, not a confirmation at the end:

- `ProcessorPolicy` is default-deny. Without user consent the plan fails with
  `ProcessorDenied::PolicyDisabled`; consent is one install run and is not remembered.
- The main-class allowlist comes from each processor jar's `META-INF/MANIFEST.MF`
  (`Main-Class`) and is derived from that installer only. An explicit allowlist plus
  `without_derivation()` pins it.
- The engine keeps `cwd` under staging, clears the environment, copies only an allowlist,
  caps wall-clock and JVM heap, and points standard JVM HTTP/HTTPS proxies at a closed
  loopback port when networking is not allowed. That network block is best effort: raw
  sockets need platform isolation.
- Commands are `java -cp <jar;classpath> <main> <args...>` with separate `OsString`
  arguments and no shell. Installer variables (`[coord]`, `{LIBRARY:...}`, `{ROOT}`,
  `{MINECRAFT_JAR}`, `{INSTALLER}`, `{LIBRARY_DIR}`, `{SIDE}`,
  `{MINECRAFT_VERSION}`) resolve exactly; unknown variables are typed errors and every
  rendered path is checked against staging.
- Embedded `maven/**` entries are extracted first. Missing libraries come only from the
  installer's own metadata or an HTTPS Maven fallback and must carry a SHA-1. Declared
  processor outputs are verified against their SHA-1, and a journal under staging makes a
  rerun skip completed work. NeoForge processors with no `outputs` are skipped only on a
  journal completion record.

## Launch flow

```text
manifest + merged version + resolved dependencies + JavaRuntime
  + instance settings + LaunchAuth + LaunchPaths
  -> LaunchPlanBuilder
  -> LaunchPlan { main class, argv, classpath, cwd, env, natives dir, log file }
  -> ProcessManager spawns one child process
  -> stdout/stderr ring buffer + per-instance log file
  -> ProcessStarted / Output / ProcessExited events
```

Every argument is a separate `OsString`; no shell is involved and no command string is
concatenated. The inherited environment is cleared and only curated variables are added.
Each launch gets its own native directory, log file and process record. Access tokens are
redacted from `Debug`, events, ring buffers and log files.

## Modpack flow

### Acquiring an import source

`pack-workflow::source` turns one of three source kinds into the local `ImportInput` the
format registry already understands:

- `Path` is a directory or archive on disk, hashed when it is a file.
- `Url` is an HTTP(S) archive download with an optional expected SHA-256. Only HTTPS is
  dialled, except plain HTTP to a loopback host for a local mirror. Userinfo is
  rejected, the body is capped at 512 MiB, and the download must begin with a ZIP
  signature before an adapter may parse it.
- `Git` is a repository plus a branch, tag or commit and an optional repository-relative
  subdirectory. The selector resolves to an immutable commit before any checkout; the
  checkout rejects symlinks, gitlinks and traversal and must contain `pack.toml` at the
  selected path.

A bare mirror per repository is reused from the cache root. Each URL download and Git
checkout lands in a per-call temporary tree owned by a `CleanupGuard`, so the review or
install caller decides how long it lives and a cancelled install leaves nothing behind.
`SourceProvenance` records the source kind, sanitized location, requested selector,
resolved commit, archive SHA-256 and subpath; an installed Git pack persists it as its
remote provenance, so a later update follows the same repository and commit history.

The facade's `detect_import`, `import_review` and `install_pack` still take a local
path. `ImportWorkflow::review_source` and `install_source(_cancellable)` are the entry
points that add URL and Git acquisition; wiring those fields into the desktop import bar
is still open.

### Import and install

```text
archive/directory
  -> format detection (structural evidence, never file name alone)
  -> importer -> normalized model + real override files
  -> review: cost, unresolved provider files, trust, loss report
  -> pack-install
       -> install the Minecraft base and loader through launcher-install
       -> resolve every artifact through a provider
       -> download with the shared download manager, verify external hashes
       -> compute SHA-256 and finalize a draft lock (or validate a final one)
       -> stage overrides in common/client/server order
       -> commit with a rollback descriptor
```

`pack-workflow` owns the orchestration around those steps:

- the importer registry probes every format adapter, records the evidence and refuses to
  guess when two formats tie;
- `review` detects, imports, hashes and explains cost, unresolved provider files, trust
  and loss, but resolves and installs nothing, so a CurseForge pack without an API key
  still shows exactly which files need resolution;
- `install` reuses the same normalized pack, creates the instance when asked, and hands
  the work to `pack-install`.

Imported `.mrpack` and CurseForge packs only carry SHA-1/SHA-512 or provider ids, so they
produce a **draft** lock (`LockStage::Draft`). A final lock requires SHA-256 on every
artifact and override. A draft may omit artifact SHA-256, but an entry must either carry
another verifiable hash or be resolvable by an immutable provider id (`Modrinth`,
`CurseForge`, `Git`, `ArtifactStore`); a bare `Direct` URL with no hash is rejected as
unverifiable. Overrides are materialized during import and always keep SHA-256.

A draft is never installed as final. The provider layer fills the real target, size and
at least one verifiable hash, the downloader verifies the external digest, computes
SHA-256, and only then does `finalize_lock` fill the missing digests, flip the stage to
Final, re-validate and re-stamp the release digest. `finalize_lock` refuses to overwrite
an existing SHA-256 with a different computed value. The canonical lock digest excludes
`stage` but includes the hashes, so a draft and its finalized form have different
digests once SHA-256 is added. `pack-lock::verify_lock` accepts a Draft with a
`draft_lock` warning; real inconsistencies still fail.

### Update and sync

An installed pack records its release, lock digest and base manifest in
`state/pack/installed-pack.json`. `pack-workflow::remote` resolves a selector to one
immutable tag/commit: a repository channel pointer such as `.clyro/channels.json`, a
local Git repository or a generic Git URL. A missing channel or file is a typed
`NotFound`; there is no "latest" fallback. `pack.toml` and `pack.lock.json` are read from
that exact commit.

`pack-sync` compares three states:

- **base** — the release currently installed;
- **local** — the instance directory as it looks now;
- **remote** — the release the user wants to move to.

Per-file policies (`managed`, `user_data`, `mergeable`, `preserve`, `generated`) decide
what is replaced, merged or left alone. A plan is pure and deterministic; applying it
stages changes and records a rollback descriptor. Remote deletions of pack-owned files
are backed up first, binary conflicts become user decisions, and user data is never
overwritten silently.

`pack-workflow::update` is the only writer of installed state. `check` builds the diff,
sync plan and review without downloading anything. `apply` executes the plan through a
`ProviderContentFetcher` (provider registry + download manager + CAS), pushes the previous
state into a bounded history, and only then rewrites `installed-pack.json`. `rollback`
syncs back to the last history entry through the same fetcher and executor.

### Publishing

`pack-publish` is staged so each part can fail independently:

1. `scan` walks the game directory with bounds, skips symlinks and personal data, and
   classifies every path with SHA-256/SHA-1.
2. `matching` finds the provider that owns each file by SHA-1, accepts explicit CurseForge
   ids, and records unmatched files plus the decision they need.
3. `plan` builds `pack.toml` and a Final or Draft `PackLock` with a preview. A broken lock
   is never produced.
4. `layout` builds the deterministic repository tree (`pack.toml`, lock, README,
   CHANGELOG, LICENSE, icon, overrides, releases) and re-verifies every byte it writes.
5. `publish` sends the tree as one multi-file commit through a `RepositoryProvider`, then
   creates a `v<semver>` tag, a release and the channel pointer merge.
6. `fork` clones an upstream, compares locks through `pack-lock`/`pack-diff`, and applies
   selected upstream changes.

GitHub uses Git Data (`blob` → `tree` with `base_tree` → `commit` → fast-forward ref);
GitLab uses the Commits API with create/update actions. A stale base commit is a typed
`Conflict`, and a host-refused fast-forward is mapped to the same error instead of a
force-push. Release channels are pointers at `.clyro/channels.json`, not floating mod
sets. Publishing is offline-first: a local pack and a Git URL are enough.

## Event model

Every lower crate owns a typed event stream. `launcher-api` subscribes once to each,
stamps a stable `OperationId`, and republishes one `LauncherEvent` enum:

- domain events (instance state and installation lifecycle);
- installation steps and progress;
- download queue, transfer and verification events;
- game process output and exit;
- Java runtime discovery, install and selection;
- metadata catalog results;
- maintenance progress (GC, relocation, integrity, backup, import/export);
- account and session changes;
- typed errors suitable for a toast.

Progress is throttled per key to at most one event every 100 ms, or when completion moves
by at least 1%, so a fast transfer cannot flood the gpui thread. The broadcast buffer is
bounded; a slow subscriber drops the oldest events. No event carries a token, an
authorization header, a URL with a signed query or file contents beyond already-redacted
game log lines.

### Desktop bridge

The gpui package never subscribes to lower crates. `src/client.rs` owns one dedicated
multi-thread tokio runtime and exactly one `Launcher`:

- `LauncherClient::start` returns before `Launcher::open` finishes; a `watch` channel
  reports `Opening`, `Ready` or the startup error, so the first frame renders a real
  loading state;
- every command is spawned on that runtime, awaits the facade and returns its typed
  result; a command issued before startup waits for the phase instead of panicking on a
  missing runtime context;
- one background task forwards `LauncherEvent`s into a bounded `mpsc`
  (`EVENT_BRIDGE_CAPACITY = 1024`). A slow UI blocks the producer instead of growing an
  unbounded queue, and one drain returns at most 64 events so the window can paint
  between bursts;
- a single gpui event pump reduces each batch through `AppState::apply_event`, which
  updates lightweight rows and returns a refresh mask; snapshot reads are throttled so a
  chatty install cannot flood the facade.

`LauncherClient::drop` uses `shutdown_background`, because the facade's pumps do not end
on their own and joining them would hang window close.

## Integrity and repair

Repair is scan → plan → repair, never a reinstall:

1. `IntegrityService` reads the instance manifest, object references and the catalog and
   compares expected size/hash with what is on disk. The scan is read-only and reports
   missing, truncated, mismatched, orphaned and unreferenced findings.
2. A plan keeps only files that are actually broken. Referenced libraries, assets and
   objects are re-fetched through the normal download manager into cache staging, verified
   again, ingested into the CAS and re-linked. Valid files are never downloaded twice.
3. References and generations are restored after the bytes land. A user-data guard keeps
   worlds, options and other mutable instance files out of the repair path.
4. Cancellation and retries are supported, and the before/after `RepairReport` records
   planned, repaired, skipped, unrepaired and failed counts plus bytes downloaded.

The desktop only enables **Repair** after a scan, and the confirmation says that game
files are re-fetched while user files are untouched.

## End-to-end suite

`launcher-e2e` is a test-only crate (`publish = false`) that assembles the real database,
storage, CAS, download manager, metadata clients, install engine, pack workflows, sync
and launch planner. The only stand-ins are at external boundaries: one loopback HTTP/1.1
origin that serves generated metadata, Maven jars and sidecars, asset objects and pack
artifacts (with `HEAD`, `Range`, delay and corruption controls), and a fake Java
executable path that is never spawned.

The current scenarios cover:

1. fresh data root → vanilla install → ready manifest → launch plan;
2. Fabric install through the real adapter and Maven sidecars → derived profile;
3. generated `.mrpack` → review → install → final SHA-256 lock;
4. release A → release B update with a user-edited config and rollback;
5. a three-way text merge across A → B → rollback, with no missing content and
   consistent state, digest, base manifest and history;
6. shared CAS objects surviving instance deletion, then GC removing only unreferenced
   bytes;
7. integrity scan → repair of only the corrupt library and missing asset → clean scan;
8. two parallel installs deduplicating one shared artifact through the download manager;
9. cancel mid-download, reopen the launcher, resume without re-fetching verified files;
10. a facade install that fetches Minecraft assets from a configured local mirror.

The last full workspace gate ran 1,776 passing tests with 0 failures and 1 ignored test
(a live-JVM test) across 139 suites; the 10 scenarios above are part of that count.
Suites added afterwards cover proxy passthrough and live download limits, plus URL and
Git import sources, and run in the same workspace gate.

## Benchmarks

`launcher-bench` is a workspace member (`publish = false`) with criterion 0.8.2 and a
single `harness = false` target. It measures the hot paths that dominate an install and
an update, using deterministic temporary fixtures with no network and no JVM:

- `launcher-utils`: SHA-256 and SHA-1 throughput on 1 MiB and 16 MiB inputs,
  `atomic_write_json`, `safe_join` accept and reject;
- `launcher-storage`: CAS `put_file` at 4 KiB and 1 MiB, `verify` cache hits and
  `link_into` hardlinking;
- `pack-core`/`pack-lock`: parsing a 40-dependency manifest and a 40-artifact lock,
  canonical digest and `verify_lock`;
- `launcher-resolver`: inheritance merge and full resolution of 200 libraries;
- `pack-sync`: a 1,000-file sync plan; `pack-diff`: a ~250 KiB text diff.

Representative results on the development laptop (Windows, GNU toolchain, rustc 1.100,
opt-level 3) are 572 µs for SHA-256 over 1 MiB, 14 ms for a 1 MiB CAS put, 292 µs to
verify a 40-artifact lock, 3.14 ms for the 1,000-file sync plan and 2.13 ms for the
250 KiB diff. Treat sub-10% differences as noise on this machine. The benchmark crate
is not part of the desktop dependency graph.

The known hotspots at this size are the per-file CAS materialize overhead (a SQLite
lookup plus a blocking-pool hop dominates a hardlink that takes microseconds), the
file-and-directory fsync in `atomic_write_json`, `pack-sync` recompiling its glob sets on
every plan, and the resolver cloning each parent version during a merge. None of them is
a correctness problem; they are the first places to profile before optimizing.

## Security boundaries

1. **Network input is hostile.** Metadata, provider responses, redirects and Git objects
   are validated: bounded response sizes (8 GiB default download ceiling), redirect
   limits, host checks, timeouts and typed errors. A redirect chain that starts on the
   public internet may not enter loopback, link-local or a private range. Plain HTTP is
   allowed only for loopback when the policy explicitly opts in.
2. **Archives are hostile.** Every ZIP passes an archive gate before extraction: entry
   count, total and per-file size, compression ratio, depth, absolute/`..`/drive paths,
   symlinks, encryption, duplicate and case-colliding names.
3. **Paths are hostile.** `launcher-utils` owns the lexical and canonicalization gate.
   Callers cannot join an untrusted relative path outside its root.
4. **Installer code needs consent.** Processor execution is default-deny and allowlisted;
   the JVM network block is best effort, not an OS sandbox.
5. **Secrets stay out of content.** OAuth tokens and API keys live in the OS credential
   store. Manifests, locks, logs, events, error strings and diagnostic bundles never
   contain them. The CurseForge API key is user-provided at runtime.
6. **Distribution rules are enforced.** A provider returns a download URL only when the
   project's redistribution setting permits it; a missing URL is never guessed.
7. **Git credentials are scoped.** Remote URLs keep a sanitized form for logs; errors
   scrub userinfo, query strings and live tokens. Checkout rejects traversal and
   symlinks.
8. **The UI is not trusted with logic.** It receives DTOs and display paths, never
   database handles, filesystem handles or tokens.

[SECURITY_MODEL.md](SECURITY_MODEL.md) expands each boundary into what is enforced, what
is only best effort and what a pack can still do by design.

## Failure and recovery

- SQLite runs in WAL mode with foreign keys and a busy timeout; migrations are versioned
  and idempotent. Blocking calls hop to a blocking pool, so a connection lock is never
  held across an await.
- Downloads persist their state and resume from a `.part` file with an HTTP `Range`.
  Startup recovery re-verifies completed rows, truncates oversized partials and requeues
  the rest.
- Installation plans and steps are persisted. Startup recovery reconciles an
  already-committed generation, rolls back partial staging, and otherwise leaves the
  attempt paused for an explicit resume; verified files are kept either way.
- Installation transactions use a journal and an atomic pointer, with recovery on the
  next open.
- GC and relocation take a maintenance lock and keep durable job records, so a crash
  cannot leave a half-moved storage root.
- The cache manager recovers stale instance directories on open, defers leased resources
  to a later cleanup and runs a shutdown sweep when possible; a killed process leaves
  nothing that blocks the next start.
- Network failures surface as typed errors with a suggested action; offline mode keeps
  installed instances launchable.

## Extension points

- **Loader:** implement the loader adapter and register it; the install engine only asks
  the registry for the requested loader.
- **Pack format:** implement `PackImporter`/`PackExporter` in a new `pack-format-*` crate
  and register it with the format registry.
- **Content provider:** implement `ContentProvider` and register it; transport stays in
  the provider crate.
- **Repository host:** implement `RepositoryProvider`; publishing already works with one
  multi-file commit plus optional tag, release and channel pointer.
- **Storage backend:** add a storage root or a category root; the manager, CAS and GC
  already resolve categories by priority.
