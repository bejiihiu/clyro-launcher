//! Catalogue tags: game versions, loaders and categories.
//!
//! These lists change rarely and Modrinth sends ETags for them, so the shared
//! validator cache does the heavy lifting. They are also the source of truth for
//! the UI filter pickers: never hardcode a Minecraft version list.

use crate::client::ModrinthClient;
use crate::error::ModrinthError;
use crate::models::{Category, GameVersion, Loader};

impl ModrinthClient {
    /// Every Minecraft version Modrinth knows, newest first.
    pub async fn game_versions(&self) -> Result<Vec<GameVersion>, ModrinthError> {
        let url = self.endpoint(&["tag", "game_version"])?;
        self.get_json(url, "tag", "game_version").await
    }

    /// Every loader token, with the project types it supports.
    pub async fn loaders(&self) -> Result<Vec<Loader>, ModrinthError> {
        let url = self.endpoint(&["tag", "loader"])?;
        self.get_json(url, "tag", "loader").await
    }

    /// Every category Modrinth exposes.
    pub async fn categories(&self) -> Result<Vec<Category>, ModrinthError> {
        let url = self.endpoint(&["tag", "category"])?;
        self.get_json(url, "tag", "category").await
    }
}
