# ADR-0002: Reuse the launcher storage and download engines for modpacks

- Status: Accepted

## Context

A modpack installer needs the same primitives as a vanilla or loader installation:
parallel downloads, retries, range resume, hash verification, content-addressed storage,
reference tracking and transactional commits. Implementing a second downloader or object
store for packs would duplicate the hardest failure paths and create two definitions of
artifact identity.

## Decision

`launcher-storage` and `launcher-download` are the single implementations for the whole
workspace. Pack crates depend on them through `pack-install` and `pack-workflow`; they do
not ship their own transfer, CAS, hash verifier or GC. Provider crates only answer where
the bytes are and what they should hash to.

## Consequences

- One downloader, one CAS and one verification path for vanilla, loaders, Java runtimes
  and modpacks.
- A fix to retry, resume or verification benefits every content type at once.
- Pack crates stay transport- and filesystem-light and can be tested with local HTTP
  servers and temporary directories.
- The pack island's dependency direction is constrained: it may call down into the
  launcher stack, but the launcher stack must not depend on pack crates.
