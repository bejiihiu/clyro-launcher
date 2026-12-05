//! Maven coordinates, repository layout and native classifier conventions.
//!
//! Minecraft uses Maven's coordinate shape with two twists:
//!
//! - the fourth colon part is a **classifier**, not packaging (`lwjgl:3.3.3:natives-windows`);
//! - the extension follows an `@` (`...@zip`), and defaults to `jar`.
//!
//! Version strings are opaque. `1.0` and `1.0.0` are different versions here because they name
//! different repository directories; nothing is normalized or parsed as semver. Validation and
//! the `group/as/dirs/...` layout come from `rv-maven-types`, which is the maintained Maven
//! vocabulary crate; the Mojang syntax itself is parsed locally because `Coord::parse` treats
//! the fourth part as packaging and normalizes the version.

use std::fmt;
use std::str::FromStr;

use launcher_metadata::{Architecture, Os};
use rv_maven_types::{CoordinateField, layout, validate_coordinate_component};
use url::Url;

use crate::error::{ResolverError, Result};

/// Default artifact extension.
pub const DEFAULT_EXTENSION: &str = "jar";

/// A fully-qualified Minecraft/Maven artifact coordinate.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MavenCoordinate {
    /// Maven group id (`org.ow2.asm`).
    pub group: String,
    /// Maven artifact id (`asm`).
    pub artifact: String,
    /// Version exactly as published.
    pub version: String,
    /// Optional classifier (`natives-windows`, `universal`).
    pub classifier: Option<String>,
    /// File extension without the dot (`jar`, `zip`).
    pub extension: String,
}

/// The identity of one classpath slot: group, artifact, classifier and extension.
///
/// Version is deliberately absent. Two entries with the same key are the same logical artifact
/// in different versions, and resolution must pick one of them.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ArtifactKey {
    /// Maven group id.
    pub group: String,
    /// Maven artifact id.
    pub artifact: String,
    /// Optional classifier.
    pub classifier: Option<String>,
    /// File extension.
    pub extension: String,
}

impl MavenCoordinate {
    /// Build and validate a coordinate from its parts.
    pub fn new(
        group: impl Into<String>,
        artifact: impl Into<String>,
        version: impl Into<String>,
        classifier: Option<&str>,
        extension: &str,
    ) -> Result<Self> {
        let coordinate = Self {
            group: group.into(),
            artifact: artifact.into(),
            version: version.into(),
            classifier: classifier.map(str::to_owned),
            extension: extension.to_owned(),
        };
        coordinate
            .validate()
            .map_err(|reason| ResolverError::Coordinate {
                value: coordinate.to_string(),
                reason,
            })?;
        Ok(coordinate)
    }

    /// Parse `group:artifact:version[:classifier][@extension]`.
    ///
    /// The whole value is trimmed; no part may contain whitespace, a path separator, a colon,
    /// `..` or a character that would change the meaning of a repository URL.
    pub fn parse(value: &str) -> Result<Self> {
        if value.chars().any(char::is_control) {
            return Err(invalid(value, "coordinate contains a control character"));
        }
        let value = value.trim();
        if value.is_empty() {
            return Err(invalid(value, "coordinate is empty"));
        }
        let (coordinate_part, extension) = match value.split_once('@') {
            Some((coordinate, extension)) => {
                if extension.is_empty() {
                    return Err(invalid(value, "extension after `@` is empty"));
                }
                (coordinate, extension)
            }
            None => (value, DEFAULT_EXTENSION),
        };

        let mut parts = coordinate_part.split(':');
        let group = parts.next().unwrap_or_default();
        let artifact = parts.next().unwrap_or_default();
        let version = parts.next().unwrap_or_default();
        let classifier = parts.next();
        if parts.next().is_some() {
            return Err(invalid(
                value,
                "expected at most four colon-separated parts",
            ));
        }
        if classifier == Some("") {
            return Err(invalid(value, "classifier is empty"));
        }

        let coordinate = Self {
            group: group.to_owned(),
            artifact: artifact.to_owned(),
            version: version.to_owned(),
            classifier: classifier.map(str::to_owned),
            extension: extension.to_owned(),
        };
        coordinate
            .validate()
            .map_err(|reason| invalid(value, reason))?;
        Ok(coordinate)
    }

    /// Validate every component against Maven's character rules.
    pub fn validate(&self) -> std::result::Result<(), String> {
        for (field, value) in [
            (CoordinateField::Group, self.group.as_str()),
            (CoordinateField::Artifact, self.artifact.as_str()),
            (CoordinateField::Version, self.version.as_str()),
            (CoordinateField::Extension, self.extension.as_str()),
        ] {
            validate_coordinate_component(field, value).map_err(|error| error.to_string())?;
        }
        if let Some(classifier) = &self.classifier {
            validate_coordinate_component(CoordinateField::Classifier, classifier)
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    /// Repository-relative path, always `/`-separated.
    pub fn path(&self) -> String {
        layout::artifact_path_from_parts(
            &self.group,
            &self.artifact,
            &self.version,
            &self.version,
            &self.extension,
            self.classifier.as_deref(),
        )
    }

    /// File name without directories.
    pub fn file_name(&self) -> String {
        self.path()
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .to_owned()
    }

    /// Absolute URL under a Maven repository base.
    pub fn url(&self, base: &Url) -> Result<Url> {
        join_maven(base, &self.path())
    }

    /// A copy with a validated classifier, keeping group, artifact, version and extension.
    pub fn with_classifier(&self, classifier: impl Into<String>) -> Result<Self> {
        let coordinate = Self {
            classifier: Some(classifier.into()),
            ..self.clone()
        };
        coordinate
            .validate()
            .map_err(|reason| invalid(&coordinate.to_string(), reason))?;
        Ok(coordinate)
    }

    /// The classpath-slot identity of this coordinate.
    pub fn key(&self) -> ArtifactKey {
        ArtifactKey {
            group: self.group.clone(),
            artifact: self.artifact.clone(),
            classifier: self.classifier.clone(),
            extension: self.extension.clone(),
        }
    }

    /// `group:artifact`, useful for exclusion matching and logs.
    pub fn group_artifact(&self) -> String {
        format!("{}:{}", self.group, self.artifact)
    }

    /// Whether the classifier marks a native jar.
    pub fn is_native(&self) -> bool {
        self.classifier
            .as_deref()
            .is_some_and(natives::is_native_classifier)
    }
}

impl fmt::Display for MavenCoordinate {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{}:{}:{}",
            self.group, self.artifact, self.version
        )?;
        if let Some(classifier) = &self.classifier {
            write!(formatter, ":{classifier}")?;
        }
        if self.extension != DEFAULT_EXTENSION {
            write!(formatter, "@{}", self.extension)?;
        }
        Ok(())
    }
}

impl FromStr for MavenCoordinate {
    type Err = ResolverError;

    fn from_str(value: &str) -> Result<Self> {
        Self::parse(value)
    }
}

/// Parse an absolute http(s) URL with a typed error.
pub fn validate_http_url(value: &str) -> Result<Url> {
    let url = Url::parse(value).map_err(|source| ResolverError::InvalidUrl {
        value: value.to_owned(),
        source,
    })?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(ResolverError::UnsupportedUrl {
            value: value.to_owned(),
            reason: "only http and https URLs are accepted",
        });
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(ResolverError::UnsupportedUrl {
            value: value.to_owned(),
            reason: "URLs with embedded credentials are refused",
        });
    }
    Ok(url)
}

/// Join a repository-relative path onto a Maven base URL.
///
/// The base must be absolute http(s); a missing trailing slash is added before joining so
/// `https://maven.example/repo` and `https://maven.example/repo/` behave the same.
pub fn join_maven(base: &Url, relative: &str) -> Result<Url> {
    if !matches!(base.scheme(), "http" | "https") {
        return Err(ResolverError::UnsupportedUrl {
            value: base.as_str().to_owned(),
            reason: "only http and https repository URLs are accepted",
        });
    }
    if !base.username().is_empty() || base.password().is_some() {
        return Err(ResolverError::UnsupportedUrl {
            value: base.as_str().to_owned(),
            reason: "repository URLs with embedded credentials are refused",
        });
    }
    let mut base = base.clone();
    if !base.path().ends_with('/') {
        base.set_path(&format!("{}/", base.path()));
    }
    base.join(relative)
        .map_err(|source| ResolverError::InvalidUrl {
            value: format!("{base}{relative}"),
            source,
        })
}

fn invalid(value: &str, reason: impl Into<String>) -> ResolverError {
    ResolverError::Coordinate {
        value: value.to_owned(),
        reason: reason.into(),
    }
}

/// Native classifier conventions across Minecraft eras.
pub mod natives {
    use super::{Architecture, Os};

    /// Legacy 32-bit Windows classifier.
    pub const WINDOWS_32: &str = "natives-windows-32";
    /// Legacy 64-bit Windows classifier.
    pub const WINDOWS_64: &str = "natives-windows-64";
    /// Generic Windows classifier.
    pub const WINDOWS: &str = "natives-windows";
    /// Modern 64-bit Windows classifier.
    pub const WINDOWS_X86_64: &str = "natives-windows-x86_64";
    /// Modern ARM64 Windows classifier.
    pub const WINDOWS_ARM64: &str = "natives-windows-arm64";
    /// Legacy macOS classifier.
    pub const OSX: &str = "natives-osx";
    /// Modern macOS classifier.
    pub const MACOS: &str = "natives-macos";
    /// Modern ARM64 macOS classifier.
    pub const MACOS_ARM64: &str = "natives-macos-arm64";

    /// Whether a classifier names a native jar rather than a classpath jar.
    pub fn is_native_classifier(classifier: &str) -> bool {
        classifier.starts_with("natives-") || classifier.starts_with("native-")
    }

    /// Legacy `${arch}` substitution value: `32` or `64`.
    pub fn legacy_arch_suffix(arch: &Architecture) -> &'static str {
        match arch {
            Architecture::X86 => "32",
            Architecture::X86_64 | Architecture::Arm64 | Architecture::Other(_) => "64",
        }
    }

    /// Replace a legacy `${arch}` placeholder.
    pub fn expand_arch(value: &str, arch: &Architecture) -> String {
        value.replace("${arch}", legacy_arch_suffix(arch))
    }

    /// The classifier a `natives` map names for this OS, if any.
    ///
    /// macOS accepts both the old `osx` spelling and the newer `macos` one.
    pub fn mapping_for<'a>(
        natives: &'a std::collections::BTreeMap<String, String>,
        os: &Os,
    ) -> Option<&'a str> {
        natives
            .get(os.as_str())
            .or_else(|| match os {
                Os::MacOs => natives.get("macos"),
                _ => None,
            })
            .map(String::as_str)
    }

    /// Classifier candidates in preference order for one mapped native value.
    ///
    /// The mapped value is always first, exactly as metadata spells it (after `${arch}`). Only
    /// when it is a generic `natives-<os>` do the legacy `-32`/`-64` and modern `-x86_64`/
    /// `-arm64` names follow. That keeps 1.8.9 metadata on its generic classifier while still
    /// supporting old launcher files that only publish an architecture-specific jar.
    pub fn candidates(mapped: &str, arch: &Architecture) -> Vec<String> {
        let mut values = vec![expand_arch(mapped, arch)];
        let Some(base) = native_base(mapped) else {
            return values;
        };
        let extras: &[&str] = match (base, arch) {
            ("windows", Architecture::X86_64) => &[WINDOWS_64, WINDOWS_X86_64],
            ("windows", Architecture::X86) => &[WINDOWS_32, "natives-windows-x86"],
            ("windows", Architecture::Arm64) => &[WINDOWS_ARM64],
            ("linux", Architecture::X86_64) => &["natives-linux-64", "natives-linux-x86_64"],
            ("linux", Architecture::X86) => &["natives-linux-32", "natives-linux-x86"],
            ("linux", Architecture::Arm64) => &["natives-linux-arm64", "natives-linux-aarch64"],
            ("macos", Architecture::X86_64) => &[MACOS, "natives-macos-x86_64", OSX],
            ("macos", Architecture::Arm64) => &[MACOS_ARM64, MACOS],
            _ => &[],
        };
        for extra in extras {
            let extra = (*extra).to_owned();
            if !values.contains(&extra) {
                values.push(extra);
            }
        }
        values
    }

    /// The conventional legacy classifier for an OS/arch pair, when one exists.
    pub fn legacy_classifier(os: &Os, arch: &Architecture) -> Option<&'static str> {
        match (os, arch) {
            (Os::Windows, Architecture::X86_64) => Some(WINDOWS_64),
            (Os::Windows, Architecture::X86) => Some(WINDOWS_32),
            (Os::MacOs, _) => Some(OSX),
            _ => None,
        }
    }

    fn native_base(value: &str) -> Option<&'static str> {
        let value = value
            .strip_prefix("natives-")
            .or_else(|| value.strip_prefix("native-"))?;
        if value.starts_with("windows") {
            Some("windows")
        } else if value.starts_with("linux") {
            Some("linux")
        } else if value.starts_with("osx") || value.starts_with("macos") {
            Some("macos")
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn parses_every_mojang_shape() {
        let plain = MavenCoordinate::parse("org.ow2.asm:asm:9.10.1").unwrap();
        assert_eq!(plain.classifier, None);
        assert_eq!(plain.extension, "jar");
        assert_eq!(plain.path(), "org/ow2/asm/asm/9.10.1/asm-9.10.1.jar");

        let classified = MavenCoordinate::parse("org.lwjgl:lwjgl:3.3.1:natives-windows").unwrap();
        assert_eq!(classified.classifier.as_deref(), Some("natives-windows"));
        assert_eq!(
            classified.path(),
            "org/lwjgl/lwjgl/3.3.1/lwjgl-3.3.1-natives-windows.jar"
        );

        let zipped = MavenCoordinate::parse("net.minecraftforge:forge:1.20.1-47.4.10@zip").unwrap();
        assert_eq!(zipped.extension, "zip");
        assert_eq!(
            zipped.path(),
            "net/minecraftforge/forge/1.20.1-47.4.10/forge-1.20.1-47.4.10.zip"
        );

        let both = MavenCoordinate::parse("net.minecraftforge:forge:1.20.1-47.4.10:universal@jar")
            .unwrap();
        assert_eq!(both.classifier.as_deref(), Some("universal"));
        assert_eq!(
            both.to_string(),
            "net.minecraftforge:forge:1.20.1-47.4.10:universal"
        );
    }

    #[test]
    fn raw_versions_are_never_normalized() {
        let short = MavenCoordinate::parse("g:a:1.0").unwrap();
        let long = MavenCoordinate::parse("g:a:1.0.0").unwrap();
        assert_ne!(short.path(), long.path());
        assert!(short.path().contains("/1.0/a-1.0.jar"));
        assert!(long.path().contains("/1.0.0/a-1.0.0.jar"));
    }

    #[test]
    fn rejects_hostile_coordinates() {
        for bad in [
            "",
            "g:a",
            "g:a:",
            "g:a:1:",
            "g:a:1::x",
            "g:a:1:jar:x",
            "g:a:1:",
            "g:a:1@",
            "g:a:1@@zip",
            "g/a:a:1",
            "g:a:../1",
            "g:a:1\n",
            "g:a:1:bad classifier",
            "g..h:a:1",
        ] {
            assert!(MavenCoordinate::parse(bad).is_err(), "{bad:?} must fail");
        }
        assert!(MavenCoordinate::parse("g:a:1.0+build.5").is_ok());
        assert!(MavenCoordinate::parse("io.netty:netty-tcnative:2.0.1:linux-x86_64").is_ok());
    }

    #[test]
    fn url_join_handles_missing_and_present_slash() {
        let coordinate = MavenCoordinate::parse("org.ow2.asm:asm:9.10.1").unwrap();
        for base in [
            "https://maven.fabricmc.net/",
            "https://maven.fabricmc.net",
            "https://maven.fabricmc.net/repository/release",
        ] {
            let url = coordinate.url(&Url::parse(base).unwrap()).unwrap();
            assert!(
                url.as_str()
                    .ends_with("/org/ow2/asm/asm/9.10.1/asm-9.10.1.jar"),
                "{url}"
            );
        }
        assert!(join_maven(&Url::parse("ftp://x/").unwrap(), "a.jar").is_err());
        assert!(join_maven(&Url::parse("https://u:p@x/").unwrap(), "a.jar").is_err());
    }

    #[test]
    fn key_ignores_version_but_keeps_classifier() {
        let one = MavenCoordinate::parse("g:a:1").unwrap();
        let two = MavenCoordinate::parse("g:a:2").unwrap();
        let native = MavenCoordinate::parse("g:a:1:natives-windows").unwrap();
        assert_eq!(one.key(), two.key());
        assert_ne!(one.key(), native.key());
    }

    #[test]
    fn native_conventions() {
        assert!(natives::is_native_classifier("natives-windows"));
        assert!(natives::is_native_classifier("natives-windows-64"));
        assert!(natives::is_native_classifier("natives-macos-arm64"));
        assert!(!natives::is_native_classifier("universal"));

        assert_eq!(
            natives::expand_arch("natives-windows-${arch}", &Architecture::X86_64),
            "natives-windows-64"
        );
        assert_eq!(
            natives::expand_arch("natives-windows-${arch}", &Architecture::X86),
            "natives-windows-32"
        );

        let candidates = natives::candidates("natives-windows", &Architecture::X86_64);
        assert_eq!(
            candidates.first().map(String::as_str),
            Some("natives-windows")
        );
        assert!(candidates.contains(&natives::WINDOWS_64.to_owned()));
        assert!(candidates.contains(&natives::WINDOWS_X86_64.to_owned()));

        assert_eq!(
            natives::legacy_classifier(&Os::Windows, &Architecture::X86_64),
            Some(natives::WINDOWS_64)
        );
    }

    #[test]
    fn native_mapping_accepts_both_macos_spellings() {
        let mut map = BTreeMap::new();
        map.insert("osx".to_owned(), "natives-osx".to_owned());
        assert_eq!(natives::mapping_for(&map, &Os::MacOs), Some("natives-osx"));
        assert_eq!(natives::mapping_for(&map, &Os::Windows), None);
    }
}
