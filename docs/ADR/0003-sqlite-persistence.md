# ADR-0003: SQLite persistence

- Status: Accepted

## Context

The launcher needs durable local state for instances, artifact references, download
recovery, runtimes, installation plans, metadata cache, garbage-collection jobs, backups
and pack releases. This state must survive crashes, work without a server and stay
queryable by several subsystems.

## Decision

Use embedded SQLite through `rusqlite` with the `bundled` feature. `launcher-db` owns the
schema and forward-only versioned migrations; no other crate opens SQLite directly.
Synchronous calls run on a blocking pool through `Database::call` and
`Database::transaction`, with a connection guarded by a tokio mutex. Every connection
enables WAL, foreign keys, a busy timeout and `synchronous=NORMAL`. Binary blobs are not
stored in the database; content lives in the CAS and the database keeps metadata.

## Consequences

- One file or a small set of files holds all launcher state; no service to install.
- A lock is never held across an await, so async tasks cannot stall the database.
- Migrations are versioned and idempotent; older schemas migrate forward. Future schema
  versions are rejected rather than guessed at.
- Queries are typed repositories, which keeps SQL out of the domain crates.
- Large payloads must go through the storage layer, not into a row.
