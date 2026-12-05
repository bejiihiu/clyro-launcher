# Using Clyro Launcher

This guide walks through the desktop application as it ships in this repository. Every
button named here calls the real `launcher-api` facade: there is no demo mode and no mock
data. Screens that are not implemented yet are listed at the end instead of being
described as if they worked.

Clyro is local-first. It does not need a backend account, and a fully installed instance
launches without any network access.

## Start the launcher

Build and run the desktop app:

```bash
cargo run
```

The first build compiles gpui and can take several minutes. Later starts reuse the build
cache.

On startup the launcher:

1. resolves and creates the data root;
2. opens the SQLite database and runs forward migrations;
3. loads `storage.json` and probes every configured storage root;
4. recovers interrupted downloads, installations, storage transactions and garbage
   collection jobs;
5. starts Java discovery;
6. opens the credential store and loads accounts.

While that happens the window shows `Opening the launcher`. If opening fails, the
Instances and Accounts screens show the typed error code and message, and Diagnostics
has the launcher log.

The left rail is grouped into `LIBRARY` (Instances, Installations, Downloads, Modpacks),
`MANAGE` (Versions, Java, Accounts, Storage, Backups) and `SYSTEM` (Diagnostics), with
Settings and the active account pinned to the bottom. When offline mode is on, an
offline banner sits under the title bar.

## 1. First run

### Data folder

Clyro keeps everything under one data root. The default is the operating system's local
application-data directory:

- Windows: `%LOCALAPPDATA%`
- Linux: `~/.local/share`
- macOS: `~/Library/Application Support`

The exact path is shown in **Settings → LIBRARY → Data folder**. The directory contains:

```text
launcher.json     configuration
launcher.db       SQLite index and job state
storage.json      storage roots by category
instances/        one directory per instance
storage/          shared objects, assets, libraries, versions, runtimes
cache/            disposable staging and response caches
logs/             launcher logs
auth/             account metadata; tokens stay in the OS credential store
```

The desktop app does not offer a data-root picker. To use another location, quit the app
and set an absolute `dataRoot` in the `launcher.json` that lives in the default data
folder (that file is always the boot configuration), then start the app again:

```json
{
  "dataRoot": "D:\\Clyro"
}
```

Moving individual storage categories later is supported from the Storage screen without
moving the database or instance directories.

### Java

The launcher discovers JVMs at startup from `JAVA_HOME`, `PATH` and the usual OS install
locations. Open **Java** to see the inventory: major version, vendor, architecture,
operating system, source (`system` or `managed`), full version, and which instances use
or pin it.

- **Scan runtimes** re-runs discovery.
- **Install runtime** opens a dialog where you choose the vendor (`Mojang managed` or
  `Adoptium Temurin`) and the Java major. Managed runtimes live under the `runtimes`
  storage category.
- **Set default** makes a runtime the fallback for instances that do not pin one.
- **Verify** checks that a managed runtime still starts.
- **Remove** deletes a managed runtime directory after confirmation. Instances that pin
  it will need another runtime before they can launch.

The **INSTANCE COMPATIBILITY** section lists each instance and the Java major its
manifest requires. A missing major gets an **Install Java N** shortcut.

You can browse, install files and create instances without Java; a launch needs a
compatible runtime.

### Account

Open **Accounts**. An offline profile is enough to launch the game locally:

1. Choose **Add offline profile** (or **Add profile** when the list is not empty).
2. Enter a name of 3–16 characters. Offline profiles have no password and are intended
   for local or LAN play.
3. Choose **Add profile**.
4. Press **Use** on a profile to make it active. The sidebar shows the active name and a
   status dot.

A Microsoft account additionally proves game ownership for online servers:

1. Open **Settings → ACCOUNTS**.
2. Paste an Azure application (client) ID that Mojang has approved
   (`aka.ms/mce-reviewappid`) and choose **Save**.
3. Restart the launcher so the ID is applied.
4. Open **Accounts** and choose **Sign in with Microsoft**.
5. The dialog shows a short device code and a link. Finish the sign-in in your browser;
   Clyro checks the Minecraft licence before storing the account.

Tokens are written to the OS credential store. The UI, logs, events, manifests and
diagnostic bundles never display them. If no client ID is configured, the Accounts screen
says so and Microsoft sign-in stays unavailable; offline profiles still work.

## 2. Create an instance

1. Open **Instances** and choose **New Instance**.
2. Fill in **Instance name**.
3. Fill in **Minecraft version**. The Versions screen can prefill this from the real
   Mojang catalog, including releases, snapshots and legacy versions.
4. Pick a loader tab: **Vanilla**, **Fabric**, **Quilt**, **Forge** or **NeoForge**.
   For a non-vanilla loader, fill in **Loader version**.
5. Choose **Create instance**.

Creation and installation are one operation. The launcher resolves metadata, builds a
deterministic install plan, downloads and verifies every file, ingests it into the shared
object store, extracts natives, writes the version profile and commits an immutable
generation. The instance card reports `Installing files` with progress and switches to
`Install the game before launching` only if the install is incomplete.

Every instance has its own heap limits. Open the instance inspector and use the
**Memory** min/max steppers; the values are clamped to a safe range, saved in instance
settings and used on the next launch. Without an override the manifest's values apply.
**Settings → GAME → Default memory** sets the starting heap for newly created
instances; that default is a session setting and is not written to `launcher.json`.
New instances use Java selection `Auto`; per-instance Java strategy editing is not
exposed yet.

If the launcher is closed mid-install, startup recovery reconciles the persisted plan,
rolls back partial staging and keeps every verified file. The instance inspector then
shows a **Resume** action for the paused attempt, which continues without downloading
verified files again. A failed or interrupted install is never launchable. A ready
instance also has an **Update** action, which re-runs the pinned game and loader plan
through the same plan and generation commit; the previous generation stays active until
the new one commits. Previous-generation rollback is not exposed by the desktop yet.

### Forge and NeoForge processor consent

Forge and NeoForge installers contain third-party Java processors. Clyro never runs them
silently. When a plan needs one, a **Consent** dialog explains:

- the run is allowed **one install run only, not remembered**;
- main classes are limited to those derived from the installer's own jar manifests;
- the working directory is staging only; the instance is untouched until commit;
- wall-clock and heap are capped per processor;
- declared outputs are verified against SHA-1 before commit;
- networking is blocked best effort by pointing the JVM proxies at a closed loopback
  port, but a JVM is not an OS sandbox.

Choose **Allow once** to continue or **Deny** to cancel. Denying leaves the instance
untouched.

## 3. Install or update a modpack

Open **Modpacks**. It has three tabs: **Discover**, **Installed** and **Publish**.

### Install from an archive or folder

1. On **Discover**, find **Install from a file or folder**.
2. Enter a **Pack archive or folder**. Accepted inputs are native `.lpack` packs,
   Modrinth `.mrpack`, CurseForge modpack ZIPs, Prism/MultiMC archives, Packwiz folders
   and unpacked pack directories.
3. Choose **Detect & review**. Detection is based on archive structure and evidence, not
   the file extension.
4. The review shows the detected format, lock stage, download size, required and
   embedded files, files only a provider can resolve, the trust report and the loss
   report. Use **Validate archive** to re-run the archive safety gate.
5. Decide whether to **Include optional content** and whether to **Fail on loss**. The
   second option refuses the install instead of accepting an approximation.
6. If the review lists trust warnings, acknowledge them with **I understand the trust
   warnings**.
7. Choose **Install**. While it runs the button shows **Installing…**, a **Cancel
   install** action appears, and progress arrives through pack events.

Forge and NeoForge packs may open the same processor consent dialog described above.

An imported `.mrpack` or CurseForge pack usually produces a **draft** lock because those
formats carry SHA-1/SHA-512 or provider ids but not SHA-256. Installation resolves every
artifact, verifies the external hash, computes SHA-256 and finalizes the lock. A draft is
never treated as a final release.

### Import from a URL or a Git repository

The import engine can acquire a pack from three source kinds:

- a local archive or directory;
- an HTTP(S) archive URL, with an optional expected SHA-256;
- a Git repository at a branch, tag or commit, with an optional repository-relative
  subdirectory that contains `pack.toml`.

A URL download must be HTTPS, or plain HTTP only for a loopback mirror; it may not embed
userinfo, is capped at 512 MiB and must start with a ZIP signature before any format
adapter sees it. A Git source resolves the branch, tag or commit to an immutable commit
before checkout, rejects symlinks, gitlinks and path traversal, and requires a
`pack.toml` at the selected subpath. Acquired sources live in a temporary cache tree that
is removed when the review or install finishes. For an installed Git pack, the sanitized
repository, the resolved commit and the optional subpath are recorded as provenance so
updates can follow the same source.

The pack import workflow exposes all three source kinds through `review_source` and
`install_source`. The desktop **Install from a file or folder** field currently accepts
only a local path: URL and Git fields are not wired into Discover yet. Download a pack
archive and import it from disk, or use the publish/fork forms for a Git remote.

### Manage an installed pack

The **Installed** tab lists every instance linked to a pack, with release, runtime and
update state. Each row has:

- **Check** — resolve the remote channel and review a new release;
- **View diff** — open the update review with added, removed and changed files,
  conflicts, breaking changes and three-way merge information;
- **Sync** — apply the reviewed update;
- **Rollback** — return to the previous recorded pack state;
- **Export** — export the pack in a chosen format;
- **Fork** — compare with an upstream and fork the instance;
- **Detach** — remove the pack link; installed files stay on disk.

**Check all** refreshes every linked pack. **Refresh** reloads the list.

The update review is a three-way comparison between the last installed release, the
current local directory and the remote release. Files are classified by policy
(`managed`, `user_data`, `mergeable`, `preserve`, `generated`). User data is never
overwritten silently, remote deletions are backed up first, and binary conflicts become
explicit decisions. **Apply update** is transactional and records a rollback descriptor;
**Rollback** uses it.

### Discover catalog

The catalog searches Modrinth and CurseForge through their real APIs and shows source
badges, game-version/loader/type filters, a result window and a project page with version
and file selection. The catalog is read-only: to install a project, download its pack
archive or clone its repository and use the import bar. CurseForge searches and files
need a runtime API key; enter it under **CurseForge API key** on the Discover tab. The key
is stored in the credential store, never in `launcher.json`.

## 4. Export and publish

### Export a pack

1. On **Installed**, choose **Export** on a pack row.
2. Pick a **FORMAT**: `native`, `Modrinth`, `CurseForge`, `Prism` or `Packwiz`.
3. Enter a **Destination folder**.
4. Choose **Preview loss** to see what the target format cannot represent.
5. Optionally enable **Fail on loss** to reject an approximation.
6. Choose **Export**. The dialog reports the written path.

### Publish to Git

1. Open **Publish** and select the linked instance.
2. Choose a **GIT HOST**: `GitHub`, `GitLab` or `Generic Git`.
3. Choose a **CHANNEL**: `stable`, `beta`, `alpha` or `development`.
4. Fill in **Pack id**, **Display name**, **Version** (SemVer), optional **Tag**,
   and either **Owner** + **Repository** (GitHub/GitLab) or **Clone URL** (generic Git).
5. Fill in **Branch**, **Summary** and **Changelog / release notes**.
6. Choose **Scan preview** to see the files, matched providers, unmatched files,
   distribution warnings and the planned lock stage.
7. Use **Dry run** to validate the whole publish without pushing.
8. Choose **Publish**. A successful result shows the repository, commit, tag and release
   link; **Copy link** copies it.

Publishing writes `pack.toml`, `pack.lock.json` and the override tree in one multi-file
commit, then creates the tag, release and channel pointer. A stale base commit is a typed
conflict, not a force-push.

### Fork and compare

On **Installed**, choose **Fork**:

- **Compare only** fetches the upstream and shows the lock diff and changelog.
- **Follow upstream** attaches the instance to the upstream commit without touching
  files.
- **Fork instance** creates a new instance from the upstream under **Fork name**.

The form takes an **Upstream Git URL**, a **Branch** and a **Fork name**.

## 5. Downloads

Open **Downloads** for the real transfer queue. Filters are **All**, **Active**,
**History** and **Failed**. Each row shows source, byte progress, speed and state.

- **Add URL** opens **Add a download**: `URL`, `Destination path`, optional
  `Expected size (bytes)`, `SHA-1` and `SHA-256`, then **Enqueue**. A size or hash
  mismatch fails the task instead of accepting the file.
- **Pause** and **Resume** stop and continue a transfer.
- **Retry** requeues a failed or cancelled transfer.
- The trash button removes a row.
- **Clear finished** removes completed history.

Concurrency is configured at the top: global and per-host transfer limits plus the
metadata request rate. **Save limits** applies the new values to the running scheduler
immediately: queued transfers start or wait under the new cap, and in-flight transfers
keep their slot. Global is bounded to 1–64, per-host may not exceed global, and the
request rate must be non-zero when set. Timeouts, redirects, the proxy and offline mode
are separate **Settings → NETWORK** values that apply on the next start.

Downloads persist their state. Startup recovery re-verifies completed files, truncates
oversized partials and requeues the rest.

## 6. Storage roots, relocation and garbage collection

Open **Storage**. The table shows each root's path, category, priority, free space and
health. Lower priority wins when several enabled roots serve the same category.

- **Add root** opens **Add a storage root**: `Root name`, `Absolute path`, a **Category**
  (`instances`, `objects`, `assets`, `libraries`, `versions`, `runtimes`, `natives`,
  `metadata`, `installers`, `downloads`, `backups`, `cache`), a **Priority** and
  **Add root**.
- **Disable** / **Enable** takes a root out of selection without touching its files.
- The trash button removes the root from the configuration. It does **not** delete files
  under that path; the confirmation says so.

### Relocation

1. Pick the source root chip.
2. Enter a **New root id** and an **empty absolute path** on the target disk.
3. Choose **Estimate**. The estimate reports files, bytes, target free space and any
   blockers; it moves nothing.
4. Choose **Apply move** and confirm. A **Cancel** action appears while the copy runs.

Relocation copies the tree, re-hashes every object, switches `storage.json` atomically
and only then removes the old root. Instances cannot launch while the switch is active.
Cancelling stops the copy before the atomic switch, so the old root stays authoritative.
A crash leaves a durable migration record; the old root stays authoritative until the
switch commits.

### Garbage collection

1. Choose **Dry run**. The plan lists candidates, reasons, idle time, reclaimable bytes,
   considered objects and kept objects.
2. Choose **Apply plan** and confirm the exact count and byte estimate. A **Cancel**
   action appears while the apply runs.

Apply deletes only objects with no references. Running instances, active installations
and live generations protect their files. Cancelling stops before the next candidate;
the job is journaled, so an interrupted apply is recovered on the next start.

## 7. Backups, export/import and repair

Open **Backups**.

### Backups

1. Pick an instance chip.
2. Pick a scope: **Full**, **Game data**, **Worlds**, **Configs** or **Mods**.
3. Choose **Create backup**. The archive is written into the backups root, verified while
   streaming and announced with progress. A **Cancel** action appears while it runs and
   removes the incomplete archive.

Every archive row offers **Verify**, **Restore** and delete. **Restore** extracts a
verified archive into a new instance directory; an existing instance with the same id
blocks the restore. **RETENTION** keeps the newest N archives for the selected instance;
**Apply retention** deletes the rest.

### Export and import an instance

- **Export instance** writes a backup archive. **Self-contained** carries every file;
  **Portable** references jars by hash and reports the loss.
- **Import** accepts a backup archive, an export archive, an instance directory or a
  plain game directory. Imported files are scanned and excluded entries are reported.

### Integrity scan and repair

1. Pick the instance.
2. Choose **Scan**. The scan reads references and object hashes; it changes nothing.
3. Review findings and counts.
4. Choose **Repair** and confirm. A **Cancel** action appears while repair runs.

Repair re-fetches only missing or invalid game files and restores references. Worlds,
options and other user files are never rewritten. Valid artifacts are not downloaded
again. Cancelling stops after the current transfer; files already verified and ingested
stay valid, so a later scan sees less work. The report shows planned, repaired, skipped,
unrepaired and failed files, bytes downloaded and before/after finding counts.

## 8. Diagnostics and offline mode

### Diagnostics

Open **Diagnostics**:

- pick **Launcher log** or an instance log;
- filter by level (`All`, `Info`, `Warn`, `Error`) and free text (operation id, host,
  message);
- **Tail refresh** loads the newest lines;
- **Export bundle** writes a redacted, bounded support ZIP to a path you choose;
- **METRICS** shows the in-process snapshot: transfer speed, cache hit ratio, stored
  bytes, dedupe savings, integrity failures, downloaded bytes and raw gauges.
  **Refresh metrics** takes a new snapshot.

The bundle never contains tokens, authorization headers or signed URL queries. It does
contain configuration, versions, a log tail and integrity summaries, so review it before
sharing.

### Network settings and proxy

**Settings → NETWORK** saves global and per-host concurrency, connect and request
timeouts, the redirect limit, the proxy URL and offline mode to `launcher.json`. Those
values are read at startup; press **Save network** and restart the launcher to apply
them. Concurrency and the metadata request rate can also be changed live from the
Downloads screen with **Save limits**.

The **Proxy URL** field accepts an absolute `http://` or `https://` URL and may include
`user:password@` for proxy authentication. Empty means the platform/environment proxy.
The network stack itself also supports `socks5://` and `socks5h://` (the latter resolves
destination hostnames through the proxy), but this build's configuration validator
accepts only HTTP and HTTPS proxy URLs, so a SOCKS proxy is not selectable from Settings
yet.

Proxy credentials are used only to authenticate to the proxy. Logs, events, error
messages and the diagnostics bundle show the proxy as `scheme://host:port`, never with
userinfo. The configured proxy is used by the download manager and the Mojang/loader
metadata and Java runtime clients. Modrinth, CurseForge, GitHub, GitLab and generic Git
clients currently follow the platform proxy instead; that is a known gap.

### Offline mode

Turn on **Settings → NETWORK → Offline mode**. It is saved to `launcher.json` and applies
on the next start. While offline:

- installed instances still launch;
- cached metadata and installed files remain usable;
- network commands fail with a typed offline error instead of hanging.

The active state is shown as an `online`/`offline` chip in Settings and as a banner under
the title bar.

## 9. Destructive actions and confirmations

Clyro asks before anything irreversible. The dialog always names the exact consequence:

| Action | Confirmation says |
| --- | --- |
| Delete instance | The instance directory and its index row are deleted; shared objects stay. |
| Remove Minecraft version | Instances pinned to that version and their directories are deleted. |
| Remove storage root | The root leaves the configuration; files under the path are not deleted. |
| Apply GC plan | Only unreferenced objects are deleted; referenced libraries and assets stay. |
| Relocate a root | The tree is copied and verified; the old root is removed only after the switch. |
| Remove Java runtime | The managed directory is deleted; pinned instances need another runtime. |
| Restore backup | The archive is verified first; an existing instance id blocks the restore. |
| Delete backup | The archive file and its index row are deleted. |
| Repair instance | Missing or invalid game files are re-fetched; worlds and options are not touched. |

Settings has an extra **Confirm maintenance actions** switch for relocation and repair.
Delete and **Apply plan** always ask regardless of that switch.

## What this build does not expose yet

These are real gaps, not hidden features:

- A per-instance content browser for mods, resource packs, shader packs, datapacks and
  worlds. `launcher-api` does not expose content or world commands yet, so the desktop
  has no screen for them.
- Previous-generation rollback for an instance install. The install engine records
  generations and the facade can re-run the pinned plan (**Update**), but the desktop
  does not expose a button that switches back to an older committed generation; only
  pack-level rollback has a screen action.
- URL and Git fields in the pack import bar. The import workflow can acquire both, but
  Discover only accepts a local path today.
- A shared, instance-independent Minecraft version install. Choosing a version in
  Versions prefills or creates an instance; the install engine is instance-bound.
- Per-instance Java strategy editing. Memory is per instance and saved; Java strategy is
  automatic for new instances and the Java screen shows the requirement.
- A SOCKS proxy field in Settings, and proxy forwarding for modpack provider and
  repository clients. The lower clients accept `socks5`/`socks5h`, but the desktop
  validator and the facade's modpack wiring do not cover them yet.
- Hot reload of `launcher.json`. Network, proxy and offline changes apply on the next
  start.
- Selective fork apply. **Fork and compare** shows the lock diff, can follow the upstream
  or create a whole new instance, but cannot accept individual upstream files in the
  desktop.
- Language, theme and keyboard-shortcut settings, and launcher self-update. There is no
  telemetry of any kind.
- Microsoft sign-in without a pre-approved Azure client ID.

Everything described above is wired to the real facade. If a screen cannot load data, it
shows the typed error and a retry action instead of placeholder rows.

## Troubleshooting

**`Opening the launcher` never finishes.** Read the error on the Instances or Accounts
screen, then open Diagnostics and export a bundle. A corrupt `launcher.json` is reported
there; the app falls back to defaults but does not overwrite the broken file.

**Launch says no Java runtime.** Open Java, install the major shown in **INSTANCE
COMPATIBILITY**, or scan again if a system JVM was installed after startup.

**A pack will not install.** Check the review's provider-only files. CurseForge files need
an API key, and some projects forbid third-party distribution, so no download URL exists.
Enabling **Fail on loss** turns every approximation into a blocking error by design.

**Transfers are slow.** Lower global/per-host concurrency in Downloads or Settings, or
check the per-host rate limit. A single server can be the bottleneck.

**Something looks corrupted.** Run **Backups → INTEGRITY → Scan**, then **Repair**. Only
broken game files are re-fetched.

## Related documents

- [ARCHITECTURE.md](ARCHITECTURE.md) — how the pieces fit together.
- [CRATES.md](CRATES.md) — crate responsibilities and dependency direction.
- [SECURITY_MODEL.md](SECURITY_MODEL.md) — trust boundaries and known limitations.
- [../SECURITY.md](../SECURITY.md) — how to report a vulnerability.
