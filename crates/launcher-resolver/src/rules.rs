//! Platform and feature rule evaluation.
//!
//! Mojang's rule semantics live in [`launcher_metadata::evaluate_rules`]; this module wraps them
//! in the resolver's own [`ResolveContext`] so a resolve never reads the host OS implicitly. The
//! installer, launcher and tests can all ask "what does this look like for Windows/ARM64 with
//! demo mode on?" without touching the machine.
//!
//! Rules are last-match-wins: an entry with no rules is allowed, otherwise the walk starts
//! denied and every matching rule overwrites the verdict. That is what lets metadata say "allow
//! everything, then deny macOS" in two rules.

use launcher_metadata::{Architecture, FeatureSet, Os, Rule, RuleContext, evaluate_rules};

/// Everything a rule can look at during resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolveContext {
    /// Target OS family.
    pub os: Os,
    /// OS version string, when the caller knows it. Rules with a version regex or range need it.
    pub os_version: Option<String>,
    /// Target CPU architecture.
    pub arch: Architecture,
    /// Enabled feature flags (demo mode, custom resolution, quick play).
    pub features: FeatureSet,
}

impl Default for ResolveContext {
    fn default() -> Self {
        Self::current()
    }
}

impl ResolveContext {
    /// Context for the host this process runs on, with no OS version and no features.
    pub fn current() -> Self {
        Self {
            os: Os::current(),
            os_version: None,
            arch: Architecture::current(),
            features: FeatureSet::new(),
        }
    }

    /// Context for an explicit OS/arch pair.
    pub fn new(os: Os, arch: Architecture) -> Self {
        Self {
            os,
            os_version: None,
            arch,
            features: FeatureSet::new(),
        }
    }

    /// Attach an OS version string.
    #[must_use]
    pub fn with_os_version(mut self, version: impl Into<String>) -> Self {
        self.os_version = Some(version.into());
        self
    }

    /// Enable one feature flag.
    #[must_use]
    pub fn with_feature(mut self, feature: impl Into<String>) -> Self {
        self.features.insert(feature);
        self
    }

    /// Replace the feature set.
    #[must_use]
    pub fn with_features(mut self, features: FeatureSet) -> Self {
        self.features = features;
        self
    }

    /// Whether an entry carrying `rules` applies in this context.
    pub fn allows(&self, rules: &[Rule]) -> bool {
        evaluate_rules(rules, &self.as_rule_context())
    }

    /// Borrow the underlying metadata context.
    pub fn as_rule_context(&self) -> RuleContext {
        RuleContext {
            os: self.os.clone(),
            os_version: self.os_version.clone(),
            arch: self.arch.clone(),
            features: self.features.clone(),
        }
    }

    /// Mojang spelling of the target OS (`windows`, `linux`, `osx`).
    pub fn os_name(&self) -> &str {
        self.os.as_str()
    }

    /// Mojang spelling of the target architecture (`x86`, `x86_64`, `arm64`).
    pub fn arch_name(&self) -> &str {
        self.arch.as_str()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use launcher_metadata::mojang::rules::{OsRule, feature_flags};
    use launcher_metadata::{RuleAction, RuleFeatures};

    fn rule(action: RuleAction, os: Option<&str>, arch: Option<&str>) -> Rule {
        Rule {
            action,
            os: if os.is_some() || arch.is_some() {
                Some(OsRule {
                    name: os.map(str::to_owned),
                    version: None,
                    arch: arch.map(str::to_owned),
                    version_range: None,
                })
            } else {
                None
            },
            features: None,
        }
    }

    fn context(os: Os, arch: Architecture) -> ResolveContext {
        ResolveContext::new(os, arch)
    }

    #[test]
    fn no_rules_means_allowed_everywhere() {
        for os in [Os::Windows, Os::Linux, Os::MacOs] {
            for arch in [Architecture::X86, Architecture::X86_64, Architecture::Arm64] {
                assert!(context(os.clone(), arch).allows(&[]));
            }
        }
    }

    #[test]
    fn os_matrix() {
        let windows_only = vec![rule(RuleAction::Allow, Some("windows"), None)];
        assert!(context(Os::Windows, Architecture::X86_64).allows(&windows_only));
        assert!(!context(Os::Linux, Architecture::X86_64).allows(&windows_only));
        assert!(!context(Os::MacOs, Architecture::Arm64).allows(&windows_only));

        // `osx` is the Mojang spelling; `macos` is accepted as an alias.
        let mac_only = vec![rule(RuleAction::Allow, Some("osx"), None)];
        assert!(context(Os::MacOs, Architecture::Arm64).allows(&mac_only));
        assert!(!context(Os::Windows, Architecture::X86_64).allows(&mac_only));
        assert!(context(Os::MacOs, Architecture::Arm64).allows(&[rule(
            RuleAction::Allow,
            Some("macos"),
            None
        )]));
        assert!(
            !context(Os::Other("freebsd".to_owned()), Architecture::X86_64).allows(&windows_only)
        );
    }

    #[test]
    fn arch_matrix() {
        let x64 = vec![rule(RuleAction::Allow, None, Some("x86_64"))];
        for os in [Os::Windows, Os::Linux, Os::MacOs] {
            assert!(context(os.clone(), Architecture::X86_64).allows(&x64));
            assert!(!context(os, Architecture::Arm64).allows(&x64));
        }
        // arm64 metadata only applies to arm64.
        let arm = vec![rule(RuleAction::Allow, None, Some("arm64"))];
        assert!(context(Os::MacOs, Architecture::Arm64).allows(&arm));
        assert!(!context(Os::MacOs, Architecture::X86_64).allows(&arm));
    }

    #[test]
    fn last_match_wins_and_deny_is_terminal() {
        let allow_then_deny = vec![
            rule(RuleAction::Allow, Some("linux"), None),
            rule(RuleAction::Disallow, Some("linux"), None),
        ];
        assert!(!context(Os::Linux, Architecture::X86_64).allows(&allow_then_deny));

        let deny_then_allow = vec![
            rule(RuleAction::Disallow, Some("linux"), None),
            rule(RuleAction::Allow, Some("linux"), None),
        ];
        assert!(context(Os::Linux, Architecture::X86_64).allows(&deny_then_allow));
    }

    #[test]
    fn feature_flags_and_os_combine() {
        let demo_on_windows = vec![Rule {
            action: RuleAction::Allow,
            os: Some(OsRule {
                name: Some("windows".to_owned()),
                version: None,
                arch: None,
                version_range: None,
            }),
            features: Some(RuleFeatures {
                is_demo_user: Some(true),
                ..RuleFeatures::default()
            }),
        }];
        let windows = context(Os::Windows, Architecture::X86_64);
        assert!(!windows.allows(&demo_on_windows));
        assert!(
            windows
                .clone()
                .with_feature(feature_flags::IS_DEMO_USER)
                .allows(&demo_on_windows)
        );
        assert!(
            !context(Os::Linux, Architecture::X86_64)
                .with_feature(feature_flags::IS_DEMO_USER)
                .allows(&demo_on_windows)
        );
    }

    #[test]
    fn os_version_regex_needs_a_version() {
        let rule = Rule {
            action: RuleAction::Allow,
            os: Some(OsRule {
                name: Some("windows".to_owned()),
                version: Some("^10\\.".to_owned()),
                arch: None,
                version_range: None,
            }),
            features: None,
        };
        let base = context(Os::Windows, Architecture::X86_64);
        assert!(!base.allows(std::slice::from_ref(&rule)));
        assert!(base.with_os_version("10.0.19045").allows(&[rule]));
    }

    #[test]
    fn unknown_feature_flags_default_to_false() {
        let rule = Rule {
            action: RuleAction::Allow,
            os: None,
            features: Some(RuleFeatures {
                is_quick_play_multiplayer: Some(true),
                ..RuleFeatures::default()
            }),
        };
        assert!(!context(Os::Linux, Architecture::X86_64).allows(std::slice::from_ref(&rule)));
        assert!(
            context(Os::Linux, Architecture::X86_64)
                .with_feature(feature_flags::IS_QUICK_PLAY_MULTIPLAYER)
                .allows(&[rule])
        );
    }

    #[test]
    fn context_spellings_match_mojang() {
        assert_eq!(
            context(Os::Windows, Architecture::X86_64).os_name(),
            "windows"
        );
        assert_eq!(context(Os::MacOs, Architecture::X86_64).os_name(), "osx");
        assert_eq!(
            context(Os::Windows, Architecture::X86_64).arch_name(),
            "x86_64"
        );
        assert_eq!(
            context(Os::Windows, Architecture::Arm64).arch_name(),
            "arm64"
        );
    }
}
