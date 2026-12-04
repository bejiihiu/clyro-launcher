# Changelog

All notable changes to Clyro Launcher are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and
this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).
Before 1.0, minor versions may contain breaking changes; they are called out explicitly.

## [Unreleased]

### Added

- Single Cargo workspace combining the gpui desktop application, the launcher library
  crates and the existing authentication crates, with shared dependency versions, one
  lockfile and one lint target.
- Account support: Microsoft device-code sign-in, offline profiles, token storage and a
  facade crate used by the UI.
- Desktop shell built with gpui, covering instances, versions, downloads, modpacks,
  repositories, accounts and settings.
- Architecture for the launcher core: instance isolation, content-addressed storage,
  transactional installation, loader adapters and a UI-independent event API.
- Architecture for the modpack ecosystem: native `pack.toml` + `pack.lock.json` format,
  imports and exports for Modrinth, CurseForge, Prism and Packwiz, Git publishing and
  three-way instance sync.
- Repository documentation, contribution and security policies, issue and pull request
  templates, Dependabot configuration, CI for Windows and Linux, and a tag-driven draft
  release workflow.

[Unreleased]: https://github.com/bejiihiu/clyro-launcher/commits/main
