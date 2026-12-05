//! Mojang rule evaluation.
//!
//! Library entries, arguments and some downloads carry `rules`. The semantics are simple but
//! easy to get wrong: with no rules the entry is allowed; otherwise evaluation starts denied,
//! rules are visited in order, and **the last matching rule wins**. A rule matches when every
//! part of it matches — OS name, OS version, architecture and all feature flags.
//!
//! Everything here is a pure function of a [`RuleContext`], so the same code serves the
//! resolver, the installer and argument building without touching the host's real OS.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

/// Feature flag names Mojang uses today.
pub mod feature_flags {
    /// The player launched with `--demo`.
    pub const IS_DEMO_USER: &str = "is_demo_user";
    /// A custom window size was requested.
    pub const HAS_CUSTOM_RESOLUTION: &str = "has_custom_resolution";
    /// The launcher can handle quick-play.
    pub const HAS_QUICK_PLAYS_SUPPORT: &str = "has_quick_plays_support";
    /// Quick-play targets a singleplayer world.
    pub const IS_QUICK_PLAY_SINGLEPLAYER: &str = "is_quick_play_singleplayer";
    /// Quick-play targets a multiplayer server.
    pub const IS_QUICK_PLAY_MULTIPLAYER: &str = "is_quick_play_multiplayer";
    /// Quick-play targets Realms.
    pub const IS_QUICK_PLAY_REALMS: &str = "is_quick_play_realms";
}

/// Rule verdict (`allow` / `disallow`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RuleAction {
    /// Allow the entry while this rule is the last match.
    Allow,
    /// Deny the entry while this rule is the last match.
    Disallow,
}

/// One `rules[]` entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rule {
    /// What happens when the rule matches.
    pub action: RuleAction,
    /// OS constraint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os: Option<OsRule>,
    /// Feature constraint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub features: Option<RuleFeatures>,
}

impl Rule {
    /// Whether every part of this rule matches the context.
    pub fn matches(&self, context: &RuleContext) -> bool {
        self.os.as_ref().is_none_or(|rule| rule.matches(context))
            && self
                .features
                .as_ref()
                .is_none_or(|rule| rule.matches(&context.features))
    }
}

/// `os` block of a rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OsRule {
    /// `windows`, `linux` or `osx` (older docs also spell it `macos`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Regular expression matched against the host OS version string.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// `x86`, `x86_64` or `arm64`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arch: Option<String>,
    /// Newer metadata uses an inclusive range instead of a regex.
    #[serde(
        rename = "versionRange",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub version_range: Option<VersionRange>,
}

impl OsRule {
    fn matches(&self, context: &RuleContext) -> bool {
        if let Some(name) = &self.name {
            match Os::from_rule_name(name) {
                Some(rule_os) if rule_os == context.os => {}
                _ => return false,
            }
        }
        if let Some(arch) = &self.arch
            && !context.arch.matches_rule(arch)
        {
            return false;
        }
        if let Some(pattern) = &self.version {
            let Some(actual) = context.os_version.as_deref() else {
                return false;
            };
            match regex::Regex::new(pattern) {
                Ok(regex) if regex.is_match(actual) => {}
                Ok(_) => return false,
                Err(error) => {
                    tracing::warn!(
                        pattern = %pattern,
                        error = %error,
                        "invalid os.version regex in rule, treating it as non-matching"
                    );
                    return false;
                }
            }
        }
        if let Some(range) = &self.version_range {
            let Some(actual) = context.os_version.as_deref() else {
                return false;
            };
            if !range.contains(actual) {
                return false;
            }
        }
        true
    }
}

/// Inclusive `versionRange` bounds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionRange {
    /// Lowest accepted version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<String>,
    /// Highest accepted version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<String>,
}

impl VersionRange {
    /// Whether `value` sits inside both bounds.
    ///
    /// OS versions are not semver (`10.0.19045`), so this compares the numeric components in
    /// order and falls back to a case-insensitive string compare when there are none.
    pub fn contains(&self, value: &str) -> bool {
        if let Some(min) = &self.min
            && compare_versions(value, min) == Ordering::Less
        {
            return false;
        }
        if let Some(max) = &self.max
            && compare_versions(value, max) == Ordering::Greater
        {
            return false;
        }
        true
    }
}

/// `features` block of a rule. Unknown flags are kept so launchers can pass custom ones.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleFeatures {
    /// Demo user flag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_demo_user: Option<bool>,
    /// Custom resolution flag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_custom_resolution: Option<bool>,
    /// Quick-play support flag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_quick_plays_support: Option<bool>,
    /// Singleplayer quick-play flag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_quick_play_singleplayer: Option<bool>,
    /// Multiplayer quick-play flag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_quick_play_multiplayer: Option<bool>,
    /// Realms quick-play flag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_quick_play_realms: Option<bool>,
    /// Any other flag the document asks for.
    #[serde(flatten)]
    pub extra: BTreeMap<String, bool>,
}

impl RuleFeatures {
    fn matches(&self, enabled: &FeatureSet) -> bool {
        flag_matches(self.is_demo_user, enabled, feature_flags::IS_DEMO_USER)
            && flag_matches(
                self.has_custom_resolution,
                enabled,
                feature_flags::HAS_CUSTOM_RESOLUTION,
            )
            && flag_matches(
                self.has_quick_plays_support,
                enabled,
                feature_flags::HAS_QUICK_PLAYS_SUPPORT,
            )
            && flag_matches(
                self.is_quick_play_singleplayer,
                enabled,
                feature_flags::IS_QUICK_PLAY_SINGLEPLAYER,
            )
            && flag_matches(
                self.is_quick_play_multiplayer,
                enabled,
                feature_flags::IS_QUICK_PLAY_MULTIPLAYER,
            )
            && flag_matches(
                self.is_quick_play_realms,
                enabled,
                feature_flags::IS_QUICK_PLAY_REALMS,
            )
            && self
                .extra
                .iter()
                .all(|(name, expected)| enabled.is_enabled(name) == *expected)
    }
}

fn flag_matches(expected: Option<bool>, enabled: &FeatureSet, name: &str) -> bool {
    expected.is_none_or(|expected| enabled.is_enabled(name) == expected)
}

/// Host OS family as far as Mojang rules care.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Os {
    /// Windows.
    Windows,
    /// Linux.
    Linux,
    /// macOS. Mojang spells it `osx`.
    MacOs,
    /// Anything else; no known rule matches it.
    Other(String),
}

impl Os {
    /// The OS this process runs on.
    pub fn current() -> Self {
        Self::from_env(std::env::consts::OS)
    }

    fn from_env(value: &str) -> Self {
        match value {
            "windows" => Self::Windows,
            "linux" => Self::Linux,
            "macos" => Self::MacOs,
            other => Self::Other(other.to_owned()),
        }
    }

    /// Mojang spelling: `windows`, `linux`, `osx`.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Windows => "windows",
            Self::Linux => "linux",
            Self::MacOs => "osx",
            Self::Other(value) => value,
        }
    }

    /// Map a rule's `os.name` to an OS, accepting the `macos` spelling too.
    pub fn from_rule_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "windows" | "win32" => Some(Self::Windows),
            "linux" => Some(Self::Linux),
            "osx" | "macos" | "mac" => Some(Self::MacOs),
            _ => None,
        }
    }
}

/// CPU architecture as far as Mojang rules care.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Architecture {
    /// 32-bit x86.
    X86,
    /// 64-bit x86.
    X86_64,
    /// 64-bit ARM.
    Arm64,
    /// Anything else.
    Other(String),
}

impl Architecture {
    /// The architecture this process runs on.
    pub fn current() -> Self {
        Self::from_env(std::env::consts::ARCH)
    }

    fn from_env(value: &str) -> Self {
        match value.to_ascii_lowercase().as_str() {
            "x86" | "i386" | "i686" => Self::X86,
            "x86_64" | "amd64" | "x86-64" => Self::X86_64,
            "aarch64" | "arm64" => Self::Arm64,
            other => Self::Other(other.to_owned()),
        }
    }

    /// Mojang spelling: `x86`, `x86_64`, `arm64`.
    pub fn as_str(&self) -> &str {
        match self {
            Self::X86 => "x86",
            Self::X86_64 => "x86_64",
            Self::Arm64 => "arm64",
            Self::Other(value) => value,
        }
    }

    fn matches_rule(&self, rule: &str) -> bool {
        let rule = Self::from_env(rule);
        match (&rule, self) {
            (Self::Other(left), Self::Other(right)) => left.eq_ignore_ascii_case(right),
            _ => rule == *self,
        }
    }
}

/// Set of feature flags that are currently enabled.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FeatureSet {
    enabled: BTreeSet<String>,
}

impl FeatureSet {
    /// Empty set.
    pub fn new() -> Self {
        Self::default()
    }

    /// Add one flag, builder style.
    #[must_use]
    pub fn with(mut self, feature: impl Into<String>) -> Self {
        self.insert(feature);
        self
    }

    /// Enable a flag.
    pub fn insert(&mut self, feature: impl Into<String>) {
        self.enabled.insert(feature.into());
    }

    /// Disable a flag.
    pub fn remove(&mut self, feature: &str) {
        self.enabled.remove(feature);
    }

    /// Whether a flag is enabled. Missing flags are `false`, exactly like the real launcher.
    pub fn is_enabled(&self, feature: &str) -> bool {
        self.enabled.contains(feature)
    }

    /// Number of enabled flags.
    pub fn len(&self) -> usize {
        self.enabled.len()
    }

    /// Whether no flag is enabled.
    pub fn is_empty(&self) -> bool {
        self.enabled.is_empty()
    }
}

/// Everything a rule can look at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleContext {
    /// Host OS family.
    pub os: Os,
    /// Host OS version string, when known. Rules with an OS version regex never match without it.
    pub os_version: Option<String>,
    /// Host architecture.
    pub arch: Architecture,
    /// Enabled feature flags.
    pub features: FeatureSet,
}

impl Default for RuleContext {
    fn default() -> Self {
        Self::current()
    }
}

impl RuleContext {
    /// Context for the host this process runs on (no OS version, no features).
    pub fn current() -> Self {
        Self {
            os: Os::current(),
            os_version: None,
            arch: Architecture::current(),
            features: FeatureSet::new(),
        }
    }

    /// Context for a synthetic OS with the host architecture.
    pub fn for_os(os: Os) -> Self {
        Self {
            os,
            os_version: None,
            arch: Architecture::current(),
            features: FeatureSet::new(),
        }
    }

    /// Attach an OS version string.
    #[must_use]
    pub fn with_os_version(mut self, version: impl Into<String>) -> Self {
        self.os_version = Some(version.into());
        self
    }

    /// Replace the architecture.
    #[must_use]
    pub fn with_arch(mut self, arch: Architecture) -> Self {
        self.arch = arch;
        self
    }

    /// Enable one feature flag.
    #[must_use]
    pub fn with_feature(mut self, feature: impl Into<String>) -> Self {
        self.features.insert(feature);
        self
    }

    /// Replace the whole feature set.
    #[must_use]
    pub fn with_features(mut self, features: FeatureSet) -> Self {
        self.features = features;
        self
    }
}

/// Whether an entry with these rules is allowed in this context.
///
/// No rules means allowed. Otherwise the walk starts denied and the last matching rule wins.
pub fn evaluate_rules(rules: &[Rule], context: &RuleContext) -> bool {
    if rules.is_empty() {
        return true;
    }
    let mut allowed = false;
    for rule in rules {
        if rule.matches(context) {
            allowed = rule.action == RuleAction::Allow;
        }
    }
    allowed
}

fn compare_versions(left: &str, right: &str) -> Ordering {
    let left_parts = numeric_parts(left);
    let right_parts = numeric_parts(right);
    match left_parts.cmp(&right_parts) {
        Ordering::Equal => left.to_ascii_lowercase().cmp(&right.to_ascii_lowercase()),
        other => other,
    }
}

fn numeric_parts(value: &str) -> Vec<u64> {
    value
        .split(|character: char| !character.is_ascii_digit())
        .filter(|chunk| !chunk.is_empty())
        .filter_map(|chunk| chunk.parse::<u64>().ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn linux() -> RuleContext {
        RuleContext::for_os(Os::Linux)
            .with_arch(Architecture::X86_64)
            .with_os_version("6.8.0")
    }

    #[test]
    fn no_rules_allows_everything() {
        assert!(evaluate_rules(&[], &linux()));
    }

    #[test]
    fn last_matching_rule_wins() {
        let rules = vec![
            Rule {
                action: RuleAction::Allow,
                os: Some(OsRule {
                    name: Some("linux".to_owned()),
                    version: None,
                    arch: None,
                    version_range: None,
                }),
                features: None,
            },
            Rule {
                action: RuleAction::Disallow,
                os: Some(OsRule {
                    name: Some("linux".to_owned()),
                    version: None,
                    arch: None,
                    version_range: None,
                }),
                features: None,
            },
        ];
        assert!(!evaluate_rules(&rules, &linux()));
    }

    #[test]
    fn os_version_regex_and_range() {
        let rules = vec![Rule {
            action: RuleAction::Allow,
            os: Some(OsRule {
                name: None,
                version: Some("^6\\.".to_owned()),
                arch: None,
                version_range: None,
            }),
            features: None,
        }];
        assert!(evaluate_rules(&rules, &linux()));
        assert!(!evaluate_rules(&rules, &linux().with_os_version("5.15.0")));

        let range = VersionRange {
            min: Some("5.0".to_owned()),
            max: Some("7.0".to_owned()),
        };
        assert!(range.contains("6.8.0"));
        assert!(!range.contains("8.0.0"));
    }

    #[test]
    fn feature_flags_default_to_false() {
        let rules = vec![Rule {
            action: RuleAction::Allow,
            os: None,
            features: Some(RuleFeatures {
                is_demo_user: Some(true),
                ..RuleFeatures::default()
            }),
        }];
        assert!(!evaluate_rules(&rules, &linux()));
        assert!(evaluate_rules(
            &rules,
            &linux().with_feature(feature_flags::IS_DEMO_USER)
        ));
    }
}
