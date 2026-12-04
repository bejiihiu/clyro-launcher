//! Typed JSON reading/writing with atomic replace.
//!
//! Manifests, lockfiles and caches all want the same thing: parse into a typed
//! value with the file name in the error, and write through a temp file so a
//! crash never leaves a truncated JSON document. That is this module.

use std::path::Path;

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::error::{Result, UtilsError};
use crate::fs;

/// How to lay out written JSON.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum JsonFormat {
    /// Indented, newline-terminated. Good for files humans may edit.
    #[default]
    Pretty,
    /// Single line. Good for caches and signatures.
    Compact,
}

/// Read and parse a JSON file.
pub fn read_json<T: DeserializeOwned>(path: impl AsRef<Path>) -> Result<T> {
    let path = path.as_ref();
    let bytes = fs::read(path)?;
    serde_json::from_slice(&bytes).map_err(|source| UtilsError::Json {
        path: path.to_path_buf(),
        source,
    })
}

/// Serialize `value` and write it atomically.
pub fn write_json<T: Serialize + ?Sized>(
    path: impl AsRef<Path>,
    value: &T,
    format: JsonFormat,
) -> Result<()> {
    let path = path.as_ref();
    let mut bytes = match format {
        JsonFormat::Pretty => serde_json::to_vec_pretty(value),
        JsonFormat::Compact => serde_json::to_vec(value),
    }
    .map_err(|source| UtilsError::Json {
        path: path.to_path_buf(),
        source,
    })?;

    if format == JsonFormat::Pretty {
        bytes.push(b'\n');
    }
    fs::atomic_write(path, &bytes)
}

/// Serialize `value` with default formatting and write it atomically.
///
/// Convenience wrapper for the common "human-editable manifest" case.
pub fn atomic_write_json<T: Serialize + ?Sized>(path: impl AsRef<Path>, value: &T) -> Result<()> {
    write_json(path, value, JsonFormat::Pretty)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Sample {
        name: String,
        count: u32,
    }

    fn sample() -> Sample {
        Sample {
            name: "one".to_owned(),
            count: 7,
        }
    }

    #[test]
    fn pretty_write_then_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/sample.json");
        write_json(&path, &sample(), JsonFormat::Pretty).unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains('\n'));
        assert_eq!(read_json::<Sample>(&path).unwrap(), sample());
    }

    #[test]
    fn compact_write_is_single_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample.json");
        write_json(&path, &sample(), JsonFormat::Compact).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text, r#"{"name":"one","count":7}"#);
    }

    #[test]
    fn invalid_json_reports_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("broken.json");
        std::fs::write(&path, b"{not json").unwrap();
        let error = read_json::<Sample>(&path).unwrap_err();
        match error {
            UtilsError::Json { path: reported, .. } => assert_eq!(reported, path),
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn missing_file_is_an_io_error() {
        let dir = tempfile::tempdir().unwrap();
        let error = read_json::<Sample>(dir.path().join("nope.json")).unwrap_err();
        assert!(matches!(error, UtilsError::Io { .. }));
    }
}
