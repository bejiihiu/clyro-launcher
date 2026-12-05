//! Locating, fetching and verifying processor libraries.
//!
//! A processor needs its own jar plus every classpath entry. Forge installers
//! ship some of them in the embedded `maven/` tree and list the rest in
//! `install_profile.json` `libraries[]` with a URL and SHA-1. Anything that is
//! not embedded is fetched through the shared download manager, ingested into
//! CAS and linked into the staging libraries tree.
//!
//! Downloads without a SHA-1 are refused: an unverifiable jar in a processor
//! classpath is not something a default-deny engine should accept.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use launcher_download::{DownloadManager, DownloadPriority, DownloadState, DownloadTask};
use launcher_metadata::{InstallProfileLibrary, MavenArtifact};
use launcher_storage::{CasStore, LinkPolicy};
use launcher_utils::{ContentHash, HashAlgorithm, hash_file};

use crate::events::CancelToken;

use super::error::ProcessorError;

/// Canonical text key for a coordinate, used to match processor references
/// against `install_profile.json` `libraries[]`.
pub(super) fn coordinate_key(coordinate: &MavenArtifact) -> String {
    let mut key = format!(
        "{}:{}:{}",
        coordinate.group, coordinate.artifact, coordinate.version
    );
    if let Some(classifier) = &coordinate.classifier {
        key.push(':');
        key.push_str(classifier);
    }
    if coordinate.extension != "jar" {
        key.push('@');
        key.push_str(&coordinate.extension);
    }
    key
}

/// Ensure one coordinate exists at `<staging>/libraries/<maven path>`.
#[allow(clippy::too_many_arguments)]
pub(super) async fn ensure_library(
    processor: usize,
    coordinate: &MavenArtifact,
    staging: &Path,
    library_roots: &[PathBuf],
    profile_libraries: &[(MavenArtifact, InstallProfileLibrary)],
    repositories: &[String],
    downloads: Option<&DownloadManager>,
    storage: Option<&CasStore>,
    cancel: &CancelToken,
) -> Result<PathBuf, ProcessorError> {
    let relative = coordinate.path();
    let library_root = staging.join("libraries");
    let destination = launcher_utils::safe_join(&library_root, &relative).map_err(|_| {
        ProcessorError::PathEscape {
            processor,
            path: relative.clone(),
            root: library_root.display().to_string(),
        }
    })?;

    let matched = profile_libraries
        .iter()
        .find(|(known, _)| known == coordinate)
        .map(|(_, library)| library);

    if destination.is_file() {
        if let Some(expected) = matched.and_then(library_sha1) {
            verify_sha1(processor, coordinate, &destination, expected).await?;
        }
        return Ok(destination);
    }

    // the install plan already downloaded and verified these into the global
    // libraries tree; reuse them instead of fetching the same jar twice
    for root in library_roots {
        let Ok(candidate) = launcher_utils::safe_join(root, &relative) else {
            continue;
        };
        if !candidate.is_file() {
            continue;
        }
        if let Some(expected) = matched.and_then(library_sha1) {
            verify_sha1(processor, coordinate, &candidate, expected).await?;
        }
        return Ok(candidate);
    }

    let mut url = None;
    let mut expected_sha1 = None;
    let mut expected_size = None;
    if let Some(library) = matched {
        if let Some(artifact) = &library.downloads.artifact {
            expected_sha1 = artifact.sha1.clone();
            expected_size = artifact.size;
            if !artifact.url.trim().is_empty() {
                url = Some(artifact.url.clone());
            }
        }
        if url.is_none()
            && let Some(base) = library
                .url
                .as_deref()
                .filter(|base| !base.trim().is_empty())
        {
            url = Some(join_base(base, &relative));
        }
    }
    if url.is_none() {
        for base in repositories {
            if is_https(base) {
                url = Some(join_base(base, &relative));
                break;
            }
        }
    }

    let Some(url) = url else {
        return Err(ProcessorError::MissingLibrary {
            processor,
            coordinate: coordinate_key(coordinate),
        });
    };
    let Some(sha1) = expected_sha1 else {
        return Err(ProcessorError::UnverifiableLibrary {
            processor,
            coordinate: coordinate_key(coordinate),
        });
    };
    if sha1.len() != HashAlgorithm::Sha1.hex_len() || !sha1.chars().all(|ch| ch.is_ascii_hexdigit())
    {
        return Err(ProcessorError::UnverifiableLibrary {
            processor,
            coordinate: coordinate_key(coordinate),
        });
    }

    let downloads = downloads.ok_or(ProcessorError::DownloaderUnavailable)?;
    if let Some(parent) = destination.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|error| super::error::io_error(parent, error))?;
    }

    let temp_dir = staging.join(".clyro").join("tmp");
    tokio::fs::create_dir_all(&temp_dir)
        .await
        .map_err(|error| super::error::io_error(&temp_dir, error))?;
    let temp = temp_dir.join(format!(
        "{}-{}-{}",
        destination
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "library.jar".to_owned()),
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |value| value.as_nanos())
    ));

    let mut task = DownloadTask::new(url, temp.clone())
        .with_priority(DownloadPriority::Critical)
        .with_expected_sha1(sha1.clone());
    if let Some(size) = expected_size {
        task = task.with_expected_size(size);
    }
    let task_id = downloads.enqueue(task).await?;
    let state = tokio::select! {
        result = downloads.wait(&task_id) => result?,
        () = cancel.cancelled() => {
            let _ = downloads.cancel(&task_id).await;
            let _ = tokio::fs::remove_file(&temp).await;
            return Err(ProcessorError::Cancelled { processor: Some(processor) });
        }
    };
    match state {
        DownloadState::Completed => {}
        DownloadState::Cancelled => {
            let _ = tokio::fs::remove_file(&temp).await;
            return Err(ProcessorError::Cancelled {
                processor: Some(processor),
            });
        }
        other => {
            let detail = downloads
                .snapshot(&task_id)
                .await
                .and_then(|progress| progress.error)
                .unwrap_or_else(|| "download failed".to_owned());
            let _ = tokio::fs::remove_file(&temp).await;
            return Err(ProcessorError::DownloadFailed {
                processor,
                coordinate: coordinate_key(coordinate),
                message: format!("task `{task_id}` ended in `{}`: {detail}", other.as_str()),
            });
        }
    }

    let placed = async {
        if let Some(cas) = storage {
            let hash = ContentHash::new(HashAlgorithm::Sha1, &sha1)?;
            let record = cas.put_file(&temp, Some(&hash)).await?;
            cas.link_record_many(
                &record,
                std::slice::from_ref(&destination),
                LinkPolicy::Auto,
            )
            .await?;
            tokio::fs::remove_file(&temp).await.ok();
            Ok::<(), ProcessorError>(())
        } else {
            tokio::fs::rename(&temp, &destination)
                .await
                .map_err(|error| super::error::io_error(&destination, error))
        }
    }
    .await;

    if let Err(error) = placed {
        let _ = tokio::fs::remove_file(&temp).await;
        return Err(error);
    }

    verify_sha1(processor, coordinate, &destination, &sha1).await?;
    Ok(destination)
}

fn library_sha1(library: &InstallProfileLibrary) -> Option<&str> {
    library
        .downloads
        .artifact
        .as_ref()
        .and_then(|artifact| artifact.sha1.as_deref())
        .filter(|sha1| !sha1.trim().is_empty())
}

fn join_base(base: &str, relative: &str) -> String {
    format!("{}/{}", base.trim_end_matches('/'), relative)
}

fn is_https(value: &str) -> bool {
    value
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
}

async fn verify_sha1(
    processor: usize,
    coordinate: &MavenArtifact,
    path: &Path,
    expected: &str,
) -> Result<(), ProcessorError> {
    let owned = path.to_path_buf();
    let actual = tokio::task::spawn_blocking(move || hash_file(HashAlgorithm::Sha1, &owned))
        .await
        .map_err(|error| ProcessorError::Utility {
            message: error.to_string(),
        })??;
    if !actual.eq_ignore_ascii_case(expected) {
        return Err(ProcessorError::LibraryHashMismatch {
            processor,
            coordinate: coordinate_key(coordinate),
            expected: expected.to_ascii_lowercase(),
            actual: actual.to_ascii_lowercase(),
        });
    }
    Ok(())
}
