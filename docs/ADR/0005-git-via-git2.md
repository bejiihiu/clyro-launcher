# ADR-0005: Git access through git2 / libgit2

- Status: Accepted

## Context

Pack publishing needs clone, fetch, commit, tag and push. The first prototype used the
pure-Rust `gix` stack, but the pinned version had no push implementation and the next
version depended on an unpublished crate. A split design (read with one library, write
with another) would require two credential callbacks, two error taxonomies and two
upgrade pins for no additional capability.

## Decision

Use `git2` 0.21 / libgit2 1.9 as the single Git implementation in `repository-git`.
Production code never spawns a `git` process and never depends on a system Git binary.
Build libgit2 from source with the vendored feature. On Windows the HTTPS transport uses
WinHTTP; on Unix the build uses the platform OpenSSL. SSH-agent support is available as an
opt-in feature. Commit ids are verified as full 40- or 64-hex strings, with SHA-256 object
format support enabled.

Git hosting APIs stay separate: `repository-github` and `repository-gitlab` use REST for
multi-file commits, tags, releases and channel pointers.

## Consequences

- One library covers clone, fetch, read, commit, tag and push, with one credential and
  error model.
- The build is self-contained but compiles native code, which adds build time and
  requires a C toolchain.
- `repository-git` must keep remote URLs sanitized and scrub credentials from errors,
  because libgit2 error strings can include transport details.
- Generic Git remotes work without a hosting API; features that need atomic multi-file
  publishing use the GitHub or GitLab API instead.
