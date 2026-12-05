# ADR-0011: Draft and final pack locks

- Status: Accepted

## Context

Modrinth `.mrpack` files carry SHA-1 and SHA-512 but not SHA-256. CurseForge
`manifest.json` names files only by numeric project and file ids, with no name, URL, size
or hash at all. Our internal identity and final lock require SHA-256, which can only be
computed after the file is downloaded. Rejecting every such import would make the two
largest pack sources unusable; inventing a digest would poison identity.

## Decision

`pack.lock.json` has a `stage` field: `draft` or `final`. The default is `final`, so
existing documents keep their meaning.

- A **final** lock requires SHA-256, a real size and all normal validation on every
  artifact and override.
- A **draft** lock may omit artifact SHA-256, but it must carry at least one external hash
  (SHA-1 or SHA-512) that can verify the eventual download.
- The draft exemption is relaxed further for sources that identify a file by an immutable
  provider id: Modrinth, CurseForge, Git and artifact stores. Such a draft artifact may
  have empty hashes and `size = 0`, because the provider layer must fill the real target,
  size and at least one verifiable hash before finalization. Direct URLs and embedded
  bytes keep the external-hash requirement.
- Override entries are materialized during import and always keep SHA-256, so the
  exemption applies only to remote artifacts.

`finalize_lock` fills the computed SHA-256 values, flips the stage to final, clears a
stale release digest, re-validates and re-stamps the canonical digest. The digest excludes
`stage` but includes the hashes, so a draft and its finalized form differ once SHA-256 is
added.

## Consequences

- Imports from Modrinth and CurseForge work without pretending a digest exists.
- The installer must never treat a draft as final: the downloader verifies the external
  hash, computes SHA-256, and only then finalizes the lock.
- Verification reports a draft as valid-with-warning; real inconsistencies still fail.
- A draft cannot be published as a release until it is finalized.
- The canonical digest is stable across formatting and ordering changes, but changes when
  content or a hash changes.
