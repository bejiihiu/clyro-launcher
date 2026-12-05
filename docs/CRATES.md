# Crate map

The workspace contains 47 packages: the gpui desktop package, 44 library crates, one
test-only end-to-end crate and one benchmark crate. The dependency tables below come from
the actual manifests (`cargo metadata --no-deps`), not from an intended layout.
Dependencies point in one direction only: a crate may use anything below it, never the
reverse, and no cycle is allowed. `internal dependencies` lists only workspace crates;
external crates are in each manifest.

## Direction of dependency

```text
T0  launcher-utils, auth-core
T1  credential-store, launcher-cache, launcher-db, pack-core, pack-security,
    auth-microsoft, auth-offline, auth-storage
T2  launcher-core, launcher-metadata, pack-format-api, pack-lock, pack-resolver,
    repository-api, repository-git, minecraft-auth
T3  launcher-storage, launcher-resolver, pack-diff, pack-format-native,
    pack-format-modrinth, pack-format-curseforge, pack-format-prism,
    pack-format-packwiz, provider-modrinth, provider-curseforge,
    provider-direct-http, provider-artifact-store, provider-git,
    repository-github, repository-gitlab
T4  launcher-download, launcher-backup, pack-sync, pack-publish
T5  launcher-install, launcher-runtime, launcher-diagnostics,
    launcher-bench (benchmark-only)
T6  launcher-launch, pack-install
T7  pack-workflow
T8  launcher-api
T9  launcher-e2e (test-only), clyro-launcher (gpui desktop)
```

A tier is the longest internal dependency path, so a crate may use anything in a lower
tier. The exact edges are in the tables below. `launcher-api` is the only crate the
desktop application calls.

The pack island (`pack-*`, `provider-*`, `repository-*`) is deliberately separate from the
launcher stack. `pack-install` and `pack-workflow` are the only bridges: they may use
`launcher-install`, `launcher-storage`, `launcher-download` and the database, while the
launcher crates below the facade never depend on a pack crate. `launcher-api` wires both
sides for the UI.

## Foundational

| Crate | Responsibility | Internal dependencies |
| --- | --- | --- |
| `launcher-utils` | Shared primitives: hashing, atomic filesystem writes, untrusted-path, archive and network-host guards, ids, time, retry, locks, OS dirs. | none |
| `auth-core` | Account, profile, session, secret-token, provider and storage contracts; no network or filesystem code. | none |
| `credential-store` | OS keyring-backed secret storage with a non-secret metadata index and typed locked/unavailable errors. | `launcher-utils` |
| `launcher-cache` | One registry for temporary files, staging directories and bounded in-memory caches over `cachegirl`: namespaces, quotas, leases, RAII guards and recovery. | `launcher-utils` |
| `launcher-db` | Embedded SQLite schema, forward-only migrations and typed repositories; the only crate that talks to SQLite. | `launcher-utils` |
| `pack-core` | Format-neutral modpack model, TOML/JSON schema, validation, migrations, canonical digest and lock finalization. | `launcher-utils` |
| `pack-security` | ZIP safety gate, URL trust policy, Ed25519 release signatures and script consent classification. | `launcher-utils` |
| `auth-microsoft` | Microsoft device-code/PKCE, Xbox Live, XSTS, Minecraft services and entitlement chain. | `auth-core` |
| `auth-offline` | Offline provider with Java-compatible UUIDs; never claims a licensed session. | `auth-core` |
| `auth-storage` | In-memory and JSON metadata backends with tokens kept in a separate secret store. | `auth-core` |

## Instance and launcher core

| Crate | Responsibility | Internal dependencies |
| --- | --- | --- |
| `launcher-core` | Instance ids, manifest schema, lifecycle state machine, paths and domain events. | `launcher-db`, `launcher-utils` |
| `launcher-storage` | Multi-root storage manager, CAS, assets, Maven libraries, version profiles, references, installation transactions, GC and relocation. | `launcher-core`, `launcher-db`, `launcher-utils` |
| `launcher-metadata` | Mojang, Fabric, Quilt, Forge and NeoForge clients, parsers and the metadata cache. | `launcher-db`, `launcher-utils` |
| `launcher-resolver` | Maven coordinates, OS/arch/feature rules, inheritance, dependency/native resolution and conflict reports. | `launcher-metadata`, `launcher-utils` |
| `launcher-download` | One download manager: priority scheduling, per-host limits, `.part` resume, hash-while-writing, dedupe, persistence and recovery. | `launcher-db`, `launcher-storage`, `launcher-utils` |
| `launcher-install` | Install plans, loader adapters, vanilla/Fabric/Quilt/Forge/NeoForge pipelines, processor policy, install staging and transactional commit. | `launcher-cache`, `launcher-core`, `launcher-db`, `launcher-download`, `launcher-metadata`, `launcher-resolver`, `launcher-storage`, `launcher-utils` |
| `launcher-runtime` | Java discovery, Mojang/Adoptium provisioning, compatibility checks, selection, managed updates and runtime staging. | `launcher-cache`, `launcher-db`, `launcher-download`, `launcher-metadata`, `launcher-storage`, `launcher-utils` |
| `launcher-launch` | Auth redaction, argument expansion, classpath, per-launch natives, environment and game process management. | `auth-core`, `launcher-core`, `launcher-metadata`, `launcher-resolver`, `launcher-runtime`, `launcher-storage`, `launcher-utils` |
| `launcher-backup` | Scoped backup/restore, deterministic archives and portable instance import/export. | `launcher-core`, `launcher-db`, `launcher-storage`, `launcher-utils` |
| `launcher-diagnostics` | Logging and redaction, metrics, integrity scan/repair, repair staging and the diagnostic bundle. | `launcher-cache`, `launcher-core`, `launcher-db`, `launcher-download`, `launcher-storage`, `launcher-utils` |
| `launcher-api` | Stable facade, command DTOs and the merged UI event stream; owns startup recovery and wires every launcher, pack, provider and repository crate. | `credential-store`, `launcher-backup`, `launcher-core`, `launcher-db`, `launcher-diagnostics`, `launcher-download`, `launcher-install`, `launcher-launch`, `launcher-metadata`, `launcher-resolver`, `launcher-runtime`, `launcher-storage`, `launcher-utils`, `minecraft-auth`, `pack-core`, `pack-diff`, `pack-format-api`, `pack-install`, `pack-publish`, `pack-resolver`, `pack-security`, `pack-sync`, `pack-workflow`, `provider-artifact-store`, `provider-curseforge`, `provider-direct-http`, `provider-git`, `provider-modrinth`, `repository-api`, `repository-git`, `repository-github`, `repository-gitlab` |

`launcher-api` exposes the modpack workflow, catalog, import review, install, export,
update/sync/rollback, publish, fork and trust commands through its `modpack` module. It
does not yet expose content or world commands.

## Authentication

| Crate | Responsibility | Internal dependencies |
| --- | --- | --- |
| `minecraft-auth` | Facade that wires one storage backend and the providers into the calls a launcher needs. | `auth-core`, `auth-microsoft`, `auth-offline`, `auth-storage` |

## Modpack model and sync

| Crate | Responsibility | Internal dependencies |
| --- | --- | --- |
| `pack-lock` | Builds, verifies, fingerprints, atomically writes and diffs `pack.lock.json`. | `launcher-utils`, `pack-core` |
| `pack-resolver` | Provider contracts, constraint propagation, candidate selection and conflict reporting for pack dependencies. | `launcher-utils`, `pack-core` |
| `pack-diff` | Release-to-release, file-level and instance three-way diffing with Markdown rendering. | `launcher-utils`, `pack-core`, `pack-lock` |
| `pack-sync` | Base/local/remote snapshots, per-file policies, three-way plan and transactional apply with rollback. | `launcher-utils`, `pack-core`, `pack-diff`, `pack-lock` |
| `pack-install` | Resolves pack artifacts, installs the Minecraft base, finalizes draft locks, layers overrides and commits one pack installation. | `launcher-core`, `launcher-db`, `launcher-download`, `launcher-install`, `launcher-storage`, `launcher-utils`, `pack-core`, `pack-lock`, `pack-resolver` |
| `pack-workflow` | Orchestrates format detection, import review, install, remote channel resolution, update, rollback and sync. | `credential-store`, `launcher-core`, `launcher-db`, `launcher-download`, `launcher-install`, `launcher-storage`, `launcher-utils`, `pack-core`, `pack-diff`, `pack-format-api`, all five format crates, `pack-install`, `pack-lock`, `pack-resolver`, `pack-sync`, `repository-api`, `repository-git` |
| `pack-publish` | Scans an instance, matches files to providers, plans a final/draft lock, builds the repository tree, publishes and forks upstreams. | `credential-store`, `launcher-core`, `launcher-utils`, `pack-core`, `pack-diff`, `pack-lock`, `provider-curseforge`, `provider-modrinth`, `repository-api`, `repository-git` |

## Pack formats

| Crate | Responsibility | Internal dependencies |
| --- | --- | --- |
| `pack-format-api` | `PackImporter`/`PackExporter` contracts, format detection and the shared loss report. | `launcher-utils`, `pack-core`, `pack-security` |
| `pack-format-native` | Native `.lpack` / `pack.toml` import and deterministic export. | `launcher-utils`, `pack-core`, `pack-format-api`, `pack-security` |
| `pack-format-modrinth` | Modrinth `.mrpack` import as a draft lock and deterministic export. | `launcher-utils`, `pack-core`, `pack-format-api`, `pack-lock`, `pack-security` |
| `pack-format-curseforge` | CurseForge `manifest.json` import with provider-resolvable draft artifacts and export. | `launcher-utils`, `pack-core`, `pack-format-api`, `pack-lock`, `pack-security` |
| `pack-format-prism` | Prism/MultiMC instance archive import and export with user-data separation. | `launcher-utils`, `pack-core`, `pack-format-api`, `pack-lock`, `pack-security` |
| `pack-format-packwiz` | Packwiz `pack.toml`/`index.toml`/`*.pw.toml` import and export. | `launcher-utils`, `pack-core`, `pack-format-api`, `pack-lock`, `pack-security` |

## Providers and Git

| Crate | Responsibility | Internal dependencies |
| --- | --- | --- |
| `provider-modrinth` | Modrinth API v2 search, project/version lookup, hash lookup, provider HTTP cache and opt-in publishing. | `credential-store`, `launcher-cache`, `launcher-utils`, `pack-core`, `pack-resolver` |
| `provider-curseforge` | CurseForge API client with runtime API key, distribution gate and download-URL fallback. | `credential-store`, `launcher-utils`, `pack-core`, `pack-resolver` |
| `provider-direct-http` | Plain-URL provider with host trust checks, bounded redirects and header-only metadata. | `launcher-utils`, `pack-core`, `pack-resolver`, `pack-security` |
| `provider-artifact-store` | S3-compatible presigning, static HTTP and local-directory artifact stores. | `credential-store`, `launcher-utils`, `pack-core`, `pack-resolver` |
| `provider-git` | Resolves full commit ids to bounded blobs in a local content-addressed cache; never runs `git`. | `launcher-utils`, `pack-core`, `pack-resolver` |
| `repository-api` | Neutral publish request/response types, channel pointers and the shared repository error taxonomy. | `pack-core` |
| `repository-git` | Clone, fetch, inspect, commit, tag, checkout and fast-forward push through libgit2. | `credential-store`, `launcher-utils` |
| `repository-github` | GitHub REST reads plus one multi-file Git Data commit, tag, release and asset upload. | `credential-store`, `launcher-utils`, `repository-api` |
| `repository-gitlab` | GitLab API v4 reads plus one commits-API publish, tag, release and uploaded assets. | `credential-store`, `launcher-utils`, `repository-api` |

## Verification and desktop

| Package | Responsibility | Internal dependencies |
| --- | --- | --- |
| `launcher-e2e` | Test-only (`publish = false`) end-to-end scenarios over the real facade, database, storage, CAS, download, metadata, install, pack, sync and launch stack, with one loopback HTTP origin. | `credential-store`, `launcher-api`, `launcher-core`, `launcher-db`, `launcher-diagnostics`, `launcher-download`, `launcher-install`, `launcher-metadata`, `launcher-storage`, `launcher-utils`, `pack-core`, `pack-format-api`, `pack-install`, `pack-lock`, `pack-resolver`, `pack-security`, `pack-sync`, `pack-workflow`, `provider-direct-http`, `repository-git`; launch/runtime/resolver in dev-dependencies |
| `launcher-bench` | Benchmark-only (`publish = false`) criterion target for hashing, CAS, pack parse/lock, resolver, sync planning and text diffing; no network or JVM. | `launcher-db`, `launcher-metadata`, `launcher-resolver`, `launcher-storage`, `launcher-utils`, `pack-core`, `pack-diff`, `pack-lock`, `pack-sync` |
| `clyro-launcher` | gpui desktop application: instances, versions, Java, downloads, modpacks, storage, backups, diagnostics, accounts and settings. | `launcher-api` |
