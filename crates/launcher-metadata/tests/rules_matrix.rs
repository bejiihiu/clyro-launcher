//! Exhaustive rule evaluation matrix: every OS, architecture and feature combination.

use launcher_metadata::mojang::rules::feature_flags;
use launcher_metadata::{
    Architecture, FeatureSet, Os, Rule, RuleAction, RuleContext, evaluate_rules,
};

fn rules(json: &str) -> Vec<Rule> {
    serde_json::from_str(json).unwrap()
}

fn context(os: Os, arch: Architecture) -> RuleContext {
    RuleContext::for_os(os).with_arch(arch)
}

fn all_os() -> [Os; 4] {
    [
        Os::Windows,
        Os::Linux,
        Os::MacOs,
        Os::Other("freebsd".to_owned()),
    ]
}

fn all_arch() -> [Architecture; 4] {
    [
        Architecture::X86,
        Architecture::X86_64,
        Architecture::Arm64,
        Architecture::Other("riscv64".to_owned()),
    ]
}

#[test]
fn every_os_combination_matches_only_its_own_rule() {
    for (rule_name, rule_os) in [
        ("windows", Os::Windows),
        ("linux", Os::Linux),
        ("osx", Os::MacOs),
    ] {
        let set = rules(&format!(
            r#"[{{"action":"allow","os":{{"name":"{rule_name}"}}}}]"#
        ));
        for host in all_os() {
            let ctx = context(host.clone(), Architecture::X86_64);
            assert_eq!(
                evaluate_rules(&set, &ctx),
                host == rule_os,
                "rule {rule_name} on {host:?}"
            );
        }
    }
}

#[test]
fn rules_accept_os_aliases_and_ignore_unknown_names() {
    let mac_alias = rules(r#"[{"action":"allow","os":{"name":"macos"}}]"#);
    assert!(evaluate_rules(
        &mac_alias,
        &context(Os::MacOs, Architecture::Arm64)
    ));

    let unknown = rules(r#"[{"action":"allow","os":{"name":"plan9"}}]"#);
    for host in all_os() {
        assert!(!evaluate_rules(
            &unknown,
            &context(host.clone(), Architecture::X86_64)
        ));
    }
}

#[test]
fn every_architecture_combination_matches_only_its_own_rule() {
    for (rule_name, rule_arch) in [
        ("x86", Architecture::X86),
        ("x86_64", Architecture::X86_64),
        ("arm64", Architecture::Arm64),
    ] {
        let set = rules(&format!(
            r#"[{{"action":"allow","os":{{"arch":"{rule_name}"}}}}]"#
        ));
        for host in all_arch() {
            let ctx = context(Os::Linux, host.clone());
            assert_eq!(
                evaluate_rules(&set, &ctx),
                host == rule_arch,
                "rule {rule_name} on {host:?}"
            );
        }
    }
}

#[test]
fn architecture_aliases_are_normalized() {
    let aarch64 = rules(r#"[{"action":"allow","os":{"arch":"aarch64"}}]"#);
    assert!(evaluate_rules(
        &aarch64,
        &context(Os::Linux, Architecture::Arm64)
    ));
    let amd64 = rules(r#"[{"action":"allow","os":{"arch":"amd64"}}]"#);
    assert!(evaluate_rules(
        &amd64,
        &context(Os::Windows, Architecture::X86_64)
    ));
}

#[test]
fn every_feature_combination_of_the_six_known_flags() {
    let names = [
        feature_flags::IS_DEMO_USER,
        feature_flags::HAS_CUSTOM_RESOLUTION,
        feature_flags::HAS_QUICK_PLAYS_SUPPORT,
        feature_flags::IS_QUICK_PLAY_SINGLEPLAYER,
        feature_flags::IS_QUICK_PLAY_MULTIPLAYER,
        feature_flags::IS_QUICK_PLAY_REALMS,
    ];

    let all_true = rules(
        r#"[{"action":"allow","features":{
            "is_demo_user":true,
            "has_custom_resolution":true,
            "has_quick_plays_support":true,
            "is_quick_play_singleplayer":true,
            "is_quick_play_multiplayer":true,
            "is_quick_play_realms":true
        }}]"#,
    );
    let all_false = rules(
        r#"[{"action":"allow","features":{
            "is_demo_user":false,
            "has_custom_resolution":false,
            "has_quick_plays_support":false,
            "is_quick_play_singleplayer":false,
            "is_quick_play_multiplayer":false,
            "is_quick_play_realms":false
        }}]"#,
    );

    for mask in 0u32..64 {
        let mut features = FeatureSet::new();
        for (index, name) in names.iter().enumerate() {
            if mask & (1 << index) != 0 {
                features.insert(*name);
            }
        }
        let ctx = context(Os::Linux, Architecture::X86_64).with_features(features);
        assert_eq!(evaluate_rules(&all_true, &ctx), mask == 63, "mask {mask}");
        assert_eq!(evaluate_rules(&all_false, &ctx), mask == 0, "mask {mask}");
    }
}

#[test]
fn individual_feature_rules_flip_with_their_flag() {
    let names = [
        feature_flags::IS_DEMO_USER,
        feature_flags::HAS_CUSTOM_RESOLUTION,
        feature_flags::HAS_QUICK_PLAYS_SUPPORT,
        feature_flags::IS_QUICK_PLAY_SINGLEPLAYER,
        feature_flags::IS_QUICK_PLAY_MULTIPLAYER,
        feature_flags::IS_QUICK_PLAY_REALMS,
    ];
    for name in names {
        let set = rules(&format!(
            r#"[{{"action":"allow","features":{{"{name}":true}}}}]"#
        ));
        let off = context(Os::Linux, Architecture::X86_64);
        let on = off.clone().with_feature(name);
        assert!(!evaluate_rules(&set, &off), "{name} off");
        assert!(evaluate_rules(&set, &on), "{name} on");
    }
}

#[test]
fn custom_feature_flags_are_honoured() {
    let set = rules(r#"[{"action":"allow","features":{"has_custom_thing":true}}]"#);
    let off = context(Os::Windows, Architecture::X86_64);
    let on = off.clone().with_feature("has_custom_thing");
    assert!(!evaluate_rules(&set, &off));
    assert!(evaluate_rules(&set, &on));
}

#[test]
fn last_matching_rule_wins() {
    let allow_then_deny_linux =
        rules(r#"[{"action":"allow"},{"action":"disallow","os":{"name":"linux"}}]"#);
    let deny_then_allow_linux =
        rules(r#"[{"action":"disallow"},{"action":"allow","os":{"name":"linux"}}]"#);

    for host in all_os() {
        let ctx = context(host.clone(), Architecture::X86_64);
        assert_eq!(
            evaluate_rules(&allow_then_deny_linux, &ctx),
            host != Os::Linux
        );
        assert_eq!(
            evaluate_rules(&deny_then_allow_linux, &ctx),
            host == Os::Linux
        );
    }
}

#[test]
fn no_rules_means_allowed_and_empty_deny_all_means_denied() {
    for host in all_os() {
        let ctx = context(host.clone(), Architecture::X86_64);
        assert!(evaluate_rules(&[], &ctx));
        assert!(!evaluate_rules(&rules(r#"[{"action":"disallow"}]"#), &ctx));
        assert!(evaluate_rules(&rules(r#"[{"action":"allow"}]"#), &ctx));
    }
}

#[test]
fn combined_os_version_arch_feature_rule_requires_all_parts() {
    let set = rules(
        r#"[{"action":"allow","os":{"name":"linux","version":"^6\\.","arch":"x86_64"},"features":{"has_custom_resolution":true}}]"#,
    );
    let full = context(Os::Linux, Architecture::X86_64)
        .with_os_version("6.8.0")
        .with_feature(feature_flags::HAS_CUSTOM_RESOLUTION);
    assert!(evaluate_rules(&set, &full));

    assert!(!evaluate_rules(
        &set,
        &full.clone().with_arch(Architecture::Arm64)
    ));
    assert!(!evaluate_rules(
        &set,
        &full.clone().with_os_version("5.15.0")
    ));
    let without_version =
        context(Os::Linux, Architecture::X86_64).with_feature(feature_flags::HAS_CUSTOM_RESOLUTION);
    assert!(!evaluate_rules(&set, &without_version));
}

#[test]
fn version_range_bounds_are_inclusive() {
    let set = rules(r#"[{"action":"allow","os":{"versionRange":{"min":"5.0","max":"7.0"}}}]"#);
    let base = context(Os::Linux, Architecture::X86_64);
    assert!(evaluate_rules(&set, &base.clone().with_os_version("5.0")));
    assert!(evaluate_rules(&set, &base.clone().with_os_version("6.8.0")));
    assert!(evaluate_rules(&set, &base.clone().with_os_version("7.0")));
    assert!(!evaluate_rules(&set, &base.clone().with_os_version("4.9")));
    assert!(!evaluate_rules(&set, &base.clone().with_os_version("7.1")));
    assert!(!evaluate_rules(&set, &base));
}

#[test]
fn invalid_regex_is_non_matching_not_a_panic() {
    let set = rules(r#"[{"action":"allow","os":{"version":"[unclosed"}}]"#);
    let ctx = context(Os::Windows, Architecture::X86_64).with_os_version("10.0");
    assert!(!evaluate_rules(&set, &ctx));
}

#[test]
fn legacy_rule_shapes_parse_and_evaluate() {
    let mac_only = rules(r#"[{"action":"allow","os":{"name":"osx"}}]"#);
    let not_mac = rules(r#"[{"action":"allow"},{"action":"disallow","os":{"name":"osx"}}]"#);
    let windows_only = rules(r#"[{"action":"allow","os":{"name":"windows"}}]"#);

    assert!(evaluate_rules(
        &mac_only,
        &context(Os::MacOs, Architecture::X86_64)
    ));
    assert!(!evaluate_rules(
        &mac_only,
        &context(Os::Windows, Architecture::X86_64)
    ));
    assert!(!evaluate_rules(
        &not_mac,
        &context(Os::MacOs, Architecture::X86_64)
    ));
    assert!(evaluate_rules(
        &not_mac,
        &context(Os::Linux, Architecture::X86_64)
    ));
    assert!(evaluate_rules(
        &windows_only,
        &context(Os::Windows, Architecture::X86)
    ));
}

#[test]
fn unknown_actions_are_rejected_by_the_parser() {
    assert!(serde_json::from_str::<Vec<Rule>>(r#"[{"action":"maybe"}]"#).is_err());
    assert_eq!(
        serde_json::from_str::<RuleAction>(r#""allow""#).unwrap(),
        RuleAction::Allow
    );
}
