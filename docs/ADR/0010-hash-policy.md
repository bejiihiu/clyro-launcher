# ADR-0010: SHA-256 is the internal identity

- Status: Accepted

## Context

Mojang metadata uses SHA-1, Modrinth packs carry SHA-1 and SHA-512, CurseForge exposes
MD5 and SHA-1, and packwiz can carry several algorithms. Allowing several identities for
one object would make deduplication, reference tracking, garbage collection and lock
digests ambiguous.

## Decision

SHA-256 is the internal identity of every artifact and override. SHA-1, SHA-512 and MD5
are accepted only as verification inputs from external metadata. An artifact is registered
only after its size and expected digest are verified, and the SHA-256 is computed from the
bytes that were actually written. The CAS stores SHA-1 objects separately for legacy
Mojang content but never treats SHA-1 as mutable identity.

Pack locks follow the same rule: a final lock requires SHA-256 on every artifact and
override. A draft may rely on an external hash, or on an immutable provider id that will
be resolved later, until the provider and downloader produce the SHA-256 (see ADR-0011).

## Consequences

- One artifact has one identity, so deduplication and references are unambiguous.
- External algorithms are compatibility inputs, not a second source of truth.
- A provider that knows only a weak hash can still resolve a file, but the final lock and
  the CAS record the SHA-256.
- Hash mismatches are blocking errors; a partial or corrupt file never becomes an object.
