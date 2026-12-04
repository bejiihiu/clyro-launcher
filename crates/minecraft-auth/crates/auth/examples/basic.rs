//! Minimal offline account: create a profile, list accounts, open a session.
//!
//! Nothing here touches the network. Run it with `cargo run -p minecraft-auth --example basic`.

use std::sync::Arc;

use minecraft_auth::{AuthManager, LicenseStatus, MemoryStorage};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), minecraft_auth::AuthError> {
    // memory storage: everything is gone when the process exits. swap in
    // JsonFileStorage if the account should survive a restart.
    let storage = Arc::new(MemoryStorage::new());
    let auth = AuthManager::new(storage).await?;

    // an offline account only needs a name; the uuid is derived from it and
    // stays the same on every launch, exactly like the vanilla server does it
    let account = auth.add_offline("Steve").await?;

    println!("added account");
    println!("  name:     {}", account.profile.username);
    println!("  uuid:     {}", account.profile.uuid);
    println!("  local id: {}", account.id);

    let accounts = auth.get_accounts().await?;
    println!("\nstored accounts: {}", accounts.len());
    for stored in &accounts {
        println!("  {} ({})", stored.profile.username, stored.profile.uuid);
    }

    // a session is what a launcher would feed into the game launch
    let session = auth.get_session(account.id).await?;
    println!("\nsession for {}", session.account.profile.username);
    println!("  license: {}", license_label(session.license));
    println!(
        "  access token: {}",
        match &session.minecraft_access_token {
            Some(_) => "present",
            None => "none (offline accounts have no token)",
        }
    );

    println!(
        "\nnote: offline mode is fine for LAN worlds and mod development, but it is \
         not a licence — online-mode servers will reject this account."
    );

    Ok(())
}

fn license_label(license: LicenseStatus) -> &'static str {
    match license {
        LicenseStatus::Licensed => "licensed",
        LicenseStatus::Offline => "offline (no licence checked)",
        LicenseStatus::Unknown => "unknown",
        // LicenseStatus is non_exhaustive: a newer version may add variants
        _ => "unrecognised status",
    }
}
