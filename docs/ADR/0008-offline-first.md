# ADR-0008: Offline-first core

- Status: Accepted

## Context

A launcher must keep working when Mojang, Modrinth, CurseForge or a Git host is down, and
it should not require the project to run a backend service. Users also install packs from
a local archive or a Git URL without touching a catalogue.

## Decision

The core has no mandatory backend. A Git URL, a local archive or an already installed
instance is enough to create, update or launch. Metadata is cached in SQLite with
conditional requests, so repeated reads work from the cache. Network failures become
typed errors with a suggested action and a repair or resume path instead of a generic
"something went wrong". Offline mode restricts commands to cached metadata and installed
content, and network commands fail with a typed `Offline` result.

## Consequences

- The launcher is useful on a plane, behind a restrictive proxy or during an upstream
  outage.
- Metadata cache correctness matters: stale data must be distinguishable from fresh data.
- Every network command needs a defined offline behaviour, not an accidental hang.
- Pack installation must work from any provider that can hand over bytes, including the
  local disk and a Git commit.
- No server-side feature can be required for a core scenario.
