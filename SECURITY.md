# Security Policy

## Supported versions

Clyro Launcher is pre-1.0 and has no tagged release yet. Only the latest commit on
`main` receives security fixes. When the first tag exists, the most recent 0.x release
will be supported and older tags will be kept for reproducibility but not patched.

| Version | Supported |
| ------- | --------- |
| `main` (unreleased) | Yes |
| Latest tagged 0.x release | No tagged release yet |
| Any older release | No |

## Reporting a vulnerability

**Please do not open a public issue for a security problem.**

Use GitHub's private vulnerability reporting:

1. Open the repository's **Security** tab.
2. Choose **Report a vulnerability**.
3. Describe the issue and, if possible, include a minimal proof of concept.

This creates a private advisory visible only to the maintainers. If the Security tab does
not offer the button, the feature has not been enabled yet; in that case open a normal
issue that says only "I need a private security contact" and nothing about the
vulnerability itself.

## What to include

- Affected version, tag or commit.
- Operating system and architecture.
- Steps to reproduce, ideally with a minimal pack, archive or metadata file.
- What an attacker can achieve and what they need to start (a malicious pack, a
  compromised mirror, a local file, a crafted URL).
- Relevant logs with tokens, account names and world data removed.

## Scope

In scope:

- The launcher core crates: shared path and archive guards, content-addressed storage,
  installation transactions and recovery, garbage collection, storage-root relocation,
  downloads and resume, metadata parsing and caching, dependency resolution,
  installation and loader adapters, launch and process management, backup/restore,
  instance import/export, and diagnostics redaction.
- Archive extraction and path handling, including ZIP traversal, symlinks, duplicate
  entries, case collisions, special files and compression bombs.
- Integrity verification, content hashing, lockfile handling, draft/final lock
  validation, trust policy and release/signature checks.
- Credential handling: OAuth and device-code flows, token storage in the OS credential
  store, and secret leakage through logs, events, errors, diagnostic bundles or
  manifests.
- The installer and processor execution policy, including any path that could run
  attacker-controlled code without explicit user consent, allowlist bypass, output
  verification bypass or environment leakage.
- Java runtime provisioning from Mojang or Adoptium, including archive extraction,
  hash/size verification and executable permission handling.
- Modpack providers and formats: Modrinth, CurseForge, direct HTTP, Git blobs, artifact
  stores, native packs, `.mrpack`, CurseForge ZIP, Prism/MultiMC and Packwiz, including
  distribution-rule enforcement and URL redaction.
- Git access and publishing through libgit2, GitHub and GitLab: clone, fetch, commit,
  tag, push, release upload and credential handling.
- The facade and event stream, including whether a token, signed URL, private path or
  file content can reach the UI.
- The desktop application once it is wired to `launcher-api`, including any path that
  bypasses the facade to touch the database, filesystem or game process directly.

Out of scope:

- Vulnerabilities in Minecraft itself, in Mojang services, or in mods, plugins and
  resource packs distributed by third parties.
- Vulnerabilities in Modrinth, CurseForge or Git hosting providers.
- Issues that require an already compromised machine or a user who deliberately runs
  untrusted code outside the launcher.
- Missing hardening headers on documentation-only sites.
- Social engineering and phishing.

## Our process

- We aim to acknowledge a report within a few days. This is a volunteer project, so
  response times are best effort, not a contractual SLA.
- We will confirm the issue, determine affected versions and prepare a fix.
- We will credit reporters in the advisory unless they ask to stay anonymous.
- Please give us a reasonable window to ship a fix before publishing details.

There is no bug bounty.

## Handling secrets

Never put tokens, passwords, session cookies, API keys or `.env` contents in an issue,
pull request, log attachment or screenshot. Clyro stores account tokens in the operating
system credential store; a report that contains a real token should be treated as
compromised and the token revoked by its owner.
