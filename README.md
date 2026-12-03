# Clyro Launcher

Clyro Launcher is an independent, open-source Minecraft Java Edition launcher written in Rust.

## Authentication

Clyro signs users in with their personal Microsoft account through the Microsoft identity platform,
using the OAuth 2.0 device code flow with the `XboxLive.signin` and `offline_access` scopes.

The login chain is:

1. Microsoft OAuth 2.0 (device code flow; authorization code + PKCE is also supported) — application id `584423fe-8e22-46cc-b052-dfe27e658d76`.
2. Xbox Live user authentication.
3. Xbox Secure Token Service (XSTS), relying party `rp://api.minecraftservices.com/`.
4. Minecraft services login.
5. Java Edition entitlement check.
6. Minecraft profile retrieval (UUID, username, active skin).

Offline profiles are supported for local play and are explicitly labelled as offline: they are never
presented as licensed accounts.

## What we access and why

- `api.minecraftservices.com` — to verify that the signed-in account owns Minecraft Java Edition and to
  read the player's profile so the launcher can start the game.
- No other Microsoft or Mojang APIs are called.

## Privacy and security

- We never ask for or store Microsoft passwords.
- Access and refresh tokens are never displayed, written to logs, or sent to third-party servers.
- Refresh tokens are stored only in the operating system credential store:
  Windows Credential Manager, macOS Keychain, or Linux Secret Service.
- Account metadata on disk contains no tokens.
- Network requests are HTTPS-only and do not follow redirects.

## Status

Early development. Source code and releases will be published in this repository.
