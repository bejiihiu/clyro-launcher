# ADR-0009: Secrets live in the OS credential store

- Status: Accepted

## Context

The launcher handles Microsoft OAuth access and refresh tokens, Minecraft session tokens,
GitHub and GitLab tokens, Modrinth personal access tokens and an optional CurseForge API
key. These must survive restarts but must never end up in a manifest, lockfile, log,
event, database row, crash report or diagnostic bundle.

## Decision

Use `credential-store` as the only secret store. Its production backend is the platform
keyring: Windows Credential Manager, macOS Keychain or Linux Secret Service. A locked or
missing store produces a typed error; there is no plaintext fallback. The store keeps a
non-secret metadata index so the UI can list which credentials exist, because the OS APIs
do not enumerate entries.

A secret is wrapped in a type with no `Display`, no `Serialize`, no `Clone` and a redacted
`Debug`; it zeroises on drop and can only be read through an explicit accessor. Ids are
not secrets and may be logged. The CurseForge key is entered by the user at runtime and is
never compiled into the binary.

## Consequences

- Tokens are protected by the OS account boundary, not by a home-grown encryption scheme.
- Headless runs need an explicit in-memory backend; that backend is for tests and
  throwaway sessions only.
- Every log, error and event path must use the shared redactor.
- A user who moves their data directory to another machine must re-authenticate; account
  metadata can move, secrets do not.
