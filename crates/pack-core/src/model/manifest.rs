//! The `pack.toml` side of the format: a human editable declaration of intent.

use semver::Version;
use serde::{Deserialize, Serialize};

use crate::model::channel::ReleaseChannel;
use crate::model::dependency::Dependency;
use crate::model::ids::PackId;
use crate::model::runtime::{GameRef, JavaRequirement, LoaderRef};

/// Documentation links. All optional; empty values are omitted from the file.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Links {
    /// Project website.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub homepage: Option<String>,
    /// Source repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Issue tracker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issues: Option<String>,
}

impl Links {
    /// True when no link was set.
    pub fn is_empty(&self) -> bool {
        self.homepage.is_none() && self.source.is_none() && self.issues.is_none()
    }
}

/// How the pack may be distributed and forked.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Distribution {
    /// Channel a fresh checkout is expected to follow.
    pub default_channel: ReleaseChannel,
    /// Whether the license and the author allow forks.
    pub allow_fork: bool,
}

impl Default for Distribution {
    fn default() -> Self {
        Self {
            default_channel: ReleaseChannel::Stable,
            allow_fork: false,
        }
    }
}

/// Where overrides live inside the pack repository.
///
/// `common` applies everywhere, `client` and `server` are layered on top for the
/// matching environment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OverrideLayout {
    /// Shared overrides.
    pub common: String,
    /// Client-only overrides.
    pub client: String,
    /// Server-only overrides.
    pub server: String,
}

impl Default for OverrideLayout {
    fn default() -> Self {
        Self {
            common: "overrides/common".to_owned(),
            client: "overrides/client".to_owned(),
            server: "overrides/server".to_owned(),
        }
    }
}

impl OverrideLayout {
    /// All configured roots, in apply order.
    pub fn roots(&self) -> [(&'static str, &str); 3] {
        [
            ("common", self.common.as_str()),
            ("client", self.client.as_str()),
            ("server", self.server.as_str()),
        ]
    }
}

/// The parsed `pack.toml`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackManifest {
    /// Schema version this document was written against.
    pub schema_version: u32,
    /// Stable pack id, reverse-DNS style.
    pub id: PackId,
    /// Display name.
    pub name: String,
    /// Pack version, independent from the Minecraft version.
    pub version: Version,
    /// One line summary for lists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Long description, Markdown allowed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// People credited for the pack.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub authors: Vec<String>,
    /// SPDX license expression when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    /// Documentation links.
    #[serde(default, skip_serializing_if = "Links::is_empty")]
    pub links: Links,
    /// Target game.
    pub game: GameRef,
    /// Loader, absent for vanilla.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loader: Option<LoaderRef>,
    /// Java requirement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub java: Option<JavaRequirement>,
    /// Distribution policy.
    #[serde(default)]
    pub distribution: Distribution,
    /// Capabilities the document depends on. Anything this build does not know is
    /// a hard error instead of a silent partial install.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<String>,
    /// Declared content and runtime dependencies.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dependencies: Vec<Dependency>,
    /// Override directory layout.
    #[serde(default)]
    pub overrides: OverrideLayout,
    /// Repository-relative icon path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// Repository-relative screenshot paths.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub screenshots: Vec<String>,
}

impl PackManifest {
    /// True when the pack targets unmodded Minecraft.
    pub fn is_vanilla(&self) -> bool {
        self.loader.as_ref().is_none_or(|loader| {
            matches!(
                loader.loader_type,
                crate::model::runtime::LoaderType::Vanilla
            )
        })
    }

    /// Required dependencies only.
    pub fn required_dependencies(&self) -> impl Iterator<Item = &Dependency> {
        self.dependencies.iter().filter(|dep| dep.is_required())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::runtime::LoaderType;

    fn minimal() -> PackManifest {
        PackManifest {
            schema_version: 1,
            id: "com.example.pack".parse().expect("id"),
            name: "Example".to_owned(),
            version: Version::new(1, 0, 0),
            summary: None,
            description: None,
            authors: Vec::new(),
            license: None,
            links: Links::default(),
            game: GameRef::minecraft("1.21.1"),
            loader: None,
            java: None,
            distribution: Distribution::default(),
            requires: Vec::new(),
            dependencies: Vec::new(),
            overrides: OverrideLayout::default(),
            icon: None,
            screenshots: Vec::new(),
        }
    }

    #[test]
    fn vanilla_is_the_absence_of_a_loader() {
        let mut manifest = minimal();
        assert!(manifest.is_vanilla());
        manifest.loader = Some(LoaderRef::new(LoaderType::Fabric, "0.16.9"));
        assert!(!manifest.is_vanilla());
    }

    #[test]
    fn default_override_layout_is_the_documented_one() {
        let layout = OverrideLayout::default();
        assert_eq!(layout.common, "overrides/common");
        assert_eq!(layout.client, "overrides/client");
        assert_eq!(layout.server, "overrides/server");
    }

    #[test]
    fn distribution_defaults_to_stable_and_no_fork() {
        let distribution = Distribution::default();
        assert_eq!(distribution.default_channel, ReleaseChannel::Stable);
        assert!(!distribution.allow_fork);
    }
}
