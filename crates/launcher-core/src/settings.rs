//! Typed per-instance settings stored in `instance_settings`.
//!
//! The manifest keeps the install-relevant basics (memory, runtime). This module
//! is the mutable user configuration: Java override, window, environment and a
//! memory override. It round-trips through the database as one JSON document so
//! a future schema can grow without adding a column per knob.
//!
//! Never put credentials here. Tokens belong in the credential store.

use std::collections::BTreeMap;
use std::path::Path;

use launcher_db::Database;
use launcher_utils::now_unix;
use serde::{Deserialize, Serialize};

use crate::error::InstanceError;
use crate::ids::InstanceId;
use crate::manifest::{MAX_MEMORY_MIB, MIN_MEMORY_MIB, MemorySpec};

/// Key used in `instance_settings`.
pub const SETTINGS_KEY: &str = "instance.settings";

/// Largest accepted window edge.
pub const MAX_WINDOW_EDGE: u32 = 16_384;

/// Largest accepted environment value, in bytes.
pub const MAX_ENV_VALUE_BYTES: usize = 4096;

/// Largest accepted number of environment variables.
pub const MAX_ENV_VARS: usize = 64;

/// Window geometry passed to the game.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowSettings {
    /// Window width in pixels.
    pub width: u32,
    /// Window height in pixels.
    pub height: u32,
    /// Start in fullscreen.
    pub fullscreen: bool,
}

impl Default for WindowSettings {
    fn default() -> Self {
        Self {
            width: 854,
            height: 480,
            fullscreen: false,
        }
    }
}

impl WindowSettings {
    fn validate(&self) -> Result<(), String> {
        for (label, value) in [("width", self.width), ("height", self.height)] {
            if value == 0 || value > MAX_WINDOW_EDGE {
                return Err(format!(
                    "window {label} must be between 1 and {MAX_WINDOW_EDGE}"
                ));
            }
        }
        Ok(())
    }
}

/// Mutable settings for one instance.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct InstanceSettings {
    /// Per-instance memory override; the manifest value applies when `None`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory: Option<MemorySpec>,
    /// Absolute path to a Java executable, when the user overrides it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub java_path: Option<String>,
    /// Java major used for compatibility checks, when overridden.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub java_major: Option<u16>,
    /// Window geometry.
    pub window: WindowSettings,
    /// Extra environment variables for the game process.
    pub env: BTreeMap<String, String>,
}

impl InstanceSettings {
    /// Check every field before it is persisted.
    pub fn validate(&self) -> Result<(), InstanceError> {
        if let Some(memory) = &self.memory {
            if memory.minimum < MIN_MEMORY_MIB || memory.maximum > MAX_MEMORY_MIB {
                return Err(InstanceError::InvalidSettings(format!(
                    "memory must be between {MIN_MEMORY_MIB} and {MAX_MEMORY_MIB} MiB"
                )));
            }
            memory
                .validate()
                .map_err(|error| InstanceError::InvalidSettings(error.to_string()))?;
        }

        if let Some(path) = &self.java_path {
            if path.trim().is_empty() || path.contains('\0') {
                return Err(InstanceError::InvalidSettings(
                    "java path must be non-empty and contain no NUL bytes".to_owned(),
                ));
            }
            if !Path::new(path).is_absolute() {
                return Err(InstanceError::InvalidSettings(
                    "java path must be absolute".to_owned(),
                ));
            }
        }

        if let Some(major) = self.java_major
            && (major == 0 || major > 255)
        {
            return Err(InstanceError::InvalidSettings(
                "java major must be between 1 and 255".to_owned(),
            ));
        }

        self.window
            .validate()
            .map_err(InstanceError::InvalidSettings)?;

        if self.env.len() > MAX_ENV_VARS {
            return Err(InstanceError::InvalidSettings(format!(
                "at most {MAX_ENV_VARS} environment variables are allowed"
            )));
        }
        for (key, value) in &self.env {
            validate_env_key(key)?;
            if value.len() > MAX_ENV_VALUE_BYTES {
                return Err(InstanceError::InvalidSettings(format!(
                    "environment value for `{key}` is longer than {MAX_ENV_VALUE_BYTES} bytes"
                )));
            }
            if value.contains('\0') {
                return Err(InstanceError::InvalidSettings(format!(
                    "environment value for `{key}` contains a NUL byte"
                )));
            }
        }

        Ok(())
    }

    /// Load the document, or the defaults when the instance has none.
    pub async fn load(db: &Database, id: &InstanceId) -> Result<Self, InstanceError> {
        let Some(text) = db
            .instance_settings()
            .get(id.as_str(), SETTINGS_KEY)
            .await?
        else {
            return Ok(Self::default());
        };
        let settings: Self = serde_json::from_str(&text)
            .map_err(|error| InstanceError::InvalidSettings(error.to_string()))?;
        settings.validate()?;
        Ok(settings)
    }

    /// Validate and persist the document.
    pub async fn save(&self, db: &Database, id: &InstanceId) -> Result<(), InstanceError> {
        self.validate()?;
        let text = serde_json::to_string(self)
            .map_err(|error| InstanceError::InvalidSettings(error.to_string()))?;
        db.instance_settings()
            .put(id.as_str(), SETTINGS_KEY, &text, now_unix())
            .await?;
        Ok(())
    }

    /// Remove the document; the instance falls back to manifest defaults.
    pub async fn delete(db: &Database, id: &InstanceId) -> Result<bool, InstanceError> {
        Ok(db
            .instance_settings()
            .delete(id.as_str(), SETTINGS_KEY)
            .await?)
    }
}

fn validate_env_key(key: &str) -> Result<(), InstanceError> {
    if key.is_empty() || key.len() > 128 {
        return Err(InstanceError::InvalidSettings(
            "environment keys must be 1 to 128 bytes".to_owned(),
        ));
    }
    let mut chars = key.chars();
    let first = chars.next().unwrap_or('\0');
    if !(first.is_ascii_alphabetic() || first == '_') {
        return Err(InstanceError::InvalidSettings(format!(
            "environment key `{key}` must start with a letter or underscore"
        )));
    }
    if !chars.all(|character| character.is_ascii_alphanumeric() || character == '_') {
        return Err(InstanceError::InvalidSettings(format!(
            "environment key `{key}` contains an invalid character"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn settings_round_trip_through_the_database() {
        let db = Database::open_in_memory().expect("db");
        let id = InstanceId::parse("survival").expect("id");
        db.instances()
            .insert(&launcher_db::InstanceRecord {
                id: id.to_string(),
                name: "Survival".to_owned(),
                game_version: "1.21.1".to_owned(),
                game_channel: "release".to_owned(),
                loader_id: None,
                loader_version: None,
                state: launcher_db::InstanceState::Created,
                generation: 0,
                created_at: 0,
                updated_at: 0,
                last_played_at: None,
            })
            .await
            .expect("instance row");

        let defaults = InstanceSettings::load(&db, &id).await.expect("load");
        assert_eq!(defaults, InstanceSettings::default());

        let settings = InstanceSettings {
            memory: Some(MemorySpec::new(2048, 6144)),
            java_path: Some(if cfg!(windows) {
                "C:\\java\\bin\\java.exe".to_owned()
            } else {
                "/opt/java/bin/java".to_owned()
            }),
            java_major: Some(21),
            window: WindowSettings {
                width: 1280,
                height: 720,
                fullscreen: true,
            },
            env: BTreeMap::from([("MESA_GL_VERSION_OVERRIDE".to_owned(), "4.6".to_owned())]),
        };
        settings.save(&db, &id).await.expect("save");
        assert_eq!(
            InstanceSettings::load(&db, &id).await.expect("load"),
            settings
        );

        assert!(InstanceSettings::delete(&db, &id).await.expect("delete"));
    }

    #[test]
    fn rejects_bad_env_keys_and_window() {
        let mut settings = InstanceSettings::default();
        settings.env.insert("1BAD".to_owned(), "x".to_owned());
        assert!(settings.validate().is_err());

        let mut settings = InstanceSettings::default();
        settings.env.insert("GOOD".to_owned(), "x\0y".to_owned());
        assert!(settings.validate().is_err());

        let mut settings = InstanceSettings::default();
        settings.window.width = 0;
        assert!(settings.validate().is_err());

        let settings = InstanceSettings {
            java_path: Some("relative/java".to_owned()),
            ..InstanceSettings::default()
        };
        assert!(settings.validate().is_err());

        let settings = InstanceSettings {
            memory: Some(MemorySpec::new(4096, 1024)),
            ..InstanceSettings::default()
        };
        assert!(settings.validate().is_err());
    }
}
