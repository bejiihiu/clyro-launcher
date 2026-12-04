//! File content diffing.
//!
//! Text gets a line diff with hunks; everything else is compared by SHA-256 and
//! size. Files above [`ContentLimits::max_text_bytes`] are never loaded: only
//! their streamed hash is computed. Line endings and a UTF-8 BOM are normalized
//! before the text diff, so a CRLF checkout does not drown the real changes.
//!
//! Credential-looking lines are redacted before a preview leaves this module, so
//! the renderer and the UI cannot accidentally print a password from a config.

use std::io::Read;
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use similar::{Algorithm, ChangeTag, DiffOp, TextDiff};

use crate::error::DiffError;

/// Default cap for a text preview: 512 KiB.
pub const DEFAULT_MAX_TEXT_BYTES: usize = 512 * 1024;

/// Knobs for content diffing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContentLimits {
    /// Largest file that may be loaded for a text diff.
    pub max_text_bytes: usize,
    /// Unchanged lines kept around each hunk.
    pub context_lines: usize,
}

impl Default for ContentLimits {
    fn default() -> Self {
        Self {
            max_text_bytes: DEFAULT_MAX_TEXT_BYTES,
            context_lines: 3,
        }
    }
}

impl ContentLimits {
    /// A limit set with the given byte cap and the default context size.
    pub const fn with_max_text_bytes(max_text_bytes: usize) -> Self {
        Self {
            max_text_bytes,
            context_lines: 3,
        }
    }
}

/// One line of a rendered hunk.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffLine {
    /// Whether the line is context, removed or added.
    pub kind: DiffLineKind,
    /// 1-based line number on the old side, when the line exists there.
    pub old_line: Option<u32>,
    /// 1-based line number on the new side, when the line exists there.
    pub new_line: Option<u32>,
    /// Line text without its terminator, already redacted.
    pub text: String,
}

/// Role of a line in a hunk.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffLineKind {
    /// Present on both sides.
    Context,
    /// Removed from the old side.
    Removed,
    /// Added on the new side.
    Added,
}

impl DiffLineKind {
    /// Unified-diff marker used by the renderer.
    pub const fn marker(self) -> char {
        match self {
            Self::Context => ' ',
            Self::Removed => '-',
            Self::Added => '+',
        }
    }
}

/// One contiguous run of changes plus surrounding context.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextHunk {
    /// 1-based first line on the old side.
    pub old_start: u32,
    /// Number of old lines covered by this hunk.
    pub old_len: u32,
    /// 1-based first line on the new side.
    pub new_start: u32,
    /// Number of new lines covered by this hunk.
    pub new_len: u32,
    /// Lines in display order.
    pub lines: Vec<DiffLine>,
}

impl TextHunk {
    /// Unified-diff header, for example `@@ -1,3 +1,4 @@`.
    pub fn header(&self) -> String {
        format!(
            "@@ -{},{} +{},{} @@",
            self.old_start, self.old_len, self.new_start, self.new_len
        )
    }
}

/// Line diff of two UTF-8 documents.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextDiffView {
    /// Number of lines on the old side after newline normalization.
    pub old_lines: usize,
    /// Number of lines on the new side after newline normalization.
    pub new_lines: usize,
    /// Change hunks in file order. Empty when the normalized text is equal.
    pub hunks: Vec<TextHunk>,
    /// True when only the BOM or line endings differ, not the text itself.
    pub representation_only: bool,
    /// True when at least one previewed line was redacted.
    pub redacted: bool,
}

impl TextDiffView {
    /// True when the normalized text is identical.
    pub fn is_equal(&self) -> bool {
        self.hunks.is_empty()
    }
}

/// Hash and size comparison for non-text content.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BinaryDiffView {
    /// Old size in bytes.
    pub old_size: u64,
    /// New size in bytes.
    pub new_size: u64,
    /// Old SHA-256.
    pub old_sha256: String,
    /// New SHA-256.
    pub new_sha256: String,
    /// True when both size and hash match.
    pub equal: bool,
}

/// Why a file was not loaded for a text diff.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    /// The file is larger than the configured text cap.
    TooLarge,
}

/// Comparison of a file that was too large to preview.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedDiff {
    /// Why the preview was skipped.
    pub reason: SkipReason,
    /// Old size in bytes.
    pub old_size: u64,
    /// New size in bytes.
    pub new_size: u64,
    /// Old SHA-256, computed by streaming.
    pub old_sha256: String,
    /// New SHA-256, computed by streaming.
    pub new_sha256: String,
    /// True when both size and hash match.
    pub equal: bool,
}

/// Result of comparing two files or byte slices.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentDiff {
    /// Both sides decoded as UTF-8.
    Text(TextDiffView),
    /// At least one side is not UTF-8, or the caller asked for a byte comparison.
    Binary(BinaryDiffView),
    /// Too large to preview; hashes only.
    Skipped(SkippedDiff),
}

impl ContentDiff {
    /// True when the two sides have the same content.
    pub fn is_equal(&self) -> bool {
        match self {
            Self::Text(view) => view.is_equal(),
            Self::Binary(view) => view.equal,
            Self::Skipped(view) => view.equal,
        }
    }

    /// The text view, when the content decoded as UTF-8.
    pub fn as_text(&self) -> Option<&TextDiffView> {
        match self {
            Self::Text(view) => Some(view),
            Self::Binary(_) | Self::Skipped(_) => None,
        }
    }
}

/// Compares two byte slices within `limits`.
///
/// Anything above the text cap is hashed without being inspected further.
pub fn diff_bytes(base: &[u8], local: &[u8], limits: &ContentLimits) -> ContentDiff {
    if base.len() > limits.max_text_bytes || local.len() > limits.max_text_bytes {
        return ContentDiff::Skipped(SkippedDiff {
            reason: SkipReason::TooLarge,
            old_size: base.len() as u64,
            new_size: local.len() as u64,
            old_sha256: hash_bytes(base),
            new_sha256: hash_bytes(local),
            equal: base == local,
        });
    }

    let Some(old_text) = decode_utf8(base) else {
        return binary_diff(base, local);
    };
    let Some(new_text) = decode_utf8(local) else {
        return binary_diff(base, local);
    };

    let old_normalized = normalize_newlines(&old_text);
    let new_normalized = normalize_newlines(&new_text);
    let representation_only = old_normalized == new_normalized && base != local;

    let mut redacted = false;
    let mut hunks = Vec::new();
    if old_normalized != new_normalized {
        let diff = TextDiff::configure()
            .algorithm(Algorithm::Myers)
            .diff_lines(&old_normalized, &new_normalized);
        for group in diff.grouped_ops(limits.context_lines) {
            if let Some(hunk) = build_hunk(&diff, &group, &mut redacted) {
                hunks.push(hunk);
            }
        }
    }

    ContentDiff::Text(TextDiffView {
        old_lines: count_lines(&old_normalized),
        new_lines: count_lines(&new_normalized),
        hunks,
        representation_only,
        redacted,
    })
}

/// Compares two files, loading text up to the configured cap.
///
/// Large files are not loaded; their SHA-256 is streamed and only a
/// [`SkippedDiff`] is returned.
pub fn diff_paths(
    base: impl AsRef<Path>,
    local: impl AsRef<Path>,
    limits: &ContentLimits,
) -> Result<ContentDiff, DiffError> {
    let base = base.as_ref();
    let local = local.as_ref();

    let old_bytes = read_bounded(base, limits.max_text_bytes)?;
    let new_bytes = read_bounded(local, limits.max_text_bytes)?;

    match (old_bytes, new_bytes) {
        (Some(old), Some(new)) => Ok(diff_bytes(&old, &new, limits)),
        _ => {
            let old_size = file_size(base)?;
            let new_size = file_size(local)?;
            let old_sha256 = hash_file(base)?;
            let new_sha256 = hash_file(local)?;
            Ok(ContentDiff::Skipped(SkippedDiff {
                reason: SkipReason::TooLarge,
                old_size,
                new_size,
                equal: old_size == new_size && old_sha256 == new_sha256,
                old_sha256,
                new_sha256,
            }))
        }
    }
}

/// Redacts a credential-looking line for display.
///
/// Handles `key = value`, `"key": "value"`, `Key: value`, `export TOKEN=...` and
/// URLs with userinfo. Non-secret lines are returned unchanged.
pub fn redact_line(line: &str) -> String {
    if line.trim().is_empty() {
        return line.to_owned();
    }
    if let Some(redacted) = redact_url_userinfo(line) {
        return redacted;
    }
    let Some((position, _separator)) = split_assignment(line) else {
        return line.to_owned();
    };
    if !is_secret_key(&line[..position]) {
        return line.to_owned();
    }
    let rest = &line[position + 1..];
    let space = rest
        .chars()
        .next()
        .is_some_and(|character| character.is_whitespace());
    format!(
        "{}{}[redacted]",
        &line[..=position],
        if space { " " } else { "" }
    )
}

fn read_bounded(path: &Path, limit: usize) -> Result<Option<Vec<u8>>, DiffError> {
    let file = std::fs::File::open(path).map_err(|source| DiffError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut reader = file.take((limit as u64).saturating_add(1));
    let mut buffer = Vec::new();
    reader
        .read_to_end(&mut buffer)
        .map_err(|source| DiffError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    if buffer.len() > limit {
        Ok(None)
    } else {
        Ok(Some(buffer))
    }
}

fn file_size(path: &Path) -> Result<u64, DiffError> {
    std::fs::metadata(path)
        .map(|metadata| metadata.len())
        .map_err(|source| DiffError::Io {
            path: path.to_path_buf(),
            source,
        })
}

fn hash_file(path: &Path) -> Result<String, DiffError> {
    launcher_utils::hash_file(launcher_utils::HashAlgorithm::Sha256, path).map_err(|source| {
        DiffError::Hash {
            path: path.to_path_buf(),
            source,
        }
    })
}

fn hash_bytes(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn binary_diff(base: &[u8], local: &[u8]) -> ContentDiff {
    let old_sha256 = hash_bytes(base);
    let new_sha256 = hash_bytes(local);
    ContentDiff::Binary(BinaryDiffView {
        old_size: base.len() as u64,
        new_size: local.len() as u64,
        equal: base.len() == local.len() && old_sha256 == new_sha256,
        old_sha256,
        new_sha256,
    })
}

/// Strips a UTF-8 BOM and validates the rest.
fn decode_utf8(bytes: &[u8]) -> Option<String> {
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    std::str::from_utf8(bytes).ok().map(ToOwned::to_owned)
}

fn normalize_newlines(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

fn count_lines(text: &str) -> usize {
    if text.is_empty() {
        0
    } else {
        text.strip_suffix('\n').unwrap_or(text).split('\n').count()
    }
}

fn build_hunk(
    diff: &TextDiff<'_, '_, str>,
    group: &[DiffOp],
    redacted: &mut bool,
) -> Option<TextHunk> {
    let first = group.first()?;
    let (mut old_start, _) = op_old(first);
    let (mut new_start, _) = op_new(first);
    let mut old_len = 0usize;
    let mut new_len = 0usize;
    let mut lines = Vec::new();

    for op in group {
        let (op_old_start, op_old_len) = op_old(op);
        let (op_new_start, op_new_len) = op_new(op);
        if op_old_len > 0 || op_new_len > 0 {
            old_start = old_start.min(op_old_start);
            new_start = new_start.min(op_new_start);
        }
        old_len += op_old_len;
        new_len += op_new_len;

        for change in diff.iter_changes(op) {
            let kind = match change.tag() {
                ChangeTag::Equal => DiffLineKind::Context,
                ChangeTag::Delete => DiffLineKind::Removed,
                ChangeTag::Insert => DiffLineKind::Added,
            };
            let raw = change.value();
            let trimmed = raw.strip_suffix('\n').unwrap_or(raw);
            let text = redact_line(trimmed);
            if text != trimmed {
                *redacted = true;
            }
            lines.push(DiffLine {
                kind,
                old_line: change.old_index().map(as_line_number),
                new_line: change.new_index().map(as_line_number),
                text,
            });
        }
    }

    Some(TextHunk {
        old_start: as_line_number(old_start),
        old_len: old_len as u32,
        new_start: as_line_number(new_start),
        new_len: new_len as u32,
        lines,
    })
}

fn as_line_number(index: usize) -> u32 {
    u32::try_from(index.saturating_add(1)).unwrap_or(u32::MAX)
}

fn op_old(op: &DiffOp) -> (usize, usize) {
    match *op {
        DiffOp::Equal { old_index, len, .. } => (old_index, len),
        DiffOp::Delete {
            old_index, old_len, ..
        } => (old_index, old_len),
        DiffOp::Insert { old_index, .. } => (old_index, 0),
        DiffOp::Replace {
            old_index, old_len, ..
        } => (old_index, old_len),
    }
}

fn op_new(op: &DiffOp) -> (usize, usize) {
    match *op {
        DiffOp::Equal { new_index, len, .. } => (new_index, len),
        DiffOp::Delete { new_index, .. } => (new_index, 0),
        DiffOp::Insert {
            new_index, new_len, ..
        } => (new_index, new_len),
        DiffOp::Replace {
            new_index, new_len, ..
        } => (new_index, new_len),
    }
}

/// First `=` or `:` that starts a value, skipping `://`.
fn split_assignment(line: &str) -> Option<(usize, char)> {
    let bytes = line.as_bytes();
    for (index, byte) in bytes.iter().copied().enumerate() {
        if byte == b'=' {
            return Some((index, '='));
        }
        if byte == b':'
            && !(bytes.get(index + 1) == Some(&b'/') && bytes.get(index + 2) == Some(&b'/'))
        {
            return Some((index, ':'));
        }
    }
    None
}

const SECRET_TOKENS: &[&str] = &[
    "password",
    "passwd",
    "passphrase",
    "secret",
    "token",
    "apikey",
    "key",
    "auth",
    "authorization",
    "credential",
    "credentials",
    "cookie",
    "session",
    "bearer",
    "signature",
    "privatekey",
    "accesskey",
    "secretkey",
    "clientsecret",
];

fn is_secret_key(prefix: &str) -> bool {
    let mut key = prefix
        .trim()
        .trim_matches(|character| matches!(character, '"' | '\'' | '-' | ' '))
        .to_ascii_lowercase();
    for lead in ["export ", "set ", "env "] {
        if let Some(rest) = key.strip_prefix(lead) {
            key = rest.to_owned();
            break;
        }
    }
    key.split(|character: char| !character.is_ascii_alphanumeric())
        .any(|token| SECRET_TOKENS.contains(&token))
}

fn redact_url_userinfo(line: &str) -> Option<String> {
    let scheme = line.find("://")?;
    let authority_start = scheme + 3;
    let at = line[authority_start..].find('@')? + authority_start;
    let slash = line[authority_start..]
        .find('/')
        .map(|offset| offset + authority_start)
        .unwrap_or(line.len());
    if at > slash {
        return None;
    }
    let userinfo = &line[authority_start..at];
    let mut output = String::with_capacity(line.len());
    output.push_str(&line[..authority_start]);
    if let Some(colon) = userinfo.find(':') {
        output.push_str(&userinfo[..=colon]);
        output.push_str("[redacted]");
    } else {
        output.push_str("[redacted]");
    }
    output.push_str(&line[at..]);
    Some(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_hunks(diff: &ContentDiff) -> &[TextHunk] {
        diff.as_text().expect("text diff").hunks.as_slice()
    }

    #[test]
    fn crlf_and_lf_are_the_same_text() {
        let diff = diff_bytes(
            b"a = 1\r\nb = 2\r\n",
            b"a = 1\nb = 2\n",
            &ContentLimits::default(),
        );
        let view = diff.as_text().expect("text");
        assert!(view.is_equal());
        assert!(view.representation_only);
        assert_eq!(view.old_lines, 2);
        assert_eq!(view.new_lines, 2);
    }

    #[test]
    fn utf8_bom_is_ignored_for_text() {
        let diff = diff_bytes(
            b"\xEF\xBB\xBFhello\n",
            "hello\n".as_bytes(),
            &ContentLimits::default(),
        );
        let view = diff.as_text().expect("text");
        assert!(view.is_equal());
        assert!(view.representation_only);
    }

    #[test]
    fn unicode_lines_diff_with_line_numbers() {
        let diff = diff_bytes(
            "привет\nмир\n".as_bytes(),
            "привет\nмир!\n".as_bytes(),
            &ContentLimits::default(),
        );
        let hunks = text_hunks(&diff);
        assert_eq!(hunks.len(), 1);
        let hunk = &hunks[0];
        assert_eq!(hunk.old_start, 1);
        assert_eq!(hunk.new_start, 1);
        assert_eq!(hunk.old_len, 2);
        assert_eq!(hunk.new_len, 2);
        let removed = hunk
            .lines
            .iter()
            .find(|line| line.kind == DiffLineKind::Removed)
            .expect("removed line");
        assert_eq!(removed.text, "мир");
        assert_eq!(removed.old_line, Some(2));
        let added = hunk
            .lines
            .iter()
            .find(|line| line.kind == DiffLineKind::Added)
            .expect("added line");
        assert_eq!(added.text, "мир!");
        assert_eq!(added.new_line, Some(2));
    }

    #[test]
    fn binary_content_is_compared_by_hash_and_size() {
        let base = [0u8, 159, 146, 150, 255];
        let same = base;
        let other = [0u8, 159, 146, 150, 254];
        let equal = diff_bytes(&base, &same, &ContentLimits::default());
        assert!(equal.is_equal());
        let changed = diff_bytes(&base, &other, &ContentLimits::default());
        match &changed {
            ContentDiff::Binary(view) => {
                assert!(!view.equal);
                assert_eq!(view.old_size, 5);
                assert_eq!(view.new_size, 5);
                assert_ne!(view.old_sha256, view.new_sha256);
            }
            _ => panic!("expected binary"),
        }
    }

    #[test]
    fn large_bytes_are_hashed_without_a_preview() {
        let limits = ContentLimits::with_max_text_bytes(8);
        let diff = diff_bytes(b"0123456789", b"0123456789", &limits);
        match diff {
            ContentDiff::Skipped(view) => {
                assert_eq!(view.reason, SkipReason::TooLarge);
                assert!(view.equal);
            }
            _ => panic!("expected skipped"),
        }
    }

    #[test]
    fn large_files_are_streamed_from_disk() {
        let dir = tempfile::tempdir().expect("temp dir");
        let base = dir.path().join("base.txt");
        let local = dir.path().join("local.txt");
        std::fs::write(&base, b"0123456789").expect("write");
        std::fs::write(&local, b"0123456789").expect("write");
        let diff =
            diff_paths(&base, &local, &ContentLimits::with_max_text_bytes(4)).expect("diff paths");
        assert!(diff.is_equal());
        assert!(matches!(diff, ContentDiff::Skipped(_)));
    }

    #[test]
    fn redacts_credentials_but_keeps_keys_and_spacing() {
        assert_eq!(redact_line("password = hunter2"), "password = [redacted]");
        assert_eq!(redact_line("  api_key: abcdef"), "  api_key: [redacted]");
        assert_eq!(
            redact_line("\"client_secret\": \"shh\""),
            "\"client_secret\": [redacted]"
        );
        assert_eq!(
            redact_line("export GITHUB_TOKEN=ghp_123"),
            "export GITHUB_TOKEN=[redacted]"
        );
        assert_eq!(
            redact_line("keyboard_layout = qwerty"),
            "keyboard_layout = qwerty"
        );
        assert_eq!(redact_line("author = someone"), "author = someone");
    }

    #[test]
    fn redacts_url_userinfo() {
        assert_eq!(
            redact_line("git clone https://user:pass@example.org/repo.git"),
            "git clone https://user:[redacted]@example.org/repo.git"
        );
        assert_eq!(
            redact_line("https://token@example.org/repo.git"),
            "https://[redacted]@example.org/repo.git"
        );
    }

    #[test]
    fn previews_never_contain_the_secret() {
        let diff = diff_bytes(
            b"password = old\nhost = a\n",
            b"password = new\nhost = a\n",
            &ContentLimits::default(),
        );
        let view = diff.as_text().expect("text");
        assert!(view.redacted);
        for hunk in &view.hunks {
            for line in &hunk.lines {
                assert!(!line.text.contains("old"));
                assert!(!line.text.contains("new"));
                assert!(line.text.contains("[redacted]") || line.text == "host = a");
            }
        }
    }

    #[test]
    fn normal_diff_is_not_marked_redacted() {
        let diff = diff_bytes(b"host = a\n", b"host = b\n", &ContentLimits::default());
        let view = diff.as_text().expect("text");
        assert!(!view.redacted);
    }

    #[test]
    fn empty_files_are_equal_and_have_no_lines() {
        let diff = diff_bytes(b"", b"", &ContentLimits::default());
        let view = diff.as_text().expect("text");
        assert!(view.is_equal());
        assert_eq!(view.old_lines, 0);
        assert_eq!(view.new_lines, 0);
        assert!(!view.representation_only);
    }

    #[test]
    fn hunk_header_is_stable() {
        let diff = diff_bytes(b"a\nb\nc\n", b"a\nB\nc\n", &ContentLimits::default());
        let hunk = &text_hunks(&diff)[0];
        assert_eq!(hunk.header(), "@@ -1,3 +1,3 @@");
        assert_eq!(hunk.lines.len(), 4);
    }
}
