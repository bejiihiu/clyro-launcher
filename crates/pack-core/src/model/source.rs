//! Where the bytes of an artifact come from.
//!
//! The enum is the normalized source model, not a provider API shape. Identifiers
//! are kept verbatim so provenance survives a round trip through an external format.
//! Network access, authentication and URL construction are somebody else's job: this
//! crate has no HTTP client on purpose.

use serde::{Deserialize, Serialize};

/// One way to obtain an artifact.
///
/// Wire form is a flat object with a `type` tag:
///
/// ```json
/// { "type": "modrinth", "projectId": "AANobbMI", "versionId": "abc", "fileId": "def" }
/// { "type": "curseforge", "projectId": 394468, "fileId": 5012312 }
/// { "type": "direct", "url": "https://cdn.example.org/file.jar" }
/// { "type": "git", "repository": "https://github.com/org/repo.git", "commit": "0f1e...", "path": "artifacts/file.jar" }
/// { "type": "artifact_store", "store": "s3-compatible", "object": "packs/abc/file.jar" }
/// { "type": "embedded", "path": "objects/sha256/0f1e..." }
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ArtifactSource {
    /// A Modrinth version file.
    #[serde(rename = "modrinth", rename_all = "camelCase")]
    Modrinth {
        /// Modrinth project slug or id.
        project_id: String,
        /// Modrinth version id.
        version_id: String,
        /// Modrinth file id within the version.
        file_id: String,
    },
    /// A CurseForge file.
    #[serde(rename = "curseforge", rename_all = "camelCase")]
    CurseForge {
        /// CurseForge project id.
        project_id: u64,
        /// CurseForge file id.
        file_id: u64,
    },
    /// A plain HTTPS URL.
    #[serde(rename = "direct", rename_all = "camelCase")]
    Direct {
        /// Absolute URL. Validated when the document is validated, kept as text in
        /// the model so a round trip never rewrites it.
        url: String,
    },
    /// A file inside a git repository at an immutable commit.
    #[serde(rename = "git", rename_all = "camelCase")]
    Git {
        /// Repository URL or local path.
        repository: String,
        /// Full commit hash, never a branch or tag.
        commit: String,
        /// Repository-relative path of the file.
        path: String,
    },
    /// An object in a content-addressed artifact store.
    #[serde(rename = "artifact_store", rename_all = "camelCase")]
    ArtifactStore {
        /// Store name configured by the user, never a credential.
        store: String,
        /// Object key inside the store.
        object: String,
    },
    /// A file shipped inside the pack archive itself.
    #[serde(rename = "embedded", rename_all = "camelCase")]
    Embedded {
        /// Archive-relative path.
        path: String,
    },
}

impl ArtifactSource {
    /// Wire tag, useful for reporting without serializing the whole source.
    pub const fn kind_tag(&self) -> &'static str {
        match self {
            Self::Modrinth { .. } => "modrinth",
            Self::CurseForge { .. } => "curseforge",
            Self::Direct { .. } => "direct",
            Self::Git { .. } => "git",
            Self::ArtifactStore { .. } => "artifact_store",
            Self::Embedded { .. } => "embedded",
        }
    }

    /// Whether fetching this source normally hits the network.
    pub const fn is_network(&self) -> bool {
        !matches!(self, Self::Embedded { .. })
    }

    /// True when the source identifies a file by an immutable provider id instead
    /// of by bytes we already hold.
    ///
    /// A draft lock may carry such an artifact with no hash and a zero size,
    /// because the provider resolves the file name, size and digests later.
    /// `Direct` still needs a hash: a bare URL does not tell us what the bytes
    /// will be. `Embedded` already has bytes, so it must be verified immediately.
    pub const fn is_provider_resolvable(&self) -> bool {
        matches!(
            self,
            Self::Modrinth { .. }
                | Self::CurseForge { .. }
                | Self::Git { .. }
                | Self::ArtifactStore { .. }
        )
    }

    /// Source-specific paths that have to pass the path guard as well.
    pub fn relative_paths(&self) -> Vec<&str> {
        match self {
            Self::Git { path, .. } | Self::Embedded { path } => vec![path.as_str()],
            Self::ArtifactStore { object, .. } => vec![object.as_str()],
            Self::Modrinth { .. } | Self::CurseForge { .. } | Self::Direct { .. } => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modrinth_wire_shape_is_flat_and_camel_case() {
        let source = ArtifactSource::Modrinth {
            project_id: "AANobbMI".into(),
            version_id: "ver".into(),
            file_id: "file".into(),
        };
        let value = serde_json::to_value(&source).expect("serialize");
        assert_eq!(
            value,
            serde_json::json!({
                "type": "modrinth",
                "projectId": "AANobbMI",
                "versionId": "ver",
                "fileId": "file",
            })
        );
    }

    #[test]
    fn every_source_roundtrips() {
        let sources = [
            ArtifactSource::Modrinth {
                project_id: "p".into(),
                version_id: "v".into(),
                file_id: "f".into(),
            },
            ArtifactSource::CurseForge {
                project_id: 1,
                file_id: 2,
            },
            ArtifactSource::Direct {
                url: "https://example.org/a.jar".into(),
            },
            ArtifactSource::Git {
                repository: "https://example.org/repo.git".into(),
                commit: "a".repeat(40),
                path: "artifacts/a.jar".into(),
            },
            ArtifactSource::ArtifactStore {
                store: "r2".into(),
                object: "packs/a.jar".into(),
            },
            ArtifactSource::Embedded {
                path: "objects/sha256/abc".into(),
            },
        ];
        for source in sources {
            let text = serde_json::to_string(&source).expect("serialize");
            let back: ArtifactSource = serde_json::from_str(&text).expect("deserialize");
            assert_eq!(source, back);
        }
    }

    #[test]
    fn unknown_tag_is_a_deserialize_error() {
        let error = serde_json::from_str::<ArtifactSource>(r#"{"type":"ftp","url":"x"}"#)
            .expect_err("unknown tag");
        assert!(error.to_string().contains("unknown variant"));
    }

    #[test]
    fn only_id_based_sources_are_provider_resolvable() {
        let resolvable = [
            ArtifactSource::Modrinth {
                project_id: "p".into(),
                version_id: "v".into(),
                file_id: "f".into(),
            },
            ArtifactSource::CurseForge {
                project_id: 1,
                file_id: 2,
            },
            ArtifactSource::Git {
                repository: "https://example.org/repo.git".into(),
                commit: "a".repeat(40),
                path: "artifacts/a.jar".into(),
            },
            ArtifactSource::ArtifactStore {
                store: "r2".into(),
                object: "packs/a.jar".into(),
            },
        ];
        for source in resolvable {
            assert!(source.is_provider_resolvable(), "{source:?}");
        }
        assert!(
            !ArtifactSource::Direct {
                url: "https://example.org/a.jar".into()
            }
            .is_provider_resolvable()
        );
        assert!(
            !ArtifactSource::Embedded {
                path: "objects/a".into()
            }
            .is_provider_resolvable()
        );
    }
}
