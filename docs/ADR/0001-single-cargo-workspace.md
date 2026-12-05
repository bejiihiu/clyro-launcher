# ADR-0001: One Cargo workspace

- Status: Accepted

## Context

The desktop application, the launcher libraries and an existing authentication workspace
all lived in the same repository. Separate manifests produced separate lockfiles,
dependency versions, lint commands and CI targets, and the auth crates could drift from
the launcher's Rust and dependency baseline.

## Decision

Use a single Cargo workspace at the repository root. The root package is the gpui desktop
application; every launcher, pack, provider and repository crate lives under `crates/`,
and the auth crates live under `crates/minecraft-auth/crates/`. The inner auth workspace
manifest is removed and the auth crates inherit the root `[workspace.package]` and
`[workspace.dependencies]`.

## Consequences

- One lockfile, one dependency graph, one formatting and lint target, and one CI matrix.
- The auth crates keep their public APIs but share dependency versions with the launcher.
- A workspace-wide build compiles gpui and native dependencies, so the first build is
  heavy. Per-crate commands remain available for fast iteration.
- New crates must be added to the root `members` list and should inherit workspace
  metadata instead of duplicating versions.
