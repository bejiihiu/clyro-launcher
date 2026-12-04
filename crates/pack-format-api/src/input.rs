//! What an importer is asked to read.
//!
//! One struct covers the three shapes every adapter meets: a directory already on
//! disk, an archive or loose file, and bytes that arrived from somewhere without a
//! path (a git blob, an HTTP body, a clipboard). The origin is informational: it
//! ends up in the pack provenance and in trust reviews, never in install decisions.

use std::path::PathBuf;

use pack_security::ArchiveLimits;

use crate::error::FormatKind;

/// Where the input came from, for provenance and trust display.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportOrigin {
    /// Coarse source family.
    pub kind: OriginKind,
    /// Human-readable reference: a Git URL and commit, a download URL, or a label.
    ///
    /// Never put a token, password or authorization header in here.
    pub reference: Option<String>,
}

impl ImportOrigin {
    /// Builds an origin with no reference.
    pub fn new(kind: OriginKind) -> Self {
        Self {
            kind,
            reference: None,
        }
    }

    /// Attaches a human-readable reference.
    pub fn with_reference(mut self, reference: impl Into<String>) -> Self {
        self.reference = Some(reference.into());
        self
    }
}

/// Coarse provenance family of an import.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum OriginKind {
    /// A directory the user pointed at.
    Directory,
    /// A local archive file.
    Archive,
    /// A single local file.
    File,
    /// Bytes supplied by the caller, with no meaningful path.
    Bytes,
    /// A Git repository and revision.
    Git,
    /// An HTTP(S) download.
    Remote,
    /// Anything else.
    Other,
}

impl OriginKind {
    /// Stable lowercase token.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Directory => "directory",
            Self::Archive => "archive",
            Self::File => "file",
            Self::Bytes => "bytes",
            Self::Git => "git",
            Self::Remote => "remote",
            Self::Other => "other",
        }
    }
}

/// Everything an importer may look at.
///
/// `path` is the real location for directory/archive/file inputs and a nominal
/// label when `bytes` is set. `staging_dir` is where an archive import may
/// materialize files; the importer never writes next to the source and never
/// invents a destination.
#[derive(Clone, Debug)]
pub struct ImportInput {
    /// Directory, archive, loose file, or a label for in-memory bytes.
    pub path: PathBuf,
    /// In-memory archive bytes, when the caller already has them.
    pub bytes: Option<Vec<u8>>,
    /// Format the caller expects, if it already ran its own probe.
    ///
    /// A hint is never trusted on its own: the importer still checks structural
    /// markers, and a mismatch is reported as evidence rather than silently
    /// overridden.
    pub hint: Option<FormatKind>,
    /// Where the input came from.
    pub origin: Option<ImportOrigin>,
    /// Archive and content-tree limits. `None` means
    /// [`ArchiveLimits::default`].
    pub limits: Option<ArchiveLimits>,
    /// Directory the importer may extract into. Required for archive and byte
    /// imports; directory imports read in place.
    pub staging_dir: Option<PathBuf>,
}

impl ImportInput {
    /// Reads a directory in place.
    pub fn directory(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            bytes: None,
            hint: None,
            origin: Some(ImportOrigin::new(OriginKind::Directory)),
            limits: None,
            staging_dir: None,
        }
    }

    /// Reads an archive (or a loose file a detector will classify) from disk.
    pub fn file(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            bytes: None,
            hint: None,
            origin: Some(ImportOrigin::new(OriginKind::Archive)),
            limits: None,
            staging_dir: None,
        }
    }

    /// Reads an archive from memory. `label` is only used in messages and
    /// provenance; it does not have to exist on disk.
    pub fn bytes(label: impl Into<PathBuf>, bytes: Vec<u8>) -> Self {
        Self {
            path: label.into(),
            bytes: Some(bytes),
            hint: None,
            origin: Some(ImportOrigin::new(OriginKind::Bytes)),
            limits: None,
            staging_dir: None,
        }
    }

    /// Sets the caller's expected format.
    pub fn with_hint(mut self, hint: FormatKind) -> Self {
        self.hint = Some(hint);
        self
    }

    /// Sets provenance.
    pub fn with_origin(mut self, origin: ImportOrigin) -> Self {
        self.origin = Some(origin);
        self
    }

    /// Overrides the archive/content limits.
    pub fn with_limits(mut self, limits: ArchiveLimits) -> Self {
        self.limits = Some(limits);
        self
    }

    /// Sets the directory an archive may be extracted into.
    pub fn with_staging_dir(mut self, staging_dir: impl Into<PathBuf>) -> Self {
        self.staging_dir = Some(staging_dir.into());
        self
    }

    /// Limits to apply, falling back to the shared defaults.
    pub fn effective_limits(&self) -> ArchiveLimits {
        self.limits.clone().unwrap_or_default()
    }

    /// True when the input carries bytes instead of a real path.
    pub const fn is_memory(&self) -> bool {
        self.bytes.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_inputs_keep_a_label_and_no_staging_by_default() {
        let input = ImportInput::bytes("blob.mrpack", vec![1, 2, 3]);
        assert!(input.is_memory());
        assert_eq!(input.path, PathBuf::from("blob.mrpack"));
        assert!(input.staging_dir.is_none());
        assert_eq!(input.origin.expect("origin").kind, OriginKind::Bytes);
    }

    #[test]
    fn builders_do_not_lose_the_origin() {
        let origin =
            ImportOrigin::new(OriginKind::Git).with_reference("https://example.org/pack.git@abc");
        let input = ImportInput::file("pack.zip")
            .with_hint(FormatKind::Native)
            .with_origin(origin.clone());
        assert_eq!(input.hint, Some(FormatKind::Native));
        assert_eq!(input.origin, Some(origin));
    }
}
