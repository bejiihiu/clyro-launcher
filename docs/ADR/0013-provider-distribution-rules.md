# ADR-0013: Providers enforce upstream distribution rules

- Status: Accepted

## Context

Modrinth and CurseForge let authors choose whether their files may be redistributed. A
launcher that bypasses that choice can break author trust and the platform's terms.
Direct URLs have a different problem: a URL can redirect to an untrusted host, carry
credentials in userinfo, or hide a signed query string in an error message.

## Decision

Distribution rules are enforced in the provider layer, before a download URL is returned.

- CurseForge requires `allowModDistribution` to be exactly `true`. A missing
  `downloadUrl` is resolved through the dedicated endpoint; it is never guessed or
  scraped. The API key is user-provided at runtime and read from the credential store.
- Modrinth reads need no token. Writing (creating a version) is an explicit, separate
  operation with a personal access token.
- Direct HTTP accepts HTTPS, rejects userinfo, bounds redirects and re-checks the host on
  every hop. Plain HTTP survives only for loopback or an explicit trust decision.
- Artifact stores presign short-lived reads or join validated object segments; bearer
  tokens never enter a lock-facing URL.
- A provider error must not leak a signed query string, a token or an authorization
  header.

## Consequences

- A pack that depends on a non-redistributable file is reported as unavailable rather than
  installed from an unauthorized mirror.
- Provider crates own the policy; pack format and resolver code never decide whether a URL
  is allowed.
- Tests use local HTTP servers and fake credentials, so the policy paths stay covered
  offline.
- Adding a provider means implementing the same trust and redaction rules, not only a
  search API.
