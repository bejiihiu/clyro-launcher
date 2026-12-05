# Architecture decision records

Each record captures one decision that shapes the codebase: the context that forced it,
what was chosen, and what follows from it. They describe the current implementation.
When a decision changes, add a new record that supersedes the old one instead of editing
history away.

| ADR | Decision |
| --- | --- |
| [0001](0001-single-cargo-workspace.md) | One Cargo workspace for the app and all libraries |
| [0002](0002-shared-storage-and-download.md) | Reuse the launcher storage and download engines for modpacks |
| [0003](0003-sqlite-persistence.md) | SQLite through `rusqlite` on a blocking pool |
| [0004](0004-http-and-tls.md) | One `reqwest` client per service with native TLS |
| [0005](0005-git-via-git2.md) | Git access through `git2` / libgit2 |
| [0006](0006-archive-safety.md) | An explicit archive safety gate before extraction |
| [0007](0007-ui-isolation.md) | The UI talks only to `launcher-api` |
| [0008](0008-offline-first.md) | No mandatory backend; local packs and Git URLs are enough |
| [0009](0009-secrets.md) | Secrets live in the OS credential store |
| [0010](0010-hash-policy.md) | SHA-256 is the internal identity |
| [0011](0011-draft-and-final-locks.md) | Draft and final pack locks |
| [0012](0012-processor-consent.md) | Installer processors require explicit consent |
| [0013](0013-provider-distribution-rules.md) | Providers enforce upstream distribution rules |
