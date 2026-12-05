# ADR-0004: One HTTP client per service with native TLS

- Status: Accepted

## Context

The launcher talks to Mojang, Fabric, Quilt, Forge, NeoForge, Modrinth, CurseForge,
GitHub, GitLab, artifact stores and OAuth endpoints. Each has different rate limits,
authentication, redirect behaviour and caching rules. The primary development host is
`x86_64-pc-windows-gnu`, where a vendored OpenSSL is painful to build.

## Decision

Use `reqwest` with `native-tls` as the HTTP stack. Every service owns one client with its
own timeouts, redirect policy, headers and User-Agent; OAuth endpoints disable redirects
entirely. Requests are bounded in size and redirect count, retried with backoff and
jitter where the operation is safe, and rate-limited per host. Conditional requests
(`ETag`, `Last-Modified`) feed the metadata cache. Secrets are attached per request and
never stored on the client.

## Consequences

- TLS uses the platform trust store, which matches what users and corporate proxies
  already trust.
- No vendored OpenSSL dependency on the Windows build; Linux still needs the usual TLS
  development package when the platform backend requires it.
- HTTP/2 is available, but HTTP/3 is not used.
- A misconfigured service client cannot silently inherit another service's limits or
  credentials.
- Tests use local HTTP servers and injected transports, so the suite stays offline.
