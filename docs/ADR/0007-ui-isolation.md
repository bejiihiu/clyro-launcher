# ADR-0007: The UI talks only to launcher-api

- Status: Accepted

## Context

A desktop launcher has many long-running operations: metadata refresh, downloads,
installation, Java provisioning, launch, repair, GC and pack sync. Letting gpui screens
call storage, the database or the downloader directly would spread invariants across the
UI, make cancellation and recovery inconsistent, and couple rendering to internal types.

## Decision

`launcher-api` is the only crate the desktop application may use. It exposes stable
command DTOs, typed errors and one `LauncherEvent` stream. Long work runs on tokio; the
UI subscribes to events and renders state. The UI never opens SQLite, builds filesystem
paths, constructs a process or parses an error string.

Every destructive command takes an explicit confirmation DTO. Cancellable operations
accept a cancellation token. The facade merges the lower crates' event streams, stamps an
operation id and throttles progress before it reaches the gpui thread.

## Consequences

- The core is usable headlessly and from tests without gpui.
- The UI can be replaced or run against a test double without moving domain logic.
- New user-visible operations must be added to the facade first; screens cannot bypass it.
- The facade must keep its DTOs and event enum stable enough for the UI, which makes
  breaking changes there deliberate.
