//! Stable human-readable output.
//!
//! Two shapes: a Markdown changelog for release notes and review screens, and a
//! one-line summary for lists and status bars. Both are deterministic: no
//! timestamps, no locale, no map iteration order.

use std::fmt::Write as _;

use launcher_utils::format_bytes;

use crate::content::{ContentDiff, redact_line};
use crate::instance::InstanceDiff;
use crate::release::{
    BreakingChange, DistributionWarning, MetadataField, OverrideContentChange, ReleaseDiff,
    side_label, source_label,
};

/// Renders a release comparison as Markdown.
pub fn render_release_markdown(diff: &ReleaseDiff) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "# {} {} → {}",
        md_inline(&diff.pack_name),
        diff.base_version,
        diff.remote_version
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "**Pack id:** `{}`", diff.pack_id);

    if diff.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(out, "No changes.");
        return out;
    }

    if !diff.breaking.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(out, "## Breaking changes");
        let _ = writeln!(out);
        for change in &diff.breaking {
            let _ = writeln!(out, "- {}", breaking_label(change));
        }
    }

    if !diff.pack.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(out, "## Pack");
        let _ = writeln!(out);
        for change in &diff.pack {
            let _ = writeln!(
                out,
                "- {}: {} → {}",
                change.field.as_str(),
                md_inline(&change.before),
                md_inline(&change.after)
            );
        }
    }

    if !diff.runtime.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(out, "## Runtime");
        let _ = writeln!(out);
        for change in &diff.runtime {
            let _ = writeln!(
                out,
                "- {}: {} → {}",
                change.field.as_str(),
                md_inline(&change.before),
                md_inline(&change.after)
            );
        }
    }

    if !diff.artifacts.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(out, "## Content");
        let _ = writeln!(out);
        let _ = writeln!(out, "| Change | Kind | Id | Target | Size | Details |");
        let _ = writeln!(out, "| --- | --- | --- | --- | --- | --- |");
        for artifact in &diff.artifacts.added {
            let _ = writeln!(
                out,
                "| added | {} | `{}` | {} | {} | {} |",
                artifact.kind,
                artifact.id,
                md_cell(&artifact.target),
                format_bytes(artifact.size),
                md_cell(&source_label(&artifact.source))
            );
        }
        for artifact in &diff.artifacts.removed {
            let _ = writeln!(
                out,
                "| removed | {} | `{}` | {} | {} | {} |",
                artifact.kind,
                artifact.id,
                md_cell(&artifact.target),
                format_bytes(artifact.size),
                md_cell(&source_label(&artifact.source))
            );
        }
        for update in &diff.artifacts.updated {
            let fields: Vec<&str> = update.changes.iter().map(|field| field.as_str()).collect();
            let _ = writeln!(
                out,
                "| updated | {} | `{}` | {} | {} | {} |",
                update.after.kind,
                update.id,
                md_cell(&update.after.target),
                format_bytes(update.after.size),
                fields.join(", ")
            );
        }
    }

    if !diff.overrides.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(out, "## Overrides");
        let _ = writeln!(out);
        let _ = writeln!(out, "| Change | Scope | Path | Size | Details |");
        let _ = writeln!(out, "| --- | --- | --- | --- | --- |");
        for entry in &diff.overrides.added {
            let _ = writeln!(
                out,
                "| added | {} | {} | {} | |",
                entry.scope.as_str(),
                md_cell(&entry.path),
                format_bytes(entry.size)
            );
        }
        for entry in &diff.overrides.removed {
            let _ = writeln!(
                out,
                "| removed | {} | {} | {} | |",
                entry.scope.as_str(),
                md_cell(&entry.path),
                format_bytes(entry.size)
            );
        }
        for update in &diff.overrides.updated {
            let fields: Vec<&str> = update.changes.iter().map(|field| field.as_str()).collect();
            let _ = writeln!(
                out,
                "| updated | {} | {} | {} | {} |",
                update.scope.as_str(),
                md_cell(&update.path),
                format_bytes(update.after.size),
                fields.join(", ")
            );
        }
    }

    if !diff.override_contents.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(out, "## Override previews");
        for change in &diff.override_contents {
            render_override_preview(&mut out, change);
        }
    }

    if !diff.metadata.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(out, "## Release metadata");
        let _ = writeln!(out);
        for field in &diff.metadata.changes {
            let _ = writeln!(out, "- {}", metadata_label(diff, *field));
        }
    }

    if !diff.warnings.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(out, "## Distribution");
        let _ = writeln!(out);
        for warning in &diff.warnings {
            let _ = writeln!(out, "- {}", warning_label(warning));
        }
    }

    let _ = writeln!(out);
    let _ = writeln!(out, "**Summary:** {}.", render_release_summary(diff));
    out
}

/// Compact one-line release summary for lists and status bars.
pub fn render_release_summary(diff: &ReleaseDiff) -> String {
    let summary = diff.summary();
    let mut parts = Vec::new();

    push_count(&mut parts, summary.artifacts_added, "added");
    push_count(&mut parts, summary.artifacts_removed, "removed");
    push_count(&mut parts, summary.artifacts_updated, "updated");

    let overrides = summary.overrides_added + summary.overrides_removed + summary.overrides_updated;
    push_count(&mut parts, overrides, "override change");
    push_count(&mut parts, summary.runtime_changes, "runtime change");
    push_count(&mut parts, summary.metadata_changes, "metadata change");
    push_count(&mut parts, summary.pack_changes, "pack change");
    push_count(&mut parts, summary.breaking_changes, "breaking");
    push_count(&mut parts, summary.distribution_warnings, "warning");

    if summary.download_bytes > 0 {
        parts.push(format!("{} download", format_bytes(summary.download_bytes)));
    }

    if parts.is_empty() {
        "No changes".to_owned()
    } else {
        parts.join(" · ")
    }
}

/// Renders an instance comparison as Markdown.
pub fn render_instance_markdown(diff: &InstanceDiff) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# Instance changes");
    let _ = writeln!(out);

    if !diff.has_changes() {
        let _ = writeln!(out, "No changes.");
        return out;
    }

    let _ = writeln!(out, "| Path | Change | Base | Local | Remote |");
    let _ = writeln!(out, "| --- | --- | --- | --- | --- |");
    for file in diff.actionable() {
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} | {} |",
            md_cell(&file.path),
            file.kind.as_str(),
            fingerprint_cell(file.base.as_ref()),
            fingerprint_cell(file.local.as_ref()),
            fingerprint_cell(file.remote.as_ref())
        );
    }

    let _ = writeln!(out);
    let _ = writeln!(out, "**Summary:** {}.", render_instance_summary(diff));
    out
}

/// Compact one-line instance summary.
pub fn render_instance_summary(diff: &InstanceDiff) -> String {
    if !diff.has_changes() {
        return "No changes".to_owned();
    }
    let counts = diff.counts();
    let mut parts = Vec::new();
    push_count(&mut parts, counts.conflict, "conflict");
    push_count(
        &mut parts,
        counts.remote_only + counts.added_remotely,
        "to apply",
    );
    push_count(
        &mut parts,
        counts.local_only + counts.added_locally,
        "kept local",
    );
    push_count(
        &mut parts,
        counts.locally_deleted + counts.remotely_deleted,
        "deletion",
    );
    if parts.is_empty() {
        "No changes".to_owned()
    } else {
        parts.join(" · ")
    }
}

fn render_override_preview(out: &mut String, change: &OverrideContentChange) {
    let _ = writeln!(out);
    let _ = writeln!(out, "### `{}` ({})", change.path, change.scope.as_str());

    match &change.diff {
        ContentDiff::Text(view) => {
            if view.representation_only {
                let _ = writeln!(out);
                let _ = writeln!(out, "Only line endings or a BOM differ.");
            }
            if view.redacted {
                let _ = writeln!(out);
                let _ = writeln!(out, "Credential-looking lines are redacted.");
            }
            if view.hunks.is_empty() {
                return;
            }
            let _ = writeln!(out);
            let _ = writeln!(out, "````diff");
            let _ = writeln!(out, "{} lines → {} lines", view.old_lines, view.new_lines);
            for hunk in &view.hunks {
                let _ = writeln!(out, "{}", hunk.header());
                for line in &hunk.lines {
                    let _ = writeln!(out, "{}{}", line.kind.marker(), line.text);
                }
            }
            let _ = writeln!(out, "````");
        }
        ContentDiff::Binary(view) => {
            let _ = writeln!(out);
            let _ = writeln!(
                out,
                "Binary file: {} → {} (sha256 {} → {}).",
                format_bytes(view.old_size),
                format_bytes(view.new_size),
                short_hash(&view.old_sha256),
                short_hash(&view.new_sha256)
            );
        }
        ContentDiff::Skipped(view) => {
            let _ = writeln!(out);
            let _ = writeln!(
                out,
                "File is too large to preview; compared by size and SHA-256 ({} → {}).",
                format_bytes(view.old_size),
                format_bytes(view.new_size)
            );
        }
    }
}

fn breaking_label(change: &BreakingChange) -> String {
    match change {
        BreakingChange::MinecraftLine { before, after } => format!(
            "Minecraft compatibility line: `{}` → `{}`",
            md_inline(before),
            md_inline(after)
        ),
        BreakingChange::LoaderFamily { before, after } => format!(
            "Loader family: `{}` → `{}`",
            md_inline(before),
            md_inline(after)
        ),
        BreakingChange::LoaderLine { before, after } => format!(
            "Loader compatibility line: `{}` → `{}`",
            md_inline(before),
            md_inline(after)
        ),
        BreakingChange::JavaMajorIncrease { before, after } => {
            format!("Java requirement increased: {before} → {after}")
        }
        BreakingChange::RemovedRequiredMod { id, target } => {
            format!("Required mod `{id}` was removed (`{}`)", md_inline(target))
        }
        BreakingChange::SideNarrowed { id, before, after } => format!(
            "`{id}` no longer supports every environment it used to (`{}` → `{}`)",
            side_label(*before),
            side_label(*after)
        ),
        BreakingChange::RemovedOverride { scope, path } => format!(
            "Override `{}` was removed from {} with no replacement",
            md_inline(path),
            scope.as_str()
        ),
    }
}

fn warning_label(warning: &DistributionWarning) -> String {
    match warning {
        DistributionWarning::PackLicenseChanged { before, after } => format!(
            "Pack license: {} → {}",
            optional_text(before.as_deref()),
            optional_text(after.as_deref())
        ),
        DistributionWarning::ArtifactLicenseChanged { id, before, after } => format!(
            "`{id}` license: {} → {}",
            optional_text(before.as_deref()),
            optional_text(after.as_deref())
        ),
        DistributionWarning::ArtifactSourceChanged { id, before, after } => {
            format!("`{id}` source: {before} → {after}")
        }
        DistributionWarning::AddedArtifactWithoutLicense { id, target } => format!(
            "New file `{id}` (`{}`) has no license metadata",
            md_inline(target)
        ),
    }
}

fn metadata_label(diff: &ReleaseDiff, field: MetadataField) -> String {
    let before = &diff.metadata.before;
    let after = &diff.metadata.after;
    match field {
        MetadataField::License => format!(
            "license: {} → {}",
            optional_text(before.license.as_deref()),
            optional_text(after.license.as_deref())
        ),
        MetadataField::Sources => format!(
            "sources: {} → {}",
            sources_text(&before.sources),
            sources_text(&after.sources)
        ),
        MetadataField::Channel => format!("channel: {} → {}", before.channel, after.channel),
        MetadataField::GitTag => format!(
            "git tag: {} → {}",
            optional_text(before.git_tag.as_deref()),
            optional_text(after.git_tag.as_deref())
        ),
        MetadataField::MinLauncherVersion => format!(
            "minimum launcher: {} → {}",
            before
                .min_launcher_version
                .as_ref()
                .map_or_else(|| "unset".to_owned(), ToString::to_string),
            after
                .min_launcher_version
                .as_ref()
                .map_or_else(|| "unset".to_owned(), ToString::to_string)
        ),
    }
}

fn sources_text(sources: &[String]) -> String {
    if sources.is_empty() {
        "none".to_owned()
    } else {
        let mut sorted: Vec<String> = sources.iter().map(|source| redact_line(source)).collect();
        sorted.sort();
        sorted.join(", ")
    }
}

fn optional_text(value: Option<&str>) -> String {
    value.map_or_else(|| "unknown".to_owned(), md_inline)
}

fn fingerprint_cell(fingerprint: Option<&crate::instance::FileFingerprint>) -> String {
    match fingerprint {
        Some(fingerprint) => format!(
            "{} ({})",
            fingerprint
                .sha256
                .as_deref()
                .map_or_else(|| "no hash".to_owned(), short_hash),
            format_bytes(fingerprint.size)
        ),
        None => "absent".to_owned(),
    }
}

fn short_hash(hash: &str) -> String {
    let mut short: String = hash.chars().take(8).collect();
    short.push('…');
    short
}

fn push_count(parts: &mut Vec<String>, count: usize, label: &str) {
    if count > 0 {
        parts.push(format!("{count} {label}"));
    }
}

fn md_cell(value: &str) -> String {
    md_inline(value).replace('|', "\\|")
}

fn md_inline(value: &str) -> String {
    value.replace(['\r', '\n'], " ").replace('`', "'")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instance::{FileChangeKind, FileClassification};
    use crate::release::{MetadataDiff, ReleaseInfo, ReleaseSnapshot, diff_releases};
    use pack_core::{
        ArtifactHashes, ArtifactId, ArtifactKind, ArtifactMetadata, ArtifactSource, LockStage,
        LockedPack, LockedRuntime, OverrideEntry, OverrideSet, PackId, PackLock, PackManifest,
        ReleaseChannel,
    };
    use semver::Version;

    fn manifest(version: &str) -> PackManifest {
        PackManifest {
            schema_version: 1,
            id: PackId::new("com.example.pack").expect("id"),
            name: "Example Pack".to_owned(),
            version: Version::parse(version).expect("version"),
            summary: None,
            description: None,
            authors: Vec::new(),
            license: Some("MIT".to_owned()),
            links: pack_core::Links::default(),
            game: pack_core::GameRef::minecraft("1.21.1"),
            loader: None,
            java: None,
            distribution: pack_core::Distribution::default(),
            requires: Vec::new(),
            dependencies: Vec::new(),
            overrides: pack_core::OverrideLayout::default(),
            icon: None,
            screenshots: Vec::new(),
        }
    }

    fn snapshot(version: &str) -> ReleaseSnapshot {
        ReleaseSnapshot {
            manifest: manifest(version),
            lock: PackLock {
                schema_version: 1,
                stage: LockStage::Final,
                pack: LockedPack {
                    id: PackId::new("com.example.pack").expect("id"),
                    version: Version::parse(version).expect("version"),
                },
                runtime: LockedRuntime {
                    game: pack_core::GameRef::minecraft("1.21.1"),
                    loader: None,
                    java: None,
                },
                artifacts: Vec::new(),
                overrides: OverrideSet::default(),
                release: None,
            },
            overrides: Vec::new(),
            info: ReleaseInfo::new(ReleaseChannel::Stable),
        }
    }

    #[test]
    fn empty_release_renders_a_stable_header() {
        let base = snapshot("1.0.0");
        let diff = diff_releases(base.clone(), base);
        let markdown = render_release_markdown(&diff);
        assert_eq!(
            markdown,
            "# Example Pack 1.0.0 → 1.0.0\n\n**Pack id:** `com.example.pack`\n\nNo changes.\n"
        );
        assert_eq!(render_release_summary(&diff), "No changes");
    }

    #[test]
    fn version_only_changelog_is_exact() {
        let diff = diff_releases(snapshot("1.0.0"), snapshot("1.1.0"));
        let markdown = render_release_markdown(&diff);
        assert_eq!(
            markdown,
            "# Example Pack 1.0.0 → 1.1.0\n\n\
             **Pack id:** `com.example.pack`\n\n\
             ## Pack\n\n\
             - version: 1.0.0 → 1.1.0\n\n\
             **Summary:** 1 pack change.\n"
        );
        assert_eq!(render_release_summary(&diff), "1 pack change");
    }

    #[test]
    fn artifact_rows_and_breaking_section_are_present() {
        let mut base = snapshot("1.0.0");
        base.lock.artifacts.push(pack_core::Artifact {
            id: ArtifactId::new("alpha").expect("id"),
            kind: ArtifactKind::Mod,
            target: "mods/alpha.jar".to_owned(),
            side: pack_core::Side::Both,
            required: true,
            size: 10,
            hashes: ArtifactHashes::from_sha256("a".repeat(64)),
            source: ArtifactSource::Embedded {
                path: "objects/a".to_owned(),
            },
            metadata: Some(ArtifactMetadata {
                license: Some("MIT".to_owned()),
                ..ArtifactMetadata::default()
            }),
        });
        let mut remote = snapshot("2.0.0");
        remote.lock.artifacts.push(pack_core::Artifact {
            id: ArtifactId::new("beta").expect("id"),
            kind: ArtifactKind::Mod,
            target: "mods/beta.jar".to_owned(),
            side: pack_core::Side::Both,
            required: true,
            size: 2048,
            hashes: ArtifactHashes::from_sha256("b".repeat(64)),
            source: ArtifactSource::Embedded {
                path: "objects/b".to_owned(),
            },
            metadata: Some(ArtifactMetadata {
                license: Some("MIT".to_owned()),
                ..ArtifactMetadata::default()
            }),
        });

        let diff = diff_releases(base, remote);
        let markdown = render_release_markdown(&diff);
        assert!(markdown.contains("## Breaking changes"));
        assert!(markdown.contains("Required mod `alpha` was removed"));
        assert!(markdown.contains("| added | mod | `beta` | mods/beta.jar | 2 KiB | embedded |"));
        assert!(render_release_summary(&diff).contains("1 added"));
        assert!(render_release_summary(&diff).contains("1 breaking"));
        assert!(render_release_summary(&diff).contains("2 KiB download"));
    }

    #[test]
    fn metadata_and_warnings_render() {
        let diff = ReleaseDiff {
            pack_id: PackId::new("com.example.pack").expect("id"),
            pack_name: "Example".to_owned(),
            base_version: Version::new(1, 0, 0),
            remote_version: Version::new(1, 0, 0),
            pack: Vec::new(),
            runtime: Vec::new(),
            artifacts: pack_lock::diff::ArtifactDiff::default(),
            overrides: pack_lock::diff::OverrideDiff::default(),
            metadata: MetadataDiff {
                before: ReleaseInfo::new(ReleaseChannel::Stable),
                after: ReleaseInfo {
                    license: Some("Apache-2.0".to_owned()),
                    sources: vec!["https://example.org".to_owned()],
                    channel: ReleaseChannel::Beta,
                    git_tag: None,
                    min_launcher_version: None,
                },
                changes: vec![
                    MetadataField::License,
                    MetadataField::Sources,
                    MetadataField::Channel,
                ],
            },
            override_contents: Vec::new(),
            breaking: Vec::new(),
            warnings: vec![DistributionWarning::PackLicenseChanged {
                before: None,
                after: Some("Apache-2.0".to_owned()),
            }],
        };
        let markdown = render_release_markdown(&diff);
        assert!(markdown.contains("license: unknown → Apache-2.0"));
        assert!(markdown.contains("channel: stable → beta"));
        assert!(markdown.contains("Pack license: unknown → Apache-2.0"));
    }

    #[test]
    fn override_preview_uses_redacted_lines() {
        let mut base = snapshot("1.0.0");
        base.overrides = vec![crate::release::OverrideFile {
            scope: crate::OverrideScope::Common,
            path: "config/a.toml".to_owned(),
            size: 18,
            sha256: "a".repeat(64),
            bytes: Some(b"password = old123\n".to_vec()),
        }];
        base.lock.overrides.common.push(OverrideEntry {
            path: "config/a.toml".to_owned(),
            size: 18,
            hashes: ArtifactHashes::from_sha256("a".repeat(64)),
        });
        let mut remote = snapshot("1.1.0");
        remote.overrides = vec![crate::release::OverrideFile {
            scope: crate::OverrideScope::Common,
            path: "config/a.toml".to_owned(),
            size: 18,
            sha256: "b".repeat(64),
            bytes: Some(b"password = new456\n".to_vec()),
        }];
        remote.lock.overrides.common.push(OverrideEntry {
            path: "config/a.toml".to_owned(),
            size: 18,
            hashes: ArtifactHashes::from_sha256("b".repeat(64)),
        });

        let diff = diff_releases(base, remote);
        let markdown = render_release_markdown(&diff);
        assert!(markdown.contains("Credential-looking lines are redacted."));
        assert!(!markdown.contains("old123"));
        assert!(!markdown.contains("new456"));
        assert!(markdown.contains("[redacted]"));
    }

    #[test]
    fn instance_summary_is_compact_and_stable() {
        let diff = crate::instance::InstanceDiff {
            files: vec![
                FileClassification {
                    path: "mods/a.jar".to_owned(),
                    kind: FileChangeKind::RemoteOnly,
                    base: None,
                    local: None,
                    remote: None,
                    local_changed: false,
                    remote_changed: true,
                },
                FileClassification {
                    path: "mods/b.jar".to_owned(),
                    kind: FileChangeKind::Conflict,
                    base: None,
                    local: None,
                    remote: None,
                    local_changed: true,
                    remote_changed: true,
                },
            ],
        };
        assert_eq!(render_instance_summary(&diff), "1 conflict · 1 to apply");
        let markdown = render_instance_markdown(&diff);
        assert!(markdown.contains("| mods/a.jar | remote_only |"));
        assert!(markdown.contains("| mods/b.jar | conflict |"));
    }

    #[test]
    fn instance_with_no_actionable_files_renders_clean() {
        let diff = crate::instance::InstanceDiff {
            files: vec![FileClassification {
                path: "mods/a.jar".to_owned(),
                kind: FileChangeKind::Unchanged,
                base: None,
                local: None,
                remote: None,
                local_changed: false,
                remote_changed: false,
            }],
        };
        assert_eq!(render_instance_summary(&diff), "No changes");
        assert_eq!(
            render_instance_markdown(&diff),
            "# Instance changes\n\nNo changes.\n"
        );
    }

    #[test]
    fn summary_is_deterministic_for_the_same_diff() {
        let diff = diff_releases(snapshot("1.0.0"), snapshot("2.0.0"));
        assert_eq!(
            render_release_markdown(&diff),
            render_release_markdown(&diff)
        );
        assert_eq!(render_release_summary(&diff), render_release_summary(&diff));
    }
}
