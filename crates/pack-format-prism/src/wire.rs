//! Wire models for `mmc-pack.json` and `instance.cfg`.
//!
//! Both are small, stable documents. Unknown JSON fields and unknown INI keys are
//! kept (or at least tolerated) so an archive written by a newer Prism still imports
//! as long as its component list is understandable.

use std::collections::BTreeMap;

use pack_format_api::FormatError;
use serde::{Deserialize, Serialize};

/// One `mmc-pack.json` document.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MmcPack {
    /// Component file version, always `1` today.
    pub format_version: u32,
    /// Ordered component list.
    #[serde(default)]
    pub components: Vec<MmcComponent>,
}

/// One component pin.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MmcComponent {
    /// Component uid.
    pub uid: String,
    /// Exact version; some cache-only components have none.
    #[serde(default)]
    pub version: String,
    /// Prism marks the game component as important.
    #[serde(default)]
    pub important: bool,
    /// Dependency-only components are installed but not shown.
    #[serde(default)]
    pub dependency_only: bool,
    /// Disabled components are not applied.
    #[serde(default)]
    pub disabled: bool,
    /// Cached version Prism wrote for offline display.
    #[serde(default)]
    pub cached_version: Option<String>,
    /// Cached name Prism wrote for offline display.
    #[serde(default)]
    pub cached_name: Option<String>,
    /// Cached dependency list Prism wrote for offline display.
    #[serde(default)]
    pub cached_requires: Vec<MmcRequirement>,
}

/// One cached requirement from `cachedRequires`.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MmcRequirement {
    /// Required component uid.
    #[serde(default)]
    pub uid: String,
    /// Exact version the requirement asks for.
    #[serde(default)]
    pub equals: Option<String>,
    /// Version the requirement suggests.
    #[serde(default)]
    pub suggests: Option<String>,
}

/// `mmc-pack.json` as this crate writes it.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MmcPackOut {
    /// Component file version.
    pub format_version: u32,
    /// Ordered components.
    pub components: Vec<MmcComponentOut>,
}

/// One component this crate writes.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MmcComponentOut {
    /// Component uid.
    pub uid: String,
    /// Exact version.
    pub version: String,
    /// Prism only needs this on the game component.
    #[serde(default, skip_serializing_if = "is_false")]
    pub important: bool,
}

const fn is_false(value: &bool) -> bool {
    !*value
}

/// Parsed `instance.cfg`.
///
/// Prism's file is a flat `key=value` list with no sections. Values are kept as
/// text: the pack model understands none of them, and coercing them would only
/// invent meaning.
#[derive(Clone, Debug, Default)]
pub(crate) struct InstanceConfig {
    entries: BTreeMap<String, String>,
}

impl InstanceConfig {
    /// Parses an INI-style settings file.
    ///
    /// Blank lines and `#`/`;` comments are skipped, duplicate keys keep the last
    /// value (what Prism's settings layer does), and any other line shape is a typed
    /// error instead of being ignored.
    pub(crate) fn parse(text: &str) -> Result<Self, FormatError> {
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let mut entries = BTreeMap::new();
        for (index, raw) in text.lines().enumerate() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                return Err(FormatError::InvalidInput {
                    detail: format!(
                        "instance.cfg line {} is not `key=value`: `{line}`",
                        index + 1
                    ),
                });
            };
            let key = key.trim();
            if key.is_empty() {
                return Err(FormatError::InvalidInput {
                    detail: format!("instance.cfg line {} has an empty key", index + 1),
                });
            }
            entries.insert(key.to_owned(), value.trim().to_owned());
        }
        Ok(Self { entries })
    }

    /// Raw value of one key.
    pub(crate) fn get(&self, key: &str) -> Option<&str> {
        self.entries.get(key).map(String::as_str)
    }

    /// Every key/value pair.
    pub(crate) fn entries(&self) -> &BTreeMap<String, String> {
        &self.entries
    }

    /// Display name.
    pub(crate) fn name(&self) -> Option<&str> {
        self.non_empty(&["name"])
    }

    /// Icon key.
    pub(crate) fn icon_key(&self) -> Option<&str> {
        self.non_empty(&["iconKey", "IconKey"])
    }

    /// Free-form notes.
    pub(crate) fn notes(&self) -> Option<&str> {
        self.non_empty(&["notes", "Notes"])
    }

    /// Absolute Java path.
    pub(crate) fn java_path(&self) -> Option<&str> {
        self.non_empty(&["JavaPath", "javaPath"])
    }

    /// Instance type, normally `OneSix`.
    pub(crate) fn instance_type(&self) -> Option<&str> {
        self.non_empty(&["InstanceType", "instanceType"])
    }

    /// Maximum memory in MiB.
    pub(crate) fn max_mem_alloc_mb(&self) -> Option<u32> {
        self.number(&["MaxMemAlloc", "maxMemAlloc"])
    }

    /// Minimum memory in MiB.
    pub(crate) fn min_mem_alloc_mb(&self) -> Option<u32> {
        self.number(&["MinMemAlloc", "minMemAlloc"])
    }

    /// Whether the game window starts maximized.
    pub(crate) fn launch_maximized(&self) -> Option<bool> {
        self.boolean(&["LaunchMaximized", "launchMaximized"])
    }

    /// Whether per-instance memory limits override the global ones.
    pub(crate) fn override_memory(&self) -> Option<bool> {
        self.boolean(&["OverrideMemory", "overrideMemory"])
    }

    /// Whether the per-instance Java path overrides the global one.
    pub(crate) fn override_java_location(&self) -> Option<bool> {
        self.boolean(&["OverrideJavaLocation", "OverrideJava", "overrideJava"])
    }

    /// Whether per-instance JVM arguments override the global ones.
    pub(crate) fn override_java_args(&self) -> Option<bool> {
        self.boolean(&["OverrideJavaArgs", "overrideJavaArgs"])
    }

    fn non_empty(&self, keys: &[&str]) -> Option<&str> {
        keys.iter()
            .find_map(|key| self.get(key))
            .filter(|value| !value.is_empty())
    }

    fn number(&self, keys: &[&str]) -> Option<u32> {
        self.non_empty(keys)?.trim().parse().ok()
    }

    fn boolean(&self, keys: &[&str]) -> Option<bool> {
        match self.non_empty(keys)?.trim().to_ascii_lowercase().as_str() {
            "true" | "1" => Some(true),
            "false" | "0" => Some(false),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cfg_parses_keys_and_tolerates_unknown_ones() {
        let cfg = InstanceConfig::parse(
            "\u{feff}InstanceType=OneSix\r\nname=My Pack\r\nMaxMemAlloc=4096\r\nFuture.Key=a=b\r\n",
        )
        .expect("cfg");
        assert_eq!(cfg.instance_type(), Some("OneSix"));
        assert_eq!(cfg.name(), Some("My Pack"));
        assert_eq!(cfg.max_mem_alloc_mb(), Some(4096));
        assert_eq!(cfg.get("Future.Key"), Some("a=b"));
    }

    #[test]
    fn cfg_reads_prism_settings_and_tolerates_casing() {
        let cfg = InstanceConfig::parse(
            "InstanceType=OneSix\nname=Pack\njavaPath=/usr/bin/java\nOverrideMemory=true\nMinMemAlloc=512\nMaxMemAlloc=8192\nLaunchMaximized=1\nOverrideJavaArgs=false\nLaunchMaximized=0\n",
        )
        .expect("cfg");
        assert_eq!(cfg.java_path(), Some("/usr/bin/java"));
        assert_eq!(cfg.override_memory(), Some(true));
        assert_eq!(cfg.override_java_args(), Some(false));
        assert_eq!(cfg.min_mem_alloc_mb(), Some(512));
        assert_eq!(cfg.max_mem_alloc_mb(), Some(8192));
        assert_eq!(cfg.launch_maximized(), Some(false));
    }

    #[test]
    fn cfg_skips_comments_and_blank_lines() {
        let cfg = InstanceConfig::parse("# comment\n\n; other\nname=Pack\r\n").expect("cfg");
        assert_eq!(cfg.entries().len(), 1);
        assert_eq!(cfg.name(), Some("Pack"));
    }

    #[test]
    fn malformed_cfg_is_a_typed_error() {
        let error = InstanceConfig::parse("name=ok\nthis is not a setting\n").expect_err("line");
        assert_eq!(error.code(), "invalid_input");
        assert!(error.to_string().contains("line 2"));

        let error = InstanceConfig::parse("=value\n").expect_err("key");
        assert_eq!(error.code(), "invalid_input");
    }

    #[test]
    fn mmc_pack_wire_fields_parse_and_unknowns_survive() {
        let pack: MmcPack = serde_json::from_str(
            r#"{
                "formatVersion": 1,
                "components": [
                    {
                        "uid": "net.minecraft",
                        "version": "1.20.1",
                        "important": true,
                        "cachedName": "Minecraft",
                        "cachedRequires": [{"uid": "net.minecraftforge", "equals": "47.2.0"}],
                        "futureField": 7
                    }
                ]
            }"#,
        )
        .expect("mmc pack");
        assert_eq!(pack.format_version, 1);
        assert_eq!(pack.components[0].cached_name.as_deref(), Some("Minecraft"));
        assert_eq!(
            pack.components[0].cached_requires[0].uid,
            "net.minecraftforge"
        );
        assert_eq!(
            pack.components[0].cached_requires[0].equals.as_deref(),
            Some("47.2.0")
        );
    }
}
