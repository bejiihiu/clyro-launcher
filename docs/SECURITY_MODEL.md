# Security model

Clyro downloads and runs third-party code. This document states what the launcher
trusts, what it verifies, where the checks live, and what is deliberately left to the
operating system or to the user. It describes the current implementation, including the
parts that are best effort.

For reporting a vulnerability, follow [SECURITY.md](../SECURITY.md). Do not open a public
issue with a working exploit or with account data.

## Threat model

The hostile inputs are:

- a pack archive, override file or installer metadata from the network, a Git remote or
  a random file on disk;
- metadata, provider responses and redirects controlled by a third party;
- a malicious or compromised mod, plugin, resource pack or modpack author;
- a local attacker who can place files in a directory the launcher reads.

The assets to protect are the user's account tokens, the files outside the data root, the
integrity of the shared object store, the integrity of installed instances, and the
user's ability to see what is about to run.

Clyro does not defend against an attacker who already controls the machine or the user's
account. It does not sandbox Minecraft, Java or mod code; those run with the user's
privileges.

## Boundaries at a glance

| Boundary | What is enforced | Where | Residual risk |
| --- | --- | --- | --- |
| Pack archives | Pre-extraction ZIP gate, two-pass extraction into staging, per-file atomic writes, declared-size enforcement | `pack-security`, `launcher-utils` | An archive can still contain malicious mod code; the gate checks structure, not behaviour |
| URLs and redirects | HTTPS by default, userinfo rejection, host normalization, redirect budget, per-hop re-checks, body ceiling, SSRF redirect guard, no query/fragment in artifact URLs | `pack-security::trust`, `pack-core`, `provider-direct-http`, `launcher-download`, `launcher-utils::net` | DNS resolution and rebinding are best effort; loopback HTTP can be enabled for local mirrors |
| Proxy | User-supplied `http`/`https`/`socks5h`/`socks5` endpoint, validated before client construction, credentials redacted from logs and snapshots | `launcher-download`, `launcher-metadata`, `launcher-runtime`, provider and repository clients | A proxy sees connection metadata (and, for `socks5h`, destination names) and can deny or alter traffic; proxy TLS interception is outside the model |
| Installer processors | Default-deny consent, derived main-class allowlist, staging cwd, cleared environment, time/heap caps, best-effort network block, SHA-1 output checks, journal | `launcher-install` | A JVM is not an OS sandbox; a determined processor can use raw sockets or escape through a JVM bug |
| Secrets | OS credential store, typed errors when the store is locked, redaction in logs/events/errors/bundles | `credential-store`, `launcher-diagnostics`, `launcher-api` | Redaction is pattern-based; a novel secret format or a screenshot can still leak |
| Signatures | Ed25519 over a domain-separated canonical digest, key-id trust store, key-substitution refusal | `pack-security::signature` | Signatures are optional by default; an unsigned pack still installs after warnings |
| Distribution rules | Provider download URL only when redistribution is allowed; no guessed URLs | `provider-curseforge`, `provider-modrinth` | The launcher enforces provider metadata, not copyright law |
| Git access | Sanitized remote URLs, redacted errors, fast-forward-only pushes, path-safe checkout | `repository-git`, `repository-github`, `repository-gitlab` | A repository owner can publish any content the pack format accepts |
| Filesystem and storage | Lexical/canonical path gate, CAS verify-then-rename, cache root containment, no symlink following in cache | `launcher-utils`, `launcher-storage`, `launcher-cache` | The game itself can write anywhere the user can |
| UI and events | Only `launcher-api` is called; DTOs and events carry no tokens or signed URLs | `clyro-launcher`, `launcher-api` | A UI bug can still present a misleading confirmation |

## Archives

Every pack archive passes `pack-security` before a single byte is extracted:

- entry count, cumulative uncompressed size, per-file size, path depth, compression ratio
  and name length are capped (defaults: 32,768 entries, 8 GiB total, 2 GiB per file,
  depth 32, ratio 200:1, 1024-byte names; `small_pack` tightens this to 8,192 entries and
  512 MiB total);
- absolute paths, drive-relative paths, `..`, UNC paths, alternate data streams, NUL
  bytes and reserved Windows device names are rejected;
- duplicate and case-colliding entries, symlinks, encrypted entries and special files are
  rejected;
- extraction is two-pass into a staging directory, each file is written atomically, and a
  stream that produces fewer or more bytes than its header declared fails the entry.

Directory imports (an unpacked pack or a game folder) use the same path gate without the
ZIP container rules. Nothing in `pack-security` executes pack content.

**Limitation:** a structurally valid archive can still contain a malicious mod. Mods are
JARs of code and Minecraft loads them. Clyro reduces the blast radius by keeping mutable
data per instance and by validating paths, not by sandboxing the JVM.

## URLs, redirects and downloads

The trust policy normalizes hosts (lowercase, IDN to punycode), rejects userinfo, requires
HTTPS except for loopback when `network.allowLoopbackHttp` is on, and limits redirects
(default 5). `provider-direct-http` re-checks every hop, so a trusted URL cannot bounce to
a different host and inherit the original decision.

The download transport adds:

- a connect timeout (10 s), a request/read timeout (60 s) and a hard response-body
  ceiling (8 GiB by default), including responses that never declare a length. The
  metadata, runtime and provider clients apply smaller caps to their JSON responses
  (16–64 MiB);
- a redirect guard shared with the direct-http provider: a chain that starts on the
  public internet may not enter loopback, link-local, RFC 1918, CGNAT, IPv6 unique-local
  or link-local space. A loopback chain may keep using loopback;
- URL redaction in errors and events, so signed query strings do not reach logs or the UI;
- an artifact URL stored in a pack lock must be HTTP(S), carry no userinfo and carry no
  query string or fragment. A signed URL would be published with the pack and stop
  resolving after it expires. Project and link metadata keep their query strings because
  those values are display links, not artifact bytes;
- a pack archive acquired from a URL follows the same scheme and userinfo rules, adds a
  512 MiB body cap, and must start with a ZIP signature before any format adapter reads
  it. A Git source additionally rejects a query or fragment in the remote URL, because
  those are transport tokens rather than part of the repository path.

**Limitations:**

- Host classification is done on IP literals and `localhost` aliases. It does not resolve
  DNS, so DNS rebinding and a public name that resolves to a private address are not
  caught. That is deliberate: resolving every host breaks CDNs and still loses the race.
- Loopback HTTP exists for local mirrors and tests. It is off by default; when the user
  turns `network.allowLoopbackHttp` on, a user-entered direct URL may reach a local
  service. That is the user's explicit choice.
- The 8 GiB ceiling is a safety bound, not a disk-space policy. The download manager and
  storage preflight handle free space separately.

## Proxy and transport

A proxy URL is optional and user-supplied. The lower HTTP clients accept `http`,
`https`, `socks5h` and `socks5`, reject anything else before building a client, and
reject a query or fragment. `socks5h` resolves destination hostnames at the proxy;
`socks5` resolves them locally. The proxy is attached to the same client that already
carries the redirect policy, timeouts and TLS settings, so enabling one does not replace
or weaken the other checks.

Proxy credentials in the URL are used only for proxy authentication. `Debug` for every
proxy-bearing configuration, the `NetworkSettings` snapshot and
`Transport::proxy_endpoint` render only `scheme://host:port`; the userinfo never appears
in a log, event, error or diagnostic bundle.

**Limitations:**

- A proxy is trusted infrastructure. It learns the destination host and port, can deny
  requests, and for `socks5h` it also learns the hostnames being resolved. A proxy that
  terminates TLS with a certificate the OS trusts can read and modify traffic; that is
  outside the launcher's threat model.
- The facade forwards the configured proxy to the download, metadata and runtime
  clients. Provider and repository clients have their own proxy field, but the facade
  does not set it yet, so Modrinth, CurseForge, GitHub, GitLab and generic Git traffic
  follows the platform/environment proxy instead.
- The desktop configuration validator currently accepts only `http` and `https` proxy
  URLs, although the underlying clients support both SOCKS schemes.

## Installer processors

Forge and NeoForge processors are third-party Java programs, so execution is a policy
gate rather than a prompt after the fact:

- `ProcessorPolicy` is default-deny. Without consent the install fails with a typed
  error; consent applies to one install run and is not remembered.
- The allowlist is the `Main-Class` of each processor jar in the installer, or an explicit
  allowlist pinned with `without_derivation()`.
- The working directory is under staging. The environment is cleared and only an
  allowlist is copied. Wall-clock and heap are capped.
- When networking is not allowed, standard JVM HTTP/HTTPS proxies point at a closed
  loopback port. This is best effort: a processor can open raw sockets.
- On wall-clock expiry or cancellation the runner kills the process tree: `taskkill /T /F`
  from an absolute `%SystemRoot%\System32` path on Windows (so a PATH entry cannot hijack
  the kill), and SIGKILL to the child's dedicated process group on Unix.
- Commands use separate `OsString` arguments and no shell. Every rendered path is checked
  against staging. Declared outputs are verified against SHA-1 before commit.
- A journal under staging makes a rerun skip completed work.

**Limitations:**

- A JVM is not an OS sandbox. Strong isolation needs a container, job object or platform
  sandbox. The launcher does not claim one.
- A Windows Job Object with `KILL_ON_JOB_CLOSE` would reap the tree even if the launcher
  dies, but creating one needs raw `HANDLE` FFI and the crate is `#![forbid(unsafe_code)]`.
  Tree kill therefore runs while the runner is alive. A process that deliberately
  re-parents or escapes the tree, or a processor left behind by a hard-killed launcher, is
  not guaranteed to be reaped.
- The policy assumes the installer metadata and processor jars are the ones the loader
  published and that their hashes were verified on download.

## Secrets

Account tokens, refresh tokens and provider API keys live in the OS credential store
through `credential-store`. `launcher.json` stores only non-secret settings. The CurseForge
API key is user-provided at runtime and is never compiled in.

Manifests, locks, logs, events, error strings and diagnostic bundles are redacted:
authorization and cookie headers, key/value and JSON pairs, Bearer/JWT/provider tokens,
URL userinfo and query strings, and configured private paths. The support bundle is
bounded and deterministic, and it omits raw logs beyond a redacted tail.

**Limitations:**

- Redaction is pattern-based. A token embedded in an unusual format or in file contents
  can survive. Treat any bundle as sensitive and review it before sharing.
- The OS keyring can be locked or unavailable; the launcher returns a typed error instead
  of falling back to plaintext storage.
- A secret is decrypted in process memory while it is used. A local attacker with process
  access is outside the model.
- Screenshots, crash dumps produced outside Clyro and third-party logs are not redacted by
  the launcher.

## Signatures and trust

`pack-security::signature` implements Ed25519 signatures over a canonical, domain-separated
SHA-256 digest of the release. A trust store maps key ids to verifying keys and refuses
unknown keys and key substitution. A valid signature is an origin and integrity claim; it
never replaces per-file hash verification.

The trust report also classifies sources (`provider`, `trusted`, `unknown`, `blocked`),
records external domains and shows the signature status. Trust warnings are surfaced in
the import review and can require an explicit acknowledgement.

**Limitation:** signature verification is available but not mandatory by default
(`require_signature` is false), because most public packs are unsigned. An unsigned pack
installs after the review shows its status. A signature does not make the pack's code
safe.

## Distribution rules

Provider download URLs are returned only when the upstream project permits it:

- CurseForge's Project Distribution Toggle must be exactly `true`; `false` and `null` are
  both denied, and a missing URL is never guessed.
- Modrinth resolves a file only when the version publishes a download URL; an empty URL is
  a typed distribution denial.

Publishing and export additionally warn about files that cannot be redistributed and
offer a `fail_on_loss`/distribution decision. The launcher enforces provider metadata; it
cannot adjudicate a license. The pack author remains responsible for what they publish.

## Git and publishing

`repository-git` uses libgit2 with vendored libgit2, so production never spawns a `git`
binary. Remote URLs are sanitized for logs; errors scrub userinfo, query strings and live
tokens. Checkout is path-safe and fast-forward-only pushes are the default. A stale base
commit is a typed conflict rather than a force-push.

GitHub and GitLab tokens come from the credential store, are sent only to their API hosts,
and are never written to a pack, lock or release asset. A repository cache under the data
root contains pack content by design; it is not a secret store.

## Filesystem and cache

All launcher filesystem access goes through a path builder or the storage abstraction.
`launcher-utils` owns the lexical and canonical gate and rejects traversal, absolute
entries and symlink escapes. The CAS verifies size and hash before an atomic rename, so a
partial or hostile download never becomes a valid object.

`launcher-cache` confines every resource to the canonical cache root, rejects symlinks,
never overwrites an existing file, and maps a containment failure to an error. Dropping a
guard deletes the resource; a lease defers deletion until release. Quotas bound the cache
by bytes and resource count.

**Limitation:** the game process itself is not confined. A mod can write to any path the
user can write to. Instance isolation keeps accidental cross-instance writes out of the
launcher's own flows, not out of a malicious mod.

## UI and events

The desktop package calls `launcher-api` and renders typed state. It does not read the
database, construct storage paths or spawn the game. Events carry stable ids, progress and
typed errors, never tokens, signed URL queries, authorization headers or file contents
beyond already-redacted game log lines.

**Limitation:** confirmations are only as good as their text. The UI names the exact
consequence for delete, GC, relocation, Java removal, backup restore and repair, but a
user can still confirm without reading.

## Supply chain

- Library crates use `#![forbid(unsafe_code)]`; platform glue is isolated where an
  exception is unavoidable.
- Dependencies are pinned in `Cargo.lock`. libgit2 is vendored; Windows TLS is native.
- `deny.toml` defines the accepted license set and the advisory ignore list. The six
  ignored advisories are unmaintained transitive crates from the gpui/keyring stack, each
  with a written reason.
- Provider, metadata, archive, hash, signature and processor-policy tests are part of the
  release gate.

## Known limitations, in one place

1. Mods, the game and Java run as ordinary user processes; there is no OS sandbox.
2. Installer processors run in a JVM with policy and resource caps, not in a container.
3. DNS rebinding and public names resolving to private addresses are not blocked.
4. Release signatures are verified when present but not required by default.
5. Redaction is pattern-based and can miss a novel secret format.
6. The direct-URL provider can reach loopback when loopback HTTP is explicitly enabled.
7. Pack sync protects user data according to the pack's file policies; a malicious pack
   can still declare a sensitive path as managed.
8. The launcher does not audit the legal license of every mod; it enforces provider
   distribution flags and warns.
9. Tree kill covers the installer's process tree while the runner is alive. There is no
   Windows Job Object, because that needs raw FFI in a `#![forbid(unsafe_code)]` crate, so
   an escaped or re-parented processor may survive.
10. A configured proxy is trusted infrastructure and sees connection metadata; provider
    and repository traffic does not use it yet, and the desktop validator accepts only
    HTTP/HTTPS proxy URLs.
11. The desktop app is not a security boundary; a UI bug can mislead a confirmation.

If any of these is not acceptable for your threat model, run Clyro in a dedicated
operating-system account or sandbox and keep backups of worlds outside the launcher.
