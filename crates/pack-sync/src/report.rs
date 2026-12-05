//! Human-readable plan summaries.
//!
//! The update review needs three numbers before the user commits: how much has
//! to be downloaded, how much will be removed, and which files still need a
//! decision. [`summarize`] computes them from the plan; [`render_summary`] and
//! [`render_markdown`] produce the text the UI shows.

use launcher_utils::format_bytes;
use pack_core::FilePolicy;
use pack_diff::FileFingerprint;
use serde::{Deserialize, Serialize};

use crate::plan::{ConflictReason, SyncActionKind, SyncPlan};
use crate::policy::MergeStrategy;

/// One conflict, ready for the review list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConflictSummary {
    /// Instance-relative path.
    pub path: String,
    /// Ownership that applied.
    pub policy: FilePolicy,
    /// Strategy that applied.
    pub strategy: MergeStrategy,
    /// Why a decision is needed.
    pub reason: ConflictReason,
    /// Local state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local: Option<FileFingerprint>,
    /// Remote state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<FileFingerprint>,
    /// Size and hash of the marked-up merge text, when a merge ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merged: Option<FileFingerprint>,
    /// Number of conflict regions.
    pub hunks: usize,
}

/// Counts and byte totals for one plan.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanSummary {
    /// Paths in the plan.
    pub total: usize,
    /// Files to download.
    pub download: usize,
    /// Files to replace.
    pub replace: usize,
    /// Files to delete.
    pub delete: usize,
    /// Local files kept as they are.
    pub keep: usize,
    /// Clean text merges to write.
    pub merge: usize,
    /// Decisions still needed.
    pub conflict: usize,
    /// Paths with nothing to do.
    pub skip: usize,
    /// Bytes that have to be fetched.
    pub bytes_to_download: u64,
    /// Bytes that will be removed.
    pub bytes_to_remove: u64,
    /// Conflicts in path order.
    pub conflicts: Vec<ConflictSummary>,
}

impl PlanSummary {
    /// True when nothing needs a decision.
    pub fn is_clean(&self) -> bool {
        self.conflict == 0
    }

    /// True when the plan would not change anything.
    pub fn is_noop(&self) -> bool {
        self.download == 0 && self.replace == 0 && self.delete == 0 && self.merge == 0
    }
}

/// Compute the summary.
pub fn summarize(plan: &SyncPlan) -> PlanSummary {
    let mut summary = PlanSummary {
        total: plan.actions.len(),
        ..PlanSummary::default()
    };
    for action in &plan.actions {
        match action.kind {
            SyncActionKind::Download => {
                summary.download += 1;
                summary.bytes_to_download += action.download.as_ref().map_or(0, |spec| spec.size);
            }
            SyncActionKind::Replace => {
                summary.replace += 1;
                summary.bytes_to_download += action.download.as_ref().map_or(0, |spec| spec.size);
            }
            SyncActionKind::Delete => {
                summary.delete += 1;
                summary.bytes_to_remove += action.local.as_ref().map_or(0, |local| local.size);
            }
            SyncActionKind::Merge => {
                summary.merge += 1;
                summary.bytes_to_download += action.download.as_ref().map_or(0, |spec| spec.size);
            }
            SyncActionKind::Conflict => {
                summary.conflict += 1;
                let info = action.conflict.as_ref();
                summary.conflicts.push(ConflictSummary {
                    path: action.path.clone(),
                    policy: action.policy,
                    strategy: action.strategy,
                    reason: info
                        .map(|info| info.reason)
                        .unwrap_or(ConflictReason::StrategyAsk),
                    local: action.local.clone(),
                    remote: action.remote.clone(),
                    merged: info.and_then(|info| info.merged.clone()),
                    hunks: info.map_or(0, |info| info.hunks),
                });
            }
            SyncActionKind::Keep => summary.keep += 1,
            SyncActionKind::Skip => summary.skip += 1,
        }
    }
    summary
}

impl SyncPlan {
    /// Shortcut for [`summarize`].
    pub fn summary(&self) -> PlanSummary {
        summarize(self)
    }
}

/// Plain-text summary for a log line or a dialog.
pub fn render_summary(plan: &SyncPlan) -> String {
    let summary = summarize(plan);
    let mut text = String::new();
    text.push_str(&format!("Sync plan: {} paths\n", summary.total));
    text.push_str(&format!(
        "  download: {} ({})\n",
        summary.download,
        format_bytes(summary.bytes_to_download)
    ));
    text.push_str(&format!("  replace: {}\n", summary.replace));
    text.push_str(&format!(
        "  delete: {} ({})\n",
        summary.delete,
        format_bytes(summary.bytes_to_remove)
    ));
    text.push_str(&format!("  merge: {}\n", summary.merge));
    text.push_str(&format!("  conflict: {}\n", summary.conflict));
    text.push_str(&format!("  keep local: {}\n", summary.keep));
    if !summary.conflicts.is_empty() {
        text.push_str("Needs a decision:\n");
        for conflict in &summary.conflicts {
            text.push_str(&format!(
                "  - {}: {} ({}, {})\n",
                conflict.path,
                conflict.reason.summary(),
                conflict.policy,
                conflict.strategy
            ));
        }
    }
    text
}

/// Markdown summary for the update review.
pub fn render_markdown(plan: &SyncPlan) -> String {
    let summary = summarize(plan);
    let mut text = String::new();
    text.push_str("## Sync plan\n\n");
    text.push_str("| Action | Files | Bytes |\n");
    text.push_str("|---|---:|---:|\n");
    text.push_str(&format!(
        "| Download | {} | {} |\n",
        summary.download,
        format_bytes(summary.bytes_to_download)
    ));
    text.push_str(&format!("| Replace | {} | - |\n", summary.replace));
    text.push_str(&format!(
        "| Delete | {} | {} |\n",
        summary.delete,
        format_bytes(summary.bytes_to_remove)
    ));
    text.push_str(&format!("| Merge | {} | - |\n", summary.merge));
    text.push_str(&format!("| Keep local | {} | - |\n", summary.keep));
    text.push_str(&format!("| Conflict | {} | - |\n", summary.conflict));
    text.push_str(&format!("| Unchanged / skipped | {} | - |\n", summary.skip));

    if !summary.conflicts.is_empty() {
        text.push_str("\n### Conflicts\n\n");
        for conflict in &summary.conflicts {
            text.push_str(&format!(
                "- `{}` - {} ({} / {})",
                conflict.path,
                conflict.reason.summary(),
                conflict.policy,
                conflict.strategy
            ));
            if conflict.hunks > 0 {
                text.push_str(&format!(", {} conflicting regions", conflict.hunks));
            }
            text.push('\n');
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::merge::MergeLimits;
    use crate::plan::{ConflictInfo, ContentSource, DownloadSpec, SyncAction, SyncReason};
    use pack_core::ArtifactSource;

    fn spec(size: u64) -> DownloadSpec {
        DownloadSpec {
            source: ContentSource::Artifact {
                source: ArtifactSource::Direct {
                    url: "https://example.org/a.jar".to_owned(),
                },
            },
            size,
            sha256: None,
        }
    }

    fn action(path: &str, kind: SyncActionKind, size: u64) -> SyncAction {
        SyncAction {
            path: path.to_owned(),
            kind,
            reason: SyncReason::RemoteUpdated,
            policy: FilePolicy::Managed,
            strategy: MergeStrategy::Replace,
            explicit_strategy: false,
            local: Some(FileFingerprint::new(size, None)),
            remote: None,
            expected: None,
            download: None,
            merge: None,
            conflict: None,
            backup: false,
        }
    }

    #[test]
    fn summary_counts_bytes_and_conflicts() {
        let mut download = action("mods/new.jar", SyncActionKind::Download, 0);
        download.download = Some(spec(1_000));
        let mut replace = action("mods/a.jar", SyncActionKind::Replace, 10);
        replace.download = Some(spec(2_000));
        let delete = action("mods/gone.jar", SyncActionKind::Delete, 300);
        let mut conflict = action("config/a.toml", SyncActionKind::Conflict, 5);
        conflict.policy = FilePolicy::Mergeable;
        conflict.strategy = MergeStrategy::ThreeWayMerge;
        conflict.conflict = Some(ConflictInfo {
            reason: ConflictReason::BothChanged,
            merged: Some(FileFingerprint::new(20, None)),
            hunks: 2,
            blocker: None,
        });
        let plan = SyncPlan {
            actions: vec![download, replace, delete, conflict],
            base_lock_digest: None,
            remote_lock_digest: None,
            merge_limits: MergeLimits::default(),
        };

        let summary = summarize(&plan);
        assert_eq!(summary.total, 4);
        assert_eq!(summary.download, 1);
        assert_eq!(summary.replace, 1);
        assert_eq!(summary.delete, 1);
        assert_eq!(summary.conflict, 1);
        assert_eq!(summary.bytes_to_download, 3_000);
        assert_eq!(summary.bytes_to_remove, 300);
        assert_eq!(summary.conflicts[0].path, "config/a.toml");
        assert_eq!(summary.conflicts[0].hunks, 2);

        let text = render_summary(&plan);
        assert!(text.contains("config/a.toml"));
        assert!(text.contains("download: 1"));
        let markdown = render_markdown(&plan);
        assert!(markdown.contains("### Conflicts"));
        assert!(markdown.contains("2 conflicting regions"));
    }
}
