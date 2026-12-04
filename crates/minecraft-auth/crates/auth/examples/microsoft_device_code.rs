//! Microsoft sign-in through the device code flow.
//!
//! The user opens a page in any browser, types a short code and approves the login;
//! the launcher just polls in the background. This example needs a real Microsoft
//! account and a client id from your own Azure app registration, so it is compiled in
//! CI but only run by hand:
//!
//! ```text
//! MC_CLIENT_ID=00000000-0000-0000-0000-000000000000 \
//!     cargo run -p minecraft-auth --example microsoft_device_code
//! ```
//!
//! `AuthManager::add_microsoft_with_prompt` does the same thing on top of the manager
//! (and stores the account); this example stays at the provider level to show the
//! callback clearly.

use minecraft_auth::{DeviceCodePrompt, LicenseStatus, now_unix};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client_id = std::env::var("MC_CLIENT_ID")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .ok_or(
            "set MC_CLIENT_ID to the application (client) id from your Azure app registration",
        )?;

    let provider = auth_microsoft::MicrosoftProvider::new(client_id);
    println!("requesting a device code from Microsoft...");

    // the callback runs once, as soon as the code is available. this is the exact
    // place where a launcher shows the prompt in its own window and returns.
    let session = provider.authenticate_with_device_code(show_prompt).await?;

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

/// What a launcher does with the prompt: draw it and get out of the way.
fn show_prompt(prompt: &DeviceCodePrompt) {
    println!("\n{}", prompt.message);
    println!("  open:  {}", prompt.verification_uri);
    println!("  code:  {}", prompt.user_code);
    println!("  valid for {} minutes", prompt.expires_in.as_secs() / 60);
    println!("waiting for the approval in the browser...\n");
}
