# ADR-0006: An explicit archive safety gate before extraction

- Status: Accepted

## Context

Packs, instance exports, loader installers and Java runtimes arrive as ZIP files from the
network, Git or a user's disk. A ZIP can contain path traversal, absolute paths, Windows
drive paths, symlinks, duplicate names, case-colliding names, encrypted entries or a
compression bomb. Extracting first and validating later is too late: the write already
happened.

## Decision

Every archive is inspected before a single byte is extracted. The gate checks entry count,
total and per-file uncompressed size, compression ratio, path depth, absolute and `..`
paths, drive/UNC prefixes, NUL and reserved names, duplicate and case-insensitive
collisions, symlinks, special files and encryption. Extraction writes each file through
an atomic temporary file inside a staging directory, and the caller commits only after the
whole archive passes.

Path rules are centralized in `launcher-utils`; `pack-security` applies them to pack
archives, and the backup, runtime and installer readers use the same primitives.

## Consequences

- A hostile archive is rejected with a typed error before it can touch the instance tree.
- Legitimate but unusual archives (deep nesting, very high compression, duplicate entries)
  may be refused; the limits are documented and configurable within safe bounds.
- Extraction is staged, so a failed import leaves no partial output.
- New archive formats must reuse the gate rather than inventing their own checks.
