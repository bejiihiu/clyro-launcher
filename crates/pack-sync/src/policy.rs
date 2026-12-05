//! Per-file ownership and conflict strategy.
//!
//! Ownership is [`pack_core::FilePolicy`] - the model type is shared with the
//! pack formats, so there is exactly one vocabulary for `managed`, `user_data`,
//! `mergeable`, `preserve` and `generated`. This module adds the policy *rules*:
//! default ownership by path, per-path or per-glob overrides, the five update
//! strategies from the update-review flow, and the ignore list for files that
//! should never enter a snapshot.
//!
//! Rules are ordered: the later rule wins. That makes a config file easy to
//! read top to bottom, and it means a specific override belongs after the broad
//! one. Matching is case-sensitive on every platform so a plan made on Windows
//! is byte-for-byte the same plan on Linux.

use std::fmt;
use std::str::FromStr;

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use pack_core::FilePolicy;
use serde::{Deserialize, Serialize};

use crate::error::SyncError;
use crate::merge::MergeLimits;

/// What to do when the remote release changed a file the user also touched.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeStrategy {
    /// Take the release version.
    Replace,
    /// Keep the instance version.
    KeepLocal,
    /// Leave the file alone and surface a conflict.
    #[default]
    Ask,
    /// Try a line-level three-way merge, conflict if it does not fit.
    ThreeWayMerge,
    /// Put the file back to the release default.
    ResetToDefault,
}

impl MergeStrategy {
    /// Every strategy, in the order the UI shows them.
    pub const ALL: [Self; 5] = [
        Self::Replace,
        Self::KeepLocal,
        Self::Ask,
        Self::ThreeWayMerge,
        Self::ResetToDefault,
    ];

    /// Wire token.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Replace => "replace",
            Self::KeepLocal => "keep_local",
            Self::Ask => "ask",
            Self::ThreeWayMerge => "three_way_merge",
            Self::ResetToDefault => "reset_to_default",
        }
    }

    /// Strategy used when the user did not configure anything.
    ///
    /// Pack-owned files follow the release. Mergeable text is merged when it can
    /// be. Anything the user owns is left alone - that is the whole point of
    /// `preserve` and `user_data`.
    pub const fn default_for(policy: FilePolicy) -> Self {
        match policy {
            FilePolicy::Managed | FilePolicy::Generated => Self::Replace,
            FilePolicy::Mergeable => Self::ThreeWayMerge,
            FilePolicy::Preserve | FilePolicy::UserData => Self::KeepLocal,
        }
    }

    /// True when the strategy writes the release content into the instance.
    pub const fn takes_remote(self) -> bool {
        matches!(self, Self::Replace | Self::ResetToDefault)
    }
}

impl fmt::Display for MergeStrategy {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for MergeStrategy {
    type Err = SyncError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .iter()
            .copied()
            .find(|strategy| strategy.as_str() == value)
            .ok_or_else(|| SyncError::Unsupported {
                feature: format!("unknown merge strategy `{value}`"),
            })
    }
}

/// One ownership override.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyRule {
    /// Instance-relative glob. `*` stays inside one path component, `**` crosses
    /// separators.
    pub pattern: String,
    /// Ownership to apply when the pattern matches.
    pub policy: FilePolicy,
}

/// One conflict-strategy override.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StrategyRule {
    /// Instance-relative glob.
    pub pattern: String,
    /// Strategy to apply when the pattern matches.
    pub strategy: MergeStrategy,
}

/// Paths that never enter a snapshot or a sync plan.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExclusionRules {
    /// Glob patterns, matched against normalized instance-relative paths.
    #[serde(default = "default_exclusion_patterns")]
    pub patterns: Vec<String>,
}

impl Default for ExclusionRules {
    fn default() -> Self {
        Self {
            patterns: default_exclusion_patterns(),
        }
    }
}

/// The files a Minecraft instance creates on its own and that a pack must never
/// claim: logs, crash reports and temp droppings.
fn default_exclusion_patterns() -> Vec<String> {
    [
        "logs",
        "logs/**",
        "crash-reports",
        "crash-reports/**",
        ".clyro-sync",
        ".clyro-sync/**",
        "**/*.tmp",
        "**/.clyro-tmp-*",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
}

impl ExclusionRules {
    /// Compile the patterns once for repeated matching.
    pub fn compile(&self) -> Result<CompiledExclusions, SyncError> {
        let mut builder = GlobSetBuilder::new();
        for pattern in &self.patterns {
            builder.add(build_glob(pattern)?);
        }
        let set = builder.build().map_err(|error| SyncError::InvalidGlob {
            pattern: self.patterns.join(", "),
            message: error.to_string(),
        })?;
        Ok(CompiledExclusions { set })
    }
}

/// A compiled exclusion list.
#[derive(Clone, Debug)]
pub struct CompiledExclusions {
    set: GlobSet,
}

impl CompiledExclusions {
    /// True when the normalized path is on the ignore list.
    pub fn is_excluded(&self, path: &str) -> bool {
        self.is_excluded_key(&normalize_key(path))
    }

    /// Same check for an already normalized [`normalize_key`] value.
    pub(crate) fn is_excluded_key(&self, key: &str) -> bool {
        self.set.is_match(key)
    }

    /// True when no pattern was configured.
    pub fn is_empty(&self) -> bool {
        self.set.is_empty()
    }
}

/// The complete sync policy document.
///
/// It is serializable on purpose: an instance can keep its personal overrides
/// next to `options.txt` and the update review can show exactly which rules are
/// in effect.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SyncPolicy {
    /// Ownership overrides, applied in order with the last match winning.
    pub rules: Vec<PolicyRule>,
    /// Conflict-strategy overrides, same ordering rules.
    pub strategies: Vec<StrategyRule>,
    /// Paths that never participate in sync.
    pub exclusions: ExclusionRules,
    /// Global strategy override. `None` means derive it from the file policy.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_strategy: Option<MergeStrategy>,
    /// Size cap and marker settings for the text merge.
    pub merge_limits: MergeLimits,
}

impl SyncPolicy {
    /// Compile every glob once. Do this before planning a whole instance.
    pub fn compile(&self) -> Result<CompiledPolicy, SyncError> {
        #[cfg(test)]
        compile_calls::bump();
        let mut policy_builder = GlobSetBuilder::new();
        for rule in &self.rules {
            policy_builder.add(build_glob(&rule.pattern)?);
        }
        let policy_set = policy_builder
            .build()
            .map_err(|error| SyncError::InvalidGlob {
                pattern: "policy rules".to_owned(),
                message: error.to_string(),
            })?;

        let mut strategy_builder = GlobSetBuilder::new();
        for rule in &self.strategies {
            strategy_builder.add(build_glob(&rule.pattern)?);
        }
        let strategy_set = strategy_builder
            .build()
            .map_err(|error| SyncError::InvalidGlob {
                pattern: "strategy rules".to_owned(),
                message: error.to_string(),
            })?;

        Ok(CompiledPolicy {
            policy_set,
            policies: self.rules.iter().map(|rule| rule.policy).collect(),
            strategy_set,
            strategies: self.strategies.iter().map(|rule| rule.strategy).collect(),
            exclusions: self.exclusions.compile()?,
            default_strategy: self.default_strategy,
            merge_limits: self.merge_limits,
        })
    }

    /// Resolve one path without keeping a compiled policy. Handy in tests and
    /// one-off calls; bulk callers should compile once.
    pub fn resolve(&self, path: &str) -> Result<ResolvedPolicy, SyncError> {
        Ok(self.compile()?.resolve(path))
    }
}

/// The ownership and strategy that apply to one path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedPolicy {
    /// Who owns the file.
    pub policy: FilePolicy,
    /// What to do on a conflict.
    pub strategy: MergeStrategy,
    /// True when the strategy came from an explicit rule, not from the default
    /// for the ownership class. Explicit rules may overwrite `preserve` files.
    pub explicit_strategy: bool,
}

/// A compiled policy, ready to answer questions about many paths.
#[derive(Clone, Debug)]
pub struct CompiledPolicy {
    policy_set: GlobSet,
    policies: Vec<FilePolicy>,
    strategy_set: GlobSet,
    strategies: Vec<MergeStrategy>,
    exclusions: CompiledExclusions,
    default_strategy: Option<MergeStrategy>,
    merge_limits: MergeLimits,
}

impl CompiledPolicy {
    /// Ownership for one path.
    pub fn policy_for(&self, path: &str) -> FilePolicy {
        self.policy_for_key(&normalize_key(path))
    }

    /// Strategy for one path, plus whether it came from an explicit rule.
    pub fn strategy_for(&self, path: &str, policy: FilePolicy) -> (MergeStrategy, bool) {
        self.strategy_for_key(&normalize_key(path), policy)
    }

    /// Everything the planner needs for one path.
    pub fn resolve(&self, path: &str) -> ResolvedPolicy {
        self.resolve_key(&normalize_key(path))
    }

    /// Everything the planner needs in one pass: ownership, strategy and whether
    /// the path is excluded. The path is normalized once, so a bulk caller pays
    /// a single allocation per file instead of one per question.
    pub fn classify(&self, path: &str) -> (ResolvedPolicy, bool) {
        let key = normalize_key(path);
        let resolved = self.resolve_key(&key);
        (resolved, self.exclusions.is_excluded_key(&key))
    }

    /// True when the path is excluded from snapshots and plans.
    pub fn is_excluded(&self, path: &str) -> bool {
        self.exclusions.is_excluded(path)
    }

    /// The compiled ignore list, reused by the snapshot builder.
    pub fn exclusions(&self) -> &CompiledExclusions {
        &self.exclusions
    }

    /// Merge settings from the policy document.
    pub fn merge_limits(&self) -> MergeLimits {
        self.merge_limits
    }

    fn policy_for_key(&self, key: &str) -> FilePolicy {
        match last_match(&self.policy_set, key) {
            Some(index) => self.policies[index],
            None => FilePolicy::default_for(key),
        }
    }

    fn strategy_for_key(&self, key: &str, policy: FilePolicy) -> (MergeStrategy, bool) {
        match last_match(&self.strategy_set, key) {
            Some(index) => (self.strategies[index], true),
            None => (
                self.default_strategy
                    .unwrap_or_else(|| MergeStrategy::default_for(policy)),
                self.default_strategy.is_some(),
            ),
        }
    }

    fn resolve_key(&self, key: &str) -> ResolvedPolicy {
        let policy = self.policy_for_key(key);
        let (strategy, explicit_strategy) = self.strategy_for_key(key, policy);
        ResolvedPolicy {
            policy,
            strategy,
            explicit_strategy,
        }
    }
}

/// Counts [`SyncPolicy::compile`] calls in unit tests.
///
/// Thread-local on purpose: tests run in parallel threads and a plan runs on the
/// calling thread, so a test can prove "one plan == one compile" without other
/// tests racing the counter.
#[cfg(test)]
pub(crate) mod compile_calls {
    use std::cell::Cell;

    thread_local! {
        static CALLS: Cell<usize> = const { Cell::new(0) };
    }

    pub(crate) fn bump() {
        CALLS.with(|cell| cell.set(cell.get() + 1));
    }

    pub(crate) fn reset() {
        CALLS.with(|cell| cell.set(0));
    }

    pub(crate) fn count() -> usize {
        CALLS.with(Cell::get)
    }
}

/// Normalize a path for glob matching: forward slashes, no leading `./` or `/`.
pub fn normalize_key(path: &str) -> String {
    let mut key = path.replace('\\', "/");
    while let Some(stripped) = key.strip_prefix("./") {
        key = stripped.to_owned();
    }
    key.trim_start_matches('/').to_owned()
}

fn build_glob(pattern: &str) -> Result<globset::Glob, SyncError> {
    GlobBuilder::new(pattern)
        .literal_separator(true)
        .backslash_escape(false)
        .build()
        .map_err(|error| SyncError::InvalidGlob {
            pattern: pattern.to_owned(),
            message: error.to_string(),
        })
}

/// Highest matching rule index, so the last rule wins.
fn last_match(set: &GlobSet, path: &str) -> Option<usize> {
    set.matches(path).into_iter().max()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> SyncPolicy {
        SyncPolicy::default()
    }

    #[test]
    fn defaults_follow_the_instance_layout() {
        let compiled = policy().compile().expect("policy compiles");
        assert_eq!(compiled.policy_for("mods/sodium.jar"), FilePolicy::Managed);
        assert_eq!(compiled.policy_for("options.txt"), FilePolicy::Preserve);
        assert_eq!(
            compiled.policy_for("saves/World/level.dat"),
            FilePolicy::UserData
        );
        assert_eq!(
            compiled.policy_for("screenshots/2026-01-01.png"),
            FilePolicy::UserData
        );
        assert_eq!(
            compiled.policy_for("assets/objects/ab/cd"),
            FilePolicy::Generated
        );
        assert_eq!(
            compiled.policy_for("libraries/net/fabricmc/x.jar"),
            FilePolicy::Generated
        );
        assert_eq!(
            compiled.policy_for("config/create-common.toml"),
            FilePolicy::Mergeable
        );
        assert_eq!(
            compiled.policy_for("defaultconfigs/foo.toml"),
            FilePolicy::Mergeable
        );
    }

    #[test]
    fn exclusions_cover_logs_crash_reports_and_temp() {
        let compiled = policy().compile().expect("policy compiles");
        assert!(compiled.is_excluded("logs/latest.log"));
        assert!(compiled.is_excluded("logs"));
        assert!(compiled.is_excluded("crash-reports/crash-2026.txt"));
        assert!(compiled.is_excluded("config/foo.tmp"));
        assert!(compiled.is_excluded("mods/.clyro-tmp-abc.tmp"));
        assert!(!compiled.is_excluded("config/foo.toml"));
        assert!(!compiled.is_excluded("mods/sodium.jar"));
    }

    #[test]
    fn later_rule_wins_and_globs_are_component_aware() {
        let policy = SyncPolicy {
            rules: vec![
                PolicyRule {
                    pattern: "config/**".to_owned(),
                    policy: FilePolicy::Managed,
                },
                PolicyRule {
                    pattern: "config/personal/**".to_owned(),
                    policy: FilePolicy::UserData,
                },
            ],
            ..SyncPolicy::default()
        };
        let compiled = policy.compile().expect("policy compiles");
        assert_eq!(
            compiled.policy_for("config/other/a.toml"),
            FilePolicy::Managed
        );
        assert_eq!(
            compiled.policy_for("config/personal/notes.txt"),
            FilePolicy::UserData
        );
        // `*` must not cross a separator.
        assert_eq!(
            compiled.policy_for("config/deep/a/b.toml"),
            FilePolicy::Managed
        );
    }

    #[test]
    fn strategy_override_is_marked_explicit() {
        let policy = SyncPolicy {
            strategies: vec![StrategyRule {
                pattern: "options.txt".to_owned(),
                strategy: MergeStrategy::Replace,
            }],
            ..SyncPolicy::default()
        };
        let compiled = policy.compile().expect("policy compiles");
        let resolved = compiled.resolve("options.txt");
        assert_eq!(resolved.policy, FilePolicy::Preserve);
        assert_eq!(resolved.strategy, MergeStrategy::Replace);
        assert!(resolved.explicit_strategy);

        let default = compiled.resolve("mods/a.jar");
        assert_eq!(default.strategy, MergeStrategy::Replace);
        assert!(!default.explicit_strategy);
    }

    #[test]
    fn default_strategy_is_derived_from_ownership() {
        assert_eq!(
            MergeStrategy::default_for(FilePolicy::Managed),
            MergeStrategy::Replace
        );
        assert_eq!(
            MergeStrategy::default_for(FilePolicy::Mergeable),
            MergeStrategy::ThreeWayMerge
        );
        assert_eq!(
            MergeStrategy::default_for(FilePolicy::Preserve),
            MergeStrategy::KeepLocal
        );
        assert_eq!(
            MergeStrategy::default_for(FilePolicy::UserData),
            MergeStrategy::KeepLocal
        );
    }

    #[test]
    fn windows_separators_are_normalized() {
        let compiled = policy().compile().expect("policy compiles");
        assert_eq!(
            compiled.policy_for("config\\create.toml"),
            FilePolicy::Mergeable
        );
        assert!(compiled.is_excluded("logs\\latest.log"));
    }

    #[test]
    fn bad_glob_is_a_typed_error() {
        let policy = SyncPolicy {
            rules: vec![PolicyRule {
                pattern: "config/[".to_owned(),
                policy: FilePolicy::Managed,
            }],
            ..SyncPolicy::default()
        };
        let error = policy.compile().expect_err("invalid glob");
        assert!(matches!(error, SyncError::InvalidGlob { .. }));
    }

    #[test]
    fn classify_answers_every_question_from_one_normalization() {
        let policy = SyncPolicy {
            rules: vec![PolicyRule {
                pattern: "mods/*.jar".to_owned(),
                policy: FilePolicy::UserData,
            }],
            strategies: vec![StrategyRule {
                pattern: "mods/*.jar".to_owned(),
                strategy: MergeStrategy::Ask,
            }],
            ..SyncPolicy::default()
        };
        let compiled = policy.compile().expect("policy compiles");
        for path in [
            "mods/a.jar",
            "config\\create.toml",
            "./logs/latest.log",
            "saves/World/level.dat",
        ] {
            let (resolved, excluded) = compiled.classify(path);
            assert_eq!(resolved, compiled.resolve(path), "{path}");
            assert_eq!(excluded, compiled.is_excluded(path), "{path}");
            assert_eq!(resolved.policy, compiled.policy_for(path), "{path}");
        }
    }

    #[test]
    fn strategy_tokens_roundtrip() {
        for strategy in MergeStrategy::ALL {
            assert_eq!(
                strategy.as_str().parse::<MergeStrategy>().expect("parse"),
                strategy
            );
            let json = serde_json::to_string(&strategy).expect("serialize");
            let back: MergeStrategy = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(back, strategy);
        }
    }
}
