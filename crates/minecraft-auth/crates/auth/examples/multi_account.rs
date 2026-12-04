//! Several offline accounts in one launcher: switch the active one, remove one.
//!
//! Still no network: `set_active_account` only updates local metadata.
//! Run it with `cargo run -p minecraft-auth --example multi_account`.

use std::sync::Arc;

use minecraft_auth::{AuthManager, MemoryStorage};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), minecraft_auth::AuthError> {
    let storage = Arc::new(MemoryStorage::new());
    let auth = AuthManager::new(storage).await?;

    let steve = auth.add_offline("Steve").await?;
    let alex = auth.add_offline("Alex").await?;
    println!(
        "added {} and {}",
        steve.profile.username, alex.profile.username
    );

    // an account that was just added is not active; the launcher picks one
    println!(
        "\nactive before switching: {}",
        describe(auth.get_active_account().await?)
    );

    auth.set_active_account(Some(alex.id)).await?;
    println!(
        "active after switching:  {}",
        describe(auth.get_active_account().await?)
    );

    // the session always belongs to the account you ask for, active or not
    let session = auth.get_session(steve.id).await?;
    println!(
        "\nsession for {}: license {}, uuid {}",
        session.account.profile.username,
        match session.license {
            minecraft_auth::LicenseStatus::Offline => "offline",
            minecraft_auth::LicenseStatus::Licensed => "licensed",
            _ => "unknown",
        },
        session.account.profile.uuid
    );

    println!("\naccounts before removal:");
    for account in auth.get_accounts().await? {
        println!("  {} ({})", account.profile.username, account.id);
    }

    // removing the active account clears the active slot as well
    auth.remove(alex.id).await?;
    println!("\nremoved {}", alex.profile.username);
    println!(
        "accounts left: {}",
        auth.get_accounts()
            .await?
            .iter()
            .map(|account| account.profile.username.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    );
    println!(
        "active after removal: {}",
        describe(auth.get_active_account().await?)
    );

    Ok(())
}

fn describe(account: Option<minecraft_auth::Account>) -> String {
    match account {
        Some(account) => format!("{} ({})", account.profile.username, account.id),
        None => "none".to_owned(),
    }
}
