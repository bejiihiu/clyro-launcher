//! The write side: create a version on an existing Modrinth project.
//!
//! Publishing is a deliberate, caller-initiated action. Nothing in the read
//! provider ever calls this module, and the token is read from the credential
//! store at call time instead of being kept on the shared client.
//!
//! Modrinth expects `POST /version` as `multipart/form-data` with a `data` JSON
//! part and one part per uploaded file. The personal access token goes into
//! `Authorization` as-is; adding `Bearer` is wrong for this API.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use credential_store::{CredentialId, CredentialStore};
use pack_core::ReleaseChannel;
use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderValue};
use serde::Serialize;

use crate::client::ModrinthClient;
use crate::error::ModrinthError;
use crate::models::{Dependency, Environment, Version};

/// One file part of a version upload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublishFile {
    /// Multipart field name. Must be unique and is listed in `file_parts`.
    pub part_name: String,
    /// Published file name.
    pub filename: String,
    /// File bytes.
    pub bytes: Vec<u8>,
    /// Optional MIME type.
    pub mime: Option<String>,
}

impl PublishFile {
    /// Builds a file part.
    pub fn new(part_name: impl Into<String>, filename: impl Into<String>, bytes: Vec<u8>) -> Self {
        Self {
            part_name: part_name.into(),
            filename: filename.into(),
            bytes,
            mime: None,
        }
    }

    /// Sets the MIME type.
    #[must_use]
    pub fn with_mime(mut self, mime: impl Into<String>) -> Self {
        self.mime = Some(mime.into());
        self
    }
}

/// Everything Modrinth needs for `POST /version`, minus the file bytes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PublishVersionRequest {
    /// Owning project id.
    pub project_id: String,
    /// Display name of the version.
    pub name: String,
    /// Version number, ideally semver.
    pub version_number: String,
    /// Optional changelog.
    pub changelog: Option<String>,
    /// Declared dependencies.
    pub dependencies: Vec<Dependency>,
    /// Supported Minecraft versions.
    pub game_versions: Vec<String>,
    /// Supported loaders.
    pub loaders: Vec<String>,
    /// Release channel; only stable/beta/alpha are valid for Modrinth.
    pub channel: ReleaseChannel,
    /// Featured flag.
    pub featured: bool,
    /// Optional status (`listed`, `archived`, `draft`, ...).
    pub status: Option<String>,
    /// Optional environment.
    pub environment: Option<Environment>,
    /// Role map for extra files (`sources-jar`, ...).
    pub file_types: BTreeMap<String, String>,
    /// Part name to mark primary. Defaults to the first file.
    pub primary_part: Option<String>,
}

impl PublishVersionRequest {
    /// Minimal request with an empty channel list.
    pub fn new(
        project_id: impl Into<String>,
        name: impl Into<String>,
        version_number: impl Into<String>,
    ) -> Self {
        Self {
            project_id: project_id.into(),
            name: name.into(),
            version_number: version_number.into(),
            channel: ReleaseChannel::Stable,
            ..Self::default()
        }
    }
}

/// Authenticated client for Modrinth writes.
pub struct PublishClient {
    client: ModrinthClient,
    credentials: Arc<dyn CredentialStore>,
    credential_id: CredentialId,
}

impl PublishClient {
    /// Uses the `modrinth` API key entry in the credential store.
    pub fn new(
        client: ModrinthClient,
        credentials: Arc<dyn CredentialStore>,
    ) -> Result<Self, ModrinthError> {
        let credential_id =
            CredentialId::api_key("modrinth").map_err(|error| ModrinthError::InvalidRequest {
                detail: format!("could not build the Modrinth credential id: {error}"),
            })?;
        Ok(Self {
            client,
            credentials,
            credential_id,
        })
    }

    /// Uses an explicit credential id (useful for per-account tokens).
    #[must_use]
    pub fn with_credential_id(mut self, credential_id: CredentialId) -> Self {
        self.credential_id = credential_id;
        self
    }

    /// Read client underneath, for catalog calls around a publish flow.
    pub fn client(&self) -> &ModrinthClient {
        &self.client
    }

    /// Creates a version and returns the server's canonical record.
    ///
    /// This is the only write entry point. There is no background or implicit
    /// publish path; the caller must reach this method with real file bytes.
    pub async fn publish(
        &self,
        request: &PublishVersionRequest,
        files: &[PublishFile],
    ) -> Result<Version, ModrinthError> {
        validate_request(request, files)?;

        let secret = self
            .credentials
            .get(&self.credential_id)
            .await
            .map_err(|error| ModrinthError::Credential {
                message: error.to_string(),
            })?
            .ok_or_else(|| ModrinthError::AuthRequired {
                operation: "publish version".to_owned(),
            })?;
        let authorization =
            HeaderValue::from_str(secret.expose()).map_err(|_| ModrinthError::InvalidRequest {
                detail: "the stored Modrinth token is not a valid header value".to_owned(),
            })?;

        let file_parts: Vec<&str> = files.iter().map(|file| file.part_name.as_str()).collect();
        let primary = request
            .primary_part
            .as_deref()
            .or_else(|| file_parts.first().copied());
        let version_type = channel_token(&request.channel)?;
        let data = CreateVersionData {
            name: &request.name,
            version_number: &request.version_number,
            changelog: request.changelog.as_deref(),
            dependencies: &request.dependencies,
            game_versions: &request.game_versions,
            version_type,
            loaders: &request.loaders,
            featured: request.featured,
            status: request.status.as_deref(),
            environment: request.environment.as_ref(),
            file_parts: file_parts.clone(),
            primary_file: primary,
            project_id: &request.project_id,
            file_types: &request.file_types,
        };
        let data_json =
            serde_json::to_string(&data).map_err(|error| ModrinthError::InvalidRequest {
                detail: format!("could not encode the version metadata: {error}"),
            })?;

        let build_form = || {
            let mut form = reqwest::multipart::Form::new().text("data", data_json.clone());
            for file in files {
                let mut part = reqwest::multipart::Part::bytes(file.bytes.clone())
                    .file_name(file.filename.clone());
                if let Some(mime) = file.mime.as_deref()
                    && let Ok(value) = HeaderValue::from_str(mime)
                {
                    let mut headers = HeaderMap::new();
                    headers.insert(CONTENT_TYPE, value);
                    part = part.headers(headers);
                }
                form = form.part(file.part_name.clone(), part);
            }
            form
        };

        let url = self.client.endpoint(&["version"])?;
        self.client
            .post_multipart(
                url,
                "version",
                &request.project_id,
                authorization,
                build_form,
            )
            .await
    }
}

#[derive(Serialize)]
struct CreateVersionData<'a> {
    name: &'a str,
    version_number: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    changelog: Option<&'a str>,
    dependencies: &'a [Dependency],
    game_versions: &'a [String],
    version_type: &'a str,
    loaders: &'a [String],
    featured: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    environment: Option<&'a Environment>,
    file_parts: Vec<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    primary_file: Option<&'a str>,
    project_id: &'a str,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    file_types: &'a BTreeMap<String, String>,
}

fn validate_request(
    request: &PublishVersionRequest,
    files: &[PublishFile],
) -> Result<(), ModrinthError> {
    if !is_slug(&request.project_id) {
        return Err(ModrinthError::InvalidRequest {
            detail: format!("`{}` is not a valid project id", request.project_id),
        });
    }
    for (label, value) in [
        ("name", request.name.as_str()),
        ("version_number", request.version_number.as_str()),
    ] {
        if value.trim().is_empty() || value.contains(['\r', '\n']) {
            return Err(ModrinthError::InvalidRequest {
                detail: format!("the version {label} must be one non-empty line"),
            });
        }
    }
    if request.game_versions.is_empty() {
        return Err(ModrinthError::InvalidRequest {
            detail: "pick at least one game version".to_owned(),
        });
    }
    if request.loaders.is_empty() {
        return Err(ModrinthError::InvalidRequest {
            detail: "pick at least one loader".to_owned(),
        });
    }
    if files.is_empty() {
        return Err(ModrinthError::InvalidRequest {
            detail: "a version needs at least one file".to_owned(),
        });
    }

    let mut parts = BTreeSet::new();
    for file in files {
        if !is_part_name(&file.part_name) {
            return Err(ModrinthError::InvalidRequest {
                detail: format!("`{}` is not a safe multipart part name", file.part_name),
            });
        }
        if !parts.insert(file.part_name.as_str()) {
            return Err(ModrinthError::InvalidRequest {
                detail: format!("duplicate multipart part `{}`", file.part_name),
            });
        }
        if !is_filename(&file.filename) {
            return Err(ModrinthError::InvalidRequest {
                detail: format!("`{}` is not a safe file name", file.filename),
            });
        }
        if let Some(mime) = file.mime.as_deref()
            && (!mime.contains('/')
                || mime.contains(['\r', '\n'])
                || HeaderValue::from_str(mime).is_err())
        {
            return Err(ModrinthError::InvalidRequest {
                detail: format!("`{mime}` is not a valid MIME type"),
            });
        }
    }

    if let Some(primary) = request.primary_part.as_deref()
        && !parts.contains(primary)
    {
        return Err(ModrinthError::InvalidRequest {
            detail: format!("primary file `{primary}` is not one of the uploaded parts"),
        });
    }
    for (part, role) in &request.file_types {
        if !parts.contains(part.as_str()) {
            return Err(ModrinthError::InvalidRequest {
                detail: format!("file type role names unknown part `{part}`"),
            });
        }
        if role.trim().is_empty() {
            return Err(ModrinthError::InvalidRequest {
                detail: format!("file type role for `{part}` is empty"),
            });
        }
    }
    for dependency in &request.dependencies {
        if !matches!(
            dependency.dependency_type.as_str(),
            "required" | "optional" | "incompatible" | "embedded"
        ) {
            return Err(ModrinthError::InvalidRequest {
                detail: format!("unknown dependency type `{}`", dependency.dependency_type),
            });
        }
    }
    Ok(())
}

fn channel_token(channel: &ReleaseChannel) -> Result<&'static str, ModrinthError> {
    match channel {
        ReleaseChannel::Stable => Ok("release"),
        ReleaseChannel::Beta => Ok("beta"),
        ReleaseChannel::Alpha => Ok("alpha"),
        other => Err(ModrinthError::InvalidRequest {
            detail: format!("Modrinth versions cannot use the `{other}` channel"),
        }),
    }
}

fn is_slug(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn is_part_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn is_filename(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 255
        && !value.contains(['/', '\\', '"', '\r', '\n'])
        && !value.chars().any(char::is_control)
        && value != "."
        && value != ".."
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(name: &str) -> PublishFile {
        PublishFile::new(name, format!("{name}.jar"), vec![1, 2, 3])
    }

    #[test]
    fn channel_maps_to_modrinth_tokens() {
        assert_eq!(
            channel_token(&ReleaseChannel::Stable).expect("release"),
            "release"
        );
        assert_eq!(channel_token(&ReleaseChannel::Beta).expect("beta"), "beta");
        assert_eq!(
            channel_token(&ReleaseChannel::Alpha).expect("alpha"),
            "alpha"
        );
        assert!(channel_token(&ReleaseChannel::Development).is_err());
    }

    #[test]
    fn request_rejects_duplicate_parts_and_bad_names() {
        let mut request = PublishVersionRequest::new("AABBCCDD", "1.0", "1.0.0");
        request.game_versions.push("1.21.1".into());
        request.loaders.push("fabric".into());
        assert!(validate_request(&request, &[file("a"), file("b")]).is_ok());
        assert!(validate_request(&request, &[file("a"), file("a")]).is_err());

        let bad = PublishFile::new("a", "../escape.jar", vec![1]);
        let error = validate_request(&request, &[bad]).expect_err("traversal");
        assert!(error.to_string().contains("file name"));
    }

    #[test]
    fn publish_needs_a_game_version_and_loader() {
        let request = PublishVersionRequest::new("AABBCCDD", "1.0", "1.0.0");
        assert!(validate_request(&request, &[file("a")]).is_err());
    }
}
