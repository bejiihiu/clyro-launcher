# minecraft-auth

Independent Minecraft Java Edition authentication for Rust launchers.

This workspace does one thing: it turns a user into an `AuthSession` you can hand to the
game, and it keeps the account around so the next launch does not ask for a password
again. It is a library, not a launcher — no UI, no global state, no background tasks, no
opinion about where your windows go.

```rust
use std::sync::Arc;
use minecraft_auth::{AuthManager, MemoryStorage};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), minecraft_auth::AuthError> {
    let auth = AuthManager::new(Arc::new(MemoryStorage::new())).await?;
    let account = auth.add_offline("Steve").await?;
    let session = auth.get_session(account.id).await?;

    println!("{} ({})", session.account.profile.username, session.account.profile.uuid);
    Ok(())
}
```

## Why

Authentication is the part of a launcher everyone rewrites and nobody enjoys. The OAuth
device code flow, the Xbox Live token exchange, the XSTS user hash, the entitlement
check, the Java-compatible offline UUID — each is small, each is easy to get subtly
wrong, and most public implementations are welded to the launcher they came from.

Here the chain lives in a crate you can depend on, every step returns a typed error, and
tokens are newtypes that refuse to appear in `Debug`, `Display`, `Serialize` or log
messages. Offline sessions are labelled as offline instead of pretending to be licensed.

## Architecture

Five crates, layered so protocol details never leak into the facade:

| Crate | Package name | Responsibility |
| --- | --- | --- |
| `crates/auth-core` | `auth-core` | Accounts, profiles, secret token types, sessions, the `AccountStorage` and `AuthProvider` traits, the shared `AuthError`. No network, no filesystem. |
| `crates/auth-offline` | `auth-offline` | Offline profiles with Java-compatible UUIDs (`UUID.nameUUIDFromBytes("OfflinePlayer:" + name)`). No tokens, no network. |
| `crates/auth-microsoft` | `auth-microsoft` | Microsoft → Xbox Live → XSTS → Minecraft services → entitlements → profile. Device code and authorization code + PKCE. |
| `crates/auth-storage` | `auth-storage` | `MemoryStorage`, `JsonFileStorage` (metadata only), and the `SecretStore` abstraction (in-memory or OS keyring). |
| `crates/auth` | `minecraft-auth` | The facade: `AuthManager`, provider registry, token reuse, offline session assembly. Re-exports the public type surface. |

`auth-offline` and `auth-microsoft` depend only on `auth-core`; storage knows nothing
about providers; the facade knows nothing about HTTP. You can use the pieces separately.

## Quick start

```toml
[dependencies]
minecraft-auth = "0.1"
tokio = { version = "1", features = ["rt", "macros"] }
```

The facade has three features, all enabled by default:

| Feature | Default | Enables |
| --- | --- | --- |
| `microsoft` | yes | The Microsoft chain: `MicrosoftProvider`, `AuthManager::add_microsoft`, `add_microsoft_with_prompt`. |
| `offline` | yes | Local profiles: `AuthManager::add_offline`, `OfflineProvider`. |
| `secure-storage` | yes | The platform keyring inside `auth-storage` (`KeyringSecretStore`). |

For an offline-only tool or a CI build:

```toml
minecraft-auth = { version = "0.1", default-features = false, features = ["offline"] }
```

Storage does not have to be configured: `AuthManager::new` uses whatever `AccountStorage`
you pass. `MemoryStorage` for tests and portable sessions, `JsonFileStorage` for a real
launcher.

## Offline accounts

Offline accounts need only a name. The UUID is derived from it the same way the vanilla
server does, so a LAN world keeps the player's inventory across launches.

```rust
use std::sync::Arc;

use minecraft_auth::{AuthManager, JsonFileStorage, InMemorySecretStore};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), minecraft_auth::AuthError> {
    let storage = Arc::new(JsonFileStorage::new(
        "accounts.json",
        Arc::new(InMemorySecretStore::new()),
    ));
    storage.initialize().await?;

    let auth = AuthManager::new(storage).await?;

    let account = auth.add_offline("Steve").await?;
    auth.set_active_account(Some(account.id)).await?;

    let session = auth.get_session(account.id).await?;
    println!("name:    {}", session.account.profile.username);
    println!("uuid:    {}", session.account.profile.uuid);
    println!("licence: {:?}", session.license); // Offline
    assert!(session.minecraft_access_token.is_none());

    Ok(())
}
```

Names are validated (3–16 ASCII letters, digits and underscore). An offline account is
created and stored, but it does not become active automatically — call
`set_active_account` if the launcher should remember it.

`refresh` on an offline account returns `AuthError::ProviderUnsupported("offline")`,
because there is nothing to refresh. `get_session` works and returns a session with
`LicenseStatus::Offline` and no token.

## Microsoft accounts

The device code flow is the easiest one to ship: the user opens a page, types a short
code, and the library polls until the login completes.

```rust
use std::sync::Arc;

use minecraft_auth::{AuthManager, JsonFileStorage, KeyringSecretStore};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client_id = std::env::var("MC_CLIENT_ID")?;

    let storage = Arc::new(JsonFileStorage::new(
        "accounts.json",
        Arc::new(KeyringSecretStore::new("my-launcher")),
    ));
    storage.initialize().await?;

    let auth = AuthManager::builder()
        .storage(storage)
        .microsoft_client_id(client_id)
        .build()
        .await?;

    // the callback runs once, while the login is pending: draw the code and return
    let account = auth
        .add_microsoft_with_prompt(|prompt| {
            println!("{}", prompt.message);
            println!("open: {}", prompt.verification_uri);
            println!("code: {}", prompt.user_code);
        })
        .await?;

    let session = auth.get_session(account.id).await?;
    println!("signed in as {}", session.account.profile.username);
    println!("token valid for {} minutes", session.expires_in(minecraft_auth::now_unix()) / 60);

    Ok(())
}
```

`KeyringSecretStore` needs the `secure-storage` feature. Swap it for
`InMemorySecretStore` if credentials may die with the process.

The callback must be quick — show the prompt, return. Polling happens inside the
provider. If you want the prompt as a log line instead, use `AuthManager::add_microsoft`.

### Browser login (authorization code + PKCE)

If the launcher can open a browser, one call does the whole dance: `MicrosoftProvider`
binds a loopback listener on `127.0.0.1:27666`, gives you the URL to open, accepts the
redirect, checks the state and exchanges the code.

```rust
use auth_microsoft::MicrosoftProvider;

let provider = MicrosoftProvider::new(client_id);

// `on_url` runs once, as soon as the listener is up: open the URL in a browser
let session = provider
    .authenticate_with_browser(|url| println!("open {url}"))
    .await?;
```

The default redirect is `http://localhost:27666/callback` (`DEFAULT_REDIRECT_URI`).
Register it once on the Azure app under **Authentication → Add a platform → Mobile and
desktop applications**. Azure ignores the port when matching a `localhost` redirect, so
the same registration also accepts a listener on a random port: build the provider with
`with_redirect_uri("http://localhost:<port>/callback")` and bind that port. Only `GET`
on the redirect path is accepted; everything else gets a `404` and the listener keeps
waiting. If nobody finishes the login in five minutes the call fails with
`AuthError::OAuth`.

If you want to drive the two halves yourself, `authorization_url()` returns a URL, state
and PKCE verifier, and `exchange_authorization_code()` accepts the raw code, the full
redirect URL or its query string.

### Endpoints

| Step | Method and URL |
| --- | --- |
| Device code | `POST https://login.microsoftonline.com/consumers/oauth2/v2.0/devicecode` |
| Token | `POST https://login.microsoftonline.com/consumers/oauth2/v2.0/token` |
| Authorize (PKCE) | `GET https://login.microsoftonline.com/consumers/oauth2/v2.0/authorize` |
| Xbox Live | `POST https://user.auth.xboxlive.com/user/authenticate` |
| XSTS | `POST https://xsts.auth.xboxlive.com/xsts/authorize` |
| Minecraft login | `POST https://api.minecraftservices.com/authentication/login_with_xbox` |
| Entitlements | `GET https://api.minecraftservices.com/entitlements/mcstore` |
| Profile | `GET https://api.minecraftservices.com/minecraft/profile` |

Scopes are `XboxLive.signin offline_access`. Every token exchange is typed: a
`MicrosoftAccessToken` cannot be passed where an `XstsToken` is expected, and the XSTS
identity token (`XBL3.0 x=<user_hash>;<token>`) is built by `XstsToken::identity_token`.

## Security

What lives where, and what never happens:

- **Metadata** (`JsonFileStorage`) is a small JSON file with a version, the active
  account id and a list of `Account` records. An `Account` holds the local id, provider,
  Minecraft profile and timestamps. There are no tokens in it — `Account` has no token
  fields, and the integration tests read the file back to prove it.
- **Credentials** (`StoredCredentials`: the Microsoft refresh token, the cached Minecraft
  token and its expiry, the Xbox user hash) go to a `SecretStore`. In a real launcher that
  is the platform keyring via `KeyringSecretStore`; under the key `account:{id}:credentials`.
  The refresh token is the dangerous one: it can mint new access tokens without the user.
- **`Debug` and errors never contain secrets.** Every token type prints as
  `Type(**redacted**)`, `StoredCredentials` has a manual `Debug`, token types implement no
  `Serialize`, and error messages carry status codes and `XErr` values, never tokens. The
  device code's `user_code` is not a secret — it is meant to be read by a human.
- **Atomic metadata writes**: a temp file in the same directory plus `rename`. On unix the
  file is created with mode `0600`; on Windows it inherits the directory ACL.
- **Offline is not a licence.** An offline session has `LicenseStatus::Offline` and
  `minecraft_access_token == None`. The library will not invent a token to make a
  launcher's licence check pass; online-mode servers will reject an offline account, and
  that is the correct outcome.
- **No retries at this layer.** Device code polling (including `authorization_pending`,
  `slow_down` and expiry) is handled by `oauth2`; everything else fails fast with a typed
  error. Guessing at a failed token exchange just burns rate limits.

## Limitations

- **You need your own Azure application.** Register a public client app, enable the
  device code flow (or a loopback redirect for the authorization code flow), and use its
  application (client) id as `MC_CLIENT_ID`.
- **Mojang has to approve that app.** Minecraft services reject unapproved registrations
  with a 403; the library reports it as `AuthError::Configuration` and points at
  `aka.ms/mce-reviewappid`. Until the request is approved, the Xbox and XSTS steps may
  succeed while the Minecraft login does not.
- **Device code needs a browser.** The user must open `verification_uri` and type the code
  within `expires_in`. A launcher has to display the prompt; there is no fully headless
  login.
- **One pending device flow per provider instance.** Starting a new one replaces the old
  one. One sign-in at a time is also what users do in practice.
- **The authorization code flow needs a registered redirect URI.** Loopback is fine:
  register `http://localhost:27666/callback` (or the whole `http://localhost` prefix).
  Azure ignores the port when matching `localhost`, so a random port works later, and
  the returned `state` is compared before any token exchange.
- **Personal Microsoft accounts only.** The chain targets the `consumers` tenant, which is
  what Minecraft Java accounts use. Work/school tenants are not covered.
- **No game launching.** A session gives you the profile, token and licence status; JVM
  arguments, assets and the classpath are your launcher's business.
- **TLS is `native-tls`.** On Windows that is schannel, on Linux you need OpenSSL
  development headers (`libssl-dev`, `pkg-config`) to build `reqwest`.

## Minimum supported Rust version

Rust **1.88**, edition 2024, resolver 3. The floor comes from `keyring` 4.

## Development

```console
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo test -p minecraft-auth --no-default-features --features offline
cargo build -p minecraft-auth --examples
cargo doc --workspace --no-deps
```

Every test runs without network access: the Microsoft crate tests parsers, error mappers
and token redaction, and the facade tests use a counting mock provider instead of HTTP.
The examples in `crates/auth/examples/` show the offline round trip, multiple accounts,
the device code flow and the browser (authorization code + PKCE) flow; the last two need
a real account and are only compiled in CI.

## Licence

MIT. See [LICENSE](LICENSE).
