//! Microsoft sign-in through authorization code + PKCE with a loopback listener.
//!
//! The library binds `127.0.0.1:27666`, hands the authorize URL to the callback (print
//! it, or open it with your launcher's preferred browser helper), waits for the browser
//! redirect and then runs the whole Xbox/Minecraft chain. This example needs a real
//! Microsoft account and a client id from your own Azure app registration:
//!
//! ```text
//! MC_CLIENT_ID=00000000-0000-0000-0000-000000000000 \
//!     cargo run -p minecraft-auth --example microsoft_browser_login
//! ```
//!
//! The redirect `http://localhost:27666/callback` has to be registered once as a
//! platform of type "Mobile and desktop applications". Azure ignores the port when
//! matching `localhost`, so a random port can be swapped in later with
//! `MicrosoftProvider::with_redirect_uri`.

use minecraft_auth::{LicenseStatus, now_unix};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client_id = std::env::var("MC_CLIENT_ID")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .ok_or(
            "set MC_CLIENT_ID to the application (client) id from your Azure app registration",
        )?;

    // defaults to http://localhost:27666/callback; pass with_redirect_uri to change it
    let provider = auth_microsoft::MicrosoftProvider::new(client_id);

    println!("waiting for the sign-in redirect on http://localhost:27666/callback");
    println!("open this url in a browser:\n");

    let session = provider
        .authenticate_with_browser(|url| println!("{url}\n"))
        .await?;

    println!(
        "\nsigned in as {} ({})",
        session.account.profile.username, session.account.profile.uuid
    );
    println!(
        "license: {}",
        match session.license {
            LicenseStatus::Licensed => "licensed (owns Java Edition)",
            LicenseStatus::Offline => "offline",
            _ => "unknown",
        }
    );
    println!(
        "minecraft token expires in {} minutes",
        session.expires_in(now_unix()) / 60
    );
    println!(
        "refresh token collected: {}",
        if session.credentials.microsoft_refresh_token.is_some() {
            "yes — persist it in the OS secret store"
        } else {
            "no"
        }
    );

    Ok(())
}
