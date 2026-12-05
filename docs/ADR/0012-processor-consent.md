# ADR-0012: Installer processors require explicit consent

- Status: Accepted

## Context

Forge and NeoForge installers describe Java programs in `install_profile.json`. Running
them means executing third-party code supplied by loader metadata. A launcher that runs
those programs automatically gives whoever controls the metadata arbitrary code
execution on the user's machine.

## Decision

Processor execution is a hard gate before any resolution or spawn. `ProcessorPolicy` is
disabled by default and returns a typed denial. Enabling it is the user's consent
decision. The engine:

- derives an allowlist of main classes from each processor jar's
  `META-INF/MANIFEST.MF`, or uses an explicit allowlist with derivation disabled;
- keeps the working directory under staging, clears the environment and copies only an
  allowlist of variables;
- caps runtime and JVM heap;
- builds `java -cp <jar;classpath> <main> <args...>` as separate `OsString` arguments,
  with no shell;
- resolves documented data variables exactly and rejects unknown ones;
- verifies declared output SHA-1 hashes and journals completed work under staging.

When networking is not allowed, standard JVM HTTP/HTTPS proxies point at a closed loopback
port. This is best effort: a JVM is not an OS sandbox, so raw sockets still need platform
isolation.

## Consequences

- An install that needs processors fails with a typed `ProcessorConsentRequired` until the
  user opts in; it never silently executes code.
- The allowlist and journal make reruns deterministic and resumable.
- A malicious processor with raw network access is not fully contained by the JVM flags;
  the consent gate is the primary control.
- Loader adapters must carry processor consent and the selected Java executable in the
  persisted plan, so a resume has the same policy as the original run.
